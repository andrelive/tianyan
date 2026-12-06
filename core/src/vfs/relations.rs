//! 知识关系派生索引：类型、抽取器与压缩渲染（ADR-058）。
//!
//! **定位**：`vfs_relations` 是**可重建的派生索引**，不是内容权威——内容仍在
//! `vfs_entries`（L0/L1/L2），关系只是从正文里抽出来的显式引用，随时可以重抽。
//! 因此本模块只做三件事：抽取（纯函数）、切片类型、把切片压成模型能读的文本。
//!
//! **为什么是文本级**：只认显式 `tianyan://` URI 与代码路径，不做语义推断——
//! 宁缺勿滥，幻觉边比没有边更糟（模型会拿它当依据）。
//!
//! **为什么不加 regex 依赖**：`tianyan://` 与「顶层目录 + 扩展名」两种模式都能用
//! 逐行扫描 + 字符类判定完成（顺带拿到行号做 evidence），不必为一个正则引入新依赖。

use std::collections::HashMap;

/// 关系种类（v1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RelationKind {
    /// 正文显式引用另一个 VFS 条目（`tianyan://...`）。
    Cites,
    /// 正文提到代码文件（`core/src/...rs` 等）。
    Mentions,
    /// 与另一个条目**共享实体**（弱边：由结构层合成，非正文显式引用）。
    ///
    /// 权重远低于 `cites`：共享一个概念不等于互相引用，模型必须能分辨
    /// 「这条为什么出现」（否则会把弱关系当强依据）。
    Relates,
}

impl RelationKind {
    /// 字符串表示（与表里 `kind` 列一致）。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Cites => "cites",
            Self::Mentions => "mentions",
            Self::Relates => "relates",
        }
    }

    /// 从字符串解析（未知值返回 `None`，由调用方忽略——老数据不阻断查询）。
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "cites" => Some(Self::Cites),
            "mentions" => Some(Self::Mentions),
            "relates" => Some(Self::Relates),
            _ => None,
        }
    }

    /// 权重：显式 URI 引用比「顺带提到某个文件」更强。
    fn weight(&self) -> f32 {
        match self {
            Self::Cites => 1.0,
            Self::Mentions => 0.6,
            Self::Relates => 0.3,
        }
    }
}

/// 一条有向关系（`from` → `to`）。
#[derive(Debug, Clone, PartialEq)]
pub struct VfsRelation {
    /// 来源（`tianyan://...` 或 `code://...`）。
    pub from: String,
    /// 目标（同上）。
    pub to: String,
    /// 关系种类。
    pub kind: RelationKind,
    /// 权重（1.0 = 显式引用；0.6 = 代码路径提及）。
    pub weight: f32,
    /// 出现次数（同一关系在正文里出现多次时累加）。
    pub occurrences: u32,
    /// 出处（`<来源 uri>:L<行号>`；无出处的关系不输出）。
    pub evidence: Option<String>,
}

/// 关系图里的一个节点。
#[derive(Debug, Clone, PartialEq)]
pub struct RelationNode {
    /// 实体 id（`tianyan://...` 或 `code://...`）。
    pub uri: String,
    /// 节点种类（doc / skill / memory / rule / preference / code / entry）。
    pub kind: String,
    /// 与根的连接强度（入度 + 出度，用于排序；由查询层填写）。
    pub score: u32,
    /// 距根的距离（0 = 根本身）。
    pub depth: u32,
}

/// 一次关系查询的切片。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RelationSlice {
    /// 节点（按 `depth` 升序、`score` 降序）。
    pub nodes: Vec<RelationNode>,
    /// 两端都在节点集合内的边。
    pub edges: Vec<VfsRelation>,
    /// 是否因 `max_nodes` 被截断。
    pub truncated: bool,
}

/// 结构层概览（ADR-059）：供演化任务判断「重复 / 冲突」的候选。
///
/// 它不是给模型读的最终文本——演化任务会把它渲染成一段紧凑文本再注入 prompt。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StructureOverview {
    /// 出现最多的实体（按被引用条目数降序）。
    pub entities: Vec<EntityStat>,
    /// 共享 ≥2 个实体的条目对——重复/近重复的强候选。
    pub duplicate_pairs: Vec<DuplicatePair>,
    /// 同一 subject 出现多条事实（可能互相矛盾，也可能互补）。
    pub fact_subjects: Vec<FactSubject>,
}

/// 一个实体的使用统计。
#[derive(Debug, Clone, PartialEq)]
pub struct EntityStat {
    /// 归一化 id。
    pub id: String,
    /// 展示名。
    pub name: String,
    /// 类型（concept / module / skill / rule / …）。
    pub kind: String,
    /// 引用它的条目数。
    pub entry_count: usize,
}

