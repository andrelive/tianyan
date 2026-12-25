//! 共享 SQLite 数据库连接，供 UsageStats 统计与 VFS 元数据共用。
//!
//! 设计：单个 SQLite 文件，多张表，统一管理 Schema 迁移。

use std::path::PathBuf;
use std::sync::Arc;

use rusqlite::Connection;

use crate::common::error::TianyanError;
use tokio::sync::{Mutex, MutexGuard, TryLockError};

/// 共享的 SQLite 数据库句柄。
///
/// 内部包装 `Arc<Mutex<Connection>>`，线程安全，支持多消费者。
#[derive(Clone)]
pub struct SqliteDb {
    conn: Arc<Mutex<Connection>>,
    path: PathBuf,
}

impl SqliteDb {
    /// 打开（或创建）指定路径的 SQLite 数据库。
    ///
    /// 错误在模块边界收敛为 [`TianyanError`]：rusqlite 的错误类型不外泄到
    /// `db` 模块之外（抽象泄漏收敛，ADR-020）。
    pub fn open(path: PathBuf) -> Result<Self, TianyanError> {
        if let Some(parent) = path.parent() {
            if let Err(e) = std::fs::create_dir_all(parent) {
                tracing::warn!(
                    path = %parent.display(),
                    error = %e,
                    "创建数据库目录失败（数据库打开可能失败）"
                );
            }
        }
        let conn = Connection::open(&path).map_err(|e| Self::open_error(&path, e))?;
        // foreign_keys=ON：启用 schema 中声明的 FK 约束（ON DELETE CASCADE 等）
        // busy_timeout：写冲突（另一个进程 / 运维工具持写锁）时自旋等待 5 秒，
        //   而不是立刻返回 "database is locked"。它**不解决**双写分叉（那由 ADR-040
        //   单写者 + `desktop::ensure_server` 的 data_dir 校验拦），只把偶发冲突
        //   从「立刻失败」变成「等一下」。
        conn.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON; \
             PRAGMA busy_timeout=5000;",
        )
        .map_err(|e| Self::open_error(&path, e))?;

        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            path,
        })
    }

    /// 创建内存数据库（测试用）。
    pub fn open_in_memory() -> Result<Self, TianyanError> {
        let conn = Connection::open_in_memory()
            .map_err(|e| TianyanError::Custom(format!("db: 打开内存数据库失败：{e}")))?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            path: PathBuf::from(":memory:"),
        })
    }

    /// 获取数据库文件路径。
    pub fn path(&self) -> &PathBuf {
        &self.path
    }

    /// 获取内部连接的引用（通过 Mutex 保护）。
    pub async fn lock(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().await
    }

    /// 非阻塞获取连接引用（不等待）。
    pub fn try_lock(&self) -> Result<MutexGuard<'_, Connection>, TryLockError> {
        self.conn.try_lock()
    }

    /// 打开失败的错误映射（路径 + 原因）。
    fn open_error(path: &std::path::Path, e: rusqlite::Error) -> TianyanError {
        TianyanError::Custom(format!("db: 打开数据库失败（{}）：{e}", path.display()))
    }

    /// 初始化所有表的 Schema。
    ///
    /// 错误在模块边界收敛为 [`TianyanError`]（实现内部仍用 rusqlite 错误，
    /// 但不再出现在公开签名上）。
    pub async fn init_all_schemas(&self) -> Result<(), TianyanError> {
        self.init_all_schemas_inner()
            .await
            .map_err(|e| TianyanError::Custom(format!("db: 初始化 schema 失败：{e}")))
    }

    /// schema 初始化的实现（内部使用 rusqlite 错误；私有，不外泄）。
    async fn init_all_schemas_inner(&self) -> Result<(), rusqlite::Error> {
        let conn = self.lock().await;
        // ADR-018：会话权威存储迁出 VFS（pre-release 本地数据，直接重建）。
        // 1) 清理 VFS 中残留的会话条目（旧 JSONL 伪文件）；
        // 2) 旧结构 session_messages（无 content_parts 列）直接 DROP 重建。
        let has_vfs_entries: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='vfs_entries')",
                [],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if has_vfs_entries {
            conn.execute(
                "DELETE FROM vfs_entries WHERE uri LIKE 'tianyan://session/%'",
                [],
            )?;
        }
        let has_content_parts: bool = {
            let mut stmt = conn.prepare("PRAGMA table_info(session_messages)")?;
            let cols = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .collect::<Result<Vec<_>, _>>()?;
            cols.iter().any(|c| c == "content_parts")
        };
        if !has_content_parts {
            conn.execute_batch(
                "DROP TABLE IF EXISTS session_messages_fts; DROP TABLE IF EXISTS session_messages;",
            )?;
        }
        // ADR-026 幂等迁移：旧 session_meta 表补 parent_session_id 列。
        // 必须在 SCHEMA_SQL 之前执行——SCHEMA_SQL 含
        // CREATE INDEX idx_session_meta_parent，旧表无该列时建索引直接报错
        // （0.2.6 首版 bug：迁移放在 execute_batch 之后，旧库启动即失败）。
        // 新库（表不存在）跳过 ALTER，由 SCHEMA_SQL 创建带列的表。
        let has_meta_table: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_meta')",
                [],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if has_meta_table {
            let has_parent_col: bool = {
                let mut stmt = conn.prepare("PRAGMA table_info(session_meta)")?;
                let cols = stmt
                    .query_map([], |r| r.get::<_, String>(1))?
                    .collect::<Result<Vec<_>, _>>()?;
                cols.iter().any(|c| c == "parent_session_id")
            };
            if !has_parent_col {
                conn.execute(
                    "ALTER TABLE session_meta ADD COLUMN parent_session_id TEXT",
                    [],
                )?;
            }
            // 幂等迁移：补 `first_request_tokens` 缓存列（列表查询不再解析 JSON）。
            // 老数据的值由运维工具 `backfill_first_request_tokens` 一次性回填；
            // 未回填时该列保持 NULL（列表侧按「基线未知」降级，不影响正确性）。
            let has_first_tokens_col: bool = {
                let mut stmt = conn.prepare("PRAGMA table_info(session_meta)")?;
                let cols = stmt
                    .query_map([], |r| r.get::<_, String>(1))?
                    .collect::<Result<Vec<_>, _>>()?;
                cols.iter().any(|c| c == "first_request_tokens")
            };
            if !has_first_tokens_col {
                conn.execute(
                    "ALTER TABLE session_meta ADD COLUMN first_request_tokens INTEGER",
                    [],
                )?;
            }
            // 幂等迁移：补 `visible_from_seq`（回退水位，ADR-056）。
            //
            // **必须补**：新库由 `SCHEMA_SQL` 建表时带该列，老库没有 → `list_meta`
            // 里 `sql < COALESCE(visible_from_seq, MAX)` 的可见性条件直接
            // `no such column: sm.visible_from_seq`，**整个会话列表 500** 且前端
            // 一片空白（1.2.7 实发事故：单测都在内存库上跑、走的是 SCHEMA_SQL 建表，
            // 唯一测不出来的就是「老库缺列」这条路径）。
            let has_visible_col: bool = {
                let mut stmt = conn.prepare("PRAGMA table_info(session_meta)")?;
                let cols = stmt
                    .query_map([], |r| r.get::<_, String>(1))?
                    .collect::<Result<Vec<_>, _>>()?;
                cols.iter().any(|c| c == "visible_from_seq")
            };
            if !has_visible_col {
                conn.execute(
                    "ALTER TABLE session_meta ADD COLUMN visible_from_seq INTEGER",
                    [],
                )?;
            }
        }
        // 幂等迁移：旧 background_tasks 表补 kind 列（8817eb7 加列时未迁移，
        // 旧库 SELECT/INSERT 含 kind 报 no such column——后台任务持久化失效）。
        // 同样必须在 SCHEMA_SQL 之前（SCHEMA_SQL 的 CREATE TABLE 对已存在表不生效）。
        let has_bt_table: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='background_tasks')",
                [],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if has_bt_table {
            let cols: Vec<String> = {
                let mut stmt = conn.prepare("PRAGMA table_info(background_tasks)")?;
                let collected = stmt
                    .query_map([], |r| r.get::<_, String>(1))?
                    .collect::<Result<Vec<_>, _>>()?;
                collected
            };
            if !cols.iter().any(|c| c == "kind") {
                conn.execute(
                    "ALTER TABLE background_tasks ADD COLUMN kind TEXT NOT NULL DEFAULT 'delegate'",
                    [],
                )?;
            }
            // 幂等迁移（U5）：补 working_directory 列——task_status 默认视野
            // 按归属工作目录过滤；旧库缺列时 SELECT 报 no such column。
            if !cols.iter().any(|c| c == "working_directory") {
                conn.execute(
                    "ALTER TABLE background_tasks ADD COLUMN working_directory TEXT",
                    [],
                )?;
            }
        }
        // 幂等迁移（0.6.8）：usage_logs 补请求性能列（TTFT / 总耗时，毫秒；
        // -1 = 未知——历史行与非流式路径）。底部统计条展示最近一次请求的
        // TTFT 与生成速度。同样必须在 SCHEMA_SQL 之前（CREATE TABLE 对已存在
        // 表不生效）。ADD COLUMN 为元数据级操作（不重写表）；单行 +5~6 B。
        let has_usage_table: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='usage_logs')",
                [],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if has_usage_table {
            let cols: Vec<String> = {
                let mut stmt = conn.prepare("PRAGMA table_info(usage_logs)")?;
                let collected = stmt
                    .query_map([], |r| r.get::<_, String>(1))?
                    .collect::<Result<Vec<_>, _>>()?;
                collected
            };
            if !cols.iter().any(|c| c == "ttft_ms") {
                conn.execute(
                    "ALTER TABLE usage_logs ADD COLUMN ttft_ms INTEGER NOT NULL DEFAULT -1",
                    [],
                )?;
            }
            if !cols.iter().any(|c| c == "duration_ms") {
                conn.execute(
                    "ALTER TABLE usage_logs ADD COLUMN duration_ms INTEGER NOT NULL DEFAULT -1",
                    [],
                )?;
            }
        }
        // 迁移：vfs_entries 补 `importance` 列。早期这个值只活在记忆条目 detail 的
        // markdown 里（「- **重要性**: 0.76」），而 `read_entry` 重建元数据时取默认
        // 0.5 —— 界面显示、按重要性排序、以及任何加权计算拿到的都是假值。
        if has_vfs_entries {
            let cols: Vec<String> = {
                let mut stmt = conn.prepare("PRAGMA table_info(vfs_entries)")?;
                let collected = stmt
                    .query_map([], |r| r.get::<_, String>(1))?
                    .collect::<Result<Vec<_>, _>>()?;
                collected
            };
            if !cols.iter().any(|c| c == "importance") {
                conn.execute(
                    "ALTER TABLE vfs_entries ADD COLUMN importance REAL NOT NULL DEFAULT 0.5",
                    [],
                )?;
            }
            if !cols.iter().any(|c| c == "access_count") {
                conn.execute(
                    "ALTER TABLE vfs_entries ADD COLUMN access_count INTEGER NOT NULL DEFAULT 0",
                    [],
                )?;
            }
            if !cols.iter().any(|c| c == "last_accessed") {
                conn.execute("ALTER TABLE vfs_entries ADD COLUMN last_accessed TEXT", [])?;
            }
        }
        conn.execute_batch(SCHEMA_SQL)?;
        apply_versioned_migrations(&conn)?;
        // 幂等迁移：`idx_session_messages_msgid` 升级为 UNIQUE（见函数文档）。
        // 必须在 SCHEMA_SQL 之后：它要读 `sqlite_master` 里实际建成的索引定义
        // （`CREATE UNIQUE INDEX IF NOT EXISTS` 对**已存在的同名普通索引**会短路）。
        ensure_msgid_unique_index(&conn)?;
        Ok(())
    }
}

