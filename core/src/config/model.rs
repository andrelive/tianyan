//! 模型配置模块。
//!
//! 本模块定义模型提供商、模型条目和能力偏好的统一配置类型。
//!
//! # 配置结构
//!
//! ```toml
//! [[models.providers]]
//! name = "openai"
//! endpoint = "https://api.openai.com/v1"
//! api_key = "${OPENAI_API_KEY}"
//!
//! [[models.providers.models]]
//! name = "deepseek-v4-flash"
//! capabilities = ["chat"]
//! # 思考强度档位（每个模型自己的；缺省查内置模型表，不支持思考的模型不配置）
//! reasoning_efforts = ["off", "low", "medium", "high"]
//!
//! [[models.providers.models]]
//! name = "text-embedding-3-small"
//! capabilities = ["text-embedding"]
//!
//! [models.preferences]
//! chat = { provider = "openai", model = "gpt-4" }
//! embedding = { provider = "openai", model = "text-embedding-3-small" }
//! ```

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

use super::presets::{self, ProviderPreset};

// ─── 模型能力标签 ───

/// 模型能力标签。
///
/// 每个模型可以拥有 1-N 个能力标签，表示该模型支持的功能类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ModelCapability {
    /// 推理 / 对话补全
    Chat,
    /// 多模态理解（VLM — 图片→文本描述）
    Vision,
    /// 文本嵌入（文本→向量）
    TextEmbedding,
    /// 多模态嵌入（图片→向量，用于视觉相似性搜索）
    MultimodalEmbedding,
}

impl std::fmt::Display for ModelCapability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Chat => write!(f, "chat"),
            Self::Vision => write!(f, "vision"),
            Self::TextEmbedding => write!(f, "text-embedding"),
            Self::MultimodalEmbedding => write!(f, "multimodal-embedding"),
        }
    }
}

// ─── 传输层思考方言 ───

/// 传输层"思考"方言。
///
/// 决定历史 assistant 消息的思考内容在 HTTP wire 上用哪个字段名表达。
/// 各 OpenAI 兼容实现的字段名并不统一：DeepSeek 官方与 OpenAI 生态用
/// `reasoning_content`，ollama 的 OpenAI 兼容层用 `reasoning`。发错字段名
/// 时服务端会**静默丢弃**（Go 的 `encoding/json` 忽略未知字段），请求仍然
/// 成功，但思考内容根本没进 prompt——上下文与多轮一致性悄悄受损。
///
/// 本类型只描述"字段名"这一件事，与思考强度档位（模型维度）正交。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ThinkingField {
    /// DeepSeek / OpenAI 生态：assistant 消息上的 `reasoning_content`。
    #[default]
    #[serde(rename = "reasoning_content")]
    ReasoningContent,
    /// ollama OpenAI 兼容层：assistant 消息上的 `reasoning`。
    #[serde(rename = "reasoning")]
    Ollama,
}

impl ThinkingField {
    /// 该方言在 wire 上使用的字段名。
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::ReasoningContent => "reasoning_content",
            Self::Ollama => "reasoning",
        }
    }

    /// 按 endpoint 与提供商名称嗅探方言（仅在未显式配置时使用）。
    ///
    /// 只认已知的 ollama 域名与默认端口，以及名称里含 `ollama` 的提供商；
    /// 其余一律回落到 `reasoning_content`。**刻意不猜测自建域名/代理**——
    /// 猜错时用户可用 `thinking_field` 显式覆盖，而不是让嗅探去赌。
    pub fn sniff(endpoint: &str, provider_name: &str) -> Self {
        let ep = endpoint.to_ascii_lowercase();
        let name = provider_name.to_ascii_lowercase();
        if ep.contains("ollama") || ep.contains(":11434") || name.contains("ollama") {
            Self::Ollama
        } else {
            Self::ReasoningContent
        }
    }
}

// ─── Wire 方言（各「OpenAI 兼容」实现的细节差异，单点描述）───

/// 缓存命中 token 的 wire 字段来源。
///
/// 各 OpenAI 兼容实现的标识不统一：DeepSeek 官方用顶层 `prompt_cache_hit_tokens`、
/// DashScope 用顶层 `input_cache_hit_tokens`、OpenAI 标准用
/// `prompt_tokens_details.cached_tokens`。
///
/// 失败性质为**可见**（探不到即 0、无歧义），因此消费侧保留全字段探测链兜底：
/// 本枚举只决定**首选**字段（更精确），未命中时仍回落探测（更鲁棒）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CacheField {
    /// OpenAI 标准：`prompt_tokens_details.cached_tokens`。
    #[default]
    #[serde(rename = "prompt_tokens_details.cached_tokens")]
    OpenAiDetails,
    /// DeepSeek 官方：顶层 `prompt_cache_hit_tokens`。
    #[serde(rename = "prompt_cache_hit_tokens")]
    DeepSeekTop,
    /// DashScope（阿里云百炼）：顶层 `input_cache_hit_tokens`。
    #[serde(rename = "input_cache_hit_tokens")]
    DashScopeTop,
}

impl CacheField {
    /// wire 字段路径（顶层字段为单元素，嵌套字段按层级展开）。
    pub fn wire_path(self) -> &'static [&'static str] {
        match self {
            Self::OpenAiDetails => &["prompt_tokens_details", "cached_tokens"],
            Self::DeepSeekTop => &["prompt_cache_hit_tokens"],
            Self::DashScopeTop => &["input_cache_hit_tokens"],
        }
    }
}

/// 思考强度参数的 wire 形态。
///
/// 失败性质为**静默**（服务端忽略不认识的参数，请求仍成功但思考过程不受控），
/// 因此缺省只能靠模型名嗅探，且必须可显式覆盖。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThinkingParam {
    /// OpenAI 标准：`reasoning_effort`（档位值原样透传）。
    #[serde(rename = "reasoning_effort")]
    ReasoningEffort,
    /// DashScope Qwen 思考族原生：`thinking_budget`（档位 → 预算映射）。
    #[serde(rename = "thinking_budget")]
    ThinkingBudget,
}

impl ThinkingParam {
    /// 配置面 / API 面的稳定标识（与 serde rename 一致）。
    ///
    /// 为什么单独给方法：前端「下发形态」选择器与配置页回填都要这个字符串，
    /// 而 serde 的 rename 只能经序列化取到 —— 让调用方各自 `to_value` 一遍
    /// 既啰嗦又可能被某个 `skip_serializing_if` 悄悄改成另一个结果。
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::ReasoningEffort => "reasoning_effort",
            Self::ThinkingBudget => "thinking_budget",
        }
    }

    /// 缺省嗅探：Qwen 思考族（模型名含 `qwen`，大小写不敏感）用 DashScope 原生
    /// `thinking_budget`，其余 OpenAI 兼容族用 `reasoning_effort`。
    ///
    /// 该差异是**模型级**而非 provider 级（同一 DashScope 下 Qwen 与其它模型不同），
    /// 故嗅探输入是模型名。
    pub fn sniff(model: &str) -> Self {
        if model.to_lowercase().contains("qwen") {
            Self::ThinkingBudget
        } else {
            Self::ReasoningEffort
        }
    }
}

/// 嵌入响应 usage 的字段形状。
///
/// 失败性质为**可见**（缺必填字段直接反序列化失败并上抛），消费侧一律宽容解析：
/// 缺 `prompt_tokens` 时以 `total_tokens` 兜底（嵌入请求没有 completion 侧，
/// 二者语义重合）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum EmbeddingUsageShape {
    /// 标准：`prompt_tokens` + `total_tokens`。
    #[default]
    #[serde(rename = "prompt_and_total")]
    PromptAndTotal,
    /// 仅 `total_tokens`（DashScope `text-embedding-v4` 实测）。
    #[serde(rename = "total_only")]
    TotalOnly,
}

/// provider 方言预设名。
///
/// 新增服务商的**数据接入面**：命中已知预设 = 加一行映射，不改代码；
/// 长尾 / 自建网关用 [`DialectPreset::Custom`] + 字段级覆盖。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum DialectPreset {
    /// OpenAI 官方与行为一致的自建网关（全字段默认）。缺省值。
    #[default]
    #[serde(rename = "openai_compatible")]
    OpenAiCompatible,
    /// DeepSeek 官方。
    #[serde(rename = "deepseek")]
    DeepSeek,
    /// DashScope（阿里云百炼）兼容模式。
    #[serde(rename = "dashscope")]
    DashScope,
    /// ollama（含其 OpenAI 兼容层）。
    #[serde(rename = "ollama")]
    Ollama,
    /// 自定义：不猜任何方言，全部由字段级覆盖决定。
    #[serde(rename = "custom")]
    Custom,
}

