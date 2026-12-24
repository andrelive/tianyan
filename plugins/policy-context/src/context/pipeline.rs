//! 上下文工程管线。
//!
//! 将上下文装配的完整流程封装为可复用、可测试的管线：
//! load soul → load rules → load memories → compress → build InjectableContext

use std::sync::Arc;

use chrono;
use tokio::sync::Mutex as TokioMutex;

use crate::context::compression::ContextCompressor;
use crate::context::project_scope;
use crate::context::retrieval::{self, DualLayerRetriever, RetrievalResult};
use tianyan::common::error::Result;
use tianyan::common::types::{
    AgentPath, CacheUsage, ContentLevel, ContextNamespace, DetailedTokenUsage, Message,
    MessageRole, MessageTime, Part, PartTime, StructuredMessage, TokenUsage, WorkingDirectory,
};
use tianyan::common::types::{InjectableContext, InjectableSkill};
use tianyan::context::TurnMemory;
use tianyan::skills::SkillManager;
use tianyan::vfs::VirtualFileSystem;

/// 上下文工程管线。
#[derive(Clone)]
pub struct ContextPipeline {
    vfs: Arc<dyn VirtualFileSystem>,
    retriever: Arc<DualLayerRetriever>,
    compressor: Arc<TokioMutex<ContextCompressor>>,
    default_top_k: usize,
    learned_rules_top_k: usize,
    /// 已缓存的 soul（首次加载后复用，避免每轮从 VFS 重复读取）
    cached_soul: Arc<TokioMutex<Option<String>>>,
}

/// 压缩结果：摘要文本 + 生成摘要的 LLM 请求真实用量。
///
/// 压缩请求不走 AgentLoop（无 assistant 消息），其 token 消耗须随摘要
/// 消息持久化入账，否则会话统计丢失（sumSessionUsage / UsageStats）。
#[derive(Debug, Clone)]
pub struct CompressionOutcome {
    /// 生成的摘要文本。
    pub summary: String,
    /// 生成摘要的 LLM 请求真实 token 用量（输入/输出/缓存命中）。
    pub summary_usage: TokenUsage,
}

/// 把「交接说明」拼成对话尾部的一条**必须保留**的 user 消息。
///
/// 抽成纯函数只为可测：它决定「压缩后模型还能不能接着干」，而压缩请求本身要打
/// 一次真实 LLM（测起来贵）。摘要模型很容易把这类附加文本当闲聊略过，所以措辞
/// 用「必须原样保留在摘要里」。
fn with_handoff(messages: &[Message], handoff: Option<&str>) -> Vec<Message> {
    let mut out = messages.to_vec();
    if let Some(h) = handoff.map(str::trim).filter(|h| !h.is_empty()) {
        out.push(Message::user(format!(
            "[交接说明 · 必须原样保留在摘要里] 压缩后要继续完成的工作：{h}"
        )));
    }
    out
}

impl ContextPipeline {
    /// 创建新的上下文管线。
    ///
    /// - `vfs` - 虚拟文件系统
    /// - `retriever` - 上下文检索器
    /// - `compressor` - 压缩器
    /// - `default_top_k` - 默认检索结果数
    /// - `learned_rules_top_k` - learned rules 注入 Top-K
    pub fn new(
        vfs: Arc<dyn VirtualFileSystem>,
        retriever: Arc<DualLayerRetriever>,
        compressor: Arc<TokioMutex<ContextCompressor>>,
        default_top_k: usize,
        learned_rules_top_k: usize,
    ) -> Self {
        Self {
            vfs,
            retriever,
            compressor,
            default_top_k,
            learned_rules_top_k,
            cached_soul: Arc::new(TokioMutex::new(None)),
        }
    }

    /// 压缩器引用（测试断言压缩配置用；ADR-049 期 3-T2 起为 `pub`——core 的单元测试在
    /// `#[cfg(test)]` 下**同源包含**本文件，`pub(crate)` 在那边会成为「未使用的方法」
    /// 而触发 dead_code 告警）。
    #[cfg(test)]
    pub fn compressor(&self) -> &Arc<TokioMutex<ContextCompressor>> {
        &self.compressor
    }

    /// 加载可注入上下文（soul + project_instructions + working_directory + rules + memories）。
    ///
    /// soul 通过 VFS 读取（有内部缓存），project_instructions 读取会话绑定
    /// 工作目录下的 AGENTS.md（无则空）、同时把该目录记入 `working_directory`
    /// （渲染成「## 当前环境」段），rules 和 memories 通过向量检索。
    /// 此方法有 I/O 开销，调用方应在会话级缓存结果。
    pub async fn load_injectable(
        &self,
        query: &str,
        working_directory: &WorkingDirectory,
    ) -> Result<InjectableContext> {
        let mut injectable = InjectableContext::new();

        // Load soul — 仅首次加载，后续复用缓存
        {
            let soul_guard = self.cached_soul.lock().await;
            if let Some(soul) = soul_guard.as_ref() {
                injectable.soul = soul.clone();
            }
        }
        if injectable.soul.is_empty() {
            let soul_uri = AgentPath::Soul.uri();
            match self.vfs.read_content(&soul_uri, ContentLevel::Detail).await {
                Ok(content) => {
                    *self.cached_soul.lock().await = Some(content.clone());
                    injectable.soul = content;
                }
                Err(e) => {
                    tracing::warn!(error = %e, uri = %soul_uri, "加载核心提示词失败");
                }
            }
        }

        // Load project instructions（AGENTS.md）——会话生效工作目录下探测；
        // 会话首次加载时读取一次（会话绑定工作目录后不变，无需刷新机制）。
        //
        // 「探测根」「环境段路径」「警示文案」三者都出自**同一个**
        // `WorkingDirectory` 值：`path()` 既用于探测也用于回报，`warning()`
        // 说明该值是正常态还是异常态。因此不可能出现「告诉模型 A、实际按 B 探测」，
        // 也不可能出现「按失效目录探测却告诉模型一切正常」。
        if let Some(dir) = working_directory.path() {
            injectable.project_instructions = load_agents_md(dir);
            injectable.working_directory = Some(dir.to_string_lossy().into_owned());
        }
        injectable.working_directory_warning = working_directory.warning();

        // Load learned rules and memories —— **一次合并检索**，两池在同一分数口径下
        // 排序后按命名空间分派回各自的段（旧路径两池各检一次：同一 query 查两遍、
        // 每池必然凑满 top_k 条、`daily_search_queries` 同秒记两条）。
        //
        // 工作目录一并传入：检索结果要按「项目作用域」重排（跨项目条目降权），
        // 见 `project_scope` 模块文档。
        let (rules, memories) = self
            .load_rules_and_memories(query, working_directory.path())
            .await;
        injectable.rules_and_experiences = rules;
        injectable.memories = memories;

        // Load skills（L0：id + 摘要）——渐进式披露的「发现」环节：清单进前缀，
        // L2 正文仍由 `call_skill` 按需加载。
        injectable.skills = self.load_skills().await;

        Ok(injectable)
    }

    /// 执行完整上下文管线（加载 + 压缩便捷方法。
    ///
    /// - `query` - 用户查询（用于检索和规则匹配）
    /// - `conversation` - 当前对话历史（可变引用，压缩可能修改）
    ///
    /// 返回 InjectableContext（soul + rules + memories）和压缩摘要。
    ///
    /// 仅测试使用（生产路径直接调用 load_injectable / compress_for_session）。
    #[cfg(test)]
    pub async fn run(
        &self,
        query: &str,
        conversation: &mut Vec<Message>,
        recent_input_tokens: usize,
    ) -> Result<(InjectableContext, Option<String>)> {
        let injectable = self
            .load_injectable(query, &WorkingDirectory::Unavailable)
            .await?;
        let outcome = self
            .compress_if_needed(conversation, recent_input_tokens, false, None, None)
            .await?;
        Ok((injectable, outcome.map(|o| o.summary)))
    }

