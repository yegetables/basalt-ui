//! Design tokens for Basalt UI, modeled after Arke's native Windows 10/11 visual system.
//!
//! Two color layers:
//! - **Raw** (`Palette`): solid colors per theme (`LIGHT`, `DARK`, `CHARCOAL`).
//! - **Semantic** (public functions below): the only layer components and views may use.
//!
//! No literal colors, font sizes, radii, shadows, or spacing shortcuts may appear outside this
//! module (enforced by `source_checks` tests).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};

use basalt_core::ThemeMode;
use gpui::{BoxShadow, FontWeight, Hsla, Pixels, Rgba, point, px};

/// Default Windows 11 UI font.
const WINDOWS_UI_FONT: &str = "Segoe UI Variable Text";

/// Default Windows monospace font for telemetry, ports, paths, and logs.
const WINDOWS_MONO_FONT: &str = "Cascadia Mono";

/// Strong font weight used for headings and emphasized labels.
pub const FW_STRONG: FontWeight = FontWeight::SEMIBOLD;

/// Pill / progress bar full corner radius.
pub const R_FULL: Pixels = px(999.);

/// Returns the default UI font family.
pub fn default_ui_font() -> gpui::SharedString {
    WINDOWS_UI_FONT.into()
}

/// Returns the monospace font family used for telemetry and logs.
pub fn mono_font() -> gpui::SharedString {
    WINDOWS_MONO_FONT.into()
}

/// OpenType tabular figures (`tnum`) so numeric telemetry aligns cleanly.
fn ui_font_features() -> gpui::FontFeatures {
    static FEATURES: OnceLock<gpui::FontFeatures> = OnceLock::new();
    FEATURES
        .get_or_init(|| gpui::FontFeatures(std::sync::Arc::new(vec![("tnum".to_owned(), 1)])))
        .clone()
}

/// Extension trait applying the UI font and tabular figures to any styled GPUI element.
pub trait UiFont: gpui::Styled + Sized {
    /// Applies the UI font and tabular numeric figures to this element and its descendants.
    #[must_use]
    fn ui_font(mut self) -> Self {
        let style = self.text_style();
        style.font_family = Some(default_ui_font());
        style.font_features = Some(ui_font_features());
        self
    }
}

impl<T: gpui::Styled> UiFont for T {}

// --- Interface scale ---

static SCALE_PCT: AtomicU32 = AtomicU32::new(100);
static THEME_MODE: AtomicU8 = AtomicU8::new(0);
static LOOK_VERSION: AtomicU32 = AtomicU32::new(0);

/// Sets the interface scale percentage (clamped to `80..=150`). Returns whether it changed.
pub fn set_scale_pct(pct: u32) -> bool {
    let clamped = pct.clamp(80, 150);
    if SCALE_PCT.swap(clamped, Ordering::Relaxed) == clamped {
        return false;
    }
    LOOK_VERSION.fetch_add(1, Ordering::Relaxed);
    true
}

/// Returns the current interface scale percentage.
pub fn scale_pct() -> u32 {
    SCALE_PCT.load(Ordering::Relaxed)
}

/// Scales a base pixel value according to the current interface scale.
#[inline]
pub fn scaled_px(base: f32) -> Pixels {
    let factor = scale_pct() as f32 / 100.0;
    px((base * factor).round())
}

/// Sets the active theme mode (`Light`, `Dark`, or `Charcoal`). Returns whether it changed.
pub fn set_theme_mode(mode: ThemeMode) -> bool {
    let code = match mode {
        ThemeMode::Light => 0,
        ThemeMode::Dark => 1,
        ThemeMode::Charcoal => 2,
    };
    if THEME_MODE.swap(code, Ordering::Relaxed) == code {
        return false;
    }
    LOOK_VERSION.fetch_add(1, Ordering::Relaxed);
    true
}

/// Returns the active theme mode.
pub fn theme_mode() -> ThemeMode {
    match THEME_MODE.load(Ordering::Relaxed) {
        1 => ThemeMode::Dark,
        2 => ThemeMode::Charcoal,
        _ => ThemeMode::Light,
    }
}

/// Monotonically increasing visual version counter for full-window repaint tracking.
pub fn look_version() -> u32 {
    LOOK_VERSION.load(Ordering::Relaxed)
}

macro_rules! scaled {
    ($name:ident, $base:expr) => {
        #[doc = concat!(stringify!($base), " px at 100%, scaled by the active interface scale.")]
        #[inline]
        pub fn $name() -> Pixels {
            scaled_px($base)
        }
    };
}

// --- Font sizes ---
scaled!(fs_11, 11.);
scaled!(fs_12, 12.);
scaled!(fs_13, 13.);
scaled!(fs_14, 14.);
scaled!(fs_15, 15.);
scaled!(fs_20, 20.);
scaled!(fs_24, 24.);
scaled!(fs_28, 28.);

