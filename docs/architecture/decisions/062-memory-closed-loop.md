# ADR-062：记忆闭环（写入契约 / 修订契约 / 消费回执）

**日期**: 2026-12-08
**状态**: 实施中（§2.1 与 §2.5 已落地，进展见 §9）
**影响面**: `core/src/common/types/{memory,metadata,uri}.rs`、`core/src/vfs/{traits,vfs_impl}.rs`、
`core/src/db/sqlite_db.rs`、`core/src/observability/{rule_recorder,execution_log}.rs`、
`core/src/agent/agent_core.rs`、`plugins/policy-context/src/context/{pipeline,retrieval}/*`、
`plugins/task-evolution/src/evolution_task.rs`、`plugins/task-builtin/src/{summary_task,lib}.rs`、
`server/src/evolution_executor.rs`

---

## 1. 问题

自演化的产出质量不是矛盾点。实测的演化报告（`memory/events/evolution_reports/` 28 份）里，
用户偏好、项目负知识、决策取舍都写得具体且可核对。断点在四条契约与三处延迟上。

### 1.1 实测取数

以下数字来自只读连接 `D:\tianyan\tianyan.db`，检查于 2026-12-08。
数字会随使用漂移，判据见 §5。

| 注册表 | 库存 | 演化输入清单可见 | 真进过上下文（`access_count > 0`） |
|---|---|---|---|
| `memory/`（decisions / facts / cases） | 171 | 167（吃满 `max_items_per_run = 200` 的配额） | 114（66%） |
| `agent/learned/` 规则 | 119 | 0 | 60（50%） |
| `agent/patterns/` | 14 | 0（不在采集范围） | 多数 > 0 |
| `user/preferences/` 画像 | 55 | 0（不在采集范围） | **0** |
| `user/entities/` | 7 | 0 | 1 |
| `skill/` 文件型技能 | 72 | ≤ 33（剩余配额） | 走 system 前缀，不经检索 |
| `skill/` 技能包（目录型） | 81 | 0（目录条目被跳过） | 走 system 前缀 |
| `agent/roles/` | 7 | 0（配额已耗尽） | 2 |

复现命令（SQLite 只读）：

```sql
-- 库存与消费
SELECT uri, access_count, created_at FROM vfs_entries
 WHERE is_directory = 0 AND uri LIKE 'tianyan://user/preferences/%';
-- 演化清单配额顺序：memory 递归（约 167 条）→ skill → agent/learned → agent/roles
-- 见 evolution_task.rs 的 collect_inventory / collect_inventory_ns（count >= max 即 break）
```

另有两组数据支撑 §1.3 与 §1.6：

```sql
-- 规则池形态（事件日志式条目与幻觉工具名）
SELECT uri, abstract_content FROM vfs_entries
 WHERE uri LIKE 'tianyan://agent/learned/%' AND uri NOT LIKE '%/archive/%';
-- 命中与结果的关联缺失
SELECT COUNT(*) FROM executions;                                     -- 39499
SELECT COUNT(*) FROM executions WHERE skills_used != '[]';           -- 46
SELECT COUNT(*) FROM executions
 WHERE steps_json LIKE '%memory/%' OR steps_json LIKE '%agent/learned%';  -- 0
```

### 1.2 断点 A：类别决定落位，落位决定是否被检索

`MemoryCategory::storage_path()`（`core/src/common/types/memory.rs`）把类别映射成命名空间：
`Preference → user/preferences`、`Entity → user/entities`、`Pattern → agent/patterns`，
其余落 `memory/*`。而每轮注入只合并检索 `[Agent, Memory]` 两个命名空间
（`plugins/policy-context/src/context/pipeline.rs:389`）。

于是同一批演化写入，`Pattern` 落在 `agent/patterns` 可见，`Preference` 落在 `user/` 终身不可见。
55 条偏好条目的 `access_count` 全部为 0，7 条实体条目只有 1 条有过消费，
其中包括用户最核心的交流纪律条目。
`user/` 只在意图分析命中「查用户画像」时被检索（`plugins/policy-context/src/context/retrieval/intent.rs`
的 `User` 分支），实际对话几乎不触发。

### 1.3 断点 B：写入不带结构，事实靠事后反抽

演化写入的记忆只带 `action`、`category`、`id`、`content`、`importance`
（`evolution_task.rs` 的 `MemoryPlan`），没有事实，`importance` 也只进摘要字符串而非检索权重。
事实三元组由摘要任务从正文反向抽取
（ADR-059），而短条目（`Detail.size < 400` 字节）直接跳过。规则与短记忆正是短条目，
因此它们没有实体、没有事实、无法参与结构层判断。

`vfs_facts` 现有 2228 行、`vfs_entities` 2644 行，字段为
`(subject, predicate, object, source_uri, confidence, updated_at)`
（`core/src/db/sqlite_db.rs` 建表），**没有 `state`，也没有 `superseded_by`**。
同一 `(subject, predicate)` 出现两个不同 `object` 时，表结构无法表达「哪个还成立」。

### 1.4 断点 C：条目只有新增与归档，更新靠 id 同名撞车

四类注册表的动作集不对称：

