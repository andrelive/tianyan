//! 会话权威存储（ADR-018：SQLite 表为唯一真相）。
//!
//! **SQL 收敛于本模块**（会话专属存储，ADR-018 例外）：消息/元数据/FTS 的
//! 数据访问直接实现于此（经共享的 Database 单连接）；通用 SQLite 设施
//! （门面/连接/schema）在 `db` 模块——`session → db` 单向，避免环。

use std::sync::Arc;

use crate::common::error::TianyanError;
use crate::common::types::{MessageRole, Part, StructuredMessage};
use crate::db::Database;
use crate::session::types::{SessionHeader, SessionMeta};
use rusqlite::OptionalExtension;

/// 会话权威存储（经 Database 单连接直接实现 SQL；ADR-018）。
#[derive(Clone)]
pub struct SessionStore {
    db: Arc<Database>,
}

/// 文本列截断上限（FTS 索引体积控制）。
const MAX_TEXT_CHARS: usize = 4000;
/// 工具文本截断上限（回忆/窗口展示保留要点）。
const MAX_TOOL_TEXT_CHARS: usize = 500;

/// 「可见」条件片段（回退水位，ADR-056）：`seq < <可见上界>`。
///
/// 回退不再物理删除消息——把 `visible_from_seq` 前移到锚点，锚点之后的行成为
/// 「待重做数据」：它们仍在表里（重做只是把水位移回 `NULL`，一行都不用搬回来），
/// 但**对一切读不可见**。
///
/// ⚠️ **所有读 `session_messages` 的 SQL 必须包含本条件**，且入参是 `session_id`
/// 的占位符（上界从同会话的 `session_meta` 取）。漏一处就会读到已回退的内容
/// （FTS 能搜到、会话列表 count 虚高），且这类错误是**静默**的。
/// `visible_from_seq IS NULL` = 全部可见（`COALESCE` 取 `i64::MAX` 作无穷上界）。
pub(crate) fn visible_cond(alias: &str) -> String {
    format!(
        "{alias}.seq < COALESCE((SELECT visible_from_seq FROM session_meta \
         WHERE session_id = {alias}.session_id), {})",
        i64::MAX
    )
}

/// 重算 `first_request_tokens` 的 SQL（可见区内**首条**带输入用量的 assistant）。
///
/// 基线是缓存列，`append` 首条固化、`rewrite` 按链重算——而回退 / 重做改变的是
/// 「可见区」：回退可能把基线所在行遮到水位之后（此时应降级为「未知」或更靠前的
/// 一条），重做又把它放回来。所以两个操作都在**同一事务**内跑本语句重算。
///
/// `ORDER BY seq LIMIT 1` 在 `(session_id, seq)` 唯一索引上**早期终止**：首条
/// assistant 通常即命中（只有「首条 assistant 没有用量」才多扫几条）；`json_valid`
/// 保护损坏行（与 `last_user_seq_before` 同一口径，避免 malformed JSON 让回退整体失败）。
fn recompute_first_request_tokens_sql() -> String {
    format!(
        "UPDATE session_meta SET first_request_tokens = ( \
           SELECT CASE WHEN json_valid(m.content_parts) \
                       THEN json_extract(m.content_parts, '$.tokens.input') END \
           FROM session_messages m \
           WHERE m.session_id = ?1 AND m.role = 'assistant' \
             AND m.seq < COALESCE((SELECT visible_from_seq FROM session_meta \
                                   WHERE session_id = ?1), {}) \
             AND CASE WHEN json_valid(m.content_parts) \
                      THEN json_extract(m.content_parts, '$.tokens.input') \
                      ELSE 0 END > 0 \
           ORDER BY m.seq LIMIT 1 \
         ) WHERE session_id = ?1",
        i64::MAX
    )
}

/// 从消息 parts 提取纯文本与工具文本：文本进正文与 FTS；工具调用/结果
/// 截断进 tool_text（回忆窗口/记忆提取保留要点）。空消息（纯图片等）双空。
fn extract_parts(msg: &StructuredMessage) -> (String, String) {
    let mut text = String::new();
    let mut tool_text = String::new();
    for part in &msg.parts {
        match part {
            Part::Text { text: t, .. } => {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(t);
            }
            Part::ToolCall {
                name, arguments, ..
            } => {
                if !tool_text.is_empty() {
                    tool_text.push('\n');
                }
                tool_text.push_str(&format!("[调用 {name}] {arguments}"));
            }
            Part::ToolResult { content, .. } => {
                if !tool_text.is_empty() {
                    tool_text.push('\n');
                }
                tool_text.push_str(&format!("[结果] {content}"));
            }
            Part::Reasoning { .. } | Part::Image { .. } => {}
        }
    }
    (
        crate::common::truncate::truncate_utf8_boundary(&text, MAX_TEXT_CHARS),
        crate::common::truncate::truncate_utf8_boundary(&tool_text, MAX_TOOL_TEXT_CHARS),
    )
}

/// SQLite 错误包装（带 session 前缀）。
/// 递归后代集合 CTE（T0-13）：从 `?1`（被删/被清会话）出发沿
/// `parent_session_id` 链收集**全部**后代（子/孙/…）。`UNION` 去重兼防环。
const DESCENDANT_CTE: &str = "WITH RECURSIVE descendants(session_id) AS (SELECT session_id FROM session_meta WHERE parent_session_id = ?1 UNION SELECT m.session_id FROM session_meta m JOIN descendants d ON m.parent_session_id = d.session_id) ";

fn sqlite_error(context: &str, e: rusqlite::Error) -> TianyanError {
    TianyanError::Custom(format!("session: session_store: {context}：{e}"))
}

/// 解析单行 `content_parts` JSON；损坏时记 warn 并返回 `None`（T1-17：
/// 单行损坏不废整个会话——调用方据返回值决定占位或跳过）。
fn parse_message_row(json: &str, session_id: &str, seq: i64) -> Option<StructuredMessage> {
    match serde_json::from_str::<StructuredMessage>(json) {
        Ok(msg) => Some(msg),
        Err(e) => {
            tracing::warn!(
                session_id,
                seq,
                error = %e,
                "session: session_store: 消息行损坏，已跳过"
            );
            None
        }
    }
}

impl SessionStore {
    /// 创建会话存储（共享 Database 单连接）。
    pub fn new(db: Arc<Database>) -> Result<Arc<Self>, TianyanError> {
        Ok(Arc::new(Self { db }))
    }

