//! Agent 交互类工具执行器：execute_command / call_skill / ask_user / self_check /
//! delegate_to_agent。

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use futures::future::BoxFuture;

use crate::agent::r#loop::{
    AgentLoop, AgentLoopConfig, AgentLoopResult, ToolExecutorKind, TurnPolicy,
};
use crate::agent::stream_forward::{
    spawn_stream_forwarder, NullDeliver, StreamEventDeliver, TaskSinkDeliver,
};
use crate::agent::tool_params::{
    AskUserParams, CallSkillParams, DelegateToAgentParams, ExecuteCommandParams,
    SubmitResultParams, SuggestRoleParams, TaskCancelParams, TaskStatusParams,
};
use crate::agent::types::{AgentStreamChunk, StreamChunkType, StreamEventSender};
use crate::common::error::TianyanError;
use crate::common::truncate::truncate_utf8_boundary;
use crate::common::types::{ContentLevel, ContextNamespace, Message, TianyanUri};
use crate::executor::command::{
    CommandOutcome, ReadySpec, DEFAULT_READY_INITIAL_DELAY_MS, DEFAULT_READY_TIMEOUT_MS,
    INLINE_WAIT_SECS,
};
use crate::executor::Action;
use crate::model::types::{FunctionDefinition, ToolCall, ToolDefinition};

use super::{parse_params, safety_violation, wrap_tool_error, ToolExecutionOutcome, ToolRegistry};

/// `submit_result` 工具名（请求侧注入与执行侧豁免的**单点**）。
pub(crate) const SUBMIT_RESULT_TOOL: &str = "submit_result";

/// 是否为协议工具（角色白名单豁免判定的单点）。
///
/// **协议工具**是循环协议的一部分，不是角色能力——请求侧恒注入、执行侧恒允许。
/// 历史 bug：`submit_result` 由 [`ToolRegistry::build_delegate_tools`] 恒注入请求
/// 工具列表，但执行侧按角色白名单过滤时**没有豁免**它 → 模型看到工具、调用却被拒
/// （"角色 X 不允许使用工具 submit_result"），子代理最终结果只能靠最后一条输出兜底，
/// 且模型会浪费轮次重试。白名单表达的是"角色能力边界"，协议工具不应受其约束。
///
/// 名字清单来自 [`super::builtin_tools::PROTOCOL_TOOLS`]（执行表）——豁免判定与
/// "可执行"必须同源，否则又会分裂成两份清单（本次改造前的 `match` 分支就是第二份）。
pub(crate) fn is_protocol_tool(name: &str) -> bool {
    super::builtin_tools::is_protocol_tool(name)
}

/// task_status 列表模式的默认返回条数（最近优先）。
const LIST_DEFAULT_LIMIT: usize = 20;
/// task_status 列表模式的条数上限（防单次调用 dump 过多条目）。
const LIST_MAX_LIMIT: usize = 100;
/// 列表条目中文本字段（description / command / error）的截断阈值——
/// 360 字节（UTF-8 边界安全，约 120 汉字）。
const LIST_ITEM_TEXT_MAX_BYTES: usize = 360;

/// 目录归属键（U5：task_status 视野比较用）——统一分隔符、去尾斜杠；
/// Windows 大小写不敏感（与文件系统语义一致）。
///
/// 任务创建时快照的归属目录与查询时本会话目录都经此键比较，
/// 保证「同一目录不同写法」（分隔符 / 大小写 / 尾斜杠）能正确匹配。
pub(crate) fn dir_scope_key(path: &std::path::Path) -> String {
    let mut key = path.to_string_lossy().replace('/', "\\");
    while key.len() > 3 && key.ends_with('\\') {
        key.pop();
    }
    if cfg!(windows) {
        key.to_lowercase()
    } else {
        key
    }
}

/// 委托链最大深度（主循环为 0；1 = 一层子 Agent，以此类推）。
pub(crate) const MAX_DELEGATION_DEPTH: usize = 3;

/// 子代理流式事件转发映射（ADR-030：AgentStreamChunk → ChatStreamEvent
/// 同构 JSON，与主会话协议一致——前端完全复用 reducer 渲染）。
///
/// Message chunk（落库即广播已推 message 事件）与 Error 不转发。
/// `_session_id` 由统一转发器传入（本映射的载荷不含 session_id——由转发器
/// 单点注入，保持与主会话同一注入路径）。
fn chunk_to_stream_json(_session_id: &str, chunk: AgentStreamChunk) -> Option<serde_json::Value> {
    if matches!(
        chunk.chunk_type,
        StreamChunkType::Message | StreamChunkType::Error
    ) {
        return None;
    }
    let is_thought = chunk.chunk_type == StreamChunkType::Thought;
    let is_observational = matches!(
        chunk.chunk_type,
        StreamChunkType::ToolCall | StreamChunkType::Observation
    );
    let delta = if is_thought || is_observational {
        String::new()
    } else {
        chunk.delta.clone()
    };
    Some(serde_json::json!({
        "chunk_type": chunk.chunk_type,
        "delta": delta,
        "thinking": if is_thought { Some(chunk.delta) } else { None },
        "finish_reason": if chunk.is_complete {
            chunk.finish_reason.or_else(|| Some("stop".to_string()))
        } else {
            None
        },
        "tool_call": chunk.tool_call,
        "tool_result": chunk.tool_result,
    }))
}

/// 委托循环已解析参数（[`ToolRegistry::resolve_delegate_params`] 的产物）。
///
/// 优先级统一为：显式参数 > 角色值 > 主 Agent 配置/默认值。
struct DelegateLoopParams {
    /// 模型名（显式 model > role.model > 主 Agent 模型）。
    model: String,
    /// 系统提示（None = 无系统提示）。
    system_prompt: Option<String>,
    /// 最大轮数（已钳制到 [1, MAX_TURNS_CAP]）。
    max_turns: usize,
    /// 超时秒数（None = 无限时；后台任务默认无限时）。
    timeout_secs: Option<u64>,
    /// 角色工具白名单（None = 不限制）。
    role_tools: Option<Vec<String>>,
    /// 角色名（白名单拒绝消息用；None = 无角色）。
    role_name: Option<String>,
}

/// 由工具参数构造就绪探测规格（"探测配置可用"校验的**单点**）。
///
/// `ready` 既无 `port` 也无 `pattern`（含空串/纯空白）→ 明确错误：旧行为是探测
/// 永远不满足、静默等到总超时才通知「就绪探测超时」。
///
/// **不再要求 `background: true`**：命令默认就按后台机制启动（前台只是等一个
/// 窗口），就绪探测对默认路径同样成立——窗口内完成时探测随条目消失自动结束。
///
/// `port` 与 `pattern` 可同时给（任一命中即就绪，双保险）；`pattern` 先 trim
/// 判空但按原文匹配。
fn build_ready_spec(params: &ExecuteCommandParams) -> Result<Option<ReadySpec>, TianyanError> {
    let Some(ready) = params.ready.as_ref() else {
        return Ok(None);
    };
    let pattern = ready
        .pattern
        .as_deref()
        .filter(|p| !p.trim().is_empty())
        .map(str::to_string);
    if ready.port.is_none() && pattern.is_none() {
        return Err(TianyanError::invalid_input(
            "tool: 参数无效：ready 需要 port 或 pattern（至少一个，否则探测永远不会就绪）",
        ));
    }
    Ok(Some(ReadySpec {
        port: ready.port,
        pattern,
        initial_delay_ms: ready
            .initial_delay_ms
            .unwrap_or(DEFAULT_READY_INITIAL_DELAY_MS),
        timeout_ms: ready.timeout_ms.unwrap_or(DEFAULT_READY_TIMEOUT_MS),
    }))
}

