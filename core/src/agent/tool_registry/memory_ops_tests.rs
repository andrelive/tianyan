//! 记忆类工具执行器测试：`remember`（对话内即时记忆写入，ADR-062）。

use std::sync::Arc;

use super::SESSION_REMEMBER_QUOTA;
use crate::agent::ToolRegistry;
use crate::common::types::ContentLevel;
use crate::config::SafetyMode;
use crate::db::{Database, FactsRepo};
use crate::executor::SecurityPolicy;
use crate::test_utils::MockVfs;
use crate::vfs::VirtualFileSystem;

/// 默认严格策略：允许任意路径，但阻止常见破坏性命令。
fn strict_policy() -> SecurityPolicy {
    SecurityPolicy {
        safety_mode: SafetyMode::Strict,
        trash_directory: std::env::temp_dir(),
        allowed_commands: None,
        blocked_commands: vec!["rm".to_string()],
        allowed_directories: Vec::new(),
        blocked_directories: Vec::new(),
        allow_file_write: true,
        max_command_timeout_secs: 30,
        max_file_size: 1024 * 1024,
        block_interpreters: true,
    }
}

async fn registry_with_store() -> (ToolRegistry, Arc<MockVfs>, Arc<Database>) {
    let vfs = Arc::new(MockVfs::new());
    let db = Database::open_in_memory().expect("内存库");
    db.init_schemas().await.expect("schema 初始化");
    let registry = ToolRegistry::new(strict_policy())
        .with_vfs(vfs.clone() as Arc<dyn VirtualFileSystem>)
        .with_database(db.clone());
    (registry, vfs, db)
}

fn args(category: &str, topic: &str, content: &str, facts: &[(&str, &str, &str)]) -> String {
    serde_json::json!({
        "category": category,
        "topic": topic,
        "content": content,
        "facts": facts
            .iter()
            .map(|(s, p, o)| serde_json::json!({"subject": s, "predicate": p, "object": o}))
            .collect::<Vec<_>>(),
    })
    .to_string()
}

/// 没有事实 → 拒绝（一条记忆 = 正文 + 至少一条事实，ADR-062 §2.2）。
#[tokio::test]
async fn test_remember_requires_facts() {
    let (registry, _vfs, _db) = registry_with_store().await;
    let err = registry
        .execute_remember(&args("fact", "t", "内容", &[]), "s1")
        .await
        .expect_err("无事实必须被拒");
    assert!(err.is_invalid_input(), "{err}");
    assert!(err.to_string().contains("facts"), "{err}");
}

/// 类别白名单：pattern 等类别不在白名单 → 拒绝。
#[tokio::test]
async fn test_remember_rejects_category_outside_whitelist() {
    let (registry, _vfs, _db) = registry_with_store().await;
    let err = registry
        .execute_remember(
            &args("pattern", "t", "内容", &[("用户", "偏好", "表格")]),
            "s1",
        )
        .await
        .expect_err("白名单外类别必须被拒");
    assert!(err.is_invalid_input(), "{err}");
    assert!(err.to_string().contains("白名单"), "{err}");
}

/// 正常路径：写正文 + L0 + 事实 + 向量；事实落库且主题归属指向该条目。
#[tokio::test]
async fn test_remember_writes_memory_and_fact() {
    let (registry, vfs, db) = registry_with_store().await;
    let out = registry
        .execute_remember(
            &args(
                "fact",
                "表格输出偏好",
                "用户偏好表格输出",
                &[("用户", "偏好输出", "表格")],
            ),
            "s1",
        )
        .await
        .expect("写入成功");
    assert_eq!(out["action"], "create");
    assert_eq!(out["facts_written"], 1);
    assert!(out["vector_indexed"].as_bool().unwrap_or(false));
    let uri = out["uri"].as_str().expect("uri").to_string();
    assert!(uri.starts_with("tianyan://memory/facts/"), "{uri}");

    let parsed = crate::common::types::TianyanUri::parse(&uri).expect("合法 uri");
    let body = vfs
        .read_content(&parsed, ContentLevel::Detail)
        .await
        .expect("正文");
    assert!(body.contains("## 结构化事实"), "{body}");
    assert!(body.contains("用户｜preference（偏好）｜表格"), "{body}");
    assert!(body.contains("来源: session"), "{body}");

    let repo = FactsRepo::new(db.clone());
    assert_eq!(
        repo.topic_owner("用户", "preference")
            .await
            .unwrap()
            .as_deref(),
        Some(uri.as_str()),
        "主题归属应指向刚写入的条目"
    );
}

/// 同主题（单值关系：同 (subject, 关系) 即主题键）再次写入 → revise 既有条目，不新建。
#[tokio::test]
async fn test_remember_same_topic_revises_owner() {
    let (registry, _vfs, _db) = registry_with_store().await;
    let first = registry
        .execute_remember(
            &args(
                "fact",
                "输出格式",
                "用户偏好表格输出",
                &[("用户", "definition", "表格")],
            ),
            "s1",
        )
        .await
        .unwrap();
    let mut second_args: serde_json::Value = serde_json::from_str(&args(
        "fact",
        "输出格式",
        "用户偏好散文输出",
        &[("用户", "definition", "散文")],
    ))
    .unwrap();
    second_args["basis"] = serde_json::json!("user");
    let second = registry
        .execute_remember(&second_args.to_string(), "s1")
        .await
        .unwrap();

    assert_eq!(second["action"], "revise");
    assert_eq!(second["uri"], first["uri"], "同主题不得新建条目");
    assert_eq!(second["superseded"], 1, "单值关系的更高置信新值应取代旧值");
}

