//! 存储后端契约 —— VFS 结构化存储的 adapter seam。
//!
//! [`StorageBackend`] 是 VFS 结构化存储的 adapter seam（ADR-005）：
//! `VirtualFileSystemImpl` 通过 `Arc<dyn StorageBackend>` 操作，不感知具体后端。
//!
//! **实现已出 core（ADR-049 期 2 序 4）**：`LocalFileBackend`（本地文件系统）与
//! `SqliteBackend`（SQLite）两个 adapter 整文件迁入 `plugins/storage-sqlite`，
//! 由装配层经 `StorageBackendFactory` 注入。本模块只留契约——契约留内核、实现
//! 进插件，core 因此不反向依赖插件（D2）。两个 adapter（在插件内共享本 trait）
//! 的存在仍使该 seam 为真实 seam。
//!
//! [`sqlite_db`] 留在这里是**兼容 re-export**（指向 [`crate::db::sqlite_db`]）：
//! 共享连接与 schema 集中在 `db` 模块（ADR-005/020），搬走只会造成 core →
//! 插件的反向依赖。

use async_trait::async_trait;

use crate::common::error::Result;
use crate::common::types::{ContentLevel, TianyanUri};
use crate::vfs::relations::{RelationSlice, VfsRelation};
use crate::vfs::types::{ContextEntry, EntryAttributes};

/// 结构化存储后端 —— VFS 内容存储的 adapter seam。
///
/// 接口与 `LocalFileBackend` / `SqliteBackend`（`plugins/storage-sqlite`）的固有
/// 方法一一对应，新增后端只需实现本 trait 即可接入 VFS。
#[async_trait]
pub trait StorageBackend: Send + Sync {
    /// 初始化后端（创建目录/表结构）。
    async fn initialize(&self) -> Result<()>;

    /// 检查条目是否存在。
    async fn exists(&self, uri: &TianyanUri) -> Result<bool>;

    /// 读取条目。
    async fn read_entry(&self, uri: &TianyanUri) -> Result<ContextEntry>;

    /// 写入条目。
    async fn write_entry(&self, entry: &ContextEntry) -> Result<()>;

    /// 写入条目属性（重要性 / 主题键），不触碰内容与 `updated_at`。
    ///
    /// **默认实现返回错误而不是静默成功**：属性写不进去是可见问题（排序、合并、
    /// 淘汰都依赖它），静默 `Ok(())` 会让调用方以为写了。只有支持结构化列的
    /// 后端才实现它。
    async fn set_attributes(&self, uri: &TianyanUri, attributes: &EntryAttributes) -> Result<()> {
        let _ = (uri, attributes);
        Err(crate::common::error::TianyanError::Custom(
            "vfs: 该存储后端不支持条目属性写入".to_string(),
        ))
    }

    /// 删除条目及其子条目。
    async fn delete_entry(&self, uri: &TianyanUri) -> Result<()>;

    /// 列出目录的直接子条目。
    async fn list_directory(&self, uri: &TianyanUri) -> Result<Vec<ContextEntry>>;

    /// 读取指定层级的内容。
    async fn read_content(&self, uri: &TianyanUri, level: ContentLevel) -> Result<String>;

    /// 写入指定层级的内容。
    async fn write_content(
        &self,
        uri: &TianyanUri,
        level: ContentLevel,
        content: &str,
    ) -> Result<()>;

    /// 追加内容到指定层级末尾。
    async fn append_content(
        &self,
        uri: &TianyanUri,
        level: ContentLevel,
        content: &str,
    ) -> Result<()>;

    // ── 关系派生索引（ADR-058）───────────────────────────────────────────
    //
    // 关系是**可重建的派生索引**（内容权威仍是条目正文），所以默认实现全部是
    // 「不支持 / 空」——文件后端没有 SQL 表，能力标记返回 false，工具层据此
    // 明确报「当前存储后端不支持关系查询」，而不是返回空图让模型误判「没有关系」。

    /// 本后端是否支持关系派生索引（SQLite 后端为 `true`）。
    fn supports_relations(&self) -> bool {
        false
    }

