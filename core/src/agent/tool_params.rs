use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use crate::executor::edit::ContentEdit;
use crate::executor::search_types::OutputMode;

/// 读取文件参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ReadFileParams {
    /// 文件路径。
    pub path: String,
    /// 起始行号（1 起始，默认 1）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
    /// 返回行数上限（默认 2000，上限 2000）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// 查看图片参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ViewImageParams {
    /// 图片文件路径（绝对路径或相对会话工作目录）。
    pub path: String,
}

/// 写入文件参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WriteFileParams {
    /// 文件路径。
    pub path: String,
    /// 文件内容。
    pub content: String,
}

/// 应用编辑参数（内容匹配编辑，1..=20 条）。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ApplyEditParams {
    /// 文件路径。
    pub path: String,
    /// 编辑列表（每条 old_string 须唯一，除非 replace_all）。
    pub edits: Vec<ContentEdit>,
}

/// 执行命令参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExecuteCommandParams {
    /// 命令。
    pub command: String,
    /// 工作目录。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// 立即转后台（true = 不等待，立刻返回 task_id）。缺省 false = 前台最多等 5 秒，超时自动转后台。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<bool>,
    /// 就绪探测（长驻服务用）：port 与 pattern 至少给一个，任一命中即就绪 → 通知本会话，不再计入「等待全部完成」。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready: Option<ReadyProbeParams>,
}

/// 就绪探测参数（port 与 pattern 至少给一个）。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ReadyProbeParams {
    /// 就绪判定端口：TCP 连接成功即就绪（如 3000）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// 就绪判定日志关键词：日志出现该文本即就绪（如 "Listening"）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// 首次探测等待（毫秒，默认 500）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_delay_ms: Option<u64>,
    /// 就绪探测总超时（毫秒，默认 60000）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

/// 角色匹配建议参数（ADR-016 P3 向量路由）。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SuggestRoleParams {
    /// 任务描述（委托前调用：让系统按角色摘要语义匹配给出建议）。
    pub task: String,
    /// 返回前几名（默认 3）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<usize>,
}

/// 搜索代码参数（字段命名对齐 ripgrep）。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SearchCodeParams {
    /// 搜索模式（正则；兼容旧字段名 `query`）。
    #[serde(alias = "query")]
    pub pattern: String,
    /// 搜索根目录（相对路径按会话工作目录解析；缺省 = 会话工作目录；兼容旧字段名 `scope`）。
    #[serde(default, alias = "scope", skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// glob 过滤器（如 `*.rs`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glob: Option<String>,
    /// 输出模式：files_with_matches（缺省，只列命中文件名）/ content（匹配行单行预览）/ count（每文件命中数）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_mode: Option<OutputMode>,
    /// 文件类型过滤器（rg --type，如 "rust"）。
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub type_: Option<String>,
    /// 忽略大小写（-i）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignore_case: Option<bool>,
    /// 结果条数上限（默认 100，上限 200；超出被钳制）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_limit: Option<usize>,
    /// 分页偏移（0 起始）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
    /// 多行匹配（-U）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multiline: Option<bool>,
}

/// 调用技能参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CallSkillParams {
    /// 技能 ID。
    pub skill_id: String,
    /// 参数。
    #[serde(default)]
    pub parameters: HashMap<String, serde_json::Value>,
}

/// 单个追问问题。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AskUserQuestion {
    /// 问题内容。
    pub question: String,
    /// 候选选项（字符串数组，可选）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<String>>,
}

/// 追问用户参数：questions 数组（单问题也放数组，长度 1）。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct AskUserParams {
    /// 问题列表。
    pub questions: Vec<AskUserQuestion>,
}

/// 子代理提交结果参数（委托循环显式完成信号）。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SubmitResultParams {
    /// 最终结果全文（Markdown 报告 / 结论）。
    pub result: String,
    /// 一句话摘要（可选；通知展示用）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// 搜索知识库参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SearchVfsParams {
    /// 检索查询（自然语言）。
    pub query: String,
    /// 返回结果数量上限。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_k: Option<usize>,
}

