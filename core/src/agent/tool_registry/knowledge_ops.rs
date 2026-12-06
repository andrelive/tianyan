//! 知识库类工具执行器：search_vfs / knowledge_ingest（含文件与目录摄入）。

use crate::agent::tool_params::{KnowledgeIngestParams, RelatedParams, SearchVfsParams};
use crate::common::error::TianyanError;
use crate::common::types::{ContentLevel, ContentSource, SearchResult, TianyanUri};
use crate::knowledge::{IngestionRequest, KnowledgeCategory, KnowledgeIngestor};
use crate::vfs::{extract_relations, first_line_summary, render_relations_text};

use super::{parse_params, vfs_content_field, wrap_tool_error};
use crate::agent::tool_context::ToolContext;

impl ToolContext {
    /// 执行 search_vfs 工具：语义搜索整个 VFS（文档/记忆/规则/技能）。
    pub(crate) async fn execute_search_vfs(
        &self,
        arguments: &str,
    ) -> Result<serde_json::Value, TianyanError> {
        let params: SearchVfsParams = parse_params(arguments)?;
        let vfs = self.vfs.as_ref().ok_or_else(|| {
            TianyanError::Custom(format!(
                "tool: 执行失败：{}",
                "VFS not configured for knowledge search",
            ))
        })?;
        let limit = params.top_k.unwrap_or(5);
        let results: Vec<SearchResult> = vfs
            .search(&params.query, limit, None)
            .await
            .map_err(wrap_tool_error)?;
        let items = futures::future::join_all(results.into_iter().map(|r| {
            let uri = r.uri.to_string();
            let uri_clone = r.uri.clone();
            let score = r.score;
            async move {
                let (l0, l1) = tokio::join!(
                    vfs.read_content(&uri_clone, ContentLevel::Abstract),
                    vfs.read_content(&uri_clone, ContentLevel::Overview),
                );
                serde_json::json!({
                    "uri": uri,
                    "score": score,
                    "abstract": vfs_content_field(l0),
                    "overview": vfs_content_field(l1),
                })
            }
        }))
        .await;
        Ok(serde_json::json!({
            "query": params.query,
            "count": items.len(),
            "results": items,
        }))
    }

    /// 执行 related 工具：按结构关系从起点扩散（ADR-058）。
    ///
    /// 与 `search_vfs` 的分工：search 按**语义相似度找入口**，本工具按**结构关系
    /// 扩散邻域**——两种边不混算（模型要能分辨「这条为什么出现」）。
    ///
    /// 边是**派生索引**：查询时对起点与 1 跳邻居重新抽取（覆盖写），所以边永不过期，
    /// 不需要额外的失效逻辑；代码节点（`code://`）没有正文，只作为被指向的目标出现。
    pub(crate) async fn execute_related(
        &self,
        arguments: &str,
    ) -> Result<serde_json::Value, TianyanError> {
        let params: RelatedParams = parse_params(arguments)?;
        let vfs = self.vfs.as_ref().ok_or_else(|| {
            TianyanError::Custom("tool: 执行失败：VFS not configured for relations".to_string())
        })?;
        if !vfs.supports_relations() {
            return Err(TianyanError::Custom(
                "tool: 当前存储后端不支持关系查询（关系索引需要 SQLite 后端）".to_string(),
            ));
        }
        let depth = params.depth.unwrap_or(1).clamp(1, 3);
        let max_nodes = params.max_nodes.unwrap_or(20).clamp(1, 60);
        let requested = params.uri.trim().to_string();
        // 别名解析（ADR-058）：条目移动过时旧 URI 仍可查询——正文里的旧引用也靠
        // 同一机制解析，否则移动后「引用它的文档」全部失联。
        let root = vfs
            .resolve_alias(&requested)
            .await
            .map_err(wrap_tool_error)?
            .unwrap_or_else(|| requested.clone());

        // 起点必须是 VFS 条目（code:// 允许——它作为「被提及」的目标，没有正文可抽）。
        if root.starts_with("tianyan://") {
            let uri = TianyanUri::parse(&root)?;
            if !vfs.exists(&uri).await? {
                return Err(TianyanError::not_found(format!("tool: 条目不存在：{root}")));
            }
        }

        // 懒抽取：起点 → 1 跳邻居（先把根节点的边建起来，才能找到邻居）。
        self.refresh_relations(&root).await;
        let one_hop = vfs
            .relations_slice(&root, 1, params.kinds.as_deref(), max_nodes)
            .await
            .map_err(wrap_tool_error)?;
        for node in &one_hop.nodes {
            if node.uri.starts_with("tianyan://") && node.uri != root {
                self.refresh_relations(&node.uri).await;
            }
        }
        let slice = vfs
            .relations_slice(&root, depth, params.kinds.as_deref(), max_nodes)
            .await
            .map_err(wrap_tool_error)?;

        // 节点摘要（L0）：只读首行前 80 字，供 text 里的「它是什么」。
        let mut summaries = std::collections::HashMap::new();
        for node in &slice.nodes {
            if !node.uri.starts_with("tianyan://") {
                continue;
            }
            let Ok(uri) = TianyanUri::parse(&node.uri) else {
                continue;
            };
            if let Ok(abstract_text) = vfs.read_content(&uri, ContentLevel::Abstract).await {
                let summary = first_line_summary(&abstract_text, 80);
                if !summary.is_empty() {
                    summaries.insert(node.uri.clone(), summary);
                }
            }
        }

        let text = render_relations_text(&root, &slice, &summaries, 1536);
        Ok(serde_json::json!({
            "root": root,
            "requested": requested,
            "depth": depth,
            "nodes": slice.nodes.iter().map(|n| serde_json::json!({
                "uri": n.uri,
                "kind": n.kind,
                "depth": n.depth,
                "score": n.score,
            })).collect::<Vec<_>>(),
            "edges": slice.edges.iter().map(|e| serde_json::json!({
                "from": e.from,
                "to": e.to,
                "kind": e.kind.as_str(),
                "weight": e.weight,
                "occurrences": e.occurrences,
                "evidence": e.evidence,
            })).collect::<Vec<_>>(),
            "counts": { "nodes": slice.nodes.len(), "edges": slice.edges.len() },
            "truncated": slice.truncated,
            "text": text,
        }))
    }