| 类 | create | revise / update | merge | archive | 依据 |
|---|---|---|---|---|---|
| 记忆 | 有 | 无（只能靠 merge 重写目标） | 有 | 有 | `evolution_task.rs` 的 `apply_memory` / `apply_memory_merge` |
| 规则 | 有 | **无（被丢弃）** | 无 | 有 | `evolution_task.rs:680`：`if r.action != "add" { continue; }` |
| 技能 | 有 | 有 | 无 | 有 | `evolution_task.rs:668` |
| 角色 | 有 | 无 | 无 | 有 | `apply_role` 的 `create` / `retire` |

规则的唯一更新路径是同名覆盖（`evolution_task.rs:901` 的 `replaced`）。而 id 是模型每次现编的
kebab-case 名，`unique_memory_id`（`evolution_task.rs:1469`）遇到已存在的 id 会加 `-2` 后缀，
把「同一主题再次出现」默认当成新条目。清单里又看不到规则（§1.1），模型编不出同名。
实测三条并存：

```
rule-evo-scheduled-task-old-instance-retirement   (2026-11-15)
rule-evo-scheduled-task-retire-old-instance       (2026-11-16)
rule-evo-retire-old-scheduled-task-instance       (2026-11-17)
```

### 1.5 断点 D：覆盖即失忆

`write_content` 是无历史覆盖（`core/src/vfs/traits.rs`），`MemoryEntry` 没有 `version` 字段
（`core/src/common/types/memory.rs`）。`apply_rule` 的注释写明旧版本「在演化报告留痕」，
那是自然语言，不可查询、不可 diff、不可回退。

### 1.6 断点 E：三本账没有连接键

`doc_access` 记检索命中（5704 行），`vfs_entries.access_count` 记真进上下文，
`executions` 记工具执行成败（39499 行）。三者之间没有键，`executions.steps_json`
里出现 `memory/` 或 `agent/learned/` 的记录数为 **0**。
因此「这条规则命中后任务更成功了吗」无法回答，修订缺少数据依据。

### 1.7 断点 F：生效链路三段延迟相加超过一天

| 段 | 现状 | 依据 |
|---|---|---|
| 对话到写入 | 记忆的写入者只有每日演化任务（规则另有 `RuleRecorder` 实时写入，但它不写记忆），最坏 24 小时 | `core/src/config/evolution.rs` 默认 cron `0 0 */24 * * *` |
| 写入到可检索 | 最坏 6 小时 | `write_content` / `write_abstract` 不建向量；`update_summary_vectors` 的生产调用只有摘要任务（`plugins/task-builtin/src/summary_task.rs:326`）与向量库回填/对账（`core/src/vfs/vfs_impl.rs` 的 `backfill`、`reconcile_vector_index`）；摘要任务间隔 6 小时（`plugins/task-builtin/src/lib.rs:258`） |
| 可检索到进上下文 | 不确定 | 规则与记忆在 `injectable_snapshot` 里按会话固化，只有压缩点重建（`core/src/agent/agent_core.rs` 的 `ensure_injectable`，ADR-012） |

三者相加最坏 30 小时再加一次压缩。用户在同一会话里重复同一条纠正三次，
到第四次仍不生效，是这条链路走不完一圈，不是模型不肯改。

---

## 2. 决策

四条契约加一条链路。每条给结构、不变量与触发条件，判据必须能用 SQL 或单测检查。

### 2.1 读取池覆盖 `User`，不迁移内容

评估过两条路：

| 方案 | 做法 | 代价 | 与既有决策的关系 |
|---|---|---|---|
| A 扩池 | 合并检索加入 `ContextNamespace::User`，按命名空间分档偏置与门槛 | 一行调用点 + 偏置参数 | 与 ADR-034 §1「运维子域物理保留、只从消费面移除，不做命名空间级迁移」方向一致 |
| B 迁移 | 把 `user/preferences`、`user/entities` 迁到 `memory/{kind}/` | 62 条迁移 + `find_entry` 路径 + 前端分类树 + 与 ADR-034 方向相悖 | 与 ADR-034 冲突 |

取 A。

- `pipeline.rs:389` 的 `retrieve_merged` 池从 `[Agent, Memory]` 扩为 `[Agent, Memory, User]`；
- `DualLayerRetriever` 的偏置从单一 `memory_bias` 改为按命名空间：`Memory 1.15`（现状）、
  `Agent 1.0`、`User 0.95`；
- `User` 命名空间用更高门槛（组合分 0.56，对应语义 0.45），抑制宽泛画像条目在任意 query 上
  拿到中等相似度而挤占前缀；
- `user/archive/`、`memory/archive/` 继续由运维/系统路径判定排除（ADR-034 §1）。

不变量不新增。判据见 §5 的灰度指标。

### 2.2 写入契约：一条记忆等于正文加至少一条事实

所有写入走一个函数，三个调用者共用：即时工具、演化任务的 `apply_memory` / `apply_memory_merge`、
`RuleRecorder`。当前 `RuleRecorder` 自己拼 `rule-{tool}-{class}-{ts}` 并直写 VFS，
是一条独立于演化路径的第二写入口，规则池的噪声由此产生。

