//! 技能模块。
//!
//! 技能 = **方法论文档**（VFS `skill/` 命名空间），不是可执行单元：
//!
//! - **写**：技能由 bootstrap 预置（`planning`）与外部导入写入 VFS。两种形态并存：
//!   - **真包**（业界 Agent Skills 形状）：`skill/{id}/SKILL.md`（入口正文）+
//!     `skill/{id}/references/*`（附属文件，按需读）+ 根条目的 L0 摘要
//!     （`skill/{id}`）——导入用 `tools-ops` 的 `skill_import --pack`；
//!   - **单文档**（历史形态，现网存量）：正文直接存在 `skill/{id}` 节点上，
//!     根条目同时承载 L0 摘要。
//!
//! 读侧 [`SkillManager::entry_uri`] 是两种形态的**唯一入口解析点**（真包优先读
//! `SKILL.md`，否则读节点自身），[`SkillManager::list_attachments`] 给出真包的
//! 附件清单——`call_skill` 据此把「入口正文 + 附件路径」一起交给模型，附件正文
//! 按需 `vfs_read`（渐进披露第三层）。
//!
//! 旧“GEPA 技能自学习引擎”（`skills/learning`，~1100 行）已删除：全仓无生产消费方，
//! 且其 `apply_evaluation` 的 Deprecate 分支用 `write_content` **覆盖写**——会把技能
//! 正文替换成弃用标记（销毁内容）。
//! - **读**：[`SkillManager`] 从 VFS 发现技能（L0 摘要）与读取内容（L2 详情）；
//!   `call_skill` 工具直接读 VFS 返回内容，由 LLM 参考后自行用工具执行。
//! - **质量评审：旧范式已退役**（ADR-049 期 4c）。历史上有「技能使用复审」契约
//!   （`SkillReviewPort` 只读端口 + `SkillReview` 记录形状，评审实现曾在
//!   `plugins/policy-review`），已随「LLM 打分 + score/verdict」范式整体删除。技能
//!   质量判断改由**演化智能体**（`plugins/task-evolution`）依据「技能使用统计 +
//!   用户原话材料 + 技能清单」自主完成，不再需要预先算一个分数。残留只剩
//!   [`REVIEWS_PREFIX`]（见其文档）。
//!
//! 技能没有 handler、没有执行语义——文件/命令/网络等能力由 Agent 内置工具
//! 直接覆盖，技能只承载"怎么做"的方法论。
//!
//! # abstract 写法（L0 契约）
//!
//! 技能清单**全量**进 system 前缀（渐进式披露的「发现」环节：模型必须知道
//! 有哪些方法论可调，否则无从查起），所以每条 abstract 的前缀成本是**常驻**的。
//! 因此 abstract 只写**一句话**：
//!
//! - **什么场景用 + 它给什么**（`场景 → 方法`），不写"本文介绍…""该指南说明…"
//!   这类元描述——那种写法既不告诉模型何时该用，还把前缀成本翻几倍；
//! - 目标 **≤ 60 字符**（一行清单）。展开说明、步骤、反模式、来源都在 L2 正文里，
//!   模型调 [`crate::skills::SkillManager::read_skill`]（`call_skill`）时才付那份成本；
//! - 例：`排查 bug / 改动没生效：先造红得起来的反馈回路再谈假设`
//!
//! **不接受"读取侧截断"来省前缀**（试过：按首句切 + 上限截断，现网 34/60 条被
//! 切在引号或括号中间，读起来比没有更难判断）。截断是把写入侧的毛病转嫁给每一次
//! 请求——源头写短才是根治。

mod manager;

pub use manager::{SkillManager, SkillSummary};
/// 技能 abstract 的字符上限（契约值，用于写入侧告警；**不做读取侧截断**）。
/// 技能包入口文件名（真包形态：`skill/{id}/SKILL.md`）。
///
/// 与业界 Agent Skills 的目录约定一致（`SKILL.md` + `references/` + `scripts/`）：
/// 入口承载方法论正文，附属文件按需读取。旧形态（正文直接存 `skill/{id}` 节点自身）
/// 继续被 [`SkillManager::read_skill`] 兼容——现网 81 个技能全是那种形状，不做一次性切换。
pub const SKILL_ENTRY_FILE: &str = "SKILL.md";

/// 技能元数据文件名（`skill/{id}/skill.json`，可选）。
///
/// 真包才带这个文件，形状是 `{ name?, domain?, version?, source? }`：
/// - `domain` 供**前缀领域索引**分组（`gamedev` / `rust` / `gnn` …，缺省归 `general`）；
/// - `name` / `version` / `source` 供技能页展示（此前这三处是硬编码占位值：
///   `name` 取 id、`category` 恒 `"custom"`、`version` 恒 `"1.0.0"`）。
///
/// 读侧在 [`SkillManager::list_available_skills`] 里解析一次：`list` 已经把
/// `detail_content` 带回来，**零额外往返**。缺该文件 = 旧形态技能，字段全取默认。
pub const SKILL_META_FILE: &str = "skill.json";

/// 技能 abstract 的字符上限（契约值，用于写入侧告警；**不做读取侧截断**）。
///
/// 技能清单**全量**进 system 前缀，每条 abstract 的前缀成本是**每轮都付**的。
/// 实测代价：现网 60 条按「描述 | 适用场景: … | 来源: evolution」拼接，合计
/// 12,526 字符（均值 208 字）≈ 6.6K tokens，占固定前缀四成——而其中真正被用到
/// 的只有 28 条。一句话（场景 + 用途）+ 来源标记 ≈ 60 字符，60 条合计约 3.6K
/// 字符 ≈ 1K tokens。
pub const SKILL_ABSTRACT_MAX_CHARS: usize = 60;

/// 评审记录目录名（技能发现时过滤）。
///
/// **契约退役后仍保留**（ADR-049 期 4c）：历史上的评审记录曾写在这里
/// （`tianyan://skill/_reviews/<id>.jsonl`），`SkillManager` 必须继续把它排除在技能列表外
/// ——否则存量数据会在某天被当成一个叫 `_reviews` 的技能列出来。
pub const REVIEWS_PREFIX: &str = "_reviews";

/// 归档目录名（技能软删除）。
///
/// 归档 = 把 `skill/{id}` 移到 `skill/_archive/{id}`：内容与向量点随
/// `move_entry` 一起迁移（可恢复），但归档子路径被
/// `system_paths::is_system_path` 排除，因此归档后不再出现在技能列表、
/// 检索结果与上下文前缀中。
pub const ARCHIVE_PREFIX: &str = "_archive";
