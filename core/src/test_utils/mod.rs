//! 测试工具（`cfg(test)` 或 `test-utils` 特性时编译，见 `crate::test_utils` 的说明）。
//!
//! 提供共享的 Mock 实现，避免在各个测试模块中重复定义。

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;

use crate::common::error::{Result, TianyanError};
use crate::common::types::{ContentLevel, ContextNamespace, SearchResult, TianyanUri};
use crate::model::types::{EmbeddingData, EmbeddingRequest, EmbeddingResponse};
use crate::model::EmbeddingService;
use crate::vfs::{
    ContentMetadata, ContentStore, ContextEntry, VectorPoint, VectorSearchQuery,
    VectorSearchResult, VectorStorage, VectorType, VfsCore, VfsSearch, VirtualFileSystem,
};

// ── MockVfs ───────────────────────────────────────────────────────────────

/// 线程安全的 mock VFS，支持可配置的内容、条目和搜索结果。
///
/// 用法：
/// ```rust,ignore
/// let vfs = Arc::new(MockVfs::new());
/// vfs.set_content(&uri, ContentLevel::Detail, "data");
/// vfs.add_entry(&dir_uri, &entry_uri);
/// ```
pub struct MockVfs {
    /// (uri_string, ContentLevel) → content string
    content: RwLock<HashMap<(String, ContentLevel), String>>,
    /// uri_string → Vec<ContextEntry>
    entries: RwLock<HashMap<String, Vec<ContextEntry>>>,
    /// uri_string → exists() bool
    exists: RwLock<HashMap<String, bool>>,
    /// (uri_string, ContentLevel) → ContentMetadata（get_all_content_metadata 返回）
    metadata: RwLock<HashMap<(String, ContentLevel), ContentMetadata>>,
    /// 可配置的搜索结果
    search_results: RwLock<Vec<SearchResult>>,
    /// 搜索错误（Some = 模拟搜索失败）
    search_error: RwLock<Option<String>>,
    /// move_entry 调用记录（(src, dst)），供断言归档/移动行为
    moved: RwLock<Vec<(String, String)>>,
    /// 向量更新错误（Some = 模拟 update_summary_vectors 失败）。
    summary_vector_error: RwLock<Option<String>>,
    /// touch_access 调用记录（uri 字符串），供断言「被使用」的记账语义。
    touched: RwLock<Vec<String>>,
}

impl MockVfs {
    /// 创建一个新的空 MockVfs。
    pub fn new() -> Self {
        Self {
            content: RwLock::new(HashMap::new()),
            entries: RwLock::new(HashMap::new()),
            exists: RwLock::new(HashMap::new()),
            metadata: RwLock::new(HashMap::new()),
            search_results: RwLock::new(vec![]),
            search_error: RwLock::new(None),
            moved: RwLock::new(vec![]),
            summary_vector_error: RwLock::new(None),
            touched: RwLock::new(vec![]),
        }
    }

    /// 创建一个带预置内容的 MockVfs（与 `with_*` 方法连用）。
    pub fn builder() -> MockVfsBuilder {
        MockVfsBuilder::new()
    }

    /// 已记录的 `move_entry` 调用（`(src, dst)`）。
    ///
    /// 归档类测试只能断言「移动发生了什么」——MockVfs 不真的搬内容，
    /// 因此不能靠 `exists()` 判断条目是否已归档。
    pub fn moved(&self) -> Vec<(String, String)> {
        self.moved.read().unwrap().clone()
    }

    /// 为指定 URI 设置内容。
    pub fn set_content(&self, uri: &TianyanUri, level: ContentLevel, text: &str) {
        self.content
            .write()
            .unwrap()
            .insert((uri.to_string(), level), text.to_string());
    }
    /// 设置指定 URI 的内容层元数据（`get_all_content_metadata` 返回）。
    ///
    /// 默认不设置时返回空（保持既有测试行为）；供摘要扫描等依赖
    /// 「内容层存在性」判定的路径使用。
    pub fn add_content_metadata(&self, uri: &TianyanUri, level: ContentLevel) {
        let now = chrono::Utc::now();
        self.metadata.write().unwrap().insert(
            (uri.to_string(), level),
            ContentMetadata {
                size: 0,
                created_at: now,
                updated_at: now,
            },
        );
    }