```
remember(kind, id, content, facts[], confidence, source, evidence)
  校验 facts 非空；每条 subject 必须解析到 vfs_entities（无则先建实体）
  id 必须为 kebab-case 语义短名，沿用 sanitize_slug
  id 冲突时由 topic 约束定走向：同 topic 走 append / revise；
  无 topic 的条目（人工写入、一次性记录）才允许沿用 unique_memory_id 的后缀新建
  写 memory/{kind}/{id} 正文，正文末尾附 facts 声明块（供 I2 反查）
  写 vfs_facts：走 §2.3 的取代状态机
  返回被取代的旧事实，供调用方在回复里说明「已更新记忆 X」
```

`vfs_facts` 增两列：

```sql
ALTER TABLE vfs_facts ADD COLUMN state TEXT NOT NULL DEFAULT 'active';  -- active | superseded | conflict
ALTER TABLE vfs_facts ADD COLUMN superseded_by INTEGER;                 -- 指向取代它的 fact.id
CREATE UNIQUE INDEX uq_facts_value ON vfs_facts(subject, predicate, object, source_uri);
CREATE INDEX idx_facts_live ON vfs_facts(subject, predicate, state);
```

来源分级：用户口述 `1.0`、演化推断 `0.6`、模型自述 `0.4`。分级写进 `confidence`，
不写进正文摘要（正文不是判据载体）。

条目表只加**一列** `topic`（主题键，由写入方声明）；版本仍由 `_history` 目录派生
（文件数即 `rev - 1`）。`EntryMetadata.custom` 是运行时字段、SQLite 后端不持久化它，
所以凡要**查询**的属性必须建列；但能派生的不建。

**修正（2026-12-08 实测）**：本决策初稿认为主题可以从 `vfs_facts` 的
`(subject, predicate)` 派生。实测推翻——那是条目的**实体关系**（「用户｜要求」
「首次失败｜错误」），54 组候选全是这类噪声，不能回答「这条记忆讲什么」。
主题必须由写入方声明，落 `vfs_entries.topic`（ADR-063 §8 的 B 路）。

加列共三处，走 ADR-060 的版本化迁移：

- `vfs_entries.topic`：主题键（写入侧声明，重组按它判同主题）；
- `vfs_facts.state` / `vfs_facts.superseded_by`：取代状态机；
- `executions.injected_uris`：消费回执（§2.6）。

**「单活值」不能建唯一索引**：存量库实测已有 50 组同 `(subject, predicate)` 多值，建
`CREATE UNIQUE INDEX ... WHERE state='active'` 会让服务起不来。约束因此落在
`FactsRepo::put` 这条代码路径上，并由 I1 验收 SQL 复核。值级唯一（含 `source_uri`）
可以建索引：存量 2223 行里 0 组重复。

### 2.3 自洽契约：同主题单活值，取代而不删除

```
put_fact(subject, predicate, object, conf, source_uri):
  live = 同 (subject, predicate) 且 state = 'active' 的行
  无 live                     → INSERT active
  live 中有相同 object        → UPDATE confidence = max(conf), updated_at
  conf > max(live.confidence) → INSERT active；旧行 state='superseded', superseded_by=新 id
  conf = max(live.confidence) → INSERT conflict（两种说法平票，留给演化裁决）
  conf < max(live.confidence) → INSERT superseded（记录在案，但不进上下文）
```

三条不变量：

- **I1 单活值**：`(subject, predicate)` 下 `state='active'` 的行数不超过 1；
- **I2 记忆有据**：每条活跃记忆至少有一条 `source_uri` 指向它、且 `state='active'` 的事实；
- **I3 取代有链**：`state='superseded'` 的行必须指向存在的 active 行。

### 2.4 修订契约：六动作、主题键、版本链、限频

**动作集**。在现有 create / merge / archive 之外补三个：

| 动作 | 语义 | 正文 | 重建向量 | 触发者 |
|---|---|---|---|---|
| `create` | 新主题 | 新建 | 是 | 即时 / 夜间 |
| `append` | 同一结论的新证据、补充边界 | 否（只加 evidence 块） | 否 | 即时 |
| `revise` | 结论变了，改写正文 | 是 | 是 | 双向 |
| `split` | 一条含多个主题，拆开 | 两条新条目 | 是 | 夜间 |
| `merge` | 多条并一条 | 目标改写 | 是 | 夜间 |
| `archive` | 归档 | 否 | 删 | 夜间 |

`append` 是本次新增里最重的一个：它不动正文、不动 L0、不重建向量，因此可以当场写，
成本接近零。而「同一件事又被验证一次」是最高频的更新形态，现状只能变成一条新记忆。

`apply_plan` 放开规则与记忆的动作白名单（`evolution_task.rs:680` 的 `if r.action != "add"`
扩展为 `add | revise | merge`，并要求 `revise` 带 `reason`）。

**主题键**。查重从「模型比对文本」改成数据库约束：

```
topic_key = normalize(主 fact 的 subject) + "|" + normalize(predicate)
```

