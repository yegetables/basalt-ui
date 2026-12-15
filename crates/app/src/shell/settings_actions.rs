use std::net::IpAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use basalt_core::{ApiKeyEntry, Language, ThemeMode};
use basalt_engines::basalt::{LocalModel, discover_basalt_build, discover_local_models};
use basalt_gateway::{GatewayHandle, start_gateway_on_with_host};
use basalt_platform::net::{local_ipv4_addresses, preferred_display_host};
use basalt_ui::theme;
use gpui::{ClipboardItem, Context};

use crate::BasaltShell;

impl BasaltShell {
    /// Case-insensitive membership test against the persisted model library.
    pub(crate) fn is_in_library(&self, path: &std::path::Path) -> bool {
        let candidate = path.to_string_lossy();
        self.settings
            .library_models
            .iter()
            .any(|entry| entry.eq_ignore_ascii_case(&candidate))
    }

    /// Appends a scanned model to the persistent "Added Model Library".
    pub(crate) fn add_model_to_library(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.api_runtime.enqueue_index(vec![path.clone()]);
        if self.is_in_library(&path) {
            return;
        }
        self.settings
            .library_models
            .push(path.to_string_lossy().into_owned());
        self.persist_settings();
        cx.notify();
    }

    /// Adds every currently scanned model that is not already in the library.
    pub(crate) fn add_all_scanned_models(&mut self, cx: &mut Context<Self>) {
        let scanned = self.telemetry.lock().models.clone();
        self.api_runtime
            .enqueue_index(scanned.iter().map(|m| m.path.clone()).collect());
        let mut added = 0usize;
        for model in scanned {
            if !self.is_in_library(&model.path) {
                self.settings
                    .library_models
                    .push(model.path.to_string_lossy().into_owned());
                added += 1;
            }
        }
        if added > 0 {
            self.persist_settings();
        }
        cx.notify();
    }

    /// Drops a single entry from the persistent model library and prunes its API model
    /// state so the gateway stops exposing it.
    pub(crate) fn remove_model_from_library(&mut self, target: &str, cx: &mut Context<Self>) {
        self.settings
            .library_models
            .retain(|entry| !entry.eq_ignore_ascii_case(target));
        self.settings
            .pinned_models
            .retain(|entry| !entry.eq_ignore_ascii_case(target));
        if self
            .models_workspace_selected
            .as_deref()
            .is_some_and(|path| path.to_string_lossy().eq_ignore_ascii_case(target))
        {
            self.models_workspace_selected = None;
        }
        self.persist_settings();
        self.api_runtime
            .remove_library_model(std::path::Path::new(target));
        cx.notify();
    }

    /// Materializes the persisted library strings into renderable model entries.
    pub(crate) fn library_model_entries(&self) -> Vec<LocalModel> {
        self.settings
            .library_models
            .iter()
            .map(|entry| {
                let path = PathBuf::from(entry);
                let name = path
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .filter(|stem| !stem.trim().is_empty())
                    .unwrap_or_else(|| "unnamed".to_owned());
                let size_bytes = std::fs::metadata(&path).map_or(0, |meta| meta.len());
                LocalModel {
                    name,
                    path,
                    size_bytes,
                }
            })
            .collect()
    }

