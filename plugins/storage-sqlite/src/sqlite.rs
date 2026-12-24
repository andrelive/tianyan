//! SQLite 存储后端 —— 替代 LocalFileBackend。
//!
//! 所有 VFS 条目内容存储在 SQLite 的 `vfs_entries` 表中，
//! 使用 URI 作为主键。

use async_trait::async_trait;

use std::sync::Arc;

use tianyan::common::error::{Result, TianyanError};
use tianyan::common::types::{ContentLevel, EntryMetadata, TianyanUri};
use tianyan::db::Database;
use tianyan::memory::normalize_entity_id;
use tianyan::vfs::ExtractedEntity;
use tianyan::vfs::{ContextEntry, EntryAttributes, StorageBackend, CURRENT_SCHEMA_VERSION};
use tianyan::vfs::{DuplicatePair, EntityStat, FactSubject, StructureOverview};
use tianyan::vfs::{RelationKind, RelationNode, RelationSlice, VfsRelation};

/// 基于 SQLite 的 VFS 存储后端。
#[derive(Clone)]
pub struct SqliteBackend {
    db: Arc<Database>,
}

/// 解析存储层时间戳字符串（兼容 SQLite `datetime('now')` 格式与 RFC3339）。
///
/// SQLite `datetime('now')` 产出 `YYYY-MM-DD HH:MM:SS`（UTC，秒级），
/// 并非 RFC3339——此前仅按 RFC3339 解析，失败后条目时间退回
/// `EntryMetadata::new` 的构造时刻（`Utc::now()`），导致时间信息失真。
fn parse_stored_timestamp(ts: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(ts) {
        return Some(t.with_timezone(&chrono::Utc));
    }
    chrono::NaiveDateTime::parse_from_str(ts, "%Y-%m-%d %H:%M:%S")
        .ok()
        .map(|naive| naive.and_utc())
}

impl SqliteBackend {
    /// 使用共享的 SqliteDb 创建后端。
    /// Schema 应已由 `SqliteDb::init_all_schemas()` 创建。
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    /// 确保 `vfs_entries` 表存在（历史兼容 + 插件独立使用兜底）。
    ///
    /// **单一事实源是 core 的 `SCHEMA_SQL` + 版本化迁移**（ADR-060）：`initialize()`
    /// 会先调 `Database::init_schemas()`，这里只兜底「插件被单独使用」的场景。
    /// 此前 relations / aliases / entities 的 DDL 在 core 与插件各写一份，改一处
    /// 漏一处（本次改造前实际发生过）。
    pub async fn ensure_schema(&self) -> Result<()> {
        let conn = self.db.lock().await;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS vfs_entries (
                uri              TEXT PRIMARY KEY,
                is_directory     INTEGER DEFAULT 0,
                abstract_content TEXT,
                overview_content TEXT,
                detail_content   TEXT,
                created_at       TEXT DEFAULT (datetime('now')),
                updated_at       TEXT DEFAULT (datetime('now')),
                importance       REAL NOT NULL DEFAULT 0.5,
                access_count     INTEGER NOT NULL DEFAULT 0,
                last_accessed    TEXT
            );",
        )
        .map_err(|e| TianyanError::Custom(format!("存储后端错误：创建 vfs_entries 表失败: {e}")))?;
        Ok(())
    }
}

#[async_trait]
impl StorageBackend for SqliteBackend {
    /// 初始化 SQLite VFS 后端：先跑 core 的 schema + 版本化迁移（单一事实源），
    /// 再兜底 `vfs_entries`（插件被单独使用时）。
    async fn initialize(&self) -> Result<()> {
        self.db.init_schemas().await?;
        self.ensure_schema().await?;
        tracing::info!("SQLite VFS 后端已初始化");
        Ok(())
    }

