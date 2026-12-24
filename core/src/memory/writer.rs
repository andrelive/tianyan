//! 记忆写入器（ADR-062 §2.2）。
//!
//! 一次写入做四件事，顺序不可交换：
//!
//! 1. 写正文（含事实声明块，供 I2「记忆有据」反查）；
//! 2. 写 L0 摘要（检索命中的依据，也是向量化的输入）；
//! 3. 逐条 `put` 事实并维护取代链（§2.3 状态机）；
//! 4. 立即重建向量——否则条目要等摘要任务（6 小时一轮）才可被检索，
//!    闭环的「写入即可见」在这一步断掉。
//!
//! 第 4 步失败不阻断写入（正文与事实已经落库），只告警：摘要任务会补。

use std::sync::Arc;

use crate::common::error::Result;
use crate::common::types::{MemoryCategory, TianyanUri};
use crate::db::{FactsRepo, PutOutcome};
use crate::vfs::VirtualFileSystem;

/// 一条待写入的结构化事实。
///
/// `subject` 必须能对应到一个实体（`vfs_entities`），`predicate` 是关系名，
/// `object` 是值。三者的归一化口径由调用方保证：本模块不做别名传播与向量聚类
/// （与 ADR-059 的实体消解取舍一致，宁可漏合并，不错误合并）。
///
/// `predicate` 取记忆本体 v0 的关系 id 或中文别名（见 [`super::resolve_relation`]）：
/// 写入时归一为规范 id；词表外的谓词原样保留（入口侧——`remember` / 演化任务——
/// 负责拒收）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewFact {
    /// 主体。
    pub subject: String,
    /// 谓词（关系词表 id 或中文别名）。
    pub predicate: String,
    /// 客体。
    pub object: String,
}

/// 一次记忆写入的请求。
#[derive(Debug, Clone)]
pub struct MemoryDraft {
    /// 目标条目（由调用方定：语义 id + 类别落位）。
    pub uri: TianyanUri,
    /// 主题键：这条记忆**讲什么**（ADR-063 §8 的 B 路）。
    ///
    /// 与 `facts` 的区别：facts 是条目主张的实体关系（「用户｜偏好输出｜表格」），
    /// topic 是条目本身的主题（「表格输出偏好」）。重整靠 `topic` 判「同主题」，
    /// 靠 facts 判「同一条事实」。`None` = 未声明，该条目不参与主题合并。
    pub topic: Option<String>,
    /// 类别（写进 L0，也决定默认落位）。
    pub category: MemoryCategory,
    /// 正文（L2）。
    pub content: String,
    /// L0 摘要首行。空串时取正文首行。
    pub abstract_text: String,
    /// 结构化事实。空 = 本次不产结构（过渡期允许，见模块文档）。
    pub facts: Vec<NewFact>,
    /// 置信度：用户口述 1.0 / 演化推断 0.6 / 模型自述 0.4。
    pub confidence: f32,
    /// 重要性（0.0 到 1.0），进 L0 与检索排序。
    pub importance: f32,
    /// 来源标识（`evolution` / `session` / `rule_recorder` / `manual`）。
    pub source: String,
}

/// 写入结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteOutcome {
    /// 被本次写入取代的旧事实条数（>0 说明改了既有结论，值得告知用户）。
    pub superseded: usize,
    /// 主事实所属主题的现存活值条目。`Some(uri)` 且不是自己 = 同主题另有一条记忆
    /// （调用方据此决定合并还是保留，本模块不强制）。
    pub topic_owner: Option<String>,
    /// 实际写入的事实条数。
    pub facts_written: usize,
    /// 向量是否重建成功（`false` = 等摘要任务补齐，该条目暂时检索不到）。
    pub vector_indexed: bool,
}

/// 记忆写入器。
#[derive(Clone)]
pub struct MemoryWriter {
    vfs: Arc<dyn VirtualFileSystem>,
    /// `None` = 未注入结构化存储：只写正文与摘要，不产事实、不做取代判定。
    facts: Option<FactsRepo>,
}

