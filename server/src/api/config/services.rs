// 标准库
use std::collections::HashMap;
use std::sync::Arc;

use tracing::{info, warn};

use tianyan::config::api_types::ModelCatalogInfo;
use tianyan::config::{McpServerEntry, ModelsConfig, TianyanConfig};
use tianyan::model::spec::ModelSpec;

use crate::api::config::types::{ConfigResponse, ModelsResponse, UpdateConfigResponse};
use crate::api::shared::error::ApiError;
use crate::state::{resolve_model_spec, AppState};

/// 解析配置中全部模型的完整规格（key = "{provider}/{model}"），供响应展示。
///
/// 与 [`crate::state::resolve_chat_model_spec`] 共用"单模型解析"逻辑
/// （[`resolve_model_spec`]：显式 > 内置表 > 默认），不重复实现。
fn resolve_all_model_specs(models: &ModelsConfig) -> HashMap<String, ModelSpec> {
    models
        .providers
        .iter()
        .flat_map(|p| {
            p.models.iter().map(|m| {
                (
                    format!("{}/{}", p.name, m.name),
                    resolve_model_spec(&p.name, m),
                )
            })
        })
        .collect()
}

/// 解析配置中全部模型的内置目录命中（advisory：显示名 + 默认档位；
/// key = "{provider}/{model}"，未命中目录的模型不出现）。
fn resolve_all_model_catalogs(models: &ModelsConfig) -> HashMap<String, ModelCatalogInfo> {
    models
        .providers
        .iter()
        .flat_map(|p| {
            p.models.iter().filter_map(|m| {
                tianyan::model::spec::builtin_catalog(&p.name, &m.name).map(|c| {
                    (
                        format!("{}/{}", p.name, m.name),
                        ModelCatalogInfo {
                            display_name: c.display_name.map(str::to_string),
                            reasoning_efforts: c
                                .reasoning_efforts
                                .map(|efforts| efforts.iter().map(|s| s.to_string()).collect()),
                        },
                    )
                })
            })
        })
        .collect()
}

/// 解析配置中全部 provider 的生效端点（ADR-046：显式 > 预置），供响应展示；
/// 无法解析（未配置且未命中预置）的 provider 不出现。
fn resolve_all_endpoints(models: &ModelsConfig) -> HashMap<String, String> {
    models
        .providers
        .iter()
        .filter_map(|p| {
            p.resolve_endpoint()
                .map(|endpoint| (p.name.clone(), endpoint))
        })
        .collect()
}

/// 解析配置中全部 provider 的预置命中信息（ADR-046，advisory：只读展示
/// "内置预置生效"）；未命中的 provider 不出现。动态头以实际生效集合为准
/// （显式覆盖后的结果）。
fn resolve_all_preset_hits(
    models: &ModelsConfig,
) -> HashMap<String, crate::api::config::types::ProviderPresetHit> {
    models
        .providers
        .iter()
        .filter_map(|p| {
            p.matched_preset().map(|preset| {
                (
                    p.name.clone(),
                    crate::api::config::types::ProviderPresetHit {
                        preset_id: preset.id.to_string(),
                        display_name: preset.display_name.to_string(),
                        dynamic_headers: p
                            .resolve_dynamic_headers()
                            .iter()
                            .map(|binding| binding.name.clone())
                            .collect(),
                        endpoint_from_preset: p.endpoint.trim().is_empty(),
                    },
                )
            })
        })
        .collect()
}

/// 配置服务，管理应用配置的读取、保存与热重载
pub struct ConfigService {
    state: Arc<AppState>,
}