    /// 检查指定 URI 的条目是否存在。
    async fn exists(&self, uri: &TianyanUri) -> Result<bool> {
        let conn = self.db.lock().await;
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM vfs_entries WHERE uri = ?1",
                rusqlite::params![uri.to_string()],
                |r| r.get(0),
            )
            // SQL 故障不得折叠为"不存在"（上层会据此误判条目缺失并跳过/重建）
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：存在性查询失败: {e}")))?;
        Ok(count > 0)
    }

    /// 读取指定 URI 的完整条目（含 L0/L1/L2 三层内容）。
    async fn read_entry(&self, uri: &TianyanUri) -> Result<ContextEntry> {
        let conn = self.db.lock().await;
        let uri_str = uri.to_string();

        conn.query_row(
            "SELECT is_directory, abstract_content, overview_content, detail_content,
                    created_at, updated_at, importance, access_count, last_accessed
             FROM vfs_entries WHERE uri = ?1",
            rusqlite::params![&uri_str],
            |row| {
                let is_dir: bool = row.get::<_, i32>(0)? != 0;
                let created_at: Option<String> = row.get(4)?;
                let updated_at: Option<String> = row.get(5)?;
                let mut metadata = EntryMetadata::new(uri.clone(), "unknown");
                metadata.is_directory = is_dir;
                // 重要性从结构化列读。早期它只活在记忆 detail 的 markdown 里，
                // 这里重建元数据时取默认 0.5 —— 界面 131 条清一色 0.50 就是这个原因。
                metadata.importance = row.get::<_, f64>("importance").unwrap_or(0.5) as f32;
                metadata.access_count = row.get::<_, i64>("access_count").unwrap_or(0) as u64;
                metadata.last_accessed = row
                    .get::<_, Option<String>>("last_accessed")
                    .ok()
                    .flatten()
                    .and_then(|s| parse_stored_timestamp(&s));
                if let Some(ref ts) = created_at {
                    if let Some(t) = parse_stored_timestamp(ts) {
                        metadata.created_at = t;
                    }
                }
                if let Some(ref ts) = updated_at {
                    if let Some(t) = parse_stored_timestamp(ts) {
                        metadata.updated_at = t;
                    }
                }
                Ok(ContextEntry {
                    schema_version: CURRENT_SCHEMA_VERSION,
                    abstract_content: row.get(1)?,
                    overview_content: row.get(2)?,
                    detail_content: row.get(3)?,
                    metadata,
                })
            },
        )
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => TianyanError::not_found(uri_str.clone()),
            other => TianyanError::Custom(format!("存储后端错误：读取条目失败: {other}")),
        })
    }

    /// 写入完整的条目内容（UPSERT 语义）。
    async fn write_entry(&self, entry: &ContextEntry) -> Result<()> {
        let conn = self.db.lock().await;
        let uri = entry.uri().to_string();
        let is_dir = entry.metadata.is_directory as i32;

        conn.execute(
            "INSERT INTO vfs_entries
             (uri, is_directory, abstract_content, overview_content, detail_content,
              updated_at, importance, access_count, last_accessed)
             VALUES (?1, ?2, ?3, ?4, ?5, datetime('now'), ?6, ?7, ?8)
             ON CONFLICT(uri) DO UPDATE SET
                is_directory = excluded.is_directory,
                abstract_content = excluded.abstract_content,
                overview_content = excluded.overview_content,
                detail_content = excluded.detail_content,
                updated_at = excluded.updated_at,
                importance = excluded.importance,
                access_count = excluded.access_count,
                last_accessed = excluded.last_accessed",
            rusqlite::params![
                uri,
                is_dir,
                entry.abstract_content,
                entry.overview_content,
                entry.detail_content,
                entry.metadata.importance as f64,
                entry.metadata.access_count as i64,
                entry.metadata.last_accessed.map(|t| t.to_rfc3339()),
            ],
        )
        .map_err(|e| TianyanError::Custom(format!("存储后端错误：写入条目失败: {e}")))?;
        Ok(())
    }

    /// 写条目属性（ADR-062 §2.2）：只更新传入的字段。
    ///
    /// **不碰 `updated_at`**：改属性不是改内容，摘要任务的「内容是否变更」判据
    /// 依赖 `updated_at`，误碰会让它把条目当脏数据重算摘要与向量。
    async fn set_attributes(&self, uri: &TianyanUri, attributes: &EntryAttributes) -> Result<()> {
        let conn = self.db.lock().await;
        let importance = attributes.importance.map(f64::from);
        let updated = conn
            .execute(
                "UPDATE vfs_entries
                    SET importance = COALESCE(?2, importance),
                        topic = COALESCE(?3, topic)
                  WHERE uri = ?1",
                rusqlite::params![uri.to_string(), importance, attributes.topic],
            )
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：写入条目属性失败: {e}")))?;
        if updated == 0 {
            // 属性写不进去必须可见：排序、合并与淘汰都依赖它，静默成功会让人以为写了。
            return Err(TianyanError::not_found(format!(
                "存储后端错误：条目不存在，无法写入属性: {uri}"
            )));
        }
        Ok(())
    }

    /// 删除指定 URI 及其所有子条目。
    ///
    /// 使用 `substr` 做精确前缀匹配（而非 LIKE）：LIKE 会把 URI 中的
    /// `%`/`_` 当作通配符，且 `uri%` 会误删同前缀的兄弟条目
    /// （如删除 `.../ab` 时连带删除 `.../abc`）。
    ///
    /// 长度用 SQL 侧 `length()`（按字符计）而非 Rust 的 `str::len()`（按字节）：
    /// 两者单位不同，URI 含非 ASCII 字符时字节数会大于字符数 → 前缀匹配失效。
    async fn delete_entry(&self, uri: &TianyanUri) -> Result<()> {
        let mut conn = self.db.lock().await;
        let uri_str = uri.to_string();
        // 子条目前缀：URI + "/"，仅匹配直接或间接子条目。
        let dir_prefix = format!("{}/", uri_str);

        // 全部级联在**同一事务**内：此前 6 段各自自动提交，删到一半失败/崩溃会留下
        // 「内容删了、关系/事实还在」或反过来的中间态。`deleted == 0` 时直接 return
        // Err，tx 未 commit 即 drop（自动回滚）。
        let tx = conn
            .transaction()
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：删除条目事务失败: {e}")))?;
        let deleted = tx
            .execute(
                "DELETE FROM vfs_entries WHERE uri = ?1 OR substr(uri, 1, length(?2)) = ?2",
                rusqlite::params![&uri_str, &dir_prefix],
            )
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：删除条目失败: {e}")))?;

        if deleted == 0 {
            return Err(TianyanError::not_found(uri_str));
        }
        // 关系派生索引级联清理（ADR-058）：不删会留下悬空边——`related` 会把已删除
        // 的条目当成邻居返回，模型据此 `vfs_read` 才撞 not_found。与内容删除同一把锁
        // 内完成，避免「内容删了、边还在」的中间态。
        tx.execute(
            "DELETE FROM vfs_relations
             WHERE from_uri = ?1 OR substr(from_uri, 1, length(?2)) = ?2
                OR to_uri = ?1 OR substr(to_uri, 1, length(?2)) = ?2",
            rusqlite::params![&uri_str, &dir_prefix],
        )
        .map_err(|e| TianyanError::Custom(format!("存储后端错误：清理关系失败: {e}")))?;
        // 别名清理：只删「目标是被删条目」的别名（`new_uri = ?1`）——那会把边重定向
        // 到不存在的 URI。**不能删 `old_uri = ?1`**：移动流程里 `move_relations` 刚写入
        // 「旧 URI → 新 URI」，随后 `move_entry` 调 `delete_entry(source)` 清源条目，
        // 删掉它就等于把刚建立的别名抹掉（实测：入边回退成指向已删除的旧 URI）。
        tx.execute(
            "DELETE FROM vfs_aliases WHERE new_uri = ?1",
            rusqlite::params![&uri_str],
        )
        .map_err(|e| TianyanError::Custom(format!("存储后端错误：清理别名失败: {e}")))?;
        // 结构层级联（ADR-059）：条目-实体关联与事实按同一前缀清理；无主实体
        // （已不被任何条目/事实引用）一并删除，避免实体表只增不减。
        tx.execute(
            "DELETE FROM vfs_entry_entities
             WHERE uri = ?1 OR substr(uri, 1, length(?2)) = ?2",
            rusqlite::params![&uri_str, &dir_prefix],
        )
        .map_err(|e| TianyanError::Custom(format!("存储后端错误：清理实体关联失败: {e}")))?;
        tx.execute(
            "DELETE FROM vfs_facts
             WHERE source_uri = ?1 OR substr(source_uri, 1, length(?2)) = ?2",
            rusqlite::params![&uri_str, &dir_prefix],
        )
        .map_err(|e| TianyanError::Custom(format!("存储后端错误：清理事实失败: {e}")))?;
        // 「无主」判据必须**含事实侧引用**：`ensure_entity_on`（FactsRepo::put 同事务）
        // 只建 `vfs_entities` 行、不建 `vfs_entry_entities` 关联——只查 entry_entities 会把
        // 「只被事实引用」的实体连根删掉（kind/name/aliases 丢、subject 悬空）。
        tx.execute(
            "DELETE FROM vfs_entities
             WHERE id NOT IN (SELECT entity_id FROM vfs_entry_entities)
               AND id NOT IN (SELECT DISTINCT subject FROM vfs_facts)",
            [],
        )
        .map_err(|e| TianyanError::Custom(format!("存储后端错误：清理无主实体失败: {e}")))?;
        tx.commit()
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：提交删除事务失败: {e}")))?;
        Ok(())
    }

    /// 原子自增访问计数（见 trait 文档）。口径 = `should_touch_access`：
    /// `is_directory = 0 OR detail_content IS NOT NULL`（纯容器目录不计）。
    ///
    /// `strftime` 产出 UTC 的 RFC3339（`2026-12-24T12:00:00Z`），读侧
    /// `parse_stored_timestamp` 能直接解。
    async fn touch_access_atomic(&self, uri: &str) -> Result<bool> {
        let conn = self.db.lock().await;
        conn.execute(
            "UPDATE vfs_entries SET access_count = access_count + 1,
                    last_accessed = strftime('%Y-%m-%dT%H:%M:%SZ', 'now')
              WHERE uri = ?1
                AND (is_directory = 0 OR detail_content IS NOT NULL)",
            rusqlite::params![uri],
        )
        .map_err(|e| TianyanError::Custom(format!("存储后端错误：访问计数自增失败: {e}")))?;
        Ok(true)
    }

    /// 列出指定 URI 下的一级子条目（基于**主键范围**过滤）。
    ///
    /// 用范围比较 `uri >= '{prefix}/' AND uri < '{prefix}0'` 而不是
    /// `substr(uri,1,length(?1)) = ?1`：
    ///
    /// - 函数包裹列 ⇒ SQLite 用不上 `uri` 主键索引，每条列目录都是**全表扫描**
    ///   （实测：1.1 GB / 1278 条目的库上，150 个技能各列一次附件 → 技能列表接口
    ///   2.2 秒；单个 30 附件的大技能详情 0.9 秒）；
    /// - 范围下界 `prefix + '/'` 与上界 `prefix + '0'` 之间**恰好**是该前缀的全部
    ///   后代：下一个字符是 `/`(0x2F) < `0`(0x30)，而兄弟条目（`x-y` 的 `-`、
    ///   `x2` 的 `2`）都落在范围外。TEXT 默认 BINARY 排序，按字节比较，无歧义。
    ///
    /// 仍然不用 `LIKE`：LIKE 会把 URI 里的 `%`/`_` 当通配符（与 [`Self::delete_entry`]
    /// 同一口径的顾虑）。二级以下的后代仍由下面 Rust 侧按 `/` 过滤。
    async fn list_directory(&self, uri: &TianyanUri) -> Result<Vec<ContextEntry>> {
        let conn = self.db.lock().await;
        let prefix = format!("{}/", uri);
        // 只列出一级子条目：匹配 prefix，且 prefix 之后不含 '/'
        let upper = format!("{uri}0");

        let mut stmt = conn
            .prepare(
                "SELECT uri, is_directory, abstract_content, overview_content, detail_content,
                        created_at, updated_at
                 FROM vfs_entries WHERE uri >= ?1 AND uri < ?2",
            )
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：查询目录失败: {e}")))?;

        let prefix_len = prefix.len();

        let rows = stmt
            .query_map(rusqlite::params![&prefix, &upper], |row| {
                let full_uri: String = row.get(0)?;
                // 过滤掉二级及以下的子条目
                let rest = &full_uri[prefix_len..];
                if rest.contains('/') {
                    // 二级子条目，跳过
                    return Ok(None);
                }
                let is_dir: bool = row.get::<_, i32>(1)? != 0;
                let parsed = TianyanUri::parse(&full_uri).unwrap_or_else(|_| {
                    // fallback: 从 full_uri 构造，可能丢失部分信息但不会 panic
                    TianyanUri::new(
                        tianyan::common::types::ContextNamespace::Knowledge,
                        vec![full_uri.clone()],
                    )
                });
                let mut metadata = EntryMetadata::new(parsed, "unknown");
                metadata.is_directory = is_dir;
                let created_at: Option<String> = row.get(5)?;
                let updated_at: Option<String> = row.get(6)?;
                if let Some(ref ts) = created_at {
                    if let Some(t) = parse_stored_timestamp(ts) {
                        metadata.created_at = t;
                    }
                }
                if let Some(ref ts) = updated_at {
                    if let Some(t) = parse_stored_timestamp(ts) {
                        metadata.updated_at = t;
                    }
                }
                Ok(Some(ContextEntry {
                    schema_version: CURRENT_SCHEMA_VERSION,
                    abstract_content: row.get(2)?,
                    overview_content: row.get(3)?,
                    detail_content: row.get(4)?,
                    metadata,
                }))
            })
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：遍历目录失败: {e}")))?;

        // 行级损坏不阻断整体遍历，但**不得静默**：记录跳过数（此前
        // `r.ok().flatten()` 让坏行彻底隐身——条目"凭空消失"无任何线索）
        let mut skipped = 0usize;
        let mut out = Vec::new();
        for row in rows {
            match row {
                Ok(Some(entry)) => out.push(entry),
                Ok(None) => {}
                Err(e) => {
                    skipped += 1;
                    tracing::warn!(error = %e, uri = %uri, "存储后端：目录遍历跳过损坏行");
                }
            }
        }
        if skipped > 0 {
            tracing::warn!(skipped, uri = %uri, "存储后端：目录遍历存在被跳过的损坏行");
        }
        Ok(out)
    }

    /// 读取指定 URI 的某一层级内容（L0/L1/L2）。
    ///
    /// 缺失语义与 local 后端对齐：行不存在或该层列为 NULL（从未写入）均返回
    /// `not_found`——`ContextEntry` 各层本就是 `Option<String>`，缺层是合法状态；
    /// 调用方可据此区分"无内容"（如 search_vfs 展示为空）与"存储故障"。
    async fn read_content(&self, uri: &TianyanUri, level: ContentLevel) -> Result<String> {
        let conn = self.db.lock().await;
        let column = match level {
            ContentLevel::Abstract => "abstract_content",
            ContentLevel::Overview => "overview_content",
            ContentLevel::Detail => "detail_content",
        };
        let sql = format!("SELECT {} FROM vfs_entries WHERE uri = ?1", column);

        let value: Option<String> = conn
            .query_row(&sql, rusqlite::params![uri.to_string()], |row| row.get(0))
            .map_err(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => {
                    TianyanError::not_found(format!("{uri} 无 {level:?} 层级内容"))
                }
                other => TianyanError::Custom(format!("存储后端错误：读取内容失败: {other}")),
            })?;
        value.ok_or_else(|| TianyanError::not_found(format!("{uri} 无 {level:?} 层级内容")))
    }

    /// 写入指定 URI 的某一层级内容（UPSERT 语义）。
    async fn write_content(
        &self,
        uri: &TianyanUri,
        level: ContentLevel,
        content: &str,
    ) -> Result<()> {
        let conn = self.db.lock().await;
        let column = match level {
            ContentLevel::Abstract => "abstract_content",
            ContentLevel::Overview => "overview_content",
            ContentLevel::Detail => "detail_content",
        };
        let sql = format!(
            "INSERT INTO vfs_entries (uri, {0}, updated_at)
             VALUES (?1, ?2, datetime('now'))
             ON CONFLICT(uri) DO UPDATE SET {0} = excluded.{0}, updated_at = excluded.updated_at",
            column
        );

        conn.execute(&sql, rusqlite::params![uri.to_string(), content])
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：写入内容失败: {e}")))?;
        Ok(())
    }

    /// 追加内容到指定 URI 的某一层级（利用 SQL COALESCE 拼接）。
    async fn append_content(
        &self,
        uri: &TianyanUri,
        level: ContentLevel,
        content: &str,
    ) -> Result<()> {
        let conn = self.db.lock().await;
        let column = match level {
            ContentLevel::Abstract => "abstract_content",
            ContentLevel::Overview => "overview_content",
            ContentLevel::Detail => "detail_content",
        };
        let sql = format!(
            "INSERT INTO vfs_entries (uri, {0}, updated_at)
             VALUES (?1, ?2, datetime('now'))
             ON CONFLICT(uri) DO UPDATE SET
                {0} = COALESCE(vfs_entries.{0}, '') || excluded.{0},
                updated_at = excluded.updated_at",
            column
        );

        conn.execute(&sql, rusqlite::params![uri.to_string(), content])
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：追加内容失败: {e}")))?;
        Ok(())
    }

    // ── 关系派生索引（ADR-058）──────────────────────────────────────────

    /// SQLite 后端支持关系派生索引（`vfs_relations` 表随 schema 初始化）。
    fn supports_relations(&self) -> bool {
        true
    }

    /// 覆盖式写入某来源的全部出边：同事务内先删后插（抽取是全量的）。
    async fn replace_relations(&self, from: &str, edges: &[VfsRelation]) -> Result<usize> {
        let mut conn = self.db.lock().await;
        let tx = conn
            .transaction()
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：关系索引事务失败: {e}")))?;
        // 别名解析（ADR-058）：正文里的引用不会随移动改写，写入前必须把 from/to
        // 解析到最新 URI——否则懒抽取会把 move_relations 改写好的边覆盖回旧 URI。
        // 别名表通常只有几十条，整表读进内存比逐条查询简单且更快。
        let mut aliases: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        {
            let mut stmt = tx
                .prepare("SELECT old_uri, new_uri FROM vfs_aliases")
                .map_err(|e| {
                    TianyanError::Custom(format!("存储后端错误：准备别名读取失败: {e}"))
                })?;
            let mut rows = stmt
                .query([])
                .map_err(|e| TianyanError::Custom(format!("存储后端错误：读取别名失败: {e}")))?;
            while let Some(row) = rows
                .next()
                .map_err(|e| TianyanError::Custom(format!("存储后端错误：解析别名行失败: {e}")))?
            {
                let old: String = row.get(0).unwrap_or_default();
                let new: String = row.get(1).unwrap_or_default();
                if !old.is_empty() && !new.is_empty() {
                    aliases.insert(old, new);
                }
            }
        }
        let resolve =
            |uri: &str| -> String { aliases.get(uri).cloned().unwrap_or_else(|| uri.to_string()) };
        let from = resolve(from);
        tx.execute(
            "DELETE FROM vfs_relations WHERE from_uri = ?1",
            rusqlite::params![&from],
        )
        .map_err(|e| TianyanError::Custom(format!("存储后端错误：清理旧关系失败: {e}")))?;
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO vfs_relations
                        (from_uri, to_uri, kind, weight, occurrences, evidence, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, datetime('now'))
                     ON CONFLICT(from_uri, to_uri, kind) DO UPDATE SET
                        weight      = excluded.weight,
                        occurrences = excluded.occurrences,
                        evidence    = excluded.evidence,
                        updated_at  = excluded.updated_at",
                )
                .map_err(|e| {
                    TianyanError::Custom(format!("存储后端错误：准备关系写入失败: {e}"))
                })?;
            for edge in edges {
                let to = resolve(&edge.to);
                stmt.execute(rusqlite::params![
                    &from,
                    &to,
                    edge.kind.as_str(),
                    edge.weight as f64,
                    edge.occurrences as i64,
                    edge.evidence,
                ])
                .map_err(|e| TianyanError::Custom(format!("存储后端错误：写入关系失败: {e}")))?;
            }
        }
        tx.commit()
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：提交关系索引失败: {e}")))?;
        Ok(edges.len())
    }

    /// 删除条目时级联清理关系（`uri` 本身 + 子条目前缀）。
    async fn delete_relations(&self, uri: &str) -> Result<usize> {
        let conn = self.db.lock().await;
        let prefix = format!("{uri}/");
        conn.execute(
            "DELETE FROM vfs_relations
             WHERE from_uri = ?1 OR substr(from_uri, 1, length(?2)) = ?2
                OR to_uri = ?1 OR substr(to_uri, 1, length(?2)) = ?2",
            rusqlite::params![uri, prefix],
        )
        .map_err(|e| TianyanError::Custom(format!("存储后端错误：清理关系失败: {e}")))
    }

    /// 条目移动时改写关系端点（冲突时保留既有行，不让整次移动失败）。
    async fn move_relations(&self, from: &str, to: &str) -> Result<usize> {
        let mut conn = self.db.lock().await;
        let tx = conn
            .transaction()
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：关系迁移事务失败: {e}")))?;
        // 记别名：正文里的旧引用不会随移动改写，抽取/查询靠它解析到最新 URI。
        tx.execute(
            "INSERT OR REPLACE INTO vfs_aliases(old_uri, new_uri) VALUES(?1, ?2)",
            rusqlite::params![from, to],
        )
        .map_err(|e| TianyanError::Custom(format!("存储后端错误：写入别名失败: {e}")))?;
        // 链式移动（A→B 后又 B→C）：指向旧目标的别名改指新目标，避免一层解析断链。
        tx.execute(
            "UPDATE vfs_aliases SET new_uri = ?2 WHERE new_uri = ?1",
            rusqlite::params![from, to],
        )
        .map_err(|e| TianyanError::Custom(format!("存储后端错误：修正别名链失败: {e}")))?;
        let out_rows = tx
            .execute(
                "UPDATE OR IGNORE vfs_relations SET from_uri = ?2 WHERE from_uri = ?1",
                rusqlite::params![from, to],
            )
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：改写出边失败: {e}")))?;
        // 冲突被 IGNORE 跳过的旧行（目标已有同 (from,to,kind) 边）直接清掉，
        // 否则会留下指向旧 URI 的悬空边。
        tx.execute(
            "DELETE FROM vfs_relations WHERE from_uri = ?1",
            rusqlite::params![from],
        )
        .map_err(|e| TianyanError::Custom(format!("存储后端错误：清理旧出边失败: {e}")))?;
        let in_rows = tx
            .execute(
                "UPDATE OR IGNORE vfs_relations SET to_uri = ?2 WHERE to_uri = ?1",
                rusqlite::params![from, to],
            )
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：改写入边失败: {e}")))?;
        tx.execute(
            "DELETE FROM vfs_relations WHERE to_uri = ?1",
            rusqlite::params![from],
        )
        .map_err(|e| TianyanError::Custom(format!("存储后端错误：清理旧入边失败: {e}")))?;
        tx.commit()
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：提交关系迁移失败: {e}")))?;
        Ok(out_rows.max(in_rows))
    }

    /// 条目移动时迁移结构层：`vfs_facts.source_uri` 与 `vfs_entry_entities.uri`。
    ///
    /// 为什么必须与 `move_relations` 分开：`VfsCore::move_entry` 的流程是
    /// 「写目标 → move_relations → delete_entry(源)」，而 `delete_entry` 会按源
    /// URI 前缀级联删 `vfs_facts` 与 `vfs_entry_entities`（ADR-058/059）。不先
    /// 迁移，被移动条目上的断言（写入侧声明、无第二份来源）就随源一起消失——
    /// 归档 / 改名 / GC 都走这条路径。
    ///
    /// 冲突口径与 [`Self::move_relations`] 一致：目标已存在同键（事实的
    /// `uq_facts_value(subject, predicate, object, source_uri)`、关联的
    /// `(uri, entity_id)` 主键）时保留目标既有行，`UPDATE OR IGNORE` 跳过的
    /// 旧行随后被清掉，不留指向旧 URI 的悬空引用。
    async fn move_entry_structure(&self, from: &str, to: &str) -> Result<usize> {
        if from == to {
            return Ok(0);
        }
        let mut conn = self.db.lock().await;
        let tx = conn
            .transaction()
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：结构迁移事务失败: {e}")))?;
        let facts = tx
            .execute(
                "UPDATE OR IGNORE vfs_facts SET source_uri = ?2, updated_at = datetime('now')
                  WHERE source_uri = ?1",
                rusqlite::params![from, to],
            )
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：事实迁移失败: {e}")))?;
        tx.execute(
            "DELETE FROM vfs_facts WHERE source_uri = ?1",
            rusqlite::params![from],
        )
        .map_err(|e| TianyanError::Custom(format!("存储后端错误：清理冲突事实失败: {e}")))?;
        let links = tx
            .execute(
                "UPDATE OR IGNORE vfs_entry_entities SET uri = ?2, updated_at = datetime('now')
                  WHERE uri = ?1",
                rusqlite::params![from, to],
            )
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：实体关联迁移失败: {e}")))?;
        tx.execute(
            "DELETE FROM vfs_entry_entities WHERE uri = ?1",
            rusqlite::params![from],
        )
        .map_err(|e| TianyanError::Custom(format!("存储后端错误：清理冲突实体关联失败: {e}")))?;
        // 主题键（`topic`）：`write_entry` 的 UPSERT 列清单不含它、`read_entry` 也不读
        // ——搬家后的目标行 topic 恒 NULL（退出同主题分组，下期重整又判成「无主题碎片」）。
        // 在删源之前把源行的 topic 搬过去（源行此刻还在）。
        tx.execute(
            "UPDATE vfs_entries
                SET topic = (SELECT src.topic FROM vfs_entries src WHERE src.uri = ?1)
              WHERE uri = ?2
                AND EXISTS (SELECT 1 FROM vfs_entries src
                             WHERE src.uri = ?1 AND src.topic IS NOT NULL)",
            rusqlite::params![from, to],
        )
        .map_err(|e| TianyanError::Custom(format!("存储后端错误：迁移主题键失败: {e}")))?;
        tx.commit()
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：提交结构迁移失败: {e}")))?;
        Ok(facts + links)
    }

    /// 解析别名（单层：链式移动在 [`Self::move_relations`] 里已把别名改指最终目标）。
    async fn resolve_alias(&self, uri: &str) -> Result<Option<String>> {
        use rusqlite::OptionalExtension;
        let conn = self.db.lock().await;
        conn.query_row(
            "SELECT new_uri FROM vfs_aliases WHERE old_uri = ?1",
            rusqlite::params![uri],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| TianyanError::Custom(format!("存储后端错误：解析别名失败: {e}")))
    }

    /// 覆盖式写入条目的**实体结构**（只替换实体关联），同事务先删后插。
    ///
    /// **不触碰 `vfs_facts`**：断言层只由写入者声明（记忆本体 v0）——摘要任务
    /// 不再抽事实；此前这里的 DELETE + INSERT 会把 writer 写的词表断言冲掉。
    async fn replace_entities(&self, uri: &str, entities: &[ExtractedEntity]) -> Result<usize> {
        let mut conn = self.db.lock().await;
        let tx = conn
            .transaction()
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：结构写入事务失败: {e}")))?;
        tx.execute(
            "DELETE FROM vfs_entry_entities WHERE uri = ?1",
            rusqlite::params![uri],
        )
        .map_err(|e| TianyanError::Custom(format!("存储后端错误：清理旧实体关联失败: {e}")))?;
        let mut written = 0usize;
        {
            let mut upsert = tx
                .prepare(
                    "INSERT INTO vfs_entities(id, kind, name, aliases, updated_at)
                     VALUES(?1, ?2, ?3, ?4, datetime('now'))
                     ON CONFLICT(id) DO UPDATE SET
                        kind      = excluded.kind,
                        name      = excluded.name,
                        aliases   = excluded.aliases,
                        updated_at = excluded.updated_at",
                )
                .map_err(|e| {
                    TianyanError::Custom(format!("存储后端错误：准备实体写入失败: {e}"))
                })?;
            let mut link = tx
                .prepare(
                    "INSERT OR REPLACE INTO vfs_entry_entities
                        (uri, entity_id, salience, updated_at)
                     VALUES(?1, ?2, ?3, datetime('now'))",
                )
                .map_err(|e| {
                    TianyanError::Custom(format!("存储后端错误：准备实体关联失败: {e}"))
                })?;
            for entity in entities {
                let id = normalize_entity_id(&entity.name);
                if id.is_empty() {
                    continue;
                }
                let kind = if entity.kind.trim().is_empty() {
                    "other"
                } else {
                    entity.kind.trim()
                };
                let aliases =
                    serde_json::to_string(&entity.aliases).unwrap_or_else(|_| "[]".to_string());
                upsert
                    .execute(rusqlite::params![&id, kind, entity.name.trim(), aliases])
                    .map_err(|e| {
                        TianyanError::Custom(format!("存储后端错误：写入实体失败: {e}"))
                    })?;
                link.execute(rusqlite::params![uri, &id, 1.0f64])
                    .map_err(|e| {
                        TianyanError::Custom(format!("存储后端错误：写入实体关联失败: {e}"))
                    })?;
                written += 1;
            }
        }
        tx.commit()
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：提交结构写入失败: {e}")))?;
        Ok(written)
    }

    /// 结构层概览（ADR-059）：实体使用统计 + 重复候选 + 事实分布，供演化任务判断。
    async fn structure_overview(&self, max_items: usize) -> Result<StructureOverview> {
        let limit = max_items.clamp(1, 100) as i64;
        let conn = self.db.lock().await;
        let mut overview = StructureOverview::default();

        {
            let mut stmt = conn
                .prepare(
                    "SELECT e.id, e.name, e.kind, COUNT(*) AS c
                     FROM vfs_entities e
                     JOIN vfs_entry_entities x ON x.entity_id = e.id
                     GROUP BY e.id, e.name, e.kind
                     ORDER BY c DESC, e.id ASC
                     LIMIT ?1",
                )
                .map_err(|e| {
                    TianyanError::Custom(format!("存储后端错误：准备实体统计失败: {e}"))
                })?;
            let mut rows = stmt.query(rusqlite::params![limit]).map_err(|e| {
                TianyanError::Custom(format!("存储后端错误：执行实体统计失败: {e}"))
            })?;
            while let Some(row) = rows
                .next()
                .map_err(|e| TianyanError::Custom(format!("存储后端错误：读取实体统计失败: {e}")))?
            {
                overview.entities.push(EntityStat {
                    id: row.get(0).unwrap_or_default(),
                    name: row.get(1).unwrap_or_default(),
                    kind: row.get(2).unwrap_or_default(),
                    entry_count: row.get::<_, i64>(3).unwrap_or(0).max(0) as usize,
                });
            }
        }

        {
            let mut stmt = conn
                .prepare(
                    "SELECT a.uri, b.uri, COUNT(*) AS c
                     FROM vfs_entry_entities a
                     JOIN vfs_entry_entities b
                       ON a.entity_id = b.entity_id AND a.uri < b.uri
                     GROUP BY a.uri, b.uri
                     HAVING c >= 2
                     ORDER BY c DESC, a.uri ASC, b.uri ASC
                     LIMIT ?1",
                )
                .map_err(|e| {
                    TianyanError::Custom(format!("存储后端错误：准备重复候选失败: {e}"))
                })?;
            let mut rows = stmt.query(rusqlite::params![limit]).map_err(|e| {
                TianyanError::Custom(format!("存储后端错误：执行重复候选失败: {e}"))
            })?;
            while let Some(row) = rows
                .next()
                .map_err(|e| TianyanError::Custom(format!("存储后端错误：读取重复候选失败: {e}")))?
            {
                overview.duplicate_pairs.push(DuplicatePair {
                    a: row.get(0).unwrap_or_default(),
                    b: row.get(1).unwrap_or_default(),
                    shared: row.get::<_, i64>(2).unwrap_or(0).max(0) as usize,
                });
            }
        }

        {
            let mut stmt = conn
                .prepare(
                    "SELECT subject, COUNT(*) AS c FROM vfs_facts
                     GROUP BY subject HAVING c > 1
                     ORDER BY c DESC, subject ASC LIMIT ?1",
                )
                .map_err(|e| {
                    TianyanError::Custom(format!("存储后端错误：准备事实分布失败: {e}"))
                })?;
            let mut rows = stmt.query(rusqlite::params![limit]).map_err(|e| {
                TianyanError::Custom(format!("存储后端错误：执行事实分布失败: {e}"))
            })?;
            while let Some(row) = rows
                .next()
                .map_err(|e| TianyanError::Custom(format!("存储后端错误：读取事实分布失败: {e}")))?
            {
                overview.fact_subjects.push(FactSubject {
                    subject: row.get(0).unwrap_or_default(),
                    count: row.get::<_, i64>(1).unwrap_or(0).max(0) as usize,
                });
            }
        }

        Ok(overview)
    }

    /// 该条目是否已有结构（实体关联）。
    async fn has_structure(&self, uri: &str) -> Result<bool> {
        let conn = self.db.lock().await;
        let exists: i64 = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM vfs_entry_entities WHERE uri = ?1)",
                rusqlite::params![uri],
                |r| r.get(0),
            )
            .map_err(|e| TianyanError::Custom(format!("存储后端错误：检查结构存在性失败: {e}")))?;
        Ok(exists != 0)
    }

    /// 多跳关系切片：递归 CTE 求节点与距离，再取两端都在集合内的边。
    ///
    /// `kinds` 用「逗号拼接 + instr」过滤（避免动态 IN 列表）；`None` 表示不过滤。
    /// 节点上限 +1 多取一个用于判断 `truncated`。
    async fn relations_slice(
        &self,
        root: &str,
        depth: u8,
        kinds: Option<&[String]>,
        max_nodes: usize,
    ) -> Result<RelationSlice> {
        let depth = depth.clamp(1, 3);
        let max_nodes = max_nodes.clamp(1, 200);
        let kinds_csv = kinds.map(|k| k.join(",")).filter(|k| !k.is_empty());
        let conn = self.db.lock().await;

        let mut nodes: Vec<RelationNode> = Vec::new();
        {
            let mut stmt = conn
                .prepare(
                    "WITH RECURSIVE walk(uri, depth) AS (
                         SELECT ?1, 0
                         UNION
                         SELECT CASE WHEN r.from_uri = walk.uri THEN r.to_uri ELSE r.from_uri END,
                                walk.depth + 1
                         FROM vfs_relations r
                         JOIN walk ON (r.from_uri = walk.uri OR r.to_uri = walk.uri)
                         WHERE walk.depth < ?2
                           AND (?3 IS NULL OR instr(',' || ?3 || ',', ',' || r.kind || ',') > 0)
                     )
                     SELECT uri, MIN(depth) AS d
                     FROM walk GROUP BY uri
                     ORDER BY d ASC, uri ASC
                     LIMIT ?4",
                )
                .map_err(|e| {
                    TianyanError::Custom(format!("存储后端错误：准备关系查询失败: {e}"))
                })?;
            let mut rows = stmt
                .query(rusqlite::params![
                    root,
                    depth as i64,
                    kinds_csv,
                    (max_nodes + 1) as i64
                ])
                .map_err(|e| {
                    TianyanError::Custom(format!("存储后端错误：执行关系查询失败: {e}"))
                })?;
            while let Some(row) = rows
                .next()
                .map_err(|e| TianyanError::Custom(format!("存储后端错误：读取关系节点失败: {e}")))?
            {
                let uri: String = row.get(0).map_err(|e| {
                    TianyanError::Custom(format!("存储后端错误：关系节点列失败: {e}"))
                })?;
                let d: i64 = row.get(1).map_err(|e| {
                    TianyanError::Custom(format!("存储后端错误：关系距离列失败: {e}"))
                })?;
                nodes.push(RelationNode {
                    kind: tianyan::vfs::node_kind(&uri).to_string(),
                    uri,
                    score: 0,
                    depth: d.max(0) as u32,
                });
            }
        }
        // 共享实体弱边（ADR-059）：只在 1 跳合成——多跳扩展会指数爆炸。
        let mut weak_targets: Vec<String> = Vec::new();
        let wants_relates = kinds
            .map(|k| k.iter().any(|x| x == "relates"))
            .unwrap_or(true);
        if depth == 1 && wants_relates {
            let mut stmt = conn
                .prepare(
                    "SELECT e2.uri FROM vfs_entry_entities e1
                     JOIN vfs_entry_entities e2 ON e2.entity_id = e1.entity_id
                     WHERE e1.uri = ?1 AND e2.uri != ?1
                     GROUP BY e2.uri
                     ORDER BY COUNT(*) DESC, e2.uri ASC
                     LIMIT ?2",
                )
                .map_err(|e| {
                    TianyanError::Custom(format!("存储后端错误：准备共享实体查询失败: {e}"))
                })?;
            let mut rows = stmt
                .query(rusqlite::params![root, max_nodes as i64])
                .map_err(|e| {
                    TianyanError::Custom(format!("存储后端错误：执行共享实体查询失败: {e}"))
                })?;
            while let Some(row) = rows.next().map_err(|e| {
                TianyanError::Custom(format!("存储后端错误：读取共享实体行失败: {e}"))
            })? {
                let uri: String = row.get(0).map_err(|e| {
                    TianyanError::Custom(format!("存储后端错误：共享实体列失败: {e}"))
                })?;
                if nodes.iter().any(|n| n.uri == uri) {
                    continue;
                }
                weak_targets.push(uri.clone());
                nodes.push(RelationNode {
                    kind: tianyan::vfs::node_kind(&uri).to_string(),
                    uri,
                    score: 0,
                    depth: 1,
                });
            }
        }
        let truncated = nodes.len() > max_nodes;
        nodes.truncate(max_nodes);
        if nodes.is_empty() {
            return Ok(RelationSlice::default());
        }

        // 两端都在节点集合内的边（集合外的不输出，否则 text 里会缺节点定义）。
        let placeholders = vec!["?"; nodes.len()].join(",");
        let sql = format!(
            "SELECT from_uri, to_uri, kind, weight, occurrences, evidence
             FROM vfs_relations
             WHERE from_uri IN ({placeholders}) AND to_uri IN ({placeholders})"
        );
        let mut edges: Vec<VfsRelation> = Vec::new();
        {
            let mut stmt = conn.prepare(&sql).map_err(|e| {
                TianyanError::Custom(format!("存储后端错误：准备关系边查询失败: {e}"))
            })?;
            let params = nodes
                .iter()
                .map(|n| n.uri.clone())
                .chain(nodes.iter().map(|n| n.uri.clone()));
            let mut rows = stmt
                .query(rusqlite::params_from_iter(params))
                .map_err(|e| {
                    TianyanError::Custom(format!("存储后端错误：执行关系边查询失败: {e}"))
                })?;
            while let Some(row) = rows
                .next()
                .map_err(|e| TianyanError::Custom(format!("存储后端错误：读取关系边失败: {e}")))?
            {
                let kind_raw: String = row.get(2).unwrap_or_default();
                // 未知 kind（老数据）跳过——不能因为一条边让整次查询失败。
                let Some(kind) = RelationKind::parse(&kind_raw) else {
                    continue;
                };
                edges.push(VfsRelation {
                    from: row.get(0).unwrap_or_default(),
                    to: row.get(1).unwrap_or_default(),
                    kind,
                    weight: row.get::<_, f64>(3).unwrap_or(1.0) as f32,
                    occurrences: row.get::<_, i64>(4).unwrap_or(1).max(1) as u32,
                    evidence: row.get(5).ok(),
                });
            }
        }

        // 弱边：root → 共享实体的条目（无出处——它不是正文里的显式引用）。
        for uri in weak_targets {
            if !nodes.iter().any(|n| n.uri == uri) {
                continue;
            }
            edges.push(VfsRelation {
                from: root.to_string(),
                to: uri,
                kind: RelationKind::Relates,
                weight: 0.3,
                occurrences: 1,
                evidence: None,
            });
        }

        // 度数（入 + 出）用于排序：先按距离，再按度数降序（中心性近似）。
        for edge in &edges {
            if let Some(n) = nodes.iter_mut().find(|n| n.uri == edge.from) {
                n.score += 1;
            }
            if let Some(n) = nodes.iter_mut().find(|n| n.uri == edge.to) {
                n.score += 1;
            }
        }
        nodes.sort_by(|a, b| a.depth.cmp(&b.depth).then_with(|| b.score.cmp(&a.score)));

        Ok(RelationSlice {
            nodes,
            edges,
            truncated,
        })
    }
}

