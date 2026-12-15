//! Plinth-inspired Gateway API Monitor page (`监控`):
//! - Time-window (`1h` / `24h` / `7d` / `30d`) & model filter bar + full reproducible JSON export
//! - 6-metric KPI banner (Requests, Remote Devices, Prompt Tokens, Completion Tokens, Avg Decode, Avg TTFT)
//! - 3 GPUI canvas charts (Request volume, Token volume, Avg Decode Speed)
//! - Structured tabular request log (latest 100 in UI, clickable expandable reproducible JSON)
//! - Collapsible OpenAI Connect Guide (`接入`) with multi-IP Base URL & real Model dropdowns
//! - Default-collapsed Engine Logs module at the bottom (latest 10 lines + scroll + 3 buttons)

use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};

use basalt_core::ApiKeyEntry;
use basalt_gateway::{GatewayRequestRecord, InFlightRequest};
use basalt_platform::net::build_endpoint_urls;
use basalt_platform::time::format_local_hms;
use basalt_ui::components::{
    Button, ButtonSize, ButtonVariant, Card, SegmentOption, segmented_track,
};
use basalt_ui::theme;
use gpui::{
    AnyElement, Bounds, ClipboardItem, Context, Div, FontWeight, InteractiveElement, IntoElement,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, PathBuilder, Pixels,
    Point, ScrollHandle, StatefulInteractiveElement, Styled, Window, canvas, deferred, div, fill,
    point, size,
};
use rust_i18n::t;

use crate::BasaltShell;
pub(crate) mod engine;

/// Maximum number of recent API requests rendered in the live Monitor table.
pub(crate) const MONITOR_VISIBLE_REQUESTS: usize = 100;

/// Number of engine log lines shown inside the Monitor Logs tab.
const EXPANDED_LOG_LINES: usize = 400;

/// Number of time buckets rendered across the 3 Monitor charts.
const CHART_BUCKETS: usize = 16;

/// Time range filter for Monitor KPIs, charts, and request table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TimeWindow {
    /// Last 1 hour.
    Hour1,
    /// Last 24 hours.
    #[default]
    Hours24,
    /// Last 7 days.
    Days7,
    /// Last 30 days.
    Days30,
}

impl TimeWindow {
    fn duration_ms(self) -> u64 {
        match self {
            Self::Hour1 => 3_600_000,
            Self::Hours24 => 86_400_000,
            Self::Days7 => 7 * 86_400_000,
            Self::Days30 => 30 * 86_400_000,
        }
    }

    fn bucket_label(self) -> String {
        match self {
            Self::Hour1 => t!("monitor.bucket_per_min").into_owned(),
            Self::Hours24 => t!("monitor.bucket_per_hour").into_owned(),
            Self::Days7 | Self::Days30 => t!("monitor.bucket_per_day").into_owned(),
        }
    }
}

/// Snippet language selector inside the Connect Guide card.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ConnectLang {
    /// Environment variable export snippet (`OPENAI_BASE_URL` / `OPENAI_API_KEY`).
    Shell,
    /// Direct HTTP `curl` chat completions request.
    #[default]
    Curl,
    /// Python `openai` SDK snippet.
    Python,
    /// Node.js `openai` SDK snippet.
    Node,
}

/// Target platform selector for Shell / curl syntax.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ConnectPlatform {
    /// Windows PowerShell / `curl.exe`.
    #[default]
    Windows,
    /// macOS / Linux POSIX shell.
    Posix,
}

/// Column identifiers for the Monitor API request table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReqCol {
    Time = 0,
    Source = 1,
    Model = 2,
    Input = 3,
    Output = 4,
    Ttft = 5,
    Prefill = 6,
    Decode = 7,
    Duration = 8,
    Result = 9,
}

impl ReqCol {
    const ALL: [Self; 10] = [
        Self::Time,
        Self::Source,
        Self::Model,
        Self::Input,
        Self::Output,
        Self::Ttft,
        Self::Prefill,
        Self::Decode,
        Self::Duration,
        Self::Result,
    ];

    const fn idx(self) -> usize {
        self as usize
    }

    fn label(self) -> String {
        match self {
            Self::Time => t!("monitor.col_time").into_owned(),
            Self::Source => t!("monitor.col_source").into_owned(),
            Self::Model => t!("monitor.col_model").into_owned(),
            Self::Input => t!("monitor.col_in").into_owned(),
            Self::Output => t!("monitor.col_out").into_owned(),
            Self::Ttft => t!("monitor.col_ttft").into_owned(),
            Self::Prefill => t!("monitor.col_pp").into_owned(),
            Self::Decode => t!("monitor.col_tg").into_owned(),
            Self::Duration => t!("monitor.col_dur").into_owned(),
            Self::Result => t!("monitor.col_result").into_owned(),
        }
    }

    /// Base width in multiples of `theme::s_8()` (`8px`).
    const fn base_units(self) -> f32 {
        match self {
            Self::Time => 9.0,
            Self::Source => 16.0,
            Self::Model => 24.0,
            Self::Input | Self::Output => 7.0,
            Self::Ttft | Self::Prefill | Self::Decode | Self::Duration => 8.0,
            Self::Result => 10.0,
        }
    }
}

/// Column sizing mode for the Monitor API request table.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ColWidthMode {
    /// Automatically adapts column widths to visible row contents.
    #[default]
    Auto,
    /// Uses user-dragged manual column widths.
    Manual,
}

/// Active second-level submenu inside the request-table right-click menu.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ColMenuSub {
    #[default]
    None,
    WidthMode,
    Visibility,
}

/// Active detail tab inside the Basalt-inspired Monitor lower panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum MonitorDetailTab {
    /// Structured API request log table (`请求记录`).
    #[default]
    Requests,
    /// Aggregated KPI banner & time-bucket charts (`趋势图表`).
    Trends,
    /// Live engine stdout/stderr log viewer (`引擎日志`).
    Logs,
}

/// Engine log level filter inside the Logs detail tab (mirrors Basalt's `All · Warnings`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum LogLevelFilter {
    #[default]
    All,
    Warnings,
}

/// UI state owned by [`BasaltShell`] for the Monitor tab.
#[expect(
    clippy::struct_excessive_bools,
    reason = "tracks independent foldout and dropdown toggles on the Monitor tab"
)]
pub(crate) struct MonitorState {
    pub(crate) time_window: TimeWindow,
    pub(crate) model_filter: Option<String>,
    pub(crate) filter_menu_open: bool,
    pub(crate) connect_expanded: bool,
    pub(crate) lang: ConnectLang,
    pub(crate) platform: ConnectPlatform,
    pub(crate) selected_url_idx: usize,
    pub(crate) url_menu_open: bool,
    pub(crate) selected_key_idx: usize,
    pub(crate) selected_model_idx: usize,
    pub(crate) model_menu_open: bool,
    pub(crate) expanded_request_id: Option<u64>,
    pub(crate) logs_scroll: ScrollHandle,
    pub(crate) export_notice: Option<String>,
    pub(crate) col_width_mode: ColWidthMode,
    pub(crate) col_visible: [bool; 10],
    pub(crate) col_units: [f32; 10],
    pub(crate) col_menu_open: bool,
    pub(crate) col_menu_pos: Option<Point<Pixels>>,
    pub(crate) col_menu_sub: ColMenuSub,
    pub(crate) col_resizing: Option<(ReqCol, f32, f32)>,
    pub(crate) model_only_filter: bool,
    pub(crate) detail_tab: MonitorDetailTab,
    pub(crate) log_filter: LogLevelFilter,
    pub(crate) engine: engine::EngineMonitorState,
}

impl Default for MonitorState {
    fn default() -> Self {
        Self {
            time_window: TimeWindow::Hours24,
            model_filter: None,
            filter_menu_open: false,
            connect_expanded: false,
            lang: ConnectLang::Curl,
            platform: ConnectPlatform::Windows,
            selected_url_idx: 0,
            url_menu_open: false,
            selected_key_idx: 0,
            selected_model_idx: 0,
            model_menu_open: false,
            expanded_request_id: None,
            logs_scroll: ScrollHandle::new(),
            export_notice: None,
            col_width_mode: ColWidthMode::Auto,
            col_visible: [true; 10],
            col_units: ReqCol::ALL.map(ReqCol::base_units),
            col_menu_open: false,
            col_menu_pos: None,
            col_menu_sub: ColMenuSub::None,
            col_resizing: None,
            model_only_filter: true,
            detail_tab: MonitorDetailTab::Requests,
            log_filter: LogLevelFilter::All,
            engine: engine::EngineMonitorState::default(),
        }
    }
}

impl MonitorState {
    pub(crate) fn with_visible_columns(columns: &[bool]) -> Self {
        let mut state = Self::default();
        if columns.len() == state.col_visible.len() && columns.iter().any(|visible| *visible) {
            state.col_visible.copy_from_slice(columns);
        }
        state
    }

    pub(crate) fn toggle_col_visible(&mut self, col: ReqCol) {
        let idx = col.idx();
        let currently_on = self.col_visible[idx];
        let visible_count = self.col_visible.iter().filter(|&&v| v).count();
        if currently_on && visible_count <= 1 {
            return;
        }
        self.col_visible[idx] = !currently_on;
    }

    pub(crate) fn reset_col_widths(&mut self) {
        self.col_units = ReqCol::ALL.map(ReqCol::base_units);
    }

    pub(crate) fn reset_all_columns(&mut self) {
        self.col_width_mode = ColWidthMode::Auto;
        self.col_visible = [true; 10];
        self.reset_col_widths();
        self.col_resizing = None;
    }
}

/// Aggregated bucket stats for the 3 Monitor charts.
#[derive(Clone, Copy, Debug, Default)]
struct ChartBucket {
    ok_count: u64,
    err_count: u64,
    prompt_tokens: u64,
    completion_tokens: u64,
    tps_sum: f64,
    tps_samples: u64,
}

impl ChartBucket {
    fn avg_tps(self) -> Option<f64> {
        if self.tps_samples == 0 {
            None
        } else {
            Some(self.tps_sum / self.tps_samples as f64)
        }
    }
}

/// Returns `true` when `ip` represents a remote LAN/external client rather than loopback.
fn is_remote_ip(ip: Option<&str>) -> bool {
    let Some(ip) = ip else {
        return false;
    };
    let trimmed = ip.trim();
    !trimmed.is_empty()
        && trimmed != "127.0.0.1"
        && trimmed != "::1"
        && trimmed != "localhost"
        && !trimmed.starts_with("127.")
}

/// Formats large token counts compactly (`512`, `5.8K`, `3.8M`).
fn format_compact_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Formats milliseconds concisely (`149 ms` / `2.34 s`).
fn format_latency_ms(ms: u64) -> String {
    if ms >= 1_000 {
        format!("{:.2}s", ms as f64 / 1000.0)
    } else {
        format!("{ms}ms")
    }
}

fn now_unix_ms() -> u64 {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    u64::try_from(ms).unwrap_or(u64::MAX)
}

