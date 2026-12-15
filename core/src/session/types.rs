//! 天演智能体系统的会话类型定义。
//!
//! 本模块定义会话相关的核心数据结构。

use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::common::types::{InjectableContext, StructuredMessage, TianyanUri};

/// 会话 JSONL 首行的会话级状态头部。
///
/// 与消息行区分：`session_header` 标记恒为 1；解析时据此识别头部行
/// （StructuredMessage 不含该字段，天然互斥）。旧格式会话（首行即消息）
/// 兼容加载，仅在下次重写时补齐头部。
///
/// 承载两类会话级状态：
/// - `injectable_snapshot`（soul/rules/memories 前缀快照）：前缀内容随会话
///   固化——重启后旧会话沿用同一份快照，不重新检索，保证前缀内容与重启前
///   一致（prompt 缓存不失效、语义不漂移）；仅在会话首次加载（无快照）与
///   压缩点（会话转换）更新。
/// - 会话元数据（`created_at` / `title` / `ended_at` / `working_directory`）：
///   会话身份字段的唯一持久化 home（此前写入 VFS custom metadata 只写不读，
///   重启即丢）。新增字段均为 `Option`（serde 缺省为 None），旧头部与新头部
///   双向兼容。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionHeader {
    /// 头部标记（恒为 1；用于与消息行区分）。
    pub session_header: Option<u8>,
    /// 注入上下文快照（首次加载时固化，压缩点刷新）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub injectable_snapshot: Option<InjectableContext>,
    /// 会话创建时间（RFC3339；旧会话缺省时回退加载时刻）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<DateTime<Utc>>,
    /// 会话标题（重启后恢复；旧会话缺省为 None）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// 会话结束时间（已结束会话重启后恢复；缺省为 None）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<DateTime<Utc>>,
    /// 会话绑定的工作目录（工作区归属：会话的父级分组；缺省 None = 使用
    /// 全局 [agent] working_directory 配置兜底）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub working_directory: Option<String>,
    /// 父会话 ID（ADR-026：子智能体会话关联主会话；None = 主会话）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    /// 会话类型（ADR-026：子智能体会话为 "delegate"；None = 主会话）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// 子智能体角色名（ADR-026：delegate 会话的角色；None = 主会话）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// 会话级模型选择（None = 使用全局默认；见 [`SessionModelSelection`]）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<SessionModelSelection>,
}

impl Default for SessionHeader {
    fn default() -> Self {
        Self {
            session_header: Some(Self::MARKER),
            injectable_snapshot: None,
            created_at: None,
            title: None,
            ended_at: None,
            working_directory: None,
            parent_session_id: None,
            kind: None,
            role: None,
            model_selection: None,
        }
    }
}

impl SessionHeader {
    /// 头部标记值。
    pub const MARKER: u8 = 1;

    /// 判断该 JSONL 行是否为会话头部行。
    pub fn parse_line(line: &str) -> Option<Self> {
        serde_json::from_str::<SessionHeader>(line)
            .ok()
            .filter(|h| h.session_header == Some(Self::MARKER))
    }

    /// 是否为空头部（无任何快照载荷）。
    pub fn is_empty(&self) -> bool {
        self.injectable_snapshot.is_none()
    }
}

/// 会话级模型选择（会话元数据的一部分；仅覆盖本会话的默认路由）。
///
/// 语义（对齐 DSH 的 Session-local model selection）：
/// - `provider` + `model` 必须成对给出（跨 provider 同名模型的精确引用）；
/// - `thinking` 为思考强度档位（`None` = off/未设置——"关闭"是一等状态）；
/// - 未设置（`None`）的会话回落到全局默认（`models.preferences.chat`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionModelSelection {
    /// 提供商名（须为已启用且包含该模型）。
    pub provider: String,
    /// 模型名。
    pub model: String,
    /// 思考强度档位（None = off/未设置）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
}

/// 本轮实际生效的模型选择（= 会话头 `model_selection`，或会话头缺失时的默认
/// 回落）。字段语义与 [`SessionModelSelection`] 一致，只是 `provider` 允许为空
/// （会话头缺失回落默认时，由 AgentLoop 的默认路由兜底）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedModelSelection {
    /// 路由用的提供商（`None` = 未指定，由 AgentLoop 默认路由兜底）。
    pub provider: Option<String>,
    /// 模型名。
    pub model: String,
    /// 思考强度档位（`None` = 不附加思考参数）。
    pub thinking: Option<String>,
}

