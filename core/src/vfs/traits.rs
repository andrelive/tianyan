//! 存储后端和虚拟文件系统 trait。

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::collections::HashMap;

use crate::common::error::Result;
use crate::common::types::{ContentLevel, ContextNamespace, SearchResult, TianyanUri};

use super::types::ContextEntry;
use crate::common::types::EntryMetadata;

/// 内容元数据。
#[derive(Debug, Clone)]
pub struct ContentMetadata {
    /// 内容大小（字节）
    pub size: u64,
    /// 创建时间
    pub created_at: DateTime<Utc>,
    /// 更新时间
    pub updated_at: DateTime<Utc>,
}

/// 虚拟文件系统核心操作 —— 条目生命周期管理。
#[async_trait]
pub trait VfsCore: Send + Sync {
    /// 初始化文件系统和向量存储。
    async fn initialize(&self) -> Result<()>;

    /// 检查条目是否存在。
    async fn exists(&self, uri: &TianyanUri) -> Result<bool>;

    /// 获取条目。
    async fn get_entry(&self, uri: &TianyanUri) -> Result<ContextEntry>;

    /// 创建目录。
    async fn create_directory(&self, uri: &TianyanUri) -> Result<ContextEntry>;

    /// 创建文件。
    async fn create_file(&self, uri: &TianyanUri) -> Result<ContextEntry>;

    /// 递归删除条目及其子条目，同时清理向量库。
    async fn delete(&self, uri: &TianyanUri) -> Result<()>;

    /// 列出指定 URI 前缀下的所有条目。
    async fn list(&self, uri: &TianyanUri) -> Result<Vec<ContextEntry>>;

    /// 移动单个条目（含三层内容与向量点）到新位置。
    ///
    /// 仅支持无子条目的条目（叶子文件或空目录）：源 URI 含子条目时返回冲突错误
    /// （见 [`VfsCore::delete`] 的递归语义——move 不递归迁移子条目，拒绝移动目录
    /// 以避免子条目被静默孤儿化）。向量点保留源向量并以目标 point_id 重写。
    async fn move_entry(&self, source: &TianyanUri, destination: &TianyanUri) -> Result<()>;

    /// 写入条目属性（重要性 / 主题键），不触碰内容与 `updated_at`（ADR-062 §2.2）。
    ///
    /// 默认实现返回错误：属性是排序、合并与淘汰的依据，写不进去必须让调用方知道。
    async fn set_attributes(
        &self,
        uri: &TianyanUri,
        attributes: &crate::vfs::types::EntryAttributes,
    ) -> Result<()> {
        let _ = (uri, attributes);
        Err(crate::common::error::TianyanError::Custom(
            "vfs: 该实现不支持条目属性写入".to_string(),
        ))
    }

    /// 批量获取所有层级的内容元数据。
    async fn get_all_content_metadata(
        &self,
        uri: &TianyanUri,
    ) -> Result<HashMap<ContentLevel, ContentMetadata>>;
}

/// 分层内容读写 —— L0 Abstract / L1 Overview / L2 Detail。
#[async_trait]
pub trait ContentStore: Send + Sync {
    /// 写入指定层级的内容。条目不存在则自动创建。
    async fn write(&self, uri: &TianyanUri, level: ContentLevel, content: &str) -> Result<()>;

    /// 读取指定层级的内容。
    async fn read(&self, uri: &TianyanUri, level: ContentLevel) -> Result<String>;

    /// 追加内容到 Detail 层级末尾。用于会话消息持续写入。
    async fn append(&self, uri: &TianyanUri, content: &str) -> Result<()>;

    /// 检查条目在指定层级是否已有内容。
    async fn has_content(&self, uri: &TianyanUri, level: ContentLevel) -> Result<bool>;

    /// 写入 Detail 层级内容（便捷方法）。
    async fn write_content(&self, uri: &TianyanUri, content: &str) -> Result<()> {
        self.write(uri, ContentLevel::Detail, content).await
    }

