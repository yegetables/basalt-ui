//! Basalt engine release update checker and downloader (`jesdga95/basalt`).
//!
//! Prefers the local `gh` CLI (`gh release view` / `gh release download`) so authenticated
//! users bypass anonymous `api.github.com` rate limits and automatically reuse their CLI
//! proxy settings. Falls back cleanly to direct HTTPS via `reqwest` when `gh` is absent or
//! unavailable.
//!
//! Supports both installation layouts automatically:
//! - **Versioned sibling directory** (e.g. `D:\tools\Basalt\basalt-v0.7.3-windows-x64\`):
//!   installs the new release into a sibling folder (`basalt-v0.7.4-windows-x64\`) without
//!   touching the running old version, enabling zero-friction rollback.
//! - **In-place overwrite directory** (e.g. `D:\tools\basalt\`): stages into a temporary
//!   directory, preserves `.venv/`, `*.json`, and `data/profiles/`, backs up the previous
//!   `bin/` folder, and replaces program files safely.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::release_manifest::{
    archive_stem, basalt_install_root, manifest_urls_from_assets, prepare_manifest_asset,
    sha256_file_hex, target_asset_suffix, validate_asset_file,
};
use serde_json::Value;

/// Upstream GitHub repository hosting official Basalt releases.
pub const BASALT_REPO: &str = "jesdga95/basalt";

/// Maximum time allowed for a single `gh` CLI metadata call.
const GH_METADATA_TIMEOUT: Duration = Duration::from_secs(25);

/// Maximum time allowed for `gh release download`.
const GH_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(100);

/// Maximum time allowed for a GitHub API metadata request.
const HTTP_API_TIMEOUT: Duration = Duration::from_secs(20);

/// Maximum time allowed for downloading a release archive over HTTPS.
const HTTP_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(180);

/// Transport channel used to query/download a GitHub release.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReleaseTransport {
    /// Local `gh` CLI (`gh release view` / `gh release download`).
    GhCli,
    /// Direct HTTPS requests via `reqwest`.
    HttpApi,
}

impl ReleaseTransport {
    /// Short display label for UI badges.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::GhCli => "gh CLI",
            Self::HttpApi => "HTTP",
        }
    }
}

/// Metadata for the latest upstream Basalt release matching this host OS/architecture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BasaltReleaseInfo {
    /// Release tag, e.g. `v0.7.4`.
    pub tag_name: String,
    /// Human-readable release title, e.g. `Basalt 0.7.4`.
    pub name: String,
    /// ISO-8601 publication timestamp.
    pub published_at: String,
    /// Release page URL on GitHub.
    pub html_url: String,
    /// Matched archive file name, e.g. `basalt-v0.7.4-windows-x64.zip`.
    pub asset_name: String,
    /// Direct HTTPS download URL for the matched asset.
    pub asset_url: String,
    /// Asset file size in bytes.
    pub asset_size: u64,
    /// Optional lowercase hex SHA-256 digest published by GitHub.
    pub asset_sha256: Option<String>,
    /// Download URL for the signed `release.json` manifest, when the release publishes one.
    pub manifest_url: Option<String>,
    /// Download URL for the `release.json.minisig` signature, when the release publishes one.
    pub manifest_signature_url: Option<String>,
    /// Transport used to fetch this release metadata.
    pub transport: ReleaseTransport,
}

/// Detected target installation layout for a Basalt engine update.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UpdateLayout {
    /// Versioned sibling directory under `parent_dir` (e.g. `D:\tools\Basalt\basalt-v0.7.3-windows-x64`).
    VersionedSibling {
        /// Shared parent folder containing versioned Basalt subfolders.
        parent_dir: PathBuf,
        /// Currently active versioned folder.
        current_dir: PathBuf,
    },
    /// Fixed directory where program files are updated in-place while preserving `.venv/` and configs.
    InPlaceOverwrite {
        /// Root folder of the Basalt installation.
        root_dir: PathBuf,
    },
    /// Managed portable directory (`data/engines/`), installing each release into a versioned subfolder.
    PortableManaged {
        /// `data/engines/` directory.
        engines_dir: PathBuf,
    },
}

