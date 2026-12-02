//! 可注入上下文类型。
//!
//! 定义 ContextPipeline 填充、ContextAssembler 组装使用的可注入上下文结构。
//! 该类型原本位于 `agent::session_state`，提取到此处以消除 `context` → `agent` 的倒置依赖。
//!
//! `Serialize`/`Deserialize` 用于会话快照持久化（SessionHeader）：
//! 前缀内容（soul/rules/memories）随会话固化，重启后沿用同一份，
//! 不重新检索——保证旧会话前缀稳定，prompt 缓存不失效。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// 可用技能的 L0 条目（前缀注入用）。
///
/// 只带 id 与一句摘要：模型据此判断「该不该为这件事调 `call_skill`」；
/// 技能正文（L2，平均 2.5 KB）不进前缀，按需加载——渐进式披露的前半段。
///
/// `description` 是技能 abstract 的**原文**（不截断）：清单全量常驻前缀，所以
/// 体积靠 abstract 本身写短来控制，不靠读取侧裁剪——见
/// [`crate::skills`](crate::skills) 模块文档的「abstract 写法」一节。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InjectableSkill {
    /// 技能 ID（`call_skill` 的入参）。
    pub id: String,
    /// L0 摘要（一句话说清「这技能解决什么问题」）。
    pub description: String,
    /// 领域（`gamedev` / `rust` / `general` …；`None` = 未分类）。
    ///
    /// 渲染侧据此决定走「领域索引」还是「逐条摘要」：
    /// - 有 domain 的技能 → 按领域折叠成一行（名字用 `/` 分隔，只列前几个）；
    /// - 无 domain 的技能（现网 81 个存量） → **仍逐条列摘要**，能力零退化。
    ///
    /// 与 `description` 同属准静态内容（domain 由导入/运维脚本写入，运行期不变），
    /// 因此进前缀不会造成 prompt 缓存抖动。**不要**在这里带 `access_count`
    /// 之类的动态量：读一次技能就会变，整段前缀缓存当场失效。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
}

/// 可注入的上下文内容，由 ContextPipeline 填充，由 ContextAssembler 组装使用。
///
/// `PartialEq` 用于「前缀是否实际变化」判定（工作集写收口 ③：无关字段更新
/// 不得导致前缀白失效、打掉 prompt 缓存）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InjectableContext {
    /// 智能体核心人格（soul.md）。
    pub soul: String,
    /// 项目指令（会话绑定工作目录下的 AGENTS.md；无则空）。
    ///
    /// 会话首次加载上下文时读取一次（会话绑定工作目录后不变），
    /// 随快照持久化（旧快照缺省空，向后兼容）。
    #[serde(default)]
    pub project_instructions: String,
    /// 会话绑定工作目录（`None` = 未绑定）。
    ///
    /// 渲染成系统前缀里的「## 当前环境」段，让模型知道相对路径的基准。
    /// 工作目录在会话生命周期内**不变**（用户确认「只要确定就不会更换」），
    /// 故可安全进前缀、不引起 prompt 缓存抖动。旧快照缺该字段 → `None`。
    #[serde(default)]
    pub working_directory: Option<String>,
    /// 工作目录异常说明（`Some` = 会话绑定的目录已失效 / 无可用目录）。
    ///
    /// 渲染时并入「## 当前环境」段，让模型知道该提醒用户而不是瞎试：
    /// 旧实现把「绑定目录失效」与「从未绑定」压成同一个 `None`，模型只能看到
    /// 一个不存在的路径（或什么都没有），于是对着它反复试错。
    ///
    /// 与 [`Self::working_directory`] **同源**：两者都由
    /// `WorkingDirectory`（`common::types::working_directory`）一次性产出——
    /// 探测根、环境段路径、警示文案不可能互相矛盾。
    #[serde(default)]
    pub working_directory_warning: Option<String>,
    /// 经验与方法论。
    pub rules_and_experiences: Vec<String>,
    /// 用户画像与环境事实。
    pub memories: Vec<String>,
    /// 可用技能清单（L0：id + 摘要）。
    ///
    /// 技能是**准静态内容**（增删以周计，正文更新不改 id），进前缀不会造成
    /// prompt 缓存抖动；会话级固化（`AgentCore::ensure_injectable`）保证同一
    /// 会话内逐字不变，压缩点才刷新。旧快照缺该字段 → 空（不注入技能段）。
    #[serde(default)]
    pub skills: Vec<InjectableSkill>,
    /// 最后更新时间。
    pub last_updated: DateTime<Utc>,
}

