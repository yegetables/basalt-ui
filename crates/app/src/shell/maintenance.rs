use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use basalt_core::{DownloadSourceKind, GithubMirror};
use basalt_engines::app_updater::{check_app_update, stage_app_update};
use basalt_engines::supervisor::EngineStatus;
use basalt_engines::toolchain::{
    ToolAvailability, authenticate_gh_with_token, authenticate_hf_with_token, install_hfd_script,
    probe_toolchain,
};
use basalt_engines::updater::{
    GithubMirrorOptions, UpdateLayout, check_latest_release, detect_update_layout,
    download_and_install_release, infer_local_version,
};
use basalt_gateway::client::spawn_fetch_models;
use basalt_platform::dialog::spawn_pick_folder;
use basalt_platform::job::spawn_detached_exe;
use gpui::Context;

use crate::{APP_VERSION, BasaltShell, current_unix_ms, resolve_app_update_target};

impl BasaltShell {
    pub(crate) fn github_mirror_options(&self) -> GithubMirrorOptions {
        GithubMirrorOptions {
            prefer_gh_cli: self.settings.github_prefer_gh_cli,
            mirror_prefix: self.settings.github_mirror_prefix(),
        }
    }

    pub(crate) fn probe_toolchain_async(&mut self, cx: &mut Context<Self>) {
        if self.toolchain_probing {
            return;
        }
        self.toolchain_probing = true;
        let user_uv = self.settings.uv_exe_path.clone();
        let bundled_uv = basalt_platform::paths::bundled_uv_exe().ok();
        let bundled_hfd = basalt_platform::paths::bundled_hfd_script().ok();
        let sink = Arc::clone(&self.pending_toolchain);
        basalt_platform::spawn_thread("basalt-toolchain-probe", move || {
            let report = probe_toolchain(
                user_uv.as_deref(),
                bundled_uv.as_deref(),
                bundled_hfd.as_deref(),
            );
            *sink.lock() = Some(report);
        });
        cx.notify();
    }

    pub(crate) fn install_hfd_async(&mut self, cx: &mut Context<Self>) {
        if self.hfd_installing {
            return;
        }
        let Ok(dest) = basalt_platform::paths::bundled_hfd_script() else {
            return;
        };
        self.hfd_installing = true;
        let sink = Arc::clone(&self.pending_hfd_install);
        basalt_platform::spawn_thread("basalt-install-hfd", move || {
            let res = install_hfd_script(&dest);
            *sink.lock() = Some(res);
        });
        cx.notify();
    }

    pub(crate) fn submit_gh_token_auth(&mut self, cx: &mut Context<Self>) {
        if self.gh_auth_busy {
            return;
        }
        let token = self.gh_token_input.read(cx).text().trim().to_owned();
        // Immediately wipe token from UI input state; never persist or log.
        self.gh_token_input
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        if token.is_empty() {
            self.gh_auth_notice = Some(rust_i18n::t!("auth.token_empty_err").into_owned());
            cx.notify();
            return;
        }
        self.gh_auth_busy = true;
        self.gh_auth_notice = Some(rust_i18n::t!("auth.verifying").into_owned());
        let sink = Arc::clone(&self.pending_gh_auth);
        basalt_platform::spawn_thread("basalt-gh-auth", move || {
            let res = authenticate_gh_with_token(&token);
            *sink.lock() = Some(res);
        });
        cx.notify();
    }

    pub(crate) fn submit_hf_token_auth(&mut self, cx: &mut Context<Self>) {
        if self.hf_auth_busy {
            return;
        }
        let token = self.hf_token_input.read(cx).text().trim().to_owned();
        // Immediately wipe token from UI input state; never persist or log.
        self.hf_token_input
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        if token.is_empty() {
            self.hf_auth_notice = Some(rust_i18n::t!("auth.token_empty_err").into_owned());
            cx.notify();
            return;
        }
        let hf_avail = self
            .toolchain_report
            .as_ref()
            .map_or(ToolAvailability::Missing, |r| r.hf.clone());
        self.hf_auth_busy = true;
        self.hf_auth_notice = Some(rust_i18n::t!("auth.verifying").into_owned());
        let sink = Arc::clone(&self.pending_hf_auth);
        basalt_platform::spawn_thread("basalt-hf-auth", move || {
            let res = authenticate_hf_with_token(&hf_avail, &token);
            *sink.lock() = Some(res);
        });
        cx.notify();
    }

