//! 结构层事实仓储（ADR-059 派生索引 + ADR-062 取代状态机）。
//!
//! 事实（`vfs_facts`）是**派生索引**：它可以由条目正文重建，所以本仓储直接读写
//! 共享的 [`Database`] 单连接，不经 VFS 内容写入路径（ADR-020 的"业务域 Repository"
//! 形态）。条目的**正文**仍只能经 VFS 写，那是另一条路。
//!
//! 本仓储唯一承担的不变量是「同主题单活值」（ADR-062 I1）。它不能靠数据库唯一索引
//! 强制：存量库实测已有 50 组同 `(subject, predicate)` 多值，建唯一索引会让服务起不来。
//! 因此约束落在 [`FactsRepo::put`] 这一条代码路径上，并由验收 SQL 复核。

use std::sync::Arc;

use rusqlite::{params, OptionalExtension};

use crate::common::error::TianyanError;
use crate::db::Database;

/// 置信度比较的容差。
///
/// 浮点相等判定没有精确意义：`0.6` 与 `0.6000000000000001` 是同一个来源分级的两次
/// 写入，若按严格不等处理会判成"平票冲突"，把一次正常刷新变成一条待裁决冲突。
const CONFIDENCE_EPSILON: f32 = 1e-6;

/// 事实的生命周期状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactState {
    /// 当前成立，参与检索与判断。
    Active,
    /// 已被更高置信的值取代（留档，不进上下文）。
    Superseded,
    /// 两个来源同级且说法不同：等演化综述裁决。
    Conflict,
}

impl FactState {
    /// 落库用的字符串（与迁移里的默认值一致）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Superseded => "superseded",
            Self::Conflict => "conflict",
        }
    }

    /// 从库里的字符串还原；未知值按 `Active` 处理（前向兼容：新增状态的老库行为不变）。
    fn from_db(value: &str) -> Self {
        match value {
            "superseded" => Self::Superseded,
            "conflict" => Self::Conflict,
            _ => Self::Active,
        }
    }
}

/// 一条事实。
#[derive(Debug, Clone, PartialEq)]
pub struct Fact {
    /// 行 id（`superseded_by` 指向它）。
    pub id: i64,
    /// 主体（能解析到 `vfs_entities` 的实体名）。
    pub subject: String,
    /// 谓词（关系名）。
    pub predicate: String,
    /// 客体（值）。
    pub object: String,
    /// 证据：哪条 VFS 条目（或会话）说的这件事。
    pub source_uri: String,
    /// 置信度：用户口述 1.0 / 演化推断 0.6 / 模型自述 0.4。
    pub confidence: f32,
    /// 生命周期状态。
    pub state: FactState,
    /// 取代它的那条事实（仅 `Superseded` 有值）。
    pub superseded_by: Option<i64>,
    /// 何时起成立（记忆本体 v0 第八批）。
    ///
    /// 写入时置 `datetime('now')`（默认 = 写入时刻）；存量行按 `updated_at` 回填
    /// （迁移 11）。`None` = 未回填 / 未知。
    pub valid_from: Option<String>,
}

/// [`FactsRepo::put`] 的落库结果。
///
/// 调用方据此决定要不要在回复里说明「已更新记忆 X」：只有 [`Self::Superseded`] 与
/// [`Self::Conflict`] 改变了既有结论，值得告知；`Refreshed` 只是又见到一次同样的说法。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutOutcome {
    /// 该主题首次出现，插入为活值。
    Inserted,
    /// 同值已存在：只刷新置信度与时间。
    Refreshed,
    /// 更高置信的新值取代旧活值（旧值转 `superseded`）。
    Superseded {
        /// 被取代的旧活值条数（存量多活值的清账也会计入）。
        replaced: usize,
    },
    /// 与现存活值平票但说法不同：记为 `conflict`，等演化裁决。
    Conflict,
    /// 置信度低于现存活值：记为 `superseded`，留档但不进上下文。
    Outranked,
}

/// 结构层事实仓储。
#[derive(Clone)]
pub struct FactsRepo {
    db: Arc<Database>,
}

