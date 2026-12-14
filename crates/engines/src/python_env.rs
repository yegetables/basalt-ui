//! Basalt Python virtual environment detection and dependency installer.
//!
//! Basalt's `bin/basalt.exe serve` automatically prefers `<basalt_root>/.venv` when present
//! (see Basalt's `docs/platforms.md`). This module inspects `<basalt_root>/requirements.txt` and
//! `.venv`, resolves `uv` in strict priority order (**user-configured > system PATH >
//! `data/tools/uv.exe`**), and runs non-blocking streaming installs via `uv venv` + `uv pip`
//! (with optional on-demand `uv.exe` download or system `python -m venv` + `pip` fallback).

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use basalt_core::PypiMirror;

#[cfg(windows)]
const UV_EXE_NAME: &str = "uv.exe";
#[cfg(not(windows))]
const UV_EXE_NAME: &str = "uv";

#[cfg(windows)]
const UV_OFFICIAL_ARCHIVE_URL: &str =
    "https://github.com/astral-sh/uv/releases/latest/download/uv-x86_64-pc-windows-msvc.zip";

#[cfg(not(windows))]
const UV_OFFICIAL_ARCHIVE_URL: &str =
    "https://github.com/astral-sh/uv/releases/latest/download/uv-x86_64-unknown-linux-gnu.tar.gz";

/// Where a resolved `uv` executable was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UvSource {
    /// Explicitly configured by the user in Settings (`uv_exe_path`) — highest priority.
    UserConfigured,
    /// Discovered on the host OS `PATH` — second priority.
    SystemPath,
    /// Portable binary under `<root>/data/tools/uv.exe` — third priority.
    BundledTools,
}

/// Resolved `uv` executable path paired with its discovery source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UvLocation {
    /// Full path to the `uv` executable.
    pub path: PathBuf,
    /// Priority tier that supplied this executable.
    pub source: UvSource,
}

/// Result of inspecting a Basalt installation's `.venv` against its `requirements.txt`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PythonEnvReport {
    /// No `requirements.txt` found for the selected engine path.
    NoRequirements,
    /// `<basalt_root>/.venv` exists and contains every package declared in `requirements.txt`.
    Ready {
        /// Basalt archive root directory containing `requirements.txt` and `.venv`.
        root: PathBuf,
        /// Path to the `.venv` Python interpreter.
        venv_python: PathBuf,
    },
    /// `<basalt_root>/.venv` does not exist yet.
    MissingVenv {
        /// Basalt archive root directory.
        root: PathBuf,
        /// Path to `requirements.txt`.
        requirements: PathBuf,
        /// Number of packages declared in `requirements.txt`.
        package_count: usize,
    },
    /// `<basalt_root>/.venv` exists but one or more required packages are missing.
    MissingPackages {
        /// Basalt archive root directory.
        root: PathBuf,
        /// Path to `requirements.txt`.
        requirements: PathBuf,
        /// Path to the `.venv` Python interpreter.
        venv_python: PathBuf,
        /// Distribution names missing from `.venv`.
        missing: Vec<String>,
    },
}

/// Resolves the Basalt archive root containing `requirements.txt` from a `basalt.exe` or folder path.
#[must_use]
pub fn resolve_basalt_root(exe_or_dir: &Path) -> Option<PathBuf> {
    let start = if exe_or_dir.is_dir() {
        exe_or_dir
    } else {
        exe_or_dir.parent()?
    };
    if start.join("requirements.txt").is_file() {
        return Some(start.to_path_buf());
    }
    let parent = start.parent()?;
    if parent.join("requirements.txt").is_file() {
        return Some(parent.to_path_buf());
    }
    None
}

/// Returns the expected Python interpreter path inside `<basalt_root>/.venv`.
#[must_use]
pub fn venv_python_path(basalt_root: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        basalt_root.join(".venv").join("Scripts").join("python.exe")
    }
    #[cfg(not(windows))]
    {
        basalt_root.join(".venv").join("bin").join("python")
    }
}

/// Parses package distribution names from a `requirements.txt` file body.
#[must_use]
pub fn parse_requirements_packages(content: &str) -> Vec<String> {
    let mut packages = Vec::new();
    for raw_line in content.lines() {
        let without_comment = raw_line.split('#').next().unwrap_or("").trim();
        if without_comment.is_empty() || without_comment.starts_with('-') {
            continue;
        }
        let before_marker = without_comment.split(';').next().unwrap_or("").trim();
        let pkg = before_marker
            .split(['=', '>', '<', '~', '!', '['])
            .next()
            .unwrap_or("")
            .trim();
        if !pkg.is_empty() {
            packages.push(pkg.to_owned());
        }
    }
    packages
}

