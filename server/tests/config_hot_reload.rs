//! 配置热重载分流（ADR-064 §4.3「P1」）：仅 `[mcp]` 段变化时**不重建 agent**。
//!
//! # 为什么是集成测试
//!
//! `update_config` 的分流编排依赖 `AppState` 的完整构造（VFS / SQLite / 模型服务 /
//! 工作集 / 会话租约……），单测里拼不出来；`tianyan_server::create_app` 是唯一的公开
//! 构造入口（`server/src/api/*/tests.rs` 的 47 处用例同样走它）。
//!
//! # 这条测试补的是什么
//!
//! `config_diff::only_mcp_changed` 的 5 条单测只证明**判定函数本身**对；证明不了
//! 「判定为真之后，代码确实没调 `reload_agent`」。后者才是 P1 的收益所在——重建 agent
//! 会丢掉进行中会话的上下文缓存、模型客户端池与已注册工具句柄。
//!
//! 断言口径：`Arc::ptr_eq(before, after)`。真 = 同一个 agent 实例（未重建）。
//!
//! # 为什么不测「非 MCP 变化必须重建」
//!
//! 那个方向由 `config_diff::non_mcp_change_forces_rebuild` 覆盖（纯函数、稳定）。
//! 若在这里真跑一次 `reload_agent`，会牵动快照管理器 / 嵌入 provider 重建等外部依赖，
//! 测试易碎且与被测行为无关。

// 与 `config_api_test.rs` / `e2e_tests.rs` / `shutdown_test.rs` 同口径：集成测试里
// `expect` / `unwrap` 用于让失败信息带上下文，仓库的 `expect_used` warn 在此豁免。
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::Path;
use std::sync::Arc;

use tianyan::config::{
    McpServerEntry, ModelCapability, ModelEntry, ModelPreferences, ModelRef, ModelsConfig,
    ProviderConfig, TianyanConfig,
};
use tianyan_server::create_app;

/// 带 mock 提供商的测试配置（与 `server/src/api/*/tests.rs` 同构：
/// `ModelServices::from_config` 强制要求 chat / embedding / vision 三者齐备）。
fn test_config(data_dir: &Path) -> TianyanConfig {
    let mut config = TianyanConfig::default();
    config.storage.data_dir = data_dir.to_path_buf();
    config.models = ModelsConfig {
        providers: vec![ProviderConfig {
            name: "mock".to_string(),
            endpoint: "http://localhost:11434/v1".to_string(),
            api_key: Some("test-key".to_string()),
            models: vec![
                ModelEntry {
                    name: "test-model".to_string(),
                    capabilities: vec![ModelCapability::Chat],
                    ..Default::default()
                },
                ModelEntry {
                    name: "embed".to_string(),
                    capabilities: vec![ModelCapability::TextEmbedding],
                    ..Default::default()
                },
                ModelEntry {
                    name: "vision".to_string(),
                    capabilities: vec![ModelCapability::Vision],
                    ..Default::default()
                },
            ],
            timeout: 30,
            first_token_timeout: 300,
            enabled: true,
            headers: std::collections::HashMap::new(),
            thinking_field: None,
            dialect: None,
            ..Default::default()
        }],
        preferences: ModelPreferences {
            chat: Some(ModelRef {
                provider: "mock".to_string(),
                model: "test-model".to_string(),
            }),
            embedding: Some(ModelRef {
                provider: "mock".to_string(),
                model: "embed".to_string(),
            }),
            vision: Some(ModelRef {
                provider: "mock".to_string(),
                model: "vision".to_string(),
            }),
        },
    };
    config
}

/// **禁用**的 MCP 条目：`sync` 只对齐"启用的服务器"，禁用项不会起子进程——
/// 它只用来让 `[mcp]` 段有内容、从而可以被改动。
fn disabled_mcp(name: &str, description: &str) -> McpServerEntry {
    McpServerEntry {
        name: name.to_string(),
        command: "noop".to_string(),
        args: Vec::new(),
        env: None,
        enabled: false,
        description: Some(description.to_string()),
        transport: None,
        url: None,
    }
}

/// 只改 `[mcp]` 段 ⇒ `update_config` 走快路径：重连 + 差分应用工具，**不重建 agent**。
#[tokio::test]
async fn mcp_only_change_does_not_rebuild_agent() {
    let dir = tempfile::tempdir().expect("创建临时数据目录");
    let mut config = test_config(dir.path());
    config.mcp.servers.push(disabled_mcp("probe", "v1"));

    let (_app, state) = create_app(config.clone()).await.expect("构造 AppState");
    let before = state.agent().await;

    // 只改 mcp 段内一个字段（服务器增删/描述变更都属 MCP-only）
    let mut next = config.clone();
    next.mcp.servers[0].description = Some("v2".to_string());
    state.update_config(next).await.expect("热更新配置应成功");

    let after = state.agent().await;
    assert!(
        Arc::ptr_eq(&before, &after),
        "仅 [mcp] 段变化不得重建 agent：重建会丢掉进行中会话的上下文缓存、\
         模型客户端池与已注册的工具句柄"
    );
}
