//! Basalt Python virtual environment detection and dependency installer.
//!
//! Basalt's `bin/basalt.exe serve` automatically prefers `<basalt_root>/.venv` when present
//! (see Basalt's `docs/platforms.md`). This module inspects the engine's dependency manifest
//! (modern `pyproject.toml` + optional `uv.lock`, or legacy `requirements.txt`) and `.venv`,
//! resolves `uv` in strict priority order (**user-configured > system PATH >
//! `data/tools/uv.exe`**), and runs non-blocking streaming installs via `uv sync --locked` or
//! `uv venv` + `uv pip` (with optional on-demand `uv.exe` download or system
//! `python -m venv` + `pip` fallback).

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

/// Dependency manifest shipped with a Basalt engine release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DependencyManifest {
    /// Legacy `requirements.txt` installed with `uv pip install -r`.
    RequirementsTxt {
        /// Path to `requirements.txt`.
        path: PathBuf,
    },
    /// Modern PEP 621 `pyproject.toml` synced with `uv sync`, optionally pinned by `uv.lock`.
    UvProject {
        /// Path to `pyproject.toml`.
        pyproject: PathBuf,
        /// Path to `uv.lock` when the release ships a lockfile.
        lock: Option<PathBuf>,
    },
}

/// A resolved subprocess invocation for Python environment setup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    /// Executable to launch.
    pub program: PathBuf,
    /// Arguments passed to the executable.
    pub args: Vec<String>,
    /// Working directory for the process.
    pub cwd: PathBuf,
    /// Extra environment variables applied to the subprocess.
    pub env: Vec<(String, String)>,
}

/// Result of inspecting a Basalt installation's `.venv` against its dependency manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PythonEnvReport {
    /// No usable dependency manifest found for the selected engine path.
    NoRequirements,
    /// `<basalt_root>/.venv` exists and contains every declared package.
    Ready {
        /// Basalt archive root directory containing the manifest and `.venv`.
        root: PathBuf,
        /// Dependency manifest that described the required packages.
        manifest: DependencyManifest,
        /// Path to the `.venv` Python interpreter.
        venv_python: PathBuf,
    },
    /// `<basalt_root>/.venv` does not exist yet.
    MissingVenv {
        /// Basalt archive root directory.
        root: PathBuf,
        /// Dependency manifest to install from.
        manifest: DependencyManifest,
        /// Number of packages declared in the manifest.
        package_count: usize,
    },
    /// `<basalt_root>/.venv` exists but one or more required packages are missing.
    MissingPackages {
        /// Basalt archive root directory.
        root: PathBuf,
        /// Dependency manifest to install from.
        manifest: DependencyManifest,
        /// Path to the `.venv` Python interpreter.
        venv_python: PathBuf,
        /// Distribution names missing from `.venv`.
        missing: Vec<String>,
    },
}

/// Resolves the Basalt archive root containing a dependency manifest from a `basalt.exe`
/// or folder path. `pyproject.toml` takes priority over legacy `requirements.txt`.
#[must_use]
pub fn resolve_basalt_root(exe_or_dir: &Path) -> Option<PathBuf> {
    let start = if exe_or_dir.is_dir() {
        exe_or_dir
    } else {
        exe_or_dir.parent()?
    };
    for dir in [Some(start), start.parent()].into_iter().flatten() {
        if dir.join("pyproject.toml").is_file() || dir.join("requirements.txt").is_file() {
            return Some(dir.to_path_buf());
        }
    }
    None
}

