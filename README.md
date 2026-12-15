<div align="center">
  <img src="assets/icon.svg" width="96" alt="Basalt UI" />

# Basalt UI

**Native, GPU-rendered local LLM desktop app — pure Rust + GPUI, Basalt-first, portable on Windows.**

[![Release](https://img.shields.io/github/v/release/yegetables/basalt-ui)](https://github.com/yegetables/basalt-ui/releases)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)
![Platform](https://img.shields.io/badge/platform-Windows%2010%2F11-0078d4)

[Download](#download) · [First run](#first-run) · [Build from source](#building-from-source) · [Documentation](#documentation)
</div>

**English** | [简体中文](README.zh-CN.md)

**Basalt UI** is a native, GPU-rendered desktop application for running local LLMs, powered primarily by the [Basalt](https://github.com/jesdga95/basalt) inference engine. It is built in pure Rust with [GPUI](https://github.com/zed-industries/zed) — no WebView, no Electron — and ships as a portable Windows archive: unzip, run, and your settings, engines and models live in two sibling folders that survive every upgrade.

## Features

- **Native & responsive**: Pure Rust + GPUI desktop interface modeled after [Arke](https://github.com/Koimsurai/Arke); all I/O, downloads, and engine supervision stay off the UI thread.
- **Basalt-first, extensible**: Native support for `.basalt` packs, KV cache tuning (`fp16` / `int8` / `nvfp4`), MTP, vision toggle, and per-model `.launch.json` profiles, behind a clean `Engine` trait ready for `llama.cpp` and other engines later.
- **One fixed local OpenAI Chat endpoint**: Exposes `http://127.0.0.1:15554/v1` (`/v1/models` and `/v1/chat/completions` with streaming SSE) so Cherry Studio, Chatbox, Open WebUI, and IDE plugins work without changing ports. Panel/workbench aliases stay synced with config JSON, and requests for enabled aliases auto-load their default model while idle; the engine unloads after 30 minutes of inactivity (configurable), and `/v1/models` stays minimal per engine state.
- **Extract-and-use portable package**: Hardware & VRAM detection, pre-download fit checks, and a portable Windows archive where updates simply overwrite the program files while keeping `profile/` (cross-version settings) and `data/` (engines, models, logs) intact.
- **Model Hub & download manager**: Search HF Mirror (default), Hugging Face, or ModelScope with direct repo/URL input, README preview, and multi-file selection; a persistent manager supports pause/resume/cancel, external-downloader drop-in, and SHA-256 verification before library import. CLI downloaders (`hfd + aria2c`, `hf CLI`, ModelScope CLI) run detached in the background through a multi-source fallback wrapper and keep going across seamless UI restarts/updates or closing the app; a restarted UI adopts live runs and verifies runs that finished while it was closed. Failed single-file CLI runs automatically fall back to the in-process built-in HTTP downloader with stale CLI partials cleaned up; the fallback downloader choice is persisted, so if the desktop exits during the HTTP transfer, manual Resume after restart continues from the retained `.part` via HTTP Range instead of retrying the CLI.
- **Live monitoring & engine maintenance**: An Argus-style hardware telemetry strip plus a gateway monitor page (request KPIs, token & decode-speed charts, reproducible JSON export, client connect guide); one-click Basalt engine updates with seamless restart, system tray, login startup, and single-instance startup (a second launch activates the running window).
- **Built-in chat**: Multi-session chat with streaming replies, collapsible reasoning blocks, image attachments, and a multi-line composer (`Enter` for a newline, `Ctrl+Enter` to send).
- **Self-update & About**: In-app update checks against GitHub Releases (honoring the GitHub mirror / `gh` CLI preferences), optional daily automatic checks and automatic download-and-replace of the running executable with seamless engine handoff, plus release-page links on failure; the Settings About card shows the version and project links.

## Screenshots

| Workbench | Monitor |
| :---: | :---: |
| ![Workbench — live hardware telemetry and Basalt engine launcher](docs/assets/workbench.png) | ![Monitor — gateway telemetry, request log, and engine logs](docs/assets/monitor.png) |

## Download

Get the latest Windows x64 portable archive from [GitHub Releases](https://github.com/yegetables/basalt-ui/releases) (`basalt-ui-v<version>-windows-x64-portable.zip`) and unzip it anywhere — for example `C:\Tools\BasaltUI`. The archive contains only the program itself: `basalt-ui.exe` plus the READMEs.

Prefer an installer? Each release also ships `basalt-ui-v<version>-windows-x64.msi`: a per-user install (no admin rights) into `%LOCALAPPDATA%\Programs\Basalt UI` with a Start Menu shortcut; `profile/` and `data/` are created in the install folder.

Run `basalt-ui.exe`. On first launch it creates two sibling folders next to the executable:

- `profile/` — settings, launch profiles, download tasks (kept across upgrades)
- `data/` — engines, models, logs, tool helpers

Upgrading means unzipping a newer archive **over the same folder**: program files are overwritten while `profile/` and `data/` are preserved as-is. No installer and no admin rights needed — the only optional system integration is a login-startup entry you can toggle in Settings.

## First run

1. **Hardware check** — Basalt UI probes your GPU and VRAM automatically; the fit estimator tells you which models your machine can actually run.
2. **Set up the engine** — one click downloads and configures the Basalt engine; Python dependencies are installed automatically (uv-first, with mirror fallbacks).
3. **Get a model** — the built-in Model Hub searches HF Mirror (default), Hugging Face, or ModelScope, previews the model README, and lets you pick individual files. Downloads resume, can be paused or cancelled, and are SHA-256 verified before entering your library; CLI-backed downloads keep running in the background across UI restarts and app exit.
4. **Start & connect** — start a model, then point any OpenAI-compatible client (Cherry Studio, Chatbox, Open WebUI, IDE plugins) at `http://127.0.0.1:15554/v1`. The built-in Monitor page carries a one-click client connect guide, live request telemetry, and engine logs.

## Building from source

Requirements: Windows 10/11, a Rust toolchain ≥ 1.100 (MSVC), and PowerShell 7 for the packaging scripts.

```powershell
git clone https://github.com/yegetables/basalt-ui.git
cd basalt-ui
cargo build --release -p basalt-app    # binary: target\release\basalt-ui.exe
.\target\release\basalt-ui.exe
```

Local builds (`scripts/build-live.ps1` and the packaging scripts) automatically stamp a development version (`<version>-dev.<n>`, shown in Settings → About and used for self-update checks). To produce official `x.y.z` release artifacts (clean working tree required; each prints its size and SHA-256):

```powershell
pwsh scripts/package-portable.ps1 -Release   # -> dist\basalt-ui-v<version>-windows-x64-portable.zip
pwsh scripts/package-msi.ps1 -Release        # -> dist\basalt-ui-v<version>-windows-x64.msi (downloads WiX 3.11 to %TEMP% on first use)
```

Before considering a change done, the workspace gates are: `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings`, `cargo test --workspace`, and `cargo doc --workspace --no-deps`.

## Documentation

| Document | English (Source of Truth) | 简体中文 |
| --- | --- | --- |
| Contributor & Agent Guide | [AGENTS.md](AGENTS.md) | [docs/zh-CN/AGENTS.md](docs/zh-CN/AGENTS.md) |
| Design System | [DESIGN.md](DESIGN.md) | [docs/zh-CN/DESIGN.md](docs/zh-CN/DESIGN.md) |
| Architecture & Roadmap | [ARCHITECTURE.md](ARCHITECTURE.md) | [docs/zh-CN/ARCHITECTURE.md](docs/zh-CN/ARCHITECTURE.md) |
| Changelog | [CHANGELOG.md](CHANGELOG.md) | [docs/zh-CN/CHANGELOG.md](docs/zh-CN/CHANGELOG.md) |

## Acknowledgments

Basalt UI stands on the shoulders of these projects:

- [Arke](https://github.com/Koimsurai/Arke) — the native desktop design language and the pinned GPUI snapshot line this project follows.
- [Basalt](https://github.com/jesdga95/basalt) — the default local inference engine.
- [GPUI](https://github.com/zed-industries/zed) — the GPU-rendered UI framework from Zed, used instead of a WebView.
- [hfd](https://github.com/hf-mirror/hfd) — the resumable Hugging Face downloader script (`hfd.sh`), fetched on demand.
- [uv](https://github.com/astral-sh/uv) — the fast Python package manager used for engine environments, fetched on demand.
- [HF Mirror](https://hf-mirror.com) · [Hugging Face](https://huggingface.co) · [ModelScope](https://modelscope.cn) — model sources surfaced by the built-in Model Hub.

## Contributing

Contributions are welcome. Read [AGENTS.md](AGENTS.md) (also [简体中文](docs/zh-CN/AGENTS.md)) first — it defines the crate layout, dependency rules, verification gates, and the bilingual documentation discipline every change must follow.

## License

Released under the [Apache-2.0](LICENSE) License.