    pub(crate) fn set_github_mirror(&mut self, mirror: GithubMirror, cx: &mut Context<Self>) {
        self.settings.github_mirror = mirror;
        self.persist_settings();
        cx.notify();
    }

    pub(crate) fn set_github_prefer_gh(&mut self, prefer: bool, cx: &mut Context<Self>) {
        self.settings.github_prefer_gh_cli = prefer;
        self.persist_settings();
        cx.notify();
    }

    pub(crate) fn save_github_custom_mirror(&mut self, cx: &mut Context<Self>) {
        let raw = self.github_mirror_input.read(cx).text().trim().to_owned();
        self.settings.github_custom_mirror = raw;
        self.settings.github_mirror = GithubMirror::Custom;
        self.persist_settings();
        self.settings_notice = Some(rust_i18n::t!("settings.github_mirror_saved").into_owned());
        cx.notify();
    }

    pub(crate) fn pick_models_download_folder(&mut self, cx: &mut Context<Self>) {
        let sink = Arc::clone(&self.pending_download_dir_folder);
        let initial = self
            .models_download_dir_input
            .read(cx)
            .text()
            .trim()
            .to_owned();
        let initial_path = (!initial.is_empty()).then(|| PathBuf::from(initial));
        spawn_pick_folder(
            rust_i18n::t!("toolchain.download_dir_label").into_owned(),
            initial_path,
            move |picked| {
                if let Some(dir) = picked {
                    *sink.lock() = Some(dir);
                }
            },
        );
    }