/// Transport & mirror preferences passed to Basalt release check and download helpers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GithubMirrorOptions {
    /// Prefer local `gh` CLI when installed.
    pub prefer_gh_cli: bool,
    /// Optional `<mirror>/<official_url>` prefix (e.g. `https://gh-proxy.com`) tried before direct HTTPS.
    pub mirror_prefix: Option<String>,
}

/// Builds ordered download URLs for an official GitHub asset: mirror prefix first (if configured),
/// then the official URL last as guaranteed fallback.
#[must_use]
pub fn build_github_download_urls(official_url: &str, mirror_prefix: Option<&str>) -> Vec<String> {
    let mut urls = Vec::new();
    if let Some(prefix) = mirror_prefix
        .map(|s| s.trim().trim_end_matches('/'))
        .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
    {
        urls.push(format!("{prefix}/{official_url}"));
    }
    urls.push(official_url.to_owned());
    urls
}

/// Result of checking upstream Basalt releases against the currently installed version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpdateCheckResult {
    /// Detected local Basalt version string (e.g. `v0.7.3`), if known.
    pub current_version: Option<String>,
    /// Latest upstream release info.
    pub latest: BasaltReleaseInfo,
    /// `true` when `latest.tag_name` is strictly newer than `current_version` (or `current_version` is unknown).
    pub update_available: bool,
    /// Explicit explanation if `gh` CLI was preferred but unavailable and fell back to HTTP.
    pub fallback_reason: Option<String>,
}

/// Outcome of a completed Basalt download & installation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstalledBasalt {
    /// Installed release tag.
    pub tag_name: String,
    /// Root folder of the installed/updated Basalt release.
    pub install_dir: PathBuf,
    /// Full path to the installed `basalt.exe` / `basalt` binary.
    pub executable: PathBuf,
    /// Transport used to download the archive.
    pub transport: ReleaseTransport,
    /// `true` if installed into a new sibling directory (old running process untouched).
    pub is_new_sibling_dir: bool,
    /// Explicit fallback note if `gh` CLI or primary mirror fell back to another channel.
    pub fallback_reason: Option<String>,
    /// `true` when the signed release manifest and archive digest were verified.
    pub manifest_verified: bool,
    /// Lowest NVIDIA driver major version from the verified manifest, if present.
    pub min_driver: Option<u32>,
    /// CUDA toolkit version of the installed archive from the verified manifest, if present.
    pub cuda_version: Option<String>,
}

/// Extracts a `(major, minor, patch)` tuple from strings like `"v0.7.3"`, `"Basalt 0.7.3"`,
/// or `"basalt-v0.7.3-windows-x64"`.
#[must_use]
pub fn parse_semver_triplet(raw: &str) -> Option<(u32, u32, u32)> {
    let bytes = raw.as_bytes();
    for start in 0..bytes.len() {
        if !bytes[start].is_ascii_digit() {
            continue;
        }
        let slice = &raw[start..];
        let mut parts = slice.split('.');
        let major_s = parts.next()?;
        let minor_s = parts.next()?;
        let patch_raw = parts.next()?;
        let patch_s: String = patch_raw.chars().take_while(char::is_ascii_digit).collect();
        if major_s.chars().all(|c| c.is_ascii_digit())
            && minor_s.chars().all(|c| c.is_ascii_digit())
            && !patch_s.is_empty()
            && let (Ok(maj), Ok(min), Ok(pat)) = (
                major_s.parse::<u32>(),
                minor_s.parse::<u32>(),
                patch_s.parse::<u32>(),
            )
        {
            return Some((maj, min, pat));
        }
    }
    None
}

/// Infers the installed Basalt version string from an explicit `probed_version` or from
/// the engine directory name (e.g. `basalt-v0.7.3-windows-x64` -> `v0.7.3`).
#[must_use]
pub fn infer_local_version(
    exe_path: Option<&Path>,
    probed_version: Option<&str>,
) -> Option<String> {
    if let Some(v) = probed_version.and_then(parse_semver_triplet) {
        return Some(format!("v{}.{}.{}", v.0, v.1, v.2));
    }
    let exe = exe_path?;
    let root = basalt_install_root(exe)?;
    let dir_name = root.file_name()?.to_str()?;
    let (maj, min, pat) = parse_semver_triplet(dir_name)?;
    Some(format!("v{maj}.{min}.{pat}"))
}