impl ToolRegistry {
    /// 执行 execute_command 工具：运行 shell 命令（含安全策略 + 审批门控）。
    ///
    /// `session_id` 为真实会话（审批挂起通知/归属用）；`subagent` 为子任务
    /// 执行上下文——审批不交互（未授权操作立即拒绝，上报主 agent 确认）。
    pub(crate) async fn execute_execute_command(
        &self,
        arguments: &str,
        session_id: &str,
        subagent: bool,
    ) -> Result<serde_json::Value, TianyanError> {
        let mut params: ExecuteCommandParams = parse_params(arguments)?;

        // Check command against security policy.
        // If blocked but safety_mode is Transform, try rewriting to a safe equivalent.
        if let Err(security_err) = self.security_policy.check_command(&params.command) {
            if let Some(transformed) = self.security_policy.transform_command(&params.command) {
                tracing::info!(
                    original = %params.command,
                    transformed = %transformed,
                    "命令已由安全策略自动重写"
                );
                params.command = transformed;
            } else {
                return Err(TianyanError::Custom(format!(
                    "tool: 安全违规：{}",
                    security_err,
                )));
            }
        }

        // 默认工作目录：模型未指定 cwd 时使用**会话生效的工作目录**
        // （会话绑定优先 → 全局默认），与 `read_file` / `apply_patch` 同一套
        // 归属规则（`ToolContext::resolve_base_dir`）。
        //
        // 两处都没有可用目录时**拒绝执行**（而不是降级到进程 cwd）：进程 cwd 是
        // 服务安装目录，`echo x > 文件`、`rm -rf build` 这类命令会在那里生效——
        // 「静默降级 + 写操作」的组合比直接拒绝危险得多（用户裁定：宁可否掉，
        // 也不要落到安装目录）。模型显式指定 `cwd` 参数时不受此限。
        let cwd = match params.cwd.clone() {
            Some(cwd) => Some(cwd),
            None => {
                let base = self.resolve_base_dir(session_id).await.map_err(|_| {
                    TianyanError::invalid_input(
                        "tool: 没有可用工作目录，无法执行命令（命令需在会话工作区内运行）。\
                         请为该会话绑定工作区，或显式指定 cwd 参数。",
                    )
                })?;
                Some(base.to_string_lossy().into_owned())
            }
        };

        // Path sandbox for working directory
        if let Some(ref cwd) = cwd {
            safety_violation(self.security_policy.check_path(std::path::Path::new(cwd)))?;
        }

        // 就绪探测规格（可选）：校验在**审批与执行之前**完成——无效配置不会
        // 消耗审批、也不会拉起进程（见 build_ready_spec）。
        let ready_spec = build_ready_spec(&params)?;

        // 审批门控（自动放行安全命令/拒绝关键命令/请求人类确认，
        // 统一序列见 [`ToolRegistry::ensure_approved`]；子任务非交互拒绝，
        // 错误携带"需要主任务授权"标记，由主 agent 在主对话确认后重新委托）
        self.ensure_approved(
            session_id,
            subagent,
            &Action::ExecuteCommand {
                command: params.command.clone(),
                cwd: cwd.clone(),
                // 工具不再开放「等待窗口」旋钮（见 `INLINE_WAIT_SECS`）；审批层的
                // `timeout_secs` 是审批超时，与命令执行无关，这里恒 `None`。
                timeout_secs: None,
            },
        )
        .await?;
        // 默认路径：**后台启动 + 前台等待窗口**（2026-12 改造，取代「超时杀进程」）。
        //
        // - `background: true` → 窗口 0，立即返回 task_id（长驻服务 / 开发服务器）；
        // - 缺省 / `background: false` → 窗口固定 `INLINE_WAIT_SECS`（5s）：窗口内结束
        //   直接返回 stdout/stderr（零额外往返），超窗转后台任务（**不杀进程、不丢输出**），
        //   完成时通知本会话。
        //
        // 窗口为什么不再是模型参数（2026-12-09）：1,917 次前台命令撞 30s 上限被杀且
        // 输出全丢，其中 78% 是模型自己给了 300–2400s 的 `timeout_secs` 在硬等。
        // 上一版把窗口改成「取 `timeout_secs`」——只改了进程归属，主流程仍被按住
        // 同样时长（等待循环在 await 里）。模型对这个旋钮的理解是「命令超时」，
        // 而它实际是「卡住多久」，语义错配。现在窗口固定、参数删除。
        let window_secs = if params.background == Some(true) {
            0
        } else {
            INLINE_WAIT_SECS
        };
        // U5：任务归属工作目录快照（task_status 默认视野按它过滤）——
        // 与 cwd 解耦（cwd 是命令运行目录，可能被模型显式指定）。
        let task_working_directory = self
            .resolve_base_dir(session_id)
            .await
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
        // 时序锚点：任务启动时链上消息数（= 下一条消息的 seq）。
        // 回退到用户输入 U 时，锚点 > U.seq 的任务属于"回退点之后"，
        // 应一并取消（方案 B：任务与链上时序点关联，精确取消）。
        let anchor_seq = match &self.session_manager {
            // 只要「链尾后的下一个 seq」= 消息条数：`MAX(seq) + 1` 即可，
            // 不必读整条链（长会话一次约 190 ms，而每次启动命令都付）。
            Some(sm) => sm.last_seq(session_id).await.map(|s| s + 1).unwrap_or(0),
            None => 0,
        };
        // 会话级取消标志（「停止」置位它）：窗口内同样响应中断——
        // 此前工具执行不读取消，长命令跑着时点停止毫无反应（用户实测）。
        let cancel = self.session_cancel_flag(session_id).await;
        let outcome = self
            .command_tasks
            .spawn_with_wait(
                session_id,
                &params.command,
                cwd.as_deref(),
                std::time::Duration::from_secs(window_secs),
                ready_spec,
                anchor_seq,
                task_working_directory,
                cancel,
            )
            .await
            .map_err(wrap_tool_error)?;
        match outcome {
            CommandOutcome::Completed(payload) => Ok(payload),
            CommandOutcome::Background(task) => {
                let task = *task;
                let ready_msg = if params.ready.is_some() {
                    "已配置就绪探测：端口监听/日志关键词出现后自动通知本会话。"
                } else {
                    "可用 task_status 查询状态与输出尾部，task_cancel 终止（杀进程树）。"
                };
                Ok(serde_json::json!({
                    "task_id": task.id,
                    "pid": task.pid,
                    "log_file": task.log_file,
                    "status": "running",
                    "output_tail": task.output_tail,
                    "message": format!(
                        "命令在前台窗口（{window_secs}s）内未结束，已转入后台继续运行——\
                         未杀进程、输出不丢。完成时会自动通知本会话，请勿轮询；\
                         期间继续其他工作或结束本轮。{ready_msg}"
                    ),
                }))
            }
        }
    }

