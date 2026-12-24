//! 智能体核心实现。
//!
//! 包含 Agent 结构体定义、构造函数和所有辅助方法。
//! 将 Agent 与 AgentCoordinator trait 分离，消除循环依赖。

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex as TokioMutex;
use tokio::sync::{OwnedMutexGuard, RwLock};

use crate::agent::background::{BackgroundTaskManager, TaskWaker};
use crate::agent::cancel::cancellable;
use crate::agent::r#loop::{AgentLoop, AgentLoopResult};
use crate::agent::session_state::SessionState;
use crate::agent::stream_forward::{spawn_stream_forwarder, StreamEventDeliver, StreamEventMapper};
use crate::agent::tool_registry::DynamicToolExecutor;
use crate::agent::types::{
    AgentResponse, AgentState, StreamChunkType, StreamEventSender, TurnArtifacts, TurnKind,
    TurnOutcome,
};
use crate::agent::working_set::{SessionWorkingSet, WorkingSetRegistry};
use crate::common::error::Result;
use crate::common::types::{
    InjectableContext, Message, MessageRole, StructuredMessage, TokenUsage, WorkingDirectory,
};
use crate::context::{ContextAssembler, ContextPort};
use crate::executor::approval::ApprovalGate;
use crate::observability::AgentMetrics;
use crate::observability::TokenRecord;
use crate::session::{Session, SessionManager};
use crate::snapshot::SnapshotManager;

/// compression_marker 之后至少积累多少条消息才触发压缩。
const MIN_MESSAGES_BEFORE_COMPRESSION: usize = 6;

/// 唤醒轮重试次数（ADR-013：重试 2 次后降级为静默）。
const WAKE_RETRY_LIMIT: usize = 3;
/// 唤醒轮重试间隔。
const WAKE_RETRY_DELAY: Duration = Duration::from_secs(1);

/// **自动轮保险丝**：同一会话连续**无进展**自动轮（被唤醒却没交付新通知）的上限。
///
/// 自动链的正确性依赖判据本身写对，而判据与确认分叉过一次（2026-12-14 无限唤醒：
/// 30+ 轮空转无人拦住）。计数是唯一骗不过的兜底——空转轮也会正常说一句话，
/// 「有没有产出」这类判据骗得过，「起了几次」骗不过。
///
/// 计数只针对**无进展**轮（`notice_cursor` 未前移）：有进展的自动接力（每条后台
/// 通知拉起一轮、每轮都在干活）是正常长任务的形态，**不得**熔断。2026-12-15 实证：
/// SFC→TS 批量改造连续 10 轮都在改代码 / 跑检查，被「连续 10 次」熔断后 cmd_18 的
/// 完成通知（seq 1533）再也没拉起汇总轮——用户看到「后台命令完成却没有汇总」。
///
/// 10 而不是 60：按 6–8 秒一轮，60 次等于允许空转 6 分钟；10 次约一分钟就能收手。
const MAX_AUTO_ROUNDS: u32 = 10;
/// 时间兜底：一条**无进展**自动链最长存活时间（计数被异常路径绕过时仍能收手）。
const MAX_AUTO_SPAN: Duration = Duration::from_secs(3600);

/// 一条自动轮保险丝链：`(连续无进展自动轮次数, 链起始时刻, 是否已告警)`。
pub(crate) type AutoWakeChain = (u32, Instant, bool);

/// 按会话索引的自动轮保险丝表。
///
/// 单独起别名是为了过 `clippy::type_complexity`（workspace 把它设为 `warn`，
/// 而 `clippy --all-targets -- -D warnings` 会升级为错误）。
pub(crate) type AutoWakeChains = Arc<TokioMutex<std::collections::HashMap<String, AutoWakeChain>>>;

/// 「已经要求模型汇报过」的失败任务集合：`(session_id, 任务 id)`。
///
/// 任务 id 带 `bg:` / `cmd:` 前缀区分两个任务表（两张表的 id 空间独立）。
pub(crate) type ReportedFailures = Arc<TokioMutex<std::collections::HashSet<(String, String)>>>;

/// 唤醒轮"失败必须汇报"的判定窗口（T1-2）。
///
/// 只把**本会话**中最近该窗口内到达终态的失败任务视为"本次失败"：
/// 任务注册表保留 3 天 TTL，旧实现扫全量跨会话任务且不看时间——任一会话、
/// 任一 3 天内的历史失败都会让每个唤醒轮进入"必须汇报失败"分支（指令与
/// 事实不符，模型被推着重复/编造失败汇报）。窗口取 1 小时：远大于"任务
/// 失败 → 唤醒触发"的正常延迟（秒级），又足以把陈年失败排除在外。
const WAKE_FAILURE_FRESH_WINDOW_MS: i64 = 60 * 60 * 1000;

/// 尾部「相关记忆」段的候选条数上限（ADR-062 §2.5）。
///
/// 渲染预算另由 [`ContextAssembler::render_turn_memories`] 按字符封顶；这里限的是
/// 检索侧返回的条数，避免一次取回几十条再裁。取 5 与「前缀里 memories 的
/// `default_top_k`」同量级，不另造一套数字。
const TURN_MEMORY_LIMIT: usize = 5;

/// 唤醒轮"本次需汇报失败"判定（T1-2 单点）。
///
/// 条件：任务属于**当前会话** && 失败状态 && 最近
/// [`WAKE_FAILURE_FRESH_WINDOW_MS`] 内到达终态（`completed_at` 缺失的
/// 异常数据保守不命中）。
fn is_fresh_failure(
    session_id: &str,
    task_session: &str,
    failed: bool,
    completed_at: Option<i64>,
    now_ms: i64,
) -> bool {
    failed
        && task_session == session_id
        && completed_at
            .map(|ts| now_ms - ts <= WAKE_FAILURE_FRESH_WINDOW_MS)
            .unwrap_or(false)
}

/// 轮执行模式：Plain 构造 [`AgentResponse`]；Stream 向 sender 推送流式事件。
#[derive(Clone)]
pub(crate) enum TurnMode {
    /// 非流式：结果组装为 `AgentResponse`。
    Plain,
    /// 流式：loop 用 `run_stream` 逐 chunk 推送，结果处理发送流式完成事件。
    Stream { sender: StreamEventSender },
}

/// 轮级差异段开关（调用方按路径语义选择）。
pub(crate) struct TurnOptions {
    pub mode: TurnMode,
    /// 轮前是否捕获工作区快照（用户轮 true；澄清回答轮保持原语义 false）。
    pub do_snapshot: bool,
    /// 轮后是否执行压缩检查（用户轮与流式轮 true；澄清回答轮 false）。
    pub do_compress: bool,
    /// 轮前是否检测"会话工具表变化"（真用户轮 true；唤醒轮不经本函数，
    /// 天然不检查——只在用户输入轮付一次指纹成本）。
    pub do_toolset_check: bool,
    /// 本会话思考强度档位（会话时选择；None 时使用模型默认）。
    pub thinking_effort: Option<String>,
    /// 本轮模型选择的路由提供商（会话时选择；None 时用全局默认客户端）。
    pub provider: Option<String>,
}

/// 智能体协调器的默认实现。
#[derive(Clone)]
pub struct Agent {
    /// 默认对话模型名（配置中指定，未被请求级 model 覆盖时使用）。
    pub(crate) default_model: String,
    /// 上下文工程端口（系统前缀加载 + 会话压缩 + 压缩点摘要提取）。
    ///
    /// ADR-049 期 3-T2：策略实现已出 core（`plugins/policy-context`），内核只认
    /// [`ContextPort`]——改 prompt 模板 / 压缩阈值 / 检索策略不重编内核。
    pub(crate) context_pipeline: Arc<dyn ContextPort>,
    pub(crate) metrics: Arc<AgentMetrics>,
    pub(crate) state: Arc<RwLock<AgentState>>,
    pub(crate) agent_loop: AgentLoop,
    pub(crate) session_manager: Arc<dyn SessionManager>,
    /// 工作区快照管理器（配置了 working_directory 时启用，用于会话回退恢复文件）。
    pub(crate) snapshot_manager: Option<Arc<SnapshotManager>>,
    /// 全局默认工作目录（[agent] working_directory 配置；会话级绑定缺省时
    /// 快照捕获以此为根）。
    pub(crate) default_working_directory: Option<PathBuf>,
    /// 会话工作集注册表（ADR-035）：物化上下文缓存 + per-session 锁的唯一持有者
    /// （ADR-013 串行化的锁表已迁入，`turn_guard` 委托之）。
    pub(crate) working_sets: Arc<WorkingSetRegistry>,
    /// 后台任务管理器（delegate_to_agent(background) 状态机）。
    ///
    /// 协调器/唤醒器直接持有（构造时从 ToolRegistry 提取**同一 Arc**，
    /// 与工具执行路径共享状态）——避免 `Agent → AgentLoop → ToolRegistry`
    /// 三层穿透。
    pub(crate) background_tasks: Arc<BackgroundTaskManager>,
    /// 后台命令管理器（execute_command(background) 状态机；与 ToolRegistry 共享同一 Arc）。
    pub(crate) command_tasks: Arc<crate::executor::CommandManager>,
    /// 审批门控（危险操作门控）。协调器响应/状态查询直接持有
    /// （与 ToolRegistry 共享同一 Arc；实现已出 core，ADR-049 期 3-T1）。
    pub(crate) approval_gate: Option<Arc<dyn ApprovalGate>>,
    /// 待用户确认的操作指纹队列（与 ToolRegistry 共享同一 Arc；
    /// 状态展示直读，不经穿透）。
    pub(crate) pending_approval_fingerprints: Arc<TokioMutex<Vec<String>>>,
    /// 会话待办存储（P0：每轮把当前清单注入上下文的数据源）。
    ///
    /// `None` = 未装配（core 内单测、非会话场景）→ 退化为「不注入待办段」，
    /// 不报错。装配后**必须**与 `todo` 工具、REST API 是**同一实例**（工具写的
    /// 待办要立刻出现在下一轮上下文里）——各自 `TodoStore` 的内存快照互不感知。
    pub(crate) todo_store: Option<Arc<crate::todos::TodoStore>>,
    /// 续跑唤醒器（`register_task_waker` 时顺带存一份）。
    ///
    /// 为什么不复用 `background_tasks` 里那个：压缩后的续跑必须走
    /// [`TaskWaker::wake_for_continuation`]（绕过「无未消费新消息就不唤醒」的过滤
    /// ——压缩点由系统写入并立刻标记已消费，否则永远叫不醒）。
    pub(crate) continuation_waker: Arc<TokioMutex<Option<Arc<dyn TaskWaker>>>>,
    /// 自动轮保险丝状态：`session_id → (连续自动轮次数, 链起点, 是否已告警)`。
    ///
    /// 为什么需要：自动链的正确性依赖判据写对，而判据与确认分叉过一次
    /// （2026-12-14 无限唤醒：30+ 轮空转无人拦住）。计数是唯一骗不过的兜底。
    /// 详见 [`Agent::allow_auto_turn`]。
    pub(crate) self_wake_chains: AutoWakeChains,
    /// 已经**要求模型汇报过**的失败任务（`(session_id, 任务 id)`）。
    ///
    /// 为什么需要：`prepare_wake_context` 在「本会话有 1 小时内的失败」时插入
    /// 「必须汇报失败」的指令，而它默认「一次唤醒 = 一条新失败」。窗口内**每条**
    /// 自动轮都会重新要求汇报——与 2026-12-14 的无限唤醒叠加后，同一条失败被要求
    /// 汇报了几十次（用户看到的就是“每轮都在做失败汇报”）。
    ///
    /// 语义：按任务记账，**同一条失败只要求汇报一次**；用户发来新消息即清空
    /// （他看过界面了，之后新的自动轮可以重新提示）。
    pub(crate) reported_failures: ReportedFailures,
    /// 「压缩已完成、待在**轮边界**续跑」的会话集合。
    ///
    /// 为什么不在压缩处理点直接唤醒：那一刻**当前轮仍持有会话锁**
    /// （`process_message_stream` / `process_wake_locked` 全程持锁），
    /// [`AgentWakeForwarder::wake_for_continuation`] 里的 `turn_try_lock` 必然
    /// 失败并被当成「已有 loop 在跑」静默跳过 —— 结果是「压缩点已落库、续跑轮
    /// 永不出现」（ADR-053 实测：`compress_context` 返回 `scheduled`、会话里
    /// 出现压缩点，之后 240 秒无新轮）。
    ///
    /// 改为「轮内登记意图 + 锁释放后 flush」：不依赖重试与超时，事件顺序仍是
    /// idle → running（前端先看到这一轮收尾，再看到下一轮开始）。
    pub(crate) pending_continuation: Arc<TokioMutex<std::collections::HashSet<String>>>,
    /// 轮末产出物槽：`session_id → 最近一轮`。
    ///
    /// 只存**最近一轮**且由前端在轮末一次性取走（[`Self::take_turn_artifacts`]）：
    /// 产出物是展示数据，历史轮次按需重算（[`Self::turn_artifacts_at`] 读快照树），
    /// 不在这里堆积。
    pub(crate) turn_artifacts: Arc<TokioMutex<std::collections::HashMap<String, TurnArtifacts>>>,
}

