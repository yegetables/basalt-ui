//! Argus-inspired real-time hardware telemetry tiles and GPU-rendered vector sparklines.

use gpui::{
    App, Bounds, Hsla, IntoElement, ParentElement, PathBuilder, Pixels, RenderOnce, SharedString,
    Styled, Window, canvas, div, point,
};

use crate::theme;

/// Native GPU-rendered sparkline chart (`0.0..=1.0` normalized samples) with translucent area fill.
#[must_use]
#[derive(IntoElement)]
pub struct Sparkline {
    samples: Vec<f32>,
    accent: Hsla,
}

impl Sparkline {
    /// Creates a sparkline from normalized `0.0..=1.0` samples and a semantic theme accent color.
    pub fn new(samples: impl IntoIterator<Item = f32>, accent: Hsla) -> Self {
        Self {
            samples: samples.into_iter().map(|v| v.clamp(0.0, 1.0)).collect(),
            accent,
        }
    }
}

impl RenderOnce for Sparkline {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let samples = self.samples;
        let stroke_color = self.accent;
        let fill_color = theme::sparkline_fill(self.accent);
        let baseline_color = theme::line();
        let stroke_width = theme::sparkline_stroke();

        canvas(
            move |_bounds, _window, _cx| {},
            move |bounds: Bounds<Pixels>, _state, window: &mut Window, _cx: &mut App| {
                let w = f32::from(bounds.size.width);
                let h = f32::from(bounds.size.height);
                if w <= 2.0 || h <= 2.0 {
                    return;
                }
                let x0 = f32::from(bounds.origin.x);
                let y0 = f32::from(bounds.origin.y);
                let pad_y = 2.0_f32;
                let usable_h = (h - pad_y * 2.0).max(1.0);

                // Subtle bottom baseline rule.
                let mut base = PathBuilder::stroke(theme::border_1());
                base.move_to(point(bounds.origin.x, bounds.origin.y + bounds.size.height));
                base.line_to(point(
                    bounds.origin.x + bounds.size.width,
                    bounds.origin.y + bounds.size.height,
                ));
                if let Ok(path) = base.build() {
                    window.paint_path(path, baseline_color);
                }

                if samples.is_empty() {
                    return;
                }

                let count = samples.len();
                let step = if count > 1 { w / (count - 1) as f32 } else { w };

                let pt = |idx: usize, val: f32| {
                    let px_x = x0 + idx as f32 * step;
                    let px_y = y0 + pad_y + (1.0 - val) * usable_h;
                    point(gpui::Pixels::from(px_x), gpui::Pixels::from(px_y))
                };

                // Filled area under the curve.
                let mut fill = PathBuilder::fill();
                let first = pt(0, samples[0]);
                fill.move_to(point(first.x, bounds.origin.y + bounds.size.height));
                fill.line_to(first);
                for (i, &val) in samples.iter().enumerate().skip(1) {
                    fill.line_to(pt(i, val));
                }
                let last_x = if count > 1 {
                    point(
                        gpui::Pixels::from(x0 + w),
                        bounds.origin.y + bounds.size.height,
                    )
                } else {
                    point(first.x, bounds.origin.y + bounds.size.height)
                };
                fill.line_to(last_x);
                fill.close();
                if let Ok(path) = fill.build() {
                    window.paint_path(path, fill_color);
                }

                // Crisp top stroke.
                let mut stroke = PathBuilder::stroke(stroke_width);
                stroke.move_to(first);
                if count == 1 {
                    stroke.line_to(point(gpui::Pixels::from(x0 + w), first.y));
                } else {
                    for (i, &val) in samples.iter().enumerate().skip(1) {
                        stroke.line_to(pt(i, val));
                    }
                }
                if let Ok(path) = stroke.build() {
                    window.paint_path(path, stroke_color);
                }
            },
        )
        .w_full()
        .h(theme::sparkline_h())
    }
}

/// Argus-style compact telemetry tile with colored dot, ceiling scale, hero readout, subtitle,
/// and live GPU-rendered sparkline.
#[must_use]
#[derive(IntoElement)]
pub struct MetricTile {
    title: SharedString,
    ceiling: SharedString,
    value: SharedString,
    unit: Option<SharedString>,
    subtitle: SharedString,
    accent: Hsla,
    samples: Vec<f32>,
}

impl MetricTile {
    /// Creates a new telemetry tile.
    pub fn new(
        title: impl Into<SharedString>,
        ceiling: impl Into<SharedString>,
        value: impl Into<SharedString>,
        subtitle: impl Into<SharedString>,
        accent: Hsla,
        samples: impl IntoIterator<Item = f32>,
    ) -> Self {
        Self {
            title: title.into(),
            ceiling: ceiling.into(),
            value: value.into(),
            unit: None,
            subtitle: subtitle.into(),
            accent,
            samples: samples.into_iter().collect(),
        }
    }

    /// Optional muted unit suffix displayed right next to the hero value (e.g. `%`, `/ 15.9 GB`).
    pub fn unit(mut self, unit: impl Into<SharedString>) -> Self {
        self.unit = Some(unit.into());
        self
    }
}

impl RenderOnce for MetricTile {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let mut readout = div()
            .flex()
            .items_baseline()
            .gap(theme::s_4())
            .child(theme::type_metric_hero(div()).child(self.value));
        if let Some(unit) = self.unit {
            readout = readout.child(theme::type_detail(div()).child(unit));
        }

        div()
            .flex()
            .flex_1()
            .flex_col()
            .justify_between()
            .min_h(theme::metric_tile_h())
            .p(theme::s_12())
            .bg(theme::card())
            .border(theme::border_1())
            .border_color(theme::line())
            .rounded(theme::r_8())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(theme::s_6())
                            .child(
                                div()
                                    .w(theme::metric_dot())
                                    .h(theme::metric_dot())
                                    .rounded(theme::R_FULL)
                                    .bg(self.accent),
                            )
                            .child(theme::type_card_heading(div()).child(self.title)),
                    )
                    .child(theme::type_caption(div()).child(self.ceiling)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(theme::s_2())
                    .child(readout)
                    .child(theme::type_caption(div()).child(self.subtitle)),
            )
            .child(Sparkline::new(self.samples, self.accent))
    }
}
