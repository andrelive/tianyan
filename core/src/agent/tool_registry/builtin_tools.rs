//! 内置工具元数据单一事实源（H-C1）。
//!
//! 每个内置工具一行：[`BUILTIN_TOOLS`] 表承载 schema 构造、展示意图（A2）与
//! **执行入口**——此前散落在 register_builtin_tools、default_presentations、
//! `execute_single` 的 match 分支三处平行清单全部收敛于此。
//!
//! **新增内置工具** = 表加一行（名称 + schema + 展示意图 + 执行入口）+ 对应
//! `execute_xxx` 方法实现。`ToolRegistry::execute_single` 只做一次查表分派，
//! **不再认识任何具体工具名**（ADR-049 期 0.5：match → 查表）。
//!
//! 执行入口统一为 [`BuiltinToolExec`]（`&ToolRegistry` + session_id + 原始参数
//! + subagent），各工具用一层薄适配（[`builtin_adapter!`] 生成）对齐签名——
//! 适配层只搬运形参、不含逻辑，因此分派语义与改造前逐分支等价（行为零变化）。

use std::future::Future;
use std::pin::Pin;

use super::ToolRegistry;
use crate::agent::tool_params::{
    AskUserParams, CallSkillParams, CompressContextParams, ContextStatusParams,
    DelegateToAgentParams, DelegationStatsParams, ExecuteCommandParams, ExecutionDetailParams,
    ExecutionStatsParams, KnowledgeIngestParams, RelatedParams, RememberParams, SearchVfsParams,
    SelfCheckParams, SessionRecallParams, SuggestRoleParams, TaskCancelParams, TaskStatusParams,
    VfsListParams, VfsReadParams,
};
use crate::model::types::{FunctionDefinition, ToolDefinition, ToolPresentation};

/// 当前 shell 事实（注入 execute_command 工具描述；ADR-037 单一事实源）。
///
/// 与执行侧 [`crate::executor::shell::ShellSpec`] **同源**——提示词随实际
/// 执行底层（auto 探测 / 用户配置）联动，杜绝"配置了 A 提示还说 B"的漂移。
///
/// **跨平台 freshness 归一化依赖**：`tool_catalog --check` 遍历
/// `executor::shell::HINT_TEMPLATES` 替换为占位再比较（CI 在 Linux、仓库
/// 产物在 Windows 生成，不归一化则门禁跨平台恒红）。
fn shell_platform_hint() -> String {
    crate::executor::shell::current_hint()
}

/// 内置工具执行的返回 future（[`BuiltinToolExec`] 签名的一部分）。
pub(crate) type ToolFuture<'a> =
    Pin<Box<dyn Future<Output = crate::common::error::Result<serde_json::Value>> + Send + 'a>>;

/// 内置工具执行入口（分派查表的单一事实源）。
///
/// 统一签名 = 注册表 + 会话 + 原始参数 + 子代理标记。各工具用一层薄适配
/// （[`builtin_adapter!`] 生成）对齐——适配层只做形参搬运，不含任何逻辑。
///
/// **这是「查表分派」的机制前提**：表里有了执行入口，`execute_single` 就
/// 退化成一个查表 + 管线（前处理 / 守卫 / 后处理），内核不再认识工具名。
pub(crate) type BuiltinToolExec =
    for<'a> fn(&'a ToolRegistry, &'a str, &'a str, bool) -> ToolFuture<'a>;

/// 生成统一签名的执行适配器（**只搬运形参，不含逻辑**）。
///
/// 四种形参形态覆盖全部内置工具：无参 / 仅参数 / 参数+会话 / 参数+会话+子代理标记。
/// 用宏而非 28 份手写样板：形态差异是本文件唯一的重复来源，收敛后新增工具只需
/// 一行适配调用。
macro_rules! builtin_adapter {
    ($name:ident, $method:ident) => {
        fn $name<'a>(
            r: &'a ToolRegistry,
            _sid: &'a str,
            _args: &'a str,
            _sub: bool,
        ) -> ToolFuture<'a> {
            Box::pin(r.$method())
        }
    };
    ($name:ident, $method:ident, args) => {
        fn $name<'a>(
            r: &'a ToolRegistry,
            _sid: &'a str,
            args: &'a str,
            _sub: bool,
        ) -> ToolFuture<'a> {
            Box::pin(r.$method(args))
        }
    };
    ($name:ident, $method:ident, session) => {
        fn $name<'a>(
            r: &'a ToolRegistry,
            sid: &'a str,
            _args: &'a str,
            _sub: bool,
        ) -> ToolFuture<'a> {
            Box::pin(r.$method(sid))
        }
    };
    ($name:ident, $method:ident, args, session) => {
        fn $name<'a>(
            r: &'a ToolRegistry,
            sid: &'a str,
            args: &'a str,
            _sub: bool,
        ) -> ToolFuture<'a> {
            Box::pin(r.$method(args, sid))
        }
    };
    ($name:ident, $method:ident, args, session, sub) => {
        fn $name<'a>(
            r: &'a ToolRegistry,
            sid: &'a str,
            args: &'a str,
            sub: bool,
        ) -> ToolFuture<'a> {
            Box::pin(r.$method(args, sid, sub))
        }
    };
}