/// 有序版本化迁移（ADR-060）。
///
/// `SCHEMA_SQL` 是 **v1 基线**（全部 `IF NOT EXISTS`，新库与旧库都能跑）；基线之后
/// 的 schema 变更只加在本列表，不再往 [`SqliteDb::init_all_schemas_inner`] 里堆
/// 「PRAGMA table_info 探测 + ALTER」的历史补丁。
///
/// 约定：
/// - 版本号从 2 起，单调递增，**只增不改**（已应用的条目不得修改 SQL）；
/// - 每条 SQL 必须幂等或可重入（迁移可能因进程崩溃在中途中断，下次重跑）；
/// - 应用成功后写入 `schema_migrations`，失败则整体返回错误（服务起不来好过带着
///   半截 schema 跑）。
const MIGRATIONS: &[(u32, &str)] = &[
    // v2：会话归档列（ADR-061）。`NULL` = 未归档；`epoch 毫秒`。
    //
    // **为什么是独立列而不是 `header_json` 里的字段**：会话列表要在 SQL 里
    // 过滤（默认不含归档）与排序，`json_extract(header_json, ...)` 必须逐行
    // 解析 JSON——`first_request_tokens` 有过这个先例（52 会话 / 13.6 万条时
    // 1802 ms，每次列表刷新都付）。独立列让过滤变成走 `archived_at` 的
    // O(1) 判断，且为「归档 N 天后删除」提供可直接比较的时间戳。
    //
    // 不加索引：会话表规模是百～千行级（实测 62 条），全表扫的代价远低于
    // 一条索引的写放大；等真的到万级再按实测加。
    (2, "ALTER TABLE session_meta ADD COLUMN archived_at INTEGER"),
    // ── v3 起：记忆闭环（ADR-062）────────────────────────────────
    //
    // 一条迁移只放**一条** DDL：`ALTER TABLE ... ADD COLUMN` 没有 `IF NOT EXISTS`，
    // 而 `execute_batch` 遇到「列已存在」会中断后续语句。若把四列写进同一个 batch，
    // 「前两列已加、第三列写入前崩溃」的重跑会让第 3、4 列永远加不上（ADR-060 的
    // 可重入约定）。拆成一条一版后，每条的幂等判定都是独立的。
    //
    // `state` 默认 `active`：存量事实全部视为仍然成立，I1（同主题单活值）因此
    // **不能**用唯一索引强制——实测存量已有 50 组同 (subject, predicate) 多值，
    // 建唯一索引会让服务起不来。I1 由 `FactsRepo::put` 的代码路径 + 验收 SQL 保证。
    (
        3,
        "ALTER TABLE vfs_facts ADD COLUMN state TEXT NOT NULL DEFAULT 'active'",
    ),
    (4, "ALTER TABLE vfs_facts ADD COLUMN superseded_by INTEGER"),
    // 值级唯一（含 `source_uri`）：同一出处重复抽取同一事实时覆盖写而不是叠加。
    //
    // 建索引前**先按 (confidence 高, id 小) 去重**：旧注释靠「实测 2223 行里 0 组重复」
    // 这一一次性取样；存量若真有重复（v5 之前的 `put` 不依赖该索引去重），
    // `CREATE UNIQUE INDEX` 报 `UNIQUE constraint failed` → 迁移返回 Err → **服务起不来**
    //（且没有修复工具）。去重口径与 `memory/entity.rs::normalize_fact_subjects` 一致。
    (
        5,
        "DELETE FROM vfs_facts WHERE id IN ( \
             SELECT id FROM ( \
                 SELECT id, ROW_NUMBER() OVER ( \
                     PARTITION BY subject, predicate, object, source_uri \
                     ORDER BY confidence DESC, id ASC \
                 ) AS rn FROM vfs_facts \
             ) WHERE rn > 1 \
         ); \
         CREATE UNIQUE INDEX IF NOT EXISTS uq_facts_value \
         ON vfs_facts(subject, predicate, object, source_uri)",
    ),
    // 同主题单活值的查询入口（`put` 的状态机与 I1 验收都走这条索引）。
    (
        6,
        "CREATE INDEX IF NOT EXISTS idx_facts_live ON vfs_facts(subject, predicate, state)",
    ),
    // 消费回执（ADR-062 §2.6）：这次工具执行注入了哪些记忆/经验条目。
    // 存在的唯一目的是把 `doc_access`（命中）与 `executions`（成败）接起来，
    // 否则「这条规则命中后任务更成功了吗」永远不可答。
    (7, "ALTER TABLE executions ADD COLUMN injected_uris TEXT"),
    // v8：条目主题键（ADR-062 §2.2 / ADR-063 §8 的 B 路）。
    //
    // `topic` 是「这条记忆讲什么」，由写入方声明。它不同于 `vfs_facts` 的
    // `(subject, predicate)`——后者是条目主张的实体关系，实测（54 组候选里
    // 「用户｜要求」「首次失败｜错误」这类噪声占满）不能当主题用。
    //
    // 不加索引、不强制唯一：同主题允许多条并存，直到重整把它们合并；唯一性由
    // 重整循环收敛，不由 schema 拒绝（存量条目没有 topic，加唯一约束会起不来）。
    (8, "ALTER TABLE vfs_entries ADD COLUMN topic TEXT"),
    // v9：会话的「通知已交付水位」（评审稿 §7.4；ADR 待补）。`NULL` = 尚未初始化，加载时按
    // **库尾**起算（「从今天算账」，不把历史通知全部重放）。
    //
    // 为什么必须是**持久列**而不是进程内计数：`WorkingSet::last_consumed_seq` 是
    // `AtomicI64`，`rebuild()` 会把它直接置成库尾——重启后「哪些通知已汇总」无从
    // 得知，「从事实重建待办」就落不了地（2026-12-14 复盘 §7.4）。这条列是「已交付
    // 到哪」的唯一权威，与 `last_consumed_seq`（读到哪，仅供上下文注入）分离。
    //
    // 为什么是列而不是 `header_json` 字段：与 `archived_at` 同一理由——查询/过滤
    // 需要走 SQL 而不逐行解 JSON；且这是**单调前推**的小整数，列语义更直白。
    (
        9,
        "ALTER TABLE session_meta ADD COLUMN notice_cursor INTEGER",
    ),
    // v10：事实的「何时起成立」（记忆本体 v0 第八批）。
    //
    // 之前只有 `updated_at`（最后一次写入时刻）——「这条结论从什么时候开始成立」不可见。
    // `valid_from` 在插入时置 `datetime('now')`（默认 = 写入时刻）；存量行 NULL。
    (10, "ALTER TABLE vfs_facts ADD COLUMN valid_from TEXT"),
    // v11：存量回填——用 `updated_at`（最后一次写入时刻）近似「何时起成立」。
    (
        11,
        "UPDATE vfs_facts SET valid_from = updated_at WHERE valid_from IS NULL",
    ),
    // v12：会话消息 `message_id` 去重（`idx_session_messages_msgid` 升级 UNIQUE 的前置）。
    //
    // `ensure_msgid_unique_index`（在迁移之后跑）遇存量重复只能降级回普通索引
    // （保「服务起得来」）。实测 3 组 6 行重复（全为 role='tool' 的空占位、seq 相邻
    // 的双写残留）：按 (session_id, message_id) 分组保留 seq 最小的一行、删其余。
    // 去重后同一次启动里 ensure 即可把索引升成 UNIQUE。
    (
        12,
        "DELETE FROM session_messages WHERE id IN ( \
             SELECT id FROM ( \
                 SELECT id, ROW_NUMBER() OVER ( \
                     PARTITION BY session_id, message_id \
                     ORDER BY seq ASC, id ASC \
                 ) AS rn FROM session_messages \
             ) WHERE rn > 1 \
         )",
    ),
];

