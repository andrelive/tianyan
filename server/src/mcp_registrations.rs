//! MCP 工具注册凭证的**差替换**（ADR-064 差分撤销的落点）。
//!
//! 一个槽位保存"当前已注册到 agent 的 MCP 工具撤销句柄"。每次拓扑变化时，用新一批
//! 句柄替换旧批次，并把**名字已不在新批次中**的旧句柄撤销掉。
//!
//! # 为什么顺序是"先注册、后撤销"
//!
//! 调用 [`rotate`] 之前，调用方**已经**把新工具注册进注册表（`fresh` 就是那些注册的
//! 返回值）。于是同名工具此刻已完成**换代**，其旧句柄的代次失配、撤销自动 no-op；
//! 剩下的才是真正从拓扑里消失的名字。
//!
//! 反过来（先撤销、后注册）会把"换代"误判成"先消失再新增"：工具被挪到工具表末尾，
//! 白打一次提示词前缀缓存。
//!
//! # 为什么值得单独成模块
//!
//! 差分决策是纯逻辑（名字集合比对 + 逐个撤销），但它的宿主 `AppState` 带着 VFS / DB /
//! 模型服务，单测里构造不出来。抽出来之后这段逻辑可以真正被测住——"撤销错杀"与
//! "残留不撤"两类失效都不会漏到运行时。

use std::sync::Arc;

use tianyan::agent::ToolRegistration;

/// 当前已注册的 MCP 工具撤销句柄槽位（`AppState` 持有唯一实例）。
pub(crate) type RegistrationSlot = Arc<tokio::sync::Mutex<Vec<ToolRegistration>>>;

/// 用 `fresh` 替换槽位中的旧批次，并撤销「名字已不在 `fresh` 中」的旧句柄。
///
/// # Returns
/// 新批次的工具数（供调用方判断"是否拿到了任何工具"）。
pub(crate) async fn rotate(slot: &RegistrationSlot, fresh: Vec<ToolRegistration>) -> usize {
    let fresh_names: std::collections::HashSet<String> = fresh
        .iter()
        .map(|handle| handle.name().to_string())
        .collect();
    let count = fresh_names.len();
    // 换批次是同步段（不跨 await 持锁），撤销在锁外逐个执行。
    let stale: Vec<ToolRegistration> = {
        let mut registrations = slot.lock().await;
        let previous = std::mem::take(&mut *registrations);
        *registrations = fresh;
        previous
            .into_iter()
            .filter(|handle| !fresh_names.contains(handle.name()))
            .collect()
    };
    for handle in stale {
        let name = handle.name().to_string();
        if handle.undo().await {
            tracing::info!(tool = %name, "MCP 工具已随服务器移除而卸载");
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use tianyan::agent::{DynamicToolExecutor, ToolRegistry};
    // 公开路径：`common::types` / `executor`（`security` / `tool` 两个子模块在 core 内部
    // 是私有的，只有选定的符号跨 crate 可见——core 内部测试能用的路径，外部用不了）。
    use tianyan::common::types::{FunctionCall, ToolCall, ToolCallType};
    use tianyan::executor::SecurityPolicy;
    use tianyan::model::types::{FunctionDefinition, ToolDefinition};

    /// 带代次的测试工具：执行结果里带 `generation`，用来判断实际生效的是哪一代。
    struct VersionedTool {
        name: &'static str,
        generation: u32,
    }

    #[async_trait]
    impl DynamicToolExecutor for VersionedTool {
        fn tool_name(&self) -> String {
            self.name.to_string()
        }

        fn definition(&self) -> ToolDefinition {
            ToolDefinition::function(FunctionDefinition::new(
                self.name,
                "rotate test tool",
                serde_json::json!({}),
            ))
        }

        async fn execute(
            &self,
            _session_id: &str,
            _arguments: &str,
        ) -> tianyan::Result<serde_json::Value> {
            Ok(serde_json::json!({ "generation": self.generation }))
        }
    }

    fn slot() -> RegistrationSlot {
        Arc::new(tokio::sync::Mutex::new(Vec::new()))
    }

    async fn register(
        registry: &ToolRegistry,
        name: &'static str,
        generation: u32,
    ) -> ToolRegistration {
        registry
            .register_dynamic_tool(Arc::new(VersionedTool { name, generation }))
            .await
    }

    async fn registered_names(registry: &ToolRegistry) -> Vec<String> {
        registry
            .definitions()
            .await
            .iter()
            .map(|d| d.function.name.clone())
            .collect()
    }

    /// 调一次工具，返回它自报的代次。
    async fn generation_of(registry: &ToolRegistry, name: &str) -> serde_json::Value {
        let call = ToolCall {
            id: "call_rotate".to_string(),
            call_type: ToolCallType::Function,
            function: FunctionCall {
                name: name.to_string(),
                arguments: "{}".to_string(),
            },
        };
        let results = registry
            .execute_parallel(&[call], "test-session", false)
            .await;
        results[0].1.as_ref().expect("测试工具应执行成功").clone()
    }

    /// 只撤销**消失**的工具；仍在拓扑中的工具（哪怕换了代）必须保留。
    #[tokio::test]
    async fn rotate_retires_only_missing_tools() {
        let registry = ToolRegistry::new(SecurityPolicy::default());
        let slot = slot();

        let fresh1 = vec![
            register(&registry, "mcp_a", 1).await,
            register(&registry, "mcp_b", 1).await,
        ];
        assert_eq!(rotate(&slot, fresh1).await, 2);

        // mcp_b 从拓扑中消失；mcp_a 换代
        let fresh2 = vec![register(&registry, "mcp_a", 2).await];
        assert_eq!(rotate(&slot, fresh2).await, 1);

        let names = registered_names(&registry).await;
        assert!(
            names.iter().any(|n| n == "mcp_a"),
            "换代过的工具必须保留（撤销不得错杀）"
        );
        assert!(
            !names.iter().any(|n| n == "mcp_b"),
            "从拓扑中消失的工具必须被撤销（否则残留）"
        );
    }

    /// 换代不被撤销：撤销后实际生效的仍是**新**一代（顺序写反会在这里暴露）。
    #[tokio::test]
    async fn rotate_keeps_replaced_instance_effective() {
        let registry = ToolRegistry::new(SecurityPolicy::default());
        let slot = slot();

        let fresh1 = vec![register(&registry, "mcp_a", 1).await];
        rotate(&slot, fresh1).await;
        let fresh2 = vec![register(&registry, "mcp_a", 2).await];
        rotate(&slot, fresh2).await;

        assert_eq!(
            generation_of(&registry, "mcp_a").await["generation"],
            2,
            "换代后的实例必须仍然生效（撤销错杀了新实例）"
        );
    }

    /// 全部消失（MCP 全关）：旧批次被逐个撤销，注册表里不留动态工具。
    #[tokio::test]
    async fn rotate_empty_fresh_retires_everything() {
        let registry = ToolRegistry::new(SecurityPolicy::default());
        let slot = slot();

        let fresh1 = vec![
            register(&registry, "mcp_a", 1).await,
            register(&registry, "mcp_b", 1).await,
        ];
        rotate(&slot, fresh1).await;
        assert_eq!(rotate(&slot, Vec::new()).await, 0);

        let names = registered_names(&registry).await;
        assert!(
            !names.iter().any(|n| n == "mcp_a" || n == "mcp_b"),
            "MCP 全部关闭后不得残留任何动态工具: {names:?}"
        );
    }
}
