//! Monitor-page engine runtime metrics and conversation cache controls.
//!
//! Polling runs on background threads; results arrive through Arc<Mutex<Option<...>>>
//! sinks drained by the existing 120 ms UI loop via EngineMonitorState::tick.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use basalt_engines::engine_metrics::{
    CacheClearResponse, EngineMetricsError, EngineMetricsSnapshot, clear_conversation_cache,
    fetch_engine_metrics,
};
use basalt_engines::supervisor::EngineStatus;
use basalt_platform::time::format_local_hms;
use basalt_ui::components::{Button, ButtonSize, ButtonVariant};
use basalt_ui::theme;
use gpui::{Context, Div, FontWeight, ParentElement, Styled, div};
use parking_lot::Mutex;
use rust_i18n::t;

use crate::BasaltShell;

/// Interval between successful engine metrics polls while the engine is Ready.
pub(crate) const METRICS_POLL_INTERVAL_MS: u64 = 2_500;
/// Low-frequency retry interval after the engine reports the metrics route as unsupported.
const METRICS_RETRY_UNSUPPORTED_MS: u64 = 15_000;
/// Retry interval after transient network or HTTP failures.
const METRICS_RETRY_ERROR_MS: u64 = 5_000;

/// Display state of the engine metrics panel.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) enum EngineMetricsStatus {
    /// First scrape is in flight or the engine just became Ready.
    #[default]
    Loading,
    /// Latest aggregated metrics snapshot.
    Ready(Box<EngineMetricsSnapshot>),
    /// Metrics cannot be shown right now.
    Unavailable(EngineMetricsUnavailable),
}

/// Reason the engine metrics panel is unavailable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum EngineMetricsUnavailable {
    /// Engine is not in the Ready state.
    NotReady,
    /// Engine answered 404 for the metrics route (older than Basalt 0.8.0).
    Unsupported,
    /// Metrics endpoint timed out or could not be reached.
    Network,
    /// Other HTTP or parsing failure.
    Error,
}

type PendingMetrics = Arc<Mutex<Option<(u16, Result<EngineMetricsSnapshot, EngineMetricsError>)>>>;
type PendingCacheClear = Arc<Mutex<Option<Result<CacheClearResponse, String>>>>;

/// Engine metrics polling and cache-clear UI state owned by MonitorState.
#[expect(
    clippy::struct_excessive_bools,
    reason = "tracks independent polling, refresh, and cache-clear UI toggles"
)]
pub(crate) struct EngineMonitorState {
    /// Current metrics display status.
    pub(crate) status: EngineMetricsStatus,
    /// Timestamp of the latest successful snapshot.
    pub(crate) last_updated_unix_ms: Option<u64>,
    /// Whether the cache-clear confirmation panel is open.
    pub(crate) cache_clear_confirm: bool,
    /// Whether a cache-clear request is in flight.
    pub(crate) cache_clear_running: bool,
    /// Latest cache-clear result, if any.
    pub(crate) cache_clear_result: Option<Result<CacheClearResponse, String>>,
    polling: bool,
    force_refresh: bool,
    next_poll_unix_ms: u64,
    ready_port: Option<u16>,
    pending_metrics: PendingMetrics,
    pending_cache_clear: PendingCacheClear,
}

impl Default for EngineMonitorState {
    fn default() -> Self {
        Self {
            status: EngineMetricsStatus::Loading,
            last_updated_unix_ms: None,
            cache_clear_confirm: false,
            cache_clear_running: false,
            cache_clear_result: None,
            polling: false,
            force_refresh: false,
            next_poll_unix_ms: 0,
            ready_port: None,
            pending_metrics: Arc::new(Mutex::new(None)),
            pending_cache_clear: Arc::new(Mutex::new(None)),
        }
    }
}

