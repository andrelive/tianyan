use std::collections::HashMap;
use std::path::PathBuf;
// `Path` 只出现在 `#[cfg(test)]` 的同步执行入口签名里（非测试构建无使用）。
#[cfg(test)]
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{Mutex, Semaphore};

use crate::common::error::{Result, TianyanError};
use crate::common::path::session_dir_key;
use crate::executor::truncate;

pub(super) const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 30;

/// 前台等待窗口（秒）：`execute_command` 的进程一律按后台机制启动，工具在前台
/// 最多等这么久——窗口内结束就同步返回输出，超窗则转成后台任务
/// （**不杀进程、不丢输出**，完成时自动通知）。
///
/// **它是系统策略，不是模型参数**（2026-12-09 改）：此前窗口取自模型给的
/// `timeout_secs`（缺省 20、硬上限 3600），但模型把这个旋钮理解成「命令超时」——
/// 实测 78% 的前台超时案例里模型都显式给了 300–2400 秒在硬等。于是「转后台」
/// 只改了进程归属，主流程仍被按住同样时长——工具调用的 await 没有缩短一秒。
///
/// 取值 5 秒的依据（2026-12 实测，前台命令 13,679 次）：<5s 61.6%、5–9s 13.5%、
/// 10–19s 7.9%、20–29s 2.9%、≥29s 14.0%。5 秒覆盖六成命令走同步快路径，
/// 其余一律转后台——**任何命令最多卡 5 秒**，且不需要模型猜「该等多久」。
pub const INLINE_WAIT_SECS: u64 = 5;

/// 后台命令任务 ID 前缀（`cmd_`；与委托后台任务的 `bt_` 区分）。
pub const COMMAND_TASK_PREFIX: &str = "cmd_";

/// 生成**跨进程唯一**的命令任务 id：`cmd_` + uuid4 前 12 位 hex（48 bit 随机）。
///
/// **不能用进程内计数器（`self.seq`）**：id 会随工具结果/完成通知永久留在
/// 会话消息里，日志文件名又由它派生——而计数器每次 `CommandManager::new`
/// （进程启动、agent 重建）归零，新进程复用旧 id 就会覆盖上一轮的同名日志
/// （`command_logs/` 是全体会话共享、跨进程持久的目录）。
///
/// `seq` 仍保留为 [`CommandTask::seq`]（排序 / 逐出用），不再参与命名。
fn new_command_id() -> String {
    let hex = uuid::Uuid::new_v4().simple().to_string();
    format!("{COMMAND_TASK_PREFIX}{}", &hex[..12])
}

/// 后台命令并发上限（防失控扇出；超出时排队等待许可）。
///
/// 默认路径（`spawn_with_wait`）在启动时就占一个额度、窗口内结束即释放——
/// 与旧「前台命令不占额度」的差别是并发命令也会计入。上限从 8 提到 16：
/// 短命令占用期只有窗口内那几秒，8 个额度在多命令并行轮里容易排队，
/// 而 16 仍足以拦住失控扇出。
pub const DEFAULT_MAX_CONCURRENT_COMMANDS: usize = 16;

/// 注册表保留上限：超出逐出最旧的终态任务（防无限增长）。
pub const MAX_RETAINED_TASKS: usize = 100;

/// 内存输出尾部上限（完整输出写入日志文件，内存仅保留尾部供状态快照）。
const OUTPUT_TAIL_MAX_BYTES: usize = 32 * 1024;

/// 窗口内同步交付时 stdout / stderr 各自的字节上限（超出保留尾部）。
///
/// 比 [`OUTPUT_TAIL_MAX_BYTES`] 大：同步结果是模型当轮要用的正文，不能像
/// 后台状态快照那样只留 32KB；但也不能无上限（`npm install` 之类可刷几十 MB）。
/// 超出部分仍在日志文件里，结果会带 `log_file` 指引。
const INLINE_BUFFER_MAX_BYTES: usize = 256 * 1024;

/// 后台命令任务状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandTaskStatus {
    /// 运行中。
    Running,
    /// 正常退出（exit code 0）。
    Completed,
    /// 非零退出或异常终止。
    Failed,
    /// 已由 kill 终止。
    Cancelled,
}

impl CommandTaskStatus {
    /// 字符串表示（与 serde 的 snake_case 一致）。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// 后台命令终态通知器（Agent 装配层注入；默认实现把通知持久化到父会话）。
///
/// `remaining` 为父会话中仍运行中的命令任务数（join 信号）。
#[async_trait]
pub trait CommandNotifier: Send + Sync {
    /// 命令任务进入终态时调用（Completed / Failed / Cancelled）。
    async fn on_command_terminal(&self, session_id: &str, task: &CommandTask, remaining: usize);
    /// 就绪探测通过/超时通知（默认静默；实现方写入父会话）。
    async fn on_command_ready(&self, _session_id: &str, _task: &CommandTask, _note: &str) {}
}

/// 后台命令唤醒器（ADR-013 语义：全部完成/失败时触发主 agent 新一轮生成）。
///
/// 由 Agent 装配层注入（Agent 侧转发到 process_wake）；判定规则在
/// [`CommandManager`] 的 watcher：`should_wake = remaining == 0 || Failed`。
#[async_trait]
pub trait CommandWaker: Send + Sync {
    /// 唤醒指定会话的主 agent。
    async fn wake(&self, session_id: &str);
}

/// 后台命令事件通道（ADR-028：状态转移/输出增量 emit；None 时静默）。
///
/// 定义在 executor 层（不依赖 agent 层，避免循环依赖）；server 装配层
/// 用适配器接到统一事件通道。
#[async_trait]
pub trait CommandEventSink: Send + Sync {
    /// 发布命令任务事件（JSON：type=task_status / command_output）。
    async fn emit(&self, task_id: &str, event: Value);
}

/// 后台命令任务快照（状态查询 / 列表返回）。
#[derive(Debug, Clone, Serialize)]
pub struct CommandTask {
    /// 任务 ID（`cmd_` 前缀）。
    pub id: String,
    /// 原始命令。
    pub command: String,
    /// 工作目录。
    pub cwd: Option<String>,
    /// 发起任务的父会话 ID（完成通知归属）。
    pub parent_session_id: String,
    /// 状态。
    pub status: CommandTaskStatus,
    /// 退出码（Cancelled 时为 None）。
    pub exit_code: Option<i32>,
    /// 进程 PID（spawn 成功后 Some）。
    pub pid: Option<u32>,
    /// 日志文件路径（完整输出；配置了 logs_dir 时 Some）。
    ///
    /// 形如 `{logs_dir}/{session_key}/{id}.log`：按会话分桶（`session_key` 是
    /// 净化后的会话 id，见 [`session_dir_key`]），文件名用跨进程唯一的 `id`
    /// （`cmd_{uuid12}`）——**不是**进程内序号，否则重启后新会话会覆盖旧日志。
    pub log_file: Option<String>,
    /// 输出尾部（截断，UTF-8 安全）。
    pub output_tail: String,
    /// 创建时间（epoch 毫秒）。
    pub created_at: i64,
    /// 完成时间（epoch 毫秒）。
    pub completed_at: Option<i64>,
    /// 注册序号（单调递增，排序键）。
    pub seq: u64,
    /// 时序锚点：任务启动时链上消息数（= 下一条消息的 seq）。
    ///
    /// 回退到用户输入 U 时，锚点 > U.seq 的任务属于"回退点之后"，
    /// 应一并取消（方案 B：任务与链上时序点关联，精确取消）。
    pub anchor_seq: i64,
    /// 取消来源（仅 Cancelled 时 Some；通知归因——用户/智能体/回退）。
    pub cancel_source: Option<CancelSource>,
    /// 任务归属工作目录（创建会话的生效工作目录快照；U5：task_status 默认
    /// 视野按它过滤。命令的实际运行目录见 `cwd`——模型可显式指定，与归属
    /// 可能不同）。
    pub working_directory: Option<String>,
    /// 就绪探测是否已通过（服务可用的信号）。
    pub ready: bool,
    /// 就绪/超时说明（如 "端口 3000 已监听" / "就绪探测超时"）。
    pub ready_note: Option<String>,
    /// 是否仍在会话「待完成」计数中（session_counts）。
    ///
    /// 就绪（或探测超时）后置 false——**长驻服务的「完成」= 就绪**（B 方案）：
    /// "服务可用 / 等待结束"即任务目标达成、不再计入 remaining；否则服务
    /// 续跑会让 allComplete 永不达成，唤醒永久停滞（需人工停服破局）。
    /// 终态时仅对 counted=true 的任务递减（幂等，防重复/负数）。
    pub counted: bool,
}

/// 任务取消来源（通知归因——避免"智能体自取消"被误写为"用户主动停止"）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelSource {
    /// 用户手动取消（任务面板 / 停止按钮 / HTTP 端点）。
    User,
    /// 智能体自行取消（task_cancel 工具——决策原因在对话上下文里）。
    Agent,
    /// 会话回退连带取消（cancel_tasks_after_anchor；通知正常随截断丢弃）。
    Rollback,
}

/// 后台命令就绪探测规格（execute_command(background).ready 解析）。
#[derive(Debug, Clone, Default)]
pub struct ReadySpec {
    /// 就绪判定端口（TCP 连接成功即就绪）。
    pub port: Option<u16>,
    /// 就绪判定日志关键词（日志尾部出现即就绪）。
    pub pattern: Option<String>,
    /// 首次探测等待（指数退避起点，毫秒；缺省 [`DEFAULT_READY_INITIAL_DELAY_MS`]）。
    pub initial_delay_ms: u64,
    /// 探测总超时（毫秒；缺省 [`DEFAULT_READY_TIMEOUT_MS`]）。
    pub timeout_ms: u64,
}

/// 就绪探测默认首次等待（毫秒）。
pub const DEFAULT_READY_INITIAL_DELAY_MS: u64 = 500;

/// 就绪探测默认总超时（毫秒）——60s：超时仅表示"探测没等到信号"（服务继续跑），
/// 让主 agent 尽快知情比长时间干等有用（旧值 300s 使失败场景沉默 5 分钟）。
pub const DEFAULT_READY_TIMEOUT_MS: u64 = 60_000;

/// 命令执行结果（[`CommandManager::spawn_with_wait`]）：
/// 窗口内结束 → 同步结果；超窗 → 后台任务。
///
/// 「默认后台 + 前台窗口」的关键是**只有一份进程**：命令始终以后台机制启动
/// （日志、输出泵、任务注册、watcher），前台只是等一个窗口。因此不存在
/// 「超时后重新以后台启动」可能带来的副作用重复执行。
#[derive(Debug)]
pub enum CommandOutcome {
    /// 窗口内完成：同步结果（与旧前台路径同构的 JSON）。
    Completed(Value),
    /// 超窗仍在运行：已转为后台任务（完成时通知父会话）。
    ///
    /// 装箱：`CommandTask` 含多个 String，直接内联会让枚举每次传值都搬一大块
    /// （clippy::large_enum_variant）。
    Background(Box<CommandTask>),
}

/// 窗口内完成时 watcher 回传给前台的结果（内部类型）。
struct InlineResult {
    exit_code: Option<i32>,
    /// stdout 原始字节（窗口内累计，尾部封顶 [`INLINE_BUFFER_MAX_BYTES`]）。
    stdout: Vec<u8>,
    /// stderr 原始字节（同上）。
    stderr: Vec<u8>,
    /// 日志文件路径（后台机制写好，含命令回显头与退出标记）。
    log_file: Option<String>,
}

/// 注册表内条目（保留 + 内部标志）。
struct TaskEntry {
    task: CommandTask,
    cancelled: bool,
    /// 是否已向事件通道公布「running」（= 已确认转后台）。
    ///
    /// `false` 表示任务还在前台窗口内（尚未进入任务面板）：窗口内完成时
    /// watcher 直接删除条目并回传结果（**不发**通知/事件），避免每个
    /// `echo` 都在任务面板闪一下；超窗由 [`CommandManager::announce_background`]
    /// 置 `true` 并发 running 事件。
    announced: bool,
}

/// 单次就绪探测的结果（内部控制流；不对外暴露）。
enum ProbeOutcome {
    /// 进程已终态：停止探测（watcher 已发终态通知）。
    ProcessFinished,
    /// 未就绪：按退避继续探测。
    NotReady,
    /// 已就绪：附判定说明（写入 `ready_note` 并通知）。字段为判定说明。
    Ready(String),
}

/// 后台命令管理器（fire-and-forget 进程原语，对标 DSH 后台任务语义）。
///
/// - **立即返回**：`spawn_background` 只负责拉起进程并返回任务快照，调用方不被阻塞；
/// - **输出观测**：stdout/stderr 追加写入日志文件（logs_dir 存在时）+ 内存尾部缓冲，
///   通过 `get`/`list` 非阻塞读取尾部，完整输出用日志文件路径 + read_file 读取；
/// - **显式终止**：`kill` 按 PID 杀进程树（Windows taskkill /T；Unix 进程组 kill），
///   终态任务为幂等空操作；
/// - **防失控**：并发上限信号量 + 注册表保留上限（逐出最旧终态任务）；
/// - **不持久化（有意设计，ADR-026 §5「D 边界澄清」）**：注册表纯进程内存
///   （`MAX_RETAINED_TASKS=100` 逐出最旧非 Running），**不落 SQLite**——长会话
///   会累积大量前后台命令，全部落库并长期可见会争夺用户注意力；命令任务
///   的存活期 = 应用进程生命周期（重启即清空，属预期行为）。**勿"顺手"加持久化。**
///
/// 与 [`crate::agent::background::BackgroundTaskManager`]（委托任务）相互独立：
/// 本管理器只负责进程生命周期，不涉及会话通知/唤醒（完成通知属后续演进）。
#[derive(Clone)]
pub struct CommandManager {
    tasks: Arc<Mutex<HashMap<String, TaskEntry>>>,
    seq: Arc<AtomicU64>,
    logs_dir: Option<PathBuf>,
    semaphore: Arc<Semaphore>,
    /// 完成通知器（Agent 装配层注入；None 时静默）。
    notifier: Option<Arc<dyn CommandNotifier>>,
    /// 唤醒器槽（ADR-013 语义：全部完成/失败时唤醒主 agent；构建后注入）。
    waker: Arc<Mutex<Option<Arc<dyn CommandWaker>>>>,
    /// 会话内运行中命令任务计数（remaining 信号）。
    session_counts: Arc<Mutex<HashMap<String, usize>>>,
    /// 命令事件通道（ADR-028：状态转移/输出增量；None 时静默）。
    event_sink: Option<Arc<dyn CommandEventSink>>,
}

impl CommandManager {
    /// 创建管理器。logs_dir 为后台命令日志目录（None 时仅内存尾部缓冲，不落盘）。
    pub fn new(logs_dir: Option<PathBuf>) -> Self {
        Self {
            tasks: Arc::new(Mutex::new(HashMap::new())),
            seq: Arc::new(AtomicU64::new(0)),
            logs_dir,
            semaphore: Arc::new(Semaphore::new(DEFAULT_MAX_CONCURRENT_COMMANDS)),
            notifier: None,
            waker: Arc::new(Mutex::new(None)),
            session_counts: Arc::new(Mutex::new(HashMap::new())),
            event_sink: None,
        }
    }

