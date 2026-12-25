//! 模型上下文规格（ModelSpec）与内置规格表。
//!
//! 本模块定义模型的上下文窗口规格（总窗口、单次输出上限、单次嵌入输入上限），
//! 提供内置规格表（按 provider 前缀 + 模型名前缀匹配）与规格解析/钳制辅助函数。
//!
//! # 语义
//!
//! - `context_length`：总窗口（输入 + 输出共享）
//! - `max_output_tokens`：单次输出上限
//! - `max_input_tokens`：单次嵌入输入上限（chat 模型该字段 = context − output）
//!
//! 解析优先级：显式规格 > 内置规格表 > 全局默认值，返回前经过 [clamp_spec] 钳制。

use serde::{Deserialize, Serialize};

use crate::common::token_estimator::TokenEstimator;

/// 模型上下文规格。
///
/// 描述一个模型的上下文窗口预算：
///
/// - `context_length`：总窗口大小（输入 + 输出共享）
/// - `max_output_tokens`：单次输出 token 上限
/// - `max_input_tokens`：单次嵌入输入上限（chat 模型 = context − output）
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSpec {
    /// 总窗口大小（输入 + 输出共享）。
    pub context_length: usize,
    /// 单次输出 token 上限。
    pub max_output_tokens: usize,
    /// 单次嵌入输入上限（chat 模型该字段 = context − output）。
    pub max_input_tokens: usize,
}

impl Default for ModelSpec {
    fn default() -> Self {
        Self {
            context_length: 32_768,
            max_output_tokens: 8_192,
            max_input_tokens: 8_192,
        }
    }
}

/// 内置规格条目（provider 前缀 + 模型名前缀）。
///
/// 条目同时是"内置模型目录"（advisory）的组成部分：display_name 提供展示名，
/// advertise 决定该条目是否作为完整模型 id 进入 provider 目录（零网络扫描列表），
/// reasoning_efforts 提供默认思考档位（advisory，仅展示/预填，不改变运行时行为）。
pub struct BuiltinEntry {
    /// provider 名称前缀（匹配忽略大小写）。
    pub provider_prefix: &'static str,
    /// 模型名称前缀（匹配忽略大小写）。
    pub model_prefix: &'static str,
    /// 上下文规格。
    pub spec: ModelSpec,
    /// 目录显示名（如 "DeepSeek V4 Flash"；None = 无显示名）。
    pub display_name: Option<&'static str>,
    /// 是否作为完整模型 id 进入 provider 目录（零网络扫描列表）。
    ///
    /// 仅当 model_prefix 本身是完整模型 id 时为 true；纯前缀条目
    /// （如 "claude"、"qwen"）只参与规格回退，不参与目录列表。
    pub advertise: bool,
    /// 目录默认思考档位（如 ["low","high","max"]；advisory，UI 自动附加 "off"）。
    pub reasoning_efforts: Option<&'static [&'static str]>,
}

/// 内置目录命中信息（advisory：显示名 + 默认档位 + 规格）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinCatalogInfo {
    /// 目录显示名。
    pub display_name: Option<&'static str>,
    /// 目录默认思考档位。
    pub reasoning_efforts: Option<&'static [&'static str]>,
    /// 上下文规格。
    pub spec: ModelSpec,
}

/// 内置目录中的一条模型（provider 级零网络扫描列表）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuiltinCatalogModel {
    /// 模型 id。
    pub name: &'static str,
    /// 目录显示名。
    pub display_name: Option<&'static str>,
    /// 目录默认思考档位。
    pub reasoning_efforts: Option<&'static [&'static str]>,
    /// 上下文规格。
    pub spec: ModelSpec,
}