impl EngineMonitorState {
    /// Drains background results and starts a poll when due; returns true when UI state changed.
    pub(crate) fn tick(&mut self, status: &EngineStatus) -> bool {
        let now = now_unix_ms();
        let active_port = match status {
            EngineStatus::Ready { port, .. } => Some(*port),
            _ => None,
        };
        let mut dirty = false;

        let pending_metrics = self.pending_metrics.lock().take();
        if let Some((port, result)) = pending_metrics {
            self.polling = false;
            if active_port == Some(port) {
                match result {
                    Ok(snapshot) => {
                        self.status = EngineMetricsStatus::Ready(Box::new(snapshot));
                        self.last_updated_unix_ms = Some(now);
                        self.next_poll_unix_ms = now.saturating_add(METRICS_POLL_INTERVAL_MS);
                    }
                    Err(error) => {
                        let reason = classify_metrics_error(&error);
                        let retry = if reason == EngineMetricsUnavailable::Unsupported {
                            METRICS_RETRY_UNSUPPORTED_MS
                        } else {
                            METRICS_RETRY_ERROR_MS
                        };
                        self.status = EngineMetricsStatus::Unavailable(reason);
                        self.next_poll_unix_ms = now.saturating_add(retry);
                    }
                }
                dirty = true;
            }
        }

        let pending_clear = self.pending_cache_clear.lock().take();
        if let Some(result) = pending_clear {
            self.cache_clear_running = false;
            if result.is_ok() {
                self.force_refresh = true;
            }
            self.cache_clear_result = Some(result);
            dirty = true;
        }

        if let Some(port) = active_port {
            if self.ready_port != Some(port) {
                self.ready_port = Some(port);
                self.status = EngineMetricsStatus::Loading;
                self.last_updated_unix_ms = None;
                self.force_refresh = false;
                self.cache_clear_confirm = false;
                self.next_poll_unix_ms = 0;
                dirty = true;
            }
            if !self.polling && (self.force_refresh || now >= self.next_poll_unix_ms) {
                self.force_refresh = false;
                self.polling = true;
                self.next_poll_unix_ms = now.saturating_add(METRICS_POLL_INTERVAL_MS);
                let sink = Arc::clone(&self.pending_metrics);
                let base_url = format!("http://127.0.0.1:{port}");
                basalt_platform::spawn_thread("basalt-engine-metrics", move || {
                    let result = fetch_engine_metrics(&base_url);
                    *sink.lock() = Some((port, result));
                });
                dirty = true;
            }
        } else {
            self.ready_port = None;
            if self.cache_clear_confirm {
                self.cache_clear_confirm = false;
                dirty = true;
            }
            if !matches!(
                self.status,
                EngineMetricsStatus::Unavailable(EngineMetricsUnavailable::NotReady)
            ) {
                self.status = EngineMetricsStatus::Unavailable(EngineMetricsUnavailable::NotReady);
                self.last_updated_unix_ms = None;
                self.force_refresh = false;
                dirty = true;
            }
        }
        dirty
    }

    /// Requests an immediate scrape on the next tick.
    pub(crate) fn request_refresh(&mut self) {
        self.force_refresh = true;
        self.next_poll_unix_ms = 0;
    }
}

/// Maps a metrics client error to the UI degradation category.
pub(crate) fn classify_metrics_error(error: &EngineMetricsError) -> EngineMetricsUnavailable {
    match error {
        EngineMetricsError::Unsupported { .. } => EngineMetricsUnavailable::Unsupported,
        EngineMetricsError::Timeout | EngineMetricsError::Network(_) => {
            EngineMetricsUnavailable::Network
        }
        EngineMetricsError::Http { .. } | EngineMetricsError::Invalid(_) => {
            EngineMetricsUnavailable::Error
        }
    }
}