impl Agent {
    /// 创建新的 Agent 实例。
    ///
    /// 此构造函数由 AgentBuilder::build() 调用，外部应通过 Builder 创建 Agent。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        default_model: String,
        context_pipeline: Arc<dyn ContextPort>,
        metrics: Arc<AgentMetrics>,
        agent_loop: AgentLoop,
        session_manager: Arc<dyn SessionManager>,
        snapshot_manager: Option<Arc<SnapshotManager>>,
        default_working_directory: Option<PathBuf>,
        working_sets: Arc<WorkingSetRegistry>,
    ) -> Self {
        // 从 AgentLoop 的 ToolRegistry 提取共享句柄（同一 Arc，非复制状态）：
        // 协调器对后台任务/审批的直接入口，避免逐调用三层穿透。
        let tool_registry = agent_loop.tool_registry();
        let background_tasks = tool_registry.background_tasks.clone();
        let command_tasks = tool_registry.command_tasks.clone();
        let approval_gate = tool_registry.approval_gate.clone();
        let pending_approval_fingerprints = tool_registry.pending_approval_fingerprints.clone();
        Self {
            default_model,
            context_pipeline,
            metrics,
            state: Arc::new(RwLock::new(AgentState::default())),
            agent_loop,
            session_manager,
            snapshot_manager,
            default_working_directory,
            working_sets,
            background_tasks,
            command_tasks,
            approval_gate,
            pending_approval_fingerprints,
            todo_store: None,
            continuation_waker: Arc::new(TokioMutex::new(None)),
            self_wake_chains: Arc::new(TokioMutex::new(std::collections::HashMap::new())),
            reported_failures: Arc::new(TokioMutex::new(std::collections::HashSet::new())),
            pending_continuation: Arc::new(TokioMutex::new(std::collections::HashSet::new())),
            turn_artifacts: Arc::new(TokioMutex::new(std::collections::HashMap::new())),
        }
    }

    /// 装配会话待办存储（P0：上下文注入的数据源）。
    ///
    /// 由 [`crate::agent::builder::AgentBuilder::with_todo_store`] 在 build 时
    /// 调用；未装配时 [`Agent::assemble_context`] 不注入待办段。
    pub(crate) fn with_todo_store(mut self, store: Arc<crate::todos::TodoStore>) -> Self {
        self.todo_store = Some(store);
        self
    }

    /// 获取会话级轮次锁（ADR-013 串行化；锁表由工作集注册表承载，ADR-035 §6）。
    ///
    /// 持锁期间该会话的任何其他轮次（用户消息 / 唤醒轮）**排队等待**；
    /// 通知唤醒走 [`Self::turn_try_lock`]（幂等，不排队）。
    pub(crate) async fn turn_guard(&self, session_id: &str) -> OwnedMutexGuard<()> {
        self.working_sets.lock(session_id).await
    }

    /// 尝试获取会话级轮次锁（幂等，不排队）——通知唤醒入口（ADR-035 §4）。
    ///
    /// 拿不到 = 该会话已有 loop 在跑 → 无需再启一个（那个 loop 的轮边界
    /// 续跑判定会消化新通知）。
    pub(crate) async fn turn_try_lock(&self, session_id: &str) -> Option<OwnedMutexGuard<()>> {
        self.working_sets.try_lock(session_id).await
    }
    /// 读取会话级模型选择（None = 未设置 / 会话不存在）。
    ///
    /// 会话级模型选择（对齐 DSH 的 Session-local model selection）：
    /// 合并解析见 [`crate::session::types::resolve_model_selection`]。
    pub(crate) async fn session_model_selection(
        &self,
        session_id: &str,
    ) -> Option<crate::session::types::SessionModelSelection> {
        // 只读 header 的 `model_selection`（`session_header` = 单列查询）：
        // `get_session` 会把整条链读出来反序列化，而这里只要一个字段。
        self.session_manager
            .session_header(session_id)
            .await
            .ok()
            .flatten()
            .and_then(|h| h.model_selection)
    }

    /// 解析本轮生效的模型选择：**请求带来的选择先校验、写进会话头；然后一律以会话头为准**。
    ///
    /// 口径（2026-12-15 用户定）：「前端显示什么就发什么；后端收到先校验，合法就更新
    /// 会话头，不合法报错；然后用会话头去发起请求——会话头是唯一事实」。
    ///
    /// 1. 请求带了任一字段（`provider` / `model` / `thinking`）视为「选择更新」：
    ///    - `provider` 与 `model` 必须**成对**给出（缺一 → invalid_input）；
    ///    - 按当前配置校验（provider 存在且启用 / model 属于该 provider / thinking
    ///      在该模型声明的档位内；`off`、空串归一成 `None`）→ 不合法 → invalid_input；
    ///    - 合法 → 写进会话头 `model_selection`（`upsert_model_selection`）。
    /// 2. 读会话头（唯一事实）：有 → **再校验一遍**（该模型 / provider 可能已被用户在
    ///    设置里删掉或禁用）→ 不合法 → invalid_input；合法 → 用它发起本轮请求。
    /// 3. 会话头没有选择（老会话 / 从未给过选择的内部轮次）→ 回落缺省
    ///    （`self.default_model`；`provider` 留 `None`，由 AgentLoop 默认路由兜底）。
    ///
    /// 配置槽位未注入（纯库 / 单测环境）时跳过配置校验，只做归一——保持 core 可独立测试。
    pub(crate) async fn resolve_turn_selection(
        &self,
        session_id: &str,
        request_provider: Option<&str>,
        request_model: Option<&str>,
        request_thinking: Option<String>,
    ) -> Result<crate::session::types::ResolvedModelSelection> {
        use crate::common::error::TianyanError;
        use crate::session::types::{normalize_thinking, validate_model_selection};
        let config = crate::config::try_get_config();

        // 1) 请求带选择 → 校验 → 写会话头
        if request_provider.is_some() || request_model.is_some() || request_thinking.is_some() {
            let (Some(provider), Some(model)) = (request_provider, request_model) else {
                return Err(TianyanError::invalid_input(
                    "会话级模型选择不完整：provider 与 model 必须成对给出",
                ));
            };
            let selection = match config.as_ref() {
                Some(cfg) => validate_model_selection(
                    cfg.as_ref(),
                    provider,
                    model,
                    request_thinking.as_deref(),
                )?,
                None => crate::session::types::SessionModelSelection {
                    provider: provider.trim().to_string(),
                    model: model.trim().to_string(),
                    thinking: normalize_thinking(request_thinking.as_deref()),
                },
            };
            let ws =
                self.working_sets.ensure(session_id).await.map_err(|e| {
                    TianyanError::Custom(format!("agent: 写入会话模型选择失败：{e}"))
                })?;
            ws.upsert_model_selection(selection)
                .await
                .map_err(|e| TianyanError::Custom(format!("agent: 写入会话模型选择失败：{e}")))?;
        }

        // 2) 读会话头（唯一事实）→ 再校验 → 用它
        if let Some(sel) = self.session_model_selection(session_id).await {
            let sel = match config.as_ref() {
                Some(cfg) => validate_model_selection(
                    cfg.as_ref(),
                    &sel.provider,
                    &sel.model,
                    sel.thinking.as_deref(),
                )
                .map_err(|e| {
                    TianyanError::invalid_input(format!(
                        "会话头里的模型选择已失效（请在界面上重新选择模型）：{e}"
                    ))
                })?,
                None => sel,
            };
            return Ok(crate::session::types::ResolvedModelSelection {
                provider: Some(sel.provider),
                model: sel.model,
                thinking: sel.thinking,
            });
        }

        // 3) 会话头没有选择 → 缺省（provider 留 None，由 AgentLoop 默认路由兜底）
        Ok(crate::session::types::ResolvedModelSelection {
            provider: None,
            model: self.default_model.clone(),
            thinking: None,
        })
    }

    /// 请求中止该会话**当前活动轮**（ADR-035 §9 / U10）。
    ///
    /// 「停止」端点在没有用户请求级取消标志时经此置位（唤醒轮/后台轮自己
    /// 注册的会话取消槽）；返回是否命中（false = 无活动轮可停）。
    pub async fn cancel_active_turn(&self, session_id: &str) -> bool {
        self.agent_loop
            .tool_registry()
            .request_cancel(session_id)
            .await
    }

    /// 该会话当前是否有活动轮（权威查询——纯通知状态模型的快照校正来源；
    /// 语义与 [`Self::cancel_active_turn`] 的命中判定一致，只读不置位）。
    pub async fn has_active_turn(&self, session_id: &str) -> bool {
        self.agent_loop
            .tool_registry()
            .has_active_turn(session_id)
            .await
    }

    /// 中止**所有**会话的当前活动轮（服务关停主动收尾用——退出不再干等）。
    /// 返回置位的会话数。
    pub async fn cancel_all_active_turns(&self) -> usize {
        self.agent_loop.tool_registry().cancel_all_sessions().await
    }

    /// 注册任务唤醒器（ADR-013：后台任务全部完成/失败 → 触发唤醒轮）。
    ///
    /// 由 server 装配层在 Agent 构建完成后调用（传入自引用转发器
    /// [`AgentWakeForwarder`]——Weak 打破循环引用）。
    pub async fn register_task_waker(&self, waker: Arc<dyn TaskWaker>) {
        self.background_tasks.set_waker(waker.clone()).await;
        // 顺带留一份给「压缩后续跑」（走 `wake_for_continuation` 那条通道）
        *self.continuation_waker.lock().await = Some(waker.clone());
        // 后台命令唤醒复用同一转发器（CommandWaker 适配）
        self.command_tasks
            .set_waker(Arc::new(CommandWakeAdapter(waker)))
            .await;
    }

    /// 唤醒轮（ADR-013）：后台任务全部完成或失败时触发主 agent 新一轮。
    ///
    /// 与用户轮共用 turn 锁（串行化）；上下文 = 会话历史（含已注入的
    /// System 完成通知）+ 唤醒指令；模型可输出空文本合法结束；失败重试
    /// [`WAKE_RETRY_LIMIT`] 次后降级为静默（消息已在 transcript，用户下
    /// 一条消息自然触发）。
    ///
    /// ADR-031：**流式化**——输出经调用方传入的 [`StreamEventSender`] 逐
    /// chunk 推送（调用方转发到统一事件通道，前端打字机看到汇总）。调用方
    /// 必须在调用**前**创建事件通道并**立即开始消费**（转发器先启动消费
    /// 任务再调用本方法）——唤醒轮期间事件实时流出；若先 await 本方法再
    /// 消费，输出会积压到轮结束（超过通道缓冲还会死锁：发送端等消费、
    pub(crate) async fn process_wake(
        &self,
        session_id: &str,
        sender: StreamEventSender,
        kind: TurnKind,
    ) {
        let turn = self.turn_guard(session_id).await;
        let outcome = self.process_wake_locked(session_id, sender, kind).await;
        // 锁释放后才 flush 续跑（唤醒轮内也可能请求压缩；见 `pending_continuation`）。
        // 被「停止」打断的唤醒轮**不得**再 flush：续跑与补唤醒是同一条自动接力链，
        // 用户点了停止之后又起一条新轮，看起来就是「停不下来」。
        // 失败同样不得续跑 / 补唤醒（重试已在轮内用尽，再补一发只会原地再失败）。
        let stop = outcome.stops_auto_chain();
        drop(turn);
        self.flush_continuation_unless_cancelled(session_id, stop)
            .await;
        // 放锁后再判一次通知（唤醒轮里同样可能「通知在最后一个检查点之后落库」）。
        self.wake_for_pending_notice(session_id, stop).await;
    }

    /// 唤醒轮主体（ADR-035 §4：**调用方须已持有会话锁**）。
    ///
    /// 幂等入口 [`AgentWakeForwarder::wake`] 用 `try_lock` 取得锁后直接调用本方法
    /// （避免重复取锁死锁）；持锁跨越整个唤醒轮 → "已有 loop 在跑"的判定与
    /// loop 收尾处于同一临界区，无丢通知窗口。
    /// 返回 `true` = 本轮被取消（「停止」置位）。
    pub(crate) async fn process_wake_locked(
        &self,
        session_id: &str,
        sender: StreamEventSender,
        kind: TurnKind,
    ) -> TurnOutcome {
        // ADR-035 §9：轮状态 running（auto=true 唤醒轮——前端显示"停止"，
        // 可中止；U10）。配对 idle 在两个出口（成功返回 / 放弃）发出。
        sender.send_turn_state(true, true, kind).await;
        // 触发源记账（P1）：谁在驱动这一轮、水位从哪到哪。连环唤醒时一行就能看出
        // 是不是同一个判据在反复放行 —— 不必再从「唤醒轮完成」的时间线反推
        // （2026-12-14 排查就是这么熬过来的）。
        let cursor_before = self
            .working_sets
            .get(session_id)
            .await
            .map(|ws| ws.notice_cursor());
        tracing::info!(
            session = %session_id,
            kind = kind.as_str(),
            notice_cursor_before = cursor_before.unwrap_or(-1),
            "自动轮开始"
        );
        // ADR-035 §9 / U10：唤醒轮注册**会话取消标志**——「停止」端点经
        // `request_cancel` 置位后，轮在 chunk 循环/轮顶/工具边界停止
        // （此前唤醒轮传 `cancel: None`，前端"停止"对它完全无效——U10 症状一）。
        let wake_cancel = Arc::new(AtomicBool::new(false));
        self.agent_loop
            .tool_registry()
            .set_delegation_cancel(session_id, Some(wake_cancel.clone()))
            .await;
        // 会话级模型选择（唤醒轮与用户轮同源）：读会话头（唯一事实）并校验——
        // 头里的模型/provider 可能已被用户在设置里删改 → 报错（与用户轮同一口径）。
        let wake_resolved = match self
            .resolve_turn_selection(session_id, None, None, None)
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tracing::error!(session = %session_id, error = %e, "唤醒轮的会话模型选择无效");
                self.finish_turn(session_id, Some(&sender), kind, TurnOutcome::Failed)
                    .await;
                sender.send_error(&format!("模型选择无效：{e}")).await;
                return TurnOutcome::Failed;
            }
        };
        let mut last_err: Option<String> = None;
        for attempt in 0..WAKE_RETRY_LIMIT {
            if attempt > 0 {
                tokio::time::sleep(WAKE_RETRY_DELAY).await;
            }
            let state = match self.load_and_build_state(session_id).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(session = %session_id, error = %e, "唤醒轮加载会话失败");
                    last_err = Some(e.to_string());
                    continue;
                }
            };
            let messages = self.prepare_wake_context(&state, session_id).await;
            // 唤醒轮同样刷新上下文快照：这一轮也会调工具（可能就问 `context_status`），
            // 不刷新的话工具会读到**上一轮**的占用（甚至别的会话的）。
            self.refresh_context_report(&state, session_id, &self.default_model)
                .await;
            let parent_id = {
                let s = state.read().await;
                s.structured_messages.last().map(|m| m.id.clone())
            };
            let start = Instant::now();

            let loop_result = self
                .agent_loop
                .clone()
                .run_stream(
                    &mut messages.clone(),
                    sender.clone(),
                    session_id,
                    parent_id.as_deref(),
                    &wake_resolved.model,
                    Some(&wake_cancel),
                    // 唤醒轮与用户轮同源：会话选择 > 全局默认
                    wake_resolved.thinking.clone(),
                    wake_resolved.provider.clone(),
                )
                .await;

            match &loop_result {
                Ok(AgentLoopResult::Answer { content, .. }) => {
                    if content.is_empty() {
                        // 空输出（含 reasoning-only——思考模型"想完没说话"）
                        // 直接按正常结束落库（前端可见思考，不静默）。
                        // 此前对 reasoning-only 重试整个唤醒轮，但实测确认
                        // 这是模型对 system 完成通知的系统性行为（相同上下文
                        // 重试结果相同）——整轮重试只浪费 LLM 调用，已移除；
                        // loop 内部对空响应的单次重试（针对偶发完全空响应）
                        // 仍保留。
                        tracing::info!(session = %session_id, "唤醒轮空输出（模型无需回复/仅思考）");
                    } else {
                        // 唤醒轮的两种来源：后台任务全部完成（含子代理报告）、
                        // 压缩后的续跑。日志不写死「后台任务」——否则续跑轮在
                        // 日志里被读成「后台任务汇总」（实测排查时误导过）。
                        tracing::info!(session = %session_id, "唤醒轮完成（后台任务汇总 / 压缩后续跑）");
                    }
                }
                Ok(AgentLoopResult::Cancelled { .. }) => {
                    tracing::debug!(session = %session_id, "唤醒轮被取消");
                }
                Ok(AgentLoopResult::MaxTurnsReached { content, .. }) => {
                    // ADR-030：唤醒轮用默认策略（max_turns 报错），此变体
                    // 仅防御性覆盖——尽力而为策略下达到轮数上限视为完成
                    tracing::info!(session = %session_id, content_len = content.len(), "唤醒轮达到轮数上限");
                }
                Err(e) => {
                    tracing::warn!(session = %session_id, error = %e, attempt, "唤醒轮执行失败");
                    last_err = Some(e.to_string());
                    continue;
                }
            }
            // 「本轮做过实际工作」的证据之一：循环走过不止一步（`turns > 1` = 执行过
            // 工具调用）。另一个证据是交付了新通知（水位前移）——见收尾处的保险丝记账。
            let used_tools = loop_result.as_ref().map(|r| r.turns() > 1).unwrap_or(false);
            // 结果落地（落库 / 流式收尾 → 指标 → 轮末压缩）——与用户轮共用同一段。
            //
            // C1：唤醒轮同样要跑轮末压缩检查——高负载区间若主要由唤醒轮推进
            // （等子代理报告 / 后台通知），无检查会让上下文持续增长而压缩被无限
            // 推迟（实测 60.8%→81.7% 区间零压缩）。压缩阶段现在同样响应
            // `wake_cancel`：此前唤醒轮这一路没有包 `cancellable`，点停止要等摘要
            // 生成完才退出，与「停止生效到步边界」的口径不一致。
            let (_, loop_outcome) = self
                .settle_loop_result(
                    &state,
                    session_id,
                    loop_result,
                    start,
                    &TurnMode::Stream {
                        sender: sender.clone(),
                    },
                    &self.default_model,
                    Some(wake_cancel.as_ref()),
                    true,
                )
                .await;
            // 空转检测：唤醒入口只放行「有待交付通知」的轮（`has_pending_notice`），
            // 所以这一轮理应带着通知醒来。若整轮既没有组装记账、也没有注入记账，
            // 却仍判有待交付通知 → 唤醒判据与交付确认又分叉了（2026-12-14 的无限
            // 唤醒空转正是这个形态，当时只在外部表现为「一直在被唤醒」）。
            // 只告警不改行为：没有可注入内容时，唯一正确的动作是退出，
            // 由 `finish_turn` 决定水位。
            if let Some(ws) = self.working_sets.get(session_id).await {
                if ws.pending_notice_upto().is_none() && ws.has_pending_notice().await {
                    tracing::warn!(
                        session = %session_id,
                        "唤醒轮空转：有待交付通知却没有进入上下文 / 注入——检查唤醒判据与交付确认是否分叉"
                    );
                }
            }
            // 收尾（唯一出口，见 `finish_turn` 的文档）
            // 结局：被停止 → Cancelled；否则用循环的真实结局（失败不得确认通知交付）。
            let outcome = if wake_cancel.load(std::sync::atomic::Ordering::SeqCst) {
                TurnOutcome::Cancelled
            } else {
                loop_outcome
            };
            self.finish_turn(session_id, Some(&sender), kind, outcome)
                .await;
            let cursor_after = self
                .working_sets
                .get(session_id)
                .await
                .map(|ws| ws.notice_cursor());
            // 保险丝记账：本轮**交付了新通知**（水位前移）⇒ 有进展的自动接力，
            // 计数清零（见 `note_auto_turn_progress`）；本轮**执行过工具**（做过实际
            // 工作）同样算进展。两样都没有才继续累加 —— 那才是空转（被唤醒却什么
            // 都没做、什么通知也没交付）。
            if outcome.commits_notice()
                && (used_tools
                    || matches!((cursor_before, cursor_after), (Some(b), Some(a)) if a > b))
            {
                self.note_auto_turn_progress(session_id).await;
            }
            tracing::info!(
                session = %session_id,
                kind = kind.as_str(),
                notice_cursor_before = cursor_before.unwrap_or(-1),
                notice_cursor_after = cursor_after.unwrap_or(-1),
                outcome = ?outcome,
                "自动轮结束"
            );
            return outcome;
        }
        tracing::warn!(
            error = ?last_err,
            session = %session_id,
            "唤醒轮重试 {} 次后放弃（消息已在会话中，用户下一条消息自然触发）",
            WAKE_RETRY_LIMIT - 1
        );
        // 重试耗尽：错误事件（前端可见——不再静默）
        sender
            .send_error(&format!("唤醒轮失败：{}", last_err.unwrap_or_default()))
            .await;
        // 同上：放弃路径同样走唯一收尾出口（失败：不确认通知交付）
        let outcome = if wake_cancel.load(std::sync::atomic::Ordering::SeqCst) {
            TurnOutcome::Cancelled
        } else {
            TurnOutcome::Failed
        };
        self.finish_turn(session_id, Some(&sender), kind, outcome)
            .await;
        outcome
    }

    /// 组装唤醒轮上下文（ADR-013）。
    ///
    /// 与 [`Self::assemble_context`] 的区别：**不添加用户消息**（无用户输入），
    /// 直接组装会话历史（System 完成通知已在其中）+ 会话定位 + 唤醒指令。
    ///
    /// 唤醒指令区分失败/完成场景：**失败必须汇报**（ADR-013 shouldReply =
    /// allComplete || isTaskFailure——失败唤醒的目的就是让主 agent 知情并
    /// 继续处理），只有"全部成功且无需输出"才允许空输出。此前指令把两者
    /// 混在一起，模型在失败场景下选择空输出结束，主 agent 静默无反馈。
    ///
    /// 失败判定限定**本会话 + 时间窗**（T1-2，见 [`is_fresh_failure`]）。
    async fn prepare_wake_context(
        &self,
        state: &Arc<RwLock<SessionState>>,
        session_id: &str,
    ) -> Vec<Message> {
        // 会话历史 + 前缀 + 会话定位（与用户轮共用组装；无用户消息注入）
        let mut messages = self.assemble_context(state, "").await;
        // 唤醒轮**不是续写**：剥离历史末条 assistant 的 reasoning，否则模型会把
        // 「上一轮 reasoning + 上一轮正文 + 唤醒提示」当成未完成文本继续写
        // （ADR-066；症状见 `strip_last_assistant_reasoning` 文档）。
        strip_last_assistant_reasoning(&mut messages);

        // 感知任务状态：**本会话、近期、且尚未要求汇报过**的失败 → 失败场景。
        //
        // 「尚未要求汇报过」是 2026-12-14 复盘补的一刀：判据只看「近期有失败」时，
        // 1 小时窗口内**每条**自动轮都会被要求汇报同一条失败 —— 与无限唤醒叠加后
        // 就是几十次重复（用户看到的就是「每轮都在做失败汇报」）。现在按任务 id
        // 记账，同一条失败只要求汇报一次；用户发来新消息即清空记账。
        let now_ms = chrono::Utc::now().timestamp_millis();
        let fresh_failures: Vec<String> = {
            let mut ids = Vec::new();
            let bg = self.background_tasks.snapshot().await;
            for t in bg.iter() {
                if is_fresh_failure(
                    session_id,
                    &t.parent_session_id,
                    t.status == crate::agent::background::TaskStatus::Failed,
                    t.completed_at,
                    now_ms,
                ) {
                    ids.push(format!("bg:{}", t.id));
                }
            }
            let cmd = self.command_tasks.list().await;
            for t in cmd.iter() {
                if is_fresh_failure(
                    session_id,
                    &t.parent_session_id,
                    t.status == crate::executor::CommandTaskStatus::Failed,
                    t.completed_at,
                    now_ms,
                ) {
                    ids.push(format!("cmd:{}", t.id));
                }
            }
            ids
        };
        let new_failures = self.unreported_failures(session_id, fresh_failures).await;
        let has_failure = !new_failures.is_empty();
        if has_failure {
            self.mark_failures_reported(session_id, &new_failures).await;
        }

        if has_failure {
            messages.push(Message::system(
                "## 自动唤醒轮\n这是一轮由后台任务完成（或失败）自动触发的处理轮，不是用户新消息。\n\
                 会话中有后台任务/命令执行失败：**必须向用户汇报失败情况**（哪些任务失败、\n\
                 失败原因、后续处理建议），并继续原有工作。\n\
                 禁止输出空文本结束本轮。",
            ));
        } else {
            messages.push(Message::system(
                "## 自动唤醒轮\n这是一轮由后台任务完成（或失败）自动触发的处理轮，不是用户新消息。\n\
                 若全部后台任务已完成：**必须向用户输出汇总**（哪些任务完成、\n\
                 结果摘要、后续计划），并继续原有工作。\n\
                 禁止输出空文本结束本轮。",
            ));
        }

        messages
    }

    /// 加载（或复用）可注入上下文（soul/rules/memories 前缀）。
    ///
    /// 会话级缓存 + 首次加载固化快照（提取自 assemble_context，唤醒轮共用）；
    /// `query` 用于首次加载时的语义检索（唤醒轮无用户查询，传空串）。
    async fn ensure_injectable(
        &self,
        state: &Arc<RwLock<SessionState>>,
        query: &str,
    ) -> InjectableContext {
        // 会话级缓存：soul 非空表示已加载过，跳过 I/O
        let soul_loaded = {
            let s = state.read().await;
            !s.injectable_context.soul.is_empty()
        };

        if !soul_loaded {
            // 会话生效工作目录（AGENTS.md 项目指令前缀的探测根 + 环境段文案来源）。
            // 三态值**整体**交给端口：探测根与警示必须同源，不能让调用方各判一次。
            // 会话 id 先取出：`state.read().await` 不能内联进 `tracing` 宏参数
            // （守卫跨 await 会让整个 future 失去 `Send`）。
            let session_id = state.read().await.session_id.clone();
            let workdir = self.resolve_working_directory(&session_id).await;
            if let Some(warning) = workdir.warning() {
                // 症状可见（ADR-038）：工作目录异常是用户该知道的装配问题
                tracing::warn!(
                    session = %session_id,
                    workdir = ?workdir.path(),
                    warning = %warning,
                    "会话工作目录异常"
                );
            }
            match self.context_pipeline.load_injectable(query, &workdir).await {
                Ok(ctx) => {
                    let injected_rules = ctx.rules_and_experiences.len();
                    if injected_rules > 0 {
                        self.metrics.record_rule_hit(injected_rules).await;
                    }
                    state.write().await.injectable_context = ctx.clone();
                    // 固化注入上下文快照到会话（重启后沿用同一份前缀内容）
                    let sid = state.read().await.session_id.clone();
                    self.persist_injectable_snapshot(&sid, &ctx).await;
                    ctx
                }
                Err(e) => {
                    tracing::warn!(error = %e, "加载可注入上下文失败");
                    self.metrics.record_pipeline_failure().await;
                    state.read().await.injectable_context.clone()
                }
            }
        } else {
            let s = state.read().await;
            s.injectable_context.clone()
        }
    }

    /// 注册动态工具（如 MCP 工具桥接）。
    ///
    /// 由 server 层在 Agent 构建后注入：配置中的 MCP 服务器工具经
    /// 桥接注册后，对 LLM 可见并可执行（与内置工具同等地位）。
    /// # Returns
    /// 每个工具的注册句柄（[`crate::agent::ToolRegistration`]）。装配期一次性注入的
    /// 调用方可以 `let _ =` 丢弃——句柄随 agent 一同失效，无需单独回收；
    /// 需要**运行期移除/换代**的调用方必须保存句柄，撤销时用它做身份校验。
    pub async fn register_dynamic_tools(
        &self,
        tools: Vec<Arc<dyn DynamicToolExecutor>>,
    ) -> Vec<crate::agent::ToolRegistration> {
        let mut registrations = Vec::with_capacity(tools.len());
        for tool in tools {
            registrations.push(
                self.agent_loop
                    .tool_registry()
                    .register_dynamic_tool(tool)
                    .await,
            );
        }
        registrations
    }

    /// 工具执行上下文快照（**装配层构造插件工具用**；ADR-049 期 1）。
    ///
    /// 字段全是 `Arc` / 策略值，克隆廉价且与 Agent 内部注册表**共享同一批依赖**
    /// （会话管理器 / VFS / 审批工作流），不是副本状态。
    ///
    /// 装配顺序因此成立：Agent 先就绪（内部注册表持有 ctx）→ 装配层取 ctx →
    /// 构造插件工具 → `register_dynamic_tools` 注入（追加末尾，前缀稳定性保持）。
    pub async fn tool_context(&self) -> crate::agent::tool_context::ToolContext {
        // 全局默认工作目录在这里再注入一次（幂等）：插件工具都从这份 ctx 构造，
        // 漏注入会让插件侧相对路径解析回退进程 cwd（服务安装目录）——与 Agent
        // 侧的 `default_working_directory` 分叉。值同源（都是本字段），不会漂移。
        self.agent_loop
            .tool_registry()
            .context()
            .clone()
            .with_default_working_directory(self.default_working_directory.clone())
    }

    /// 解析会话生效的工作目录（三态：绑定有效 / 绑定失效 / 未绑定 / 无可用目录）。
    ///
    /// 会话级绑定（`header.working_directory`，目录必须存在）优先，缺省用构建时
    /// 注入的全局默认（`[agent] working_directory`）。与工具侧
    /// [`crate::agent::tool_context::ToolContext`] 的相对路径解析**同源**（同一份
    /// 全局默认 + 同一条「绑定目录必须真实存在」规则）。
    ///
    /// 返回三态而不是 `Option<PathBuf>`：旧实现把「绑定目录失效」与「从未绑定」
    /// 压成同一个 `None`，环境段因此只能闭口不言——模型对着一个不存在的目录
    /// 反复试错，用户也不知道自己绑的工作区已经没了。
    ///
    /// 判定本身是纯函数 [`WorkingDirectory::resolve`]（可单测），这里只负责取数。
    pub(crate) async fn resolve_working_directory(&self, session_id: &str) -> WorkingDirectory {
        // 只取 header 的一列（`session_header` 走 `SELECT header_json`）：此前用
        // `get_session`，长会话（实测 5571 条 / 15.3 MB）会为了这一个字段把整条链
        // 读出来反序列化——回退与「每轮捕获快照」两条热路径都要走，一次约 190 ms。
        let bound = match self.session_manager.session_header(session_id).await {
            Ok(Some(header)) => header
                .working_directory
                .filter(|d| !d.trim().is_empty())
                .map(PathBuf::from),
            _ => None,
        };
        WorkingDirectory::resolve(bound.as_deref(), self.default_working_directory.as_deref())
    }

    /// 捕获工作区快照（消息处理前调用，键 = 本条用户消息 ID）。
    ///
    /// 快照根取会话生效的工作目录（会话级绑定优先，缺省全局配置），
    /// 经 [`SnapshotManager::with_workdir`] 绑定后捕获。
    ///
    /// 键用消息 ID 而非数字位置：位置会因删除/重排变化，而回退按钮挂在具体
    /// 消息上（`message_id` 稳定）。调用方须在用户消息落库后调用（ID 已生成）。
    pub(crate) async fn capture_workspace_snapshot(
        &self,
        session_id: &str,
        anchor_message_id: &str,
    ) {
        let Some(sm) = &self.snapshot_manager else {
            return;
        };
        // `.path()`：绑定失效时快照根是兜底目录（与工具侧解析同一口径）；
        // 「无可用目录」= 没有可快照的根，跳过（与迁移前行为一致）。
        let Some(workdir) = self
            .resolve_working_directory(session_id)
            .await
            .path()
            .map(std::path::Path::to_path_buf)
        else {
            return;
        };
        if let Err(e) = sm
            .with_workdir(workdir)
            .capture(session_id, anchor_message_id)
            .await
        {
            tracing::warn!(error = %e, session = %session_id, "工作区快照捕获失败");
        }
    }

    /// 轮末：算本轮产出物并放进槽位，等宿主取走（不落库）。
    ///
    /// 口径是「相对本轮开始那棵快照树的净变化」。失败只记 warn：产出物是展示
    /// 数据，不能让「快照遍历失败」影响轮结果。
    pub(crate) async fn collect_turn_artifacts(&self, session_id: &str, anchor: &str) {
        let Some(sm) = &self.snapshot_manager else {
            return;
        };
        let Some(workdir) = self
            .resolve_working_directory(session_id)
            .await
            .path()
            .map(std::path::Path::to_path_buf)
        else {
            return;
        };
        let workdir_label = workdir.display().to_string();
        let mgr = sm.with_workdir(workdir);
        // 轮末捕获「本轮结束」这一时刻的树（键 `{anchor}.after`）：树链由此补齐，
        // 「这一轮改了哪些文件」成为纯树对树 diff（28 k 条目实测 27 ms），不再
        // 需要重新感知工作区（同规模工作区实测 6.5 s）。
        // 捕获失败时下游 diff 得到 `not_found` → 展示侧回退扫描口径（不中断）。
        let after = SnapshotManager::after_key(anchor);
        if let Err(e) = mgr.capture(session_id, &after).await {
            tracing::warn!(
                error = %e,
                session = %session_id,
                "轮末快照捕获失败（产出物将退化为全量扫描）"
            );
        }
        match mgr.diff_trees(session_id, anchor, &after).await {
            Ok(files) => {
                let artifacts = TurnArtifacts {
                    anchor_message_id: anchor.to_string(),
                    workdir: workdir_label,
                    files,
                };
                self.turn_artifacts
                    .lock()
                    .await
                    .insert(session_id.to_string(), artifacts);
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    session = %session_id,
                    "轮末产出物计算失败（跳过展示）"
                );
            }
        }
    }

    /// 取走最近一轮的产出物（一次性消费：第二次调用返回 `None`）。
    pub async fn take_turn_artifacts(&self, session_id: &str) -> Option<TurnArtifacts> {
        self.turn_artifacts.lock().await.remove(session_id)
    }

    /// 按锚点算产出物（打开会话时补历史轮次用；不经过槽位）。
    ///
    /// `next_anchor` 是下一轮的用户消息 id，决定用哪一档比较：
    /// - `Some`：历史轮，比较「本轮开始树 vs 下一轮开始树」，两次读 JSON，不碰工作区；
    /// - `None`：最近一轮，比较「本轮开始树 vs 当前工作区」，走一次 stat 遍历
    ///   （因此这一档能给出文件大小，历史轮的大小恒为 0）。
    ///
    /// # Errors
    /// * 未装配快照管理器、会话没有可用工作目录、树已被 GC 时返回错误。
    pub async fn turn_artifacts_at(
        &self,
        session_id: &str,
        anchor: &str,
        next_anchor: Option<&str>,
    ) -> Result<TurnArtifacts> {
        let sm = self.snapshot_manager.as_ref().ok_or_else(|| {
            crate::common::error::TianyanError::invalid_input(
                "snapshot: 未配置工作区快照，无法计算产出物",
            )
        })?;
        let workdir = self
            .resolve_working_directory(session_id)
            .await
            .path()
            .map(std::path::Path::to_path_buf)
            .ok_or_else(|| {
                crate::common::error::TianyanError::invalid_input("snapshot: 会话没有可用工作目录")
            })?;
        let mgr = sm.with_workdir(workdir.clone());
        let files = match next_anchor {
            Some(next) => mgr.diff_trees(session_id, anchor, next).await?,
            None => {
                // 最近一轮：优先读轮末树（[`SnapshotManager::after_key`]）——常态
                // 路径，只读两份索引，与工作区大小无关。缺失（进程在轮末崩溃 /
                // 该轮早于轮末捕获机制）才回退到「树 vs 当前工作区」的扫描，
                // 那条路与工作区大小成正比（28 k 文件实测 6.5 s）。
                let after = SnapshotManager::after_key(anchor);
                match mgr.diff_trees(session_id, anchor, &after).await {
                    Ok(files) => files,
                    Err(e) if e.is_not_found() => {
                        // 缺轮末树（老会话 / 进程在轮末崩溃）：**不猜、也不扫**。
                        //
                        // 拿轮前树去比「此刻的工作区」，算出来的并不是「AI 这一轮
                        // 改了什么」，而是「那一轮结束之后到现在的一切变化」——用户
                        // 自己手动改的文件也会被算成 AI 改的。而代价是每次打开会话都要
                        // 重扫整棵工作区（实测 28k 文件 / 7.6 GB = 4.3 s）。
                        //
                        // 所以展示层留空：**没有轮末树就没有那张卡片**。宁缺勿错。
                        tracing::debug!(
                            session = %session_id,
                            anchor = %anchor,
                            "缺轮末树，本轮不展示产出物（不猜测、不重扫工作区）"
                        );
                        Vec::new()
                    }
                    Err(e) => return Err(e),
                }
            }
        };
        Ok(TurnArtifacts {
            anchor_message_id: anchor.to_string(),
            workdir: workdir.display().to_string(),
            files,
        })
    }

    /// 从持久化存储加载会话并构建 SessionState。
    ///
    /// ADR-035：装配了会话存储（`working_sets` 可用）时经工作集加载——
    /// 跨轮复用物化上下文 + seq 语义 + 廉价新鲜度自愈；未装配（测试桩）时
    /// 回退全量加载路径（行为与 ADR-035 之前一致）。
    pub(crate) async fn load_and_build_state(
        &self,
        session_id: &str,
    ) -> Result<Arc<RwLock<SessionState>>> {
        if self.working_sets.has_store() {
            match self.working_sets.ensure(session_id).await {
                Ok(ws) => return Ok(ws.state()),
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        session = %session_id,
                        "工作集加载失败，回退全量加载"
                    );
                }
            }
        }
        let session = self
            .session_manager
            .get_session(session_id)
            .await?
            .unwrap_or_else(|| Session::new(session_id));

        let state = Arc::new(RwLock::new(SessionState::new(session_id)));
        {
            let mut s = state.write().await;
            // 恢复注入上下文快照（重启后沿用会话固化的前缀内容，不重新检索——
            // 保证旧会话前缀稳定，prompt 缓存不失效；无快照时为空，首次加载填充）
            s.injectable_context = session.header.injectable_snapshot.unwrap_or_default();
            for sm in &session.messages {
                s.push_message(sm.clone());
            }
        }
        Ok(state)
    }

    /// 取会话工作集（未装配会话存储时为 `None`）。
    pub(crate) async fn working_set(&self, session_id: &str) -> Option<Arc<SessionWorkingSet>> {
        self.working_sets.get(session_id).await
    }

    /// 写入收口 ①（ADR-035 §3）：经工作集追加（落库 + 更新物化段 + 推进 seq）。
    ///
    /// ADR-039：唯一写入口 = 工作集（`ensure` 兼作加载），**无直写回退**；调用方
    /// 传入的 `state` 在有工作集时**就是**工作集的内存态（`load_and_build_state`
    /// 的返回源），故不重复写入。
    pub(crate) async fn persist_structured(
        &self,
        _state: &Arc<RwLock<SessionState>>,
        session_id: &str,
        msg: StructuredMessage,
        index_fts: bool,
    ) -> Result<()> {
        // ADR-039 收口 ①：唯一写入口（落库 + 物化段同步推进 + seq 语义）
        self.working_sets
            .ensure(session_id)
            .await?
            .append(&msg, index_fts)
            .await?;
        Ok(())
    }

    /// 组装当前轮次的上下文消息（soul/rules/memories 前缀 + 会话历史 + 会话定位）。
    ///
    /// 用户消息已由调用方写入 state（`persist_user_message` / 澄清续轮 / 唤醒轮），
    /// 本函数只做组装、不修改状态——用户消息的**单一创建点**在
    /// [`Self::persist_user_message`]（入库 + 内存状态同一份 StructuredMessage，
    /// 避免状态与库中消息链 id 分叉）。
    ///
    /// soul/rules/memories 仅会话首次加载，后续轮次复用缓存，
    /// 确保 system prompt 前缀稳定以命中 DeepSeek 前缀缓存。
    ///
    /// 图片（`message.content_parts`）随用户消息写入会话状态，经
    /// `ContextAssembler` 组装为多模态传输消息，对 LLM 可见。
    ///
    /// **当前待办清单每轮都注入**（P0，治「做着做着就忘了」）：从
    /// [`Self::todo_store`] 读本会话条目渲染成摘要，交给组装器插在最后一条
    /// user 消息之前（不进系统前缀——待办每轮可变，进前缀会让 prompt 缓存每轮
    /// 失效）。未装配 store 或清单为空 → 不注入（不报错、不占 token）。
    pub(crate) async fn assemble_context(
        &self,
        state: &Arc<RwLock<SessionState>>,
        query: &str,
    ) -> Vec<Message> {
        // 加载（或复用）可注入上下文：soul/rules/memories 前缀
        let injectable = self.ensure_injectable(state, query).await;

        // 当前待办摘要（读取在拿 state 读锁之前：`list_by_session` 有 I/O，
        // 守卫跨 await 会让整个 future 失去 `Send`）
        let session_id = state.read().await.session_id.clone();
        let todos_summary = match self.todo_store.as_ref() {
            Some(store) => {
                crate::todos::render_todos_summary(&store.list_by_session(&session_id).await)
            }
            None => None,
        };
        // 尾部摘要只剩待办。低余量提示**不再在这里出现**：它在轮起点算一次，而占用
        // 的增长全在轮内（多步工具），数字到下一步就过期；提示改为**轮内按阈值追加**
        // （`AgentLoop::push_context_notice_if_crossed`：跨 60% / 80% 各一次），
        // 模型需要时还可以自己调 `context_status` 查实时值。
        //
        // 当轮相关记忆（ADR-062 §2.5）：每轮检索一次，与待办同属可变后缀段。
        // 与前缀里的 `memories` 分工见 `TurnMemory` 文档：前缀那条整段会话冻结，
        // 本段每轮重算，因此写入的条目下一轮即可见。检索同样在拿 state 读锁之前。
        //
        // 工作目录一并传入：尾部段与 `ensure_injectable` 走**同一份**判定
        // （`resolve_working_directory`）→ 同一套项目作用域规则。缺它时前缀滤掉的
        // 异项目条目会从尾部注入回来（审查 P1）。判定有 I/O，必须在拿 state 读锁
        // 之前做完（守卫跨 await 会让整个 future 失去 `Send`）。
        let working_directory = self.resolve_working_directory(&session_id).await;
        let turn_memories = match self
            .context_pipeline
            .load_turn_memories(query, TURN_MEMORY_LIMIT, &working_directory)
            .await
        {
            Ok(items) => items,
            Err(e) => {
                // 少一段参考比整轮失败好：检索不可用时按「本轮无相关记忆」继续。
                tracing::warn!(error = %e, "当轮记忆检索失败，本轮不注入相关记忆段");
                Vec::new()
            }
        };
        let memory_summary = ContextAssembler::render_turn_memories(&turn_memories);
        // 两段都是可变后缀：待办在前（执行态），记忆在后（参考资料）。
        let tail_summary = match (todos_summary, memory_summary) {
            (None, None) => None,
            (Some(todos), None) => Some(todos),
            (None, Some(memories)) => Some(memories),
            (Some(todos), Some(memories)) => Some(format!("{todos}\n{memories}")),
        };

        let s = state.read().await;
        let sid = s.session_id.clone();
        // ADR-050 修订：历史 tool 图片不再随请求重发（只发 `session_images/<sha>`
        // 引用），图片字节只在**产生它的那一轮**由 agent loop 附加（`hydrate`）。
        // 逐轮全量重发会让请求体按 base64 字节线性增长（实测 134 张截图 = 48 MB），
        // 而 token 账本对此几乎没有感知（约 1,000 token/张）——撞上游 body 上限
        // 即 HTTP 413。理由与取舍见 `ContextAssembler::assemble_with` 文档。
        let mut messages = ContextAssembler::assemble_with(
            &s.structured_messages,
            &injectable,
            tail_summary.as_deref(),
        );

        // 注入会话定位信息：早期对话被压缩后，摘要字段可能不足以恢复细节，
        // 告知 LLM 当前会话 URI，使其可用 vfs_read 检索被压缩的原始记录。
        // 位置固定在 system 前缀（soul/rules）之后、历史消息之前，
        // 同会话内内容恒定，不影响 DeepSeek 前缀缓存。
        insert_session_hint(&mut messages, &sid);
        drop(s);

        // ADR-035 §4：组装即「消费到库尾」——这是轮边界续跑判定与唤醒幂等
        // 的唯一依据（读取进度为推导值，非独立水位）。
        if let Some(ws) = self.working_sets.get(&sid).await {
            let upto = ws.last_seq();
            ws.mark_consumed(upto);
            // **组装即交付候选**（2026-12-14 修订）：历史已把 `upto` 之前的通知放进了
            // 本轮上下文——那就是交付本身，`finish_turn` 在轮成功收尾时据此前推
            // `notice_cursor`（取消 / 失败丢弃 → 下次重新投递，at-least-once 不变）。
            //
            // 为什么不能只 `mark_consumed`：注入路径（`inject_pending_if_any`）只看
            // 「组装**之后**新落库」的增量，装配前已落库的通知永远走不到
            // `note_notice_injected` → `notice_cursor` 停在最后一次注入的位置。
            // 而它正是唤醒判据（`has_pending_notice`）⇒ 每轮收尾都判「还有待交付
            // 通知」⇒ 补唤醒 ⇒ 唤醒轮组装、退出、再判 ⇒ **无限唤醒空转**。
            // 实测：`notice_cursor = 569` / 库尾 732，seq 602 的完成通知早已进入
            // 上下文（模型也汇总过），水位再没动过，唤醒轮 6–8 秒一轮转了 30+ 轮。
            ws.note_notice_injected(upto);
        }

        messages
    }

    /// 持久化注入上下文快照到会话头部（JSONL 首行）。    ///
    /// 会话首次加载时调用一次：前缀内容（soul/rules/memories）随会话固化，
    /// 重启后 `load_and_build_state` 直接恢复，不重新检索——旧会话前缀稳定，    /// prompt 缓存不失效。失败仅告警（本次运行内存缓存仍生效）。
    pub(crate) async fn persist_injectable_snapshot(
        &self,
        session_id: &str,
        ctx: &InjectableContext,
    ) {
        self.update_session_header(session_id, "持久化注入上下文快照", |h| {
            h.injectable_snapshot = Some(ctx.clone());
        })
        .await;
    }

    /// 清空注入上下文快照（压缩点调用）：内存缓存 + 持久化快照一并失效，
    /// 下一轮 assemble_context 重新加载并固化新快照。
    async fn invalidate_injectable_snapshot(
        &self,
        state: &Arc<RwLock<SessionState>>,
        session_id: &str,
    ) {
        state.write().await.injectable_context = InjectableContext::default();
        self.update_session_header(session_id, "清空注入上下文快照", |h| {
            h.injectable_snapshot = None;
        })
        .await;
    }

    /// 更新会话头部字段的公共骨架（get_session → 修改 header → update_session）。
    ///
    /// 会话不存在或更新失败仅告警（内存状态仍生效）；`what` 用于告警日志
    /// 区分调用方。三个会话头部持久化点（注入快照 / 待处理追问 / 快照失效）
    /// 共用，消除逐份复制的 get/update 样板。
    async fn update_session_header(
        &self,
        session_id: &str,
        what: &str,
        f: impl FnOnce(&mut crate::session::SessionHeader),
    ) {
        // ADR-039 收口 ③：经工作集镜像读改落库（快照变化时同步内存前缀）——
        // 三个调用点（注入快照固化 / 待处理追问 / 快照失效）统一走唯一写入口；
        // `ensure` 兼作加载，不再回退 `SessionManager` 直写。
        let result = match self.working_sets.ensure(session_id).await {
            Ok(ws) => ws.update_header(f).await,
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            tracing::warn!(error = %e, session = %session_id, "更新会话头部失败（{what}）");
        }
    }

    /// 判断是否需要压缩，如果需要则生成摘要 StructuredMessage 并持久化。
    ///
    /// 压缩成功后执行会话转换点刷新（自动/手动压缩共用）：
    /// 清空 injectable_context 缓存 —— 下一轮 `assemble_context` 重新加载，
    /// learned rules / memories 最新化（GEPA 经验对会话后续阶段可见）。
    ///
    /// 压缩已重建 system 前缀（摘要消息插入），此刻刷新零额外缓存成本，
    /// 是会话内唯一的免费刷新点。
    ///
    /// 返回压缩生成的摘要消息（`Some` = 发生了压缩；`None` = 无需压缩）。
    /// 自动压缩调用方忽略返回值（压缩检查只是副作用）；手动压缩透传给前端。
    /// 本会话是否有待处理的主动压缩请求（`compress_context` 登记）。
    fn has_compression_request(&self, session_id: &str) -> bool {
        self.agent_loop
            .tool_registry()
            .context()
            .compression_requests
            .is_pending(session_id)
    }

    /// 处理模型主动请求的压缩，并把**续跑意图登记**到
    /// [`Self::pending_continuation`]（由轮边界 flush 生效）。
    ///
    /// 三段硬顺序：
    /// 1. 真正压缩（`force = true`：模型自己判断的，跳过窗口阈值；仍受「≥6 条消息」保护）；
    /// 2. 压缩没发生（`None`：消息不足 / 摘要为空）→ **不续跑**——拿旧上下文继续只会白跑；
    /// 3. 保险丝（60 次 / 1 小时）→ **登记**续跑。
    ///
    /// **不再用 goal 判据**（用户口径变更，2026-11）：模型主动调 `compress_context`
    /// 本身就是「我还要继续」的明确表达 —— 它压缩完就该接着干，而不是停下来等用户
    /// 再发一句。原来的「有 active goal 才续跑」在实测里表现为：模型压完、交接说明也
    /// 写好了，系统却因为会话没有 goal 直接不续（日志 `压缩完成，但没有 active goal
    /// → 不自动续跑`），任务凭空停住。**自动压缩（轮末兜底）仍不续跑** —— 那条路径
    /// 没有模型意图，继续跑只会白烧 token。
    ///
    /// 为什么登记而不是当场唤醒：本方法在**轮内**被调用（会话锁被当前轮持有），
    /// 直接唤醒会被 `turn_try_lock` 挡住（见 [`Self::pending_continuation`] 的
    /// 文档）。登记后由持有锁的一方在 `drop(turn_guard)` 之后 flush。
    async fn handle_compression_request(
        &self,
        state: &Arc<RwLock<SessionState>>,
        session_id: &str,
        model: &str,
    ) {
        let Some(request) = self
            .agent_loop
            .tool_registry()
            .context()
            .compression_requests
            .take(session_id)
        else {
            return;
        };
        // 交接说明目前只记日志：把它拼进摘要 prompt 需要扩 `ContextPort` 契约
        // （`compress_for_session` 加参数），留作后续；摘要本身的增量合并已能保住主线。
        if let Some(h) = request.handoff.as_deref() {
            tracing::info!(session = %session_id, handoff = %h, "压缩请求带交接说明");
        }
        let compressed = self
            .maybe_compress_and_persist(state, session_id, true, request.handoff.as_deref())
            .await
            .is_some();
        if !compressed {
            tracing::warn!(
                session = %session_id,
                "主动压缩未发生（消息不足或摘要为空），不续跑"
            );
            return;
        }
        // 压缩后立即刷新快照：模型下一轮读到的余量必须是压缩后的数字
        self.refresh_context_report(state, session_id, model).await;
        // 保险丝**不在这里**判：计数挪到了起轮入口（`wake_for_continuation`）。
        // 这里只是「登记意图」，在轮内计数会让一次续跑扣掉两次额度。
        self.queue_continuation(session_id).await;
    }

    /// 登记「压缩完成后续跑」的意图（轮内调用，不唤醒）。
    async fn queue_continuation(&self, session_id: &str) {
        self.pending_continuation
            .lock()
            .await
            .insert(session_id.to_string());
    }

    /// 轮边界 flush：**会话锁已释放**之后调用，把登记的续跑意图交给唤醒器。
    ///
    /// 调用点全部是「持锁函数的出口」：`process_message` /
    /// `process_message_stream` / `process_wake`，以及唤醒轮 spawn 任务在
    /// `drop(turn_guard)` 之后。放在锁外是硬要求——锁内唤醒会被
    /// `turn_try_lock` 判为「已有 loop 在跑」而丢弃（ADR-053 实测 bug）。
    pub(crate) async fn flush_pending_continuation(&self, session_id: &str) {
        if self.pending_continuation.lock().await.remove(session_id) {
            self.wake_after_compression(session_id).await;
        }
    }

    /// 轮收尾的续跑落地点：**被取消（用户停止）时丢弃意图**，否则正常 flush。
    ///
    /// 「压缩后续跑」与「补唤醒」（`agent_loop::wake_if_pending_notices`）是同一条
    /// 自动接力链的两端：用户点停止之后若还 flush，收尾放锁后会立刻起一条
    /// **看不出区别的新轮**（同会话、同一套渲染），用户只能再点一次。
    /// 2026-12-14 实测：连点两次停止，每次都有新轮接手，界面一直在「思考 + 工具步骤」。
    ///
    /// 四个调用点（`coordinator::process_message_stream`、`process_wake`、
    /// `AgentWakeForwarder::wake` 与 `wake_for_continuation` 的 spawn 尾）统一走
    /// 这一处，避免「修了一处、漏了一处」。
    pub(crate) async fn flush_continuation_unless_cancelled(
        &self,
        session_id: &str,
        cancelled: bool,
    ) {
        if cancelled {
            self.pending_continuation.lock().await.remove(session_id);
        } else {
            self.flush_pending_continuation(session_id).await;
        }
    }

    /// 一轮收尾的**唯一出口**：清会话取消槽 + 发 `turn_state(idle)`。
    ///
    /// 放锁之后的续跑落地点是 [`Self::flush_continuation_unless_cancelled`]，
    /// 两者合起来覆盖「四件收尾」（清槽 / 发 idle / flush 续跑 / 补唤醒）。
    ///
    /// # 为什么要收成一处
    ///
    /// 这四件事的触发条件彼此耦合（取消 ⇒ 不 flush、清槽、发 idle），却是四处
    /// 独立书写。每新增一个「会跑一轮」的入口，就要求改动者在脑内重建整张矩阵。
    /// 历史上 `AgentWakeForwarder::wake` 与 `wake_for_continuation` 的 spawn 尾部
    /// 各漏了一处「取消则不续跑」，直接后果是「点了停止还在跑」（2026-12-14）。
    ///
    /// # 参数
    ///
    /// - `sender`：流式入口传 `Some`（要发 `turn_state(idle)`）；非流式传 `None`；
    /// - `kind`：本轮来源（`TurnKind`）——`auto` 由它推出，前端据此区分
    ///   「你的轮 / 后台通知汇总 / 压缩续跑」；
    /// - `outcome`：本轮结局（`TurnOutcome`）——决定「本轮注入过的通知算不算已交付」
    ///   （**at-least-once 的唯一落地点**，见下方 ①）——只有 `Success` 才确认交付。
    ///
    /// 清槽**无条件**执行（正常结束 / 取消 / 失败一视同仁）：槽是「停止端点的
    /// 置位入口」，不是「取消标志的存放处」；残留槽会让 `has_active_turn` 恒真，
    /// 快照帧永久报 running，前端按钮再也回不到「发送」。
    pub(crate) async fn finish_turn(
        &self,
        session_id: &str,
        sender: Option<&StreamEventSender>,
        kind: TurnKind,
        outcome: TurnOutcome,
    ) {
        // ① 通知水位的确认 / 丢弃（at-least-once 的落地点）。
        //
        // 注入时只记账（`note_notice_injected`），这里才决定命运：
        // - 正常收尾（Success）→ 前推 `notice_cursor`（确认交付，落库）；
        // - 取消 / 失败（Cancelled / Failed）→ 只清记账、**水位不动** → 通知下次重新投递。
        //
        // 反过来（注入即前推）就会在「注入之后、请求返回之前」被取消时永久丢通知。
        // 失败同样不得确认：`apply_loop_result` 的 `Err` 分支不外抛、唤醒轮重试
        // 耗尽同样拿不到取消信号——旧 `cancelled: bool` 把它们当正常收尾，水位被
        // 推到库尾 ⇒ `has_pending_notice()` 为假 ⇒ 模型没读到的通知再也不补发。
        if let Some(ws) = self.working_sets.get(session_id).await {
            if outcome.commits_notice() {
                if let Some(upto) = ws.pending_notice_upto() {
                    if let Err(e) = ws.commit_notice_cursor(upto).await {
                        tracing::warn!(
                            session = %session_id,
                            error = %e,
                            "确认通知交付失败（下次会重投，宁可重汇总一次）"
                        );
                    }
                    ws.clear_pending_notice();
                }
            } else {
                ws.clear_pending_notice();
            }
        }
        // ② 清槽 + 发 turn_state(idle)
        self.agent_loop
            .tool_registry()
            .set_delegation_cancel(session_id, None)
            .await;
        if let Some(s) = sender {
            s.send_turn_state(false, kind.is_auto(), kind).await;
        }
    }

    /// 一轮的**结果落地**：结果落库 / 流式收尾 → 指标 → 轮末压缩检查。
    ///
    /// 用户轮（`run_agent_turn`）与唤醒轮（`process_wake_locked`）共用。此前这段在
    /// 两处各写一遍，而且**压缩阶段是否响应取消不一致**：用户轮用
    /// `cancellable(cancel, …)` 包住，唤醒轮没有——于是唤醒轮在压缩期间点停止，
    /// 要等摘要生成完才退出，与「停止生效到步边界（含压缩这类收尾）」的口径不一致。
    /// 抽成一处后两轮同语义，且以后加新的落地点（产出物、指标扩展）只改这里。
    ///
    /// 返回 `apply_loop_result` 组装的响应（唤醒轮可忽略）。
    #[allow(clippy::too_many_arguments)]
    async fn settle_loop_result(
        &self,
        state: &Arc<RwLock<SessionState>>,
        session_id: &str,
        loop_result: Result<AgentLoopResult>,
        start: Instant,
        mode: &TurnMode,
        model: &str,
        cancel: Option<&AtomicBool>,
        do_compress: bool,
    ) -> (AgentResponse, TurnOutcome) {
        let (response, loop_tokens, outcome) = self
            .apply_loop_result(state, loop_result, start, mode)
            .await;
        self.update_agent_metrics(session_id, loop_tokens.as_ref(), loop_tokens.is_some())
            .await;
        // 轮末压缩：**模型主动请求优先**于自动阈值压缩（两条都跑只会让第二次徒劳）。
        if self.has_compression_request(session_id) {
            // 续跑意图在内部**登记**：本方法在轮内（会话锁被当前轮持有），此处唤醒
            // 必然被 `turn_try_lock` 判为「已有 loop 在跑」而丢弃；由调用方在放锁后
            // 经 `flush_continuation_unless_cancelled` 落地。
            self.handle_compression_request(state, session_id, model)
                .await;
        } else if do_compress {
            // 压缩阶段可取消：取消先到 → 跳过压缩（摘要下轮重算，幂等）；轮结果
            // （回答）已交付 / 已落库，不受影响。
            let _ = cancellable(
                cancel,
                self.maybe_compress_and_persist(state, session_id, false, None),
            )
            .await;
        }
        (response, outcome)
    }

    /// **自动轮保险丝**：放行本次自动轮（通知唤醒 / 压缩续跑共用）。
    ///
    /// 计数的是「同一会话的**连续无进展自动轮**」：每次起一条自动轮 +1；轮末若
    /// **交付了新通知**（`notice_cursor` 前移，见 [`Self::note_auto_turn_progress`]）
    /// → 计数清零；用户发来新消息清零（[`Self::reset_self_wake_chain`]，在
    /// `run_agent_turn` 入口调用）。
    ///
    /// 熔断后**保持熔断**（不清表、不重置）：旧实现在熔断时 `remove` 掉计数，下一次
    /// 调用又从头开始 —— 等于「每 N 轮停一次」，自动链仍然无限
    /// （`test_auto_turn_fuse_blocks_and_stays_blocked` 锁住这一条）。
    ///
    /// 为什么是「无进展」而不是「没有输出」：空转轮也会正常说一句话（「本轮无后台
    /// 任务完成」），「有没有输出」骗得过；**有没有交付通知**（水位前移）骗不过。
    /// 也不能按「连续自动轮次数」一刀切：正常长任务的自动接力本来就是一轮接一轮
    /// （每条后台命令完成通知拉起一轮）——2026-12-15 实证 10 轮都在干活却被熔断，
    /// 之后的通知再也没人汇总。
    pub(crate) async fn allow_auto_turn(&self, session_id: &str) -> bool {
        let mut guard = self.self_wake_chains.lock().await;
        let entry = guard
            .entry(session_id.to_string())
            .or_insert((0, Instant::now(), false));
        if entry.0 >= MAX_AUTO_ROUNDS || entry.1.elapsed() >= MAX_AUTO_SPAN {
            if !entry.2 {
                entry.2 = true;
                tracing::warn!(
                    session = %session_id,
                    rounds = entry.0,
                    elapsed_secs = entry.1.elapsed().as_secs(),
                    limit = MAX_AUTO_ROUNDS,
                    "自动轮保险丝熔断：连续自动轮已达上限，停止自动续跑——\
                     通知仍留在库里，用户下一条消息会把它带进来"
                );
            }
            return false;
        }
        entry.0 += 1;
        true
    }

    /// 轮末记账：本次自动轮**交付了新通知**（`notice_cursor` 前移）→ 保险丝计数清零。
    ///
    /// 「有进展」的判据是水位前移，不是「有没有输出」：自动轮里模型回了话却没有
    /// 交付通知（判据分叉的空转形态），水位不会动 —— 那种轮才会继续累加计数。
    ///
    /// 调用点：`process_wake_locked` 的成功出口（`finish_turn` 之后，非取消且
    /// `notice_cursor` 比轮开始前大）。
    pub(crate) async fn note_auto_turn_progress(&self, session_id: &str) {
        self.self_wake_chains.lock().await.remove(session_id);
    }

    /// 过滤掉「已经要求汇报过」的失败任务（见 [`Self::reported_failures`]）。
    async fn unreported_failures(&self, session_id: &str, ids: Vec<String>) -> Vec<String> {
        let guard = self.reported_failures.lock().await;
        ids.into_iter()
            .filter(|id| !guard.contains(&(session_id.to_string(), id.clone())))
            .collect()
    }

    /// 记账：这些失败已经要求汇报过（下一次自动轮不再重复要求同一条）。
    async fn mark_failures_reported(&self, session_id: &str, ids: &[String]) {
        let mut guard = self.reported_failures.lock().await;
        for id in ids {
            guard.insert((session_id.to_string(), id.clone()));
        }
    }

    /// 用户发来新消息 → 清空该会话的「已汇报失败」记账（他看过界面了）。
    async fn clear_reported_failures(&self, session_id: &str) {
        let mut guard = self.reported_failures.lock().await;
        guard.retain(|(sid, _)| sid != session_id);
    }

    /// 轮**放锁之后**的通知补偿唤醒；返回是否真的请求了唤醒。
    ///
    /// 为什么必须有这一道：通知可能在「本轮最后一个注入点之后、放锁之前」落库 ——
    /// 此时轮内 `inject_pending_if_any` 已经跑过，而 `wake_if_pending_notices` 的
    /// 三次延迟重试（150/500/1500ms）全部撞在**当前轮持有的会话锁**上被丢弃，
    /// 于是没有任何人再唤醒。2026-12-14 实测取证：完成通知 seq 1149 在模型收尾
    /// （seq 1148）之后落库，`notice_cursor` 停在 1080，该会话此后再无任何唤醒轮 ——
    /// 用户看到的就是「后台命令完成却没有继续」。
    ///
    /// 语义：放锁后**再判一次**，有未交付通知就请求一次唤醒；幂等仍由
    /// `AgentWakeForwarder` 的 `turn_try_lock` + `has_pending_notice` 保证，
    /// 空转由 [`Self::allow_auto_turn`] 的保险丝兜底。
    ///
    /// `cancelled`：本轮是否被用户「停止」——被停止后**不得**补唤醒。取消的轮
    /// 不确认通知（at-least-once，水位不动），所以此刻 `has_pending_notice()` 仍
    /// 为真；不挡这一道，收尾放锁会立刻起一条看不出区别的新轮（用户刚点掉
    /// 「思考过程 + 工具步骤」，一秒后又是一模一样的轮）。通知留在库里，用户下次
    /// 发言时随历史带入。与 `loop::wake_if_pending_notices` 的 `is_cancelled` 闸门
    /// 是同一道语义（2026-12-14 定的「取消后不补唤醒」，这里曾漏了）。
    pub(crate) async fn wake_for_pending_notice(&self, session_id: &str, cancelled: bool) -> bool {
        if cancelled {
            return false;
        }
        let has_pending = match self.working_sets.get(session_id).await {
            Some(ws) => ws.has_pending_notice().await,
            None => false,
        };
        if !has_pending {
            return false;
        }
        tracing::info!(
            session = %session_id,
            "轮外补偿唤醒：仍有未交付的通知（轮内检查点已过 / 补唤醒被锁挡掉）"
        );
        self.background_tasks.request_wake(session_id).await;
        true
    }

    /// 用户新消息到来 → 重置该会话的自唤醒链（新任务重新计数）。
    async fn reset_self_wake_chain(&self, session_id: &str) {
        self.self_wake_chains.lock().await.remove(session_id);
    }

    /// 触发续跑唤醒（压缩完成且任务仍未完成）。
    async fn wake_after_compression(&self, session_id: &str) {
        let waker = self.continuation_waker.lock().await.clone();
        match waker {
            Some(w) => w.wake_for_continuation(session_id).await,
            None => tracing::warn!(
                session = %session_id,
                "压缩后无法续跑：未装配唤醒器（服务端未调用 register_task_waker）"
            ),
        }
    }

    /// 刷新「上下文状态快照」（`context_status` 工具的数据源）。
    ///
    /// 调用点固定在**每轮组装完消息之后、跑循环之前**：占用取「最近一次请求的
    /// prompt 侧 token」，与压缩判定（[`Self::maybe_compress_and_persist`]）同源
    /// ——同一个 `prompt_side_tokens()`、同一个「跳过压缩点」规则。工具只读快照，
    /// 自己不复算，所以两个地方不会给出两个数。
    ///
    /// 未装配上下文策略（`NullContextPort`）时删除该会话条目：工具据此报
    /// 「未接入」，而不是拿旧数字糊弄。
    async fn refresh_context_report(
        &self,
        state: &Arc<RwLock<SessionState>>,
        session_id: &str,
        model: &str,
    ) {
        let (message_count, messages_since_marker, used_tokens) = {
            let s = state.read().await;
            let start_idx = s
                .structured_messages
                .iter()
                .rposition(|m| m.compression_marker)
                .unwrap_or(0);
            let since = &s.structured_messages[start_idx..];
            let used = since
                .iter()
                .rev()
                .find(|m| !m.compression_marker && (m.tokens.input > 0 || m.tokens.cache.read > 0))
                .map(|m| m.prompt_side_tokens())
                .unwrap_or(0);
            (s.structured_messages.len(), since.len(), used)
        };
        let Some(budget) = self.context_pipeline.compression_budget(used_tokens).await else {
            self.agent_loop
                .tool_registry()
                .set_context_report(session_id, None)
                .await;
            return;
        };
        let report = crate::agent::context_report::ContextReport {
            model: model.to_string(),
            now: chrono::Local::now()
                .format("%Y-%m-%d %H:%M:%S %:z")
                .to_string(),
            message_count,
            messages_since_marker,
            min_messages_before_compression: MIN_MESSAGES_BEFORE_COMPRESSION,
            budget,
            // 新的一轮还没跑第一步：实时值先清空，第一步请求回来后由 `AgentLoop`
            // 写入（`push_context_notice_if_crossed`）。留着上一轮的值会让
            // `context_status` 在「本轮第一步之前」报一个不属于本轮的占用。
            live_used_tokens: None,
        };
        self.agent_loop
            .tool_registry()
            .set_context_report(session_id, Some(report))
            .await;
    }

    pub(crate) async fn maybe_compress_and_persist(
        &self,
        state: &Arc<RwLock<SessionState>>,
        session_id: &str,
        force: bool,
        handoff: Option<&str>,
    ) -> Option<StructuredMessage> {
        // 锁内只取**标量**（段内条数 + 最近一次请求的输入用量），不拷贝消息实体：
        // 稳态下 `should_compress == false`，任何拷贝都是纯浪费——15.3 MB 的会话
        // 每轮在这里（含下游 `structured_to_messages` 与 `with_handoff`）共三次
        // 全量深拷贝，约 45 MB / 30–60 ms，然后 100% 被丢弃。
        let (seg_len, recent_input_tokens) = {
            let s = state.read().await;
            let start_idx = s
                .structured_messages
                .iter()
                .rposition(|m| m.compression_marker)
                .unwrap_or(0);
            let seg = &s.structured_messages[start_idx..];
            // 真实上下文占用：最近一次请求的 prompt 侧 token（取数口径单点见
            // `StructuredMessage::prompt_side_tokens`——`tokens.input` 是**完整输入**
            // （含缓存命中部分，`cache.read` 为其子集），两者相加会重复计算。
            // 压缩点自身不参与——其 tokens 是摘要请求的用量，不代表会话当前占用。
            let recent = seg
                .iter()
                .rev()
                .find(|m| !m.compression_marker && (m.tokens.input > 0 || m.tokens.cache.read > 0))
                .map(|m| m.prompt_side_tokens())
                .unwrap_or(0);
            (seg.len(), recent)
        };
        if seg_len < MIN_MESSAGES_BEFORE_COMPRESSION {
            return None;
        }

        // 前置判定通过（确实需要压缩）才拷贝消息实体与已有摘要
        let (messages_since_marker, existing_summary): (Vec<StructuredMessage>, Option<String>) = {
            let s = state.read().await;
            let marker_pos = s
                .structured_messages
                .iter()
                .rposition(|m| m.compression_marker);
            let start_idx = marker_pos.unwrap_or(0);
            // 本会话已有摘要 = 链上最后一个压缩点（T1：数据源单一、天然按会话——
            // 此前用压缩器的进程级 cached_summary，跨会话串号；见 compression/mod.rs）
            let existing = marker_pos.and_then(|i| {
                self.context_pipeline
                    .extract_marker_summary(&s.structured_messages[i])
            });
            (s.structured_messages[start_idx..].to_vec(), existing)
        };

        // 与请求组装同一套工具对规范化（ADR-043）：压缩摘要请求也走同一个上游，
        // 同样不能带断裂的 tool_calls 链（否则压缩本身 400、会话卡死）。
        let conversation: Vec<Message> =
            ContextAssembler::normalize_tool_pairs(&messages_since_marker)
                .iter()
                // 压缩摘要请求不带图（ADR-050 只为正常组装链路注入图片；
                // 摘要是"把历史压缩成文字"，重传图片字节纯属浪费预算）
                .flat_map(|sm| ContextAssembler::structured_to_messages(sm.as_ref()))
                .collect();

        let summary_sm = self
            .context_pipeline
            .compress_for_session(
                &conversation,
                session_id,
                recent_input_tokens,
                force,
                existing_summary.as_deref(),
                handoff,
            )
            .await?;
        let summary_sm = summary_sm.clone();

        // 压缩消耗补账：usage_logs 此前只由 AgentLoop 每轮写入，而压缩不走
        // AgentLoop（无 assistant 消息承载该请求用量）。摘要消息的 tokens 即
        // 压缩请求真实用量（pipeline 单点写入），此处转 TokenUsage 补记——
        // 会话统计（按 usage_logs 聚合）与全局统计从此都覆盖压缩消耗。
        let t = &summary_sm.tokens;
        let compress_usage = TokenUsage {
            prompt_tokens: t.input,
            completion_tokens: t.output,
            total_tokens: t.total,
            cache_read: t.cache.read,
            cache_write: t.cache.write,
        };
        self.agent_loop
            .record_usage_log(
                session_id,
                &self.default_model,
                None,
                &Some(compress_usage),
                None,
            )
            .await;

        // ADR-035 §2 段化：压缩后**收缩段**（段起点前移到新压缩点，丢弃其前
        // 历史）——压缩是段内唯一的收缩时机，否则段随会话无限增长。
        // **仅在摘要落库成功后收缩**：失败时收缩会推进消费水位
        // （`reshape_after_compression` 内部 `mark_consumed`）——把尚未注入的
        // 异步通知误标为已消费，且段起点会前移到库中并不存在的压缩点。
        match self
            .persist_structured(state, session_id, summary_sm.clone(), true)
            .await
        {
            Ok(()) => {
                if let Some(ws) = self.working_sets.get(session_id).await {
                    ws.reshape_after_compression().await;
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "持久化压缩摘要失败");
            }
        }

        // 会话转换点刷新（learned rules 缓存）
        self.invalidate_injectable_snapshot(state, session_id).await;

        Some(summary_sm)
    }

    /// 共享编排骨架：快照（可选）→ 持久化用户消息 → 准备上下文 → AgentLoop →
    /// 结果组装 → 指标更新 → 压缩检查（可选）。
    ///
    /// `process_message` 与 `process_message_stream` 两条路径共用此骨架；
    /// 差异段由 [`TurnOptions`] 参数化：
    /// - `mode`：Plain（构造 `AgentResponse`）或 Stream（`run_stream` + 流式事件）
    /// - `do_snapshot` / `do_compress`：快照与压缩检查开关（流式轮此前缺失
    ///   压缩检查的漂移在此修复）。
    /// - `model` — 本次使用的模型（调用方已解析）。
    /// - `start` — 由调用方传入，保证 `processing_time_ms` 测量窗口与调用前一致。
    /// - `parent_id` — 在 `assemble_context` 之后统一计算（挂接在当前用户消息之下），
    ///   与 process_message 原行为一致（澄清路径的回复链随之修正为 回答→回复）。
    /// - `cancel` — 取消标志（客户端断开/服务关停时置位）；`None` 表示不可取消。
    // 共享骨架：7 个参数均为单轮演进所需状态/依赖，收敛为结构体反而降低可读性
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_agent_turn(
        &self,
        state: &Arc<RwLock<SessionState>>,
        session_id: &str,
        message: &Message,
        model: &str,
        start: Instant,
        cancel: Option<&AtomicBool>,
        user_message_id: Option<&str>,
        options: TurnOptions,
    ) -> Result<(AgentResponse, TurnOutcome)> {
        // 用户新消息 = 新任务：重置该会话的自唤醒链（保险丝按「链」计数，
        // 不复用上一条消息留下的计数，否则长会话里几次压缩就撞上限）
        self.reset_self_wake_chain(session_id).await;
        // 同上：用户已经看过界面了，之后的自动轮可以重新提示失败（否则一条失败
        // 在一个会话里只会被汇报一次，用户错过就再也不提）。
        self.clear_reported_failures(session_id).await;

        // 1. Persist current user message
        // 流式路径：入库后立即发送确认事件（ADR-031：乐观渲染的 id 回显——
        // 携带前端 user_message_id 与落库后的真实 message_id，前端比对后
        // 把本地乐观消息替换为真实 id）。由入库侧发送保证确认与入库时序
        // 一致——服务端 pump 不再读取"最后一条消息"猜测当前轮归属（修复
        // 第二轮竞态：用户消息未入库时误发上一轮 assistant 边界，导致前端
        // 把上一轮输出合并进本轮占位而重复显示）。
        let persisted_user = self.persist_user_message(session_id, state, message).await;
        if let TurnMode::Stream { sender } = &options.mode {
            if let Some(sm) = &persisted_user {
                // ADR-031：乐观渲染的 id 回显（前端比对 user_message_id 后
                // 把本地乐观消息替换为真实 id）——与消息边界并存（波次过渡：
                // 前端乐观渲染落地后边界事件按 id 去重自动失效，波次 4 移除）。
                if let Some(umid) = user_message_id {
                    sender.send_user_message_id(umid, &sm.id).await;
                }
                sender.send_message_boundary(sm.clone()).await;
            }
        }

        // 1.2 捕获工作区快照（回退锚点 = 本条用户消息）。
        //
        // 顺序说明（快照键改消息 ID 后必须如此）：快照键取本条用户消息的 ID，
        // 而 ID 在 `persist_user_message` 落库时才生成——故捕获移到落库之后。
        // 两步之间没有任何工作区文件操作（落库只写数据库），故「消息处理前的
        // 工作区状态」语义不变。
        if options.do_snapshot {
            if let Some(sm) = &persisted_user {
                self.capture_workspace_snapshot(session_id, &sm.id).await;
            }
        }

        // 1.5 工具表变化检测（仅真用户轮）：MCP 增删 / 配置热重载 → 主动压缩。
        //
        // 设计取舍（2026-09 讨论）：请求侧工具定义**每轮现取**全局注册表——
        // 工具变化天然在下一轮可见；本检测的价值是把"因工具变化导致的提示词
        // 前缀缓存失效"与一次压缩**合并到同一轮**（变化立即可见 + 掉缓存值得），
        // 且只对主会话的用户轮付一次指纹成本。
        if options.do_toolset_check {
            let current = self.agent_loop.tool_registry().toolset_fingerprint().await;
            let changed = {
                let mut s = state.write().await;
                match s.toolset_fingerprint {
                    Some(prev) if prev == current => false,
                    Some(_) => {
                        s.toolset_fingerprint = Some(current);
                        true
                    }
                    None => {
                        // 首次（新会话/重启后首轮）：只记录基线，不触发压缩
                        s.toolset_fingerprint = Some(current);
                        false
                    }
                }
            };
            if changed {
                tracing::info!(session_id, "工具表已变化：主动压缩以重建前缀");
                // force=true：主动重建（消息不足时由压缩门槛自然拒绝）
                //
                // 压缩阶段可取消（结构性取消）：取消先到 → 摘要未生成/未落库
                //（下次自动压缩重算，幂等）；轮尚未启动 → 终止本轮。
                let compressed = cancellable(
                    cancel,
                    self.maybe_compress_and_persist(state, session_id, true, None),
                )
                .await;
                if compressed.is_none() {
                    return self
                        .finish_cancelled_early(session_id, state, start, &options.mode)
                        .await;
                }
            }
        }

        // 2. Prepare context（用户消息已由 persist_user_message 写入 state）
        //
        // 组装阶段可取消（结构性取消）：检索/加载在途操作随 future drop 终止
        //（纯读路径，无残留副作用）；取消 → 轮未启动，走早期取消收尾。
        let Some(messages) =
            cancellable(cancel, self.assemble_context(state, &message.content)).await
        else {
            return self
                .finish_cancelled_early(session_id, state, start, &options.mode)
                .await;
        };
        // 刷新上下文快照（`context_status` 工具的数据源）：这一刻 messages 已组装
        // 完、本轮还没发请求，工具在轮内读到的就是「本轮真实占用的基线」。
        self.refresh_context_report(state, session_id, model).await;

        // 3. Run agent loop (internal persistence in AgentLoop)
        let parent_id = {
            let s = state.read().await;
            s.structured_messages.last().map(|m| m.id.clone())
        };
        // 会话级模型选择的路由提供商（每臂取用；两条路径互斥）
        let route_provider = options.provider.clone();
        let loop_result = match &options.mode {
            TurnMode::Plain => {
                self.agent_loop
                    .clone()
                    .run(
                        &mut messages.clone(),
                        session_id,
                        parent_id.as_deref(),
                        model,
                        cancel,
                        options.thinking_effort,
                        route_provider,
                    )
                    .await
            }
            TurnMode::Stream { sender } => {
                self.agent_loop
                    .clone()
                    .run_stream(
                        &mut messages.clone(),
                        sender.clone(),
                        session_id,
                        parent_id.as_deref(),
                        model,
                        cancel,
                        options.thinking_effort,
                        route_provider,
                    )
                    .await
            }
        };

        // 4-6. 结果落地（落库 / 流式收尾 → 指标 → 轮末压缩）——与唤醒轮共用同一段
        let (response, outcome) = self
            .settle_loop_result(
                state,
                session_id,
                loop_result,
                start,
                &options.mode,
                model,
                cancel,
                options.do_compress,
            )
            .await;

        // 7. 轮末产出物：本轮工作区净变更（新增 / 修改 / 删除）。
        //
        // 锚点 = 本轮用户消息 id（与快照捕获用的是同一个值）：捕获在轮前、比较在
        // 轮后，差值即本轮净变化。展示数据，失败不影响轮结果（内部只 warn）。
        if let Some(sm) = &persisted_user {
            self.collect_turn_artifacts(session_id, &sm.id).await;
        }
        Ok((response, outcome))
    }

    /// 轮前置阶段（组装 / 轮前压缩）取消的提前收尾。
    ///
    /// 构造取消等价结果复用 [`Self::apply_loop_result`] 的取消分支——与
    /// AgentLoop 内取消完全同一收尾（"任务已取消"事件 + 指标 + response），
    /// 不引入第二套取消语义。
    async fn finish_cancelled_early(
        &self,
        session_id: &str,
        state: &Arc<RwLock<SessionState>>,
        start: Instant,
        mode: &TurnMode,
    ) -> Result<(AgentResponse, TurnOutcome)> {
        let loop_result = Ok(AgentLoopResult::Cancelled {
            total_tokens: TokenUsage::default(),
            last_turn_usage: None,
            turns: 0,
        });
        let (response, loop_tokens, outcome) = self
            .apply_loop_result(state, loop_result, start, mode)
            .await;
        self.update_agent_metrics(session_id, loop_tokens.as_ref(), loop_tokens.is_some())
            .await;
        Ok((response, outcome))
    }

    /// 组装 AgentLoop 结果：公共部分（状态更新 / 指标记录 / token 收集）集中，
    /// 输出按模式分叉——Plain 构造 [`AgentResponse`]；Stream 发送流式完成事件
    /// 并返回占位响应（内容已在 `run_stream` 阶段逐 chunk 推送完毕）。
    async fn apply_loop_result(
        &self,
        state: &Arc<RwLock<SessionState>>,
        loop_result: Result<AgentLoopResult>,
        start: Instant,
        mode: &TurnMode,
    ) -> (AgentResponse, Option<TokenUsage>, TurnOutcome) {
        let mut loop_tokens: Option<TokenUsage> = None;
        // 结局先算：失败的 `Err` 分支不外抛（只发 error 事件），不能靠返回值判成败
        let outcome = match &loop_result {
            Ok(AgentLoopResult::Cancelled { .. }) => TurnOutcome::Cancelled,
            Ok(_) => TurnOutcome::Success,
            Err(_) => TurnOutcome::Failed,
        };
        let response = match loop_result {
            Ok(AgentLoopResult::Answer {
                content,
                total_tokens,
                last_turn_usage,
                persisted_message,
                ..
            }) => {
                // T4：模型 finish_reason 已由 loop 持久化到 StructuredMessage.finish，
                // 流式完成事件复用该值（`persisted_message` 随后被 move 进 state）
                let finish_reason = persisted_message.finish.clone();
                // 消息已由 AgentLoop 落库（经工作集时其内存态同步已推进，
                // 见 `persist_structured`）；此处幂等补写内存态，覆盖回退路径
                push_message_if_absent(state, &persisted_message).await;

                self.metrics.record_execution(true).await;
                loop_tokens = Some(total_tokens.clone());
                match mode {
                    TurnMode::Plain => {
                        finalize_response(AgentResponse::simple(content), &total_tokens, start)
                    }
                    TurnMode::Stream { sender } => {
                        // 上下文占用语义用最后一轮单轮用量（跨轮累计值只用于
                        // 计费统计，不能当当前输入窗口展示——否则多轮工具
                        // 循环后前端显示超过 100% 的假占用）
                        let usage = last_turn_usage
                            .clone()
                            .unwrap_or_else(|| total_tokens.clone());
                        sender
                            .send_complete(
                                "",
                                StreamChunkType::Answer,
                                None,
                                finish_reason,
                                Some(usage),
                            )
                            .await;
                        finalize_response(AgentResponse::simple(content), &total_tokens, start)
                    }
                }
            }

            Ok(AgentLoopResult::MaxTurnsReached {
                content,
                total_tokens,
                last_turn_usage,
                turns,
            }) => {
                // ADR-030：尽力而为策略（子代理）达到轮数上限——返回最后
                // 输出（消息已逐轮持久化，不重复落库）
                tracing::info!(turns, "AgentLoop 达到轮数上限（尽力而为）");
                self.metrics.record_execution(true).await;
                loop_tokens = Some(total_tokens.clone());
                match mode {
                    TurnMode::Plain => {
                        finalize_response(AgentResponse::simple(content), &total_tokens, start)
                    }
                    TurnMode::Stream { sender } => {
                        let usage = last_turn_usage.unwrap_or_else(|| total_tokens.clone());
                        sender
                            .send_complete("", StreamChunkType::Answer, None, None, Some(usage))
                            .await;
                        finalize_response(AgentResponse::simple(content), &total_tokens, start)
                    }
                }
            }

            Ok(AgentLoopResult::Cancelled {
                total_tokens,
                last_turn_usage: _,
                turns,
            }) => {
                tracing::info!(turns, "AgentLoop 被取消");
                self.metrics.record_execution(false).await;
                loop_tokens = Some(total_tokens.clone());
                match mode {
                    TurnMode::Plain => finalize_response(
                        AgentResponse::simple("任务已取消".to_string()),
                        &total_tokens,
                        start,
                    ),
                    TurnMode::Stream { sender } => {
                        // 取消**不推正文**：界面上「这一轮停在这里」由状态行
                        // （`turn_state(idle)` → 空闲）与工具卡上的失败结果表达。
                        // 早先推一句「任务已取消」会作为一条 `answer` 增量被前端
                        // 当成**新的一步**（`start_new_step_after_tools` 见上一步
                        // 工具已出结果即新开行），随后上一步的权威消息又把这条新行
                        // 覆盖成同一张工具卡 —— 用户实测的现象正是「点停止后多出
                        // 一份重复的『思考过程 + 执行命令』」。
                        // 非流式（`Plain`）仍返回 "任务已取消"：HTTP 响应需要一个
                        // 人类可读的结果，且它不进会话列表。
                        sender
                            .send_complete("", StreamChunkType::Answer, None, None, None)
                            .await;
                        finalize_response(
                            AgentResponse::simple("任务已取消".to_string()),
                            &total_tokens,
                            start,
                        )
                    }
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "AgentLoop 执行失败");
                self.metrics.record_execution(false).await;
                match mode {
                    TurnMode::Plain => finalize_response(
                        AgentResponse::error(format!("处理失败：{}", e)),
                        &TokenUsage::default(),
                        start,
                    ),
                    TurnMode::Stream { sender } => {
                        sender.send_error(&format!("处理失败：{}", e)).await;
                        finalize_response(
                            AgentResponse::error(format!("处理失败：{}", e)),
                            &TokenUsage::default(),
                            start,
                        )
                    }
                }
            }
        };
        (response, loop_tokens, outcome)
    }

    /// 更新全局 Agent 指标（对话计数、token 统计）。
    pub(crate) async fn update_agent_metrics(
        &self,
        session_id: &str,
        loop_tokens: Option<&TokenUsage>,
        success: bool,
    ) {
        let mut st = self.state.write().await;
        st.conversations_processed += 1;
        if let Some(tokens) = loop_tokens {
            st.total_tokens.input += tokens.prompt_tokens;
            st.total_tokens.output += tokens.completion_tokens;
            st.total_tokens.total += tokens.total_tokens;
            self.metrics
                .record_token_usage(TokenRecord {
                    session_id: session_id.to_string(),
                    timestamp: chrono::Utc::now(),
                    total_tokens: tokens.total_tokens,
                    system_prompt_tokens: 0,
                    retrieved_tokens: 0,
                    success,
                })
                .await;
        }
    }

    /// 持久化当前用户消息（**单一创建点**：入库 + 内存状态同一份
    /// StructuredMessage，消息链 id 一致）。
    ///
    /// 返回入库成功后的结构化消息（供流式路径发送消息边界事件；
    /// 入库失败返回 `None`——边界事件缺失时前端保留本地 uuid，不误同步；
    /// 内存状态仍写入，会话可继续）。
    pub(crate) async fn persist_user_message(
        &self,
        session_id: &str,
        state: &Arc<RwLock<SessionState>>,
        message: &Message,
    ) -> Option<StructuredMessage> {
        let parent_id = {
            let s = state.read().await;
            s.structured_messages.last().map(|m| m.id.clone())
        };
        let images = message.image_urls();
        let user_msg = if images.is_empty() {
            Message::user(message.content.clone())
        } else {
            Message::user_with_images(message.content.clone(), images)
        };
        let user_sm = ContextAssembler::message_to_structured(
            &user_msg,
            session_id,
            parent_id.as_deref(),
            None,
        );
        // 内存状态与入库同步写入（此前 prepare_context 会再建一份不同 id 的
        // 消息，导致状态与库中消息链 id 分叉、assistant 的 parent 悬空）。
        // ADR-035 §4 实施约束：经工作集时**先落库取号、再进上下文**——否则
        // `last_seq` 落后于工作集，轮边界续跑判定会出现假阳性。
        match self
            .persist_structured(state, session_id, user_sm.clone(), true)
            .await
        {
            Ok(_) => Some(user_sm),
            Err(e) => {
                tracing::warn!(error = %e, "持久化用户消息失败");
                // 入库失败仍写内存（会话可继续；工作集路径下 append 未写内存）
                push_message_if_absent(state, &user_sm).await;
                None
            }
        }
    }
}

