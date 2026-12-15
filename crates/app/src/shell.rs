//! Shell-side split of `BasaltShell`: construction, the lightweight UI polling
//! loop, engine and Python env methods, and the root render dispatch.
mod api_ui;
mod cascader;
mod chrome;
mod config;
mod construct;
pub(crate) mod doctor_preflight;
mod engine;
mod event_loop;
pub(crate) mod helpers;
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
