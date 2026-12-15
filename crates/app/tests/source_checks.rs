//! Repository hygiene and documentation freshness checks executed as integration tests.
//!
//! Ensures UI code stays strictly token-driven and bilingual architecture docs stay in sync.

use std::fs;
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut dir = manifest.to_path_buf();
    for _ in 0..4 {
        if dir.join("Cargo.toml").is_file() && dir.join("crates").is_dir() {
            return dir;
        }
        if !dir.pop() {
            break;
        }
    }
    manifest.to_path_buf()
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()))
}

fn walk_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            walk_files(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn rust_sources(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    walk_files(dir, &mut files);
    files.retain(|path| path.extension().is_some_and(|ext| ext == "rs"));
    files
}

/// Every UI source file outside `theme.rs` must use theme tokens rather than literal colors,
/// radii, shadows, font sizes, or Tailwind-style spacing shortcuts.
#[test]
fn ui_code_uses_theme_tokens() {
    let root = workspace_root();
    let forbidden = [
        "rgb(0x",
        "rgba(0x",
        "hsla(",
        ".rounded_",
        ".shadow_sm(",
        ".shadow_md(",
        ".shadow_lg(",
        "text_size(px(",
    ];
    let spacing: Vec<String> = (0..=9)
        .flat_map(|digit| {
            [
                format!(".gap_{digit}"),
                format!(".p_{digit}"),
                format!(".px_{digit}"),
                format!(".py_{digit}"),
                format!(".m_{digit}"),
                format!(".mx_{digit}"),
                format!(".my_{digit}"),
            ]
        })
        .collect();

    let mut offenders = Vec::new();
    for crate_dir in [root.join("crates/app/src"), root.join("crates/ui/src")] {
        if !crate_dir.is_dir() {
            continue;
        }
        for file in rust_sources(&crate_dir) {
            if file.file_name().is_some_and(|name| name == "theme.rs") {
                continue;
            }
            let text = read(&file);
            for needle in forbidden
                .iter()
                .copied()
                .chain(spacing.iter().map(String::as_str))
            {
                if text.contains(needle) {
                    offenders.push(format!("{}: {needle}", file.display()));
                }
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "UI code must use theme tokens, found:\n{}",
        offenders.join("\n")
    );
}

/// Every workspace member crate must be registered in both English and Chinese architecture docs.
#[test]
fn workspace_crates_match_architecture_docs() {
    let root = workspace_root();
    let manifest = read(&root.join("Cargo.toml"));

    let mut members = Vec::new();
    let mut in_members = false;
    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("members") {
            in_members = true;
            if let Some((_, rest)) = trimmed.split_once('[')
                && let Some((inner, _)) = rest.split_once(']')
            {
                for item in inner.split(',') {
                    let item = item.trim().trim_matches('"');
                    if let Some(name) = item.strip_prefix("crates/") {
                        members.push(name.to_owned());
                    }
                }
                in_members = false;
            }
            continue;
        }
        if in_members {
            if trimmed.starts_with(']') {
                in_members = false;
                continue;
            }
            let name = trimmed.trim_matches(',').trim().trim_matches('"');
            if let Some(name) = name.strip_prefix("crates/") {
                members.push(name.to_owned());
            }
        }
    }

    assert!(!members.is_empty(), "no crates/* workspace members found");

    let docs = [
        root.join("ARCHITECTURE.md"),
        root.join("docs/zh-CN/ARCHITECTURE.md"),
    ];
    let mut missing = Vec::new();
    for member in &members {
        let crate_name = format!("basalt-{member}");
        for doc in &docs {
            if !doc.is_file() {
                missing.push(format!("{} (missing document)", doc.display()));
                continue;
            }
            if !read(doc).contains(&crate_name) {
                missing.push(format!("{}: {crate_name}", doc.display()));
            }
        }
    }

    assert!(
        missing.is_empty(),
        "workspace crates missing from architecture docs:\n{}",
        missing.join("\n")
    );
}

/// English source-of-truth docs and Chinese mirrors must maintain 1:1 `## ` section parity.
#[test]
fn bilingual_docs_headings_in_sync() {
    let root = workspace_root();
    let pairs = [
        ("AGENTS.md", "docs/zh-CN/AGENTS.md"),
        ("DESIGN.md", "docs/zh-CN/DESIGN.md"),
        ("ARCHITECTURE.md", "docs/zh-CN/ARCHITECTURE.md"),
    ];

    let count = |rel: &str| {
        read(&root.join(rel))
            .lines()
            .filter(|line| line.starts_with("## "))
            .count()
    };

    let mut mismatches = Vec::new();
    for (en, zh) in pairs {
        let en_count = count(en);
        let zh_count = count(zh);
        if en_count != zh_count {
            mismatches.push(format!("{en}={en_count} vs {zh}={zh_count}"));
        }
    }

    assert!(
        mismatches.is_empty(),
        "bilingual heading counts differ:\n{}",
        mismatches.join("\n")
    );
}

/// Rust sources must stay within the line budget: new files at most 1,000 lines, and legacy
/// oversized files may only shrink (lower their cap when they do).
#[test]
fn rust_source_files_are_line_ratcheted() {
    const MAX_NEW_FILE_LINES: usize = 1_000;
    const LEGACY_FILE_CAPS: &[(&str, usize)] = &[
        ("crates/app/src/config_studio.rs", 3885),
        ("crates/app/src/lifecycle.rs", 3701),
        ("crates/app/src/monitor.rs", 3419),
        ("crates/app/src/hub.rs", 2771),
        ("crates/app/src/chat.rs", 2682),
        ("crates/gateway/src/lib.rs", 1886),
        ("crates/engines/src/toolchain.rs", 1621),
        ("crates/ui/src/text_input.rs", 1406),
        ("crates/app/src/config_editor.rs", 1017),
        ("crates/engines/src/updater.rs", 1005),
        ("crates/app/src/lib.rs", 514),
    ];

    let root = workspace_root();
    let mut files = Vec::new();
    walk_files(&root.join("crates"), &mut files);

    let mut offenders = Vec::new();
    let mut seen_legacy = Vec::new();
    for path in files {
        if path.extension().is_none_or(|ext| ext != "rs") {
            continue;
        }
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(path.as_path())
            .to_string_lossy()
            .replace('\\', "/");
        let lines = read(&path).lines().count();
        if let Some(&(_, cap)) = LEGACY_FILE_CAPS
            .iter()
            .find(|(file, _)| *file == rel.as_str())
        {
            seen_legacy.push(rel.clone());
            if lines > cap {
                offenders.push(format!("{rel}: {lines} lines exceeds legacy cap {cap}"));
            } else if lines < cap {
                offenders.push(format!(
                    "{rel}: {lines} lines is below legacy cap {cap}; lower the cap to {lines}"
                ));
            }
        } else if lines > MAX_NEW_FILE_LINES {
            offenders.push(format!(
                "{rel}: {lines} lines exceeds the {MAX_NEW_FILE_LINES}-line limit"
            ));
        }
    }

    for (file, _) in LEGACY_FILE_CAPS {
        if !seen_legacy.iter().any(|rel| rel == file) {
            offenders.push(format!("{file}: stale legacy cap entry"));
        }
    }

    assert!(
        offenders.is_empty(),
        "source file line-budget violations:\n{}",
        offenders.join("\n")
    );
}
