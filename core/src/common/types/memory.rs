use serde::{Deserialize, Serialize};

use super::namespace::ContextNamespace;
use super::uri::TianyanUri;

/// 记忆类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryCategory {
    /// 用户偏好。
    Preference,
    /// 重要决定。
    Decision,
    /// 成功案例/任务。
    SuccessfulCase,
    /// 失败案例/任务（经验教训）。
    FailedCase,
    /// 学习到的模式。
    Pattern,
    /// 实体信息。
    Entity,
    /// 一般事实。
    Fact,
}

impl MemoryCategory {
    /// 获取此类别的存储路径前缀。
    pub fn storage_path(&self) -> &'static str {
        match self {
            MemoryCategory::Preference => "user/preferences",
            MemoryCategory::Decision => "memory/events/decisions",
            MemoryCategory::SuccessfulCase => "memory/cases/successful_tasks",
            MemoryCategory::FailedCase => "memory/cases/failed_tasks",
            MemoryCategory::Pattern => "agent/patterns",
            MemoryCategory::Entity => "user/entities",
            MemoryCategory::Fact => "memory/facts",
        }
    }

    /// 获取此类别记忆的默认 URI。
    pub fn default_uri(&self, id: &str) -> TianyanUri {
        let path_parts: Vec<String> = self
            .storage_path()
            .split('/')
            .map(|s| s.to_string())
            .chain(std::iter::once(id.to_string()))
            .collect();

        let category = match path_parts.first().map(|s| s.as_str()) {
            Some("user") => ContextNamespace::User,
            Some("memory") => ContextNamespace::Memory,
            Some("agent") => ContextNamespace::Agent,
            _ => ContextNamespace::Memory,
        };

        let remaining: Vec<String> = path_parts.into_iter().skip(1).collect();
        TianyanUri::new(category, remaining)
    }
}

impl std::fmt::Display for MemoryCategory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MemoryCategory::Preference => write!(f, "preference"),
            MemoryCategory::Decision => write!(f, "decision"),
            MemoryCategory::SuccessfulCase => write!(f, "successful_case"),
            MemoryCategory::FailedCase => write!(f, "failed_case"),
            MemoryCategory::Pattern => write!(f, "pattern"),
            MemoryCategory::Entity => write!(f, "entity"),
            MemoryCategory::Fact => write!(f, "fact"),
        }
    }
}

/// 记忆本体 v0 的受控关系（16 个，见 `docs/architecture/memory-ontology.md`）。
///
/// 断言层的谓词只能取这里的 id（或其中文别名，经 [`MemoryRelation::resolve`] 归一）。
/// [`MemoryRelation::is_single`] 决定 `(subject, 关系)` 是否只允许一条活值——
/// 单值关系走 `FactsRepo::put` 的取代状态机，多值关系可以多条并存。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MemoryRelation {
    /// 必须遵守的要求、禁令、前提。
    Constraint,
    /// 喜欢 / 倾向的做法、输出形式。
    Preference,
    /// 遇到某情形的处理方式、步骤。
    Method,
    /// 已定案的结论（含理由）。
    Decision,
    /// 被否的方案及原因。
    Rejected,
    /// 概念 / 术语是什么（单值）。
    Definition,
    /// 用来做什么（单值）。
    Purpose,
    /// 失败 / 问题的根因。
    Cause,
    /// 执行 / 实验的结果与影响。
    Result,
    /// 当前状况 / 进度 / 计数。
    State,
    /// 放在哪里 / 路径（单值）。
    Location,
    /// 依赖什么。
    DependsOn,
    /// 要达成什么 / 目标版本。
    Goal,
    /// 出处 / 依据（单值）。
    Source,
    /// 配置 / 默认值 / 参数 / 版本。
    Attribute,
    /// 又叫什么。
    Alias,
}

impl MemoryRelation {
    /// 全部 16 个关系（错误提示与测试用）。
    pub const ALL: [MemoryRelation; 16] = [
        Self::Constraint,
        Self::Preference,
        Self::Method,
        Self::Decision,
        Self::Rejected,
        Self::Definition,
        Self::Purpose,
        Self::Cause,
        Self::Result,
        Self::State,
        Self::Location,
        Self::DependsOn,
        Self::Goal,
        Self::Source,
        Self::Attribute,
        Self::Alias,
    ];

