//! Self-update checker and staged downloader for Basalt UI itself (`yegetables/basalt-ui`).
//!
//! Uses the same GitHub transport preferences as engine updates: the local `gh` CLI when
//! enabled (with a bounded timeout), direct GitHub REST API over HTTPS, and mirror-prefixed
//! asset downloads with the official URL as fallback. The portable ZIP asset is verified
//! against GitHub's published SHA-256 digest when available and extracted into a staging
//! directory; the application shell then swaps the running executable and relaunches.

use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::updater::{
    GithubMirrorOptions, ReleaseTransport, build_github_download_urls, parse_semver_triplet,
};

/// GitHub repository hosting Basalt UI releases.
pub const APP_REPO: &str = "yegetables/basalt-ui";

/// Project homepage URL shown in the About card.
pub const APP_PROJECT_URL: &str = "https://github.com/yegetables/basalt-ui";

/// Fallback release listing URL shown when update checks or downloads fail.
pub const APP_RELEASES_LATEST_URL: &str = "https://github.com/yegetables/basalt-ui/releases/latest";

/// Asset name suffix matched for Windows x64 self-updates.
const PORTABLE_ASSET_SUFFIX: &str = "windows-x64-portable.zip";

/// Maximum time allowed for a single `gh` CLI invocation.
const GH_TIMEOUT: Duration = Duration::from_secs(25);

/// Maximum time allowed for a GitHub API metadata request.
const HTTP_API_TIMEOUT: Duration = Duration::from_secs(20);

/// Maximum time allowed for downloading the portable update archive.
const HTTP_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);

/// Metadata for the latest Basalt UI release asset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppReleaseInfo {
    /// Release tag, e.g. `v0.1.0`.
    pub tag_name: String,
    /// Human-readable release title.
    pub name: String,
    /// ISO-8601 publication timestamp.
    pub published_at: String,
    /// Release page URL on GitHub.
    pub html_url: String,
    /// Matched portable archive file name.
    pub asset_name: String,
    /// Direct download URL for the matched asset.
    pub asset_url: String,
    /// Asset file size in bytes.
    pub asset_size: u64,
    /// Optional lowercase hex SHA-256 digest published by GitHub.
    pub asset_sha256: Option<String>,
    /// Transport used to fetch this release metadata.
    pub transport: ReleaseTransport,
}

/// Result of checking upstream Basalt UI releases against the running version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppUpdateCheckResult {
    /// Running application version (official `x.y.z` or dev `x.y.z-dev.n`).
    pub current_version: String,
    /// Latest upstream release info.
    pub latest: AppReleaseInfo,
    /// `true` when `latest.tag_name` is strictly newer than `current_version`.
    pub update_available: bool,
    /// Explicit explanation when `gh` CLI was preferred but fell back to HTTP.
    pub fallback_reason: Option<String>,
}

/// Splits a version/tag into its numeric base and optional prerelease suffix.
fn split_version(raw: &str) -> (&str, Option<&str>) {
    let trimmed = raw.trim().trim_start_matches(['v', 'V']);
    let mut parts = trimmed.splitn(2, '-');
    let base = parts.next().unwrap_or(trimmed);
    let prerelease = parts.next().filter(|suffix| !suffix.is_empty());
    (base, prerelease)
}

fn dev_build_number(prerelease: Option<&str>) -> Option<u64> {
    prerelease
        .and_then(|suffix| suffix.strip_prefix("dev."))
        .and_then(|number| number.trim().parse::<u64>().ok())
}

/// Returns `true` when `latest_tag` should be offered as an update over `current_version`.
///
/// Development builds use the `<x.y.z>-dev.<n>` prerelease scheme, so a dev build sorts
/// before the matching official release (`0.1.0-dev.12 < 0.1.0`) but after older releases
/// (`0.2.0-dev.1 > 0.1.0`). This lets the desktop switch from a local dev build to the
/// published official release binary once the matching release exists.
#[must_use]
pub fn app_version_is_newer(current_version: &str, latest_tag: &str) -> bool {
    let (current_base, current_pre) = split_version(current_version);
    let (latest_base, latest_pre) = split_version(latest_tag);
    let Some(latest) = parse_semver_triplet(latest_base) else {
        return false;
    };
    let Some(current) = parse_semver_triplet(current_base) else {
        return true;
    };
    match latest.cmp(&current) {
        std::cmp::Ordering::Greater => true,
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => match (current_pre, latest_pre) {
            // A dev build of the same base updates to the official release.
            (Some(_), None) => true,
            // An official build (or newer prerelease) ignores a prerelease tag.
            (None, Some(_) | None) => false,
            (Some(current_pre), Some(latest_pre)) => {
                match (
                    dev_build_number(Some(current_pre)),
                    dev_build_number(Some(latest_pre)),
                ) {
                    (Some(current_build), Some(latest_build)) => latest_build > current_build,
                    _ => latest_pre > current_pre,
                }
            }
        },
    }
}

