//! 记忆重整（ADR-063）：把「库存」当成需要维护的对象，而不是只往里加。
//!
//! 本模块只做**计划**（候选计算 + 容量判断 + 三闸），不改任何数据。执行阶段
//! （合并走 `MemoryWriter`、归档走 `move_entry`）在后续批次接入——先让「该动哪些」
//! 变成可审阅、可验证的清单，再让它自动动手。
//!
//! ## 判据为什么按类型分层
//!
//! 「扫描不常用的」作为唯一判据会删错东西：低频不等于可弃。`schema 变更要用旧库
//! 副本验证` 这类规则一年可能只命中两次，但每次关键。因此：
//!
//! - 事件 / 案例 / 事实 / 模式 / 画像：零命中达到各自阈值即可归档；
//! - **约束（规则）永不按频率归档**：只能被同主题新条目取代，或由人确认。
//!
//! 这条硬约束是用户会反复踩的坑（「我跟你说过好多遍」）在数据层的对应写法。

use std::collections::BTreeMap;
use std::sync::Arc;

use chrono::{DateTime, NaiveDateTime, Utc};

use crate::common::error::TianyanError;
use crate::common::types::{ContentLevel, ContextNamespace, MemoryCategory, TianyanUri};
use crate::db::Database;
use crate::memory::writer::{MemoryDraft, MemoryWriter, NewFact};
use crate::vfs::VirtualFileSystem;

/// 每日变更上限（ADR-063 §2.5 的第一道闸）。
pub const DAILY_CHANGE_LIMIT: usize = 10;

/// 条目分类（由路径派生，不落新字段）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EntryKind {
    /// 约束 / 教训（`agent/learned/`）。**永不按频率归档**。
    Rule,
    /// 事实（`memory/facts/`）。
    Fact,
    /// 实体（`user/entities/`）。
    Entity,
    /// 事件 / 决策（`memory/events/decisions/`）。
    Event,
    /// 案例（`memory/cases/`）。
    Case,
    /// 模式（`agent/patterns/`）。
    Pattern,
    /// 画像（`user/preferences/`）。
    Preference,
    /// 其它（技能包正文、知识库等）：不参与重整。
    Other,
}

impl EntryKind {
    /// 从 URI 派生分类（运维子域返回 [`EntryKind::Other`]）。
    pub fn classify(uri: &str) -> Self {
        if uri.starts_with("tianyan://agent/learned/") {
            Self::Rule
        } else if uri.starts_with("tianyan://memory/facts/") {
            Self::Fact
        } else if uri.starts_with("tianyan://user/entities/") {
            Self::Entity
        } else if uri.starts_with("tianyan://memory/events/decisions/") {
            Self::Event
        } else if uri.starts_with("tianyan://memory/cases/") {
            Self::Case
        } else if uri.starts_with("tianyan://agent/patterns/") {
            Self::Pattern
        } else if uri.starts_with("tianyan://user/preferences/") {
            Self::Preference
        } else {
            Self::Other
        }
    }

    /// 该类型的零命中归档阈值（天）。`None` = 不按频率归档。
    pub fn zero_hit_days(self) -> Option<i64> {
        match self {
            // 约束类：永不由「没人用」判死（ADR-063 §2.3 硬约束）。
            Self::Rule => None,
            Self::Event => Some(30),
            Self::Case => Some(60),
            Self::Pattern => Some(60),
            Self::Fact | Self::Entity => Some(90),
            Self::Preference => Some(120),
            Self::Other => None,
        }
    }

    /// 报告与日志用的名字。
    pub fn label(self) -> &'static str {
        match self {
            Self::Rule => "rule",
            Self::Fact => "fact",
            Self::Entity => "entity",
            Self::Event => "event",
            Self::Case => "case",
            Self::Pattern => "pattern",
            Self::Preference => "preference",
            Self::Other => "other",
        }
    }
}

/// 各类容量上限（ADR-063 §2.4 的初值，按实测校准）。
#[derive(Debug, Clone, Copy)]
pub struct ReorgLimits {
    /// 约束（规则）。
    pub rule: usize,
    /// 事实。
    pub fact: usize,
    /// 实体。
    pub entity: usize,
    /// 事件 / 决策。
    pub event: usize,
    /// 案例。
    pub case: usize,
    /// 模式。
    pub pattern: usize,
    /// 画像。
    pub preference: usize,
}

impl Default for ReorgLimits {
    fn default() -> Self {
        Self {
            // 规则上限分两阶段：结构族合并（A 路）只能消化同族重复，实测净减 8 条；
            // 演化写的语义 slug 规则（99/123）要等写入侧声明 topic（B 路）才能合并。
            // 因此现阶段先设 120（略低于当前 123，表示「至少不再增长」），B 路落地后收紧到 80。
            rule: 120,
            fact: 80,
            entity: 30,
            event: 60,
            case: 40,
            pattern: 20,
            preference: 30,
        }
    }
}

impl ReorgLimits {
    /// 取某类型的上限。
    pub fn of(self, kind: EntryKind) -> usize {
        match kind {
            EntryKind::Rule => self.rule,
            EntryKind::Fact => self.fact,
            EntryKind::Entity => self.entity,
            EntryKind::Event => self.event,
            EntryKind::Case => self.case,
            EntryKind::Pattern => self.pattern,
            EntryKind::Preference => self.preference,
            EntryKind::Other => usize::MAX,
        }
    }
}

/// 一条归档候选。
#[derive(Debug, Clone, PartialEq)]
pub struct ArchiveCandidate {
    /// 目标条目。
    pub uri: String,
    /// 分类。
    pub kind: EntryKind,
    /// 零命中天数（从未命中按创建时间算）。
    pub zero_hit_days: i64,
    /// 重要性（末位淘汰的次序依据）。
    pub importance: f32,
}

/// 一组同族规则（结构信号给出的合并候选）。
///
/// 「族」= 归一后的工具名 + 失败类。它比「同主题」弱，但**纯结构、可复算**：
/// 同一失败语义散落在 `apply_patch` / `apply_edit` / `patch` 三个工具名下时，
/// 按 id 前缀就能收拢，不需要模型判断语义。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleFamilyGroup {
    /// 归一后的工具族（`edit` / `exec` / `read` 或工具原名）。
    pub family: String,
    /// 失败类（`other` / `timeout` / `conflict` …）。
    pub class: String,
    /// 该族下的活跃条目（≥2 条）。
    pub members: Vec<String>,
}

