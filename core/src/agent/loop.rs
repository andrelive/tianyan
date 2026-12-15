use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::agent::cancel::cancellable;
use crate::agent::tool_registry::ToolRegistry;
use crate::agent::types::{SessionTotals, StreamEventSender, ToolCallEvent};
use crate::common::error::TianyanError;
use crate::common::types::{FunctionCall, Message, MessageRole, StructuredMessage, TokenUsage};
use crate::common::types::{ToolCall, ToolCallType};
use crate::context::ContextAssembler;
use crate::context::ContextPort;
use crate::model::spec::ModelSpec;
use crate::model::types::ChatCompletionRequest;
use crate::model::ChatService;
use crate::model::SharedChatService;
use crate::observability::trace::TraceCollector;
use crate::observability::usage_log::UsageLog;
use crate::session::SessionManager;

/// Agent 循环配置。
#[derive(Debug, Clone)]
pub struct AgentLoopConfig {
    /// 单轮内的**步数**上限（一次 LLM 请求 = 一步）。
    ///
    /// ⚠️ 命名是历史包袱：字段与循环变量叫 `turn` / `max_turns`，语义却是「步」。
    /// 真正的「轮」在外层——`AgentCore::run_agent_turn`（用户输入/澄清回答）与
    /// `process_wake_locked`（压缩续跑、后台通知等唤醒轮）。改名属破坏性配置
    /// 变更（`[agent].max_turns` 用户可见），故保留字段名，只在文案上纠正。
    pub max_turns: usize,
}

impl Default for AgentLoopConfig {
    fn default() -> Self {
        Self { max_turns: 200 }
    }
}

/// 工具执行器（ADR-030：主 agent 与子代理同构的配置点）。
#[derive(Debug, Clone)]
pub enum ToolExecutorKind {
    /// 全局注册表（主 agent：审批可交互）。
    Global,
    /// 角色过滤（子代理：审批不交互，ADR-011——未授权操作拒绝并上报主 agent）。
    /// `role_tools` 为 Some 时白名单外工具不执行（合成错误回喂模型重试）。
    RoleFiltered {
        role_tools: Option<Vec<String>>,
        role_name: Option<String>,
    },
}

/// 单轮演进策略（ADR-030：主 agent 与子代理同构的配置点）。
///
/// 主 agent 用默认策略（全局注册表工具执行 + 索引 FTS + max_turns 报错）；
/// 子代理用委托策略（角色过滤工具执行 + 不索引 FTS（ADR-026）+ max_turns
/// 尽力返回最后输出）。
#[derive(Debug, Clone)]
pub struct TurnPolicy {
    /// 工具执行器。
    pub tool_executor: ToolExecutorKind,
    /// 持久化是否索引 FTS（子代理不索引，ADR-026：子会话不参与回忆检索）。
    pub persist_no_fts: bool,
    /// 达到 max_turns 时的行为：false = 报错（主 agent）；true = 返回最后
    /// 输出（子代理尽力而为，不因轮数上限丢失已完成的工作）。
    pub max_turns_graceful: bool,
    /// 请求构造的工具集（None = 全局注册表；Some = 过滤后的工具集——
    /// 子代理：角色白名单 + submit_result）。
    pub tools: Option<Vec<crate::model::types::ToolDefinition>>,
}

impl Default for TurnPolicy {
    fn default() -> Self {
        Self {
            tool_executor: ToolExecutorKind::Global,
            persist_no_fts: false,
            max_turns_graceful: false,
            tools: None,
        }
    }
}

/// Agent 循环结果。
#[derive(Debug, Clone)]
pub enum AgentLoopResult {
    /// 直接回答。
    Answer {
        /// 回答内容。
        content: String,
        /// Token 用量。
        total_tokens: TokenUsage,
        /// 最后一轮 LLM 调用的单轮用量（上下文占用语义：prompt_tokens 即
        /// 当前请求实际输入窗口；total_tokens 为跨轮累计，仅用于计费统计）。
        last_turn_usage: Option<TokenUsage>,
        /// 循环轮数。
        turns: usize,
        /// AgentLoop 已持久化的 StructuredMessage，coordinator 直接复用此消息加入状态，避免重复创建。
        persisted_message: Box<StructuredMessage>,
    },

    /// 循环被取消（客户端断开或服务关停）。
    Cancelled {
        /// Token 用量。
        total_tokens: TokenUsage,
        /// 最后一轮 LLM 调用的单轮用量（语义同 Answer）。
        last_turn_usage: Option<TokenUsage>,
        /// 已执行的循环轮数。
        turns: usize,
    },

    /// 达到 max_turns 且策略为尽力而为（ADR-030：子代理——不因轮数上限
    /// 丢失已完成的工作，返回最后输出；主 agent 策略为报错，不产生此变体）。
    MaxTurnsReached {
        /// 最后一条非空 assistant 输出（已持久化，调用方从会话读取完整消息）。
        content: String,
        /// Token 用量。
        total_tokens: TokenUsage,
        /// 最后一轮 LLM 调用的单轮用量。
        last_turn_usage: Option<TokenUsage>,
        /// 已执行的循环轮数。
        turns: usize,
    },
}

impl AgentLoopResult {
    /// 循环步数（一次 LLM 请求 + 其工具执行 = 一步）。
    ///
    /// 自动轮的「有进展」判据之一：`turns > 1` 说明本轮**执行过工具调用**
    /// （只有一步就收尾 = 模型只回了一句话，没有任何工具执行）。
    pub fn turns(&self) -> usize {
        match self {
            Self::Answer { turns, .. }
            | Self::Cancelled { turns, .. }
            | Self::MaxTurnsReached { turns, .. } => *turns,
        }
    }
}

// AgentLoopError replaced with TianyanError::Custom("agent_loop: ...")

/// 单轮迭代的回合级上下文。
///
/// 收拢 `run` / `run_stream` 两条路径中逐轮演进的可变状态，
/// 使 [`AgentLoop::handle_llm_response`] 只需一个数据入口，
/// 后续新增回合级状态（如流式缓冲）无需再改函数签名。
struct TurnContext<'a> {
    /// 当前会话 ID。
    session_id: &'a str,
    /// 上一条已持久化消息的 ID（消息链父节点）。
    current_parent_id: &'a mut Option<String>,
    /// 全轮累计 token 用量。
    total_tokens: &'a mut TokenUsage,
    /// 内存中的消息历史。
    messages: &'a mut Vec<Message>,
    /// 流式事件发送器（非流式路径为 None）。
    stream_sender: Option<&'a StreamEventSender>,
    /// 当前轮数（0 起）。
    turn: usize,
    /// 当前模型（持久化到消息 model_id，供实测输入按模型恢复）。
    model: &'a str,
}

/// 单轮响应获取步骤返回的 future（`run` / `run_stream` 传入 [`AgentLoop::run_turns`]）。
/// 输出为 [`TurnResult`]（含 finish_reason、实测输入与取消收尾标记）。
type TurnStep<'a> = Pin<Box<dyn Future<Output = Result<TurnResult, TianyanError>> + Send + 'a>>;

/// 单轮模型响应结果 `(assistant_msg, usage, finish_reason, 实测输入, 取消收尾)`。
///
/// `run` / `run_stream` 的 step 产出与 [`AgentLoop::run_turns`] 归约共用同一形式；
/// 提炼为别名以消除复杂元组的内联重复。
/// 第三元素为模型响应的 finish_reason；第四元素为更新后的实测输入
/// （`(model, prompt_tokens)`，供下一轮动态 max_tokens 校准）；
/// 第五元素为取消收尾标记（true = 流式接收中检测到取消：tool_calls 已丢弃、
/// 消息需落库后终止轮次——见 [`AgentLoop::finalize_streamed_turn`]）。
/// 第六元素为请求性能（TTFT/总耗时；非流式路径为 None——无首 token 语义）。
type TurnResult = (
    Message,
    Option<TokenUsage>,
    Option<String>,
    Option<(String, usize)>,
    bool,
    Option<crate::agent::types::RequestPerf>,
);

/// 流式单轮 chunk 累积结果（`run_stream` 路径内部用）。
///
/// 收敛「接收 chunk → 累积正文/推理/工具调用」过程的全部可变状态，
/// 使累积循环与结果组装（[`AgentLoop::finalize_streamed_turn`]）解耦。
struct StreamAccum {
    /// 已累积的正文增量。
    content: String,
    /// 已累积的推理（思考）增量。
    reasoning: String,
    /// 按 index 累积的工具调用增量 `(id, name, arguments)`。
    tool_calls: std::collections::BTreeMap<usize, (String, String, String)>,
    /// 流式 usage（网关未返回时为 None，交由组装阶段估算）。
    usage: Option<TokenUsage>,
    /// 流式接收错误（中断）。
    stream_error: Option<String>,
    /// finish_reason（最终 chunk 携带；None 表示未到达）。
    finish_reason: Option<String>,
    /// 本轮实测输入（usage 到达时更新）。
    updated_input: Option<(String, usize)>,
    /// 取消收尾标记（chunk 循环内检测到取消置位；累积保留、tool_calls 丢弃）。
    cancelled: bool,
    /// 请求性能（TTFT / 总耗时；请求发出时起算）。
    perf: crate::agent::types::RequestPerf,
}

