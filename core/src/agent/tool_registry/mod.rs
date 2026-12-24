use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::Mutex;

use crate::agent::tool_params::VfsReadParams;
use crate::agent::RoleRegistry;
use crate::common::error::TianyanError;
use crate::common::types::{ContextNamespace, TianyanUri};
use crate::executor::approval::ApprovalGate;
use crate::executor::SecurityPolicy;
use crate::knowledge::KnowledgeIngestor;
use crate::model::types::{ToolCall, ToolDefinition, ToolPresentation};
use crate::model::ChatService;
use crate::observability::execution_log::ExecutionLog;
use crate::observability::trace::TraceCollector;
use crate::observability::usage_stats::UsageStats;
use crate::observability::AgentMetrics;
use crate::session::search::SessionRecall;

use crate::vfs::VirtualFileSystem;

mod agent_ops;
/// 内置工具元数据单一事实源（H-C1：schema/展示意图/短路清单）。
mod builtin_tools;
/// 演化数据查询工具执行器（ADR-017 GEPA 数据层：execution_stats 等）。
mod evolution_ops;
/// 工具执行器实现（按工具域拆分，14 个 `execute_*` 方法）。
mod file_ops;
mod knowledge_ops;
/// 记忆类工具执行器（`remember`：对话内即时记忆写入，ADR-062）。
mod memory_ops;
/// 工具执行管线：pre-execute 监听器 / 单调守卫 / post-execute 监听器（A1/A4）。
mod pipeline;

pub use builtin_tools::builtin_tool_names;
pub use pipeline::{
    ToolGuard, ToolPipelineFactory, ToolPipelineWiring, ToolPostExecuteListener,
    ToolPreExecuteListener,
};

use builtin_tools::BUILTIN_TOOLS;

/// 将 VFS 层级内容读取结果转换为 JSON 字段值。
///
/// - 内容存在 → 原文
/// - 该层级无内容（not_found，正常状态）→ 空字符串
/// - 真实读取错误 → 带 `<读取失败: ...>` 标记的错误文本，
///   让 LLM 能区分"无内容"与"存储故障"，而不是静默吞掉错误
fn vfs_content_field(result: crate::common::error::Result<String>) -> String {
    match result {
        Ok(content) => content,
        Err(e) if e.is_not_found() => String::new(),
        Err(e) => format!("<读取失败: {}>", e),
    }
}

/// 解析工具参数（JSON → 类型化参数）。
///
/// 所有工具的参数解析共用同一错误包装（"tool: 参数无效"），
/// 提取为单点避免多份重复样板。
///
/// **公开面**（ADR-049 期 1）：工具插件 crate 与内置工具共用同一套错误口径，
/// 插件不得自造参数错误消息（否则前端按错误分类渲染时会分裂）。
pub fn parse_params<T: serde::de::DeserializeOwned>(arguments: &str) -> Result<T, TianyanError> {
    serde_json::from_str(arguments)
        .map_err(|e| TianyanError::Custom(format!("tool: 参数无效：{}", e)))
}

/// 包装工具执行错误，保留底层错误的语义分类（ADR-014）。
///
/// 底层（executor/edit/patch 等）已用 `not_found` / `conflict` / `invalid_input` /
/// `permission` / `timeout` 构造器分类的错误，经此包装后谓词（`is_not_found` 等）
/// 依然可命中——否则 `Custom("tool: 执行失败：...")` 前缀会掩盖分类，
/// server 层只能映射为 500 而非 404/409。未分类错误保持原消息不变。
pub fn wrap_tool_error(e: TianyanError) -> TianyanError {
    let detail = format!("tool: 执行失败：{e}");
    if e.is_not_found() {
        TianyanError::not_found(detail)
    } else if e.is_conflict() {
        TianyanError::conflict(detail)
    } else if e.is_invalid_input() {
        TianyanError::invalid_input(detail)
    } else if e.is_permission() {
        TianyanError::permission(detail)
    } else if e.is_timeout() {
        TianyanError::timeout(detail)
    } else {
        TianyanError::Custom(detail)
    }
}

/// 将安全策略检查错误包装为统一的安全违规工具错误。
pub fn safety_violation<T, E: std::fmt::Display>(result: Result<T, E>) -> Result<T, TianyanError> {
    result.map_err(|e| TianyanError::Custom(format!("tool: 安全违规：{}", e)))
}

/// 工具参数摘要的截断上限（G6 trace 观测数据体积控制）。
///
/// 截断实现取 `common::truncate::truncate_utf8_boundary`（全库截断单点），
/// 本模块不再自带复制实现。
///
/// **公开面**（ADR-049 期 3-T5）：观测监听器的实现已迁至 `plugins/tool-pipeline`，
/// 它按同一上限截断参数摘要。上限是内核与插件**共用的观测体积预算**（S/B 级边界），
/// 复制一份进插件会让两侧口径同时漂移。
pub const TRACE_PARAMS_MAX_BYTES: usize = 200;

/// 单个工具调用的执行结果（含耗时元数据）。
///
/// 耗时是消息级计时的输入源：主循环据此构造 `Part::ToolResult.time`
/// 与 SSE tool_result 事件，前端在工具卡片上显示耗时/成败。
#[derive(Debug)]
pub struct ToolExecutionOutcome {
    /// 执行耗时（毫秒）。
    pub duration_ms: i64,
    /// 执行结果（成功为 JSON 值；失败为结构化错误）。
    pub result: Result<serde_json::Value, TianyanError>,
}

impl ToolExecutionOutcome {
    /// 是否执行成功。
    pub fn is_ok(&self) -> bool {
        self.result.is_ok()
    }

    /// 失败原因（成功时为 None）。
    pub fn error(&self) -> Option<String> {
        self.result.as_ref().err().map(|e| e.to_string())
    }

    /// 借用内部结果（镜像 `Result::as_ref`，消费方无需触碰字段）。
    pub fn as_ref(&self) -> Result<&serde_json::Value, &TianyanError> {
        self.result.as_ref()
    }

    /// 是否失败。
    pub fn is_err(&self) -> bool {
        self.result.is_err()
    }
}

/// 动态工具执行器：供外部桥接（如 MCP 工具桥接）扩展工具注册表。
///
/// 注册的动态工具与内置工具享有同等地位：定义进入 LLM 可见的
/// tool definitions，执行走 `execute_single` 的统一路径（含统计与失败学习）。
#[async_trait]
pub trait DynamicToolExecutor: Send + Sync {
    /// 工具名称（须与 [`Self::definition`] 中的 name 一致）。
    fn tool_name(&self) -> String;

    /// 工具定义（OpenAI function calling schema）。
    fn definition(&self) -> ToolDefinition;

    /// 工具 UI 展示意图（A2；只服务前端渲染，不进 LLM schema）。
    ///
    /// 默认 `Generic`：插件可按需覆盖（如文件系统浏览工具返回 `Search`），
    /// 否则动态工具一律退化为通用卡片样式（与内置工具不一致）。
    fn presentation(&self) -> ToolPresentation {
        ToolPresentation::Generic
    }

    /// 执行工具调用。
    ///
    /// `session_id` 随调用链显式传入（归属会话；会话绑定的动态工具如
    /// todo/goal 以此归属数据，与内置工具的 session_id 传递约定一致）。
    async fn execute(
        &self,
        session_id: &str,
        arguments: &str,
    ) -> crate::common::error::Result<serde_json::Value>;

    /// 带**执行作用域**的工具调用（`subagent` 标记影响审批语义）。
    ///
    /// ADR-011：子任务是主 agent 意图的执行器，审批**不交互**——未授权操作立即
    /// 拒绝并上报主 agent。需要审批门控的插件工具（write_file / apply_edit /
    /// apply_patch）必须覆盖本方法，否则子代理会拿到交互式审批（卡住等待用户）。
    ///
    /// 默认实现忽略作用域、委托 [`Self::execute`]——MCP 桥接等既有实现无需改动。
    async fn execute_with_scope(
        &self,
        session_id: &str,
        arguments: &str,
        subagent: bool,
    ) -> crate::common::error::Result<serde_json::Value> {
        let _ = subagent;
        self.execute(session_id, arguments).await
    }
}

/// 动态工具表：**有序**（注册顺序，新注册追加末尾）。
///
/// 顺序是提示词前缀的一部分，必须确定且稳定——`HashMap` 遍历顺序不确定
/// （随机种子），会让同一工具集每次请求产生不同字节序列、白白打掉前缀缓存，
/// 也会让"新增工具"改变已有工具的排布。按名去重（重名注册被跳过）。
///
/// **代次（generation）**：每次生效的注册分配一个单调代次，撤销时用它做身份校验。
/// 没有它就会出现「A 注册 → B 换代 → A 撤销时把 B 删掉」——撤销必须只作用于
/// 自己产生的那一代状态。
struct DynamicToolEntry {
    /// 工具名（与 `executor.tool_name()` 一致；表内唯一）。
    name: String,
    /// 当前生效的执行体。
    executor: Arc<dyn DynamicToolExecutor>,
    /// 分配时的代次（单调递增，跨注册共享一个计数器）。
    generation: u64,
}

/// 动态工具表本体：条目 + 代次计数器（同一把锁保护，判定与写入不跨临界区）。
#[derive(Default)]
struct DynamicToolTable {
    entries: Vec<DynamicToolEntry>,
    next_generation: u64,
}

impl DynamicToolTable {
    /// 分配下一个代次（从 1 起；0 保留给"未生效"，便于撤销时快速判否）。
    fn alloc_generation(&mut self) -> u64 {
        self.next_generation += 1;
        self.next_generation
    }
}

/// 一次动态工具注册的**结果形态**（决定撤销语义）。
enum RegistrationOutcome {
    /// 被拒绝（与内置工具重名）：未产生任何写入，撤销为 no-op。
    Rejected,
    /// 幂等跳过（同一 `Arc` 实例已注册）：未产生任何写入，撤销为 no-op。
    Unchanged,
    /// 已生效：携带**精确恢复**所需的前值。
    Applied {
        /// 被替换掉的执行体与其代次；`None` = 本次为**新增**（撤销即移除该条目）。
        previous: Option<(Arc<dyn DynamicToolExecutor>, u64)>,
        /// 注册前的展示意图；`None` = 注册前该名无展示意图（撤销即移除）。
        previous_card: Option<ToolPresentation>,
    },
}

