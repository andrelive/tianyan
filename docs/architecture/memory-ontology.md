# 记忆本体 v0：能力问题与关系词表

> **状态：v0，写入侧已实施（2026-12-23，见 §7）。** 本文定义记忆本体的「是什么」：
> 18 条能力问题与 16 个受控关系，以及在真实库上跑过的存量归并结果。
> 涉及既有机制：[ADR-059](decisions/059-structure-layer-entities-facts.md)（实体 / 事实结构层）、
> [ADR-062](decisions/062-memory-closed-loop.md)（记忆闭环）、[ADR-063](decisions/063-memory-reorganization.md)（每日重整）。

---

## 1. 能力问题（本体要能回答什么）

| # | 问题 | 主用关系 |
|---|---|---|
| 1 | 用户对我有哪些明确的约束 / 禁令？ | constraint |
| 2 | 用户偏好什么样的输出形式与工作方式？ | preference |
| 3 | 用户是谁（身份、背景、长期目标）？ | definition / goal |
| 4 | 用户在哪些地方明确否决过什么做法、为什么？ | rejected |
| 5 | 哪些关键决策已定案、理由是什么？ | decision |
| 6 | 哪些方案被否决了、依据是什么？ | rejected |
| 7 | 哪些结论被新说法取代过？ | state（取代链） |
| 8 | 某条结论的依据是什么？ | source |
| 9 | X 项目现在的状态 / 进度？ | state |
| 10 | X 项目的技术栈 / 关键约束？ | constraint / attribute |
| 11 | X 项目现在有哪些未决问题？ | state |
| 12 | 谁依赖谁？ | depends_on |
| 13 | 某工具 / 命令的用途、已知失败模式？ | purpose / cause |
| 14 | 某类错误的原因与修法？ | cause / method |
| 15 | 某概念 / 术语在我们这里的定义？ | definition |
| 16 | 有哪些必须遵守的规则 / 纪律，适用什么场景？ | constraint |
| 17 | 某个东西放在哪个路径？ | location |
| 18 | 某条信息的出处？ | source |

**验收口径**：每条能力问题要能落成一句可执行的查询（SQL 或 `search_vfs`），答案从断言层直接得出。

---

## 2. 关系词表 v0（16 个）

| id | 中文 | 基数 | 定义 | 典型 domain → range |
|---|---|---|---|---|
| `constraint` | 约束 | 多 | 必须遵守的要求、禁令、前提 | person / project → text |
| `preference` | 偏好 | 多 | 喜欢 / 倾向的做法、输出形式 | person → text |
| `method` | 做法 | 多 | 遇到某情形的处理方式、步骤 | any → text |
| `decision` | 决策 | 多 | 已定案的结论（含理由） | project → text |
| `rejected` | 否决 | 多 | 被否的方案及原因 | project → text |
| `definition` | 定义 | **单** | 概念 / 术语是什么 | concept / tool → text |
| `purpose` | 用途 | **单** | 用来做什么 | tool → text |
| `cause` | 原因 | 多 | 失败 / 问题的根因 | event / tool → text |
| `result` | 结果 | 多 | 执行 / 实验的结果与影响 | any → text |
| `state` | 状态 | 多 | 当前状况 / 进度 / 计数 | project / tool → text |
| `location` | 位置 | **单** | 放在哪里 / 路径 | any → path |
| `depends_on` | 依赖 | 多 | 依赖什么 | project / tool → entity |
| `goal` | 目标 | 多 | 要达成什么 / 目标版本 | project → text |
| `source` | 来源 | **单** | 出处 / 依据 | any → text |
| `attribute` | 属性 | 多 | 配置 / 默认值 / 参数 / 版本 | any → text |
| `alias` | 别名 | 多 | 又叫什么 | concept → text |

