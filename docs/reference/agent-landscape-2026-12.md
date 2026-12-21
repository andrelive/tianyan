> **定位**：外部资料整理（官方文档 / 官方博客 / 论文 / 规范 / 行业报告），不是天演自身机制文档。与天演的对照结论见 §4。
> **调研日期**：2026-12-21。**方法**：web_search / web_fetch，一手来源优先；每条结论附 URL，未能追到一手来源的标注「二手」或「未核实」。

# 2026 年智能体 / 智能助手业界动态与天演对照

---

## 1. 宏观主线

1. **「智能体工程化 / Harness 工程」成为 2026 年的产业关键词。** 中国信通院「2026 人工智能产业十大关键词」把演进路径写成：2023 提示词驱动 → 2024 工作流编排 → 2025 上下文管理 → **2026 Harness 工程**；并给出「模型提供推理决策能力、Harness 工程组织和约束任务执行」的分工。同报告把「模型自进化」定性为**有界自进化**（模型层改参数、智能体层改 harness 两条路），并列出四大挑战：评价可靠性、经验继承与泛化、以及防止奖励投机/指标失真。（二手转载：<https://www.toutiao.com/article/7701991651052421695/>）
2. **「多智能体系统决定应用上限」**（智源研究院《2026 十大 AI 技术趋势》，<https://www.ncsti.gov.cn/kjdt/xwjj/202601/t20260109_234835.html>）；Gartner 2026 Hype Cycle for Agentic AI 把 agentic AI 放在**期望膨胀期峰顶**，同时新增 **agentic AI governance / agentic AI security / FinOps for agentic AI** 等治理与成本类画像，并提到 context graphs、agent experience (AX)、ADLC 等新概念（<https://www.gartner.com/en/articles/hype-cycle-for-agentic-ai>）。
3. **治理进入三层框架**：信通院《智能体治理研究报告（2026 年）》提出「基础层—运行层—生态层」三层治理，强调身份、最小权限、长期记忆隔离与加密、行为溯源（<https://www.toutiao.com/article/7688537378939568678/>）。
4. **产品侧的共识形态**：多 agent 并行/团队、skills（可复用的程序性知识）、后台常驻（always-on）、自动化/定时、审批分类器、sandbox/权限分层。
5. **协议侧的大改**：MCP 2026-07-28 规范（stateless 核心、移除 session、弃用 DCR 改 CIMD、`server/discover`、extensions 机制、Tasks 扩展 Beta）；工具 annotations（`readOnlyHint` 等）成为风险语汇；MCP Registry 出现（<https://modelcontextprotocol.io/registry>、<https://safeguard.sh/resources/blog/mcp-server-vetting-checklist-2026-07-28-spec>）。

---

## 2. 产品层：2026 年主流智能体产品的新理念与功能

### 2.1 Anthropic Claude Code

来源：Claude Code 文档与 CHANGELOG（<https://code.claude.com/docs/en/changelog>）、Agent Teams（<https://code.claude.com/docs/en/agent-teams>）、权限模式（<https://code.claude.com/docs/en/permission-modes>）、Anthropic《How we built Claude Code auto mode》（<https://www.anthropic.com/research/claude-code-auto-mode>）、whats-new 周报（<https://code.claude.com/docs/fr/whats-new/2026-w24>）、第三方整理（<https://github.com/thruthesky/sonub-skills/blob/main/claude-skill/references/changelog-features.md>）。