impl ConfigService {
    /// 创建新的配置服务
    pub fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }

    /// 获取当前配置
    pub async fn get_config(&self) -> Result<ConfigResponse, ApiError> {
        let config = self.state.config().read().await.clone();
        Ok(ConfigResponse {
            model_specs: Some(resolve_all_model_specs(&config.models)),
            model_catalog: Some(resolve_all_model_catalogs(&config.models)),
            resolved_endpoints: Some(resolve_all_endpoints(&config.models)),
            provider_presets: Some(resolve_all_preset_hits(&config.models)),
            config,
        })
    }

    /// 更新配置 — 验证、保存到文件、热重载 Agent
    pub async fn update_config(
        &self,
        mut config: TianyanConfig,
    ) -> Result<UpdateConfigResponse, ApiError> {
        // 数据目录**只允许经搬迁通道修改**（ADR-023：复制 → 校验 → 改配置 → 删源）。
        //
        // 直接写配置里的 `storage.data_dir`，下一次启动就在一个空目录里跑：旧库还在
        // 原处，服务却看不到它 —— 用户视角就是「数据全没了」。所以以运行时值为准、
        // 丢弃请求里的这一项。
        //
        // **为什么不是返回 400**：客户端是整份 PUT（先 GET → 改脏字段 → PUT），
        // 报错会让「保存任意字段」都失败。这里静默纠正 + warn，让绕过界面的调用方
        // 在日志里看得见。
        let current_dir = self.state.config().read().await.storage.data_dir.clone();
        if config.storage.data_dir != current_dir {
            warn!(
                requested = %config.storage.data_dir.display(),
                kept = %current_dir.display(),
                "拒绝经配置接口修改 storage.data_dir（数据目录请走搬迁功能）"
            );
            config.storage.data_dir = current_dir;
        }

        // 校验 + 持久化 + 热重载（统一序列 persist_and_reload）
        self.persist_and_reload(config).await?;

        info!("配置已更新并重载");
        Ok(UpdateConfigResponse {
            success: true,
            message: "配置已更新".to_string(),
        })
    }

    /// 获取模型服务列表
    pub async fn get_models(&self) -> Result<ModelsResponse, ApiError> {
        use tianyan::config::api_types::{ModelInfo, PreferencesInfo, ProviderInfo};

        let config = self.state.config().read().await.clone();

        let providers = config
            .models
            .providers
            .iter()
            .map(|p| ProviderInfo {
                name: p.name.clone(),
                endpoint: p.endpoint.clone(),
                enabled: p.enabled,
                model_count: p.models.len(),
            })
            .collect();

        let models = config
            .models
            .providers
            .iter()
            .flat_map(|p| {
                p.models.iter().map(|m| {
                    // 每个模型自己的思考档位：只来自模型配置（显示 = 配置，无内置注入）
                    // 内置目录命中（advisory：显示名 + 默认档位，仅展示）
                    let catalog =
                        tianyan::model::spec::builtin_catalog(&p.name, &m.name).map(|c| {
                            ModelCatalogInfo {
                                display_name: c.display_name.map(str::to_string),
                                reasoning_efforts: c
                                    .reasoning_efforts
                                    .map(|efforts| efforts.iter().map(|s| s.to_string()).collect()),
                            }
                        });
                    ModelInfo {
                        name: m.name.clone(),
                        provider: p.name.clone(),
                        capabilities: m.capabilities.clone(),
                        reasoning_efforts: m.reasoning_efforts.clone(),
                        // 显式配置的 wire 形态（None = 按模型名嗅探）：
                        // 配置页「下发形态」选择器据此预填，不引入任何新配置字段。
                        thinking_param: m.thinking_param.map(|p| p.wire_name().to_string()),
                        context_length: m.context_length,
                        max_output_tokens: m.max_output_tokens,
                        catalog,
                    }
                })
            })
            .collect();

        let preferences = PreferencesInfo {
            chat: config.models.preferences.chat.clone(),
            embedding: config.models.preferences.embedding.clone(),
            vision: config.models.preferences.vision.clone(),
        };

        Ok(ModelsResponse {
            providers,
            models,
            preferences,
        })
    }

    /// 切换默认聊天模型。
    ///
    /// `provider` 指定时精确匹配该提供商下的模型（同名模型跨提供商消歧）；
    /// 缺省保持历史语义：第一个拥有该模型的已启用提供商。
    pub async fn switch_model(
        &self,
        model: &str,
        provider: Option<&str>,
    ) -> Result<UpdateConfigResponse, ApiError> {
        let mut config = self.state.config().read().await.clone();

        let model_ref = match provider.map(str::trim).filter(|p| !p.is_empty()) {
            // 指定提供商：精确匹配（提供商须已启用且包含该模型）
            Some(provider_name) => {
                let p = config
                    .models
                    .providers
                    .iter()
                    .find(|p| {
                        p.name == provider_name
                            && p.enabled
                            && p.models.iter().any(|m| m.name == model)
                    })
                    .ok_or_else(|| {
                        ApiError::BadRequest(format!(
                            "提供商 '{}' 中未找到模型 '{}'（或提供商未启用）",
                            provider_name, model
                        ))
                    })?;
                tianyan::config::ModelRef {
                    provider: p.name.clone(),
                    model: model.to_string(),
                }
            }
            // 未指定提供商：第一个拥有此模型的已启用提供商
            None => config
                .models
                .providers
                .iter()
                .filter(|p| p.enabled)
                .find_map(|p| {
                    p.models
                        .iter()
                        .find(|m| m.name == model)
                        .map(|_m| tianyan::config::ModelRef {
                            provider: p.name.clone(),
                            model: model.to_string(),
                        })
                })
                .ok_or_else(|| {
                    ApiError::BadRequest(format!("模型 '{}' 未在任何已启用的提供商中注册", model))
                })?,
        };

        config.models.preferences.chat = Some(model_ref);

        // 校验 + 持久化 + 热重载（统一序列 persist_and_reload）
        self.persist_and_reload(config).await?;

        info!(model = model, "默认聊天模型已切换");
        Ok(UpdateConfigResponse {
            success: true,
            message: format!("已切换到模型：{}", model),
        })
    }
    async fn persist_config(&self, config: &TianyanConfig) -> Result<(), ApiError> {
        // 路径解析与写盘（段保全）都在服务层 crate 里（ADR-049 期 3-T4）：
        // `~/.tianyan/tianyan.toml`，`TIANYAN_CONFIG` 覆盖优先（ADR-023）。
        let path = tianyan_service_config::find_config_file()
            .or_else(tianyan_service_config::default_config_path)
            .ok_or_else(|| ApiError::Internal("无法确定配置文件路径".to_string()))?;

        // ? 传播：保存失败（IO/序列化）映射为内部错误（无语义前缀，From 默认 Internal）
        tianyan_service_config::save_to_file(config, &path)?;

        info!(path = %path.display(), "配置已保存到: {}", path.display());
        Ok(())
    }

    /// 校验、持久化并热重载配置。
    async fn persist_and_reload(&self, config: TianyanConfig) -> Result<(), ApiError> {
        tianyan_service_config::validate(&config).map_err(ApiError::Config)?;
        // 命令执行底层（ADR-037）：先解析验证（失败 → 拒绝保存，错误分类保真
        // 含修复指引）。切换的提示词后果（一次前缀重建 + 一次主动压缩）由工具表
        // 指纹机制自动吸收——见 [executor] 注释。
        let shell_spec =
            tianyan::executor::shell::resolve(&config.executor).map_err(ApiError::from)?;
        self.persist_config(&config).await?;
        // **安装必须在热重载之前**：Agent 重建时 `register_builtin_tools` 会读
        // `shell::current_hint()` 生成 `execute_command` 描述——若先重建后安装，
        // 新 Agent 拿到的是**上一个** shell 的平台事实（实测：改 auto→powershell
        // 后 `/config/executor` 已是 5.1，而 `/tools` 里的描述仍是 7+，要等下一次
        // 重建才纠正）。这里也不能放到 `persist_config` 之前：写盘失败时不该
        // 已经换掉全局执行底层。
        tianyan::executor::shell::install(shell_spec);
        self.state
            .update_config(config)
            .await
            // ? 传播：From<TianyanError> 语义谓词映射（热重载失败非 500 专属，
            // not_found/invalid_input 等保持原分类，ADR-014）
            ?;
        Ok(())
    }

    // ─── MCP 服务器管理 ───

    /// 列出所有 MCP 服务器。
    pub async fn list_mcp_servers(&self) -> Vec<McpServerEntry> {
        self.state.config().read().await.clone().mcp.servers
    }

    /// 添加 MCP 服务器（校验 + 持久化 + 热重载）。
    pub async fn add_mcp_server(&self, server: McpServerEntry) -> Result<(), ApiError> {
        server
            .validate()
            .map_err(|e| ApiError::BadRequest(e.to_string()))?;

        let mut config = self.state.config().read().await.clone();
        if config.mcp.servers.iter().any(|s| s.name == server.name) {
            return Err(ApiError::BadRequest(format!(
                "MCP 服务器 '{}' 已存在",
                server.name
            )));
        }
        config.mcp.servers.push(server);
        self.persist_and_reload(config).await
    }

    /// 移除 MCP 服务器。
    pub async fn remove_mcp_server(&self, name: &str) -> Result<(), ApiError> {
        let mut config = self.state.config().read().await.clone();
        let before = config.mcp.servers.len();
        config.mcp.servers.retain(|s| s.name != name);
        if config.mcp.servers.len() == before {
            return Err(ApiError::NotFound(format!("MCP 服务器 '{}' 未找到", name)));
        }
        self.persist_and_reload(config).await
    }

    /// 启用/禁用 MCP 服务器。
    pub async fn toggle_mcp_server(&self, name: &str, enabled: bool) -> Result<(), ApiError> {
        let mut config = self.state.config().read().await.clone();
        let server = config
            .mcp
            .servers
            .iter_mut()
            .find(|s| s.name == name)
            .ok_or_else(|| ApiError::NotFound(format!("MCP 服务器 '{}' 未找到", name)))?;
        server.enabled = enabled;
        self.persist_and_reload(config).await
    }

    /// 测试 MCP 服务器连接：启动子进程、完成 MCP 握手、统计工具数量。
    pub async fn test_mcp_server(
        &self,
        name: &str,
    ) -> Result<crate::api::config::mcp_handlers::McpTestResponse, ApiError> {
        let config = self.state.config().read().await.clone();
        let entry = config
            .mcp
            .servers
            .iter()
            .find(|s| s.name == name)
            .ok_or_else(|| ApiError::NotFound(format!("MCP 服务器 '{}' 未找到", name)))?;

        // G7：传输分发唯一实现（mcp crate）——http 走 streamable HTTP，
        // 缺省/stdio 走子进程；url 缺失等错误经 McpError 返回
        let test_result = tianyan_mcp::McpClient::connect_from_config(entry).await;

        match test_result {
            Ok(client) => {
                let tools = client
                    .list_tools()
                    .await
                    .map_err(|e| ApiError::Internal(format!("获取工具列表失败: {}", e)))?
                    .len();
                let _ = client.disconnect().await;
                info!(server = %name, tools, "MCP 服务器连接测试成功");
                Ok(crate::api::config::mcp_handlers::McpTestResponse {
                    success: true,
                    tools,
                    error: None,
                })
            }
            Err(e) => {
                warn!(server = %name, error = %e, "MCP 服务器连接测试失败");
                Ok(crate::api::config::mcp_handlers::McpTestResponse {
                    success: false,
                    tools: 0,
                    error: Some(e.to_string()),
                })
            }
        }
    }

    // ─── Provider 模型注册 ───

    /// 将模型注册进模型配置（按名称查找或创建 provider）。
    pub async fn add_provider_model(
        &self,
        provider_name: &str,
        endpoint: &str,
        model_name: &str,
        capabilities: &[String],
        spec: tianyan::model::spec::SpecOverrides,
    ) -> Result<(), ApiError> {
        let mut config = self.state.config().read().await.clone();

        // 查找或创建指定名称的 provider
        let provider = match config
            .models
            .providers
            .iter_mut()
            .find(|p| p.name.eq_ignore_ascii_case(provider_name))
        {
            Some(p) => p,
            None => {
                config
                    .models
                    .providers
                    .push(tianyan::config::ProviderConfig {
                        name: provider_name.to_string(),
                        endpoint: endpoint.to_string(),
                        api_key: None,
                        models: vec![],
                        timeout: 60,
                        first_token_timeout: 300,
                        enabled: true,
                        headers: Default::default(),
                        thinking_field: None,
                        dialect: None,
                        ..Default::default()
                    });
                config
                    .models
                    .providers
                    .last_mut()
                    .ok_or_else(|| ApiError::Internal("创建 Provider 提供商失败".to_string()))?
            }
        };

        // 同步最新端点
        provider.endpoint = endpoint.to_string();

        if provider.models.iter().any(|m| m.name == model_name) {
            return Err(ApiError::BadRequest(format!(
                "模型 '{}' 已存在于 {} 提供商中",
                model_name, provider_name
            )));
        }

        // 映射能力标签，未知标签忽略；空则默认 chat
        provider
            .models
            .push(build_model_entry(model_name, capabilities, spec));

        self.persist_and_reload(config).await
    }
}