/// 知识关系查询参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RelatedParams {
    /// 起点实体（`tianyan://...` 或 `code://<相对路径>`）。
    pub uri: String,
    /// 跳数：1（默认，直接邻居）或 2；3+ 需显式 `max_nodes`（≤60）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u8>,
    /// 只看某些关系种类（如 `["cites"]`）；缺省不过滤。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kinds: Option<Vec<String>>,
    /// 节点上限（默认 20，上限 60）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_nodes: Option<usize>,
}

/// 读取 VFS 条目参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct VfsReadParams {
    /// VFS URI（如 tianyan://knowledge/doc.md）。
    pub uri: String,
    /// 正文起始行号（1 起始，默认 1）——配合目录（L1）中的章节行号定位取段。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
    /// 正文返回行数上限（默认 2000，单窗口钳制至 2000）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// 列出 VFS 目录参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct VfsListParams {
    /// VFS URI（如 tianyan://knowledge/），默认列出根目录。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
}

/// 委托子 Agent 参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DelegateToAgentParams {
    /// 子任务描述。
    pub task: String,
    /// 系统提示。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    /// 子 Agent 最大循环轮数（默认 200，范围 1-500）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<usize>,
    /// 委托整体超时（秒）。超时返回错误，子 Agent 循环被中断。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// 子 Agent 角色名（内置 researcher / editor / reviewer，或自定义角色；不确定用 suggest_role 查）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// 子 Agent 模型名（覆盖 role / 主 Agent 模型）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// 后台任务状态查询参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskStatusParams {
    /// 后台任务 ID（delegate_to_agent(background) 返回的 task_id）；缺省列出全部任务。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// 列表过滤（delegate | command；缺省全部）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// 查询范围：workspace（缺省，当前会话工作目录下）/ global（跨目录协调专用）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// 列表模式返回条数上限（默认 20，最大 100；仅列表模式生效）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// 后台任务取消参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TaskCancelParams {
    /// 后台任务 ID。
    pub task_id: String,
}

/// 自我检查参数（无参数 — Agent 自省查询内部指标）。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SelfCheckParams {}

/// 上下文状态参数（无参数 —— 查的是**当前会话**的上下文预算，会话由调用方确定）。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ContextStatusParams {}

/// 请求压缩上下文。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct CompressContextParams {
    /// 交接说明：接下来要做什么 / 已完成什么 / 注意什么（作为必须保留项进压缩摘要）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handoff: Option<String>,
}

/// 知识导入参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct KnowledgeIngestParams {
    /// 要导入的文件或目录路径。
    pub path: String,
    /// 可选的分类（如 technical, business, references, screenshots, photos, diagrams, code, data, projects, external）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}

/// Web 搜索参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WebSearchParams {
    /// 搜索查询词。
    pub query: String,
    /// 返回结果上限（默认 8，最大 20）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_results: Option<usize>,
}