fn confirm_clear_cache(shell: &mut BasaltShell, cx: &mut Context<BasaltShell>) {
    let EngineStatus::Ready { port, .. } = shell.last_status else {
        shell.monitor.engine.cache_clear_confirm = false;
        cx.notify();
        return;
    };
    if shell.monitor.engine.cache_clear_running {
        return;
    }
    shell.monitor.engine.cache_clear_confirm = false;
    shell.monitor.engine.cache_clear_running = true;
    shell.monitor.engine.cache_clear_result = None;
    let sink = Arc::clone(&shell.monitor.engine.pending_cache_clear);
    let base_url = format!("http://127.0.0.1:{port}");
    basalt_platform::spawn_thread("basalt-cache-clear", move || {
        let result = clear_conversation_cache(&base_url);
        *sink.lock() = Some(result);
    });
    cx.notify();
}

/// Renders the Monitor page engine metrics section and cache-clear controls.
#[expect(
    clippy::too_many_lines,
    reason = "composes the metrics header, tiles, cache-clear confirmation, and result panel"
)]
pub(crate) fn render_engine_metrics_card(
    shell: &BasaltShell,
    cx: &mut Context<BasaltShell>,
) -> Div {
    let state = &shell.monitor.engine;
    let engine_ready = matches!(shell.last_status, EngineStatus::Ready { .. });
    let clear_disabled = !engine_ready || state.cache_clear_running;

    let subtitle = match (&state.status, state.last_updated_unix_ms) {
        (EngineMetricsStatus::Ready(_), Some(timestamp)) => format!(
            "{} {}",
            t!("monitor.engine_metrics_updated"),
            format_local_hms(timestamp)
        ),
        (EngineMetricsStatus::Unavailable(reason), _) => unavailable_text(reason),
        _ => t!("monitor.engine_metrics_loading").into_owned(),
    };

    let header = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(theme::s_8())
        .w_full()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(theme::s_2())
                .child(
                    theme::type_detail(div())
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(t!("monitor.engine_metrics_title").into_owned()),
                )
                .child(theme::type_caption(div()).child(subtitle)),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(theme::s_6())
                .child(
                    Button::new(
                        "btn-engine-metrics-refresh",
                        t!("monitor.engine_metrics_refresh").into_owned(),
                    )
                    .variant(ButtonVariant::Standard)
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(|this, _ev, _w, cx| {
                        this.monitor.engine.request_refresh();
                        cx.notify();
                    })),
                )
                .child(
                    Button::new(
                        "btn-engine-cache-clear",
                        t!("monitor.engine_cache_clear_action").into_owned(),
                    )
                    .variant(ButtonVariant::Standard)
                    .size(ButtonSize::Small)
                    .disabled(clear_disabled)
                    .on_click(cx.listener(|this, _ev, _w, cx| {
                        if !matches!(this.last_status, EngineStatus::Ready { .. })
                            || this.monitor.engine.cache_clear_running
                        {
                            return;
                        }
                        this.monitor.engine.cache_clear_confirm = true;
                        cx.notify();
                    })),
                ),
        );

    let mut card = div()
        .flex()
        .flex_col()
        .gap(theme::s_12())
        .p(theme::s_16())
        .bg(theme::card())
        .border(theme::border_1())
        .border_color(theme::line())
        .rounded(theme::r_12())
        .child(header)
        .child(render_metrics_body(&state.status));

    if !engine_ready {
        card = card.child(
            theme::type_caption(div())
                .child(t!("monitor.engine_cache_clear_disabled_hint").into_owned()),
        );
    }

    if state.cache_clear_running {
        card = card.child(
            theme::type_detail(div())
                .text_color(theme::text_muted())
                .child(t!("monitor.engine_cache_clear_running").into_owned()),
        );
    }

    if state.cache_clear_confirm && engine_ready {
        card = card.child(
            div()
                .flex()
                .flex_col()
                .gap(theme::s_8())
                .p(theme::s_12())
                .bg(theme::wash())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8())
                .child(
                    theme::type_detail(div())
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(t!("monitor.engine_cache_clear_confirm_title").into_owned()),
                )
                .child(
                    theme::type_detail(div())
                        .text_color(theme::text_muted())
                        .child(t!("monitor.engine_cache_clear_confirm_desc").into_owned()),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(theme::s_8())
                        .child(
                            Button::new(
                                "btn-engine-cache-clear-confirm",
                                t!("monitor.engine_cache_clear_confirm_action").into_owned(),
                            )
                            .variant(ButtonVariant::Danger)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |this, _ev, _w, cx| {
                                    confirm_clear_cache(this, cx);
                                },
                            )),
                        )
                        .child(
                            Button::new(
                                "btn-engine-cache-clear-cancel",
                                t!("monitor.engine_cache_clear_cancel").into_owned(),
                            )
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |this, _ev, _w, cx| {
                                    this.monitor.engine.cache_clear_confirm = false;
                                    cx.notify();
                                },
                            )),
                        ),
                ),
        );
    }

    if let Some(result) = &state.cache_clear_result {
        card = card.child(render_cache_clear_result(result));
    }

    card
}