    /// 写入 Abstract 层级内容（便捷方法）。
    async fn write_abstract(&self, uri: &TianyanUri, content: &str) -> Result<()> {
        self.write(uri, ContentLevel::Abstract, content).await
    }

    /// 写入 Overview 层级内容（便捷方法）。
    async fn write_overview(&self, uri: &TianyanUri, content: &str) -> Result<()> {
        self.write(uri, ContentLevel::Overview, content).await
    }
}

/// 向量检索 —— 查询文本先 embed 再通过 RRF 融合 Abstract+Overview 向量搜索。
#[async_trait]
pub trait VfsSearch: Send + Sync {
    /// 用 EmbeddingService 将查询文本转为向量，进行 Abstract + Overview 双向量 RRF 融合检索。
    /// `namespace` 为 `None` 时搜索全部命名空间。
    async fn search(
        &self,
        query: &str,
        limit: usize,
        namespace: Option<ContextNamespace>,
    ) -> Result<Vec<SearchResult>>;

    /// 将 Abstract 和 Overview 文本 embed 为向量，存入向量库。
    async fn update_summary_vectors(
        &self,
        uri: &TianyanUri,
        abstract_content: &str,
        overview_content: &str,
    ) -> Result<()>;

    /// 为条目生成并存储索引向量。
    ///
    /// 将 abstract/overview 文本 embed 为向量，与可选的 visual_vector
    /// 和自定义 payload 元数据一起写入向量库。一次调用完成完整索引。
    ///
    /// 默认实现委托给 `update_summary_vectors()`（忽略 visual_vector 和 payload），
    /// 以保持与未实现本方法的 mock 后向兼容。
    async fn index_entry(
        &self,
        uri: &TianyanUri,
        abstract_content: &str,
        overview_content: &str,
        visual_vector: Option<Vec<f32>>,
        payload: EntryMetadata,
        embedding_model: &str,
    ) -> Result<()> {
        let _ = (visual_vector, payload, embedding_model);
        self.update_summary_vectors(uri, abstract_content, overview_content)
            .await
    }
}

/// 组合超 trait —— 提供统一的 VirtualFileSystem 接口。
///
/// 任何同时实现了上述三个子 trait 的类型自动实现本 trait。
#[async_trait]
pub trait VirtualFileSystem: VfsCore + ContentStore + VfsSearch {
    /// 读取指定层级的内容（便捷方法，委托给 ContentStore::read）。
    async fn read_content(&self, uri: &TianyanUri, level: ContentLevel) -> Result<String> {
        ContentStore::read(self, uri, level).await
    }

    /// 追加内容到 Detail 层级末尾（便捷方法，委托给 ContentStore::append）。
    async fn append_content(&self, uri: &TianyanUri, content: &str) -> Result<()> {
        ContentStore::append(self, uri, content).await
    }

    /// 读取 Abstract 层级内容。
    async fn read_abstract(&self, uri: &TianyanUri) -> Result<String> {
        self.read_content(uri, ContentLevel::Abstract).await
    }

    /// 记录一次「被使用」：访问次数 +1、最后访问时间刷新（见
    /// [`crate::common::types::EntryMetadata::access_count`]）。
    ///
    /// **调用契约**：判据是「内容**真的进了模型上下文**」，两条路径都算——
    /// ① 检索命中并注入；② 模型自己读取（`vfs_read` / `call_skill` 的返回值）。
    /// 反之不算：摘要任务读内容、界面打开详情、运维工具遍历——它们读了但模型
    /// 看不见，混进来计数就没有意义了。
    ///
    /// 判据按**「模型是否看见」**划，不按「哪个工具调的」划：新增读取入口时一律
    /// 接这个点，不要再另起一条记账路径。历史上的分裂就是这么来的——`skill_calls`
    /// 按工具名散记、`doc_access` 只记检索、`access_count` 只由记忆注入维护，
    /// 三条路各记各的，结果**没有任何一处**能回答「这个条目被读过几次」（现网
    /// 实测：技能被 `vfs_read` 读了 42 次，三个表里零记录）。
    ///
    /// 默认实现是空操作：没有持久化元数据的后端（测试替身等）保持 0 计数即可，
    /// 不该因为「不记账」而让调用方报错。`VirtualFileSystemImpl` 覆盖它。
    async fn touch_access(&self, _uri: &TianyanUri) -> Result<()> {
        Ok(())
    }

