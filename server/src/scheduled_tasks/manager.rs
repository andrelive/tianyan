//! 定时智能体任务管理器。
//!
//! 任务定义持久化到 JSON；实际调度由核心 TaskScheduler 承担（完整 cron）——
//! 本管理器只负责：任务注册/注销、持久化、结果回写与列表展示。
//!
//! # 分层（避免循环引用）
//!
//! 依赖方向**单向向下**（manager 顶层 → registrar 中层 → handler 底层）：
//! - `ScheduledAgentTaskManager`（顶层：任务定义 + 持久化 + API）**不持有**
//!   scheduler/task_ctx——经 [`TaskRegistrar`] 接口注册（装配层注入实现）；
//! - `ScheduledAgentTaskHandler`（底层：执行器）**不依赖** manager 具体类型——
//!   经 [`TaskResultSink`] 接口回写结果（[`ResultSinkBridge`] 实持 [Weak] 打破
//!   循环：manager → registrar → scheduler → handler → (Weak) manager）。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use tianyan::agent::AgentCoordinator;
use tianyan::common::types::Message;
use tianyan::scheduler::{TaskContext, TaskDefinition, TaskHandler, TaskResult, TaskScheduler};
use tianyan::session::{SessionHeader, SessionManager};
use tianyan::TianyanError;
use tokio::sync::RwLock;

use crate::scheduled_tasks::types::UpdateScheduledTaskRequest;
use crate::scheduled_tasks::types::{CreateScheduledTaskRequest, ScheduledAgentTask};

/* ───────── 分层接口：结果回写（handler → manager，经接口 + Weak） ───────── */

/// 结果回写接口：handler 执行完任务后回写结果，**只依赖此接口**，
/// 不依赖 manager 具体类型——底层不反向依赖顶层（分层）。
#[async_trait::async_trait]
pub trait TaskResultSink: Send + Sync {
    /// 记录一次执行结果（更新 last_run_at / last_result / next_run_at）。
    async fn record_result(&self, task_id: &str, result: &str);
}

/// 结果回写桥：handler → 接口 → [Weak]<manager>。
///
/// [Weak] 不增加强引用计数：manager drop 后 `upgrade()` 返回 None（应用关停中
/// 结果丢失可接受），因此 manager → registrar → scheduler → handler → manager
/// 不构成循环引用。
pub struct ResultSinkBridge {
    manager: std::sync::Weak<ScheduledAgentTaskManager>,
}

impl ResultSinkBridge {
    /// 创建桥（持有 manager 的 Weak 引用）。
    pub fn new(manager: &Arc<ScheduledAgentTaskManager>) -> Self {
        Self {
            manager: Arc::downgrade(manager),
        }
    }
}

#[async_trait::async_trait]
impl TaskResultSink for ResultSinkBridge {
    async fn record_result(&self, task_id: &str, result: &str) {
        if let Some(manager) = self.manager.upgrade() {
            manager.record_result(task_id, result).await;
        }
    }
}

/* ───────── 分层接口：任务注册（manager → scheduler，经接口） ───────── */

/// 任务注册接口：manager 经此把任务注册进调度器，**不持有** scheduler/task_ctx。
///
/// 装配层实现 [`SchedulerRegistrar`] 并注入，依赖方向：manager → 接口 →调度器。
#[async_trait::async_trait]
pub trait TaskRegistrar: Send + Sync {
    /// 注册任务到调度器（handler 已构建；注册即起扫描判定）。
    ///
    /// `settled_fire`：注册时视为**已结算**的调度时刻点（epoch 秒）。注销会让
    /// 调度器丢掉内存游标（`last_fire`），编辑任务后重新注册时传「最近一个已过的
    /// 时刻点」即可保住「这个时刻点处理过了」——否则一条 `RunOnce` 的每日任务会
    /// 因为游标为空而立刻补跑一次（用户只是改了提示词）。新建 / 启动恢复传 `None`
    /// （保持既有的「错过就补跑一次」语义）。间隔制任务不受它影响（游标由
    /// `last_run` 承担）。
    async fn register(
        &self,
        task: &ScheduledAgentTask,
        handler: Arc<dyn TaskHandler>,
        settled_fire: Option<i64>,
    ) -> Result<(), String>;
    /// 从调度器注销任务（任务不存在时幂等）。
    async fn unregister(&self, task_id: &str);
}

/// 调度器注册器：装配层实现的 [`TaskRegistrar`]。
///
/// 持有 scheduler/task_ctx 的共享句柄（与 AppState 装配顺序解耦：
/// 注册器先创建、后 bind，manager 无需感知调度器存在与否）。
pub struct SchedulerRegistrar {
    scheduler: Arc<RwLock<Option<Arc<TaskScheduler>>>>,
    task_ctx: Arc<RwLock<Option<Arc<TaskContext>>>>,
}

impl Default for SchedulerRegistrar {
    fn default() -> Self {
        Self::new()
    }
}

impl SchedulerRegistrar {
    /// 创建注册器（scheduler/task_ctx 初始 None，装配后 bind）。
    pub fn new() -> Self {
        Self {
            scheduler: Arc::new(RwLock::new(None)),
            task_ctx: Arc::new(RwLock::new(None)),
        }
    }

    /// 绑定调度器与任务上下文（start_server 创建 scheduler 后调用；
    /// 无 Provider 时为 None，注册静默跳过）。
    pub async fn bind(
        &self,
        scheduler: Option<Arc<TaskScheduler>>,
        task_ctx: Option<Arc<TaskContext>>,
    ) {
        *self.scheduler.write().await = scheduler;
        *self.task_ctx.write().await = task_ctx;
    }
}

#[async_trait::async_trait]
impl TaskRegistrar for SchedulerRegistrar {
    async fn register(
        &self,
        task: &ScheduledAgentTask,
        handler: Arc<dyn TaskHandler>,
        settled_fire: Option<i64>,
    ) -> Result<(), String> {
        let Some(sched) = self.scheduler.read().await.clone() else {
            return Ok(()); // 调度器未装配（无 Provider）：静默跳过
        };
        let Some(ctx) = self.task_ctx.read().await.clone() else {
            return Ok(());
        };
        let definition = TaskDefinition::new(
            task.id.clone(),
            task.name.clone(),
            task.interval_secs,
            handler,
        )
        // 调度规格以任务自己的为准（`schedule` 显式设置优先，否则 = 间隔制），
        // 错过策略同理（缺省沿用旧的「开机就补跑」）
        .with_schedule(task.effective_schedule(), task.effective_missed());
        sched
            // 传任务自身持久化的上次运行时间：调度器启动时该任务尚未注册
            // （load_state 覆盖不到），不传会被判"从未执行"→ 每次重启立即补跑
            // 另传「已结算的时刻点」：编辑后重新注册时保住游标（见 trait 文档）
            .register_dynamic_task_with_state(definition, task.last_run_at, settled_fire, ctx)
            .await
            .map_err(|e| e.to_string())
    }

    async fn unregister(&self, task_id: &str) {
        if let Some(sched) = self.scheduler.read().await.clone() {
            sched.unregister_task(task_id).await;
        }
    }
}

/* ───────── 底层：执行器（handler，只依赖接口，不依赖 manager） ───────── */

