//! 界面数据模型：各页面的行结构、DTO、枚举。
//!
//! 全是**后端响应的最小子集**（够渲染即可，不追求与 server DTO 逐字段对齐）：
//! 多一个字段就要多维护一处映射，而这些结构只在 GUI 里活着。

use gpui_kit::assets::IconName;
use gpui_kit::component::input::InputState;
use gpui_kit::Entity;

/// 一级导航项（与 `src/components/sidebar/Sidebar.tsx` 的 `NAV_ITEMS` 逐项对齐）。
///
/// 第一列是 rail 上显示的 **Lucide 图标**：`gpui_kit::assets::IconName` 就是完整 Lucide
/// 目录（1800+ 个，`gpui-kit-assets` 内嵌 SVG），与 Tauri 版 `lucide-react` 同一套图形，
/// 逐项对齐（MessageSquare / FileText / Wrench / Users / Hammer / BookOpen /
/// MemoryStick / ShieldCheck / CalendarClock / Gauge / Settings）。第三列是路由目标，
/// 未实现的入口渲染占位页。
pub(crate) const NAV_ITEMS: [(IconName, &str, View); 11] = [
    (IconName::MessageSquare, "会话", View::Chat),
    (IconName::FileText, "文件", View::Workspace),
    (IconName::Wrench, "技能", View::Skills),
    (IconName::Users, "子智能体", View::Roles),
    (IconName::Hammer, "工具", View::Tools),
    (IconName::BookOpen, "知识", View::Knowledge),
    (IconName::MemoryStick, "记忆", View::Memory),
    (IconName::ShieldCheck, "审批", View::Approval),
    (IconName::CalendarClock, "定时任务", View::Scheduled),
    (IconName::Gauge, "洞察", View::Insights),
    (IconName::Settings, "设置", View::Settings),
];

/// 设置页的二级栏目（与 `src/components/settings/SettingsPanel.tsx` 的
/// `TABS` **逐项对齐**：顺序、id、label、图标全一致）。
///
/// 为什么要有它：设置页是一个大杂烩（模型/存储/安全/日志/…），vite 把它分成 14 个
/// 二级栏目，原生端先前把全部内容堆成一个长页面——用户一进去找不到东西，也无法
/// 与 Web 版对上。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SettingsTab {
    Models,
    Storage,
    Agent,
    Soul,
    Security,
    Logging,
    Memory,
    Retrieval,
    Appearance,
    Connection,
    Mcp,
    Usage,
    Web,
    About,
}

impl SettingsTab {
    /// 与 vite `TABS` 同序。
    pub(crate) const ALL: [SettingsTab; 14] = [
        SettingsTab::Models,
        SettingsTab::Storage,
        SettingsTab::Agent,
        SettingsTab::Soul,
        SettingsTab::Security,
        SettingsTab::Logging,
        SettingsTab::Memory,
        SettingsTab::Retrieval,
        SettingsTab::Appearance,
        SettingsTab::Connection,
        SettingsTab::Mcp,
        SettingsTab::Usage,
        SettingsTab::Web,
        SettingsTab::About,
    ];

    /// 稳定标识（自动化 API 契约值，与 vite 的 `tab.id` 一致）。
    pub(crate) fn key(self) -> &'static str {
        match self {
            SettingsTab::Models => "models",
            SettingsTab::Storage => "storage",
            SettingsTab::Agent => "agent",
            SettingsTab::Soul => "soul",
            SettingsTab::Security => "security",
            SettingsTab::Logging => "logging",
            SettingsTab::Memory => "memory",
            SettingsTab::Retrieval => "retrieval",
            SettingsTab::Appearance => "appearance",
            SettingsTab::Connection => "connection",
            SettingsTab::Mcp => "mcp",
            SettingsTab::Usage => "usage",
            SettingsTab::Web => "web",
            SettingsTab::About => "about",
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            SettingsTab::Models => "模型服务",
            SettingsTab::Storage => "数据存储",
            SettingsTab::Agent => "Agent 行为",
            SettingsTab::Soul => "人设编辑",
            SettingsTab::Security => "安全",
            SettingsTab::Logging => "日志",
            SettingsTab::Memory => "记忆",
            SettingsTab::Retrieval => "检索",
            SettingsTab::Appearance => "外观",
            SettingsTab::Connection => "连接",
            SettingsTab::Mcp => "MCP",
            SettingsTab::Usage => "用量统计",
            SettingsTab::Web => "Web 搜索",
            SettingsTab::About => "关于",
        }
    }

    /// 图标（Lucide，与 vite 的 `icon` 同款）。
    pub(crate) fn icon(self) -> IconName {
        match self {
            SettingsTab::Models => IconName::Cpu,
            SettingsTab::Storage => IconName::Database,
            SettingsTab::Agent => IconName::Bot,
            SettingsTab::Soul => IconName::User,
            SettingsTab::Security => IconName::Shield,
            SettingsTab::Logging => IconName::FileText,
            SettingsTab::Memory => IconName::Brain,
            SettingsTab::Retrieval => IconName::Search,
            SettingsTab::Appearance => IconName::Palette,
            SettingsTab::Connection => IconName::Wifi,
            SettingsTab::Mcp => IconName::Server,
            SettingsTab::Usage => IconName::ChartPie,
            SettingsTab::Web => IconName::Globe,
            SettingsTab::About => IconName::Info,
        }
    }

    pub(crate) fn from_key(key: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|t| t.key() == key)
    }

    /// 该栏目在 `GET /api/v1/config` 的 `config` 段里对应的键。
    ///
    /// `None` = 不走 config 段（外观是前端本地、连接/关于走 `/health`、
    /// 人设走 `/config/soul`、用量走 `/usage/stats`）。
    pub(crate) fn config_key(self) -> Option<&'static str> {
        match self {
            SettingsTab::Models => Some("models"),
            SettingsTab::Storage => Some("storage"),
            SettingsTab::Agent => Some("agent"),
            SettingsTab::Security => Some("security"),
            SettingsTab::Logging => Some("logging"),
            SettingsTab::Memory => Some("memory"),
            SettingsTab::Retrieval => Some("retrieval"),
            SettingsTab::Mcp => Some("mcp"),
            SettingsTab::Web => Some("web"),
            SettingsTab::Soul
            | SettingsTab::Appearance
            | SettingsTab::Connection
            | SettingsTab::Usage
            | SettingsTab::About => None,
        }
    }
}

/// 当前视图（一级导航的 11 个入口；已实现的只有「会话」与「设置」）
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum View {
    /// 会话：列表 + 消息 + 输入
    Chat,
    /// 文件（workspace）
    Workspace,
    /// 技能
    Skills,
    /// 子智能体（角色）
    Roles,
    /// 工具
    Tools,
    /// 知识
    Knowledge,
    /// 记忆
    Memory,
    /// 审批
    Approval,
    /// 定时任务
    Scheduled,
    /// 洞察
    Insights,
    /// 设置
    Settings,
}

impl View {
    /// 全部一级入口（顺序即侧栏顺序）。
    pub(crate) const ALL: [View; 11] = [
        View::Chat,
        View::Workspace,
        View::Skills,
        View::Roles,
        View::Tools,
        View::Knowledge,
        View::Memory,
        View::Approval,
        View::Scheduled,
        View::Insights,
        View::Settings,
    ];