// ============================================================================
// Tests
// ============================================================================
#[cfg(test)]
mod tests {
    use super::*;
    use tianyan::common::types::ContextNamespace;
    use tianyan::db::Database;

    async fn setup() -> SqliteBackend {
        let db = Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let backend = SqliteBackend::new(db);
        backend.ensure_schema().await.unwrap();
        backend
    }

    fn knowledge_uri(path: &str) -> TianyanUri {
        TianyanUri::new(ContextNamespace::Knowledge, vec![path.to_string()])
    }

    // ── 关系派生索引（ADR-058）──────────────────────────────────────────

    fn edge(from: &str, to: &str, kind: RelationKind, evidence: &str) -> VfsRelation {
        VfsRelation {
            from: from.to_string(),
            to: to.to_string(),
            kind,
            weight: kind_weight(kind),
            occurrences: 1,
            evidence: Some(evidence.to_string()),
        }
    }

    fn kind_weight(kind: RelationKind) -> f32 {
        match kind {
            RelationKind::Cites => 1.0,
            RelationKind::Mentions => 0.6,
            RelationKind::Relates => 0.3,
        }
    }

    #[tokio::test]
    async fn test_relations_replace_and_slice_depth() {
        let be = setup().await;
        let a = "tianyan://knowledge/a.md";
        let b = "tianyan://memory/cases/b";
        let c = "tianyan://agent/learned/c";
        be.replace_relations(a, &[edge(a, b, RelationKind::Cites, "a.md:L1")])
            .await
            .unwrap();
        be.replace_relations(b, &[edge(b, c, RelationKind::Cites, "b:L2")])
            .await
            .unwrap();

        let one = be.relations_slice(a, 1, None, 20).await.unwrap();
        assert_eq!(one.nodes.len(), 2, "1 跳应只有 a 与 b：{:?}", one.nodes);
        assert!(one.nodes.iter().any(|n| n.uri == a));
        assert!(one.nodes.iter().any(|n| n.uri == b));
        assert!(!one.nodes.iter().any(|n| n.uri == c));
        assert_eq!(one.edges.len(), 1);

        let two = be.relations_slice(a, 2, None, 20).await.unwrap();
        assert_eq!(two.nodes.len(), 3, "2 跳应含 c：{:?}", two.nodes);
        assert!(two.edges.iter().any(|e| e.from == b && e.to == c));
        // 方向与出处必须保留（模型据此定位）
        let ab = two
            .edges
            .iter()
            .find(|e| e.from == a)
            .expect("a→b 边应存在");
        assert_eq!(ab.to, b);
        assert_eq!(ab.evidence.as_deref(), Some("a.md:L1"));
    }

