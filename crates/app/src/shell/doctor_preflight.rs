//! Non-blocking `basalt doctor --json` preflight gate for manual engine launches.
//!
//! Reports are produced on a background thread, tagged with a generation counter so stale
//! results can never overwrite a newer request, and surfaced as a dismiss-free banner in the
//! workbench. Unsupported or failed doctor invocations fail open to the legacy launch flow.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use basalt_engines::contract::LaunchSpec;
use basalt_engines::doctor::{
    DoctorCheck, DoctorCheckStatus, DoctorError, DoctorOutcome, DoctorReport, DoctorRequest,
    run_doctor,
};
use basalt_ui::components::{Button, ButtonSize, ButtonVariant};
use basalt_ui::theme;
use gpui::{Context, ParentElement, Styled, div};

use crate::BasaltShell;

/// Upper bound for one doctor invocation before falling back to the legacy launch flow.
const DOCTOR_TIMEOUT: Duration = Duration::from_secs(10);

/// Stable identity of a doctor request keyed by the inputs that affect the report.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DoctorRequestKey {
    pub(crate) exe: PathBuf,
    pub(crate) config: Option<PathBuf>,
    pub(crate) model: Option<PathBuf>,
    pub(crate) models_dir: Option<PathBuf>,
    pub(crate) port: Option<u16>,
}

impl DoctorRequestKey {
    pub(crate) fn from_request(request: &DoctorRequest) -> Self {
        Self {
            exe: request.exe.clone(),
            config: request.config.clone(),
            model: request.model.clone(),
            models_dir: request.models_dir.clone(),
            port: request.port,
        }
    }
}

/// Classified result of one doctor invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DoctorPreflightState {
    /// No failures and no warnings; hides the banner.
    Passed(DoctorReport),
    /// No failures but at least one warning; launch is allowed and a warning banner is shown.
    Warned(DoctorReport),
    /// One or more failed checks; engine launch is blocked until the checks pass.
    Failed(DoctorReport),
    /// The engine predates `doctor --json`; fail open to the legacy launch flow.
    Unsupported,
    /// Spawn, timeout, or JSON error; fail open to the legacy launch flow.
    Error(String),
}

impl DoctorPreflightState {
    pub(crate) fn classify(outcome: Result<DoctorOutcome, DoctorError>) -> Self {
        match outcome {
            Ok(DoctorOutcome::Report(report)) => {
                let report = *report;
                if !report.is_ok() {
                    Self::Failed(report)
                } else if report.warnings().is_empty() {
                    Self::Passed(report)
                } else {
                    Self::Warned(report)
                }
            }
            Ok(DoctorOutcome::Unsupported(info)) => {
                log::warn!(
                    "basalt doctor --json unsupported (exit {:?}); falling back to legacy launch: stderr={} stdout={}",
                    info.exit_code,
                    info.stderr.trim(),
                    info.stdout.trim()
                );
                Self::Unsupported
            }
            Err(err) => {
                log::warn!("basalt doctor preflight failed open: {err}");
                Self::Error(err.to_string())
            }
        }
    }

    pub(crate) fn allows_launch(&self) -> bool {
        !matches!(self, Self::Failed(_))
    }

    pub(crate) fn report(&self) -> Option<&DoctorReport> {
        match self {
            Self::Passed(report) | Self::Warned(report) | Self::Failed(report) => Some(report),
            Self::Unsupported | Self::Error(_) => None,
        }
    }
}

/// A doctor result waiting to be consumed by the polling loop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DoctorPreflightResult {
    pub(crate) generation: u64,
    pub(crate) key: DoctorRequestKey,
    pub(crate) state: DoctorPreflightState,
}

/// Stores `incoming` unless a newer-generation result already occupies the slot.
pub(crate) fn store_doctor_result(
    slot: &mut Option<DoctorPreflightResult>,
    incoming: DoctorPreflightResult,
) -> bool {
    if slot
        .as_ref()
        .is_some_and(|existing| existing.generation > incoming.generation)
    {
        return false;
    }
    *slot = Some(incoming);
    true
}

/// Accepts a result only when it belongs to the latest request generation.
pub(crate) fn accept_doctor_result(
    current_generation: u64,
    result: DoctorPreflightResult,
) -> Option<DoctorPreflightResult> {
    (result.generation == current_generation).then_some(result)
}

