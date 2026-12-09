use super::*;
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;
use tianyan::common::types::{ContentLevel, ContextNamespace, SearchResult, TianyanUri};
use tianyan::model::EmbeddingService;
use tianyan::test_utils::{cosine_similarity, MockEmbeddingService};
use tianyan::vfs::{
    ContentMetadata, ContentStore, ContextEntry, VectorPoint, VectorSearchQuery,
    VectorSearchResult, VectorStorage, VectorType, VfsCore, VfsSearch,
};

/// Mock in-memory vector storage for testing.
pub struct InMemoryVectorStorage {
    points: Arc<tokio::sync::RwLock<HashMap<String, VectorPoint>>>,
}

impl InMemoryVectorStorage {
    pub fn new() -> Self {
        Self {
            points: Arc::new(tokio::sync::RwLock::new(HashMap::new())),
        }
    }
}

impl Default for InMemoryVectorStorage {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl VectorStorage for InMemoryVectorStorage {
    fn embedding_dim(&self) -> usize {
        8
    }

    async fn initialize(&self) -> Result<()> {
        Ok(())
    }

    async fn upsert_point(&self, point: &VectorPoint) -> Result<()> {
        let mut points = self.points.write().await;
        points.insert(point.id.clone(), point.clone());
        Ok(())
    }

    async fn delete_point(&self, id: &str) -> Result<()> {
        let mut points = self.points.write().await;
        points.remove(id);
        Ok(())
    }

    async fn search(&self, query: VectorSearchQuery) -> Result<Vec<VectorSearchResult>> {
        let points = self.points.read().await;

        let mut results: Vec<VectorSearchResult> = points
            .values()
            .filter_map(|point| {
                let vector = match query.vector_type {
                    VectorType::Abstract => point.abstract_vector.as_ref()?,
                    VectorType::Overview => point.overview_vector.as_ref()?,
                    VectorType::Visual => point.visual_vector.as_ref()?,
                };

                if let Some(ref filter) = query.category_filter {
                    if point.payload.category.as_ref() != Some(filter) {
                        return None;
                    }
                }

                let score = cosine_similarity(&query.vector, vector);

                if let Some(min_score) = query.min_score {
                    if score < min_score {
                        return None;
                    }
                }

                Some(VectorSearchResult {
                    id: point.id.clone(),
                    score,
                    payload: point.payload.clone(),
                })
            })
            .collect();

        results.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        results.truncate(query.limit);

        Ok(results)
    }

    async fn get_point(&self, id: &str) -> Result<Option<VectorPoint>> {
        let points = self.points.read().await;
        Ok(points.get(id).cloned())
    }

