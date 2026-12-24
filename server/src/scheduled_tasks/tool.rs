//! schedule_task 动态工具：让智能体建立定时任务。
//!
//! # 解耦设计（不依赖 manager 类型）
//!
//! 工具**不持有** [`ScheduledAgentTaskManager`]（也不抱 Weak）——只依赖一个
//! **管理请求通道**（`mpsc::Sender<TaskAdminRequest>`：创建 / 修改）。装配层在 agent
//! 之外创建消费者（持 manager 的 Weak）监听通道处理请求，经 one-shot 响应返回
//! 结果。这样依赖方向单向：工具 → 通道 → 装配层消费者 → manager（无反向依赖），
//! `agent → 工具 → ... → handler → agent` 的功能环被**异步边界切断**（结构上
//! 无环，非 Weak 弱化）。通道生命周期随工具自动结束：agent drop → 工具 drop →
//! sender drop → 通道关闭 → 消费者退出。

use async_trait::async_trait;
use serde::Deserialize;
use tokio::sync::{mpsc, oneshot};

use tianyan::agent::DynamicToolExecutor;
use tianyan::common::error::Result;
use tianyan::model::types::{FunctionDefinition, ToolDefinition};
use tianyan::TianyanError;

use crate::scheduled_tasks::types::{
    CreateScheduledTaskRequest, ScheduledAgentTask, UpdateScheduledTaskRequest,
};

/// schedule_task 工具参数。
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ScheduleTaskArgs {
    /// 任务显示名称。
    pub name: String,
    /// 执行间隔（秒）——旧参数，仅在没给 schedule 时生效（最小 60）。
    #[serde(default)]
    pub interval_secs: u64,
    /// 调度规格（推荐，优先于 interval_secs）：{"kind":"daily","at":"15:30"} / {"kind":"weekly","weekdays":[1,3,5],"at":"09:00"} / {"kind":"once","at":"2026-11-05T15:30"} / {"kind":"every","secs":1800}（本地时间）。
    #[serde(default)]
    pub schedule: Option<tianyan::scheduler::Schedule>,
    /// 错过策略：skip（只在准点跑，错过等下一个）/ within{grace_secs}（时刻点后 N 秒内可补）/ run_once（错过立即补跑，缺省）。
    #[serde(default)]
    pub missed: Option<tianyan::scheduler::MissedPolicy>,
    /// 工作目录（agent 将在此目录完成工作）。
    pub workspace: String,
    /// 给智能体的指令（到点后让它做的事）。
    pub prompt: String,
}

/// 定时任务管理请求（工具 → 通道 → 装配层消费者 → manager）。
///
/// **一个通道承载两种动作**：通道是「工具 ↔ 装配层」的异步边界，与具体动作无关；
/// 按动作各开一条通道只会让装配层多几个消费者、多几处生命周期。工具仍然**不持有**
/// manager（连 Weak 都不抱）——依赖方向单向，功能环被异步边界切断。
pub enum TaskAdminRequest {
    /// 创建任务。
    Create {
        /// 创建请求参数。
        req: CreateScheduledTaskRequest,
        /// 一次性响应通道（工具等待创建结果；manager 不可用时返回 Err）。
        resp_tx: oneshot::Sender<std::result::Result<ScheduledAgentTask, String>>,
    },
    /// 修改已有任务（`task` 是 id 或名称，由 manager 负责定位）。
    Update {
        /// 任务 id 或名称。
        task: String,
        /// 更新参数（部分字段语义）。
        req: UpdateScheduledTaskRequest,
        /// 一次性响应通道。
        resp_tx: oneshot::Sender<std::result::Result<ScheduledAgentTask, String>>,
    },
}

/// 定时任务动态工具（ADR-003 组件工具化：server 层适配 core 动态工具 trait）。
///
/// **不依赖 manager**：只持有创建请求通道。创建任务由装配层消费者（持 manager
/// Weak）处理——工具与 manager 之间是异步边界（channel），无引用依赖。
pub struct ScheduleTaskTool {
    req_tx: mpsc::Sender<TaskAdminRequest>,
}

impl ScheduleTaskTool {
    /// 绑定创建请求通道（装配层创建 channel 并注入）。
    pub fn new(req_tx: mpsc::Sender<TaskAdminRequest>) -> Self {
        Self { req_tx }
    }
}

#[async_trait]
impl DynamicToolExecutor for ScheduleTaskTool {
    fn tool_name(&self) -> String {
        "schedule_task".to_string()
    }

    fn definition(&self) -> ToolDefinition {
        // schema 由 struct 派生（from_schema）——单一事实源
        ToolDefinition::function(FunctionDefinition::from_schema::<ScheduleTaskArgs>(
            "schedule_task",
            "创建后台定时任务：到点在指定工作目录让智能体执行 prompt。调度用 schedule（daily/weekly/once/every，本地时间）；错过策略 missed 见参数（定点任务请显式 skip/within，避免服务重启后补跑）。",
        ))
    }