    pub(crate) fn rescan_models(&mut self, cx: &mut Context<Self>) {
        let models_dir_text = self.models_dir_input.read(cx).text().trim().to_owned();
        self.settings.models_dir = (!models_dir_text.is_empty()).then_some(models_dir_text.clone());
        self.persist_settings();

        // Keep the online hub's download target in sync with the configured models folder.
        let hub_target = if models_dir_text.is_empty() {
            basalt_platform::paths::models_dir().unwrap_or_else(|_| PathBuf::from("data/models"))
        } else {
            PathBuf::from(&models_dir_text)
        };
        *self.hub_target_dir.lock() = hub_target;

        let telemetry = Arc::clone(&self.telemetry);
        let explicit_exe = self.settings.basalt_exe_path.clone();
        let explicit_models_dir = self.settings.models_dir.clone();
        basalt_platform::spawn_thread("basalt-rescan", move || {
            let engines_dir = basalt_platform::paths::engines_dir().ok();
            let models_dir = explicit_models_dir
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from)
                .or_else(|| basalt_platform::paths::models_dir().ok());
            let discovered_exe = engines_dir
                .as_deref()
                .and_then(|dir| discover_basalt_build(dir, explicit_exe.as_deref()));
            let models = models_dir.as_deref().map_or_default(discover_local_models);
            let mut guard = telemetry.lock();
            guard.discovered_exe = discovered_exe;
            guard.models = models;
            guard.generation = guard.generation.wrapping_add(1);
        });
        cx.notify();
    }

    pub(crate) fn set_theme(&mut self, mode: ThemeMode, cx: &mut Context<Self>) {
        if self.settings.theme == mode {
            return;
        }
        self.settings.theme = mode;
        theme::set_theme_mode(mode);
        self.persist_settings();
        cx.notify();
    }

    pub(crate) fn set_language(&mut self, language: Language, cx: &mut Context<Self>) {
        if self.settings.language == language {
            return;
        }
        self.settings.language = language;
        rust_i18n::set_locale(language.as_locale());
        self.persist_settings();
        cx.notify();
    }

    /// Mirrors the Monitor request-table column selection into persisted settings.
    pub(crate) fn persist_monitor_columns(&mut self) {
        self.settings.monitor_visible_columns = self.monitor.col_visible.to_vec();
        self.persist_settings();
    }

    pub(crate) fn persist_settings(&self) {
        let Some(path) = self.settings_path.as_ref() else {
            return;
        };
        let path = path.clone();
        let settings = self.settings.clone();
        basalt_platform::spawn_thread("save-settings", move || {
            if let Err(err) = settings.save_to_path(&path) {
                log::warn!("failed to persist settings to {}: {err}", path.display());
            }
        });
    }

    /// Re-points the built-in chat pane at the current gateway endpoint + first enabled key.
    pub(crate) fn update_chat_pane(&mut self, cx: &mut Context<Self>) {
        let endpoint = self.settings.gateway_endpoint();
        let first_key = self.settings.enabled_api_keys().into_iter().next();
        self.chat_pane.update(cx, |pane, cx| {
            pane.set_endpoint_and_key(endpoint, first_key, cx);
        });
    }

    /// Returns the preferred user-facing gateway base URL (`192.168.x.x` in LAN `0.0.0.0` mode,
    /// `127.0.0.1` in local mode).
    pub(crate) fn preferred_display_endpoint(&self) -> String {
        let host = preferred_display_host(&self.settings.gateway_host, &self.local_ipv4s);
        format!("http://{host}:{}/v1", self.settings.gateway_port)
    }

    /// Fills the gateway bind-host field with one of the quick presets and applies immediately.
    pub(crate) fn set_gateway_host_preset(&mut self, host: &str, cx: &mut Context<Self>) {
        let host = host.to_owned();
        self.gateway_host_input
            .update(cx, |input, cx| input.set_text(host, cx));
        self.apply_gateway_settings(cx);
    }

    /// Validates the bind host/port fields, restarts the gateway, and re-points the chat pane.
    pub(crate) fn apply_gateway_settings(&mut self, cx: &mut Context<Self>) {
        let host = self.gateway_host_input.read(cx).text().trim().to_owned();
        let port_text = self.gateway_port_input.read(cx).text().trim().to_owned();

        let port = match port_text.parse::<u16>() {
            Ok(value) if value > 0 => value,
            _ => {
                self.settings_notice =
                    Some(rust_i18n::t!("settings.gateway_invalid_port").into_owned());
                cx.notify();
                return;
            }
        };

        let host_valid = host == "localhost" || IpAddr::from_str(&host).is_ok();
        if !host_valid {
            self.settings_notice =
                Some(rust_i18n::t!("settings.gateway_invalid_host").into_owned());
            cx.notify();
            return;
        }

        // Preserve the live upstream binding across the restart so a running engine keeps
        // receiving traffic on the new socket.
        let preserved_upstream = self.gateway.as_ref().and_then(GatewayHandle::upstream);
        if let Some(mut old) = self.gateway.take() {
            old.shutdown();
        }

        let model_host: Arc<dyn basalt_gateway::ModelHost> = Arc::new(self.api_runtime.clone());
        match start_gateway_on_with_host(
            &host,
            port,
            self.settings.enabled_api_keys(),
            Some(model_host),
        ) {
            Ok(gw) => {
                if let Some(target) = preserved_upstream {
                    gw.set_upstream(Some(target));
                }
                if let Ok(data_dir) = basalt_platform::paths::data_dir() {
                    gw.set_telemetry_log_path(data_dir.join("logs").join("gateway-requests.jsonl"));
                }
                self.gateway = Some(gw);
                self.settings.gateway_host = host;
                self.settings.gateway_port = port;
                self.local_ipv4s = local_ipv4_addresses();
                self.monitor.selected_url_idx = 0;
                self.gateway_host_input.update(cx, |input, cx| {
                    input.set_text(self.settings.gateway_host.clone(), cx);
                });
                self.gateway_port_input.update(cx, |input, cx| {
                    input.set_text(self.settings.gateway_port.to_string(), cx);
                });
                self.sync_gateway_metadata(cx);
                self.persist_settings();
                self.update_chat_pane(cx);
                let display_ep = self.preferred_display_endpoint();
                self.settings_notice = Some(format!(
                    "{} {display_ep}",
                    rust_i18n::t!("settings.gateway_applied"),
                ));
            }
            Err(err) => {
                self.settings_notice = Some(err.to_string());
            }
        }
        cx.notify();
    }

    /// Pushes the enabled API keys into the live gateway and refreshes the chat pane.
    pub(crate) fn sync_gateway_keys(&mut self, cx: &mut Context<Self>) {
        self.sync_gateway_metadata(cx);
        self.update_chat_pane(cx);
        self.persist_settings();
        cx.notify();
    }

    /// Creates a named API key, copies it to the clipboard, and applies it immediately.
    pub(crate) fn create_api_key(&mut self, cx: &mut Context<Self>) {
        let name = self.api_key_name_input.read(cx).text().trim().to_owned();
        self.api_key_name_input
            .update(cx, |input, cx| input.set_text(String::new(), cx));

        let entry = ApiKeyEntry::generate(name);
        let new_key = entry.key.clone();
        self.settings.gateway_api_keys.push(entry);
        cx.write_to_clipboard(ClipboardItem::new_string(new_key));
        self.settings_notice = Some(rust_i18n::t!("settings.apikey_copied").into_owned());
        self.sync_gateway_keys(cx);
    }

    /// Flips the enabled flag of a named API key.
    pub(crate) fn toggle_api_key(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(entry) = self
            .settings
            .gateway_api_keys
            .iter_mut()
            .find(|candidate| candidate.id == id)
        {
            entry.enabled = !entry.enabled;
        }
        self.sync_gateway_keys(cx);
    }

    /// Removes a named API key from the persisted settings and the live gateway.
    pub(crate) fn delete_api_key(&mut self, id: &str, cx: &mut Context<Self>) {
        self.settings
            .gateway_api_keys
            .retain(|entry| entry.id != id);
        self.sync_gateway_keys(cx);
    }

    /// Copies a raw API key to the clipboard.
    pub(crate) fn copy_api_key(&mut self, key: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(key));
        self.settings_notice = Some(rust_i18n::t!("settings.apikey_copied").into_owned());
        cx.notify();
    }
}
