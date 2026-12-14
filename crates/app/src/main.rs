//! `basalt-ui.exe` entrypoint. All application logic lives in [`basalt_app`].

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() -> std::process::ExitCode {
    basalt_app::run()
}