    /// 指定并发上限（ADR-026：可配置；默认 DEFAULT_MAX_CONCURRENT_COMMANDS）。
    pub fn with_max_concurrent(mut self, max_concurrent: usize) -> Self {
        self.semaphore = Arc::new(Semaphore::new(max_concurrent.max(1)));
        self
    }

    /// 设置命令事件通道（ADR-028：状态转移/输出增量 emit；None 时静默）。
    pub fn with_event_sink(mut self, sink: Arc<dyn CommandEventSink>) -> Self {
        self.event_sink = Some(sink);
        self
    }

    /// 后台启动命令：立即返回任务快照，进程在独立任务中运行。
    ///
    /// 输出写日志文件 + 内存尾部；进程退出后由 watcher 任务更新终态，
    /// 并触发完成通知（注入父会话）+ 唤醒（ADR-013 语义）。
    ///
    /// `session_id` 为发起命令的父会话（完成通知归属）。
    ///
    /// 本函数只做编排——日志准备 / 进程启动 / 输出泵 / 任务注册 / watcher /
    /// 就绪探测各自独立成段（见下方私有 helper）。
    pub async fn spawn_background(
        &self,
        session_id: &str,
        command: &str,
        cwd: Option<&str>,
        ready: Option<ReadySpec>,
        anchor_seq: i64,
        working_directory: Option<String>,
    ) -> Result<CommandTask> {
        // 并发许可：排队等待（防失控扇出；许可随 watcher 任务结束自动释放）
        let permit = self
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| TianyanError::Custom("executor: 后台命令调度器已关闭".to_string()))?;

        let seq = self.seq.fetch_add(1, AtomicOrdering::SeqCst);
        let id = new_command_id();
        let now = now_ms();
        let log_file = self
            .prepare_command_log(session_id, &id, command, cwd)
            .await;

        let mut child = Self::spawn_shell_child(command, cwd)?;
        let pid = child.id();

        let tail: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let file = Self::open_log_writer(log_file.as_ref()).await;
        let (out_reader, err_reader) =
            self.spawn_output_drains(&mut child, &tail, &file, &id, None, None);

        let task = CommandTask {
            id: id.clone(),
            command: command.to_string(),
            cwd: cwd.map(str::to_string),
            parent_session_id: session_id.to_string(),
            status: CommandTaskStatus::Running,
            exit_code: None,
            pid,
            log_file: log_file.map(|p| p.to_string_lossy().into_owned()),
            output_tail: String::new(),
            created_at: now,
            completed_at: None,
            seq,
            anchor_seq,
            cancel_source: None,
            working_directory,
            ready: false,
            ready_note: None,
            counted: true,
        };
        self.register_spawned_task(&task, session_id, command, pid, now, true)
            .await;

        self.spawn_watcher(
            child,
            out_reader,
            err_reader,
            tail.clone(),
            file,
            id.clone(),
            permit,
            None,
            None,
            None,
        );
        if let Some(spec) = ready {
            self.spawn_ready_probe(spec, tail, id);
        }

