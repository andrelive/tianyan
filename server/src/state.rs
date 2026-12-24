//! Application State Module
//!
//! 提供精简版的应用状态管理，只负责状态存储和访问。
//! 构建逻辑已委托给 AgentBuilderFactory。

// 标准库
use std::sync::{Arc, Mutex};

// 外部 crate
use tokio::sync::RwLock;

// 内部 crate
use crate::scheduled_tasks::ScheduledAgentTaskManager;
use tianyan::agent::AgentCoordinator;
use tianyan::config::{ModelEntry, TianyanConfig};
use tianyan::db::Database;
use tianyan::goals::GoalStore;
use tianyan::knowledge::{IngestorConfig, KnowledgeIngestor};
use tianyan::model::spec::ModelSpec;
use tianyan::observability::execution_log::ExecutionLog;
use tianyan::observability::usage_log::UsageLog;
use tianyan::observability::usage_stats::UsageStats;
use tianyan::scheduler::TaskScheduler;
use tianyan::session::search::SessionRecall;
use tianyan::session::{PersistentSessionManager, SessionManager};
use tianyan::skills::SkillManager;
use tianyan::snapshot::SnapshotManager;
use tianyan::todos::TodoStore;
use tianyan::vfs::{SummaryEngine, VirtualFileSystemImpl};
use tianyan::{Result as TianyanResult, TianyanError};

use crate::agent_builder::AgentBuilderFactory;
use crate::api::clipboard::tool::ClipboardWriteTool;
use crate::api::clipboard::types::PendingCapture;
use crate::assembly::{ManifestAssemblies, PolicyAssemblies, ProviderAssemblies};
use crate::mcp_bridge::McpToolManager;
use crate::scheduled_tasks::tool::{ScheduleTaskTool, TaskAdminRequest, UpdateScheduledTaskTool};

/// 构造模型服务创建错误（统一错误前缀，避免调用点重复拼装）。
fn model_services_error(e: impl std::fmt::Display) -> TianyanError {
    TianyanError::Custom(format!("模型服务错误：模型服务创建失败：{e}"))
}

/// 构造组件工具清单（**server 自有能力**：`schedule_task` / `update_scheduled_task`）。
///
/// **顺序即注册顺序**（工具定义是提示词前缀的一部分，顺序抖动会白掉前缀缓存）。
/// 顺序：先「建」后「改」（`schedule_task` → `update_scheduled_task`）——与用户
/// 的操作流一致，也让目录生成与运行时装配同序。
///
/// 归属变更（ADR-049 期 1）：`todo` / `goal` 已随实现迁至 `plugins/tools-todo`，
/// 由**插件清单**在 `create_app_inner` 注册（server 库不依赖插件 crate，否则改
/// 一行工具就重编 server）。本清单只剩定时任务管理——它依赖 server 内部的
/// 定时任务管理器通道（`scheduled_task_tx`），属 server 自有能力。
///
/// 抽成纯函数便于单测——不依赖 `AppState` 的 DB / VFS / 模型服务。
pub(crate) fn build_component_tools(
    schedule_tx: Option<tokio::sync::mpsc::Sender<TaskAdminRequest>>,
) -> Vec<Arc<dyn tianyan::agent::DynamicToolExecutor>> {
    let mut tools: Vec<Arc<dyn tianyan::agent::DynamicToolExecutor>> = Vec::new();
    if let Some(tx) = schedule_tx {
        tools.push(Arc::new(ScheduleTaskTool::new(tx.clone())));
        tools.push(Arc::new(UpdateScheduledTaskTool::new(tx)));
    }
    tools
}

/// 按配置派生工作区快照管理器（配置了 `working_directory` 时启用）。
///
/// 组合根单点：`AppState::new` 与 `AppState::reload_agent` 共用——热重载
/// 必须用**新配置**重建（T0-12：旧实现沿用启动期实例，改工作目录后工具在
/// 新目录、快照/回退仍在旧目录；初始为 None 时热更新后快照永久不可用）。
fn build_snapshot_manager(config: &TianyanConfig) -> Option<Arc<SnapshotManager>> {
    config.agent.working_directory.clone().map(|workdir| {
        let root = config.storage.data_dir.join("snapshots");
        let workdir = std::path::PathBuf::from(workdir);
        tracing::info!(
            "工作区快照已启用: 目录={}, 存储={}",
            workdir.display(),
            root.display()
        );
        // `[snapshot]` 配置在装配处应用（单文件上限 + 额外排除）；缺节时用默认值，
        // 与改造前的硬编码行为逐字一致。
        Arc::new(SnapshotManager::new(root, workdir).with_snapshot_config(&config.snapshot))
    })
}

// ── 模型解析单一入口（组合根去重） ────────────────────────────────────────
//
// 全 server 各装配点（state.rs 工厂、agent_builder.rs、scheduler 任务注册）
// 的"从配置解析能力模型名"统一收敛于此，消除 6 份重复解析。

/// 解析 Chat 能力模型名（未配置时空串，由下游取默认）。
pub(crate) fn resolve_chat_model(config: &TianyanConfig) -> String {
    config
        .models
        .resolve(tianyan::config::ModelCapability::Chat)
        .map(|r| r.model)
        .unwrap_or_default()
}

/// 解析 Chat 能力提供商名（未配置时 None；会话级模型选择的默认路由兜底）。
pub(crate) fn resolve_chat_provider(config: &TianyanConfig) -> Option<String> {
    config
        .models
        .resolve(tianyan::config::ModelCapability::Chat)
        .map(|r| r.provider)
}

/// 解析 Chat 能力模型的上下文规格（显式 > 内置表 > 默认）。
///
/// 从已解析的 Chat [`tianyan::config::ModelRef`] 回查 provider 下的
/// [`tianyan::config::ModelEntry`]：显式字段优先，其次内置规格表，最后
/// 全局默认；模型未配置/未找到时返回 [`ModelSpec::default`]（不 panic），
/// 并输出 warn 日志提示静默降级（不再无声回退）。
pub(crate) fn resolve_chat_model_spec(config: &TianyanConfig) -> ModelSpec {
    let Some(model_ref) = config
        .models
        .resolve(tianyan::config::ModelCapability::Chat)
    else {
        tracing::warn!("chat 模型未解析到配置条目，使用默认规格 32K/8K");
        return ModelSpec::default();
    };
    let Some(provider) =
        tianyan::config::find_provider(&config.models.providers, &model_ref.provider)
    else {
        tracing::warn!(
            provider = %model_ref.provider,
            model = %model_ref.model,
            "chat 模型未解析到配置条目，使用默认规格 32K/8K"
        );
        return ModelSpec::default();
    };
    let Some(entry) = provider.models.iter().find(|m| m.name == model_ref.model) else {
        tracing::warn!(
            provider = %model_ref.provider,
            model = %model_ref.model,
            "chat 模型未解析到配置条目，使用默认规格 32K/8K"
        );
        return ModelSpec::default();
    };
    resolve_model_spec(&model_ref.provider, entry)
}

/// 解析单个模型的上下文规格（显式 > 内置表 > 默认），并输出结构化日志。
///
/// [`resolve_chat_model_spec`] 与 GET /api/v1/config 的 model_specs 填充共用，
/// 是"单模型解析"的唯一实现。日志分支：
/// - 显式配置字段 → `info`（显式配置）
/// - 命中内置规格表 → `info`（内置表匹配）
/// - 均未命中 → `warn`（默认规格降级，建议显式声明）
pub(crate) fn resolve_model_spec(provider_name: &str, entry: &ModelEntry) -> ModelSpec {
    let explicit = tianyan::model::spec::from_entry_fields(
        entry.context_length,
        entry.max_output_tokens,
        entry.max_input_tokens,
    );
    let spec = tianyan::model::spec::resolve_spec(explicit, provider_name, &entry.name);
    match explicit {
        Some(_) => {
            tracing::info!(
                provider = provider_name,
                model = %entry.name,
                context_length = spec.context_length,
                max_output_tokens = spec.max_output_tokens,
                "模型规格：显式配置"
            );
        }
        None => match tianyan::model::spec::builtin_spec(provider_name, &entry.name) {
            Some(_) => {
                tracing::info!(
                    provider = provider_name,
                    model = %entry.name,
                    context_length = spec.context_length,
                    max_output_tokens = spec.max_output_tokens,
                    "模型规格：内置表匹配"
                );
            }
            None => {
                tracing::warn!(
                    provider = provider_name,
                    model = %entry.name,
                    "模型未匹配内置规格表且未配置 context_length/max_output_tokens，使用默认规格 32K/8K，建议在配置中显式声明"
                );
            }
        },
    }
    spec
}

/// 解析嵌入模型名（TextEmbedding 优先，回退 MultimodalEmbedding）。
pub(crate) fn resolve_embedding_model(config: &TianyanConfig) -> String {
    config
        .models
        .resolve(tianyan::config::ModelCapability::TextEmbedding)
        .or_else(|| {
            config
                .models
                .resolve(tianyan::config::ModelCapability::MultimodalEmbedding)
        })
        .map(|r| r.model)
        .unwrap_or_default()
}

/// 解析 Vision 能力模型名。
pub(crate) fn resolve_vision_model(config: &TianyanConfig) -> String {
    config
        .models
        .resolve(tianyan::config::ModelCapability::Vision)
        .map(|r| r.model)
        .unwrap_or_default()
}