    /// 设置指定 URI 的内容层元数据（可指定更新时间）——供「Detail 比摘要新
    /// → 需重建摘要」类判定测试构造时间戳差。
    pub fn add_content_metadata_with_updated_at(
        &self,
        uri: &TianyanUri,
        level: ContentLevel,
        updated_at: chrono::DateTime<chrono::Utc>,
    ) {
        self.metadata.write().unwrap().insert(
            (uri.to_string(), level),
            ContentMetadata {
                size: 0,
                created_at: updated_at,
                updated_at,
            },
        );
    }

    /// 在指定目录下添加条目。
    pub fn add_entry(&self, dir_uri: &TianyanUri, entry_uri: &TianyanUri) {
        self.entries
            .write()
            .unwrap()
            .entry(dir_uri.to_string())
            .or_default()
            .push(ContextEntry::new_file(entry_uri.clone()));
    }

    /// 在指定目录下添加目录条目（is_directory = true）。
    pub fn add_directory(&self, dir_uri: &TianyanUri, entry_uri: &TianyanUri) {
        self.entries
            .write()
            .unwrap()
            .entry(dir_uri.to_string())
            .or_default()
            .push(ContextEntry::new_directory(entry_uri.clone()));
    }
    /// 在指定目录下添加条目，并带一句 L0 摘要。
    ///
    /// `list` 原样返回 `ContextEntry`，所以技能附件清单能直接读到 `abstract_content`
    /// 而不必逐条 `read_abstract`——本方法就是为那条路径提供可断言的测试数据。
    pub fn add_entry_with_abstract(
        &self,
        dir_uri: &TianyanUri,
        entry_uri: &TianyanUri,
        abstract_text: &str,
    ) {
        let mut entry = ContextEntry::new_file(entry_uri.clone());
        entry.abstract_content = Some(abstract_text.to_string());
        self.entries
            .write()
            .unwrap()
            .entry(dir_uri.to_string())
            .or_default()
            .push(entry);
    }

    /// 在指定目录下添加条目，并同时带 L0 摘要与正文。
    ///
    /// 真包读侧依赖 `list` 返回的 `ContextEntry` 里就有 `detail_content`
    /// （`skill.json` 元数据、附件大小都从这里取）——`set_content` 只写 content 表，
    /// 不会更新 `entries` 里的条目，所以需要这个能一次构造完整条目的辅助。
    pub fn add_entry_with_content(
        &self,
        dir_uri: &TianyanUri,
        entry_uri: &TianyanUri,
        abstract_text: &str,
        detail_text: &str,
    ) {
        let mut entry = ContextEntry::new_file(entry_uri.clone());
        entry.abstract_content = Some(abstract_text.to_string());
        entry.detail_content = Some(detail_text.to_string());
        // 同时写 content 表：真实后端里 `detail_content` 与 `read_content` 读的是
        // **同一份数据**，替身若把两者分开，"判定入口是否存在"（走 read）与
        // "列目录"（走 entries）就会给出不一致的答案 —— 实测就是这么红过一次：
        // 入口判定说没有 SKILL.md，因为测试数据只进了 entries。
        {
            let mut content = self.content.write().unwrap();
            content.insert(
                (entry_uri.to_string(), ContentLevel::Detail),
                detail_text.to_string(),
            );
            content.insert(
                (entry_uri.to_string(), ContentLevel::Abstract),
                abstract_text.to_string(),
            );
        }
        self.entries
            .write()
            .unwrap()
            .entry(dir_uri.to_string())
            .or_default()
            .push(entry);
    }