| 机制 | 2026 年形态 | 出处 |
|---|---|---|
| **Agent teams** | 主管 + 队友各自独立上下文；**共享任务列表**（pending / in_progress / completed / blocked，带依赖）+ **mailbox 点对点消息** + 文件锁 claim；队友可自行认领；**不能嵌套团队**；`Shift+Tab` 委派模式（主管只协调不动手）；实验性（`CLAUDE_CODE_EXPERIMENTAL_AGENT_TEAMS=1`） | agent-teams 文档；AddyOsmani 2026-02-05 |
| **Subagents** | Agent 工具（原 Task 工具）；**嵌套默认 3 层**（`CLAUDE_CODE_MAX_SUBAGENT_SPAWN_DEPTH`）、**并发默认 20**（`CLAUDE_CODE_MAX_CONCURRENT_SUBAGENTS`）；后台默认；`subagent_type: "fork"`（共享上下文的 fork 子代理）默认开启；按 subagent 的 effort 参数 | CHANGELOG / 文档摘录 |
| **Skills** | SKILL.md 目录式技能（脚本/参考/资产）；**热重载**（保存即生效，2.1）；`/skill-doctor`（技能上下文成本 + 从未调用的技能）、`/reload-skills`（压缩后重发技能清单）；技能可带 hooks；fork 型技能（`context: fork`） | Claude Code 2.1 解读；changelog |
| **Auto mode（审批分类器）** | 第二个模型做审批：① 内置安全白名单 + 用户规则 → ② 项目内文件操作直接放行 → ③ **transcript classifier**（快速单 token 过滤 → 需要时 CoT 复评）。**classifier 不看 tool results**（防页面/文件里的注入影响）；默认 20+ 条 block 规则；**连续 block 3 次或累计 20 次回退人工**；用户明确说「可以」视为批准；`claude auto-mode defaults` 打印规则 JSON；`autoMode.environment` 配置信任边界。2.1.284 起是交互式终端 / VS Code 会话的默认起始权限模式。官方数据：手动审批的**接受率 93%**（所以自动审批有空间） | Anthropic 研究博客；permission-modes 文档 |
| **权限分层** | default / auto / bypassPermissions / plan 四种模式；deny 规则在所有模式生效；受保护路径（.git 等）写操作单列 | permission-modes 文档 |
| **Background agents** | 默认后台运行，完成通知；通知 hooks（`agent_needs_input` / `agent_completed`）；`claude agents` 视图；完成后自动 commit + push + 开 draft PR | CHANGELOG v2.1.198 |
| **Dynamic workflows** | 编排数十到数百后台 agent（`ultracode` / `/effort ultracode`），`/workflows` 看运行 | changelog-features 整理 |
| **其他** | `/cd`（会话换目录，**不重建 prompt cache**，把新目录 CLAUDE.md 作为消息追加）；`--safe-mode`（禁用全部定制排障）；`fallbackModel`（最多 3 个备用模型按序重试）；`/usage` 按 skill / subagent / plugin / MCP 分解成本 + `/cost` 缓存命中诊断；`verify` 技能在 commit 前自动跑；`/doctor prompt-audit`（审计 CLAUDE.md/skills/agents 的过期路径、矛盾、旧模型习惯）；Claude in Chrome（浏览器）；Remote Control | CHANGELOG / 文档 |

### 2.2 OpenAI Codex / ChatGPT

来源：Codex app 发布（<https://openai.com/index/introducing-the-codex-app/>）、Codex 平台化（<https://developers.openai.com/zh-Hant/blog/codex-as-a-platform>）、Codex 长任务（<https://learn.chatgpt.com/blog/run-long-horizon-tasks-with-codex>）、DevDay 2026（<https://learn.chatgpt.com/ja-JP/docs/whats-new/devday-2026>）、dots（<https://openai.com/zh-Hant-HK/index/introducing-dots/>）。

- **Codex app**：多 agent 并行线程（按项目组织）、**内置 worktrees**（每 agent 独立副本）、Skills（`config.toml` / `rules/` / `skills/` 团队共享）、**Automations**（定时后台任务，结果进 review queue）、原生 plan mode（`/plan`）、`/agents` 视图、Code Review。
- **Codex cloud**：可复用的云环境（仓库、工具、依赖、权限、设置），手机发起、云端继续。
- **长任务方法论**（官方博客）：loop = plan → edit → run tools → observe → repair → update docs；**durable project memory**（把 spec / plan / constraints / status 写进 markdown 文件反复回看）、checkpointed milestones、live status/audit log；引用 METR 的时间跨度 ~7 个月翻倍。
- **ChatGPT dots（always-on agent）**：独立云电脑 + 浏览器 + 4000+ 应用连接；**「主动研究」（proactive research）——用户不在交互时，只能用只读工具**；权限自定义规则（允许 / 需批准 / 阻止）；Activity 视图；「关键操作自动审核」。这是 2026 年「常驻代理」的产品化形态。

### 2.3 其他（未逐一核实，作为线索）