    async fn execute(&self, _session_id: &str, arguments: &str) -> Result<serde_json::Value> {
        let args: ScheduleTaskArgs = serde_json::from_str(arguments)
            .map_err(|e| TianyanError::Custom(format!("tool: schedule_task 参数无效：{e}")))?;
        if args.name.trim().is_empty() || args.prompt.trim().is_empty() {
            return Err(TianyanError::Custom(
                "tool: schedule_task 需要 name 与 prompt".to_string(),
            ));
        }
        // 间隔下限只对「间隔制」有意义（日历类任务没有这个概念）
        match &args.schedule {
            Some(tianyan::scheduler::Schedule::Every { secs }) if *secs < 60 => {
                return Err(TianyanError::Custom(
                    "tool: schedule_task 间隔最小 60 秒（个人 PC 无需更高频）".to_string(),
                ));
            }
            Some(_) => {}
            None if args.interval_secs < 60 => {
                return Err(TianyanError::Custom(
                    "tool: schedule_task interval_secs 最小 60（个人 PC 无需更高频）；\
                     定点任务请改用 schedule={\"kind\":\"daily\",\"at\":\"HH:MM\"}"
                        .to_string(),
                ));
            }
            None => {}
        }
        let req = CreateScheduledTaskRequest {
            name: args.name,
            interval_secs: match &args.schedule {
                Some(tianyan::scheduler::Schedule::Every { secs }) => *secs,
                // 日历类：落盘前由 manager 用 `schedule` 回填等价间隔（双写）
                Some(_) => 0,
                None => args.interval_secs,
            },
            schedule: args.schedule,
            missed: args.missed,
            workspace: args.workspace,
            prompt: args.prompt,
        };
        // 与 REST 创建**同一份**校验（名称 / 指令非空、间隔 ≥ 60、日历时刻可解析、
        // 星期合法）：装配层的通道消费者是直调 `manager.create`，不过这里就没人拦得住
        // `{"kind":"daily","at":"25:99"}` 这类「永不触发」的规格落盘。
        crate::scheduled_tasks::manager::validate_create(&req)
            .map_err(|e| TianyanError::Custom(format!("tool: schedule_task {e}")))?;
        // 经通道发送创建请求（不持有 manager），等待装配层消费者响应
        let (resp_tx, resp_rx) = oneshot::channel();
        let request = TaskAdminRequest::Create { req, resp_tx };
        self.req_tx.send(request).await.map_err(|_| {
            TianyanError::Custom("tool: schedule_task 定时任务管理器不可用".to_string())
        })?;
        let task = resp_rx
            .await
            .map_err(|_| {
                TianyanError::Custom("tool: schedule_task 定时任务管理器不可用".to_string())
            })?
            .map_err(|e| TianyanError::Custom(format!("tool: schedule_task 创建任务失败：{e}")))?;
        Ok(serde_json::json!({
            "status": "created",
            "id": task.id,
            "name": task.name,
            "cron": task.cron,
            // 与 REST API 同口径：对外一律 RFC3339（内部仍按 epoch 秒记账）
            "next_run_at": task
                .next_run_at
                .and_then(|secs| chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0))
                .map(|d| d.to_rfc3339()),
        }))
    }
}