/// 归一思考强度值：`None` / 空串 / `"off"` → `None`（不附加思考参数），其余去首尾空白保留。
///
/// **唯一口径**：chat 请求落会话头、`PUT /sessions/{id}/model` 都走这里。
pub fn normalize_thinking(thinking: Option<&str>) -> Option<String> {
    thinking
        .map(str::trim)
        .filter(|t| !t.is_empty() && *t != "off")
        .map(str::to_string)
}

/// 校验并归一一份「会话级模型选择」——**唯一校验口径**
/// （chat 请求落会话头、`PUT /sessions/{id}/model` 共用）。
///
/// 规则（前端的模型下拉列表就是从同一份配置渲染的，正常不会撞到这些错）：
/// - `provider` 必须存在且已启用；
/// - `model` 必须属于该 provider（跨 provider 同名模型按 provider 消歧）；
/// - `thinking` 归一后若非 `None`，必须在该模型声明的 `reasoning_efforts` 档位里。
///
/// 不合法 → `invalid_input`（server 侧映射 400）。返回的 `SessionModelSelection`
/// 就是可以直接写会话头 / 用于路由的那一份。
pub fn validate_model_selection(
    config: &crate::config::TianyanConfig,
    provider: &str,
    model: &str,
    thinking: Option<&str>,
) -> crate::common::error::Result<SessionModelSelection> {
    use crate::common::error::TianyanError;
    let provider_name = provider.trim();
    let model_name = model.trim();
    if provider_name.is_empty() || model_name.is_empty() {
        return Err(TianyanError::invalid_input(
            "会话级模型选择：provider 与 model 不能为空",
        ));
    }
    let provider_cfg = config
        .models
        .providers
        .iter()
        .find(|p| p.name == provider_name && p.enabled)
        .ok_or_else(|| {
            TianyanError::invalid_input(format!("提供商不存在或未启用：{provider_name}"))
        })?;
    let entry = provider_cfg
        .models
        .iter()
        .find(|m| m.name == model_name)
        .ok_or_else(|| {
            TianyanError::invalid_input(format!(
                "提供商 '{provider_name}' 中未找到模型 '{model_name}'"
            ))
        })?;
    let thinking = normalize_thinking(thinking);
    if let Some(t) = &thinking {
        let declared = entry.reasoning_efforts.as_deref().unwrap_or(&[]);
        if !declared.iter().any(|e| e == t) {
            return Err(TianyanError::invalid_input(format!(
                "模型 '{model_name}' 不支持思考档位 '{t}'（声明：{declared:?}）"
            )));
        }
    }
    Ok(SessionModelSelection {
        provider: provider_name.to_string(),
        model: model_name.to_string(),
        thinking,
    })
}

#[cfg(test)]
mod model_selection_tests {
    use super::*;

    fn cfg() -> crate::config::TianyanConfig {
        let mut config = crate::config::TianyanConfig::default();
        let provider: crate::config::ProviderConfig = serde_json::from_value(serde_json::json!({
            "name": "ollama",
            "endpoint": "http://localhost:11434",
            "enabled": true,
            "models": [
                { "name": "glm", "reasoning_efforts": ["low", "high", "max"] },
                { "name": "plain" }
            ]
        }))
        .expect("构造测试 provider");
        config.models.providers.push(provider);
        let disabled: crate::config::ProviderConfig = serde_json::from_value(serde_json::json!({
            "name": "offline",
            "endpoint": "http://localhost:1",
            "enabled": false,
            "models": [{ "name": "glm" }]
        }))
        .expect("构造禁用 provider");
        config.models.providers.push(disabled);
        config
    }

    #[test]
    fn valid_selection_is_normalized() {
        let c = cfg();
        let s = validate_model_selection(&c, "ollama", "glm", Some("max")).unwrap();
        assert_eq!(s.provider, "ollama");
        assert_eq!(s.model, "glm");
        assert_eq!(s.thinking.as_deref(), Some("max"));

        // off / 空串 / 空白 一律归一成 None（「不附加思考参数」）
        for v in [Some("off"), Some(""), Some("  "), None] {
            let s = validate_model_selection(&c, "ollama", "glm", v).unwrap();
            assert_eq!(s.thinking, None, "thinking 归一：{v:?}");
        }
    }