- OpenClaw 的技能生态（万级技能）被信通院/Gartner 提及为 2026 年「养龙虾」热潮的现象级来源（二手）。
- 各类 agent 框架（LangGraph、Agents SDK、AutoGen 系）在 2026 年的「多智能体」产品化（未细查）。

---

## 3. 机制层：七个方向

### 3.1 记忆（Agent Memory）

- **Anthropic memory tool（`memory_20250818`，已 GA）**：模型**自己请求**文件操作（`view` / `create` / `str_replace` / `insert` / `delete` / `rename` 六命令），**由应用端执行**（字节归你）；API 在工具存在时**自动注入**一段记忆系统提示，其中一句是「**ASSUME INTERRUPTION: Your context window might be reset at any moment.**」；模型在任务前看 `/memories`，工作中写笔记，跨会话读回。（<https://platform.claude.com/docs/en/agents-and-tools/tool-use/memory-tool>）
- **2026 年记忆框架谱系**：Mem0（抽取原子事实 + ADD/UPDATE/DELETE/NOOP）、Zep/Graphiti（**bi-temporal** 知识图：event time + transaction time）、Letta/MemGPT（OS 分页：core memory blocks 常驻可自编辑 + recall + archival）。厂商自测 benchmark 互相不可比（<https://atlan.com/know/best-ai-agent-memory-frameworks-2026.md>）。
- **「知道 ≠ 会用」**：2026 年论文评 16 个记忆系统，用 Know Accuracy 与 Act Accuracy 两个测试，发现**多数系统 Know 高、Act 低（利用率是主要瓶颈）**；作者结论是「记忆系统的价值不只在于召回什么，也在于**以模型可直接使用的形式**呈现」（<https://arxiv.org/html/2607.29433v2>）。
- **Anthropic 的「长时程三件套」**：compaction（压缩）、structured note-taking（结构化笔记）、sub-agent（子代理隔离）。compaction 是「whole-transcript 操作」；structured notes 是便宜且收益最大的一种「agentic memory」（<https://www.anthropic.com/engineering/effective-context-engineering-for-ai-agents>；<https://platform.claude.com/cookbook/tool-use-context-engineering-context-engineering-tools>）。

### 3.2 上下文管理（Context Engineering）

- **context rot**：上下文越长，模型对其中信息召回越差（长上下文不是免费的）。
- **context editing（`clear_tool_uses_20250919` / `clear_thinking_20251015`，Beta）**：服务端在 prompt 送模型前删旧 tool result；**官方明说会打破 prompt cache**——所以有 `clear_at_least` 参数，文档说它用于「justify breaking prompt cache」（<https://platform.claude.com/docs/en/build-with-claude/context-editing>）。
- **官方数据**（Anthropic 公开说法，转引）：单独 context editing 让搜索类 agent **性能 +29%、100 轮搜索 token −84%**；与 memory tool 组合 **+39%**（二手转引，出处同上文整理）。
- **压缩必须保留的四类内容**：已做决策**及理由**（只留结论会让 agent 反复推翻）、已读写的文件路径、测试结果与错误信息、未解决与下一步；「把摘要指令写进常驻文件」（它不会被压缩掉）；压缩前 hook 归档原始 transcript；按 token 占用而非轮次触发（二手整理，与 Anthropic 原文一致）。
- **Anthropic 2026-03 的新说法**：跨会话场景下「**完整上下文重置 + 结构化交接件**（structured handoff artifacts）优于 compaction」，因为 compaction 把 context rot 一起带进下一个窗口；并记录了一种失败模式叫 **context anxiety**（窗口快满时模型会过早宣称「做完了」）（<https://raw.githubusercontent.com/tim-kaa-py/ai-wiki/main/wiki/concepts/context-engineering.md>）。
- **Claude Code `/compact` 后什么能存活**（整理）：根目录 CLAUDE.md 与 auto memory 会自动重注入；路径作用域规则、嵌套 CLAUDE.md、技能描述不会（只有已调用技能的正文以 5K/技能、25K 总预算、新的优先存活）。

### 3.3 Skills

