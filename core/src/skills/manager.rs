//! VFS 技能管理器。
//!
//! 技能 = VFS `skill/` 命名空间下的方法论文档（content.md + abstract.md）。
//! 本模块提供发现（L0 摘要列表）与读取（L2 详情）能力，是技能的唯一读入口。

use std::sync::Arc;

use crate::common::error::Result;
use crate::common::types::{system_paths, ContentLevel, ContextNamespace, TianyanUri};
use crate::vfs::VirtualFileSystem;

/// 技能摘要信息。
#[derive(Debug, Clone)]
pub struct SkillSummary {
    /// 技能 ID。
    pub id: String,
    /// 技能描述（L0 摘要）。
    pub description: String,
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
            skills.push(SkillSummary {
                id,
                description,
                access_count: entry.metadata.access_count,
                last_accessed: entry.metadata.last_accessed,
            });
        }
        Ok(skills)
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

    /// 列出技能包里的附属文件（入口之外的一切子条目）。
    ///
    /// 只下探一层分组目录（`references/`、`scripts/`、`assets/` 这类）：技能包的
    /// 结构约定就是「入口 + 若干分组」，再深既没有约定也没有收益。
    ///
    /// `hint` 取子条目自己的 L0 摘要（`ContextEntry::abstract_content`，`list`
    /// 已经把它带回来，不需要再逐条读一次）。旧形态技能没有子条目 → 返回空表。
    pub async fn list_attachments(&self, skill_id: &str) -> Result<Vec<SkillAttachment>> {
        let root = TianyanUri::new(ContextNamespace::Skill, vec![skill_id.to_string()]);
        if !self.vfs.exists(&root).await? {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in self.vfs.list(&root).await? {
            let name = entry.uri().path().last().cloned().unwrap_or_default();
            if name.is_empty() || name == crate::skills::SKILL_ENTRY_FILE {
                continue;
            }
            if entry.metadata.is_directory {
                for child in self.vfs.list(entry.uri()).await? {
                    let child_name = child.uri().path().last().cloned().unwrap_or_default();
                    if child_name.is_empty() {
                        continue;
                    }
                    out.push(SkillAttachment {
                        path: format!("{name}/{child_name}"),
                        hint: child.abstract_content.clone().unwrap_or_default(),
                    });
                }
            } else {
                out.push(SkillAttachment {
                    path: name,
                    hint: entry.abstract_content.clone().unwrap_or_default(),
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

    /// 附件清单：入口被排除，分组目录下探一层，hint 取子条目的 L0 摘要。
    #[tokio::test]
    async fn test_list_attachments_excludes_entry_and_walks_groups() {
        let skill_root = uri(&[]);
        let dir = uri(&["bevy-ecs"]);
        let entry = uri(&["bevy-ecs", crate::skills::SKILL_ENTRY_FILE]);
        let refs_dir = uri(&["bevy-ecs", "references"]);
        let ref_file = uri(&["bevy-ecs", "references", "queries-and-scheduling.md"]);
        let loose_file = uri(&["bevy-ecs", "NOTES.md"]);
        let mock = MockVfs::new();
        mock.add_directory(&skill_root, &dir);
        mock.add_directory(&dir, &refs_dir);
        mock.add_entry(&dir, &entry);
        mock.add_entry_with_abstract(&dir, &loose_file, "散落的备注");
        mock.add_entry_with_abstract(&refs_dir, &ref_file, "查询冲突与调度的深入细节");
        let vfs: Arc<dyn VirtualFileSystem> = Arc::new(mock);

        let manager = SkillManager::new(vfs);
        let files = manager.list_attachments("bevy-ecs").await.unwrap();
        assert_eq!(
            files,
            vec![
                SkillAttachment {
                    path: "NOTES.md".to_string(),
                    hint: "散落的备注".to_string(),
                },
                SkillAttachment {
                    path: "references/queries-and-scheduling.md".to_string(),
                    hint: "查询冲突与调度的深入细节".to_string(),
                },
            ],
            "入口 SKILL.md 不应出现在附件里，分组目录应下探一层"
        );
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