    /// 如需压缩则执行压缩，返回摘要文本与压缩请求真实用量。
    ///
    /// `existing_summary`：**本会话**链上最后一个压缩点的纯摘要（增量合并
    /// 用；`None` = 全量摘要）。由调用方提取（[`Self::extract_marker_summary`]），
    /// 压缩器自身不再持有任何跨会话摘要状态（T1 修复）。
    ///
    /// `session_id`：本会话 id（摘要请求的动态头求值输入，ADR-046——如
    /// opencode 的 `x-opencode-session`；`None` = 无会话上下文）。
    pub async fn compress_if_needed(
        &self,
        conversation: &mut Vec<Message>,
        recent_input_tokens: usize,
        force: bool,
        existing_summary: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<Option<CompressionOutcome>> {
        let mut compressor = self.compressor.lock().await;
        // 手动压缩（force=true）跳过阈值判定——用户主动点击即明确意图；
        // 自动压缩保留窗口阈值（防止频繁压缩）。
        if !force && !compressor.should_compress(recent_input_tokens) {
            return Ok(None);
        }

        let result = compressor
            .compress_with_existing_summary(conversation, existing_summary, session_id)
            .await?;
        if result.summary.is_empty() {
            // 空摘要（模型空响应，含单次重试后仍空）：本次压缩丢弃——
            // 不改写对话、不落库压缩点，链上保持原压缩点，下一轮阈值
            // 检查自然重试。此前与成功路径共用"上下文压缩完成"info 日志，
            // 生产上表现为"上下文超阈值但压缩不生效"的静默失败（C2）。
            tracing::warn!(
                compressed = result.compressed_count,
                original_tokens_est = result.original_tokens,
                original_tokens_actual = recent_input_tokens,
                "压缩摘要为空（模型空响应），本次压缩丢弃，下轮重试"
            );
            return Ok(None);
        }

        *conversation = result.messages;
        // 两个「原大小」都打：`original_tokens` 是**估算**（`TokenEstimator` 按字符 /
        // 结构比推算——插件侧拿不到 tokenizer），`recent_input_tokens` 是**实测**
        // （最近一次请求的 prompt 侧 token，与压缩判定、界面环同源）。长会话里两者
        // 能差一倍以上（实测 838,986 估 vs 536,891 实），只打估算值会让人以为
        // 「上下文有 84 万」，排查时被这个数字带偏。
        tracing::info!(
            compressed = result.compressed_count,
            original_tokens_est = result.original_tokens,
            original_tokens_actual = recent_input_tokens,
            compressed_tokens = result.compressed_tokens,
            "上下文压缩完成"
        );

        Ok(Some(CompressionOutcome {
            summary: result.summary,
            summary_usage: result.summary_usage,
        }))
    }

    /// 压缩对话并生成带 compression_marker 的摘要 StructuredMessage。
    /// 返回 None 如果不需要压缩或压缩结果为空。
    ///
    /// `existing_summary`：本会话已有摘要（链上最后一个压缩点，经
    /// [`Self::extract_marker_summary`] 提取）；`None` = 全量摘要。
    pub async fn compress_for_session(
        &self,
        messages: &[Message],
        session_id: &str,
        recent_input_tokens: usize,
        force: bool,
        existing_summary: Option<&str>,
        handoff: Option<&str>,
    ) -> Option<StructuredMessage> {
        // 阈值判定**前置**：稳态（绝大多数轮次）不需要压缩，这时一次拷贝都不该做。
        // 此前是无条件 `with_handoff(messages)` 深拷贝整条对话之后才问「要不要压缩」，
        // 而 `Message` 的 content / reasoning_content / tool_calls 全是 `String`——
        // 15.3 MB 的会话每轮白付 10–20 ms，克隆随即被丢弃。
        if !force {
            let compressor = self.compressor.lock().await;
            if !compressor.should_compress(recent_input_tokens) {
                return None;
            }
        }

        // 交接说明作为**尾部一条 user 消息**进对话（见 `with_handoff`）：摘要 prompt
        // 的形态是「对以下对话做摘要」+ 对话正文，尾部这条自然会被读到，不必改模板。
        let mut conversation = with_handoff(messages, handoff);

        let outcome = match self
            .compress_if_needed(
                &mut conversation,
                recent_input_tokens,
                force,
                existing_summary,
                Some(session_id),
            )
            .await
        {
            Ok(Some(outcome)) => outcome,
            Ok(None) => return None,
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    "上下文压缩失败，本次会话以降级（不压缩）方式继续"
                );
                return None;
            }
        };
        // 压缩请求的真实 token 用量随摘要消息持久化：压缩不走 AgentLoop
        // （无 assistant 消息承载该请求的 input/output/cache），若摘要消息
        // tokens 保持全零，压缩消耗将从会话统计中丢失。前端 sumSessionUsage
        // 累加所有带 usage 的消息即自动计入。
        let tu = outcome.summary_usage;