/// Detects the dependency manifest under `root`, preferring `pyproject.toml`.
#[must_use]
pub fn detect_dependency_manifest(root: &Path) -> Option<DependencyManifest> {
    let pyproject = root.join("pyproject.toml");
    if pyproject.is_file() {
        let lock = root.join("uv.lock");
        return Some(DependencyManifest::UvProject {
            pyproject,
            lock: lock.is_file().then_some(lock),
        });
    }
    let requirements = root.join("requirements.txt");
    if requirements.is_file() {
        return Some(DependencyManifest::RequirementsTxt { path: requirements });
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

/// Extracts the distribution name from a PEP 508 requirement specifier.
#[must_use]
pub fn dependency_package_name(specifier: &str) -> Option<String> {
    let without_comment = specifier.split('#').next().unwrap_or("").trim();
    if without_comment.is_empty() || without_comment.starts_with('-') {
        return None;
    }
    let before_marker = without_comment.split(';').next().unwrap_or("").trim();
    let pkg = before_marker
        .split(['=', '>', '<', '~', '!', '[', '@', ' ', '\t'])
        .next()
        .unwrap_or("")
        .trim();
    (!pkg.is_empty()).then(|| pkg.to_owned())
}

/// Parses package distribution names from a `requirements.txt` file body.
#[must_use]
pub fn parse_requirements_packages(content: &str) -> Vec<String> {
    content
        .lines()
        .filter_map(dependency_package_name)
        .collect()
}

/// Extracts raw dependency specifiers from the `[project]` table's `dependencies = [...]`
/// array in a `pyproject.toml` body. Supports multi-line arrays, comments, and both quote styles.
#[must_use]
pub fn parse_pyproject_dependencies(content: &str) -> Vec<String> {
    let mut in_project = false;
    let mut collecting = false;
    let mut buffer = String::new();
    for raw_line in content.lines() {
        if collecting {
            buffer.push_str(raw_line);
            buffer.push('\n');
            if let Some(deps) = parse_toml_string_array(&buffer) {
                return deps;
            }
            continue;
        }
        let line = raw_line.trim_start();
        if line.starts_with('[') {
            let header = line.split('#').next().unwrap_or("").trim();
            in_project = header == "[project]";
            continue;
        }
        if !in_project {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != "dependencies" {
            continue;
        }
        let trimmed = value.trim_start();
        if !trimmed.starts_with('[') {
            continue;
        }
        buffer.push_str(value);
        buffer.push('\n');
        collecting = true;
        if let Some(deps) = parse_toml_string_array(&buffer) {
            return deps;
        }
    }
    if collecting {
        parse_toml_string_array(&buffer).unwrap_or_default()
    } else {
        Vec::new()
    }
}

/// Parses a TOML string array; returns `None` while the closing bracket has not been seen yet.
fn parse_toml_string_array(text: &str) -> Option<Vec<String>> {
    let mut chars = text.chars().peekable();
    loop {
        match chars.peek().copied()? {
            c if c.is_whitespace() => {
                chars.next();
            }
            '#' => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            '[' => {
                chars.next();
                break;
            }
            _ => return None,
        }
    }
    let mut items = Vec::new();
    loop {
        match chars.peek().copied()? {
            c if c.is_whitespace() || c == ',' => {
                chars.next();
            }
            '#' => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            ']' => {
                chars.next();
                return Some(items);
            }
            quote @ ('"' | '\'') => {
                chars.next();
                let mut item = String::new();
                loop {
                    match chars.next()? {
                        '\\' => {
                            let escaped = chars.next()?;
                            match escaped {
                                'n' => item.push('\n'),
                                't' => item.push('\t'),
                                'r' => item.push('\r'),
                                other => item.push(other),
                            }
                        }
                        c if c == quote => break,
                        c => item.push(c),
                    }
                }
                let trimmed = item.trim();
                if !trimmed.is_empty() {
                    items.push(trimmed.to_owned());
                }
            }
            _ => return None,
        }
    }
}

/// Returns the distribution names declared by a manifest, or `None` when it cannot be read.
fn manifest_package_names(manifest: &DependencyManifest) -> Option<Vec<String>> {
    match manifest {
        DependencyManifest::RequirementsTxt { path } => {
            let raw = std::fs::read_to_string(path).ok()?;
            Some(parse_requirements_packages(&raw))
        }
        DependencyManifest::UvProject { pyproject, .. } => {
            let raw = std::fs::read_to_string(pyproject).ok()?;
            Some(
                parse_pyproject_dependencies(&raw)
                    .iter()
                    .filter_map(|spec| dependency_package_name(spec))
                    .collect(),
            )
        }
    }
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

/// Inspects `<basalt_root>/.venv` against the engine's dependency manifest.
#[must_use]
pub fn inspect_python_env(exe_or_dir: &Path) -> PythonEnvReport {
    let Some(root) = resolve_basalt_root(exe_or_dir) else {
        return PythonEnvReport::NoRequirements;
    };
    let Some(manifest) = detect_dependency_manifest(&root) else {
        return PythonEnvReport::NoRequirements;
    };
    let Some(packages) = manifest_package_names(&manifest) else {
        return PythonEnvReport::NoRequirements;
    };
    if packages.is_empty() {
        return PythonEnvReport::NoRequirements;
    }

    let venv_python = venv_python_path(&root);
    if !venv_python.is_file() {
        return PythonEnvReport::MissingVenv {
            root,
            manifest,
            package_count: packages.len(),
        };
    }

    let missing = check_missing_distributions(&venv_python, &packages);
    if missing.is_empty() {
        PythonEnvReport::Ready {
            root,
            manifest,
            venv_python,
        }
    } else {
        PythonEnvReport::MissingPackages {
            root,
            manifest,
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

/// Builds the ordered `uv` invocations needed to prepare the environment for `manifest`.
#[must_use]
pub fn build_uv_install_commands(
    uv_exe: &Path,
    root: &Path,
    manifest: &DependencyManifest,
    mirror: PypiMirror,
    needs_venv: bool,
) -> Vec<CommandSpec> {
    match manifest {
        DependencyManifest::RequirementsTxt { path } => {
            let mut commands = Vec::new();
            if needs_venv {
                commands.push(CommandSpec {
                    program: uv_exe.to_path_buf(),
                    args: vec![
                        "venv".to_owned(),
                        "--python".to_owned(),
                        "3.12".to_owned(),
                        root.join(".venv").to_string_lossy().into_owned(),
                    ],
                    cwd: root.to_path_buf(),
                    env: Vec::new(),
                });
            }
            let venv_python = venv_python_path(root);
            commands.push(CommandSpec {
                program: uv_exe.to_path_buf(),
                args: vec![
                    "pip".to_owned(),
                    "install".to_owned(),
                    "--python".to_owned(),
                    venv_python.to_string_lossy().into_owned(),
                    "-r".to_owned(),
                    path.to_string_lossy().into_owned(),
                    "--index-url".to_owned(),
                    mirror.index_url().to_owned(),
                ],
                cwd: root.to_path_buf(),
                env: Vec::new(),
            });
            commands
        }
        DependencyManifest::UvProject { lock, .. } => {
            let mut args = vec!["sync".to_owned(), "--no-dev".to_owned()];
            if lock.is_some() {
                // uv treats an alternate default index as a reason to relock; `--locked` then
                // fails even when the lockfile is valid. Use `--frozen` with non-default mirrors
                // (still verifies every pinned version) and keep `--locked` for official PyPI.
                if mirror == PypiMirror::Official {
                    args.push("--locked".to_owned());
                } else {
                    args.push("--frozen".to_owned());
                }
            }
            vec![CommandSpec {
                program: uv_exe.to_path_buf(),
                args,
                cwd: root.to_path_buf(),
                env: vec![
                    ("UV_DEFAULT_INDEX".to_owned(), mirror.index_url().to_owned()),
                    ("UV_LINK_MODE".to_owned(), "copy".to_owned()),
                ],
            }]
        }
    }
}

/// Builds the `pip install` argument list for `manifest` (after the venv Python executable).
pub fn build_pip_install_args(
    manifest: &DependencyManifest,
    mirror: PypiMirror,
) -> Result<Vec<String>, String> {
    let mut args: Vec<String> = vec!["-m".to_owned(), "pip".to_owned(), "install".to_owned()];
    match manifest {
        DependencyManifest::RequirementsTxt { path } => {
            args.push("-r".to_owned());
            args.push(path.to_string_lossy().into_owned());
        }
        DependencyManifest::UvProject { pyproject, .. } => {
            let raw = std::fs::read_to_string(pyproject)
                .map_err(|err| format!("failed to read {}: {err}", pyproject.display()))?;
            let dependencies = parse_pyproject_dependencies(&raw);
            if dependencies.is_empty() {
                return Err(format!(
                    "no [project] dependencies found in {}",
                    pyproject.display()
                ));
            }
            args.extend(dependencies);
        }
    }
    args.push("-i".to_owned());
    args.push(mirror.index_url().to_owned());
    Ok(args)
}

/// Creates or syncs `<root>/.venv` and installs the manifest's dependencies using `uv`.
pub fn install_with_uv(
    uv_exe: &Path,
    root: &Path,
    manifest: &DependencyManifest,
    mirror: PypiMirror,
    on_log: &mut dyn FnMut(String),
) -> Result<(), String> {
    let needs_venv = !venv_python_path(root).is_file();
    match manifest {
        DependencyManifest::RequirementsTxt { .. } => {
            if needs_venv {
                on_log(format!(
                    "[basalt-ui] creating .venv with uv ({})...",
                    uv_exe.display()
                ));
            }
            on_log(format!(
                "[basalt-ui] installing requirements via uv pip ({})...",
                mirror.index_url()
            ));
        }
        DependencyManifest::UvProject { .. } => {
            on_log(format!(
                "[basalt-ui] syncing Python environment via uv ({})...",
                mirror.index_url()
            ));
        }
    }
    for spec in build_uv_install_commands(uv_exe, root, manifest, mirror, needs_venv) {
        run_command_spec(spec, on_log)?;
    }
    Ok(())
}

/// Fallback installer using a host Python 3.12+ (`py -3.12` / `python`) and `pip`.
pub fn install_with_system_pip(
    root: &Path,
    manifest: &DependencyManifest,
    mirror: PypiMirror,
    on_log: &mut dyn FnMut(String),
) -> Result<(), String> {
    let venv_dir = root.join(".venv");
    let venv_python = venv_python_path(root);
    let pip_args = build_pip_install_args(manifest, mirror)?;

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
        "[basalt-ui] installing dependencies via pip ({})...",
        mirror.index_url()
    ));
    let mut cmd = new_hidden_command(&venv_python);
    cmd.args(&pip_args).current_dir(root);
    run_streaming_command(cmd, on_log)
}

fn run_command_spec(spec: CommandSpec, on_log: &mut dyn FnMut(String)) -> Result<(), String> {
    let mut cmd = new_hidden_command(&spec.program);
    cmd.args(&spec.args).current_dir(&spec.cwd);
    for (key, value) in &spec.env {
        cmd.env(key, value);
    }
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
#[path = "python_env_tests.rs"]
mod tests;
