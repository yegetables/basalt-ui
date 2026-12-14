# Basalt UI — 协作与 Agent 开发规范

[English](../../AGENTS.md) | **简体中文**

本文件定义 **Basalt UI** 仓库级公共工程规范（面向任何 clone 或 fork 本仓库的贡献者与 AI Agent）。本机环境与个人偏好请写入 `AGENTS.local.md`（已加入 `.gitignore`），严禁写入本文件。

> 注：根目录英文版 [AGENTS.md](../../AGENTS.md) 为规范权威基准；修改任何规则时，须同步更新中英文两份文档。

## 1. 产品目标

**Basalt UI** 是一款基于纯 Rust + **GPUI** 的原生 GPU 渲染桌面端应用，以 **Basalt** 推理引擎为核心，面向本地大模型用户。

- **解压即用的便携优先**：零 WebView 开销，采用绿色便携压缩包分发，更新时直接覆盖程序文件即可，同级 `profile/`（跨版本用户配置）与 `data/`（引擎、模型、日志）自动保留并生效，配合清晰的首次使用引导。
- **Basalt 优先，预留多引擎扩展**：优先把 Basalt 的端到端体验做到极致（`.basalt` 原生包、KV Cache 调优、MTP、视觉开关、`.launch.json` 参数文件），同时通过清晰的 `Engine` trait 隔离引擎层，便于后续干净地扩展 `llama.cpp` 等引擎。
- **聚焦的本机 API 网关**：默认在固定地址 `http://127.0.0.1:15554/v1` 提供 OpenAI Chat 兼容接口（`/v1/models` 与支持流式 SSE 的 `/v1/chat/completions`）。未经明确规划，不添加其他协议转换（如 Responses / Anthropic）。
- **Windows 10/11 优先**：一期聚焦把 Windows 原生体验做到极致；所有系统调用必须隔离在 `crates/platform` 中，方便未来通过新增平台模块支持 Linux/macOS。

## 2. 不可妥协的工程红线

1. **单向依赖**：严格遵循 `ARCHITECTURE.md` 中的依赖方向。只有 `basalt-ui` 和 `basalt-app` 允许依赖 `gpui`，领域层（`core`、`engines`、`hub`、`gateway`、`platform`）必须保持零 UI 依赖。
2. **永不阻塞 UI 线程**：磁盘读写、网络请求、模型下载、SHA-256 校验、硬件/NVML 探测、推理引擎子进程管理必须在后台线程或异步运行时执行，通过通道/句柄向界面回报状态。
3. **禁止硬编码样式**：严禁在 `crates/ui/src/theme.rs` 之外写死任何颜色、字号、圆角或间距。严格遵循 `DESIGN.md` 并复用 `crates/ui/src`（`components`、`metrics`、`text_input`）中的控件。
4. **估算永不阻断启动**：显存/内存适配估算仅用于展示与提示，绝不阻止启动模型；只有已证实的结构性不兼容才允许拦截启动。用户显式指定的启动参数永远优先于自动生成的默认值。
5. **类型化错误与可观测失败**：库 crate 统一使用 `thiserror`。推理引擎的 stderr、退出码和日志路径必须原样保留以便排障。
6. **锁纪律**：统一使用 `parking_lot::{Mutex, RwLock, Condvar}` 替代 `std::sync` 同名类型（由 `clippy.toml` 强制检查）。
7. **禁止残留占位符**：提交的代码中禁止出现 `todo!()`、`unimplemented!()` 和 `dbg!()`。
8. **仓库卫生**：严禁在仓库内随意创建临时脚本、调试转储或一次性工具文件。
9. **双语文档与语言规范**：
   - **代码、注释、Commit 信息与日志**：统一使用英文，便于检索与开源协作。
   - **开发文档**：根目录英文版（`README.md`、`AGENTS.md`、`DESIGN.md`、`ARCHITECTURE.md`）为单一权威源，中文镜像（`README.zh-CN.md` 与 `docs/zh-CN/*.md`）须在规范或架构变更时保持 1:1 章节同步。
   - **界面文案**：通过 `i18n` 本地化（`zh-CN` 与 `en` 均为一等公民），禁止在视图中硬编码用户可见文案。