/// 定时智能体任务处理器：到点由 TaskScheduler 调用，在绑定工作区执行 prompt。
pub struct ScheduledAgentTaskHandler {
    agent_lock: Arc<RwLock<Arc<dyn AgentCoordinator>>>,
    session_manager: Arc<dyn SessionManager>,
    /// 会话工作集注册表（ADR-035 §3：任务会话重建后失效缓存）。
    working_sets: Arc<tianyan::agent::working_set::WorkingSetRegistry>,
    task_id: String,
    /// 任务名（写进触发消息的头行：模型据此知道「这是哪个任务」）。
    name: String,
    workspace: String,
    prompt: String,
    /// 结果回写接口（不依赖 manager 具体类型——分层；桥实持 Weak 打破循环）。
    result_sink: Arc<dyn TaskResultSink>,
}

/// 定时任务触发的用户消息：**任务信息头 + 指令原文**。
///
/// 指令原文不含时间——模型此前只能顺着上文猜日期（实测「认知扁展」第 011 篇被
/// 标成 2026-12-20，实际触发 2026-12-23 09:00；顺着时间戳核对还有 4 篇同错）。
/// 头行把任务名与本次触发时刻（含星期、时区）交给模型，「今天是几号」不再需要猜。
fn fire_message(name: &str, prompt: &str, now: chrono::DateTime<chrono::Local>) -> String {
    use chrono::Datelike;
    const WEEKDAYS: [&str; 7] = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];
    let weekday = WEEKDAYS[now.weekday().num_days_from_monday() as usize];
    format!(
        "【定时任务「{name}」触发 · {}（{weekday}，{}）】\n\n{prompt}",
        now.format("%Y-%m-%d %H:%M"),
        now.format("%:z"),
    )
}

impl ScheduledAgentTaskHandler {
    #[allow(clippy::too_many_arguments)] // 构造注入的共享句柄（7 → 8：+ name）；为它套结构体只是多一层壳
    fn new(
        agent_lock: Arc<RwLock<Arc<dyn AgentCoordinator>>>,
        session_manager: Arc<dyn SessionManager>,
        working_sets: Arc<tianyan::agent::working_set::WorkingSetRegistry>,
        task_id: String,
        name: String,
        workspace: String,
        prompt: String,
        result_sink: Arc<dyn TaskResultSink>,
    ) -> Self {
        Self {
            agent_lock,
            session_manager,
            working_sets,
            task_id,
            name,
            workspace,
            prompt,
            result_sink,
        }
    }

    /// 任务专属会话 ID（**幂等**）：`sched-task-{task_id}`——task_id 本身已
    /// 带前缀时不再叠加。
    ///
    /// 历史实现无条件套前缀，task_id 又是 `sched-task-…`，于是产出
    /// `sched-task-sched-task-…` 双前缀（会话列表/tab 标题展示错乱，
    /// 且与任务 id 无法直观对应）。
    fn session_id_for(task_id: &str) -> String {
        if task_id.starts_with("sched-task-") {
            task_id.to_string()
        } else {
            format!("sched-task-{task_id}")
        }
    }

    /// 生效会话 ID：**存量（历史双前缀）会话存在时沿用**——不迁移数据、
    /// 不割裂历史（旧会话继续可见可读）；新任务用规范 ID。
    async fn resolve_session_id(&self) -> String {
        let canonical = Self::session_id_for(&self.task_id);
        let legacy = format!("sched-task-{}", self.task_id);
        if legacy != canonical
            && self
                .session_manager
                .get_session(&legacy)
                .await
                .ok()
                .flatten()
                .is_some()
        {
            return legacy;
        }
        canonical
    }

    /// 确保该任务有绑定工作区的专属会话（首次创建，之后复用；返回会话 ID）。
    async fn ensure_session(&self) -> String {
        let sid = self.resolve_session_id().await;
        if self
            .session_manager
            .get_session(&sid)
            .await
            .ok()
            .flatten()
            .is_some()
        {
            return sid;
        }
        // 工作目录**与消息一次写入**（`create_session_with_header`），不留
        // 「会话已建但目录为空」的中间态——左栏按 `working_directory` 分组，
        // 空串归「默认」组，落在这个窗口里的刷新会把任务会话挂到「默认」下面。
        // 路径检查失败必须告警：早先是 `let _ =` 静默跳过，目录永远绑不上也查不到线索。
        let mut header = SessionHeader::default();
        if Path::new(&self.workspace).is_dir() {
            header.working_directory = Some(self.workspace.clone());
        } else {
            tracing::warn!(
                workspace = %self.workspace,
                session_id = %sid,
                "定时任务的工作目录不存在，任务会话不绑定目录"
            );
        }
        if self
            .session_manager
            .create_session_with_header(
                &sid,
                Message::user(fire_message(&self.name, &self.prompt, chrono::Local::now())),
                header,
            )
            .await
            .is_ok()
        {
            // ADR-039 收口 ②：清空预写消息经工作集（唯一写入口；
            // 缓存同步推进 → 不再需要手动 remove 兜缓存分叉）
            if let Ok(ws) = self.working_sets.ensure(&sid).await {
                let _ = ws.clear_messages().await;
            }
        }
        sid
    }

    /// 调用 agent 执行任务 prompt（绑定工作区），返回结果摘要。
    ///
    /// 返回 `Ok(摘要)`（成功；空响应归一为"(空响应)"）或 `Err(原因)`——
    /// **失败必须走 Err**：旧实现把失败也塞进 `Some("执行失败: …")`，使
    /// `execute()` 的失败分支不可达，调度器统计（run_count/last_error）
    /// 永远显示成功（T0-11：模型调用全挂时用户看不到失败信号）。
    async fn run_agent(&self) -> Result<String, String> {
        let sid = self.ensure_session().await;
        let msg = Message::user(fire_message(&self.name, &self.prompt, chrono::Local::now()));
        let agent = self.agent_lock.read().await.clone();
        match agent.process_message(&sid, &msg, None, None, None).await {
            Ok(resp) => {
                let content = resp.content.trim();
                Ok(if content.is_empty() {
                    "(空响应)".to_string()
                } else {
                    content.chars().take(500).collect()
                })
            }
            Err(e) => Err(e.to_string()),
        }
    }
}

/// 间隔下限（秒）：个人 PC 上更短的间隔只会刷屏（创建 / 更新 / 工具同一口径）。
const MIN_INTERVAL_SECS: u64 = 60;

/// 时刻字符串是否**能被调度器解析**（= 该任务至少存在一个绝对时刻点）。
///
/// 复用 `Schedule` 自己的实现（`most_recent_occurrence` / `next_occurrence_after`
/// 内部走同一个 `parse_time` / `parse_datetime`）——**不在这里写第二份时间解析**：
/// 否则「校验认为合法」与「调度器算不出时刻点（→ 永不触发）」会分叉，正是 H6 的
/// 那类静默失效。日历类规格的 `at` 解析不出来时两个函数都返回 `None`，合法时刻
/// 必有其一（过去的 `Once` 命中前者、未来的命中后者）。
///
/// `Every` 是相对语义（两者恒 `None`），不适用本函数（间隔另有下限校验）。
fn occurrence_resolvable(schedule: &tianyan::scheduler::Schedule, now: i64) -> bool {
    schedule.most_recent_occurrence(now).is_some() || schedule.next_occurrence_after(now).is_some()
}

