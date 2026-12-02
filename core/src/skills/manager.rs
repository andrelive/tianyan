//! VFS 技能管理器。
//!
//! 技能 = VFS `skill/` 命名空间下的方法论文档（content.md + abstract.md）。
//! 本模块提供发现（L0 摘要列表）与读取（L2 详情）能力，是技能的唯一读入口。

use std::sync::Arc;

use crate::common::error::Result;
use crate::common::types::{system_paths, ContentLevel, ContextNamespace, TianyanUri};
use crate::vfs::VirtualFileSystem;

/// 附件递归列出的**深度上限**（相对技能根的路径段数）。
///
/// 只作防御：技能包是树、正常最深 4 层
/// （`assets/starter/licenses/Go-Fonts.txt`），设上限是为了让病态深树
/// 有界返回而不是无限展开。
const MAX_ATTACHMENT_DEPTH: usize = 8;

/// 技能摘要信息。
#[derive(Debug, Clone)]
pub struct SkillSummary {
    /// 技能 ID。
    pub id: String,
    /// 技能描述（L0 摘要）。
    pub description: String,
    /// 技能元数据（`skill/{id}/skill.json`；旧形态技能全取默认值）。
    pub meta: SkillMeta,
    /// 该技能被**模型读过**的次数（`touch_access` 记账）。
    ///
    /// 含全部入口：`call_skill`、`vfs_read tianyan://skill/{id}`、以及未来任何
    /// 读技能的路径——判据是「模型是否看见」，不是「哪个工具调的」。此前三条
    /// 记账路径各记各的（`skill_calls` 按工具名散记、`doc_access` 只记检索、
    /// `access_count` 只由记忆注入维护），于是「这个技能被用过几次」在数据层
    /// **没有任何一处可答**，演化只能看到 `call_skill` 的 23 次而漏掉 `vfs_read`
    /// 的 42 次，把在用技能误判成零调用并提议删除。
    pub access_count: u64,
    /// 最后读取时间（`None` = 从未被读过）。
    pub last_accessed: Option<chrono::DateTime<chrono::Utc>>,
}

/// 技能元数据（`skill/{id}/skill.json`，可选）。
///
/// 全部字段可选：缺文件或字段缺失都**不算错误**——元数据是增强，旧形态技能
/// 没有它，技能列表也不能因此失败（解析失败一律按默认值处理）。
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SkillMeta {
    /// 展示名（缺省用 id）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// 领域（前缀分组用；缺省归 `general`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    /// 版本（缺省不显示，避免界面上挂一个假 `v1.0.0`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// 来源（上游仓库 / 路径，展示用）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// VFS 技能管理器。
pub struct SkillManager {
    vfs: Arc<dyn VirtualFileSystem>,
}

/// 技能包内的一个附属文件（入口 `SKILL.md` 之外的一切）。
///
/// 它对应业界 Agent Skills 渐进披露的第三层：入口正文说「需要更多细节时读
/// `references/xxx.md`」，模型据此按需 `vfs_read`。天演此前没有这一层——
/// 导入器明确不导 references，正文里只剩一句指向本机绝对路径的注释。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillAttachment {
    /// 相对技能根的路径（如 `references/queries-and-scheduling.md`）。
    pub path: String,
    /// 一句话说明（该条目自己的 L0 摘要；空则由调用方按文件名兜底）。
    pub hint: String,
    /// 正文大小（字节）。技能页据此显示 `12.5KB`——用户在点开之前就该知道
    /// 这是一段 300 字的速查还是 12KB 的长文。
    pub size_bytes: usize,
}

impl SkillManager {
    /// 创建新的技能管理器。
    pub fn new(vfs: Arc<dyn VirtualFileSystem>) -> Self {
        Self { vfs }
    }

    /// 列出所有可用技能（VFS `skill/` 命名空间下的目录条目）。
    ///
    /// 评审记录目录（`_reviews`）不是技能，跳过。
    pub async fn list_available_skills(&self) -> Result<Vec<SkillSummary>> {
        let skill_root = TianyanUri::new(ContextNamespace::Skill, vec![]);
        let entries = self.vfs.list(&skill_root).await?;

        let mut skills = Vec::new();
        for entry in entries {
            // 技能有两种存储形态，**两种都必须列出**：
            // - `skill/{id}`（单文件）：正文即 detail 内容——这是演化任务后期
            //   写的主流形态（现网 44 个）；
            // - `skill/{id}/`（目录）：多文件技能（content.md + abstract.md）。
            //
            // 此前这里只认 `is_directory()`，导致 44 个文件形态技能从未出现在
            // 任何列表里：技能面板看不到、演化任务的注册表清单看不到，也无从注入。
            // 归档与评审记录由 `system_paths` 统一排除（判定单一真相源）。
            if system_paths::is_system_path(entry.uri()) {
                continue;
            }
            let id = entry.uri().path().last().cloned().unwrap_or_default();
            if id.is_empty() {
                continue;
            }
            let description = self
                .vfs
                .read_abstract(entry.uri())
                .await
                .unwrap_or_default();
            let meta = self.read_meta(entry.uri()).await;
            skills.push(SkillSummary {
                id,
                description,
                meta,
                access_count: entry.metadata.access_count,
                last_accessed: entry.metadata.last_accessed,
            });
        }
        Ok(skills)
    }