- 写入时把 `topic_key` 作为主事实的 `(subject, predicate)` 落进 `vfs_facts`（**不建条目列**）；
- 同 `topic_key` 已有活跃条目（`FactsRepo::topic_owner` 命中）时禁止 `create`，
  必须走 `append` / `revise` / `merge`，或显式声明「这是不同主题」并给出理由（落 `related` 边）；
- 兜底双判据：`topic_key` 未命中但向量相似度大于 0.78 时，也强制走「修订提议」而不是静默新建。

归一化只按名字（压空白、小写），不做向量聚类与别名传播，与 ADR-059 的实体消解口径一致。
宁可漏合并，不要错误合并。

**版本链**。沿用 `_history` 既有约定（`core/src/role_store.rs` 的 `HISTORY_PREFIX = "_history"`）：

```
memory/{kind}/{id}                     当前版：清单与检索只见这里
memory/_history/{kind}/{id}/{rev}.md   历史快照：由 is_operational_path 排除出清单与检索
```

版本号不落列：`rev` 由 `_history` 下的文件数派生（`rev = 文件数 + 1`）。每次 `revise`
前把当前版本写入 `_history`，`split` / `merge` 的来源 id 写在快照首行。
保留策略：留最近 3 版与首版，压缩后只留首版与最新版。

**限频**。`append` 不设限（同一 evidence 幂等去重），`revise` 同一 id 每 7 天最多 1 次，
超出转待确认。删除闸门已经把「过删」改成了「欠删」，修订不能重犯同一个错误。

三条不变量：

- **I4 版本链**：`_history` 中该条目的快照可按序号连续读回，且每条快照首行有 `reason`；
- **I5 主题唯一**：同 `(subject, predicate)` 的 `state='active'` 事实不超过 1 条
  （`FactsRepo::put` 维护，`violating_topics()` 复核）；
- **I6 修订有因**：每次 `revise` 必须在写入 `_history` 的快照首行写明 `reason` 与
  `trigger ∈ {evidence, conflict, split, merge, consumption}`。修订理由属于历史，
  不属于当前版，因此不占当前条目列。

### 2.5 读取契约：两层分离，门槛与排序分离

ADR-012 的硬约束是「会话内不得重新加载 injectable」，本决策不改它。
前缀（`injectable_snapshot`）语义保持原样：会话首轮固化、压缩点重建。

新增的是一个**尾部动态段**，位置与「## 当前待办」相同（`core/src/agent/agent_core.rs`
的 `assemble_context`，当前用户消息之前）。待办段已是每轮注入的既有形态，
本决策只复用这个位置与机制：

```
每轮 assemble_context：
  以最近 3 条用户输入拼接为 query
  retrieve_merged(query, [Memory, Agent, User], top_k * 2, 分档组合分门槛)
        门槛按命名空间：Memory / Agent 0.48（现状），User 0.56
  过滤 state='conflict'、过滤已 superseded 的条目
  排序：组合分 × 命名空间偏置 × (0.85 + 0.15 × confidence)
        confidence 取该条目 active 事实的 max(confidence)；无事实的条目不满足 I2，不进池
  取 top_k，按总字符预算封顶（建议 1200 字符）
  渲染为「## 相关记忆」，插在当前用户消息之前
  对每条命中执行 touch_access（真进上下文才计数）
```

门槛仍只作用于组合分（`compute_combined_score`，`retriever.rs` 的 `0.8 × semantic + 0.2`），
`confidence` 只进排序，不进门槛。门槛判相关性，`confidence` 判可信度；两者混用会让
低置信条目永远进不来，那是另一种形式的黑洞。

前缀不因新写入而重建，因此缓存不受影响：前缀逐字节不变，动态段本来每轮都是新内容。

### 2.6 消费回执：把命中与结果接起来

`executions` 增 `injected_uris TEXT`（JSON 数组），在工具执行前把当轮动态段与前缀里的
`memory/`、`agent/learned/` 条目 uri 写入。字段存在即可回答两个问题：

```sql
-- 这条规则命中后的成功率（与同工具基线比较）
SELECT value AS uri, COUNT(*) AS n, AVG(success) AS succ
  FROM executions, json_each(executions.injected_uris)
 WHERE value LIKE 'tianyan://agent/learned/%'
 GROUP BY 1 HAVING n >= 10;
```

演化材料（`build_review_input`）增四段，全部是算出来的数，不是提示词里的固定断言：

| 段 | 内容 | 用途 |
|---|---|---|
| A 库存自检 | 各注册表总数与本次实际列出条数，示例格式：`memory 171（列 171）· 规则 119（列 119）· 技能包 81（列 20）· 角色 7（列 7）` | 覆盖度自曝，清单截断不再静默 |
| B 零命中 | 近 30 天 `access_count = 0` 的活跃条目，按存在天数降序，限 20 条，标注来源 | 淘汰依据 |
| C 上一期回看 | 上一期 `add` / `update` 的条目在本期的 `access_count`、是否被取代 | 判断上期判断是否有效 |
| D 冲突与重复 | I1 违反清单、同 `topic` 多条目、共享实体候选 | 修订与合并依据 |