/// 共享多个实体的条目对。
#[derive(Debug, Clone, PartialEq)]
pub struct DuplicatePair {
    /// 条目 A 的 URI。
    pub a: String,
    /// 条目 B 的 URI。
    pub b: String,
    /// 共享实体数。
    pub shared: usize,
}

/// 同一 subject 的事实条数。
#[derive(Debug, Clone, PartialEq)]
pub struct FactSubject {
    /// 主体。
    pub subject: String,
    /// 事实条数。
    pub count: usize,
}

/// 由 URI 推断节点种类（只依赖前缀，不读内容）。
pub fn node_kind(uri: &str) -> &'static str {
    if uri.starts_with("code://") {
        return "code";
    }
    let Some(rest) = uri.strip_prefix("tianyan://") else {
        return "entry";
    };
    match rest.split('/').next().unwrap_or_default() {
        "knowledge" => "doc",
        "skill" => "skill",
        "memory" => "memory",
        "agent" => "rule",
        "user" => "preference",
        "session" => "session",
        _ => "entry",
    }
}

/// 代码路径的顶层目录（只认这些前缀，避免把 `foo/bar.txt` 误当代码）。
const CODE_ROOTS: &[&str] = &[
    "core/",
    "server/",
    "app/",
    "mcp/",
    "assembly/",
    "desktop/",
    "plugins/",
    "service/",
    "tools-ops/",
    "gui-native/",
    "docs/",
    "scripts/",
];

/// 代码路径的扩展名白名单。
const CODE_EXTS: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "py", "go", "md", "toml", "sql", "json", "yaml", "yml", "ps1",
    "sh", "wxs",
];

/// URI 尾部允许的标点（Markdown/中文标点常紧贴 URI，需剥掉）。
fn trim_uri_tail(raw: &str) -> &str {
    raw.trim_end_matches(|c: char| {
        matches!(
            c,
            '.' | ','
                | ';'
                | ':'
                | '!'
                | '?'
                | ')'
                | ']'
                | '}'
                | '>'
                | '"'
                | '\''
                | '`'
                | '。'
                | '，'
                | '；'
                | '：'
                | '）'
                | '】'
                | '》'
                | '“'
                | '”'
                | '‘'
                | '’'
        )
    })
}

/// 从一行文本里摘出 `tianyan://` URI（可能多个）。
fn collect_uris(line: &str, out: &mut Vec<String>) {
    let mut rest = line;
    while let Some(pos) = rest.find("tianyan://") {
        let tail = &rest[pos..];
        // URI 允许字符：字母数字与 `_-./`；遇到其它字符即结束（再剥尾部标点）。
        let end = tail
            .char_indices()
            .skip("tianyan://".len())
            .find(|(_, c)| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '/')))
            .map(|(i, _)| i)
            .unwrap_or(tail.len());
        let candidate = trim_uri_tail(&tail[..end]);
        // 至少要有命名空间之后的路径段（`tianyan://agent` 这种根 URI 也算有效）。
        if candidate.len() > "tianyan://".len() {
            out.push(candidate.to_string());
        }
        rest = &tail[end..];
    }
}

/// 把一行里的一个 token 归一成代码路径（`code://<相对路径>`）。
///
/// 兼容 Windows 绝对路径（`F:\work\git\tianyan\core\src\...`）：取第一个已知顶层
/// 目录之后的部分；扩展名不在白名单里的忽略。
fn normalize_code_path(token: &str) -> Option<String> {
    let norm = token.replace('\\', "/");
    let norm = norm.trim_matches(|c: char| {
        matches!(
            c,
            '(' | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '"'
                | '\''
                | '`'
                | ','
                | ';'
                | ':'
                | '。'
                | '，'
                | '；'
                | '：'
                | '（'
                | '）'
                | '【'
                | '】'
                | '《'
                | '》'
        )
    });
    if norm.len() < 4 || norm.contains(' ') {
        return None;
    }
    let start = CODE_ROOTS.iter().find_map(|root| {
        if norm.starts_with(root) {
            Some(0)
        } else {
            norm.find(&format!("/{root}")).map(|i| i + 1)
        }
    })?;
    let rel = &norm[start..];
    let ext = rel.rsplit('.').next()?.to_ascii_lowercase();
    if !CODE_EXTS.contains(&ext.as_str()) {
        return None;
    }
    Some(format!("code://{rel}"))
}

