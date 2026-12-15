use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use basalt_engines::basalt_config::{EditableBasaltConfig, join_cli_tokens};
use basalt_platform::dialog::{spawn_pick_config_file, spawn_pick_folder, spawn_pick_model_file};
use basalt_platform::job::{resolve_relaunch_exe, spawn_detached_exe};
use gpui::Context;

use crate::config_editor::ConfigEditorPane;
use crate::config_studio::{ConfigStudio, PresetSummary, StudioContext};
use crate::{BasaltShell, Page};

impl BasaltShell {
    pub(crate) fn stop_engine(&mut self, cx: &mut Context<Self>) {
        self.supervisor.stop();
        self.api_runtime.note_stopped();
        self.last_status = self.supervisor.status();
        self.notice = None;
        cx.notify();
    }

    /// Detaches from the running engine (keeping model weights loaded), releases the local
    /// gateway port, launches the fresh `basalt-ui.exe` sibling, and exits this UI process.
    pub(crate) fn seamless_restart_ui(&mut self, cx: &mut Context<Self>) {
        let Some(target_exe) = resolve_relaunch_exe() else {
            self.notice = Some(rust_i18n::t!("workbench.seamless_restart_failed").into_owned());
            cx.notify();
            return;
        };
        self.handoff_exit.store(true, Ordering::Relaxed);
        self.force_quit_flag.store(true, Ordering::Relaxed);
        self.supervisor.detach();
        self.gateway = None;

        if let Err(err) = spawn_detached_exe(&target_exe) {
            self.handoff_exit.store(false, Ordering::Relaxed);
            self.notice = Some(format!(
                "{}: {err}",
                rust_i18n::t!("workbench.seamless_restart_failed")
            ));
            cx.notify();
            return;
        }
        cx.quit();
    }

    pub(crate) fn pick_exe_folder(&self, cx: &mut Context<Self>) {
        let current = self.exe_input.read(cx).text().trim().to_owned();
        let initial_dir = if current.is_empty() {
            basalt_platform::paths::engines_dir().ok()
        } else {
            let path = PathBuf::from(current);
            if path.is_dir() {
                Some(path)
            } else {
                path.parent().map(std::path::Path::to_path_buf)
            }
        };
        let sink = Arc::clone(&self.pending_exe_folder);
        let title = rust_i18n::t!("launcher.pick_folder").into_owned();
        spawn_pick_folder(title, initial_dir, move |picked| {
            if let Some(dir) = picked {
                *sink.lock() = Some(dir);
            }
        });
    }

    pub(crate) fn pick_models_folder(&self, cx: &mut Context<Self>) {
        let current = self.models_dir_input.read(cx).text().trim().to_owned();
        let initial_dir = if current.is_empty() {
            basalt_platform::paths::models_dir().ok()
        } else {
            let path = PathBuf::from(current);
            path.is_dir().then_some(path)
        };
        let sink = Arc::clone(&self.pending_models_folder);
        let title = rust_i18n::t!("models.pick_folder").into_owned();
        spawn_pick_folder(title, initial_dir, move |picked| {
            if let Some(dir) = picked {
                *sink.lock() = Some(dir);
            }
        });
    }

    pub(crate) fn pick_import_model(&self, cx: &mut Context<Self>) {
        let current = self.models_dir_input.read(cx).text().trim().to_owned();
        let initial_dir = if current.is_empty() {
            basalt_platform::paths::models_dir().ok()
        } else {
            let path = PathBuf::from(current);
            if path.is_dir() {
                Some(path)
            } else {
                path.parent().map(std::path::Path::to_path_buf)
            }
        };
        let sink = Arc::clone(&self.pending_import_model);
        let title = rust_i18n::t!("models.import_action").into_owned();
        spawn_pick_model_file(title, initial_dir, move |picked| {
            if let Some(p) = picked {
                *sink.lock() = Some(p);
            }
        });
        cx.notify();
    }

