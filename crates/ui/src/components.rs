//! Reusable stateless GPUI controls (`RenderOnce`) strictly styled via [`crate::theme`].

use gpui::{
    AnyElement, App, AppContext, ClickEvent, Context, Div, ElementId, InteractiveElement,
    IntoElement, ParentElement, Render, RenderOnce, SharedString, StatefulInteractiveElement,
    Styled, Window, div,
};

use crate::theme;

/// Visual style of a [`Button`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ButtonVariant {
    /// Solid accent CTA.
    Primary,
    /// Outlined standard control.
    #[default]
    Standard,
    /// Low-emphasis inline action with hover wash.
    Subtle,
    /// Solid destructive action.
    Danger,
}

/// Height preset of a [`Button`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ButtonSize {
    /// Standard 32 px height.
    #[default]
    Regular,
    /// Compact 26 px height.
    Small,
}

type ClickHandler = Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>;

/// Standard clickable button.
#[must_use]
#[derive(IntoElement)]
pub struct Button {
    id: ElementId,
    label: SharedString,
    variant: ButtonVariant,
    size: ButtonSize,
    disabled: bool,
    tooltip: Option<SharedString>,
    on_click: Option<ClickHandler>,
}

impl Button {
    /// Creates a new button with the given element id and display label.
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            variant: ButtonVariant::Standard,
            size: ButtonSize::Regular,
            disabled: false,
            tooltip: None,
            on_click: None,
        }
    }

    /// Sets the visual variant.
    pub fn variant(mut self, variant: ButtonVariant) -> Self {
        self.variant = variant;
        self
    }

    /// Sets the height preset.
    pub fn size(mut self, size: ButtonSize) -> Self {
        self.size = size;
        self
    }

    /// Marks the button disabled.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Attaches a hover tooltip.
    pub fn tooltip(mut self, tooltip: impl Into<SharedString>) -> Self {
        self.tooltip = Some(tooltip.into());
        self
    }

    /// Registers a click handler.
    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for Button {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let (height, text_size, radius, pad_x) = match self.size {
            ButtonSize::Regular => (theme::h_ctl(), theme::fs_14(), theme::r_8(), theme::s_12()),
            ButtonSize::Small => (
                theme::h_ctl_sm(),
                theme::fs_12(),
                theme::r_8(),
                theme::s_12(),
            ),
        };

        let mut el = div()
            .id(self.id)
            .flex()
            .items_center()
            .justify_center()
            .h(height)
            .px(pad_x)
            .rounded(radius)
            .text_size(text_size)
            .font_weight(theme::FW_STRONG);

        if self.disabled {
            el = match self.variant {
                ButtonVariant::Primary | ButtonVariant::Danger => el
                    .bg(theme::fill_disabled())
                    .text_color(theme::text_on_disabled()),
                ButtonVariant::Standard => el
                    .border(theme::border_1())
                    .border_color(theme::line())
                    .text_color(theme::text_disabled()),
                ButtonVariant::Subtle => el.text_color(theme::text_disabled()),
            };
        } else {
            el = match self.variant {
                ButtonVariant::Primary => el
                    .bg(theme::signal())
                    .text_color(theme::on_signal())
                    .hover(|s| s.bg(theme::accent_hover()))
                    .active(|s| s.bg(theme::accent_pressed())),
                ButtonVariant::Danger => el
                    .bg(theme::danger())
                    .text_color(theme::on_signal())
                    .hover(|s| s.bg(theme::danger_hover()))
                    .active(|s| s.bg(theme::danger_pressed())),
                ButtonVariant::Standard => el
                    .bg(theme::card())
                    .border(theme::border_1())
                    .border_color(theme::line_strong())
                    .text_color(theme::text())
                    .hover(|s| s.bg(theme::wash()))
                    .active(|s| s.bg(theme::wash_strong())),
                ButtonVariant::Subtle => el
                    .text_color(theme::text())
                    .hover(|s| s.bg(theme::wash()))
                    .active(|s| s.bg(theme::wash_strong())),
            };
            if let Some(on_click) = self.on_click {
                el = el.cursor_pointer().on_click(on_click);
            }
        }

        if let Some(tooltip) = self.tooltip {
            el = el.tooltip(move |_window, cx| {
                cx.new(|_| TextTooltip {
                    text: tooltip.clone(),
                })
                .into()
            });
        }

        el.child(self.label)
    }
}

