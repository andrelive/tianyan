//! 自演化任务（ADR-017：每日演化智能体任务）。
//!
//! 三阶段编排（单实例、串行）：
//! - 阶段 0 采集：水位线（TaskStateStore）+ 当前注册表清单（记忆/技能/规则/角色）；
//! - 阶段 1 综述：注入的 EvolutionReviewExecutor（server 实现：委托/唤醒智能体）
//!   产出结构化 diff 计划（JSON）；
//! - 阶段 2 记账提交：应用增删改（软删除 _archive/ + 演化报告 + 水位线）。
//!
//! 提议/提交分离：综述智能体的工具白名单只读（执行统计/会话回忆/VFS 只读），
//! 无法直接修改注册表——增删改必须经本任务应用（架构上强制，ADR-017 决策 2）。
//!
//! 契约 [`EvolutionReviewExecutor`] 在 core（`tianyan::scheduler`，ADR-049 期 2 序 5b）：
//! 实现是 server 侧业务，本 crate 只消费契约——见 crate 文档。

use std::sync::Arc;

use async_trait::async_trait;

use tianyan::common::error::{Result, TianyanError};
use tianyan::common::llm_judge::parse_llm_json;
use tianyan::common::types::{
    memory_paths, sanitize_slug, AgentPath, ContentLevel, ContextNamespace, MemoryCategory,
    MemoryEntry, TianyanUri,
};
use tianyan::db::stats::SkillStats;
use tianyan::observability::usage_stats::UsageStats;
use tianyan::role_store::RoleStore;
use tianyan::roles::{AgentRole, RoleSource, RoleStatus};
use tianyan::scheduler::{EvolutionReviewExecutor, TaskContext, TaskHandler, TaskResult};
use tianyan::session::types::RecallMessage;

/// 近期会话增量材料：候选拉取上限（跨会话、最近优先；SQL 层）。
const DIGEST_CANDIDATE_LIMIT: usize = 2000;
/// 近期会话增量材料：最多展示的会话数（最近活跃优先）。
const DIGEST_MAX_SESSIONS: usize = 5;
/// 近期会话增量材料：单会话最多展示的消息条数（取最近）。
const DIGEST_MAX_MSGS_PER_SESSION: usize = 6;
/// 压缩点摘要的文本前缀（`context::pipeline::compress_for_session` 的生产包装；
/// `extract_marker_summary` 亦按此前缀剥壳——是既成契约，不是展示约定）。
const SUMMARY_PREFIX: &str = "[对话摘要]";

/// 演化推断的置信度（ADR-062 §2.2 的来源分级：用户口述 1.0 / 演化推断 0.6 /
/// 模型自述 0.4）。写进 `vfs_facts.confidence`，决定同主题冲突时谁胜出。
const EVOLUTION_CONFIDENCE: f32 = 0.6;
/// 候选合并组材料：单期最多列出的组数（组数 × 成员数 × 字符数会乘起来，必须截）。
const MERGE_SOURCE_GROUPS: usize = 6;
/// 候选合并组材料：单个成员正文的字符上限（够判「是不是同一件事」+ 够归纳，不做全量导出）。
const MERGE_SOURCE_CHARS: usize = 600;
/// 注册表清单的区域数（每期只展开一个，游标轮转——见 [`EvolutionTask::collect_inventory`]）。
const INVENTORY_REGION_COUNT: usize = 4;
/// 清单分区游标的状态名（`TaskStateStore`；任务私有状态，不新增状态文件）。
const INVENTORY_CURSOR_STATE: &str = "inventory_cursor";
/// 工具健康度材料：最多列出的工具数（按调用次数降序；材料是给人读的，不是全量导出）。
const TOOL_HEALTH_LIMIT: usize = 15;
/// 工具健康度材料：判定「失败率偏高」的最小调用次数——低于此不构成证据（证据门控）。
const TOOL_HEALTH_MIN_CALLS: u64 = 10;
/// 工具健康度材料：**成功率下限**（低于此值才标「失败率偏高，须处置」）。
///
/// 即容忍最多 20% 的失败——工具失败有偶发性，失败率 20% 以下先不动。
/// （原名 `TOOL_HEALTH_BAD_RATE` 与判据方向相反，易误读为「失败率阈值」。）
const TOOL_HEALTH_SUCCESS_FLOOR: f64 = 0.80;

/// 上期回看的条目上限（材料是给人读的，不是全量导出）。
const REVIEW_LIMIT: usize = 20;
/// 近期会话增量材料：单条**用户原话**的字符上限。
const DIGEST_MAX_MSG_CHARS: usize = 300;
/// 近期会话增量材料：单条**历史摘要**（压缩点，`[对话摘要]` 开头）的字符上限。
///
/// 摘要信息密度远高于单条原话（一段覆盖整段会话），故给更宽的预算——
/// 截到 300 字只剩开头，会失去"最大化获得会话信息"的意义。
const DIGEST_MAX_SUMMARY_CHARS: usize = 1200;
/// 近期会话增量材料：总字符预算（超出预算的会话整体省略并注明）。
///
/// 2026-09-30 上调 9000 → 12000：材料改为"压缩点摘要 + 用户原话"后，摘要单条
/// 1.2k 字符；若仍按 9k 预算，多会话场景会把后面的会话**连用户原话一起**省略。
const DIGEST_MAX_TOTAL_CHARS: usize = 12000;
/// 无水位线（首次运行）时的增量回看窗口（小时）。
const DIGEST_INITIAL_WINDOW_HOURS: i64 = 72;

/// 单期最多执行的删除条数。
///
/// 依据（2026-11-09 只读诊断）：29 天写入 243 条、删除 236 条（比 0.97），单日最高
/// 删除 19 条（2026-10-20）——「一期集中重写」是摆动的主要形态之一，速率上限直接
/// 压掉它。超出的不是丢弃，而是留在待删清单等下一期（见 [`gate_deletions`]）。
const DELETION_CONFIRM_LIMIT: usize = 5;

/// 待删条目最多被提议几期（达到即**强制确认**，避免永远排不上队）。
const PENDING_MAX_PROPOSALS: u32 = 3;

/// 待删清单在任务状态里的名字（落 `memory/events/task_states/{name}.md`）。
///
/// `task_states` 属 `memory_paths::OPERATIONAL_SUBDIRS`，不进摘要与语义检索，
/// 所以这里存 JSON 文本不会污染任何召回。
const PENDING_STATE_NAME: &str = "evolution_pending_deletions";

/// 待确认删除项（跨期确认的载体）。
///
/// **为什么需要它**：删除是软删除（归档到 `_archive/`）、成本为零，于是「今天删、
/// 明天写回」没有代价——实测写入与删除几乎 1:1，演化在原地摆动。首次提议只登记、
/// 不执行，下期仍要删才真正归档：给摆动加上成本，也给模型一次「隔天再看」的机会。
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct PendingDeletion {
    /// 条目类型：`memory` / `skill` / `rule`。
    kind: String,
    /// 条目 id（已归一化）。
    id: String,
    /// 最近一次提议给出的删除理由。
    reason: String,
    /// 首次提议时间（RFC3339）。
    first_seen: String,
    /// 已被提议的期数（含首次）。
    proposals: u32,
}

/// 待删清单（持久化为 JSON 文本）。
#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
struct PendingDeletions {
    /// 待确认的删除项。
    #[serde(default)]
    items: Vec<PendingDeletion>,
}

/// 删除闸门的输出（跨期确认 + 速率上限）。
struct DeletionGate {
    /// 本期真正执行的删除。
    confirmed: Vec<DeletionPlan>,
    /// 本期之后应持久化的待删清单。
    pending: Vec<PendingDeletion>,
    /// 本期新登记（首次提议 / 超速率上限，暂不执行）条数。
    withheld: usize,
    /// 上期提议、本期未再提 → 视为撤回的条数。
    withdrawn: usize,
}

/// 一期演化实际落地的统计（写报告用；也是「摆动」的取数口径）。
#[derive(Debug, Default, Clone, Copy)]
struct PlanApplied {
    /// 成功应用的变更条数（新增 / 更新 / 合并 / 删除）。
    applied: usize,
    /// 写入时查到归档同 id、被取回的条数（= 摆动计数：删过又写回）。
    revived: usize,
}

/// 技能使用统计的回看窗口（天）。与演化任务自身日频匹配：太短（1 天）会因技能使用稀疏
/// 而恒为空，太长（90 天）会让「最近写得怎么样」被老数据淹没。
const SKILL_USAGE_WINDOW_DAYS: u32 = 30;
/// 材料中最多列出的技能条数（按调用次数降序；零调用的技能不在表内，靠「与清单交叉」发现）。
const SKILL_USAGE_LIMIT: usize = 50;
/// 新关系提案的最小引用数：`from` 各候选在候选池里的 `attempts` 合计门槛。
const RELATION_PROPOSAL_MIN_ATTEMPTS: i64 = 3;

/// 记忆 diff 计划项。
#[derive(Debug, Clone, serde::Deserialize)]
struct MemoryPlan {
    action: String,
    category: String,
    content: String,
    #[serde(default)]
    importance: f32,
    #[serde(default)]
    id: Option<String>,
    /// `merge` 动作：被合并（归档）的其它同主题条目 id 列表。
    #[serde(default)]
    merge_from: Vec<String>,
    /// 结构化事实（ADR-062 §2.2：一条记忆至少声明一条）。
    ///
    /// 缺省为空时仍写正文，但会 `warn!`：该条目因此不参与「同主题单活值」判断
    /// （见 `MemoryWriter::write` 的降级语义）。
    #[serde(default)]
    facts: Vec<PlannedFact>,
    /// 主题键：这条记忆**讲什么**（ADR-063 §8 的 B 路）。
    ///
    /// 与 `facts` 分工：facts 是它主张的实体关系，`topic` 是它讨论的那件事。
    /// 重整靠 `topic` 判同主题——声明了它，同主题合并才有可靠依据；不声明就只能
    /// 靠 id 形态（结构族），而语义 slug 没有结构键。
    #[serde(default)]
    topic: Option<String>,
}

/// 计划里声明的事实三元组。
#[derive(Debug, Clone, serde::Deserialize)]
struct PlannedFact {
    subject: String,
    predicate: String,
    object: String,
}

/// 技能 diff 计划项。
#[derive(Debug, Clone, serde::Deserialize)]
struct SkillPlan {
    action: String,
    id: String,
    name: String,
    description: String,
    content: String,
    #[serde(default)]
    applicable_scenarios: Vec<String>,
}

/// 规则 diff 计划项。
#[derive(Debug, Clone, serde::Deserialize)]
struct RulePlan {
    action: String,
    #[serde(rename = "abstract", default)]
    abstract_text: String,
    content: String,
    /// 语义 slug（可选；可用则构成 `rule-evo-{slug}`，否则回退时间戳命名）。
    #[serde(default)]
    id: Option<String>,
}

/// 角色 diff 计划项。
#[derive(Debug, Clone, serde::Deserialize)]
struct RolePlan {
    action: String,
    id: String,
    #[serde(default)]
    system_prompt: Option<String>,
    #[serde(default)]
    tools: Option<Vec<String>>,
}

/// 删除 diff 计划项（软删除：归档到 _archive/）。
#[derive(Debug, Clone, serde::Deserialize)]
struct DeletionPlan {
    kind: String,
    id: String,
    #[serde(default)]
    reason: String,
}

/// 综述智能体输出的完整 diff 计划。
#[derive(Debug, Clone, serde::Deserialize)]
struct EvolutionPlan {
    #[serde(default)]
    memories: Vec<MemoryPlan>,
    #[serde(default)]
    skills: Vec<SkillPlan>,
    #[serde(default)]
    rules: Vec<RulePlan>,
    #[serde(default)]
    roles: Vec<RolePlan>,
    #[serde(default)]
    deletions: Vec<DeletionPlan>,
    /// 谓词归并（记忆本体 v0 第五批）：候选池里词表外的词 → 归到 16 关系之一
    /// （学成别名，写进 `tianyan://agent/ontology/aliases`）或 `"drop"`（丢弃）。
    #[serde(default)]
    predicate_merges: Vec<PredicateMerge>,
    /// 新关系提案（记忆本体 v0 第六批）：把候选池里确实归不进 16 关系的词立为新关系。
    #[serde(default)]
    relation_proposals: Vec<RelationProposal>,
    #[serde(default)]
    summary: String,
}

/// 新关系提案（记忆本体 v0 第六批）：候选池里无家可归的词 → 提一个新关系
/// （固化进 `tianyan://agent/ontology/relations`）。
#[derive(Debug, Clone, serde::Deserialize)]
struct RelationProposal {
    /// 新关系 id（snake_case）。
    id: String,
    /// 中文标签（正文展示）。
    #[serde(default)]
    label: String,
    /// 单值关系。
    #[serde(default)]
    single: bool,
    /// 为什么要新关系。
    #[serde(default)]
    reason: String,
    /// 归到新关系的候选词（必须来自候选池；合计 attempts ≥ 门槛才固化）。
    #[serde(default)]
    from: Vec<String>,
}

/// 谓词归并项（记忆本体 v0 第五批）。
#[derive(Debug, Clone, serde::Deserialize)]
struct PredicateMerge {
    /// 候选池里的原词（词表外）。
    from: String,
    /// 目标：16 个关系 id 之一，或 `"drop"`。
    to: String,
    #[serde(default)]
    reason: String,
}

/// 自演化任务（ADR-017：每日演化综述 + 记账提交）。
pub struct EvolutionTask {
    executor: Arc<dyn EvolutionReviewExecutor>,
    max_items_per_run: usize,
    /// 使用统计读数来源（技能调用统计材料用；`None` = 未装配 → 材料标注不可用）。
    ///
    /// 从 [`tianyan::scheduler::TaskServices::usage_stats`] 注入：演化任务要在材料里
    /// 带「本期技能使用统计」，而这个能力属于**装配期注入的依赖**（与 `executor`
    /// 同类），因此存在任务自己的字段里，而不是从 [`TaskContext`] 取。
    usage_stats: Option<Arc<UsageStats>>,
}

impl EvolutionTask {
    /// 创建自演化任务。
    ///
    /// executor 为综述执行器（server 装配）；max_items_per_run 为单次
    /// 运行处理上限（注册表清单条目数，防 token 爆炸）。
    pub fn new(executor: Arc<dyn EvolutionReviewExecutor>, max_items_per_run: usize) -> Self {
        Self {
            executor,
            max_items_per_run,
            usage_stats: None,
        }
    }

    /// 注入使用统计（技能调用统计材料的读数来源）。
    ///
    /// 不传时任务照常运行，只是【技能使用统计】一节降级为「无技能调用记录」占位
    /// ——材料缺一节不等于任务失败（与 `session_recall` 未装配同款降级）。
    pub fn with_usage_stats(mut self, stats: Arc<UsageStats>) -> Self {
        self.usage_stats = Some(stats);
        self
    }
}

#[async_trait]
impl TaskHandler for EvolutionTask {
    async fn execute(&self, ctx: &TaskContext) -> TaskResult {
        match self.run_evolution(ctx).await {
            Ok(applied) => TaskResult::success(applied),
            Err(e) => TaskResult::failed(e),
        }
    }

    fn name(&self) -> &str {
        "evolution"
    }
}