    async fn search_fused(
        &self,
        query_vector: Vec<f32>,
        vector_types: &[VectorType],
        top_k: usize,
        category_filter: Option<&str>,
        min_score: Option<f32>,
    ) -> Result<Vec<VectorSearchResult>> {
        // 基本融合：逐列搜索，按点去重（保留最高分），按分数降序截断。
        let mut fused: Vec<VectorSearchResult> = Vec::new();
        for &vector_type in vector_types {
            let query = VectorSearchQuery {
                vector: query_vector.clone(),
                vector_type,
                limit: top_k,
                category_filter: category_filter.map(ToString::to_string),
                min_score,
            };
            for result in self.search(query).await? {
                match fused.iter_mut().find(|r| r.id == result.id) {
                    Some(existing) if result.score > existing.score => {
                        existing.score = result.score;
                        existing.payload = result.payload;
                    }
                    Some(_) => {}
                    None => fused.push(result),
                }
            }
        }
        fused.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        fused.truncate(top_k);
        Ok(fused)
    }
}

/// Test VFS that delegates to in-memory vector storage.
struct TestVfs {
    vector_storage: Arc<InMemoryVectorStorage>,
    embedding_service: Arc<MockEmbeddingService>,
}

impl TestVfs {
    fn new(
        vector_storage: Arc<InMemoryVectorStorage>,
        embedding_service: Arc<MockEmbeddingService>,
    ) -> Self {
        Self {
            vector_storage,
            embedding_service,
        }
    }
}

#[async_trait]
impl VfsCore for TestVfs {
    async fn initialize(&self) -> Result<()> {
        Ok(())
    }
    async fn exists(&self, _uri: &TianyanUri) -> Result<bool> {
        Ok(true)
    }
    async fn get_entry(&self, _uri: &TianyanUri) -> Result<ContextEntry> {
        Ok(ContextEntry::new_file(_uri.clone()))
    }
    async fn create_directory(&self, _uri: &TianyanUri) -> Result<ContextEntry> {
        Ok(ContextEntry::new_directory(_uri.clone()))
    }
    async fn create_file(&self, _uri: &TianyanUri) -> Result<ContextEntry> {
        Ok(ContextEntry::new_file(_uri.clone()))
    }
    async fn delete(&self, _uri: &TianyanUri) -> Result<()> {
        Ok(())
    }
    async fn list(&self, _uri: &TianyanUri) -> Result<Vec<ContextEntry>> {
        Ok(vec![])
    }
    async fn move_entry(&self, _source: &TianyanUri, _destination: &TianyanUri) -> Result<()> {
        Ok(())
    }
    async fn get_all_content_metadata(
        &self,
        _uri: &TianyanUri,
    ) -> Result<HashMap<ContentLevel, ContentMetadata>> {
        Ok(HashMap::new())
    }
}

#[async_trait]
impl ContentStore for TestVfs {
    async fn write(&self, _uri: &TianyanUri, _level: ContentLevel, _content: &str) -> Result<()> {
        Ok(())
    }
    async fn read(&self, _uri: &TianyanUri, level: ContentLevel) -> Result<String> {
        Ok(match level {
            ContentLevel::Abstract => "Abstract content".to_string(),
            ContentLevel::Overview => "Overview content".to_string(),
            ContentLevel::Detail => "Detail content".to_string(),
        })
    }
    async fn append(&self, _uri: &TianyanUri, _content: &str) -> Result<()> {
        Ok(())
    }
    async fn has_content(&self, _uri: &TianyanUri, _level: ContentLevel) -> Result<bool> {
        Ok(true)
    }
}

#[async_trait]
impl VfsSearch for TestVfs {
    async fn search(
        &self,
        query: &str,
        limit: usize,
        namespace: Option<ContextNamespace>,
    ) -> Result<Vec<SearchResult>> {
        let embedding = self.embedding_service.embed_single("test", query).await?;
        let query_obj = VectorSearchQuery {
            vector: embedding.vector,
            vector_type: VectorType::Abstract,
            limit,
            category_filter: namespace.map(|ns| ns.dir_name().to_string()),
            min_score: None,
        };
        let results = self.vector_storage.search(query_obj).await?;
        Ok(results
            .into_iter()
            .map(|r| SearchResult {
                uri: r.payload.uri.clone(),
                score: r.score,
            })
            .collect())
    }

