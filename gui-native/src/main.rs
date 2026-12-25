//! 天演原生桌面客户端（GPUI）。
//!
//! 天演唯一的桌面客户端（GPUI 原生）：连同一个内嵌 axum server，
//! 与后端走同一套 HTTP/SSE 协议（前两代壳 tauri / Web 端均已下线）。
//!
//! 当前进度：**11 个一级入口全部实现**（会话 / 文件 / 技能 / 子智能体 / 工具 /
//! 知识 / 记忆 / 审批 / 定时任务 / 洞察 / 设置），另有内建 GUI 自动化端口
//! （ADR-052）：`TIANYAN_GUI_AUTOMATION_PORT` 设置时监听本机回环，供 agent 读
//! 界面状态、触发语义动作，取代「DPI 抓屏 + 坐标点击」的进程外验证。
//!
//! 系统集成：通知（`notify.rs`）/ 托盘（`tray.rs`）/ 全局快捷键（`hotkey.rs`）
//! 已具备；内建截图在 `--features screenshot` 构建里可用（`ClientApp::screenshot_to`）。
//!
//! 未完成：updater 编排 / MSI 代码签名。

#![recursion_limit = "512"]
// 发布构建**不要**控制台窗口。
//
// 不加这行时 exe 的 PE subsystem 是 Console（实测 Subsystem=3），于是：
// - MSI 装的发布版双击 → 先弹一个黑窗口，再出主窗口（用户看到的就是「图标出现又消失」）；
// - debug 版从终端启动更明显：控制台窗口比主窗口早约 0.9 秒出现
//   （实测时间线：1.71s 可见控制台 → 2.56s 主窗口）。
//
// debug 特意保留 console subsystem：`println!` 是启动路径最快的观测手段，
// 而 GUI subsystem 下 stdout 无处可去。所以只在 release 切。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use futures::StreamExt as _;
use gpui_kit::component::input::{InputState, TextareaState};
use gpui_kit::component::theme::{Theme, ThemeMode};
use gpui_kit::component::Root;
use gpui_kit::ListState as GpuiListState;
use gpui_kit::*;
use std::rc::Rc;

mod api;
mod app;
mod automation;
mod chat;
mod composer;
mod composer_ui;
mod dialogs;
mod format;
mod hotkey;
mod msg;
mod notice;
mod notify;
mod pages;
mod scroll_diag;
mod sessions;
mod single_instance;
mod tasks;
mod theme;
mod tray;
mod types;
mod widgets;

// 子模块的 item `pub(crate) use` 回根：其他模块 `use crate::*;` 取全名。
// ⚠️ 外部 use（`gpui_kit::*` 等）保持**私有**——gpui 也导出 `View` /
// `AppRef` / `colors`，一旦 `pub(crate) use gpui_kit::*` 就会让 `crate::View`
// 变成双来源，子模块 `use crate::View` 直接 ambiguous（实测踩到）。
pub(crate) use api::*;
pub(crate) use composer_ui::{ComposerEvent, ComposerState};
pub(crate) use format::*;
use msg::AppRef;
pub(crate) use msg::*;
use theme::colors;
pub(crate) use theme::*;
use types::View;
pub(crate) use types::*;

pub(crate) const SERVER_HOST: &str = "127.0.0.1";
pub(crate) const PREFERRED_PORT: u16 = 3000;
/// 消息分页**基准量**（`?base=`）—— 与 vite `use-session-history.ts` 的 `PAGE_SIZE`
/// 同值，**不要为了「一轮消息多」而加大它**。
///
/// 为什么 50 就够（这条是 vite 版积累的关键细节）：页边界**不由前端保证**，
/// 而是**服务端对齐到 user 消息**——`SessionService::get_messages_page` 取完
/// 窗口后会从「窗口内由远及近第一条 `user`」起截；窗口内没有 user 时向前找最近
/// 一条更早的 user 并**重新取完整一段**（不是补一条）。所以：
/// - 页首恒为 user 消息 → 工具调用与结果**不会被分页切开**（没有孤儿工具卡）；
/// - 一轮即使有 68 条（一步一条 assistant，ADR-002），也会整轮落在同一页里
///   （返回条数可以 > 50，`limit` 只是基准窗口）；
/// - 同时避免「user 消息太近、一页占不满屏」。
///
/// 前端要做的只有一件事：**永远按 `next_before_seq` 当游标**，别自己数条数。
pub(crate) const MESSAGE_BASE: usize = 50;

/// 前插累积的硬上限：超过就不再往上加载（提示已到上限）。
///
/// 不是性能闸门（列表是虚拟化的，只布局可见项），而是防「一路滚到 5000 条」
/// 那种极端内存占用。
pub(crate) const MAX_LOADED_MESSAGES: usize = 600;
/// 左栏初始可见会话数（1.2.17 起是全局时间线：不是「每组 3 条」而是「首屏 12 条」）
pub(crate) const SESSIONS_INITIAL_VISIBLE: usize = 12;
/// 「查看更多」单次要展开的条数（`SESSIONS_LOAD_STEP`）
pub(crate) const SESSIONS_LOAD_STEP: usize = 10;
/// 已打开会话集合上限（超出丢弃最早打开的；当前会话永不被丢）。
///
/// 1.3.1 删掉顶部 Tab 条后不再渲染，但集合本身仍决定 parked 快照的 LRU 上限。
pub(crate) const MAX_SESSION_TABS: usize = 8;

/// 逐帧探针快照：`(item_ix, offset_in_item, 消息条数, 列表项数, 视口高, 上滚标志)`。
///
/// 抽成别名是因为它作为 `Cell<Option<...>>` 的载荷出现，直接内联 tuple 会触发
/// clippy 的 `type_complexity`（仓库门禁跑 `--all-targets`，不留新告警）。
///
/// 「消息条数」与「列表项数」都要记：两者不一致时虚拟列表按错位的高度布局，
/// 表现就是「内容在数据里、界面上一片空白」——那是另一类根因，靠这一列能一眼看穿。
pub(crate) type ScrollProbeKey = (usize, i32, usize, usize, i32, bool);

