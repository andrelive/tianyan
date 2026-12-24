//! 记忆写入契约（ADR-062 §2.2）。
//!
//! 本模块只做一件事：把「一条记忆 = 正文 + 至少一条结构化事实」这个形状固化成**一个**
//! 写入函数，供演化任务、实时规则记录与即时工具共用。此前三处写入各拼各的正文与摘要，
//! 结构信息因此永远靠摘要任务事后反抽（ADR-059 的短条目缺口）。
//!
//! ## 与 VFS 的关系
//!
//! 正文与 L0 摘要仍经 [`VirtualFileSystem`] 写（内容只能走 VFS，硬约束）；事实经
//! [`FactsRepo`] 写（`vfs_facts` 是派生索引，可直接用共享的 `Database` 连接）。
//! 两条路在同一个函数里合成一次写入，调用方不需要知道这个分工。

pub mod candidate;
pub mod entity;
pub mod normalize;
pub mod ontology;
pub mod reorg;
pub mod review;
pub mod writer;

pub use candidate::{
    clear_predicate_candidate, list_predicate_candidates, record_predicate_candidate,
    PredicateCandidate,
};
pub use entity::{
    ensure_entity_on, normalize_entity_id, normalize_fact_subjects, SubjectNormalizeOutcome,
};
pub use normalize::{normalize_fact_predicates, NormalizeOutcome};
pub use ontology::{
    aliases_uri, all_relation_ids, all_relations, clear_dynamic_aliases, clear_dynamic_ontology,
    dynamic_alias_count, dynamic_relation_count, is_valid_relation_id, learn_relation_aliases,
    learn_relations, relation_by_id, relations_uri, reload_dynamic_relations, reload_ontology,
    reload_relation_aliases, resolve_relation, MAX_DYNAMIC_ALIASES, MAX_DYNAMIC_RELATIONS,
};
pub use reorg::{
    ArchiveCandidate, EntryKind, MemoryReorg, MergeDone, ReorgLimits, ReorgOutcome, ReorgPlan,
    RuleFamilyGroup, TopicGroup, DAILY_CHANGE_LIMIT,
};
pub use review::{ChangedEntry, MemoryReview};
pub use writer::{MemoryDraft, MemoryWriter, NewFact, WriteOutcome};