/// 一次合并的执行结果（进报告）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeDone {
    /// 主题键。
    pub topic: String,
    /// 合并后的目标条目（组内第一条，稳定选择）。
    pub target: String,
    /// 被并入目标后归档的条目。
    pub archived_members: Vec<String>,
}

/// 重整执行结果。
///
/// `skipped` 不是装饰：单条失败必须可见，否则「重整跑了但什么都没变」会变成
/// 一个查不出原因的现象。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReorgOutcome {
    /// 已完成的合并。
    pub merged: Vec<MergeDone>,
    /// 已归档的条目 uri。
    pub archived: Vec<String>,
    /// `(对象, 原因)`：失败或跳过。
    pub skipped: Vec<(String, String)>,
}

impl ReorgOutcome {
    /// 本次实际改动的条目数（合并计 1 次，归档逐条计）。
    pub fn changed(&self) -> usize {
        self.merged.len() + self.archived.len()
    }

    /// 是否什么都没做（含全跳过）。
    pub fn is_noop(&self) -> bool {
        self.merged.is_empty() && self.archived.is_empty()
    }
}

/// 一组同主题条目（`topic` 一致，ADR-063 §8 的 B 路）。
///
/// 比「结构族」强：它由写入方声明，直接表达「这条记忆讲什么」，不依赖 id 形态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicGroup {
    /// 主题键。
    pub topic: String,
    /// 该主题下的活跃条目（≥2 条）。
    pub members: Vec<String>,
}

/// 重整计划（只读产物，可直接进报告）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReorgPlan {
    /// 每类的（条目数，上限）。
    pub per_kind: Vec<(EntryKind, usize, usize)>,
    /// 归档候选（已按每日上限截断）。
    pub archive: Vec<ArchiveCandidate>,
    /// 合并候选（结构族）。
    pub rule_families: Vec<RuleFamilyGroup>,
    /// 合并候选（同主题声明）。
    pub topics: Vec<TopicGroup>,
    /// **主题内相对零命中**：组内有热成员、但某些成员从未命中（见 [`TopicCold`]）。
    pub topic_cold: Vec<TopicCold>,
    /// 因每日上限被截掉的归档候选数（不静默丢弃）。
    pub truncated: usize,
}

/// 主题内的冷热对比：同 `topic` 组里，有人在用、有人从未被命中。
///
/// 判据来源（用户 2026-12-09 一手判断）：「某主题最近有被调用，但主题内的其他记忆
/// 始终零命中，意味着这些记忆应该进行移除或者和其他记忆进行归并。」
///
/// 为什么它比「全局零命中」强：全局零命中可能是**写法问题**（abstract 让人搜不到），
/// 直接删会删掉唯一记录某个事实的条目；而「同主题有人被命中」证明这个主题的检索
/// 路径是通的，那么冷成员就是「同一件事的另一种说法、但竞争不过热的那条」——冗余
/// 证据，与「没人用这个主题」是两件事。
///
/// 它也**独立于容量超限**：现有归档判据在「未超限」时完全不产生候选
/// （`entries.len() <= limit → continue`），于是 entity 7/30、event 43/60 这类
/// 有富余的分类里，零命中条目永远不会被处置。这条判据补的就是这个缺口。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TopicCold {
    /// 主题键。
    pub topic: String,
    /// 组内近期有命中记录的成员。
    pub hot: Vec<String>,
    /// 组内从未命中（`last_accessed` 为空）的成员。
    pub cold: Vec<String>,
}

impl ReorgPlan {
    /// 计划是否为空（无候选、无超限）。
    pub fn is_empty(&self) -> bool {
        self.archive.is_empty()
            && self.rule_families.is_empty()
            && self.topics.is_empty()
            && self.topic_cold.is_empty()
    }
}

/// 记忆重整器。
#[derive(Clone)]
pub struct MemoryReorg {
    db: Arc<Database>,
}

impl MemoryReorg {
    /// 创建重整器（共享 `Database` 单连接；条目与事实都从同一处读）。
    pub fn new(db: Arc<Database>) -> Self {
        Self { db }
    }

