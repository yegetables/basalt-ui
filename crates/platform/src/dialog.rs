//! Native OS picker dialogs (folders, images, model files) executed off the UI thread.

use std::path::{Path, PathBuf};

/// File extensions accepted by [`pick_image_files`] and [`spawn_pick_image_files`].
const IMAGE_EXTENSIONS: &[&str] = &["png", "jpg", "jpeg", "webp"];

/// File extensions accepted by [`pick_model_file`] and [`spawn_pick_model_file`].
const MODEL_EXTENSIONS: &[&str] = &["basalt", "gguf"];

/// File extensions offered when exporting logs.
const LOG_EXTENSIONS: &[&str] = &["log", "txt"];

/// File extensions accepted when picking a Basalt JSON config file.
const CONFIG_EXTENSIONS: &[&str] = &["json"];

/// Opens a native OS folder selection dialog synchronously.
///
/// Callers in the desktop UI must invoke [`spawn_pick_folder`] instead so the GPUI UI thread
/// is never blocked by a modal OS dialog.
pub fn pick_folder(title: &str, initial_dir: Option<&Path>) -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new().set_title(title);
    if let Some(dir) = initial_dir.filter(|p| p.is_dir()) {
        dialog = dialog.set_directory(dir);
    }
    dialog.pick_folder()
}

/// Opens a native OS folder selection dialog on a background thread and invokes `on_result`
/// with the selected directory (or `None` if canceled).
pub fn spawn_pick_folder<F>(title: impl Into<String>, initial_dir: Option<PathBuf>, on_result: F)
where
    F: FnOnce(Option<PathBuf>) + Send + 'static,
{
    let title = title.into();
    crate::spawn_thread("basalt-folder-picker", move || {
        let picked = pick_folder(&title, initial_dir.as_deref());
        on_result(picked);
    });
}

/// Opens a native OS multi-file image picker synchronously.
///
/// The dialog is filtered to `png`, `jpg`, `jpeg`, and `webp` files. Returns an empty `Vec`
/// when the user cancels the dialog.
///
/// Prefer [`spawn_pick_image_files`] from the GPUI UI thread so the modal dialog never blocks
/// rendering.
pub fn pick_image_files(title: &str) -> Vec<PathBuf> {
    rfd::FileDialog::new()
        .set_title(title)
        .add_filter("Images", IMAGE_EXTENSIONS)
        .pick_files()
        .unwrap_or_default()
}

/// Opens a native OS multi-file image picker on a background thread and invokes `on_result`
/// with every selected image path (empty when canceled).
pub fn spawn_pick_image_files<F>(title: impl Into<String>, on_result: F)
where
    F: FnOnce(Vec<PathBuf>) + Send + 'static,
{
    let title = title.into();
    crate::spawn_thread("basalt-image-picker", move || {
        let picked = pick_image_files(&title);
        on_result(picked);
    });
}

/// Opens a native OS single-file model picker synchronously.
///
/// The dialog is filtered to `basalt` and `gguf` files. When `initial_dir` points at an
/// existing directory the dialog opens there; otherwise the OS chooses the default location.
/// Returns `None` when the user cancels.
///
/// Prefer [`spawn_pick_model_file`] from the GPUI UI thread so the modal dialog never blocks
/// rendering.
pub fn pick_model_file(title: &str, initial_dir: Option<&Path>) -> Option<PathBuf> {
    let mut dialog = rfd::FileDialog::new()
        .set_title(title)
        .add_filter("Models", MODEL_EXTENSIONS);
    if let Some(dir) = initial_dir.filter(|p| p.is_dir()) {
        dialog = dialog.set_directory(dir);
    }
    dialog.pick_file()
}

/// Opens a native OS single-file model picker on a background thread and invokes `on_result`
/// with the selected model path (or `None` if canceled).
pub fn spawn_pick_model_file<F>(
    title: impl Into<String>,
    initial_dir: Option<PathBuf>,
    on_result: F,
) where
    F: FnOnce(Option<PathBuf>) + Send + 'static,
{
    let title = title.into();
    crate::spawn_thread("basalt-model-picker", move || {
        let picked = pick_model_file(&title, initial_dir.as_deref());
        on_result(picked);
    });
}

