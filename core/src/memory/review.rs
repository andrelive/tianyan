//! 上期变更回看（ADR-063 §2.1 的第 ⑤ 环）。
//!
//! 闭环的「闭」字在这里：**上一周期改了哪些条目、这一周期它们有没有被用**，必须回到
//! 下一周期的输入里。此前这条完全没有——28 份演化报告写完之后没人读，`read_watermark`
//! 只取一行摘要，于是每期都在对着「库的当前快照」重新猜。
//!
//! ## 判据用时间戳，不新增状态
//!
//! 「上期变更了什么」由 `vfs_entries.updated_at` 的时间窗给出：写入内容会刷新
//! `updated_at`（`set_attributes` 刻意不碰它），水位线又有上期运行时间。因此不需要
//! 另存一份「变更清单」——少一个存储点，就少一处不一致。
//!
//! 「这一期有没有被用」由 `last_accessed > updated_at` 判定：只有真正进了上下文的
//! 条目才会被 `touch_access` 记账（ADR-062 §2.5）。

use std::sync::Arc;

use chrono::{DateTime, Utc};

use crate::common::error::TianyanError;
use crate::db::Database;

/// 单条上期变更的回看结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedEntry {
    /// 条目 uri。
    pub uri: String,
    /// 最后改写时间（时间窗的判据）。
    pub updated_at: String,
    /// 改写之后是否被使用过（进了上下文才计数）。
    pub accessed_since_change: bool,
    /// 累计使用次数（全期，不限于本周期）。
    pub access_count: u64,
    /// 该条目当前是否还挂着活跃事实（`false` = 结构上孤立，`I2` 不成立）。
    pub has_active_fact: bool,
}

/// 上期变更回看的查询器。
#[derive(Clone)]
pub struct MemoryReview {
    db: Arc<Database>,
}

impl MemoryReview {
    /// 创建查询器（共享 `Database` 单连接）。
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    /// 查出自 `since`（上期运行时间，RFC3339 或 `YYYY-MM-DD HH:MM:SS`）之后被改写的条目。
    ///
    /// - 排除运维子域（演化报告、任务状态、归档、历史快照）：它们每期都会被写，
    ///   算进「上期变更」纯属噪声；
    /// - 按 `updated_at` 降序、限 `limit` 条：材料是给人读的，不是全量导出。
    pub async fn changed_since(
        &self,
        since: &str,
        limit: usize,
    ) -> Result<Vec<ChangedEntry>, TianyanError> {
        let since = normalize_ts(since);
        let conn = self.db.lock().await;
        let mut stmt = conn
            .prepare(
                "SELECT e.uri, e.updated_at, e.access_count, e.last_accessed,
                        EXISTS(SELECT 1 FROM vfs_facts f
                                WHERE f.source_uri = e.uri AND f.state = 'active') AS has_fact
                   FROM vfs_entries e
                  WHERE e.is_directory = 0
                    AND e.updated_at >= ?1
                    AND e.uri NOT LIKE '%/archive/%'
                    AND e.uri NOT LIKE '%/_archive/%'
                    AND e.uri NOT LIKE '%/_history/%'
                    AND e.uri NOT LIKE 'tianyan://memory/events/evolution_reports/%'
                    AND e.uri NOT LIKE 'tianyan://memory/events/task_states/%'
                  ORDER BY e.updated_at DESC
                  LIMIT ?2",
            )
            .map_err(|e| TianyanError::Custom(format!("review: 回看查询准备失败：{e}")))?;
        let rows = stmt
            .query_map(rusqlite::params![since, limit as i64], |r| {
                let updated_at: String = r.get(1)?;
                let access_count: i64 = r.get(2)?;
                let last_accessed: Option<String> = r.get(3)?;
                let has_active_fact: i64 = r.get(4)?;
                let accessed_since_change = last_accessed
                    .as_deref()
                    .map(|la| normalize_ts(la) >= updated_at)
                    .unwrap_or(false);
                Ok(ChangedEntry {
                    uri: r.get(0)?,
                    updated_at,
                    accessed_since_change,
                    access_count: access_count.max(0) as u64,
                    has_active_fact: has_active_fact != 0,
                })
            })
            .map_err(|e| TianyanError::Custom(format!("review: 回看查询失败：{e}")))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| TianyanError::Custom(format!("review: 回看读取失败：{e}")))
    }

    /// 把回看结果渲染成材料段（进综述输入）。
    ///
    /// 空结果也给一行说明：模型需要知道「上期没改任何东西」，而不是以为这段缺失。
    pub async fn render_section(&self, since: &str, limit: usize) -> Result<String, TianyanError> {
        let entries = self.changed_since(since, limit).await?;
        if entries.is_empty() {
            return Ok(format!(
                "（{since} 之后没有被改写的条目；上期没有产出变更）"
            ));
        }
        let unused = entries.iter().filter(|e| !e.accessed_since_change).count();
        let orphan = entries.iter().filter(|e| !e.has_active_fact).count();
        let mut out = format!(
            "共 {} 条（零命中 {} 条 / 无活跃事实 {} 条）\n",
            entries.len(),
            unused,
            orphan
        );
        for entry in entries {
            let state = if entry.accessed_since_change {
                format!("本期已用（累计 {} 次）", entry.access_count)
            } else {
                format!("本期**零命中**（累计 {} 次）", entry.access_count)
            };
            let fact = if entry.has_active_fact {
                ""
            } else {
                "，无活跃事实"
            };
            out.push_str(&format!("- {}：{}{fact}\n", entry.uri, state));
        }
        Ok(out)
    }
}

