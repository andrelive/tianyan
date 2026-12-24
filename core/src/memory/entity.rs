//! 实体 id 与事实主语（记忆本体 v0 第七批）。
//!
//! `vfs_facts.subject` 必须是**实体 id**（`vfs_entities.id`）——不再是自由文本。
//! 归一化规则是「压空白 + 小写」（[`normalize_entity_id`]），与 storage-sqlite 的
//! `replace_entities` 同源（现在只有这一份实现，插件引用这里）。
//!
//! - **写入侧**：`FactsRepo::put` 在同一个事务里先把 subject 归一、确保实体存在
//!   （`INSERT ... ON CONFLICT DO NOTHING`——不覆盖已有实体的 kind / name / aliases）；
//! - **存量**：[`normalize_fact_subjects`] 幂等单事务——把 `subject` 改写成归一后的
//!   id、建缺失的实体；归并后撞 `uq_facts_value` 的按 `(confidence 高, id 小)` 收敛。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::common::error::{Result, TianyanError};
use crate::db::Database;

/// 实体 id 归一化：压空白 + 小写（同一实体的不同写法落到同一个 id）。
pub fn normalize_entity_id(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// 在给定连接上确保实体存在并返回归一后的实体 id。
///
/// `INSERT ... ON CONFLICT DO NOTHING`——**不覆盖**已有实体的 kind / name / aliases
/// （摘要任务抽到的类型标注比这里默认的 `other` 更准）。`conn` 可以是 `&Connection`
/// 或事务（`Transaction` 解引用给它）——边界由调用方决定。
///
/// 名字归一后为空（纯空白）→ 返回空串（不写实体）；调用方据空串决定拒收还是跳过。
pub fn ensure_entity_on(conn: &rusqlite::Connection, name: &str) -> rusqlite::Result<String> {
    let id = normalize_entity_id(name);
    if id.is_empty() {
        return Ok(id);
    }
    conn.execute(
        "INSERT INTO vfs_entities(id, kind, name, aliases, updated_at)
         VALUES(?1, 'other', ?2, '[]', datetime('now'))
         ON CONFLICT(id) DO NOTHING",
        rusqlite::params![&id, name.trim()],
    )?;
    Ok(id)
}

/// 一次 [`normalize_fact_subjects`] 的结果统计。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SubjectNormalizeOutcome {
    /// 扫到的 `vfs_facts` 行数。
    pub total: usize,
    /// `subject` 被改写的行数（归一后与原文不同）。
    pub rewritten: usize,
    /// 归并后撞唯一索引而删除的行数。
    pub deleted: usize,
    /// 本次新建的实体数。
    pub entities_created: usize,
}

impl SubjectNormalizeOutcome {
    /// 是否有实际改动（false = 全库已合规，空操作返回）。
    pub fn changed(&self) -> bool {
        self.rewritten > 0 || self.deleted > 0 || self.entities_created > 0
    }
}