- **Agent Skills 开放标准**（agentskills.io，Anthropic 2025-12 发布）：目录 = `SKILL.md`（YAML frontmatter：`name` ≤64 字符、`description` ≤1024 字符须写「做什么 + 何时用」）+ 可选 `scripts/` / `references/` / `assets/`；**description 是触发词不是摘要**；三级渐进披露（metadata ~100 token → 正文 <5k token → 资源按需）；到 2026 年 16+ 工具兼容（<https://www.anthropic.com/research/equipping-agents-for-the-real-world-with-agent-skills>；<https://claude.com/resources/articles/building-agents-with-skills-equipping-agents-for-specialized-work>；<https://zenodo.org/records/23963891>）。
- **脚本即工具**：技能里的 python/bash 脚本不必进上下文，只有输出进上下文（Anthropic 文章）。
- **Skills vs MCP vs CLAUDE.md**：SKILL.md 教「怎么做」，CLAUDE.md 说「项目是什么」，MCP 连外部系统。
- **「按需披露优于全量预载」**：Anthropic 说 Claude Code 的系统提示在更高能力模型上反而削减了 80%+（<https://claude.com/ja/resources/articles/building-agents-when-to-fold-subagents-into-your-main-agent-loop>）。

### 3.4 Subagents / 多智能体

- **subagents 作为上下文缓冲**：研究类子任务烧 30k–100k token，父只拿 2k 摘要（<https://claude.com/ja/resources/articles/building-agents-when-to-fold-subagents-into-your-main-agent-loop>）。
- **Agent teams**（见 §2.1）：共享任务列表 + mailbox + 文件锁 claim + 依赖 + delegate mode；官方承认「**显著更贵**，只适合能独立并行的任务」。
- **嵌套与并发**：Claude Code 默认 3 层嵌套、20 并发。
- **Anthropic 的建议**：能用单 agent + 渐进披露就不拆 subagent（多环境对比中「带技能的单 agent」常常质量更好、成本更低）。

### 3.5 常驻 / 后台 / 自动化

- ChatGPT dots（always-on + 主动研究只读 + 权限规则 + 活动视图 + 自动审核）。
- Codex Automations（定时、结果入 review queue、可选 worktree 运行）。
- Claude Code background agents + 通知 hooks。
- 三者共同点：**后台执行 + 需人决策时主动告知 + 只读的主动行为 + 明确权限边界**。

### 3.6 自进化（Self-evolving / GEPA）

- **Google Cloud 2026-12-18《Self evolving AI in practice: Six emerging enterprise patterns》**：把自进化做成「受治理的离线闭环」——经验编译（WikiSkill / MemEvolve / ACE）→ Harness Proposer（AlphaEvolve / AutoHarness / Meta-Harness）→ **沙箱评测（Harbor）** → 版本化 → 回归即回滚；强调 **optimization amnesia**（朴素的循环会丢掉「失败原因」→ 重复犯错）与 WikiSkill 的三层工作区（**不可变执行痕迹 + 追加式 wiki（失败模式 + 被拒改动理由）+ 可回退的 skill**）；并给出数据：同一 skill 在 Terminal-Bench 2.0 的 89 个任务上**20 次测量 pass rate 在 47%–68% 之间波动**，所以「单次运行不能给两个候选排名」（<https://developers.googleblog.com/self-evolving-ai-in-practice-six-emerging-enterprise-patterns/>）。
- **《Are Self-Evolving Agents Continual Learners?》（arXiv 2610.25858）**：把自进化当持续学习来考——**self-modification 的全局编辑会造成跨任务干扰与覆盖**（plasticity 与 stability 不可兼得）；GEPA 改 system prompt 这类「全局编辑」会干扰未见任务；越大的可编辑面越不稳定（<https://arxiv.org/html/2610.25858v1>）。
- **GEPA-CURATOR（arXiv 2610.37651）**：失败可能来自 prompt 弱点，也可能来自 harness 限制、执行噪声或 judge 噪声——**未加筛选的失败轨迹会教坏 Reflector**；需要任务 curation 与靠谱的成功轨迹（<https://export.arxiv.org/pdf/2610.37651>）。
- **EvoHarnessBench（arXiv 2609.04280）**：skill 扩充本身对部署影响有限，瓶颈在「**学习到的更新能否在新任务上可靠地检索并应用**」（<https://arxiv.org/html/2609.04280>）。
- **信通院**：自进化目前是有界的；四大挑战为评价可靠性（防奖励投机）、经验继承与泛化、以及（未展开的）成本评估。

