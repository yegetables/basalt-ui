//! Signed release manifest (`release.json` + `release.json.minisig`) verification.
//!
//! Releases of the Basalt engine attach a manifest listing every archive with its size and
//! SHA-256, plus a minisign signature over the manifest. Verifying the signature first and
//! each archive against the manifest second rejects files swapped on the release page or in
//! transit. Older releases without a manifest keep working through the legacy path.

use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use crate::python_env::resolve_basalt_root;
use minisign_verify::{PublicKey, Signature};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Minisign public key pinned for verifying Basalt release manifests.
pub const RELEASE_MANIFEST_PUBLIC_KEY: &str =
    "RWRhA2IaIZdjqpYwsI09d0kn79OedZqql6BE0BIpxuM49IRvLdET+a65";

/// Manifest schema version understood by this module.
pub const SUPPORTED_MANIFEST_SCHEMA: u32 = 1;

/// Release asset name of the manifest itself.
pub const MANIFEST_ASSET_NAME: &str = "release.json";

/// Release asset name of the detached minisign signature.
pub const MANIFEST_SIGNATURE_ASSET_NAME: &str = "release.json.minisig";

/// Upper bound for a plausible release archive size (8 GiB).
const MAX_ASSET_SIZE: u64 = 8 * 1024 * 1024 * 1024;

/// Typed failures while verifying or validating a release manifest.
#[derive(Debug, thiserror::Error)]
pub enum ManifestError {
    /// The pinned or supplied minisign public key could not be decoded.
    #[error("invalid manifest public key: {0}")]
    InvalidPublicKey(String),
    /// The detached signature bytes are not valid UTF-8 or minisign syntax.
    #[error("invalid manifest signature encoding: {0}")]
    InvalidSignatureEncoding(String),
    /// The signature did not verify against the manifest bytes.
    #[error("manifest signature verification failed: {0}")]
    SignatureVerification(String),
    /// The manifest bytes are not valid JSON matching the schema shape.
    #[error("invalid manifest JSON: {0}")]
    InvalidJson(#[from] serde_json::Error),
    /// The manifest declares a schema version this reader does not know.
    #[error("unsupported release manifest schema {0} (expected {SUPPORTED_MANIFEST_SCHEMA})")]
    UnsupportedSchema(u32),
    /// A manifest field failed semantic validation.
    #[error("invalid release manifest: {0}")]
    InvalidManifest(String),
    /// The manifest does not describe the release being installed.
    #[error("release manifest mismatch: {0}")]
    ReleaseMismatch(String),
    /// The downloaded archive did not match the manifest size.
    #[error("size mismatch for {asset}: manifest says {expected} bytes, downloaded {actual} bytes")]
    SizeMismatch {
        /// Asset file name.
        asset: String,
        /// Size recorded in the manifest.
        expected: u64,
        /// Size of the downloaded file.
        actual: u64,
    },
    /// The downloaded archive did not match the manifest SHA-256.
    #[error("SHA-256 mismatch for {asset}: manifest says {expected}, downloaded {actual}")]
    Sha256Mismatch {
        /// Asset file name.
        asset: String,
        /// Digest recorded in the manifest.
        expected: String,
        /// Digest of the downloaded file.
        actual: String,
    },
    /// Reading the downloaded archive or its metadata failed.
    #[error("failed to verify {asset}: {reason}")]
    Io {
        /// Asset file name.
        asset: String,
        /// Underlying I/O failure.
        reason: String,
    },
}

/// One archive entry in a release manifest.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ManifestAsset {
    /// Archive file name, e.g. `basalt-v0.8.0-windows-x64.zip`.
    pub name: String,
    /// Target platform identifier, e.g. `windows-x64`.
    pub platform: String,
    /// Archive size in bytes.
    pub size: u64,
    /// Lowercase hex SHA-256 of the archive.
    pub sha256: String,
    /// CUDA toolkit version the archive was built with.
    #[serde(default)]
    pub cuda_version: String,
}