/// Checks GitHub Releases for a newer Basalt UI version.
///
/// # Errors
/// Returns a human-readable message when the release metadata cannot be fetched (network
/// failure, timeout, HTTP error) or the latest release has no Windows x64 portable asset.
pub fn check_app_update(
    current_version: &str,
    options: &GithubMirrorOptions,
) -> Result<AppUpdateCheckResult, String> {
    let mut fallback_reason = None;
    let latest = if options.prefer_gh_cli {
        match fetch_latest_via_gh() {
            Ok(info) => info,
            Err(gh_err) => {
                let reason = if is_gh_cli_available() {
                    format!("gh CLI failed ({gh_err}); fell back to GitHub HTTP API")
                } else {
                    "gh CLI not found; fell back to GitHub HTTP API".to_owned()
                };
                fallback_reason = Some(reason);
                fetch_latest_via_http()
                    .map_err(|http_err| format!("gh: {gh_err}; http: {http_err}"))?
            }
        }
    } else {
        fetch_latest_via_http()?
    };
    let update_available = app_version_is_newer(current_version, &latest.tag_name);
    Ok(AppUpdateCheckResult {
        current_version: current_version.to_owned(),
        latest,
        update_available,
        fallback_reason,
    })
}

/// Downloads the portable archive for `release`, verifies its SHA-256 digest when published,
/// extracts it into `work_dir`, and returns the path to the extracted `basalt-ui.exe`.
///
/// `on_stage` receives coarse progress keys: `"downloading"`, `"verifying"`, `"extracting"`.
///
/// # Errors
/// Returns a human-readable message when download, digest verification, or extraction fails.
pub fn stage_app_update(
    release: &AppReleaseInfo,
    options: &GithubMirrorOptions,
    work_dir: &Path,
    on_stage: impl Fn(&str),
) -> Result<PathBuf, String> {
    let staging = work_dir.join(format!("v{}", release.tag_name.trim_start_matches('v')));
    if staging.exists() {
        let _ = fs::remove_dir_all(&staging);
    }
    fs::create_dir_all(&staging)
        .map_err(|e| format!("failed to create update staging dir: {e}"))?;
    let archive = staging.join(&release.asset_name);

    on_stage("downloading");
    let mut downloaded = false;
    let mut last_err = String::new();
    if options.prefer_gh_cli && is_gh_cli_available() {
        match download_asset_via_gh(&release.tag_name, &release.asset_name, &staging) {
            Ok(()) => downloaded = true,
            Err(err) => {
                log::warn!("gh release download failed, falling back to HTTP: {err}");
                last_err = err;
            }
        }
    }
    if !downloaded {
        for url in build_github_download_urls(&release.asset_url, options.mirror_prefix.as_deref())
        {
            match download_via_http(&url, &archive) {
                Ok(()) => {
                    downloaded = true;
                    break;
                }
                Err(err) => {
                    log::warn!("download from {url} failed: {err}");
                    last_err = err;
                }
            }
        }
    }
    if !downloaded {
        return Err(last_err);
    }

    on_stage("verifying");
    if let Some(expected) = &release.asset_sha256 {
        let actual = sha256_file(&archive)?;
        if !actual.eq_ignore_ascii_case(expected) {
            return Err(format!(
                "SHA-256 mismatch: expected {expected}, got {actual}"
            ));
        }
    }

    on_stage("extracting");
    let extract_dir = staging.join("extracted");
    fs::create_dir_all(&extract_dir).map_err(|e| format!("failed to create extract dir: {e}"))?;
    extract_archive(&archive, &extract_dir)?;
    find_extracted_exe(&extract_dir)
        .ok_or_else(|| "extracted archive does not contain basalt-ui.exe".to_owned())
}

/// Returns `true` when the local `gh` CLI is installed and runnable.
fn is_gh_cli_available() -> bool {
    let mut cmd = Command::new("gh");
    cmd.arg("--version");
    hide_console_window(&mut cmd);
    cmd.output().is_ok_and(|out| out.status.success())
}

/// Runs a command with a bounded timeout and captures its output.
fn run_command_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
) -> Result<std::process::Output, String> {
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn command: {e}"))?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!("timed out after {}s", timeout.as_secs()));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => {
                let _ = child.kill();
                return Err(format!("failed waiting for command: {err}"));
            }
        }
    }
    child
        .wait_with_output()
        .map_err(|e| format!("failed to collect command output: {e}"))
}