struct ClientApp {
    /// 左栏派生行（会话 / 查看更多）：由 `rebuild_session_rows` 从
    /// `sessions_data` + 搜索词 + 展开计数 + 选中态 + 任务角标重新算出
    pub(crate) session_rows: Vec<SessionListRow>,
    /// 会话原始数据（左栏的真相源；`session_rows` 是按搜索/展开/选中态**派生**的行）
    pub(crate) sessions_data: Vec<SessionRow>,
    /// 「查看更多」累计额外展开的条数（全局一条时间线，不再按组记）
    pub(crate) sessions_shown: usize,
    /// 左栏搜索词（匹配标题与工作目录；空 = 不过滤，且**搜索时不折叠**）
    pub(crate) session_query: String,
    /// 左栏是否处于「已归档」视图（ADR-061；`false` = 主列表）。
    ///
    /// 视图互斥：服务端两个列表分开返回，`sessions_data` 只装当前视图那一份。
    pub(crate) session_archived_view: bool,
    /// 左栏搜索输入框实体（`InputState` 的当前值即 `session_query` 的来源）
    pub(crate) session_search: Entity<InputState>,
    /// 左栏当前鼠标悬停的会话 id —— 行内的「重命名 / 删除」只在悬停时出现
    /// （对齐 Web 版 `hoveredSession === session.id` 的口径）
    pub(crate) hovered_session: Option<String>,
    /// 全量后台任务（会话角标聚合用；面板展示的是按当前会话过滤后的 `tasks`）
    pub(crate) all_tasks: Vec<TaskRow>,
    // 消息区折叠状态已迁入 `SessionData`（每会话一份 `Rc<RefCell<..>>`）
    /// 子智能体（角色）列表 / 统计 / 详情
    pub(crate) roles: Vec<RoleRow>,
    pub(crate) roles_stats: RolesStats,
    /// 搜索关键词（输入框实体在 `roles_search`）
    pub(crate) roles_query: String,
    pub(crate) roles_search: Entity<InputState>,
    /// 选中的角色名与其详情
    pub(crate) roles_selected: Option<String>,
    pub(crate) role_detail: Option<RoleDetail>,
    /// 角色页状态行（加载中 / 操作结果）
    pub(crate) roles_status: String,
    /// 角色操作结果提示（回退/退役后的一行反馈）
    pub(crate) roles_action_msg: Option<String>,
    /// 工具页：工具目录（`GET /api/v1/tools`，与 LLM 收到的 tools 列表同源）
    pub(crate) tools: Vec<ToolRow>,
    /// 工具页：搜索关键词（输入框实体在 `tools_search`）
    pub(crate) tools_query: String,
    pub(crate) tools_search: Entity<InputState>,
    /// 工具页：选中的工具名（None = 未选，右侧显示引导）
    pub(crate) tools_selected: Option<String>,
    /// 技能页：学习方法论技能（`GET /api/v1/skills` 中 `category == "custom"` 的那批）
    pub(crate) skills: Vec<SkillRow>,
    /// 技能页：技能使用统计（`GET /api/v1/skills/stats`；失败不阻塞面板）
    pub(crate) skill_stats: Vec<SkillStatRow>,
    /// 技能页：累计调用次数（0 = 不显示统计条与排行）
    pub(crate) skills_total_calls: u64,
    /// 技能页：搜索关键词（输入框实体在 `skills_search`）
    pub(crate) skills_query: String,
    pub(crate) skills_search: Entity<InputState>,
    /// 技能页：选中的技能 id
    pub(crate) skills_selected: Option<String>,
    /// 技能页：选中技能的完整 markdown 内容（详情接口按需拉）
    pub(crate) skill_content: Option<String>,
    /// 技能页：选中技能的附件清单（真包才有；旧形态为空 → 页面退化为两栏）
    pub(crate) skill_files: Vec<SkillFileRow>,
    /// 技能页：当前打开查看的附件路径（`None` = 看入口正文）
    pub(crate) skill_open_file: Option<String>,
    /// 技能页：当前打开附件的正文（`None` = 加载中/失败）
    pub(crate) skill_file_body: Option<String>,
    /// 技能页状态行（加载/失败提示）
    pub(crate) skills_status: String,
    /// 定时任务页：任务列表（`GET /scheduled-tasks`，ADR-024 间隔制）
    pub(crate) sched_tasks: Vec<SchedTaskRow>,
    /// 定时任务页：新建表单是否展开
    pub(crate) sched_form_open: bool,
    /// 定时任务页：正在编辑的任务 id（`None` = 新建；表单与新建共用，按钮文案
    /// 与提交端点由它分派 —— 这是「只能新建、不能改」缺失的那一半状态）
    pub(crate) sched_editing: Option<String>,
    /// 定时任务页：表单里的「启用 / 停用」（仅编辑态显示并提交——新建总是启用）
    pub(crate) sched_enabled_form: bool,
    /// 定时任务页：表单选中的间隔预设（秒；`0` = 自定义，读 `sched_custom_secs`）
    pub(crate) sched_preset: u64,
    /// 定时任务页：表单输入框（名称 / 自定义秒 / 工作目录 / 指令）
    pub(crate) sched_name: Entity<InputState>,
    pub(crate) sched_custom_secs: Entity<InputState>,
    pub(crate) sched_workspace: Entity<InputState>,
    pub(crate) sched_prompt: Entity<TextareaState>,
    /// 定时任务页：重复方式（间隔 / 每天 / 每周 / 一次性）
    pub(crate) sched_mode: SchedMode,
    /// 定时任务页：时刻输入（`HH:MM` 或 `YYYY-MM-DDTHH:MM`，随 `sched_mode`）
    pub(crate) sched_at: Entity<InputState>,
    /// 定时任务页：每周模式选中的星期（ISO 1..7）
    pub(crate) sched_days: Vec<u8>,
    /// 定时任务页：错过策略（**定点任务选「错过跳过」**，否则重启会在错误时刻补跑）
    pub(crate) sched_missed: SchedMissed,
    /// 定时任务页：窗口内补跑的小时数（`SchedMissed::Within` 用）
    pub(crate) sched_grace: Entity<InputState>,
    /// 定时任务页状态行（创建/删除结果）
    pub(crate) sched_status: String,
    /// 记忆页：全部记忆条目（`GET /memory`，已聚合 memory/ + user/ + agent/patterns）
    pub(crate) memories: Vec<MemoryRow>,
    /// 记忆页状态行
    pub(crate) memories_status: String,
    /// 记忆页：选中的记忆 uri
    pub(crate) memory_selected: Option<String>,
    /// 记忆页：左栏选中的类目键（`命名空间/目录`，如 `memory/cases/failed_tasks`）。
    /// `None` = 未选过，渲染时落到第一个类目。
    pub(crate) memory_selected_cat: Option<String>,
    /// 记忆页：L2 全文是否展开（默认收起——L0/L1 才是浏览主视图）
    pub(crate) memory_detail_open: bool,
    /// 洞察页：总览统计（`GET /stats`：技能/工具/文档/搜索四个追踪面）
    pub(crate) insight_stats: Option<InsightStats>,
    /// 洞察页：模型用量总计与分组（`GET /usage/stats?days=N`）
    pub(crate) usage_total: Option<UsageTotal>,
    pub(crate) usage_grouped: Vec<UsageGroup>,
    /// 按天用量序列（设置页折线图）。**已补零**：连续日期，没调用的那天是 0。
    pub(crate) usage_series: Vec<UsageDay>,
    pub(crate) usage_days: i64,
    /// 洞察页：调度器状态（`GET /scheduler/status`）
    pub(crate) scheduler_running: bool,
    pub(crate) scheduler_executing: Option<String>,
    pub(crate) sched_status_tasks: Vec<SchedStatusRow>,
    /// 洞察页状态行
    pub(crate) insights_status: String,
    /// 审批页：工作流配置摘要（`GET /approval/status` 的 `config`）
    pub(crate) approval_mode: String,
    pub(crate) approval_auto: bool,
    pub(crate) approval_timeout: u64,
    pub(crate) approval_max_pending: u64,
    pub(crate) approval_prompt_cmds: Vec<String>,
    pub(crate) approval_rules: Vec<ApprovalRuleRow>,
    /// 审批页：待用户确认的操作指纹（「询问用户」降级链路，agent loop 追问中）
    pub(crate) pending_confirmations: Vec<String>,
    pub(crate) confirmed_action_count: usize,
    /// 审批页：审计记录（后端倒序 50 条，界面显示前 20）
    pub(crate) approval_history: Vec<ApprovalHistRow>,
    /// 审批页状态行
    pub(crate) approvals_page_status: String,
    /// 知识页：当前 tab（0 = 浏览 / 1 = 导入 / 2 = 搜索）
    pub(crate) kb_tab: u8,
    /// 知识页·浏览：当前目录（相对知识根，空 = 根）
    pub(crate) kb_path: String,
    pub(crate) kb_entries: Vec<KbEntryRow>,
    /// 知识页·浏览：选中的条目 uri 与读到的内容（`(level, content)`）
    pub(crate) kb_selected: Option<String>,
    pub(crate) kb_content: Option<(String, String)>,
    /// 知识页状态行（浏览/导入/搜索共用一行）
    pub(crate) kb_status: String,
    /// 知识页·导入：路径与分类输入框、每文件结果
    pub(crate) kb_ingest_path: Entity<InputState>,
    pub(crate) kb_ingest_category: Entity<InputState>,
    pub(crate) kb_ingest_results: Vec<(String, String)>,
    /// 知识页·导入：**内嵌文件浏览器**的当前目录、条目与状态
    ///
    /// 不用系统文件对话框：那是 OS 级模态框，自动化端口既点不到也看不到
    /// （`/state` 里没有它的位置）。内嵌浏览器由 GPUI 自绘，可点、可断言。
    pub(crate) kb_browse_dir: String,
    pub(crate) kb_browse_entries: Vec<KbBrowseEntry>,
    pub(crate) kb_browse_status: String,
    /// 是否显示点开头的隐藏条目（默认关：项目根目录十几个 `.git`/`.cargo`/`.vscode`
    /// 会把第一屏占满，真正想选的文件要滚几屏 —— 选文件的场景下这是纯噪音）
    pub(crate) kb_show_hidden: bool,
    /// 文件选择弹窗里的过滤词（名字包含即匹配；空 = 不过滤）
    pub(crate) kb_pick_query: String,
    pub(crate) kb_pick_search: Entity<InputState>,
    /// 已勾选待导入的文件（完整路径，保持勾选顺序）
    pub(crate) kb_picked: Vec<String>,
    /// 知识页·搜索：查询输入框与结果
    pub(crate) kb_search: Entity<InputState>,
    pub(crate) kb_results: Vec<KbSearchRow>,
    /// 目录选择器：当前浏览目录（绝对路径；浏览根时为「浏览根」）
    pub(crate) picker_current: String,
    /// 目录选择器：上级目录（None = 已在浏览根）
    pub(crate) picker_parent: Option<String>,
    /// 目录选择器：子目录 `(名称, 完整路径)`
    pub(crate) picker_entries: Vec<(String, String)>,
    /// 目录选择器状态行
    pub(crate) picker_status: String,
    // 文件页（工作区根 / 当前目录 / 条目 / 打开的文件 / diff 面板）已迁入
    // `SessionData`：它们按会话绑定的工作目录解析，属"会话事实"而非视图瞬态
    /// 反向弱引用：`gpui_list` 的渲染闭包只能拿 `&mut App`，点击折叠块时要
    /// 回写 view 状态 → 与旧 `SessionsDelegate` 同一手法
    pub(crate) app_ref: AppRef,
    /// 当前打开的模态对话框（删除确认 / 重命名）
    pub(crate) dialog: Option<Dialog>,
    /// 放大查看的用户消息图片（点击图片打开全屏遮罩；None = 未打开）
    pub(crate) zoomed_image: Option<std::sync::Arc<gpui_kit::Image>>,
    /// 待发送的图片（data URL 列表）：Ctrl+V 贴图进来，发送后清空
    pub(crate) composer_images: Vec<String>,
    /// 每会话一个**输入框实体**（`Entity<TextareaState>`）：光标位置、选区、undo
    /// 历史、IME 状态都随会话独立。
    ///
    /// 演进：早先切会话直接丢内容（写长 prompt 最容易踩），后来用
    /// `drafts: HashMap<id, (文本, 图片)>` 手工存/取**文本**——功能是对的，但光标/
    /// 选区/undo 仍然共享（因为底下只有一个 `self.input` 实体），而且「先存旧键、
    /// 再读新键」那套手工搬运最容易写错（实测踩过自存自读、空键桶两个 bug）。
    /// 现在改成「每会话一个实体」：切走时把句柄存进 `inputs`，切回时换回来——
    /// 文本/光标/undo 一次到位，不再手工搬运。
    ///
    /// 与 `parked` 同构：最近使用的在末尾（LRU），上限 [`MAX_PARKED_SESSIONS`]。
    pub(crate) inputs: Vec<(Option<String>, Entity<ComposerState>)>,
    /// 哪些会话**当前有轮在跑**（`turn_state` 事件驱动，含非当前会话）。
    ///
    /// 为什么需要它：`streaming` 只是「**当前**会话在跑」的渲染态，切走时会被
    /// 重置。切回时若只看它，按钮就从「停止」退回「发送」——即使服务端这一轮
    /// 还在生成（用户实测：会话进行中切走再切回，按钮不再是停止）。`turn_state`
    /// 事件本身带 `session_id`，因此在**会话过滤之前**记一份全量集合，切回时
    /// 按 id 恢复即可，不必新增查询端点。
    pub(crate) running_sessions: std::collections::HashSet<String>,
    /// 是否正在把事件应用到**非当前会话**（`apply_event_offline`）。
    ///
    /// 它只承担一件事：把「改动当前视图」的副作用关掉 —— 列表状态、滚动、测量缓存、
    /// 状态行、上下文环都属于**当前会话这一个视图**，别的会话的事件不该动它们。
    ///
    /// **数据写入不靠它**：数据按 `sid` 写进各自的 `SessionData` 槽（见 `session_state`），
    /// 所以这里即使判断错了也只会少一次视觉刷新，不会写错会话。
    ///
    /// 名字保留 `offline` 的历史含义会误导（它跟断网无关）——这里已改名为
    /// `applying_background`。
    pub(crate) applying_background: bool,
    /// 「Enter 发送」的 `InputEvent::PressEnter` 订阅句柄。
    ///
    /// ⚠️ **必须跟着 `self.input` 走**：输入框是**每会话一个实体**（期 2 实体化），
    /// `restore_input` 在找不到该会话的实体时会新建一个 —— 早先订阅只在
    /// `ClientApp::new` 里挂一次、挂在启动时那一个实体上，于是「重启天演」或
    /// 「打开一个从没打开过的会话」之后，`PressEnter` 照常 emit（所以回车照样换行）
    /// 却**没有任何订阅者**（所以不发送）。用户实测「重启后回车只换行、发不出去」
    /// 就是这个，而所有自动化测试都是"空库冷启动、不换实体"，因此一路全绿。
    pub(crate) submit_sub: Option<gpui_kit::Subscription>,
    /// 上面那份订阅挂在**哪个**输入框实体上（`None` = 待补挂）。
    ///
    /// 用于每帧兜底：`self.input` 换了实体（新建）而没走到有窗口的重绑路径时，
    /// `render` 里的 `ensure_composer_submit` 靠这个比较来补挂。
    pub(crate) submit_for: Option<gpui_kit::EntityId>,
    /// 已订阅的会话集合（ADR-029 resident 语义：打开过就保持订阅，切回零延迟）。
    ///
    /// **断线重连后必须整集重放**（服务端订阅态随连接一起丢失）—— 服务端收到订阅
    /// 会推一帧快照（`type=snapshot`：历史 + cursor + 轮状态权威值），前端据此
    /// replace 窗口。这就是「断线期间丢了事件也能自己收敛」的唯一兜底，
    /// 此前 native 一次都没调用过订阅端点，所以丢事件只能重启应用（用户实测）。
    pub(crate) subscribed_sessions: std::collections::HashSet<String>,
    /// 事件流当前是否已连接（`/state` 的 `events.connected`，断线横幅的数据源）。
    pub(crate) events_connected: bool,
    /// 事件流的**代际号**：这条连接每建立一次（含断线重连）就 +1。
    ///
    /// 用途只有一个，但是决定性的：切回会话时判断「本地投影还能不能当权威内容用」
    /// （见 `RestoreOutcome`）。同一代之内，切走期间的事件都由
    /// [`Self::apply_event_offline`] 写回该会话自己的快照 —— 一条不少；跨代就有了
    /// 缺口（断线期间服务端推的事件根本到不了客户端），快照会永久停在旧位置，
    /// 只能重新拉一页。
    ///
    /// 为什么不能只靠 `events_connected`：它在「重新连上」之后立刻回到 `true`，
    /// 而那一刻**断线期间的增量已经不可恢复**——代际号才能区分「一直活着」与
    /// 「断过又接上了」。
    pub(crate) stream_epoch: u64,
    /// 最近一次草稿恢复走的哪条路（诊断用，进 `/state` 的 `usage.draft_restore_path`）。
    ///
    /// `"window"` = 真实点击路径（`on_click` 把 `&mut Window` 直接传下来）；
    /// `"handle"` = 自动化/后台路径（经 `window_handle.update`）；
    /// `"handle-failed: …"` = 那条路失败（同时会弹错误 toast）。
    ///
    /// 为什么需要它：`on_click` 里二次借用同一个窗口会失败，而自动化路径**不在**
    /// 借用中——两条路的差异只有在这里才看得见（用户实测复现、自动化不复现）。
    pub(crate) draft_restore_path: String,
    /// 切走会话时 park 下来的视图状态（**最近使用的在末尾**，天然 LRU）。
    ///
    /// 键 = `Option<String>`：`Some(id)` 是已落库会话，`None` 是还没发首条消息的
    /// 「新会话」——后者同样有主屏/输入/面板状态，不能因为没 id 就丢掉。
    /// 上限 [`MAX_PARKED_SESSIONS`]，超出丢最久未用的（丢了只是退回「重拉 + 滚到底」
    /// 的旧行为，不会错）。
    pub(crate) parked: Vec<(Option<String>, SessionSnapshot)>,
    /// 每会话的**服务端事实**（key = 会话 id；空串 = 还没落库的新会话）。
    ///
    /// 与 `parked`（视图态快照）的分工：数据留在这里、切会话**不搬**；切走存 / 切回取
    /// 的只有滚动位置与测量缓存这些视图态。
    ///
    /// key 用 `String` 而不是 `Option<String>`：读路径（渲染每帧）要能零分配地查
    /// `data()`，`HashMap<String, _>::get(&str)` 直接可用。
    ///
    /// **上界** = `MAX_PARKED_SESSIONS` + 当前会话 + 空串槽：淘汰与 `parked` 快照
    /// 成对进行（见 `park_view_state` 的 LRU 段），所以这里不需要自己的淘汰逻辑。
    /// 键集合恒 ⊆ {当前, 空串} ∪ parked 的键 —— 只有「已经 park 过的会话」才会
    /// 被写入（后台事件与快照帧都先判 `parked` 里有没有它）。
    pub(crate) session_state: std::collections::HashMap<String, SessionData>,
    /// [`Self::data`] 在槽位缺失时的只读兜底 —— 渲染路径不能因为一个缺失的槽位
    /// 整体空白，也不该在渲染里 unwrap。
    pub(crate) empty_data: SessionData,
    // 消息（列表 / 条数 / 上滚游标 / has_more / 加载中 / 标题 / 加载世代）已迁入
    // `SessionData`：它们是**服务端事实**，按会话分区后切会话不再搬
    /// 首次启动引导：`GET /config/status` 报 `configured=false` 时置真，
    /// render 走全屏引导页（`pages/setup.rs`）而不是主界面。
    pub(crate) needs_setup: bool,
    /// 用户点过「仍然进入应用」—— 不再拦（配置误判时的逃生舱）
    pub(crate) setup_dismissed: bool,
    /// 右上角瞬时提示栈（错误粘住 10s、普通 4s；同文本去重、最多 5 条）
    pub(crate) notices: Vec<Notice>,
    /// 打开的会话 Tab（浏览器式；按打开顺序，最多 [`MAX_SESSION_TABS`] 个）
    pub(crate) open_tabs: Vec<String>,
    /// 新会话待绑定的工作目录（「＋新目录」设置）：随首条消息以
    /// `working_directory` 下发，服务端建会话时固化（目录不存在则不绑定）
    pub(crate) new_session_workspace: Option<String>,
    /// 重命名输入框：打开对话框时**新建**一个实体（`InputState` 没有公开的
    /// `set_value`，复用旧实体无法回填原标题，只能每次新建）
    pub(crate) dialog_input: Option<Entity<InputState>>,
    /// gpui 原生变高虚拟列表的状态（只有可见项会被 render）
    pub(crate) msg_list_state: GpuiListState,
    /// 逐帧探针的上一帧快照：`(item_ix, offset, 条数, 视口高, 上滚标志)`。
    ///
    /// 只在 `scroll_diag` 开启时使用（见 `render`）：滚动缺陷的现场是「用户没动手，
    /// 位置却变了」的那一帧，所以探针要记录**变化**而不是每帧全量。
    pub(crate) scroll_probe: std::cell::Cell<Option<ScrollProbeKey>>,
    /// 最近一次布局得到的消息区视口高度。
    ///
    /// 新建 `ListState` 时把它预置进去（`seed_viewport_height`），否则首帧
    /// `request_layout` 会拿 `overdraw`（1200px）当视口高，「贴底」被算成
    /// 「内容高 − 1200」，视口顶部比真实底部高 660px，下一帧才修正 ——
    /// 用户看到的就是「第一次打开会话时闪一下」。
    pub(crate) last_viewport_h: Pixels,
    /// 用户是否上滚看历史了（滚动监听维护，**快照旁路用**）。
    ///
    /// ⚠️ 它**不是**跟随判定的来源：那个只看引擎（[`ClientApp::follows_tail`]）。
    /// 这里留一份纯为了 `park` / `restore` 与自动化 `/state` —— 它们需要一个可存进
    /// 快照、可被外部读到的普通布尔（`ListState` 本身不可序列化）。
    /// `true` = 用户滚离了底部；`false` = 在尾部。
    pub(crate) msg_scrolled_up: Rc<std::cell::Cell<bool>>,
    /// 消息列顶部此刻是否正显示「↑ 加载更早」浮层（渲染时写入，滚动监听读）。
    ///
    /// 用途：滚轮事件不再无条件重渲染整列，只有「按钮该出现/该消失」翻转时才
    /// `cx.notify()`——每次滚轮都重渲染（含 overdraw 内的项）会让滚动发涩。
    pub(crate) older_btn_shown: std::cell::Cell<bool>,
    pub(crate) status: String,
    pub(crate) port: u16,
    pub(crate) session_count: usize,
    /// 当前选中会话 id —— 事件路由键：只渲染本会话的 `chat_stream` 增量
    pub(crate) current_session: Option<String>,
    /// 输入框（自研 `ComposerState`：行内文件 chip + 键盘 / IME / 选区 / 撤销都在里面）
    pub(crate) input: Entity<ComposerState>,
    /// 是否有轮在跑（`turn_state` 驱动，同时闸住重复发送）
    pub(crate) streaming: bool,
    /// **服务端权威**的轮状态（`turn_state` 事件 / 快照帧的 `turn.state`）。
    ///
    /// 为什么必须与 `streaming` 分开（vite 同构，这也是「vite 没这个毛病」的原因）：
    /// - `streaming` = **本地**视角：`send_text` 置真，收到本轮的 assistant 权威消息
    ///   （ADR-031 增量即终版）或 `error` 才置假；
    /// - `turn_running` = **服务端**视角：轮开始/结束由 `turn_state` 与快照帧给出。
    ///
    /// 早先两者**挤在同一个 `streaming` 字段里**，后到的覆盖先到的。实测的翻车：
    /// 服务端收尾时 `turn_state(idle)` 与 assistant 消息边界**走两条不同的投递路径**
    /// （前者经统一转发器，后者直投广播），顺序不保证 —— 抓包实测 idle 先到、
    /// `message` 边界后到。于是界面在内容还在路上的那段时间里先回成「发送」，
    /// 用户误判本轮已结束（实际工具结果与正文随后才补齐）。
    ///
    /// 现在按钮 = `streaming || turn_running`（vite `isStreaming || turnRunning`
    /// 同口径）：任一说「在跑」就是跑，谁也不能把另一个覆盖掉。
    pub(crate) turn_running: bool,
    /// 待回填到输入框的文本（异步结果 → 编辑器）。
    ///
    /// 为什么需要这样一个槽位：`set_value` 需要 `&mut Window`，而回退等异步回调里
    /// 只有 `&mut App`。写进这里，由下一次 `render`（一定有窗口）落进编辑器。
    /// 首个用例：回退后把被回退的用户输入放回输入框。
    pub(crate) pending_composer_text: Option<String>,
    /// 当前视图
    pub(crate) view: View,
    /// 设置页：模型列表（`GET /api/v1/config/models`）
    pub(crate) models: Vec<ModelRow>,
    /// 设置页状态行（切换结果 / 错误）
    pub(crate) settings_status: String,
    /// 设置页状态行是否为错误（决定用 `--color-error` 还是次级文字色）
    pub(crate) settings_error: bool,
    /// 设置页当前二级栏目（与 vite `SettingsPanel` 的 `activeTab` 同口径）。
    pub(crate) settings_tab: SettingsTab,
    /// `GET /api/v1/config` 返回的 `config` 段原文。
    ///
    /// 设置页大多数栏目（存储/Agent/安全/日志/记忆/检索/MCP/Web）目前**只读展示**
    /// 这几段配置——写路径要逐个字段确认语义（`PUT /config` 是整份替换），一次全做
    /// 会把回归面摊太开。留原始 JSON 是为了「配置里有的字段都能看到」，不必为每个
    /// 字段在 GUI 侧建模。
    pub(crate) raw_config: Option<serde_json::Value>,
    /// 模型下拉是否展开
    pub(crate) model_menu_open: bool,
    // 会话级模型 / 思考强度已迁入 `SessionData`（会话头的服务端事实，按会话分区）
    /// 思考强度下拉是否展开
    pub(crate) thinking_menu_open: bool,
    /// 「本次按下的起点落在某个浮层触发按钮上」——**只服务于浮层的点外关闭**。
    ///
    /// 时序：根上的一次捕获监听先把它清零（每次按下都重置），触发按钮的捕获监听在
    /// 命中自己时置真，浮层的 `on_mouse_down_out` 再据此判断「这一下是按在按钮上」，
    /// 于是不关面板、留给按钮自己的 `on_click` 去 toggle。
    ///
    /// ⚠️ 不能让按钮直接在捕获阶段 `stop_propagation()`：gpui 的 `on_click` 依赖
    /// **同一次按下的冒泡阶段**写入 `pending_mouse_down`（见 `elements/div.rs` 的
    /// `on_mouse_event` 注册），捕获阶段一停，冒泡整段被跳过，`on_click` 永远不触发
    /// ——实测症状是「按钮彻底点不动」。
    pub(crate) popover_trigger_pressed: bool,
    /// 压缩进行中（按钮禁点 + 文案「压缩中…」）
    pub(crate) ctx_compressing: bool,
    /// 统计行动画世代号：新值到达时 +1，旧动画任务见世代不符即自行退出（顶掉而不是叠加）。
    pub(crate) usage_anim_epoch: u64,
    /// 首开正在等快照帧的会话（首屏由订阅帧喂，见 `open_session` 的 Miss 分支）。
    ///
    /// 收到该会话的快照帧就移出集合；超过 `SNAPSHOT_FIRST_FRAME_TIMEOUT_MS` 还在
    /// 集合里，说明订阅这条链路有问题，由兜底任务回退到 HTTP 拉一页。
    pub(crate) awaiting_snapshot: std::collections::HashSet<String>,
    // 待审批 / 追问（问题 + 已选答案 + 分步 tab）已迁入 `SessionData`
    /// 追问的编辑框（**每问题一个** + 末尾一个「补充信息」框）
    ///
    /// 为什么不是一个共享框：切 tab 只是换显示哪一个，共享框会把上一个问题的草稿
    /// 冲掉（vite 用受控 textarea 数组天然没有这个问题）。实体由
    /// `ensure_clarify_inputs` 按当前问题数补齐。
    pub(crate) clarify_inputs: Vec<Entity<TextareaState>>,
    /// 编辑框实体创建失败的说明（`None` = 一切正常）。
    ///
    /// 存在的意义只有一个：**渲染层不许静默空白**。实体建不起来时卡片上要出现
    /// 「…· 点此启用」的可点占位，否则用户看到的是标题底下一片空白，只会得出
    /// 「这个卡片不能补充信息」的结论（2026-11-22 用户复报）。
    pub(crate) clarify_inputs_error: Option<String>,
    /// 设置页：provider 列表（含 endpoint / api_key，供编辑回填）
    pub(crate) providers: Vec<ProviderRow>,
    /// 设置页：正在编辑的 provider（None = 未打开编辑器）
    pub(crate) editing_provider: Option<String>,
    /// 编辑框：endpoint
    pub(crate) edit_endpoint: Entity<TextareaState>,
    /// 编辑框：api_key
    pub(crate) edit_api_key: Entity<TextareaState>,
    /// 设置页字段引擎：各文本类字段的编辑态（key = 字段表的点路径）。
    ///
    /// GPUI 的编辑态是**实体**，而 render 是 `&self`（不能就地 `cx.new`），
    /// 所以按静态字段表在启动时一次建好（见 `settings::fields::FIELDS`）。
    pub(crate) settings_editors: std::collections::HashMap<&'static str, Entity<TextareaState>>,
    /// 设置页字段引擎：Bool/Enum 的改动（文本/数字直接读编辑器，不入表）。
    pub(crate) settings_dirty: std::collections::HashMap<&'static str, serde_json::Value>,
    /// 设置页字段引擎：保存 / 校验结果（顶部状态行优先显示它）。
    pub(crate) settings_msg: String,
    /// 设置页字段引擎：上面那条是否为错误。
    pub(crate) settings_msg_err: bool,
    /// 设置页字段引擎：当前处于编辑态的那张卡片（= `FieldDef::section`）。
    ///
    /// `None` = 整页只读。**只读态不读编辑器、直接渲染配置值**，所以根本没有
    /// 「回填」这一步——编辑器只在进入编辑时按需灌种子（`start_settings_edit`）。
    /// 这也是老版本「编辑器一片 placeholder、点保存报一串不能为空」的根治：
    /// 那条链（建 26 个编辑器 → 回填 → 标志位 → 校验）在只读态整个不存在了。
    pub(crate) settings_edit_section: Option<&'static str>,
    // ── 设置页「人设」 ──
    /// 人设正文编辑器（`PUT /config/soul` 的内容源）
    pub(crate) soul_editor: Entity<TextareaState>,
    /// 内置默认人设（`GET /config/soul/default`：给「填入默认」与差异提示用）
    pub(crate) soul_default: String,
    /// 是否已加载过人设（成功一次就不再重复拉——重复拉会覆盖用户正在编辑的正文）
    pub(crate) soul_loaded: bool,
    /// 人设栏目的状态行
    pub(crate) soul_msg: String,
    /// 上面那条是否为错误
    pub(crate) soul_msg_err: bool,
    // ── 设置页「MCP」 ──
    /// MCP 服务器列表
    pub(crate) mcp_servers: Vec<McpServerRow>,
    /// 每台服务器的最近一次测试结果（name → 文案；结果在窗口内保留，不落库）
    pub(crate) mcp_test: std::collections::HashMap<String, String>,
    /// MCP 栏目状态行
    pub(crate) mcp_msg: String,
    /// 上面那条是否为错误
    pub(crate) mcp_msg_err: bool,
    /// 新增表单是否展开
    pub(crate) mcp_form_open: bool,
    /// 新增表单：名称
    pub(crate) mcp_name: Entity<InputState>,
    /// 新增表单：命令
    pub(crate) mcp_command: Entity<InputState>,
    /// 新增表单：参数（空格分隔）
    pub(crate) mcp_args: Entity<InputState>,
    /// 新增表单：说明
    pub(crate) mcp_desc: Entity<InputState>,
    // ── 设置页「用量统计」 ──
    /// 分组维度：`model` / `provider`
    pub(crate) usage_group_by: &'static str,
    /// 用量栏目的加载/错误状态
    pub(crate) usage_msg: String,
    // ── 设置页「连接 / 关于」 ──
    /// `/health` 的服务真实信息（版本 / 数据目录 / pid）；`None` = 未探活或探活失败
    pub(crate) health_info: Option<HealthInfo>,
    /// 探活状态行（失败文案）
    pub(crate) health_msg: String,
    // ── 设置页「Agent / 命令执行」 ──
    /// `GET /config/executor` 的**生效** shell 事实（`None` = 未拉取或拉取失败）。
    /// 与 `raw_config` 里的 `executor.shell` 是两件事：配置写 `auto` 时，
    /// 这里是探测命中的那个具体 shell。
    pub(crate) executor_shell: Option<ExecutorShellInfo>,
    /// 生效 shell 的加载状态行（失败文案）
    pub(crate) executor_shell_msg: String,
    // ── 设置页「模型服务」 ──
    /// 提供商/模型增删改的状态行（本栏目独立于整页 `settings_status`）
    pub(crate) models_msg: String,
    /// 上面那条是否为错误
    pub(crate) models_msg_err: bool,
    /// 模型编辑器（新增 / 编辑**共用**）：`None` = 未打开。
    ///
    /// 取代了原先的「新增模型内联表单 + 规格编辑器 + 思考强度面板」三套入口：
    /// 同一模型的全部参数（归属 / 能力 / 用量规格 / 思考强度）在一个模态里改，
    /// 按族（语言 / 嵌入）显示对应字段。
    pub(crate) model_editor: Option<ModelEditor>,
    /// 默认模型下拉的展开态：`None` = 收起（工具条上一行三个下拉）
    pub(crate) prefs_open: Option<crate::pages::settings::model_defaults::PrefKind>,
    /// 模型编辑器：模型名（新增可填；编辑只读）
    pub(crate) edit_model_name: Entity<InputState>,
    /// 模型编辑器：上下文窗口
    pub(crate) edit_model_ctx: Entity<InputState>,
    /// 模型编辑器：单次输出上限（语言族）
    pub(crate) edit_model_out: Entity<InputState>,
    /// 模型编辑器：嵌入输入上限（嵌入族）
    pub(crate) edit_model_input: Entity<InputState>,
    /// 模型编辑器：可用思考档位（语言族）
    pub(crate) edit_model_efforts: Entity<InputState>,
    /// 新增提供商表单是否展开
    pub(crate) prov_form_open: bool,
    /// 新增提供商表单：名称
    pub(crate) prov_form_name: Entity<InputState>,
    /// 新增提供商表单：端点（可留空走预置）
    pub(crate) prov_form_endpoint: Entity<InputState>,
    /// 新增提供商表单：密钥
    pub(crate) prov_form_key: Entity<InputState>,
    /// 新增提供商表单：首个模型名（后端校验要求提供商至少有一个模型，
    /// 所以「新增提供商」必须一次带一个模型，否则 PUT 会被 422 拒绝）
    pub(crate) prov_form_model: Entity<InputState>,
    /// 新增提供商表单：首个模型的能力标签
    pub(crate) prov_form_caps: Vec<&'static str>,
    /// 待确认删除的项：`(kind, provider, model)`；`kind` = `provider` / `model`
    pub(crate) delete_confirm: Option<(String, String, String)>,
    /// 本窗口句柄。
    ///
    /// 自动化端口在 `Context` 里执行动作时**没有 `&mut Window`**，而往输入框插文本
    /// （`TextareaState::insert`）需要它——用句柄现取，让两条路径（真实点击 /
    /// 自动化动作）最后都落到同一个插入 API，不出现第二套插入逻辑。
    pub(crate) window_handle: gpui_kit::AnyWindowHandle,
    /// 最近一次内建截图的结果：`(路径, 宽, 高)`。
    ///
    /// 只在 `--features screenshot` 构建里有意义（该构建下动作会写它）；
    /// 生产构建恒为 `None`，字段本身零开销。
    pub(crate) last_screenshot: Option<(String, u32, u32)>,
}

