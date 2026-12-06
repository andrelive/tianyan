//! 天演智能体系统的会话管理。
//!
//! 持久化基于会话权威存储（ADR-018：`SessionStore`，SQLite 表为唯一真相，
//! 不经 VFS）。本模块负责会话业务语义：创建/加载（含 compression_marker
//! 截断与消息上限兜底）、元数据同步、全量重写、列表与删除。

use async_trait::async_trait;
use std::sync::Arc;

use crate::common::error::{Result, TianyanError};
use crate::common::types::{Message, MessageRole, StructuredMessage};

use super::store::SessionStore;
use super::types::Session;
use super::types::SessionHeader;

/// 会话管理操作 trait。
#[async_trait]
pub trait SessionManager: Send + Sync {
    /// 创建新会话并添加第一条消息。
    ///
    /// # 参数
    /// - `id`: 会话 ID
    /// - `message`: 第一条消息
    ///
    /// # 返回
    /// 创建后的会话
    async fn create_session(&self, id: &str, message: Message) -> Result<Session>;

    /// 带初始 header 创建会话：`working_directory` 等字段**与消息一次写入**。
    ///
    /// 为什么需要它（而不是 `create_session` + 事后 `update_header`）：两步写法会让
    /// 会话存在一个「已建但 header 还没补上」的中间态。会话列表按
    /// `working_directory` 分组（空串 = 「默认」组），任何恰好落在这个窗口里的刷新
    /// 都会把新会话归到「默认」工作区下面，过一会儿再刷新才回到用户选的目录——
    /// 用户实测就是这个现象（「新建后先出现在默认下面，不知道什么时候又回到
    /// tianyan」）。一次写入把窗口彻底消掉，与刷新时机无关。
    ///
    /// 默认实现退化为「先建再补」以兼容测试替身（它们不关心目录）；生产实现
    /// [`PersistentSessionManager`] 覆写为一次写入。
    async fn create_session_with_header(
        &self,
        id: &str,
        message: Message,
        header: SessionHeader,
    ) -> Result<Session> {
        let _ = header;
        self.create_session(id, message).await
    }

    /// 通过 ID 获取会话。
    async fn get_session(&self, id: &str) -> Result<Option<Session>>;

    /// 会话是否存在（轻量：持久化实现走 `EXISTS` 查询，不全量加载消息）。
    ///
    /// 默认实现委托 [`Self::get_session`]（测试桩可用）。
    async fn session_exists(&self, id: &str) -> Result<bool> {
        Ok(self.get_session(id).await?.is_some())
    }

    // ADR-039：破坏性写（`update_session` / `add_structured_message*` /
    // `rewrite_messages` / `delete_session`）**已从本 trait 移除**——写路径唯一入口
    // 是会话工作集（`SessionWorkingSet`：append / rewrite / update_header / delete），
    // 由 `WorkingSetRegistry` 持有 per-session 锁。trait 只保留读 + 创建，
    // 使「绕过工作集写库」在 **crate 外编译不过**（server 是独立 crate）。

    /// 取 seq 严格小于 `before_seq` 的**最近** `limit` 条（升序，带 seq）。
    ///
    /// 供分段加载（ADR-035 §8：前端上滚取更早历史）：「最近一页」由调用方传
    /// `before_seq = last_seq + 1` 表达。
    ///
    /// 默认实现走全量加载 + 切片（依赖 ADR-027 不变式：全量链按 seq 升序，
    /// 故位置即 seq）；持久化实现覆盖为区间查询（只扫目标区间）。
    async fn load_before(
        &self,
        session_id: &str,
        before_seq: i64,
        limit: usize,
    ) -> Result<Vec<(i64, StructuredMessage)>> {
        let messages = self
            .get_session(session_id)
            .await?
            .map(|s| s.messages)
            .unwrap_or_default();
        let end = (before_seq.max(0) as usize).min(messages.len());
        let start = end.saturating_sub(limit);
        Ok(messages[start..end]
            .iter()
            .enumerate()
            .map(|(i, m)| ((start + i) as i64, m.clone()))
            .collect())
    }

