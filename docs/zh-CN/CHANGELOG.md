# 版本变更日志

本文件记录 Basalt UI 的重要变更。

格式遵循 [Keep a Changelog](https://keepachangelog.com/en/1.1.0/)，
版本号遵循 [语义化版本](https://semver.org/spec/v2.0.0.html)。

## [未发布]

### 新增

- 支持 Basalt 0.8.0+ 发行版的 Python 环境：引擎根目录含 `pyproject.toml`（及可选 `uv.lock`）时通过 `uv sync --no-dev --locked` 同步（存在 lockfile 时），通过 `UV_DEFAULT_INDEX` 与 `UV_LINK_MODE=copy` 传入镜像与链接模式，旧版 `requirements.txt` 仍沿用 `uv venv` + `uv pip install -r` 流程；本机 Python pip 回退直接安装 `[project] dependencies`，并在引擎更新或引擎路径切换后自动检测依赖（一次性自动安装，下载 uv 仍需用户确认）。
- 配置工作室页面（侧边栏位于模型与对话之间）：逐模型编辑 `profile/configs/*.json`，含按模型筛选的文件列表、结构化表单与原始 JSON 双模式、字段实时校验与提示、保存前差异确认、外部修改检测（重新加载/保留编辑/查看差异）、默认预设绑定、生效链路总览与粗略显存适配估算。
- 本机 OpenAI 兼容网关的 API 模型：按模型内容 hash 索引的共享别名（`profile/models.json` + `profile/api_models.json`），面板/工作台别名编辑与配置 JSON（`models[0].alias`）及外部直接编辑双向同步，每个别名绑定单一自动加载默认模型。
- `/v1/chat/completions` 按需自动加载：别名必须精确匹配（仅忽略大小写；未知/缺失返回 400 并列出可用别名），single-flight 加载且等待上限 180 秒；加载或运行其他模型时返回明确冲突错误而不热切换；仅当请求返回 2xx 且 prompt/completion token 均为正时更新最近成功时间。
- 按状态最小化的 `/v1/models`：Ready 原样透传 Basalt 引擎响应，Idle/Failed 只列启用了自动加载默认的别名，Starting 只列正在加载的模型；不注入自定义 `x_basalt` 字段。
- 空闲自动卸载 watchdog 默认 30 分钟（关闭 / 5 / 15 / 30 / 60），仅以完成的 `/v1/chat/completions` 为活动依据，有 in-flight 请求时绝不触发。
- 模型页「API 模型」面板、工作台别名快捷编辑，以及“API 模型”说明面板（工作台顶部与模型页）：展示实时 `/v1/models` 输出、每个别名对应的模型文件、启动配置以及默认模型与实际运行模型的对比。
- CLI 下载器（`hfd + aria2c`、`hf CLI`、ModelScope CLI）的外挂后台下载：生成的包装脚本在 UI 进程之外按源优先级回退执行，stdout/stderr 重定向到 `.basalt-download/download.log`，结束时原子写入 `.basalt-download/download.exit` 退出码标记；`profile/downloads.json` 记录进程身份（PID + 创建时间），重开的 UI 据此接管仍在运行的下载并自动校验关闭期间已完成的任务。单文件外挂任务失败后自动回退内置 HTTP 下载器：先清理残留的 `.aria2` 和未完成 CLI 产物（保留 `.part`），将任务的 downloader 持久化为 `BuiltinHttp`，随后在 UI 进程内继续下载；若 HTTP 回退期间桌面退出，重启后任务为 `Paused`，手动「继续」会从保留的 `.part` 发送 HTTP `Range` 续传，而不会重试 CLI。未完成的多文件任务暂停，暂停/取消仍终止整棵进程树。结构化 info/debug 日志覆盖启动归一化、外挂对账、回退清理、HTTP 续传和手动继续决策。
- 任务栏推理进度指示：只要有 `/v1/chat/completions` 请求在途（内置对话或任意外部 API 客户端均计入），即在 Windows 任务栏图标下显示原生不确定进度动画（`ITaskbarList3::SetProgressState` + `TBPF_INDETERMINATE`）；最后一个请求结束或应用退出时恢复普通运行指示。模型加载与等待阶段不触发；期望状态取自网关在途遥测，且仅在变化时调用平台 API。
- 按 Windows 登录会话单实例：第二次启动 `basalt-ui.exe` 时检测到命名会话互斥量（`Local\BasaltUI-SingleInstance`），向已运行实例的隐藏托盘窗口发送注册消息使其恢复并激活主窗口，随后立即退出，不再初始化设置、引擎、网关、托盘或第二个窗口。互斥量创建/打开失败时放行启动（仅记录 warning，fail-open）；开发时可用 `BASALT_UI_ALLOW_MULTI=1` 跳过检查。
- 启动引擎前的 Basalt 0.8.0+ doctor 预检：在后台线程运行 `basalt doctor --json` 并按 generation 丢弃过期结果；cuBLAS、驱动、GPU、Python、配置、模型、端口等 `fail` 检查会阻止拉起引擎并在工作台横幅原样显示 doctor 的修复行，附带「重新检测」「打开 CUDA 下载页」「安装 Python 依赖」按钮；仅有 `warn` 时允许启动并显示较柔和警告横幅；旧引擎不支持或 doctor 出错时 fail-open 回退原有启动流程；可执行文件、配置、模型变化或引擎更新完成后会自动重新预检。
- 配置工作室显存卡片并列展示引擎自身口径的显存规划：Basalt 0.8.0 `--gpu-plan` 在后台线程 dry-run 预演启动显存（不读权重），draft 启动字段变化时防抖重查、同一时间仅一个在途请求、generation 丢弃过期结果；展示 fits/ram/no 结论与引擎拒绝原因原文、各卡权重/KV/专家/缓冲占用（GiB）、内存专家层、各 KV 格式最大上下文，以及所用参数与快照时间。`"memory": null` 时展示引擎给出的 `memory_reason`；旧引擎或探测失败时 fail-open 回退启发式估算并明确标注，均不阻塞保存与启动。

- 监控页引擎运行指标与对话缓存清空：引擎 Ready 时后台轮询 Basalt 0.8.0+ `GET /metrics`（容错 Prometheus 解析：队列等待 histogram 计数/平均/近似 p95、KV 缓存已用/容量/峰值/使用率、请求 slots 与运行/等待及高水位、按原因统计的 KV 拒绝次数、preemption 计数），并用可选 `/v1/status` 回退补齐 slots 与弹性 KV 容量；旧引擎（404）或连接失败时优雅降级为不可用提示，不影响现有监控面板；二次确认的「清空对话缓存」操作在后台线程调用 `POST /v1/cache/clear`，显示 totals/每模型数字与原始响应或引擎错误原文，完成后刷新指标。

### 变更

- 模型页重构为「模型工作台」：四项统计条（模型总数、运行中、自动加载默认、空闲显存）、实时搜索（匹配模型名、别名、量化标签、格式与路径）、筛选（运行中/视觉/MTP/收藏）、排序（名称/上下文适配/文件大小）、收藏跨会话持久化于设置（`pinned_models`）。选中模型打开检查器：启动与预设默认切换、API 别名与自动加载默认、空闲自动卸载、路径复制与删除；无配置文件的模型可一键进入配置工作室新建配置。旧「API 模型」大列表卡移除，相关功能并入检查器；窗口宽度 <=1080 时检查器堆叠到列表下方，<=720 时模型行切换为两行布局。
- 「API 模型」面板从设置页移至模型页，且只收录持久化模型库中的模型：仅用户主动添加的模型（扫描结果点「添加」、导入或 Hub 下载）进入 hash 索引，未添加的扫描文件与配置引用不再进入；启动时清理 `profile/models.json` / `profile/api_models.json` 中模型库之外的条目，从模型库移除条目时同步清理其别名与自动加载默认（共享内容 hash 保留到最后一个路径被移除）。模型库行仅保留移除操作，模型选用统一在工作台完成。

### 修复

- 配置工作室与 CLI 配置合并现在遵循 Basalt 0.8.0 的 `kv-pool` 语义：`kv-pool` 作为 engine/model 字段写入，接受 `true`/`on`、`full` 或 token 数（`32k`、`1M`、`300000`），不再写成 `server` 开关；`--kv-pool full`/`32k`/`300000` 的值会被正确吸收而不再泄漏到剩余命令行参数；`--no-kv-pool` 交给引擎自行判定而不再改写为 `false`。配置工作室新增 KV 池输入框与预设下拉，拒绝旧配置的 `false`/`off` 并给出迁移提示，校验 token 数，并在 `full` 搭配较大 `max-context` 时给出显存警告。
- 引擎处于 Ready 或 Starting 时，未知或拼写错误的 `model` 别名现在返回 400 `model_not_found` 并列出可用 alias，而不是 409 `model_conflict`；已知但未运行的 alias 仍返回 409 且不热切换。
- UI 诊断日志除 stderr 外同时持久化到 `data/logs/basalt-ui.log`（启动时超过 8 MiB 轮转到 `basalt-ui.log.1`，不可用时降级为仅 stderr），便于 GUI 运行后复盘 hub 回退/续传与启动恢复过程。
- 监控页请求记录表的列显示勾选现在会持久化到 `profile/settings.json`，重启后自动恢复。
- 手动点击「检查更新」不再自动开始下载；只有每天定时自动检测在开启自动下载开关时才会自动安装。
- Windows 更新 ZIP 解压（软件自更新与 Basalt 引擎更新器）改用环境变量向 `Expand-Archive` 传递路径而非 `$args`，修复 `LiteralPath` 为空导致的解压失败。
- Basalt 引擎更新检测/下载在 REST API 回退时优先使用 `browser_download_url`（避免把元数据 JSON URL 当压缩包保存）、正确读取 `html_url`，并为 `gh`/HTTP 调用增加超时限制。
- 外部文件就绪检测忽略带 `.aria2` 控制文件或 `.part` 旁文件的产物，避免 aria2c 已按最终长度创建稀疏文件的未完成下载被提前校验；手动「检测文件」同样使用该规则。
- 监控/工作台的推理横幅（NEURAL CORE）空闲与推理中改为固定等高：两种状态渲染相同的固定双行骨架（状态行 + 脉冲条），过长状态文本截断而非换行，空闲态显示同高平线，推理开始/结束时下方卡片与表格不再上下跳动。

- 配置工作室不再把缺失的采样字段当作错误：`temperature`、`top-p`、`top-k`、`min-p`、`repetition-penalty` 均可留空，留空即使用 Basalt 引擎默认值（0.6 / 0.95 / 20 / 0 / 1.0）；采样参数区新增说明行，填写了值的字段仍按原范围校验。

## [0.1.0] - 2026-12-15

### 新增

- 原生 GPU 渲染桌面端：纯 Rust + GPUI 构建（无 WebView），参考 Arke 的 Windows 10/11 视觉体系，支持浅色 / 深色 / 深灰主题、界面缩放与中英双语（`zh-CN` / `en`）本地化。
- Basalt 推理引擎集成：引擎发现与一键就绪、`basalt_config.json` v2 生成、KV 缓存调优（`fp16` / `int8` / `nvfp4`）、MTP、视觉开关、每模型 `.launch.json` 配置与启动预设、引号感知的自定义启动参数、实时引擎日志，以及后台硬件遥测磁贴/迷你折线图。
- 固定本机 OpenAI Chat 兼容网关，默认监听 `127.0.0.1:15554`（`/v1/models`、支持 SSE 流式的 `/v1/chat/completions`、`/health`），支持可选的命名 Bearer API Key、可配置监听地址（含局域网访问与局域网感知 Base URL），以及逐请求遥测与可复现 JSON 导出。
- 内置对话页：多会话侧栏、实时模型筛选、带可折叠推理块的流式回复、图片附件，以及多行输入框（`Enter` 换行，`Ctrl+Enter` 发送）。
- 设置页：应用内自更新（手动检查更新、每日自动检测开关、自动下载并原地替换运行中的程序并无缝交接引擎；沿用 GitHub 下载镜像 / `gh` CLI 偏好设置；失败时提示并提供发布页跳转）以及「关于」卡片（版本号、项目与发布页链接）。
- 模型中心与下载管理：HF Mirror（默认）/ Hugging Face / ModelScope 检索、仓库 ID / URL 直达、README 预览、多文件勾选、下载前显存/内存适配估算、断点续传与 SHA-256 校验下载、持久化任务（`profile/downloads.json`）支持暂停 / 继续 / 取消，以及外部下载器投喂检测。
- 引擎维护：Basalt 发行版更新器（gh CLI 优先，HTTPS 回退）与基于 `runtime.json` 的无缝重启交接、CLI 工具链探测与下载器、Python venv/依赖安装器（uv 优先），以及 Basalt 配置编辑器。
- 网关监控页：请求 KPI、请求量 / Token / 解码速度图表、可筛选请求表、JSON 导出、OpenAI 接入指引与引擎日志。
- Windows x64 分发：绿色便携包（`basalt-ui-v<版本>-windows-x64-portable.zip`，仅含单个可执行文件与说明文档）与按用户安装的 MSI 安装包（`basalt-ui-v<版本>-windows-x64.msi`，安装到 `%LOCALAPPDATA%\Programs\Basalt UI`，附带开始菜单快捷方式，无需管理员权限）；用户状态存放在同级 `profile/` 与 `data/` 目录，覆盖升级时原样保留。支持可选的系统托盘与开机登录启动。
- 双语文档：README、AGENTS、DESIGN、ARCHITECTURE 及其 `docs/zh-CN` 镜像；Apache-2.0 许可。
- GitHub Actions CI（格式检查、clippy、测试、文档）与推送 `v*` 标签触发的发布工作流：校验标签与 `Cargo.toml` 版本一致、构建便携压缩包与 MSI 安装包并发布 GitHub Release（附 SHA-256 校验文件）。
- 开发构建自动打上并递增 `<版本>-dev.<n>`（显示在设置 → 关于并用于自更新判断；同 base 的开发版可更新到正式版），而 `-Release` 打包脚本与发布工作流嵌入纯正式 `<版本>` 版本号。

[未发布]: https://github.com/yegetables/basalt-ui/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/yegetables/basalt-ui/releases/tag/v0.1.0