/// Web 抓取参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct WebFetchParams {
    /// 目标 URL（仅 http/https；本地/内网地址被拒绝）。
    pub url: String,
    /// 返回内容字符上限（默认 50000，范围 500-200000）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_chars: Option<usize>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read_file_params_schema() {
        let def = crate::model::FunctionDefinition::from_schema::<ReadFileParams>(
            "read_file",
            "Read a file",
        );
        assert_eq!(def.name, "read_file");
        assert!(def.parameters.get("properties").is_some());
    }

    #[test]
    fn test_ask_user_params_single_shape() {
        // 单一形态：questions 数组（单问题 = 长度 1）
        let params: AskUserParams = serde_json::from_str(
            r#"{"questions":[{"question":"确认吗？","options":["是","否"]}]}"#,
        )
        .unwrap();
        assert_eq!(params.questions.len(), 1);
        assert_eq!(params.questions[0].question, "确认吗？");
        assert_eq!(params.questions[0].options.as_ref().map(Vec::len), Some(2));

        // 判别力：旧「单问题快捷形态」（顶层 question）现在必须失败——
        // 该字段已移除，而 questions 为必填
        assert!(serde_json::from_str::<AskUserParams>(r#"{"question":"旧形态"}"#).is_err());
        // 判别力：旧富对象形态（[{label, description?}]）已淘汰——options 只收字符串
        assert!(serde_json::from_str::<AskUserParams>(
            r#"{"questions":[{"question":"确认吗？","options":[{"label":"是"}]}]}"#
        )
        .is_err());

        // 序列化只产出 questions
        let json = serde_json::to_string(&params).unwrap();
        assert!(json.starts_with(r#"{"questions":["#), "{json}");
    }
}

/// glob 查找文件参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct GlobParams {
    /// glob 模式（如 `**/*.rs`、`*.toml`）。
    pub pattern: String,
    /// 搜索根目录（默认当前工作目录）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// 列出目录条目参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ListDirParams {
    /// 目录路径。
    pub path: String,
    /// 分页偏移（0 起始，排序后应用）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
    /// 分页条数上限。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// 应用统一 diff 补丁参数（codex 风格 `*** Update File` 信封格式，可含多文件）。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ApplyPatchParams {
    /// 补丁文本（可能包含多个文件的补丁块）。
    pub patch: String,
}

/// 符号大纲提取参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SymbolOutlineParams {
    /// 源码文件路径。
    pub path: String,
}
/// 仓库结构地图参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RepoMapParams {
    /// 扫描根目录（相对路径按会话工作目录解析；缺省会话工作目录）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// 关键字：名称命中的符号优先排序（如 "session"——聚焦某模块的子图）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
    /// 骨架 token 预算（缺省 1000，上限 4000；约 4 字符/token）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<usize>,
    /// 是否包含测试文件（缺省 false：测试代码不进地图）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_tests: Option<bool>,
}

/// 执行统计查询参数（execution_stats；GEPA 数据层，ADR-017）。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExecutionStatsParams {
    /// 起始时间（RFC3339，如 2026-08-18T00:00:00Z；缺省 = 全部历史）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// 类别过滤：file_operation / code_operation / search_operation / test_operation / deploy_operation / analysis_operation / general_operation。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
}

/// 执行明细查询参数（execution_detail；GEPA 数据层，ADR-017）。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct ExecutionDetailParams {
    /// 起始时间（RFC3339；缺省 = 全部历史）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// 类别过滤。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// 最大返回条数（默认 20，上限 50）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

/// 角色委托统计查询参数（delegation_stats；GEPA 数据层，ADR-017）。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct DelegationStatsParams {
    /// 起始时间（RFC3339；缺省 = 全部历史）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
}

/// 会话回忆查询参数。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct SessionRecallParams {
    /// 回忆关键词（中文子串匹配，无需分词；至少 3 个字符）。
    pub query: String,
    /// 最大命中数（默认 3，上限 10）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    /// 每个命中附近的窗口半径（前后各 N 条消息，默认 2，上限 5）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub radius: Option<i64>,
    /// 只看最近 N 天的消息（缺省不限；用于"最近/这几天"类回忆）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_days: Option<u32>,
}

/// 记忆写入参数（remember：对话内即时写入，ADR-062）。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RememberParams {
    /// 类别：preference（用户偏好）/ fact（事实）/ decision（决策）。
    pub category: String,
    /// 主题键：这条记忆讲什么（同一件事用同一个 topic，同主题会改写既有条目）。
    pub topic: String,
    /// 正文。
    pub content: String,
    /// 结构化事实（至少一条）：subject｜predicate｜object。
    pub facts: Vec<RememberFact>,
    /// 依据：user（用户明确说过/要求记住，置信度 1.0）或 inferred（模型归纳，0.4，缺省）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub basis: Option<String>,
    /// 重要性（0.0–1.0，缺省 0.5）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub importance: Option<f32>,
    /// 可选条目 id（kebab-case 短名；缺省由 topic 派生）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

/// 一条结构化事实（remember 参数）。
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct RememberFact {
    /// 主体（能解析到一个实体名）。
    pub subject: String,
    /// 谓词：关系词表 id（constraint / preference / method / decision / rejected /
    /// definition / purpose / cause / result / state / location / depends_on / goal /
    /// source / attribute / alias）或中文别名；词表外会被拒收。
    pub predicate: String,
    /// 客体（值）。
    pub object: String,
}