/// Agent 迭代循环。
#[derive(Clone)]
pub struct AgentLoop {
    model_service: Arc<dyn ChatService>,
    tool_registry: ToolRegistry,
    session_manager: Arc<dyn SessionManager>,
    config: AgentLoopConfig,
    /// 结构化 Trace 收集器（G6；None 时不记录轮 span）。
    trace: Option<Arc<TraceCollector>>,
    /// 当前聊天模型的上下文规格（T5；由 AgentBuilder 注入，供请求构造/压缩联动使用）。
    pub(crate) chat_spec: Option<ModelSpec>,
    /// LLM 用量日志（token 统计：每轮调用落库；None 时不记录）。
    usage_log: Option<Arc<UsageLog>>,
    /// model → provider 映射（配置注入；用量日志的 provider 维度）。
    provider_by_model: HashMap<String, String>,
    /// 全局默认聊天提供商（会话未选择时实际路由的 provider；用量日志兜底）。
    default_chat_provider: Option<String>,
    /// 每 provider 的聊天客户端（会话级模型选择路由；空 = 全部走 `model_service`）。
    chat_clients: HashMap<String, SharedChatService>,
    /// 单轮演进策略（ADR-030：主 agent 默认；子代理委托策略）。
    turn_policy: TurnPolicy,
    /// 轮边界压缩器（**子代理专用**；主 agent 的压缩在 `Agent::run_agent_turn` 的轮末）。
    ///
    /// 为什么子代理需要它：子代理走 `run_stream` 直连，不经过 `Agent::run_agent_turn`
    /// /`process_wake`——那两个函数才是主 agent 压缩的挂载点。而子代理跑长委托时
    /// 工具结果一路堆下去，撞到窗口时**上游直接 400**、任务失败（不是"变慢"）。
    /// 轮边界是唯一能安全改写 `messages` 的时刻：工具对必须完整。
    compressor: Option<Arc<dyn ContextPort>>,
}

impl AgentLoop {
    /// 创建新的 AgentLoop。
    pub fn new(
        model_service: Arc<dyn ChatService>,
        tool_registry: ToolRegistry,
        session_manager: Arc<dyn SessionManager>,
        config: AgentLoopConfig,
    ) -> Self {
        Self {
            model_service,
            tool_registry,
            session_manager,
            config,
            trace: None,
            chat_spec: None,
            usage_log: None,
            provider_by_model: HashMap::new(),
            default_chat_provider: None,
            chat_clients: HashMap::new(),
            turn_policy: TurnPolicy::default(),
            compressor: None,
        }
    }

    /// 装配轮边界压缩器（子代理路径使用；不装 = 不压缩，主 agent 保持现状）。
    pub fn with_compressor(mut self, compressor: Arc<dyn ContextPort>) -> Self {
        self.compressor = Some(compressor);
        self
    }

    /// 设置单轮演进策略（ADR-030：主 agent 默认；子代理委托策略）。
    pub fn with_turn_policy(mut self, policy: TurnPolicy) -> Self {
        self.turn_policy = policy;
        self
    }

    /// 设置聊天模型上下文规格（T5：由 AgentBuilder 从模型配置注入；None 时走默认窗口）。
    pub fn with_chat_spec(mut self, spec: Option<ModelSpec>) -> Self {
        self.chat_spec = spec;
        self
    }

    /// 设置结构化 Trace 收集器（G6：轮次 span 记录；None 时不记录）。
    pub fn with_trace_collector(mut self, collector: Arc<TraceCollector>) -> Self {
        self.trace = Some(collector);
        self
    }

    /// 设置 LLM 用量日志（token 统计；None 时不记录）。
    pub fn with_usage_log(mut self, log: Arc<UsageLog>) -> Self {
        self.usage_log = Some(log);
        self
    }

    /// 设置 model → provider 映射（用量日志的 provider 维度；
    /// 空表时回落 model 名前缀推导）。
    pub fn with_provider_by_model(mut self, map: HashMap<String, String>) -> Self {
        self.provider_by_model = map;
        self
    }

    /// 设置全局默认聊天提供商（用量日志 provider 维度兜底；会话未选择时使用）。
    pub fn with_default_chat_provider(mut self, provider: Option<String>) -> Self {
        self.default_chat_provider = provider;
        self
    }

    /// 设置每 provider 的聊天客户端（会话级模型选择路由；空 = 禁用路由）。
    pub fn with_chat_clients(mut self, clients: HashMap<String, SharedChatService>) -> Self {
        self.chat_clients = clients;
        self
    }

    /// 获取工具注册表引用。
    pub fn tool_registry(&self) -> &ToolRegistry {
        &self.tool_registry
    }

    /// 会话图片加载器（ADR-050）：`{data_dir}/session_images`；未注入数据目录 → `None`。
    ///
    /// 工具循环在一轮内直接复用消息 Vec（工具结果 `push` 后立刻作为下一次请求），
    /// **不经过** `assemble` 的组装期加载——所以工具结果在入 Vec 前要在这里补一次
    /// 图片，否则模型在看到该结果的那一轮根本看不到图（只能再调一次工具或绕路猜）。
    fn session_images(&self) -> Option<crate::context::SessionImages> {
        let dir = self.tool_registry().data_dir.as_ref()?;
        Some(crate::context::SessionImages::new(
            dir.join(crate::executor::image::SESSION_IMAGES_DIR),
        ))
    }

    /// 轮边界增量注入（ADR-035 §4，**取代 T1-23 的通知投递水位**）。
    ///
    /// 判定「读到哪了」的唯一依据是**推导值**：`ws.last_seq() > ws.last_consumed_seq()`
    /// ——轮内自己产生的消息（assistant / 工具结果）落库与上下文同步推进，不会
    /// 误判；只有**异步写入**（后台任务通知）会让工作集段尾跑到消费水位前面。
    /// 因此不需要旁路水位：`notice_delivered` / `NOTICE_WATERMARK_INIT` / 唤醒轮
    /// 组装前后的水位配对全部删除（T1-24 的重放形态随之机制性消失）。
    ///
    /// 返回 `true` = 已注入增量（调用方在收尾点应**再跑一轮**）；`false` = 无新
    /// 消息（可收尾）。未装配工作集（测试桩）时恒为 `false`。
    pub(crate) async fn inject_pending_if_any(
        &self,
        messages: &mut Vec<Message>,
        session_id: &str,
    ) -> bool {
        let Some(reg) = self.tool_registry.working_sets.as_ref() else {
            return false; // 未装配工作集（测试桩）：无增量来源
        };
        let Some(ws) = reg.get(session_id).await else {
            return false; // 该会话尚未经工作集加载
        };
        if !ws.has_unconsumed() {
            return false;
        }
        let delta = ws.delta_since(ws.last_consumed_seq()).await;
        let mut appended = 0usize;
        // 本次注入的通知里最靠后的 seq：这里只**记账**「已交付候选」，真正的确认在
        // `Agent::finish_turn`（轮成功收尾才前推水位；取消 / 失败丢弃 → at-least-once）。
        let mut delivered_upto: Option<i64> = None;
        for (seq, msg) in &delta {
            if crate::agent::background::is_event_notice(msg) {
                messages.push(Message::system(crate::agent::background::message_text(msg)));
                appended += 1;
                delivered_upto = Some(delivered_upto.map_or(*seq, |v: i64| v.max(*seq)));
            }
            // 非通知消息同样标记已消费（无需注入，但已处理到）
            ws.mark_consumed(*seq);
        }
        if let Some(upto) = delivered_upto {
            // 只**记账**，不动持久水位：确认交付发生在轮的收尾
            // （`Agent::finish_turn`）；取消 / 失败则丢弃记账 → 通知下次重新投递。
            //
            // 注入即前推水位，会让「注入之后、请求返回之前」被取消的那条通知被永久
            // 当成已交付——这正是 at-most-once 的丢消息通道（2026-12-14 复盘 §7.7）。
            ws.note_notice_injected(upto);
        }
        if appended > 0 {
            tracing::info!(
                session = %session_id,
                appended,
                "轮边界注入新消息（ADR-035）"
            );
        }
        appended > 0
    }

    /// 轮收尾补唤醒（ADR-035 §4）：若仍有**未交付的通知**（如 loop 因轮数上限退出时
    /// 落库的通知）→ 请求一次唤醒。是否真的起一轮由幂等入口判定
    /// （`AgentWakeForwarder` 的 `try_lock` + `has_pending_notice`）。
    ///
    /// 判据是 `has_pending_notice()`（只看 `session_meta.notice_cursor` 之后的
    /// **通知类**消息），**不是** `has_unconsumed()`（库尾 > 读水位）。后者把本轮
    /// 自己写的 assistant / tool 也算「有未读」——于是每次正常收尾都判「有事要办」，
    /// 150ms 后请求唤醒，唤醒轮结束再判再唤醒：2026-12-14 实测 41 次唤醒轮 vs
    /// 20 次用户轮，其中大部分是这条误判。
    ///
    pub(crate) async fn wake_if_pending_notices(&self, session_id: &str) {
        let has_pending = match self.tool_registry.working_sets.as_ref() {
            Some(reg) => match reg.get(session_id).await {
                Some(ws) => ws.has_pending_notice().await,
                None => false,
            },
            // 未装配工作集（测试桩）：保持旧行为（请求唤醒，不自行判定）
            None => true,
        };
        if !has_pending {
            return;
        }
        // ⚠️ 本方法在**轮内**被调用（`run_agent_turn` / `process_wake_locked` 全程持有
        // 会话排他锁），而真正的唤醒入口 `AgentWakeForwarder::wake` 第一步就是
        // `turn_try_lock` —— 同一把锁，**必然拿不到**，于是它打印一句 debug 就返回。
        // 也就是说：在这里同步 `request_wake` 是**空操作**。
        //
        // 失败形态（用户实测「后台任务执行完却没有汇总」，多次、间歇）：
        //   轮内最后一个 `inject_pending_if_any` 已经检查过（没看到通知）
        //   → 后台任务完成、通知落进工作集
        //   → 轮收尾走到这里，`has_unconsumed == true`，同步唤醒却被自己的锁挡掉
        //   → 轮退出放锁后，**没有任何人再唤醒**：通知躺在库里，直到用户下次发消息。
        //
        // 所以必须延后到放锁之后再请求。三次递增重试覆盖「收尾还有落库/事件/压缩续跑
        // 等收尾工作」的耗时；幂等由 `AgentWakeForwarder` 双重保证——`turn_try_lock`
        // 拒绝重复 loop，`has_pending_notice` 拒绝已交付的空转轮。若期间用户发了一轮
        // 并消化了通知，后续重试会因「无待交付通知」自行退出。
        let tasks = self.tool_registry.background_tasks.clone();
        let sid = session_id.to_string();
        tokio::spawn(async move {
            for delay_ms in [150u64, 500, 1500] {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
                tasks.request_wake(&sid).await;
            }
        });
    }

