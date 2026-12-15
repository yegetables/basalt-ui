use std::path::PathBuf;

use gpui::Context;

use crate::config_editor::ConfigEditorPane;
use crate::{BasaltShell, PresetNaming, merge_preset_args};

impl BasaltShell {
    pub(crate) fn active_preset_args(&self) -> Option<String> {
        let model = self.selected_model.as_deref()?;
        let name = self.active_preset_name.as_deref()?;
        self.presets
            .find_preset(model, name)
            .map(|preset| preset.extra_args.clone())
    }

    pub(crate) fn persist_presets(&self) {
        if let Some(path) = &self.presets_path
            && let Err(err) = self.presets.save_to_path(path)
        {
            log::warn!("failed to save presets to {}: {err}", path.display());
        }
    }

    pub(crate) fn is_preset_dirty(&self, cx: &Context<Self>) -> bool {
        if self.selected_model.is_none() {
            return false;
        }
        let current = self.args_input.read(cx).text().trim();
        if self.preset_editing {
            let baseline = self.active_preset_args();
            current != baseline.as_deref().map_or("", str::trim)
        } else {
            !current.is_empty()
        }
    }

    pub(crate) fn apply_preset(&mut self, preset_name: Option<String>, cx: &mut Context<Self>) {
        let Some(model) = self.selected_model.clone() else {
            return;
        };
        self.preset_menu_open = false;
        self.preset_naming = None;
        self.preset_editing = false;
        self.confirm_delete_preset = None;

        match preset_name {
            None => {
                self.active_preset_name = None;
                self.active_config_path = None;
            }
            Some(name) => {
                if let Some(preset) = self.presets.find_preset(&model, &name) {
                    self.active_preset_name = Some(preset.name.clone());
                    self.active_config_path = preset.config_path.as_deref().map(PathBuf::from);
                }
            }
        }
        self.config_editor.update(cx, ConfigEditorPane::close);
        self.args_input.update(cx, |input, cx| {
            input.set_text(String::new(), cx);
        });
        cx.notify();
    }

    pub(crate) fn begin_edit_preset(&mut self, cx: &mut Context<Self>) {
        let Some(existing_args) = self.active_preset_args() else {
            return;
        };
        self.preset_menu_open = false;
        self.preset_naming = None;
        self.confirm_delete_preset = None;
        self.preset_editing = true;
        self.args_input.update(cx, |input, cx| {
            input.set_text(existing_args, cx);
        });
        cx.notify();
    }

    pub(crate) fn cancel_edit_preset(&mut self, cx: &mut Context<Self>) {
        self.preset_editing = false;
        self.args_input.update(cx, |input, cx| {
            input.set_text(String::new(), cx);
        });
        cx.notify();
    }

    pub(crate) fn update_active_preset(&mut self, cx: &mut Context<Self>) {
        let (Some(model), Some(active)) =
            (self.selected_model.clone(), self.active_preset_name.clone())
        else {
            return;
        };
        let manual = self.args_input.read(cx).text().trim().to_owned();
        let existing = self.active_preset_args();
        let merged = merge_preset_args(existing.as_deref(), &manual, self.preset_editing);

        let dest_cfg = self
            .effective_config_path()
            .or_else(|| self.build_preset_config_path(&active));
        let (final_extra, final_cfg) = if let Some(cfg_path) = dest_cfg {
            match self.materialize_hybrid_config(&cfg_path, &merged) {
                Ok(leftover) => (leftover, Some(cfg_path)),
                Err(err) => {
                    self.notice = Some(err);
                    cx.notify();
                    return;
                }
            }
        } else {
            (merged, None)
        };

        match self.presets.save_preset(&model, &active, &final_extra) {
            Ok(canonical) => {
                if let Some(cfg_path) = final_cfg {
                    let cfg_str = cfg_path.to_string_lossy().into_owned();
                    let _ = self
                        .presets
                        .set_preset_config_path(&model, &canonical, Some(&cfg_str));
                    self.active_config_path = Some(cfg_path.clone());
                    if self.config_editor.read(cx).is_open() {
                        let sel = self.selected_model.clone();
                        self.config_editor.update(cx, |editor, cx| {
                            editor.open_file(cfg_path, sel.as_deref(), cx);
                        });
                    }
                }
                self.active_preset_name = Some(canonical);
                self.preset_editing = false;
                self.args_input.update(cx, |input, cx| {
                    input.set_text(String::new(), cx);
                });
                self.persist_presets();
                self.notice = Some(rust_i18n::t!("preset.saved_notice").into_owned());
            }
            Err(err) => {
                self.notice = Some(err.to_string());
            }
        }
        cx.notify();
    }

    pub(crate) fn begin_new_preset(&mut self, cx: &mut Context<Self>) {
        if self.selected_model.is_none() {
            return;
        }
        self.preset_menu_open = false;
        self.confirm_delete_preset = None;
        self.preset_naming = Some(PresetNaming::New);
        self.preset_name_input.update(cx, |input, cx| {
            input.set_text(String::new(), cx);
        });
        cx.notify();
    }

    pub(crate) fn begin_rename_preset(&mut self, target: String, cx: &mut Context<Self>) {
        self.preset_menu_open = false;
        self.confirm_delete_preset = None;
        self.preset_naming = Some(PresetNaming::Rename {
            target: target.clone(),
        });
        self.preset_name_input.update(cx, |input, cx| {
            input.set_text(target, cx);
        });
        cx.notify();
    }

    pub(crate) fn cancel_preset_naming(&mut self, cx: &mut Context<Self>) {
        self.preset_naming = None;
        cx.notify();
    }

