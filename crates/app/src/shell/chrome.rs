use basalt_engines::supervisor::EngineStatus;
use basalt_gateway::GatewayHandle;
use basalt_ui::components::NavItem;
use basalt_ui::metrics::MetricTile;
use basalt_ui::theme;
use gpui::{Context, IntoElement, ParentElement, Styled, div};

use crate::monitor;
use crate::{BasaltShell, Page};

impl BasaltShell {
    #[expect(
        clippy::too_many_lines,
        reason = "renders navigation sidebar and bottom-left running-model/speed/VRAM/RAM cards"
    )]
    pub(crate) fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (status_title, status_color, online) = match &self.last_status {
            EngineStatus::Ready { .. } => (
                rust_i18n::t!("sidebar.model_running").into_owned(),
                theme::synced(),
                true,
            ),
            EngineStatus::Starting { .. } => (
                rust_i18n::t!("workbench.status_starting").into_owned(),
                theme::signal(),
                false,
            ),
            EngineStatus::Failed { .. } => (
                rust_i18n::t!("workbench.status_failed").into_owned(),
                theme::danger(),
                false,
            ),
            EngineStatus::Idle => (
                rust_i18n::t!("status.engine_idle").into_owned(),
                theme::text_muted(),
                false,
            ),
        };

        let running_model = if online {
            self.gateway_models
                .first()
                .cloned()
                .or_else(|| match &self.last_status {
                    EngineStatus::Ready { model_name, .. }
                        if !model_name.to_ascii_lowercase().ends_with(".exe") =>
                    {
                        Some(model_name.clone())
                    }
                    _ => None,
                })
                .or_else(|| {
                    self.selected_model
                        .as_ref()
                        .and_then(|p| p.file_stem())
                        .map(|s| s.to_string_lossy().into_owned())
                })
        } else {
            None
        };

        let gw_summary = self.gateway.as_ref().map_or_default(GatewayHandle::summary);

        let hw = self.telemetry.lock().hardware.clone();
        let vram_line = hw.gpus.first().map(|g| {
            let pct = if g.total_vram_mib > 0 {
                (g.used_vram_mib as f64 / g.total_vram_mib as f64 * 100.0).round() as u32
            } else {
                0
            };
            format!(
                "VRAM {:.1}/{:.1} GiB ({pct}%)",
                g.used_vram_mib as f64 / 1024.0,
                g.total_vram_mib as f64 / 1024.0
            )
        });
        let ram_line = if hw.total_ram_mib > 0 {
            let used = hw.used_ram_mib();
            let pct = (used as f64 / hw.total_ram_mib as f64 * 100.0).round() as u32;
            Some(format!(
                "RAM {:.1}/{:.1} GiB ({pct}%)",
                used as f64 / 1024.0,
                hw.total_ram_mib as f64 / 1024.0
            ))
        } else {
            None
        };

        let in_flight = self
            .gateway
            .as_ref()
            .map_or_default(GatewayHandle::in_flight_requests);
        let is_inferring = !in_flight.is_empty();

        let mut engine_box = div()
            .flex()
            .flex_col()
            .gap(theme::s_4())
            .px(theme::s_8())
            .py(theme::s_8())
            .bg(if is_inferring {
                theme::wash()
            } else {
                theme::card()
            })
            .border(theme::border_1())
            .border_color(if is_inferring {
                theme::signal_line()
            } else {
                theme::line()
            })
            .rounded(theme::r_8())
            .child(
                theme::type_caption(div())
                    .text_color(if is_inferring {
                        theme::signal()
                    } else {
                        status_color
                    })
                    .child(if is_inferring {
                        format!(
                            "⚡ {} ({})",
                            rust_i18n::t!("sidebar.inferring_badge"),
                            in_flight.len()
                        )
                    } else {
                        format!("● {status_title}")
                    }),
            );

        if is_inferring {
            let est_toks: u64 = in_flight.iter().map(|r| r.est_output_tokens).sum();
            engine_box = engine_box
                .child(monitor::render_scifi_pulse_bar(self.anim_phase, true, true))
                .child(
                    theme::type_mono(div())
                        .text_size(theme::fs_11())
                        .text_color(theme::synced())
                        .child(format!("LIVE · ~{est_toks} tok")),
                );
        }

        if let Some(model) = running_model {
            engine_box = engine_box.child(
                theme::type_mono(div())
                    .text_size(theme::fs_11())
                    .overflow_hidden()
                    .child(model),
            );
            let pp_str = gw_summary
                .last_prompt_tokens_per_sec
                .map_or_else(|| "—".to_owned(), |v| format!("{v:.0}"));
            let tg_str = gw_summary
                .last_tokens_per_sec
                .map_or_else(|| "—".to_owned(), |v| format!("{v:.1}"));
            engine_box = engine_box.child(
                theme::type_mono(div())
                    .text_size(theme::fs_11())
                    .text_color(theme::text_muted())
                    .child(format!("PP {pp_str} · TG {tg_str} tok/s")),
            );
        }

        let mut status_card = div().flex().flex_col().gap(theme::s_6()).child(engine_box);

        if vram_line.is_some() || ram_line.is_some() {
            let mut mem_box = div()
                .flex()
                .flex_col()
                .gap(theme::s_2())
                .px(theme::s_8())
                .py(theme::s_6())
                .bg(theme::card())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8());
            if let Some(vram) = vram_line {
                mem_box = mem_box.child(
                    theme::type_mono(div())
                        .text_size(theme::fs_11())
                        .text_color(theme::text_muted())
                        .child(vram),
                );
            }
            if let Some(ram) = ram_line {
                mem_box = mem_box.child(
                    theme::type_mono(div())
                        .text_size(theme::fs_11())
                        .text_color(theme::text_muted())
                        .child(ram),
                );
            }
            status_card = status_card.child(mem_box);
        }

        let nav_items = Page::ALL.into_iter().map(|page| {
            let active = self.page == page;
            NavItem::new(page.id(), page.label(), active).on_click(cx.listener(
                move |this, _event, _window, cx| {
                    this.page = page;
                    this.notice = None;
                    if page == Page::Config {
                        this.sync_config_studio_context(cx);
                    }
                    cx.notify();
                },
            ))
        });

        div()
            .flex()
            .flex_col()
            .justify_between()
            .w(theme::sidebar_w())
            .h_full()
            .p(theme::s_12())
            .bg(theme::frame())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_16())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::s_2())
                            .px(theme::s_8())
                            .pt(theme::s_4())
                            .child(
                                theme::type_window_title(div())
                                    .child(rust_i18n::t!("app.name").into_owned()),
                            )
                            .child(
                                theme::type_caption(div())
                                    .child(rust_i18n::t!("app.tagline").into_owned()),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::s_4())
                            .children(nav_items),
                    ),
            )
            .child(status_card)
    }

    pub(crate) fn render_telemetry_strip(&self) -> impl IntoElement {
        let snap = self.telemetry.lock().clone();
        let hw = &snap.hardware;
        let hist = &snap.history;
        let free_label = rust_i18n::t!("metric.free_prefix");

        let (vram_tile, gpu_tile) = if let Some(gpu) = hw.gpus.first() {
            let used_gb = gpu.used_vram_mib as f64 / 1024.0;
            let total_gb = gpu.total_vram_mib as f64 / 1024.0;
            let free_gb = gpu.free_vram_mib as f64 / 1024.0;
            let short_name = gpu.name.replace("NVIDIA GeForce ", "");
            let vram = MetricTile::new(
                rust_i18n::t!("metric.vram").into_owned(),
                format!("{total_gb:.1} GB"),
                format!("{used_gb:.1}"),
                format!("{free_label} {free_gb:.1} GB · {short_name}"),
                theme::metric_vram(),
                hist.vram.iter().copied(),
            )
            .unit(format!("/ {total_gb:.1} GB"));

            let gpu_t = MetricTile::new(
                rust_i18n::t!("metric.gpu").into_owned(),
                "100%",
                format!("{}", gpu.util_gpu_pct),
                format!("{} °C  ·  {:.0} W", gpu.temp_c, gpu.power_w),
                theme::metric_gpu(),
                hist.gpu_util.iter().copied(),
            )
            .unit("%");
            (vram, gpu_t)
        } else {
            let vram = MetricTile::new(
                rust_i18n::t!("metric.vram").into_owned(),
                "-",
                "--",
                rust_i18n::t!("hw.gpu_none").into_owned(),
                theme::metric_vram(),
                hist.vram.iter().copied(),
            );
            let gpu_t = MetricTile::new(
                rust_i18n::t!("metric.gpu").into_owned(),
                "100%",
                "--",
                "-",
                theme::metric_gpu(),
                hist.gpu_util.iter().copied(),
            );
            (vram, gpu_t)
        };

        let ram_used_gb = hw.used_ram_mib() as f64 / 1024.0;
        let ram_total_gb = hw.total_ram_mib as f64 / 1024.0;
        let ram_free_gb = hw.available_ram_mib as f64 / 1024.0;
        let ram_pct = (hw.ram_ratio() * 100.0).round() as u32;
        let ram_tile = MetricTile::new(
            rust_i18n::t!("metric.ram").into_owned(),
            format!("{ram_total_gb:.1} GB"),
            format!("{ram_used_gb:.1}"),
            format!("{}%  ·  {free_label} {ram_free_gb:.1} GB", ram_pct),
            theme::metric_ram(),
            hist.ram.iter().copied(),
        )
        .unit(format!("/ {ram_total_gb:.1} GB"));

        let cpu_tile = MetricTile::new(
            rust_i18n::t!("metric.cpu").into_owned(),
            "100%",
            format!("{:.0}", hw.cpu_usage_pct),
            format!(
                "{} {}",
                hw.cpu_threads,
                rust_i18n::t!("metric.threads_suffix")
            ),
            theme::metric_cpu(),
            hist.cpu.iter().copied(),
        )
        .unit("%");

        let hw_row = div()
            .flex()
            .w_full()
            .gap(theme::s_8())
            .child(vram_tile)
            .child(gpu_tile)
            .child(ram_tile)
            .child(cpu_tile);

        let speed_row = self.render_model_speed_tiles();

        div()
            .flex()
            .flex_col()
            .w_full()
            .gap(theme::s_8())
            .child(hw_row)
            .child(speed_row)
    }

    /// Renders a row of Argus-style `MetricTile` cards for live model inference speed
    /// (Decode TG, Prefill PP, and TTFT) backed by gateway telemetry and engine speed logs.
    #[expect(
        clippy::too_many_lines,
        reason = "aggregates recent gateway inference speeds into 3 Argus-style MetricTile sparkline cards"
    )]
    pub(crate) fn render_model_speed_tiles(&self) -> impl IntoElement {
        let mut tg_raw: Vec<f32> = Vec::new();
        let mut pp_raw: Vec<f32> = Vec::new();
        let mut ttft_raw: Vec<f32> = Vec::new();
        let mut last_prompt_tok: Option<u64> = None;
        let mut last_cache_pct: Option<u32> = None;
        let mut infer_count: usize = 0;

        if let Some(gw) = &self.gateway {
            for rec in gw.recent_requests(200) {
                let is_infer = rec.path.contains("/chat/completions")
                    || rec.path.contains("/completions")
                    || rec.completion_tokens > 0
                    || rec.tokens_per_sec > 0.0;
                if !is_infer {
                    continue;
                }
                infer_count += 1;
                if rec.tokens_per_sec > 0.0 {
                    tg_raw.push(rec.tokens_per_sec as f32);
                }
                if let Some(pp) = rec.prompt_tokens_per_sec.filter(|&v| v > 0.0) {
                    pp_raw.push(pp as f32);
                }
                if let Some(ttft) = rec.ttft_ms {
                    ttft_raw.push(ttft as f32);
                }
                if rec.prompt_tokens > 0 {
                    last_prompt_tok = Some(rec.prompt_tokens);
                    let pct = ((rec.cached_tokens as f64 / rec.prompt_tokens as f64) * 100.0)
                        .round()
                        .clamp(0.0, 100.0) as u32;
                    last_cache_pct = Some(pct);
                }
            }
        }

        let live_speed = self.supervisor.latest_speed();
        let norm_tail = |vals: &[f32]| -> (Vec<f32>, f32) {
            let start = vals.len().saturating_sub(24);
            let slice = &vals[start..];
            let max_v = slice.iter().copied().fold(0.0_f32, f32::max).max(1.0);
            let samples = slice.iter().map(|&v| (v / max_v).clamp(0.0, 1.0)).collect();
            (samples, max_v)
        };

        let (tg_samples, tg_max) = norm_tail(&tg_raw);
        let (pp_samples, pp_max) = norm_tail(&pp_raw);
        let (ttft_samples, ttft_max) = norm_tail(&ttft_raw);

        let tg_hero = tg_raw
            .last()
            .map(|v| format!("{v:.1}"))
            .or_else(|| {
                live_speed
                    .as_ref()
                    .and_then(|s| s.decode_tps.clone())
                    .map(|s| s.replace("tok/s", "").trim().to_owned())
            })
            .unwrap_or_else(|| "--".to_owned());
        let tg_avg = if tg_raw.is_empty() {
            None
        } else {
            Some(tg_raw.iter().sum::<f32>() / tg_raw.len() as f32)
        };
        let tg_sub = match (tg_avg, last_cache_pct) {
            (Some(avg), Some(hit)) => format!(
                "{} {avg:.1} tok/s  ·  {} {hit}%",
                rust_i18n::t!("metric.avg_prefix"),
                rust_i18n::t!("metric.cache_hit_prefix")
            ),
            (Some(avg), None) => format!("{} {avg:.1} tok/s", rust_i18n::t!("metric.avg_prefix")),
            _ => rust_i18n::t!("metric.speed_idle").into_owned(),
        };
        let tg_tile = MetricTile::new(
            rust_i18n::t!("metric.decode_speed").into_owned(),
            if tg_raw.is_empty() {
                "tok/s".to_owned()
            } else {
                format!("{tg_max:.0} tok/s")
            },
            tg_hero,
            tg_sub,
            theme::synced(),
            tg_samples,
        )
        .unit("tok/s");

        let pp_hero = pp_raw
            .last()
            .map(|v| format!("{v:.1}"))
            .or_else(|| live_speed.as_ref().and_then(|s| s.prompt.clone()))
            .unwrap_or_else(|| "--".to_owned());
        let pp_sub = match last_prompt_tok {
            Some(n) => format!("{} {n} tok", rust_i18n::t!("metric.last_prompt_prefix")),
            None => rust_i18n::t!("metric.speed_idle").into_owned(),
        };
        let pp_tile = MetricTile::new(
            rust_i18n::t!("metric.prefill_speed").into_owned(),
            if pp_raw.is_empty() {
                "tok/s".to_owned()
            } else {
                format!("{pp_max:.0} tok/s")
            },
            pp_hero,
            pp_sub,
            theme::signal(),
            pp_samples,
        )
        .unit("tok/s");

        let (ttft_hero, ttft_unit) = match ttft_raw.last() {
            Some(&ms) if ms >= 1000.0 => (format!("{:.2}", ms / 1000.0), "s"),
            Some(&ms) => (format!("{ms:.0}"), "ms"),
            None => ("--".to_owned(), "ms"),
        };
        let ttft_sub = format!(
            "{} {infer_count}",
            rust_i18n::t!("metric.infer_count_prefix")
        );
        let ttft_tile = MetricTile::new(
            rust_i18n::t!("metric.ttft").into_owned(),
            if ttft_raw.is_empty() {
                "ms".to_owned()
            } else {
                format!("{ttft_max:.0} ms")
            },
            ttft_hero,
            ttft_sub,
            theme::metric_gpu(),
            ttft_samples,
        )
        .unit(ttft_unit);

        div()
            .flex()
            .w_full()
            .gap(theme::s_8())
            .child(tg_tile)
            .child(pp_tile)
            .child(ttft_tile)
    }
}