    /// 会话链尾 seq（无消息为 -1）。
    ///
    /// 默认实现走全量加载计数；持久化实现覆盖为 `MAX(seq)` 查询。
    async fn last_seq(&self, session_id: &str) -> Result<i64> {
        let count = self
            .get_session(session_id)
            .await?
            .map(|s| s.messages.len())
            .unwrap_or(0);
        Ok(count as i64 - 1)
    }
    /// 按**消息 ID** 定位其 seq（`None` = 该会话无此消息）。
    ///
    /// 回退 / 重做的锚点定位入口：锚点是消息 ID（数字位置会因前端合并过滤而
    /// 错位），此前只能 `get_session` 读整条链再线性找位置。
    ///
    /// 默认实现走全量加载（测试桩可用）；持久化实现覆盖为覆盖索引查询。
    async fn find_seq(&self, session_id: &str, message_id: &str) -> Result<Option<i64>> {
        Ok(self
            .get_session(session_id)
            .await?
            .and_then(|s| s.messages.iter().position(|m| m.id == message_id))
            .map(|i| i as i64))
    }
    /// 取会话**头部**（title / `working_directory` / injectable 快照等会话级状态）。
    ///
    /// 只读 `session_meta.header_json` 一列，**不加载消息链**。
    /// 默认实现委托 [`Self::get_session`]（测试桩可用）；持久化实现覆盖为单列查询。
    ///
    /// 为什么必须有它：调用方往往只要 header 里的**一个字段**（典型是
    /// `working_directory`）。用 `get_session` 会把整条链读出来逐条反序列化——
    /// 长会话实测 5571 条 / 15.3 MB，一次就多付约 190 ms，而这条路径在
    /// 「每轮捕获快照」与「回退」上都要走。
    async fn session_header(&self, id: &str) -> Result<Option<SessionHeader>> {
        Ok(self.get_session(id).await?.map(|s| s.header))
    }

    /// 取 `< before_seq` 的最近一条 `role=user` 消息 seq（`None` = 无更早用户消息）。
    ///
    /// 供分段加载的页边界对齐（user 对齐，ADR-035 §8 修订）：页从用户消息
    /// 起——工具调用与其结果不会被分页切开。默认实现走全量加载（依赖
    /// ADR-027 不变式：全量链按 seq 升序，位置即 seq）；持久化实现覆盖为
    /// `MAX(seq)` + role 过滤查询。
    async fn last_user_seq_before(&self, session_id: &str, before_seq: i64) -> Result<Option<i64>> {
        let messages = self
            .get_session(session_id)
            .await?
            .map(|s| s.messages)
            .unwrap_or_default();
        let end = (before_seq.max(0) as usize).min(messages.len());
        Ok(messages[..end]
            .iter()
            .rposition(|m| m.role == MessageRole::User)
            .map(|i| i as i64))
    }

    /// 列出所有会话（轻量元数据，不加载消息）。
    ///
    /// **不含消息条数**：那份统计只服务过已退役的 Web 端，留着要为此扫一遍消息表。
    /// 要条数请走 `get_session`（详情路径，那里本来就加载整条链）。
    async fn list_sessions(&self) -> Result<Vec<Session>>;

    /// 列出**已归档**会话（轻量元数据，不加载消息；ADR-061）。
    ///
    /// 默认实现返回空——测试替身不涉及归档语义；生产实现
    /// [`PersistentSessionManager`] 读 `session_meta.archived_at IS NOT NULL`。
    async fn list_archived_sessions(&self) -> Result<Vec<Session>> {
        Ok(Vec::new())
    }

    /// 归档 / 取消归档（幂等；ADR-061）。
    ///
    /// 默认实现返回 unsupported：归档是**会话生命周期**能力，不是每个实现都需要
    /// （测试替身只关心读写）。生产实现见 [`PersistentSessionManager`]。
    async fn set_session_archived(&self, session_id: &str, archived: bool) -> Result<()> {
        let _ = (session_id, archived);
        Err(TianyanError::Custom(
            "session: 当前会话管理器实现不支持归档".to_string(),
        ))
    }