/// Returns `true` when `latest_tag` is strictly newer than `current_version`.
#[must_use]
pub fn is_newer_version(current_version: Option<&str>, latest_tag: &str) -> bool {
    let Some(latest) = parse_semver_triplet(latest_tag) else {
        return false;
    };
    let Some(current) = current_version.and_then(parse_semver_triplet) else {
        return true;
    };
    latest > current
}

/// Automatically detects whether the user organizes Basalt in versioned sibling folders
/// (e.g. `D:\tools\Basalt\basalt-v0.7.3-windows-x64`) or a single in-place folder.
#[must_use]
pub fn detect_update_layout(exe_path: Option<&Path>, fallback_engines_dir: &Path) -> UpdateLayout {
    let Some(exe) = exe_path.filter(|p| !p.as_os_str().is_empty()) else {
        return UpdateLayout::PortableManaged {
            engines_dir: fallback_engines_dir.to_path_buf(),
        };
    };

    let Some(root) = basalt_install_root(exe) else {
        return UpdateLayout::PortableManaged {
            engines_dir: fallback_engines_dir.to_path_buf(),
        };
    };
    let dir_name = root
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or_default();

    if let Some(parent) = root.parent() {
        let dir_has_version = parse_semver_triplet(dir_name).is_some();
        let has_versioned_sibling = fs::read_dir(parent).is_ok_and(|entries| {
            entries.filter_map(Result::ok).any(|entry| {
                let p = entry.path();
                p != root
                    && p.is_dir()
                    && p.file_name()
                        .and_then(std::ffi::OsStr::to_str)
                        .is_some_and(|n| {
                            n.to_ascii_lowercase().contains("basalt")
                                && parse_semver_triplet(n).is_some()
                        })
            })
        });
        if dir_has_version || has_versioned_sibling {
            return UpdateLayout::VersionedSibling {
                parent_dir: parent.to_path_buf(),
                current_dir: root,
            };
        }
    }

    UpdateLayout::InPlaceOverwrite { root_dir: root }
}

/// Returns `true` if `gh` CLI is reachable on `PATH`.
#[must_use]
pub fn is_gh_cli_available() -> bool {
    let mut cmd = Command::new("gh");
    cmd.arg("--version");
    hide_console_window(&mut cmd);
    cmd.output().is_ok_and(|out| out.status.success())
}

/// Checks GitHub for the latest Basalt release, honoring `options.prefer_gh_cli` and
/// reporting an explicit `fallback_reason` whenever `gh` is missing or fails.
pub fn check_latest_release(
    current_version: Option<&str>,
    options: &GithubMirrorOptions,
) -> Result<UpdateCheckResult, String> {
    let mut fallback_reason = None;
    let latest = if options.prefer_gh_cli {
        match fetch_latest_via_gh() {
            Ok(info) => info,
            Err(gh_err) => {
                let reason = if is_gh_cli_available() {
                    format!("gh CLI 调用失败（{gh_err}），已回退至 GitHub HTTP API")
                } else {
                    "未检测到 gh 命令，已回退至 GitHub HTTP API".to_owned()
                };
                fallback_reason = Some(reason);
                fetch_latest_via_http()
                    .map_err(|http_err| format!("gh: {gh_err}; http: {http_err}"))?
            }
        }
    } else {
        fetch_latest_via_http()?
    };

    let update_available = is_newer_version(current_version, &latest.tag_name);
    Ok(UpdateCheckResult {
        current_version: current_version.map(ToOwned::to_owned),
        latest,
        update_available,
        fallback_reason,
    })
}