/// 校验一条**调度规格**（间隔下限 / 日历时刻可解析 / 星期合法）。
///
/// 时刻合法性一律交给 `Schedule` 自己的解析（见 [`occurrence_resolvable`]）。
fn validate_schedule(
    schedule: &tianyan::scheduler::Schedule,
    now: i64,
) -> Result<(), TianyanError> {
    match schedule {
        tianyan::scheduler::Schedule::Every { secs } => {
            if *secs < MIN_INTERVAL_SECS {
                return Err(TianyanError::invalid_input(format!(
                    "server: scheduled_tasks: 间隔最小 {MIN_INTERVAL_SECS} 秒（收到 {secs} 秒）"
                )));
            }
        }
        tianyan::scheduler::Schedule::Daily { at } => {
            if !occurrence_resolvable(schedule, now) {
                return Err(TianyanError::invalid_input(format!(
                    "server: scheduled_tasks: 每天的时刻必须能解析为 HH:MM（收到 {at:?}），\
                     否则这个任务永远不会触发"
                )));
            }
        }
        tianyan::scheduler::Schedule::Weekly { weekdays, at } => {
            // 空 weekdays 的 Weekly 语义上是「永不触发」（`most_recent_occurrence`
            // 直接返回 None），写进磁盘只会留下一个看不见的死任务
            if weekdays.is_empty() {
                return Err(TianyanError::invalid_input(
                    "server: scheduled_tasks: 每周任务至少要选一天（weekdays 不能为空）",
                ));
            }
            if let Some(bad) = weekdays.iter().find(|d| !(1..=7).contains(*d)) {
                return Err(TianyanError::invalid_input(format!(
                    "server: scheduled_tasks: weekdays 取值为 1（周一）…7（周日），收到 {bad}"
                )));
            }
            if !occurrence_resolvable(schedule, now) {
                return Err(TianyanError::invalid_input(format!(
                    "server: scheduled_tasks: 每周的时刻必须能解析为 HH:MM（收到 {at:?}），\
                     否则这个任务永远不会触发"
                )));
            }
        }
        tianyan::scheduler::Schedule::Once { at } => {
            if !occurrence_resolvable(schedule, now) {
                return Err(TianyanError::invalid_input(format!(
                    "server: scheduled_tasks: 一次性任务的时刻必须能解析为本地日期时间\
                     （YYYY-MM-DDTHH:MM，收到 {at:?}）"
                )));
            }
        }
    }
    Ok(())
}

/// **创建请求校验**（REST create 与工具创建共用这一份；`update` 的逐字段校验见
/// [`apply_update`]，两者对「名称 / 指令非空、间隔 ≥ 60 秒」同口径）。
///
/// 为什么创建必须有校验（审查 H6）：
/// - `CreateScheduledTaskRequest.interval_secs` 是 `#[serde(default)]`，缺省 0 会被
///   [`ScheduledAgentTask::effective_schedule`] 兜成 `Every { secs: 1 }` —— 每分钟
///   起一轮**完整 agent**；
/// - `{"schedule":{"kind":"daily","at":"25:99"}}` 照收：时间解析返回 `None` →
///   `most_recent_occurrence` 恒 `None` → 任务写进磁盘却永不触发（静默失效）。
///
/// 非法一律 `invalid_input`（handler 映射 400），不做字符串分类。
pub(crate) fn validate_create(req: &CreateScheduledTaskRequest) -> Result<(), TianyanError> {
    if req.name.trim().is_empty() {
        return Err(TianyanError::invalid_input(
            "server: scheduled_tasks: 任务名称不能为空",
        ));
    }
    if req.prompt.trim().is_empty() {
        return Err(TianyanError::invalid_input(
            "server: scheduled_tasks: 任务指令不能为空",
        ));
    }
    let now = chrono::Utc::now().timestamp();
    match &req.schedule {
        // 显式调度规格优先（`interval_secs` 此时只作旧版本兼容双写）
        Some(schedule) => validate_schedule(schedule, now),
        // 没给 `schedule` → 落到间隔制；缺省 `interval_secs = 0` 在这里被拒
        None => validate_schedule(
            &tianyan::scheduler::Schedule::Every {
                secs: req.interval_secs,
            },
            now,
        ),
    }
}

/// 把**部分字段**更新应用到任务定义（纯函数：校验 + 落盘双写 + 重算 `next_run_at`）。
///
/// 抽成自由函数是为了可测：`update` 要碰调度器注册（装配件），而「哪些字段被改、
/// 改成什么、要不要同步 `interval_secs`、停用时清不清 `next_run_at`」这套语义与
/// 调度器无关。
///
/// `last_run_at` / `last_result` **不动**：它们记录真实历史，编辑定义不该改写它们，
/// 它们也不参与「是否该跑」的判定（那是调度器游标的职责）。
fn apply_update(
    old: &ScheduledAgentTask,
    req: &UpdateScheduledTaskRequest,
    now: i64,
) -> Result<ScheduledAgentTask, TianyanError> {
    let mut task = old.clone();
    if let Some(name) = req.name.as_deref() {
        let name = name.trim();
        if name.is_empty() {
            return Err(TianyanError::invalid_input(
                "server: scheduled_tasks: 任务名称不能为空",
            ));
        }
        task.name = name.to_string();
    }
    if let Some(prompt) = req.prompt.as_deref() {
        let prompt = prompt.trim();
        if prompt.is_empty() {
            return Err(TianyanError::invalid_input(
                "server: scheduled_tasks: 任务指令不能为空",
            ));
        }
        task.prompt = prompt.to_string();
    }
    if let Some(workspace) = req.workspace.as_deref() {
        // 空串是合法值（= 默认目录），不做非空校验
        task.workspace = workspace.trim().to_string();
    }
    match (&req.schedule, req.interval_secs) {
        // `schedule` 优先（整体替换）；只给 `interval_secs` 时等价于间隔制
        (Some(schedule), _) => task.schedule = Some(schedule.clone()),
        (None, Some(secs)) => task.schedule = Some(tianyan::scheduler::Schedule::Every { secs }),
        (None, None) => {}
    }
    if let Some(missed) = req.missed {
        task.missed = Some(missed);
    }
    if let Some(enabled) = req.enabled {
        task.enabled = enabled;
    }
    // 本次给的调度规格按**创建同口径**完整校验（间隔下限 / 时刻可解析 / 星期合法）——
    // `{"kind":"daily","at":"25:99"}` 这类「解析不出来 → 永不触发」的规格必须在这里
    // 就拒掉，而不是悄悄写进磁盘。
    match (&req.schedule, req.interval_secs) {
        (Some(schedule), _) => validate_schedule(schedule, now)?,
        (None, Some(secs)) => {
            validate_schedule(&tianyan::scheduler::Schedule::Every { secs }, now)?
        }
        (None, None) => {}
    }
    // 没改规格的编辑仍守住间隔下限（与既有行为一致）：历史脏数据（如 at 解析不出来的
    // 旧任务）不该连改名 / 停用都做不到，所以这里只查间隔，不重查日历时刻。
    if let tianyan::scheduler::Schedule::Every { secs } = task.effective_schedule() {
        if secs < MIN_INTERVAL_SECS {
            return Err(TianyanError::invalid_input(format!(
                "server: scheduled_tasks: 间隔最小 {MIN_INTERVAL_SECS} 秒（收到 {secs} 秒）"
            )));
        }
    }
    // 落盘双写：`schedule` → `interval_secs`（旧版本读新文件仍能跑）
    task.sync_legacy_interval();
    task.next_run_at = if task.enabled {
        task.estimated_next_run(now)
    } else {
        None
    };
    Ok(task)
}