    /// 稳定标识（自动化 API 的**对外契约值**：`state.view` 与 `switch_tab` 的参数）。
    /// 改名等于改契约，验证脚本会跟着断。
    pub(crate) fn key(self) -> &'static str {
        match self {
            View::Chat => "chat",
            View::Workspace => "workspace",
            View::Skills => "skills",
            View::Roles => "roles",
            View::Tools => "tools",
            View::Knowledge => "knowledge",
            View::Memory => "memory",
            View::Approval => "approval",
            View::Scheduled => "scheduled",
            View::Insights => "insights",
            View::Settings => "settings",
        }
    }

    /// 由标识反查（未知标识返回 `None`，报错交给调用方）。
    pub(crate) fn from_key(key: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|v| v.key() == key)
    }
}

/// 设置页的模型行（只取展示与切换需要的字段）。
#[derive(Clone, Debug)]
pub(crate) struct ModelRow {
    pub(crate) provider: String,
    pub(crate) name: String,
    /// 能力标签（kebab-case，逗号拼接；`chat` / `vision` / `text-embedding` …）
    pub(crate) capabilities: String,
    /// 能力标签原样（判定「能不能设为嵌入/视觉」要看它，字符串包含判定会误判
    /// ——`text-embedding` 也含 `embedding`，`multimodal-embedding` 同理）
    pub(crate) caps: Vec<String>,
    /// **显式配置**的上下文窗口（`GET /config/models` 的 `context_length`；`None` = 未配置，
    /// 规格由内置表/默认值决定）。展示用生效值见 [`ModelRow::spec`]。
    pub(crate) context: Option<u64>,
    /// **生效**规格（`GET /config` 的 `model_specs["provider/model"]`，后端解析后的最终预算）；
    /// 拉取失败或后端未下发时为 `None`（此时展示回退到 [`ModelRow::context`]）。
    pub(crate) spec: Option<ModelSpecView>,
    /// 该模型自己声明的思考强度档位（`/config/models` 的 `reasoning_efforts`）。
    /// 空 = 不支持思考 → 输入区的「思考」选择器整体隐藏（对齐 vite `ThinkingSelect`）
    pub(crate) reasoning_efforts: Vec<String>,
    /// **显式配置**的思考参数形态（`reasoning_effort` / `thinking_budget`）。
    /// `None` = 未配置，由模型名嗅探（qwen 思考族 → `thinking_budget`，其余 → `reasoning_effort`）。
    pub(crate) thinking_param: Option<String>,
    /// 内置目录**建议**的档位（`catalog.reasoning_efforts`；advisory）。
    ///
    /// 只用于「思考强度」面板里的一键填入：它**不生效**（会话里按
    /// [`ModelRow::reasoning_efforts`] 渲染），所以行上按钮不拿它冒充已配置。
    pub(crate) catalog_efforts: Vec<String>,
    /// 是否为当前 chat 首选模型（`preferences.chat` 命中）
    pub(crate) is_chat: bool,
    /// 是否为当前嵌入首选模型（`preferences.embedding` 命中）
    pub(crate) is_embedding: bool,
    /// 是否为当前视觉首选模型（`preferences.vision` 命中）
    pub(crate) is_vision: bool,
}
/// 模型的**族**：语言模型（对话 / 视觉）与嵌入模型（文本嵌入 / 多模态嵌入）。
///
/// 为什么要有这个分类：两族要配的字段不同（语言模型有单次输出上限与思考强度，
/// 嵌入模型只有输入上限），混在一个列表里既容易配错，也让「新增」不知道该显示
/// 哪些字段。族由能力标签推导（[`ModelFamily::of_caps`]），不额外存一份配置。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModelFamily {
    /// 语言模型：能力含 `chat` / `vision`
    Llm,
    /// 嵌入模型：能力含 `text-embedding` / `multimodal-embedding`（且不含对话能力）
    Emb,
}

impl ModelFamily {
    /// 由能力标签推导族：**含对话能力就归语言族**（混合能力的存量模型不硬拆，
    /// 拆开会让会话/知识库里对它的引用失效）。
    pub(crate) fn of_caps(caps: &[String]) -> Self {
        let chat = caps.iter().any(|c| c == "chat" || c == "vision");
        let embed = caps
            .iter()
            .any(|c| c == "text-embedding" || c == "multimodal-embedding");
        if embed && !chat {
            Self::Emb
        } else {
            Self::Llm
        }
    }
}

/// 模型编辑器的编辑态（新增与编辑**共用一套**）。
///
/// 为什么合成一个而不是「规格编辑器 + 思考强度面板」两个单实例：它们是同一个模型的
/// 参数，拆成两个入口后「新增」与「编辑」的字段集合会各自漂移 —— 历史真发生过：
/// 新增表单有规格没有思考强度、编辑面板有思考强度却改不了能力标签（text/vision）。
///
/// 输入框实体在这里持有：GPUI 的渲染是 `&self`，不能就地 `cx.new`，所以这些实体
/// 在 `ClientApp::new` 建一次，打开时按目标模型预填。
pub(crate) struct ModelEditor {
    /// `None` = 新增；`Some((provider, name))` = 编辑既有模型（模型名不可改）
    pub(crate) target: Option<(String, String)>,
    /// 归属提供商：新增时可选；编辑时可改（= 把该模型移到另一家，同名冲突会拦下）
    pub(crate) provider: String,
    /// 归属族：新增时由入口决定；编辑时由能力推导，**禁止跨族**
    pub(crate) family: ModelFamily,
    /// 能力标签（族内多选；至少保留一个）
    pub(crate) caps: Vec<String>,
    /// 模型名输入框（编辑态只读展示，但实体仍在，避免两套渲染）
    pub(crate) name: Entity<InputState>,
    /// 上下文窗口
    pub(crate) ctx: Entity<InputState>,
    /// 单次输出上限（仅语言族）
    pub(crate) out: Entity<InputState>,
    /// 嵌入输入上限（仅嵌入族）
    pub(crate) input: Entity<InputState>,
    /// 可用思考档位（仅语言族）
    pub(crate) efforts: Entity<InputState>,
    /// 下发形态：`None` = 自动（按模型名嗅探）
    pub(crate) param: Option<String>,
    /// 冲突提示（目标提供商下已有同名模型；非空时保存按钮禁用）
    pub(crate) conflict: Option<String>,
}

/// 模型规格的**生效值**（后端 `ModelSpec` 的前端投影）。
///
/// 三个数字就是请求真正会用的预算：`context` 决定压缩阈值与占用百分比分母，
/// `output` 是动态 `max_tokens` 的上限，`input` 是嵌入单次输入上限。设置页用它
/// 作为「当前生效」展示与规格编辑器的预填值——用户看到的即实际生效的。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ModelSpecView {
    pub(crate) context: u64,
    pub(crate) output: u64,
    pub(crate) input: u64,
}

/// 定时任务的间隔预设（秒；`0` = 自定义）。对齐 Web 版 `INTERVAL_PRESETS`。
pub(crate) const SCHED_PRESETS: [(u64, &str); 7] = [
    (1800, "每 30 分钟"),
    (3600, "每 1 小时"),
    (21600, "每 6 小时"),
    (43200, "每 12 小时"),
    (86400, "每天"),
    (604800, "每周"),
    (0, "自定义…"),
];