/// 内置规格表。
///
/// 按 provider 前缀 + 模型名前缀匹配（均为 `eq_ignore_ascii_case`）。
/// deepseek-v4-flash 使用完整模型名精确匹配，其余使用短前缀。
pub static BUILTIN_SPECS: &[BuiltinEntry] = &[
    BuiltinEntry {
        provider_prefix: "deepseek",
        model_prefix: "deepseek-v4-flash",
        spec: ModelSpec {
            context_length: 1_000_000,
            max_output_tokens: 32_000,
            max_input_tokens: 968_000,
        },
        display_name: Some("DeepSeek V4 Flash"),
        advertise: true,
        reasoning_efforts: Some(&["low", "high", "max"]),
    },
    BuiltinEntry {
        provider_prefix: "deepseek",
        model_prefix: "deepseek-r1",
        spec: ModelSpec {
            context_length: 128_000,
            max_output_tokens: 32_000,
            max_input_tokens: 96_000,
        },
        // R1 为固定深度思考模型，官方不支持强度档位
        display_name: Some("DeepSeek R1"),
        advertise: true,
        reasoning_efforts: None,
    },
    BuiltinEntry {
        provider_prefix: "kimi",
        model_prefix: "kimi-k3",
        spec: ModelSpec {
            context_length: 1_000_000,
            max_output_tokens: 128_000,
            max_input_tokens: 872_000,
        },
        // Kimi K3 官方：always reasons，top-level reasoning_effort 支持 low/high/max
        display_name: Some("Kimi K3"),
        advertise: true,
        reasoning_efforts: Some(&["low", "high", "max"]),
    },
    BuiltinEntry {
        provider_prefix: "openai",
        model_prefix: "gpt-4o",
        spec: ModelSpec {
            context_length: 128_000,
            max_output_tokens: 16_000,
            max_input_tokens: 112_000,
        },
        display_name: Some("GPT-4o"),
        advertise: true,
        reasoning_efforts: None,
    },
    BuiltinEntry {
        provider_prefix: "anthropic",
        model_prefix: "claude",
        spec: ModelSpec {
            context_length: 200_000,
            max_output_tokens: 8_000,
            max_input_tokens: 192_000,
        },
        display_name: Some("Claude"),
        advertise: false,
        reasoning_efforts: None,
    },
    // qwen3 思考族须排在 qwen 通用条目之前（长前缀优先命中，qwen2.x 仍命中 qwen）
    BuiltinEntry {
        provider_prefix: "qwen",
        model_prefix: "qwen3",
        spec: ModelSpec {
            context_length: 131_000,
            max_output_tokens: 32_000,
            max_input_tokens: 99_000,
        },
        display_name: Some("Qwen3"),
        advertise: false,
        reasoning_efforts: None,
    },
    BuiltinEntry {
        provider_prefix: "qwen",
        model_prefix: "qwen",
        spec: ModelSpec {
            context_length: 131_000,
            max_output_tokens: 8_000,
            max_input_tokens: 123_000,
        },
        display_name: Some("通义千问 Qwen"),
        advertise: false,
        reasoning_efforts: None,
    },
    BuiltinEntry {
        provider_prefix: "llama",
        model_prefix: "llama",
        spec: ModelSpec {
            context_length: 128_000,
            max_output_tokens: 8_000,
            max_input_tokens: 120_000,
        },
        display_name: Some("Llama"),
        advertise: false,
        reasoning_efforts: None,
    },
    // 嵌入模型：此前未入表 → 每次启动对 text-embedding-v4 打「未匹配内置规格表」WARN。
    // 阿里云百炼官方：单行最大输入 8,192 token，无输出（max_output_tokens = 0）；
    // 维度（2048 / 1536 / …）是请求参数，不进规格。不进 chat 模型目录（advertise = false）。
    BuiltinEntry {
        provider_prefix: "bailian",
        model_prefix: "text-embedding-v4",
        spec: ModelSpec {
            context_length: 8_192,
            max_output_tokens: 0,
            max_input_tokens: 8_192,
        },
        display_name: Some("Text Embedding v4"),
        advertise: false,
        reasoning_efforts: None,
    },
];