    async fn update_summary_vectors(
        &self,
        _uri: &TianyanUri,
        _abstract_content: &str,
        _overview_content: &str,
    ) -> Result<()> {
        Ok(())
    }
}

impl VirtualFileSystem for TestVfs {}

async fn create_test_retriever() -> DualLayerRetriever {
    let vector_storage = Arc::new(InMemoryVectorStorage::new());
    vector_storage.initialize().await.unwrap();
    let vfs: Arc<dyn VirtualFileSystem> =
        Arc::new(TestVfs::new(vector_storage, Arc::new(MockEmbeddingService)));

    DualLayerRetriever::new(vfs)
}

async fn create_test_retriever_with_data() -> (DualLayerRetriever, Arc<InMemoryVectorStorage>) {
    let vector_storage = Arc::new(InMemoryVectorStorage::new());
    vector_storage.initialize().await.unwrap();

    for i in 0..5 {
        let uri = TianyanUri::new(
            ContextNamespace::Knowledge,
            vec!["documents".to_string(), format!("doc_{}", i)],
        );
        let payload = tianyan::common::types::EntryMetadata::new(uri.clone(), "unknown")
            .with_category("knowledge")
            .with_importance(0.5 + (i as f32 * 0.1))
            .with_tags(vec![format!("tag_{}", i)]);
        let point = VectorPoint {
            schema_version: tianyan::vfs::CURRENT_SCHEMA_VERSION,
            id: format!("doc_{}", i),
            abstract_vector: Some(vec![0.1 + (i as f32 * 0.01); 768]),
            overview_vector: Some(vec![0.2 + (i as f32 * 0.01); 768]),
            visual_vector: None,
            payload,
        };
        vector_storage.upsert_point(&point).await.unwrap();
    }

    let vfs: Arc<dyn VirtualFileSystem> = Arc::new(TestVfs::new(
        vector_storage.clone(),
        Arc::new(MockEmbeddingService),
    ));

    let retriever = DualLayerRetriever::new(vfs);

    (retriever, vector_storage)
}

// ==================== RetrievalResult Tests ====================

#[test]
fn test_retrieval_result() {
    let uri = TianyanUri::new(ContextNamespace::Knowledge, vec!["doc".to_string()]);
    let result = RetrievalResult::new(uri.clone(), 0.9);
    assert_eq!(result.uri, uri);
    assert_eq!(result.score, 0.9);
    assert!(!result.has_content());
}

#[test]
fn test_retrieval_result_with_content() {
    let uri = TianyanUri::new(ContextNamespace::Knowledge, vec!["doc".to_string()]);
    let result = RetrievalResult::new(uri, 0.9)
        .with_content("Test content".to_string(), ContentLevel::Overview);
    assert!(result.has_content());
    assert!(result.token_count > 0);
}

#[test]
fn test_retrieval_result_content_levels() {
    let uri = TianyanUri::new(ContextNamespace::User, vec!["test".to_string()]);

    let result_abstract = RetrievalResult::new(uri.clone(), 0.8)
        .with_content("Abstract".to_string(), ContentLevel::Abstract);
    assert_eq!(result_abstract.content_level, ContentLevel::Abstract);

    let result_overview = RetrievalResult::new(uri.clone(), 0.9)
        .with_content("Overview".to_string(), ContentLevel::Overview);
    assert_eq!(result_overview.content_level, ContentLevel::Overview);

    let result_detail =
        RetrievalResult::new(uri, 0.95).with_content("Detail".to_string(), ContentLevel::Detail);
    assert_eq!(result_detail.content_level, ContentLevel::Detail);
}

// ==================== DualLayerRetriever Tests ====================

#[tokio::test]
async fn test_dual_layer_retriever_builder() {
    let retriever = create_test_retriever().await;
    assert_eq!(retriever.memory_bias, 1.15);
}

#[tokio::test]
async fn test_dual_layer_retriever_builder_with_options() {
    let vector_storage = Arc::new(InMemoryVectorStorage::new());
    vector_storage.initialize().await.unwrap();
    let vfs: Arc<dyn VirtualFileSystem> =
        Arc::new(TestVfs::new(vector_storage, Arc::new(MockEmbeddingService)));

    let retriever = DualLayerRetriever::new(vfs).with_memory_bias(2.0);

    assert_eq!(retriever.memory_bias, 2.0);
}

#[tokio::test]
async fn test_analyze_intent() {
    let retriever = create_test_retriever().await;
    let intent = retriever.analyze_intent("find my documents").await.unwrap();
    assert_eq!(intent.original_query, "find my documents");
    // 意图分析不做嵌入（避免与 VFS 内部嵌入重复）
    assert!(intent.target_scope.is_some());
}

#[tokio::test]
async fn test_fused_search_empty() {
    let retriever = create_test_retriever().await;
    let intent = retriever.analyze_intent("test").await.unwrap();
    let results = retriever
        .fused_search(&intent.original_query, 10, &intent)
        .await
        .unwrap();
    assert!(results.is_empty());
}

#[tokio::test]
async fn test_fused_search_with_data() {
    let (retriever, _) = create_test_retriever_with_data().await;
    let intent = retriever.analyze_intent("documents").await.unwrap();
    let results = retriever
        .fused_search(&intent.original_query, 10, &intent)
        .await
        .unwrap();

    assert!(!results.is_empty());
    assert!(results.len() <= 10);
}

#[tokio::test]
async fn test_fused_search_with_category_filter() {
    let (retriever, _) = create_test_retriever_with_data().await;

    let intent = Intent::new("documents").with_scope(
        crate::context::retrieval::intent::TargetScope::new(ContextNamespace::Knowledge),
    );

    let results = retriever
        .fused_search(&intent.original_query, 10, &intent)
        .await
        .unwrap();

    for result in &results {
        assert_eq!(result.uri.namespace().to_string(), "knowledge");
    }
}

#[tokio::test]
async fn test_retrieve_empty_storage() {
    let retriever = create_test_retriever().await;
    let results = retriever.retrieve("test query", 10).await.unwrap();
    assert!(results.is_empty());
}

#[tokio::test]
async fn test_retrieve_with_data() {
    let (retriever, _) = create_test_retriever_with_data().await;
    let results = retriever.retrieve("documents", 5).await.unwrap();

    for result in &results {
        assert!(result.has_content());
    }
}

/// 回归测试：高相似度结果必须能加载 Overview 层级内容（ADR-001 修订后
/// **L2 不再自动加载**——命中即 L1：简介 + 目录）。
///
/// 曾因融合搜索暴露排名倒数分数（RRF，≈0.016）而 `ContentLoadStrategy`
/// 阈值按余弦相似度标定（0.6），导致所有结果永远停留在 Abstract。
#[tokio::test]
async fn test_retrieve_loads_overview_or_detail_for_high_scores() {
    let (retriever, _) = create_test_retriever_with_data().await;
    let results = retriever.retrieve("documents", 5).await.unwrap();

    assert!(!results.is_empty());
    let levels: Vec<ContentLevel> = results.iter().map(|r| r.content_level).collect();
    assert!(
        levels.iter().any(|l| *l != ContentLevel::Abstract),
        "高相似度结果的内容层级全部为 Abstract，L1/L2 渐进加载失效: {:?}",
        levels
    );
}

/// T1-4（主回归）：显式 namespace 检索不得被意图推断短路。
///
/// 判别力：旧实现先走 `retrieve()`（"search for documents" 的意图推断 →
/// Knowledge 范围）再在结果上过滤 Memory——只搜了 Knowledge，过滤后必空；
/// 修复后 namespace 直接下推 VFS 搜索，命中 Memory 条目。
///
/// （合并检索落地后本用例改测 `retrieve_merged`：它同样绕开意图分析，
/// 直接按给定命名空间下推。）
#[tokio::test]
async fn test_retrieve_merged_bypasses_intent_scope() {
    let (retriever, storage) = create_test_retriever_with_data().await;
    // 追加一条 Memory 条目（知识库数据之外）
    let uri = TianyanUri::new(
        ContextNamespace::Memory,
        vec!["preferences".to_string(), "p1".to_string()],
    );
    let payload = tianyan::common::types::EntryMetadata::new(uri.clone(), "unknown")
        .with_category("memory")
        .with_importance(0.9);
    let point = VectorPoint {
        schema_version: tianyan::vfs::CURRENT_SCHEMA_VERSION,
        id: "mem_p1".to_string(),
        abstract_vector: Some(vec![0.1; 768]),
        overview_vector: Some(vec![0.2; 768]),
        visual_vector: None,
        payload,
    };
    storage.upsert_point(&point).await.unwrap();

    let results = retriever
        .retrieve_merged("search for documents", &[ContextNamespace::Memory], 5, 0.0)
        .await
        .unwrap();
    assert!(
        !results.is_empty(),
        "显式 Memory 检索不得为空（T1-4：旧行为被 Knowledge 意图短路后过滤为空）"
    );
    assert_eq!(
        results[0].uri.namespace().to_string(),
        "memory",
        "结果必须来自 Memory 命名空间"
    );
}

/// P0-7 回归：系统/运维路径（归档/评审）不得作为检索结果。
///
/// 存量污染形态：历史索引里残留归档规则向量点（新内容已由摘要与索引采集
/// 侧拦截，此处兜底过滤）。
#[tokio::test]
async fn test_retrieve_filters_system_paths() {
    let (retriever, storage) = create_test_retriever_with_data().await;

    let live = TianyanUri::new(
        ContextNamespace::Agent,
        vec!["learned".to_string(), "live-rule".to_string()],
    );
    let archived = TianyanUri::new(
        ContextNamespace::Agent,
        vec![
            "learned".to_string(),
            "archive".to_string(),
            "stale-rule".to_string(),
        ],
    );
    for uri in [&live, &archived] {
        let payload = tianyan::common::types::EntryMetadata::new(uri.clone(), "unknown")
            .with_category("agent");
        let point = VectorPoint {
            schema_version: tianyan::vfs::CURRENT_SCHEMA_VERSION,
            id: uri.to_point_id(),
            abstract_vector: Some(vec![0.1; 768]),
            overview_vector: Some(vec![0.2; 768]),
            visual_vector: None,
            payload,
        };
        storage.upsert_point(&point).await.unwrap();
    }

    let results = retriever
        .retrieve_merged("rule", &[ContextNamespace::Agent], 20, 0.0)
        .await
        .unwrap();
    let uris: Vec<&str> = results.iter().map(|r| r.uri.as_str()).collect();
    assert!(
        uris.iter().any(|u| u.contains("live-rule")),
        "活跃规则应可检索: {uris:?}"
    );
    assert!(
        !uris.iter().any(|u| u.contains("archive")),
        "归档路径不得作为检索结果: {uris:?}"
    );
}

/// 构造一个向量点（`category` 必须等于该命名空间的 `dir_name()`，否则下推过滤会漏）。
fn make_point(uri: &TianyanUri, category: &str, vector: Vec<f32>) -> VectorPoint {
    let payload =
        tianyan::common::types::EntryMetadata::new(uri.clone(), "unknown").with_category(category);
    VectorPoint {
        schema_version: tianyan::vfs::CURRENT_SCHEMA_VERSION,
        id: uri.to_point_id(),
        abstract_vector: Some(vector.clone()),
        overview_vector: Some(vector),
        visual_vector: None,
        payload,
    }
}

/// 合并检索：**跨池按分数择优**，不是「每池各凑 top_k 条」。
///
/// 判别力：旧路径两池各调 `retrieve_by_namespace`、各取 5 条——agent 池即便全是
/// 负相关（cosine −1）也会塞满 10 条注入；合并后按全局分数只取前 4，低分池自然
/// 被高分池挤掉。
#[tokio::test]
async fn test_retrieve_merged_prefers_higher_scores_across_pools() {
    let (retriever, storage) = create_test_retriever_with_data().await;

    // agent 池：与 query 反向（低分）
    for i in 0..5 {
        let uri = TianyanUri::new(
            ContextNamespace::Agent,
            vec!["learned".to_string(), format!("weak-{i}")],
        );
        storage
            .upsert_point(&make_point(&uri, "agent", vec![-0.1; 768]))
            .await
            .unwrap();
    }
    // memory 池：与 query 同向（高分）
    for i in 0..5 {
        let uri = TianyanUri::new(
            ContextNamespace::Memory,
            vec!["facts".to_string(), format!("strong-{i}")],
        );
        storage
            .upsert_point(&make_point(&uri, "memory", vec![0.1; 768]))
            .await
            .unwrap();
    }

    let merged = retriever
        .retrieve_merged(
            "q",
            &[ContextNamespace::Agent, ContextNamespace::Memory],
            4,
            0.0,
        )
        .await
        .unwrap();

    assert_eq!(merged.len(), 4, "应按总 top_k 截断，而不是每池各取 5 条");
    assert!(
        merged
            .iter()
            .all(|r| r.uri.namespace().to_string() == "memory"),
        "结果应全部来自高分的 memory 池（跨池按分数择优）: {:?}",
        merged.iter().map(|r| r.uri.as_str()).collect::<Vec<_>>()
    );
}

/// 门槛：低于 `min_score` 的候选**不注入**（旧行为没有任何门槛，凑满即用）。
#[tokio::test]
async fn test_retrieve_merged_drops_below_min_score() {
    let (retriever, storage) = create_test_retriever_with_data().await;
    let uri = TianyanUri::new(
        ContextNamespace::Memory,
        vec!["facts".to_string(), "weak".to_string()],
    );
    storage
        .upsert_point(&make_point(&uri, "memory", vec![-0.1; 768]))
        .await
        .unwrap();

    let merged = retriever
        .retrieve_merged("q", &[ContextNamespace::Memory], 5, min_combined_score())
        .await
        .unwrap();

    assert!(
        merged.is_empty(),
        "低于门槛的候选不得注入: {:?}",
        merged.iter().map(|r| r.score).collect::<Vec<_>>()
    );
}

// ==================== Builder Removed ====================
// DualLayerRetrieverBuilder removed — used only in these tests, never in production.
// DualLayerRetriever::new() + with_*() methods provide the same functionality directly.

// ==================== 命名空间分档（ADR-062 §2.1） ====================

/// `User` 的门槛必须高于其它命名空间。
///
/// 判别力：若把 `threshold_for` 改回「所有命名空间同门槛」，画像类条目会以
/// 「宽泛但中等」的分数挤占每轮的名额——`user/preferences` 的条目正文多是跨项目
/// 通用偏好，在任意 query 上都能拿到 0.4 上下的相似度。
#[test]
fn test_threshold_for_user_is_higher_than_others() {
    let base = min_combined_score();
    assert_eq!(
        threshold_for(ContextNamespace::Memory, base),
        base,
        "记忆与前缀同门槛"
    );
    assert_eq!(
        threshold_for(ContextNamespace::Agent, base),
        base,
        "经验与前缀同门槛"
    );
    assert!(
        threshold_for(ContextNamespace::User, base) > base,
        "User 必须上浮门槛（额外 {}），否则画像会挤占名额",
        USER_EXTRA_THRESHOLD
    );
}

/// `User` 命名空间能被合并检索命中（池子覆盖的判据）。
///
/// 判别力：把 `ContextNamespace::User` 从调用方的池子里删掉，本用例即变红。
#[tokio::test]
async fn test_retrieve_merged_covers_user_namespace() {
    let (retriever, storage) = create_test_retriever_with_data().await;
    let pref = TianyanUri::new(
        ContextNamespace::User,
        vec!["preferences".to_string(), "communication".to_string()],
    );
    storage
        .upsert_point(&make_point(&pref, "user", vec![0.1; 768]))
        .await
        .unwrap();

    let merged = retriever
        .retrieve_merged("q", &[ContextNamespace::User], 5, 0.0)
        .await
        .unwrap();

    assert!(
        merged
            .iter()
            .any(|r| r.uri.as_str().contains("user/preferences/communication")),
        "user/ 下的条目必须可被检索到，实际：{:?}",
        merged.iter().map(|r| r.uri.as_str()).collect::<Vec<_>>()
    );
}

// ==================== Token Estimation Tests ====================

#[test]
fn test_estimate_tokens_basic() {
    assert!(estimate_tokens("hello") > 0);
    assert!(estimate_tokens("hello world!") > 0);
}

#[test]
fn test_estimate_tokens_empty() {
    assert_eq!(estimate_tokens(""), 0);
}

#[test]
fn test_estimate_tokens_long() {
    let long_text = "a".repeat(100);
    let tokens = estimate_tokens(&long_text);
    assert!(tokens > 0);
}