/// 应用 `MIGRATIONS` 里尚未执行的迁移，并记录版本。
fn apply_versioned_migrations(conn: &Connection) -> Result<(), rusqlite::Error> {
    // 基线版本固定为 1：SCHEMA_SQL 已执行过即视为已应用（幂等，不重复记录）。
    conn.execute(
        "INSERT OR IGNORE INTO schema_migrations(version, applied_at) VALUES(1, datetime('now'))",
        [],
    )?;
    let current: i64 = conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
        [],
        |r| r.get(0),
    )?;
    for (version, sql) in MIGRATIONS {
        if i64::from(*version) <= current {
            continue;
        }
        // 可重入：`ALTER TABLE ... ADD COLUMN` 没有 `IF NOT EXISTS`，而
        // 「DDL 已执行、写版本号前进程崩溃」会让下次启动重跑同一条语句。
        // 只把「列已存在」当成功（幂等），其余错误照旧上抛——迁移失败
        // 必须让服务起不来，不能带着半截 schema 跑。
        match conn.execute_batch(sql) {
            Ok(()) => {}
            Err(e) if is_already_applied(&e) => {
                tracing::warn!(
                    version,
                    error = %e,
                    "db: schema 迁移语句已生效（按已应用处理，补写版本号）"
                );
            }
            Err(e) => return Err(e),
        }
        conn.execute(
            "INSERT INTO schema_migrations(version, applied_at) VALUES(?1, datetime('now'))",
            rusqlite::params![version],
        )?;
        tracing::info!(version, "db: schema 迁移已应用");
    }
    Ok(())
}

/// 迁移语句是否**已经生效**（重跑同一 DDL 时视为幂等成功）。
///
/// 判据只认 SQLite 对「重复加列」的固定报错文本：`duplicate column name`。
/// 其余错误（语法、锁、磁盘）必须上抛——把未知失败当成功会静默留下一半 schema。
fn is_already_applied(err: &rusqlite::Error) -> bool {
    match err {
        rusqlite::Error::SqliteFailure(_, Some(msg)) => msg.contains("duplicate column name"),
        _ => false,
    }
}

/// 把 `idx_session_messages_msgid` 升级为 UNIQUE（幂等；失败降级 + 告警）。
///
/// **为什么要显式比对**：老库上同名索引是**非唯一**的，而 `SCHEMA_SQL` 里的
/// `CREATE UNIQUE INDEX IF NOT EXISTS` 会因为「索引已存在」直接短路——拿不到
/// 唯一性，必须先 DROP 再建。
///
/// **为什么值得 UNIQUE**：`find_seq` 用 `LIMIT 1` 取一条来定位回退锚点。消息 ID
/// 的唯一性只由进程内的 `AtomicU64` 计数器保证（`msg_{ms}_{seq}`），跨进程双写、或
/// 同一毫秒内重启（计数器归零）都可能重复 → `find_seq` 返回**不确定的那条** →
/// 回退静默错位、前端列表 key 冲突。唯一索引把「静默错位」变成「写入时明确失败」。
///
/// **失败降级**：存量若有重复行（历史脏数据），建唯一索引会失败——此时重建普通
/// 索引并告警，**不让服务起不来**（重复行需人工处理；数据安全优先于索引完备）。
fn ensure_msgid_unique_index(conn: &Connection) -> Result<(), rusqlite::Error> {
    const NAME: &str = "idx_session_messages_msgid";
    let existing: Option<String> = match conn.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'index' AND name = ?1",
        [NAME],
        |r| r.get::<_, Option<String>>(0),
    ) {
        Ok(sql) => sql,
        // 索引不存在（表还没建 / 首次迁移）→ 交给 SCHEMA_SQL 建
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(()),
        Err(e) => return Err(e),
    };
    if existing
        .as_deref()
        .is_some_and(|sql| sql.to_ascii_uppercase().contains("UNIQUE"))
    {
        return Ok(());
    }
    conn.execute(&format!("DROP INDEX IF EXISTS {NAME}"), [])?;
    let ddl = |unique: bool| {
        format!(
            "CREATE {}INDEX IF NOT EXISTS {NAME} ON session_messages(session_id, message_id)",
            if unique { "UNIQUE " } else { "" }
        )
    };
    match conn.execute_batch(&ddl(true)) {
        Ok(()) => Ok(()),
        Err(e) => {
            tracing::warn!(
                error = %e,
                "会话消息 ID 索引升级为 UNIQUE 失败（存量存在重复 message_id？）——\
                 降级保留普通索引；重复 ID 上的 `find_seq` 定位可能不确定"
            );
            conn.execute_batch(&ddl(false))
        }
    }
}