        Ok(task)
    }

    /// 启动命令并等待一个前台窗口：窗口内结束 → 同步结果；超窗 → 后台任务。
    ///
    /// 这是 `execute_command` 的**默认路径**（`background` 缺省时）：进程只有一份，
    /// 窗口内交付与后台交付共用同一套启动 / 输出泵 / watcher，区别只在前台等不等。
    ///
    /// - `window`：前台等待时长（`Duration::ZERO` = 立即转后台，等价显式 background）；
    /// - `cancel`：会话取消标志（窗口内同样响应「停止」——杀进程树并返回取消错误）；
    /// - `ready`：就绪探测（窗口内完成时探测会因条目消失自动结束；超窗后继续工作）。
    ///
    /// 并发额度在**启动时**占用、随 watcher 结束释放：短命令窗口内结束即释放，
    /// 长命令持续占用——与后台命令同一口径。
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn_with_wait(
        &self,
        session_id: &str,
        command: &str,
        cwd: Option<&str>,
        window: Duration,
        ready: Option<ReadySpec>,
        anchor_seq: i64,
        working_directory: Option<String>,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<CommandOutcome> {
        let permit = self
            .semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| TianyanError::Custom("executor: 命令调度器已关闭".to_string()))?;

        let seq = self.seq.fetch_add(1, AtomicOrdering::SeqCst);
        let id = new_command_id();
        let now = now_ms();
        let log_file = self
            .prepare_command_log(session_id, &id, command, cwd)
            .await;

        let mut child = Self::spawn_shell_child(command, cwd)?;
        let pid = child.id();

        let tail: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let stdout_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let stderr_buf: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        let file = Self::open_log_writer(log_file.as_ref()).await;
        let (out_reader, err_reader) = self.spawn_output_drains(
            &mut child,
            &tail,
            &file,
            &id,
            Some(stdout_buf.clone()),
            Some(stderr_buf.clone()),
        );

        let task = CommandTask {
            id: id.clone(),
            command: command.to_string(),
            cwd: cwd.map(str::to_string),
            parent_session_id: session_id.to_string(),
            status: CommandTaskStatus::Running,
            exit_code: None,
            pid,
            log_file: log_file.map(|p| p.to_string_lossy().into_owned()),
            output_tail: String::new(),
            created_at: now,
            completed_at: None,
            seq,
            anchor_seq,
            cancel_source: None,
            working_directory,
            ready: false,
            ready_note: None,
            counted: true,
        };
        // 先进注册表（watcher 收尾按它判断交付方式），但不公布——窗口内完成即消失。
        self.register_spawned_task(&task, session_id, command, pid, now, false)
            .await;

        let (finish_tx, mut finish_rx) = tokio::sync::oneshot::channel();
        self.spawn_watcher(
            child,
            out_reader,
            err_reader,
            tail.clone(),
            file,
            id.clone(),
            permit,
            Some(finish_tx),
            Some(stdout_buf),
            Some(stderr_buf),
        );
        if let Some(spec) = ready {
            self.spawn_ready_probe(spec, tail.clone(), id.clone());
        }

        if window.is_zero() {
            if let Some(mut task) = self.announce_background(&id).await {
                task.output_tail = tail.lock().await.clone();
                return Ok(CommandOutcome::Background(Box::new(task)));
            }
            // 进程在 announce 之前就结束了（极短命令）：改走同步交付。
            return match finish_rx.await {
                Ok(result) => Ok(CommandOutcome::Completed(Self::inline_payload(result))),
                Err(_) => Ok(CommandOutcome::Background(Box::new(task))),
            };
        }

        // 事件驱动等待：`select!` 等「完成」与「窗口到期」两条线，不再 20ms 轮询。
        //
        // 旧实现是 `loop { try_recv(); if now >= deadline {…}; sleep(20ms) }`：窗口取自
        // 模型给的 `timeout_secs`（最长 3600s），于是 600 秒窗口 = 3 万次唤醒；更糟的是
        // 主流程确实被按住那么久——「转后台」只发生在等待结束之后。
        let deadline = tokio::time::sleep(window);
        tokio::pin!(deadline);

        // 取消检测单独一路：`cancel` 是 `Arc<AtomicBool>`（上层「停止」按钮置位），
        // 它没有通知原语，只能轮询——但 100ms 粒度足够（用户点停止的感知延迟），
        // 且只有存在取消标志时才启用这一路。
        let cancelled = async {
            match cancel.as_ref() {
                None => std::future::pending::<()>().await,
                Some(flag) => loop {
                    if flag.load(AtomicOrdering::Relaxed) {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                },
            }
        };
        tokio::pin!(cancelled);

        let timed_out = tokio::select! {
            result = &mut finish_rx => {
                return match result {
                    Ok(r) => Ok(CommandOutcome::Completed(Self::inline_payload(r))),
                    Err(_) => Err(TianyanError::Custom(
                        "executor: 命令执行失败：输出收集任务已终止".to_string(),
                    )),
                };
            }
            _ = &mut deadline => true,
            _ = &mut cancelled => false,
        };
        if !timed_out {
            self.abort_inline(&id).await;
            return Err(TianyanError::Custom(
                "executor: 命令已取消（用户停止）".to_string(),
            ));
        }

        // 超窗：先确认任务是否已终态（边界竞争由 tasks 锁串行化）。
        if let Some(mut task) = self.announce_background(&id).await {
            task.output_tail = tail.lock().await.clone();
            return Ok(CommandOutcome::Background(Box::new(task)));
        }
        // 已终态（watcher 先一步删除条目）：直接交付同步结果。
        match finish_rx.await {
            Ok(result) => Ok(CommandOutcome::Completed(Self::inline_payload(result))),
            Err(_) => Err(TianyanError::Custom(
                "executor: 命令执行失败：输出收集任务已终止".to_string(),
            )),
        }
    }

    /// 把窗口内的任务提升为正式后台任务（置 announced + 发 running 事件）。
    ///
    /// 返回 `None` 表示任务已终态（watcher 已删除条目）——调用方应改走同步交付。
    async fn announce_background(&self, id: &str) -> Option<CommandTask> {
        let (task, already) = {
            let mut tasks = self.tasks.lock().await;
            let entry = tasks.get_mut(id)?;
            if entry.task.status != CommandTaskStatus::Running {
                return None;
            }
            let already = entry.announced;
            entry.announced = true;
            (entry.task.clone(), already)
        };
        if !already {
            if let Some(sink) = &self.event_sink {
                sink.emit(
                    &task.id,
                    json!({
                        "type": "task_status",
                        "task_id": task.id,
                        "kind": "command",
                        "status": "running",
                        "command": task.command,
                        "pid": task.pid,
                        "created_at": task.created_at,
                    }),
                )
                .await;
            }
        }
        Some(task)
    }

    /// 窗口内取消：杀进程树 + 移除条目 + 归还会话计数（幂等）。
    async fn abort_inline(&self, id: &str) {
        let (pid, session_id) = {
            let mut tasks = self.tasks.lock().await;
            let Some(entry) = tasks.remove(id) else {
                return;
            };
            (entry.task.pid, entry.task.parent_session_id)
        };
        if let Some(pid) = pid {
            kill_process_tree(pid).await;
        }
        self.release_session_count(&session_id).await;
    }

    /// 窗口内完成 → 同步结果 JSON（与旧前台路径同构）。
    fn inline_payload(result: InlineResult) -> Value {
        let stdout_text =
            crate::common::ansi::strip_ansi(&String::from_utf8_lossy(&result.stdout)).into_owned();
        let stderr_text =
            crate::common::ansi::strip_ansi(&String::from_utf8_lossy(&result.stderr)).into_owned();
        let note = match &result.log_file {
            Some(path) => {
                format!("，完整输出已保存至 {path}（可用 read_file 的 offset/limit 分页读取）")
            }
            None => String::new(),
        };
        let out_trunc = truncate::truncate_tail_noted(&stdout_text, &note);
        let err_trunc = truncate::truncate_tail_noted(&stderr_text, &note);
        let exit_code = result.exit_code.unwrap_or(-1);
        let mut payload = json!({
            "stdout": out_trunc.text,
            "stderr": err_trunc.text,
            "stdout_truncated": out_trunc.truncated,
            "stderr_truncated": err_trunc.truncated,
            "stdout_total_bytes": out_trunc.total_bytes,
            "stderr_total_bytes": err_trunc.total_bytes,
            "log_file": result.log_file,
            "exit_code": exit_code,
        });
        if let Some(hint) = startup_failure_hint(exit_code) {
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("startup_failure".to_string(), json!(hint));
            }
        }
        payload
    }

    /// 生成日志文件路径并预写命令回显头（未配置日志目录时返回 `None`）。
    ///
    /// 路径 = `{logs_dir}/{session_key}/{id}.log`：
    /// - **按会话分桶**——`command_logs/` 是全体会话共享的持久目录，不分桶就
    ///   分不清归属；`session_id` 经 [`session_dir_key`] 净化（客户端可传任意
    ///   字符串，直接拼路径有穿越风险）；
    /// - **文件名用跨进程唯一的 `id`**（见 [`new_command_id`]）——此前用
    ///   进程内序号 `cmd_{seq}`，每次重启 / 重建 agent 序号归零，新会话把上一轮
    ///   的同名日志直接 truncate 覆盖（`fs::write` 是覆盖写）。
    async fn prepare_command_log(
        &self,
        session_id: &str,
        id: &str,
        command: &str,
        cwd: Option<&str>,
    ) -> Option<PathBuf> {
        let path = self.logs_dir.as_ref().map(|dir| {
            dir.join(session_dir_key(session_id))
                .join(format!("{id}.log"))
        })?;
        if let Some(parent) = path.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        let header = format!(
            "> $ {}{}\n",
            cwd.map(|d| format!("({d}) ")).unwrap_or_default(),
            command
        );
        let _ = tokio::fs::write(&path, header).await;
        Some(path)
    }

    /// 构造并启动 shell 子进程（stdout/stderr 管道 + `kill_on_drop`；
    /// Unix 下独立进程组，便于按进程树终止）。
    fn spawn_shell_child(command: &str, cwd: Option<&str>) -> Result<tokio::process::Child> {
        let mut cmd = build_shell_command(command);
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);

        cmd.spawn()
            .map_err(|e| TianyanError::Custom(format!("executor: 后台命令启动失败：{e}")))
    }

    /// 打开日志文件追加句柄（失败仅告警——命令照常运行，仅少一份持久日志）。
    async fn open_log_writer(path: Option<&PathBuf>) -> Arc<Mutex<Option<tokio::fs::File>>> {
        let file: Arc<Mutex<Option<tokio::fs::File>>> = Arc::new(Mutex::new(None));
        let Some(path) = path else {
            return file;
        };
        match tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .await
        {
            Ok(f) => {
                *file.lock().await = Some(f);
            }
            Err(e) => {
                tracing::warn!(path = %path.display(), error = %e, "打开后台命令日志文件失败");
            }
        }
        file
    }

    /// 启动 stdout/stderr 输出泵（内存尾部 + 日志文件 + 输出增量事件）。
    ///
    /// `inline_*` 为窗口内同步交付用的原始字节缓冲（stdout / stderr 分开）；
    /// 后台命令传 `None`（只要日志 + 合并尾部）。
    #[allow(clippy::too_many_arguments)]
    fn spawn_output_drains(
        &self,
        child: &mut tokio::process::Child,
        tail: &Arc<Mutex<String>>,
        file: &Arc<Mutex<Option<tokio::fs::File>>>,
        id: &str,
        inline_stdout: Option<Arc<Mutex<Vec<u8>>>>,
        inline_stderr: Option<Arc<Mutex<Vec<u8>>>>,
    ) -> (
        Option<tokio::task::JoinHandle<()>>,
        Option<tokio::task::JoinHandle<()>>,
    ) {
        let out = child.stdout.take().map(|r| {
            tokio::spawn(drain_output(
                r,
                tail.clone(),
                file.clone(),
                id.to_string(),
                self.event_sink.clone(),
                inline_stdout,
            ))
        });
        let err = child.stderr.take().map(|r| {
            tokio::spawn(drain_output(
                r,
                tail.clone(),
                file.clone(),
                id.to_string(),
                self.event_sink.clone(),
                inline_stderr,
            ))
        });
        (out, err)
    }

    /// 注册刚启动的任务：快照入库 + 会话计数 + 容量淘汰（+ 可选 running 事件）。
    ///
    /// `announce = false` 用于「前台窗口内」的任务：条目先进注册表（watcher
    /// 收尾时按它判断交付方式），但**不发 running 事件**——窗口内完成的命令
    /// 不应在任务面板留下痕迹（见 [`TaskEntry::announced`]）。
    async fn register_spawned_task(
        &self,
        task: &CommandTask,
        session_id: &str,
        command: &str,
        pid: Option<u32>,
        now: i64,
        announce: bool,
    ) {
        self.tasks.lock().await.insert(
            task.id.clone(),
            TaskEntry {
                task: task.clone(),
                cancelled: false,
                announced: announce,
            },
        );
        *self
            .session_counts
            .lock()
            .await
            .entry(session_id.to_string())
            .or_insert(0) += 1;
        self.evict_if_needed().await;

        if !announce {
            return;
        }
        // ADR-028：状态转移事件（running）——面板实时显示
        if let Some(sink) = &self.event_sink {
            sink.emit(
                &task.id,
                json!({
                    "type": "task_status",
                    "task_id": task.id,
                    "kind": "command",
                    "status": "running",
                    "command": command,
                    "pid": pid,
                    "created_at": now,
                }),
            )
            .await;
        }
    }

    /// 启动 watcher 任务：等进程退出 → 收输出泵 → 落终态 → 通知/唤醒。
    ///
    /// 并发许可（`permit`）**移交本任务持有**，随任务结束（进程退出 → 收输出泵 →
    /// 落终态 → 通知）释放。T1-5 修复：此前它是 `spawn_background` 的局部变量，
    /// 函数返回即被提前释放——命令仍在运行但许可已归还，并发上限形同虚设。
    #[allow(clippy::too_many_arguments)]
    fn spawn_watcher(
        &self,
        mut child: tokio::process::Child,
        out_reader: Option<tokio::task::JoinHandle<()>>,
        err_reader: Option<tokio::task::JoinHandle<()>>,
        tail: Arc<Mutex<String>>,
        file: Arc<Mutex<Option<tokio::fs::File>>>,
        id: String,
        permit: tokio::sync::OwnedSemaphorePermit,
        finish_tx: Option<tokio::sync::oneshot::Sender<InlineResult>>,
        inline_stdout: Option<Arc<Mutex<Vec<u8>>>>,
        inline_stderr: Option<Arc<Mutex<Vec<u8>>>>,
    ) {
        let manager = self.clone();
        tokio::spawn(async move {
            // T1-5：许可随本任务存活——命令真正结束（进程退出并收尾）才释放
            let _permit = permit;
            // 注册子进程（关停时统一清理；watcher 结束自动注销）
            let _child_guard = ChildGuard::new(child.id());
            let wait_result = child.wait().await;
            if let Some(h) = out_reader {
                let _ = h.await;
            }
            if let Some(h) = err_reader {
                let _ = h.await;
            }
            let exit_code = wait_result.ok().and_then(|s| s.code());

            // 输出终态（退出标记 + 尾部截断）与注册表无关，先做。
            manager.finalize_output(&id, exit_code, &tail, &file).await;

            // 交付判定（同一把 tasks 锁串行化「窗口内完成」与「超窗提升」）：
            // 条目已被移除 = 窗口内取消（前台已返回错误）→ 静默收尾。
            let mut tasks = manager.tasks.lock().await;
            let Some(entry) = tasks.get_mut(&id) else {
                return;
            };
            if !entry.announced {
                // 窗口内完成：删除条目（不进任务面板）、归还计数、回传同步结果。
                let session_id = entry.task.parent_session_id.clone();
                let log_file = entry.task.log_file.clone();
                tasks.remove(&id);
                drop(tasks);
                manager.release_session_count(&session_id).await;
                if let Some(tx) = finish_tx {
                    let stdout = match inline_stdout {
                        Some(buf) => buf.lock().await.clone(),
                        None => Vec::new(),
                    };
                    let stderr = match inline_stderr {
                        Some(buf) => buf.lock().await.clone(),
                        None => Vec::new(),
                    };
                    let _ = tx.send(InlineResult {
                        exit_code,
                        stdout,
                        stderr,
                        log_file,
                    });
                }
                return;
            }
            if !entry.cancelled {
                entry.task.status = if exit_code == Some(0) {
                    CommandTaskStatus::Completed
                } else {
                    CommandTaskStatus::Failed
                };
                entry.task.exit_code = exit_code;
            }
            entry.task.completed_at = Some(now_ms());
            entry.task.output_tail = tail.lock().await.clone();
            let snapshot = entry.task.clone();
            drop(tasks);
            // 锁外收尾：remaining 计数 → 完成通知 → 唤醒（ADR-013）
            manager.notify_task_terminal(snapshot).await;
        });
    }

    /// 落输出终态：写退出标记（内存尾部 + 日志文件）→ 截断尾部。
    ///
    /// 锁顺序固定为 tasks → tail → file（与输出泵一致，避免死锁）。
    async fn finalize_output(
        &self,
        id: &str,
        exit_code: Option<i32>,
        tail: &Arc<Mutex<String>>,
        file: &Arc<Mutex<Option<tokio::fs::File>>>,
    ) {
        let is_cancelled = self
            .tasks
            .lock()
            .await
            .get(id)
            .map(|e| e.cancelled)
            .unwrap_or(false);
        let marker = if is_cancelled {
            "--- terminated (killed) ---\n".to_string()
        } else {
            format!("--- exit code: {} ---\n", exit_code.unwrap_or(-1))
        };
        let mut t = tail.lock().await;
        t.push_str(&marker);
        crate::common::truncate::truncate_keep_tail_bytes(&mut t, OUTPUT_TAIL_MAX_BYTES);
        let mut f = file.lock().await;
        if let Some(f) = f.as_mut() {
            let _ = f.write_all(marker.as_bytes()).await;
        }
    }

    /// 会话「待完成」计数减一（幂等，防负数）。
    async fn release_session_count(&self, session_id: &str) {
        let mut counts = self.session_counts.lock().await;
        let n = counts
            .get(session_id)
            .copied()
            .unwrap_or(0)
            .saturating_sub(1);
        counts.insert(session_id.to_string(), n);
    }

    /// 终态收尾（锁外）：remaining 计数 → 完成通知 → 终态事件 → 唤醒。
    ///
    /// `should_wake = allComplete || failure`（部分完成保持静默，ADR-013）。
    async fn notify_task_terminal(&self, task: CommandTask) {
        let session_id = task.parent_session_id.clone();
        let remaining = {
            let mut counts = self.session_counts.lock().await;
            // counted=false 的任务（就绪/超时已释放）不再递减——防重复/负数。
            let cur = counts.get(&session_id).copied().unwrap_or(0);
            let n = if task.counted {
                cur.saturating_sub(1)
            } else {
                cur
            };
            counts.insert(session_id.clone(), n);
            n
        };
        if let Some(notifier) = &self.notifier {
            notifier
                .on_command_terminal(&session_id, &task, remaining)
                .await;
        }
        // ADR-028：状态转移事件（终态）——面板实时更新
        if let Some(sink) = &self.event_sink {
            sink.emit(
                &task.id,
                json!({
                    "type": "task_status",
                    "task_id": task.id,
                    "kind": "command",
                    "status": task.status.as_str(),
                    "exit_code": task.exit_code,
                    "completed_at": task.completed_at,
                }),
            )
            .await;
        }
        // ADR-013 唤醒语义：should_wake = allComplete || failure。
        // 例外：Cancelled（用户停止传播）不唤醒——与委托任务
        // （`BackgroundTaskManager::finish`）同款：用户主动停止后不应自动
        // 触发汇总轮；级联取消（用户"停止"引发的任务终止）若不豁免，
        // 会形成"停止 → 取消 → 唤醒 → 又拉起一轮 → 再停"的打扰循环
        // （用户实测："取消后智能体又循环想拉起来，得多点一次停止"）。
        let should_wake = task.status != CommandTaskStatus::Cancelled
            && (remaining == 0 || task.status == CommandTaskStatus::Failed);
        if should_wake {
            if let Some(waker) = self.waker.lock().await.clone() {
                waker.wake(&session_id).await;
            }
        }
    }

    /// 启动就绪探测任务：端口监听 / 日志关键词命中即通知就绪。
    ///
    /// 指数退避（起点 `initial_delay_ms`，×2）至总超时后通知未就绪——
    /// 不杀进程（服务可能仍在启动，退出由 watcher 另行通知）。
    fn spawn_ready_probe(&self, spec: ReadySpec, tail: Arc<Mutex<String>>, task_id: String) {
        let manager = self.clone();
        tokio::spawn(async move {
            let mut delay_ms = spec.initial_delay_ms.max(50);
            let start = now_ms();
            let timeout_ms = spec.timeout_ms.max(delay_ms);
            loop {
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                match Self::probe_readiness(&manager, &task_id, &spec, &tail).await {
                    // 进程已退出：停止探测（watcher 已发终态通知）
                    ProbeOutcome::ProcessFinished => break,
                    ProbeOutcome::NotReady => {}
                    ProbeOutcome::Ready(note) => {
                        Self::mark_ready(&manager, &task_id, Some(note.clone())).await;
                        Self::release_wait_count(&manager, &task_id).await;
                        Self::notify_ready(&manager, &task_id, &note).await;
                        break;
                    }
                }
                // 超时：通知未就绪（不杀进程）
                if now_ms() - start >= timeout_ms as i64 {
                    let note = format!("就绪探测超时（{} ms）", timeout_ms);
                    Self::mark_ready(&manager, &task_id, Some(note.clone())).await;
                    // 超时同样"等待结束"：释放计数（避免探测失败的服务
                    // 永久占住 remaining 造成唤醒停滞）；服务本体继续跑。
                    Self::release_wait_count(&manager, &task_id).await;
                    Self::notify_ready(&manager, &task_id, &note).await;
                    break;
                }
                // 指数退避：×2（上限 30s）
                delay_ms = (delay_ms * 2).min(30_000);
            }
        });
    }

    /// 单次就绪探测：进程终态 → 停止；端口连通 / 关键词命中 → 就绪。
    async fn probe_readiness(
        manager: &CommandManager,
        task_id: &str,
        spec: &ReadySpec,
        tail: &Arc<Mutex<String>>,
    ) -> ProbeOutcome {
        let terminal = manager
            .tasks
            .lock()
            .await
            .get(task_id)
            .map(|e| e.task.status != CommandTaskStatus::Running)
            .unwrap_or(true);
        if terminal {
            return ProbeOutcome::ProcessFinished;
        }
        // 判定 1：端口 TCP 连接成功
        let port_ok = match spec.port {
            Some(port) => tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_ok(),
            None => false,
        };
        // 判定 2：日志尾部关键词
        let pattern_ok = if let Some(p) = spec.pattern.as_deref() {
            if p.is_empty() {
                false
            } else {
                tail.lock().await.contains(p)
            }
        } else {
            false
        };
        if port_ok || pattern_ok {
            let note = if port_ok {
                format!("端口 {} 已监听", spec.port.unwrap_or(0))
            } else {
                format!(
                    "日志出现关键词 \"{}\"",
                    spec.pattern.as_deref().unwrap_or("")
                )
            };
            return ProbeOutcome::Ready(note);
        }
        ProbeOutcome::NotReady
    }

    /// 标记任务就绪状态（就绪 / 超时说明）。
    async fn mark_ready(manager: &CommandManager, task_id: &str, note: Option<String>) {
        if let Some(entry) = manager.tasks.lock().await.get_mut(task_id) {
            entry.task.ready = true;
            entry.task.ready_note = note;
        }
    }

    /// 就绪/超时通知 + 唤醒（就绪是重要事件：主 agent 可开始后续工作；
    /// 超时同样需要主 agent 知情）。
    async fn notify_ready(manager: &CommandManager, task_id: &str, note: &str) {
        let task = manager.get(task_id).await;
        let Some(task) = task else {
            return;
        };
        let session_id = task.parent_session_id.clone();
        if let Some(notifier) = &manager.notifier {
            notifier.on_command_ready(&session_id, &task, note).await;
        }
        if let Some(waker) = manager.waker.lock().await.clone() {
            waker.wake(&session_id).await;
        }
    }

    /// 就绪/超时后：把任务移出会话「待完成」计数（幂等）。
    ///
    /// **B 方案（长驻服务的「完成」= 就绪）**：就绪（或探测超时=等待结束）
    /// 后该任务不再计入 `session_counts`——服务进程照跑，但"全部完成"
    /// 不再被它挡住；若其余任务均已完成，立即触发唤醒（主 agent 可收尾）。
    /// 就绪后的服务仍受 watcher 监视：失败/退出照常出终态通知（失败唤醒）。
    async fn release_wait_count(manager: &CommandManager, task_id: &str) {
        let session_id = {
            let mut tasks = manager.tasks.lock().await;
            let Some(entry) = tasks.get_mut(task_id) else {
                return;
            };
            if !entry.task.counted {
                return; // 幂等：已释放
            }
            entry.task.counted = false;
            entry.task.parent_session_id.clone()
        };
        let remaining = {
            let mut counts = manager.session_counts.lock().await;
            let n = counts
                .get(&session_id)
                .copied()
                .unwrap_or(0)
                .saturating_sub(1);
            counts.insert(session_id.clone(), n);
            n
        };
        if remaining == 0 {
            if let Some(waker) = manager.waker.lock().await.clone() {
                waker.wake(&session_id).await;
            }
        }
    }

    /// 按任务 ID 获取快照（None 表示不存在）。
    pub async fn get(&self, task_id: &str) -> Option<CommandTask> {
        self.tasks.lock().await.get(task_id).map(|e| e.task.clone())
    }

    /// 全部任务快照（按注册序号升序）。
    pub async fn list(&self) -> Vec<CommandTask> {
        let tasks = self.tasks.lock().await;
        let mut v: Vec<CommandTask> = tasks.values().map(|e| e.task.clone()).collect();
        v.sort_by_key(|t| t.seq);
        v
    }

    /// 终止运行中的后台命令（杀进程树）。终态任务为幂等空操作。
    ///
    /// `source` 记录取消来源（用户 / 智能体 / 回退连带）——通知按来源
    /// 归因，避免"智能体自取消"被误写为"用户主动停止"（2026-10-15 实测）。
    pub async fn kill(&self, task_id: &str, source: CancelSource) -> Result<()> {
        let pid = {
            let mut tasks = self.tasks.lock().await;
            let entry = tasks
                .get_mut(task_id)
                .ok_or_else(|| TianyanError::Custom(format!("executor: 任务不存在：{task_id}")))?;
            if entry.task.status != CommandTaskStatus::Running {
                return Ok(());
            }
            entry.cancelled = true;
            entry.task.status = CommandTaskStatus::Cancelled;
            entry.task.cancel_source = Some(source);
            entry.task.completed_at = Some(now_ms());
            entry.task.pid
        };
        if let Some(pid) = pid {
            kill_process_tree(pid).await;
        }
        Ok(())
    }

    /// 设置完成通知器（Agent 装配层注入；None 时静默）。
    pub fn with_notifier(mut self, notifier: Arc<dyn CommandNotifier>) -> Self {
        self.notifier = Some(notifier);
        self
    }

    /// 设置唤醒器（构建后注入；Agent 构建完成后注册自引用转发器）。
    pub async fn set_waker(&self, waker: Arc<dyn CommandWaker>) {
        *self.waker.lock().await = Some(waker);
    }

    /// 注册表保留上限：逐出最旧的终态任务。
    async fn evict_if_needed(&self) {
        let mut tasks = self.tasks.lock().await;
        if tasks.len() <= MAX_RETAINED_TASKS {
            return;
        }
        let mut candidates: Vec<(u64, String)> = tasks
            .iter()
            .filter(|(_, e)| e.task.status != CommandTaskStatus::Running)
            .map(|(id, e)| (e.task.seq, id.clone()))
            .collect();
        candidates.sort_by_key(|(seq, _)| *seq);
        let excess = tasks.len() - MAX_RETAINED_TASKS;
        for (_, id) in candidates.into_iter().take(excess) {
            tasks.remove(&id);
        }
    }
}