/// 执行结果 → （回写文本, 任务结果）映射单点。
///
/// 失败必须映射为 [`TaskResult::failed`]（T0-11）：调度器据此统计
/// `run_count` / `last_error`，失败走 success 会让失败完全静默。
fn map_run_outcome(run: Result<String, String>) -> (String, TaskResult) {
    match run {
        Ok(text) => (text, TaskResult::success(1)),
        Err(e) => (
            format!("执行失败: {e}"),
            TaskResult::failed(TianyanError::Custom(format!(
                "server: scheduled_tasks: 定时智能体任务执行失败：{e}"
            ))),
        ),
    }
}

/// 把任务清单渲染成一句话（「按名称找任务」失败时的提示用）。
///
/// 让模型**看到有哪些任务**再重试，比只回一句「找不到」有用得多——这也正是不再
/// 额外需要一个「列出定时任务」工具的理由。
fn describe_all(tasks: &[ScheduledAgentTask]) -> String {
    if tasks.is_empty() {
        return "（当前没有任何定时任务）".to_string();
    }
    tasks
        .iter()
        .map(|t| {
            format!(
                "「{}」id={} · {}{}",
                t.name,
                t.id,
                t.effective_schedule().describe(),
                if t.enabled { "" } else { " · 已停用" }
            )
        })
        .collect::<Vec<_>>()
        .join("；")
}

#[async_trait::async_trait]
impl TaskHandler for ScheduledAgentTaskHandler {
    async fn execute(&self, _ctx: &TaskContext) -> TaskResult {
        // 失败可见化（T0-11）：摘要照写（用户能读到原因），但任务状态必须
        // 是 failed（否则调度器统计把失败当成功）。
        let (text, result) = map_run_outcome(self.run_agent().await);
        // 结果经接口回写（manager 已销毁时 upgrade 失败跳过——应用关停中）
        self.result_sink.record_result(&self.task_id, &text).await;
        result
    }

    fn name(&self) -> &str {
        "scheduled_agent_task"
    }
}

/* ───────── 顶层：任务管理器（经接口注册，不持有 scheduler/handler 依赖） ───────── */

/// 定时智能体任务管理器：持久化 + 注册进 TaskScheduler + 列表/结果。
pub struct ScheduledAgentTaskManager {
    agent_lock: Arc<RwLock<Arc<dyn AgentCoordinator>>>,
    session_manager: Arc<dyn SessionManager>,
    /// 会话工作集注册表（ADR-035 §3：任务会话重建（清空消息）后须失效缓存——
    /// 同一 sid 在 TTL 内重复运行时，旁路清空会留下残旧缓存）。
    working_sets: Arc<tianyan::agent::working_set::WorkingSetRegistry>,
    file_path: PathBuf,
    tasks: Arc<RwLock<HashMap<String, ScheduledAgentTask>>>,
    /// 任务注册接口（装配层注入；不持有 scheduler——分层）。
    registrar: Arc<dyn TaskRegistrar>,
}

/// 临时文件序号（同进程并发保存时不撞名，避免互相删掉对方正在写的临时文件）。
static TMP_FILE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// 目标文件同目录下的临时文件名：`{filename}.tmp.{pid}.{nanos}.{seq}`。
///
/// 与目标同目录 → `rename` 不跨卷（失败也不会留下「写了一半的正式文件」）。
fn tmp_sibling_path(path: &Path) -> PathBuf {
    let base = sibling_base_name(path);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = TMP_FILE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = format!("{base}.tmp.{}.{nanos}.{seq}", std::process::id());
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

/// 坏文件隔离副本路径：同目录 `{filename}.corrupt-{unix_secs}`。
fn corrupt_backup_path(path: &Path) -> PathBuf {
    let base = sibling_base_name(path);
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let name = format!("{base}.corrupt-{secs}");
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(name),
        _ => PathBuf::from(name),
    }
}

/// 目标文件的文件名部分（派生同目录临时 / 备份文件名用）。
fn sibling_base_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "scheduled_agent_tasks.json".to_string())
}

/// 原子写入：同目录临时文件 → `rename` 覆盖目标。
///
/// 形态与 `tianyan-service-config::loader::write_atomic` 一致：写或 `rename` 失败
/// 都会清理临时文件并把 IO 错误包装成 `TianyanError` 上抛（调用方只 `warn!/error!`，
/// 不静默吞掉）。目标已存在时 `rename` 直接覆盖（POSIX `rename` /
/// Windows `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`）。
fn write_file_atomic(path: &Path, content: &str) -> Result<(), TianyanError> {
    let tmp_path = tmp_sibling_path(path);

    if let Err(e) = std::fs::write(&tmp_path, content) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(TianyanError::Custom(format!(
            "server: scheduled_tasks: 写临时文件失败（{}）：{e}",
            tmp_path.display()
        )));
    }

    if let Err(e) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(TianyanError::Custom(format!(
            "server: scheduled_tasks: 替换任务文件失败（{}）：{e}",
            path.display()
        )));
    }

    Ok(())
}

/// 坏文件隔离（best effort）：同目录 `{filename}.corrupt-{unix_secs}`。
///
/// 先试改名（原路径清空 → 下次保存直接写新文件、下次启动不再重复隔离同一份坏
/// 文件）；改名失败退回复制；两者都失败仅 `warn`，不阻断启动。
fn quarantine_corrupt_file(path: &Path) -> Option<PathBuf> {
    if !path.is_file() {
        return None;
    }
    let backup = corrupt_backup_path(path);
    if std::fs::rename(path, &backup).is_ok() {
        return Some(backup);
    }
    match std::fs::copy(path, &backup) {
        Ok(_) => Some(backup),
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                backup = %backup.display(),
                error = %e,
                "定时任务文件损坏，且未能隔离坏文件（忽略，按空表继续）"
            );
            None
        }
    }
}

/// 读取并解析任务定义文件；`None` = 按空表继续。
///
/// 三种情形：文件缺失（首次运行，静默）；读取失败（`warn`）；解析失败则隔离坏
/// 文件并 `warn!`。旧实现在后两种失败上都直接 `return`——一次半写（非原子写
/// 留下的半截 JSON）就让**全部**用户定时任务无声消失，且现场无据可查。对照
/// `core/src/scheduler/task_scheduler.rs` 的 `scheduler_state.json` 做法
/// （另存 `.corrupt` 并 `warn!`）。
fn read_tasks_file(path: &Path) -> Option<Vec<ScheduledAgentTask>> {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None, // 首次运行
        Err(e) => {
            tracing::warn!(
                path = %path.display(),
                error = %e,
                "定时任务文件读取失败（按空表继续；下次创建/编辑会重写该文件）"
            );
            return None;
        }
    };
    match serde_json::from_str::<Vec<ScheduledAgentTask>>(&content) {
        Ok(list) => Some(list),
        Err(e) => {
            let backup = quarantine_corrupt_file(path);
            tracing::warn!(
                path = %path.display(),
                backup = %backup
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| "（隔离失败）".to_string()),
                error = %e,
                "定时任务文件损坏（已隔离为 .corrupt-<ts> 副本；本次按空表继续——请据副本恢复或重新创建）"
            );
            None
        }
    }
}