/// 由添加请求构造模型条目（能力标签映射 + 可选规格覆盖）。
///
/// 能力标签映射规则：未知标签忽略；全部无法识别时默认 `chat`——模型至少要有一个
/// 标签，否则 `ProviderConfig::validate` 会拒绝整份配置保存。
///
/// 规格三项由 [`tianyan::model::spec::SpecOverrides`] 原样落到条目上：`None` 保持
/// 「不配置」，交给「显式 > 内置规格表 > 默认」的回退链路解析。
fn build_model_entry(
    model_name: &str,
    capabilities: &[String],
    spec: tianyan::model::spec::SpecOverrides,
) -> tianyan::config::ModelEntry {
    use tianyan::config::ModelCapability;

    let mut mapped: Vec<ModelCapability> = capabilities
        .iter()
        .filter_map(|c| match c.as_str() {
            "chat" => Some(ModelCapability::Chat),
            "vision" => Some(ModelCapability::Vision),
            "text-embedding" => Some(ModelCapability::TextEmbedding),
            "multimodal-embedding" => Some(ModelCapability::MultimodalEmbedding),
            _ => None,
        })
        .collect();
    if mapped.is_empty() {
        mapped.push(ModelCapability::Chat);
    }
    tianyan::config::ModelEntry {
        name: model_name.to_string(),
        capabilities: mapped,
        context_length: spec.context_length,
        max_output_tokens: spec.max_output_tokens,
        max_input_tokens: spec.max_input_tokens,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tianyan::config::{ModelCapability, ModelEntry, ModelsConfig, ProviderConfig};
    use tianyan::model::spec::ModelSpec;

    fn provider_with(name: &str, models: Vec<ModelEntry>) -> ProviderConfig {
        ProviderConfig {
            name: name.to_string(),
            endpoint: "https://example.com/v1".to_string(),
            api_key: None,
            models,
            timeout: 60,
            first_token_timeout: 300,
            enabled: true,
            headers: Default::default(),
            thinking_field: None,
            dialect: None,
            ..Default::default()
        }
    }

    fn chat_entry(name: &str) -> ModelEntry {
        ModelEntry {
            name: name.to_string(),
            capabilities: vec![ModelCapability::Chat],
            ..Default::default()
        }
    }

    #[test]
    fn test_build_model_entry_writes_optional_spec() {
        // 带规格：三项原样落到条目上（`add-model` 请求里的平铺字段）
        let spec = tianyan::model::spec::SpecOverrides {
            context_length: Some(200_000),
            max_output_tokens: Some(16_000),
            max_input_tokens: Some(184_000),
        };
        let entry = build_model_entry("gpt-4o", &["chat".to_string()], spec);
        assert_eq!(entry.name, "gpt-4o");
        assert_eq!(entry.capabilities, vec![ModelCapability::Chat]);
        assert_eq!(entry.context_length, Some(200_000));
        assert_eq!(entry.max_output_tokens, Some(16_000));
        assert_eq!(entry.max_input_tokens, Some(184_000));
    }

    #[test]
    fn test_build_model_entry_without_spec_stays_none() {
        // 不带规格：三项保持 None（= 交给内置规格表/默认值回退链路）
        let entry = build_model_entry(
            "custom-chat",
            &["chat".to_string()],
            tianyan::model::spec::SpecOverrides::default(),
        );
        assert!(entry.context_length.is_none());
        assert!(entry.max_output_tokens.is_none());
        assert!(entry.max_input_tokens.is_none());
    }

    #[test]
    fn test_build_model_entry_maps_capabilities() {
        // 已知标签逐个映射，未知标签忽略
        let caps: Vec<String> = ["vision", "text-embedding", "multimodal-embedding", "bogus"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let entry = build_model_entry("m", &caps, tianyan::model::spec::SpecOverrides::default());
        assert_eq!(
            entry.capabilities,
            vec![
                ModelCapability::Vision,
                ModelCapability::TextEmbedding,
                ModelCapability::MultimodalEmbedding
            ]
        );

        // 全部无法识别 → 默认 chat（否则 ProviderConfig::validate 会拒绝保存）
        let entry = build_model_entry(
            "m",
            &["bogus".to_string()],
            tianyan::model::spec::SpecOverrides::default(),
        );
        assert_eq!(entry.capabilities, vec![ModelCapability::Chat]);
    }

    #[test]
    fn test_resolve_all_model_catalogs_maps_only_matches() {
        let models = ModelsConfig {
            providers: vec![
                provider_with("deepseek", vec![chat_entry("deepseek-v4-flash")]),
                provider_with("openai", vec![chat_entry("custom-chat")]),
            ],
            ..Default::default()
        };
        let catalogs = resolve_all_model_catalogs(&models);
        // deepseek-v4-flash 命中目录（显示名 + 默认档位）；custom-chat 未命中不出现
        assert_eq!(catalogs.len(), 1);
        let hit = &catalogs["deepseek/deepseek-v4-flash"];
        assert_eq!(hit.display_name.as_deref(), Some("DeepSeek V4 Flash"));
        assert_eq!(
            hit.reasoning_efforts.as_deref(),
            Some(
                &[
                    String::from("low"),
                    String::from("high"),
                    String::from("max")
                ][..]
            )
        );
    }

    #[test]
    fn test_resolve_all_model_specs_maps_every_model() {
        let explicit_entry = ModelEntry {
            context_length: Some(64_000),
            max_output_tokens: Some(4_000),
            max_input_tokens: Some(60_000),
            ..chat_entry("custom-chat")
        };
        let models = ModelsConfig {
            providers: vec![
                provider_with("deepseek", vec![chat_entry("deepseek-v4-flash")]),
                provider_with("openai", vec![explicit_entry]),
                provider_with("ollama", vec![chat_entry("my-local-model")]),
            ],
            ..Default::default()
        };
        let specs = resolve_all_model_specs(&models);
        assert_eq!(specs.len(), 3);
        // 内置表命中（无显式字段）
        assert_eq!(
            specs["deepseek/deepseek-v4-flash"].context_length,
            1_000_000
        );
        assert_eq!(
            specs["deepseek/deepseek-v4-flash"].max_output_tokens,
            32_000
        );
        // 显式字段优先
        assert_eq!(specs["openai/custom-chat"].context_length, 64_000);
        assert_eq!(specs["openai/custom-chat"].max_output_tokens, 4_000);
        assert_eq!(specs["openai/custom-chat"].max_input_tokens, 60_000);
        // 未知模型 → 全局默认 32_768/8_192
        assert_eq!(specs["ollama/my-local-model"], ModelSpec::default());
    }
}