    #[test]
    fn rejects_unknown_or_disabled_provider_and_unknown_model() {
        let c = cfg();
        assert!(
            validate_model_selection(&c, "nope", "glm", None)
                .unwrap_err()
                .is_invalid_input(),
            "不存在的 provider 应拒"
        );
        assert!(
            validate_model_selection(&c, "offline", "glm", None)
                .unwrap_err()
                .is_invalid_input(),
            "未启用的 provider 应拒"
        );
        assert!(
            validate_model_selection(&c, "ollama", "nope", None)
                .unwrap_err()
                .is_invalid_input(),
            "provider 下不存在的模型应拒"
        );
    }

    #[test]
    fn rejects_undeclared_thinking_effort() {
        let c = cfg();
        assert!(
            validate_model_selection(&c, "ollama", "glm", Some("ultra"))
                .unwrap_err()
                .is_invalid_input(),
            "未声明的档位应拒"
        );
        assert!(
            validate_model_selection(&c, "ollama", "plain", Some("high"))
                .unwrap_err()
                .is_invalid_input(),
            "不支持思考的模型带了档位应拒"
        );
        assert!(
            validate_model_selection(&c, "ollama", "plain", None).is_ok(),
            "无思考模型 + 默认档位应放行"
        );
    }
}

/// 解析会话 JSONL 文本中的消息行。
///
/// 跳过首行 SessionHeader（`SessionHeader::parse_line` 识别的行）与空行，
/// 解析失败的行静默跳过。**JSONL 格式知识（头部行 vs 消息行）的唯一收敛点**——
/// 消费方（会话加载、记忆提取水位线计数、消息溯源）不得自行解析格式内部。
///
/// 语义要点：返回值为「消息」数/列表，不含头部行——记忆提取水位线据此
/// 精确比较，不再出现旧版把头部行计入导致的差一问题。
pub fn parse_message_lines(jsonl: &str) -> Vec<StructuredMessage> {
    jsonl
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter(|l| SessionHeader::parse_line(l).is_none())
        .filter_map(|l| serde_json::from_str::<StructuredMessage>(l.trim()).ok())
        .collect()
}

/// 表示对话或交互的记忆会话。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    /// 唯一会话标识符。
    pub session_id: String,
    /// 会话创建时间戳。
    pub created_at: DateTime<Utc>,
    /// 会话结束时间戳（如果已结束）。
    pub ended_at: Option<DateTime<Utc>>,
    /// 最后一条消息时间戳（轻量列表时预填；None = 无消息或未加载）。
    #[serde(default)]
    pub last_message_at: Option<DateTime<Utc>>,
    /// 会话中的消息。
    pub messages: Vec<StructuredMessage>,
    /// 会话摘要（会话结束后生成）。
    pub summary: Option<String>,
    /// 会话标题（可选）。
    pub title: Option<String>,
    /// 会话级状态头部（存注入上下文快照 + 会话元数据；ADR-018 后存 session_meta 表）。
    #[serde(default)]
    pub header: SessionHeader,
    /// 消息数（轻量列表时预填；None = 未加载消息，按需经 get_session 获取）。
    #[serde(default)]
    pub message_count: Option<usize>,
    /// 会话首条请求的输入 token（轻量列表时预填；≈ 系统前缀基线，压缩后占用估算用）。
    #[serde(default)]
    pub first_request_tokens: Option<u64>,
    /// 归档时间（`None` = 未归档；ADR-061）。
    ///
    /// 归档会话不在主列表（`list_sessions`），只在归档视图
    /// （`list_archived_sessions`）出现；取消归档即恢复。
    #[serde(default)]
    pub archived_at: Option<DateTime<Utc>>,
}