/// 构造知识导入器（唯一构造点：state.rs 工厂与 agent_builder 共用）。
pub(crate) fn build_knowledge_ingestor(
    config: &TianyanConfig,
    model_services: &crate::model_services::ModelServices,
    vfs: Arc<dyn tianyan::vfs::VirtualFileSystem>,
) -> KnowledgeIngestor {
    let chat_model = resolve_chat_model(config);
    let embedding_model = resolve_embedding_model(config);
    let vision_model = resolve_vision_model(config);

    KnowledgeIngestor::new(
        IngestorConfig::new()
            .with_embedding_model(&embedding_model)
            .with_summary_model(&chat_model)
            .with_vision_model(&vision_model),
        model_services.chat.clone(),
        model_services.embedding.clone(),
        model_services.vision.clone(),
        vfs,
    )
}

// 类型别名
type SharedConfig = Arc<RwLock<TianyanConfig>>;
type SharedAgent = Arc<RwLock<Arc<dyn AgentCoordinator>>>;

/// 角色注册表会话边界刷新（ADR-016：学习产物新会话立即可见）。
///
/// 与角色注册表同构：新会话创建时把 VFS 中角色（学习产物）增量合并进
/// 注册表；会话内不刷新（前缀稳定，prompt 缓存不失效）。
#[derive(Clone)]
pub struct RoleSync {
    store: tianyan::role_store::RoleStore,
    registry: Arc<tianyan::agent::RoleRegistry>,
}

impl RoleSync {
    /// 将 VFS 角色增量合并进注册表，返回新增角色数。
    pub async fn refresh(&self) -> TianyanResult<usize> {
        self.registry.refresh_from_store(&self.store).await
    }
}

/// 共享应用状态
///
/// 管理服务器核心组件的生命周期，包括 Agent、会话管理器、虚拟文件系统和摘要服务。
///
/// 本模块只负责状态存储和访问，不包含任何构建逻辑。
/// 构建逻辑已委托给 [`AgentBuilderFactory`]。
#[derive(Clone)]
pub struct AppState {
    /// Core Agent 实例（支持热重载）
    agent: SharedAgent,
    /// 应用配置
    config: SharedConfig,
    /// 会话管理器
    session_manager: Arc<dyn SessionManager>,
    /// 虚拟文件系统（所有组件共享）
    vfs: Arc<VirtualFileSystemImpl>,
    /// 技能管理器（VFS 命名空间访问；技能列表/详情/执行 API 数据源）
    skill_manager: Arc<SkillManager>,
    /// 角色 VFS 存储（ADR-016：角色列表/详情/会话 API 的权威数据源）。
    role_store: tianyan::role_store::RoleStore,
    /// 角色注册表（ADR-016：与 Agent 共享同一 Arc；会话边界刷新目标）。
    role_registry: Arc<tianyan::agent::RoleRegistry>,
    /// 使用统计追踪器
    usage_stats: Arc<UsageStats>,
    /// 结构化 Trace 收集器（G6：span 持久化与回放查询）
    trace_collector: Arc<tianyan::observability::trace::TraceCollector>,
    /// 执行记录日志（ADR-017 GEPA 数据层：execution_stats 等统计工具）
    execution_log: Arc<ExecutionLog>,
    /// 会话回忆服务（ADR-017 决策 6：FTS5 消息索引）
    session_recall: Arc<SessionRecall>,
    /// 会话权威存储（ADR-018：SQLite 表为唯一真相；vfs_read 兼容层依赖）
    session_store: Arc<tianyan::session::store::SessionStore>,
    /// 会话工作集注册表（ADR-035：读侧缓存 + **写侧收口**——API 会话写路径
    /// 唯一通道；与 Agent 共享同一 Arc）。
    working_sets: Arc<tianyan::agent::working_set::WorkingSetRegistry>,
    /// 清单组工厂（ADR-049 期 4b；组内三根插槽的语义见 `crate::assembly`）。
    ///
    /// 存下来供 [`Self::reload_agent`] 复用——**为什么存**（逐根插槽的原话）：
    ///
    /// - 工具管线（ADR-049 期 3-T5：观测监听器 + 输出落盘的实现已出 core，
    ///   `plugins/tool-pipeline`）：配置热重载会重建 agent，落盘预算
    ///   （`[tool_output]`）与观测接线必须跟着**新配置**走。`None` = 未装配 →
    ///   不注册任何 post-execute 监听器（不落盘 + 观测全停）+ 装配期告警。
    /// - `task_factory` 只在 `start_server_inner` 注册定时任务时用（本结构不持有它）；
    ///   `plugin_factory` 另有自己的槽位（[`Self::plugin_factory`]，可热插拔）。
    manifests: ManifestAssemblies,
    /// 策略组工厂（ADR-049 期 4b；实现均已出 core，见 `plugins/policy-*`）。
    ///
    /// 存下来供 [`Self::reload_agent`] 复用——**为什么存**（逐根插槽的原话）：
    ///
    /// - 审批门控（期 3-T1）：配置热重载会重建 agent，审批规则
    ///   （`approval_mode` / 黑名单 / 白名单 / 总是询问）必须跟着**新配置**走，
    ///   不能沿用旧实例。`None` = 未装配（工具走「未装配直接放行」分支）。
    /// - 上下文策略（期 3-T2）：配置热重载会重建 agent，注入顺序 / 压缩窗口 /
    ///   检索参数必须跟着**新配置与新模型规格**走。`None` = 未装配
    ///   （`AgentBuilder` 用 `NullContextPort` 兜底 + 告警；`start_server*` 入口另有硬守卫）。
    /// - 任务结果自审器（期 3-T3）：评审模型名来自配置（`resolve_chat_model`），
    ///   配置热重载后必须用**新模型**重建自审器。`None` = 未装配（`background_self_review`
    ///   为真时不装配自审器 + 装配期告警）。
    policies: PolicyAssemblies,
    /// provider 组工厂（ADR-049 期 4b；实现均已出 core，见 `plugins/provider-*`）。
    ///
    /// 存下来供 [`Self::reload_agent`] 复用——**为什么存**（逐根插槽的原话）：
    ///
    /// - 聊天 / 视觉 provider（期 2 序 6）：配置热重载会重建模型服务，模型 / API Key /
    ///   方言 / 头绑定都可能已改，客户端池必须跟着**新配置**走（不能沿用旧实例）。
    ///   `None` = 未装配（`ModelServices` 用 core 的「未配置」降级服务 + 装配期告警）。
    /// - 嵌入 provider（期 2 序 6）：与聊天 / 视觉同一理由（嵌入模型切换后 VFS 检索
    ///   必须立即生效）。
    providers: ProviderAssemblies,
    usage_log: Arc<UsageLog>,
    /// 工作区快照管理器（配置了 working_directory 时启用）
    /// 工作区快照管理器（配置了 working_directory 时启用）。
    ///
    /// `std::sync::RwLock`（同步、只瞬时持锁）：读多写少——每次请求读一次，
    /// 仅配置热重载写一次；保持 getter 同步以免波及全部调用点（T0-12：
    /// 热重载必须换成**新工作目录**的实例，不能沿用启动期实例）。
    snapshot_manager: Arc<std::sync::RwLock<Option<Arc<SnapshotManager>>>>,
    /// 模型服务（chat/embedding/vision，全组件共享；配置热更新时重建）
    ///
    /// 容器类型自 ADR-049 期 2 序 6 起属于装配层（`crate::model_services`）：core 不再有
    /// 「容器 + 构造器」，只有契约与载荷。
    model_services: Arc<RwLock<crate::model_services::ModelServices>>,
    /// MCP 客户端生命周期管理器（跨 agent reload 保持连接一致）
    mcp_tools: Arc<McpToolManager>,
    /// 当前已注册到 agent 的 **MCP 工具撤销句柄**（ADR-064：差分撤销的唯一凭证）。
    ///
    /// 为什么必须保存：撤销是**带身份**的（代次校验）。没有句柄就无法在 MCP 服务器
    /// 被移除时，把它的工具从**运行中**的注册表里摘掉——只能重建整个 agent；
    /// 而重建会丢掉进行中会话的上下文缓存与模型客户端池。
    /// 重建 agent 时整批清空（旧句柄指向已销毁的旧工具表）。
    ///
    /// `Arc` 包裹（与 `clipboard_outbox` 同惯例）：`AppState` 是 `Clone` 的，
    /// 而 `tokio::sync::Mutex` 本身不是；`Arc` 同时保证 clone 出去的句柄共享**同一批**
    /// 注册凭证（各自持有一份 `Vec` 会让撤销漏掉对方注册的工具）。
    mcp_registrations: crate::mcp_registrations::RegistrationSlot,
    /// 定时任务调度器（无启用的模型 Provider 时为 None，在 `start_server` 中装配）
    scheduler: Arc<RwLock<Option<Arc<TaskScheduler>>>>,
    /// 定时智能体任务管理器（start_server 创建后装配；无 Provider 时为 None）。
    scheduled_agent_tasks: Arc<RwLock<Option<Arc<ScheduledAgentTaskManager>>>>,
    /// 定时任务管理请求通道发送端（`schedule_task` / `update_scheduled_task`
    /// **跨 agent 重建复用**）。
    ///
    /// 组件工具是逐次注入的：通道若随 agent 重建而丢，热重载后 `schedule_task`
    /// 会静默消失（直到重启进程）。由 [`Self::attach_agent_task_manager`]
    /// 创建一次，[`Self::component_dynamic_tools`] 每次装配时克隆同一发送端。
    scheduled_task_tx: Arc<RwLock<Option<tokio::sync::mpsc::Sender<TaskAdminRequest>>>>,
    /// 待办清单存储（todos.json；用户跟踪多步任务）。
    todo_store: Arc<TodoStore>,
    /// 目标存储（goals.json；长期目标 + 进度跟踪）。
    goal_store: Arc<GoalStore>,
    /// 全系统共享 SQLite（ADR-005；后台任务持久化/唤醒，ADR-013）
    sqlite_db: Arc<Database>,
    /// 事件总线（T1 事件驱动：文件监听/webhook → 处理器/唤醒）
    event_bus: Arc<tianyan::events::EventBus>,
    /// 服务关停标志（Ctrl+C / SIGTERM / 桌面端退出时置位）。
    ///
    /// 流式请求据此取消进行中的 AgentLoop，使优雅关停不被长连接阻塞。
    shutdown_flag: Arc<std::sync::atomic::AtomicBool>,
    /// 剪贴板 outbox（agent `clipboard_write` 工具 → tauri 轮询消费）。
    ///
    /// 挂载于 AppState：配置热更新只重建 agent，此状态跨请求/跨重载保持。
    clipboard_outbox: Arc<Mutex<Vec<String>>>,
    /// 剪贴板 pending（capture 存 → 前端确认（respond）消费）。
    clipboard_pending: Arc<RwLock<Option<PendingCapture>>>,
    /// 用户问题服务（ask_user 同步等待用户回答；回答端点提交入口）。
    user_questions: Arc<tianyan::agent::user_questions::UserQuestionService>,
    /// 插件清单工厂（**跨 agent 重建复用**）。
    ///
    /// 由装配层在 `create_app_inner` 注入；`reload_agent` 重建 agent 后用它重新
    /// 注册插件工具——否则配置热重载 / 模型切换 / MCP 变更会让全部插件工具
    /// （`read_file` / `glob` / `grep` / `repo_map` / `todo` / `goal` …）永久丢失。
    plugin_factory: Arc<RwLock<Option<crate::ToolPluginFactory>>>,
    /// 子智能体消息流事件广播（ADR-026：GET /tasks/stream SSE 订阅源）。
    pub(crate) task_event_tx: tokio::sync::broadcast::Sender<String>,
    /// 会话租约注册表（ADR-041）：控制面互斥（Stream / DestructiveOp）+ 命令幂等。
    /// `Stream` 携带取消标志（「停止」端点经此置位）；`DestructiveOp` 期间挡住新流。
    session_leases: Arc<crate::session_leases::SessionLeases>,
    /// 服务器优雅关停信号发送端（数据目录搬迁等 API 触发重启用；
    /// start_server 装配，未装配时为 None）。
    shutdown_tx: Arc<Mutex<Option<tokio::sync::watch::Sender<bool>>>>,
}