### 3.7 审批 / 权限 / 安全

- **Claude Code auto mode 的三层决策**（§2.1）；**classifier 不读 tool results**；服务端另有 probe 扫描入站 tool result 的可疑内容；**重复 block 回退人工**。
- **MCP 工具 annotations**（2026-03 更新）：`readOnlyHint` / `destructiveHint` / `idempotentHint` / `openWorldHint`；默认保守（无注解 = 可能破坏性）；**来自不可信服务器的 annotation 不可信**（<https://stacklok.com/blog/tool-annotations-are-becoming-the-risk-vocabulary-for-agentic-systems-that-matters-more-than-it-might-seem/>）。
- **MCP 2026-07-28 规范**：stateless 核心（无 session、无 initialize）、`server/discover`、extensions、Tasks（Beta）、DCR 弃用改 CIMD、`iss` 参数校验；安全提醒：token passthrough 禁止、scope 最小化、本地 server 要显式展示启动命令并取得同意（<https://safeguard.sh/resources/blog/mcp-server-vetting-checklist-2026-07-28-spec>；<https://venturebeat.com/ai/one-compromised-mcp-server-can-trick-an-ai-agent-into-misusing-tools-you-already-trust>）。
- **治理与成本**：Gartner 列出 agentic AI security / governance / FinOps；OWASP MCP Top 10；NSA 2026-05 MCP 安全指南（二手）。

---

## 4. 与天演对照：值得参考 / 吸收的点

> 判据：符合天演定位（本地单用户、VFS 统一存储、无第二存储路径），与既有 ADR/REJECTED 不冲突。

### 4.1 建议吸收（低成本、契合现状）

**A1. 对话内即时写入记忆的工具（对应 ADR-062 尚未落地的「即时工具」）**

- 业界：Anthropic memory tool 是模型自己调用文件命令写入记忆（GA，`memory_20250818`；系统提示自带「ASSUME INTERRUPTION」）。
- 天演：有 `MemoryWriter` / `NewFact` / `vfs_facts` 取代状态机（ADR-062 §2.2–2.3 已落地），但写作入口仍只有每日演化任务（`062-memory-closed-loop.md` §9「尚未落地」：即时工具、`ToolContext` 需要拿到 `FactsRepo`）。用户当场纠正要等到次日才生效。
- 建议：给 `ToolContext` 接上 `FactsRepo`，新增一个「记住 / 修订记忆」的工具，写入走 `MemoryWriter`（来源分级：用户口述 1.0 / 演化 0.6 / 模型自述 0.4，ADR-062 已有分级约定），写入即重建向量，回显被取代的旧事实。这就是把 ADR-062 的闭环补上最后一格。

**A2. 压缩摘要补「必须保留」字段**

- 业界：Anthropic 的压缩提示要点——已做决策**及理由**、已读写过的文件路径、测试结果与错误信息、未解决问题与下一步。
- 天演：`plugins/policy-context/src/context/compression/mod.rs` 的 `DEFAULT_SUMMARY_PROMPT` 已有「用户意图与进度最高优先级、时间分级、重要事实/决策/错误与解决方案」；**未见「已读写文件路径」一类显式要求**。
- 建议：把「已读写的关键文件路径」「未解决问题与下一步」补进 `DEFAULT_SUMMARY_PROMPT` 与 `INCREMENTAL_SUMMARY_PROMPT`。改动小，可加判别测试。

**A3. MCP 工具 annotations 接入审批策略**

- 业界：MCP 已有 `readOnlyHint` / `destructiveHint` / `idempotentHint` / `openWorldHint` 注解，未标注默认保守。
- 天演：MCP 客户端已对齐 2026-07-28 的 stateless 核心（`mcp/src/client.rs` 注释），审批策略有自己的风险定级。
- 建议：审批策略读取 MCP 工具 annotations，作为风险定级输入（只读工具可降档、destructive 提档；无注解按最坏假设）。

**A4. 「假设随时中断」的状态外部化措辞与 goal/todo 纪律**

- 业界：memory tool 系统提示的「ASSUME INTERRUPTION: Your context window might be reset at any moment.」——鼓励模型随时把进度写下来。
- 天演：已有 goal / todo 持久化与每轮注入；可在系统提示或压缩前提醒里采用类似措辞（成本是一次文字）。