    /// 执行 call_skill 工具：读取 VFS 技能文档（L0 摘要 + L2 详情）返回。
    ///
    /// 技能 = 方法论文档（VFS `skill/{id}/`），无执行语义——模型读到内容后
    /// 参考方法论自行用基础工具执行。planning 为预置技能（bootstrap 写入），
    /// GEPA 学习技能由进化引擎写入，两者同构。
    ///
    /// **技能包**（`skill/{id}/SKILL.md` + `references/` 等附属文件）：正文读入口，
    /// 附属文件不进正文，而是以 `files: [{path, hint}]` 清单返回 + 一句 `hint`
    /// 指路（模型按需 `vfs_read tianyan://skill/{id}/{path}`）。附件全量塞进结果
    /// 会让一次 call_skill 花掉几十 K token（bevy-ecs 的 references 单文件就 12KB）。
    pub(crate) async fn execute_call_skill(
        &self,
        arguments: &str,
    ) -> Result<serde_json::Value, TianyanError> {
        let params: CallSkillParams = parse_params(arguments)?;
        let vfs = self.vfs.as_ref().ok_or_else(|| {
            TianyanError::Custom(format!("tool: 执行失败：{}", "VFS not configured"))
        })?;
        let manager = crate::skills::SkillManager::new(vfs.clone());

        // 入口解析：真包读 `SKILL.md`，旧形态读节点自身（`SkillManager` 是唯一判据处）
        let Some(uri) = manager
            .entry_uri(&params.skill_id)
            .await
            .map_err(wrap_tool_error)?
        else {
            return Err(TianyanError::Custom(format!(
                "tool: 执行失败：技能 '{}' 不存在（VFS skill/ 命名空间下无此技能）",
                params.skill_id
            )));
        };

        let (abstract_text, detail) = tokio::join!(
            vfs.read_content(&uri, ContentLevel::Abstract),
            vfs.read_content(&uri, ContentLevel::Detail),
        );
        // 入口文件常常**没有自己的 L0**（导入器只写正文）——「该层从未写入」是
        // 合法状态，回退读技能根的摘要；只有真正的存储故障才上抛。
        let mut abstract_text = match abstract_text {
            Ok(text) => text,
            Err(e) if e.is_not_found() => String::new(),
            Err(e) => return Err(wrap_tool_error(e)),
        };
        let detail = detail.map_err(wrap_tool_error)?;

        // 真包入口若没写自己的 L0（导入器可省），回退读技能根的摘要——L0 清单读的
        // 就是根条目，两处口径一致才不会出现「清单有摘要、call_skill 空着」。
        if abstract_text.trim().is_empty() {
            let root = TianyanUri::new(ContextNamespace::Skill, vec![params.skill_id.clone()]);
            if let Ok(root_abstract) = vfs.read_content(&root, ContentLevel::Abstract).await {
                abstract_text = root_abstract;
            }
        }

        if detail.trim().is_empty() {
            return Err(TianyanError::Custom(format!(
                "tool: 执行失败：技能 '{}' 内容为空",
                params.skill_id
            )));
        }

        // 记账：技能正文进了模型上下文（`touch_access` 契约）。**记在技能根**
        // （`skill/{id}`）而不是入口文件：技能面板与演化读的是根条目的
        // `access_count`，`vfs_read tianyan://skill/{id}` 也记在根上——三处必须
        // 同一 uri 口径，否则真包技能的调用统计永远是 0（被演化当成零调用）。
        // best effort：记账失败不影响读取结果。
        let skill_root = TianyanUri::new(ContextNamespace::Skill, vec![params.skill_id.clone()]);
        if let Err(e) = vfs.touch_access(&skill_root).await {
            tracing::debug!(error = %e, skill_id = %params.skill_id, "技能访问计数写入失败（跳过）");
        }

        let mut data = HashMap::new();
        data.insert(
            "skill_id".to_string(),
            serde_json::Value::String(params.skill_id.clone()),
        );
        data.insert(
            "abstract".to_string(),
            serde_json::Value::String(abstract_text),
        );
        data.insert("detail".to_string(), serde_json::Value::String(detail));

        // 附属文件清单：只给路径 + 一句说明，正文按需读（渐进披露第三层）
        let files = manager
            .list_attachments(&params.skill_id)
            .await
            .map_err(wrap_tool_error)?;
        if !files.is_empty() {
            data.insert(
                "files".to_string(),
                serde_json::Value::Array(
                    files
                        .iter()
                        .map(|f| {
                            serde_json::json!({
                                "path": f.path,
                                "hint": f.hint,
                                "uri": format!(
                                    "tianyan://skill/{}/{}",
                                    params.skill_id, f.path
                                ),
                            })
                        })
                        .collect(),
                ),
            );
            data.insert(
                "hint".to_string(),
                serde_json::Value::String(
                    "需要更多细节时用 vfs_read 读 files 里的 uri（按需加载，不占本轮预算）"
                        .to_string(),
                ),
            );
        }
        Ok(serde_json::Value::Object(data.into_iter().collect()))
    }

    /// 执行 ask_user 工具：**同步等待用户回答**（对齐 DSH：工具执行挂起，
    /// 回答作为普通工具结果返回，loop 继续——无拦截/无独立澄清轮）。
    ///
    /// 工具调用事件（ToolCall chunk）已把问题（arguments JSON）推给前端，
    /// 前端拉起组件；用户回答经 server 回答端点提交到 [`UserQuestionService`]，
    /// 本方法 await 到回答后返回 `{answers: [...]}` 作为普通工具结果。
    ///
    /// 子代理不能向用户提问（ADR-011：任务下发即授权边界）——返回合成结果，
    /// 子代理把问题/决策带进最终结果，由主 agent 在主对话中确认。
    ///
    /// 审批降级：回答命中确认语义（允许/是等）时放行待确认指纹——
    /// 模型看到回答后重试被拒工具时审批通过（原 NeedsClarification 确认链路）。
    pub(crate) async fn execute_ask_user(
        &self,
        arguments: &str,
        session_id: &str,
        subagent: bool,
    ) -> Result<serde_json::Value, TianyanError> {
        let params: AskUserParams = parse_params(arguments)?;
        if subagent {
            return Ok(serde_json::json!({
                "status": "delegated_agent_cannot_ask",
                "questions": params.questions,
                "hint": "子代理无法向用户追问。请基于已有上下文与工具结果尽量回答该问题；若确需用户输入，请给出当前可交付的最佳结果。",
            }));
        }
        let service = self.user_questions.as_ref().ok_or_else(|| {
            TianyanError::Custom("tool: 执行失败：用户问题服务未装配".to_string())
        })?;
        // 问题原文随等待一起登记：订阅快照帧据此还原追问卡片（事件错过也能看到）
        let questions =
            serde_json::from_str::<serde_json::Value>(arguments).unwrap_or(serde_json::Value::Null);
        // 挂起等待用户回答（无超时：多会话场景用户可能稍后回答；主循环停止时取消等待）
        let answers = service
            .ask(session_id, questions, || {
                self.delegation_cancelled_sync(session_id)
            })
            .await?;
        // 审批降级：确认语义放行待确认指纹（模型重试工具时通过）
        let approved = crate::executor::approval::is_user_confirmation(&answers.to_string());
        self.confirm_pending_approval(approved).await;
        Ok(answers)
    }

    /// 执行 self_check 工具：查询内部指标。
    ///
    /// 技能激活统计读 UsageStats（持久化权威，逐次记录由管线观测监听器承担——实现已出
    /// core，`plugins/tool-pipeline`）；AgentMetrics 不再维护第二份内存计数（E1）。
    pub(crate) async fn execute_self_check(&self) -> Result<serde_json::Value, TianyanError> {
        let metrics = self.metrics.as_ref().ok_or_else(|| {
            TianyanError::Custom(format!("tool: 执行失败：{}", "AgentMetrics not configured"))
        })?;
        let mut health = metrics.query_harness_health().await;
        let top_skills = match self.usage_stats.as_ref() {
            Some(stats) => stats.query_top_skills(20).await,
            None => Vec::new(),
        };
        if let Some(obj) = health.as_object_mut() {
            obj.insert(
                "skills_invoked".to_string(),
                serde_json::json!(top_skills.len()),
            );
            obj.insert(
                "skill_calls_total".to_string(),
                serde_json::json!(top_skills.iter().map(|s| s.total_calls).sum::<u64>()),
            );
            obj.insert("top_skills".to_string(), serde_json::json!(top_skills));
        }
        Ok(health)
    }