    /// 向量库为空时把存量条目的摘要重新嵌入（启动期自愈回填）。
    ///
    /// 触发场景：LanceDB 表维度变更自动重建（ADR-025 后续）/ 首次建库 /
    /// 手动删除向量目录。表非空时为 no-op（返回 0）。
    /// 默认 no-op（mock 后端不回填；生产实现见 `VirtualFileSystemImpl`）。
    async fn backfill_summary_vectors_if_empty(&self) -> Result<usize> {
        let _ = self;
        Ok(0)
    }

    /// 向量索引与内容对账（T1-18）：内容有、向量缺 → 重建索引；向量有、内容无
    /// → 删除孤儿点。返回统计（尽力而为，单条失败计入 `errors` 不中断）。
    ///
    /// 触发：`GcTask` 周期任务（与记忆/规则 GC 同源）。默认 no-op（mock 后端
    /// 不参与对账；生产实现见 `VirtualFileSystemImpl`）。
    async fn reconcile_vector_index(&self) -> Result<VectorReconcileStats> {
        Ok(VectorReconcileStats::default())
    }

    // ── 关系派生索引（ADR-058）──────────────────────────────────────────

    /// 本 VFS 是否支持关系派生索引（`related` 工具据此决定「可用 / 明确降级」）。
    fn supports_relations(&self) -> bool {
        false
    }

    /// 覆盖式写入某来源的全部出边（派生索引，可从正文重建）。
    async fn replace_relations(
        &self,
        _from: &str,
        _edges: &[super::relations::VfsRelation],
    ) -> Result<usize> {
        Ok(0)
    }

    /// 多跳关系切片（节点按距离升序、度数降序；超出即截断）。
    async fn relations_slice(
        &self,
        _root: &str,
        _depth: u8,
        _kinds: Option<&[String]>,
        _max_nodes: usize,
    ) -> Result<super::relations::RelationSlice> {
        Ok(super::relations::RelationSlice::default())
    }

    /// 解析条目别名（移动后的旧 URI → 新 URI）；无别名返回 `None`。
    async fn resolve_alias(&self, _uri: &str) -> Result<Option<String>> {
        Ok(None)
    }

    /// 覆盖式写入某条目的**实体结构**（只替换实体关联），返回写入的实体数。
    ///
    /// 事实（断言）不在这里写：断言层只由写入者声明（`remember` / 演化任务，
    /// 记忆本体 v0）。实现方不得触碰 `vfs_facts`。
    async fn replace_entities(
        &self,
        _uri: &str,
        _entities: &[super::ExtractedEntity],
    ) -> Result<usize> {
        Ok(0)
    }

    /// 结构层概览（实体统计 / 重复候选 / 事实分布）。
    async fn structure_overview(&self, _max_items: usize) -> Result<super::StructureOverview> {
        Ok(super::StructureOverview::default())
    }

    /// 该条目是否已有结构（实体关联）。
    async fn has_structure(&self, _uri: &str) -> Result<bool> {
        Ok(false)
    }
}

/// 向量-内容对账统计（T1-18）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VectorReconcileStats {
    /// 内容存在但向量缺失 → 重建索引的条目数。
    pub reindexed: usize,
    /// 向量存在但内容不存在 → 删除的孤儿点数。
    pub orphans_removed: usize,
    /// 单条处理失败数（不中断整体对账）。
    pub errors: usize,
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_traits_defined() {}
}
