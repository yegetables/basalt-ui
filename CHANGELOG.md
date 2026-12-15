# Changelog

All notable changes to Basalt UI are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Config Studio page (sidebar between Models and Chat): model-scoped editing of `profile/configs/*.json` with a per-model file list, structured form plus raw JSON modes, live field validation and warnings, save-diff confirmation, external-change detection with reload/keep/diff actions, default-preset binding, effective-chain overview, and a rough VRAM fit estimate.
- API models for the local OpenAI-compatible gateway: shared aliases keyed by model content hash (`profile/models.json` + `profile/api_models.json`), panel/workbench alias editing bidirectionally synced with config JSON (`models[0].alias`) and external edits, and per-alias single auto-load defaults.
- On-demand model auto-loading for `/v1/chat/completions`: exact case-insensitive alias matching (unknown/missing aliases return 400 with available aliases), single-flight loading with a 180 s wait cap, explicit conflict errors instead of hot-switching while another model is loading/running, and `last_success` tracking only when a request is 2xx with positive prompt and completion tokens.
- State-aware minimal `/v1/models`: raw Basalt pass-through while Ready, only auto-load-enabled aliases while Idle/Failed, and only the loading model while Starting; no custom `x_basalt` fields.
- Idle auto-unload watchdog defaulting to 30 minutes (Off / 5 / 15 / 30 / 60) driven only by completed `/v1/chat/completions` activity and never firing while requests are in flight.
- Models page → API Models panel and Workbench alias quick-edit, plus an API Models help panel (Workbench header + Models page) showing the live `/v1/models` response and each alias's model file, launch config, and default versus actual running model.
- Detached background model downloads for CLI downloaders (`hfd + aria2c`, `hf CLI`, ModelScope CLI): a generated multi-source fallback wrapper runs outside the UI process with stdout/stderr redirected to `.basalt-download/download.log` and an atomic `.basalt-download/download.exit` marker; `profile/downloads.json` stores process identity (PID + creation time), so a restarted UI adopts live runs and automatically verifies runs that finished while the app was closed. A failed single-file detached run now automatically falls back to the built-in HTTP downloader: stale `.aria2`/incomplete CLI artifacts are removed (keeping `.part`), `BuiltinHttp` is persisted in the task, and the follow-up transfer runs in-process. If the desktop exits during that HTTP fallback, the task restarts as `Paused` and manual Resume continues from the retained `.part` with an HTTP `Range` request instead of retrying the CLI. Dead incomplete multi-file runs pause, and pause/cancel terminates the whole process tree. Structured info/debug logs trace startup normalization, detached reconciliation, fallback cleanup, HTTP resume, and manual resume decisions.
- Windows taskbar inference-progress indicator: while any `/v1/chat/completions` request is in flight — whether from the built-in chat or any external API client — the app shows the native Windows indeterminate-progress animation under its taskbar icon (`ITaskbarList3::SetProgressState` with `TBPF_INDETERMINATE`), and restores the plain running indicator when the last request finishes or the app exits. Model loading and waiting phases never trigger it; the desired state comes from the gateway's in-flight telemetry and is pushed to the platform layer only when it changes.
- Single instance per Windows login session: a second `basalt-ui.exe` launch detects the named session mutex (`Local\BasaltUI-SingleInstance`), posts a registered message to the running instance's hidden tray window so it restores and focuses its main window, then exits immediately without initializing settings, engines, the gateway, the tray, or a second window. Mutex creation/open failures fail open (startup proceeds with a warning), and `BASALT_UI_ALLOW_MULTI=1` bypasses the check for development.

### Changed

- The Models page is redesigned as a model workspace: a four-stat summary strip (library total, running, auto-load defaults, free VRAM), real-time search across model names, aliases, quantization tags, formats, and paths, filters for running / vision / MTP / pinned models, sorting by name, context fit, or file size, and pins persisted across sessions in Settings (`pinned_models`). Selecting a model opens an inspector with launch and preset-default switching, API alias & auto-load default editing, idle auto-unload, copy-path, and remove; a model without a bound config opens the Config Studio new-config flow in one click. The former API Models card is removed with its controls folded into the inspector; windows <=1080 wide stack the inspector below the list and <=720 switch model rows to a two-line layout.
- The API Models panel moved from Settings to the Models page and is now scoped to the persistent model library: only user-added models (scan result "Add", import, or hub download) enter the hash index, while unadded scanned files and config references no longer do; startup prunes library-external entries from `profile/models.json` / `profile/api_models.json`, and removing a library entry prunes its aliases and auto-load defaults (a shared content hash survives until its last path is removed). Library rows keep only the remove action; model selection stays on the Workbench.

### Fixed