/// Launch payload parked while doctor preflight runs.
pub(crate) struct PendingEngineLaunch {
    pub(crate) spec: LaunchSpec,
    pub(crate) label: String,
    pub(crate) manual_model_path: Option<PathBuf>,
    pub(crate) api_hash: Option<String>,
}

/// Builds a doctor request from launch-relevant shell inputs.
pub(crate) fn build_doctor_request(
    exe: PathBuf,
    config: Option<PathBuf>,
    model: Option<PathBuf>,
    models_dir: Option<PathBuf>,
    internal_port: u16,
) -> DoctorRequest {
    let models_dir = models_dir.filter(|path| !path.as_os_str().is_empty());
    DoctorRequest {
        exe,
        config,
        model,
        models_dir,
        port: Some(internal_port),
    }
}

/// Returns whether `report` contains a failed check with the given id.
pub(crate) fn report_has_failed_check(report: &DoctorReport, id: &str) -> bool {
    report
        .check(id)
        .is_some_and(|check| check.status == DoctorCheckStatus::Fail)
}

/// Preserves doctor's verbatim check messages, one per failed check.
#[cfg(test)]
pub(crate) fn failed_check_lines(report: &DoctorReport) -> Vec<String> {
    report
        .failed_checks()
        .into_iter()
        .map(|check| format!("{}: {}", check.id, check.message))
        .collect()
}

/// Preserves doctor's verbatim check messages, one per warning check.
#[cfg(test)]
pub(crate) fn warning_check_lines(report: &DoctorReport) -> Vec<String> {
    report
        .warnings()
        .into_iter()
        .map(|check| format!("{}: {}", check.id, check.message))
        .collect()
}

/// Localized title and repair guidance for a doctor check id.
pub(crate) fn check_guidance(id: &str) -> Option<String> {
    match id {
        "driver" => Some(rust_i18n::t!("doctor.check_driver_hint").into_owned()),
        "gpu" => Some(rust_i18n::t!("doctor.check_gpu_hint").into_owned()),
        "cublas" => Some(rust_i18n::t!("doctor.check_cublas_hint").into_owned()),
        "ram" => Some(rust_i18n::t!("doctor.check_ram_hint").into_owned()),
        "python" => Some(rust_i18n::t!("doctor.check_python_hint").into_owned()),
        "config" => Some(rust_i18n::t!("doctor.check_config_hint").into_owned()),
        "model" => Some(rust_i18n::t!("doctor.check_model_hint").into_owned()),
        "port" => Some(rust_i18n::t!("doctor.check_port_hint").into_owned()),
        "web_port" => Some(rust_i18n::t!("doctor.check_web_port_hint").into_owned()),
        "disk" => Some(rust_i18n::t!("doctor.check_disk_hint").into_owned()),
        "arguments" => Some(rust_i18n::t!("doctor.check_arguments_hint").into_owned()),
        _ => None,
    }
}

fn check_lines_with_guidance<'a>(checks: impl Iterator<Item = &'a DoctorCheck>) -> Vec<String> {
    let mut lines = Vec::new();
    for check in checks {
        if let Some(guidance) = check_guidance(&check.id) {
            lines.push(guidance);
        }
        lines.push(format!("{}: {}", check.id, check.message));
    }
    lines
}

/// Localized failure guidance followed by doctor's verbatim messages.
pub(crate) fn failed_banner_lines(report: &DoctorReport) -> Vec<String> {
    check_lines_with_guidance(report.failed_checks().into_iter())
}

/// Localized warning guidance followed by doctor's verbatim messages.
pub(crate) fn warning_banner_lines(report: &DoctorReport) -> Vec<String> {
    check_lines_with_guidance(report.warnings().into_iter())
}

impl BasaltShell {
    /// Builds a doctor request from the current executable, config, model, and models folder.
    pub(crate) fn current_doctor_request(&self, cx: &Context<Self>) -> Option<DoctorRequest> {
        let exe = PathBuf::from(self.effective_basalt_exe_path(cx)?);
        if exe.as_os_str().is_empty() {
            return None;
        }
        let models_dir = self
            .settings
            .models_dir
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(PathBuf::from);
        Some(build_doctor_request(
            exe,
            self.effective_config_path(),
            self.selected_model.clone(),
            models_dir,
            self.settings.gateway_port.saturating_add(1),
        ))
    }