/// 定时任务的「重复方式」（与后端 `Schedule` 的 `kind` 一一对应）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SchedMode {
    /// 间隔制（每 N 分钟 / 小时）。
    Interval,
    /// 每天某时刻（本地时间）。
    Daily,
    /// 每周某几天的某时刻。
    Weekly,
    /// 一次性定点。
    Once,
}

impl SchedMode {
    /// 全部模式（渲染顺序）。
    pub(crate) const ALL: [SchedMode; 4] = [Self::Interval, Self::Daily, Self::Weekly, Self::Once];

    /// 分段按钮文案。
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Interval => "间隔",
            Self::Daily => "每天",
            Self::Weekly => "每周",
            Self::Once => "一次性",
        }
    }

    /// 时刻输入框的占位文案（不同模式语义不同）。
    pub(crate) fn at_placeholder(self) -> &'static str {
        match self {
            Self::Interval => "",
            Self::Daily | Self::Weekly => "15:30（本地时间）",
            Self::Once => "2026-11-05T15:30（本地时间）",
        }
    }
}

/// 错过策略（三态；`Within` 另读小时输入框）。
///
/// 与后端 `MissedPolicy` 对应——**这是本次修复的关键开关**：定点任务若用
/// 「立即补跑」，服务一重启就会在错误的时刻执行（例如收盘任务在盘中跑）。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SchedMissed {
    /// 错过就跳过，等下一个时刻。
    Skip,
    /// 错过就立即补跑一次（旧行为，维护类任务用）。
    RunOnce,
    /// 只在窗口内补跑。
    Within,
}

impl SchedMissed {
    /// 全部策略（渲染顺序：跳过在最前——定点任务最常用）。
    pub(crate) const ALL: [SchedMissed; 3] = [Self::Skip, Self::RunOnce, Self::Within];

    /// 分段按钮文案。
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Skip => "错过跳过",
            Self::RunOnce => "立即补跑",
            Self::Within => "窗口内补",
        }
    }
}

/// 星期标签（ISO 编号 1 = 周一 … 7 = 周日）。
pub(crate) const WEEKDAY_LABELS: [(u8, &str); 7] = [
    (1, "一"),
    (2, "二"),
    (3, "三"),
    (4, "四"),
    (5, "五"),
    (6, "六"),
    (7, "日"),
];

// ===== 会话列表 =====

/// 会话（`GET /api/v1/sessions` 的子集，够左栏分组渲染）。
#[derive(Clone, Debug)]
pub(crate) struct SessionRow {
    pub(crate) id: String,
    pub(crate) title: String,
    /// 工作目录绝对路径；`""` = 未绑定（默认组）。后端字段 `working_directory` 可为 null。
    pub(crate) working_directory: String,
    /// RFC3339 时间戳（列表展示相对时间）
    pub(crate) updated_at: String,
    /// 会话**首条请求**的输入 token（= 系统前缀基线）。
    /// 压缩摘要消息的 `prompt_tokens` 是压缩请求的输入（≈ 压缩前上下文），
    /// 压缩后占用只能估：基线 + 摘要输出。见 `ClientApp::ctx_usage()`。
    pub(crate) first_request_tokens: Option<u64>,
    /// 归档时间（RFC3339；`None` = 未归档，ADR-061）。
    ///
    /// 「已归档」视图按它排序（服务端口径），所以副行也必须显示它——显示最后
    /// 消息时间会得到一个「按时间排却不按显示时间排」的列表。
    pub(crate) archived_at: Option<String>,
}

/// 左栏的一行 —— **会话行 / 「查看更多」行**。
///
/// 1.2.17 起左栏是**一条全局时间线**，不再有工作区分组行
/// （分组把全局时间线打散：实测时间线第 2 名的会话在分组列表里排第 21 名）。
/// 与 `SessionRow`（原始会话数据）分开：一行的「是什么」由选中态、
/// 后台任务数、是否已绑定工作区共同决定，不能从会话数据直接推出来。
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum SessionListRow {
    /// 会话行
    Session {
        id: String,
        title: String,
        /// 副行左侧的工作区标签（目录末段名）。
        ///
        /// `Some` = 会话**显式绑定**了该目录；`None` = 从未绑定，渲染侧给
        /// 「未绑定工作区」虚线兜底。**不要**在这里填全局默认目录
        /// （`[agent] working_directory`）：那是执行期的兜底，不是用户的选择，
        /// 老会话当年的默认目录还可能与今天不同，填进去就是伪造归属。
        ws: Option<String>,
        /// 副行右侧：相对时间（`3 小时前`；空串则不画）
        meta: String,
        /// 该会话正在跑的后台任务数（>0 显示红色角标）
        tasks: usize,
        /// 该会话是否在等用户回答追问（`ask_user` 挂起）。
        ///
        /// 判据是 [`crate::ClientApp::session_awaiting_answer`]——当前会话看
        /// `clarification`，切走过的会话看它自己那份 parked 快照。与顶部 Tab（1.3.1
        /// 已删除）曾用
        /// **同一份**判据：两处显示不一致比都不显示更糟。
        awaiting: bool,
        selected: bool,
        /// 该行是否来自「已归档」视图（ADR-061）。
        ///
        /// 决定行内操作按钮：主列表给「归档」，归档视图给「取消归档」。
        /// 归档状态**不放进 `SessionRow`**：它是视图属性而不是会话属性，
        /// 同一个会话在两个视图里各出现一次（不会同时在）。
        archived: bool,
    },
    /// 列表底部折叠的「查看更多 (n)」行
    More { hidden: usize },
}
/// 目录选择器选中的目录用在哪里。
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum PickerTarget {
    /// 绑定到当前会话（`PUT /sessions/{id}/workspace`）
    Session,
    /// 作为下一个新会话的待绑定目录（本地状态，首条消息时下发）
    NewSession,
    /// 搬迁数据目录：选中后**先弹确认**，不直接改配置
    ///
    /// 与上面两个的区别是「选中 ≠ 生效」：搬迁会停服务、复制几百兆、再改配置，
    /// 一步走错代价很大，所以选完目录还要过一道确认框。
    DataDir,
}

impl PickerTarget {
    /// 稳定标识（自动化 API 契约值）。
    pub(crate) fn key(self) -> &'static str {
        match self {
            PickerTarget::Session => "session",
            PickerTarget::NewSession => "new_session",
            PickerTarget::DataDir => "data_dir",
        }
    }
}