    /// 设置指定 URI 的 exists() 返回值。
    pub fn set_exists(&self, uri: &TianyanUri, val: bool) {
        self.exists.write().unwrap().insert(uri.to_string(), val);
    }

    /// 设置 `update_summary_vectors` 的失败注入（供「向量更新失败」路径测试）。
    pub fn set_summary_vector_error(&self, msg: Option<String>) {
        *self.summary_vector_error.write().unwrap() = msg;
    }

    /// 在指定目录下添加条目（可指定更新时间，用于模拟过期内容）。
    pub fn add_entry_with_updated_at(
        &self,
        dir_uri: &TianyanUri,
        entry_uri: &TianyanUri,
        updated_at: chrono::DateTime<chrono::Utc>,
    ) {
        let mut entry = ContextEntry::new_file(entry_uri.clone());
        entry.metadata.updated_at = updated_at;
        self.entries
            .write()
            .unwrap()
            .entry(dir_uri.to_string())
            .or_default()
            .push(entry);
    }

    /// 在指定目录下添加**目录**条目（`is_directory = true`），可指定更新时间
    /// （用于验证「GC 不把目录当过时规则」）。
    pub fn add_directory_with_updated_at(
        &self,
        dir_uri: &TianyanUri,
        entry_uri: &TianyanUri,
        updated_at: chrono::DateTime<chrono::Utc>,
    ) {
        let mut entry = ContextEntry::new_directory(entry_uri.clone());
        entry.metadata.updated_at = updated_at;
        self.entries
            .write()
            .unwrap()
            .entry(dir_uri.to_string())
            .or_default()
            .push(entry);
    }

    /// 返回 move_entry 调用记录（(src, dst) 字符串对）。
    pub fn move_calls(&self) -> Vec<(String, String)> {
        self.moved.read().unwrap().clone()
    }

    /// 返回 touch_access 调用记录（uri 字符串，按调用顺序）。
    ///
    /// 用于断言 [`VirtualFileSystem::touch_access`] 的调用契约：
    /// 只有「检索命中并**真正注入上下文**」的条目才该出现在这里。
    pub fn touch_calls(&self) -> Vec<String> {
        self.touched.read().unwrap().clone()
    }

    /// 设置搜索结果。
    pub fn set_search_results(&self, results: Vec<SearchResult>) {
        *self.search_results.write().unwrap() = results;
    }

    /// 设置搜索错误（设为 Some 后 search() 会返回错误）。
    pub fn set_search_error(&self, msg: Option<String>) {
        *self.search_error.write().unwrap() = msg;
    }
}

impl Default for MockVfs {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl VfsCore for MockVfs {
    async fn initialize(&self) -> Result<()> {
        Ok(())
    }

    async fn exists(&self, uri: &TianyanUri) -> Result<bool> {
        let s = uri.to_string();
        Ok(self
            .exists
            .read()
            .unwrap()
            .get(&s)
            .copied()
            .unwrap_or_else(|| {
                // 真实后端（Sqlite/Local）写内容时自动建条目；Mock 同样把
                // 有内容的 URI 视为存在（delete 会同步清理内容，保持一致）。
                let entries = self.entries.read().unwrap();
                entries.contains_key(&s)
                    || self.content.read().unwrap().keys().any(|(u, _)| *u == s)
            }))
    }

    async fn get_entry(&self, uri: &TianyanUri) -> Result<ContextEntry> {
        // 忠实于真实后端：**不存在**报 `not_found`、**目录**带 `is_directory`。
        // 早先这里一律 `Ok(new_file)`，于是「读不存在的附件要 404」「读目录不是
        // 可读文件」这类判定在替身上永远走不到（测试绿着、生产 500）。
        let entries = self.entries.read().unwrap();
        for list in entries.values() {
            if let Some(found) = list.iter().find(|e| e.uri() == uri) {
                return Ok(found.clone());
            }
        }
        // 目录：作为父容器出现过（`create_directory` / `add_directory` 的 dir 侧）
        if entries.contains_key(&uri.to_string()) {
            return Ok(ContextEntry::new_directory(uri.clone()));
        }
        // `set_content` 只写 content 表、不进 entries —— 有内容记录也算存在
        if self
            .content
            .read()
            .unwrap()
            .keys()
            .any(|(k, _)| k == &uri.to_string())
        {
            return Ok(ContextEntry::new_file(uri.clone()));
        }
        Err(TianyanError::not_found(uri))
    }