/// Generates a copy-pasteable OpenAI Chat Completions snippet for the chosen language & OS.
#[must_use]
pub(crate) fn build_connect_snippet(
    lang: ConnectLang,
    platform: ConnectPlatform,
    base_url: &str,
    api_key: &str,
    model: &str,
) -> String {
    let key_display = if api_key.is_empty() {
        "sk-local"
    } else {
        api_key
    };
    let model_display = if model.is_empty() {
        "local-model"
    } else {
        model
    };
    let base = base_url.trim_end_matches('/');

    match (lang, platform) {
        (ConnectLang::Shell, ConnectPlatform::Windows) => format!(
            "$env:OPENAI_BASE_URL = \"{base}\"\n\
             $env:OPENAI_API_KEY  = \"{key_display}\"\n\
             $env:OPENAI_MODEL    = \"{model_display}\""
        ),
        (ConnectLang::Shell, ConnectPlatform::Posix) => format!(
            "export OPENAI_BASE_URL=\"{base}\"\n\
             export OPENAI_API_KEY=\"{key_display}\"\n\
             export OPENAI_MODEL=\"{model_display}\""
        ),
        (ConnectLang::Curl, ConnectPlatform::Windows) => format!(
            "curl.exe -s \"{base}/chat/completions\" `\n  \
             -H \"Authorization: Bearer {key_display}\" `\n  \
             -H \"Content-Type: application/json\" `\n  \
             -d '{{\"model\":\"{model_display}\",\"messages\":[{{\"role\":\"user\",\"content\":\"hi\"}}]}}'"
        ),
        (ConnectLang::Curl, ConnectPlatform::Posix) => format!(
            "curl {base}/chat/completions \\\n  \
             -H \"Authorization: Bearer {key_display}\" \\\n  \
             -H \"Content-Type: application/json\" \\\n  \
             -d '{{\"model\": \"{model_display}\",\n       \
             \"messages\": [{{\"role\": \"user\", \"content\": \"hi\"}}]}}'"
        ),
        (ConnectLang::Python, _) => format!(
            "from openai import OpenAI\n\n\
             client = OpenAI(base_url=\"{base}\", api_key=\"{key_display}\")\n\
             resp = client.chat.completions.create(\n    \
             model=\"{model_display}\",\n    \
             messages=[{{\"role\": \"user\", \"content\": \"hi\"}}],\n\
             )\n\
             print(resp.choices[0].message.content)"
        ),
        (ConnectLang::Node, _) => format!(
            "import OpenAI from \"openai\";\n\n\
             const client = new OpenAI({{ baseURL: \"{base}\", apiKey: \"{key_display}\" }});\n\
             const resp = await client.chat.completions.create({{\n  \
             model: \"{model_display}\",\n  \
             messages: [{{ role: \"user\", content: \"hi\" }}],\n\
             }});\n\
             console.log(resp.choices[0].message.content);"
        ),
    }
}

/// Renders the OpenAI Connect Guide (`接入`) for embedding inside **Settings → Local Gateway**.
pub(crate) fn render_connect_card_for_settings(
    shell: &BasaltShell,
    cx: &mut Context<BasaltShell>,
) -> Div {
    let endpoint_urls = build_endpoint_urls(
        &shell.settings.gateway_host,
        shell.settings.gateway_port,
        &shell.local_ipv4s,
    );
    let mut model_choices = shell.gateway_models.clone();
    if model_choices.is_empty() {
        let fallback = shell
            .gateway
            .as_ref()
            .and_then(basalt_gateway::GatewayHandle::upstream)
            .map(|u| u.model_name)
            .filter(|name| !name.to_ascii_lowercase().ends_with(".exe"))
            .or_else(|| {
                shell
                    .selected_model
                    .as_ref()
                    .and_then(|p| p.file_stem())
                    .map(|s| s.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "local-model".to_owned());
        model_choices.push(fallback);
    }
    render_connect_card(
        &shell.monitor,
        &endpoint_urls,
        &shell.settings.gateway_api_keys,
        &model_choices,
        cx,
    )
}

/// Renders the Basalt-inspired **Monitor (`监控`)** page:
/// 1. 3-column Hero (Decode speed + chart | Prefill speed + chart | Live model & hardware summary)
/// 2. Unified Tabbed Detail Panel (Requests | Trends | Hardware | Logs with All/Warnings filter)
/// 3. Always-visible bottom Ticker footer (latest log line + session totals)
#[expect(
    clippy::too_many_lines,
    reason = "composes Basalt-style 3-column hero and tabbed detail panel"
)]
pub(crate) fn render_monitor_page(shell: &BasaltShell, cx: &mut Context<BasaltShell>) -> Div {
    let all_records = shell.gateway.as_ref().map_or_else(
        Vec::new,
        basalt_gateway::GatewayHandle::all_in_memory_requests,
    );

    let now_ms = now_unix_ms();
    let window_ms = shell.monitor.time_window.duration_ms();
    let cutoff_ms = now_ms.saturating_sub(window_ms);

    let mut seen_models = BTreeSet::new();
    for rec in &all_records {
        if let Some(m) = rec.model.as_deref().filter(|s| !s.is_empty()) {
            seen_models.insert(m.to_owned());
        }
    }
    let filter_models: Vec<String> = seen_models.into_iter().collect();

    let filtered: Vec<&GatewayRequestRecord> = all_records
        .iter()
        .filter(|rec| rec.timestamp_unix_ms >= cutoff_ms)
        .filter(|rec| match &shell.monitor.model_filter {
            Some(target) => rec.model.as_deref() == Some(target.as_str()),
            None => true,
        })
        .collect();

    let mut buckets = [ChartBucket::default(); CHART_BUCKETS];
    let bucket_span = (window_ms / CHART_BUCKETS as u64).max(1);
    for rec in &filtered {
        let offset = rec.timestamp_unix_ms.saturating_sub(cutoff_ms);
        let idx = usize::try_from(offset / bucket_span)
            .unwrap_or(CHART_BUCKETS - 1)
            .min(CHART_BUCKETS - 1);
        if (200..300).contains(&rec.status) {
            buckets[idx].ok_count += 1;
        } else {
            buckets[idx].err_count += 1;
        }
        buckets[idx].prompt_tokens = buckets[idx].prompt_tokens.saturating_add(rec.prompt_tokens);
        buckets[idx].completion_tokens = buckets[idx]
            .completion_tokens
            .saturating_add(rec.completion_tokens);
        if rec.tokens_per_sec > 0.0 {
            buckets[idx].tps_sum += rec.tokens_per_sec;
            buckets[idx].tps_samples += 1;
        }
    }
    let mut root = div()
        .flex()
        .flex_col()
        .gap(theme::s_12())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(theme::s_8())
                .child(theme::type_page_title(div()).child(t!("monitor.title").into_owned())),
        )
        .child(render_filter_toolbar(&shell.monitor, &filter_models, cx));

    if let Some(notice) = shell
        .monitor
        .export_notice
        .as_deref()
        .or(shell.logs_notice.as_deref())
    {
        root = root.child(
            div()
                .px(theme::s_12())
                .py(theme::s_8())
                .bg(theme::card())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8())
                .child(theme::type_detail(div()).child(notice.to_owned())),
        );
    }
    // --- Zone 0: Sci-Fi Real-Time Inference Core Banner -------------------------------------
    let in_flight = shell
        .gateway
        .as_ref()
        .map_or_default(basalt_gateway::GatewayHandle::in_flight_requests);
    root = root.child(render_scifi_inference_banner(
        &in_flight,
        shell.anim_phase,
        false,
    ));
    // --- Zone 1: Basalt 3-column Hero (Decode | Prefill | Status & Hardware) ----------------
    root = root.child(render_basalt_hero(shell, &filtered));
    root = root.child(engine::render_engine_metrics_card(shell, cx));
    // --- Zone 2: Basalt Tabbed Detail Panel (Requests | Trends | Logs) ----------------------
    let tab_track = segmented_track()
        .child(
            SegmentOption::new(
                "mon-tab-req",
                t!("monitor.tab_requests").into_owned(),
                shell.monitor.detail_tab == MonitorDetailTab::Requests,
            )
            .on_click(cx.listener(|this, _ev, _w, cx| {
                this.monitor.detail_tab = MonitorDetailTab::Requests;
                cx.notify();
            })),
        )
        .child(
            SegmentOption::new(
                "mon-tab-trends",
                t!("monitor.tab_trends").into_owned(),
                shell.monitor.detail_tab == MonitorDetailTab::Trends,
            )
            .on_click(cx.listener(|this, _ev, _w, cx| {
                this.monitor.detail_tab = MonitorDetailTab::Trends;
                cx.notify();
            })),
        )
        .child(
            SegmentOption::new(
                "mon-tab-logs",
                t!("monitor.tab_logs").into_owned(),
                shell.monitor.detail_tab == MonitorDetailTab::Logs,
            )
            .on_click(cx.listener(|this, _ev, _w, cx| {
                this.monitor.detail_tab = MonitorDetailTab::Logs;
                cx.notify();
            })),
        );

    let mut panel_header = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(theme::s_8())
        .w_full()
        .child(tab_track);

    if shell.monitor.detail_tab == MonitorDetailTab::Logs {
        panel_header = panel_header.child(
            segmented_track()
                .child(
                    SegmentOption::new(
                        "mon-log-all",
                        t!("monitor.log_filter_all").into_owned(),
                        shell.monitor.log_filter == LogLevelFilter::All,
                    )
                    .on_click(cx.listener(|this, _ev, _w, cx| {
                        this.monitor.log_filter = LogLevelFilter::All;
                        cx.notify();
                    })),
                )
                .child(
                    SegmentOption::new(
                        "mon-log-warn",
                        t!("monitor.log_filter_warn").into_owned(),
                        shell.monitor.log_filter == LogLevelFilter::Warnings,
                    )
                    .on_click(cx.listener(|this, _ev, _w, cx| {
                        this.monitor.log_filter = LogLevelFilter::Warnings;
                        cx.notify();
                    })),
                ),
        );
    }

    let active_body: AnyElement = match shell.monitor.detail_tab {
        MonitorDetailTab::Requests => render_requests_table(
            &shell.monitor,
            &in_flight,
            shell.anim_phase,
            &filtered,
            all_records.len(),
            cx,
        )
        .into_any_element(),
        MonitorDetailTab::Trends => div()
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .child(render_kpi_banner(&filtered))
            .child(render_charts_row(shell.monitor.time_window, &buckets))
            .into_any_element(),
        MonitorDetailTab::Logs => render_logs_tab_panel(shell, cx),
    };

    root = root.child(
        div()
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .child(panel_header)
            .child(active_body),
    );

    root
}