    /// 生成重整计划。
    ///
    /// `now` 由调用方给（定时任务一次运行内共用同一个时刻），避免同一次计算里
    /// 「零命中天数」因为跨秒而抖动。
    pub async fn plan(
        &self,
        limits: ReorgLimits,
        now: DateTime<Utc>,
    ) -> Result<ReorgPlan, TianyanError> {
        let rows = self.active_entries().await?;
        let mut per_kind: BTreeMap<EntryKind, Vec<EntryRow>> = BTreeMap::new();
        for row in rows {
            let kind = EntryKind::classify(&row.uri);
            if kind == EntryKind::Other {
                continue;
            }
            per_kind.entry(kind).or_default().push(row);
        }

        let mut plan = ReorgPlan::default();
        let mut archive_candidates: Vec<ArchiveCandidate> = Vec::new();

        for (kind, entries) in &per_kind {
            let limit = limits.of(*kind);
            plan.per_kind.push((*kind, entries.len(), limit));
            let Some(threshold) = kind.zero_hit_days() else {
                // 约束类：只统计，不产生归档候选。
                continue;
            };
            if entries.len() <= limit {
                continue;
            }
            let overflow = entries.len() - limit;
            // 只对「已达到零命中阈值」的条目产生候选：超限本身不足以判死一条记忆，
            // 必须有「没人用」这个附加证据。
            let mut eligible: Vec<ArchiveCandidate> = entries
                .iter()
                .filter_map(|e| {
                    let days = e.zero_hit_days(now);
                    (days >= threshold).then(|| ArchiveCandidate {
                        uri: e.uri.clone(),
                        kind: *kind,
                        zero_hit_days: days,
                        importance: e.importance,
                    })
                })
                .collect();
            // 淘汰次序：零命中最久优先；同天数下重要性最低优先。
            eligible.sort_by(|a, b| {
                b.zero_hit_days
                    .cmp(&a.zero_hit_days)
                    .then(a.importance.total_cmp(&b.importance))
            });
            eligible.truncate(overflow);
            archive_candidates.extend(eligible);
        }

        // 同主题声明（B 路）：写入方声明的 `topic` 一致即同主题。这是唯一可靠的
        // 「讲同一件事」信号，不依赖 id 形态或三元组抽取质量。
        let mut topic_map: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for entries in per_kind.values() {
            for entry in entries {
                if let Some(topic) = entry
                    .topic
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                {
                    topic_map
                        .entry(topic.to_string())
                        .or_default()
                        .push(entry.uri.clone());
                }
            }
        }
        // 冷热判定需要 `last_accessed`，所以这里同时保留每条 EntryRow 的命中视图。
        let mut hit_view: BTreeMap<String, Vec<(String, bool)>> = BTreeMap::new();
        for entries in per_kind.values() {
            for entry in entries {
                if let Some(topic) = entry
                    .topic
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                {
                    hit_view
                        .entry(topic.to_string())
                        .or_default()
                        .push((entry.uri.clone(), entry.last_accessed.is_some()));
                }
            }
        }
        plan.topics = topic_map
            .into_iter()
            .filter(|(_, members)| members.len() >= 2)
            .map(|(topic, members)| TopicGroup { topic, members })
            .collect();
        // 每日上限（ADR-063 §2.5）：**合并 + 归档合计** ≤ DAILY_CHANGE_LIMIT。
        //
        // 旧实现只截 `archive_candidates`；`plan.topics` 无上限，而 `apply()` 对每个
        // 主题组都跑 `merge_group`（每组归档 members[1..]）→ 实际变更远超 10，
        // 与 `ReorgOutcome::changed()`（merged + archived 计数）口径不一致。
        // 合并先占预算（`apply()` 也先做合并）；余量留给归档。
        let mut budget = DAILY_CHANGE_LIMIT;
        if plan.topics.len() > budget {
            plan.truncated += plan.topics.len() - budget;
            plan.topics.truncate(budget);
        }
        budget = budget.saturating_sub(plan.topics.len());
        // 主题内相对零命中（用户判据 2026-12-09）：组内有人被命中、有人从未命中
        // → 冷成员是冗余证据，与「整个主题没人用」（可能是写法问题）是两件事。
        // 它与容量超限无关，因此能覆盖 `entries.len() <= limit` 那批「有富余的分类」。
        plan.topic_cold = hit_view
            .into_iter()
            .filter(|(_, members)| members.len() >= 2)
            .filter_map(|(topic, members)| {
                let hot: Vec<String> = members
                    .iter()
                    .filter(|(_, hit)| *hit)
                    .map(|(uri, _)| uri.clone())
                    .collect();
                let cold: Vec<String> = members
                    .iter()
                    .filter(|(_, hit)| !*hit)
                    .map(|(uri, _)| uri.clone())
                    .collect();
                // 只有「主题在用 + 有冷成员」才构成冗余证据；全冷 = 主题没人用，不动。
                (!hot.is_empty() && !cold.is_empty()).then_some(TopicCold { topic, hot, cold })
            })
            .collect();

        // 同主题冷成员进归档候选：这类条目「同主题有人被用、它从未被命中」，与
        // 「全局零命中但可能是写法问题」不同，不必等容量超限。
        {
            let mut seen: std::collections::HashSet<String> =
                archive_candidates.iter().map(|c| c.uri.clone()).collect();
            let mut by_uri: std::collections::HashMap<&str, (&EntryKind, &EntryRow)> =
                std::collections::HashMap::new();
            for (kind, entries) in &per_kind {
                for e in entries {
                    by_uri.insert(e.uri.as_str(), (kind, e));
                }
            }
            for group in &plan.topic_cold {
                for uri in &group.cold {
                    if !seen.insert(uri.clone()) {
                        continue;
                    }
                    let Some((kind, row)) = by_uri.get(uri.as_str()) else {
                        continue;
                    };
                    archive_candidates.push(ArchiveCandidate {
                        uri: uri.clone(),
                        kind: **kind,
                        zero_hit_days: row.zero_hit_days(now),
                        importance: row.importance,
                    });
                }
            }
        }
        // 每日上限（第一道闸）：**放在两个来源都产完之后**——超限候选与主题内冷成员
        // 合并成一个池子再排序截断，否则后者的 push 进不了 `plan.archive`。
        archive_candidates.sort_by(|a, b| {
            b.zero_hit_days
                .cmp(&a.zero_hit_days)
                .then(a.importance.total_cmp(&b.importance))
        });
        if archive_candidates.len() > budget {
            plan.truncated += archive_candidates.len() - budget;
            archive_candidates.truncate(budget);
        }
        plan.archive = archive_candidates;
        // 合并候选走**结构信号**（规则 id 族），不走 `vfs_facts`：后者是实体级关系，
        // 不是条目主题（实测「用户｜要求」这类三元组会把不相干条目并到一起）。
        if let Some(rules) = per_kind.get(&EntryKind::Rule) {
            plan.rule_families = group_rule_families(rules);
        }
        Ok(plan)
    }

    /// 执行重整计划（ADR-063 §2.2 的两个压规模动作）。
    ///
    /// 只做两件事：同主题合并、过期归档。两者都不改内容语义——合并是把多条正文
    /// 拼进目标（无损），归档是软删（可复活）。单条失败记进 `skipped`，不中断其余。
    pub async fn apply(
        &self,
        plan: &ReorgPlan,
        vfs: &Arc<dyn VirtualFileSystem>,
        writer: &MemoryWriter,
    ) -> ReorgOutcome {
        let mut outcome = ReorgOutcome::default();
        // ① 合并先做：它消除重复，随后的归档数量才准。
        for group in &plan.topics {
            match self.merge_group(group, vfs, writer).await {
                Ok(done) => outcome.merged.push(done),
                Err(e) => outcome
                    .skipped
                    .push((group.topic.clone(), format!("合并失败：{e}"))),
            }
        }
        // ② 归档
        for candidate in &plan.archive {
            match self.archive_entry(vfs, &candidate.uri).await {
                Ok(()) => outcome.archived.push(candidate.uri.clone()),
                Err(e) => outcome
                    .skipped
                    .push((candidate.uri.clone(), format!("归档失败：{e}"))),
            }
        }
        outcome
    }

