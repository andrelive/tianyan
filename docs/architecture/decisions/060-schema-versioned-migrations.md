# ADR-060：Schema 版本化迁移（单一 DDL 事实源）

- 状态：已实施（2026-12-06）
- 影响面：`core/src/db/sqlite_db.rs`（`schema_migrations` + `MIGRATIONS`）、
  `plugins/storage-sqlite/src/sqlite.rs`（`ensure_schema` 去重、`initialize` 先跑迁移）

## 1. 问题

数据库 schema 的演进靠两种临时手段，越堆越危险：

1. **`CREATE TABLE IF NOT EXISTS` 只能建表，不能加列**。历史上每次加列都写成
   「`PRAGMA table_info` 探测 + `ALTER TABLE`」的内联补丁，且**必须放在
   `SCHEMA_SQL` 之前**（`SCHEMA_SQL` 里建在该列上的索引会先执行）——顺序错了旧库
   启动直接失败（0.2.6 实发事故）。这类补丁已有 4 处，继续堆下去没人能说清
   「一个 0.3 时代的库升到当前版本到底跑了哪些语句」。
2. **DDL 有两份**：core 的 `SCHEMA_SQL` 与 `plugins/storage-sqlite::ensure_schema`
   各自维护 `vfs_entries` / `vfs_relations` / `vfs_aliases` / `vfs_entities` 等表。
   本次加结构层时就实际发生过「改了一处、另一处漏改」，靠人工对照才发现。

## 2. 决策

### 2.1 `SCHEMA_SQL` = v1 基线，之后的变更走有序迁移

```sql
CREATE TABLE IF NOT EXISTS schema_migrations (
    version    INTEGER PRIMARY KEY,
    applied_at TEXT NOT NULL DEFAULT (datetime('now'))
);
```

- `init_all_schemas` 先执行 `SCHEMA_SQL`（全部 `IF NOT EXISTS`，新库与旧库都能跑），
  再 `INSERT OR IGNORE` 记录基线版本 **1**；
- 之后 `MIGRATIONS: &[(u32, &str)]` 按版本号升序执行未应用的条目，成功后写台账；
- 约定：**版本号从 2 起、只增不改**（已应用的 SQL 不得修改）；每条 SQL 必须幂等
  （进程可能在迁移中途崩溃，下次重跑）；失败整体返回错误——**服务起不来好过带着
  半截 schema 跑**。

历史那 4 处 ALTER 探测**保留但冻结**：它们等价于「v0 → v1」，新库走不到；新变更
一律进 `MIGRATIONS`，不再往 init 函数里塞 if-else。

### 2.2 DDL 单一事实源

- core 的 `SCHEMA_SQL` + `MIGRATIONS` 是唯一事实源；
- 插件 `ensure_schema` 只保留 `vfs_entries`（该表最初由后端自建，属历史兼容），
  其余表全部删除；`SqliteBackend::initialize` 先调 `Database::init_schemas()` 再兜底
  `ensure_schema()`，保证「插件被单独使用」也不缺表。

## 3. 代价

- 迁移列表是**追加式**的：改错只能再加一条修正迁移，不能回改历史（可审计性优先）；
- 旧库首次启动会跑一次基线记录（一条 INSERT，成本可忽略）；
- 插件不再自带完整 DDL：若有人在 `init_schemas` 之前直接构造 `SqliteBackend` 用，
  只有 `vfs_entries`（目前所有装配路径都先初始化 Database，风险可控）。

## 4. 验收

1. 新库 `init_all_schemas` 后 `schema_migrations` 恰有版本 1；
2. 重复 `init_all_schemas` 幂等（不重复记录、不报错）；
3. 未来加迁移时补一条测试：旧库（缺列/缺表）跑完迁移后 `PRAGMA table_info` 与
   新库逐表一致。
