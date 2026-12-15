# Basalt UI — Architecture

**English** | [简体中文](docs/zh-CN/ARCHITECTURE.md)

Basalt UI is structured as a layered Rust workspace. Crates are added **only when a feature needs them**—no empty speculative shells.

## 1. Crate Map & Dependency Direction

Dependencies strictly flow **downward** in this table. Nothing depends on `basalt-app`, and only `basalt-ui` and `basalt-app` depend on `gpui`.

| Crate | Responsibility | Depends on |
| --- | --- | --- |
| `basalt-core` | Pure domain types: hardware facts, model metadata, VRAM estimation, settings, launch presets (`presets.json`), `.launch.json` schema & validation | *(none)* |
| `basalt-platform` | OS-specific integration behind neutral types: portable-first `profile/` & `data/` directory resolution (with OS read-only fallback), Job Objects (no zombie engine processes; detached downloads use a named non-kill-on-close job for whole-tree termination), detached child spawning with log redirection, process identity probing (PID + creation time) and process-tree termination, NVML/GPU & hardware telemetry probing, system tray & login-startup registration, per-login-session single-instance mutex with activation of the existing window, native taskbar progress indication (ITaskbarList3 indeterminate animation), native picker dialogs, local network interface enumeration & LAN-aware endpoint URLs, wall-clock formatting | `basalt-core` |
| `basalt-ui` | GPUI design system: `theme` tokens, reusable `RenderOnce` components, Argus-style telemetry widgets (`metrics`), editable text fields (`text_input`) | `basalt-core` |
| `basalt-engines` | Pure-describer `Engine` contract + **Basalt** first-class adapter + process supervisor, health polling, log tailing; `basalt_config.json` v2 generation, quote-aware custom launch arguments, Python venv/dependency installer (uv-first; `pyproject.toml` + `uv.lock` via `uv sync --locked` and legacy `requirements.txt`, auto-prepared after engine updates), CLI toolchain detection & multi-source downloader (in-process runner plus detached wrapper-script builder), Basalt release updater (gh CLI preferred, HTTPS fallback), Basalt UI self-updater (GitHub Releases check with timeouts, mirror-aware staged download, SHA-256 verification), Basalt 0.8.0+ engine observability HTTP client (tolerant Prometheus `/metrics` parser with histogram/counter/gauge aggregation, optional `/v1/status` slot and elastic-KV capacity merge, `POST /v1/cache/clear` conversation-cache clear), Basalt 0.8.0 `--gpu-plan` dry-run memory planning (typed JSON report parsing with fail-open classification for older engines); extensible to `llama.cpp` etc. later | `basalt-core`, `basalt-platform` |
| `basalt-gateway` | Local HTTP API server on `127.0.0.1:15554` (default): OpenAI Chat compatible `/v1/models` and `/v1/chat/completions` (streaming SSE), `/health` probe, Bearer API-key auth & per-request telemetry with JSON export, live in-flight chat-request tracking for the taskbar progress indicator; optional `ModelHost` callbacks for on-demand alias auto-load, success/activity tracking, and state-aware minimal `/v1/models`; plus a background HTTP client (model discovery, streaming chat, image attachments) used by the built-in chat | `basalt-core`, `basalt-engines` |
| `basalt-hub` | HF Mirror (default) / Hugging Face / ModelScope model search, header-only VRAM pre-check, resumable SHA-256-verified downloads, persistent download manager with detached-run journal/reconciliation (pure evidence rules), sidecar-aware external-drop detection and log-tail helpers | `basalt-core` |
| `basalt-app` | Desktop application shell: GPUI windows, sidebar navigation, view state, background task coordination, binary entrypoint, single-instance startup gate (a second launch signals the running instance to show its window and exits), Windows taskbar inference-progress indicator driven by gateway in-flight chat requests; built-in chat, gateway monitor (including Basalt 0.8.0+ engine runtime metrics polling with graceful degradation and a confirmed conversation-cache clear action), model hub, Basalt config editor, model-scoped Config Studio (per-model `profile/configs/*.json` editing with live validation, save diffs, external-change detection, preset binding, heuristic VRAM fit estimation beside Basalt 0.8.0 `--gpu-plan` engine memory plans), settings & models views (the Models page is a model workspace: a stats strip, a search/filter/sort list over the persisted model library with pins first, and a per-model inspector covering launch & preset defaults, API aliases/auto-load defaults/idle auto-unload, pinning, and path copy; plus the API models help panel; app self-update and About; Basalt 0.8.0+ `basalt doctor --json` preflight gate before engine launch with failure/warning banner actions and fail-open legacy fallback) | all of the above |