/// Resolves `uv` in strict priority order:
/// 1. User-configured path (`settings.uv_exe_path`)
/// 2. System `PATH`
/// 3. Portable `data/tools/uv.exe`
#[must_use]
pub fn resolve_uv(user_path: Option<&str>, bundled_path: Option<&Path>) -> Option<UvLocation> {
    if let Some(raw) = user_path.map(str::trim).filter(|s| !s.is_empty()) {
        let candidate = PathBuf::from(raw);
        if candidate.is_file() {
            return Some(UvLocation {
                path: candidate,
                source: UvSource::UserConfigured,
            });
        }
        let nested = candidate.join(UV_EXE_NAME);
        if nested.is_file() {
            return Some(UvLocation {
                path: nested,
                source: UvSource::UserConfigured,
            });
        }
    }

    if let Some(in_path) = find_executable_in_path(UV_EXE_NAME) {
        return Some(UvLocation {
            path: in_path,
            source: UvSource::SystemPath,
        });
    }

    if let Some(bundled) = bundled_path.filter(|p| p.is_file()) {
        return Some(UvLocation {
            path: bundled.to_path_buf(),
            source: UvSource::BundledTools,
        });
    }

    None
}

/// Searches the current process `PATH` for an executable named `name`.
#[must_use]
pub fn find_executable_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Inspects `<basalt_root>/.venv` against `<basalt_root>/requirements.txt`.
#[must_use]
pub fn inspect_python_env(exe_or_dir: &Path) -> PythonEnvReport {
    let Some(root) = resolve_basalt_root(exe_or_dir) else {
        return PythonEnvReport::NoRequirements;
    };
    let requirements = root.join("requirements.txt");
    let Ok(raw) = std::fs::read_to_string(&requirements) else {
        return PythonEnvReport::NoRequirements;
    };
    let packages = parse_requirements_packages(&raw);
    if packages.is_empty() {
        return PythonEnvReport::NoRequirements;
    }

    let venv_python = venv_python_path(&root);
    if !venv_python.is_file() {
        return PythonEnvReport::MissingVenv {
            root,
            requirements,
            package_count: packages.len(),
        };
    }

    let missing = check_missing_distributions(&venv_python, &packages);
    if missing.is_empty() {
        PythonEnvReport::Ready { root, venv_python }
    } else {
        PythonEnvReport::MissingPackages {
            root,
            requirements,
            venv_python,
            missing,
        }
    }
}

/// Checks which distribution names from `packages` are absent from `python_exe`.
fn check_missing_distributions(python_exe: &Path, packages: &[String]) -> Vec<String> {
    const CHECK_SCRIPT: &str = r#"import importlib.metadata as m, sys
missing = []
for pkg in sys.argv[1:]:
    try:
        m.distribution(pkg)
    except m.PackageNotFoundError:
        missing.append(pkg)
print("\n".join(missing))"#;

    let mut cmd = new_hidden_command(python_exe);
    cmd.arg("-c").arg(CHECK_SCRIPT).args(packages);
    match cmd.output() {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => packages.to_vec(),
    }
}