/// Renders Basalt's signature 3-column Hero strip: Decode | Prefill | Live Summary & Hardware.
#[expect(
    clippy::too_many_lines,
    reason = "renders 3 balanced Basalt hero columns (Decode chart, Prefill chart, and live summary/VRAM)"
)]
fn render_basalt_hero(shell: &BasaltShell, records: &[&GatewayRequestRecord]) -> Div {
    let mut tg_vals: Vec<f32> = Vec::new();
    let mut pp_vals: Vec<f32> = Vec::new();
    let mut last_ttft: Option<u64> = None;
    let mut last_hit_pct: Option<u32> = None;
    for rec in records {
        if rec.tokens_per_sec > 0.0 {
            tg_vals.push(rec.tokens_per_sec as f32);
        }
        if let Some(pp) = rec.prompt_tokens_per_sec.filter(|&v| v > 0.0) {
            pp_vals.push(pp as f32);
        }
        if let Some(t) = rec.ttft_ms {
            last_ttft = Some(t);
        }
        if rec.prompt_tokens > 0 {
            let pct = ((rec.cached_tokens as f64 / rec.prompt_tokens as f64) * 100.0)
                .round()
                .clamp(0.0, 100.0) as u32;
            last_hit_pct = Some(pct);
        }
    }

    let dec_hero = tg_vals
        .last()
        .map(|v| format!("{v:.1} tok/s"))
        .or_else(|| shell.supervisor.latest_speed().and_then(|s| s.decode_tps))
        .unwrap_or_else(|| "—".to_owned());
    let dec_avg = if tg_vals.is_empty() {
        None
    } else {
        Some(tg_vals.iter().sum::<f32>() / tg_vals.len() as f32)
    };
    let dec_sub = match (dec_avg, last_hit_pct) {
        (Some(avg), Some(hit)) => format!(
            "{} {avg:.1} tok/s  ·  {} {hit}%",
            t!("metric.avg_prefix"),
            t!("metric.cache_hit_prefix")
        ),
        (Some(avg), None) => format!("{} {avg:.1} tok/s", t!("metric.avg_prefix")),
        _ => t!("metric.speed_idle").into_owned(),
    };

    let pre_hero = pp_vals
        .last()
        .map(|v| format!("{v:.1} tok/s"))
        .or_else(|| shell.supervisor.latest_speed().and_then(|s| s.prompt))
        .unwrap_or_else(|| "—".to_owned());
    let pre_sub = last_ttft.map_or_else(
        || t!("metric.speed_idle").into_owned(),
        |ms| format!("TTFT {}", format_latency_ms(ms)),
    );

    let dec_col = hero_speed_col(
        &t!("metric.decode_speed"),
        &dec_hero,
        &dec_sub,
        &tg_vals,
        theme::synced(),
    );
    let pre_col = hero_speed_col(
        &t!("metric.prefill_speed"),
        &pre_hero,
        &pre_sub,
        &pp_vals,
        theme::signal(),
    );

    // Column 3: Live Model & Hardware utilization summary
    let snap = shell.telemetry.lock().clone();
    let active_model = shell
        .gateway_models
        .first()
        .cloned()
        .or_else(|| {
            shell
                .selected_model
                .as_ref()
                .and_then(|p| p.file_stem())
                .map(|s| s.to_string_lossy().into_owned())
        })
        .unwrap_or_else(|| "—".to_owned());
    let (vram_text, vram_ratio, gpu_line) = if let Some(gpu) = snap.hardware.gpus.first() {
        let used = gpu.used_vram_mib as f64 / 1024.0;
        let total = gpu.total_vram_mib as f64 / 1024.0;
        let ratio = if gpu.total_vram_mib > 0 {
            (gpu.used_vram_mib as f32 / gpu.total_vram_mib as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        (
            format!("{used:.1} / {total:.1} GiB ({:.0}%)", ratio * 100.0),
            ratio,
            format!(
                "GPU {}% · {}°C · {:.0}W",
                gpu.util_gpu_pct, gpu.temp_c, gpu.power_w
            ),
        )
    } else {
        ("—".to_owned(), 0.0, t!("hw.gpu_none").into_owned())
    };
    let ram_used = snap.hardware.used_ram_mib() as f64 / 1024.0;
    let ram_total = snap.hardware.total_ram_mib as f64 / 1024.0;
    let ram_ratio = snap.hardware.ram_ratio().clamp(0.0, 1.0);
    let ram_text = format!(
        "{ram_used:.1} / {ram_total:.1} GiB ({:.0}%)",
        ram_ratio * 100.0
    );

    let summary_col = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .justify_between()
        .gap(theme::s_8())
        .p(theme::s_12())
        .bg(theme::card())
        .border(theme::border_1())
        .border_color(theme::line())
        .rounded(theme::r_12())
        .child(
            div()
                .flex()
                .flex_col()
                .gap(theme::s_2())
                .child(
                    theme::type_caption(div())
                        .text_color(theme::text_muted())
                        .child(t!("monitor.col_model").into_owned()),
                )
                .child(
                    theme::type_mono(div())
                        .font_weight(FontWeight::SEMIBOLD)
                        .overflow_hidden()
                        .child(active_model),
                )
                .child(
                    theme::type_caption(div())
                        .text_color(theme::text_muted())
                        .child(gpu_line),
                ),
        )
        .child(hero_bar_row(
            "VRAM",
            &vram_text,
            vram_ratio,
            theme::metric_vram(),
        ))
        .child(hero_bar_row(
            "RAM",
            &ram_text,
            ram_ratio,
            theme::metric_ram(),
        ));

    div()
        .flex()
        .flex_row()
        .w_full()
        .gap(theme::s_8())
        .child(dec_col)
        .child(pre_col)
        .child(summary_col)
}

fn hero_speed_col(
    title: &str,
    hero: &str,
    subtitle: &str,
    samples_raw: &[f32],
    color: gpui::Hsla,
) -> Div {
    let tail_start = samples_raw.len().saturating_sub(24);
    let slice = &samples_raw[tail_start..];
    let max_val = slice.iter().copied().fold(0.0_f32, f32::max).max(1.0);
    let norm: Vec<f32> = slice
        .iter()
        .map(|&v| (v / max_val).clamp(0.0, 1.0))
        .collect();
    let chart = basalt_ui::metrics::Sparkline::new(norm, color);

    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .justify_between()
        .gap(theme::s_6())
        .p(theme::s_12())
        .bg(theme::card())
        .border(theme::border_1())
        .border_color(theme::line())
        .rounded(theme::r_12())
        .child(
            div()
                .flex()
                .flex_col()
                .gap(theme::s_2())
                .child(
                    theme::type_caption(div())
                        .text_color(theme::text_muted())
                        .child(title.to_owned()),
                )
                .child(
                    div()
                        .text_size(theme::fs_20())
                        .font_weight(FontWeight::BOLD)
                        .child(hero.to_owned()),
                )
                .child(
                    theme::type_caption(div())
                        .text_color(theme::text_muted())
                        .child(subtitle.to_owned()),
                ),
        )
        .child(chart)
}

fn hero_bar_row(label: &str, value_text: &str, ratio: f32, fill_color: gpui::Hsla) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(theme::s_2())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    theme::type_caption(div())
                        .text_color(theme::text_muted())
                        .child(label.to_owned()),
                )
                .child(
                    theme::type_mono(div())
                        .text_size(theme::fs_11())
                        .child(value_text.to_owned()),
                ),
        )
        .child(
            div()
                .w_full()
                .h(theme::s_6())
                .bg(theme::wash())
                .rounded(theme::r_4())
                .overflow_hidden()
                .child(
                    div()
                        .h_full()
                        .w(gpui::relative(ratio.clamp(0.0, 1.0)))
                        .bg(fill_color)
                        .rounded(theme::r_4()),
                ),
        )
}

/// Renders the Logs tab inside the Monitor panel (with All / Warnings filter and 3 log actions).
fn render_logs_tab_panel(shell: &BasaltShell, cx: &mut Context<BasaltShell>) -> AnyElement {
    let logs = shell.supervisor.logs();
    let filtered: Vec<&String> = logs
        .iter()
        .filter(|line| match shell.monitor.log_filter {
            LogLevelFilter::All => true,
            LogLevelFilter::Warnings => {
                let low = line.to_ascii_lowercase();
                low.contains("warn") || low.contains("error") || low.contains("[stderr]")
            }
        })
        .collect();
    let tail_start = filtered.len().saturating_sub(EXPANDED_LOG_LINES);
    let tail = &filtered[tail_start..];

    let actions = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(theme::s_8())
        .child(
            Button::new("btn-export-logs", t!("logs.export_action").into_owned())
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Small)
                .on_click(cx.listener(|this, _event, _window, _cx| {
                    this.export_logs_to_file();
                })),
        )
        .child(
            Button::new("btn-reveal-log-file", t!("logs.reveal_action").into_owned())
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Small)
                .on_click(cx.listener(|this, _event, _window, _cx| {
                    this.reveal_log_file();
                })),
        )
        .child(
            Button::new("btn-clear-logs", t!("logs.clear_action").into_owned())
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Small)
                .on_click(cx.listener(|this, _event, _window, cx| {
                    this.supervisor.clear_logs();
                    this.last_log_count = 0;
                    this.logs_notice = None;
                    cx.notify();
                })),
        );

    let mut log_inner = div().flex().flex_col().gap(theme::s_2()).w_full();
    if tail.is_empty() {
        log_inner = log_inner.child(
            theme::type_detail(div())
                .text_color(theme::text_muted())
                .child(t!("logs.empty_hint").into_owned()),
        );
    } else {
        for line in tail {
            log_inner = log_inner.child(theme::type_mono(div()).child((*line).clone()));
        }
    }

    Card::new()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(theme::s_8())
                .child(
                    theme::type_detail(div())
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(format!("{} ({})", t!("logs.title"), filtered.len())),
                )
                .child(actions),
        )
        .child(
            div()
                .id("monitor-engine-logs-scroll")
                .w_full()
                .h(theme::metric_tile_h() * 3.0)
                .overflow_y_scroll()
                .track_scroll(&shell.monitor.logs_scroll)
                .p(theme::s_8())
                .bg(theme::wash())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8())
                .child(log_inner),
        )
        .into_any_element()
}

/// Renders the Plinth-style top filter bar: time range, model filter dropdown, Refresh, Export, Clear.
#[expect(
    clippy::too_many_lines,
    reason = "composes time window segmented control, model filter dropdown, and toolbar actions"
)]
fn render_filter_toolbar(
    state: &MonitorState,
    filter_models: &[String],
    cx: &mut Context<BasaltShell>,
) -> Div {
    let time_track = segmented_track()
        .child(
            SegmentOption::new(
                "mon-win-1h",
                t!("monitor.win_1h").into_owned(),
                state.time_window == TimeWindow::Hour1,
            )
            .on_click(cx.listener(|this, _ev, _w, cx| {
                this.monitor.time_window = TimeWindow::Hour1;
                cx.notify();
            })),
        )
        .child(
            SegmentOption::new(
                "mon-win-24h",
                t!("monitor.win_24h").into_owned(),
                state.time_window == TimeWindow::Hours24,
            )
            .on_click(cx.listener(|this, _ev, _w, cx| {
                this.monitor.time_window = TimeWindow::Hours24;
                cx.notify();
            })),
        )
        .child(
            SegmentOption::new(
                "mon-win-7d",
                t!("monitor.win_7d").into_owned(),
                state.time_window == TimeWindow::Days7,
            )
            .on_click(cx.listener(|this, _ev, _w, cx| {
                this.monitor.time_window = TimeWindow::Days7;
                cx.notify();
            })),
        )
        .child(
            SegmentOption::new(
                "mon-win-30d",
                t!("monitor.win_30d").into_owned(),
                state.time_window == TimeWindow::Days30,
            )
            .on_click(cx.listener(|this, _ev, _w, cx| {
                this.monitor.time_window = TimeWindow::Days30;
                cx.notify();
            })),
        );

    let model_btn_label = state.model_filter.as_deref().map_or_else(
        || format!("{} ▾", t!("monitor.all_models")),
        |m| format!("{m} ▾"),
    );

    let mut bar = div().flex().flex_col().gap(theme::s_8()).w_full().child(
        div()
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
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(theme::s_8())
                    .child(time_track)
                    .child(
                        Button::new("btn-mon-model-filter", model_btn_label)
                            .variant(if state.filter_menu_open {
                                ButtonVariant::Primary
                            } else {
                                ButtonVariant::Standard
                            })
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(|this, _ev, _w, cx| {
                                this.monitor.filter_menu_open = !this.monitor.filter_menu_open;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme::s_8())
                    .child(
                        Button::new("btn-mon-refresh", t!("monitor.refresh_action").into_owned())
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(|this, _ev, _w, cx| {
                                this.refresh_gateway_models();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(
                            "btn-export-monitor-json",
                            t!("monitor.export_all_action").into_owned(),
                        )
                        .variant(ButtonVariant::Primary)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(|this, _ev, _w, _cx| {
                            this.export_monitor_report();
                        })),
                    )
                    .child(
                        Button::new(
                            "btn-clear-monitor-reqs",
                            t!("monitor.clear_requests").into_owned(),
                        )
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            if let Some(gw) = &this.gateway {
                                gw.clear_requests();
                            }
                            this.monitor.expanded_request_id = None;
                            this.monitor.export_notice = None;
                            cx.notify();
                        })),
                    ),
            ),
    );

    if state.filter_menu_open {
        let mut opts = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(theme::s_6())
            .p(theme::s_8())
            .bg(theme::card())
            .border(theme::border_1())
            .border_color(theme::line())
            .rounded(theme::r_8())
            .child(
                Button::new("mon-filter-all", t!("monitor.all_models").into_owned())
                    .variant(if state.model_filter.is_none() {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Standard
                    })
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(|this, _ev, _w, cx| {
                        this.monitor.model_filter = None;
                        this.monitor.filter_menu_open = false;
                        cx.notify();
                    })),
            );
        for (idx, m) in filter_models.iter().enumerate() {
            let model_name = m.clone();
            let active = state.model_filter.as_deref() == Some(m.as_str());
            opts = opts.child(
                Button::new(format!("mon-filter-m-{idx}"), m.clone())
                    .variant(if active {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Standard
                    })
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(move |this, _ev, _w, cx| {
                        this.monitor.model_filter = Some(model_name.clone());
                        this.monitor.filter_menu_open = false;
                        cx.notify();
                    })),
            );
        }
        bar = bar.child(opts);
    }

    bar
}