/// Parsed `release.json` manifest.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ReleaseManifest {
    /// Manifest format version; only [`SUPPORTED_MANIFEST_SCHEMA`] is accepted.
    pub schema: u32,
    /// Release version without the leading `v`, e.g. `0.8.0`.
    pub version: String,
    /// Release tag, e.g. `v0.8.0`.
    pub tag: String,
    /// Commit the release tag points to (40 hex digits).
    pub commit: String,
    /// Lowest NVIDIA driver major version the archives run on.
    pub min_driver: u32,
    /// Archive entries, one per attached archive.
    pub assets: Vec<ManifestAsset>,
}

impl ReleaseManifest {
    /// Returns the archive entry for `platform`, if the manifest lists one.
    #[must_use]
    pub fn asset_for_platform(&self, platform: &str) -> Option<&ManifestAsset> {
        self.assets
            .iter()
            .find(|asset| asset.platform.eq_ignore_ascii_case(platform))
    }

    /// Checks that this manifest describes `release_tag` (e.g. `v0.8.0`).
    pub fn validate_for_release(&self, release_tag: &str) -> Result<(), ManifestError> {
        let expected_version = release_tag.trim_start_matches('v');
        if self.tag != release_tag {
            return Err(ManifestError::ReleaseMismatch(format!(
                "manifest tag {} does not match release tag {release_tag}",
                self.tag
            )));
        }
        if self.version != expected_version {
            return Err(ManifestError::ReleaseMismatch(format!(
                "manifest version {} does not match release tag {release_tag}",
                self.version
            )));
        }
        Ok(())
    }
}

/// Parses and semantically validates unsigned manifest bytes.
pub fn parse_manifest(manifest_bytes: &[u8]) -> Result<ReleaseManifest, ManifestError> {
    let manifest: ReleaseManifest = serde_json::from_slice(manifest_bytes)?;
    validate_manifest(&manifest)?;
    Ok(manifest)
}

/// Verifies the minisign signature over `manifest_bytes`, then parses and validates the manifest.
pub fn verify_manifest_signature(
    manifest_bytes: &[u8],
    signature_bytes: &[u8],
    public_key: &str,
) -> Result<ReleaseManifest, ManifestError> {
    let key = PublicKey::from_base64(public_key.trim())
        .map_err(|e| ManifestError::InvalidPublicKey(e.to_string()))?;
    let signature_text = std::str::from_utf8(signature_bytes)
        .map_err(|e| ManifestError::InvalidSignatureEncoding(e.to_string()))?;
    let signature = Signature::decode(signature_text)
        .map_err(|e| ManifestError::InvalidSignatureEncoding(e.to_string()))?;
    key.verify(manifest_bytes, &signature, false)
        .map_err(|e| ManifestError::SignatureVerification(e.to_string()))?;
    parse_manifest(manifest_bytes)
}

/// Checks that a downloaded archive matches the manifest's size and SHA-256.
pub fn validate_asset_file(asset: &ManifestAsset, path: &Path) -> Result<(), ManifestError> {
    let io_err = |reason: String| ManifestError::Io {
        asset: asset.name.clone(),
        reason,
    };
    let metadata = fs::metadata(path).map_err(|e| io_err(e.to_string()))?;
    let actual_size = metadata.len();
    if actual_size != asset.size {
        return Err(ManifestError::SizeMismatch {
            asset: asset.name.clone(),
            expected: asset.size,
            actual: actual_size,
        });
    }
    let actual_sha = sha256_file_hex(path).map_err(io_err)?;
    if !actual_sha.eq_ignore_ascii_case(&asset.sha256) {
        return Err(ManifestError::Sha256Mismatch {
            asset: asset.name.clone(),
            expected: asset.sha256.clone(),
            actual: actual_sha,
        });
    }
    Ok(())
}

/// Computes the lowercase hex SHA-256 of a file.
pub fn sha256_file_hex(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path).map_err(|e| format!("failed to open file: {e}"))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("failed to hash file: {e}"))?;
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