    /// 覆盖式写入某来源的全部出边（抽取是全量的）。
    ///
    /// 实现方必须在**同一事务**内先删 `from_uri = from` 的旧边再插入——增量合并
    /// 会让「正文里已删掉的引用」永远留在索引里。
    async fn replace_relations(&self, _from: &str, _edges: &[VfsRelation]) -> Result<usize> {
        Ok(0)
    }

    /// 从 `root` 出发取 `depth` 跳内的关系切片。
    ///
    /// 节点按「距根距离升序、度数降序」排序；超过 `max_nodes` 即截断并置
    /// [`RelationSlice::truncated`]。
    async fn relations_slice(
        &self,
        _root: &str,
        _depth: u8,
        _kinds: Option<&[String]>,
        _max_nodes: usize,
    ) -> Result<RelationSlice> {
        Ok(RelationSlice::default())
    }

    /// 删除条目时级联清理关系（`uri` 本身及其子条目前缀），返回清理行数。
    ///
    /// **一致性要求**：不清理会留下悬空边——`related` 会把已删除的条目当作
    /// 邻居返回（模型据此 `vfs_read` 才撞 not_found）。实现方应在删除条目后
    /// 立即调用（或直接在 `delete_entry` 内联，二者必须覆盖同一前缀口径）。
    async fn delete_relations(&self, _uri: &str) -> Result<usize> {
        Ok(0)
    }

    /// 条目移动时改写关系端点（`from_uri` / `to_uri` 等于 `from` 的行），
    /// 返回改写行数。目标已存在同 `(from, to, kind)` 边时保留既有行
    /// （不因主键冲突让整次移动失败）。
    async fn move_relations(&self, _from: &str, _to: &str) -> Result<usize> {
        Ok(0)
    }

    /// 条目移动时迁移**结构层**：事实的 `source_uri` 与条目-实体关联的 `uri`。
    ///
    /// 为什么必须是独立一步：`VfsCore::move_entry` 的流程是「写目标 →
    /// move_relations → delete_entry(源)」，而 `delete_entry` 会按源 URI 前缀
    /// 级联清理 `vfs_facts` 与 `vfs_entry_entities`（ADR-058/059）。不先迁移，
    /// 写入侧声明的断言（无第二份来源）就随源条目一起消失。
    ///
    /// 冲突口径与 [`Self::move_relations`] 一致：目标已存在同键（事实的
    /// `(subject, predicate, object, source_uri)` 唯一索引、关联的
    /// `(uri, entity_id)` 主键）时保留目标既有行，并清掉源侧未迁走的残留。
    /// 默认实现：无结构表的后端为无操作。
    async fn move_entry_structure(&self, _from: &str, _to: &str) -> Result<usize> {
        Ok(0)
    }

    /// 解析条目别名（移动后的旧 URI → 新 URI）；无别名返回 `None`。
    ///
    /// 用途：正文里的引用不会随移动改写（不改用户内容），抽取与查询都必须
    /// 把旧 URI 解析到最新条目——否则懒抽取会把 [`Self::move_relations`]
    /// 改写好的边又覆盖回旧 URI。
    async fn resolve_alias(&self, _uri: &str) -> Result<Option<String>> {
        Ok(None)
    }

    /// 覆盖式写入某条目的**实体结构**（只替换实体关联），返回写入的实体数。
    ///
    /// **派生索引**（ADR-059）：摘要任务从正文抽出，随条目生命周期清理
    /// （`delete_entry` 一并删）。实现方必须在同一事务内先删该 `uri` 的
    /// `vfs_entry_entities` 再插入——正文改了要整体替换，增量合并会留下
    /// 已从正文消失的实体。
    ///
    /// **不触碰 `vfs_facts`**：事实（断言）只由写入者声明（记忆本体 v0）；
    /// 此前这里的 DELETE + INSERT 会把 writer 写的词表断言冲掉。
    async fn replace_entities(
        &self,
        _uri: &str,
        _entities: &[crate::vfs::ExtractedEntity],
    ) -> Result<usize> {
        Ok(0)
    }