/// Renders the Plinth-style unified 6-metric KPI banner card.
fn render_kpi_banner(records: &[&GatewayRequestRecord]) -> Div {
    let total = records.len() as u64;
    let err_count = records
        .iter()
        .filter(|r| !(200..300).contains(&r.status))
        .count() as u64;
    let remote_count = records
        .iter()
        .filter(|r| is_remote_ip(r.remote_ip.as_deref()))
        .count() as u64;
    let prompt_tokens: u64 = records.iter().map(|r| r.prompt_tokens).sum();
    let completion_tokens: u64 = records.iter().map(|r| r.completion_tokens).sum();

    let (tps_sum, tps_n) = records.iter().fold((0.0_f64, 0_u64), |(s, n), r| {
        if r.tokens_per_sec > 0.0 {
            (s + r.tokens_per_sec, n + 1)
        } else {
            (s, n)
        }
    });
    let avg_tps = if tps_n > 0 {
        format!("{:.1} tok/s", tps_sum / tps_n as f64)
    } else {
        "—".to_owned()
    };

    let (ttft_sum, ttft_n) = records.iter().fold((0_u64, 0_u64), |(s, n), r| {
        if let Some(t) = r.ttft_ms {
            (s.saturating_add(t), n + 1)
        } else {
            (s, n)
        }
    });
    let avg_ttft = ttft_sum
        .checked_div(ttft_n)
        .map_or_else(|| "—".to_owned(), format_latency_ms);

    let req_sub = if err_count > 0 {
        format!("{err_count} {}", t!("monitor.kpi_errors_suffix"))
    } else {
        String::new()
    };

    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(theme::s_12())
        .w_full()
        .p(theme::s_16())
        .bg(theme::card())
        .border(theme::border_1())
        .border_color(theme::line())
        .rounded(theme::r_12())
        .child(kpi_col(
            &t!("monitor.kpi_req_short"),
            &total.to_string(),
            &req_sub,
        ))
        .child(kpi_col(
            &t!("monitor.kpi_remote"),
            &remote_count.to_string(),
            "",
        ))
        .child(kpi_col(
            &t!("monitor.kpi_prompt_tok"),
            &format_compact_tokens(prompt_tokens),
            "",
        ))
        .child(kpi_col(
            &t!("monitor.kpi_comp_tok"),
            &format_compact_tokens(completion_tokens),
            "",
        ))
        .child(kpi_col(&t!("monitor.kpi_avg_speed"), &avg_tps, ""))
        .child(kpi_col(&t!("monitor.kpi_avg_ttft"), &avg_ttft, ""))
}

fn kpi_col(label: &str, value: &str, sub: &str) -> Div {
    let mut col = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme::s_4())
        .child(
            theme::type_caption(div())
                .text_color(theme::text_muted())
                .child(label.to_owned()),
        )
        .child(
            div()
                .text_size(theme::fs_20())
                .font_weight(FontWeight::BOLD)
                .text_color(theme::text())
                .child(value.to_owned()),
        );
    if !sub.is_empty() {
        col = col.child(
            theme::type_caption(div())
                .text_color(theme::danger())
                .child(sub.to_owned()),
        );
    }
    col
}

/// Renders the 3 Plinth-style side-by-side GPUI canvas charts (Requests, Tokens, Avg Speed).
fn render_charts_row(window: TimeWindow, buckets: &[ChartBucket; CHART_BUCKETS]) -> Div {
    let badge = window.bucket_label();

    let req_pairs: Vec<(f32, f32)> = buckets
        .iter()
        .map(|b| (b.ok_count as f32, b.err_count as f32))
        .collect();
    let max_req = req_pairs.iter().map(|(a, b)| a + b).fold(0.0_f32, f32::max);

    let tok_pairs: Vec<(f32, f32)> = buckets
        .iter()
        .map(|b| (b.prompt_tokens as f32, b.completion_tokens as f32))
        .collect();
    let max_tok = tok_pairs.iter().map(|(a, b)| a + b).fold(0.0_f32, f32::max);

    let tps_series: Vec<Option<f32>> = buckets
        .iter()
        .map(|b| b.avg_tps().map(|v| v as f32))
        .collect();
    let max_tps = tps_series.iter().flatten().copied().fold(0.0_f32, f32::max);

    div()
        .flex()
        .flex_row()
        .gap(theme::s_12())
        .w_full()
        .child(render_stacked_bar_card(
            &t!("monitor.chart_requests"),
            &badge,
            &format!("{max_req:.0}"),
            req_pairs,
            theme::metric_cpu(),
            theme::danger(),
            &t!("monitor.legend_ok"),
            &t!("monitor.legend_err"),
        ))
        .child(render_stacked_bar_card(
            &t!("monitor.chart_tokens"),
            &badge,
            &format_compact_tokens(max_tok as u64),
            tok_pairs,
            theme::metric_ram(),
            theme::metric_power(),
            &t!("monitor.legend_in"),
            &t!("monitor.legend_out"),
        ))
        .child(render_speed_line_card(
            &t!("monitor.chart_speed"),
            &badge,
            &format!("{max_tps:.0}"),
            tps_series,
        ))
}

fn render_stacked_bar_card(
    title: &str,
    badge: &str,
    max_label: &str,
    pairs: Vec<(f32, f32)>,
    primary_color: gpui::Hsla,
    secondary_color: gpui::Hsla,
    legend_a: &str,
    legend_b: &str,
) -> Div {
    let plot = canvas(
        move |_bounds: Bounds<Pixels>, _window: &mut Window, _cx: &mut gpui::App| {},
        move |bounds: Bounds<Pixels>, (), window: &mut Window, _cx: &mut gpui::App| {
            let n = pairs.len().max(1);
            let max_v = pairs
                .iter()
                .map(|(a, b)| a + b)
                .fold(0.0_f32, f32::max)
                .max(1.0);
            let w_px = f32::from(bounds.size.width);
            let h_px = f32::from(bounds.size.height);
            let slot_w = w_px / n as f32;
            let bar_w = (slot_w * 0.65).max(3.0);
            let pad_x = (slot_w - bar_w) * 0.5;

            // Baseline
            window.paint_quad(fill(
                Bounds::new(
                    point(bounds.left(), bounds.bottom() - theme::border_1()),
                    size(bounds.size.width, theme::border_1()),
                ),
                theme::line(),
            ));

            for (i, (a, b)) in pairs.iter().enumerate() {
                let total = a + b;
                if total <= 0.0 {
                    continue;
                }
                let x = bounds.left() + gpui::px(i as f32 * slot_w + pad_x);
                let h_a = (a / max_v * (h_px - 4.0)).max(if *a > 0.0 { 2.0 } else { 0.0 });
                let h_b = (b / max_v * (h_px - 4.0)).max(if *b > 0.0 { 2.0 } else { 0.0 });
                if h_a > 0.0 {
                    window.paint_quad(fill(
                        Bounds::new(
                            point(x, bounds.bottom() - gpui::px(h_a)),
                            size(gpui::px(bar_w), gpui::px(h_a)),
                        ),
                        primary_color,
                    ));
                }
                if h_b > 0.0 {
                    window.paint_quad(fill(
                        Bounds::new(
                            point(x, bounds.bottom() - gpui::px(h_a + h_b)),
                            size(gpui::px(bar_w), gpui::px(h_b)),
                        ),
                        secondary_color,
                    ));
                }
            }
        },
    )
    .w_full()
    .h(theme::sparkline_h() + theme::s_20());

    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme::s_8())
        .p(theme::s_12())
        .bg(theme::card())
        .border(theme::border_1())
        .border_color(theme::line())
        .rounded(theme::r_12())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    theme::type_detail(div())
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title.to_owned()),
                )
                .child(
                    div()
                        .px(theme::s_6())
                        .py(theme::s_2())
                        .bg(theme::wash())
                        .border(theme::border_1())
                        .border_color(theme::line())
                        .rounded(theme::r_6())
                        .child(theme::type_caption(div()).child(badge.to_owned())),
                ),
        )
        .child(
            theme::type_caption(div())
                .text_color(theme::text_muted())
                .child(max_label.to_owned()),
        )
        .child(plot)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(theme::s_12())
                .child(legend_dot(primary_color, legend_a))
                .child(legend_dot(secondary_color, legend_b)),
        )
}

fn render_speed_line_card(
    title: &str,
    badge: &str,
    max_label: &str,
    series: Vec<Option<f32>>,
) -> Div {
    let color = theme::metric_vram();
    let plot = canvas(
        move |_bounds: Bounds<Pixels>, _window: &mut Window, _cx: &mut gpui::App| {},
        move |bounds: Bounds<Pixels>, (), window: &mut Window, _cx: &mut gpui::App| {
            let n = series.len().max(1);
            let max_v = series
                .iter()
                .flatten()
                .copied()
                .fold(0.0_f32, f32::max)
                .max(1.0);
            let w_px = f32::from(bounds.size.width);
            let h_px = f32::from(bounds.size.height);
            let step_x = if n > 1 { w_px / (n - 1) as f32 } else { w_px };

            window.paint_quad(fill(
                Bounds::new(
                    point(bounds.left(), bounds.bottom() - theme::border_1()),
                    size(bounds.size.width, theme::border_1()),
                ),
                theme::line(),
            ));

            let mut path = PathBuilder::stroke(theme::sparkline_stroke());
            let mut started_segment = false;
            let mut dots = Vec::new();
            for (i, val) in series.iter().enumerate() {
                if let Some(v) = val {
                    let x = bounds.left() + gpui::px(i as f32 * step_x);
                    let y = bounds.bottom() - gpui::px((*v / max_v * (h_px - 8.0)).max(2.0));
                    let pt = point(x, y);
                    dots.push(pt);
                    if started_segment {
                        path.line_to(pt);
                    } else {
                        path.move_to(pt);
                        started_segment = true;
                    }
                } else {
                    started_segment = false;
                }
            }
            if dots.len() >= 2
                && let Ok(built) = path.build()
            {
                window.paint_path(built, color);
            }
            let dot_sz = theme::metric_dot();
            let half = dot_sz * 0.5;
            for pt in dots {
                window.paint_quad(fill(
                    Bounds::new(point(pt.x - half, pt.y - half), size(dot_sz, dot_sz)),
                    color,
                ));
            }
        },
    )
    .w_full()
    .h(theme::sparkline_h() + theme::s_20());

    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap(theme::s_8())
        .p(theme::s_12())
        .bg(theme::card())
        .border(theme::border_1())
        .border_color(theme::line())
        .rounded(theme::r_12())
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    theme::type_detail(div())
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title.to_owned()),
                )
                .child(
                    div()
                        .px(theme::s_6())
                        .py(theme::s_2())
                        .bg(theme::wash())
                        .border(theme::border_1())
                        .border_color(theme::line())
                        .rounded(theme::r_6())
                        .child(theme::type_caption(div()).child(badge.to_owned())),
                ),
        )
        .child(
            theme::type_caption(div())
                .text_color(theme::text_muted())
                .child(max_label.to_owned()),
        )
        .child(plot)
        .child(legend_dot(color, "tok/s"))
}

fn legend_dot(color: gpui::Hsla, label: &str) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(theme::s_4())
        .child(
            div()
                .w(theme::metric_dot())
                .h(theme::metric_dot())
                .rounded(theme::r_4())
                .bg(color),
        )
        .child(
            theme::type_caption(div())
                .text_color(theme::text_muted())
                .child(label.to_owned()),
        )
}