/// Extracts the manifest and signature download URLs from a GitHub release assets array.
#[must_use]
pub fn manifest_urls_from_assets(assets: &[Value]) -> (Option<String>, Option<String>) {
    let find = |wanted: &str| {
        assets
            .iter()
            .find(|asset| asset.get("name").and_then(Value::as_str) == Some(wanted))
            .and_then(|asset| {
                asset
                    .get("browser_download_url")
                    .or_else(|| asset.get("url"))
                    .and_then(Value::as_str)
                    .filter(|url| !url.is_empty())
                    .map(ToOwned::to_owned)
            })
    };
    (
        find(MANIFEST_ASSET_NAME),
        find(MANIFEST_SIGNATURE_ASSET_NAME),
    )
}

/// Strips an archive extension (`.zip`, `.tar.gz`) from a release asset name.
#[must_use]
pub(crate) fn archive_stem(asset_name: &str) -> String {
    if let Some(stem) = asset_name.strip_suffix(".tar.gz") {
        stem.to_owned()
    } else if let Some(stem) = asset_name.strip_suffix(".zip") {
        stem.to_owned()
    } else {
        asset_name.to_owned()
    }
}

/// Archive name suffix expected for the host platform, e.g. `windows-x64.zip`.
#[must_use]
pub(crate) fn target_asset_suffix() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "aarch64") => "windows-arm64.zip",
        ("windows", _) => "windows-x64.zip",
        ("linux", "aarch64") => "linux-arm64.tar.gz",
        _ => "linux-x64.tar.gz",
    }
}

/// Platform identifier of the host this binary is running on, matching manifest `platform` values.
#[must_use]
pub fn host_platform() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "aarch64") => "windows-arm64",
        ("windows", _) => "windows-x64",
        ("linux", "aarch64") => "linux-arm64",
        _ => "linux-x64",
    }
}

fn validate_manifest(manifest: &ReleaseManifest) -> Result<(), ManifestError> {
    if manifest.schema != SUPPORTED_MANIFEST_SCHEMA {
        return Err(ManifestError::UnsupportedSchema(manifest.schema));
    }
    if manifest.version.is_empty() || manifest.tag.is_empty() {
        return Err(ManifestError::InvalidManifest(
            "version and tag must not be empty".to_owned(),
        ));
    }
    if !is_hex_len(&manifest.commit, 40) {
        return Err(ManifestError::InvalidManifest(format!(
            "commit must be 40 hex digits, got {:?}",
            manifest.commit
        )));
    }
    if manifest.min_driver == 0 {
        return Err(ManifestError::InvalidManifest(
            "min_driver must be greater than zero".to_owned(),
        ));
    }
    if manifest.assets.is_empty() {
        return Err(ManifestError::InvalidManifest(
            "assets must not be empty".to_owned(),
        ));
    }
    for asset in &manifest.assets {
        validate_asset_entry(asset)?;
    }
    Ok(())
}

fn validate_asset_entry(asset: &ManifestAsset) -> Result<(), ManifestError> {
    if asset.name.is_empty() || asset.platform.is_empty() {
        return Err(ManifestError::InvalidManifest(
            "asset name and platform must not be empty".to_owned(),
        ));
    }
    if asset.size == 0 || asset.size > MAX_ASSET_SIZE {
        return Err(ManifestError::InvalidManifest(format!(
            "asset {} has implausible size {}",
            asset.name, asset.size
        )));
    }
    if !is_hex_len(&asset.sha256, 64) {
        return Err(ManifestError::InvalidManifest(format!(
            "asset {} sha256 must be 64 hex digits",
            asset.name
        )));
    }
    Ok(())
}