impl ScheduledAgentTaskManager {
    /// 创建管理器（data_dir 用于持久化任务定义；agent_lock 随热重载更新）。
    pub fn new(
        agent_lock: Arc<RwLock<Arc<dyn AgentCoordinator>>>,
        session_manager: Arc<dyn SessionManager>,
        data_dir: &Path,
        registrar: Arc<dyn TaskRegistrar>,
        working_sets: Arc<tianyan::agent::working_set::WorkingSetRegistry>,
    ) -> Self {
        Self {
            agent_lock,
            session_manager,
            working_sets,
            file_path: data_dir.join("scheduled_agent_tasks.json"),
            tasks: Arc::new(RwLock::new(HashMap::new())),
            registrar,
        }
    }

    /// 从磁盘加载任务定义（含 ADR-024 迁移：旧 cron → interval_secs，回写迁移结果）。
    async fn load(&self) {
        // 文件缺失（首次运行）或损坏（已隔离 + warn，见 read_tasks_file）→ 按空表继续
        let Some(list) = read_tasks_file(&self.file_path) else {
            return;
        };
        let mut tasks = HashMap::new();
        let mut migrated = false;
        for mut t in list {
            if t.interval_secs == 0 {
                // 旧 cron 模式 → 间隔换算；无法识别回退每日一次
                let translated = t
                    .cron
                    .as_deref()
                    .and_then(tianyan::scheduler::interval_from_cron);
                t.interval_secs = translated.unwrap_or(86400);
                if translated.is_none() {
                    tracing::warn!(
                        task = %t.name,
                        cron = ?t.cron,
                        fallback_secs = t.interval_secs,
                        "旧 cron 无法换算为间隔（ADR-024），回退每日一次"
                    );
                }
                migrated = true;
            }
            tasks.insert(t.id.clone(), t);
        }
        if migrated {
            tracing::info!("定时任务已从 cron 迁移为间隔制（ADR-024）");
            // 先放入内存再触发一次落盘（由 save 完成）
            *self.tasks.write().await = tasks;
            self.save().await;
            return;
        }
        *self.tasks.write().await = tasks;
    }

    /// 持久化任务定义到磁盘。
    async fn save(&self) {
        let tasks = self.tasks.read().await;
        let list: Vec<&ScheduledAgentTask> = tasks.values().collect();
        match serde_json::to_string_pretty(&list) {
            Ok(json) => {
                // 原子写（同目录 temp → rename）：旧实现是裸 `std::fs::write` 且
                // `let _ =` 全吞 Err——截断 / 断电 / 磁盘满会留下半截 JSON，
                // 下次启动 `load()` 反序列化失败 → 全部用户定时任务无声消失。
                if let Err(e) = write_file_atomic(&self.file_path, &json) {
                    tracing::error!(
                        path = %self.file_path.display(),
                        error = %e,
                        "定时任务持久化失败（内存态仍有效；下次保存会重试落盘）"
                    );
                }
            }
            Err(e) => tracing::error!(error = %e, "定时任务持久化失败"),
        }
    }

    /// 启动时加载持久化任务并注册进调度器（重启恢复）。
    pub async fn load_and_register(self: &Arc<Self>) {
        self.load().await;
        let tasks = self.tasks.read().await.clone();
        for task in tasks.values() {
            if task.enabled {
                // 启动恢复：不传已结算时刻点（保持既有的「错过就补跑一次」语义）
                self.register(task, None).await;
            }
        }
        tracing::info!(count = tasks.len(), "已恢复并注册定时智能体任务");
    }

    /// 创建定时任务（持久化 + 注册进调度器）。
    ///
    /// **调用方必须先过 [`validate_create`]**：本方法只负责「落盘 + 注册」，不做参数
    /// 校验（`create` 的签名保持「总是成功」，装配层的工具通道消费者直调它）。REST
    /// 路径在 `handlers::create_task` 里先校验（→ 400）再调用。
    pub async fn create(self: &Arc<Self>, req: &CreateScheduledTaskRequest) -> ScheduledAgentTask {
        let mut task = ScheduledAgentTask::new(
            req.name.clone(),
            req.interval_secs,
            req.workspace.clone(),
            req.prompt.clone(),
        );
        // 新接口：显式调度规格 / 错过策略（旧客户端只给 interval_secs → 走间隔制）
        task.schedule = req.schedule.clone();
        task.missed = req.missed;
        // 落盘双写：`schedule` → `interval_secs`（旧版本读新文件仍能跑）
        task.sync_legacy_interval();
        task.next_run_at = task.estimated_next_run(chrono::Utc::now().timestamp());
        self.tasks
            .write()
            .await
            .insert(task.id.clone(), task.clone());
        self.save().await;
        if task.enabled {
            self.register(&task, None).await;
        }
        tracing::info!(
            name = %task.name,
            schedule = %task.effective_schedule().describe(),
            missed = %task.effective_missed().describe(),
            workspace = %task.workspace,
            "已创建定时智能体任务",
        );
        task
    }

    /// 更新定时任务（**部分字段**语义；不存在 → `not_found`，参数非法 → `invalid_input`）。
    ///
    /// 三件必须做对的事：
    /// 1. **重建 handler**：执行器在构造时就把 `workspace` / `prompt` 克隆走了，
    ///    改完不重新注册等于什么都没改（下次触发仍按旧指令跑）；
    /// 2. **不误触发**：注销会丢掉调度器的内存游标，调度规格没变时要把「当前时刻点
    ///    已结算」带回去（见 [`TaskRegistrar::register`]）——只改提示词不该让任务
    ///    多跑一次；改了规格则从零判定（用户期望新时刻表立即生效）；
    /// 3. **落盘双写**：`schedule` → `interval_secs`（旧版本读新文件仍能跑）。
    ///
    /// `last_run_at` / `last_result` 一律保留：它们记录的是**真实历史**，编辑定义
    /// 不改变「上次什么时候真的跑过」，也不该被用来当「是否该跑」的初值。
    pub async fn update(
        self: &Arc<Self>,
        id: &str,
        req: &UpdateScheduledTaskRequest,
    ) -> Result<ScheduledAgentTask, TianyanError> {
        let old = self.tasks.read().await.get(id).cloned().ok_or_else(|| {
            TianyanError::not_found(format!("server: scheduled_tasks: 定时任务不存在：{id}"))
        })?;

        let now = chrono::Utc::now().timestamp();
        // 字段语义（校验 / 双写 / 重算 next_run）在纯函数里，单独可测
        let task = apply_update(&old, req, now)?;
        // 调度规格是否变了：决定重新注册时要不要带上「当前时刻点已结算」
        let schedule_changed = task.effective_schedule() != old.effective_schedule();

        self.tasks
            .write()
            .await
            .insert(task.id.clone(), task.clone());
        self.save().await;

        // 先注销旧注册（其 handler 持旧 workspace/prompt 的克隆），再按 enabled 重注册
        self.unregister(id).await;
        if task.enabled {
            let settled = if schedule_changed {
                None // 新规格从零判定（该补跑就补跑）
            } else {
                task.effective_schedule().most_recent_occurrence(now)
            };
            self.register(&task, settled).await;
        }

        tracing::info!(
            id = %task.id,
            name = %task.name,
            schedule = %task.effective_schedule().describe(),
            missed = %task.effective_missed().describe(),
            enabled = task.enabled,
            schedule_changed,
            "已更新定时智能体任务",
        );
        Ok(task)
    }

    /// 删除定时任务（注销 + 移除持久化）。
    pub async fn delete(&self, id: &str) -> bool {
        self.unregister(id).await;
        let removed = self.tasks.write().await.remove(id).is_some();
        if removed {
            self.save().await;
        }
        removed
    }