fn fetch_latest_via_gh() -> Result<AppReleaseInfo, String> {
    let mut cmd = Command::new("gh");
    cmd.args([
        "release",
        "view",
        "--repo",
        APP_REPO,
        "--json",
        "tagName,name,publishedAt,url,assets",
    ]);
    hide_console_window(&mut cmd);
    let output = run_command_with_timeout(&mut cmd, GH_TIMEOUT)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("gh release view failed: {}", stderr.trim()));
    }
    let parsed: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("invalid gh release JSON: {e}"))?;
    parse_app_release_json(&parsed, ReleaseTransport::GhCli)
}

fn fetch_latest_via_http() -> Result<AppReleaseInfo, String> {
    let url = format!("https://api.github.com/repos/{APP_REPO}/releases/latest");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to build tokio runtime: {e}"))?;
    let body: Value = rt.block_on(async {
        let client = reqwest::Client::builder()
            .user_agent("basalt-ui-updater/0.1")
            .connect_timeout(Duration::from_secs(10))
            .timeout(HTTP_API_TIMEOUT)
            .build()
            .map_err(|e| format!("http client build failed: {e}"))?;
        let resp = client
            .get(&url)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    format!("request timed out after {}s", HTTP_API_TIMEOUT.as_secs())
                } else {
                    format!("GET {url} failed: {e}")
                }
            })?;
        if !resp.status().is_success() {
            return Err(format!("GitHub API returned HTTP {}", resp.status()));
        }
        resp.json::<Value>()
            .await
            .map_err(|e| format!("invalid GitHub API JSON: {e}"))
    })?;
    parse_app_release_json(&body, ReleaseTransport::HttpApi)
}

/// Parses either `gh release view --json` (camelCase) or GitHub REST API (snake_case) JSON.
fn parse_app_release_json(
    value: &Value,
    transport: ReleaseTransport,
) -> Result<AppReleaseInfo, String> {
    let tag_name = value
        .get("tagName")
        .or_else(|| value.get("tag_name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "release JSON missing tag name".to_owned())?
        .to_owned();
    let name = value
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map_or_else(|| tag_name.clone(), ToOwned::to_owned);
    let published_at = value
        .get("publishedAt")
        .or_else(|| value.get("published_at"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let html_url = value
        .get("html_url")
        .or_else(|| value.get("url"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();

    let assets = value
        .get("assets")
        .and_then(Value::as_array)
        .ok_or_else(|| "release JSON missing assets array".to_owned())?;
    let matched = assets
        .iter()
        .find(|asset| {
            asset
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.to_ascii_lowercase().ends_with(PORTABLE_ASSET_SUFFIX))
        })
        .ok_or_else(|| {
            format!("no release asset ending with `{PORTABLE_ASSET_SUFFIX}` in {tag_name}")
        })?;

    let asset_name = matched
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let asset_url = matched
        .get("browser_download_url")
        .or_else(|| matched.get("url"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let asset_size = matched.get("size").and_then(Value::as_u64).unwrap_or(0);
    let asset_sha256 = matched
        .get("digest")
        .and_then(Value::as_str)
        .and_then(|d| d.strip_prefix("sha256:"))
        .map(str::to_ascii_lowercase);

    Ok(AppReleaseInfo {
        tag_name,
        name,
        published_at,
        html_url,
        asset_name,
        asset_url,
        asset_size,
        asset_sha256,
        transport,
    })
}

fn download_asset_via_gh(tag: &str, asset_name: &str, dest_dir: &Path) -> Result<(), String> {
    let mut cmd = Command::new("gh");
    cmd.args([
        "release",
        "download",
        tag,
        "--repo",
        APP_REPO,
        "--pattern",
        asset_name,
        "--dir",
    ])
    .arg(dest_dir)
    .arg("--clobber");
    hide_console_window(&mut cmd);
    let output = run_command_with_timeout(&mut cmd, GH_TIMEOUT * 4)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("gh release download failed: {}", stderr.trim()));
    }
    Ok(())
}

fn download_via_http(url: &str, dest_file: &Path) -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to build tokio runtime: {e}"))?;
    rt.block_on(async {
        let client = reqwest::Client::builder()
            .user_agent("basalt-ui-updater/0.1")
            .connect_timeout(Duration::from_secs(15))
            .timeout(HTTP_DOWNLOAD_TIMEOUT)
            .build()
            .map_err(|e| format!("http client build failed: {e}"))?;
        let resp = client.get(url).send().await.map_err(|e| {
            if e.is_timeout() {
                format!(
                    "download timed out after {}s",
                    HTTP_DOWNLOAD_TIMEOUT.as_secs()
                )
            } else {
                format!("download request failed: {e}")
            }
        })?;
        if !resp.status().is_success() {
            return Err(format!("download returned HTTP {}", resp.status()));
        }
        let bytes = resp
            .bytes()
            .await
            .map_err(|e| format!("failed to read download body: {e}"))?;
        fs::write(dest_file, &bytes).map_err(|e| format!("failed to write archive: {e}"))
    })
}

fn sha256_file(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path).map_err(|e| format!("failed to open archive: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("failed to hash archive: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

fn extract_archive(archive: &Path, dest_dir: &Path) -> Result<(), String> {
    let is_zip = archive
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"));

    #[cfg(windows)]
    if is_zip {
        // PowerShell `-Command` does not expose trailing arguments as `$args`; pass the
        // archive/destination paths through environment variables so spaces/quotes are safe.
        let mut cmd = Command::new("powershell.exe");
        cmd.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Expand-Archive -LiteralPath $env:BASALT_UI_UPDATE_ARCHIVE -DestinationPath $env:BASALT_UI_UPDATE_DEST -Force",
        ])
        .env("BASALT_UI_UPDATE_ARCHIVE", archive)
        .env("BASALT_UI_UPDATE_DEST", dest_dir);
        hide_console_window(&mut cmd);
        let output = run_command_with_timeout(&mut cmd, Duration::from_secs(120))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!("Expand-Archive failed: {}", stderr.trim()));
        }
        return Ok(());
    }

    let mut cmd = Command::new("tar");
    if is_zip {
        cmd.arg("-xf").arg(archive).arg("-C").arg(dest_dir);
    } else {
        cmd.arg("-xzf").arg(archive).arg("-C").arg(dest_dir);
    }
    hide_console_window(&mut cmd);
    let output = run_command_with_timeout(&mut cmd, Duration::from_secs(120))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("archive extraction failed: {}", stderr.trim()));
    }
    Ok(())
}