#[expect(
    clippy::too_many_lines,
    reason = "renders all five engine metric tiles inline"
)]
fn render_metrics_body(status: &EngineMetricsStatus) -> Div {
    match status {
        EngineMetricsStatus::Loading => div().child(
            theme::type_detail(div())
                .text_color(theme::text_muted())
                .child(t!("monitor.engine_metrics_loading").into_owned()),
        ),
        EngineMetricsStatus::Unavailable(reason) => div().child(
            theme::type_detail(div())
                .text_color(theme::text_muted())
                .child(unavailable_text(reason)),
        ),
        EngineMetricsStatus::Ready(snapshot) => {
            let queue_wait = metric_tile(
                t!("monitor.engine_queue_wait").into_owned(),
                vec![
                    (
                        t!("monitor.engine_queue_wait_count").into_owned(),
                        format_number(snapshot.queue_wait_count),
                    ),
                    (
                        t!("monitor.engine_queue_wait_avg").into_owned(),
                        format_seconds(snapshot.queue_wait_avg_seconds),
                    ),
                    (
                        t!("monitor.engine_queue_wait_p95").into_owned(),
                        format_seconds(snapshot.queue_wait_p95_seconds),
                    ),
                ],
            );
            let kv_capacity = snapshot.kv_capacity_tokens.map_or_else(
                || t!("monitor.engine_kv_capacity_na").into_owned(),
                |value| format_number(Some(value)),
            );
            let kv_cache = metric_tile(
                t!("monitor.engine_kv_cache").into_owned(),
                vec![
                    (
                        t!("monitor.engine_kv_used").into_owned(),
                        format_number(snapshot.kv_used_tokens),
                    ),
                    (t!("monitor.engine_kv_capacity").into_owned(), kv_capacity),
                    (
                        t!("monitor.engine_kv_util").into_owned(),
                        snapshot
                            .kv_utilization_pct
                            .map_or_else(|| "—".to_owned(), |value| format!("{value:.1}%")),
                    ),
                    (
                        t!("monitor.engine_kv_peak").into_owned(),
                        format_number(snapshot.kv_used_peak_tokens),
                    ),
                ],
            );
            let slots = metric_tile(
                t!("monitor.engine_slots").into_owned(),
                vec![
                    (
                        t!("monitor.engine_slots_value").into_owned(),
                        format_number(snapshot.request_slots),
                    ),
                    (
                        t!("monitor.engine_slots_running").into_owned(),
                        format_number(snapshot.requests_running),
                    ),
                    (
                        t!("monitor.engine_slots_waiting").into_owned(),
                        format_number(snapshot.requests_waiting),
                    ),
                    (
                        t!("monitor.engine_slots_running_peak").into_owned(),
                        format_number(snapshot.requests_running_peak),
                    ),
                    (
                        t!("monitor.engine_slots_waiting_peak").into_owned(),
                        format_number(snapshot.requests_waiting_peak),
                    ),
                ],
            );
            let kv_refused = metric_tile(
                t!("monitor.engine_kv_refused").into_owned(),
                vec![
                    (
                        t!("monitor.engine_kv_refused_admit").into_owned(),
                        format_number(snapshot.kv_refused_admit),
                    ),
                    (
                        t!("monitor.engine_kv_refused_grow").into_owned(),
                        format_number(snapshot.kv_refused_grow),
                    ),
                    (
                        t!("monitor.engine_kv_refused_total").into_owned(),
                        format_number(snapshot.kv_refused_total),
                    ),
                ],
            );
            let preemption = metric_tile(
                t!("monitor.engine_preemption").into_owned(),
                vec![
                    (
                        t!("monitor.engine_preemptions_total").into_owned(),
                        format_number(snapshot.preemptions_total),
                    ),
                    (
                        t!("monitor.engine_requests_preempted").into_owned(),
                        format_number(snapshot.requests_preempted),
                    ),
                    (
                        t!("monitor.engine_preemption_seconds").into_owned(),
                        format_seconds(snapshot.preemption_seconds_total),
                    ),
                ],
            );
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(theme::s_8())
                .w_full()
                .child(queue_wait)
                .child(kv_cache)
                .child(slots)
                .child(kv_refused)
                .child(preemption)
        }
    }
}