impl DialectPreset {
    /// 按端点 / 提供商名称嗅探预设（只认高置信特征）。
    ///
    /// 沿用 `ThinkingField::sniff` 的既有纪律：**刻意不猜测自建域名 / 代理**——
    /// 猜错时用户可显式指定 `dialect` 覆盖，而不是让嗅探去赌。
    pub fn sniff(endpoint: &str, provider_name: &str) -> Self {
        let ep = endpoint.to_ascii_lowercase();
        let name = provider_name.to_ascii_lowercase();
        if ep.contains("ollama") || ep.contains(":11434") || name.contains("ollama") {
            Self::Ollama
        } else if ep.contains("dashscope")
            || ep.contains("aliyuncs")
            || name.contains("dashscope")
            || name.contains("bailian")
        {
            Self::DashScope
        } else if ep.contains("deepseek") || name.contains("deepseek") {
            Self::DeepSeek
        } else {
            Self::OpenAiCompatible
        }
    }
}

/// provider wire 方言：各「OpenAI 兼容」实现细节差异的**单点描述**。
///
/// 构造时由 [`ProviderConfig::resolve_dialect`] 解析一次并缓存在客户端，
/// 请求 / 响应路径上不再做任何判定（与 [`ThinkingField`] 既有形态同构）。
///
/// **设计边界**：只描述**声明式 wire 差异**（字段名 / 参数名 / 字段存在性）。
/// 语义推断类差异（上游错误文本分类、流式空响应识别）**不入本表**——它们是
/// 启发式推断，数据化会退化为「让用户描述错误文本格式」。
///
/// **协议级差异另论**：非 OpenAI 协议（Anthropic Messages / Gemini 等）的差异
/// 不可由本表吸收，应按 `model/provider/mod.rs` 既有约定拆分子目录独立实现。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderDialect {
    /// 历史思考内容的 wire 字段（静默失败 → 必须显式可配）。
    pub thinking_field: ThinkingField,
    /// 缓存命中 token 的首选字段（可见失败 → 允许探测兜底）。
    pub cache_field: CacheField,
    /// 思考参数形态；`None` = 按模型名嗅探（见 [`ThinkingParam::sniff`]）。
    pub thinking_param: Option<ThinkingParam>,
    /// 嵌入响应 usage 形状（可见失败 → 宽容解析）。
    pub embedding_usage: EmbeddingUsageShape,
}

impl ProviderDialect {
    /// 预设 → 方言参数表（新增服务商在此加一行即可）。
    pub fn for_preset(preset: DialectPreset) -> Self {
        match preset {
            DialectPreset::OpenAiCompatible | DialectPreset::Custom => Self {
                thinking_field: ThinkingField::ReasoningContent,
                cache_field: CacheField::OpenAiDetails,
                thinking_param: None,
                embedding_usage: EmbeddingUsageShape::PromptAndTotal,
            },
            DialectPreset::DeepSeek => Self {
                thinking_field: ThinkingField::ReasoningContent,
                cache_field: CacheField::DeepSeekTop,
                thinking_param: None,
                embedding_usage: EmbeddingUsageShape::PromptAndTotal,
            },
            DialectPreset::DashScope => Self {
                thinking_field: ThinkingField::ReasoningContent,
                cache_field: CacheField::DashScopeTop,
                thinking_param: None,
                embedding_usage: EmbeddingUsageShape::TotalOnly,
            },
            DialectPreset::Ollama => Self {
                thinking_field: ThinkingField::Ollama,
                cache_field: CacheField::OpenAiDetails,
                thinking_param: None,
                embedding_usage: EmbeddingUsageShape::PromptAndTotal,
            },
        }
    }

    /// 思考参数方言：显式声明 > 模型名嗅探（模型级差异，输入是模型名）。
    pub fn thinking_param_for(self, model: &str) -> ThinkingParam {
        self.thinking_param
            .unwrap_or_else(|| ThinkingParam::sniff(model))
    }
}

// ─── 请求头修饰（ADR-046）───

/// 动态请求头的受控变量源。
///
/// 变量源是**编译期枚举**：新来源 = 加一个变体 + [`HeaderSource::resolve`] 一行。
/// **刻意不引入 `${...}` 模板字符串**——模板把声明式变半编程（转义 / 注入 /
/// 未知变量 / 错误语义都是新失败模式）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HeaderSource {
    /// 当前请求所属会话 ID（AgentLoop 填充；非会话请求（压缩 / judge 等）
    /// 无值 → 注入点使用 [`HeaderSource::NON_SESSION_FALLBACK`] 兜底）。
    #[serde(rename = "session_id")]
    SessionId,
}

impl HeaderSource {
    /// 非会话请求（压缩 / judge / 后台摘要 / 测试连接等）的稳定兜底值。
    ///
    /// 部分网关（opencode）对缺失绑定头的请求直接 400（`MissingSessionID`）：
    /// 「跳过」策略会让整类非对话请求静默失败（历史事故：上下文超阈值但压缩
    /// 一直不生效）。稳定值保证所有出站请求均满足网关要求，且网关侧可将其
    /// 识别为天演后台流量。
    pub const NON_SESSION_FALLBACK: &'static str = "tianyan-background";

    /// 按来源求值（`None` = 本次请求无该变量 → 注入点使用
    /// [`HeaderSource::NON_SESSION_FALLBACK`] 兜底，不跳过该头）。
    ///
    /// **扩展点**：新变量源在此加一行；发送单点不感知来源种类。
    pub fn resolve(self, session_id: Option<&str>) -> Option<String> {
        match self {
            Self::SessionId => session_id.map(str::to_string),
        }
    }

    /// 配置 / UI 展示名（与 serde 形态一致：`session_id`）。
    pub fn wire_name(self) -> &'static str {
        match self {
            Self::SessionId => "session_id",
        }
    }
}

/// 动态请求头绑定：header 名 → 受控变量源（ADR-046）。
///
/// 序列化形态（TOML）：
///
/// ```toml
/// [[models.providers.dynamic_headers]]
/// name = "x-opencode-session"
/// source = "session_id"
/// ```
///
/// `ProviderConfig.dynamic_headers`：`None` = 取预置；`Some([])` = 显式清空。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeaderBinding {
    /// header 名（如 `x-opencode-session`）。
    pub name: String,
    /// 值来源（受控枚举，非模板）。
    pub source: HeaderSource,
}

// ─── 模型提供商 ───