/// Downloads the standalone `uv` binary into `dest_uv_exe` (`data/tools/uv.exe`),
/// trying the configured GitHub mirror prefix first and always falling back to official GitHub.
pub fn download_uv_binary(
    dest_uv_exe: &Path,
    github_mirror_prefix: Option<&str>,
    on_log: &mut dyn FnMut(String),
) -> Result<PathBuf, String> {
    let tools_dir = dest_uv_exe
        .parent()
        .ok_or_else(|| "invalid destination path for uv binary".to_owned())?;
    std::fs::create_dir_all(tools_dir)
        .map_err(|err| format!("failed to create {}: {err}", tools_dir.display()))?;

    let archive_path = tools_dir.join(if cfg!(windows) {
        "uv-download.zip"
    } else {
        "uv-download.tar.gz"
    });

    let candidate_urls =
        crate::updater::build_github_download_urls(UV_OFFICIAL_ARCHIVE_URL, github_mirror_prefix);
    let mut downloaded = false;
    let mut last_err = String::new();
    for url in &candidate_urls {
        on_log(format!("[basalt-ui] downloading uv from {url}"));
        let mut curl =
            new_hidden_command(Path::new(if cfg!(windows) { "curl.exe" } else { "curl" }));
        curl.args(["-fL", "--retry", "1", "--connect-timeout", "15", "-o"])
            .arg(&archive_path)
            .arg(url);
        match run_streaming_command(curl, on_log) {
            Ok(()) if archive_path.is_file() => {
                downloaded = true;
                break;
            }
            Ok(()) => {
                "download finished but archive file is missing".clone_into(&mut last_err);
            }
            Err(err) => {
                last_err = err;
            }
        }
    }

    if !downloaded {
        let _ = std::fs::remove_file(&archive_path);
        return Err(format!("failed to download uv: {last_err}"));
    }

    on_log(format!(
        "[basalt-ui] extracting uv into {}",
        tools_dir.display()
    ));
    let mut tar = new_hidden_command(Path::new(if cfg!(windows) { "tar.exe" } else { "tar" }));
    tar.arg("-xf").arg(&archive_path).arg("-C").arg(tools_dir);
    let extract_res = run_streaming_command(tar, on_log);
    let _ = std::fs::remove_file(&archive_path);
    extract_res?;

    if !dest_uv_exe.is_file()
        && let Some(nested) = find_file_recursive(tools_dir, UV_EXE_NAME)
        && nested != dest_uv_exe
    {
        std::fs::copy(&nested, dest_uv_exe)
            .map_err(|err| format!("failed to place {}: {err}", dest_uv_exe.display()))?;
    }

    if dest_uv_exe.is_file() {
        on_log(format!("[basalt-ui] uv ready at {}", dest_uv_exe.display()));
        Ok(dest_uv_exe.to_path_buf())
    } else {
        Err(format!(
            "extracted archive did not contain {UV_EXE_NAME} under {}",
            tools_dir.display()
        ))
    }
}

/// Creates `<root>/.venv` (Python 3.12+) if missing and installs `requirements.txt` using `uv`.
pub fn install_with_uv(
    uv_exe: &Path,
    root: &Path,
    requirements: &Path,
    mirror: PypiMirror,
    on_log: &mut dyn FnMut(String),
) -> Result<(), String> {
    let venv_dir = root.join(".venv");
    let venv_python = venv_python_path(root);

    if !venv_python.is_file() {
        on_log(format!(
            "[basalt-ui] creating .venv with uv ({})...",
            uv_exe.display()
        ));
        let mut cmd = new_hidden_command(uv_exe);
        cmd.arg("venv")
            .arg("--python")
            .arg("3.12")
            .arg(&venv_dir)
            .current_dir(root);
        run_streaming_command(cmd, on_log)?;
    }

    on_log(format!(
        "[basalt-ui] installing requirements via uv pip ({})...",
        mirror.index_url()
    ));
    let mut cmd = new_hidden_command(uv_exe);
    cmd.arg("pip")
        .arg("install")
        .arg("--python")
        .arg(&venv_python)
        .arg("-r")
        .arg(requirements)
        .arg("--index-url")
        .arg(mirror.index_url())
        .current_dir(root);
    run_streaming_command(cmd, on_log)
}

/// Fallback installer using a host Python 3.12+ (`py -3.12` / `python`) and `pip`.
pub fn install_with_system_pip(
    root: &Path,
    requirements: &Path,
    mirror: PypiMirror,
    on_log: &mut dyn FnMut(String),
) -> Result<(), String> {
    let venv_dir = root.join(".venv");
    let venv_python = venv_python_path(root);

    if !venv_python.is_file() {
        let (py_prog, py_prefix_args) = detect_system_python_312().ok_or_else(|| {
            "Python 3.12+ was not found on PATH (install Python 3.12+ or use uv)".to_owned()
        })?;
        on_log(format!(
            "[basalt-ui] creating .venv with system Python ({py_prog})..."
        ));
        let mut cmd = new_hidden_command(Path::new(py_prog));
        cmd.args(py_prefix_args)
            .arg("-m")
            .arg("venv")
            .arg(&venv_dir)
            .current_dir(root);
        run_streaming_command(cmd, on_log)?;
    }

    on_log(format!(
        "[basalt-ui] installing requirements via pip ({})...",
        mirror.index_url()
    ));
    let mut cmd = new_hidden_command(&venv_python);
    cmd.args(["-m", "pip", "install", "-r"])
        .arg(requirements)
        .arg("-i")
        .arg(mirror.index_url())
        .current_dir(root);
    run_streaming_command(cmd, on_log)
}