/// 最多为几个会话保留视图状态快照（LRU）。
///
/// 每个快照持有一份消息 `Rc` + 一份 `ListState`（含每项测量缓存），12 个会话在
/// 实测规模下约几 MB 量级；再多就丢掉最久未用的——丢了只是退回「重拉 + 滚到底」，
/// 不会出错。
pub(crate) const MAX_PARKED_SESSIONS: usize = 12;

/// 一个会话的**服务端事实**（上下文占用 / 用量 / 请求性能…）。
///
/// 与 [`SessionSnapshot`] 的分工：这里是**数据**（服务端给的、或从服务端算出来的），
/// 快照里只留**视图态**（滚动位置 / 测量缓存 / 面板开合这类「用户此刻怎么看」）。
///
/// 为什么要分区：数据只有「当前一份」时，每个异步结果落地都得自己判断「我在写谁」，
/// 漏一个就串台（实测漏了 5 处：回退输入框与快照、追问卡、任务列表、工作区文件页、
/// 绑定目录后的文件树重建）。分区之后写路径一律带 `sid`，**「写当前」这个动作不存在**。
///
/// 逐步迁移：字段按族搬（先用量与上下文、再任务、再交互态、再工作区、最后消息）。
/// 每搬一族就删掉 `ClientApp` 上对应的单字段 —— 留两个副本只会让「写哪一份」重新
/// 变成判断题。
#[derive(Default)]
pub(crate) struct SessionData {
    /// 消息列表（`Rc` 共享：park/restore 时代价是拷指针）
    pub(crate) messages: Rc<Vec<MsgRow>>,
    /// 消息高度缓存（`(seq, role 桶) → 高度 px`）：measure-as-you-scroll 的**尺寸表**。
    ///
    /// 未测量的列表项在上游按 `px(0.)` 计入累计高度，滚轮滚动又是「绝对像素 ⇄ item」
    /// 换算，于是上滚经过「短消息 + 长输出」这种高度差极大的区域时落点会错项，
    /// 等测量完成、累计高度跳变，画面就跳一下（用户实测复现）。官方 `VirtualList`
    /// 文档把这条路线的代价写死为 "scrollbar jumps; scroll position drifts"，
    /// 根治办法是**预先提供每项尺寸** —— 这份缓存就是那份尺寸表。
    ///
    /// 失效规则：按 `seq` 记（全局单调，跨会话不冲突，切会话不必清）；窗口**宽度**
    /// 变化会改变换行行数 ⇒ 整表高度失效，由 `ClientApp` 在宽度变化时清空。
    ///
    /// 键**不是**裸 `seq`：本地占位消息的 `seq` 都是 0（user 与 assistant 两个占位
    /// 会撞在一起），键的口径见 [`msg::MsgHeightKey`]。
    pub(crate) msg_heights: Rc<std::cell::RefCell<std::collections::HashMap<MsgHeightKey, f32>>>,
    /// 记录尺寸表是按哪个**视口宽度**测出来的（0 = 未知）。
    ///
    /// 消息高度依赖换行行数，宽度一变整表失效 —— 不清理的话，滚动定位会拿旧宽度
    /// 的高度当 hint，比"按 0 计"更容易把落点算歪。
    pub(crate) msg_heights_w: Rc<std::cell::Cell<f32>>,
    /// 消息列渲染的**派生值缓存**（时间锚点 / 尺寸表快照 / 分桶兜底值）。
    ///
    /// 见 [`MsgDerived`]：这三份值只跟消息表有关，但渲染每帧都要用 ——
    /// 不缓存就是每帧上千次哈希操作（静置也跑，滚动时更明显）。
    pub(crate) msg_derived: Rc<std::cell::RefCell<MsgDerived>>,
    /// 已加载条数（与 `messages.len()` 同步；标题与「加载更早」判据都用它）
    pub(crate) message_total: usize,
    /// 上滚游标：窗口最早一条的 `seq`（`None` = 到链首）
    pub(crate) oldest_seq: Option<i64>,
    /// 是否还有更早历史（服务端 `has_more`）
    pub(crate) has_more_history: bool,
    /// 「加载更早」请求在飞（防重入）
    pub(crate) loading_older: bool,
    /// 消息区标题（`会话消息（N 条 · 还有更早）`）
    pub(crate) current_title: String,
    /// 消息加载世代号：整页替换 +1，用于作废在飞的旧页请求。
    ///
    /// 按会话记（分区前是全局的）：切 A→B→A 之后 A 的世代没变，在飞的旧页仍能
    /// 正确判定「期间没有别的替换」，不会白丢一页。
    pub(crate) messages_epoch: u64,
    /// 消息内折叠块状态（思考 / 工具参数 / 工具结果 / 子代理活动流 / 压缩点卡片）。
    ///
    /// `Rc<RefCell<..>>` 共享句柄 + 每个会话一份：切走切回不必搬，`borrow_mut`
    /// 直接改（这也是它能在 `&self` 的渲染路径里写入的原因）。
    pub(crate) expand: ExpandRef,
    /// 最近一轮请求的**实时**用量（流式 `usage` 上报写入）
    pub(crate) ctx_live: Option<MsgUsage>,
    /// 流式上报的上下文窗口：模型没声明 `context_length` 时的兜底分母
    pub(crate) ctx_window_live: u64,
    /// 上下文详情面板是否展开（按会话记：切回来仍是展开的）
    pub(crate) ctx_panel_open: bool,
    /// 压缩结果提示：`(是否成功, 文案)`
    pub(crate) ctx_compress: Option<(bool, String)>,
    /// 会话 token 汇总：`(未命中输入, 缓存命中输入, 输出)`；全零时 `None`
    pub(crate) session_usage: Option<(u64, u64, u64)>,
    /// 统计行**动画中间帧**的累计值：`None` = 直接显示 `session_usage`（权威值）
    pub(crate) usage_shown: Option<(u64, u64, u64)>,
    /// 最近一次请求性能：`(ttft_ms, duration_ms, completion_tokens)`
    pub(crate) request_perf: Option<(Option<i64>, i64, u64)>,
    /// 本会话各轮的产出物：`本轮用户消息 id → 变更文件列表`
    ///
    /// 用 `Rc` 装而不是裸 `HashMap`：渲染闭包要把它移进去（`'static`），裸表只能
    /// 每帧 `clone()` 整表深拷贝 —— 一轮几十个文件、几十轮就是每帧上千次字符串
    /// 复制。`Rc` 之后每帧只是一次指针拷贝。写入侧一律 `Rc::make_mut`。
    pub(crate) turn_artifacts: Rc<std::collections::HashMap<String, Vec<ArtifactRow>>>,
    /// 产出物所属工作目录（「打开文件夹 / 默认应用打开」要拼绝对路径）
    pub(crate) artifacts_workdir: Option<String>,
    /// 会话待办（`(status, title)`）
    pub(crate) todos: Vec<(String, String)>,
    /// 会话目标
    pub(crate) goals: Vec<GoalRow>,
    /// 待办/目标窄条是否**展开**。
    ///
    /// 缺省折叠（`derive(Default)` → false）：展开态会占掉消息区高度，条目一多
    /// （实测一次会话攒到 38 条）能把页面遮住。对齐 DSH TodoPanel —— 默认收起，
    /// 进度计数在 header 上直接可读，要看明细再点开；展开后列表另有高度上限 +
    /// 内部滚动（见 `tasks.rs::render_todo_bar`）。
    pub(crate) todo_bar_expanded: bool,
    /// 本会话的后台任务（按 `parent_session_id` 过滤）
    pub(crate) tasks: Vec<TaskRow>,
    /// 任务面板是否折叠（折叠成 36px 竖条）
    pub(crate) tasks_collapsed: bool,
    /// 任务面板里展开的任务 id（同时只展开一个）
    pub(crate) expanded_task: Option<String>,
    /// 子代理任务的消息缓存（`task_id` → 结构化消息，供活动流渲染）
    pub(crate) task_messages: std::collections::HashMap<String, Vec<MsgRow>>,
    /// 会话级模型 `(provider, model)`（服务端会话头的权威值）
    pub(crate) session_model: Option<(String, String)>,
    /// 思考强度（`None` = 未设置，显示未知）
    pub(crate) thinking: Option<String>,
    /// 思考强度是否已从服务端确认（`false` = 先显示「…」，不替用户断言 default）
    pub(crate) thinking_loaded: bool,
    /// 本会话的待审批操作（按 `session_id` 过滤）
    pub(crate) pending_approvals: Vec<ApprovalRow>,
    /// 待回答的追问：`(问题, 选项)`
    pub(crate) clarification: Option<Vec<(String, Vec<String>)>>,
    /// 已选答案（与 `clarification` 等长；空串 = 未答）
    pub(crate) clarify_answers: Vec<String>,
    /// 追问卡片停在哪一屏（切回时回到同一屏）
    pub(crate) clarify_tab: usize,
    /// 文件页：工作区根（绝对路径，来自 tree 响应）
    pub(crate) ws_root: String,
    /// 文件页：当前目录（相对根；`""` = 根）
    pub(crate) ws_path: String,
    /// 文件页：当前目录的条目
    pub(crate) ws_entries: Vec<WsEntry>,
    /// 文件页：打开的文件（`(相对路径, 内容)`）
    pub(crate) ws_file: Option<(String, String)>,
    /// 文件页状态行（加载中 / 截断提示 / 错误）
    pub(crate) ws_status: String,
    /// 文件页：diff 面板是否展开
    pub(crate) ws_diff_open: bool,
    /// 文件页：改动文件列表
    pub(crate) ws_diff_files: Vec<WsDiffFile>,
    /// 文件页：当前查看的 diff（相对路径 + unified 文本）
    pub(crate) ws_diff: Option<(String, String)>,
    /// 文件页：diff 面板状态行
    pub(crate) ws_diff_status: String,
}

