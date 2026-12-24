//! 记忆类工具执行器：`remember`——对话内即时记忆写入（ADR-062）。
//!
//! ## 它在记忆闭环里的位置
//!
//! ADR-062 §9 的「尚未落地」写着「即时工具（对话内写入，`ToolContext` 需要拿到
//! `FactsRepo`，属装配改动）」。本模块就是这一格：模型在会话中调用，写入走
//! [`MemoryWriter::write`] 的唯一契约（正文 → L0 摘要 → 结构化事实 → 立即重建
//! 向量），不新开存储、不绕过取代状态机。
//!
//! ## 四道闸
//!
//! - **类别白名单**：只收 `preference` / `fact` / `decision`——`case` / `pattern`
//!   等类别仍由演化任务产出，避免模型把会话里的偶发事件刷成「成功案例」；
//! - **关系词表（本体 v0）**：`facts[].predicate` 必须是 16 个受控关系之一的 id
//!   或中文别名（[`crate::memory::resolve_relation`]），否则 `invalid_input` 拒收；写入时
//!   归一为规范 id；
//! - **同主题不新建**：先查 `FactsRepo::topic_owner`（**单值关系**的首条事实
//!   `(subject, relation)`——ADR-062 §2.4 的主题键），命中即改写该条目
//!   （`action = revise`）；未命中再查 `vfs_entries.topic` 同值条目（ADR-063 的
//!   主题列，同样 `revise`）；多值关系没有「同（subject, 关系）单活值」语义，
//!   只按 topic 列判同主题；
//! - **会话配额**：每会话最多 [`SESSION_REMEMBER_QUOTA`] 条即时写入，超出拒绝，
//!   本条留给每日演化（它读全量会话材料，不会漏）。
//!
//! ## 置信度（不进模型参数）
//!
//! 服务端按 `basis` 映射（ADR-062 §2.2 的来源分级）：`user` → 1.0（用户口述档），
//! 缺省 `inferred` → 0.4（模型自述档）。`source` 固定 `"session"`。

use std::sync::Arc;

use rusqlite::OptionalExtension;

use crate::agent::tool_context::ToolContext;
use crate::agent::tool_params::RememberParams;
use crate::common::error::TianyanError;
use crate::common::types::{sanitize_slug, MemoryCategory, TianyanUri};
use crate::db::{Database, FactsRepo};
use crate::memory::{MemoryDraft, MemoryWriter, NewFact};
use crate::vfs::VirtualFileSystem;

use super::parse_params;

/// 每会话「即时记忆写入」配额（条）。超出 → 不写，留给每日演化任务。
pub(crate) const SESSION_REMEMBER_QUOTA: u32 = 8;

/// 用户口述档置信度（ADR-062 §2.2 的来源分级）。
const USER_STATED_CONFIDENCE: f32 = 1.0;
/// 模型自述档置信度（缺省；低于演化推断 0.6 与用户口述 1.0）。
const INFERRED_CONFIDENCE: f32 = 0.4;