    #[tokio::test]
    async fn test_relations_kinds_filter() {
        let be = setup().await;
        let a = "tianyan://knowledge/a.md";
        let b = "tianyan://memory/cases/b";
        let c = "code://core/src/vfs/vfs_impl.rs";
        be.replace_relations(
            a,
            &[
                edge(a, b, RelationKind::Cites, "a.md:L1"),
                edge(a, c, RelationKind::Mentions, "a.md:L2"),
            ],
        )
        .await
        .unwrap();

        let all = be.relations_slice(a, 1, None, 20).await.unwrap();
        assert_eq!(all.nodes.len(), 3);

        let only_cites = be
            .relations_slice(a, 1, Some(&["cites".to_string()]), 20)
            .await
            .unwrap();
        assert_eq!(only_cites.nodes.len(), 2, "kinds=cites 只保留引用边");
        assert!(only_cites.nodes.iter().any(|n| n.uri == b));
        assert!(!only_cites.nodes.iter().any(|n| n.uri == c));
    }

    #[tokio::test]
    async fn test_relations_truncates_at_max_nodes() {
        let be = setup().await;
        let a = "tianyan://knowledge/a.md";
        be.replace_relations(
            a,
            &[
                edge(a, "tianyan://memory/cases/1", RelationKind::Cites, "a:L1"),
                edge(a, "tianyan://memory/cases/2", RelationKind::Cites, "a:L2"),
                edge(a, "tianyan://memory/cases/3", RelationKind::Cites, "a:L3"),
            ],
        )
        .await
        .unwrap();
        let slice = be.relations_slice(a, 1, None, 2).await.unwrap();
        assert_eq!(slice.nodes.len(), 2, "应按 max_nodes 截断");
        assert!(slice.truncated, "截断必须显式标记");
    }