    async fn create_directory(&self, uri: &TianyanUri) -> Result<ContextEntry> {
        self.entries
            .write()
            .unwrap()
            .entry(uri.to_string())
            .or_default();
        Ok(ContextEntry::new_directory(uri.clone()))
    }

    async fn create_file(&self, uri: &TianyanUri) -> Result<ContextEntry> {
        Ok(ContextEntry::new_file(uri.clone()))
    }

    async fn delete(&self, uri: &TianyanUri) -> Result<()> {
        // 条目存储在各目录的 Vec 中：从所有目录移除匹配条目
        {
            let mut entries = self.entries.write().unwrap();
            for list in entries.values_mut() {
                list.retain(|e| e.uri() != uri);
            }
        }
        self.content
            .write()
            .unwrap()
            .retain(|(u, _), _| !u.starts_with(&uri.to_string()));
        self.exists.write().unwrap().remove(&uri.to_string());
        Ok(())
    }

    async fn list(&self, uri: &TianyanUri) -> Result<Vec<ContextEntry>> {
        let prefix = uri.to_string();
        let entries = self
            .entries
            .read()
            .unwrap()
            .get(&prefix)
            .cloned()
            .unwrap_or_default();
        Ok(entries)
    }

    async fn move_entry(&self, src: &TianyanUri, dst: &TianyanUri) -> Result<()> {
        self.moved
            .write()
            .unwrap()
            .push((src.to_string(), dst.to_string()));
        Ok(())
    }

    async fn get_all_content_metadata(
        &self,
        uri: &TianyanUri,
    ) -> Result<HashMap<ContentLevel, ContentMetadata>> {
        let s = uri.to_string();
        let map = self.metadata.read().unwrap();
        Ok(map
            .iter()
            .filter(|((u, _), _)| *u == s)
            .map(|((_, level), meta)| (*level, meta.clone()))
            .collect())
    }
}

#[async_trait]
impl ContentStore for MockVfs {
    async fn write(&self, uri: &TianyanUri, level: ContentLevel, content: &str) -> Result<()> {
        self.content
            .write()
            .unwrap()
            .insert((uri.to_string(), level), content.to_string());
        Ok(())
    }

    async fn read(&self, uri: &TianyanUri, level: ContentLevel) -> Result<String> {
        self.content
            .read()
            .unwrap()
            .get(&(uri.to_string(), level))
            .cloned()
            .ok_or_else(|| TianyanError::not_found(uri))
    }

    async fn append(&self, uri: &TianyanUri, content: &str) -> Result<()> {
        let mut map = self.content.write().unwrap();
        let key = (uri.to_string(), ContentLevel::Detail);
        let existing = map.get(&key).cloned().unwrap_or_default();
        map.insert(key, existing + content);
        Ok(())
    }

    async fn has_content(&self, uri: &TianyanUri, level: ContentLevel) -> Result<bool> {
        Ok(self
            .content
            .read()
            .unwrap()
            .contains_key(&(uri.to_string(), level)))
    }
}

#[async_trait]
impl VfsSearch for MockVfs {
    async fn search(
        &self,
        _q: &str,
        _l: usize,
        _ns: Option<ContextNamespace>,
    ) -> Result<Vec<SearchResult>> {
        if let Some(ref e) = *self.search_error.read().unwrap() {
            Err(TianyanError::Custom(format!("内部错误：{}", e)))
        } else {
            Ok(self.search_results.read().unwrap().clone())
        }
    }

