//! 配置差异判定（P1 reconcile 的第一块，见 ADR-064 §4.3）。
//!
//! 只回答一个问题：两份配置是否**仅 `[mcp]` 段不同**。用途是把「改 MCP 服务器」
//! 从「重建整个 agent」降级为「重连 + 差分应用工具」——重建 agent 会丢掉进行中会话
//! 的上下文缓存、工具注册句柄与模型客户端池，而 `[mcp]` 段不参与 agent 的任何
//! 构造决策。
//!
//! # 为什么用 JSON 比较，而不是逐段 `PartialEq`
//!
//! 逐段比较的失效方式是**静默的**：新增一个配置段、忘了把它加进比较，判定就会
//! 说「只有 MCP 变了」并跳过重建——配置改了但 agent 没跟着变，症状要等用户发现
//! 「改了配置没生效」才暴露。走 JSON 比较则天然覆盖全部段（除显式剔除的 `mcp`），
//! 新增段自动纳入判定。
//!
//! # 失败方向
//!
//! 序列化/取对象失败一律返回 `false`（→ 走完整重建）。判定绝不能成为「跳过重建」
//! 的漏洞：宁可多做一次重建，也不能让配置变更被静默吞掉。

use tianyan::config::TianyanConfig;

/// 两份配置是否**除 `[mcp]` 段外**完全一致。
///
/// 返回 `true` 表示可以只做「MCP 重连 + 工具差分」，不必重建 agent。
pub fn only_mcp_changed(previous: &TianyanConfig, next: &TianyanConfig) -> bool {
    match (without_mcp(previous), without_mcp(next)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// 配置的可比较视图：序列化为 JSON 并剔除 `mcp` 段。
fn without_mcp(config: &TianyanConfig) -> Option<serde_json::Value> {
    let mut value = serde_json::to_value(config).ok()?;
    value.as_object_mut()?.remove("mcp");
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tianyan::config::McpServerEntry;

    fn entry(name: &str) -> McpServerEntry {
        McpServerEntry {
            name: name.to_string(),
            command: "npx".to_string(),
            args: Vec::new(),
            env: None,
            enabled: true,
            description: None,
            transport: None,
            url: None,
        }
    }

    fn with_servers(names: &[&str]) -> TianyanConfig {
        let mut config = TianyanConfig::default();
        config.mcp.servers = names.iter().map(|n| entry(n)).collect();
        config
    }

    /// 完全相同 ⇒ 可以走 MCP-only 路径（幂等重载，不做任何重建）。
    #[test]
    fn identical_configs_are_mcp_only() {
        let base = with_servers(&["filesystem"]);
        assert!(only_mcp_changed(&base, &base.clone()));
    }

    /// 服务器增删 ⇒ MCP-only。
    #[test]
    fn server_set_change_is_mcp_only() {
        let before = with_servers(&["filesystem"]);
        let after = with_servers(&["filesystem", "browser"]);
        assert!(only_mcp_changed(&before, &after));
        assert!(only_mcp_changed(&after, &before), "判定必须对称");
    }

    /// 顺序变化也算 MCP 段内变化（仍是 MCP-only 路径）。
    #[test]
    fn server_order_change_is_mcp_only() {
        let before = with_servers(&["a", "b"]);
        let after = with_servers(&["b", "a"]);
        assert!(only_mcp_changed(&before, &after));
    }

    /// 任一非 MCP 段变化 ⇒ **不得**走 MCP-only 路径（必须重建 agent）。
    #[test]
    fn non_mcp_change_forces_rebuild() {
        let base = with_servers(&["filesystem"]);
        let mut changed = base.clone();
        changed.agent.working_directory = Some("D:/another-workspace".to_string());
        assert!(
            !only_mcp_changed(&base, &changed),
            "非 MCP 段变化必须判定为需要重建（否则配置改了 agent 不跟着变）"
        );
    }

    /// 非 MCP 段 + MCP 段同时变化 ⇒ 仍需重建。
    #[test]
    fn mixed_change_forces_rebuild() {
        let base = with_servers(&["filesystem"]);
        let mut changed = with_servers(&["filesystem", "browser"]);
        changed.agent.working_directory = Some("D:/another-workspace".to_string());
        assert!(!only_mcp_changed(&base, &changed));
    }
}