**词表外的词不进入断言层**：写入时未命中词表 id 的谓词 → 候选池（不是自动接受）。
归并的产物是**别名映射**（别名 → canonical id），原词保留可追溯。
**词表可生长（v0 第五/六批）**：演化任务每日审阅候选池——可归的词学成**动态别名**
（`tianyan://agent/ontology/aliases`，JSON `{"别名": "relation_id"}`）；确实归不进 16 关系的
提**新关系**（`tianyan://agent/ontology/relations`，预算 32 条、引用数 ≥ 3）。写入侧统一入口
`resolve_relation` 依次解析：内置 16（id / 别名）→ 动态关系（id / label）→ 动态别名。

---

## 3. 写入侧结构约束（硬约束，代码可拒收）

1. **谓词必须命中词表 id**（别名可归一）；自由短语拒收 → 候选池。
2. **主语必须是实体 id**（`vfs_entities.id`：写入时压空白 + 小写并确保实体存在；
   存量由 `normalize_fact_subjects` 兜底，见 §7 第七批）。
3. **基数事先声明**：单值关系下同一 `(subject, relation)` 只能有一条 `state='active'`。
4. **必须带 `source_uri`**；断言带 `valid_from`（何时起成立；第八批）。
5. **词表有预算**：数量上限；新增需理由 + 最小引用数（候选词攒够引用才固化）。

---

## 4. 存量归并结果

**测量条件**：`D:\tianyan\tianyan.db`，2026-12-22，`vfs_facts` 中 `state='active'` 的
3,898 行 / 2,463 个 distinct 谓词（只读查询，不改库）。

| 阶段 | 词数 | 行数 | 覆盖率 |
|---|---:|---:|---:|
| top 200 谓词（模型逐条判定） | 200 | 1,488 | 38.2% |
| └ 归入 v0 | — | 1,405 | 36.0% |
| └ 判「无」（进候选池） | — | 83 | 2.1% |
| 长尾 2,230 词（正则粗归、未验证） | 1,320 hit | 1,387 | 35.6% |
| **合计可归入 v0** | — | **2,792** | **71.6%** |
| 未归（候选池 / 丢弃） | — | 1,106 | 28.4% |

**top 200 的归一分布（模型判定）**：

| 关系 | 行数 | 关系 | 行数 |
|---|---:|---|---:|
| constraint | 512 | cause | 55 |
| method | 196 | decision | 41 |
| definition | 185 | goal | 32 |
| state | 96 | location | 23 |
| purpose | 84 | depends_on | 19 |
| result | 79 | source | 10 |
| attribute | 73 | preference / rejected / alias | 0 |

**单值关系检查**：553 组 `(subject, 单值关系)` 中多活值 21 组（3.8%）——
不是多值关系，是同一断言的两种说法（如 `D4 | definition` 3 种写法、`timeout_secs | definition` 2 种）
→ 属于重复，要合并 / 取代，不是设计问题。

**能力问题试答**：`用户 | 约束` 19 条（可读）——能力问题 1 能从断言层直接回答。

**空白**：`rejected`、`alias` 在 2,463 个谓词里一个都没出现；`preference` 仅 7 个长尾词根命中
（如「机制讲解偏好」）→ 能力问题 2 / 4 / 6 现在**答不上来**（历史抽取从未抽过它们）。

**局限**：top 200 是模型逐条判定（可信）；长尾 59.2% 是正则关键词粗归（自动、未验证），
所以 71.6% 里约 36 个点是高可信、36 个点是低可信。

### 4.1 embedding 对照（2026-12-22）

`text-embedding-v4`（bailian）：16 个关系各取示例词（同义词）的均值向量作原型，长尾 2,263 词做余弦最近邻。

| 阈值 | 长尾命中词 | 行数（占总行） |
|---|---:|---:|
| 0.45 | 1,900（84.0%）| 2,041（52.4%）|
| 0.50 | 1,575（69.6%）| 1,707（43.8%）|
| 0.55 | 1,097（48.5%）| 1,204（30.9%）|
| 0.60 | 627（27.7%）| 697（17.9%）|
| 0.65 | 326（14.4%）| 365（9.4%）|

与正则都命中（th=0.55）的 740 词中同判 456（**62%**）；按关系从 19%（definition）到 100%（depends_on）。
embed-only 命中抽样有明显误判（「需要添加」→location、「岗位」→purpose、「cannot」→depends_on，
一串英文词 covers/holds/ignore/increase 等全堆到 depends_on）。
**结论：embedding 最近邻只能产候选，不能自动归类；长尾归并的接受值仍是模型逐条判定。**