    /// 创建会话（写 `session_meta`；重复创建返回 conflict，ADR-014）。
    pub async fn create(
        &self,
        session_id: &str,
        header: &SessionHeader,
    ) -> Result<(), TianyanError> {
        let conn = self.db.lock().await;
        let header_json = serde_json::to_string(header).map_err(|e| {
            TianyanError::Custom(format!("session: session_store: 序列化错误：{e}"))
        })?;
        let created_at = header.created_at.map(|t| t.timestamp_millis()).unwrap_or(0);
        conn.execute(
            "INSERT INTO session_meta (session_id, header_json, created_at, parent_session_id) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![session_id, header_json, created_at, header.parent_session_id],
        )
        .map_err(|e| match e {
            rusqlite::Error::SqliteFailure(err, _)
                if err.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                TianyanError::conflict(format!("session: session_store: 会话已存在：{session_id}"))
            }
            e => sqlite_error("会话创建失败", e),
        })?;
        Ok(())
    }

    /// 追加一条消息：单事务内原子取号（MAX(seq)+1）并写入完整消息，
    /// text 非空时同步写 FTS（空正文/纯图片消息占 seq 但不进 FTS）。
    ///
    /// # Errors
    /// * SQLite 写入失败时返回 TianyanError（显式上抛，不吞错）。
    pub(crate) async fn append_message(
        &self,
        session_id: &str,
        msg: &StructuredMessage,
    ) -> Result<i64, TianyanError> {
        self.append_message_inner(session_id, msg, true).await
    }

    /// 追加消息但不写 FTS（ADR-026：子智能体会话——无"人"提供的信息，
    /// 不进回忆检索；FTS 索引不膨胀，session_recall 天然搜不到）。
    pub(crate) async fn append_message_no_fts(
        &self,
        session_id: &str,
        msg: &StructuredMessage,
    ) -> Result<i64, TianyanError> {
        self.append_message_inner(session_id, msg, false).await
    }

    /// 追加消息核心实现（index_fts 控制是否写 FTS 索引）。
    async fn append_message_inner(
        &self,
        session_id: &str,
        msg: &StructuredMessage,
        index_fts: bool,
    ) -> Result<i64, TianyanError> {
        let (text, tool_text) = extract_parts(msg);
        let content_parts = serde_json::to_string(msg).map_err(|e| {
            TianyanError::Custom(format!("session: session_store: 序列化错误：{e}"))
        })?;
        let mut conn = self.db.lock().await;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| sqlite_error("追加事务开启失败", e))?;
        // 会话必须已存在（显式 create）：此前 append 隐式重建 session_meta——
        // 向**已删除**会话的写入（级联删除后仍在跑的子代理 / 流式收尾 / 唤醒轮）
        // 会静默重建幽灵根会话（丢 parent、进主列表，且消息进 FTS 可被回忆）。
        // 拒绝写入并返回 not_found（调用方按"会话已消失"处理）。
        // 存在性 + 回退水位一次查询取回（`None` = 会话不存在，`Some(None)` = 全部可见）。
        let visible_from: Option<Option<i64>> = tx
            .query_row(
                "SELECT visible_from_seq FROM session_meta WHERE session_id = ?1",
                rusqlite::params![session_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()
            .map_err(|e| sqlite_error("会话元数据查询失败", e))?;
        let Some(visible_from) = visible_from else {
            return Err(TianyanError::not_found(format!(
                "session: session_store: 会话不存在（拒绝向已删除会话写入）：{session_id}"
            )));
        };
        // 有水位 = 上一次回退留下了待重做段：**一旦新消息落库，重做就不可能了**
        // （新消息要占的正是那段 seq），先物理清理再取号。
        //
        // 必须与取号/插入同一事务：崩在中途整体回滚 → 待重做段仍完整（不能出现
        // 「删了一半」的重做数据，那样重做会恢复出残缺会话）。
        if let Some(from) = visible_from {
            tx.execute(
                "DELETE FROM session_messages_fts WHERE rowid IN \
                 (SELECT id FROM session_messages WHERE session_id = ?1 AND seq >= ?2)",
                rusqlite::params![session_id, from],
            )
            .map_err(|e| sqlite_error("回退段 FTS 清理失败", e))?;
            tx.execute(
                "DELETE FROM session_messages WHERE session_id = ?1 AND seq >= ?2",
                rusqlite::params![session_id, from],
            )
            .map_err(|e| sqlite_error("回退段清理失败", e))?;
            tx.execute(
                "UPDATE session_meta SET visible_from_seq = NULL WHERE session_id = ?1",
                rusqlite::params![session_id],
            )
            .map_err(|e| sqlite_error("回退水位清理失败", e))?;
            // 基线行可能刚被删掉（回退遮到首条带用量的 assistant 之前）→ 重算
            tx.execute(
                &recompute_first_request_tokens_sql(),
                rusqlite::params![session_id],
            )
            .map_err(|e| sqlite_error("首条请求用量重算失败", e))?;
        }
        // 原子取号：同一事务/同一连接内串行，并发追加不会撞号
        let seq: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(seq), -1) + 1 FROM session_messages WHERE session_id = ?1",
                rusqlite::params![session_id],
                |r| r.get(0),
            )
            .map_err(|e| sqlite_error("消息序号分配失败", e))?;
        tx.execute(
            "INSERT INTO session_messages (session_id, seq, message_id, role, text, tool_text, tokens, ts, content_parts) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            rusqlite::params![
                session_id,
                seq,
                msg.id,
                msg.role.to_string(),
                text,
                tool_text,
                msg.tokens.total as i64,
                msg.time.created,
                content_parts,
            ],
        )
        .map_err(|e| sqlite_error("消息写入失败", e))?;
        if index_fts && !text.is_empty() {
            let rowid = tx.last_insert_rowid();
            tx.execute(
                "INSERT INTO session_messages_fts (rowid, text) VALUES (?1, ?2)",
                rusqlite::params![rowid, text],
            )
            .map_err(|e| sqlite_error("FTS 索引写入失败", e))?;
        }
        // `first_request_tokens` 缓存列：**首条**带输入用量的 assistant 落库时固化一次
        // （`IS NULL` 命中后不再写，幂等）。列表查询因此不必逐条解析 JSON 找它。
        if msg.role == MessageRole::Assistant && msg.tokens.input > 0 {
            tx.execute(
                "UPDATE session_meta SET first_request_tokens = ?2 \
                 WHERE session_id = ?1 AND first_request_tokens IS NULL",
                rusqlite::params![session_id, msg.tokens.input as i64],
            )
            .map_err(|e| sqlite_error("会话首条请求用量固化失败", e))?;
        }
        // ADR-026：刷新会话活跃时间（清理策略 B 的"最不活跃"判定依据）
        tx.execute(
            "UPDATE session_meta SET updated_at = datetime('now') WHERE session_id = ?1",
            rusqlite::params![session_id],
        )
        .map_err(|e| sqlite_error("会话活跃时间刷新失败", e))?;
        tx.commit()
            .map_err(|e| sqlite_error("追加事务提交失败", e))?;
        Ok(seq)
    }

    /// 加载会话：元数据 + 全量消息（按 seq 升序）。
    ///
    /// **逐行容错（T1-17）**：单行 `content_parts` 损坏不废整个会话——损坏行
    /// 以占位 system 消息顶替（保持「位置即 seq」不变式，ADR-027），并记 warn。
    ///
    /// # Errors
    /// * SQLite 查询失败时返回 TianyanError（行级 JSON 损坏不返回错误）。
    pub async fn load(
        &self,
        session_id: &str,
    ) -> Result<Option<(SessionHeader, Vec<StructuredMessage>)>, TianyanError> {
        let conn = self.db.lock().await;
        let header_json: Option<String> = match conn.query_row(
            "SELECT header_json FROM session_meta WHERE session_id = ?1",
            rusqlite::params![session_id],
            |r| r.get(0),
        ) {
            Ok(v) => Some(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(sqlite_error("会话元数据查询失败", e)),
        };
        let Some(header_json) = header_json else {
            return Ok(None);
        };
        let header: SessionHeader = serde_json::from_str(&header_json).unwrap_or_default();
        let sql = format!(
            "SELECT seq, content_parts FROM session_messages \
             WHERE session_id = ?1 AND {} ORDER BY seq",
            visible_cond("session_messages")
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| sqlite_error("消息查询准备失败", e))?;
        let rows = stmt
            .query_map(rusqlite::params![session_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| sqlite_error("消息查询执行失败", e))?;
        let mut messages = Vec::new();
        for row in rows {
            let (seq, json) = row.map_err(|e| sqlite_error("消息行读取失败", e))?;
            match parse_message_row(&json, session_id, seq) {
                Some(msg) => messages.push(msg),
                // 占位：保持「位置即 seq」不变式（ADR-027），损坏行不使链错位
                None => messages.push(StructuredMessage::system(
                    session_id,
                    format!("[会话存储：第 {seq} 条消息损坏，已跳过]"),
                )),
            }
        }
        Ok(Some((header, messages)))
    }

    /// 全量重写会话（**仅测试构造用**）：单事务内清 FTS + 清消息 + 重写 meta +
    /// 逐条写入（seq = 行号）。
    ///
    /// 生产路径已无调用者（ADR-056）：回退/重做走「移可见水位」（行不动，见
    /// [`Self::set_visible_from`] / [`Self::clear_visible_from`]），清空会话走
    /// [`Self::truncate_from`]。整表替换会重排 seq 并重建 FTS——正是水位方案要
    /// 消除的成本，因此降级为测试专用（构造任意链布局，含压缩点）。
    ///
    /// # Errors
    /// * SQLite 写入失败时返回 TianyanError。
    #[cfg(test)]
    pub(crate) async fn rewrite(
        &self,
        session_id: &str,
        header: &SessionHeader,
        messages: &[StructuredMessage],
    ) -> Result<(), TianyanError> {
        let header_json = serde_json::to_string(header).map_err(|e| {
            TianyanError::Custom(format!("session: session_store: 序列化错误：{e}"))
        })?;
        let created_at = header.created_at.map(|t| t.timestamp_millis()).unwrap_or(0);
        let mut conn = self.db.lock().await;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| sqlite_error("重写事务开启失败", e))?;
        tx.execute(
            "DELETE FROM session_messages_fts WHERE rowid IN              (SELECT id FROM session_messages WHERE session_id = ?1)",
            rusqlite::params![session_id],
        )
        .map_err(|e| sqlite_error("重写 FTS 清理失败", e))?;
        tx.execute(
            "DELETE FROM session_messages WHERE session_id = ?1",
            rusqlite::params![session_id],
        )
        .map_err(|e| sqlite_error("重写消息清理失败", e))?;
        tx.execute(
            "INSERT INTO session_meta (session_id, header_json, created_at, updated_at) VALUES (?1, ?2, ?3, datetime('now')) ON CONFLICT(session_id) DO UPDATE SET header_json = excluded.header_json, created_at = excluded.created_at, updated_at = excluded.updated_at",
            rusqlite::params![session_id, header_json, created_at],
        )
        .map_err(|e| sqlite_error("重写元数据失败", e))?;
        for (i, msg) in messages.iter().enumerate() {
            let (text, tool_text) = extract_parts(msg);
            let content_parts = serde_json::to_string(msg).map_err(|e| {
                TianyanError::Custom(format!("session: session_store: 序列化错误：{e}"))
            })?;
            tx.execute(
                "INSERT INTO session_messages (session_id, seq, message_id, role, text, tool_text, tokens, ts, content_parts) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                rusqlite::params![
                    session_id,
                    i as i64,
                    msg.id,
                    msg.role.to_string(),
                    text,
                    tool_text,
                    msg.tokens.total as i64,
                    msg.time.created,
                    content_parts,
                ],
            )
            .map_err(|e| sqlite_error("重写消息写入失败", e))?;
            if !text.is_empty() {
                let rowid = tx.last_insert_rowid();
                tx.execute(
                    "INSERT INTO session_messages_fts (rowid, text) VALUES (?1, ?2)",
                    rusqlite::params![rowid, text],
                )
                .map_err(|e| sqlite_error("重写 FTS 写入失败", e))?;
            }
        }
        // 重写后「首条带用量的 assistant」可能变了：`rewrite` 是**整表替换**，调用方
        // 给的新链可能已不含原来那条（回退 fallback 截到压缩点之前 / 清空会话
        // `rewrite(&[])`）→ 缓存列必须跟着重算。不重算的话空会话会残留旧基线。
        // 用入参的完整链在内存里扫一遍即可（零额外查询）。
        let first_input = messages
            .iter()
            .find(|m| m.role == MessageRole::Assistant && m.tokens.input > 0)
            .map(|m| m.tokens.input as i64);
        tx.execute(
            "UPDATE session_meta SET first_request_tokens = ?2 WHERE session_id = ?1",
            rusqlite::params![session_id, first_input],
        )
        .map_err(|e| sqlite_error("重写首条请求用量失败", e))?;
        tx.commit()
            .map_err(|e| sqlite_error("重写事务提交失败", e))?;
        Ok(())
    }

    /// 截断会话尾部（**只删** `seq >= from_seq` 的行，不重编号、不碰前面的消息）。
    ///
    /// 为什么不用 [`Self::rewrite`]：回退典型只截断尾部几条，而整表重写会把前面
    /// **全部消息删掉、逐条 `serde_json::to_string` 再插入**（连带 FTS 全删全插）——
    /// 实测 1300+ 条消息的会话一次回退 1186 ms，绝大部分耗在这里。`seq` 本就是
    /// 0..n-1 的顺序号，删尾部不影响前面的 seq，所以增量删除是安全的。
    ///
    /// # Errors
    /// * SQLite 删除或事务失败时返回 TianyanError。
    pub(crate) async fn truncate_from(
        &self,
        session_id: &str,
        from_seq: i64,
    ) -> Result<(), TianyanError> {
        let mut conn = self.db.lock().await;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| sqlite_error("截断事务开启失败", e))?;
        tx.execute(
            "DELETE FROM session_messages_fts WHERE rowid IN \
             (SELECT id FROM session_messages WHERE session_id = ?1 AND seq >= ?2)",
            rusqlite::params![session_id, from_seq],
        )
        .map_err(|e| sqlite_error("截断 FTS 清理失败", e))?;
        tx.execute(
            "DELETE FROM session_messages WHERE session_id = ?1 AND seq >= ?2",
            rusqlite::params![session_id, from_seq],
        )
        .map_err(|e| sqlite_error("截断消息清理失败", e))?;
        // 物理删除覆盖了待重做段（清空会话 / 彻底删）→ 水位失去意义，一并清空；
        // `visible_from < from_seq` 时删的是可见区尾部，水位保持（待重做段还在）。
        tx.execute(
            "UPDATE session_meta SET visible_from_seq = NULL \
             WHERE session_id = ?1 AND visible_from_seq IS NOT NULL AND visible_from_seq >= ?2",
            rusqlite::params![session_id, from_seq],
        )
        .map_err(|e| sqlite_error("回退水位清理失败", e))?;
        // 基线行可能刚被删掉（清空会话 → NULL）→ 重算
        tx.execute(
            &recompute_first_request_tokens_sql(),
            rusqlite::params![session_id],
        )
        .map_err(|e| sqlite_error("首条请求用量重算失败", e))?;
        tx.commit()
            .map_err(|e| sqlite_error("截断事务提交失败", e))?;
        Ok(())
    }

    /// 会话回退水位（`None` = 全部可见）。
    ///
    /// 非 `None` 表示「上一次回退留下了待重做段」：`seq >= 水位` 的行仍在表里，
    /// 但对一切读不可见；重做 = 把水位移回 `None`（[`Self::clear_visible_from`]），
    /// 新消息落库前先物理清理（[`Self::append_message`]）。
    ///
    /// # Errors
    /// * SQLite 查询失败时返回 TianyanError（会话不存在也返回 `None`）。
    pub async fn visible_from_seq(&self, session_id: &str) -> Result<Option<i64>, TianyanError> {
        let conn = self.db.lock().await;
        let value: Option<Option<i64>> = conn
            .query_row(
                "SELECT visible_from_seq FROM session_meta WHERE session_id = ?1",
                rusqlite::params![session_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()
            .map_err(|e| sqlite_error("回退水位查询失败", e))?;
        Ok(value.flatten())
    }

    /// 通知**已交付**水位（`None` = 尚未初始化）。
    ///
    /// 与 [`Self::visible_from_seq`] 无关，也与工作集的「读到哪」无关：它只回答
    /// 一个问题——「`seq <= notice_cursor` 的后台通知，已经汇总过了吗」。
    /// `NULL` 表示该会话早于本列引入：调用方按**库尾**初始化（从今天起算账），
    /// 而不是把历史通知全部重放。
    ///
    /// # Errors
    /// * SQLite 查询失败时返回 TianyanError（会话不存在也返回 `None`）。
    pub async fn notice_cursor(&self, session_id: &str) -> Result<Option<i64>, TianyanError> {
        let conn = self.db.lock().await;
        let value: Option<Option<i64>> = conn
            .query_row(
                "SELECT notice_cursor FROM session_meta WHERE session_id = ?1",
                rusqlite::params![session_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()
            .map_err(|e| sqlite_error("通知水位查询失败", e))?;
        Ok(value.flatten())
    }

    /// 前推通知水位（**单调**：`upto` 不大于现值时不写）。
    ///
    /// 调用点唯一：`WorkingSet::commit_notice_cursor`，即在**一轮成功收尾**时推进。
    /// 取消 / 失败**不得**调用——否则「注入之后、请求返回之前」的那条通知会被永久
    /// 当成已交付，正是 at-most-once 的丢消息通道（2026-12-14 复盘 §7.7）。
    ///
    /// # Errors
    /// * SQLite 更新失败时透传。
    pub(crate) async fn set_notice_cursor(
        &self,
        session_id: &str,
        upto: i64,
    ) -> Result<(), TianyanError> {
        let conn = self.db.lock().await;
        conn.execute(
            "UPDATE session_meta SET notice_cursor = MAX(COALESCE(notice_cursor, -1), ?2) \
             WHERE session_id = ?1",
            rusqlite::params![session_id, upto],
        )
        .map_err(|e| sqlite_error("通知水位更新失败", e))?;
        Ok(())
    }

    /// 回退：把可见水位前移到 `from_seq`——`seq >= from_seq` 的行从此**不可见**，
    /// 但**没有移回的入口**（重做子系统已移除，回退不可逆）。
    ///
    /// **单事务**完成三件事（这是数据销毁点，必须原子）：
    /// 1. 删掉**上一次**回退留下的不可见段——回退只叠一层：本次回退之后的不可见段
    ///    是「本次锚点 → 原可见尾」，旧的那层已没有回到路径。崩在此处会整体回滚，
    ///    旧段仍完整；
    /// 2. 前移水位；
    /// 3. 重算 `first_request_tokens`（基线行可能被遮到水位之后）。
    ///
    /// 调用方须先经 [`Self::find_seq`] 确认锚点可见（水位之后的锚点定位不到）。
    ///
    /// # Errors
    /// * 会话不存在 → `not_found`；SQLite 失败时透传。
    pub(crate) async fn set_visible_from(
        &self,
        session_id: &str,
        from_seq: i64,
    ) -> Result<(), TianyanError> {
        let mut conn = self.db.lock().await;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| sqlite_error("回退水位事务开启失败", e))?;
        // 旧待重做段 = 旧水位之后的行；无水位时 `COALESCE` 取 i64::MAX → 删不到东西
        let stale: String = format!(
            "seq >= COALESCE((SELECT visible_from_seq FROM session_meta \
             WHERE session_id = ?1), {})",
            i64::MAX
        );
        tx.execute(
            &format!(
                "DELETE FROM session_messages_fts WHERE rowid IN \
                 (SELECT id FROM session_messages WHERE session_id = ?1 AND {stale})"
            ),
            rusqlite::params![session_id],
        )
        .map_err(|e| sqlite_error("旧回退段 FTS 清理失败", e))?;
        tx.execute(
            &format!("DELETE FROM session_messages WHERE session_id = ?1 AND {stale}"),
            rusqlite::params![session_id],
        )
        .map_err(|e| sqlite_error("旧回退段清理失败", e))?;
        let changed = tx
            .execute(
                "UPDATE session_meta SET visible_from_seq = ?2 WHERE session_id = ?1",
                rusqlite::params![session_id, from_seq],
            )
            .map_err(|e| sqlite_error("回退水位写入失败", e))?;
        if changed == 0 {
            return Err(TianyanError::not_found(format!(
                "session: session_store: 会话未找到：{session_id}"
            )));
        }
        tx.execute(
            &recompute_first_request_tokens_sql(),
            rusqlite::params![session_id],
        )
        .map_err(|e| sqlite_error("首条请求用量重算失败", e))?;
        tx.commit()
            .map_err(|e| sqlite_error("回退水位事务提交失败", e))?;
        Ok(())
    }

    /// 把可见水位移回「全可见」，返回恢复的消息数（0 = 水位本就没前移过）。
    ///
    /// **产品路径不再调用**（重做子系统已移除，回退不可逆）：保留它是为了让水位
    /// 这门机制在生产侧之外仍然**双向可验证**——`set_visible_from` 与它互为逆操作，
    /// 只测前移不测移回，等于放弃「水位只是可见性开关、不损坏数据」这条不变量。
    ///
    /// 行从未离开表，所以这里**一行都不用搬**：索引、派生列、正文原样回来。
    ///
    /// # Errors
    /// * SQLite 失败时透传。
    #[cfg(test)]
    pub(crate) async fn clear_visible_from(&self, session_id: &str) -> Result<usize, TianyanError> {
        let mut conn = self.db.lock().await;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| sqlite_error("重做事务开启失败", e))?;
        let from: Option<i64> = tx
            .query_row(
                "SELECT visible_from_seq FROM session_meta WHERE session_id = ?1",
                rusqlite::params![session_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()
            .map_err(|e| sqlite_error("回退水位查询失败", e))?
            .flatten();
        let Some(from) = from else {
            return Ok(0);
        };
        let last: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(seq), -1) FROM session_messages WHERE session_id = ?1",
                rusqlite::params![session_id],
                |r| r.get(0),
            )
            .map_err(|e| sqlite_error("链尾查询失败", e))?;
        tx.execute(
            "UPDATE session_meta SET visible_from_seq = NULL WHERE session_id = ?1",
            rusqlite::params![session_id],
        )
        .map_err(|e| sqlite_error("回退水位清空失败", e))?;
        tx.execute(
            &recompute_first_request_tokens_sql(),
            rusqlite::params![session_id],
        )
        .map_err(|e| sqlite_error("首条请求用量重算失败", e))?;
        tx.commit()
            .map_err(|e| sqlite_error("重做事务提交失败", e))?;
        Ok((last - from + 1).max(0) as usize)
    }

    /// 读取会话头部（injectable 快照等会话级状态）。
    ///
    /// # Errors
    /// * SQLite 查询失败时返回 TianyanError。
    pub async fn header(&self, session_id: &str) -> Result<Option<SessionHeader>, TianyanError> {
        let conn = self.db.lock().await;
        let header_json: Option<String> = match conn.query_row(
            "SELECT header_json FROM session_meta WHERE session_id = ?1",
            rusqlite::params![session_id],
            |r| r.get(0),
        ) {
            Ok(v) => Some(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(sqlite_error("会话头部查询失败", e)),
        };
        Ok(header_json.and_then(|j| serde_json::from_str(&j).ok()))
    }

    /// 更新会话头部（title/ended_at/created_at 同步；injectable 快照固化）。
    ///
    /// # Errors
    /// * 会话不存在或 SQLite 写入失败时返回 TianyanError。
    pub(crate) async fn update_header(
        &self,
        session_id: &str,
        header: &SessionHeader,
    ) -> Result<(), TianyanError> {
        let header_json = serde_json::to_string(header).map_err(|e| {
            TianyanError::Custom(format!("session: session_store: 序列化错误：{e}"))
        })?;
        let created_at = header.created_at.map(|t| t.timestamp_millis()).unwrap_or(0);
        let conn = self.db.lock().await;
        let changed = conn
            .execute(
                "UPDATE session_meta SET header_json = ?2, created_at = ?3, updated_at = datetime('now') WHERE session_id = ?1",
                rusqlite::params![session_id, header_json, created_at],
            )
            .map_err(|e| sqlite_error("会话头部更新失败", e))?;
        if changed == 0 {
            return Err(TianyanError::not_found(format!(
                "session: session_store: 会话未找到：{session_id}"
            )));
        }
        Ok(())
    }

    /// 写入会话头部；**行不存在则插入**（upsert）。
    ///
    /// 与 [`Self::update_header`] 的区别只在"会话行还不存在"这一种情形。
    /// 为什么需要它：会话级模型/思考强度是**首轮就已确定**的运行期事实
    /// （用户可能在新建会话里就选了 `max`，而会话行本来要等第一条消息落库
    /// 才出现）。若只走 UPDATE，首轮那次固化会以 not_found 失败，用户的
    /// 选择就只活在进程内存里 —— 重启后 `GET /sessions/{id}/model` 返回空，
    /// 界面回落「default」（用户实测：新建会话选 max，重启后变 default）。
    ///
    /// # Errors
    /// * SQLite 写入失败时返回 TianyanError。
    pub(crate) async fn upsert_header(
        &self,
        session_id: &str,
        header: &SessionHeader,
    ) -> Result<(), TianyanError> {
        let header_json = serde_json::to_string(header).map_err(|e| {
            TianyanError::Custom(format!("session: session_store: 序列化错误：{e}"))
        })?;
        let created_at = header.created_at.map(|t| t.timestamp_millis()).unwrap_or(0);
        let conn = self.db.lock().await;
        conn.execute(
            "INSERT INTO session_meta (session_id, header_json, created_at, updated_at, parent_session_id) \
             VALUES (?1, ?2, ?3, datetime('now'), ?4) \
             ON CONFLICT(session_id) DO UPDATE SET header_json = excluded.header_json, \
             created_at = excluded.created_at, updated_at = excluded.updated_at",
            rusqlite::params![
                session_id,
                header_json,
                created_at,
                header.parent_session_id
            ],
        )
        .map_err(|e| sqlite_error("会话头部 upsert 失败", e))?;
        Ok(())
    }

    /// 轻量列出所有主会话（仅元数据，不加载消息；按最后消息时间倒序）。
    ///
    /// ADR-026：子智能体会话（parent_session_id 非空）不进会话列表。
    ///
    /// ADR-061：**已归档会话不在本列表**（见 [`Self::list_archived_meta`]）。
    ///
    /// # Errors
    /// * SQLite 查询失败时返回 TianyanError。
    pub async fn list_meta(&self) -> Result<Vec<SessionMeta>, TianyanError> {
        self.list_meta_filtered(false).await
    }

    /// 轻量列出**已归档**会话（ADR-061）。
    ///
    /// 归档是从主列表消失、但数据完整保留的软删除窗口：用户可在「已归档」视图
    /// 找回（取消归档即恢复），`storage.session_delete_after_days` 到期后由保留
    /// 任务物理删除。排序用 `archived_at DESC`——归档视图里「什么时候归档的」
    /// 才是用户关心的顺序（最后消息时间在那个视图里是次要信息）。
    ///
    /// # Errors
    /// * SQLite 查询失败时返回 TianyanError。
    pub async fn list_archived_meta(&self) -> Result<Vec<SessionMeta>, TianyanError> {
        self.list_meta_filtered(true).await
    }

    /// 列表查询的单一实现（`archived` 只切换谓词与排序键，其余逐字共用）。
    async fn list_meta_filtered(&self, archived: bool) -> Result<Vec<SessionMeta>, TianyanError> {
        let conn = self.db.lock().await;
        // 第 6 列：会话首条请求的输入 token（`first_request_tokens`）——**缓存列**，
        // 由 `append_message`（首条带用量的 assistant 落库时固化一次）与 `rewrite`
        // （按内存里的完整链重算）维护。
        //
        // 此前是子查询「取 seq 最小且 `tokens.input > 0` 的 assistant」，而那个
        // `json_extract(...) > 0` 条件要求**逐条解析 JSON** 才能判断是否命中：
        // 实测 52 个会话 / 13.6 万条消息时该查询 **1802 ms**，且每次会话列表刷新都付
        // （切会话、每轮对话、回退后都会刷新）。改直读列后代价 O(1)。
        // NULL = 未知（老数据未回填 / 空会话），前端按「基线缺失」回退原行为。
        // 可见性（ADR-056）：水位之后的行是待重做数据，**不计入条数、不参与最后
        // 时间**——否则回退后会话列表的条数虚高，排序时间还会漂到被回退的消息上。
        //
        // 第 5 列（排序键）用 **`ORDER BY seq DESC LIMIT 1` 取最后一条可见消息的 ts**，
        // 不是 `MAX(ts)`：
        // - 性能：`MAX(ts)` 必须扫完该会话**全部可见行**才能确定最大值（实测 62 会话
        //   / 18 万条消息 **993 ms**）；换成按 seq 倒序取第一条后，走同一个
        //   `(session_id, seq)` 唯一索引**拿到第一条即停**（**0.2 ms**，5000×）。
        // - 语义：这条查询要回答的是「最后一条消息是什么时候」，不是「最大的时间戳
        //   是多少」。全库 18 万组相邻消息里有 5 组 ts 略倒序（时钟回拨/并发写），
        //   此时「最后一条的 ts」才是用户看到的那个时间。
        // - `ORDER BY` 引用别名 `last_ts`，避免把这个子查询再算一遍（此前两处各算
        //   一次，各自 490 ms）。
        //
        // ⚠️ 这里**不统计 `message_count`**：旧 Web 端曾在列表上显示「N 条消息」，
        // 该端 2026-11 退役后全仓已无消费者（gui-native 左栏只读 id/title/
        // working_directory/updated_at，server 内部只取 session_id）。要条数请看
        // 详情接口（它本来就加载了整条链，`messages.len()` 是白给的）。
        const VISIBLE: &str = "AND m.seq < COALESCE(sm.visible_from_seq, 9223372036854775807)";
        // 归档过滤（ADR-061）：两个视图互斥——主列表 `archived_at IS NULL`，
        // 归档视图 `IS NOT NULL`。写成一对字符串而不是把谓词当参数，是因为
        // SQLite 的 `?N` 无法承载「列/常量谓词」；两半的差别只有这一处。
        let (archived_pred, order) = if archived {
            ("sm.archived_at IS NOT NULL", "sm.archived_at DESC")
        } else {
            (
                "sm.archived_at IS NULL",
                "COALESCE(last_ts, sm.created_at) DESC",
            )
        };
        let sql = format!(
            "SELECT sm.session_id, sm.header_json, sm.created_at, \
             (SELECT m.ts FROM session_messages m WHERE m.session_id = sm.session_id {VISIBLE} \
              ORDER BY m.seq DESC LIMIT 1) AS last_ts, \
             sm.first_request_tokens, sm.archived_at \
             FROM session_meta sm WHERE sm.parent_session_id IS NULL AND {archived_pred} \
             AND sm.session_id NOT LIKE 'evolution-%' \
             ORDER BY {order}"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| sqlite_error("会话列表查询准备失败", e))?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    // created_at 可空（append 隐式创建的会话缺省 NULL）：
                    // 读取为 Option，NULL 归 0（排序靠后），避免整列表 500
                    r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                    r.get::<_, Option<i64>>(3)?,
                    // first_request_tokens：NULL = 无带用量消息（旧数据 / 空会话）
                    r.get::<_, Option<i64>>(4)?,
                    // archived_at（ADR-061）：NULL = 未归档；epoch 毫秒
                    r.get::<_, Option<i64>>(5)?,
                ))
            })
            .map_err(|e| sqlite_error("会话列表查询执行失败", e))?;
        let mut out = Vec::new();
        for row in rows {
            let (
                session_id,
                header_json,
                created_at,
                last_message_at,
                first_request_tokens,
                archived_at,
            ) = row.map_err(|e| sqlite_error("会话列表行读取失败", e))?;
            out.push(SessionMeta {
                session_id,
                header: serde_json::from_str(&header_json).unwrap_or_default(),
                created_at,
                last_message_at,
                first_request_tokens: first_request_tokens.map(|v| v.max(0) as u64),
                archived_at,
            });
        }
        Ok(out)
    }

    /// 归档 / 取消归档（幂等；ADR-061）。
    ///
    /// **重复归档不刷新时间戳**（`COALESCE(archived_at, ?2)`）：否则保留任务每跑
    /// 一遍就把「归档满 N 天后删除」的倒计时往后推，归档会话永远删不掉。
    ///
    /// # Errors
    /// * 会话不存在 → `not_found`（与 [`Self::update_header`] 同语义，不静默成功）。
    pub async fn set_archived(&self, session_id: &str, archived: bool) -> Result<(), TianyanError> {
        let conn = self.db.lock().await;
        let changed = if archived {
            let now = chrono::Utc::now().timestamp_millis();
            conn.execute(
                "UPDATE session_meta SET archived_at = COALESCE(archived_at, ?2) \
                 WHERE session_id = ?1",
                rusqlite::params![session_id, now],
            )
        } else {
            conn.execute(
                "UPDATE session_meta SET archived_at = NULL WHERE session_id = ?1",
                rusqlite::params![session_id],
            )
        }
        .map_err(|e| sqlite_error("会话归档状态写入失败", e))?;
        if changed == 0 {
            return Err(TianyanError::not_found(format!(
                "session: session_store: 会话未找到：{session_id}"
            )));
        }
        Ok(())
    }

    /// 归档「最后活动早于 `before_ms`」的主会话，返回本次归档的会话 ID（ADR-061）。
    ///
    /// 「最后活动」= 最后一条**可见**消息的 ts，无消息时退回 `created_at`
    /// （与 [`Self::list_meta`] 的排序键同一口径）。只处理未归档的主会话：
    /// 子智能体会话随主会话走（不单独进列表，也不单独归档）；`evolution-%`
    /// 是任务内部产物（不在主列表，不该由保留策略管）。
    ///
    /// # Errors
    /// * SQLite 读写失败时返回 TianyanError。
    pub async fn archive_idle_before(&self, before_ms: i64) -> Result<Vec<String>, TianyanError> {
        /// 「最后活动时间」子查询（可见性条件必须与列表查询同源，ADR-056）。
        const LAST_TS: &str = "COALESCE((SELECT m.ts FROM session_messages m \
             WHERE m.session_id = sm.session_id \
               AND m.seq < COALESCE(sm.visible_from_seq, 9223372036854775807) \
             ORDER BY m.seq DESC LIMIT 1), sm.created_at, 0)";
        let ids: Vec<String> = {
            let conn = self.db.lock().await;
            let sql = format!(
                "SELECT sm.session_id FROM session_meta sm \
                 WHERE sm.archived_at IS NULL AND sm.parent_session_id IS NULL \
                   AND sm.session_id NOT LIKE 'evolution-%' \
                   AND {LAST_TS} < ?1"
            );
            let mut stmt = conn
                .prepare(&sql)
                .map_err(|e| sqlite_error("待归档会话查询准备失败", e))?;
            let mapped = stmt
                .query_map(rusqlite::params![before_ms], |r| r.get::<_, String>(0))
                .map_err(|e| sqlite_error("待归档会话查询执行失败", e))?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| sqlite_error("待归档会话行读取失败", e))?
        };
        if ids.is_empty() {
            return Ok(ids);
        }
        let now = chrono::Utc::now().timestamp_millis();
        let conn = self.db.lock().await;
        for id in &ids {
            conn.execute(
                "UPDATE session_meta SET archived_at = ?2 \
                 WHERE session_id = ?1 AND archived_at IS NULL",
                rusqlite::params![id, now],
            )
            .map_err(|e| sqlite_error("会话归档写入失败", e))?;
        }
        Ok(ids)
    }

    /// 物理删除「归档时间早于 `before_ms`」的会话，返回真正删掉的会话 ID（ADR-061）。
    ///
    /// 只按**根会话**取候选：子会话由 [`Self::delete`] 的递归级联一并清掉
    /// （单事务、含 FTS）。逐会话独立事务而不是一个大事务——单会话可能有
    /// 十几万条消息，长事务会把整个库锁住（删到一半失败也只影响那一个会话，
    /// 下轮重试）。
    ///
    /// # Errors
    /// * 候选查询失败时返回 TianyanError；**单个**会话删除失败只告警并跳过
    ///   （返回的列表如实反映删掉了哪些）。
    pub async fn purge_archived_before(&self, before_ms: i64) -> Result<Vec<String>, TianyanError> {
        let ids: Vec<String> = {
            let conn = self.db.lock().await;
            let mut stmt = conn
                .prepare(
                    "SELECT session_id FROM session_meta \
                     WHERE archived_at IS NOT NULL AND archived_at < ?1 \
                       AND parent_session_id IS NULL \
                     ORDER BY archived_at ASC",
                )
                .map_err(|e| sqlite_error("待清理会话查询准备失败", e))?;
            let mapped = stmt
                .query_map(rusqlite::params![before_ms], |r| r.get::<_, String>(0))
                .map_err(|e| sqlite_error("待清理会话查询执行失败", e))?;
            mapped
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| sqlite_error("待清理会话行读取失败", e))?
        };
        let mut removed = Vec::with_capacity(ids.len());
        for id in ids {
            match self.delete(&id).await {
                Ok(()) => removed.push(id),
                Err(e) => {
                    tracing::warn!(session = %id, error = %e, "会话清理失败（下轮重试）");
                }
            }
        }
        Ok(removed)
    }

    /// 会话是否存在。
    ///
    /// # Errors
    /// * SQLite 查询失败时返回 TianyanError。
    pub async fn exists(&self, session_id: &str) -> Result<bool, TianyanError> {
        let conn = self.db.lock().await;
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_meta WHERE session_id = ?1)",
            rusqlite::params![session_id],
            |r| r.get(0),
        )
        .map_err(|e| sqlite_error("会话存在性查询失败", e))
    }

    /// 会话最新消息序号（无消息时返回 -1）。
    ///
    /// ADR-028：事件推送的 seq 锚点（落库后取号广播；断点对齐的游标）。
    ///
    /// # Errors
    /// * SQLite 查询失败时返回 TianyanError。
    pub async fn last_seq(&self, session_id: &str) -> Result<i64, TianyanError> {
        let conn = self.db.lock().await;
        // 可见尾（不是表里的 MAX(seq)）：水位之后的行是待重做数据，对读不存在。
        // 漏改这里是**必错**而非静默——追加取号会从孤儿之后开始，与新水位语义打架。
        let sql = format!(
            "SELECT COALESCE(MAX(seq), -1) FROM session_messages \
             WHERE session_id = ?1 AND {}",
            visible_cond("session_messages")
        );
        conn.query_row(&sql, rusqlite::params![session_id], |r| r.get(0))
            .map_err(|e| sqlite_error("会话最新序号查询失败", e))
    }

    /// 按**消息 ID** 定位其 seq（`None` = 该会话无此消息）。
    ///
    /// 走 `idx_session_messages_msgid(session_id, message_id)` 覆盖索引：只读索引
    /// 页、不回表（`content_parts` 是大字段，回表读整行会把全链读一遍）。
    ///
    /// **为什么需要它**：回退/重做的锚点是消息 ID，此前的定位方式是
    /// `get_session` 读**整条链**再线性找位置——1300+ 条消息的会话每次回退白白
    /// 多读一遍全链（实测回退 465 ms 里有上百毫秒在这里，且这条路径被调用多次）。
    ///
    /// # Errors
    /// * SQLite 查询失败时返回 TianyanError。
    pub async fn find_seq(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<Option<i64>, TianyanError> {
        let conn = self.db.lock().await;
        // 只认可见行：水位之后的锚点「不存在」——否则回退可以退到已回退的位置
        // （两次回退的锚点必须沿链向前，不能落在待重做段里）。
        let sql = format!(
            "SELECT seq FROM session_messages \
             WHERE session_id = ?1 AND message_id = ?2 AND {} LIMIT 1",
            visible_cond("session_messages")
        );
        match conn.query_row(&sql, rusqlite::params![session_id, message_id], |r| {
            r.get::<_, i64>(0)
        }) {
            Ok(seq) => Ok(Some(seq)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(sqlite_error("消息 seq 查询失败", e)),
        }
    }

    /// 加载 `seq >= from_seq` 的消息（**闭区间**，按 seq 升序）。
    ///
    /// 与 [`Self::load_after`]（开区间、损坏行跳过）的区别是**容错口径**：
    /// 这里与 [`Self::load`] 一致——损坏行用占位 system 消息顶替，保持
    /// 「位置即 seq」不变式（ADR-027）。回退要用它取「被截断的尾部」并交给
    /// 重做侧按原样放回，位置不能错位。
    ///
    /// # Errors
    /// * SQLite 查询失败时返回 TianyanError（行级 JSON 损坏不返回错误）。
    pub async fn load_from(
        &self,
        session_id: &str,
        from_seq: i64,
    ) -> Result<Vec<(i64, StructuredMessage)>, TianyanError> {
        let conn = self.db.lock().await;
        let sql = format!(
            "SELECT seq, content_parts FROM session_messages \
             WHERE session_id = ?1 AND seq >= ?2 AND {} ORDER BY seq",
            visible_cond("session_messages")
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| sqlite_error("区间查询准备失败", e))?;
        let rows = stmt
            .query_map(rusqlite::params![session_id, from_seq], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| sqlite_error("区间查询执行失败", e))?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, json) = row.map_err(|e| sqlite_error("区间查询行读取失败", e))?;
            match parse_message_row(&json, session_id, seq) {
                Some(msg) => out.push((seq, msg)),
                None => out.push((
                    seq,
                    StructuredMessage::system(
                        session_id,
                        format!("[会话存储：第 {seq} 条消息损坏，已跳过]"),
                    ),
                )),
            }
        }
        Ok(out)
    }

    /// 会话链上**最后一个压缩点**的 seq（`None` = 从未压缩）。
    ///
    /// 工作集段化的起点就是它（段 = `[压缩点, 链尾]`），而 `compression_marker`
    /// 只存在于 `content_parts` 的 JSON 里、不是独立列，无法一条 SQL 定位。
    /// 这里**从链尾向前分页**找：压缩点总在「上一次压缩的位置」，常见情形首页
    /// 即命中（读一页 = 数百条），无须为取一个位置把全链读一遍。找不到则继续
    /// 前翻，最坏退化为全链（与旧行为等价）。
    ///
    /// # Errors
    /// * SQLite 查询失败时返回 TianyanError。
    pub async fn last_marker_seq(&self, session_id: &str) -> Result<Option<i64>, TianyanError> {
        /// 反向分页的页大小：压缩点通常紧邻链尾，一页足够。
        const PAGE: usize = 200;

        let mut before = self.last_seq(session_id).await? + 1;
        while before > 0 {
            let page = self.load_before(session_id, before, PAGE).await?;
            let Some(first) = page.first().map(|(seq, _)| *seq) else {
                break;
            };
            if let Some((seq, _)) = page.iter().rev().find(|(_, m)| m.compression_marker) {
                return Ok(Some(*seq));
            }
            before = first;
        }
        Ok(None)
    }

    /// 加载自 since_seq 之后的消息（含 seq，ADR-028 断点对齐增量）。
    ///
    /// **逐行容错（T1-17）**：损坏行跳过并记 warn（带真实 seq，空洞无害）。
    ///
    /// # Errors
    /// * SQLite 查询失败时返回 TianyanError（行级 JSON 损坏不返回错误）。
    pub async fn load_after(
        &self,
        session_id: &str,
        since_seq: i64,
    ) -> Result<Vec<(i64, StructuredMessage)>, TianyanError> {
        let conn = self.db.lock().await;
        let sql = format!(
            "SELECT seq, content_parts FROM session_messages \
             WHERE session_id = ?1 AND seq > ?2 AND {} ORDER BY seq",
            visible_cond("session_messages")
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| sqlite_error("增量查询准备失败", e))?;
        let rows = stmt
            .query_map(rusqlite::params![session_id, since_seq], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| sqlite_error("增量查询执行失败", e))?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, json) = row.map_err(|e| sqlite_error("增量查询行读取失败", e))?;
            if let Some(msg) = parse_message_row(&json, session_id, seq) {
                out.push((seq, msg));
            }
        }
        Ok(out)
    }

    /// 取 seq 严格小于 `before_seq` 的**最近** `limit` 条（升序返回）。
    ///
    /// 供前端分段加载（上滚取更早历史，ADR-035 §8）：「最近一页」由调用方传
    /// `before_seq = last_seq + 1` 表达。SQL 用 `ORDER BY seq DESC LIMIT n`
    /// 只扫目标区间（不读全链），返回前反转为升序（与链序一致）。
    ///
    /// **逐行容错（T1-17）**：损坏行跳过并记 warn（带真实 seq，空洞无害）。
    ///
    /// # Errors
    /// * SQLite 查询失败时返回 TianyanError（行级 JSON 损坏不返回错误）。
    pub async fn load_before(
        &self,
        session_id: &str,
        before_seq: i64,
        limit: usize,
    ) -> Result<Vec<(i64, StructuredMessage)>, TianyanError> {
        let conn = self.db.lock().await;
        let sql = format!(
            "SELECT seq, content_parts FROM session_messages \
             WHERE session_id = ?1 AND seq < ?2 AND {} ORDER BY seq DESC LIMIT ?3",
            visible_cond("session_messages")
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| sqlite_error("分页查询准备失败", e))?;
        let rows = stmt
            .query_map(
                rusqlite::params![session_id, before_seq, limit as i64],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )
            .map_err(|e| sqlite_error("分页查询执行失败", e))?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, json) = row.map_err(|e| sqlite_error("分页查询行读取失败", e))?;
            if let Some(msg) = parse_message_row(&json, session_id, seq) {
                out.push((seq, msg));
            }
        }
        out.reverse(); // DESC 取页 → 反转为升序（与链序一致）
        Ok(out)
    }

    /// 取 seq 严格小于 `before_seq` 的**最近一条** `role=user` 消息的 seq。
    ///
    /// 供分段加载的页边界对齐（user 对齐，ADR-035 §8 修订）：页从用户消息
    /// 起——工具调用与其结果不会被分页切开（消除跨页"孤立结果卡/缺结果
    /// 调用"渲染）。无更早用户消息返回 `None`。
    ///
    /// # Errors
    /// * SQLite 查询失败时返回 TianyanError。
    pub async fn last_user_seq_before(
        &self,
        session_id: &str,
        before_seq: i64,
    ) -> Result<Option<i64>, TianyanError> {
        let conn = self.db.lock().await;
        let sql = format!(
            // 压缩点也要排除：它是 user 锚定的（ADR-053，全 system 请求会被上游
            // 拒绝），但不是「用户发言」。不排除时「页首对齐 user」会落在压缩点上，
            // 压缩点之前的历史被整段切掉（用户实测：切回会话只剩一条压缩点）。
            //
            // ⚠️ `session_messages` **没有** `compression_marker` 列 —— 整条
            // `StructuredMessage` 序列化在 `content_parts`（JSON）里，标记取
            // `$.compression_marker`。裸写列名会在运行时 "no such column"。
            "SELECT MAX(seq) FROM session_messages \
             WHERE session_id = ?1 AND role = 'user' \
             AND (CASE WHEN json_valid(content_parts) \
                       THEN json_extract(content_parts, '$.compression_marker') \
                       ELSE 0 END) = 0 \
             AND seq < ?2 AND {}",
            visible_cond("session_messages")
        );
        conn.query_row(&sql, rusqlite::params![session_id, before_seq], |r| {
            r.get::<_, Option<i64>>(0)
        })
        .map_err(|e| sqlite_error("最近用户消息序号查询失败", e))
    }

    /// 删除会话（单事务：清 FTS + 消息 + 元数据）。
    ///
    /// ADR-026 A：级联删除——主会话删除时连带删除其所有子智能体会话
    /// （子会话是主会话的附属，主会话没了子会话记录无独立价值）。
    ///
    /// # Errors
    /// * SQLite 写入失败时返回 TianyanError。
    pub(crate) async fn delete(&self, session_id: &str) -> Result<(), TianyanError> {
        let mut conn = self.db.lock().await;
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| sqlite_error("删除事务开启失败", e))?;
        // 级联：**递归**删除全部后代会话（子/孙/…）三表清理——嵌套委托会
        // 产生多层子会话，旧实现只删一层（parent = 本会话），孙会话成为孤儿：
        // 不进列表、消息与 FTS 永久留存、SessionRecall 仍命中不可访问会话（T0-13）。
        let cte = DESCENDANT_CTE;
        tx.execute(
            &format!("{cte} DELETE FROM session_messages_fts WHERE rowid IN (SELECT id FROM session_messages WHERE session_id IN (SELECT session_id FROM descendants))"),
            rusqlite::params![session_id],
        )
        .map_err(|e| sqlite_error("级联删除子会话 FTS 清理失败", e))?;
        tx.execute(
            &format!("{cte} DELETE FROM session_messages WHERE session_id IN (SELECT session_id FROM descendants)"),
            rusqlite::params![session_id],
        )
        .map_err(|e| sqlite_error("级联删除子会话消息失败", e))?;
        tx.execute(
            &format!("{cte} DELETE FROM session_meta WHERE session_id IN (SELECT session_id FROM descendants)"),
            rusqlite::params![session_id],
        )
        .map_err(|e| sqlite_error("级联删除子会话元数据失败", e))?;
        // 本会话三表清理
        tx.execute(
            "DELETE FROM session_messages_fts WHERE rowid IN (SELECT id FROM session_messages WHERE session_id = ?1)",
            rusqlite::params![session_id],
        )
        .map_err(|e| sqlite_error("删除 FTS 清理失败", e))?;
        tx.execute(
            "DELETE FROM session_messages WHERE session_id = ?1",
            rusqlite::params![session_id],
        )
        .map_err(|e| sqlite_error("删除消息清理失败", e))?;
        tx.execute(
            "DELETE FROM session_meta WHERE session_id = ?1",
            rusqlite::params![session_id],
        )
        .map_err(|e| sqlite_error("删除元数据失败", e))?;
        tx.commit()
            .map_err(|e| sqlite_error("删除事务提交失败", e))?;
        Ok(())
    }

    /// ADR-026 B：子智能体会话上限保护——总数超 max_children 时，
    /// 删"最不活跃主会话"（其子会话 updated_at 最旧）的**全部后代**，
    /// 循环至 ≤ 上限。惰性触发（创建子会话时调用）。
    ///
    /// # Errors
    /// * SQLite 写入失败时返回 TianyanError。
    pub async fn enforce_child_session_limit(
        &self,
        max_children: usize,
    ) -> Result<(), TianyanError> {
        let mut conn = self.db.lock().await;
        loop {
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM session_meta WHERE parent_session_id IS NOT NULL",
                    [],
                    |r| r.get(0),
                )
                .map_err(|e| sqlite_error("子会话计数查询失败", e))?;
            if count <= max_children as i64 {
                break;
            }
            // 候选限定为**根会话**（自身无父、且有后代）：只有从根递归删除才能
            // 一次清掉整棵树——旧实现按 parent_session_id 分组，会把嵌套中间
            // 节点也当候选（删掉中间节点后其祖先仍在 → 孙会话成孤儿，T0-13）。
            // 排序：其子会话最新活跃时间升序（最旧者先删）。
            let parent: Option<String> = conn
                .query_row(
                    "SELECT m.session_id FROM session_meta m
                     WHERE m.parent_session_id IS NULL
                       AND EXISTS (SELECT 1 FROM session_meta c WHERE c.parent_session_id = m.session_id)
                     ORDER BY (SELECT MAX(updated_at) FROM session_meta c WHERE c.parent_session_id = m.session_id) ASC
                     LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| sqlite_error("最不活跃主会话查询失败", e))?;
            let Some(parent) = parent else {
                break;
            };
            // 单事务删除该根会话的全部后代（旧实现三条 execute 非事务：中途
            // 失败会留下"消息已删、元数据还在"的半删状态，T0-13）。
            let cte = DESCENDANT_CTE;
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|e| sqlite_error("上限清理事务开启失败", e))?;
            tx.execute(
                &format!("{cte} DELETE FROM session_messages_fts WHERE rowid IN (SELECT id FROM session_messages WHERE session_id IN (SELECT session_id FROM descendants))"),
                rusqlite::params![parent],
            )
            .map_err(|e| sqlite_error("上限清理子会话 FTS 失败", e))?;
            tx.execute(
                &format!("{cte} DELETE FROM session_messages WHERE session_id IN (SELECT session_id FROM descendants)"),
                rusqlite::params![parent],
            )
            .map_err(|e| sqlite_error("上限清理子会话消息失败", e))?;
            tx.execute(
                &format!("{cte} DELETE FROM session_meta WHERE session_id IN (SELECT session_id FROM descendants)"),
                rusqlite::params![parent],
            )
            .map_err(|e| sqlite_error("上限清理子会话元数据失败", e))?;
            tx.commit()
                .map_err(|e| sqlite_error("上限清理事务提交失败", e))?;
        }
        Ok(())
    }

    /// 导出会话为 JSONL 文本（首行 SessionHeader + 逐行消息；vfs_read 兼容层用）。
    ///
    /// # Errors
    /// * SQLite 查询失败或序列化失败时返回 TianyanError。
    pub async fn export_jsonl(&self, session_id: &str) -> Result<Option<String>, TianyanError> {
        let Some((header, messages)) = self.load(session_id).await? else {
            return Ok(None);
        };
        let mut content = serde_json::to_string(&header).map_err(|e| {
            TianyanError::Custom(format!("session: session_store: 序列化错误：{e}"))
        })?;
        content.push('\n');
        for msg in &messages {
            let line = serde_json::to_string(msg).map_err(|e| {
                TianyanError::Custom(format!("session: session_store: 序列化错误：{e}"))
            })?;
            content.push_str(&line);
            content.push('\n');
        }
        Ok(Some(content))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::{DetailedTokenUsage, MessageRole, MessageTime, Part, PartTime};
    use crate::session::search::SessionRecall;

    fn msg(id: &str, role: MessageRole, text: &str) -> StructuredMessage {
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
            tokens: DetailedTokenUsage {
                total: 10,
                ..Default::default()
            },
            cost: 0.0,
            model_id: None,
            time: MessageTime {
                created: 1_700_000_000_000 + id.len() as i64,
                completed: 0,
            },
            session_id: "s1".to_string(),
            finish: None,
            compression_marker: false,
        }
    }

    async fn make_store() -> Arc<SessionStore> {
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        SessionStore::new(db).unwrap()
    }

    /// 同时拿到存储与检索门面（检索侧也有可见性不变式要验证）。
    async fn make_store_and_recall() -> (Arc<SessionStore>, Arc<SessionRecall>) {
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let recall = SessionRecall::new(db.clone()).unwrap();
        (SessionStore::new(db).unwrap(), recall)
    }

    /// 首轮固化：会话行**还不存在**时，`upsert_header` 必须把行建出来并写入选择；
    /// 而 `update_header` 保持旧语义（不存在 → not_found）。
    ///
    /// 回归背景（用户实测）：新建会话时选的思考强度 `max`，重启后回落 `default`。
    /// 根因是该选择只作为**本轮请求参数**流向模型、从不写会话头；而首轮若用
    /// `update_header` 固化，会话行尚未落库（`session_meta` 要等第一条消息写入
    /// 才出现），会以 not_found 静默失败 —— 内核只 warn，界面上看不出任何异常。
    #[tokio::test]
    async fn test_upsert_header_creates_missing_session_row() {
        let store = make_store().await;
        let header = SessionHeader {
            model_selection: Some(crate::session::types::SessionModelSelection {
                provider: "ollama".to_string(),
                model: "glm".to_string(),
                thinking: Some("max".to_string()),
            }),
            ..SessionHeader::default()
        };

        assert!(
            store.update_header("s-new", &header).await.is_err(),
            "update_header 对不存在的会话仍应报错（既有契约不变）"
        );

        store.upsert_header("s-new", &header).await.unwrap();
        let loaded = store.load("s-new").await.unwrap().unwrap();
        let selection = loaded
            .0
            .model_selection
            .expect("首轮固化后会话头应含 model_selection");
        assert_eq!(selection.thinking.as_deref(), Some("max"));
        assert_eq!(selection.model, "glm");

        // 幂等：同一份再写一次不报错、也不产生重复行
        store.upsert_header("s-new", &header).await.unwrap();
        let count: i64 = {
            let conn = store.db.lock().await;
            conn.query_row(
                "SELECT COUNT(*) FROM session_meta WHERE session_id = 's-new'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(count, 1, "upsert 不得产生重复会话行");
    }

    #[tokio::test]
    async fn test_append_load_roundtrip() {
        let store = make_store().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        store
            .append_message("s1", &msg("m1", MessageRole::User, "你好"))
            .await
            .unwrap();
        store
            .append_message("s1", &msg("m2", MessageRole::Assistant, "世界"))
            .await
            .unwrap();

        let (loaded_header, messages) = store.load("s1").await.unwrap().unwrap();
        assert_eq!(loaded_header.session_header, Some(SessionHeader::MARKER));
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].id, "m1");
        assert_eq!(messages[1].id, "m2");
        assert!(store.load("missing").await.unwrap().is_none());
    }

    #[tokio::test]
    async fn test_load_tolerates_corrupt_row() {
        let store = make_store().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        for (id, text) in [("m0", "第一"), ("m1", "第二"), ("m2", "第三")] {
            store
                .append_message("s1", &msg(id, MessageRole::User, text))
                .await
                .unwrap();
        }
        // 模拟落盘损坏：中间一行 content_parts 变成非法 JSON
        {
            let conn = store.db.lock().await;
            conn.execute(
                "UPDATE session_messages SET content_parts = '{oops' WHERE session_id = 's1' AND seq = 1",
                [],
            )
            .unwrap();
        }

        // 全量加载：不失败；损坏行以占位顶替，位置仍与 seq 对齐
        let (_, messages) = store.load("s1").await.unwrap().unwrap();
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].id, "m0");
        assert!(matches!(messages[1].role, MessageRole::System));
        assert_eq!(messages[2].id, "m2");

        // 区间查询：损坏行跳过（带真实 seq，空洞无害）
        let after = store.load_after("s1", -1).await.unwrap();
        assert_eq!(
            after.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
            vec![0, 2]
        );
        let before = store.load_before("s1", 3, 10).await.unwrap();
        assert_eq!(
            before.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
            vec![0, 2]
        );
    }

    #[tokio::test]
    async fn test_last_user_seq_before() {
        let store = make_store().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        // u0, a1, a2, u3, a4（user 位于 seq 0、3）
        for (id, role) in [
            ("m0", MessageRole::User),
            ("m1", MessageRole::Assistant),
            ("m2", MessageRole::Assistant),
            ("m3", MessageRole::User),
            ("m4", MessageRole::Assistant),
        ] {
            store
                .append_message("s1", &msg(id, role, "x"))
                .await
                .unwrap();
        }
        assert_eq!(store.last_user_seq_before("s1", 5).await.unwrap(), Some(3));
        assert_eq!(store.last_user_seq_before("s1", 4).await.unwrap(), Some(3));
        assert_eq!(store.last_user_seq_before("s1", 3).await.unwrap(), Some(0));
        assert_eq!(store.last_user_seq_before("s1", 1).await.unwrap(), Some(0));
        assert_eq!(store.last_user_seq_before("s1", 0).await.unwrap(), None);
        // 无 user 的会话
        store.create("s2", &SessionHeader::default()).await.unwrap();
        store
            .append_message("s2", &msg("n0", MessageRole::Assistant, "x"))
            .await
            .unwrap();
        assert_eq!(store.last_user_seq_before("s2", 10).await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_append_seq_monotonic_per_session() {
        let store = make_store().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        for i in 0..5 {
            store
                .append_message("s1", &msg(&format!("m{i}"), MessageRole::User, "x"))
                .await
                .unwrap();
        }
        let (_, messages) = store.load("s1").await.unwrap().unwrap();
        assert_eq!(messages.len(), 5);
        // P1-33：追加到不存在的会话被拒（不再隐式重建幽灵会话；meta 由 create 负责）
        let err = store
            .append_message("ghost", &msg("g1", MessageRole::User, "y"))
            .await
            .expect_err("向不存在的会话写入应被拒");
        assert!(err.is_not_found(), "应为 not_found 语义：{err}");
        assert!(
            store.load("ghost").await.unwrap().is_none(),
            "不得凭空建会话"
        );
        // 不同会话序号独立（各 1 条 vs s1 的 5 条）
        store.create("s2", &SessionHeader::default()).await.unwrap();
        store
            .append_message("s2", &msg("g2", MessageRole::User, "y"))
            .await
            .unwrap();
        let (_, messages) = store.load("s2").await.unwrap().unwrap();
        assert_eq!(messages.len(), 1);
        let (_, messages) = store.load("s1").await.unwrap().unwrap();
        assert_eq!(messages.len(), 5);
    }

    #[tokio::test]
    async fn test_empty_message_occupies_seq_but_skips_fts() {
        let store = make_store().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        store
            .append_message("s1", &msg("m-empty", MessageRole::User, ""))
            .await
            .unwrap();
        store
            .append_message("s1", &msg("m2", MessageRole::User, "正文内容"))
            .await
            .unwrap();
        let (_, messages) = store.load("s1").await.unwrap().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[1].id, "m2");
        let recall = SessionRecall::new(store.db.clone()).unwrap();
        let hits = recall.search("正文内容", 10, None).await.unwrap();
        assert_eq!(hits.len(), 1);
        let hits = recall.search("不存在的词", 10, None).await.unwrap();
        assert_eq!(hits.len(), 0);
    }

    #[tokio::test]
    async fn test_rewrite_preserves_order_and_header() {
        let store = make_store().await;
        let header = SessionHeader {
            title: Some("标题".to_string()),
            ..SessionHeader::default()
        };
        store.create("s1", &header).await.unwrap();
        store
            .append_message("s1", &msg("m1", MessageRole::User, "旧"))
            .await
            .unwrap();
        let mut new_header = header.clone();
        new_header.title = Some("新标题".to_string());
        store
            .rewrite("s1", &new_header, &[msg("m2", MessageRole::User, "新")])
            .await
            .unwrap();
        let (loaded_header, messages) = store.load("s1").await.unwrap().unwrap();
        assert_eq!(loaded_header.title.as_deref(), Some("新标题"));
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].id, "m2");
    }

    #[tokio::test]
    async fn test_meta_delete_and_recall() {
        let store = make_store().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        store
            .append_message("s1", &msg("m1", MessageRole::User, "x"))
            .await
            .unwrap();
        store.create("s2", &SessionHeader::default()).await.unwrap();
        let metas = store.list_meta().await.unwrap();
        assert_eq!(metas.len(), 2);
        assert!(store.exists("s1").await.unwrap());
        assert!(!store.exists("s3").await.unwrap());
        store.delete("s1").await.unwrap();
        assert!(!store.exists("s1").await.unwrap());
        assert_eq!(store.list_meta().await.unwrap().len(), 1);
        // 删除后回忆也查不到
        let recall = SessionRecall::new(store.db.clone()).unwrap();
        assert!(recall.search("x", 10, None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_list_meta_first_request_tokens() {
        // 首条请求基线 = seq 最小的「带用量 assistant」的 tokens.input（与加载窗口无关）
        let store = make_store().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        store
            .append_message("s1", &msg("m0", MessageRole::User, "你好"))
            .await
            .unwrap();
        let mut first = StructuredMessage::assistant("s1", "回复一");
        first.tokens.input = 1234;
        first.tokens.output = 56;
        first.tokens.total = 1290;
        store.append_message("s1", &first).await.unwrap();
        let mut later = StructuredMessage::assistant("s1", "回复二");
        later.tokens.input = 99999;
        later.tokens.total = 99999;
        store.append_message("s1", &later).await.unwrap();

        // 无带用量消息的会话 → None
        store.create("s2", &SessionHeader::default()).await.unwrap();
        store
            .append_message("s2", &msg("m1", MessageRole::User, "无用量会话"))
            .await
            .unwrap();

        let metas = store.list_meta().await.unwrap();
        let by_id = |id: &str| metas.iter().find(|m| m.session_id == id).unwrap();
        assert_eq!(by_id("s1").first_request_tokens, Some(1234));
        assert_eq!(by_id("s2").first_request_tokens, None);
    }

    /// `first_request_tokens` 在 `rewrite` 时**按内存链重算**：`rewrite` 是整表替换，
    /// 调用方给的新链可能已不含原来那条带用量的 assistant（回退 fallback 截到压缩点
    /// 之前 / 清空会话 `rewrite(&[])`）。不重算的话，空会话会残留旧基线——前端把它
    /// 当压缩后占用基线，显示的就是错值。
    ///
    /// 反向注入「rewrite 不动该列」→ 第三个断言（回落 NULL）会失败。
    #[tokio::test]
    async fn test_first_request_tokens_recomputed_on_rewrite() {
        let store = make_store().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        let mut first = StructuredMessage::assistant("s1", "回复一");
        first.tokens.input = 1234;
        first.tokens.total = 1290;
        store.append_message("s1", &first).await.unwrap();
        let mut later = StructuredMessage::assistant("s1", "回复二");
        later.tokens.input = 8888;
        later.tokens.total = 9000;
        store.append_message("s1", &later).await.unwrap();

        let baseline = |metas: &[SessionMeta]| {
            metas
                .iter()
                .find(|m| m.session_id == "s1")
                .unwrap()
                .first_request_tokens
        };
        assert_eq!(
            baseline(&store.list_meta().await.unwrap()),
            Some(1234),
            "首条带用量的 assistant 应固化"
        );

        // 压缩后只保留「回复二」（早期消息折叠成摘要）→ 基线重算为 8888
        store
            .rewrite(
                "s1",
                &SessionHeader::default(),
                std::slice::from_ref(&later),
            )
            .await
            .unwrap();
        assert_eq!(
            baseline(&store.list_meta().await.unwrap()),
            Some(8888),
            "rewrite 后应按内存链重算基线"
        );

        // 重写成「没有任何带用量消息的链」→ 基线回落 NULL
        store
            .rewrite(
                "s1",
                &SessionHeader::default(),
                &[msg("u1", MessageRole::User, "只有用户消息")],
            )
            .await
            .unwrap();
        assert_eq!(
            baseline(&store.list_meta().await.unwrap()),
            None,
            "链上无用量的 assistant → 基线应为 NULL"
        );

        // 清空会话（`rewrite(&[])`）→ 基线必须回落 NULL：空会话报旧基线会让前端
        // 的压缩后占用显示成错值。
        store
            .rewrite("s1", &SessionHeader::default(), &[])
            .await
            .unwrap();
        assert_eq!(
            baseline(&store.list_meta().await.unwrap()),
            None,
            "清空会话后基线应为 NULL"
        );
    }

    #[tokio::test]
    async fn test_export_jsonl_roundtrip() {
        let store = make_store().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        store
            .append_message("s1", &msg("m1", MessageRole::User, "你好"))
            .await
            .unwrap();
        let jsonl = store.export_jsonl("s1").await.unwrap().unwrap();
        let lines: Vec<&str> = jsonl.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(SessionHeader::parse_line(lines[0]).is_some());
        let parsed = crate::session::parse_message_lines(&jsonl);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, "m1");
        assert_eq!(store.export_jsonl("missing").await.unwrap(), None);
    }

    #[tokio::test]
    async fn test_create_duplicate_is_conflict() {
        let store = make_store().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        let err = store
            .create("s1", &SessionHeader::default())
            .await
            .unwrap_err();
        assert!(err.is_conflict());
    }

    /// 构造子会话 header（parent = 指定会话）。
    fn child_header(parent: &str) -> SessionHeader {
        SessionHeader {
            parent_session_id: Some(parent.to_string()),
            kind: Some("delegate".to_string()),
            ..SessionHeader::default()
        }
    }

    /// T0-13（主回归）：删除主会话必须级联到**全部后代**（子/孙）——
    /// 嵌套委托会产生多层子会话，旧实现只删一层，孙会话成为孤儿。
    #[tokio::test]
    async fn test_delete_cascades_recursively_to_grandchildren() {
        let store = make_store().await;
        store
            .create("main", &SessionHeader::default())
            .await
            .unwrap();
        store.create("child", &child_header("main")).await.unwrap();
        store.create("grand", &child_header("child")).await.unwrap();
        store
            .append_message("child", &msg("c1", MessageRole::Assistant, "儿童消息"))
            .await
            .unwrap();
        store
            .append_message("grand", &msg("g1", MessageRole::Assistant, "孙消息"))
            .await
            .unwrap();

        store.delete("main").await.unwrap();

        assert!(store.load("main").await.unwrap().is_none());
        assert!(
            store.load("child").await.unwrap().is_none(),
            "子会话必须删除"
        );
        assert!(
            store.load("grand").await.unwrap().is_none(),
            "孙会话必须删除（T0-13：旧实现只删一层）"
        );
        // 三表无残留（孙会话的消息与 FTS 索引也不得留下）
        let conn = store.db.lock().await;
        let rows: i64 = conn
            .query_row("SELECT COUNT(*) FROM session_messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "消息表不得残留被删会话的消息");
        let fts: i64 = conn
            .query_row("SELECT COUNT(*) FROM session_messages_fts", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(fts, 0, "FTS 索引不得残留被删会话的消息");
    }

    /// P1-33 回归：向已删除会话写入必须被拒（此前 `INSERT OR IGNORE` 静默
    /// 重建幽灵根会话——丢 parent、进主列表，且消息进 FTS 可被回忆）。
    #[tokio::test]
    async fn test_append_to_deleted_session_is_not_found() {
        let store = make_store().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        store.delete("s1").await.unwrap();

        let err = store
            .append_message("s1", &msg("m1", MessageRole::User, "幽灵写入"))
            .await
            .expect_err("向已删除会话写入应失败");
        assert!(err.is_not_found(), "应为 not_found 语义：{err}");

        // 幽灵会话不得被重建（会话可见性由 session_meta 决定）
        let metas = store.list_meta().await.unwrap();
        assert!(
            !metas.iter().any(|m| m.session_id == "s1"),
            "不得重建幽灵会话"
        );
    }

    /// T0-13：上限清理从**根会话**递归删整棵树（不留孤儿）。
    #[tokio::test]
    async fn test_enforce_child_session_limit_removes_whole_tree() {
        let store = make_store().await;
        store
            .create("main", &SessionHeader::default())
            .await
            .unwrap();
        for i in 0..3 {
            let child = format!("child-{i}");
            store.create(&child, &child_header("main")).await.unwrap();
            store
                .create(&format!("grand-{i}"), &child_header(&child))
                .await
                .unwrap();
        }
        // 6 个子会话（含孙）> 上限 2 → 清理至 ≤ 2
        store.enforce_child_session_limit(2).await.unwrap();

        let conn = store.db.lock().await;
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM session_meta WHERE parent_session_id IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(left <= 2, "清理后子会话数应 ≤ 上限，实际 {left}");
        // 无孤儿：剩余子会话的父必须存在（旧实现删中间节点，孙会话成孤儿）
        let orphans: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM session_meta m WHERE m.parent_session_id IS NOT NULL
                   AND NOT EXISTS (SELECT 1 FROM session_meta p WHERE p.session_id = m.parent_session_id)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphans, 0, "清理不得留下孤儿会话（T0-13）");
    }

    /// 回退走**增量截断**（`truncate_from`）：只删尾部、前段 seq 不变、FTS 同步收缩。
    ///
    /// 回归背景：此前回退一律走 `rewrite`（整表重写＝全部消息删掉再逐条序列化插入
    /// + FTS 全重建），实测 1300+ 条消息的会话一次回退 1186 ms 主要耗在这里。
    #[tokio::test]
    async fn test_truncate_from_keeps_prefix_and_shrinks_fts() {
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = SessionStore::new(db.clone()).unwrap();
        let header = SessionHeader::default();
        let messages: Vec<StructuredMessage> = (0..5)
            .map(|i| msg(&format!("m{i}"), MessageRole::User, &format!("第 {i} 条")))
            .collect();
        store.rewrite("s1", &header, &messages).await.unwrap();

        store.truncate_from("s1", 3).await.unwrap();

        let (_h, loaded) = store.load("s1").await.unwrap().unwrap();
        assert_eq!(loaded.len(), 3, "只保留前 3 条");
        assert_eq!(loaded[0].id, "m0");
        assert_eq!(loaded[2].id, "m2");

        // seq 未被重编号：前段仍是 0..2 连续
        let seqs: Vec<i64> = {
            let conn = db.lock().await;
            let mut stmt = conn
                .prepare("SELECT seq FROM session_messages WHERE session_id = 's1' ORDER BY seq")
                .unwrap();
            let rows = stmt.query_map([], |r| r.get(0)).unwrap();
            rows.map(|r| r.unwrap()).collect()
        };
        assert_eq!(seqs, vec![0, 1, 2], "前段 seq 不得被重编号");

        // FTS 同步收缩（否则回忆会命中已删除的消息）
        let fts: i64 = {
            let conn = db.lock().await;
            conn.query_row("SELECT COUNT(*) FROM session_messages_fts", [], |r| {
                r.get(0)
            })
            .unwrap()
        };
        assert_eq!(fts, 3, "FTS 应只剩 3 条：{fts}");
    }

    /// `find_seq`：按消息 ID 定位 seq（回退 / 重做的锚点定位入口）。
    ///
    /// 回归背景：此前靠 `get_session` 读**整条链**再线性找位置——1300+ 条消息的
    /// 会话每次回退白读一遍全链，而且回退路径上这样的读不止一处（实测 465 ms
    /// 里有可观比例耗在这里）。
    #[tokio::test]
    async fn test_find_seq_by_message_id() {
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = SessionStore::new(db).unwrap();
        let messages: Vec<StructuredMessage> = (0..5)
            .map(|i| msg(&format!("m{i}"), MessageRole::User, &format!("第 {i} 条")))
            .collect();
        store
            .rewrite("s1", &SessionHeader::default(), &messages)
            .await
            .unwrap();

        assert_eq!(store.find_seq("s1", "m0").await.unwrap(), Some(0));
        assert_eq!(store.find_seq("s1", "m3").await.unwrap(), Some(3));
        assert_eq!(store.find_seq("s1", "不存在").await.unwrap(), None);
        assert_eq!(
            store.find_seq("s2", "m3").await.unwrap(),
            None,
            "不得跨会话串号"
        );
    }

    /// `load_from`：**闭区间**尾部读（回退取被截断消息），损坏行留占位不丢位置。
    #[tokio::test]
    async fn test_load_from_is_inclusive_and_keeps_positions() {
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = SessionStore::new(db.clone()).unwrap();
        let messages: Vec<StructuredMessage> = (0..5)
            .map(|i| msg(&format!("m{i}"), MessageRole::User, &format!("第 {i} 条")))
            .collect();
        store
            .rewrite("s1", &SessionHeader::default(), &messages)
            .await
            .unwrap();

        let tail = store.load_from("s1", 3).await.unwrap();
        assert_eq!(tail.len(), 2, "闭区间：seq 3、4 两条");
        assert_eq!(tail[0].0, 3);
        assert_eq!(tail[0].1.id, "m3");
        assert_eq!(tail[1].0, 4);
        assert_eq!(tail[1].1.id, "m4");
        assert_eq!(
            store.load_from("s1", 0).await.unwrap().len(),
            5,
            "from 0 即全链"
        );

        // 损坏行 → 占位（与 `load` 同口径，保住「位置即 seq」）；`load_after` 则是跳过
        {
            let conn = db.lock().await;
            conn.execute(
                "UPDATE session_messages SET content_parts = '{坏' \
                 WHERE session_id = 's1' AND seq = 4",
                [],
            )
            .unwrap();
        }
        let tail = store.load_from("s1", 4).await.unwrap();
        assert_eq!(tail.len(), 1, "损坏行以占位保留，不丢位置");
        assert_eq!(tail[0].0, 4);
    }

    /// `last_marker_seq`：从链尾反向分页找**最后一个**压缩点（工作集段化起点）。
    ///
    /// 有了它，工作集 rebuild 只需读「压缩点 → 链尾」的段，而不是整条链。
    #[tokio::test]
    async fn test_last_marker_seq_finds_newest_marker() {
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let store = SessionStore::new(db).unwrap();

        // 无压缩点 → None
        let messages: Vec<StructuredMessage> = (0..5)
            .map(|i| msg(&format!("m{i}"), MessageRole::User, &format!("第 {i} 条")))
            .collect();
        store
            .rewrite("s1", &SessionHeader::default(), &messages)
            .await
            .unwrap();
        assert_eq!(store.last_marker_seq("s1").await.unwrap(), None);

        // 两个压缩点（seq 2 与 4）→ 取最后一个
        let mut messages: Vec<StructuredMessage> = (0..6)
            .map(|i| msg(&format!("n{i}"), MessageRole::User, &format!("第 {i} 条")))
            .collect();
        messages[2].compression_marker = true;
        messages[4].compression_marker = true;
        store
            .rewrite("s2", &SessionHeader::default(), &messages)
            .await
            .unwrap();
        assert_eq!(store.last_marker_seq("s2").await.unwrap(), Some(4));

        // 压缩点远在 600 条之前 → 必须跨页找到（页大小 200）
        let mut messages: Vec<StructuredMessage> = (0..600)
            .map(|i| msg(&format!("p{i}"), MessageRole::User, &format!("第 {i} 条")))
            .collect();
        messages[10].compression_marker = true;
        store
            .rewrite("s3", &SessionHeader::default(), &messages)
            .await
            .unwrap();
        assert_eq!(
            store.last_marker_seq("s3").await.unwrap(),
            Some(10),
            "跨页也要找得到最后一个压缩点"
        );
    }

    /// ADR-056 契约：回退水位之后的行**对一切读不可见**。
    ///
    /// 「回退只移水位、不删行」的判别力基座：水位之后的行仍在表里（重做因此零成本），
    /// 任何读路径漏掉可见性条件都会让它们露出来。本测试**穷举公开读面**——
    /// **新增读 API 必须在此补一条断言**，否则漏条件不会被任何测试抓到。
    #[tokio::test]
    async fn test_rollback_watermark_hides_tail_from_all_reads() {
        let (store, recall) = make_store_and_recall().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        for i in 0..5 {
            store
                .append_message(
                    "s1",
                    &msg(&format!("m{i}"), MessageRole::User, &format!("独特词{i}")),
                )
                .await
                .unwrap();
        }
        // 回退到 seq=3 之前：m3 / m4 成为待重做段
        assert_eq!(store.visible_from_seq("s1").await.unwrap(), None);
        store.set_visible_from("s1", 3).await.unwrap();
        assert_eq!(store.visible_from_seq("s1").await.unwrap(), Some(3));

        // ── 存储读面 ──
        let (_, chain) = store.load("s1").await.unwrap().unwrap();
        assert_eq!(chain.len(), 3, "load 只返回可见区");
        assert_eq!(
            store.load_from("s1", 0).await.unwrap().len(),
            3,
            "load_from 不越过水位"
        );
        assert_eq!(
            store.load_after("s1", -1).await.unwrap().len(),
            3,
            "load_after 不越过水位"
        );
        assert_eq!(
            store.load_before("s1", 999, 99).await.unwrap().len(),
            3,
            "load_before（上滚分页）不越过水位"
        );
        assert_eq!(store.last_seq("s1").await.unwrap(), 2, "last_seq = 可见尾");
        assert_eq!(store.find_seq("s1", "m2").await.unwrap(), Some(2));
        assert_eq!(
            store.find_seq("s1", "m3").await.unwrap(),
            None,
            "水位之后的锚点必须定位不到（否则能回退到已回退的位置）"
        );
        assert_eq!(
            store.last_user_seq_before("s1", 999).await.unwrap(),
            Some(2),
            "页边界对齐不越过水位"
        );
        let meta = store.list_meta().await.unwrap();
        assert_eq!(meta.len(), 1);
        // 列表不再统计条数（无消费者，见 `list_meta` 的说明）；可见性对**时间**的
        // 约束改由这条断言兜住：列表时间必须等于可见区最后一条的 ts，
        // 不得漂到水位之后的 m3/m4（时间口径的倒序/回退判别在新测试
        // `test_list_meta_last_time_is_last_visible_message_not_max_ts` 里）。
        let visible_last_ts = chain.last().map(|m| m.time.created);
        assert_eq!(
            meta[0].last_message_at, visible_last_ts,
            "列表时间 = 可见区最后一条消息的 ts"
        );

        // ── 检索读面（SessionRecall）──
        assert!(
            recall.search("独特词3", 10, None).await.unwrap().is_empty(),
            "FTS 不得搜到已回退内容"
        );
        assert_eq!(recall.search("独特词2", 10, None).await.unwrap().len(), 1);
        let window = recall.window("s1", 4, 2).await.unwrap();
        assert!(
            window.iter().all(|m| m.seq < 3),
            "回忆窗口不得露出水位之后的内容: {:?}",
            window.iter().map(|m| m.seq).collect::<Vec<_>>()
        );
        assert_eq!(
            recall.messages_since("s1", -1, 99).await.unwrap().len(),
            3,
            "会话内增量不越过水位"
        );
        assert!(
            recall
                .recent_since(0, 99)
                .await
                .unwrap()
                .iter()
                .all(|m| m.seq < 3),
            "跨会话增量（演化材料）不得含已回退内容"
        );
    }

    /// 列表排序键 = **最后一条可见消息的 ts**，不是「最大的 ts」。
    ///
    /// 两种口径在 ts 单调时结果相同，但：
    /// - 性能：`MAX(ts)` 要扫完该会话全部可见行才能定值（实测 62 会话 / 18 万条
    ///   **993 ms**）；`ORDER BY seq DESC LIMIT 1` 走同一个 `(session_id, seq)` 索引
    ///   **拿到第一条即停**（**0.2 ms**）。
    /// - 语义：这条查询回答的是「最后一条消息是什么时候」。全库 18 万组相邻消息里
    ///   有 5 组 ts 略倒序（时钟回拨 / 并发写），此时「最后一条的 ts」才是用户在
    ///   列表上看到的那个时间。
    ///
    /// 判别力：本测试把中间那条的 ts 设成最大，改回 `MAX(ts)` 会得到 9000 → 必红。
    #[tokio::test]
    async fn test_list_meta_last_time_is_last_visible_message_not_max_ts() {
        let (store, _recall) = make_store_and_recall().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        // 三条消息，人为让第 2 条（seq=1）的 ts 最大
        for (id, created) in [("a", 1_000_i64), ("bb", 9_000), ("ccc", 5_000)] {
            let mut m = msg(id, MessageRole::User, id);
            m.time.created = created;
            store.append_message("s1", &m).await.unwrap();
        }
        let meta = store.list_meta().await.unwrap();
        assert_eq!(meta.len(), 1);
        assert_eq!(
            meta[0].last_message_at,
            Some(5_000),
            "应取最后一条（seq=2）的 ts，而不是最大 ts 9000"
        );
        // 回退到 seq=2 之前：只剩 a / bb 可见 → 排序键回到 bb 的 9000
        store.set_visible_from("s1", 2).await.unwrap();
        assert_eq!(
            store.list_meta().await.unwrap()[0].last_message_at,
            Some(9_000),
            "回退后应取可见区最后一条（seq=1）的 ts"
        );
    }

    /// 重做 = 水位移回 `NULL`：行从未离开表，所以**一切原样恢复**——正文、FTS 命中、
    /// 派生列（`first_request_tokens` 基线）都不需要重建。
    #[tokio::test]
    async fn test_redo_restores_chain_fts_and_baseline() {
        let (store, recall) = make_store_and_recall().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        store
            .append_message("s1", &msg("u0", MessageRole::User, "问题"))
            .await
            .unwrap();
        let mut a1 = msg("a1", MessageRole::Assistant, "回答一");
        a1.tokens.input = 100;
        store.append_message("s1", &a1).await.unwrap();
        store
            .append_message("s1", &msg("u2", MessageRole::User, "独特词二"))
            .await
            .unwrap();

        // 回退到 seq=1（把基线行遮到水位之后）
        store.set_visible_from("s1", 1).await.unwrap();
        assert_eq!(store.load("s1").await.unwrap().unwrap().1.len(), 1);
        assert_eq!(
            store.list_meta().await.unwrap()[0].first_request_tokens,
            None,
            "基线行被遮 → 基线降级为未知（不是残留旧值）"
        );
        assert!(recall
            .search("独特词二", 10, None)
            .await
            .unwrap()
            .is_empty());

        // 重做
        let restored = store.clear_visible_from("s1").await.unwrap();
        assert_eq!(restored, 2, "恢复条数 = 链尾 - 水位 + 1");
        assert_eq!(store.load("s1").await.unwrap().unwrap().1.len(), 3);
        assert_eq!(
            store.list_meta().await.unwrap()[0].first_request_tokens,
            Some(100),
            "重做把基线也带回来（行从未离开表——这是水位的核心收益）"
        );
        assert_eq!(recall.search("独特词二", 10, None).await.unwrap().len(), 1);
        // 一次性：再次重做无可恢复数据
        assert_eq!(store.clear_visible_from("s1").await.unwrap(), 0);
    }

    /// 回退后落新消息：待重做段被**物理清理**（新消息要占那段 seq），水位清空 →
    /// 重做不再可用。清理与插入同事务（崩在中途整体回滚，重做段仍完整）。
    #[tokio::test]
    async fn test_append_after_rollback_drops_redo_segment() {
        let (store, _recall) = make_store_and_recall().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        for i in 0..4 {
            store
                .append_message("s1", &msg(&format!("m{i}"), MessageRole::User, "x"))
                .await
                .unwrap();
        }
        store.set_visible_from("s1", 2).await.unwrap();

        let seq = store
            .append_message("s1", &msg("new", MessageRole::User, "新问题"))
            .await
            .unwrap();
        assert_eq!(seq, 2, "新消息复用待重做段的起点");
        assert_eq!(store.visible_from_seq("s1").await.unwrap(), None);
        let (_, chain) = store.load("s1").await.unwrap().unwrap();
        assert_eq!(chain.len(), 3);
        assert_eq!(chain[2].id, "new");
        assert_eq!(
            store.find_seq("s1", "m3").await.unwrap(),
            None,
            "待重做段已物理删除"
        );
        assert_eq!(
            store.clear_visible_from("s1").await.unwrap(),
            0,
            "重做不再可用"
        );
    }

    /// 回退只叠一层：第二次回退**丢弃**第一次的待重做段（旧的那层已没有回到路径——
    /// 重做永远恢复到全可见），新待重做段 =「本次锚点 → 原可见尾」。
    #[tokio::test]
    async fn test_second_rollback_discards_previous_redo_segment() {
        let (store, _recall) = make_store_and_recall().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        for i in 0..8 {
            store
                .append_message("s1", &msg(&format!("m{i}"), MessageRole::User, "x"))
                .await
                .unwrap();
        }
        store.set_visible_from("s1", 5).await.unwrap(); // 待重做 5..7
        store.set_visible_from("s1", 3).await.unwrap(); // 丢弃 5..7，待重做 3..4
        assert_eq!(store.visible_from_seq("s1").await.unwrap(), Some(3));

        assert_eq!(
            store.clear_visible_from("s1").await.unwrap(),
            2,
            "只恢复 3..4（第一次的 5..7 已在第二次回退时丢弃）"
        );
        let (_, chain) = store.load("s1").await.unwrap().unwrap();
        assert_eq!(
            chain.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            vec!["m0", "m1", "m2", "m3", "m4"]
        );
    }

    /// 物理删除（清空会话 / 彻底删）与水位的关系：覆盖待重做段 → 水位失效；
    /// 只删可见区尾部 → 水位保持。
    #[tokio::test]
    async fn test_truncate_clears_watermark_when_overlapping() {
        let (store, _recall) = make_store_and_recall().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        for i in 0..5 {
            store
                .append_message("s1", &msg(&format!("m{i}"), MessageRole::User, "x"))
                .await
                .unwrap();
        }
        store.set_visible_from("s1", 3).await.unwrap(); // 待重做 3..4

        // 删可见区尾部（seq>=4）→ 水位（3）未被覆盖，保持
        store.truncate_from("s1", 4).await.unwrap();
        assert_eq!(
            store.visible_from_seq("s1").await.unwrap(),
            Some(3),
            "只删可见区尾部，待重做段仍在"
        );

        // 删到水位之前（seq>=2）→ 待重做段一起消失，水位必须清空
        store.truncate_from("s1", 2).await.unwrap();
        assert_eq!(store.visible_from_seq("s1").await.unwrap(), None);
        assert_eq!(store.load("s1").await.unwrap().unwrap().1.len(), 2);
    }

    /// **量化**（不进 CI）：5500 条链上「跨压缩点回退」两种实现的开销差。
    ///
    /// 旧路径（回退 fallback）= 读全链 + 整表重写（删 5500 行 + 逐条序列化重插 +
    /// FTS 全重建）；新路径 = 移可见水位 + 重建段（压缩点被遮后就只剩可见区那几行）。
    ///
    /// ```text
    /// cargo test -p tianyan-core --lib benchmark_cross_compression_rollback -- --ignored --nocapture
    /// ```
    ///
    /// 内存库 + debug 构建：绝对值比生产库乐观，看**相对量级**。
    #[tokio::test]
    #[ignore = "性能量化：手动跑"]
    async fn benchmark_cross_compression_rollback() {
        let store = make_store().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        let mut msgs: Vec<StructuredMessage> = (0..5500)
            .map(|i| {
                msg(
                    &format!("m{i}"),
                    MessageRole::User,
                    &format!("第 {i} 条消息，用于量化跨压缩点回退的开销"),
                )
            })
            .collect();
        msgs[5000].compression_marker = true;
        store
            .rewrite("s1", &SessionHeader::default(), &msgs)
            .await
            .unwrap();

        // 旧：回退到 seq=10 之前（落点在压缩点之前）→ 读全链 + 整表重写
        let t = std::time::Instant::now();
        let chain = store.load("s1").await.unwrap().unwrap().1;
        store
            .rewrite("s1", &SessionHeader::default(), &chain[..10])
            .await
            .unwrap();
        let old_ms = t.elapsed().as_millis();

        store
            .rewrite("s1", &SessionHeader::default(), &msgs)
            .await
            .unwrap();

        // 新：移水位 + 重建段（= rebuild 干的三步：可见尾 / 最后压缩点 / 读段）
        let t = std::time::Instant::now();
        store.set_visible_from("s1", 10).await.unwrap();
        let last = store.last_seq("s1").await.unwrap();
        let start = store.last_marker_seq("s1").await.unwrap().unwrap_or(0);
        let seg = store.load_from("s1", start).await.unwrap();
        let new_ms = t.elapsed().as_millis();

        println!(
            "跨压缩点回退（5500 条，压缩点 5000 → 回退到 10）: 旧 {old_ms} ms / 新 {new_ms} ms；\
             新路径段长 {} 条（可见尾 {last}，段起点 {start}）",
            seg.len()
        );
        assert_eq!(seg.len(), 10, "段 = [压缩点(无) .. 可见尾] = 可见区");
    }

    /// **量化**（不进 CI）：`append_message` 的开销构成——取号（`MAX(seq)+1`
    /// 索引查找）只占多少。用来回答「seq 的原子 +1 值不值得换 UUID/ULID」。
    ///
    /// ```text
    /// cargo test -p tianyan-core --lib benchmark_append_seq_allocation_cost -- --ignored --nocapture
    /// ```
    #[tokio::test]
    #[ignore = "性能量化：手动跑"]
    async fn benchmark_append_seq_allocation_cost() {
        let store = make_store().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        // 预置 2000 条（让 `MAX(seq)` 的索引深度真实一点，而不是空表）
        let msgs: Vec<StructuredMessage> = (0..2000)
            .map(|i| {
                msg(
                    &format!("m{i}"),
                    MessageRole::User,
                    &format!("第 {i} 条消息，用于量化取号开销"),
                )
            })
            .collect();
        store
            .rewrite("s1", &SessionHeader::default(), &msgs)
            .await
            .unwrap();

        const N: usize = 1000;
        // ① 单独跑「取号」这一条 SQL（与 append 内部完全同形）
        let t = std::time::Instant::now();
        for _ in 0..N {
            let conn = store.db.lock().await;
            let _seq: i64 = conn
                .query_row(
                    "SELECT COALESCE(MAX(seq), -1) + 1 FROM session_messages WHERE session_id = ?1",
                    rusqlite::params!["s1"],
                    |r| r.get(0),
                )
                .unwrap();
        }
        let alloc_us = t.elapsed().as_micros() / N as u128;

        // ② 整条 append（取号 + 序列化 + INSERT + FTS + 基线 + 活跃时间，单事务）
        let t = std::time::Instant::now();
        for i in 0..N {
            store
                .append_message("s1", &msg(&format!("new{i}"), MessageRole::User, "新消息"))
                .await
                .unwrap();
        }
        let append_us = t.elapsed().as_micros() / N as u128;

        println!(
            "2000 条链 / {N} 次：取号 {alloc_us} µs，整条 append {append_us} µs\
             （取号占比 {}%）",
            (alloc_us * 100).checked_div(append_us).unwrap_or(0)
        );
    }

    /// `message_id` 唯一性（兜底加固）：同会话重复 ID 必须**写入失败**。
    ///
    /// `find_seq` 用 `LIMIT 1` 取一条来定位回退锚点——ID 重复时它会「取到哪条
    /// 算哪条」，回退就静默错位。唯一索引把这个问题挡在写入侧。
    /// 唯一性是**会话内**的（跨会话同名 ID 仍允许）。
    #[tokio::test]
    async fn test_duplicate_message_id_is_rejected() {
        let store = make_store().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        store
            .append_message("s1", &msg("dup", MessageRole::User, "第一次"))
            .await
            .unwrap();
        let err = store
            .append_message("s1", &msg("dup", MessageRole::User, "重复 ID"))
            .await
            .expect_err("重复 message_id 应被唯一索引拒绝");
        assert!(err.to_string().contains("消息写入失败"), "{err}");
        assert_eq!(
            store.load("s1").await.unwrap().unwrap().1.len(),
            1,
            "失败的写入不得留下半条消息"
        );

        // 跨会话同名 ID 允许（唯一性只在会话内成立）
        store.create("s2", &SessionHeader::default()).await.unwrap();
        store
            .append_message("s2", &msg("dup", MessageRole::User, "另一会话"))
            .await
            .unwrap();
    }

    // ── 会话归档与保留（ADR-061）───────────────────────────────────

    /// 用指定 `created_at` 建空会话（无消息 → 「最后活动」取 `created_at`）。
    async fn create_with_created_at(store: &SessionStore, id: &str, created_ms: i64) {
        let header = SessionHeader {
            created_at: chrono::DateTime::from_timestamp_millis(created_ms),
            ..Default::default()
        };
        store.create(id, &header).await.unwrap();
    }

    /// 归档：从主列表消失、出现在归档视图、取消归档后回到主列表。
    #[tokio::test]
    async fn test_archive_hides_from_main_list_and_restores() {
        let store = make_store().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        store.create("s2", &SessionHeader::default()).await.unwrap();

        assert_eq!(store.list_meta().await.unwrap().len(), 2);
        assert!(store.list_archived_meta().await.unwrap().is_empty());

        store.set_archived("s1", true).await.unwrap();
        let main = store.list_meta().await.unwrap();
        assert_eq!(main.len(), 1, "归档会话必须从主列表消失");
        assert_eq!(main[0].session_id, "s2");
        let archived = store.list_archived_meta().await.unwrap();
        assert_eq!(archived.len(), 1, "归档视图应只含归档会话");
        assert_eq!(archived[0].session_id, "s1");
        assert!(archived[0].archived_at.is_some(), "归档时间必须落库");

        store.set_archived("s1", false).await.unwrap();
        assert_eq!(
            store.list_meta().await.unwrap().len(),
            2,
            "取消归档应回到主列表"
        );
        assert!(store.list_archived_meta().await.unwrap().is_empty());
    }

    /// 不存在的会话归档 → not_found（不静默成功：否则前端把「没归档」当已归档）。
    #[tokio::test]
    async fn test_set_archived_missing_session_is_not_found() {
        let store = make_store().await;
        let err = store
            .set_archived("missing", true)
            .await
            .expect_err("不存在的会话应报错");
        assert!(err.is_not_found(), "错误语义应为 not_found：{err}");
    }

    /// 重复归档**不刷新**时间戳：否则保留任务每轮都把「归档满 N 天删除」的
    /// 倒计时推后，归档会话永远删不掉。
    #[tokio::test]
    async fn test_repeated_archive_keeps_first_timestamp() {
        let store = make_store().await;
        store.create("s1", &SessionHeader::default()).await.unwrap();
        store.set_archived("s1", true).await.unwrap();
        assert!(store.list_archived_meta().await.unwrap()[0]
            .archived_at
            .is_some());

        // 手工把归档时间推到 10 天前（模拟「归档已久」）；再归档一次不得改动它
        let past = chrono::Utc::now().timestamp_millis() - 10 * 86_400_000;
        {
            let conn = store.db.lock().await;
            conn.execute(
                "UPDATE session_meta SET archived_at = ?1 WHERE session_id = 's1'",
                rusqlite::params![past],
            )
            .unwrap();
        }
        store.set_archived("s1", true).await.unwrap();

        let readback = store.list_archived_meta().await.unwrap()[0]
            .archived_at
            .unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        assert!(
            readback < now - 9 * 86_400_000,
            "重复归档不得刷新时间戳（读回 {readback}，now {now}）"
        );
    }

    /// 自动归档只碰「闲置未归档的主会话」：新鲜的不动、子会话不单独动、
    /// 演化任务产物不动、已归档的不重复处理。
    #[tokio::test]
    async fn test_archive_idle_before_only_touches_idle_unarchived_roots() {
        let store = make_store().await;
        let now = chrono::Utc::now().timestamp_millis();
        let long_ago = now - 200 * 86_400_000;

        create_with_created_at(&store, "s-idle", long_ago).await;
        create_with_created_at(&store, "s-fresh", now).await;
        // 子会话（即使很旧也不单独归档——随主会话走）
        let child_header = SessionHeader {
            created_at: chrono::DateTime::from_timestamp_millis(long_ago),
            parent_session_id: Some("s-fresh".to_string()),
            ..Default::default()
        };
        store.create("s-child", &child_header).await.unwrap();
        // 演化任务产物（不在主列表，也不归保留策略管）
        create_with_created_at(&store, "evolution-123", long_ago).await;
        // 已归档（不同轮次重复处理）
        create_with_created_at(&store, "s-archived", long_ago).await;
        store.set_archived("s-archived", true).await.unwrap();

        let archived = store
            .archive_idle_before(now - 90 * 86_400_000)
            .await
            .unwrap();
        assert_eq!(archived, vec!["s-idle".to_string()], "只有闲置主会话被归档");

        let ids: Vec<String> = store
            .list_archived_meta()
            .await
            .unwrap()
            .into_iter()
            .map(|m| m.session_id)
            .collect();
        assert!(ids.contains(&"s-idle".to_string()));
        assert!(ids.contains(&"s-archived".to_string()), "原有归档保持不变");
        assert!(!ids.contains(&"s-fresh".to_string()), "新鲜会话不得归档");
        assert!(!ids.contains(&"s-child".to_string()), "子会话不单独归档");
        assert!(
            !ids.contains(&"evolution-123".to_string()),
            "演化产物不进保留策略"
        );
    }

    /// 删除只清「归档过期」的会话，且**级联**子会话；未到期的归档必须留着。
    #[tokio::test]
    async fn test_purge_archived_before_deletes_expired_with_cascade() {
        let store = make_store().await;
        let now = chrono::Utc::now().timestamp_millis();

        store
            .create("s-root", &SessionHeader::default())
            .await
            .unwrap();
        store
            .append_message("s-root", &msg("m1", MessageRole::User, "根会话"))
            .await
            .unwrap();
        let child_header = SessionHeader {
            parent_session_id: Some("s-root".to_string()),
            ..Default::default()
        };
        store.create("s-child", &child_header).await.unwrap();
        store
            .append_message("s-child", &msg("m2", MessageRole::User, "子会话"))
            .await
            .unwrap();
        // 归档但未到期
        store
            .create("s-recent", &SessionHeader::default())
            .await
            .unwrap();
        store.set_archived("s-recent", true).await.unwrap();

        store.set_archived("s-root", true).await.unwrap();
        let past = now - 200 * 86_400_000;
        {
            let conn = store.db.lock().await;
            conn.execute(
                "UPDATE session_meta SET archived_at = ?1 WHERE session_id = 's-root'",
                rusqlite::params![past],
            )
            .unwrap();
        }

        let removed = store
            .purge_archived_before(now - 180 * 86_400_000)
            .await
            .unwrap();
        assert_eq!(removed, vec!["s-root".to_string()]);

        assert!(
            store.load("s-root").await.unwrap().is_none(),
            "归档过期的根会话应被物理删除"
        );
        assert!(
            store.load("s-child").await.unwrap().is_none(),
            "子会话必须级联删除"
        );
        assert!(
            store.load("s-recent").await.unwrap().is_some(),
            "未到期的归档会话必须保留"
        );
    }

    /// 未归档的会话永不被删除（删除只认 `archived_at`，不认「老」）。
    #[tokio::test]
    async fn test_purge_never_touches_unarchived_sessions() {
        let store = make_store().await;
        let now = chrono::Utc::now().timestamp_millis();
        create_with_created_at(&store, "s-old-but-live", now - 1000 * 86_400_000).await;

        let removed = store.purge_archived_before(now).await.unwrap();
        assert!(removed.is_empty(), "未归档的会话不得被 purge 删除");
        assert!(store.exists("s-old-but-live").await.unwrap());
    }
}