#[derive(Clone)]
/// 需要用户确认的模态对话框（自绘覆盖层，不依赖组件库 Dialog）。
pub(crate) enum Dialog {
    /// 删除会话确认
    DeleteSession { id: String, title: String },
    /// 重命名会话（输入框实体在 `ClientApp::dialog_input`）
    RenameSession { id: String },
    /// 新建会话并绑定工作目录（「＋新目录」；输入框实体同上）
    /// 目录选择器（逐级浏览后选定）
    WorkspacePicker { target: PickerTarget },
    /// 回退内置种子（`POST /roles/{name}/reset`）
    ResetRole { name: String },
    /// 退役删除角色（`DELETE /roles/{name}`）
    DeleteRole { name: String },
    /// 归档技能（`DELETE /skills/{id}`：软删除到 `skill/_archive/`，可恢复）
    DeleteSkill { id: String },
    /// 删除定时任务（`DELETE /scheduled-tasks/{id}`：**直接删掉，无法恢复**）。
    ///
    /// 这个确认框是补上的：此前列表里的「删除」按钮直接发 DELETE，用户点错一下任务
    /// 就没了（实测发生过，只能从该任务的会话历史里把 prompt 原样捞回来）。
    DeleteSchedTask { id: String, name: String },
    /// 文件选择弹窗（**GPUI 自绘**，不是 OS 对话框 —— 所以自动化点得到）
    FilePicker,
    /// 回退到某条用户输入之前（`POST /sessions/{id}/messages/delete`，ADR-040 事务）
    RollbackMessage {
        session_id: String,
        message_id: String,
        /// 该消息开头若干字，确认框里给用户看「回退到哪」
        preview: String,
        /// 该消息的**完整正文**：回退成功后要放回输入框（用户实测指出
        /// 「回退的那个用户消息没有回到输入框中，导致要重新输入」）。
        text: String,
    },
    /// 审批「编辑后批准」：就地改写命令再批准。
    ///
    /// 后端语义（`RespondApprovalRequest.edited_command`）：编辑值**记入审计与
    /// 通知文本，实际执行仍由 agent 按原命令发起** —— 所以弹窗里必须写明，
    /// 否则用户会以为改了就按新的执行。
    EditApproval { request_id: String },
    /// 搬迁数据目录确认：目录选择器选完之后必过的一道。
    ///
    /// `target` 就是选中的新目录。确认后 `POST /config/migrate-data-dir` 只**写入
    /// 搬迁请求**并触发服务优雅关停；真正的复制 → 校验 → 改配置 → 删源发生在
    /// 服务停掉之后（ADR-023），所以文案里必须说清「要重开客户端」。
    DataDirMigrate { target: String },
    /// 改向量索引配置（集合名 / 维度）的保存前确认。
    ///
    /// 这两项的改动**不会报错**：换集合名 = 现有索引不再被使用（检索立刻全空），
    /// 改维度 = 表重建 + 全量重新嵌入（几分钟 + 嵌入费用）。所以保存前拦一道。
    VectorIndexChange { fields: Vec<String> },
}

impl Dialog {
    /// 稳定标识（自动化 API 契约值；`state.dialog.kind`）。
    pub(crate) fn key(&self) -> &'static str {
        match self {
            Dialog::DeleteSession { .. } => "delete_session",
            Dialog::RenameSession { .. } => "rename_session",
            Dialog::WorkspacePicker { .. } => "workspace_picker",
            Dialog::ResetRole { .. } => "reset_role",
            Dialog::DeleteRole { .. } => "delete_role",
            Dialog::DeleteSkill { .. } => "delete_skill",
            Dialog::DeleteSchedTask { .. } => "delete_sched_task",
            Dialog::FilePicker => "kb_file_picker",
            Dialog::RollbackMessage { .. } => "rollback_message",
            Dialog::EditApproval { .. } => "edit_approval",
            Dialog::DataDirMigrate { .. } => "data_dir_migrate",
            Dialog::VectorIndexChange { .. } => "vector_index_change",
        }
    }
}

// 左栏行由 `ClientApp::rebuild_session_rows` 直接产生（行类型混排 + 行高不一，
// 虚拟列表的等高测量在这里只会帮倒忙：实测「查看更多」行会与上一会话行重叠）。
// ===== 消息（不再用虚拟列表：高度不定，几十到 200 条直接布局更简单可靠）=====

/// 会话目标行。
///
/// 注意 `GET /goals` 的元素是**嵌套结构**：`{ goal: {title, status, ...},
/// progress, todo_total, todo_done }`（`server/src/api/goals/handlers.rs` 现场组装，
/// 不是 core 的 `Goal` 平铺）。早先按平铺解析导致标题空白、进度丢失。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GoalRow {
    pub(crate) title: String,
    pub(crate) status: String,
    /// 0-100（`todo_total == 0` 时为 0，表示「还没有子待办」）
    pub(crate) progress: u64,
    pub(crate) todo_total: u64,
    pub(crate) todo_done: u64,
}

/// 子智能体（角色）列表项：`GET /roles` 的 `roles[]`（`RoleSummary` 子集）。
#[derive(Clone, Debug)]
pub(crate) struct RoleRow {
    pub(crate) name: String,
    /// 来源：builtin / user / learned
    pub(crate) source: String,
    /// 状态：active / experimental
    pub(crate) status: String,
    pub(crate) version: u32,
    /// 职责一句话（系统提示首行）
    pub(crate) purpose: String,
    /// 工具白名单数量（None = 不限制）
    pub(crate) tool_count: Option<u64>,
    /// 模型（None = 回落主 Agent）
    pub(crate) model: Option<String>,
    /// `(调用次数, 成功率)`；无记录时 None
    pub(crate) usage: Option<(u32, f32)>,
}

/// 子智能体统计（`GET /roles/stats`）：页面顶部那条汇总。
#[derive(Clone, Debug, Default)]
pub(crate) struct RolesStats {
    pub(crate) total_calls: u32,
    /// 0-1
    pub(crate) success_rate: f32,
    /// `(任务类型, 次数)`
    pub(crate) by_task_type: Vec<(String, usize)>,
    /// `(角色名, 调用次数)`
    pub(crate) by_role: Vec<(String, u32)>,
}

/// 工作区目录树的一条（`GET /workspace/tree` 的 `entries[]`）。
#[derive(Clone, Debug)]
pub(crate) struct WsEntry {
    pub(crate) name: String,
    /// true = 目录（点进去），false = 文件（点开读）
    pub(crate) is_dir: bool,
    /// 相对工作区根的路径（如 `src/main.rs`）
    pub(crate) path: String,
    /// 文件大小（目录为 0）
    pub(crate) size: u64,
}

/// 工作区改动文件（`GET /workspace/diff` 的列表项）。
#[derive(Clone, Debug)]
pub(crate) struct WsDiffFile {
    /// 相对工作区根的路径
    pub(crate) path: String,
    /// modified / added / removed / binary / unchanged
    pub(crate) status: String,
    /// 旧文件行数（新增文件为 0）
    pub(crate) old_lines: u64,
    /// 新文件行数（删除文件为 0）
    pub(crate) new_lines: u64,
}

/// 角色详情（`GET /roles/{name}`）：完整系统提示 + 工具白名单。
#[derive(Clone, Debug, Default)]
pub(crate) struct RoleDetail {
    pub(crate) system_prompt: String,
    pub(crate) tools: Vec<String>,
}

/// 工具目录的一行（`GET /api/v1/tools`）。
///
/// 工具 = 原子化操作原语（系统内置），与「技能」（方法论）是两套概念：
/// 工具页展示可调用的原子操作，技能页展示 GEPA 学到的方法论。
#[derive(Clone, Debug)]
pub(crate) struct ToolRow {
    pub(crate) name: String,
    pub(crate) description: String,
    /// 参数 JSON Schema（详情页原样 pretty 打印，不另做表单）
    pub(crate) parameters: serde_json::Value,
}