    /// 落库与协议用的稳定 id。
    pub fn id(self) -> &'static str {
        match self {
            Self::Constraint => "constraint",
            Self::Preference => "preference",
            Self::Method => "method",
            Self::Decision => "decision",
            Self::Rejected => "rejected",
            Self::Definition => "definition",
            Self::Purpose => "purpose",
            Self::Cause => "cause",
            Self::Result => "result",
            Self::State => "state",
            Self::Location => "location",
            Self::DependsOn => "depends_on",
            Self::Goal => "goal",
            Self::Source => "source",
            Self::Attribute => "attribute",
            Self::Alias => "alias",
        }
    }

    /// 中文标签（正文事实块展示用）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Constraint => "约束",
            Self::Preference => "偏好",
            Self::Method => "做法",
            Self::Decision => "决策",
            Self::Rejected => "否决",
            Self::Definition => "定义",
            Self::Purpose => "用途",
            Self::Cause => "原因",
            Self::Result => "结果",
            Self::State => "状态",
            Self::Location => "位置",
            Self::DependsOn => "依赖",
            Self::Goal => "目标",
            Self::Source => "来源",
            Self::Attribute => "属性",
            Self::Alias => "别名",
        }
    }

    /// 单值关系：同 `(subject, 关系)` 只能有一条 `active` 断言。
    pub fn is_single(self) -> bool {
        matches!(
            self,
            Self::Definition | Self::Purpose | Self::Location | Self::Source
        )
    }

    /// 由 id 精确解析（大小写不敏感、忽略首尾空白）。
    pub fn from_id(raw: &str) -> Option<Self> {
        let s = raw.trim().to_ascii_lowercase();
        Self::ALL.iter().copied().find(|r| r.id() == s)
    }

    /// 由 id 或中文别名解析：写入侧归一的唯一入口。
    pub fn resolve(raw: &str) -> Option<Self> {
        let s = raw.trim();
        if let Some(r) = Self::from_id(s) {
            return Some(r);
        }
        Self::ALL.iter().copied().find(|r| r.aliases().contains(&s))
    }

    /// 全部 id 的空格分隔清单（错误信息用）。
    pub fn ids_csv() -> String {
        Self::ALL
            .iter()
            .map(|r| r.id())
            .collect::<Vec<_>>()
            .join(" / ")
    }

    /// 中文别名（常用说法；只做精确匹配，不做子串匹配）。
    fn aliases(self) -> &'static [&'static str] {
        match self {
            Self::Constraint => &[
                "约束",
                "要求",
                "必须",
                "禁止",
                "不得",
                "应",
                "须",
                "需",
                "限制",
                "规则",
                "纪律",
                "原则",
                "判据",
                "前提",
                "条件",
                "范围",
                "上限",
                "优先级",
                "规范",
                "标准",
                "边界",
            ],
            Self::Preference => &["偏好", "倾向", "喜好", "偏好输出"],
            Self::Method => &[
                "做法",
                "处理方式",
                "步骤",
                "流程",
                "修法",
                "实现方式",
                "方法",
                "操作",
                "处理",
            ],
            Self::Decision => &["决策", "结论", "裁定", "裁决", "定案"],
            Self::Rejected => &["否决", "放弃", "不采用"],
            Self::Definition => &["定义", "含义", "语义", "是什么"],
            Self::Purpose => &["用途", "作用", "职责", "功能"],
            Self::Cause => &["原因", "根因", "错误"],
            Self::Result => &["结果", "后果", "效果", "影响"],
            Self::State => &["状态", "取值", "进度"],
            Self::Location => &["位置", "路径", "存放", "归属"],
            Self::DependsOn => &["依赖", "requires"],
            Self::Goal => &["目标", "目标版本"],
            Self::Source => &["来源", "出处", "依据"],
            Self::Attribute => &["属性", "默认值", "参数", "配置", "版本", "格式"],
            Self::Alias => &["别名", "又称"],
        }
    }

    /// 转成运行时关系视图（内置 16 个的 [`RelationDef`]）。
    pub fn def(self) -> RelationDef {
        RelationDef {
            id: self.id().to_string(),
            label: self.label().to_string(),
            single: self.is_single(),
        }
    }
}

/// 一条关系定义（内置 16 个之一，或演化学来的动态关系）。
///
/// 与 [`MemoryRelation`]（内置 16 个的静态枚举）分工：`RelationDef` 是**运行时**
/// 的关系视图（词表 id + 中文标签 + 基数），[`MemoryRelation::def`] 把内置关系转成它；
/// 动态关系（`tianyan://agent/ontology/relations`）也以同一形状表示。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelationDef {
    /// 稳定 id（落库 predicate 与协议用；snake_case）。
    pub id: String,
    /// 中文标签（正文事实块展示用）。
    pub label: String,
    /// 单值关系：同 `(subject, 关系)` 只允许一条 `active` 断言。
    #[serde(default)]
    pub single: bool,
}

/// 长期记忆系统中的记忆条目。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryEntry {
    /// 唯一记忆标识符。
    pub id: String,
    /// 存储 URI。
    pub uri: TianyanUri,
    /// 记忆内容。
    pub content: String,
    /// 记忆类别。
    pub category: MemoryCategory,
    /// 重要性分数（0.0 - 1.0）。
    pub importance: f32,
    /// 访问次数。
    pub access_count: u64,
    /// 创建时间戳。
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// 最后更新时间戳。
    pub updated_at: chrono::DateTime<chrono::Utc>,
    /// 最后访问时间戳。
    pub last_accessed: Option<chrono::DateTime<chrono::Utc>>,
    /// 记忆标签。
    pub tags: Vec<String>,
    /// 来源会话 ID。
    pub source_session: Option<String>,
    /// 来源消息 ID 列表（消息级溯源；提取自会话 JSONL 中对应消息的 id）。
    #[serde(default)]
    pub source_message_ids: Vec<String>,
    /// 相关记忆 ID。
    pub related_memories: Vec<String>,
}

