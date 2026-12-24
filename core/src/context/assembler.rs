//! 上下文组装器。
//!
//! 负责将存储层的 StructuredMessage 和 InjectableContext 组装为
//! 传输层的 Vec<Message>，优化 DeepSeek 前缀缓存命中率。

use crate::common::types::InjectableContext;
use crate::common::types::{
    FunctionCall, InjectableSkill, Message, MessageRole, Part, PartTime, StructuredMessage,
    TokenUsage, ToolCall as CoreToolCall, ToolCallType,
};
use crate::context::port::TurnMemory;
use std::borrow::Cow;

/// 尾部段单条上限（字符）：一条记忆的 L0 常在 60 到 120 字符之间，200 足够表达，
/// 又不至于让一条长条目吃掉整段预算。
const TURN_MEMORY_ITEM_CHARS: usize = 200;

/// 尾部段总预算（字符）：1200 字符约 600 token，与待办段同量级。这是硬上限，
/// 因为该段每轮都在付 token，不封顶会逐步长成第二份清单。
const TURN_MEMORY_BUDGET_CHARS: usize = 1200;

/// 上下文组装器——纯函数，无副作用。
pub struct ContextAssembler;

/// 把任意文本压成单行并截断到 `limit` 字符（按 char 边界，末尾用省略号）。
///
/// 尾部段是一行一条的列表：条目正文里若带换行，会破坏「一项一行」的块结构，
/// 模型容易把多行当成新的段落或标题。空白统一压成单个空格。
fn squash_one_line(text: &str, limit: usize) -> String {
    let squashed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if squashed.chars().count() <= limit {
        return squashed;
    }
    let mut out: String = squashed.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

impl ContextAssembler {
    /// 将结构化消息和注入上下文组装为 LLM 传输格式。
    ///
    /// 历史里的 tool 图片引用**一律不加载**（ADR-050 修订：图片只随产生它的
    /// 那一轮请求发送，详见 [`Self::assemble_with`]）。
    ///
    /// 输出顺序（缓存最优）：
    /// 1. injectable.soul（system）
    /// 2. 当前环境——工作目录 + 相对路径口径（system；工作目录未绑定/为空时整段缺席）
    /// 3. injectable.project_instructions（AGENTS.md，system）
    /// 4. rules + memories（合并为一条 system）
    /// 5. 历史对话（含当前用户输入——调用方已把用户消息写入 structured_messages，
    ///    组装器不再单独接收 current_input）
    ///
    /// 2 必须排在 3 之前：AGENTS.md 里写的是相对路径，环境段先立锚点模型才用得上。
    /// 各段缺席时后续段整体前移（每段各自判空，不占位）。
    pub fn assemble(
        structured_messages: &[StructuredMessage],
        injectable: &InjectableContext,
    ) -> Vec<Message> {
        Self::assemble_with(structured_messages, injectable, None)
    }

    /// 将结构化消息和注入上下文组装为 LLM 传输格式（另可附带待办摘要）。
    ///
    /// # 历史 tool 图片不再随请求重发（ADR-050 修订，2026-11-15）
    ///
    /// 组装**不加载**任何历史 tool 结果里的图片字节：`Part::ToolResult` 的
    /// `content` 原文（形如 `{"image":"session_images/<sha>.png",…}`）原样发出，
    /// 图片字节只在该结果**产生的那一轮**由 agent loop 直接附加（`SessionImages::hydrate`）。
    ///
    /// 原因是一笔硬账：图片在 token 账本里约 1,000 token/张，而在传输账本里是
    /// 约 360,000 字节/张（base64），**两个账本比例差 360 倍**。历史图全量重发的
    /// 结果是 token 预算显示"还剩一半"、请求体却已超出上游的 body 上限（HTTP 413）。
    /// 实测：134 张截图 → 原始 36.2 MB → base64 48 MB，撞墙时 `cached_input`
    ///
    ///
    /// 为什么不做"超预算就降级最老的图"：任何按"距当前多远"变化的规则都会让历史
    /// 形态逐轮变形，从降级点起的前缀缓存全部失效——而图片密集的老图位于历史中段，
    /// 那等于每轮全量重算（ADR-048 回退教训）。当前形态让**落库后的历史永久不变**，
    /// 缓存只在"新图进入末尾"这一点断一次，与不引入图片时的缓存行为一致。
    ///
    /// 代价（明确接受）：模型跨轮看不到历史图，需要时用 `view_image` 重看一次；
    /// 同一轮内的多张图不受影响（当轮由 loop 附加）。
    /// `todos_summary` 是**当前待办清单**的渲染文本（[`crate::todos::render_todos_summary`]，
    /// `None` = 没有待办、整段不注入）。它插在**最后一条 user 消息之前**——即历史
    /// 之后、当前用户输入之前。**绝不能放进 soul / 环境 / AGENTS.md / rules 那段
    /// 前缀**：待办每轮都可能变，进前缀会让 prompt 缓存每轮整体失效（ADR-004
    /// 前缀零漂移）。找不到 user 消息时（极端情况）追加到末尾，绝不报错。
    pub fn assemble_with(
        structured_messages: &[StructuredMessage],
        injectable: &InjectableContext,
        todos_summary: Option<&str>,
    ) -> Vec<Message> {
        let mut messages = Vec::new();

        // 注入 soul
        if !injectable.soul.is_empty() {
            messages.push(Message::system(&injectable.soul));
        }

        // 注入当前环境（工作目录 + 相对路径口径 [+ 异常警示]）——soul 之后、
        // AGENTS.md 之前：AGENTS.md 正文里的相对路径（如
        // `docs/architecture/decisions/`）需要先立基准，模型才知道该从哪儿起算。
        //
        // 两类内容任一存在就注入本段：
        // - 工作目录本身（未绑定 / 空串时不给，避免渲染出空 code span）；
        // - 异常警示（绑定目录失效 / 无可用目录）——**这段即便没有可用目录也必须
        //   出现**：它正是「模型别瞎试、去提醒用户绑定工作区」的唯一信息源。
        let working_directory = injectable
            .working_directory
            .as_deref()
            .filter(|d| !d.is_empty());
        let warning = injectable
            .working_directory_warning
            .as_deref()
            .filter(|w| !w.is_empty());
        if working_directory.is_some() || warning.is_some() {
            messages.push(Message::system(render_environment(
                working_directory,
                warning,
            )));
        }

        // 注入项目指令（AGENTS.md）——环境段之后、rules/memories 之前
        if !injectable.project_instructions.is_empty() {
            messages.push(Message::system(&injectable.project_instructions));
        }

        // 注入 rules + memories
        let mut context_parts: Vec<String> = Vec::new();
        if !injectable.rules_and_experiences.is_empty() {
            context_parts.push("## 经验与方法论\n".to_string());
            for rule in &injectable.rules_and_experiences {
                context_parts.push(format!("- {}\n", rule));
            }
        }
        if !injectable.memories.is_empty() {
            context_parts.push("## 用户画像与记忆\n".to_string());
            for mem in &injectable.memories {
                context_parts.push(format!("- {}\n", mem));
            }
        }
        if !context_parts.is_empty() {
            messages.push(Message::system(context_parts.concat()));
        }

        // 可用技能清单（L0：id + 摘要）——渐进式披露的「发现」环节。
        //
        // 独立成段而不是并入 rules/memories：技能是**可选方法论**，与「必须
        // 遵守的偏好」分层；也让这段将来能单独开关而不动其它注入段。
        // L2 正文（平均 2.5 KB/个）不进前缀，由 `call_skill` 按需取。
        if !injectable.skills.is_empty() {
            messages.push(Message::system(render_skills_section(&injectable.skills)));
        }

        // 历史对话（含当前用户输入）：从最后一个压缩点（compression_marker）
        // 开始组装——压缩点之前的原始消息已被摘要替代，不再发给 LLM；
        // 无压缩点时从头组装。压缩点本身（摘要消息）包含在组装范围内。
        let start_idx = structured_messages
            .iter()
            .rposition(|m| m.compression_marker)
            .unwrap_or(0);
        // 工具对连续性规范化（见 `normalize_tool_pairs`）：插队的通知/用户消息
        // 重排到结果之后、悬空调用补合成结果、孤立结果丢弃。上游要求
        // `assistant(tool_calls)` 后必须**紧跟**对应 tool 消息，否则整条会话
        // 此后每次请求都被拒（错误链常驻）。
        for sm in Self::normalize_tool_pairs(&structured_messages[start_idx..]) {
            messages.extend(Self::structured_to_messages(sm.as_ref()));
        }

        // 当前待办清单：插在最后一条 user 消息之前（可变后缀段，不进前缀缓存）
        if let Some(summary) = todos_summary.filter(|s| !s.is_empty()) {
            insert_todos_summary(&mut messages, summary);
        }

        messages
    }

    /// 渲染「## 相关记忆」尾部段（ADR-062 §2.5）。
    ///
    /// 与 [`Self::assemble_with`] 的 `memories` 段分工：那一段在前缀里、整段会话冻结
    /// （ADR-012），本段每轮重算，因此写入的条目下一轮即可见。两者位置不同，
    /// 缓存语义也不同：本段在最后一条用户消息之前，不属于前缀。
    ///
    /// 空列表返回 `None`，调用方据此不注入空标题、不占 token。
    pub(crate) fn render_turn_memories(items: &[TurnMemory]) -> Option<String> {
        if items.is_empty() {
            return None;
        }
        let mut body = String::new();
        let mut used = 0usize;
        let mut rendered = 0usize;
        for item in items {
            let line = format!(
                "- {}\n",
                squash_one_line(&item.content, TURN_MEMORY_ITEM_CHARS)
            );
            let cost = line.chars().count();
            // 至少渲染一条：预算再紧也要让「检索到了东西」这件事可见，
            // 否则调用方看不出是没命中还是被预算裁掉。
            if rendered > 0 && used + cost > TURN_MEMORY_BUDGET_CHARS {
                break;
            }
            body.push_str(&line);
            used += cost;
            rendered += 1;
        }
        if rendered == 0 {
            return None;
        }
        // 标题里的条数用**实际渲染数**，不是候选数：裁剪后仍报候选数会让调用方
        // 误以为上下文里有更多条目。
        Some(format!(
            "## 相关记忆（系统注入 · {} 条）\n{body}\
             以上为按本轮对话检索到的既有记忆与经验，供参考；\
             与当前任务无关时忽略，不要复述成建议清单。\n",
            rendered
        ))
    }

    /// 将单个 StructuredMessage 转换为 1~N 条传输层 Message。
    ///
    /// 压缩点（`compression_marker`）以 **user 角色**锚定（DSH 式）：摘要作为
    /// 后续请求中的 user 消息，保证"压缩后的组装视图恒有 ≥1 条 user"——全
    /// system 请求会被云 API 判为无用户输入而返回空输出。旧数据中摘要持久化为
    /// system 角色，此处按 marker 统一归一为 user（新数据落库即 user，转换层
    /// 同时兼容两代数据）。
    ///
    pub(crate) fn structured_to_messages(sm: &StructuredMessage) -> Vec<Message> {
        let mut messages = Vec::new();

        // 压缩点归一：旧数据 system → user（见函数文档）。
        let role = if sm.compression_marker {
            MessageRole::User
        } else {
            sm.role
        };

        match role {
            MessageRole::User => {
                let mut text = String::new();
                let mut images: Vec<String> = Vec::new();
                for part in &sm.parts {
                    match part {
                        Part::Text { text: t, .. } => {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(t);
                        }
                        Part::Image { url, .. } => images.push(url.clone()),
                        _ => {}
                    }
                }
                if images.is_empty() {
                    if !text.is_empty() {
                        messages.push(Message::user(text));
                    }
                } else {
                    messages.push(Message::user_with_images(text, images));
                }
            }
            MessageRole::Assistant => {
                let mut content = String::new();
                let mut tool_calls: Vec<CoreToolCall> = Vec::new();
                let mut reasoning_content: Option<String> = None;

                for part in &sm.parts {
                    match part {
                        Part::Text { text, .. } => {
                            if !content.is_empty() {
                                content.push('\n');
                            }
                            content.push_str(text);
                        }
                        Part::Reasoning { text, .. } => {
                            // 无条件保留：天演作为 agent 总是携带 tools 参数，
                            // DeepSeek 思考模型要求携带 tools 的请求必须完整回传
                            // reasoning_content（即使该轮未实际进行工具调用）。
                            reasoning_content = Some(text.clone());
                        }
                        Part::ToolCall {
                            id,
                            name,
                            arguments,
                            ..
                        } => {
                            tool_calls.push(CoreToolCall {
                                id: id.clone(),
                                call_type: ToolCallType::Function,
                                function: FunctionCall {
                                    name: name.clone(),
                                    arguments: arguments.clone(),
                                },
                            });
                        }
                        Part::ToolResult { .. } => {}
                        // Assistant 消息不应携带图片；异常数据静默忽略。
                        Part::Image { .. } => {}
                    }
                }

                if !content.is_empty() || !tool_calls.is_empty() {
                    let msg = Message {
                        role: MessageRole::Assistant,
                        content,
                        content_parts: None,
                        tool_calls: if tool_calls.is_empty() {
                            None
                        } else {
                            Some(tool_calls)
                        },
                        tool_call_id: None,
                        tool_duration_ms: None,
                        tool_error: None,
                        reasoning_content,
                    };
                    messages.push(msg);
                }
            }
            MessageRole::Tool => {
                for part in &sm.parts {
                    if let Part::ToolResult {
                        tool_call_id,
                        content,
                        ..
                    } = part
                    {
                        // 历史 tool 图片**不加载**（ADR-050 修订）：原文里的
                        // `session_images/<sha>` 引用原样发出，字节只在当轮由
                        // `SessionImages::hydrate` 附加。详见 `assemble_with` 文档。
                        messages.push(Message::tool(tool_call_id.clone(), content.clone()));
                    }
                }
            }
            MessageRole::System => {
                for part in &sm.parts {
                    if let Part::Text { text, .. } = part {
                        messages.push(Message::system(text.clone()));
                    }
                }
            }
        }

        messages
    }

    /// **工具对连续性规范化**（组装视图，ADR-043）。
    ///
    /// 上游（OpenAI 兼容协议）要求：assistant 消息带 `tool_calls` 时，其**紧随**
    /// 的消息必须是对应的 tool 结果。天演的链上有两种断裂（2026-09-24 全库实测：
    /// 3.7 万条消息中 89 处顺序断裂 + 11 处调用悬空）：
    ///
    /// 1. **插队**：长工具执行期间（实测数十秒）异步通知（system）或用户消息落库，
    ///    插在 `assistant(tool_calls)` 与 tool 结果之间；
    /// 2. **中断残留**：工具被中断（用户停止 / 进程中断）→ 结果永不落库，调用悬空。
    ///
    /// 两者都会让请求被拒（`An assistant message with 'tool_calls' must be followed
    /// by tool messages`），且**错误链常驻**——该会话此后每次请求都失败。
    ///
    /// 规范化只作用于**请求组装视图**：库与缓存不动，结果确定（同一链每次得到
    /// 同一视图）→ 前缀缓存不受影响、可反复调用：
    /// - 已存在的 tool 结果**提前**到其调用之后（其余消息相对顺序不变）；
    /// - 悬空调用**保留**在 assistant 上（`tool_calls` 原样），并**补一条 id 对齐的
    ///   合成结果**（"调用被中断"）——上游两个方向同时硬约束：**每个调用都要有
    ///   结果**、**每条结果都要能找到调用**；删调用会让补出来的结果变成孤立 tool
    ///   （严格上游报 `Messages with role 'tool' must be a response to a preceding
    ///   message with 'tool_calls'`，见 ADR-043 修订）；
    /// - 无任何调用认领的**孤立 tool 结果**丢弃（同样会触发上游 400）。
    pub(crate) fn normalize_tool_pairs(
        chain: &[StructuredMessage],
    ) -> Vec<Cow<'_, StructuredMessage>> {
        use std::collections::{HashMap, HashSet};

        // Pass 1：为每个 assistant(tool_calls) 的调用认领链上第一个未被认领的结果位置
        //
        // 认领上界 = **下一个 assistant(tool_calls)**（或链尾）。无上界前向扫描会让
        // 靠前的 assistant 认领很远之后那一轮同 id 的结果，把那一轮的调用反成悬空
        //（补合成结果）→ 视图跨轮错配、且随链增长而变（掉前缀缓存）。
        let next_call_bound: Vec<usize> = {
            let mut bound = chain.len();
            let mut v = vec![chain.len(); chain.len()];
            for i in (0..chain.len()).rev() {
                v[i] = bound;
                if chain[i].role == MessageRole::Assistant
                    && chain[i]
                        .parts
                        .iter()
                        .any(|p| matches!(p, Part::ToolCall { .. }))
                {
                    bound = i;
                }
            }
            v
        };
        let mut claimed: HashSet<usize> = HashSet::new();
        let mut plan: HashMap<usize, Vec<(String, Option<usize>)>> = HashMap::new();
        for (i, sm) in chain.iter().enumerate() {
            if sm.role != MessageRole::Assistant {
                continue;
            }
            let calls: Vec<String> = sm
                .parts
                .iter()
                .filter_map(|p| match p {
                    Part::ToolCall { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .collect();
            if calls.is_empty() {
                continue;
            }
            let end = next_call_bound.get(i).copied().unwrap_or(chain.len());
            let mut entries = Vec::with_capacity(calls.len());
            for call_id in calls {
                let pos = (i + 1..end)
                    .find(|&j| !claimed.contains(&j) && is_tool_result_of(&chain[j], &call_id));
                if let Some(j) = pos {
                    claimed.insert(j);
                }
                entries.push((call_id, pos));
            }
            plan.insert(i, entries);
        }

        // Pass 2：输出（结果提前 → 悬空调用补合成结果 → 孤立结果丢弃）
        let mut out: Vec<Cow<'_, StructuredMessage>> = Vec::with_capacity(chain.len());
        for (i, sm) in chain.iter().enumerate() {
            if claimed.contains(&i) {
                continue; // 已被提前到其调用之后
            }
            match plan.get(&i) {
                Some(entries) => {
                    let dangling: Vec<&str> = entries
                        .iter()
                        .filter(|(_, pos)| pos.is_none())
                        .map(|(id, _)| id.as_str())
                        .collect();
                    // 悬空调用**保留**（不删 `tool_calls`）：上游同时要求「每个调用都要
                    // 有结果」与「每条结果都要能找到调用」，删调用会让下面补的合成结果
                    // 变成没有宿主的孤立 tool → 400（ADR-043 修订）。
                    out.push(Cow::Borrowed(sm));
                    for (_, pos) in entries.iter() {
                        if let Some(j) = pos {
                            out.push(Cow::Borrowed(&chain[*j]));
                        }
                    }
                    for call_id in dangling {
                        out.push(Cow::Owned(synthetic_interrupted_result(sm, call_id)));
                    }
                }
                None => {
                    // 孤立工具结果（无任何调用认领）→ 丢弃；其余消息原样保留
                    if !has_tool_result(sm) {
                        out.push(Cow::Borrowed(sm));
                    }
                }
            }
        }
        out
    }

    /// 将 LLM 返回的传输层 Message 转回 StructuredMessage（用于持久化）。
    ///
    /// 角色从 `msg.role` 直接派生。对于 Tool 消息，生成 `Part::ToolResult`；
    /// 对于其他角色，分别提取 reasoning content、text content 和 tool calls。
    /// `token_usage` 来自 LLM 响应的实际 token 统计，为 `None` 时使用默认值。
    ///
    /// 实现委托给 [`StructuredMessage::from_message`]——转换逻辑的唯一实现点
    /// （会话创建、历史重放等路径共用，保证图片等非文本内容全保真）。
    pub fn message_to_structured(
        msg: &Message,
        session_id: &str,
        parent_id: Option<&str>,
        token_usage: Option<TokenUsage>,
    ) -> StructuredMessage {
        StructuredMessage::from_message(msg, session_id, parent_id, token_usage)
    }
}

/// 每个领域在索引里最多列几个技能名。
///
/// 8 个名字（约 80 字符/领域）足够让模型判断「这个领域有没有我要的东西」；
/// 再多就靠 `search_vfs` —— 名字的区分度在 8 个之后下降很快
/// （`godot-2d-movement` / `godot-3d-essentials` / `godot-animation` …）。
const SKILL_NAMES_PER_DOMAIN: usize = 8;

/// 渲染「可用技能」段：**有领域走索引，无领域逐条列摘要**。
///
/// 为什么要分两类：现网 81 个存量技能没有 `domain`（`skill.json` 是后加的），
/// 一刀切成领域索引会把它们压成 `general（81）` 一行、只露 8 个名字——模型直接
/// 看不见另外 73 个。分两类之后，导入的 92 个游戏技能（都有领域）省下约 1.6K
/// tokens，存量技能的能力一点不退化。
fn render_skills_section(skills: &[InjectableSkill]) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.push("## 可用技能\n".to_string());
    parts.push(
        "方法论文档。判断这件事有方法论可循时，用 `call_skill` 按 id 取完整内容——\n\
         它只返回文档，不执行任何操作；具体执行仍由你按文档用基础工具完成。\n"
            .to_string(),
    );

    let (indexed, plain): (Vec<&InjectableSkill>, Vec<&InjectableSkill>) = skills
        .iter()
        .partition(|s| s.domain.as_deref().is_some_and(|d| !d.trim().is_empty()));

    if !indexed.is_empty() {
        parts.push(render_skill_domain_index(&indexed));
    }
    for skill in plain {
        push_skill_line(&mut parts, skill);
    }
    parts.concat()
}

/// 领域索引：每个领域一行（领域名 / 数量 / 前几个技能名）。
///
/// **排序必须稳定**：领域按技能数降序、同数按名字，组内按 id 升序。绝不能按
/// `access_count`——那会把「模型最近读过哪些技能」编进前缀，每轮都可能变，
/// 前缀缓存当场失效。
fn render_skill_domain_index(skills: &[&InjectableSkill]) -> String {
    let mut groups: Vec<(String, Vec<&InjectableSkill>)> = Vec::new();
    for s in skills {
        let key = s
            .domain
            .as_deref()
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .unwrap_or("general")
            .to_string();
        match groups.iter_mut().find(|(name, _)| *name == key) {
            Some((_, list)) => list.push(*s),
            None => groups.push((key, vec![*s])),
        }
    }
    groups.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
    for (_, list) in groups.iter_mut() {
        list.sort_by(|a, b| a.id.cmp(&b.id));
    }

    let mut out = String::new();
    out.push_str(&format!(
        "\n技能包 {} 个、{} 个领域。下面每行只列该领域前 {} 个名字：名字够判断就直接\n\
         `call_skill`；判断不了、或这里没列到，用 `search_vfs` 按内容检索技能命名空间\n\
         ——这是索引不是全集，没列出来不代表没有。\n",
        skills.len(),
        groups.len(),
        SKILL_NAMES_PER_DOMAIN
    ));
    for (domain, list) in &groups {
        let shown: Vec<&str> = list
            .iter()
            .take(SKILL_NAMES_PER_DOMAIN)
            .map(|s| s.id.as_str())
            .collect();
        let tail = if list.len() > shown.len() {
            format!(" … 共 {}", list.len())
        } else {
            String::new()
        };
        out.push_str(&format!(
            "- {}（{}）：{}{}\n",
            domain,
            list.len(),
            shown.join(" / "),
            tail
        ));
    }
    out
}

/// 渲染一行技能清单条目：有描述用「id：描述」，无描述只列 id（不留「id：」空值）。
fn push_skill_line(parts: &mut Vec<String>, skill: &InjectableSkill) {
    let desc = skill.description.trim();
    if desc.is_empty() {
        parts.push(format!("- {}\n", skill.id));
    } else {
        parts.push(format!("- {}：{}\n", skill.id, desc));
    }
}

/// 把「当前待办」段插到**当前轮用户输入之前**（历史之后、当前输入之前）。
///
/// 位置由 ADR-004 的前缀缓存红线决定：待办清单每轮都可能变（模型每完成
/// 一步就重发整表），一旦落进 soul / 环境 / AGENTS.md / rules 那段**恒定前缀**，
/// 整段 prompt 缓存每轮失效（成本是每次请求全量重算）。
///
/// 插入点的判定依据是「**最后一条**是不是 user」，而不是「历史里最后一条 user
/// 在哪」——两者的差别在**唤醒轮**（后台任务/定时任务触发的自动轮）：那种轮
/// 次的消息链是「历史 + 无当前输入」，若按 `rposition(User)` 插到历史里最后
/// 一条 user 之前，会把该位置之后的整段历史**后移一位**，那一段 prompt 缓存
/// 当场失效（推理链/工具结果动辄数万 token）。
///
/// 因此：最后一条是 user（普通用户轮）→ 插在它之前；否则（唤醒轮 / 空会话）
/// → **追加到末尾**。末尾追加不动任何既有消息，缓存命中不受影响。
fn insert_todos_summary(messages: &mut Vec<Message>, summary: &str) {
    let insert_at = match messages.last() {
        Some(m) if m.role == MessageRole::User => messages.len() - 1,
        _ => messages.len(),
    };
    messages.insert(insert_at, Message::system(summary));
}

/// 渲染「当前环境」系统段：工作目录 + 相对路径解析口径（+ 异常警示）。
///
/// 措辞克制（这段进每次请求）：只讲模型会用到的两件事——基准在哪、
/// 相对路径优于绝对路径的理由。不重复工具描述里已说明的平台信息。
///
/// `warning` 来自 `WorkingDirectory::warning()`（绑定目录失效 / 无可用目录）：
/// 非 `None` 时**前置**在段首，让模型先看到「这不是你该反复试错的事，而该提醒
/// 用户」。它与 `working_directory` 来自**同一个** `WorkingDirectory` 值，
/// 因此「探测 AGENTS.md 的根」与「告诉模型的目录」不会分叉。
///
/// 无可用目录（`working_directory = None` + `warning = Some`）时只渲染警示——
/// 没有可给的路径，就不给「工作目录：\`\`」这种空 code span。
///
/// 纯函数（无 I/O、无状态），内容只依赖入参——工作目录在会话生命周期内不变，
/// 故同一会话每次请求渲染逐字节一致，不引起 prompt 缓存抖动。
fn render_environment(working_directory: Option<&str>, warning: Option<&str>) -> String {
    let mut text = String::from("## 当前环境\n");
    if let Some(warning) = warning {
        text.push_str(&format!("\n{warning}\n"));
    }
    if let Some(working_directory) = working_directory {
        text.push_str(&format!(
            "\n工作目录：`{working_directory}`\n\
             \n\
             所有相对路径（如 `src/main.rs`、`./docs`）都基于此目录解析——`read_file` / `glob` / \
             `grep` / `list_dir` / `execute_command`（未显式指定 cwd 时）同一口径。\
             **结论里优先写相对路径**：绝对路径会随会话永久落库，换机器或搬目录后即失效。\n"
        ));
    }
    text
}

/// 该消息是否承载指定调用的工具结果。
fn is_tool_result_of(sm: &StructuredMessage, call_id: &str) -> bool {
    sm.parts
        .iter()
        .any(|p| matches!(p, Part::ToolResult { tool_call_id, .. } if tool_call_id == call_id))
}

/// 该消息是否承载工具结果（不判 role——容忍旧数据的 role 漂移）。
fn has_tool_result(sm: &StructuredMessage) -> bool {
    sm.parts
        .iter()
        .any(|p| matches!(p, Part::ToolResult { .. }))
}

/// 合成「调用被中断」的工具结果（**仅请求视图**，不落库）。
///
/// 让模型看到「该调用发生过、被中断无结果」这一事实——比静默丢弃调用更接近真实
/// 语义（也避免模型凭空重试同一动作）。
fn synthetic_interrupted_result(sm: &StructuredMessage, call_id: &str) -> StructuredMessage {
    let mut out = StructuredMessage::system(sm.session_id.clone(), "");
    out.id = format!("synth-{call_id}");
    out.role = MessageRole::Tool;
    out.parts = vec![Part::ToolResult {
        tool_call_id: call_id.to_string(),
        content: "[结果] 工具调用被中断，未产生结果".to_string(),
        error: Some("调用被中断".to_string()),
        time: PartTime::default(),
    }];
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::types::TianyanUri;
    use crate::common::types::{
        DetailedTokenUsage, MessageRole, MessageTime, Part, PartTime, StructuredMessage,
    };
    use crate::common::types::{InjectableContext, InjectableSkill};

    /// 尾部段：空列表返回 `None`，调用方据此不产生空标题、不占 token。
    #[test]
    fn test_render_turn_memories_empty_is_none() {
        assert!(ContextAssembler::render_turn_memories(&[]).is_none());
    }

    /// 尾部段：条目压成单行并带列表符号；标题报**实际渲染条数**。
    #[test]
    fn test_render_turn_memories_renders_one_line_items() {
        let items = vec![
            TurnMemory {
                uri: TianyanUri::parse("tianyan://memory/facts/a").unwrap(),
                content: "第一行\n第二行".to_string(),
            },
            TurnMemory {
                uri: TianyanUri::parse("tianyan://memory/facts/b").unwrap(),
                content: "第二条".to_string(),
            },
        ];
        let text = ContextAssembler::render_turn_memories(&items).expect("非空列表必须渲染");
        assert!(text.starts_with("## 相关记忆（系统注入 · 2 条）"), "{text}");
        assert!(
            text.contains("- 第一行 第二行"),
            "条目内的换行必须压成单行：{text}"
        );
        assert!(text.contains("- 第二条"), "{text}");
        // 每轮都付 token 的段必须自己说明用途，否则模型会把它当成回答模板
        // （待办段踩过同一个坑：模型照着注入段在正文里复述清单）。
        assert!(text.contains("不要复述成建议清单"), "{text}");
    }

    /// 尾部段：总预算封顶，但至少渲染一条。
    ///
    /// 「至少一条」不是宽容而是必需：若预算紧到一条都渲染不出，调用方分不清
    /// 「本轮没命中」与「命中了但被预算裁掉」，零命中统计（ADR-062 §2.6）随即失真。
    #[test]
    fn test_render_turn_memories_caps_budget_but_keeps_first() {
        let long = "字".repeat(TURN_MEMORY_ITEM_CHARS);
        let items: Vec<TurnMemory> = (0..20)
            .map(|i| TurnMemory {
                uri: TianyanUri::parse(&format!("tianyan://memory/facts/{i}")).unwrap(),
                content: long.clone(),
            })
            .collect();
        let text = ContextAssembler::render_turn_memories(&items).expect("至少渲染一条");
        let rendered = text.lines().filter(|l| l.starts_with("- ")).count();
        assert!(rendered >= 1, "{text}");
        assert!(
            rendered < items.len(),
            "预算必须截断，实际渲染 {rendered} 条"
        );
        let first = text.lines().find(|l| l.starts_with("- ")).unwrap();
        assert!(
            first.chars().count() <= TURN_MEMORY_ITEM_CHARS + 4,
            "单条必须截断到上限（含列表符与省略号）：{first}"
        );
        // 标题报渲染数而不是候选数
        assert!(
            text.starts_with(&format!("## 相关记忆（系统注入 · {rendered} 条）")),
            "{text}"
        );
    }

    fn make_text_msg(
        id: &str,
        role: MessageRole,
        text: &str,
        session_id: &str,
    ) -> StructuredMessage {
        StructuredMessage {
            id: id.to_string(),
            parent_id: None,
            role,
            parts: vec![Part::Text {
                text: text.to_string(),
                time: PartTime::default(),
            }],
            tokens: DetailedTokenUsage::default(),
            cost: 0.0,
            model_id: None,
            time: MessageTime::default(),
            session_id: session_id.to_string(),
            finish: None,
            compression_marker: false,
        }
    }

    #[test]
    fn test_assemble_soul_and_user_message() {
        let injectable = InjectableContext {
            soul: "You are a helpful assistant.".to_string(),
            ..Default::default()
        };
        let sm = make_text_msg("msg_1", MessageRole::User, "Hello", "ses_1");
        let messages = ContextAssembler::assemble(&[sm], &injectable);
        assert_eq!(messages.len(), 2); // soul + user message
        assert_eq!(messages[0].role, MessageRole::System);
        assert_eq!(messages[0].content, "You are a helpful assistant.");
        assert_eq!(messages[1].role, MessageRole::User);
        assert_eq!(messages[1].content, "Hello");
    }

    #[test]
    fn test_assemble_with_history() {
        let injectable = InjectableContext::default();
        let sm1 = make_text_msg("msg_1", MessageRole::User, "Hi", "ses_1");
        let sm2 = make_text_msg("msg_2", MessageRole::User, "Hello again", "ses_1");
        let messages = ContextAssembler::assemble(&[sm1, sm2], &injectable);
        // 2 user messages in history (no injectable, so no system messages)
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, MessageRole::User);
        assert_eq!(messages[0].content, "Hi");
        assert_eq!(messages[1].content, "Hello again");
    }

    /// 领域索引：有 `domain` 的技能折叠成一行（领域 / 数量 / 名字），无 domain 的仍逐条列摘要。
    ///
    /// 判别力：把 `render_skills_section` 改回「只逐条列摘要」，本用例的
    /// 「索引行存在」「有领域的技能不再逐条出现」两条断言同时红。
    #[test]
    fn test_assemble_skill_domain_index_folds_packs() {
        let injectable = InjectableContext {
            skills: vec![
                InjectableSkill {
                    id: "godot-physics".to_string(),
                    description: "上帝物理".to_string(),
                    domain: Some("godot".to_string()),
                },
                InjectableSkill {
                    id: "godot-tilemap".to_string(),
                    description: "瓦片地图".to_string(),
                    domain: Some("godot".to_string()),
                },
                InjectableSkill {
                    id: "unity-physics".to_string(),
                    description: "Unity 物理".to_string(),
                    domain: Some("unity".to_string()),
                },
                InjectableSkill {
                    id: "planning".to_string(),
                    description: "拆步骤".to_string(),
                    domain: None,
                },
            ],
            ..Default::default()
        };
        let messages = ContextAssembler::assemble(&[], &injectable);
        let body = &messages[0].content;
        assert!(
            body.contains("- godot（2）：godot-physics / godot-tilemap"),
            "同领域应折叠成一行: {body}"
        );
        assert!(
            body.contains("- unity（1）：unity-physics"),
            "另一个领域单独一行: {body}"
        );
        // 无 domain 的存量技能仍逐条列摘要（能力不退化）
        assert!(
            body.contains("- planning：拆步骤"),
            "存量技能仍逐条: {body}"
        );
        // 有 domain 的**不再**逐条出现，否则索引白做
        assert!(
            !body.contains("- godot-physics：上帝物理"),
            "有领域的技能不该再逐条列: {body}"
        );
    }

    /// 超过每领域上限时给「… 共 N」，并明确提示「这是索引不是全集」。
    #[test]
    fn test_assemble_skill_index_truncates_and_hints() {
        let mut skills = Vec::new();
        for i in 0..12 {
            skills.push(InjectableSkill {
                id: format!("g{i:02}"),
                description: String::new(),
                domain: Some("godot".to_string()),
            });
        }
        let injectable = InjectableContext {
            skills,
            ..Default::default()
        };
        let messages = ContextAssembler::assemble(&[], &injectable);
        let body = &messages[0].content;
        assert!(body.contains("… 共 12"), "超出上限要给总数: {body}");
        assert!(body.contains("search_vfs"), "要给检索指路: {body}");
        assert!(!body.contains("g11"), "只列前 8 个，g11 不该出现: {body}");
    }

    /// 技能段：列出 `id：摘要`；摘要为空时只列 id（不留「id：」空值）。
    ///
    /// 判别力：删掉 assembler 里的技能段后本用例变红——而技能清单是「渐进式
    /// 披露」的发现环节，缺了它模型无从知道有哪些方法论可调。
    #[test]
    fn test_assemble_injects_skills_section() {
        let injectable = InjectableContext {
            skills: vec![
                InjectableSkill {
                    id: "planning".to_string(),
                    description: "把需求拆成可执行步骤".to_string(),
                    domain: None,
                },
                InjectableSkill {
                    id: "no-desc".to_string(),
                    description: "   ".to_string(),
                    domain: None,
                },
            ],
            ..Default::default()
        };
        let messages = ContextAssembler::assemble(&[], &injectable);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, MessageRole::System);
        let body = &messages[0].content;
        assert!(body.contains("## 可用技能"), "应有技能段标题: {body}");
        assert!(
            body.contains("- planning：把需求拆成可执行步骤"),
            "应列出 id + 摘要: {body}"
        );
        assert!(
            body.contains("- no-desc\n"),
            "摘要为空时只列 id，不留冒号空值: {body}"
        );
    }

    /// 没有技能时不得注入空段（空段会白占前缀、还会让模型以为「技能清单是空的」）。
    #[test]
    fn test_assemble_omits_skills_section_when_empty() {
        let injectable = InjectableContext::default();
        let messages = ContextAssembler::assemble(&[], &injectable);
        assert!(messages.is_empty(), "无技能且无其它注入时不应产生消息");
    }

    #[test]
    fn test_assemble_starts_from_last_compression_marker() {
        // 存储层返回完整链（含压缩点前历史）；组装层从最后一个压缩点开始：
        // 压缩点之前的原始消息不再发给 LLM，压缩点（摘要）本身包含在组装内。
        let injectable = InjectableContext::default();
        let pre1 = make_text_msg("pre_1", MessageRole::User, "早期消息 1", "ses_1");
        let pre2 = make_text_msg("pre_2", MessageRole::Assistant, "早期回复", "ses_1");
        let mut marker =
            make_text_msg("cmp_1", MessageRole::System, "[对话摘要] 早期摘要", "ses_1");
        marker.compression_marker = true;
        let post1 = make_text_msg("post_1", MessageRole::User, "近期消息", "ses_1");
        let post2 = make_text_msg("post_2", MessageRole::Assistant, "近期回复", "ses_1");

        let messages = ContextAssembler::assemble(&[pre1, pre2, marker, post1, post2], &injectable);
        // 组装从压缩点开始：摘要 + 近期消息（早期消息不发给 LLM）
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].content, "[对话摘要] 早期摘要");
        // 压缩点 user 锚定（DSH 式）：旧数据（system 角色）经转换层归一为 user
        assert_eq!(messages[0].role, MessageRole::User);
        assert_eq!(messages[1].content, "近期消息");
        assert_eq!(messages[2].content, "近期回复");
    }

    #[test]
    fn test_compression_marker_role_normalized_to_user() {
        // 两代数据（旧 system / 新 user）转换后一律为 user 锚定；
        // 非压缩点的普通 system 消息不受影响。
        let mut old_marker =
            make_text_msg("cmp_old", MessageRole::System, "[对话摘要] 旧", "ses_1");
        old_marker.compression_marker = true;
        let mut new_marker = make_text_msg("cmp_new", MessageRole::User, "[对话摘要] 新", "ses_1");
        new_marker.compression_marker = true;
        let notify = make_text_msg("sys_1", MessageRole::System, "通知", "ses_1");

        assert_eq!(
            ContextAssembler::structured_to_messages(&old_marker)[0].role,
            MessageRole::User,
            "旧数据（system 角色摘要）应归一为 user"
        );
        assert_eq!(
            ContextAssembler::structured_to_messages(&new_marker)[0].role,
            MessageRole::User,
            "新数据（user 角色摘要）保持 user"
        );
        assert_eq!(
            ContextAssembler::structured_to_messages(&notify)[0].role,
            MessageRole::System,
            "普通 system 消息不受归一影响"
        );
    }

    #[test]
    fn test_assemble_without_marker_includes_all() {
        // 无压缩点时从头组装（完整链全部发给 LLM）
        let injectable = InjectableContext::default();
        let sm1 = make_text_msg("msg_1", MessageRole::User, "Hi", "ses_1");
        let sm2 = make_text_msg("msg_2", MessageRole::Assistant, "Hello", "ses_1");
        let messages = ContextAssembler::assemble(&[sm1, sm2], &injectable);
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].content, "Hi");
        assert_eq!(messages[1].content, "Hello");
    }

    #[test]
    fn test_structured_to_messages_reasoning_with_tool_call() {
        let sm = StructuredMessage {
            id: "msg_1".to_string(),
            parent_id: None,
            role: MessageRole::Assistant,
            parts: vec![
                Part::Reasoning {
                    text: "I need to read the file first".to_string(),
                    time: PartTime::default(),
                },
                Part::ToolCall {
                    id: "call_1".to_string(),
                    name: "read_file".to_string(),
                    arguments: r#"{"path":"foo.rs"}"#.to_string(),
                    time: PartTime::default(),
                },
            ],
            tokens: DetailedTokenUsage::default(),
            cost: 0.0,
            model_id: None,
            time: MessageTime::default(),
            session_id: "ses_1".to_string(),
            finish: None,
            compression_marker: false,
        };
        let messages = ContextAssembler::structured_to_messages(&sm);
        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.role, MessageRole::Assistant);
        assert!(msg.tool_calls.is_some());
        assert!(msg.reasoning_content.is_some());
        assert_eq!(
            msg.reasoning_content.as_ref().unwrap(),
            "I need to read the file first"
        );
    }

    #[test]
    fn test_structured_to_messages_reasoning_without_tool_call_is_kept() {
        // 天演作为 agent 总是携带 tools 参数，DeepSeek 思考模型要求携带 tools
        // 的请求必须完整回传 reasoning_content（即使该轮未实际进行工具调用）——
        // 无 tool_call 的轮次也必须保留思考内容。
        let sm = StructuredMessage {
            id: "msg_1".to_string(),
            parent_id: None,
            role: MessageRole::Assistant,
            parts: vec![
                Part::Reasoning {
                    text: "The answer is 42".to_string(),
                    time: PartTime::default(),
                },
                Part::Text {
                    text: "42".to_string(),
                    time: PartTime::default(),
                },
            ],
            tokens: DetailedTokenUsage::default(),
            cost: 0.0,
            model_id: None,
            time: MessageTime::default(),
            session_id: "ses_1".to_string(),
            finish: None,
            compression_marker: false,
        };
        let messages = ContextAssembler::structured_to_messages(&sm);
        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.role, MessageRole::Assistant);
        assert_eq!(msg.content, "42");
        assert_eq!(msg.reasoning_content.as_deref(), Some("The answer is 42"));
        assert!(msg.tool_calls.is_none());
    }

    #[test]
    fn test_message_to_structured_roundtrip() {
        let msg = Message {
            role: MessageRole::Assistant,
            content: "Hello".to_string(),
            content_parts: None,
            tool_calls: None,
            tool_call_id: None,
            tool_duration_ms: None,
            tool_error: None,
            reasoning_content: None,
        };
        let sm = ContextAssembler::message_to_structured(&msg, "ses_1", None, None);
        assert_eq!(sm.role, MessageRole::Assistant);
        assert_eq!(sm.session_id, "ses_1");
        assert!(sm.parts.iter().any(|p| matches!(p, Part::Text { .. })));
    }

    #[test]
    fn test_assemble_with_rules_and_memories() {
        let injectable = InjectableContext {
            soul: "You are helpful.".to_string(),
            rules_and_experiences: vec!["Always read before writing.".to_string()],
            memories: vec!["User prefers Result style.".to_string()],
            ..Default::default()
        };
        let sm = make_text_msg("msg_1", MessageRole::User, "Test", "ses_1");
        let messages = ContextAssembler::assemble(&[sm], &injectable);
        // soul + (rules+memories merged) + user message
        assert_eq!(messages.len(), 3);
        assert_eq!(messages[0].role, MessageRole::System);
        assert!(messages[0].content.contains("helpful"));
        assert_eq!(messages[1].role, MessageRole::System);
        assert!(messages[1].content.contains("Always read"));
        assert!(messages[1].content.contains("Result style"));
        assert_eq!(messages[2].role, MessageRole::User);
        assert_eq!(messages[2].content, "Test");
    }

    #[test]
    fn test_assemble_injects_project_instructions_after_soul() {
        let injectable = InjectableContext {
            soul: "You are helpful.".to_string(),
            project_instructions: "项目规范：禁止使用 unsafe。".to_string(),
            rules_and_experiences: vec!["Always read before writing.".to_string()],
            ..Default::default()
        };
        let sm = make_text_msg("msg_1", MessageRole::User, "Test", "ses_1");
        let messages = ContextAssembler::assemble(&[sm], &injectable);
        // soul + project_instructions + (rules merged) + user message
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0].content, "You are helpful.");
        assert_eq!(messages[1].content, "项目规范：禁止使用 unsafe。");
        assert!(messages[2].content.contains("Always read"));
        assert_eq!(messages[3].role, MessageRole::User);
    }

    // ── 当前环境段（工作目录注入）─────────────────────────────────

    /// `render_environment` 的三个信息点必须都在：工作目录路径本身、
    /// 「相对路径基于此目录」的口径、「结论里优先写相对路径」的指引。
    ///
    /// 判别力：少任何一条，模型就回到「不知道基准」或「继续硬编码绝对路径」。
    #[test]
    fn test_render_environment_contains_path_and_relative_guidance() {
        let text = render_environment(Some("F:\\work\\git\\tianyan"), None);

        assert!(
            text.starts_with("## 当前环境"),
            "环境段标题固定（便于模型识别与人工排查）：{text}"
        );
        assert!(
            text.contains("F:\\work\\git\\tianyan"),
            "必须给出工作目录本身：{text}"
        );
        assert!(
            text.contains("相对路径") && text.contains("都基于此目录解析"),
            "必须说明相对路径以该目录为基准：{text}"
        );
        assert!(
            text.contains("优先写相对路径"),
            "必须给出「结论写相对路径」的指引（绝对路径落库后换机即失效）：{text}"
        );
        // 相对路径口径覆盖模型实际会用到的读取/搜索/命令类工具
        for tool in ["read_file", "glob", "grep", "list_dir", "execute_command"] {
            assert!(text.contains(tool), "口径须点名 {tool}：{text}");
        }
        // 克制：平台/shell 细节由工具描述承担，不在这里重复（每轮都在前缀里）
        for noise in ["PowerShell", "pwsh", "bash", "cmd.exe", "Windows", "Linux"] {
            assert!(
                !text.contains(noise),
                "环境段不应重复平台信息（出现 {noise}）：{text}"
            );
        }
        // 正常态（无警示）不得出现 ⚠️：这段每轮都在前缀里，噪声会稀释真警示
        assert!(!text.contains("⚠️"), "正常态不应有警示：{text}");
        // 逐字节确定：同入参同输出（前缀缓存依赖这一点）
        assert_eq!(
            render_environment(Some("F:\\work\\git\\tianyan"), None),
            text,
            "渲染必须是纯函数（前缀稳定性）"
        );
        // 与「引入警示前」逐字节一致：这段进每次请求，任何空白改动都会让存量
        // 会话的 prompt 前缀缓存整体失效（成本是每次请求全量重算）。
        assert_eq!(
            text,
            "## 当前环境\n\n工作目录：`F:\\work\\git\\tianyan`\n\n所有相对路径（如 `src/main.rs`、\
             `./docs`）都基于此目录解析——`read_file` / `glob` / `grep` / `list_dir` / \
             `execute_command`（未显式指定 cwd 时）同一口径。**结论里优先写相对路径**：\
             绝对路径会随会话永久落库，换机器或搬目录后即失效。\n",
            "正常态环境段必须与引入警示前的渲染逐字节一致（存量会话前缀缓存）"
        );
    }

    // ── 工作目录异常警示（L3：环境段如实反映状态）───────────────────

    /// 绑定目录失效 + 已回退到默认：警示在前、两个路径都在（失效的 + 兜底的）。
    ///
    /// 判别力：把警示塞在段尾或只给一个路径时，模型很可能只读到「工作目录：X」
    /// 就继续在 X 里写（X 已被删），或只看到警示却不知道现在该在哪儿干活。
    #[test]
    fn test_render_environment_with_bound_invalid_warning() {
        let warning = "⚠️ 本会话绑定的工作目录 `D:\\gone` 已不存在（可能被删除、移动或未挂载），\
                       已回退到全局默认工作目录。";
        let text = render_environment(Some("F:\\workspace"), Some(warning));

        assert!(text.starts_with("## 当前环境"), "{text}");
        let warn_pos = text.find("⚠️").expect("警示必须在环境段里");
        let wd_pos = text
            .find("工作目录：`F:\\workspace`")
            .expect("仍要给出兜底目录");
        assert!(
            warn_pos < wd_pos,
            "警示必须前置（先看到事实，再看到现在在哪儿）：{text}"
        );
        assert!(text.contains("D:\\gone"), "必须指名失效的绑定目录：{text}");
        assert!(
            text.contains("F:\\workspace"),
            "必须给出实际生效的兜底目录：{text}"
        );
        // 兜底目录仍然带着相对路径口径（模型要在这里继续干活）
        assert!(text.contains("都基于此目录解析"), "{text}");
    }

    /// 无任何可用目录：只渲染警示，不渲染空的工作目录行。
    #[test]
    fn test_render_environment_unavailable_has_no_path_line() {
        let warning = "⚠️ 没有可用工作目录，相对路径操作将失败。请让用户为该会话绑定工作区。";
        let text = render_environment(None, Some(warning));

        assert!(text.starts_with("## 当前环境"), "{text}");
        assert!(text.contains("⚠️"), "{text}");
        assert!(text.contains("请让用户为该会话绑定工作区"), "{text}");
        assert!(
            !text.contains("工作目录：`"),
            "无可用目录时不得渲染空的工作目录行（空 code span 只会误导）：{text}"
        );
        assert!(
            !text.contains("都基于此目录解析"),
            "没有基准就别说「基于此目录」：{text}"
        );
    }

    /// **核心契约**：注入顺序 = soul → 当前环境 → AGENTS.md → rules+memories。
    ///
    /// 环境段必须排在 AGENTS.md 之前：AGENTS.md 里的相对路径（如
    /// `docs/architecture/decisions/`）要先有基准才可解析。
    #[test]
    fn test_assemble_order_soul_environment_agents_then_rules() {
        let workdir = "F:\\work\\git\\tianyan";
        let injectable = InjectableContext {
            soul: "SOUL-人格".to_string(),
            working_directory: Some(workdir.to_string()),
            project_instructions: "AGENTS-MD-项目规范".to_string(),
            rules_and_experiences: vec!["RULE-先读后写".to_string()],
            memories: vec!["MEMORY-用户偏好 Rust".to_string()],
            ..Default::default()
        };
        let sm = make_text_msg("msg_1", MessageRole::User, "用户输入", "ses_1");
        let messages = ContextAssembler::assemble(&[sm], &injectable);

        assert_eq!(
            messages.len(),
            5,
            "soul + 环境 + AGENTS.md + rules/memories + 用户消息：{messages:?}"
        );
        assert_eq!(messages[0].content, "SOUL-人格");
        assert!(
            messages[1].content.starts_with("## 当前环境") && messages[1].content.contains(workdir),
            "第 2 段必须是当前环境（soul 之后、AGENTS.md 之前）：{}",
            messages[1].content
        );
        assert_eq!(
            messages[2].content, "AGENTS-MD-项目规范",
            "AGENTS.md 紧跟环境段"
        );
        assert!(
            messages[3].content.contains("RULE-先读后写")
                && messages[3].content.contains("MEMORY-用户偏好 Rust"),
            "rules+memories 合并为最后一条 system 段：{}",
            messages[3].content
        );
        assert_eq!(messages[4].role, MessageRole::User);
        assert_eq!(messages[4].content, "用户输入");
        for (i, m) in messages[..4].iter().enumerate() {
            assert_eq!(m.role, MessageRole::System, "第 {i} 段应为 system");
        }
    }

    /// 未绑定工作目录（`None`）→ 不出现环境段，其余段顺序不变。
    ///
    /// 环境段缺席是「整段不注入」而不是「留一条空 system」——不占 token，
    /// 也不改变后面各段的相对次序。
    #[test]
    fn test_assemble_without_working_directory_skips_environment() {
        let injectable = InjectableContext {
            soul: "SOUL-人格".to_string(),
            working_directory: None,
            project_instructions: "AGENTS-MD-项目规范".to_string(),
            rules_and_experiences: vec!["RULE-先读后写".to_string()],
            memories: vec!["MEMORY-用户偏好 Rust".to_string()],
            ..Default::default()
        };
        let sm = make_text_msg("msg_1", MessageRole::User, "用户输入", "ses_1");
        let messages = ContextAssembler::assemble(&[sm], &injectable);

        assert_eq!(
            messages.len(),
            4,
            "soul + AGENTS.md + rules/memories + 用户消息（无环境段）：{messages:?}"
        );
        assert!(
            !messages.iter().any(|m| m.content.contains("## 当前环境")),
            "未绑定工作目录时不得注入环境段"
        );
        assert_eq!(messages[0].content, "SOUL-人格");
        assert_eq!(messages[1].content, "AGENTS-MD-项目规范");
        assert!(messages[2].content.contains("RULE-先读后写"));
        assert_eq!(messages[3].role, MessageRole::User);
    }

    /// 空串工作目录（历史数据 / 绑定异常）同样不注入——渲染出来会是个空 code span，
    /// 不如不给；行为与 `None` 一致。
    #[test]
    fn test_assemble_empty_working_directory_skips_environment() {
        let injectable = InjectableContext {
            soul: "SOUL-人格".to_string(),
            working_directory: Some(String::new()),
            ..Default::default()
        };
        let messages = ContextAssembler::assemble(&[], &injectable);
        assert_eq!(messages.len(), 1, "只有 soul：{messages:?}");
        assert!(!messages[0].content.contains("## 当前环境"));
    }

    /// 无可用工作目录但有警示 → 环境段**仍要注入**（且只有警示）。
    ///
    /// 判别力：注入条件若只看 `working_directory`，警示永远发不出去——模型在
    /// 「没有基准」的会话里既不知道基准，也不知道该提醒用户，只能瞎试。
    #[test]
    fn test_assemble_injects_warning_without_working_directory() {
        let warning = "⚠️ 没有可用工作目录，相对路径操作将失败。请让用户为该会话绑定工作区。";
        let injectable = InjectableContext {
            soul: "SOUL-人格".to_string(),
            working_directory: None,
            working_directory_warning: Some(warning.to_string()),
            project_instructions: "AGENTS-MD-项目规范".to_string(),
            ..Default::default()
        };
        let messages = ContextAssembler::assemble(&[], &injectable);

        assert_eq!(
            messages.len(),
            3,
            "soul + 环境(仅警示) + AGENTS.md：{messages:?}"
        );
        assert!(
            messages[1].content.starts_with("## 当前环境") && messages[1].content.contains("⚠️"),
            "第 2 段必须是环境警示：{}",
            messages[1].content
        );
        assert_eq!(messages[2].content, "AGENTS-MD-项目规范");
    }

    #[test]
    fn test_structured_to_messages_tool_result() {
        let sm = StructuredMessage {
            id: "msg_tool".to_string(),
            parent_id: None,
            role: MessageRole::Tool,
            parts: vec![Part::ToolResult {
                tool_call_id: "call_1".to_string(),
                content: r#"{"result":"ok"}"#.to_string(),
                error: None,
                time: PartTime::default(),
            }],
            tokens: DetailedTokenUsage::default(),
            cost: 0.0,
            model_id: None,
            time: MessageTime::default(),
            session_id: "ses_1".to_string(),
            finish: None,
            compression_marker: false,
        };
        let messages = ContextAssembler::structured_to_messages(&sm);
        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.role, MessageRole::Tool);
        assert_eq!(msg.tool_call_id.as_ref().unwrap(), "call_1");
    }

    #[test]
    fn test_empty_injectable_skips_system_messages() {
        let injectable = InjectableContext::default();
        let sm1 = make_text_msg("msg_1", MessageRole::User, "Hi", "ses_1");
        let sm2 = make_text_msg("msg_2", MessageRole::User, "Hello", "ses_1");
        let messages = ContextAssembler::assemble(&[sm1, sm2], &injectable);
        // Only user messages, no system messages
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0].role, MessageRole::User);
        assert_eq!(messages[1].role, MessageRole::User);
    }

    #[test]
    fn test_assemble_soul_only() {
        let injectable = InjectableContext {
            soul: "You are helpful.".to_string(),
            ..Default::default()
        };
        let messages = ContextAssembler::assemble(&[], &injectable);
        // Only soul, no messages to append
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, MessageRole::System);
    }

    #[test]
    fn test_message_to_structured_tool_role_creates_tool_result_part() {
        let msg = Message {
            role: MessageRole::Tool,
            content: r#"{"result":"ok"}"#.to_string(),
            content_parts: None,
            tool_calls: None,
            tool_call_id: Some("call_1".to_string()),
            tool_duration_ms: None,
            tool_error: None,
            reasoning_content: None,
        };
        let sm = ContextAssembler::message_to_structured(&msg, "ses_1", None, None);
        assert_eq!(sm.role, MessageRole::Tool);
        assert_eq!(sm.parts.len(), 1);
        match &sm.parts[0] {
            Part::ToolResult {
                tool_call_id,
                content,
                ..
            } => {
                assert_eq!(tool_call_id, "call_1");
                assert_eq!(content, r#"{"result":"ok"}"#);
            }
            _ => panic!("expected ToolResult part"),
        }
    }

    #[test]
    fn test_structured_to_messages_user_with_image_replays_parts() {
        let sm = StructuredMessage {
            id: "msg_img".to_string(),
            parent_id: None,
            role: MessageRole::User,
            parts: vec![
                Part::Text {
                    text: "看这张图".to_string(),
                    time: PartTime::default(),
                },
                Part::Image {
                    url: "data:image/png;base64,AAAA".to_string(),
                    time: PartTime::default(),
                },
            ],
            tokens: DetailedTokenUsage::default(),
            cost: 0.0,
            model_id: None,
            time: MessageTime::default(),
            session_id: "ses_1".to_string(),
            finish: None,
            compression_marker: false,
        };
        let messages = ContextAssembler::structured_to_messages(&sm);
        assert_eq!(messages.len(), 1, "文本+图片应合并为一条用户消息");
        let msg = &messages[0];
        assert_eq!(msg.content, "看这张图");
        assert_eq!(msg.image_urls(), vec!["data:image/png;base64,AAAA"]);
    }

    // ── ADR-050：tool 结果携带图片（组装期按引用加载）──────────────────

    /// 造一条 tool 结果消息（原文为 `view_image` 的返回 JSON）。
    fn tool_result_msg(sid: &str, call_id: &str, content: &str) -> StructuredMessage {
        let mut sm = StructuredMessage::user(sid, "");
        sm.role = MessageRole::Tool;
        sm.parts = vec![Part::ToolResult {
            tool_call_id: call_id.to_string(),
            content: content.to_string(),
            error: None,
            time: PartTime::default(),
        }];
        sm
    }

    /// **判别测试（ADR-050 修订，2026-11-15）**：历史 tool 结果里的图片引用
    /// **不再**在组装期加载为 data URL——即使副本就在磁盘上、格式也合法。
    ///
    /// 图片字节只在该结果**产生的那一轮**由 agent loop 附加
    /// （`SessionImages::hydrate`）。反向注入验证：把 `structured_to_messages`
    /// 的 Tool 分支改回"按引用加载图"，本测试必须变红。
    #[test]
    fn test_structured_to_messages_tool_result_image_reference_is_plain_text() {
        let dir = tempfile::tempdir().unwrap();
        let images_dir = dir.path().join(crate::executor::image::SESSION_IMAGES_DIR);
        std::fs::create_dir_all(&images_dir).unwrap();
        std::fs::write(images_dir.join("x.png"), b"\x89PNG\r\n\x1A\nrest").unwrap();

        let content = r#"{"image":"session_images/x.png","sha256":"abc","mime":"image/png"}"#;
        let sm = tool_result_msg("ses_1", "call_1", content);
        let messages = ContextAssembler::structured_to_messages(&sm);

        assert_eq!(messages.len(), 1);
        let msg = &messages[0];
        assert_eq!(msg.role, MessageRole::Tool);
        assert_eq!(msg.tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(
            msg.content, content,
            "引用原文原样保留——模型仍知道这里曾有张图、可以 view_image 重看"
        );
        assert!(
            msg.content_parts.is_none(),
            "历史 tool 图片不得随请求重发：base64 字节会逐轮累积（实测 134 张 = 48 MB → HTTP 413）"
        );
        assert!(msg.image_urls().is_empty());
    }

    /// 引用指向不存在的副本也不加载、不报错（best effort 的旧语义现在退化为
    /// "一律不加载"，但绝不能因引用本身而 panic 或改变原文）。
    #[test]
    fn test_structured_to_messages_tool_result_missing_copy_is_text() {
        let content = r#"{"image":"session_images/missing.png"}"#;
        let sm = tool_result_msg("ses_1", "call_1", content);
        let messages = ContextAssembler::structured_to_messages(&sm);
        assert_eq!(messages.len(), 1);
        assert!(messages[0].content_parts.is_none());
        assert_eq!(messages[0].content, content);
    }

    #[test]
    fn test_message_to_structured_user_with_images_creates_image_part() {
        let msg =
            Message::user_with_images("看这张图", vec!["data:image/png;base64,AAAA".to_string()]);
        let sm = ContextAssembler::message_to_structured(&msg, "ses_1", None, None);
        let images: Vec<&String> = sm
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::Image { url, .. } => Some(url),
                _ => None,
            })
            .collect();
        assert_eq!(images, vec!["data:image/png;base64,AAAA"]);
    }

    #[test]
    fn test_message_to_structured_plain_user_no_image_part() {
        let msg = Message::user("hello");
        let sm = ContextAssembler::message_to_structured(&msg, "ses_1", None, None);
        assert!(
            !sm.parts.iter().any(|p| matches!(p, Part::Image { .. })),
            "纯文本消息不应产生 Image part"
        );
    }

    // ── ADR-043：工具对连续性规范化（组装视图）───────────────────────

    /// 带工具调用的 assistant 消息。
    fn assistant_with_call(sid: &str, call_id: &str, text: &str) -> StructuredMessage {
        let mut sm = StructuredMessage::assistant(sid, text);
        sm.parts.push(Part::ToolCall {
            id: call_id.to_string(),
            name: "execute_command".to_string(),
            arguments: "{}".to_string(),
            time: PartTime::default(),
        });
        sm
    }

    /// role = Tool 的工具结果消息。
    fn tool_result(sid: &str, call_id: &str, text: &str) -> StructuredMessage {
        let mut sm = StructuredMessage::user(sid, "");
        sm.role = MessageRole::Tool;
        sm.parts = vec![Part::ToolResult {
            tool_call_id: call_id.to_string(),
            content: text.to_string(),
            error: None,
            time: PartTime::default(),
        }];
        sm
    }

    fn normalize(chain: &[StructuredMessage]) -> Vec<StructuredMessage> {
        ContextAssembler::normalize_tool_pairs(chain)
            .into_iter()
            .map(|sm| sm.into_owned())
            .collect()
    }

    /// 规范化后的**传输层**序列必须同时满足上游两个方向的硬约束：
    /// 1. 前向：`assistant(tool_calls)` 后紧邻 Tool 消息；
    /// 2. 反向：每条 Tool 的 `tool_call_id` 必须属于**紧邻其前**那条 assistant 的
    ///    `tool_calls`（否则报 `Messages with role 'tool' must be a response to a
    ///    preceding message with 'tool_calls'`）。
    ///
    /// 反向断言是 ADR-043 修订补的判别力：此前只查前向，于是「删掉悬空调用、
    /// 补一条无人认领的合成结果」被测试当成期望固化下来，严格上游一路 400。
    fn assert_messages_wellformed(msgs: &[Message]) {
        for (i, m) in msgs.iter().enumerate() {
            if m.role == MessageRole::Assistant
                && m.tool_calls.as_ref().is_some_and(|c| !c.is_empty())
            {
                let next = msgs.get(i + 1).expect("tool_calls 之后必须有消息");
                assert_eq!(
                    next.role,
                    MessageRole::Tool,
                    "assistant(tool_calls) 后必须紧跟 tool 消息（上游硬要求）：{msgs:?}"
                );
            }
        }
        for (i, m) in msgs.iter().enumerate() {
            if m.role != MessageRole::Tool {
                continue;
            }
            let call_id = m.tool_call_id.as_deref().unwrap_or_default();
            // 同一次调用的多个结果连续排列，向前跳过同组 tool 消息找发起方
            let owner = msgs[..i]
                .iter()
                .rev()
                .find(|prev| prev.role != MessageRole::Tool)
                .and_then(|prev| prev.tool_calls.as_ref())
                .is_some_and(|calls| calls.iter().any(|c| c.id == call_id));
            assert!(
                owner,
                "tool 消息的 tool_call_id 必须对应前置 assistant 的调用（上游硬要求）：{msgs:?}"
            );
        }
    }

    fn assert_pairs_wellformed(chain: &[StructuredMessage]) {
        let msgs: Vec<Message> = ContextAssembler::normalize_tool_pairs(chain)
            .iter()
            .flat_map(|sm| ContextAssembler::structured_to_messages(sm.as_ref()))
            .collect();
        assert_messages_wellformed(&msgs);
    }

    /// 判别力自检：断言必须能抓住「孤立 tool」——否则测试会把错误形态当成期望。
    #[test]
    #[should_panic(expected = "tool 消息的 tool_call_id 必须对应前置 assistant 的调用")]
    fn test_wellformed_assertion_rejects_orphan_tool() {
        // 模拟旧行为：悬空调用被删（assistant 上已无 tool_calls），只剩合成结果
        let assistant = Message::assistant("");
        let orphan = Message::tool("c1", "[结果] 工具调用被中断，未产生结果");
        assert_messages_wellformed(&[assistant, orphan]);
    }

    /// 形态 A：通知（system）插在调用与结果之间 → 结果提前，通知后移。
    #[test]
    fn test_normalize_moves_inserted_notice_after_result() {
        let chain = vec![
            assistant_with_call("s1", "c1", "跑命令"),
            StructuredMessage::system("s1", "[后台服务就绪] node ..."),
            tool_result("s1", "c1", "exit_code=0"),
        ];
        assert_pairs_wellformed(&chain);
        let out = normalize(&chain);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0].role, MessageRole::Assistant);
        assert_eq!(out[1].role, MessageRole::Tool, "结果提前到调用之后");
        assert_eq!(out[2].role, MessageRole::System, "插队的通知后移到结果之后");
        assert!(
            is_tool_result_of(&out[1], "c1"),
            "提前的必须是同一次调用的结果"
        );
    }

    /// 形态 B：中断残留（调用悬空）→ 丢弃调用 + 补合成结果（模型可见事实）。
    #[test]
    fn test_normalize_synthesizes_result_for_dangling_call() {
        let chain = vec![
            assistant_with_call("s1", "c1", "跑命令"),
            StructuredMessage::user("s1", "怎么中断了？继续"),
        ];
        assert_pairs_wellformed(&chain);
        let out = normalize(&chain);
        assert_eq!(out.len(), 3, "补一条合成结果");
        assert_eq!(out[0].role, MessageRole::Assistant);
        assert!(
            out[0]
                .parts
                .iter()
                .any(|p| matches!(p, Part::ToolCall { id, .. } if id == "c1")),
            "悬空调用必须保留（删掉会让合成结果变成没有宿主的孤立 tool）"
        );
        assert!(out[0]
            .parts
            .iter()
            .any(|p| matches!(p, Part::Text { text, .. } if text.contains("跑命令"))));
        assert_eq!(out[1].role, MessageRole::Tool);
        assert!(is_tool_result_of(&out[1], "c1"));
        assert_eq!(out[2].role, MessageRole::User, "用户消息顺序不变");
    }

    /// **回归（ADR-043 修订）**：悬空调用必须与合成结果成对保留——删调用会让合成
    /// 结果变成孤立 tool，严格上游（opencode→DeepSeek 实测）报
    /// `Messages with role 'tool' must be a response to a preceding message with
    /// 'tool_calls'`，且该会话此后每次请求都 400。
    #[test]
    fn test_normalize_dangling_call_stays_paired_with_synthetic_result() {
        let chain = vec![
            StructuredMessage::user("s1", "u0"),
            assistant_with_call("s1", "c1", "跑命令"),
            StructuredMessage::user("s1", "中断了，继续"),
        ];
        let out = normalize(&chain);
        let assistant = out
            .iter()
            .find(|sm| sm.role == MessageRole::Assistant)
            .expect("assistant 应保留");
        let calls: Vec<&str> = assistant
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::ToolCall { id, .. } => Some(id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(calls, vec!["c1"], "悬空调用不得从 assistant 上删除");

        let msgs: Vec<Message> = out
            .iter()
            .flat_map(ContextAssembler::structured_to_messages)
            .collect();
        assert_messages_wellformed(&msgs);
        assert!(
            msgs.iter()
                .any(|m| m.role == MessageRole::Tool && m.tool_call_id.as_deref() == Some("c1")),
            "合成结果必须带原调用的 tool_call_id"
        );
    }

    /// 孤立工具结果（无任何调用认领）→ 丢弃（否则同样触发上游 400）。
    #[test]
    fn test_normalize_drops_orphan_tool_result() {
        let chain = vec![
            tool_result("s1", "c1", "孤儿结果"),
            StructuredMessage::user("s1", "继续"),
        ];
        assert_pairs_wellformed(&chain);
        let out = normalize(&chain);
        assert_eq!(out.len(), 1, "孤立结果被丢弃");
        assert_eq!(out[0].role, MessageRole::User);
    }

    /// 一次调用多个工具、部分有结果 → 有结果的保留并提前，悬空的补合成结果。
    #[test]
    fn test_normalize_partial_calls() {
        let mut assistant = assistant_with_call("s1", "c1", "并行两个");
        assistant.parts.push(Part::ToolCall {
            id: "c2".to_string(),
            name: "read_file".to_string(),
            arguments: "{}".to_string(),
            time: PartTime::default(),
        });
        let chain = vec![
            assistant,
            tool_result("s1", "c1", "第一个结果"),
            StructuredMessage::user("s1", "接着来"),
        ];
        assert_pairs_wellformed(&chain);
        let out = normalize(&chain);
        assert_eq!(out.len(), 4, "assistant + 已有结果 + 合成结果 + 用户消息");
        let calls: Vec<String> = out[0]
            .parts
            .iter()
            .filter_map(|p| match p {
                Part::ToolCall { id, .. } => Some(id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            calls,
            vec!["c1", "c2"],
            "悬空调用同样保留（只补结果、不删调用）"
        );
        assert!(is_tool_result_of(&out[1], "c1"));
        assert!(is_tool_result_of(&out[2], "c2"), "悬空调用补合成结果");
        assert_eq!(out[3].role, MessageRole::User);
    }

    /// 规范链不受影响（幂等：对规范化结果再跑一次结果相同）。
    #[test]
    fn test_normalize_keeps_wellformed_chain_and_is_idempotent() {
        let chain = vec![
            StructuredMessage::user("s1", "问题"),
            assistant_with_call("s1", "c1", "跑命令"),
            tool_result("s1", "c1", "ok"),
            StructuredMessage::system("s1", "通知"),
        ];
        let out = normalize(&chain);
        assert_eq!(out.len(), chain.len(), "规范链不被增删");
        for (a, b) in out.iter().zip(chain.iter()) {
            assert_eq!(a.role, b.role);
            assert_eq!(a.id, b.id, "原链消息顺序不变");
        }
        let again = normalize(&out);
        assert_eq!(again.len(), out.len());
        for (a, b) in again.iter().zip(out.iter()) {
            assert_eq!(a.id, b.id, "二次规范化结果一致（幂等）");
        }
    }

    /// 端到端：`assemble` 产出的序列在任意断裂链下都满足工具对连续性。
    #[test]
    fn test_assemble_never_breaks_tool_pairs() {
        let chain = vec![
            StructuredMessage::user("s1", "u0"),
            assistant_with_call("s1", "c1", "a1"),
            StructuredMessage::system("s1", "[后台服务就绪] 插队通知"),
            tool_result("s1", "c1", "r1"),
            assistant_with_call("s1", "c2", "a2"),
            StructuredMessage::user("s1", "u3（中断后新消息）"),
        ];
        let msgs = ContextAssembler::assemble(&chain, &InjectableContext::default());
        assert_messages_wellformed(&msgs);
    }

    // ── P0：待办清单注入（位置 = 最后一条 user 之前，绝不进系统前缀）─────────

    /// 「soul + 环境 + AGENTS.md + rules/memories」这套完整前缀 + 一轮历史 +
    /// 当前用户输入（ADR-004 的典型请求形状）。
    fn full_prefix_injectable() -> InjectableContext {
        InjectableContext {
            soul: "SOUL-人格".to_string(),
            working_directory: Some("F:\\work\\git\\tianyan".to_string()),
            project_instructions: "AGENTS-MD-项目规范".to_string(),
            rules_and_experiences: vec!["RULE-先读后写".to_string()],
            memories: vec!["MEMORY-用户偏好 Rust".to_string()],
            ..Default::default()
        }
    }

    /// **核心契约**：待办段落在最后一条 user 消息**之前**，且**不在前缀段内**。
    ///
    /// 判别力（用索引断言，不看措辞）：
    /// - 前缀段 = 开头的连续 system 消息（soul/环境/AGENTS.md/rules）；
    ///   待办若落进去，prompt 缓存每轮整体失效（ADR-004 红线）。
    /// - 待办若排到当前用户消息**之后**，模型读到的就是「上一轮的清单」，
    ///   等于没注入（「做着做着就忘了」仍在）。
    #[test]
    fn test_assemble_injects_todos_before_last_user_message_not_in_prefix() {
        let injectable = full_prefix_injectable();
        let chain = vec![
            StructuredMessage::user("s1", "历史用户消息"),
            StructuredMessage::assistant("s1", "历史助手回复"),
            StructuredMessage::user("s1", "当前用户消息"),
        ];
        let todos = "## 当前待办（1 项，进行中 0）\n- [ ] 待办甲\n完成一步就重发整表并把它标 completed——不要等最后一起标。\n";

        let msgs = ContextAssembler::assemble_with(&chain, &injectable, Some(todos));

        let todos_idx = msgs
            .iter()
            .position(|m| m.content == todos)
            .expect("待办段必须被注入");
        let last_user_idx = msgs
            .iter()
            .rposition(|m| m.role == MessageRole::User)
            .expect("链上必有 user 消息");
        assert_eq!(
            todos_idx,
            last_user_idx - 1,
            "待办段必须紧贴最后一条 user 消息之前：{msgs:?}"
        );
        assert_eq!(msgs[last_user_idx].content, "当前用户消息");

        // 前缀段 = 从 0 开始的连续 system 消息；待办不在其中
        let prefix_len = msgs
            .iter()
            .position(|m| m.role != MessageRole::System)
            .unwrap_or(msgs.len());
        assert!(
            todos_idx >= prefix_len,
            "待办段不得进入系统前缀段（prefix_len={prefix_len}, todos_idx={todos_idx}）：{msgs:?}"
        );
        // 前缀段的四段内容一字不多：soul / 环境 / AGENTS.md / rules+memories
        assert_eq!(
            prefix_len, 4,
            "前缀段只应有 soul/环境/AGENTS/rules：{msgs:?}"
        );
        assert!(msgs[0].content.starts_with("SOUL-人格"));
        assert!(msgs[1].content.starts_with("## 当前环境"));
        assert_eq!(msgs[2].content, "AGENTS-MD-项目规范");
        assert!(msgs[3].content.contains("RULE-先读后写"));

        // 历史顺序不被待办段打乱
        assert_eq!(msgs[prefix_len].content, "历史用户消息");
        assert_eq!(msgs[prefix_len + 1].content, "历史助手回复");
    }

    /// 待办段**不进前缀**的第二个判别：前缀段逐字节与「无待办」时一致
    /// （缓存命中的前提）。
    #[test]
    fn test_assemble_todos_summary_leaves_prefix_byte_identical() {
        let injectable = full_prefix_injectable();
        let chain = vec![StructuredMessage::user("s1", "当前用户消息")];
        let without = ContextAssembler::assemble_with(&chain, &injectable, None);
        let with_todos = ContextAssembler::assemble_with(
            &chain,
            &injectable,
            Some("## 当前待办（1 项，进行中 0）\n- [ ] 甲\n尾行\n"),
        );
        assert_eq!(
            with_todos.len(),
            without.len() + 1,
            "只多一条待办 system 消息：{with_todos:?}"
        );
        // 前缀段的每一条（含索引）逐字节一致
        for (i, m) in without.iter().enumerate() {
            let matched = with_todos
                .iter()
                .position(|w| w.role == m.role && w.content == m.content);
            assert_eq!(
                matched,
                Some(if i >= 4 { i + 1 } else { i }),
                "第 {i} 条消息在前缀/历史的相对位置不得漂移"
            );
        }
    }

    /// `todos_summary = None` / 空串 → 不插入任何消息（与改动前逐条一致）。
    #[test]
    fn test_assemble_without_todos_inserts_nothing() {
        let injectable = full_prefix_injectable();
        let chain = vec![
            StructuredMessage::user("s1", "问题"),
            StructuredMessage::assistant("s1", "回答"),
        ];
        let baseline = ContextAssembler::assemble(&chain, &injectable);
        for empty in [None, Some("")] {
            let msgs = ContextAssembler::assemble_with(&chain, &injectable, empty);
            assert_eq!(msgs.len(), baseline.len(), "无待办不得插入消息：{msgs:?}");
            for (a, b) in msgs.iter().zip(baseline.iter()) {
                assert_eq!((&a.role, &a.content), (&b.role, &b.content));
            }
        }
    }

    /// 链上没有 user 消息（唤起轮历史全是 system）→ 追加到末尾，绝不丢弃待办。
    #[test]
    fn test_assemble_todos_appended_when_no_user_message() {
        let chain = vec![StructuredMessage::system("s1", "后台任务完成通知")];
        let todos = "## 当前待办（1 项，进行中 0）\n- [ ] 甲\n尾行\n";
        let msgs =
            ContextAssembler::assemble_with(&chain, &InjectableContext::default(), Some(todos));
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[1].content, todos);
    }

    /// 唤醒轮（历史里有 user，但**最后一条**是 assistant/通知）：待办必须追加到
    /// 末尾，不得插到「历史里最后一条 user」之前——那会把该位置之后的整段历史
    /// 后移一位，让那一段 prompt 缓存当场失效（推理链/工具结果动辄数万 token）。
    ///
    /// 这是区分「插在当前输入之前」与「插在历史最后一条 user 之前」的关键用例。
    #[test]
    fn test_assemble_todos_appended_in_wake_turn_not_inserted_into_history() {
        let chain = vec![
            StructuredMessage::user("s1", "历史用户消息"),
            StructuredMessage::assistant("s1", "历史助手回复"),
            StructuredMessage::system("s1", "后台任务完成通知"),
        ];
        let todos = "## 当前待办（1 项，进行中 0）\n- [ ] 甲\n尾行\n";
        let msgs =
            ContextAssembler::assemble_with(&chain, &InjectableContext::default(), Some(todos));

        assert_eq!(
            msgs.last().map(|m| m.content.as_str()),
            Some(todos),
            "唤醒轮待办应追加到末尾（历史一条不动）：{msgs:?}"
        );
        // 历史段逐条原位（索引不后移）——这是缓存命中的前提
        assert_eq!(msgs[0].content, "历史用户消息");
        assert_eq!(msgs[1].content, "历史助手回复");
        assert_eq!(msgs[2].content, "后台任务完成通知");
    }
}