/// Renders the OpenAI Chat Completions Connect Guide card (`接入`).
#[expect(
    clippy::too_many_lines,
    reason = "renders OpenAI API info, Base URL dropdown, key picker, real model dropdown, and code snippet"
)]
fn render_connect_card(
    state: &MonitorState,
    endpoint_urls: &[String],
    api_keys: &[ApiKeyEntry],
    model_choices: &[String],
    cx: &mut Context<BasaltShell>,
) -> Div {
    let selected_url_idx = state
        .selected_url_idx
        .min(endpoint_urls.len().saturating_sub(1));
    let base_url = endpoint_urls
        .get(selected_url_idx)
        .map_or("http://127.0.0.1:15554/v1", String::as_str);

    let toggle_label = if state.connect_expanded {
        format!("{} ({base_url}) ▾", t!("monitor.connect_title"))
    } else {
        format!("{} ({base_url}) ▸", t!("monitor.connect_title"))
    };

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(theme::s_8())
        .w_full()
        .child(
            Button::new("btn-toggle-connect", toggle_label)
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Small)
                .on_click(cx.listener(|this, _ev, _window, cx| {
                    this.monitor.connect_expanded = !this.monitor.connect_expanded;
                    cx.notify();
                })),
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
        .child(header);

    if !state.connect_expanded {
        return card;
    }

    let selected_model_idx = state
        .selected_model_idx
        .min(model_choices.len().saturating_sub(1));
    let active_model = model_choices
        .get(selected_model_idx)
        .map_or("local-model", String::as_str);

    let selected_key = api_keys
        .get(state.selected_key_idx)
        .or_else(|| api_keys.first());
    let key_secret = selected_key.map_or("", |k| k.key.as_str());
    let key_label = selected_key.map_or_else(
        || t!("monitor.connect_no_key").into_owned(),
        |k| k.name.clone(),
    );

    let base_url_copy = base_url.to_owned();
    let key_copy = key_secret.to_owned();
    let model_copy = active_model.to_owned();
    let snippet = build_connect_snippet(
        state.lang,
        state.platform,
        base_url,
        key_secret,
        active_model,
    );
    let snippet_copy = snippet.clone();

    let lang_track =
        segmented_track()
            .child(
                SegmentOption::new("conn-lang-shell", "Shell", state.lang == ConnectLang::Shell)
                    .on_click(cx.listener(|this, _ev, _w, cx| {
                        this.monitor.lang = ConnectLang::Shell;
                        cx.notify();
                    })),
            )
            .child(
                SegmentOption::new("conn-lang-curl", "curl", state.lang == ConnectLang::Curl)
                    .on_click(cx.listener(|this, _ev, _w, cx| {
                        this.monitor.lang = ConnectLang::Curl;
                        cx.notify();
                    })),
            )
            .child(
                SegmentOption::new(
                    "conn-lang-python",
                    "Python",
                    state.lang == ConnectLang::Python,
                )
                .on_click(cx.listener(|this, _ev, _w, cx| {
                    this.monitor.lang = ConnectLang::Python;
                    cx.notify();
                })),
            )
            .child(
                SegmentOption::new("conn-lang-node", "Node", state.lang == ConnectLang::Node)
                    .on_click(cx.listener(|this, _ev, _w, cx| {
                        this.monitor.lang = ConnectLang::Node;
                        cx.notify();
                    })),
            );

    let platform_track = segmented_track()
        .child(
            SegmentOption::new(
                "conn-os-win",
                "Windows",
                state.platform == ConnectPlatform::Windows,
            )
            .on_click(cx.listener(|this, _ev, _w, cx| {
                this.monitor.platform = ConnectPlatform::Windows;
                cx.notify();
            })),
        )
        .child(
            SegmentOption::new(
                "conn-os-posix",
                "macOS · Linux",
                state.platform == ConnectPlatform::Posix,
            )
            .on_click(cx.listener(|this, _ev, _w, cx| {
                this.monitor.platform = ConnectPlatform::Posix;
                cx.notify();
            })),
        );

    let mut key_row_controls = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(theme::s_6());
    if api_keys.is_empty() {
        key_row_controls = key_row_controls.child(
            div()
                .px(theme::s_8())
                .py(theme::s_4())
                .bg(theme::wash())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_6())
                .child(theme::type_mono(div()).child(key_label)),
        );
    } else {
        for (idx, item) in api_keys.iter().enumerate() {
            let active = idx == state.selected_key_idx.min(api_keys.len().saturating_sub(1));
            key_row_controls = key_row_controls.child(
                Button::new(format!("conn-key-pick-{idx}"), item.name.clone())
                    .variant(if active {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Standard
                    })
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(move |this, _ev, _w, cx| {
                        this.monitor.selected_key_idx = idx;
                        cx.notify();
                    })),
            );
        }
        key_row_controls = key_row_controls.child(
            Button::new("btn-copy-conn-key", t!("monitor.copy_action").into_owned())
                .variant(ButtonVariant::Standard)
                .size(ButtonSize::Small)
                .on_click(cx.listener(move |_this, _ev, _w, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(key_copy.clone()));
                })),
        );
    }

    let snippet_lines: Vec<String> = snippet.lines().map(ToOwned::to_owned).collect();

    card = card
        .child(connect_row(
            "API",
            div()
                .flex()
                .flex_col()
                .gap(theme::s_4())
                .child(
                    div().flex().flex_row().child(
                        div()
                            .px(theme::s_8())
                            .py(theme::s_4())
                            .bg(theme::wash())
                            .border(theme::border_1())
                            .border_color(theme::line())
                            .rounded(theme::r_6())
                            .child(
                                theme::type_detail(div())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("OpenAI"),
                            ),
                    ),
                )
                .child(
                    theme::type_caption(div()).child(t!("monitor.connect_api_desc").into_owned()),
                ),
        ))
        .child(connect_row(
            "Base URL",
            div()
                .flex()
                .flex_col()
                .gap(theme::s_6())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(theme::s_8())
                        .child(
                            Button::new("btn-pick-base-url", format!("{base_url} ▾"))
                                .variant(if state.url_menu_open {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Standard
                                })
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(|this, _ev, _w, cx| {
                                    this.monitor.url_menu_open = !this.monitor.url_menu_open;
                                    this.monitor.model_menu_open = false;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new(
                                "btn-copy-base-url",
                                t!("monitor.copy_action").into_owned(),
                            )
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                move |_this, _ev, _w, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        base_url_copy.clone(),
                                    ));
                                },
                            )),
                        ),
                )
                .child(if state.url_menu_open {
                    div()
                        .flex()
                        .flex_col()
                        .gap(theme::s_4())
                        .p(theme::s_8())
                        .bg(theme::wash())
                        .border(theme::border_1())
                        .border_color(theme::line())
                        .rounded(theme::r_8())
                        .children(endpoint_urls.iter().enumerate().map(|(idx, url)| {
                            Button::new(format!("conn-url-opt-{idx}"), url.clone())
                                .variant(if idx == selected_url_idx {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Standard
                                })
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(move |this, _ev, _w, cx| {
                                    this.monitor.selected_url_idx = idx;
                                    this.monitor.url_menu_open = false;
                                    cx.notify();
                                }))
                                .into_any_element()
                        }))
                        .into_any_element()
                } else {
                    div().into_any_element()
                })
                .child(
                    theme::type_caption(div()).child(t!("monitor.connect_url_hint").into_owned()),
                ),
        ))
        .child(connect_row(
            &t!("monitor.connect_key_label"),
            div()
                .flex()
                .flex_col()
                .gap(theme::s_4())
                .child(key_row_controls)
                .child(
                    theme::type_caption(div()).child(t!("monitor.connect_key_hint").into_owned()),
                ),
        ))
        .child(connect_row(
            &t!("monitor.connect_model_label"),
            div()
                .flex()
                .flex_col()
                .gap(theme::s_6())
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(theme::s_8())
                        .child(
                            Button::new("btn-pick-conn-model", format!("{active_model} ▾"))
                                .variant(if state.model_menu_open {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Standard
                                })
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(|this, _ev, _w, cx| {
                                    this.monitor.model_menu_open = !this.monitor.model_menu_open;
                                    this.monitor.url_menu_open = false;
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new(
                                "btn-copy-conn-model",
                                t!("monitor.copy_action").into_owned(),
                            )
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                move |_this, _ev, _w, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        model_copy.clone(),
                                    ));
                                },
                            )),
                        )
                        .child(
                            Button::new(
                                "btn-refresh-conn-models",
                                t!("chat.refresh_models").into_owned(),
                            )
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                |this, _ev, _w, cx| {
                                    this.refresh_gateway_models();
                                    cx.notify();
                                },
                            )),
                        ),
                )
                .child(if state.model_menu_open {
                    div()
                        .flex()
                        .flex_col()
                        .gap(theme::s_4())
                        .p(theme::s_8())
                        .bg(theme::wash())
                        .border(theme::border_1())
                        .border_color(theme::line())
                        .rounded(theme::r_8())
                        .children(model_choices.iter().enumerate().map(|(idx, m)| {
                            Button::new(format!("conn-model-opt-{idx}"), m.clone())
                                .variant(if idx == selected_model_idx {
                                    ButtonVariant::Primary
                                } else {
                                    ButtonVariant::Standard
                                })
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(move |this, _ev, _w, cx| {
                                    this.monitor.selected_model_idx = idx;
                                    this.monitor.model_menu_open = false;
                                    cx.notify();
                                }))
                                .into_any_element()
                        }))
                        .into_any_element()
                } else {
                    div().into_any_element()
                })
                .child(
                    theme::type_caption(div()).child(t!("monitor.connect_model_hint").into_owned()),
                ),
        ))
        .child(connect_row(
            &t!("monitor.connect_example_label"),
            div()
                .flex()
                .flex_col()
                .gap(theme::s_8())
                .w_full()
                .min_w_0()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(theme::s_8())
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .flex_wrap()
                                .items_center()
                                .gap(theme::s_8())
                                .child(lang_track)
                                .child(platform_track),
                        )
                        .child(
                            Button::new(
                                "btn-copy-conn-snippet",
                                t!("monitor.copy_snippet").into_owned(),
                            )
                            .variant(ButtonVariant::Standard)
                            .size(ButtonSize::Small)
                            .on_click(cx.listener(
                                move |_this, _ev, _w, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        snippet_copy.clone(),
                                    ));
                                },
                            )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .w_full()
                        .min_w_0()
                        .p(theme::s_12())
                        .bg(theme::wash())
                        .border(theme::border_1())
                        .border_color(theme::line())
                        .rounded(theme::r_8())
                        .children(snippet_lines.into_iter().map(|line| {
                            theme::type_mono(div())
                                .child(if line.is_empty() {
                                    " ".to_owned()
                                } else {
                                    line
                                })
                                .into_any_element()
                        })),
                ),
        ));

    card
}

fn connect_row(label: &str, content: Div) -> Div {
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap(theme::s_12())
        .w_full()
        .min_w_0()
        .child(
            div()
                .w(theme::s_32() + theme::s_32() + theme::s_24())
                .flex_shrink_0()
                .pt(theme::s_4())
                .child(
                    theme::type_caption(div())
                        .text_color(theme::text_muted())
                        .child(label.to_owned()),
                ),
        )
        .child(content.flex_1().min_w_0())
}

/// Computes auto-fit column widths (in multiples of `theme::s_8()`) from visible request rows.
fn compute_auto_col_units(rows: &[&GatewayRequestRecord]) -> [f32; 10] {
    let mut units = ReqCol::ALL.map(ReqCol::base_units);
    let mut max_source_chars = 10usize;
    let mut max_model_chars = 10usize;
    for rec in rows {
        let ip_len = rec.remote_ip.as_deref().unwrap_or("127.0.0.1").len();
        let remote_extra = if is_remote_ip(rec.remote_ip.as_deref()) {
            6
        } else {
            0
        };
        max_source_chars = max_source_chars.max(ip_len + remote_extra);
        max_model_chars = max_model_chars.max(request_model_label(rec).chars().count());
    }
    units[ReqCol::Source.idx()] = ((max_source_chars as f32) * 0.9 + 2.0).clamp(11.0, 26.0);
    units[ReqCol::Model.idx()] = ((max_model_chars as f32) * 0.9 + 3.0).clamp(14.0, 42.0);
    units
}

fn col_width_px(units: f32) -> Pixels {
    theme::s_8() * units.clamp(5.0, 56.0)
}

/// Renders the floating Windows-style multi-level right-click column menu at the cursor position.
pub(crate) fn render_col_context_menu_overlay(
    shell: &BasaltShell,
    window: &Window,
    cx: &mut Context<BasaltShell>,
) -> AnyElement {
    if !shell.monitor.col_menu_open {
        return div().into_any_element();
    }
    let vp = window.viewport_size();
    let raw = shell
        .monitor
        .col_menu_pos
        .unwrap_or_else(|| point(theme::s_32() * 10.0, theme::s_32() * 8.0));
    let menu_w = theme::s_32() * 11.5;
    let menu_h = theme::s_32() * 10.0;
    let max_x = (vp.width - menu_w).max(theme::s_8());
    let max_y = (vp.height - menu_h).max(theme::s_8());
    let pos_x = raw.x.clamp(theme::s_8(), max_x);
    let pos_y = raw.y.clamp(theme::s_8(), max_y);

    deferred(
        div()
            .id("mon-col-ctx-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _ev, _w, cx| {
                    this.monitor.col_menu_open = false;
                    this.monitor.col_menu_sub = ColMenuSub::None;
                    cx.notify();
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _ev, _w, cx| {
                    this.monitor.col_menu_open = false;
                    this.monitor.col_menu_sub = ColMenuSub::None;
                    cx.notify();
                }),
            )
            .child(
                div()
                    .id("mon-col-ctx-popup")
                    .occlude()
                    .absolute()
                    .left(pos_x)
                    .top(pos_y)
                    .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down(MouseButton::Right, |_ev, _w, cx| {
                        cx.stop_propagation();
                    })
                    .child(render_col_context_menu(&shell.monitor, cx)),
            ),
    )
    .with_priority(1)
    .into_any_element()
}