    pub(crate) fn submit_preset_naming(&mut self, cx: &mut Context<Self>) {
        let (Some(model), Some(mode)) = (self.selected_model.clone(), self.preset_naming.clone())
        else {
            return;
        };
        let raw_name = self.preset_name_input.read(cx).text().trim().to_owned();
        match mode {
            PresetNaming::New => {
                let manual = self.args_input.read(cx).text().trim().to_owned();
                let existing = self.active_preset_args();
                let merged = merge_preset_args(existing.as_deref(), &manual, self.preset_editing);
                let new_cfg_path = self.build_preset_config_path(&raw_name);
                let (final_extra, final_cfg) = if let Some(cfg_path) = new_cfg_path {
                    match self.materialize_hybrid_config(&cfg_path, &merged) {
                        Ok(leftover) => (leftover, Some(cfg_path)),
                        Err(err) => {
                            self.notice = Some(err);
                            cx.notify();
                            return;
                        }
                    }
                } else {
                    (merged, self.effective_config_path())
                };
                match self.presets.save_preset(&model, &raw_name, &final_extra) {
                    Ok(canonical) => {
                        if let Some(cfg) = final_cfg {
                            let cfg_str = cfg.to_string_lossy().into_owned();
                            let _ = self.presets.set_preset_config_path(
                                &model,
                                &canonical,
                                Some(&cfg_str),
                            );
                            self.active_config_path = Some(cfg);
                        }
                        if self.presets.default_preset_name(&model).is_none() {
                            let _ = self.presets.set_model_default(&model, Some(&canonical));
                        }
                        self.active_preset_name = Some(canonical);
                        self.preset_naming = None;
                        self.preset_editing = false;
                        self.args_input.update(cx, |input, cx| {
                            input.set_text(String::new(), cx);
                        });
                        self.persist_presets();
                        self.notice = Some(rust_i18n::t!("preset.saved_notice").into_owned());
                    }
                    Err(err) => {
                        self.notice = Some(err.to_string());
                    }
                }
            }
            PresetNaming::Rename { target } => {
                match self.presets.rename_preset(&model, &target, &raw_name) {
                    Ok(new_name) => {
                        if self
                            .active_preset_name
                            .as_deref()
                            .is_some_and(|active| active.eq_ignore_ascii_case(&target))
                        {
                            self.active_preset_name = Some(new_name);
                        }
                        self.preset_naming = None;
                        self.persist_presets();
                        self.notice = Some(rust_i18n::t!("preset.renamed_notice").into_owned());
                    }
                    Err(err) => {
                        self.notice = Some(err.to_string());
                    }
                }
            }
        }
        cx.notify();
    }

    pub(crate) fn duplicate_preset(&mut self, source_name: String, cx: &mut Context<Self>) {
        let Some(model) = self.selected_model.clone() else {
            return;
        };
        match self.presets.duplicate_preset(&model, &source_name) {
            Ok(new_name) => {
                // Give the duplicated preset its own independent copy of the config JSON so
                // editing the duplicate never mutates the original preset's config file.
                let source_cfg = self
                    .presets
                    .find_preset(&model, &new_name)
                    .and_then(|p| p.config_path.clone());
                if let Some(src_str) = source_cfg {
                    let src_path = PathBuf::from(&src_str);
                    if src_path.is_file()
                        && let Some(cloned_path) = self.build_preset_config_path(&new_name)
                    {
                        if let Some(parent) = cloned_path.parent() {
                            let _ = std::fs::create_dir_all(parent);
                        }
                        if std::fs::copy(&src_path, &cloned_path).is_ok() {
                            let cloned_str = cloned_path.to_string_lossy().into_owned();
                            let _ = self.presets.set_preset_config_path(
                                &model,
                                &new_name,
                                Some(&cloned_str),
                            );
                            self.active_config_path = Some(cloned_path);
                        }
                    }
                }
                self.active_preset_name = Some(new_name);
                self.preset_menu_open = false;
                self.preset_editing = false;
                self.confirm_delete_preset = None;
                self.args_input.update(cx, |input, cx| {
                    input.set_text(String::new(), cx);
                });
                self.persist_presets();
                self.notice = Some(rust_i18n::t!("preset.duplicated_notice").into_owned());
            }
            Err(err) => {
                self.notice = Some(err.to_string());
            }
        }
        cx.notify();
    }

    pub(crate) fn delete_preset_step(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(model) = self.selected_model.clone() else {
            return;
        };
        let confirmed = self
            .confirm_delete_preset
            .as_deref()
            .is_some_and(|pending| pending.eq_ignore_ascii_case(&name));
        if !confirmed {
            self.confirm_delete_preset = Some(name);
            cx.notify();
            return;
        }
        self.confirm_delete_preset = None;
        if self.presets.delete_preset(&model, &name) {
            if self
                .active_preset_name
                .as_deref()
                .is_some_and(|active| active.eq_ignore_ascii_case(&name))
            {
                self.active_preset_name = None;
                self.args_input.update(cx, |input, cx| {
                    input.set_text(String::new(), cx);
                });
            }
            self.persist_presets();
            self.notice = Some(rust_i18n::t!("preset.deleted_notice").into_owned());
        }
        cx.notify();
    }

    pub(crate) fn toggle_default_preset(&mut self, name: String, cx: &mut Context<Self>) {
        let Some(model) = self.selected_model.clone() else {
            return;
        };
        let is_currently_default = self
            .presets
            .default_preset_name(&model)
            .is_some_and(|current| current.eq_ignore_ascii_case(&name));
        let next = if is_currently_default {
            None
        } else {
            Some(name.as_str())
        };
        match self.presets.set_model_default(&model, next) {
            Ok(()) => {
                self.persist_presets();
                self.notice = Some(rust_i18n::t!("preset.default_updated_notice").into_owned());
            }
            Err(err) => {
                self.notice = Some(err.to_string());
            }
        }
        cx.notify();
    }
}