/// 消息列渲染的**派生值缓存**（跨帧；随 `SessionData` 走）。
///
/// 为什么不每帧重算：`render_message_column` 每帧都会跑（滚轮、流式每个增量、
/// 3s 轮询的整窗重渲染都算一帧），而它有三份「只跟消息表有关」的派生值：
///
/// 1. `msg::ts_anchor_flags`：时间戳落点，全表扫描；
/// 2. 尺寸表回写：`ListState::known_heights()` 逐项插入哈希表；
/// 3. 分桶兜底高度：按 role 从尺寸表取最大已测高度，又是全表哈希查表。
///
/// `MAX_LOADED_MESSAGES = 600` 时三者合起来每帧上千次哈希操作 —— 静置也在烧，
/// 滚动时叠加更明显。这里按**消息表身份**缓存，只有表真的换过才重算。
///
/// 身份判据用 `Weak`（而不是存一份 `Rc`）：`Weak` 不抬高强引用计数，于是
/// `Rc::make_mut` 仍能原地改消息表（存 `Rc` 会让它悄悄退化成整表深拷贝）；同时
/// `Weak` 把旧控制块钉住 ⇒ 地址不会被分配器回收复用，`Rc::ptr_eq` 没有 ABA 问题。
/// 唯一的原地改是 `truncate`（地址不变、长度变），由 `len` 兜住。
#[derive(Default)]
pub(crate) struct MsgDerived {
    /// 上次算派生值时的消息表（`Weak`：只做身份判据，不占所有权）
    src: std::rc::Weak<Vec<MsgRow>>,
    /// 上次算派生值时的消息表长度（`truncate` 是原地改，靠它兜）
    len: usize,
    /// 时间戳落点标记（`msg::ts_anchor_flags`）；渲染闭包要 `'static`，故 `Rc`
    pub(crate) ts_flags: Rc<Vec<bool>>,
    /// 上一帧 `known_heights()` 的快照：相等 ⇒ 没有新的测量结果，整段回写可跳过
    pub(crate) heights_seen: Vec<Option<Pixels>>,
    /// 尺寸表版本：每次回写 / 清空 +1，分桶兜底值按它失效
    pub(crate) heights_rev: u64,
    /// 分桶兜底高度缓存：`(heights_rev, (user, assistant, 其它))`
    pub(crate) bucket: Option<(u64, (f32, f32, f32))>,
}