fn find_extracted_exe(root: &Path) -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        "basalt-ui.exe"
    } else {
        "basalt-ui"
    };
    let direct = root.join(exe_name);
    if direct.is_file() {
        return Some(direct);
    }
    let entries = fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_extracted_exe(&path) {
                return Some(found);
            }
        } else if path.file_name().and_then(std::ffi::OsStr::to_str) == Some(exe_name) {
            return Some(path);
        }
    }
    None
}

#[cfg(windows)]
fn hide_console_window(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    cmd.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console_window(_cmd: &mut Command) {}

#[cfg(test)]
mod tests {
    use super::{app_version_is_newer, parse_app_release_json};
    use crate::updater::ReleaseTransport;
    use serde_json::json;

    #[test]
    fn dev_build_update_ordering() {
        assert!(app_version_is_newer("0.1.0-dev.12", "v0.1.0"));
        assert!(!app_version_is_newer("0.1.0", "v0.1.0"));
        assert!(!app_version_is_newer("0.2.0-dev.1", "v0.1.0"));
        assert!(app_version_is_newer("0.1.1-dev.1", "v0.2.0"));
        assert!(app_version_is_newer("0.2.0-dev.12", "v0.2.0"));
        assert!(!app_version_is_newer("0.2.0-dev.12", "v0.2.0-dev.12"));
        assert!(app_version_is_newer("0.2.0-dev.11", "v0.2.0-dev.12"));
    }

    #[test]
    fn parses_rest_api_release_with_portable_asset() {
        let value = json!({
            "tag_name": "v0.2.0",
            "name": "Basalt UI v0.2.0",
            "published_at": "2026-12-20T00:00:00Z",
            "html_url": "https://github.com/yegetables/basalt-ui/releases/tag/v0.2.0",
            "assets": [
                {
                    "name": "basalt-ui-v0.2.0-windows-x64.msi",
                    "size": 100,
                    "browser_download_url": "https://example.test/app.msi"
                },
                {
                    "name": "basalt-ui-v0.2.0-windows-x64-portable.zip",
                    "size": 200,
                    "browser_download_url": "https://example.test/app.zip",
                    "digest": "sha256:ABCDEF"
                }
            ]
        });
        let info = parse_app_release_json(&value, ReleaseTransport::HttpApi).expect("parse");
        assert_eq!(info.tag_name, "v0.2.0");
        assert_eq!(info.asset_name, "basalt-ui-v0.2.0-windows-x64-portable.zip");
        assert_eq!(info.asset_url, "https://example.test/app.zip");
        assert_eq!(info.asset_sha256.as_deref(), Some("abcdef"));
    }

    #[test]
    fn rejects_release_without_portable_asset() {
        let value = json!({
            "tag_name": "v0.2.0",
            "assets": [{ "name": "basalt-ui-v0.2.0-windows-x64.msi" }]
        });
        assert!(parse_app_release_json(&value, ReleaseTransport::GhCli).is_err());
    }
}
