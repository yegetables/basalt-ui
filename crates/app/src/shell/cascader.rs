use basalt_ui::theme;
use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled,
    Window, div,
};

use crate::{BasaltShell, format_short_dir, group_models_by_dir};

impl BasaltShell {
    /// Renders the floating 2-level Workbench model cascader (`Directory ▸ Model`).
    /// Level 2 stays hidden until the user hovers or clicks a directory in Level 1.
    #[expect(
        clippy::too_many_lines,
        reason = "renders deferred backdrop, level-1 directory column, and conditional level-2 model list"
    )]
    pub(crate) fn render_model_cascader_overlay(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        if !self.model_cascader_open {
            return div().into_any_element();
        }
        let quick_models = {
            let lib = self.library_model_entries();
            if lib.is_empty() {
                self.telemetry.lock().models.clone()
            } else {
                lib
            }
        };
        let groups = group_models_by_dir(&quick_models);
        if groups.is_empty() {
            return div().into_any_element();
        }

        let vp = window.viewport_size();
        let raw = self
            .model_cascader_pos
            .unwrap_or_else(|| gpui::point(theme::s_32() * 9.0, theme::s_32() * 9.0));
        let col1_w = theme::s_32() * 9.0;
        let col2_w = theme::s_32() * 9.5;
        let has_level2 = self.model_cascader_hovered_group.is_some();
        let total_w = if has_level2 {
            col1_w + col2_w + theme::s_8()
        } else {
            col1_w
        };
        let est_h = theme::s_32() * 9.0;
        let pos_x = raw
            .x
            .clamp(theme::s_8(), (vp.width - total_w).max(theme::s_8()));
        let pos_y =
            (raw.y + theme::s_12()).clamp(theme::s_8(), (vp.height - est_h).max(theme::s_8()));

        let mut level1 = div()
            .flex()
            .flex_col()
            .gap(theme::s_2())
            .p(theme::s_6())
            .w(col1_w)
            .bg(theme::card())
            .border(theme::border_1())
            .border_color(theme::line())
            .rounded(theme::r_8())
            .shadow(theme::elev_2());

        for (g_idx, (dir_key, models)) in groups.iter().enumerate() {
            let is_hovered = self.model_cascader_hovered_group.as_deref() == Some(dir_key.as_str());
            let label = format_short_dir(std::path::Path::new(dir_key), 30);
            let dir_hover = dir_key.clone();
            let dir_click = dir_key.clone();
            level1 = level1.child(
                div()
                    .id(format!("wb-casc-dir-{g_idx}"))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(theme::s_6())
                    .px(theme::s_8())
                    .py(theme::s_6())
                    .rounded(theme::r_6())
                    .bg(if is_hovered {
                        theme::wash_strong()
                    } else {
                        theme::card()
                    })
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::wash()))
                    .on_mouse_move(cx.listener(move |this, _ev, _w, cx| {
                        if this.model_cascader_hovered_group.as_deref() != Some(dir_hover.as_str())
                        {
                            this.model_cascader_hovered_group = Some(dir_hover.clone());
                            cx.notify();
                        }
                    }))
                    .on_click(cx.listener(move |this, _ev, _w, cx| {
                        this.model_cascader_hovered_group = Some(dir_click.clone());
                        this.selected_model_group = Some(dir_click.clone());
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .child(theme::type_detail(div()).child(label)),
                    )
                    .child(
                        theme::type_caption(div())
                            .text_color(theme::text_muted())
                            .child(format!("{} ▸", models.len())),
                    ),
            );
        }

        let mut popup = div()
            .id("wb-cascader-popup")
            .occlude()
            .absolute()
            .left(pos_x)
            .top(pos_y)
            .flex()
            .flex_row()
            .items_start()
            .gap(theme::s_4())
            .on_mouse_down(gpui::MouseButton::Left, |_ev, _w, cx| {
                cx.stop_propagation();
            })
            .child(level1);

        if let Some(active_dir) = &self.model_cascader_hovered_group
            && let Some((hovered_idx, (_, models))) = groups
                .iter()
                .enumerate()
                .find(|(_, (k, _))| k == active_dir)
        {
            let row_step = theme::s_32();
            let max_offset = (vp.height - pos_y - theme::s_32() * 4.0).max(theme::s_2());
            let level2_offset = (row_step * hovered_idx as f32).min(max_offset);
            let mut level2 = div()
                .flex()
                .flex_col()
                .gap(theme::s_2())
                .p(theme::s_6())
                .w(col2_w)
                .bg(theme::card())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_8())
                .shadow(theme::elev_2());

            for (m_idx, model) in models.iter().enumerate() {
                let is_selected = self.selected_model.as_deref() == Some(model.path.as_path());
                let size_gib = model.size_bytes as f64 / (1024.0 * 1024.0 * 1024.0);
                let model_path = model.path.clone();
                let dir_owned = active_dir.clone();
                level2 = level2.child(
                    div()
                        .id(format!("wb-casc-model-{m_idx}"))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap(theme::s_8())
                        .px(theme::s_8())
                        .py(theme::s_6())
                        .rounded(theme::r_6())
                        .bg(if is_selected {
                            theme::wash_strong()
                        } else {
                            theme::card()
                        })
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::wash()))
                        .on_click(cx.listener(move |this, _ev, _w, cx| {
                            this.selected_model_group = Some(dir_owned.clone());
                            this.model_cascader_open = false;
                            this.model_cascader_hovered_group = None;
                            this.select_model_path(model_path.clone(), cx);
                        }))
                        .child(div().flex_1().min_w_0().overflow_hidden().child(
                            theme::type_detail(div()).child(format!(
                                "{}{}",
                                if is_selected { "✓ " } else { "" },
                                model.name
                            )),
                        ))
                        .child(
                            theme::type_caption(div())
                                .text_color(theme::text_muted())
                                .child(format!("{size_gib:.1}G")),
                        ),
                );
            }
            popup = popup.child(div().pt(level2_offset).child(level2));
        }

        gpui::deferred(
            div()
                .id("wb-cascader-backdrop")
                .occlude()
                .absolute()
                .inset_0()
                .on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _ev, _w, cx| {
                        this.model_cascader_open = false;
                        this.model_cascader_hovered_group = None;
                        cx.notify();
                    }),
                )
                .child(popup),
        )
        .with_priority(1)
        .into_any_element()
    }
}