清单采集同时改两处：每类注册表独立配额（不再由 memory 吃满 200 条），
目录型技能包也列（读 `SKILL.md` 的 L0），总量超限时按「最近变更 / 从未命中 / 存在天数」排序取样，
而不是按 URI 字典序。

### 2.7 淘汰：数据通道与内容通道分离

现状只保留「下一期仍提议才执行」的内容通道，而每期材料是水位线增量、焦点不同，
模型几乎必然不再提同一主题，于是全部撤回（2026-12-07 的周期：确认 0、撤回 3）。
结果是只增不删，活跃规则 119 条里 50% 从未进过上下文。

| 通道 | 判据 | 是否过闸门 |
|---|---|---|
| 数据通道 | `access_count = 0` 且存在超过 30 天，且 `source` 为系统写入 | 不过 |
| 内容通道 | 怀疑被取代或内容重复 | 过（跨期确认，或由 I1 冲突裁决） |

数据通道判的是「没有消费」，不是「内容不好」，因此不触碰 ADR-017 已否决的打分与 Jaccard 门控。
人工写入的条目（`source = manual`）不进入数据通道。

---

## 3. 生效链路

三段分别压缩，闭环才成立：

| 段 | 目标 | 做法 |
|---|---|---|
| 对话到写入 | 同一轮内 | `append` / `revise` 走即时工具（§2.4 动作集），不再只等每日任务 |
| 写入到可检索 | 写入后立刻 | `write_abstract` 完成后对 `memory/`、`agent/learned/` 立即调用 `update_summary_vectors`（L1 缺失时以 L0 顶替，摘要任务后续补齐） |
| 可检索到进上下文 | 下一轮 | 尾部动态段（§2.5） |

成本：写入时同步嵌入带来一次额外 embedding 调用。若需要压缩成本，只对
`kind ∈ {preference, decision}` 立即建向量，其余沿用 6 小时任务。

---

## 4. 代价与已知限制

- **这是一次 schema 加列**（`vfs_entries` 四列加一个唯一索引、`vfs_facts` 两列、
  `executions` 一列）。加列走 ADR-060 的版本化迁移，旧库升级后新列取默认值，
  因此上线初期 `topic` 为空、`state` 全为 `active`，I2 与 I5 会先红一段时间，
  直到结构调整完成。判据不能在上线当周就要求全绿。
- **`User` 进池会带来宽泛画像的挤占风险**。缓解是更高门槛（0.56）与 0.95 偏置，
  但门槛值需要用实测批次分布校准，不是一次性常量。校准时点见 §8。
- **事实声明质量取决于写入方**。`subject` / `predicate` 写糊了，主题键就失效，
  同主题仍会分裂。可校验的部分（subject 能否解析到实体、predicate 是否为空）由代码拒绝；
  语义质量只能靠示例与事后回看（C 段）。
- **主题键归一不做向量聚类**，换一种说法就是两个主题。这与 ADR-059 的实体消解取舍一致：
  宁可漏合并，不错误合并。
- **`_history` 按修订次数增长文件数**。保留策略限定为 3 版加首版，但高频修订的条目仍会
  产生可观的小文件。
- **写入时同步嵌入增加一轮请求延迟与 token 成本**，见 §3 的收敛选项。
- **尾部动态段每轮变化**。它不破前缀缓存，但该段 token 每轮都付；预算上限是硬约束
  （建议 1200 字符），否则会长成第二份清单。
- **人工编辑未被自动机制覆盖**：`source = manual` 的条目不自动淘汰，也不自动修订。
  这是有意的：人工写入的内容不该被模型判断悄悄改掉。
- **结构层覆盖率仍受短条目限制**（ADR-059 的 400 字节门槛）。本决策要求写入时声明事实，
  补的是新写入；存量短条目需要一次性回填（由 tools-ops 脚本 + 一次批量抽取完成）。

---

## 5. 验收

### 5.1 SQL 不变量（全部应返回空集或达到阈值）

```sql
-- I1 单活值
SELECT subject, predicate FROM vfs_facts WHERE state='active'
 GROUP BY 1,2 HAVING COUNT(*) > 1;
-- I2 记忆有据
SELECT e.uri FROM vfs_entries e
  LEFT JOIN vfs_facts f ON f.source_uri = e.uri AND f.state='active'
 WHERE e.uri LIKE 'tianyan://memory/%' AND e.is_directory=0 AND f.id IS NULL;
-- I3 取代有链
SELECT id FROM vfs_facts WHERE state='superseded'
   AND (superseded_by IS NULL
        OR superseded_by NOT IN (SELECT id FROM vfs_facts WHERE state='active'));
-- I5 主题唯一（I1 成立时由它推出：同主题只有一条活值，其 source_uri 即唯一活条目）
SELECT subject, predicate, COUNT(DISTINCT source_uri) AS owners FROM vfs_facts
 WHERE state='active' GROUP BY 1,2 HAVING owners > 1;
-- I7 回执连通
SELECT 1.0 * SUM(injected_uris IS NOT NULL AND injected_uris != '[]') / COUNT(*) FROM executions;  -- > 0.9
```

