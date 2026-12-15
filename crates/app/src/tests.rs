//! Unit tests moved from `lib.rs` without changing assertions.

use super::{
    compose_launch_args, compose_plan_a_launch_args, default_launch_preview_plan_a,
    format_short_dir, group_models_by_dir, merge_preset_args,
};
use basalt_engines::basalt::LocalModel;
use std::path::{Path, PathBuf};

fn model(name: &str, path: &str) -> LocalModel {
    LocalModel {
        name: name.to_owned(),
        path: PathBuf::from(path),
        size_bytes: 1024,
    }
}

#[test]
fn short_dir_returns_full_path_unchanged() {
    let path = Path::new("models/a.gguf");
    assert_eq!(format_short_dir(path, 64), "models/a.gguf");
    // Exactly at the boundary is still unchanged.
    assert_eq!(format_short_dir(path, 13), "models/a.gguf");
}

#[test]
fn long_dir_uses_middle_ellipsis_within_budget() {
    let path = Path::new("D:\\tools\\Basalt\\data\\models\\archive\\qwen3-32b-instruct.gguf");
    let out = format_short_dir(path, 40);
    assert!(out.chars().count() <= 40, "exceeded budget: {out}");
    assert!(out.starts_with("D:\\"), "lost root prefix: {out}");
    assert!(out.ends_with("qwen3-32b-instruct.gguf"), "lost leaf: {out}");
    assert!(out.contains("..."), "missing ellipsis: {out}");
}

#[test]
fn long_dir_truncates_leaf_when_budget_is_tight() {
    let path = Path::new("/very/long/models/folder/chain/model-file.gguf");
    let out = format_short_dir(path, 12);
    assert!(out.chars().count() <= 12, "exceeded budget: {out}");
    assert!(out.starts_with('/'), "lost root prefix: {out}");
    assert!(out.contains("..."), "missing ellipsis: {out}");
}

#[test]
fn group_models_orders_groups_deterministically() {
    let models = vec![
        model("b", "/models/zeta/b.gguf"),
        model("a", "/models/alpha/a.gguf"),
        model("c", "/models/zeta/c.gguf"),
        model("root", "root.gguf"),
    ];
    let groups = group_models_by_dir(&models);
    let keys: Vec<&str> = groups.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(keys, vec!["", "/models/alpha", "/models/zeta"]);
    assert_eq!(groups[0].1.len(), 1);
    assert_eq!(groups[1].1[0].name, "a");
    assert_eq!(groups[2].1.len(), 2);
    assert_eq!(groups[2].1[0].name, "b");
    assert_eq!(groups[2].1[1].name, "c");
}

#[test]
fn group_models_handles_empty_input() {
    assert!(group_models_by_dir(&[]).is_empty());
}

#[test]
fn compose_launch_args_prepends_serve_for_config_override() {
    let selected = PathBuf::from(r"D:\models\demo.basalt");
    assert_eq!(
        compose_launch_args(
            Some(&selected),
            r#"--config "D:\Plinth\basalt_config.json""#
        ),
        r#"serve --config "D:\Plinth\basalt_config.json""#
    );
    assert_eq!(
        compose_launch_args(
            Some(&selected),
            r#"serve --config "D:\Plinth\basalt_config.json""#
        ),
        r#"serve --config "D:\Plinth\basalt_config.json""#
    );
    assert_eq!(
        compose_launch_args(Some(&selected), "--kv int8"),
        r#"serve --model "D:\models\demo.basalt" --kv int8"#
    );

    let cfg = PathBuf::from(r"D:\Plinth\cli-agent\agent.config.json");
    assert_eq!(
        default_launch_preview_plan_a(Some(&selected), Some(&cfg), None, 15555).as_deref(),
        Some(
            r#"serve --config "D:\Plinth\cli-agent\agent.config.json" --host 127.0.0.1 --port 15555"#
        )
    );
    assert_eq!(
        compose_plan_a_launch_args(Some(&selected), Some(&cfg), None, 15555, ""),
        r#"serve --config "D:\Plinth\cli-agent\agent.config.json" --host 127.0.0.1 --port 15555"#
    );
    assert_eq!(
        compose_plan_a_launch_args(Some(&selected), Some(&cfg), None, 15555, "--port 4321"),
        r#"serve --config "D:\Plinth\cli-agent\agent.config.json" --host 127.0.0.1 --port 15555 --port 4321"#
    );
    assert_eq!(
        compose_plan_a_launch_args(Some(&selected), None, None, 15555, "--kv int8"),
        r#"serve --model "D:\models\demo.basalt" --host 127.0.0.1 --port 15555 --kv int8"#
    );
    assert_eq!(
        merge_preset_args(Some("--kv int8"), "--max-context 153600", false),
        "--kv int8 --max-context 153600"
    );
    assert_eq!(
        merge_preset_args(Some("--kv int8"), "--kv fp8", true),
        "--kv fp8"
    );
}
