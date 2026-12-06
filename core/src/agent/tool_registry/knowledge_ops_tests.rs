//! 知识库类工具执行器测试：search_vfs / knowledge_ingest。

use crate::agent::ToolRegistry;
use std::sync::Arc;

use crate::common::types::{ContextNamespace, TianyanUri};
use crate::config::SafetyMode;
use crate::executor::SecurityPolicy;
use crate::test_utils::MockVfs;
use crate::vfs::{ContentStore, VirtualFileSystem};

use super::*;

/// 默认严格策略：允许任意路径，但阻止常见破坏性命令。
fn default_strict_policy() -> SecurityPolicy {
    SecurityPolicy {
        safety_mode: SafetyMode::Strict,
        trash_directory: std::env::temp_dir(),
        allowed_commands: None,
        blocked_commands: vec![
            "rm".to_string(),
            "del".to_string(),
            "format".to_string(),
            "shutdown".to_string(),
            "taskkill".to_string(),
        ],
        allowed_directories: Vec::new(),
        blocked_directories: Vec::new(),
        allow_file_write: true,
        max_command_timeout_secs: 30,
        max_file_size: 1024 * 1024,
        block_interpreters: true,
    }
}

// ── search_vfs ─────────────────────────────────────────────────────

#[tokio::test]
async fn test_search_vfs_not_configured() {
    let registry = ToolRegistry::new(default_strict_policy());
    let result = registry.execute_search_vfs(r#"{"query":"hello"}"#).await;
    assert!(result.is_err());
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("VFS not configured"));
}