        // 压缩点以 **user 角色**锚定（DSH 式）：摘要作为后续请求的 user 消息，
        // 保证"压缩后的组装视图恒有 ≥1 条 user"——全 system 请求会被云 API
        // 判为无用户输入而返回空输出（历史事故：.scratch/wake-no-user-finding.md）。
        // 展示不受影响：前端按 compression_marker 渲染压缩点节点；旧数据
        // （system 角色）由组装层兼容归一（ContextAssembler::structured_to_messages）。
        Some(StructuredMessage {
            id: format!("cmp_{}", chrono::Utc::now().timestamp_millis()),
            parent_id: None,
            role: MessageRole::User,
            parts: vec![Part::Text {
                text: format!(
                    "[对话摘要] 以下是对历史对话的摘要：\n{}\n[摘要结束]",
                    outcome.summary
                ),
                time: PartTime::default(),
            }],
            tokens: DetailedTokenUsage {
                input: tu.prompt_tokens,
                output: tu.completion_tokens,
                total: tu.total_tokens,
                cache: CacheUsage {
                    read: tu.cache_read,
                    write: tu.cache_write,
                },
                ..Default::default()
            },
            cost: 0.0,
            model_id: None,
            time: MessageTime {
                created: chrono::Utc::now().timestamp_millis(),
                completed: chrono::Utc::now().timestamp_millis(),
            },
            session_id: session_id.to_string(),
            finish: None,
            compression_marker: true,
        })
    }

    /// 从压缩点消息提取**纯摘要文本**（剥去展示包装；无有效内容返回 None）。
    ///
    /// 供压缩时恢复"本会话已有摘要"（T1：替代进程级 `cached_summary` 缓存——
    /// 数据源是会话链上最后一个 `compression_marker` 消息，天然按会话隔离）。
    pub fn extract_marker_summary(marker: &StructuredMessage) -> Option<String> {
        let raw = marker.parts.iter().find_map(|p| match p {
            Part::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })?;
        // 剥壳：`[对话摘要] …<首行>\n<正文>\n[摘要结束]`；非该形态按原文处理
        let mut s = raw.trim();
        if let Some(rest) = s.strip_prefix("[对话摘要]") {
            s = rest.split_once('\n').map(|(_, r)| r).unwrap_or(rest);
        }
        if let Some(rest) = s.strip_suffix("[摘要结束]") {
            s = rest;
        }
        let s = s.trim();
        if s.is_empty() {
            None
        } else {
            Some(s.to_string())
        }
    }

    /// 一次检索同时取 learned rules 与记忆，再按命名空间分派回两段。
    ///
    /// 为什么要合并（而不是「各池各检一次、各自截断」）：
    ///
    /// - 同一 query 要查两遍向量库（embedding 有查询缓存，查询本身省不掉）；
    /// - **每池必然凑满 `top_k` 条**，与该池最高分是 0.7 还是 0.1 无关——实测 207 批
    ///   注入记录全是「memory 5 + agent 5」，其中 4 批的最高分只有 0.10~0.27，
    ///   等于把纯噪音塞进前缀；
    /// - 使用统计里同一句话同秒记两条（`daily_search_queries` 实测 id 574/575）。
    ///
    /// 合并后由 [`DualLayerRetriever::retrieve_merged`] 统一施加 memory 偏置与组合分、
    /// 统一排序、丢弃低于 [`MIN_SEMANTIC_SCORE`] 的候选——**不凑数**。
    ///
    /// [`MIN_SEMANTIC_SCORE`]: crate::context::retrieval::MIN_SEMANTIC_SCORE
    async fn load_rules_and_memories(
        &self,
        query: &str,
        working_directory: Option<&std::path::Path>,
    ) -> (Vec<String>, Vec<String>) {
        let min_score = retrieval::min_combined_score();
        // 候选拉宽一倍：作用域降权发生在 truncate 之前，不能先按原始分数截断
        let fetch_k = (self.learned_rules_top_k + self.default_top_k) * 2;
        let project_root = project_scope::project_root(working_directory);

        match self
            .retriever
            .retrieve_merged(
                query,
                &[ContextNamespace::Agent, ContextNamespace::Memory],
                fetch_k,
                min_score,
            )
            .await
        {
            Ok(results) => {
                // 项目作用域重排：明确写着**其它项目**路径的条目降权（跨项目记忆污染，
                // 见 `project_scope` 模块文档）；降权后低于门槛的直接丢弃，与
                // `retrieve_merged` 同一口径。无路径的条目是中性（多为通用经验）。
                let scored = rerank_by_project_scope(results, project_root.as_deref(), min_score);

                let mut rules = Vec::new();
                let mut memories = Vec::new();
                // 真正进了上下文的记忆 URI：只有这些算「被使用」（见
                // `VirtualFileSystem::touch_access` 的调用契约）
                let mut touched: Vec<tianyan::common::types::TianyanUri> = Vec::new();
                for r in scored {
                    let Some(content) = r.content else { continue };
                    if content.trim().is_empty() {
                        continue;
                    }
                    match r.uri.namespace() {
                        ContextNamespace::Agent if rules.len() < self.learned_rules_top_k => {
                            rules.push(content);
                            // 规则与记忆同属「真正进了上下文」——此前只记记忆，
                            // 规则的 access_count 永远是 0，于是「这条规则有没有
                            // 被用上」在数据层根本不可答（演化只能看 doc_access
                            // 的检索命中，看不到注入）。
                            touched.push(r.uri.clone());
                        }
                        ContextNamespace::Memory if memories.len() < self.default_top_k => {
                            memories.push(content);
                            touched.push(r.uri.clone());
                        }
                        _ => {}
                    }
                }
                // 记账失败不影响本轮注入（best effort）
                for uri in &touched {
                    if let Err(e) = self.vfs.touch_access(uri).await {
                        tracing::debug!(error = %e, uri = %uri, "记忆使用计数写入失败（跳过）");
                    }
                }
                (rules, memories)
            }
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    query = %query,
                    "合并检索失败：规则回退全量列表，记忆置空"
                );
                (self.fallback_load_rules().await, Vec::new())
            }
        }
    }

    /// 回退加载：当向量检索不可用时，从 VFS 目录遍历（兼容无向量的规则）。
    async fn fallback_load_rules(&self) -> Vec<String> {
        let learned_uri = AgentPath::Learned.uri();
        let entries = match self.vfs.list(&learned_uri).await {
            Ok(e) => e,
            Err(_) => return Vec::new(),
        };

        let mut rules = Vec::new();
        for entry in &entries {
            if let Ok(content) = self
                .vfs
                .read_content(entry.uri(), ContentLevel::Abstract)
                .await
            {
                if !content.trim().is_empty() {
                    rules.push(content.trim().to_string());
                }
            }
        }

        let fallback_limit = self.learned_rules_top_k * 2;
        if rules.len() > fallback_limit {
            rules.truncate(fallback_limit);
        }

        rules
    }

    /// 加载可用技能清单（L0：id + 摘要）。
    ///
    /// **全量列 abstract 原文，不截断、不分层**。清单必须全量（缺了它模型无从
    /// 知道有哪些方法论可调），所以体积靠**摘要本身写短**控制——见
    /// [`tianyan::skills`] 模块文档的「abstract 写法」一节（一句话：场景 + 用途，
    /// ≤ 60 字符）。读取侧裁剪试过并否掉了：按首句切 + 上限截断会把一句话切成
    /// 半句带半个引号（现网 34/60 条如此），比不列更难判断该用哪个。
    ///
    /// 失败不阻塞：清单只是「发现」辅助，取不到就退化成没清单（模型仍可
    /// `search_vfs` 或凭 id 试 `call_skill`），不该让整轮组装失败。
    async fn load_skills(&self) -> Vec<InjectableSkill> {
        let manager = SkillManager::new(self.vfs.clone());
        match manager.list_available_skills().await {
            Ok(list) => list
                .into_iter()
                .map(|s| InjectableSkill {
                    domain: s.meta.domain.clone(),
                    id: s.id,
                    description: s.description,
                })
                .collect(),
            Err(e) => {
                tracing::warn!(error = %e, "技能清单加载失败，本次不注入技能段");
                Vec::new()
            }
        }
    }

    /// 检索当轮相关的既有记忆与经验（ADR-062 §2.5 尾部动态段）。
    ///
    /// 与 [`Self::load_injectable`] 的区别是**刷新频率**：那段进 system 前缀、会话首轮
    /// 固化；本方法每轮调用，结果由内核插在最后一条用户消息之前，因此写入的条目
    /// 下一轮即可见。
    ///
    /// 池子比前缀多一个 `User`：`MemoryCategory::Preference` 与 `Entity` 落在 `user/`
    /// （见 `MemoryCategory::storage_path`），不进这个池子它们永远不会被检索到
    /// （实测 55 条偏好条目的 `access_count` 全为 0）。画像类条目语义宽泛，用更高
    /// 门槛与更低偏置抑制它在任意 query 上挤占名额（见 `retriever` 的
    /// `USER_EXTRA_THRESHOLD` 与 `user_bias`）。
    ///
    /// 命中即 `touch_access`：进了上下文才算「被使用」，这是消费回执与零命中淘汰的
    /// 唯一数据源（ADR-062 §2.6）。计数失败只 debug。
    ///
    /// 项目作用域：与前缀段**同一份**规则（[`rerank_by_project_scope`]）——`working_directory`
    /// 就是 `load_injectable` 收到的那份判定结果，两段据此得到同一个项目根。缺这一步时
    /// 前缀滤掉的异项目条目会从尾部注入（实测做天演时注入 DevScaffold 端口记忆，审查 P1）。
    async fn load_turn_memories(
        &self,
        query: &str,
        limit: usize,
        working_directory: &WorkingDirectory,
    ) -> Result<Vec<TurnMemory>> {
        if query.trim().is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let min_score = retrieval::min_combined_score();
        let project_root = project_scope::project_root(working_directory.path());
        // 候选拉宽一倍：与 `load_rules_and_memories` 同口径（裁剪发生在合并排序之后）。
        let results = self
            .retriever
            .retrieve_merged(query, &turn_memory_namespaces(), limit * 2, min_score)
            .await?;
        // 项目作用域重排（跨项目降权 → 低于门槛丢弃 → 重排）：与前缀段同一份函数。
        let results = rerank_by_project_scope(results, project_root.as_deref(), min_score);
        let mut out = Vec::new();
        for r in results {
            let Some(content) = r.content.filter(|c| !c.trim().is_empty()) else {
                continue;
            };
            if let Err(e) = self.vfs.touch_access(&r.uri).await {
                tracing::debug!(error = %e, uri = %r.uri, "当轮记忆使用计数写入失败（跳过）");
            }
            out.push(TurnMemory {
                uri: r.uri,
                content,
            });
            if out.len() >= limit {
                break;
            }
        }
        Ok(out)
    }
}