impl EvolutionTask {
    /// 三阶段编排：采集 → 综述 → 记账提交。
    async fn run_evolution(&self, ctx: &TaskContext) -> Result<usize> {
        tracing::info!("开始执行自演化任务（ADR-017）");

        // 阶段 0：采集（水位线 + 注册表清单 + 近期会话增量 + 技能使用统计）
        let (last_run_at, last_run_summary) = self.read_watermark(ctx).await;
        // 清单分区游标：本期展开哪个区域（见 `collect_inventory` 的分区理由）
        let inventory_cursor = self.read_inventory_cursor(ctx).await;
        // 阶段 0a：记忆重整计划（ADR-063）。先出计划再采集新材料——重整看的是库的
        // 规模与重复，与本期有没有新对话无关。
        let reorg_plan = self.collect_reorg_plan(ctx).await;
        // 阶段 0b：上期回看（闭环的第 ⑤ 环）——上期改了什么、这期有没有被用。
        let review = self.collect_review(ctx, &last_run_at).await;
        let inventory = self.collect_inventory(ctx, inventory_cursor).await?;
        let consolidate = ctx.config.memory.auto_consolidation;
        let digest = self.collect_recent_digest(ctx, &last_run_at).await;
        let skill_usage = self.collect_skill_usage().await;
        let tool_health = self.collect_tool_health(ctx).await;
        let mut structure = self.collect_structure(ctx).await;
        // 候选池（记忆本体 v0 第四批）：词表外谓词的尝试记录（写入侧拒收时留下）。
        let candidates = self.collect_ontology_candidates(ctx).await;
        if !candidates.is_empty() {
            structure.push_str(&candidates);
        }
        // 阶段 0c：候选合并组的**原文**。放在 `structure` 之后：结构层给「谁和谁像」，
        // 原文给「到底是不是同一件事」——后者才是合并与否的判据。
        let merge_sources = self.collect_merge_sources(ctx, reorg_plan.as_ref()).await;
        let input = self.build_review_input(
            &last_run_at,
            &inventory,
            consolidate,
            &digest,
            &skill_usage,
            &tool_health,
            &structure,
            &review,
            &merge_sources,
        );

        // 阶段 1：综述（智能体产出 diff 计划）
        let plan_text = self
            .executor
            .review(&input)
            .await
            .map_err(|e| TianyanError::Custom(format!("evolution: 综述失败：{e}")))?;
        // 解析失败降级为空计划：综述输出不可解析时不再让整个任务失败
        // （历史教训：模型偶尔以散文回复或把 JSON 写进剪贴板工具，导致
        // 自演化综述从未产出过任何报告/规则/记忆）。降级保证演化报告与
        // 水位线照常落盘，综述原文截断进摘要——失败可回溯、下周期可续跑。
        let plan = match parse_plan(&plan_text) {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "evolution: 综述输出解析失败，按空计划降级（报告照常落盘）"
                );
                EvolutionPlan {
                    memories: Vec::new(),
                    skills: Vec::new(),
                    rules: Vec::new(),
                    roles: Vec::new(),
                    deletions: Vec::new(),
                    predicate_merges: Vec::new(),
                    relation_proposals: Vec::new(),
                    summary: first_line_truncated(&plan_text),
                }
            }
        };

        // 阶段 2：记账提交
        //
        // 删除先进闸门（跨期确认 + 单期速率上限）：首次提议只登记、下期仍提议才执行。
        // 动因（2026-11-09 只读诊断）：29 天写入 243 条、删除 236 条（比 0.97），
        // 单日最高删除 19 条——删了写、写了删在原地摆动，因为软删除成本为零。
        let now = chrono::Utc::now().to_rfc3339();
        let prev_pending = self.read_pending_deletions(ctx).await;
        let gate = gate_deletions(
            &plan.deletions,
            &prev_pending,
            &now,
            DELETION_CONFIRM_LIMIT,
            PENDING_MAX_PROPOSALS,
        );
        let outcome = self.apply_plan(ctx, &plan, &gate.confirmed).await?;
        self.write_pending_deletions(ctx, &gate.pending).await;
        // 材料构成快照（各段规模）：材料不落盘，这一节是核对形态的唯一入口
        let material = Self::render_material_section(
            &inventory,
            inventory_cursor % INVENTORY_REGION_COUNT,
            merge_sources.matches("### 候选组").count(),
            &tool_health,
            &digest,
            &input,
        );
        self.write_report(
            ctx,
            &plan,
            &gate,
            outcome,
            &last_run_summary,
            reorg_plan.as_ref(),
            &material,
        )
        .await?;

        // 水位线更新（G5 跨运行状态）
        let summary = format!(
            "# 演化周期摘要
- 时间: {}
- 应用变更: {}
- 综述摘要: {}
",
            chrono::Utc::now().to_rfc3339(),
            outcome.applied,
            plan.summary
        );
        ctx.task_state.write("evolution", &summary).await?;

        // 游标推进放在**最后**：本期材料已采集、变更已落盘，才推进「看过哪个区域」。
        // 提前推进会因中途失败而白跳过一个区域（那个区域又要等一整轮才轮到）。
        self.advance_inventory_cursor(ctx, inventory_cursor).await;

        tracing::info!(
            applied = outcome.applied,
            deleted = gate.confirmed.len(),
            withheld = gate.withheld,
            withdrawn = gate.withdrawn,
            revived = outcome.revived,
            "演化任务完成"
        );
        Ok(outcome.applied)
    }

    /// 执行记忆重整（ADR-063 阶段 0a）：先生成计划，再执行合并与归档。
    ///
    /// 未注入结构化存储时返回 `None`：重整的候选来自 `vfs_entries.topic` 与
    /// `vfs_facts`，没有它就是空跑。失败只告警——重整是维护动作，不该拖垮本期的
    /// 知识吸收。
    ///
    /// 返回 `(计划, 执行结果)`：计划给报告看「该动什么」，结果给报告看「动了什么、
    /// 什么没动成」——两者都缺一不可，只报计划会让「跑了但没变」查不出原因。
    async fn collect_reorg_plan(
        &self,
        ctx: &TaskContext,
    ) -> Option<(tianyan::memory::ReorgPlan, tianyan::memory::ReorgOutcome)> {
        let db = ctx.db.as_ref()?;
        // 记忆本体 v0：每日先做一遍谓词归并（幂等兜底；启动期已做过一次）。
        // 历史存量与漏网的自由谓词在这里自动收进 16 个受控关系，再进重整。
        match tianyan::memory::normalize_fact_predicates(db).await {
            Ok(outcome) if outcome.changed() => tracing::info!(
                deleted = outcome.deleted,
                rewritten = outcome.rewritten,
                superseded = outcome.superseded,
                "演化任务：事实谓词归并完成（记忆本体 v0）"
            ),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "演化任务：事实谓词归并失败（不影响本期）"),
        }
        // 记忆本体 v0 第七批：事实主语归一为实体 id（幂等兜底；启动期已做过一次）。
        match tianyan::memory::normalize_fact_subjects(db).await {
            Ok(outcome) if outcome.changed() => tracing::info!(
                rewritten = outcome.rewritten,
                deleted = outcome.deleted,
                entities_created = outcome.entities_created,
                "演化任务：事实主语归一完成（记忆本体 v0）"
            ),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "演化任务：事实主语归一失败（不影响本期）"),
        }
        let reorg = tianyan::memory::MemoryReorg::new(db.clone());
        let plan = match reorg
            .plan(tianyan::memory::ReorgLimits::default(), chrono::Utc::now())
            .await
        {
            Ok(plan) => plan,
            Err(e) => {
                tracing::warn!(error = %e, "记忆重整计划生成失败（跳过，不影响演化）");
                return None;
            }
        };
        // 空计划时 `apply` 是纯开销，直接跳过执行。
        let outcome = if plan.is_empty() {
            tianyan::memory::ReorgOutcome::default()
        } else {
            let writer = memory_writer(ctx);
            reorg.apply(&plan, &ctx.vfs, &writer).await
        };
        tracing::info!(
            archive_candidates = plan.archive.len(),
            rule_families = plan.rule_families.len(),
            topics = plan.topics.len(),
            truncated = plan.truncated,
            merged = outcome.merged.len(),
            archived = outcome.archived.len(),
            skipped = outcome.skipped.len(),
            "记忆重整完成"
        );
        Some((plan, outcome))
    }

    /// 采集「候选合并组」的成员原文（CLS 的重放：给模型看来源轨迹，而不是只看摘要）。
    ///
    /// **为什么必须预读**：综述员被要求「合并前先核对成员原文」，而它看到的清单只有
    /// L0 摘要首行。摘要是一句话，两条讲同一件事的记忆摘要往往长得很像却**不该合并**
    /// （一条讲结论、一条讲反例）。只看摘要判别不了，于是合并退化成「把几条正文拼起来
    /// ——条数降了、信息没少、冗余还在」。把正文直接放进材料，判断才有依据：这是
    /// 「归纳」与「拼接」的分界。
    ///
    /// 预算硬约束：组数 × 成员数 × 字符数相乘会失控，按组数截断并在末尾注明未列出的
    /// 组数（不静默丢弃）。
    async fn collect_merge_sources(
        &self,
        ctx: &TaskContext,
        reorg: Option<&(tianyan::memory::ReorgPlan, tianyan::memory::ReorgOutcome)>,
    ) -> String {
        let Some((plan, _)) = reorg else {
            return "（不可用：未注入结构化存储）".to_string();
        };
        if plan.topics.is_empty() {
            return "（本期没有同主题合并候选）".to_string();
        }
        let mut out = String::new();
        for group in plan.topics.iter().take(MERGE_SOURCE_GROUPS) {
            // 冷热标注：同主题组内「有人被命中、它从未」的成员是**冗余证据**，
            // 合并时应优先吸收它们；而全冷（主题没人用）往往只是 abstract 写坏了，
            // 该改描述而不是合并——这两种情况对综述员的处置动作不同，必须在材料里分开。
            let cold_of = |topic: &str| -> std::collections::HashSet<String> {
                plan.topic_cold
                    .iter()
                    .filter(|c| c.topic == topic)
                    .flat_map(|c| c.cold.iter().cloned())
                    .collect()
            };
            let cold_set = cold_of(&group.topic);
            out.push_str(&format!(
                "### 候选组「{}」（{} 条，其中冷 {} 条）\n",
                group.topic,
                group.members.len(),
                cold_set.len()
            ));
            for member in &group.members {
                let Ok(uri) = TianyanUri::parse(member) else {
                    continue;
                };
                let body = match ctx.vfs.read_content(&uri, ContentLevel::Detail).await {
                    Ok(b) if !b.trim().is_empty() => b,
                    _ => {
                        out.push_str(&format!("- `{member}`：（正文不可读）\n"));
                        continue;
                    }
                };
                // 压成单行：材料按段读，多行正文会让「组」的边界看不出来。
                let flat = body.split_whitespace().collect::<Vec<_>>().join(" ");
                let shown: String = flat.chars().take(MERGE_SOURCE_CHARS).collect();
                let ellipsis = if flat.chars().count() > MERGE_SOURCE_CHARS {
                    "…"
                } else {
                    ""
                };
                let tag = if cold_set.contains(member) {
                    "〔冷〕"
                } else {
                    ""
                };
                out.push_str(&format!("- `{member}`{tag}：{shown}{ellipsis}\n"));
            }
            out.push('\n');
        }
        if plan.topics.len() > MERGE_SOURCE_GROUPS {
            out.push_str(&format!(
                "（另有 {} 组候选因预算未列出）\n",
                plan.topics.len() - MERGE_SOURCE_GROUPS
            ));
        }
        out
    }

    /// 采集「上期变更回看」材料（ADR-063 §2.1 的第 ⑤ 环）。
    ///
    /// 闭环的关键在这里：上一周期改了哪些条目、这一周期它们有没有被用，必须回到
    /// 下一周期的输入里。没有这一段，每期都在对着「库的当前快照」重新猜，
    /// 上一期的判断对不对永远没有反馈。
    ///
    /// 判据用时间戳（`updated_at` 时间窗 + `last_accessed` 比较），不新增状态文件。
    async fn collect_review(&self, ctx: &TaskContext, last_run_at: &Option<String>) -> String {
        let Some(db) = ctx.db.as_ref() else {
            return "（不可用：未注入结构化存储）".to_string();
        };
        let Some(since) = last_run_at.as_ref().filter(|s| !s.trim().is_empty()) else {
            return "（首次运行，没有上期可比）".to_string();
        };
        let review = tianyan::memory::MemoryReview::new(db.clone());
        match review.render_section(since, REVIEW_LIMIT).await {
            Ok(text) => text,
            Err(e) => {
                tracing::warn!(error = %e, "上期回看查询失败（本期材料缺这一段）");
                format!("（回看查询失败：{e}）")
            }
        }
    }

    /// 读取上次运行水位线（TaskStateStore）。
    async fn read_watermark(&self, ctx: &TaskContext) -> (Option<String>, Option<String>) {
        match ctx.task_state.read("evolution").await {
            Ok(Some(prev)) => {
                let first_line = Self::watermark_summary_line(&prev);
                let ts_line = prev
                    .lines()
                    .find(|l| l.starts_with("- 时间:"))
                    .map(|l| l.trim_start_matches("- 时间:").trim().to_string());
                (ts_line, Some(first_line))
            }
            Ok(None) => (None, None),
            Err(e) => {
                tracing::warn!(error = %e, "读取演化水位线失败");
                (None, None)
            }
        }
    }

    /// 从水位线文本里取「上次周期的摘要行」（报告 `- 上次周期:` 用）。
    ///
    /// 水位线由本模块写成 `# 演化周期摘要` 标题 + 若干 `- 键: 值` 行，因此原先的
    /// `lines().next()` 永远只拿到标题行——「上次周期」恒等于「# 演化周期摘要」。
    /// 口径：优先 `- 综述摘要:` 那一行（含其续行，遇到下一个 `- 键:` / 标题即止），
    /// 否则退化为首个非空、非标题（`#`）行；都没有则空串。全程 `Option` 处理，无 `unwrap`。
    fn watermark_summary_line(watermark: &str) -> String {
        let mut lines = watermark
            .lines()
            .map(str::trim)
            .skip_while(|l| !l.starts_with("- 综述摘要:"));
        if let Some(first) = lines.next() {
            let mut parts: Vec<&str> = Vec::new();
            if let Some(rest) = first.strip_prefix("- 综述摘要:") {
                let rest = rest.trim();
                if !rest.is_empty() {
                    parts.push(rest);
                }
            }
            for line in lines {
                if line.is_empty()
                    || line.starts_with('#')
                    || (line.starts_with("- ") && line.contains(':'))
                {
                    break;
                }
                parts.push(line);
            }
            let joined = parts.join(" ");
            if !joined.is_empty() {
                return joined;
            }
        }
        watermark
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("- 时间:"))
            .unwrap_or("")
            .to_string()
    }

    /// 读取待删清单（不存在 / 解析失败 → 空清单；不阻塞本期演化）。
    async fn read_pending_deletions(&self, ctx: &TaskContext) -> Vec<PendingDeletion> {
        match ctx.task_state.read(PENDING_STATE_NAME).await {
            Ok(Some(text)) => match serde_json::from_str::<PendingDeletions>(&text) {
                Ok(p) => p.items,
                Err(e) => {
                    tracing::warn!(error = %e, "待删清单解析失败，按空清单处理");
                    Vec::new()
                }
            },
            _ => Vec::new(),
        }
    }

    /// 持久化待删清单（撤回项会被清掉；写入失败只告警——本期的增删改已经落地，
    /// 不该因为状态文件写失败而回滚）。
    async fn write_pending_deletions(&self, ctx: &TaskContext, items: &[PendingDeletion]) {
        let payload = PendingDeletions {
            items: items.to_vec(),
        };
        let text = match serde_json::to_string_pretty(&payload) {
            Ok(text) => text,
            Err(e) => {
                tracing::warn!(error = %e, "待删清单序列化失败");
                return;
            }
        };
        if let Err(e) = ctx.task_state.write(PENDING_STATE_NAME, &text).await {
            tracing::warn!(error = %e, "待删清单写入失败");
        }
    }

    /// 采集近期会话增量材料（水位线之后的新消息）。
    ///
    /// 防重复通读（ADR-017 收敛后的材料修正）：综述的历史会话材料若只依赖
    /// session_recall（关键词回忆、无时间过滤），旧片段会跨运行反复进入输入并
    /// 挤占新内容。本材料按水位线取"自上次运行以来"的新消息（逐会话限量 +
    /// 统一截断），与 session_recall 的按需深挖互补。
    async fn collect_recent_digest(
        &self,
        ctx: &TaskContext,
        last_run_at: &Option<String>,
    ) -> String {
        let Some(recall) = ctx.session_recall.as_ref() else {
            return "（会话增量材料不可用：session_recall 未装配）".to_string();
        };
        let (since_ms, label) = digest_since(last_run_at);
        match recall.recent_since(since_ms, DIGEST_CANDIDATE_LIMIT).await {
            Ok(msgs) => render_recent_digest(&msgs, &label),
            Err(e) => {
                tracing::warn!(error = %e, "演化：近期会话增量采集失败");
                format!("（增量采集失败：{e}；如需回忆请用 session_recall）")
            }
        }
    }

    /// 采集当前注册表清单（记忆/技能/规则/角色 + 各自 L0 摘要首行）。
    ///
    /// memory 为嵌套结构（cases/events/facts 子目录）——递归收集叶子条目；
    /// 其余命名空间为单层文件列表——浅列即可。运维数据子域统一跳过
    /// （非记忆内容，不进综述清单）。
    /// 采集注册表清单——**每期只展开一个区域**，其余只报条目数。
    ///
    /// 为什么分区：四个区域共用一个条目预算时，先列的区域把预算吃光，后面的区域一条
    /// 也进不来；而条目总量（实测 1417 条活跃叶子）已远超「平铺进材料」的合理规模。
    /// 分区后清单规模恒定在 `max_items_per_run` 以内，游标推进保证每个区域都会被轮到。
    ///
    /// 这是 Auto-Dreamer 的 `selected working region`：**先选区域、再深度巩固**，
    /// 而不是每期把全部条目浅扫一遍——浅扫的结果是「都在材料里，但都在最浅一层」。
    ///
    /// `cursor` 由调用方从任务私有状态读出并推进（见 `run_evolution`）；本函数只按它
    /// 取模选区域，不自持状态。
    async fn collect_inventory(&self, ctx: &TaskContext, cursor: usize) -> Result<String> {
        let regions = inventory_regions();
        let focus = cursor % INVENTORY_REGION_COUNT;
        let (label, root) = &regions[focus];

        let mut out = String::new();
        let mut count = 0usize;
        if focus == 0 {
            // memory 走递归叶子采集器（它额外排除运维子域）
            collect_memory_inventory(ctx, root, &mut out, &mut count, self.max_items_per_run, 0)
                .await;
        } else {
            collect_inventory_ns(
                ctx,
                label,
                root,
                &mut out,
                &mut count,
                self.max_items_per_run,
                0,
            )
            .await;
        }
        if count >= self.max_items_per_run {
            out.push_str(&format!(
                "（本期区域已达 {max} 条上限：其余条目轮到下一轮，或按需 list_dir 查看）\n",
                max = self.max_items_per_run
            ));
        }

        // 其余区域只报活跃条目数：模型有 list_dir / vfs_read，需要时可自行深入。
        // 为「可能用不上」的明细占用每期的固定预算是另一头的不经济。
        out.push_str("\n【本期未展开的区域】（活跃条目数；需要时用 list_dir 查看明细）\n");
        for (i, (other_label, other_root)) in regions.iter().enumerate() {
            if i == focus {
                continue;
            }
            let n = count_leaf_entries(ctx, other_root, 0).await;
            out.push_str(&format!("- {other_label}: {n} 条\n"));
        }

        Ok(out)
    }

    /// 读取清单分区游标（缺失/损坏 → 0，即从 memory 开始；不让状态问题阻塞整期演化）。
    async fn read_inventory_cursor(&self, ctx: &TaskContext) -> usize {
        match ctx.task_state.read(INVENTORY_CURSOR_STATE).await {
            Ok(Some(text)) => text.trim().parse::<usize>().unwrap_or(0),
            Ok(None) => 0,
            Err(e) => {
                tracing::warn!(error = %e, "读取清单分区游标失败，本期按 memory 区域展开");
                0
            }
        }
    }

    /// 推进清单分区游标（写失败只告警：最坏是同一区域连看两期）。
    async fn advance_inventory_cursor(&self, ctx: &TaskContext, cursor: usize) {
        let next = (cursor + 1) % INVENTORY_REGION_COUNT;
        if let Err(e) = ctx
            .task_state
            .write(INVENTORY_CURSOR_STATE, &next.to_string())
            .await
        {
            tracing::warn!(error = %e, "写清单分区游标失败，下期仍从本区域开始");
        }
    }

    /// 采集「工具健康度」材料（按工具名的调用次数与失败率）。
    ///
    /// **为什么把工具放进演化视野**：工具层此前完全在循环之外——描述写在 Rust 代码里、
    /// 改不改由人决定，而模型误用只会沉进日志。失败率是**客观信号**（不是模型自评），
    /// 正好满足「没有可靠信号不得改动」的门控：只在调用量足够且失败率显著时才要求处置，
    /// 低于阈值一律不动（工具的偶发失败不值得写规则）。
    ///
    /// 数据来源是 `executions` 表（`tool-pipeline` 的观测监听器写入）；未装配时为空，
    /// 材料给占位而不是「全部零调用」——后者会被读成「所有工具都没人用」。
    async fn collect_tool_health(&self, ctx: &TaskContext) -> String {
        let Some(db) = ctx.db.as_ref() else {
            return "（不可用：未注入结构化存储）".to_string();
        };
        let since = chrono::Utc::now().timestamp() - i64::from(SKILL_USAGE_WINDOW_DAYS) * 86_400;
        let repo = tianyan::db::execution::ExecutionRepo::new(db.clone());
        let stats = match repo.tool_health(Some(since)).await {
            Ok(s) => s,
            Err(e) => return format!("（工具健康度查询失败：{e}）"),
        };
        if stats.is_empty() {
            return format!(
                "（近 {SKILL_USAGE_WINDOW_DAYS} 天无执行记录：GEPA 数据层为空或未装配 tool-pipeline）"
            );
        }
        let mut out = String::new();
        for s in stats.iter().take(TOOL_HEALTH_LIMIT) {
            let failures = s.total.saturating_sub(s.successes);
            let flag =
                if s.total >= TOOL_HEALTH_MIN_CALLS && s.success_rate < TOOL_HEALTH_SUCCESS_FLOOR {
                    "　← 失败率偏高，须处置"
                } else {
                    ""
                };
            out.push_str(&format!(
                "- {}: {} 次 / 失败 {}（{:.1}%）{flag}\n",
                s.tool_name,
                s.total,
                failures,
                (1.0 - s.success_rate) * 100.0
            ));
        }
        if stats.len() > TOOL_HEALTH_LIMIT {
            out.push_str(&format!(
                "（另有 {} 个工具未列出）\n",
                stats.len() - TOOL_HEALTH_LIMIT
            ));
        }
        out
    }

    /// 采集技能使用统计（近 [`SKILL_USAGE_WINDOW_DAYS`] 天）。
    ///
    /// **零调用的技能不在本表里**——这是刻意的：材料的另一节「注册表清单」列出了全部技能，
    /// 智能体交叉比对即可得出「清单里有、统计里没有 = 期间零调用」。因此本方法不查全量技能、
    /// 不做集合差（那会引入第二份「技能清单」口径）。
    async fn collect_skill_usage(&self) -> String {
        let Some(stats) = self.usage_stats.as_ref() else {
            tracing::warn!("演化：usage_stats 未装配，技能使用统计材料降级为占位");
            return format!(
                "（近 {} 天无技能调用记录：usage_stats 未装配）",
                SKILL_USAGE_WINDOW_DAYS
            );
        };
        let top = stats
            .query_top_skills_since(SKILL_USAGE_WINDOW_DAYS, SKILL_USAGE_LIMIT)
            .await;
        render_skill_usage(&top)
    }
}