impl MemoryWriter {
    /// 创建写入器。
    pub fn new(vfs: Arc<dyn VirtualFileSystem>, facts: Option<FactsRepo>) -> Self {
        Self { vfs, facts }
    }

    /// 按契约写入一条记忆。
    ///
    /// 降级语义（都可观测，不静默）：
    ///
    /// - 未注入结构化存储 → 只写正文，`warn!` 一次；
    /// - 事实为空 → 正文照写，`warn!` 一次（过渡期：演化提示词还没要求声明事实）；
    /// - 向量重建失败 → 正文与事实照写，`warn!` 一次（摘要任务会补）。
    pub async fn write(&self, draft: MemoryDraft) -> Result<WriteOutcome> {
        let abstract_text = render_abstract(&draft);
        let body = render_body(&draft);

        if let Some(parent) = draft.uri.parent() {
            if !self.vfs.exists(&parent).await? {
                self.vfs.create_directory(&parent).await?;
            }
        }
        // 先正文后摘要：摘要写失败时正文仍在，下轮摘要任务能补；反过来则会留下
        // 「有摘要、无正文」的空壳条目（检索命中后读不出内容）。
        self.vfs.write_content(&draft.uri, &body).await?;
        self.vfs.write_abstract(&draft.uri, &abstract_text).await?;

        // 属性落库（重要性 / 主题键）：ADR-062 §2.2。正文与摘要只承载可读内容，
        // 排序与合并依据必须进结构化列——此前 `importance` 只写进 L0 文本，列里恒为
        // 默认值（实测记忆页 131 条清一色 0.50 就是这个缺口）。
        let attributes = crate::vfs::EntryAttributes {
            importance: Some(draft.importance.clamp(0.0, 1.0)),
            topic: draft.topic.clone(),
        };
        if let Err(e) = self.vfs.set_attributes(&draft.uri, &attributes).await {
            tracing::warn!(
                error = %e,
                uri = %draft.uri,
                "条目属性写入失败：重要性/主题键不落库，排序与同主题合并会退化"
            );
        }

        let mut superseded = 0usize;
        let mut facts_written = 0usize;
        let mut topic_owner = None;
        match self.facts.as_ref() {
            None => {
                tracing::warn!(
                    uri = %draft.uri,
                    "记忆写入未注入结构化存储：只写正文，同主题单活值不成立"
                );
            }
            Some(facts) => {
                if draft.facts.is_empty() {
                    tracing::warn!(
                        uri = %draft.uri,
                        "记忆写入未声明事实：正文已落库，但不参与结构层与主题唯一性判断"
                    );
                }
                for fact in &draft.facts {
                    let predicate = canonical_predicate(&fact.predicate);
                    match facts
                        .put(
                            &fact.subject,
                            &predicate,
                            &fact.object,
                            draft.confidence,
                            draft.uri.as_str(),
                        )
                        .await
                    {
                        Ok(PutOutcome::Superseded { replaced }) => {
                            superseded += replaced;
                            facts_written += 1;
                        }
                        Ok(_) => facts_written += 1,
                        Err(e) => {
                            // 单条事实失败不影响其余：正文与其它事实已经有效。
                            tracing::warn!(
                                error = %e,
                                uri = %draft.uri,
                                subject = %fact.subject,
                                "事实写入失败（跳过该条）"
                            );
                        }
                    }
                }
                if let Some(first) = draft.facts.first() {
                    let first_predicate = canonical_predicate(&first.predicate);
                    let first_subject = super::normalize_entity_id(&first.subject);
                    topic_owner = facts
                        .topic_owner(&first_subject, &first_predicate)
                        .await
                        .ok()
                        .flatten();
                }
            }
        }

        // 写入后立即重建向量：ADR-062 §3 的「写入到可检索」段。L1 用 L0 顶替
        // （概览还没有；摘要任务后续会用真正的 L1 覆盖）。
        let vector_indexed = match self
            .vfs
            .update_summary_vectors(&draft.uri, &abstract_text, &abstract_text)
            .await
        {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    uri = %draft.uri,
                    "写入后建向量失败：该条目要等摘要任务补齐才可检索"
                );
                false
            }
        };

        Ok(WriteOutcome {
            superseded,
            topic_owner,
            facts_written,
            vector_indexed,
        })
    }
}

