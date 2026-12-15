//! Shell-side split of `BasaltShell`: construction, the lightweight UI polling
//! loop, engine and Python env methods, and the root render dispatch.
mod api_ui;
mod cascader;
mod chrome;
mod config;
mod construct;
mod engine;
mod event_loop;
mod maintenance;
mod models_inspector;
mod models_page;
mod models_row;
mod preset_bar;
mod presets;
mod render;
mod settings_actions;
mod settings_cards;
mod settings_page;
mod toolchain_ui;
mod workbench;