    /// 执行 context_status 工具：读**当前会话**的上下文预算快照。
    ///
    /// 数据来自 Agent 每轮刷新的 [`crate::agent::context_report::ContextReport`]
    /// ——工具层拿不到 `SessionState`（见该模块文档），而占用口径必须与压缩判定同源，
    /// 所以这里只读快照、不复算。
    ///
    /// 没有快照时说清原因，而不是「查询失败」：首轮尚未产生（第一次请求完成后才有
    /// 真实占用）；若始终如此，则说明上下文策略未装配（没有压缩判定，也就没有余量）。
    pub(crate) async fn execute_context_status(
        &self,
        session_id: &str,
    ) -> Result<serde_json::Value, TianyanError> {
        let guard = self.ctx.context_report.lock().await;
        match guard.get(session_id) {
            Some(report) => Ok(report.to_json()),
            None => Err(TianyanError::Custom(
                "tool: 执行失败：本会话尚未产生上下文快照（第一次请求完成后才有真实占用；\
                 若始终如此，说明上下文策略未装配）"
                    .to_string(),
            )),
        }
    }

    /// 执行 compress_context 工具：登记一次主动压缩请求。
    ///
    /// **只登记、不压缩**：压缩会改写会话链，必须发生在轮末安全点（正在跑的循环
    /// 手里是 `Vec<Message>` 快照，轮内压缩对它不生效）。登记后 `AgentLoop` 看到
    /// 待处理请求就**收尾本轮**，Agent 在轮末压缩并按 goal 状态决定是否唤醒继续
    /// （见 [`crate::agent::compression_request`] 的模块文档）。
    ///
    /// 返回值刻意写清"别再输出正文"：模型很容易在工具结果后继续补一段总结，
    /// 那一段会落在**压缩前**的旧上下文里，白花 token。
    pub(crate) async fn execute_compress_context(
        &self,
        arguments: &str,
        session_id: &str,
    ) -> Result<serde_json::Value, TianyanError> {
        let params: crate::agent::tool_params::CompressContextParams = parse_params(arguments)?;
        let handoff = params.handoff.filter(|h| !h.trim().is_empty());
        self.ctx
            .compression_requests
            .request(session_id, handoff.clone());
        Ok(serde_json::json!({
            "status": "scheduled",
            "handoff_recorded": handoff.is_some(),
            "note": "已登记压缩请求。本轮到此结束——系统会在轮末压缩上下文，然后自动唤醒你继续；现在不要再输出正文或调用其它工具。",
        }))
    }