    pub(crate) fn save_models_download_dir(&mut self, cx: &mut Context<Self>) {
        let raw = self
            .models_download_dir_input
            .read(cx)
            .text()
            .trim()
            .to_owned();
        self.settings.models_download_dir = (!raw.is_empty()).then_some(raw.clone());
        self.persist_settings();
        let has_dl_dir = !raw.is_empty();
        let target = if has_dl_dir {
            PathBuf::from(raw)
        } else if let Some(mdir) = self
            .settings
            .models_dir
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            PathBuf::from(mdir)
        } else {
            basalt_platform::paths::models_dir().unwrap_or_else(|_| PathBuf::from("data/models"))
        };
        *self.hub_target_dir.lock() = target;
        self.hub_download_dir_configured
            .store(has_dl_dir, Ordering::Relaxed);
        self.settings_notice = Some(rust_i18n::t!("toolchain.download_dir_saved").into_owned());
        cx.notify();
    }

    pub(crate) fn toggle_download_source(
        &mut self,
        source: DownloadSourceKind,
        cx: &mut Context<Self>,
    ) {
        let mut list = self.settings.normalized_download_sources();
        if let Some(entry) = list.iter_mut().find(|e| e.source == source) {
            entry.enabled = !entry.enabled;
        }
        self.settings.download_sources.clone_from(&list);
        *self.hub_download_sources.lock() = list;
        self.persist_settings();
        cx.notify();
    }

    pub(crate) fn move_download_source(
        &mut self,
        dragged: DownloadSourceKind,
        target: DownloadSourceKind,
        cx: &mut Context<Self>,
    ) {
        if dragged == target {
            return;
        }
        let mut list = self.settings.normalized_download_sources();
        let Some(from_idx) = list.iter().position(|e| e.source == dragged) else {
            return;
        };
        let Some(to_idx) = list.iter().position(|e| e.source == target) else {
            return;
        };
        let item = list.remove(from_idx);
        list.insert(to_idx, item);
        self.settings.download_sources.clone_from(&list);
        *self.hub_download_sources.lock() = list;
        self.persist_settings();
        cx.notify();
    }

    pub(crate) fn step_download_source(
        &mut self,
        idx: usize,
        delta: isize,
        cx: &mut Context<Self>,
    ) {
        let mut list = self.settings.normalized_download_sources();
        let Some(next) = idx.checked_add_signed(delta) else {
            return;
        };
        if next >= list.len() {
            return;
        }
        list.swap(idx, next);
        self.settings.download_sources.clone_from(&list);
        *self.hub_download_sources.lock() = list;
        self.persist_settings();
        cx.notify();
    }

    pub(crate) fn save_basalt_exe_path(&mut self, cx: &mut Context<Self>) {
        let raw = self.exe_input.read(cx).text().trim().to_owned();
        self.settings.basalt_exe_path = (!raw.is_empty()).then_some(raw);
        self.persist_settings();
        self.python_env_probed_for = None;
        self.check_basalt_update(cx);
        self.settings_notice = Some(rust_i18n::t!("launcher.saved_notice").into_owned());
        cx.notify();
    }

    pub(crate) fn active_basalt_exe_path(&self, cx: &Context<Self>) -> Option<PathBuf> {
        let raw = self.exe_input.read(cx).text().trim().to_owned();
        if !raw.is_empty() {
            return Some(PathBuf::from(raw));
        }
        self.telemetry
            .lock()
            .discovered_exe
            .as_ref()
            .map(|b| b.executable.clone())
    }

    pub(crate) fn current_basalt_version(&self, cx: &Context<Self>) -> Option<String> {
        let exe = self.active_basalt_exe_path(cx);
        // The active executable path is authoritative after a versioned-sibling update;
        // telemetry may still report the previously discovered version.
        if let Some(version) = infer_local_version(exe.as_deref(), None) {
            return Some(version);
        }
        let probed = self
            .telemetry
            .lock()
            .discovered_exe
            .as_ref()
            .and_then(|b| b.version.clone());
        infer_local_version(None, probed.as_deref())
    }

    pub(crate) fn check_basalt_update(&mut self, cx: &mut Context<Self>) {
        if self.update_checking || self.update_installing {
            return;
        }
        self.update_checking = true;
        let current = self.current_basalt_version(cx);
        let opts = self.github_mirror_options();
        let sink = Arc::clone(&self.pending_update_check);
        basalt_platform::spawn_thread("basalt-update-check", move || {
            let res = check_latest_release(current.as_deref(), &opts);
            *sink.lock() = Some(res);
        });
        cx.notify();
    }

    pub(crate) fn install_basalt_update(&mut self, cx: &mut Context<Self>) {
        if self.update_installing {
            return;
        }
        let Some(Ok(check)) = &self.update_check else {
            return;
        };
        if !check.update_available {
            return;
        }
        let release = check.latest.clone();
        let exe = self.active_basalt_exe_path(cx);
        let fallback_dir =
            basalt_platform::paths::engines_dir().unwrap_or_else(|_| PathBuf::from("data/engines"));
        let layout = detect_update_layout(exe.as_deref(), &fallback_dir);
        let opts = self.github_mirror_options();

        // In-place overwrite replaces bin/ files, so stop a running engine first to release file locks.
        if matches!(layout, UpdateLayout::InPlaceOverwrite { .. })
            && !matches!(
                self.last_status,
                EngineStatus::Idle | EngineStatus::Failed { .. }
            )
        {
            self.stop_engine(cx);
        }

        self.update_installing = true;
        self.update_stage = Some("downloading".to_owned());
        self.update_notice = None;

        let stage_sink = Arc::clone(&self.pending_update_stage);
        let done_sink = Arc::clone(&self.pending_update_install);
        basalt_platform::spawn_thread("basalt-update-install", move || {
            let res = download_and_install_release(&release, &layout, &opts, |stage| {
                *stage_sink.lock() = Some(stage.to_owned());
            });
            *done_sink.lock() = Some(res);
        });
        cx.notify();
    }

    /// Checks GitHub Releases for a newer Basalt UI build (manual or daily automatic check).
    pub(crate) fn check_app_update(&mut self, cx: &mut Context<Self>, automatic: bool) {
        if self.app_update_checking || self.app_update_installing {
            return;
        }
        let now_ms = current_unix_ms();
        self.settings.app_update_last_check_unix_ms = now_ms;
        self.last_app_update_auto_attempt_ms = now_ms;
        self.persist_settings();
        self.app_update_checking = true;
        self.app_update_check_automatic = automatic;
        self.app_update_stage = None;
        self.app_update_notice = None;
        let current = APP_VERSION.to_owned();
        let opts = self.github_mirror_options();
        let sink = Arc::clone(&self.pending_app_update_check);
        basalt_platform::spawn_thread("basalt-app-update-check", move || {
            let res = check_app_update(&current, &opts);
            *sink.lock() = Some(res);
        });
        cx.notify();
    }

    /// Downloads, verifies, extracts, and stages the available Basalt UI update.
    pub(crate) fn install_app_update(&mut self, cx: &mut Context<Self>) {
        if self.app_update_installing || self.app_update_checking {
            return;
        }
        let Some(Ok(check)) = &self.app_update_check else {
            return;
        };
        if !check.update_available {
            return;
        }
        let release = check.latest.clone();
        let opts = self.github_mirror_options();
        let work_dir = basalt_platform::paths::data_dir()
            .unwrap_or_else(|_| PathBuf::from("data"))
            .join("updates");
        self.app_update_installing = true;
        self.app_update_stage = Some("downloading".to_owned());
        self.app_update_notice = None;
        let stage_sink = Arc::clone(&self.pending_app_update_stage);
        let done_sink = Arc::clone(&self.pending_app_update_ready);
        basalt_platform::spawn_thread("basalt-app-update-install", move || {
            let res = stage_app_update(&release, &opts, &work_dir, |stage| {
                *stage_sink.lock() = Some(stage.to_owned());
            });
            *done_sink.lock() = Some(res);
        });
        cx.notify();
    }

    pub(crate) fn report_app_update_failure(&mut self, message: String, cx: &mut Context<Self>) {
        self.app_update_notice = Some(message.clone());
        self.settings_notice = Some(message);
        cx.notify();
    }

    /// Replaces the running executable with `staged_exe` and relaunches into the new build.
    pub(crate) fn apply_staged_app_update(&mut self, staged_exe: PathBuf, cx: &mut Context<Self>) {
        let Some(current) = std::env::current_exe().ok() else {
            self.report_app_update_failure(
                rust_i18n::t!("settings.app_update_install_failed").into_owned(),
                cx,
            );
            return;
        };
        let target = resolve_app_update_target(&current);
        let Some(parent) = target.parent() else {
            self.report_app_update_failure(
                rust_i18n::t!("settings.app_update_install_failed").into_owned(),
                cx,
            );
            return;
        };
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let backup = parent.join(format!("basalt-ui.old.{stamp}.exe"));
        if let Err(err) = std::fs::rename(&target, &backup) {
            self.report_app_update_failure(
                format!(
                    "{}: {err}",
                    rust_i18n::t!("settings.app_update_install_failed")
                ),
                cx,
            );
            return;
        }
        if let Err(err) = std::fs::copy(&staged_exe, &target) {
            let _ = std::fs::rename(&backup, &target);
            self.report_app_update_failure(
                format!(
                    "{}: {err}",
                    rust_i18n::t!("settings.app_update_install_failed")
                ),
                cx,
            );
            return;
        }
        if let Some(staging_dir) = staged_exe.parent().and_then(std::path::Path::parent) {
            let _ = std::fs::remove_dir_all(staging_dir);
        }
        // Detach from the running engine (keeps model weights loaded), release the gateway
        // port, launch the freshly installed executable, and exit this UI process.
        self.handoff_exit.store(true, Ordering::Relaxed);
        self.force_quit_flag.store(true, Ordering::Relaxed);
        self.supervisor.detach();
        self.gateway = None;
        if let Err(err) = spawn_detached_exe(&target) {
            self.handoff_exit.store(false, Ordering::Relaxed);
            self.force_quit_flag.store(false, Ordering::Relaxed);
            let _ = std::fs::remove_file(&target);
            let _ = std::fs::rename(&backup, &target);
            self.report_app_update_failure(
                format!(
                    "{}: {err}",
                    rust_i18n::t!("settings.app_update_install_failed")
                ),
                cx,
            );
            return;
        }
        cx.quit();
    }

    pub(crate) fn set_app_auto_check(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.app_auto_check_updates = enabled;
        self.persist_settings();
        cx.notify();
    }

    pub(crate) fn set_app_auto_update(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.settings.app_auto_update = enabled;
        self.persist_settings();
        cx.notify();
    }

    /// Queries `/v1/models` on the local gateway off the UI thread to populate real model IDs
    /// for the Monitor Connect panel.
    pub(crate) fn refresh_gateway_models(&self) {
        let endpoint = self.settings.gateway_endpoint();
        let api_key = self.settings.enabled_api_keys().into_iter().next();
        let sink = Arc::clone(&self.pending_gateway_models);
        spawn_fetch_models(endpoint, api_key, move |res| {
            if let Ok(models) = res {
                let ids: Vec<String> = models.into_iter().map(|m| m.id).collect();
                *sink.lock() = Some(ids);
            }
        });
    }
}
