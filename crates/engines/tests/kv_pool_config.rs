//! Integration tests for Basalt 0.8.0 `kv-pool` config merging and preservation.

use basalt_engines::basalt_config::EditableBasaltConfig;

fn merged_json(cfg: &EditableBasaltConfig) -> serde_json::Value {
    serde_json::from_str(&cfg.to_pretty_json()).expect("valid json")
}

#[test]
fn merge_cli_kv_pool_absorbs_values_without_leaking_them() {
    let cases: [(&str, serde_json::Value); 6] = [
        ("--kv-pool full", serde_json::json!("full")),
        ("--kv-pool 32k", serde_json::json!("32k")),
        ("--kv-pool=full", serde_json::json!("full")),
        ("--kv-pool 300000", serde_json::json!(300_000)),
        ("--kv-pool true", serde_json::json!(true)),
        ("--kv-pool=on", serde_json::json!(true)),
    ];
    for (args, expected) in cases {
        let mut cfg = EditableBasaltConfig::default_for_model(None);
        let leftover = cfg.merge_cli_args(args).expect("merge");
        assert!(leftover.is_empty(), "{args} left {leftover:?}");
        let saved = merged_json(&cfg);
        assert_eq!(saved["engine"]["kv-pool"], expected, "args: {args}");
        assert!(
            saved["models"][0].get("kv-pool").is_none(),
            "args: {args} leaked into models: {saved}"
        );
    }

    let mut cfg = EditableBasaltConfig::default_for_model(None);
    let leftover = cfg.merge_cli_args("--kv-pool 1M").expect("merge");
    assert!(leftover.is_empty(), "leftover: {leftover:?}");
    assert_eq!(merged_json(&cfg)["engine"]["kv-pool"], "1M");
    assert_eq!(cfg.kv_pool, "1M");
}

#[test]
fn merge_cli_kv_pool_leaves_bare_flag_and_no_kv_pool_alone() {
    let mut cfg = EditableBasaltConfig::default_for_model(None);
    let leftover = cfg.merge_cli_args("--kv-pool").expect("merge");
    assert_eq!(leftover, vec!["--kv-pool"]);
    assert!(cfg.kv_pool.is_empty());
    assert!(merged_json(&cfg)["engine"].get("kv-pool").is_none());

    let mut cfg = EditableBasaltConfig::default_for_model(None);
    let leftover = cfg.merge_cli_args("--no-kv-pool").expect("merge");
    assert_eq!(leftover, vec!["--no-kv-pool"]);
    let saved = merged_json(&cfg);
    assert!(saved["engine"].get("kv-pool").is_none());
    assert!(saved.get("server").is_none());
}

#[test]
fn editable_config_roundtrips_kv_pool_with_model_override_and_unknown_fields() {
    let raw = r#"{
        "version": 2,
        "engine": { "kv-pool": "full", "max-context": 65536, "custom-engine-flag": "keep-me" },
        "models": [ { "model": "D:\\models\\qwen4.basalt", "kv-pool": "32k", "custom-model-flag": 7 } ]
    }"#;
    let mut cfg = EditableBasaltConfig::from_json_str(raw).expect("parse");
    assert_eq!(cfg.kv_pool, "32k");

    cfg.kv_pool = "300000".to_owned();
    let saved = merged_json(&cfg);
    assert_eq!(saved["engine"]["kv-pool"], 300_000);
    assert_eq!(saved["models"][0]["kv-pool"], 300_000);
    assert_eq!(saved["engine"]["custom-engine-flag"], "keep-me");
    assert_eq!(saved["models"][0]["custom-model-flag"], 7);

    cfg.kv_pool = "full".to_owned();
    let saved = merged_json(&cfg);
    assert_eq!(saved["engine"]["kv-pool"], "full");
    assert_eq!(saved["models"][0]["kv-pool"], "full");

    let engine_only = r#"{"version":2,"engine":{"kv-pool":true},"models":[{"model":"m.basalt"}]}"#;
    let cfg = EditableBasaltConfig::from_json_str(engine_only).expect("parse");
    assert_eq!(cfg.kv_pool, "true");
    let saved = merged_json(&cfg);
    assert_eq!(saved["engine"]["kv-pool"], true);
    assert!(saved["models"][0].get("kv-pool").is_none());
}

#[test]
fn legacy_kv_pool_false_is_preserved_verbatim() {
    let raw = r#"{"version":2,"engine":{"kv-pool":false},"models":[{"model":"m.basalt"}]}"#;
    let mut cfg = EditableBasaltConfig::from_json_str(raw).expect("parse");
    assert_eq!(cfg.kv_pool, "false");
    cfg.kv_pool = "off".to_owned();
    assert_eq!(merged_json(&cfg)["engine"]["kv-pool"], false);

    let raw_model = r#"{"version":2,"models":[{"model":"m.basalt","kv-pool":false}]}"#;
    let cfg = EditableBasaltConfig::from_json_str(raw_model).expect("parse");
    assert_eq!(cfg.kv_pool, "false");
    assert_eq!(merged_json(&cfg)["models"][0]["kv-pool"], false);
}

#[test]
fn default_config_omits_kv_pool() {
    let cfg = EditableBasaltConfig::default_for_model(None);
    assert!(cfg.kv_pool.is_empty());
    assert!(merged_json(&cfg)["engine"].get("kv-pool").is_none());
}