I4（版本链）与 I6（修订有因）以单测覆盖，不进 SQL：版本号由 `_history` 下快照文件数
派生，理由写在快照首行，两者都不落 `vfs_entries` 的列。

### 5.2 单测与判别力

每条不变量配一个反向注入用例，把行为改回旧形态必须变红：

| 用例 | 反向注入（必须红） |
|---|---|
| `test_put_higher_confidence_supersedes_older`（已实施） | 跳过 supersede 写入（`if replaced > 0` 短路） |
| `test_put_clears_legacy_multiple_live_values`（已实施） | 同上 |
| `test_put_equal_confidence_records_conflict`（已实施） | 平票分支改为「取代」 |
| `test_schema_migrations_add_closure_columns`（已实施） | 删掉 `MIGRATIONS` 里任一列迁移 |
| `test_same_topic_forbids_create` | 恢复 `unique_memory_id` 的后缀新建分支 |
| `test_rule_revise_action_applied` | 还原 `evolution_task.rs:680` 的 `!= "add"` continue |
| `test_history_written_on_revise` | 跳过 `_history` 快照写 |
| `test_memory_injected_before_current_user_message` | 把动态段改回只在首轮注入 |
| `test_written_memory_retrievable_same_turn` | 去掉写入后的 `update_summary_vectors` 调用 |
| `test_execution_records_injected_uris` | 不写 `injected_uris` |

端到端用例必须用真实后端（`SqliteBackend`），不用 `MockVfs`：mock 不维护目录树，
会掩盖「条目不可达」类缺陷（ADR-034 记录的删除通道失效正是这么漏掉的）。

### 5.3 四周灰度判据

| 指标 | 当前 | 目标 |
|---|---|---|
| 活跃条目近 30 天命中率（`last_accessed` 在 30 天内） | 规则 50%、画像 0% | 规则 > 70%、画像 > 50% |
| 零命中且超 30 天的活跃条目数 | 未统计 | 单周期下降 |
| 写删比（新增 / 归档） | 远低于 0.3（欠删） | 0.3 至 1.0 |
| 同主题活跃条目数 | 规则存在 3 条并存 | 0（I5 恒为空） |
| `revise` 频次 | 无此动作 | 每条目每月中位数 ≤ 1，单条 ≤ 4 |
| 对话纠正到下一轮可见 | 最坏 30 小时加一次压缩 | 同一会话下一轮 |

---

## 6. 与既有决策的关系

| 决策 | 关系 |
|---|---|
| ADR-001（VFS 双层摘要） | 不改。事实与版本链都是 VFS 条目的结构补充，不新建检索管道 |
| ADR-012（注入快照固化） | 前缀语义不变；新增的尾部段与「当前待办」同位置，不重新加载 injectable |
| ADR-017（统一自演化） | 三阶段编排保留。补的是采集覆盖面、产出结构与回执；不恢复打分/Jaccard 门控 |
| ADR-018（会话权威 SQLite） | 不改。会话仍不经 VFS |
| ADR-034（记忆生命周期治理） | 沿用其消费面分离与 `find_entry` 修复；本决策选「扩检索池」而非「迁移内容」，与其「不做命名空间级迁移」一致 |
| ADR-035（会话工作集） | 尾部动态段经由工作集写路径，不旁路 |
| ADR-047（工具输出 spill） | 不相关，但同一侧原则：控制点在写入侧，不在组装侧事后裁剪 |
| ADR-053（上下文自治） | 压缩点仍是前缀刷新点，尾部段与压缩无耦合 |
| ADR-059（结构层） | 直接复用 `vfs_facts` / `vfs_entities`；把事实从「事后反抽的派生索引」补成「写入时声明的一等结构」，两条路径同表同口径 |

---

## 7. 关键文件

- `core/src/common/types/memory.rs`：`MemoryCategory::storage_path`、`MemoryEntry`
- `core/src/common/types/metadata.rs`：`EntryMetadata`（其 `custom` 不落库，结构信息必须建列）
- `core/src/common/types/uri.rs`：`memory_paths::is_operational_path`（`_history`、`archive` 排除）
- `core/src/db/sqlite_db.rs`：`MIGRATIONS` v3 到 v7（`vfs_facts.state` / `superseded_by`、
  值级唯一索引、活值索引、`executions.injected_uris`）
- `core/src/db/facts.rs`：`FactsRepo`（`put` 取代状态机 / `topic_owner` / `facts_of` /
  `conflicts` / `violating_topics`）
- `core/src/vfs/vfs_impl.rs`：写入后同步 `update_summary_vectors`
- `core/src/agent/agent_core.rs`：`assemble_context` 尾部动态段（与待办段同位置）
- `core/src/observability/rule_recorder.rs`：改走统一 `remember`，过滤未知工具名
- `core/src/observability/execution_log.rs`：写 `injected_uris`
- `plugins/policy-context/src/context/pipeline.rs`：检索池加 `User`、按命名空间偏置
- `plugins/policy-context/src/context/retrieval/retriever.rs`：偏置与门槛分档
- `plugins/task-evolution/src/evolution_task.rs`：动作集放开、清单分类配额、材料四段
- `plugins/task-builtin/src/summary_task.rs`：短条目结构抽取策略（与 §2.2 同表）
- `server/src/evolution_executor.rs`：综述会话标记（统计时排除自消费）