/// 检索候选的项目作用域重排：跨项目条目降权 → 低于门槛即丢弃 → 按降权后分数降序。
///
/// **前缀段（[`ContextPipeline::load_injectable`] 那条路）与尾部动态段
/// （[`ContextPipeline::load_turn_memories`]）共用这一份**，不是两处各抄一遍：
/// 尾部段原先完全没有这一步，于是「前缀把异项目条目滤掉了、尾部照样把它注入回来」
/// ——实测做天演时从尾部注入 DevScaffold 的端口记忆（审查 P1）。规则本身见
/// `project_scope` 模块文档（内容里只写着别的项目绝对路径 → ×0.55）。
///
/// 门槛按命名空间取（[`retrieval::threshold_for`]），与 `retrieve_merged` 内部同一
/// 口径：`User` 池上浮的那档门槛不能因为多跑一次作用域重排就被抹平。
///
/// 无工作目录、或内容尚未加载（`content == None`）→ [`project_scope::ScopeMatch::Unknown`]，
/// 中性（不加不减），与「内容不含绝对路径的通用经验」同等对待。
fn rerank_by_project_scope(
    results: Vec<RetrievalResult>,
    project_root: Option<&std::path::Path>,
    min_score: f32,
) -> Vec<RetrievalResult> {
    let mut scored: Vec<(f32, RetrievalResult)> = results
        .into_iter()
        .filter_map(|r| {
            let scope = match (project_root, r.content.as_deref()) {
                (Some(root), Some(content)) => project_scope::classify_scope(content, root),
                _ => project_scope::ScopeMatch::Unknown,
            };
            let adjusted = r.score * project_scope::scope_factor(scope);
            if adjusted < retrieval::threshold_for(r.uri.namespace(), min_score) {
                return None;
            }
            Some((adjusted, r))
        })
        .collect();
    scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
    scored.into_iter().map(|(_, r)| r).collect()
}

/// 内核视角的上下文端口（ADR-049 期 3-T2）。
///
/// 三个方法逐一委托给本类型的同名固有方法——契约切在**真正跨 crate 的那条线**上：
/// 内核只问「该注入什么」「要不要压缩」「压缩点里是什么摘要」，而 prompt 模板、
/// 阈值判定、检索策略、摘要包装格式全部留在本 crate（B 级，自由演进）。
///
/// **顺序契约仍在内核侧执行**（不经本实现）：`compress_for_session` 返回带
/// `compression_marker` 的摘要消息后，只有**摘要落库成功**才允许
/// `ws.reshape_after_compression()`（ADR-035 §2；判定点在 `agent_core.rs:807-818`）。
/// 插件只负责产出压缩结果，不感知工作集，也不知道落库成不成功。
#[async_trait::async_trait]
impl tianyan::context::ContextPort for ContextPipeline {
    async fn load_injectable(
        &self,
        query: &str,
        working_directory: &WorkingDirectory,
    ) -> Result<InjectableContext> {
        ContextPipeline::load_injectable(self, query, working_directory).await
    }

    async fn compress_for_session(
        &self,
        messages: &[Message],
        session_id: &str,
        recent_input_tokens: usize,
        force: bool,
        existing_summary: Option<&str>,
        handoff: Option<&str>,
    ) -> Option<StructuredMessage> {
        ContextPipeline::compress_for_session(
            self,
            messages,
            session_id,
            recent_input_tokens,
            force,
            existing_summary,
            handoff,
        )
        .await
    }

    fn extract_marker_summary(&self, marker: &StructuredMessage) -> Option<String> {
        ContextPipeline::extract_marker_summary(marker)
    }

    /// 上下文预算：直接取压缩器那份判定（窗口 / 阈值 / 临界阈值），
    /// 占用用调用方给的实测值——压缩器自己是不知道「这次请求实际花了多少」的。
    async fn compression_budget(
        &self,
        used_tokens: usize,
    ) -> Option<tianyan::context::CompressionBudget> {
        let status = self.compressor.lock().await.get_status(used_tokens);
        Some(tianyan::context::CompressionBudget {
            context_window: status.context_window as u64,
            used_tokens: status.estimated_tokens as u64,
            threshold_tokens: status.threshold as u64,
            critical_tokens: status.critical_threshold as u64,
            should_compress: status.should_compress,
            is_critical: status.is_critical,
        })
    }

    /// 当轮相关记忆的检索委托（ADR-062 §2.5）。
    async fn load_turn_memories(
        &self,
        query: &str,
        limit: usize,
        working_directory: &WorkingDirectory,
    ) -> Result<Vec<TurnMemory>> {
        ContextPipeline::load_turn_memories(self, query, limit, working_directory).await
    }
}

/// 尾部动态段的检索池（ADR-062 §2.5）。
///
/// 与 system 前缀那段（`load_rules_and_memories` 的 `[Agent, Memory]`）差一个 `User`：
/// `MemoryCategory::Preference` 与 `Entity` 落在 `user/`（见 `storage_path`），
/// 不进这个池子它们永远不会被检索到（实测 55 条偏好条目 `access_count` 全为 0）。
///
/// 单独成函数是为了让「池子里有没有 `User`」可被单测锁住：这是画像能否被消费的
/// 唯一开关，删掉一个元素不会有任何编译或运行期信号。
fn turn_memory_namespaces() -> [ContextNamespace; 3] {
    [
        ContextNamespace::User,
        ContextNamespace::Memory,
        ContextNamespace::Agent,
    ]
}

