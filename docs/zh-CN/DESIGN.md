# Basalt UI — 设计系统规范

[English](../../DESIGN.md) | **简体中文**

Basalt UI 采用参考 **Arke** 的原生 GPU 渲染 Windows 10/11 桌面美学：清晰的信息层级、即时响应的交互控件、零 WebView 违和感、严格的 Token 纪律。我们初期 **100% 对齐这套默认视觉体系**，等首个真实窗口运行后再根据实机效果共同微调细节。

> 注：根目录英文版 [DESIGN.md](../../DESIGN.md) 为设计权威基准，变更时须同步更新中英文两份文档。

## 1. 核心设计原则

1. **全 Token 驱动**：严禁在 `crates/ui/src/theme.rs` 之外硬编码任何颜色、圆角、间距或字号。所有尺寸通过 `scaled_px` 缩放，所有颜色从当前主题调色板解析。
2. **用颜色表达状态，绝不用透明度**：严禁通过降低透明度（opacity）来表现悬停或禁用状态——在 Windows Mica/Acrylic 材质下，半透明控件会透出桌面背景导致发灰模糊。所有交互态（`hover`、`pressed`、`disabled`）必须使用独立的颜色 Token。
3. **内置三套主题**：浅色（Light）、深色（Dark）、深灰（Charcoal），并支持自定义强调色（`signal`）。
4. **组件严格复用**：所有通用控件集中在 `crates/ui/src` 的 `components`、`metrics`、`text_input` 模块中，以无状态的 GPUI `RenderOnce` 视图实现，通过显式入参驱动。如果某页面需要新样式，应作为变体加进对应模块，而不是在页面里手搓副本。
5. **键盘友好与清晰可达**：核心操作支持键盘操作；所有纯图标按钮必须带 Tooltip 和无障碍标签。

## 2. 按语义划分的颜色 Token

| 语义角色 | Token | 用途 |
| --- | --- | --- |
| 主文字 | `text` | 标题、列表主名、设置项标题、弹窗正文 |
| 次要文字 | `text_muted` | 模型元信息、文件大小、量化标签、副标题 |
| 弱化文字 | `text_subtle` | 说明文字、提示、表头、快捷键提示、空状态图标 |
| 禁用文字 | `text_disabled` | 不可操作控件的文字 |
| 细分割线 | `line` | 分割线、静止态卡片边框、静止态输入框边框 |
| 强边框 | `line_strong` | 描边按钮、未勾选复选框、关闭态开关 |
| 聚焦 / 光标 | `signal_line` | 聚焦态输入框边框、键盘选中光标 |
| 强调色 | `signal` / `on_signal` | 主操作按钮、导航激活态、开启态开关、进度条、链接 |
| 危险色 | `danger` / `danger_surface` | 停止/删除等危险按钮、错误提示文字（必须配图标） |
| 悬停底色 | `wash` | 鼠标悬停时的列表行、次级按钮、图标按钮底色 |
| 按下 / 选中底色 | `wash_strong` | 按下态控件、激活态切换按钮、选中行 |
| 实心按钮状态 | `accent_hover`、`accent_pressed`、`danger_hover`、`danger_pressed`、`fill_disabled`、`text_on_disabled` | 实心填充按钮的完整交互态 |
| 表面层级 | `frame`、`paper`、`card`、`surface`、`selection`、`overlay` | 窗口底架、主内容纸面、分组卡片、聚焦输入框、文本选择高亮、浮层弹窗 |
| 状态与遥测 | `synced`、`metric_cpu`、`metric_ram`、`metric_vram`、`metric_gpu`、`metric_power`、`sparkline_fill` | 就绪/健康状态指示；各硬件指标的遥测强调色与折线图面积填充 |

*（Basalt 引擎状态——如就绪 / 加载中 / 报错——通过清晰的文字 + 图标 + 专用 `synced`（就绪/健康）与 `signal` / `danger` / `text_muted` 表达，避免花哨的彩虹徽章。）*

## 3. 间距、高度、圆角与尺寸