impl EvolutionTask {
    /// 组装综述输入包（上次运行时间 + 近期会话增量 + 注册表清单 + 综述指令）。
    ///
    /// `consolidate` 对应 `[memory] auto_consolidation`：启用时综述包含
    /// 记忆巩固职责（查重 / 合并归纳），关闭时保持最简写入原则。
    /// 采集结构层概览（ADR-059）：实体统计 / 重复候选 / 事实分布。
    ///
    /// 失败或无数据都返回可读占位——演化不能因为结构层没建好就停摆。
    async fn collect_structure(&self, ctx: &TaskContext) -> String {
        let overview = match ctx.vfs.structure_overview(20).await {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!(error = %e, "演化：读取结构层概览失败，跳过知识状态");
                return "（结构层不可用，本轮按清单治理）".to_string();
            }
        };
        if overview.entities.is_empty()
            && overview.duplicate_pairs.is_empty()
            && overview.fact_subjects.is_empty()
        {
            return "（结构层暂无数据：摘要任务尚未抽取实体，本轮按清单治理）".to_string();
        }
        let mut out = String::new();
        if !overview.entities.is_empty() {
            out.push_str("实体（被引用最多的）：\n");
            for entity in &overview.entities {
                out.push_str(&format!(
                    "- {}（{}，{} 条）\n",
                    entity.name, entity.kind, entity.entry_count
                ));
            }
        }
        if !overview.duplicate_pairs.is_empty() {
            out.push_str("\n重复 / 近重复候选（共享 ≥2 个实体的条目对，先核对再决定合并）：\n");
            for pair in &overview.duplicate_pairs {
                out.push_str(&format!(
                    "- {} ↔ {}（共享 {} 个实体）\n",
                    pair.a, pair.b, pair.shared
                ));
            }
        }
        if !overview.fact_subjects.is_empty() {
            out.push_str("\n同一主体多条事实（可能矛盾，也可能互补——以证据更强者为准）：\n");
            for fact in &overview.fact_subjects {
                out.push_str(&format!("- {}：{} 条\n", fact.subject, fact.count));
            }
        }
        out
    }

    /// 词表外谓词候选池（记忆本体 v0 第四批）：写入侧拒收的 predicate 在这里，
    /// 附 attempts 计数与最近样例——供综述员判断「归到现有 16 个关系之一 / 丢弃」。
    async fn collect_ontology_candidates(&self, ctx: &TaskContext) -> String {
        let Some(db) = ctx.db.as_ref() else {
            return String::new();
        };
        match tianyan::memory::list_predicate_candidates(db, 20).await {
            Ok(list) if !list.is_empty() => {
                let mut out = String::from(
                    "\n【本体候选·词表外谓词】（写入侧因不在 16 个受控关系里被拒收，attempts = 次数）\n可归到 16 关系之一 → 在 predicate_merges 里写 {\"from\": 原词, \"to\": 关系 id}；无意义 → \"to\": \"drop\"；确需新关系 → relation_proposals（from 合计 attempts ≥ 3）\n",
                );
                for c in &list {
                    out.push_str(&format!(
                        "- {}（{} 次；例：{}）\n",
                        c.predicate,
                        c.attempts,
                        c.sample.as_deref().unwrap_or("—")
                    ));
                }
                out
            }
            Ok(_) => String::new(),
            Err(e) => {
                tracing::warn!(error = %e, "演化：读取谓词候选池失败");
                String::new()
            }
        }
    }

    // 七段材料各自独立成节，合成结构体只会把「哪一段没传」变成更难查的错；
    // 与 `ExecutionRepo::record` 同一处理（形参收敛记入债务，等材料段稳定后再收）。
    #[allow(clippy::too_many_arguments)]
    fn build_review_input(
        &self,
        last_run_at: &Option<String>,
        inventory: &str,
        consolidate: bool,
        digest: &str,
        skill_usage: &str,
        tool_health: &str,
        structure: &str,
        review: &str,
        merge_sources: &str,
    ) -> String {
        let last = last_run_at.as_deref().unwrap_or("从未运行（首次演化综述）");
        let consolidation_principle = if consolidate {
            "- 记忆治理（巩固）：写记忆前先查同类——同主题已有条目时用 merge 归纳更新，\n  不要重复新增；发现同主题碎片（≥2 条旧条目）时归纳为一条主题条目，\n  被归纳的旧条目列入 merge_from 一并归档；\n"
        } else {
            ""
        };
        let merge_example = if consolidate {
            ",\n    {\"action\": \"merge\", \"id\": \"既有条目 id（先用 vfs_read 确认）\", \"category\": \"...\", \"content\": \"归纳后的完整内容\", \"importance\": 0.8, \"merge_from\": [\"被合并的其它条目 id\"]}"
        } else {
            ""
        };
        format!(
            r#"你是演化综述员。请完成一次天演自演化综述。

【上次演化运行时间】
{last}

【近期会话增量】
{digest}

【当前注册表清单】（L0 摘要首行；**本期只展开一个区域**，其余区域给了条目数——需要看明细时
用 list_dir / vfs_read 自行下钻。区域按轮转推进，没展开不代表不重要）
{inventory}

【候选合并组·原文】（记忆重整已识别的同主题碎片；**正文已预读**——合并判断必须基于这里的
原文，不得只看摘要。两条摘要长得像并不等于同一件事：一条讲结论、一条讲反例，摘要可以几乎相同）
{merge_sources}

【技能使用统计】（近 {window_days} 天，按调用次数降序；**未出现在本表的技能 = 该期间零调用**，请与上面的技能清单交叉比对）
{skill_usage}

【工具健康度】（近 {window_days} 天，按调用次数降序；失败率 = 失败次数 / 调用次数）
{tool_health}

【上期变更回看】（上期运行之后被改写的条目；「零命中」= 写了但这一周期没人用过）
{review}

【知识状态】（结构层：实体共现与事实分布；**用于判断重复/冲突，不替代上面的清单**）
{structure}

【本期材料构成】（务必区分一手与二手信号）
- `[对话摘要]` 开头的是**压缩点摘要**（二手）：对之前整段会话的概括，用来了解"做过什么"；
  它由模型生成，**不得作为用户偏好或事实的证据**；
- 其余条目是**用户原话**（一手）：用户的偏好、语气、沟通习惯、态度与事实**以这些为准**；
  材料中不会有助手原文——不要把模型自己的输出当作用户偏好。

【本次任务】
1. 阅读【近期会话增量】，识别用户偏好、事实与重复工作模式——这是本期新内容的主要来源；
2. 需要特定细节时用 session_recall 按关键词深挖（更早会话已被前几轮处理，勿重复通读）；
3. 对照上面清单，自行决定查看哪些历史记忆、经验、组织形态；
4. 产出演化计划：新增 / 更新 / 合并 / 删除（记忆、技能、规则、组织形态）；
   **凡【候选合并组·原文】列出的组必须逐组处置**：写一条 merge，`content` 是**归纳后的
   完整内容**——把讲同一件事的重复表述收成一处、把彼此补充的细节留下、把互相矛盾的
   按证据取舍；**不是把成员正文拼起来**，拼接只是搬家，条数降了冗余还在、摘要还变长了。
   若核对原文后确认不该合并（例如一条是结论、一条是它的反例），就在该组某一条上写
   update 说明理由。整组无视 = 碎片继续占库位；
5. 若【知识状态】给出**重复候选**（共享 ≥2 个实体的条目对），先核对再决定：确属重复就用 merge 归纳，不要另写一条；
   同一主体的多条事实若互相矛盾，以证据更强者为准并在 summary 说明取舍。
6. **必须处理【上期变更回看】**：上期写入/改写的条目里，凡「零命中」或「无活跃事实」的，
   逐条判断该改写（表述让人检索不到）、该合并（同主题有别的条目）、还是该归档（确实没用）；
   连续多期零命中的条目不要留在库里。这一节是对你上期判断的唯一反馈，无视它等于每期重猜。
7. **【工具健康度】里标了「失败率偏高」的工具必须处置**：这类失败多半是描述没写清边界
   （什么时候该用、用了会怎样），不是模型能力不足。在【规则】里补一条
   「触发场景 → 动作」的规则来兜住它，或在 `summary` 里写明该改哪条工具描述、怎么改。
   未达阈值（调用 <10 次或失败率 ≤20%）的工具不要动——偶发失败不值得为它写规则。
【输出格式】只输出以下 JSON（不要输出其他内容）。
不要使用任何工具（如 clipboard_write）输出综述结果——最终回复文本必须直接就是 JSON：
{{
  "memories": [{{"action": "add", "category": "preference|decision|fact|entity|pattern|successful_case|failed_case", "id": "英文 kebab-case 语义短名（必填）", "topic": "这条记忆讲的那件事（见写前原则）", "content": "...", "importance": 0.8, "facts": [{{"subject": "稳定实体名（如 用户 / 天演 / 万变）", "predicate": "关系词表 id（16 个之一，见写前原则）", "object": "值"}}]}}{merge_example}],
  "skills": [{{"action": "add|update", "id": "kebab-case", "name": "...", "description": "...", "content": "使用说明（Markdown）", "applicable_scenarios": ["..."]}}],
  "rules": [{{"action": "add", "id": "英文 kebab-case 语义短名（必填）", "abstract": "**触发场景 → 动作**（例：apply_patch 连续两次定位失败 → 停止重试，改用唯一短锚点 apply_edit）", "content": "规则详情（证据 + 做法）"}}],
  "roles": [{{"action": "create|retire", "id": "role-name", "system_prompt": "...", "tools": ["..."]}}],
  "deletions": [{{"kind": "memory|skill|rule", "id": "...", "reason": "删除证据"}}],
  "predicate_merges": [{{"from": "【本体候选】里的原词", "to": "16 关系 id 之一，或 drop", "reason": "..."}}],
  "relation_proposals": [{{"id": "英文 snake_case 关系 id（如 pain_point）", "label": "中文标签", "single": false, "reason": "为什么要新关系", "from": ["候选池里的原词"]}}],
  "summary": "一句话总结本期变更"
}}

【写前原则】
- **每条记忆声明 `topic`（它讲的那件事，8-30 字）**：以后写同一件事时用**同一个**
  `topic`（例如「定时任务旧实例退役」「表格输出偏好」）。重整按 `topic` 找同主题条目
  并合并；不声明或每次换说法，同一件事就会散成多条且无法自动收拢。
- **每条记忆必须声明 `facts`（至少一条）**：`subject` 取稳定实体名（如「用户」「天演」「万变」），
  `predicate` 必须是**关系词表 id**（16 个之一：constraint / preference / method / decision /
  rejected / definition / purpose / cause / result / state / location / depends_on / goal /
  source / attribute / alias；中文别名 约束 / 偏好 / 做法 / 决策 / 否决 / 定义 / 用途 / 原因 /
  结果 / 状态 / 位置 / 依赖 / 目标 / 来源 / 属性 / 别名 亦可），`object` 是值。**词表外的谓词会被跳过**。
  单值关系（definition / purpose / location / source）同 `(subject, predicate)` 只留一条活值
  （新事实按置信度取代旧的）；多值关系（constraint / preference / …）可多条并存，不互相取代。
- **`id` 是 URI 文件名，必须是英文 kebab-case 语义短名**（3-48 字符，只含 `a-z` `0-9` `-`）；
  它决定这条记忆/规则在 `tianyan://…` 下的名字，也是检索与人工浏览时唯一的可读标识。
  正例：`user-prefers-table-output`、`gnss-ztd-height-datum`、`apply-patch-context-anchoring`；
  反例：`evo-1793150261`、`note-1`、中文、整句。名字要能让人只看文件名就知道是什么，
  但不要写成一整句话；
- 只把稳定、跨会话可复用的偏好 / 事实 / 教训 / 决策写入记忆与画像；临时性、一次性内容
  与过程记录（版本发布、功能完成、例行里程碑）不写记忆——它们在演化报告与项目文档中留痕；
- 写新技能前先查现有技能（语义重复则完善而非新建）；
- **技能改进 / 删除必须参照上面的【技能使用统计】**：调用多但「处理异常」多 → 描述或实现有问题
  （改 abstract 让人知道何时该用，或重写正文）；清单里有、统计表中零调用 → 先判断是不是描述
  让人找不到该用它（改 abstract），否则列入 deletions 归档。**不要凭感觉删技能**；
{consolidation_principle}- 删除必须有证据（被取代 / 已过时 / 低分评审）——过时、被证伪、重复的条目（含记忆）
  应主动列入 deletions；
- **规则 `abstract` 必须写成「触发场景 → 动作」**：它是检索命中的唯一依据。写成
  「[规则] xxx 执行失败（累计 N 次）」这类**事件记录**，模型在需要时永远检索不到
  （实测活跃规则 83% 从未被命中）；「动作」要具体到停下来做什么，而不是复述现象；
- **技能 `abstract` 必须写成一句话「什么场景用 + 它给什么」（≤ 60 字符，含来源标记）**：
  技能清单**全量常驻** system 前缀，每条 abstract 是**每轮都在付**的固定成本。不要拼成
  「长描述 | 适用场景: 全部场景 | 来源: evolution」——实测现网 60 条因此均值 208 字、
  合计 12.5K 字符（≈6.6K tokens，占固定前缀四成），而其中被用过的只有 28 条。
  展开说明、步骤、反模式、**全部适用场景**都写进 `content`（L2 正文），那里按需加载
  才付成本。正例：`排查 bug / 改动没生效：先造红得起来的反馈回路再谈假设（来源: evolution）`；
- **【本体候选·词表外谓词】（若材料里有这一节）**：逐条判断——能归到现有 16 个
  关系之一的写进 `predicate_merges`（`{{"from": "原词", "to": "关系 id", "reason": "..."}}`，
  学成别名后写入侧以后就认这个词）；判定无意义（名词短语 / 一次性描述）的用
  `"to": "drop"`。没写的候选继续留在池里（下期还会出现）。`from` 只能取
  【本体候选】里列出的原词。
- **确需新关系时才提 `relation_proposals`**：某个候选词确实不属于 16 个关系里的任何
  一个、而且反复出现（引用数够）时，可提新关系
  （`{{"id": "snake_case", "label": "中文标签", "single": false, "reason": "...", "from": ["原词"]}}`）。
  `from` 必须来自【本体候选】，其 attempts 合计 ≥ 3 才会固化；`id` 不能与已有关系重复。
  偶尔一次、能被现有关系涵盖的别提——新关系进的是永久词表，乱加就废。
- 不确定的内容宁可少写，不要污染注册表。
"#,
            last = last,
            inventory = inventory,
            digest = digest,
            skill_usage = skill_usage,
            structure = structure,
            window_days = SKILL_USAGE_WINDOW_DAYS,
            merge_example = merge_example,
            consolidation_principle = consolidation_principle,
        )
    }

    /// 应用 diff 计划（记忆/技能/规则/角色/删除）。
    ///
    /// `deletions` 是**已过删除闸门**（跨期确认 + 速率上限，见 [`gate_deletions`]）的
    /// 待执行列表——本函数只负责落地，不再做二次判定。
    ///
    /// 注意：`merge` 的 `merge_from` 归档**不走闸门**（那是「多条归纳成一条」的必要
    /// 部分，不是「删除主张」）；所以合并类的摆动不在删除计数里，看报告时别混淆。
    async fn apply_plan(
        &self,
        ctx: &TaskContext,
        plan: &EvolutionPlan,
        deletions: &[DeletionPlan],
    ) -> Result<PlanApplied> {
        let mut applied = 0usize;
        let mut revived = 0usize;
        let consolidate = ctx.config.memory.auto_consolidation;
        for (seq, m) in plan.memories.iter().enumerate() {
            match m.action.as_str() {
                "add" => match self.apply_memory(ctx, m, seq).await {
                    Ok(was_revived) => {
                        applied += 1;
                        revived += usize::from(was_revived);
                    }
                    Err(e) => tracing::warn!(content = %m.content, error = %e, "记忆应用失败"),
                },
                "merge" if consolidate => match self.apply_memory_merge(ctx, m).await {
                    Ok(()) => applied += 1,
                    Err(e) => tracing::warn!(content = %m.content, error = %e, "记忆合并应用失败"),
                },
                "merge" => {
                    tracing::debug!(id = ?m.id, "自动巩固已禁用（auto_consolidation=false），跳过 merge");
                }
                other => tracing::warn!(action = %other, "未知记忆动作，跳过"),
            }
        }
        for s in &plan.skills {
            if s.action != "add" && s.action != "update" {
                continue;
            }
            match self.apply_skill(ctx, s).await {
                Ok(was_revived) => {
                    applied += 1;
                    revived += usize::from(was_revived);
                }
                Err(e) => tracing::warn!(skill = %s.id, error = %e, "技能应用失败"),
            }
        }
        for r in &plan.rules {
            if r.action != "add" {
                continue;
            }
            match self.apply_rule(ctx, r).await {
                Ok(was_revived) => {
                    applied += 1;
                    revived += usize::from(was_revived);
                }
                Err(e) => tracing::warn!(error = %e, "规则应用失败"),
            }
        }
        for role in &plan.roles {
            match self.apply_role(ctx, role).await {
                Ok(()) => applied += 1,
                Err(e) => tracing::warn!(role = %role.id, error = %e, "角色应用失败"),
            }
        }
        for d in deletions {
            match self.apply_deletion(ctx, d).await {
                Ok(()) => applied += 1,
                Err(e) => tracing::warn!(id = %d.id, error = %e, "删除应用失败"),
            }
        }
        // 谓词归并（记忆本体 v0 第五批）：候选池 → 16 关系别名 / 丢弃。
        match self
            .apply_predicate_merges(ctx, &plan.predicate_merges)
            .await
        {
            Ok(n) => applied += n,
            Err(e) => tracing::warn!(error = %e, "谓词归并应用失败"),
        }
        // 新关系提案（记忆本体 v0 第六批）：候选池里无家可归的词 → 新关系。
        match self
            .apply_relation_proposals(ctx, &plan.relation_proposals)
            .await
        {
            Ok(n) => applied += n,
            Err(e) => tracing::warn!(error = %e, "新关系提案应用失败"),
        }
        Ok(PlanApplied { applied, revived })
    }

    /// 应用谓词归并（记忆本体 v0 第五批）：候选池里词表外的词 → 归到 16 关系之一（学别名）
    /// 或丢弃（`to = "drop"`）。
    ///
    /// 硬约束：`from` 必须在候选池里——防模型凭空造别名，把词表外自由词塞进词表绕过写入闸门；
    /// `to` 必须是 16 关系 id 或 `drop`。学到的别名写进 `tianyan://agent/ontology/aliases`
    /// （[`tianyan::memory::learn_relation_aliases`] 同时刷新进程内缓存），
    /// 此后 [`tianyan::memory::resolve_relation`] 即认。
    async fn apply_predicate_merges(
        &self,
        ctx: &TaskContext,
        merges: &[PredicateMerge],
    ) -> Result<usize> {
        if merges.is_empty() {
            return Ok(0);
        }
        let Some(db) = ctx.db.as_ref() else {
            return Ok(0);
        };
        let pool: std::collections::HashSet<String> =
            match tianyan::memory::list_predicate_candidates(db, 100).await {
                Ok(list) => list.into_iter().map(|c| c.predicate).collect(),
                Err(e) => {
                    tracing::warn!(error = %e, "演化：读取谓词候选池失败，跳过 predicate_merges");
                    return Ok(0);
                }
            };
        let mut to_learn: Vec<(String, String)> = Vec::new();
        let mut done = 0usize;
        for m in merges {
            let from = m.from.trim();
            if from.is_empty() {
                continue;
            }
            tracing::debug!(from, to = %m.to, reason = %m.reason, "演化：谓词归并项");
            if !pool.contains(from) {
                tracing::warn!(from, "演化：predicate_merges 的 from 不在候选池，跳过");
                continue;
            }
            if m.to.trim() == "drop" {
                match tianyan::memory::clear_predicate_candidate(db, from).await {
                    Ok(_) => done += 1,
                    Err(e) => tracing::warn!(from, error = %e, "演化：清理谓词候选失败"),
                }
                continue;
            }
            let Some(relation) = tianyan::memory::relation_by_id(m.to.trim()) else {
                tracing::warn!(
                    from,
                    to = %m.to,
                    "演化：predicate_merges 的 to 不是 16 关系 id（或 drop），跳过"
                );
                continue;
            };
            to_learn.push((from.to_string(), relation.id));
        }
        if !to_learn.is_empty() {
            match tianyan::memory::learn_relation_aliases(&ctx.vfs, &to_learn).await {
                Ok(_) => {
                    for (from, _) in &to_learn {
                        if let Err(e) = tianyan::memory::clear_predicate_candidate(db, from).await {
                            tracing::warn!(from, error = %e, "演化：清理已归并的谓词候选失败");
                        }
                    }
                    done += to_learn.len();
                }
                Err(e) => tracing::warn!(error = %e, "演化：学谓词别名失败（候选保留）"),
            }
        }
        Ok(done)
    }

    /// 应用新关系提案（记忆本体 v0 第六批）：候选池里无家可归的词 → 提新关系并固化。
    ///
    /// 门槛：`id` 合法（snake_case）且不与现有关系冲突（`learn_relations` 把关）；
    /// `from` 里的词必须在候选池里，且**合计 `attempts` ≥ [`RELATION_PROPOSAL_MIN_ATTEMPTS`]**
    /// （「引用数」——偶尔出现一次的碎片词不该为一个词开一个新关系类）；
    /// 预算 [`tianyan::memory::MAX_DYNAMIC_RELATIONS`] 条（超了整批拒绝）。
    /// 学成后把 `from` 词学成指向新关系的别名并清候选。
    async fn apply_relation_proposals(
        &self,
        ctx: &TaskContext,
        proposals: &[RelationProposal],
    ) -> Result<usize> {
        if proposals.is_empty() {
            return Ok(0);
        }
        let Some(db) = ctx.db.as_ref() else {
            return Ok(0);
        };
        let candidates = match tianyan::memory::list_predicate_candidates(db, 100).await {
            Ok(l) => l,
            Err(e) => {
                tracing::warn!(error = %e, "演化：读取谓词候选池失败，跳过 relation_proposals");
                return Ok(0);
            }
        };
        let attempts: std::collections::HashMap<String, i64> = candidates
            .into_iter()
            .map(|c| (c.predicate, c.attempts))
            .collect();

        let mut done = 0usize;
        for p in proposals {
            let id = p.id.trim();
            if id.is_empty() {
                continue;
            }
            tracing::debug!(id, single = p.single, reason = %p.reason, "演化：新关系提案");
            let from: Vec<String> = p
                .from
                .iter()
                .map(|f| f.trim().to_string())
                .filter(|f| attempts.contains_key(f.as_str()))
                .collect();
            let total: i64 = from
                .iter()
                .map(|f| attempts.get(f).copied().unwrap_or(0))
                .sum();
            if from.is_empty() || total < RELATION_PROPOSAL_MIN_ATTEMPTS {
                tracing::warn!(
                    id,
                    total,
                    "演化：新关系提案的引用数不足或 from 不在候选池，跳过"
                );
                continue;
            }
            let def = tianyan::common::types::RelationDef {
                id: id.to_string(),
                label: p.label.trim().to_string(),
                single: p.single,
            };
            match tianyan::memory::learn_relations(&ctx.vfs, std::slice::from_ref(&def)).await {
                Ok(added) if added > 0 => {
                    let aliases: Vec<(String, String)> =
                        from.iter().map(|f| (f.clone(), id.to_string())).collect();
                    if let Err(e) =
                        tianyan::memory::learn_relation_aliases(&ctx.vfs, &aliases).await
                    {
                        tracing::warn!(id, error = %e, "演化：新关系的候选词学别名失败");
                    }
                    for f in &from {
                        if let Err(e) = tianyan::memory::clear_predicate_candidate(db, f).await {
                            tracing::warn!(from = %f, error = %e, "演化：清理已归并的谓词候选失败");
                        }
                    }
                    tracing::info!(id, from = from.len(), "演化：新关系已固化");
                    done += 1;
                }
                Ok(_) => tracing::warn!(id, "演化：新关系 id 已存在或非法，跳过"),
                Err(e) => tracing::warn!(id, error = %e, "演化：学新关系失败"),
            }
        }
        Ok(done)
    }

    /// 应用记忆新增（写入 VFS memory 命名空间 + L0 摘要）。
    ///
    /// `seq`：本次演化运行内的记忆序号（0 起）。同一次运行的多条记忆在同一
    /// 秒内生成，纯时间戳 id 会相互重复（跨类别引用歧义，2026-10-17 审计
    /// 实证 3 条同 id），以序号消歧。
    async fn apply_memory(&self, ctx: &TaskContext, m: &MemoryPlan, seq: usize) -> Result<bool> {
        let category = parse_category(&m.category)?;
        // id 语义化：模型给出的**可用 slug** 优先（构成可读的 URI 文件名），不可用才回退
        // 时间戳。回退必定 `warn!`——否则「模型又开始不给 id」会静默退化成
        // `evo-{时间戳}-{序号}` 这类既不可读、检索时模型也认不出是什么的机器名
        // （实测 `user/preferences` 40 条活跃记忆里 34 条是这种名字）。
        let raw_id =
            m.id.as_deref()
                .map(normalize_entry_id)
                .filter(|s| !s.is_empty());
        let id = match raw_id.as_deref().and_then(sanitize_slug) {
            Some(slug) => unique_memory_id(ctx, category, &slug).await?,
            None => {
                if let Some(raw) = raw_id.as_deref() {
                    tracing::warn!(
                        raw_id = raw,
                        category = %m.category,
                        "记忆 id 不是可用 slug（需 [a-z0-9-]，长度 3..=48），回退时间戳命名"
                    );
                }
                format!("evo-{}-{}", chrono::Utc::now().timestamp(), seq)
            }
        };
        let mut entry = MemoryEntry::new(&id, &m.content, category);
        entry.importance = m.importance.clamp(0.0, 1.0);
        entry.source_session = Some("evolution".to_string());

        let uri = category.default_uri(&id);
        // 复活检测：写过又被删过的同 id 条目会在归档里留副本，命中即取回
        // （这条知识又活了），并计入报告的 `revived`。
        // 只查不删：归档副本是唯一凭据，等新正文写成功后再取回（见 `archived_copy`）。
        let archive = archived_copy(ctx, "memory", &id).await;
        if let Some(parent) = uri.parent() {
            if !ctx.vfs.exists(&parent).await? {
                ctx.vfs.create_directory(&parent).await?;
            }
        }
        let content = format_memory_as_markdown(&entry);
        // ADR-062 §2.2：正文、摘要、事实、向量四件事由同一个写入器完成。此前这里只写
        // 正文与摘要，事实要等摘要任务事后反抽（短条目直接跳过），向量要等 6 小时。
        let outcome = memory_writer(ctx)
            .write(tianyan::memory::MemoryDraft {
                uri: uri.clone(),
                topic: m.topic.clone().filter(|t| !t.trim().is_empty()),
                category,
                content,
                abstract_text: first_line_truncated(&entry.content),
                facts: normalize_planned_facts(ctx, &m.facts).await,
                // 演化推断的置信度：低于用户口述（1.0），高于模型自述（0.4）。
                confidence: EVOLUTION_CONFIDENCE,
                importance: entry.importance,
                source: "evolution".to_string(),
            })
            .await?;
        tracing::info!(
            uri = %uri,
            superseded = outcome.superseded,
            facts = outcome.facts_written,
            vector_indexed = outcome.vector_indexed,
            "演化记忆已写入"
        );
        // 新内容已落库 → 现在才取回归档副本（写失败上面已经 `?` 返回，副本还在）。
        let revived = reclaim_archive(ctx, archive.as_ref()).await;
        Ok(revived)
    }

    /// 应用记忆合并（巩固）：重写目标条目 + 归档被合并条目。
    ///
    /// - `id` 为目标条目：全树查找既有文件条目，命中则原地重写内容与摘要；
    ///   未命中则按 `category.default_uri` 新建（降级为 add——综述认知与现状
    ///   不一致时内容不丢）。
    /// - `merge_from` 列出的其它条目：走软删除通道归档到 `memory/archive/`
    ///   （摘要标注"已被合并到 {目标}"），从活跃记忆移除，并把它们的事实归属
    ///   改指向目标条目。
    ///
    /// 写入走 [`memory_writer`]（ADR-062 §2.2），与 `apply_memory` 同一路径：
    /// 此前这里只 `write_content` + `write_abstract`，于是合并后 L0 文本变了、
    /// 向量还是旧摘要、`vfs_facts` 里被合并掉的旧结论仍是活值、`vfs_entries.topic`
    /// 没落地——下期重整又把这条判成「无主题碎片」，等于白合并。
    async fn apply_memory_merge(&self, ctx: &TaskContext, m: &MemoryPlan) -> Result<()> {
        let Some(target_id) =
            m.id.as_deref()
                .map(normalize_entry_id)
                .filter(|s| !s.is_empty())
        else {
            return Err(TianyanError::invalid_input(
                "evolution: merge 记忆缺少目标 id",
            ));
        };
        let category = parse_category(&m.category)?;
        let memory_root = TianyanUri::new(ContextNamespace::Memory, vec![]);

        // 目标条目：全树查找；未命中降级为新建（保持与 apply_memory 相同的写路径）
        let target_uri = match find_entry(ctx, &memory_root, &target_id, 0).await? {
            Some(uri) => uri,
            None => {
                let uri = category.default_uri(&target_id);
                if let Some(parent) = uri.parent() {
                    if !ctx.vfs.exists(&parent).await? {
                        ctx.vfs.create_directory(&parent).await?;
                    }
                }
                uri
            }
        };

        let mut entry = MemoryEntry::new(&target_id, &m.content, category);
        entry.importance = m.importance.clamp(0.0, 1.0);
        entry.source_session = Some("evolution".to_string());
        let content = format_memory_as_markdown(&entry);
        // 正文 / 摘要 / 事实（取代链）/ 属性（importance + topic）/ 向量，五件事
        // 由写入器一次做完——字段用法与 `apply_memory` 逐一对齐。
        let outcome = memory_writer(ctx)
            .write(tianyan::memory::MemoryDraft {
                uri: target_uri.clone(),
                topic: m.topic.clone().filter(|t| !t.trim().is_empty()),
                category,
                content,
                abstract_text: first_line_truncated(&entry.content),
                facts: normalize_planned_facts(ctx, &m.facts).await,
                // 与 `apply_memory` 同级置信度：合并产物同样是演化推断，不是用户口述。
                confidence: EVOLUTION_CONFIDENCE,
                importance: entry.importance,
                source: "evolution".to_string(),
            })
            .await?;
        tracing::info!(
            uri = %target_uri,
            merge_from = m.merge_from.len(),
            superseded = outcome.superseded,
            facts = outcome.facts_written,
            vector_indexed = outcome.vector_indexed,
            "记忆合并已应用"
        );

        // 归档被合并条目（复用软删除通道；防自吞与空 id），并把它们的事实归属
        // 收拢到目标条目。
        for from_id in &m.merge_from {
            let from_id = normalize_entry_id(from_id);
            if from_id.is_empty() || from_id == target_id {
                continue;
            }
            // 成员的活跃位置要在归档前记下来：归档后原路径就没了，而它的事实
            // `source_uri` 还指着那条路径。
            let from_uri = match find_entry(ctx, &memory_root, &from_id, 0).await {
                Ok(found) => found,
                Err(e) => {
                    tracing::warn!(id = %from_id, error = %e, "合并：成员条目查找失败");
                    None
                }
            };
            // **事实迁移必须在归档之前**（与 `reorg::merge_group` 同序）：后端删条目时
            // 会级联删 `vfs_facts`（`source_uri` 命中的行）——实测把迁移写在归档之后就
            // 一条也改不动，成员的断言连同取代链一起消失，只剩目标自己声明的那几条。
            // 与目标新结论同主题的旧值已在上面 `write` 的 `put` 里被取代（转
            // `superseded` 并指向新行），这里迁移的是剩下那些的归属。
            if let (Some(db), Some(from_uri)) = (ctx.db.as_ref(), from_uri.as_ref()) {
                let repo = tianyan::db::FactsRepo::new(db.clone());
                match repo
                    .repoint_source(from_uri.as_str(), target_uri.as_str())
                    .await
                {
                    Ok(0) => {}
                    Ok(n) => tracing::info!(
                        from = %from_uri,
                        to = %target_uri,
                        facts = n,
                        "被合并条目的事实已改指向目标"
                    ),
                    Err(e) => {
                        tracing::warn!(from = %from_uri, error = %e, "被合并条目的事实改指向失败")
                    }
                }
            }
            let d = DeletionPlan {
                kind: "memory".to_string(),
                id: from_id.to_string(),
                reason: format!("已被合并到 {target_id}"),
            };
            match self.apply_deletion(ctx, &d).await {
                Ok(()) => tracing::info!(id = %from_id, to = %target_id, "被合并条目已归档"),
                Err(e) => tracing::warn!(id = %from_id, error = %e, "合并归档失败"),
            }
        }

        Ok(())
    }

    /// 应用技能新增/更新（写入 skill/{id} content + abstract）。
    async fn apply_skill(&self, ctx: &TaskContext, s: &SkillPlan) -> Result<bool> {
        let id = normalize_entry_id(&s.id);
        let uri = TianyanUri::new(ContextNamespace::Skill, vec![id.clone()]);
        // 复活检测：技能被删过又写回（归档在 `skill/_archive/{id}`）
        // 只查不删：先写新技能，成功后再取回归档副本。
        let archive = archived_copy(ctx, "skill", &id).await;
        if let Some(parent) = uri.parent() {
            if !ctx.vfs.exists(&parent).await? {
                ctx.vfs.create_directory(&parent).await?;
            }
        }
        let mut md = String::new();
        md.push_str(&format!("# {}\n\n", s.name));
        md.push_str(&format!("**ID**: {}\n\n", id));
        md.push_str(&format!("**描述**: {}\n\n", s.description));
        md.push_str("**状态**: 正式（演化综述产物）\n\n");
        if !s.applicable_scenarios.is_empty() {
            md.push_str("## 适用场景\n\n");
            for scenario in &s.applicable_scenarios {
                md.push_str(&format!("- {}\n", scenario));
            }
            md.push('\n');
        }
        md.push_str("## 使用说明\n\n");
        md.push_str(&s.content);
        md.push('\n');
        ctx.vfs.write_content(&uri, &md).await?;
        // abstract 只写**一句话**（场景 + 用途）：技能清单全量常驻 system 前缀，
        // 每条 abstract 的前缀成本是每轮都付的。旧模板把「描述 + 全部适用场景 +
        // 来源」拼在一起，实测现网 60 条均值 208 字、合计 12.5K 字符 ≈ 6.6K tokens
        // （占固定前缀四成）。适用场景已经在上面写进 L2 正文的「## 适用场景」段，
        // 那里按需加载才付成本——拼进 abstract 等于让每个场景每轮都收一次费。
        let abstract_content = format!("{}（来源: evolution）", s.description.trim());
        let abstract_chars = abstract_content.chars().count();
        if abstract_chars > tianyan::skills::SKILL_ABSTRACT_MAX_CHARS {
            // 只告警不截断：读取侧裁剪会把一句话切成半句带半个引号，比不列更难
            // 判断该用哪个（试过并否掉）。写短是写入侧的责任。
            tracing::warn!(
                skill_id = %id,
                chars = abstract_chars,
                limit = tianyan::skills::SKILL_ABSTRACT_MAX_CHARS,
                "演化技能 abstract 超长：技能清单全量常驻前缀，每条每轮都付成本"
            );
        }
        ctx.vfs.write_abstract(&uri, &abstract_content).await?;
        tracing::info!(skill_id = %id, "技能已写入/更新");
        // 正文与摘要都写成了才取回归档副本。
        let revived = reclaim_archive(ctx, archive.as_ref()).await;
        Ok(revived)
    }
}

impl EvolutionTask {
    /// 应用规则新增（agent/learned/{id}）。
    async fn apply_rule(&self, ctx: &TaskContext, r: &RulePlan) -> Result<bool> {
        let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S");
        // 与记忆同理：可用 slug 优先（`rule-evo-{slug}`），否则回退时间戳。
        let slug = r.id.as_deref().and_then(sanitize_slug);
        if r.id.is_some() && slug.is_none() {
            tracing::warn!(
                raw_id = ?r.id,
                "规则 id 不是可用 slug（需 [a-z0-9-]，长度 3..=48），回退时间戳命名"
            );
        }
        let rule_id = match slug {
            Some(slug) => format!("rule-evo-{slug}"),
            None => format!("rule-evo-{ts}"),
        };
        let uri = AgentPath::Learned.uri().append(&rule_id);
        // 复活检测：规则被删过又写回（归档在 `agent/_archive/learned/{id}`）
        // 只查不删：先写新规则，成功后再取回归档副本。
        let archive = archived_copy(ctx, "rule", &rule_id).await;
        // 同名即同主题：已有条目原地覆盖（演化规则是「最新结论」，旧版本在演化报告留痕）。
        // 与 `RuleRecorder` 的「同主题聚合计数」互补——前者管结论演进，后者管失败频次。
        let replaced = ctx.vfs.exists(&uri).await?;
        if !replaced {
            ctx.vfs.create_file(&uri).await?;
        }
        // abstract 是检索命中的唯一依据：不带 `[演化]` 这类与用户提问无关的前缀
        // （实测活跃规则 83% 从未被命中，事件记录式/带前缀的写法是主因之一）。
        let abstract_content = format!("{}（来源: evolution）", r.abstract_text.trim());
        if !r.abstract_text.contains('→') {
            tracing::warn!(
                rule = %rule_id,
                "演化规则 abstract 未采用「场景 → 动作」形态，检索命中率会很低"
            );
        }
        ctx.vfs.write_abstract(&uri, &abstract_content).await?;
        let detail = format!(
            "来源: evolution（自演化综述）\n\n{}\n\n---\n## 规则元数据\n- 生成时间: {}\n",
            r.content,
            chrono::Utc::now().to_rfc3339()
        );
        ctx.vfs.write_content(&uri, &detail).await?;
        tracing::info!(rule_uri = %uri, replaced, "规则已写入");
        // 摘要与正文都写成了才取回归档副本。
        let revived = reclaim_archive(ctx, archive.as_ref()).await;
        Ok(revived)
    }

    /// 应用角色新增/退役（RoleStore 持久化；退役软删除到 _archive/）。
    async fn apply_role(&self, ctx: &TaskContext, role: &RolePlan) -> Result<()> {
        let store = RoleStore::new(ctx.vfs.clone());
        match role.action.as_str() {
            "create" => {
                let r = AgentRole {
                    name: role.id.clone(),
                    model: None,
                    system_prompt: role.system_prompt.clone(),
                    tools: role.tools.clone(),
                    max_turns: None,
                    timeout_secs: None,
                    source: RoleSource::Learned,
                    status: RoleStatus::Experimental,
                    version: 1,
                    lineage: Some("evolution".to_string()),
                };
                store.save_role(&r).await?;
                tracing::info!(role = %role.id, "角色已创建（试验性）");
            }
            "retire" => {
                let uri = TianyanUri::new(
                    ContextNamespace::Agent,
                    vec!["roles".to_string(), role.id.clone()],
                );
                if ctx.vfs.exists(&uri).await? {
                    let archive = TianyanUri::new(
                        ContextNamespace::Agent,
                        vec!["roles".to_string(), "_archive".to_string(), role.id.clone()],
                    );
                    if let Some(parent) = archive.parent() {
                        if !ctx.vfs.exists(&parent).await? {
                            ctx.vfs.create_directory(&parent).await?;
                        }
                    }
                    if let Ok(content) = ctx.vfs.read_content(&uri, ContentLevel::Detail).await {
                        ctx.vfs.write_content(&archive, &content).await?;
                    }
                    if let Ok(abstract_text) = ctx.vfs.read_abstract(&uri).await {
                        ctx.vfs.write_abstract(&archive, &abstract_text).await?;
                    }
                    ctx.vfs.delete(&uri).await?;
                    tracing::info!(role = %role.id, "角色已软删除（归档）");
                }
            }
            _ => {
                tracing::warn!(action = %role.action, "未知角色动作，跳过");
            }
        }
        Ok(())
    }