    /// `run_turns` 的收尾包装（T1-23）：轮结束后检查是否有未投递事件通知
    /// （有 → 补一轮唤醒；由 `AgentWakeForwarder` 再判水位失效）。
    #[allow(clippy::too_many_arguments)]
    async fn run_turns_with_notice_check<F>(
        &self,
        messages: &mut Vec<Message>,
        stream_sender: Option<&StreamEventSender>,
        session_id: &str,
        initial_parent_id: Option<&str>,
        model: &str,
        cancel: Option<&AtomicBool>,
        provider: Option<String>,
        step: F,
    ) -> Result<AgentLoopResult, TianyanError>
    where
        F: for<'a> FnMut(
            &'a AgentLoop,
            &'a str,
            Option<&'a StreamEventSender>,
            Vec<Message>,
            Option<&'a AtomicBool>,
            Option<(String, usize)>,
        ) -> TurnStep<'a>,
    {
        let result = self
            .run_turns(
                messages,
                stream_sender,
                session_id,
                initial_parent_id,
                model,
                cancel,
                provider,
                step,
            )
            .await;
        // 用户显式停止（或服务关停置位）之后**不得**补唤醒。
        //
        // 取消的轮往往在「还没走到轮边界注入」的位置就退出了，收尾时
        // `ws.has_unconsumed()` 必然为真 → `wake_if_pending_notices` 延后 150ms
        // 请求唤醒 → 唤醒轮接手继续干活。对用户来说这不是「停止成功」，而是一条
        // 看不出区别的新轮（同一会话、同一套渲染）：他刚点掉「思考过程 + grep」，
        // 一秒后又是同样的步骤，只能再点一次；再取消、再补唤醒……
        // （2026-12-14 实测：`AgentLoop 被取消` 在 6 秒内出现三次，界面像在思考。）
        //
        // 未消费的通知不会丢：它们留在库里，用户下次发言时由轮边界的
        // `inject_pending_if_any` 自然消费。
        if Self::is_cancelled(cancel) {
            return result;
        }
        self.wake_if_pending_notices(session_id).await;
        result
    }

    /// 取消标志检查（None 视为未取消）。
    fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
        cancel.map(|c| c.load(Ordering::Relaxed)).unwrap_or(false)
    }

    /// 构造本轮 LLM 请求（`run` / `run_stream` 共用，消除两条路径的重复）。
    ///
    /// 统一处理：T6 动态 max_tokens → 思考强度 → 流式开关 → 会话填充
    /// （ADR-046：`session_id` 作动态请求头求值输入，如 opencode 的
    /// `x-opencode-session`）。
    /// 动态 max_tokens：优先上次请求实测输入（usage.prompt_tokens，由
    /// `run_turns` 从会话消息恢复并逐轮更新——重启后不退回估算），
    /// 无实测时退化为 TokenEstimator 估算；预算不足 1024 时提前报错
    /// （不发送请求），交由压缩链路在后续轮次恢复。
    async fn prepare_request(
        &self,
        model: &str,
        msgs: &[Message],
        stream: bool,
        thinking_effort: Option<String>,
        last_input_usage: Option<(String, usize)>,
        session_id: &str,
    ) -> Result<ChatCompletionRequest, TianyanError> {
        // ADR-030：工具集按策略——主 agent 全局注册表；子代理过滤集
        // （角色白名单 + submit_result）
        let tools = match &self.turn_policy.tools {
            Some(t) => t.clone(),
            None => self.tool_registry.definitions().await,
        };

        let max_tokens = self.chat_spec.and_then(|spec| {
            // 实测输入：run_turns 从会话消息恢复 + 逐轮更新（model 一致才复用）
            let measured = last_input_usage
                .as_ref()
                .filter(|(m, _)| m == model)
                .map(|(_, tokens)| *tokens);
            let input_est = measured.unwrap_or_else(|| {
                crate::common::token_estimator::TokenEstimator::new().estimate_messages(msgs)
            });
            let max = crate::model::spec::dynamic_max_tokens(&spec, measured, msgs);
            tracing::debug!(
                model = %model,
                max_tokens = ?max,
                input_est,
                "agent_loop: 动态 max_tokens"
            );
            max
        });

        let mut request = ChatCompletionRequest::new(model, msgs.to_vec())
            .with_tools(tools)
            .with_session_id(session_id);
        if stream {
            request = request.with_stream(true);
        }
        if let Some(t) = thinking_effort {
            request = request.with_thinking_effort(t);
        }
        if let Some(n) = max_tokens {
            request = request.with_max_tokens(n);
        } else if self.chat_spec.is_some() {
            return Err(TianyanError::Custom(
                "agent_loop: 上下文预算不足（不足 1024 tokens），将由压缩链路在后续轮次恢复"
                    .to_string(),
            ));
        }
        Ok(request)
    }

    /// 运行迭代循环直到回答或追问（非流式）。
    ///
    /// `cancel` 为 `Some` 时，每轮开始前检查取消标志；被取消返回
    /// [`AgentLoopResult::Cancelled`]（而非错误），调用方可区分"用户取消"与"失败"。
    /// `provider` 为本轮模型选择的路由提供商（`None` = 默认客户端）；
    /// 未装配对应客户端时回落默认服务。
    /// 流式事件（思考/工具卡片）由 [`Self::run_stream`] 承担，本路径不携带 sender。
    #[allow(clippy::too_many_arguments)]
    pub async fn run(
        &self,
        messages: &mut Vec<Message>,
        session_id: &str,
        initial_parent_id: Option<&str>,
        model: &str,
        cancel: Option<&AtomicBool>,
        thinking_effort: Option<String>,
        provider: Option<String>,
    ) -> Result<AgentLoopResult, TianyanError> {
        self.run_turns_with_notice_check(
            messages,
            None,
            session_id,
            initial_parent_id,
            model,
            cancel,
            provider.clone(),
            |this, model, _sender, msgs, cancel, last_input_usage| {
                // FnMut 闭包按值捕获 thinking_effort/provider，每次调用 clone 供本轮使用
                let thinking_effort = thinking_effort.clone();
                let provider = provider.clone();
                let session_id = session_id.to_string();
                Box::pin(async move {
                    let request = this
                        .prepare_request(
                            model,
                            &msgs,
                            false,
                            thinking_effort,
                            last_input_usage,
                            &session_id,
                        )
                        .await?;

                    // 请求阶段可取消（结构性取消）：非流式路径同样覆盖——
                    // 取消先到 → `chat_completion` future 被 drop（在途 HTTP
                    // 请求 / 退避重试终止）。服务按会话级模型选择路由（未选择
                    // 时回落默认客户端）。
                    let response = cancellable(
                        cancel,
                        this.service_for(provider.as_deref())
                            .chat_completion(request),
                    )
                    .await
                    .ok_or_else(|| TianyanError::Custom("agent_loop: 任务已取消".to_string()))?
                    .map_err(|e| {
                        TianyanError::Custom(format!("agent_loop: LLM 调用失败：{}", e))
                    })?;

                    // T6：记录本次实测输入，供下一轮动态 max_tokens 校准（随返回值更新）。
                    let updated_input = Some((model.to_string(), response.usage.prompt_tokens));
                    let turn_usage = response.usage;
                    let finish_reason = response
                        .choices
                        .first()
                        .and_then(|c| c.finish_reason.clone());
                    let choice =
                        response
                            .choices
                            .into_iter()
                            .next()
                            .ok_or(TianyanError::Custom(
                                "agent_loop: LLM 返回空响应".to_string(),
                            ))?;

                    Ok((
                        choice.message,
                        Some(turn_usage),
                        finish_reason,
                        updated_input,
                        false,
                        None,
                    ))
                })
            },
        )
        .await
    }

    /// 运行迭代循环（流式），将 LLM 文本增量实时推送到前端。
    ///
    /// 与 [`run`] 的区别：每个 LLM 调用使用 `chat_completion_stream`，
    /// 文本 delta 通过 `stream_sender` 逐 token 发送，实现打字机效果。
    /// tool call 检测和执行仍为非流式（在完整消息累积后处理）。
    /// `cancel` 为 `Some` 时，chunk 接收循环与轮次边界都会检查取消标志。
    /// `provider` 为本轮模型选择的路由提供商（`None` = 默认客户端）。
    #[allow(clippy::too_many_arguments)]
    pub async fn run_stream(
        &self,
        messages: &mut Vec<Message>,
        stream_sender: StreamEventSender,
        session_id: &str,
        initial_parent_id: Option<&str>,
        model: &str,
        cancel: Option<&AtomicBool>,
        thinking_effort: Option<String>,
        provider: Option<String>,
    ) -> Result<AgentLoopResult, TianyanError> {
        self.run_turns_with_notice_check(
            messages,
            Some(&stream_sender),
            session_id,
            initial_parent_id,
            model,
            cancel,
            provider.clone(),
            |this, model, sender, msgs, cancel, last_input_usage| {
                // FnMut 闭包按值捕获 thinking_effort/provider，每次调用 clone 供本轮使用
                let thinking_effort = thinking_effort.clone();
                let provider = provider.clone();
                let session_id = session_id.to_string();
                Box::pin(async move {
                    let sender = sender.ok_or_else(|| {
                        TianyanError::Custom("agent_loop: 流式路径缺少 stream_sender".to_string())
                    })?;
                    // 收流并累积 chunk，再组装为与 `run` 路径一致的响应元组
                    let accum = this
                        .collect_streamed_turn(
                            model,
                            sender,
                            &msgs,
                            cancel,
                            thinking_effort,
                            &last_input_usage,
                            &session_id,
                            provider.as_deref(),
                        )
                        .await?;
                    // 请求性能事件**不在这里发**：它要带「会话累计」，而累计必须在
                    // 本步 usage 落库（[`Self::record_usage_log`]）之后才查得准。
                    // 发送点因此上移到 `run_turns`（那里同时拿到 `turn_perf` 与落库
                    // 结果）。此处的 `accum.perf` 随 `finalize_streamed_turn` 一并返回。
                    AgentLoop::finalize_streamed_turn(
                        accum,
                        &msgs,
                        model,
                        last_input_usage.as_ref(),
                    )
                })
            },
        )
        .await
    }

    /// 获取本轮流式响应并累积 chunk（`run_stream` 单轮）。
    ///
    /// 职责：构造流式请求、打开流、逐 chunk 累积正文/推理/工具调用增量，
    /// 并透传 usage / finish_reason / 实测输入。取消在 chunk 循环内即时响应
    /// （标记 `cancelled` 并保留已收累积返回，由 [`Self::finalize_streamed_turn`]
    /// 收尾、[`Self::run_turns`] 统一转换为 Cancelled）。
    ///
    /// 不变量：累积顺序与发送顺序一致（reasoning 先于 content）；
    /// 网关缺失 usage 时此处不兜底（由 [`Self::finalize_streamed_turn`] 估算）。
    #[allow(clippy::too_many_arguments)]
    async fn collect_streamed_turn(
        &self,
        model: &str,
        sender: &StreamEventSender,
        msgs: &[Message],
        cancel: Option<&AtomicBool>,
        thinking_effort: Option<String>,
        last_input_usage: &Option<(String, usize)>,
        session_id: &str,
        provider: Option<&str>,
    ) -> Result<StreamAccum, TianyanError> {
        // 请求性能计时（TTFT / 总耗时）：从准备请求前起算——覆盖上下文组装
        // 之外的纯请求等待；TTFT = 首个内容 token（正文或思考，后者是用户
        // 感知的"开始有反应"）。纯工具调用轮无内容 token → TTFT 为 None。
        let started = std::time::Instant::now();
        let request = self
            .prepare_request(
                model,
                msgs,
                true,
                thinking_effort,
                last_input_usage.clone(),
                session_id,
            )
            .await?;

        // 请求阶段可取消（结构性取消）：取消先到 → `chat_completion_stream`
        // future 被 drop——在途 HTTP 请求 / 退避重试随之终止，不必等响应头。
        // 服务按会话级模型选择路由（未选择时回落默认客户端）。
        let service = self.service_for(provider);
        let mut rx = cancellable(cancel, service.chat_completion_stream(request))
            .await
            .ok_or_else(|| TianyanError::Custom("agent_loop: 任务已取消".to_string()))?
            .map_err(|e| TianyanError::Custom(format!("agent_loop: LLM 调用失败：{}", e)))?;

        // Accumulators for streaming chunks
        let mut accum = StreamAccum {
            content: String::new(),
            reasoning: String::new(),
            tool_calls: std::collections::BTreeMap::new(),
            usage: None,
            stream_error: None,
            finish_reason: None,
            updated_input: None,
            cancelled: false,
            perf: crate::agent::types::RequestPerf::default(),
        };

        loop {
            // 等待间隙可取消（结构性取消）：recv 被 drop → 通道关闭 → model 层
            // producer 检测到接收端消失后立即退出并断开连接（不等下一块数据）。
            let Some(chunk_result) = cancellable(cancel, rx.recv()).await else {
                accum.cancelled = true;
                break;
            };
            // 客户端断开/服务关停：置位后到达的 chunk 不再分发（取消优先于分发）。
            // 已收累积标记 cancelled 后保留返回——取消收尾（仅留已交付前缀、
            // 丢弃 tool_calls）由 finalize_streamed_turn 统一处理。
            if AgentLoop::is_cancelled(cancel) {
                accum.cancelled = true;
                break;
            }
            match chunk_result {
                Some(Ok(chunk)) => {
                    // OpenAI sends usage in the final chunk
                    if let Some(ref usage) = chunk.usage {
                        accum.usage = Some(usage.clone());
                        // T6：记录本次实测输入，供下一轮动态 max_tokens 校准。
                        accum.updated_input = Some((model.to_string(), usage.prompt_tokens));
                    }
                    for choice in &chunk.choices {
                        // finish_reason：最终 chunk 携带；None 保持之前值（if let Some 覆盖累计）
                        if let Some(ref fr) = choice.finish_reason {
                            accum.finish_reason = Some(fr.clone());
                        }
                        // 顺序：reasoning 先于 content——同一 chunk 同时携带
                        // reasoning_content 与 content（推理→正文切换边界）时，
                        // 思考增量必须先发，正文后发，否则前端出现
                        // "思考未结束正文已插入"的乱序。
                        if let Some(ref reasoning) = choice.delta.reasoning_content {
                            if !reasoning.is_empty() {
                                // 首 token（思考也算：用户感知的"开始有反应"）
                                if accum.perf.ttft_ms.is_none() {
                                    accum.perf.ttft_ms = Some(started.elapsed().as_millis() as u64);
                                }
                                accum.reasoning.push_str(reasoning);
                                sender.send_thought(reasoning).await;
                            }
                        }
                        if let Some(ref content) = choice.delta.content {
                            if !content.is_empty() && accum.perf.ttft_ms.is_none() {
                                accum.perf.ttft_ms = Some(started.elapsed().as_millis() as u64);
                            }
                            accum.content.push_str(content);
                            sender.send_answer_delta(content).await;
                        }
                        if let Some(ref tc_deltas) = choice.delta.tool_calls {
                            // 首 token 判定包含 tool_calls：纯工具调用轮没有正文/
                            // 思考增量，若不计入则 TTFT 恒为 None（界面显示
                            // `TTFT —`）。语义与 provider 控制台一致——「模型
                            // 开始输出任何内容」（思考/正文/工具调用）即首 token。
                            if !tc_deltas.is_empty() && accum.perf.ttft_ms.is_none() {
                                accum.perf.ttft_ms = Some(started.elapsed().as_millis() as u64);
                            }
                            for tc in tc_deltas {
                                let entry = accum.tool_calls.entry(tc.index).or_insert_with(|| {
                                    (String::new(), String::new(), String::new())
                                });
                                if let Some(ref id) = tc.id {
                                    entry.0.clone_from(id);
                                }
                                if let Some(ref func) = tc.function {
                                    if let Some(ref name) = func.name {
                                        entry.1.clone_from(name);
                                    }
                                    if let Some(ref args) = func.arguments {
                                        entry.2.push_str(args);
                                    }
                                }
                            }
                        }
                    }
                }
                Some(Err(e)) => {
                    let err_msg = format!("流式接收中断: {}", e);
                    tracing::warn!(error = %e, "{}", err_msg);
                    accum.stream_error = Some(err_msg);
                    break;
                }
                None => break,
            }
        }

        // 收尾性能指标：总耗时 = 请求发出 → 流结束（含工具调用参数串流）。
        // **事件发送不在此处**：此时 `accum.usage` 可能为 None（网关不返回
        // 流式 usage，如 opencode/ollama 兼容层）——若在此发事件，输出 token
        // 只能传 0，前端据「输出为 0」判定无生成速度 → 底部统计条只剩 TTFT
        // （实测 bug）。兜底估算在 `finalize_streamed_turn`，故 perf 事件由
        // 调用方（run_stream 单轮闭包）在兜底**之后**发送。
        accum.perf.duration_ms = started.elapsed().as_millis() as u64;
        Ok(accum)
    }

    /// 将流式累积结果组装为模型响应元组（`run_stream` 单轮收尾）。
    ///
    /// 职责：取消收尾（仅保留“已交付前缀”、丢弃全部 tool_calls）、流式中断
    /// 容错（有部分输出则保留为截断、否则报错）、finish 标记（中断且未携带时
    /// 补 `interrupted`）、构建 assistant 消息、usage 兜底估算。
    /// 返回形式与 `run` 路径一致：`(assistant_msg, turn_usage, finish_reason, 实测输入, 取消收尾)`。
    ///
    /// 不变量：错误消息与 finish 标记逐字与拆分前一致；估算仅在网关未返回
    /// usage 时触发。
    fn finalize_streamed_turn(
        accum: StreamAccum,
        msgs: &[Message],
        model: &str,
        last_input_usage: Option<&(String, usize)>,
    ) -> Result<TurnResult, TianyanError> {
        let StreamAccum {
            content,
            reasoning,
            tool_calls: accumulated_tool_calls,
            usage,
            stream_error,
            mut finish_reason,
            updated_input,
            cancelled,
            perf,
        } = accum;
        // 取消收尾（对齐 DSH“中断先于分发”）：只保留能安全收尾的前缀——
        // 非空白的正文/推理（即用户已看到的内容）；tool_calls 无论完整与否
        // 全部丢弃（保留一个未分发的调用就必须捏造一个结果，故整体丢弃——
        // “下一次请求包含用户看到的内容”）。完全无内容时按取消上抛（调用方
        // 统一转 Cancelled，不落库）。finish 标记独立值 interrupted。
        let (assistant_msg, finish_reason, cancelled_turn) = if cancelled {
            let keep_content = !content.trim().is_empty();
            let keep_reasoning = !reasoning.trim().is_empty();
            if !keep_content && !keep_reasoning {
                return Err(TianyanError::Custom("agent_loop: 任务已取消".to_string()));
            }
            let msg = Message {
                role: MessageRole::Assistant,
                content: if keep_content { content } else { String::new() },
                content_parts: None,
                tool_calls: None,
                tool_call_id: None,
                tool_duration_ms: None,
                tool_error: None,
                reasoning_content: if keep_reasoning {
                    Some(reasoning)
                } else {
                    None
                },
            };
            (msg, Some("interrupted".to_string()), true)
        } else {
            // 流式中断容错（对齐 DSH：中断不丢弃已收内容）：
            // - 已有内容累积（正文/推理/工具调用）→ 保留为截断输出
            //   （finish=length 语义，前端可提示截断），不再整体报错；
            // - 完全无内容（流一开始就断）→ 按失败上报。
            let stream_interrupted = stream_error.is_some();
            if let Some(err_msg) = &stream_error {
                let has_partial = !content.is_empty()
                    || !reasoning.is_empty()
                    || !accumulated_tool_calls.is_empty();
                if !has_partial {
                    return Err(TianyanError::Custom(format!(
                        "agent_loop: LLM 调用失败：{}",
                        err_msg
                    )));
                }
                tracing::warn!(
                    error = %err_msg,
                    content_len = content.len(),
                    "流式中断，保留已收部分输出（截断）"
                );
            }

            // 流式中断：已收内容保留为截断输出——finish 标记独立值
            // "interrupted"（区别于 token 上限的 length：用户配置的
            // max_tokens 远未触顶时显示"已达上限"是误导，前端据此
            // 显示"流式中断"提示）。
            if stream_interrupted && finish_reason.is_none() {
                finish_reason = Some("interrupted".to_string());
            }

            // Build assistant message from accumulated content + tool calls
            let tool_calls: Option<Vec<ToolCall>> = if accumulated_tool_calls.is_empty() {
                None
            } else {
                Some(
                    accumulated_tool_calls
                        .into_values()
                        .map(|(id, name, arguments)| ToolCall {
                            id,
                            call_type: ToolCallType::Function,
                            function: FunctionCall { name, arguments },
                        })
                        .collect(),
                )
            };

            let msg = Message {
                role: MessageRole::Assistant,
                content,
                content_parts: None,
                tool_calls,
                tool_call_id: None,
                tool_duration_ms: None,
                tool_error: None,
                reasoning_content: if reasoning.is_empty() {
                    None
                } else {
                    Some(reasoning)
                },
            };
            (msg, finish_reason, false)
        };

        // usage 兜底（对齐 DSH token-meter 启发式）：部分网关
        // （如 ollama 兼容层）流式响应不携带 usage 字段——真实值
        // 缺失时用 TokenEstimator 估算，保证上下文占用/缓存命中
        // 展示与压缩判定不因网关差异而失效。
        let turn_usage = usage.or_else(|| {
            let estimator = crate::common::token_estimator::TokenEstimator::new();
            let prompt = last_input_usage
                .filter(|(m, _)| m == model)
                .map(|(_, tokens)| *tokens)
                .unwrap_or_else(|| estimator.estimate_messages(msgs));
            let completion = estimator.estimate_text(&assistant_msg.content)
                + assistant_msg
                    .reasoning_content
                    .as_deref()
                    .map(|r| estimator.estimate_text(r))
                    .unwrap_or(0);
            Some(TokenUsage {
                prompt_tokens: prompt,
                completion_tokens: completion,
                total_tokens: prompt + completion,
                cache_read: 0,
                cache_write: 0,
            })
        });

        Ok((
            assistant_msg,
            turn_usage,
            finish_reason,
            updated_input,
            cancelled_turn,
            Some(perf),
        ))
    }

    /// 运行多轮迭代循环的共享脚手架（`run` / `run_stream` 共用）。
    ///
    /// 统一处理：轮次状态初始化（`current_parent_id` / `total_tokens` /
    /// 实测输入恢复）、[`TurnContext`] 构建、[`AgentLoop::handle_llm_response`]
    /// 调用与早返回、最大轮数错误、取消检查（轮顶 + step 错误时）。
    /// `step` 负责每轮获取模型响应，并统一转换为
    /// `(assistant_msg, turn_usage, finish_reason, 更新后的实测输入)` 形式。
    ///
    /// 实测输入（T6 动态 max_tokens 校准）：从会话消息恢复**最后一个压缩点
    /// 之后**最后一条带 usage 的消息（重启后不退回估算——usage 已持久化在
    /// 消息里），循环内逐轮用最新实测更新局部变量（无跨轮共享字段，克隆安全）。
    // 私有脚手架：8 个参数均为单轮演进所需状态/依赖，收敛为结构体反而降低可读性
    #[allow(clippy::too_many_arguments)]
    async fn run_turns<F>(
        &self,
        messages: &mut Vec<Message>,
        stream_sender: Option<&StreamEventSender>,
        session_id: &str,
        initial_parent_id: Option<&str>,
        model: &str,
        cancel: Option<&AtomicBool>,
        provider: Option<String>,
        mut step: F,
    ) -> Result<AgentLoopResult, TianyanError>
    where
        F: for<'a> FnMut(
            &'a AgentLoop,
            &'a str,
            Option<&'a StreamEventSender>,
            Vec<Message>,
            Option<&'a AtomicBool>,
            Option<(String, usize)>,
        ) -> TurnStep<'a>,
    {
        let mut current_parent_id = initial_parent_id.map(|s| s.to_string());
        let mut total_tokens = TokenUsage::default();
        // 实测输入恢复（T6 动态 max_tokens 校准）：口径见 recover_last_input_usage。
        let mut last_input_usage = self.recover_last_input_usage(session_id, model).await;
        // 本轮已提示过的上下文档位（与 `report.budget` 的 [阈值, 临界阈值] 对齐；
        // 每跑一次 loop 就重置 —— 一轮内每档最多提示一次）
        let mut notified = [false; 2];

        // 这里的 `turn` 是**步**（一次 LLM 请求 + 其工具执行）；真正的「轮」在外层
        // `AgentCore::run_agent_turn` / `process_wake_locked`。命名沿用历史（见
        // `AgentLoopConfig::max_turns` 的说明）。
        for turn in 0..self.config.max_turns {
            // 轮顶取消检查：工具执行结束后、进入下一轮 LLM 调用前响应取消
            if Self::is_cancelled(cancel) {
                return Ok(AgentLoopResult::Cancelled {
                    total_tokens,
                    last_turn_usage: None,
                    turns: turn,
                });
            }

            // G6 结构化 Trace：设置当前轮次（工具 span 归属本轮）
            // ADR-035 §4：轮边界增量注入——把活动轮期间落库的新消息（主要是
            // 异步事件通知）追加到本轮上下文尾部（前缀不变，仅尾部追加 → 缓存
            // 友好；「读到哪了」由工作集消费水位推导，无旁路记账）
            self.inject_pending_if_any(messages, session_id).await;

            // 上下文占用**轮内**维护（用户裁定：按阈值提示，不做连续刷新）。
            //
            // 位置在**请求之前**，用「上一次请求的实测占用」判断：跨过窗口 60% / 80%
            // 时追加一条 system 提示（每档每轮一次），让它随**本次**请求发出去。
            // 为什么不能放请求之后：那时追加的提示只能等下一步被看到，而下一步可能
            // 就是终轮（不再发请求）—— 实测有一轮末步已到 77%，提示就这么静默了。
            // 顺带：这里也把实时占用写进共享槽位，`context_status` 据此给「现在多少」。
            if let Some((_, used)) = last_input_usage.as_ref() {
                self.push_context_notice_if_crossed(messages, session_id, *used, &mut notified)
                    .await;
            }
            let turn_start = std::time::Instant::now();
            if let Some(ref trace) = self.trace {
                trace.set_current_turn(session_id, turn as i64);
            }

            let step_result = match self
                .run_step_with_retry(
                    &mut step,
                    model,
                    stream_sender,
                    messages,
                    cancel,
                    last_input_usage.as_ref(),
                    session_id,
                    turn,
                )
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    // step 内部（如流式 chunk 循环）检测到取消会上抛"任务已取消"，
                    // 此处统一转换为 Cancelled 结果，避免被当作失败
                    if Self::is_cancelled(cancel) {
                        return Ok(AgentLoopResult::Cancelled {
                            total_tokens,
                            last_turn_usage: None,
                            turns: turn + 1,
                        });
                    }
                    return Err(e);
                }
            };

            let (
                assistant_msg,
                turn_usage,
                finish_reason,
                updated_input,
                cancelled_turn,
                turn_perf,
            ) = step_result;
            // 更新实测输入（供下一轮动态 max_tokens 校准；None = 本轮无实测，保持旧值）
            if let Some(ui) = updated_input {
                last_input_usage = Some(ui);
            }

            // LLM 用量日志：每轮一次（聊天/子代理/演化任务统一记录）。
            self.record_usage_log(
                session_id,
                model,
                provider.as_deref(),
                &turn_usage,
                turn_perf,
            )
            .await;

            // 请求性能 + **会话累计**：同一个事件下发（底部统计条的两个输入）。
            //
            // 顺序是硬约束：先落库本步这一行，再查累计 —— 反过来会永远少掉当前
            // 这一步（首轮尤其明显：累计恒为 0）。早先这条事件在 `run_stream` 的
            // 闭包里发（那时 usage 还没落库），所以累计只能让前端自己再去拉一次
            // `/usage/stats`；现在两者同帧，前端零额外请求。
            if let (Some(sender), Some(perf), Some(usage)) =
                (stream_sender, turn_perf, turn_usage.as_ref())
            {
                let totals = self.session_totals(session_id).await;
                sender
                    .send_request_perf(perf, usage.completion_tokens as u64, totals)
                    .await;
            }

            let mut ctx = TurnContext {
                session_id,
                current_parent_id: &mut current_parent_id,
                total_tokens: &mut total_tokens,
                messages: &mut *messages,
                stream_sender,
                turn,
                model,
            };
            // 取消收尾（对齐 DSH“中断先于分发”）：finalize 已保留“已交付前缀”
            // （正文/推理——用户已看到的内容）并丢弃全部 tool_calls——此处落库后
            // 终止轮次：不执行工具、不进入下一轮。完全无内容时 finalize 已上抛
            // 取消错误（由上方 Err 分支统一转 Cancelled，不落库）。
            if cancelled_turn {
                ctx.messages.push(assistant_msg.clone());
                self.persist_message(&mut ctx, &assistant_msg, turn_usage, finish_reason)
                    .await;
                return Ok(AgentLoopResult::Cancelled {
                    total_tokens: total_tokens.clone(),
                    last_turn_usage: None,
                    turns: turn + 1,
                });
            }

            if let Some(result) = self
                .handle_llm_response(&assistant_msg, turn_usage, finish_reason, &mut ctx)
                .await?
            {
                // G6：终轮 span（含 token 消耗）
                self.record_turn_span(session_id, model, turn_start, &total_tokens);
                // ADR-035 §4：模型准备收尾时，若本轮期间有新消息（异步通知）落库
                // → 增量注入并**再跑一轮**（取代 T1-23「条件唤醒 + 水位」组合：
                // 不唤醒、不入队，由本 loop 自行消化）
                if self.inject_pending_if_any(messages, session_id).await {
                    continue;
                }
                return Ok(result);
            }

            // G6：非终轮 span（工具执行后继续下一轮）
            self.record_turn_span(session_id, model, turn_start, &total_tokens);

            // 子代理：轮边界压缩（装配了 `compressor` 才会动；主 agent 不装，
            // 保持"轮末由 Agent 落库成压缩点"的现状）
            self.maybe_compress_between_turns(messages, session_id)
                .await;
        }

        // ADR-030：max_turns 行为按策略——主 agent 报错；子代理尽力而为
        // （返回最后输出，不因轮数上限丢失已完成的工作）
        self.max_turns_result(messages, total_tokens)
    }

    /// 恢复上一轮实测输入（T6 动态 max_tokens 校准）。
    ///
    /// 从会话消息取**最后一个压缩点之后**最后一条带 usage 且 model 一致的消息
    /// （重启后不退回估算——usage 已持久化在消息里；model 不一致 = 切换模型，
    /// 旧实测值不适用，退回估算）。
    ///
    /// 取数口径与压缩判定共用 `prompt_side_tokens` 单点——此前此处为
    /// `input + cache.read`，把缓存命中重复计一遍（≈真实×2；1M 窗口下
    /// 高缓存命中会话直接越过窗口 → "上下文预算不足"误报，会话被卡死）。
    /// 作用域与组装/压缩判定一致：只看**最后一个压缩点之后**的消息；
    /// 压缩点之前的实测对应旧上下文，不适用于压缩后的请求（压缩后首轮退回估算）。
    async fn recover_last_input_usage(
        &self,
        session_id: &str,
        model: &str,
    ) -> Option<(String, usize)> {
        /// 回看窗口：够覆盖「压缩点之后、最近一次带 usage 的请求」。
        const USAGE_SCAN_ROWS: usize = 300;

        // 只看**最近一段**（压缩点之后）就够，不必读整条链——此前用 `get_session`
        // 读全链，5571 条 / 15.3 MB 的会话每轮对话都要多付约 200 ms。
        let last = self.session_manager.last_seq(session_id).await.ok()?;
        if last < 0 {
            return None;
        }
        let mut rows = self
            .session_manager
            .load_before(session_id, last + 1, USAGE_SCAN_ROWS)
            .await
            .ok()?;
        // 窗口内含压缩点 → 从最后一个压缩点之后算起（压缩点前的实测对应旧上下文，
        // 与组装 / 压缩判定同口径）
        if let Some(pos) = rows.iter().rposition(|(_seq, m)| m.compression_marker) {
            rows.drain(..=pos);
        }
        rows.iter()
            .rev()
            .find(|(_seq, m)| {
                !m.compression_marker
                    && (m.tokens.input > 0 || m.tokens.cache.read > 0)
                    && m.model_id.as_deref() == Some(model)
            })
            .map(|(_seq, m)| (model.to_string(), m.prompt_side_tokens()))
    }

    /// 执行单轮 step 获取模型响应（含空响应重试一次）。
    ///
    /// 空响应（既无正文也无工具调用）会让工具循环中途静默终止；消息历史此时
    /// 未变（空响应尚未入史），重试一次通常能恢复；重试仍空则按正常结束处理
    /// （空输出 = completed，对齐 DSH）。唤醒轮与用户轮同构（统一循环框架）。
    ///
    /// 不变量：每次调用 `step` 传入 `messages` 的克隆与最新实测输入；
    /// 取消（step 内上抛"任务已取消"）以 `Err` 上抛，由调用方统一转换为
    /// Cancelled（不在此处改变可观测行为）。
    // 私有脚手架：参数均为单轮 step 所需状态/依赖，收敛为结构体反而降低可读性
    #[allow(clippy::too_many_arguments)]
    async fn run_step_with_retry<F>(
        &self,
        step: &mut F,
        model: &str,
        stream_sender: Option<&StreamEventSender>,
        messages: &[Message],
        cancel: Option<&AtomicBool>,
        last_input_usage: Option<&(String, usize)>,
        session_id: &str,
        turn: usize,
    ) -> Result<TurnResult, TianyanError>
    where
        F: for<'a> FnMut(
            &'a AgentLoop,
            &'a str,
            Option<&'a StreamEventSender>,
            Vec<Message>,
            Option<&'a AtomicBool>,
            Option<(String, usize)>,
        ) -> TurnStep<'a>,
    {
        let mut step_result = step(
            self,
            model,
            stream_sender,
            messages.to_vec(),
            cancel,
            last_input_usage.cloned(),
        )
        .await?;

        // 空响应重试（用户轮）：LLM 偶发返回既无正文也无工具调用的空响应
        // （思考模型"想完没说话"），直接结束会让任务在工具循环中途静默终止。
        // 消息历史此时未变（空响应尚未入史），重试一次通常能恢复；
        // 重试仍空则按正常结束处理（空输出 = completed，对齐 DSH）。
        // 唤醒轮与用户轮同构（统一循环框架）：空响应同样重试一次——
        // 后台命令完成通知是明确的输入，模型"想完没说话"或思考碎片
        // （如只剩 "@if"）时给第二次机会（失败场景指令要求必须汇报，
        // 重试通常能恢复完整输出），重试仍空才按正常结束处理。
        // 取消收尾不重试：取消时“无正文但有推理”会被误判为空响应——重试会
        // 让已收推理丢失落库路径（且第二次调用在取消标志下会立即再取消）。
        let empty = matches!(
            &step_result,
            (m, _, _, _, false, _) if m.content.is_empty() && m.tool_calls.is_none()
        );
        if empty {
            tracing::warn!(
                session = %session_id,
                turn,
                "LLM 返回空响应，重试一次"
            );
            // T1 重试可见性：重试期间向前端下发提示（避免默认静默——上游
            // 流中断/空响应叠加退避时，用户会看到数百秒"无反应"被误判卡死）。
            if let Some(sender) = stream_sender {
                sender.send_retry("响应为空，正在重试…").await;
            }
            step_result = step(
                self,
                model,
                stream_sender,
                messages.to_vec(),
                cancel,
                last_input_usage.cloned(),
            )
            .await?;
        }

        Ok(step_result)
    }

    /// 选择本轮聊天服务（**会话级模型选择的路由单点**）：按 provider 命中
    /// per-provider 客户端池；未命中（未装配 / 构建失败）回落默认服务。
    fn service_for(&self, provider: Option<&str>) -> SharedChatService {
        provider
            .and_then(|p| self.chat_clients.get(p))
            .cloned()
            .unwrap_or_else(|| self.model_service.clone())
    }

    /// 记录单轮 LLM 用量日志（聊天/子代理/演化任务统一记录；压缩补账经
    /// Agent 层调用同一入口——provider 归属链单一）。
    ///
    /// provider 归属链：本轮实际路由 provider（会话选择/请求解析）> 全局默认
    /// 聊天 provider > 配置映射（偏好优先）> 模型名前缀推导。无 usage_log 或
    /// 无用量时静默跳过。
    pub(crate) async fn record_usage_log(
        &self,
        session_id: &str,
        model: &str,
        provider: Option<&str>,
        turn_usage: &Option<TokenUsage>,
        perf: Option<crate::agent::types::RequestPerf>,
    ) {
        if let Some(ref usage_log) = self.usage_log {
            if let Some(usage) = turn_usage {
                // provider 归属（修复"同名模型记错 provider"）：本轮实际路由的
                // provider（会话选择/请求参数解析）> 全局默认聊天 provider >
                // 配置映射 > 模型名前缀兜底。
                let provider = provider
                    .map(str::to_string)
                    .or_else(|| self.default_chat_provider.clone())
                    .or_else(|| self.provider_by_model.get(model).cloned())
                    .unwrap_or_else(|| model.split("/").next().unwrap_or("unknown").to_string());
                let perf = perf.map(|p| (p.ttft_ms.unwrap_or(0), p.duration_ms));
                usage_log
                    .record(session_id, &provider, model, usage, perf)
                    .await;
            }
        }
    }

    /// 会话累计 token 用量（底部统计条的累计部分）。
    ///
    /// 与 `/usage/stats?session_id=` **同一口径**（按会话全时段聚合，与消息分页
    /// 窗口无关），只是查询点在循环里——所以 `usage_logs` 必须有 `session_id`
    /// 索引（`idx_usage_logs_session`），否则每步一次全表扫。
    ///
    /// 未装配 `usage_log`（未配置统计）时返回 `None`：前端保留旧值，不把展示
    /// 清零。查询失败同样降级为 `None`（`stats` 内部已吞错误并返回空集）。
    async fn session_totals(&self, session_id: &str) -> Option<SessionTotals> {
        let log = self.usage_log.as_ref()?;
        let stats = log
            .stats(None, None, None, None, Some(session_id), "none")
            .await;
        let stat = stats.first()?;
        Some(SessionTotals {
            uncached_input: stat.uncached_input,
            cached_input: stat.cached_input,
            completion_tokens: stat.completion_tokens,
        })
    }

    /// 记录本轮的 G6 结构化 Trace span（含 token 消耗）。
    ///
    /// 终轮与非终轮共用同一记录口径（success = true）；未配置 trace 时静默跳过。
    fn record_turn_span(
        &self,
        session_id: &str,
        model: &str,
        turn_start: std::time::Instant,
        total_tokens: &TokenUsage,
    ) {
        if let Some(ref trace) = self.trace {
            trace.record_turn(
                session_id,
                model,
                turn_start.elapsed().as_millis() as i64,
                (total_tokens.prompt_tokens + total_tokens.completion_tokens) as i64,
                true,
            );
        }
    }

    /// 轮内上下文维护：写实时占用 + 跨线时追加一条提示（每档每轮一次）。
    ///
    /// 线的来源是**策略侧快照**（`ContextPort::compression_budget` 给出的
    /// `threshold_tokens` / `critical_tokens`），所以改压缩阈值不会让这里漂移。
    ///
    /// 追加的是 `Message::system`：与 ADR-035 §4 的轮边界注入同形态（末尾追加，
    /// 不动前缀）。它**不落库**——下一轮组装会重新产出自己的上下文，不会越积越多。
    async fn push_context_notice_if_crossed(
        &self,
        messages: &mut Vec<Message>,
        session_id: &str,
        used: usize,
        notified: &mut [bool; 2],
    ) {
        self.tool_registry
            .set_context_live_used(session_id, used)
            .await;
        let Some(report) = self.tool_registry.context_report(session_id).await else {
            return;
        };
        let lines = [
            report.budget.threshold_tokens,
            report.budget.critical_tokens,
        ];
        if lines[0] == 0 || lines[1] == 0 {
            return;
        }
        let Some(tier_ix) =
            crate::agent::context_report::crossed_notice_line(used as u64, &lines, notified)
        else {
            return;
        };
        let window = report.budget.context_window;
        let remaining = window.saturating_sub(used as u64);
        // 档位由**越过的哪条线**决定（`lines` 升序 = `[threshold, critical]`）：
        // 下标 0 = 60% 线（报余量 + 免责），下标 1 = 80% 线（要求本步后先压一次）。
        let tier = if tier_ix >= 1 {
            crate::agent::context_report::NoticeTier::Critical
        } else {
            crate::agent::context_report::NoticeTier::Approaching
        };
        messages.push(Message::system(
            crate::agent::context_report::context_notice_text(tier, used as u64, window, remaining),
        ));
        tracing::info!(
            session = %session_id,
            used,
            window,
            "轮内上下文跨线提示已追加（每档每轮一次）"
        );
    }

    /// 轮边界压缩（**子代理专用**）：占用越过阈值时把上下文压到窗口以下，原地改写
    /// `messages`。
    ///
    /// 为什么在这里做：`messages` 是循环自己持有的可变切片，轮边界是唯一能安全替换
    /// 它的时刻（工具调用/结果必须成对，这一刻天然完整）。主 agent 不走这条路径
    /// ——它的压缩在 `Agent::run_agent_turn` 的轮末，且要落库成压缩点。
    ///
    /// 替换策略：**保留尾部若干条 + 前缀换成一条摘要**。保留尾部是必须的——模型要
    /// 看到"最近在干什么"，只给摘要会让它丢掉手上的上下文。
    async fn maybe_compress_between_turns(&self, messages: &mut Vec<Message>, session_id: &str) {
        let Some(compressor) = self.compressor.as_ref() else {
            return;
        };
        // 保留尾部条数：够看到最近几步的工具与结论，又不至于压不下去
        const KEEP_TAIL: usize = 6;
        if messages.len() <= KEEP_TAIL + 1 {
            return;
        }
        let estimator = crate::common::token_estimator::TokenEstimator::new();
        let used = estimator.estimate_messages(messages);
        let Some(budget) = compressor.compression_budget(used).await else {
            return;
        };
        if !budget.should_compress {
            return;
        }
        let split = messages.len() - KEEP_TAIL;
        let summary = compressor
            .compress_for_session(&messages[..split], session_id, used, false, None, None)
            .await;
        let Some(marker) = summary else {
            // 摘要为空（模型空响应）：保持原上下文，下一轮再试（不阻塞任务）
            tracing::warn!(session = %session_id, "子代理轮边界压缩未产出摘要，保持原上下文");
            return;
        };
        let Some(text) = compressor.extract_marker_summary(&marker) else {
            tracing::warn!(session = %session_id, "子代理压缩摘要提取失败，保持原上下文");
            return;
        };
        let mut next: Vec<Message> = Vec::with_capacity(KEEP_TAIL + 1);
        next.push(Message::system(format!(
            "[对话摘要] 以下是本次任务较早阶段被压缩的上下文（完整记录已落库）：\n{text}\n[摘要结束]"
        )));
        next.extend(messages[split..].iter().cloned());
        tracing::info!(
            session = %session_id,
            before = messages.len(),
            after = next.len(),
            used_tokens = used,
            "子代理轮边界压缩完成"
        );
        *messages = next;
    }

    /// 达到 max_turns 上限时的结果（ADR-030）：策略为尽力而为则返回最后输出
    /// （不因轮数上限丢失已完成的工作），否则报错。
    fn max_turns_result(
        &self,
        messages: &[Message],
        total_tokens: TokenUsage,
    ) -> Result<AgentLoopResult, TianyanError> {
        if self.turn_policy.max_turns_graceful {
            let content = messages
                .iter()
                .rev()
                .find(|m| m.role == MessageRole::Assistant && !m.content.is_empty())
                .map(|m| m.content.clone())
                .unwrap_or_default();
            return Ok(AgentLoopResult::MaxTurnsReached {
                content,
                total_tokens,
                last_turn_usage: None,
                turns: self.config.max_turns,
            });
        }

        Err(TianyanError::Custom(format!(
            "agent_loop: 达到最大轮数限制：{}",
            self.config.max_turns
        )))
    }

    /// 构造工具调用展示事件（A2 展示契约；ask_user 与普通工具轮共用）。
    fn tool_call_event(&self, tc: &ToolCall) -> ToolCallEvent {
        ToolCallEvent {
            id: tc.id.clone(),
            name: tc.function.name.clone(),
            arguments: tc.function.arguments.clone(),
            presentation: self
                .tool_registry
                .presentation_for_call(&tc.function.name, &tc.function.arguments)
                .as_str()
                .to_string(),
        }
    }

    /// Process a single turn after the LLM response has been obtained.
    ///
    /// Handles: token accumulation, ask_user check, message persistence (in-memory + VFS),
    /// tool execution, and result assembly. Called by both [`run`] and [`run_stream`].
    ///
    /// Returns `Ok(Some(result))` if this turn produces a final answer or clarification,
    /// `Ok(None)` if tool calls were executed and the loop should continue.
    async fn handle_llm_response(
        &self,
        assistant_msg: &Message,
        turn_usage: Option<TokenUsage>,
        finish_reason: Option<String>,
        ctx: &mut TurnContext<'_>,
    ) -> Result<Option<AgentLoopResult>, TianyanError> {
        // Accumulate turn token usage
        if let Some(ref usage) = turn_usage {
            ctx.total_tokens.accumulate(usage);
        }

        // 归一化：空 tool_calls 数组视为无工具调用（部分 provider 在无工具时
        // 返回 [] 而非 null——否则会走进"执行 0 个工具 → 继续循环"的死路）
        let tool_calls = assistant_msg.tool_calls.as_ref().filter(|c| !c.is_empty());

        // Add assistant message to in-memory history
        ctx.messages.push(assistant_msg.clone());

        // Persist assistant message via SessionManager
        // Clone before moving into persist_message — needed for the
        // Answer result in the no-tool-calls branch below.
        let persisted = self
            .persist_message(ctx, assistant_msg, turn_usage.clone(), finish_reason)
            .await;

        if let Some(tool_calls) = tool_calls {
            // 工具轮用量事件：每轮 LLM 调用都是完整上下文重发（O(n²) 量级），
            // 必须逐轮下发——否则前端本地消息只有最终轮带 usage，会话消耗
            // 汇总（sumSessionUsage）漏计所有中间轮输入。
            if let (Some(sender), Some(usage)) = (ctx.stream_sender, &turn_usage) {
                sender.send_turn_usage(usage).await;
            }

            // Notify about tool calls if sender is available
            if let Some(sender) = ctx.stream_sender {
                for tc in tool_calls {
                    // A2 展示契约：携带结构化工具信息（ID/名称/参数/展示意图），
                    // 前端据此渲染 tool card 并按 ID 关联执行结果；delta 保持人类可读文本。
                    let event = self.tool_call_event(tc);
                    sender
                        .send_tool_call(
                            &format!("\u{8c03}\u{7528}: {}", tc.function.name),
                            Some(event),
                        )
                        .await;
                }
            }

            // 执行工具（ADR-030：按策略选择执行器——主 agent 全局注册表
            // （审批可交互）；子代理角色过滤（审批不交互，ADR-011））
            let results = match &self.turn_policy.tool_executor {
                ToolExecutorKind::Global => {
                    self.tool_registry
                        .execute_parallel(tool_calls, ctx.session_id, false)
                        .await
                }
                ToolExecutorKind::RoleFiltered {
                    role_tools,
                    role_name,
                } => {
                    self.tool_registry
                        .execute_tool_calls_with_role(
                            tool_calls,
                            ctx.session_id,
                            role_tools.as_deref(),
                            role_name.as_deref(),
                        )
                        .await
                }
            };

            // 轮内图片窗口的**批边界**：本批 = 这一次 LLM 请求的全部 tool_calls
            // 的结果（`execute_parallel` 一次性返回）。见本循环之后的剥图逻辑。
            let batch_start = ctx.messages.len();

            for (call_id, outcome) in results {
                let content = match &outcome.result {
                    Ok(ref value) => serde_json::to_string(value).unwrap_or_else(|e| {
                        format!(r#"{{"error": "serialization failed: {}"}}"#, e)
                    }),
                    Err(ref e) => serde_json::json!({ "error": e.to_string() }).to_string(),
                };

                // Persist tool result（携带耗时/成败元数据：Part::ToolResult.time
                // 与 error 由 from_message 从消息级字段接线，历史回放可见）
                let tool_msg = Message::tool_result(
                    &call_id,
                    &content,
                    Some(outcome.duration_ms),
                    outcome.error(),
                );
                self.persist_message(ctx, &tool_msg, None, None).await;

                // ADR-050：本轮内也要让模型看到图。落库只存原文（`from_message`
                // 对 tool 角色只取 content），图片片段只加在**这次请求的视图**上；
                // 形状与下一轮 `assemble` 的组装结果逐字节一致（`attach_images` 单点）。
                let mut tool_msg = tool_msg;
                if let Some(images) = self.session_images() {
                    images.hydrate(&mut tool_msg);
                }
                ctx.messages.push(tool_msg);

                // 流式下发工具结果事件（耗时/成败结构化，前端卡片实时显示）
                if let Some(sender) = ctx.stream_sender {
                    sender
                        .send_tool_result(
                            &content,
                            &call_id,
                            outcome.duration_ms,
                            outcome.is_ok(),
                            outcome.error(),
                        )
                        .await;
                }
            }

            // ADR-050 修订二：轮内**只保留最近一批**工具图——更早批次的图片片段
            // 在这里立即剥成纯文本。按**批**而不是按张：同一批并行看的多张图全部
            // 可见（"改一版、看一眼、再改一版"的对比就在同一批里）。
            //
            // 为什么必须剥：跨轮组装时历史图已不发送（见 `assemble_with`），但轮内
            // 若让多批图累积，下一次请求的公共前缀会断在**本批第一张图**的位置，
            // 本批之后的内容全部重算。实测一轮 4 批 × 24K 文本：不剥 ≈ 72K token/
            // 轮，剥后 ≈ 1K。只保留最近一批，断点永远落在"最新一张图"——这是所有
            // 可行策略里重算量最小的（保留最近 K 张会让断点前移到倒数第 K 张）。
            //
            // **无条件剥**：本批哪怕完全不产图（跑命令 / 读文件），前一批的图也照样
            // 失效——"工具图只在当步有效"是业务语义，不做"模型可能还在用"的软保留
            // （需要细节时用 `view_image` 重看，幂等读同一份冻结副本）。
            if let Some(images) = self.session_images() {
                images.retain_only_last_batch(ctx.messages.as_mut_slice(), batch_start);
            }

            // 模型主动请求了上下文压缩（`compress_context`）→ **本轮立即收尾**。
            //
            // 为什么不能继续：压缩要等轮末由 Agent 层做，此刻再跑一轮只是拿**旧**
            // 上下文重发一次完整请求——白花 token，而它请求压缩的原因正是上下文紧张。
            // 返回 `Some(Answer)` 而不是 `None`：`run_turns` 见到 `Some` 即收尾，
            // 轮边界照常落库（`persisted` 就是刚才这条带 tool_calls 的 assistant）。
            if self
                .tool_registry()
                .context()
                .compression_requests
                .is_pending(ctx.session_id)
            {
                return Ok(Some(AgentLoopResult::Answer {
                    content: assistant_msg.content.clone(),
                    total_tokens: ctx.total_tokens.clone(),
                    last_turn_usage: turn_usage.clone(),
                    turns: ctx.turn + 1,
                    persisted_message: Box::new(persisted),
                }));
            }

            Ok(None)
        } else if assistant_msg.content.is_empty() {
            // 空输出 = 正常结束（对齐 DSH：无工具调用即 completed，内容空不空
            // 不改变结束判定）。空响应重试（run_turns）已给模型一次恢复机会；
            // 重试仍空说明模型确实无需回复——结束而非报错。
            // 空消息已在上方 persist_message 持久化（组装层跳过空文本，
            // 不进 LLM 上下文；前端渲染层跳过，不产生可见气泡）。
            Ok(Some(AgentLoopResult::Answer {
                content: String::new(),
                total_tokens: ctx.total_tokens.clone(),
                last_turn_usage: turn_usage.clone(),
                turns: ctx.turn + 1,
                persisted_message: Box::new(persisted),
            }))
        } else {
            // Already persisted above — just return.
            Ok(Some(AgentLoopResult::Answer {
                content: assistant_msg.content.clone(),
                total_tokens: ctx.total_tokens.clone(),
                last_turn_usage: turn_usage.clone(),
                turns: ctx.turn + 1,
                persisted_message: Box::new(persisted),
            }))
        }
    }

    /// 将消息转换为 StructuredMessage 并持久化到会话，返回持久化后的消息。
    ///
    /// 同时推进 `current_parent_id` 指向新消息，维持消息链。
    /// 持久化失败仅告警不中断（与历史行为一致）。
    async fn persist_message(
        &self,
        ctx: &mut TurnContext<'_>,
        message: &Message,
        usage: Option<TokenUsage>,
        finish_reason: Option<String>,
    ) -> StructuredMessage {
        let mut structured = ContextAssembler::message_to_structured(
            message,
            ctx.session_id,
            ctx.current_parent_id.as_deref(),
            usage,
        );
        // T4：持久化消息携带模型 finish_reason（此前恒为 None）
        structured.finish = finish_reason;
        // 持久化模型标识：实测输入按模型恢复（不同模型分词/计费口径不同，
        // 切换后旧实测值不得复用）
        structured.model_id = Some(ctx.model.to_string());
        *ctx.current_parent_id = Some(structured.id.clone());
        let persisted = structured.clone();
        // ADR-030：按策略选择持久化路径——主 agent 索引 FTS；子代理不索引
        // （ADR-026：子会话不参与回忆检索）
        let index_fts = !self.turn_policy.persist_no_fts;
        // ADR-035 §3 收口 ①：装配工作集时经其 append（落库 + 物化段同步推进 +
        // seq 语义）——这是「轮内消息先落库取号、再进上下文」的实施约束所在
        // （否则轮边界续跑判定会把本轮的落后 seq 误判为新消息）。
        // ADR-039 收口 ①：唯一写入口（`ensure` 兼作加载；不再回退直写）
        match self.tool_registry.working_sets.as_ref() {
            Some(reg) => match reg.ensure(ctx.session_id).await {
                Ok(ws) => {
                    if let Err(e) = ws.append(&structured, index_fts).await {
                        tracing::warn!(error = %e, "持久化消息失败（工作集路径）");
                    }
                }
                Err(e) => tracing::warn!(error = %e, "持久化消息失败（工作集加载失败）"),
            },
            None => tracing::warn!(
                session = %ctx.session_id,
                "持久化消息失败：未装配会话工作集（ADR-039：写必须经工作集）"
            ),
        }
        persisted
    }
}

#[cfg(test)]
#[path = "loop_tests.rs"]
mod tests;
