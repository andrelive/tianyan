//! 事实谓词的自动归并（记忆本体 v0）。
//!
//! 把 `vfs_facts.predicate` 从自由文本归并到 16 个受控关系（[`crate::common::types::MemoryRelation`]）：
//!
//! 1. **分类**：`MemoryRelation`（id / 中文别名）→ [`MANUAL`]（2026-12-22 实验：top 200
//!    谓词由模型逐条判定，含判「无」的 `None`）→ 长尾正则（[`REGEX`]）→ 未归类。
//! 2. **未归类行删除**（它们是名词短语 / 句子碎片，不是谓词）。
//! 3. **归并后唯一索引冲突**（`uq_facts_value(subject,predicate,object,source_uri)`）：
//!    同组保留 (confidence 高、id 小) 一行，其余删除。
//! 4. **单值关系多活值**（definition / purpose / location / source）：保留
//!    (confidence 高、id 小) 一条 `active`，其余置 `superseded`（`superseded_by` 指向保留行）。
//!
//! 幂等：全库已是 v0 id 时只做一次 COUNT 查询即返回（[`NormalizeOutcome::changed`] 为 false）。
//!
//! ## 触发点
//!
//! - **服务启动**：`AppState::spawn_fact_predicate_normalize`（历史用户升级后零操作）；
//! - **每日演化任务**：`collect_reorg_plan` 开头（兜底，防再崩坏）。
//!
//! 写入侧闸门（`remember` 词表外拒收、演化任务词表外跳过、`MemoryWriter` 别名归一）在
//! `docs/architecture/memory-ontology.md` §7 第一批；本模块负责**存量与漏网**的归并。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use crate::common::error::{Result, TianyanError};
use crate::db::Database;

/// 一次归并的结果统计。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct NormalizeOutcome {
    /// 扫到的 `vfs_facts` 行数。
    pub total: usize,
    /// 可归入词表的行数（含已是 v0 id 的）。
    pub mapped: usize,
    /// 未归类（已删）的行数。
    pub unmapped: usize,
    /// 实际删除的行数（未归类 + 唯一索引冲突重复行）。
    pub deleted: usize,
    /// `predicate` 被改写的行数。
    pub rewritten: usize,
    /// 单值关系多活值被置 `superseded` 的行数。
    pub superseded: usize,
}

impl NormalizeOutcome {
    /// 是否有实际改动（false = 全库已合规，空操作返回）。
    pub fn changed(&self) -> bool {
        self.deleted > 0 || self.rewritten > 0 || self.superseded > 0
    }
}

struct Row {
    id: i64,
    subject: String,
    predicate: String,
    object: String,
    source_uri: String,
    confidence: f64,
    state: String,
}

/// 关系 id 的 SQL `IN` 列表（内置 16 + 动态关系；`'constraint','preference',…`）。
fn v0_ids_sql() -> String {
    crate::memory::all_relation_ids()
        .iter()
        .map(|id| format!("'{id}'"))
        .collect::<Vec<_>>()
        .join(",")
}