/// Opens a native OS single-file picker for locating a Basalt JSON config file off the UI thread.
pub fn spawn_pick_config_file<F>(
    title: impl Into<String>,
    initial_dir: Option<PathBuf>,
    on_result: F,
) where
    F: FnOnce(Option<PathBuf>) + Send + 'static,
{
    let title = title.into();
    crate::spawn_thread("basalt-config-picker", move || {
        let mut dialog = rfd::FileDialog::new()
            .set_title(&title)
            .add_filter("JSON Config", CONFIG_EXTENSIONS);
        if let Some(dir) = initial_dir.as_deref().filter(|p| p.is_dir()) {
            dialog = dialog.set_directory(dir);
        }
        on_result(dialog.pick_file());
    });
}

/// Opens a file with the host OS default editor on a background thread.
pub fn open_in_default_editor(path: PathBuf) {
    crate::spawn_thread("basalt-open-editor", move || {
        #[cfg(windows)]
        {
            let _ = std::process::Command::new("cmd")
                .args(["/C", "start", ""])
                .arg(&path)
                .spawn();
        }
        #[cfg(target_os = "macos")]
        {
            let _ = std::process::Command::new("open").arg(&path).spawn();
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let _ = std::process::Command::new("xdg-open").arg(&path).spawn();
        }
    });
}

/// Opens a native OS single-file picker for locating `uv.exe` on a background thread.
pub fn spawn_pick_uv_exe<F>(title: impl Into<String>, initial_dir: Option<PathBuf>, on_result: F)
where
    F: FnOnce(Option<PathBuf>) + Send + 'static,
{
    let title = title.into();
    crate::spawn_thread("basalt-uv-picker", move || {
        let mut dialog = rfd::FileDialog::new().set_title(&title);
        if cfg!(windows) {
            dialog = dialog.add_filter("Executable", &["exe"]);
        }
        if let Some(dir) = initial_dir.as_deref().filter(|p| p.is_dir()) {
            dialog = dialog.set_directory(dir);
        }
        on_result(dialog.pick_file());
    });
}

/// Opens a native OS save-file dialog on a background thread for exporting logs.
pub fn spawn_save_log_file<F>(
    title: impl Into<String>,
    default_name: impl Into<String>,
    initial_dir: Option<PathBuf>,
    on_result: F,
) where
    F: FnOnce(Option<PathBuf>) + Send + 'static,
{
    let title = title.into();
    let default_name = default_name.into();
    crate::spawn_thread("basalt-log-exporter", move || {
        let mut dialog = rfd::FileDialog::new()
            .set_title(&title)
            .set_file_name(&default_name)
            .add_filter("Log Files", LOG_EXTENSIONS);
        if let Some(dir) = initial_dir.as_deref().filter(|p| p.is_dir()) {
            dialog = dialog.set_directory(dir);
        }
        on_result(dialog.save_file());
    });
}

/// Opens a native OS save-file dialog on a background thread for exporting JSON reports.
pub fn spawn_save_json_file<F>(
    title: impl Into<String>,
    default_name: impl Into<String>,
    initial_dir: Option<PathBuf>,
    on_result: F,
) where
    F: FnOnce(Option<PathBuf>) + Send + 'static,
{
    let title = title.into();
    let default_name = default_name.into();
    crate::spawn_thread("basalt-json-exporter", move || {
        let mut dialog = rfd::FileDialog::new()
            .set_title(&title)
            .set_file_name(&default_name)
            .add_filter("JSON Files", CONFIG_EXTENSIONS);
        if let Some(dir) = initial_dir.as_deref().filter(|p| p.is_dir()) {
            dialog = dialog.set_directory(dir);
        }
        on_result(dialog.save_file());
    });
}