/// 幂等补写内存态（按消息 id 去重）。
///
/// 工作集路径下 `append` 已把消息写入**同一份**内存态（`load_and_build_state`
/// 返回源），此处不得重复追加；回退路径（未装配工作集）依赖本函数补齐内存态。
/// 只扫尾部若干条（链尾追加语义），避免长会话全表扫描。
async fn push_message_if_absent(state: &Arc<RwLock<SessionState>>, msg: &StructuredMessage) {
    let mut s = state.write().await;
    let n = s.structured_messages.len();
    let start = n.saturating_sub(8);
    if s.structured_messages[start..]
        .iter()
        .any(|m| m.id == msg.id)
    {
        return;
    }
    s.push_message(msg.clone());
}

/// 组装响应公共字段（token 用量 + 处理耗时）。
///
/// Plain/Stream 两路分支共用：消除逐分支重复的
/// `resp.token_usage = ...; resp.processing_time_ms = ...` 样板。
fn finalize_response(
    mut resp: AgentResponse,
    tokens: &TokenUsage,
    start: Instant,
) -> AgentResponse {
    resp.token_usage = tokens.clone();
    resp.processing_time_ms = start.elapsed().as_millis() as u64;
    resp
}

/// 向消息列表注入会话定位信息（assemble_context / prepare_wake_context 共用）。
///
/// 告知 LLM 当前会话 URI，使其可用 `vfs_read` 检索被压缩的原始记录
///（超长输出会被截断；精确查找建议改用 `session_recall`）。
/// 位置固定在 system 前缀（soul/rules）之后、历史消息之前；
/// 同会话内内容恒定，不影响 DeepSeek 前缀缓存。
fn insert_session_hint(messages: &mut Vec<Message>, session_id: &str) {
    let hint = format!(
        "## 会话定位\n当前会话 ID：{}\n若早期对话已被压缩且摘要信息不足，可用 vfs_read 工具读取 tianyan://session/{} 查看原始对话记录（JSONL 格式，含压缩前的完整消息；超长输出会被截断，精确查找建议用 session_recall 按关键词检索）。",
        session_id, session_id
    );
    let insert_at = messages
        .iter()
        .position(|m| m.role != MessageRole::System)
        .unwrap_or(messages.len());
    messages.insert(insert_at, Message::system(hint));
}

