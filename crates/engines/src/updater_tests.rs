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
