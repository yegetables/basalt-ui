//! Quote-aware raw CLI argument splitter and Basalt runtime telemetry log parser.

use std::path::Path;

use crate::contract::{EngineBuild, EngineError, LaunchSpec};

/// Splits a raw command-line argument string into argv tokens without invoking a shell.
///
/// Supports double-quoted and single-quoted arguments (useful for Windows paths containing
/// spaces, e.g. `serve --config "D:\My Models\basalt_config.json"`).
pub fn split_raw_args(input: &str) -> Result<Vec<String>, EngineError> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut token_started = false;

    for ch in input.chars() {
        match ch {
            '\'' if !in_double => {
                in_single = !in_single;
                token_started = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                token_started = true;
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if token_started {
                    args.push(std::mem::take(&mut current));
                    token_started = false;
                }
            }
            c => {
                current.push(c);
                token_started = true;
            }
        }
    }

    if in_single || in_double {
        return Err(EngineError::Incompatible(
            "unclosed quote in custom launch arguments".to_owned(),
        ));
    }

    if token_started {
        args.push(current);
    }

    Ok(args)
}

/// Extracts the last explicit `--port <N>` from raw CLI args (matching Basalt's last-flag-wins
/// precedence when manual overrides follow default arguments).
#[must_use]
pub fn find_explicit_port(args: &[String]) -> Option<u16> {
    let mut found = None;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--port"
            && let Some(val) = iter.next()
            && let Ok(port) = val.parse::<u16>()
            && port > 0
        {
            found = Some(port);
        } else if let Some(val) = arg.strip_prefix("--port=")
            && let Ok(port) = val.parse::<u16>()
            && port > 0
        {
            found = Some(port);
        }
    }
    found
}

/// Extracts `--config <FILE>` from raw CLI args if present.
#[must_use]
pub fn find_config_path(args: &[String]) -> Option<&str> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--config"
            && let Some(val) = iter.next()
            && !val.trim().is_empty()
        {
            return Some(val.as_str());
        }
        if let Some(val) = arg.strip_prefix("--config=")
            && !val.trim().is_empty()
        {
            return Some(val);
        }
    }
    None
}

/// Reads `server.port` from a Basalt JSON config file when present and valid.
fn read_port_from_config_file(path: &Path) -> Option<u16> {
    let raw = std::fs::read_to_string(path).ok()?;
    let json: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let port = json.get("server")?.get("port")?.as_u64()?;
    u16::try_from(port).ok().filter(|&p| p > 0)
}

/// Extracts `--port <N>` from raw CLI args, falling back to `server.port` in `--config <FILE>`,
/// and finally to `default_port`.
#[must_use]
pub fn detect_port_from_args(args: &[String], default_port: u16) -> u16 {
    if let Some(port) = find_explicit_port(args) {
        return port;
    }
    if let Some(cfg) = find_config_path(args)
        && let Some(port) = read_port_from_config_file(Path::new(cfg))
    {
        return port;
    }
    default_port
}

/// Builds a [`LaunchSpec`] directly from a user-supplied executable path and raw argument string.
pub fn build_raw_launch(
    build: &EngineBuild,
    raw_args: &str,
    default_port: u16,
) -> Result<LaunchSpec, EngineError> {
    if !build.executable.is_file() {
        return Err(EngineError::EngineNotFound);
    }
    let mut args = split_raw_args(raw_args)?;
    if args.is_empty() {
        return Err(EngineError::Incompatible(
            "launch arguments cannot be empty (example: serve --config basalt_config.json)"
                .to_owned(),
        ));
    }
    let explicit_port = find_explicit_port(&args);
    let config_port =
        find_config_path(&args).and_then(|p| read_port_from_config_file(Path::new(p)));
    let port = explicit_port.or(config_port).unwrap_or(default_port);

    // When neither `--port` nor `server.port` inside `--config` specifies a port, pass `--port`
    // explicitly for `serve` so Basalt listens on the port the supervisor and gateway expect.
    if explicit_port.is_none()
        && config_port.is_none()
        && args.first().is_some_and(|first| first == "serve")
    {
        args.push("--port".to_owned());
        args.push(port.to_string());
    }

    let working_dir = build
        .executable
        .parent()
        .map_or_else(|| Path::new(".").to_path_buf(), Path::to_path_buf);

    Ok(LaunchSpec {
        executable: build.executable.clone(),
        args,
        working_dir,
        port,
        health_path: "/health".to_owned(),
    })
}