impl FactsRepo {
    /// 创建仓储（共享 `Database` 单连接）。
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    /// 写入一条事实，并维护「同主题单活值」。
    ///
    /// 四种走向见 [`PutOutcome`]。整个过程在一个事务里完成：半途失败会让「旧值已
    /// supersede、新值没插进去」这种状态落库，那比直接失败糟糕得多。
    pub async fn put(
        &self,
        subject: &str,
        predicate: &str,
        object: &str,
        confidence: f32,
        source_uri: &str,
    ) -> Result<PutOutcome, TianyanError> {
        let confidence = confidence.clamp(0.0, 1.0);
        let mut guard = self.db.lock().await;
        let tx = guard
            .transaction()
            .map_err(|e| TianyanError::Custom(format!("db: 事实写入事务开启失败：{e}")))?;

        // 记忆本体 v0 第七批：subject 必须是实体 id（压空白 + 小写）——
        // 归一 + 确保实体存在（同一事务；不覆盖已有实体的 kind / name / aliases）。
        let subject = crate::memory::ensure_entity_on(&tx, subject)
            .map_err(|e| TianyanError::Custom(format!("db: 实体写入失败：{e}")))?;
        if subject.is_empty() {
            return Err(TianyanError::invalid_input("db: 事实 subject 不能为空"));
        }
        let subject = subject.as_str();

        // ① 同值已存在（同 subject/predicate/object/source_uri 由唯一索引保证至多一行）：
        //    只刷新置信度，不动状态——它若已被取代，再见到一次旧说法不该让它复活。
        let same: Option<(i64, f64)> = tx
            .query_row(
                "SELECT id, confidence FROM vfs_facts
                  WHERE subject=?1 AND predicate=?2 AND object=?3 AND source_uri=?4",
                params![subject, predicate, object, source_uri],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| TianyanError::Custom(format!("db: 事实查重失败：{e}")))?;
        if let Some((id, old_conf)) = same {
            let merged = f64::from(confidence).max(old_conf);
            tx.execute(
                "UPDATE vfs_facts SET confidence=?1, updated_at=datetime('now') WHERE id=?2",
                params![merged, id],
            )
            .map_err(|e| TianyanError::Custom(format!("db: 事实置信度刷新失败：{e}")))?;
            tx.commit()
                .map_err(|e| TianyanError::Custom(format!("db: 事实写入提交失败：{e}")))?;
            return Ok(PutOutcome::Refreshed);
        }

        // ①.5 基数分叉（记忆本体 v0）：多值关系不做「同主题单活值」——
        //     同一 (subject, 关系) 允许多条活值（如「用户｜constraint」的 18 条约束）。
        //     同 object 的活值已存在 → 刷新置信度；否则直接落 active。
        //     词表外的谓词（存量 / 测试）按旧的单值语义处理（`unwrap_or(true)`）。
        let single_valued = crate::memory::resolve_relation(predicate)
            .map(|d| d.single)
            .unwrap_or(true);
        if !single_valued {
            let same_object: Option<(i64, f64)> = tx
                .query_row(
                    "SELECT id, confidence FROM vfs_facts
                      WHERE subject=?1 AND predicate=?2 AND object=?3 AND state='active'",
                    params![subject, predicate, object],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(|e| TianyanError::Custom(format!("db: 多值事实查重失败：{e}")))?;
            if let Some((id, old_conf)) = same_object {
                let merged = f64::from(confidence).max(old_conf);
                tx.execute(
                    "UPDATE vfs_facts SET confidence=?1, updated_at=datetime('now') WHERE id=?2",
                    params![merged, id],
                )
                .map_err(|e| TianyanError::Custom(format!("db: 多值事实置信度刷新失败：{e}")))?;
                tx.commit()
                    .map_err(|e| TianyanError::Custom(format!("db: 事实写入提交失败：{e}")))?;
                return Ok(PutOutcome::Refreshed);
            }
            tx.execute(
                "INSERT INTO vfs_facts (subject, predicate, object, source_uri, confidence, state, valid_from)
                 VALUES (?1,?2,?3,?4,?5,'active',datetime('now'))",
                params![subject, predicate, object, source_uri, confidence],
            )
            .map_err(|e| TianyanError::Custom(format!("db: 多值事实插入失败：{e}")))?;
            tx.commit()
                .map_err(|e| TianyanError::Custom(format!("db: 事实写入提交失败：{e}")))?;
            return Ok(PutOutcome::Inserted);
        }

        // ② 现存活值（理论上至多一条；存量的多活值会在这里被一次清账）。
        let live: Vec<(i64, f64)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id, confidence FROM vfs_facts
                      WHERE subject=?1 AND predicate=?2 AND state='active'",
                )
                .map_err(|e| TianyanError::Custom(format!("db: 活值查询准备失败：{e}")))?;
            let rows = stmt
                .query_map(params![subject, predicate], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))
                })
                .map_err(|e| TianyanError::Custom(format!("db: 活值查询失败：{e}")))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()
                .map_err(|e| TianyanError::Custom(format!("db: 活值读取失败：{e}")))?
        };

        let (state, replaced) = match live
            .iter()
            .map(|(_, c)| *c)
            .fold(None::<f64>, |acc, c| Some(acc.map_or(c, |a| a.max(c))))
        {
            // 无活值：直接落为活值。
            None => (FactState::Active, 0usize),
            Some(max) => {
                let delta = f64::from(confidence) - max;
                if delta > f64::from(CONFIDENCE_EPSILON) {
                    (FactState::Active, live.len())
                } else if delta.abs() <= f64::from(CONFIDENCE_EPSILON) {
                    (FactState::Conflict, 0usize)
                } else {
                    (FactState::Superseded, 0usize)
                }
            }
        };

        // ③ 插入新行（先插入再回填 superseded_by：新 id 由数据库给出）。
        tx.execute(
            "INSERT INTO vfs_facts (subject, predicate, object, source_uri, confidence, state, valid_from)
             VALUES (?1,?2,?3,?4,?5,?6,datetime('now'))",
            params![
                subject,
                predicate,
                object,
                source_uri,
                confidence,
                state.as_str()
            ],
        )
        .map_err(|e| TianyanError::Custom(format!("db: 事实插入失败：{e}")))?;
        let new_id = tx.last_insert_rowid();

        // ④ 取代：旧活值全部转 superseded 并指向新行。
        if replaced > 0 {
            let mut stmt = tx
                .prepare(
                    "UPDATE vfs_facts SET state='superseded', superseded_by=?1,
                            updated_at=datetime('now')
                      WHERE subject=?2 AND predicate=?3 AND state='active' AND id<>?1",
                )
                .map_err(|e| TianyanError::Custom(format!("db: 取代语句准备失败：{e}")))?;
            stmt.execute(params![new_id, subject, predicate])
                .map_err(|e| TianyanError::Custom(format!("db: 取代旧值失败：{e}")))?;
        }

        tx.commit()
            .map_err(|e| TianyanError::Custom(format!("db: 事实写入提交失败：{e}")))?;

        Ok(match state {
            FactState::Active if replaced == 0 => PutOutcome::Inserted,
            FactState::Active => PutOutcome::Superseded { replaced },
            FactState::Conflict => PutOutcome::Conflict,
            FactState::Superseded => PutOutcome::Outranked,
        })
    }

    /// 该主题的活值条目（`source_uri`）。`None` = 主题尚未存在。
    ///
    /// 这是「同主题禁止新建」的判据（ADR-062 §2.4 主题键）。主题键不落 `vfs_entries`
    /// 的独立列，而是从事实派生：`(subject, predicate)` 归一即主题，活值的 `source_uri`
    /// 就是那条记忆。少一列，就少一处「列与事实不一致」的可能。
    pub async fn topic_owner(
        &self,
        subject: &str,
        predicate: &str,
    ) -> Result<Option<String>, TianyanError> {
        let conn = self.db.lock().await;
        conn.query_row(
            "SELECT source_uri FROM vfs_facts
              WHERE subject=?1 AND predicate=?2 AND state='active'
              LIMIT 1",
            params![subject, predicate],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .map_err(|e| TianyanError::Custom(format!("db: 主题归属查询失败：{e}")))
    }

    /// 把某条目的全部事实改指向另一个条目（合并时用）。
    ///
    /// 合并会把被合并条目归档，若事实仍指向旧 uri，`source_uri` 就悬空了：
    /// I2（每条活跃记忆至少一条事实）对合并后的目标不成立，而旧条目已进归档。
    /// 返回被改指向的行数。
    pub async fn repoint_source(
        &self,
        from_uri: &str,
        to_uri: &str,
    ) -> Result<usize, TianyanError> {
        if from_uri == to_uri {
            return Ok(0);
        }
        let conn = self.db.lock().await;
        conn.execute(
            "UPDATE vfs_facts SET source_uri = ?2, updated_at = datetime('now')
              WHERE source_uri = ?1",
            params![from_uri, to_uri],
        )
        .map_err(|e| TianyanError::Custom(format!("db: 事实改指向失败：{e}")))
    }

    /// 某条目的全部事实（任意状态），按置信度降序。
    pub async fn facts_of(&self, source_uri: &str) -> Result<Vec<Fact>, TianyanError> {
        let conn = self.db.lock().await;
        let mut stmt = conn
            .prepare(
                "SELECT id, subject, predicate, object, source_uri, confidence, state, superseded_by, valid_from
                   FROM vfs_facts WHERE source_uri=?1 ORDER BY confidence DESC",
            )
            .map_err(|e| TianyanError::Custom(format!("db: 条目事实查询准备失败：{e}")))?;
        let rows = stmt
            .query_map(params![source_uri], row_to_fact)
            .map_err(|e| TianyanError::Custom(format!("db: 条目事实查询失败：{e}")))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| TianyanError::Custom(format!("db: 条目事实读取失败：{e}")))
    }

    /// 冲突清单（`state='conflict'`）：演化综述的裁决输入（ADR-062 §2.6 D 段）。
    pub async fn conflicts(&self, limit: usize) -> Result<Vec<Fact>, TianyanError> {
        let conn = self.db.lock().await;
        let mut stmt = conn
            .prepare(
                "SELECT id, subject, predicate, object, source_uri, confidence, state, superseded_by, valid_from
                   FROM vfs_facts WHERE state='conflict' ORDER BY updated_at DESC LIMIT ?1",
            )
            .map_err(|e| TianyanError::Custom(format!("db: 冲突查询准备失败：{e}")))?;
        let rows = stmt
            .query_map(params![limit as i64], row_to_fact)
            .map_err(|e| TianyanError::Custom(format!("db: 冲突查询失败：{e}")))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| TianyanError::Custom(format!("db: 冲突读取失败：{e}")))
    }

    /// 违反 I1 的主题数（同 `(subject, predicate)` 有 ≥2 条活值）。正常应恒为 0。
    ///
    /// 只统计**单值关系**（[`crate::common::types::RelationDef::single`]，含词表外的旧谓词）：
    /// 多值关系（constraint / preference / method…）本来就允许多条活值并发（本体 v0）。
    pub async fn violating_topics(&self) -> Result<usize, TianyanError> {
        let conn = self.db.lock().await;
        let multi_ids = crate::memory::all_relations()
            .iter()
            .filter(|r| !r.single)
            .map(|r| format!("'{}'", r.id))
            .collect::<Vec<_>>()
            .join(",");
        let sql = format!(
            "SELECT COUNT(*) FROM (
                 SELECT 1 FROM vfs_facts WHERE state='active'
                   AND predicate NOT IN ({multi_ids})
                  GROUP BY subject, predicate HAVING COUNT(*) > 1
             )"
        );
        let count: i64 = conn
            .query_row(&sql, [], |r| r.get(0))
            .map_err(|e| TianyanError::Custom(format!("db: I1 复核查询失败：{e}")))?;
        Ok(count as usize)
    }
}