---

## 8. 未决项

- `User` 命名空间的门槛与偏置需要实测校准：先按本文的 0.56 / 0.95 上线，两周后用
  `doc_access` 的批次分数分布重定。
- 规则是否从 `injectable_snapshot` 移出到尾部动态段，牵动 ADR-012 的前缀构成，
  本决策不动，留作独立评估。
- 存量短条目的结构回填范围与成本未定，需要在真实库上先跑一次抽样。
- 存量条目没有事实（结构层覆盖率缺口），因此 `topic_owner` 查不到它们：同主题禁止
  新建的约束对存量条目暂时空转，要等结构回填（§8 上一条）后才能生效。

---

## 9. 实施进展

### 2026-12-08：§2.1 与 §2.5 落地

| 项 | 落地形态 |
|---|---|
| `ContextPort` 新方法 | `load_turn_memories(query, limit) -> Vec<TurnMemory>`，默认实现返回空（不注入该段）；`NullContextPort` 显式实现同一降级语义 |
| 尾部段渲染 | `ContextAssembler::render_turn_memories`：单条压成一行并截断到 200 字符，总预算 1200 字符，至少渲染一条（否则零命中统计会失真），标题报实际渲染条数 |
| 组装位置 | `Agent::assemble_context` 在拿 `state` 读锁**之前**检索，结果与「当前待办」拼成同一个尾部段，插在最后一条用户消息之前 |
| 检索池 | `turn_memory_namespaces()` = `[User, Memory, Agent]`；前缀那段仍为 `[Agent, Memory]` |
| 命名空间分档 | `user_bias = 0.95`；`threshold_for(User)` 在组合分门槛上加 `USER_EXTRA_THRESHOLD = 0.08` |
| 消费记账 | `load_turn_memories` 对每条命中调 `touch_access`（进上下文才算被使用） |

**偏离 §2.1 原文的一处**：原文写的是把 `pipeline.rs:389` 的池子扩为 `[Agent, Memory, User]`，
落地时改为**只扩尾部段、前缀保持 `[Agent, Memory]`**。理由有两条：同一画像条目若同时进
前缀与尾部段，同一段会话里会重复注入两遍；画像的时效性需求本来由尾部段解决，
放进前缀等于让会话首轮那次检索决定整段会话能看到哪些偏好。

### 判别力验证

新用例 5 个（`render_turn_memories` 三条 + 尾部段位置一条 + 空结果不注入一条），
另加 2 个策略侧用例（检索池覆盖 `User`、`User` 门槛更高）与 1 个空 query 不检索用例。
两次反向注入均按要求变红后恢复：

- 把 `memory_summary` 强制置 `None`（等于关掉尾部段）→ 位置用例红，其余 4 条仍绿；
- 把 `User` 移出 `turn_memory_namespaces()` → 池覆盖用例红，其余 87 条仍绿；
- 把标题条数从「实际渲染数」改回「候选数」→ 预算用例红，其余 4 条仍绿。

验收口径：`cargo test -p tianyan-core --lib` 1359 通过；`cargo test -p tianyan-policy-context` 88 通过；
`cargo clippy --all-targets` 无新增告警。

### 2026-12-08：§2.2 的 schema 与 §2.3 的状态机落地

| 项 | 落地形态 |
|---|---|
| 迁移 | `MIGRATIONS` v3 到 v7：`vfs_facts.state`、`superseded_by`、值级唯一索引与活值索引、`executions.injected_uris`。一条迁移只放一条 DDL（`ADD COLUMN` 没有 `IF NOT EXISTS`，batch 内首次失败会中断后续语句） |
| 取代状态机 | `FactsRepo::put`（`core/src/db/facts.rs`）：同值刷新置信度不叠行、高置信取代、平票记 `conflict`、低置信记 `superseded`；全程单事务，避免「旧值已取代、新值没插进去」 |
| 主题归属 | `FactsRepo::topic_owner(subject, predicate)`：主题键不落条目列，由活值事实的 `source_uri` 派生 |
| 复核入口 | `violating_topics()`（I1）、`conflicts(limit)`（演进材料 D 段）、`facts_of(uri)`（按条目看证据） |

**相对 §2.2 原文的一处修正**：原文给 `vfs_entries` 加了 `topic` / `rev` / `predecessor` /
`source` 四列与一个唯一索引。落地时全部取消，改为派生：主题由活值事实的
`(subject, predicate)` 给出，版本由 `_history` 下的快照文件数给出，来源写在事实的
`source_uri` 与条目正文的声明块里。理由有两条：`EntryMetadata.custom` 本来就不落库，
而「能派生的不重复存」是既有纪律（`derived-state-no-redundant-flag`）；条目表少四列就
少四处「列与事实不一致」的维护面。

### 判别力验证（批次 2）

新增用例 7 个（状态机四个分支 + 存量多活值清账 + 迁移列 + 幂等初始化）。一次反向注入：
把 `if replaced > 0` 短路成 `if false && replaced > 0` → 取代用例与存量清账用例同时变红，
其余 5 条仍绿；恢复后全绿。