impl MsgDerived {
    /// 这份派生值还对得上那份消息表吗（`Rc` 指向 + 长度，均 O(1)）。
    pub(crate) fn matches(&self, msgs: &Rc<Vec<MsgRow>>) -> bool {
        self.len == msgs.len()
            && self
                .src
                .upgrade()
                .map(|rc| Rc::ptr_eq(&rc, msgs))
                .unwrap_or(false)
    }

    /// 认领一份新消息表（调用方随即把依赖它的派生值重算 / 作废）。
    pub(crate) fn adopt(&mut self, msgs: &Rc<Vec<MsgRow>>) {
        self.src = Rc::downgrade(msgs);
        self.len = msgs.len();
    }
}

/// 一个会话的**会话级选择**：模型 + 思考档位 + 是否已确认。
///
/// 与「会话事实」（消息 / 用量 / 轮状态 / 任务）**必须分开**：
/// - 事实属于某个会话，换了会话就不能跟着走；
/// - 选择属于**用户当前这次对话**，切槽 / 清槽时都要跟着走。
///
/// 为什么要有这个类型：`ClientApp::data()` 按 `current_session` 取槽，
/// 「新建会话 → 发首条消息」会在读完 body 之前把 `current_session` 换成新 id
/// （事件按 `session_id` 路由，id 必须先定），于是后续所有 `self.data()` 读到的
/// 都是**新槽的默认值** —— `session_model = None`、`thinking = None`、
/// `thinking_loaded = false`。首条消息因此不带 `model` / `provider` / `thinking`
/// （服务端建会话时不固化），选择器随即退回 default 与「…」。用户实测症状：
/// 「新建会话选了 max，会话建立后还是 default + 省略的三个点」。
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub(crate) struct SessionSelection {
    /// 会话级模型 `(provider, model)`
    pub(crate) model: Option<(String, String)>,
    /// 思考强度（`None` = 不附加思考参数，UI 显示 default）
    pub(crate) thinking: Option<String>,
    /// 思考强度是否已确认（`false` = 显示「…」，不替用户断言 default）
    pub(crate) loaded: bool,
}