/// 抽取一条正文里的显式关系（纯函数，单测友好）。
///
/// 规则（v1，文本级）：
/// - 每行找 `tianyan://...` → `cites`（权重 1.0）；
/// - 每行按空白切成 token，命中「顶层目录 + 白名单扩展名」→ `mentions`（0.6）；
/// - 自引用（`to == from`）跳过；同一 `(to, kind)` 只记一次证据（首次出现的行号），
///   重复出现累加 `occurrences`。
pub fn extract_relations(from: &str, detail: &str) -> Vec<VfsRelation> {
    let mut acc: HashMap<(String, RelationKind), VfsRelation> = HashMap::new();
    for (idx, line) in detail.lines().enumerate() {
        let line_no = idx + 1;
        let mut uris = Vec::new();
        collect_uris(line, &mut uris);
        for to in uris {
            record(&mut acc, from, to, RelationKind::Cites, line_no);
        }
        for token in line.split_whitespace() {
            if let Some(to) = normalize_code_path(token) {
                record(&mut acc, from, to, RelationKind::Mentions, line_no);
            }
        }
    }
    let mut out: Vec<VfsRelation> = acc.into_values().collect();
    // 稳定顺序：先按权重降序，再按目标 uri（让输出可预期，测试可断言）。
    out.sort_by(|a, b| {
        b.weight
            .partial_cmp(&a.weight)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.to.cmp(&b.to))
    });
    out
}

/// 累加一条关系（同 `(to, kind)` 合并）。
fn record(
    acc: &mut HashMap<(String, RelationKind), VfsRelation>,
    from: &str,
    to: String,
    kind: RelationKind,
    line_no: usize,
) {
    if to == from {
        return;
    }
    let key = (to.clone(), kind);
    match acc.get_mut(&key) {
        Some(existing) => existing.occurrences += 1,
        None => {
            acc.insert(
                key,
                VfsRelation {
                    from: from.to_string(),
                    to,
                    kind,
                    weight: kind.weight(),
                    occurrences: 1,
                    evidence: Some(format!("{from}:L{line_no}")),
                },
            );
        }
    }
}