/// `basis` 决定置信度：user → 1.0，缺省 inferred → 0.4。
#[tokio::test]
async fn test_remember_basis_sets_confidence() {
    let (registry, _vfs, db) = registry_with_store().await;
    let mut user_args: serde_json::Value = serde_json::from_str(&args(
        "preference",
        "输出偏好-用户",
        "用户要求表格输出",
        &[("用户", "preference", "表格")],
    ))
    .unwrap();
    user_args["basis"] = serde_json::json!("user");
    let out_user = registry
        .execute_remember(&user_args.to_string(), "s1")
        .await
        .unwrap();
    let uri_user = out_user["uri"].as_str().unwrap().to_string();

    let out_inferred = registry
        .execute_remember(
            &args(
                "preference",
                "输出偏好-推断",
                "模型归纳的偏好",
                &[("用户", "preference", "中文")],
            ),
            "s1",
        )
        .await
        .unwrap();
    let uri_inferred = out_inferred["uri"].as_str().unwrap().to_string();

    let repo = FactsRepo::new(db.clone());
    let facts_user = repo.facts_of(&uri_user).await.unwrap();
    assert!(
        (facts_user[0].confidence - 1.0).abs() < 1e-6,
        "user basis 应为 1.0，实际 {}",
        facts_user[0].confidence
    );
    let facts_inferred = repo.facts_of(&uri_inferred).await.unwrap();
    assert!(
        (facts_inferred[0].confidence - 0.4).abs() < 1e-6,
        "缺省 basis 应为 0.4，实际 {}",
        facts_inferred[0].confidence
    );
}

/// 会话配额：达到上限后拒绝，且不回退已写内容。
#[tokio::test]
async fn test_remember_quota_exhausted() {
    let (registry, _vfs, _db) = registry_with_store().await;
    {
        let mut counts = registry.memory_write_counts.lock().await;
        counts.insert("s1".to_string(), SESSION_REMEMBER_QUOTA);
    }
    let err = registry
        .execute_remember(
            &args("fact", "t", "内容", &[("用户", "偏好", "表格")]),
            "s1",
        )
        .await
        .expect_err("超配额必须被拒");
    assert!(err.is_invalid_input(), "{err}");
    assert!(err.to_string().contains("上限"), "{err}");
}

/// 未注入结构化存储 → 明确报「未配置」，而不是静默只写正文。
#[tokio::test]
async fn test_remember_requires_database_configured() {
    let vfs = Arc::new(MockVfs::new());
    let registry = ToolRegistry::new(strict_policy()).with_vfs(vfs as Arc<dyn VirtualFileSystem>);
    let err = registry
        .execute_remember(
            &args("fact", "t", "内容", &[("用户", "偏好", "表格")]),
            "s1",
        )
        .await
        .expect_err("未注入 Database 必须报错");
    assert!(err.to_string().contains("未配置"), "{err}");
}

/// 主题列（ADR-063 `vfs_entries.topic`）命中的既有条目同样改写，不新建。
#[tokio::test]
async fn test_remember_topic_column_owner_is_revised() {
    let (registry, _vfs, db) = registry_with_store().await;
    let existing_uri = "tianyan://memory/facts/existing-topic-entry";
    {
        let conn = db.lock().await;
        conn.execute(
            "INSERT INTO vfs_entries (uri, is_directory, abstract_content, topic) \
             VALUES (?1, 0, '旧摘要', '输出格式')",
            rusqlite::params![existing_uri],
        )
        .expect("插入既有主题列条目");
    }
    let out = registry
        .execute_remember(
            &args(
                "fact",
                "输出格式",
                "新内容",
                &[("用户", "偏好输出", "表格")],
            ),
            "s1",
        )
        .await
        .unwrap();
    assert_eq!(out["action"], "revise");
    assert_eq!(out["uri"], existing_uri);
}

/// 关系词表：词表外的 predicate → invalid_input 拒收（可拒收，进候选池）。
#[tokio::test]
async fn test_remember_rejects_predicate_outside_ontology() {
    let (registry, _vfs, db) = registry_with_store().await;
    let err = registry
        .execute_remember(
            &args("fact", "t", "内容", &[("用户", "自由造词", "值")]),
            "s1",
        )
        .await
        .expect_err("词表外谓词必须被拒");
    assert!(err.is_invalid_input(), "{err}");
    let msg = err.to_string();
    assert!(msg.contains("关系词表"), "{msg}");
    assert!(msg.contains("constraint"), "错误信息应列出可用 id：{msg}");

    // 第四批：被拒的词进候选池（attempts 计数 + 样例），留给每日演化审阅。
    let cands = crate::memory::list_predicate_candidates(&db, 10)
        .await
        .unwrap();
    assert_eq!(cands.len(), 1, "{cands:?}");
    assert_eq!(cands[0].predicate, "自由造词");
    assert_eq!(cands[0].attempts, 1);
}

/// 单值关系（definition）同 (subject, 关系) 走取代状态机：高置信新值取代旧值。
#[tokio::test]
async fn test_remember_single_valued_relation_supersedes() {
    let (registry, _vfs, _db) = registry_with_store().await;
    let first = registry
        .execute_remember(
            &args(
                "fact",
                "用户定义",
                "用户是工程师",
                &[("用户", "definition", "工程师")],
            ),
            "s1",
        )
        .await
        .unwrap();
    let mut second_args: serde_json::Value = serde_json::from_str(&args(
        "fact",
        "用户定义",
        "用户是架构师",
        &[("用户", "definition", "架构师")],
    ))
    .unwrap();
    second_args["basis"] = serde_json::json!("user");
    let second = registry
        .execute_remember(&second_args.to_string(), "s1")
        .await
        .unwrap();
    assert_eq!(second["action"], "revise");
    assert_eq!(second["uri"], first["uri"]);
    assert_eq!(second["superseded"], 1, "单值关系：高置信新值取代旧值");
}