    #[tokio::test]
    async fn test_relations_replace_is_full_overwrite() {
        let be = setup().await;
        let a = "tianyan://knowledge/a.md";
        be.replace_relations(
            a,
            &[
                edge(
                    a,
                    "tianyan://memory/cases/old-1",
                    RelationKind::Cites,
                    "a:L1",
                ),
                edge(
                    a,
                    "tianyan://memory/cases/old-2",
                    RelationKind::Cites,
                    "a:L2",
                ),
            ],
        )
        .await
        .unwrap();
        be.replace_relations(
            a,
            &[edge(
                a,
                "tianyan://memory/cases/new",
                RelationKind::Cites,
                "a:L9",
            )],
        )
        .await
        .unwrap();

        let slice = be.relations_slice(a, 1, None, 20).await.unwrap();
        assert_eq!(
            slice.nodes.len(),
            2,
            "旧边必须被整体替换：{:?}",
            slice.nodes
        );
        assert!(slice.nodes.iter().any(|n| n.uri.ends_with("/new")));
        assert!(!slice.nodes.iter().any(|n| n.uri.contains("old-")));
    }

    #[tokio::test]
    async fn test_delete_entry_cascades_relations() {
        let be = setup().await;
        let a = "tianyan://knowledge/a.md";
        let b = "tianyan://memory/cases/b";
        let c = "tianyan://agent/learned/c";
        let a_child = "tianyan://knowledge/a.md/child";
        be.replace_relations(a, &[edge(a, b, RelationKind::Cites, "a:L1")])
            .await
            .unwrap();
        be.replace_relations(b, &[edge(b, a, RelationKind::Cites, "b:L1")])
            .await
            .unwrap();
        be.replace_relations(c, &[edge(c, b, RelationKind::Cites, "c:L1")])
            .await
            .unwrap();
        be.replace_relations(
            a_child,
            &[edge(a_child, b, RelationKind::Cites, "child:L1")],
        )
        .await
        .unwrap();

        let uri_a = TianyanUri::parse(a).unwrap();
        be.write_entry(&ContextEntry::new_file(uri_a.clone()))
            .await
            .unwrap();
        be.delete_entry(&uri_a).await.unwrap();

        // A 的出入边、以及 A 子条目的出边都必须消失；无关的 C→B 保留。
        let a_slice = be.relations_slice(a, 1, None, 20).await.unwrap();
        assert!(
            a_slice.edges.is_empty(),
            "A 已删除，不应还连着任何边：{a_slice:?}"
        );
        let b_slice = be.relations_slice(b, 1, None, 20).await.unwrap();
        assert!(
            b_slice.nodes.iter().all(|n| n.uri == b || n.uri == c),
            "B 的邻域不应再含 A 或其子条目：{:?}",
            b_slice.nodes
        );
        assert!(
            !b_slice
                .edges
                .iter()
                .any(|e| e.from == a || e.from == a_child),
            "悬空边必须清理：{:?}",
            b_slice.edges
        );
    }