/// Returns `true` when `rec` represents a model inference request (chat/completion I/O)
/// rather than lightweight polling such as `GET /v1/models` or health checks.
fn is_model_inference_request(rec: &GatewayRequestRecord) -> bool {
    rec.path.contains("/chat/completions")
        || rec.path.contains("/completions")
        || rec.prompt_tokens > 0
        || rec.completion_tokens > 0
        || rec.tokens_per_sec > 0.0
}

/// Label shown in the Model column: the model id for inference requests, or
/// `METHOD /path` for non-inference calls such as `GET /v1/models`.
fn request_model_label(rec: &GatewayRequestRecord) -> String {
    if let Some(model) = rec.model.as_deref().filter(|s| !s.is_empty()) {
        return model.to_owned();
    }
    let method = rec.method.trim();
    let path = rec.path.trim();
    if method.is_empty() {
        path.to_owned()
    } else {
        format!("{method} {path}")
    }
}

/// Renders the multi-level right-click column configuration menu.
#[expect(
    clippy::too_many_lines,
    reason = "renders level-1 menu and level-2 width-mode / column-visibility submenus"
)]
fn render_col_context_menu(state: &MonitorState, cx: &mut Context<BasaltShell>) -> Div {
    let l1_width_active = state.col_menu_sub == ColMenuSub::WidthMode;
    let l1_vis_active = state.col_menu_sub == ColMenuSub::Visibility;

    let level1 = div()
        .flex()
        .flex_col()
        .gap(theme::s_2())
        .p(theme::s_6())
        .w(theme::s_32() * 5.5)
        .bg(theme::card())
        .border(theme::border_1())
        .border_color(theme::line())
        .rounded(theme::r_8())
        .shadow(theme::elev_2())
        .child(
            div()
                .id("mon-col-menu-l1-width")
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px(theme::s_8())
                .py(theme::s_6())
                .rounded(theme::r_6())
                .bg(if l1_width_active {
                    theme::wash_strong()
                } else {
                    theme::card()
                })
                .cursor_pointer()
                .hover(|s| s.bg(theme::wash()))
                .on_mouse_move(cx.listener(|this, _ev, _w, cx| {
                    if this.monitor.col_menu_sub != ColMenuSub::WidthMode {
                        this.monitor.col_menu_sub = ColMenuSub::WidthMode;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(|this, _ev, _w, cx| {
                    this.monitor.col_menu_sub = ColMenuSub::WidthMode;
                    cx.notify();
                }))
                .child(theme::type_detail(div()).child(t!("monitor.col_menu_width").into_owned()))
                .child(
                    theme::type_caption(div())
                        .text_color(theme::text_muted())
                        .child("▸"),
                ),
        )
        .child(
            div()
                .id("mon-col-menu-l1-vis")
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .px(theme::s_8())
                .py(theme::s_6())
                .rounded(theme::r_6())
                .bg(if l1_vis_active {
                    theme::wash_strong()
                } else {
                    theme::card()
                })
                .cursor_pointer()
                .hover(|s| s.bg(theme::wash()))
                .on_mouse_move(cx.listener(|this, _ev, _w, cx| {
                    if this.monitor.col_menu_sub != ColMenuSub::Visibility {
                        this.monitor.col_menu_sub = ColMenuSub::Visibility;
                        cx.notify();
                    }
                }))
                .on_click(cx.listener(|this, _ev, _w, cx| {
                    this.monitor.col_menu_sub = ColMenuSub::Visibility;
                    cx.notify();
                }))
                .child(theme::type_detail(div()).child(t!("monitor.col_menu_visible").into_owned()))
                .child(
                    theme::type_caption(div())
                        .text_color(theme::text_muted())
                        .child("▸"),
                ),
        )
        .child(
            div()
                .h(theme::border_1())
                .bg(theme::line())
                .my(theme::s_2()),
        )
        .child(
            div()
                .id("mon-col-menu-reset-all")
                .px(theme::s_8())
                .py(theme::s_6())
                .rounded(theme::r_6())
                .cursor_pointer()
                .hover(|s| s.bg(theme::wash()))
                .on_click(cx.listener(|this, _ev, _w, cx| {
                    this.monitor.reset_all_columns();
                    this.persist_monitor_columns();
                    this.monitor.col_menu_open = false;
                    this.monitor.col_menu_sub = ColMenuSub::None;
                    cx.notify();
                }))
                .child(
                    theme::type_detail(div()).child(t!("monitor.col_menu_reset_all").into_owned()),
                ),
        )
        .child(
            div()
                .id("mon-col-menu-close")
                .px(theme::s_8())
                .py(theme::s_4())
                .rounded(theme::r_6())
                .cursor_pointer()
                .hover(|s| s.bg(theme::wash()))
                .on_click(cx.listener(|this, _ev, _w, cx| {
                    this.monitor.col_menu_open = false;
                    this.monitor.col_menu_sub = ColMenuSub::None;
                    cx.notify();
                }))
                .child(
                    theme::type_caption(div())
                        .text_color(theme::text_muted())
                        .child(t!("monitor.col_menu_close").into_owned()),
                ),
        );

    let mut wrapper = div()
        .flex()
        .flex_row()
        .items_start()
        .gap(theme::s_4())
        .child(level1);

    match state.col_menu_sub {
        ColMenuSub::WidthMode => {
            let is_auto = state.col_width_mode == ColWidthMode::Auto;
            let level2 = div()
                .flex()
                .flex_col()
                .gap(theme::s_2())
                .p(theme::s_6())
                .w(theme::s_32() * 5.5)
                .bg(theme::card())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8())
                .shadow(theme::elev_2())
                .child(
                    div()
                        .id("mon-col-mode-auto")
                        .px(theme::s_8())
                        .py(theme::s_6())
                        .rounded(theme::r_6())
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::wash()))
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            this.monitor.col_width_mode = ColWidthMode::Auto;
                            this.monitor.col_menu_open = false;
                            this.monitor.col_menu_sub = ColMenuSub::None;
                            cx.notify();
                        }))
                        .child(theme::type_detail(div()).child(format!(
                            "{} {}",
                            if is_auto { "✓" } else { " " },
                            t!("monitor.col_mode_auto")
                        ))),
                )
                .child(
                    div()
                        .id("mon-col-mode-manual")
                        .px(theme::s_8())
                        .py(theme::s_6())
                        .rounded(theme::r_6())
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::wash()))
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            this.monitor.col_width_mode = ColWidthMode::Manual;
                            this.monitor.col_menu_open = false;
                            this.monitor.col_menu_sub = ColMenuSub::None;
                            cx.notify();
                        }))
                        .child(theme::type_detail(div()).child(format!(
                            "{} {}",
                            if is_auto { " " } else { "✓" },
                            t!("monitor.col_mode_manual")
                        ))),
                )
                .child(
                    div()
                        .h(theme::border_1())
                        .bg(theme::line())
                        .my(theme::s_2()),
                )
                .child(
                    div()
                        .id("mon-col-reset-widths")
                        .px(theme::s_8())
                        .py(theme::s_6())
                        .rounded(theme::r_6())
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::wash()))
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            this.monitor.reset_col_widths();
                            this.monitor.col_menu_open = false;
                            this.monitor.col_menu_sub = ColMenuSub::None;
                            cx.notify();
                        }))
                        .child(
                            theme::type_detail(div())
                                .child(t!("monitor.col_menu_reset_widths").into_owned()),
                        ),
                );
            wrapper = wrapper.child(level2);
        }
        ColMenuSub::Visibility => {
            let mut level2 = div()
                .flex()
                .flex_col()
                .gap(theme::s_2())
                .p(theme::s_6())
                .w(theme::s_32() * 5.0)
                .bg(theme::card())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8())
                .shadow(theme::elev_2());
            for col in ReqCol::ALL {
                let checked = state.col_visible[col.idx()];
                level2 = level2.child(
                    div()
                        .id(format!("mon-col-vis-{}", col.idx()))
                        .px(theme::s_8())
                        .py(theme::s_4())
                        .rounded(theme::r_6())
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::wash()))
                        .on_click(cx.listener(move |this, _ev, _w, cx| {
                            this.monitor.toggle_col_visible(col);
                            this.persist_monitor_columns();
                            cx.notify();
                        }))
                        .child(theme::type_detail(div()).child(format!(
                            "{} {}",
                            if checked { "✓" } else { " " },
                            col.label()
                        ))),
                );
            }
            level2 = level2
                .child(
                    div()
                        .h(theme::border_1())
                        .bg(theme::line())
                        .my(theme::s_2()),
                )
                .child(
                    div()
                        .id("mon-col-show-all")
                        .px(theme::s_8())
                        .py(theme::s_4())
                        .rounded(theme::r_6())
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::wash()))
                        .on_click(cx.listener(|this, _ev, _w, cx| {
                            this.monitor.col_visible = [true; 10];
                            this.persist_monitor_columns();
                            cx.notify();
                        }))
                        .child(
                            theme::type_detail(div())
                                .child(t!("monitor.col_menu_show_all").into_owned()),
                        ),
                );
            wrapper = wrapper.child(div().pt(theme::s_32()).child(level2));
        }
        ColMenuSub::None => {}
    }

    wrapper
}

