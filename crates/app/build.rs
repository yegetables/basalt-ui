//! Embeds the multi-resolution `assets/icon.ico` as Win32 resource ID `1` into `basalt-ui.exe`
//! so Windows Explorer, taskbar, titlebar, Alt-Tab, and the system tray all share the same icon.

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn main() {
    // Inject the display/build version: official builds use CARGO_PKG_VERSION, local dev
    // builds pass BASALT_UI_BUILD_VERSION=<x.y.z>-dev.<n> (see scripts/dev-version.ps1).
    println!("cargo:rerun-if-env-changed=BASALT_UI_BUILD_VERSION");
    let build_version = env::var("BASALT_UI_BUILD_VERSION")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| env::var("CARGO_PKG_VERSION").unwrap_or_default());
    println!("cargo:rustc-env=BASALT_UI_VERSION={build_version}");

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let ico_path = manifest_dir
        .join("..")
        .join("..")
        .join("assets")
        .join("icon.ico");
    println!("cargo:rerun-if-changed={}", ico_path.display());

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    if !ico_path.is_file() {
        return;
    }

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap_or_default());
    let rc_path = out_dir.join("basalt_app_icon.rc");
    let res_path = out_dir.join("basalt_app_icon.res");

    let ico_escaped = ico_path
        .canonicalize()
        .unwrap_or(ico_path)
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('\\', "/");
    let rc_body = format!("1 ICON \"{ico_escaped}\"\n");
    if fs::write(&rc_path, rc_body).is_err() {
        return;
    }

    // Try `llvm-rc` first (available via Scoop/LLVM), then Windows SDK `rc.exe`.
    let compiled = try_compile_rc("llvm-rc", &rc_path, &res_path)
        || try_compile_rc("rc.exe", &rc_path, &res_path);
    if compiled && res_path.is_file() {
        println!("cargo:rustc-link-arg-bin=basalt-ui={}", res_path.display());
    }
}

fn try_compile_rc(tool: &str, rc_path: &PathBuf, res_path: &PathBuf) -> bool {
    let mut cmd = Command::new(tool);
    if tool == "llvm-rc" {
        cmd.arg("/FO").arg(res_path).arg(rc_path);
    } else {
        cmd.arg("/nologo").arg("/fo").arg(res_path).arg(rc_path);
    }
    cmd.status().is_ok_and(|s| s.success())
}