- While the engine is Ready or Starting, unknown or mistyped `model` aliases now return 400 `model_not_found` with the available alias list instead of 409 `model_conflict`; known but non-running aliases still return 409 without hot-switching.
- UI diagnostic logs are persisted to `data/logs/basalt-ui.log` in addition to stderr (8 MiB startup rotation to `basalt-ui.log.1`, fail-open fallback to stderr-only), so hub fallback/resume and startup recovery trails remain inspectable after GUI runs.
- Monitor request-table column visibility selections are now persisted in `profile/settings.json` and restored after restart.
- Manual "Check for updates" no longer starts a download automatically; only the scheduled daily automatic check installs automatically when the auto-download toggle is enabled.
- Windows update ZIP extraction (self-update and Basalt engine updater) now passes `Expand-Archive` paths through environment variables instead of `$args`, fixing empty `LiteralPath` failures.
- Basalt engine update checking/downloading now prefers `browser_download_url` for REST API fallback responses (so the metadata JSON URL is not saved as the archive), reads `html_url` correctly, and applies bounded timeouts to `gh`/HTTP calls.
- External-file readiness detection now ignores artifacts with `.aria2` control or `.part` companion files, preventing in-progress aria2c sparse files (already allocated at final length) from being verified prematurely; the manual "check files" action uses the same sidecar-aware rule.
- The Monitor/Workbench inference banner ("NEURAL CORE") now keeps one fixed height in both idle and inferring states: both render the same fixed two-row skeleton (status row + pulse bar), long status text truncates instead of wrapping, and the standby state shows a same-height calm flatline, so the cards and tables below no longer shift when inference starts or stops.

## [0.1.0] - 2026-12-15

### Added

- Native GPU-rendered desktop app built with pure Rust and GPUI (no WebView), modeled after Arke's Windows 10/11 visual system, with Light / Dark / Charcoal themes, UI scaling, and bilingual `zh-CN` / `en` localization.
- Basalt inference engine integration: engine discovery and one-click setup, `basalt_config.json` v2 generation, KV cache tuning (`fp16` / `int8` / `nvfp4`), MTP, vision toggle, per-model `.launch.json` profiles and launch presets, quote-aware custom launch arguments, live engine logs, and background hardware telemetry tiles/sparklines.
- Fixed local OpenAI Chat compatible gateway on `127.0.0.1:15554` (`/v1/models`, `/v1/chat/completions` with SSE streaming, `/health`), optional named Bearer API keys, configurable bind host (including LAN access with LAN-aware Base URLs), and per-request telemetry with reproducible JSON export.
- Built-in chat view: multi-session sidebar, live model filter, streaming replies with collapsible reasoning block, image attachments, and a multi-line composer (`Enter` inserts a newline, `Ctrl+Enter` sends).
- Settings: in-app self-update (manual check, daily automatic check toggle, automatic download and in-place replacement of the running executable with seamless engine handoff; honors GitHub mirror / `gh` CLI preferences; failure notices with a release-page link) and an About card (version, project and release links).
- Model Hub and download manager: HF Mirror (default) / Hugging Face / ModelScope search, direct repo/URL input, README preview, multi-file selection, pre-download VRAM/RAM fit estimation, resumable SHA-256 verified downloads, persistent tasks (`profile/downloads.json`) with pause / resume / cancel, and external-downloader drop-in detection.
- Engine maintenance: Basalt release updater (gh CLI preferred, HTTPS fallback) with seamless restart handoff via `runtime.json`, CLI toolchain detection and downloader, Python venv/dependency installer (uv-first), and a Basalt config editor.
- Gateway Monitor page: request KPIs, request / token / decode-speed charts, filterable request table, JSON export, OpenAI connect guide, and engine logs.
- Windows x64 distribution: portable ZIP (`basalt-ui-v<version>-windows-x64-portable.zip`, a single executable plus docs) and a per-user MSI installer (`basalt-ui-v<version>-windows-x64.msi`, installed to `%LOCALAPPDATA%\Programs\Basalt UI` with a Start Menu shortcut, no admin rights); user state lives in sibling `profile/` and `data/` folders preserved across in-place upgrades. Optional system tray and login startup.
- Bilingual documentation: README, AGENTS, DESIGN, and ARCHITECTURE with `docs/zh-CN` mirrors; Apache-2.0 license.
- GitHub Actions CI (format, clippy, tests, docs) and a tag-triggered (`v*`) release workflow that verifies the tag against `Cargo.toml`, builds the portable archive and MSI installer, and publishes the GitHub Release with SHA-256 checksums.
- Development builds automatically stamp and increment `<version>-dev.<n>` (shown in Settings → About and used for self-update checks; a dev build updates to the matching official release), while `-Release` packaging scripts and the release workflow embed the plain official `<version>`.

[Unreleased]: https://github.com/yegetables/basalt-ui/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/yegetables/basalt-ui/releases/tag/v0.1.0