/// 任务唤醒转发器（ADR-013：BackgroundTaskManager → [`Agent::process_wake`]）。
///
/// 用 `Weak<Agent>` 打破循环引用（Agent → AgentLoop → ToolRegistry →
/// BackgroundTaskManager → TaskWaker → Agent）；Agent 已销毁时唤醒静默丢弃。
/// `wake` 内部 spawn 独立任务执行唤醒轮，不阻塞任务完成收尾。
///
/// ADR-031/032：唤醒轮流式化——映射器与送达目标由宿主（server）注入
/// （`mapper` 复用主会话的 `map_chunk_to_event`；`deliver` 为统一事件通道），
/// 转发骨架与用户轮 / 子代理共用 [`spawn_stream_forwarder`]（建通道即消费，
/// 死锁形态从结构上不可能再现）。
pub struct AgentWakeForwarder {
    agent: std::sync::Weak<Agent>,
    /// 流式事件映射（chunk → 事件 JSON；与主会话共用实现）。
    mapper: StreamEventMapper,
    /// 事件送达目标（统一事件通道）。
    deliver: Arc<dyn StreamEventDeliver>,
}

impl AgentWakeForwarder {
    /// 创建转发器（引用持有方必须与 `agent` 同一 Arc）。
    pub fn new(
        agent: &Arc<Agent>,
        mapper: StreamEventMapper,
        deliver: Arc<dyn StreamEventDeliver>,
    ) -> Self {
        Self {
            agent: Arc::downgrade(agent),
            mapper,
            deliver,
        }
    }
}