    async fn update_summary_vectors(&self, _u: &TianyanUri, _a: &str, _o: &str) -> Result<()> {
        if let Some(ref e) = *self.summary_vector_error.read().unwrap() {
            Err(TianyanError::Custom(format!("内部错误：{}", e)))
        } else {
            Ok(())
        }
    }
}

#[async_trait]
impl VirtualFileSystem for MockVfs {
    /// 记录一次「被使用」，而不是走默认的空操作。
    ///
    /// 默认实现什么都不做 —— 那样「只有真正进了上下文的条目才计数」这条契约在
    /// 测试里**不可观测**：把计数扩到「检索命中的全部结果」都照样全绿
    /// （用户侧表现为记忆页的访问次数莫名虚高）。
    ///
    /// 计数口径是「**模型是否看见**」，与命名空间无关：注入的规则/记忆、以及模型
    /// 通过 `vfs_read` / `call_skill` 主动读到的条目都算。因此断言时不要假设
    /// 「只有记忆会出现」——那种假设会把记账点的统一性锁死成按命名空间分裂。
    async fn touch_access(&self, uri: &TianyanUri) -> Result<()> {
        self.touched.write().unwrap().push(uri.to_string());
        Ok(())
    }
}

// ── MockVfsBuilder ───────────────────────────────────────────────────────

/// 用于链式构建 MockVfs 的构建器。
pub struct MockVfsBuilder {
    vfs: MockVfs,
}

impl MockVfsBuilder {
    fn new() -> Self {
        Self {
            vfs: MockVfs::new(),
        }
    }

    /// 添加内容到指定 URI。
    pub fn with_content(self, uri: &TianyanUri, level: ContentLevel, text: &str) -> Self {
        self.vfs.set_content(uri, level, text);
        self
    }

    /// 添加条目到指定目录。
    pub fn with_entries(self, dir_uri: &TianyanUri, entries: Vec<ContextEntry>) -> Self {
        self.vfs
            .entries
            .write()
            .unwrap()
            .insert(dir_uri.to_string(), entries);
        self
    }

    /// 设置搜索结果。
    pub fn with_search_results(self, results: Vec<SearchResult>) -> Self {
        self.vfs.set_search_results(results);
        self
    }

    /// 设置搜索错误。
    pub fn with_search_error(self, msg: &str) -> Self {
        self.vfs.set_search_error(Some(msg.to_string()));
        self
    }

    /// 设置向量更新错误（供「向量失败」路径测试）。
    pub fn with_summary_vector_error(self, msg: &str) -> Self {
        self.vfs.set_summary_vector_error(Some(msg.to_string()));
        self
    }

    /// 构建 MockVfs。
    pub fn build(self) -> MockVfs {
        self.vfs
    }
}

// ── MockChatService ──────────────────────────────────────────────────────

/// 由 mockall 自动生成的 ChatService mock，重新导出供测试使用。
///
/// 使用方式：
/// ```ignore
/// let mut mock = MockChatService::new();
/// mock.expect_chat_completion()
///     .returning(|_| Ok(ChatCompletionResponse { ... }));
/// ```
pub use crate::model::MockChatService;

// ── MockEmbeddingService ─────────────────────────────────────────────────

/// Mock embedding service for testing — always returns a fixed embedding.
pub struct MockEmbeddingService;

#[async_trait]
impl EmbeddingService for MockEmbeddingService {
    async fn embed(&self, _request: EmbeddingRequest) -> Result<EmbeddingResponse> {
        Ok(EmbeddingResponse {
            object: "list".to_string(),
            data: vec![EmbeddingData {
                object: "embedding".to_string(),
                embedding: vec![0.1; 768],
                index: 0,
            }],
            model: "test".to_string(),
            usage: crate::common::types::TokenUsage::default(),
        })
    }

    fn embedding_dimension(&self, _model: &str) -> usize {
        768
    }
}

// ── cosine_similarity ────────────────────────────────────────────────────

/// Calculate cosine similarity between two vectors.
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }

    let dot_product: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let norm_a: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let norm_b: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();

    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }

    dot_product / (norm_a * norm_b)
}