/// 模型提供商配置。
///
/// 每个提供商拥有独立的连接信息（endpoint + api_key + timeout），
/// 其下可注册多个模型，每个模型声明自己的能力标签。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    /// 提供商名称（如 "openai"、"deepseek"）。
    pub name: String,
    /// API 端点 URL（可留空：命中预置时由预置补齐 — ADR-046；未命中且为空则校验失败）。
    pub endpoint: String,
    /// API 密钥（支持 `${ENV_VAR}` 格式引用环境变量）。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub api_key: Option<String>,
    /// 此提供商下的模型列表。
    #[serde(default)]
    pub models: Vec<ModelEntry>,
    /// 请求超时时间（秒），默认 60。
    ///
    /// 语义 = **块间空闲超时**：相邻数据块之间允许的最长无数据间隔
    /// （**非总时长**——流式长输出不受限；见 `common::http` 的读空闲语义）。
    #[serde(default = "default_timeout")]
    pub timeout: u64,
    /// 首 token 预算（秒），默认 300。
    ///
    /// 语义 = 「请求发出 → 首个字节 / 事件」的最长等待：覆盖**大上下文
    /// 预填充**（上游在算 prompt，长时间无任何输出是正常的）与弱网首包。
    /// 与块间空闲（`timeout`）**独立**——长预填充不等于 provider 挂死；
    /// 旧实现两者共用一个预算，长预填充被当空闲误杀（首字符一直回不来）。
    #[serde(default = "default_first_token_timeout")]
    pub first_token_timeout: u64,
    /// 是否启用此提供商，默认 true。
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// 自定义请求头。
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// 传输层思考字段名（可选）。
    ///
    /// 缺省时按 endpoint / 名称嗅探（见 [`ThinkingField::sniff`]），再回落
    /// 到 `reasoning_content`。自建代理或嗅探不到的网关用此字段显式指定。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub thinking_field: Option<ThinkingField>,
    /// wire 方言预设（可选）。
    ///
    /// 缺省按 endpoint / 名称嗅探（[`DialectPreset::sniff`]）；显式指定用于
    /// 嗅探不到的网关（自定义域名 / 中转）——**这是新增服务商的主接入面**：
    /// 命中已知预设即在 preset 表加一行映射，长尾显式指定或走各自的字段覆盖，
    /// 二者都不改请求路径代码。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub dialect: Option<DialectPreset>,
    /// 请求 User-Agent 覆盖（可选，ADR-046）。
    ///
    /// 解析链：本字段 > `headers` 手工项 > 预置表 > `tianyan/{VERSION}`
    /// （见 [`ProviderConfig::resolve_user_agent`]）。专属 UA 是网关通行要求
    /// （opencode 明确拒绝通用 SDK / HTTP 库名；风控网关亦拦截）。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub user_agent: Option<String>,
    /// 动态请求头绑定表（可选，ADR-046）。
    ///
    /// `None` = 取预置（如 opencode 系的 `x-opencode-session` 会话头）；
    /// `Some([])` = 显式清空（退出预置行为）。变量源是受控枚举
    /// （[`HeaderSource`]），**不引入模板字符串**。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub dynamic_headers: Option<Vec<HeaderBinding>>,
    /// 预置引用（可选）：显式指定预置 id（缺省按 [`ProviderConfig::name`]
    /// 匹配，均大小写不敏感）。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub preset: Option<String>,
}

impl ProviderConfig {
    /// 解析传输层思考字段名：显式配置 > 方言单点（预设 / 嗅探）。
    ///
    /// 保留本方法作为单字段便捷入口（字段名是静默失败项，历史上先落地）；
    /// 其余方言项一律经 [`ProviderConfig::resolve_dialect`] 取用。
    pub fn resolve_thinking_field(&self) -> ThinkingField {
        self.resolve_dialect().thinking_field
    }

    /// 解析该提供商的 wire 方言（差异判定**单点**）：显式配置 > 预设 > 嗅探 > 默认。
    ///
    /// 在客户端构造时调用一次并缓存，请求 / 响应路径上不再做判定。
    /// 只覆盖声明式 wire 差异；语义推断类差异（错误分类等）不在此列。
    pub fn resolve_dialect(&self) -> ProviderDialect {
        let preset = self
            .dialect
            .unwrap_or_else(|| DialectPreset::sniff(&self.endpoint, &self.name));
        let mut dialect = ProviderDialect::for_preset(preset);
        // 显式字段级覆盖优先于预设 / 嗅探：`thinking_field` 是既有配置面
        // （字段名发错即静默丢上下文），单点化不得让它失效。
        if let Some(field) = self.thinking_field {
            dialect.thinking_field = field;
        }
        dialect
    }

    /// 匹配的预置条目（ADR-046）：显式 `preset` 字段 > `name` 精确匹配
    /// （均大小写不敏感）。
    pub fn matched_preset(&self) -> Option<&'static ProviderPreset> {
        if let Some(id) = self
            .preset
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if let Some(p) = presets::find_preset(id) {
                return Some(p);
            }
            tracing::warn!(provider = %self.name, preset = %id, "预置 id 未命中，回落按名称匹配");
        }
        presets::find_preset(&self.name)
    }

    /// 解析动态请求头绑定（ADR-046）：显式 > 预置 > 空（整体替换，不逐条合并）。
    pub fn resolve_dynamic_headers(&self) -> Vec<HeaderBinding> {
        match &self.dynamic_headers {
            Some(list) => list.clone(),
            None => self
                .matched_preset()
                .map(|preset| {
                    preset
                        .dynamic_headers
                        .iter()
                        .map(|(name, source)| HeaderBinding {
                            name: (*name).to_string(),
                            source: *source,
                        })
                        .collect()
                })
                .unwrap_or_default(),
        }
    }

    /// 解析 User-Agent（ADR-046）：
    /// 字段 > `headers` 手工项 > 预置 > `tianyan/{VERSION}`。
    pub fn resolve_user_agent(&self) -> String {
        if let Some(ua) = self
            .user_agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return ua.to_string();
        }
        for (key, value) in &self.headers {
            if key.eq_ignore_ascii_case("user-agent") && !value.trim().is_empty() {
                return value.clone();
            }
        }
        if let Some(preset) = self.matched_preset() {
            if let Some(ua) = preset.user_agent {
                return ua.to_string();
            }
        }
        format!("tianyan/{}", crate::VERSION)
    }

    /// 解析有效端点（ADR-046）：显式配置 > 预置 > `None`（未配置且未命中预置）。
    ///
    /// 命中预置（`name` / `preset` 匹配）时 endpoint 可留空——运行时与方言 /
    /// UA / 动态头同链解析；显式配置（非空字符串）永远优先。
    pub fn resolve_endpoint(&self) -> Option<String> {
        let explicit = self.endpoint.trim();
        if !explicit.is_empty() {
            return Some(explicit.to_string());
        }
        self.matched_preset()
            .map(|preset| preset.endpoint.to_string())
    }

    /// 解析 API 密钥（支持 `${ENV_VAR}` 格式）。
    pub fn resolve_api_key(&self) -> String {
        let raw = self.api_key.as_deref().unwrap_or("");
        if raw.starts_with("${") && raw.ends_with('}') {
            let var_name = &raw[2..raw.len() - 1];
            std::env::var(var_name).unwrap_or_else(|_| raw.to_string())
        } else {
            raw.to_string()
        }
    }

    /// 获取有效的 API 端点 URL（ADR-046：显式配置 > 预置）。
    ///
    /// 命中预置（`name` / `preset` 匹配）时 endpoint 可留空——由预置补齐；
    /// 未配置且未命中预置时报错。
    pub fn get_endpoint(&self) -> Result<String, String> {
        let endpoint = self
            .resolve_endpoint()
            .ok_or_else(|| "API 端点 URL 不能为空（未配置且未命中预置）".to_string())?;
        if !endpoint.starts_with("http://") && !endpoint.starts_with("https://") {
            return Err(format!(
                "API 端点 URL 格式无效：{}，必须以 http:// 或 https:// 开头",
                endpoint
            ));
        }
        Ok(endpoint)
    }

    /// 验证提供商配置是否有效。
    pub fn validate(&self) -> Result<(), String> {
        if self.name.is_empty() {
            return Err("提供商名称不能为空".to_string());
        }
        self.get_endpoint()?;
        if self.models.is_empty() {
            return Err(format!("提供商 '{}' 至少需要一个模型", self.name));
        }
        for (i, model) in self.models.iter().enumerate() {
            if model.name.is_empty() {
                return Err(format!(
                    "提供商 '{}' 的第 {} 个模型名称为空",
                    self.name,
                    i + 1
                ));
            }
            if model.capabilities.is_empty() {
                return Err(format!(
                    "模型 '{}' (提供商 '{}') 至少需要一个能力标签",
                    model.name, self.name
                ));
            }
            for (field, value) in [
                ("context_length", model.context_length),
                ("max_output_tokens", model.max_output_tokens),
                ("max_input_tokens", model.max_input_tokens),
            ] {
                if value == Some(0) {
                    return Err(format!(
                        "模型 '{}' (提供商 '{}') 的 {} 必须大于 0",
                        model.name, self.name, field
                    ));
                }
            }
        }
        if self.timeout == 0 {
            return Err("超时时间必须大于 0".to_string());
        }
        if self.timeout > 3600 {
            return Err("超时时间不能超过 3600 秒".to_string());
        }
        if self.first_token_timeout == 0 {
            return Err("首 token 预算必须大于 0".to_string());
        }
        if self.first_token_timeout > 3600 {
            return Err("首 token 预算不能超过 3600 秒".to_string());
        }
        self.validate_dynamic_headers()?;
        Ok(())
    }

    /// 动态请求头校验（ADR-046）：名合法（`HeaderName` 解析）+ 无重名
    /// （大小写不敏感；静态 `headers` ∪ 动态列表合并视图；预置绑定参与校验）。
    fn validate_dynamic_headers(&self) -> Result<(), String> {
        let mut seen: Vec<String> = self
            .headers
            .keys()
            .map(|key| key.to_ascii_lowercase())
            .collect();
        for binding in self.resolve_dynamic_headers() {
            if reqwest::header::HeaderName::from_bytes(binding.name.as_bytes()).is_err() {
                return Err(format!(
                    "提供商 '{}' 的动态请求头名 '{}' 非法",
                    self.name, binding.name
                ));
            }
            let lower = binding.name.to_ascii_lowercase();
            if seen.contains(&lower) {
                return Err(format!(
                    "提供商 '{}' 的动态请求头 '{}' 与已有请求头重名",
                    self.name, binding.name
                ));
            }
            seen.push(lower);
        }
        Ok(())
    }
}

