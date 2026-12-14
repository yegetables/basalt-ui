//! First-class Basalt (`jesdga95/basalt`) engine adapter and local asset discovery.

use std::path::{Path, PathBuf};
use std::process::Command;

use basalt_core::launch::LaunchProfile;
use basalt_platform::hardware::HardwareSnapshot;

use crate::basalt_config::{build_basalt_config, write_basalt_config};
use crate::contract::{Compatibility, Engine, EngineBuild, EngineError, EngineId, LaunchSpec};

/// Local `.basalt` model pack discovered under `data/models/`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalModel {
    /// Display name derived from the filename stem.
    pub name: String,
    /// Full path to the `.basalt` file.
    pub path: PathBuf,
    /// File size in bytes.
    pub size_bytes: u64,
}

/// Basalt inference engine adapter.
#[derive(Clone, Copy, Debug, Default)]
pub struct BasaltEngine;

impl Engine for BasaltEngine {
    fn id(&self) -> EngineId {
        EngineId::Basalt
    }

    fn check_compatibility(
        &self,
        model_path: &Path,
        _hardware: &HardwareSnapshot,
    ) -> Compatibility {
        let is_basalt_pack = model_path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("basalt"));

        if is_basalt_pack {
            Compatibility::Yes
        } else {
            Compatibility::No(
                "Basalt M2 launches native .basalt packs directly; non-.basalt files are not supported yet"
                    .to_owned(),
            )
        }
    }

    fn build_launch(
        &self,
        build: &EngineBuild,
        model_path: &Path,
        profile: &LaunchProfile,
        run_dir: &Path,
        port: u16,
    ) -> Result<LaunchSpec, EngineError> {
        if !build.executable.is_file() {
            return Err(EngineError::EngineNotFound);
        }
        if !model_path.is_file() {
            return Err(EngineError::ModelNotFound(model_path.to_path_buf()));
        }
        profile.validate()?;

        std::fs::create_dir_all(run_dir)?;
        let config_path = run_dir.join("basalt_config.json");
        let cfg = build_basalt_config(model_path, profile, port);
        write_basalt_config(&config_path, &cfg)?;

        let mut args = vec![
            "serve".to_owned(),
            "--config".to_owned(),
            config_path.to_string_lossy().into_owned(),
        ];
        args.extend(profile.extra_args.iter().cloned());

        let working_dir = build
            .executable
            .parent()
            .map_or_else(|| run_dir.to_path_buf(), Path::to_path_buf);

        Ok(LaunchSpec {
            executable: build.executable.clone(),
            args,
            working_dir,
            port,
            health_path: "/health".to_owned(),
        })
    }
}

/// Locates a Basalt executable, checking `explicit_path` first, then scanning `engines_dir`.
pub fn discover_basalt_build(
    engines_dir: &Path,
    explicit_path: Option<&str>,
) -> Option<EngineBuild> {
    let exe_name = if cfg!(windows) {
        "basalt.exe"
    } else {
        "basalt"
    };

    if let Some(raw) = explicit_path.map(str::trim).filter(|s| !s.is_empty()) {
        let path = PathBuf::from(raw);
        if path.is_file() {
            let version = probe_version(&path);
            return Some(EngineBuild {
                engine_id: EngineId::Basalt,
                executable: path,
                version,
            });
        }
        if path.is_dir()
            && let Some(found) = find_executable(&path, exe_name, 3)
        {
            let version = probe_version(&found);
            return Some(EngineBuild {
                engine_id: EngineId::Basalt,
                executable: found,
                version,
            });
        }
    }

    let candidate = find_executable(engines_dir, exe_name, 3)?;
    let version = probe_version(&candidate);
    Some(EngineBuild {
        engine_id: EngineId::Basalt,
        executable: candidate,
        version,
    })
}

/// Scans `models_dir` (up to depth 3) for native `.basalt` model packs sorted by name.
pub fn discover_local_models(models_dir: &Path) -> Vec<LocalModel> {
    let mut found = Vec::new();
    collect_basalt_models(models_dir, 3, &mut found);
    found.sort_by_key(|a| a.name.to_lowercase());
    found
}

fn find_executable(dir: &Path, target_name: &str, depth: usize) -> Option<PathBuf> {
    if depth == 0 || !dir.is_dir() {
        return None;
    }
    let direct = dir.join(target_name);
    if direct.is_file() {
        return Some(direct);
    }
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir()
            && let Some(found) = find_executable(&path, target_name, depth - 1)
        {
            return Some(found);
        }
    }
    None
}

fn collect_basalt_models(dir: &Path, depth: usize, out: &mut Vec<LocalModel>) {
    if depth == 0 || !dir.is_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            collect_basalt_models(&path, depth - 1, out);
        } else if path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("basalt") || ext.eq_ignore_ascii_case("gguf")
            })
        {
            let name = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unnamed")
                .to_owned();
            let size_bytes = entry.metadata().map_or(0, |m| m.len());
            out.push(LocalModel {
                name,
                path,
                size_bytes,
            });
        }
    }
}

fn probe_version(exe: &Path) -> Option<String> {
    let mut cmd = Command::new(exe);
    cmd.arg("--version");

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let output = cmd.output().ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .find(|line| !line.trim().is_empty())
        .map(|line| line.trim().to_owned())
}
