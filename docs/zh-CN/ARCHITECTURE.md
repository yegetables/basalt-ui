# Basalt UI — 系统架构与路线图

[English](../../ARCHITECTURE.md) | **简体中文**

Basalt UI 采用分层 Rust Workspace 架构。**每个 crate 仅在对应功能真正需要时才创建**，不提前堆砌空壳模块。

> 注：根目录英文版 [ARCHITECTURE.md](../../ARCHITECTURE.md) 为架构权威基准，变更时须同步更新中英文两份文档。

## 1. Crate 分层与单向依赖

依赖关系严格**自下而上禁止反向引用**（只能依赖上方的 crate）。任何 crate 都不依赖 `basalt-app`，且只有 `basalt-ui` 和 `basalt-app` 允许依赖 `gpui`。

| Crate | 核心职责 | 依赖 |
| --- | --- | --- |
| `basalt-core` | 纯领域模型：硬件事实、模型元数据、显存估算、应用设置、启动预设（`presets.json`）、`.launch.json` 结构与校验 | *（无）* |
| `basalt-platform` | 操作系统集成（隐藏在平台无关类型后）：便携优先的 `profile/` 与 `data/` 目录解析（只读目录时自动回退系统用户目录）、Job Object（防止引擎僵尸进程；外挂下载使用非 kill-on-close 的命名 Job Object 以便整树终止）、重定向日志的脱离式子进程启动、进程身份探测（PID + 创建时间）与进程树终止、NVML/显卡与硬件遥测探测、系统托盘与开机登录启动注册、按登录会话的单实例互斥与激活已有窗口、原生任务栏进度指示（ITaskbarList3 不确定进度动画）、原生选择器对话框、本机网络接口枚举与局域网感知端点 URL、本地时间格式化 | `basalt-core` |
| `basalt-ui` | GPUI 设计系统：`theme` Token、可复用 `RenderOnce` 控件、Argus 风格遥测组件（`metrics`）与可编辑文本框（`text_input`） | `basalt-core` |
| `basalt-engines` | 纯描述式 `Engine` 契约 + **Basalt** 一等公民适配器 + 进程监管、健康轮询、日志采集；`basalt_config.json` v2 生成、引号感知的自定义启动参数、Python venv/依赖安装（uv 优先；`pyproject.toml` + `uv.lock` 走 `uv sync --locked`，兼容旧版 `requirements.txt`，引擎更新后自动准备）、CLI 工具链探测与多源下载器（进程内执行器 + 外挂包装脚本生成器）、Basalt 发行版更新器（gh CLI 优先，HTTPS 回退）、Basalt UI 自更新器（GitHub Releases 检测带超时、镜像感知的分阶段下载、SHA-256 校验）、Basalt 0.8.0+ 引擎可观测性 HTTP 客户端（容错 Prometheus `/metrics` 解析与 histogram/counter/gauge 聚合、可选 `/v1/status` slot 与弹性 KV 容量合并、`POST /v1/cache/clear` 对话缓存清空）、Basalt 0.8.0 `--gpu-plan` 显存 dry-run 规划（强类型 JSON 解析、旧引擎 fail-open 分类）；预留 `llama.cpp` 等后续扩展 | `basalt-core`、`basalt-platform` |
| `basalt-gateway` | 本机 HTTP API 服务，默认绑定 `127.0.0.1:15554`：OpenAI Chat 兼容 `/v1/models` 与 `/v1/chat/completions`（支持流式 SSE）、`/health` 探活、Bearer API Key 鉴权与逐请求遥测（JSON 导出）、在途 `/v1/chat/completions` 请求实时查询（供任务栏进度指示）；可选 `ModelHost` 回调支持按别名按需自动加载、请求成功/活动追踪与按引擎状态最小化 `/v1/models`；另含后台 HTTP 客户端（模型发现、流式对话、图片附件），供内置对话页使用 | `basalt-core`、`basalt-engines` |
| `basalt-hub` | HF Mirror（默认）/ Hugging Face / ModelScope 模型检索、仅读文件头的显存预检、断点续传与 SHA-256 校验下载、持久化下载管理与外挂运行记录/对账（纯证据判定规则）、识别 `.aria2`/`.part` 旁文件的外部投喂检测与日志尾部读取 | `basalt-core` |
| `basalt-app` | 桌面应用主程序：GPUI 窗口、侧边栏导航、视图状态、后台任务调度、可执行入口、启动单实例限制（第二次启动通知已运行实例显示其窗口后退出）与 Windows 任务栏推理进度指示（由网关在途对话请求驱动）；内置对话页、网关监控页（含 Basalt 0.8.0+ 引擎运行指标后台轮询与优雅降级、二次确认的对话缓存清空操作）、模型中心、Basalt 配置编辑器、按模型划分的配置工作室（逐模型编辑 `profile/configs/*.json`，含实时校验、保存差异、外部修改检测、预设绑定、粗略显存适配估算与 Basalt 0.8.0 `--gpu-plan` 引擎显存规划并列展示）、设置页与模型页（模型页为模型工作台：统计条、基于持久化模型库的搜索/筛选/排序列表（收藏置顶）、逐模型检查器——启动与预设默认切换、API 别名/自动加载默认/空闲自动卸载、收藏与路径复制；另有 API 模型说明面板；以及软件自更新与关于；启动引擎前的 Basalt 0.8.0+ `basalt doctor --json` 预检门禁，含失败/警告横幅操作与 fail-open 旧流程回退） | 以上全部 |

