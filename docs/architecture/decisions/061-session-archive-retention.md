# ADR-061：会话归档与保留策略（两级软硬删除）

- 状态：已实施（2026-12-06）
- 影响面：`core/src/db/sqlite_db.rs`（迁移 v2）、`core/src/session/{store,manager,types}.rs`、
  `core/src/config/storage.rs`、`server/src/api/sessions/*`、
  `plugins/task-builtin/src/session_retention_task.rs`、`gui-native/src/{sessions,chat,types}.rs`

## 1. 问题

会话是数据库里最大的一块，且**只增不减**：实测 2026-12-06，库文件 1.08 GB，其中
`session_messages` 197,608 行 / 约 575 MB；GC 任务只管规则/记忆/向量对账，从不碰会话。
在此之前唯一的收敛手段是 `DELETE /sessions/{id}`——**不可逆**，用户不敢用，
于是所有会话永久堆在左栏时间线里（62 条会话里真正还在用的不到 10 条）。

缺的不是「删除」，而是**中间态**：一个「从列表拿掉、但还能找回」的位置。

## 2. 决策

### 2.1 归档是独立列，不是 header 里的字段

```sql
ALTER TABLE session_meta ADD COLUMN archived_at INTEGER   -- NULL = 未归档；epoch 毫秒
```

走 ADR-060 的版本化迁移（`MIGRATIONS` v2），`SCHEMA_SQL` 仍是 v1 基线不动。

**为什么不放 `header_json`**：会话列表要在 SQL 里过滤（默认不含归档）与排序，
`json_extract(header_json, ...)` 必须逐行解析 JSON——`first_request_tokens` 有过这个
先例（52 会话 / 13.6 万条时 1802 ms，每次列表刷新都付）。独立列让过滤变成 O(1) 判断，
并让「归档满 N 天删除」有可直接比较的时间戳。

不加索引：会话表百～千行级（实测 62 条），全表扫的代价远低于一条索引的写放大。

### 2.2 两个视图互斥，不提供混合

- `GET /sessions`（默认）：主列表，`archived_at IS NULL`，按最后消息时间倒序；
- `GET /sessions?archived=true`：归档视图，`archived_at IS NOT NULL`，按归档时间倒序；
- `POST /sessions/{id}/archive` 归档、`DELETE /sessions/{id}/archive` 取消归档。两者幂等。

**不提供「全部」混合视图**：归档的意义就是「从时间线里拿掉」，混在一起排会让用户
分不清哪些真的还在用；真要看全部，切一下视图就够了。

**重复归档不刷新时间戳**（`COALESCE(archived_at, ?2)`）：否则保留任务每跑一遍就把
「归档满 N 天删除」的倒计时往后推，归档会话永远删不掉。

### 2.3 两级保留：归档（软）→ 删除（硬）

| 阶段 | 判据 | 配置 | 默认 |
|---|---|---|---|
| 归档 | 最后活动早于 N 天 | `storage.session_archive_after_days` | 90 |
| 删除 | 归档时间早于 M 天 | `storage.session_delete_after_days` | 180 |

- 「最后活动」= 最后一条**可见**消息的 `ts`，无消息时退回 `created_at`（与列表排序键
  同一口径，ADR-056 的可见性条件必须同源）；
- `validate` 强制 `M > N`（除非 `M = 0`）：否则归档窗口为 0，等于直接删；
- 两值都设为 `0` 即完全关闭自动治理（手动归档/删除仍可用）；
- `storage.auto_cleanup = false` 是**总否决**：任务报 `skipped`，两级都不做。

执行者是定时任务 `session_retention`（24h，`plugins/task-builtin`）。它无条件注册
（关闭时自己报 skipped）：不注册的话，任务面板里连「为什么没清理会话」都看不到。
**默认值的实测依据**（2026-12-06 现网库）：主会话 66 条，90 天未活动 8 条
（最早 102 天前）、180 天未活动 0 条——首次运行只会归档那 8 条，不会删任何会话；
归档可从「已归档」取回，所以这个默认值不构成不可逆风险。