/// 学习方法论技能（`GET /api/v1/skills` 的子集）。
///
/// 只列 `category == "custom"`：其余类是内置能力（文件/命令/网络），由工具面板覆盖。
/// 技能是**方法论文档**（无执行语义），所以只读查看，不做「运行」按钮。
#[derive(Clone, Debug)]
pub(crate) struct SkillRow {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) description: String,
    /// 领域（`gamedev` / `rust` / `general` …）：列表行的胶囊，不再当过滤条件用
    /// （`/skills` 本来就只返回 VFS 技能，旧代码按 `category == "custom"` 过滤是
    /// 历史遗留——那个字段现在承载的是领域）。
    pub(crate) category: String,
    /// 版本（空串 = 无版本信息，不显示 `v` 前缀）。
    pub(crate) version: String,
    /// 附件数（`references/` + `scripts/` + `assets/` 的文件数；旧形态为 0）。
    pub(crate) files_count: usize,
    pub(crate) updated_at: Option<String>,
}

/// 技能包里的一个附件（`GET /skills/{id}` 的 `files[]`）。
///
/// 只有路径、一句说明与大小——正文按需点开再拉（单个 references 就 12KB）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SkillFileRow {
    /// 相对技能根的路径（如 `references/queries-and-scheduling.md`）。
    pub(crate) path: String,
    /// 一句话说明（空则按文件名兜底）。
    pub(crate) hint: String,
    /// 正文大小（字节）。
    pub(crate) size_bytes: usize,
}

/// 技能使用统计的一行（`GET /api/v1/skills/stats` 的 `skills[]`）。
///
/// 方法论技能没有「执行成败」语义，这里只反映**采纳频率**与 handler 层异常。
#[derive(Clone, Debug)]
pub(crate) struct SkillStatRow {
    pub(crate) skill_id: String,
    pub(crate) total_calls: u64,
    pub(crate) success_calls: u64,
    pub(crate) avg_time_ms: f64,
}

/// 定时智能体任务（`GET /scheduled-tasks`）。
///
/// 间隔制（ADR-024）：`interval_secs` 是「距上次执行 ≥ 此值即触发」，
/// 服务未运行期间超期的任务在重启后补跑一次。时间戳是 **Unix 秒**（不是 RFC3339）。
#[derive(Clone, Debug)]
pub(crate) struct SchedTaskRow {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) interval_secs: u64,
    /// 调度规格的可读描述（后端 `effective_schedule().describe()`，如「每天 15:30」）。
    /// 旧服务器不返回该字段 → 回退成间隔描述。
    pub(crate) schedule_desc: String,
    /// 错过策略的可读描述（如「错过就跳过，等下一个时刻」）。
    pub(crate) missed_desc: String,
    /// **结构化**调度规格原样（后端 `schedule` 字段：`{"kind":"daily","at":"15:30"}`
    /// 等，与 `Schedule` 同形）。编辑表单靠它回填——`schedule_desc` 是给人看的
    /// 字符串，反解不回来。旧服务器不返回 → `None`（回填退化成间隔制）。
    pub(crate) schedule: Option<serde_json::Value>,
    /// **结构化**错过策略原样（`{"kind":"skip"}` / `{"kind":"within","grace_secs":…}`）。
    pub(crate) missed: Option<serde_json::Value>,
    pub(crate) workspace: String,
    pub(crate) prompt: String,
    pub(crate) enabled: bool,
    /// 上次执行时间（RFC3339；统一口径——历史上这里是 epoch 秒）
    pub(crate) last_run_at: Option<String>,
    /// 下次预计执行时间（RFC3339）
    pub(crate) next_run_at: Option<String>,
    pub(crate) last_result: Option<String>,
}

/// 记忆条目（`GET /memory` 的 `memories[]`）。
///
/// 后端已把三类来源聚合齐（`memory/` 事实与决策、`user/` 画像、`agent/patterns` 模式），
/// 并只返回叶子（目录只是导航中间节点）。三层内容是 VFS 的 L0/L1/L2：
/// 列表看 L0（abstract），详情默认展 L1（overview），L2（detail）按需展开。
#[derive(Clone, Debug)]
pub(crate) struct MemoryRow {
    pub(crate) uri: String,
    pub(crate) name: String,
    pub(crate) relative_path: String,
    pub(crate) importance: f32,
    pub(crate) updated_at: String,
    pub(crate) tags: Vec<String>,
    pub(crate) abstract_text: Option<String>,
    pub(crate) overview_text: Option<String>,
    pub(crate) detail_text: Option<String>,
}

/// 洞察页总览（`GET /stats`）。
///
/// 四个追踪面：技能（方法论采纳）、工具（原子操作调用）、文档（VFS 访问）、搜索。
#[derive(Clone, Debug, Default)]
pub(crate) struct InsightStats {
    pub(crate) total_skills_tracked: u64,
    pub(crate) total_skill_calls: u64,
    pub(crate) total_tools_tracked: u64,
    pub(crate) total_tool_calls: u64,
    pub(crate) total_docs_tracked: u64,
    pub(crate) total_searches: u64,
}

/// 模型用量总计（`GET /usage/stats` 的 `total`）。
#[derive(Clone, Debug, Default)]
pub(crate) struct UsageTotal {
    pub(crate) calls: u64,
    pub(crate) uncached_input: u64,
    pub(crate) cached_input: u64,
    pub(crate) completion_tokens: u64,
    pub(crate) total_tokens: u64,
    pub(crate) cache_hit_rate: f64,
}

impl UsageTotal {
    /// 从 `/usage/stats` 的 `total` 字段解析（`null` / 缺段 → `None`）。
    ///
    /// 单一实现：洞察页与设置页的用量统计共用这一份口径，不各写一份 6 字段解构。
    pub(crate) fn from_json(v: Option<&serde_json::Value>) -> Option<Self> {
        let t = v.filter(|v| !v.is_null())?;
        Some(Self {
            calls: t.get("calls").and_then(|v| v.as_u64()).unwrap_or(0),
            uncached_input: t
                .get("uncached_input")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            cached_input: t.get("cached_input").and_then(|v| v.as_u64()).unwrap_or(0),
            completion_tokens: t
                .get("completion_tokens")
                .and_then(|v| v.as_u64())
                .unwrap_or(0),
            total_tokens: t.get("total_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
            cache_hit_rate: t
                .get("cache_hit_rate")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0),
        })
    }
}

/// 按天聚合的一行（`GET /usage/stats` 的 `series[]`）。
///
/// 仓储只返回**库里真有调用**的日子；折线图要在时间轴上连续，所以补零这件事
/// 在 [`Self::filled`] 里做——把中间缺的那些天填成 0，否则曲线会把「那天没干活」
/// 画成「从两天前直接连到今天」，看起来像一直在用。
#[derive(Clone, Debug, Default)]
pub(crate) struct UsageDay {
    pub(crate) date: String,
    pub(crate) calls: u64,
    pub(crate) uncached_input: u64,
    pub(crate) cached_input: u64,
    pub(crate) completion_tokens: u64,
    pub(crate) total_tokens: u64,
}