/// 跨平台 shell 包装命令构造（Unix: `sh -c`，Windows: `powershell`）。
///
/// Windows：隐藏子进程控制台窗口（CREATE_NO_WINDOW），避免执行命令时
/// 弹出黑窗口一闪而过；Unix 无操作。
///
/// `mut` 仅 Windows 分支需要（`creation_flags` 取 `&mut self`）——Linux 上
/// 该分支被裁掉，`unused_mut` 会撞 CI 的 `-D warnings`（2026-09-17 CI 实测）。
#[cfg_attr(not(windows), allow(unused_mut))]
/// 隐藏子进程控制台窗口（Windows）。
///
/// **公开面**（ADR-049 期 1）：工具插件会自建子进程（如 `glob` 调用 `rg`），
/// 与 core 内的命令执行共用同一套平台旗标，避免插件各自造轮子导致
/// 「有的子进程闪黑框、有的不闪」。
pub fn hide_console_window(mut cmd: tokio::process::Command) -> tokio::process::Command {
    #[cfg(windows)]
    {
        cmd.creation_flags(0x08000000);
    }
    cmd
}

/// 「进程没起来」类退出码 → 人话诊断（`None` = 正常退出码，不用解释）。
///
/// 这些码不是命令跑完后的业务失败，而是**子进程自己都没初始化成功**，光看数字既不可
/// 诊断也没有行动建议。实测现场：`0xC0000142` 由 Windows PowerShell 5.1 在无窗口 /
/// 资源紧张时触发（WER：`System.ComponentModel.Win32Exception` @
/// `Microsoft.PowerShell.ConsoleControl+<>c.<.cctor>`），进程崩掉后由 CSRSS 弹出
/// `powershell.exe - Application Error 0xc0000142`。
pub fn startup_failure_hint(exit_code: i32) -> Option<&'static str> {
    match exit_code as u32 {
        0xC000_0142 => Some(
            "子进程启动失败（0xC0000142 / STATUS_DLL_INIT_FAILED）：DLL 或运行时初始化没完成，\
             命令本身没有执行。常见原因：系统资源紧张（同时启动大量进程 / 内存吃紧）、\
             安全软件拦截、或子 shell 是 Windows PowerShell 5.1 且没有可用控制台——\
             可改用 pwsh（PowerShell 7）或把命令拆小后重试",
        ),
        0xC000_013A => Some(
            "子进程没能加载（0xC000013A / STATUS_CONTROL_C_EXIT）：启动阶段被 Ctrl+C / 控制台事件中止",
        ),
        0xC000_0005 => Some(
            "子进程访问冲突（0xC0000005 / STATUS_ACCESS_VIOLATION）：多为该程序自身的崩溃，与命令内容无关",
        ),
        _ => None,
    }
}

fn build_shell_command(command: &str) -> tokio::process::Command {
    // 执行底层由 `crate::executor::shell` 的全局 spec 决定（auto 探测 /
    // 用户配置——ADR-037）；输出编码注入（PS 系 UTF-8）与 Windows 黑窗抑制
    // 在 `ShellSpec::build_command` 内统一处理。
    crate::executor::shell::current().build_command(command)
}

/// 按 PID 杀进程树（Windows: taskkill /T /F；Unix: 进程组 kill -9 -pgid）。
///
/// 运行中的命令子进程注册表（前台 + 后台统一）——服务关停时按进程树统一清理。
///
/// 为什么需要：父子进程无 Job Object 绑定，父进程退出不会带走子进程；用户实测
/// 退出后任务管理器仍残留 cargo 等子进程。取消标志只能覆盖“读它的”前台命令，
/// 后台命令（`spawn_background`）不被会话取消槽覆盖，必须显式杀。
static RUNNING_CHILDREN: std::sync::OnceLock<dashmap::DashMap<u32, ()>> =
    std::sync::OnceLock::new();

/// 取全局子进程注册表（首次访问初始化）。
fn running_children() -> &'static dashmap::DashMap<u32, ()> {
    RUNNING_CHILDREN.get_or_init(dashmap::DashMap::new)
}

/// 注册子进程 pid。
fn register_child(pid: u32) {
    running_children().insert(pid, ());
}

/// 注销子进程 pid。
fn unregister_child(pid: u32) {
    running_children().remove(&pid);
}

/// 子进程注册守卫：持有期间 pid 在注册表中，drop 即注销。
struct ChildGuard(Option<u32>);

impl ChildGuard {
    fn new(pid: Option<u32>) -> Self {
        if let Some(pid) = pid {
            register_child(pid);
        }
        Self(pid)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            unregister_child(pid);
        }
    }
}

/// 杀掉**所有**运行中的命令子进程（按进程树）。返回处理的进程数。
///
/// 服务关停流程调用（`AppState::shutdown`）——退出不必等命令跑完，
/// 也不把子进程留给用户手动清理。
pub async fn kill_all_running_children() -> usize {
    let pids: Vec<u32> = running_children().iter().map(|e| *e.key()).collect();
    for pid in &pids {
        kill_process_tree(*pid).await;
    }
    pids.len()
}

/// 读取 Linux 进程的 `(pgid, ppid)`（`/proc/<pid>/stat` 的 pgrp / ppid 字段）。
///
/// 供 [`kill_process_tree`] 判定「该 pid 是否**仍是**我们自建的那个进程组组长」：
/// 只有 `pgid == pid` **且** `ppid == 本进程` 时才允许发负 PID 信号。
///
/// 两个条件缺一不可（2026-10 二次加固，全量单测实测教训）：
/// - `pgid == pid` 单独**不够**——pid 被系统回收后复用给**另一个组的组长**时
///   同样成立，`kill -9 -<pid>` 于是误杀无关进程组（表现为 CI runner 失联、
///   WSL 服务崩溃 `E_UNEXPECTED`）；
/// - `ppid == 本进程` 能排除「复用来的陌生进程」（它的父进程不是我们），是
///   **唯一能区分「我们的组长」与「恰好同号的陌生组长」的廉价判据**。
///   复现条件也解释了「全量单测必崩、单测单跑不崩」：只有跑量足够大、pid
///   高速回收复用后才会命中。
///
/// 非 Linux / 进程已退出 / 解析失败 → `None`（调用方退化为只杀正 PID）。
fn linux_proc_ids(pid: u32) -> Option<(u32, u32)> {
    if cfg!(target_os = "windows") {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // 格式：`<pid> (<comm>) <state> <ppid> <pgrp> ...`；comm 可能含空格与右括号
    // （如 `(my) prog)`），故以**最后一个 `)`** 切分，只取其后字段。
    let rest = stat.rsplit_once(')')?.1;
    // rest = " S <ppid> <pgrp> ..." → 索引 0=state, 1=ppid, 2=pgrp
    let mut fields = rest.split_whitespace();
    let _state = fields.next()?;
    let ppid: u32 = fields.next()?.parse().ok()?;
    let pgid: u32 = fields.next()?.parse().ok()?;
    Some((pgid, ppid))
}

/// Unix 侧依赖 spawn 时 `process_group(0)`：子进程成为新进程组组长，
/// 负 PID 信号作用于整个组——shell 派生的服务进程一并终止（对齐
/// opencode #30868 教训：只杀 shell 会留孤儿服务进程）。
async fn kill_process_tree(pid: u32) {
    if cfg!(target_os = "windows") {
        match hide_console_window(tokio::process::Command::new("taskkill"))
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
        {
            Ok(s) if !s.success() => tracing::warn!(pid, "taskkill 未报告成功（进程可能已退出）"),
            Err(e) => tracing::warn!(pid, error = %e, "终止进程树失败"),
            Ok(_) => {}
        }
        return;
    }
    // Unix：三重保险（进程组 → 进程本身 → 直接子进程）。
    // WSL/Linux 实测：`kill -9 -<pgid>` 可能返回成功但目标仍存活（该环境
    // 进程组语义不可靠）——逐级补刀，任一命中即可；pkill 缺失时忽略其错误。
    //
    // ⚠️ 负 PID 信号**必须先校验**（2026-10 修，2026-10 二次加固）：它作用于
    // 「整个进程组」，前提是 pid 确为我们 spawn 时用 `process_group(0)` 建立的
    // **且至今未被回收复用的**那个组长。前提不成立时会**误杀无关进程组**——
    // 实发事故：CI runner 被整组 SIGKILL → 该步骤**无任何日志** +
    // 「The hosted runner lost communication with the server」；WSL 侧表现为
    // 服务崩溃（Wsl/Service/E_UNEXPECTED，本地 kill-wrapper trace 抓到
    // `kill -9 -<pgid>` 之后立即崩）；Windows 走 `taskkill /PID`（无进程组
    // 语义）故从不复现。
    //
    // 首版只看 `pgid == pid`，**不足以**排除 pid 复用：复用后的新进程若恰好是
    // 另一个组的组长，判据同样成立 → 仍会误杀。全量单测（大量短命子进程 →
    // pid 高速回收）因此必崩，而单测单跑（pid 空间干净）必过——这个「跑量依赖」
    // 正是复用假设的实测指纹。故补上 `ppid == 本进程`。
    // 校验不通过时跳过负信号，保留「正 PID + 子进程」两级（仍能终止直接子进程）。
    let mut targets: Vec<Vec<String>> = Vec::new();
    let me = std::process::id();
    match linux_proc_ids(pid) {
        Some((pgid, ppid)) if pgid == pid && ppid == me => {
            targets.push(vec!["-9".to_string(), format!("-{pid}")])
        }
        Some((pgid, ppid)) => tracing::debug!(
            pid,
            pgid,
            ppid,
            me,
            "终止进程树：pid 非自建组长或已被系统复用，跳过负 PID 信号（防误杀无关组）"
        ),
        None => tracing::debug!(
            pid,
            "终止进程树：读不到 /proc/<pid>/stat（进程已退出或非 Linux），跳过负 PID 信号"
        ),
    }
    targets.push(vec!["-9".to_string(), pid.to_string()]);

    let mut killed = false;
    for args in targets {
        match tokio::process::Command::new("kill")
            .args(&args)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .await
        {
            Ok(s) if s.success() => killed = true,
            Ok(_) => {}
            Err(e) => tracing::warn!(pid, error = %e, "kill 执行失败"),
        }
    }
    let _ = tokio::process::Command::new("pkill")
        .args(["-9", "-P", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;
    if !killed {
        tracing::warn!(pid, "终止进程树：kill 未报告成功");
    }
}

/// 输出增量事件的最小合并间隔（ADR-028：时间窗节流——高频命令（构建/日志
/// 滚动）每读一块就 emit 会造成事件风暴，无谓占用有界事件通道）。
const OUTPUT_EVENT_FLUSH_MS: i64 = 100;

/// 读取子进程输出流：追加到内存尾部缓冲（截断）+ 日志文件。
///
/// 锁顺序固定为 tail → file（与 watcher 的标记写入一致，避免死锁）。
/// ADR-028：输出增量按时间窗（[`OUTPUT_EVENT_FLUSH_MS`]）合并后经 event_sink
/// emit——尽力而为（通道满丢弃），完整性由日志文件保证；**流结束必须 flush
/// 残留增量**，否则面板会丢尾块。
async fn drain_output<R>(
    mut reader: R,
    tail: Arc<Mutex<String>>,
    file: Arc<Mutex<Option<tokio::fs::File>>>,
    task_id: String,
    event_sink: Option<Arc<dyn CommandEventSink>>,
    inline_buf: Option<Arc<Mutex<Vec<u8>>>>,
) where
    R: AsyncRead + Unpin,
{
    let mut buf = [0u8; 8192];
    // 跨块的多字节字符残片（≤3 字节）：本块尾部被切断的字符留到下一块拼接，
    // 避免 8KB 读边界把中文替换为 U+FFFD（每块末尾必现"半字符"的根因）。
    let mut carry: Vec<u8> = Vec::new();
    let mut pending = String::new();
    let mut last_emit = now_ms();
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                let chunk = &buf[..n];
                // 窗口内同步交付缓冲：原始字节（stdout/stderr 分离），尾部封顶。
                // 与日志/尾部分开保存——同步结果需要区分 stdout 与 stderr，
                // 而后台快照只需要合并尾部。
                if let Some(buf) = &inline_buf {
                    let mut b = buf.lock().await;
                    b.extend_from_slice(chunk);
                    if b.len() > INLINE_BUFFER_MAX_BYTES {
                        let excess = b.len() - INLINE_BUFFER_MAX_BYTES;
                        b.drain(..excess);
                    }
                }
                // 原始字节写日志文件（字节流保真，不受解码影响）
                let mut f = file.lock().await;
                if let Some(f) = f.as_mut() {
                    if f.write_all(chunk).await.is_err() {
                        tracing::warn!("写入后台命令日志失败");
                        break;
                    }
                }
                drop(f);
                // 文本视图：carry + 本块 → 可完整解码前缀（不完整序列残片留 carry）
                carry.extend_from_slice(chunk);
                let (text, rest) = decode_utf8_keep_tail(&carry);
                carry = rest;
                // 同前台路径：剥 ANSI 控制序列——后台命令的 tail 与增量事件最终都会
                // 回传给模型/前端，转义码在那里同样是纯噪声。
                let text = crate::common::ansi::strip_ansi(&text).into_owned();
                if !text.is_empty() {
                    {
                        let mut t = tail.lock().await;
                        t.push_str(&text);
                        crate::common::truncate::truncate_keep_tail_bytes(
                            &mut t,
                            OUTPUT_TAIL_MAX_BYTES,
                        );
                    }
                    // ADR-028：输出增量事件（时间窗合并；实时终端视图，尽力而为）
                    pending.push_str(&text);
                }
                let now = now_ms();
                if now - last_emit >= OUTPUT_EVENT_FLUSH_MS {
                    flush_output_event(&event_sink, &task_id, &mut pending).await;
                    last_emit = now;
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "读取后台命令输出失败");
                break;
            }
        }
    }
    // 收尾 1：流以不完整序列结束（真截断/非法字节）→ lossy 兜底一次
    if !carry.is_empty() {
        let text = crate::common::ansi::strip_ansi(&String::from_utf8_lossy(&carry)).into_owned();
        if !text.is_empty() {
            let mut t = tail.lock().await;
            t.push_str(&text);
            crate::common::truncate::truncate_keep_tail_bytes(&mut t, OUTPUT_TAIL_MAX_BYTES);
            drop(t);
            pending.push_str(&text);
        }
    }
    // 收尾 2：残留增量必须发出（含写日志失败 / 读错误提前 break 的路径）
    flush_output_event(&event_sink, &task_id, &mut pending).await;
}

