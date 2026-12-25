//! 自演化模块配置（ADR-017：每日演化智能体任务）。

use serde::{Deserialize, Serialize};

fn default_true() -> bool {
    true
}

/// 默认 cron（每天 0:00）。**必须能被 `interval_from_cron` 换算**——旧默认
/// `0 0 */24 * * *` 换算不了（`*/N` 只识别秒/分位）→ 每次启动一条「无法换算为
/// 间隔…可从配置中删除该字段」WARN；而删掉字段后又回落同一个默认 → 告警永不
/// 消失。`0 0 0 * * *`（每天 0 点）→ 24h 间隔（ADR-024 迁移语义）。
fn default_cron() -> String {
    "0 0 0 * * *".to_string()
}

fn default_review_role() -> String {
    "evolution_reviewer".to_string()
}

fn default_max_items() -> usize {
    200
}

/// 自演化任务配置（ADR-017：每日演化智能体任务 + 片段模型）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvolutionConfig {
    /// 是否启用演化任务（无启用模型 Provider 时整体不装配，与此开关无关）。
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Cron 表达式（自研 cron 仅支持 */N 间隔；默认每天一次）。
    #[serde(default = "default_cron")]
    pub cron: String,
    /// 演化综述角色 ID（综述走委托给该角色的执行器）。
    #[serde(default = "default_review_role")]
    pub review_role: String,
    /// 单次运行最大处理条目数（防 token 爆炸）。
    #[serde(default = "default_max_items")]
    pub max_items_per_run: usize,
}

impl Default for EvolutionConfig {
    fn default() -> Self {
        Self {
            enabled: default_true(),
            cron: default_cron(),
            review_role: default_review_role(),
            max_items_per_run: default_max_items(),
        }
    }
}

impl EvolutionConfig {
    /// 校验配置。
    pub fn validate(&self) -> Result<(), String> {
        if self.max_items_per_run == 0 {
            return Err("max_items_per_run 必须大于 0".to_string());
        }
        if self.review_role.trim().is_empty() {
            return Err("review_role 不能为空".to_string());
        }
        let parts: Vec<&str> = self.cron.split_whitespace().collect();
        if parts.len() != 6 {
            return Err(format!(
                "cron 表达式需为 6 字段格式（秒 分 时 日 月 周）：{}",
                self.cron
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_evolution_config_defaults() {
        let cfg = EvolutionConfig::default();
        assert!(cfg.enabled);
        assert_eq!(cfg.cron, "0 0 0 * * *");
        assert_eq!(cfg.review_role, "evolution_reviewer");
        assert_eq!(cfg.max_items_per_run, 200);
    }

    #[test]
    fn test_evolution_config_validate() {
        assert!(EvolutionConfig::default().validate().is_ok());
        let cfg = EvolutionConfig {
            max_items_per_run: 0,
            ..EvolutionConfig::default()
        };
        assert!(cfg.validate().is_err());
        let cfg = EvolutionConfig {
            cron: "bad".to_string(),
            ..EvolutionConfig::default()
        };
        assert!(cfg.validate().is_err());
        let cfg = EvolutionConfig {
            review_role: "   ".to_string(),
            ..EvolutionConfig::default()
        };
        assert!(cfg.validate().is_err());
    }
}