### 2026-12-08：§2.2 的写入契约与 §3 的「写入即可检索」落地

| 项 | 落地形态 |
|---|---|
| 写入器 | `core/src/memory/writer.rs` 的 `MemoryWriter::write`：一次调用写正文（含事实声明块）、写 L0、逐条 `put` 事实、**立即重建向量** |
| 结构化存储注入 | `TaskContext.db: Option<Arc<Database>>` + `with_db()`；装配层（`server/src/lib.rs`）注入，核心单测走 `None` 降级 |
| 演化写入 | `apply_memory` 改走 `MemoryWriter`；`MemoryPlan` 增 `facts: Vec<PlannedFact>`，提示词的输出格式与写前原则都要求「每条记忆至少声明一条事实」 |
| 来源分级 | 演化写入用 `EVOLUTION_CONFIDENCE = 0.6`（用户口述 1.0 / 演化 0.6 / 模型自述 0.4） |

降级语义（三处都 `warn!`，不静默、不阻断）：未注入结构化存储 → 只写正文；事实为空 →
正文照写但不参与主题唯一性判断；建向量失败 → 正文与事实照写，等摘要任务补齐。

**这一步把 §3 的第二段压掉了**：以前写入后要等摘要任务（6 小时一轮）才建向量，期间
条目检索不到；现在写入完成即可被检索。剩下的延迟只有「对话到写入」那段（仍只有每日
演化任务）。

### 判别力验证（批次 3）

新增用例 4 个（写入器三条：正文与摘要落库 / 高置信取代 / 无事实仍落正文；演化侧一条：
结构化事实落库）。反向注入：把 `apply_memory` 传给写入器的 `facts` 换成空列表 →
结构化事实用例红，其余 52 条仍绿；恢复后全绿。

### 尚未落地

即时工具（对话内写入，`ToolContext` 需要拿到 `FactsRepo`，属装配改动）、
`RuleRecorder` 改走写入器与幻觉工具名过滤、`apply_memory_merge` 的改写路径、
§2.4 的动作集与主题键硬约束、§2.6 的 `injected_uris` 写入与材料四段、§2.7 的淘汰双通道。

**闭环现在的形状**：「读得到」成立、「事实层自洽」成立、「写入后立即能检索」成立；
缺的只剩**对话内即时写入**与**消费回执**。也就是说：从演化任务写入到下一轮可见已经
是一步（不再等 6 小时），但用户当场纠正仍要等每日任务。

### 2026-12-21：§9 的「即时工具」落地（`remember`）

| 项 | 落地形态 |
|---|---|
| 工具 | `remember`（core 内置，`core/src/agent/tool_registry/memory_ops.rs`）：参数 `category`（只收 preference / fact / decision）、`topic`、`content`、`facts[]`（≥1 条 subject｜predicate｜object）、`basis`（`user` → 置信度 1.0 / 缺省 `inferred` → 0.4）、`importance`、`id` |
| 装配 | `ToolContext.database`（`Option<Arc<Database>>`）+ `ToolRegistry::with_database`；`AgentBuilder::build` 在 `with_background_task_db` 同一点注入同一份 `Database` |
| 同主题不新建 | 先查 `FactsRepo::topic_owner`（首条事实的 `(subject, predicate)`——§2.4 主题键），未命中再查 `vfs_entries.topic`（ADR-063 主题列）；命中即改写该条目（结果 `action=revise`），不新建 |
| 其余闸 | 会话配额 `SESSION_REMEMBER_QUOTA = 8`（超出拒绝，留给每日演化）；facts 必填；`source="session"` |
| 写路径 | `MemoryWriter::write`（正文 → L0 → 事实取代状态机 → 立即重建向量）；`WriteOutcome` 的 `facts_written / superseded / vector_indexed` 回给模型 |

测试：`core/src/agent/tool_registry/memory_ops_tests.rs`（7 条：facts 必填 / 类别白名单 /
正常写入 / 同主题 revise / basis 置信度 / 会话配额 / 未装配报错 / 主题列命中）。

**尚未落地不变**：`RuleRecorder` 改走写入器与幻觉工具名过滤、`apply_memory_merge` 的
改写路径、§2.4 的动作集与主题键硬约束（六动作 / `_history` 版本链 / 限频）、§2.6 的
`injected_uris` 写入与材料四段、§2.7 的淘汰双通道。

### 2026-12-23：关系词表 v0（写入侧约束）

见 [memory-ontology](../memory-ontology.md)。要点：16 个受控关系 `MemoryRelation`
（`core/src/common/types/memory.rs`，含中文别名归一）；`remember` 与演化任务的
`facts.predicate` 必须是词表 id / 中文别名（`remember` 词表外 `invalid_input` 拒收，
演化任务词表外跳过）；`FactsRepo::put` 按基数分叉——单值关系（definition / purpose /
location / source）沿用 §2.3 的取代状态机，多值关系（constraint / preference / …）
允许多条 `active` 并存、不再互相取代；**I1 的适用范围因此收窄到单值关系 + 词表外旧谓词**
（`violating_topics()` 同步收窄）。