    #[tokio::test]
    async fn test_move_relations_rewrites_both_endpoints() {
        let be = setup().await;
        let a = "tianyan://knowledge/a.md";
        let a2 = "tianyan://knowledge/moved.md";
        let b = "tianyan://memory/cases/b";
        be.replace_relations(a, &[edge(a, b, RelationKind::Cites, "a:L1")])
            .await
            .unwrap();
        be.replace_relations(b, &[edge(b, a, RelationKind::Cites, "b:L1")])
            .await
            .unwrap();

        be.move_relations(a, a2).await.unwrap();

        let out = be.relations_slice(a2, 1, None, 20).await.unwrap();
        assert!(
            out.edges.iter().any(|e| e.from == a2 && e.to == b),
            "出边应改写到新 URI：{:?}",
            out.edges
        );
        assert!(
            out.edges.iter().any(|e| e.from == b && e.to == a2),
            "入边也应改写到新 URI：{:?}",
            out.edges
        );
        let old = be.relations_slice(a, 1, None, 20).await.unwrap();
        assert!(old.edges.is_empty(), "旧 URI 不应再有任何关系：{old:?}");
    }

    #[tokio::test]
    async fn test_move_relations_conflict_keeps_existing_edge() {
        let be = setup().await;
        let a = "tianyan://knowledge/a.md";
        let a2 = "tianyan://knowledge/moved.md";
        let b = "tianyan://memory/cases/b";
        be.replace_relations(a, &[edge(a, b, RelationKind::Cites, "a:L1")])
            .await
            .unwrap();
        be.replace_relations(a2, &[edge(a2, b, RelationKind::Cites, "moved:L1")])
            .await
            .unwrap();

        be.move_relations(a, a2).await.unwrap();

        let slice = be.relations_slice(a2, 1, None, 20).await.unwrap();
        let to_b: Vec<_> = slice.edges.iter().filter(|e| e.to == b).collect();
        assert_eq!(to_b.len(), 1, "冲突时只应保留一条边：{:?}", slice.edges);
        assert!(
            !slice.edges.iter().any(|e| e.from == a),
            "旧 URI 的边必须清掉：{:?}",
            slice.edges
        );
    }

    #[tokio::test]
    async fn test_replace_relations_resolves_alias() {
        // 正文里的引用不会随移动改写：抽取写入时必须把旧 URI 解析到新条目，
        // 否则懒抽取会把 move_relations 改写的边覆盖回旧 URI。
        let be = setup().await;
        let old = "tianyan://knowledge/old.md";
        let new = "tianyan://knowledge/new.md";
        let citer = "tianyan://memory/cases/c";
        be.move_relations(old, new).await.unwrap();
        be.replace_relations(citer, &[edge(citer, old, RelationKind::Cites, "c:L1")])
            .await
            .unwrap();

        let slice = be.relations_slice(new, 1, None, 20).await.unwrap();
        assert!(
            slice.edges.iter().any(|e| e.from == citer && e.to == new),
            "引用旧 URI 的边应落到新 URI：{:?}",
            slice.edges
        );
        // 别名本身可解析
        assert_eq!(be.resolve_alias(old).await.unwrap().as_deref(), Some(new));
    }

    #[tokio::test]
    async fn test_move_entry_structure_moves_facts_and_entity_links() {
        let be = setup().await;
        let from = "tianyan://memory/facts/a";
        let to = "tianyan://memory/facts/a-moved";
        {
            let conn = be.db.lock().await;
            conn.execute(
                "INSERT INTO vfs_facts(subject, predicate, object, source_uri, confidence)
                 VALUES('用户', 'preference', '简洁表格', ?1, 0.6)",
                rusqlite::params![from],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO vfs_entities(id, kind, name, aliases)
                 VALUES('用户', 'person', '用户', '[]')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO vfs_entry_entities(uri, entity_id, salience)
                 VALUES(?1, '用户', 1.0)",
                rusqlite::params![from],
            )
            .unwrap();
        }

        let moved = be.move_entry_structure(from, to).await.unwrap();
        assert_eq!(moved, 2, "应迁移 1 条事实 + 1 条实体关联");

        let conn = be.db.lock().await;
        let fact_src: String = conn
            .query_row(
                "SELECT source_uri FROM vfs_facts WHERE subject = '用户'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            fact_src, to,
            "事实必须改指向新 URI（否则会随源条目被 delete_entry 级联删掉）"
        );
        let link: String = conn
            .query_row(
                "SELECT uri FROM vfs_entry_entities WHERE entity_id = '用户'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(link, to, "实体关联必须随条目迁移");
        let leftover: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM vfs_entry_entities WHERE uri = ?1",
                rusqlite::params![from],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(leftover, 0, "源 URI 不得留残留");
    }

    #[tokio::test]
    async fn test_move_entry_structure_conflict_keeps_target_row() {
        // 目标已有同值事实：保留目标行（不因唯一索引撞断迁移），源行被清掉。
        let be = setup().await;
        let from = "tianyan://memory/facts/a";
        let to = "tianyan://memory/facts/b";
        {
            let conn = be.db.lock().await;
            for uri in [from, to] {
                conn.execute(
                    "INSERT INTO vfs_facts(subject, predicate, object, source_uri, confidence)
                     VALUES('用户', 'preference', '简洁表格', ?1, 0.6)",
                    rusqlite::params![uri],
                )
                .unwrap();
            }
        }

        be.move_entry_structure(from, to).await.unwrap();

        let conn = be.db.lock().await;
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM vfs_facts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "目标已有同值事实时应只保留一行（源行被丢弃）");
        let remaining: String = conn
            .query_row("SELECT source_uri FROM vfs_facts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, to, "保留的应是目标行");
    }

    /// 审查 M1：`delete_entry` 的「无主实体」清理不得删掉「只被事实引用」的实体。
    ///
    /// 判别力：`ensure_entity_on`（`FactsRepo::put` 同事务）只建 `vfs_entities` 行、
    /// 不建 `vfs_entry_entities` 关联——旧判据只查 entry_entities，会把这个实体连根
    /// 删掉（kind/name/aliases 丢、`vfs_facts.subject` 悬空）。
    #[tokio::test]
    async fn test_delete_entry_keeps_entities_referenced_by_facts() {
        let be = setup().await;
        {
            let conn = be.db.lock().await;
            conn.execute(
                "INSERT INTO vfs_entities(id, kind, name, aliases)
                 VALUES('用户', 'person', '用户', '[]')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO vfs_facts(subject, predicate, object, source_uri, confidence)
                 VALUES('用户', 'preference', '简洁表格', 'tianyan://memory/facts/other', 0.6)",
                [],
            )
            .unwrap();
        }
        // 删除另一个无关条目（触发无主实体清理）
        let uri = knowledge_uri("doomed.md");
        be.write_entry(&ContextEntry::new_file(uri.clone()))
            .await
            .unwrap();
        be.delete_entry(&uri).await.unwrap();

        let conn = be.db.lock().await;
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM vfs_entities WHERE id = '用户'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "只被事实引用的实体不得被无主实体清理删掉");
    }

