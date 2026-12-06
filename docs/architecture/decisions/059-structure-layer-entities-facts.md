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
