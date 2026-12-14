# Basalt UI — Design System

**English** | [简体中文](docs/zh-CN/DESIGN.md)

Basalt UI adopts a native, GPU-rendered Windows 10/11 desktop aesthetic modeled after **Arke**: crisp hierarchy, responsive controls, zero WebView chrome, and strict token discipline. We start 100% faithful to this default visual language and refine accents or spacing only after reviewing live screens.

## 1. Core Principles

1. **Token-only styling**: Never hardcode a literal color, radius, spacing, or font size outside `crates/ui/src/theme.rs`. Every dimension scales through `scaled_px`, and every color resolves from the active theme palette.
2. **State via color, never opacity**: Never dim controls with opacity—under Windows Mica/Acrylic, faded surfaces let the desktop bleed through. Every interactive state (`hover`, `pressed`, `disabled`) uses an explicit surface/text token.
3. **Three built-in themes**: Light, Dark, and Charcoal (deep grey), with a configurable accent color (`signal`).
4. **Component reuse**: All shared controls live in `crates/ui/src` (the `components`, `metrics`, and `text_input` modules) as stateless GPUI `RenderOnce` views taking explicit inputs. If a screen needs a new visual variant, add it to the matching module instead of drawing a one-off copy.
5. **Keyboard & clarity first**: Every action is reachable by keyboard; every icon-only button has a tooltip and accessible label.

## 2. Color Tokens by Role

| Role | Token | Usage |
| --- | --- | --- |
| Primary text | `text` | Titles, list item names, settings labels, dialog copy |
| Secondary text | `text_muted` | Model metadata, sizes, quantization tags, subtitles |
| Tertiary text | `text_subtle` | Captions, hints, column headers, shortcut hints, empty-state icons |
| Disabled text | `text_disabled` | Controls that cannot be used |
| Subtle borders | `line` | Dividers, resting card borders, resting input borders |
| Strong borders | `line_strong` | Outlined buttons, unchecked checkboxes, off switches |
| Focus / cursor | `signal_line` | Focused text field border, keyboard selection cursor |
| Accent | `signal` / `on_signal` | Primary CTA, active nav indicator, toggles on, progress bars, links |
| Destructive | `danger` / `danger_surface` | Stop/delete danger actions, error text (always paired with an icon) |
| Hover surface | `wash` | Hovered rows, subtle buttons, quiet icon buttons |
| Active / pressed | `wash_strong` | Pressed controls, active toggle buttons, selected rows |
| Filled states | `accent_hover`, `accent_pressed`, `danger_hover`, `danger_pressed`, `fill_disabled`, `text_on_disabled` | Solid button interactive states |
| Surfaces | `frame`, `paper`, `card`, `surface`, `selection`, `overlay` | Window chrome, main content sheet, grouped cards, focused inputs, text-selection highlight, floating popups |
| Status & telemetry | `synced`, `metric_cpu`, `metric_ram`, `metric_vram`, `metric_gpu`, `metric_power`, `sparkline_fill` | Ready / healthy status indicator; per-metric telemetry accents and sparkline area fill |

*(Basalt-specific semantic status—e.g. engine Ready / Loading / Error—uses clear text + icon + the dedicated `synced` (ready / healthy) together with `signal` / `danger` / `text_muted` rather than noisy rainbow badges.)*

## 3. Spacing, Heights, Radii & Dimensions

- **Spacing**: `s_2` (2 px), `s_4` (4 px), `s_6` (6 px), then multiples of 4 from `s_8` (8 px) up to `s_32` (32 px).
- **Control heights**:
  - `h_ctl` (32 px): dialog buttons, text inputs, top-bar icon buttons
  - `h_ctl_md` (30 px): menu rows, dropdown options, segmented controls
  - `h_ctl_sm` (26 px): settings buttons, compact toggles
  - `h_ctl_xs` (24 px): subtle inline buttons, compact icon buttons
  - `h_row` (32 px): standard list rows
- **Layout widths**: `sidebar_w` (232 px) expanded, `sidebar_w_collapsed` (48 px) icon-only rail for navigation and conversations.
- **Border radii**:
  - `r_4`: small controls (≤ 24 px), checkboxes
  - `r_6`: compact inner controls and table cells
  - `r_8`: standard controls (26–32 px), list rows, menu rows, cards
  - `r_12`: floating surfaces (menus, dropdowns, dialogs, toasts)
  - Nested corner rule: `inner_radius = outer_radius - inset`
  - `R_FULL`: pills and progress bars
- **Telemetry & chrome dimensions**: `h_bar` (44 px top bar), `status_dot` (8), `metric_dot` (6), `metric_tile_h` (118), `sparkline_h` (42) / `sparkline_stroke` (1.5), `nav_accent_w/h` (3/16), `border_1` (1); default window size `window_default_w/h` (1080×720).

## 4. Typography Roles (`theme::type_*`)

| Role | Helper | Style |
| --- | --- | --- |
| Page title | `type_page_title` | 24 px Semibold |
| Window / hero title | `type_window_title` | 20 px Semibold |
| Section title | `type_page_section` | 15 px Semibold |
| Sidebar group header | `type_nav_group` | 14 px Semibold |
| Body text | `fs_14` (default) | 14 px Regular (`FW_STRONG` = Semibold for emphasis) |
| Card heading | `type_card_heading` | 13 px Semibold, `text_muted` |
| Dense metadata | `type_dense` | 13 px Regular |
| Detail / caption | `type_detail` / `type_caption` | 12 px |
| Micro / chart labels | `fs_11` | 11 px Regular (dense monitor labels) |
| Hero metric readout | `type_metric_hero` | 28 px Semibold |
| Monospace / telemetry | `type_mono` | System monospace (Cascadia Mono on Windows), 12 px — **required** for VRAM, token/s, latency, ports, paths, SHA-256, and engine logs |

## 5. Elevation

- `elev_2`: raised content sheet (`paper`)
- `elev_thumb`: active segmented-control thumb

*(Further elevation levels—menus, tooltips, dialogs—will be added only when their components land.)*

## 6. Core Component Set (`crates/ui/src`)

Built:

- **`components`**: `Button` (Primary / Standard / Subtle / Danger variants; size ladder), `Card`, `NavItem` (sidebar), `StatusPill`, segmented control (`SegmentOption` + `segmented_track`)
- **`text_input`**: `TextInput` (editable monospace field with clipboard paste)
- **`metrics`**: `Sparkline` & `MetricTile` (Argus-style live telemetry widgets with GPU-rendered vector curves and dedicated `metric_*` accents)

Planned (add only when a feature needs them): `Switch`, `Checkbox`, `Dropdown`, `MenuRow`, `Dialog` + `DialogButtons` (Cancel left, verb-named primary/danger action right), `Keycap`, `Toast`

## 7. Application Layout Blueprint

- **Left vertical sidebar**: navigation (`Workbench`, `Models`, `Chat`, `Monitor`, `Settings`) + compact running-engine status pill at the bottom showing active model and `127.0.0.1:15554`.
- **Main raised paper surface**: active view with page title, primary action bar, and grouped `Card` sections.
- **Non-blocking feedback**: downloads, engine startup, and model loading show inline progress + live log tail without freezing navigation.