impl AppState {
    /// 创建新的应用状态
    ///
    /// 使用 AgentBuilderFactory 初始化所有组件。
    ///
    /// # Arguments
    /// * `config` - 应用配置
    /// * `vfs` - 虚拟文件系统实例
    ///
    /// # Returns
    /// * `TianyanResult<Self>` - 成功返回 AppState，失败返回错误
    ///
    /// # Errors
    /// * 配置验证失败时返回 InvalidConfig 错误
    /// * 模型服务注册失败时返回 ModelService 错误
    /// * Agent 构建失败时返回 AgentCreation 错误
    ///
    /// 插槽形参 3 个（三组），ADR-049 期 4b：`manifests`（清单组）/ `policies`
    /// （策略组）/ `providers`（模型 provider 组）。期 4b 之前这里是 7 个平铺的
    /// `Option<Factory>`（审批 / 上下文 / 自审 / 复审 / 聊天视觉 / 嵌入 / 工具管线），
    /// 收敛成组后形参降到 6 个（含 `config` / `vfs` / `database`），`too_many_arguments`
    /// 豁免随之删除。
    ///
    /// 仍保持与其余启动入口同形的显式传参，而不是把整个 `AssemblyServices` 塞进
    /// 组合根——后者会让「组合根到底用了哪些能力」变得不可见（`storage` 组在 VFS
    /// 初始化时就用完了，不该出现在这里）。
    pub async fn new(
        config: TianyanConfig,
        vfs: Arc<VirtualFileSystemImpl>,
        database: Arc<Database>,
        manifests: ManifestAssemblies,
        policies: PolicyAssemblies,
        providers: ProviderAssemblies,
    ) -> TianyanResult<Self> {
        // VFS 技能管理器（技能 = VFS 方法论文档；列表/详情/执行 API 数据源）
        let skill_manager = Arc::new(SkillManager::new(vfs.clone()));

        // 初始化使用统计（复用全系统共享的 SqliteDb，ADR-005：单连接）
        let usage_stats = UsageStats::new(database.clone())?;

        // 初始化结构化 Trace（G6：span 持久化与回放；失败仅告警）
        let trace_collector = tianyan::observability::trace::TraceCollector::new(database.clone())
            .map_err(|e| TianyanError::Custom(format!("TraceCollector 初始化失败：{e}")))?;

        // 初始化执行记录日志（ADR-017 GEPA 数据层；共享 SqliteDb 连接）
        let execution_log = ExecutionLog::new(database.clone())?;

        // 初始化会话回忆服务（ADR-017 决策 6：FTS5 消息索引；共享 SqliteDb 连接）
        let session_recall = SessionRecall::new(database.clone())?;
        // 初始化会话权威存储（ADR-018：SQLite 表为唯一真相，VFS 会话例外）
        let session_store = tianyan::session::store::SessionStore::new(database.clone())?;

        // 会话工作集注册表（ADR-035：读侧缓存 + 写侧收口）——server 侧与 Agent
        // 共享**同一 Arc**：API 写路径（删消息/重做/标题/删除会话）必须经它，
        // 否则缓存与库分叉（一致性由单一写入口保证；`ensure` 校验仅作违规探测）。
        let working_sets =
            tianyan::agent::working_set::WorkingSetRegistry::new(Some(session_store.clone()));

        // 初始化 LLM 用量日志（token 统计；共享 SqliteDb 连接）
        let usage_log = UsageLog::new(database.clone())?;

        // 初始化工作区快照管理器（配置了 working_directory 时启用；
        // 与 reload_agent 共用同一构造助手）
        let snapshot_manager = build_snapshot_manager(&config);

        // MCP 工具桥接：**后台连接**（启动时延治理，1.0.1）
        //
        // 此前这里是 `mcp_tools.sync(&config.mcp.servers).await`——同步等待所有 MCP
        // 服务器，而 `npx` 冷启动实测 **12 秒**、缓存热 3 秒。它在 `AppState::new` 里
        // await 的后果是：阻塞 `create_app` → Axum 不开始服务 → tauri 侧 `/health`
        // 探测一直失败 → **窗口延迟显示十几秒**（实测日志：前置 1.5s + MCP 12s）。
        //
        // MCP 是**可选增强**（连不上不影响对话），不该卡启动。因此启动期动态工具
        // 只有剪贴板（组件工具由 `component_dynamic_tools` 单独注入），MCP 工具交给
        // [`Self::spawn_mcp_warmup`] 在服务就绪后后台连接、**注入运行中的 agent**
        // ——不重建 agent，也不与用户此刻的对话争锁。
        let mcp_tools = Arc::new(McpToolManager::with_image_dir(
            config.storage.data_dir.join("mcp_images"),
        ));
        // 剪贴板 outbox（组合根收敛：ClipboardWriteTool 与 API 层共享同一实例；
        // 配置热更新只重建 agent，此状态跨请求/跨重载保持）
        let clipboard_outbox = Arc::new(Mutex::new(Vec::new()));
        let dynamic_tools: Vec<Arc<dyn tianyan::agent::DynamicToolExecutor>> =
            vec![Arc::new(ClipboardWriteTool::new(clipboard_outbox.clone()))];
        tracing::info!(
            tool_count = dynamic_tools.len(),
            mcp_pending = config.mcp.servers.iter().filter(|s| s.enabled).count(),
            "启动期动态工具已就绪（MCP 工具由后台预热补充，不阻塞启动）"
        );

        // 构建 Agent（传入 vfs + 技能组件 + 共享模型服务 + MCP 动态工具；
        // session_manager / trace_collector 与 API 层共享同一实例——组合根收敛）
        // 两个 provider 插槽取自 `providers` 组（ADR-049 期 4b）。
        let llm_factory = providers.llm_factory();
        let embed_factory = providers.embed_factory();
        let model_services = crate::model_services::ModelServices::from_factories(
            &config.models,
            llm_factory.as_ref(),
            embed_factory.as_ref(),
        )
        .map_err(model_services_error)?;
        // 嵌入用量入账（Agent 侧实例：摘要任务/角色路由等也调嵌入）。
        // provider 名由全量 config 解析（与 VFS 侧同策略、同表）。
        crate::embedding_usage::attach_embedding_usage_sink(
            &model_services,
            usage_log.clone(),
            &config,
        );
        // ADR-016：角色注册表从 VFS 加载（内置种子 + 配置签名 upsert + 演化实体）
        let role_store = tianyan::role_store::RoleStore::new(vfs.clone());
        let role_registry = Arc::new(
            tianyan::agent::RoleRegistry::load_persisted(&role_store, &config.agent_roles).await?,
        );
        // ADR-016 P3：角色向量路由（suggest_role 工具）
        let role_router = Arc::new(tianyan::agent::RoleRouter::new(
            role_store.clone(),
            model_services.embedding.clone(),
            resolve_embedding_model(&config),
        ));

        // 创建持久化会话管理器（唯一实例：Agent 与 API 层共享，避免双写；
        // ADR-018：基于 SessionStore（SQLite 权威存储），append 时事务内同步 FTS）
        let session_manager = Arc::new(PersistentSessionManager::new(session_store.clone()));
        // 用户问题服务（ask_user 同步等待用户回答；回答端点与 Agent 共享同一实例）
        let user_questions = Arc::new(tianyan::agent::user_questions::UserQuestionService::new());
        // 子智能体消息流事件广播（ADR-026：面板实时流式；SSE 订阅源）
        let (task_event_tx, _) = tokio::sync::broadcast::channel::<String>(256);
        let task_event_sink: Arc<dyn tianyan::agent::background::TaskEventSink> =
            Arc::new(crate::agent_builder::TaskEventBroadcaster {
                tx: task_event_tx.clone(),
            });
        // ADR-039：`BroadcastingSessionManager` 装饰器已删除（写方法从
        // `SessionManager` trait 移除后 wrapper 退化为空壳）——边界消息推送经
        // 工作集 `append` 的回调（`event_push::push_boundary_event`）承担。
        let session_manager: Arc<dyn SessionManager> = session_manager;
        // ADR-035 §3 补记：写侧收口后所有写入经工作集（`ws.append`），不再经
        // `SessionManager` wrapper——边界消息（System 通知 / 压缩点）的
        // 「落库即推送」改挂在工作集 `append` 上（同一门控与映射；core 不感知
        // 通道，回调由本装配层注入）。支持**后注入**：对已加载与后续新建的
        // 工作集一并生效（共享回调槽）。
        {
            let tx = task_event_tx.clone();
            working_sets.set_boundary_push(Arc::new(
                move |sid: &str, msg: &tianyan::common::types::StructuredMessage| {
                    crate::event_push::push_boundary_event(&tx, sid, msg);
                },
            ));
        }
        // 审批门控（ADR-049 期 3-T1）：**实现已出 core**（`plugins/policy-approval`），
        // 组合根经 `ApprovalGateFactory` 建实例。必须在构造 Agent 之前建：
        // 门控要绑定与 Agent **同一个**工作集（ADR-039：审批挂起通知的唯一写入口）
        // 与通知通道。`None`（未装配）→ builder 打 `warn!`，工具走
        // 「未装配直接放行」分支（默认配置本就是 `ApprovalMode::Autonomous`，
        // 且命令黑名单在 `SecurityPolicy` 守卫层另有拦截——降级代价比存储低一个量级）。
        let notification_sink = crate::notification::global_notification_sink();
        let approval_gate = policies.approval_factory().as_ref().map(|factory| {
            factory(
                &config.security,
                working_sets.clone(),
                notification_sink.clone(),
            )
        });
        // 上下文策略（ADR-049 期 3-T2）：**实现已出 core**（`plugins/policy-context`），
        // 组合根经 `ContextFactory` 建实例。能力集合在此组装：`usage_stats` 与
        // `model_services.chat` 都是与 Agent **共享的同一份实例**（不重复建 HTTP
        // 客户端池）；`chat_spec` 是压缩窗口的联动源（规格未知时 None，插件回退默认
        // 窗口 128_000——缺省值判定住在插件里，属于压缩策略）。
        // `None`（未装配）→ builder 用 `NullContextPort` 兜底 + `warn!`；
        // `start_server*` 入口另有硬守卫（`has_context_factory`）。
        let context_port = policies.context_factory().as_ref().map(|factory| {
            factory(&crate::ContextServices {
                config: config.clone(),
                vfs: vfs.clone() as Arc<dyn tianyan::vfs::VirtualFileSystem>,
                usage_stats: usage_stats.clone(),
                chat: model_services.chat.clone(),
                chat_model: resolve_chat_model(&config),
                chat_spec: Some(resolve_chat_model_spec(&config)),
            })
        });
        // 任务结果自审器（ADR-049 期 3-T3）：**实现已出 core**（`plugins/policy-review`），
        // 组合根经 `TaskReviewerFactory` 建实例。评审模型名与上下文策略同源
        // （`resolve_chat_model`），聊天客户端是共享实例的克隆（不重复建 HTTP 客户端池）。
        // `None`（未装配）→ builder 打 `warn!`，任务完成通知直接投递（不带 [自审未通过] 标记）。
        // 是否自审（`background_self_review`）仍由 `AgentBuilder` 判——那是成本开关，属内核。
        let task_reviewer = policies
            .task_reviewer_factory()
            .as_ref()
            .map(|factory| factory(model_services.chat.clone(), &resolve_chat_model(&config)));
        // 会话待办存储（P0）：**在构建 Agent 之前**创建，因为 Agent 需要它把
        // 当前清单每轮注入上下文；且必须与 `todo` 工具 / REST API 是同一份实例。
        let todo_store = Arc::new(TodoStore::new(&config.storage.data_dir));
        // 会话目标存储：同样**在构建 Agent 之前**创建——Agent 用它判断「压缩后
        // 任务还在不在」（有 active goal 才自动续跑），必须与 `goal` 工具 /
        // REST API 是同一份实例（传副本 = 刚建的 goal 压缩后看不见）。
        let goal_store = Arc::new(GoalStore::new(&config.storage.data_dir));
        let agent = AgentBuilderFactory::build_agent_or_wizard(
            &config,
            model_services.clone(),
            vfs.clone(),
            usage_stats.clone(),
            snapshot_manager.clone(),
            dynamic_tools,
            Some(database.clone()),
            notification_sink.clone(),
            session_manager.clone(),
            Some(trace_collector.clone()),
            execution_log.clone(),
            session_recall.clone(),
            session_store.clone(),
            role_registry.clone(),
            role_router,
            usage_log.clone(),
            user_questions.clone(),
            task_event_sink,
            task_event_tx.clone(),
            working_sets.clone(),
            todo_store.clone(),
            approval_gate.clone(),
            context_port,
            task_reviewer,
            manifests.tool_pipeline_factory(),
        )
        .await?;

        Ok(Self {
            agent: Arc::new(RwLock::new(agent)),
            config: Arc::new(RwLock::new(config)),
            session_manager,
            vfs,
            skill_manager,
            role_store,
            role_registry,
            usage_stats,
            trace_collector,
            execution_log,
            working_sets,
            session_recall,
            session_store,
            usage_log,
            snapshot_manager: Arc::new(std::sync::RwLock::new(snapshot_manager)),
            model_services: Arc::new(RwLock::new(model_services)),
            mcp_tools,
            mcp_registrations: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            scheduler: Arc::new(RwLock::new(None)),
            scheduled_agent_tasks: Arc::new(RwLock::new(None)),
            scheduled_task_tx: Arc::new(RwLock::new(None)),
            todo_store,
            goal_store,
            sqlite_db: database,
            event_bus: Arc::new(tianyan::events::EventBus::new()),
            shutdown_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            task_event_tx,
            clipboard_outbox,
            clipboard_pending: Arc::new(RwLock::new(None)),
            user_questions,
            plugin_factory: Arc::new(RwLock::new(None)),
            manifests,
            policies,
            providers,
            session_leases: crate::session_leases::SessionLeases::new(),
            shutdown_tx: Arc::new(Mutex::new(None)),
        })
    }