    /// 合并一组同主题条目。
    ///
    /// 顺序不可交换：先迁移事实（成员的 `source_uri` 改指向目标，否则归档后事实悬空、
    /// I2 对目标不成立），再重写目标（正文拼接 + 主题键），最后归档成员。
    async fn merge_group(
        &self,
        group: &TopicGroup,
        vfs: &Arc<dyn VirtualFileSystem>,
        writer: &MemoryWriter,
    ) -> Result<MergeDone, TianyanError> {
        if group.members.len() < 2 {
            return Err(TianyanError::invalid_input("reorg: 合并组少于 2 条"));
        }
        let target = group.members[0].clone();
        let mut bodies: Vec<(String, String)> = Vec::new();
        for member in &group.members {
            let Some(uri) = parse_uri(member) else {
                return Err(TianyanError::invalid_input(format!(
                    "reorg: 非法 uri：{member}"
                )));
            };
            match vfs.read_content(&uri, ContentLevel::Detail).await {
                Ok(body) if !body.trim().is_empty() => bodies.push((member.clone(), body)),
                Ok(_) => {}
                Err(e) if e.is_not_found() => {}
                Err(e) => return Err(e),
            }
        }
        if bodies.len() < 2 {
            return Err(TianyanError::invalid_input(
                "reorg: 合并组内可读条目少于 2 条",
            ));
        }

        let facts_repo = crate::db::FactsRepo::new(self.db.clone());
        for member in group.members.iter().skip(1) {
            facts_repo.repoint_source(member, &target).await?;
        }
        let facts = facts_repo
            .facts_of(&target)
            .await?
            .into_iter()
            .filter(|f| f.state == crate::db::FactState::Active)
            .map(|f| NewFact {
                subject: f.subject,
                predicate: f.predicate,
                object: f.object,
            })
            .collect::<Vec<_>>();

        // 正文首行必须是**可读标题**，不能是「合并自」标注。
        //
        // `MemoryWriter::render_abstract` 在 `abstract_text` 为空时取正文首行当 L0 摘要，
        // 而 L0 是双层检索打分的唯一依据（ADR-001）。首行若是 `## 合并自 tianyan://…`，
        // 这条合并产物会以一串 uri 作为语义向量——从此匹配不到任何查询，等于合并即失联。
        let mut merged = format!(
            "# {}\n\n> 本条目由 {} 条同主题记忆合并而成；各成员原文见下方「合并自」段。",
            group.topic,
            bodies.len()
        );
        for (member, body) in &bodies {
            merged.push_str(&format!("\n\n## 合并自 {member}\n\n{}", body.trim()));
        }

        // 摘要首行显式给：「主题 + 各成员首行」。
        //
        // 合并产物是长拼接体，拿它的首行当摘要没有区分度；成员首行能让同主题的其它
        // 条目与它可比，检索时也不至于被一段泛泛的主题词吞掉。`render_abstract` 只
        // 取 `abstract_text` 的首行且**不截断**，长度必须在这里自己收。
        let first_line_of = |text: &str| -> String {
            text.lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or_default()
                .chars()
                .take(40)
                .collect()
        };
        let heads = bodies
            .iter()
            .map(|(_, body)| first_line_of(body))
            .filter(|h| !h.is_empty())
            .collect::<Vec<_>>()
            .join(" / ");
        let abstract_text = format!(
            "同主题合并（{}）：{}",
            bodies.len(),
            heads.chars().take(160).collect::<String>()
        );

        let Some(target_uri) = parse_uri(&target) else {
            return Err(TianyanError::invalid_input(format!(
                "reorg: 非法目标 uri：{target}"
            )));
        };
        writer
            .write(MemoryDraft {
                uri: target_uri,
                topic: Some(group.topic.clone()),
                category: category_of(&target),
                content: merged,
                abstract_text,
                facts,
                // 合并产物是聚合结果，不是某一次一手陈述：取演化推断档。
                confidence: 0.6,
                importance: 0.6,
                source: "reorg".to_string(),
            })
            .await?;

        let mut archived_members = Vec::new();
        for member in group.members.iter().skip(1) {
            self.archive_entry(vfs, member).await?;
            archived_members.push(member.clone());
        }
        Ok(MergeDone {
            topic: group.topic.clone(),
            target,
            archived_members,
        })
    }

    /// 软删一条到归档区（可复活）。摘要加标注，便于人看与 `revive_from_archive` 识别。
    async fn archive_entry(
        &self,
        vfs: &Arc<dyn VirtualFileSystem>,
        uri: &str,
    ) -> Result<(), TianyanError> {
        let Some(src) = parse_uri(uri) else {
            return Err(TianyanError::invalid_input(format!(
                "reorg: 非法 uri：{uri}"
            )));
        };
        let Some(dst) = archive_uri(uri) else {
            return Err(TianyanError::invalid_input(format!(
                "reorg: 该命名空间不支持归档：{uri}"
            )));
        };
        if let Ok(abstract_text) = vfs.read_abstract(&src).await {
            // 标注写失败不阻断归档：正文与摘要仍在，只是少了标记。
            let _ = vfs
                .write_abstract(&src, &format!("[已归档: 记忆重整] {abstract_text}"))
                .await;
        }
        vfs.move_entry(&src, &dst).await
    }

    /// 读全部活跃条目（排除归档与运维子域）。
    async fn active_entries(&self) -> Result<Vec<EntryRow>, TianyanError> {
        let conn = self.db.lock().await;
        let mut stmt = conn
            .prepare(
                "SELECT uri, created_at, last_accessed, importance, topic
                   FROM vfs_entries
                  WHERE is_directory = 0
                    AND uri NOT LIKE '%/archive/%'
                    AND uri NOT LIKE '%/_archive/%'
                    AND uri NOT LIKE '%/_history/%'
                    AND uri NOT LIKE 'tianyan://memory/events/evolution_reports/%'
                    AND uri NOT LIKE 'tianyan://memory/events/task_states/%'",
            )
            .map_err(|e| TianyanError::Custom(format!("reorg: 条目查询准备失败：{e}")))?;
        let rows = stmt
            .query_map([], |r| {
                Ok(EntryRow {
                    uri: r.get(0)?,
                    created_at: r.get::<_, Option<String>>(1)?,
                    last_accessed: r.get::<_, Option<String>>(2)?,
                    importance: r.get::<_, f64>(3)? as f32,
                    topic: r.get::<_, Option<String>>(4)?,
                })
            })
            .map_err(|e| TianyanError::Custom(format!("reorg: 条目查询失败：{e}")))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| TianyanError::Custom(format!("reorg: 条目读取失败：{e}")))
    }
}

/// 解析 URI（失败即 `None`，错误信息由调用方补齐）。
fn parse_uri(raw: &str) -> Option<TianyanUri> {
    TianyanUri::parse(raw).ok()
}

/// 从 URI 推断记忆类别（重整只需要它写 L0，不需要精确到子类）。
fn category_of(uri: &str) -> MemoryCategory {
    if uri.contains("/preferences/") {
        MemoryCategory::Preference
    } else if uri.contains("/entities/") {
        MemoryCategory::Entity
    } else if uri.contains("/events/decisions/") {
        MemoryCategory::Decision
    } else if uri.contains("/cases/successful") {
        MemoryCategory::SuccessfulCase
    } else if uri.contains("/cases/") {
        MemoryCategory::FailedCase
    } else if uri.contains("/patterns/") {
        MemoryCategory::Pattern
    } else {
        MemoryCategory::Fact
    }
}

