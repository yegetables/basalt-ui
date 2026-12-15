//! Crate-root helpers split out of `lib.rs` to preserve its line-count ratchet.
//! Re-exported from `lib.rs` so existing `crate::...` paths keep working.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use basalt_core::{DownloadSourceKind, Settings};
use basalt_engines::basalt::{LocalModel, discover_basalt_build, discover_local_models};
use basalt_platform::hardware::probe_hardware;
use basalt_ui::theme;
use gpui::{Context, IntoElement, ParentElement, Render, Styled, Window, div};
use parking_lot::Mutex;

use crate::LiveTelemetry;
use crate::lifecycle;

#[derive(Clone, Copy, Debug)]
pub(crate) struct DragDownloadSource {
    pub(crate) source: DownloadSourceKind,
}

pub(crate) struct DragSourcePreview {
    pub(crate) label: String,
}

impl Render for DragSourcePreview {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(theme::s_8())
            .py(theme::s_4())
            .bg(theme::card())
            .border(theme::border_1())
            .border_color(theme::signal_line())
            .rounded(theme::r_6())
            .shadow(theme::elev_2())
            .child(theme::type_detail(div()).child(self.label.clone()))
    }
}

pub(crate) fn download_source_meta(source: DownloadSourceKind) -> (&'static str, String) {
    match source {
        DownloadSourceKind::ModelScope => (
            "ModelScope (魔搭)",
            rust_i18n::t!("toolchain.src_modelscope_hint").into_owned(),
        ),
        DownloadSourceKind::HfMirror => (
            "hf-mirror.com",
            rust_i18n::t!("toolchain.src_hfmirror_hint").into_owned(),
        ),
        DownloadSourceKind::HuggingFace => (
            "HuggingFace 官方",
            rust_i18n::t!("toolchain.src_hf_hint").into_owned(),
        ),
    }
}

pub(crate) fn setting_row(label: String, control: impl IntoElement) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .child(theme::type_dense(div()).child(label))
        .child(control)
}

/// Renders one summary card of the Models workspace stats strip.
pub(crate) fn workspace_stat_card(label: &str, value: String) -> gpui::Div {
    div()
        .flex_1()
        .min_w(theme::s_32() * 4.0)
        .flex()
        .flex_col()
        .gap(theme::s_2())
        .p(theme::s_12())
        .bg(theme::card())
        .border(theme::border_1())
        .border_color(theme::line())
        .rounded(theme::r_8())
        .child(theme::type_caption(div()).child(label.to_owned()))
        .child(
            theme::type_detail(div())
                .font_weight(theme::FW_STRONG)
                .child(value),
        )
}

const MODEL_FLAG: &str = "--model ";

/// Rewrites `existing` so that it carries `--model "<model_path>"`, preserving any other
/// Builds the fixed auto-filled base launch arguments from the selected model.
pub(crate) fn auto_launch_args(selected_model: Option<&std::path::Path>) -> Option<String> {
    selected_model.map(|path| format!("serve --model \"{}\"", path.display()))
}

/// Builds the Plan-A default launch command displayed in the read-only preview bar.
///
/// Per Basalt's official CLI rules (`docs/configuration/index.md`), `--model` cannot be combined
/// with `--config` (the config file's `models` entries specify the model path). Therefore:
/// - With `--config`: `serve --config "<cfg>" --host 127.0.0.1 --port <internal_port> [preset_args]`
/// - Without `--config`: `serve --model "<model>" --host 127.0.0.1 --port <internal_port> [preset_args]`
pub(crate) fn default_launch_preview_plan_a(
    selected_model: Option<&std::path::Path>,
    config_path: Option<&std::path::Path>,
    preset_args: Option<&str>,
    internal_port: u16,
) -> Option<String> {
    let mut parts = Vec::new();
    let preset = preset_args.map(str::trim).filter(|s| !s.is_empty());

    if let Some(cfg) = config_path {
        parts.push(format!("serve --config \"{}\"", cfg.display()));
    } else if let Some(model) = selected_model {
        parts.push(format!("serve --model \"{}\"", model.display()));
    } else {
        return preset.map(|p| compose_launch_args(None, p));
    }

    let has_preset_host = preset.is_some_and(|p| p.contains("--host"));
    let has_preset_port = preset.is_some_and(|p| p.contains("--port"));
    if !has_preset_host {
        parts.push("--host 127.0.0.1".to_owned());
    }
    if !has_preset_port {
        parts.push(format!("--port {internal_port}"));
    }

    if let Some(p) = preset {
        // Strip redundant leading `serve ` when combining with our base command.
        let stripped = p.strip_prefix("serve ").map_or(p, str::trim);
        if !stripped.is_empty() {
            parts.push(stripped.to_owned());
        }
    }

    Some(parts.join(" "))
}