/// `update_scheduled_task` 工具参数（**只传要改的项**，其余保持原值）。
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct UpdateScheduledTaskArgs {
    /// 要改的任务：任务 id，或任务名称（名称必须唯一命中）。
    pub task: String,
    /// 新的任务显示名称。
    #[serde(default)]
    pub name: Option<String>,
    /// 新的执行间隔（秒，最小 60）——**旧参数**，仅在没给 `schedule` 时生效。
    #[serde(default)]
    pub interval_secs: Option<u64>,
    /// 新的调度规格（与 `schedule_task` 同形，优先于 `interval_secs`）。
    #[serde(default)]
    pub schedule: Option<tianyan::scheduler::Schedule>,
    /// 新的错过策略。
    #[serde(default)]
    pub missed: Option<tianyan::scheduler::MissedPolicy>,
    /// 新的工作目录（空串 = 默认目录）。
    #[serde(default)]
    pub workspace: Option<String>,
    /// 新的指令（每次触发让它做的事）。
    #[serde(default)]
    pub prompt: Option<String>,
    /// 启用 / 停用（`false` = 保留定义但不再触发）。
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// 定时任务修改工具：让智能体改**已有**任务的指令 / 调度 / 启停。
///
/// 此前只有 `schedule_task`（只能新建）：用户说「把那个收盘复盘改成 16:00」时，
/// 智能体唯一能做的是再建一个——于是同一管线出现两份任务并行跑（历史事故：旧任务
/// 未被退役，两条定时链同时执行）。
///
/// **不持有 manager**：与 `schedule_task` 共用同一条请求通道（见 [`TaskAdminRequest`]）。
pub struct UpdateScheduledTaskTool {
    req_tx: mpsc::Sender<TaskAdminRequest>,
}

impl UpdateScheduledTaskTool {
    /// 绑定管理请求通道（装配层创建 channel 并注入）。
    pub fn new(req_tx: mpsc::Sender<TaskAdminRequest>) -> Self {
        Self { req_tx }
    }
}

/// 创建请求构造单点：`UpdateScheduledTaskArgs` 的可选字段 → 部分字段更新请求。
fn to_update_request(args: UpdateScheduledTaskArgs) -> UpdateScheduledTaskRequest {
    UpdateScheduledTaskRequest {
        name: args.name,
        interval_secs: args.interval_secs,
        schedule: args.schedule,
        missed: args.missed,
        workspace: args.workspace,
        prompt: args.prompt,
        enabled: args.enabled,
    }
}

/// 是否至少改了一处（全空等于空请求，直接报错而不是静默成功）。
fn has_any_change(req: &UpdateScheduledTaskRequest) -> bool {
    req.name.is_some()
        || req.interval_secs.is_some()
        || req.schedule.is_some()
        || req.missed.is_some()
        || req.workspace.is_some()
        || req.prompt.is_some()
        || req.enabled.is_some()
}

/// 间隔下限校验（与创建同口径：个人 PC 上更短的间隔只会刷屏）。
fn check_interval_bounds(req: &UpdateScheduledTaskRequest) -> Result<()> {
    if let Some(tianyan::scheduler::Schedule::Every { secs }) = &req.schedule {
        if *secs < 60 {
            return Err(TianyanError::Custom(
                "tool: update_scheduled_task 间隔最小 60 秒".to_string(),
            ));
        }
    }
    if let Some(secs) = req.interval_secs {
        if secs < 60 {
            return Err(TianyanError::Custom(
                "tool: update_scheduled_task interval_secs 最小 60；\n\
                 定点任务请改用 schedule={\"kind\":\"daily\",\"at\":\"HH:MM\"}"
                    .to_string(),
            ));
        }
    }
    Ok(())
}

#[async_trait]
impl DynamicToolExecutor for UpdateScheduledTaskTool {
    fn tool_name(&self) -> String {
        "update_scheduled_task".to_string()
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition::function(FunctionDefinition::from_schema::<UpdateScheduledTaskArgs>(
            "update_scheduled_task",
            "修改一个已有定时任务：task 传 id 或唯一名称（不知道就先传大概的名称，报错会列出全部）；只传要改的字段。要彻底删除请让用户在界面上删。",
        ))
    }

    async fn execute(&self, _session_id: &str, arguments: &str) -> Result<serde_json::Value> {
        let args: UpdateScheduledTaskArgs = serde_json::from_str(arguments).map_err(|e| {
            TianyanError::Custom(format!("tool: update_scheduled_task 参数无效：{e}"))
        })?;
        let task_key = args.task.trim().to_string();
        if task_key.is_empty() {
            return Err(TianyanError::Custom(
                "tool: update_scheduled_task 需要 task（任务 id 或名称）".to_string(),
            ));
        }
        let req = to_update_request(args);
        if !has_any_change(&req) {
            return Err(TianyanError::Custom(
                "tool: update_scheduled_task 至少要给一个要改的字段\
                 （name / prompt / schedule / interval_secs / missed / workspace / enabled）"
                    .to_string(),
            ));
        }
        check_interval_bounds(&req)?;

        let (resp_tx, resp_rx) = oneshot::channel();
        self.req_tx
            .send(TaskAdminRequest::Update {
                task: task_key,
                req,
                resp_tx,
            })
            .await
            .map_err(|_| {
                TianyanError::Custom("tool: update_scheduled_task 定时任务管理器不可用".to_string())
            })?;
        let task = resp_rx
            .await
            .map_err(|_| {
                TianyanError::Custom("tool: update_scheduled_task 定时任务管理器不可用".to_string())
            })?
            .map_err(|e| {
                TianyanError::Custom(format!("tool: update_scheduled_task 修改失败：{e}"))
            })?;
        Ok(serde_json::json!({
            "status": "updated",
            "id": task.id,
            "name": task.name,
            "schedule": task.effective_schedule().describe(),
            "missed": task.effective_missed().describe(),
            "enabled": task.enabled,
            // 与 REST API 同口径：对外一律 RFC3339（内部仍按 epoch 秒记账）
            "next_run_at": task
                .next_run_at
                .and_then(|secs| chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0))
                .map(|d| d.to_rfc3339()),
        }))
    }
}