`basalt-app` is structured as a library (`basalt_app`) plus a thin `main.rs` calling `basalt_app::run()`, so integration tests can exercise application logic directly.

## 2. Key Architectural Decisions

### Pure-Describer Engine Contract
An inference engine adapter does **not** own processes, ports, or global state:
- `describe()` — returns engine id, version, backend, and executable metadata (no side effects).
- `capabilities()` — declares supported model formats and hardware compatibility; only a proven structural `No(reason)` blocks launch.
- `launch(prepared, profile, hw, port) -> LaunchSpec` — builds exact executable, args, and env vars for a caller-assigned port.
- `health()` / `stop()` — declares readiness probe and graceful shutdown plan.

A single `Supervisor` owns the child process (inside a Windows Job Object so closing Basalt UI never leaves orphaned GPU processes), captures stdout/stderr verbatim, and streams status updates to the UI.

### Per-Model Launch Profiles & Portable Directory Layout
- Release archives contain only program binaries/docs—never `profile/` or `data/`—so extracting a new version over an existing folder preserves user state automatically.
- Portable root resolution: `BASALT_UI_HOME` env override → writable `<exe_dir>` (default) → `%LOCALAPPDATA%\BasaltUI` fallback if read-only.
- `<root>/profile/`: cross-version user configuration (`settings.json`, `presets.json`, `downloads.json`, `params/<model_id>.launch.json`, `models.json` hash index, `api_models.json` aliases/auto-load defaults/idle timeout, and user-edited `configs/`, never modifying the model folder itself).
- `<root>/data/`: mutable runtime assets (`engines/`, `models/`, `logs/`, `tools/` with optional helpers `uv.exe` & `hfd.sh`, plus `runtime.json` engine-lease handoff).
- Model folders hold downloaded artifacts plus downloader state: `.hfd/` resume manifests, `.basalt-download/` detached-run wrapper/log/exit markers, and `.basalt-download.part` placeholders.
- `.launch.json` profiles are versioned (`schemaVersion: 1`), `deny_unknown_fields`, and validated on load. Omitted fields fall back to hardware-aware defaults; explicit user values always win.