### 4.2 值得评估（需要设计 / ADR）

**B1. 模型分类器审批（Claude Code auto mode 形态）**
天演 `ApprovalWorkflow` 现在是规则引擎（风险定级 / 自动规则 / 三态 / 总是询问命令 / 人工审批 / 审计）。业界给出了「第二模型代审」的成熟形状：三层决策（白名单 → 项目内操作 → transcript classifier）、classifier 不看 tool results（防注入）、重复 block 回退人工（3 次/20 次）、用户明确授权可解除。考虑天演默认 `ApprovalMode::Autonomous`，可评估把它做成「自主档位之上的一档智能审批」而非替换既有规则引擎。要点：**分类器只看 user messages / tool calls / 常驻规则，剥掉 tool results**。

**B2. 记忆注入的「可应用性」**
2026 年论文发现「Know 高、Act 低」是普遍瓶颈（记忆系统的价值在于以模型能直接用的形式呈现）。天演有尾部段 `render_turn_memories`（单条截断 200 字符、总预算 1200 字符，ADR-062 §2.5）——值得检查注入文本是不是写成「可直接执行的指令式表述」而不是「知识陈述」。

**B3. 记忆事实的「生效/失效时间」**
Zep 的 bi-temporal 模型把「何时为真」与「何时学到/失效」分开。天演 ADR-062 的 `vfs_facts.state`（active / superseded / conflict）已覆盖「哪条还成立」，下一步可以加 `valid_at` / `invalid_at` 时间戳（属于增量）。

**B4. 压缩 vs 结构化交接**
Anthropic 2026-03 提出「完整上下文重置 + 结构化交接件优于 compaction」（context rot 会被 compaction 带进下一个窗口），并记录了 context anxiety。天演已有 `compress_context(handoff)` 与 goal/todo 持久化——可评估「压缩后只保留 handoff + 最近轮次」的形态，以及上下文接近上限时的行为。

**B5. 自进化的稳定性约束**
arXiv 2610.25858：自编辑的全局改动会跨任务干扰；可编辑面越大越不稳定。天演的演化任务已有删除闸门、复活检测、单期限速（2026-11-10 落地）。可补的方向：改动影响面收窄（按主题/范围限定）、版本留存与可回滚；对照 Google blog 的 WikiSkill 三层（不可变 trace / 追加 wiki / 可回退 skill）与「被拒改动理由留存」。

**B6. 自演化的评测前置**
Google blog：同一 skill 在 Terminal-Bench 2.0 的 89 任务上 20 次测量 47%–68% ⇒ 单次结果不能排名。天演自演化是无人值守周期任务、没有评测集。可评估：候选改动先「灰度」、用多次结果/多会话信号判、保留可回退（现有删除闸门的「提议→确认」已是同向思路）。

**B7. 模型级 fallback（失败时按序换备用模型）**
Claude Code 有 `fallbackModel`（最多 3 个，主模型过载/不可用时依次尝试）。天演 provider 有请求层指数退避重试，但没有「换模型」这一步。它与已否决的 ModelRouter（按任务自动路由）不同：只在失败时兜底，不改变「用户手动选模型」的语义。值得评估。

**B8. fork 型子代理**
Claude Code `subagent_type: "fork"` 默认开启（共享上下文的子代理）。天演 `delegate_to_agent` 是独立上下文的隔离子代理；「共享父上下文、只回结果」的 fork 形态可评估。

**B9. 成本归因**
Claude Code `/usage` 按 skill / subagent / plugin / MCP 分解 + `/cost` 缓存命中诊断。天演有 `execution_stats` / `execution_detail`（可按技能）与 usage 统计——可核对是否已覆盖到「按技能/子代理拆 token」。

**B10. 「prompt/规则体检」**
`/doctor prompt-audit` 审计 CLAUDE.md/skills/agents 的过期路径、矛盾与旧模型习惯。天演有 AGENTS.md、VFS 规则与技能；演化任务已经在做一部分整理，可评估加一条「过期路径/矛盾」审计。

**B11. 安全模式**
`--safe-mode`：禁用全部定制（CLAUDE.md/skills/plugins/hooks/MCP）启动，排查「坏配置」。天演排障也可加（低优先级）。

