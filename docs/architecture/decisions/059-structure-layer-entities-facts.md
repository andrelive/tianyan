# ADR-059：结构层（实体 / 事实 / 共享实体弱边）

- 状态：已实施（2026-12-06）
- 影响面：`core/src/vfs/summary/engine.rs`（`StructuredSummary` + `generate_structured`）、
  `core/src/db/sqlite_db.rs`（三张表）、`plugins/storage-sqlite`（`replace_structure` + 弱边合成）、
  `plugins/task-builtin/src/summary_task.rs`（接入）

## 1. 问题

VFS 只有三个维度：**文本（L2）、摘要（L0/L1）、向量相似度**。没有「结构」——
实体、关系、事实都不落库，于是同一批文本被三个消费者各自重新解析：

| 消费者 | 它解析出的东西 | 结果去哪 |
|---|---|---|
| 摘要任务 | 「讲了什么」（L0/L1） | 实体/关系/冲突全部丢掉 |
| 演化任务 | 清单 + 会话增量 → 现场判断重复/该删 | 无事实基线，只能凭印象（29 天写 243 / 删 236，原地摆动） |
| `related` | 正文里的 `tianyan://` | 只有 18/1723 条有，图为空 |

根因不是缺图数据库，而是**缺结构层**：知识只能被读，不能被维护。

## 2. 决策

**摘要任务一次调用同时产出摘要与结构**（不新建解析管线，不新建 LLM 任务）：

```
摘要任务（6h，已有）
  └─ 长内容（≥ ABSTRACT_TOKEN_LIMIT）：
       LLM 输出 JSON：{ abstract, entities[], facts[] }
       ├─ L0（已有）        ├─ L1 概览（仍走 generate_overview，不合并）
       ├─ 向量（已有）      └─ 结构三层表（新增）
  └─ 短内容（< 100 token）：全文直用、**跳过结构抽取**（零 LLM 调用的既有契约）
```

### 三张表（可重建的派生索引）

| 表 | 内容 | 生命周期 |
|---|---|---|
| `vfs_entities` | `(id, kind, name, aliases)`；`id` = 归一化名（压空白 + 小写） | 无主实体随删除清理 |
| `vfs_entry_entities` | `(uri, entity_id, salience)`：条目 ↔ 实体 | 删除条目按前缀级联 |
| `vfs_facts` | `(subject, predicate, object, source_uri, confidence)` | 按 `source_uri` 覆盖写 |

`replace_structure(uri, entities, facts)` 是同事务「先删后插」的覆盖写——正文改了要整体替换，
增量合并会留下已从正文消失的实体与事实。

### 共享实体弱边（`relates`）

`relations_slice` 在 **depth = 1** 时，对与根共享任一实体的条目合成 `relates` 边：

- 权重 **0.3**（显式引用 1.0 / 代码提及 0.6）——共享概念不等于互相引用；
- **无 evidence**（它不是正文里的显式引用，不能伪造出处）；
- **不做多跳扩展**——「共享实体的共享实体」会指数爆炸；
- `kinds` 过滤不含 `relates` 时完全不出。

## 3. 代价与已知限制

- **短规则没有结构**：不足 100 token 的条目跳过抽取（保住「短内容零 LLM 调用」的
  既有契约与测试）。规则/记忆多为短条目——这是结构覆盖率的主要缺口，后续可由
  「写作侧自带实体」或「独立的短条目补齐任务」补，但不在本 ADR 范围。
- **实体消解只按名字归一**（小写 + 压空白），不做向量聚类、不做别名传播——
  换个说法就会成为两个实体。宁可漏合并，也不要错误合并（错误合并会让弱边连错）。
- **事实质量依赖 prompt**，只在「明确陈述」上抽（条件→做法 / 结论 / 约束）；
  案例类条目的事实可能偏少，按 `kind` 过滤留作后续优化。
- 长内容的 prompt 增加约 300 token、输出增加约 200–500 token；摘要任务 6h 一次、
  只处理缺层/变更条目，增量成本可忽略（首次全量会一次性处理存量）。

## 4. 验收

1. `parse_structured_summary`：允许前后说明文字；坏 JSON 返回 `None`；缺字段默认空数组；
2. `replace_structure` 覆盖写：旧实体关联与事实被整体替换；删除条目后关联/事实/无主实体级联清理；
3. 弱边：共享实体 → `relates` 且权重 0.3、无 evidence；depth=2 不合成；`kinds` 过滤生效；
4. 摘要任务：长内容的 `abstract` 字段成为 L0；短内容仍全文直用且**零 LLM 调用**。

## 5. 演化任务消费结构（追加）

演化任务阶段 0 新增 `collect_structure`：读 `structure_overview(20)`（实体统计 /
重复候选 / 事实分布），渲染成【知识状态】段注入综述 prompt；无数据时给占位文本，
照常按清单治理（结构层不可用不应让演化停摆）。

prompt 增加第 5 条约束：**重复候选先核对再合并**（确属重复用 merge，不要另写一条）；
同一主体的多条事实若互相矛盾，以证据更强者为准，并在 `summary` 说明取舍。

这让「删改依据」从「模型凭印象回忆清单」变成「对着结构候选核对」——演化摆动的根因
（没有事实基线）在这里被正面处理。

**已知限制**：结构覆盖率取决于摘要任务对长内容的抽取；短规则仍无实体，重复候选会漏。

**明确不做**：注入端自动 1 跳扩展（把邻居摘要拼进 system 前缀）——见
[REJECTED.md](REJECTED.md) #23：前缀是每轮固定成本，且注入是模型无法拒绝的。
结构层只经 `related` 工具按需调用。

## 6. 补齐机制（追加）

结构层最初只在「摘要第一次生成且成功」这一条路径上产生数据：短内容跳过、解析失败、
写入失败都只留 `warn`，而 `needs_summary` 只看摘要层——摘要齐全后条目**永久无结构**，
覆盖率会停在首轮水平。

现在：

- `needs_summary` 增加判据：摘要齐全、内容未变、`Detail.size >= STRUCTURE_MIN_BYTES`
  （400 字节，按字节判是为了扫描阶段不读正文）且 `has_structure(uri) == false`
  → 需要处理（只补结构）；
- `process_uri` 发现摘要已新鲜 → 走 `fill_structure_only`：读正文 → 一次调用抽实体/事实
  → 覆盖写；**抽取或写入失败不记 processed**，下一轮扫描重试；
- 短内容（< 400 字节）直接记 processed，保住「短内容零 LLM 调用」的既有契约。

## 7. 后续演进（2026-12-23）：摘要任务不再抽 facts

记忆本体 v0 落地后，**事实（断言）只由写入者声明**（`remember` / 演化任务的
`MemoryPlan.facts`，受 16 个受控关系约束，见 [memory-ontology](../memory-ontology.md)）。

- `SummaryEngine::generate_structured` 不再产出 `facts`（`StructuredSummary.facts`
  与 `ExtractedFact` 删除）；
- `replace_structure(uri, entities, facts)` → `replace_entities(uri, entities)`：
  只替换 `vfs_entry_entities`，**不触碰 `vfs_facts`**（此前的 `DELETE ... WHERE source_uri`
  会把 writer 写的词表断言冲掉，置信度也被重置成 0.6 / active）。

实体（`vfs_entities` / `vfs_entry_entities`）仍由摘要任务维护；事实层归写入者。