fn metric_tile(title: String, rows: Vec<(String, String)>) -> Div {
    let mut panel = div()
        .flex()
        .flex_col()
        .gap(theme::s_6())
        .flex_1()
        .min_w(theme::s_32() * 6.0)
        .p(theme::s_12())
        .bg(theme::wash())
        .border(theme::border_1())
        .border_color(theme::line())
        .rounded(theme::r_8())
        .child(
            theme::type_detail(div())
                .font_weight(FontWeight::SEMIBOLD)
                .child(title),
        );
    for (label, value) in rows {
        panel = panel.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(theme::s_8())
                .child(theme::type_caption(div()).child(label))
                .child(theme::type_mono(div()).child(value)),
        );
    }
    panel
}

fn render_cache_clear_result(result: &Result<CacheClearResponse, String>) -> Div {
    match result {
        Ok(response) => {
            let mut panel = div()
                .flex()
                .flex_col()
                .gap(theme::s_4())
                .p(theme::s_12())
                .bg(theme::wash())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8())
                .child(
                    theme::type_detail(div())
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(t!("monitor.engine_cache_clear_done").into_owned()),
                );
            for line in cache_clear_summary_lines(response) {
                panel = panel.child(theme::type_detail(div()).child(line));
            }
            panel = panel.child(
                theme::type_mono(div())
                    .text_color(theme::text_muted())
                    .child(response.raw_body.clone()),
            );
            panel
        }
        Err(error) => div()
            .flex()
            .flex_col()
            .gap(theme::s_4())
            .p(theme::s_12())
            .bg(theme::danger_surface())
            .border(theme::border_1())
            .border_color(theme::danger())
            .rounded(theme::r_8())
            .child(
                theme::type_detail(div())
                    .text_color(theme::danger())
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(t!("monitor.engine_cache_clear_failed").into_owned()),
            )
            .child(
                theme::type_mono(div())
                    .text_color(theme::danger())
                    .child(error.clone()),
            ),
    }
}

/// Formats the cache-clear response as localized summary lines with raw numbers.
pub(crate) fn cache_clear_summary_lines(response: &CacheClearResponse) -> Vec<String> {
    let mut lines = vec![format!(
        "{}: {} · {}: {} · {}: {} · {}: {}",
        t!("monitor.engine_cache_clear_conversations"),
        format_u64(response.conversations),
        t!("monitor.engine_cache_clear_ram"),
        format_mib(response.ram_mib),
        t!("monitor.engine_cache_clear_disk_conversations"),
        format_u64(response.disk_conversations),
        t!("monitor.engine_cache_clear_disk"),
        format_mib(response.disk_mib),
    )];
    for (index, model) in response.models.iter().enumerate() {
        let name = model
            .name
            .clone()
            .unwrap_or_else(|| format!("model {}", index + 1));
        lines.push(format!(
            "{name}: {}: {} · {}: {} · {}: {} · {}: {}",
            t!("monitor.engine_cache_clear_conversations"),
            format_u64(model.conversations),
            t!("monitor.engine_cache_clear_ram"),
            format_mib(model.ram_mib),
            t!("monitor.engine_cache_clear_disk_conversations"),
            format_u64(model.disk_conversations),
            t!("monitor.engine_cache_clear_disk"),
            format_mib(model.disk_mib),
        ));
    }
    lines
}