#[async_trait::async_trait]
impl TaskWaker for AgentWakeForwarder {
    async fn wake(&self, session_id: &str) {
        let Some(agent) = self.agent.upgrade() else {
            tracing::debug!("唤醒被丢弃：Agent 已销毁");
            return;
        };
        // ADR-035 §4：唤醒**幂等**（不是入队）——`try_lock` 拿不到即表示该会话
        // 已有 loop 在跑，由其轮边界续跑判定消化新通知，不再另起一轮。
        // 实测（0.4.7 之前）：N 条通知各自 spawn 一个任务排队，依次重读整段
        // 历史、反复汇报（9 轮风暴）；幂等入口把「N 条通知 → 1 个 loop」。
        let Some(guard) = agent.turn_try_lock(session_id).await else {
            tracing::debug!(
                session = %session_id,
                "唤醒跳过：该会话已有 loop 在跑（轮边界续跑判定会消化新通知）"
            );
            return;
        };
        // 没有**待交付的通知** → 不启动（避免空转一轮）。
        //
        // 判据是 `has_pending_notice()`（`session_meta.notice_cursor` 之后是否还有
        // 通知类消息），不是 `has_unconsumed()`：后者把本轮自己写的 assistant / tool
        // 也算「有未读」，于是每次轮末都放行一次唤醒 → 空转轮（41 : 20 的来源）。
        // 通知水位是持久列，重启后仍有效，故重建 / 首次唤醒不会误判。
        if let Some(ws) = agent.working_set(session_id).await {
            if !ws.has_pending_notice().await {
                tracing::debug!(
                    session = %session_id,
                    "唤醒跳过：无待交付通知"
                );
                return;
            }
        }
        // **保险丝**（两条自动链共用）：连续自动轮达上限 → 不再起轮。
        // 通知不会因此丢失：它留在库里，用户下一条消息会随历史把它带进来。
        if !agent.allow_auto_turn(session_id).await {
            tracing::debug!(session = %session_id, "唤醒跳过：自动轮保险丝已熔断");
            return;
        }
        let mapper = self.mapper.clone();
        let deliver = self.deliver.clone();
        let session_id = session_id.to_string();
        tokio::spawn(async move {
            // 持锁跨越整个唤醒轮：与 loop 收尾判定同一临界区（无丢通知窗口）
            let turn_guard = guard;
            // 统一转发器：通道在唤醒轮**开始前**创建并立即开始消费——
            // 唤醒轮期间事件实时流出（此前先 await 整个唤醒轮再取 rx：
            // 输出积压到轮结束才转发，超过通道缓冲还会死锁——1151680）。
            let (sender, forward_handle) =
                spawn_stream_forwarder(session_id.clone(), mapper, deliver);
            // 轮结束（sender 全部释放）→ 消费任务收尾：等待句柄确保
            // 尾部事件已送达（唤醒轮输出不丢最后一块）。
            let outcome = agent
                .process_wake_locked(&session_id, sender, TurnKind::Notice)
                .await;
            // 唤醒轮里模型同样可能请求压缩续跑：flush 必须在**放锁之后**
            // （锁内唤醒会被 `turn_try_lock` 丢弃；ADR-053 实测）。
            let stop = outcome.stops_auto_chain();
            drop(turn_guard);
            agent
                .flush_continuation_unless_cancelled(&session_id, stop)
                .await;
            // 轮外补偿：唤醒轮自身跑动期间落库的通知，靠这一发补上。
            agent.wake_for_pending_notice(&session_id, stop).await;
            let _ = forward_handle.await;
        });
    }

    /// 续跑唤醒（上下文压缩后继续原任务）。
    ///
    /// 与 [`Self::wake`] 同一条路径，**只去掉「无未消费新消息就跳过」那道过滤**：
    /// 压缩点由系统自己写入并立刻标记已消费（`reshape_after_compression`），
    /// 用「有新消息」当判据会把它永远挡在门外。幂等性仍由 `turn_try_lock` 保证。
    async fn wake_for_continuation(&self, session_id: &str) {
        let Some(agent) = self.agent.upgrade() else {
            tracing::debug!("续跑唤醒被丢弃：Agent 已销毁");
            return;
        };
        let Some(guard) = agent.turn_try_lock(session_id).await else {
            tracing::debug!(
                session = %session_id,
                "续跑唤醒跳过：该会话已有 loop 在跑（它的轮边界会续上）"
            );
            return;
        };
        // 同一条保险丝：续跑链此前完全没有闸门（`handle_compression_request` 里的旧
        // 保险丝已挪到这里），有 active goal 时模型每轮请求压缩就能无限续跑。
        if !agent.allow_auto_turn(session_id).await {
            tracing::debug!(session = %session_id, "续跑唤醒跳过：自动轮保险丝已熔断");
            return;
        }
        let mapper = self.mapper.clone();
        let deliver = self.deliver.clone();
        let session_id = session_id.to_string();
        tokio::spawn(async move {
            let turn_guard = guard;
            let (sender, forward_handle) =
                spawn_stream_forwarder(session_id.clone(), mapper, deliver);
            let outcome = agent
                .process_wake_locked(&session_id, sender, TurnKind::Continuation)
                .await;
            // 续跑轮自身也可能再次请求压缩 → 同样只在放锁后 flush
            let stop = outcome.stops_auto_chain();
            drop(turn_guard);
            agent
                .flush_continuation_unless_cancelled(&session_id, stop)
                .await;
            // 轮外补偿：续跑轮期间落库的通知同样需要补一发。
            agent.wake_for_pending_notice(&session_id, stop).await;
            let _ = forward_handle.await;
        });
    }
}

/// TaskWaker → CommandWaker 适配器（后台命令唤醒复用委托层唤醒器）。
struct CommandWakeAdapter(Arc<dyn TaskWaker>);

#[async_trait::async_trait]
impl crate::executor::CommandWaker for CommandWakeAdapter {
    async fn wake(&self, session_id: &str) {
        self.0.wake(session_id).await;
    }
}

