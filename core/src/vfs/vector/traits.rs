//! 向量存储后端 trait。

use async_trait::async_trait;

use crate::common::error::Result;
use crate::vfs::types::{VectorPoint, VectorSearchQuery, VectorSearchResult, VectorType};

/// 向量存储后端 trait。
///
/// 此 trait 定义了存储和搜索向量嵌入的向量存储后端接口。
#[async_trait]
pub trait VectorStorage: Send + Sync {
    /// 向量存储的嵌入维度（建表 schema 的 FixedSizeList 宽度）。
    ///
    /// 嵌入路径据此向 API 请求同维度向量，保证写入/查询与表 schema 一致。
    /// 维度不一致曾触发 arrow 内部 panic + 整进程闪退（当时 release 为
    /// `panic = "abort"`；0xC0000409 fail-fast，日志无任何输出）。
    fn embedding_dim(&self) -> usize;

    /// 向量表当前行数（0 = 空表）。
    ///
    /// 供启动期自愈判断：维度重建 / 首次建库后表为空，触发存量摘要回填。
    /// 默认实现仅供测试桩（返回 0）；真实后端必须实现。
    async fn count_rows(&self) -> Result<u64> {
        Ok(0)
    }

    /// 枚举向量表中所有点的 ID（T1-18 对账用：与内容条目做双向差集）。
    ///
    /// 默认实现返回空列表（测试桩）；真实后端必须实现——否则对账会把全部
    /// 内容误判为“缺索引”并重复嵌入。
    async fn list_point_ids(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    /// 初始化向量存储。
    async fn initialize(&self) -> Result<()>;

    /// 插入或更新向量点。
    async fn upsert_point(&self, point: &VectorPoint) -> Result<()>;

    /// 按 ID 删除向量点。
    async fn delete_point(&self, id: &str) -> Result<()>;

    /// 搜索相似向量。
    async fn search(&self, query: VectorSearchQuery) -> Result<Vec<VectorSearchResult>>;

    /// 按 ID 获取向量点。
    async fn get_point(&self, id: &str) -> Result<Option<VectorPoint>>;

    /// 使用多向量融合搜索。
    ///
    /// 使用相同的查询向量搜索多个命名向量，并通过 RRF 算法融合结果。
    async fn search_fused(
        &self,
        query_vector: Vec<f32>,
        vector_types: &[VectorType],
        top_k: usize,
        category_filter: Option<&str>,
        min_score: Option<f32>,
    ) -> Result<Vec<VectorSearchResult>>;

    /// 使用摘要和概览向量进行融合搜索。
    ///
    /// RRF 融合决定跨列排序；返回结果的 `score` 为各列中最高的相似度
    /// （1.0 - distance，与单列 `search()` 同尺度），供上层绝对阈值
    /// （如 `ContentLoadStrategy` 的 0.6）判断加载深度。
    async fn search_abstract_and_overview(
        &self,
        query_vector: Vec<f32>,
        top_k: usize,
        category_filter: Option<&str>,
    ) -> Result<Vec<VectorSearchResult>> {
        self.search_fused(
            query_vector,
            &[VectorType::Abstract, VectorType::Overview],
            top_k,
            category_filter,
            None,
        )
        .await
    }

    /// 摘要+概览融合检索，并排除指定 URI 前缀（系统/运维/归档路径）。
    ///
    /// 本方法是 S 级契约上的**新增方法**（ADR-049 D3：只增不改、必须带默认实现），
    /// 因此旧后端不改也能编译通过，语义按「取回 top_k 后内存过滤」降级——**正确
    /// 但不够**：排除项已经占掉 top_k 名额（每列只取 top_k 行，滤掉几条就少几条），
    /// 归档条目会把活跃条目挤出去。真实后端（`storage-vector`）必须**下推**成
    /// DB 层过滤（LanceDB `only_if`），否则本方法的名字只是在骗人。
    ///
    /// 同类问题的先例：namespace 过滤曾经也只在取回后内存 `retain`，导致
    /// 「知识库 20 条全都有向量，`search(q, 20, Knowledge)` 恒返回 0」。
    async fn search_abstract_and_overview_excluding(
        &self,
        query_vector: Vec<f32>,
        top_k: usize,
        category_filter: Option<&str>,
        exclude_uri_prefixes: &[String],
    ) -> Result<Vec<VectorSearchResult>> {
        let mut results = self
            .search_abstract_and_overview(query_vector, top_k, category_filter)
            .await?;
        if !exclude_uri_prefixes.is_empty() {
            results.retain(|r| {
                let uri = r.payload.uri.as_str();
                !exclude_uri_prefixes
                    .iter()
                    .any(|p| uri.starts_with(p.as_str()))
            });
        }
        Ok(results)
    }
}