/// Downloads, verifies SHA-256, extracts, and installs `release` according to `layout` and `options`.
#[expect(
    clippy::too_many_lines,
    reason = "sequential staged download, SHA-256 verify, extract, and layout-aware install"
)]
pub fn download_and_install_release(
    release: &BasaltReleaseInfo,
    layout: &UpdateLayout,
    options: &GithubMirrorOptions,
    on_stage: impl Fn(&str),
) -> Result<InstalledBasalt, String> {
    let staging_parent = match layout {
        UpdateLayout::VersionedSibling { parent_dir, .. } => parent_dir.clone(),
        UpdateLayout::InPlaceOverwrite { root_dir } => root_dir.clone(),
        UpdateLayout::PortableManaged { engines_dir } => engines_dir.clone(),
    };
    fs::create_dir_all(&staging_parent)
        .map_err(|e| format!("failed to create target directory: {e}"))?;

    let staging_dir = staging_parent.join(format!(".basalt-update-staging-{}", release.tag_name));
    if staging_dir.exists() {
        let _ = fs::remove_dir_all(&staging_dir);
    }
    fs::create_dir_all(&staging_dir)
        .map_err(|e| format!("failed to create staging directory: {e}"))?;

    let verified_manifest = prepare_manifest_asset(
        &release.tag_name,
        &release.asset_name,
        release.manifest_url.as_deref(),
        release.manifest_signature_url.as_deref(),
        &staging_dir,
        &on_stage,
        &|url, dest| {
            download_asset_with_mirror_fallback(url, options.mirror_prefix.as_deref(), dest)
        },
    )
    .inspect_err(|_| {
        let _ = fs::remove_dir_all(&staging_dir);
    })?;

    let archive_path = staging_dir.join(&release.asset_name);

    on_stage("downloading");
    let mut fallback_reason = None;
    let transport = if options.prefer_gh_cli {
        match download_asset_via_gh(&release.tag_name, &release.asset_name, &staging_dir) {
            Ok(()) if archive_path.is_file() => ReleaseTransport::GhCli,
            Err(gh_err) => {
                let prefix = options.mirror_prefix.as_deref();
                fallback_reason = Some(if is_gh_cli_available() {
                    format!("gh 下载失败（{gh_err}），已回退至 HTTP 通道")
                } else if let Some(m) = prefix {
                    format!("未检测到 gh 命令，已回退至镜像 {m}")
                } else {
                    "未检测到 gh 命令，已回退至 GitHub 直连下载".to_owned()
                });
                download_asset_with_mirror_fallback(&release.asset_url, prefix, &archive_path)
                    .map_err(|http_err| format!("gh: {gh_err}; http: {http_err}"))?;
                ReleaseTransport::HttpApi
            }
            Ok(()) => {
                download_asset_with_mirror_fallback(
                    &release.asset_url,
                    options.mirror_prefix.as_deref(),
                    &archive_path,
                )?;
                ReleaseTransport::HttpApi
            }
        }
    } else {
        download_asset_with_mirror_fallback(
            &release.asset_url,
            options.mirror_prefix.as_deref(),
            &archive_path,
        )?;
        ReleaseTransport::HttpApi
    };

    if let Some(expected_sha) = release.asset_sha256.as_deref() {
        on_stage("verifying");
        let actual = sha256_file_hex(&archive_path)?;
        if !actual.eq_ignore_ascii_case(expected_sha) {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(format!(
                "SHA-256 mismatch for {}: expected {expected_sha}, got {actual}",
                release.asset_name
            ));
        }
    }
    if let Some((asset, _)) = &verified_manifest {
        on_stage("verifying");
        if let Err(err) = validate_asset_file(asset, &archive_path) {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(err.to_string());
        }
    }

    on_stage("extracting");
    let extract_dir = staging_dir.join("extracted");
    fs::create_dir_all(&extract_dir).map_err(|e| format!("failed to create extract dir: {e}"))?;
    extract_archive(&archive_path, &extract_dir)?;

    let payload_root = unwrap_single_top_dir(&extract_dir);

    on_stage("installing");
    let (install_dir, is_new_sibling_dir) = match layout {
        UpdateLayout::VersionedSibling { parent_dir, .. } => {
            let folder_name = archive_stem(&release.asset_name);
            let target = parent_dir.join(folder_name);
            if target.exists() {
                fs::remove_dir_all(&target)
                    .map_err(|e| format!("failed to replace existing {}: {e}", target.display()))?;
            }
            move_or_copy_dir(&payload_root, &target)?;
            (target, true)
        }
        UpdateLayout::PortableManaged { engines_dir } => {
            let folder_name = archive_stem(&release.asset_name);
            let target = engines_dir.join(folder_name);
            if target.exists() {
                fs::remove_dir_all(&target)
                    .map_err(|e| format!("failed to replace existing {}: {e}", target.display()))?;
            }
            move_or_copy_dir(&payload_root, &target)?;
            (target, true)
        }
        UpdateLayout::InPlaceOverwrite { root_dir } => {
            backup_old_bin(root_dir)?;
            copy_dir_preserving_user_data(&payload_root, root_dir)?;
            (root_dir.clone(), false)
        }
    };

    let _ = fs::remove_dir_all(&staging_dir);

    let executable = locate_basalt_executable(&install_dir).ok_or_else(|| {
        format!(
            "extracted archive in {} did not contain basalt executable",
            install_dir.display()
        )
    })?;

    let (manifest_verified, min_driver, cuda_version) = match &verified_manifest {
        Some((asset, min_driver)) => (true, Some(*min_driver), Some(asset.cuda_version.clone())),
        None => (false, None, None),
    };

    Ok(InstalledBasalt {
        tag_name: release.tag_name.clone(),
        install_dir,
        executable,
        transport,
        is_new_sibling_dir,
        fallback_reason,
        manifest_verified,
        min_driver,
        cuda_version,
    })
}