/// 渲染正文：原内容 + 事实声明块。
///
/// 事实写进正文而不是只落库，是为了让 I2（记忆有据）能用 SQL 反查，也让人在
/// 前端读条目时看得见「这条记忆主张了什么」。
fn render_body(draft: &MemoryDraft) -> String {
    let mut body = draft.content.trim_end().to_string();
    if draft.facts.is_empty() {
        return body;
    }
    body.push_str("\n\n---\n## 结构化事实\n");
    for fact in &draft.facts {
        body.push_str(&format!(
            "- {}｜{}｜{}（置信度 {:.1}）\n",
            fact.subject,
            display_predicate(&fact.predicate),
            fact.object,
            draft.confidence
        ));
    }
    body.push_str(&format!("\n来源: {}\n", draft.source));
    body
}

/// 谓词归一：词表 id / 中文别名 → 规范 id；词表外的谓词原样保留（由入口层决定拒收）。
fn canonical_predicate(raw: &str) -> String {
    super::resolve_relation(raw)
        .map(|r| r.id)
        .unwrap_or_else(|| raw.trim().to_string())
}

/// 正文事实块的谓词展示：词表内给 `id（中文）`，词表外原样。
fn display_predicate(raw: &str) -> String {
    match super::resolve_relation(raw) {
        Some(r) => format!("{}（{}）", r.id, r.label),
        None => raw.to_string(),
    }
}

/// 渲染 L0 摘要首行。
///
/// 形态与既有演化条目一致（`内容 | 重要性 | 类别 | 来源`），因为检索门槛与排序
/// 都按摘要文本算，换形态会让老条目的分数分布不可比。
fn render_abstract(draft: &MemoryDraft) -> String {
    let head = draft
        .abstract_text
        .lines()
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| first_line_truncated(&draft.content, 200));
    format!(
        "{} | 重要性: {:.2} | 类别: {} | 来源: {}",
        head, draft.importance, draft.category, draft.source
    )
}

