use basalt_ui::theme::{self, UiFont};
use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, Render, StatefulInteractiveElement,
    Styled, Window, div,
};

use crate::monitor;
use crate::{BasaltShell, Page};

impl Render for BasaltShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match self.page {
            Page::Workbench => self.render_workbench(cx).into_any_element(),
            Page::Models => self.render_models(window, cx).into_any_element(),
            Page::Config => self.config_studio.clone().into_any_element(),
            Page::Chat => self.chat_pane.clone().into_any_element(),
            Page::Logs => monitor::render_monitor_page(self, cx).into_any_element(),
            Page::Settings => self.render_settings(cx).into_any_element(),
        };

        let main_pane = if self.page == Page::Chat {
            div()
                .flex()
                .flex_col()
                .size_full()
                .min_h_0()
                .min_w_0()
                .overflow_hidden()
                .p(theme::s_24())
                .bg(theme::paper())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_12())
                .shadow(theme::elev_2())
                .child(content)
                .into_any_element()
        } else {
            div()
                .id("main-scroll-viewport")
                .flex()
                .flex_col()
                .size_full()
                .min_h_0()
                .min_w_0()
                .overflow_y_scroll()
                .track_scroll(&self.main_scroll_handle)
                .p(theme::s_24())
                .bg(theme::paper())
                .border(theme::border_1())
                .border_color(theme::line())
                .rounded(theme::r_12())
                .shadow(theme::elev_2())
                .child(content)
                .into_any_element()
        };

        div()
            .relative()
            .ui_font()
            .flex()
            .size_full()
            .bg(theme::frame())
            .text_color(theme::text())
            .child(self.render_sidebar(cx))
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .min_h_0()
                    .min_w_0()
                    .p(theme::s_8())
                    .child(main_pane),
            )
            .child(monitor::render_col_context_menu_overlay(self, window, cx))
            .child(self.render_model_cascader_overlay(window, cx))
    }
}