fn download_asset_with_mirror_fallback(
    official_url: &str,
    mirror_prefix: Option<&str>,
    dest_file: &Path,
) -> Result<(), String> {
    let urls = build_github_download_urls(official_url, mirror_prefix);
    let mut last_err = String::new();
    for url in urls {
        match download_asset_via_http(&url, dest_file) {
            Ok(()) => return Ok(()),
            Err(err) => {
                log::warn!("download from {url} failed: {err}");
                last_err = err;
            }
        }
    }
    Err(last_err)
}

fn fetch_latest_via_gh() -> Result<BasaltReleaseInfo, String> {
    let mut cmd = Command::new("gh");
    cmd.args([
        "release",
        "view",
        "--repo",
        BASALT_REPO,
        "--json",
        "tagName,name,publishedAt,url,assets",
    ]);
    hide_console_window(&mut cmd);
    let output = run_command_with_timeout(&mut cmd, GH_METADATA_TIMEOUT)
        .map_err(|e| format!("failed to run gh CLI: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("gh release view failed: {}", stderr.trim()));
    }
    let parsed: Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("invalid gh release JSON: {e}"))?;
    parse_release_json(&parsed, ReleaseTransport::GhCli, target_asset_suffix())
}

fn fetch_latest_via_http() -> Result<BasaltReleaseInfo, String> {
    let url = format!("https://api.github.com/repos/{BASALT_REPO}/releases/latest");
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
    parse_release_json(&body, ReleaseTransport::HttpApi, target_asset_suffix())
}

/// Parses either `gh release view --json` (camelCase) or GitHub REST API (snake_case) JSON.
fn parse_release_json(
    value: &Value,
    transport: ReleaseTransport,
    wanted_suffix: &str,
) -> Result<BasaltReleaseInfo, String> {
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
                .is_some_and(|n| n.ends_with(wanted_suffix))
        })
        .ok_or_else(|| format!("no release asset ending with `{wanted_suffix}` in {tag_name}"))?;

    let asset_name = matched
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    // REST API `url` is the api.github.com asset metadata endpoint (returns JSON unless
    // `Accept: application/octet-stream` is sent); `browser_download_url` is the direct asset.
    // `gh release view --json assets` exposes only `url`, which is already the download URL.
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
    let (manifest_url, manifest_signature_url) = manifest_urls_from_assets(assets);

    Ok(BasaltReleaseInfo {
        tag_name,
        name,
        published_at,
        html_url,
        asset_name,
        asset_url,
        asset_size,
        asset_sha256,
        manifest_url,
        manifest_signature_url,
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
        BASALT_REPO,
        "--pattern",
        asset_name,
        "--dir",
    ])
    .arg(dest_dir)
    .arg("--clobber");
    hide_console_window(&mut cmd);
    let output = run_command_with_timeout(&mut cmd, GH_DOWNLOAD_TIMEOUT)
        .map_err(|e| format!("failed to run gh release download: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("gh release download failed: {}", stderr.trim()));
    }
    Ok(())
}