### Fixed Local OpenAI Chat Gateway
- Default bind: `127.0.0.1:15554` (loopback only by default; configurable in Settings, e.g. `0.0.0.0` for LAN access with LAN-aware Base URLs built from local network interfaces).
- Endpoints: `GET /v1/models` and `POST /v1/chat/completions` (non-streaming and SSE streaming) forwarded to the active Basalt instance; `/health` stays unauthenticated for local probes.
- Clients (Cherry Studio, Chatbox, Open WebUI, IDE plugins) configure one stable URL (`http://127.0.0.1:15554/v1`) regardless of model switches.
- Optional Bearer API-key auth: named keys are managed in Settings; when enabled, requests without a valid key are rejected.
- Every request is recorded as reproducible telemetry (endpoint snapshot, token counts, TTFT / decode speed) and exported as JSON for the built-in monitor page.
- API model aliases are shared labels keyed by model content hash (`profile/models.json` + `profile/api_models.json`); each alias has at most one auto-load default model, and `models[0].alias` in config JSON stays bidirectionally synced with the panel/workbench and external file edits.
- The API models panel lives on the Models page and is scoped to the persistent model library: only user-added models (scan result "Add", import, or hub download) enter the hash index, so unadded scanned files and config references never appear; startup prunes library-external index/store entries, and removing a library entry prunes its aliases/auto-load defaults — a shared content hash survives until its last path is removed.
- `POST /v1/chat/completions` requires an exact alias (case-insensitive only) and only auto-loads when the engine is idle or failed, using the model's current default config (`.launch.json` → default preset/config path → generated default) regenerated for the current gateway port. Loads are single-flight with a 180 s wait cap; different aliases while loading/ready return explicit conflicts instead of hot-switching.
- `GET /v1/models` is state-aware and minimal: Ready passes through the engine's raw Basalt response; Idle/Failed lists only aliases with an auto-load default; Starting lists only the loading model. No custom `x_basalt` fields are injected.
- Only `/v1/chat/completions` completions count as activity. Idle auto-unload defaults to 30 minutes (Off / 5 / 15 / 30 / 60) and stops the engine only when there are no in-flight requests; successful requests (2xx with positive prompt and completion tokens) update only the displayed last-success timestamp.

### Threading & Responsiveness
- **GPUI foreground**: rendering and user input only.
- **Background workers / Tokio runtime**: all file I/O, HTTP calls, downloads, SHA-256 hashing, hardware/NVML polling, and engine supervision.
- Communication uses typed channels/events so slow disks, offline mirrors, or loading a 20 GB model never stutter the window.

## 3. Capabilities & Roadmap

Current capabilities:

- **Foundations**: `AGENTS.md`, `DESIGN.md`, `ARCHITECTURE.md`, `.gitignore`, `rustfmt.toml`, `clippy.toml`.
- **Desktop shell**: Workspace (`core`, `platform`, `ui`, `app`), Arke-style GPUI window with custom chrome, sidebar navigation, Light/Dark/Charcoal theme switching, bilingual UI (`zh-CN` / `en`), single instance per login session.
- **Hardware & Basalt engine loop**: GPU/VRAM detection, Basalt engine discovery/setup, local model import (`.basalt` / `.gguf`), one-click start/stop, live logs, `.launch.json` persistence.
- **Telemetry & custom-args launcher**: live hardware telemetry tiles/sparklines in the workbench, quote-aware custom launch arguments, live engine logs.
- **OpenAI Chat gateway & built-in chat**: fixed `127.0.0.1:15554` OpenAI Chat gateway + built-in chat view (multi-session, streaming, reasoning block, image attachments, multi-line composer with `Enter` newline / `Ctrl+Enter` send) + client connect guide.
- **Model Hub & Windows release packaging**: HF Mirror (default) / Hugging Face / ModelScope discovery, pre-download VRAM fit check, resumable SHA-256 verified downloads, persistent download manager whose CLI-backed downloads (`hfd + aria2c`, `hf CLI`, ModelScope CLI) run detached and survive seamless UI restarts/updates or app exit (the UI adopts live runs and verifies runs finished while closed; failed single-file CLI runs fall back to in-process HTTP with the `BuiltinHttp` downloader persisted so restart + manual resume continues from `.part` via Range), portable ZIP packaging (in-place overwrite upgrade preserving `profile/` and `data/`), and a per-user MSI installer.
- **Hardening & maintenance**: Basalt engine release updater with seamless restart handoff, Basalt UI self-updater (daily auto-check, auto download & in-place replace, release-page fallback link), CLI toolchain detection/downloader, Python venv installer (uv-first), system tray & login startup, taskbar inference-progress indicator, named Bearer API keys, gateway telemetry + Monitor page, Basalt config editor, and an About card.

*(Future work: multi-instance routing, built-in benchmarking, `llama.cpp` and additional engine adapters.)*