    /// 归档「最后活动早于 `before_ms`」的主会话，返回本次归档的会话 ID。
    ///
    /// 默认实现空操作（同 [`Self::set_session_archived`] 的理由）。
    async fn archive_idle_sessions(&self, before_ms: i64) -> Result<Vec<String>> {
        let _ = before_ms;
        Ok(Vec::new())
    }

    /// 物理删除「归档早于 `before_ms`」的会话（含级联子会话），返回真正删掉的 ID。
    ///
    /// 默认实现空操作（同 [`Self::set_session_archived`] 的理由）。
    async fn purge_archived_sessions(&self, before_ms: i64) -> Result<Vec<String>> {
        let _ = before_ms;
        Ok(Vec::new())
    }
}

/// 轻量列表元数据 → 会话（不加载消息链；`list_sessions` 与
/// `list_archived_sessions` 共用同一映射，避免两个视图的字段口径漂移）。
fn session_from_meta(meta: crate::session::types::SessionMeta) -> Session {
    let mut session = Session::new(meta.session_id);
    session.created_at = meta.header.created_at.unwrap_or(session.created_at);
    session.title = meta.header.title.clone();
    session.ended_at = meta.header.ended_at;
    session.header = meta.header;
    session.first_request_tokens = meta.first_request_tokens;
    session.last_message_at = meta
        .last_message_at
        .map(|ts| chrono::DateTime::from_timestamp_millis(ts).unwrap_or(session.created_at));
    session.archived_at = meta
        .archived_at
        .and_then(chrono::DateTime::from_timestamp_millis);
    session
}

/// 基于会话权威存储（SQLite）的持久化会话管理器。
///
/// 按需加载，不维护内存缓存。
#[derive(Clone)]
pub struct PersistentSessionManager {
    store: Arc<SessionStore>,
}

impl PersistentSessionManager {
    /// 创建持久化会话管理器。
    pub fn new(store: Arc<SessionStore>) -> Self {
        Self { store }
    }

    /// 从会话权威存储加载会话。
    async fn load_session_from_store(&self, id: &str) -> Result<Option<Session>> {
        let Some((header, messages)) = self.store.load(id).await? else {
            return Ok(None);
        };

        let mut session = Session::new(id);
        // 从头部恢复会话元数据（title/ended_at 用户可见；created_at 缺省时
        // 保持 Session::new 的加载时刻）
        if let Some(created) = header.created_at {
            session.created_at = created;
        }
        session.title = header.title.clone();
        session.ended_at = header.ended_at;
        session.header = header;
        session.message_count = Some(messages.len());
        for msg in messages {
            session.push_message(msg);
        }

        Ok(Some(session))
    }
}

#[async_trait]
impl SessionManager for PersistentSessionManager {
    async fn create_session(&self, id: &str, message: Message) -> Result<Session> {
        self.create_session_with_header(id, message, SessionHeader::default())
            .await
    }

    async fn create_session_with_header(
        &self,
        id: &str,
        message: Message,
        mut header: SessionHeader,
    ) -> Result<Session> {
        // 全保真转换（StructuredMessage::from_message：图片等非文本内容不丢失）
        let sm = StructuredMessage::from_message(&message, id, None, None);
        let mut session = Session::new(id);
        session.push_message(sm.clone());

        // 先检查会话是否已存在，避免重复创建
        if self.store.exists(id).await? {
            return Err(TianyanError::conflict(format!(
                "会话存储错误：会话已存在：{}",
                id
            )));
        }

        // 会话级状态（created_at 固化；调用方传入的字段原样保留——`working_directory`
        // 就是这样与消息一次写入的，见 trait 上的 `create_session_with_header` 文档）
        header.created_at = header.created_at.or(Some(session.created_at));
        self.store.create(id, &header).await?;
        self.store.append_message(id, &sm).await?;

        Ok(session)
    }

    async fn get_session(&self, id: &str) -> Result<Option<Session>> {
        self.load_session_from_store(id).await
    }