/// 在内置规格表中查找条目。
///
/// 三级匹配（按序，均为 `eq_ignore_ascii_case` 前缀比较）：
///
/// 1. provider 前缀匹配 + 模型名精确匹配（如 deepseek-v4-flash 用完整模型名）
/// 2. provider 前缀匹配 + 模型名前缀匹配（如 qwen2.5-72b-instruct 命中 "qwen" 前缀）
/// 3. 兜底：provider 前缀不匹配时，仅按模型名前缀匹配。模型名本身具强标识性，
///    网关 provider（如 "opencode"）挂载知名模型（如 "deepseek-v4-flash"）时也能命中。
fn match_builtin(provider: &str, model: &str) -> Option<&'static BuiltinEntry> {
    // 第一级：provider 前缀匹配 + 模型名精确匹配（如 deepseek-v4-flash 用完整模型名）
    for entry in BUILTIN_SPECS {
        if provider.eq_ignore_ascii_case(entry.provider_prefix)
            && model.eq_ignore_ascii_case(entry.model_prefix)
        {
            return Some(entry);
        }
    }
    // 第二级：provider 前缀匹配 + 模型名前缀匹配（如 qwen2.5-72b-instruct 命中 "qwen" 前缀）
    for entry in BUILTIN_SPECS {
        if provider.eq_ignore_ascii_case(entry.provider_prefix)
            && model
                .get(..entry.model_prefix.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(entry.model_prefix))
        {
            return Some(entry);
        }
    }
    // 第三级（兜底）：provider 前缀不匹配时，仅按模型名前缀匹配。
    // 模型名本身具强标识性：deepseek-v4-flash 挂在网关 provider "opencode" 下也能命中。
    for entry in BUILTIN_SPECS {
        if model
            .get(..entry.model_prefix.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(entry.model_prefix))
        {
            return Some(entry);
        }
    }
    None
}

/// 在内置规格表中查找规格（见 match_builtin 的三级匹配语义）。
pub fn builtin_spec(provider: &str, model: &str) -> Option<ModelSpec> {
    match_builtin(provider, model).map(|entry| entry.spec)
}

/// 查询内置目录命中（显示名 + 默认档位 + 规格）。
///
/// 与 builtin_spec 共用三级匹配；未命中返回 None。
/// 结果为 advisory：仅用于展示与扫描预填，不改变任何运行时行为。
pub fn builtin_catalog(provider: &str, model: &str) -> Option<BuiltinCatalogInfo> {
    match_builtin(provider, model).map(|entry| BuiltinCatalogInfo {
        display_name: entry.display_name,
        reasoning_efforts: entry.reasoning_efforts,
        spec: entry.spec,
    })
}

/// 列出内置目录中 provider 级可广告的模型（零网络扫描列表）。
///
/// 仅返回 advertise = true 的条目（model_prefix 即完整模型 id），
/// 按目录顺序排列；provider 无目录条目时返回空 Vec。
pub fn builtin_catalog_models(provider: &str) -> Vec<BuiltinCatalogModel> {
    BUILTIN_SPECS
        .iter()
        .filter(|entry| entry.advertise && provider.eq_ignore_ascii_case(entry.provider_prefix))
        .map(|entry| BuiltinCatalogModel {
            name: entry.model_prefix,
            display_name: entry.display_name,
            reasoning_efforts: entry.reasoning_efforts,
            spec: entry.spec,
        })
        .collect()
}

/// 解析最终规格。
///
/// 优先级：显式规格 > 内置规格表 > 全局默认值；返回前经过 [clamp_spec] 钳制。
pub fn resolve_spec(explicit: Option<ModelSpec>, provider: &str, model: &str) -> ModelSpec {
    let base = explicit
        .or_else(|| builtin_spec(provider, model))
        .unwrap_or_default();
    clamp_spec(base)
}

/// 钳制规格，保证输入预算非负且非零。
///
/// 当 `context_length <= max_output_tokens` 时把 `context_length` 抬到
/// `max_output_tokens + 1`（防止输入预算为负）；`max_input_tokens` 为 0 时置 8192。
pub fn clamp_spec(spec: ModelSpec) -> ModelSpec {
    let context_length = if spec.context_length <= spec.max_output_tokens {
        spec.max_output_tokens + 1
    } else {
        spec.context_length
    };
    let max_input_tokens = if spec.max_input_tokens == 0 {
        8_192
    } else {
        spec.max_input_tokens
    };
    ModelSpec {
        context_length,
        max_output_tokens: spec.max_output_tokens,
        max_input_tokens,
    }
}