/// Renders the Plinth-style structured request table (`请求记录`), capped to latest 100 rows,
/// with auto-fit / manual drag-resizable columns and a multi-level right-click header menu.
#[expect(
    clippy::too_many_lines,
    reason = "renders tabular header, resizable columns, right-click submenu, status pills, and JSON"
)]
fn render_requests_table(
    state: &MonitorState,
    in_flight: &[InFlightRequest],
    anim_phase: u64,
    filtered: &[&GatewayRequestRecord],
    total_all: usize,
    cx: &mut Context<BasaltShell>,
) -> Div {
    let visible: Vec<&GatewayRequestRecord> = filtered
        .iter()
        .rev()
        .copied()
        .filter(|rec| !state.model_only_filter || is_model_inference_request(rec))
        .take(MONITOR_VISIBLE_REQUESTS)
        .collect();

    let count_badge = format!(
        "{} / {} {}",
        visible.len(),
        total_all,
        t!("monitor.count_unit")
    );
    let width_mode_label = match state.col_width_mode {
        ColWidthMode::Auto => t!("monitor.col_mode_auto_short").into_owned(),
        ColWidthMode::Manual => t!("monitor.col_mode_manual_short").into_owned(),
    };

    let header = div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(theme::s_8())
        .w_full()
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(theme::s_8())
                .child(
                    theme::type_detail(div())
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(t!("monitor.requests_title").into_owned()),
                )
                .child(
                    theme::type_caption(div())
                        .text_color(theme::text_muted())
                        .child(t!("monitor.col_right_click_hint").into_owned()),
                ),
        )
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(theme::s_6())
                .child(
                    Button::new(
                        "btn-mon-model-only",
                        t!("monitor.filter_model_only").into_owned(),
                    )
                    .variant(if state.model_only_filter {
                        ButtonVariant::Primary
                    } else {
                        ButtonVariant::Standard
                    })
                    .size(ButtonSize::Small)
                    .on_click(cx.listener(|this, _ev, _w, cx| {
                        this.monitor.model_only_filter = !this.monitor.model_only_filter;
                        cx.notify();
                    })),
                )
                .child(
                    Button::new("btn-mon-col-config", format!("{width_mode_label} ▾"))
                        .variant(if state.col_menu_open {
                            ButtonVariant::Primary
                        } else {
                            ButtonVariant::Standard
                        })
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(|this, ev: &gpui::ClickEvent, _w, cx| {
                            this.monitor.col_menu_open = !this.monitor.col_menu_open;
                            if this.monitor.col_menu_open {
                                this.monitor.col_menu_pos = Some(ev.position());
                                if this.monitor.col_menu_sub == ColMenuSub::None {
                                    this.monitor.col_menu_sub = ColMenuSub::WidthMode;
                                }
                            }
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .px(theme::s_8())
                        .py(theme::s_2())
                        .bg(theme::wash())
                        .border(theme::border_1())
                        .border_color(theme::line())
                        .rounded(theme::r_6())
                        .child(theme::type_caption(div()).child(count_badge)),
                ),
        );

    let mut card = div()
        .flex()
        .flex_col()
        .gap(theme::s_6())
        .p(theme::s_16())
        .bg(theme::card())
        .border(theme::border_1())
        .border_color(theme::line())
        .rounded(theme::r_12())
        .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, _w, cx| {
            if let Some((col, start_x, start_units)) = this.monitor.col_resizing {
                let cur_x: f32 = ev.position.x.into();
                let delta_units = (cur_x - start_x) / 8.0;
                this.monitor.col_units[col.idx()] = (start_units + delta_units).clamp(5.0, 56.0);
                cx.notify();
            }
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|this, _ev: &MouseUpEvent, _w, cx| {
                if this.monitor.col_resizing.take().is_some() {
                    cx.notify();
                }
            }),
        )
        .child(header);

    if visible.is_empty() && in_flight.is_empty() {
        return card.child(
            theme::type_detail(div())
                .text_color(theme::text_muted())
                .child(t!("monitor.requests_empty").into_owned()),
        );
    }

    let units = match state.col_width_mode {
        ColWidthMode::Auto => compute_auto_col_units(&visible),
        ColWidthMode::Manual => state.col_units,
    };
    let is_manual = state.col_width_mode == ColWidthMode::Manual;
    let visible_cols: Vec<ReqCol> = ReqCol::ALL
        .into_iter()
        .filter(|c| state.col_visible[c.idx()])
        .collect();

    // Table header row (right-click opens multi-level column menu; in manual mode each column
    // carries a draggable right-edge resize handle).
    let mut header_row = div()
        .id("mon-req-header-row")
        .flex()
        .flex_row()
        .items_center()
        .gap(theme::s_8())
        .w_full()
        .px(theme::s_8())
        .py(theme::s_4())
        .border_b(theme::border_1())
        .border_color(theme::line())
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|this, ev: &MouseDownEvent, _w, cx| {
                this.monitor.col_menu_open = true;
                this.monitor.col_menu_pos = Some(ev.position);
                if this.monitor.col_menu_sub == ColMenuSub::None {
                    this.monitor.col_menu_sub = ColMenuSub::WidthMode;
                }
                cx.notify();
            }),
        );

    for &col in &visible_cols {
        let w = col_width_px(units[col.idx()]);
        let cur_units = units[col.idx()];
        let is_flex_model = !is_manual && col == ReqCol::Model;
        let mut cell = if is_flex_model {
            div()
                .flex_1()
                .min_w(theme::s_32() * 3.0)
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .overflow_hidden()
        } else {
            div()
                .w(w)
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .overflow_hidden()
        };
        cell = cell.child(
            theme::type_caption(div())
                .text_color(theme::text_muted())
                .child(col.label()),
        );
        if is_manual {
            cell = cell.child(
                div()
                    .id(format!("mon-col-grip-{}", col.idx()))
                    .w(theme::s_4())
                    .h(theme::s_16())
                    .rounded(theme::r_4())
                    .bg(theme::line())
                    .cursor_col_resize()
                    .hover(|s| s.bg(theme::signal()))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, ev: &MouseDownEvent, _w, cx| {
                            let start_x: f32 = ev.position.x.into();
                            this.monitor.col_resizing = Some((col, start_x, cur_units));
                            cx.notify();
                        }),
                    ),
            );
        }
        header_row = header_row.child(cell);
    }
    card = card.child(header_row);

    let now_ms = now_unix_ms();
    let spinner_glyph = SPINNER_FRAMES[(anim_phase as usize) % SPINNER_FRAMES.len()];
    for live in in_flight {
        let elapsed_ms = now_ms.saturating_sub(live.started_unix_ms);
        let ip_str = live
            .remote_ip
            .clone()
            .unwrap_or_else(|| "127.0.0.1".to_owned());
        let remote = is_remote_ip(live.remote_ip.as_deref());
        let model_label = if live.model.is_empty() {
            t!("monitor.status_inferring").into_owned()
        } else {
            live.model.clone()
        };
        let out_str = if live.est_output_tokens > 0 {
            format!("~{}", live.est_output_tokens)
        } else {
            "…".to_owned()
        };
        let ttft_str = live.first_token_unix_ms.map_or_else(
            || "…".to_owned(),
            |t| format_latency_ms(t.saturating_sub(live.started_unix_ms)),
        );
        let tg_str = match live.first_token_unix_ms {
            Some(ft) if live.est_output_tokens > 0 => {
                let gen_ms = now_ms.saturating_sub(ft).max(1);
                format!(
                    "{:.0}/s",
                    live.est_output_tokens as f64 / (gen_ms as f64 / 1000.0)
                )
            }
            _ => "⚡".to_owned(),
        };
        let dur_str = format_latency_ms(elapsed_ms);

        let mut live_row = div()
            .id(format!("mon-req-live-{}", live.id))
            .flex()
            .flex_row()
            .items_center()
            .gap(theme::s_8())
            .w_full()
            .px(theme::s_8())
            .py(theme::s_6())
            .bg(theme::wash_strong())
            .border_l_2()
            .border_color(theme::signal())
            .rounded(theme::r_4());

        for &col in &visible_cols {
            let w = col_width_px(units[col.idx()]);
            let cell = match col {
                ReqCol::Time => col_cell(&format_local_hms(live.started_unix_ms), w, false),
                ReqCol::Source => {
                    let mut source_cell = div()
                        .w(w)
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(theme::s_4())
                        .overflow_hidden()
                        .child(
                            theme::type_mono(div())
                                .text_size(theme::fs_11())
                                .child(ip_str.clone()),
                        );
                    if remote {
                        source_cell = source_cell.child(
                            div()
                                .px(theme::s_4())
                                .bg(theme::wash())
                                .border(theme::border_1())
                                .border_color(theme::signal_line())
                                .rounded(theme::r_4())
                                .child(
                                    theme::type_caption(div())
                                        .text_color(theme::signal())
                                        .child(t!("monitor.remote_badge").into_owned()),
                                ),
                        );
                    }
                    source_cell
                }
                ReqCol::Model => div().flex_1().min_w(w).overflow_hidden().child(
                    theme::type_mono(div())
                        .text_size(theme::fs_11())
                        .text_color(theme::signal())
                        .child(model_label.clone()),
                ),
                ReqCol::Input => col_cell("…", w, true),
                ReqCol::Output => col_cell(&out_str, w, true),
                ReqCol::Ttft => col_cell(&ttft_str, w, true),
                ReqCol::Prefill => col_cell("⚡", w, true),
                ReqCol::Decode => col_cell(&tg_str, w, true),
                ReqCol::Duration => col_cell(&dur_str, w, true),
                ReqCol::Result => div().w(w).flex_shrink_0().child(
                    div()
                        .px(theme::s_6())
                        .py(theme::s_2())
                        .bg(theme::card())
                        .border(theme::border_1())
                        .border_color(theme::signal_line())
                        .rounded(theme::r_4())
                        .child(
                            theme::type_caption(div())
                                .text_color(theme::signal())
                                .child(format!(
                                    "{spinner_glyph} {}",
                                    t!("monitor.status_inferring")
                                )),
                        ),
                ),
            };
            live_row = live_row.child(cell);
        }
        card = card.child(live_row);
    }

    for rec in visible {
        let rec_id = rec.id;
        let is_open = state.expanded_request_id == Some(rec_id);
        let is_ok = (200..300).contains(&rec.status);
        let status_color = if is_ok {
            theme::synced()
        } else {
            theme::danger()
        };
        let status_text = format!(
            "{} {}",
            rec.status,
            if is_ok {
                t!("monitor.status_ok")
            } else {
                t!("monitor.status_err")
            }
        );

        let ip_str = rec
            .remote_ip
            .clone()
            .unwrap_or_else(|| "127.0.0.1".to_owned());
        let remote = is_remote_ip(rec.remote_ip.as_deref());
        let model_label = request_model_label(rec);
        let prompt_str = if rec.prompt_tokens > 0 {
            format_compact_tokens(rec.prompt_tokens)
        } else {
            "—".to_owned()
        };
        let out_str = if rec.completion_tokens > 0 {
            format_compact_tokens(rec.completion_tokens)
        } else {
            "—".to_owned()
        };
        let ttft_str = rec
            .ttft_ms
            .map_or_else(|| "—".to_owned(), format_latency_ms);
        let pp_str = rec
            .prompt_tokens_per_sec
            .map_or_else(|| "—".to_owned(), |v| format!("{v:.0}/s"));
        let tg_str = if rec.tokens_per_sec > 0.0 {
            format!("{:.0}/s", rec.tokens_per_sec)
        } else {
            "—".to_owned()
        };
        let dur_str = format_latency_ms(rec.duration_ms);

        let mut data_row = div()
            .id(format!("mon-req-row-{rec_id}"))
            .flex()
            .flex_row()
            .items_center()
            .gap(theme::s_8())
            .w_full()
            .px(theme::s_8())
            .py(theme::s_6())
            .cursor_pointer()
            .hover(|s| s.bg(theme::wash()))
            .on_click(cx.listener(move |this, _ev, _w, cx| {
                this.monitor.expanded_request_id =
                    if this.monitor.expanded_request_id == Some(rec_id) {
                        None
                    } else {
                        Some(rec_id)
                    };
                cx.notify();
            }));

        for &col in &visible_cols {
            let w = col_width_px(units[col.idx()]);
            let cell = match col {
                ReqCol::Time => col_cell(&format_local_hms(rec.timestamp_unix_ms), w, false),
                ReqCol::Source => {
                    let mut source_cell = div()
                        .w(w)
                        .flex_shrink_0()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(theme::s_4())
                        .overflow_hidden()
                        .child(
                            theme::type_mono(div())
                                .text_size(theme::fs_11())
                                .text_color(theme::text_muted())
                                .child(ip_str.clone()),
                        );
                    if remote {
                        source_cell = source_cell.child(
                            div()
                                .px(theme::s_4())
                                .py(theme::s_2())
                                .bg(theme::wash_strong())
                                .rounded(theme::r_4())
                                .child(
                                    div()
                                        .text_size(theme::fs_11())
                                        .text_color(theme::signal())
                                        .child(t!("monitor.remote_badge").into_owned()),
                                ),
                        );
                    }
                    source_cell
                }
                ReqCol::Model => {
                    let base = if is_manual {
                        div().w(w).flex_shrink_0().overflow_hidden()
                    } else {
                        div().flex_1().min_w(theme::s_32() * 3.0).overflow_hidden()
                    };
                    base.child(
                        theme::type_mono(div())
                            .text_size(theme::fs_12())
                            .child(model_label.clone()),
                    )
                }
                ReqCol::Input => col_cell(&prompt_str, w, false),
                ReqCol::Output => col_cell(&out_str, w, false),
                ReqCol::Ttft => col_cell(&ttft_str, w, false),
                ReqCol::Prefill => col_cell(&pp_str, w, false),
                ReqCol::Decode => col_cell(&tg_str, w, false),
                ReqCol::Duration => col_cell(&dur_str, w, false),
                ReqCol::Result => div()
                    .w(w)
                    .flex_shrink_0()
                    .flex()
                    .justify_end()
                    .overflow_hidden()
                    .child(
                        div()
                            .px(theme::s_6())
                            .py(theme::s_2())
                            .bg(theme::wash())
                            .border(theme::border_1())
                            .border_color(theme::line())
                            .rounded(theme::r_6())
                            .child(
                                div()
                                    .text_size(theme::fs_11())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(status_color)
                                    .child(status_text.clone()),
                            ),
                    ),
            };
            data_row = data_row.child(cell);
        }

        let mut row_box = div()
            .flex()
            .flex_col()
            .w_full()
            .border_b(theme::border_1())
            .border_color(theme::line())
            .child(data_row);

        if is_open {
            let detail_json = serde_json::to_string_pretty(rec).unwrap_or_default();
            let detail_lines: Vec<String> = detail_json
                .lines()
                .take(40)
                .map(ToOwned::to_owned)
                .collect();
            let copy_rec = detail_json;
            row_box = row_box.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_4())
                    .p(theme::s_8())
                    .bg(theme::wash())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                theme::type_caption(div())
                                    .child(t!("monitor.record_detail_hint").into_owned()),
                            )
                            .child(
                                Button::new(
                                    format!("btn-copy-rec-{rec_id}"),
                                    t!("monitor.copy_action").into_owned(),
                                )
                                .variant(ButtonVariant::Standard)
                                .size(ButtonSize::Small)
                                .on_click(cx.listener(
                                    move |_this, _ev, _w, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_rec.clone(),
                                        ));
                                    },
                                )),
                            ),
                    )
                    .children(detail_lines.into_iter().map(|line| {
                        theme::type_mono(div())
                            .text_size(theme::fs_11())
                            .child(line)
                            .into_any_element()
                    })),
            );
        }

        card = card.child(row_box);
    }

    card
}