    // ADR-039：破坏性写已移除（写路径唯一入口 = 会话工作集）；
    // `PersistentSessionManager` 只负责读 + 创建。

    /// 区间查询覆盖（只扫目标区间，不全量加载）。
    async fn load_before(
        &self,
        session_id: &str,
        before_seq: i64,
        limit: usize,
    ) -> Result<Vec<(i64, StructuredMessage)>> {
        Ok(self
            .store
            .load_before(session_id, before_seq, limit)
            .await?)
    }

    /// 最近用户消息 seq 覆盖（`MAX(seq)` + role 过滤，O(log n)，不全量加载）。
    async fn last_user_seq_before(&self, session_id: &str, before_seq: i64) -> Result<Option<i64>> {
        Ok(self
            .store
            .last_user_seq_before(session_id, before_seq)
            .await?)
    }

    /// `MAX(seq)` 覆盖（O(1)，不全量加载）。
    async fn last_seq(&self, session_id: &str) -> Result<i64> {
        Ok(self.store.last_seq(session_id).await?)
    }
    /// 覆盖索引查询（不回表、不读链）。
    async fn find_seq(&self, session_id: &str, message_id: &str) -> Result<Option<i64>> {
        Ok(self.store.find_seq(session_id, message_id).await?)
    }
    /// `SELECT header_json` 覆盖（只读一列，不加载消息）。
    async fn session_header(&self, id: &str) -> Result<Option<SessionHeader>> {
        Ok(self.store.header(id).await?)
    }

    /// `EXISTS` 覆盖（不全量加载消息）。
    async fn session_exists(&self, id: &str) -> Result<bool> {
        Ok(self.store.exists(id).await?)
    }

    async fn list_sessions(&self) -> Result<Vec<Session>> {
        let metas = self.store.list_meta().await?;
        Ok(metas.into_iter().map(session_from_meta).collect())
    }

    async fn list_archived_sessions(&self) -> Result<Vec<Session>> {
        let metas = self.store.list_archived_meta().await?;
        Ok(metas.into_iter().map(session_from_meta).collect())
    }

    async fn set_session_archived(&self, session_id: &str, archived: bool) -> Result<()> {
        self.store.set_archived(session_id, archived).await
    }

    async fn archive_idle_sessions(&self, before_ms: i64) -> Result<Vec<String>> {
        self.store.archive_idle_before(before_ms).await
    }