- **间距**：`s_2`（2 px）、`s_4`（4 px）、`s_6`（6 px），随后从 `s_8`（8 px）到 `s_32`（32 px）均为 4 的倍数。
- **控件高度**：
  - `h_ctl`（32 px）：弹窗按钮、文本输入框、顶栏图标按钮
  - `h_ctl_md`（30 px）：菜单行、下拉选项、分段选择器
  - `h_ctl_sm`（26 px）：设置项按钮、紧凑切换按钮
  - `h_ctl_xs`（24 px）：行内轻按钮、紧凑图标按钮
  - `h_row`（32 px）：标准列表行高
- **布局宽度**：`sidebar_w`（232 px）展开态，`sidebar_w_collapsed`（48 px）导航与会话的纯图标窄栏。
- **圆角阶梯**：
  - `r_4`：小控件（≤ 24 px）、复选框
  - `r_6`：紧凑内层控件与表格单元格
  - `r_8`：常规控件（26–32 px）、列表行、菜单行、卡片
  - `r_12`：浮层表面（菜单、下拉列表、弹窗、Toast）
  - 嵌套圆角法则：`内圆角 = 外圆角 - 内边距`
  - `R_FULL`：胶囊标签与进度条
- **遥测与装饰尺寸**：`h_bar`（44 px 顶栏）、`status_dot`（8）、`metric_dot`（6）、`metric_tile_h`（118）、`sparkline_h`（42）/ `sparkline_stroke`（1.5）、`nav_accent_w/h`（3/16）、`border_1`（1）；默认窗口 `window_default_w/h`（1080×720）。

## 4. 字体语义阶梯（`theme::type_*`）

| 语义角色 | 辅助函数 | 样式 |
| --- | --- | --- |
| 页面标题 | `type_page_title` | 24 px Semibold |
| 窗口 / 主标题 | `type_window_title` | 20 px Semibold |
| 分区标题 | `type_page_section` | 15 px Semibold |
| 侧边栏分组头 | `type_nav_group` | 14 px Semibold |
| 正文 | `fs_14`（默认） | 14 px Regular（强调使用 `FW_STRONG` Semibold） |
| 卡片标题 | `type_card_heading` | 13 px Semibold，`text_muted` |
| 紧凑信息 | `type_dense` | 13 px Regular |
| 详情 / 说明 | `type_detail` / `type_caption` | 12 px |
| 微型 / 图表标签 | `fs_11` | 11 px Regular（监控页高密度标签） |
| 主指标数字 | `type_metric_hero` | 28 px Semibold |
| 等宽 / 遥测数字 | `type_mono` | 系统等宽字体（Windows 为 Cascadia Mono），12 px —— **强制用于**显存、生成速度 tok/s、延迟、端口、路径、SHA-256 与引擎日志 |

## 5. 层级阴影（Elevation）

- `elev_2`：抬升的主内容面（`paper`）
- `elev_thumb`：分段控件激活滑块

*（其余层级——菜单、Tooltip、弹窗——待对应控件落地后再新增。）*

## 6. 核心组件清单（`crates/ui/src`）

已建成：

- **`components`**：`Button`（Primary / Standard / Subtle / Danger 变体；尺寸阶梯）、`Card`、`NavItem`（侧边栏导航项）、`StatusPill`、分段选择器（`SegmentOption` + `segmented_track`）
- **`text_input`**：`TextInput`（可编辑等宽输入框，支持剪贴板粘贴）
- **`metrics`**：`Sparkline` 与 `MetricTile`（Argus 风格实时遥测组件，GPUI 原生矢量折线图 + 独立 `metric_*` 语义色）

待建设（仅在对应功能需要时新增）：`Switch`、`Checkbox`、`Dropdown`、`MenuRow`、`Dialog` + `DialogButtons`（取消在左，动词命名的主操作/危险操作在右）、`Keycap`、`Toast`

## 7. 应用主布局蓝图

- **左侧竖排导航栏**：页面导航（工作台 / 模型 / 对话 / 监控 / 设置）+ 底部紧凑运行状态胶囊（显示当前模型与 `127.0.0.1:15554`）。
- **右侧抬升主内容面**：当前视图的标题栏、主操作栏与分组 `Card` 区域。
- **非阻塞反馈**：下载、引擎启动、模型加载均以内联进度条 + 实时日志尾流呈现，绝不冻结页面切换。
