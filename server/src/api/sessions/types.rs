use serde::{Deserialize, Serialize};

use crate::api::shared::types::ChatMessage;
use tianyan::agent::RollbackOutcome;

/// 会话压缩响应。
#[derive(Debug, Serialize)]
pub struct CompressSessionResponse {
    /// 是否实际发生了压缩（消息不足 / token 未超阈值时为 false）。
    pub compressed: bool,
    /// 压缩生成的摘要消息（前端追加到消息流末尾；压缩未发生时省略）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<ChatMessage>,
}

/// 会话信息
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    /// 会话标识
    pub id: String,
    /// 会话标题
    pub title: String,
    /// 创建时间
    pub created_at: String,
    /// 更新时间
    pub updated_at: String,
    // 注：曾有 `message_count: u32`（列表上显示「N 条消息」）。旧 Web 端 2026-11
    // 退役后全仓无消费者，列表统计它要为此扫一遍消息表，故删除。需要条数请看
    // 详情接口（它本来加载整条链，`messages.len()` 是白给的）。
    #[serde(skip_serializing_if = "Option::is_none")]
    /// 会话首条请求的输入 token（≈ 系统前缀基线；前端「压缩后上下文」估算的取数点）
    pub first_request_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// 会话绑定的工作目录（工作区归属；None = 使用全局配置兜底）
    pub working_directory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// 会话元数据
    pub metadata: Option<SessionMetadata>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// 归档时间（RFC3339；None = 未归档，ADR-061）
    pub archived_at: Option<String>,
}

impl Session {
    /// 从核心会话构造 API 会话（列表/更新标题/更新工作区共用同一转换）。
    pub(crate) fn from_core(s: &tianyan::session::Session) -> Self {
        Self {
            id: s.session_id.clone(),
            title: s.title.clone().unwrap_or_else(|| "新对话".to_string()),
            created_at: s.created_at.to_rfc3339(),
            // 最后对话时间优先（会话不"结束"——ADR-027 时序链模型，
            // ended_at 恒为 None，此前回退 created_at 导致列表显示创建时间）；
            // 无消息时回退创建时间。
            updated_at: s
                .last_message_at
                .or(s.ended_at)
                .unwrap_or(s.created_at)
                .to_rfc3339(),
            first_request_tokens: s.first_request_tokens,
            working_directory: s.header.working_directory.clone(),
            metadata: Some(SessionMetadata {
                model: None,
                tags: None,
            }),
            archived_at: s.archived_at.map(|t| t.to_rfc3339()),
        }
    }
}

/// 会话元数据
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMetadata {
    #[serde(skip_serializing_if = "Option::is_none")]
    /// 使用的模型名称
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    /// 标签列表
    pub tags: Option<Vec<String>>,
}

/// 会话级模型选择响应（GET/PUT /sessions/{id}/model）。
#[derive(Debug, Serialize)]
pub struct SessionModelResponse {
    /// 当前会话级模型选择（None = 使用全局默认）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selection: Option<tianyan::session::types::SessionModelSelection>,
}

/// 设置会话级模型选择请求。
#[derive(Debug, Deserialize)]
pub struct UpdateSessionModelRequest {
    /// 提供商名（须已启用且包含该模型）。
    pub provider: String,
    /// 模型名。
    pub model: String,
    /// 思考强度档位（None/缺省 = off；非空时须在该模型声明的档位集合内）。
    #[serde(default)]
    pub thinking: Option<String>,
}

/// 列出会话响应
#[derive(Debug, Serialize)]
pub struct ListSessionsResponse {
    /// 会话列表
    pub sessions: Vec<Session>,
    /// 会话总数
    pub total: usize,
}

/// 列出会话的查询参数（ADR-061）。
#[derive(Debug, Deserialize)]
pub struct ListSessionsQuery {
    /// `true` = 「已归档」视图；缺省 = 主列表（不含归档会话）。
    #[serde(default)]
    pub archived: bool,
}

/// 归档 / 取消归档响应（ADR-061）。
#[derive(Debug, Serialize)]
pub struct ArchiveSessionResponse {
    /// 是否成功
    pub success: bool,
    /// 变更后的归档状态（`true` = 已归档）
    pub archived: bool,
}

/// 会话消息响应
#[derive(Debug, Serialize)]
pub struct SessionMessagesResponse {
    /// 会话标识
    pub session_id: String,
    /// 消息列表
    pub messages: Vec<ChatMessage>,
    /// 上滚游标（ADR-035 §8）：还有更早历史时 = 本页最早一条的 seq；否则 None。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_before_seq: Option<i64>,
    /// 是否还有更早历史（等价于 `next_before_seq.is_some()`，便于前端直读）。
    pub has_more: bool,
    /// 会话链尾 seq（分段对齐基准；无消息为 -1）。
    pub last_seq: i64,
    /// 本页各轮的产出物（打开会话时补历史；上滚加载更早分页时为空数组）。
    ///
    /// 每项按 `anchor_message_id`（本轮用户消息 id）对应到页内消息，前端据此把
    /// 产出物块挂到该轮末条消息下方。空数组 = 这一页没有任何文件变更。
    pub artifacts: Vec<tianyan::agent::TurnArtifacts>,
}