impl InjectableContext {
    /// 创建空的注入上下文。
    pub fn new() -> Self {
        Self {
            last_updated: Utc::now(),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// serde 向后兼容：旧快照 JSON（无 `working_directory` 字段）必须能反序列化，
    /// 且该字段取 `None`（不注入环境段、不报错）。
    ///
    /// 判别力：去掉字段上的 `#[serde(default)]` 后本用例直接反序列化失败
    /// （`missing field 'working_directory'`）——升级后读旧会话即崩。
    #[test]
    fn test_deserialize_legacy_snapshot_without_working_directory() {
        let legacy = r#"{
            "soul": "you are tianyan",
            "project_instructions": "项目规范",
            "rules_and_experiences": ["先读后写"],
            "memories": ["用户偏好 Rust"],
            "last_updated": "2026-01-02T03:04:05Z"
        }"#;
        let ctx: InjectableContext = serde_json::from_str(legacy).unwrap();
        assert_eq!(ctx.soul, "you are tianyan");
        assert_eq!(ctx.project_instructions, "项目规范");
        assert_eq!(ctx.rules_and_experiences, vec!["先读后写".to_string()]);
        assert_eq!(ctx.memories, vec!["用户偏好 Rust".to_string()]);
        assert_eq!(
            ctx.working_directory, None,
            "旧快照缺该字段 → None（不注入环境段）"
        );
        assert_eq!(
            ctx.working_directory_warning, None,
            "旧快照缺警示字段 → None（不注入警示）"
        );
    }

    /// 新快照往返：带工作目录写入后读回一致（字段真的落了库，不是只在内存里）。
    #[test]
    fn test_roundtrip_with_working_directory() {
        let ctx = InjectableContext {
            soul: "soul".to_string(),
            working_directory: Some("F:\\work\\git\\tianyan".to_string()),
            working_directory_warning: Some("⚠️ 绑定目录已失效".to_string()),
            ..Default::default()
        };
        let json = serde_json::to_string(&ctx).unwrap();
        let back: InjectableContext = serde_json::from_str(&json).unwrap();
        assert_eq!(
            back.working_directory.as_deref(),
            Some("F:\\work\\git\\tianyan")
        );
        assert_eq!(
            back.working_directory_warning.as_deref(),
            Some("⚠️ 绑定目录已失效"),
            "警示文案同样落盘（快照复用，重启后模型仍能看到事实）"
        );
        assert_eq!(back, ctx);
    }

    /// 技能清单往返：id + 摘要随快照落盘（否则重启后技能段整段消失）。
    ///
    /// 旧快照缺 `skills` 字段的兼容性由上一个用例覆盖（同一份 legacy JSON
    /// 没有 `skills` 键，`#[serde(default)]` 缺失即反序列化失败）。
    #[test]
    fn test_roundtrip_with_skills() {
        let ctx = InjectableContext {
            skills: vec![InjectableSkill {
                id: "planning".to_string(),
                description: "把需求拆成可执行步骤".to_string(),
                domain: None,
            }],
            ..Default::default()
        };
        let json = serde_json::to_string(&ctx).unwrap();
        let back: InjectableContext = serde_json::from_str(&json).unwrap();
        assert_eq!(back.skills.len(), 1, "技能清单必须随快照往返");
        assert_eq!(back.skills[0].id, "planning");
        assert_eq!(back, ctx);
    }
}