/// Tooltip bubble showing a short hover hint for a [`Button`] or [`NavItem`].
struct TextTooltip {
    text: SharedString,
}

impl Render for TextTooltip {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .max_w(theme::s_32() * 8.0)
            .px(theme::s_8())
            .py(theme::s_4())
            .bg(theme::overlay())
            .border(theme::border_1())
            .border_color(theme::line())
            .rounded(theme::r_6())
            .shadow(theme::elev_2())
            .child(
                theme::type_detail(div())
                    .text_color(theme::text())
                    .child(self.text.clone()),
            )
    }
}

/// Grouped content card with optional heading and description.
#[must_use]
#[derive(IntoElement)]
pub struct Card {
    heading: Option<SharedString>,
    description: Option<SharedString>,
    children: Vec<AnyElement>,
}

impl Card {
    /// Creates an empty card container.
    pub fn new() -> Self {
        Self {
            heading: None,
            description: None,
            children: Vec::new(),
        }
    }

    /// Sets the muted heading rendered above the card box.
    pub fn heading(mut self, heading: impl Into<SharedString>) -> Self {
        self.heading = Some(heading.into());
        self
    }

    /// Sets an optional helper description under the heading.
    pub fn description(mut self, description: impl Into<SharedString>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Appends a child element inside the card body.
    pub fn child(mut self, child: impl IntoElement) -> Self {
        self.children.push(child.into_any_element());
        self
    }
}

impl Default for Card {
    fn default() -> Self {
        Self::new()
    }
}

impl RenderOnce for Card {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let mut root = div().flex().flex_col().gap(theme::s_8());

        if self.heading.is_some() || self.description.is_some() {
            let mut header = div().flex().flex_col().gap(theme::s_2());
            if let Some(heading) = self.heading {
                header = header.child(theme::type_card_heading(div()).child(heading));
            }
            if let Some(description) = self.description {
                header = header.child(theme::type_detail(div()).child(description));
            }
            root = root.child(header);
        }

        let body = div()
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .p(theme::s_16())
            .bg(theme::card())
            .border(theme::border_1())
            .border_color(theme::line())
            .rounded(theme::r_8())
            .children(self.children);

        root.child(body)
    }
}

/// Track container for a segmented control.
pub fn segmented_track() -> Div {
    div()
        .flex()
        .items_center()
        .gap(theme::s_2())
        .p(theme::s_2())
        .bg(theme::wash())
        .border(theme::border_1())
        .border_color(theme::line())
        .rounded(theme::r_8())
}

/// One selectable option inside [`segmented_track`].
#[must_use]
#[derive(IntoElement)]
pub struct SegmentOption {
    id: ElementId,
    label: SharedString,
    selected: bool,
    on_click: Option<ClickHandler>,
}

impl SegmentOption {
    /// Creates a segmented control option.
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>, selected: bool) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            selected,
            on_click: None,
        }
    }

    /// Registers a click handler.
    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for SegmentOption {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let mut el = div()
            .id(self.id)
            .flex()
            .items_center()
            .justify_center()
            .h(theme::h_ctl_sm())
            .px(theme::s_12())
            .rounded(theme::r_6())
            .text_size(theme::fs_13())
            .cursor_pointer();

        if self.selected {
            el = el
                .bg(theme::surface())
                .text_color(theme::text())
                .font_weight(theme::FW_STRONG)
                .shadow(theme::elev_thumb());
        } else {
            el = el
                .text_color(theme::text_muted())
                .hover(|s| s.bg(theme::wash()).text_color(theme::text()));
        }

        if let Some(on_click) = self.on_click {
            el = el.on_click(on_click);
        }

        el.child(self.label)
    }
}