/// 会话消息查询参数（ADR-035 §8 分段加载；省略则按全量/最近一页语义由服务决定）。
#[derive(Debug, Clone, Deserialize)]
pub struct SessionMessagesQuery {
    /// 上滚游标：取 seq 严格小于该值的最近一页（省略 = 最近一页）。
    pub before_seq: Option<i64>,
    /// 分页**基准量**（默认 50，上限 200）：先取这么多条，再继续向前对齐到一条真
    /// user 为止。一页实际返回条数因此**一定 ≥ base**（除链头收束）。
    ///
    /// 刻意不叫 `limit`：它不是"最多返回几条"，而是"先往前取多少条作基准"。
    pub base: Option<usize>,
}

/// 会话详情响应
#[derive(Debug, Serialize)]
pub struct SessionDetail {
    /// 会话标识
    pub id: String,
    /// 会话标题
    pub title: String,
    /// 创建时间
    pub created_at: String,
    /// 更新时间
    pub updated_at: String,
    /// 消息列表
    pub messages: Vec<ChatMessage>,
}

/// 删除会话响应
#[derive(Debug, Serialize)]
pub struct DeleteSessionResponse {
    /// 是否成功
    pub success: bool,
    /// 响应消息
    pub message: String,
}

/// 更新标题请求
#[derive(Debug, Deserialize)]
pub struct UpdateTitleRequest {
    /// 新标题
    pub title: String,
}

impl UpdateTitleRequest {
    /// 验证请求参数
    pub fn validate(&self) -> Result<(), String> {
        let trimmed = self.title.trim();
        if trimmed.is_empty() {
            return Err("标题不能为空".to_string());
        }
        if trimmed.len() > 100 {
            return Err("标题长度不能超过 100 个字符".to_string());
        }
        Ok(())
    }
}

/// 更新会话工作目录请求（工作区归属；空串 = 清除绑定）。
#[derive(Debug, Deserialize)]
pub struct UpdateWorkspaceRequest {
    /// 新工作目录绝对路径（空串清除绑定）。
    pub working_directory: String,
}

impl UpdateWorkspaceRequest {
    /// 验证请求参数。
    pub fn validate(&self) -> Result<(), String> {
        if self.working_directory.trim().len() > 4096 {
            return Err("工作目录路径过长".to_string());
        }
        Ok(())
    }
}

/// 删除消息请求 —— 删除指定消息及其后的所有消息。
///
/// 按消息 ID 定位（前端展示列表经合并/过滤后与服务端消息列表索引错位，
/// 数字索引不可靠；ID 是两端共享的稳定键）。
#[derive(Debug, Deserialize)]
pub struct DeleteMessageRequest {
    /// 要删除的消息 ID（该消息及其后的消息都会被删除）。
    pub message_id: String,
    /// 客户端生成的幂等键（ADR-041）：双击 / 网络重试携带同一 `operation_id`
    /// 时只执行一次（重放既有结果）；缺省 = 非幂等（向后兼容旧前端）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
}

/// 回退（删除消息）响应：剩余消息 + 回退结果（ADR-040）。
///
/// `#[serde(flatten)]` 保持与旧响应**线格式兼容**——`SessionMessagesResponse` 的
/// 字段仍平铺在同一层（前端未声明 `rollback` 时按结构化类型忽略，零行为变化）。
#[derive(Debug, Serialize)]
pub struct DeleteMessageResponse {
    /// 剩余消息（前端直接替换本地状态）
    #[serde(flatten)]
    pub messages: SessionMessagesResponse,
    /// 回退结果：被截断消息数 / 恢复文件数 / 工作目录（`None` = 文件未回退）
    pub rollback: RollbackOutcome,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_session_serialization() {
        let session = Session {
            id: "test-123".to_string(),
            title: "测试会话".to_string(),
            created_at: "2026-02-20T10:00:00Z".to_string(),
            updated_at: "2026-02-20T10:30:00Z".to_string(),
            first_request_tokens: Some(15091),
            working_directory: None,
            metadata: None,
            archived_at: None,
        };
        let json = serde_json::to_string(&session).unwrap();
        assert!(json.contains("test-123"));
        assert!(json.contains("测试会话"));
        // 首条请求基线随列表下发（前端「压缩后占用」估算的取数点）
        assert!(json.contains("\"first_request_tokens\":15091"));
    }
}