fn is_hex_len(value: &str, expected_len: usize) -> bool {
    value.len() == expected_len && value.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Resolves the root installation directory of a Basalt executable (e.g.
/// `D:\tools\Basalt\basalt-v0.7.3-windows-x64\bin\basalt.exe` ->
/// `D:\tools\Basalt\basalt-v0.7.3-windows-x64`), recognizing `requirements.txt`,
/// `pyproject.toml`, or `uv.lock` as root markers.
pub(crate) fn basalt_install_root(exe: &Path) -> Option<PathBuf> {
    if let Some(root) = resolve_basalt_root(exe) {
        return Some(root);
    }
    let start = if exe.is_dir() { exe } else { exe.parent()? };
    if has_basalt_root_marker(start) {
        return Some(start.to_path_buf());
    }
    if let Some(parent) = start.parent()
        && has_basalt_root_marker(parent)
    {
        return Some(parent.to_path_buf());
    }
    if exe.is_dir() {
        return Some(exe.to_path_buf());
    }
    if start
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|n| n.eq_ignore_ascii_case("bin"))
        && let Some(grand) = start.parent()
    {
        return Some(grand.to_path_buf());
    }
    Some(start.to_path_buf())
}

fn has_basalt_root_marker(dir: &Path) -> bool {
    ["requirements.txt", "pyproject.toml", "uv.lock"]
        .iter()
        .any(|marker| dir.join(marker).is_file())
}

/// Downloads and verifies `release.json` + `release.json.minisig` before any archive download.
/// Returns `None` for legacy releases that publish neither manifest asset.
pub(crate) fn prepare_manifest_asset(
    release_tag: &str,
    release_asset_name: &str,
    manifest_url: Option<&str>,
    signature_url: Option<&str>,
    staging_dir: &Path,
    on_stage: &impl Fn(&str),
    download: &impl Fn(&str, &Path) -> Result<(), String>,
) -> Result<Option<(ManifestAsset, u32)>, String> {
    let (Some(manifest_url), Some(signature_url)) = (manifest_url, signature_url) else {
        if manifest_url.is_some() || signature_url.is_some() {
            return Err(format!(
                "release {release_tag} publishes only one of {MANIFEST_ASSET_NAME} and {MANIFEST_SIGNATURE_ASSET_NAME}"
            ));
        }
        return Ok(None);
    };

    on_stage("verifying-manifest");
    let manifest_path = staging_dir.join(MANIFEST_ASSET_NAME);
    let signature_path = staging_dir.join(MANIFEST_SIGNATURE_ASSET_NAME);
    download(manifest_url, &manifest_path)
        .map_err(|e| format!("failed to download release manifest: {e}"))?;
    download(signature_url, &signature_path)
        .map_err(|e| format!("failed to download manifest signature: {e}"))?;
    let manifest_bytes =
        fs::read(&manifest_path).map_err(|e| format!("failed to read release manifest: {e}"))?;
    let signature_bytes =
        fs::read(&signature_path).map_err(|e| format!("failed to read manifest signature: {e}"))?;
    let manifest = verify_manifest_signature(
        &manifest_bytes,
        &signature_bytes,
        RELEASE_MANIFEST_PUBLIC_KEY,
    )
    .map_err(|e| format!("release manifest verification failed: {e}"))?;
    manifest
        .validate_for_release(release_tag)
        .map_err(|e| format!("release manifest verification failed: {e}"))?;
    let platform = host_platform();
    let asset = manifest
        .asset_for_platform(platform)
        .ok_or_else(|| format!("release manifest has no asset for platform {platform}"))?;
    if asset.name != release_asset_name {
        return Err(format!(
            "release manifest asset {} does not match release asset {release_asset_name}",
            asset.name
        ));
    }
    Ok(Some((asset.clone(), manifest.min_driver)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const V080_MANIFEST: &[u8] = include_bytes!("../tests/fixtures/basalt-v0.8.0-release.json");
    const V080_SIGNATURE: &[u8] =
        include_bytes!("../tests/fixtures/basalt-v0.8.0-release.json.minisig");
    const OTHER_PUBLIC_KEY: &str = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";

    fn temp_asset(name: &str, content: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(name);
        fs::write(&path, content).expect("write asset");
        (dir, path)
    }

    #[test]
    fn verifies_and_parses_real_v080_manifest() {
        let manifest =
            verify_manifest_signature(V080_MANIFEST, V080_SIGNATURE, RELEASE_MANIFEST_PUBLIC_KEY)
                .expect("verify v0.8.0 manifest");
        assert_eq!(manifest.schema, 1);
        assert_eq!(manifest.version, "0.8.0");
        assert_eq!(manifest.tag, "v0.8.0");
        assert_eq!(manifest.commit, "bb70ebecd4fa0a0413aceaa42922f36b3fe810b7");
        assert_eq!(manifest.min_driver, 580);
        assert_eq!(manifest.assets.len(), 4);
        let win = manifest
            .asset_for_platform("windows-x64")
            .expect("windows-x64 asset");
        assert_eq!(win.name, "basalt-v0.8.0-windows-x64.zip");
        assert_eq!(win.size, 91_517_185);
        assert_eq!(
            win.sha256,
            "2fdcc6b2a0644152b075539fbabb11671398afb20a45163283024eed8b5a26bd"
        );
        assert_eq!(win.cuda_version, "13.0.2");
        assert!(manifest.asset_for_platform("plan9-x64").is_none());
        manifest
            .validate_for_release("v0.8.0")
            .expect("matching tag");
    }

    #[test]
    fn rejects_tampered_manifest_bytes() {
        let mut tampered = V080_MANIFEST.to_vec();
        let needle = b"0.8.0";
        let pos = tampered
            .windows(needle.len())
            .position(|w| w == needle)
            .expect("version in fixture");
        tampered[pos..pos + needle.len()].copy_from_slice(b"0.9.0");
        let err = verify_manifest_signature(&tampered, V080_SIGNATURE, RELEASE_MANIFEST_PUBLIC_KEY)
            .expect_err("tampered manifest must fail");
        assert!(matches!(err, ManifestError::SignatureVerification(_)));
    }

    #[test]
    fn rejects_wrong_public_key_and_bad_signature() {
        let err = verify_manifest_signature(V080_MANIFEST, V080_SIGNATURE, OTHER_PUBLIC_KEY)
            .expect_err("wrong key must fail");
        assert!(matches!(
            err,
            ManifestError::SignatureVerification(_) | ManifestError::InvalidPublicKey(_)
        ));

        let mut tampered_sig = V080_SIGNATURE.to_vec();
        let last = tampered_sig
            .iter()
            .rposition(u8::is_ascii_alphanumeric)
            .expect("signature body");
        tampered_sig[last] = if tampered_sig[last] == b'A' {
            b'B'
        } else {
            b'A'
        };
        let err =
            verify_manifest_signature(V080_MANIFEST, &tampered_sig, RELEASE_MANIFEST_PUBLIC_KEY)
                .expect_err("tampered signature must fail");
        assert!(matches!(
            err,
            ManifestError::SignatureVerification(_) | ManifestError::InvalidSignatureEncoding(_)
        ));

        let err = verify_manifest_signature(
            V080_MANIFEST,
            b"not a signature",
            RELEASE_MANIFEST_PUBLIC_KEY,
        )
        .expect_err("garbage signature must fail");
        assert!(matches!(err, ManifestError::InvalidSignatureEncoding(_)));

        let err = verify_manifest_signature(V080_MANIFEST, V080_SIGNATURE, "%%%")
            .expect_err("garbage key must fail");
        assert!(matches!(err, ManifestError::InvalidPublicKey(_)));
    }

    #[test]
    fn rejects_unknown_schema_and_invalid_fields() {
        let mut value: Value = serde_json::from_slice(V080_MANIFEST).expect("fixture json");
        value["schema"] = Value::from(2);
        let bytes = serde_json::to_vec(&value).expect("encode");
        let err = parse_manifest(&bytes).expect_err("schema 2 must fail");
        assert!(matches!(err, ManifestError::UnsupportedSchema(2)));

        let mut bad_sha = value.clone();
        bad_sha["schema"] = Value::from(1);
        bad_sha["assets"][0]["sha256"] = Value::from("abcd");
        let err = parse_manifest(&serde_json::to_vec(&bad_sha).expect("encode"))
            .expect_err("short sha must fail");
        assert!(matches!(err, ManifestError::InvalidManifest(_)));

        let mut bad_size = value.clone();
        bad_size["schema"] = Value::from(1);
        bad_size["assets"][0]["size"] = Value::from(0);
        let err = parse_manifest(&serde_json::to_vec(&bad_size).expect("encode"))
            .expect_err("zero size must fail");
        assert!(matches!(err, ManifestError::InvalidManifest(_)));

        let mut bad_commit = value.clone();
        bad_commit["schema"] = Value::from(1);
        bad_commit["commit"] = Value::from("not-a-commit");
        let err = parse_manifest(&serde_json::to_vec(&bad_commit).expect("encode"))
            .expect_err("bad commit must fail");
        assert!(matches!(err, ManifestError::InvalidManifest(_)));

        let manifest = parse_manifest(V080_MANIFEST).expect("valid fixture");
        let err = manifest
            .validate_for_release("v0.8.1")
            .expect_err("tag mismatch must fail");
        assert!(matches!(err, ManifestError::ReleaseMismatch(_)));
    }

    #[test]
    fn validates_asset_size_and_sha256() {
        let content = b"basalt archive bytes";
        let digest = {
            let mut h = Sha256::new();
            h.update(content);
            h.finalize().iter().fold(String::new(), |mut acc, b| {
                use std::fmt::Write as _;
                let _ = write!(acc, "{b:02x}");
                acc
            })
        };
        let asset = ManifestAsset {
            name: "basalt-test.zip".to_owned(),
            platform: "windows-x64".to_owned(),
            size: content.len() as u64,
            sha256: digest,
            cuda_version: "13.0.2".to_owned(),
        };
        let (_dir, path) = temp_asset(&asset.name, content);
        validate_asset_file(&asset, &path).expect("matching asset");

        let (_dir2, short_path) = temp_asset(&asset.name, b"short");
        let err = validate_asset_file(&asset, &short_path).expect_err("size mismatch");
        assert!(matches!(err, ManifestError::SizeMismatch { .. }));

        let err = validate_asset_file(
            &ManifestAsset {
                sha256: "0".repeat(64),
                ..asset
            },
            &path,
        )
        .expect_err("sha mismatch");
        assert!(matches!(err, ManifestError::Sha256Mismatch { .. }));
    }

    #[test]
    fn prepare_manifest_asset_handles_legacy_and_incomplete_pairs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let noop = |_: &str, _: &Path| Ok(());
        let legacy = prepare_manifest_asset(
            "v0.7.3",
            "basalt-v0.7.3-windows-x64.zip",
            None,
            None,
            dir.path(),
            &|_| {},
            &noop,
        )
        .expect("legacy release allowed");
        assert!(legacy.is_none());
        let incomplete = prepare_manifest_asset(
            "v0.8.0",
            "basalt-v0.8.0-windows-x64.zip",
            Some("https://example.invalid/release.json"),
            None,
            dir.path(),
            &|_| {},
            &noop,
        );
        assert!(incomplete.is_err());
    }

    #[test]
    fn recognizes_pyproject_and_uv_lock_root_markers() {
        for marker in ["pyproject.toml", "uv.lock"] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let root = tmp.path().join("basalt-v0.8.0-windows-x64");
            let exe = root.join("bin").join("basalt.exe");
            fs::create_dir_all(exe.parent().expect("bin")).expect("mkdir bin");
            fs::write(&exe, b"").expect("touch exe");
            fs::write(root.join(marker), b"").expect("write marker");
            assert_eq!(basalt_install_root(&exe), Some(root));
        }
    }

    #[test]
    fn extracts_manifest_and_signature_urls_from_assets() {
        let assets = vec![
            serde_json::json!({
                "name": "basalt-v0.8.0-windows-x64.zip",
                "browser_download_url": "https://example.invalid/zip"
            }),
            serde_json::json!({
                "name": "release.json",
                "browser_download_url": "https://example.invalid/release.json"
            }),
            serde_json::json!({
                "name": "release.json.minisig",
                "url": "https://example.invalid/release.json.minisig"
            }),
        ];
        let (manifest, sig) = manifest_urls_from_assets(&assets);
        assert_eq!(
            manifest.as_deref(),
            Some("https://example.invalid/release.json")
        );
        assert_eq!(
            sig.as_deref(),
            Some("https://example.invalid/release.json.minisig")
        );
        let (none_manifest, none_sig) = manifest_urls_from_assets(&assets[..1]);
        assert!(none_manifest.is_none());
        assert!(none_sig.is_none());
    }
}