    /// 获取剪贴板 outbox 句柄。
    pub fn clipboard_outbox(&self) -> Arc<Mutex<Vec<String>>> {
        self.clipboard_outbox.clone()
    }

    /// 获取剪贴板 pending 句柄。
    pub fn clipboard_pending(&self) -> Arc<RwLock<Option<PendingCapture>>> {
        self.clipboard_pending.clone()
    }

    /// 获取用户问题服务（ask_user 回答提交入口）。
    pub fn user_questions(&self) -> Arc<tianyan::agent::user_questions::UserQuestionService> {
        self.user_questions.clone()
    }

    /// 装配服务器优雅关停信号发送端（start_server 创建 watch 通道后调用）。
    pub fn attach_shutdown_tx(&self, tx: tokio::sync::watch::Sender<bool>) {
        *self.shutdown_tx.lock().unwrap_or_else(|p| p.into_inner()) = Some(tx);
    }

    /// 请求服务器优雅关停（数据目录搬迁等场景；未装配时静默）。
    pub fn request_shutdown(&self) {
        if let Some(tx) = self
            .shutdown_tx
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
        {
            let _ = tx.send(true);
        }
    }

    /// 获取会话租约注册表（ADR-041）。
    pub fn session_leases(&self) -> Arc<crate::session_leases::SessionLeases> {
        self.session_leases.clone()
    }