fn unavailable_text(reason: &EngineMetricsUnavailable) -> String {
    match reason {
        EngineMetricsUnavailable::NotReady => {
            t!("monitor.engine_metrics_unavailable_not_ready").into_owned()
        }
        EngineMetricsUnavailable::Unsupported => {
            t!("monitor.engine_metrics_unavailable_unsupported").into_owned()
        }
        EngineMetricsUnavailable::Network => {
            t!("monitor.engine_metrics_unavailable_network").into_owned()
        }
        EngineMetricsUnavailable::Error => {
            t!("monitor.engine_metrics_unavailable_error").into_owned()
        }
    }
}

fn format_number(value: Option<f64>) -> String {
    match value.filter(|number| number.is_finite()) {
        Some(number) if number.fract().abs() < 1e-6 => format!("{number:.0}"),
        Some(number) => format!("{number:.2}"),
        None => "—".to_owned(),
    }
}

fn format_seconds(value: Option<f64>) -> String {
    match value.filter(|number| number.is_finite()) {
        Some(number) if number < 1.0 => format!("{:.0} ms", number * 1000.0),
        Some(number) => format!("{number:.2} s"),
        None => "—".to_owned(),
    }
}

fn format_u64(value: Option<u64>) -> String {
    value.map_or_else(|| "—".to_owned(), |number| number.to_string())
}

fn format_mib(value: Option<f64>) -> String {
    value.filter(|number| number.is_finite()).map_or_else(
        || "—".to_owned(),
        |number| format!("{} MiB", format_number(Some(number))),
    )
}

fn now_unix_ms() -> u64 {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis());
    u64::try_from(ms).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_metrics_errors_for_ui_degradation() {
        assert_eq!(
            classify_metrics_error(&EngineMetricsError::Unsupported { status: 404 }),
            EngineMetricsUnavailable::Unsupported
        );
        assert_eq!(
            classify_metrics_error(&EngineMetricsError::Timeout),
            EngineMetricsUnavailable::Network
        );
        assert_eq!(
            classify_metrics_error(&EngineMetricsError::Network("refused".to_owned())),
            EngineMetricsUnavailable::Network
        );
        assert_eq!(
            classify_metrics_error(&EngineMetricsError::Http {
                status: 500,
                body: String::new()
            }),
            EngineMetricsUnavailable::Error
        );
        assert_eq!(
            classify_metrics_error(&EngineMetricsError::Invalid("bad".to_owned())),
            EngineMetricsUnavailable::Error
        );
    }

    #[test]
    fn formats_metric_numbers_and_durations() {
        assert_eq!(format_number(Some(120.0)), "120");
        assert_eq!(format_number(Some(1.25)), "1.25");
        assert_eq!(format_number(None), "—");
        assert_eq!(format_seconds(Some(0.3)), "300 ms");
        assert_eq!(format_seconds(Some(2.5)), "2.50 s");
        assert_eq!(format_seconds(None), "—");
    }

    #[test]
    fn cache_clear_summary_contains_totals_and_per_model_numbers() {
        let response = CacheClearResponse::from_json_body(
            r#"{"status":"ok","conversations":3,"ram_mib":120,"disk_conversations":2,"disk_mib":900,"models":[{"model_name":"qwen","conversations":3,"ram_mib":120,"disk_conversations":2,"disk_mib":900}]}"#,
        )
        .expect("parse");
        let lines = cache_clear_summary_lines(&response);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains('3'));
        assert!(lines[0].contains("120 MiB"));
        assert!(lines[0].contains("900 MiB"));
        assert!(lines[1].contains("qwen"));
        assert!(lines[1].contains("120 MiB"));
    }
}