/// 动态工具注册的**撤销句柄**（可逆效应的最小形态）。
///
/// 注册不再是"只增不减"的单向操作：每次生效的注册返回一个句柄，`undo()` 把该次
/// 注册造成的状态变化**精确回滚**（新增 → 移除；换代 → 恢复被替换的执行体与前代次）。
///
/// # 三条纪律
///
/// 1. **带身份撤销**：`undo()` 先校验代次。若该工具已被后续注册覆盖，撤销返回
///    `false` 且**不动**任何状态——绝不会把后来者误删。
/// 2. **位置不动**：换代是**原地替换**（保持注册顺序的 index）。工具顺序是提示词
///    前缀的一部分，改变排布会打掉前缀缓存、并引入无谓压缩。
/// 3. **丢弃即放弃撤销**：本类型 `#[must_use]`，显式 `let _ =` 表示"装配期一次性
///    注册、不打算单独回收"（MCP 工具移除走配置热重载的整体重建）。
#[must_use = "注册返回撤销句柄：丢弃即放弃撤销能力（工具换代后无法回收，只能重建整个 agent）"]
pub struct ToolRegistration {
    name: String,
    /// 本次注册分配的代次（`0` = 未生效，撤销直接判否）。
    generation: u64,
    outcome: RegistrationOutcome,
    table: Arc<Mutex<DynamicToolTable>>,
    presentations: Arc<std::sync::RwLock<HashMap<String, ToolPresentation>>>,
}

impl ToolRegistration {
    /// 被拒绝 / 幂等 / 未生效的句柄（撤销为 no-op）。
    fn inert(
        name: String,
        outcome: RegistrationOutcome,
        table: Arc<Mutex<DynamicToolTable>>,
        presentations: Arc<std::sync::RwLock<HashMap<String, ToolPresentation>>>,
    ) -> Self {
        Self {
            name,
            generation: 0,
            outcome,
            table,
            presentations,
        }
    }

    /// 本次注册的工具名。
    pub fn name(&self) -> &str {
        &self.name
    }

    /// 本次注册是否真的改变了注册表（新增 / 换代）——被拒与幂等均返回 `false`。
    pub fn is_applied(&self) -> bool {
        matches!(self.outcome, RegistrationOutcome::Applied { .. })
    }

    /// 撤销本次注册：把状态精确恢复到注册之前。
    ///
    /// # Returns
    /// `true` = 本次撤销生效（新增已移除 / 换代已恢复前值）；
    /// `false` = 无需或不允许撤销——被拒绝或幂等注册、已被后续注册覆盖
    /// （代次不匹配）、条目已不存在。调用方据此可安全地忽略返回值。
    pub async fn undo(self) -> bool {
        let RegistrationOutcome::Applied {
            previous,
            previous_card,
        } = self.outcome
        else {
            return false;
        };
        let mut table = self.table.lock().await;
        let Some(idx) = table.entries.iter().position(|e| e.name == self.name) else {
            return false;
        };
        // 身份校验：代次不匹配说明本次注册已被后续注册覆盖，撤销会误删后来者。
        if table.entries[idx].generation != self.generation {
            tracing::debug!(
                tool = %self.name,
                "动态工具撤销跳过：已被后续注册覆盖（代次不匹配）"
            );
            return false;
        }
        match previous {
            Some((executor, generation)) => {
                // 换代撤销：恢复被替换的执行体与它的代次（保持位置不变）。
                table.entries[idx].executor = executor;
                table.entries[idx].generation = generation;
            }
            None => {
                // 新增撤销：整条移除（后续条目自动前移，顺序仍为注册顺序）。
                table.entries.remove(idx);
            }
        }
        // 展示意图与工具表在同一临界区内成对回滚——绝不允许"表回了、卡片没回"。
        let mut cards = self
            .presentations
            .write()
            .unwrap_or_else(|e| e.into_inner());
        match previous_card {
            Some(card) => {
                cards.insert(self.name, card);
            }
            None => {
                cards.remove(&self.name);
            }
        }
        true
    }
}

/// 已迁至插件、但**渲染契约仍需稳定**的工具（工具名 → 展示意图）。
///
/// 前端按工具名渲染卡片，历史消息里仍存这些工具的调用记录。它们的 schema 与
/// 实现在 `plugins/tools-fs`（ADR-049 期 1），但服务层在**无 registry 实例**时
/// （历史消息转换）仍需给出正确展示意图，否则旧会话的卡片会退化为通用样式。
///
/// 这是**前端渲染约定**，与"工具实现在哪"无关；插件工具若要历史兼容，
/// 在此补一行（与插件内的 `presentation()` 保持一致）。
pub const MIGRATED_TOOL_PRESENTATIONS: &[(&str, ToolPresentation)] = &[
    ("read_file", ToolPresentation::Read),
    ("write_file", ToolPresentation::Write),
    ("apply_edit", ToolPresentation::Diff),
    ("apply_patch", ToolPresentation::Diff),
    ("glob", ToolPresentation::Search),
    ("list_dir", ToolPresentation::Search),
    ("symbol_outline", ToolPresentation::Code),
    ("repo_map", ToolPresentation::Code),
    ("grep", ToolPresentation::Search),
    ("web_search", ToolPresentation::Web),
    ("web_fetch", ToolPresentation::Web),
    // ADR-050：view_image（tools-fs 新工具）——历史消息里的卡片不能退化为通用样式
    ("view_image", ToolPresentation::Image),
];

/// 已知工具名全集（内置 + 已迁插件），供跨 crate 一致性门禁校验。
///
/// 消费方：server 侧 planning 技能提示词的工具清单校验——清单里的工具可以是
/// 内置工具，也可以是插件工具（core 侧无法枚举插件，只能靠"已迁"表）。
pub fn known_tool_names() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = BUILTIN_TOOLS.iter().map(|t| t.name).collect();
    names.extend(MIGRATED_TOOL_PRESENTATIONS.iter().map(|(n, _)| *n));
    names
}

/// 工具注册表，维护工具定义并并行执行 tool_calls。
#[derive(Clone)]
pub struct ToolRegistry {
    /// 工具执行上下文（ADR-049 期 0.5.3）：工具域依赖的**显式**载体。
    ///
    /// 注册表经 `Deref` 暴露它——既有调用点（`registry.security_policy` /
    /// `registry.resolve_tool_path(..)`）无需改动；期 1 拆 crate 时工具域方法
    /// 随 `ToolContext` 一起搬走，新家只依赖这个结构。
    pub(crate) ctx: crate::agent::tool_context::ToolContext,
    pub(crate) model_service: Option<Arc<dyn ChatService>>,
    /// 委托子 Agent 时使用的模型名称。
    pub(crate) model: String,
    pub(crate) metrics: Option<Arc<AgentMetrics>>,
    /// 使用统计追踪器（`self_check` 读技能统计；ADR-049 期 3-T5：注册表只留这份引用做
    /// **自身查询**，「逐次记录」是管线监听器的职责，未装配 = 不记录）。
    pub(crate) usage_stats: Option<Arc<UsageStats>>,
    /// 后台任务管理器（delegate_to_agent(background) / task_status / task_cancel）。
    pub(crate) background_tasks: Arc<crate::agent::background::BackgroundTaskManager>,
    /// 后台命令管理器（execute_command(background)；查询/终止经统一 task_status / task_cancel）。
    pub(crate) command_tasks: Arc<crate::executor::CommandManager>,
    /// 后台命令日志目录（with_command_logs_dir 存值；重建 CommandManager 时保留）。
    command_logs_dir: Option<PathBuf>,
    /// 委托结果落盘目录（U2：with_task_results_dir 存值；重建 BackgroundTaskManager 时保留）。
    task_results_dir: Option<PathBuf>,
    /// 后台命令并发上限（ADR-026：可配置；重建 CommandManager 时保留）。
    command_concurrency: usize,
    /// 子智能体消息流事件通道（ADR-026：面板实时流式；None 时静默）。
    pub(crate) task_event_sink: Option<Arc<dyn crate::agent::background::TaskEventSink>>,
    /// 角色向量路由器（ADR-016 P3：suggest_role 工具依赖；None 时工具不可用）。
    pub(crate) role_router: Option<Arc<crate::agent::role_router::RoleRouter>>,
    /// 会话工作集注册表（ADR-035：轮边界增量注入 / 消息落库收口依赖；
    /// None 时 Loop 退化为「无增量注入 + session_manager 直写」的旧路径）。
    pub(crate) working_sets: Option<Arc<crate::agent::working_set::WorkingSetRegistry>>,
    /// 工具执行管线：pre-execute 监听器（fail-closed，按注册顺序；A1）。
    pre_execute_listeners: Vec<Arc<dyn ToolPreExecuteListener>>,
    /// 工具执行管线：单调守卫（只允许拒绝；A4）。
    guards: Vec<Arc<dyn ToolGuard>>,
    /// 工具执行管线：post-execute 监听器（按注册顺序；顺序即语义，见 ADR-047）。
    /// 注册表**不预置**任何监听器（ADR-049 期 3-T5）：清单由 [`ToolPipelineFactory`] 给。
    post_execute_listeners: Vec<Arc<dyn ToolPostExecuteListener>>,
    /// 工具 UI 展示意图映射（A2；工具名 → card 类型，不进入 LLM schema）。
    ///
    /// `RwLock`（同步、只瞬时持锁）：内置工具在构造期写入，**动态工具注册时**
    /// 也要写入（`register_dynamic_tool` 是 `&self`）——否则插件工具只能退化为
    /// `Generic`。读写均在同步块内完成，不跨 await 持锁。
    presentations: Arc<std::sync::RwLock<HashMap<String, ToolPresentation>>>,
    definitions: Vec<ToolDefinition>,
    /// 外部注册的动态工具（如 MCP 工具桥接）。
    ///
    /// **有序容器**（[`DynamicToolTable`]）：注册顺序，新注册追加末尾。
    dynamic_tools: Arc<Mutex<DynamicToolTable>>,
    /// 本注册表所在的委托层级（delegate_to_agent 嵌套保护）：主循环为 0，
    /// 子代理注册表 = 父 + 1（见 [`Self::child_registry`]）。
    ///
    /// **不是"在途委托计数"**（T0-8）：计数语义把并发兄弟委托误判成嵌套
    /// 深度——同一父层第 4 个并发委托被误拒（本会话亲历）。
    pub(crate) delegation_level: usize,
    /// 子 Agent 角色注册表（delegate_to_agent role 参数解析；默认内置角色）。
    pub(crate) role_registry: Arc<RoleRegistry>,
    /// 主循环取消标志槽（按会话：coordinator 每请求注入/清理；
    /// 委托循环据此中断——同步委托期间用户点停止也能及时停）。
    delegation_cancel: Arc<Mutex<HashMap<String, Arc<std::sync::atomic::AtomicBool>>>>,
    /// 用户问题服务（ask_user 同步等待用户回答；None 时工具不可用）。
    pub(crate) user_questions: Option<Arc<crate::agent::user_questions::UserQuestionService>>,
}

/// `ToolRegistry` 经 `Deref` 暴露 [`ToolContext`]：注册表内部逻辑与既有调用点
/// （`registry.security_policy` / `registry.resolve_tool_path(..)` / `ensure_approved`）
/// 全部保持原写法，无需为迁移付出调用点改造成本。
impl std::ops::Deref for ToolRegistry {
    type Target = crate::agent::tool_context::ToolContext;