/// 归档目标：`{namespace}/archive/{name}`（agent 归到 `learned/archive`，与其他写入口一致）。
///
/// 归档路径必须落在 `system_paths` / `is_operational_path` 的排除集内，否则归档条目
/// 仍会被检索回上下文——「删了又出现」正是这么来的。
fn archive_uri(uri: &str) -> Option<TianyanUri> {
    let name = uri.rsplit('/').next().filter(|n| !n.is_empty())?;
    // 命名空间与路径段一起定：分成两个 if 链会让 user/memory 两支的路径段完全相同，
    // 既重复又容易漂移（改一处忘另一处）。
    let (namespace, segments) = if uri.starts_with("tianyan://agent/") {
        (
            ContextNamespace::Agent,
            vec![
                "learned".to_string(),
                "archive".to_string(),
                name.to_string(),
            ],
        )
    } else if uri.starts_with("tianyan://user/") {
        (
            ContextNamespace::User,
            vec!["archive".to_string(), name.to_string()],
        )
    } else if uri.starts_with("tianyan://memory/") {
        (
            ContextNamespace::Memory,
            vec!["archive".to_string(), name.to_string()],
        )
    } else {
        return None;
    };
    Some(TianyanUri::new(namespace, segments))
}

/// 把工具名归一到族。同一失败语义的不同写法收拢成一族，否则「同族 ≥2」不成立。
///
/// 实测：`apply_patch` / `apply_edit` / `patch` / `patch_note` 记录的是同一类编辑
/// 失败，`execute_command` 与 `exec_command` 是同一个工具（后者是模型幻觉出的名字）。
fn canonical_rule_family(tool: &str) -> String {
    let family = match tool {
        "apply_patch" | "apply_edit" | "patch" | "patch_note" | "edit_file"
        | "patch_pending_none" => "edit",
        "execute_command" | "exec_command" | "shell" | "command" => "exec",
        "read_file" | "read_command" => "read",
        other => other,
    };
    family.to_string()
}

/// 失败类的合法取值（`FailureClass::slug`，见 `core/src/observability/rule_recorder.rs`）。
const FAILURE_CLASSES: &[&str] = &[
    "other",
    "timeout",
    "conflict",
    "not_found",
    "invalid",
    "permission",
    "logic",
    "system",
];

/// 从规则条目 id 解析出 `(族, 类)`。
///
/// 只认 `rule-{tool}-{class}-{YYYYMMDD}-{HHMMSS}` 形态；`rule-evo-{语义 slug}`
/// 返回 `None`——那是演化写的语义名，没有结构键，不能靠字符串硬凑。
fn parse_rule_key(id: &str) -> Option<(String, String)> {
    let rest = id.strip_prefix("rule-")?;
    // 末段是 `YYYYMMDD-HHMMSS`（日期 8 位 + 时间 6 位）：从右切三段判定，
    // 有它时前面剩 `{tool}-{class}`，没有时整段就是 `{tool}-{class}`。
    let mut tail_parts = rest.rsplitn(3, '-');
    let time = tail_parts.next()?;
    let date = tail_parts.next()?;
    let head = tail_parts.next();
    let has_timestamp = time.len() == 6
        && time.chars().all(|c| c.is_ascii_digit())
        && date.len() == 8
        && date.chars().all(|c| c.is_ascii_digit());
    let (tool, class) = match (has_timestamp, head) {
        (true, Some(head)) => head.rsplit_once('-')?,
        _ => rest.rsplit_once('-')?,
    };
    if !FAILURE_CLASSES.contains(&class) {
        return None;
    }
    // `evo-*` 是语义 slug，不是工具名（`rule-evo-xxx-other` 会被误当成工具）。
    if tool == "evo" || tool.starts_with("evo-") {
        return None;
    }
    Some((canonical_rule_family(tool), class.to_string()))
}

/// 按结构族给规则分组，保留 ≥2 条的组。
fn group_rule_families(rules: &[EntryRow]) -> Vec<RuleFamilyGroup> {
    let mut groups: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for row in rules {
        let name = row
            .uri
            .strip_prefix("tianyan://agent/learned/")
            .unwrap_or(&row.uri);
        let Some(key) = parse_rule_key(name) else {
            continue;
        };
        groups.entry(key).or_default().push(row.uri.clone());
    }
    groups
        .into_iter()
        .filter(|(_, members)| members.len() >= 2)
        .map(|((family, class), members)| RuleFamilyGroup {
            family,
            class,
            members,
        })
        .collect()
}

/// 一条活跃条目的重整视图。
struct EntryRow {
    uri: String,
    created_at: Option<String>,
    last_accessed: Option<String>,
    importance: f32,
    topic: Option<String>,
}

impl EntryRow {
    /// 零命中天数：有访问记录按最后访问算，没有按创建时间算。
    fn zero_hit_days(&self, now: DateTime<Utc>) -> i64 {
        let base = self
            .last_accessed
            .as_deref()
            .and_then(parse_ts)
            .or_else(|| self.created_at.as_deref().and_then(parse_ts))
            .unwrap_or(now);
        (now - base).num_days().max(0)
    }
}