/// 由可选字段合成规格。
///
/// 三字段全为 `None` 时返回 `None`；否则返回 `Some(ModelSpec)`，
/// 各 `None` 字段使用默认值（context 32768、output 8192、input 8192）。
pub fn from_entry_fields(
    context_length: Option<usize>,
    max_output_tokens: Option<usize>,
    max_input_tokens: Option<usize>,
) -> Option<ModelSpec> {
    if context_length.is_none() && max_output_tokens.is_none() && max_input_tokens.is_none() {
        return None;
    }
    let defaults = ModelSpec::default();
    Some(ModelSpec {
        context_length: context_length.unwrap_or(defaults.context_length),
        max_output_tokens: max_output_tokens.unwrap_or(defaults.max_output_tokens),
        max_input_tokens: max_input_tokens.unwrap_or(defaults.max_input_tokens),
    })
}

/// 模型规格的**可选覆盖**（配置写入侧）。
///
/// 三项独立可选：`None` = 不覆盖该字段（回退链路继续生效）。与
/// [`from_entry_fields`] 是同一组字段的两个方向——本结构用于**写入**配置条目，
/// `from_entry_fields` 用于从条目**读取**。
///
/// 零值校验不在本结构：`ProviderConfig::validate` 已覆盖三个字段的 `> 0`
/// （`core/src/config/model.rs`），保存链路（`persist_and_reload`）必经它。
///
/// ⚠️ 写侧语义提醒：只填其中一项时，其余两项按 `from_entry_fields` 语义回落
/// **全局默认值**（32768 / 8192 / 8192），**不是**内置规格表。UI 保存"只改一项"
/// 时必须把未填项补成当前生效值，否则「只想调大窗口」会把输出上限静默砍到 8192。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpecOverrides {
    /// 上下文总窗口（token 数，输入+输出共享；`None` = 不覆盖）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_length: Option<usize>,
    /// 单次生成最大输出 token 数（`None` = 不覆盖）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<usize>,
    /// 单次嵌入输入上限（`None` = 不覆盖）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_input_tokens: Option<usize>,
}

impl SpecOverrides {
    /// 三项是否全为 `None`（= 不覆盖任何字段，规格完全由回退链路决定）。
    pub fn is_empty(&self) -> bool {
        self.context_length.is_none()
            && self.max_output_tokens.is_none()
            && self.max_input_tokens.is_none()
    }
}

/// 返回不大于 `v` 的最大 2 的幂；`v = 0` 时返回 0。
pub fn pow2_floor(v: usize) -> usize {
    if v == 0 {
        return 0;
    }
    1usize << (usize::BITS - 1 - v.leading_zeros())
}

/// 输出预算下限：低于该值视为窗口余量不足，返回 `None` 交由压缩链路恢复。
const MIN_MAX_TOKENS: usize = 1024;

/// 输出预算保留系数（×9/10），为输入估算误差与输出增长留出余量。
const MAX_TOKENS_SAFETY: usize = 9;