impl UsageDay {
    /// 从 `/usage/stats` 的 `series[]` 解析（缺段 → 空表；日期为空的项丢弃）。
    pub(crate) fn from_json_array(v: Option<&serde_json::Value>) -> Vec<Self> {
        v.and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|d| {
                        Some(Self {
                            date: d.get("date")?.as_str()?.to_string(),
                            calls: d.get("calls").and_then(|v| v.as_u64()).unwrap_or(0),
                            uncached_input: d
                                .get("uncached_input")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0),
                            cached_input: d
                                .get("cached_input")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0),
                            completion_tokens: d
                                .get("completion_tokens")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0),
                            total_tokens: d
                                .get("total_tokens")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// 总 token：**用服务端算好的那一列**，缺了才自己加。
    ///
    /// 服务端的 `total_tokens` 是记账时写下的原始值；自己把三项相加只在
    /// 老数据（该列为 0）时兜底，避免两边口径在四舍五入之外又分叉一次。
    pub(crate) fn total(&self) -> u64 {
        if self.total_tokens > 0 {
            self.total_tokens
        } else {
            self.uncached_input + self.cached_input + self.completion_tokens
        }
    }

    /// 每次调用的平均 token（没调用则 0）。
    pub(crate) fn per_call(&self) -> f64 {
        if self.calls == 0 {
            0.0
        } else {
            self.total() as f64 / self.calls as f64
        }
    }

    /// 把稀疏的按天行补成**连续日期**序列（缺的天填全零）。
    ///
    /// 输入须按日期升序（仓储的 SQL 已 `ORDER BY d`）。不补零的后果不是"少几个点"
    /// 那么轻：折线会从「三天前」直接连到「今天」，看起来像这三天一直在用。
    pub(crate) fn fill_gaps(rows: &[UsageDay]) -> Vec<UsageDay> {
        let (Some(first), Some(last)) = (rows.first(), rows.last()) else {
            return Vec::new();
        };
        let mut out: Vec<UsageDay> = Vec::new();
        let mut cursor = first.date.clone();
        let mut ix = 0usize;
        // 上限兜底：日期异常时不至于死循环（10 年足够）
        while cursor.as_str() <= last.date.as_str() && out.len() < 3_600 {
            if rows.get(ix).map(|r| r.date.as_str()) == Some(cursor.as_str()) {
                out.push(rows[ix].clone());
                ix += 1;
            } else {
                out.push(UsageDay {
                    date: cursor.clone(),
                    ..Default::default()
                });
            }
            match next_day(&cursor) {
                Some(next) => cursor = next,
                None => break,
            }
        }
        out
    }
}

/// `YYYY-MM-DD` 的次日（解析失败 → `None`）。
///
/// 只为补零服务，不引日期库：客户端只需要"下一天"，闰年规则也就三行。
fn next_day(date: &str) -> Option<String> {
    let mut parts = date.split('-');
    let y: i32 = parts.next()?.parse().ok()?;
    let m: u32 = parts.next()?.parse().ok()?;
    let d: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || !(1..=12).contains(&m) || d == 0 {
        return None;
    }
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let dim = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if leap {
                29
            } else {
                28
            }
        }
    };
    if d > dim {
        return None;
    }
    let (y2, m2, d2) = if d < dim {
        (y, m, d + 1)
    } else if m < 12 {
        (y, m + 1, 1)
    } else {
        (y + 1, 1, 1)
    };
    Some(format!("{y2:04}-{m2:02}-{d2:02}"))
}

#[cfg(test)]
mod usage_day_tests {
    use super::*;

    #[test]
    fn next_day_handles_month_year_and_leap_boundaries() {
        assert_eq!(next_day("2026-11-18").as_deref(), Some("2026-11-19"));
        assert_eq!(next_day("2026-11-30").as_deref(), Some("2026-12-01"));
        assert_eq!(next_day("2026-12-31").as_deref(), Some("2027-01-01"));
        assert_eq!(next_day("2024-02-28").as_deref(), Some("2024-02-29"));
        assert_eq!(next_day("2026-02-28").as_deref(), Some("2026-03-01"));
        assert_eq!(next_day("bad"), None);
        assert_eq!(next_day("2026-13-01"), None);
    }

    /// 缺的天必须补成 0：不补的话折线会从「三天前」直接连到「今天」，
    /// 看起来像这三天一直在用。
    #[test]
    fn fill_gaps_marks_missing_days_as_zero() {
        let rows = vec![
            UsageDay {
                date: "2026-11-01".into(),
                calls: 3,
                uncached_input: 10,
                cached_input: 20,
                completion_tokens: 1,
                total_tokens: 31,
            },
            UsageDay {
                date: "2026-11-04".into(),
                calls: 1,
                ..Default::default()
            },
        ];
        let filled = UsageDay::fill_gaps(&rows);
        assert_eq!(filled.len(), 4, "11-01 ~ 11-04 共四天");
        assert_eq!(filled[1].date, "2026-11-02");
        assert_eq!(filled[1].calls, 0);
        assert_eq!(filled[1].total(), 0);
        assert_eq!(filled[3].calls, 1);
    }
}

/// 模型用量分组（`grouped[]`：按 model 或 provider）。#[derive(Clone, Debug)]
pub(crate) struct UsageGroup {
    pub(crate) group: String,
    pub(crate) calls: u64,
    pub(crate) total_tokens: u64,
    pub(crate) cache_hit_rate: f64,
    /// 未命中缓存的输入 token（设置页统计表用）
    pub(crate) uncached_input: u64,
    /// 命中缓存的输入 token
    pub(crate) cached_input: u64,
    /// 输出 token
    pub(crate) completion_tokens: u64,
}