fn row_to_fact(r: &rusqlite::Row<'_>) -> rusqlite::Result<Fact> {
    let state: String = r.get(6)?;
    Ok(Fact {
        id: r.get(0)?,
        subject: r.get(1)?,
        predicate: r.get(2)?,
        object: r.get(3)?,
        source_uri: r.get(4)?,
        confidence: r.get::<_, f64>(5)? as f32,
        state: FactState::from_db(&state),
        superseded_by: r.get(7)?,
        valid_from: r.get(8)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn repo() -> FactsRepo {
        let db = Database::open_in_memory().expect("内存库");
        db.init_schemas().await.expect("schema 初始化");
        FactsRepo::new(db)
    }

    /// 记忆本体 v0 第八批：新写入的事实带 `valid_from`（默认 = 写入时刻）。
    #[tokio::test]
    async fn test_put_sets_valid_from() {
        let repo = repo().await;
        repo.put("用户", "偏好语言", "中文", 0.6, "tianyan://m/a")
            .await
            .unwrap();
        let facts = repo.facts_of("tianyan://m/a").await.unwrap();
        assert_eq!(facts.len(), 1);
        let vf = facts[0].valid_from.as_deref().unwrap_or("");
        assert!(!vf.is_empty(), "新写入的事实必须有 valid_from");
    }

    /// 主题首次出现：插入为活值，可被主题归属查询看到。
    #[tokio::test]
    async fn test_put_inserts_active_when_no_live() {
        let repo = repo().await;
        let outcome = repo
            .put("用户", "偏好语言", "中文", 0.6, "tianyan://memory/facts/a")
            .await
            .unwrap();
        assert_eq!(outcome, PutOutcome::Inserted);
        assert_eq!(
            repo.topic_owner("用户", "偏好语言")
                .await
                .unwrap()
                .as_deref(),
            Some("tianyan://memory/facts/a")
        );
        assert_eq!(repo.violating_topics().await.unwrap(), 0);
    }

    /// 记忆本体 v0 第七批：subject 必须是实体 id——put 归一（压空白 + 小写）并自动建实体；
    /// 已存在的实体不覆盖（kind / name 保留已有）。
    #[tokio::test]
    async fn test_put_normalizes_subject_to_entity_id() {
        let db = Database::open_in_memory().expect("内存库");
        db.init_schemas().await.expect("schema 初始化");
        let repo = FactsRepo::new(db.clone());
        repo.put("Godot 4.7", "constraint", "x", 0.6, "tianyan://m/a")
            .await
            .unwrap();
        let facts = repo.facts_of("tianyan://m/a").await.unwrap();
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0].subject, "godot 4.7", "subject 归一为实体 id");

        let (kind, name): (String, String) = {
            let conn = db.lock().await;
            conn.query_row(
                "SELECT kind, name FROM vfs_entities WHERE id = 'godot 4.7'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        assert_eq!(kind, "other", "新建实体默认 kind=other");
        assert_eq!(name, "Godot 4.7", "name 保留原文展示");

        // 已存在的实体不被覆盖
        {
            let conn = db.lock().await;
            conn.execute(
                "UPDATE vfs_entities SET kind = 'project' WHERE id = 'godot 4.7'",
                [],
            )
            .unwrap();
        }
        repo.put("GODOT 4.7", "constraint", "y", 0.6, "tianyan://m/b")
            .await
            .unwrap();
        let kind: String = {
            let conn = db.lock().await;
            conn.query_row(
                "SELECT kind FROM vfs_entities WHERE id = 'godot 4.7'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(kind, "project", "不覆盖已有 kind");
    }

    /// 同值重复写入：刷新置信度，**不叠行**（唯一索引 + 查重路径）。
    #[tokio::test]
    async fn test_put_same_value_refreshes_without_duplicate_row() {
        let repo = repo().await;
        repo.put("用户", "偏好语言", "中文", 0.4, "tianyan://memory/facts/a")
            .await
            .unwrap();
        let outcome = repo
            .put("用户", "偏好语言", "中文", 0.6, "tianyan://memory/facts/a")
            .await
            .unwrap();
        assert_eq!(outcome, PutOutcome::Refreshed);
        let facts = repo.facts_of("tianyan://memory/facts/a").await.unwrap();
        assert_eq!(facts.len(), 1, "同值不得叠成两行：{facts:?}");
        assert!(
            (facts[0].confidence - 0.6).abs() < CONFIDENCE_EPSILON,
            "置信度应取两者较大值：{:?}",
            facts[0].confidence
        );
    }

    /// 更高置信的新值取代旧值：旧值转 superseded 并指向新行。
    #[tokio::test]
    async fn test_put_higher_confidence_supersedes_older() {
        let repo = repo().await;
        repo.put("用户", "偏好语言", "中文", 0.4, "tianyan://memory/facts/a")
            .await
            .unwrap();
        let outcome = repo
            .put(
                "用户",
                "偏好语言",
                "英文",
                0.9,
                "tianyan://user/preferences/b",
            )
            .await
            .unwrap();
        assert_eq!(outcome, PutOutcome::Superseded { replaced: 1 });

        let old = repo.facts_of("tianyan://memory/facts/a").await.unwrap();
        assert_eq!(old[0].state, FactState::Superseded, "{old:?}");
        assert!(old[0].superseded_by.is_some(), "取代链必须指向新行");
        let new = repo.facts_of("tianyan://user/preferences/b").await.unwrap();
        assert_eq!(new[0].state, FactState::Active);
        assert_eq!(repo.violating_topics().await.unwrap(), 0, "I1 必须保持");
        assert_eq!(
            repo.topic_owner("用户", "偏好语言")
                .await
                .unwrap()
                .as_deref(),
            Some("tianyan://user/preferences/b"),
            "主题归属必须切到新值"
        );
    }

    /// 平票但说法不同：记为 conflict，等演化裁决（不进上下文）。
    #[tokio::test]
    async fn test_put_equal_confidence_records_conflict() {
        let repo = repo().await;
        repo.put("用户", "岗位", "系统架构", 0.6, "tianyan://user/entities/a")
            .await
            .unwrap();
        let outcome = repo
            .put("用户", "岗位", "产品经理", 0.6, "tianyan://user/entities/b")
            .await
            .unwrap();
        assert_eq!(outcome, PutOutcome::Conflict);
        let conflicts = repo.conflicts(10).await.unwrap();
        assert_eq!(conflicts.len(), 1, "{conflicts:?}");
        assert_eq!(conflicts[0].object, "产品经理");
        // 平票不夺活值：原活值保持，所以 I1 仍然成立。
        assert_eq!(repo.violating_topics().await.unwrap(), 0);
        assert_eq!(
            repo.topic_owner("用户", "岗位").await.unwrap().as_deref(),
            Some("tianyan://user/entities/a")
        );
    }

    /// 置信度更低：落为 superseded（留档，不夺活值，也不算冲突）。
    #[tokio::test]
    async fn test_put_lower_confidence_is_outranked() {
        let repo = repo().await;
        repo.put("用户", "岗位", "系统架构", 0.9, "tianyan://user/entities/a")
            .await
            .unwrap();
        let outcome = repo
            .put("用户", "岗位", "产品经理", 0.4, "tianyan://memory/facts/c")
            .await
            .unwrap();
        assert_eq!(outcome, PutOutcome::Outranked);
        assert!(
            repo.conflicts(10).await.unwrap().is_empty(),
            "低置信不该记成冲突"
        );
        assert_eq!(
            repo.topic_owner("用户", "岗位").await.unwrap().as_deref(),
            Some("tianyan://user/entities/a"),
            "活值不应被低置信值夺走"
        );
    }

    /// 存量多活值：一次高置信写入应把它们全部清成 superseded（I1 收敛）。
    #[tokio::test]
    async fn test_put_clears_legacy_multiple_live_values() {
        let repo = repo().await;
        // 直接插两行 active，模拟存量库（迁移默认 active，历史没有状态机）。
        {
            let conn = repo.db.lock().await;
            for (uri, obj) in [
                ("tianyan://memory/facts/x", "A"),
                ("tianyan://memory/facts/y", "B"),
            ] {
                conn.execute(
                    "INSERT INTO vfs_facts (subject, predicate, object, source_uri, confidence, state)
                     VALUES ('用户','风格',?1,?2,0.5,'active')",
                    params![obj, uri],
                )
                .unwrap();
            }
        }
        assert_eq!(repo.violating_topics().await.unwrap(), 1, "存量应已违反 I1");
        let outcome = repo
            .put("用户", "风格", "简洁", 0.9, "tianyan://memory/facts/z")
            .await
            .unwrap();
        assert_eq!(
            outcome,
            PutOutcome::Superseded { replaced: 2 },
            "两条旧活值都必须被清掉"
        );
        assert_eq!(
            repo.violating_topics().await.unwrap(),
            0,
            "写入后 I1 必须成立"
        );
    }

    /// 多值关系（本体 v0）：同 (subject, 关系) 允许多条活值并发，不走取代状态机。
    #[tokio::test]
    async fn test_put_multi_valued_relation_allows_multiple_live_values() {
        let repo = repo().await;
        let first = repo
            .put(
                "用户",
                "constraint",
                "不要假设方案已经定型",
                1.0,
                "tianyan://memory/facts/a",
            )
            .await
            .unwrap();
        assert_eq!(first, PutOutcome::Inserted);
        let second = repo
            .put(
                "用户",
                "constraint",
                "先用自己的话重述问题",
                1.0,
                "tianyan://memory/facts/b",
            )
            .await
            .unwrap();
        assert_eq!(second, PutOutcome::Inserted, "多值关系不得互相取代");
        let third = repo
            .put(
                "用户",
                "constraint",
                "先用自己的话重述问题",
                1.0,
                "tianyan://memory/facts/c",
            )
            .await
            .unwrap();
        assert_eq!(third, PutOutcome::Refreshed, "同 object 只刷新，不叠行");
        assert_eq!(
            repo.violating_topics().await.unwrap(),
            0,
            "多值关系不算违反 I1"
        );
    }

    /// 单值关系（definition / purpose / location / source）仍然「同主题单活值」。
    #[tokio::test]
    async fn test_put_single_valued_relation_supersedes() {
        let repo = repo().await;
        repo.put(
            "用户",
            "definition",
            "旧说法",
            0.4,
            "tianyan://memory/facts/a",
        )
        .await
        .unwrap();
        let outcome = repo
            .put(
                "用户",
                "definition",
                "新说法",
                0.9,
                "tianyan://memory/facts/b",
            )
            .await
            .unwrap();
        assert_eq!(outcome, PutOutcome::Superseded { replaced: 1 });
        assert_eq!(repo.violating_topics().await.unwrap(), 0);
        assert_eq!(
            repo.topic_owner("用户", "definition")
                .await
                .unwrap()
                .as_deref(),
            Some("tianyan://memory/facts/b"),
            "主题归属必须切到新值"
        );
    }

    /// 迁移把记忆闭环要用的列都加上了，且重复初始化幂等（ADR-060 §4）。
    ///
    /// 判别力：把 `MIGRATIONS` 里 v3/v4/v7 任一条删掉，本用例即红。新库走
    /// `SCHEMA_SQL`（基线不含这些列）→ 旧库走迁移，两条路径都必须落到同一形状。
    #[tokio::test]
    async fn test_schema_migrations_add_closure_columns() {
        let db = Database::open_in_memory().expect("内存库");
        db.init_schemas().await.expect("首次初始化");
        db.init_schemas().await.expect("重复初始化必须幂等");

        let conn = db.lock().await;
        let columns = |table: &str| -> Vec<String> {
            let mut stmt = conn
                .prepare(&format!("PRAGMA table_info({table})"))
                .expect("表应存在");
            stmt.query_map([], |r| r.get::<_, String>(1))
                .expect("列枚举")
                .collect::<rusqlite::Result<Vec<_>>>()
                .expect("列读取")
        };
        let facts = columns("vfs_facts");
        assert!(facts.contains(&"state".to_string()), "{facts:?}");
        assert!(facts.contains(&"superseded_by".to_string()), "{facts:?}");
        assert!(
            facts.contains(&"valid_from".to_string()),
            "valid_from 列必须由迁移加上：{facts:?}"
        );
        let executions = columns("executions");
        assert!(
            executions.contains(&"injected_uris".to_string()),
            "{executions:?}"
        );
        let entries = columns("vfs_entries");
        assert!(
            entries.contains(&"topic".to_string()),
            "主题键列必须由迁移加上（ADR-063 B 路）：{entries:?}"
        );

        // 迁移台账：基线 1 + v2..v11。
        let max_version: i64 = conn
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |r| {
                r.get(0)
            })
            .expect("读迁移台账");
        assert!(
            max_version >= 11,
            "迁移版本号应推进到 11，实际 {max_version}"
        );
    }
}