/// 统一的数据库 Schema。
const SCHEMA_SQL: &str = "
    -- 版本化迁移台账（ADR-060）：SCHEMA_SQL 是 v1 基线（幂等），之后的 schema
    -- 变更走 `MIGRATIONS` 有序列表 + 本表记录，避免继续往 init 函数里堆
    -- 「PRAGMA table_info 探测 + ALTER」的历史补丁。
    CREATE TABLE IF NOT EXISTS schema_migrations (
        version    INTEGER PRIMARY KEY,
        applied_at TEXT NOT NULL DEFAULT (datetime('now'))
    );

    -- 技能调用统计
    CREATE TABLE IF NOT EXISTS skill_calls (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        skill_id    TEXT    NOT NULL,
        success     INTEGER NOT NULL,
        time_us     INTEGER NOT NULL,
        recorded_at TEXT    NOT NULL DEFAULT (datetime('now'))
    );
    CREATE INDEX IF NOT EXISTS idx_skill_calls_skill ON skill_calls(skill_id, recorded_at);

    -- 文档访问统计
    CREATE TABLE IF NOT EXISTS doc_access (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        uri         TEXT    NOT NULL,
        event_type  TEXT    NOT NULL,
        score       REAL,
        recorded_at TEXT    NOT NULL DEFAULT (datetime('now'))
    );
    CREATE INDEX IF NOT EXISTS idx_doc_access_uri ON doc_access(uri, event_type);

    -- 搜索查询日志
    CREATE TABLE IF NOT EXISTS daily_search_queries (
        id            INTEGER PRIMARY KEY AUTOINCREMENT,
        query_text    TEXT    NOT NULL,
        result_count  INTEGER NOT NULL,
        top_namespace TEXT,
        recorded_at   TEXT    NOT NULL DEFAULT (datetime('now'))
    );
    CREATE INDEX IF NOT EXISTS idx_daily_queries_date ON daily_search_queries(recorded_at);

    -- VFS 条目内容
    CREATE TABLE IF NOT EXISTS vfs_entries (
        uri              TEXT PRIMARY KEY,
        is_directory     INTEGER DEFAULT 0,
        abstract_content TEXT,
        overview_content TEXT,
        detail_content   TEXT,
        -- 条目重要性（0.0–1.0）。**必须结构化落库**：早期只有记忆条目的 detail
        -- markdown 里写着「重要性: 0.76」，而 `read_entry` 重建元数据时取默认 0.5
        -- ——界面/排序/加权拿到的全是假值（实测记忆页 131 条清一色 0.50）。
        created_at       TEXT DEFAULT (datetime('now')),
        updated_at       TEXT DEFAULT (datetime('now')),
        importance       REAL NOT NULL DEFAULT 0.5,
        -- 使用计数与最后使用时间：只有「检索命中并注入上下文」才累加
        access_count     INTEGER NOT NULL DEFAULT 0,
        last_accessed    TEXT
    );

    -- 关系派生索引（ADR-058）：从条目正文抽取的显式引用（`tianyan://` / 代码路径）。
    -- **可重建**：`related` 查询时按正文懒抽取 + 覆盖式写入，不是内容权威；
    -- 删表重抽不丢任何用户数据（内容仍在 vfs_entries）。反向关系不重复存。
    CREATE TABLE IF NOT EXISTS vfs_relations (
        from_uri    TEXT    NOT NULL,
        to_uri      TEXT    NOT NULL,
        kind        TEXT    NOT NULL,
        weight      REAL    NOT NULL DEFAULT 1.0,
        occurrences INTEGER NOT NULL DEFAULT 1,
        evidence    TEXT,
        updated_at  TEXT    NOT NULL DEFAULT (datetime('now')),
        PRIMARY KEY (from_uri, to_uri, kind)
    );
    CREATE INDEX IF NOT EXISTS idx_vfs_relations_from ON vfs_relations(from_uri, kind);
    CREATE INDEX IF NOT EXISTS idx_vfs_relations_to ON vfs_relations(to_uri, kind);

    -- 条目别名（ADR-058）：移动/归档后「旧 URI → 新 URI」。正文里的引用不会随
    -- 移动改写（不改用户内容），抽取与查询靠它把旧引用解析到最新条目——
    -- 否则懒抽取会把 move 时改写好的边又覆盖回旧 URI。
    CREATE TABLE IF NOT EXISTS vfs_aliases (
        old_uri  TEXT PRIMARY KEY,
        new_uri  TEXT NOT NULL,
        moved_at TEXT NOT NULL DEFAULT (datetime('now'))
    );
    CREATE INDEX IF NOT EXISTS idx_vfs_aliases_new ON vfs_aliases(new_uri);

    -- 结构层（ADR-059）：实体 / 条目-实体关联 / 事实。
    -- 与 vfs_relations 同类：**可重建的派生索引**（摘要任务从正文抽取），
    -- 不是内容权威；删表重抽不丢任何用户数据。
    CREATE TABLE IF NOT EXISTS vfs_entities (
        id         TEXT PRIMARY KEY,          -- 归一化名（小写、压空白）
        kind       TEXT NOT NULL DEFAULT 'other',
        name       TEXT NOT NULL,             -- 展示名（原样）
        aliases    TEXT NOT NULL DEFAULT '[]',
        updated_at TEXT NOT NULL DEFAULT (datetime('now'))
    );
    CREATE TABLE IF NOT EXISTS vfs_entry_entities (
        uri        TEXT NOT NULL,
        entity_id  TEXT NOT NULL,
        salience   REAL NOT NULL DEFAULT 1.0,
        updated_at TEXT NOT NULL DEFAULT (datetime('now')),
        PRIMARY KEY (uri, entity_id)
    );
    CREATE INDEX IF NOT EXISTS idx_vfs_entry_entities_entity ON vfs_entry_entities(entity_id);
    CREATE TABLE IF NOT EXISTS vfs_facts (
        id         INTEGER PRIMARY KEY AUTOINCREMENT,
        subject    TEXT NOT NULL,
        predicate  TEXT NOT NULL,
        object     TEXT NOT NULL,
        source_uri TEXT NOT NULL,
        confidence REAL NOT NULL DEFAULT 0.6,
        updated_at TEXT NOT NULL DEFAULT (datetime('now'))
    );
    CREATE INDEX IF NOT EXISTS idx_vfs_facts_source ON vfs_facts(source_uri);
    CREATE INDEX IF NOT EXISTS idx_vfs_facts_subject ON vfs_facts(subject, predicate);

    -- 词表外谓词候选池（记忆本体 v0 第四批）：写入侧拒收的 predicate 留在这里
    -- （attempts 计数 + 最近样例），供每日演化任务审阅（归到现有 16 个关系 / 提案新关系）。
    -- 幂等 upsert：同 predicate 只一条；`sample` 取最近一次非空样例。
    CREATE TABLE IF NOT EXISTS fact_predicate_candidates (
        predicate  TEXT PRIMARY KEY,
        attempts   INTEGER NOT NULL DEFAULT 0,
        first_seen TEXT NOT NULL DEFAULT (datetime('now')),
        last_seen  TEXT NOT NULL DEFAULT (datetime('now')),
        sample     TEXT
    );

    -- 后台任务状态（ADR-013：任务实体化——状态脱离调用栈持久化，
    -- 重启可查询可恢复；Running/Pending 任务重启后标记为 Failed）
    CREATE TABLE IF NOT EXISTS background_tasks (
        id                 TEXT PRIMARY KEY,
        kind               TEXT    NOT NULL DEFAULT 'delegate',
        description        TEXT    NOT NULL,
        status             TEXT    NOT NULL,
        parent_session_id  TEXT    NOT NULL,
        result             TEXT,
        error              TEXT,
        created_at         INTEGER NOT NULL,
        completed_at       INTEGER,
        seq                INTEGER NOT NULL,
        working_directory  TEXT
    );
    CREATE INDEX IF NOT EXISTS idx_background_tasks_session ON background_tasks(parent_session_id, seq);

    -- 结构化 Trace（G6）：会话/任务执行 span，支持事后回放与坏例分析。
    -- 按 (session_id, task_id, turn_index) 分组还原调用树；由 TraceCollector
    -- 缓冲批量写入并清理超出保留窗口的旧记录。
    CREATE TABLE IF NOT EXISTS trace_spans (
        id            INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id    TEXT    NOT NULL,
        task_id       TEXT,
        turn_index    INTEGER,
        kind          TEXT    NOT NULL,
        name          TEXT    NOT NULL,
        detail        TEXT    NOT NULL DEFAULT '',
        duration_ms   INTEGER NOT NULL DEFAULT 0,
        tokens        INTEGER NOT NULL DEFAULT 0,
        success       INTEGER NOT NULL DEFAULT 1,
        error         TEXT,
        recorded_at   TEXT    NOT NULL DEFAULT (datetime('now'))
    );
    CREATE INDEX IF NOT EXISTS idx_trace_spans_session ON trace_spans(session_id, id);
    CREATE INDEX IF NOT EXISTS idx_trace_spans_task ON trace_spans(task_id, id);

    -- GEPA 执行记录（ADR-017：GEPA 数据层；派生统计数据，可重建。
    -- 由 ToolObservabilityListener 每次工具执行后写入，供演化智能体查询）
    CREATE TABLE IF NOT EXISTS executions (
        id                INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id        TEXT    NOT NULL,
        tool_name         TEXT    NOT NULL,
        category          TEXT    NOT NULL,
        task_description  TEXT    NOT NULL,
        success           INTEGER NOT NULL,
        execution_time_ms INTEGER NOT NULL,
        skills_used       TEXT    NOT NULL DEFAULT '[]',
        steps_json        TEXT    NOT NULL DEFAULT '[]',
        result            TEXT    NOT NULL DEFAULT '',
        ts                INTEGER NOT NULL,
        recorded_at       TEXT    NOT NULL DEFAULT (datetime('now'))
    );
    CREATE INDEX IF NOT EXISTS idx_executions_cat_ts ON executions(category, ts);
    CREATE INDEX IF NOT EXISTS idx_executions_tool_ts ON executions(tool_name, ts);
    CREATE INDEX IF NOT EXISTS idx_executions_session_ts ON executions(session_id, ts);

    -- 会话消息权威存储（ADR-018：迁出 VFS，JSONL 不再保存）。
    -- seq 为会话内消息序号（追加顺序；唯一索引防并发撞号）；
    -- content_parts 为完整 StructuredMessage JSON（唯一真相）；
    -- text/tool_text 为派生列（FTS 回忆/窗口查询用；空消息占 seq 但不进 FTS）。
    CREATE TABLE IF NOT EXISTS session_messages (
        id            INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id    TEXT    NOT NULL,
        seq           INTEGER NOT NULL,
        message_id    TEXT    NOT NULL,
        role          TEXT    NOT NULL,
        text          TEXT    NOT NULL DEFAULT '',
        tool_text     TEXT    NOT NULL DEFAULT '',
        tokens        INTEGER NOT NULL DEFAULT 0,
        ts            INTEGER NOT NULL,
        content_parts TEXT    NOT NULL DEFAULT '',
        recorded_at   TEXT    NOT NULL DEFAULT (datetime('now'))
    );
    CREATE UNIQUE INDEX IF NOT EXISTS idx_session_messages_uniq ON session_messages(session_id, seq);
    CREATE INDEX IF NOT EXISTS idx_session_messages_session_ts ON session_messages(session_id, ts);
    -- 按消息 ID 定位 seq（回退/重做的锚点定位）：覆盖索引，含 seq 不回表——
    -- 没有它只能全量加载整条链再线性找位置（实测 1300+ 条会话每次回退多花上百毫秒）
    -- UNIQUE：`find_seq` 以 `LIMIT 1` 定位回退锚点，ID 必须唯一（见
    -- `ensure_msgid_unique_index` 的文档——升级老库的非唯一同名索引走那里）。
    CREATE UNIQUE INDEX IF NOT EXISTS idx_session_messages_msgid ON session_messages(session_id, message_id);

    -- 会话级状态（ADR-018：替代 JSONL 首行 SessionHeader；
    -- injectable 快照 + title/ended_at/created_at 唯一持久化 home）
    CREATE TABLE IF NOT EXISTS session_meta (
        session_id  TEXT PRIMARY KEY,
        header_json TEXT NOT NULL DEFAULT '{}',
        created_at  INTEGER,
        updated_at  TEXT DEFAULT (datetime('now')),
        -- ADR-026：子智能体会话关联主会话（NULL = 主会话；查询/级联/过滤直接走 SQL）
        parent_session_id TEXT,
        -- 会话**首条带输入用量的 assistant** 的 `tokens.input`（缓存列；NULL = 未知）。
        -- 会话列表直接读它：此前是用子查询「找 seq 最小且 tokens.input > 0 的
        -- assistant」，其 `json_extract` 条件要求逐条解析 JSON —— 实测 52 个会话 /
        -- 13.6 万条消息时该查询 1802 ms（每次列表刷新都付）。列在首条落库时固化一次
        -- （`rewrite` 时按内存里的完整链重算），老数据由 `backfill_first_request_tokens`
        -- 一次性回填；未回填期间列表返回 NULL，前端按「基线缺失」回退原行为。
        first_request_tokens INTEGER,
        -- 回退水位（ADR-056）：`seq >= visible_from_seq` 的行是「已回退但尚未清理」
        -- 的重做数据——它们**仍在表里**（重做 = 把水位移回 NULL，一行都不用搬），
        -- 但**对一切读不可见**。NULL = 全部可见。
        -- ⚠️ 不变式：所有读 `session_messages` 的 SQL 必须带可见性条件
        -- （`SessionStore::visible_cond`），漏一处就会读到已回退的内容
        -- （FTS 能搜到、列表 count 虚高）——这类错误是静默的。
        visible_from_seq INTEGER
    );
    CREATE INDEX IF NOT EXISTS idx_session_meta_parent ON session_meta(parent_session_id);

    -- LLM 用量日志（token 统计：每次 LLM 调用一行，覆盖聊天/子代理/演化任务；
    -- 由 AgentLoop 每轮拿到 turn_usage 后写入，供统计面板按 provider/model/时段聚合）
    CREATE TABLE IF NOT EXISTS usage_logs (
        id                INTEGER PRIMARY KEY AUTOINCREMENT,
        session_id        TEXT    NOT NULL,
        provider          TEXT    NOT NULL DEFAULT '',
        model             TEXT    NOT NULL DEFAULT '',
        uncached_input    INTEGER NOT NULL DEFAULT 0,
        cached_input      INTEGER NOT NULL DEFAULT 0,
        completion_tokens INTEGER NOT NULL DEFAULT 0,
        total_tokens      INTEGER NOT NULL DEFAULT 0,
        -- 请求性能（毫秒；-1 = 未知——历史行 / 非流式路径 / 无 usage）
        ttft_ms           INTEGER NOT NULL DEFAULT -1,
        duration_ms       INTEGER NOT NULL DEFAULT -1,
        ts                INTEGER NOT NULL,
        recorded_at       TEXT    NOT NULL DEFAULT (datetime('now'))
    );
    CREATE INDEX IF NOT EXISTS idx_usage_logs_ts ON usage_logs(ts);
    CREATE INDEX IF NOT EXISTS idx_usage_logs_model ON usage_logs(provider, model);
    -- 会话级统计（`/usage/stats?session_id=` 与「每步刷新底部统计行」）都按 session
    -- 过滤：没有这条索引就得全表扫 —— 而表随每次 LLM 调用长一行（含子代理与演化
    -- 任务），量级上来后每步一次查询会变成几十毫秒的固定开销。
    CREATE INDEX IF NOT EXISTS idx_usage_logs_session ON usage_logs(session_id, ts);

    -- FTS5 倒排索引（trigram tokenizer：中文子串匹配；rowid 对应 session_messages.id）
    CREATE VIRTUAL TABLE IF NOT EXISTS session_messages_fts USING fts5(
        text,
        tokenize = 'trigram'
    );