// ── InMemoryVectorStorage ────────────────────────────────────────────────

/// Mock in-memory vector storage for testing.
///
/// Performs real cosine-similarity vector search in memory,
/// unlike `MockVfs` which returns pre-set results.
pub struct InMemoryVectorStorage {
    points: Arc<tokio::sync::RwLock<HashMap<String, VectorPoint>>>,
}

impl InMemoryVectorStorage {
    /// 创建新的内存向量存储。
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

    async fn list_point_ids(&self) -> Result<Vec<String>> {
        // T1-18：内存后端直接枚举已存点 ID（对账测试用）
        Ok(self.points.read().await.keys().cloned().collect())
    }

    async fn upsert_point(&self, point: &VectorPoint) -> Result<()> {
        self.points
            .write()
            .await
            .insert(point.id.clone(), point.clone());
        Ok(())
    }

    async fn delete_point(&self, id: &str) -> Result<()> {
        self.points.write().await.remove(id);
        Ok(())
    }

    async fn search(&self, query: VectorSearchQuery) -> Result<Vec<VectorSearchResult>> {
        let points = self.points.read().await;
        let mut results: Vec<VectorSearchResult> = Vec::new();
        for point in points.values() {
            // category_filter 语义与真实后端（LanceDB）对齐：只返回
            // payload.category 匹配的点（None = 全量）。测试基建此前忽略该
            // 过滤，导致"按 namespace 搜索"的行为差异测不出来（T1-4）。
            if let Some(ref filter) = query.category_filter {
                if point.payload.category.as_deref() != Some(filter.as_str()) {
                    continue;
                }
            }
            let pv = match query.vector_type {
                VectorType::Abstract => &point.abstract_vector,
                VectorType::Overview => &point.overview_vector,
                VectorType::Visual => &point.visual_vector,
            };
            if let Some(pv) = pv {
                let score = cosine_similarity(&query.vector, pv);
                results.push(VectorSearchResult {
                    id: point.id.clone(),
                    score,
                    payload: point.payload.clone(),
                });
            }
        }
        results.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        results.truncate(query.limit);
        Ok(results)
    }