    /// 审查 M4：`touch_access_atomic` 只碰计数/时间两列（不覆盖摘要），且纯容器目录不计。
    #[tokio::test]
    async fn test_touch_access_atomic_increments_and_skips_container() {
        let be = setup().await;
        let uri = knowledge_uri("touch.md");
        let mut entry = ContextEntry::new_file(uri.clone());
        entry.abstract_content = Some("摘要".into());
        entry.overview_content = Some("概览".into());
        entry.detail_content = Some("正文".into());
        be.write_entry(&entry).await.unwrap();

        assert!(be.touch_access_atomic(uri.as_str()).await.unwrap());
        let after = be.read_entry(&uri).await.unwrap();
        assert_eq!(
            after.metadata.access_count, 1,
            "原子路径应自增 access_count"
        );
        assert!(after.metadata.last_accessed.is_some(), "应写 last_accessed");
        assert_eq!(
            after.abstract_content.as_deref(),
            Some("摘要"),
            "摘要列不得被计数路径改动"
        );

        // 纯容器目录（is_directory=1 且无 detail）不计
        let dir_uri = knowledge_uri("container");
        let dir = ContextEntry::new_directory(dir_uri.clone());
        be.write_entry(&dir).await.unwrap();
        assert!(be.touch_access_atomic(dir_uri.as_str()).await.unwrap());
        let dir_after = be.read_entry(&dir_uri).await.unwrap();
        assert_eq!(
            dir_after.metadata.access_count, 0,
            "纯容器目录不计使用（与 should_touch_access 同口径）"
        );
    }

    #[tokio::test]
    async fn test_delete_entry_cleans_alias_pointing_to_it() {
        let be = setup().await;
        let old = "tianyan://knowledge/old.md";
        let new = "tianyan://knowledge/new.md";
        be.move_relations(old, new).await.unwrap();
        assert!(be.resolve_alias(old).await.unwrap().is_some());

        let uri_new = TianyanUri::parse(new).unwrap();
        be.write_entry(&ContextEntry::new_file(uri_new.clone()))
            .await
            .unwrap();
        be.delete_entry(&uri_new).await.unwrap();

        assert!(
            be.resolve_alias(old).await.unwrap().is_none(),
            "目标被删除后，指向它的别名必须清理（否则会解析到不存在的条目）"
        );
    }

    fn entity(name: &str, kind: &str) -> ExtractedEntity {
        ExtractedEntity {
            name: name.to_string(),
            kind: kind.to_string(),
            aliases: Vec::new(),
        }
    }

    #[tokio::test]
    async fn test_replace_entities_overwrites_and_cascades() {
        let be = setup().await;
        let a = "tianyan://knowledge/a.md";
        let b = "tianyan://memory/cases/b";
        let uri_a = TianyanUri::parse(a).unwrap();
        be.write_entry(&ContextEntry::new_file(uri_a.clone()))
            .await
            .unwrap();

        // 首次写入：两个实体
        be.replace_entities(
            a,
            &[
                entity("上下文压缩", "concept"),
                entity("tools-code", "module"),
            ],
        )
        .await
        .unwrap();
        // 覆盖写：只剩一个实体（正文改了要整体替换）
        be.replace_entities(a, &[entity("上下文压缩", "concept")])
            .await
            .unwrap();

        // B 共享同一实体 → A 的 1 跳邻域应出现弱边
        be.replace_entities(b, &[entity("上下文压缩", "concept")])
            .await
            .unwrap();
        let slice = be.relations_slice(a, 1, None, 20).await.unwrap();
        assert!(
            slice
                .edges
                .iter()
                .any(|e| e.kind == RelationKind::Relates && e.to == b),
            "共享实体应合成 relates 弱边：{:?}",
            slice.edges
        );
        let weak = slice
            .edges
            .iter()
            .find(|e| e.kind == RelationKind::Relates)
            .unwrap();
        assert_eq!(weak.weight, 0.3, "弱边权重必须低于显式引用");
        assert!(weak.evidence.is_none(), "弱边没有正文出处");

        // 2 跳不合成弱边（防指数爆炸）
        let two = be.relations_slice(a, 2, None, 20).await.unwrap();
        assert!(
            !two.edges.iter().any(|e| e.kind == RelationKind::Relates),
            "2 跳不应合成弱边：{:?}",
            two.edges
        );

        // 删除 A：实体关联与事实级联清理，无主实体删除
        be.delete_entry(&uri_a).await.unwrap();
        let after = be.relations_slice(b, 1, None, 20).await.unwrap();
        assert!(
            !after.edges.iter().any(|e| e.kind == RelationKind::Relates),
            "A 删除后不应再有共享实体弱边：{:?}",
            after.edges
        );
    }

    /// 判别力：`replace_entities` 不得触碰 `vfs_facts`——旧 `replace_structure` 的
    /// `DELETE FROM vfs_facts WHERE source_uri` 会把 writer 写的词表断言冲掉。
    #[tokio::test]
    async fn test_replace_entities_does_not_touch_facts() {
        let be = setup().await;
        let a = "tianyan://memory/facts/keep";
        be.replace_entities(a, &[entity("上下文压缩", "concept")])
            .await
            .unwrap();

        let facts = tianyan::db::FactsRepo::new(be.db.clone());
        facts
            .put("用户", "constraint", "不要假设方案已经定型", 1.0, a)
            .await
            .unwrap();
        // 再跑一次实体覆盖写（模拟摘要任务重写实体）
        be.replace_entities(a, &[entity("上下文压缩", "concept")])
            .await
            .unwrap();

        let after = facts.facts_of(a).await.unwrap();
        assert_eq!(
            after.len(),
            1,
            "replace_entities 不得删/改 vfs_facts：{after:?}"
        );
        assert_eq!(after[0].state, tianyan::db::FactState::Active);
        assert!(
            (after[0].confidence - 1.0).abs() < 1e-6,
            "置信度不得被重置成 0.6：{}",
            after[0].confidence
        );
    }

    #[tokio::test]
    async fn test_relations_kinds_filter_excludes_weak_edge() {
        let be = setup().await;
        let a = "tianyan://knowledge/a.md";
        let b = "tianyan://memory/cases/b";
        be.replace_entities(a, &[entity("共同概念", "concept")])
            .await
            .unwrap();
        be.replace_entities(b, &[entity("共同概念", "concept")])
            .await
            .unwrap();

        let only_cites = be
            .relations_slice(a, 1, Some(&["cites".to_string()]), 20)
            .await
            .unwrap();
        assert!(
            !only_cites
                .edges
                .iter()
                .any(|e| e.kind == RelationKind::Relates),
            "kinds 过滤不含 relates 时不应出现弱边：{:?}",
            only_cites.edges
        );
    }

    #[tokio::test]
    async fn test_structure_overview_reports_duplicates_and_fact_subjects() {
        let be = setup().await;
        let a = "tianyan://memory/cases/a";
        let b = "tianyan://memory/cases/b";
        be.replace_entities(
            a,
            &[
                entity("上下文压缩", "concept"),
                entity("tools-code", "module"),
            ],
        )
        .await
        .unwrap();
        be.replace_entities(
            b,
            &[
                entity("上下文压缩", "concept"),
                entity("tools-code", "module"),
            ],
        )
        .await
        .unwrap();

        // 事实（断言）由写入者声明：经 FactsRepo 落库（摘要任务不再写 facts）。
        let facts = tianyan::db::FactsRepo::new(be.db.clone());
        facts
            .put("上下文压缩", "constraint", "占用超过 80%", 0.6, a)
            .await
            .unwrap();
        facts
            .put("上下文压缩", "state", "分层摘要", 0.6, b)
            .await
            .unwrap();

        let overview = be.structure_overview(20).await.unwrap();
        assert_eq!(overview.entities.len(), 2, "两个实体都该出现");
        assert!(
            overview.entities.iter().all(|e| e.entry_count == 2),
            "两条目共享两个实体，统计应为 2：{:?}",
            overview.entities
        );
        assert_eq!(overview.duplicate_pairs.len(), 1, "应给出一对重复候选");
        assert_eq!(overview.duplicate_pairs[0].shared, 2);
        assert_eq!(overview.fact_subjects.len(), 1, "同一主体两条事实");
        assert_eq!(overview.fact_subjects[0].count, 2);
    }