/// 解析库里两种时间格式（`datetime('now')` 的 `YYYY-MM-DD HH:MM:SS` 与 RFC3339）。
fn parse_ts(raw: &str) -> Option<DateTime<Utc>> {
    let raw = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
        return Some(dt.with_timezone(&Utc));
    }
    for fmt in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(raw, fmt) {
            return Some(DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::MockVfs;
    use chrono::Duration;

    async fn reorg() -> MemoryReorg {
        let db = Database::open_in_memory().expect("内存库");
        db.init_schemas().await.expect("schema");
        MemoryReorg::new(db)
    }

    /// 直接插入条目行（模拟库内现状）。
    async fn insert_entry(reorg: &MemoryReorg, uri: &str, created_days_ago: i64, importance: f64) {
        let conn = reorg.db.lock().await;
        let created = (Utc::now() - Duration::days(created_days_ago))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        conn.execute(
            "INSERT INTO vfs_entries (uri, is_directory, abstract_content, importance, created_at)
             VALUES (?1, 0, 'x', ?2, ?3)",
            rusqlite::params![uri, importance, created],
        )
        .unwrap();
    }
    /// 插入带主题键与最后访问时间的条目（主题内冷热判据的输入）。
    ///
    /// `Some(t)` = 近期被命中过（热）；`None` = 从未命中（冷）。
    async fn insert_entry_with_topic_and_access(
        reorg: &MemoryReorg,
        uri: &str,
        topic: &str,
        last_accessed: Option<DateTime<Utc>>,
    ) {
        let conn = reorg.db.lock().await;
        let created = (Utc::now() - Duration::days(5))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        let accessed = last_accessed.map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string());
        conn.execute(
            "INSERT INTO vfs_entries
               (uri, is_directory, abstract_content, importance, created_at, topic, last_accessed)
             VALUES (?1, 0, 'x', 0.5, ?2, ?3, ?4)",
            rusqlite::params![uri, created, topic, accessed],
        )
        .unwrap();
    }

    /// 主题内相对零命中（用户判据 2026-12-09）：同主题有人被命中、它从未命中
    /// → 冷成员进归档候选，**且不依赖容量超限**（fact 上限 80，这里只插 2 条）。
    ///
    /// 判别力：把 `plan.topic_cold` 的计算去掉（或去掉「冷成员进归档候选」那段），
    /// 本用例红——`archive` 里找不到冷条目。
    #[tokio::test]
    async fn test_reorg_archives_cold_member_of_active_topic() {
        let reorg = reorg().await;
        insert_entry_with_topic_and_access(
            &reorg,
            "tianyan://memory/facts/hot-one",
            "定时任务旧实例退役",
            Some(Utc::now() - Duration::hours(2)),
        )
        .await;
        insert_entry_with_topic_and_access(
            &reorg,
            "tianyan://memory/facts/cold-one",
            "定时任务旧实例退役",
            None,
        )
        .await;

        let plan = reorg
            .plan(ReorgLimits::default(), Utc::now())
            .await
            .unwrap();
        assert_eq!(plan.topics.len(), 1, "{plan:?}");
        assert_eq!(
            plan.topic_cold.len(),
            1,
            "应识别出活跃主题里的冷成员: {plan:?}"
        );
        assert_eq!(
            plan.topic_cold[0].cold,
            vec!["tianyan://memory/facts/cold-one".to_string()]
        );
        assert!(
            plan.archive
                .iter()
                .any(|c| c.uri == "tianyan://memory/facts/cold-one"),
            "冷成员必须进归档候选（与容量超限无关）: {plan:?}"
        );
        assert!(
            !plan
                .archive
                .iter()
                .any(|c| c.uri == "tianyan://memory/facts/hot-one"),
            "热成员不该被归档: {plan:?}"
        );
    }

    /// 全冷（主题从没人用）→ 不动：可能是 abstract 写坏了，删了会丢唯一记录。
    ///
    /// 判别力：把 `(!hot.is_empty() && !cold.is_empty())` 里的 `!hot.is_empty()` 去掉，
    /// 本用例红（全冷组也会产出 topic_cold 并进归档）。
    #[tokio::test]
    async fn test_reorg_keeps_all_cold_topic_untouched() {
        let reorg = reorg().await;
        insert_entry_with_topic_and_access(
            &reorg,
            "tianyan://memory/facts/c1",
            "没人用的主题",
            None,
        )
        .await;
        insert_entry_with_topic_and_access(
            &reorg,
            "tianyan://memory/facts/c2",
            "没人用的主题",
            None,
        )
        .await;

        let plan = reorg
            .plan(ReorgLimits::default(), Utc::now())
            .await
            .unwrap();
        assert_eq!(plan.topics.len(), 1, "{plan:?}");
        assert!(
            plan.topic_cold.is_empty(),
            "全冷主题不构成冗余证据: {plan:?}"
        );
        assert!(
            !plan
                .archive
                .iter()
                .any(|c| c.uri.contains("/c1") || c.uri.contains("/c2")),
            "全冷主题的条目不该被归档: {plan:?}"
        );
    }

    /// 插入带主题键的条目（B 路判据的输入）。
    async fn insert_entry_with_topic(reorg: &MemoryReorg, uri: &str, topic: Option<&str>) {
        let conn = reorg.db.lock().await;
        let created = (Utc::now() - Duration::days(5))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        conn.execute(
            "INSERT INTO vfs_entries (uri, is_directory, abstract_content, importance, created_at, topic)
             VALUES (?1, 0, 'x', 0.5, ?2, ?3)",
            rusqlite::params![uri, created, topic],
        )
        .unwrap();
    }

    /// 超限 + 零命中达阈值的事件条目 → 进归档候选。
    #[tokio::test]
    async fn test_reorg_archives_zero_hit_event_entry() {
        let reorg = reorg().await;
        // 上限 60，插 61 条；其中一条 40 天前创建、从未命中
        for i in 0..60 {
            insert_entry(
                &reorg,
                &format!("tianyan://memory/events/decisions/fresh-{i}"),
                1,
                0.5,
            )
            .await;
        }
        insert_entry(&reorg, "tianyan://memory/events/decisions/stale", 40, 0.5).await;

        let plan = reorg
            .plan(ReorgLimits::default(), Utc::now())
            .await
            .unwrap();
        assert_eq!(plan.archive.len(), 1, "{plan:?}");
        assert_eq!(
            plan.archive[0].uri,
            "tianyan://memory/events/decisions/stale"
        );
        assert!(plan.archive[0].zero_hit_days >= 30);
    }

    /// 未达零命中阈值时，即便超限也不归档（超限本身不是判死证据）。
    #[tokio::test]
    async fn test_reorg_keeps_recent_entries_even_when_over_limit() {
        let reorg = reorg().await;
        for i in 0..61 {
            insert_entry(
                &reorg,
                &format!("tianyan://memory/events/decisions/fresh-{i}"),
                2,
                0.5,
            )
            .await;
        }
        let plan = reorg
            .plan(ReorgLimits::default(), Utc::now())
            .await
            .unwrap();
        assert!(
            plan.archive.is_empty(),
            "新鲜条目不得因为超限被归档：{plan:?}"
        );
        // 但超限本身要在报告里可见
        let event = plan
            .per_kind
            .iter()
            .find(|(k, _, _)| *k == EntryKind::Event)
            .copied()
            .expect("应有事件类统计");
        assert_eq!(event.1, 61);
        assert_eq!(event.2, 60);
    }

    /// 约束类永不按频率归档——哪怕它 500 天零命中、且严重超限。
    #[tokio::test]
    async fn test_reorg_never_archives_rule_by_frequency() {
        let reorg = reorg().await;
        for i in 0..50 {
            insert_entry(
                &reorg,
                &format!("tianyan://agent/learned/rule-evo-old-{i}"),
                500,
                0.1,
            )
            .await;
        }
        let plan = reorg
            .plan(ReorgLimits::default(), Utc::now())
            .await
            .unwrap();
        assert!(
            plan.archive.is_empty(),
            "规则不得按频率归档（只能被取代或人确认）：{plan:?}"
        );
        let rule = plan
            .per_kind
            .iter()
            .find(|(k, _, _)| *k == EntryKind::Rule)
            .copied()
            .expect("应有规则类统计");
        assert_eq!(rule.1, 50, "超限要在报告里可见");
        assert_eq!(rule.2, ReorgLimits::default().rule);
    }

    /// 每日变更上限：候选多于 10 条时截断，并记录被截掉的数量。
    #[tokio::test]
    async fn test_reorg_respects_daily_change_limit() {
        let reorg = reorg().await;
        for i in 0..80 {
            insert_entry(
                &reorg,
                &format!("tianyan://memory/events/decisions/stale-{i}"),
                40 + i,
                0.5,
            )
            .await;
        }
        let plan = reorg
            .plan(ReorgLimits::default(), Utc::now())
            .await
            .unwrap();
        assert_eq!(plan.archive.len(), DAILY_CHANGE_LIMIT, "{plan:?}");
        assert!(plan.truncated > 0, "被截掉的数量必须可见：{plan:?}");
    }

    /// 同族规则（工具名归一后同类失败）→ 合并候选。
    ///
    /// 判别力：把 `canonical_rule_family` 里 edit 族的成员拆开，三个不同工具名就不再
    /// 同族，本用例红——这正是修复前「同一失败语义散落三处」的形态。
    #[tokio::test]
    async fn test_reorg_groups_same_rule_family() {
        let reorg = reorg().await;
        for name in [
            "rule-apply_patch-conflict-20261106-025559",
            "rule-apply_edit-conflict-20261114-034902",
            "rule-patch-conflict-20261021-005128",
        ] {
            insert_entry(&reorg, &format!("tianyan://agent/learned/{name}"), 10, 0.5).await;
        }
        let plan = reorg
            .plan(ReorgLimits::default(), Utc::now())
            .await
            .unwrap();
        assert_eq!(plan.rule_families.len(), 1, "{plan:?}");
        assert_eq!(plan.rule_families[0].family, "edit");
        assert_eq!(plan.rule_families[0].class, "conflict");
        assert_eq!(plan.rule_families[0].members.len(), 3);
    }

    /// 同族但不同失败类：不合并（`timeout` 与 `conflict` 是两种教训）。
    #[tokio::test]
    async fn test_reorg_separates_different_failure_classes() {
        let reorg = reorg().await;
        for name in [
            "rule-apply_patch-conflict-20261106-025559",
            "rule-apply_patch-timeout-20261107-020420",
        ] {
            insert_entry(&reorg, &format!("tianyan://agent/learned/{name}"), 10, 0.5).await;
        }
        let plan = reorg
            .plan(ReorgLimits::default(), Utc::now())
            .await
            .unwrap();
        assert!(
            plan.rule_families.is_empty(),
            "不同失败类不得合并：{plan:?}"
        );
    }

    /// 演化写的语义 slug 没有结构键，不进结构族候选（避免 `rule-evo-x-other` 被误聚类）。
    #[tokio::test]
    async fn test_reorg_ignores_semantic_evo_rule_ids() {
        let reorg = reorg().await;
        for name in [
            "rule-evo-check-consumption-before-efficacy",
            "rule-evo-batch-changes-before-packaging",
        ] {
            insert_entry(&reorg, &format!("tianyan://agent/learned/{name}"), 10, 0.5).await;
        }
        let plan = reorg
            .plan(ReorgLimits::default(), Utc::now())
            .await
            .unwrap();
        assert!(
            plan.rule_families.is_empty(),
            "语义 slug 不得进结构族候选：{plan:?}"
        );
    }

    /// 同 topic 声明 → 合并候选（B 路：不依赖 id 形态，语义 slug 也能归组）。
    ///
    /// 判别力：把 `plan()` 里读 `entry.topic` 的那段去掉，本用例红。
    #[tokio::test]
    async fn test_reorg_groups_same_topic_declaration() {
        let reorg = reorg().await;
        for (name, topic) in [
            (
                "rule-evo-scheduled-task-retire-old-instance",
                Some("定时任务旧实例退役"),
            ),
            (
                "rule-evo-retire-old-scheduled-task-instance",
                Some("定时任务旧实例退役"),
            ),
            ("rule-evo-batch-changes-before-packaging", Some("打包节奏")),
        ] {
            insert_entry_with_topic(&reorg, &format!("tianyan://agent/learned/{name}"), topic)
                .await;
        }
        // 未声明的条目不参与分组
        insert_entry_with_topic(&reorg, "tianyan://agent/learned/rule-evo-no-topic", None).await;

        let plan = reorg
            .plan(ReorgLimits::default(), Utc::now())
            .await
            .unwrap();
        assert_eq!(plan.topics.len(), 1, "{plan:?}");
        assert_eq!(plan.topics[0].topic, "定时任务旧实例退役");
        assert_eq!(
            plan.topics[0].members.len(),
            2,
            "同 topic 的两条必须归组，未声明的不入组：{plan:?}"
        );
    }

    /// 每日变更上限（ADR-063 §2.5）：**合并 + 归档合计** ≤ `DAILY_CHANGE_LIMIT`。
    ///
    /// 判别力：旧实现只截 `archive_candidates`、`plan.topics` 无上限 — 12 个主题组
    /// 会全部进 `plan.topics`（12 次合并 + 12 次成员归档 = 24 处变更），第一条断言红。
    #[tokio::test]
    async fn test_reorg_daily_limit_covers_topic_merges() {
        let reorg = reorg().await;
        for g in 0..12 {
            let topic = format!("主题{g}");
            for m in 0..2 {
                insert_entry_with_topic(
                    &reorg,
                    &format!("tianyan://memory/facts/g{g}-{m}"),
                    Some(topic.as_str()),
                )
                .await;
            }
        }
        let plan = reorg
            .plan(ReorgLimits::default(), Utc::now())
            .await
            .unwrap();
        assert_eq!(
            plan.topics.len(),
            DAILY_CHANGE_LIMIT,
            "主题组合并候选也要受每日上限约束：{plan:?}"
        );
        assert!(
            plan.truncated >= 2,
            "被截掉的数量必须可见（合并与归档同一本账）：{plan:?}"
        );
        assert!(
            plan.topics.len() + plan.archive.len() <= DAILY_CHANGE_LIMIT,
            "合并 + 归档合计不得超上限：{plan:?}"
        );
    }

    fn writer_for(db: &Arc<Database>, vfs: &Arc<MockVfs>) -> MemoryWriter {
        MemoryWriter::new(
            vfs.clone() as Arc<dyn VirtualFileSystem>,
            Some(crate::db::FactsRepo::new(db.clone())),
        )
    }

    /// 执行合并：目标正文含两段、成员被归档、事实改指向目标。
    ///
    /// 判别力：把 `merge_group` 里 `repoint_source` 那段去掉，事实断言红——
    /// 合并后旧条目已归档，事实若不改指向就成了悬空来源（I2 对目标不成立）。
    #[tokio::test]
    async fn test_reorg_apply_merges_group_and_repoints_facts() {
        let db = Database::open_in_memory().expect("内存库");
        db.init_schemas().await.expect("schema");
        let reorg = MemoryReorg::new(db.clone());
        let vfs = Arc::new(MockVfs::new());

        let a = TianyanUri::parse("tianyan://memory/facts/a").unwrap();
        let b = TianyanUri::parse("tianyan://memory/facts/b").unwrap();
        vfs.set_content(&a, ContentLevel::Detail, "甲的内容");
        vfs.set_content(&b, ContentLevel::Detail, "乙的内容");
        insert_entry_with_topic(&reorg, a.as_str(), Some("表格输出偏好")).await;
        insert_entry_with_topic(&reorg, b.as_str(), Some("表格输出偏好")).await;

        let facts = crate::db::FactsRepo::new(db.clone());
        facts
            .put("用户", "constraint", "甲", 0.6, a.as_str())
            .await
            .unwrap();
        facts
            .put("用户", "state", "乙", 0.6, b.as_str())
            .await
            .unwrap();

        let plan = reorg
            .plan(ReorgLimits::default(), Utc::now())
            .await
            .unwrap();
        assert_eq!(plan.topics.len(), 1, "{plan:?}");

        let writer = writer_for(&db, &vfs);
        let outcome = reorg
            .apply(&plan, &(vfs.clone() as Arc<dyn VirtualFileSystem>), &writer)
            .await;
        assert_eq!(outcome.merged.len(), 1, "{outcome:?}");
        assert!(outcome.skipped.is_empty(), "{outcome:?}");

        let merged_body = vfs.read_content(&a, ContentLevel::Detail).await.unwrap();
        assert!(merged_body.contains("甲的内容"), "{merged_body}");
        assert!(merged_body.contains("乙的内容"), "{merged_body}");

        // L0 摘要不得以 uri 作首行：`render_abstract` 取正文首行当摘要，若首行是
        // `## 合并自 tianyan://…`，合并产物会拿一串 uri 当语义向量——从此匹配不到任何
        // 查询，等于「合并即失联」（ADR-001 的双层检索从 L0 层就断了）。
        //
        // 判别力：把 `abstract_text` 改回 `String::new()` → 摘要回退成正文首行
        // `# 表格输出偏好`，不含成员内容，第二条断言红。
        let abstract_text = vfs.read_content(&a, ContentLevel::Abstract).await.unwrap();
        assert!(
            !abstract_text.contains("tianyan://"),
            "L0 摘要不得以 uri 作首行：{abstract_text}"
        );
        assert!(
            abstract_text.contains("甲的内容"),
            "L0 摘要必须能区分合并成员（只剩主题等于没摘要）：{abstract_text}"
        );

        let moved = vfs.moved();
        assert!(
            moved
                .iter()
                .any(|(s, d)| s == b.as_str() && d.contains("/archive/")),
            "成员必须被软删到归档区：{moved:?}"
        );
        let after = facts.facts_of(a.as_str()).await.unwrap();
        assert_eq!(after.len(), 2, "两条事实必须都改指向目标：{after:?}");
        assert!(after.iter().all(|f| f.source_uri == a.as_str()));
    }

    /// 可读条目不足 2 条时记 skipped，不影响其它候选。
    #[tokio::test]
    async fn test_reorg_apply_records_skipped_without_aborting() {
        let db = Database::open_in_memory().expect("内存库");
        db.init_schemas().await.expect("schema");
        let reorg = MemoryReorg::new(db.clone());
        let vfs = Arc::new(MockVfs::new());

        // 两条同主题，但 VFS 里没有正文 → 该组无法合并
        insert_entry_with_topic(&reorg, "tianyan://memory/facts/x", Some("无正文主题")).await;
        insert_entry_with_topic(&reorg, "tianyan://memory/facts/y", Some("无正文主题")).await;
        let plan = reorg
            .plan(ReorgLimits::default(), Utc::now())
            .await
            .unwrap();
        assert_eq!(plan.topics.len(), 1, "{plan:?}");

        let writer = writer_for(&db, &vfs);
        let outcome = reorg
            .apply(&plan, &(vfs.clone() as Arc<dyn VirtualFileSystem>), &writer)
            .await;
        assert!(outcome.merged.is_empty());
        assert_eq!(outcome.skipped.len(), 1, "{outcome:?}");
        assert!(outcome.skipped[0].1.contains("合并失败"), "{outcome:?}");
    }

    /// 归档候选被真正移走（软删，可复活）。
    #[tokio::test]
    async fn test_reorg_apply_archives_candidate() {
        let db = Database::open_in_memory().expect("内存库");
        db.init_schemas().await.expect("schema");
        let reorg = MemoryReorg::new(db.clone());
        let vfs = Arc::new(MockVfs::new());

        for i in 0..60 {
            insert_entry(
                &reorg,
                &format!("tianyan://memory/events/decisions/fresh-{i}"),
                1,
                0.5,
            )
            .await;
        }
        insert_entry(&reorg, "tianyan://memory/events/decisions/stale", 40, 0.5).await;

        let plan = reorg
            .plan(ReorgLimits::default(), Utc::now())
            .await
            .unwrap();
        assert_eq!(plan.archive.len(), 1, "{plan:?}");

        let writer = writer_for(&db, &vfs);
        let outcome = reorg
            .apply(&plan, &(vfs.clone() as Arc<dyn VirtualFileSystem>), &writer)
            .await;
        assert_eq!(outcome.archived.len(), 1, "{outcome:?}");
        assert!(
            vfs.moved()
                .iter()
                .any(|(s, d)| s.ends_with("decisions/stale") && d.ends_with("archive/stale")),
            "{:?}",
            vfs.moved()
        );
    }
}