";

#[cfg(test)]
mod lock_tests {
    use super::*;

    #[tokio::test]
    async fn test_connection_close_releases_file_lock() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("t.db");
        {
            let db = SqliteDb::open(db_path.clone()).unwrap();
            {
                let conn = db.lock().await;
                conn.execute_batch("CREATE TABLE t(x);").unwrap();
            }
        }
        // SqliteDb dropped → Connection should be closed → rename should work
        let probe = dir.path().join("t2.db");
        std::fs::rename(&db_path, &probe).unwrap();
        std::fs::rename(&probe, &db_path).unwrap();
    }

    /// 版本化迁移（ADR-060）：基线版本记录为 1，之后按 `MIGRATIONS` 逐条推进；
    /// 重复初始化幂等。
    ///
    /// 断言按 **`MIGRATIONS` 的实际内容**算期望值，而不是写死 1——否则每加一条
    /// 迁移这条测试都会红（ADR-061 加 v2 时正是如此）。
    #[tokio::test]
    async fn test_schema_migrations_records_baseline_and_is_idempotent() {
        let db = SqliteDb::open_in_memory().unwrap();
        db.init_all_schemas().await.unwrap();
        let expected_max = MIGRATIONS
            .iter()
            .map(|(v, _)| i64::from(*v))
            .max()
            .unwrap_or(1)
            .max(1);
        {
            let conn = db.lock().await;
            let version: i64 = conn
                .query_row(
                    "SELECT COALESCE(MAX(version), 0) FROM schema_migrations",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(
                version, expected_max,
                "台账最高版本应等于基线（或最后一条迁移）"
            );
            // 基线 1 必须在（新库与旧库都记）
            let baseline: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM schema_migrations WHERE version = 1",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(baseline, 1, "SCHEMA_SQL 基线应记录为版本 1");
        }
        // 幂等：重复初始化不报错，也不重复记录任何版本
        db.init_all_schemas().await.unwrap();
        let conn = db.lock().await;
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            count as usize,
            1 + MIGRATIONS.len(),
            "版本数 = 基线 1 + 迁移条目数（重复初始化不新增）：{count}"
        );
    }

    /// 回归（0.2.6 首版 bug）：旧库 session_meta 表无 parent_session_id 列时，
    /// init_all_schemas 必须先 ALTER 加列再执行 SCHEMA_SQL（SCHEMA_SQL 含
    /// 该列的索引创建，顺序颠倒会 no such column 启动失败）。
    #[tokio::test]
    async fn test_migration_adds_parent_session_id_before_schema_sql() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy.db");
        {
            // 模拟 0.2.5 旧库：session_meta 无 parent_session_id 列
            let db = SqliteDb::open(db_path.clone()).unwrap();
            {
                let conn = db.lock().await;
                conn.execute_batch(
                    "CREATE TABLE session_meta (
                        session_id  TEXT PRIMARY KEY,
                        header_json TEXT NOT NULL DEFAULT '{}',
                        created_at  INTEGER,
                        updated_at  TEXT DEFAULT (datetime('now'))
                    );
                    INSERT INTO session_meta (session_id) VALUES ('legacy-session');",
                )
                .unwrap();
            }
            db.init_all_schemas().await.expect("旧库迁移应成功");
            // 列已添加 + 索引已建
            let conn = db.lock().await;
            let has_col: bool = {
                let mut stmt = conn.prepare("PRAGMA table_info(session_meta)").unwrap();
                let cols = stmt
                    .query_map([], |r| r.get::<_, String>(1))
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap();
                cols.iter().any(|c| c == "parent_session_id")
            };
            assert!(has_col, "旧表应补 parent_session_id 列");
            // 旧数据保留
            let count: i64 = conn
                .query_row("SELECT COUNT(*) FROM session_meta", [], |r| r.get(0))
                .unwrap();
            assert_eq!(count, 1, "迁移不应丢数据");
        }
    }

    /// 新库（无 session_meta 表）：init_all_schemas 直接创建带列的表 + 索引。
    #[tokio::test]
    async fn test_fresh_db_creates_parent_session_id_column() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("fresh.db");
        let db = SqliteDb::open(db_path).unwrap();
        db.init_all_schemas().await.expect("新库初始化应成功");
        let conn = db.lock().await;
        let has_col: bool = {
            let mut stmt = conn.prepare("PRAGMA table_info(session_meta)").unwrap();
            let cols = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            cols.iter().any(|c| c == "parent_session_id")
        };
        assert!(has_col, "新表应含 parent_session_id 列");
    }

    /// 回归：旧库 background_tasks 表无 kind 列（8817eb7 加列时未迁移）时，
    /// init_all_schemas 补列成功，SELECT/INSERT 不再报 no such column。
    #[tokio::test]
    async fn test_migration_adds_kind_to_background_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy-bt.db");
        {
            // 模拟旧库：background_tasks 无 kind 列
            let db = SqliteDb::open(db_path.clone()).unwrap();
            {
                let conn = db.lock().await;
                conn.execute_batch(
                    "CREATE TABLE background_tasks (
                        id                 TEXT PRIMARY KEY,
                        description        TEXT    NOT NULL,
                        status             TEXT    NOT NULL,
                        parent_session_id  TEXT    NOT NULL,
                        result             TEXT,
                        error              TEXT,
                        created_at         INTEGER NOT NULL,
                        completed_at       INTEGER,
                        seq                INTEGER NOT NULL
                    );
                    INSERT INTO background_tasks (id, description, status, parent_session_id, created_at, seq)
                    VALUES ('bt_legacy', '旧任务', 'completed', 's1', 0, 1);",
                )
                .unwrap();
            }
            db.init_all_schemas().await.expect("旧库迁移应成功");
            let conn = db.lock().await;
            // kind 列已补（默认 delegate）
            let kind: String = conn
                .query_row(
                    "SELECT kind FROM background_tasks WHERE id = 'bt_legacy'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(kind, "delegate", "旧行 kind 应回填默认值");
            // 含 kind 的 SELECT 可执行（后台任务持久化加载不再失败）
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM background_tasks WHERE kind IS NOT NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1);
        }
    }

    /// 回归：v5 建 `uq_facts_value` 前存量有重复事实时，旧实现 `CREATE UNIQUE INDEX`
    /// 报 `UNIQUE constraint failed` → 迁移返回 Err → 服务起不来（且无修复工具）。
    /// 现在 v5 先按 (confidence 高, id 小) 去重再建索引。
    #[tokio::test]
    async fn test_migration_v5_dedupes_duplicate_facts_before_unique_index() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy-dup-facts.db");
        let db = SqliteDb::open(db_path).unwrap();
        db.init_all_schemas().await.expect("先建全库");
        {
            let conn = db.lock().await;
            // 回到 v4 状态：删索引 + 抹掉 >=5 的迁移记录，再塞两条同键重复事实。
            conn.execute_batch(
                "DROP INDEX IF EXISTS uq_facts_value;
                 DELETE FROM schema_migrations WHERE version >= 5;
                 INSERT INTO vfs_facts(subject, predicate, object, source_uri, confidence) VALUES
                   ('用户', 'preference', '简洁表格', 'tianyan://memory/facts/a', 0.9),
                   ('用户', 'preference', '简洁表格', 'tianyan://memory/facts/a', 0.4);",
            )
            .unwrap();
        }
        db.init_all_schemas()
            .await
            .expect("v5 应先清重复再建唯一索引（不得因 UNIQUE constraint failed 起不来）");
        let conn = db.lock().await;
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM vfs_facts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "重复事实应收敛为一行");
        let conf: f64 = conn
            .query_row("SELECT confidence FROM vfs_facts", [], |r| r.get(0))
            .unwrap();
        assert!(
            (conf - 0.9).abs() < 1e-6,
            "应保留 confidence 更高的那行，实际 {conf}"
        );
        let idx: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = 'uq_facts_value'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(idx, 1, "去重后 uq_facts_value 必须建成");
    }

    /// 回归（U5）：旧库 background_tasks 表无 working_directory 列时，
    /// init_all_schemas 幂等补列（task_status 归属过滤依赖该列；缺列时
    /// 持久化 SELECT 报 no such column）。
    #[tokio::test]
    async fn test_migration_adds_working_directory_to_background_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("legacy-bt-wd.db");
        {
            // 模拟旧库：background_tasks 有 kind、无 working_directory 列
            let db = SqliteDb::open(db_path.clone()).unwrap();
            {
                let conn = db.lock().await;
                conn.execute_batch(
                    "CREATE TABLE background_tasks (
                        id                 TEXT PRIMARY KEY,
                        kind               TEXT    NOT NULL DEFAULT 'delegate',
                        description        TEXT    NOT NULL,
                        status             TEXT    NOT NULL,
                        parent_session_id  TEXT    NOT NULL,
                        result             TEXT,
                        error              TEXT,
                        created_at         INTEGER NOT NULL,
                        completed_at       INTEGER,
                        seq                INTEGER NOT NULL
                    );
                    INSERT INTO background_tasks (id, kind, description, status, parent_session_id, created_at, seq)
                    VALUES ('bt_legacy', 'delegate', '旧任务', 'completed', 's1', 0, 1);",
                )
                .unwrap();
            }
            db.init_all_schemas().await.expect("旧库迁移应成功");
            let conn = db.lock().await;
            // working_directory 列已补（旧行回填 NULL）
            let wd: Option<String> = conn
                .query_row(
                    "SELECT working_directory FROM background_tasks WHERE id = 'bt_legacy'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(wd.is_none(), "旧行 working_directory 应为 NULL");
            // 含 working_directory 的 SELECT 可执行（持久化加载不再失败）
            let count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM background_tasks WHERE working_directory IS NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1);
        }
    }

    /// 老库上的 `idx_session_messages_msgid` 是**非唯一**的；`CREATE UNIQUE INDEX
    /// IF NOT EXISTS` 会因「索引已存在」短路 → 必须在 `init_all_schemas` 里显式
    /// 比对并重建，否则存量库永远拿不到唯一性（`find_seq` 的 `LIMIT 1` 仍可能
    /// 取到不确定的一条）。
    #[tokio::test]
    async fn test_msgid_index_upgraded_to_unique() {
        let db = SqliteDb::open_in_memory().unwrap();
        {
            let conn = db.lock().await;
            conn.execute_batch(
                "CREATE TABLE session_messages (
                    id            INTEGER PRIMARY KEY AUTOINCREMENT,
                    session_id    TEXT    NOT NULL,
                    seq           INTEGER NOT NULL,
                    message_id    TEXT    NOT NULL,
                    role          TEXT    NOT NULL,
                    text          TEXT    NOT NULL DEFAULT '',
                    tool_text     TEXT    NOT NULL DEFAULT '',
                    tokens        INTEGER NOT NULL DEFAULT 0,
                    ts            INTEGER NOT NULL,
                    content_parts TEXT    NOT NULL DEFAULT '',
                    recorded_at   TEXT    NOT NULL DEFAULT (datetime('now'))
                );
                CREATE INDEX idx_session_messages_msgid
                    ON session_messages(session_id, message_id);",
            )
            .unwrap();
        }
        db.init_all_schemas().await.expect("旧库迁移应成功");
        let conn = db.lock().await;
        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'index' \
                 AND name = 'idx_session_messages_msgid'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            sql.to_ascii_uppercase().contains("UNIQUE"),
            "非唯一索引应被升级为 UNIQUE：{sql}"
        );
    }

    /// 存量重复 `message_id`（跨进程双写 / 同一毫秒内重启的历史脏数据）——
    /// v12 迁移先按 (session_id, message_id) 去重（保留 seq 最小一行），随后
    /// `ensure_msgid_unique_index` 的 UNIQUE 索引就能建成（不再降级）。
    #[tokio::test]
    async fn test_migration_v12_dedupes_message_ids_and_upgrades_index() {
        let db = SqliteDb::open_in_memory().unwrap();
        {
            let conn = db.lock().await;
            conn.execute_batch(
                "CREATE TABLE session_messages (
                    id            INTEGER PRIMARY KEY AUTOINCREMENT,
                    session_id    TEXT    NOT NULL,
                    seq           INTEGER NOT NULL,
                    message_id    TEXT    NOT NULL,
                    role          TEXT    NOT NULL,
                    text          TEXT    NOT NULL DEFAULT '',
                    tool_text     TEXT    NOT NULL DEFAULT '',
                    tokens        INTEGER NOT NULL DEFAULT 0,
                    ts            INTEGER NOT NULL,
                    content_parts TEXT    NOT NULL DEFAULT '',
                    recorded_at   TEXT    NOT NULL DEFAULT (datetime('now'))
                );
                CREATE INDEX idx_session_messages_msgid
                    ON session_messages(session_id, message_id);
                INSERT INTO session_messages (session_id, seq, message_id, role, ts)
                    VALUES ('s1', 0, 'dup', 'user', 1);
                INSERT INTO session_messages (session_id, seq, message_id, role, ts)
                    VALUES ('s1', 1, 'dup', 'user', 2);",
            )
            .unwrap();
        }
        db.init_all_schemas()
            .await
            .expect("存量重复应被 v12 去重后成功初始化");
        let conn = db.lock().await;
        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'index' \
                 AND name = 'idx_session_messages_msgid'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            sql.to_ascii_uppercase().contains("UNIQUE"),
            "去重后索引应升级为 UNIQUE：{sql}"
        );
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM session_messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1, "重复行应只留一行");
        let seq: i64 = conn
            .query_row("SELECT seq FROM session_messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(seq, 0, "保留 seq 最小的一行");
    }

    /// `ensure_msgid_unique_index` 自己的降级分支（直接调用、不经 v12 去重）：
    /// 仍有重复时降级保留普通索引 + 不改数据，不让服务起不来。
    #[tokio::test]
    async fn test_ensure_msgid_unique_index_downgrades_on_duplicates() {
        let db = SqliteDb::open_in_memory().unwrap();
        let conn = db.lock().await;
        conn.execute_batch(
            "CREATE TABLE session_messages (
                id            INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id    TEXT    NOT NULL,
                seq           INTEGER NOT NULL,
                message_id    TEXT    NOT NULL,
                role          TEXT    NOT NULL,
                text          TEXT    NOT NULL DEFAULT '',
                tool_text     TEXT    NOT NULL DEFAULT '',
                tokens        INTEGER NOT NULL DEFAULT 0,
                ts            INTEGER NOT NULL,
                content_parts TEXT    NOT NULL DEFAULT '',
                recorded_at   TEXT    NOT NULL DEFAULT (datetime('now'))
            );
            CREATE INDEX idx_session_messages_msgid
                ON session_messages(session_id, message_id);
            INSERT INTO session_messages (session_id, seq, message_id, role, ts)
                VALUES ('s1', 0, 'dup', 'user', 1);
            INSERT INTO session_messages (session_id, seq, message_id, role, ts)
                VALUES ('s1', 1, 'dup', 'user', 2);",
        )
        .unwrap();
        ensure_msgid_unique_index(&conn).expect("应降级而不是报错");
        let sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'index' \
                 AND name = 'idx_session_messages_msgid'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !sql.to_ascii_uppercase().contains("UNIQUE"),
            "有重复行时应降级为普通索引：{sql}"
        );
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM session_messages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 2, "降级不得触碰存量行");
    }

    /// **1.2.7 实发事故回归**：老库 `session_meta` 没有 `visible_from_seq` 列时，
    /// `init_all_schemas` 必须把它补上。
    ///
    /// 漏了会怎样：`list_meta` 的可见性条件 `sql < COALESCE(visible_from_seq, MAX)`
    /// 直接报 `no such column: sm.visible_from_seq` → 会话列表接口 500 → 前端
    /// 左侧列表一片空白（用户实测 1.2.7 装完必须退回 1.2.6）。
    ///
    /// **为什么单测一直测不出来**：所有测试都在内存库上 `init_schemas` 后使用，
    /// 走的是 `SCHEMA_SQL` 建表（新表自带该列）；唯一会暴露问题的是「已有旧表的
    /// 库跑迁移」这条路径——本测试专门构造它。
    #[tokio::test]
    async fn test_legacy_session_meta_gets_visible_from_seq() {
        let db = SqliteDb::open_in_memory().unwrap();
        {
            let conn = db.lock().await;
            // 模拟 1.2.6 的 session_meta（有 first_request_tokens，没有 visible_from_seq）
            conn.execute_batch(
                "CREATE TABLE session_meta (
                    session_id  TEXT PRIMARY KEY,
                    header_json TEXT NOT NULL DEFAULT '{}',
                    created_at  INTEGER,
                    updated_at  TEXT DEFAULT (datetime('now')),
                    parent_session_id TEXT,
                    first_request_tokens INTEGER
                );
                INSERT INTO session_meta (session_id) VALUES ('s-legacy');",
            )
            .unwrap();
        }
        db.init_all_schemas().await.expect("旧库迁移应成功");

        let conn = db.lock().await;
        let has_col: bool = {
            let mut stmt = conn.prepare("PRAGMA table_info(session_meta)").unwrap();
            let cols = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            cols.iter().any(|c| c == "visible_from_seq")
        };
        assert!(
            has_col,
            "老库必须补上 visible_from_seq 列（漏了会让会话列表 500）"
        );
        // 存量行保留，且新列为 NULL（= 全部可见，语义正确）
        let (n, visible): (i64, Option<i64>) = conn
            .query_row(
                "SELECT COUNT(*), MAX(visible_from_seq) FROM session_meta",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(n, 1, "迁移不得丢数据");
        assert_eq!(visible, None, "存量会话 = 全部可见");
    }

    /// 老库（1.3.2 及更早）`session_meta` 没有 `archived_at` 列时，迁移必须补上
    /// （ADR-061 会话归档）。
    ///
    /// 漏了会怎样：`list_meta` / `set_archived` 的 SQL 直接
    /// `no such column: archived_at` → 会话列表接口整体失败（与 1.2.7 的
    /// `visible_from_seq` 同类事故：单测都在内存库上跑、走 `SCHEMA_SQL` 建表，
    /// 测不出来的恰好是「老库缺列」这条升级路径）。
    #[tokio::test]
    async fn test_legacy_session_meta_gets_archived_at() {
        let db = SqliteDb::open_in_memory().unwrap();
        {
            let conn = db.lock().await;
            // 模拟 1.3.2 的 session_meta：有 visible_from_seq，没有 archived_at
            conn.execute_batch(
                "CREATE TABLE session_meta (
                    session_id  TEXT PRIMARY KEY,
                    header_json TEXT NOT NULL DEFAULT '{}',
                    created_at  INTEGER,
                    updated_at  TEXT DEFAULT (datetime('now')),
                    parent_session_id TEXT,
                    first_request_tokens INTEGER,
                    visible_from_seq INTEGER
                );
                INSERT INTO session_meta (session_id, created_at) VALUES ('s-live', 1700000000000);",
            )
            .unwrap();
        }
        db.init_all_schemas().await.expect("旧库迁移应成功");

        let conn = db.lock().await;
        let has_col: bool = {
            let mut stmt = conn.prepare("PRAGMA table_info(session_meta)").unwrap();
            let cols = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            cols.iter().any(|c| c == "archived_at")
        };
        assert!(has_col, "老库必须补上 archived_at 列");
        let (n, archived): (i64, Option<i64>) = conn
            .query_row(
                "SELECT COUNT(*), MAX(archived_at) FROM session_meta",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(n, 1, "迁移不得丢数据");
        assert_eq!(archived, None, "存量会话 = 未归档");
        // 断言「v2 已被记账」而不是「MAX(version) == 2」：后者会因为新增迁移而失效，
        // 让这条用例的判别力（该迁移真的执行并落账）在无关改动上红掉。
        let recorded: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(
            recorded >= 2,
            "schema_migrations 至少应记到 v2，实际 {recorded}"
        );
        let v2: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE version = 2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v2, 1, "v2 迁移必须落账，否则每次启动都重跑");
    }

    /// 「DDL 已执行、写版本号前进程崩溃」→ 下次启动会重跑同一条 `ALTER TABLE`。
    /// 此时必须**当已应用处理**并补写版本号，而不是让服务起不来。
    #[tokio::test]
    async fn test_migration_rerun_after_crash_is_idempotent() {
        let db = SqliteDb::open_in_memory().unwrap();
        {
            let conn = db.lock().await;
            // 列已存在（上次 ALTER 成功），但台账只记到 v1（写版本号前崩溃）
            conn.execute_batch(
                "CREATE TABLE session_meta (
                    session_id  TEXT PRIMARY KEY,
                    header_json TEXT NOT NULL DEFAULT '{}',
                    archived_at INTEGER
                );
                INSERT INTO session_meta (session_id) VALUES ('s1');",
            )
            .unwrap();
        }
        db.init_all_schemas()
            .await
            .expect("重复 ALTER 应被当作已应用，而非致命错误");

        let conn = db.lock().await;
        let max_version: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(
            max_version >= 2,
            "schema_migrations 至少应记到 v2，实际 {max_version}"
        );
        let recorded_v2: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM schema_migrations WHERE version = 2",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(recorded_v2, 1, "容错后仍要补记版本号，否则每次都重跑");
        let archived: Option<i64> = conn
            .query_row(
                "SELECT archived_at FROM session_meta WHERE session_id='s1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(archived, None);
    }
}