    /// 为会话注册流（用户轮 / 唤醒轮）：返回租约令牌（释放时校验 owner）。
    ///
    /// 同会话已有任何租约 → `409`（结构化 `reason`）：既有流（T1-10 并发保护），
    /// 或进行中的控制面命令（前端应等它完成，不得插队写会话）。
    pub fn acquire_stream(
        &self,
        session_id: &str,
        cancel: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<crate::session_leases::LeaseToken, crate::api::shared::error::ApiError> {
        self.session_leases
            .acquire_stream(session_id, cancel)
            .map_err(crate::api::shared::error::ApiError::Busy)
    }

    /// 服务关停标志（Ctrl+C / SIGTERM / 桌面端退出时置位）。
    pub fn shutdown_flag(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.shutdown_flag.clone()
    }

    /// 获取当前 Agent 实例
    ///
    /// # Returns
    /// * `Arc<dyn AgentCoordinator>` - 当前 Agent 实例的 Arc 引用
    pub async fn agent(&self) -> Arc<dyn AgentCoordinator> {
        self.agent.read().await.clone()
    }

    /// 获取 Agent 共享句柄（配置热重载后自动指向新实例；演化综述执行器用）。
    pub fn agent_lock(&self) -> Arc<RwLock<Arc<dyn AgentCoordinator>>> {
        self.agent.clone()
    }

    /// 获取角色注册表同步句柄（ADR-016：新会话创建时刷新学习角色）。
    pub fn role_sync(&self) -> RoleSync {
        RoleSync {
            store: self.role_store.clone(),
            registry: self.role_registry.clone(),
        }
    }

    /// 角色 VFS 存储（角色 API 的权威数据源）。
    pub fn role_store(&self) -> tianyan::role_store::RoleStore {
        self.role_store.clone()
    }

    /// 获取结构化 Trace 收集器（G6 回放查询）。
    pub fn trace_collector(&self) -> Arc<tianyan::observability::trace::TraceCollector> {
        self.trace_collector.clone()
    }

    /// 更新应用配置并重新构建 Agent
    ///
    /// # Arguments
    /// * `config` - 新的配置
    ///
    /// # Returns
    /// * `TianyanResult<()>` - 成功返回 Ok，失败返回错误
    ///
    /// # Errors
    /// * Agent 构建失败时返回相应错误
    pub async fn update_config(&self, config: TianyanConfig) -> TianyanResult<()> {
        let previous = self.config.read().await.clone();
        // 判定必须在写入新配置**之前**做（写入后旧值就没了）。
        let mcp_only = crate::config_diff::only_mcp_changed(&previous, &config);
        *self.config.write().await = config.clone();
        // 进程级配置槽位同步（ADR-065）：读槽位的消费者（`view_image` 的模型能力
        // 门控经 `tool_context::chat_model_capabilities`）必须看到热重载后的值，
        // 否则切换模型后仍按**启动时**的能力标签判，误拒或误放行。
        tianyan::config::replace_config(config.clone());
        if mcp_only {
            // 仅 `[mcp]` 段变化：重连 + **差分**更新工具，不重建 agent（ADR-064）。
            // 重建会丢掉进行中会话的上下文缓存、模型客户端池与已有工具注册句柄，
            // 而 `[mcp]` 段不参与 agent 的任何构造决策。
            self.mcp_tools.sync(&config.mcp.servers).await;
            let agent = self.agent().await;
            let count = self.apply_mcp_tools(agent.as_ref()).await;
            tracing::info!(
                tools = count,
                "配置已更新（仅 MCP 段）：工具差分应用完成，未重建 agent"
            );
            return Ok(());
        }
        self.reload_agent().await
    }

    /// 重新初始化 Agent（配置更新后调用）
    ///
    /// # Returns
    /// * `TianyanResult<()>` - 成功返回 Ok，失败返回错误
    ///
    /// # Errors
    /// * Agent 构建失败时返回相应错误
    pub async fn reload_agent(&self) -> TianyanResult<()> {
        let config = self.config.read().await.clone();
        // MCP 配置可能已变化：对齐连接（断开移除的、连接新增的），重建动态工具
        self.mcp_tools.sync(&config.mcp.servers).await;
        let mut dynamic_tools = self.mcp_tools.bridges().await;
        // 剪贴板写入工具随 agent 重建重新注入（复用同一 outbox 实例，
        // tauri 轮询路径不因热重载中断）
        dynamic_tools.push(Arc::new(ClipboardWriteTool::new(self.clipboard_outbox())));
        // 组件工具（server 自有能力：`schedule_task`）：**必须随新 agent 一起注入**。
        //
        // 历史 bug（本次修复）：这些工具只在 `start_server_inner` 里逐次
        // `register_dynamic_tools`，而 agent 会因配置热重载 / 模型切换 / MCP 变更
        // 反复重建——重建后永久丢失（`tool: 未知工具：schedule_task`），直到重启
        // 进程。现由 `component_dynamic_tools()` 统一产出，两处装配共用同一清单。
        //
        // `todo` / `goal` 的实现已迁至 `plugins/tools-todo`（ADR-049 期 1）——
        // 它们由**插件清单**注入，本清单不再包含。
        dynamic_tools.extend(self.component_dynamic_tools().await);
        // 配置可能已变化（模型/API Key/方言/头绑定），重建共享模型服务
        // （经存下来的两个 provider 工厂：客户端池必须跟着新配置走）
        let llm_factory = self.providers.llm_factory();
        let embed_factory = self.providers.embed_factory();
        let model_services = crate::model_services::ModelServices::from_factories(
            &config.models,
            llm_factory.as_ref(),
            embed_factory.as_ref(),
        )
        .map_err(model_services_error)?;
        // 嵌入用量入账（Agent 侧实例：摘要任务/角色路由等也调嵌入）。
        // provider 名由全量 config 解析（与 VFS 侧同策略、同表）。
        crate::embedding_usage::attach_embedding_usage_sink(
            &model_services,
            self.usage_log(),
            &config,
        );
        // 同步更新 VFS 嵌入服务（热重载后语义检索立即生效，无需重启）
        self.vfs.set_embedding_provider(
            model_services.embedding.clone(),
            resolve_embedding_model(&config),
        );
        // ADR-016：配置热重载时应用持久化状态（配置签名变更 → 用户种子生效）
        self.role_registry
            .apply_persisted(&self.role_store, &config.agent_roles)
            .await?;
        // ADR-016 P3：热重载重建路由器（embedding 模型可能变化）
        let role_router = Arc::new(tianyan::agent::RoleRouter::new(
            self.role_store.clone(),
            model_services.embedding.clone(),
            resolve_embedding_model(&config),
        ));
        let new_snapshot_manager = build_snapshot_manager(&config);
        // 审批门控随新配置重建（ADR-049 期 3-T1）：规则必须跟着 `config.security`
        // 走（`approval_mode` / 黑名单 / 白名单 / 总是询问都可能已改）。工作集复用
        // **同一** Arc（状态不能在 reload 时分裂；与下方传参同一份）。
        let notification_sink = crate::notification::global_notification_sink();
        let approval_gate = self.policies.approval_factory().as_ref().map(|factory| {
            factory(
                &config.security,
                self.working_sets.clone(),
                notification_sink.clone(),
            )
        });
        // 上下文策略随新配置与**新模型规格**重建（ADR-049 期 3-T2）：压缩窗口联动
        // `chat_spec.context_length`，模型切换后必须跟着变（否则窗口停留在旧模型）。
        let context_port = self.policies.context_factory().as_ref().map(|factory| {
            factory(&crate::ContextServices {
                config: config.clone(),
                vfs: self.vfs.clone() as Arc<dyn tianyan::vfs::VirtualFileSystem>,
                usage_stats: self.usage_stats.clone(),
                chat: model_services.chat.clone(),
                chat_model: resolve_chat_model(&config),
                chat_spec: Some(resolve_chat_model_spec(&config)),
            })
        });
        // 任务结果自审器随新配置重建（ADR-049 期 3-T3）：评审模型名可能已改
        // （`resolve_chat_model` 取决于 preferences），沿用旧实例会继续用旧模型。
        let task_reviewer = self
            .policies
            .task_reviewer_factory()
            .as_ref()
            .map(|factory| factory(model_services.chat.clone(), &resolve_chat_model(&config)));
        let new_agent = AgentBuilderFactory::build_agent_or_wizard(
            &config,
            model_services.clone(),
            self.vfs.clone(),
            self.usage_stats.clone(),
            new_snapshot_manager.clone(),
            dynamic_tools,
            Some(self.sqlite_db.clone()),
            notification_sink.clone(),
            self.session_manager.clone(),
            Some(self.trace_collector.clone()),
            self.execution_log.clone(),
            self.session_recall.clone(),
            self.session_store.clone(),
            self.role_registry.clone(),
            role_router,
            self.usage_log.clone(),
            self.user_questions.clone(),
            Arc::new(crate::agent_builder::TaskEventBroadcaster {
                tx: self.task_event_tx.clone(),
            }),
            self.task_event_tx.clone(),
            // 热重载复用**同一**工作集（状态不能在 reload 时分裂：新 Agent
            // 必须看到旧 Agent 已物化的会话缓存）
            self.working_sets.clone(),
            // 待办存储跨热重载复用：新 Agent 的上下文注入必须看到同一个 store
            // （重建副本 = 工具写的待办在下一轮上下文里消失）
            self.todo_store.clone(),
            approval_gate,
            context_port,
            task_reviewer,
            // 工具管线工厂跨热重载复用：落盘预算来自 `[tool_output]`（新配置），
            // 由 `AgentBuilder` 在 build 时读 builder 侧的新配置值。
            self.manifests.tool_pipeline_factory(),
        )
        .await?;

        *self.agent.write().await = new_agent.clone();
        *self.model_services.write().await = model_services;
        // 新 agent 的工具表是全新的：旧句柄指向已销毁的旧表。差分撤销只对"当前
        // agent 的工具表"有意义，清空以免旧句柄被当作有效凭证误用。
        self.mcp_registrations.lock().await.clear();
        // T0-12：快照管理器随新配置替换（builder 成功后才提交，避免半更新
        // 状态——旧实现根本不重建，快照/回退停留在旧工作目录）
        *self
            .snapshot_manager
            .write()
            .unwrap_or_else(|e| e.into_inner()) = new_snapshot_manager;

        // 插件工具随新 agent 重新注入（否则热重载后全部插件工具丢失）。
        // 用 clone 的句柄在锁外注入——避免持有 agent 写锁期间 await。
        self.register_plugin_tools(&new_agent).await;

        tracing::info!("Agent 重新加载成功");
        Ok(())
    }

    /// 获取会话管理器
    ///
    /// # Returns
    /// * `Arc<dyn SessionManager>` - 会话管理器实例
    pub fn session_manager(&self) -> Arc<dyn SessionManager> {
        self.session_manager.clone()
    }

    /// 获取会话权威存储（ADR-028：断点对齐增量查询）。
    pub fn session_store(&self) -> Arc<tianyan::session::store::SessionStore> {
        self.session_store.clone()
    }
    /// 获取会话工作集注册表（ADR-035：API 写路径收口唯一通道）。
    pub fn working_sets(&self) -> Arc<tianyan::agent::working_set::WorkingSetRegistry> {
        self.working_sets.clone()
    }

    /// 获取虚拟文件系统
    ///
    /// # Returns
    /// * `Arc<VirtualFileSystemImpl>` - VFS 实例
    pub fn vfs(&self) -> Arc<VirtualFileSystemImpl> {
        self.vfs.clone()
    }

    /// 获取技能管理器（VFS 技能命名空间访问；技能 API 数据源）。
    pub fn skill_manager(&self) -> Arc<SkillManager> {
        self.skill_manager.clone()
    }

    /// 统一数据库门面（定时任务写记忆事实时需要；ADR-062 §2.3 的取代状态机）。
    ///
    /// 与 `vfs()` 的区别：VFS 持有内容，`Database` 持有结构化事实与派生索引。
    /// 记忆写入要同时落到两边，任务上下文因此两者都要。
    pub fn database(&self) -> Arc<Database> {
        self.sqlite_db.clone()
    }

    /// 获取工作区快照管理器（未配置 working_directory 时为 None）。
    pub fn snapshot_manager(&self) -> Option<Arc<SnapshotManager>> {
        self.snapshot_manager
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// 获取全局默认工作目录（[agent] working_directory 配置；动态读取，
    /// 配置热更新后自动指向新值）。
    pub async fn agent_working_directory(&self) -> Option<std::path::PathBuf> {
        self.config
            .read()
            .await
            .agent
            .working_directory
            .clone()
            .map(std::path::PathBuf::from)
    }

    /// 获取配置
    ///
    /// # Returns
    /// * `Arc<RwLock<TianyanConfig>>` - 配置实例
    pub fn config(&self) -> Arc<RwLock<TianyanConfig>> {
        self.config.clone()
    }

    /// 获取使用统计追踪器
    ///
    /// # Returns
    /// * `Arc<UsageStats>` - 使用统计追踪器实例
    pub fn usage_stats(&self) -> Arc<UsageStats> {
        self.usage_stats.clone()
    }

    /// 获取执行记录日志（ADR-017 GEPA 数据层）。
    pub fn execution_log(&self) -> Arc<ExecutionLog> {
        self.execution_log.clone()
    }

    /// 获取会话回忆服务（ADR-017 决策 6）。
    pub fn session_recall(&self) -> Arc<SessionRecall> {
        self.session_recall.clone()
    }

    /// LLM 用量日志访问器（token 统计 API 依赖）。
    pub fn usage_log(&self) -> Arc<UsageLog> {
        self.usage_log.clone()
    }

    /// 装配定时任务调度器（`start_server` 在创建并注册任务后调用）。
    pub async fn attach_scheduler(&self, scheduler: Option<Arc<TaskScheduler>>) {
        *self.scheduler.write().await = scheduler;
    }

    /// 获取定时任务调度器（未装配或无 Provider 时为 None）。
    pub async fn scheduler(&self) -> Option<Arc<TaskScheduler>> {
        self.scheduler.read().await.clone()
    }

    /// 装配定时智能体任务管理器（**组件工具的唯一装配点**）。
    ///
    /// 幂等：manager 每次覆盖（热重载可能换配置），但 `schedule_task` 的请求通道
    /// 与消费者任务**只创建一次**——工具在每次 agent 重建时按同一发送端重新注入。
    ///
    /// 通道消费者持 manager 的 `Weak`：manager drop 后自然退出（通道生命周期随
    /// 工具与 manager，无需显式清理）。
    pub async fn attach_agent_task_manager(&self, m: Option<Arc<ScheduledAgentTaskManager>>) {
        let Some(manager) = m else {
            *self.scheduled_agent_tasks.write().await = None;
            return;
        };
        *self.scheduled_agent_tasks.write().await = Some(manager.clone());

        let mut slot = self.scheduled_task_tx.write().await;
        if slot.is_some() {
            return;
        }
        let (tx, mut rx) = tokio::sync::mpsc::channel::<TaskAdminRequest>(32);
        let weak = Arc::downgrade(&manager);
        tokio::spawn(async move {
            while let Some(request) = rx.recv().await {
                // 两个动作共用一个消费者（见 `TaskAdminRequest`：通道是工具↔装配层的
                // 异步边界，与动作无关）。`Update` 先按「id 或名称」定位任务。
                match request {
                    TaskAdminRequest::Create { req, resp_tx } => {
                        let result = match weak.upgrade() {
                            Some(m) => Ok(m.create(&req).await),
                            None => Err("定时任务管理器不可用".to_string()),
                        };
                        let _ = resp_tx.send(result);
                    }
                    TaskAdminRequest::Update { task, req, resp_tx } => {
                        let result = match weak.upgrade() {
                            Some(m) => match m.resolve_key(&task).await {
                                Ok(id) => m.update(&id, &req).await.map_err(|e| e.to_string()),
                                Err(e) => Err(e.to_string()),
                            },
                            None => Err("定时任务管理器不可用".to_string()),
                        };
                        let _ = resp_tx.send(result);
                    }
                }
            }
        });
        *slot = Some(tx);
        tracing::info!("schedule_task 工具通道已就绪（跨 agent 重建复用）");
    }

    /// 组件工具清单（`schedule_task`）——**唯一装配点**。
    ///
    /// `AppState::new` 之后的首次注入与 `reload_agent` 的每次重建都经此产出。
    /// 历史 bug：此前只在 `start_server_inner` 里逐次 `register_dynamic_tools`，
    /// agent 因配置热重载 / 模型切换 / MCP 变更重建后，这些工具永久丢失
    /// （`tool: 未知工具：schedule_task`），直到重启进程。
    ///
    /// `todo` / `goal` 已迁至 `plugins/tools-todo`（ADR-049 期 1）：由插件清单
    /// 注册，本清单只承载 server 自有能力（`schedule_task`）。
    pub async fn component_dynamic_tools(
        &self,
    ) -> Vec<Arc<dyn tianyan::agent::DynamicToolExecutor>> {
        let tx = self.scheduled_task_tx.read().await.clone();
        build_component_tools(tx)
    }

    /// 装配插件清单工厂（`create_app_inner` 单点调用；存起来供 reload 复用）。
    pub async fn attach_plugin_factory(&self, factory: crate::ToolPluginFactory) {
        *self.plugin_factory.write().await = Some(factory);
    }

    /// 注册插件工具（**唯一注入点**：首次装配与每次 agent 重建共用）。
    ///
    /// 历史 bug（本次修复）：插件工具只在 `create_app_inner` 注入一次，而
    /// `reload_agent` 重建 agent 时只重放 `mcp + clipboard + component_dynamic_tools`
    /// —— 配置热重载 / 模型切换 / MCP 变更后，**全部插件工具**（`read_file` /
    /// `glob` / `grep` / `repo_map` / `todo` / `goal` …）静默消失，直到重启进程。
    ///
    /// 顺序：取工厂 → 取 `ToolContext` → 构造 store 句柄 → 工厂产出 → 注入
    /// （追加到动态工具末尾，内置工具顺序不动）。
    pub async fn register_plugin_tools(&self, agent: &Arc<dyn AgentCoordinator>) {
        let factory = self.plugin_factory.read().await.clone();
        let Some(factory) = factory else {
            return;
        };
        let Some(ctx) = agent.tool_context().await else {
            tracing::info!("agent 未暴露工具上下文，插件工具跳过");
            return;
        };
        let web_config = self.config.read().await.web.clone();
        let services = crate::PluginServices::new(
            self.todo_store.clone(),
            self.goal_store.clone(),
            web_config,
        );
        let tools = factory(&ctx, services);
        if tools.is_empty() {
            return;
        }
        tracing::info!(count = tools.len(), "插件工具已注册");
        // 装配期注入：句柄随 agent 失效，插件工具的运行期移除不在 P0 范围。
        let _ = agent.register_dynamic_tools(tools).await;
    }

    /// 把**当前 MCP 连接**的工具**差分**应用到 `agent`（ADR-064 的撤销句柄在此落地）。
    ///
    /// # 顺序是语义：先注册、后撤销
    ///
    /// 1. 先对新工具逐个生效注册：同名工具完成**换代**（原位替换，位置与工具表指纹
    ///    都不变，不扰动提示词前缀缓存）。
    /// 2. 再撤销上一批句柄中「名字已不在新拓扑里」的那些。换代过的旧句柄因**代次
    ///    失配**自动 no-op——这正是身份校验存在的理由；没有它，第 2 步会把刚注册
    ///    的新实例删掉。
    ///
    /// 反过来（先撤销后注册）会把「换代」误判成「先消失再新增」：工具被挪到末尾，
    /// 白打一次前缀缓存。
    ///
    /// # Returns
    /// 本次生效的工具数（供调用方判断"是否拿到了任何工具"）。
    pub(crate) async fn apply_mcp_tools(&self, agent: &dyn AgentCoordinator) -> usize {
        let tools = self.mcp_tools.bridges().await;
        let fresh = agent.register_dynamic_tools(tools).await;
        // 差替换本身在 `crate::mcp_registrations`（纯逻辑 + 单测）：
        // 这里只负责「取连接 → 注册 → 换批次并撤销消失的」编排。
        crate::mcp_registrations::rotate(&self.mcp_registrations, fresh).await
    }

    /// 后台预热 MCP 连接（启动时延治理，1.0.1）。
    ///
    /// 启动路径**不再同步等待 MCP**（`npx` 冷启动实测 12 秒）：服务先起来、窗口先
    /// 出现；本方法在后台完成连接，然后把 MCP 动态工具**注入运行中的 agent**
    /// （与 [`Self::register_plugin_tools`] 同一条注入路径 `register_dynamic_tools`），
    /// **不重建 agent**——因此不会与用户此刻的对话争 agent 写锁。
    ///
    /// 与配置热重载的关系：`reload_agent` 内部仍会 `mcp_tools.sync` 对齐连接、
    /// `bridges()` 取工具，所以重建后的 agent **依旧带 MCP 工具**，本方法无需被重载
    /// 路径再次调用；若预热失败而用户随后改了配置触发重载，那条路径会顺带重试连接。
    ///
    /// 失败只 `warn`（MCP 连不上不影响对话——与「插件是可选增强」同一档语义）。
    pub(crate) fn spawn_mcp_warmup(state: &Arc<Self>) {
        let weak = Arc::downgrade(state);
        tokio::spawn(async move {
            let Some(state) = weak.upgrade() else {
                return;
            };
            // 先看配置：没配「已启用」的 MCP 服务器就不必预热（省一次无用连接尝试）。
            // 读锁在块内取、块内释放——`reload_agent` 自己也要读 config，避免读写交错。
            let servers = {
                let config = state.config.read().await;
                if !config.mcp.servers.iter().any(|s| s.enabled) {
                    return;
                }
                config.mcp.servers.clone()
            };
            let started = std::time::Instant::now();
            tracing::info!("MCP 后台预热开始（不阻塞启动）");

            state.mcp_tools.sync(&servers).await;
            let agent = state.agent().await;
            // 走差分应用：同名工具换代·原位替换，已从拓扑中消失的工具按句柄撤销
            // （ADR-064）。因此重复预热是幂等的，不会累积残留工具。
            let count = state.apply_mcp_tools(agent.as_ref()).await;
            if count == 0 {
                tracing::warn!(
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "MCP 后台预热结束：未取得任何工具（连接失败或服务端无工具）"
                );
                return;
            }
            tracing::info!(
                tools = count,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "MCP 后台预热完成：工具已注入运行中的 agent（无需重启）"
            );
        });
    }

    /// 启动后后台把 `vfs_facts.predicate` 归并到记忆本体 v0 的 16 个关系（幂等）。
    ///
    /// 历史用户升级后**首次启动即完成归并**（不需要手工跑脚本）；之后每日演化任务还会
    /// 再兜一遍（`collect_reorg_plan`）。全库已合规时只做一次 COUNT 查询即返回。
    pub(crate) fn spawn_fact_predicate_normalize(state: &Arc<Self>) {
        let weak = Arc::downgrade(state);
        tokio::spawn(async move {
            let Some(state) = weak.upgrade() else {
                return;
            };
            let db = state.database();
            // 记忆本体 v0 第五/六批：从 VFS 加载动态本体（动态关系 → 动态别名），
            // 让写入侧 `resolve_relation` 认之前学到的别名与新关系（空条目 = 无）。
            let vfs: Arc<dyn tianyan::vfs::VirtualFileSystem> = state.vfs();
            match tianyan::memory::reload_ontology(&vfs).await {
                Ok((relations, aliases)) if relations > 0 || aliases > 0 => {
                    tracing::info!(relations, aliases, "动态本体已加载（记忆本体 v0）")
                }
                Ok(_) => {}
                Err(e) => tracing::warn!(error = %e, "动态本体加载失败（按无别名/无动态关系启动）"),
            }
            match tianyan::memory::normalize_fact_predicates(&db).await {
                Ok(outcome) if outcome.changed() => tracing::info!(
                    total = outcome.total,
                    mapped = outcome.mapped,
                    unmapped = outcome.unmapped,
                    deleted = outcome.deleted,
                    rewritten = outcome.rewritten,
                    superseded = outcome.superseded,
                    "启动期事实谓词归并完成（记忆本体 v0）"
                ),
                Ok(_) => {}
                Err(e) => tracing::warn!(
                    error = %e,
                    "启动期事实谓词归并失败（下次启动 / 次日演化任务再试）"
                ),
            }
            // 记忆本体 v0 第七批：事实主语归一为实体 id（幂等；历史用户升级后零操作）。
            match tianyan::memory::normalize_fact_subjects(&db).await {
                Ok(outcome) if outcome.changed() => tracing::info!(
                    total = outcome.total,
                    rewritten = outcome.rewritten,
                    deleted = outcome.deleted,
                    entities_created = outcome.entities_created,
                    "启动期事实主语归一完成（记忆本体 v0：subject → 实体 id）"
                ),
                Ok(_) => {}
                Err(e) => tracing::warn!(
                    error = %e,
                    "启动期事实主语归一失败（下次启动 / 次日演化任务再试）"
                ),
            }
        });
    }

    /// 获取定时智能体任务管理器（未装配时为 None）。
    pub async fn scheduled_agent_tasks(&self) -> Option<Arc<ScheduledAgentTaskManager>> {
        self.scheduled_agent_tasks.read().await.clone()
    }

    /// 获取待办清单存储。
    pub fn todo_store(&self) -> Arc<TodoStore> {
        self.todo_store.clone()
    }

    /// 获取目标存储。
    pub fn goal_store(&self) -> Arc<GoalStore> {
        self.goal_store.clone()
    }

    /// 获取共享模型服务（配置热更新后自动指向新实例）。
    ///
    /// 容器类型自 ADR-049 期 2 序 6 起属于装配层（`crate::model_services::ModelServices`）。
    pub(crate) async fn shared_model_services(&self) -> TianyanResult<crate::ModelServices> {
        Ok(self.model_services.read().await.clone())
    }

    /// 获取事件总线（T1 事件驱动：webhook/文件监听发布）。
    pub fn event_bus(&self) -> Arc<tianyan::events::EventBus> {
        self.event_bus.clone()
    }

    /// 创建摘要引擎（复用共享模型服务，不重复创建 HTTP 客户端）。
    ///
    /// # Returns
    /// * `TianyanResult<Arc<SummaryEngine>>` - 摘要引擎实例
    pub async fn create_summary_engine(&self) -> TianyanResult<Arc<SummaryEngine>> {
        let config = self.config.read().await.clone();
        let model_services = self.shared_model_services().await?;
        let chat_model = resolve_chat_model(&config);
        // 创建 SummaryEngine
        let summary_engine = SummaryEngine::new(model_services.chat, &chat_model);

        Ok(Arc::new(summary_engine))
    }

    /// 创建知识导入器（复用共享模型服务与唯一构造点 [`build_knowledge_ingestor`]）。
    pub async fn create_knowledge_ingestor(&self) -> TianyanResult<KnowledgeIngestor> {
        let config = self.config.read().await.clone();
        let model_services = self.shared_model_services().await?;
        let vfs: Arc<dyn tianyan::vfs::VirtualFileSystem> = self.vfs.clone();

        Ok(build_knowledge_ingestor(&config, &model_services, vfs))
    }

    /// 优雅关闭应用
    ///
    /// 关闭应用。
    ///
    /// # Returns
    /// * `TianyanResult<()>` - 成功返回 Ok
    ///
    /// # Errors
    /// * 正常情况下不会返回错误
    pub async fn shutdown(&self) -> TianyanResult<()> {
        tracing::info!("开始关闭应用...");
        // 主动中止运行中的轮（退出不再干等）：置位所有会话取消标志——AgentLoop
        // 在轮顶/流式 chunk/工具执行边界立即收尾。否则活跃的 /chat/stream 连接
        // 会拖住 axum 优雅关停（托盘退出卡死的根因：日志说"退出应用"但进程不退）。
        let cancelled = self.agent().await.cancel_all_active_turns().await;
        if cancelled > 0 {
            tracing::info!(count = cancelled, "已请求中止运行中的轮");
        }
        // 杀掉运行中的命令子进程（前台 + 后台统一；父进程退出不带走子进程——
        // 用户实测退出后任务管理器仍残留 cargo 进程）。取消标志覆盖不到后台命令，
        // 这里显式按进程树清理。
        let killed = tianyan::executor::kill_all_running_children().await;
        if killed > 0 {
            tracing::info!(count = killed, "已终止运行中的命令子进程");
        }
        // 断开所有 MCP 服务器连接（显式 shutdown，McpClient::drop 不会自动清理子进程）
        self.mcp_tools.shutdown().await;
        // 使用统计落盘（flush + PRAGMA optimize；失败不阻断关闭）
        if let Err(e) = self.usage_stats.shutdown().await {
            tracing::warn!(error = %e, "使用统计刷盘失败");
        }
        // 显式清理定时任务管理器与调度器引用（打破 manager ↔ scheduler 循环）
        *self.scheduled_agent_tasks.write().await = None;
        *self.scheduler.write().await = None;
        tracing::info!("应用已关闭");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 回归（原有断言随 ADR-049 期 1 迁移调整，判别力不降）：组件工具必须由
    /// **单一装配点** `build_component_tools` 产出，且顺序固定。
    ///
    /// 归属变更：`todo` / `goal` 的实现已迁至 `plugins/tools-todo`，改由插件清单
    /// 注册——本清单只剩 server 自有能力 `schedule_task`。这两个工具的「在册 +
    /// 顺序 `todo` → `goal`」断言随之移到**装配层**
    /// （`app/tests/assembly.rs::test_plugin_tools_registered_with_presentation`
    /// 与 `plugins/tools-todo` 的单测），本测试只覆盖仍在 server 侧的部分。
    ///
    /// 判别力：删掉 `schedule_task` 注入 → 断言立即变红。历史 bug 是该工具只在
    /// `start_server_inner` 里逐次注入，agent 重建（配置热重载 / 模型切换 /
    /// MCP 变更）后永久丢失（`tool: 未知工具：schedule_task`），直到重启进程。
    #[tokio::test]
    async fn test_component_tools_include_schedule_task_only() {
        let (tx, _rx) = tokio::sync::mpsc::channel::<TaskAdminRequest>(1);

        let tools = build_component_tools(Some(tx));
        let names: Vec<String> = tools.iter().map(|t| t.tool_name()).collect();
        assert_eq!(
            names,
            vec!["schedule_task", "update_scheduled_task"],
            "组件工具只剩 server 自有能力（todo / goal 已迁 plugins/tools-todo）；\
             顺序固定：先建后改（工具定义是提示词前缀的一部分）"
        );
    }

    /// 无 Provider（manager 未装配）时：`schedule_task` 不出现 → 组件工具清单为空。
    ///
    /// 迁移前这里断言「`todo` / `goal` 仍在」——它们如今属插件清单（不依赖模型
    /// 服务，由装配层无条件注册），故本断言只剩「通道缺失 → 不注入」这一条。
    #[tokio::test]
    async fn test_component_tools_empty_without_scheduler() {
        let tools = build_component_tools(None);
        assert!(tools.is_empty(), "无调度通道时不应注入任何组件工具");
    }
    use tianyan::config::{
        find_provider, ModelCapability, ModelEntry, ModelPreferences, ModelRef, ModelsConfig,
        ProviderConfig,
    };

    fn provider_with(models: Vec<ModelEntry>) -> ProviderConfig {
        ProviderConfig {
            name: "deepseek".to_string(),
            endpoint: "https://api.deepseek.com/v1".to_string(),
            api_key: Some("sk-test".to_string()),
            models,
            timeout: 60,
            first_token_timeout: 300,
            enabled: true,
            headers: std::collections::HashMap::new(),
            thinking_field: None,
            dialect: None,
            ..Default::default()
        }
    }

    fn chat_entry(name: &str) -> ModelEntry {
        ModelEntry {
            name: name.to_string(),
            capabilities: vec![ModelCapability::Chat],
            ..Default::default()
        }
    }

    fn config_with(models: ModelsConfig) -> TianyanConfig {
        TianyanConfig {
            models,
            ..Default::default()
        }
    }

    #[test]
    fn test_resolve_chat_model_spec_explicit_fields_win() {
        // 显式三字段 → 返回显式 spec（不走内置表/默认）
        let entry = ModelEntry {
            context_length: Some(64_000),
            max_output_tokens: Some(4_000),
            max_input_tokens: Some(60_000),
            ..chat_entry("deepseek-v4-flash")
        };
        let models = ModelsConfig {
            providers: vec![provider_with(vec![entry])],
            preferences: ModelPreferences {
                chat: Some(ModelRef {
                    provider: "deepseek".to_string(),
                    model: "deepseek-v4-flash".to_string(),
                }),
                ..Default::default()
            },
        };
        let spec = resolve_chat_model_spec(&config_with(models));
        assert_eq!(spec.context_length, 64_000);
        assert_eq!(spec.max_output_tokens, 4_000);
        assert_eq!(spec.max_input_tokens, 60_000);
    }

    #[test]
    fn test_resolve_chat_model_spec_partial_explicit_fields() {
        // 仅 context_length 显式 → 其余字段用默认值（from_entry_fields 语义）
        let entry = ModelEntry {
            context_length: Some(128_000),
            ..chat_entry("my-chat-model")
        };
        let models = ModelsConfig {
            providers: vec![provider_with(vec![entry])],
            preferences: ModelPreferences {
                chat: Some(ModelRef {
                    provider: "deepseek".to_string(),
                    model: "my-chat-model".to_string(),
                }),
                ..Default::default()
            },
        };
        let spec = resolve_chat_model_spec(&config_with(models));
        assert_eq!(spec.context_length, 128_000);
        assert_eq!(spec.max_output_tokens, 8_192);
        assert_eq!(spec.max_input_tokens, 8_192);
    }

    #[test]
    fn test_resolve_chat_model_spec_builtin_table_hit() {
        // 无显式字段 + 内置表命中（deepseek / deepseek-v4-flash → 1M 窗口）
        let models = ModelsConfig {
            providers: vec![provider_with(vec![chat_entry("deepseek-v4-flash")])],
            preferences: ModelPreferences::default(),
        };
        let spec = resolve_chat_model_spec(&config_with(models));
        assert_eq!(spec.context_length, 1_000_000);
        assert_eq!(spec.max_output_tokens, 32_000);
        assert_eq!(spec.max_input_tokens, 968_000);
    }

    #[test]
    fn test_resolve_chat_model_spec_unknown_model_default() {
        // 无显式字段 + 内置表未命中 → 全局默认 32_768/8_192/8_192
        let models = ModelsConfig {
            providers: vec![provider_with(vec![chat_entry("deepseek-chat")])],
            preferences: ModelPreferences::default(),
        };
        let spec = resolve_chat_model_spec(&config_with(models));
        assert_eq!(spec, ModelSpec::default());
    }

    #[test]
    fn test_resolve_chat_model_spec_no_chat_model_default() {
        // 无任何 chat 能力模型 → 默认 spec（不 panic）
        let models = ModelsConfig::default();
        let spec = resolve_chat_model_spec(&config_with(models));
        assert_eq!(spec, ModelSpec::default());

        // preference 指向不存在的模型 → 回退默认（resolve 自动选择亦失败）
        let models = ModelsConfig {
            providers: vec![provider_with(vec![])],
            preferences: ModelPreferences {
                chat: Some(ModelRef {
                    provider: "deepseek".to_string(),
                    model: "ghost".to_string(),
                }),
                ..Default::default()
            },
        };
        let spec = resolve_chat_model_spec(&config_with(models));
        assert_eq!(spec, ModelSpec::default());
    }

    #[test]
    fn test_resolve_model_spec_explicit_builtin_default() {
        // 显式字段优先（provider 无关）
        let explicit_entry = ModelEntry {
            name: "custom-chat".to_string(),
            context_length: Some(64_000),
            max_output_tokens: Some(4_000),
            max_input_tokens: Some(60_000),
            ..Default::default()
        };
        let spec = resolve_model_spec("openai", &explicit_entry);
        assert_eq!(spec.context_length, 64_000);
        assert_eq!(spec.max_output_tokens, 4_000);
        assert_eq!(spec.max_input_tokens, 60_000);

        // 无显式 + 内置表命中（deepseek / deepseek-v4-flash → 1M 窗口）
        let builtin_entry = chat_entry("deepseek-v4-flash");
        let spec = resolve_model_spec("deepseek", &builtin_entry);
        assert_eq!(spec.context_length, 1_000_000);
        assert_eq!(spec.max_output_tokens, 32_000);
        assert_eq!(spec.max_input_tokens, 968_000);

        // 无显式 + 内置表未命中 → 全局默认 32_768/8_192/8_192
        let unknown_entry = chat_entry("my-local-model");
        let spec = resolve_model_spec("ollama", &unknown_entry);
        assert_eq!(spec, ModelSpec::default());
    }

    #[test]
    fn test_find_provider_lookup_used_by_resolve() {
        // 确认 entry 回查使用的 find_provider 语义：仅命中已启用 provider
        let models = ModelsConfig {
            providers: vec![provider_with(vec![chat_entry("deepseek-v4-flash")])],
            ..Default::default()
        };
        let p = find_provider(&models.providers, "deepseek").unwrap();
        assert_eq!(p.models[0].name, "deepseek-v4-flash");
    }
}