// --- Spacing ---
scaled!(s_2, 2.);
scaled!(s_4, 4.);
scaled!(s_6, 6.);
scaled!(s_8, 8.);
scaled!(s_12, 12.);
scaled!(s_16, 16.);
scaled!(s_20, 20.);
scaled!(s_24, 24.);
scaled!(s_32, 32.);

// --- Control & layout dimensions ---
scaled!(h_ctl, 32.);
scaled!(h_ctl_md, 30.);
scaled!(h_ctl_sm, 26.);
scaled!(h_ctl_xs, 24.);
scaled!(h_row, 32.);
scaled!(h_bar, 44.);
scaled!(sidebar_w, 232.);
scaled!(sidebar_w_collapsed, 48.);
scaled!(window_default_w, 1080.);
scaled!(window_default_h, 720.);
scaled!(inspector_w, 360.);
scaled!(status_dot, 8.);
scaled!(metric_dot, 6.);
scaled!(metric_tile_h, 118.);
scaled!(sparkline_h, 42.);
scaled!(sparkline_stroke, 1.5);
scaled!(nav_accent_w, 3.);
scaled!(nav_accent_h, 16.);
scaled!(border_1, 1.);

// --- Radii ---
scaled!(r_4, 4.);
scaled!(r_6, 6.);
scaled!(r_8, 8.);
scaled!(r_12, 12.);

// --- Typography role helpers ---

/// Page title: 24 px semibold.
pub fn type_page_title<E: gpui::Styled>(el: E) -> E {
    el.text_size(fs_24())
        .font_weight(FW_STRONG)
        .text_color(text())
}

/// Window or hero title: 20 px semibold.
pub fn type_window_title<E: gpui::Styled>(el: E) -> E {
    el.text_size(fs_20())
        .font_weight(FW_STRONG)
        .text_color(text())
}

/// Section title: 15 px semibold.
pub fn type_page_section<E: gpui::Styled>(el: E) -> E {
    el.text_size(fs_15())
        .font_weight(FW_STRONG)
        .text_color(text())
}

/// Sidebar group header: 14 px semibold.
pub fn type_nav_group<E: gpui::Styled>(el: E) -> E {
    el.text_size(fs_14())
        .font_weight(FW_STRONG)
        .text_color(text())
}

/// Card heading: 13 px semibold muted.
pub fn type_card_heading<E: gpui::Styled>(el: E) -> E {
    el.text_size(fs_13())
        .font_weight(FW_STRONG)
        .text_color(text_muted())
}

/// Dense metadata: 13 px regular.
pub fn type_dense<E: gpui::Styled>(el: E) -> E {
    el.text_size(fs_13()).text_color(text())
}

/// Secondary detail text: 12 px muted.
pub fn type_detail<E: gpui::Styled>(el: E) -> E {
    el.text_size(fs_12()).text_color(text_muted())
}

/// Subtle caption or hint: 12 px subtle.
pub fn type_caption<E: gpui::Styled>(el: E) -> E {
    el.text_size(fs_12()).text_color(text_subtle())
}

/// Monospace text for telemetry, ports, paths, and logs: 12 px.
pub fn type_mono<E: gpui::Styled>(el: E) -> E {
    el.font_family(mono_font())
        .text_size(fs_12())
        .text_color(text_muted())
}

// --- Color palettes (Arke defaults) ---

struct Palette {
    ground: Rgba,
    surface: Rgba,
    card: Rgba,
    overlay: Rgba,
    ink: Rgba,
    signal: Rgba,
    on_signal: Rgba,
    danger: Rgba,
    danger_surface: Rgba,
    synced: Rgba,
    metric_cpu: Rgba,
    metric_ram: Rgba,
    metric_vram: Rgba,
    metric_gpu: Rgba,
    metric_power: Rgba,
    a_muted: f32,
    a_subtle: f32,
    a_disabled: f32,
    a_line: f32,
    a_line_strong: f32,
    a_wash: f32,
    a_wash_strong: f32,
    a_fill_disabled: f32,
}

const fn hex(v: u32) -> Rgba {
    Rgba {
        r: ((v >> 16) & 0xff) as f32 / 255.,
        g: ((v >> 8) & 0xff) as f32 / 255.,
        b: (v & 0xff) as f32 / 255.,
        a: 1.,
    }
}