#[tokio::test]
async fn test_search_vfs_success_surfaces_vfs_results() {
    let uri = TianyanUri::new(ContextNamespace::Knowledge, vec!["doc1".to_string()]);
    let vfs = MockVfs::builder()
        .with_content(&uri, ContentLevel::Abstract, "abstract text")
        .with_content(&uri, ContentLevel::Overview, "overview text")
        .with_search_results(vec![SearchResult {
            uri: uri.clone(),
            score: 0.9,
        }])
        .build();
    let registry = ToolRegistry::new(default_strict_policy()).with_vfs(Arc::new(vfs));

    let result = registry
        .execute_search_vfs(r#"{"query":"hello","top_k":5}"#)
        .await
        .unwrap();
    assert_eq!(result["count"].as_u64(), Some(1));
    assert_eq!(
        result["results"][0]["uri"].as_str().unwrap(),
        "tianyan://knowledge/doc1"
    );
    assert!((result["results"][0]["score"].as_f64().unwrap() - 0.9).abs() < 0.001);
    assert_eq!(
        result["results"][0]["abstract"].as_str().unwrap(),
        "abstract text"
    );
    assert_eq!(
        result["results"][0]["overview"].as_str().unwrap(),
        "overview text"
    );
}

#[tokio::test]
async fn test_search_vfs_surfaces_search_error() {
    let vfs = MockVfs::builder()
        .with_search_error("simulated failure")
        .build();
    let registry = ToolRegistry::new(default_strict_policy()).with_vfs(Arc::new(vfs));
    let result = registry.execute_search_vfs(r#"{"query":"hello"}"#).await;
    assert!(result.is_err());
}

// ── related（ADR-058：关系派生索引）────────────────────────────────────

#[tokio::test]
async fn test_related_rejects_backend_without_relations() {
    // 能力标记为 false（MockVfs）→ 明确报「不支持」，而不是返回空图让模型误判「没有关系」
    let vfs = MockVfs::builder().build();
    let registry = ToolRegistry::new(default_strict_policy()).with_vfs(Arc::new(vfs));
    let err = registry
        .execute_related(r#"{"uri":"tianyan://knowledge/doc1"}"#)
        .await
        .unwrap_err();
    assert!(err.to_string().contains("不支持关系查询"), "{err}");
}

#[tokio::test]
async fn test_related_returns_neighborhood_with_evidence() {
    // 真实 VFS（内存 SQLite 后端）：A 正文引用 B 与一个代码文件 → related 应返回
    // 带方向的边、出处与压缩文本。
    let vfs = crate::vfs::test_utils::create_test_sqlite_vfs().await;
    let a = TianyanUri::new(ContextNamespace::Knowledge, vec!["a.md".to_string()]);
    let b = TianyanUri::new(
        ContextNamespace::Memory,
        vec!["cases".to_string(), "b".to_string()],
    );
    vfs.write(&a, ContentLevel::Abstract, "文档 A 摘要")
        .await
        .unwrap();
    vfs.write(
        &a,
        ContentLevel::Detail,
        "见 tianyan://memory/cases/b 与 core/src/vfs/vfs_impl.rs\n",
    )
    .await
    .unwrap();
    vfs.write(&b, ContentLevel::Abstract, "案例 B 摘要")
        .await
        .unwrap();
    vfs.write(
        &b,
        ContentLevel::Detail,
        "回到 tianyan://knowledge/a.md 求证\n",
    )
    .await
    .unwrap();

    let registry = ToolRegistry::new(default_strict_policy()).with_vfs(Arc::new(vfs));
    let out = registry
        .execute_related(r#"{"uri":"tianyan://knowledge/a.md","depth":1}"#)
        .await
        .unwrap();

    let edges = out["edges"].as_array().expect("edges 应为数组");
    assert!(
        edges
            .iter()
            .any(|e| e["to"] == "tianyan://memory/cases/b" && e["kind"] == "cites"),
        "应包含指向 B 的引用边：{out}"
    );
    assert!(
        edges
            .iter()
            .any(|e| e["to"] == "code://core/src/vfs/vfs_impl.rs" && e["kind"] == "mentions"),
        "应包含代码路径提及边：{out}"
    );
    let text = out["text"].as_str().unwrap_or_default();
    assert!(text.contains("tianyan://memory/cases/b"), "{text}");
    assert!(text.contains("出处"), "文本必须带出处：{text}");
    assert!(text.contains("案例 B 摘要"), "邻居应带 L0 摘要：{text}");
}

#[tokio::test]
async fn test_related_unknown_root_is_not_found() {
    let vfs = crate::vfs::test_utils::create_test_sqlite_vfs().await;
    let registry = ToolRegistry::new(default_strict_policy()).with_vfs(Arc::new(vfs));
    let err = registry
        .execute_related(r#"{"uri":"tianyan://knowledge/missing.md"}"#)
        .await
        .unwrap_err();
    assert!(err.is_not_found(), "应报 not_found：{err}");
}

/// 移动条目后关系端点必须跟着改写（ADR-058 一致性）：否则 `related` 会把
/// 旧 URI 当作邻居、把新 URI 当成孤立节点。
#[tokio::test]
async fn test_move_entry_keeps_relations_pointing_to_new_uri() {
    let vfs: Arc<dyn VirtualFileSystem> =
        Arc::new(crate::vfs::test_utils::create_test_sqlite_vfs().await);
    let a = TianyanUri::new(ContextNamespace::Knowledge, vec!["a.md".to_string()]);
    let a2 = TianyanUri::new(ContextNamespace::Knowledge, vec!["moved.md".to_string()]);
    let b = TianyanUri::new(
        ContextNamespace::Memory,
        vec!["cases".to_string(), "b".to_string()],
    );
    vfs.write(&a, ContentLevel::Detail, "见 tianyan://memory/cases/b\n")
        .await
        .unwrap();
    vfs.write(&b, ContentLevel::Detail, "回引 tianyan://knowledge/a.md\n")
        .await
        .unwrap();

    let registry = ToolRegistry::new(default_strict_policy()).with_vfs(vfs.clone());
    // 先触发一次懒抽取，把边建起来
    registry
        .execute_related(r#"{"uri":"tianyan://knowledge/a.md"}"#)
        .await
        .unwrap();

    vfs.move_entry(&a, &a2).await.unwrap();

    let out = registry
        .execute_related(r#"{"uri":"tianyan://knowledge/moved.md"}"#)
        .await
        .unwrap();
    let edges = out["edges"].as_array().expect("edges 应为数组");
    assert!(
        edges.iter().any(|e| {
            e["from"] == "tianyan://knowledge/moved.md" && e["to"] == "tianyan://memory/cases/b"
        }),
        "移动后出边应指向新 URI：{out}"
    );
    assert!(
        edges.iter().any(|e| {
            e["from"] == "tianyan://memory/cases/b" && e["to"] == "tianyan://knowledge/moved.md"
        }),
        "移动后入边也应指向新 URI：{out}"
    );
    // 旧 URI 仍可查询：别名解析到新条目（正文里的旧引用同理），并回报 requested
    let old = registry
        .execute_related(r#"{"uri":"tianyan://knowledge/a.md"}"#)
        .await
        .expect("旧 URI 应通过别名解析到新条目");
    assert_eq!(old["root"], "tianyan://knowledge/moved.md");
    assert_eq!(old["requested"], "tianyan://knowledge/a.md");
    assert!(
        old["edges"]
            .as_array()
            .map(|e| !e.is_empty())
            .unwrap_or(false),
        "旧 URI 查询仍应拿到邻域：{old}"
    );
}

// ── knowledge_ingest ─────────────────────────────────────────────────────

#[tokio::test]
async fn test_knowledge_ingest_not_configured() {
    let registry = ToolRegistry::new(default_strict_policy());
    let result = registry
        .execute_knowledge_ingest(r#"{"path":"some/file.txt"}"#)
        .await;
    assert!(result.is_err());
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("KnowledgeIngestor not configured"));
}

#[tokio::test]
async fn test_knowledge_ingest_rejects_missing_arguments() {
    let registry = ToolRegistry::new(default_strict_policy());
    let result = registry.execute_knowledge_ingest(r#"{}"#).await;
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("参数无效"));
}