/// 读取会话绑定工作目录下的 AGENTS.md（项目指令前缀）。
///
/// 探测 AGENTS.md / agents.md（大小写兼容）；读取失败或不存在返回空串。
/// 每次调用都重新读文件（不缓存）——压缩点刷新（invalidate → 重新加载）
/// 时能读到最新内容，与 soul/rules/memories 的刷新语义一致。
fn load_agents_md(dir: &std::path::Path) -> String {
    for name in ["AGENTS.md", "agents.md"] {
        let path = dir.join(name);
        if path.is_file() {
            match std::fs::read_to_string(&path) {
                Ok(content) => {
                    tracing::info!(path = %path.display(), "已加载项目指令（AGENTS.md）");
                    return content;
                }
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "读取 AGENTS.md 失败");
                    return String::new();
                }
            }
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tianyan::test_utils::MockVfs;

    use crate::context::compression::CompressionConfig;
    use crate::context::retrieval::DualLayerRetriever;
    use tianyan::common::types::{
        ContentLevel, ContextNamespace, Message, SearchResult, TianyanUri,
    };
    use tianyan::model::types::{ChatChoice, ChatCompletionResponse};
    use tianyan::model::ChatService;
    use tianyan::test_utils::MockChatService;
    use tianyan::vfs::{ContextEntry, VirtualFileSystem};

    /// 尾部段的检索池必须包含 `User`（ADR-062 §2.5）。
    ///
    /// 这是画像能否被消费的唯一开关：`MemoryCategory::Preference` 与 `Entity` 落在
    /// `user/`，池子里少了它，55 条偏好条目就会回到「`access_count` 恒为 0」的状态，
    /// 而编译与运行期都没有任何信号。
    #[test]
    fn test_turn_memory_namespaces_cover_user() {
        let namespaces = turn_memory_namespaces();
        assert!(
            namespaces.contains(&ContextNamespace::User),
            "尾部段检索池必须覆盖 user/（画像与实体）：{namespaces:?}"
        );
        assert!(
            namespaces.contains(&ContextNamespace::Memory)
                && namespaces.contains(&ContextNamespace::Agent),
            "尾部段还要覆盖记忆与经验（前缀冻结期靠它让新条目可见）：{namespaces:?}"
        );
    }

    /// 空 query 与零上限时不检索（唤醒轮传空串，不该为它付一次检索）。
    #[tokio::test]
    async fn test_load_turn_memories_skips_empty_query_and_zero_limit() {
        let (pipeline, _vfs) = make_pipeline(Arc::new(MockVfs::new()));
        assert!(
            pipeline
                .load_turn_memories("", 5, &WorkingDirectory::Unavailable)
                .await
                .expect("空 query 不报错")
                .is_empty(),
            "空 query 必须返回空"
        );
        assert!(
            pipeline
                .load_turn_memories("有内容", 0, &WorkingDirectory::Unavailable)
                .await
                .expect("零上限不报错")
                .is_empty(),
            "零上限必须返回空"
        );
    }
    /// 尾部动态段同样做项目作用域降权：异项目条目不得从尾部注入。
    ///
    /// 判别力：这一步缺位时（`load_turn_memories` 只有 `min_combined_score()` 门槛，
    /// 不做作用域重排），异项目条目照样进尾部——前缀滤掉、尾部注入，实测「做天演时
    /// 注入 DevScaffold 端口记忆」正是这条路径（审查 P1）。构造手法与
    /// `test_run_drops_other_project_entries` 一致：异项目条目 0.6 分（组合分 0.752）
    /// 被 0.55 折成 0.414 < 门槛 0.48 → 丢弃。
    ///
    /// 反向断言（本项目条目必须留下）锁住「不是把整段关掉了」：只断言「没有 5180」
    /// 的话，`load_turn_memories` 恒返回空也能过。
    #[tokio::test]
    async fn test_load_turn_memories_drops_other_project_entries() {
        let mine_uri = make_uri(ContextNamespace::Memory, &["facts", "mine"]);
        let other_uri = make_uri(ContextNamespace::Memory, &["facts", "other"]);
        let cwd = std::env::temp_dir();
        let mine_text = format!("临时脚本写在 {} 下的会话目录", cwd.display());
        let other_text =
            "DevScaffold 端口：docs-site 5180（F:\\work\\git\\framework\\DevScaffold）";

        let vfs = Arc::new(
            MockVfs::builder()
                .with_content(&mine_uri, ContentLevel::Overview, &mine_text)
                .with_content(&mine_uri, ContentLevel::Detail, &mine_text)
                .with_content(&other_uri, ContentLevel::Overview, other_text)
                .with_content(&other_uri, ContentLevel::Detail, other_text)
                .with_search_results(vec![
                    make_search_result(&other_uri, 0.6),
                    make_search_result(&mine_uri, 0.6),
                ])
                .build(),
        );
        let (pipeline, _) = make_pipeline(vfs);

        let items = pipeline
            .load_turn_memories("端口配置", 5, &WorkingDirectory::Bound(cwd))
            .await
            .unwrap();

        assert!(
            items.iter().any(|m| m.content.contains("临时脚本")),
            "本项目条目必须保留（尾部段不是被关掉了）：{items:?}"
        );
        assert!(
            !items.iter().any(|m| m.content.contains("5180")),
            "尾部段也不得注入其它项目条目（跨项目污染）：{items:?}"
        );
    }

    /// 尾部段的作用域判定与「内容无关」的兜底：`Unavailable`（无工作目录）时不降权。
    ///
    /// 这是上面那条用例的反面：没有可用项目根就无从判断项目归属，异项目条目必须照常
    /// 注入（宁可不降权，也不能让「未绑定工作目录」的会话整段记忆空掉）。
    #[tokio::test]
    async fn test_load_turn_memories_without_workdir_keeps_entries() {
        let other_uri = make_uri(ContextNamespace::Memory, &["facts", "other"]);
        let other_text =
            "DevScaffold 端口：docs-site 5180（F:\\work\\git\\framework\\DevScaffold）";
        let vfs = Arc::new(
            MockVfs::builder()
                .with_content(&other_uri, ContentLevel::Overview, other_text)
                .with_content(&other_uri, ContentLevel::Detail, other_text)
                .with_search_results(vec![make_search_result(&other_uri, 0.6)])
                .build(),
        );
        let (pipeline, _) = make_pipeline(vfs);

        let items = pipeline
            .load_turn_memories("端口配置", 5, &WorkingDirectory::Unavailable)
            .await
            .unwrap();

        assert!(
            items.iter().any(|m| m.content.contains("5180")),
            "无可用工作目录时不得降权（无从判断项目归属）：{items:?}"
        );
    }

    /// 创建返回指定响应文本的 mock ChatService。
    fn mock_chat(response: &str) -> Arc<dyn ChatService> {
        let response = response.to_string();
        let mut mock = MockChatService::new();
        mock.expect_chat_completion().returning(move |_| {
            Ok(ChatCompletionResponse {
                id: "mock".to_string(),
                object: "chat.completion".to_string(),
                created: 0,
                model: "mock".to_string(),
                choices: vec![ChatChoice {
                    index: 0,
                    message: Message::assistant(response.clone()),
                    finish_reason: Some("stop".to_string()),
                }],
                usage: Default::default(),
            })
        });
        Arc::new(mock)
    }

    /// 创建返回指定响应文本与 token 用量的 mock ChatService（压缩消耗入账测试用）。
    fn mock_chat_with_usage(response: &str, usage: TokenUsage) -> Arc<dyn ChatService> {
        let response = response.to_string();
        let mut mock = MockChatService::new();
        mock.expect_chat_completion().returning(move |_| {
            Ok(ChatCompletionResponse {
                id: "mock".to_string(),
                object: "chat.completion".to_string(),
                created: 0,
                model: "mock".to_string(),
                choices: vec![ChatChoice {
                    index: 0,
                    message: Message::assistant(response.clone()),
                    finish_reason: Some("stop".to_string()),
                }],
                usage: usage.clone(),
            })
        });
        Arc::new(mock)
    }

    fn make_uri(namespace: ContextNamespace, path: &[&str]) -> TianyanUri {
        TianyanUri::new(namespace, path.iter().map(|s| s.to_string()).collect())
    }

    fn make_search_result(uri: &TianyanUri, score: f32) -> SearchResult {
        SearchResult {
            uri: uri.clone(),
            score,
        }
    }

    fn make_pipeline(vfs: Arc<MockVfs>) -> (ContextPipeline, Arc<MockVfs>) {
        let retriever = Arc::new(DualLayerRetriever::new(
            vfs.clone() as Arc<dyn VirtualFileSystem>
        ));
        let compressor = Arc::new(TokioMutex::new(ContextCompressor::new(
            mock_chat(""),
            CompressionConfig::default(),
        )));
        let pipeline = ContextPipeline::new(
            vfs.clone() as Arc<dyn VirtualFileSystem>,
            retriever,
            compressor,
            10,
            5,
        );
        (pipeline, vfs)
    }

    fn make_pipeline_with_compressor(
        vfs: Arc<MockVfs>,
        compressor: ContextCompressor,
    ) -> ContextPipeline {
        let retriever = Arc::new(DualLayerRetriever::new(
            vfs.clone() as Arc<dyn VirtualFileSystem>
        ));
        ContextPipeline::new(
            vfs as Arc<dyn VirtualFileSystem>,
            retriever,
            Arc::new(TokioMutex::new(compressor)),
            10,
            5,
        )
    }

    // ── Project instructions（AGENTS.md） ───────────────────────────

    #[tokio::test]
    async fn test_load_injectable_reads_agents_md() {
        let vfs = Arc::new(MockVfs::new());
        let (pipeline, _) = make_pipeline(vfs);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("AGENTS.md"), "项目规范：禁止使用 unsafe。").unwrap();

        let ctx = pipeline
            .load_injectable("test", &WorkingDirectory::Default(dir.path().to_path_buf()))
            .await
            .unwrap();
        assert_eq!(ctx.project_instructions, "项目规范：禁止使用 unsafe。");
        // 「探测根」与「回报给模型的工作目录」**同源**：同一个 `if let` 里赋值，
        // 环境段说的目录就是 AGENTS.md 实际读取的位置（两者不可能不一致）。
        assert_eq!(
            ctx.working_directory.as_deref(),
            Some(dir.path().to_string_lossy().as_ref()),
            "回报的工作目录必须就是探测 AGENTS.md 的那个目录"
        );
        assert_eq!(
            ctx.working_directory_warning, None,
            "正常态（绑定有效）不得带警示"
        );
    }

    #[tokio::test]
    async fn test_load_injectable_agents_md_missing_is_empty() {
        let vfs = Arc::new(MockVfs::new());
        let (pipeline, _) = make_pipeline(vfs);
        let dir = tempfile::tempdir().unwrap(); // 无 AGENTS.md

        let ctx = pipeline
            .load_injectable("test", &WorkingDirectory::Default(dir.path().to_path_buf()))
            .await
            .unwrap();
        assert!(ctx.project_instructions.is_empty());
        // 目录仍然要回报：没有 AGENTS.md 不代表模型不该知道自己在哪个目录。
        assert_eq!(
            ctx.working_directory.as_deref(),
            Some(dir.path().to_string_lossy().as_ref()),
            "有无 AGENTS.md 都须回报工作目录"
        );
    }

    #[tokio::test]
    async fn test_load_injectable_no_workdir_is_empty() {
        let vfs = Arc::new(MockVfs::new());
        let (pipeline, _) = make_pipeline(vfs);

        let ctx = pipeline
            .load_injectable("test", &WorkingDirectory::Unavailable)
            .await
            .unwrap();
        assert!(ctx.project_instructions.is_empty());
        assert!(
            ctx.working_directory.is_none(),
            "未绑定工作目录 → None（组装层据此不注入环境段）"
        );
        assert!(
            ctx.working_directory_warning.is_some(),
            "无可用目录必须带警示（否则模型对着空基准瞎试）"
        );
    }

    /// 绑定目录失效 → 探测根与警示都按**兜底目录**给出（同源，不可能矛盾）。
    ///
    /// 判别力：若实现改成「探测兜底目录、警示却说还在绑定目录」，模型会在兜底
    /// 目录里读到 AGENTS.md 却以为自己在另一个地方干活。
    #[tokio::test]
    async fn test_load_injectable_bound_invalid_reports_fallback_with_warning() {
        let vfs = Arc::new(MockVfs::new());
        let (pipeline, _) = make_pipeline(vfs);
        let fallback = tempfile::tempdir().unwrap();
        std::fs::write(fallback.path().join("AGENTS.md"), "兜底目录的项目规范").unwrap();
        let gone = tempfile::tempdir().unwrap();
        let gone_path = gone.path().to_path_buf();
        drop(gone); // 绑定的目录被删掉

        let ctx = pipeline
            .load_injectable(
                "test",
                &WorkingDirectory::resolve(Some(&gone_path), Some(fallback.path())),
            )
            .await
            .unwrap();

        assert_eq!(
            ctx.project_instructions, "兜底目录的项目规范",
            "AGENTS.md 必须从实际生效的兜底目录探测"
        );
        assert_eq!(
            ctx.working_directory.as_deref(),
            Some(fallback.path().to_string_lossy().as_ref()),
            "环境段路径 = 探测根 = 兜底目录"
        );
        let warn = ctx.working_directory_warning.expect("绑定失效必须带警示");
        assert!(
            warn.contains(&gone_path.display().to_string()),
            "警示须指名失效的绑定目录：{warn}"
        );
    }

    // ── Soul loading ────────────────────────────────────────────────

    #[tokio::test]
    async fn test_run_loads_soul() {
        let soul_uri = AgentPath::Soul.uri();
        let vfs = Arc::new(
            MockVfs::builder()
                .with_content(&soul_uri, ContentLevel::Detail, "You are a helpful AI.")
                .build(),
        );
        let (pipeline, _) = make_pipeline(vfs);
        let mut conversation = vec![];

        let (ctx, _summary) = pipeline.run("test", &mut conversation, 0).await.unwrap();

        assert_eq!(ctx.soul, "You are a helpful AI.");
    }

    #[tokio::test]
    async fn test_run_soul_load_failure_does_not_crash() {
        let vfs = Arc::new(MockVfs::new());
        let (pipeline, _) = make_pipeline(vfs);
        let mut conversation = vec![];

        let (ctx, _) = pipeline.run("test", &mut conversation, 0).await.unwrap();
        assert!(ctx.soul.is_empty());
    }

    // ── Rules loading ───────────────────────────────────────────────

    #[tokio::test]
    async fn test_run_loads_rules() {
        let soul_uri = AgentPath::Soul.uri();
        let rule_uri = make_uri(ContextNamespace::Agent, &["learned", "rule1"]);
        let vfs = Arc::new(
            MockVfs::builder()
                .with_content(&soul_uri, ContentLevel::Detail, "soul")
                // L1（短内容"直用"= 全文）：ADR-001 修订后命中即加载 L1（L2 不自动加载）
                .with_content(&rule_uri, ContentLevel::Overview, "Always be concise.")
                .with_content(&rule_uri, ContentLevel::Detail, "Always be concise.")
                .with_search_results(vec![make_search_result(&rule_uri, 0.9)])
                .build(),
        );
        let (pipeline, _) = make_pipeline(vfs);
        let mut conversation = vec![];

        let (ctx, _) = pipeline.run("test", &mut conversation, 0).await.unwrap();

        assert_eq!(ctx.rules_and_experiences, vec!["Always be concise."]);
    }

    /// 跨项目污染抑制：内容写着**其它项目**绝对路径的条目，降权后低于门槛 → 不入注入。
    ///
    /// 判别力：无作用域重排时两条都会注入——实测「做天演时注入 DevScaffold 端口记忆」
    /// 就是这个形状。有了重排：异项目条目 0.68×0.55 = 0.374 < 门槛 0.48 被丢弃。
    #[tokio::test]
    async fn test_run_drops_other_project_entries() {
        let soul_uri = AgentPath::Soul.uri();
        let mine_uri = make_uri(ContextNamespace::Memory, &["facts", "mine"]);
        let other_uri = make_uri(ContextNamespace::Memory, &["facts", "other"]);
        let cwd = std::env::temp_dir();
        let mine_text = format!("临时脚本写在 {} 下的会话目录", cwd.display());
        let other_text =
            "DevScaffold 端口：docs-site 5180（F:\\work\\git\\framework\\DevScaffold）";

        let vfs = Arc::new(
            MockVfs::builder()
                .with_content(&soul_uri, ContentLevel::Detail, "soul")
                .with_content(&mine_uri, ContentLevel::Overview, &mine_text)
                .with_content(&mine_uri, ContentLevel::Detail, &mine_text)
                .with_content(&other_uri, ContentLevel::Overview, other_text)
                .with_content(&other_uri, ContentLevel::Detail, other_text)
                .with_search_results(vec![
                    make_search_result(&other_uri, 0.6),
                    make_search_result(&mine_uri, 0.6),
                ])
                .build(),
        );
        let (pipeline, _) = make_pipeline(vfs);

        let ctx = pipeline
            .load_injectable("test", &WorkingDirectory::Bound(cwd))
            .await
            .unwrap();

        assert!(
            ctx.memories.iter().any(|m| m.contains("临时脚本")),
            "本项目条目必须保留：{:?}",
            ctx.memories
        );
        assert!(
            !ctx.memories.iter().any(|m| m.contains("5180")),
            "其它项目条目应被降权丢弃（跨项目污染）：{:?}",
            ctx.memories
        );
    }

    #[tokio::test]
    async fn test_run_rules_empty_results() {
        let soul_uri = AgentPath::Soul.uri();
        let vfs = Arc::new(
            MockVfs::builder()
                .with_content(&soul_uri, ContentLevel::Detail, "soul")
                .build(),
        );
        let (pipeline, _) = make_pipeline(vfs);
        let mut conversation = vec![];

        let (ctx, _) = pipeline.run("test", &mut conversation, 0).await.unwrap();

        assert!(ctx.rules_and_experiences.is_empty());
    }

    #[tokio::test]
    async fn test_run_rules_retrieval_error_falls_back() {
        let soul_uri = AgentPath::Soul.uri();
        let learned_uri = AgentPath::Learned.uri();
        let rule_uri = make_uri(ContextNamespace::Agent, &["learned", "rule1.md"]);
        let vfs = Arc::new(
            MockVfs::builder()
                .with_content(&soul_uri, ContentLevel::Detail, "soul")
                .with_content(&rule_uri, ContentLevel::Abstract, "Fallback rule content.")
                .with_entries(&learned_uri, vec![ContextEntry::new_file(rule_uri.clone())])
                .with_search_error("vector store unavailable")
                .build(),
        );
        let (pipeline, _) = make_pipeline(vfs);
        let mut conversation = vec![];

        let (ctx, _) = pipeline.run("test", &mut conversation, 0).await.unwrap();

        assert_eq!(ctx.rules_and_experiences, vec!["Fallback rule content."]);
    }

    #[tokio::test]
    async fn test_run_rules_fallback_empty_dir() {
        let soul_uri = AgentPath::Soul.uri();
        let learned_uri = AgentPath::Learned.uri();
        let vfs = Arc::new(
            MockVfs::builder()
                .with_content(&soul_uri, ContentLevel::Detail, "soul")
                .with_entries(&learned_uri, vec![])
                .with_search_error("vector store unavailable")
                .build(),
        );
        let (pipeline, _) = make_pipeline(vfs);
        let mut conversation = vec![];

        let (ctx, _) = pipeline.run("test", &mut conversation, 0).await.unwrap();

        assert!(ctx.rules_and_experiences.is_empty());
    }

    // ── Memories loading ────────────────────────────────────────────

    #[tokio::test]
    async fn test_run_loads_memories() {
        let soul_uri = AgentPath::Soul.uri();
        let mem_uri = make_uri(ContextNamespace::Memory, &["mem1"]);
        let vfs = Arc::new(
            MockVfs::builder()
                .with_content(&soul_uri, ContentLevel::Detail, "soul")
                // L1（短内容"直用"= 全文）：ADR-001 修订后命中即加载 L1（L2 不自动加载）
                .with_content(&mem_uri, ContentLevel::Overview, "User prefers dark mode.")
                .with_content(&mem_uri, ContentLevel::Detail, "User prefers dark mode.")
                .with_search_results(vec![make_search_result(&mem_uri, 0.9)])
                .build(),
        );
        let (pipeline, _) = make_pipeline(vfs);
        let mut conversation = vec![];

        let (ctx, _) = pipeline.run("test", &mut conversation, 0).await.unwrap();

        assert_eq!(ctx.memories, vec!["User prefers dark mode."]);
    }

    /// 访问计数只记「**真正进了上下文**」的条目（`touch_access` 的调用契约）。
    ///
    /// 判据按**「模型是否看见」**划，不按命名空间划：注入的规则与记忆**都算**。
    /// 早先只记记忆、规则不记，代价是「这条规则被注入过几次」在数据层根本不可答
    /// ——演化只能看到 `doc_access` 的检索命中，看不到真正进上下文那一步。
    ///
    /// 判别力（三种真实缺陷各对应一条断言）：
    /// - 实现改成「检索到就计数」→ 被语义门槛丢掉的那条（`noise`）也会出现；
    /// - 只记记忆、漏掉规则 → 记录里少一条 `agent/learned/*`；
    /// - 压根不记账（漏调用，或后端退回默认空操作）→ 记录为空。
    ///
    /// 为什么不锁「规则不算」：`access_count` 是裸计数，`set_importance` 是另一条
    /// 独立路径（无自动换算），所以规则计入不会污染记忆页的权重。反过来，
    /// 技能分层判据要用同一个口径（`skill/` 命名空间的 access_count），
    /// 记账点按命名空间分裂一次，这个判据就不可信了。
    #[tokio::test]
    async fn test_run_records_access_for_injected_entries() {
        let soul_uri = AgentPath::Soul.uri();
        let rule_uri = make_uri(ContextNamespace::Agent, &["learned", "rule1"]);
        let hit = make_uri(ContextNamespace::Memory, &["facts", "hit"]);
        let noise = make_uri(ContextNamespace::Memory, &["facts", "noise"]);
        let vfs = Arc::new(
            MockVfs::builder()
                .with_content(&soul_uri, ContentLevel::Detail, "soul")
                .with_content(&rule_uri, ContentLevel::Overview, "规则：先验证再改。")
                .with_content(&hit, ContentLevel::Overview, "用户偏好深色模式。")
                .with_content(&hit, ContentLevel::Detail, "用户偏好深色模式。")
                .with_content(&noise, ContentLevel::Overview, "很久以前的一条无关记忆。")
                .with_content(&noise, ContentLevel::Detail, "很久以前的一条无关记忆。")
                .with_search_results(vec![
                    make_search_result(&rule_uri, 0.95),
                    make_search_result(&hit, 0.90),
                    // 检索命中但远低于语义门槛（`min_combined_score`）——不该注入，也不该计数
                    make_search_result(&noise, 0.02),
                ])
                .build(),
        );
        let (pipeline, vfs) = make_pipeline(vfs);
        let mut conversation = vec![];

        let (ctx, _) = pipeline.run("test", &mut conversation, 0).await.unwrap();

        assert_eq!(ctx.memories, vec!["用户偏好深色模式。"]);
        // 顺序无关：`scored` 会按项目作用域重排（跨项目条目降权），规则与记忆的
        // 相对次序随工作目录而变——锁顺序等于锁死一个与契约无关的实现细节。
        let mut touched = vfs.touch_calls();
        touched.sort();
        let mut expected = vec![rule_uri.to_string(), hit.to_string()];
        expected.sort();
        assert_eq!(
            touched, expected,
            "注入的规则与记忆都算「被使用」（判据 = 模型是否看见）；\
             被语义门槛丢掉的不算"
        );
    }

    #[tokio::test]
    async fn test_run_memories_retrieval_error_returns_empty() {
        let soul_uri = AgentPath::Soul.uri();
        let vfs = Arc::new(
            MockVfs::builder()
                .with_content(&soul_uri, ContentLevel::Detail, "soul")
                .with_search_error("vector store unavailable")
                .build(),
        );
        let (pipeline, _) = make_pipeline(vfs);
        let mut conversation = vec![];

        let (ctx, _) = pipeline.run("test", &mut conversation, 0).await.unwrap();

        assert!(ctx.memories.is_empty());
    }

    // ── Compression ─────────────────────────────────────────────────

    #[tokio::test]
    async fn test_run_no_compression_for_few_messages() {
        let soul_uri = AgentPath::Soul.uri();
        let vfs = Arc::new(
            MockVfs::builder()
                .with_content(&soul_uri, ContentLevel::Detail, "soul")
                .build(),
        );
        let (pipeline, _) = make_pipeline(vfs);
        let mut conversation = vec![Message::user("hello"), Message::assistant("hi")];

        let (_, summary) = pipeline.run("test", &mut conversation, 0).await.unwrap();

        assert!(
            summary.is_none(),
            "compression should not trigger with 2 messages"
        );
    }

    #[tokio::test]
    async fn test_run_compression_triggers_with_many_messages() {
        let soul_uri = AgentPath::Soul.uri();
        let vfs = Arc::new(
            MockVfs::builder()
                .with_content(&soul_uri, ContentLevel::Detail, "soul")
                .build(),
        );

        let config = CompressionConfig {
            context_window: 100,
            // 用例固定 0.5 阈值（触发线 50：真实 usage 60 > 50 必触发），
            // 不随默认阈值调整而漂移（默认值语义由 compression 模块测试覆盖）。
            compression_threshold: 0.5,
            min_messages_to_compress: 3,
            preserve_recent_messages: 2,
            ..Default::default()
        };
        let compressor = ContextCompressor::new(mock_chat("Summarized conversation."), config);
        let pipeline = make_pipeline_with_compressor(vfs, compressor);

        let mut conversation = vec![
            Message::user("What is the weather?"),
            Message::assistant("It is sunny."),
            Message::user("And tomorrow?"),
            Message::assistant("Rainy."),
            Message::user("Thanks."),
            Message::assistant("You're welcome."),
        ];

        // 真实 usage：窗口 100 × 阈值 0.5 = 触发线 50（60 > 50 应压缩）
        let (_, summary) = pipeline.run("test", &mut conversation, 60).await.unwrap();

        assert!(
            summary.is_some(),
            "compression should trigger with 6 messages and 60 input tokens > 50 threshold"
        );
        assert!(conversation.len() < 6);
    }

    /// 手动压缩（force=true）跳过窗口阈值——大窗口下（如 100 万 context）
    /// 自动压缩永不触发，但用户主动点击应立即压缩（只受消息数下限保护）。
    #[tokio::test]
    async fn test_manual_compress_forces_below_threshold() {
        let soul_uri = AgentPath::Soul.uri();
        let vfs = Arc::new(
            MockVfs::builder()
                .with_content(&soul_uri, ContentLevel::Detail, "soul")
                .build(),
        );

        // 模拟大窗口：100 万 × 0.5 = 触发线 50 万，小 token 数远低于阈值
        let config = CompressionConfig {
            context_window: 1_000_000,
            min_messages_to_compress: 3,
            preserve_recent_messages: 2,
            ..Default::default()
        };
        let compressor = ContextCompressor::new(mock_chat("Summarized."), config);
        let pipeline = make_pipeline_with_compressor(vfs, compressor);

        let conv = vec![
            Message::user("A"),
            Message::assistant("B"),
            Message::user("C"),
            Message::assistant("D"),
            Message::user("E"),
            Message::assistant("F"),
        ];

        // 非强制：100 token << 50 万阈值 → 不压缩
        let conv_auto = conv.clone();
        let summary_auto = pipeline
            .compress_for_session(&conv_auto, "s1", 100, false, None, None)
            .await;
        assert!(summary_auto.is_none(), "自动压缩低于阈值不应触发");

        // 强制（手动）：跳过阈值 → 压缩
        let conv_manual = conv.clone();
        let summary_manual = pipeline
            .compress_for_session(&conv_manual, "s1", 100, true, None, None)
            .await;
        assert!(summary_manual.is_some(), "手动压缩（force）应跳过窗口阈值");
    }

    /// 压缩请求的真实 token 用量必须随摘要消息持久化：压缩不走 AgentLoop
    /// （无 assistant 消息），tokens 若保持全零则压缩消耗从会话统计丢失。
    #[tokio::test]
    async fn test_summary_message_carries_real_compression_usage() {
        let soul_uri = AgentPath::Soul.uri();
        let vfs = Arc::new(
            MockVfs::builder()
                .with_content(&soul_uri, ContentLevel::Detail, "soul")
                .build(),
        );

        // 模拟压缩请求的真实消耗：输入 5000（压缩前历史 + 提示词）、输出 800（摘要）、
        // 缓存命中 3000（压缩前历史前缀缓存）。
        let summary_usage = TokenUsage {
            prompt_tokens: 5000,
            completion_tokens: 800,
            total_tokens: 5800,
            cache_read: 3000,
            cache_write: 2000,
        };
        let config = CompressionConfig {
            context_window: 100,
            min_messages_to_compress: 3,
            preserve_recent_messages: 2,
            ..Default::default()
        };
        let compressor =
            ContextCompressor::new(mock_chat_with_usage("Summarized.", summary_usage), config);
        let pipeline = make_pipeline_with_compressor(vfs, compressor);

        let conv = vec![
            Message::user("A"),
            Message::assistant("B"),
            Message::user("C"),
            Message::assistant("D"),
            Message::user("E"),
            Message::assistant("F"),
        ];
        let sm = pipeline
            .compress_for_session(&conv, "s1", 100, true, None, None)
            .await
            .expect("手动压缩应触发");

        assert_eq!(
            sm.role,
            MessageRole::User,
            "摘要消息为 user 角色（压缩点 user 锚定：压缩后请求恒有 ≥1 条 user，防全 system 空输出）"
        );
        assert!(sm.compression_marker, "摘要消息应带压缩标记");
        // 输入 / 输出 / 缓存全部来自压缩请求真实 usage
        assert_eq!(sm.tokens.input, 5000, "输入 = 压缩请求 prompt_tokens");
        assert_eq!(sm.tokens.output, 800, "输出 = 压缩请求 completion_tokens");
        assert_eq!(sm.tokens.total, 5800);
        assert_eq!(sm.tokens.cache.read, 3000, "缓存命中 = 压缩请求 cache_read");
        assert_eq!(sm.tokens.cache.write, 2000);
    }

    /// 空摘要端到端契约：压缩请求（含单次重试）仍空 → 丢弃本次压缩——
    /// 返回 None 且不改写对话（链上保持原压缩点，下轮阈值检查重试）。
    /// 判别力：修复前对话被替换为 [空摘要] 单条消息，先红后绿。
    #[tokio::test]
    async fn test_compress_if_needed_discards_empty_summary() {
        let soul_uri = AgentPath::Soul.uri();
        let vfs = Arc::new(
            MockVfs::builder()
                .with_content(&soul_uri, ContentLevel::Detail, "soul")
                .build(),
        );
        let config = CompressionConfig {
            context_window: 100,
            min_messages_to_compress: 3,
            preserve_recent_messages: 2,
            ..Default::default()
        };
        // 模型恒返回空内容（偶发空响应在单次重试后仍空的最坏情况）
        let compressor = ContextCompressor::new(mock_chat(""), config);
        let pipeline = make_pipeline_with_compressor(vfs, compressor);

        let mut conversation = vec![
            Message::user("A"),
            Message::assistant("B"),
            Message::user("C"),
            Message::assistant("D"),
            Message::user("E"),
            Message::assistant("F"),
        ];
        let before = conversation.clone();

        let outcome = pipeline
            .compress_if_needed(&mut conversation, 100, true, None, None)
            .await
            .unwrap();

        assert!(outcome.is_none(), "空摘要不得产出压缩结果");
        assert_eq!(
            conversation.len(),
            before.len(),
            "空摘要不得改写对话（修复前会替换为 [空摘要] 单条消息）"
        );
        assert_eq!(
            conversation[0].content, before[0].content,
            "对话内容保持原状"
        );
    }
}

#[cfg(test)]
mod handoff_tests {
    //! 交接说明必须进压缩请求：压缩后模型靠它接着干，丢了等于让它重新摸索。
    use super::with_handoff;
    use tianyan::Message;

    #[test]
    fn handoff_is_appended_as_tail_message() {
        let msgs = vec![Message::user("做 A"), Message::user("做 B")];
        let out = with_handoff(&msgs, Some("继续做 C，注意别动 D"));
        assert_eq!(out.len(), 3, "尾部多一条交接说明");
        assert!(out[2].content.contains("继续做 C"), "内容必须原样带上");
        assert!(
            out[2].content.contains("必须原样保留"),
            "措辞要拦住摘要模型把它当闲聊"
        );
    }

    #[test]
    fn no_handoff_keeps_conversation_untouched() {
        let msgs = vec![Message::user("做 A")];
        for h in [None, Some(""), Some("   ")] {
            let out = with_handoff(&msgs, h);
            assert_eq!(out.len(), 1, "无交接说明时一字不加（{h:?}）");
        }
    }
}