impl MemoryEntry {
    /// 创建新的记忆条目。
    pub fn new(
        id: impl Into<String>,
        content: impl Into<String>,
        category: MemoryCategory,
    ) -> Self {
        let now = chrono::Utc::now();
        Self {
            id: id.into(),
            uri: category.default_uri(&format!("{}", now.timestamp())),
            content: content.into(),
            category,
            importance: 0.5,
            access_count: 0,
            created_at: now,
            updated_at: now,
            last_accessed: None,
            tags: Vec::new(),
            source_session: None,
            source_message_ids: Vec::new(),
            related_memories: Vec::new(),
        }
    }

    /// 记录对此记忆的访问。
    pub fn record_access(&mut self) {
        self.access_count += 1;
        self.last_accessed = Some(chrono::Utc::now());
    }

    /// 更新重要性分数。
    pub fn set_importance(&mut self, importance: f32) {
        self.importance = importance.clamp(0.0, 1.0);
        self.updated_at = chrono::Utc::now();
    }

    /// 添加标签。
    pub fn add_tag(&mut self, tag: impl Into<String>) {
        let tag = tag.into();
        if !self.tags.contains(&tag) {
            self.tags.push(tag);
        }
    }

    /// 设置重要性并返回自身（链式调用）。
    pub fn with_importance(mut self, importance: f32) -> Self {
        self.importance = importance.clamp(0.0, 1.0);
        self
    }

    /// 设置标签并返回自身（链式调用）。
    pub fn with_tags(mut self, tags: Vec<String>) -> Self {
        self.tags = tags;
        self
    }

    /// 设置来源会话并返回自身（链式调用）。
    pub fn with_source_session(mut self, session_id: impl Into<String>) -> Self {
        self.source_session = Some(session_id.into());
        self
    }

    /// 设置来源消息 ID 列表并返回自身（链式调用）。
    pub fn with_source_message_ids(mut self, ids: Vec<String>) -> Self {
        self.source_message_ids = ids;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_memory_category_uri() {
        let uri = MemoryCategory::Preference.default_uri("pref-1");
        assert!(uri.to_string().contains("user"));
        assert!(uri.to_string().contains("preferences"));
    }

    #[test]
    fn test_memory_category_display() {
        assert_eq!(format!("{}", MemoryCategory::Preference), "preference");
        assert_eq!(format!("{}", MemoryCategory::Decision), "decision");
        assert_eq!(format!("{}", MemoryCategory::Fact), "fact");
    }

    #[test]
    fn test_memory_entry() {
        let entry = MemoryEntry::new("mem-1", "测试内容", MemoryCategory::Preference);
        assert_eq!(entry.id, "mem-1");
        assert_eq!(entry.content, "测试内容");
        assert_eq!(entry.category, MemoryCategory::Preference);
        assert_eq!(entry.access_count, 0);
    }

    #[test]
    fn test_memory_access() {
        let mut entry = MemoryEntry::new("mem-1", "测试", MemoryCategory::Fact);
        entry.record_access();
        entry.record_access();
        assert_eq!(entry.access_count, 2);
        assert!(entry.last_accessed.is_some());
    }

    #[test]
    fn test_memory_importance() {
        let mut entry = MemoryEntry::new("mem-1", "测试", MemoryCategory::Fact);
        entry.set_importance(0.8);
        assert!((entry.importance - 0.8).abs() < 0.001);

        entry.set_importance(1.5);
        assert!((entry.importance - 1.0).abs() < 0.001);
    }

    #[test]
    fn test_memory_relation_ids_are_unique_and_resolvable() {
        let mut ids: Vec<&str> = MemoryRelation::ALL.iter().map(|r| r.id()).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), MemoryRelation::ALL.len(), "id 必须唯一");
        for r in MemoryRelation::ALL {
            assert_eq!(MemoryRelation::from_id(r.id()), Some(r), "{:?}", r);
            assert_eq!(MemoryRelation::resolve(r.label()), Some(r), "{:?}", r);
        }
    }

    #[test]
    fn test_memory_relation_resolve_alias_and_unknown() {
        assert_eq!(
            MemoryRelation::resolve("  CONSTRAINT "),
            Some(MemoryRelation::Constraint)
        );
        assert_eq!(
            MemoryRelation::resolve("要求"),
            Some(MemoryRelation::Constraint)
        );
        assert_eq!(
            MemoryRelation::resolve("偏好输出"),
            Some(MemoryRelation::Preference)
        );
        assert_eq!(MemoryRelation::resolve("自由造词"), None);
    }

    #[test]
    fn test_memory_relation_single_cardinality() {
        let single: Vec<&str> = MemoryRelation::ALL
            .iter()
            .filter(|r| r.is_single())
            .map(|r| r.id())
            .collect();
        assert_eq!(single, vec!["definition", "purpose", "location", "source"]);
    }
}