/// Opens the system file manager positioned at `path` (highlighting the file when it exists, or
/// opening its parent directory otherwise) on a background thread.
pub fn reveal_in_file_manager(path: PathBuf) {
    crate::spawn_thread("basalt-reveal-file", move || {
        let target_exists = path.is_file();
        let fallback_dir = if path.is_dir() {
            path.clone()
        } else {
            path.parent()
                .map_or_else(|| PathBuf::from("."), Path::to_path_buf)
        };
        if !target_exists {
            let _ = std::fs::create_dir_all(&fallback_dir);
        }

        #[cfg(windows)]
        {
            let mut cmd = std::process::Command::new("explorer.exe");
            if target_exists {
                cmd.arg(format!("/select,{}", path.display()));
            } else {
                cmd.arg(&fallback_dir);
            }
            if let Err(err) = cmd.spawn() {
                log::warn!("failed to open explorer for {}: {err}", path.display());
            }
        }

        #[cfg(target_os = "macos")]
        {
            let mut cmd = std::process::Command::new("open");
            if target_exists {
                cmd.arg("-R").arg(&path);
            } else {
                cmd.arg(&fallback_dir);
            }
            let _ = cmd.spawn();
        }

        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let _ = std::process::Command::new("xdg-open")
                .arg(&fallback_dir)
                .spawn();
        }
    });
}

/// Opens an `http://` or `https://` URL in the user's default web browser off the UI thread.
pub fn open_url_in_browser(url: impl Into<String>) {
    let url = url.into();
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return;
    }
    crate::spawn_thread("basalt-open-url", move || {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let mut cmd = std::process::Command::new("cmd.exe");
            cmd.args(["/C", "start", "", &url])
                .creation_flags(CREATE_NO_WINDOW);
            let _ = cmd.spawn();
        }
        #[cfg(target_os = "macos")]
        {
            let _ = std::process::Command::new("open").arg(&url).spawn();
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            let _ = std::process::Command::new("xdg-open").arg(&url).spawn();
        }
    });
}

/// Resolves a Basalt executable inside a user-selected directory when present.
///
/// Checks `<dir>/<exe>`, `<dir>/bin/<exe>`, and returns the executable path if found;
/// otherwise returns `dir` unchanged so the caller still sees the chosen folder.
pub fn resolve_basalt_exe_in_dir(dir: &Path) -> PathBuf {
    let exe_name = if cfg!(windows) {
        "basalt.exe"
    } else {
        "basalt"
    };

    let direct = dir.join(exe_name);
    if direct.is_file() {
        return direct;
    }

    let nested_bin = dir.join("bin").join(exe_name);
    if nested_bin.is_file() {
        return nested_bin;
    }

    dir.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::{IMAGE_EXTENSIONS, MODEL_EXTENSIONS, resolve_basalt_exe_in_dir};
    use tempfile::TempDir;

    #[test]
    fn resolves_direct_and_bin_basalt_executable() {
        let exe_name = if cfg!(windows) {
            "basalt.exe"
        } else {
            "basalt"
        };

        let dir = TempDir::new().expect("tempdir");
        assert_eq!(resolve_basalt_exe_in_dir(dir.path()), dir.path());

        let bin_dir = dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir).expect("mkdir bin");
        let nested_exe = bin_dir.join(exe_name);
        std::fs::write(&nested_exe, b"stub").expect("write nested exe");
        assert_eq!(resolve_basalt_exe_in_dir(dir.path()), nested_exe);

        let direct_exe = dir.path().join(exe_name);
        std::fs::write(&direct_exe, b"stub").expect("write direct exe");
        assert_eq!(resolve_basalt_exe_in_dir(dir.path()), direct_exe);
    }

    #[test]
    fn image_and_model_filters_cover_supported_extensions() {
        assert!(IMAGE_EXTENSIONS.contains(&"png"));
        assert!(IMAGE_EXTENSIONS.contains(&"jpg"));
        assert!(IMAGE_EXTENSIONS.contains(&"jpeg"));
        assert!(IMAGE_EXTENSIONS.contains(&"webp"));

        assert!(MODEL_EXTENSIONS.contains(&"basalt"));
        assert!(MODEL_EXTENSIONS.contains(&"gguf"));
    }
}