    /// 应用删除（软删除：归档副本 + 删除原条目）。
    async fn apply_deletion(&self, ctx: &TaskContext, d: &DeletionPlan) -> Result<()> {
        let (root, archive_root) = match d.kind.as_str() {
            "memory" => (
                TianyanUri::new(ContextNamespace::Memory, vec![]),
                TianyanUri::new(ContextNamespace::Memory, vec!["archive".to_string()]),
            ),
            "skill" => (
                TianyanUri::new(ContextNamespace::Skill, vec![]),
                TianyanUri::new(ContextNamespace::Skill, vec!["_archive".to_string()]),
            ),
            "rule" => (
                TianyanUri::new(ContextNamespace::Agent, vec!["learned".to_string()]),
                TianyanUri::new(
                    ContextNamespace::Agent,
                    vec!["_archive".to_string(), "learned".to_string()],
                ),
            ),
            other => {
                tracing::warn!(kind = %other, "未知删除类型，跳过");
                return Ok(());
            }
        };

        // id 归一化（防路径式引用；与写入通道同口径，2026-10-17 审计）
        let id = normalize_entry_id(&d.id);
        if id.is_empty() {
            tracing::warn!(raw = %d.id, "删除 id 归一化后为空，跳过");
            return Ok(());
        }

        let Some(original) = find_entry(ctx, &root, &id, 0).await? else {
            tracing::debug!(id = %id, "删除目标不存在，跳过");
            return Ok(());
        };

        // 归档副本（保留可回退）
        let archive = archive_root.append(&id);
        if let Some(parent) = archive.parent() {
            if !ctx.vfs.exists(&parent).await? {
                ctx.vfs.create_directory(&parent).await?;
            }
        }
        if let Ok(content) = ctx.vfs.read_content(&original, ContentLevel::Detail).await {
            ctx.vfs.write_content(&archive, &content).await?;
        }
        if let Ok(abstract_text) = ctx.vfs.read_abstract(&original).await {
            let marked = format!("[已归档: {}] {}", d.reason, abstract_text);
            ctx.vfs.write_abstract(&archive, &marked).await?;
        }
        ctx.vfs.delete(&original).await?;
        tracing::info!(original = %original, archive = %archive, "条目已软删除");
        Ok(())
    }

    /// 渲染报告里的「材料构成」小节。
    ///
    /// **为什么需要**：材料（清单 / 合并组原文 / 工具健康度 / 会话增量）只存在于内存，
    /// 不落盘。于是「本期清单展开了哪个区域」「合并候选原文几组」「工具健康度有没有
    /// 标出须处置」只能靠报告正文的间接痕迹去猜——改完采集逻辑后无法核对形态，
    /// 而这类改动恰恰最容易「编译过、测试绿、真实材料却没变」。
    ///
    /// 参数是各段的**已渲染文本**（不是结构体）：这一节只关心规模，不关心内容，
    /// 传字符串可以让调用方零改动地接入。
    fn render_material_section(
        inventory: &str,
        focus: usize,
        merge_groups: usize,
        tool_health: &str,
        digest: &str,
        input: &str,
    ) -> String {
        let regions = inventory_regions();
        let focus_name = regions[focus].0;
        let mut out = String::from("\n## 材料构成\n\n");
        out.push_str(&format!(
            "- 注册表清单：{} 行（本期展开 `{}`，其余 {} 个区域只报条目数）\n",
            inventory.lines().count(),
            focus_name,
            INVENTORY_REGION_COUNT - 1
        ));
        out.push_str(&format!(
            "- 候选合并组原文：{} 组{}\n",
            merge_groups,
            if merge_groups == 0 {
                "（本期无同主题候选）"
            } else {
                ""
            }
        ));
        out.push_str(&format!(
            "- 工具健康度：{} 行，标「须处置」{} 个\n",
            tool_health.lines().count(),
            tool_health.matches("须处置").count()
        ));
        out.push_str(&format!(
            "- 会话增量：{} 字符\n- 材料总长：{} 字符\n",
            digest.chars().count(),
            input.chars().count()
        ));
        out
    }

    /// 写演化报告（memory/events/evolution_reports/{ts}.md）。
    ///
    /// 报告里的四个删除计数（确认 / 待确认 / 撤回 / 复活取回）就是「摆动」的取数口径：
    /// 写入与删除之比、以及「删过又写回」的条数，后续靠这些计数跟踪（旧报告只有
    /// 「删除（N）」一项，是**提议数**而非实际执行数）。
    // 形参 7 个、各段相互独立（计划 / 闸门 / 执行结果 / 上期摘要 / 重整 / 材料构成），
    // 与 `build_review_input` 同一取舍：合成结构体只会把「哪一段没传」变成更难查的错。
    // 债务：报告段稳定后一并收敛为 `ReportParts`。
    #[allow(clippy::too_many_arguments)]
    async fn write_report(
        &self,
        ctx: &TaskContext,
        plan: &EvolutionPlan,
        gate: &DeletionGate,
        outcome: PlanApplied,
        last_summary: &Option<String>,
        reorg: Option<&(tianyan::memory::ReorgPlan, tianyan::memory::ReorgOutcome)>,
        material: &str,
    ) -> Result<()> {
        let ts = chrono::Utc::now().format("%Y%m%d-%H%M%S");
        let uri = TianyanUri::new(
            ContextNamespace::Memory,
            vec![
                "events".to_string(),
                "evolution_reports".to_string(),
                format!("{ts}.md"),
            ],
        );
        if let Some(parent) = uri.parent() {
            if !ctx.vfs.exists(&parent).await? {
                ctx.vfs.create_directory(&parent).await?;
            }
        }
        let mut md = String::new();
        md.push_str(&format!(
            "# 演化报告 {}\n\n",
            chrono::Utc::now().to_rfc3339()
        ));
        md.push_str(&format!("- 应用变更: {}\n", outcome.applied));
        md.push_str(&format!(
            "- 删除闸门: 确认 {} / 登记待确认 {} / 撤回 {} / 复活取回 {}\n",
            gate.confirmed.len(),
            gate.withheld,
            gate.withdrawn,
            outcome.revived
        ));
        if let Some(prev) = last_summary {
            // `last_summary` 取自 [`Self::watermark_summary_line`]：已是单行摘要
            // （不再是水位线的标题行）；空摘要给占位，避免出现空的「- 上次周期: 」。
            let prev = prev.trim();
            let prev = if prev.is_empty() {
                "（上期无摘要）"
            } else {
                prev
            };
            md.push_str(&format!("- 上次周期: {prev}\n"));
        }
        // 重整段（ADR-063）：库的规模与重复在这里可见。没有这一段，规模问题就只有
        // 「条目又多了几条」这一种表现——看不到上限、候选与被截掉的数量。
        if let Some(plan) = reorg {
            md.push_str(&render_reorg_section(&plan.0, &plan.1));
        }
        // 材料构成放在「重整」之后、「综述」之前：它描述的是**输入侧**规模，
        // 而综述及之后的各节是输出。两者不能混。
        md.push_str(material);
        md.push_str(&format!("\n## 综述摘要\n\n{}\n", plan.summary));
        md.push_str(&format!("\n## 记忆变更（{}）\n", plan.memories.len()));
        for m in &plan.memories {
            md.push_str(&format!("- [{}] {}: {}\n", m.action, m.category, m.content));
        }
        md.push_str(&format!("\n## 技能变更（{}）\n", plan.skills.len()));
        for s in &plan.skills {
            md.push_str(&format!("- [{}] {}: {}\n", s.action, s.id, s.description));
        }
        md.push_str(&format!("\n## 规则变更（{}）\n", plan.rules.len()));
        for r in &plan.rules {
            md.push_str(&format!("- [{}] {}\n", r.action, r.abstract_text));
        }
        md.push_str(&format!("\n## 角色变更（{}）\n", plan.roles.len()));
        for role in &plan.roles {
            md.push_str(&format!("- [{}] {}\n", role.action, role.id));
        }
        // 段头是「确认 / 提议」两个数：**确认数才是真删除**（提议里含被闸门挡下的）。
        md.push_str(&format!(
            "\n## 删除（确认 {} / 提议 {}）\n",
            gate.confirmed.len(),
            plan.deletions.len()
        ));
        for d in &gate.confirmed {
            md.push_str(&format!("- [{}] {}: {}\n", d.kind, d.id, d.reason));
        }
        if gate.withheld > 0 {
            md.push_str(&format!(
                "- 另登记待确认 {} 条（下期仍提议才执行）\n",
                gate.withheld
            ));
        }
        if gate.withdrawn > 0 {
            md.push_str(&format!(
                "- 撤回 {} 条（上期提议、本期未再提）\n",
                gate.withdrawn
            ));
        }
        ctx.vfs.write_content(&uri, &md).await?;
        Ok(())
    }
}

/// 解析综述输出（LLM JSON 提取 + 结构化）。
fn parse_plan(text: &str) -> Result<EvolutionPlan> {
    let json = parse_llm_json(text)
        .ok_or_else(|| TianyanError::Custom("evolution: 综述输出中未找到 JSON".to_string()))?;
    serde_json::from_value(json)
        .map_err(|e| TianyanError::Custom(format!("evolution: 综述 JSON 结构不合法：{e}")))
}

/// 构造记忆写入器（ADR-062 §2.2）。
/// 渲染报告里的「记忆重整」段（ADR-063）。
///
/// 三件事必须可见：每类是否超限、归档候选与被每日上限延后的数量、同主题多条目。
/// 只报「整理了多少条」而不报上限与延后量，会让规模问题继续隐形。
fn render_reorg_section(
    plan: &tianyan::memory::ReorgPlan,
    outcome: &tianyan::memory::ReorgOutcome,
) -> String {
    let mut out = String::from("\n## 记忆重整（ADR-063）\n");
    if plan.per_kind.is_empty() {
        out.push_str("- 无可重整条目\n");
        return out;
    }
    // 执行结果放最前：先看「动了什么」，再看「还剩多少」。
    out.push_str(&format!(
        "\n执行：合并 {} 组 / 归档 {} 条 / 跳过 {} 条\n",
        outcome.merged.len(),
        outcome.archived.len(),
        outcome.skipped.len()
    ));
    for done in &outcome.merged {
        out.push_str(&format!(
            "- 合并「{}」→ {}（并入 {} 条）\n",
            done.topic,
            done.target,
            done.archived_members.len()
        ));
    }
    for (target, reason) in &outcome.skipped {
        out.push_str(&format!("- 跳过 {target}：{reason}\n"));
    }
    out.push_str("\n类型分布（条目数 / 上限）：\n");
    for (kind, count, limit) in &plan.per_kind {
        let mark = if count > limit { "（超限）" } else { "" };
        out.push_str(&format!(
            "- {}: {} / {}{}\n",
            kind.label(),
            count,
            limit,
            mark
        ));
    }
    out.push_str(&format!("\n归档候选：{} 条", plan.archive.len()));
    if plan.truncated > 0 {
        out.push_str(&format!("（另有 {} 条因每日上限延后）", plan.truncated));
    }
    out.push('\n');
    for candidate in &plan.archive {
        out.push_str(&format!(
            "- {}（零命中 {} 天，重要性 {:.2}）\n",
            candidate.uri, candidate.zero_hit_days, candidate.importance
        ));
    }
    out.push_str(&format!(
        "\n合并候选（同族规则）：{} 组\n",
        plan.rule_families.len()
    ));
    for group in &plan.rule_families {
        out.push_str(&format!(
            "- {}｜{}：{} 条\n",
            group.family,
            group.class,
            group.members.len()
        ));
        for member in &group.members {
            out.push_str(&format!("  - {member}\n"));
        }
    }
    out.push_str(&format!("\n同主题候选：{} 组\n", plan.topics.len()));
    for group in &plan.topics {
        out.push_str(&format!("- {}：{} 条\n", group.topic, group.members.len()));
    }
    // 主题内相对零命中：单列一段，让「为什么删它」有据可查——这些条目的正文往往
    // 看着没问题，判它冗余的依据是「同主题有别人被命中，而它从未」。
    if !plan.topic_cold.is_empty() {
        out.push_str(&format!(
            "\n主题内冷条目（同主题有人被命中、它从未命中）：{} 组\n",
            plan.topic_cold.len()
        ));
        for group in &plan.topic_cold {
            out.push_str(&format!(
                "- 「{}」热 {} 条 / 冷 {} 条\n",
                group.topic,
                group.hot.len(),
                group.cold.len()
            ));
            for uri in &group.cold {
                out.push_str(&format!("  - 冷：{uri}\n"));
            }
        }
    }
    out
}

/// 构造记忆写入器（ADR-062 §2.2）。
///
/// 未注入结构化存储（`TaskContext::db` 为 `None`）时写作器仍可用：它只写正文与摘要，
/// 不产事实——本函数的调用方不需要为此分支，降级语义在写入器内部（含 `warn!`）。
fn memory_writer(ctx: &TaskContext) -> tianyan::memory::MemoryWriter {
    tianyan::memory::MemoryWriter::new(
        ctx.vfs.clone(),
        ctx.db
            .as_ref()
            .map(|db| tianyan::db::FactsRepo::new(db.clone())),
    )
}

/// 把综述计划里的事实归一为记忆本体 v0 的 [`tianyan::memory::NewFact`]。
///
/// 谓词必须命中关系词表（id 或中文别名）→ 归一为规范 id；词表外的谓词跳过
/// （`warn!`）并记入候选池（第四批），不进断言层——宁可漏一条断言，也不要往
/// 结构层塞一个谁也解释不了的谓词。
///
/// `add` 与 `merge` 两条写入路径共用：合并若与新增用两套口径，同一条记忆换个
/// 动作就会被判成不同的事实（旧结论不取代、主题不合并）。
async fn normalize_planned_facts(
    ctx: &TaskContext,
    facts: &[PlannedFact],
) -> Vec<tianyan::memory::NewFact> {
    let mut skipped: Vec<(String, String)> = Vec::new();
    let mapped: Vec<tianyan::memory::NewFact> = facts
        .iter()
        .filter_map(|f| match tianyan::memory::resolve_relation(&f.predicate) {
            Some(rel) => Some(tianyan::memory::NewFact {
                subject: f.subject.clone(),
                predicate: rel.id,
                object: f.object.clone(),
            }),
            None => {
                tracing::warn!(
                    predicate = %f.predicate,
                    "演化事实谓词不在关系词表，已跳过（进候选池）"
                );
                skipped.push((f.predicate.clone(), format!("{}｜{}", f.subject, f.object)));
                None
            }
        })
        .collect();
    if let Some(db) = ctx.db.as_ref() {
        for (predicate, sample) in &skipped {
            if let Err(e) =
                tianyan::memory::record_predicate_candidate(db, predicate, Some(sample)).await
            {
                tracing::warn!(error = %e, "演化：谓词候选池记录失败（不影响写入）");
            }
        }
    }
    mapped
}

/// 降级路径的综述摘要：取输出首个非空行并截断（保证报告/水位线里可回溯）。
fn first_line_truncated(text: &str) -> String {
    let first = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let mut out: String = first.chars().take(120).collect();
    if first.chars().count() > 120 {
        out.push('…');
    }
    out
}

/// 解析水位线 →（since_ms，展示标签）。
///
/// 水位线缺失（首次运行）或不可解析时回退 `DIGEST_INITIAL_WINDOW_HOURS`
/// 小时回看窗口（保守覆盖近期内容；更早历史仍可经 session_recall 深挖）。
fn digest_since(last_run_at: &Option<String>) -> (i64, String) {
    if let Some(ts) = last_run_at {
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts) {
            return (dt.timestamp_millis(), format!("自 {ts} 以来"));
        }
    }
    let fallback = chrono::Utc::now() - chrono::Duration::hours(DIGEST_INITIAL_WINDOW_HOURS);
    (
        fallback.timestamp_millis(),
        format!(
            "最近 {} 小时（无水位线，按首次运行处理）",
            DIGEST_INITIAL_WINDOW_HOURS
        ),
    )
}

/// 渲染近期会话增量材料（纯函数：分组 + 逐会话限量 + 单条截断 + 总预算）。
///
/// 输入按时间降序（最近优先）；输出逐会话分块（组内按时间升序），
/// 会话按最近活跃排序；超预算的会话整体省略并注明。
fn render_recent_digest(msgs: &[RecallMessage], since_label: &str) -> String {
    if msgs.is_empty() {
        return format!("（{since_label}无新增会话内容）");
    }
    // 按会话分组（保持首见顺序 = 最近活跃优先）
    let mut groups: Vec<(String, Vec<&RecallMessage>)> = Vec::new();
    for m in msgs {
        match groups
            .iter_mut()
            .find(|(sid, _)| sid.as_str() == m.session_id.as_str())
        {
            Some((_, list)) => list.push(m),
            None => groups.push((m.session_id.clone(), vec![m])),
        }
    }
    let mut out = format!(
        "（{since_label}；{} 个会话有 {} 条新消息）\n",
        groups.len(),
        msgs.len()
    );
    let mut used = out.chars().count();
    let mut omitted_note = String::new();
    for (i, (sid, list)) in groups.iter().enumerate() {
        if i >= DIGEST_MAX_SESSIONS {
            omitted_note = format!("（其余 {} 个会话超出展示上限省略）\n", groups.len() - i);
            break;
        }
        // 每会话取最近 N 条（输入最近优先），再按时间升序展示
        let mut block = format!(
            "── 会话 {sid} ──（最近活动 {}）\n",
            format_ts_ms(list.first().map(|m| m.ts).unwrap_or(0))
        );
        let lines: Vec<String> = list
            .iter()
            .take(DIGEST_MAX_MSGS_PER_SESSION)
            .rev()
            .map(|m| {
                // 压缩点摘要：不带 role 标签（其自身 `[对话摘要]` 前缀即标识，
                // 提示词按此前缀区分"二手概括"与"用户原话"），且给更宽预算。
                if m.text.starts_with(SUMMARY_PREFIX) {
                    truncate_msg(&m.text, DIGEST_MAX_SUMMARY_CHARS)
                } else {
                    format!(
                        "[{}] {}",
                        m.role,
                        truncate_msg(&m.text, DIGEST_MAX_MSG_CHARS)
                    )
                }
            })
            .collect();
        block.push_str(&lines.join("\n"));
        block.push('\n');
        let block_len = block.chars().count();
        if used + block_len > DIGEST_MAX_TOTAL_CHARS {
            omitted_note = format!("（其余 {} 个会话因长度预算省略）\n", groups.len() - i);
            break;
        }
        out.push_str(&block);
        used += block_len;
    }
    if !omitted_note.is_empty() {
        out.push_str(&omitted_note);
    }
    out
}

/// 单条消息截断（压平换行 + 保留开头 + 省略号；UTF-8 安全）。
fn truncate_msg(s: &str, max_chars: usize) -> String {
    let flattened = s.replace('\n', " ");
    if flattened.chars().count() <= max_chars {
        return flattened;
    }
    let mut out: String = flattened.chars().take(max_chars).collect();
    out.push('…');
    out
}

/// epoch 毫秒 → "MM-DD HH:MM"（UTC；不可解析时退化为原始毫秒文本）。
fn format_ts_ms(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|dt| dt.format("%m-%d %H:%M").to_string())
        .unwrap_or_else(|| ms.to_string())
}

/// 渲染技能使用统计材料（纯函数；空列表 → 占位说明，不输出空表格）。
///
/// 措辞纪律：「处理异常」= `total_calls - success_calls`，**不叫「失败率」**——
/// `success` 只表示 handler 未抛异常，不代表技能「成功解决了任务」（`SkillStats`
/// 文档与 `handlers.rs` 的统计口径如此）；材料必须用同一措辞，否则综述智能体会把
/// 「handler 抛异常」误读成「技能不好用」。
fn render_skill_usage(stats: &[SkillStats]) -> String {
    if stats.is_empty() {
        return format!("（近 {} 天无技能调用记录）", SKILL_USAGE_WINDOW_DAYS);
    }
    let mut out = String::from("| 技能 | 调用 | 处理异常 | 均耗时(ms) | 最后调用 |\n");
    out.push_str("|---|---|---|---|---|\n");
    for s in stats {
        out.push_str(&format!(
            "| {} | {} | {} | {:.0} | {} |\n",
            s.skill_id,
            s.total_calls,
            s.total_calls.saturating_sub(s.success_calls),
            s.avg_time_ms,
            format_last_called(&s.last_called_at),
        ));
    }
    out
}

/// 时间戳裁剪：RFC3339（`2026-10-22T14:03:05.123+00:00`）截到「日期 时:分」——
/// 材料里不需要秒与纳秒。短于 16 字节或 16 不是字符边界时原样返回（`datetime('now')`
/// 形态的历史行本来就已是「日期 时:分」）。
fn format_last_called(raw: &str) -> String {
    if raw.len() >= 16 && raw.is_char_boundary(16) {
        raw[..16].replace('T', " ")
    } else {
        raw.to_string()
    }
}

/// 将记忆格式化为 Markdown（写入 VFS 前的统一序列化）。
///
/// 迁移自 `memory::extractor`（ADR-017 收敛后提取器删除，写入通道保留）。
fn format_memory_as_markdown(memory: &MemoryEntry) -> String {
    // **detail 只放内容**，元数据一律不进正文：
    //
    // - 它们是**会变的派生值**（访问计数、衰减后的重要性）。写进不可变原文必然与实际
    //   脱节：实测 detail 里写着「重要性: 0.76」、结构化列却是默认 0.5、界面显示 0.50
    //   ——同一个字段三个值，就是「元数据混进正文」的直接后果；
    // - L1 概览对短内容是**直用原文**，元数据头会整块跟到概览里，用户读到的是过期快照
    //   （改字段不该连带改概览——该改的是这里）；
    // - 唯一权威是结构化列（`vfs_entries` 的 importance / access_count /
    //   last_accessed / created_at / updated_at）。
    //
    // 来源会话/来源消息/标签/相关记忆目前**没有任何读取消费方**，故不落库（真要用时再加列，
    // 不为「未来可能需要」预留空字段）。
    let mut content = memory.content.trim().to_string();
    content.push('\n');
    content
}