/// 把 `vfs_facts.predicate` 归并到记忆本体 v0 的 16 个关系（幂等，单事务）。
pub async fn normalize_fact_predicates(db: &Arc<Database>) -> Result<NormalizeOutcome> {
    // 快路径：没有非词表谓词 → 只付一次 COUNT，直接返回。
    {
        let conn = db.lock().await;
        let non_v0: i64 = conn
            .query_row(
                &format!(
                    "SELECT COUNT(*) FROM vfs_facts WHERE predicate NOT IN ({})",
                    v0_ids_sql()
                ),
                [],
                |r| r.get(0),
            )
            .map_err(|e| TianyanError::Custom(format!("memory: 谓词归并统计失败：{e}")))?;
        if non_v0 == 0 {
            return Ok(NormalizeOutcome::default());
        }
    }

    let mut conn = db.lock().await;

    let mut rows: Vec<Row> = Vec::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT id, subject, predicate, object, source_uri, confidence, state \
                   FROM vfs_facts ORDER BY id",
            )
            .map_err(|e| TianyanError::Custom(format!("memory: 谓词归并查询准备失败：{e}")))?;
        let it = stmt
            .query_map([], |r| {
                Ok(Row {
                    id: r.get(0)?,
                    subject: r.get(1)?,
                    predicate: r.get(2)?,
                    object: r.get(3)?,
                    source_uri: r.get(4)?,
                    confidence: r.get(5)?,
                    state: r.get(6)?,
                })
            })
            .map_err(|e| TianyanError::Custom(format!("memory: 谓词归并查询失败：{e}")))?;
        for x in it {
            rows.push(
                x.map_err(|e| TianyanError::Custom(format!("memory: 谓词归并读行失败：{e}")))?,
            );
        }
    }

    let newpred: Vec<Option<String>> = rows.iter().map(|r| classify(&r.predicate)).collect();
    let total = rows.len();
    let mapped = newpred.iter().filter(|x| x.is_some()).count();
    let unmapped = total - mapped;

    let unmapped_ids: Vec<i64> = rows
        .iter()
        .zip(&newpred)
        .filter(|(_, c)| c.is_none())
        .map(|(r, _)| r.id)
        .collect();
    let unmapped_set: HashSet<i64> = unmapped_ids.iter().copied().collect();

    // 唯一索引冲突（归并后同 key 多行）→ 保留 (confidence 高, id 小)
    let mut groups: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, r) in rows.iter().enumerate() {
        if let Some(np) = newpred[i].as_deref() {
            let key = format!(
                "{}\u{1}{}\u{1}{}\u{1}{}",
                r.subject, np, r.object, r.source_uri
            );
            groups.entry(key).or_default().push(i);
        }
    }
    let mut dup_ids: Vec<i64> = Vec::new();
    for idxs in groups.values() {
        if idxs.len() < 2 {
            continue;
        }
        let mut v = idxs.clone();
        v.sort_by(|&a, &b| {
            rows[b]
                .confidence
                .partial_cmp(&rows[a].confidence)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(rows[a].id.cmp(&rows[b].id))
        });
        for &i in &v[1..] {
            dup_ids.push(rows[i].id);
        }
    }
    let dup_set: HashSet<i64> = dup_ids.iter().copied().collect();

    // 单值关系多活值（归并后）→ 保留 (confidence 高, id 小) 一条 active，其余 superseded
    let mut single_groups: HashMap<(String, String), Vec<usize>> = HashMap::new();
    for (i, r) in rows.iter().enumerate() {
        let Some(np) = newpred[i].as_deref() else {
            continue;
        };
        if r.state != "active" {
            continue;
        }
        if !crate::memory::relation_by_id(np)
            .map(|x| x.single)
            .unwrap_or(false)
        {
            continue;
        }
        if dup_set.contains(&r.id) {
            continue;
        }
        single_groups
            .entry((r.subject.clone(), np.to_string()))
            .or_default()
            .push(i);
    }
    let mut superseded: Vec<(i64, i64)> = Vec::new(); // (row id, keep id)
    for idxs in single_groups.values() {
        if idxs.len() < 2 {
            continue;
        }
        let mut v = idxs.clone();
        v.sort_by(|&a, &b| {
            rows[b]
                .confidence
                .partial_cmp(&rows[a].confidence)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(rows[a].id.cmp(&rows[b].id))
        });
        let keep = rows[v[0]].id;
        for &i in &v[1..] {
            superseded.push((rows[i].id, keep));
        }
    }

    let updates: Vec<(i64, String)> = rows
        .iter()
        .enumerate()
        .filter(|(i, r)| matches!(newpred[*i].as_deref(), Some(np) if np != r.predicate.as_str()))
        .filter(|(_, r)| !dup_set.contains(&r.id) && !unmapped_set.contains(&r.id))
        .map(|(i, r)| (r.id, newpred[i].clone().unwrap_or_default()))
        .collect();

    let tx = conn
        .transaction()
        .map_err(|e| TianyanError::Custom(format!("memory: 谓词归并事务开启失败：{e}")))?;
    let mut deleted = 0usize;
    for id in &unmapped_ids {
        deleted += tx
            .execute("DELETE FROM vfs_facts WHERE id = ?1", (*id,))
            .map_err(|e| TianyanError::Custom(format!("memory: 删未归类行失败：{e}")))?;
    }
    for id in &dup_ids {
        deleted += tx
            .execute("DELETE FROM vfs_facts WHERE id = ?1", (*id,))
            .map_err(|e| TianyanError::Custom(format!("memory: 删重复行失败：{e}")))?;
    }
    for (id, np) in &updates {
        tx.execute(
            "UPDATE vfs_facts SET predicate = ?1, updated_at = datetime('now') WHERE id = ?2",
            (np.as_str(), *id),
        )
        .map_err(|e| TianyanError::Custom(format!("memory: 改写 predicate 失败：{e}")))?;
    }
    for (id, keep) in &superseded {
        tx.execute(
            "UPDATE vfs_facts SET state = 'superseded', superseded_by = ?1, \
                    updated_at = datetime('now') WHERE id = ?2",
            (*keep, *id),
        )
        .map_err(|e| TianyanError::Custom(format!("memory: 标记 superseded 失败：{e}")))?;
    }
    tx.commit()
        .map_err(|e| TianyanError::Custom(format!("memory: 谓词归并提交失败：{e}")))?;

    Ok(NormalizeOutcome {
        total,
        mapped,
        unmapped,
        deleted,
        rewritten: updates.len(),
        superseded: superseded.len(),
    })
}