    /// 结构层概览：实体使用统计 + 重复候选 + 事实分布（演化任务用）。
    ///
    /// 默认空（文件后端没有结构表）——演化任务据此输出「暂无结构数据」并照常工作。
    async fn structure_overview(&self, _max_items: usize) -> Result<crate::vfs::StructureOverview> {
        Ok(crate::vfs::StructureOverview::default())
    }

    /// 该条目是否已有结构（实体关联）。
    ///
    /// 摘要任务据此判断「摘要齐全但结构缺失」的条目要不要补结构——没有这条判据，
    /// 短内容跳过与结构写入失败都会让条目**永久无结构**（摘要齐全后
    /// `needs_summary` 不再返回 true）。
    async fn has_structure(&self, _uri: &str) -> Result<bool> {
        Ok(false)
    }

    /// 「被访问」计数原子自增（`access_count += 1`、`last_accessed = now`）。
    ///
    /// 返回 `Ok(true)` = 已由后端原子处理（含「条目不存在 / 纯容器目录」这种无操作
    /// 情形）；`Ok(false)` = 不支持，调用方回退到「read_entry → 改 → write_entry」。
    ///
    /// 为什么需要：`write_entry` 是 UPSERT **全列**回写（含 abstract / overview）——
    /// 上下文注入阶段逐条 `touch_access` 与摘要任务并发时，read 到的旧摘要会在
    /// write 时把刚写入的新摘要覆盖回去（`UPDATE` 只碰计数与时间两列，没这个窗口）。
    ///
    /// 判定口径与 `should_touch_access` 一致：只记「有内容」的条目——纯容器目录
    /// 不计（`is_directory = 0 OR detail_content IS NOT NULL`）。
    async fn touch_access_atomic(&self, _uri: &str) -> Result<bool> {
        Ok(false)
    }
}

/// 共享 SQLite 连接（VFS 与 UsageStats 共用，ADR-005 单连接）。
pub mod sqlite_db;

// ── 测试期同源包含：实现的**唯一副本仍在插件里** ───────────────────────────
//
// core 的单元测试（`cargo test -p tianyan-core --lib`）必须能构造真实后端：
// `vfs::test_utils::create_test_vfs`、`vfs_tests` 的两条「生产同构后端」用例、
// 角色存储的三处 tempdir VFS（刻意用 `SqliteBackend` 锁定生产条目形态——退化成
// 文件后端/桩会重演「Mock 形态掩盖缺陷」那类事故）。演化任务的同类用例
// （`real_vfs()`）已随任务搬到 `plugins/task-evolution`，那里用
// `[dev-dependencies] tianyan-storage-sqlite`（ADR-049 期 2 序 5b）。
//
// 为什么不能靠 `[dev-dependencies] tianyan-storage-sqlite`：单测要**把 core 的
// 类型（`StorageConfig` / `Arc<Database>` / `dyn StorageBackend`）传给插件 API**，
// 而 `cfg(test)` 的 core 与插件依赖的 core 是**两个编译单元**（同一个 crate 的两
// 个实例），类型与 trait 都不等价——直接编译失败（实测）。
//
// 所以测试期用 `#[path]` 把插件源码**同源包含**进来：一份源码、零复制、零漂移，
// 正常构建（`cargo build`/`cargo check`/发布）完全不参与——core 的生产依赖图里
// 没有任何插件，重编面积收益不受影响。
//
// 判别力说明：插件自带同一批 `#[cfg(test)] mod tests`（14 个），在插件 crate 里
// 也照常跑一遍（`cargo test -p tianyan-storage-sqlite`）；此处只是让 core 的单测
// 也能拿到**同一个实现**。
#[cfg(test)]
#[path = "../../../../plugins/storage-sqlite/src/local.rs"]
mod local;
#[cfg(test)]
#[path = "../../../../plugins/storage-sqlite/src/sqlite.rs"]
mod sqlite;

/// 本地文件系统存储后端（**仅测试期**；生产实现见 `plugins/storage-sqlite`）。
#[cfg(test)]
pub use local::LocalFileBackend;
/// SQLite 存储后端（**仅测试期**；生产实现见 `plugins/storage-sqlite`）。
#[cfg(test)]
pub use sqlite::SqliteBackend;