/// 归一化条目 id：剥离可能的 URI / 路径前缀，只取 slug 末段。
///
/// 背景（2026-10-17 数据审计）：演化综述的 LLM 有时把「路径式引用」当作
/// id 回传（如 `memory/facts/evo-x`、`tianyan://user/preferences/evo-x`）。
/// 此前 id 被原样拼进 `MemoryCategory::default_uri` 与归档路径，产生
/// `memory/facts/memory/facts/evo-x` 一类畸形条目（23 条存量）；同因
/// `find_entry` 按名字精确匹配，路径式 id 必然查不中目标——「更新/删除」
/// 静默退化为「另写一份畸形副本」或「跳过」。归一化在全部写路径收口。
fn normalize_entry_id(raw: &str) -> String {
    let s = raw.trim().trim_end_matches('/');
    // 剥离完整 URI 前缀（tianyan://memory/facts/evo-x → memory/facts/evo-x）
    let s = s.rsplit("://").next().unwrap_or(s);
    // 取最右非空路径段（memory/facts/evo-x → evo-x）；纯 slug 原样返回
    s.rsplit('/')
        .find(|seg| !seg.is_empty())
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// `add` 撞已有 id 时最多尝试的序号后缀个数。
const MAX_ID_SUFFIX: u32 = 9;

/// 删除闸门：跨期确认 + 速率上限（**纯函数**，上限与时间可注入，便于单测）。
///
/// 语义（与 [`EvolutionTask::apply_deletion`] 的软删除通道配套）：
/// - **首次提议** → 只登记不执行（记 `withheld`）；
/// - **上期已提议、本期再提** → 执行（记 `confirmed`），单期最多 `confirm_limit` 条；
/// - **超过速率上限** → 留在待删清单等下一期（不丢弃）；
/// - **被提议满 `max_proposals` 期** → 强制确认，无视上限——连续多期主张同一删除是
///   强信号，否则会永远排不上队、垃圾条目永久滞留；
/// - **上期提议、本期未再提** → 视为撤回（记 `withdrawn`），移出清单。
///
/// 为什么这不算「机械阈值判内容质量」（ADR-017 已否决的那类）：本函数不判断一条内容
/// 该不该删，只决定「同一条删除主张要等多久才生效、一期最多生效几条」——管的是变更
/// 速率与稳定性，内容判断仍全部交给综述智能体。
fn gate_deletions(
    plan: &[DeletionPlan],
    prev: &[PendingDeletion],
    now: &str,
    confirm_limit: usize,
    max_proposals: u32,
) -> DeletionGate {
    use std::collections::{BTreeSet, HashMap};

    // 本期提议去重（同一期重复提议同一条只算一次），并归一化 kind/id
    let mut proposed: Vec<(String, String, String)> = Vec::new();
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for d in plan {
        let kind = d.kind.trim().to_lowercase();
        let id = normalize_entry_id(&d.id);
        if id.is_empty() {
            continue;
        }
        if seen.insert((kind.clone(), id.clone())) {
            proposed.push((kind, id, d.reason.clone()));
        }
    }

    let prev_map: HashMap<(String, String), &PendingDeletion> = prev
        .iter()
        .map(|p| ((p.kind.clone(), p.id.clone()), p))
        .collect();

    let mut confirmed: Vec<DeletionPlan> = Vec::new();
    let mut pending: Vec<PendingDeletion> = Vec::new();
    let mut withheld = 0usize;

    for (kind, id, reason) in &proposed {
        let prev_item = prev_map.get(&(kind.clone(), id.clone()));
        let proposals = prev_item.map(|p| p.proposals + 1).unwrap_or(1);
        // 连续主张到上限 → 强制确认（不再受单期上限约束）
        let forced = proposals >= max_proposals;
        if prev_item.is_some() && (confirmed.len() < confirm_limit || forced) {
            confirmed.push(DeletionPlan {
                kind: kind.clone(),
                id: id.clone(),
                reason: reason.clone(),
            });
        } else {
            withheld += 1;
            pending.push(PendingDeletion {
                kind: kind.clone(),
                id: id.clone(),
                reason: reason.clone(),
                first_seen: prev_item
                    .map(|p| p.first_seen.clone())
                    .unwrap_or_else(|| now.to_string()),
                proposals,
            });
        }
    }

    // 上期提议、本期未再提 → 撤回（模型已改变判断，不该继续挂着）
    let proposed_keys: BTreeSet<(String, String)> = proposed
        .iter()
        .map(|(k, i, _)| (k.clone(), i.clone()))
        .collect();
    let withdrawn = prev
        .iter()
        .filter(|p| !proposed_keys.contains(&(p.kind.clone(), p.id.clone())))
        .count();

    pending.sort_by(|a, b| (&a.first_seen, &a.kind, &a.id).cmp(&(&b.first_seen, &b.kind, &b.id)));

    DeletionGate {
        confirmed,
        pending,
        withheld,
        withdrawn,
    }
}

/// 复活检测：写入前若归档里有同 id 条目，说明这条知识「被删过、现在又被写回」。
///
/// 分两步，**顺序不可交换**（2026-10 审查中危）：
///
/// 1. [`archived_copy`]：写入前**只查不删**，拿到归档副本位置；
/// 2. 调用方写新内容；
/// 3. [`reclaim_archive`]：**新内容写成功后**才删归档副本，并计入复活。
///
/// 旧实现在写新正文之前就 `delete` 归档副本——`_archive` 是条目被删后的唯一凭据，
/// 写一失败（配额、后端抖动、进程被杀）这条知识就永久消失，而报告的 `revived`
/// 还记了一次「复活成功」。先写后删的最坏结果是「归档副本多留一份」，可以靠下一次
/// 写回再收；反过来是不可恢复的数据丢失。
///
/// **为什么放在写入侧**：只有写回的那一刻才知道「上次删错了」——这是摆动
/// （写入≈删除）唯一可逐条计数的信号；放在报告侧只能看到汇总，追溯不到条目。
async fn archived_copy(ctx: &TaskContext, kind: &str, id: &str) -> Option<TianyanUri> {
    let archive = archive_uri_of(kind, id)?;
    match ctx.vfs.exists(&archive).await {
        Ok(true) => Some(archive),
        Ok(false) => None,
        Err(e) => {
            tracing::warn!(archive = %archive, error = %e, "归档存在性检查失败，按未复活处理");
            None
        }
    }
}

/// 归档副本位置（与 [`EvolutionTask::apply_deletion`] 的归档通道一致）。
fn archive_uri_of(kind: &str, id: &str) -> Option<TianyanUri> {
    match kind {
        "memory" => Some(TianyanUri::new(
            ContextNamespace::Memory,
            vec!["archive".to_string(), id.to_string()],
        )),
        "skill" => Some(TianyanUri::new(
            ContextNamespace::Skill,
            vec!["_archive".to_string(), id.to_string()],
        )),
        "rule" => Some(TianyanUri::new(
            ContextNamespace::Agent,
            vec![
                "_archive".to_string(),
                "learned".to_string(),
                id.to_string(),
            ],
        )),
        _ => None,
    }
}

/// 复活确认：新内容**已写成功**之后取回归档副本（删副本），返回是否计入复活。
///
/// 传入 `None`（没查到归档副本）直接返回 `false`；删除失败也返回 `false`
/// （`warn!`，归档副本保留——下次写回还能再收）。
async fn reclaim_archive(ctx: &TaskContext, archive: Option<&TianyanUri>) -> bool {
    let Some(archive) = archive else {
        return false;
    };
    match ctx.vfs.delete(archive).await {
        Ok(()) => {
            tracing::info!(archive = %archive, "检测到复活：归档副本已取回");
            true
        }
        Err(e) => {
            tracing::warn!(archive = %archive, error = %e, "归档副本删除失败，复活计为未命中（归档副本保留）");
            false
        }
    }
}

/// 为 `add` 动作选一个不冲突的记忆 id：撞已有条目时加序号后缀。
///
/// 为什么不覆盖：`add` 的语义是「新增一条」，模型给的 id 相撞多半是命名凑巧，
/// 覆盖会静默丢掉既有内容。真正的「更新同一条」应走 `merge` 动作。
async fn unique_memory_id(ctx: &TaskContext, category: MemoryCategory, id: &str) -> Result<String> {
    if !ctx.vfs.exists(&category.default_uri(id)).await? {
        return Ok(id.to_string());
    }
    for n in 2..=MAX_ID_SUFFIX {
        let candidate = format!("{id}-{n}");
        if !ctx.vfs.exists(&category.default_uri(&candidate)).await? {
            return Ok(candidate);
        }
    }
    // 序号用尽：回退时间戳，保证一定能写（不让一个命名冲突丢掉整条记忆）
    Ok(format!("evo-{}-0", chrono::Utc::now().timestamp()))
}

/// 解析记忆类别。
fn parse_category(category: &str) -> Result<MemoryCategory> {
    match category.to_lowercase().as_str() {
        "preference" => Ok(MemoryCategory::Preference),
        "decision" => Ok(MemoryCategory::Decision),
        "fact" => Ok(MemoryCategory::Fact),
        "entity" => Ok(MemoryCategory::Entity),
        "pattern" => Ok(MemoryCategory::Pattern),
        "successful_case" | "success" => Ok(MemoryCategory::SuccessfulCase),
        "failed_case" | "failure" => Ok(MemoryCategory::FailedCase),
        other => Err(TianyanError::Custom(format!(
            "evolution: 未知记忆类别：{other}"
        ))),
    }
}

/// 采集单个命名空间的清单（**递归**叶子 + L0 摘要首行；归档子树跳过；受条目上限约束）。
///
/// **必须递归**：旧实现遇到目录直接 `continue`，只列顶层文件。实测生产库 skill 402 条
/// 叶子只有 73 条在顶层、agent/learned 801 条只有 125 条——**82% 的技能与 84% 的经验
/// 从未进过综述材料**。看不见的知识不会被告知、被合并、被淘汰，它们只会一直占着库位：
/// 「清单里没有」和「不存在」对综述员是同一件事。
async fn collect_inventory_ns(
    ctx: &TaskContext,
    label: &str,
    root: &TianyanUri,
    out: &mut String,
    count: &mut usize,
    max: usize,
    depth: usize,
) {
    if depth > 4 || *count >= max {
        return;
    }
    let entries = match ctx.vfs.list(root).await {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries {
        if *count >= max {
            break;
        }
        if entry.is_directory() {
            // 归档/备份子树不是活跃知识，递归进去只会挤占预算。
            if is_archive_path(entry.uri()) {
                continue;
            }
            Box::pin(collect_inventory_ns(
                ctx,
                label,
                entry.uri(),
                out,
                count,
                max,
                depth + 1,
            ))
            .await;
            continue;
        }
        let relative = entry.uri().path().join("/");
        let abstract_text = ctx.vfs.read_abstract(entry.uri()).await.unwrap_or_default();
        let first_line = abstract_text.lines().next().unwrap_or("").to_string();
        out.push_str(&format!("{label}/{relative}: {first_line}"));
        out.push('\n');
        *count += 1;
    }
}

/// 归档/备份子树判定（清单递归时跳过——它们不是活跃知识）。
fn is_archive_path(uri: &TianyanUri) -> bool {
    uri.path()
        .iter()
        .any(|seg| seg == "_archive" || seg == "archive")
}

/// 递归统计活跃叶子条目数（分区清单里给「未展开区域」报数用）。
async fn count_leaf_entries(ctx: &TaskContext, dir: &TianyanUri, depth: usize) -> usize {
    if depth > 4 {
        return 0;
    }
    let entries = match ctx.vfs.list(dir).await {
        Ok(e) => e,
        Err(_) => return 0,
    };
    let mut n = 0usize;
    for entry in entries {
        if entry.is_directory() {
            if is_archive_path(entry.uri()) {
                continue;
            }
            n += Box::pin(count_leaf_entries(ctx, entry.uri(), depth + 1)).await;
            continue;
        }
        if memory_paths::is_operational_path(entry.uri()) {
            continue;
        }
        n += 1;
    }
    n
}

/// 清单分区（Auto-Dreamer 的 selected working region）：每期只展开一个区域。
///
/// 区域顺序与 [`collect_inventory`] 里的分支一一对应（memory 走递归叶子采集器，
/// 其余走通用递归采集器）。
fn inventory_regions() -> [(&'static str, TianyanUri); INVENTORY_REGION_COUNT] {
    [
        ("memory", TianyanUri::new(ContextNamespace::Memory, vec![])),
        ("skill", TianyanUri::new(ContextNamespace::Skill, vec![])),
        (
            "agent/learned",
            TianyanUri::new(ContextNamespace::Agent, vec!["learned".to_string()]),
        ),
        (
            "agent/roles",
            TianyanUri::new(ContextNamespace::Agent, vec!["roles".to_string()]),
        ),
    ]
}

/// 递归采集记忆清单（叶子条目 + L0 摘要首行；运维子域跳过；受条目上限约束）。
///
/// 记忆为嵌套结构（cases/events/facts 子目录）——旧实现对 memory 仅浅列
/// 目录名，综述看不到条目明细，无法执行"同主题合并"等巩固操作。
async fn collect_memory_inventory(
    ctx: &TaskContext,
    dir: &TianyanUri,
    out: &mut String,
    count: &mut usize,
    max: usize,
    depth: usize,
) {
    if depth > 3 || *count >= max {
        return;
    }
    let entries = match ctx.vfs.list(dir).await {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries {
        if *count >= max {
            break;
        }
        if memory_paths::is_operational_path(entry.uri()) {
            continue;
        }
        if entry.is_directory() {
            Box::pin(collect_memory_inventory(
                ctx,
                entry.uri(),
                out,
                count,
                max,
                depth + 1,
            ))
            .await;
            continue;
        }
        let relative = entry.uri().path().join("/");
        let abstract_text = ctx.vfs.read_abstract(entry.uri()).await.unwrap_or_default();
        let first_line = abstract_text.lines().next().unwrap_or("").to_string();
        out.push_str(&format!("memory/{relative}: {first_line}"));
        out.push('\n');
        *count += 1;
    }
}

/// 在命名空间下按名字递归查找条目（文件或目录均可；深度上限防失控）。
///
/// 历史缺陷：此前仅匹配**目录**条目（`if !entry.is_directory() { continue; }`），
/// 而规则/技能/记忆条目在 VFS 中均为文件——演化删除通道自上线起从未命中过
/// 任何目标（"删除目标不存在，跳过"被静默吞掉），三个软删归档目录恒为空。
/// 旧测试以目录形态的 mock 条目掩盖了该缺陷（与生产数据形态不一致）。
///
/// **跳过归档子树**（`is_archive_path`）：删除通道拿它找「活条目」——命中
/// `memory/archive/{id}` 会让 `archive == original`（同一个 URI），写回后
/// `delete(&original)` 把唯一的归档副本自己删掉（内容不可恢复）。清单递归同理。
async fn find_entry(
    ctx: &TaskContext,
    uri: &TianyanUri,
    name: &str,
    depth: usize,
) -> Result<Option<TianyanUri>> {
    if depth > 4 {
        return Ok(None);
    }
    let entries = match ctx.vfs.list(uri).await {
        Ok(e) => e,
        Err(_) => return Ok(None),
    };
    for entry in entries {
        if is_archive_path(entry.uri()) {
            continue;
        }
        let entry_name = entry.uri().path().last().cloned().unwrap_or_default();
        if entry_name == name {
            return Ok(Some(entry.uri().clone()));
        }
        if entry.is_directory() {
            if let Some(found) = Box::pin(find_entry(ctx, entry.uri(), name, depth + 1)).await? {
                return Ok(Some(found));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tianyan::test_utils::MockVfs;
    use tianyan::vfs::{ContentStore, SummaryEngine, VfsCore, VfsSearch, VirtualFileSystem};

    /// 动态本体是进程级缓存（`resolve_relation` / `learn_relation_aliases` 共用）：
    /// 涉及它的测试必须串行——并行时一条测试的 `clear_dynamic_*` 会打掉另一条的断言。
    static ONTOLOGY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn ontology_lock() -> std::sync::MutexGuard<'static, ()> {
        ONTOLOGY_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner())
    }

    struct FakeExecutor {
        response: String,
    }

    #[async_trait]
    impl EvolutionReviewExecutor for FakeExecutor {
        async fn review(&self, _input: &str) -> Result<String> {
            Ok(self.response.clone())
        }
    }

    /// 记录「写内容 / 删条目」调用顺序、并可注入写入失败的 VFS 替身。
    ///
    /// **为什么需要它**：`MockVfs` 不能注入写入失败，而「写新正文失败时归档副本必须
    /// 还在」这条契约只能靠观测调用顺序证明（先删后写 vs 先写后删）。真实后端上要
    /// 造「写到一半失败」得先让 sqlite 坏掉，代价与收益不成比例。
    struct OrderSpyVfs {
        inner: Arc<MockVfs>,
        events: std::sync::Mutex<Vec<String>>,
        fail_writes: std::sync::atomic::AtomicBool,
    }

    impl OrderSpyVfs {
        fn new(inner: Arc<MockVfs>) -> Self {
            Self {
                inner,
                events: std::sync::Mutex::new(Vec::new()),
                fail_writes: std::sync::atomic::AtomicBool::new(false),
            }
        }

        /// 打开写入失败注入（此后任何内容写入都返回 Err）。
        fn fail_writes(&self) {
            self.fail_writes
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }

        fn record(&self, event: String) {
            self.events
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(event);
        }

        /// 调用序列（`write {uri}` / `delete {uri}`），按发生顺序。
        fn events(&self) -> Vec<String> {
            self.events
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
        }
    }

    #[async_trait]
    impl VfsCore for OrderSpyVfs {
        async fn initialize(&self) -> Result<()> {
            self.inner.initialize().await
        }
        async fn exists(&self, uri: &TianyanUri) -> Result<bool> {
            self.inner.exists(uri).await
        }
        async fn get_entry(&self, uri: &TianyanUri) -> Result<tianyan::vfs::ContextEntry> {
            self.inner.get_entry(uri).await
        }
        async fn create_directory(&self, uri: &TianyanUri) -> Result<tianyan::vfs::ContextEntry> {
            self.inner.create_directory(uri).await
        }
        async fn create_file(&self, uri: &TianyanUri) -> Result<tianyan::vfs::ContextEntry> {
            self.inner.create_file(uri).await
        }
        async fn delete(&self, uri: &TianyanUri) -> Result<()> {
            self.record(format!("delete {uri}"));
            self.inner.delete(uri).await
        }
        async fn list(&self, uri: &TianyanUri) -> Result<Vec<tianyan::vfs::ContextEntry>> {
            self.inner.list(uri).await
        }
        async fn move_entry(&self, source: &TianyanUri, destination: &TianyanUri) -> Result<()> {
            self.inner.move_entry(source, destination).await
        }
        async fn get_all_content_metadata(
            &self,
            uri: &TianyanUri,
        ) -> Result<std::collections::HashMap<ContentLevel, tianyan::vfs::ContentMetadata>>
        {
            self.inner.get_all_content_metadata(uri).await
        }
    }

    #[async_trait]
    impl ContentStore for OrderSpyVfs {
        async fn write(&self, uri: &TianyanUri, level: ContentLevel, content: &str) -> Result<()> {
            self.record(format!("write {uri}"));
            if self.fail_writes.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(TianyanError::Custom("注入：内容写入失败".to_string()));
            }
            self.inner.write(uri, level, content).await
        }
        async fn read(&self, uri: &TianyanUri, level: ContentLevel) -> Result<String> {
            self.inner.read(uri, level).await
        }
        async fn append(&self, uri: &TianyanUri, content: &str) -> Result<()> {
            self.inner.append(uri, content).await
        }
        async fn has_content(&self, uri: &TianyanUri, level: ContentLevel) -> Result<bool> {
            self.inner.has_content(uri, level).await
        }
    }

    #[async_trait]
    impl VfsSearch for OrderSpyVfs {
        async fn search(
            &self,
            query: &str,
            limit: usize,
            namespace: Option<ContextNamespace>,
        ) -> Result<Vec<tianyan::common::types::SearchResult>> {
            self.inner.search(query, limit, namespace).await
        }
        async fn update_summary_vectors(
            &self,
            uri: &TianyanUri,
            abstract_content: &str,
            overview_content: &str,
        ) -> Result<()> {
            self.inner
                .update_summary_vectors(uri, abstract_content, overview_content)
                .await
        }
    }

    #[async_trait]
    impl VirtualFileSystem for OrderSpyVfs {}

    fn make_context(vfs: Arc<MockVfs>) -> TaskContext {
        make_context_with_config(vfs, tianyan::config::TianyanConfig::default())
    }

    fn make_context_with_config(
        vfs: Arc<dyn VirtualFileSystem>,
        config: tianyan::config::TianyanConfig,
    ) -> TaskContext {
        let chat: Arc<dyn tianyan::model::ChatService> =
            Arc::new(tianyan::test_utils::MockChatService::new());
        let summary_engine = Arc::new(SummaryEngine::new(chat.clone(), "test-model"));
        let config = Arc::new(config);
        TaskContext::new(vfs, summary_engine, None, config)
    }
    /// ADR-062 §2.2：演化写入必须同时落结构化事实——它是「同主题单活值」的判据，
    /// 也是以后旧结论能自动退场的唯一依据。
    ///
    /// 判别力：把 `apply_memory` 改回「只写正文与摘要」，本用例红（事实查不到）。
    #[tokio::test]
    async fn test_apply_memory_writes_structured_facts() {
        let vfs = Arc::new(MockVfs::new());
        let db = tianyan::db::Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let ctx = make_context_with_config(
            vfs.clone() as Arc<dyn VirtualFileSystem>,
            tianyan::config::TianyanConfig::default(),
        )
        .with_db(db.clone());
        let task = new_task();

        let plan = MemoryPlan {
            action: "add".to_string(),
            category: "fact".to_string(),
            content: "用户偏好表格输出".to_string(),
            importance: 0.8,
            id: Some("user-prefers-table".to_string()),
            merge_from: Vec::new(),
            facts: vec![PlannedFact {
                subject: "用户".to_string(),
                predicate: "偏好输出".to_string(),
                object: "表格".to_string(),
            }],
            topic: Some("表格输出偏好".to_string()),
        };
        task.apply_memory(&ctx, &plan, 0).await.unwrap();

        let uri = TianyanUri::new(
            ContextNamespace::Memory,
            vec!["facts".to_string(), "user-prefers-table".to_string()],
        );
        // ① 正文带事实声明块（人读条目时看得见「这条主张了什么」）
        let body = vfs.read_content(&uri, ContentLevel::Detail).await.unwrap();
        assert!(body.contains("用户｜preference（偏好）｜表格"), "{body}");
        // ② 事实落库且为活值
        let facts = tianyan::db::FactsRepo::new(db)
            .facts_of(uri.as_str())
            .await
            .unwrap();
        assert_eq!(facts.len(), 1, "{facts:?}");
        assert_eq!(facts[0].subject, "用户");
        assert_eq!(
            facts[0].predicate, "preference",
            "词表别名（偏好输出）应归一为规范 id"
        );
        assert_eq!(facts[0].state, tianyan::db::FactState::Active);
    }

    /// 记忆本体 v0 第五批：`predicate_merges` 把候选池里的词学成别名（VFS 数据）并清候选；
    /// `drop` 只清候选；`from` 不在候选池 → 跳过（防凭空造别名）。
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn test_apply_predicate_merges_learns_alias_or_drops() {
        let _g = ontology_lock();
        let vfs = Arc::new(MockVfs::new());
        let db = tianyan::db::Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let ctx = make_context_with_config(
            vfs.clone() as Arc<dyn VirtualFileSystem>,
            tianyan::config::TianyanConfig::default(),
        )
        .with_db(db.clone());
        let task = new_task();

        tianyan::memory::record_predicate_candidate(&db, "随便写写", Some("用户｜甲"))
            .await
            .unwrap();
        tianyan::memory::record_predicate_candidate(&db, "没意义", Some("用户｜乙"))
            .await
            .unwrap();

        let merges = vec![
            PredicateMerge {
                from: "随便写写".to_string(),
                to: "constraint".to_string(),
                reason: "归到约束".to_string(),
            },
            PredicateMerge {
                from: "没意义".to_string(),
                to: "drop".to_string(),
                reason: String::new(),
            },
            PredicateMerge {
                from: "不在池里".to_string(),
                to: "method".to_string(),
                reason: String::new(),
            },
        ];
        let n = task.apply_predicate_merges(&ctx, &merges).await.unwrap();
        assert_eq!(n, 2, "一条学别名 + 一条 drop；不在池里的跳过");

        assert_eq!(
            tianyan::memory::resolve_relation("随便写写").map(|r| r.id),
            Some("constraint".to_string()),
            "别名已学（缓存立即生效）"
        );
        let left = tianyan::memory::list_predicate_candidates(&db, 10)
            .await
            .unwrap();
        assert!(left.is_empty(), "两条候选都已清：{left:?}");
        assert_eq!(tianyan::memory::resolve_relation("不在池里"), None);
        let body = vfs
            .read_content(&tianyan::memory::aliases_uri(), ContentLevel::Detail)
            .await
            .unwrap();
        assert!(body.contains("随便写写"), "{body}");

        tianyan::memory::clear_dynamic_aliases();
    }

    /// 记忆本体 v0 第六批：`relation_proposals` 把候选池里的词立为新关系（写 VFS + 学别名 + 清候选）；
    /// 引用数不足（attempts 合计 < 3）或 from 不在候选池 → 跳过。
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn test_apply_relation_proposals_learns_new_relation() {
        let _g = ontology_lock();
        let vfs = Arc::new(MockVfs::new());
        let db = tianyan::db::Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let ctx = make_context_with_config(
            vfs.clone() as Arc<dyn VirtualFileSystem>,
            tianyan::config::TianyanConfig::default(),
        )
        .with_db(db.clone());
        let task = new_task();

        // 两条候选：痛点词 attempts=3（够门槛）；偶发词 attempts=1（不够）
        for _ in 0..3 {
            tianyan::memory::record_predicate_candidate(&db, "痛点词", Some("用户｜甲"))
                .await
                .unwrap();
        }
        tianyan::memory::record_predicate_candidate(&db, "偶发词", Some("用户｜乙"))
            .await
            .unwrap();

        let proposals = vec![
            RelationProposal {
                id: "pain_point".to_string(),
                label: "痛点".to_string(),
                single: false,
                reason: "反复出现的痛点".to_string(),
                from: vec!["痛点词".to_string()],
            },
            RelationProposal {
                id: "rare_rel".to_string(),
                label: "偶发".to_string(),
                single: false,
                reason: "引用数不足".to_string(),
                from: vec!["偶发词".to_string()],
            },
        ];
        let n = task
            .apply_relation_proposals(&ctx, &proposals)
            .await
            .unwrap();
        assert_eq!(n, 1, "只固化引用数够的那条");

        assert_eq!(
            tianyan::memory::resolve_relation("痛点词").map(|r| r.id),
            Some("pain_point".to_string()),
            "候选词成为新关系的别名"
        );
        assert!(tianyan::memory::relation_by_id("pain_point").is_some());
        assert!(
            tianyan::memory::relation_by_id("rare_rel").is_none(),
            "未达门槛的不固化"
        );
        let left = tianyan::memory::list_predicate_candidates(&db, 10)
            .await
            .unwrap();
        assert_eq!(left.len(), 1, "{left:?}");
        assert_eq!(left[0].predicate, "偶发词");

        tianyan::memory::clear_dynamic_ontology();
    }

    // ── 真实后端（SqliteBackend）集成验证 ────────────────────────────
    // find_entry 缺陷的教训：旧测试以"目录形态"Mock 条目掩盖了与生产
    // 数据形态（文件条目）的差异。以下测试在真实存储后端上锁定删除/合并链。

    /// 构造真实后端 VFS（SqliteBackend + 内存 DB + 内存向量）。
    async fn real_vfs() -> Arc<dyn VirtualFileSystem> {
        use tianyan::db::Database;
        // 真实后端实现住在 `plugins/storage-sqlite`（ADR-049 期 2 序 4），本 crate 以
        // **测试期 dev-dependency** 引入（生产依赖图里没有这条边）；**必须**继续用
        // SqliteBackend——下面的测试正是在真实条目形态上锁定删除/合并链，换成本地
        // 文件/桩会把「Mock 形态掩盖缺陷」这条教训重新引入。
        use tianyan::test_utils::InMemoryVectorStorage;
        use tianyan::vfs::{StorageBackend, VirtualFileSystemBuilder};
        use tianyan_storage_sqlite::SqliteBackend;
        let database = Database::open_in_memory().unwrap();
        let storage: Arc<dyn StorageBackend> = Arc::new(SqliteBackend::new(database));
        // 向量存储只是脚手架（被锁定的链路是结构化条目）：`InMemoryVectorStorage`
        // 与 core 测试里的 `MockVectorStorage` 同为 8 维空实现，语义等价。
        let vector: Arc<dyn tianyan::vfs::VectorStorage> = Arc::new(InMemoryVectorStorage::new());
        let vfs = VirtualFileSystemBuilder::new()
            .with_storage(storage)
            .with_vector_storage(vector)
            .build()
            .unwrap();
        vfs.initialize().await.unwrap();
        Arc::new(vfs)
    }

    /// 同 [`real_vfs`]，但把 `Database` 句柄也交出来：合并/复活类断言要直接查
    /// `vfs_facts`（取代链）与 `vfs_entries`（topic / importance）两列。
    async fn real_vfs_with_db() -> (Arc<dyn VirtualFileSystem>, Arc<tianyan::db::Database>) {
        use tianyan::db::Database;
        use tianyan::test_utils::InMemoryVectorStorage;
        use tianyan::vfs::{StorageBackend, VirtualFileSystemBuilder};
        use tianyan_storage_sqlite::SqliteBackend;
        let database = Database::open_in_memory().unwrap();
        let storage: Arc<dyn StorageBackend> = Arc::new(SqliteBackend::new(database.clone()));
        let vector: Arc<dyn tianyan::vfs::VectorStorage> = Arc::new(InMemoryVectorStorage::new());
        let vfs = VirtualFileSystemBuilder::new()
            .with_storage(storage)
            .with_vector_storage(vector)
            .build()
            .unwrap();
        vfs.initialize().await.unwrap();
        (Arc::new(vfs), database)
    }

    /// 读 `vfs_entries` 的 `topic` / `importance` 两列（属性落库的唯一可观测面）。
    async fn entry_attributes(
        db: &Arc<tianyan::db::Database>,
        uri: &TianyanUri,
    ) -> (Option<String>, f64) {
        let sql = format!(
            "SELECT topic, importance FROM vfs_entries WHERE uri = '{}'",
            uri.as_str()
        );
        let conn = db.lock().await;
        conn.query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?)))
            .expect("目标条目应已落 vfs_entries")
    }

    #[tokio::test]
    async fn test_apply_deletion_real_backend_hits_nested_file() {
        // 真实后端形态：深层文件（cases/failed_tasks/{id}）必须命中并归档
        let vfs = real_vfs().await;
        let ctx = make_context_with_config(vfs.clone(), tianyan::config::TianyanConfig::default());
        let task = EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        );
        let entry = TianyanUri::new(
            ContextNamespace::Memory,
            vec![
                "cases".to_string(),
                "failed_tasks".to_string(),
                "old-case".to_string(),
            ],
        );
        vfs.write_content(&entry, "旧案例内容").await.unwrap();
        vfs.write_abstract(&entry, "旧摘要").await.unwrap();

        let d = DeletionPlan {
            kind: "memory".to_string(),
            id: "old-case".to_string(),
            reason: "已过时".to_string(),
        };
        task.apply_deletion(&ctx, &d).await.unwrap();

        assert!(
            !vfs.exists(&entry).await.unwrap(),
            "原条目应删除（真实后端）"
        );
        let archive = TianyanUri::new(
            ContextNamespace::Memory,
            vec!["archive".to_string(), "old-case".to_string()],
        );
        let archived = vfs
            .read_content(&archive, ContentLevel::Detail)
            .await
            .unwrap();
        assert_eq!(archived, "旧案例内容", "归档副本应保留内容（真实后端）");
    }

    /// 审查回归：删除通道的查找不得命中归档子树本身。
    ///
    /// 判别力：`find_entry` 不做 `is_archive_path` 过滤时，只剩归档副本的
    /// `memory/archive/{id}` 会被当成「活条目」→ `archive == original`（同一个
    /// URI）→ 写回后 `delete(&original)` 把唯一的归档副本自己删掉（不可恢复）。
    #[tokio::test]
    async fn test_apply_deletion_does_not_touch_archive_copy() {
        let vfs = real_vfs().await;
        let ctx = make_context_with_config(vfs.clone(), tianyan::config::TianyanConfig::default());
        let task = EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        );
        // 活跃位置已不存在，只剩归档副本
        let archive = TianyanUri::new(
            ContextNamespace::Memory,
            vec!["archive".to_string(), "old-case".to_string()],
        );
        vfs.write_content(&archive, "归档内容").await.unwrap();
        vfs.write_abstract(&archive, "[已归档] 旧摘要")
            .await
            .unwrap();

        let d = DeletionPlan {
            kind: "memory".to_string(),
            id: "old-case".to_string(),
            reason: "已过时".to_string(),
        };
        task.apply_deletion(&ctx, &d).await.unwrap();

        assert!(
            vfs.exists(&archive).await.unwrap(),
            "只剩归档副本时，删除通道不得把归档副本删掉"
        );
        let content = vfs
            .read_content(&archive, ContentLevel::Detail)
            .await
            .unwrap();
        assert_eq!(content, "归档内容");
    }

    // ── id 归一化与消歧（2026-10-17 数据审计：23 条畸形路径的防复发）─────

    #[test]
    fn test_normalize_entry_id_strips_prefixes() {
        let cases = [
            ("evo-123", "evo-123"),
            ("  evo-123  ", "evo-123"),
            ("project-digital-brain", "project-digital-brain"),
            ("memory/facts/evo-123", "evo-123"),
            ("user/preferences/evo-123", "evo-123"),
            ("tianyan://memory/facts/evo-123", "evo-123"),
            ("tianyan://user/entities/project-x", "project-x"),
            ("memory/facts/memory/facts/evo-123", "evo-123"),
            ("evo-123/", "evo-123"),
            ("", ""),
        ];
        for (raw, expected) in cases {
            assert_eq!(normalize_entry_id(raw), expected, "raw={raw:?}");
        }
    }

    #[tokio::test]
    async fn test_apply_memory_normalizes_path_style_id() {
        // 路径式 id（LLM 回传 vfs_read 结果）必须落到归一化路径，不得产生畸形副本
        let vfs = real_vfs().await;
        let ctx = make_context_with_config(vfs.clone(), tianyan::config::TianyanConfig::default());
        let task = EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        );
        let plan = MemoryPlan {
            action: "add".to_string(),
            category: "fact".to_string(),
            content: "路径式 id 应归一化".to_string(),
            importance: 0.8,
            id: Some("memory/facts/dup-id".to_string()),
            merge_from: Vec::new(),
            facts: Vec::new(),
            topic: None,
        };
        task.apply_memory(&ctx, &plan, 0).await.unwrap();

        let expected = TianyanUri::new(
            ContextNamespace::Memory,
            vec!["facts".to_string(), "dup-id".to_string()],
        );
        assert!(
            vfs.exists(&expected).await.unwrap(),
            "应写入归一化路径 facts/dup-id"
        );
        let malformed = TianyanUri::new(
            ContextNamespace::Memory,
            vec![
                "facts".to_string(),
                "memory".to_string(),
                "facts".to_string(),
                "dup-id".to_string(),
            ],
        );
        assert!(
            !vfs.exists(&malformed).await.unwrap(),
            "不得产生 facts/memory/facts/dup-id 畸形路径"
        );
    }

    #[tokio::test]
    async fn test_same_run_memories_get_distinct_ids() {
        // 同一次运行（同一秒）的多条无 id 记忆必须消歧（时间戳 + 序号）
        let vfs = real_vfs().await;
        let ctx = make_context_with_config(vfs.clone(), tianyan::config::TianyanConfig::default());
        let task = EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        );
        for seq in 0..3 {
            let plan = MemoryPlan {
                action: "add".to_string(),
                category: "fact".to_string(),
                content: format!("同运行第 {seq} 条"),
                importance: 0.5,
                id: None,
                merge_from: Vec::new(),
                facts: Vec::new(),
                topic: None,
            };
            task.apply_memory(&ctx, &plan, seq).await.unwrap();
        }
        let facts = TianyanUri::new(ContextNamespace::Memory, vec!["facts".to_string()]);
        let entries = vfs.list(&facts).await.unwrap();
        let names: Vec<String> = entries
            .iter()
            .map(|e| e.uri().path().last().cloned().unwrap_or_default())
            .collect();
        assert_eq!(names.len(), 3, "三条记忆均写入: {names:?}");
        let unique: std::collections::HashSet<&String> = names.iter().collect();
        assert_eq!(unique.len(), 3, "同运行内 id 必须消歧: {names:?}");
    }

    #[tokio::test]
    async fn test_merge_normalizes_path_style_target_id() {
        // merge 的 target_id 为路径式/URI 式时须命中既有条目并原地重写
        let vfs = real_vfs().await;
        let ctx = make_context_with_config(vfs.clone(), tianyan::config::TianyanConfig::default());
        let task = EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        );
        let existing = TianyanUri::new(
            ContextNamespace::Memory,
            vec!["facts".to_string(), "topic-x".to_string()],
        );
        vfs.write_content(&existing, "旧内容").await.unwrap();
        vfs.write_abstract(&existing, "旧摘要").await.unwrap();

        let plan = MemoryPlan {
            action: "merge".to_string(),
            category: "fact".to_string(),
            content: "归纳后的新内容".to_string(),
            importance: 0.9,
            id: Some("tianyan://memory/facts/topic-x".to_string()),
            merge_from: Vec::new(),
            facts: Vec::new(),
            topic: None,
        };
        task.apply_memory_merge(&ctx, &plan).await.unwrap();

        let detail = vfs
            .read_content(&existing, ContentLevel::Detail)
            .await
            .unwrap();
        assert!(
            detail.contains("归纳后的新内容"),
            "既有条目应被原地重写: {detail}"
        );
        let facts = TianyanUri::new(ContextNamespace::Memory, vec!["facts".to_string()]);
        let entries = vfs.list(&facts).await.unwrap();
        assert_eq!(entries.len(), 1, "不得产生重复副本: {entries:?}");
    }

    #[tokio::test]
    async fn test_deletion_normalizes_path_style_id() {
        // 删除通道：路径式 id 必须命中并归档（不得静默跳过）
        let vfs = real_vfs().await;
        let ctx = make_context_with_config(vfs.clone(), tianyan::config::TianyanConfig::default());
        let task = EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        );
        let victim = TianyanUri::new(
            ContextNamespace::Memory,
            vec![
                "cases".to_string(),
                "failed_tasks".to_string(),
                "victim".to_string(),
            ],
        );
        vfs.write_content(&victim, "受害条目").await.unwrap();
        vfs.write_abstract(&victim, "受害摘要").await.unwrap();

        let d = DeletionPlan {
            kind: "memory".to_string(),
            id: "memory/cases/failed_tasks/victim".to_string(),
            reason: "测试".to_string(),
        };
        task.apply_deletion(&ctx, &d).await.unwrap();

        assert!(
            !vfs.exists(&victim).await.unwrap(),
            "路径式 id 亦应命中删除"
        );
        let archive = TianyanUri::new(
            ContextNamespace::Memory,
            vec!["archive".to_string(), "victim".to_string()],
        );
        assert!(
            vfs.exists(&archive).await.unwrap(),
            "应归档到 memory/archive/victim"
        );
    }

    #[tokio::test]
    async fn test_apply_memory_merge_real_backend() {
        // 真实后端：目标原地重写 + 源归档删除（全链路）
        let vfs = real_vfs().await;
        let ctx = make_context_with_config(vfs.clone(), tianyan::config::TianyanConfig::default());
        let task = EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        );
        let a = TianyanUri::new(
            ContextNamespace::Memory,
            vec![
                "cases".to_string(),
                "failed_tasks".to_string(),
                "theme-a".to_string(),
            ],
        );
        let b = TianyanUri::new(
            ContextNamespace::Memory,
            vec![
                "cases".to_string(),
                "failed_tasks".to_string(),
                "theme-b".to_string(),
            ],
        );
        vfs.write_content(&a, "旧内容 A").await.unwrap();
        vfs.write_abstract(&a, "旧摘要 A").await.unwrap();
        vfs.write_content(&b, "旧内容 B").await.unwrap();

        let m = MemoryPlan {
            action: "merge".to_string(),
            category: "failed_case".to_string(),
            content: "归纳后的主题内容".to_string(),
            importance: 0.9,
            id: Some("theme-a".to_string()),
            merge_from: vec!["theme-b".to_string()],
            facts: Vec::new(),
            topic: None,
        };
        task.apply_memory_merge(&ctx, &m).await.unwrap();

        let updated = vfs.read_content(&a, ContentLevel::Detail).await.unwrap();
        assert!(
            updated.contains("归纳后的主题内容"),
            "目标应原地重写（真实后端）"
        );
        assert!(!vfs.exists(&b).await.unwrap(), "源条目应删除（真实后端）");
        let arch = TianyanUri::new(
            ContextNamespace::Memory,
            vec!["archive".to_string(), "theme-b".to_string()],
        );
        assert_eq!(
            vfs.read_content(&arch, ContentLevel::Detail).await.unwrap(),
            "旧内容 B",
            "源归档副本应保留（真实后端）"
        );
    }

    /// 合并必须走 `MemoryWriter`（ADR-062 §2.2）：正文 / 摘要 / 事实（取代链）/
    /// 属性（importance + topic）/ 向量五件事一次做完；被合并成员的旧结论不再是
    /// 活值，其事实归属收拢到目标条目。
    ///
    /// 判别力：把 `apply_memory_merge` 改回「只 write_content + write_abstract」，
    /// 本用例四条断言全红——正文无事实声明块、目标无事实、`topic` 列仍是 NULL、
    /// 成员旧结论仍是 `active` 活值（下期重整又把这条判成「无主题碎片」）。
    #[tokio::test]
    async fn test_apply_memory_merge_goes_through_memory_writer() {
        let (vfs, db) = real_vfs_with_db().await;
        let ctx = make_context_with_config(vfs.clone(), tianyan::config::TianyanConfig::default())
            .with_db(db.clone());
        let task = new_task();

        let a = TianyanUri::new(
            ContextNamespace::Memory,
            vec![
                "cases".to_string(),
                "failed_tasks".to_string(),
                "theme-a".to_string(),
            ],
        );
        let b = TianyanUri::new(
            ContextNamespace::Memory,
            vec![
                "cases".to_string(),
                "failed_tasks".to_string(),
                "theme-b".to_string(),
            ],
        );
        vfs.write_content(&a, "旧内容 A").await.unwrap();
        vfs.write_abstract(&a, "旧摘要 A").await.unwrap();
        vfs.write_content(&b, "旧内容 B").await.unwrap();
        vfs.write_abstract(&b, "旧摘要 B").await.unwrap();

        // 成员 b 的两条旧结论：一条与合并后的新结论**同主题**（须被取代），
        // 一条是别的主题（归属须迁移到目标，不能悬空在归档路径上）。
        let facts = tianyan::db::FactsRepo::new(db.clone());
        facts
            .put("用户", "definition", "旧结论", 0.5, b.as_str())
            .await
            .unwrap();
        facts
            .put("用户", "岗位", "系统架构", 0.6, b.as_str())
            .await
            .unwrap();

        let m = MemoryPlan {
            action: "merge".to_string(),
            category: "failed_case".to_string(),
            content: "归纳后的主题内容".to_string(),
            importance: 0.9,
            id: Some("theme-a".to_string()),
            merge_from: vec!["theme-b".to_string()],
            facts: vec![PlannedFact {
                subject: "用户".to_string(),
                predicate: "definition".to_string(),
                object: "新结论".to_string(),
            }],
            topic: Some("结论演进".to_string()),
        };
        task.apply_memory_merge(&ctx, &m).await.unwrap();

        // ① 正文带事实声明块 → 走的是写入器（`render_body`），不是裸 write_content
        let body = vfs.read_content(&a, ContentLevel::Detail).await.unwrap();
        assert!(body.contains("## 结构化事实"), "正文缺事实声明块：{body}");
        assert!(body.contains("新结论"), "{body}");

        // ② 目标有活事实；成员的旧结论被取代（不再是对外可用的活值）
        let target_facts = facts.facts_of(a.as_str()).await.unwrap();
        assert!(
            target_facts
                .iter()
                .any(|f| f.object == "新结论" && f.state == tianyan::db::FactState::Active),
            "合并后的新结论必须是目标条目下的活值：{target_facts:?}"
        );
        let old = target_facts
            .iter()
            .find(|f| f.object == "旧结论")
            .unwrap_or_else(|| {
                panic!("被合并掉的旧结论应仍可追溯（superseded 留档）：{target_facts:?}")
            });
        assert_eq!(
            old.state,
            tianyan::db::FactState::Superseded,
            "被合并掉的旧结论不得仍是活值：{old:?}"
        );
        assert!(old.superseded_by.is_some(), "取代链必须指向新行：{old:?}");

        // ③ 成员条目的事实归属已收拢到目标（无悬空在归档路径上的 source_uri）
        assert!(
            facts.facts_of(b.as_str()).await.unwrap().is_empty(),
            "成员的事实应改指向目标条目"
        );
        assert!(
            target_facts
                .iter()
                .any(|f| f.object == "系统架构" && f.state == tianyan::db::FactState::Active),
            "成员其它主题的事实应随合并归到目标：{target_facts:?}"
        );
        assert_eq!(
            facts.violating_topics().await.unwrap(),
            0,
            "合并后同主题不得有两个活值（I1）"
        );

        // ④ 属性落库：topic 与 importance 进结构化列（不是只写进 L0 文本）
        let (topic, importance) = entry_attributes(&db, &a).await;
        assert_eq!(
            topic.as_deref(),
            Some("结论演进"),
            "topic 必须落 vfs_entries"
        );
        assert!(
            (importance - 0.9).abs() < 1e-6,
            "importance 必须落 vfs_entries，实际 {importance}"
        );
    }

    #[test]
    fn test_parse_plan_valid() {
        let text = r#"{"memories":[{"action":"add","category":"fact","content":"用户喜欢 Rust","importance":0.8}],"skills":[{"action":"add","id":"rust-lint","name":"Rust 检查","description":"运行 clippy","content":"步骤 1","applicable_scenarios":["Rust 项目"]}],"rules":[{"action":"add","abstract":"先测试再提交","content":"细节"}],"deletions":[{"kind":"skill","id":"old-skill","reason":"被取代"}],"summary":"本周收敛"}"#;
        let plan = parse_plan(text).unwrap();
        assert_eq!(plan.memories.len(), 1);
        assert_eq!(plan.memories[0].category, "fact");
        assert_eq!(plan.skills.len(), 1);
        assert_eq!(plan.skills[0].id, "rust-lint");
        assert_eq!(plan.rules.len(), 1);
        assert_eq!(plan.rules[0].abstract_text, "先测试再提交");
        assert_eq!(plan.deletions.len(), 1);
        assert_eq!(plan.deletions[0].kind, "skill");
        assert_eq!(plan.summary, "本周收敛");
    }

    #[test]
    fn test_parse_plan_invalid() {
        assert!(parse_plan("不是 JSON").is_err());
        assert!(parse_plan("").is_err());
    }
    #[test]
    fn test_parse_plan_merge_memory() {
        let text = r#"{"memories":[{"action":"merge","id":"theme-1","category":"failed_case","content":"归纳内容","importance":0.8,"merge_from":["a","b"]}],"summary":"巩固"}"#;
        let plan = parse_plan(text).unwrap();
        assert_eq!(plan.memories[0].action, "merge");
        assert_eq!(plan.memories[0].id.as_deref(), Some("theme-1"));
        assert_eq!(
            plan.memories[0].merge_from,
            vec!["a".to_string(), "b".to_string()]
        );
    }

    /// 技能 abstract = 一句话（场景 + 用途）+ 来源标记；**不得**拼「适用场景」列表。
    ///
    /// 判别力：把 abstract 构造退回旧的
    /// `"{description} | 适用场景: {scenarios} | 来源: evolution"` 后本用例变红。
    /// 现网代价：60 条技能因此均值 208 字、合计 12.5K 字符 ≈ 6.6K tokens，**全部
    /// 常驻 system 前缀（每轮都付）**，而其中被用过的只有 28 条。
    #[tokio::test]
    async fn test_apply_skill_abstract_is_one_line() {
        let vfs = Arc::new(MockVfs::new());
        let ctx = make_context(vfs.clone());
        let task = EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        );
        let s = SkillPlan {
            action: "add".to_string(),
            id: "one-line-skill".to_string(),
            name: "一行摘要技能".to_string(),
            description: "排查 bug / 改动没生效：先造红得起来的反馈回路再谈假设".to_string(),
            content: "## 步骤\n\n1. 先造反馈回路".to_string(),
            applicable_scenarios: vec!["调试".to_string(), "间歇故障".to_string()],
        };
        task.apply_skill(&ctx, &s).await.unwrap();

        let uri = TianyanUri::new(ContextNamespace::Skill, vec!["one-line-skill".to_string()]);
        let abstract_text = ctx.vfs.read_abstract(&uri).await.unwrap();
        assert!(
            !abstract_text.contains("| 适用场景:"),
            "abstract 不得拼场景列表（清单全量常驻前缀，每轮付费）: {abstract_text}"
        );
        assert!(
            abstract_text.contains("来源: evolution"),
            "来源标记保留: {abstract_text}"
        );
        assert!(
            abstract_text.starts_with("排查 bug"),
            "abstract 以 description 打头: {abstract_text}"
        );
        // 场景不能丢——它要留在 L2 正文（按需加载那侧才付成本）
        let detail = ctx
            .vfs
            .read_content(&uri, ContentLevel::Detail)
            .await
            .unwrap();
        assert!(detail.contains("## 适用场景"), "场景段应留在正文: {detail}");
        assert!(detail.contains("间歇故障"), "{detail}");
    }

    #[test]
    fn test_parse_category() {
        assert_eq!(
            parse_category("preference").unwrap(),
            MemoryCategory::Preference
        );
        assert_eq!(parse_category("FACT").unwrap(), MemoryCategory::Fact);
        assert!(parse_category("unknown")
            .unwrap_err()
            .to_string()
            .contains("未知"));
    }

    #[tokio::test]
    async fn test_apply_memory_writes_entry() {
        let vfs = Arc::new(MockVfs::new());
        let ctx = make_context(vfs.clone());
        let task = EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        );
        let m = MemoryPlan {
            action: "add".to_string(),
            category: "fact".to_string(),
            content: "用户使用 Windows 与 PowerShell".to_string(),
            importance: 0.8,
            id: Some("evo-test-fact".to_string()),
            merge_from: Vec::new(),
            facts: Vec::new(),
            topic: None,
        };
        task.apply_memory(&ctx, &m, 0).await.unwrap();
        let uri = MemoryCategory::Fact.default_uri("evo-test-fact");
        let content = ctx
            .vfs
            .read_content(&uri, ContentLevel::Detail)
            .await
            .unwrap();
        assert!(content.contains("用户使用 Windows 与 PowerShell"));
        let abstract_text = ctx.vfs.read_abstract(&uri).await.unwrap();
        assert!(abstract_text.contains("来源: evolution"));
    }

    #[tokio::test]
    async fn test_apply_deletion_soft_delete() {
        let vfs = Arc::new(MockVfs::new());
        let ctx = make_context(vfs.clone());
        let task = EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        );
        // 建技能 skill/rust-lint——**文件形态**（与生产一致：技能/规则/记忆
        // 条目在 VFS 中均为文件；旧测试用目录形态掩盖了 find_entry 缺陷）
        let skill_root = TianyanUri::new(ContextNamespace::Skill, vec![]);
        let uri = TianyanUri::new(ContextNamespace::Skill, vec!["rust-lint".to_string()]);
        vfs.create_directory(&skill_root).await.unwrap();
        vfs.add_entry(&skill_root, &uri);
        vfs.write_content(&uri, "content").await.unwrap();
        vfs.write_abstract(&uri, "abstract").await.unwrap();
        // 删除
        let d = DeletionPlan {
            kind: "skill".to_string(),
            id: "rust-lint".to_string(),
            reason: "被取代".to_string(),
        };
        task.apply_deletion(&ctx, &d).await.unwrap();
        // 原条目删除
        assert!(!ctx.vfs.exists(&uri).await.unwrap());
        // 归档副本存在
        let archive = TianyanUri::new(
            ContextNamespace::Skill,
            vec!["_archive".to_string(), "rust-lint".to_string()],
        );
        assert!(ctx.vfs.exists(&archive).await.unwrap());
    }
    #[tokio::test]
    async fn test_apply_deletion_memory_nested_file() {
        // 记忆条目为深层文件（cases/failed_tasks/{id}）——删除通道必须命中
        // 文件条目并归档到 memory/archive（回归：find_entry 仅匹配目录时必红）
        let vfs = Arc::new(MockVfs::new());
        let ctx = make_context(vfs.clone());
        let task = EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        );
        let mem_root = TianyanUri::new(ContextNamespace::Memory, vec![]);
        let cases = mem_root.append("cases");
        let failed = cases.append("failed_tasks");
        vfs.create_directory(&mem_root).await.unwrap();
        vfs.add_directory(&mem_root, &cases);
        vfs.add_directory(&cases, &failed);
        let entry = failed.append("old-case");
        vfs.add_entry(&failed, &entry);
        vfs.write_content(&entry, "旧案例内容").await.unwrap();
        vfs.write_abstract(&entry, "旧摘要").await.unwrap();

        let d = DeletionPlan {
            kind: "memory".to_string(),
            id: "old-case".to_string(),
            reason: "已过时".to_string(),
        };
        task.apply_deletion(&ctx, &d).await.unwrap();

        assert!(!ctx.vfs.exists(&entry).await.unwrap(), "原条目应删除");
        let archive = mem_root.append("archive").append("old-case");
        let archived = ctx
            .vfs
            .read_content(&archive, ContentLevel::Detail)
            .await
            .unwrap();
        assert_eq!(archived, "旧案例内容", "归档副本应保留内容");
    }
    #[tokio::test]
    async fn test_apply_memory_merge_updates_target_and_archives_sources() {
        let vfs = Arc::new(MockVfs::new());
        let ctx = make_context(vfs.clone());
        let task = EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        );
        // 两条同主题旧记忆（cases/failed_tasks 下）
        let mem_root = TianyanUri::new(ContextNamespace::Memory, vec![]);
        let cases = mem_root.append("cases");
        let failed = cases.append("failed_tasks");
        vfs.create_directory(&mem_root).await.unwrap();
        vfs.add_directory(&mem_root, &cases);
        vfs.add_directory(&cases, &failed);
        let a = failed.append("theme-a");
        let b = failed.append("theme-b");
        vfs.add_entry(&failed, &a);
        vfs.add_entry(&failed, &b);
        vfs.write_content(&a, "旧内容 A").await.unwrap();
        vfs.write_abstract(&a, "旧摘要 A").await.unwrap();
        vfs.write_content(&b, "旧内容 B").await.unwrap();
        vfs.write_abstract(&b, "旧摘要 B").await.unwrap();

        let m = MemoryPlan {
            action: "merge".to_string(),
            category: "failed_case".to_string(),
            content: "归纳后的主题内容".to_string(),
            importance: 0.9,
            id: Some("theme-a".to_string()),
            merge_from: vec!["theme-b".to_string()],
            facts: Vec::new(),
            topic: None,
        };
        task.apply_memory_merge(&ctx, &m).await.unwrap();

        // 目标条目原地重写（不新建）
        let updated = ctx
            .vfs
            .read_content(&a, ContentLevel::Detail)
            .await
            .unwrap();
        assert!(
            updated.contains("归纳后的主题内容"),
            "目标条目应更新: {updated}"
        );
        // 被合并条目已归档 + 原条目删除
        assert!(!ctx.vfs.exists(&b).await.unwrap(), "被合并条目应移除");
        let archive = mem_root.append("archive").append("theme-b");
        let archived = ctx
            .vfs
            .read_content(&archive, ContentLevel::Detail)
            .await
            .unwrap();
        assert_eq!(archived, "旧内容 B", "归档副本应保留原内容");
    }

    #[tokio::test]
    async fn test_apply_memory_merge_missing_target_falls_back_to_add() {
        let vfs = Arc::new(MockVfs::new());
        let ctx = make_context(vfs.clone());
        let task = EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        );
        let m = MemoryPlan {
            action: "merge".to_string(),
            category: "fact".to_string(),
            content: "新建的归纳内容".to_string(),
            importance: 0.7,
            id: Some("brand-new".to_string()),
            merge_from: Vec::new(),
            facts: Vec::new(),
            topic: None,
        };
        task.apply_memory_merge(&ctx, &m).await.unwrap();

        // 目标不存在 → 按类别默认路径新建（内容不丢）
        let uri = MemoryCategory::Fact.default_uri("brand-new");
        let content = ctx
            .vfs
            .read_content(&uri, ContentLevel::Detail)
            .await
            .unwrap();
        assert!(content.contains("新建的归纳内容"));
    }

    #[tokio::test]
    async fn test_merge_skipped_when_consolidation_disabled() {
        let vfs = Arc::new(MockVfs::new());
        let mut config = tianyan::config::TianyanConfig::default();
        config.memory.auto_consolidation = false;
        let ctx = make_context_with_config(vfs.clone(), config);
        let task = EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        );
        // 目标条目存在
        let mem_root = TianyanUri::new(ContextNamespace::Memory, vec![]);
        let cases = mem_root.append("cases");
        let failed = cases.append("failed_tasks");
        vfs.create_directory(&mem_root).await.unwrap();
        vfs.add_directory(&mem_root, &cases);
        vfs.add_directory(&cases, &failed);
        let a = failed.append("theme-a");
        vfs.add_entry(&failed, &a);
        vfs.write_content(&a, "旧内容 A").await.unwrap();
        vfs.write_abstract(&a, "旧摘要 A").await.unwrap();

        let plan = EvolutionPlan {
            memories: vec![MemoryPlan {
                action: "merge".to_string(),
                category: "failed_case".to_string(),
                content: "不应被写入".to_string(),
                importance: 0.9,
                id: Some("theme-a".to_string()),
                merge_from: Vec::new(),
                facts: Vec::new(),
                topic: None,
            }],
            skills: Vec::new(),
            rules: Vec::new(),
            roles: Vec::new(),
            deletions: Vec::new(),
            predicate_merges: Vec::new(),
            relation_proposals: Vec::new(),
            summary: "test".to_string(),
        };
        let outcome = task.apply_plan(&ctx, &plan, &[]).await.unwrap();
        assert_eq!(
            outcome.applied, 0,
            "auto_consolidation=false 时 merge 不应被应用"
        );
        let content = ctx
            .vfs
            .read_content(&a, ContentLevel::Detail)
            .await
            .unwrap();
        assert!(
            content.contains("旧内容 A"),
            "目标条目不应被改动: {content}"
        );
    }

    #[tokio::test]
    async fn test_memory_inventory_recursive_and_excludes_operational() {
        let vfs = Arc::new(MockVfs::new());
        let ctx = make_context(vfs.clone());
        let mem_root = TianyanUri::new(ContextNamespace::Memory, vec![]);
        let cases = mem_root.append("cases");
        let failed = cases.append("failed_tasks");
        let events = mem_root.append("events");
        let reports = events.append("evolution_reports");
        vfs.create_directory(&mem_root).await.unwrap();
        vfs.add_directory(&mem_root, &cases);
        vfs.add_directory(&cases, &failed);
        vfs.add_directory(&mem_root, &events);
        vfs.add_directory(&events, &reports);
        let leaf = failed.append("deep-case");
        vfs.add_entry(&failed, &leaf);
        vfs.write_abstract(&leaf, "深层案例摘要首行").await.unwrap();
        let report = reports.append("r.md");
        vfs.add_entry(&reports, &report);
        vfs.write_abstract(&report, "报告摘要").await.unwrap();

        let mut out = String::new();
        let mut count = 0usize;
        collect_memory_inventory(&ctx, &mem_root, &mut out, &mut count, 200, 0).await;

        assert!(
            out.contains("memory/cases/failed_tasks/deep-case"),
            "递归应含深层叶子: {out}"
        );
        assert!(out.contains("深层案例摘要首行"));
        assert!(!out.contains("evolution_reports"), "运维子域应跳过: {out}");
        assert_eq!(count, 1);
    }
    /// 技能/规则的**子目录**条目也必须进清单。
    ///
    /// 判别力：把 `collect_inventory_ns` 里遇到目录的 `Box::pin(...)` 改回 `continue`
    /// （旧行为），本用例红——子目录里的条目一条都进不来。生产库实测 skill 402 条叶子
    /// 只有 73 条在顶层，正是这个缺陷让 82% 的技能对综述员不存在。
    #[tokio::test]
    async fn test_inventory_ns_recurses_into_subdirs() {
        let vfs = Arc::new(MockVfs::new());
        let ctx = make_context(vfs.clone());
        let skill_root = TianyanUri::new(ContextNamespace::Skill, vec![]);
        let pkg = skill_root.append("godot-export");
        vfs.create_directory(&skill_root).await.unwrap();
        vfs.add_directory(&skill_root, &pkg);
        let leaf = pkg.append("SKILL.md");
        vfs.add_entry(&pkg, &leaf);
        vfs.write_abstract(&leaf, "技能包入口摘要").await.unwrap();

        // 归档子树必须跳过：它不是活跃知识，递归进去只会挤占预算
        let archived = skill_root.append("_archive");
        vfs.add_directory(&skill_root, &archived);
        let retired = archived.append("retired.md");
        vfs.add_entry(&archived, &retired);
        vfs.write_abstract(&retired, "已归档条目").await.unwrap();

        let mut out = String::new();
        let mut count = 0usize;
        collect_inventory_ns(&ctx, "skill", &skill_root, &mut out, &mut count, 200, 0).await;

        assert!(
            out.contains("skill/godot-export/SKILL.md"),
            "子目录条目必须在清单里: {out}"
        );
        assert!(out.contains("技能包入口摘要"), "{out}");
        assert!(!out.contains("retired"), "归档子树应跳过: {out}");
        assert_eq!(count, 1, "只应计数活跃叶子: {out}");
    }

    /// 清单按游标轮转：不同 cursor 展开不同区域，其余区域只报条目数。
    ///
    /// 判别力：把 `collect_inventory` 的 `focus` 写死为 0（不分区），第二条断言红——
    /// 那样 skill 明细永远不会出现在「memory 期」，而生产库里 skill/learned 才是大头。
    #[tokio::test]
    async fn test_inventory_focus_rotates_with_cursor() {
        let vfs = Arc::new(MockVfs::new());
        let ctx = make_context(vfs.clone());
        let skill_root = TianyanUri::new(ContextNamespace::Skill, vec![]);
        vfs.create_directory(&skill_root).await.unwrap();
        let leaf = skill_root.append("demo-skill");
        vfs.add_entry(&skill_root, &leaf);
        vfs.write_abstract(&leaf, "技能摘要首行").await.unwrap();

        let task = new_task();
        // cursor = 1 → skill 区域（memory 是 0）
        let focused = task.collect_inventory(&ctx, 1).await.unwrap();
        assert!(
            focused.contains("skill/demo-skill"),
            "cursor=1 应展开 skill 区域: {focused}"
        );
        assert!(
            focused.contains("本期未展开的区域"),
            "其余区域必须报数（否则模型不知道还有别的区域）: {focused}"
        );

        // cursor = 4 取模回 0 → 回到 memory 区域，不再展开 skill 明细
        let rotated = task.collect_inventory(&ctx, 4).await.unwrap();
        assert!(
            !rotated.contains("技能摘要首行"),
            "cursor 取模应回到 memory 区域: {rotated}"
        );
    }
    /// 材料构成小节：材料不落盘，这一节是核对「本期展开哪个区域 / 各段规模」的唯一入口。
    ///
    /// 判别力：把 `render_material_section` 换成返回空串（或漏掉 focus 参数），
    /// 本用例红——那正是「改完采集逻辑、报告里看不出形态变化」的原始症状。
    #[test]
    fn test_material_section_reports_focus_and_counts() {
        let s = EvolutionTask::render_material_section(
            "memory/a: x\nmemory/b: y\n",
            1, // skill 区域
            2,
            "- apply_patch: 12 次 / 失败 8（66.7%）　← 失败率偏高，须处置\n",
            "digest-12345",
            "input-1234567890",
        );
        assert!(s.contains("## 材料构成"), "{s}");
        assert!(s.contains("`skill`"), "须报本期展开的区域: {s}");
        assert!(s.contains("候选合并组原文：2 组"), "{s}");
        assert!(s.contains("须处置」1 个"), "须统计超标工具数: {s}");
        assert!(s.contains("材料总长：16 字符"), "须报总长度: {s}");
    }

    /// 工具失败率偏高时材料必须标出来——否则「工具层」永远在演化循环的视野之外：
    /// 描述写在代码里、改不改由人决定，模型误用只沉进日志。
    ///
    /// 判别力：把 `collect_tool_health` 改成返回占位串，或去掉「须处置」的判定分支，
    /// 本用例红（标记缺失）。
    #[tokio::test]
    async fn test_tool_health_flags_high_failure_rate() {
        let db = tianyan::db::Database::open_in_memory().unwrap();
        db.init_schemas().await.unwrap();
        let repo = tianyan::db::execution::ExecutionRepo::new(db.clone());
        let now = chrono::Utc::now().timestamp();

        // 健康工具：12 次只失败 1 次（8.3%）
        for i in 0..12 {
            repo.record(
                "s",
                "read_file",
                "file_operation",
                "读文件",
                i != 0,
                5,
                "[]",
                "[]",
                "ok",
                now,
            )
            .await
            .unwrap();
        }
        // 病态工具：12 次失败 8 次（66.7%，且调用量过门限）
        for i in 0..12 {
            repo.record(
                "s",
                "apply_patch",
                "code_operation",
                "打补丁",
                i < 4,
                5,
                "[]",
                "[]",
                "err",
                now,
            )
            .await
            .unwrap();
        }

        let ctx = make_context(Arc::new(MockVfs::new())).with_db(db);
        let task = new_task();
        let text = task.collect_tool_health(&ctx).await;

        assert!(text.contains("read_file"), "健康工具也应在表里: {text}");
        assert!(text.contains("apply_patch"), "{text}");
        assert!(
            text.contains("失败率偏高"),
            "失败率 66.7% 必须标「须处置」: {text}"
        );
        let healthy = text
            .lines()
            .find(|l| l.contains("read_file"))
            .unwrap_or_default();
        assert!(
            !healthy.contains("须处置"),
            "低失败率工具不该被标记（误报会让规则库膨胀）: {healthy}"
        );
    }

    #[test]
    fn test_build_review_input_consolidation_toggle() {
        let task = EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        );
        let on = task.build_review_input(
            &None,
            "memory/x: y",
            true,
            "（示例增量）",
            "（技能统计）",
            "（无工具数据）",
            "",
            "（回看）",
            "（无候选）",
        );
        assert!(on.contains("merge_from"), "启用巩固时输出格式含 merge 示例");
        assert!(on.contains("记忆治理（巩固）"));
        assert!(on.contains("过程记录"), "写前原则含过程记录约束");
        assert!(on.contains("（示例增量）"), "输入包含近期会话增量材料");
        let off = task.build_review_input(
            &None,
            "memory/x: y",
            false,
            "（示例增量）",
            "（技能统计）",
            "（无工具数据）",
            "",
            "（回看）",
            "（无候选）",
        );
        assert!(!off.contains("merge_from"), "关闭巩固时不含 merge 指导");
        assert!(!off.contains("记忆治理（巩固）"));
        assert!(off.contains("（示例增量）"), "增量材料与巩固开关无关");
    }

    #[tokio::test]
    async fn test_full_flow_with_fake_executor() {
        let vfs = Arc::new(MockVfs::new());
        let ctx = make_context(vfs.clone());
        let executor = FakeExecutor {
            response: r#"{"memories":[{"action":"add","category":"fact","content":"测试事实","importance":0.9}],"summary":"测试运行"}"#
                .to_string(),
        };
        let task = EvolutionTask::new(Arc::new(executor), 10);
        let applied = task.run_evolution(&ctx).await.unwrap();
        assert_eq!(applied, 1);
        // 演化报告目录已创建（MockVfs 文件不入 list，用 exists 验证）
        let report_root = TianyanUri::new(
            ContextNamespace::Memory,
            vec!["events".to_string(), "evolution_reports".to_string()],
        );
        assert!(ctx.vfs.exists(&report_root).await.unwrap());
        // 水位线已写
        let state = ctx.task_state.read("evolution").await.unwrap().unwrap();
        assert!(state.contains("应用变更: 1"));
    }

    #[tokio::test]
    async fn test_unparseable_review_degrades_to_empty_plan_not_failure() {
        // 回归（真实事故 2026-08-31）：综述智能体以散文回复（无可解析 JSON），
        // 旧实现整个任务失败 → 演化报告/水位线全不落盘。
        // 降级契约：空计划 + 报告照常写 + 任务成功（applied=0）+ 摘要可回溯原文。
        let vfs = Arc::new(MockVfs::new());
        let ctx = make_context(vfs.clone());
        let executor = FakeExecutor {
            response: "本周期经审查无需新增记忆或规则，现有注册表已覆盖。".to_string(),
        };
        let task = EvolutionTask::new(Arc::new(executor), 10);
        let applied = task.run_evolution(&ctx).await.unwrap();
        assert_eq!(applied, 0, "降级空计划应 0 变更且任务不失败");
        // 演化报告仍落盘
        let report_root = TianyanUri::new(
            ContextNamespace::Memory,
            vec!["events".to_string(), "evolution_reports".to_string()],
        );
        assert!(ctx.vfs.exists(&report_root).await.unwrap());
        // 水位线写入且摘要回溯了综述原文
        let state = ctx.task_state.read("evolution").await.unwrap().unwrap();
        assert!(state.contains("应用变更: 0"));
        assert!(state.contains("无需新增记忆或规则"));
    }

    #[test]
    fn test_first_line_truncated() {
        assert_eq!(
            first_line_truncated("\n  \n本周期无变更。\n尾行"),
            "本周期无变更。"
        );
        let long = "字".repeat(200);
        assert_eq!(first_line_truncated(&long).chars().count(), 121);
        assert!(first_line_truncated(&long).ends_with('…'));
        assert_eq!(first_line_truncated(""), "");
    }

    #[test]
    fn test_build_review_input_structure_clean() {
        // 回归（2026-09 编辑事故）：文本曾出现编号乱序（4,2,3,4）、重复指令、
        // 错位 JSON 片段与内联垃圾行（`consolidation_principle = ...`）。
        let task = EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        );
        let input = task.build_review_input(
            &None,
            "memory/x: y",
            true,
            "（近况材料）",
            "（技能统计）",
            "（无工具数据）",
            "",
            "（回看）",
            "（无候选）",
        );
        assert!(
            !input.contains("consolidation_principle ="),
            "不得含内联垃圾行"
        );
        assert!(
            input.contains("1. 阅读【近期会话增量】"),
            "任务编号从 1 开始且引用增量材料"
        );
        assert!(input.contains("4. 产出演化计划"), "任务编号连续到 4");
        assert!(
            input.contains("【近期会话增量】\n（近况材料）"),
            "增量材料独立成节"
        );
        assert_eq!(input.matches("【本次任务】").count(), 1, "任务节不重复");
        assert_eq!(
            input.matches("\"memories\"").count(),
            1,
            "memories 示例不重复"
        );
    }

    /// 材料里必须有【上期变更回看】段（闭环第 ⑤ 环）。
    ///
    /// 判别力：把 `build_review_input` 里这一段删掉，本用例红——没有它，每期都在
    /// 对着库的当前快照重猜，上期判断对不对永远没有反馈。
    #[tokio::test]
    async fn test_review_section_present_in_input() {
        let task = new_task();
        let input = task.build_review_input(
            &None,
            "inventory",
            true,
            "digest",
            "usage",
            "（无工具数据）",
            "",
            "共 2 条（零命中 1 条 / 无活跃事实 0 条）",
            "（无候选）",
        );
        assert!(input.contains("【上期变更回看】"), "缺少回看段标题");
        assert!(input.contains("零命中 1 条"), "回看内容必须进材料");
        // 提示词要求模型处理这一节，而不是当作背景材料读过就算
        assert!(
            input.contains("必须处理【上期变更回看】"),
            "提示词必须要求对回看结果采取动作"
        );
    }

    /// 构造增量材料测试消息（RecallMessage）。
    fn recall_msg(session_id: &str, seq: i64, role: &str, text: &str, ts: i64) -> RecallMessage {
        RecallMessage {
            session_id: session_id.to_string(),
            seq,
            message_id: format!("{session_id}-{seq}"),
            role: role.to_string(),
            text: text.to_string(),
            tool_text: String::new(),
            ts,
        }
    }

    #[test]
    fn test_digest_since_parses_watermark_and_falls_back() {
        let ts = "2026-09-20T00:00:00+00:00";
        let (ms, label) = digest_since(&Some(ts.to_string()));
        let expect = chrono::DateTime::parse_from_rfc3339(ts)
            .unwrap()
            .timestamp_millis();
        assert_eq!(ms, expect, "可解析水位线应精确转为 epoch 毫秒");
        assert!(label.contains(ts));
        // 不可解析 → 回退窗口
        let (ms_bad, label_bad) = digest_since(&Some("不是时间".to_string()));
        assert!(ms_bad > 0);
        assert!(label_bad.contains("72 小时"));
        // 缺失（首次运行）→ 同样回退
        let (ms_none, label_none) = digest_since(&None);
        assert!(ms_none > 0);
        assert!(label_none.contains("72 小时"));
    }

    #[test]
    fn test_watermark_summary_line_skips_heading() {
        // 回归：水位线首行是 `# 演化周期摘要`，旧实现 `lines().next()` 让演化报告的
        // 「上次周期」永远打印标题行。
        let wm = "# 演化周期摘要\n- 时间: 2026-12-01T00:00:00+00:00\n- 应用变更: 3\n- 综述摘要: 本期新增两条记忆\n";
        assert_eq!(
            EvolutionTask::watermark_summary_line(wm),
            "本期新增两条记忆"
        );
        // 多行综述摘要：整段取到下一个 `- 键:` 为止，单行化
        let wm_multi = "# 演化周期摘要\n- 时间: T\n- 综述摘要: 第一句。\n第二句。\n- 应用变更: 1\n";
        assert_eq!(
            EvolutionTask::watermark_summary_line(wm_multi),
            "第一句。 第二句。"
        );
        // 无 `- 综述摘要:` 键（旧格式）：退化为首个非空、非标题、非时间戳行
        let wm_old = "# 演化周期摘要\n- 时间: T\n- 应用变更: 2\n";
        assert_eq!(
            EvolutionTask::watermark_summary_line(wm_old),
            "- 应用变更: 2"
        );
        // 空文本 / 只有标题：空串，不 panic
        assert_eq!(EvolutionTask::watermark_summary_line(""), "");
        assert_eq!(
            EvolutionTask::watermark_summary_line("# 演化周期摘要\n"),
            ""
        );
    }

    #[test]
    fn test_render_recent_digest_groups_limits_and_truncates() {
        // 两个会话；s2 较新（先出现）。s1 有 7 条（应只展示最近 6 条 = seq 2..7）。
        let long = "长".repeat(400);
        let msgs = vec![
            recall_msg("s2", 1, "user", "s2-内容", 20_000),
            recall_msg("s1", 7, "user", &long, 19_000),
            recall_msg("s1", 6, "user", "s1-6", 18_000),
            recall_msg("s1", 5, "user", "s1-5", 17_000),
            recall_msg("s1", 4, "user", "s1-4", 16_000),
            recall_msg("s1", 3, "user", "s1-3", 15_000),
            recall_msg("s1", 2, "user", "s1-2", 14_000),
            recall_msg("s1", 1, "user", "s1-1", 13_000),
        ];
        let out = render_recent_digest(&msgs, "自 T 以来");
        assert!(out.contains("2 个会话有 8 条新消息"));
        let s2_pos = out.find("会话 s2").unwrap();
        let s1_pos = out.find("会话 s1").unwrap();
        assert!(s2_pos < s1_pos, "最近活跃会话应排前");
        assert!(!out.contains("s1-1"), "超出单会话限量的最旧消息应省略");
        assert!(out.contains("[user] s1-2"));
        let p2 = out.find("s1-2").unwrap();
        let p7 = out.find("[user] 长").unwrap();
        assert!(p2 < p7, "组内按时间升序展示");
        assert!(
            out.contains(&format!("[user] {}…", "长".repeat(300))),
            "超长用户原话应截断到 300 字 + 省略号"
        );
    }

    /// 压缩点摘要：保留 `[对话摘要]` 前缀、**不带 role 标签**、走更宽预算（1200）；
    /// 用户原话仍照旧 300 字——两类信号用不同预算（提示词按前缀区分一手/二手）。
    #[test]
    fn test_render_recent_digest_summary_wide_budget() {
        // 单行摘要（真实摘要含换行，此处验证截断口径故取单行）
        let summary = format!("[对话摘要] {}", "摘".repeat(2000));
        let msgs = vec![recall_msg("s1", 1, "user", &summary, 20_000)];
        let out = render_recent_digest(&msgs, "自 T 以来");
        let line = out
            .lines()
            .find(|l| l.starts_with("[对话摘要]"))
            .expect("摘要行应以标记开头");
        assert!(
            !line.starts_with("[user]"),
            "摘要不得带 role 标签（前缀即标识）: {line}"
        );
        assert!(
            line.chars().count() > DIGEST_MAX_MSG_CHARS + 1,
            "摘要应走更宽预算（>300 字）: {}",
            line.chars().count()
        );
        assert!(
            line.chars().count() <= DIGEST_MAX_SUMMARY_CHARS + 2,
            "摘要截断到 1200 字以内: {}",
            line.chars().count()
        );

        // 用户原话照旧 300 字
        let plain = vec![recall_msg("s1", 2, "user", &"话".repeat(2000), 21_000)];
        let out2 = render_recent_digest(&plain, "自 T 以来");
        assert!(
            out2.contains(&format!("[user] {}…", "话".repeat(300))),
            "用户原话仍截断到 300 字"
        );
    }

    #[test]
    fn test_render_recent_digest_empty_and_caps() {
        let empty = render_recent_digest(&[], "自 T 以来");
        assert!(empty.contains("无新增会话内容"));
        // 会话数上限：10 个会话只展示 5 个 + 省略提示
        let msgs: Vec<RecallMessage> = (0..10)
            .map(|i| recall_msg(&format!("s{i:02}"), 1, "user", "短内容", 30_000 - i))
            .collect();
        let out = render_recent_digest(&msgs, "自 T 以来");
        assert_eq!(out.matches("── 会话").count(), 5);
        assert!(
            out.contains("超出展示上限省略"),
            "应有展示上限省略提示: {out}"
        );
        // 长度预算：5 个会话 ×（1 条摘要 1.2k + 5 条原话 300）≈ 13.5k > 12k 预算
        // → 预算省略提示（材料构成变更后的真实形态）
        let big: Vec<RecallMessage> = (0..5)
            .flat_map(|i| {
                (0..6).map(move |j| {
                    let text = if j == 0 {
                        format!("[对话摘要] {}", "摘".repeat(1200))
                    } else {
                        "内".repeat(300)
                    };
                    recall_msg(&format!("b{i}"), j, "user", &text, 30_000 - (i * 10 + j))
                })
            })
            .collect();
        let out2 = render_recent_digest(&big, "自 T 以来");
        assert!(
            out2.contains("因长度预算省略"),
            "应有长度预算省略提示: {out2}"
        );
        // 判别力：预算数值被锚住——12k 下应展示 4 个会话（若预算被改回 9k 则为 3，本断言变红）
        assert_eq!(
            out2.matches("── 会话").count(),
            4,
            "12k 预算下应展示 4 个会话（超出者整体省略）: {out2}"
        );
    }

    #[test]
    fn test_format_memory_as_markdown() {
        let memory = MemoryEntry::new("test-1", "这是一个测试记忆", MemoryCategory::Preference)
            .with_importance(0.8)
            .with_tags(vec!["test".to_string(), "preference".to_string()]);

        let md = format_memory_as_markdown(&memory);
        // 契约：detail **只放内容**，元数据全部走结构化列
        assert_eq!(md.trim(), "这是一个测试记忆");
        assert!(!md.contains("重要性"), "元数据不得进正文: {md}");
        assert!(!md.contains("访问次数"), "元数据不得进正文: {md}");
        assert!(!md.contains("# 记忆:"), "不得再有标题头: {md}");
    }

    #[test]
    fn test_format_memory_with_source_message_ids() {
        let memory = MemoryEntry::new("test-2", "内容", MemoryCategory::Fact)
            .with_source_session("session-1")
            .with_source_message_ids(vec!["msg-1".to_string(), "msg-2".to_string()]);

        let md = format_memory_as_markdown(&memory);
        // 溯源字段目前没有读取消费方，故不落正文（真要用时再加结构化列）
        assert_eq!(md.trim(), "内容");
        assert!(!md.contains("session-1"), "溯源信息不得进正文: {md}");
        assert!(!md.contains("msg-1"), "来源消息不得进正文: {md}");
    }

    // ── 技能使用统计材料（ADR-049 期 4c-①）───────────────────────────

    /// 构造一条技能统计（`SkillStats` 全字段公开；纯函数测试不碰数据库）。
    fn skill_stats(id: &str, calls: u64, successes: u64, avg_ms: f64, last: &str) -> SkillStats {
        SkillStats {
            skill_id: id.to_string(),
            total_calls: calls,
            success_calls: successes,
            success_rate: if calls > 0 {
                successes as f64 / calls as f64
            } else {
                0.0
            },
            avg_time_ms: avg_ms,
            last_called_at: last.to_string(),
        }
    }

    /// 材料渲染：表头列名固定 + 「处理异常」= total - success（**不是**失败率）+ 时间截断。
    #[test]
    fn test_skill_usage_section_rendered() {
        let stats = vec![
            skill_stats(
                "code_review",
                12,
                11,
                820.4,
                "2026-10-22T14:03:05.123456+00:00",
            ),
            // 短时间戳（`datetime('now')` 形态的历史行）原样保留
            skill_stats("planning", 3, 3, 15.6, "2026-10-21 09:00:00"),
        ];
        let rendered = render_skill_usage(&stats);
        assert!(
            rendered.contains("| 技能 | 调用 | 处理异常 | 均耗时(ms) | 最后调用 |"),
            "表头列名固定: {rendered}"
        );
        assert!(
            rendered.contains("| code_review | 12 | 1 | 820 | 2026-10-22 14:03 |"),
            "行内容：调用 12 / 处理异常 1 / 均耗时取整 / 时间截到分: {rendered}"
        );
        assert!(
            rendered.contains("| planning | 3 | 0 | 16 | 2026-10-21 09:00 |"),
            "零异常 + 短时间戳原样: {rendered}"
        );
        assert!(
            !rendered.contains("失败率"),
            "口径措辞必须是「处理异常」（success 只表示 handler 未抛异常）: {rendered}"
        );

        // 纯函数组装：节标题 + 窗口天数（常量拼出，不是写死的 30）+ 交叉比对纪律
        let task = EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        );
        let input = task.build_review_input(
            &None,
            "skill/x: y",
            true,
            "（增量）",
            &rendered,
            "（无工具数据）",
            "",
            "（回看）",
            "（无候选）",
        );
        assert!(
            input.contains("【技能使用统计】（近 30 天，按调用次数降序"),
            "节标题含窗口天数（常量 {SKILL_USAGE_WINDOW_DAYS}）: {input}"
        );
        assert!(
            input.contains("未出现在本表的技能 = 该期间零调用"),
            "零调用需靠「与清单交叉」发现: {input}"
        );
        assert!(
            input.contains("| code_review | 12 | 1 | 820 | 2026-10-22 14:03 |"),
            "统计表进材料: {input}"
        );
        // 阅读顺序：清单 → 统计 → 材料构成说明（对照关系相邻）
        let inv_pos = input.find("【当前注册表清单】").unwrap();
        let usage_pos = input.find("【技能使用统计】").unwrap();
        let comp_pos = input.find("【本期材料构成】").unwrap();
        assert!(
            inv_pos < usage_pos && usage_pos < comp_pos,
            "统计节应紧跟清单、位于材料构成说明之前"
        );
    }

    /// 空统计：给占位说明，**不输出空表格**（空表会被智能体误读成「统计坏了」）。
    #[test]
    fn test_skill_usage_empty_placeholder() {
        let rendered = render_skill_usage(&[]);
        assert!(
            rendered.contains("无技能调用记录"),
            "空统计应有占位说明: {rendered}"
        );
        assert!(
            !rendered.contains("|---|"),
            "空统计不得输出空表格: {rendered}"
        );

        let task = EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        );
        let input = task.build_review_input(
            &None,
            "skill/x: y",
            true,
            "（增量）",
            &rendered,
            "（无工具数据）",
            "",
            "（回看）",
            "（无候选）",
        );
        assert!(
            input.contains("【技能使用统计】") && input.contains("无技能调用记录"),
            "占位说明随节进入材料: {input}"
        );
        assert!(!input.contains("|---|"), "材料中不得出现空表格: {input}");
    }

    /// 提示词纪律：技能改进/删除必须引用统计证据（防未来重构顺手删掉这一条）。
    #[test]
    fn test_prompt_requires_skill_usage_evidence() {
        let task = EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        );
        let input = task.build_review_input(
            &None,
            "skill/x: y",
            true,
            "（增量）",
            "（统计）",
            "（无工具数据）",
            "",
            "（回看）",
            "（无候选）",
        );
        assert!(
            input.contains("**技能改进 / 删除必须参照上面的【技能使用统计】**"),
            "写前原则必须要求技能改动引用统计证据: {input}"
        );
        assert!(
            input.contains("清单里有、统计表中零调用"),
            "零调用技能的处理路径须写明: {input}"
        );
        assert!(
            input.contains("不要凭感觉删技能"),
            "删除纪律须显式否定「凭感觉」: {input}"
        );
    }

    fn memory_plan(id: Option<&str>, content: &str) -> MemoryPlan {
        MemoryPlan {
            action: "add".to_string(),
            category: "preference".to_string(),
            content: content.to_string(),
            importance: 0.8,
            id: id.map(str::to_string),
            merge_from: Vec::new(),
            facts: Vec::new(),
            topic: None,
        }
    }

    fn rule_plan(id: Option<&str>, content: &str) -> RulePlan {
        RulePlan {
            action: "add".to_string(),
            abstract_text: "摘要".to_string(),
            content: content.to_string(),
            id: id.map(str::to_string),
        }
    }

    fn new_task() -> EvolutionTask {
        EvolutionTask::new(
            Arc::new(FakeExecutor {
                response: "{}".to_string(),
            }),
            10,
        )
    }
    /// 候选合并组的成员正文必须被预读进材料。
    ///
    /// 综述员此前只看得到 L0 摘要首行：两条讲同一件事的记忆摘要往往长得很像却不该
    /// 合并（一条讲结论、一条讲反例），只看摘要判别不了，于是「合并」退化成「把几条
    /// 正文拼起来」——条数降了、信息没少、冗余还在。
    ///
    /// 判别力：把 `collect_merge_sources` 改成直接返回占位串，本用例红（材料里读不到
    /// 成员正文）。
    #[tokio::test]
    async fn test_collect_merge_sources_reads_member_bodies() {
        let vfs = Arc::new(MockVfs::new());
        let a = TianyanUri::new(
            ContextNamespace::Memory,
            vec!["facts".to_string(), "a".to_string()],
        );
        let b = TianyanUri::new(
            ContextNamespace::Memory,
            vec!["facts".to_string(), "b".to_string()],
        );
        vfs.set_content(&a, ContentLevel::Detail, "结论：表格输出更好");
        vfs.set_content(&b, ContentLevel::Detail, "反例：长文本用表格反而难读");

        let ctx = make_context(vfs.clone());
        let task = new_task();
        let plan = tianyan::memory::ReorgPlan {
            topics: vec![tianyan::memory::TopicGroup {
                topic: "表格输出偏好".to_string(),
                members: vec![a.as_str().to_string(), b.as_str().to_string()],
            }],
            ..Default::default()
        };
        let pair = (plan, tianyan::memory::ReorgOutcome::default());
        let text = task.collect_merge_sources(&ctx, Some(&pair)).await;

        assert!(text.contains("表格输出偏好"), "组标题缺失：{text}");
        assert!(
            text.contains("结论：表格输出更好"),
            "成员 A 的正文必须在材料里：{text}"
        );
        assert!(
            text.contains("反例：长文本用表格反而难读"),
            "成员 B 的正文必须在材料里：{text}"
        );
    }

    /// 记忆 add：可用 slug 直接成为 URI 文件名（不再是 `evo-{时间戳}`）。
    #[tokio::test]
    async fn test_apply_memory_uses_semantic_slug() {
        let vfs = Arc::new(MockVfs::new());
        let ctx = make_context(vfs.clone());
        let task = new_task();

        task.apply_memory(&ctx, &memory_plan(Some("user-prefers-tables"), "内容"), 0)
            .await
            .unwrap();

        let expect = MemoryCategory::Preference.default_uri("user-prefers-tables");
        assert!(
            ctx.vfs.exists(&expect).await.unwrap(),
            "有可用 slug 时 URI 必须用该 slug：{expect}"
        );
    }

    /// 记忆 add：纯中文 id 不可用 → 回退时间戳，且**不得**把中文当文件名。
    #[tokio::test]
    async fn test_apply_memory_falls_back_when_id_unusable() {
        let vfs = Arc::new(MockVfs::new());
        let ctx = make_context(vfs.clone());
        let task = new_task();

        task.apply_memory(&ctx, &memory_plan(Some("用户偏好表格"), "内容"), 0)
            .await
            .unwrap();

        let bad = MemoryCategory::Preference.default_uri("用户偏好表格");
        assert!(
            !ctx.vfs.exists(&bad).await.unwrap(),
            "不可用 id 不得原样成为 URI（中文需百分号编码，文件名不可读）"
        );
    }

    /// 记忆 add 撞已有 id：加序号后缀，**不覆盖**既有内容（add 的语义是新增）。
    #[tokio::test]
    async fn test_apply_memory_suffixes_on_conflict() {
        let vfs = Arc::new(MockVfs::new());
        let ctx = make_context(vfs.clone());
        let task = new_task();

        let existing = MemoryCategory::Preference.default_uri("dup-name");
        ctx.vfs.write_content(&existing, "旧内容").await.unwrap();

        task.apply_memory(&ctx, &memory_plan(Some("dup-name"), "新内容"), 0)
            .await
            .unwrap();

        let suffixed = MemoryCategory::Preference.default_uri("dup-name-2");
        assert!(
            ctx.vfs.exists(&suffixed).await.unwrap(),
            "撞 id 应加序号后缀：{suffixed}"
        );
        let kept = ctx
            .vfs
            .read_content(&existing, ContentLevel::Detail)
            .await
            .unwrap();
        assert_eq!(kept, "旧内容", "既有条目不得被 add 覆盖");
    }

    /// 规则 add：可用 slug → `rule-evo-{slug}`；不可用 → 回退时间戳。
    #[tokio::test]
    async fn test_apply_rule_uses_semantic_slug_or_falls_back() {
        let vfs = Arc::new(MockVfs::new());
        let ctx = make_context(vfs.clone());
        let task = new_task();
        let learned = AgentPath::Learned.uri();

        task.apply_rule(
            &ctx,
            &rule_plan(Some("patch-anchoring"), "改补丁前先核对上下文"),
        )
        .await
        .unwrap();
        let expect = learned.append("rule-evo-patch-anchoring");
        assert!(
            ctx.vfs.exists(&expect).await.unwrap(),
            "可用 slug 时规则名应为 rule-evo-<slug>：{expect}"
        );

        // 过短 id（<3）不可用 → 回退时间戳，不得留下 rule-evo-ab
        task.apply_rule(&ctx, &rule_plan(Some("ab"), "另一条"))
            .await
            .unwrap();
        assert!(
            !ctx.vfs
                .exists(&learned.append("rule-evo-ab"))
                .await
                .unwrap(),
            "不可用 id 不得原样成为规则名"
        );
    }

    // ── 删除闸门（跨期确认 + 速率上限）与复活检测 ──────────────────────
    //
    // 背景（2026-11-09 只读诊断）：29 天写入 243 条、删除 236 条（比 0.97），
    // 演化在原地摆动。以下用例锁住四件事：首次提议不执行、下期再提才删、
    // 连续主张到上限强制确认、撤回要清出清单；另加「写回被删条目计复活」。

    fn deletion(kind: &str, id: &str) -> DeletionPlan {
        DeletionPlan {
            kind: kind.to_string(),
            id: id.to_string(),
            reason: "已过时".to_string(),
        }
    }

    /// 首次提议只登记、不执行。
    ///
    /// 判别力：把闸门改回「首次即删」（改造前的行为）→ `confirmed` 立刻非空，本用例红。
    #[test]
    fn test_gate_first_proposal_is_withheld() {
        let gate = gate_deletions(
            &[deletion("memory", "old-rule")],
            &[],
            "2026-11-09T00:00:00Z",
            DELETION_CONFIRM_LIMIT,
            PENDING_MAX_PROPOSALS,
        );
        assert!(gate.confirmed.is_empty(), "首次提议不得直接执行删除");
        assert_eq!(gate.withheld, 1);
        assert_eq!(gate.pending.len(), 1);
        assert_eq!(gate.pending[0].id, "old-rule");
        assert_eq!(gate.pending[0].proposals, 1);
        assert_eq!(gate.pending[0].first_seen, "2026-11-09T00:00:00Z");
    }

    /// 上期已提议、本期再提 → 执行；清单里不再保留。
    #[test]
    fn test_gate_second_proposal_confirms() {
        let prev = vec![PendingDeletion {
            kind: "memory".to_string(),
            id: "old-rule".to_string(),
            reason: "已过时".to_string(),
            first_seen: "2026-11-08T00:00:00Z".to_string(),
            proposals: 1,
        }];
        let gate = gate_deletions(
            &[deletion("memory", "old-rule")],
            &prev,
            "2026-11-09T00:00:00Z",
            DELETION_CONFIRM_LIMIT,
            PENDING_MAX_PROPOSALS,
        );
        assert_eq!(gate.confirmed.len(), 1, "第二次提议应确认删除");
        assert_eq!(gate.confirmed[0].id, "old-rule");
        assert!(gate.pending.is_empty());
        assert_eq!(gate.withheld, 0);
    }

    /// 单期速率上限：超出的转待确认（不丢弃）。
    #[test]
    fn test_gate_rate_limit_defers_excess() {
        let ids: Vec<String> = (0..7).map(|i| format!("item-{i}")).collect();
        let prev: Vec<PendingDeletion> = ids
            .iter()
            .map(|id| PendingDeletion {
                kind: "memory".to_string(),
                id: id.clone(),
                reason: "已过时".to_string(),
                first_seen: "2026-11-08T00:00:00Z".to_string(),
                proposals: 1,
            })
            .collect();
        let plan: Vec<DeletionPlan> = ids.iter().map(|id| deletion("memory", id)).collect();
        let gate = gate_deletions(
            &plan,
            &prev,
            "2026-11-09T00:00:00Z",
            DELETION_CONFIRM_LIMIT,
            PENDING_MAX_PROPOSALS,
        );
        assert_eq!(
            gate.confirmed.len(),
            DELETION_CONFIRM_LIMIT,
            "单期最多执行 {DELETION_CONFIRM_LIMIT} 条"
        );
        assert_eq!(
            gate.pending.len(),
            7 - DELETION_CONFIRM_LIMIT,
            "超出的留在待确认清单（不是丢弃）"
        );
        assert_eq!(gate.withheld, 7 - DELETION_CONFIRM_LIMIT);
    }

    /// 连续主张到上限 → 强制确认（不受速率上限约束），否则永远排不上队。
    #[test]
    fn test_gate_forces_after_max_proposals() {
        let ids: Vec<String> = (0..7).map(|i| format!("item-{i}")).collect();
        let prev: Vec<PendingDeletion> = ids
            .iter()
            .map(|id| PendingDeletion {
                kind: "memory".to_string(),
                id: id.clone(),
                reason: "已过时".to_string(),
                first_seen: "2026-11-07T00:00:00Z".to_string(),
                proposals: PENDING_MAX_PROPOSALS - 1,
            })
            .collect();
        let plan: Vec<DeletionPlan> = ids.iter().map(|id| deletion("memory", id)).collect();
        let gate = gate_deletions(
            &plan,
            &prev,
            "2026-11-09T00:00:00Z",
            DELETION_CONFIRM_LIMIT,
            PENDING_MAX_PROPOSALS,
        );
        assert_eq!(gate.confirmed.len(), 7, "达到提议上限必须全部确认");
        assert!(gate.pending.is_empty());
    }

    /// 撤回：上期提议、本期未再提 → 移出清单并计数。
    #[test]
    fn test_gate_withdraws_unproposed() {
        let prev = vec![PendingDeletion {
            kind: "skill".to_string(),
            id: "dead-skill".to_string(),
            reason: "零调用".to_string(),
            first_seen: "2026-11-08T00:00:00Z".to_string(),
            proposals: 1,
        }];
        let gate = gate_deletions(
            &[],
            &prev,
            "2026-11-09T00:00:00Z",
            DELETION_CONFIRM_LIMIT,
            PENDING_MAX_PROPOSALS,
        );
        assert_eq!(gate.withdrawn, 1);
        assert!(gate.pending.is_empty(), "撤回项必须移出清单");
        assert!(gate.confirmed.is_empty());
    }

    /// 复活检测：写回被删过的同 id 条目 → 归档副本被取回，返回 true。
    ///
    /// 判别力：不查归档（改造前行为）→ 归档副本仍在，本用例红。
    #[tokio::test]
    async fn test_apply_memory_revives_archived_entry() {
        let vfs = Arc::new(MockVfs::new());
        let ctx = make_context(vfs.clone());
        let task = new_task();

        // 模拟「上次被删」：活跃位置无条目，归档里有副本
        let archive = TianyanUri::new(
            ContextNamespace::Memory,
            vec!["archive".to_string(), "revived-note".to_string()],
        );
        ctx.vfs.write_content(&archive, "旧内容").await.unwrap();
        ctx.vfs
            .write_abstract(&archive, "[已归档] 旧摘要")
            .await
            .unwrap();

        let revived = task
            .apply_memory(&ctx, &memory_plan(Some("revived-note"), "新内容"), 0)
            .await
            .unwrap();

        assert!(revived, "写回被删过的条目必须计为复活");
        assert!(
            !ctx.vfs.exists(&archive).await.unwrap(),
            "归档副本应被取回（否则同一条知识在归档与活跃处各一份）"
        );
        let active = MemoryCategory::Preference.default_uri("revived-note");
        assert!(ctx.vfs.exists(&active).await.unwrap(), "新内容应正常写入");
    }

    /// 复活顺序（审查中危）：新内容**写失败**时不得先把归档副本删掉。
    ///
    /// `_archive` 是条目被删后的唯一凭据；旧实现在写新正文之前就 `delete` 它，
    /// 写一失败这条知识就永久消失，而报告还记了一次「复活成功」。
    ///
    /// 判别力：把 `apply_memory` 改回「先删归档副本、再写新内容」，本用例红
    /// （`delete tianyan://memory/archive/archived-note` 出现在写入失败之前）。
    #[tokio::test]
    async fn test_apply_memory_write_failure_keeps_archive_copy() {
        let inner = Arc::new(MockVfs::new());
        let spy = Arc::new(OrderSpyVfs::new(inner.clone()));
        let ctx = make_context_with_config(
            spy.clone() as Arc<dyn VirtualFileSystem>,
            tianyan::config::TianyanConfig::default(),
        );
        let task = new_task();

        // 模拟「上次被删」：活跃位置没有，归档里有副本
        let archive = TianyanUri::new(
            ContextNamespace::Memory,
            vec!["archive".to_string(), "archived-note".to_string()],
        );
        inner.set_content(&archive, ContentLevel::Detail, "被删条目的正文");
        inner.set_exists(&archive, true);

        spy.fail_writes(); // 新正文写不进去

        let outcome = task
            .apply_memory(&ctx, &memory_plan(Some("archived-note"), "复活的新正文"), 0)
            .await;
        assert!(outcome.is_err(), "写入失败必须上报，不能静默算成功");
        assert!(
            inner.exists(&archive).await.unwrap(),
            "写入失败时归档副本必须仍在（唯一凭据）：{:?}",
            spy.events()
        );
        assert!(
            !spy.events().iter().any(|e| e.starts_with("delete ")),
            "写入成功前不得删除任何条目：{:?}",
            spy.events()
        );
    }

    /// 同上，覆盖另两条调用点（`apply_skill` / `apply_rule`）：写失败时归档副本保留。
    ///
    /// 判别力：三处里任何一处退回「先删归档再写」，本用例红。
    #[tokio::test]
    async fn test_apply_skill_and_rule_write_failure_keep_archive_copy() {
        let inner = Arc::new(MockVfs::new());
        let spy = Arc::new(OrderSpyVfs::new(inner.clone()));
        let ctx = make_context_with_config(
            spy.clone() as Arc<dyn VirtualFileSystem>,
            tianyan::config::TianyanConfig::default(),
        );
        let task = new_task();

        let skill_archive = TianyanUri::new(
            ContextNamespace::Skill,
            vec!["_archive".to_string(), "old-skill".to_string()],
        );
        inner.set_content(&skill_archive, ContentLevel::Detail, "被删技能的正文");
        inner.set_exists(&skill_archive, true);
        let rule_archive = TianyanUri::new(
            ContextNamespace::Agent,
            vec![
                "_archive".to_string(),
                "learned".to_string(),
                "rule-evo-old-rule".to_string(),
            ],
        );
        inner.set_content(&rule_archive, ContentLevel::Detail, "被删规则的正文");
        inner.set_exists(&rule_archive, true);

        spy.fail_writes();

        let skill = SkillPlan {
            action: "add".to_string(),
            id: "old-skill".to_string(),
            name: "被删过的技能".to_string(),
            description: "重写它".to_string(),
            content: "步骤".to_string(),
            applicable_scenarios: Vec::new(),
        };
        assert!(
            task.apply_skill(&ctx, &skill).await.is_err(),
            "技能写入失败必须上报"
        );
        let rule = rule_plan(Some("old-rule"), "重写被删过的规则");
        assert!(
            task.apply_rule(&ctx, &rule).await.is_err(),
            "规则写入失败必须上报"
        );

        assert!(
            inner.exists(&skill_archive).await.unwrap(),
            "技能写失败时归档副本必须仍在：{:?}",
            spy.events()
        );
        assert!(
            inner.exists(&rule_archive).await.unwrap(),
            "规则写失败时归档副本必须仍在：{:?}",
            spy.events()
        );
        assert!(
            !spy.events().iter().any(|e| e.starts_with("delete ")),
            "写入成功前不得删除任何条目：{:?}",
            spy.events()
        );
    }

    /// 端到端：综述提议删除 → 本期只登记不删，下期再提才真删。
    ///
    /// 判别力：闸门只做了纯函数、没接进 `run_evolution` 时，第一次跑就会删掉条目 → 本用例红。
    #[tokio::test]
    async fn test_run_evolution_withholds_first_deletion_then_confirms() {
        // 用真实后端（SqliteBackend）：删除走 `find_entry` 递归查找，MockVfs 需要
        // 手工维护目录树，形态与生产不一致（旧测试的教训）。真实后端上
        // `write_content` 会自动 upsert 条目，贴近生产链路。
        let vfs = real_vfs().await;
        let ctx = make_context_with_config(vfs.clone(), tianyan::config::TianyanConfig::default());
        let entry = TianyanUri::new(
            ContextNamespace::Memory,
            vec![
                "cases".to_string(),
                "failed_tasks".to_string(),
                "old-case".to_string(),
            ],
        );
        ctx.vfs.write_content(&entry, "旧案例").await.unwrap();
        ctx.vfs.write_abstract(&entry, "旧摘要").await.unwrap();

        let response = serde_json::json!({
            "memories": [], "skills": [], "rules": [], "roles": [],
            "deletions": [{ "kind": "memory", "id": "old-case", "reason": "已过时" }],
            "summary": "清理旧案例"
        })
        .to_string();
        let task = EvolutionTask::new(Arc::new(FakeExecutor { response }), 10);

        // 第一次：只登记
        task.run_evolution(&ctx).await.unwrap();
        assert!(
            ctx.vfs.exists(&entry).await.unwrap(),
            "首次提议不得删除条目"
        );
        let pending = ctx
            .task_state
            .read(PENDING_STATE_NAME)
            .await
            .unwrap()
            .unwrap_or_default();
        assert!(
            pending.contains("old-case"),
            "待删清单应记录该条：{pending}"
        );

        // 第二次：同一提议 → 执行软删除
        task.run_evolution(&ctx).await.unwrap();
        assert!(
            !ctx.vfs.exists(&entry).await.unwrap(),
            "第二次提议应真正删除"
        );
        let archive = TianyanUri::new(
            ContextNamespace::Memory,
            vec!["archive".to_string(), "old-case".to_string()],
        );
        assert!(
            ctx.vfs.exists(&archive).await.unwrap(),
            "删除应走软删除归档（可回退）"
        );
    }

    // ── 规则可检索性：abstract 走「场景 → 动作」 ────────────────────────
    //
    // 背景（2026-11-10 只读验证）：活跃 65 条规则里 54 条（83%）从未被检索命中。
    // 写入侧的 abstract 是检索命中的唯一依据——事件记录式写法与带 `[演化]` 前缀都
    // 会压低相似度。以下用例锁住该形态。
    /// 演化规则 abstract 不得带 `[演化]` 前缀，且保留「场景 → 动作」与来源标记。
    ///
    /// 判别力：把写回 `[演化] {x} (来源: evolution)` 的旧模板 → 本用例红。
    #[tokio::test]
    async fn test_apply_rule_abstract_has_no_evolution_prefix() {
        let vfs = Arc::new(MockVfs::new());
        let ctx = make_context(vfs.clone());
        let task = new_task();
        let plan = RulePlan {
            action: "add".to_string(),
            abstract_text: "apply_patch 定位冲突 → 连续两次即停，改用唯一短锚点".to_string(),
            content: "证据：连续两次冲突即停。".to_string(),
            id: Some("patch-conflict-stop".to_string()),
        };
        task.apply_rule(&ctx, &plan).await.unwrap();

        let uri = AgentPath::Learned
            .uri()
            .append("rule-evo-patch-conflict-stop");
        let text = ctx.vfs.read_abstract(&uri).await.unwrap();
        assert!(
            !text.starts_with("[演化]"),
            "不得带与用户提问无关的前缀：{text}"
        );
        assert!(text.contains('→'), "应保留「场景 → 动作」形态：{text}");
        assert!(text.contains("来源: evolution"), "来源标记保留：{text}");
    }
    /// 综述提示词必须要求该形态，并给出「零命中」的事实依据（否则模型不会照做）。
    #[test]
    fn test_review_prompt_requires_scenario_action_abstract() {
        let task = new_task();
        let input = task.build_review_input(
            &None,
            "inventory",
            true,
            "digest",
            "usage",
            "（无工具数据）",
            "",
            "（回看）",
            "（无候选）",
        );
        assert!(
            input.contains("触发场景 → 动作"),
            "提示词必须给出该形态要求"
        );
        assert!(
            input.contains("83%"),
            "提示词要给出「零命中」的事实依据，而不是空泛要求"
        );
    }

    /// 结构层（ADR-059）：综述输入必须包含知识状态与「先核对再合并」的指引。
    #[test]
    fn test_review_input_includes_structure_section() {
        let task = new_task();
        let structure =
            "实体（被引用最多的）：\n- 上下文压缩（concept，2 条）\n\n重复 / 近重复候选：\n- a ↔ b（共享 2 个实体）";
        let input = task.build_review_input(
            &None,
            "inventory",
            true,
            "digest",
            "usage",
            "（无工具数据）",
            structure,
            "（回看）",
            "（无候选）",
        );
        assert!(input.contains("【知识状态】"), "缺少知识状态段：{input}");
        assert!(
            input.contains("共享 2 个实体"),
            "重复候选应注入 prompt：{input}"
        );
        assert!(
            input.contains("先核对再决定"),
            "必须要求先核对候选再合并：{input}"
        );
    }
}