`basalt-app` 拆分为库（`basalt_app`）+ 极薄的 `main.rs`（仅调用 `basalt_app::run()`），便于集成测试直接覆盖应用逻辑。

## 2. 关键架构决策

### 纯描述式 Engine 契约
推理引擎适配器**不持有进程、端口或全局状态**，只负责回答清晰的问题：
- `describe()` — 返回引擎标识、版本、后端与可执行文件元数据（无副作用）。
- `capabilities()` — 声明支持的模型格式与硬件兼容性；仅已证实的结构性 `No(reason)` 才会阻断启动。
- `launch(prepared, profile, hw, port) -> LaunchSpec` — 按调用方分配的端口，生成精确的可执行路径、参数列表和环境变量。
- `health()` / `stop()` — 声明就绪检查方式与优雅停止方案。

由统一的 `Supervisor` 负责在 Windows Job Object 中拉起子进程（关闭 Basalt UI 时确保彻底清理子进程，不残留显存占用）、原样捕获 stdout/stderr，并将状态事件推给 UI。

### 便携目录布局与每模型启动参数（`.launch.json`）
- 发布压缩包只包含程序文件与说明文档，**绝不包含 `profile/` 或 `data/`**，因此用户将新版直接解压覆盖到旧目录即可完成升级，配置与数据自动保留。
- 便携根目录解析优先级：`BASALT_UI_HOME` 环境变量 → 可写的 `<exe 所在目录>`（默认） → 仅当程序目录只读时回退 `%LOCALAPPDATA%\BasaltUI`。
- `<root>/profile/`：跨版本用户配置目录（`settings.json`、`presets.json`、`downloads.json`、`params/<model_id>.launch.json`、`models.json` 内容 hash 索引、`api_models.json` 别名/自动加载默认/空闲卸载配置，以及用户编辑的 `configs/`，永不修改模型文件所在目录）。
- `<root>/data/`：可变运行数据目录（`engines/`、`models/`、`logs/`、`tools/`（可选工具 `uv.exe` 与 `hfd.sh`）以及 `runtime.json` 引擎租约交接）。
- 模型目录除下载产物外还保存下载器状态：`.hfd/` 续传清单、`.basalt-download/` 外挂运行的包装脚本/日志/退出码标记，以及 `.basalt-download.part` 占位文件。
- `.launch.json` 带版本号（`schemaVersion: 1`）、启用 `deny_unknown_fields` 并在加载时严格校验；缺省字段回退硬件默认推荐值，用户显式填写的字段永远优先。