/// 唤醒轮：剥离历史中**最后一条** assistant 消息的 `reasoning_content`（ADR-066）。
///
/// # 为什么只在这里做
///
/// 天演把 `reasoning_content` 回传（`model-provider-notes`：provider 续写需要它），
/// **用户轮**依赖这份连续性，不能动。但唤醒轮**不是续写**——它是「收到后台通知后
/// 新起一轮处理」。输入尾部形如 assistant(reasoning + 正文) + system(唤醒提示)，
/// 模型很容易把这一整段当成未完成的文本继续写下去。
///
/// # 实测症状（2026-12-10，session-18efd616f0c09938 seq=320）
///
/// 唤醒轮产出的那条 assistant 消息里出现了：上一轮的 reasoning（"两个都在跑。等通知…"）、
/// 上一轮的正文，以及下一条消息的角色标记 + 通知全文。Markdown 吞掉单换行后两者粘连，
/// 用户看到的就是"渲染错乱"。全库统计：assistant 正文引用后台通知是常态（56 条 / 10 个
/// 会话），但带角色标记前缀的只有 1 例——模型偶发的续写/标记泄漏，不是确定性的文本拼接。
///
/// # Returns
/// 是否真的剥掉了内容（供日志与测试断言）。
fn strip_last_assistant_reasoning(messages: &mut [Message]) -> bool {
    for msg in messages.iter_mut().rev() {
        if msg.role == MessageRole::Assistant {
            return msg.reasoning_content.take().is_some();
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    /// 唤醒轮剥离上一轮 reasoning（ADR-066）：只清最后一条 assistant，更早的与唤醒
    /// 提示都不受影响；幂等（已剥过返回 `false`）。
    #[test]
    fn strip_last_assistant_reasoning_only_touches_last_assistant() {
        let mut older = Message::system("更早的正文");
        older.role = MessageRole::Assistant;
        older.reasoning_content = Some("更早的思考".to_string());

        let mut last = Message::system("上一轮正文");
        last.role = MessageRole::Assistant;
        last.reasoning_content = Some("两个都在跑。等通知。".to_string());

        let mut messages = vec![older, last, Message::system("[后台命令完成] cmd_104")];

        assert!(
            strip_last_assistant_reasoning(&mut messages),
            "应剥掉最后一条 assistant 的 reasoning"
        );
        assert_eq!(
            messages[1].reasoning_content, None,
            "最后一条 assistant 的 reasoning 必须清空（否则模型续写重放）"
        );
        assert_eq!(
            messages[0].reasoning_content.as_deref(),
            Some("更早的思考"),
            "更早的 assistant 不受影响（只动最后一条）"
        );
        assert_eq!(
            messages[2].content, "[后台命令完成] cmd_104",
            "唤醒提示不得被改动"
        );
        assert!(
            !strip_last_assistant_reasoning(&mut messages),
            "已剥过再调应返回 false（幂等）"
        );
    }

    /// 没有 assistant 时不动任何东西（唤醒轮首轮 / 纯通知场景）。
    #[test]
    fn strip_last_assistant_reasoning_is_noop_without_assistant() {
        let mut messages = vec![Message::system("前缀"), Message::user("问题")];
        assert!(!strip_last_assistant_reasoning(&mut messages));
        assert_eq!(messages[0].content, "前缀");
        assert_eq!(messages[1].content, "问题");
    }

    use crate::agent::session_state::SessionState;
    use crate::common::error::TianyanError;
    use crate::common::types::{InjectableContext, MessageRole};
    use crate::context::assembler::ContextAssembler;

    // ── 编排路径集成测试（MockChatService + 真实 ContextPipeline/ToolRegistry）──

    use crate::agent::r#loop::AgentLoopConfig;
    use crate::agent::tool_registry::ToolRegistry;
    use crate::agent::AgentCoordinator;
    use crate::common::types::{FunctionCall, ToolCall, ToolCallType};
    use crate::context::compression::{CompressionConfig, ContextCompressor};
    use crate::context::retrieval::DualLayerRetriever;
    use crate::context::ContextPipeline;
    use crate::db::Database;
    use crate::executor::SecurityPolicy;
    use crate::model::types::{ChatChoice, ChatCompletionResponse};
    use crate::model::MockChatService;
    use crate::observability::usage_log::UsageLog;
    use crate::session::{Session, SessionManager};
    use crate::test_utils::MockVfs;
    use crate::vfs::VirtualFileSystem;
    use async_trait::async_trait;
    use tokio::sync::Mutex as TokioMutex;

    struct MockSessionManager;
    #[async_trait]
    impl SessionManager for MockSessionManager {
        // ADR-039：破坏性写不在 trait 上（写路径唯一入口 = 会话工作集）
        async fn create_session(&self, _id: &str, _message: Message) -> Result<Session> {
            Ok(Session::new(_id))
        }
        async fn get_session(&self, _id: &str) -> Result<Option<Session>> {
            Ok(None)
        }
        async fn list_sessions(&self) -> Result<Vec<Session>> {
            Ok(vec![])
        }
    }

    fn response_with(assistant: Message) -> ChatCompletionResponse {
        ChatCompletionResponse {
            id: "resp-1".to_string(),
            object: "chat.completion".to_string(),
            created: 0,
            model: "test".to_string(),
            choices: vec![ChatChoice {
                index: 0,
                message: assistant,
                finish_reason: Some("stop".to_string()),
            }],
            usage: TokenUsage::default(),
        }
    }

    /// 流式完成 chunk（ADR-031：唤醒轮流式化后 mock 走 chat_completion_stream）。
    fn stream_chunk_finish(content: &str) -> crate::model::types::ChatCompletionChunk {
        use crate::model::types::{ChunkChoice, DeltaContent};
        crate::model::types::ChatCompletionChunk {
            id: "chunk-f".to_string(),
            object: "chat.completion.chunk".to_string(),
            created: 0,
            model: "test".to_string(),
            choices: vec![ChunkChoice {
                index: 0,
                delta: DeltaContent {
                    role: None,
                    content: Some(content.to_string()),
                    reasoning_content: None,
                    tool_calls: None,
                },
                finish_reason: Some("stop".to_string()),
            }],
            usage: Some(TokenUsage::default()),
        }
    }

    /// 仅思考的流式完成 chunk（reasoning-only：有思考无正文——思考模型
    /// "想完没说话"的真实形态，如唤醒轮输出 " 10 秒后见。"）。
    fn stream_chunk_reasoning_only(reasoning: &str) -> crate::model::types::ChatCompletionChunk {
        use crate::model::types::{ChunkChoice, DeltaContent};
        crate::model::types::ChatCompletionChunk {
            id: "chunk-r".to_string(),
            object: "chat.completion.chunk".to_string(),
            created: 0,
            model: "test".to_string(),
            choices: vec![ChunkChoice {
                index: 0,
                delta: DeltaContent {
                    role: None,
                    content: None,
                    reasoning_content: Some(reasoning.to_string()),
                    tool_calls: None,
                },
                finish_reason: Some("stop".to_string()),
            }],
            usage: Some(TokenUsage::default()),
        }
    }

    /// 流式 mock：固定 chunk 序列（每次调用重放）。
    fn stream_mock(chunks: Vec<crate::model::types::ChatCompletionChunk>) -> MockChatService {
        let mut mock = MockChatService::new();
        mock.expect_chat_completion_stream().returning(move |_| {
            let (tx, rx) = tokio::sync::mpsc::channel(16);
            let chunks = chunks.clone();
            tokio::spawn(async move {
                for chunk in chunks {
                    tx.send(Ok(chunk)).await.ok();
                }
            });
            Ok(rx)
        });
        mock
    }

    fn ask_user_msg(question: &str) -> Message {
        Message::assistant_with_tools(
            "",
            vec![ToolCall {
                id: "call_ask".to_string(),
                call_type: ToolCallType::Function,
                function: FunctionCall {
                    name: "ask_user".to_string(),
                    // 单一形态：questions 数组（单个问题也放进数组）
                    arguments: format!(r#"{{"questions":[{{"question": "{}"}}]}}"#, question),
                },
            }],
        )
    }

    fn make_agent(mock: MockChatService) -> Agent {
        make_agent_full(
            mock,
            MockChatService::new(),
            CompressionConfig::default(),
            None,
        )
    }

    /// 构造带可配置压缩窗口的 Agent（压缩测试专用）。
    #[allow(clippy::too_many_arguments)]
    fn make_agent_full(
        mock: MockChatService,
        compression_mock: MockChatService,
        compression_config: CompressionConfig,
        usage_log: Option<Arc<UsageLog>>,
    ) -> Agent {
        let vfs = Arc::new(MockVfs::new());
        let retriever = Arc::new(DualLayerRetriever::new(
            vfs.clone() as Arc<dyn VirtualFileSystem>
        ));
        let compressor = Arc::new(TokioMutex::new(ContextCompressor::new(
            Arc::new(compression_mock),
            compression_config,
        )));
        let context_pipeline = ContextPipeline::new(
            vfs.clone() as Arc<dyn VirtualFileSystem>,
            retriever,
            compressor,
            10,
            5,
        );
        let agent_loop = AgentLoop::new(
            Arc::new(mock),
            ToolRegistry::new(SecurityPolicy::default()),
            Arc::new(MockSessionManager),
            AgentLoopConfig { max_turns: 5 },
        );
        let agent_loop = match usage_log {
            Some(log) => agent_loop.with_usage_log(log),
            None => agent_loop,
        };
        Agent::new(
            "test-model".to_string(),
            Arc::new(context_pipeline),
            AgentMetrics::new(),
            agent_loop,
            Arc::new(MockSessionManager),
            None,
            None,
            WorkingSetRegistry::new(None),
        )
    }

    #[tokio::test]
    async fn test_process_message_ask_user_unconfigured_returns_error() {
        // 回归保护：process_message 编排路径（共享骨架 + 快照/压缩/技能学习 extras）。
        // ask_user 是普通工具：未装配用户问题服务时返回工具失败结果（错误响应）。
        let mut mock = MockChatService::new();
        mock.expect_chat_completion().times(2).returning(|req| {
            // 第一轮：ask_user 调用（服务未装配 → 工具失败结果）；
            // 第二轮：模型看到失败结果后给出最终回答
            let has_tool_result = req.messages.iter().any(|m| m.role == MessageRole::Tool);
            if has_tool_result {
                Ok(response_with(Message::assistant(
                    "无法追问，基于现有信息继续",
                )))
            } else {
                Ok(response_with(ask_user_msg("测试问题")))
            }
        });
        let agent = make_agent(mock);

        let resp = agent
            .process_message("session-1", &Message::user("帮我处理"), None, None, None)
            .await
            .unwrap();

        assert_eq!(resp.content, "无法追问，基于现有信息继续");
    }

    #[tokio::test]
    async fn test_assemble_context_injects_session_hint() {
        // 回归保护：组装上下文必须包含会话定位信息（session_id + vfs 检索路径），
        // 使 LLM 在早期对话被压缩后仍能向上检索原始记录（resume 不丢意图的最后一环）。
        let mock = MockChatService::new();
        let agent = make_agent(mock);

        let state = agent.load_and_build_state("session-abc").await.unwrap();
        let query_msg = Message::user("你好");
        // 用户消息经 persist_user_message 单一创建点写入 state（组装不再注入）
        agent
            .persist_user_message("session-abc", &state, &query_msg)
            .await;
        let messages = agent.assemble_context(&state, "你好").await;

        let hint = messages
            .iter()
            .find(|m| m.role == MessageRole::System && m.content.contains("会话定位"));
        assert!(hint.is_some(), "上下文应包含会话定位提示");
        let hint = hint.unwrap();
        assert!(
            hint.content.contains("session-abc"),
            "提示应包含当前会话 ID"
        );
        assert!(
            hint.content.contains("tianyan://session/session-abc"),
            "提示应包含可检索的会话 URI"
        );
        // 提示应位于 system 前缀之后、历史/当前输入之前
        let hint_idx = messages
            .iter()
            .position(|m| m.content == hint.content)
            .unwrap();
        assert!(
            messages[hint_idx + 1..]
                .iter()
                .any(|m| m.role == MessageRole::User),
            "会话定位提示之后应有历史或当前输入"
        );
        assert!(
            messages[..hint_idx]
                .iter()
                .all(|m| m.role == MessageRole::System),
            "会话定位提示之前只应有 system 前缀（soul/rules）"
        );
    }

    /// P0：待办清单**每轮注入上下文**（治「做着做着就忘了」）。
    ///
    /// 判别力：注入位置若进了系统前缀段，prompt 缓存每轮失效；若排到当前用户
    /// 消息之后，模型读到的是上一轮的旧清单（等于没注入）。两条都用索引断言。
    #[tokio::test]
    async fn test_assemble_context_injects_todos_before_current_user_message() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(crate::todos::TodoStore::new(dir.path()));
        // 与本会话绑定的一批待办：1 完成 / 1 进行中 / 1 待开始
        store
            .replace_many(
                "session-todo",
                vec![
                    crate::todos::TodoDraft {
                        title: "已完成的事".to_string(),
                        description: None,
                        status: Some(crate::todos::TodoStatus::Completed),
                        priority: None,
                        goal_id: None,
                        parent_id: None,
                    },
                    crate::todos::TodoDraft {
                        title: "正在做的事".to_string(),
                        description: Some("描述会附在标题后".to_string()),
                        status: Some(crate::todos::TodoStatus::InProgress),
                        priority: None,
                        goal_id: None,
                        parent_id: None,
                    },
                    crate::todos::TodoDraft {
                        title: "还没做的事".to_string(),
                        description: None,
                        status: None,
                        priority: None,
                        goal_id: None,
                        parent_id: None,
                    },
                ],
            )
            .await
            .unwrap();

        let agent = make_agent(MockChatService::new()).with_todo_store(store);
        let state = agent
            .load_and_build_state("session-todo")
            .await
            .expect("会话状态加载成功");
        // 一轮历史 + 当前用户输入（persist_user_message 是用户消息单一创建点）
        state.write().await.add_user_message("上一轮问题");
        agent
            .persist_user_message("session-todo", &state, &Message::user("当前轮问题"))
            .await;

        let messages = agent.assemble_context(&state, "当前轮问题").await;
        let todos_idx = messages
            .iter()
            .position(|m| m.content.starts_with("## 当前待办"))
            .expect("待办段必须注入上下文");
        let todos = messages[todos_idx].content.clone();
        assert!(todos.contains("- [ ] 还没做的事"), "{todos}");
        assert!(
            todos.contains("- [•] 正在做的事 —— 描述会附在标题后"),
            "{todos}"
        );
        assert!(todos.contains("- [x] 已完成的事"), "{todos}");
        assert!(
            // 标题带「系统注入」标注：这段是**数据**，不是让模型照抄的回答格式
            // （实测模型把它当模板，在回复正文里罗列待办 —— 面板不更新）
            todos.contains("（系统注入 · 3 项，进行中 1）"),
            "头部须给出总数与进行中数：{todos}"
        );

        // ① 位置：最后一条 user 消息之前
        let last_user_idx = messages
            .iter()
            .rposition(|m| m.role == MessageRole::User)
            .expect("链上必有 user 消息");
        assert_eq!(
            todos_idx,
            last_user_idx - 1,
            "待办段必须紧贴当前用户消息之前：{messages:?}"
        );
        // ② 不在系统前缀段内（前缀 = 开头的连续 system 消息）
        let prefix_len = messages
            .iter()
            .position(|m| m.role != MessageRole::System)
            .unwrap_or(messages.len());
        assert!(
            todos_idx >= prefix_len,
            "待办段不得进入系统前缀段（prefix_len={prefix_len}, todos_idx={todos_idx}）"
        );
    }

    /// 假上下文端口：`load_turn_memories` 返回固定条目，其余方法走「无前缀、不压缩」。
    ///
    /// 存在的理由只有一个：把「尾部段是否被组装进上下文、插在哪」变成可判定的断言。
    /// 真实检索策略由 `policy-context` 的用例覆盖。
    struct TurnMemoryStub {
        items: Vec<crate::context::TurnMemory>,
    }

    #[async_trait]
    impl ContextPort for TurnMemoryStub {
        async fn load_injectable(
            &self,
            _query: &str,
            _working_directory: &WorkingDirectory,
        ) -> Result<InjectableContext> {
            Ok(InjectableContext::new())
        }

        async fn compress_for_session(
            &self,
            _messages: &[Message],
            _session_id: &str,
            _recent_input_tokens: usize,
            _force: bool,
            _existing_summary: Option<&str>,
            _handoff: Option<&str>,
        ) -> Option<StructuredMessage> {
            None
        }

        fn extract_marker_summary(&self, _marker: &StructuredMessage) -> Option<String> {
            None
        }

        async fn compression_budget(
            &self,
            _used_tokens: usize,
        ) -> Option<crate::context::CompressionBudget> {
            None
        }

        async fn load_turn_memories(
            &self,
            query: &str,
            limit: usize,
            _working_directory: &WorkingDirectory,
        ) -> Result<Vec<crate::context::TurnMemory>> {
            // 空 query 与零上限的真实语义也在这里复刻：唤醒轮不该检索。
            if query.trim().is_empty() || limit == 0 {
                return Ok(Vec::new());
            }
            Ok(self.items.iter().take(limit).cloned().collect())
        }
    }

    /// 尾部「相关记忆」段必须插在最后一条 user 消息之前，且不进系统前缀（ADR-062 §2.5）。
    ///
    /// 这条位置约束是闭环的物理前提：进了前缀就整段会话冻结，写进去的记忆要等压缩点
    /// 才可见；放在尾部则下一轮即可见。
    #[tokio::test]
    async fn test_assemble_context_injects_turn_memories_before_current_user_message() {
        let mut agent = make_agent(MockChatService::new());
        agent.context_pipeline = Arc::new(TurnMemoryStub {
            items: vec![
                crate::context::TurnMemory {
                    uri: crate::common::types::TianyanUri::parse("tianyan://memory/facts/a")
                        .unwrap(),
                    content: "用户要求中文全称优先".to_string(),
                },
                crate::context::TurnMemory {
                    uri: crate::common::types::TianyanUri::parse("tianyan://user/preferences/b")
                        .unwrap(),
                    content: "打包偏好：小改动攒批再构建".to_string(),
                },
            ],
        });
        let state = agent
            .load_and_build_state("session-turn-mem")
            .await
            .expect("会话状态加载成功");
        state.write().await.add_user_message("上一轮问题");
        agent
            .persist_user_message("session-turn-mem", &state, &Message::user("当前轮问题"))
            .await;

        let messages = agent.assemble_context(&state, "当前轮问题").await;
        let idx = messages
            .iter()
            .position(|m| m.content.starts_with("## 相关记忆"))
            .expect("尾部记忆段必须注入上下文");
        let section = messages[idx].content.clone();
        assert!(section.contains("用户要求中文全称优先"), "{section}");
        assert!(section.contains("打包偏好：小改动攒批再构建"), "{section}");

        let last_user_idx = messages
            .iter()
            .rposition(|m| m.role == MessageRole::User)
            .expect("链上必有 user 消息");
        assert_eq!(
            idx,
            last_user_idx - 1,
            "记忆段必须紧贴当前用户消息之前：{messages:?}"
        );
        let prefix_len = messages
            .iter()
            .position(|m| m.role != MessageRole::System)
            .unwrap_or(messages.len());
        assert!(
            idx >= prefix_len,
            "记忆段不得进入系统前缀段（prefix_len={prefix_len}, idx={idx}）"
        );
    }

    /// 检索空结果时不注入空标题（不占 token、不留噪声）。
    #[tokio::test]
    async fn test_assemble_context_skips_empty_turn_memories() {
        let mut agent = make_agent(MockChatService::new());
        agent.context_pipeline = Arc::new(TurnMemoryStub { items: vec![] });
        let state = agent
            .load_and_build_state("session-turn-empty")
            .await
            .expect("会话状态加载成功");
        agent
            .persist_user_message("session-turn-empty", &state, &Message::user("当前轮问题"))
            .await;

        let messages = agent.assemble_context(&state, "当前轮问题").await;
        assert!(
            !messages
                .iter()
                .any(|m| m.content.starts_with("## 相关记忆")),
            "无命中时不得注入空标题：{messages:?}"
        );
    }

    /// P0 反向断言：`todo_store = None` 与「store 里没有本会话待办」都**不插入
    /// 任何消息**（消息条数与未装配时一致，不占 token）。
    #[tokio::test]
    async fn test_assemble_context_without_todos_inserts_nothing() {
        let mock = MockChatService::new();
        let agent = make_agent(mock);
        let state = agent
            .load_and_build_state("session-empty")
            .await
            .expect("会话状态加载成功");
        agent
            .persist_user_message("session-empty", &state, &Message::user("你好"))
            .await;
        let baseline = agent.assemble_context(&state, "你好").await;
        assert!(
            !baseline.iter().any(|m| m.content.contains("当前待办")),
            "未装配 store 时不得注入待办段"
        );

        // store 装配了但清单为空 → 与未装配逐条一致
        let dir = tempfile::tempdir().unwrap();
        let empty_store = Arc::new(crate::todos::TodoStore::new(dir.path()));
        let agent_with_store = make_agent(MockChatService::new()).with_todo_store(empty_store);
        let state2 = agent_with_store
            .load_and_build_state("session-empty")
            .await
            .expect("会话状态加载成功");
        agent_with_store
            .persist_user_message("session-empty", &state2, &Message::user("你好"))
            .await;
        let with_store = agent_with_store.assemble_context(&state2, "你好").await;
        assert_eq!(
            with_store.len(),
            baseline.len(),
            "空清单不得插入消息：{with_store:?} vs {baseline:?}"
        );
        assert!(!with_store.iter().any(|m| m.content.contains("当前待办")));
    }

    #[tokio::test]
    async fn test_persist_user_message_single_creation_point() {
        // 回归保护：用户消息单一创建点——persist_user_message 返回的消息
        // 必须与写入 state 的是同一份（id 一致），assemble_context 不再
        // 重建第二份（此前状态与库中消息链 id 分叉，assistant 的 parent
        // 指向库中不存在的消息）。
        let mock = MockChatService::new();
        // ADR-039：写路径唯一入口 = 工作集 → 装配真实 store（替代 mock 直写）
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = crate::session::store::SessionStore::new(db).unwrap();
        store
            .create(
                "session-1",
                &crate::session::types::SessionHeader::default(),
            )
            .await
            .unwrap();
        let agent = make_agent_with_working_sets(
            store,
            mock,
            MockChatService::new(),
            CompressionConfig::default(),
        );

        let state = agent.load_and_build_state("session-1").await.unwrap();
        let query_msg = Message::user("你好");
        let persisted = agent
            .persist_user_message("session-1", &state, &query_msg)
            .await
            .expect("入库应成功");

        let state_last = state.read().await.structured_messages.last().cloned();
        assert_eq!(
            state_last.as_ref().map(|m| m.id.as_str()),
            Some(persisted.id.as_str()),
            "state 中的用户消息应与入库消息同一份（id 一致）"
        );
        // 组装上下文只含一份用户消息（不重复注入）
        let messages = agent.assemble_context(&state, "你好").await;
        let user_count = messages
            .iter()
            .filter(|m| m.role == MessageRole::User && m.content == "你好")
            .count();
        assert_eq!(user_count, 1, "组装上下文应恰好包含一份用户消息");
    }
    #[test]
    fn test_clarification_answer_injected_once() {
        // 回归保护：澄清回答链路中，用户对追问的回答
        // 只注入内存状态一次（单一创建点语义），组装结果不得出现重复回答。
        let mut state = SessionState::new("session-1");
        state.add_user_message("原始问题");
        state.push_message(ContextAssembler::message_to_structured(
            &Message::assistant("为了继续，需要确认：是否允许执行操作？"),
            "session-1",
            None,
            None,
        ));
        // 追问回答的注入（每次调用仅一次）
        state.add_user_message("允许");

        let messages =
            ContextAssembler::assemble(&state.structured_messages, &InjectableContext::default());

        let answer_count = messages
            .iter()
            .filter(|m| m.role == MessageRole::User && m.content.contains("允许"))
            .count();
        assert_eq!(answer_count, 1, "用户回答在组装上下文中只能出现一次");
    }

    #[tokio::test]
    async fn test_compression_refreshes_injectable() {
        // 回归保护：压缩（会话转换点）成功后必须清空 injectable_context
        // （下一轮 prepare_context 重新加载，learned rules 最新化）。
        let mut compress_mock = MockChatService::new();
        compress_mock
            .expect_chat_completion()
            .returning(|_| Ok(response_with(Message::assistant("这是压缩摘要"))));
        let agent = make_agent_full(
            MockChatService::new(),
            compress_mock,
            CompressionConfig {
                context_window: 2000,
                compression_threshold: 1.0,
                ..CompressionConfig::default()
            },
            None,
        );

        let state = agent.load_and_build_state("session-1").await.unwrap();
        // 预置已加载的注入上下文（模拟会话早期已加载 soul/rules/memories）
        state.write().await.injectable_context = InjectableContext {
            soul: "已加载的 soul".to_string(),
            rules_and_experiences: vec!["旧规则".to_string()],
            ..Default::default()
        };
        // 添加 ≥6 条大消息，并携带真实 usage（窗口 2000 × 阈值 1.0 → 触发线 2000）
        let big = "字".repeat(12_000);
        for _ in 0..7 {
            let mut sm = ContextAssembler::message_to_structured(
                &Message::user(big.clone()),
                "session-1",
                None,
                None,
            );
            sm.tokens.input = 3_000;
            state.write().await.push_message(sm);
        }

        let summary = agent
            .maybe_compress_and_persist(&state, "session-1", false, None)
            .await;
        assert!(summary.is_some(), "token 超阈值且消息数足够时应发生压缩");
        assert!(
            state.read().await.injectable_context.soul.is_empty(),
            "压缩后注入上下文缓存应清空（下一轮重新加载 learned rules）"
        );
    }

    #[tokio::test]
    async fn test_process_wake_triggers_compression_check() {
        // C1 回归：唤醒轮同样执行轮末压缩检查——高负载区间若主要由唤醒轮
        // 推进（等子代理报告/后台通知），此前无检查使上下文持续增长而压缩
        // 被无限推迟（实测：60.8%→81.7% 区间零压缩）。修复后唤醒轮结束即
        // 检查：超阈值场景应落库压缩点。
        // ADR-039：写路径唯一入口 = 工作集 → 真实 store 装配（替代内存 mock 直写）
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = crate::session::store::SessionStore::new(db).unwrap();
        store
            .create(
                "session-1",
                &crate::session::types::SessionHeader::default(),
            )
            .await
            .unwrap();
        // 7 条超阈值消息（窗口 2000 × 阈值 1.0 → 触发线 2000；实测值 3000）
        for _ in 0..7 {
            let mut sm = ContextAssembler::message_to_structured(
                &Message::user("历史消息"),
                "session-1",
                None,
                None,
            );
            sm.tokens.input = 3_000;
            store.append_message("session-1", &sm).await.unwrap();
        }

        let mut compress_mock = MockChatService::new();
        compress_mock
            .expect_chat_completion()
            .returning(|_| Ok(response_with(Message::assistant("唤醒轮压缩摘要"))));
        let agent = make_agent_with_working_sets(
            store.clone(),
            stream_mock(vec![stream_chunk_finish("已汇总")]),
            compress_mock,
            CompressionConfig {
                context_window: 2000,
                compression_threshold: 1.0,
                ..CompressionConfig::default()
            },
        );

        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
        agent
            .process_wake("session-1", StreamEventSender::new(tx), TurnKind::Notice)
            .await;
        let _ = drain.await;

        let (_header, saved) = store.load("session-1").await.unwrap().expect("会话应存在");
        let markers = saved.iter().filter(|m| m.compression_marker).count();
        assert_eq!(markers, 1, "唤醒轮结束应执行压缩检查并落库压缩点");
        let marker = saved.iter().find(|m| m.compression_marker).unwrap();
        let text = marker
            .parts
            .iter()
            .find_map(|p| match p {
                crate::common::types::Part::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default();
        assert!(
            text.contains("唤醒轮压缩摘要"),
            "压缩点内容应来自压缩调用: {text}"
        );
    }

    /// 复刻 `AgentWakeForwarder` 的过滤语义：**拿不到会话锁 = 已有 loop 在跑 → 丢弃**。
    ///
    /// 这是下面两个续跑回归测试的判别力来源：只有「flush 发生在
    /// `drop(turn_guard)` 之后」才能计到数，锁内唤醒一律计 0（与真实实现同构，
    /// 所以修复前的代码会让它们变红）。
    struct TurnLockAwareWaker {
        agent: std::sync::Weak<Agent>,
        hits: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait]
    impl TaskWaker for TurnLockAwareWaker {
        async fn wake(&self, _session_id: &str) {}

        async fn wake_for_continuation(&self, session_id: &str) {
            let Some(agent) = self.agent.upgrade() else {
                return;
            };
            if agent.turn_try_lock(session_id).await.is_some() {
                self.hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }

    /// 构造「真实会话存储 + 锁感知唤醒器」的 Agent。
    ///
    /// 返回的 `TempDir` 必须由调用方持有（临时落盘目录，drop 即清理）。
    async fn make_continuation_agent() -> (
        Arc<Agent>,
        Arc<std::sync::atomic::AtomicUsize>,
        tempfile::TempDir,
    ) {
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = crate::session::store::SessionStore::new(db).unwrap();
        store
            .create(
                "session-1",
                &crate::session::types::SessionHeader::default(),
            )
            .await
            .unwrap();
        // ≥ MIN_MESSAGES_BEFORE_COMPRESSION(6) 条：强制压缩的前提
        for _ in 0..7 {
            let sm = ContextAssembler::message_to_structured(
                &Message::user("历史消息"),
                "session-1",
                None,
                None,
            );
            store.append_message("session-1", &sm).await.unwrap();
        }

        let mut compress_mock = MockChatService::new();
        compress_mock
            .expect_chat_completion()
            .returning(|_| Ok(response_with(Message::assistant("压缩摘要"))));
        let mut turn_mock = MockChatService::new();
        turn_mock
            .expect_chat_completion()
            .returning(|_| Ok(response_with(Message::assistant("本轮完成"))));

        let dir = tempfile::tempdir().unwrap();
        let agent = make_agent_with_working_sets(
            store,
            turn_mock,
            compress_mock,
            CompressionConfig {
                context_window: 2000,
                compression_threshold: 1.0,
                ..CompressionConfig::default()
            },
        );
        let agent = Arc::new(agent);
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        agent
            .register_task_waker(Arc::new(TurnLockAwareWaker {
                agent: Arc::downgrade(&agent),
                hits: hits.clone(),
            }))
            .await;
        (agent, hits, dir)
    }

    #[tokio::test]
    async fn test_compression_continuation_flushes_after_turn_lock_released() {
        // ADR-053 实测 bug 回归：压缩后的续跑唤醒原先在**轮内**发起，而那一轮
        // 正持有会话锁 → `wake_for_continuation` 的 `turn_try_lock` 必然失败、
        // 被当成「已有 loop 在跑」静默丢弃（debug 级日志，info 级不可见）。
        //
        // 实测症状（隔离实例、真实 LLM）：`compress_context` 返回 `scheduled`、
        // 压缩点已写入会话，之后 240 秒没有新轮 —— 上下腾出来了，任务却停了。
        // 修复：轮内只**登记**意图，会话锁释放后由轮边界 flush。
        let (agent, hits, _dir) = make_continuation_agent().await;
        // 模拟「模型已在本轮调用 compress_context」
        agent
            .agent_loop
            .tool_registry()
            .context()
            .compression_requests
            .request("session-1", Some("接着把活干完".to_string()));

        agent
            .process_message("session-1", &Message::user("继续"), None, None, None)
            .await
            .unwrap();

        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "压缩后续跑必须在会话锁释放后生效（锁内唤醒会被丢弃 → 任务永久停摆）"
        );
        assert!(
            !agent
                .pending_continuation
                .lock()
                .await
                .contains("session-1"),
            "flush 后意图应清空，避免下一轮重复唤醒"
        );
    }

    #[tokio::test]
    async fn test_compression_continuation_needs_no_goal() {
        // 用户口径（2026-11 变更）：**模型主动调 compress_context 就续跑**，
        // 不看会话有没有 goal —— 它压缩本身就是要继续干的表达。实测事故：
        // 模型写好 handoff 压缩完，系统因为「没有 active goal」直接不续，
        // 任务凭空停住（日志 `压缩完成，但没有 active goal → 不自动续跑`）。
        // 自动压缩（轮末兜底）仍然不续跑：那条路径没有模型意图。
        let (agent, hits, _dir) = make_continuation_agent().await;
        agent
            .agent_loop
            .tool_registry()
            .context()
            .compression_requests
            .request("session-1", None);

        agent
            .process_message("session-1", &Message::user("继续"), None, None, None)
            .await
            .unwrap();

        assert_eq!(
            hits.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "模型主动压缩后必须续跑（无 goal 也一样）"
        );
    }

    #[tokio::test]
    async fn test_compress_skipped_without_enough_messages() {
        // 回归保护：消息不足（< MIN_MESSAGES_BEFORE_COMPRESSION）时不压缩，
        // 不得清空注入上下文缓存。
        let agent = make_agent_full(
            MockChatService::new(),
            MockChatService::new(),
            CompressionConfig::default(),
            None,
        );

        let state = agent.load_and_build_state("session-1").await.unwrap();
        state.write().await.injectable_context = InjectableContext {
            soul: "已加载的 soul".to_string(),
            ..Default::default()
        };
        for _ in 0..5 {
            let sm = ContextAssembler::message_to_structured(
                &Message::user("简短消息"),
                "session-1",
                None,
                None,
            );
            state.write().await.push_message(sm);
        }

        let summary = agent
            .maybe_compress_and_persist(&state, "session-1", false, None)
            .await;
        assert!(summary.is_none(), "消息不足不应压缩");
        assert!(
            !state.read().await.injectable_context.soul.is_empty(),
            "未压缩不应清空注入上下文缓存"
        );
    }

    #[tokio::test]
    async fn test_compress_not_triggered_by_double_counted_cache() {
        // 回归保护（double count）：压缩判定基于"最近请求的真实占用"。
        // `tokens.input` 已含缓存命中部分（cache.read 是其子集）——此前
        // `input + cache.read` 重复计算，判定值≈真实×2，真实占用远低于
        // 阈值也会提前压缩。
        //
        // 窗口 10000 × 阈值 0.5 → 触发线 5000；最近请求 input=4800（其中
        // cache.read=4700 命中）→ 真实 4800 < 5000：不得压缩
        // （旧逻辑 4800+4700=9500 > 5000 会误触发）。
        let agent = make_agent_full(
            MockChatService::new(),
            MockChatService::new(),
            CompressionConfig {
                context_window: 10_000,
                compression_threshold: 0.5,
                ..CompressionConfig::default()
            },
            None,
        );

        let state = agent.load_and_build_state("session-1").await.unwrap();
        for i in 0..7 {
            let mut sm = ContextAssembler::message_to_structured(
                &Message::user(format!("消息 {i}")),
                "session-1",
                None,
                None,
            );
            if i == 6 {
                sm.tokens.input = 4_800;
                sm.tokens.cache.read = 4_700;
            }
            state.write().await.push_message(sm);
        }

        let summary = agent
            .maybe_compress_and_persist(&state, "session-1", false, None)
            .await;
        assert!(
            summary.is_none(),
            "真实占用 4800 < 触发线 5000：不应压缩（旧逻辑 4800+4700 会误压）"
        );
    }

    #[tokio::test]
    async fn test_compress_point_own_usage_excluded_from_decision() {
        // 回归保护（6b0112b 第三处改动）：压缩点**自身**的 usage（摘要请求的
        // 上下文重发用量）不计入会话占用——若计入，压缩完成后会立即再次触发压缩。
        // 窗口 10000 × 阈值 0.5 → 触发线 5000；压缩点自身 input=8000，其后
        // 无任何带 usage 的消息 → 修复后应视为"无实测占用"（不压缩）；
        // 旧实现会把压缩点的 8000 当最近占用 → 误触发（本测试在旧实现下必红）。
        let mut compress_mock = MockChatService::new();
        compress_mock
            .expect_chat_completion()
            .returning(|_| Ok(response_with(Message::assistant("这是压缩摘要"))));
        let agent = make_agent_full(
            MockChatService::new(),
            compress_mock,
            CompressionConfig {
                context_window: 10_000,
                compression_threshold: 0.5,
                ..CompressionConfig::default()
            },
            None,
        );

        let state = agent.load_and_build_state("session-1").await.unwrap();
        // 压缩点（摘要消息）：compression_marker=true + 大 usage（摘要请求用量）
        let mut marker = ContextAssembler::message_to_structured(
            &Message::user("对话摘要……"),
            "session-1",
            None,
            None,
        );
        marker.compression_marker = true;
        marker.tokens.input = 8_000;
        state.write().await.push_message(marker);
        // 压缩点之后累积 ≥ MIN_MESSAGES_BEFORE_COMPRESSION 条普通消息（均无 usage）
        for i in 0..6 {
            let sm = ContextAssembler::message_to_structured(
                &Message::user(format!("压缩后消息 {i}")),
                "session-1",
                None,
                None,
            );
            state.write().await.push_message(sm);
        }

        let summary = agent
            .maybe_compress_and_persist(&state, "session-1", false, None)
            .await;
        assert!(
            summary.is_none(),
            "压缩点自身 usage（8000）不应计入占用；其后无带 usage 消息 → 不压缩"
        );
    }

    #[tokio::test]
    async fn test_cancel_at_turn_end_skips_compression() {
        // 取消粒度（红→绿）：轮完成后、轮末压缩检查前取消置位 → 压缩必须
        // 被跳过（结构性取消快速路径）；旧实现轮末压缩不检查取消——超阈值
        // 场景仍会发起压缩 LLM 调用（本测试在旧实现下必红：压缩 mock
        // `times(0)` 被违反）。
        //
        // 场景模拟：回答生成完成瞬间用户点了停止——回答正常交付（轮结果
        // 不受影响），但不再做压缩等收尾工作。
        let cancel = Arc::new(AtomicBool::new(false));

        // 主 mock：被调用时置位取消（模拟"输出完成瞬间用户停止"）。
        let cancel_for_mock = cancel.clone();
        let mut mock = MockChatService::new();
        mock.expect_chat_completion().returning(move |_| {
            cancel_for_mock.store(true, std::sync::atomic::Ordering::Relaxed);
            Ok(response_with(Message::assistant("完成")))
        });

        // 压缩 mock：明确不得被调用（被调即测试失败）。
        let mut compress_mock = MockChatService::new();
        compress_mock.expect_chat_completion().times(0);

        let agent = make_agent_full(
            mock,
            compress_mock,
            CompressionConfig {
                context_window: 2_000,
                compression_threshold: 1.0,
                ..CompressionConfig::default()
            },
            None,
        );

        // 预置可压缩状态：≥ MIN_MESSAGES_BEFORE_COMPRESSION 条消息 + 超阈值
        // 实测占用——若不检查取消，轮末必然触发压缩。
        let state = agent.load_and_build_state("session-1").await.unwrap();
        for i in 0..7 {
            let mut sm = ContextAssembler::message_to_structured(
                &Message::user(format!("消息 {i}")),
                "session-1",
                None,
                None,
            );
            if i == 6 {
                sm.tokens.input = 3_000;
            }
            state.write().await.push_message(sm);
        }

        let (resp, _outcome) = agent
            .run_agent_turn(
                &state,
                "session-1",
                &Message::user("触发轮末压缩的场景"),
                "test-model",
                Instant::now(),
                Some(&cancel),
                None,
                TurnOptions {
                    mode: TurnMode::Plain,
                    do_snapshot: false,
                    do_compress: true,
                    do_toolset_check: false,
                    thinking_effort: None,
                    provider: None,
                },
            )
            .await
            .unwrap();

        // 轮结果正常交付（回答完成）——取消只影响收尾，不回改结果。
        assert_eq!(resp.content, "完成");
        // 压缩未发生：无压缩点落库。
        let has_marker = state
            .read()
            .await
            .structured_messages
            .iter()
            .any(|m| m.compression_marker);
        assert!(!has_marker, "轮末取消后不得落库压缩点");
    }

    /// 收尾只允许走一处：`Agent::finish_turn`。
    ///
    /// 判据（源码形状）：`coordinator.rs` 不得再出现「直接清槽」或「直接发
    /// `turn_state(idle)`」；`agent_core.rs` 里两者各只允许出现 1 次（在
    /// `finish_turn` 内）。
    ///
    /// 这条锁住的是 2026-12-14 的教训：四件收尾散在五个入口，每处都要自己记得，
    /// 漏一处就是一类线上缺陷——当时漏的两处是 `AgentWakeForwarder` 与
    /// `wake_for_continuation` 的 spawn 尾部无条件 flush（「点了停止还在跑」）。
    ///
    /// 判定字面量用 `concat!` 拆开：本文件会被下面的 `include_str!` 读进来看，
    /// 写全了测试源码自己就命中自己。
    #[test]
    fn turn_finish_has_single_exit() {
        let coord = include_str!("coordinator.rs");
        let core = include_str!("agent_core.rs");
        let clear = concat!("set_delegation_cancel(session_id,", " None)");
        let idle = concat!("send_turn_state(false,", " kind.is_auto(), kind)");
        assert!(
            !coord.contains(clear),
            "coordinator.rs 不得直接清槽：必须走 Agent::finish_turn（唯一收尾出口）"
        );
        assert!(
            !coord.contains("send_turn_state(false"),
            "coordinator.rs 不得直接发 turn_state(idle)：必须走 finish_turn"
        );
        assert_eq!(
            core.matches(clear).count(),
            1,
            "清槽只允许出现在 finish_turn 内（agent_core.rs）"
        );
        assert_eq!(
            core.matches(idle).count(),
            1,
            "turn_state(idle) 只允许出现在 finish_turn 内（agent_core.rs）"
        );
        // 清槽不得被条件化：历史缺陷（2026-12-14）是「用户停止」分支保留槽，
        // 结果 `has_active_turn` 恒真、快照帧恒 running、停止端点恒 cancelling。
        for (name, src) in [("coordinator.rs", coord), ("agent_core.rs", core)] {
            for bad in [
                concat!("if !", "cancelled {"),
                concat!("if !wake_cancel", ".load("),
            ] {
                assert!(
                    !src.contains(bad),
                    "{name} 出现 `{bad}`：清槽被条件化 → 取消后残留槽会让 \
                     has_active_turn 恒真，快照帧恒 running，前端「停止」永不复位"
                );
            }
        }
    }

    /// 自动轮保险丝的**持续性**：熔断之后必须一直拒绝，直到用户发来新消息。
    ///
    /// 判别力：旧实现熔断时 `self_wake_chains.remove(session)`，下一次调用又从 0
    /// 计数 —— 等于「每 N 轮停一次」，自动链仍然无限（2026-12-14 那次空转 30+ 轮，
    /// 阈值 60 本来就还没到；就算到了，remove 也会让它下一轮重新放行）。
    #[tokio::test]
    async fn test_auto_turn_fuse_blocks_and_stays_blocked() {
        let agent = make_agent(MockChatService::new());
        for i in 0..MAX_AUTO_ROUNDS {
            assert!(
                agent.allow_auto_turn("s1").await,
                "阈值内的第 {i} 次自动轮应放行"
            );
        }
        assert!(
            !agent.allow_auto_turn("s1").await,
            "连续自动轮达到上限后必须熔断"
        );
        assert!(
            !agent.allow_auto_turn("s1").await,
            "熔断后不得自我重置——否则只是「每 N 轮停一次」，自动链仍然无限"
        );
        // 用户新消息 = 新任务：重置计数（`run_agent_turn` 入口调用）。
        agent.reset_self_wake_chain("s1").await;
        assert!(
            agent.allow_auto_turn("s1").await,
            "用户发来新消息后应恢复自动轮计数"
        );
    }

    /// **有进展**的自动轮不得计入熔断：正常长任务的自动接力（每条后台通知拉起
    /// 一轮、每轮都交付并干活）可以远多于 10 轮。
    ///
    /// 判别力：2026-12-15 实证——SFC→TS 批量改造连续 10 轮都在改代码 / 跑检查，
    /// 被「连续自动轮」计数熔断，cmd_18 的完成通知（seq 1533）再也没拉起汇总轮，
    /// 用户看到「后台命令完成却没有汇总」。删掉 `note_auto_turn_progress` 的清零
    /// （或改回只按次数），前半段立刻变红。
    #[tokio::test]
    async fn test_auto_turn_progress_resets_fuse_counter() {
        let agent = make_agent(MockChatService::new());
        for i in 0..(MAX_AUTO_ROUNDS * 3) {
            assert!(
                agent.allow_auto_turn("s1").await,
                "第 {i} 次有进展的自动轮应放行（有进展 → 计数清零，不得熔断）"
            );
            agent.note_auto_turn_progress("s1").await;
        }
        // 对照：不调 note_auto_turn_progress（无进展）→ 计数照常累加，仍会熔断。
        for i in 0..MAX_AUTO_ROUNDS {
            assert!(agent.allow_auto_turn("s1").await, "无进展链第 {i} 次应放行");
        }
        assert!(
            !agent.allow_auto_turn("s1").await,
            "连续无进展达到上限 → 熔断（防空转的兜底仍在）"
        );
    }

    /// 有进展的记账必须接在自动轮的成功出口上（`process_wake_locked` 收尾）。
    ///
    /// 判别力：删掉 `note_auto_turn_progress` 的调用，本条立刻变红——那意味着
    /// 保险丝又回到「只按连续次数」→ 正常长任务被误杀。
    #[test]
    fn auto_turn_progress_is_wired() {
        let core = include_str!("agent_core.rs");
        // 字面量拆开写：本文件会被 `include_str!` 读进来看，写全了测试源码自己就命中自己。
        let call = concat!("self", ".note_auto_turn_progress(session_id).await");
        assert!(
            core.contains(call),
            "`process_wake_locked` 成功出口必须调 `note_auto_turn_progress`：\
             不接 = 有进展的自动轮也计入熔断 → 正常长任务被误杀"
        );
    }

    /// 端到端（2026-12-15）：**有进展**的自动轮（本轮交付了新通知 → 水位前移）
    /// 必须把保险丝计数清零——正常长任务的自动接力不得被熔断。
    ///
    /// 判别力：把成功出口的 `note_auto_turn_progress` 调用删掉，本轮计数留在
    /// `self_wake_chains` 里 → 本例变红。
    #[tokio::test]
    async fn test_auto_turn_with_delivered_notice_resets_fuse() {
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = crate::session::store::SessionStore::new(db).unwrap();
        store
            .create("s1", &crate::session::types::SessionHeader::default())
            .await
            .unwrap();
        let mut mock = MockChatService::new();
        mock.expect_chat_completion_stream().returning(|_| {
            let (tx, rx) = tokio::sync::mpsc::channel(16);
            tokio::spawn(async move {
                tx.send(Ok(stream_chunk_finish("已汇总 cmd_1"))).await.ok();
            });
            Ok(rx)
        });
        let agent = make_agent_with_working_sets(
            store.clone(),
            mock,
            MockChatService::new(),
            CompressionConfig::default(),
        );
        let ws = agent.working_sets.ensure("s1").await.unwrap();
        ws.append(
            &StructuredMessage::system(
                "s1".to_string(),
                "[后台命令完成] mvn test（cmd_1） | 日志：x".to_string(),
            ),
            true,
        )
        .await
        .unwrap();
        // 入口放行（计数 +1），再跑一轮唤醒轮：通知进入上下文 → 收尾确认交付
        assert!(agent.allow_auto_turn("s1").await, "有待交付通知 → 放行");
        let (tx, mut rx) = tokio::sync::mpsc::channel(64);
        let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
        agent
            .process_wake("s1", StreamEventSender::new(tx), TurnKind::Notice)
            .await;
        drain.await.ok();
        assert!(
            !ws.has_pending_notice().await,
            "通知已被本轮组装 → 收尾确认交付（水位前移）"
        );
        assert!(
            agent.self_wake_chains.lock().await.get("s1").is_none(),
            "有进展的自动轮必须清零保险丝计数（否则正常长任务 10 轮即熔断 → 不自动汇总）"
        );
    }

    /// 失败汇报**只要求一次**：同一条失败不该让窗口内的每条自动轮都重复要求汇报。
    ///
    /// 判别力：删掉 `unreported_failures` 过滤（退回「近期有失败就注入」），第二条
    /// 断言立刻变红 —— 那正是用户看到的「每轮都在做失败汇报」。
    #[tokio::test]
    async fn test_reported_failures_are_deduped_per_session() {
        let agent = make_agent(MockChatService::new());
        let ids = vec!["cmd_1".to_string()];
        assert_eq!(
            agent.unreported_failures("s1", ids.clone()).await.len(),
            1,
            "首次遇到的失败应要求汇报"
        );
        agent.mark_failures_reported("s1", &ids).await;
        assert!(
            agent
                .unreported_failures("s1", ids.clone())
                .await
                .is_empty(),
            "同一条失败不得被要求汇报第二次"
        );
        assert_eq!(
            agent.unreported_failures("s2", ids.clone()).await.len(),
            1,
            "记账按会话隔离：另一个会话的自动轮仍应提示"
        );
        agent.clear_reported_failures("s1").await;
        assert_eq!(
            agent.unreported_failures("s1", ids).await.len(),
            1,
            "用户发来新消息后应恢复提示（他可能没看到上一次）"
        );
    }

    /// 轮**放锁之后**必须再判一次待交付通知。
    ///
    /// 场景（2026-12-14 实测）：模型在 seq 1148 收尾，完成通知在 seq 1149 落库 ——
    /// 轮内最后一个注入点已经跑过，`wake_if_pending_notices` 的三次延迟重试又全撞在
    /// 会话锁上被丢弃，于是该会话此后再无唤醒轮（用户观感「后台命令完成却没继续」）。
    #[tokio::test]
    async fn test_wake_after_turn_end_for_pending_notice() {
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = crate::session::store::SessionStore::new(db).unwrap();
        store
            .create("s1", &crate::session::types::SessionHeader::default())
            .await
            .unwrap();
        let agent = make_agent_with_working_sets(
            store.clone(),
            MockChatService::new(),
            MockChatService::new(),
            CompressionConfig::default(),
        );
        let ws = agent.working_sets.ensure("s1").await.unwrap();
        // 模拟「通知在轮内最后一个检查点之后落库」
        ws.append(
            &StructuredMessage::system("s1".to_string(), "[后台命令完成] cmd_1".to_string()),
            true,
        )
        .await
        .unwrap();
        assert!(
            agent.wake_for_pending_notice("s1", false).await,
            "放锁后仍有未交付通知 → 必须请求一次补偿唤醒"
        );
        assert!(
            !agent.wake_for_pending_notice("s1", true).await,
            "被用户停止的轮不得补唤醒（取消不确认通知 → 水位没动 → 会再起一条新轮，\
             用户看到「点了停止还在跑」）"
        );
        ws.commit_notice_cursor(ws.last_seq()).await.unwrap();
        assert!(
            !agent.wake_for_pending_notice("s1", false).await,
            "通知已确认交付 → 不得再补唤醒（否则就是空转）"
        );
    }

    /// 轮外补偿唤醒必须接在**每一个放锁点**上：两个用户轮出口 + 三个自动轮出口。
    ///
    /// 判别力：删掉任一处接线，本条立刻变红 —— 那处对应的路径就会重新出现
    /// 「通知在最后检查点之后落库 → 永远没人唤醒」。
    #[test]
    fn wake_after_turn_end_is_wired() {
        let coord = include_str!("coordinator.rs");
        let core = include_str!("agent_core.rs");
        let call = concat!(".", "wake_for_pending_notice(session_id, ");
        let call_ref = concat!(".", "wake_for_pending_notice(&session_id, ");
        assert_eq!(
            coord.matches(call).count(),
            2,
            "两个用户轮出口（流式 / 非流式）放锁后都要补判一次"
        );
        assert_eq!(
            core.matches(call).count() + core.matches(call_ref).count(),
            3,
            "三个自动轮出口（process_wake / wake / wake_for_continuation）都要补判一次"
        );
        // 取消/失败闸门接线：两个用户轮出口都必须把 `stop`（`outcome.stops_auto_chain()`：
        // 取消或失败均不得补唤醒）传进去；传常量 `false` = 停止后仍补唤醒
        //（2026-12-14 实测）。
        // 字面量拆开写：本文件被 include_str! 读进来，写全了测试源码自己就命中自身。
        let stop_call = concat!(".", "wake_for_pending_notice(session_id, stop).await");
        assert_eq!(
            coord.matches(stop_call).count(),
            2,
            "两个用户轮出口必须把 stop（取消/失败闸门）传进去"
        );
    }

    /// 自动轮必须过保险丝：通知唤醒与压缩续跑是**两条链**，各自的起轮入口都要调
    /// 一次 [`Agent::allow_auto_turn`]。
    ///
    /// 判别力：2026-12-14 的无限唤醒能跑 30+ 轮，正是因为保险丝只接在压缩续跑链上
    /// （`handle_compression_request`），通知唤醒链完全没有闸门。删掉任一处调用，
    /// 本条立刻变红。
    #[test]
    fn auto_turn_entries_are_fused() {
        let core = include_str!("agent_core.rs");
        // 字面量拆开写：本文件会被 `include_str!` 读进来看，写全了测试源码自己就命中自己。
        let entry = concat!("agent", ".allow_auto_turn(session_id).await");
        assert_eq!(
            core.matches(entry).count(),
            2,
            "两条自动链的起轮入口（AgentWakeForwarder::wake / wake_for_continuation）\
             必须各调一次保险丝"
        );
        // 轮内「登记续跑意图」处不得再计数：一次续跑会扣掉两次额度。
        let inline = concat!("self", ".allow_auto_turn(session_id).await");
        assert!(
            !core.contains(inline),
            "轮内不得计数保险丝（`queue_continuation` 只登记意图，计数在起轮入口）"
        );
        // 失败汇报「只要求一次」的两个半边都必须在：只过滤不记账 = 永远重复；
        // 只记账不过滤 = 从不重复但也从不汇报。字面量同样拆开写避免自命中。
        assert!(
            core.contains(concat!(
                ".",
                "unreported_failures(session_id, fresh_failures)"
            )),
            "`prepare_wake_context` 必须按「尚未要求汇报过的失败」判定"
        );
        assert!(
            core.contains(concat!(
                ".",
                "mark_failures_reported(session_id, &new_failures)"
            )),
            "要求汇报之后必须记账，否则同一条失败会被每条自动轮重复要求"
        );
    }

    /// 取消（用户停止）后必须**丢弃**压缩续跑意图，而不是 flush。
    ///
    /// 与「取消后不补唤醒」是同一条自动接力链的两端：`pending_continuation` 留着，
    /// 收尾放锁后会立刻起一条看不出区别的新轮（2026-12-14 实测：连点两次停止，
    /// 每次都有新轮接手）。
    #[tokio::test]
    async fn test_cancelled_turn_discards_continuation() {
        let agent = make_agent(MockChatService::new());
        agent
            .pending_continuation
            .lock()
            .await
            .insert("session-1".to_string());

        agent
            .flush_continuation_unless_cancelled("session-1", true)
            .await;

        assert!(
            !agent
                .pending_continuation
                .lock()
                .await
                .contains("session-1"),
            "取消时必须丢弃续跑意图：flush 会起一条新轮接手，用户看到的是「停不下来」"
        );
    }

    #[tokio::test]
    async fn test_compress_triggered_when_real_input_above_threshold() {
        // 正向保护：修复 double count 后，真实占用超过触发线仍正常压缩。
        // 窗口 10000 × 阈值 0.5 → 触发线 5000；最近请求 input=5100（含
        // cache.read=5000）→ 真实 5100 > 5000：应压缩。
        let mut compress_mock = MockChatService::new();
        compress_mock
            .expect_chat_completion()
            .returning(|_| Ok(response_with(Message::assistant("这是压缩摘要"))));
        let agent = make_agent_full(
            MockChatService::new(),
            compress_mock,
            CompressionConfig {
                context_window: 10_000,
                compression_threshold: 0.5,
                ..CompressionConfig::default()
            },
            None,
        );

        let state = agent.load_and_build_state("session-1").await.unwrap();
        for i in 0..7 {
            let mut sm = ContextAssembler::message_to_structured(
                &Message::user(format!("消息 {i}")),
                "session-1",
                None,
                None,
            );
            if i == 6 {
                sm.tokens.input = 5_100;
                sm.tokens.cache.read = 5_000;
            }
            state.write().await.push_message(sm);
        }

        let summary = agent
            .maybe_compress_and_persist(&state, "session-1", false, None)
            .await;
        let summary = summary.expect("真实占用 5100 > 触发线 5000：应发生压缩");
        assert!(summary.compression_marker, "压缩摘要消息应带压缩标记");
    }

    #[tokio::test]
    async fn test_compress_records_usage_to_usage_logs() {
        // 压缩补账：压缩不走 AgentLoop，其消耗由 Agent 层补记一笔 usage_logs
        // （会话统计与全局统计的口径来源）——摘要消息 tokens 即压缩请求真实用量。
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let usage_log = UsageLog::new(db).unwrap();

        let mut compress_mock = MockChatService::new();
        compress_mock.expect_chat_completion().returning(|_| {
            let mut resp = response_with(Message::assistant("这是压缩摘要"));
            resp.usage = TokenUsage {
                prompt_tokens: 5_000,
                completion_tokens: 800,
                total_tokens: 5_800,
                cache_read: 3_000,
                cache_write: 0,
            };
            Ok(resp)
        });

        let agent = make_agent_full(
            MockChatService::new(),
            compress_mock,
            CompressionConfig {
                context_window: 10_000,
                compression_threshold: 0.5,
                ..CompressionConfig::default()
            },
            Some(usage_log.clone()),
        );

        let state = agent.load_and_build_state("session-1").await.unwrap();
        for i in 0..7 {
            let mut sm = ContextAssembler::message_to_structured(
                &Message::user(format!("消息 {i}")),
                "session-1",
                None,
                None,
            );
            if i == 6 {
                sm.tokens.input = 5_100;
                sm.tokens.cache.read = 5_000;
            }
            state.write().await.push_message(sm);
        }

        let summary = agent
            .maybe_compress_and_persist(&state, "session-1", false, None)
            .await;
        assert!(summary.is_some(), "应触发压缩");

        // 补账落库：uncached = 5000 - 3000 = 2000；cached = 3000；输出 800
        let stats = usage_log
            .stats(None, None, None, None, Some("session-1"), "none")
            .await;
        assert_eq!(stats.len(), 1, "压缩消耗应补记一笔");
        assert_eq!(stats[0].calls, 1);
        assert_eq!(stats[0].uncached_input, 2_000);
        assert_eq!(stats[0].cached_input, 3_000);
        assert_eq!(stats[0].completion_tokens, 800);
    }

    /// 构造带**真实会话存储 + 工作集**的 Agent（ADR-035 段化回归测试专用）。
    ///
    /// 与 `make_agent_full` 的唯一差异：`working_sets` 装配 `Some(store)`——
    /// 由此 `load_and_build_state` 走工作集路径（返回工作集内存态），
    /// `persist_structured` 走 `ws.append`（段随压缩点推进）。
    fn make_agent_with_working_sets(
        store: Arc<crate::session::store::SessionStore>,
        mock: MockChatService,
        compression_mock: MockChatService,
        compression_config: CompressionConfig,
    ) -> Agent {
        let vfs = Arc::new(MockVfs::new());
        let retriever = Arc::new(DualLayerRetriever::new(
            vfs.clone() as Arc<dyn VirtualFileSystem>
        ));
        let compressor = Arc::new(TokioMutex::new(ContextCompressor::new(
            Arc::new(compression_mock),
            compression_config,
        )));
        let context_pipeline = ContextPipeline::new(
            vfs.clone() as Arc<dyn VirtualFileSystem>,
            retriever,
            compressor,
            10,
            5,
        );
        let agent_loop = AgentLoop::new(
            Arc::new(mock),
            ToolRegistry::new(SecurityPolicy::default()),
            Arc::new(MockSessionManager),
            AgentLoopConfig { max_turns: 5 },
        );
        Agent::new(
            "test-model".to_string(),
            Arc::new(context_pipeline),
            AgentMetrics::new(),
            agent_loop,
            Arc::new(MockSessionManager),
            None,
            None,
            WorkingSetRegistry::new(Some(store)),
        )
    }

    /// 回归（2026-12-14，用户实测「后台任务没完成，主会话一直被唤醒」）：
    ///
    /// **组装即交付**：历史组装把「库尾之前的通知」放进了本轮上下文，这就是交付；
    /// 轮成功收尾据此确认 `notice_cursor`。此前组装只 `mark_consumed(last_seq)`，
    /// 而注入路径（`inject_pending_if_any`）只看「组装之后新落库」的增量——装配前
    /// 落库的通知永远走不到 `note_notice_injected`，`notice_cursor` 便停在最后一次
    /// 注入的位置。而它正是唤醒判据（`has_pending_notice`）⇒ 每轮收尾都判「还有
    /// 待交付通知」⇒ 无限唤醒空转（实测 cursor=569 / 库尾 732，seq 602 的完成通知
    /// 早已进入上下文，唤醒轮却以 6–8 秒一轮空转了 30+ 轮）。
    ///
    /// 判别力：删掉 `assemble_context` 末尾的 `note_notice_injected`，本测试立刻
    /// 变红（水位不动 → `has_pending_notice` 仍为真）。
    #[tokio::test]
    async fn test_assembled_notice_is_confirmed_at_turn_end() {
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = crate::session::store::SessionStore::new(db).unwrap();
        store
            .create("s1", &crate::session::types::SessionHeader::default())
            .await
            .unwrap();
        let agent = make_agent_with_working_sets(
            store.clone(),
            MockChatService::new(),
            MockChatService::new(),
            CompressionConfig::default(),
        );
        // 通知经工作集落库（与 `SessionTaskNotifier` 同一写入口）
        let ws = agent.working_sets.ensure("s1").await.unwrap();
        ws.append(
            &StructuredMessage::system(
                "s1".to_string(),
                "[后台命令完成] mvn test（cmd_1） | 日志：x".to_string(),
            ),
            true,
        )
        .await
        .unwrap();
        let notice_seq = ws.last_seq();
        assert!(
            ws.has_pending_notice().await,
            "通知已落库、未交付 → 唤醒判据应为真"
        );

        // 一轮：组装（通知作为历史进入上下文）→ 正常收尾
        let state = agent.load_and_build_state("s1").await.unwrap();
        let messages = agent.assemble_context(&state, "").await;
        assert!(
            messages
                .iter()
                .any(|m| m.content.contains("[后台命令完成]")),
            "通知必须作为历史进入本轮上下文（组装不过滤 system 通知）"
        );
        agent
            .finish_turn("s1", None, TurnKind::User, TurnOutcome::Success)
            .await;

        assert_eq!(
            ws.notice_cursor(),
            notice_seq,
            "成功收尾必须把水位推进到本次组装的上界"
        );
        assert!(
            !ws.has_pending_notice().await,
            "已交付的通知不得再触发唤醒（「一直被唤醒」的根因）"
        );
    }

    /// 对照（at-least-once）：同一序列但收尾是**取消** → 通知不得被确认交付。
    /// 否则「已进上下文、请求还没返回就被停止」那一轮会把通知永久标成已读。
    #[tokio::test]
    async fn test_cancelled_turn_does_not_confirm_assembled_notice() {
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = crate::session::store::SessionStore::new(db).unwrap();
        store
            .create("s2", &crate::session::types::SessionHeader::default())
            .await
            .unwrap();
        let agent = make_agent_with_working_sets(
            store.clone(),
            MockChatService::new(),
            MockChatService::new(),
            CompressionConfig::default(),
        );
        let ws = agent.working_sets.ensure("s2").await.unwrap();
        ws.append(
            &StructuredMessage::system(
                "s2".to_string(),
                "[后台任务失败] 子代理报告（task_1）".to_string(),
            ),
            true,
        )
        .await
        .unwrap();
        let before = ws.notice_cursor();

        let state = agent.load_and_build_state("s2").await.unwrap();
        let _ = agent.assemble_context(&state, "").await;
        // 取消收尾：本轮注入 / 组装过的通知被丢弃，水位不动（下次重新投递）
        agent
            .finish_turn("s2", None, TurnKind::User, TurnOutcome::Cancelled)
            .await;

        assert_eq!(ws.notice_cursor(), before, "取消不得前推通知水位");
        assert!(
            ws.has_pending_notice().await,
            "取消后通知仍是待交付（at-least-once）"
        );
    }

    /// H4 回归（at-least-once）：**失败**收尾同样不得确认通知交付。
    ///
    /// 判别力：把 `finish_turn` 的结局退回 `cancelled: bool`（失败与正常都传
    /// `false`）时，下面两条断言会红——失败的轮把水位前推到库尾，模型从未读到
    /// 的通知被记为已交付、再也不补发（用户症状：「后台命令完成却没有汇总」）。
    #[tokio::test]
    async fn test_failed_turn_does_not_confirm_assembled_notice() {
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = crate::session::store::SessionStore::new(db).unwrap();
        store
            .create("s3", &crate::session::types::SessionHeader::default())
            .await
            .unwrap();
        let agent = make_agent_with_working_sets(
            store.clone(),
            MockChatService::new(),
            MockChatService::new(),
            CompressionConfig::default(),
        );
        let ws = agent.working_sets.ensure("s3").await.unwrap();
        ws.append(
            &StructuredMessage::system(
                "s3".to_string(),
                "[后台任务完成] 汇总（task_2）".to_string(),
            ),
            true,
        )
        .await
        .unwrap();
        let before = ws.notice_cursor();

        let state = agent.load_and_build_state("s3").await.unwrap();
        let _ = agent.assemble_context(&state, "").await;
        // 失败收尾（AgentLoop 返回 Err 的路径）：不承认这次注入算已交付
        agent
            .finish_turn("s3", None, TurnKind::User, TurnOutcome::Failed)
            .await;

        assert_eq!(ws.notice_cursor(), before, "失败不得前推通知水位");
        assert!(
            ws.has_pending_notice().await,
            "失败后通知仍是待交付（at-least-once，下次要重新投递）"
        );
    }

    /// ADR-035 §2 段化（P0 回归）：压缩**成功**后段必须收缩到压缩点。
    ///
    /// 修复前 `reshape_after_compression` 被误写在 `persist_structured` 的
    /// `Err` 分支内——成功路径永不收缩（`start_seq` 恒为 0，段随会话无限增长、
    /// 段化收益归零），失败路径反而把尚未注入的通知标为已消费。本测试锁定
    /// "成功 ⇒ 收缩"这一方向（修复前必红：`start_seq == 0`）。
    #[tokio::test]
    async fn test_compression_shrinks_working_set_segment_on_success() {
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = crate::session::store::SessionStore::new(db).unwrap();
        store
            .create("session-1", &crate::session::SessionHeader::default())
            .await
            .unwrap();
        // 7 条超阈值消息（窗口 2000 × 阈值 1.0 → 触发线 2000；实测 3000）
        for i in 0..7 {
            let mut sm = ContextAssembler::message_to_structured(
                &Message::user(format!("历史消息 {i}")),
                "session-1",
                None,
                None,
            );
            sm.tokens.input = 3_000;
            store.append_message("session-1", &sm).await.unwrap();
        }

        let mut compress_mock = MockChatService::new();
        compress_mock
            .expect_chat_completion()
            .returning(|_| Ok(response_with(Message::assistant("这是压缩摘要"))));
        let agent = make_agent_with_working_sets(
            store.clone(),
            MockChatService::new(),
            compress_mock,
            CompressionConfig {
                context_window: 2_000,
                compression_threshold: 1.0,
                ..CompressionConfig::default()
            },
        );

        let state = agent.load_and_build_state("session-1").await.unwrap();
        let ws = agent
            .working_sets
            .get("session-1")
            .await
            .expect("装配 store 后 load_and_build_state 应经工作集加载");
        assert_eq!(ws.start_seq(), 0, "压缩前无压缩点，段起点为 0");
        assert_eq!(ws.message_count().await, 7);

        let summary = agent
            .maybe_compress_and_persist(&state, "session-1", false, None)
            .await;
        assert!(summary.is_some(), "token 超阈值且消息数足够时应发生压缩");

        // 7 条消息 seq=0..6，压缩摘要 seq=7 → 收缩后段起点 7、段内只剩摘要
        assert_eq!(
            ws.start_seq(),
            7,
            "压缩成功后段起点应前移到压缩点（修复前恒为 0 → 段化失效）"
        );
        assert_eq!(
            ws.message_count().await,
            1,
            "收缩后段内只应剩压缩点摘要消息"
        );
    }

    /// 反向保护：压缩**未触发**（消息数不足）时不得收缩段。
    #[tokio::test]
    async fn test_no_compression_does_not_shrink_segment() {
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = crate::session::store::SessionStore::new(db).unwrap();
        store
            .create("session-1", &crate::session::SessionHeader::default())
            .await
            .unwrap();
        for i in 0..3 {
            let sm = ContextAssembler::message_to_structured(
                &Message::user(format!("短会话 {i}")),
                "session-1",
                None,
                None,
            );
            store.append_message("session-1", &sm).await.unwrap();
        }
        let agent = make_agent_with_working_sets(
            store.clone(),
            MockChatService::new(),
            MockChatService::new(),
            CompressionConfig::default(),
        );

        let state = agent.load_and_build_state("session-1").await.unwrap();
        let ws = agent.working_sets.get("session-1").await.unwrap();
        let summary = agent
            .maybe_compress_and_persist(&state, "session-1", false, None)
            .await;
        assert!(summary.is_none(), "消息数不足不应压缩");
        assert_eq!(ws.start_seq(), 0, "未压缩不得收缩段");
        assert_eq!(ws.message_count().await, 3, "未压缩段内容应保持原样");
    }

    // ── ADR-013：唤醒轮（process_wake） ─────────────────────────

    #[tokio::test]
    async fn test_process_wake_produces_summary() {
        // ADR-031：唤醒轮流式化——mock 走 chat_completion_stream
        let mock = stream_mock(vec![stream_chunk_finish("三个调研任务汇总：已完成")]);
        let agent = make_agent(mock);
        // 事件通道：接收端丢弃（发送静默失败，不影响唤醒轮本身）
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        drop(rx);
        agent
            .process_wake("session-1", StreamEventSender::new(tx), TurnKind::Notice)
            .await;

        let state = agent.state.read().await;
        assert_eq!(
            state.conversations_processed, 1,
            "唤醒轮应计入处理指标（成功）"
        );
    }

    #[tokio::test]
    async fn test_process_wake_empty_answer_retries_once() {
        // 唤醒轮与用户轮同构：空输出重试一次（统一循环框架），
        // 重试仍空才按正常结束处理（非错误）
        let mock = stream_mock(vec![stream_chunk_finish("")]);
        let agent = make_agent(mock);
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        drop(rx);
        agent
            .process_wake("session-1", StreamEventSender::new(tx), TurnKind::Notice)
            .await;

        let state = agent.state.read().await;
        assert_eq!(
            state.conversations_processed, 1,
            "空输出重试后仍空应正常结束（计入成功）"
        );
    }

    #[tokio::test]
    async fn test_process_wake_reasoning_only_ends_normally() {
        // 回归保护：reasoning-only 输出（有思考无正文——思考模型"想完没
        // 说话"，如 " 10 秒后见。"）在 loop 内部触发一次空响应重试
        // （content 空 + 无工具调用），重试仍空则直接按正常结束落库
        // （前端可见思考，不静默）。此前 process_wake 层还会重试整个
        // 唤醒轮——实测确认这是模型对 system 完成通知的系统性行为
        // （相同上下文重试结果相同），整轮重试只浪费 LLM 调用，已移除。
        // mock 应只被调用 2 次（loop 内部空响应重试一次），不再整轮重试。
        let mut mock = MockChatService::new();
        let call = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let call_clone = call.clone();
        mock.expect_chat_completion_stream().returning(move |_| {
            call_clone.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (tx, rx) = tokio::sync::mpsc::channel(16);
            let chunk = stream_chunk_reasoning_only(" 10 秒后见。");
            tokio::spawn(async move {
                tx.send(Ok(chunk)).await.ok();
            });
            Ok(rx)
        });
        let agent = make_agent(mock);

        let (tx, rx) = tokio::sync::mpsc::channel(16);
        drop(rx);
        agent
            .process_wake("session-1", StreamEventSender::new(tx), TurnKind::Notice)
            .await;

        let state = agent.state.read().await;
        assert_eq!(
            state.conversations_processed, 1,
            "reasoning-only 应直接正常结束（计入成功）"
        );
        assert_eq!(
            call.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "loop 内部空响应重试一次，process_wake 不再整轮重试"
        );
    }

    #[tokio::test]
    async fn test_prepare_wake_context_requires_report_on_failure() {
        // 回归保护：后台任务失败时唤醒指令必须要求模型汇报（ADR-013
        // shouldReply = allComplete || isTaskFailure——失败唤醒的目的就是
        // 让主 agent 知情并继续处理）。此前指令允许空输出，模型在失败
        // 场景下选择沉默，主 agent 无反馈（"任务失败但没通知"类问题）。
        let agent = make_agent(MockChatService::new());
        // 注入一个失败的后台任务
        let id = agent
            .background_tasks
            .register(
                crate::agent::background::TaskKind::Delegate,
                "测试任务".to_string(),
                "session-1".to_string(),
                0,
                None,
            )
            .await;
        agent
            .background_tasks
            .fail(&id, "mock 失败".to_string())
            .await;

        let state = agent.load_and_build_state("session-1").await.unwrap();
        let messages = agent.prepare_wake_context(&state, "session-1").await;
        let last = messages.last().expect("唤醒指令应存在");
        assert_eq!(last.role, MessageRole::System);
        assert!(
            last.content.contains("必须向用户汇报失败情况"),
            "失败场景唤醒指令必须要求汇报，实际：{}",
            last.content
        );
        assert!(
            !last.content.contains("直接输出空文本结束本轮"),
            "失败场景不得允许空输出，实际：{}",
            last.content
        );
    }

    #[tokio::test]
    async fn test_prepare_wake_context_requires_output_on_success() {
        // 全部成功时唤醒指令也必须要求模型输出汇总（用户期望：通知后
        // LLM 输出结果摘要——此前允许空输出，模型在完成场景下选择沉默，
        // 前端只看到通知看不到汇总，交互断裂）
        let agent = make_agent(MockChatService::new());

        let state = agent.load_and_build_state("session-1").await.unwrap();
        let messages = agent.prepare_wake_context(&state, "session-1").await;
        let last = messages.last().expect("唤醒指令应存在");
        assert!(
            last.content.contains("必须向用户输出汇总"),
            "无失败时也必须输出汇总，实际：{}",
            last.content
        );
        assert!(
            !last.content.contains("直接输出空文本结束本轮"),
            "完成场景不得允许空输出，实际：{}",
            last.content
        );
    }

    /// T1-2（主回归）：失败判定必须**限定本会话 + 时间窗**。
    ///
    /// 判别力：旧实现扫全量跨会话注册表且不看时间——任一会话、任一 3 天内
    /// （TTL 未清）的历史失败都会命中。
    #[test]
    fn test_fresh_failure_predicate_scopes_session_and_time() {
        let now = 1_700_000_000_000_i64;
        let hour = 60 * 60 * 1000;

        assert!(
            is_fresh_failure("s1", "s1", true, Some(now), now),
            "本会话新失败应命中"
        );
        assert!(
            !is_fresh_failure("s1", "s2", true, Some(now), now),
            "其他会话的失败不得影响本会话（T1-2：旧实现跨会话）"
        );
        assert!(
            !is_fresh_failure("s1", "s1", true, Some(now - 3 * 24 * hour), now),
            "3 天历史失败不得命中（T1-2：旧实现吃 TTL 内全部终态）"
        );
        assert!(
            !is_fresh_failure("s1", "s1", false, Some(now), now),
            "非失败任务不命中"
        );
        assert!(
            !is_fresh_failure("s1", "s1", true, None, now),
            "无完成时间（异常数据）保守不命中"
        );
    }

    /// T1-2：其他会话的失败不得把本会话唤醒指令推进失败分支。
    #[tokio::test]
    async fn test_prepare_wake_context_ignores_other_session_failures() {
        let agent = make_agent(MockChatService::new());
        let id = agent
            .background_tasks
            .register(
                crate::agent::background::TaskKind::Delegate,
                "别的会话任务".to_string(),
                "session-other".to_string(),
                0,
                None,
            )
            .await;
        agent
            .background_tasks
            .fail(&id, "mock 失败".to_string())
            .await;

        let state = agent.load_and_build_state("session-1").await.unwrap();
        let messages = agent.prepare_wake_context(&state, "session-1").await;
        let last = messages.last().expect("唤醒指令应存在");
        assert!(
            last.content.contains("必须向用户输出汇总"),
            "其他会话的失败不得进入失败分支（T1-2），实际：{}",
            last.content
        );
    }

    #[tokio::test]
    async fn test_process_wake_retries_then_gives_up() {
        // 失败重试 3 次后静默放弃（ADR-013：重试 2 次后降级），不 panic、不记成功
        let mut mock = MockChatService::new();
        mock.expect_chat_completion_stream()
            .times(3)
            .returning(|_| Err(TianyanError::Custom("mock: LLM 不可用".to_string())));
        let agent = make_agent(mock);
        let (tx, rx) = tokio::sync::mpsc::channel(16);
        drop(rx);
        agent
            .process_wake("session-1", StreamEventSender::new(tx), TurnKind::Notice)
            .await;

        let state = agent.state.read().await;
        assert_eq!(state.conversations_processed, 0, "失败重试后不记成功");
    }

    #[tokio::test]
    async fn test_process_wake_streams_events_while_running() {
        // 回归保护：唤醒轮事件必须在**轮进行中**流出（而非积压到轮结束）。
        // 此前转发器先 await 整个 process_wake 再取 rx：输出积压到轮结束
        // 才转发，超过通道缓冲（100）还会死锁（发送端等消费、转发器等轮
        // 结束）——用户报告"后台命令完成后好久没有输出，退出重进才看到"。
        // 本测试：mock 发送第一个 chunk 后阻塞（等信号），消费端必须在轮
        // 结束前收到该 chunk（证明流式实时性）。
        let mut mock = MockChatService::new();
        mock.expect_chat_completion_stream().returning(|_| {
            let (tx, rx) = tokio::sync::mpsc::channel(16);
            tokio::spawn(async move {
                // 第一个 chunk：立即可见；第二个 chunk 前挂起（模拟长轮）
                tx.send(Ok(stream_chunk_finish(""))).await.ok();
                // 挂起等待（不发送更多）——轮不结束，消费端仍应收到首 chunk
                tokio::time::sleep(Duration::from_secs(2)).await;
            });
            Ok(rx)
        });
        let agent = make_agent(mock);

        let (tx, mut rx) = tokio::sync::mpsc::channel(16);
        let handle = tokio::spawn(async move {
            agent
                .process_wake("session-1", StreamEventSender::new(tx), TurnKind::Notice)
                .await;
        });

        // 轮仍在进行（handle 未完成）：消费端必须能在 1s 内收到事件
        // （证明事件在轮进行中实时流出，而非积压到轮结束）。
        let chunk = tokio::time::timeout(Duration::from_secs(1), rx.recv())
            .await
            .expect("唤醒轮事件应在轮进行中到达（1s 内）");
        assert!(chunk.is_some(), "应收到流式事件");
        assert!(!handle.is_finished(), "此时唤醒轮应仍在进行中（未结束）");

        handle.await.ok();
    }

    #[tokio::test]
    async fn test_wake_forwarder_delivers_events_while_turn_running() {
        // 端到端回归：`AgentWakeForwarder::wake`（任务完成信号的真实入口）
        // 经统一转发器（spawn_stream_forwarder）把事件送达，且**在轮进行中**
        // 即到达。此前 `wake` 先 await 整个 process_wake 再取 rx——输出积压
        // 到轮结束才转发，超过通道缓冲还会死锁（1151680，用户报告"后台命令
        // 完成后好久没有输出，退出重进才看到"）。本测试锁死该路径：
        // 转发器注入 → 轮进行中消费端必须收到事件。
        use crate::agent::stream_forward::{spawn_stream_forwarder, StreamEventDeliver};
        use std::sync::Mutex as StdMutex;

        struct Collect(StdMutex<usize>);
        #[async_trait::async_trait]
        impl StreamEventDeliver for Collect {
            async fn deliver(&self, _sid: &str, _event: serde_json::Value) {
                *self.0.lock().unwrap() += 1;
            }
        }

        let mut mock = MockChatService::new();
        mock.expect_chat_completion_stream().returning(|_| {
            let (tx, rx) = tokio::sync::mpsc::channel(16);
            tokio::spawn(async move {
                // 首 chunk 立即可见；随后挂起（模拟长轮——轮不结束）
                tx.send(Ok(stream_chunk_finish("汇总中"))).await.ok();
                tokio::time::sleep(Duration::from_secs(2)).await;
            });
            Ok(rx)
        });
        let agent = make_agent(mock);
        let collect = Arc::new(Collect(StdMutex::new(0)));

        // 模拟 wake 入口：转发器先建（通道即消费），sender 交给轮。
        let mapper: StreamEventMapper =
            Arc::new(|_sid, chunk| Some(serde_json::json!({ "delta": chunk.delta })));
        let (sender, forward_handle) = spawn_stream_forwarder("session-1", mapper, collect.clone());
        let turn = tokio::spawn(async move {
            agent
                .process_wake("session-1", sender, TurnKind::Notice)
                .await;
        });

        // 轮仍在进行：送达计数应在 1s 内增长（证明事件实时流出，未积压）
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while *collect.0.lock().unwrap() == 0 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            *collect.0.lock().unwrap() > 0,
            "唤醒轮事件应在轮进行中送达（1s 内）——转发器必须建通道即消费"
        );
        assert!(!turn.is_finished(), "此时唤醒轮应仍在进行中（未结束）");

        turn.await.ok();
        let _ = forward_handle.await;
    }

    // ── ADR-040：回退 / 重做的排他写事务 ─────────────────────────────

    /// 构造带**真实会话存储 + 工作集 + 工作区快照**的 Agent（ADR-040 测试专用）。
    ///
    /// 与 `make_agent_with_working_sets` 的两点差异：①`session_manager` 是真实
    /// 持久化管理器（回退阶段 A 需读链定位锚点）；②装配 `snapshot_manager` 与
    /// 全局工作目录（文件回退）。
    fn make_agent_for_rollback(
        store: Arc<crate::session::store::SessionStore>,
        workdir: Option<PathBuf>,
        snapshot_root: Option<PathBuf>,
    ) -> Agent {
        let snapshot_manager = match (workdir.clone(), snapshot_root) {
            (Some(wd), Some(root)) => Some(Arc::new(SnapshotManager::new(root, wd))),
            _ => None,
        };
        let vfs = Arc::new(MockVfs::new());
        let retriever = Arc::new(DualLayerRetriever::new(
            vfs.clone() as Arc<dyn VirtualFileSystem>
        ));
        let compressor = Arc::new(TokioMutex::new(ContextCompressor::new(
            Arc::new(MockChatService::new()),
            CompressionConfig::default(),
        )));
        let context_pipeline = ContextPipeline::new(
            vfs.clone() as Arc<dyn VirtualFileSystem>,
            retriever,
            compressor,
            10,
            5,
        );
        let session_manager: Arc<dyn SessionManager> =
            Arc::new(crate::session::PersistentSessionManager::new(store.clone()));
        let agent_loop = AgentLoop::new(
            Arc::new(MockChatService::new()),
            ToolRegistry::new(SecurityPolicy::default()),
            session_manager.clone(),
            AgentLoopConfig { max_turns: 5 },
        );
        Agent::new(
            "test-model".to_string(),
            Arc::new(context_pipeline),
            AgentMetrics::new(),
            agent_loop,
            session_manager,
            snapshot_manager,
            workdir,
            WorkingSetRegistry::new(Some(store)),
        )
    }

    /// 建链 [u0, a1, u2, a3]（返回各消息 ID，索引即链上位置）。
    async fn seed_rollback_chain(store: &crate::session::store::SessionStore) -> Vec<String> {
        store
            .create("s1", &crate::session::SessionHeader::default())
            .await
            .unwrap();
        let msgs = [
            StructuredMessage::user("s1", "问题 0"),
            StructuredMessage::assistant("s1", "回答 1"),
            StructuredMessage::user("s1", "问题 2"),
            StructuredMessage::assistant("s1", "回答 3"),
        ];
        let mut ids = Vec::new();
        for m in msgs {
            ids.push(m.id.clone());
            store.append_message("s1", &m).await.unwrap();
        }
        ids
    }

    /// 删除对象库中的全部内容寻址对象（模拟"快照树在、对象缺失"的损坏）。
    fn remove_all_objects(root: &std::path::Path) {
        let objects = root.join("objects");
        let Ok(entries) = std::fs::read_dir(&objects) else {
            return;
        };
        for e in entries.flatten() {
            let path = e.path();
            if path.is_dir() {
                if let Ok(inner) = std::fs::read_dir(&path) {
                    for f in inner.flatten() {
                        std::fs::remove_file(f.path()).unwrap();
                    }
                }
            } else {
                std::fs::remove_file(path).unwrap();
            }
        }
    }

    /// ADR-040：回退 = 一把锁内「**先恢复文件、后截断链**」，结果完整回报
    /// （截断数 / 恢复文件数 / 工作目录），缓存与库同步推进。
    #[tokio::test]
    async fn test_rollback_restores_files_then_truncates_chain() {
        let dir = tempfile::tempdir().unwrap();
        let workdir = dir.path().join("work");
        let snap_root = dir.path().join("snapshots");
        std::fs::create_dir_all(&workdir).unwrap();
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = crate::session::store::SessionStore::new(db).unwrap();
        let agent = make_agent_for_rollback(store.clone(), Some(workdir.clone()), Some(snap_root));

        let ids = seed_rollback_chain(&store).await;
        // 锚点（问题 2）处理**前**的工作区 v1 → 处理中变 v2（回退后应回到 v1）
        std::fs::write(workdir.join("a.txt"), "v1").unwrap();
        agent
            .snapshot_manager
            .as_ref()
            .unwrap()
            .capture("s1", &ids[2])
            .await
            .unwrap();
        // 与 v1 等长会撞上"mtime/size 短路"漏检（size 相同）→ 用不同长度加固测试前提
        std::fs::write(workdir.join("a.txt"), "v2-changed").unwrap();

        let outcome = agent.rollback_to("s1", &ids[2]).await.unwrap();
        assert_eq!(outcome.truncated, 2, "锚点及其后的 2 条被截断");
        assert_eq!(outcome.workdir, Some(workdir.display().to_string()));
        assert_eq!(outcome.restored_files, 1, "a.txt 回到锚点快照内容");
        // 文件已回退（先文件）
        assert_eq!(
            std::fs::read_to_string(workdir.join("a.txt")).unwrap(),
            "v1"
        );
        // 链已截断（后链）+ 缓存与库一致
        let (_, chain) = store.load("s1").await.unwrap().unwrap();
        assert_eq!(chain.len(), 2);
        let ws = agent.working_sets.get("s1").await.unwrap();
        assert_eq!(ws.last_seq(), 1, "工作集库尾随截断前移");
        assert_eq!(ws.message_count().await, 2, "缓存不残留被截断消息");
    }

    /// ADR-040 全或无：文件恢复失败（快照对象缺失）→ **链不截断**，
    /// 「消息回退了、文件没回退」的半成品在结构上不可能出现。
    #[tokio::test]
    async fn test_rollback_all_or_nothing_when_snapshot_object_missing() {
        let dir = tempfile::tempdir().unwrap();
        let workdir = dir.path().join("work");
        let snap_root = dir.path().join("snapshots");
        std::fs::create_dir_all(&workdir).unwrap();
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = crate::session::store::SessionStore::new(db).unwrap();
        let agent = make_agent_for_rollback(
            store.clone(),
            Some(workdir.clone()),
            Some(snap_root.clone()),
        );

        let ids = seed_rollback_chain(&store).await;
        std::fs::write(workdir.join("a.txt"), "v1").unwrap();
        agent
            .snapshot_manager
            .as_ref()
            .unwrap()
            .capture("s1", &ids[2])
            .await
            .unwrap();
        // 与 v1 等长会撞上"mtime/size 短路"漏检 → 用不同长度加固测试前提
        std::fs::write(workdir.join("a.txt"), "v2-changed").unwrap();
        // 破坏对象库：快照树仍在，但它引用的对象已缺失
        remove_all_objects(&snap_root);

        let err = agent
            .rollback_to("s1", &ids[2])
            .await
            .expect_err("对象缺失应中止回退");
        assert!(err.to_string().contains("对象缺失"), "{err}");
        let (_, chain) = store.load("s1").await.unwrap().unwrap();
        assert_eq!(chain.len(), 4, "文件恢复失败 → 链保持不动（全或无）");
        assert_eq!(
            agent.working_sets.get("s1").await.unwrap().last_seq(),
            3,
            "缓存也不动"
        );
    }

    /// ADR-040：未绑定工作区 → 仅回退消息，结果明确回报「文件未回退」。
    #[tokio::test]
    async fn test_rollback_without_workdir_only_truncates_messages() {
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = crate::session::store::SessionStore::new(db).unwrap();
        let agent = make_agent_for_rollback(store.clone(), None, None);

        let ids = seed_rollback_chain(&store).await;
        let outcome = agent.rollback_to("s1", &ids[2]).await.unwrap();
        assert_eq!(outcome.truncated, 2);
        assert_eq!(outcome.workdir, None, "未绑定工作区：文件未回退（须明示）");
        assert_eq!(outcome.restored_files, 0);
        assert_eq!(store.load("s1").await.unwrap().unwrap().1.len(), 2);
    }

    /// ADR-040：锚点消息不存在 → `not_found`（映射 404）且**不截断**。
    #[tokio::test]
    async fn test_rollback_unknown_message_not_found_keeps_chain() {
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = crate::session::store::SessionStore::new(db).unwrap();
        let agent = make_agent_for_rollback(store.clone(), None, None);

        seed_rollback_chain(&store).await;
        let err = agent
            .rollback_to("s1", "ghost")
            .await
            .expect_err("消息不存在");
        assert!(err.is_not_found(), "{err}");
        assert_eq!(store.load("s1").await.unwrap().unwrap().1.len(), 4);
    }

    /// ADR-040 判别力：回退**全程**持会话锁——旧实现只在「等轮 + 取消任务」
    /// 期间持锁，截断在锁外执行，窗口内新轮落库的消息被整表重写覆盖。
    /// 本测试放大事务耗时（数百文件）后持续尝试取锁：事务期间（起始阶段 A
    /// 的取消查询之外）不得取到 → 旧实现必红。
    #[tokio::test]
    async fn test_rollback_holds_session_lock_until_truncation_done() {
        let dir = tempfile::tempdir().unwrap();
        let workdir = dir.path().join("work");
        let snap_root = dir.path().join("snapshots");
        std::fs::create_dir_all(&workdir).unwrap();
        // 放大事务耗时：capture 全树哈希 + restore 差异都需要时间
        for i in 0..400 {
            std::fs::write(workdir.join(format!("f{i}.txt")), format!("内容 {i}")).unwrap();
        }
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = crate::session::store::SessionStore::new(db).unwrap();
        let agent = Arc::new(make_agent_for_rollback(
            store.clone(),
            Some(workdir.clone()),
            Some(snap_root),
        ));

        let ids = seed_rollback_chain(&store).await;
        agent
            .snapshot_manager
            .as_ref()
            .unwrap()
            .capture("s1", &ids[2])
            .await
            .unwrap();
        std::fs::write(workdir.join("f0.txt"), "改动").unwrap();

        let reg = agent.working_sets.clone();
        let runner = agent.clone();
        let anchor = ids[2].clone();
        let (done_tx, mut done_rx) = tokio::sync::oneshot::channel::<()>();
        let handle = tokio::spawn(async move {
            let r = runner.rollback_to("s1", &anchor).await;
            let _ = done_tx.send(());
            r
        });

        let start = Instant::now();
        // 阶段 A（锁外的锚点定位与任务取消查询）不持锁——给足裕度后开始判定
        const LOCK_FREE_WINDOW: Duration = Duration::from_millis(100);
        let mut violations = 0usize;
        loop {
            tokio::select! {
                _ = &mut done_rx => break,
                _ = tokio::time::sleep(Duration::from_millis(2)) => {
                    if let Some(guard) = reg.try_lock("s1").await {
                        drop(guard);
                        if start.elapsed() < LOCK_FREE_WINDOW {
                            continue;
                        }
                        // 可能是「回退刚结束、完成信号未到」——给它一个短暂窗口再判定
                        if tokio::time::timeout(Duration::from_millis(200), &mut done_rx)
                            .await
                            .is_err()
                        {
                            violations += 1;
                        } else {
                            break;
                        }
                    }
                }
            }
        }
        handle.await.unwrap().unwrap();
        assert_eq!(
            violations, 0,
            "回退事务期间会话锁不得释放（截断必须与文件恢复同锁——旧实现窗口在此）"
        );
    }
}