/// 把 `vfs_facts.subject` 归一到实体 id（幂等，单事务）。
///
/// 1. 每行 `subject` → [`normalize_entity_id`]（压空白 + 小写）；
/// 2. 归并后同 `(subject, predicate, object, source_uri)` 撞 `uq_facts_value` 的组：
///    保留 `(confidence 高, id 小)` 一行，其余删除；
/// 3. 其余改写的行 `UPDATE subject`；
/// 4. 对每个 distinct 归一 subject 确保实体存在（新建的计入 `entities_created`）。
pub async fn normalize_fact_subjects(db: &Arc<Database>) -> Result<SubjectNormalizeOutcome> {
    let mut conn = db.lock().await;
    let rows: Vec<(i64, String, String, String, String, f64)> = {
        let mut stmt = conn
            .prepare(
                "SELECT id, subject, predicate, object, source_uri, confidence
                   FROM vfs_facts ORDER BY id",
            )
            .map_err(|e| TianyanError::Custom(format!("memory: 主语归并查询准备失败：{e}")))?;
        let it = stmt
            .query_map([], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })
            .map_err(|e| TianyanError::Custom(format!("memory: 主语归并查询失败：{e}")))?;
        it.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| TianyanError::Custom(format!("memory: 主语归并读行失败：{e}")))?
    };

    let total = rows.len();
    let norm: Vec<String> = rows.iter().map(|r| normalize_entity_id(&r.1)).collect();

    // ① 归并后撞唯一索引的组：按 (confidence 高, id 小) 保留一行
    let mut groups: HashMap<(String, String, String, String), Vec<usize>> = HashMap::new();
    for (i, r) in rows.iter().enumerate() {
        let key = (norm[i].clone(), r.2.clone(), r.3.clone(), r.4.clone());
        groups.entry(key).or_default().push(i);
    }
    let mut dup_ids: Vec<i64> = Vec::new();
    for idxs in groups.values() {
        if idxs.len() < 2 {
            continue;
        }
        let mut v = idxs.clone();
        v.sort_by(|&a, &b| {
            rows[b]
                .5
                .partial_cmp(&rows[a].5)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(rows[a].0.cmp(&rows[b].0))
        });
        for &i in &v[1..] {
            dup_ids.push(rows[i].0);
        }
    }
    let dup_set: HashSet<i64> = dup_ids.iter().copied().collect();

    // ② 需要改写的行（未被删 + 归一后与原文不同）
    let updates: Vec<(i64, &str)> = rows
        .iter()
        .enumerate()
        .filter(|(i, r)| !dup_set.contains(&r.0) && !norm[*i].is_empty() && norm[*i] != r.1)
        .map(|(i, r)| (r.0, norm[i].as_str()))
        .collect();

    // 需要新建的实体：先一次 SELECT 读出已有实体 id，只对缺失的插。
    //
    // 旧实现无条件开写事务、并对每个 distinct subject 执行一次
    // `INSERT ... ON CONFLICT DO NOTHING`——0 行插入也照样写完一个事务（启动期 +
    // 每日演化各来一次，真库 1,859+ distinct subject）。审查：幂等快路径。
    let mut missing: Vec<(String, String)> = Vec::new();
    {
        let mut stmt = conn
            .prepare("SELECT id FROM vfs_entities")
            .map_err(|e| TianyanError::Custom(format!("memory: 实体清单查询准备失败：{e}")))?;
        let it = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| TianyanError::Custom(format!("memory: 实体清单查询失败：{e}")))?;
        let existing: HashSet<String> = it
            .collect::<rusqlite::Result<HashSet<_>>>()
            .map_err(|e| TianyanError::Custom(format!("memory: 实体清单读行失败：{e}")))?;
        let mut seen: HashSet<&str> = HashSet::new();
        for (i, r) in rows.iter().enumerate() {
            if dup_set.contains(&r.0) {
                continue;
            }
            let s = norm[i].as_str();
            if s.is_empty() || !seen.insert(s) {
                continue;
            }
            if !existing.contains(s) {
                missing.push((s.to_string(), r.1.trim().to_string()));
            }
        }
    }

    // 幂等快路径：全库已合规（无重复行 / 无待改写 / 无缺实体）→ 不开写事务，直接返回。
    if dup_ids.is_empty() && updates.is_empty() && missing.is_empty() {
        return Ok(SubjectNormalizeOutcome {
            total,
            rewritten: 0,
            deleted: 0,
            entities_created: 0,
        });
    }

    let tx = conn
        .transaction()
        .map_err(|e| TianyanError::Custom(format!("memory: 主语归并事务开启失败：{e}")))?;
    for id in &dup_ids {
        tx.execute("DELETE FROM vfs_facts WHERE id = ?1", (*id,))
            .map_err(|e| TianyanError::Custom(format!("memory: 删主语归并重复行失败：{e}")))?;
    }
    for (id, ns) in &updates {
        tx.execute(
            "UPDATE vfs_facts SET subject = ?1, updated_at = datetime('now') WHERE id = ?2",
            (*ns, *id),
        )
        .map_err(|e| TianyanError::Custom(format!("memory: 改写 subject 失败：{e}")))?;
    }

    // 确保实体存在（只插缺失的；新建的才计入 `entities_created`）
    let mut entities_created = 0usize;
    for (s, name) in &missing {
        let inserted = tx
            .execute(
                "INSERT INTO vfs_entities(id, kind, name, aliases, updated_at)
                 VALUES(?1, 'other', ?2, '[]', datetime('now'))
                 ON CONFLICT(id) DO NOTHING",
                rusqlite::params![s, name],
            )
            .map_err(|e| TianyanError::Custom(format!("memory: 主语归并建实体失败：{e}")))?;
        entities_created += inserted;
    }

    tx.commit()
        .map_err(|e| TianyanError::Custom(format!("memory: 主语归并提交失败：{e}")))?;

    Ok(SubjectNormalizeOutcome {
        total,
        rewritten: updates.len(),
        deleted: dup_ids.len(),
        entities_created,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn db() -> Arc<Database> {
        let db = Database::open_in_memory().expect("内存库");
        db.init_schemas().await.expect("schema");
        db
    }

    async fn facts(db: &Arc<Database>) -> Vec<(String, String, String, String, f64)> {
        let conn = db.lock().await;
        let mut stmt = conn
            .prepare("SELECT subject, predicate, object, source_uri, confidence FROM vfs_facts ORDER BY id")
            .unwrap();
        let it = stmt
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap();
        it.map(|x| x.unwrap()).collect()
    }

    async fn entity_count(db: &Arc<Database>) -> i64 {
        let conn = db.lock().await;
        conn.query_row("SELECT COUNT(*) FROM vfs_entities", [], |r| r.get(0))
            .unwrap()
    }

    async fn insert(db: &Arc<Database>, subject: &str, object: &str, confidence: f64) {
        let conn = db.lock().await;
        conn.execute(
            "INSERT INTO vfs_facts (subject, predicate, object, source_uri, confidence, state)
             VALUES (?1, 'constraint', ?2, 'tianyan://m/a', ?3, 'active')",
            rusqlite::params![subject, object, confidence],
        )
        .unwrap();
    }

    #[test]
    fn test_normalize_entity_id() {
        assert_eq!(normalize_entity_id("  Godot   4.7 "), "godot 4.7");
        assert_eq!(normalize_entity_id("用户"), "用户");
        assert_eq!(normalize_entity_id("  "), "");
    }

    #[tokio::test]
    async fn test_ensure_entity_creates_and_does_not_overwrite() {
        let db = db().await;
        {
            let conn = db.lock().await;
            let id = ensure_entity_on(&conn, "Godot 4.7").unwrap();
            assert_eq!(id, "godot 4.7");
            let id2 = ensure_entity_on(&conn, "godot 4.7").unwrap();
            assert_eq!(id2, "godot 4.7", "已存在 → 同 id");
            // 已有实体的 kind/name 不被覆盖
            conn.execute(
                "UPDATE vfs_entities SET kind='project', name='Godot 4.7' WHERE id='godot 4.7'",
                [],
            )
            .unwrap();
            ensure_entity_on(&conn, "GODOT 4.7").unwrap();
            let (kind, name): (String, String) = conn
                .query_row(
                    "SELECT kind, name FROM vfs_entities WHERE id='godot 4.7'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(kind, "project", "不覆盖已有 kind");
            assert_eq!(name, "Godot 4.7", "不覆盖已有 name");
        }
        assert_eq!(entity_count(&db).await, 1);
    }

    /// 存量：subject 归一（大小写/空白）+ 新建缺失实体；幂等。
    #[tokio::test]
    async fn test_normalize_fact_subjects_rewrites_and_creates_entities() {
        let db = db().await;
        insert(&db, "Godot 4.7", "甲", 0.6).await;
        insert(&db, "用户", "乙", 0.6).await;

        let out = normalize_fact_subjects(&db).await.unwrap();
        assert_eq!(out.total, 2);
        assert_eq!(out.rewritten, 1, "只改写 Godot 4.7 那行：{out:?}");
        assert_eq!(out.entities_created, 2, "godot 4.7 + 用户 都建实体");

        let f = facts(&db).await;
        assert!(f.iter().any(|x| x.0 == "godot 4.7"), "{f:?}");
        assert!(entity_count(&db).await == 2);

        let again = normalize_fact_subjects(&db).await.unwrap();
        assert!(!again.changed(), "第二次必须空操作：{again:?}");
        assert_eq!(again.rewritten, 0);
        assert_eq!(again.entities_created, 0);
    }

    /// 归并后撞唯一索引：保留 confidence 高的一行、删另一行。
    #[tokio::test]
    async fn test_normalize_fact_subjects_dedups_after_merge() {
        let db = db().await;
        // 归一后同 (subject, predicate, object, source_uri) → 撞 uq_facts_value
        insert(&db, "Godot 4.7", "甲", 0.6).await;
        insert(&db, "godot 4.7", "甲", 0.9).await;

        let out = normalize_fact_subjects(&db).await.unwrap();
        assert_eq!(out.deleted, 1, "{out:?}");
        let f = facts(&db).await;
        assert_eq!(f.len(), 1, "{f:?}");
        assert_eq!(f[0].0, "godot 4.7");
        assert!((f[0].4 - 0.9).abs() < 1e-6, "保留置信度高的：{f:?}");
    }
}
