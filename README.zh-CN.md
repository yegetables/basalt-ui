<div align="center">
  <img src="assets/icon.svg" width="96" alt="Basalt UI" />

# Basalt UI

**原生 GPU 渲染的本地大模型桌面端——纯 Rust + GPUI，Basalt 优先，Windows 解压即用。**

[![Release](https://img.shields.io/github/v/release/yegetables/basalt-ui)](https://github.com/yegetables/basalt-ui/releases)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)
![Platform](https://img.shields.io/badge/platform-Windows%2010%2F11-0078d4)

[下载](#下载) · [首次运行](#首次运行) · [从源码构建](#从源码构建) · [文档](#文档)
</div>

[English](README.md) | **简体中文**

**Basalt UI** 是一款原生 GPU 渲染的本地大模型桌面端应用，以 [Basalt](https://github.com/jesdga95/basalt) 推理引擎为核心，使用纯 Rust + [GPUI](https://github.com/zed-industries/zed) 构建——无 WebView、无 Electron——并以 Windows 绿色便携压缩包分发：解压、运行即可使用；设置、引擎与模型存放在两个同级目录中，升级时原样保留。

## 核心特性

- **原生流畅、永不卡顿**：纯 Rust + GPUI 桌面界面，参考 [Arke](https://github.com/Koimsurai/Arke) 的原生桌面设计体系；磁盘 I/O、下载、硬件检测与推理进程管理全部在后台执行。
- **Basalt 优先，预留多引擎扩展**：深度适配 `.basalt` 原生模型包、KV 缓存调优（`fp16` / `int8` / `nvfp4`）、MTP、视觉开关与每模型 `.launch.json` 配置，同时通过纯描述式 `Engine` 契约为后续接入 `llama.cpp` 等引擎留好接口。
- **固定本机 OpenAI Chat 网关**：默认提供 `http://127.0.0.1:15554/v1`（`/v1/models` 与流式 `/v1/chat/completions`），Cherry Studio、Chatbox、Open WebUI、编辑器插件填一次地址即可通用，切换模型不用改端口。面板/工作台别名与配置 JSON 双向同步，空闲时请求已启用的别名会自动加载其默认模型，空闲 30 分钟（可配置）后自动卸载，`/v1/models` 按引擎状态保持最小集合。
- **解压即用的绿色便携包**：自动识别显卡与显存、下载前估算能否运行；更新只需将新版压缩包解压覆盖到同一目录，`profile/`（跨版本用户配置）与 `data/`（引擎、模型、日志）自动保留并生效。
- **模型中心与下载管理**：HF Mirror（默认）/ Hugging Face / ModelScope 检索，支持仓库 ID / URL 直达、README 预览与多文件勾选；持久化下载管理支持暂停/续传/取消、外部下载器投喂与入库前 SHA-256 校验。CLI 下载器（`hfd + aria2c`、`hf CLI`、ModelScope CLI）通过多源回退包装脚本在独立后台进程中运行，无缝重启/更新 UI 或完全关闭软件后仍继续下载；重开时自动接管仍在运行的下载并校验关闭期间已完成的任务。单文件 CLI 任务失败会自动回退到 UI 进程内的内置 HTTP 下载器并清理残留的 CLI 未完成文件；回退后的下载器选择会被持久化，因此 HTTP 下载期间退出桌面后，重启手动「继续」会从保留的 `.part` 通过 HTTP Range 续传，而不会重新尝试 CLI。
- **实时监控与引擎维护**：Argus 风格硬件遥测条 + 网关监控页（请求 KPI、Token 与解码速度图表、可复现 JSON 导出、客户端接入指引）；一键更新 Basalt 引擎并无缝重启，支持系统托盘、开机登录启动与单实例启动（第二次启动会激活已运行窗口）。
- **内置对话**：多会话对话，支持流式回复、可折叠推理块、图片附件，以及多行输入框（`Enter` 换行，`Ctrl+Enter` 发送）。
- **软件自更新与关于**：在应用内基于 GitHub Releases 检查更新（沿用 GitHub 下载镜像 / `gh` CLI 偏好设置），可选每日自动检测与自动下载并替换运行中的程序（无缝交接引擎），失败时提供发布页跳转；设置页「关于」卡片展示版本号与项目链接。

## 界面截图

| 工作台 | 监控 |
| :---: | :---: |
| ![工作台——实时硬件遥测与 Basalt 引擎启动器](docs/assets/workbench.png) | ![监控——网关遥测、请求记录与引擎日志](docs/assets/monitor.png) |

## 下载

从 [GitHub Releases](https://github.com/yegetables/basalt-ui/releases) 获取最新的 Windows x64 绿色便携压缩包（`basalt-ui-v<版本>-windows-x64-portable.zip`），解压到任意目录——例如 `C:\Tools\BasaltUI`。压缩包内只有程序本体：`basalt-ui.exe` 与两份说明文档。

偏好安装包？每个 Release 还提供 `basalt-ui-v<版本>-windows-x64.msi`：按用户安装（无需管理员权限）到 `%LOCALAPPDATA%\Programs\Basalt UI`，附带开始菜单快捷方式；`profile/` 与 `data/` 会在安装目录旁创建。

运行 `basalt-ui.exe`。首次启动时会在可执行文件旁创建两个同级目录：

- `profile/`——设置、启动配置、下载任务（升级时保留）
- `data/`——引擎、模型、日志、工具

升级只需用更新版的压缩包**解压覆盖到同一目录**：程序文件被覆盖，`profile/` 与 `data/` 原样保留。无安装器、无需管理员权限——唯一的可选系统集成是设置中可开关的开机登录启动项。

## 首次运行

1. **硬件检测**——自动探测显卡与显存；显存估算器会告诉你这台机器实际能跑哪些模型。
2. **准备引擎**——一键下载并配置 Basalt 引擎；Python 依赖自动安装（uv 优先，带回退镜像源）。
3. **获取模型**——内置模型中心检索 HF Mirror（默认）/ Hugging Face / ModelScope，可预览模型 README、按需勾选文件；下载支持断点续传、暂停/取消，入库前进行 SHA-256 校验；CLI 方式下载的任务在 UI 重启或软件退出后仍会在后台继续。
4. **启动并接入**——启动模型后，将任意 OpenAI 兼容客户端（Cherry Studio、Chatbox、Open WebUI、编辑器插件）指向 `http://127.0.0.1:15554/v1` 即可。内置监控页提供一键客户端接入指引、实时请求遥测与引擎日志。

## 从源码构建

环境要求：Windows 10/11、Rust 工具链 ≥ 1.100（MSVC）、打包脚本需要 PowerShell 7。

```powershell
git clone https://github.com/yegetables/basalt-ui.git
cd basalt-ui
cargo build --release -p basalt-app    # 产物：target\release\basalt-ui.exe
.\target\release\basalt-ui.exe
```

本地构建（`scripts/build-live.ps1` 及打包脚本）默认会自动打上开发版本号（`<版本>-dev.<n>`，显示在「设置 → 关于」并用于自更新判断）。要生成正式 `x.y.z` 发布产物（要求工作区干净；结束时各自打印体积与 SHA-256）：

```powershell
pwsh scripts/package-portable.ps1 -Release   # -> dist\basalt-ui-v<版本>-windows-x64-portable.zip
pwsh scripts/package-msi.ps1 -Release        # -> dist\basalt-ui-v<版本>-windows-x64.msi（首次运行下载 WiX 3.11 到 %TEMP%）
```

改动完成前须通过的工作区门禁：`cargo fmt --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 与 `cargo doc --workspace --no-deps`。

## 文档

| 文档 | English（权威基准） | 简体中文 |
| --- | --- | --- |
| 协作与 Agent 规范 | [AGENTS.md](AGENTS.md) | [docs/zh-CN/AGENTS.md](docs/zh-CN/AGENTS.md) |
| 设计系统规范 | [DESIGN.md](DESIGN.md) | [docs/zh-CN/DESIGN.md](docs/zh-CN/DESIGN.md) |
| 架构与路线图 | [ARCHITECTURE.md](ARCHITECTURE.md) | [docs/zh-CN/ARCHITECTURE.md](docs/zh-CN/ARCHITECTURE.md) |
| 版本变更日志 | [CHANGELOG.md](CHANGELOG.md) | [docs/zh-CN/CHANGELOG.md](docs/zh-CN/CHANGELOG.md) |

## 参考与致谢

Basalt UI 站在以下项目的肩膀上：

- [Arke](https://github.com/Koimsurai/Arke)——本项目遵循的原生桌面设计语言与 GPUI 快照发布线。
- [Basalt](https://github.com/jesdga95/basalt)——默认本地推理引擎。
- [GPUI](https://github.com/zed-industries/zed)——来自 Zed 的 GPU 渲染 UI 框架，替代 WebView。
- [hfd](https://github.com/hf-mirror/hfd)——断点续传的 Hugging Face 下载脚本（`hfd.sh`），按需获取。
- [uv](https://github.com/astral-sh/uv)——引擎 Python 环境使用的高速包管理器，按需获取。
- [HF Mirror](https://hf-mirror.com) · [Hugging Face](https://huggingface.co) · [ModelScope](https://modelscope.cn)——内置模型中心接入的模型源。

## 参与贡献

欢迎贡献。请先阅读 [AGENTS.md](AGENTS.md)（[简体中文](docs/zh-CN/AGENTS.md)）——其中定义了 crate 布局、依赖方向规则、验证门禁，以及每次改动必须遵守的双语文档纪律。

## 许可

基于 [Apache-2.0](LICENSE) 许可发布。
