//! 词表外谓词的候选池（记忆本体 v0 第四批）。
//!
//! 写入侧闸门把词表外的 predicate 拒收（`remember` 的 `invalid_input` / 演化任务跳过）——
//! 以前只是 `warn!` 后丢掉。本模块把它们记进 `fact_predicate_candidates`
//! （`attempts` 计数 + 最近样例）：每日演化任务在【知识状态】里读候选池 top-N，
//! 审阅后归到现有 16 个关系之一（或提案新关系）。
//!
//! 幂等 upsert：同 predicate 只一条，`attempts += 1`、`last_seen` 刷新、
//! `sample` 取最近一次非空样例。

use std::sync::Arc;

use crate::common::error::{Result, TianyanError};
use crate::db::Database;

/// 候选池里的一条「词表外谓词」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PredicateCandidate {
    /// 谓语词面（词表外，原样）。
    pub predicate: String,
    /// 被尝试写入的次数。
    pub attempts: i64,
    /// 最近一次样例（`subject｜object` 截断）。
    pub sample: Option<String>,
}

/// 记录一次「词表外谓词」写入尝试（best-effort：调用方通常 `let _ =` 或 warn）。
pub async fn record_predicate_candidate(
    db: &Arc<Database>,
    predicate: &str,
    sample: Option<&str>,
) -> Result<()> {
    let p = predicate.trim();
    if p.is_empty() {
        return Ok(());
    }
    let conn = db.lock().await;
    conn.execute(
        "INSERT INTO fact_predicate_candidates (predicate, attempts, sample)
         VALUES (?1, 1, ?2)
         ON CONFLICT(predicate) DO UPDATE SET
            attempts  = attempts + 1,
            last_seen = datetime('now'),
            sample    = COALESCE(excluded.sample, sample)",
        (p, sample),
    )
    .map_err(|e| TianyanError::Custom(format!("memory: 记录谓词候选失败：{e}")))?;
    Ok(())
}

/// 候选池 top-N（按 `attempts` 降序，再按 predicate 字典序）。
pub async fn list_predicate_candidates(
    db: &Arc<Database>,
    limit: usize,
) -> Result<Vec<PredicateCandidate>> {
    let lim = limit.clamp(1, 100) as i64;
    let conn = db.lock().await;
    let mut stmt = conn
        .prepare(
            "SELECT predicate, attempts, sample FROM fact_predicate_candidates
              ORDER BY attempts DESC, predicate ASC LIMIT ?1",
        )
        .map_err(|e| TianyanError::Custom(format!("memory: 谓词候选查询准备失败：{e}")))?;
    let rows = stmt
        .query_map([lim], |r| {
            Ok(PredicateCandidate {
                predicate: r.get(0)?,
                attempts: r.get(1)?,
                sample: r.get(2)?,
            })
        })
        .map_err(|e| TianyanError::Custom(format!("memory: 谓词候选查询失败：{e}")))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| TianyanError::Custom(format!("memory: 谓词候选读取失败：{e}")))
}

/// 清掉一条候选（已归并 / 已否决）。
pub async fn clear_predicate_candidate(db: &Arc<Database>, predicate: &str) -> Result<usize> {
    let conn = db.lock().await;
    conn.execute(
        "DELETE FROM fact_predicate_candidates WHERE predicate = ?1",
        (predicate,),
    )
    .map_err(|e| TianyanError::Custom(format!("memory: 清理谓词候选失败：{e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn db() -> Arc<Database> {
        let db = Database::open_in_memory().expect("内存库");
        db.init_schemas().await.expect("schema");
        db
    }

    #[tokio::test]
    async fn test_record_upserts_attempts_and_sample() {
        let db = db().await;
        record_predicate_candidate(&db, "瞎写的词", Some("用户｜甲"))
            .await
            .unwrap();
        record_predicate_candidate(&db, "瞎写的词", None)
            .await
            .unwrap();

        let list = list_predicate_candidates(&db, 10).await.unwrap();
        assert_eq!(list.len(), 1, "{list:?}");
        assert_eq!(list[0].predicate, "瞎写的词");
        assert_eq!(list[0].attempts, 2, "同 predicate 累加 attempts");
        assert_eq!(
            list[0].sample.as_deref(),
            Some("用户｜甲"),
            "空样例不覆盖旧样例"
        );
    }

    #[tokio::test]
    async fn test_record_ignores_empty_predicate() {
        let db = db().await;
        record_predicate_candidate(&db, "  ", Some("x"))
            .await
            .unwrap();
        assert!(list_predicate_candidates(&db, 10).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn test_list_orders_by_attempts_and_clear() {
        let db = db().await;
        record_predicate_candidate(&db, "a", None).await.unwrap();
        record_predicate_candidate(&db, "b", None).await.unwrap();
        record_predicate_candidate(&db, "b", None).await.unwrap();
        record_predicate_candidate(&db, "c", None).await.unwrap();

        let list = list_predicate_candidates(&db, 10).await.unwrap();
        assert_eq!(
            list.iter()
                .map(|c| c.predicate.as_str())
                .collect::<Vec<_>>(),
            vec!["b", "a", "c"],
            "按 attempts 降序、再按字典序"
        );

        assert_eq!(clear_predicate_candidate(&db, "b").await.unwrap(), 1);
        let after = list_predicate_candidates(&db, 10).await.unwrap();
        assert_eq!(after.len(), 2);
        assert!(after.iter().all(|c| c.predicate != "b"));
    }
}
