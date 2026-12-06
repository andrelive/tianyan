# ADR-058：知识关系图（`related` 工具 + `vfs_relations` 派生索引）

- 状态：已实施（2026-12-05）
- 影响面：`core/src/vfs/relations.rs`（新）、`core/src/vfs/traits.rs`（`StorageBackend` 能力扩展）、
  `core/src/db/sqlite_db.rs`（`vfs_relations` 表）、`plugins/storage-sqlite`（SQL 实现）、
  `core/src/agent/tool_registry/knowledge_ops.rs`（`related` 执行）、工具注册与描述

## 1. 问题

A（统一存放点）已由 VFS 达成：1,723 条条目、5.07 MB 正文、统一 URI + 向量检索。
B（多跳查询/理解）缺两样东西：

- **动词**：只有 `search_vfs`（按语义找入口）与 `vfs_read`（读正文），没有「从入口往外走」；
- **边**：正文里出现 `tianyan://` 引用的条目只有 **18 条（1%）**——知识之间几乎没有显式关系，
  所以「改这个会影响谁」「这条规则从哪来」这类问题只能靠模型反复 grep/搜索。

## 2. 决策

新增**派生索引** `vfs_relations`（同一 SQLite 库，随 `SCHEMA_SQL` 建表）与独立工具 `related`。

- **不是第二套存储**：关系可从条目正文重建（`replace_relations` 覆盖式写入），
  内容权威仍是 `vfs_entries`；表只是「可重建的派生索引」，与 `executions` / `trace_spans` 同类。
- **不改内容写入语义**：抽取发生在 `related` 查询时（懒抽取 + 覆盖写），
  **不在 VFS write 热路径上加钩子**（会话 append 不走 VFS，记忆/规则写入频繁，钩子成本不划算）。
- **能力标记而非静默降级**：`StorageBackend::supports_relations()`；文件后端返回 `false`，
  工具据此明确报「当前存储后端不支持关系查询」，而不是返回空图让模型误判「没有关系」。

### 关系种类（v1）

| kind | 来源 | 权重 | 示例 |
|---|---|---|---|
| `cites` | 正文中的 `tianyan://...` URI | 1.0 | 规则引用某条记忆/ADR |
| `mentions` | 正文中的代码路径（`core/src/...rs` 等） | 0.6 | 文档提到实现文件 |

反向关系（被引用）不重复存：查询时按 `to_uri` 反查即得。

### 代码实体 id

代码侧统一为 `code://<仓库相对路径>`（不带行号——同一文件只一个节点）；
行号进 `evidence`（`<来源 uri>:L<行号>`），模型可据此定位。

### 一致性（条目生命周期）

关系是派生索引，但它**必须随条目生命周期同步**，否则 `related` 会把已删除的条目
当成邻居返回、把移动后的引用全部丢掉：

| 操作 | 行为 |
|---|---|
| 删除条目 | 级联清理 `vfs_relations`（`from_uri`/`to_uri` = 该 URI **或以其为前缀**）与 `vfs_aliases`（`new_uri` = 该 URI） |
| 移动条目 | `move_relations` 改写端点并写入别名 `vfs_aliases(old_uri → new_uri)`；**在删除源条目之前**执行（删除会级联清理源 URI 的边） |
| 抽取写入 | `replace_relations` 先把 `from`/`to` 按别名表解析到最新 URI —— 正文里的引用不会随移动改写，不解析会让懒抽取把移动改写好的边覆盖回旧 URI |

**别名为什么不能省**：正文是用户内容，移动条目时我们不改写它；没有别名表，
「引用方正文写着旧 URI」就会在每次懒抽取时把边重建回旧目标。别名表是「条目身份
稳定」的最小基础设施（演化任务会归档/合并条目，这个场景一定会发生）。

## 3. 契约

### 工具

```
related(uri, depth=1, kinds?, max_nodes=20)
```

- `depth`：1（默认，直接邻居）或 2；3+ 需显式给 `max_nodes` 且 ≤ 60（防子图爆炸）；
- `kinds`：只看某些关系种类（如 `["cites"]`）；
- 返回 `{ root, depth, nodes, edges, text, truncated }`：
  - `text` 是**模型主视图**（压缩、带出处、按关系分组），`nodes`/`edges` 给程序/前端；
  - 每条边带 `evidence`，无出处的边不输出（模型无法验证时宁缺）。

### 预算

- `text` ≤ 1.5 KB；节点 ≤ 20（默认）/ 60（显式）；
- 超出时 `truncated: true` 并在 `text` 末尾给「用 depth/kinds/max_nodes 收窄」指引。

## 4. 代价

- `StorageBackend` 增加 3 个方法（2 个带默认实现 + 1 个能力标记）——插件实现同步；
- `related` 每次查询会对根节点与 1 跳邻居做一次正则抽取（节点 ≤ 20，正文多为 KB 级），
  换取「边永不过期」，不需要额外的失效逻辑；
- 抽取是**文本级**：只认显式 URI 与代码路径，不做语义推断（宁缺勿滥，避免幻觉边）。

## 5. 验收

1. 抽取器单测：`tianyan://` 去尾部标点、代码路径识别、自引用排除、重复只计 occurrence；
2. 查询单测：1 跳/2 跳、方向（出/入）、`kinds` 过滤、`max_nodes` 截断；
3. 工具端到端：写入两条互相引用的条目 → `related` 返回带出处的邻域，`text` 含定位；
4. 降级：文件后端（`supports_relations=false`）→ 明确错误而非空结果。