impl ToolContext {
    /// 执行 remember 工具：对话内即时写入一条记忆（ADR-062）。
    pub(crate) async fn execute_remember(
        &self,
        arguments: &str,
        session_id: &str,
    ) -> Result<serde_json::Value, TianyanError> {
        let params: RememberParams = parse_params(arguments)?;

        let category = parse_category(&params.category)?;
        let topic = params.topic.trim();
        if topic.is_empty() {
            return Err(TianyanError::invalid_input(
                "remember: topic 不能为空（同一件事用同一个 topic）",
            ));
        }
        let content = params.content.trim();
        if content.is_empty() {
            return Err(TianyanError::invalid_input("remember: content 不能为空"));
        }
        if params.facts.is_empty() {
            return Err(TianyanError::invalid_input(
                "remember: facts 至少一条（subject｜predicate｜object）",
            ));
        }
        let mut facts = Vec::with_capacity(params.facts.len());
        for (i, f) in params.facts.iter().enumerate() {
            let (subject, predicate, object) =
                (f.subject.trim(), f.predicate.trim(), f.object.trim());
            if subject.is_empty() || predicate.is_empty() || object.is_empty() {
                return Err(TianyanError::invalid_input(format!(
                    "remember: facts[{i}] 的 subject / predicate / object 不能为空"
                )));
            }
            let Some(relation) = crate::memory::resolve_relation(predicate) else {
                // 词表外谓词 → 候选池（记忆本体 v0 第四批）：不丢，留给每日演化审阅
                // （归到现有 16 个关系之一 / 提案新关系）。记录 best-effort，不改变拒收。
                if let Some(db) = self.database.as_ref() {
                    let sample = format!("{subject}｜{object}");
                    if let Err(e) =
                        crate::memory::record_predicate_candidate(db, predicate, Some(&sample))
                            .await
                    {
                        tracing::warn!(error = %e, "remember: 谓词候选池记录失败（不影响拒收）");
                    }
                }
                return Err(TianyanError::invalid_input(format!(
                    "remember: facts[{i}] 的 predicate `{predicate}` 不在关系词表里；\
                     可用：{}",
                    crate::memory::all_relation_ids().join(" / ")
                )));
            };
            facts.push(NewFact {
                subject: subject.to_string(),
                predicate: relation.id,
                object: object.to_string(),
            });
        }
        let confidence = match params.basis.as_deref().map(str::trim).unwrap_or("inferred") {
            "user" => USER_STATED_CONFIDENCE,
            "inferred" | "" => INFERRED_CONFIDENCE,
            other => {
                return Err(TianyanError::invalid_input(format!(
                    "remember: basis `{other}` 只能是 user 或 inferred"
                )))
            }
        };

        let vfs = self.vfs.clone().ok_or_else(|| {
            TianyanError::Custom("remember: 记忆存储未配置（VFS 未注入）".to_string())
        })?;
        let db = self.database.clone().ok_or_else(|| {
            TianyanError::Custom("remember: 记忆存储未配置（结构化存储未注入）".to_string())
        })?;

        // 会话配额：先查后写（写入成功才 +1，失败不占额度）。
        {
            let counts = self.memory_write_counts.lock().await;
            let used = counts.get(session_id).copied().unwrap_or(0);
            if used >= SESSION_REMEMBER_QUOTA {
                return Err(TianyanError::invalid_input(format!(
                    "remember: 本会话即时写入已达上限（{SESSION_REMEMBER_QUOTA} 条）；\
                     本条不写入，留给每日演化任务"
                )));
            }
        }

        let facts_repo = FactsRepo::new(db.clone());
        // 同主题不新建：单值关系先按首条事实的主题键（ADR-062 §2.4），再按主题列（ADR-063）。
        // 多值关系（本体 v0：constraint / preference / …）没有「同（subject, 关系）
        // 单活值」语义，跳过主题键这一路，只按 topic 列判同主题。
        let first = &facts[0];
        let single_valued = crate::memory::resolve_relation(&first.predicate)
            .map(|d| d.single)
            .unwrap_or(false);
        let mut owner = if single_valued {
            facts_repo
                .topic_owner(
                    &crate::memory::normalize_entity_id(&first.subject),
                    &first.predicate,
                )
                .await
                .map_err(|e| TianyanError::Custom(format!("remember: 主题归属查询失败：{e}")))?
        } else {
            None
        };
        if owner.is_none() {
            owner = topic_owner_by_column(&db, topic).await?;
        }
        let (uri, action) = match owner.as_deref().and_then(|s| TianyanUri::parse(s).ok()) {
            Some(owner_uri) => (owner_uri, "revise"),
            None => {
                let id = remember_entry_id(params.id.as_deref(), topic);
                let uri = allocate_uri(&vfs, category, &id).await?;
                (uri, "create")
            }
        };

        let writer = MemoryWriter::new(vfs.clone(), Some(facts_repo));
        let outcome = writer
            .write(MemoryDraft {
                uri: uri.clone(),
                topic: Some(topic.to_string()),
                category,
                content: content.to_string(),
                abstract_text: String::new(),
                facts,
                confidence,
                importance: params.importance.unwrap_or(0.5).clamp(0.0, 1.0),
                source: "session".to_string(),
            })
            .await?;

        {
            let mut counts = self.memory_write_counts.lock().await;
            *counts.entry(session_id.to_string()).or_insert(0) += 1;
        }

        Ok(serde_json::json!({
            "status": "ok",
            "action": action,
            "uri": uri.to_string(),
            "facts_written": outcome.facts_written,
            "superseded": outcome.superseded,
            "vector_indexed": outcome.vector_indexed,
        }))
    }
}

/// 解析类别白名单（只收 preference / fact / decision）。
fn parse_category(raw: &str) -> Result<MemoryCategory, TianyanError> {
    match raw.trim() {
        "preference" => Ok(MemoryCategory::Preference),
        "fact" => Ok(MemoryCategory::Fact),
        "decision" => Ok(MemoryCategory::Decision),
        other => Err(TianyanError::invalid_input(format!(
            "remember: 类别 `{other}` 不在白名单（只收 preference / fact / decision）"
        ))),
    }
}

/// 条目 id：显式 id 优先，其次 topic 的 slug，都不行才回退时间戳命名。
fn remember_entry_id(id: Option<&str>, topic: &str) -> String {
    if let Some(slug) = id.map(str::trim).and_then(sanitize_slug) {
        return slug;
    }
    if let Some(slug) = sanitize_slug(topic) {
        return slug;
    }
    format!("remember-{}", chrono::Utc::now().timestamp())
}

/// 同主题条目的主题列查询（ADR-063 的 `vfs_entries.topic`）。
///
/// 只看活跃条目：归档（`.../archive/...`）里的不算。
async fn topic_owner_by_column(
    db: &Arc<Database>,
    topic: &str,
) -> Result<Option<String>, TianyanError> {
    let conn = db.lock().await;
    conn.query_row(
        "SELECT uri FROM vfs_entries
          WHERE topic = ?1 AND is_directory = 0 AND uri NOT LIKE '%/archive/%'
          ORDER BY updated_at DESC LIMIT 1",
        rusqlite::params![topic],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .map_err(|e| TianyanError::Custom(format!("remember: 主题列查询失败：{e}")))
}

/// 新条目的 URI：`category.default_uri(id)`；撞名时顺延 `-2`..`-9`，再撞则时间戳兜底。
async fn allocate_uri(
    vfs: &Arc<dyn VirtualFileSystem>,
    category: MemoryCategory,
    id: &str,
) -> Result<TianyanUri, TianyanError> {
    let first = category.default_uri(id);
    if !vfs.exists(&first).await? {
        return Ok(first);
    }
    for n in 2..=9u8 {
        let candidate = category.default_uri(&format!("{id}-{n}"));
        if !vfs.exists(&candidate).await? {
            return Ok(candidate);
        }
    }
    Ok(category.default_uri(&format!(
        "remember-{}",
        chrono::Utc::now().timestamp_millis()
    )))
}

#[cfg(test)]
#[path = "memory_ops_tests.rs"]
mod tests;