impl SessionData {
    /// 取出这份数据的会话级选择（切槽 / 清槽前调用）。
    pub(crate) fn selection(&self) -> SessionSelection {
        SessionSelection {
            model: self.session_model.clone(),
            thinking: self.thinking.clone(),
            loaded: self.thinking_loaded,
        }
    }

    /// 把一份会话级选择写进这份数据。
    ///
    /// `confirmed` = 这份选择**已经随某条请求下发**、服务端据此固化 ⇒ 本地值
    /// 就是权威值，`thinking_loaded` 一律置真（否则新会话会一直显示「…」）。
    /// 只是把服务端读到过的旧值搬回来时传 `false`，保持原标记。
    pub(crate) fn apply_selection(&mut self, sel: &SessionSelection, confirmed: bool) {
        self.session_model = sel.model.clone();
        self.thinking = sel.thinking.clone();
        self.thinking_loaded = sel.loaded || confirmed;
    }
}

/// 一个会话的**视图状态快照**（切走时 park、切回时 restore）。
///
/// ## 为什么需要它
///
/// `ClientApp` 上这些字段是**全局单份**的：切会话就被下一份覆盖，于是滚动位置、
/// 消息折叠态、分页游标、上下文环、会话面板全部丢失。此前是**逐字段打补丁**，
/// 已经补过四轮（草稿 / streaming / 滚动 / 折叠），每轮都是「用户报一个、加一个」
/// —— 这类 bug 的共同根因就是本节这个「单份」前提。
///
/// ## 机制上的保证（重点）
///
/// `park_view_state` 用**穷尽构造**（`SessionSnapshot { ... }` 一个字段都不省）。
/// 因此**新增 per-session 字段时如果不加进本 struct，编译直接报错** —— 这是把
/// 「漏一个补一个」关掉的机制，别图省事改成 `..Default::default()`。
/// `#[derive(Default)]` 只是给「首次进入某会话」提供空状态，不承担完整性保证。
///
/// ## 两个必须 `mem::replace` 的字段
///
/// `msg_list_state`（`ListState(Rc<RefCell<..>>)`）与 `expand`（`Rc<RefCell<..>>`）
/// 都是 **`Rc` 共享语义**：`clone` 出来的是同一个内部状态，第二个会话会跟着第一个
/// 滚。所以 park 时用 `mem::replace` 把整个 `Rc` 换走、restore 时换回来。
/// 用 `Option` 包一层只是为了 `Default` 能 derive（`ListState` 没有 `Default`）。
///
/// ## 刻意不包含
///
/// - `streaming`：由全局 `running_sessions` 集合推导（那是**跨会话**的事实，
///   不属于单个会话的视图状态）；
/// - 输入框文本：仍在 `drafts`（按会话的 HashMap）；输入框**实体**（光标/选区/IME）
///   留到期 2 一起搬，因为要按会话管理多个 `Entity<TextareaState>`。
///
/// ## `epoch`：这份快照能不能当权威内容用
///
/// 快照里的 `messages` 是**切走那一刻的投影**，之后由 `apply_event_offline` 继续
/// 增量维护 —— 前提是事件流没断。所以这里记下 park 时的事件流代际
/// （`ClientApp::stream_epoch`）：代际一致 = 投影完整，切回时零请求直接用；
/// 不一致 = 断线重连过，缺口不可恢复，必须重新拉一页（判据见 `projection_usable`）。
#[derive(Default)]
pub(crate) struct SessionSnapshot {
    /// park 那一刻的事件流代际（`ClientApp::stream_epoch`）
    pub(crate) epoch: u64,
    // ── 会话语义：消息主屏的**视图**部分（数据在 `SessionData`）──
    /// 虚拟列表状态：滚动位置 + 每项测量缓存（见上面的 `mem::replace` 说明）
    pub(crate) msg_list_state: Option<GpuiListState>,
    /// park 那一刻**引擎**是否处于「贴底跟随」（`ListState::is_following_tail`）。
    ///
    /// 这是「用户离开时在底部」的唯一权威判据，`restore_view_state` 据此决定
    /// 「贴底」还是「按像素锚点精确恢复」。
    ///
    /// 为什么不能再用 `anchor_offset > 0` 推导：gpui-pre 0.3.15（1.3.0 整代升级）
    /// 把**贴底**的锚点表示改成了归一化后的具体项 —— 贴底时
    /// `logical_scroll_top()` 是 `(11, 1860px)` 而不是 `(count, 0)`。于是
    /// 「偏移 > 0」在贴底时也成立，判据把「在底部」误读成「在上滚看历史」，
    /// 按像素精确恢复；切走期间最后几条长高多少（markdown 重排 / 工具结果 /
    /// 图片加载），切回就偏多少（实测 200px，用户报「偏几十~几百 px」）。
    pub(crate) followed_tail: bool,
    // ── 输入区 ──
    /// 待发送图片（文本草稿在**每会话一个输入框实体**里，见 `ClientApp::inputs`）
    pub(crate) composer_images: Vec<String>,
    // 上下文环 / 统计行 / 请求性能 / 产出物 / 待办目标 / 任务面板 / 会话模型 /
    // 思考强度 / 待审批 / 追问 / 文件页 均已迁入 `SessionData`（按会话分区，
    // 见 `session_state`）
    // 注：`new_session_workspace`（新建会话待绑定的目录）**刻意不进快照**。
    //
    // 它是「下一次新建会话」的设置，与任何会话的视图状态无关。此前误放进快照，
    // 造成两个 bug：
    //   1. `confirm_workspace_picker` 先设值、再调 `start_new_session`，而后者的
    //      `park_view_state()` 会把它 take 走存进**旧会话**快照，紧接着
    //      `restore_view_state()`（键 = None）把它覆盖回 `None` —— 用户选的目录
    //      当场丢失，新会话落到默认工作区。
    //   2. 切回某个旧会话时，会把该会话快照里残留的目录「复活」成待绑定目录，
    //      之后点「新建会话」直接发消息就会莫名绑上它。
}

impl ClientApp {
    /// 右上角瞬时提示栈（错误不再被状态行覆盖 —— 早先只有 `status` 单行，
    /// 一次失败提示常在下一次 3s 轮询时被抹掉，用户来不及看）。
    ///
    /// 挂在根 `relative` 容器上、模态对话框**之前**：提示始终可见，但对话框更上层。
    pub(crate) fn render_notices(&self) -> AnyElement {
        if self.notices.is_empty() {
            return div().into_any_element();
        }
        div()
            .absolute()
            .top(px(12.))
            .right(px(12.))
            .flex()
            .flex_col()
            .gap_1()
            .children(self.notices.iter().map(|n| {
                let (border, fg) = if n.is_err {
                    (colors::ERROR(), colors::ERROR())
                } else {
                    (colors::BORDER(), colors::TEXT_PRIMARY())
                };
                div()
                    .max_w(px(420.))
                    .rounded_lg()
                    .border_1()
                    .border_color(rgb(border))
                    .bg(rgb(colors::BG_SECONDARY()))
                    .px_3()
                    .py_2()
                    .text_size(px(12.))
                    .text_color(rgb(fg))
                    .child(n.text.clone())
                    .into_any_element()
            }))
            .into_any_element()
    }
}