    pub(crate) fn select_model_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.selected_model = Some(path.clone());
        self.selected_model_group = path.parent().map(|p| p.to_string_lossy().into_owned());
        self.preset_menu_open = false;
        self.preset_naming = None;
        self.preset_editing = false;
        self.confirm_delete_preset = None;

        self.active_preset_name = self.presets.default_preset_name(&path).map(str::to_owned);
        self.active_config_path = self.effective_config_path();
        self.config_editor.update(cx, ConfigEditorPane::close);
        // Keep the manual extra-args box clean; the selected preset is reflected directly in
        // the auto-filled default launch command strip above.
        self.args_input.update(cx, |input, cx| {
            input.set_text(String::new(), cx);
        });

        self.notice = Some(rust_i18n::t!("models.selected_notice").into_owned());
        self.sync_config_studio_context(cx);
        cx.notify();
    }

    /// Pushes a read-only snapshot of model/preset/hardware facts into the Config Studio
    /// so it can render its scope, chain card, and VRAM estimate without reaching back
    /// into the shell.
    pub(crate) fn sync_config_studio_context(&mut self, cx: &mut Context<Self>) {
        let library = self.library_model_entries();
        let model = self
            .selected_model
            .clone()
            .or_else(|| library.first().map(|m| m.path.clone()));
        let (model_name, model_size_bytes) = model.as_deref().map_or_else(
            || (String::new(), 0u64),
            |path| {
                library.iter().find(|m| m.path == path).map_or_else(
                    || {
                        (
                            path.file_name()
                                .map_or_default(|n| n.to_string_lossy().into_owned()),
                            0u64,
                        )
                    },
                    |m| (m.name.clone(), m.size_bytes),
                )
            },
        );
        let presets = model.as_deref().map(|model| {
            let list = self.presets.presets_for_model(model);
            let default = self.presets.default_preset(model);
            PresetSummary {
                count: list.len(),
                names: list.iter().map(|p| p.name.clone()).collect(),
                default_name: default.map(|p| p.name.clone()),
                default_config_path: default
                    .and_then(|p| p.config_path.as_deref().map(PathBuf::from)),
            }
        });
        let hardware = self.telemetry.lock().clone();
        let hw = &hardware.hardware;
        let context = StudioContext {
            page_active: self.page == Page::Config,
            model_path: model,
            model_name,
            model_size_bytes,
            presets: presets.unwrap_or_default(),
            effective_config_path: self.effective_config_path(),
            configs_dir: basalt_platform::paths::configs_dir().ok(),
            free_vram_mib: hw.gpus.first().map_or(0, |g| g.free_vram_mib),
            available_ram_mib: hw.available_ram_mib,
        };
        let engine_exe = self.active_basalt_exe_path(cx);
        self.config_studio.update(cx, |studio, cx| {
            studio.set_context(context, cx);
            studio.set_gpu_plan_exe(engine_exe, cx);
        });
    }

    /// Opens the Config Studio, optionally scoping it to `model_path` and starting the
    /// new-config modal. Used by the Models workspace inspector to jump into config editing.
    pub(crate) fn open_config_studio(
        &mut self,
        model_path: Option<PathBuf>,
        new_config: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(path) = model_path {
            self.select_model_path(path, cx);
        }
        self.page = Page::Config;
        self.sync_config_studio_context(cx);
        if new_config {
            self.config_studio
                .update(cx, ConfigStudio::begin_new_config);
        }
        cx.notify();
    }

    pub(crate) fn effective_config_path(&self) -> Option<PathBuf> {
        if let (Some(model), Some(name)) = (
            self.selected_model.as_deref(),
            self.active_preset_name.as_deref(),
        ) && let Some(preset) = self.presets.find_preset(model, name)
            && let Some(cfg) = preset.config_path.as_deref()
        {
            return Some(PathBuf::from(cfg));
        }
        self.active_config_path.clone()
    }

    pub(crate) fn pick_config_file(&self) {
        let initial_dir = self
            .effective_config_path()
            .and_then(|p| p.parent().map(std::path::Path::to_path_buf))
            .or_else(|| basalt_platform::paths::configs_dir().ok());
        let sink = Arc::clone(&self.pending_config_file);
        let title = rust_i18n::t!("preset.pick_config").into_owned();
        spawn_pick_config_file(title, initial_dir, move |picked| {
            if let Some(file) = picked {
                *sink.lock() = Some(file);
            }
        });
    }

    pub(crate) fn bind_config_path(&mut self, cfg_path: Option<PathBuf>, cx: &mut Context<Self>) {
        self.active_config_path.clone_from(&cfg_path);
        if let (Some(model), Some(preset_name)) =
            (self.selected_model.clone(), self.active_preset_name.clone())
        {
            let as_str = cfg_path
                .as_deref()
                .map(|p| p.to_string_lossy().into_owned());
            let _ = self
                .presets
                .set_preset_config_path(&model, &preset_name, as_str.as_deref());
            self.persist_presets();
        }
        if let Some(path) = cfg_path {
            self.notice = Some(format!(
                "{}: {}",
                rust_i18n::t!("preset.config_bound_notice"),
                path.display()
            ));
        } else {
            self.config_editor.update(cx, ConfigEditorPane::close);
        }
        cx.notify();
    }

    pub(crate) fn build_preset_config_path(&self, name: &str) -> Option<PathBuf> {
        let configs_dir = basalt_platform::paths::configs_dir().ok()?;
        let sanitize = |raw: &str| -> String {
            raw.chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect()
        };
        let parent_tag = self
            .selected_model
            .as_deref()
            .and_then(|p| p.parent())
            .and_then(|p| p.file_name())
            .and_then(std::ffi::OsStr::to_str)
            .map(sanitize)
            .filter(|s| !s.is_empty());
        let stem = sanitize(name);
        let stem = if stem.is_empty() {
            "basalt".to_owned()
        } else {
            stem
        };
        let file_name = match parent_tag {
            Some(dir) => format!("{dir}__{stem}.config.json"),
            None => format!("{stem}.config.json"),
        };
        Some(configs_dir.join(file_name))
    }

    /// Merges the current config (if any) + manual CLI overrides into a standalone Basalt v2 JSON
    /// config at `dest_path`, returning any CLI-only flags that could not be stored in JSON.
    pub(crate) fn materialize_hybrid_config(
        &self,
        dest_path: &std::path::Path,
        cli_args: &str,
    ) -> Result<String, String> {
        let mut cfg = match self.effective_config_path() {
            Some(src) if src.is_file() => EditableBasaltConfig::load_from_path(&src)?,
            _ => EditableBasaltConfig::default_for_model(self.selected_model.as_deref()),
        };
        if let Some(model) = self.selected_model.as_deref() {
            cfg.set_model_path(model);
        }
        let remaining = cfg.merge_cli_args(cli_args)?;
        cfg.save_to_path(dest_path)?;
        Ok(join_cli_tokens(&remaining))
    }

    pub(crate) fn create_and_edit_config(&mut self, cx: &mut Context<Self>) {
        let stem = self
            .active_preset_name
            .as_deref()
            .or_else(|| {
                self.selected_model
                    .as_deref()
                    .and_then(|p| p.file_stem())
                    .and_then(std::ffi::OsStr::to_str)
            })
            .unwrap_or("basalt")
            .to_owned();
        let Some(file_path) = self.build_preset_config_path(&stem) else {
            return;
        };
        self.bind_config_path(Some(file_path.clone()), cx);
        let selected_model = self.selected_model.clone();
        self.config_editor.update(cx, |editor, cx| {
            editor.open_file(file_path, selected_model.as_deref(), cx);
        });
        cx.notify();
    }

    pub(crate) fn toggle_config_editor(&mut self, cx: &mut Context<Self>) {
        let is_open = self.config_editor.read(cx).is_open();
        if is_open {
            self.config_editor.update(cx, ConfigEditorPane::close);
        } else if let Some(path) = self.effective_config_path() {
            let selected_model = self.selected_model.clone();
            self.config_editor.update(cx, |editor, cx| {
                editor.open_file(path, selected_model.as_deref(), cx);
            });
        }
        cx.notify();
    }
}