// ---- 各工具执行入口（与 BUILTIN_TOOLS 表逐行对应）----
builtin_adapter!(
    exec_execute_command,
    execute_execute_command,
    args,
    session,
    sub
);
builtin_adapter!(exec_search_vfs, execute_search_vfs, args);
builtin_adapter!(exec_related, execute_related, args);
builtin_adapter!(exec_vfs_read, execute_vfs_read, args);
builtin_adapter!(exec_vfs_list, execute_vfs_list, args);
builtin_adapter!(exec_call_skill, execute_call_skill, args);
builtin_adapter!(exec_ask_user, execute_ask_user, args, session, sub);
builtin_adapter!(exec_self_check, execute_self_check);
builtin_adapter!(exec_context_status, execute_context_status, session);
builtin_adapter!(
    exec_compress_context,
    execute_compress_context,
    args,
    session
);
builtin_adapter!(exec_knowledge_ingest, execute_knowledge_ingest, args);
builtin_adapter!(
    exec_delegate_to_agent,
    execute_delegate_to_agent,
    args,
    session
);
builtin_adapter!(exec_submit_result, execute_submit_result, args, session);
builtin_adapter!(exec_task_status, execute_task_status, args, session);
builtin_adapter!(exec_task_cancel, execute_task_cancel, args);
builtin_adapter!(exec_suggest_role, execute_suggest_role, args);
builtin_adapter!(exec_execution_stats, execute_execution_stats, args);
builtin_adapter!(exec_execution_detail, execute_execution_detail, args);
builtin_adapter!(exec_delegation_stats, execute_delegation_stats, args);
builtin_adapter!(exec_session_recall, execute_session_recall, args);
builtin_adapter!(exec_remember, execute_remember, args, session);

/// 内置工具元数据。
pub(crate) struct BuiltinToolMeta {
    pub(crate) name: &'static str,
    /// schema 定义构造器（参数类型 + 描述）。
    pub(crate) definition: fn(&'static str) -> ToolDefinition,
    /// 展示意图（A2 装配契约）。
    pub(crate) presentation: ToolPresentation,
    /// 执行入口（分派查表；与 `execute_xxx` 方法一一对应）。
    pub(crate) execute: BuiltinToolExec,
}

const fn tool(
    name: &'static str,
    definition: fn(&'static str) -> ToolDefinition,
    presentation: ToolPresentation,
    execute: BuiltinToolExec,
) -> BuiltinToolMeta {
    BuiltinToolMeta {
        name,
        definition,
        presentation,
        execute,
    }
}

fn def_execute_command(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<ExecuteCommandParams>(
        name,
        &format!(
            "执行 shell 命令（可指定工作目录）。默认前台最多等 5 秒：内结束直接返回输出，超时自动转后台（返回 task_id，完成自动通知）。用 task_status 查、task_cancel 停；大输出落盘给 log_file。{}",
            shell_platform_hint()
        ),
    ))
}

fn def_search_vfs(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<SearchVfsParams>(
        name,
        "语义搜索整个 VFS（知识/记忆/规则/技能，RRF 融合）。返回摘要 + URI；详情用 vfs_read 加载。找技能、规则、记忆也用它。",
    ))
}

fn def_related(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<RelatedParams>(
        name,
        "按结构关系（显式引用 / 代码路径提及）从起点扩散邻域。与 search_vfs 互补（语义 vs 引用）。返回 text（带出处）与 nodes/edges；depth 1–2，kinds/max_nodes 见参数。",
    ))
}

fn def_vfs_read(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<VfsReadParams>(
        name,
        "按 tianyan:// URI 读取 VFS 条目（摘要 / 目录 / 正文）。正文默认截断至 2000 行（50KB），用 offset/limit 按行取段。",
    ))
}

fn def_vfs_list(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<VfsListParams>(
        name,
        "按 tianyan:// URI 列出 VFS 目录条目（uri / is_directory / 简介）。目录即导航索引。",
    ))
}