/// Appends optional user manual arguments after the Plan-A default command.
pub(crate) fn compose_plan_a_launch_args(
    selected_model: Option<&std::path::Path>,
    config_path: Option<&std::path::Path>,
    preset_args: Option<&str>,
    internal_port: u16,
    manual_args: &str,
) -> String {
    let extra = manual_args.trim();
    if extra == "serve" || extra.starts_with("serve ") {
        return extra.to_owned();
    }
    match default_launch_preview_plan_a(selected_model, config_path, preset_args, internal_port) {
        Some(base) if extra.is_empty() => base,
        Some(base) => format!("{base} {extra}"),
        None => compose_launch_args(None, extra),
    }
}

/// Merges existing preset arguments with manual input when saving or updating a preset.
pub(crate) fn merge_preset_args(existing: Option<&str>, manual: &str, editing: bool) -> String {
    let manual = manual.trim();
    if editing {
        return manual.to_owned();
    }
    let existing = existing.map_or("", str::trim);
    if manual.is_empty() {
        return existing.to_owned();
    }
    if existing.is_empty()
        || manual == "serve"
        || manual.starts_with("serve ")
        || manual.contains(MODEL_FLAG)
        || manual.contains("--config")
    {
        return manual.to_owned();
    }
    format!("{existing} {manual}")
}

/// Combines the fixed auto-filled model arguments with optional manual extra arguments.
///
/// - If the user entered a full `serve ...` command, it is used verbatim.
/// - If the user entered `--config ...` or `--model ...` without leading `serve`, `serve ` is
///   prepended automatically so Basalt's CLI accepts it without duplicating `--model`.
/// - Otherwise, the selected model's `serve --model "<path>"` base is combined with `manual_args`.
pub(crate) fn compose_launch_args(
    selected_model: Option<&std::path::Path>,
    manual_args: &str,
) -> String {
    let extra = manual_args.trim();
    if extra == "serve" || extra.starts_with("serve ") {
        return extra.to_owned();
    }
    if extra.contains(MODEL_FLAG) || extra.contains("--config") {
        return format!("serve {extra}");
    }
    match auto_launch_args(selected_model) {
        Some(base) if extra.is_empty() => base,
        Some(base) => format!("{base} {extra}"),
        None => extra.to_owned(),
    }
}

/// Returns the byte length of the leading root/prefix of `s` (e.g. `C:\`, `\\server\share\`,
/// or `/`). Falls back to `0` for relative paths.
fn root_prefix_len(s: &str) -> usize {
    let bytes = s.as_bytes();
    let is_sep = |b: u8| b == b'\\' || b == b'/';

    // UNC-style prefix: \\server\share
    if bytes.len() >= 2 && is_sep(bytes[0]) && is_sep(bytes[1]) {
        let mut idx = 2;
        let mut slashes = 0;
        while idx < bytes.len() && slashes < 2 {
            if is_sep(bytes[idx]) {
                slashes += 1;
                idx += 1;
            } else {
                idx += 1;
            }
        }
        return idx;
    }

    // Windows drive prefix: C:\ or C:/
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return 2 + usize::from(bytes.len() >= 3 && is_sep(bytes[2]));
    }

    // Absolute POSIX path.
    usize::from(!bytes.is_empty() && is_sep(bytes[0]))
}

/// Shortens `path` for compact UI display: when the full string exceeds `max_chars`, the
/// leading root/prefix and the trailing leaf component are preserved with a middle ellipsis,
/// guaranteeing the result never exceeds `max_chars`.
pub(crate) fn format_short_dir(path: &std::path::Path, max_chars: usize) -> String {
    const ELLIPSIS: &str = "...";
    let full = path.to_string_lossy();
    if full.chars().count() <= max_chars {
        return full.into_owned();
    }

    let root_len = root_prefix_len(&full);
    let root = &full[..root_len];
    let rest = &full[root_len..];
    let leaf = rest.rsplit(['/', '\\']).next().unwrap_or(rest);

    let root_chars = root.chars().count();
    let leaf_chars = leaf.chars().count();
    let ellipsis_chars = ELLIPSIS.chars().count();

    if root_chars + ellipsis_chars + leaf_chars <= max_chars {
        return format!("{root}{ELLIPSIS}{leaf}");
    }

    // Even root + ellipsis + leaf does not fit: truncate the leaf tail.
    let leaf_budget = max_chars.saturating_sub(root_chars + ellipsis_chars);
    let leaf_short: String = leaf.chars().take(leaf_budget).collect();
    format!("{root}{ELLIPSIS}{leaf_short}")
}