impl Default for ProviderConfig {
    /// 与 serde 默认对齐（timeout 60 / first_token_timeout 300 / enabled true）。
    ///
    /// 供结构体更新语法 `..Default::default()` 补新增字段（构造点不重复列举
    /// 全量字段的"默认值噪音"）；**不要**直接 `ProviderConfig::default()` 构造
    /// （name / endpoint 为空，validate 必拒）。
    fn default() -> Self {
        Self {
            name: String::new(),
            endpoint: String::new(),
            api_key: None,
            models: Vec::new(),
            timeout: default_timeout(),
            first_token_timeout: default_first_token_timeout(),
            enabled: default_true(),
            headers: HashMap::new(),
            thinking_field: None,
            dialect: None,
            user_agent: None,
            dynamic_headers: None,
            preset: None,
        }
    }
}

// ─── 模型条目 ───

/// 模型条目。
///
/// 描述一个模型实例的名称和能力标签。
/// 能力标签决定该模型可用于哪种任务（推理、视觉、嵌入等）。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ModelEntry {
    /// 模型名称（如 "gpt-4"、"text-embedding-3-small"）。
    pub name: String,
    /// 能力标签列表。
    #[serde(default)]
    pub capabilities: Vec<ModelCapability>,
    /// 上下文总窗口（token 数，输入+输出共享）。缺省查内置规格表。
    #[serde(default)]
    pub context_length: Option<usize>,
    /// 单次生成最大输出 token 数。缺省查内置规格表。
    #[serde(default)]
    pub max_output_tokens: Option<usize>,
    /// 单次嵌入输入上限（仅 embedding 模型生效）。缺省查内置规格表。
    #[serde(default)]
    pub max_input_tokens: Option<usize>,
    /// 该模型支持的思考强度档位值（每个模型自己声明的档位集，如 ["low","high","max"]，
    /// 值由厂商/用户自由定义；None = 不支持思考，对话中不显示思考选择）。
    /// "off" 为内置语义：不附加思考参数。
    #[serde(default)]
    pub reasoning_efforts: Option<Vec<String>>,
    /// 思考强度**参数形态**覆盖（可选）。
    ///
    /// 该差异是**模型级**的（同一 provider 下 Qwen 族与其它模型不同），缺省按
    /// 模型名嗅探（[`ThinkingParam::sniff`]）。参数发错会被服务端**静默忽略**
    /// （请求仍成功、但思考强度不受控），故提供显式覆盖逃生门。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub thinking_param: Option<ThinkingParam>,
}

// ─── 模型偏好 ───

/// 模型偏好配置。
///
/// 按能力维度指定首选模型。
/// 未配置的能力将自动匹配第一个符合条件的模型。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ModelPreferences {
    /// 推理 / 对话首选模型。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat: Option<ModelRef>,
    /// 文本嵌入首选模型。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embedding: Option<ModelRef>,
    /// 视觉分析首选模型。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vision: Option<ModelRef>,
}

/// 模型引用。
///
/// 通过提供商名称 + 模型名称唯一定位一个模型实例。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelRef {
    /// 提供商名称。
    pub provider: String,
    /// 模型名称。
    pub model: String,
}

// ─── 顶层配置 ───

/// 模型配置。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ModelsConfig {
    /// 模型提供商列表。
    #[serde(default)]
    pub providers: Vec<ProviderConfig>,
    /// 能力偏好（可选，不填则自动匹配）。
    #[serde(default)]
    pub preferences: ModelPreferences,
}

impl ModelsConfig {
    /// 验证模型配置。
    pub fn validate(&self) -> Result<(), String> {
        if self.providers.is_empty() {
            return Err("至少需要配置一个模型提供商".to_string());
        }
        for provider in &self.providers {
            provider.validate()?;
        }
        Ok(())
    }

    /// 按能力查找模型条目。
    ///
    /// 优先使用 `preferences` 中指定的模型，未指定则自动匹配
    /// 第一个拥有该能力的已启用模型。
    pub fn resolve(&self, capability: ModelCapability) -> Option<ModelRef> {
        // 1. 检查偏好
        let pref = match capability {
            ModelCapability::Chat => &self.preferences.chat,
            ModelCapability::Vision => &self.preferences.vision,
            ModelCapability::TextEmbedding | ModelCapability::MultimodalEmbedding => {
                &self.preferences.embedding
            }
        };
        if let Some(r) = pref {
            // 验证引用的 provider 存在且模型有对应能力
            if self.verify_model_ref(r, capability) {
                return Some(r.clone());
            }
            tracing::warn!(
                provider = %r.provider,
                model = %r.model,
                capability = %capability,
                "preferences 指定的模型不存在或能力不匹配，回退到自动选择"
            );
        }

        // 2. 未显式指定视觉偏好时**跟随默认对话模型**：会话里贴图用的就是它，
        //    知识库导入图片也保持一致（否则会出现「会话用 A、导入用 B」的分裂）。
        //    对话模型没有视觉能力时才退回自动匹配。
        if capability == ModelCapability::Vision && self.preferences.vision.is_none() {
            if let Some(chat) = self.preferences.chat.as_ref() {
                if self.verify_model_ref(chat, ModelCapability::Vision) {
                    return Some(chat.clone());
                }
            }
        }

        // 3. 自动匹配
        self.auto_resolve(capability)
    }

    /// 自动匹配第一个符合条件的模型。
    fn auto_resolve(&self, capability: ModelCapability) -> Option<ModelRef> {
        for provider in &self.providers {
            if !provider.enabled {
                continue;
            }
            for model in &provider.models {
                if model.capabilities.contains(&capability) {
                    return Some(ModelRef {
                        provider: provider.name.clone(),
                        model: model.name.clone(),
                    });
                }
            }
        }
        None
    }

    /// 验证 ModelRef 是否有效。
    fn verify_model_ref(&self, r: &ModelRef, capability: ModelCapability) -> bool {
        for provider in &self.providers {
            if provider.name == r.provider && provider.enabled {
                for model in &provider.models {
                    if model.name == r.model && model.capabilities.contains(&capability) {
                        return true;
                    }
                }
            }
        }
        false
    }
}

// ─── 获取 provider 连接信息 ───

/// 按名称查找 ProviderConfig。
pub fn find_provider<'a>(
    providers: &'a [ProviderConfig],
    name: &str,
) -> Option<&'a ProviderConfig> {
    providers.iter().find(|p| p.name == name && p.enabled)
}

// ─── 默认值 ───

fn default_timeout() -> u64 {
    60
}

fn default_first_token_timeout() -> u64 {
    300
}

fn default_true() -> bool {
    true
}