fn def_call_skill(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<CallSkillParams>(
        name,
        "按 ID 读取 VFS 技能文档（只返回方法论文档，不执行）。可用技能见 system 的「## 可用技能」段；找不到用 search_vfs 按内容找。",
    ))
}

fn def_ask_user(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<AskUserParams>(
        name,
        "需要更多信息才能继续时向用户提问。questions 数组（单问题也放数组），可带 options 选项。",
    ))
}

fn def_self_check(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<SelfCheckParams>(
        name,
        "查询自身运行指标：执行次数、成功率、token 消耗、管线失败、规则有效性。当用户质疑你的表现时用于自我反思。",
    ))
}

fn def_context_status(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<ContextStatusParams>(
        name,
        "读取当前会话的上下文占用：窗口、已用 token 与占比、距窗口上限的余量、距上次压缩的消息数、是否可压缩，并返回当前时间。",
    ))
}

fn def_compress_context(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<CompressContextParams>(
        name,
        "请求压缩当前会话上下文（轮末执行，完成后自动唤醒继续）。调用即结束本轮——不要再输出正文或调用其它工具；交接写进 handoff。",
    ))
}

fn def_knowledge_ingest(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<KnowledgeIngestParams>(
        name,
        "将文件或目录导入知识库：解析、摘要、建语义索引；可选分类。",
    ))
}

fn def_delegate_to_agent(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<DelegateToAgentParams>(
        name,
        "委托子任务给隔离子智能体（独立上下文，异步，立即返回 task_id，完成自动通知）。role 不确定先用 suggest_role 查；模型/轮数/超时见参数。",
    ))
}

fn def_task_status(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<TaskStatusParams>(
        name,
        "查询后台任务（delegate 的 bt_* / command 的 cmd_*）：带 task_id 返回完整快照；不带则列出可见任务（默认仅当前会话工作目录，scope=global 跨目录）。",
    ))
}

fn def_task_cancel(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<TaskCancelParams>(
        name,
        "按 task_id 取消运行中的后台任务。取消已结束任务是空操作。",
    ))
}

fn def_suggest_role(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<SuggestRoleParams>(
        name,
        "按任务描述推荐最匹配的子智能体角色（delegate_to_agent 前调用；返回排序角色，[experimental] 不可调用）。",
    ))
}

fn def_execution_stats(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<ExecutionStatsParams>(
        name,
        "查询工具执行统计（次数 / 成功率 / 平均耗时；可按 since、category 过滤）。用来发现可提炼技能的重复或失败模式。",
    ))
}

fn def_execution_detail(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<ExecutionDetailParams>(
        name,
        "查询原始工具执行记录（工具名 / 任务 / 结果 / 耗时 / 技能；可按 since、category、limit 过滤）。",
    ))
}

fn def_delegation_stats(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<DelegationStatsParams>(
        name,
        "按角色查询子智能体委托统计（次数与成功率）。",
    ))
}

fn def_session_recall(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<SessionRecallParams>(
        name,
        "按关键词回忆过去对话（FTS5，中文子串匹配）。用户提到「之前/刚才/上次」或要查历史讨论时用；query 一次一个概念。",
    ))
}

fn def_remember(name: &'static str) -> ToolDefinition {
    ToolDefinition::function(FunctionDefinition::from_schema::<RememberParams>(
        name,
        "对话内即时写入一条长期记忆（正文+摘要+事实+向量）。facts[].predicate 取关系词表 id（16 个之一）；同主题改写既有条目；只收 preference / fact / decision。",
    ))
}