### 固定本机 OpenAI Chat 网关
- 默认监听：`127.0.0.1:15554`（默认仅本机回环；可在设置中调整端口，例如设为 `0.0.0.0` 供局域网访问，界面会基于本机网络接口生成局域网 Base URL）。
- 接口范围：`GET /v1/models` 与 `POST /v1/chat/completions`（支持非流式与流式 SSE），转发至当前运行的 Basalt 实例；`/health` 始终免鉴权以便本机探活。
- 外部软件（Cherry Studio、Chatbox、Open WebUI、编辑器插件）只需配置一次固定地址 `http://127.0.0.1:15554/v1`，切换模型无需改端口。
- 可选 Bearer API Key 鉴权：命名密钥在设置中管理，开启后未携带有效密钥的请求一律拒绝。
- 每次请求记录可复现遥测（端点快照、Token 计数、TTFT / 解码速度），可导出 JSON 供内置监控页使用。
- API 模型别名是按模型内容 hash 索引的共享标签（`profile/models.json` + `profile/api_models.json`）；每个别名最多绑定一个自动加载默认模型，配置文件里的 `models[0].alias` 与面板/工作台及外部直接编辑保持双向同步。
- API 模型面板位于模型页且只收录持久化模型库中的模型：仅用户主动添加的模型（扫描结果点「添加」、导入或 Hub 下载）进入 hash 索引，未添加的扫描文件与配置引用一律不出现；启动时清理模型库之外的索引/存储条目，从模型库移除条目时同步清理其别名/自动加载默认——共享内容 hash 会保留到最后一个路径被移除。
- `POST /v1/chat/completions` 必须精确匹配别名（仅忽略大小写），只在引擎空闲或失败时按模型当前默认配置（`.launch.json` → 默认预设/config 路径 → 自动默认）按当前网关端口重新生成并自动加载。加载为 single-flight，等待上限 180 秒；正在加载或运行其他模型时返回明确冲突，不热切换。
- `GET /v1/models` 按状态最小化返回：Ready 原样透传 Basalt 引擎响应；Idle/Failed 只列启用了自动加载默认的别名；Starting 只列正在加载的模型；不注入任何自定义 `x_basalt` 字段。
- 仅 `/v1/chat/completions` 完成计入活动。空闲自动卸载默认 30 分钟（关闭 / 5 / 15 / 30 / 60），仅当无 in-flight 请求时停止引擎；成功请求（2xx 且 prompt 与 completion token 均为正）只更新界面展示的最近成功时间。

### 线程模型与流畅度保障
- **GPUI 前台线程**：只做渲染与用户输入响应。
- **后台工作线程 / Tokio 运行时**：承载所有文件读写、HTTP 请求、下载、SHA-256 校验、硬件/NVML 轮询与引擎进程监管。
- 前后台通过类型化通道/事件通信，确保慢速磁盘、离线网络或加载几十 GB 模型时窗口依然丝滑。

## 3. 已实现能力与路线图

当前已实现：

- **规范与地基**：`README`、`AGENTS`、`DESIGN`、`ARCHITECTURE`（中英双语）、`.gitignore`、`rustfmt.toml`、`clippy.toml`。
- **桌面外壳**：Workspace（`core`、`platform`、`ui`、`app`），Arke 风格 GPUI 原生窗口（自定义标题栏、侧边栏导航、浅/深/深灰主题切换、中英双语界面），按登录会话单实例。
- **硬件识别与 Basalt 引擎闭环**：GPU/显存检测、Basalt 引擎发现/就绪、本地模型导入（`.basalt` / `.gguf`）、一键启停、实时日志与 `.launch.json` 持久化。
- **遥测条与自定义参数启动器**：工作台实时硬件遥测磁贴/迷你折线图、引号感知的自定义启动参数、实时引擎日志。
- **OpenAI Chat 网关与内置对话**：固定 `127.0.0.1:15554` 网关 + 内置对话页（多会话、流式输出、推理块、图片附件、多行输入框：`Enter` 换行 / `Ctrl+Enter` 发送）+ 客户端接入指引。
- **模型中心与 Windows 发布打包**：HF Mirror（默认）/ Hugging Face / ModelScope 检索、下载前显存预检、断点续传与 SHA-256 校验、持久化下载管理（CLI 下载器 `hfd + aria2c`、`hf CLI`、ModelScope CLI 在独立后台进程中运行，无缝重启/更新 UI 或完全退出软件后仍继续；重开时接管存活运行并校验关闭期间完成的任务；单文件 CLI 失败自动回退进程内 HTTP，并把 `BuiltinHttp` 持久化到任务，重启后手动「继续」从 `.part` 通过 Range 续传）、绿色便携 ZIP 打包（支持覆盖更新并完整保留 `profile/` 与 `data/`），以及按用户安装的 MSI 安装包。
- **加固与维护**：Basalt 引擎发行版更新器与无缝重启交接、Basalt UI 自更新器（每日自动检测、自动下载并原地替换、失败回退发布页链接）、CLI 工具链探测/下载器、Python venv 安装器（uv 优先）、系统托盘与开机登录启动、任务栏推理进度指示、命名 Bearer API Key 鉴权、网关遥测与监控页、Basalt 配置编辑器与「关于」卡片。

*（后续规划：多实例并行路由、内建测速基准、`llama.cpp` 及其他引擎适配器。）*