    /// 列出全部定时任务（按创建时间升序）。
    pub async fn list(&self) -> Vec<ScheduledAgentTask> {
        let tasks = self.tasks.read().await;
        let mut v: Vec<ScheduledAgentTask> = tasks.values().cloned().collect();
        v.sort_by_key(|a| a.created_at);
        v
    }

    /// 按「id 或名称」定位任务（`update_scheduled_task` 工具用：智能体手里通常只有名称）。
    ///
    /// 规则：先精确匹配 id；再按名称匹配（忽略首尾空白与大小写）。**多义即报错**——
    /// 猜一条去改，比让模型再问一句的代价大得多。
    pub async fn resolve_key(&self, key: &str) -> Result<String, TianyanError> {
        let key = key.trim();
        let tasks = self.list().await;
        if tasks.iter().any(|t| t.id == key) {
            return Ok(key.to_string());
        }
        let lowered = key.to_lowercase();
        let hits: Vec<&ScheduledAgentTask> = tasks
            .iter()
            .filter(|t| t.name.trim().to_lowercase() == lowered)
            .collect();
        match hits.len() {
            1 => Ok(hits[0].id.clone()),
            0 => Err(TianyanError::not_found(format!(
                "server: scheduled_tasks: 找不到定时任务「{key}」；现有任务：{}",
                describe_all(&tasks)
            ))),
            _ => Err(TianyanError::invalid_input(format!(
                "server: scheduled_tasks: 有 {} 个任务都叫「{key}」，请改用 id 指定：{}",
                hits.len(),
                hits.iter()
                    .map(|t| format!("{}（id={}）", t.name, t.id))
                    .collect::<Vec<_>>()
                    .join("；")
            ))),
        }
    }

    /// 记录一次执行结果（handler 经接口回写；更新 last_run_at / last_result / next_run_at）。
    pub async fn record_result(&self, id: &str, result: &str) {
        let now = chrono::Utc::now().timestamp();
        {
            let mut tasks = self.tasks.write().await;
            if let Some(t) = tasks.get_mut(id) {
                t.last_run_at = Some(now);
                t.last_result = Some(result.to_string());
                // 下次时间按**调度规格**算：日历类任务不是「现在 + 间隔」
                t.next_run_at = t.estimated_next_run(now);
                // 一次性任务：跑完即停用（不再注册、不再补跑）
                if matches!(
                    t.effective_schedule(),
                    tianyan::scheduler::Schedule::Once { .. }
                ) {
                    t.enabled = false;
                    t.next_run_at = None;
                }
            }
        }
        self.save().await;
    }

    /// 结果回写接口（handler 用；桥实持 Weak 打破循环）。
    fn result_sink(self: &Arc<Self>) -> Arc<dyn TaskResultSink> {
        Arc::new(ResultSinkBridge::new(self))
    }

    /// 将单个任务注册进调度器（构建 handler，经 registrar 接口注册）。
    ///
    /// `settled_fire` 见 [`TaskRegistrar::register`]（编辑后重新注册时保住游标）。
    async fn register(self: &Arc<Self>, task: &ScheduledAgentTask, settled_fire: Option<i64>) {
        let handler = Arc::new(ScheduledAgentTaskHandler::new(
            self.agent_lock.clone(),
            self.session_manager.clone(),
            self.working_sets.clone(),
            task.id.clone(),
            task.name.clone(),
            task.workspace.clone(),
            task.prompt.clone(),
            self.result_sink(),
        ));
        if let Err(e) = self.registrar.register(task, handler, settled_fire).await {
            tracing::warn!(error = %e, task = %task.id, "定时智能体任务注册失败");
        }
    }