/// Latest request speed summary parsed from a Basalt `[server] ... done ...` log line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpeedSummary {
    /// Prompt processing info (e.g. `96/89c`).
    pub prompt: Option<String>,
    /// Decode throughput (e.g. `119.6t/s`).
    pub decode_tps: Option<String>,
    /// Time to first token (e.g. `0.1s`).
    pub ttft: Option<String>,
    /// Expert cache hit rate (e.g. `89.7%`).
    pub cache_hit: Option<String>,
}

/// Parses a Basalt `[server] s1 done pp=... tg=... 119.6t/s ... ttft=0.1s ... hit=89.7%` line.
#[must_use]
pub fn parse_basalt_done_line(line: &str) -> Option<SpeedSummary> {
    if !line.contains("[server]") || !line.contains(" done ") {
        return None;
    }
    let mut summary = SpeedSummary::default();
    for token in line.split_whitespace() {
        if let Some(pp) = token.strip_prefix("pp=") {
            summary.prompt = Some(pp.to_owned());
        } else if token.ends_with("t/s") {
            summary.decode_tps = Some(token.to_owned());
        } else if let Some(ttft) = token.strip_prefix("ttft=") {
            summary.ttft = Some(ttft.to_owned());
        } else if let Some(hit) = token.strip_prefix("hit=") {
            summary.cache_hit = Some(hit.to_owned());
        }
    }
    if summary.decode_tps.is_some() || summary.ttft.is_some() {
        Some(summary)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_quoted_windows_paths_without_shell() {
        let args = split_raw_args(
            r#"serve --config "D:\My Models\basalt_config.json" --port 15554 --kv 'int8'"#,
        )
        .expect("split");
        assert_eq!(
            args,
            vec![
                "serve",
                "--config",
                r"D:\My Models\basalt_config.json",
                "--port",
                "15554",
                "--kv",
                "int8",
            ]
        );
        assert_eq!(detect_port_from_args(&args, 8080), 15554);
    }

    #[test]
    fn rejects_unclosed_quote() {
        assert!(split_raw_args(r#"serve --config "unterminated"#).is_err());
    }

    #[test]
    fn parses_basalt_server_done_line() {
        let line = "[stdout] [server] s1 done  pp=96/89c 0.1s  tg=1720 119.6t/s acc=65% dl=2.9  ttft=0.1s  end=stop  hit=89.7%  pcie=39.3%";
        let parsed = parse_basalt_done_line(line).expect("parsed");
        assert_eq!(parsed.prompt.as_deref(), Some("96/89c"));
        assert_eq!(parsed.decode_tps.as_deref(), Some("119.6t/s"));
        assert_eq!(parsed.ttft.as_deref(), Some("0.1s"));
        assert_eq!(parsed.cache_hit.as_deref(), Some("89.7%"));
    }

    #[test]
    fn detects_port_from_basalt_config_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = dir.path().join("basalt_config.json");
        std::fs::write(
            &cfg,
            r#"{"version":2,"server":{"host":"127.0.0.1","port":58429}}"#,
        )
        .expect("write config");
        let args = vec![
            "serve".to_owned(),
            "--config".to_owned(),
            cfg.to_string_lossy().into_owned(),
        ];
        assert_eq!(detect_port_from_args(&args, 15555), 58429);
    }
}