impl UsageGroup {
    /// 从 `/usage/stats` 的 `grouped[]` 解析（缺段 → 空表；group 为空的项丢弃）。
    pub(crate) fn from_json_array(v: Option<&serde_json::Value>) -> Vec<Self> {
        v.and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|g| {
                        Some(Self {
                            group: g.get("group")?.as_str()?.to_string(),
                            calls: g.get("calls").and_then(|v| v.as_u64()).unwrap_or(0),
                            total_tokens: g
                                .get("total_tokens")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0),
                            cache_hit_rate: g
                                .get("cache_hit_rate")
                                .and_then(|v| v.as_f64())
                                .unwrap_or(0.0),
                            uncached_input: g
                                .get("uncached_input")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0),
                            cached_input: g
                                .get("cached_input")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0),
                            completion_tokens: g
                                .get("completion_tokens")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// MCP 服务器行（`GET /config/mcp/servers` 的展示子集）。#[derive(Clone, Debug)]
pub(crate) struct McpServerRow {
    pub(crate) name: String,
    pub(crate) command: String,
    pub(crate) args: Vec<String>,
    pub(crate) enabled: bool,
    pub(crate) description: String,
}

/// 服务健康信息（`GET /health`）。
///
/// `data_dir` 是**服务进程实际在用**的数据目录（比配置里的值更可信：两者不一致
/// 说明连到了另一个实例或配置刚改还没重启）。
#[derive(Clone, Debug, Default)]
pub(crate) struct HealthInfo {
    pub(crate) status: String,
    pub(crate) version: String,
    pub(crate) service: String,
    pub(crate) data_dir: String,
    pub(crate) pid: u32,
}

impl HealthInfo {
    /// 从 `/health` 响应解析。
    pub(crate) fn from_json(v: &serde_json::Value) -> Self {
        Self {
            status: v
                .get("status")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string(),
            version: v
                .get("version")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string(),
            service: v
                .get("service")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string(),
            data_dir: v
                .get("data_dir")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string(),
            pid: v.get("pid").and_then(|x| x.as_u64()).unwrap_or(0) as u32,
        }
    }
}

/// 命令执行底层的事实（`GET /api/v1/config/executor`）。
///
/// `kind` / `executable` 是**服务进程里已安装**的 spec（`auto` 时即探测结果），
/// `configured` 是配置里写的值——两者不同正是「我填 auto，到底选了哪个」的答案。
/// 只查这个接口，不在前端按平台二次推算：探测逻辑只能有一份（core 的
/// `executor::shell::resolve`）。
#[derive(Clone, Debug, Default)]
pub(crate) struct ExecutorShellInfo {
    /// 配置里的选择（可能是 `auto`）。
    pub(crate) configured: String,
    /// 配置里的可执行覆盖。
    pub(crate) shell_program: Option<String>,
    /// 生效的 shell 标识（`pwsh` / `powershell` / `cmd` / …）。
    pub(crate) kind: String,
    /// 生效的可执行绝对路径。
    pub(crate) executable: String,
    /// 固定参数模板。
    pub(crate) args: Vec<String>,
}

impl ExecutorShellInfo {
    /// 从接口响应解析（字段缺失一律回落空串，界面按「未知」处理）。
    pub(crate) fn from_json(v: &serde_json::Value) -> Self {
        let args = v
            .get("args")
            .and_then(|x| x.as_array())
            .map(|items| {
                items
                    .iter()
                    .filter_map(|a| a.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        Self {
            configured: v
                .get("configured")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string(),
            shell_program: v
                .get("shell_program")
                .and_then(|x| x.as_str())
                .map(str::to_string),
            kind: v
                .get("kind")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string(),
            executable: v
                .get("executable")
                .and_then(|x| x.as_str())
                .unwrap_or_default()
                .to_string(),
            args,
        }
    }

    /// 展示名（`pwsh` → PowerShell 7+；未知标识原样返回）。
    pub(crate) fn kind_label(&self) -> String {
        match self.kind.as_str() {
            "pwsh" => "PowerShell 7+（pwsh）".to_string(),
            "powershell" => "Windows PowerShell 5.1".to_string(),
            "cmd" => "cmd.exe".to_string(),
            "bash" => "bash".to_string(),
            "sh" => "sh".to_string(),
            "custom" => "自定义".to_string(),
            "" => "未知".to_string(),
            other => other.to_string(),
        }
    }
}

/// 调度器任务状态（`GET /scheduler/status` 的 `tasks[]`）。
#[derive(Clone, Debug)]
pub(crate) struct SchedStatusRow {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) interval_secs: u64,
    pub(crate) run_count: u64,
    pub(crate) last_run_ago_secs: u64,
    pub(crate) next_due_in_secs: u64,
}

/// 审批自动规则（`config.auto_approval_rules[]` 的展示子集）。
#[derive(Clone, Debug)]
pub(crate) struct ApprovalRuleRow {
    pub(crate) name: String,
    pub(crate) decision: String,
    pub(crate) enabled: bool,
}

/// 审批审计记录（`recent_records[]` 的展示子集）。
///
/// 「结果」是三元：`None` = 还没执行完 / `Some(true)` = 执行成功 / `Some(false)` = 失败。
#[derive(Clone, Debug)]
pub(crate) struct ApprovalHistRow {
    pub(crate) description: String,
    pub(crate) risk: String,
    pub(crate) decision: String,
    pub(crate) session_id: String,
    pub(crate) result: Option<bool>,
}

/// 知识条目（`GET /knowledge/entries`）。三层是否齐备决定详情能读哪些层。
#[derive(Clone, Debug)]
pub(crate) struct KbEntryRow {
    pub(crate) uri: String,
    pub(crate) name: String,
    pub(crate) is_dir: bool,
    pub(crate) has_abstract: bool,
    pub(crate) has_overview: bool,
    pub(crate) has_detail: bool,
    /// L0 摘要的一行摘录（后端已合并空白、限长 200 字符）。
    ///
    /// `name` 是摄入时算出的内容 sha256，列表里连成一片哈希没有信息量；
    /// 有摘录时用它当标题，`name` 退成第二行的短标记。
    pub(crate) abstract_excerpt: Option<String>,
}

/// 知识检索结果（`GET /knowledge/search` 的 `results[]`）。
#[derive(Clone, Debug)]
pub(crate) struct KbSearchRow {
    pub(crate) id: String,
    /// 正文预览（后端取 L2 开头 300 字）。
    ///
    /// 曾经这里恒为空（后端把内容留给前端按需 `read`，而前端没实现）——
    /// 搜索结果就只剩一排分数。现在内容随响应一次带回。
    pub(crate) content: String,
    /// 父目录路径（`knowledge/projects`）：一条结果落在哪个目录。
    pub(crate) source: String,
    /// 相似度，后端已钳到 0..1（原始向量分数可能为负，界面直接 ×100 当百分比）。
    pub(crate) score: f32,
    /// 标题 = 条目的 L0 摘要（一句人话）。
    ///
    /// 缺失时由 `id` 末段的短哈希兑底 —— `id` 末段是摄入时算出的内容 sha256。
    pub(crate) title: Option<String>,
}

/// 内嵌文件浏览器的一行（`GET /workspace/dirs?include_files=true`）。
#[derive(Clone, Debug)]
pub(crate) struct KbBrowseEntry {
    pub(crate) name: String,
    pub(crate) path: String,
    pub(crate) is_dir: bool,
    pub(crate) size: Option<u64>,
}

/// 设置页的 provider 行。
///
/// **含 api_key**：编辑时要把它回填进输入框，而 `set_value` 需要 `&mut Window`
/// （只有在点击处理器这种同步上下文里才有），所以不能在异步回调里回填——
/// 只能随列表一起取回来。这条缓存**只用于展示与回填**；保存时仍然重新 GET 配置
/// 再改（见 `save_provider`），不拿这份缓存去写。
#[derive(Clone, Debug)]
pub(crate) struct ProviderRow {
    pub(crate) name: String,
    pub(crate) endpoint: String,
    pub(crate) api_key: String,
    pub(crate) model_count: usize,
}

/// 解析 `ask_user` 工具调用参数里的问题列表。
///
/// 形态**唯一**（对齐后端 `AskUserParams`）：`arguments` 里只有 `questions` 数组，
/// 每个问题 `{question, options?}`。`arguments` 在事件里可能是 JSON 字符串或对象，
/// 两种都接（Tauri 版 `parseAskUserQuestions` 同口径）。
pub(crate) fn parse_ask_user(args: &serde_json::Value) -> Vec<(String, Vec<String>)> {
    let parsed: serde_json::Value = match args {
        serde_json::Value::String(s) => serde_json::from_str(s).unwrap_or(serde_json::Value::Null),
        v => v.clone(),
    };
    let mut out: Vec<(String, Vec<String>)> = Vec::new();
    if let Some(qs) = parsed.get("questions").and_then(|v| v.as_array()) {
        for q in qs {
            let question = q
                .get("question")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_string();
            let options: Vec<String> = q
                .get("options")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|o| o.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            if !question.is_empty() {
                out.push((question, options));
            }
        }
    }
    // 兼容「单个问题直接给 question/options」的朴素形态（没有 questions 数组）
    if out.is_empty() {
        if let Some(q) = parsed.get("question").and_then(|v| v.as_str()) {
            let options: Vec<String> = parsed
                .get("options")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|o| o.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            out.push((q.to_string(), options));
        }
    }
    out
}

/// 瞬时提示（右上角 toast）。
///
/// 为什么需要它：早先只有 `status` 一行状态文本，**每次轮询/操作都会覆盖**——
/// 一次失败提示常常在下一次 3s 轮询到达时就被抹掉，用户根本来不及看（Web 版用
/// toast 解决同一问题）。这里保留「状态行仍在」的兼容性，同时让错误**粘住一会**。
#[derive(Clone, Debug)]
pub(crate) struct Notice {
    pub(crate) text: String,
    /// 错误提示（红框、粘 10s）；普通提示 4s 淡出
    pub(crate) is_err: bool,
    pub(crate) at: std::time::Instant,
}

/// 待审批操作（对齐 `GET /api/v1/approval/status` 的 `pending_approvals[]`）。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ApprovalRow {
    pub(crate) request_id: String,
    pub(crate) description: String,
    pub(crate) risk: String,
    /// 具体操作（`approval_status` 里 `action` 的紧凑 JSON，截断展示）。
    ///
    /// 为什么必须有：只给 `action_description` 时用户根本看不到“到底要执行什么就
    /// 被要求批准”——而这个面板的存在意义就是让人看清再点。编辑后批准也从这里回填。
    pub(crate) action_detail: String,
}

/// 后台任务面板的一行（对齐 Tauri 版 `AgentTasksPanel` 的展示字段）。
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TaskRow {
    /// 任务 id（`bt_xxx` 委托 / `cmd_xxx` 终端；也是子代理的**子会话 id**）
    pub(crate) id: String,
    pub(crate) kind: String,
    pub(crate) status: String,
    pub(crate) description: String,
    /// 归属会话 id（左栏角标按它聚合；子代理/终端任务才有）
    pub(crate) parent_session_id: String,
    /// 终端输出尾部（后端 `OUTPUT_TAIL_MAX_BYTES` 截断；委托任务为空）
    pub(crate) output_tail: String,
    /// 失败原因（`failed` 时非空）
    pub(crate) error: String,
}

/// 消息内的一个展示块（口径对齐 Tauri 版 `MessageSegments` 的分段渲染）。
///
/// **工具执行结果不在段里**：后端 `MessageSegment` 只有 thinking / text / tool
/// 三种，结果挂在消息级 `tool_calls`（`ToolCallWithResult`），按 `id` 关联。
#[derive(Clone, Debug)]
pub(crate) enum Seg {
    /// 正文（Markdown 渲染）
    Text(String),
    /// 思考过程（折叠卡片；收起时显示最后一行）
    Thinking(String),
    /// 工具调用（卡片：展示意图 + 名称 + 参数；结果按 `id` 从 `tool_calls` 取）
    Tool {
        id: String,
        name: String,
        arguments: String,
        presentation: String,
    },
}

/// 工具调用 + 执行结果（与后端 `ToolCallWithResult` 同构）。
///
/// `result` 是**完整**内容（后端不截断），`duration_ms` / `error` 由
/// `Part::ToolResult` 推导 —— 三者共同决定卡片的状态角标与展开内容。
#[derive(Clone, Debug)]
pub(crate) struct ToolCall {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) arguments: String,
    pub(crate) presentation: String,
    pub(crate) result: Option<String>,
    pub(crate) duration_ms: Option<i64>,
    pub(crate) error: Option<String>,
}

#[derive(Clone, Debug)]
pub(crate) struct MsgRow {
    /// 消息 id（服务端稳定键）：回退/删除按它定位。
    /// 本地刚发出、还没落库的占位消息是空串（此时不提供回退入口）。
    pub(crate) id: String,
    /// 链上位置（服务端 `seq`，ADR-035 §4）。本地占位为 0。
    ///
    /// 为什么要留在行上：上滚分页的游标 `oldest_seq` 必须与**数据同源**——
    /// 头部被 `MAX_LOADED_MESSAGES` 裁掉后要能就地算出新游标，否则「加载更早」
    /// 会用失效的老游标白拉一页（早先只能靠响应里的 `next_before_seq`，裁完就失准）。
    pub(crate) seq: i64,
    pub(crate) role: String,
    /// SharedString（Arc 语义）：clone 是 O(1)，避免每帧复制正文
    pub(crate) text: gpui_kit::SharedString,
    /// 结构化分段：历史消息来自 `segments`，流式增量只有正文（segs 为空，用 text 兜底）
    pub(crate) segs: Vec<Seg>,
    /// 本条消息的工具调用（含结果）；段里的 `Tool` 按 `id` 找它取结果与耗时
    pub(crate) tool_calls: Vec<ToolCall>,
    /// 压缩点（`compression_marker`）：显示徽章，**不**渲染成用户气泡
    pub(crate) compression: bool,
    /// 本轮请求的 token 用量（`GET /messages` 每条都带）：上下文占用按会话恢复的取数点
    pub(crate) usage: Option<MsgUsage>,
    /// 用户消息携带的图片（data URL）：`data:image/png;base64,...`。
    /// 渲染时解码成 GPUI `Image`（不落盘——`Image::from_bytes` 直接吃字节）
    pub(crate) images: Vec<String>,
    /// 显示用时间（`HH:mm:ss`）。历史消息后端不下发 `timestamp`，只有本轮
    /// 新产生的 assistant 消息由本地打点（与 vite `startNewAssistantTurn` 同口径）
    pub(crate) ts: Option<String>,
}

/// 一轮产出物里的单个文件（`turn_artifacts` 事件 / 分页响应 `artifacts` 的元素）。
///
/// 手写解析而不是 derive：gui-native 只依赖 `serde_json`（不带 `serde` 派生），
/// 前端其余结构也都是从 `serde_json::Value` 逐字段取的。
#[derive(Clone, Debug)]
pub(crate) struct ArtifactRow {
    /// 相对工作区路径。
    pub(crate) path: String,
    /// `added` | `modified` | `removed`。
    pub(crate) status: String,
    /// 字节数。历史轮为 0（快照树只存哈希，不记大小），渲染时据此省略大小。
    pub(crate) size: u64,
}

impl ArtifactRow {
    /// 从服务端 JSON 解析；`path` 缺失视为坏数据（返回 `None`，调用方跳过该条）。
    pub(crate) fn from_json(v: &serde_json::Value) -> Option<Self> {
        let path = v.get("path")?.as_str()?.to_string();
        let status = v
            .get("status")
            .and_then(|s| s.as_str())
            .unwrap_or("modified")
            .to_string();
        let size = v.get("size").and_then(|s| s.as_u64()).unwrap_or(0);
        Some(Self { path, status, size })
    }
}

/// 一条消息携带的 token 用量（`/messages` 的 `usage` 与流式 `usage` 块同形）。
///
/// 上下文占用 = 最近一轮请求的 `prompt_tokens`——**不是** `total_tokens`
/// （后者含输出，语义是「本轮计费」，会把占用算高）。
#[derive(Clone, Copy, Debug)]
pub(crate) struct MsgUsage {
    pub(crate) prompt_tokens: u64,
    pub(crate) completion_tokens: u64,
    pub(crate) cache_read: u64,
}