    /// Spawns a background doctor probe for the current shell inputs.
    pub(crate) fn request_doctor_preflight(&mut self, cx: &mut Context<Self>) {
        let Some(request) = self.current_doctor_request(cx) else {
            self.doctor_generation = self.doctor_generation.wrapping_add(1);
            self.doctor_checking = false;
            self.doctor_target = None;
            self.doctor_state = None;
            cx.notify();
            return;
        };
        self.doctor_generation = self.doctor_generation.wrapping_add(1);
        let generation = self.doctor_generation;
        let key = DoctorRequestKey::from_request(&request);
        self.doctor_target = Some(key.clone());
        self.doctor_checking = true;
        let sink = Arc::clone(&self.pending_doctor_result);
        basalt_platform::spawn_thread("basalt-doctor-preflight", move || {
            let state = DoctorPreflightState::classify(run_doctor(&request, DOCTOR_TIMEOUT));
            let result = DoctorPreflightResult {
                generation,
                key,
                state,
            };
            let mut slot = sink.lock();
            store_doctor_result(&mut slot, result);
        });
        cx.notify();
    }

    /// Re-runs doctor preflight from the UI recheck button.
    pub(crate) fn recheck_doctor_preflight(&mut self, cx: &mut Context<Self>) {
        self.request_doctor_preflight(cx);
    }

    /// Starts a probe once when the current launch target has no fresh report.
    pub(crate) fn auto_probe_doctor_preflight(&mut self, cx: &mut Context<Self>) -> bool {
        if self.doctor_checking {
            return false;
        }
        let Some(request) = self.current_doctor_request(cx) else {
            return false;
        };
        let key = DoctorRequestKey::from_request(&request);
        if self.doctor_state.is_some() && self.doctor_target.as_ref() == Some(&key) {
            return false;
        }
        self.request_doctor_preflight(cx);
        true
    }

    /// Drains the pending doctor result in the polling loop and resumes gated launches.
    pub(crate) fn poll_doctor_preflight(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(result) = self.pending_doctor_result.lock().take() else {
            return false;
        };
        let Some(accepted) = accept_doctor_result(self.doctor_generation, result) else {
            return false;
        };
        self.doctor_checking = false;
        self.doctor_target = Some(accepted.key.clone());
        self.doctor_state = Some(accepted.state);
        if let Some(launch) = self.pending_engine_launch.take() {
            let current_key = self
                .current_doctor_request(cx)
                .map(|request| DoctorRequestKey::from_request(&request));
            if current_key.as_ref() != Some(&accepted.key) {
                // The launch inputs changed while doctor ran; drop the stale launch and probe
                // again for the new target instead of starting with mismatched settings.
                self.request_doctor_preflight(cx);
                return true;
            }
            if self
                .doctor_state
                .as_ref()
                .is_some_and(DoctorPreflightState::allows_launch)
            {
                self.finish_engine_launch(launch, cx);
            } else {
                self.notice = Some(self.doctor_failure_notice());
            }
        }
        cx.notify();
        true
    }

    /// Gates a prepared engine launch on doctor preflight before calling the supervisor.
    pub(crate) fn begin_engine_launch(
        &mut self,
        launch: PendingEngineLaunch,
        cx: &mut Context<Self>,
    ) {
        if self.pending_engine_launch.is_some() {
            log::debug!("engine launch already pending doctor preflight; ignoring duplicate start");
            return;
        }
        let Some(request) = self.current_doctor_request(cx) else {
            self.finish_engine_launch(launch, cx);
            return;
        };
        let key = DoctorRequestKey::from_request(&request);
        if self.doctor_checking && self.doctor_target.as_ref() == Some(&key) {
            self.pending_engine_launch = Some(launch);
            cx.notify();
            return;
        }
        if !self.doctor_checking
            && self.doctor_target.as_ref() == Some(&key)
            && let Some(state) = self.doctor_state.as_ref()
        {
            if state.allows_launch() {
                self.finish_engine_launch(launch, cx);
            } else {
                self.notice = Some(self.doctor_failure_notice());
                cx.notify();
            }
            return;
        }
        self.pending_engine_launch = Some(launch);
        self.request_doctor_preflight(cx);
    }