    async fn get_point(&self, id: &str) -> Result<Option<VectorPoint>> {
        Ok(self.points.read().await.get(id).cloned())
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

// ── TestVfs ──────────────────────────────────────────────────────────────

/// Test VFS that delegates vector operations to in-memory vector storage.
///
/// Used by retriever tests that need real vector search behavior.
pub struct TestVfs {
    pub(super) vector_storage: Arc<InMemoryVectorStorage>,
    pub(super) _embedding_service: Arc<MockEmbeddingService>,
}

impl TestVfs {
    /// 创建新的测试 VFS（使用内存向量存储与 mock 嵌入服务）。
    pub fn new(
        vector_storage: Arc<InMemoryVectorStorage>,
        embedding_service: Arc<MockEmbeddingService>,
    ) -> Self {
        Self {
            vector_storage,
            _embedding_service: embedding_service,
        }
    }
}

#[async_trait]
impl VfsCore for TestVfs {
    async fn initialize(&self) -> Result<()> {
        Ok(())
    }

    async fn exists(&self, _uri: &TianyanUri) -> Result<bool> {
        Ok(false)
    }

    async fn get_entry(&self, uri: &TianyanUri) -> Result<ContextEntry> {
        Ok(ContextEntry::new_file(uri.clone()))
    }

    async fn create_directory(&self, uri: &TianyanUri) -> Result<ContextEntry> {
        Ok(ContextEntry::new_directory(uri.clone()))
    }

    async fn create_file(&self, uri: &TianyanUri) -> Result<ContextEntry> {
        Ok(ContextEntry::new_file(uri.clone()))
    }

    async fn delete(&self, _uri: &TianyanUri) -> Result<()> {
        Ok(())
    }

    async fn list(&self, _uri: &TianyanUri) -> Result<Vec<ContextEntry>> {
        Ok(vec![])
    }

    async fn move_entry(&self, _src: &TianyanUri, _dst: &TianyanUri) -> Result<()> {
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

    async fn read(&self, _uri: &TianyanUri, _level: ContentLevel) -> Result<String> {
        Ok(String::new())
    }

    async fn append(&self, _uri: &TianyanUri, _content: &str) -> Result<()> {
        Ok(())
    }

    async fn has_content(&self, _uri: &TianyanUri, _level: ContentLevel) -> Result<bool> {
        Ok(false)
    }
}

#[async_trait]
impl VfsSearch for TestVfs {
    async fn search(
        &self,
        query_text: &str,
        top_k: usize,
        _namespace: Option<ContextNamespace>,
    ) -> Result<Vec<SearchResult>> {
        let query_embedding = self
            ._embedding_service
            .embed(EmbeddingRequest::new(
                "test".to_string(),
                query_text.to_string(),
            ))
            .await?
            .data
            .into_iter()
            .next()
            .map(|d| d.embedding)
            .unwrap_or_default();

        let vs_query = VectorSearchQuery {
            vector: query_embedding,
            vector_type: VectorType::Abstract,
            limit: top_k,
            category_filter: None,
            min_score: None,
        };

        let results: Vec<VectorSearchResult> = self.vector_storage.search(vs_query).await?;
        Ok(results
            .into_iter()
            .map(|r| SearchResult {
                uri: TianyanUri::parse(&r.id).unwrap_or_else(|_| {
                    TianyanUri::new(ContextNamespace::Knowledge, vec![r.id.clone()])
                }),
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

// ── create_test_retriever 已删除（ADR-049 期 3-T2）────────────────────────
//
// 它返回 `DualLayerRetriever`，而该类型已随上下文策略搬到
// `plugins/policy-context`——`test-utils` 是**特性构建**（不是 `cfg(test)`），
// 拿不到 core 测试期的同源包含模块，core 也不能反向依赖插件。
//
// 删除依据：全仓**零调用者**（`git grep create_test_retriever` 只命中它自身与
// `retriever_tests.rs` 里的同名局部 helper，后者自带脚手架、与此函数无关）。
// 需要这条脚手架的插件测试请在自己的 crate 里用 `tianyan::test_utils::{TestVfs,
// InMemoryVectorStorage, MockEmbeddingService}` 自行组装（两者仍是公开替身）。

// ── search_fused 行为锁定 ────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    // 仅为本测试模块所用（`test-utils` 特性构建里 `super::*` 不带它们，
    // 否则主 import 列表会出现「特性构建下未使用」的告警）。
    use crate::common::types::EntryMetadata;
    use crate::vfs::CURRENT_SCHEMA_VERSION;

    /// `search_fused` 必须返回真实融合结果（不再静默返回空——见 VectorStorage trait）。
    #[tokio::test]
    async fn search_fused_returns_fused_results() {
        let store = InMemoryVectorStorage::new();
        store.initialize().await.unwrap();

        let uri = TianyanUri::new(ContextNamespace::Knowledge, vec!["fused".to_string()]);
        let point = VectorPoint {
            schema_version: CURRENT_SCHEMA_VERSION,
            id: uri.to_point_id(),
            abstract_vector: Some(vec![1.0, 0.0, 0.0]),
            overview_vector: Some(vec![0.8, 0.2, 0.0]),
            visual_vector: None,
            payload: EntryMetadata::new(uri, "test"),
        };
        store.upsert_point(&point).await.unwrap();

        let results = store
            .search_fused(
                vec![1.0, 0.0, 0.0],
                &[VectorType::Abstract, VectorType::Overview],
                10,
                None,
                None,
            )
            .await
            .unwrap();

        assert!(!results.is_empty(), "融合搜索应返回非空结果");
        assert_eq!(results[0].id, point.id);
        assert!(results[0].score > 0.5);
    }
}