    /// 懒抽取某个条目的出边并覆盖写入（失败只告警——关系是增强，不是内容）。
    async fn refresh_relations(&self, uri: &str) {
        let Some(vfs) = self.vfs.as_ref() else {
            return;
        };
        if !uri.starts_with("tianyan://") {
            return;
        }
        let Ok(parsed) = TianyanUri::parse(uri) else {
            return;
        };
        let Ok(detail) = vfs.read_content(&parsed, ContentLevel::Detail).await else {
            return;
        };
        if detail.trim().is_empty() {
            return;
        }
        let edges = extract_relations(uri, &detail);
        if let Err(e) = vfs.replace_relations(uri, &edges).await {
            tracing::warn!(uri, error = %e, "关系抽取落库失败（不影响本次查询）");
        }
    }

    /// 执行 knowledge_ingest 工具：导入文件或目录到知识库。
    pub(crate) async fn execute_knowledge_ingest(
        &self,
        arguments: &str,
    ) -> Result<serde_json::Value, TianyanError> {
        let params: KnowledgeIngestParams = parse_params(arguments)?;
        let ingestor = self.knowledge_ingestor.as_ref().ok_or_else(|| {
            TianyanError::Custom(format!(
                "tool: 执行失败：{}",
                "KnowledgeIngestor not configured"
            ))
        })?;

        let meta = std::fs::metadata(&params.path).map_err(|e| {
            TianyanError::Custom(format!(
                "tool: 执行失败：无法访问路径 '{}': {}",
                params.path, e
            ))
        })?;

        if meta.is_dir() {
            self.ingest_directory(ingestor, &params.path, params.category.as_deref())
                .await
        } else {
            self.ingest_single_file(ingestor, &params.path, params.category.as_deref())
                .await
        }
    }

    /// 摄入单个文件。
    pub(crate) async fn ingest_single_file(
        &self,
        ingestor: &KnowledgeIngestor,
        path: &str,
        category: Option<&str>,
    ) -> Result<serde_json::Value, TianyanError> {
        let content = tokio::fs::read(path).await.map_err(|e| {
            TianyanError::Custom(format!("tool: 执行失败：读取文件失败 '{}': {}", path, e))
        })?;

        let filename = std::path::Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string());

        let mut req =
            IngestionRequest::new(content, &filename).with_source(ContentSource::UserUpload);

        if let Some(cat) = category {
            if let Some(kc) = KnowledgeCategory::parse(cat) {
                req = req.with_category(kc);
            }
        }

        let result = ingestor
            .ingest(req)
            .await
            .map_err(|e| TianyanError::Custom(format!("tool: 执行失败：知识导入失败: {}", e)))?;

        Ok(serde_json::json!({
            "status": "completed",
            "document_id": result.document_id,
            "uri": result.uri.to_string(),
            "tokens_processed": result.tokens_processed,
            "processing_time_ms": result.processing_time_ms,
            "warnings": result.warnings,
        }))
    }

    /// 摄入目录下的所有文件。
    pub(crate) async fn ingest_directory(
        &self,
        ingestor: &KnowledgeIngestor,
        path: &str,
        category: Option<&str>,
    ) -> Result<serde_json::Value, TianyanError> {
        let mut entries = Vec::new();
        let mut dir = tokio::fs::read_dir(path).await.map_err(|e| {
            TianyanError::Custom(format!("tool: 执行失败：读取目录失败 '{}': {}", path, e))
        })?;

        while let Some(entry) = dir
            .next_entry()
            .await
            .map_err(|e| TianyanError::Custom(format!("tool: 执行失败：读取目录条目失败: {}", e)))?
        {
            if entry
                .file_type()
                .await
                .map(|t| t.is_file())
                .unwrap_or(false)
            {
                entries.push(entry.path().to_string_lossy().to_string());
            }
        }

        entries.sort();

        let mut results: Vec<serde_json::Value> = Vec::new();
        let mut total_tokens: usize = 0;
        let mut total_files: usize = 0;
        let mut errors: Vec<String> = Vec::new();

        for filepath in &entries {
            match self.ingest_single_file(ingestor, filepath, category).await {
                Ok(res) => {
                    total_tokens += res["tokens_processed"].as_u64().unwrap_or(0) as usize;
                    total_files += 1;
                    results.push(res);
                }
                Err(e) => {
                    errors.push(format!("{}: {}", filepath, e));
                }
            }
        }

        Ok(serde_json::json!({
            "status": "completed",
            "total_files": total_files,
            "total_tokens": total_tokens,
            "results": results,
            "errors": errors,
            "path": path,
        }))
    }
}

/// 测试模块（拆分至独立文件，保持主文件聚焦生产逻辑）。
#[cfg(test)]
#[path = "knowledge_ops_tests.rs"]
mod tests;