/// 一行摘要：取首个非空行、压掉空白、截到 `max_chars` 字符（字符边界安全）。
pub fn first_line_summary(text: &str, max_chars: usize) -> String {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let mut out = String::new();
    for (i, ch) in line.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

/// 把关系切片渲染成模型主视图（压缩文本，带出处）。
///
/// `summaries`：节点 uri → 一行摘要（工具层从 VFS 的 L0 读；代码节点没有摘要）。
/// `budget_bytes`：文本预算，超出即截断并给出收窄指引。
pub fn render_relations_text(
    root: &str,
    slice: &RelationSlice,
    summaries: &HashMap<String, String>,
    budget_bytes: usize,
) -> String {
    let mut out = String::new();
    let root_summary = summaries.get(root).cloned().unwrap_or_default();
    out.push_str(&format!("根：{root}"));
    if !root_summary.is_empty() {
        out.push_str(&format!("（{root_summary}）"));
    }
    out.push('\n');

    // 按深度分组；根（depth 0）不重复列出。
    let mut by_depth: Vec<(u32, Vec<&RelationNode>)> = Vec::new();
    for node in &slice.nodes {
        if node.depth == 0 {
            continue;
        }
        match by_depth.last_mut() {
            Some((d, list)) if *d == node.depth => list.push(node),
            _ => by_depth.push((node.depth, vec![node])),
        }
    }

    for (depth, nodes) in by_depth {
        out.push_str(&format!("\n{depth} 跳：\n"));
        for node in nodes {
            // 找出「根/上一层 → 该节点」与「该节点 → 根/上一层」的边（方向不同含义不同）。
            let out_edge = slice
                .edges
                .iter()
                .find(|e| e.to == node.uri && (e.from == root || e.from != node.uri));
            let in_edge = slice
                .edges
                .iter()
                .find(|e| e.from == node.uri && (e.to == root || e.to != node.uri));
            let mut line = String::new();
            if let Some(edge) = out_edge {
                line.push_str(&format!("  → {} [{}]", node.uri, edge.kind.as_str()));
                if let Some(ev) = &edge.evidence {
                    line.push_str(&format!(" 出处 {ev}"));
                }
                if edge.occurrences > 1 {
                    line.push_str(&format!(" ×{}", edge.occurrences));
                }
            } else if let Some(edge) = in_edge {
                line.push_str(&format!("  ← {} [{}]", node.uri, edge.kind.as_str()));
                if let Some(ev) = &edge.evidence {
                    line.push_str(&format!(" 出处 {ev}"));
                }
            } else {
                line.push_str(&format!("  · {}", node.uri));
            }
            if let Some(summary) = summaries.get(&node.uri) {
                if !summary.is_empty() {
                    line.push_str(&format!("：{summary}"));
                }
            }
            line.push('\n');
            if out.len() + line.len() > budget_bytes {
                out.push_str("…（已达文本预算上限，用 depth / kinds / max_nodes 收窄）\n");
                return out;
            }
            out.push_str(&line);
        }
    }

    if slice.truncated {
        out.push_str("\n（节点数已达上限；用 max_nodes 或 kinds 收窄）\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_cites_from_uri_and_evidence_line() {
        let detail =
            "开头\n见 tianyan://agent/learned/rule-1 与 tianyan://memory/cases/x（附注）。\n";
        let rels = extract_relations("tianyan://memory/cases/y", detail);
        assert_eq!(rels.len(), 2);
        let cites: Vec<_> = rels
            .iter()
            .filter(|r| r.kind == RelationKind::Cites)
            .collect();
        assert_eq!(cites.len(), 2);
        assert!(cites
            .iter()
            .any(|r| r.to == "tianyan://agent/learned/rule-1"));
        // 中文括号紧贴 URI：尾部标点必须被剥掉
        assert!(cites.iter().any(|r| r.to == "tianyan://memory/cases/x"));
        assert_eq!(
            cites[0].evidence.as_deref(),
            Some("tianyan://memory/cases/y:L2")
        );
    }

    #[test]
    fn test_extract_mentions_code_path_relative_and_absolute() {
        let detail =
            "实现见 core/src/vfs/vfs_impl.rs 与 F:\\work\\git\\tianyan\\server\\src\\lib.rs\n";
        let rels = extract_relations("tianyan://knowledge/x", detail);
        let mentions: Vec<_> = rels
            .iter()
            .filter(|r| r.kind == RelationKind::Mentions)
            .collect();
        assert_eq!(mentions.len(), 2);
        assert!(mentions
            .iter()
            .any(|r| r.to == "code://core/src/vfs/vfs_impl.rs"));
        assert!(mentions.iter().any(|r| r.to == "code://server/src/lib.rs"));
        assert_eq!(mentions[0].weight, 0.6);
    }

    #[test]
    fn test_extract_skips_self_and_non_code_extensions() {
        let detail = "tianyan://agent/learned/rule-1\n见 README.txt 与 foo/bar.txt\n";
        let rels = extract_relations("tianyan://agent/learned/rule-1", detail);
        assert!(rels.is_empty(), "自引用与非白名单扩展名都应忽略：{rels:?}");
    }

    #[test]
    fn test_extract_merges_duplicates_and_counts_occurrences() {
        let detail = "tianyan://memory/cases/a\ntianyan://memory/cases/a\n";
        let rels = extract_relations("tianyan://knowledge/x", detail);
        assert_eq!(rels.len(), 1);
        assert_eq!(rels[0].occurrences, 2, "重复出现应累加");
    }

    #[test]
    fn test_render_groups_by_depth_with_evidence() {
        let slice = RelationSlice {
            nodes: vec![
                RelationNode {
                    uri: "tianyan://memory/cases/y".to_string(),
                    kind: "memory".to_string(),
                    score: 2,
                    depth: 0,
                },
                RelationNode {
                    uri: "tianyan://agent/learned/rule-1".to_string(),
                    kind: "rule".to_string(),
                    score: 1,
                    depth: 1,
                },
            ],
            edges: vec![VfsRelation {
                from: "tianyan://memory/cases/y".to_string(),
                to: "tianyan://agent/learned/rule-1".to_string(),
                kind: RelationKind::Cites,
                weight: 1.0,
                occurrences: 1,
                evidence: Some("tianyan://memory/cases/y:L2".to_string()),
            }],
            truncated: false,
        };
        let mut summaries = HashMap::new();
        summaries.insert("tianyan://memory/cases/y".to_string(), "根摘要".to_string());
        summaries.insert(
            "tianyan://agent/learned/rule-1".to_string(),
            "规则摘要".to_string(),
        );
        let text = render_relations_text("tianyan://memory/cases/y", &slice, &summaries, 4096);
        assert!(
            text.contains("根：tianyan://memory/cases/y（根摘要）"),
            "{text}"
        );
        assert!(
            text.contains("→ tianyan://agent/learned/rule-1 [cites]"),
            "{text}"
        );
        assert!(text.contains("出处 tianyan://memory/cases/y:L2"), "{text}");
        assert!(text.contains("规则摘要"), "{text}");
    }
}