/// 取正文首个非空行并截断（`limit` 为字符数）。
fn first_line_truncated(text: &str, limit: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    if line.chars().count() <= limit {
        return line.to_string();
    }
    let mut out: String = line.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Database;
    use crate::test_utils::MockVfs;

    async fn writer_with_facts() -> (MemoryWriter, Arc<MockVfs>) {
        let vfs = Arc::new(MockVfs::new());
        let db = Database::open_in_memory().expect("内存库");
        db.init_schemas().await.expect("schema");
        let writer = MemoryWriter::new(
            vfs.clone() as Arc<dyn VirtualFileSystem>,
            Some(FactsRepo::new(db)),
        );
        (writer, vfs)
    }

    fn draft(uri: &str, facts: Vec<NewFact>) -> MemoryDraft {
        MemoryDraft {
            uri: TianyanUri::parse(uri).expect("合法 uri"),
            topic: Some("表格输出偏好".to_string()),
            category: MemoryCategory::Fact,
            content: "用户偏好表格输出".to_string(),
            abstract_text: String::new(),
            facts,
            confidence: 0.6,
            importance: 0.7,
            source: "evolution".to_string(),
        }
    }

    /// 写入正文与摘要，L0 带类别与来源（检索门槛按摘要文本算）。
    #[tokio::test]
    async fn test_write_persists_body_and_abstract() {
        let (writer, vfs) = writer_with_facts().await;
        let outcome = writer
            .write(draft(
                "tianyan://memory/facts/a",
                vec![NewFact {
                    subject: "用户".to_string(),
                    predicate: "偏好输出".to_string(),
                    object: "表格".to_string(),
                }],
            ))
            .await
            .expect("写入成功");
        assert_eq!(outcome.facts_written, 1);
        assert_eq!(outcome.superseded, 0);
        assert!(outcome.vector_indexed, "写入后必须立刻建向量");

        let abstract_text = vfs
            .read_abstract(&TianyanUri::parse("tianyan://memory/facts/a").unwrap())
            .await
            .unwrap();
        assert!(abstract_text.contains("类别: fact"), "{abstract_text}");
        assert!(abstract_text.contains("来源: evolution"), "{abstract_text}");
        let body = vfs
            .read_content(
                &TianyanUri::parse("tianyan://memory/facts/a").unwrap(),
                crate::common::types::ContentLevel::Detail,
            )
            .await
            .unwrap();
        assert!(
            body.contains("## 结构化事实"),
            "正文必须带事实声明块：{body}"
        );
        assert!(
            body.contains("用户｜preference（偏好）｜表格"),
            "词表内谓词归一并带中文标签：{body}"
        );
    }

    /// 同主题换结论：旧值被取代，`superseded` 计数上报（调用方据此提示用户）。
    #[tokio::test]
    async fn test_write_supersedes_older_value_on_higher_confidence() {
        let (writer, _vfs) = writer_with_facts().await;
        writer
            .write(draft(
                "tianyan://memory/facts/a",
                vec![NewFact {
                    subject: "用户".to_string(),
                    predicate: "definition".to_string(),
                    object: "表格".to_string(),
                }],
            ))
            .await
            .unwrap();

        let mut second = draft(
            "tianyan://user/preferences/b",
            vec![NewFact {
                subject: "用户".to_string(),
                predicate: "definition".to_string(),
                object: "散文".to_string(),
            }],
        );
        second.confidence = 0.9;
        let outcome = writer.write(second).await.unwrap();
        assert_eq!(outcome.superseded, 1, "高置信必须取代旧值");
        assert_eq!(
            outcome.topic_owner.as_deref(),
            Some("tianyan://user/preferences/b"),
            "主题归属切到新条目"
        );
    }

    /// 多值关系（本体 v0）：两条 constraint 并存，不互相取代。
    #[tokio::test]
    async fn test_write_multi_valued_relation_keeps_previous_value() {
        let (writer, _vfs) = writer_with_facts().await;
        writer
            .write(draft(
                "tianyan://memory/facts/m1",
                vec![NewFact {
                    subject: "用户".to_string(),
                    predicate: "constraint".to_string(),
                    object: "不要假设方案已经定型".to_string(),
                }],
            ))
            .await
            .unwrap();
        let outcome = writer
            .write(draft(
                "tianyan://memory/facts/m2",
                vec![NewFact {
                    subject: "用户".to_string(),
                    predicate: "constraint".to_string(),
                    object: "先用自己的话重述问题".to_string(),
                }],
            ))
            .await
            .unwrap();
        assert_eq!(outcome.facts_written, 1);
        assert_eq!(outcome.superseded, 0, "多值关系不互相取代");
    }

    /// 没有事实时正文照写，但 `facts_written` 为 0（调用方可据此观测降级）。
    #[tokio::test]
    async fn test_write_without_facts_still_persists_body() {
        let (writer, vfs) = writer_with_facts().await;
        let outcome = writer
            .write(draft("tianyan://memory/facts/c", vec![]))
            .await
            .unwrap();
        assert_eq!(outcome.facts_written, 0);
        assert!(outcome.topic_owner.is_none());
        let body = vfs
            .read_content(
                &TianyanUri::parse("tianyan://memory/facts/c").unwrap(),
                crate::common::types::ContentLevel::Detail,
            )
            .await
            .unwrap();
        assert!(body.contains("用户偏好表格输出"), "{body}");
    }
}
