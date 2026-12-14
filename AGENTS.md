# Basalt UI — Agent & Contributor Guide

**English** | [简体中文](docs/zh-CN/AGENTS.md)

This file defines repository-wide engineering rules for **Basalt UI** (any contributor or AI agent working on a clone or fork). Machine-specific notes belong in `AGENTS.local.md` (gitignored), never here.

## 1. Product Goal

**Basalt UI** is a native, GPU-rendered desktop application for running local LLMs powered primarily by the **Basalt** inference engine, built in pure Rust with **GPUI**.

- **Extract-and-use portable first**: zero WebView overhead, portable archive distribution where upgrading overwrites program files while preserving sibling `profile/` (cross-version user config) and `data/` (engines, models, logs), plus a clear first-run path.
- **Basalt first, multi-engine ready**: optimize end-to-end UX for Basalt (`.basalt` native packs, KV cache tuning, MTP, vision toggle, `.launch.json` profiles) while keeping the engine layer behind a clean trait so engines such as `llama.cpp` can be added cleanly later.
- **Focused local API**: expose a fixed local OpenAI Chat compatible endpoint (`http://127.0.0.1:15554/v1` by default: `/v1/models` and `/v1/chat/completions` with streaming SSE). Do not add unrelated protocol translations unless explicitly planned.
- **Windows 10/11 first**: deliver native Windows polish first; isolate all OS calls inside `crates/platform` so Linux/macOS ports add modules instead of editing shared code.

## 2. Hard Engineering Rules

1. **Unidirectional crate dependencies**: see `ARCHITECTURE.md`. Only `basalt-ui` and `basalt-app` may depend on `gpui`. Domain crates (`core`, `engines`, `hub`, `gateway`, `platform`) must stay UI-free.
2. **Never block the UI thread**: disk I/O, network requests, model downloads, SHA-256 verification, hardware/NVML probes, and engine subprocess management must run off the UI thread and report state via channels or async handles.
3. **Zero hardcoded styles**: never write literal colors, font sizes, radii, or spacing outside `crates/ui/src/theme.rs`. Follow `DESIGN.md` and reuse shared controls from `crates/ui/src` (`components`, `metrics`, `text_input`).
4. **Estimates never block a launch**: VRAM/RAM fit estimates are for display and warnings only. Only a proven structural incompatibility may block starting a model; user-specified launch parameters always win over generated defaults.
5. **Typed errors & observable failures**: library crates use `thiserror`. Engine stderr, exit codes, and log paths must be preserved verbatim for diagnosis.
6. **Lock discipline**: use `parking_lot::{Mutex, RwLock, Condvar}` instead of `std::sync` equivalents (enforced by `clippy.toml`).
7. **No leftover placeholders**: `todo!()`, `unimplemented!()`, and `dbg!()` are forbidden in committed code.
8. **Repository hygiene**: do not scatter temporary scripts, debug dumps, or throwaway helper files in the repository.
9. **Bilingual docs & code language discipline**:
   - **Code, comments, commit messages, and engine/error logs**: English only, for universal searchability and collaboration.
   - **Documentation**: English docs at the repository root (`README.md`, `AGENTS.md`, `DESIGN.md`, `ARCHITECTURE.md`) are the single source of truth; Chinese mirrors (`README.zh-CN.md` and `docs/zh-CN/*.md`) must stay in 1:1 section sync whenever a rule, token, or architecture decision changes.
   - **Application UI strings**: localized via `i18n` (`zh-CN` and `en` are first-class); never hardcode user-facing copy directly in views.