/// 解码字节流的可完整解码前缀：返回（已解码文本，残余字节）。
///
/// - 合法文本全部解码；
/// - 尾部不完整的多字节序列（跨块被切断，≤3 字节）→ 留作残余，待下个块拼接；
/// - 非法序列（非"被切断"）→ 立即 lossy 替换（�）并继续推进，不积累残余。
fn decode_utf8_keep_tail(bytes: &[u8]) -> (String, Vec<u8>) {
    let mut text = String::new();
    let mut rest: &[u8] = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                text.push_str(s);
                return (text, Vec::new());
            }
            Err(e) => {
                let valid = e.valid_up_to();
                // 安全：valid_up_to 保证前缀是合法 UTF-8
                text.push_str(std::str::from_utf8(&rest[..valid]).unwrap_or_default());
                match e.error_len() {
                    // 尾部不完整序列：保留残余（可能跨块被切分的多字节字符）
                    None => return (text, rest[valid..].to_vec()),
                    // 非法序列：lossy 替换并跳过，不积累
                    Some(bad) => {
                        text.push('\u{FFFD}');
                        rest = &rest[valid + bad..];
                    }
                }
            }
        }
    }
}

/// 发送累积的输出增量并清空缓冲（空内容不发；无 sink 时只清空）。
async fn flush_output_event(
    event_sink: &Option<Arc<dyn CommandEventSink>>,
    task_id: &str,
    pending: &mut String,
) {
    if pending.is_empty() {
        return;
    }
    if let Some(sink) = event_sink {
        sink.emit(
            task_id,
            json!({
                "type": "command_output",
                "task_id": task_id,
                "delta": pending.as_str(),
            }),
        )
        .await;
    }
    pending.clear();
}

/// 当前 epoch 毫秒。
fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
async fn read_reader_to_vec<R>(mut reader: R) -> Vec<u8>
where
    R: AsyncRead + Unpin,
{
    let mut buf = Vec::new();
    if let Err(e) = reader.read_to_end(&mut buf).await {
        tracing::warn!(error = %e, "读取命令输出失败");
    }
    buf
}

pub(super) fn extract_command_base(cmd: &str) -> String {
    let name = cmd.split_whitespace().next().unwrap_or(cmd);
    let file_name = name.rsplit(&['\\', '/'][..]).next().unwrap_or(name);
    let pure = file_name
        .strip_suffix(".exe")
        .or_else(|| file_name.strip_suffix(".bat"))
        .or_else(|| file_name.strip_suffix(".cmd"))
        .unwrap_or(file_name);
    pure.to_lowercase()
}
/// 命令包装器前缀：自身不改变"实际执行什么"，剥离后判定内层命令。
///
/// 动机（安全护栏）：黑名单与风险定级此前只看**段首词**——`sudo rm -rf /`
/// 的首词是 `sudo`，于是黑名单失配、审批被判 Low 并自动放行；而 ADR-033 明确
/// "全自主后黑名单成为唯一硬护栏"，护栏必须看**真正被执行的命令**。
const COMMAND_WRAPPERS: &[&str] = &[
    "sudo", "doas", "env", "nohup", "nice", "ionice", "time", "setsid", "stdbuf", "command",
    "builtin", "exec", "xargs",
];

/// 内联执行解释器（`X -c "<cmd>"` / `X /c "<cmd>"` / `X -Command "<cmd>"`）。
const INLINE_INTERPRETERS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "dash",
    "ksh",
    "cmd",
    "powershell",
    "pwsh",
];

/// 内联脚本标志（小写比较）。
const INLINE_FLAGS: &[&str] = &["-c", "/c", "-command", "--command"];

/// 包装器最大剥离层数（防病态输入下的重复扫描）。
const WRAPPER_UNWRAP_DEPTH: usize = 8;

/// 归一命令段：去 PowerShell 调用运算符（`& rm …`）与首词的包裹引号（`"rm" -rf …`）。
fn normalize_segment(segment: &str) -> String {
    let t = segment.trim().trim_start_matches('&').trim();
    if let Some(quote @ ('"' | '\'')) = t.chars().next() {
        if let Some(end) = t[1..].find(quote) {
            let mut out = String::with_capacity(t.len());
            out.push_str(&t[1..1 + end]);
            out.push_str(&t[1 + end + 1..]);
            return out.trim().to_string();
        }
    }
    t.to_string()
}

/// 取整段包裹的引号（`"rm -rf /"` → `rm -rf /`）；内部含同种引号时不动。
fn strip_wrapping_quotes(s: &str) -> String {
    let t = s.trim();
    for q in ['"', '\''] {
        if t.len() >= 2 && t.starts_with(q) && t.ends_with(q) && !t[1..t.len() - 1].contains(q) {
            return t[1..t.len() - 1].trim().to_string();
        }
    }
    t.to_string()
}

/// 取解释器的内联脚本内容（标志之后的剩余子串，保留内部空格，去整段包裹引号）。
///
/// 用**子串偏移**而非 `split_whitespace` 取脚本：脚本内容含空格时按词取会截断
/// （`bash -c "rm -rf /"` 的脚本是 `rm -rf /`，不是一个词）。
fn inline_script(rest: &str) -> Option<String> {
    let mut offset = 0usize;
    let mut script_start = None;
    for tok in rest.split_whitespace() {
        let pos = rest[offset..].find(tok)? + offset;
        offset = pos + tok.len();
        if INLINE_FLAGS.contains(&tok.to_lowercase().as_str()) {
            script_start = Some(offset);
            break;
        }
    }
    let script = rest[script_start?..].trim();
    if script.is_empty() {
        return None;
    }
    Some(strip_wrapping_quotes(script))
}

/// 剥离命令包装前缀，返回内层命令段（保留参数与空格）；剥不出内层时返回空串。
///
/// 覆盖两类：包装器（[`COMMAND_WRAPPERS`]，连同其选项与 `VAR=VAL` 赋值）与
/// 内联解释器（[`INLINE_INTERPRETERS`] + [`INLINE_FLAGS`]）。解释器**无内联
/// 标志**（`bash script.sh`）时返回空串——脚本内容无法静态判定。
///
/// 判定语义入口见 [`judged_command_name`]（本函数只做"剥壳"）。
pub(crate) fn unwrap_command_wrapper(segment: &str) -> String {
    let mut rest = normalize_segment(segment);
    for _ in 0..WRAPPER_UNWRAP_DEPTH {
        let Some(first) = rest.split_whitespace().next() else {
            return String::new();
        };
        let name = extract_command_base(first);
        if COMMAND_WRAPPERS.contains(&name.as_str()) {
            // 跳过包装器名 + 其选项/赋值/纯数字参数（`sudo -u root`、`env FOO=1`、`nice 5`）
            let tokens: Vec<&str> = rest.split_whitespace().collect();
            let mut i = 1;
            while i < tokens.len() {
                let w = tokens[i];
                if w.starts_with('-') || w.contains('=') || w.parse::<i64>().is_ok() {
                    i += 1;
                } else {
                    break;
                }
            }
            if i >= tokens.len() {
                return String::new();
            }
            rest = normalize_segment(&tokens[i..].join(" "));
            continue;
        }
        if INLINE_INTERPRETERS.contains(&name.as_str()) {
            match inline_script(&rest) {
                Some(script) => {
                    rest = normalize_segment(&script);
                    continue;
                }
                None => return String::new(),
            }
        }
        return rest;
    }
    rest
}

/// 判定用命令名（黑名单 / 风险分级 / 白名单的**唯一**取词口径）。
///
/// 优先取剥壳后的内层命令（`sudo rm -rf /` → `rm`）；剥不出内层
/// （`bash script.sh` 这类脚本调用）时**回退原始段首词**——回退而非 fail-closed
/// 的理由：脚本内容无法静态判定，判 Blocked 会误拦大量正常用法（含天演自身的
/// `bash scripts/*.sh`），原始口径至少保持既有行为不变。
///
/// 公开面（ADR-049 期 3-T1）：审批实现已迁入 `plugins/policy-approval`，而取词口径
/// 是**黑名单 / 风险分级 / 白名单 / 审批「总是询问」四处共用**的同一个事实源
/// （`sudo git push` 这类包装形态必须四处口径一致才不被绕过）。复制一份进插件就是
/// 两份口径同时漂移，因此提为公开 API（`tianyan::executor::command::judged_command_name`）。
pub fn judged_command_name(segment: &str) -> String {
    let inner = unwrap_command_wrapper(segment);
    if inner.trim().is_empty() {
        return extract_command_base(segment);
    }
    extract_command_base(&inner)
}

/// 完整命令输出落盘（best effort）：`{log_dir}/exec-{uuid12}.log`。
///
/// 格式：`> $ (cwd) command` header + stdout 全文（stderr 非空时追加 `[stderr]` 分节）。
/// 目录未配置或写失败时返回 None（仅告警，不影响命令结果与截断路径）。
///
/// 文件名带 uuid 前 **12** 位 hex（48 bit）而不是 8 位（32 bit）：目录是跨进程
/// 持久的共享目录（实测 1.7 万个 `exec-*.log`），32 bit 在 1.7 万文件量级下生日
/// 碰撞概率约 3.4%——撞了就静默覆盖另一条命令的日志。
#[cfg(test)]
async fn write_full_output_log(
    log_dir: Option<&Path>,
    command: &str,
    cwd: Option<&str>,
    stdout: &str,
    stderr: &str,
) -> Option<String> {
    let dir = log_dir?;
    if let Err(e) = tokio::fs::create_dir_all(dir).await {
        tracing::warn!(error = %e, dir = %dir.display(), "命令输出落盘：目录创建失败");
        return None;
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    let path = dir.join(format!("exec-{}.log", &id[..12]));
    let mut content = format!(
        "> $ {}{}\n",
        cwd.map(|d| format!("({d}) ")).unwrap_or_default(),
        command
    );
    content.push_str(stdout);
    if !stderr.is_empty() {
        if !content.ends_with('\n') {
            content.push('\n');
        }
        content.push_str("[stderr]\n");
        content.push_str(stderr);
    }
    match tokio::fs::write(&path, content).await {
        Ok(()) => Some(path.to_string_lossy().into_owned()),
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "命令输出落盘失败（结果不受影响）");
            None
        }
    }
}

/// 命令等待结果（`Cancelled` 与 `TimedOut` 分开——取消不是超时）。
#[cfg(test)]
enum CommandWaitOutcome {
    Exited(std::process::ExitStatus),
    Failed(String),
    TimedOut,
    Cancelled,
}

/// 执行 ExecuteCommand 动作（无安全策略依赖，纯函数）。
///
/// ⚠️ **非生产路径**（ADR-057 起）：`execute_command` 工具走
/// [`CommandManager::spawn_with_wait`]（默认后台启动 + 前台等待窗口，
/// **超窗转后台**）。本函数是「同步等满 `timeout_secs`、超时即报错」的旧语义，
/// **没有任何生产调用者**（只有本模块的取消/超时测试在用）。保留它是为了那批
/// 取消语义的测试覆盖；新增调用一律用 `spawn_with_wait`——两套超时语义并存
/// 正是 ADR-057 要消除的东西。
///
/// 跨平台：Unix (Linux/macOS) 用 `sh -c`，Windows 用 `powershell -NoProfile -NonInteractive -Command`。
/// 超时后**杀进程树**（不只 shell）：Windows taskkill /T /F，Unix 进程组 kill，
/// 避免派生服务进程残留为孤儿（opencode #30868 同款问题）。
///
/// 输出经统一截断层**尾部截断**（50KB / 2000 行；`stdout_truncated`/
/// `stderr_truncated` 标志），防大输出（实测单条 45 万字符）压垮上下文。
///
/// `log_dir` 配置时：**截断前**将完整输出（header + stdout + stderr 分节）
/// 落盘（best effort），结果附 `log_file` / `*_total_bytes`；截断标记指引
/// 路径——模型可经 `read_file` 的 offset/limit 回读完整内容（消除"截断即丢失"）。
///
/// `#[cfg(test)]`：生产零调用者（ADR-057），只服务本模块的取消/超时测试；
/// 不加这个门控时 `pub(crate)` 仍然会被 `dead_code` 报错（
/// `cargo clippy --all-targets -- -D warnings`）。
#[cfg(test)]
pub(crate) async fn execute_command_action(
    command: &str,
    cwd: Option<&str>,
    timeout_secs: Option<u64>,
    log_dir: Option<&Path>,
) -> Result<Value> {
    execute_command_action_cancellable(command, cwd, timeout_secs, log_dir, None).await
}