const LIGHT: Palette = Palette {
    ground: hex(0xf3f3f3),
    surface: hex(0xfbfbfb),
    card: hex(0xffffff),
    overlay: hex(0xffffff),
    ink: hex(0x1b1b1b),
    signal: hex(0xc2410c),
    on_signal: hex(0xffffff),
    danger: hex(0xc4314b),
    danger_surface: hex(0xfde7e9),
    synced: hex(0x107c10),
    metric_cpu: hex(0x0284c7),
    metric_ram: hex(0x7c3aed),
    metric_vram: hex(0xd97706),
    metric_gpu: hex(0xdb2777),
    metric_power: hex(0x059669),
    a_muted: 0.78,
    a_subtle: 0.63,
    a_disabled: 0.36,
    a_line: 0.10,
    a_line_strong: 0.22,
    a_wash: 0.045,
    a_wash_strong: 0.08,
    a_fill_disabled: 0.12,
};

const DARK: Palette = Palette {
    ground: hex(0x101012),
    surface: hex(0x18191b),
    card: hex(0x1e2023),
    overlay: hex(0x222326),
    ink: hex(0xcdd0d5),
    signal: hex(0xfb923c),
    on_signal: hex(0x1a0f0a),
    danger: hex(0xf07a8c),
    danger_surface: hex(0x331e20),
    synced: hex(0x6ccb5f),
    metric_cpu: hex(0x38bdf8),
    metric_ram: hex(0xa78bfa),
    metric_vram: hex(0xf59e0b),
    metric_gpu: hex(0xf472b6),
    metric_power: hex(0x34d399),
    a_muted: 0.77,
    a_subtle: 0.58,
    a_disabled: 0.34,
    a_line: 0.08,
    a_line_strong: 0.16,
    a_wash: 0.045,
    a_wash_strong: 0.08,
    a_fill_disabled: 0.10,
};

const CHARCOAL: Palette = Palette {
    ground: hex(0x1c1c1c),
    surface: hex(0x272727),
    card: hex(0x2e2e2e),
    overlay: hex(0x353535),
    ink: hex(0xf3f3f3),
    danger_surface: hex(0x442726),
    a_muted: 0.70,
    a_subtle: 0.52,
    a_disabled: 0.32,
    a_line: 0.09,
    a_line_strong: 0.20,
    a_wash: 0.05,
    a_wash_strong: 0.09,
    a_fill_disabled: 0.11,
    ..DARK
};

fn palette() -> &'static Palette {
    match theme_mode() {
        ThemeMode::Light => &LIGHT,
        ThemeMode::Dark => &DARK,
        ThemeMode::Charcoal => &CHARCOAL,
    }
}

/// Blends `fg` at alpha `a` over opaque `bg` so interactive states never rely on transparency.
fn blend(fg: Rgba, bg: Rgba, a: f32) -> Hsla {
    Rgba {
        r: fg.r * a + bg.r * (1.0 - a),
        g: fg.g * a + bg.g * (1.0 - a),
        b: fg.b * a + bg.b * (1.0 - a),
        a: 1.0,
    }
    .into()
}

fn shift_lightness(color: Rgba, delta: f32) -> Hsla {
    let mut hsla: Hsla = color.into();
    hsla.l = (hsla.l + delta).clamp(0.0, 1.0);
    hsla
}

// --- Semantic color tokens ---

/// Window frame / sidebar background.
pub fn frame() -> Hsla {
    palette().ground.into()
}

/// Main raised content paper background.
pub fn paper() -> Hsla {
    palette().surface.into()
}

/// Grouped settings/content card surface.
pub fn card() -> Hsla {
    palette().card.into()
}

/// Focused input or active segmented thumb surface.
pub fn surface() -> Hsla {
    palette().overlay.into()
}

/// Text selection highlight fill inside editable inputs.
pub fn selection() -> Hsla {
    let p = palette();
    blend(p.signal, p.overlay, 0.28)
}

/// Floating overlay surface (menus, popovers, dialogs).
pub fn overlay() -> Hsla {
    palette().overlay.into()
}

/// Primary body and heading text.
pub fn text() -> Hsla {
    palette().ink.into()
}

/// Secondary metadata text.
pub fn text_muted() -> Hsla {
    let p = palette();
    blend(p.ink, p.surface, p.a_muted)
}

/// Tertiary hints, captions, and subtle icons.
pub fn text_subtle() -> Hsla {
    let p = palette();
    blend(p.ink, p.surface, p.a_subtle)
}

/// Disabled control text.
pub fn text_disabled() -> Hsla {
    let p = palette();
    blend(p.ink, p.surface, p.a_disabled)
}

/// Subtle hairline border.
pub fn line() -> Hsla {
    let p = palette();
    blend(p.ink, p.surface, p.a_line)
}

/// Strong control border (outlined buttons, checkboxes).
pub fn line_strong() -> Hsla {
    let p = palette();
    blend(p.ink, p.surface, p.a_line_strong)
}