    #[tokio::test]
    async fn test_initialize_and_exists() {
        let be = setup().await;
        let uri = knowledge_uri("test.md");
        assert!(!be.exists(&uri).await.unwrap());

        let entry = ContextEntry::new_file(uri.clone());
        be.write_entry(&entry).await.unwrap();
        assert!(be.exists(&uri).await.unwrap());
    }

    #[tokio::test]
    async fn test_write_read_entry() {
        let be = setup().await;
        let uri = knowledge_uri("guide.md");
        let mut entry = ContextEntry::new_file(uri.clone());
        entry.abstract_content = Some("摘要".into());
        entry.overview_content = Some("概览".into());
        entry.detail_content = Some("详情".into());

        be.write_entry(&entry).await.unwrap();
        let read = be.read_entry(&uri).await.unwrap();

        assert_eq!(read.abstract_content, Some("摘要".into()));
        assert_eq!(read.overview_content, Some("概览".into()));
        assert_eq!(read.detail_content, Some("详情".into()));
    }
    /// 回归：读取"条目存在但该层从未写入（列为 NULL）"→ not_found（与 local
    /// 后端"缺层"语义对齐），而不是把 NULL 当存储故障。
    /// 判别力：修复前 NULL 列 `row.get::<String>` 报 `Invalid column type Null`
    /// （Custom 错误）→ `is_not_found()` 断言必红。
    #[tokio::test]
    async fn test_read_content_null_level_is_not_found() {
        let be = setup().await;
        let uri = knowledge_uri("partial.md");
        let mut entry = ContextEntry::new_file(uri.clone());
        entry.detail_content = Some("仅详情".into());
        be.write_entry(&entry).await.unwrap();

        // 未写入的层（NULL）→ not_found，而非存储故障
        let err_overview = be
            .read_content(&uri, ContentLevel::Overview)
            .await
            .unwrap_err();
        assert!(
            err_overview.is_not_found(),
            "NULL 层应报 not_found（缺层为合法状态），实际: {err_overview}"
        );
        let err_abstract = be
            .read_content(&uri, ContentLevel::Abstract)
            .await
            .unwrap_err();
        assert!(err_abstract.is_not_found());

        // 已写入的层正常读取
        assert_eq!(
            be.read_content(&uri, ContentLevel::Detail).await.unwrap(),
            "仅详情"
        );

        // 行不存在 → 同为 not_found（语义一致）
        let missing = knowledge_uri("missing.md");
        let err_missing = be
            .read_content(&missing, ContentLevel::Detail)
            .await
            .unwrap_err();
        assert!(err_missing.is_not_found());
    }

    #[tokio::test]
    async fn test_delete_entry() {
        let be = setup().await;
        let uri = knowledge_uri("del.md");
        be.write_entry(&ContextEntry::new_file(uri.clone()))
            .await
            .unwrap();
        be.delete_entry(&uri).await.unwrap();
        assert!(!be.exists(&uri).await.unwrap());
    }

    /// 回归测试：删除条目不得误删同前缀的兄弟条目，但应级联删除子条目。
    #[tokio::test]
    async fn test_delete_entry_prefix_collision() {
        let be = setup().await;
        let parent = knowledge_uri("ab");
        let sibling = knowledge_uri("abc");
        let child = TianyanUri::new(
            ContextNamespace::Knowledge,
            vec!["ab".to_string(), "x.md".to_string()],
        );
        for uri in [&parent, &sibling, &child] {
            be.write_entry(&ContextEntry::new_file(uri.clone()))
                .await
                .unwrap();
        }

        // 删除父条目：应保留同前缀兄弟 "abc"，删除子条目 "ab/x.md"
        be.delete_entry(&parent).await.unwrap();

        assert!(!be.exists(&parent).await.unwrap(), "父条目应被删除");
        assert!(!be.exists(&child).await.unwrap(), "子条目应被级联删除");
        assert!(
            be.exists(&sibling).await.unwrap(),
            "同前缀兄弟条目不应被误删"
        );
    }

    #[tokio::test]
    async fn test_list_directory() {
        let be = setup().await;
        for name in &["a", "b", "c"] {
            let uri = TianyanUri::new(
                ContextNamespace::Knowledge,
                vec!["dir".to_string(), name.to_string()],
            );
            be.write_entry(&ContextEntry::new_file(uri)).await.unwrap();
        }
        let parent = TianyanUri::new(ContextNamespace::Knowledge, vec!["dir".to_string()]);
        // Parent may not exist as a separate row, but list_directory should still work
        be.write_entry(&ContextEntry::new_file(parent.clone()))
            .await
            .unwrap();
        let entries = be.list_directory(&parent).await.unwrap();
        assert_eq!(entries.len(), 3);
    }
    /// 回归测试：目录列举按**精确前缀**匹配——URI 中的 `_` 不得被当作
    /// LIKE 通配符。
    ///
    /// 旧实现 `uri LIKE 'prefix/%'` 会把 `_` 解释为「任意单字符」，
    /// 于是 `a_b/` 的列举结果会混入 `axb/` 下的条目。
    #[tokio::test]
    async fn test_list_directory_exact_prefix_underscore() {
        let be = setup().await;
        let target = TianyanUri::new(
            ContextNamespace::Knowledge,
            vec!["a_b".to_string(), "one.md".to_string()],
        );
        let decoy = TianyanUri::new(
            ContextNamespace::Knowledge,
            vec!["axb".to_string(), "two.md".to_string()],
        );
        for uri in [&target, &decoy] {
            be.write_entry(&ContextEntry::new_file(uri.clone()))
                .await
                .unwrap();
        }

        let parent = knowledge_uri("a_b");
        let entries = be.list_directory(&parent).await.unwrap();
        assert_eq!(entries.len(), 1, "只应列出 a_b 下的一级子条目");
        assert!(
            entries[0].metadata.uri.to_string().contains("a_b/one.md"),
            "列举结果误含通配符匹配到的兄弟目录条目：{}",
            entries[0].metadata.uri
        );
    }

    /// 回归：主键范围列举**不误含带 `-` 的兄弟前缀**，也不把二级当一级。
    ///
    /// 技能 id 常见 `godot-2d` / `godot-2d-movement`：`-`(0x2D) 小于 `/`(0x2F)，
    /// 兄弟落在范围 `[prefix/, prefix0)` 之外；`godot-2d/sub/c.md` 在范围内但属于
    /// 二级，由 Rust 侧的 `/` 过滤剔除。判别力：把范围下界从 `prefix/` 退化成
    /// `prefix`（不带斜杠），同级兄弟 `godot-2d-movement` 会被当成子条目混进来。
    #[tokio::test]
    async fn test_list_directory_range_excludes_dash_siblings() {
        let be = setup().await;
        let own = TianyanUri::new(
            ContextNamespace::Skill,
            vec!["godot-2d".to_string(), "a.md".to_string()],
        );
        let sibling = TianyanUri::new(
            ContextNamespace::Skill,
            vec!["godot-2d-movement".to_string(), "b.md".to_string()],
        );
        let deeper = TianyanUri::new(
            ContextNamespace::Skill,
            vec![
                "godot-2d".to_string(),
                "sub".to_string(),
                "c.md".to_string(),
            ],
        );
        for uri in [&own, &sibling, &deeper] {
            be.write_entry(&ContextEntry::new_file(uri.clone()))
                .await
                .unwrap();
        }

        let parent = TianyanUri::new(ContextNamespace::Skill, vec!["godot-2d".to_string()]);
        let entries = be.list_directory(&parent).await.unwrap();
        assert_eq!(
            entries.len(),
            1,
            "只应列出一级子条目（兄弟前缀与二级后代都不算）：{:?}",
            entries
                .iter()
                .map(|e| e.metadata.uri.to_string())
                .collect::<Vec<_>>()
        );
        assert!(
            entries[0]
                .metadata
                .uri
                .to_string()
                .ends_with("godot-2d/a.md"),
            "列举结果错：{}",
            entries[0].metadata.uri
        );
    }

    /// 回归测试：含非 ASCII 的 URI 前缀删除不得受「字节长度 vs 字符长度」
    /// 差异影响（SQL `substr`/`length` 按字符计，Rust `str::len()` 按字节）。
    #[tokio::test]
    async fn test_delete_entry_non_ascii_prefix() {
        let be = setup().await;
        let parent = knowledge_uri("中文目录");
        let child = TianyanUri::new(
            ContextNamespace::Knowledge,
            vec!["中文目录".to_string(), "c.md".to_string()],
        );
        for uri in [&parent, &child] {
            be.write_entry(&ContextEntry::new_file(uri.clone()))
                .await
                .unwrap();
        }

        be.delete_entry(&parent).await.unwrap();
        assert!(!be.exists(&parent).await.unwrap(), "父条目应被删除");
        assert!(
            !be.exists(&child).await.unwrap(),
            "非 ASCII 前缀下的子条目应被级联删除（长度单位须一致）"
        );
    }

    #[tokio::test]
    async fn test_append_content() {
        let be = setup().await;
        let uri = knowledge_uri("log.md");
        be.write_content(&uri, ContentLevel::Detail, "line1\n")
            .await
            .unwrap();
        be.append_content(&uri, ContentLevel::Detail, "line2\n")
            .await
            .unwrap();

        let content = be.read_content(&uri, ContentLevel::Detail).await.unwrap();
        assert_eq!(content, "line1\nline2\n");
    }

    #[tokio::test]
    async fn test_read_nonexistent_entry() {
        let be = setup().await;
        let uri = knowledge_uri("nope.md");
        let err = be.read_entry(&uri).await.unwrap_err();
        assert!(err.to_string().contains("未找到"));
    }
}