/// 分类：predicate → 规范关系 id（`None` = 未归类）。
fn classify(predicate: &str) -> Option<String> {
    if let Some(d) = crate::memory::resolve_relation(predicate) {
        return Some(d.id);
    }
    if let Some((_, v)) = MANUAL.iter().find(|(k, _)| *k == predicate) {
        return v.map(str::to_string);
    }
    auto(predicate).map(str::to_string)
}

/// 长尾正则粗归（顺序即优先级，首命中）。
fn auto(p: &str) -> Option<&'static str> {
    for (id, pat) in REGEX {
        if pat_match(pat, p) {
            return Some(id);
        }
    }
    None
}

/// 极简模式匹配：按 `|` 拆开，`^x` 前缀 / `x$` 后缀 / 其余子串。
fn pat_match(pattern: &str, text: &str) -> bool {
    for alt in pattern.split('|') {
        if alt.is_empty() {
            continue;
        }
        let hit = if let Some(rest) = alt.strip_prefix('^') {
            text.starts_with(rest)
        } else if let Some(rest) = alt.strip_suffix('$') {
            text.ends_with(rest)
        } else {
            text.contains(alt)
        };
        if hit {
            return true;
        }
    }
    false
}

// ── top 200 谓词的模型逐条判定（2026-12-22 实验）──────────────────────
const MANUAL: &[(&str, Option<&str>)] = &[
    ("要求", Some("constraint")),
    ("约束", Some("constraint")),
    ("做法", Some("method")),
    ("为", Some("definition")),
    ("是", Some("definition")),
    ("处理方式", Some("method")),
    ("结果", Some("result")),
    ("状态", Some("state")),
    ("必须", Some("constraint")),
    ("应", Some("constraint")),
    ("应使用", Some("constraint")),
    ("用途", Some("purpose")),
    ("作用", Some("purpose")),
    ("行为", None),
    ("目标版本", Some("goal")),
    ("导致", Some("cause")),
    ("后果", Some("result")),
    ("错误", Some("cause")),
    ("采用", Some("decision")),
    ("需要", Some("constraint")),
    ("取值", Some("state")),
    ("结论", Some("decision")),
    ("包括", None),
    ("包含", None),
    ("前提", Some("constraint")),
    ("requires", Some("depends_on")),
    ("职责", Some("purpose")),
    ("限制", Some("constraint")),
    ("累计次数", Some("state")),
    ("is", Some("definition")),
    ("使用", Some("method")),
    ("20日超额", Some("attribute")),
    ("定位", Some("purpose")),
    ("处理", Some("method")),
    ("含义", Some("definition")),
    ("返回", None),
    ("规则", Some("constraint")),
    ("累计失败次数", Some("state")),
    ("处理要求", Some("constraint")),
    ("默认值", Some("attribute")),
    ("属于", Some("definition")),
    ("须", Some("constraint")),
    ("禁止", Some("constraint")),
    ("根因", Some("cause")),
    ("效果", Some("result")),
    ("执行结果", Some("result")),
    ("影响", Some("result")),
    ("定义", Some("definition")),
    ("修法", Some("method")),
    ("负责", Some("purpose")),
    ("目标", Some("goal")),
    ("最近发生", Some("state")),
    ("性质", Some("definition")),
    ("应先", Some("constraint")),
    ("定义为", Some("definition")),
    ("处置", Some("method")),
    ("处理原则", Some("constraint")),
    ("判定", Some("definition")),
    ("不等于", Some("definition")),
    ("targets", Some("goal")),
    ("适用范围", Some("constraint")),
    ("退出码", Some("attribute")),
    ("语义", Some("definition")),
    ("触发条件", Some("constraint")),
    ("等于", Some("definition")),
    ("用于", Some("purpose")),
    ("特性", Some("attribute")),
    ("来源", Some("source")),
    ("最近失败时间", Some("state")),
    ("时间", Some("state")),
    ("支持", Some("attribute")),
    ("必须包含", Some("constraint")),
    ("应为", Some("constraint")),
    ("实现方式", Some("method")),
    ("参数", Some("attribute")),
    ("依赖", Some("depends_on")),
    ("has", Some("attribute")),
    ("are", Some("definition")),
    ("验收要求", Some("constraint")),
    ("须区分", Some("constraint")),
    ("顺序", Some("method")),
    ("选择", Some("decision")),
    ("适用场景", Some("constraint")),
    ("适用于", Some("constraint")),
    ("读取", Some("method")),
    ("触发", Some("method")),
    ("表示", Some("definition")),
    ("步骤", Some("method")),
    ("构成", Some("definition")),
    ("最近发生时间", Some("state")),
    ("提供", Some("method")),
    ("执行失败原因", Some("cause")),
    ("形态", Some("attribute")),
    ("归属", Some("location")),
    ("应保留", Some("constraint")),
    ("前置条件", Some("constraint")),
    ("判据", Some("constraint")),
    ("公式", Some("definition")),
    ("使用约束", Some("constraint")),
    ("会", None),
    ("优先级", Some("constraint")),
    ("不执行", Some("constraint")),
    ("uses", Some("method")),
    ("constraint", Some("constraint")),
    ("首要做法", Some("method")),
    ("配置", Some("attribute")),
    ("退出条件", Some("constraint")),
    ("近30天调用与失败", Some("state")),
    ("边界", Some("constraint")),
    ("输出", Some("result")),
    ("角色", Some("definition")),
    ("覆盖", Some("attribute")),
    ("表现", Some("state")),
    ("落地要求", Some("constraint")),
    ("组成", Some("definition")),
    ("纪律", Some("constraint")),
    ("特征", Some("attribute")),
    ("版本", Some("attribute")),
    ("检查要求", Some("constraint")),
    ("检查", Some("method")),
    ("条件→做法", Some("method")),
    ("最近失败原因", Some("cause")),
    ("放置位置", Some("location")),
    ("指出", None),
    ("执行时机", Some("method")),
    ("执行方式", Some("method")),
    ("建议", Some("method")),
    ("应给", Some("constraint")),
    ("应对方式", Some("method")),
    ("应先做", Some("constraint")),
    ("应保持", Some("constraint")),
    ("应优先", Some("constraint")),
    ("差异统计", Some("state")),
    ("审查对象", None),
    ("实现", Some("method")),
    ("存放位置", Some("location")),
    ("存储", Some("location")),
    ("失败原因", Some("cause")),
    ("大小上限", Some("constraint")),
    ("处理顺序", Some("method")),
    ("只运行", Some("constraint")),
    ("区别", Some("definition")),
    ("功能", Some("purpose")),
    ("前置要求", Some("constraint")),
    ("写入", Some("method")),
    ("共享方式", Some("method")),
    ("允许", Some("constraint")),
    ("修复方式", Some("method")),
    ("依据", Some("source")),
    ("位于", Some("location")),
    ("代价", Some("result")),
    ("为空时", None),
    ("不是", Some("definition")),
    ("上限", Some("constraint")),
    ("path", Some("location")),
    ("means", Some("definition")),
    ("controls", Some("attribute")),
    ("adds", Some("method")),
    ("默认选择", Some("attribute")),
    ("默认行为", Some("attribute")),
    ("默认目标帧率", Some("attribute")),
    ("默认模式", Some("attribute")),
    ("默认引擎", Some("attribute")),
    ("默认 diagonal_mode", Some("attribute")),
    ("默认 3D 物理引擎", Some("attribute")),
    ("默认", Some("attribute")),
    ("验证方式", Some("method")),
    ("验收方式", Some("method")),
    ("首次失败原因", Some("cause")),
    ("首先", None),
    ("风险", Some("result")),
    ("预期信号", Some("attribute")),
    ("须先", Some("constraint")),
    ("顺序为", Some("method")),
    ("需说明", Some("constraint")),
    ("需要添加", Some("constraint")),
    ("需核对", Some("constraint")),
    ("需提供", Some("constraint")),
    ("需包含", Some("constraint")),
    ("问题", None),
    ("选型建议", Some("method")),
    ("适用条件", Some("constraint")),
    ("适合的用途", Some("purpose")),
    ("运行环境", Some("attribute")),
    ("运行时机", Some("method")),
    ("输出格式", Some("attribute")),
    ("身份是", Some("definition")),
    ("路径", Some("location")),
    ("调研对象", None),
    ("调用条件", Some("constraint")),
    ("调用时机", Some("method")),
    ("调用方式", Some("method")),
    ("计算方式", Some("method")),
    ("触发规则", Some("constraint")),
    ("规模", Some("attribute")),
    ("规定", Some("constraint")),
    ("覆盖范围", Some("constraint")),
    ("裁定", Some("decision")),
    ("裁决", Some("decision")),
    ("行为变更", Some("state")),
    ("岗位", None),
    ("流程", Some("method")),
    ("存放方式", Some("location")),
    ("不得", Some("constraint")),
    ("明确", None),
    ("复用", Some("method")),
    ("必须具备", Some("constraint")),
    ("真实语义", Some("definition")),
    ("应描述为", Some("constraint")),
    ("玩法与视角", None),
    ("应支持", Some("constraint")),
    ("应采用", Some("constraint")),
    ("应通过", Some("constraint")),
    ("前置检查", Some("constraint")),
    ("不代表", Some("definition")),
    ("来源于", Some("source")),
    ("求值顺序", Some("method")),
    ("替代", Some("method")),
    ("携带", Some("attribute")),
    ("修复", Some("method")),
    ("必须确认", Some("constraint")),
    ("应写", Some("constraint")),
    ("关键结论", Some("decision")),
    ("定为", Some("decision")),
    ("共用数据与逻辑", None),
    ("影响范围", Some("result")),
    ("实为", Some("definition")),
    ("改为", Some("method")),
    ("数据要求", Some("constraint")),
    ("取证顺序", Some("method")),
    ("创建时机", Some("method")),
    ("内容要求", Some("constraint")),
    ("工作目录", Some("attribute")),
];