    /// 读取技能元数据（`skill/{id}/skill.json`）；没有/解析失败 → 全默认。
    ///
    /// 用 `list` 而不是 `read_content`：`list` 的子条目里已经带
    /// `detail_content`，一次调用同时拿到「有没有 meta 文件」和「它的内容」。
    async fn read_meta(&self, skill_root: &TianyanUri) -> SkillMeta {
        let Ok(children) = self.vfs.list(skill_root).await else {
            return SkillMeta::default();
        };
        for child in children {
            let is_meta = child
                .uri()
                .path()
                .last()
                .map(|n| n == crate::skills::SKILL_META_FILE)
                .unwrap_or(false);
            if !is_meta {
                continue;
            }
            return child
                .detail_content
                .as_deref()
                .and_then(|text| serde_json::from_str(text).ok())
                .unwrap_or_default();
        }
        SkillMeta::default()
    }

    /// 读取技能包内**单个附件**的正文。
    ///
    /// `path` 是相对技能根的路径（如 `references/queries-and-scheduling.md`，
    /// 与 [`Self::list_attachments`] 返回的 `path` 同口径）。拒绝绝对路径与
    /// `..` 段——这条路径来自 HTTP 查询参数，不做校验就是任意路径读取。
    ///
    /// 返回 `None` = 该文件不存在或正文为空。
    pub async fn read_attachment(&self, skill_id: &str, path: &str) -> Result<Option<String>> {
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        // 绝对路径、反斜杠（Windows 分隔符）、`..` / `.` 段一律拒绝：
        // 这条路径来自 HTTP 查询参数，宽进就是任意路径读取。
        if path.starts_with('/')
            || path.contains('\\')
            || segments.is_empty()
            || segments.iter().any(|s| *s == ".." || *s == ".")
        {
            return Err(crate::TianyanError::invalid_input(
                "skills: 附件路径非法（不得为绝对路径或含 .. 段）",
            ));
        }
        let mut parts = vec![skill_id.to_string()];
        parts.extend(segments.into_iter().map(|s| s.to_string()));
        let uri = TianyanUri::new(ContextNamespace::Skill, parts);
        // 不存在的条目 → None（HTTP 侧映射成 404），不是错误
        let entry = match self.vfs.get_entry(&uri).await {
            Ok(entry) => entry,
            Err(e) if e.is_not_found() => return Ok(None),
            Err(e) => return Err(e),
        };
        // 目录不是可读文件：`list_attachments` 只收叶子，但调用方也可能直接
        // 点名一个目录（旧版清单里出现过 `assets/starter` 这种行）。读目录在
        // VFS 层是错误，冒出去就是 500 —— 这里按「没有这个附件」处理：它确实
        // 不是一个附件。
        if entry.metadata.is_directory {
            return Ok(None);
        }
        let content = match self.vfs.read_content(&uri, ContentLevel::Detail).await {
            Ok(content) => content,
            // 条目在、该层却没有内容（`ContextEntry` 各层本就是 `Option`）：
            // 对调用方而言就是「没有这个附件」，不是存储故障
            Err(e) if e.is_not_found() => return Ok(None),
            Err(e) => return Err(e),
        };
        if content.trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(content))
    }

    /// 入口文件的元信息（**真包才有**）。
    ///
    /// 旧形态的「入口」就是技能节点自身的正文，包内没有对应文件 —— 文件树里不该
    /// 凭空多一行，所以那种情况返回 `None`。
    pub async fn entry_attachment(&self, skill_id: &str) -> Result<Option<SkillAttachment>> {
        let Some(uri) = self.entry_uri(skill_id).await? else {
            return Ok(None);
        };
        // `entry_uri` 对旧形态回的是技能根节点（路径只有 `{id}` 一段）
        let is_entry_file = uri
            .path()
            .last()
            .map(|n| n == crate::skills::SKILL_ENTRY_FILE)
            .unwrap_or(false);
        if !is_entry_file {
            return Ok(None);
        }
        let entry = match self.vfs.get_entry(&uri).await {
            Ok(entry) => entry,
            Err(e) if e.is_not_found() => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(Some(SkillAttachment {
            path: crate::skills::SKILL_ENTRY_FILE.to_string(),
            hint: entry.abstract_content.clone().unwrap_or_default(),
            size_bytes: entry.detail_content.as_deref().map(str::len).unwrap_or(0),
        }))
    }

    /// 技能包的**全部文件**（入口在最前，其后是附件）—— 技能页文件树用这个。
    ///
    /// 与 [`Self::list_attachments`] 只差入口那一行，但两处语义不同、不能合并：
    /// - `call_skill` 的 `files` 用**附件**（入口正文已经在结果里，再列一遍会让模型
    ///   重复读同一个文件）；
    /// - 技能页文件树用**全部文件**（少入口那一行，用户看到的就是「这个技能包没有
    ///   本体」，实测用户直接问「附件树下看不到 skills 本身」）。
    pub async fn list_package_files(&self, skill_id: &str) -> Result<Vec<SkillAttachment>> {
        let mut out = Vec::new();
        if let Some(entry) = self.entry_attachment(skill_id).await? {
            out.push(entry);
        }
        out.extend(self.list_attachments(skill_id).await?);
        Ok(out)
    }

    /// 读取技能完整内容（L2 详情）。
    ///
    /// **入口解析顺序**（真包优先，旧形态兜底）：
    /// 1. `skill/{id}/SKILL.md`（真包形态的入口文件）；
    /// 2. `skill/{id}` 节点自身的 detail（旧形态：正文直接存在节点上）。
    ///
    /// 返回 `None` 表示技能不存在（两种入口都读不到内容）。
    pub async fn read_skill(&self, skill_id: &str) -> Result<Option<String>> {
        let uri = self.entry_uri(skill_id).await?;
        let Some(uri) = uri else {
            return Ok(None);
        };
        let content = self.vfs.read_content(&uri, ContentLevel::Detail).await?;
        if content.trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(content))
    }

    /// 解析技能的**入口** URI：真包读 `SKILL.md`，旧形态读节点自身。
    ///
    /// 三种情况都返回 `Ok(None)`：技能根本不存在、入口文件不存在且节点自身也没内容。
    /// 判据只看"能不能读到正文"，不看目录标志位——现网单文件与目录两种形态并存，
    /// 按 `is_directory` 分流会漏掉一半（这是 `list_available_skills` 当年踩过的坑）。
    pub async fn entry_uri(&self, skill_id: &str) -> Result<Option<TianyanUri>> {
        let root = TianyanUri::new(ContextNamespace::Skill, vec![skill_id.to_string()]);
        if !self.vfs.exists(&root).await? {
            return Ok(None);
        }
        let entry = TianyanUri::new(
            ContextNamespace::Skill,
            vec![
                skill_id.to_string(),
                crate::skills::SKILL_ENTRY_FILE.to_string(),
            ],
        );
        if self.vfs.exists(&entry).await? {
            return Ok(Some(entry));
        }
        Ok(Some(root))
    }

    /// 列出技能包里的附属文件（入口之外的一切**文件**，递归）。
    ///
    /// 递归而不是只下探一层：上游技能包的分组目录本身还会再分层
    /// （`assets/starter/world/world.go`、`assets/starter/licenses/Go-Fonts.txt`），
    /// 只下探一层会把 `assets/starter` 这个**目录**当成 0 字节文件列出来，里面
    /// 十几个起始工程文件全部消失（实测 `ebitengine-game`：清单 21 行里 2 行是
    /// 空目录、真实文件少 18 个）。
    ///
    /// 目录本身不进清单：它在 HTTP 上不是一个可读文件（读目录在 VFS 层是错误），
    /// 清单里只放能读的东西。
    ///
    /// `hint` 取子条目自己的 L0 摘要（`ContextEntry::abstract_content`，`list`
    /// 已经把它带回来，不需要再逐条读一次）。旧形态技能没有子条目 → 返回空表。
    pub async fn list_attachments(&self, skill_id: &str) -> Result<Vec<SkillAttachment>> {
        let root = TianyanUri::new(ContextNamespace::Skill, vec![skill_id.to_string()]);
        if !self.vfs.exists(&root).await? {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        // 显式栈做迭代：async 递归要 `Box::pin`，而技能包是一棵树（无环），
        // 一个 Vec 就够。`prefix` 是相对技能根的路径段，用来拼 `path`。
        let mut queue: Vec<(Vec<String>, TianyanUri)> = vec![(Vec::new(), root)];
        while let Some((prefix, dir)) = queue.pop() {
            for entry in self.vfs.list(&dir).await? {
                let name = entry.uri().path().last().cloned().unwrap_or_default();
                // 根层的入口与**元数据**都不是附件：`skill.json` 是给读侧看的
                // （domain / source），把它列进附件清单会让技能页多出一个
                // 叫 `skill.json` 的"参考资料"（实测：files_count 2 而真实附件只有 1）。
                if name.is_empty()
                    || (prefix.is_empty()
                        && (name == crate::skills::SKILL_ENTRY_FILE
                            || name == crate::skills::SKILL_META_FILE))
                {
                    continue;
                }
                let mut path = prefix.clone();
                path.push(name);
                if entry.metadata.is_directory {
                    // 深度上限只是防御（实测技能包最深 4 层），不是结构约定
                    if path.len() < MAX_ATTACHMENT_DEPTH {
                        queue.push((path, entry.uri().clone()));
                    }
                    continue;
                }
                out.push(SkillAttachment {
                    path: path.join("/"),
                    hint: entry.abstract_content.clone().unwrap_or_default(),
                    size_bytes: entry.detail_content.as_deref().map(str::len).unwrap_or(0),
                });
            }
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    /// 归档技能（软删除）：`skill/{id}` → `skill/_archive/{id}`。
    ///
    /// 内容与向量点随 `move_entry` 一起迁移，可恢复；归档子路径被
    /// `system_paths::is_system_path` 排除，故归档后不再出现在列表、检索与
    /// 上下文前缀中。
    ///
    /// 返回 `Ok(false)` 的三种情况都**不算失败**：技能不存在（可能已删）、
    /// 目标已存在（重复归档）、参数是保留名（`_archive` / `_reviews`）。
    pub async fn archive_skill(&self, skill_id: &str) -> Result<bool> {
        if skill_id.is_empty()
            || skill_id == crate::skills::ARCHIVE_PREFIX
            || skill_id == crate::skills::REVIEWS_PREFIX
        {
            return Ok(false);
        }

        let source = TianyanUri::new(ContextNamespace::Skill, vec![skill_id.to_string()]);
        if !self.vfs.exists(&source).await? {
            return Ok(false);
        }

        let destination = TianyanUri::new(
            ContextNamespace::Skill,
            vec![
                crate::skills::ARCHIVE_PREFIX.to_string(),
                skill_id.to_string(),
            ],
        );
        if self.vfs.exists(&destination).await? {
            return Ok(false);
        }

        // 多文件技能（目录含子条目）当前不支持归档：`move_entry` 只迁移顶层
        // 条目，子条目会被静默孤儿化（它会直接拒绝）。现网目录形态技能都是
        // 空目录（正文存节点自身），正常路径不受影响；真出现多文件技能时
        // 在此扩展为递归迁移。
        self.vfs.move_entry(&source, &destination).await?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::MockVfs;

    #[test]
    fn test_skill_manager_new() {
        // 仅验证类型可构造
    }

    /// 回归测试：VFS 技能目录可被发现（L0 摘要列表）。
    #[tokio::test]
    async fn test_list_available_skills() {
        let skill_root = TianyanUri::new(ContextNamespace::Skill, vec![]);
        let learned_uri = TianyanUri::new(ContextNamespace::Skill, vec!["learned_a".to_string()]);
        let mock = MockVfs::new();
        mock.add_directory(&skill_root, &learned_uri);
        mock.set_content(&learned_uri, ContentLevel::Abstract, "自动化的文档处理流程");
        let vfs: Arc<dyn VirtualFileSystem> = Arc::new(mock);

        let manager = SkillManager::new(vfs.clone());
        let skills = manager.list_available_skills().await.unwrap();
        let learned = skills.iter().find(|s| s.id == "learned_a");
        assert!(learned.is_some(), "应发现已学习技能");
        assert!(learned.unwrap().description.contains("文档处理"));
    }

    /// 回归测试：评审记录目录（_reviews）不应被当作技能列出。
    #[tokio::test]
    async fn test_list_skips_reviews_dir() {
        let skill_root = TianyanUri::new(ContextNamespace::Skill, vec![]);
        let reviews_uri = TianyanUri::new(
            ContextNamespace::Skill,
            vec![crate::skills::REVIEWS_PREFIX.to_string()],
        );
        let mock = MockVfs::new();
        mock.add_directory(&skill_root, &reviews_uri);
        let vfs: Arc<dyn VirtualFileSystem> = Arc::new(mock);

        let manager = SkillManager::new(vfs.clone());
        let skills = manager.list_available_skills().await.unwrap();
        assert!(skills.is_empty(), "_reviews 不应被列为技能");
    }

    /// 回归测试：read_skill 读取 L2 详情；不存在的技能返回 None。
    #[tokio::test]
    async fn test_read_skill() {
        let skill_uri = TianyanUri::new(ContextNamespace::Skill, vec!["learned_a".to_string()]);
        let mock = MockVfs::new();
        mock.set_content(&skill_uri, ContentLevel::Detail, "# 技能内容\n\n步骤说明");
        let vfs: Arc<dyn VirtualFileSystem> = Arc::new(mock);

        let manager = SkillManager::new(vfs.clone());
        let content = manager.read_skill("learned_a").await.unwrap();
        assert!(content.is_some());
        assert!(content.unwrap().contains("步骤说明"));

        let missing = manager.read_skill("not_exist").await.unwrap();
        assert!(missing.is_none(), "不存在的技能应返回 None");
    }

    /// 构造 `tianyan://skill/...` URI（测试内简写）。
    fn uri(segments: &[&str]) -> TianyanUri {
        TianyanUri::new(
            ContextNamespace::Skill,
            segments.iter().map(|s| s.to_string()).collect(),
        )
    }

    /// 真包形态：入口 `SKILL.md` 优先于节点自身正文。
    ///
    /// 判别力：若 `read_skill` 退回「只读 `skill/{id}` 节点」，本用例立刻变红——
    /// 那正是真包导入后正文读不到的原因（内容写在 `SKILL.md` 上）。
    #[tokio::test]
    async fn test_read_skill_prefers_entry_file() {
        let skill_root = uri(&[]);
        let dir = uri(&["pack-skill"]);
        let entry = uri(&["pack-skill", crate::skills::SKILL_ENTRY_FILE]);
        let mock = MockVfs::new();
        mock.add_directory(&skill_root, &dir);
        mock.add_entry(&dir, &entry);
        mock.set_content(&dir, ContentLevel::Detail, "# 旧形态正文（不该被读到）");
        mock.set_content(&entry, ContentLevel::Detail, "# 入口正文");
        let vfs: Arc<dyn VirtualFileSystem> = Arc::new(mock);

        let manager = SkillManager::new(vfs);
        assert_eq!(
            manager
                .entry_uri("pack-skill")
                .await
                .unwrap()
                .map(|u| u.to_string()),
            Some("tianyan://skill/pack-skill/SKILL.md".to_string())
        );
        assert_eq!(
            manager.read_skill("pack-skill").await.unwrap().as_deref(),
            Some("# 入口正文")
        );
    }

    /// 旧形态（正文存节点自身）仍可读：现网 81 个技能都是这种形状。
    #[tokio::test]
    async fn test_read_skill_falls_back_to_node_body() {
        let dir = uri(&["legacy-skill"]);
        let mock = MockVfs::new();
        mock.set_content(&dir, ContentLevel::Detail, "# 节点正文");
        let vfs: Arc<dyn VirtualFileSystem> = Arc::new(mock);

        let manager = SkillManager::new(vfs);
        assert_eq!(
            manager
                .entry_uri("legacy-skill")
                .await
                .unwrap()
                .map(|u| u.to_string()),
            Some("tianyan://skill/legacy-skill".to_string())
        );
        assert_eq!(
            manager.read_skill("legacy-skill").await.unwrap().as_deref(),
            Some("# 节点正文")
        );
    }

    /// 文件树要**含入口**（用户实测：「附件树下看不到 skills 本身」）。
    ///
    /// 判别力：把 `list_package_files` 改回只调 `list_attachments`，第一条断言必红。
    #[tokio::test]
    async fn test_list_package_files_puts_entry_first() {
        let dir = uri(&["pkg"]);
        let entry = uri(&["pkg", crate::skills::SKILL_ENTRY_FILE]);
        let refs_dir = uri(&["pkg", "references"]);
        let ref_file = uri(&["pkg", "references", "a.md"]);
        let mock = MockVfs::new();
        mock.set_content(&dir, ContentLevel::Detail, "# 入口");
        mock.add_directory(&dir, &refs_dir);
        mock.add_entry_with_content(&dir, &entry, "入口摘要", "# 入口正文");
        mock.add_entry_with_content(&refs_dir, &ref_file, "参考资料", "正文");
        let vfs: Arc<dyn VirtualFileSystem> = Arc::new(mock);

        let manager = SkillManager::new(vfs);
        let files = manager.list_package_files("pkg").await.unwrap();
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            paths,
            vec![crate::skills::SKILL_ENTRY_FILE, "references/a.md"],
            "入口必须在最前，其后是附件"
        );
        assert_eq!(files[0].size_bytes, "# 入口正文".len(), "大小取自入口正文");
        assert_eq!(files[0].hint, "入口摘要");
    }

    /// 旧形态（入口就是节点自身）→ 文件树里不该凭空多一行 `SKILL.md`。
    #[tokio::test]
    async fn test_entry_attachment_none_for_legacy_skill() {
        let dir = uri(&["legacy"]);
        let mock = MockVfs::new();
        mock.set_content(&dir, ContentLevel::Detail, "# 旧形态正文");
        let vfs: Arc<dyn VirtualFileSystem> = Arc::new(mock);

        let manager = SkillManager::new(vfs);
        assert!(
            manager.entry_attachment("legacy").await.unwrap().is_none(),
            "旧形态没有包内入口文件"
        );
    }

    /// 附件清单：入口被排除，分组目录下探一层，hint 取子条目的 L0 摘要。
    #[tokio::test]
    async fn test_list_attachments_excludes_entry_and_walks_groups() {
        let skill_root = uri(&[]);
        let dir = uri(&["bevy-ecs"]);
        let entry = uri(&["bevy-ecs", crate::skills::SKILL_ENTRY_FILE]);
        let refs_dir = uri(&["bevy-ecs", "references"]);
        let ref_file = uri(&["bevy-ecs", "references", "queries-and-scheduling.md"]);
        let loose_file = uri(&["bevy-ecs", "NOTES.md"]);
        let meta_file = uri(&["bevy-ecs", crate::skills::SKILL_META_FILE]);
        let mock = MockVfs::new();
        mock.add_directory(&skill_root, &dir);
        mock.add_directory(&dir, &refs_dir);
        mock.add_entry(&dir, &entry);
        // 元数据文件不是附件（它混进清单会让技能页多一个 skill.json）
        mock.add_entry_with_content(&dir, &meta_file, "元数据", r#"{"domain":"rust"}"#);
        mock.add_entry_with_content(&dir, &loose_file, "散落的备注", "备注正文");
        mock.add_entry_with_content(
            &refs_dir,
            &ref_file,
            "查询冲突与调度的深入细节",
            "细节正文 12345",
        );
        let vfs: Arc<dyn VirtualFileSystem> = Arc::new(mock);

        let manager = SkillManager::new(vfs);
        let files = manager.list_attachments("bevy-ecs").await.unwrap();
        assert_eq!(
            files,
            vec![
                SkillAttachment {
                    path: "NOTES.md".to_string(),
                    hint: "散落的备注".to_string(),
                    size_bytes: "备注正文".len(),
                },
                SkillAttachment {
                    path: "references/queries-and-scheduling.md".to_string(),
                    hint: "查询冲突与调度的深入细节".to_string(),
                    size_bytes: "细节正文 12345".len(),
                },
            ],
            "入口 SKILL.md 不应出现在附件里，分组目录应下探一层，大小取自正文长度"
        );
    }
    /// 附件清单**递归**到底：三层嵌套的起始工程文件也要列出来，中间目录本身不列。
    ///
    /// 判别力：把 `list_attachments` 改回「只下探一层」，`assets/starter/world/world.go`
    /// 与 `assets/ci/github-actions.yml` 都不在结果里，本用例红；同时
    /// `assets/starter` 会作为 0 字节「文件」冒出来，`!contains` 那条断言也红。
    #[tokio::test]
    async fn test_list_attachments_descends_nested_dirs() {
        let skill_root = uri(&[]);
        let pkg = uri(&["ebitengine-game"]);
        let assets = uri(&["ebitengine-game", "assets"]);
        let starter = uri(&["ebitengine-game", "assets", "starter"]);
        let world = uri(&["ebitengine-game", "assets", "starter", "world"]);
        let mock = MockVfs::new();
        mock.add_directory(&skill_root, &pkg);
        mock.add_directory(&pkg, &assets);
        mock.add_directory(&assets, &starter);
        mock.add_directory(&starter, &world);
        mock.add_entry_with_content(
            &pkg,
            &uri(&["ebitengine-game", crate::skills::SKILL_ENTRY_FILE]),
            "入口",
            "# 入口正文",
        );
        mock.add_entry_with_content(
            &starter,
            &uri(&["ebitengine-game", "assets", "starter", "main.go"]),
            "起始工程入口",
            "package main",
        );
        mock.add_entry_with_content(
            &world,
            &uri(&["ebitengine-game", "assets", "starter", "world", "world.go"]),
            "世界管理",
            "package world",
        );
        let vfs: Arc<dyn VirtualFileSystem> = Arc::new(mock);

        let manager = SkillManager::new(vfs);
        let files = manager.list_attachments("ebitengine-game").await.unwrap();
        let paths: Vec<&str> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            paths,
            vec!["assets/starter/main.go", "assets/starter/world/world.go",],
            "三层嵌套要递归到叶子，且排序稳定"
        );
        // 中间目录不是附件：它在 HTTP 上读不了（读目录是 VFS 错误，
        // 旧实现在这里返回 500）
        assert!(
            !paths.contains(&"assets/starter"),
            "目录本身不该进清单: {paths:?}"
        );
    }

    /// 直接点名一个目录读正文 → `None`（HTTP 404），不是 500。
    ///
    /// 这里刻意让目录**也有正文**（旧版清单里 `assets/starter` 就是一个 0 字节
    /// 「文件」行）：判别力在于「按 `is_directory` 短路」，而不是靠「读不出内容」。
    /// 去掉 `is_directory` 判定后，本用例会读到目录上的正文并返回 `Some`，红。
    #[tokio::test]
    async fn test_read_attachment_directory_is_none() {
        let pkg = uri(&["pkg"]);
        let dir = uri(&["pkg", "assets"]);
        let mock = MockVfs::new();
        mock.set_content(&pkg, ContentLevel::Detail, "# 入口");
        mock.add_directory(&pkg, &dir);
        mock.set_content(&dir, ContentLevel::Detail, "目录条目上写着点东西");
        let vfs: Arc<dyn VirtualFileSystem> = Arc::new(mock);

        let manager = SkillManager::new(vfs);
        assert!(
            manager
                .read_attachment("pkg", "assets")
                .await
                .unwrap()
                .is_none(),
            "目录不是可读附件，应返回 None 而不是抛错"
        );
    }

    /// `skill.json` 元数据：domain / name / version 从文件里读出来。
    ///
    /// 判别力：去掉 `read_meta` 调用后 meta 全是默认值，本用例立刻变红——
    /// 那意味着技能页继续显示「name=id、version=1.0.0」的假值、前缀索引也拿不到 domain。
    #[tokio::test]
    async fn test_list_available_skills_reads_meta_json() {
        let skill_root = uri(&[]);
        let dir = uri(&["pack-skill"]);
        let meta = uri(&["pack-skill", crate::skills::SKILL_META_FILE]);
        let mock = MockVfs::new();
        mock.add_directory(&skill_root, &dir);
        mock.add_entry_with_content(
            &dir,
            &meta,
            "元数据",
            r#"{"name":"Bevy ECS","domain":"rust","version":"0.20.1","source":"gamedev-skills"}"#,
        );
        mock.set_content(&dir, ContentLevel::Abstract, "ECS 组织与调试");
        let vfs: Arc<dyn VirtualFileSystem> = Arc::new(mock);

        let manager = SkillManager::new(vfs);
        let skills = manager.list_available_skills().await.unwrap();
        let s = skills
            .iter()
            .find(|s| s.id == "pack-skill")
            .expect("技能应被列出");
        assert_eq!(s.meta.name.as_deref(), Some("Bevy ECS"));
        assert_eq!(s.meta.domain.as_deref(), Some("rust"));
        assert_eq!(s.meta.version.as_deref(), Some("0.20.1"));
        assert_eq!(s.meta.source.as_deref(), Some("gamedev-skills"));
    }

    /// 旧形态技能没有 `skill.json`：meta 全默认，不报错、不影响其它字段。
    #[tokio::test]
    async fn test_list_available_skills_without_meta_defaults() {
        let skill_root = uri(&[]);
        let dir = uri(&["legacy"]);
        let mock = MockVfs::new();
        mock.add_directory(&skill_root, &dir);
        mock.set_content(&dir, ContentLevel::Abstract, "旧形态摘要");
        let vfs: Arc<dyn VirtualFileSystem> = Arc::new(mock);

        let manager = SkillManager::new(vfs);
        let skills = manager.list_available_skills().await.unwrap();
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].meta, SkillMeta::default());
        assert_eq!(skills[0].description, "旧形态摘要");
    }

    /// 读附件正文；非法路径（`..` / 绝对路径）必须被拒绝。
    ///
    /// 这条路径来自 HTTP 查询参数，不做校验就是任意路径读取。
    #[tokio::test]
    async fn test_read_attachment_reads_and_rejects_escape() {
        let dir = uri(&["bevy-ecs"]);
        let ref_file = uri(&["bevy-ecs", "references", "queries.md"]);
        let mock = MockVfs::new();
        mock.set_content(&dir, ContentLevel::Detail, "# 入口");
        mock.set_content(&ref_file, ContentLevel::Detail, "# 查询与调度");
        let vfs: Arc<dyn VirtualFileSystem> = Arc::new(mock);

        let manager = SkillManager::new(vfs);
        assert_eq!(
            manager
                .read_attachment("bevy-ecs", "references/queries.md")
                .await
                .unwrap()
                .as_deref(),
            Some("# 查询与调度")
        );
        // 不存在的附件 → None（不是错误）
        assert!(manager
            .read_attachment("bevy-ecs", "references/nope.md")
            .await
            .unwrap()
            .is_none());
        // 路径穿越必须被拒
        for bad in ["../secret.md", "references/../../secret.md", "/etc/passwd"] {
            let err = manager.read_attachment("bevy-ecs", bad).await;
            assert!(err.is_err(), "非法路径 {bad} 必须被拒绝");
        }
    }

    /// 旧形态技能没有子条目 → 附件清单为空（不报错、不影响 call_skill）。
    #[tokio::test]
    async fn test_list_attachments_empty_for_legacy_skill() {
        let dir = uri(&["legacy-skill"]);
        let mock = MockVfs::new();
        mock.set_content(&dir, ContentLevel::Detail, "# 节点正文");
        let vfs: Arc<dyn VirtualFileSystem> = Arc::new(mock);

        let manager = SkillManager::new(vfs);
        assert!(manager
            .list_attachments("legacy-skill")
            .await
            .unwrap()
            .is_empty());
        // 技能根本不存在时同样返回空表
        assert!(manager.list_attachments("nope").await.unwrap().is_empty());
    }

    /// 回归测试：**文件形态**技能（`skill/{id}` 是文件）同样要被列出。
    ///
    /// 判别力：`list_available_skills` 若恢复成只认 `is_directory()`，本用例立刻
    /// 变红——现网 44 个技能正是这种形态，漏掉它们等于技能面板与上下文注入
    /// 看不到绝大部分技能。
    #[tokio::test]
    async fn test_list_includes_file_shaped_skills() {
        let skill_root = TianyanUri::new(ContextNamespace::Skill, vec![]);
        let file_skill = TianyanUri::new(ContextNamespace::Skill, vec!["file_skill".to_string()]);
        let mock = MockVfs::new();
        mock.add_entry(&skill_root, &file_skill);
        mock.set_content(&file_skill, ContentLevel::Abstract, "文件形态技能摘要");
        let vfs: Arc<dyn VirtualFileSystem> = Arc::new(mock);

        let manager = SkillManager::new(vfs);
        let skills = manager.list_available_skills().await.unwrap();
        assert!(
            skills.iter().any(|s| s.id == "file_skill"),
            "文件形态技能必须被列出，实际: {:?}",
            skills.iter().map(|s| s.id.as_str()).collect::<Vec<_>>()
        );
    }

    /// 回归测试：归档目录（`skill/_archive`）不得被当成技能列出。
    #[tokio::test]
    async fn test_list_skips_archive_dir() {
        let skill_root = TianyanUri::new(ContextNamespace::Skill, vec![]);
        let archive_uri = TianyanUri::new(
            ContextNamespace::Skill,
            vec![crate::skills::ARCHIVE_PREFIX.to_string()],
        );
        let mock = MockVfs::new();
        mock.add_directory(&skill_root, &archive_uri);
        let vfs: Arc<dyn VirtualFileSystem> = Arc::new(mock);

        let manager = SkillManager::new(vfs);
        let skills = manager.list_available_skills().await.unwrap();
        assert!(skills.is_empty(), "_archive 不应被列为技能");
    }

    /// 归档：`skill/{id}` → `skill/_archive/{id}`；不存在或重复归档返回 false。
    #[tokio::test]
    async fn test_archive_skill_moves_to_archive() {
        let skill_root = TianyanUri::new(ContextNamespace::Skill, vec![]);
        let skill = TianyanUri::new(ContextNamespace::Skill, vec!["old-skill".to_string()]);
        let mock = Arc::new(MockVfs::new());
        mock.add_entry(&skill_root, &skill);
        mock.set_content(&skill, ContentLevel::Detail, "# 正文");
        let vfs: Arc<dyn VirtualFileSystem> = mock.clone();

        let manager = SkillManager::new(vfs);
        assert!(
            manager.archive_skill("old-skill").await.unwrap(),
            "存在的技能应归档成功"
        );

        let calls = mock.move_calls();
        assert_eq!(calls.len(), 1, "应发生一次 move_entry");
        assert_eq!(calls[0].0, "tianyan://skill/old-skill");
        assert_eq!(calls[0].1, "tianyan://skill/_archive/old-skill");

        assert!(
            !manager.archive_skill("not-exist").await.unwrap(),
            "不存在的技能返回 false"
        );
        assert!(
            !manager
                .archive_skill(crate::skills::ARCHIVE_PREFIX)
                .await
                .unwrap(),
            "保留名不得归档"
        );
    }
}