/// 计算本次请求的动态 max_tokens。
///
/// input_est 优先使用上次请求实测输入（usage.prompt_tokens），
/// 无实测时退化为对新增消息的 TokenEstimator 估算；
/// 输出预算 = min(spec.max_output_tokens, pow2_floor((context − input_est) × 0.9))；
/// 结果 < 1024 时返回 None（调用方跳过请求，交由压缩链路恢复）。
pub fn dynamic_max_tokens(
    spec: &ModelSpec,
    measured_input: Option<usize>,
    new_messages: &[crate::common::types::Message],
) -> Option<usize> {
    let input_est =
        measured_input.unwrap_or_else(|| TokenEstimator::new().estimate_messages(new_messages));
    let remaining = spec.context_length.saturating_sub(input_est);
    let budget = pow2_floor(remaining.saturating_mul(MAX_TOKENS_SAFETY) / 10);
    let max_tokens = spec.max_output_tokens.min(budget);
    (max_tokens >= MIN_MAX_TOKENS).then_some(max_tokens)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_spec_values() {
        let d = ModelSpec::default();
        assert_eq!(d.context_length, 32_768);
        assert_eq!(d.max_output_tokens, 8_192);
        assert_eq!(d.max_input_tokens, 8_192);
    }

    #[test]
    fn test_builtin_deepseek_v4_flash_exact() {
        let spec = builtin_spec("deepseek", "deepseek-v4-flash").unwrap();
        assert_eq!(spec.context_length, 1_000_000);
        assert_eq!(spec.max_output_tokens, 32_000);
        assert_eq!(spec.max_input_tokens, 968_000);
    }

    #[test]
    fn test_builtin_openai_gpt4o_prefix() {
        let spec = builtin_spec("openai", "gpt-4o-mini").unwrap();
        assert_eq!(spec.context_length, 128_000);
        assert_eq!(spec.max_output_tokens, 16_000);
        assert_eq!(spec.max_input_tokens, 112_000);
    }

    #[test]
    fn test_builtin_anthropic_claude_prefix() {
        let spec = builtin_spec("anthropic", "claude-3-5-sonnet-20241022").unwrap();
        assert_eq!(spec.context_length, 200_000);
        assert_eq!(spec.max_output_tokens, 8_000);
        assert_eq!(spec.max_input_tokens, 192_000);
    }

    #[test]
    fn test_builtin_qwen_prefix() {
        let spec = builtin_spec("qwen", "qwen2.5-72b-instruct").unwrap();
        assert_eq!(spec.context_length, 131_000);
        assert_eq!(spec.max_output_tokens, 8_000);
        assert_eq!(spec.max_input_tokens, 123_000);
    }

    #[test]
    fn test_builtin_llama_prefix() {
        let spec = builtin_spec("llama", "llama-3.1-70b-instruct").unwrap();
        assert_eq!(spec.context_length, 128_000);
        assert_eq!(spec.max_output_tokens, 8_000);
        assert_eq!(spec.max_input_tokens, 120_000);
    }

    #[test]
    fn test_builtin_case_insensitive() {
        let spec = builtin_spec("DeepSeek", "DeepSeek-V4-Flash").unwrap();
        assert_eq!(spec.context_length, 1_000_000);
        let spec2 = builtin_spec("OPENAI", "GPT-4O-TURBO").unwrap();
        assert_eq!(spec2.context_length, 128_000);
        let spec3 = builtin_spec("Anthropic", "CLAUDE-3-5").unwrap();
        assert_eq!(spec3.context_length, 200_000);
    }

    #[test]
    fn test_builtin_unknown_model_none() {
        assert!(builtin_spec("deepseek", "deepseek-chat").is_none());
        assert!(builtin_spec("openai", "gpt-3.5-turbo").is_none());
        assert!(builtin_spec("unknown-provider", "totally-unknown-model").is_none());
    }

    /// text-embedding-v4 入表（2026-12-25）：此前未匹配 → 启动对每个 embedding 模型打
    /// 「未匹配内置规格表」WARN（默认 32K/8K 恰好不是 embedding 的真实规格）。
    #[test]
    fn test_builtin_text_embedding_v4() {
        let spec = builtin_spec("bailian", "text-embedding-v4").unwrap();
        assert_eq!(spec.context_length, 8_192);
        assert_eq!(spec.max_input_tokens, 8_192);
        assert_eq!(spec.max_output_tokens, 0, "嵌入模型无输出");
        // 网关 provider 挂同名模型也能命中（第三级兜底）
        assert!(builtin_spec("opencode", "text-embedding-v4").is_some());
        // 不进 chat 模型目录（advertise = false）
        assert!(!builtin_catalog_models("bailian")
            .iter()
            .any(|m| m.name == "text-embedding-v4"));
    }

    #[test]
    fn test_builtin_fallback_model_name_only_gateway_provider() {
        // 网关 provider "opencode" 挂载 deepseek-v4-flash：provider 前缀不匹配，
        // 第三级兜底仅按模型名前缀命中 deepseek 条目
        let spec = builtin_spec("opencode", "deepseek-v4-flash").unwrap();
        assert_eq!(spec.context_length, 1_000_000);
        assert_eq!(spec.max_output_tokens, 32_000);
        assert_eq!(spec.max_input_tokens, 968_000);
    }

    #[test]
    fn test_builtin_fallback_model_name_only_custom_provider() {
        // 自定义 provider + gpt-4o 前缀模型 → 命中 openai 条目
        let spec = builtin_spec("custom", "gpt-4o-mini").unwrap();
        assert_eq!(spec.context_length, 128_000);
        assert_eq!(spec.max_output_tokens, 16_000);
        assert_eq!(spec.max_input_tokens, 112_000);
    }

    #[test]
    fn test_builtin_fallback_model_name_only_ollama_provider() {
        // ollama + "llama3.1:8b"：get(..5) 取 "llama" 前缀，冒号不影响边界
        let spec = builtin_spec("ollama", "llama3.1:8b").unwrap();
        assert_eq!(spec.context_length, 128_000);
        assert_eq!(spec.max_output_tokens, 8_000);
        assert_eq!(spec.max_input_tokens, 120_000);
    }

    #[test]
    fn test_builtin_catalog_hit_display_and_efforts() {
        // deepseek-v4-flash：显示名 + 默认档位 + 规格
        let hit = builtin_catalog("deepseek", "deepseek-v4-flash").unwrap();
        assert_eq!(hit.display_name, Some("DeepSeek V4 Flash"));
        assert_eq!(hit.reasoning_efforts, Some(&["low", "high", "max"][..]));
        assert_eq!(hit.spec.context_length, 1_000_000);

        // 网关 provider 兜底：opencode 挂载 deepseek-v4-flash 同样命中
        let hit = builtin_catalog("opencode", "deepseek-v4-flash").unwrap();
        assert_eq!(hit.display_name, Some("DeepSeek V4 Flash"));

        // 前缀条目（claude）也能提供显示名
        let hit = builtin_catalog("anthropic", "claude-sonnet-4-5").unwrap();
        assert_eq!(hit.display_name, Some("Claude"));
        assert_eq!(hit.reasoning_efforts, None);

        // 未命中 → None
        assert!(builtin_catalog("deepseek", "deepseek-chat").is_none());
        assert!(builtin_catalog("unknown", "totally-unknown").is_none());
    }

    #[test]
    fn test_builtin_catalog_models_deepseek() {
        // deepseek 目录：两个完整模型 id（v4-flash + r1），带规格
        let models = builtin_catalog_models("deepseek");
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].name, "deepseek-v4-flash");
        assert_eq!(models[0].spec.context_length, 1_000_000);
        assert_eq!(
            models[0].reasoning_efforts,
            Some(&["low", "high", "max"][..])
        );
        assert_eq!(models[1].name, "deepseek-r1");
        assert_eq!(models[1].reasoning_efforts, None);

        // 大小写不敏感
        assert_eq!(builtin_catalog_models("DeepSeek").len(), 2);
    }

    #[test]
    fn test_builtin_catalog_kimi_k3() {
        // 官方 kimi provider：目录列表含 kimi-k3（1M 上下文 / 128K 输出 / 档位）
        let models = builtin_catalog_models("kimi");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].name, "kimi-k3");
        assert_eq!(models[0].spec.context_length, 1_000_000);
        assert_eq!(models[0].spec.max_output_tokens, 128_000);
        assert_eq!(
            models[0].reasoning_efforts,
            Some(&["low", "high", "max"][..])
        );

        // 网关兜底：opencode 挂载 kimi-k3 也能命中（第三级模型名前缀匹配）
        let hit = builtin_catalog("opencode", "kimi-k3").unwrap();
        assert_eq!(hit.display_name, Some("Kimi K3"));
        assert_eq!(hit.spec.context_length, 1_000_000);
        assert_eq!(hit.reasoning_efforts, Some(&["low", "high", "max"][..]));

        // 同族其他版本（kimi-k2.7-code 等）不命中 kimi-k3 条目
        assert!(builtin_catalog("opencode", "kimi-k2.7-code").is_none());
    }

    #[test]
    fn test_builtin_catalog_models_gpt4o_advertised_only() {
        // openai 目录只有 advertise 条目（gpt-4o）
        let models = builtin_catalog_models("openai");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].name, "gpt-4o");
    }

    #[test]
    fn test_builtin_catalog_models_not_advertised_empty() {
        // 纯前缀条目（claude/qwen/llama）不进入目录列表；未知 provider 为空
        assert!(builtin_catalog_models("anthropic").is_empty());
        assert!(builtin_catalog_models("qwen").is_empty());
        assert!(builtin_catalog_models("llama").is_empty());
        assert!(builtin_catalog_models("opencode").is_empty());
        assert!(builtin_catalog_models("").is_empty());
    }

    #[test]
    fn test_builtin_fallback_still_none_for_unknown_model() {
        // 第三级也不匹配 → None，避免误伤
        assert!(builtin_spec("unknown", "totally-unknown-model").is_none());
    }

    #[test]
    fn test_resolve_explicit_wins() {
        let explicit = ModelSpec {
            context_length: 64_000,
            max_output_tokens: 4_000,
            max_input_tokens: 60_000,
        };
        let got = resolve_spec(Some(explicit), "openai", "gpt-4o");
        assert_eq!(got, explicit);
    }

    #[test]
    fn test_resolve_builtin_when_no_explicit() {
        let got = resolve_spec(None, "qwen", "qwen2.5-72b-instruct");
        assert_eq!(got.context_length, 131_000);
        assert_eq!(got.max_output_tokens, 8_000);
        assert_eq!(got.max_input_tokens, 123_000);
    }

    #[test]
    fn test_resolve_default_when_unknown() {
        let got = resolve_spec(None, "unknown-provider", "some-model");
        assert_eq!(got, ModelSpec::default());
    }

    #[test]
    fn test_clamp_context_below_output() {
        let spec = ModelSpec {
            context_length: 1_000,
            max_output_tokens: 2_000,
            max_input_tokens: 0,
        };
        let clamped = clamp_spec(spec);
        assert_eq!(clamped.context_length, 2_001);
        assert_eq!(clamped.max_input_tokens, 8_192);
    }

    #[test]
    fn test_clamp_zero_input_budget() {
        let spec = ModelSpec {
            context_length: 32_768,
            max_output_tokens: 8_192,
            max_input_tokens: 0,
        };
        let clamped = clamp_spec(spec);
        assert_eq!(clamped.context_length, 32_768);
        assert_eq!(clamped.max_input_tokens, 8_192);
    }

    #[test]
    fn test_clamp_healthy_spec_unchanged() {
        let spec = ModelSpec {
            context_length: 128_000,
            max_output_tokens: 16_000,
            max_input_tokens: 112_000,
        };
        assert_eq!(clamp_spec(spec), spec);
    }

    #[test]
    fn test_from_entry_fields_all_none() {
        assert_eq!(from_entry_fields(None, None, None), None);
    }

    #[test]
    fn test_from_entry_fields_partial_some() {
        let got = from_entry_fields(Some(64_000), None, None).unwrap();
        assert_eq!(got.context_length, 64_000);
        assert_eq!(got.max_output_tokens, 8_192);
        assert_eq!(got.max_input_tokens, 8_192);

        let got2 = from_entry_fields(None, Some(4_000), Some(60_000)).unwrap();
        assert_eq!(got2.context_length, 32_768);
        assert_eq!(got2.max_output_tokens, 4_000);
        assert_eq!(got2.max_input_tokens, 60_000);
    }

    #[test]
    fn test_pow2_floor() {
        assert_eq!(pow2_floor(0), 0);
        assert_eq!(pow2_floor(1), 1);
        assert_eq!(pow2_floor(2), 2);
        assert_eq!(pow2_floor(3), 2);
        assert_eq!(pow2_floor(1000), 512);
        assert_eq!(pow2_floor(1 << 18), 1 << 18);
    }

    #[test]
    fn test_spec_overrides_is_empty_and_serialize() {
        // 全 None：is_empty 为真，序列化后是空对象（skip_serializing_if）
        let empty = SpecOverrides::default();
        assert!(empty.is_empty());
        assert_eq!(serde_json::to_string(&empty).unwrap(), "{}");

        // 任一有值即非空；序列化只出现填了的字段
        let one = SpecOverrides {
            context_length: Some(200_000),
            ..Default::default()
        };
        assert!(!one.is_empty());
        assert_eq!(
            serde_json::to_string(&one).unwrap(),
            "{\"context_length\":200000}"
        );
    }

    #[test]
    fn test_spec_overrides_deserialize_partial() {
        // 前端只传一项时，其余两项保持 None（不覆盖），由 from_entry_fields 决定语义
        let got: SpecOverrides = serde_json::from_str("{\"max_output_tokens\": 8000}").unwrap();
        assert_eq!(got.max_output_tokens, Some(8_000));
        assert_eq!(got.context_length, None);
        assert_eq!(got.max_input_tokens, None);
        // 空对象 = 不覆盖
        assert!(serde_json::from_str::<SpecOverrides>("{}")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn test_dynamic_max_tokens_measured_input_priority() {
        // 实测优先：remaining = 1_000_000 − 700_000 = 300_000，
        // ×0.9 = 270_000 → pow2_floor = 262_144，min(32_000, 262_144) = 32_000（cap 生效）
        let spec = ModelSpec {
            context_length: 1_000_000,
            max_output_tokens: 32_000,
            max_input_tokens: 968_000,
        };
        let messages = vec![crate::common::types::Message::user("unused payload")];
        assert_eq!(
            dynamic_max_tokens(&spec, Some(700_000), &messages),
            Some(32_000)
        );
    }

    #[test]
    fn test_dynamic_max_tokens_estimate_fallback() {
        // 无实测走估算：新消息极小 → 预算巨大 → 返回 max_output_tokens
        let spec = ModelSpec {
            context_length: 1_000_000,
            max_output_tokens: 32_000,
            max_input_tokens: 968_000,
        };
        let messages = vec![crate::common::types::Message::user("hi")];
        assert_eq!(dynamic_max_tokens(&spec, None, &messages), Some(32_000));
    }

    #[test]
    fn test_dynamic_max_tokens_near_window() {
        // remaining 28_000 × 0.9 = 25_200 → pow2_floor = 16_384 → min(16_000, 16_384) = 16_000
        let spec = ModelSpec {
            context_length: 128_000,
            max_output_tokens: 16_000,
            max_input_tokens: 112_000,
        };
        let messages = vec![];
        assert_eq!(
            dynamic_max_tokens(&spec, Some(100_000), &messages),
            Some(16_000)
        );
    }

    #[test]
    fn test_dynamic_max_tokens_larger_input() {
        // remaining 8_000 × 0.9 = 7_200 → pow2_floor = 4_096 → min(16_000, 4_096) = 4_096
        let spec = ModelSpec {
            context_length: 128_000,
            max_output_tokens: 16_000,
            max_input_tokens: 112_000,
        };
        let messages = vec![];
        assert_eq!(
            dynamic_max_tokens(&spec, Some(120_000), &messages),
            Some(4_096)
        );
    }

    #[test]
    fn test_dynamic_max_tokens_over_window() {
        // 输入超窗：saturating_sub → remaining 0 → 预算 0 < 1024 → None
        let spec = ModelSpec {
            context_length: 128_000,
            max_output_tokens: 16_000,
            max_input_tokens: 112_000,
        };
        let messages = vec![];
        assert_eq!(dynamic_max_tokens(&spec, Some(200_000), &messages), None);
    }

    #[test]
    fn test_dynamic_max_tokens_below_min_threshold() {
        // remaining 1137 × 0.9 = 1023 → pow2_floor = 512 < 1024 → None
        let spec = ModelSpec {
            context_length: 128_000,
            max_output_tokens: 16_000,
            max_input_tokens: 112_000,
        };
        let messages = vec![];
        assert_eq!(
            dynamic_max_tokens(&spec, Some(128_000 - 1137), &messages),
            None
        );
    }

    #[test]
    fn test_dynamic_max_tokens_at_min_threshold() {
        // remaining 1138 × 0.9 = 1024 → pow2_floor = 1024 → Some(1024)
        let spec = ModelSpec {
            context_length: 128_000,
            max_output_tokens: 16_000,
            max_input_tokens: 112_000,
        };
        let messages = vec![];
        assert_eq!(
            dynamic_max_tokens(&spec, Some(128_000 - 1138), &messages),
            Some(1024)
        );
    }

    #[test]
    fn test_dynamic_max_tokens_cap_wins() {
        // 预算 65_536 > cap 16_000 → 返回 cap
        let spec = ModelSpec {
            context_length: 128_000,
            max_output_tokens: 16_000,
            max_input_tokens: 112_000,
        };
        let messages = vec![];
        assert_eq!(dynamic_max_tokens(&spec, Some(0), &messages), Some(16_000));
    }
}