fn download_asset_via_http(url: &str, dest_file: &Path) -> Result<(), String> {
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
        let output = cmd
            .output()
            .map_err(|e| format!("failed to invoke Expand-Archive: {e}"))?;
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
    let output = cmd
        .output()
        .map_err(|e| format!("failed to invoke tar: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("archive extraction failed: {}", stderr.trim()));
    }
    Ok(())
}

fn unwrap_single_top_dir(extract_dir: &Path) -> PathBuf {
    let entries: Vec<PathBuf> = fs::read_dir(extract_dir)
        .ok()
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    if entries.len() == 1 && entries[0].is_dir() {
        entries[0].clone()
    } else {
        extract_dir.to_path_buf()
    }
}

fn move_or_copy_dir(src: &Path, dst: &Path) -> Result<(), String> {
    if fs::rename(src, dst).is_ok() {
        return Ok(());
    }
    copy_dir_recursive(src, dst)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("mkdir {} failed: {e}", dst.display()))?;
    for entry in fs::read_dir(src).map_err(|e| format!("readdir {} failed: {e}", src.display()))? {
        let entry = entry.map_err(|e| format!("entry error: {e}"))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        if from.is_dir() {
            copy_dir_recursive(&from, &to)?;
        } else {
            fs::copy(&from, &to)
                .map_err(|e| format!("copy {} -> {} failed: {e}", from.display(), to.display()))?;
        }
    }
    Ok(())
}

fn backup_old_bin(root_dir: &Path) -> Result<(), String> {
    let old_bin = root_dir.join("bin");
    if !old_bin.is_dir() {
        return Ok(());
    }
    let backup = root_dir.join(".backup-prev-bin");
    if backup.exists() {
        let _ = fs::remove_dir_all(&backup);
    }
    copy_dir_recursive(&old_bin, &backup)
}

fn copy_dir_preserving_user_data(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| format!("mkdir {} failed: {e}", dst.display()))?;
    for entry in fs::read_dir(src).map_err(|e| format!("readdir {} failed: {e}", src.display()))? {
        let entry = entry.map_err(|e| format!("entry error: {e}"))?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        // Never overwrite user virtualenvs, staging folders, or backups.
        if name_str == ".venv"
            || name_str.starts_with(".basalt-update-staging")
            || name_str.starts_with(".backup-")
        {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        if from.is_dir() {
            copy_dir_preserving_user_data(&from, &to)?;
        } else {
            // Preserve existing user JSON configs in-place.
            if to.exists()
                && to
                    .extension()
                    .and_then(std::ffi::OsStr::to_str)
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            {
                continue;
            }
            fs::copy(&from, &to)
                .map_err(|e| format!("copy {} -> {} failed: {e}", from.display(), to.display()))?;
        }
    }
    Ok(())
}

