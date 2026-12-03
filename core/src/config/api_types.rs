//! 共享的 API 配置类型。
//!
//! 本模块定义 server 和 gui 共用的请求/响应类型。

use crate::common::error::TianyanError;
use serde::{Deserialize, Serialize};

use super::model::{ModelCapability, ModelRef};

/// 模型提供商摘要（供前端列表展示）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProviderInfo {
    /// 提供商名称。
    pub name: String,
    /// API 端点地址。
    pub endpoint: String,
    /// 是否启用。
    pub enabled: bool,
    /// 模型数量。
    pub model_count: usize,
}

/// 模型条目摘要（供前端列表展示）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelInfo {
    /// 模型名称。
    pub name: String,
    /// 所属提供商。
    pub provider: String,
    /// 能力标签列表。
    pub capabilities: Vec<ModelCapability>,
    /// 该模型支持的思考强度档位值（每个模型自己声明的，如 "low"/"high"/"max"；
    /// None = 不支持思考）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_efforts: Option<Vec<String>>,
    /// 思考参数的 wire 形态（`reasoning_effort` / `thinking_budget`）。
    ///
    /// None = 未显式配置，由模型名嗅探决定（qwen 思考族 → `thinking_budget`，
    /// 其余 → `reasoning_effort`）。配置页据此预填「下发形态」选择器。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking_param: Option<String>,
    /// 上下文窗口长度（token）。配置了该字段时下发，供前端计算上下文占用百分比。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_length: Option<usize>,
    /// 单次最大输出 token 数（配置了该字段时下发）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<usize>,
    /// 内置目录命中信息（advisory：显示名 + 默认档位；未命中时缺省）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog: Option<ModelCatalogInfo>,
}

/// 内置目录命中信息（advisory：显示名 + 默认档位）。
///
/// 仅用于展示与扫描预填，不改变任何运行时行为（规格解析仍走
/// 显式配置 > 内置规格表 > 默认 的既有链路）。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelCatalogInfo {
    /// 内置目录显示名（如 "DeepSeek V4 Flash"）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// 内置目录默认思考档位（如 ["low","high","max"]；advisory，UI 自动附加 "off"）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_efforts: Option<Vec<String>>,
}

/// 模型服务列表响应。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelsResponse {
    /// 提供商列表。
    pub providers: Vec<ProviderInfo>,
    /// 模型列表。
    pub models: Vec<ModelInfo>,
    /// 各能力偏好。
    pub preferences: PreferencesInfo,
}

/// 偏好信息。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct PreferencesInfo {
    /// 聊天首选模型。
    pub chat: Option<ModelRef>,
    /// 嵌入首选模型。
    pub embedding: Option<ModelRef>,
    /// 视觉首选模型。
    pub vision: Option<ModelRef>,
}

/// 切换默认模型请求。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwitchModelRequest {
    /// 模型名称。
    pub model: String,
    /// 能力类型。
    #[serde(default)]
    pub capability: Option<ModelCapability>,
    /// 目标提供商名称（可选）。
    ///
    /// 同一模型名注册在多个已启用提供商时（如两个网关都挂载
    /// `glm-5.3-flash`）用于精确消歧；缺省保持历史语义：
    /// 第一个拥有该模型的已启用提供商。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

impl SwitchModelRequest {
    /// 验证请求参数。
    pub fn validate(&self) -> Result<(), TianyanError> {
        if self.model.trim().is_empty() {
            return Err(TianyanError::Custom(format!(
                "'{}' 的配置值无效：{}",
                "switch_model.model", "模型名不能为空"
            )));
        }
        Ok(())
    }
}

/// 更新配置响应。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateConfigResponse {
    /// 是否成功。
    pub success: bool,
    /// 响应消息。
    pub message: String,
}