/// Primary accent color.
pub fn signal() -> Hsla {
    palette().signal.into()
}

/// Focused border / cursor color.
pub fn signal_line() -> Hsla {
    signal()
}

/// Text/icon color drawn on top of `signal`.
pub fn on_signal() -> Hsla {
    palette().on_signal.into()
}

/// Accent fill on hover.
pub fn accent_hover() -> Hsla {
    let delta = if matches!(theme_mode(), ThemeMode::Light) {
        -0.04
    } else {
        0.04
    };
    shift_lightness(palette().signal, delta)
}

/// Accent fill while pressed.
pub fn accent_pressed() -> Hsla {
    let delta = if matches!(theme_mode(), ThemeMode::Light) {
        -0.08
    } else {
        -0.04
    };
    shift_lightness(palette().signal, delta)
}

/// Destructive / error accent color.
pub fn danger() -> Hsla {
    palette().danger.into()
}

/// Soft surface behind error or warning banners.
pub fn danger_surface() -> Hsla {
    palette().danger_surface.into()
}

/// Danger fill on hover.
pub fn danger_hover() -> Hsla {
    shift_lightness(palette().danger, -0.04)
}

/// Danger fill while pressed.
pub fn danger_pressed() -> Hsla {
    shift_lightness(palette().danger, -0.08)
}

/// Ready / healthy status indicator color.
pub fn synced() -> Hsla {
    palette().synced.into()
}

/// Argus-style telemetry accent for CPU utilization.
pub fn metric_cpu() -> Hsla {
    palette().metric_cpu.into()
}

/// Argus-style telemetry accent for system RAM usage.
pub fn metric_ram() -> Hsla {
    palette().metric_ram.into()
}

/// Argus-style telemetry accent for GPU VRAM usage.
pub fn metric_vram() -> Hsla {
    palette().metric_vram.into()
}

/// Argus-style telemetry accent for GPU compute utilization & temperature.
pub fn metric_gpu() -> Hsla {
    palette().metric_gpu.into()
}

/// Argus-style telemetry accent for GPU power / throughput.
pub fn metric_power() -> Hsla {
    palette().metric_power.into()
}

/// Translucent sparkline fill derived from a metric accent color.
pub fn sparkline_fill(mut accent: Hsla) -> Hsla {
    accent.a = if matches!(theme_mode(), ThemeMode::Light) {
        0.14
    } else {
        0.18
    };
    accent
}

/// Hero numeric metric readout: 28 px semibold tabular text.
pub fn type_metric_hero<E: gpui::Styled>(el: E) -> E {
    el.text_size(fs_28())
        .font_weight(FW_STRONG)
        .text_color(text())
}

/// Hover wash over surfaces (opaque blend for Mica/Acrylic safety).
pub fn wash() -> Hsla {
    let p = palette();
    blend(p.ink, p.surface, p.a_wash)
}

/// Active / pressed / selected wash over surfaces.
pub fn wash_strong() -> Hsla {
    let p = palette();
    blend(p.ink, p.surface, p.a_wash_strong)
}

/// Dimming wash painted behind modal dialogs so the dialog reads as a raised layer.
pub fn modal_backdrop() -> Hsla {
    Hsla {
        h: 0.0,
        s: 0.0,
        l: 0.0,
        a: if matches!(theme_mode(), ThemeMode::Light) {
            0.42
        } else {
            0.58
        },
    }
}

/// Disabled filled control background.
pub fn fill_disabled() -> Hsla {
    let p = palette();
    blend(p.ink, p.surface, p.a_fill_disabled)
}

/// Text color on disabled filled controls.
pub fn text_on_disabled() -> Hsla {
    text_disabled()
}

// --- Elevation ---

/// Subtle shadow for raised paper sheets.
pub fn elev_2() -> Vec<BoxShadow> {
    let alpha = if matches!(theme_mode(), ThemeMode::Light) {
        0.06
    } else {
        0.24
    };
    vec![BoxShadow {
        color: Rgba {
            r: 0.,
            g: 0.,
            b: 0.,
            a: alpha,
        }
        .into(),
        offset: point(px(0.), px(1.)),
        blur_radius: px(4.),
        spread_radius: px(0.),
        inset: false,
    }]
}

/// Subtle shadow for active segmented control thumbs.
pub fn elev_thumb() -> Vec<BoxShadow> {
    let alpha = if matches!(theme_mode(), ThemeMode::Light) {
        0.08
    } else {
        0.28
    };
    vec![BoxShadow {
        color: Rgba {
            r: 0.,
            g: 0.,
            b: 0.,
            a: alpha,
        }
        .into(),
        offset: point(px(0.), px(1.)),
        blur_radius: px(2.),
        spread_radius: px(0.),
        inset: false,
    }]
}