### 4.3 维持既有否决（业界证据不满足重评触发条件）

| 天演既有否决 | 2026 业界证据 | 结论 |
|---|---|---|
| #19 显式 Plan 模式 | Claude Code 有 plan 权限模式、Codex 有 `/plan` | 维持（天演有 `planning` 技能软约束；触发条件未变） |
| #22 会话内 prune | Anthropic context editing **同样**承认会破 prompt cache（`clear_at_least` 就是为此） | 维持（写入侧 spill 是对的） |
| #23 注入端自动 1 跳扩展 | context rot：上下文越长召回越差；Anthropic 也强调「不要预载，按需取」 | 维持（更不支持往前缀堆料） |
| #11 OS 级沙箱 | 业界 sandbox 是「自主性使能器」；同时 Anthropic 也承认 classifier「降低风险但不保证安全」 | 维持（天演的审批 + 快照替代） |
| #1 / #17 平级多 agent 协作 | Claude Code agent teams 已产品化（仍是实验性，「显著更贵」）；官方建议能单 agent 就不拆 | 维持，但记录「业界已形态化」 |
| #16 git worktree 隔离 | Codex / Claude Code 都在用 worktree | 维持（触发条件未出现） |
| #13 云任务 / 多用户 | ChatGPT dots 是云电脑形态 | 维持（天演本地单用户定位） |
| #8 语音 | — | 维持 |

### 4.4 待核实 / 线索

- 信通院十大关键词、智能体治理报告的一手页面未取到（现引为二手转载页）。
- 信通院「2026 关键词」里还有「基于本体的语义层」「个人智能体」「智能体终端」等条目——与天演关系待评估。
- Google（Gemini CLI / Jules / Antigravity）、Cursor、Windsurf / Cline / opencode / OpenHands 的 2026 动态本次未覆盖（产品层调研的两个子任务未回传）。
- OpenAI Agents SDK / Responses 多智能体 2026 细节未细搜。
- Anthropic 的 29% / 84% / 39% 数据来自二手转引（需回原文核对）。

---

## 5. 主要来源

- Claude Code 文档：<https://code.claude.com/docs/en/permission-modes>、<https://code.claude.com/docs/en/agent-teams>、<https://code.claude.com/docs/en/changelog>
- Anthropic 研究：<https://www.anthropic.com/research/claude-code-auto-mode>、<https://www.anthropic.com/research/equipping-agents-for-the-real-world-with-agent-skills>、<https://www.anthropic.com/engineering/effective-context-engineering-for-ai-agents>
- Anthropic 平台文档：<https://platform.claude.com/docs/en/build-with-claude/context-editing>、<https://platform.claude.com/docs/en/agents-and-tools/tool-use/memory-tool>、<https://platform.claude.com/cookbook/tool-use-context-engineering-context-engineering-tools>
- OpenAI：<https://openai.com/index/introducing-the-codex-app/>、<https://learn.chatgpt.com/blog/run-long-horizon-tasks-with-codex>、<https://learn.chatgpt.com/ja-JP/docs/whats-new/devday-2026>、<https://openai.com/zh-Hant-HK/index/introducing-dots/>
- MCP：<https://modelcontextprotocol.io/registry>、<https://safeguard.sh/resources/blog/mcp-server-vetting-checklist-2026-07-28-spec>、<https://stacklok.com/blog/tool-annotations-are-becoming-the-risk-vocabulary-for-agentic-systems-that-matters-more-than-it-might-seem/>
- 自进化：<https://developers.googleblog.com/self-evolving-ai-in-practice-six-emerging-enterprise-patterns/>、<https://arxiv.org/html/2610.25858v1>、<https://export.arxiv.org/pdf/2610.37651>、<https://arxiv.org/html/2609.04280>
- 记忆：<https://arxiv.org/html/2607.29433v2>、<https://atlan.com/know/best-ai-agent-memory-frameworks-2026.md>
- 宏观：<https://www.gartner.com/en/articles/hype-cycle-for-agentic-ai>、<https://www.ncsti.gov.cn/kjdt/xwjj/202601/t20260109_234835.html>、<https://www.toutiao.com/article/7701991651052421695/>、<https://www.toutiao.com/article/7688537378939568678/>