/// Vertical sidebar navigation item.
#[must_use]
#[derive(IntoElement)]
pub struct NavItem {
    id: ElementId,
    label: SharedString,
    active: bool,
    tooltip: Option<SharedString>,
    on_click: Option<ClickHandler>,
}

impl NavItem {
    /// Creates a sidebar navigation row.
    pub fn new(id: impl Into<ElementId>, label: impl Into<SharedString>, active: bool) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            active,
            tooltip: None,
            on_click: None,
        }
    }

    /// Attaches a hover tooltip (useful when the label is truncated).
    pub fn tooltip(mut self, tooltip: impl Into<SharedString>) -> Self {
        self.tooltip = Some(tooltip.into());
        self
    }

    /// Registers a click handler.
    pub fn on_click(
        mut self,
        handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }
}

impl RenderOnce for NavItem {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let mut row = div()
            .id(self.id)
            .flex()
            .items_center()
            .gap(theme::s_8())
            .w_full()
            .min_w_0()
            .h(theme::h_row())
            .px(theme::s_8())
            .rounded(theme::r_8())
            .text_size(theme::fs_14())
            .cursor_pointer();

        if self.active {
            row = row
                .bg(theme::wash_strong())
                .text_color(theme::text())
                .font_weight(theme::FW_STRONG);
        } else {
            row = row
                .text_color(theme::text_muted())
                .hover(|s| s.bg(theme::wash()).text_color(theme::text()));
        }

        if let Some(on_click) = self.on_click {
            row = row.on_click(on_click);
        }

        if let Some(tooltip) = self.tooltip {
            row = row.tooltip(move |_window, cx| {
                cx.new(|_| TextTooltip {
                    text: tooltip.clone(),
                })
                .into()
            });
        }

        let indicator = div()
            .flex_shrink_0()
            .w(theme::nav_accent_w())
            .h(theme::nav_accent_h())
            .rounded(theme::R_FULL)
            .when_active(self.active);

        row.child(indicator).child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .truncate()
                .child(self.label),
        )
    }
}

trait IndicatorExt: Sized {
    fn when_active(self, active: bool) -> Self;
}

impl IndicatorExt for Div {
    fn when_active(self, active: bool) -> Self {
        if active {
            self.bg(theme::signal())
        } else {
            self
        }
    }
}

/// Compact sidebar footer status pill displaying gateway endpoint and engine state.
#[must_use]
#[derive(IntoElement)]
pub struct StatusPill {
    status_label: SharedString,
    endpoint: SharedString,
    online: bool,
}

impl StatusPill {
    /// Creates a compact status pill for the sidebar footer.
    pub fn new(
        status_label: impl Into<SharedString>,
        endpoint: impl Into<SharedString>,
        online: bool,
    ) -> Self {
        Self {
            status_label: status_label.into(),
            endpoint: endpoint.into(),
            online,
        }
    }
}

impl RenderOnce for StatusPill {
    fn render(self, _window: &mut Window, _cx: &mut App) -> impl IntoElement {
        let dot_color = if self.online {
            theme::synced()
        } else {
            theme::text_subtle()
        };

        div()
            .flex()
            .flex_col()
            .gap(theme::s_4())
            .p(theme::s_12())
            .bg(theme::card())
            .border(theme::border_1())
            .border_color(theme::line())
            .rounded(theme::r_8())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::s_8())
                    .child(
                        div()
                            .w(theme::status_dot())
                            .h(theme::status_dot())
                            .rounded(theme::R_FULL)
                            .bg(dot_color),
                    )
                    .child(theme::type_dense(div()).child(self.status_label)),
            )
            .child(theme::type_mono(div()).child(self.endpoint))
    }
}