impl Session {
    /// 使用给定 ID 创建新会话。
    pub fn new(session_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            created_at: Utc::now(),
            ended_at: None,
            last_message_at: None,
            messages: Vec::new(),
            summary: None,
            title: None,
            header: SessionHeader::default(),
            message_count: None,
            first_request_tokens: None,
            archived_at: None,
        }
    }

    /// 向会话添加结构化消息。
    pub fn push_message(&mut self, msg: StructuredMessage) {
        self.messages.push(msg);
    }

    /// 结束会话。
    pub fn end(&mut self) {
        self.ended_at = Some(Utc::now());
    }

    /// 检查会话是否已结束。
    pub fn is_ended(&self) -> bool {
        self.ended_at.is_some()
    }

    /// 获取会话持续时间（秒）。
    pub fn duration_seconds(&self) -> Option<i64> {
        self.ended_at
            .map(|end| (end - self.created_at).num_seconds())
    }

    /// 获取消息数量。
    pub fn message_count(&self) -> usize {
        self.messages.len()
    }

    /// 获取此会话的 URI。
    pub fn uri(&self) -> TianyanUri {
        TianyanUri::new(
            crate::common::types::ContextNamespace::Session,
            vec![self.session_id.clone()],
        )
    }

    /// 解析会话生效的工作目录：会话级绑定（header.working_directory）优先——
    /// 绑定的目录必须真实存在，否则视为未绑定；缺省回退 fallback（全局配置）。
    pub fn working_directory(&self, fallback: Option<&Path>) -> Option<PathBuf> {
        if let Some(wd) = self.header.working_directory.as_deref() {
            let p = PathBuf::from(wd);
            if p.is_dir() {
                return Some(p);
            }
        }
        fallback.map(Path::to_path_buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::{DetailedTokenUsage, MessageRole, MessageTime, Part, PartTime};

    #[test]
    fn test_session_creation() {
        let session = Session::new("test-session");
        assert_eq!(session.session_id, "test-session");
        assert!(!session.is_ended());
        assert_eq!(session.message_count(), 0);
    }

    #[test]
    fn test_session_messages() {
        let mut session = Session::new("test-session");
        session.push_message(StructuredMessage {
            id: "msg_1".to_string(),
            parent_id: None,
            role: MessageRole::User,
            parts: vec![Part::Text {
                text: "你好".to_string(),
                time: PartTime::default(),
            }],
            tokens: DetailedTokenUsage::default(),
            cost: 0.0,
            model_id: None,
            time: MessageTime::default(),
            session_id: "test-session".to_string(),
            finish: None,
            compression_marker: false,
        });
        assert_eq!(session.message_count(), 1);
    }

    #[test]
    fn test_session_end() {
        let mut session = Session::new("test-session");
        session.end();
        assert!(session.is_ended());
        assert!(session.duration_seconds().is_some());
    }

    #[test]
    fn test_session_uri() {
        let session = Session::new("test-123");
        let uri = session.uri();
        assert_eq!(uri.to_string(), "tianyan://session/test-123");
    }

    /// 构造单条消息（测试辅助）。
    fn make_msg(id: &str) -> StructuredMessage {
        StructuredMessage {
            id: id.to_string(),
            parent_id: None,
            role: MessageRole::User,
            parts: vec![Part::Text {
                text: "hi".to_string(),
                time: PartTime::default(),
            }],
            tokens: DetailedTokenUsage::default(),
            cost: 0.0,
            model_id: None,
            time: MessageTime::default(),
            session_id: "s".to_string(),
            finish: None,
            compression_marker: false,
        }
    }

    #[test]
    fn test_parse_message_lines_skips_header_and_bad_lines() {
        // 头部行、坏行、空行均不得进入消息列表；返回值为真实消息数。
        let header = serde_json::to_string(&SessionHeader::default()).unwrap();
        let m1 = serde_json::to_string(&make_msg("m1")).unwrap();
        let m2 = serde_json::to_string(&make_msg("m2")).unwrap();
        let jsonl = format!("{header}\n{m1}\n不是 JSON 的坏行\n{m2}\n\n");

        let parsed = parse_message_lines(&jsonl);
        assert_eq!(parsed.len(), 2, "头部行/坏行/空行应被跳过");
        assert_eq!(parsed[0].id, "m1");
        assert_eq!(parsed[1].id, "m2");
    }

    #[test]
    fn test_working_directory_resolution() {
        // 会话绑定优先：绑定的目录存在时返回绑定值
        let dir = std::env::temp_dir();
        let mut session = Session::new("ws-test");
        session.header.working_directory = Some(dir.to_string_lossy().into_owned());
        let resolved = session.working_directory(Some(Path::new("C:/fallback")));
        assert_eq!(resolved, Some(dir.clone()));

        // 绑定目录不存在 → 视为未绑定，回退 fallback
        session.header.working_directory = Some("Z:/no-such-dir-xyz".to_string());
        let resolved = session.working_directory(Some(Path::new("C:/fallback")));
        assert_eq!(resolved, Some(PathBuf::from("C:/fallback")));

        // 未绑定 + 无 fallback → None
        session.header.working_directory = None;
        assert_eq!(session.working_directory(None), None);
    }

    #[test]
    fn test_session_header_working_directory_roundtrip() {
        // 新字段序列化/反序列化双向兼容：缺省不写盘，旧头部可加载
        let header = SessionHeader {
            working_directory: Some("D:/proj".to_string()),
            ..SessionHeader::default()
        };
        let json = serde_json::to_string(&header).unwrap();
        assert!(json.contains("working_directory"), "字段应序列化: {json}");
        let parsed: SessionHeader = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.working_directory.as_deref(), Some("D:/proj"));

        // 缺省值不序列化该字段（旧格式兼容）
        let default_json = serde_json::to_string(&SessionHeader::default()).unwrap();
        assert!(
            !default_json.contains("working_directory"),
            "缺省不应写盘: {default_json}"
        );
        // 旧头部 JSON（无该字段）可解析
        let legacy = r#"{"session_header":1,"created_at":"2026-01-01T00:00:00Z"}"#;
        let parsed: SessionHeader = serde_json::from_str(legacy).unwrap();
        assert_eq!(parsed.working_directory, None);
    }

    #[test]
    fn test_parse_message_lines_legacy_without_header() {
        // 旧格式（首行即消息，无 SessionHeader）：全部按消息解析
        let m1 = serde_json::to_string(&make_msg("m1")).unwrap();
        let m2 = serde_json::to_string(&make_msg("m2")).unwrap();
        let parsed = parse_message_lines(&format!("{m1}\n{m2}\n"));
        assert_eq!(parsed.len(), 2);
    }
}