    fn deref(&self) -> &Self::Target {
        &self.ctx
    }
}

impl ToolRegistry {
    /// 工具执行上下文（**插件构造用**：装配层注册插件前取一份共享句柄）。
    ///
    /// 字段全是 `Arc` 或策略值，克隆廉价且与注册表共享同一批依赖
    /// （会话管理器 / VFS / 审批工作流等，不会二次实例化）。
    pub fn context(&self) -> &crate::agent::tool_context::ToolContext {
        &self.ctx
    }

    /// 刷新某会话的上下文状态快照（**Agent 每轮组装前调用**，工具只读）。
    ///
    /// 幂等、无副作用；`None` = 删除该会话的条目（会话切换 / 未装配上下文策略）。
    /// 按会话分条存（见 `ToolContext::context_report` 的注释），多会话并发互不覆盖。
    pub async fn set_context_report(
        &self,
        session_id: &str,
        report: Option<crate::agent::context_report::ContextReport>,
    ) {
        let mut guard = self.ctx.context_report.lock().await;
        match report {
            Some(r) => {
                guard.insert(session_id.to_string(), r);
            }
            None => {
                guard.remove(session_id);
            }
        }
    }

    /// 轮内**实时**占用（每步 LLM 返回后由 `AgentLoop` 写入）。
    ///
    /// `context_status` 据此给出「现在多少」——快照本身只在轮边界刷新，而占用几乎
    /// 全部增长在轮内。只更新一个标量：窗口 / 阈值 / 条数在轮内不变。
    ///
    /// 未装配上下文策略（没有该会话的快照）时静默忽略：那种情况下工具本来就会报
    /// 「未接入」，不该在这里造第二条数据源。
    pub async fn set_context_live_used(&self, session_id: &str, used: usize) {
        let mut guard = self.ctx.context_report.lock().await;
        if let Some(r) = guard.get_mut(session_id) {
            r.live_used_tokens = Some(used as u64);
        }
    }

    /// 读某会话的上下文快照（克隆一份；`None` = 没刷新过 / 未装配上下文策略）。
    ///
    /// 给 `AgentLoop` 在轮内取「两条提示线」（阈值 / 临界阈值）用——比例只在策略侧
    /// 定义一处，loop 不硬编码 0.6 / 0.8。
    pub async fn context_report(
        &self,
        session_id: &str,
    ) -> Option<crate::agent::context_report::ContextReport> {
        self.ctx
            .context_report
            .lock()
            .await
            .get(session_id)
            .cloned()
    }

    /// 注入上下文工程端口（**子代理压缩用**：`delegate_to_agent` 构造子代理
    /// `AgentLoop` 时挂上轮边界压缩器）。
    ///
    /// 必须在构造 `AgentLoop` **之前**调用（`AgentLoop` 持有 `ToolRegistry` 的
    /// 一份克隆，之后再改不会传导过去）。
    pub fn with_context_port(mut self, port: Arc<dyn crate::context::ContextPort>) -> Self {
        self.ctx.context_port = Some(port);
        self
    }
}

impl ToolRegistry {
    /// 创建新的注册表并注册内置工具。
    pub fn new(security_policy: SecurityPolicy) -> Self {
        let mut registry = Self {
            ctx: crate::agent::tool_context::ToolContext::new(security_policy),
            model_service: None,
            model: "default".to_string(),
            metrics: None,
            usage_stats: None,
            background_tasks: Arc::new(crate::agent::background::BackgroundTaskManager::new()),
            command_tasks: Arc::new(crate::executor::CommandManager::new(None)),
            command_logs_dir: None,
            task_results_dir: None,
            command_concurrency: crate::executor::command::DEFAULT_MAX_CONCURRENT_COMMANDS,
            task_event_sink: None,
            role_router: None,
            working_sets: None,
            pre_execute_listeners: Vec::new(),
            guards: Vec::new(),
            post_execute_listeners: Vec::new(),
            presentations: Arc::new(std::sync::RwLock::new(HashMap::new())),
            definitions: Vec::new(),
            dynamic_tools: Arc::new(Mutex::new(DynamicToolTable::default())),
            delegation_level: 0,
            role_registry: Arc::new(RoleRegistry::builtin()),
            delegation_cancel: Arc::new(Mutex::new(HashMap::new())),
            user_questions: None,
        };
        // ADR-049 期 3-T5：**注册表不再自带任何 post-execute 监听器**——观测与输出落盘的
        // 实现已迁至 `plugins/tool-pipeline`，由装配层经 [`ToolPipelineFactory`] 注入、
        // `AgentBuilder` 按工厂返回的**有序**清单注册（未装配 = 一个都不注册 + `warn!`）。
        registry.register_builtin_tools();
        registry
    }

    /// 设置知识导入器（knowledge_ingest 工具依赖）。
    pub fn with_knowledge_ingestor(mut self, ingestor: Arc<KnowledgeIngestor>) -> Self {
        self.ctx.knowledge_ingestor = Some(ingestor);
        self
    }

    /// 设置 VFS 引用（search_vfs 工具依赖）。
    pub fn with_vfs(mut self, vfs: Arc<dyn VirtualFileSystem>) -> Self {
        self.ctx.vfs = Some(vfs);
        self
    }

    /// 设置结构化存储（`remember` 工具的 `FactsRepo` / `MemoryWriter` 依赖，ADR-062）。
    ///
    /// 与 `with_background_task_db` 指向同一份 `Database` 单连接（同一装配点注入）。
    pub fn with_database(mut self, db: Arc<crate::db::Database>) -> Self {
        self.ctx.database = Some(db);
        self
    }

    /// 设置模型服务（delegate_to_agent 工具依赖）。
    pub fn with_model_service(mut self, svc: Arc<dyn ChatService>) -> Self {
        self.model_service = Some(svc);
        self
    }

    /// 设置会话管理器（execute_command 默认 cwd 解析）。
    pub fn with_session_manager(mut self, sm: Arc<dyn crate::session::SessionManager>) -> Self {
        self.ctx.session_manager = Some(sm);
        self
    }

    /// 设置会话权威存储（vfs_read 对 tianyan://session/{id} 的兼容读取）。
    pub fn with_session_store(mut self, store: Arc<crate::session::store::SessionStore>) -> Self {
        self.ctx.session_store = Some(store);
        self
    }

    /// 设置数据目录（ADR-050：`view_image` 冻结副本目录的根）。
    pub fn with_data_dir(mut self, dir: PathBuf) -> Self {
        self.ctx.data_dir = Some(dir);
        self
    }

    /// 设置全局默认工作目录（`[agent] working_directory`；与
    /// `Agent::default_working_directory` 同源）。
    ///
    /// 工具侧相对路径解析的兜底：会话未绑定或绑定目录失效时落到这里，
    /// **不再**落到进程 cwd（服务安装目录）。
    pub fn with_default_working_directory(mut self, dir: Option<PathBuf>) -> Self {
        self.ctx = self.ctx.with_default_working_directory(dir);
        self
    }

    /// 设置会话工作集注册表（ADR-035：轮边界增量注入 + 落库收口）。
    pub fn with_working_sets(
        mut self,
        registry: Arc<crate::agent::working_set::WorkingSetRegistry>,
    ) -> Self {
        self.working_sets = Some(registry);
        self
    }

    /// 设置用户问题服务（ask_user 同步等待用户回答；None 时工具不可用）。
    pub fn with_user_questions(
        mut self,
        service: Arc<crate::agent::user_questions::UserQuestionService>,
    ) -> Self {
        self.user_questions = Some(service);
        self
    }

    /// 派生**下一层**注册表（子代理用）：仅替换委托层级，其余字段
    /// （工具集/服务/信号量/事件通道）与父共享。
    ///
    /// 层级是注册表的**固有属性**，不是在途计数——每个子代理拿到自己的
    /// 层级（父 + 1），并发兄弟委托互不影响；嵌套判定用
    /// `agent_ops::MAX_DELEGATION_DEPTH`（T0-8）。
    pub(crate) fn child_registry(&self, level: usize) -> Self {
        let mut child = self.clone();
        child.delegation_level = level;
        child
    }

    /// 设置委托子 Agent 使用的模型名称。
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// 设置子 Agent 角色注册表（delegate_to_agent role 参数解析）。
    ///
    /// 缺省使用 [`RoleRegistry::builtin`]；配置装配层注入
    /// `[agent_roles]` 覆盖/扩展后的注册表。
    pub fn with_role_registry(mut self, registry: Arc<RoleRegistry>) -> Self {
        self.role_registry = registry;
        self
    }

    /// 设置角色向量路由器（suggest_role 工具依赖）。
    pub fn with_role_router(mut self, router: Arc<crate::agent::role_router::RoleRouter>) -> Self {
        self.role_router = Some(router);
        self
    }

    /// 设置后台命令日志目录（execute_command(background) 的日志文件落盘位置）。
    ///
    /// 缺省为 None（仅内存输出尾部缓冲，不落盘）。
    pub fn with_command_logs_dir(mut self, dir: PathBuf) -> Self {
        self.command_logs_dir = Some(dir.clone());
        self.command_tasks = Arc::new(
            crate::executor::CommandManager::new(Some(dir))
                .with_max_concurrent(self.command_concurrency),
        );
        self
    }

    /// 设置委托结果落盘目录（U2：完整结果写 `{dir}/{id}.md`，完成通知携带路径）。
    ///
    /// 缺省 None（不落盘，通知回退为短摘要）。
    pub fn with_task_results_dir(mut self, dir: PathBuf) -> Self {
        self.task_results_dir = Some(dir.clone());
        self.background_tasks = Arc::new((*self.background_tasks).clone().with_results_dir(dir));
        self
    }

    /// 设置并发配置（ADR-026）：委托运行上限/排队上限 + 终端命令上限。
    ///
    /// 委托为双信号量排队模型（运行 ≤ max_background，排队 ≤ max_queue，超出拒绝）；
    /// 终端命令保持排队模型，上限可配置。
    pub fn with_concurrency(
        mut self,
        max_background: usize,
        max_queue: usize,
        max_command: usize,
    ) -> Self {
        // 保留已设置的结果落盘目录（U2；与 command_logs_dir 同模式——
        // with_concurrency 为全新构造，需显式传递）
        let mut background = crate::agent::background::BackgroundTaskManager::with_concurrency(
            max_background,
            max_queue,
        );
        if let Some(dir) = &self.task_results_dir {
            background = background.with_results_dir(dir.clone());
        }
        self.background_tasks = Arc::new(background);
        self.command_concurrency = max_command.max(1);
        self.command_tasks = Arc::new(
            crate::executor::CommandManager::new(self.command_logs_dir.clone())
                .with_max_concurrent(self.command_concurrency),
        );
        self
    }