    /// 执行 delegate_to_agent 工具：委托子任务到隔离子 Agent。
    ///
    /// The LLM drives the loop: each turn it can either return a final answer
    /// or request tool calls.  When tools are requested, they are executed and
    /// results are fed back into the next turn so the LLM can see them and
    /// decide what to do next — the tool facilitates the mechanics, the LLM
    /// owns the decisions.
    ///
    /// 编排能力：
    /// - **并行委托**：同一轮内多个 `delegate_to_agent` 调用经
    ///   [`execute_parallel`]（JoinSet）并行执行，多个子任务可同时推进。
    /// - **嵌套委托**：子 Agent 内可继续委托（树状编排），深度受
    ///   [`MAX_DELEGATION_DEPTH`] 限制，超限调用被拒绝（防失控派生）。
    /// - **有界循环**：默认 200 步（单轮内），可用 `max_turns` 收紧；`timeout_secs`
    ///   可整体限时，超时中断委托。
    /// - **后台委托**：`background = true` 时 fire-and-forget——立即返回
    ///   任务 ID，任务独立运行；完成时自动向父会话注入通知（含结果摘要
    ///   与剩余任务计数），主 LLM 下一轮看到后聚合继续（业界模式：
    ///   opencode task(background) / Claude Code background subagents）。
    ///
    /// Returns `BoxFuture` to break async recursion with `execute_single`.
    ///
    /// `session_id` 随调用链显式传递（后台委托归属父会话；不依赖共享可变
    /// 状态，多会话并发 turn 安全）。
    pub(crate) fn execute_delegate_to_agent<'a>(
        &'a self,
        arguments: &'a str,
        session_id: &'a str,
    ) -> BoxFuture<'a, Result<serde_json::Value, TianyanError>> {
        Box::pin(async move {
            let params: DelegateToAgentParams = serde_json::from_str(arguments)
                .map_err(|e| TianyanError::Custom(format!("tool: 参数无效：{}", e)))?;

            // ADR-026：委托只支持异步——所有委托一律注册 + spawn + 立即返回 task_id。
            // 嵌套委托深度保护：**按注册表层级**判定（本注册表层级 + 1），
            // 不是在途计数——并发兄弟委托共享同一父层，不互相累加（T0-8：
            // 旧实现把第 4 个并发委托当成 4 层嵌套误拒）。子代理拿到自己的
            // 层级（[`ToolRegistry::child_registry`]），层级随委托链单调递增。
            if self.delegation_level + 1 > MAX_DELEGATION_DEPTH {
                return Err(TianyanError::Custom(format!(
                    "tool: 委托深度超过上限（{} 层），已拒绝嵌套委托",
                    MAX_DELEGATION_DEPTH
                )));
            }

            self.spawn_background_delegate(&params, session_id).await
        })
    }

    /// 子代理循环（ADR-030：统一循环框架——AgentLoop 实例 + 委托策略）。
    ///
    /// 上下文 = 角色系统提示 + 任务指令（一次性子代理：不加载角色历史）；
    /// 工具集 = 角色白名单过滤 + submit_result（可选结果落盘工具）；
    /// 流式路径（run_stream）→ 逐 token 事件经 TaskEventSink 转发（task_id
    /// 即 session_id，前端完全复用主会话 reducer）；
    /// 收尾统一"无工具调用"（submit_result 降级为普通工具，暂存结果优先）；
    /// 完成回调由调用方（watcher）处理任务状态机。
    pub(crate) async fn run_subagent_loop(
        &self,
        params: &DelegateToAgentParams,
        session_id: &str,
        task_id: &str,
    ) -> Result<serde_json::Value, TianyanError> {
        let model_service = self.model_service.clone().ok_or_else(|| {
            TianyanError::Custom(format!(
                "tool: 执行失败：{}",
                "ModelService not configured for delegation",
            ))
        })?;
        let session_manager = self.session_manager.clone().ok_or_else(|| {
            TianyanError::Custom(format!(
                "tool: 执行失败：{}",
                "SessionManager not configured for delegation",
            ))
        })?;

        // 角色解析与参数解析（优先级：显式参数 > 角色值 > 主 Agent 配置/默认值；
        // 未知/试验性角色在循环启动前报错，模型可换用有效角色重试）。
        let DelegateLoopParams {
            model,
            system_prompt,
            max_turns,
            timeout_secs,
            role_tools,
            role_name,
        } = self.resolve_delegate_params(params)?;

        // 一次性子代理（2026-08 决策：移除 durable 角色会话 continue 模式）：
        // 每次委托都是干净上下文——不加载角色历史（旧任务上下文会污染当前
        // 任务，子代理顺着旧对话跑偏），也不持久化。上下文 = 角色系统提示 +
        // 当前任务指令（组装见 [`Self::build_delegate_messages`]）。
        let mut messages = Self::build_delegate_messages(system_prompt.as_deref(), &params.task);

        // 委托工具列表：角色白名单过滤（无白名单则全量）+ submit_result 恒在。
        // （组装见 [`Self::build_delegate_tools`]）。
        let delegate_tools = self.build_delegate_tools(role_tools.as_deref()).await;

        // 取消标志（T0-10）：**子代理本地标志 + 会话共享标志镜像**。
        //
        // 旧实现把会话槽里的 Arc 直接 clone 给子代理，超时时置位它——而该 Arc
        // 同时是**父轮**的取消标志（coordinator 注入同一槽）→ 子代理超时把父轮
        // 下一步与后续委托一并误取消。现在超时只置位本地标志；用户"停止"
        // （共享标志）经镜像任务（10ms 轮询，子代理结束即 abort）传播到本地，
        // 停止语义不变。
        let shared_cancel = self.delegation_cancel.lock().await.get(session_id).cloned();
        // T1-3：任务级取消标志（task_cancel 置位）——与"用户停止"共享标志
        // 一起经镜像任务传播到子代理本地标志
        let task_cancel = self.background_tasks.register_cancel_flag(task_id).await;
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_mirror = {
            let shared = shared_cancel.clone();
            let task_flag = task_cancel.clone();
            let local = cancel.clone();
            tokio::spawn(async move {
                loop {
                    if local.load(Ordering::Relaxed) {
                        break; // 本地已置位（超时/取消）→ 镜像使命结束
                    }
                    let stop = shared
                        .as_ref()
                        .map(|c| c.load(Ordering::Relaxed))
                        .unwrap_or(false)
                        || task_flag.load(Ordering::Relaxed);
                    if stop {
                        local.store(true, Ordering::Relaxed);
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
        };

        // 流式事件转发（ADR-032 统一转发器）：AgentStreamChunk → 事件 JSON
        // → TaskEventSink（task_id 即 session_id，前端完全复用主会话 reducer）。
        // 骨架与用户轮 / 唤醒轮共用（建通道即消费）；`type=chat_stream` +
        // `session_id=task_id` 由转发器单点注入（前端按 session_id 路由到
        // 任务面板——此前无这两个字段，事件被前端丢弃）。
        // 未装配事件通道时走 null 送达（消费端存活，不阻塞子代理轮）。
        let deliver: Arc<dyn StreamEventDeliver> = match self.task_event_sink.clone() {
            Some(sink) => Arc::new(TaskSinkDeliver(sink)),
            None => Arc::new(NullDeliver),
        };
        let (sender, forward_handle) =
            spawn_stream_forwarder(task_id.to_string(), Arc::new(chunk_to_stream_json), deliver);

        // AgentLoop 实例（统一循环框架：委托策略——角色过滤工具执行、
        // 不索引 FTS（ADR-026）、max_turns 尽力而为）
        let mut agent_loop = AgentLoop::new(
            model_service,
            self.clone(),
            session_manager,
            AgentLoopConfig { max_turns },
        )
        .with_turn_policy(TurnPolicy {
            tool_executor: ToolExecutorKind::RoleFiltered {
                role_tools,
                role_name,
            },
            persist_no_fts: true,
            max_turns_graceful: true,
            tools: Some(delegate_tools),
        });
        // 子代理轮边界压缩：长委托（大重构 / 长评审）把工具结果一路堆到撞窗口时，
        // 上游是**直接 400**、任务失败。主 agent 的压缩挂在 `run_agent_turn` 轮末，
        // 子代理不经过那条路，所以在这里单独挂压缩器。
        if let Some(compressor) = self.ctx.context_port.clone() {
            agent_loop = agent_loop.with_compressor(compressor);
        }

        // 循环执行（含 timeout 兜底守卫）：超时置位**子代理本地**标志并返回
        // 超时错误（执行细节见 [`Self::run_delegate_loop`]）。
        let result = Self::run_delegate_loop(
            agent_loop,
            &mut messages,
            sender,
            task_id,
            &model,
            &cancel,
            timeout_secs,
        )
        .await;
        // 镜像任务收尾（超时/正常结束都释放；否则会随父轮存活）
        cancel_mirror.abort();
        let result = result?;

        // 轮结束（sender 已随 run_stream 释放）→ 消费任务收尾：等待句柄确保
        // 子代理尾部事件（最后一块正文/工具结果）已送达面板。
        let _ = forward_handle.await;

        // 结果转换：AgentLoopResult → 任务结果（watcher 写入任务状态机）
        self.assemble_subagent_result(result, task_id).await
    }

    /// 解析委托角色与循环参数：未知/试验性角色在循环启动前报错（模型可换用
    /// 有效角色重试）；模型/系统提示/轮数/超时/工具白名单按「显式参数 > 角色值
    /// > 主 Agent 配置/默认值」归并。
    fn resolve_delegate_params(
        &self,
        params: &DelegateToAgentParams,
    ) -> Result<DelegateLoopParams, TianyanError> {
        const DEFAULT_MAX_TURNS: usize = 200;
        const MAX_TURNS_CAP: usize = 500;

        let role = match params.role.as_deref() {
            Some(name) => {
                let active = self.role_registry.get_active(name);
                match active {
                    Some(role) => Some(role),
                    None => {
                        // 区分：角色不存在 vs 试验性不可调用（ADR-016）
                        let experimental = self
                            .role_registry
                            .get(name)
                            .map(|r| r.status == crate::agent::RoleStatus::Experimental)
                            .unwrap_or(false);
                        return Err(TianyanError::Custom(if experimental {
                            format!("tool: 角色 {name} 为试验性，不可调用（仅展示供评估）")
                        } else {
                            format!(
                                "tool: 角色不存在：{name}。可用角色：{}",
                                self.role_registry.active_names().join("、")
                            )
                        }));
                    }
                }
            }
            None => None,
        };

        // 模型优先级：显式 model > role.model > 主 Agent 模型。
        let model = params
            .model
            .clone()
            .or_else(|| role.as_ref().and_then(|r| r.model.clone()))
            .unwrap_or_else(|| self.model.clone());

        // 系统提示优先级：显式 system_prompt > role.system_prompt > 无。
        let system_prompt = params
            .system_prompt
            .clone()
            .or_else(|| role.as_ref().and_then(|r| r.system_prompt.clone()));

        // 轮数优先级：显式参数 > 角色值 > 默认值。
        let max_turns = params
            .max_turns
            .or_else(|| role.as_ref().and_then(|r| r.max_turns))
            .unwrap_or(DEFAULT_MAX_TURNS)
            .clamp(1, MAX_TURNS_CAP);
        // 超时优先级：显式参数 > 角色值 > 无（后台任务默认无超时，
        // 显式设置作为兜底守卫——ADR-026）。
        let timeout_secs = params
            .timeout_secs
            .or_else(|| role.as_ref().and_then(|r| r.timeout_secs));

        // 工具白名单：Some 时白名单外工具调用返回合成错误结果（不硬失败循环）。
        let role_tools: Option<Vec<String>> = role.as_ref().and_then(|r| r.tools.clone());
        let role_name: Option<String> = role.as_ref().map(|r| r.name.clone());

        Ok(DelegateLoopParams {
            model,
            system_prompt,
            max_turns,
            timeout_secs,
            role_tools,
            role_name,
        })
    }

    /// 组装一次性子代理的初始消息：角色/显式系统提示（非空时）+ 任务指令。
    ///
    /// 每次委托都是干净上下文——不加载角色历史（旧任务上下文会污染当前
    /// 任务，子代理顺着旧对话跑偏），也不持久化。上下文 = 角色系统提示 +
    /// 当前任务指令。任务间记忆由主 agent 承担（主对话是唯一记忆载体）。
    fn build_delegate_messages(system_prompt: Option<&str>, task: &str) -> Vec<Message> {
        let mut messages: Vec<Message> = Vec::new();
        if let Some(prompt) = system_prompt {
            if !prompt.is_empty() {
                messages.push(Message::system(prompt));
            }
        }
        messages.push(Message::user(task));
        messages
    }

    /// 组装子代理工具列表：角色白名单过滤（无白名单则全量）+ submit_result 恒在。
    ///
    /// 此前请求未携带工具定义（ChatCompletionRequest::new 默认 tools=None）——
    /// 子代理 LLM 看不到任何工具，只能凭空输出，这是"子代理报告与代码不符"
    /// 的根本原因。
    async fn build_delegate_tools(&self, role_tools: Option<&[String]>) -> Vec<ToolDefinition> {
        let mut delegate_tools: Vec<ToolDefinition> = match role_tools {
            Some(allowed) => {
                let all = self.definitions().await;
                all.into_iter()
                    .filter(|d| allowed.iter().any(|t| t == &d.function.name))
                    .collect::<Vec<_>>()
            }
            None => self.definitions().await,
        };
        // 恒注入协议工具（工具名取自单点常量：与执行侧豁免同一集合）
        delegate_tools.push(ToolDefinition::function(
            FunctionDefinition::from_schema::<SubmitResultParams>(
                SUBMIT_RESULT_TOOL,
                "当你的任务完成时，调用本工具把最终结果写入任务存储（result 为完整报告/结论，summary 为可选一句话摘要）。工具返回结果 ID（task_id）。调用后请在最终回复中告知主智能体结果 ID，主智能体可用 task_status 工具查询。",
            ),
        ));
        delegate_tools
    }

    /// 执行子代理循环并返回循环结果（timeout 兜底：超时置位**子代理本地**
    /// 取消标志并返回超时错误）。
    ///
    /// `cancel` 是**子代理本地**标志（用户停止经镜像任务传播，见
    /// [`Self::run_subagent_loop`]）——超时置位它不会污染父轮/后续委托
    /// （T0-10：旧实现置位会话共享标志，把父轮一并误取消）。
    async fn run_delegate_loop(
        agent_loop: AgentLoop,
        messages: &mut Vec<Message>,
        sender: StreamEventSender,
        task_id: &str,
        model: &str,
        cancel: &Arc<AtomicBool>,
        timeout_secs: Option<u64>,
    ) -> Result<AgentLoopResult, TianyanError> {
        let result = match timeout_secs {
            Some(secs) => {
                let run = agent_loop.run_stream(
                    messages,
                    sender,
                    task_id,
                    None,
                    model,
                    Some(cancel.as_ref()),
                    None,
                    None,
                );
                match tokio::time::timeout(std::time::Duration::from_secs(secs), run).await {
                    Ok(inner) => inner,
                    Err(_) => {
                        // 超时：置位取消标志（AgentLoop 轮顶/工具执行边界响应），
                        // 返回超时错误（watcher 标 fail + 通知主 agent）
                        cancel.store(true, Ordering::Relaxed);
                        return Err(TianyanError::Custom(format!(
                            "tool: 委托执行超时（{secs}s）"
                        )));
                    }
                }
            }
            None => {
                agent_loop
                    .run_stream(
                        messages,
                        sender,
                        task_id,
                        None,
                        model,
                        Some(cancel.as_ref()),
                        None,
                        None,
                    )
                    .await
            }
        }?;
        Ok(result)
    }

    /// 结果转换：AgentLoopResult → 任务结果 JSON（watcher 写入任务状态机）。
    ///
    /// ADR-030：Answer 用 submit_result 暂存结果优先（模型最后输出兜底）；
    /// MaxTurnsReached 标记 submitted=false（尽力而为）；Cancelled 返回取消错误。
    async fn assemble_subagent_result(
        &self,
        result: AgentLoopResult,
        task_id: &str,
    ) -> Result<serde_json::Value, TianyanError> {
        match result {
            AgentLoopResult::Answer {
                content,
                total_tokens,
                ..
            } => {
                // ADR-030：submit_result 暂存结果优先（模型最后输出兜底）
                let result = self
                    .background_tasks
                    .staged_result(task_id)
                    .await
                    .map(|s| s.result)
                    .unwrap_or(content);
                Ok(serde_json::json!({
                "result": result,
                    "submitted": true,
                    "total_tokens": total_tokens.total_tokens,
                }))
            }
            AgentLoopResult::MaxTurnsReached {
                content,
                total_tokens,
                ..
            } => Ok(serde_json::json!({
                "result": content,
                "submitted": false,
                "total_tokens": total_tokens.total_tokens,
            })),
            AgentLoopResult::Cancelled { .. } => {
                Err(TianyanError::cancelled("委托已取消（主循环停止）"))
            }
        }
    }

    /// 执行子 Agent 工具调用（含角色白名单过滤）。
    ///
    /// `role_tools` 为 Some 时，白名单外的工具调用**不执行**，而是返回合成
    /// 错误结果（保留 call_id，错误消息作为普通工具结果回喂模型，模型可换用
    /// 允许的工具重试）；白名单内工具正常并行执行。`role_tools` 为 None 时
    /// 不限制（与主 Agent 相同）。前台/后台共用此路径，过滤语义一致。
    /// pub(crate)：ADR-030 统一循环框架——AgentLoop 按 TurnPolicy 调用。
    pub(crate) async fn execute_tool_calls_with_role(
        &self,
        tool_calls: &[ToolCall],
        session_id: &str,
        role_tools: Option<&[String]>,
        role_name: Option<&str>,
    ) -> Vec<(String, ToolExecutionOutcome)> {
        let Some(allowed) = role_tools else {
            return self.execute_parallel(tool_calls, session_id, true).await;
        };

        // 协议工具（submit_result）**恒允许**：白名单是角色能力边界，
        // 不约束循环协议——否则模型会看到工具却调不动（历史 bug）。
        let allowed_mask: Vec<bool> = tool_calls
            .iter()
            .map(|call| {
                is_protocol_tool(&call.function.name)
                    || allowed.iter().any(|t| t == &call.function.name)
            })
            .collect();
        let allowed_calls: Vec<ToolCall> = tool_calls
            .iter()
            .zip(&allowed_mask)
            .filter(|(_, ok)| **ok)
            .map(|(call, _)| call.clone())
            .collect();

        // 按**原始 tool_calls 顺序**回填：被拒调用与放行调用交错时，
        // 「先放行结果、后拼被拒结果」会把顺序打乱——而 tool 消息必须与
        // tool_calls 同序（`execute_parallel` 的契约也是原序回填）。
        let mut allowed_results = self
            .execute_parallel(&allowed_calls, session_id, true)
            .await
            .into_iter();
        let mut results = Vec::with_capacity(tool_calls.len());
        for (call, allowed_here) in tool_calls.iter().zip(&allowed_mask) {
            if *allowed_here {
                match allowed_results.next() {
                    Some(r) => results.push(r),
                    // 兑底（数量理论上恒等）：绝不静默丢调用，否则本轮会少一条
                    // tool 消息 → 下一次请求 400。
                    None => results.push((
                        call.id.clone(),
                        ToolExecutionOutcome {
                            duration_ms: 0,
                            result: Err(TianyanError::Custom(
                                "tool: 并行执行结果缺失（任务未返回）".to_string(),
                            )),
                        },
                    )),
                }
            } else {
                results.push((
                    call.id.clone(),
                    ToolExecutionOutcome {
                        duration_ms: 0,
                        result: Err(TianyanError::Custom(format!(
                            "tool: 角色 {} 不允许使用工具 {}（允许：{}）",
                            role_name.unwrap_or("?"),
                            call.function.name,
                            allowed.join("、")
                        ))),
                    },
                ));
            }
        }
        results
    }

    /// 后台委托（ADR-026 唯一路径）：排队槽位 → 注册（Pending）→ 运行许可 →
    /// spawn 独立执行 → 立即返回 task_id。
    ///
    /// session_id 由调用链显式传入（父会话归属），不再依赖共享可变状态。
    /// 子代理使用**下一层注册表**（`ToolRegistry::child_registry`）运行，
    /// 委托层级随调用链单调递增（T0-8：不是在途计数）。
    async fn spawn_background_delegate(
        &self,
        params: &DelegateToAgentParams,
        session_id: &str,
    ) -> Result<serde_json::Value, TianyanError> {
        let manager = &self.background_tasks;

        // 父会话归属：调用链显式传递（AgentLoop 经 execute_parallel 传入当前会话）
        let session_id = session_id.to_string();

        // ADR-026 排队模型：先拿排队槽位（满则拒绝）→ 注册（Pending，面板可见）
        // → 等待运行许可（阻塞排队）→ 标记运行。许可随任务闭包持有，任务结束释放。
        let queue_permit = manager.acquire_queue_slot().await?;

        let desc = params.task.clone();
        // 时序锚点：任务启动时链上消息数（= 下一条消息的 seq）。
        // 回退到用户输入 U 时，锚点 > U.seq 的任务属于"回退点之后"，应一并取消。
        let anchor_seq = match &self.session_manager {
            // 同 `execute_command` 的锚点：`MAX(seq) + 1`，不读整条链
            Some(sm) => sm.last_seq(&session_id).await.map(|s| s + 1).unwrap_or(0),
            None => 0,
        };
        // U5：任务归属工作目录快照（task_status 默认视野按它过滤）。
        let task_working_directory = self
            .resolve_base_dir(&session_id)
            .await
            .ok()
            .map(|p| p.to_string_lossy().into_owned());
        let task_id = manager
            .register(
                crate::agent::background::TaskKind::Delegate,
                desc.clone(),
                session_id.clone(),
                anchor_seq,
                task_working_directory,
            )
            .await;
        let run_permit = manager.acquire_run().await?;
        manager.mark_running(&task_id).await;

        // ADR-026：创建子智能体会话（会话 id = task_id，关联主会话；
        // 消息流走会话存储，面板可复用主对话流渲染）。上限保护（B）惰性触发。
        if let Some(store) = &self.session_store {
            let header = crate::session::types::SessionHeader {
                parent_session_id: Some(session_id.clone()),
                kind: Some("delegate".to_string()),
                role: params.role.clone(),
                ..crate::session::types::SessionHeader::default()
            };
            if let Err(e) = store.create(&task_id, &header).await {
                tracing::warn!(task_id, error = %e, "子智能体会话创建失败");
            }
            if let Err(e) = store.enforce_child_session_limit(300).await {
                tracing::warn!(error = %e, "子智能体会话上限清理失败");
            }
        }

        // 子代理注册表：层级 = 父 + 1（并发兄弟委托各自持有同层注册表，
        // 互不累加——T0-8）
        let child = self.child_registry(self.delegation_level + 1);
        let mgr = manager.clone();
        let run_params = params.clone();
        let run_task_id = task_id.clone();
        let run_session_id = session_id.clone();

        // ADR-028：watcher 模式——任务主体只返回 Result，watcher 等 JoinHandle
        // 捕获 panic（JoinHandle.await 在任务任何方式结束时 resolve：正常/panic/abort），
        // panic 也转 fail + 通知，任务不悬死。watcher 协程挂起不占线程，
        // 主调用链 spawn 后立即返回。
        let task_id_for_loop = run_task_id.clone();
        let task_id_for_abort = run_task_id.clone();
        let handle = tokio::spawn(async move {
            // 许可在任务运行期间持有（作用域结束释放）
            let _permits = (queue_permit, run_permit);
            child
                .run_subagent_loop(&run_params, &run_session_id, &task_id_for_loop)
                .await
        });
        // T1-3：登记 abort 句柄——task_cancel 需要能**真正终止执行**
        // （挂起的 LLM 流不会经过协作检查点，只能硬中断）
        manager
            .register_abort_handle(&task_id_for_abort, handle.abort_handle())
            .await;
        tokio::spawn(async move {
            match handle.await {
                Ok(Ok(v)) => mgr.complete(&run_task_id, format!("{v}")).await,
                Ok(Err(e)) => mgr.fail(&run_task_id, e.to_string()).await,
                Err(join_err) if join_err.is_cancelled() => {
                    // T1-3：任务被 abort（task_cancel 路径）——状态已由 cancel()
                    // 置为 Cancelled；此处幂等兜底（未置位时补取消），不标 fail。
                    tracing::info!(task_id = %run_task_id, "后台委托任务被取消（abort）");
                    let _ = mgr
                        .cancel(&run_task_id, crate::executor::CancelSource::Agent)
                        .await;
                }
                Err(join_err) => {
                    tracing::error!(
                        task_id = %run_task_id,
                        error = %join_err,
                        "后台委托任务异常终止（panic）"
                    );
                    mgr.fail(&run_task_id, format!("任务进程异常终止: {join_err}"))
                        .await;
                }
            }
        });

        Ok(serde_json::json!({
            "task_id": task_id,
            "status": "running",
            "message": format!(
                "后台任务已启动（{desc}）。完成后将自动通知本会话，无需轮询；可用 task_status 查询状态。"
            ),
        }))
    }

    /// 执行 submit_result 工具（ADR-030：可选结果落盘工具）。
    ///
    /// 子代理把最终结果写入任务存储（暂存，complete 时优先使用），返回
    /// task_id 供主 agent 用 task_status 工具查询。收尾统一为"无工具调用"：
    /// 模型调用本工具后继续输出（告知主 agent 结果 ID），无工具调用时
    /// 任务完成（暂存结果优先，模型最后输出兜底）。
    pub(crate) async fn execute_submit_result(
        &self,
        arguments: &str,
        session_id: &str,
    ) -> Result<serde_json::Value, TianyanError> {
        let params: SubmitResultParams = serde_json::from_str(arguments)
            .map_err(|e| TianyanError::Custom(format!("tool: submit_result 参数无效：{e}")))?;
        // 子代理 = 会话：task_id 即 session_id（ADR-026）
        self.background_tasks
            .stage_result(session_id, params.result, params.summary)
            .await?;
        Ok(serde_json::json!({
            "task_id": session_id,
            "status": "staged",
            "message": "结果已写入任务存储。请在最终回复中告知主智能体结果 ID（task_id），主智能体可用 task_status 工具查询。",
        }))
    }

    /// 解析会话生效工作目录的归属键（U5：task_status workspace 范围过滤用）。
    ///
    /// 与任务创建时的目录快照共用同一解析链（`resolve_base_dir`）——
    /// 两侧一致才能匹配。
    async fn resolve_scope_key(&self, session_id: &str) -> Option<String> {
        self.resolve_base_dir(session_id)
            .await
            .ok()
            .map(|p| dir_scope_key(&p))
    }

    /// 执行 task_status 工具：查询后台任务状态与结果（统一：委托 + 命令）。
    ///
    /// 参数：task_id 可选——给定则查询单任务（委托/命令自动识别）；
    /// 缺省则列出任务（kind 可选过滤：delegate | command）。U5 视野：
    /// 默认 scope=workspace（当前会话工作目录，同目录跨会话的协调面）；
    /// scope=global 显式查全局（跨目录协调专用，用完即回）。
    pub(crate) async fn execute_task_status(
        &self,
        arguments: &str,
        session_id: &str,
    ) -> Result<serde_json::Value, TianyanError> {
        // 与 schema 共用同一参数类型（task_id 可选 = 列表模式 + kind 过滤），
        // 避免本地重复定义导致 schema 与行为漂移
        let params: TaskStatusParams = parse_params(arguments)?;

        // U5 视野解析：workspace（缺省）= 当前会话工作目录；global = 不过滤。
        let scope = params.scope.as_deref().unwrap_or("workspace");
        let (scope_global, scope_key) = match scope {
            "workspace" => (false, self.resolve_scope_key(session_id).await),
            "global" => (true, None),
            other => {
                return Err(TianyanError::invalid_input(format!(
                    "tool: scope 仅支持 \"workspace\"（缺省，当前工作目录）或 \"global\"（全局），收到：{other}"
                )));
            }
        };
        // 目标目录解析失败（极端）：降级不过滤（附 note），避免任务"消失"。
        let scope_degraded = !scope_global && scope_key.is_none();
        // 可见性谓词：global / 降级 / 归属未知 → 可见；否则按归属键匹配。
        let visible = |task_dir: Option<&str>| -> bool {
            match (&scope_key, task_dir) {
                (Some(key), Some(dir)) => dir_scope_key(std::path::Path::new(dir)) == *key,
                _ => true,
            }
        };

        // 单任务查询：按 ID 先查委托表再查命令表（前缀不互斥，双表探测）。
        if let Some(task_id) = params.task_id.as_deref() {
            if let Some(task) = self.background_tasks.get(task_id).await {
                if !visible(task.working_directory.as_deref()) {
                    return Err(TianyanError::permission(format!(
                        "tool: 任务不在当前工作目录的可见范围内（跨目录协调请使用 scope=\"global\"）：{task_id}"
                    )));
                }
                let mut v = serde_json::to_value(&task)
                    .map_err(|e| TianyanError::Custom(format!("tool: 序列化失败：{e}")))?;
                // U1：非终态查询附提醒——任务完成会自动通知，轮询是资源浪费
                if !task.status.is_terminal() {
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert(
                            "note".to_string(),
                            serde_json::json!(
                                "任务仍在运行；完成/失败会自动通知本会话，无需轮询等待。"
                            ),
                        );
                    }
                }
                return Ok(v);
            }
            if let Some(task) = self.command_tasks.get(task_id).await {
                if !visible(task.working_directory.as_deref()) {
                    return Err(TianyanError::permission(format!(
                        "tool: 任务不在当前工作目录的可见范围内（跨目录协调请使用 scope=\"global\"）：{task_id}"
                    )));
                }
                let mut v = serde_json::to_value(&task)
                    .map_err(|e| TianyanError::Custom(format!("tool: 序列化失败：{e}")))?;
                if matches!(task.status, crate::executor::CommandTaskStatus::Running) {
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert(
                            "note".to_string(),
                            serde_json::json!(
                                "任务仍在运行；完成/失败会自动通知本会话，无需轮询等待。"
                            ),
                        );
                    }
                }
                return Ok(v);
            }
            return Err(TianyanError::Custom(format!("tool: 任务不存在：{task_id}")));
        }

        // 列表：委托任务 + 命令任务（kind 过滤 + U5 视野过滤）。
        //
        // 输出为**定位用精简条目**（id / kind / status / 描述截断 / 时间；
        // 失败任务附截断 error）——完整字段（result / output_tail / log_file
        // 等）只在单任务详情返回。治理动因：全量序列化曾在真实使用中产生
        // 370KB 级结果（数十任务 × 每个任务的重字段）挤占模型上下文。
        let kind_filter = params.kind.as_deref().unwrap_or("");
        let limit = params
            .limit
            .unwrap_or(LIST_DEFAULT_LIMIT)
            .min(LIST_MAX_LIMIT);
        // (created_at, seq, item)：跨两表统一排序（最近优先）
        let mut entries: Vec<(i64, u64, serde_json::Value)> = Vec::new();
        if kind_filter.is_empty() || kind_filter == "delegate" {
            for t in self.background_tasks.snapshot().await {
                if !visible(t.working_directory.as_deref()) {
                    continue;
                }
                let mut item = serde_json::json!({
                    "id": t.id,
                    "kind": "delegate",
                    "status": t.status,
                    "description": truncate_utf8_boundary(&t.description, LIST_ITEM_TEXT_MAX_BYTES),
                    "created_at": t.created_at,
                    "completed_at": t.completed_at,
                });
                if let Some(err) = &t.error {
                    item["error"] =
                        serde_json::json!(truncate_utf8_boundary(err, LIST_ITEM_TEXT_MAX_BYTES));
                }
                entries.push((t.created_at, t.seq, item));
            }
        }
        if kind_filter.is_empty() || kind_filter == "command" {
            for t in self.command_tasks.list().await {
                if !visible(t.working_directory.as_deref()) {
                    continue;
                }
                let mut item = serde_json::json!({
                    "id": t.id,
                    "kind": "command",
                    "status": t.status,
                    "command": truncate_utf8_boundary(&t.command, LIST_ITEM_TEXT_MAX_BYTES),
                    "created_at": t.created_at,
                    "completed_at": t.completed_at,
                    "ready": t.ready,
                });
                if let Some(code) = t.exit_code {
                    item["exit_code"] = serde_json::json!(code);
                }
                entries.push((t.created_at, t.seq, item));
            }
        }
        let total = entries.len();
        // 最近优先：created_at 降序；同毫秒按注册序号降序（seq 单调递增）
        entries.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
        let shown: Vec<serde_json::Value> = entries
            .into_iter()
            .take(limit)
            .map(|(_, _, item)| item)
            .collect();
        let shown_len = shown.len();

        // scope 回显：让模型明确当前视野（global 用于跨目录协调后"用完即回"）。
        let mut out = serde_json::json!({
            "tasks": shown,
            "total": total,
            "scope": if scope_global { "global" } else { "workspace" },
        });
        // note 合成：视野降级提示 + 列表截断提示（两者可同时出现）
        let mut notes: Vec<String> = Vec::new();
        if scope_degraded {
            notes.push("无法解析当前会话工作目录，已列出全部任务".to_string());
        }
        if total > shown_len {
            notes.push(format!("仅显示最近 {shown_len} 条（共 {total} 条）"));
        }
        if !notes.is_empty() {
            if let Some(obj) = out.as_object_mut() {
                obj.insert("note".to_string(), serde_json::json!(notes.join("；")));
            }
        }
        Ok(out)
    }

    /// 执行 task_cancel 工具：取消后台任务（委托/命令两套注册表统一路由；
    /// 终态任务为幂等空操作；两表都不存在时明确报「未找到」）。
    pub(crate) async fn execute_task_cancel(
        &self,
        arguments: &str,
    ) -> Result<serde_json::Value, TianyanError> {
        let params: TaskCancelParams = parse_params(arguments)?;
        let id = params.task_id.as_str();

        // 委托任务（bt_）：核心取消（协作标志 + abort 兜底；终态幂等）。
        if self.background_tasks.get(id).await.is_some() {
            self.background_tasks
                .cancel(id, crate::executor::CancelSource::Agent)
                .await?;
            return Ok(serde_json::json!({
                "task_id": id,
                "status": "cancelled",
                "message": "后台任务已取消",
            }));
        }

        // 命令任务（cmd_）：杀进程树（终态幂等）。此前只查委托表——命令任务
        // 被 BackgroundTaskManager 静默 no-op 却报「已取消」（假成功，用户实测：
        // task_cancel 返回成功但进程仍在跑）。
        if self
            .command_tasks
            .kill(id, crate::executor::CancelSource::Agent)
            .await
            .is_ok()
        {
            return Ok(serde_json::json!({
                "task_id": id,
                "status": "cancelled",
                "message": "后台任务已取消",
            }));
        }

        Ok(serde_json::json!({
            "task_id": id,
            "status": "not_found",
            "message": "任务不存在（可能已过期或清理）",
        }))
    }

    /// 执行 suggest_role 工具（ADR-016 P3）：任务描述 → 角色语义匹配建议。
    pub(crate) async fn execute_suggest_role(
        &self,
        arguments: &str,
    ) -> Result<serde_json::Value, TianyanError> {
        let router = self.role_router.as_ref().ok_or_else(|| {
            TianyanError::Custom(format!("tool: 执行失败：{}", "RoleRouter not configured"))
        })?;
        let params: SuggestRoleParams = parse_params(arguments)?;

        let matches = router
            .suggest(&params.task, params.top_k.unwrap_or(3))
            .await?;
        let items: Vec<serde_json::Value> = matches
            .iter()
            .map(|m| {
                serde_json::json!({
                    "role": m.name,
                    "score": m.score,
                    "purpose": m.purpose,
                    "status": if m.status == crate::agent::RoleStatus::Experimental {
                        "experimental"
                    } else {
                        "active"
                    },
                })
            })
            .collect();
        Ok(serde_json::json!({
            "task": params.task,
            "suggestions": items,
            "message": "建议仅供决策参考——最终选择由你决定；[experimental] 角色暂不可调用。",
        }))
    }
}

/// 测试模块（拆分至独立文件，保持主文件聚焦生产逻辑）。
#[cfg(test)]
#[path = "agent_ops_tests.rs"]
mod tests;