/// 把 RFC3339 归一成 `YYYY-MM-DD HH:MM:SS`，与 `vfs_entries` 的存法对齐。
///
/// 两种格式混用会让 SQL 的字符串比较失效（`2026-12-08T10:00:00+08:00` 与
/// `2026-12-08 02:00:00` 逐字节比大小等于乱序）。
fn normalize_ts(raw: &str) -> String {
    let raw = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return dt
            .with_timezone(&Utc)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
    }
    // 已是目标格式：截到秒，去掉可能的毫秒尾巴
    let head: String = raw.chars().take(19).collect();
    head
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    async fn review_and_db() -> (MemoryReview, Arc<Database>) {
        let db = Database::open_in_memory().expect("内存库");
        db.init_schemas().await.expect("schema");
        (MemoryReview::new(db.clone()), db)
    }

    /// 插入一条条目（可控 updated_at 与最后访问时间）。
    async fn insert(
        db: &Arc<Database>,
        uri: &str,
        updated_secs_ago: i64,
        last_accessed_secs_ago: Option<i64>,
        access_count: i64,
    ) {
        let conn = db.lock().await;
        let updated = (Utc::now() - Duration::seconds(updated_secs_ago))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        let last = last_accessed_secs_ago.map(|s| {
            (Utc::now() - Duration::seconds(s))
                .format("%Y-%m-%d %H:%M:%S")
                .to_string()
        });
        conn.execute(
            "INSERT INTO vfs_entries (uri, is_directory, abstract_content, updated_at, access_count, last_accessed)
             VALUES (?1, 0, 'x', ?2, ?3, ?4)",
            rusqlite::params![uri, updated, access_count, last],
        )
        .unwrap();
    }

    /// 上期之后被改写的条目进列表；更早的不进。
    #[tokio::test]
    async fn test_changed_since_filters_by_time_window() {
        let (review, db) = review_and_db().await;
        insert(&db, "tianyan://memory/facts/new", 60, None, 0).await;
        insert(&db, "tianyan://memory/facts/old", 7200, None, 0).await;
        let since = (Utc::now() - Duration::hours(1)).to_rfc3339();
        let entries = review.changed_since(&since, 20).await.unwrap();
        let uris: Vec<_> = entries.iter().map(|e| e.uri.as_str()).collect();
        assert!(uris.contains(&"tianyan://memory/facts/new"), "{uris:?}");
        assert!(!uris.contains(&"tianyan://memory/facts/old"), "{uris:?}");
    }

    /// 改写之后没被访问 = 零命中；访问时间早于改写也按零命中算。
    #[tokio::test]
    async fn test_zero_hit_detection() {
        let (review, db) = review_and_db().await;
        insert(&db, "tianyan://memory/facts/used", 600, Some(60), 3).await;
        insert(&db, "tianyan://memory/facts/fresh", 60, None, 0).await;
        insert(&db, "tianyan://memory/facts/stale-access", 60, Some(900), 2).await;

        let since = (Utc::now() - Duration::hours(1)).to_rfc3339();
        let entries = review.changed_since(&since, 20).await.unwrap();
        let by_uri = |u: &str| entries.iter().find(|e| e.uri == u).expect("条目应在列表中");
        assert!(by_uri("tianyan://memory/facts/used").accessed_since_change);
        assert!(!by_uri("tianyan://memory/facts/fresh").accessed_since_change);
        assert!(
            !by_uri("tianyan://memory/facts/stale-access").accessed_since_change,
            "访问时间早于改写时间，说明改写之后没人用过"
        );
    }

    /// 运维子域（演化报告 / 任务状态）每期都被写，不得算进「上期变更」。
    #[tokio::test]
    async fn test_operational_paths_excluded() {
        let (review, db) = review_and_db().await;
        insert(
            &db,
            "tianyan://memory/events/evolution_reports/20261208-010101.md",
            60,
            None,
            0,
        )
        .await;
        insert(
            &db,
            "tianyan://memory/events/task_states/evolution.md",
            60,
            None,
            0,
        )
        .await;
        let since = (Utc::now() - Duration::hours(1)).to_rfc3339();
        let entries = review.changed_since(&since, 20).await.unwrap();
        assert!(entries.is_empty(), "运维子域不得进入回看：{entries:?}");
    }

    /// 渲染段：空结果也要给说明，且零命中 / 无活跃事实的计数可读。
    #[tokio::test]
    async fn test_render_section_reports_counts() {
        let (review, db) = review_and_db().await;
        insert(&db, "tianyan://memory/facts/fresh", 60, None, 0).await;
        let since = (Utc::now() - Duration::hours(1)).to_rfc3339();
        let text = review.render_section(&since, 20).await.unwrap();
        assert!(text.contains("共 1 条"), "{text}");
        assert!(text.contains("零命中 1 条"), "{text}");
        assert!(text.contains("无活跃事实 1 条"), "{text}");

        let empty = review
            .render_section(&(Utc::now()).to_rfc3339(), 20)
            .await
            .unwrap();
        assert!(empty.contains("上期没有产出变更"), "{empty}");
    }
}