const REGEX: &[(&str, &str)] = &[
    ("preference", "偏好|倾向|喜欢|反感|不喜欢|接受"),
    ("rejected", "否决|放弃|不采用|被否|被拒|不接受"),
    ("alias", "别名|又称|也叫|别称|缩写"),
    ("goal", "目标|里程碑|计划"),
    ("source", "来源|出处|来源于|依据"),
    ("depends_on", "依赖|requires|需要先"),
    ("location", "位置|位于|存放|放置|路径|path|存储于|存储|归属"),
    ("purpose", "用途|作用|职责|功能|目的|负责|用于"),
    ("cause", "原因|根因|导致|错误|失败|风险|问题"),
    ("result", "结果|效果|影响|后果|产出|输出"),
    ("state", "状态|取值|次数|计数|最近|当前|累计|进度|阶段|是否|有无"),
    ("definition", "定义|含义|语义|等于|不是|表示|性质|属于|意味着|means|身份|定位|为$|是$|^为|^是|构成|组成|区别|公式"),
    ("constraint", "约束|要求|必须|应|须|禁止|不得|不能|不要|限制|规则|纪律|原则|准则|判据|验收|前置|前提|条件|适用|范围|上限|时限|预算|优先级|规范|标准|边界|只允许|只运行|只写|仅|允许|规定"),
    ("method", "做法|处理|修法|实现|步骤|执行|方式|方法|流程|顺序|处置|应对|推进|落地|编写|写法|操作|修复|改为|重命名|替换|收敛为|采用|使用|读取|写入|调用|构建|编译|打包|运行|提供|检查|建议|验证|验收"),
    ("attribute", "默认|配置|参数|大小|格式|版本|类型|名称|数量|比例|耗时|尺度|规模|name|type|version|id|特性|支持|特征|角色|环境|覆盖|形态|信号"),
];