/// 回忆窗口默认半径（命中前后各 N 条）。
///
/// 2026-09-29 输出治理：从 5 收紧为 2（默认窗口 11 条 → 5 条；工具层另有
/// 半径上限 5，见 `agent::tool_registry::evolution_ops`）。
pub const DEFAULT_WINDOW_RADIUS: i64 = 2;

/// 回忆命中（全文检索结果）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct RecallHit {
    /// 来源会话。
    pub session_id: String,
    /// 消息序号（会话内 0 起始）。
    pub seq: i64,
    /// 消息 ID。
    pub message_id: String,
    /// 消息角色。
    pub role: String,
    /// 文本内容（user/assistant）。
    pub text: String,
    /// 相关度（BM25 分数取负，越大越相关）。
    pub score: f64,
}

/// 回忆窗口消息。
#[derive(Debug, Clone, serde::Serialize)]
pub struct RecallMessage {
    /// 来源会话。
    pub session_id: String,
    /// 消息序号。
    pub seq: i64,
    /// 消息 ID。
    pub message_id: String,
    /// 消息角色。
    pub role: String,
    /// 文本内容（user/assistant）。
    pub text: String,
    /// 工具文本（截断要点）。
    pub tool_text: String,
    /// 消息时间（epoch 毫秒）。
    pub ts: i64,
}

/// 会话元数据（轻量列出，不加载消息）。
#[derive(Debug, Clone)]
pub struct SessionMeta {
    /// 会话 ID。
    pub session_id: String,
    /// 会话级头部（title/ended_at/injectable 快照）。
    pub header: SessionHeader,
    /// 会话创建时间（epoch 毫秒；缺省 0 = 未知，由调用方兜底）。
    pub created_at: i64,
    /// 最后一条消息时间（epoch 毫秒；None = 无消息）。
    pub last_message_at: Option<i64>,
    /// 会话首条请求的输入 token（`tokens.input`；≈ 系统前缀基线——前端「压缩后
    /// 上下文」估算的取数点，与分页加载窗口无关）。None = 无带用量消息。
    pub first_request_tokens: Option<u64>,
    /// 归档时间（epoch 毫秒；`None` = 未归档，ADR-061）。
    ///
    /// 归档 = 从主列表消失但数据完整保留的软删除窗口：可取消归档（置回 `None`），
    /// 归档满 `storage.session_delete_after_days` 天后由保留任务物理删除。
    pub archived_at: Option<i64>,
}