impl Render for ClientApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 记住消息区视口高：新建 `ListState` 时预置进去，避免首帧拿 overdraw 当视口高
        // （那会让「贴底」偏高 660px，表现为第一次打开会话闪一下）。
        let vh = self.msg_list_state.viewport_bounds().size.height;
        if vh > px(0.) {
            self.last_viewport_h = vh;
        }
        // 逐帧探针（**默认关闭**，`TIANYAN_GUI_SCROLL_DIAG=1` 开启；开启后也是先缓
        // 冲再批量落盘，不再每行做 3 次同步系统调用）。
        //
        // 位置 / 条数 / 视口高 / 上滚标志**任一变化**才落一行 —— 滚动缺陷的现场就是
        // 「用户没动手、位置却变了」的那一帧，前后两行即是现场。字段判读口径见
        // `scroll_diag` 模块文档。
        if scroll_diag::on() {
            let top = self.msg_list_state.logical_scroll_top();
            let off = f32::from(top.offset_in_item);
            let key = (
                top.item_ix,
                off.round() as i32,
                self.data().messages.len(),
                self.msg_list_state.item_count(),
                f32::from(self.last_viewport_h).round() as i32,
                self.msg_scrolled_up.get(),
            );
            if self.scroll_probe.get() != Some(key) {
                self.scroll_probe.set(Some(key));
                scroll_diag::log(format!(
                    "[保位] frame item_ix={} off={off:.1} count={} list={} viewport_h={:.1} \
                     scrolled_up={} following={} streaming={}",
                    key.0,
                    key.2,
                    key.3,
                    f32::from(self.last_viewport_h),
                    key.5,
                    self.msg_list_state.is_following_tail(),
                    self.busy(),
                ));
            }
        }
        // Enter 发送的订阅必须挂在**当前**输入框实体上：换会话 / 重启恢复会话时
        // 输入框是新建的实体，旧订阅留在弃用的那个上 —— 那时回车只换行、不发送。
        // 这里每帧比一次 `EntityId`（不同才重挂），兜住"拿不到 `&mut Window` 的换实体路径"。
        self.ensure_composer_submit(window, cx);
        // 待回填文本（异步结果 → 编辑器）：只在**当前**输入框实体上落一次。
        // 首个用例 = 回退后把被回退的用户输入放回输入框（用户实测指出该缺）。
        if let Some(text) = self.pending_composer_text.take() {
            self.input.update(cx, |state, cx| state.set_value(text, cx));
        }
        // 说明：需要「写进编辑器」的初始化**不在这里做**——窗口隐藏时不会触发渲染，
        // 而自动化验收正是隐藏窗口跑的。这类写入统一走 `window_handle.update` 现取
        // 窗口（见 `start_settings_edit` / `set_soul_text`）。
        let _ = window;
        // 整体骨架沿用原 Web 端 `AppLayout.tsx` 的排布：
        //   一级 rail(64px) + main(flex-1, bg-primary)
        let mut root = div()
            .size_full()
            .flex()
            .flex_row()
            // 相对定位：模态对话框覆盖层用 `absolute` 相对这里铺满整窗
            .relative()
            // 每次按下先把「按在浮层触发按钮上」清零（捕获阶段正序 = 渲染顺序，
            // 根最先执行）。清在这里而不是按钮上，是因为按钮的捕获监听只在鼠标
            // 命中自己时执行——按在别处时标记会残留成脏值。语义与判据见
            // `ClientApp::popover_trigger_pressed`。
            .capture_any_mouse_down(cx.listener(|this, _, _, _cx| {
                this.popover_trigger_pressed = false;
            }))
            // Esc 关闭最上层模态：对话框 → 模型编辑器 → 图片放大遮罩。
            //
            // 为什么挂在**根**而不是弹窗自己身上：GPUI 的按键派发是沿「根 → 焦点
            // 节点」那条路径下发，而弹窗不是焦点元素的祖先（焦点多半还留在输入
            // 框里），挂在遮罩上的监听**收不到**事件。根节点在每条路径上；用
            // `capture`（不是 `on_key_down`）是因为模态本就该先于子元素拦下 Esc
            // —— 焦点在弹窗输入框里时，先让输入框吞掉 Esc 就等于按了没反应。
            .capture_key_down(
                cx.listener(|this, ev: &gpui_kit::KeyDownEvent, _window, cx| {
                    if ev.keystroke.key != "escape" {
                        return;
                    }
                    if this.dialog.is_some() {
                        this.close_dialog(cx);
                    } else if this.model_editor.is_some() {
                        this.close_model_editor(cx);
                    } else if this.zoomed_image.is_some() {
                        this.zoomed_image = None;
                        cx.notify();
                    } else {
                        // 没有模态在开：不吞 Esc，其它监听照常收
                        return;
                    }
                    cx.stop_propagation();
                }),
            )
            .bg(rgb(colors::BG_PRIMARY()))
            .text_color(rgb(colors::TEXT_PRIMARY()))
            .child(self.render_rail(cx))
            .child(div().flex_1().min_w_0().h_full().child(match self.view {
                View::Chat => self.render_chat(cx).into_any_element(),
                View::Settings => self.render_settings(cx).into_any_element(),
                View::Roles => self.render_roles(cx).into_any_element(),
                View::Workspace => self.render_workspace(cx).into_any_element(),
                View::Tools => self.render_tools(cx).into_any_element(),
                View::Skills => self.render_skills(cx).into_any_element(),
                View::Scheduled => self.render_scheduled(cx).into_any_element(),
                View::Memory => self.render_memory(cx).into_any_element(),
                View::Insights => self.render_insights(cx).into_any_element(),
                View::Approval => self.render_approval(cx).into_any_element(),
                View::Knowledge => self.render_knowledge(cx).into_any_element(),
            }))
            .child(if self.dialog.is_some() {
                self.render_dialog(cx)
            } else {
                div().into_any_element()
            })
            // 模型编辑器（新增 / 编辑共用）：与 `render_dialog` 同层，覆盖整窗
            .child(if self.model_editor.is_some() {
                self.render_model_editor(cx)
            } else {
                div().into_any_element()
            });
        // 瞬时提示栈：最后挂（最上层）。它在右上角、对话框居中，两者不重叠
        root = root.child(self.render_notices());
        // 图片放大遮罩（对齐 vite `ZoomableImage`）：铺满整窗、点击任意处关闭
        if let Some(img) = self.zoomed_image.clone() {
            root = root.child(
                div()
                    .id("image-zoom")
                    .absolute()
                    .top(px(0.))
                    .left(px(0.))
                    .right(px(0.))
                    .bottom(px(0.))
                    // 半透明黑（0xRRGGBBAA）
                    .bg(rgba(0x000000cc))
                    // 遮罩必须 `occlude()`：gpui 的滚轮分发不是 DOM 那种「冒泡 +
                    // stopPropagation」，而是**命中链全员响应**——`Window::hit_test`
                    // 把几何上包含鼠标的 hitbox 全收进 `ids`，只有 `HitboxBehavior::BlockMouse`
                    // 才截断；滚动容器的判据是 `ids.contains(self)`。遮罩只有 `bg` 时
                    // 连 hitbox 都不产生，于是在图片上滚轮，背后消息列表跟着滚
                    // （2026-11-16 用户再次实测：这个修过、又回归了）。
                    //
                    // 回归的根因是结构性的：`occlude` 收敛在 `dialogs::modal_overlay()`
                    // （见那里的文档），而本遮罩是根层自绘的第二个全屏覆盖层，没走那个
                    // 构造函数。**新增全屏覆盖层时照着这里挂 `.occlude()`**。
                    .occlude()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _window, cx| {
                        this.zoomed_image = None;
                        cx.notify();
                    }))
                    .child(
                        gpui_kit::img(gpui_kit::ImageSource::Image(img))
                            // 相对父容器 90%（`relative` 走父宽，不是绝对像素）
                            .max_w(relative(0.9))
                            .max_h(relative(0.9))
                            .rounded_lg(),
                    ),
            );
        }
        // 首次启动引导：未配置时用**全屏覆盖层**盖住主界面（而不是早返回另一个
        // 类型——那会让 `Render::render` 的返回类型具体化，撞 `refining_impl_trait`
        // 警告。覆盖层同时保证「配置好后立刻回到主界面」，不需要重建视图）
        if self.needs_setup {
            root = root.child(self.render_setup_screen(cx));
        }
        root
    }
}

/// 子代理活动流的一行（把消息摊平后的投影）。
enum ActivityRow {
    Thinking { key: String, text: String },
    Text { key: String, text: String },
    Tool { key: String, call: ToolCall },
}