#[cfg(test)]
mod tests {
    use super::*;

    async fn db() -> Arc<Database> {
        let db = Database::open_in_memory().expect("内存库");
        db.init_schemas().await.expect("schema");
        db
    }

    async fn insert(
        db: &Arc<Database>,
        subject: &str,
        predicate: &str,
        object: &str,
        conf: f64,
        uri: &str,
    ) -> i64 {
        let conn = db.lock().await;
        conn.execute(
            "INSERT INTO vfs_facts (subject, predicate, object, source_uri, confidence, state)
             VALUES (?1,?2,?3,?4,?5,'active')",
            (subject, predicate, object, uri, conf),
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    /// (predicate, subject, object, state, confidence)
    async fn facts(db: &Arc<Database>) -> Vec<(String, String, String, String, f64)> {
        let conn = db.lock().await;
        let mut stmt = conn
            .prepare(
                "SELECT predicate, subject, object, state, confidence FROM vfs_facts ORDER BY id",
            )
            .unwrap();
        let it = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, f64>(4)?,
                ))
            })
            .unwrap();
        it.map(|x| x.unwrap()).collect()
    }

    #[test]
    fn test_classify_id_alias_manual_regex() {
        assert_eq!(
            classify("constraint").as_deref(),
            Some("constraint"),
            "已是 id"
        );
        assert_eq!(classify("要求").as_deref(), Some("constraint"), "MANUAL");
        assert_eq!(classify("会"), None, "MANUAL 判无必须拦住正则");
        assert_eq!(classify("问题"), None, "问题 在 MANUAL 里是 None");
        assert_eq!(classify("偏好").as_deref(), Some("preference"), "别名");
    }

    #[test]
    fn test_pat_match_anchors() {
        assert!(pat_match("为$", "行为"));
        assert!(!pat_match("为$", "为什么"));
        assert!(pat_match("^为", "为什么"));
        assert!(pat_match("a|b", "xxbxx"));
    }

    #[tokio::test]
    async fn test_normalize_maps_and_drops_unmapped() {
        let db = db().await;
        insert(&db, "用户", "要求", "不要假设", 0.6, "tianyan://m/a").await;
        insert(&db, "天演", "做法", "步骤", 0.6, "tianyan://m/b").await;
        insert(&db, "用户", "胡扯碎片词", "x", 0.6, "tianyan://m/c").await;

        let out = normalize_fact_predicates(&db).await.unwrap();
        assert_eq!(out.total, 3);
        assert_eq!(out.mapped, 2);
        assert_eq!(out.unmapped, 1);
        assert_eq!(out.deleted, 1);
        assert_eq!(out.rewritten, 2);
        assert!(out.changed());

        let f = facts(&db).await;
        assert_eq!(f.len(), 2, "{f:?}");
        assert!(f.iter().any(|x| x.0 == "constraint"), "{f:?}");
        assert!(f.iter().any(|x| x.0 == "method"), "{f:?}");
    }

    #[tokio::test]
    async fn test_normalize_idempotent() {
        let db = db().await;
        insert(&db, "用户", "要求", "A", 0.6, "tianyan://m/a").await;
        let first = normalize_fact_predicates(&db).await.unwrap();
        assert!(first.changed());
        let second = normalize_fact_predicates(&db).await.unwrap();
        assert!(!second.changed(), "第二次必须空操作：{second:?}");
        assert_eq!(second.total, 0, "快路径直接返回");
    }

    #[tokio::test]
    async fn test_normalize_resolves_single_valued_conflict() {
        let db = db().await;
        // 两个旧谓词都归到 definition（单值）→ 归并后同 subject 多活值
        insert(&db, "D4", "定义", "旧说法", 0.6, "tianyan://m/a").await;
        insert(&db, "D4", "含义", "新说法", 0.9, "tianyan://m/b").await;

        let out = normalize_fact_predicates(&db).await.unwrap();
        assert_eq!(out.superseded, 1, "{out:?}");
        let f = facts(&db).await;
        let active: Vec<_> = f.iter().filter(|x| x.3 == "active").collect();
        assert_eq!(active.len(), 1, "{f:?}");
        assert_eq!(active[0].2, "新说法", "保留置信度高的那条");
        let sup = f.iter().find(|x| x.3 == "superseded").unwrap();
        assert_eq!(sup.2, "旧说法");
        assert!((sup.4 - 0.6).abs() < 1e-6);
    }

    #[tokio::test]
    async fn test_normalize_dedups_after_mapping() {
        let db = db().await;
        // 两条旧谓词映射到同一 (subject, cause, object, source_uri) → 唯一索引会撞
        insert(
            &db,
            "execute_command",
            "错误",
            "tool: 执行失败",
            0.6,
            "tianyan://m/a",
        )
        .await;
        insert(
            &db,
            "execute_command",
            "失败",
            "tool: 执行失败",
            0.6,
            "tianyan://m/a",
        )
        .await;
        let out = normalize_fact_predicates(&db).await.unwrap();
        assert_eq!(out.deleted, 1, "重复行必须删掉一行：{out:?}");
        let f = facts(&db).await;
        assert_eq!(f.len(), 1, "{f:?}");
        assert_eq!(f[0].0, "cause");
    }
}