pub(crate) static BUILTIN_TOOLS: &[BuiltinToolMeta] = &[
    tool(
        "execute_command",
        def_execute_command,
        ToolPresentation::Terminal,
        exec_execute_command,
    ),
    tool(
        "search_vfs",
        def_search_vfs,
        ToolPresentation::Search,
        exec_search_vfs,
    ),
    tool(
        "related",
        def_related,
        ToolPresentation::Search,
        exec_related,
    ),
    tool(
        "vfs_read",
        def_vfs_read,
        ToolPresentation::Read,
        exec_vfs_read,
    ),
    tool(
        "vfs_list",
        def_vfs_list,
        ToolPresentation::Generic,
        exec_vfs_list,
    ),
    tool(
        "call_skill",
        def_call_skill,
        ToolPresentation::Skill,
        exec_call_skill,
    ),
    tool(
        "ask_user",
        def_ask_user,
        ToolPresentation::Generic,
        exec_ask_user,
    ),
    tool(
        "self_check",
        def_self_check,
        ToolPresentation::Generic,
        exec_self_check,
    ),
    tool(
        "context_status",
        def_context_status,
        ToolPresentation::Generic,
        exec_context_status,
    ),
    tool(
        "compress_context",
        def_compress_context,
        ToolPresentation::Generic,
        exec_compress_context,
    ),
    tool(
        "knowledge_ingest",
        def_knowledge_ingest,
        ToolPresentation::Knowledge,
        exec_knowledge_ingest,
    ),
    tool(
        "delegate_to_agent",
        def_delegate_to_agent,
        ToolPresentation::Delegate,
        exec_delegate_to_agent,
    ),
    tool(
        "task_status",
        def_task_status,
        ToolPresentation::Generic,
        exec_task_status,
    ),
    tool(
        "task_cancel",
        def_task_cancel,
        ToolPresentation::Generic,
        exec_task_cancel,
    ),
    tool(
        "suggest_role",
        def_suggest_role,
        ToolPresentation::Generic,
        exec_suggest_role,
    ),
    tool(
        "execution_stats",
        def_execution_stats,
        ToolPresentation::Generic,
        exec_execution_stats,
    ),
    tool(
        "execution_detail",
        def_execution_detail,
        ToolPresentation::Generic,
        exec_execution_detail,
    ),
    tool(
        "delegation_stats",
        def_delegation_stats,
        ToolPresentation::Generic,
        exec_delegation_stats,
    ),
    tool(
        "session_recall",
        def_session_recall,
        ToolPresentation::Generic,
        exec_session_recall,
    ),
    tool(
        "remember",
        def_remember,
        ToolPresentation::Generic,
        exec_remember,
    ),
];

/// 协议工具元数据（**不暴露给 LLM**）。
///
/// 协议工具是循环协议的一部分（如 `submit_result` 的结果落盘），不是模型
/// 可见能力：它们**不进** `definitions`、展示意图与角色白名单，但**必须可执行**。
///
/// 与 [`BUILTIN_TOOLS`] **分表**而非共用一个 `hidden` 标记，是语义要求——
/// 元数据表驱动的是「模型可见工具集」，掺入不可见项就会让 LLM 看到一个
/// 不该调用的工具（行为变化）。
pub(crate) struct ProtocolToolMeta {
    /// 工具名（与 `execute` 入口一一对应）。
    pub(crate) name: &'static str,
    /// 执行入口。
    pub(crate) execute: BuiltinToolExec,
}

/// 协议工具执行表（当前仅 `submit_result`：ADR-030 可选结果落盘）。
///
/// **单一事实源**：`agent_ops::is_protocol_tool`（角色白名单豁免判定）由此
/// 派生，不再维护第二份名字清单。
pub(crate) static PROTOCOL_TOOLS: &[ProtocolToolMeta] = &[ProtocolToolMeta {
    name: super::agent_ops::SUBMIT_RESULT_TOOL,
    execute: exec_submit_result,
}];

/// 是否为协议工具（角色白名单豁免判定的单点，名字清单来自执行表）。
pub(crate) fn is_protocol_tool(name: &str) -> bool {
    PROTOCOL_TOOLS.iter().any(|t| t.name == name)
}

/// 按名解析**内置 + 协议**统一执行入口（分派查表入口）。
///
/// `None` = 不是编译期注册的工具，交由动态工具表兜底（MCP 桥接 / 剪贴板等）。
///
/// 线性扫描：单次工具调用的开销相对于工具本身可忽略，换来的是
/// **零额外分配 + 表序即注册序**（顺序是提示词前缀的稳定性前提）。
pub(crate) fn find_dispatch(name: &str) -> Option<BuiltinToolExec> {
    if let Some(meta) = BUILTIN_TOOLS.iter().find(|t| t.name == name) {
        return Some(meta.execute);
    }
    PROTOCOL_TOOLS
        .iter()
        .find(|t| t.name == name)
        .map(|t| t.execute)
}

/// 内置工具名清单（公开只读；跨 crate 一致性门禁的单一事实源）。
///
/// 消费方：server 侧 planning 技能提示词的"只读工具清单"门禁、内置角色
/// 白名单校验——工具面变更（新增/删除）时，这些手工清单最容易悄然漂移
/// （残留已删除工具名会引导模型调用不存在的工具），由测试统一拦截。
pub fn builtin_tool_names() -> Vec<&'static str> {
    BUILTIN_TOOLS.iter().map(|t| t.name).collect()
}