10. **文档与注释保鲜纪律**：
   - **同改动同步**：凡新增/删除 crate、变更公共契约、增删设计 Token、调整默认端口或配置路径，必须在同一次改动中同步更新中英文文档，绝不拖延到后续再补。
   - **功能与 README 同步**：每次功能的新增/修改/删除，必须在同一次改动中更新对应板块文档——`ARCHITECTURE.md` 的 crate 职责与已交付范围、`DESIGN.md` 的 Token/组件清单——并在合适时机更新项目 README（中英双语），例如重要特性落地时。
   - **注释写“为什么”，不写“做了什么”**：只解释意图、不变量与系统坑位，不复述代码字面逻辑；文档中不写死易变的行号或内部函数名。
   - **顺手清理邻近陈旧注释**：修改任何函数或模块时，必须检查并修正或删除受影响区域的过时注释。
   - **自动化自检兜底**：Workspace 启用 `rustdoc::broken_intra_doc_links` 断链拦截，并通过自动化测试校验 Workspace 与 `ARCHITECTURE.md` 一致性、中英文文档章节对齐，以及 `theme.rs` 之外零硬编码样式。

## 3. 提交前验证门禁

每次改动视为完成前，必须通过：

```powershell
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo doc --workspace --no-deps
```

新增 UI Token 或组件时，必须同时检查**浅色**与**深色**主题，并确保没有字面量颜色或尺寸泄漏到 `crates/ui/src/theme.rs` 之外。

## 4. 版本发布流程

版本号遵循语义化版本，发布由 `.github/workflows/release.yml` 的 tag 触发工作流完成：

1. 递增 `Cargo.toml` 中 `[workspace.package].version`（发布版本号的唯一权威来源）。
2. 在 `CHANGELOG.md` 新增 `## [x.y.z] - YYYY-MM-DD` 段落，并在 `docs/zh-CN/CHANGELOG.md` 同步镜像；`[Unreleased]` 保留在顶部。
3. 按 §2 第 10 条同步受影响文档（`README*`、`ARCHITECTURE*`、`DESIGN*`）。
4. 跑完四项验证门禁（§3）并确认工作区干净。
5. 提交后创建与 `Cargo.toml` 版本完全一致的附注 tag：`git tag -a vx.y.z -m "Basalt UI vx.y.z"`。
6. 推送分支与 tag（`git push origin main`、`git push origin vx.y.z`）。推送 `v*` tag 会触发发布工作流：校验 tag 与 `Cargo.toml` 版本一致、运行测试、构建 `basalt-ui-v<版本>-windows-x64-portable.zip` 与 `.msi`、生成 `.sha256` 文件，并从对应 `CHANGELOG.md` 段落提取说明发布 GitHub Release。
7. 已发布的 tag 绝不移动或复用；需要修正时递增一个新的补丁版本向前修复。
8. 工作流成功后，检查 Release 页面列出全部四个资产且说明与校验值正确。

### 构建与版本号规则

- **正式版本号**：`Cargo.toml` 的 `[workspace.package].version`（`x.y.z`），禁止在仓库提交带 `-dev` 后缀的版本号。
- **开发构建**：`scripts/build-live.ps1` 及本地的 `package-portable.ps1` / `package-msi.ps1` 自动递增 `.dev-build.json`（gitignored；Cargo 版本变化时重置为 1），并通过环境变量 `BASALT_UI_BUILD_VERSION` 注入 `<x.y.z>-dev.<n>`（由 `crates/app/build.rs` 读取）。设置页「关于」显示完整嵌入版本，自更新也使用它比较。
- **正式构建**：打包脚本加 `-Release`（Release workflow 自动加）。正式构建要求工作区干净、清除 `BASALT_UI_BUILD_VERSION`，嵌入纯 `x.y.z` 版本号。
- **每次发版后**：先把 `Cargo.toml` 升到下一个目标版本（修 bug 升 patch，功能或破坏性改动升 minor），再继续开发构建，使开发版排于最新正式版之后（`x.y.(z+1)-dev.1 > x.y.z`）。禁止让开发版 base 等于最新正式版，否则自更新会用正式版覆盖开发构建。
- **更新排序**：`<base>-dev.<n>` 低于同 base 正式版但高于更早正式版；发布 `v<base>` 后开发版会收到正式版更新；发布后运行一次应用自更新，让桌面二进制与已发布 Release 资产一致。

## 5. 参考文档

- [DESIGN.md](DESIGN.md) — 视觉 Token、字阶、层级阴影与 GPUI 组件规范。
- [ARCHITECTURE.md](ARCHITECTURE.md) — Workspace crate 分层、依赖关系与路线图。
- [CHANGELOG.md](CHANGELOG.md) — 各版本重要变更（中文镜像 `docs/zh-CN/CHANGELOG.md`）。