### 2.4 写路径：手动归档不经工作集，删除照旧经

- 手动归档：`SessionManager::set_session_archived` → `SessionStore::set_archived`。
  归档列**不参与工作集缓存**（工作集只缓存消息链与 header 镜像），改它没有需要失效的
  内存状态；而 `WorkingSetRegistry::ensure` 会把整条消息链读进内存（长会话 190 ms 级），
  为一次状态位改动付这个代价没有意义。归档也不改消息链，不存在与追加写的竞争。
- 删除：仍走 `SessionStore::delete` 的单事务级联（消息 + FTS + 子会话递归），
  与 `POST /sessions/{id}` 同一条路径。

### 2.5 真实库演练（出包前必做）

2026-12-06 在 **1.08 GB 生产库副本**上跑同一条迁移（`sqlite3 backup` 取一致快照）：

- `ALTER TABLE session_meta ADD COLUMN archived_at INTEGER` 耗时 **0 ms**（SQLite 只改
  schema，不重写数据）；
- 184 行存量全部 `archived_at = NULL`，`schema_migrations` 记为 `(1, 2)`；
- 同一副本上验证归档 SQL 的真实效果：归档 **8 条**（90 天未活动）→ 主列表 64 → 56、
  归档视图 8；取消一条归档后归档视图回到 7。

这条演练是 1.2.7 事故（`visible_from_seq` 迁移没真正落到生产库 → 会话列表整体空白）
留下的纪律：**含 schema 变更的版本，出包前必须用旧库副本跑升级并核对实际列**，
只信「新库单测全绿」不够——新库走的是 `SCHEMA_SQL` 建表，测不出「旧库缺列」。

## 3. 代价（诚实记账）

- **子会话不单独治理**：归档/删除只按根会话取候选，子智能体会话跟着父走。好处是语义
  简单（子会话是主会话的附属）；代价是「父会话很老、子会话很新」时整棵树一起归档。
- **`usage_logs` 不随会话删除**：它是成本账本（按时间/provider/模型聚合），删了会丢
  历史成本统计；代价是按 `session_id` 反查已删会话会得到孤儿行（`executions` 同）。
- **待办/目标不级联清理**：会话删除端点会清 `todo`/`goal`（`server` 持有那两个 store），
  但保留任务拿不到它们——批量删除的会话可能留下孤儿待办/目标文件。量级很小（归档满
  180 天的会话），暂不为此把两个 store 塞进 `TaskServices`。
- **快照目录靠任务显式清**：`snapshots/{session_id}` 不随 `session_messages` 消失，
  任务对每个删掉的会话调 `SnapshotManager::remove_session`；失败只告警（对象由快照 GC
  的孤儿清扫兜底）。
- **归档视图不显示未归档会话的「上次活动」**：排序键是归档时间，因为那个视图里
  「什么时候归档的」才是用户关心的顺序。

## 4. 验收

1. 迁移：老库（1.3.2 的 `session_meta`，无该列）升级后 `PRAGMA table_info` 含
   `archived_at`、存量行保持 `NULL`、台账推进到 v2；重复执行（模拟「DDL 成功但版本
   未记」）幂等不报错；
2. 归档：`list_meta` 不含、`list_archived_meta` 含、取消归档后回到主列表；
   不存在的会话归档 → `not_found`；
3. 重复归档不刷新时间戳（读回仍 < now − 9 天）；
4. `archive_idle_before` 只碰闲置未归档**主**会话：新鲜的不动、子会话不单独动、
   `evolution-%` 不动、已归档的保持原时间戳；
5. `purge_archived_before` 只删归档过期的根会话且**级联**子会话，未到期的归档保留，
   **未归档的老会话永不被删**；
6. API：归档后主列表少一条、归档视图多一条，响应带 `archived_at`；取消归档恢复；
7. 任务：`auto_cleanup=false` / 两个阈值为 0 时两级都不调用；正常路径 `processed`
   = 归档数 + 删除数；归档阶段失败 → 任务 `failed` 且错误消息带阶段名。