    async fn purge_archived_sessions(&self, before_ms: i64) -> Result<Vec<String>> {
        self.store.purge_archived_before(before_ms).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::common::types::{
        DetailedTokenUsage, InjectableContext, MessageRole, MessageTime, Part, PartTime,
    };
    use crate::db::Database;
    use chrono::Utc;

    /// ADR-039：破坏性写已不在 `SessionManager` trait 与 `PersistentSessionManager`
    /// 上（写路径唯一入口 = 会话工作集）。测试需要构造/清理会话状态时，直接经
    /// **权威存储**（`store` 为同模块私有字段，测试可见）。
    impl PersistentSessionManager {
        async fn test_append(&self, id: &str, msg: StructuredMessage) -> Result<()> {
            self.store.append_message(id, &msg).await?;
            Ok(())
        }
        async fn test_rewrite(&self, id: &str, messages: &[StructuredMessage]) -> Result<()> {
            let header = self.store.header(id).await?.unwrap_or_default();
            self.store.rewrite(id, &header, messages).await?;
            Ok(())
        }
        async fn test_update(&self, session: &Session) -> Result<()> {
            // 对齐旧 `update_session` 的字段映射（title/ended_at/created_at → header）
            let mut header = session.header.clone();
            header.created_at = Some(session.created_at);
            header.title = session.title.clone();
            header.ended_at = session.ended_at;
            self.store
                .update_header(&session.session_id, &header)
                .await?;
            Ok(())
        }
        async fn test_delete(&self, id: &str) -> Result<()> {
            self.store.delete(id).await?;
            Ok(())
        }
    }

    /// Helper：内存库 + 会话管理器。
    async fn make_manager() -> Arc<PersistentSessionManager> {
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = SessionStore::new(db).unwrap();
        Arc::new(PersistentSessionManager::new(store))
    }

    /// Helper to make a simple StructuredMessage.
    fn make_msg(
        id: &str,
        session_id: &str,
        role: MessageRole,
        text: &str,
        compression_marker: bool,
    ) -> StructuredMessage {
        let now = Utc::now().timestamp_millis();
        let mut parts = Vec::new();
        if !text.is_empty() {
            parts.push(Part::Text {
                text: text.to_string(),
                time: PartTime::default(),
            });
        }
        StructuredMessage {
            id: id.to_string(),
            parent_id: None,
            role,
            parts,
            tokens: DetailedTokenUsage::default(),
            cost: 0.0,
            model_id: None,
            time: MessageTime {
                created: now,
                completed: now,
            },
            session_id: session_id.to_string(),
            finish: None,
            compression_marker,
        }
    }

    #[tokio::test]
    async fn test_create_and_get_session_roundtrip() {
        let mgr = make_manager().await;

        let msg = Message::user("Hello");
        let session = mgr.create_session("test-1", msg).await.unwrap();

        assert_eq!(session.session_id, "test-1");
        assert_eq!(session.messages.len(), 1);
        assert_eq!(session.messages[0].role, MessageRole::User);

        let loaded = mgr.get_session("test-1").await.unwrap().unwrap();
        assert_eq!(loaded.session_id, "test-1");
        assert_eq!(loaded.messages.len(), 1);
    }

    /// 判别性：`create_session_with_header` 必须**一次写入**——建完立刻读，
    /// `working_directory` 就已经在，不需要任何事后 `update_header`。
    ///
    /// 为什么这条重要：会话列表按 `working_directory` 分组（空串 = 「默认」组）。
    /// 旧的两步写法（先 `create_session` 再 `update_header`）会让会话存在一个
    /// 「已建但目录为空」的窗口，落在窗口里的刷新会把新会话挂到「默认」工作区
    /// 下面，过一会儿才回到所选目录——用户实测到的就是它。
    ///
    /// 反向验证：把 `create_session_with_header` 的实现退回「忽略 header」，
    /// 下面两条断言都会失败（第一条即 `None != Some(...)`）。
    #[tokio::test]
    async fn test_create_session_with_header_binds_working_dir_in_one_write() {
        let mgr = make_manager().await;
        let dir = r"F:\work\git\tianyan";
        let header = SessionHeader {
            working_directory: Some(dir.to_string()),
            ..SessionHeader::default()
        };
        mgr.create_session_with_header("sess-wd", Message::user("你好"), header)
            .await
            .unwrap();

        // ① 立刻单条读：目录已在（没有任何 update_header 参与）
        let loaded = mgr.get_session("sess-wd").await.unwrap().unwrap();
        assert_eq!(
            loaded.header.working_directory.as_deref(),
            Some(dir),
            "建会话时就该带上工作目录"
        );

        // ② 立刻列表读：左栏分组直接用它，空值会被归到「默认」组
        let list = mgr.list_sessions().await.unwrap();
        let row = list
            .iter()
            .find(|s| s.session_id == "sess-wd")
            .expect("列表里应有刚建的会话");
        assert_eq!(
            row.header.working_directory.as_deref(),
            Some(dir),
            "列表里也必须立刻有目录，否则左栏会把新会话归到「默认」分组"
        );
    }

    #[tokio::test]
    async fn test_create_session_persists_image_parts() {
        // 回归保护：create_session 曾用 to_structured_message（仅写 Part::Text，
        // 静默丢弃 content_parts 图片）；修复后走 StructuredMessage::from_message
        // 全保真路径，首条消息的图片必须持久化为 Part::Image。
        let mgr = make_manager().await;
        let id = "test-img";

        let msg = Message::user_with_images("看图", vec!["data:image/png;base64,AAAA".to_string()]);
        mgr.create_session(id, msg).await.unwrap();

        let loaded = mgr.get_session(id).await.unwrap().unwrap();
        assert_eq!(loaded.messages.len(), 1);
        let parts = &loaded.messages[0].parts;
        assert!(
            parts.iter().any(|p| matches!(p, Part::Image { .. })),
            "首条消息的图片应持久化为 Part::Image，实际 parts: {:?}",
            parts
        );
        assert!(
            parts.iter().any(|p| matches!(p, Part::Text { .. })),
            "文本 part 应保留，实际 parts: {:?}",
            parts
        );
    }

    #[tokio::test]
    async fn test_get_nonexistent_session_returns_none() {
        let mgr = make_manager().await;
        let result = mgr.get_session("no-such").await.unwrap();
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn test_push_message_persists() {
        let mgr = make_manager().await;
        let id = "test-2";

        let msg = Message::user("Hi");
        mgr.create_session(id, msg).await.unwrap();

        let sm = make_msg(
            "assist-1",
            id,
            MessageRole::Assistant,
            "Hello there!",
            false,
        );
        mgr.test_append(id, sm).await.unwrap();

        let session = mgr.get_session(id).await.unwrap().unwrap();
        assert_eq!(
            session.messages.len(),
            2,
            "should have 2 messages after adding"
        );
        assert_eq!(session.messages[1].role, MessageRole::Assistant);
    }

    #[tokio::test]
    async fn test_compression_marker_truncation() {
        let mgr = make_manager().await;
        let id = "test-3";

        // 构造：marker 前 2 条 + marker + 后 2 条
        mgr.create_session(id, Message::user("m0")).await.unwrap();
        mgr.test_append(
            id,
            make_msg("m1", id, MessageRole::User, "old msg 1", false),
        )
        .await
        .unwrap();
        mgr.test_append(
            id,
            make_msg("m2", id, MessageRole::Assistant, "old reply 1", false),
        )
        .await
        .unwrap();
        mgr.test_append(id, make_msg("cmp", id, MessageRole::User, "summary", true))
            .await
            .unwrap();
        mgr.test_append(id, make_msg("m3", id, MessageRole::User, "recent 1", false))
            .await
            .unwrap();
        mgr.test_append(
            id,
            make_msg("m4", id, MessageRole::Assistant, "recent reply", false),
        )
        .await
        .unwrap();

        let session = mgr.get_session(id).await.unwrap().unwrap();

        // 存储层返回完整链（压缩点截断已移到组装层 assemble_context）：
        // 压缩点前的历史必须保留，回退/重做基于完整链操作。
        assert_eq!(
            session.messages.len(),
            6,
            "存储层应返回完整链（含压缩点前历史）"
        );
        assert!(
            session.messages[3].compression_marker,
            "压缩摘要消息应保留在链上"
        );
        assert_eq!(session.messages[4].id, "m3");
        assert_eq!(session.messages[5].id, "m4");
        assert_eq!(session.messages[0].role, MessageRole::User);
        assert_eq!(session.messages[1].id, "m1");
        assert_eq!(session.messages[2].id, "m2");
    }

    #[tokio::test]
    async fn test_list_sessions() {
        let mgr = make_manager().await;

        for id in &["s-a", "s-b"] {
            mgr.create_session(id, Message::user("start"))
                .await
                .unwrap();
        }
        // s-b 追加一条：验证「列表不加载消息、也不统计条数」
        mgr.test_append(
            "s-b",
            make_msg("m2", "s-b", MessageRole::Assistant, "reply", false),
        )
        .await
        .unwrap();

        let sessions = mgr.list_sessions().await.unwrap();
        assert_eq!(sessions.len(), 2);
        let b = sessions.iter().find(|s| s.session_id == "s-b").unwrap();
        // 列表**不再统计条数**（无消费者，见 `list_meta` 的说明）：None = 未统计，
        // 与「0 条的会话」区分得开。要条数请看详情接口。
        assert_eq!(
            b.message_count, None,
            "轻量列表不再预填消息数（详情接口才有）"
        );
        assert!(b.messages.is_empty(), "轻量列表不加载消息");
    }

    #[tokio::test]
    async fn test_delete_session() {
        let mgr = make_manager().await;
        let id = "test-del";

        mgr.create_session(id, Message::user("bye")).await.unwrap();

        mgr.test_delete(id).await.unwrap();
        let result = mgr.get_session(id).await.unwrap();
        assert!(result.is_none(), "session should be gone after delete");
    }

    #[tokio::test]
    async fn test_injectable_snapshot_roundtrip() {
        // 回归保护：注入上下文快照随会话持久化（session_meta.header_json）——
        // 写入后重启（重新 load）应恢复同一份前缀内容，不重新检索。
        let mgr = make_manager().await;
        let id = "test-snap";

        mgr.create_session(id, Message::user("Hello"))
            .await
            .unwrap();

        let mut session = mgr.get_session(id).await.unwrap().unwrap();
        assert!(
            session.header.injectable_snapshot.is_none(),
            "新会话不应有快照"
        );
        session.header.injectable_snapshot = Some(InjectableContext {
            soul: "测试人格".to_string(),
            rules_and_experiences: vec!["先读后写".to_string()],
            ..Default::default()
        });
        mgr.test_update(&session).await.unwrap();

        // 模拟重启：重新加载
        let loaded = mgr.get_session(id).await.unwrap().unwrap();
        let snap = loaded.header.injectable_snapshot.unwrap();
        assert_eq!(snap.soul, "测试人格");
        assert_eq!(snap.rules_and_experiences, vec!["先读后写".to_string()]);
        // 消息不丢失
        assert_eq!(loaded.messages.len(), 1);
    }

    #[tokio::test]
    async fn test_rewrite_messages_preserves_header() {
        // 回归保护：全量重写消息（会话编辑/清空）必须保留会话头部快照。
        let mgr = make_manager().await;
        let id = "test-rewrite";

        mgr.create_session(id, Message::user("Hello"))
            .await
            .unwrap();

        let mut session = mgr.get_session(id).await.unwrap().unwrap();
        session.header.injectable_snapshot = Some(InjectableContext {
            soul: "快照人格".to_string(),
            ..Default::default()
        });
        mgr.test_update(&session).await.unwrap();

        // 全量重写消息
        let new_msgs = vec![make_msg("n1", id, MessageRole::User, "新的消息", false)];
        mgr.test_rewrite(id, &new_msgs).await.unwrap();

        let loaded = mgr.get_session(id).await.unwrap().unwrap();
        assert_eq!(
            loaded.header.injectable_snapshot.unwrap().soul,
            "快照人格",
            "重写消息不得丢失会话头部快照"
        );
        assert_eq!(loaded.messages.len(), 1);
        assert_eq!(loaded.messages[0].id, "n1");
    }

    #[tokio::test]
    async fn test_session_metadata_roundtrip() {
        // 回归保护：会话元数据（created_at / title / ended_at）持久化于
        // session_meta.header_json——重启（重新 load）后恢复，不再只写不读。
        let mgr = make_manager().await;
        let id = "test-meta";

        mgr.create_session(id, Message::user("Hello"))
            .await
            .unwrap();
        let original_created_at = mgr.get_session(id).await.unwrap().unwrap().created_at;

        let mut session = mgr.get_session(id).await.unwrap().unwrap();
        session.title = Some("我的标题".to_string());
        session.end();
        mgr.test_update(&session).await.unwrap();

        // 模拟重启：重新加载
        let loaded = mgr.get_session(id).await.unwrap().unwrap();
        assert_eq!(
            loaded.title.as_deref(),
            Some("我的标题"),
            "标题应持久化恢复"
        );
        assert_eq!(
            loaded.created_at, original_created_at,
            "created_at 不应随加载漂移"
        );
        assert_eq!(loaded.ended_at, session.ended_at, "ended_at 应持久化恢复");
        assert_eq!(loaded.messages.len(), 1);
    }

    // ── ADR-014 错误分类 ─────────────────────────────────────────

    #[tokio::test]
    async fn test_create_duplicate_session_is_conflict() {
        let mgr = make_manager().await;
        let id = "dup-1";

        let msg = Message::user("Hello");
        mgr.create_session(id, msg.clone()).await.unwrap();

        let err = mgr.create_session(id, msg).await.unwrap_err();
        assert!(err.is_conflict(), "重复创建应分类为冲突：{err}");
    }

    #[tokio::test]
    async fn test_update_missing_session_is_not_found() {
        let mgr = make_manager().await;
        let session = Session::new("no-such");

        let err = mgr.test_update(&session).await.unwrap_err();
        assert!(err.is_not_found(), "更新缺失会话应分类为未找到：{err}");
    }

    // ADR-039：`delete_session` / `rewrite_messages` 已不在管理器上（写路径唯一
    // 入口 = 会话工作集），其「缺失会话 → not_found」断言随之迁移：
    // 存在性检查在调用方（如 `SessionService::delete_session` 的存在性前置）完成。

    #[tokio::test]
    async fn test_empty_message_persists_and_loads() {
        // 回归保护：纯图片/空正文消息必须完整持久化（content_parts 全保真）。
        let mgr = make_manager().await;
        let id = "test-empty";

        mgr.create_session(id, Message::user("start"))
            .await
            .unwrap();
        let empty = make_msg("empty-1", id, MessageRole::User, "", false);
        mgr.test_append(id, empty).await.unwrap();

        let loaded = mgr.get_session(id).await.unwrap().unwrap();
        assert_eq!(loaded.messages.len(), 2);
        assert_eq!(loaded.messages[1].id, "empty-1");
        assert!(
            loaded.messages[1].parts.is_empty(),
            "空正文消息的 parts 应为空"
        );
    }

    /// `session_header` 必须**只读 header 一列**，不加载消息链。
    ///
    /// 判据用「**消息条数**」放大差异：全链读的成本主体是逐条的结构化反序列化
    /// （实测 5571 条 15.3 MB 需 ~190 ms），而 header 查询只是一次单行 `SELECT`。
    /// 单个超大字符串反而不行——8 MB 纯文本的解析快到测不出差别（踩过）。
    ///
    /// 反向注入：删掉 `session_header` 的覆盖实现（退回默认的 `get_session` 全量
    /// 实现）→ 耗时立刻跳到全链量级，断言变红。
    #[tokio::test]
    async fn test_session_header_does_not_load_message_chain() {
        let mgr = make_manager().await;
        let id = "test-header-only";
        let header = SessionHeader {
            working_directory: Some("F:\\digital-brain".to_string()),
            ..Default::default()
        };
        mgr.create_session_with_header(id, Message::user("start"), header)
            .await
            .unwrap();
        // 3000 条普通消息：全链读要逐条反序列化
        let messages: Vec<StructuredMessage> = (0..3000)
            .map(|i| {
                make_msg(
                    &format!("m{i}"),
                    id,
                    MessageRole::User,
                    "一条普通长度的消息内容，用来放大逐条解析的固定开销",
                    false,
                )
            })
            .collect();
        mgr.test_rewrite(id, &messages).await.unwrap();

        let t = std::time::Instant::now();
        let got = mgr
            .session_header(id)
            .await
            .unwrap()
            .expect("header 应可读");
        let fast = t.elapsed();

        let t = std::time::Instant::now();
        let full = mgr.get_session(id).await.unwrap().expect("会话应可读");
        let slow = t.elapsed();

        assert_eq!(
            got.working_directory,
            Some("F:\\digital-brain".to_string()),
            "header 取值必须与全量读一致"
        );
        assert_eq!(
            got.working_directory, full.header.working_directory,
            "两条路径的 header 必须一致（覆盖实现不得漂移）"
        );
        println!("session_header={fast:?}  get_session={slow:?}");
        // 用**比例**判据：正常情况差 150 倍以上；一旦退回全量读，两者就同量级。
        // 绝对值阈值不可靠（内存库 + 热页缓存下全链读也只要几毫秒）。
        assert!(
            fast.as_micros().saturating_mul(20) < slow.as_micros(),
            "session_header({fast:?}) 应比全链读({slow:?}) 快一个量级以上——差这么少说明它退回了全量读"
        );
    }
}