10. **Documentation & comment freshness**:
   - **Same-change sync**: Any change that adds/removes a crate, alters a public contract, changes design tokens, or modifies default ports/paths must update both English and Chinese docs in the same change—never deferred.
   - **Feature & README sync**: Every feature addition, change, or removal must update the corresponding doc sections in the same change—crate responsibilities and delivered scope in `ARCHITECTURE.md`, design tokens/components in `DESIGN.md`—and refresh the project README (both languages) when appropriate, e.g. when a headline feature ships.
   - **Why, not what**: Write comments to explain *why* (invariants, workarounds, OS quirks), not to narrate obvious code. Avoid hardcoding volatile line numbers or internal function names in markdown docs.
   - **Clean adjacent comments**: Whenever modifying a function or module, audit and update or remove stale comments in the touched area.
   - **Automated checks**: Workspace crates deny `rustdoc::broken_intra_doc_links`, and automated source checks verify crate-to-`ARCHITECTURE.md` registration, bilingual doc heading parity, and zero hardcoded UI styles outside `theme.rs`.

## 3. Verification Gates

Before considering any change complete, run:

```powershell
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo doc --workspace --no-deps
```

When adding UI tokens or components, verify both **Light** and **Dark** themes and ensure no literal colors/sizes leak outside `crates/ui/src/theme.rs`.

## 4. Release Process

Releases follow Semantic Versioning and the tag-triggered workflow in `.github/workflows/release.yml`:

1. Bump `[workspace.package].version` in `Cargo.toml` (single source of truth for the release version).
2. Add a `## [x.y.z] - YYYY-MM-DD` section to `CHANGELOG.md` and mirror it in `docs/zh-CN/CHANGELOG.md`; keep `[Unreleased]` at the top.
3. Sync affected docs (`README*`, `ARCHITECTURE*`, `DESIGN*`) per §2 rule 10.
4. Run all four verification gates (§3) and confirm a clean working tree.
5. Commit, then create an annotated tag matching the exact `Cargo.toml` version: `git tag -a vx.y.z -m "Basalt UI vx.y.z"`.
6. Push the branch and tag (`git push origin main`, `git push origin vx.y.z`). Pushing the `v*` tag runs the release workflow: verifies the tag against `Cargo.toml`, runs tests, builds `basalt-ui-v<version>-windows-x64-portable.zip` and `.msi`, writes `.sha256` files, and publishes a GitHub Release with notes extracted from the matching `CHANGELOG.md` section.
7. Never move or reuse a published tag; fix forward with a new patch version instead.
8. After the workflow succeeds, verify the Release page lists all four assets and the notes/checksums look correct.

### Build & Versioning

- **Official version**: `[workspace.package].version` in `Cargo.toml` (`x.y.z`); never commit a `-dev` suffix there.
- **Dev builds**: `scripts/build-live.ps1` and local `package-portable.ps1` / `package-msi.ps1` increment `.dev-build.json` (gitignored; resets to 1 when the Cargo version changes) and stamp `<x.y.z>-dev.<n>` through the `BASALT_UI_BUILD_VERSION` env var read by `crates/app/build.rs`. The full embedded version is shown in Settings → About and used for self-update checks.
- **Release builds**: pass `-Release` to the packaging scripts (the release workflow does this automatically). Release builds require a clean working tree, clear `BASALT_UI_BUILD_VERSION`, and embed the plain `x.y.z` version.
- **After every release**: bump `Cargo.toml` to the next target version (patch for fixes, minor for features or breaking changes) before further dev builds, so dev builds sort after the latest release (`x.y.(z+1)-dev.1 > x.y.z`). Never keep the dev base equal to the latest released version, otherwise self-update will replace the dev build with the official release.
- **Update ordering**: `<base>-dev.<n>` sorts before the official `<base>` but after older releases, so once `v<base>` is published a dev build offers the official release as an update; run the app's update after publishing to align the desktop binary with the published Release asset.

## 5. Reference Docs

- `DESIGN.md` — Visual tokens, typography, elevation, and GPUI component rules.
- `ARCHITECTURE.md` — Workspace crate layout, dependency graph, and roadmap.
- `CHANGELOG.md` — notable changes per release (Chinese mirror in `docs/zh-CN/CHANGELOG.md`).