    /// 从调度器注销任务（经 registrar 接口）。
    async fn unregister(&self, id: &str) {
        self.registrar.unregister(id).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// T0-11（主回归）：执行失败必须映射为 `TaskResult::failed`。
    ///
    /// 判别力：旧实现 `run_agent` 把失败也塞进 `Some(...)`，`execute()` 的
    /// `result.is_some()` 恒真 → 失败分支不可达，调度器统计永远成功。
    #[test]
    fn test_failed_run_maps_to_failed_task_result() {
        let (text, result) = map_run_outcome(Err("模型调用失败：connect timeout".to_string()));
        assert!(!result.success, "失败执行必须映射为 failed（T0-11）");
        assert_eq!(result.processed_count, 0);
        let err = result.error.expect("failed 必须携带错误").to_string();
        assert!(
            err.contains("模型调用失败"),
            "错误原因必须透传，实际: {err}"
        );
        assert!(
            text.contains("执行失败"),
            "回写文本应可见失败，实际: {text}"
        );
    }

    /// 成功路径不受影响（摘要 + 计数 1）。
    #[test]
    fn test_success_run_maps_to_success_task_result() {
        let (text, result) = map_run_outcome(Ok("任务完成摘要".to_string()));
        assert!(result.success);
        assert_eq!(result.processed_count, 1);
        assert_eq!(text, "任务完成摘要");
        assert!(result.error.is_none());
    }

    /// 定时任务触发消息：任务信息头（任务名 + 触发时刻 + 星期 + 时区）+ 指令原文。
    #[test]
    fn fire_message_has_name_time_and_prompt() {
        use chrono::TimeZone;
        let now = chrono::Local
            .with_ymd_and_hms(2026, 12, 23, 9, 0, 0)
            .single()
            .expect("本地时间");
        let msg = fire_message("认知拓展", "写第 012 篇笔记", now);
        assert!(msg.contains("定时任务「认知拓展」触发"), "{msg}");
        assert!(msg.contains("2026-12-23 09:00"), "{msg}");
        assert!(msg.contains("周三"), "{msg}");
        assert!(msg.ends_with("写第 012 篇笔记"), "{msg}");
    }

    /// 会话 ID 生成幂等：task_id 已带 `sched-task-` 前缀时不再叠加
    /// （历史 bug：`sched-task-sched-task-…` 双前缀）。
    #[test]
    fn test_session_id_for_is_idempotent() {
        assert_eq!(
            ScheduledAgentTaskHandler::session_id_for("sched-task-abc"),
            "sched-task-abc"
        );
        assert_eq!(
            ScheduledAgentTaskHandler::session_id_for("abc"),
            "sched-task-abc"
        );
    }

    /// 编辑测试样本：间隔制任务，已跑过一次（有历史）。
    fn sched_sample() -> ScheduledAgentTask {
        let mut t = ScheduledAgentTask::new(
            "收盘复盘".to_string(),
            1800,
            "F:\\trade".to_string(),
            "跑收盘管线".to_string(),
        );
        t.last_run_at = Some(1_700_000_000);
        t.last_result = Some("上次结果".to_string());
        t.next_run_at = Some(1_700_001_800);
        t
    }

    /// 只改指令：调度规格与历史都不动（改 prompt 不该改变「何时跑」）。
    #[test]
    fn update_only_prompt_keeps_schedule_and_history() {
        let old = sched_sample();
        let req = UpdateScheduledTaskRequest {
            prompt: Some("换成新的指令".to_string()),
            ..Default::default()
        };
        let now = 1_800_000_000;
        let task = apply_update(&old, &req, now).expect("只改指令应成功");
        assert_eq!(task.prompt, "换成新的指令");
        assert_eq!(task.name, old.name, "没传的字段保持原值");
        assert_eq!(task.workspace, old.workspace);
        assert_eq!(task.effective_schedule(), old.effective_schedule());
        assert_eq!(task.interval_secs, old.interval_secs);
        assert_eq!(task.last_run_at, old.last_run_at, "历史保留");
        assert_eq!(task.last_result, old.last_result);
        assert_eq!(task.next_run_at, Some(now + 1800), "next_run 按规格重算");
    }

    /// 改调度规格：日历类要**双写** `interval_secs`（旧版本读新文件仍能跑）。
    #[test]
    fn update_schedule_dual_writes_interval() {
        let old = sched_sample();
        let req = UpdateScheduledTaskRequest {
            schedule: Some(tianyan::scheduler::Schedule::Daily { at: "15:30".into() }),
            ..Default::default()
        };
        let task = apply_update(&old, &req, 1_800_000_000).expect("改调度应成功");
        assert_eq!(
            task.interval_secs,
            24 * 3600,
            "落盘双写等价间隔（旧版本可读）"
        );
        assert_eq!(
            task.effective_schedule(),
            tianyan::scheduler::Schedule::Daily { at: "15:30".into() }
        );
    }

    /// 只给 `interval_secs`（旧客户端）→ 等价于间隔制。
    #[test]
    fn update_interval_secs_means_every() {
        let old = sched_sample();
        let req = UpdateScheduledTaskRequest {
            interval_secs: Some(3600),
            ..Default::default()
        };
        let task = apply_update(&old, &req, 1_800_000_000).expect("改间隔应成功");
        assert_eq!(
            task.effective_schedule(),
            tianyan::scheduler::Schedule::Every { secs: 3600 }
        );
        assert_eq!(task.interval_secs, 3600);
    }

    /// 停用：清 `next_run_at`（列表显示「待定」），定义与历史保留。
    #[test]
    fn update_disable_clears_next_run_but_keeps_definition() {
        let old = sched_sample();
        let req = UpdateScheduledTaskRequest {
            enabled: Some(false),
            ..Default::default()
        };
        let task = apply_update(&old, &req, 1_800_000_000).expect("停用应成功");
        assert!(!task.enabled);
        assert!(task.next_run_at.is_none(), "停用后不该再显示下次时间");
        assert_eq!(task.prompt, old.prompt, "停用不动定义");
        assert_eq!(task.last_run_at, old.last_run_at);
    }

    /// 非法输入：空名称 / 空指令 / 间隔过短 → `invalid_input`（handler 映射 400）。
    #[test]
    fn update_rejects_invalid_inputs() {
        let old = sched_sample();
        let now = 1_800_000_000;
        for req in [
            UpdateScheduledTaskRequest {
                name: Some("   ".into()),
                ..Default::default()
            },
            UpdateScheduledTaskRequest {
                prompt: Some(String::new()),
                ..Default::default()
            },
            UpdateScheduledTaskRequest {
                interval_secs: Some(10),
                ..Default::default()
            },
            UpdateScheduledTaskRequest {
                schedule: Some(tianyan::scheduler::Schedule::Every { secs: 59 }),
                ..Default::default()
            },
        ] {
            let err = apply_update(&old, &req, now).expect_err("非法输入必须报错");
            assert!(
                err.is_invalid_input(),
                "应判定为 invalid_input，实际：{err}"
            );
        }
    }

    /// 工作区允许空串（= 默认目录）：这是合法值，不是「未提供」。
    #[test]
    fn update_accepts_empty_workspace() {
        let old = sched_sample();
        let req = UpdateScheduledTaskRequest {
            workspace: Some(String::new()),
            ..Default::default()
        };
        let task = apply_update(&old, &req, 1_800_000_000).expect("空工作区应合法");
        assert!(task.workspace.is_empty());
    }

    /// 创建请求样本：合法的最小请求（间隔制 60 秒）。
    fn create_sample() -> CreateScheduledTaskRequest {
        CreateScheduledTaskRequest {
            name: "收盘复盘".to_string(),
            interval_secs: 60,
            schedule: None,
            missed: None,
            workspace: "F:\\trade".to_string(),
            prompt: "跑收盘管线".to_string(),
        }
    }

    /// 审查 H6：**缺省 `interval_secs`（= 0）的创建请求必须被拒**。
    ///
    /// 判别力：`CreateScheduledTaskRequest.interval_secs` 是 `#[serde(default)]`，
    /// 缺省 0 会被 `effective_schedule()` 兜成 `Every { secs: 1 }` → 每分钟起一轮
    /// 完整 agent。把 `validate_create` 里 `None` 分支的间隔校验删掉，本用例立刻红。
    #[test]
    fn create_rejects_default_interval_secs() {
        let req: CreateScheduledTaskRequest = serde_json::from_str(
            r#"{"name":"收盘复盘","workspace":"F:\\trade","prompt":"跑收盘管线"}"#,
        )
        .expect("缺省 interval_secs 的请求应可解析");
        assert_eq!(req.interval_secs, 0, "缺省即 0 —— 这是 H6 的入口");
        assert!(
            req.schedule.is_none() && req.missed.is_none(),
            "缺省 schedule/missed 也是 None"
        );
        let err = validate_create(&req).expect_err("缺省间隔必须被拒");
        assert!(
            err.is_invalid_input(),
            "应是 invalid_input（handler 映射 400），实际：{err}"
        );
    }

    /// 间隔下限 60 秒：59 拒、60 过（`schedule=None + interval_secs` 与
    /// `schedule=Every` 两种写法同口径）。
    #[test]
    fn create_interval_bounds_are_60_secs() {
        let mut req = create_sample();
        req.interval_secs = 59;
        let err = validate_create(&req).expect_err("interval_secs = 59 必须被拒");
        assert!(err.is_invalid_input(), "实际：{err}");

        req.interval_secs = 60;
        validate_create(&req).expect("interval_secs = 60 应通过");

        req.schedule = Some(tianyan::scheduler::Schedule::Every { secs: 59 });
        let err = validate_create(&req).expect_err("Every { secs: 59 } 必须被拒");
        assert!(err.is_invalid_input(), "实际：{err}");

        req.schedule = Some(tianyan::scheduler::Schedule::Every { secs: 60 });
        validate_create(&req).expect("Every { secs: 60 } 应通过");
    }

    /// 空名称 / 空指令：创建与更新同口径（去空白后非空）。
    #[test]
    fn create_rejects_blank_name_and_prompt() {
        let mut req = create_sample();
        req.name = "   ".to_string();
        assert!(validate_create(&req)
            .expect_err("空名称必须被拒")
            .is_invalid_input());

        let mut req = create_sample();
        req.prompt = String::new();
        assert!(validate_create(&req)
            .expect_err("空指令必须被拒")
            .is_invalid_input());
    }

    /// 日历类规格的**时刻必须可解析**：`25:99` 这类「解析不出来 → 永不触发」的
    /// 规格必须在创建时被拒（H6 的第二个入口）。
    ///
    /// 判别力：时刻合法性走 `Schedule` 自己的解析（`most_recent_occurrence` /
    /// `next_occurrence_after`）——只校验 `Every` 间隔的实现会让下面每一条都通过。
    #[test]
    fn create_rejects_unparsable_calendar_schedules() {
        let mut req = create_sample();
        for bad in [
            tianyan::scheduler::Schedule::Daily { at: "25:99".into() },
            tianyan::scheduler::Schedule::Daily { at: String::new() },
            tianyan::scheduler::Schedule::Weekly {
                weekdays: vec![1],
                at: "25:99".into(),
            },
            tianyan::scheduler::Schedule::Weekly {
                weekdays: vec![],
                at: "09:00".into(),
            },
            tianyan::scheduler::Schedule::Weekly {
                weekdays: vec![0],
                at: "09:00".into(),
            },
            tianyan::scheduler::Schedule::Weekly {
                weekdays: vec![8],
                at: "09:00".into(),
            },
            tianyan::scheduler::Schedule::Once {
                at: "not-a-date".into(),
            },
            tianyan::scheduler::Schedule::Once {
                at: "2026-13-45T99:99".into(),
            },
        ] {
            req.schedule = Some(bad.clone());
            let err = validate_create(&req).expect_err(&format!("非法调度必须被拒：{bad:?}"));
            assert!(err.is_invalid_input(), "{bad:?} → 实际：{err}");
        }
    }

    /// 正常创建**仍然成功**：合法的间隔制与三种日历类规格都放行。
    #[test]
    fn create_accepts_valid_requests() {
        validate_create(&create_sample()).expect("合法间隔制应通过");

        for ok in [
            tianyan::scheduler::Schedule::Daily { at: "15:30".into() },
            tianyan::scheduler::Schedule::Weekly {
                weekdays: vec![1, 3, 5],
                at: "09:00".into(),
            },
            tianyan::scheduler::Schedule::Once {
                at: "2099-11-05T15:30".into(),
            },
        ] {
            let mut req = create_sample();
            req.schedule = Some(ok.clone());
            validate_create(&req).unwrap_or_else(|e| panic!("合法调度应通过 {ok:?}：{e}"));
        }
    }

    /// 更新路径同口径：`daily at` 非法同样 `invalid_input`（不能只在创建拦、
    /// 编辑时又放进一个永不触发的规格）。
    #[test]
    fn update_rejects_unparsable_calendar_schedule() {
        let old = sched_sample();
        let req = UpdateScheduledTaskRequest {
            schedule: Some(tianyan::scheduler::Schedule::Daily { at: "25:99".into() }),
            ..Default::default()
        };
        let err = apply_update(&old, &req, 1_800_000_000).expect_err("非法时刻必须被拒");
        assert!(err.is_invalid_input(), "实际：{err}");
    }

    /// 「按 id 或名称定位」的**歧义**与**候选提示**（工具侧 `task` 参数靠它）。
    ///
    /// 纯函数层面测 `describe_all`：定位失败时错误必须带上现有任务清单——模型据此
    /// 重试，而不是收到一句「找不到」就再无抓手。
    #[test]
    fn describe_all_lists_tasks_with_id_and_schedule() {
        let a = sched_sample();
        let mut b = sched_sample();
        b.id = "sched-task-b".to_string();
        b.name = "早盘巡检".to_string();
        b.enabled = false;
        let text = describe_all(&[a.clone(), b]);
        assert!(text.contains(&a.name), "必须列出名称：{text}");
        assert!(text.contains(&a.id), "必须列出 id（重试要用它）：{text}");
        assert!(text.contains("每 1800 秒"), "必须给出当前调度：{text}");
        assert!(text.contains("已停用"), "停用状态要标出来：{text}");
        assert_eq!(
            describe_all(&[]),
            "（当前没有任何定时任务）",
            "空清单也要有可读提示"
        );
    }

    /// 审查 Q1-2：**坏 JSON 必须被隔离留证**，不能再静默吞掉。
    ///
    /// 判别力：旧 `load()` 解析失败直接 `return`——坏文件既不备份也不告警，
    /// 下一次成功保存还会把它覆盖掉，现场彻底无据可查。这里直接打
    /// `read_tasks_file`（`load()` 的解析/隔离那一半）：返回 `None`（按空表继续、
    /// 不 panic），且同目录留下 `.corrupt-<ts>` 副本，内容与坏文件逐字一致。
    #[test]
    fn read_tasks_file_quarantines_corrupt_json() {
        let dir = tempfile::tempdir().expect("创建临时目录");
        let path = dir.path().join("scheduled_agent_tasks.json");
        let broken = r#"[{"id":"sched-task-x","name":"半截的""#;
        std::fs::write(&path, broken).expect("写入坏文件");

        assert!(
            read_tasks_file(&path).is_none(),
            "解析失败必须按空表继续（不得 panic，也不得把坏数据当空任务塞进去）"
        );

        let backups: Vec<PathBuf> = std::fs::read_dir(dir.path())
            .expect("列目录")
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .map(|n| n.to_string_lossy().contains(".corrupt-"))
                    .unwrap_or(false)
            })
            .collect();
        assert_eq!(
            backups.len(),
            1,
            "坏文件必须隔离出恰好一份副本：{backups:?}"
        );
        assert!(
            backups[0]
                .file_name()
                .expect("文件名")
                .to_string_lossy()
                .starts_with("scheduled_agent_tasks.json.corrupt-"),
            "副本命名应为 <name>.corrupt-<ts>：{:?}",
            backups[0]
        );
        assert_eq!(
            std::fs::read_to_string(&backups[0]).expect("读副本"),
            broken,
            "副本内容必须逐字保留（否则无从排查）"
        );
        assert!(!path.exists(), "坏文件应被改名隔离（原路径清空）");
    }

    /// 审查 Q1-2：缺失文件 = 首次运行，静默返回空表（不产生 `.corrupt` 噪音）。
    #[test]
    fn read_tasks_file_missing_is_silent() {
        let dir = tempfile::tempdir().expect("创建临时目录");
        let path = dir.path().join("scheduled_agent_tasks.json");
        assert!(read_tasks_file(&path).is_none());
        assert_eq!(
            std::fs::read_dir(dir.path()).expect("列目录").count(),
            0,
            "缺失文件不该留下任何副产物"
        );
    }

    /// 审查 Q1-2：**原子写**——`save()` 的落盘那一步必须写出合法 JSON、内容完整，
    /// 且不留下 `.tmp` 残骸（旧实现是裸 `std::fs::write` + `let _ =` 全吞 Err）。
    #[test]
    fn write_file_atomic_leaves_valid_json_and_no_tmp() {
        let dir = tempfile::tempdir().expect("创建临时目录");
        let path = dir.path().join("scheduled_agent_tasks.json");
        let sample = sched_sample();
        let tasks = vec![sample.clone()];
        let json = serde_json::to_string_pretty(&tasks).expect("序列化任务");

        write_file_atomic(&path, &json).expect("原子写应成功");

        let raw = std::fs::read_to_string(&path).expect("读回任务文件");
        assert_eq!(raw, json, "落盘内容应与序列化结果一致（无截断）");
        let round: Vec<ScheduledAgentTask> =
            serde_json::from_str(&raw).expect("落盘文件必须是合法 JSON");
        assert_eq!(round.len(), 1);
        assert_eq!(round[0].id, sample.id, "id 必须原样回读");
        assert_eq!(round[0].prompt, sample.prompt, "指令必须原样回读");

        let names: Vec<String> = std::fs::read_dir(dir.path())
            .expect("列目录")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec!["scheduled_agent_tasks.json".to_string()],
            "不得残留 .tmp 临时文件：{names:?}"
        );

        // 覆盖写（rename 覆目标）同样成立：第二次写更短的内容不该残留旧尾巴
        let empty = "[]";
        write_file_atomic(&path, empty).expect("覆盖写应成功");
        assert_eq!(std::fs::read_to_string(&path).expect("读回"), empty);
    }
}