/// 隐藏**本进程独占的**控制台窗口。
///
/// 为什么需要：debug 构建是 console subsystem（PE `Subsystem=3`，为了让 `println!`
/// 进终端），从资源管理器/`Start-Process` 启动时会新开一个控制台窗口——它比主窗口
/// 早约 0.9 秒出现（实测时间线：1.71s 可见控制台 → 2.56s 主窗口），在任务栏上看着
/// 就像「图标反复出现又消失」。
///
/// 为什么不能无脑 `ShowWindow(SW_HIDE)`：从已有终端（pwsh/cmd）启动时，进程**继承**
/// 那个控制台，`GetConsoleWindow()` 返回的是**用户的终端窗口**——隐藏它会把用户自己
/// 的终端藏掉。所以先用 `GetConsoleProcessList` 判断：只有本进程附着（count ≤ 1）
/// 才是「自己独占的控制台」，这时隐藏是安全的；继承了别人的终端（count ≥ 2）就什么
/// 都不做，日志照常进那个终端。
///
/// release 构建走 `windows_subsystem = "windows"`，压根没有控制台，本函数是空操作。
#[cfg(windows)]
fn hide_owned_console() {
    use windows::Win32::System::Console::{GetConsoleProcessList, GetConsoleWindow};
    use windows::Win32::UI::WindowsAndMessaging::{ShowWindow, SW_HIDE};

    // SAFETY: 两个调用都只读进程/控制台信息；`pids` 是栈上缓冲区，长度由 API 接收。
    // `ShowWindow` 只改窗口可见状态，不涉及内存所有权。句柄无效时跳过。
    unsafe {
        let mut pids = [0u32; 4];
        let attached = GetConsoleProcessList(&mut pids);
        if attached > 1 {
            return;
        }
        let hwnd = GetConsoleWindow();
        if !hwnd.is_invalid() {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
}

#[cfg(not(windows))]
fn hide_owned_console() {}

/// 是否以「隐藏窗口」启动（`TIANYAN_GUI_START_HIDDEN=1`）。
///
/// 只给回归/自动化用：反复启动客户端验证时，窗口一出现就会在任务栏闪动并抢焦点，
/// 而自动化要读的东西（`/state`、`/act`、内建截图）全都不需要窗口可见。
fn start_hidden() -> bool {
    matches!(
        std::env::var("TIANYAN_GUI_START_HIDDEN")
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "yes"
    )
}

fn main() {
    hide_owned_console();
    let config = tianyan_service_config::load_and_install();
    // 日志落盘：`[logging].file` 未配置时默认 `{data_dir}/logs/tianyan.log`。
    // release 构建是 `windows_subsystem = "windows"`（没有控制台），不落盘就等于
    // 一条日志都没有——应用出问题时连「它到底做了什么」都查不到。
    if let Err(e) = tianyan::common::logging::init_logging_with_data_dir(
        &config.logging,
        &config.storage.data_dir,
    ) {
        eprintln!("日志初始化失败：{e}");
    }
    // panic 现场与运行时日志**同目录**（`{data_dir}/logs/`）：出问题只看一个地方。
    // 早先写死在 `%APPDATA%\com.tianyan.app\logs\`（系统 data_dir），与数据目录无关，
    // 排查时要在两处来回找。
    tianyan::common::panic_hook::install(
        config
            .storage
            .data_dir
            .join(tianyan::common::logging::LOG_DIR_NAME),
    );

    // 全局单实例（2026-12-15 用户裁决）：已有实例 → 唤起它的主窗口后本进程退出（不再
    // 多开一个窗口）。旁路：`--new-instance` / `TIANYAN_GUI_NEW_INSTANCE=1` / 自动化
    // 端口已设（见 `single_instance` 模块文档）。guard 必须活到进程退出。
    let _single_instance_guard = match single_instance::claim() {
        single_instance::Claim::Proceed(guard) => guard,
        single_instance::Claim::AlreadyRunning => {
            println!("[启动] 已有天演实例在运行，已唤起它的窗口");
            return;
        }
    };
    // 数据目录搬迁的**执行侧**：`POST /config/migrate-data-dir` 只写请求文件并触发服务
    // 优雅关停，真正的「复制 → 校验 → 改配置 → 删源」必须在服务停掉之后做（SQLite /
    // LanceDB 的文件锁那时才释放）。桌面版（Tauri）由监督循环在进程内完成；原生端
    // 上一次进程已退出，所以在这里——**起 server 之前**——补上这一步。失败自动回滚
    // （数据留在旧目录、配置未动、请求已清除），此时继续用旧配置启动，应用照常可用。
    let config = match tianyan_service_config::run_pending_migration(&config.storage.data_dir) {
        Ok(outcome) if outcome.migrated => {
            for leftover in &outcome.leftovers {
                eprintln!("[搬迁] 残留（被占用未能删除）：{}", leftover.display());
            }
            let fresh = tianyan_service_config::load_and_install();
            println!(
                "[搬迁] 已完成，数据目录：{}",
                fresh.storage.data_dir.display()
            );
            fresh
        }
        Ok(_) => config,
        Err(e) => {
            eprintln!("[搬迁] 失败（已回滚）：{e}");
            config
        }
    };

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    // 单 server 复用（与桌面版共用同一份启动编排）：本机若已有**服务同一数据目录**的
    // 天演实例就直接连它，本进程不再起第二个 —— 否则两个 server 会各跑一遍定时任务
    // 并并发写同一个 SQLite（实测撞上过 3000 + 3001 同时跑）。
    let endpoint = match runtime().block_on(tianyan_desktop::ensure_server(
        config.clone(),
        PREFERRED_PORT,
        shutdown_rx,
    )) {
        Ok(ep) => ep,
        Err(e) => {
            eprintln!("[启动] 内嵌 server 不可用：{e}");
            std::process::exit(1);
        }
    };
    let port = endpoint.port;
    if endpoint.reused {
        println!("[启动] 复用本机已有 server（端口 {port}），本进程未启动 server");
    } else {
        println!("[启动] 内嵌 server 已就绪（端口 {port}）");
    }
    // 系统通知通道：注册之后 core 的所有通知场景自动生效（后台任务完成/失败、
    // 主动提醒、审批挂起）—— 它们在构建时注入的是动态包装
    // `global_notification_sink()`，读的就是这个全局槽，注册即刻生效。
    //
    // 复用已有 server 时（`endpoint.reused`）core 组件在**另一个进程**里，本进程
    // 注册不到它们（通知归那个进程的宿主负责，tauri 版自带 sink）。这里不特判：
    // 注册是幂等的，代价为零，而加分支只会掩盖真实的装配关系。
    notify::install();

    // 图标资源：`gpui-kit-assets` 内嵌完整 Lucide 目录（`AllAssets`），
    // 必须在 `application()` 上注册 —— 否则 `svg().path("icons/*.svg")`
    // 加载不到，图标静默空白（不报错）。
    let app = gpui_kit::application().with_assets(gpui_kit::assets::AllAssets::new(""));
    app.run(move |cx| {
        gpui_kit::init(cx);
        // markdown 代码块写 ```sql 时，组件库的高亮器在 `LanguageRegistry` 里查不到
        // "sql" → 启动日志一条 WARN（`SyntaxHighlighter init failed, fallback to use
        // 'text'`）+ 回退纯文本。组件库内置 tree-sitter 语言（rust/json/… 13 种）里
        // 没有 sql；注册一个**无语法**的 plain 语言即可：`language("sql")` 有配置 →
        // 不再告警，`has_parser` 为 false → 走 build_inert（与 text 回退等价）。
        gpui_kit::component::highlighter::LanguageRegistry::singleton().register(
            "sql",
            &gpui_kit::component::highlighter::LanguageConfig::plain("sql"),
        );
        // 应用上次选的外观。组件库内部控件（Input / Textarea / 按钮）走它自己的
        // `ThemeMode`，不一起切就会出现「天演是羊皮纸、输入框还是深灰」。
        let theme = load_theme_pref();
        set_theme(theme);
        // 块体风格是**另一个正交维度**，独立持久化：读不到就回 U1 扁平
        set_skin(load_skin_pref());
        Theme::change(
            match theme {
                ThemeKind::Parchment => ThemeMode::Light,
                _ => ThemeMode::Dark,
            },
            None,
            cx,
        );
        // 与 `apply_theme_with` 同一份口径，且同样必须在 `Theme::change` 之后
        // （它内部会重装 text view 默认样式）。漏了这一步，首屏 Markdown 的行内代码
        // 会回到组件库的 neutral 底色，切一次主题才变正常。
        crate::theme::sync_component_theme(theme.palette(), cx);
        // 默认窗口尺寸按**屏幕可用区**收缩，别写死。
        //
        // `Bounds::centered` 用屏幕尺寸算居中：尺寸大于屏幕时产出的是**负坐标**，
        // 窗口左上角整个落到屏幕外，标题栏和右侧内容被屏幕边缘裁掉。实测用户机器
        // （屏幕 1707×960 物理）上窗口矩形是 L=-7 T=-7、1721×927——看起来像「设置页
        // 标题栏消失 / 整列内容显示不全」，很容易被误判成布局 bug。
        // `visible_bounds` 已扣掉任务栏，再留 48 给标题栏与边框。
        let want = size(px(1280.), px(820.));
        let avail = cx
            .primary_display()
            .map(|d| d.visible_bounds().size)
            .unwrap_or(want);
        let bounds = Bounds::centered(
            None,
            size(
                want.width.min(avail.width - px(48.)).max(px(720.)),
                want.height.min(avail.height - px(48.)).max(px(480.)),
            ),
            cx,
        );
        // 自动化端口（ADR-052）：服务在 tokio 线程、动作用 UI 线程执行，所以先把
        // `AsyncApp` 取出来带进窗口构建闭包——窗口建好才有状态可读。
        let async_cx = cx.to_async();
        // 系统托盘（D2）：图标 + 菜单住在自己的线程（win32 消息循环），动作经
        // channel 回主线程执行。窗口还没建，`on_window_should_close` 在
        // `ClientApp::new` 里注册。
        let (tray_tx, tray_rx) = tokio::sync::mpsc::unbounded_channel::<tray::TrayCommand>();
        tray::spawn(tray_tx);
        // 全局快捷键（D3）：Ctrl+Alt+T 切换主窗口显隐。与托盘共用 `tray::*`
        // 的窗口操作函数——两条入口同一份实现，不会出现"托盘能显示、热键不显示"。
        hotkey::spawn();
        cx.spawn(async move |cx| {
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    titlebar: Some(TitlebarOptions {
                        title: Some("天演".into()),
                        ..Default::default()
                    }),
                    // 回归/自动化用：`TIANYAN_GUI_START_HIDDEN=1` 时窗口建好但不显示。
                    // 目的 = 测试对用户桌面零打扰（不闪任务栏图标、不抢焦点），而
                    // `/state`、`/act` 与内建截图（`render_to_image` 不依赖可见性）照常。
                    show: !start_hidden(),
                    ..Default::default()
                },
                move |window, cx| {
                    let view = cx.new(|cx| ClientApp::new(window, cx, port, tray_rx));
                    // 未设 `TIANYAN_GUI_AUTOMATION_PORT` 时是空操作
                    automation::maybe_start(&async_cx, view.downgrade());
                    cx.new(|cx| Root::new(view, window, cx))
                },
            )
            // gpui 0.3.0：`AsyncApp::open_window` 返回 `Task<Result<WindowHandle<_>>>`
            // （此前是 `Result`）—— 在 `cx.spawn(async move |cx| …)` 里 await 即可。
            .await
            .expect("failed to open window");
        })
        .detach();
    });

    let _ = shutdown_tx.send(true);
    println!("[退出] 已发送关停信号");
}

#[cfg(test)]
mod send_slot_tests {
    //! 「发送前换槽」的回归（用户实测：新建会话选 max → 会话建立后 default +「…」）。
    //!
    //! 判据是**纯数据**：`ClientApp::data()` 按 `current_session` 取槽，所以
    //! 「取选择 → 换槽 → 写选择」必须是一次动作（`prepare_send_slot`）。把它拆开
    //! 写就一定会读到新槽的默认值 —— 首条消息于是不带 `model` / `provider` /
    //! `thinking`（服务端不固化，回来就是 default），选择器还会卡在「…」。
    //!
    //! ⚠️ 不要写 `use super::*`：bin crate 根是 `main.rs`，glob 会拉进整棵模块树，
    //! `#[test]` 宏展开直接撞 `recursion_limit`（app.rs 的测试模块里有同样的告诫）。
    use crate::app::prepare_send_slot;
    use crate::SessionData;
    use std::collections::HashMap;

    fn slots_with_draft() -> HashMap<String, SessionData> {
        let mut slots: HashMap<String, SessionData> = HashMap::new();
        let draft = SessionData {
            session_model: Some(("ollama".to_string(), "deepseek:1017".to_string())),
            thinking: Some("max".to_string()),
            thinking_loaded: true,
            // 会话事实（**不能**跟着搬）
            message_total: 42,
            current_title: "旧标题".to_string(),
            ..SessionData::default()
        };
        slots.insert(String::new(), draft);
        slots
    }

    /// 空会话首条消息：模型与思考档位必须搬进真实会话槽，且草稿槽用完即弃。
    #[test]
    fn new_session_slot_carries_selection() {
        let mut slots = slots_with_draft();
        let sid = prepare_send_slot(None, &mut slots, || "session-new".to_string());
        assert_eq!(sid, "session-new");
        let d = &slots["session-new"];
        assert_eq!(
            d.thinking.as_deref(),
            Some("max"),
            "思考档位必须随首条消息走（否则请求不带 thinking，服务端固化 default）"
        );
        assert_eq!(
            d.session_model,
            Some(("ollama".to_string(), "deepseek:1017".to_string())),
            "会话级模型同样不能丢（否则请求不带 model/provider）"
        );
        assert!(
            d.thinking_loaded,
            "已随请求下发 ⇒ 本地值即权威，不能再显示「…」"
        );
        assert_eq!(d.message_total, 0, "消息条数是会话事实，不能搬");
        assert!(d.current_title.is_empty(), "标题同理");
        assert!(
            !slots.contains_key(""),
            "草稿槽必须丢弃：留着会让下一次「+ 新建」带出上一条新会话的旧选择"
        );
    }

    /// 用户没选过档位：首条消息下发的是「默认」，界面应显示 default 而不是「…」。
    #[test]
    fn unselected_draft_turns_into_confirmed_default() {
        let mut slots: HashMap<String, SessionData> = HashMap::new();
        let sid = prepare_send_slot(None, &mut slots, || "session-new".to_string());
        let d = &slots[&sid];
        assert_eq!(d.thinking, None);
        assert!(
            d.thinking_loaded,
            "「未知 → 已知」的入口之一是「首条消息已下发」：不置真就会永远显示「…」"
        );
    }

    /// 已有会话：原样返回 id，不新建槽、不碰草稿槽。
    #[test]
    fn existing_session_is_returned_as_is() {
        let mut slots = slots_with_draft();
        let sid = prepare_send_slot(Some("s1".to_string()), &mut slots, || {
            panic!("已有会话不应生成新 id")
        });
        assert_eq!(sid, "s1");
        assert!(!slots.contains_key("s1"), "函数只负责槽位准备，不建槽");
        assert!(slots.contains_key(""), "切会话与草稿槽无关");
    }
}