    /// Runs the original supervisor start sequence once preflight allows it.
    pub(crate) fn finish_engine_launch(
        &mut self,
        launch: PendingEngineLaunch,
        cx: &mut Context<Self>,
    ) {
        self.api_runtime.note_manual_start(
            &launch.label,
            launch.manual_model_path.as_deref(),
            launch.api_hash,
        );
        if let Err(err) = self.supervisor.start(launch.label, &launch.spec) {
            self.api_runtime.note_manual_start_failed();
            self.notice = Some(err.to_string());
        } else {
            self.notice = None;
            self.sync_gateway_metadata(cx);
        }
        self.last_status = self.supervisor.status();
        cx.notify();
    }

    fn doctor_failure_notice(&self) -> String {
        let mut lines = vec![rust_i18n::t!("doctor.fail_notice").into_owned()];
        if let Some(state) = &self.doctor_state
            && let Some(report) = state.report()
        {
            lines.extend(failed_banner_lines(report));
        }
        lines.join("\n")
    }

    /// Renders the preflight status/warning/failure banner for the workbench.
    #[expect(
        clippy::too_many_lines,
        reason = "renders checking, warning, and failure banner variants with actions"
    )]
    pub(crate) fn render_doctor_banner(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        if self.doctor_checking {
            let recheck = Button::new(
                "btn-doctor-recheck",
                rust_i18n::t!("doctor.recheck_action").into_owned(),
            )
            .variant(ButtonVariant::Standard)
            .size(ButtonSize::Small)
            .disabled(true)
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.recheck_doctor_preflight(cx);
            }));
            return Some(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(theme::s_8())
                    .px(theme::s_12())
                    .py(theme::s_8())
                    .bg(theme::card())
                    .border(theme::border_1())
                    .border_color(theme::line())
                    .rounded(theme::r_8())
                    .child(
                        theme::type_detail(div())
                            .text_color(theme::text_muted())
                            .child(rust_i18n::t!("doctor.checking").into_owned()),
                    )
                    .child(recheck),
            );
        }

        let state = self.doctor_state.as_ref()?;
        let (title, lines, title_color, border_color, mut actions) = match state {
            DoctorPreflightState::Passed(_)
            | DoctorPreflightState::Unsupported
            | DoctorPreflightState::Error(_) => return None,
            DoctorPreflightState::Warned(report) => (
                rust_i18n::t!("doctor.warn_title").into_owned(),
                warning_banner_lines(report),
                theme::signal(),
                theme::signal_line(),
                div().flex().flex_row().items_center().gap(theme::s_6()),
            ),
            DoctorPreflightState::Failed(report) => {
                let mut actions = div().flex().flex_row().items_center().gap(theme::s_6());
                if report_has_failed_check(report, "cublas") {
                    actions = actions.child(
                        Button::new(
                            "btn-doctor-open-cuda",
                            rust_i18n::t!("doctor.open_cuda_action").into_owned(),
                        )
                        .variant(ButtonVariant::Primary)
                        .size(ButtonSize::Small)
                        .on_click(cx.listener(
                            |_this, _event, _window, _cx| {
                                basalt_platform::dialog::open_url_in_browser(
                                    "https://developer.nvidia.com/cuda-downloads",
                                );
                            },
                        )),
                    );
                }
                if report_has_failed_check(report, "python") {
                    actions = actions.child(
                        Button::new(
                            "btn-doctor-install-python",
                            rust_i18n::t!("doctor.install_python_action").into_owned(),
                        )
                        .variant(ButtonVariant::Standard)
                        .size(ButtonSize::Small)
                        .disabled(self.python_install_running)
                        .on_click(cx.listener(
                            |this, _event, _window, cx| {
                                this.trigger_install_python_deps(cx);
                            },
                        )),
                    );
                }
                (
                    rust_i18n::t!("doctor.fail_title").into_owned(),
                    failed_banner_lines(report),
                    theme::danger(),
                    theme::danger(),
                    actions,
                )
            }
        };
        actions = actions.child(
            Button::new(
                "btn-doctor-recheck",
                rust_i18n::t!("doctor.recheck_action").into_owned(),
            )
            .variant(ButtonVariant::Standard)
            .size(ButtonSize::Small)
            .on_click(cx.listener(|this, _event, _window, cx| {
                this.recheck_doctor_preflight(cx);
            })),
        );

        let mut banner = div()
            .flex()
            .flex_col()
            .gap(theme::s_6())
            .px(theme::s_12())
            .py(theme::s_8())
            .bg(theme::card())
            .border(theme::border_1())
            .border_color(border_color)
            .rounded(theme::r_8())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(theme::s_8())
                    .child(
                        theme::type_detail(div())
                            .text_color(title_color)
                            .child(title),
                    )
                    .child(actions),
            );
        for line in lines {
            banner = banner.child(theme::type_mono(div()).whitespace_normal().child(line));
        }
        Some(banner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use basalt_engines::doctor::{DoctorCheck, UnsupportedDoctor};

    fn report(json: &str) -> DoctorReport {
        serde_json::from_str(json).expect("valid doctor report fixture")
    }

    fn ok_report() -> DoctorReport {
        report(
            r#"{
                "schema": 1,
                "ok": true,
                "python": {"version": "3.12.10", "executable": "python.exe"},
                "driver": {"name": "621.40", "cuda": "13.5"},
                "gpus": [],
                "cuda": {"cublas": {"found": true, "path": "cublas64_13.dll", "version": "13.6.0"}},
                "ram": {"total_mib": 32556, "available_mib": 22334},
                "disk": null,
                "checks": [
                    {"id": "driver", "status": "ok", "message": "the NVIDIA driver 621.40 (CUDA 13.5)"},
                    {"id": "cublas", "status": "ok", "message": "cuBLAS 13.6.0"},
                    {"id": "python", "status": "ok", "message": "Python 3.12.10"}
                ]
            }"#,
        )
    }

    fn warn_report() -> DoctorReport {
        report(
            r#"{
                "schema": 1,
                "ok": true,
                "python": null,
                "driver": null,
                "gpus": null,
                "cuda": {"cublas": null},
                "ram": {"total_mib": 8192, "available_mib": 4096},
                "disk": null,
                "checks": [
                    {"id": "ram", "status": "warn", "message": "RAM: 8 GiB total, 4 GiB available"},
                    {"id": "python", "status": "ok", "message": "Python 3.12.10"}
                ]
            }"#,
        )
    }

    fn cublas_fail_report() -> DoctorReport {
        report(
            r#"{
                "schema": 1,
                "ok": false,
                "python": null,
                "driver": {"name": "621.40", "cuda": "13.5"},
                "gpus": null,
                "cuda": {"cublas": {"found": false, "path": null, "version": null}},
                "ram": null,
                "disk": null,
                "checks": [
                    {"id": "driver", "status": "ok", "message": "the NVIDIA driver 621.40 (CUDA 13.5)"},
                    {"id": "cublas", "status": "fail", "message": "cuBLAS was not found; install CUDA 13"}
                ]
            }"#,
        )
    }

    #[test]
    fn classifies_passed_warned_and_failed_reports() {
        let passed =
            DoctorPreflightState::classify(Ok(DoctorOutcome::Report(Box::new(ok_report()))));
        assert!(matches!(passed, DoctorPreflightState::Passed(_)));
        assert!(passed.allows_launch());
        assert!(passed.report().is_some());

        let warned =
            DoctorPreflightState::classify(Ok(DoctorOutcome::Report(Box::new(warn_report()))));
        assert!(matches!(warned, DoctorPreflightState::Warned(_)));
        assert!(warned.allows_launch());
        let lines = warning_check_lines(warned.report().expect("warn report"));
        assert_eq!(lines, vec!["ram: RAM: 8 GiB total, 4 GiB available"]);

        let failed = DoctorPreflightState::classify(Ok(DoctorOutcome::Report(Box::new(
            cublas_fail_report(),
        ))));
        assert!(matches!(failed, DoctorPreflightState::Failed(_)));
        assert!(!failed.allows_launch());
    }

    #[test]
    fn failed_report_preserves_cublas_fix_line_and_detects_cublas_failure() {
        let report = cublas_fail_report();
        assert!(report_has_failed_check(&report, "cublas"));
        assert!(!report_has_failed_check(&report, "driver"));
        assert!(!report_has_failed_check(&report, "python"));
        assert_eq!(
            failed_check_lines(&report),
            vec!["cublas: cuBLAS was not found; install CUDA 13"]
        );
    }

    #[test]
    fn unsupported_and_errors_fail_open() {
        let unsupported =
            DoctorPreflightState::classify(Ok(DoctorOutcome::Unsupported(UnsupportedDoctor {
                exit_code: Some(2),
                stdout: String::new(),
                stderr: "unknown command: doctor".to_owned(),
            })));
        assert!(matches!(unsupported, DoctorPreflightState::Unsupported));
        assert!(unsupported.allows_launch());
        assert!(unsupported.report().is_none());

        let error = DoctorPreflightState::classify(Err(DoctorError::Timeout {
            timeout: Duration::from_secs(10),
            stdout: String::new(),
            stderr: String::new(),
        }));
        assert!(matches!(error, DoctorPreflightState::Error(_)));
        assert!(error.allows_launch());
    }

    #[test]
    fn stale_generations_are_discarded_and_never_overwrite_newer_results() {
        let make = |generation: u64| DoctorPreflightResult {
            generation,
            key: DoctorRequestKey::default(),
            state: DoctorPreflightState::Passed(ok_report()),
        };
        assert!(accept_doctor_result(3, make(3)).is_some());
        assert!(accept_doctor_result(4, make(3)).is_none());

        let mut slot = None;
        assert!(store_doctor_result(&mut slot, make(2)));
        assert!(!store_doctor_result(&mut slot, make(1)));
        assert_eq!(slot.as_ref().map(|r| r.generation), Some(2));
        assert!(store_doctor_result(&mut slot, make(3)));
        assert_eq!(slot.as_ref().map(|r| r.generation), Some(3));
    }

    #[test]
    fn builds_request_with_optional_models_dir_and_internal_port() {
        let request = build_doctor_request(
            PathBuf::from("basalt.exe"),
            Some(PathBuf::from("config.json")),
            Some(PathBuf::from("model.basalt")),
            Some(PathBuf::new()),
            15555,
        );
        assert_eq!(request.exe, PathBuf::from("basalt.exe"));
        assert_eq!(request.config, Some(PathBuf::from("config.json")));
        assert_eq!(request.model, Some(PathBuf::from("model.basalt")));
        assert!(request.models_dir.is_none());
        assert_eq!(request.port, Some(15555));

        let with_dir = build_doctor_request(
            PathBuf::from("basalt.exe"),
            None,
            None,
            Some(PathBuf::from("models")),
            15555,
        );
        assert_eq!(with_dir.models_dir, Some(PathBuf::from("models")));
        assert_eq!(
            DoctorRequestKey::from_request(&with_dir),
            DoctorRequestKey {
                exe: PathBuf::from("basalt.exe"),
                config: None,
                model: None,
                models_dir: Some(PathBuf::from("models")),
                port: Some(15555),
            }
        );
    }

    #[test]
    fn failed_check_helpers_keep_report_order() {
        let report = DoctorReport {
            schema: 1,
            ok: false,
            python: None,
            driver: None,
            gpus: None,
            cuda: None,
            ram: None,
            disk: None,
            checks: vec![
                DoctorCheck {
                    id: "python".to_owned(),
                    status: DoctorCheckStatus::Fail,
                    message: "Python 3.12 was not found".to_owned(),
                },
                DoctorCheck {
                    id: "cublas".to_owned(),
                    status: DoctorCheckStatus::Fail,
                    message: "cuBLAS was not found; install CUDA 13".to_owned(),
                },
            ],
        };
        assert_eq!(
            failed_check_lines(&report),
            vec![
                "python: Python 3.12 was not found",
                "cublas: cuBLAS was not found; install CUDA 13",
            ]
        );
    }

    #[test]
    fn banner_lines_add_localized_guidance_and_keep_raw_messages() {
        let report = cublas_fail_report();
        let lines = failed_banner_lines(&report);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("cublas64_13.dll"));
        assert!(lines[0].contains("cublasLt64_13.dll"));
        assert_eq!(lines[1], "cublas: cuBLAS was not found; install CUDA 13");

        let warn = warn_report();
        let lines = warning_banner_lines(&warn);
        assert_eq!(lines.len(), 2);
        assert!(!lines[0].is_empty());
        assert_eq!(lines[1], "ram: RAM: 8 GiB total, 4 GiB available");
    }
}