fn col_cell(text: &str, width: Pixels, is_header: bool) -> Div {
    let inner = if is_header {
        theme::type_caption(div())
            .text_color(theme::text_muted())
            .child(text.to_owned())
    } else {
        theme::type_mono(div())
            .text_size(theme::fs_11())
            .text_color(theme::text_muted())
            .child(text.to_owned())
    };
    div()
        .w(width)
        .flex_shrink_0()
        .overflow_hidden()
        .child(inner)
}

const SPINNER_FRAMES: [&str; 8] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧"];

/// GPU-rendered Sci-Fi neural-core pulse & scanner bar.
///
/// Uses only [`theme`] color tokens and proportional canvas geometry so it respects Light/Dark
/// modes and passes zero-hardcoded-style source checks.
pub(crate) fn render_scifi_pulse_bar(phase: u64, active: bool, compact: bool) -> AnyElement {
    let height = scifi_pulse_bar_height(compact);
    let signal = theme::signal();
    let synced = theme::synced();
    let glow = theme::sparkline_fill(signal);
    let rail = theme::line();
    let accent_line = theme::signal_line();
    let bar_count: usize = if compact { 12 } else { 28 };

    div()
        .w_full()
        .h(height)
        .rounded(theme::r_4())
        .bg(theme::wash())
        .overflow_hidden()
        .child(
            canvas(
                move |_bounds, _window, _cx| (),
                move |bounds: Bounds<Pixels>, (), window, _cx| {
                    let w = bounds.size.width;
                    let h = bounds.size.height;
                    let mid_y = bounds.origin.y + h * 0.5;

                    if !active {
                        // Calm standby flatline
                        let line_h = h * 0.10;
                        window.paint_quad(fill(
                            Bounds::new(
                                point(bounds.origin.x, mid_y - line_h * 0.5),
                                size(w, line_h),
                            ),
                            rail,
                        ));
                        return;
                    }

                    // 1. Center horizon rail
                    let rail_h = h * 0.08;
                    window.paint_quad(fill(
                        Bounds::new(
                            point(bounds.origin.x, mid_y - rail_h * 0.5),
                            size(w, rail_h),
                        ),
                        accent_line,
                    ));

                    // 2. Sweeping radar / cyber scanner beam (smooth triangle wave)
                    let cycle = 40.0_f32;
                    let t_norm = ((phase as f32) % cycle) / cycle;
                    let scan_pos = if t_norm < 0.5 {
                        t_norm * 2.0
                    } else {
                        (1.0 - t_norm) * 2.0
                    };
                    let beam_w = w * 0.22;
                    let beam_x = bounds.origin.x + (w - beam_w) * scan_pos;
                    window.paint_quad(fill(
                        Bounds::new(point(beam_x, bounds.origin.y), size(beam_w, h)),
                        glow,
                    ));
                    // Leading laser edge
                    let edge_w = w * 0.015;
                    let edge_x = if t_norm < 0.5 {
                        beam_x + beam_w - edge_w
                    } else {
                        beam_x
                    };
                    window.paint_quad(fill(
                        Bounds::new(point(edge_x, bounds.origin.y), size(edge_w, h)),
                        signal,
                    ));

                    // 3. Harmonic neural equalizer bars
                    let slot_w = w / (bar_count as f32);
                    let bar_w = slot_w * 0.56;
                    let phase_f = phase as f32;
                    for i in 0..bar_count {
                        let i_f = i as f32;
                        let wave1 = (phase_f * 0.55 + i_f * 0.58).sin().abs();
                        let wave2 = (phase_f * 0.27 - i_f * 0.31).cos().abs();
                        let bar_center = (i_f + 0.5) / (bar_count as f32);
                        let proximity = (1.0 - (bar_center - scan_pos).abs() * 3.2).clamp(0.0, 1.0);
                        let amp = (0.18 + wave1 * 0.45 + wave2 * 0.22 + proximity * 0.30)
                            .clamp(0.15, 0.96);
                        let bar_h = h * amp;
                        let bx = bounds.origin.x + slot_w * i_f + (slot_w - bar_w) * 0.5;
                        let by = mid_y - bar_h * 0.5;
                        let bar_color = if proximity > 0.45 || amp > 0.78 {
                            signal
                        } else {
                            synced
                        };
                        window.paint_quad(fill(
                            Bounds::new(point(bx, by), size(bar_w, bar_h)),
                            bar_color,
                        ));
                    }
                },
            )
            .size_full(),
        )
        .into_any_element()
}

/// Fixed height of the Sci-Fi pulse bar row for the given layout mode.
///
/// Single source of truth for `render_scifi_pulse_bar` and the inference
/// banner geometry, so idle and active banners always share one bar height.
pub(crate) fn scifi_pulse_bar_height(compact: bool) -> Pixels {
    if compact {
        theme::s_12()
    } else {
        theme::s_24()
    }
}

/// Fixed vertical geometry of the inference banner card.
///
/// Idle and active states render the same two-row skeleton (status row plus
/// pulse bar) with these identical measurements; only row content differs, so
/// the banner height never changes when inference starts or stops.
#[derive(Clone, Copy, Debug)]
struct BannerGeometry {
    pad_x: Pixels,
    pad_y: Pixels,
    /// Fixed height of the status row; longer text is truncated, never wrapped.
    status_row_h: Pixels,
    gap: Pixels,
    bar_h: Pixels,
}

fn banner_geometry(compact: bool) -> BannerGeometry {
    BannerGeometry {
        pad_x: theme::s_12(),
        pad_y: if compact { theme::s_8() } else { theme::s_12() },
        status_row_h: theme::s_20(),
        gap: theme::s_8(),
        bar_h: scifi_pulse_bar_height(compact),
    }
}

/// Total border-box height the inference banner occupies for one layout mode
/// and state. Idle and active resolve to the same value; unit tests pin that.
fn banner_height(compact: bool, active: bool) -> Pixels {
    let _ = active;
    let geo = banner_geometry(compact);
    geo.pad_y * 2.0 + geo.status_row_h + geo.gap + geo.bar_h + theme::border_1() * 2.0
}

/// Renders the Sci-Fi real-time inference status banner shared by Monitor and Workbench.
pub(crate) fn render_scifi_inference_banner(
    in_flight: &[InFlightRequest],
    phase: u64,
    compact: bool,
) -> Div {
    let active = !in_flight.is_empty();
    let geo = banner_geometry(compact);

    // One fixed-height two-row skeleton for both states: a status row whose
    // height never depends on content, plus the pulse bar row below it.
    let mut status_row = div()
        .h(geo.status_row_h)
        .overflow_hidden()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(theme::s_8());

    if active {
        let spinner = SPINNER_FRAMES[(phase as usize) % SPINNER_FRAMES.len()];
        let now_ms = now_unix_ms();
        let total_est_toks: u64 = in_flight.iter().map(|r| r.est_output_tokens).sum();
        let oldest_ms = in_flight
            .iter()
            .map(|r| now_ms.saturating_sub(r.started_unix_ms))
            .max()
            .unwrap_or(0);
        let primary_model = in_flight
            .first()
            .map(|r| r.model.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("basalt");
        let primary_ip = in_flight
            .first()
            .and_then(|r| r.remote_ip.as_deref())
            .unwrap_or("127.0.0.1");
        let summary = format!(
            "{primary_model}  ·  {primary_ip}  ·  {}  ·  ~{total_est_toks} tok",
            format_latency_ms(oldest_ms)
        );

        status_row = status_row
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(theme::s_8())
                    .flex_shrink_0()
                    .child(
                        theme::type_mono(div())
                            .whitespace_nowrap()
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme::signal())
                            .child(format!(
                                "{spinner} ⚡ {} ({})",
                                t!("monitor.infer_active_title"),
                                in_flight.len()
                            )),
                    ),
            )
            .child(
                theme::type_mono(div())
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .truncate()
                    .text_size(theme::fs_11())
                    .text_color(theme::synced())
                    .child(summary),
            );
    } else {
        status_row = status_row.child(
            theme::type_mono(div())
                .whitespace_nowrap()
                .overflow_hidden()
                .truncate()
                .text_color(theme::text_muted())
                .child(format!("○ {}", t!("monitor.infer_idle_label"))),
        );
    }

    div()
        .flex()
        .flex_col()
        .gap(geo.gap)
        .w_full()
        .min_h(banner_height(compact, active))
        .px(geo.pad_x)
        .py(geo.pad_y)
        .bg(theme::card())
        .border(theme::border_1())
        .border_color(if active {
            theme::signal_line()
        } else {
            theme::line()
        })
        .rounded(theme::r_8())
        .child(status_row)
        .child(render_scifi_pulse_bar(phase, active, compact))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connect_snippets_inject_endpoint_key_and_model() {
        let win = build_connect_snippet(
            ConnectLang::Curl,
            ConnectPlatform::Windows,
            "http://127.0.0.1:15554/v1",
            "sk-test-123",
            "qwen4-35b",
        );
        assert!(win.contains("curl.exe"));
        assert!(win.contains("http://127.0.0.1:15554/v1/chat/completions"));
        assert!(win.contains("sk-test-123"));
        assert!(win.contains("qwen4-35b"));

        let py = build_connect_snippet(
            ConnectLang::Python,
            ConnectPlatform::Posix,
            "http://127.0.0.1:15554/v1",
            "",
            "qwen4-35b",
        );
        assert!(py.contains("from openai import OpenAI"));
        assert!(py.contains("sk-local"));
    }

    #[test]
    fn formats_compact_tokens_and_detects_remote_ips() {
        assert_eq!(format_compact_tokens(512), "512");
        assert_eq!(format_compact_tokens(5_800), "5.8K");
        assert_eq!(format_compact_tokens(3_800_000), "3.8M");
        assert!(!is_remote_ip(Some("127.0.0.1")));
        assert!(!is_remote_ip(Some("::1")));
        assert!(is_remote_ip(Some("192.168.1.50")));
    }

    #[test]
    fn inference_banner_height_is_identical_for_idle_and_active() {
        for compact in [false, true] {
            let idle = banner_height(compact, false);
            let active = banner_height(compact, true);
            assert_eq!(
                idle, active,
                "idle and active banners must share one height (compact={compact})"
            );
        }
    }

    #[test]
    fn monitor_state_restores_persisted_visible_columns() {
        let columns = [true, false, true, true, false, true, true, true, true, true];
        let state = MonitorState::with_visible_columns(&columns);
        assert_eq!(state.col_visible, columns);
        assert_eq!(
            MonitorState::with_visible_columns(&[false; 10]).col_visible,
            [true; 10]
        );
        assert_eq!(
            MonitorState::with_visible_columns(&[false, true]).col_visible,
            [true; 10]
        );
    }

    #[test]
    fn banner_geometry_matches_render_tokens() {
        for compact in [false, true] {
            let geo = banner_geometry(compact);
            assert_eq!(geo.bar_h, scifi_pulse_bar_height(compact));
            assert_eq!(geo.status_row_h, theme::s_20());
            assert!(geo.pad_y >= theme::s_8());
            assert_eq!(
                banner_height(compact, true),
                geo.pad_y * 2.0 + geo.status_row_h + geo.gap + geo.bar_h + theme::border_1() * 2.0
            );
        }
    }
}