/// Groups models by their parent directory string, deterministically ordered by directory key.
pub(crate) fn group_models_by_dir(models: &[LocalModel]) -> Vec<(String, Vec<LocalModel>)> {
    let mut grouped: BTreeMap<String, Vec<LocalModel>> = BTreeMap::new();
    for model in models {
        let key = model
            .path
            .parent()
            .map_or_default(|p| p.to_string_lossy().into_owned());
        grouped.entry(key).or_default().push(model.clone());
    }
    grouped.into_iter().collect()
}

/// Adaptive background sampler: polls every 2 s while the engine is active and backs off to 4 s
/// while idle to avoid desktop micro-stutter on Windows NVIDIA drivers.
pub(crate) fn spawn_telemetry_sampler(
    telemetry: Arc<Mutex<LiveTelemetry>>,
    engine_active: Arc<AtomicBool>,
    explicit_exe: Option<String>,
    explicit_models_dir: Option<String>,
) {
    basalt_platform::spawn_thread("basalt-telemetry", move || {
        let engines_dir = basalt_platform::paths::engines_dir().ok();
        let models_dir = explicit_models_dir
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .or_else(|| basalt_platform::paths::models_dir().ok());
        let discovered_exe = engines_dir
            .as_deref()
            .and_then(|dir| discover_basalt_build(dir, explicit_exe.as_deref()));
        let models = models_dir.as_deref().map_or_default(discover_local_models);

        {
            let mut guard = telemetry.lock();
            guard.discovered_exe = discovered_exe;
            guard.models = models;
        }

        loop {
            let hardware = probe_hardware();
            {
                let mut guard = telemetry.lock();
                guard.history.push(&hardware);
                guard.hardware = hardware;
                guard.generation = guard.generation.wrapping_add(1);
            }
            let interval = if engine_active.load(Ordering::Relaxed) {
                Duration::from_secs(2)
            } else {
                Duration::from_secs(4)
            };
            std::thread::sleep(interval);
        }
    });
}

/// Returns the current wall-clock time in Unix epoch milliseconds.
pub(crate) fn format_model_summary(model: &lifecycle::ApiModelSummary) -> String {
    if model.path.as_os_str().is_empty() {
        format!("{} · {}", model.name, model.hash_short)
    } else {
        format!(
            "{} · {} · {}",
            model.name,
            model.hash_short,
            model.path.display()
        )
    }
}

pub(crate) fn api_state_label(state: &str) -> String {
    let key = match state {
        "Starting" => "api_models.state_starting",
        "Ready" => "api_models.state_ready",
        "Failed" => "api_models.state_failed",
        _ => "api_models.state_idle",
    };
    rust_i18n::t!(key).into_owned()
}

/// Formats a Unix epoch millisecond timestamp as a fixed UTC timestamp string.
pub(crate) fn format_unix_ms_utc(ms: u64) -> String {
    let secs = ms / 1000;
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = u64::try_from(z - era * 146_097).unwrap_or(0);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = i64::try_from(yoe).unwrap_or(0) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02} UTC")
}

pub(crate) fn current_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Resolves the executable path that should receive an in-place self-update.
///
/// When running from a retired `basalt-ui.old.*.exe` hot-swap copy, the fresh sibling
/// `basalt-ui.exe` is the real target.
pub(crate) fn resolve_app_update_target(current: &std::path::Path) -> PathBuf {
    let exe_name = if cfg!(windows) {
        "basalt-ui.exe"
    } else {
        "basalt-ui"
    };
    if let (Some(name), Some(parent)) = (
        current.file_name().and_then(std::ffi::OsStr::to_str),
        current.parent(),
    ) && name.to_ascii_lowercase().starts_with("basalt-ui.old.")
    {
        let sibling = parent.join(exe_name);
        if sibling.is_file() {
            return sibling;
        }
    }
    current.to_path_buf()
}

pub(crate) fn apply_visual_settings(settings: &Settings) {
    theme::set_theme_mode(settings.theme);
    theme::set_scale_pct(settings.scale_pct);
    rust_i18n::set_locale(settings.language.as_locale());
}