fn detect_system_python_312() -> Option<(&'static str, &'static [&'static str])> {
    #[cfg(windows)]
    let candidates: &[(&str, &[&str])] = &[("py", &["-3.12"]), ("py", &["-3"]), ("python", &[])];
    #[cfg(not(windows))]
    let candidates: &[(&str, &[&str])] = &[("python3.12", &[]), ("python3", &[])];

    for &(prog, prefix) in candidates {
        let mut cmd = new_hidden_command(Path::new(prog));
        cmd.args(prefix).args([
            "-c",
            "import sys; raise SystemExit(0 if sys.version_info >= (3, 12) else 1)",
        ]);
        if let Ok(status) = cmd.status()
            && status.success()
        {
            return Some((prog, prefix));
        }
    }
    None
}

fn find_file_recursive(dir: &Path, file_name: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file()
            && path
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .is_some_and(|name| name.eq_ignore_ascii_case(file_name))
        {
            return Some(path);
        }
        if path.is_dir()
            && let Some(found) = find_file_recursive(&path, file_name)
        {
            return Some(found);
        }
    }
    None
}

fn new_hidden_command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn run_streaming_command(mut cmd: Command, on_log: &mut dyn FnMut(String)) -> Result<(), String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|err| format!("failed to spawn process: {err}"))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let stderr_handle = stderr.map(|err_pipe| {
        std::thread::spawn(move || {
            let mut lines = Vec::new();
            for line in BufReader::new(err_pipe).lines().map_while(Result::ok) {
                lines.push(line);
            }
            lines
        })
    });

    if let Some(out_pipe) = stdout {
        for line in BufReader::new(out_pipe).lines().map_while(Result::ok) {
            on_log(format!("[setup] {line}"));
        }
    }

    if let Some(handle) = stderr_handle
        && let Ok(lines) = handle.join()
    {
        for line in lines {
            on_log(format!("[setup] {line}"));
        }
    }

    let status = child
        .wait()
        .map_err(|err| format!("failed waiting for process: {err}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("command failed with exit code {:?}", status.code()))
    }
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn parses_pinned_requirements_and_ignores_comments() {
        let raw = "\
# Server dependencies
numpy==2.5.3
jinja2>=3.1.6 ; python_version >= '3.12'
regex==2026.9.10 # inline comment
-r other.txt
pillow[webp]==12.3.0
";
        assert_eq!(
            parse_requirements_packages(raw),
            vec!["numpy", "jinja2", "regex", "pillow"]
        );
    }

    #[test]
    fn resolves_basalt_root_from_bin_exe_and_top_dir() {
        let dir = TempDir::new().expect("tempdir");
        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("mkdir bin");
        let exe = bin_dir.join("basalt.exe");
        std::fs::write(&exe, b"stub").expect("write exe");
        std::fs::write(dir.path().join("requirements.txt"), "regex==1.0\n").expect("write req");

        assert_eq!(resolve_basalt_root(&exe).as_deref(), Some(dir.path()));
        assert_eq!(resolve_basalt_root(dir.path()).as_deref(), Some(dir.path()));
    }

    #[test]
    fn uv_priority_prefers_user_configured_over_path_and_bundled() {
        let dir = TempDir::new().expect("tempdir");
        let user_uv = dir.path().join("custom").join(UV_EXE_NAME);
        let bundled_uv = dir.path().join("tools").join(UV_EXE_NAME);
        std::fs::create_dir_all(user_uv.parent().expect("parent")).expect("mkdir user");
        std::fs::create_dir_all(bundled_uv.parent().expect("parent")).expect("mkdir tools");
        std::fs::write(&user_uv, b"stub").expect("write user uv");
        std::fs::write(&bundled_uv, b"stub").expect("write bundled uv");

        let resolved =
            resolve_uv(Some(&user_uv.to_string_lossy()), Some(&bundled_uv)).expect("user uv");
        assert_eq!(resolved.source, UvSource::UserConfigured);
        assert_eq!(resolved.path, user_uv);

        // Passing the containing directory also resolves `<dir>/uv.exe`.
        let from_dir = resolve_uv(
            Some(&user_uv.parent().expect("parent").to_string_lossy()),
            Some(&bundled_uv),
        )
        .expect("dir uv");
        assert_eq!(from_dir.source, UvSource::UserConfigured);
        assert_eq!(from_dir.path, user_uv);
    }
}