---

## 5. 与现有存储的衔接

| 本体元素 | 落点 |
|---|---|
| 关系词表 | 16 个关系 id：代码常量 `MemoryRelation`；动态别名：VFS 条目 `tianyan://agent/ontology/aliases`（JSON） |
| 实体 | `vfs_entities` / `vfs_entry_entities`（已有） |
| 断言 | `vfs_facts`（subject / predicate / object / confidence / state / superseded_by / source_uri） |
| 笔记 | `vfs_entries` 正文（不变） |

---

## 6. 未实施 / 未验证

- **词表自增长的生产验证**（2026-12-25 核查）：候选池 `fact_predicate_candidates`
  仍为 0 行，`tianyan://agent/ontology/aliases` 与 `relations` 两个动态条目未创建——
  `predicate_merges` / `relation_proposals` / 动态别名 / 动态关系只有代码与单测，
  尚无真实数据走过；等第一条词表外谓词进入候选池后可验闭环。
- **能力问题的历史空白**：`rejected` 1 条、`preference` 14 条（见 §4「空白」）；
  靠新写入（`remember` / 演化）自然累积。
- 已实施（至第八批止，落点见 §7）：实体约束（第七批）、`valid_from`（第八批）；
  embedding 对照见 §4.1。

---

## 7. 实施进展

### 2026-12-23：写入侧词表内选（v0 第一批）

| 项 | 落点 |
|---|---|
| 关系词表 | `MemoryRelation`（`core/src/common/types/memory.rs`）：16 个 id + 中文标签（`label`）+ 单值/多值（`is_single`）+ 别名归一（`resolve`：id 或中文别名） |
| `remember` | `facts[].predicate` 必须 `resolve` 命中，否则 `invalid_input` 拒收（错误信息列 16 个 id）；写入时归一为规范 id；「同主题不新建」判据只对单值关系查 `topic_owner`，其余只按 topic 列 |
| `MemoryWriter::write` | 谓词归一（`canonical_predicate`）；正文事实块展示 `id（中文）`（`display_predicate`） |
| 演化任务 | `facts` 谓词词表外跳过（`warn!`）；提示词改为「predicate 必须是关系词表 id」 |
| `FactsRepo::put` | 按基数分叉：多值关系同 object 刷新、否则 active 并存（不取代）；单值关系照旧按置信度取代 |
| `violating_topics()` | 只统计单值关系（多值关系不算违反 I1） |

### 2026-12-23：摘要任务停止抽事实（v0 第二批）

- `SummaryEngine::generate_structured` 的 prompt 不再要求 `facts`；`StructuredSummary`
  去掉 `facts` 字段、`ExtractedFact` 类型删除（旧格式残留的 `facts` 字段被 serde 忽略）。
- `StorageBackend::replace_structure` → `replace_entities`（只写实体关联）；实现
  **不再** `DELETE FROM vfs_facts` / 插入 facts——此前每轮摘要都会把 writer 写的词表断言冲掉。
- `summary_task` 两处调用改成 `replace_entities`（只传 entities）。
- 结果：facts（断言）只来自写入者（`remember` / 演化任务）；摘要任务只做
  abstract / overview / entities。

### 2026-12-23：存量谓词自动归并（v0 第三批）

- `core/src/memory/normalize.rs`：`normalize_fact_predicates(db)`（幂等、单事务）——
  分类 `MemoryRelation`（id / 别名）→ `MANUAL`（top 200 谓词模型逐条判定，含判「无」的
  `None`）→ 长尾正则；未归类行删除；归并后唯一索引冲突 / 单值关系多活值按
  `(confidence, id)` 收敛（后者置 `superseded`）。全库已合规时只做一次 COUNT 即返回。