// ─── 测试 ───

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::test_support;

    #[test]
    fn test_thinking_field_wire_names() {
        assert_eq!(
            ThinkingField::ReasoningContent.wire_name(),
            "reasoning_content"
        );
        assert_eq!(ThinkingField::Ollama.wire_name(), "reasoning");
    }

    #[test]
    fn test_thinking_field_default_is_reasoning_content() {
        assert_eq!(ThinkingField::default(), ThinkingField::ReasoningContent);
    }

    #[test]
    fn test_thinking_field_sniff_ollama() {
        // 官方云端点、本地默认端口、名称含 ollama——三种已知形态均命中
        for (ep, name) in [
            ("https://ollama.com/v1", "my-cloud"),
            ("http://localhost:11434/v1", "local"),
            ("http://127.0.0.1:11434/v1", "local"),
            ("https://proxy.example.com/v1", "ollama"),
            ("https://OLLAMA.com/v1", "x"),
        ] {
            assert_eq!(
                ThinkingField::sniff(ep, name),
                ThinkingField::Ollama,
                "应嗅探为 Ollama: {ep} / {name}"
            );
        }
    }

    #[test]
    fn test_thinking_field_sniff_defaults_to_reasoning_content() {
        // 刻意不猜自建域名：未识别的端点回落 reasoning_content，由用户显式覆盖
        for (ep, name) in [
            ("https://api.deepseek.com/v1", "deepseek"),
            ("https://api.openai.com/v1", "openai"),
            ("https://gateway.corp.example/v1", "my-gateway"),
            ("https://opencode.ai/zen/go/v1", "opencode"),
        ] {
            assert_eq!(
                ThinkingField::sniff(ep, name),
                ThinkingField::ReasoningContent,
                "应回落 reasoning_content: {ep} / {name}"
            );
        }
    }

    #[test]
    fn test_resolve_thinking_field_precedence() {
        let base = make_provider(make_model("m", vec![ModelCapability::Chat]));

        // 1) 显式配置 > 嗅探：ollama 端点被显式改为 reasoning_content
        let explicit = ProviderConfig {
            endpoint: "https://ollama.com/v1".to_string(),
            thinking_field: Some(ThinkingField::ReasoningContent),
            ..base.clone()
        };
        assert_eq!(
            explicit.resolve_thinking_field(),
            ThinkingField::ReasoningContent,
            "显式配置必须覆盖嗅探"
        );

        // 2) 未配置时按端点嗅探
        let sniffed = ProviderConfig {
            endpoint: "https://ollama.com/v1".to_string(),
            thinking_field: None,
            dialect: None,
            ..base.clone()
        };
        assert_eq!(sniffed.resolve_thinking_field(), ThinkingField::Ollama);

        // 3) 未配置且不可识别 → 默认
        let fallback = ProviderConfig {
            endpoint: "https://api.deepseek.com/v1".to_string(),
            thinking_field: None,
            dialect: None,
            ..base
        };
        assert_eq!(
            fallback.resolve_thinking_field(),
            ThinkingField::ReasoningContent
        );
    }

    #[test]
    fn test_dialect_preset_sniff() {
        // 高置信特征命中；自建网关 / 代理刻意不猜（回落 openai_compatible）
        for (ep, name, expect) in [
            ("https://ollama.com/v1", "x", DialectPreset::Ollama),
            ("http://127.0.0.1:11434/v1", "local", DialectPreset::Ollama),
            (
                "https://dashscope.aliyuncs.com/compatible-mode/v1",
                "x",
                DialectPreset::DashScope,
            ),
            (
                "https://relay.example.com/v1",
                "bailian",
                DialectPreset::DashScope,
            ),
            (
                "https://api.deepseek.com/v1",
                "deepseek",
                DialectPreset::DeepSeek,
            ),
            (
                "https://api.openai.com/v1",
                "openai",
                DialectPreset::OpenAiCompatible,
            ),
            (
                "https://gateway.corp.example/v1",
                "my-gateway",
                DialectPreset::OpenAiCompatible,
            ),
        ] {
            assert_eq!(DialectPreset::sniff(ep, name), expect, "{ep} / {name}");
        }
    }

    #[test]
    fn test_dialect_params_table() {
        let dashscope = ProviderDialect::for_preset(DialectPreset::DashScope);
        assert_eq!(dashscope.cache_field, CacheField::DashScopeTop);
        assert_eq!(
            dashscope.embedding_usage,
            EmbeddingUsageShape::TotalOnly,
            "DashScope 嵌入只回 total_tokens（事故方言项）"
        );
        assert_eq!(dashscope.thinking_field, ThinkingField::ReasoningContent);

        let deepseek = ProviderDialect::for_preset(DialectPreset::DeepSeek);
        assert_eq!(deepseek.cache_field, CacheField::DeepSeekTop);
        assert_eq!(
            deepseek.embedding_usage,
            EmbeddingUsageShape::PromptAndTotal
        );

        let ollama = ProviderDialect::for_preset(DialectPreset::Ollama);
        assert_eq!(ollama.thinking_field, ThinkingField::Ollama);

        let default = ProviderDialect::for_preset(DialectPreset::OpenAiCompatible);
        assert_eq!(default.cache_field, CacheField::OpenAiDetails);
        assert_eq!(default.thinking_param, None, "缺省按模型名嗅探");
    }

    #[test]
    fn test_cache_field_wire_paths() {
        assert_eq!(
            CacheField::OpenAiDetails.wire_path().join("."),
            "prompt_tokens_details.cached_tokens"
        );
        assert_eq!(
            CacheField::DeepSeekTop.wire_path().join("."),
            "prompt_cache_hit_tokens"
        );
        assert_eq!(
            CacheField::DashScopeTop.wire_path().join("."),
            "input_cache_hit_tokens"
        );
    }

    #[test]
    fn test_thinking_param_sniff() {
        assert_eq!(
            ThinkingParam::sniff("qwen3-max"),
            ThinkingParam::ThinkingBudget
        );
        assert_eq!(
            ThinkingParam::sniff("Qwen3-Max"),
            ThinkingParam::ThinkingBudget
        );
        assert_eq!(
            ThinkingParam::sniff("deepseek-v4-flash"),
            ThinkingParam::ReasoningEffort
        );
    }

    #[test]
    fn test_resolve_dialect_from_endpoint() {
        let base = make_provider(make_model("m", vec![ModelCapability::Chat]));

        let dashscope = ProviderConfig {
            endpoint: "https://dashscope.aliyuncs.com/compatible-mode/v1".to_string(),
            ..base.clone()
        };
        assert_eq!(
            dashscope.resolve_dialect().embedding_usage,
            EmbeddingUsageShape::TotalOnly
        );
        assert_eq!(
            dashscope.resolve_dialect().cache_field,
            CacheField::DashScopeTop
        );

        // 回归等价：思考字段名的既有解析路径不漂移（显式 > 方言单点）
        let ollama = ProviderConfig {
            endpoint: "https://ollama.com/v1".to_string(),
            thinking_field: None,
            dialect: None,
            ..base.clone()
        };
        assert_eq!(
            ollama.resolve_dialect().thinking_field,
            ThinkingField::Ollama
        );
        assert_eq!(ollama.resolve_thinking_field(), ThinkingField::Ollama);

        let explicit = ProviderConfig {
            endpoint: "https://ollama.com/v1".to_string(),
            thinking_field: Some(ThinkingField::ReasoningContent),
            ..base
        };
        assert_eq!(
            explicit.resolve_thinking_field(),
            ThinkingField::ReasoningContent,
            "显式配置必须优先于方言单点"
        );
    }

    #[test]
    fn test_dialect_and_model_thinking_param_toml_roundtrip() {
        // 配置面：provider 级 `dialect` 预设 + 模型级 `thinking_param` 覆盖
        let p: ProviderConfig = toml::from_str(
            r#"
            name = "my-gateway"
            endpoint = "https://gw.corp.example/v1"
            dialect = "dashscope"

            [[models]]
            name = "qwen3-max"
            capabilities = ["chat"]
            thinking_param = "reasoning_effort"
            "#,
        )
        .unwrap();

        assert_eq!(p.dialect, Some(DialectPreset::DashScope));
        assert_eq!(
            p.models[0].thinking_param,
            Some(ThinkingParam::ReasoningEffort)
        );
        // 显式 preset 生效（该端点本嗅探不到 dashscope）
        assert_eq!(
            p.resolve_dialect().embedding_usage,
            EmbeddingUsageShape::TotalOnly
        );
        assert_eq!(p.resolve_dialect().cache_field, CacheField::DashScopeTop);
    }

    #[test]
    fn test_dialect_defaults_are_not_serialized() {
        // 缺省项不写回配置（避免污染用户文件）
        let json = serde_json::to_string(&base_provider()).unwrap();
        assert!(!json.contains("dialect"), "{json}");

        let entry = make_model("m", vec![ModelCapability::Chat]);
        let json = serde_json::to_string(&entry).unwrap();
        assert!(!json.contains("thinking_param"), "{json}");
    }

    #[test]
    fn test_thinking_field_serde_roundtrip() {
        // 配置里的写法（snake_case 字符串）必须能解析
        let p: ProviderConfig = toml::from_str(
            r#"
            name = "ollama"
            endpoint = "https://ollama.com/v1"
            thinking_field = "reasoning"

            [[models]]
            name = "m"
            capabilities = ["chat"]
            "#,
        )
        .unwrap();
        assert_eq!(p.thinking_field, Some(ThinkingField::Ollama));
        assert_eq!(p.resolve_thinking_field(), ThinkingField::Ollama);

        // 缺省时不序列化（不污染用户配置文件）
        let json = serde_json::to_string(&base_provider()).unwrap();
        assert!(!json.contains("thinking_field"));
    }

    fn base_provider() -> ProviderConfig {
        ProviderConfig {
            name: "x".to_string(),
            endpoint: "https://x.com".to_string(),
            api_key: None,
            models: vec![],
            timeout: 60,
            first_token_timeout: 300,
            enabled: true,
            headers: HashMap::new(),
            thinking_field: None,
            dialect: None,
            ..Default::default()
        }
    }

    fn make_model(name: &str, caps: Vec<ModelCapability>) -> ModelEntry {
        ModelEntry {
            name: name.to_string(),
            capabilities: caps,
            ..Default::default()
        }
    }

    fn make_provider(entry: ModelEntry) -> ProviderConfig {
        ProviderConfig {
            name: "test".to_string(),
            endpoint: "https://api.example.com".to_string(),
            api_key: None,
            models: vec![entry],
            timeout: 60,
            first_token_timeout: 300,
            enabled: true,
            headers: HashMap::new(),
            thinking_field: None,
            dialect: None,
            ..Default::default()
        }
    }

    #[test]
    fn test_provider_validation() {
        let p = ProviderConfig {
            name: "test".to_string(),
            endpoint: "https://api.example.com".to_string(),
            api_key: Some("sk-test".to_string()),
            models: vec![make_model("gpt-4", vec![ModelCapability::Chat])],
            timeout: 60,
            first_token_timeout: 300,
            enabled: true,
            headers: HashMap::new(),
            thinking_field: None,
            dialect: None,
            ..Default::default()
        };
        assert!(p.validate().is_ok());
    }

    #[test]
    fn test_provider_validation_empty_name() {
        let p = ProviderConfig {
            name: "".to_string(),
            endpoint: "https://api.example.com".to_string(),
            api_key: None,
            models: vec![make_model("gpt-4", vec![ModelCapability::Chat])],
            timeout: 60,
            first_token_timeout: 300,
            enabled: true,
            headers: HashMap::new(),
            thinking_field: None,
            dialect: None,
            ..Default::default()
        };
        assert!(p.validate().is_err());
    }

    #[test]
    fn test_provider_validation_no_models() {
        let p = ProviderConfig {
            name: "test".to_string(),
            endpoint: "https://api.example.com".to_string(),
            api_key: None,
            models: vec![],
            timeout: 60,
            first_token_timeout: 300,
            enabled: true,
            headers: HashMap::new(),
            thinking_field: None,
            dialect: None,
            ..Default::default()
        };
        assert!(p.validate().is_err());
    }

    #[test]
    fn test_provider_validation_invalid_url() {
        let p = ProviderConfig {
            name: "test".to_string(),
            endpoint: "ftp://bad.example.com".to_string(),
            api_key: None,
            models: vec![make_model("gpt-4", vec![ModelCapability::Chat])],
            timeout: 60,
            first_token_timeout: 300,
            enabled: true,
            headers: HashMap::new(),
            thinking_field: None,
            dialect: None,
            ..Default::default()
        };
        assert!(p.validate().is_err());
    }

    #[test]
    fn test_resolve_api_key_env_var() {
        // 走跨模块共享的 env 锁（见 config::test_support 的模块文档）：此测试此前
        // **完全没有加锁**，是全量并发下最可疑的干扰源之一。
        test_support::with_env_var("TIANYAN_TEST_KEY2", Some("env-key-value"), || {
            let p = ProviderConfig {
                name: "test".to_string(),
                endpoint: "https://api.example.com".to_string(),
                api_key: Some("${TIANYAN_TEST_KEY2}".to_string()),
                models: vec![],
                timeout: 60,
                first_token_timeout: 300,
                enabled: true,
                headers: HashMap::new(),
                thinking_field: None,
                dialect: None,
                ..Default::default()
            };
            assert_eq!(p.resolve_api_key(), "env-key-value");
        });
    }

    #[test]
    fn test_resolve_api_key_plain() {
        let p = ProviderConfig {
            name: "test".to_string(),
            endpoint: "https://api.example.com".to_string(),
            api_key: Some("sk-plain".to_string()),
            models: vec![],
            timeout: 60,
            first_token_timeout: 300,
            enabled: true,
            headers: HashMap::new(),
            thinking_field: None,
            dialect: None,
            ..Default::default()
        };
        assert_eq!(p.resolve_api_key(), "sk-plain");
    }

    #[test]
    fn test_resolve_with_preferences() {
        let config = ModelsConfig {
            providers: vec![
                ProviderConfig {
                    name: "openai".to_string(),
                    endpoint: "https://api.openai.com/v1".to_string(),
                    api_key: Some("sk-o".to_string()),
                    timeout: 60,
                    first_token_timeout: 300,
                    enabled: true,
                    headers: HashMap::new(),
                    thinking_field: None,
                    dialect: None,
                    models: vec![
                        make_model("gpt-4", vec![ModelCapability::Chat]),
                        make_model(
                            "text-embedding-3-small",
                            vec![ModelCapability::TextEmbedding],
                        ),
                    ],
                    ..Default::default()
                },
                ProviderConfig {
                    name: "deepseek".to_string(),
                    endpoint: "https://api.deepseek.com/v1".to_string(),
                    api_key: Some("sk-d".to_string()),
                    timeout: 60,
                    first_token_timeout: 300,
                    enabled: true,
                    headers: HashMap::new(),
                    thinking_field: None,
                    dialect: None,
                    models: vec![make_model("deepseek-chat", vec![ModelCapability::Chat])],
                    ..Default::default()
                },
            ],
            preferences: ModelPreferences {
                chat: Some(ModelRef {
                    provider: "deepseek".to_string(),
                    model: "deepseek-chat".to_string(),
                }),
                embedding: Some(ModelRef {
                    provider: "openai".to_string(),
                    model: "text-embedding-3-small".to_string(),
                }),
                vision: None,
            },
        };

        let chat = config.resolve(ModelCapability::Chat).unwrap();
        assert_eq!(chat.provider, "deepseek");
        assert_eq!(chat.model, "deepseek-chat");

        let emb = config.resolve(ModelCapability::TextEmbedding).unwrap();
        assert_eq!(emb.provider, "openai");
        assert_eq!(emb.model, "text-embedding-3-small");
    }

    #[test]
    fn test_auto_resolve_fallback() {
        let config = ModelsConfig {
            providers: vec![ProviderConfig {
                name: "openai".to_string(),
                endpoint: "https://api.openai.com/v1".to_string(),
                api_key: Some("sk-o".to_string()),
                timeout: 60,
                first_token_timeout: 300,
                enabled: true,
                headers: HashMap::new(),
                thinking_field: None,
                dialect: None,
                models: vec![
                    make_model(
                        "gpt-4",
                        vec![ModelCapability::Chat, ModelCapability::Vision],
                    ),
                    make_model(
                        "text-embedding-3-small",
                        vec![ModelCapability::TextEmbedding],
                    ),
                ],
                ..Default::default()
            }],
            preferences: ModelPreferences::default(),
        };

        let chat = config.resolve(ModelCapability::Chat).unwrap();
        assert_eq!(chat.model, "gpt-4");

        let vision = config.resolve(ModelCapability::Vision).unwrap();
        assert_eq!(vision.model, "gpt-4");

        let emb = config.resolve(ModelCapability::TextEmbedding).unwrap();
        assert_eq!(emb.model, "text-embedding-3-small");
    }

    #[test]
    fn test_resolve_embedding_preference_covers_both() {
        // embedding preference covers both TextEmbedding and MultimodalEmbedding
        let config = ModelsConfig {
            providers: vec![ProviderConfig {
                name: "o".to_string(),
                endpoint: "https://x.com".to_string(),
                api_key: Some("k".to_string()),
                timeout: 60,
                first_token_timeout: 300,
                enabled: true,
                headers: HashMap::new(),
                thinking_field: None,
                dialect: None,
                models: vec![make_model(
                    "te3",
                    vec![
                        ModelCapability::TextEmbedding,
                        ModelCapability::MultimodalEmbedding,
                    ],
                )],
                ..Default::default()
            }],
            preferences: ModelPreferences {
                embedding: Some(ModelRef {
                    provider: "o".to_string(),
                    model: "te3".to_string(),
                }),
                ..Default::default()
            },
        };

        assert!(config.resolve(ModelCapability::TextEmbedding).is_some());
        assert!(config
            .resolve(ModelCapability::MultimodalEmbedding)
            .is_some());
    }

    #[test]
    fn test_model_capability_serde() {
        let caps = vec![
            ModelCapability::Chat,
            ModelCapability::Vision,
            ModelCapability::TextEmbedding,
        ];
        let json = serde_json::to_string(&caps).unwrap();
        assert_eq!(json, r#"["chat","vision","text-embedding"]"#);

        let parsed: Vec<ModelCapability> = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, caps);
    }

    #[test]
    fn test_toml_deserialization() {
        let toml_str = r#"
[[providers]]
name = "openai"
endpoint = "https://api.openai.com/v1"
api_key = "sk-test"

[[providers.models]]
name = "gpt-4"
capabilities = ["chat", "vision"]

[[providers.models]]
name = "text-embedding-3-small"
capabilities = ["text-embedding"]

[preferences]
chat = { provider = "openai", model = "gpt-4" }
embedding = { provider = "openai", model = "text-embedding-3-small" }
"#;

        let config: ModelsConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(config.providers.len(), 1);
        assert_eq!(config.providers[0].name, "openai");
        assert_eq!(config.providers[0].models.len(), 2);
        assert_eq!(config.providers[0].models[0].name, "gpt-4");
        assert_eq!(
            config.providers[0].models[0].capabilities,
            vec![ModelCapability::Chat, ModelCapability::Vision]
        );
        assert!(config.preferences.chat.is_some());
    }

    #[test]
    fn test_model_entry_old_config_compat() {
        // 无新字段的旧配置（TOML + JSON）必须反序列化成功，新字段为 None
        let toml_str = r#"
name = "gpt-4"
capabilities = ["chat"]
"#;
        let entry: ModelEntry = toml::from_str(toml_str).unwrap();
        assert_eq!(entry.name, "gpt-4");
        assert_eq!(entry.capabilities, vec![ModelCapability::Chat]);
        assert!(entry.context_length.is_none());
        assert!(entry.max_output_tokens.is_none());
        assert!(entry.max_input_tokens.is_none());

        let json = r#"{"name":"gpt-4","capabilities":["chat"]}"#;
        let entry: ModelEntry = serde_json::from_str(json).unwrap();
        assert!(entry.context_length.is_none());
        assert!(entry.max_output_tokens.is_none());
        assert!(entry.max_input_tokens.is_none());
    }

    #[test]
    fn test_model_entry_new_fields_roundtrip() {
        let toml_str = r#"
name = "gpt-4"
capabilities = ["chat"]
context_length = 128000
max_output_tokens = 8192
max_input_tokens = 8000
"#;
        let entry: ModelEntry = toml::from_str(toml_str).unwrap();
        assert_eq!(entry.context_length, Some(128000));
        assert_eq!(entry.max_output_tokens, Some(8192));
        assert_eq!(entry.max_input_tokens, Some(8000));

        let back: ModelEntry = toml::from_str(&toml::to_string(&entry).unwrap()).unwrap();
        assert_eq!(back.context_length, Some(128000));
        assert_eq!(back.max_output_tokens, Some(8192));
        assert_eq!(back.max_input_tokens, Some(8000));
    }

    #[test]
    fn test_provider_validation_zero_spec_fields() {
        // 三字段任一显式 Some(0) → 校验失败，错误信息指明具体字段
        let mut entry = make_model("gpt-4", vec![ModelCapability::Chat]);

        entry.context_length = Some(0);
        let err = make_provider(entry.clone()).validate().unwrap_err();
        assert!(err.contains("context_length"), "err: {err}");

        entry.context_length = None;
        entry.max_output_tokens = Some(0);
        let err = make_provider(entry.clone()).validate().unwrap_err();
        assert!(err.contains("max_output_tokens"), "err: {err}");

        entry.max_output_tokens = None;
        entry.max_input_tokens = Some(0);
        let err = make_provider(entry).validate().unwrap_err();
        assert!(err.contains("max_input_tokens"), "err: {err}");
    }

    #[test]
    fn test_header_source_serde() {
        // 配置写法（snake_case）必须能解析；未知来源拒绝
        let s: HeaderSource = serde_json::from_str("\"session_id\"").unwrap();
        assert_eq!(s, HeaderSource::SessionId);
        assert!(serde_json::from_str::<HeaderSource>("\"unknown\"").is_err());
        assert_eq!(
            serde_json::to_string(&HeaderSource::SessionId).unwrap(),
            "\"session_id\""
        );

        // toml 形态（绑定表单项）
        let b: HeaderBinding =
            toml::from_str("name = \"x-opencode-session\"\nsource = \"session_id\"").unwrap();
        assert_eq!(b.name, "x-opencode-session");
        assert_eq!(b.source, HeaderSource::SessionId);
    }

    #[test]
    fn test_header_source_resolve() {
        assert_eq!(
            HeaderSource::SessionId.resolve(Some("session-abc")),
            Some("session-abc".to_string())
        );
        // 非会话请求（无 session_id）→ None → 调用方跳过该头
        assert_eq!(HeaderSource::SessionId.resolve(None), None);
    }

    #[test]
    fn test_resolve_dynamic_headers_precedence() {
        // 1) 未配置 → 取预置（opencode 携带会话头绑定）
        let mut p = make_provider(make_model("m", vec![ModelCapability::Chat]));
        p.name = "opencode".to_string();
        let bindings = p.resolve_dynamic_headers();
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].name, "x-opencode-session");
        assert_eq!(bindings[0].source, HeaderSource::SessionId);

        // 2) 显式空 → 清空（退出预置行为）
        p.dynamic_headers = Some(vec![]);
        assert!(p.resolve_dynamic_headers().is_empty());

        // 3) 显式列表 → 整体替换（不逐条合并）
        p.dynamic_headers = Some(vec![HeaderBinding {
            name: "x-custom-session".to_string(),
            source: HeaderSource::SessionId,
        }]);
        let bindings = p.resolve_dynamic_headers();
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].name, "x-custom-session");

        // 4) 未命中预置 + 未配置 → 空
        let mut q = make_provider(make_model("m", vec![ModelCapability::Chat]));
        q.name = "unknown-provider".to_string();
        assert!(q.resolve_dynamic_headers().is_empty());
    }

    #[test]
    fn test_matched_preset_explicit_field_wins() {
        let mut p = make_provider(make_model("m", vec![ModelCapability::Chat]));
        p.name = "my-gateway".to_string();
        assert!(p.matched_preset().is_none());

        // 显式 preset 字段引用（与 name 无关）
        p.preset = Some("opencode-go".to_string());
        assert_eq!(p.matched_preset().unwrap().id, "opencode-go");

        // name 匹配大小写不敏感（`opencode` 为 OpenCode Go 的简称别名）
        p.preset = None;
        p.name = "OpenCode".to_string();
        assert_eq!(p.matched_preset().unwrap().id, "opencode-go");
    }

    #[test]
    fn test_resolve_user_agent_precedence() {
        let default_ua = format!("tianyan/{}", crate::VERSION);

        // 默认：tianyan/{VERSION}
        let p = make_provider(make_model("m", vec![ModelCapability::Chat]));
        assert_eq!(p.resolve_user_agent(), default_ua);

        // 预置命中但预置未配 UA（opencode）→ 仍回落全局默认
        let mut preset_hit = make_provider(make_model("m", vec![ModelCapability::Chat]));
        preset_hit.name = "opencode".to_string();
        assert_eq!(preset_hit.resolve_user_agent(), default_ua);

        // headers 手工项优先于全局默认
        let mut manual = make_provider(make_model("m", vec![ModelCapability::Chat]));
        manual.name = "opencode".to_string();
        manual
            .headers
            .insert("user-agent".to_string(), "my-manual/1.0".to_string());
        assert_eq!(manual.resolve_user_agent(), "my-manual/1.0");

        // user_agent 字段优先于 headers 手工项
        manual.user_agent = Some("my-field/2.0".to_string());
        assert_eq!(manual.resolve_user_agent(), "my-field/2.0");
    }

    #[test]
    fn test_resolve_endpoint_preset_fallback() {
        // 未配置 → 命中预置（opencode 简称别名 → Go 端点）
        let mut p = make_provider(make_model("m", vec![ModelCapability::Chat]));
        p.name = "opencode".to_string();
        p.endpoint = String::new();
        assert_eq!(
            p.resolve_endpoint().unwrap(),
            "https://opencode.ai/zen/go/v1"
        );

        // 显式 endpoint 覆盖预置
        p.endpoint = "https://my-relay.example.com/v1".to_string();
        assert_eq!(
            p.resolve_endpoint().unwrap(),
            "https://my-relay.example.com/v1"
        );

        // 未命中预置且未配置 → None
        let mut q = make_provider(make_model("m", vec![ModelCapability::Chat]));
        q.name = "unknown-provider".to_string();
        q.endpoint = String::new();
        assert!(q.resolve_endpoint().is_none());

        // get_endpoint：命中预置时留空可解析（opencode-go 直名）；未命中时报错
        assert!(q.get_endpoint().is_err());
        let mut r = make_provider(make_model("m", vec![ModelCapability::Chat]));
        r.name = "opencode-go".to_string();
        r.endpoint = String::new();
        assert_eq!(r.get_endpoint().unwrap(), "https://opencode.ai/zen/go/v1");
    }

    #[test]
    fn test_validate_allows_empty_endpoint_with_preset() {
        // ADR-046：命中预置时 endpoint 可留空（validate 通过）
        let mut p = make_provider(make_model("m", vec![ModelCapability::Chat]));
        p.name = "opencode".to_string();
        p.endpoint = String::new();
        assert!(p.validate().is_ok());

        // 未命中预置 + 空 endpoint → 校验失败
        let mut q = make_provider(make_model("m", vec![ModelCapability::Chat]));
        q.name = "unknown-provider".to_string();
        q.endpoint = String::new();
        assert!(q.validate().is_err());
    }

    #[test]
    fn test_validate_dynamic_headers_rejects_invalid_name() {
        let mut p = make_provider(make_model("m", vec![ModelCapability::Chat]));
        p.name = "unknown-provider".to_string();
        p.dynamic_headers = Some(vec![HeaderBinding {
            name: "bad header!".to_string(),
            source: HeaderSource::SessionId,
        }]);
        let err = p.validate().unwrap_err();
        assert!(err.contains("非法"), "err: {err}");
    }

    #[test]
    fn test_validate_dynamic_headers_rejects_duplicate() {
        // 动态内部重名（大小写不敏感）
        let mut p = make_provider(make_model("m", vec![ModelCapability::Chat]));
        p.name = "unknown-provider".to_string();
        p.dynamic_headers = Some(vec![
            HeaderBinding {
                name: "x-a".to_string(),
                source: HeaderSource::SessionId,
            },
            HeaderBinding {
                name: "X-A".to_string(),
                source: HeaderSource::SessionId,
            },
        ]);
        assert!(p.validate().is_err());

        // 与静态 headers 重名
        let mut q = make_provider(make_model("m", vec![ModelCapability::Chat]));
        q.name = "unknown-provider".to_string();
        q.headers
            .insert("x-opencode-session".to_string(), "static".to_string());
        q.dynamic_headers = Some(vec![HeaderBinding {
            name: "x-opencode-session".to_string(),
            source: HeaderSource::SessionId,
        }]);
        assert!(q.validate().is_err());

        // 预置绑定与静态冲突（opencode 预置 + 手写同名静态头）
        let mut r = make_provider(make_model("m", vec![ModelCapability::Chat]));
        r.name = "opencode".to_string();
        r.headers
            .insert("X-Opencode-Session".to_string(), "x".to_string());
        assert!(r.validate().is_err());
    }

    #[test]
    fn test_validate_dynamic_headers_ok_with_preset() {
        // opencode 预置绑定（x-opencode-session）不与任何静态冲突 → 通过
        let mut p = make_provider(make_model("m", vec![ModelCapability::Chat]));
        p.name = "opencode".to_string();
        assert!(p.validate().is_ok());
    }

    #[test]
    fn test_provider_new_fields_roundtrip() {
        let toml_str = r#"
name = "my-gateway"
endpoint = "https://gw.example.com/v1"
user_agent = "my-agent/1.0"
preset = "opencode-go"

[[models]]
name = "m"
capabilities = ["chat"]

[[dynamic_headers]]
name = "x-opencode-session"
source = "session_id"
"#;
        let p: ProviderConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(p.user_agent.as_deref(), Some("my-agent/1.0"));
        assert_eq!(p.preset.as_deref(), Some("opencode-go"));
        let bindings = p.resolve_dynamic_headers();
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].name, "x-opencode-session");

        // 序列化往返（单形态）
        let back: ProviderConfig = toml::from_str(&toml::to_string(&p).unwrap()).unwrap();
        assert_eq!(back.user_agent.as_deref(), Some("my-agent/1.0"));
        assert_eq!(back.resolve_dynamic_headers()[0].name, "x-opencode-session");
    }

    #[test]
    fn test_provider_old_config_compat_without_new_fields() {
        // 旧配置（无新字段）→ None，行为不变
        let toml_str = r#"
name = "legacy"
endpoint = "https://legacy.example.com/v1"

[[models]]
name = "m"
capabilities = ["chat"]
"#;
        let p: ProviderConfig = toml::from_str(toml_str).unwrap();
        assert!(p.user_agent.is_none());
        assert!(p.dynamic_headers.is_none());
        assert!(p.preset.is_none());
        // 未命中预置 → 空绑定、默认 UA
        assert!(p.resolve_dynamic_headers().is_empty());
        assert_eq!(
            p.resolve_user_agent(),
            format!("tianyan/{}", crate::VERSION)
        );
        // 缺省项不序列化（不污染配置文件）
        let json = serde_json::to_string(&p).unwrap();
        assert!(!json.contains("user_agent"));
        assert!(!json.contains("dynamic_headers"));
        assert!(!json.contains("preset"));
    }

    #[test]
    fn test_vision_follows_chat_when_unset() {
        // 未显式指定 vision 偏好时，视觉模型**跟随默认对话模型**（会话贴图与知识库
        // 导入用同一个），而不是 auto_resolve 命中的第一个视觉模型。
        let mk = |chat: Option<&str>, vision: Option<&str>| ModelsConfig {
            providers: vec![ProviderConfig {
                name: "p".to_string(),
                endpoint: "https://x.com".to_string(),
                models: vec![
                    make_model("vision-only", vec![ModelCapability::Vision]),
                    make_model(
                        "chat-with-vision",
                        vec![ModelCapability::Chat, ModelCapability::Vision],
                    ),
                    make_model("chat-only", vec![ModelCapability::Chat]),
                ],
                ..Default::default()
            }],
            preferences: ModelPreferences {
                chat: chat.map(|m| ModelRef {
                    provider: "p".to_string(),
                    model: m.to_string(),
                }),
                vision: vision.map(|m| ModelRef {
                    provider: "p".to_string(),
                    model: m.to_string(),
                }),
                ..Default::default()
            },
        };

        // 1) 默认对话模型有视觉能力 → 跟随它
        let following = mk(Some("chat-with-vision"), None);
        assert_eq!(
            following.resolve(ModelCapability::Vision).unwrap().model,
            "chat-with-vision",
            "未指定 vision 时应跟随默认对话模型"
        );

        // 2) 默认对话模型没有视觉能力 → 退回自动匹配（有 vision 的模型）
        let fallback = mk(Some("chat-only"), None);
        assert_eq!(
            fallback.resolve(ModelCapability::Vision).unwrap().model,
            "vision-only",
            "对话模型无视觉能力时退回自动匹配"
        );

        // 3) 显式指定 vision → 以显式为准（旧配置不回退）
        let explicit = mk(Some("chat-with-vision"), Some("vision-only"));
        assert_eq!(
            explicit.resolve(ModelCapability::Vision).unwrap().model,
            "vision-only",
            "显式 preferences.vision 优先"
        );
    }
}