/// 同 [`execute_command_action`]，但支持**外部取消**（用户「停止」按钮）。
///
/// `cancel` 置位时：杀进程树 → 返回 `executor: 命令已取消`（**不**标 timeout——
/// 取消不是超时）。取消检查粒度 50ms；正常退出路径仍是零延迟等待。
#[cfg(test)]
pub(crate) async fn execute_command_action_cancellable(
    command: &str,
    cwd: Option<&str>,
    timeout_secs: Option<u64>,
    log_dir: Option<&Path>,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<Value> {
    let timeout = timeout_secs.unwrap_or(DEFAULT_COMMAND_TIMEOUT_SECS);

    let mut cmd = build_shell_command(command);
    cmd.stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);

    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }

    let started_at = tokio::time::Instant::now();
    let mut child = cmd
        .spawn()
        .map_err(|e| TianyanError::Custom(format!("executor: 命令执行失败：{}", e)))?;

    let stdout_handle = child
        .stdout
        .take()
        .map(|reader| tokio::spawn(read_reader_to_vec(reader)));
    let stderr_handle = child
        .stderr
        .take()
        .map(|reader| tokio::spawn(read_reader_to_vec(reader)));

    // 注册子进程（关停时按进程树统一清理；命令结束 drop 自动注销）
    let _child_guard = ChildGuard::new(child.id());

    // 等待退出：正常退出 / 超时 / **用户取消** 三路竞争。
    // 「停止」此前只在轮顶与 chunk 循环生效——长命令执行期间点停止毫无反应。
    //
    // 实现用 **try_wait 轮询**而非 select!：Linux 上 select! + `child.wait()`
    // 组合实测取消标志置位后仍等满命令时长（WSL/CI：30s 未中断，Windows 未复现），
    // 轮询实现跨平台语义一致、不依赖 waker 语义（代价：正常结束最多多 20ms 观测延迟）。
    let outcome = loop {
        if let Some(flag) = cancel.as_ref() {
            if flag.load(AtomicOrdering::Relaxed) {
                break CommandWaitOutcome::Cancelled;
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => break CommandWaitOutcome::Exited(status),
            Ok(None) => {}
            Err(e) => break CommandWaitOutcome::Failed(format!("{e}")),
        }
        if started_at.elapsed() >= Duration::from_secs(timeout) {
            break CommandWaitOutcome::TimedOut;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    match outcome {
        CommandWaitOutcome::Exited(status) => {
            let stdout_bytes = if let Some(handle) = stdout_handle {
                match handle.await {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        tracing::warn!("读取 stdout 任务失败: {}", e);
                        Vec::new()
                    }
                }
            } else {
                Vec::new()
            };
            let stderr_bytes = if let Some(handle) = stderr_handle {
                match handle.await {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        tracing::warn!("读取 stderr 任务失败: {}", e);
                        Vec::new()
                    }
                }
            } else {
                Vec::new()
            };

            // 输出体量治理：命令输出原样可达数十万字符——尾部截断（错误/摘要
            // 通常在尾部；50KB / 2000 行双上限），防单条结果压垮上下文。
            //
            // 先剥 ANSI 控制序列：PowerShell 的 `Select-String` 会给匹配文本加反向
            // 高亮（`ESC[7m…ESC[0m`），这些字节原样回传会让结果里尽是 `\u001b[7m`
            // （既占 token，又让人误以为输出里有乱码）。落盘、截断、返回三处都基于
            // 剥离后的文本，口径一致。
            let stdout_text =
                crate::common::ansi::strip_ansi(&String::from_utf8_lossy(&stdout_bytes))
                    .into_owned();
            let stderr_text =
                crate::common::ansi::strip_ansi(&String::from_utf8_lossy(&stderr_bytes))
                    .into_owned();
            // 截断前先把完整输出落盘（best effort）——截断标记附路径指引，
            // 模型可按需回读完整内容（read_file 分页），截掉的部分不再"永久丢失"。
            let log_file =
                write_full_output_log(log_dir, command, cwd, &stdout_text, &stderr_text).await;
            let note = match &log_file {
                Some(path) => {
                    format!("，完整输出已保存至 {path}（可用 read_file 的 offset/limit 分页读取）")
                }
                None => String::new(),
            };
            let out_trunc = truncate::truncate_tail_noted(&stdout_text, &note);
            let err_trunc = truncate::truncate_tail_noted(&stderr_text, &note);
            let exit_code = status.code().unwrap_or(-1);
            let mut payload = json!({
                "stdout": out_trunc.text,
                "stderr": err_trunc.text,
                "stdout_truncated": out_trunc.truncated,
                "stderr_truncated": err_trunc.truncated,
                "stdout_total_bytes": out_trunc.total_bytes,
                "stderr_total_bytes": err_trunc.total_bytes,
                "log_file": log_file,
                "exit_code": exit_code,
            });
            // 「进程自己没起来」的退出码：只说数字（`3221225786`）对模型和用户都没有信息量，
            // 补一句诊断 + 常见原因。0xC0000142 = STATUS_DLL_INIT_FAILED，实测出现在
            // **子进程（尤其 Windows PowerShell 5.1）在资源紧张 / 无控制台时 CLR 初始化失败**
            // （WER 签名：`PowerShell.ConsoleControl+<>c.<.cctor>` 抛 Win32Exception）。
            if let Some(hint) = startup_failure_hint(exit_code) {
                if let Some(obj) = payload.as_object_mut() {
                    obj.insert("startup_failure".to_string(), json!(hint));
                }
            }
            Ok(payload)
        }
        CommandWaitOutcome::Failed(e) => Err(TianyanError::Custom(format!(
            "executor: 命令执行失败：{}",
            e
        ))),
        CommandWaitOutcome::TimedOut => {
            // 杀进程树（taskkill /T 或 kill 逐级补刀），再回收子进程
            if let Some(pid) = child.id() {
                kill_process_tree(pid).await;
            }
            // 回收加 2s 兜底：杀信号已发，但某些环境 wait 不返回
            if tokio::time::timeout(Duration::from_secs(2), child.wait())
                .await
                .is_err()
            {
                tracing::warn!("等待超时子进程退出超时（2s），放弃回收");
            }
            Err(TianyanError::timeout("executor: 执行超时"))
        }
        CommandWaitOutcome::Cancelled => {
            // 同超时路径：先杀进程树再回收（2s 兜底），避免派生进程残留为孤儿
            if let Some(pid) = child.id() {
                kill_process_tree(pid).await;
            }
            if tokio::time::timeout(Duration::from_secs(2), child.wait())
                .await
                .is_err()
            {
                tracing::warn!("等待被取消命令退出超时（2s），放弃回收");
            }
            Err(TianyanError::Custom(
                "executor: 命令已取消（用户停止）".to_string(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// 全局子进程注册表测试互斥——定义已提升到 `executor::test_support`
    /// （供 test_discovery / verification 等模块的取消测试复用；背景见该模块文档）。
    use crate::executor::test_support::CHILD_REGISTRY_LOCK;
    use std::time::Duration;

    /// 有限轮询等待任务进入终态（避免测试卡死）。
    async fn wait_terminal(manager: &CommandManager, id: &str) -> CommandTask {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        loop {
            let t = manager.get(id).await.expect("任务应存在");
            if t.status != CommandTaskStatus::Running {
                return t;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "后台任务未在期限内进入终态"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    #[tokio::test]
    async fn test_execute_command_cancelled_by_flag() {
        // T1：工具执行期可中断——取消标志置位后命令应在轮询粒度内被杀死并返回取消错误
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            flag.store(true, AtomicOrdering::Relaxed);
        });
        // 确定性慢命令（不依赖 ping 的网络行为/耗时）
        let cmd = if cfg!(target_os = "windows") {
            "Start-Sleep -Seconds 30"
        } else {
            "sleep 30"
        };
        let started = tokio::time::Instant::now();
        let err = execute_command_action_cancellable(cmd, None, Some(60), None, Some(cancel))
            .await
            .unwrap_err();
        let elapsed = started.elapsed();
        assert!(
            err.to_string().contains("已取消"),
            "取消应返回取消错误：{err}"
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "取消应在 5s 内生效（实际 {elapsed:?}）"
        );
        assert!(!err.is_timeout(), "取消不应被分类为超时");
    }

    #[tokio::test]
    async fn test_running_child_registry_register_and_unregister() {
        // T1：关停清理的基础——子进程运行期注册、结束后自动注销，且可定向终止。
        // 不调用全局 kill_all：并行测试下它会误杀同批其他测试的子进程。
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        let before: std::collections::HashSet<u32> =
            running_children().iter().map(|e| *e.key()).collect();
        // 确定性慢命令 + **局部取消标志**结束自己（不调 kill_process_tree：
        // 并行测试下按 pid 差集取到的可能是别人的进程，会误杀其他测试的命令）
        let cancel = Arc::new(AtomicBool::new(false));
        let cmd = if cfg!(target_os = "windows") {
            "Start-Sleep -Seconds 30"
        } else {
            "sleep 30"
        };
        let cancel_for_task = cancel.clone();
        let handle = tokio::spawn(async move {
            execute_command_action_cancellable(cmd, None, Some(60), None, Some(cancel_for_task))
                .await
        });
        // 等本测试的子进程注册（相对基线取差集，不受并发测试影响）
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut own: Vec<u32> = Vec::new();
        while own.is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
            own = running_children()
                .iter()
                .map(|e| *e.key())
                .filter(|p| !before.contains(p))
                .collect();
        }
        assert!(
            !own.is_empty(),
            "运行中的命令子进程应注册到注册表（差集非空）"
        );

        // 用**局部**取消标志结束自己的命令（不碰全局进程状态）
        cancel.store(true, AtomicOrdering::Relaxed);
        let _ = handle.await.expect("任务应正常结束");

        // 注销：结束后自己的 pid 应移出注册表
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while own.iter().any(|p| running_children().contains_key(p))
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        for pid in &own {
            assert!(
                !running_children().contains_key(pid),
                "命令结束后应自动注销 pid={pid}"
            );
        }
    }

    #[tokio::test]
    async fn test_kill_all_running_children_counts_registered() {
        // kill_all 的契约：把注册项计入处理数（真实杀进程行为由定向测试与
        // 超时路径覆盖）。用不可能的假 pid 验证遍历/计数，避免误杀并行测试。
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 持锁期间注册表内没有兄弟测试的进程
        let fake: u32 = 999_999_999;
        register_child(fake);
        let killed = kill_all_running_children().await;
        unregister_child(fake);
        assert!(killed >= 1, "应把注册项计入处理数：{killed}");
        assert!(!running_children().contains_key(&fake), "假 pid 应已注销");
    }

    #[tokio::test]
    async fn test_execute_command() {
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        let result = execute_command_action("echo Hello", None, Some(5), None).await;
        assert!(result.is_ok());
        let output = result.unwrap();
        assert!(output["stdout"].as_str().unwrap_or("").contains("Hello"));
    }

    #[tokio::test]
    async fn test_execute_command_output_truncated() {
        // 输出体量治理：超限输出按尾部截断（统一截断标记 + 显式标志）。
        // Windows 走 powershell、Unix 走 sh——各自构造产生 >50KB 输出的命令。
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        let cmd = if cfg!(target_os = "windows") {
            "1..3000 | ForEach-Object { 'A' * 30 }"
        } else {
            "yes AAAAAAAAAAAAAAAAAAAAAAAAAAAAAA | head -n 3000"
        };
        let output = execute_command_action(cmd, None, Some(30), None)
            .await
            .unwrap();
        let stdout = output["stdout"].as_str().unwrap_or("");
        assert_eq!(
            output["stdout_truncated"].as_bool(),
            Some(true),
            "超限输出应标记截断"
        );
        assert!(
            output["log_file"].is_null(),
            "未配置日志目录时不应返回 log_file"
        );
        assert!(
            output["stdout_total_bytes"].as_u64().unwrap_or(0) > 50 * 1024,
            "应返回原始总量，供判断截掉多少"
        );
        assert!(
            stdout.contains("输出已截断"),
            "应包含统一截断标记：{stdout:?}"
        );
        assert!(
            stdout.len() < 60 * 1024,
            "截断后体量应受限于预算：{}",
            stdout.len()
        );
    }
    #[tokio::test]
    async fn test_execute_command_spills_full_output_when_dir_configured() {
        // 截断 + 落盘闭环：大输出尾部截断后，完整输出（含被截掉的头部）在
        // 落盘文件中可回读（read_file 分页）；截断标记指引路径。
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        let dir = tempfile::tempdir().unwrap();
        let cmd = if cfg!(target_os = "windows") {
            "1..3000 | ForEach-Object { $p = if ($_ -le 1500) { 'HEADER' } else { 'TAIL' }; \"$p-\" + ('x' * 40) + \"-$_\" }; [Console]::Error.WriteLine('ERR-MARKER-42')"
        } else {
            "for i in $(seq 1 3000); do if [ $i -le 1500 ]; then p=HEADER; else p=TAIL; fi; echo \"$p-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx-$i\"; done; echo 'ERR-MARKER-42' 1>&2"
        };
        let output = execute_command_action(cmd, None, Some(30), Some(dir.path()))
            .await
            .unwrap();
        assert_eq!(
            output["stdout_truncated"].as_bool(),
            Some(true),
            "超限应截断"
        );
        let total = output["stdout_total_bytes"].as_u64().unwrap();
        assert!(total > 50 * 1024, "应返回原始总量：{total}");
        let log_file = output["log_file"]
            .as_str()
            .expect("配置目录后应返回 log_file");
        let content = tokio::fs::read_to_string(log_file).await.unwrap();
        // 判别核心：被截掉的头部（HEADER）只在落盘文件里、不在返回文本里
        assert!(content.contains("HEADER-"), "落盘文件应含被截掉的头部行");
        assert!(
            content.len() > total as usize,
            "文件应含完整 stdout（及 header）：{} > {total}",
            content.len()
        );
        assert!(
            content.contains("[stderr]") && content.contains("ERR-MARKER-42"),
            "落盘文件应含 stderr 分节"
        );
        let stdout = output["stdout"].as_str().unwrap();
        assert!(stdout.contains("完整输出已保存至"), "截断标记应指引路径");
        assert!(!stdout.contains("HEADER-"), "返回文本不应含被截掉的头部");
    }

    #[tokio::test]
    async fn test_command_timeout_is_timeout_error() {
        // 子进程运行时长超过超时阈值：Windows 用 ping 计数（约 4s），Unix 用 sleep
        // 确定性慢命令（不依赖 ping 的网络行为——CI/并发下 ping 可能快速失败）
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        let cmd = if cfg!(target_os = "windows") {
            "Start-Sleep -Seconds 5"
        } else {
            "sleep 5"
        };
        // 并行全量下 Windows PowerShell 偶发启动即失败（exit 1、无输出）——那与
        // "超时语义失效"不同（后者每次都会返回 Ok），故最多重试 3 次：任一次
        // 得到 timeout 即通过；三次都提前退出才算失败（判别力保留）。
        let mut last: Option<String> = None;
        for _ in 0..3 {
            match execute_command_action(cmd, None, Some(1), None).await {
                Err(e) if e.is_timeout() => return,
                Ok(v) => last = Some(format!("提前退出: {v}")),
                Err(e) => last = Some(format!("非超时错误: {e}")),
            }
        }
        panic!("三次执行均未超时（超时语义可能失效）：{last:?}");
    }

    #[tokio::test]
    async fn test_ready_probe_pattern_marks_ready() {
        // 日志关键词就绪探测：进程输出匹配 pattern 后任务标记 ready 并通知。
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        let dir = tempfile::tempdir().unwrap();
        let manager = CommandManager::new(Some(dir.path().to_path_buf()));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<String>(1);
        let notifier = TestReadyNotifier { tx };
        let manager = manager.with_notifier(Arc::new(notifier));

        // 输出 READY 后持续运行的命令（模拟长驻服务：就绪后不退出）
        let cmd = if cfg!(target_os = "windows") {
            "echo READY_SIGNAL; Start-Sleep -Seconds 30"
        } else {
            "echo READY_SIGNAL && sleep 30"
        };
        let spec = ReadySpec {
            port: None,
            pattern: Some("READY_SIGNAL".to_string()),
            initial_delay_ms: 100,
            timeout_ms: 10_000,
        };
        let task = manager
            .spawn_background("sess-r", cmd, None, Some(spec), 0, None)
            .await
            .unwrap();

        // 等待就绪通知（探测循环异步执行）
        let note = tokio::time::timeout(Duration::from_secs(15), rx.recv())
            .await
            .expect("就绪通知超时");
        assert!(
            note.as_deref().unwrap_or("").contains("READY_SIGNAL"),
            "通知应包含日志关键词: {:?}",
            note
        );
        let t = manager.get(&task.id).await.unwrap();
        assert!(t.ready, "任务应标记为已就绪");
        assert_eq!(
            t.status,
            CommandTaskStatus::Running,
            "长驻服务就绪后仍应运行中"
        );

        // 收尾：杀掉进程
        manager.kill(&task.id, CancelSource::User).await.unwrap();
    }

    /// 测试就绪通知器（channel 转发通知内容）。
    struct TestReadyNotifier {
        tx: tokio::sync::mpsc::Sender<String>,
    }
    #[async_trait]
    impl CommandNotifier for TestReadyNotifier {
        async fn on_command_terminal(&self, _s: &str, _t: &CommandTask, _r: usize) {}
        async fn on_command_ready(&self, _s: &str, _t: &CommandTask, note: &str) {
            let _ = self.tx.send(note.to_string()).await;
        }
    }

    /// 窗口内完成 → 同步交付，不进任务列表。
    #[tokio::test]
    async fn test_inline_window_returns_result_when_command_finishes() {
        let _g = CHILD_REGISTRY_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let manager = CommandManager::new(Some(dir.path().to_path_buf()));
        let outcome = manager
            .spawn_with_wait(
                "sess-w",
                "echo FAST_PATH",
                None,
                Duration::from_secs(INLINE_WAIT_SECS),
                None,
                0,
                None,
                None,
            )
            .await
            .unwrap();
        match outcome {
            CommandOutcome::Completed(payload) => {
                assert!(
                    payload.to_string().contains("FAST_PATH"),
                    "同步结果应含 stdout：{payload}"
                );
            }
            CommandOutcome::Background(task) => {
                panic!("短命令不该转后台（窗口 {INLINE_WAIT_SECS}s）：{}", task.id)
            }
        }
    }

    /// 超过窗口 → 转后台，且**不等命令结束**——这是「主流程不被按住」的唯一判据。
    ///
    /// 判别力：把等待改回「同步等满 timeout_secs」（旧语义），或把 `INLINE_WAIT_SECS`
    /// 放大到超过命令时长，本用例红（`Completed` 分支 panic）。
    #[tokio::test]
    async fn test_inline_window_exceeded_turns_background_without_waiting() {
        let _g = CHILD_REGISTRY_LOCK.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let manager = CommandManager::new(Some(dir.path().to_path_buf()));
        // 命令时长必须显著大于窗口，否则测的是「命令跑得快」而不是「窗口到点就放走」
        let slow = if cfg!(target_os = "windows") {
            "Start-Sleep -Seconds 8"
        } else {
            "sleep 8"
        };
        let started = std::time::Instant::now();
        let outcome = manager
            .spawn_with_wait(
                "sess-w",
                slow,
                None,
                Duration::from_secs(INLINE_WAIT_SECS),
                None,
                0,
                None,
                None,
            )
            .await
            .unwrap();
        let elapsed = started.elapsed();
        match outcome {
            CommandOutcome::Background(task) => {
                assert_eq!(task.status, CommandTaskStatus::Running);
                assert!(
                    elapsed < Duration::from_secs(8),
                    "必须按窗口返回、不等命令跑完：{elapsed:?}"
                );
                manager.kill(&task.id, CancelSource::User).await.unwrap();
            }
            CommandOutcome::Completed(_) => {
                panic!("8 秒命令必须转后台（窗口只有 {INLINE_WAIT_SECS}s）")
            }
        }
    }

    #[tokio::test]
    async fn test_spawn_background_echo_completes() {
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        let dir = tempfile::tempdir().unwrap();
        let manager = CommandManager::new(Some(dir.path().to_path_buf()));
        let task = manager
            .spawn_background("sess-1", "echo Hello", None, None, 0, None)
            .await
            .unwrap();
        assert!(
            task.id.starts_with(COMMAND_TASK_PREFIX),
            "ID 应带 cmd_ 前缀"
        );
        assert!(task.pid.is_some(), "spawn 后应有 PID");
        assert!(task.log_file.is_some(), "配置 logs_dir 后应有日志文件");

        let t = wait_terminal(&manager, &task.id).await;
        assert_eq!(t.status, CommandTaskStatus::Completed);
        assert_eq!(t.exit_code, Some(0));
        assert!(t.output_tail.contains("Hello"), "输出尾部应含命令输出");
        assert!(t.completed_at.is_some());

        let log = tokio::fs::read_to_string(t.log_file.clone().unwrap())
            .await
            .unwrap();
        assert!(log.contains("Hello"), "日志文件应含完整输出");
    }

    /// 判别性回归（2026-12-15）：日志文件名不得由「进程内计数器」派生。
    ///
    /// 现场：`command_logs/` 是全体会话共享、跨进程持久的目录，而日志名是
    /// `cmd_{seq}.log`——`CommandManager::new`（进程启动 / 配置热重载重建 agent）
    /// 把 seq 打回 0，新会话从 `cmd_0.log` 重新写，把上一轮的同名日志 truncate 掉
    /// （`D:\tianyan\command_logs` 实测 6 轮进程互相覆盖，约 6 成已丢）。
    ///
    /// 判别：重建一个等价于「重启」的新 manager 再跑命令，两次的 log_file 必须
    /// 不同，且第一份日志内容原样还在。旧实现两次都是 `dir/cmd_0.log` → 必红。
    #[tokio::test]
    async fn test_command_log_survives_manager_rebuild() {
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        let dir = tempfile::tempdir().unwrap();
        let dir_path = dir.path().to_path_buf();

        let m1 = CommandManager::new(Some(dir_path.clone()));
        let t1 = m1
            .spawn_background("sess-1", "echo FIRST_RUN", None, None, 0, None)
            .await
            .unwrap();
        let t1 = wait_terminal(&m1, &t1.id).await;
        let p1 = t1.log_file.clone().expect("应有日志文件");
        assert!(
            tokio::fs::read_to_string(&p1)
                .await
                .unwrap()
                .contains("FIRST_RUN"),
            "第一条日志应含 FIRST_RUN"
        );
        drop(m1);

        // 等价于重启 / 配置热重载后重建：新 manager 的 seq 从 0 开始
        let m2 = CommandManager::new(Some(dir_path.clone()));
        let t2 = m2
            .spawn_background("sess-2", "echo SECOND_RUN", None, None, 0, None)
            .await
            .unwrap();
        let t2 = wait_terminal(&m2, &t2.id).await;
        let p2 = t2.log_file.clone().expect("应有日志文件");

        assert_ne!(p1, p2, "重建后的新命令不得复用上一轮的日志文件名");
        let after = tokio::fs::read_to_string(&p1).await.unwrap();
        assert!(
            after.contains("FIRST_RUN") && !after.contains("SECOND_RUN"),
            "上一轮的日志不得被覆盖：{after}"
        );
    }

    /// 日志按会话分桶 + session id 净化：`{logs_dir}/{session_key}/{id}.log`。
    ///
    /// session id 可以由客户端传入任意字符串，直接拼路径有穿越风险（`..` / `/`）。
    #[tokio::test]
    async fn test_command_log_is_session_scoped_and_sanitized() {
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        let dir = tempfile::tempdir().unwrap();
        let manager = CommandManager::new(Some(dir.path().to_path_buf()));

        let t_ok = manager
            .spawn_background("sess-A", "echo ok", None, None, 0, None)
            .await
            .unwrap();
        let p_ok = PathBuf::from(t_ok.log_file.clone().expect("应有日志文件"));
        assert_eq!(
            p_ok.parent().map(|p| p.to_path_buf()),
            Some(dir.path().join("sess-A")),
            "日志应落在会话自己的子目录里：{}",
            p_ok.display()
        );
        wait_terminal(&manager, &t_ok.id).await;

        // 恶意 session id：不得逃逸出 logs_dir
        let t_evil = manager
            .spawn_background("../../escape", "echo ok", None, None, 0, None)
            .await
            .unwrap();
        let p_evil = PathBuf::from(t_evil.log_file.clone().expect("应有日志文件"));
        assert!(
            p_evil.starts_with(dir.path()),
            "净化后仍必须在日志根目录之内：{}",
            p_evil.display()
        );
        wait_terminal(&manager, &t_evil.id).await;
    }

    /// 造一条「慢命令」（取消 / 并发许可测试用）。
    ///
    /// **用 `pwsh`，不要写裸 `powershell`**：裸名解析到 **Windows PowerShell 5.1**，
    /// 而 5.1 在「无窗口 / 资源紧张」时会于 `Microsoft.PowerShell.ConsoleControl` 的
    /// **静态构造**里抛 `Win32Exception`，进程随之崩掉、由 CSRSS 弹出
    /// `powershell.exe - Application Error 0xc0000142`。
    ///
    /// WER 实证（本机 2026-11-02，三条 `Critical_powershell.exe_…` 报告，与「跑本模块
    /// `cargo test` 就弹窗」的时刻完全重合）：
    /// `P3 = System.ComponentModel.Win32Exception` /
    /// `P5 = Microsoft.PowerShell.ConsoleControl+<>c.<.cctor>b__106_1`。
    /// 更早的 `waitfor` / `ping` 撞的是同一个弹窗（一个等句柄、一个要加载网络栈），
    /// 所以这里也不能退回它们。
    ///
    /// pwsh 7 的 console host 对「无窗口控制台」更健壮（本地与 CI 都有 pwsh / sleep）。
    fn slow_command(seconds: u32) -> String {
        if cfg!(target_os = "windows") {
            format!("pwsh -NoProfile -NonInteractive -Command \"Start-Sleep -Seconds {seconds}\"")
        } else {
            format!("sleep {seconds}")
        }
    }

    #[tokio::test]
    async fn test_background_kill_marks_cancelled() {
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        let manager = CommandManager::new(None);
        // 慢命令：见 `slow_command` 的注释（`ping` / `waitfor` / 裸 `powershell` 5.1
        // 都会触发 0xc0000142 HardError 弹窗，后者由 WER 签名锁定到
        // `PowerShell.ConsoleControl` 的静态构造）。
        let cmd = slow_command(20);
        let task = manager
            .spawn_background("sess-1", &cmd, None, None, 0, None)
            .await
            .unwrap();
        manager.kill(&task.id, CancelSource::User).await.unwrap();

        let t = manager.get(&task.id).await.unwrap();
        assert_eq!(t.status, CommandTaskStatus::Cancelled);
        assert_eq!(
            t.cancel_source,
            Some(CancelSource::User),
            "取消来源应记录为用户（通知归因依据）"
        );
        // 终态幂等：再次 kill 为 no-op 不报错
        manager.kill(&task.id, CancelSource::Agent).await.unwrap();
    }

    /// 回归测试（T1-5）：并发许可必须随命令生命周期持有，上限真正生效。
    ///
    /// 旧实现把许可留在 `spawn_background` 局部作用域——函数返回即 drop，
    /// 命令仍在运行但许可已归还，第二个 spawn 直接穿过（上限形同虚设）。
    /// 判别力：注入「提前释放」（许可不随 watcher 存活）时本测试必红。
    #[tokio::test]
    async fn test_max_concurrent_commands_gates_spawn() {
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        let manager = CommandManager::new(None).with_max_concurrent(1);
        // 同上：慢命令统一走 `slow_command`（不再裸调 powershell 5.1）
        let long_cmd = slow_command(5);
        let first = manager
            .spawn_background("sess-c", &long_cmd, None, None, 0, None)
            .await
            .unwrap();

        // 许可被 first 占着（进程仍在运行）→ 第二个 spawn 必须排队，不得立即返回
        let queued = tokio::time::timeout(
            Duration::from_millis(500),
            manager.spawn_background("sess-c", "echo B", None, None, 0, None),
        )
        .await;
        assert!(
            queued.is_err(),
            "并发上限=1 且首个命令仍在运行时，第二个命令应排队等待许可"
        );

        // first 结束 → 许可释放 → 第二个应能启动
        wait_terminal(&manager, &first.id).await;
        let second = tokio::time::timeout(
            Duration::from_secs(10),
            manager.spawn_background("sess-c", "echo B", None, None, 0, None),
        )
        .await
        .expect("首个命令结束后许可应释放，第二个命令应可启动")
        .unwrap();
        let t = wait_terminal(&manager, &second.id).await;
        assert_eq!(t.status, CommandTaskStatus::Completed);
    }

    #[tokio::test]
    async fn test_background_list_and_unknown() {
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        let manager = CommandManager::new(None);
        let task = manager
            .spawn_background("sess-1", "echo A", None, None, 0, None)
            .await
            .unwrap();
        let list = manager.list().await;
        assert!(list.iter().any(|t| t.id == task.id), "列表应包含新任务");
        assert!(
            manager.get("cmd_nope").await.is_none(),
            "未知 ID 应返回 None"
        );
    }

    #[tokio::test]
    async fn test_background_cancelled_does_not_wake() {
        // 回归：取消（用户主动停止）不得唤醒——与委托任务同款
        // （BackgroundTaskManager::finish 的 Cancelled 豁免）。修复前
        // `remaining == 0` 无条件唤醒：取消会话内最后一个任务/级联取消
        // 都会拉起新一轮（用户实测的"循环拉起，得多停一次"）。
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与其他进程类测试互斥（见常量注释）
        #[derive(Clone)]
        struct CountingWaker {
            wakes: Arc<std::sync::atomic::AtomicUsize>,
        }
        #[async_trait]
        impl CommandWaker for CountingWaker {
            async fn wake(&self, _session_id: &str) {
                self.wakes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let manager = CommandManager::new(None);
        manager
            .set_waker(Arc::new(CountingWaker {
                wakes: wakes.clone(),
            }))
            .await;
        // 会话内最后一个任务被取消：remaining 归零（旧行为在此唤醒）
        manager
            .session_counts
            .lock()
            .await
            .insert("s1".to_string(), 1);
        let task = CommandTask {
            id: "cmd_c1".to_string(),
            command: "npm run dev".to_string(),
            cwd: None,
            parent_session_id: "s1".to_string(),
            status: CommandTaskStatus::Cancelled,
            exit_code: None,
            pid: None,
            log_file: None,
            output_tail: String::new(),
            created_at: 0,
            completed_at: Some(1),
            seq: 0,
            anchor_seq: 0,
            cancel_source: Some(CancelSource::User),
            working_directory: None,
            ready: false,
            ready_note: None,
            counted: true,
        };
        manager.notify_task_terminal(task).await;
        assert_eq!(
            wakes.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "取消（用户主动停止）不得唤醒（否则级联取消会形成打扰循环）"
        );
    }

    #[tokio::test]
    async fn test_background_completion_notifies_with_remaining() {
        // 完成通知：终态触发 on_command_terminal，remaining 计数随任务数递减
        // 完成通知：终态触发 on_command_terminal，remaining 计数随任务数递减
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        #[derive(Clone)]
        struct CountingNotifier {
            calls: Arc<Mutex<Vec<(String, String, usize)>>>,
        }
        #[async_trait]
        impl CommandNotifier for CountingNotifier {
            async fn on_command_terminal(
                &self,
                session_id: &str,
                task: &CommandTask,
                remaining: usize,
            ) {
                self.calls
                    .lock()
                    .await
                    .push((session_id.to_string(), task.id.clone(), remaining));
            }
        }
        let calls = Arc::new(Mutex::new(Vec::new()));
        let manager = CommandManager::new(None).with_notifier(Arc::new(CountingNotifier {
            calls: calls.clone(),
        }));

        let t1 = manager
            .spawn_background("sess-1", "echo A", None, None, 0, None)
            .await
            .unwrap();
        let t2 = manager
            .spawn_background("sess-1", "echo B", None, None, 0, None)
            .await
            .unwrap();
        wait_terminal(&manager, &t1.id).await;
        wait_terminal(&manager, &t2.id).await;

        let calls = calls.lock().await.clone();
        assert_eq!(calls.len(), 2, "两个任务各触发一次通知");
        assert!(calls.iter().all(|(s, _, _)| s == "sess-1"));
        // remaining 单调递减：先完成的任务 remaining=1，后完成 remaining=0
        let mut remainings: Vec<usize> = calls.iter().map(|(_, _, r)| *r).collect();
        remainings.sort();
        assert_eq!(remainings, vec![0, 1], "remaining 应为 1 → 0");
    }

    // ── 默认后台 + 前台等待窗口（2026-12 改造）────────────────────────────

    /// 窗口内完成：直接返回同步结果，任务**不出现在注册表**（不在任务面板闪一下）。
    #[tokio::test]
    async fn test_spawn_with_wait_inline_completes_without_task_entry() {
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        let dir = tempfile::tempdir().unwrap();
        let manager = CommandManager::new(Some(dir.path().to_path_buf()));
        let outcome = manager
            .spawn_with_wait(
                "sess-inline",
                "echo inline-ok",
                None,
                Duration::from_secs(20),
                None,
                0,
                None,
                None,
            )
            .await
            .unwrap();
        match outcome {
            CommandOutcome::Completed(payload) => {
                assert!(
                    payload["stdout"]
                        .as_str()
                        .unwrap_or("")
                        .contains("inline-ok"),
                    "应返回同步输出：{payload}"
                );
                assert_eq!(payload["exit_code"].as_i64(), Some(0));
                assert!(payload["log_file"].as_str().is_some(), "应给日志路径");
            }
            CommandOutcome::Background(t) => panic!("短命令不应转后台：{}", t.id),
        }
        assert!(
            manager.list().await.is_empty(),
            "窗口内完成不应留下任务条目（任务面板不应闪一下）"
        );
        assert_eq!(
            manager
                .session_counts
                .lock()
                .await
                .get("sess-inline")
                .copied()
                .unwrap_or(0),
            0,
            "会话计数应归还"
        );
    }

    /// 超窗：转后台（条目保留、进程继续），跑完后照常通知。
    #[tokio::test]
    async fn test_spawn_with_wait_exceeds_window_becomes_background() {
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        struct CountingNotifier {
            calls: Arc<Mutex<usize>>,
        }
        #[async_trait]
        impl CommandNotifier for CountingNotifier {
            async fn on_command_terminal(&self, _s: &str, _t: &CommandTask, _r: usize) {
                *self.calls.lock().await += 1;
            }
        }
        let calls = Arc::new(Mutex::new(0usize));
        let manager = CommandManager::new(None).with_notifier(Arc::new(CountingNotifier {
            calls: calls.clone(),
        }));
        let cmd = if cfg!(target_os = "windows") {
            "Start-Sleep -Seconds 2; echo done"
        } else {
            "sleep 2; echo done"
        };
        let outcome = manager
            .spawn_with_wait(
                "sess-bg",
                cmd,
                None,
                Duration::from_millis(100),
                None,
                0,
                None,
                None,
            )
            .await
            .unwrap();
        let task = match outcome {
            CommandOutcome::Background(t) => t,
            CommandOutcome::Completed(_) => panic!("慢命令不应在 100ms 窗口内完成"),
        };
        assert_eq!(manager.list().await.len(), 1, "转后台后应留在任务列表");
        let done = wait_terminal(&manager, &task.id).await;
        assert_eq!(done.status, CommandTaskStatus::Completed);
        assert_eq!(*calls.lock().await, 1, "完成后应通知一次");
    }

    /// 窗口内取消：杀进程树、条目移除、返回取消错误（不得分类为超时）。
    #[tokio::test]
    async fn test_spawn_with_wait_cancel_during_window() {
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            flag.store(true, AtomicOrdering::Relaxed);
        });
        let cmd = if cfg!(target_os = "windows") {
            "Start-Sleep -Seconds 30"
        } else {
            "sleep 30"
        };
        let manager = CommandManager::new(None);
        let started = tokio::time::Instant::now();
        let err = manager
            .spawn_with_wait(
                "sess-cancel",
                cmd,
                None,
                Duration::from_secs(60),
                None,
                0,
                None,
                Some(cancel),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("已取消"), "{err}");
        assert!(!err.is_timeout(), "取消不应被分类为超时");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "取消应在 5s 内生效（实际 {:?}）",
            started.elapsed()
        );
        assert!(manager.list().await.is_empty(), "取消后不应留下任务条目");
    }

    /// 超窗转后台**不重复执行**：命令只启动一次（副作用只发生一次）。
    ///
    /// 这是「默认后台 + 窗口」相对「超时后重新以后台启动」的关键优势——
    /// 后者会让已经开始产生副作用的命令再跑一遍。
    #[tokio::test]
    async fn test_spawn_with_wait_background_does_not_rerun() {
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker.txt");
        let cmd = if cfg!(target_os = "windows") {
            format!(
                "Add-Content -Path '{}' -Value x; Start-Sleep -Seconds 1",
                marker.display()
            )
        } else {
            format!("echo x >> '{}'; sleep 1", marker.display())
        };
        let manager = CommandManager::new(None);
        let outcome = manager
            .spawn_with_wait(
                "sess-once",
                &cmd,
                None,
                Duration::from_millis(100),
                None,
                0,
                None,
                None,
            )
            .await
            .unwrap();
        let task = match outcome {
            CommandOutcome::Background(t) => t,
            CommandOutcome::Completed(_) => panic!("应转后台"),
        };
        wait_terminal(&manager, &task.id).await;
        let content = tokio::fs::read_to_string(&marker).await.unwrap();
        assert_eq!(
            content.matches('x').count(),
            1,
            "命令只应执行一次：{content:?}"
        );
    }

    #[tokio::test]
    async fn test_background_completion_wakes_on_all_done() {
        // 唤醒：会话内全部命令完成后触发 waker（ADR-013：remaining == 0）
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        #[derive(Clone)]
        struct CountingWaker {
            wakes: Arc<std::sync::atomic::AtomicUsize>,
        }
        #[async_trait]
        impl CommandWaker for CountingWaker {
            async fn wake(&self, session_id: &str) {
                let _ = session_id;
                self.wakes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let manager = CommandManager::new(None);
        manager
            .set_waker(Arc::new(CountingWaker {
                wakes: wakes.clone(),
            }))
            .await;

        let t1 = manager
            .spawn_background("sess-w", "echo A", None, None, 0, None)
            .await
            .unwrap();
        let t2 = manager
            .spawn_background("sess-w", "echo B", None, None, 0, None)
            .await
            .unwrap();
        wait_terminal(&manager, &t1.id).await;
        wait_terminal(&manager, &t2.id).await;
        // watcher 是异步收尾，稍等让唤醒回调执行
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            wakes.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "全部完成后应唤醒恰好一次"
        );
    }

    /// B 方案判别力（长驻服务「就绪」= 完成）：就绪释放「待完成」计数后，
    /// 其余任务均已完成 → 立即唤醒；重复释放幂等。
    /// 修复前：就绪不释放计数 → 服务续跑占住 remaining → 永不唤醒
    /// （allComplete 停滞，需人工停服破局）——本断言固化新语义。
    #[tokio::test]
    async fn test_ready_release_unblocks_wake_and_is_idempotent() {
        let _g = CHILD_REGISTRY_LOCK.lock().await; // 与 kill_all 类测试互斥（见常量注释）
        #[derive(Clone)]
        struct CountingWaker {
            wakes: Arc<std::sync::atomic::AtomicUsize>,
        }
        #[async_trait]
        impl CommandWaker for CountingWaker {
            async fn wake(&self, _session_id: &str) {
                self.wakes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let manager = CommandManager::new(None);
        manager
            .set_waker(Arc::new(CountingWaker {
                wakes: wakes.clone(),
            }))
            .await;

        // 构造一个"运行中的长驻服务"任务（counted=true；会话 s1 计数=1）
        let svc = CommandTask {
            id: "cmd_r1".to_string(),
            command: "dev server".to_string(),
            cwd: None,
            parent_session_id: "s1".to_string(),
            status: CommandTaskStatus::Running,
            exit_code: None,
            pid: Some(1),
            log_file: None,
            output_tail: String::new(),
            created_at: 0,
            completed_at: None,
            seq: 0,
            anchor_seq: 0,
            cancel_source: None,
            working_directory: None,
            ready: false,
            ready_note: None,
            counted: true,
        };
        manager.tasks.lock().await.insert(
            svc.id.clone(),
            TaskEntry {
                task: svc,
                cancelled: false,
                announced: true,
            },
        );
        manager
            .session_counts
            .lock()
            .await
            .insert("s1".to_string(), 1);

        // 就绪：释放计数 → remaining 归零 → 唤醒（B：就绪即"完成"）
        CommandManager::release_wait_count(&manager, "cmd_r1").await;
        assert_eq!(
            wakes.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "就绪释放后 remaining=0 应唤醒（修复前：不释放、不唤醒）"
        );
        assert!(
            !manager.get("cmd_r1").await.unwrap().counted,
            "就绪后 counted 应置 false（不再占住待完成计数）"
        );

        // 幂等：重复释放不重复唤醒、不重复递减
        CommandManager::release_wait_count(&manager, "cmd_r1").await;
        assert_eq!(
            wakes.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "重复释放应幂等（不重复唤醒）"
        );
    }

    /// 回归测试：输出增量事件按**时间窗合并**（ADR-028），且收尾必须 flush
    /// 残留增量——旧实现每读一块 emit 一次（高频命令即事件风暴）。
    #[tokio::test]
    async fn test_drain_output_merges_by_time_window_and_flushes_tail() {
        /// 分块立即就绪的测试 reader（模拟同一时间窗内的多次 read）。
        struct ChunkedReader {
            chunks: Vec<Vec<u8>>,
            idx: usize,
        }
        impl AsyncRead for ChunkedReader {
            fn poll_read(
                mut self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                if self.idx >= self.chunks.len() {
                    return std::task::Poll::Ready(Ok(()));
                }
                buf.put_slice(&self.chunks[self.idx]);
                self.idx += 1;
                std::task::Poll::Ready(Ok(()))
            }
        }

        struct RecordingSink {
            deltas: Mutex<Vec<String>>,
        }
        #[async_trait]
        impl CommandEventSink for RecordingSink {
            async fn emit(&self, _task_id: &str, event: Value) {
                if let Some(d) = event.get("delta").and_then(|v| v.as_str()) {
                    self.deltas.lock().await.push(d.to_string());
                }
            }
        }

        let reader = ChunkedReader {
            chunks: vec![
                b"line-1\n".to_vec(),
                b"line-2\n".to_vec(),
                b"line-3\n".to_vec(),
            ],
            idx: 0,
        };
        let sink = Arc::new(RecordingSink {
            deltas: Mutex::new(Vec::new()),
        });
        let tail: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let file: Arc<Mutex<Option<tokio::fs::File>>> = Arc::new(Mutex::new(None));

        drain_output(
            reader,
            tail.clone(),
            file,
            "cmd_test".to_string(),
            Some(sink.clone()),
            None,
        )
        .await;

        let deltas = sink.deltas.lock().await.clone();
        assert_eq!(
            deltas.len(),
            1,
            "同一时间窗内的多块输出应合并为 1 个事件（实际 {} 个）",
            deltas.len()
        );
        assert_eq!(
            deltas[0], "line-1\nline-2\nline-3\n",
            "合并内容须完整无丢块"
        );
        assert_eq!(tail.lock().await.as_str(), "line-1\nline-2\nline-3\n");
    }

    /// 回归：输出 tail 截断必须 UTF-8 边界安全——旧实现 `String::drain(..excess)`
    /// 在丢弃起点落在多字节字符中间时 panic（当时 release `panic = "abort"` →
    /// 整个进程无痕退出——2026-09-14 后台任务闪退的根因路径；现已改 `unwind`）。
    /// 判别力：输入 33000 字节纯中文（32KB 上限后首切 excess=232，恰落在
    /// 字符内部）——旧实现必 panic 红。
    #[tokio::test]
    async fn test_drain_output_tail_truncation_utf8_safe() {
        let content = "中".repeat(11000); // 33000 字节
        let reader: &[u8] = content.as_bytes();
        let tail: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
        let file: Arc<Mutex<Option<tokio::fs::File>>> = Arc::new(Mutex::new(None));

        drain_output(
            reader,
            tail.clone(),
            file,
            "cmd_utf8".to_string(),
            None,
            None,
        )
        .await;

        let t = tail.lock().await;
        assert!(
            t.len() <= OUTPUT_TAIL_MAX_BYTES,
            "tail 不得超过 32KB 上限（实际 {} 字节）",
            t.len()
        );
        assert!(
            t.chars().all(|c| c == '中'),
            "截断后必须仍是完整字符（不得切出半字符）"
        );
        assert_eq!(t.len(), 32766, "对齐到字符边界后的精确保留量");
    }

    /// 回归（同源单点）：finalize_output 追加退出标记后的 tail 截断
    /// 同样必须 UTF-8 安全（同一 `truncate_keep_tail_bytes` 单点）。
    #[tokio::test]
    async fn test_finalize_task_tail_truncation_utf8_safe() {
        let manager = CommandManager::new(None);
        let tail: Arc<Mutex<String>> = Arc::new(Mutex::new("中".repeat(11000))); // 33000 字节
        let file: Arc<Mutex<Option<tokio::fs::File>>> = Arc::new(Mutex::new(None));

        // 标记 21 字节：33021 → excess 253（恰落在字符内部）——旧实现必 panic 红
        manager
            .finalize_output("cmd_none", Some(0), &tail, &file)
            .await;
        let t = tail.lock().await;
        assert!(t.len() <= OUTPUT_TAIL_MAX_BYTES);
        assert!(
            t.ends_with("--- exit code: 0 ---\n"),
            "保留尾部应含退出标记"
        );
    }

    #[test]
    fn test_decode_utf8_keep_tail_holds_incomplete_sequence() {
        // "中" = E4 B8 AD：前 2 字节被切断 → 残余保留，不出 �
        let bytes = [b'a', 0xE4, 0xB8];
        let (text, rest) = decode_utf8_keep_tail(&bytes);
        assert_eq!(text, "a");
        assert_eq!(rest, vec![0xE4, 0xB8]);

        // 拼上第 3 字节 → 完整解码
        let mut joined = rest;
        joined.push(0xAD);
        let (text2, rest2) = decode_utf8_keep_tail(&joined);
        assert_eq!(text2, "中");
        assert!(rest2.is_empty());
    }

    #[test]
    fn test_decode_utf8_keep_tail_replaces_invalid_bytes() {
        // 非法字节（0xFF）→ �，不积累残余、不卡住
        let (text, rest) = decode_utf8_keep_tail(&[0xFF, b'x']);
        assert!(text.starts_with('\u{FFFD}'));
        assert!(text.ends_with('x'));
        assert!(rest.is_empty());
    }
}