- **两个自动触发点（历史用户无需手工操作）**：
  - 服务启动：`AppState::spawn_fact_predicate_normalize`（`server/src/lib.rs`，在
    `spawn_mcp_warmup` 之后）—— 升级后首次启动即完成归并；
  - 每日演化任务：`collect_reorg_plan` 开头（兜底，防再崩坏）。
- 真库 dry-run（2026-12-23）：3,898 行 → 可归 **2,863（73.4%）**、未归 1,035（26.6%）；
  改写 2,855 行；唯一索引冲突 1 组（删 1 行）；单值多活值 25 组（superseded 30 行）。
- 原 tools-ops 手工工具 `migrate_fact_predicates` 已删（逻辑搬入 core）。

### 2026-12-23：词表外谓词候选池（v0 第四批）

- 新表 `fact_predicate_candidates`（`core/src/db/sqlite_db.rs` SCHEMA_SQL）：
  `predicate` PK / `attempts` / `first_seen` / `last_seen` / `sample`。
- `core/src/memory/candidate.rs`：`record_predicate_candidate`（upsert：attempts+1、
  last_seen 刷新、sample 非空覆盖）、`list_predicate_candidates`（top-N，attempts 降序）、
  `clear_predicate_candidate`。
- 记录点：`remember` 的词表外拒收（先记候选再 `invalid_input`）；演化任务 `facts`
  词表外跳过（改记候选池，不再只 `warn!`）。
- 演化材料：`collect_ontology_candidates` 把候选池 top-20 附在【知识状态】之后
  （【本体候选·词表外谓词】）。
- 尚未：候选池的**消费**（演化任务把候选归到 16 关系 / 提案新关系 → 写回词表）。

### 2026-12-23：词表自长——动态别名（v0 第五批）

- `core/src/memory/ontology.rs`：动态别名的 VFS 数据（`tianyan://agent/ontology/aliases`，
  JSON `{"别名": "relation_id"}`）与进程内缓存（`OnceLock<RwLock<HashMap<_, MemoryRelation>>>`）。
  - `resolve_relation(raw)`：静态 16 关系（id / 内置别名）→ 动态别名；写入侧 6 个调用点
    统一切到这里（`remember` / `FactsRepo::put` / `MemoryWriter` / `normalize` /
    演化任务 facts 归一 / `remember` 的单值判定）；
  - `reload_relation_aliases(vfs)`：从 VFS 条目加载（服务启动时调用；空条目 = 无别名）；
  - `learn_relation_aliases(vfs, merges)`：读 → 合并 → 写回 → 刷缓存；预算
    `MAX_DYNAMIC_ALIASES = 200`，超出整批拒绝（`invalid_input`）。
- 演化协议：`EvolutionPlan.predicate_merges`（`{from, to, reason}`）——`to` = 16 关系 id
  （学成别名）或 `drop`（丢弃，只清候选）；`from` 必须在候选池里（防模型凭空造别名）。
  `apply_predicate_merges` 落实并清候选。
- 演化材料：【本体候选·词表外谓词】段补协议说明；JSON 模板与写前原则各加一条。
- 启动：`AppState::spawn_fact_predicate_normalize` 先 `reload_relation_aliases`。
- 尚未：**新关系提案**（16 个 id 仍是代码常量，`MemoryRelation` 是 `Copy` enum，
  新增动态关系要改造 enum → 运行时表）。

### 2026-12-23：新关系提案——动态关系（v0 第六批）

- `core/src/common/types/memory.rs`：`RelationDef { id, label, single }`——运行时关系视图；
  `MemoryRelation::def()` 把内置 16 转成它（enum 不动）。
- `core/src/memory/ontology.rs`：动态关系的 VFS 数据 `tianyan://agent/ontology/relations`
  （JSON `[{"id","label","single"}]`）+ 缓存；`MAX_DYNAMIC_RELATIONS = 32`；
  - `resolve_relation` 返回 `RelationDef`：内置（id / 别名）→ 动态关系（id 或中文 label）
    → 动态别名；
  - `relation_by_id` / `all_relations` / `all_relation_ids`（`normalize` 的 `IN` 列表与
    `violating_topics` 的 multi ids 都改用动态全集）；
  - `learn_relations`（id 必须 snake_case、不与内置冲突；超预算整批拒绝）；
  - `reload_ontology`（启动：动态关系 → 动态别名）。