fn locate_basalt_executable(install_dir: &Path) -> Option<PathBuf> {
    let exe_name = if cfg!(windows) {
        "basalt.exe"
    } else {
        "basalt"
    };
    let in_bin = install_dir.join("bin").join(exe_name);
    if in_bin.is_file() {
        return Some(in_bin);
    }
    let direct = install_dir.join(exe_name);
    if direct.is_file() {
        return Some(direct);
    }
    None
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
    use super::*;

    #[test]
    fn rest_api_asset_prefers_browser_download_url() {
        let value = serde_json::json!({
            "tag_name": "v0.8.0",
            "name": "Basalt 0.8.0",
            "html_url": "https://github.com/jesdga95/basalt/releases/tag/v0.8.0",
            "url": "https://api.github.com/repos/jesdga95/basalt/releases/1",
            "assets": [{
                "name": "basalt-v0.8.0-windows-x64.zip",
                "url": "https://api.github.com/repos/jesdga95/basalt/releases/assets/1",
                "browser_download_url": "https://github.com/jesdga95/basalt/releases/download/v0.8.0/asset.zip",
                "size": 10
            }]
        });
        let info = parse_release_json(&value, ReleaseTransport::HttpApi, "windows-x64.zip")
            .expect("parse rest release");
        assert_eq!(
            info.asset_url,
            "https://github.com/jesdga95/basalt/releases/download/v0.8.0/asset.zip"
        );
        assert_eq!(
            info.html_url,
            "https://github.com/jesdga95/basalt/releases/tag/v0.8.0"
        );
    }

    #[test]
    fn parses_semver_and_compares_versions() {
        assert_eq!(parse_semver_triplet("v0.7.3"), Some((0, 7, 3)));
        assert_eq!(
            parse_semver_triplet("basalt-v0.7.3-windows-x64"),
            Some((0, 7, 3))
        );
        assert_eq!(parse_semver_triplet("Basalt 0.12.1"), Some((0, 12, 1)));
        assert!(is_newer_version(Some("v0.7.3"), "v0.7.4"));
        assert!(!is_newer_version(Some("v0.7.3"), "v0.7.3"));
        assert!(!is_newer_version(Some("v0.8.0"), "v0.7.9"));
        assert!(is_newer_version(None, "v0.7.3"));
    }

    #[test]
    fn detects_versioned_sibling_and_in_place_layouts() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let versioned_exe = tmp
            .path()
            .join("basalt-v0.7.3-windows-x64")
            .join("bin")
            .join("basalt.exe");
        fs::create_dir_all(versioned_exe.parent().expect("bin")).expect("mkdir");
        fs::write(&versioned_exe, b"").expect("touch");

        assert_eq!(
            detect_update_layout(Some(&versioned_exe), tmp.path()),
            UpdateLayout::VersionedSibling {
                parent_dir: tmp.path().to_path_buf(),
                current_dir: tmp.path().join("basalt-v0.7.3-windows-x64"),
            }
        );

        let fixed_parent = tempfile::tempdir().expect("fixed");
        let fixed_exe = fixed_parent
            .path()
            .join("basalt")
            .join("bin")
            .join("basalt.exe");
        fs::create_dir_all(fixed_exe.parent().expect("bin")).expect("mkdir");
        fs::write(&fixed_exe, b"").expect("touch");

        assert_eq!(
            detect_update_layout(Some(&fixed_exe), fixed_parent.path()),
            UpdateLayout::InPlaceOverwrite {
                root_dir: fixed_parent.path().join("basalt"),
            }
        );
    }

    #[test]
    fn parses_gh_cli_and_rest_api_release_json() {
        let gh_json = serde_json::json!({
            "tagName": "v0.7.4",
            "name": "Basalt 0.7.4",
            "publishedAt": "2026-12-14T01:00:00Z",
            "url": "https://github.com/jesdga95/basalt/releases/tag/v0.7.4",
            "assets": [{
                "name": "basalt-v0.7.4-windows-x64.zip",
                "url": "https://github.com/jesdga95/basalt/releases/download/v0.7.4/basalt-v0.7.4-windows-x64.zip",
                "size": 81_000_000,
                "digest": "sha256:ABCDEF"
            }]
        });
        let info = parse_release_json(&gh_json, ReleaseTransport::GhCli, "windows-x64.zip")
            .expect("parse gh json");
        assert_eq!(info.tag_name, "v0.7.4");
        assert_eq!(info.asset_sha256.as_deref(), Some("abcdef"));
        assert_eq!(info.transport, ReleaseTransport::GhCli);
        assert!(info.manifest_url.is_none());
        assert!(info.manifest_signature_url.is_none());
        let with_manifest = serde_json::json!({
            "tag_name": "v0.8.0",
            "assets": [
                {"name": "basalt-v0.8.0-windows-x64.zip", "browser_download_url": "https://example.invalid/zip"},
                {"name": "release.json", "browser_download_url": "https://example.invalid/m"},
                {"name": "release.json.minisig", "url": "https://example.invalid/s"}
            ]
        });
        let info = parse_release_json(&with_manifest, ReleaseTransport::HttpApi, "windows-x64.zip")
            .expect("parse release with manifest");
        assert_eq!(
            info.manifest_url.as_deref(),
            Some("https://example.invalid/m")
        );
        assert_eq!(
            info.manifest_signature_url.as_deref(),
            Some("https://example.invalid/s")
        );
    }
}