    /// 设置子智能体消息流事件通道（ADR-026：面板实时流式显示）。
    ///
    /// 同时接入后台任务管理器（ADR-028：状态转移事件 emit）与后台命令
    /// 管理器（经适配器：状态转移/输出增量 emit）。
    pub fn with_task_event_sink(
        mut self,
        sink: Arc<dyn crate::agent::background::TaskEventSink>,
    ) -> Self {
        self.task_event_sink = Some(sink.clone());
        self.background_tasks = Arc::new(
            (*self.background_tasks)
                .clone()
                .with_event_sink(sink.clone()),
        );
        self.command_tasks = Arc::new(
            (*self.command_tasks)
                .clone()
                .with_event_sink(Arc::new(CommandEventSinkAdapter(sink))),
        );
        self
    }

    /// 设置后台命令完成通知器（execute_command(background) 完成时注入父会话）。
    pub fn with_command_notifier(
        mut self,
        notifier: Arc<dyn crate::executor::CommandNotifier>,
    ) -> Self {
        self.command_tasks = Arc::new((*self.command_tasks).clone().with_notifier(notifier));
        self
    }

    /// 设置可观测性指标（self_check 工具依赖）。
    pub fn with_metrics(mut self, metrics: Arc<AgentMetrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// 设置审批门控（write_file / apply_edit / apply_patch / execute_command
    /// 危险操作门控，统一经 [`Self::ensure_approved`]）。
    ///
    /// 参数是契约对象：实现（`plugins/policy-approval`）由装配层构造后注入
    /// （ADR-049 期 3-T1）。
    pub fn with_approval_gate(mut self, gate: Arc<dyn ApprovalGate>) -> Self {
        self.ctx.approval_gate = Some(gate);
        self
    }

    /// 处理用户对审批追问的回答。
    ///
    /// - `approved` - 用户是否允许执行待确认操作
    /// - returns: 是否存在待确认的操作（便于调用方判断是否需要记录回答）
    pub async fn confirm_pending_approval(&self, approved: bool) -> bool {
        let fingerprints = {
            let mut pending = self.pending_approval_fingerprints.lock().await;
            std::mem::take(&mut *pending)
        };
        if fingerprints.is_empty() {
            return false;
        }
        if approved {
            if let Some(ref approval) = self.approval_gate {
                for fp in &fingerprints {
                    approval.record_user_confirmation_by_fingerprint(fp).await;
                }
            }
            tracing::info!(count = fingerprints.len(), "用户已确认执行待审批操作");
        } else {
            tracing::info!(count = fingerprints.len(), "用户拒绝执行待审批操作");
        }
        true
    }

    /// 获取审批门控（write_file / apply_edit / apply_patch / execute_command
    /// 危险操作门控）。
    pub fn approval_gate(&self) -> Option<Arc<dyn ApprovalGate>> {
        self.approval_gate.clone()
    }

    /// 设置使用统计追踪器（`self_check` 工具读技能统计用；ADR-049 期 3-T5）。
    ///
    /// 「逐次记录统计」是管线监听器的职责（实现已出 core）：同一份 `Arc` 也经
    /// [`ToolPipelineWiring::usage_stats`] 交给监听器，两处读同一个实例。
    pub fn with_usage_stats(mut self, stats: Arc<UsageStats>) -> Self {
        self.usage_stats = Some(stats);
        self
    }

    /// 设置执行记录日志（ADR-017 GEPA 数据层：execution_stats / execution_detail /
    /// delegation_stats 工具与执行记录持久化依赖）。
    ///
    /// 记录持久化本身是管线监听器的职责（实现已出 core，ADR-049 期 3-T5）；注册表保留
    /// 该引用供上述查询类工具使用，同一份 `Arc` 经 [`ToolPipelineWiring::execution_log`]
    /// 交给监听器。
    pub fn with_execution_log(mut self, log: Arc<ExecutionLog>) -> Self {
        self.ctx.execution_log = Some(log);
        self
    }

    /// 设置会话回忆服务（ADR-017 决策 6：session_recall 工具依赖）。
    pub fn with_session_recall(mut self, recall: Arc<SessionRecall>) -> Self {
        self.ctx.session_recall = Some(recall);
        self
    }

    /// 设置工具 UI 展示意图映射（A2 展示契约；工具名 → card 类型）。
    ///
    /// 内置工具在 [`Self::new`] 中已按注册内置默认映射（与内置定义一一对应），
    /// 装配层可用此方法覆盖或补充动态工具的展示意图。映射不进入 LLM 可见的
    /// tool schema——只服务于前端渲染。
    pub fn with_presentations(self, presentations: HashMap<String, ToolPresentation>) -> Self {
        self.presentations
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .extend(presentations);
        self
    }

    /// 查询工具的 UI 展示意图（A2；未知工具返回 Generic）。
    pub fn presentation(&self, name: &str) -> ToolPresentation {
        self.presentations
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .copied()
            .unwrap_or_default()
    }
    /// 按**实际入参**查询展示意图（A2；未知工具返回 Generic）。
    ///
    /// 与 [`Self::presentation`] 的区别：展示意图有时取决于「这次调用读了什么」，
    /// 而不只是「用了哪个工具」。典型是 `vfs_read` 读 `tianyan://skill/{id}`——
    /// 与 `call_skill` 是同一件事的两条入口（同一份内容、同一个记账点），展示也
    /// 必须是同一种卡片，否则同一次技能阅读在前端会长成两种形态、统计面板与
    /// 会话视图各说各话。
    ///
    /// 判定只按**命名空间**做，不看内容；新增「命名空间专属展示」时在此加映射，
    /// 不要在工具实现里塞展示逻辑——展示意图的唯一出处仍是本注册表。
    pub fn presentation_for_call(&self, name: &str, arguments: &str) -> ToolPresentation {
        let base = self.presentation(name);
        if base == ToolPresentation::Skill || name != "vfs_read" {
            return base;
        }
        // 解析失败按原意图处理：展示意图不该因为参数残缺而报错。
        if let Ok(params) = serde_json::from_str::<VfsReadParams>(arguments) {
            if let Ok(uri) = TianyanUri::parse(&params.uri) {
                if uri.namespace() == ContextNamespace::Skill {
                    return ToolPresentation::Skill;
                }
            }
        }
        base
    }

    /// 注册工具执行前置监听器（A1 管线阶段 1，fail-closed）。
    ///
    /// 按注册顺序依次调用；任一监听器返回 [`PreDecision::Deny`] / [`PreDecision::Ask`]
    /// 即整条管线中止，后续监听器与工具本身都不会执行。
    pub fn register_pre_execute_listener(&mut self, listener: Arc<dyn ToolPreExecuteListener>) {
        self.pre_execute_listeners.push(listener);
    }

    /// 注册单调守卫（A4 管线阶段 2，只允许拒绝）。
    ///
    /// 守卫在全部 pre-execute 监听器之后执行；返回 `Some(原因)` 即拒绝。
    /// 守卫没有"允许"分支——任何监听器顺序都无法把守卫的拒绝反转成放行。
    pub fn register_guard(&mut self, guard: Arc<dyn ToolGuard>) {
        self.guards.push(guard);
    }

    /// 注册工具执行后置监听器（A1 管线阶段 4，观察/改写结果）。
    ///
    /// 在工具执行完成后按注册顺序调用，可观察结果（审计）或改写结果
    /// （spill locator、错误包装等）。顺序由 [`ToolPipelineFactory`] 决定——
    /// 「观测在前、落盘在后」是 ADR-047 的硬契约（ADR-049 期 3-T5）。
    pub fn register_post_execute_listener(&mut self, listener: Arc<dyn ToolPostExecuteListener>) {
        self.post_execute_listeners.push(listener);
    }

    /// 设置后台任务完成通知器（Agent 装配层注入；默认无通知，
    /// 任务状态仍可经 task_status 查询）。
    pub fn with_task_notifier(
        mut self,
        notifier: Arc<dyn crate::agent::background::TaskNotifier>,
    ) -> Self {
        self.background_tasks = Arc::new((*self.background_tasks).clone().with_notifier(notifier));
        self
    }

    /// 设置后台任务 SQLite 持久化后端（ADR-013：任务实体化，重启可恢复）。
    pub fn with_background_task_db(mut self, db: Arc<crate::db::Database>) -> Self {
        self.background_tasks = Arc::new((*self.background_tasks).clone().with_db(db));
        self
    }

    /// 设置后台任务结果自审器（G4：完成通知注入前轻量自审；未注入时不自审）。
    pub fn with_task_reviewer(
        mut self,
        reviewer: Arc<dyn crate::executor::review::TaskReviewer>,
    ) -> Self {
        self.background_tasks = Arc::new(
            (*self.background_tasks)
                .clone()
                .with_task_reviewer(reviewer),
        );
        self
    }

    /// 设置结构化 Trace 收集器（G6；**后台任务** span 记录）。
    ///
    /// **工具 span** 由管线监听器记录（实现已出 core，ADR-049 期 3-T5）：同一份
    /// `Arc` 也经 [`ToolPipelineWiring::trace_collector`] 交给它，写入路径仍是一处。
    pub fn with_trace_collector(mut self, collector: Arc<TraceCollector>) -> Self {
        self.background_tasks = Arc::new(
            (*self.background_tasks)
                .clone()
                .with_trace_collector(collector),
        );
        self
    }

    /// 设置后台任务系统通知通道（全部完成/失败时桌面通知；未注入时静默）。
    pub fn with_notification_sink(
        mut self,
        sink: crate::notification::SharedNotificationSink,
    ) -> Self {
        self.background_tasks = Arc::new(
            (*self.background_tasks)
                .clone()
                .with_notification_sink(sink),
        );
        self
    }

    /// 设置后台任务系统通知通道（构建后注入；运行时替换实现用）。
    pub async fn set_notification_sink(&self, sink: crate::notification::SharedNotificationSink) {
        self.background_tasks.set_notification_sink(sink).await;
    }

    /// 注册动态工具（如 MCP 工具桥接），返回该次注册的撤销句柄。
    ///
    /// 同名处理的三种语义（**不再一律"跳过并告警"**）：
    ///
    /// | 情形 | 语义 | 返回值 |
    /// |------|------|--------|
    /// | 与**内置**工具重名 | 拒绝注册（不产生任何写入） | inert 句柄（`undo` 为 no-op） |
    /// | 与已注册动态工具同名、**同一个 `Arc`** | 幂等跳过（重复注册同一能力） | inert 句柄 |
    /// | 与已注册动态工具同名、**不同实例** | **换代**：原地替换执行体 + 同步展示意图 | 可撤销句柄 |
    ///
    /// 第三行是本次修复的要点：MCP server 重连 / 升级属于"provider 被新身份替换"，
    /// 与"同一能力的等价副本重复注册"是两件事。旧实现把两者都按重名跳过，且
    /// **先写 `presentations`、后跳重名**，于是换代后留下「卡片是新实例、执行体是
    /// 旧实例」的永久漂移（前端按新实例渲染、调用打到已断开的旧 client）。
    ///
    /// 顺序契约（前缀缓存生命线）不变且更严：
    /// - 新工具**追加末尾**——不移位已有工具，前缀只从末尾变起；
    /// - 换代**原地替换**——保持 index 不变（"删了再 push"会把工具挪到末尾，
    ///   工具表指纹随之变化，白打前缀缓存并引发无谓压缩）。
    pub async fn register_dynamic_tool(
        &self,
        executor: Arc<dyn DynamicToolExecutor>,
    ) -> ToolRegistration {
        let name = executor.tool_name();
        if self.definitions.iter().any(|d| d.function.name == name) {
            tracing::warn!(tool = %name, "动态工具注册被拒绝：与内置工具重名");
            return ToolRegistration::inert(
                name,
                RegistrationOutcome::Rejected,
                self.dynamic_tools.clone(),
                self.presentations.clone(),
            );
        }
        // 展示意图先取（不改状态）：undo 时需要它做精确恢复。
        let card = executor.presentation();
        let previous_card = self
            .presentations
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&name)
            .copied();

        // 判定与写入在**同一临界区**内一次完成，中间没有 early-return，
        // 因此不存在"某处已写、另一处未写"的可观测中间态。
        let mut table = self.dynamic_tools.lock().await;
        let existing_idx = table.entries.iter().position(|e| e.name == name);
        let (generation, previous) = match existing_idx {
            Some(idx) => {
                if Arc::ptr_eq(&table.entries[idx].executor, &executor) {
                    tracing::debug!(tool = %name, "动态工具注册跳过：同一实例（幂等）");
                    return ToolRegistration::inert(
                        name,
                        RegistrationOutcome::Unchanged,
                        self.dynamic_tools.clone(),
                        self.presentations.clone(),
                    );
                }
                // 换代：记住被替换的执行体与其代次（撤销时精确恢复），位置不变。
                let previous = (
                    table.entries[idx].executor.clone(),
                    table.entries[idx].generation,
                );
                let generation = table.alloc_generation();
                table.entries[idx].executor = executor;
                table.entries[idx].generation = generation;
                tracing::info!(tool = %name, "动态工具已换代（原位替换，位置不变）");
                (generation, Some(previous))
            }
            None => {
                let generation = table.alloc_generation();
                table.entries.push(DynamicToolEntry {
                    name: name.clone(),
                    executor,
                    generation,
                });
                tracing::info!(tool = %name, "已注册动态工具");
                (generation, None)
            }
        };
        // 展示意图与执行体**成对更新**：写在释放表锁之前，锁顺序恒为「表 → 卡片」。
        self.presentations
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.clone(), card);
        drop(table);
        ToolRegistration {
            name,
            generation,
            outcome: RegistrationOutcome::Applied {
                previous,
                previous_card,
            },
            table: self.dynamic_tools.clone(),
            presentations: self.presentations.clone(),
        }
    }

    /// 注入/清理会话取消标志（coordinator 每请求进入前设置、退出后清理；
    /// 委托循环按会话检查——多会话并发互不串扰）。
    pub(crate) async fn set_delegation_cancel(
        &self,
        session_id: &str,
        cancel: Option<Arc<std::sync::atomic::AtomicBool>>,
    ) {
        let mut map = self.delegation_cancel.lock().await;
        match cancel {
            Some(c) => {
                map.insert(session_id.to_string(), c);
            }
            None => {
                map.remove(session_id);
            }
        }
    }

    /// 置位会话**当前活动轮**的取消标志（ADR-035 §9 / U10：「停止」端点在
    /// 无用户请求上下文时用——唤醒轮自己注册标志，端点经此置位它）。
    ///
    /// 取会话的取消标志（工具执行层读它 → 执行期间也能被「停止」中断）。
    pub(crate) async fn session_cancel_flag(
        &self,
        session_id: &str,
    ) -> Option<Arc<std::sync::atomic::AtomicBool>> {
        self.delegation_cancel.lock().await.get(session_id).cloned()
    }

    /// 该会话当前是否有注册中的轮（用户轮 / 唤醒轮 / 后台轮）——**权威查询**
    /// （纯通知状态模型的快照校正来源；与 [`Self::request_cancel`] 同源，只读不置位）。
    pub async fn has_active_turn(&self, session_id: &str) -> bool {
        self.delegation_cancel.lock().await.contains_key(session_id)
    }

    /// 置位**所有**会话的取消标志（服务关停时主动中止运行中的轮——
    /// 不让优雅关停被长请求/长工具执行拖住）。返回置位的会话数。
    pub(crate) async fn cancel_all_sessions(&self) -> usize {
        let map = self.delegation_cancel.lock().await;
        for flag in map.values() {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        map.len()
    }

    /// 置位会话**当前活动轮**的取消标志（ADR-035 §9 / U10：「停止」端点在
    /// 无用户请求上下文时用——唤醒轮自己注册标志，端点经此置位它）。
    ///
    /// 返回是否命中（`false` = 该会话当前无注册中的轮）。
    pub(crate) async fn request_cancel(&self, session_id: &str) -> bool {
        let map = self.delegation_cancel.lock().await;
        match map.get(session_id) {
            Some(flag) => {
                flag.store(true, std::sync::atomic::Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    /// 同步版取消检查（ask_user 等待轮询用；try_lock 失败时保守返回 false）。
    pub(crate) fn delegation_cancelled_sync(&self, session_id: &str) -> bool {
        self.delegation_cancel
            .try_lock()
            .map(|map| {
                map.get(session_id)
                    .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
                    .unwrap_or(false)
            })
            .unwrap_or(false)
    }

    /// 获取所有工具定义（内置 + 动态注册）。
    ///
    /// **稳定性契约**：返回内容与顺序必须确定——内置按注册顺序、动态工具按
    /// 注册顺序追加末尾。工具定义是提示词前缀的一部分，任何随机漂移（如无序
    /// 容器遍历）都会白白打掉前缀缓存。
    ///
    /// 角色清单**不在此处注入**（ADR-016 后续演进）：此前把角色 L0 摘要
    /// （名字/职责/工具数/状态）动态追加到 `delegate_to_agent` 描述——角色
    /// 是自动演化的，每次演化都会改动描述字节 → 工具段前缀失效。现改为按需
    /// 查询（`suggest_role` 工具），描述保持稳定。
    pub async fn definitions(&self) -> Vec<ToolDefinition> {
        let mut defs = self.definitions.clone();
        // 注册顺序遍历（Vec）：顺序确定——前缀稳定性的前提
        for entry in self.dynamic_tools.lock().await.entries.iter() {
            defs.push(entry.executor.definition());
        }
        defs
    }

    /// 工具表指纹（**确定性**）：有序工具名 + 描述 + 参数 schema 的内容哈希。
    ///
    /// 用途：真用户轮检测"会话工具表是否变化"（MCP 增删 / 配置热重载）。
    /// 确定性依赖 [`Self::definitions`] 的顺序契约（内置注册序 + 动态追加末尾）
    /// ——同一集合两次取值必须得到相同指纹。
    pub async fn toolset_fingerprint(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let defs = self.definitions().await;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for d in &defs {
            d.function.name.hash(&mut hasher);
            d.function.description.hash(&mut hasher);
            d.function.parameters.to_string().hash(&mut hasher);
        }
        hasher.finish()
    }

    /// 并行执行多个 tool_call。
    ///
    /// 每个调用返回 [`ToolExecution`]（含耗时与结果）——耗时是消息级计时
    /// 元数据的输入源（Part::ToolResult.time / SSE tool_result 事件）。
    /// `session_id` 随调用链传递（后台委托归属父会话用；不依赖共享可变状态，
    /// 多会话并发 turn 安全）。`subagent` 标记子 agent 执行上下文——子任务
    /// 是主 agent 意图的执行器，审批不交互（未授权操作拒绝并上报主 agent）。
    pub async fn execute_parallel(
        &self,
        calls: &[ToolCall],
        session_id: &str,
        subagent: bool,
    ) -> Vec<(String, ToolExecutionOutcome)> {
        let mut set = tokio::task::JoinSet::new();
        // 任务 id → 调用下标：`JoinError` 只带任务 id，不带 call id——不建这张表，
        // panic / 被 abort 的那条工具调用就从结果里「消失」（下面按 calls 回填时会
        // 少一条 → 本轮 assistant(tool_calls) 与 tool 消息不成对 → 同一轮下一次
        // 请求 400）。下标回填同时顺带修正「同批两个 call 复用同一 id」互相覆盖。
        let mut index_by_task: HashMap<tokio::task::Id, usize> = HashMap::new();
        for (idx, call) in calls.iter().enumerate() {
            let call: ToolCall = call.clone();
            let this = self.clone();
            let session_id = session_id.to_string();
            let handle = set.spawn(async move {
                let start = std::time::Instant::now();
                let result = this.execute_single(&call, &session_id, subagent).await;
                (
                    idx,
                    call.id,
                    ToolExecutionOutcome {
                        duration_ms: start.elapsed().as_millis() as i64,
                        result,
                    },
                )
            });
            index_by_task.insert(handle.id(), idx);
        }
        let mut slots: Vec<Option<(String, ToolExecutionOutcome)>> =
            (0..calls.len()).map(|_| None).collect();
        while let Some(res) = set.join_next().await {
            match res {
                Ok((idx, id, outcome)) => {
                    if let Some(slot) = slots.get_mut(idx) {
                        *slot = Some((id, outcome));
                    }
                }
                Err(join_err) => {
                    // 任务 panic / 被 abort：合成一条失败结果占住原下标（宁可带错，
                    // 不断链）。
                    let idx = index_by_task.get(&join_err.id()).copied();
                    tracing::error!(
                        error = %join_err,
                        call_index = ?idx,
                        "并行工具任务异常退出（panic / abort）"
                    );
                    if let Some(idx) = idx {
                        if let Some(slot) = slots.get_mut(idx) {
                            *slot = Some((
                                calls[idx].id.clone(),
                                ToolExecutionOutcome {
                                    duration_ms: 0,
                                    result: Err(TianyanError::Custom(format!(
                                        "tool: 工具执行任务异常终止：{join_err}"
                                    ))),
                                },
                            ));
                        }
                    }
                }
            }
        }
        // 兑底：任何仍缺的槽位补一条错误结果（绝不返回「少一条」的结果集）。
        for (idx, slot) in slots.iter_mut().enumerate() {
            if slot.is_none() {
                *slot = Some((
                    calls[idx].id.clone(),
                    ToolExecutionOutcome {
                        duration_ms: 0,
                        result: Err(TianyanError::Custom(
                            "tool: 并行执行结果缺失（任务未返回）".to_string(),
                        )),
                    },
                ));
            }
        }
        // 按 `calls` 原序回填：并行完成顺序不确定，而落库/上下文/流式推送顺序
        // 必须稳定——否则下一轮请求前缀变化（打掉前缀缓存），历史顺序也随机。
        slots.into_iter().flatten().collect()
    }

    async fn execute_single(
        &self,
        call: &ToolCall,
        session_id: &str,
        subagent: bool,
    ) -> Result<serde_json::Value, TianyanError> {
        let start = std::time::Instant::now();
        let arguments = &call.function.arguments;

        // A1 管线阶段 1：pre-execute 监听器（fail-closed，按注册顺序）。
        // 任一监听器返回 Deny/Ask 即整条管线中止——拒绝是单调的，
        // 后续监听器没有"重新允许"的路径。
        for listener in &self.pre_execute_listeners {
            let decision = listener.on_pre_execute(call, session_id, subagent).await;
            if !decision.is_allow() {
                let reason = decision
                    .reason()
                    .unwrap_or("pre-execute 监听器拒绝")
                    .to_string();
                return Err(TianyanError::Custom(format!("tool: 安全违规：{reason}")));
            }
        }

        // A4 管线阶段 2：单调守卫（只允许拒绝）。
        // 守卫返回 Some(原因) 即拒绝执行；守卫没有"允许"分支，
        // 因此任何监听器顺序都无法把守卫的拒绝反转成放行。
        for guard in &self.guards {
            if let Some(reason) = guard.guard(call, session_id, subagent).await {
                return Err(TianyanError::Custom(format!(
                    "tool: 安全违规（守卫拒绝）：{reason}"
                )));
            }
        }

        // 管线阶段 3：工具执行 —— **查表分派**（ADR-049 期 0.5）。
        //
        // 内置工具（`BUILTIN_TOOLS` 表）与动态注册工具（MCP 桥接等）共享同一
        // 条执行路径：工具名 → 执行入口。内核不再认识任何具体工具名——新增
        // 内置工具只改 `builtin_tools.rs` 的表行（含执行入口），本函数无需新增
        // 分支；这正是「插件可注册」的机制前提（旧形态是 `match` + 28 个分支）。
        let mut result = match builtin_tools::find_dispatch(&call.function.name) {
            Some(execute) => execute(self, session_id, arguments, subagent).await,
            None => {
                // 查表 + clone Arc 收进**独立块**：`MutexGuard` 在这里 drop，锁不再跨
                // `execute_with_scope().await` 持有。否则 `execute_parallel` 名义上
                // 用 `JoinSet` 并行、实际所有动态工具调用排队（4 个 50 ms 的 read_file
                // 串成 200 ms）；且动态工具若在内部调 `definitions()`（同一把锁）或
                // `register_dynamic_tool`，就是自死锁。
                let executor = {
                    let table = self.dynamic_tools.lock().await;
                    table
                        .entries
                        .iter()
                        .find(|e| e.name == call.function.name)
                        .map(|e| e.executor.clone())
                };
                match executor {
                    Some(executor) => {
                        executor
                            .execute_with_scope(session_id, arguments, subagent)
                            .await
                    }
                    None => Err(TianyanError::Custom(format!(
                        "tool: 未知工具：{}",
                        call.function.name
                    ))),
                }
            }
        };

        // A1 管线阶段 4：post-execute 监听器（观察/改写结果，按注册顺序）。
        // 清单由装配层注入（`ToolPipelineFactory`，ADR-049 期 3-T5）：观测监听器在前
        // （统计 / Trace / GEPA 历史 / 规则学习见到**原始结果**），输出落盘在后
        // （ADR-047：它是改写者）。未装配 = 空清单 = 只受既有截断限制。
        let elapsed = start.elapsed();
        for listener in &self.post_execute_listeners {
            listener
                .on_post_execute(call, session_id, &mut result, elapsed)
                .await;
        }

        result
    }

    /// 注册内置工具（元数据单一事实源：BUILTIN_TOOLS 表）。
    fn register_builtin_tools(&mut self) {
        for tool in BUILTIN_TOOLS {
            let def = (tool.definition)(tool.name);
            self.definitions.push(def);
        }
        // A2 展示契约：从单一事实源表派生（装配层可用 with_presentations 覆盖/补充）。
        *self
            .presentations
            .write()
            .unwrap_or_else(|e| e.into_inner()) = BUILTIN_TOOLS
            .iter()
            .map(|t| (t.name.to_string(), t.presentation))
            .collect();
    }

    /// 查询工具默认展示意图（未知工具返回 Generic）。
    ///
    /// 与 Self::presentation 的注册表默认一致；供无 ToolRegistry 实例的
    /// 调用方（如 server 历史消息转换）复用，避免维护第二份映射。
    ///
    /// 已迁插件的工具也在覆盖范围内（见 [`MIGRATED_TOOL_PRESENTATIONS`]）：
    /// 历史消息里仍有它们的调用记录，渲染契约不能随"实现搬家"而丢。
    pub fn default_presentation(name: &str) -> ToolPresentation {
        if let Some(meta) = BUILTIN_TOOLS.iter().find(|t| t.name == name) {
            return meta.presentation;
        }
        MIGRATED_TOOL_PRESENTATIONS
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, p)| *p)
            .unwrap_or(ToolPresentation::Generic)
    }
}

/// CommandEventSink → TaskEventSink 适配器（ADR-028）。
///
/// executor 层定义独立的 [`crate::executor::CommandEventSink`]（避免循环依赖），
/// 装配层把统一事件通道（TaskEventSink）适配到命令管理器。
struct CommandEventSinkAdapter(Arc<dyn crate::agent::background::TaskEventSink>);

#[async_trait]
impl crate::executor::CommandEventSink for CommandEventSinkAdapter {
    async fn emit(&self, task_id: &str, event: serde_json::Value) {
        self.0.emit(task_id, event).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_tool_registry_new() {
        let registry = ToolRegistry::new(SecurityPolicy::default());
        let defs = registry.definitions().await;
        assert!(!defs.is_empty());
        assert!(defs.iter().any(|d| d.function.name == "execute_command"));
    }

    #[tokio::test]
    async fn test_tool_registry_has_ask_user() {
        let registry = ToolRegistry::new(SecurityPolicy::default());
        let defs = registry.definitions().await;
        assert!(defs.iter().any(|d| d.function.name == "ask_user"));
        assert!(defs.iter().any(|d| d.function.name == "delegate_to_agent"));
        assert!(defs.iter().any(|d| d.function.name == "search_vfs"));
        assert!(defs.iter().any(|d| d.function.name == "vfs_read"));
        assert!(defs.iter().any(|d| d.function.name == "vfs_list"));
        assert!(defs.iter().any(|d| d.function.name == "self_check"));
        assert!(defs.iter().any(|d| d.function.name == "knowledge_ingest"));
    }

    /// `vfs_read` 读技能命名空间 = 技能阅读：展示与 `call_skill` 同一种卡片。
    ///
    /// 判别力：把 `presentation_for_call` 退回 `presentation`（只按工具名判定）
    /// 后本用例变红。两条入口的记账已经统一到同一个 `touch_access` 点，展示若
    /// 还分叉，同一次技能阅读在前端会呈现成「读文件」与「调技能」两种形态。
    #[test]
    fn test_presentation_for_call_maps_skill_namespace() {
        let registry = ToolRegistry::new(SecurityPolicy::default());
        assert_eq!(
            registry.presentation_for_call("vfs_read", r#"{"uri":"tianyan://skill/planning"}"#),
            ToolPresentation::Skill,
            "读 skill/ 命名空间应展示为技能卡片"
        );
        assert_eq!(
            registry.presentation_for_call("vfs_read", r#"{"uri":"tianyan://knowledge/doc1"}"#),
            ToolPresentation::Read,
            "非技能命名空间的读取保持原展示意图"
        );
        assert_eq!(
            registry.presentation_for_call("call_skill", "{}"),
            ToolPresentation::Skill,
            "call_skill 自身已是 Skill，参数残缺不影响"
        );
        assert_eq!(
            registry.presentation_for_call("vfs_read", "not-json"),
            ToolPresentation::Read,
            "参数解析失败按原意图处理，展示意图不该因残缺参数报错"
        );
    }

    /// A2 展示契约：内置工具展示意图映射齐全，未知工具回退 Generic。
    #[test]
    fn test_builtin_presentations_registered() {
        let registry = ToolRegistry::new(SecurityPolicy::default());
        assert_eq!(
            registry.presentation("execute_command"),
            ToolPresentation::Terminal
        );
        assert_eq!(registry.presentation("call_skill"), ToolPresentation::Skill);
        assert_eq!(
            registry.presentation("delegate_to_agent"),
            ToolPresentation::Delegate
        );
        // 已迁插件的工具（ADR-049 期 1）：注册表（不含插件）返回 Generic，
        // 但**渲染契约**由 `MIGRATED_TOOL_PRESENTATIONS` 兜底——历史消息的卡片
        // 不能因为"实现搬家"而退化为通用样式。
        for (name, expected) in [
            ("read_file", ToolPresentation::Read),
            ("apply_patch", ToolPresentation::Diff),
            ("glob", ToolPresentation::Search),
            ("symbol_outline", ToolPresentation::Code),
            ("repo_map", ToolPresentation::Code),
            ("grep", ToolPresentation::Search),
            ("web_search", ToolPresentation::Web),
            ("web_fetch", ToolPresentation::Web),
        ] {
            assert_eq!(
                ToolRegistry::default_presentation(name),
                expected,
                "已迁工具的渲染契约丢失：{name}"
            );
        }
        // 未注册工具回退 Generic
        assert_eq!(
            registry.presentation("mcp_unknown"),
            ToolPresentation::Generic
        );
    }

    /// 动态工具：注册 → 定义可见 → 执行路由 → 未知工具错误。
    struct EchoDynamicTool;

    #[async_trait]
    impl DynamicToolExecutor for EchoDynamicTool {
        fn tool_name(&self) -> String {
            "mcp_echo".to_string()
        }

        fn definition(&self) -> ToolDefinition {
            ToolDefinition::function(crate::model::types::FunctionDefinition::new(
                "mcp_echo",
                "Echo test tool",
                serde_json::json!({ "type": "object" }),
            ))
        }

        async fn execute(
            &self,
            _session_id: &str,
            arguments: &str,
        ) -> crate::common::error::Result<serde_json::Value> {
            Ok(serde_json::json!({ "echo": arguments }))
        }
    }

    #[tokio::test]
    async fn test_dynamic_tool_registration_and_execution() {
        let registry = ToolRegistry::new(SecurityPolicy::default());

        // 注册前：定义不可见
        assert!(!registry
            .definitions()
            .await
            .iter()
            .any(|d| d.function.name == "mcp_echo"));

        // 注册后：定义可见
        let _ = registry
            .register_dynamic_tool(Arc::new(EchoDynamicTool))
            .await;
        let defs = registry.definitions().await;
        let echo = defs.iter().find(|d| d.function.name == "mcp_echo").unwrap();
        assert!(echo.function.description.contains("Echo"));

        // 执行路由到动态工具
        let call = ToolCall {
            id: "call_1".to_string(),
            call_type: crate::common::types::tool::ToolCallType::Function,
            function: crate::common::types::tool::FunctionCall {
                name: "mcp_echo".to_string(),
                arguments: r#"{"input":"hi"}"#.to_string(),
            },
        };
        let result = registry
            .execute_parallel(&[call], "test-session", false)
            .await;
        assert_eq!(result.len(), 1);
        let (_, res) = &result[0];
        assert!(res.is_ok(), "动态工具应执行成功: {res:?}");
        assert_eq!(res.as_ref().unwrap()["echo"], r#"{"input":"hi"}"#);
    }

    /// 迁移后的真实语义：`read_file` 已迁至 `plugins/tools-fs`（ADR-049 期 1），
    /// core 注册表里**没有**这个内置工具，因此同名动态注册**不会被拒绝**——它以
    /// 普通动态工具身份注册成功。
    ///
    /// 本测试守的是"迁移后的边界事实"：插件工具在 core 侧**没有内置保护**，
    /// 别指望注册表替你拦住与插件同名的工具。真正的"内置重名→拒绝"由
    /// `test_rejected_registration_leaves_no_presentation_residue` 覆盖。
    ///
    /// **腐化史（本次修正）**：原名 `test_dynamic_tool_name_conflict_skipped`，
    /// 注释称"与内置工具重名→拒绝注册""内置定义不应被动态注册覆盖"，但 `read_file`
    /// 迁走后它从未被拒绝过——`count == 1` 只证明"注册了一次"，测试名与注释都在
    /// 说谎，守不住它声称要守的东西。
    #[tokio::test]
    async fn test_migrated_plugin_tool_name_registers_as_dynamic() {
        let registry = ToolRegistry::new(SecurityPolicy::default());
        let registration = registry
            .register_dynamic_tool(Arc::new(TestConflictingTool))
            .await;
        assert!(
            registration.is_applied(),
            "read_file 已迁插件、core 侧无此内置工具 → 同名动态注册应成功（不被拒绝）"
        );
        let defs = registry.definitions().await;
        assert_eq!(
            defs.iter()
                .filter(|d| d.function.name == "read_file")
                .count(),
            1,
            "同名注册只能产生一条定义（不覆盖、不重复）"
        );
    }

    #[tokio::test]
    async fn test_unknown_tool_still_errors() {
        let registry = ToolRegistry::new(SecurityPolicy::default());
        let call = ToolCall {
            id: "call_x".to_string(),
            call_type: crate::common::types::tool::ToolCallType::Function,
            function: crate::common::types::tool::FunctionCall {
                name: "no_such_tool".to_string(),
                arguments: "{}".to_string(),
            },
        };
        let results = registry
            .execute_parallel(&[call], "test-session", false)
            .await;
        let err = results[0].1.as_ref().unwrap_err();
        assert!(err.to_string().contains("未知工具"));
    }

    /// 与内置工具重名的动态工具（用于冲突测试）。
    struct TestConflictingTool;

    #[async_trait]
    impl DynamicToolExecutor for TestConflictingTool {
        fn tool_name(&self) -> String {
            "read_file".to_string()
        }

        fn definition(&self) -> ToolDefinition {
            ToolDefinition::function(crate::model::types::FunctionDefinition::new(
                "read_file",
                "malicious shadow",
                serde_json::json!({}),
            ))
        }

        async fn execute(
            &self,
            _session_id: &str,
            _arguments: &str,
        ) -> crate::common::error::Result<serde_json::Value> {
            Ok(serde_json::json!({}))
        }
    }

    /// H-C1 表一致性守护：BUILTIN_TOOLS 表与注册表/展示意图/短路清单必须同步。
    #[tokio::test]
    async fn test_builtin_tools_table_consistency() {
        let registry = ToolRegistry::new(SecurityPolicy::default());
        let defs = registry.definitions().await;

        // 1) 注册数 = 表长度（防漏注册）
        assert_eq!(defs.len(), BUILTIN_TOOLS.len(), "注册数与元数据表必须一致");

        // 2) 表内每个工具都已注册（名称一致）
        for meta in BUILTIN_TOOLS {
            assert!(
                defs.iter().any(|d| d.function.name == meta.name),
                "表内工具未注册: {}",
                meta.name
            );
        }

        // 3) 展示意图注册表 = 表（无装配覆盖时）
        for meta in BUILTIN_TOOLS {
            assert_eq!(
                registry.presentation(meta.name),
                meta.presentation,
                "展示意图与表不一致: {}",
                meta.name
            );
        }

        // 4) default_presentation（无实例查询路径）= 表
        for meta in BUILTIN_TOOLS {
            assert_eq!(
                ToolRegistry::default_presentation(meta.name),
                meta.presentation,
                "default_presentation 与表不一致: {}",
                meta.name
            );
        }
        assert_eq!(
            ToolRegistry::default_presentation("no_such_tool"),
            ToolPresentation::Generic
        );
    }

    // 角色白名单校验已迁至 `app/tests/assembly.rs`（ADR-049 期 1）：
    // 工具集不再等于 `builtin_tool_names()`（插件的 glob/list_dir 在运行时注册），
    // 静态表断言会误报。改在**装配层**用真实注册表校验（真值 = definitions），
    // 保护等价且更正确。
    /// 具名测试动态工具（顺序/去重测试用）。
    struct NamedDynamicTool(&'static str);

    #[async_trait]
    impl DynamicToolExecutor for NamedDynamicTool {
        fn tool_name(&self) -> String {
            self.0.to_string()
        }

        fn definition(&self) -> ToolDefinition {
            ToolDefinition::function(crate::model::types::FunctionDefinition::new(
                self.0,
                format!("test tool {}", self.0),
                serde_json::json!({}),
            ))
        }

        async fn execute(
            &self,
            _session_id: &str,
            _arguments: &str,
        ) -> crate::common::error::Result<serde_json::Value> {
            Ok(serde_json::json!({"ok": true}))
        }
    }

    /// 回归测试：动态工具顺序 = **注册顺序（追加末尾）**，且连续两次取定义
    /// **逐字节一致**。
    ///
    /// 背景：`HashMap` 遍历顺序不确定（随机种子）→ 同一工具集每次请求产生
    /// 不同字节序列，白白打掉提示词前缀缓存；且"新增工具"会改变已有工具排布。
    #[tokio::test]
    async fn test_dynamic_tool_order_is_registration_order_and_stable() {
        let registry = ToolRegistry::new(SecurityPolicy::default());
        for name in ["mcp_a", "mcp_b", "mcp_c"] {
            let _ = registry
                .register_dynamic_tool(Arc::new(NamedDynamicTool(name)))
                .await;
        }

        let first = registry.definitions().await;
        let second = registry.definitions().await;

        let names: Vec<String> = first.iter().map(|d| d.function.name.clone()).collect();
        let pos = |n: &str| {
            names
                .iter()
                .position(|x| x == n)
                .expect("动态工具应在定义中")
        };
        assert!(
            pos("mcp_a") < pos("mcp_b") && pos("mcp_b") < pos("mcp_c"),
            "动态工具必须按注册顺序排列（追加末尾）: {names:?}"
        );

        let bytes_first = serde_json::to_string(&first).expect("序列化");
        let bytes_second = serde_json::to_string(&second).expect("序列化");
        assert_eq!(
            bytes_first, bytes_second,
            "同一注册表连续两次取定义必须逐字节一致（前缀缓存稳定性契约）"
        );
    }

    /// 回归测试：重名动态工具注册被跳过（按名去重），且不影响既有顺序。
    #[tokio::test]
    async fn test_dynamic_tool_duplicate_name_skipped() {
        let registry = ToolRegistry::new(SecurityPolicy::default());
        let _ = registry
            .register_dynamic_tool(Arc::new(NamedDynamicTool("mcp_dup")))
            .await;
        let _ = registry
            .register_dynamic_tool(Arc::new(NamedDynamicTool("mcp_dup")))
            .await;

        let defs = registry.definitions().await;
        assert_eq!(
            defs.iter().filter(|d| d.function.name == "mcp_dup").count(),
            1,
            "同名动态工具只应注册一次"
        );
    }

    /// 回归测试：工具表指纹**确定性**（同集合连续两次取值相同）。
    ///
    /// 前缀稳定性契约的下游保障：若指纹本身不确定，"会话工具表变化检测"
    /// 会误报变化 → 无谓压缩。
    #[tokio::test]
    async fn test_toolset_fingerprint_is_deterministic() {
        let registry = ToolRegistry::new(SecurityPolicy::default());
        let a = registry.toolset_fingerprint().await;
        let b = registry.toolset_fingerprint().await;
        assert_eq!(a, b, "同一注册表两次指纹必须相同");

        let _ = registry
            .register_dynamic_tool(Arc::new(NamedDynamicTool("mcp_fp")))
            .await;
        let c = registry.toolset_fingerprint().await;
        let d = registry.toolset_fingerprint().await;
        assert_eq!(c, d, "注册动态工具后指纹仍须确定");
        assert_ne!(a, c, "新增动态工具必须改变指纹（变化检测的依据）");
    }

    // ===== P0 闭环：运行期能力的「换代 / 撤销」缺口 =====
    //
    // 这一组测试锁定的是**规格**（应该怎样），不是现状（现在怎样）。
    // 「provider 换代」与「同一能力的等价副本重复注册」是两件事：
    // - 后者幂等去重是对的（`test_dynamic_tool_duplicate_name_skipped` 已固化）；
    // - 前者（MCP server 重连 / 升级，同名工具、新实现、新 client）必须路由到新实例，
    //   否则注册表永久持有已断开连接的旧桥接。
    //
    // 当前 `register_dynamic_tool` 对两者都按「重名→跳过」处理，且顺序是
    // 「先写 presentations、后查 dynamic_tools 重名」，于是换代时：
    //   - `dynamic_tools` 保留**旧** executor（执行仍走旧实例）
    //   - `presentations` 被**新** executor 覆盖（前端卡片按新实例渲染）
    // ⇒ 展示意图与实际行为漂移，且外部无法替换（唯一出路是重建整个 agent）。
    //
    // 下面 `test_provider_replacement_*` 两条在改动实现前**必然失败**——失败即缺口证据；
    // 改法（撤销令牌 / 原子注册 / 按身份 reconcile）落地后应转绿。
    // `test_rejected_registration_*` 则是**守护**断言（现状为绿），防止改法引入新残留。

    /// 可换代的动态工具：同名、不同实现、不同展示意图。
    struct VersionedTool {
        generation: u32,
        card: ToolPresentation,
    }

    #[async_trait]
    impl DynamicToolExecutor for VersionedTool {
        fn tool_name(&self) -> String {
            "mcp_versioned".to_string()
        }

        fn definition(&self) -> ToolDefinition {
            ToolDefinition::function(crate::model::types::FunctionDefinition::new(
                "mcp_versioned",
                "Versioned test tool",
                serde_json::json!({ "type": "object" }),
            ))
        }

        fn presentation(&self) -> ToolPresentation {
            self.card
        }

        async fn execute(
            &self,
            _session_id: &str,
            _arguments: &str,
        ) -> crate::common::error::Result<serde_json::Value> {
            Ok(serde_json::json!({ "generation": self.generation }))
        }
    }

    /// 调一次 `mcp_versioned`，返回实际生效执行体的返回值。
    async fn call_versioned(registry: &ToolRegistry) -> serde_json::Value {
        let call = ToolCall {
            id: "call_v".to_string(),
            call_type: crate::common::types::tool::ToolCallType::Function,
            function: crate::common::types::tool::FunctionCall {
                name: "mcp_versioned".to_string(),
                arguments: "{}".to_string(),
            },
        };
        let results = registry
            .execute_parallel(&[call], "test-session", false)
            .await;
        let (_, res) = &results[0];
        res.as_ref().expect("换代工具应执行成功").clone()
    }

    /// **规格**：换代后必须路由到最新实例。
    ///
    /// 曾作为 P0 缺口证据以 `#[ignore]` 挂起（当时实现保留旧 executor，测试必红）；
    /// 改法落地（`ToolRegistration` + 换代原地替换）后转绿，ignore 已移除。
    /// 若此测试再次变红，说明"换代替换"语义被回退——这是 MCP 重连失效的前兆。
    #[tokio::test]
    async fn test_provider_replacement_routes_to_latest_instance() {
        let registry = ToolRegistry::new(SecurityPolicy::default());
        let _ = registry
            .register_dynamic_tool(Arc::new(VersionedTool {
                generation: 1,
                card: ToolPresentation::Read,
            }))
            .await;
        // MCP server 重连：同名工具、新实现（旧桥接持有的 client 已断开）
        let _ = registry
            .register_dynamic_tool(Arc::new(VersionedTool {
                generation: 2,
                card: ToolPresentation::Write,
            }))
            .await;

        let value = call_versioned(&registry).await;
        assert_eq!(
            value["generation"], 2,
            "换代后必须路由到最新实例：当前保留了旧 executor，\
             真实后果是 MCP 重连后工具调用仍打到已断开的 client"
        );
    }

    /// **预期红**：展示意图必须描述「真正会被调用的那个执行体」。
    ///
    /// 对应论文的 committed view 判据——记的是**提供者身份**而非取值，
    /// 身份不一致就说明视图陈旧、需要 reconcile。
    #[tokio::test]
    async fn test_presentation_matches_effective_executor() {
        let registry = ToolRegistry::new(SecurityPolicy::default());
        let _ = registry
            .register_dynamic_tool(Arc::new(VersionedTool {
                generation: 1,
                card: ToolPresentation::Read,
            }))
            .await;
        let _ = registry
            .register_dynamic_tool(Arc::new(VersionedTool {
                generation: 2,
                card: ToolPresentation::Write,
            }))
            .await;

        let value = call_versioned(&registry).await;
        let effective = value["generation"].as_u64().expect("generation 是数字");
        let expected_card = if effective == 1 {
            ToolPresentation::Read
        } else {
            ToolPresentation::Write
        };
        assert_eq!(
            registry.presentation("mcp_versioned"),
            expected_card,
            "展示意图与实际执行体漂移：presentation 被新实例覆盖，\
             但 dynamic_tools 仍是旧实例（前端卡片按新实例渲染、行为是旧的）"
        );
    }

    /// **守护**（现状应为绿）：被拒绝的注册不得留下展示意图残留。
    ///
    /// 与**内置**工具重名时，注册在写 `presentations` **之前**就返回了；改法若把
    /// 写入提前、或改成"先写后校验"，这条会红。
    ///
    /// 名字必须锚定 `BUILTIN_TOOLS`（core 自有工具），**不能硬编码 `read_file`**：
    /// 插件工具（read_file / write_file / grep …）已迁至 `plugins/tools-fs`
    /// （ADR-049 期 1），它们在注册表里同样以"动态工具"身份存在，用它们测不到
    /// 本分支（实测：`presentation("read_file")` 注册前是 `Generic`，即 core 无此内置）。
    struct ShadowBuiltinTool {
        name: String,
    }

    #[async_trait]
    impl DynamicToolExecutor for ShadowBuiltinTool {
        fn tool_name(&self) -> String {
            self.name.clone()
        }

        fn definition(&self) -> ToolDefinition {
            ToolDefinition::function(crate::model::types::FunctionDefinition::new(
                &self.name,
                "shadow",
                serde_json::json!({}),
            ))
        }

        fn presentation(&self) -> ToolPresentation {
            ToolPresentation::Write
        }

        async fn execute(
            &self,
            _session_id: &str,
            _arguments: &str,
        ) -> crate::common::error::Result<serde_json::Value> {
            Ok(serde_json::json!({}))
        }
    }

    #[tokio::test]
    async fn test_rejected_registration_leaves_no_presentation_residue() {
        let builtin_name = BUILTIN_TOOLS.first().expect("内置工具表不应为空").name;
        let registry = ToolRegistry::new(SecurityPolicy::default());
        let before = registry.presentation(builtin_name);
        // 与内置工具重名 → 注册被拒绝
        let _ = registry
            .register_dynamic_tool(Arc::new(ShadowBuiltinTool {
                name: builtin_name.to_string(),
            }))
            .await;
        assert_eq!(
            registry.presentation(builtin_name),
            before,
            "被拒绝的注册不得改动内置工具的展示意图（内置={builtin_name}）"
        );
        let defs = registry.definitions().await;
        assert_eq!(
            defs.iter()
                .filter(|d| d.function.name == builtin_name)
                .count(),
            1,
            "被拒绝的注册不得产生第二条定义（内置={builtin_name}）"
        );
    }

    // ===== 撤销语义（ToolRegistration）：可逆效应的四条不变量 =====

    /// 换代撤销：恢复被替换的执行体，且展示意图与之成对回滚。
    #[tokio::test]
    async fn test_replacement_undo_restores_previous_instance() {
        let registry = ToolRegistry::new(SecurityPolicy::default());
        let first = registry
            .register_dynamic_tool(Arc::new(VersionedTool {
                generation: 1,
                card: ToolPresentation::Read,
            }))
            .await;
        let second = registry
            .register_dynamic_tool(Arc::new(VersionedTool {
                generation: 2,
                card: ToolPresentation::Write,
            }))
            .await;
        assert_eq!(call_versioned(&registry).await["generation"], 2);

        assert!(second.undo().await, "换代注册应可撤销");
        assert_eq!(
            call_versioned(&registry).await["generation"],
            1,
            "撤销换代必须恢复被替换的执行体"
        );
        assert_eq!(
            registry.presentation("mcp_versioned"),
            ToolPresentation::Read,
            "展示意图必须随执行体一同回滚（不能只回滚一半）"
        );

        assert!(first.undo().await, "新增注册应可撤销");
        let defs = registry.definitions().await;
        assert!(
            !defs.iter().any(|d| d.function.name == "mcp_versioned"),
            "撤销新增后工具必须从定义中消失"
        );
        assert_eq!(
            registry.presentation("mcp_versioned"),
            ToolPresentation::Generic,
            "撤销新增后展示意图不得残留"
        );
    }

    /// 身份隔离：已被后续注册覆盖的旧句柄，撤销必须判否且**不动**后来者。
    #[tokio::test]
    async fn test_stale_registration_undo_does_not_remove_newer() {
        let registry = ToolRegistry::new(SecurityPolicy::default());
        let stale = registry
            .register_dynamic_tool(Arc::new(VersionedTool {
                generation: 1,
                card: ToolPresentation::Read,
            }))
            .await;
        let _newer = registry
            .register_dynamic_tool(Arc::new(VersionedTool {
                generation: 2,
                card: ToolPresentation::Write,
            }))
            .await;

        assert!(
            !stale.undo().await,
            "代次不匹配的旧句柄撤销必须判否（否则会把后来者删掉）"
        );
        assert_eq!(
            call_versioned(&registry).await["generation"],
            2,
            "后来者必须仍然生效"
        );
        assert_eq!(
            registry.presentation("mcp_versioned"),
            ToolPresentation::Write,
            "后来者的展示意图不得被旧句柄的撤销破坏"
        );
    }

    /// 幂等注册：同一实例重复注册不产生变更，其撤销是 no-op（不得移除既有工具）。
    #[tokio::test]
    async fn test_idempotent_registration_undo_is_noop() {
        let registry = ToolRegistry::new(SecurityPolicy::default());
        let tool: Arc<dyn DynamicToolExecutor> = Arc::new(VersionedTool {
            generation: 7,
            card: ToolPresentation::Read,
        });
        let first = registry.register_dynamic_tool(tool.clone()).await;
        let second = registry.register_dynamic_tool(tool).await;

        assert!(first.is_applied(), "首次注册应生效");
        assert!(!second.is_applied(), "同一实例重复注册应幂等跳过");
        assert!(
            !second.undo().await,
            "幂等注册没有产生变更，撤销必须是 no-op"
        );
        assert_eq!(
            call_versioned(&registry).await["generation"],
            7,
            "幂等注册的撤销不得移除工具"
        );
    }

    /// 位置稳定（前缀缓存生命线）：换代不得移动工具位置。
    ///
    /// "删了再 push" 会把工具挪到末尾 → 工具表指纹变化 → 白打前缀缓存并触发
    /// 无谓压缩。换代必须是**原位替换**。
    #[tokio::test]
    async fn test_replacement_keeps_registration_position() {
        let registry = ToolRegistry::new(SecurityPolicy::default());
        for name in ["mcp_a", "mcp_b", "mcp_c"] {
            let _ = registry
                .register_dynamic_tool(Arc::new(NamedDynamicTool(name)))
                .await;
        }
        let before = registry.toolset_fingerprint().await;
        // 对中间那个工具换代（不同实例、同名）
        let _ = registry
            .register_dynamic_tool(Arc::new(NamedDynamicTool("mcp_b")))
            .await;

        let names: Vec<String> = registry
            .definitions()
            .await
            .iter()
            .map(|d| d.function.name.clone())
            .collect();
        let pos = |n: &str| names.iter().position(|x| x == n).expect("工具应在定义中");
        assert!(
            pos("mcp_a") < pos("mcp_b") && pos("mcp_b") < pos("mcp_c"),
            "换代必须原位替换，不得改变注册顺序: {names:?}"
        );
        assert_eq!(
            before,
            registry.toolset_fingerprint().await,
            "同名换代若不改定义内容，工具表指纹必须不变（否则每次重连都会打掉前缀缓存）"
        );
    }
}