- 演化协议：`EvolutionPlan.relation_proposals`（`{id, label, single, reason, from[]}`）——
  `from` 必须在候选池且合计 `attempts ≥ 3`（引用数门槛）；`apply_relation_proposals`
  学新关系 + 把 `from` 学成别名 + 清候选。
- 类型变动：`normalize::classify` 从 `Option<&'static str>` → `Option<String>`
  （动态关系 id 不再能是 `'static`）。

### 2026-12-23：实体 id 约束（v0 第七批）

- `core/src/memory/entity.rs`：`normalize_entity_id`（压空白 + 小写，与 storage-sqlite 的
  `replace_entities` 同源——插件改为引用 core 这一份）；`ensure_entity_on(conn, name)`
  （`INSERT ... ON CONFLICT DO NOTHING`，不覆盖已有实体的 kind / name / aliases）。
- 写入侧：`FactsRepo::put` 同一事务里先归一 subject + 确保实体存在（空 subject →
  `invalid_input`）；`topic_owner` 的查词也走归一（`remember` / `MemoryWriter`）。
- 存量：`normalize_fact_subjects(db)`（幂等单事务）——subject 归一、归并后撞
  `uq_facts_value` 的按 `(confidence 高, id 小)` 收敛、对 distinct 归一 subject 确保实体
  存在；启动期（`spawn_fact_predicate_normalize`）与每日演化
  （`collect_reorg_plan`）各一个触发点。
- 真库摸底（2026-12-23，只读）：3,938 行 active facts 中 subject 直接匹配
  `vfs_entities.id` 28.0%；小写/压空白后 +17.1%（→ 45.1%）；再用实体 aliases +1.3%；
  其余 53.6% 多为旧碎片（其中 1,859 个 distinct 只出现 1 次）。

### 2026-12-23：`valid_from` 时间（v0 第八批）

- 迁移 10：`ALTER TABLE vfs_facts ADD COLUMN valid_from TEXT`；迁移 11：存量回填
  （`valid_from = updated_at`——用最后一次写入时刻近似「何时起成立」）。
- `Fact` 加 `valid_from: Option<String>`；`facts_of` / `conflicts` 的 SELECT 加该列
  （`row_to_fact` 第 9 列）。
- `FactsRepo::put` 的两条 INSERT 均置 `valid_from = datetime('now')`（默认 = 写入时刻；
  同值刷新不动它）。

### 2026-12-25：1.3.6 安装后的运行验证（首日）

- **启动期归并（12-24 13:56 本地首启）**：`启动期事实谓词归并完成 total=3928
  mapped=2882 unmapped=1046 deleted=1047 rewritten=2874 superseded=30`；
  `启动期事实主语归一完成 total=2881 rewritten=874 deleted=0 entities_created=1528`；
  迁移 10/11 应用。
- **实测（12-25 08:36）**：active 2855 / superseded 30；distinct 谓词 15（全词表
  id）；`valid_from` 2885/2885 非空；单值关系多活值 0 组；摘要任务（run_count 301）
  未再写 facts（归并后只有 12-24 14:45 演化写 5 条，谓词 decision / preference）。
- **实体约束被回退后修复**：12-24 21:09 GC 清理 1 条过期记忆（`delete_entry`）触发
  1.3.6 旧「无主实体」判据（只查 `vfs_entry_entities`）→ 1528 个只被事实引用的实体
  被删，subject 匹配跌到 43.4%（1238/2855）。修复 = `9c10a286`（审查第 2 波 G：
  `AND id NOT IN (SELECT DISTINCT subject FROM vfs_facts)` + 单测
  `test_delete_entry_keeps_entities_referenced_by_facts`）；12-25 08:59 重装含修复
  的 1.3.6 → `entities_created=1527`，匹配恢复 100%（2855/2855，实体 5993）。
- **未验证**：候选池仍 0 行（见 §6）；第一次真实删除后的实体保持靠单测锁定。
