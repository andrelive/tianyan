//! Web 工具执行器：web_search / web_fetch。
//!
//! 业界定位（对标 Claude Code WebSearch/WebFetch、Codex web_search、
//! fetch-mcp）：
//! - `web_search` 返回结构化结果（标题/URL/摘要），不进全文——省 token；
//!   搜索后端默认走 360（so.com，国内可达），可切换 DuckDuckGo HTML / SearXNG
//!   自托管端点 / DeepSeek 官方搜索（`/v1/tools/search`，需 API Key）。
//! - `web_fetch` 抓取单 URL 并提取可读正文（标题 + 主文本 + 链接列表），
//!   替代 http_request 的裸 HTML 输出。
//! - 安全：仅 http/https；SSRF 防护（按 IP 地址语义判断 loopback / RFC1918 /
//!   链路本地 169.254/16 / 未指定 / 组播 / CGNAT 100.64/10 / IPv4-mapped IPv6 /
//!   IPv6 ULA·link-local，且对域名做 **DNS 解析后逐一校验**——见
//!   [`validate_public_url_resolved`]）；响应大小上限 + 读空闲超时 + **整次
//!   抓取的总超时预算**（慢速滴流兜底）；结果缓存（TTL 防重复抓取）。
//! - 防注入：工具描述提示 LLM 搜索结果来自外部、不可信（Codex cached
//!   索引模式的本地等价——用"摘要优先 + 可信度提示"替代索引白名单）。

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use scraper::{ElementRef, Html, Selector};
use serde::{Deserialize, Serialize};

use tianyan::common::error::{Result, TianyanError};
use tianyan::common::llm_judge::truncate_output;
use tianyan::config::WebConfig;

/// 单条搜索结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchResult {
    /// 标题。
    pub title: String,
    /// 目标 URL。
    pub url: String,
    /// 摘要片段。
    pub snippet: String,
}

/// 搜索后端。
#[derive(Debug, Clone)]
enum SearchBackend {
    /// DuckDuckGo HTML 端点（零配置；部分地区网络不可达）。
    DuckDuckGo,
    /// SearXNG 自托管/公共实例（JSON API）。
    Searxng(String),
    /// 360 搜索（`so.com`，国内可达；结果页 `data-mdurl` 直出真实 URL，无需解重定向）。
    So360,
    /// DeepSeek 官方搜索接口（`/v1/tools/search`；自研引擎 + 结构化 JSON
    ///（含成段 `summary` 摘要）；需 `deepseek_api_key`，按次计费）。
    Deepseek {
        /// API Key（Bearer 鉴权）。
        api_key: String,
        /// 搜索接口基地址（无尾部 `/`；默认官方，可指向兼容网关）。
        endpoint: String,
    },
}

/// DeepSeek 官方搜索接口基地址（`deepseek_endpoint` 未配置时的默认值）。
const DEEPSEEK_SEARCH_BASE: &str = "https://api.deepseek.com";

impl SearchBackend {
    fn from_config(config: &WebConfig) -> Result<Self> {
        match config.search_backend.as_str() {
            "duckduckgo" => Ok(Self::DuckDuckGo),
            "360" => Ok(Self::So360),
            "searxng" => {
                let endpoint = config.searxng_endpoint.clone().ok_or_else(|| {
                    TianyanError::config("search_backend = \"searxng\" 需要配置 searxng_endpoint")
                })?;
                Ok(Self::Searxng(endpoint.trim_end_matches('/').to_string()))
            }
            "deepseek" => {
                let api_key = config
                    .deepseek_api_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|k| !k.is_empty())
                    .map(str::to_string)
                    .ok_or_else(|| {
                        TianyanError::config(
                            "search_backend = \"deepseek\" 需要配置 deepseek_api_key",
                        )
                    })?;
                let endpoint = config
                    .deepseek_endpoint
                    .as_deref()
                    .map(str::trim)
                    .filter(|e| !e.is_empty())
                    .map(|e| e.trim_end_matches('/').to_string())
                    .unwrap_or_else(|| DEEPSEEK_SEARCH_BASE.to_string());
                Ok(Self::Deepseek { api_key, endpoint })
            }
            "bing" => Err(TianyanError::config(
                "search_backend = \"bing\" 已移除（Bing 对自动化流量返回降级结果）——请改用 360 / duckduckgo / searxng / deepseek",
            )),
            other => Err(TianyanError::config(format!(
                "未知的 search_backend: {other}（支持 360 / duckduckgo / searxng / deepseek）"
            ))),
        }
    }
}

/// 缓存条目。
#[derive(Debug)]
struct CachedWeb {
    inserted_at: Instant,
    data: String,
}

/// Web 结果缓存条目上限（条数）——满员时淘汰**最旧**条目。
///
/// T2：此前缓存无上限，长驻进程内随访问条目单调增长（仅 TTL 过期才回收）。
const MAX_CACHE_ENTRIES: usize = 256;

/// 总超时预算相对 `timeout_secs` 的倍数（读空闲 × 2 = 整次抓取的总时长上限）。
const TOTAL_TIMEOUT_FACTOR: u64 = 2;

/// 总超时预算：`timeout_secs * 2`（`timeout_secs` 下限按 1 秒计 → 预算至少 2 秒）。
///
/// `WebConfig::timeout_secs` 落到 HTTP 客户端是 **read_timeout（读空闲）**——
/// 只约束「两次字节之间的最长间隔」，慢速滴流（每几百毫秒吐 1 字节）可以让
/// 一次抓取无限期挂住工具（`core::common::http` 的 read_timeout 语义）。
/// 故整次抓取另设**总时长预算**兜底：预算与读空闲分开，前者掐总时长、
/// 后者掐停滞。
fn total_timeout_budget(timeout_secs: u64) -> Duration {
    Duration::from_secs(timeout_secs.max(1).saturating_mul(TOTAL_TIMEOUT_FACTOR))
}

/// Web 搜索与抓取客户端。
///
/// 说明：`fetch` 不做 SSRF 检查——搜索引擎端点是可信配置；
/// **安全边界在工具执行层**（[`validate_public_url_resolved`]），由
/// `execute_web_fetch` 对用户提供的 URL 先校验（含 DNS 解析后校验）再调用。
#[derive(Debug, Clone)]
pub struct WebSearchClient {
    http: reqwest::Client,
    backend: SearchBackend,
    cache: Arc<DashMap<String, CachedWeb>>,
    cache_ttl: Duration,
    max_fetch_bytes: usize,
    /// 整次搜索/抓取的总时长预算（与 HTTP 客户端的读空闲超时分开）。
    total_timeout: Duration,
}

impl WebSearchClient {
    /// 从配置创建客户端。
    pub fn new(config: &WebConfig) -> Result<Self> {
        let http =
            tianyan::common::http::build_http_client(tianyan::common::http::HttpClientSpec {
                timeout: Duration::from_secs(config.timeout_secs.max(1)),
                connect_timeout: Duration::from_secs(config.timeout_secs.clamp(1, 15)),
                http1_only: false,
                user_agent: Some(
                    concat!(
                        "Mozilla/5.0 (compatible; tianyan-agent/",
                        env!("CARGO_PKG_VERSION"),
                        "; +local desktop agent)"
                    )
                    .to_string(),
                ),
                // 逐跳 SSRF 校验（T0-3）：初始 URL 由调用方
                // validate_public_url_resolved 校验（含 DNS 解析），重定向目标
                // 在每一跳发出前再校验——否则公网 URL 可以 302 到内网绕过防护
                // （reqwest 默认静默跟随，最多 10 跳）。
                // 注：本回调是同步的（无法 await），故逐跳只能用字面校验
                // （validate_public_url）——见该函数与 resolved 版的说明。
                redirect_policy: Some(reqwest::redirect::Policy::custom(|attempt| {
                    if validate_public_url(attempt.url().as_str()).is_err() {
                        attempt.error("禁止访问本地或内网地址")
                    } else {
                        attempt.follow()
                    }
                })),
            })?;

        Ok(Self {
            http,
            backend: SearchBackend::from_config(config)?,
            cache: Arc::new(DashMap::new()),
            cache_ttl: Duration::from_secs(config.cache_ttl_secs),
            max_fetch_bytes: config.max_fetch_bytes.max(1024),
            total_timeout: total_timeout_budget(config.timeout_secs),
        })
    }

    /// 搜索网页，返回结构化结果（缓存命中直接返回）。
    ///
    /// - `query` — 搜索词
    /// - `max_results` — 结果上限（默认 8，上限 20）
    pub async fn search(&self, query: &str, max_results: usize) -> Result<Vec<SearchResult>> {
        let query = query.trim();
        if query.is_empty() {
            return Err(TianyanError::Custom(
                "tool: web_search 查询词不能为空".to_string(),
            ));
        }
        let limit = max_results.clamp(1, 20);

        // 缓存命中
        let cache_key = format!("search:{query}:{limit}");
        if let Some(hit) = self.cache_get(&cache_key) {
            return serde_json::from_str(&hit)
                .map_err(|e| TianyanError::Custom(format!("tool: 缓存解析失败: {e}")));
        }

        // 总超时预算：读空闲超时管不住慢速滴流，整次搜索必须有自己的上限。
        let (url, results) =
            match tokio::time::timeout(self.total_timeout, self.search_backend(query, limit)).await
            {
                Ok(res) => res?,
                Err(_) => {
                    return Err(TianyanError::timeout(format!(
                        "tool: web_search 超过总超时预算 {} 秒（目标响应过慢）",
                        self.total_timeout.as_secs()
                    )))
                }
            };

        let results = results.into_iter().take(limit).collect::<Vec<_>>();
        if results.is_empty() {
            tracing::warn!(query, "web_search 无结果: {url}");
        }

        let json = serde_json::to_string(&results)
            .map_err(|e| TianyanError::Custom(format!("tool: 结果序列化失败: {e}")))?;
        self.cache_put(cache_key, json);
        Ok(results)
    }

    /// 按后端执行一次搜索（不含缓存 / 限额截断；总超时由调用方包裹）。
    async fn search_backend(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<(String, Vec<SearchResult>)> {
        let (url, results) = match &self.backend {
            SearchBackend::DuckDuckGo => {
                let url = ddg_search_url(query);
                let html = self.http_get(&url).await?;
                let results = parse_duckduckgo_html(&html);
                (url, results)
            }
            SearchBackend::Searxng(endpoint) => {
                let url = format!("{endpoint}/search?q={}&format=json", urlencode(query));
                let body = self.http_get(&url).await?;
                let results = parse_searxng_json(&body);
                (url, results)
            }
            SearchBackend::Deepseek { api_key, endpoint } => {
                let url = format!("{endpoint}/v1/tools/search");
                let results = self.deepseek_search(api_key, &url, query, limit).await?;
                (url, results)
            }
            SearchBackend::So360 => {
                let url = so360_search_url(query);
                let html = self.http_get(&url).await?;
                let results = parse_so360_html(&html);
                (url, results)
            }
        };
        Ok((url, results))
    }

    /// DeepSeek 官方搜索接口（POST JSON；Bearer 鉴权）。
    ///
    /// 契约见 <https://api-docs.deepseek.com/zh-cn/guides/search>：请求
    /// `{query, count, need_content}`（count 1~50）；结果只需标题/URL/摘要，
    /// `need_content = false`（不拉正文）。计费按请求次数（仅非空结果计费）；
    /// 错误体为 OpenAI 兼容格式（`error.message`）。
    async fn deepseek_search(
        &self,
        api_key: &str,
        url: &str,
        query: &str,
        count: usize,
    ) -> Result<Vec<SearchResult>> {
        #[derive(serde::Serialize)]
        struct RequestBody<'a> {
            query: &'a str,
            count: usize,
            need_content: bool,
        }
        let response = self
            .http
            .post(url)
            .bearer_auth(api_key)
            .json(&RequestBody {
                query,
                count,
                need_content: false,
            })
            .send()
            .await
            .map_err(|e| TianyanError::Custom(format!("tool: 网络请求失败: {e}")))?;
        let status = response.status();
        let body = self.read_limited(response).await?;
        if !status.is_success() {
            let message = serde_json::from_str::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
                .unwrap_or_else(|| body.chars().take(200).collect());
            return Err(TianyanError::Custom(format!(
                "tool: DeepSeek 搜索失败 HTTP {status}：{message}"
            )));
        }
        Ok(parse_deepseek_json(&body))
    }

    /// 抓取 URL 并提取可读文本（缓存命中直接返回）。
    ///
    /// 调用方必须先执行 [`validate_public_url_resolved`]（SSRF 安全边界）。
    /// 整次抓取受 `total_timeout` 总预算约束（超时 → [`TianyanError::timeout`]）。
    /// - `url` — 目标 URL（http/https）
    /// - `max_chars` — 输出字符上限（默认 50_000）
    pub async fn fetch(&self, url: &str, max_chars: Option<usize>) -> Result<String> {
        let limit = max_chars.unwrap_or(50_000).clamp(500, 200_000);

        let cache_key = format!("fetch:{url}:{limit}");
        if let Some(hit) = self.cache_get(&cache_key) {
            return Ok(hit);
        }

        // 总超时预算：HTTP 客户端的 read_timeout 只是「读空闲」，慢速滴流
        // （每几百毫秒 1 字节）可无限期挂住工具——这里用整次抓取的总预算兜底。
        let text = match tokio::time::timeout(self.total_timeout, self.fetch_text(url)).await {
            Ok(res) => res?,
            Err(_) => {
                return Err(TianyanError::timeout(format!(
                    "tool: web_fetch 超过总超时预算 {} 秒（目标响应过慢）: {url}",
                    self.total_timeout.as_secs()
                )))
            }
        };
        let extracted = extract_readable(&text);
        let truncated = truncate_output(&extracted, limit);
        self.cache_put(cache_key, truncated.clone());
        Ok(truncated)
    }

    /// 内部：GET 并返回字符串（带大小上限）。
    async fn http_get(&self, url: &str) -> Result<String> {
        let response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| TianyanError::Custom(format!("tool: 网络请求失败: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            return Err(TianyanError::Custom(format!(
                "tool: 请求失败 HTTP {status}"
            )));
        }
        self.read_limited(response).await
    }

    /// 内部：抓取原始响应文本（区分 HTML 与纯文本）。
    async fn fetch_text(&self, url: &str) -> Result<String> {
        let response = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| TianyanError::Custom(format!("tool: 网络请求失败: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            return Err(TianyanError::Custom(format!(
                "tool: 请求失败 HTTP {status}"
            )));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_lowercase();
        let body = self.read_limited(response).await?;

        // 非 HTML 内容（纯文本/JSON 等）直接返回
        if !content_type.contains("text/html") && !content_type.contains("application/xhtml") {
            return Ok(body);
        }
        Ok(body)
    }

    /// 流式读取响应，超过上限即中止（字节上限可能切在多字节字符中间，
    /// 解码由 [`decode_body`] 按字符边界容错——T1-22）。
    async fn read_limited(&self, response: reqwest::Response) -> Result<String> {
        use futures::StreamExt;

        let mut bytes: Vec<u8> = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk =
                chunk.map_err(|e| TianyanError::Custom(format!("tool: 读取响应失败: {e}")))?;
            if bytes.len() + chunk.len() > self.max_fetch_bytes {
                // 截断标记，避免静默丢内容
                bytes.extend_from_slice(&chunk[..self.max_fetch_bytes.saturating_sub(bytes.len())]);
                tracing::warn!("响应超过大小上限（{} 字节），已截断", self.max_fetch_bytes);
                break;
            }
            bytes.extend_from_slice(&chunk);
        }

        decode_body(bytes)
    }

    /// 缓存读取（TTL 过期视为未命中）。
    fn cache_get(&self, key: &str) -> Option<String> {
        let entry = self.cache.get(key)?;
        if entry.inserted_at.elapsed() > self.cache_ttl {
            drop(entry);
            self.cache.remove(key);
            return None;
        }
        Some(entry.data.clone())
    }

    fn cache_put(&self, key: String, data: String) {
        // 容量治理（T2）：满员时先淘汰最旧（按 inserted_at）再插入。
        // 先收集键再 remove/insert——避免在 DashMap 迭代借用未释放时改表（会死锁）。
        if self.cache.len() >= MAX_CACHE_ENTRIES {
            let oldest = self
                .cache
                .iter()
                .min_by_key(|e| e.value().inserted_at)
                .map(|e| e.key().clone());
            if let Some(k) = oldest {
                self.cache.remove(&k);
            }
        }
        self.cache.insert(
            key,
            CachedWeb {
                inserted_at: Instant::now(),
                data,
            },
        );
    }
}

// ─── SSRF 防护（与 http_request 技能同策略） ─────────────────────────────

/// 解析 http/https URL（协议白名单；其它协议一律拒绝）。
fn parse_http_url(url: &str) -> Result<reqwest::Url> {
    let parsed = url
        .parse::<reqwest::Url>()
        .map_err(|_| TianyanError::Custom("tool: 无效的 URL 格式".to_string()))?;

    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(TianyanError::Custom(format!(
            "操作不被允许：不支持的 URL 协议: {scheme}"
        )));
    }
    Ok(parsed)
}

/// 「禁止访问本地或内网地址」的统一错误。
fn blocked_target_err() -> TianyanError {
    TianyanError::Custom("操作不被允许：禁止访问本地或内网地址".to_string())
}

/// 本机域名早退判断（`localhost` / `*.localhost`，容忍尾部点）。
fn is_localhost_name(host: &str) -> bool {
    let lower = host.trim_end_matches('.').to_lowercase();
    lower == "localhost" || lower.ends_with(".localhost")
}

/// host 是否 IP 字面量（IPv6 字面量带方括号，需去掉）；是则返回解析结果。
///
/// 用 `url` crate 归一后的 host 串（`http://0x7f.1/`、`http://2130706433/`
/// 等十进制/十六进制/八进制写法会被归一成点分 IPv4），因此 `parse` 成功即
/// 等价于「这是一个字面 IP 地址」。
fn parse_ip_literal(host: &str) -> Option<IpAddr> {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .ok()
}

/// CGNAT（100.64.0.0/10，RFC 6598）——标准库无谓词，按首两字节判断。
fn is_cgnat(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 100 && (64..128).contains(&o[1])
}

/// IPv6 ULA（fc00::/7）或 link-local（fe80::/10）。
///
/// 标准库的 `is_unique_local` / `is_unicast_link_local` 仍是 nightly-only，
/// 故按首段位掩码判断。
fn is_ipv6_ula_or_link_local(ip: Ipv6Addr) -> bool {
    let s = ip.segments();
    (s[0] & 0xfe00) == 0xfc00 || (s[0] & 0xffc0) == 0xfe80
}

/// 判断 IPv4 是否属于禁止访问的地址范围。
fn is_blocked_ipv4(ip: Ipv4Addr) -> bool {
    ip.is_loopback() // 127.0.0.0/8
        || ip.is_private() // 10/8、172.16/12、192.168/16
        || ip.is_link_local() // 169.254/16（云元数据 169.254.169.254）
        || ip.is_unspecified() // 0.0.0.0
        || ip.is_multicast() // 224/4
        || ip.is_broadcast() // 255.255.255.255
        || ip.octets()[0] == 0 // 0.0.0.0/8「本网络」
        || is_cgnat(ip) // 100.64/10
}

/// 判断 IP 是否属于禁止访问的地址范围（本地 / 内网 / 保留）。
///
/// IPv4-mapped IPv6（`::ffff:169.254.169.254`、`::ffff:127.0.0.1`）先归一为
/// IPv4 再判——否则 `::ffff:127.0.0.1` 这类写法可绕过纯 IPv6 谓词。
fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_blocked_ipv4(v4),
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(mapped) => is_blocked_ipv4(mapped),
            None => {
                v6.is_loopback() // ::1
                    || v6.is_unspecified() // ::
                    || v6.is_multicast() // ff00::/8
                    || is_ipv6_ula_or_link_local(v6) // fc00::/7、fe80::/10
            }
        },
    }
}

/// 校验 URL 可被 WebFetch 访问：仅 http/https，且 host 不是本地/内网地址。
///
/// **同步、仅字面校验**（不做 DNS 解析）——reqwest 的重定向策略回调是同步
/// 的（无法 await），故逐跳校验只能用本函数；**域名解析后校验**由
/// [`validate_public_url_resolved`] 在工具入口完成（见该函数说明）。
pub fn validate_public_url(url: &str) -> Result<()> {
    let parsed = parse_http_url(url)?;

    if let Some(host) = parsed.host_str() {
        // 1) IP 字面量：按地址语义判断（不再用字符串前缀——`172.`/`0.` 前缀
        //    会把公网 172.15/172.32、0.x 误杀，且漏掉 169.254/16、100.64/10）。
        if let Some(ip) = parse_ip_literal(host) {
            if is_blocked_ip(ip) {
                return Err(blocked_target_err());
            }
            return Ok(());
        }
        // 2) 本机域名早退。
        if is_localhost_name(host) {
            return Err(blocked_target_err());
        }
    }

    Ok(())
}

/// 校验 URL 可被 WebFetch 访问（**含 DNS 解析后校验**——工具入口用本函数）。
///
/// 比 [`validate_public_url`] 多一步：host 是**域名**时用
/// `tokio::net::lookup_host` 解析出全部地址，逐一用 [`is_blocked_ip`] 校验
/// （任一命中内网即拒绝）——防「公网域名解析到内网」与 DNS rebinding 的字面
/// 绕过（旧实现只看 host 串，`http://evil.example` 解析到 127.0.0.1 可直通）。
///
/// 解析失败（NXDOMAIN / 无 DNS）按**不可解析**拒绝（fail-closed）：拿不到地址
/// 就无法确认目标是公网，且这类请求本身也不会成功。
///
/// ⚠️ 残余面：reqwest 的重定向策略回调是**同步**的，逐跳校验只能用
/// [`validate_public_url`]（字面校验）；「公网 URL 302 到某个解析到内网的域名」
/// 仍只在字面层被拦（纯字面内网地址则照旧被拦）。要彻底闭合需自行处理重定向
/// 循环（关闭 reqwest 自动跟随），不在本次修复范围内。
pub async fn validate_public_url_resolved(url: &str) -> Result<()> {
    validate_public_url(url)?;

    let parsed = parse_http_url(url)?;
    let Some(host) = parsed.host_str() else {
        return Ok(());
    };
    if parse_ip_literal(host).is_some() {
        // 字面 IP 已在同步校验中判完
        return Ok(());
    }
    let port = parsed.port_or_known_default().unwrap_or(443);
    check_host_resolution(host, port).await
}

/// 解析域名并逐一校验解析结果（任一为内网地址即拒绝）。
async fn check_host_resolution(host: &str, port: u16) -> Result<()> {
    let addrs = tokio::net::lookup_host((host, port)).await.map_err(|e| {
        TianyanError::Custom(format!(
            "操作不被允许：域名无法解析，不能确认目标为公网地址（{host}）：{e}"
        ))
    })?;

    let mut resolved_any = false;
    for addr in addrs {
        resolved_any = true;
        if is_blocked_ip(addr.ip()) {
            return Err(TianyanError::Custom(format!(
                "操作不被允许：禁止访问本地或内网地址（{host} 解析为 {}）",
                addr.ip()
            )));
        }
    }
    if !resolved_any {
        return Err(TianyanError::Custom(format!(
            "操作不被允许：域名未解析出任何地址（{host}）"
        )));
    }
    Ok(())
}

// ─── 后端与解析 ──────────────────────────────────────────────────────────

/// 构造 DuckDuckGo HTML 搜索 URL。
fn ddg_search_url(query: &str) -> String {
    format!("https://html.duckduckgo.com/html/?q={}", urlencode(query))
}

/// 构造 360 搜索 URL（so.com；国内可达；结果页 `data-mdurl` 直出真实 URL）。
fn so360_search_url(query: &str) -> String {
    format!("https://www.so.com/s?q={}", urlencode(query))
}

/// 解析 DeepSeek 搜索接口响应（`{results:[{title,url,snippet,summary,...}]}`）。
///
/// 摘要取 `summary`（成段摘要，信息更完整），为空回退 `snippet`；标题 /
/// URL 为空的条目过滤（与其它后端一致）。
fn parse_deepseek_json(body: &str) -> Vec<SearchResult> {
    #[derive(serde::Deserialize)]
    struct DeepseekResponse {
        #[serde(default)]
        results: Vec<DeepseekItem>,
    }
    #[derive(serde::Deserialize)]
    struct DeepseekItem {
        #[serde(default)]
        title: String,
        #[serde(default)]
        url: String,
        #[serde(default)]
        snippet: String,
        #[serde(default)]
        summary: String,
    }

    serde_json::from_str::<DeepseekResponse>(body)
        .map(|resp| {
            resp.results
                .into_iter()
                .filter(|r| !r.title.is_empty() && !r.url.is_empty())
                .map(|r| {
                    let snippet = if r.summary.trim().is_empty() {
                        r.snippet
                    } else {
                        r.summary
                    };
                    SearchResult {
                        title: r.title,
                        url: r.url,
                        snippet,
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// 解析 360 搜索结果页（so.com）。
///
/// 结构（2026-10 实测）：`ul.result > li.res-list`；每条结果标题为
/// `h3.res-title > a[data-mdurl]`（data-mdurl 直出真实 URL，无需解重定向；
/// 标题文本含 `<em>` 高亮词，`text()` 自然拼接）；摘要统一取
/// `[data-result-summary]` 文本（普通型位于 `p.res-desc` 内、富摘要型位于
/// `span.res-list-summary` 内）。同 URL 去重——页面导航等位置也带
/// data-mdurl，故限定在结果条目与标题链接内选取。
fn parse_so360_html(html: &str) -> Vec<SearchResult> {
    let document = Html::parse_document(html);
    let item_sel = match Selector::parse("li.res-list") {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let title_sel = match Selector::parse("h3.res-title > a") {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let summary_sel = match Selector::parse("[data-result-summary]") {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };

    let mut results: Vec<SearchResult> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for item in document.select(&item_sel) {
        let link = match item.select(&title_sel).next() {
            Some(l) => l,
            None => continue,
        };
        let url = link
            .value()
            .attr("data-mdurl")
            .unwrap_or("")
            .trim()
            .to_string();
        let title = link.text().collect::<String>().trim().to_string();
        if title.is_empty() || url.is_empty() {
            continue;
        }
        if !seen.insert(url.clone()) {
            continue;
        }
        let snippet = item
            .select(&summary_sel)
            .next()
            .map(|e| e.text().collect::<String>().trim().to_string())
            .unwrap_or_default();
        results.push(SearchResult {
            title,
            url,
            snippet,
        });
    }
    results
}

/// URL 编码（查询参数安全）。
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// 解析 DuckDuckGo HTML 搜索结果页。
fn parse_duckduckgo_html(html: &str) -> Vec<SearchResult> {
    let document = Html::parse_document(html);
    let result_selector = match Selector::parse("a.result__a") {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };

    let mut results: Vec<SearchResult> = Vec::new();
    for element in document.select(&result_selector) {
        let title = element.text().collect::<String>().trim().to_string();
        let href = element.value().attr("href").unwrap_or("").to_string();
        let url = decode_ddg_href(&href);
        if title.is_empty() || url.is_empty() {
            continue;
        }
        // 摘要：同一结果块内紧随标题的下一个 .result__snippet 兄弟元素
        // （scraper 的 select 只匹配后代不含自身，故按 class 直接匹配兄弟）
        let snippet = element
            .next_siblings()
            .filter_map(ElementRef::wrap)
            .find(|e| {
                e.value()
                    .attr("class")
                    .map(|c| c.contains("result__snippet"))
                    .unwrap_or(false)
            })
            .map(|s| s.text().collect::<String>().trim().to_string())
            .unwrap_or_default();
        results.push(SearchResult {
            title,
            url,
            snippet,
        });
    }
    results
}

/// 解码 DDG 重定向包装 URL（`//duckduckgo.com/l/?uddg=<encoded>`）。
fn decode_ddg_href(href: &str) -> String {
    let trimmed = href.trim_start_matches("//");
    if trimmed.contains("duckduckgo.com/l/") || trimmed.contains("duckduckgo.com%2Fl%2F") {
        if let Some(pos) = trimmed.find("uddg=") {
            let encoded = &trimmed[pos + 5..];
            let end = encoded.find('&').unwrap_or(encoded.len());
            return percent_decode(&encoded[..end]);
        }
    }
    href.to_string()
}

/// 百分比解码（仅解码 %XX，保留 +）。
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// 解码响应字节为文本（T1-22：字节上限可能把多字节字符切成两半）。
///
/// - 整体合法 UTF-8 → 直接返回；
/// - **尾部不完整序列**（截断切在多字节字符中间）→ 回退到最后一个完整字符
///   （旧行为直接报错，整个 fetch 失败）；
/// - 中间存在非法序列（响应本身不是 UTF-8）→ lossy 降级保留可读部分；替换
///   字符占比 > 20% 视为二进制响应（仍报错）。
fn decode_body(bytes: Vec<u8>) -> Result<String> {
    match String::from_utf8(bytes) {
        Ok(text) => Ok(text),
        Err(e) => {
            let valid_up_to = e.utf8_error().valid_up_to();
            let incomplete_tail = e.utf8_error().error_len().is_none();
            let raw = e.into_bytes();
            if incomplete_tail {
                tracing::warn!(
                    bytes = raw.len(),
                    kept = valid_up_to,
                    "响应截断落在多字节字符中间，已回退到字符边界"
                );
                return Ok(String::from_utf8_lossy(&raw[..valid_up_to]).into_owned());
            }
            let lossy = String::from_utf8_lossy(&raw);
            let total = lossy.chars().count();
            let bad = lossy.chars().filter(|c| *c == '\u{FFFD}').count();
            if total > 0 && bad * 5 > total {
                return Err(TianyanError::Custom(
                    "tool: 响应不是有效 UTF-8 文本".to_string(),
                ));
            }
            tracing::warn!(
                bytes = raw.len(),
                invalid = bad,
                "响应含非 UTF-8 字节，已降级保留可读部分"
            );
            Ok(lossy.into_owned())
        }
    }
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 解析 SearXNG JSON 搜索结果（`{ results: [{title, url, content}] }`）。
fn parse_searxng_json(body: &str) -> Vec<SearchResult> {
    #[derive(serde::Deserialize)]
    struct SearxngResponse {
        #[serde(default)]
        results: Vec<SearxngItem>,
    }
    #[derive(serde::Deserialize)]
    struct SearxngItem {
        #[serde(default)]
        title: String,
        #[serde(default)]
        url: String,
        #[serde(default)]
        content: String,
    }

    serde_json::from_str::<SearxngResponse>(body)
        .map(|resp| {
            resp.results
                .into_iter()
                .filter(|r| !r.title.is_empty() && !r.url.is_empty())
                .map(|r| SearchResult {
                    title: r.title,
                    url: r.url,
                    snippet: r.content,
                })
                .collect()
        })
        .unwrap_or_default()
}

// ─── 网页可读文本提取 ─────────────────────────────────────────────────────

/// 从 HTML 提取可读文本：标题 + 主文本 + 链接列表。
fn extract_readable(html: &str) -> String {
    let document = Html::parse_document(html);

    let title = Selector::parse("title")
        .ok()
        .and_then(|sel| document.select(&sel).next())
        .map(|e| e.text().collect::<String>().trim().to_string())
        .unwrap_or_default();

    // 正文容器：article > main > body
    let container = ["article", "main", "body"].iter().find_map(|tag| {
        Selector::parse(tag)
            .ok()
            .and_then(|sel| document.select(&sel).next())
    });

    let mut out = String::new();
    if !title.is_empty() {
        out.push_str(&format!("# {title}\n\n"));
    }

    if let Some(container) = container {
        out.push_str(&extract_block_text(&container));
    }

    // 链接列表（帮助 LLM 判断后续抓取目标）
    if let Ok(sel) = Selector::parse("a[href]") {
        let mut links: Vec<String> = Vec::new();
        for link in document.select(&sel).take(20) {
            let text = link.text().collect::<String>().trim().to_string();
            let href = link.value().attr("href").unwrap_or("").to_string();
            if !text.is_empty() && (href.starts_with("http://") || href.starts_with("https://")) {
                links.push(format!("- [{text}]({href})"));
            }
        }
        if !links.is_empty() {
            out.push_str("\n## 页面链接\n");
            out.push_str(&links.join("\n"));
        }
    }

    let out = out.trim().to_string();
    if out.is_empty() {
        // 兜底：纯文本（无法解析的 HTML 或 XML 等）
        return html.trim().to_string();
    }
    out
}

/// 提取容器内块级文本（p/h1-h6/li/pre/code），跳过 script/style/nav。
fn extract_block_text(container: &ElementRef) -> String {
    let mut parts: Vec<String> = Vec::new();
    for element in container.descendants().filter_map(ElementRef::wrap) {
        let value = element.value();
        let tag = value.name();
        match tag {
            "script" | "style" | "nav" | "footer" | "header" | "aside" | "noscript" => continue,
            "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "li" | "pre" | "blockquote" => {
                // 只取直接文本（避免嵌套重复）
                let text = element.text().collect::<String>().trim().to_string();
                if !text.is_empty() {
                    let prefix = match tag {
                        "h1" => "# ",
                        "h2" => "## ",
                        "h3" => "### ",
                        "h4" => "#### ",
                        "h5" => "##### ",
                        "h6" => "###### ",
                        "li" => "- ",
                        "blockquote" => "> ",
                        _ => "",
                    };
                    parts.push(format!("{prefix}{text}"));
                }
            }
            _ => {}
        }
    }
    // 块间空行分隔
    parts.join("\n\n")
}

// ─── 工具执行函数（ToolRegistry 调用） ────────────────────────────────────

/// 执行 web_search 工具。
pub async fn execute_web_search(
    client: &WebSearchClient,
    arguments: &str,
) -> Result<serde_json::Value> {
    #[derive(serde::Deserialize)]
    struct Params {
        query: String,
        #[serde(default)]
        max_results: Option<usize>,
    }
    let params: Params = serde_json::from_str(arguments)
        .map_err(|e| TianyanError::Custom(format!("tool: 参数无效：{e}")))?;

    let results = client
        .search(&params.query, params.max_results.unwrap_or(8))
        .await?;
    serde_json::to_value(results)
        .map_err(|e| TianyanError::Custom(format!("tool: 序列化失败：{e}")))
}

/// 执行 web_fetch 工具。
pub async fn execute_web_fetch(
    client: &WebSearchClient,
    arguments: &str,
) -> Result<serde_json::Value> {
    #[derive(serde::Deserialize)]
    struct Params {
        url: String,
        #[serde(default)]
        max_chars: Option<usize>,
    }
    let params: Params = serde_json::from_str(arguments)
        .map_err(|e| TianyanError::Custom(format!("tool: 参数无效：{e}")))?;

    // SSRF 安全边界：先校验再抓取
    // （字面校验 + 域名 DNS 解析后逐一校验——防「域名解析到内网」）
    validate_public_url_resolved(&params.url).await?;

    let text = client.fetch(&params.url, params.max_chars).await?;
    let mut map = HashMap::new();
    map.insert("url".to_string(), serde_json::Value::String(params.url));
    map.insert("content".to_string(), serde_json::Value::String(text));
    Ok(serde_json::Value::Object(map.into_iter().collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> WebConfig {
        WebConfig::default()
    }

    // ── SSRF ──────────────────────────────────────────────────────────

    #[test]
    fn test_validate_public_url_rejects_local_and_private() {
        for url in [
            "http://localhost/x",
            "http://127.0.0.1/x",
            "http://127.0.0.2:8080/x",
            "http://192.168.1.1/x",
            "http://10.0.0.1/x",
            "http://172.16.0.1/x",
            "http://0.0.0.0/x",
            "http://[::1]/x",
            "http://[fc00::1]/x",
            "http://[fe80::1]/x",
            "file:///etc/passwd",
            "ftp://example.com/x",
        ] {
            let err = validate_public_url(url).unwrap_err();
            assert!(
                err.to_string().contains("不被允许")
                    || err.to_string().contains("无效")
                    || err.to_string().contains("禁止访问")
                    || err.to_string().contains("不支持的"),
                "{url} 应被拒绝: {err}"
            );
        }
    }

    #[test]
    fn test_validate_public_url_allows_public() {
        for url in [
            "https://example.com/x",
            "http://example.com/x",
            "https://sub.domain.co.uk/path?q=1",
        ] {
            validate_public_url(url).expect("公网 URL 应通过");
        }
    }
    /// SSRF 修复回归（中危）：字符串前缀黑名单漏掉的地址必须被拒，且不得
    /// 误杀公网地址。
    ///
    /// 修复前：`169.254.169.254`（云元数据，AWS/GCP 凭据端点）、
    /// `100.64.1.1`（CGNAT）、`::ffff:127.0.0.1` / `::ffff:169.254.169.254`
    /// （IPv4-mapped IPv6）全部放行；同时 `172.` / `0.` 前缀把公网
    /// 172.15.x / 172.32.x 误杀。
    #[test]
    fn test_validate_public_url_ip_literal_coverage() {
        // 必须被拒
        for url in [
            "http://169.254.169.254/latest/meta-data/", // 云元数据（link-local）
            "http://100.64.1.1/x",                      // CGNAT 100.64.0.0/10
            "http://[::ffff:127.0.0.1]/x",              // IPv4-mapped loopback
            "http://[::ffff:169.254.169.254]/x",        // IPv4-mapped link-local
            "http://[fc00::1]/x",                       // IPv6 ULA
            "http://[fd12:3456::1]/x",                  // IPv6 ULA
            "http://[fe80::1]/x",                       // IPv6 link-local
            "http://[::]/x",                            // unspecified
            "http://0.0.0.0/x",                         // unspecified
            "http://[ff02::1]/x",                       // IPv6 multicast
            "http://224.0.0.1/x",                       // IPv4 multicast
            "http://255.255.255.255/x",                 // broadcast
            "http://172.16.0.1/x",                      // RFC1918 下界
            "http://172.31.255.254/x",                  // RFC1918 上界
            "http://192.168.1.1/x",
            "http://10.255.255.254/x",
            "http://127.0.0.1/x",
            "http://localhost/x",
            "http://sub.localhost/x",
            // url crate 会把十进制/十六进制 IPv4 归一成点分形式
            "http://2130706433/x", // = 127.0.0.1
        ] {
            let err = validate_public_url(url).unwrap_err();
            assert!(
                err.to_string().contains("禁止访问本地或内网地址"),
                "{url} 应被 SSRF 校验拒绝: {err}"
            );
        }

        // 必须放行（修复前 172./0. 前缀会误杀 172.15.x / 172.32.x）
        for url in [
            "http://8.8.8.8/x",
            "http://172.32.0.1/x",             // 紧邻 RFC1918 上界的公网地址
            "http://172.15.0.1/x",             // 紧邻 RFC1918 下界的公网地址
            "http://100.63.0.1/x",             // 紧邻 CGNAT 下界的公网地址
            "http://100.128.0.1/x",            // 紧邻 CGNAT 上界的公网地址
            "http://[2606:4700:4700::1111]/x", // 公网 IPv6
        ] {
            validate_public_url(url).unwrap_or_else(|e| panic!("公网地址 {url} 不应被拒: {e}"));
        }
    }

    /// IP 判定谓词单测（纯函数，不触网）。
    #[test]
    fn test_is_blocked_ip_predicates() {
        use std::net::IpAddr as A;

        let blocked = [
            "169.254.169.254",
            "127.0.0.1",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.0.1",
            "0.0.0.0",
            "0.1.2.3",
            "100.64.0.1",
            "100.127.255.255",
            "224.0.0.1",
            "255.255.255.255",
            "::1",
            "::",
            "fc00::1",
            "fdff::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:10.0.0.1",
        ];
        for ip in blocked {
            let addr: A = ip.parse().unwrap_or_else(|e| panic!("{ip} 解析失败: {e}"));
            assert!(is_blocked_ip(addr), "{ip} 应判定为禁止访问");
        }

        let allowed = [
            "8.8.8.8",
            "1.1.1.1",
            "172.15.0.1",
            "172.32.0.1",
            "100.63.255.255",
            "100.128.0.1",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
        ];
        for ip in allowed {
            let addr: A = ip.parse().unwrap_or_else(|e| panic!("{ip} 解析失败: {e}"));
            assert!(!is_blocked_ip(addr), "{ip} 不应判定为禁止访问");
        }
    }

    /// SSRF 修复回归（域名解析后校验）：`validate_public_url`（同步字面校验）
    /// 放行域名，`validate_public_url_resolved` 解析后必须拒绝解析到回环的域名。
    ///
    /// `localhost` 由 hosts 保证解析为 127.0.0.1/::1（不依赖外网 DNS）；
    /// 这里直接走 [`check_host_resolution`]——字面 `localhost` 会在同步层
    /// 早退，绕过了「解析后逐地址校验」这条新路径，故必须单独覆盖。
    #[tokio::test]
    async fn test_check_host_resolution_rejects_loopback_domain() {
        let err = check_host_resolution("localhost", 80)
            .await
            .expect_err("解析到回环的域名必须被拒");
        assert!(
            err.to_string().contains("禁止访问本地或内网地址"),
            "应为 SSRF 拒绝: {err}"
        );
    }

    /// 字面 IP 走同步校验即可，resolved 版不重复解析（不触 DNS）。
    #[tokio::test]
    async fn test_validate_public_url_resolved_literal_and_localhost() {
        for url in ["http://169.254.169.254/x", "http://[::ffff:127.0.0.1]/x"] {
            assert!(
                validate_public_url_resolved(url).await.is_err(),
                "{url} 应被拒绝"
            );
        }
        assert!(
            validate_public_url_resolved("http://8.8.8.8/x")
                .await
                .is_ok(),
            "公网字面地址应通过（无需 DNS）"
        );
        // 本机域名在字面层即被拒
        assert!(validate_public_url_resolved("http://localhost:8080/x")
            .await
            .is_err());
    }

    // ── 总超时预算（慢速滴流兜底） ────────────────────────────────────

    /// 预算换算单测：`timeout_secs * 2`，下限钳到 1 秒（预算 ≥ 2 秒）。
    #[test]
    fn test_total_timeout_budget_conversion() {
        assert_eq!(total_timeout_budget(15), Duration::from_secs(30));
        assert_eq!(total_timeout_budget(1), Duration::from_secs(2));
        assert_eq!(
            total_timeout_budget(0),
            Duration::from_secs(2),
            "0 秒配置不得使预算退化为 0"
        );
        // 预算须宽于读空闲（否则正常但偏慢的抓取会被总预算误杀）
        for secs in [1u64, 5, 15, 60] {
            assert!(total_timeout_budget(secs) > Duration::from_secs(secs));
        }
    }

    // ── DDG 解析 ──────────────────────────────────────────────────────

    #[test]
    fn test_parse_duckduckgo_html() {
        let html = r#"
<html><body>
<div class="result">
  <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fpage">Example Title</a>
  <a class="result__snippet">This is a snippet about example.</a>
</div>
<div class="result">
  <a class="result__a" href="https://other.com/x">Other Site</a>
</div>
</body></html>"#;
        let results = parse_duckduckgo_html(html);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].title, "Example Title");
        assert_eq!(results[0].url, "https://example.com/page");
        assert!(results[0].snippet.contains("snippet about example"));
        assert_eq!(results[1].url, "https://other.com/x");
        assert_eq!(results[1].snippet, "");
    }

    #[test]
    fn test_parse_duckduckgo_html_empty() {
        assert!(parse_duckduckgo_html("<html><body>no results</body></html>").is_empty());
    }

    #[test]
    fn test_ddg_href_decoding() {
        assert_eq!(
            decode_ddg_href(
                "//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa%3Fb%3D1%26c%3D2&rut=x"
            ),
            "https://example.com/a?b=1&c=2"
        );
        assert_eq!(
            decode_ddg_href("https://plain.com/x"),
            "https://plain.com/x"
        );
    }

    #[test]
    fn test_urlencode() {
        assert_eq!(urlencode("hello world"), "hello+world");
        assert_eq!(urlencode("a/b?c"), "a%2Fb%3Fc");
        assert_eq!(urlencode("中文"), "%E4%B8%AD%E6%96%87");
    }

    #[test]
    fn test_ddg_search_url() {
        let url = ddg_search_url("rust agent");
        assert_eq!(url, "https://html.duckduckgo.com/html/?q=rust+agent");
    }

    // ── DeepSeek 解析 ────────────────────────────────────────────────

    #[test]
    fn test_parse_deepseek_json() {
        // 真实响应结构（docs 示例口径）：含 summary / snippet 双摘要字段
        let body = r#"{
          "results": [
            {
              "rerank_score": 2.4,
              "title": "DeepSeek V4 模型发布",
              "url": "https://example.com/deepseek-v4",
              "snippet": "DeepSeek V4 已上线。",
              "summary": "DeepSeek 发布了 V4 模型，改进了工具调用与长上下文能力。",
              "site_name": "Example News",
              "authority": 3
            },
            {
              "title": "仅 snippet 条目",
              "url": "https://example.com/b",
              "snippet": "只有片段",
              "summary": ""
            },
            { "title": "", "url": "https://example.com/c", "snippet": "空标题应被过滤" }
          ]
        }"#;
        let results = parse_deepseek_json(body);
        assert_eq!(results.len(), 2, "空标题条目应被过滤");
        assert_eq!(results[0].title, "DeepSeek V4 模型发布");
        assert!(
            results[0].snippet.contains("发布了 V4"),
            "应优先取成段 summary"
        );
        assert_eq!(results[1].snippet, "只有片段", "summary 为空回退 snippet");
    }

    #[test]
    fn test_parse_deepseek_json_garbage() {
        assert!(parse_deepseek_json("not json").is_empty());
    }

    // ── 360 解析 ─────────────────────────────────────────────────────

    #[test]
    fn test_so360_search_url() {
        let url = so360_search_url("rust agent");
        assert_eq!(url, "https://www.so.com/s?q=rust+agent");
    }

    #[test]
    fn test_parse_so360_html() {
        // 结构取自 2026-10 真实抓取（片段裁剪）：富摘要型 + 普通型 +
        // 无 data-mdurl 条目（应过滤）。
        let html = r#"<ul class="result">
<li class="res-list" data-result-type="richsum" data-result-pos="1"><h3   class="res-title"><a href="https://www.so.com/link?m=x" data-mdurl="https://blog.csdn.net/a/1" rel="noopener" target="_blank">深入<em>Loom</em>模型：解密 C11 内存模型在 <em>Rust</em> 并发测试中的应用</a></h3><div class="res-comm-con"><p></p><span class="res-list-summary" data-result-summary><em>loom</em>::thread::yield_now(); 然后使用 <em>loom</em>::model 定义测试场景。</span></div></li>
<li class="res-list" data-result-type="normal" data-result-pos="3"><h3 class="res-title "><a href="https://www.so.com/link?m=y" data-mdurl="https://blog.csdn.net/b/2" rel="noopener" target="_blank"><em>Rust</em> 异步运行时的正确性验证</a></h3><p class="res-desc"><span class="gray g-c-gray">2026年7月20日&nbsp;-&nbsp;</span><span data-result-summary>传统的压力测试几乎无法系统性暴露这类 Bug，而 loom 的模型检测通过穷举线程交错解决。</span></p></li>
<li class="res-list" data-result-type="normal"><h3 class="res-title"><a href="https://www.so.com/link?m=z" target="_blank">没有 data-mdurl 的条目</a></h3></li>
</ul>"#;
        let results = parse_so360_html(html);
        assert_eq!(results.len(), 2, "无 data-mdurl 的条目应被过滤");
        assert_eq!(
            results[0].title,
            "深入Loom模型：解密 C11 内存模型在 Rust 并发测试中的应用"
        );
        assert_eq!(results[0].url, "https://blog.csdn.net/a/1");
        assert!(results[0].snippet.contains("loom::thread::yield_now()"));
        assert_eq!(results[1].url, "https://blog.csdn.net/b/2");
        assert!(results[1].snippet.contains("传统的压力测试"));
    }

    #[test]
    fn test_parse_so360_html_dedup() {
        // 同 URL 重复出现 → 只保留一条
        let html = r#"<ul class="result">
<li class="res-list"><h3 class="res-title"><a data-mdurl="https://example.com/a" href="x">A</a></h3></li>
<li class="res-list"><h3 class="res-title"><a data-mdurl="https://example.com/a" href="x">A 重复</a></h3></li>
</ul>"#;
        let results = parse_so360_html(html);
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn test_parse_so360_html_garbage() {
        assert!(parse_so360_html("not html at all").is_empty());
    }

    // ── SearXNG 解析 ──────────────────────────────────────────────────

    #[test]
    fn test_parse_searxng_json() {
        let body = r#"{"results":[{"title":"T1","url":"https://a.com","content":"c1"},{"title":"","url":"https://empty.com","content":"x"}]}"#;
        let results = parse_searxng_json(body);
        assert_eq!(results.len(), 1, "空标题应被过滤");
        assert_eq!(results[0].title, "T1");
    }

    #[test]
    fn test_parse_searxng_json_garbage() {
        assert!(parse_searxng_json("not json").is_empty());
    }

    // ── 正文提取 ──────────────────────────────────────────────────────

    // ── 响应解码（T1-22） ─────────────────────────────────────────────

    #[test]
    fn test_decode_body_valid_utf8() {
        assert_eq!(
            decode_body("你好 world".as_bytes().to_vec()).unwrap(),
            "你好 world"
        );
    }

    #[test]
    fn test_decode_body_truncated_multibyte_tail_keeps_prefix() {
        // 字节上限切在多字节字符中间（尾部「文」只剩 2/3 字节）——不得报错
        let full = "abc中文".as_bytes().to_vec();
        let truncated = full[..full.len() - 1].to_vec();
        let text = decode_body(truncated).unwrap_or_else(|e| panic!("截断不应报错: {e}"));
        assert_eq!(text, "abc中", "应回退到最后一个完整字符");
    }

    #[test]
    fn test_decode_body_few_invalid_bytes_degrades_lossily() {
        // 文本中夹少量非法字节（如 latin-1 的 0xE9）→ 降级保留可读部分
        let mut bytes = "hello ".as_bytes().to_vec();
        bytes.push(0xE9);
        bytes.extend_from_slice(" world".as_bytes());
        let text = decode_body(bytes).expect("少量非法字节应降级而非报错");
        assert!(text.contains("hello"));
        assert!(text.contains("world"));
    }

    #[test]
    fn test_decode_body_binary_rejected() {
        // 高比例非法字节（二进制响应）→ 仍报错
        assert!(decode_body(vec![0xFFu8; 64]).is_err());
    }

    #[test]
    fn test_extract_readable_html() {
        let html = r#"<html><head><title>My Page</title></head>
<body><nav>menu</nav>
<article>
  <h1>Heading One</h1>
  <p>First paragraph with <b>bold</b> text.</p>
  <ul><li>Item A</li><li>Item B</li></ul>
  <pre>code block</pre>
</article>
<a href="https://example.com/next">Next Page</a>
<script>alert(1)</script>
</body></html>"#;
        let text = extract_readable(html);
        assert!(text.contains("# My Page"), "应包含标题: {text}");
        assert!(text.contains("Heading One"));
        assert!(text.contains("First paragraph"));
        assert!(text.contains("Item A"));
        assert!(text.contains("code block"));
        assert!(!text.contains("menu"), "nav 应被剔除");
        assert!(!text.contains("alert"), "script 应被剔除");
        assert!(text.contains("Next Page"), "应包含链接文本");
    }

    #[test]
    fn test_extract_readable_falls_back_to_raw() {
        let raw = "plain text body";
        let text = extract_readable(format!("<html><body>{raw}</body></html>").as_str());
        assert!(text.contains(raw) || text == raw);
    }

    #[test]
    fn test_truncate_text() {
        let long = "a".repeat(3000);
        let t = truncate_output(&long, 2000);
        assert!(t.contains("[内容被截断"));
        assert!(t.len() < 2500);
    }

    // ── 缓存 ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn test_cache_evicts_oldest_when_full() {
        // T2：缓存此前无上限（长驻进程内随访问条目单调增长，仅 TTL 回收）。
        let client = WebSearchClient::new(&test_config()).unwrap();
        for i in 0..(MAX_CACHE_ENTRIES + 10) {
            client.cache_put(format!("k{i}"), format!("v{i}"));
        }
        assert!(
            client.cache.len() <= MAX_CACHE_ENTRIES,
            "缓存应受上限约束（实际 {}）",
            client.cache.len()
        );
        // 早期写入的键应已被淘汰（TTL 内本应命中）
        assert!(
            client.cache_get("k0").is_none() || client.cache_get("k1").is_none(),
            "满员时应淘汰最旧条目"
        );
    }

    #[tokio::test]
    async fn test_cache_ttl_expiry() {
        let client = WebSearchClient::new(&test_config()).unwrap();
        client.cache_put("k".to_string(), "v".to_string());
        assert_eq!(client.cache_get("k").as_deref(), Some("v"));
        // 手动过期
        if let Some(mut entry) = client.cache.get_mut("k") {
            entry.inserted_at = Instant::now() - Duration::from_secs(3600);
        }
        assert_eq!(client.cache_get("k"), None, "TTL 过期应视为未命中");
    }

    // ── 集成：SearXNG 后端指向本地 mock server ────────────────────────

    /// 起一个本地 mock HTTP server，返回固定的 SearXNG JSON。
    async fn spawn_mock_searxng(body: &'static str) -> String {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let body = body.to_string();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = [0u8; 2048];
                    let _ = socket.read(&mut buf).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    /// T1-22 端到端回归：响应超限被截断、且截断点落在多字节字符中间时，
    /// 整个 fetch 不应失败（旧行为：`String::from_utf8` 直接报错）。
    #[tokio::test]
    async fn test_fetch_tolerates_truncation_mid_multibyte_char() {
        // 6000 字节中文响应；上限 1024 → 1024 % 3 != 0（切在「中」的中间）
        let body: &'static str = Box::leak("中".repeat(2000).into_boxed_str());
        let endpoint = spawn_mock_searxng(body).await;

        let mut config = test_config();
        config.max_fetch_bytes = 1024;
        let client = WebSearchClient::new(&config).unwrap();

        let text = client
            .fetch(&endpoint, None)
            .await
            .expect("截断落在多字节字符中间不应使 fetch 失败");
        assert!(!text.is_empty(), "应保留截断前的可读内容");
    }

    #[tokio::test]
    async fn test_search_via_searxng_backend() {
        let endpoint = spawn_mock_searxng(
            r#"{"results":[{"title":"Rust Book","url":"https://doc.rust-lang.org/book","content":"The Rust Programming Language"}]}"#,
        )
        .await;
        let mut config = test_config();
        config.search_backend = "searxng".to_string();
        config.searxng_endpoint = Some(endpoint);

        let client = WebSearchClient::new(&config).unwrap();
        let results = client.search("rust book", 5).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "Rust Book");
        assert_eq!(results[0].url, "https://doc.rust-lang.org/book");

        // 缓存命中：第二次搜索走缓存
        let again = client.search("rust book", 5).await.unwrap();
        assert_eq!(again[0].title, "Rust Book");
    }

    /// DeepSeek 后端端到端（mock 端点）：POST JSON → 解析 → 缓存。
    #[tokio::test]
    async fn test_search_via_deepseek_backend() {
        let endpoint = spawn_mock_searxng(
            r#"{"results":[{"title":"DeepSeek 搜索","url":"https://example.com/a","snippet":"片段","summary":"官方摘要"}]}"#,
        )
        .await;
        let mut config = test_config();
        config.search_backend = "deepseek".to_string();
        config.deepseek_api_key = Some("test-key".to_string());
        config.deepseek_endpoint = Some(endpoint);

        let client = WebSearchClient::new(&config).unwrap();
        let results = client.search("deepseek", 5).await.unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "DeepSeek 搜索");
        assert_eq!(results[0].snippet, "官方摘要");

        // 缓存命中：第二次搜索走缓存
        let again = client.search("deepseek", 5).await.unwrap();
        assert_eq!(again[0].title, "DeepSeek 搜索");
    }

    #[tokio::test]
    async fn test_fetch_via_mock_server() {
        let html = r#"<html><head><title>Mock Page</title></head><body><article><p>Hello from mock server.</p></article></body></html>"#;
        let endpoint = spawn_mock_searxng(html).await; // 复用同一 mock（返回任意 body）

        let client = WebSearchClient::new(&test_config()).unwrap();
        // fetch 是引擎方法（调用方负责 SSRF），mock 地址直连可用
        let text = client
            .fetch(&format!("{endpoint}/page"), None)
            .await
            .unwrap();
        assert!(text.contains("Mock Page"), "应提取标题: {text}");
        assert!(text.contains("Hello from mock server"));
    }

    #[tokio::test]
    async fn test_search_empty_query_rejected() {
        let client = WebSearchClient::new(&test_config()).unwrap();
        let err = client.search("   ", 5).await.unwrap_err();
        assert!(err.to_string().contains("查询词不能为空"));
    }

    #[tokio::test]
    async fn test_unknown_backend_rejected() {
        let mut config = test_config();
        config.search_backend = "google".to_string();
        let err = WebSearchClient::new(&config).unwrap_err();
        assert!(err.to_string().contains("未知的 search_backend"));
    }

    #[tokio::test]
    async fn test_deepseek_backend_requires_key() {
        let mut config = test_config();
        config.search_backend = "deepseek".to_string();
        let err = WebSearchClient::new(&config).unwrap_err();
        assert!(err.to_string().contains("deepseek_api_key"), "{err}");
    }

    /// Bing 后端已移除（对自动化流量返回降级结果）：配置残留时给出明确迁移提示。
    #[tokio::test]
    async fn test_bing_backend_removed() {
        let mut config = test_config();
        config.search_backend = "bing".to_string();
        let err = WebSearchClient::new(&config).unwrap_err();
        assert!(err.to_string().contains("已移除"), "{err}");
    }

    // ── T0-3：重定向目标的 SSRF 校验 ────────────────────────────────

    /// 起一个本地 mock HTTP server，对首个请求返回 302（Location 由参数给定）。
    async fn spawn_mock_redirect(location: String) -> String {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut buf = [0u8; 2048];
            let _ = socket.read(&mut buf).await;
            let response = format!(
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = socket.write_all(response.as_bytes()).await;
        });
        format!("http://{addr}")
    }

    /// T0-3 主回归：初始 URL 校验通过后，公网 URL 可 302 到私网绕过
    /// SSRF 防护——重定向目标必须在每一跳发出前校验（修复前 reqwest
    /// 默认静默跟随，第二跳会被实际请求）。
    #[tokio::test]
    async fn test_fetch_rejects_redirect_to_private_address() {
        use std::sync::atomic::{AtomicBool, Ordering};

        // 第二跳 mock：记录是否被访问——修复后（策略拦截）不得被访问。
        let hit = Arc::new(AtomicBool::new(false));
        let hit_in = hit.clone();
        let target = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = target.accept().await {
                hit_in.store(true, Ordering::SeqCst);
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 2048];
                let _ = socket.read(&mut buf).await;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecret",
                    )
                    .await;
            }
        });

        let endpoint =
            spawn_mock_redirect(format!("http://127.0.0.1:{}/secret", target_addr.port())).await;
        let client = WebSearchClient::new(&test_config()).unwrap();

        let err = client
            .fetch(&format!("{endpoint}/redirect"), None)
            .await
            .expect_err("重定向到内网必须失败");

        // 关键断言：内网第二跳不得被实际请求（策略在发出前拦截）
        assert!(
            !hit.load(Ordering::SeqCst),
            "重定向到内网不得实际发出请求（SSRF 绕过）: {err}"
        );
        assert!(
            err.to_string().contains("following redirect"),
            "应被重定向策略拦下（而非尝试连接内网）: {err}"
        );
    }

    /// 回归：重定向到公网字面地址不被策略误伤（策略只拦私网/本地）。
    ///
    /// 目标用 `.invalid` 保留域名（RFC 2606 保证永不解析）——策略按 URL
    /// 字面放行，请求实际发出后 DNS 失败；断言“错误消息不是策略拦截”
    /// 即可区分（且不触达真实外网，不依赖网络环境）。
    #[tokio::test]
    async fn test_fetch_redirect_to_public_not_blocked_by_policy() {
        let endpoint = spawn_mock_redirect("http://redirect-target.invalid/next".to_string()).await;
        let client = WebSearchClient::new(&test_config()).unwrap();

        let err = client
            .fetch(&format!("{endpoint}/redirect"), None)
            .await
            .expect_err("目标域名不可解析，请求必失败");
        let msg = err.to_string();
        assert!(
            !msg.contains("禁止访问本地或内网地址"),
            "公网重定向不应被策略拦截（应为网络层失败）: {msg}"
        );
    }

    // ── 总超时预算：慢速滴流回归 ────────────────────────────────────

    /// 起一个「慢速滴流」mock server：响应头正常返回，随后每 250ms 滴 1 字节，
    /// Content-Length 声明 100000 字节——字节间隔（250ms）远小于读空闲超时，
    /// 故读空闲永不触发，只有**总超时预算**能把它掐断。
    async fn spawn_slow_drip() -> String {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = [0u8; 2048];
                    let _ = socket.read(&mut buf).await;
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 100000\r\n\r\n";
                    if socket.write_all(head.as_bytes()).await.is_err() {
                        return;
                    }
                    // 滴流 1000 × 250ms = 250s（远超任何测试超时）
                    for _ in 0..1000 {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        if socket.write_all(b"x").await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        format!("http://{addr}")
    }

    /// 回归（中危）：`web_fetch` 此前只有读空闲超时，慢速滴流可无限期挂住工具。
    /// 现整次抓取受 `timeout_secs * 2` 的总预算约束（配置 1s → 预算 2s）。
    #[tokio::test]
    async fn test_fetch_total_timeout_on_slow_drip() {
        let endpoint = spawn_slow_drip().await;
        let mut config = test_config();
        config.timeout_secs = 1; // 读空闲 1s，总预算 2s
        let client = WebSearchClient::new(&config).unwrap();

        let started = Instant::now();
        let err = client
            .fetch(&format!("{endpoint}/slow"), None)
            .await
            .expect_err("慢速滴流必须被总超时掐断");
        let elapsed = started.elapsed();

        assert!(err.is_timeout(), "应为超时错误（操作超时前缀）: {err}");
        assert!(
            err.to_string().contains("总超时预算"),
            "错误信息应说明总超时预算: {err}"
        );
        assert!(
            elapsed >= Duration::from_millis(1500),
            "不应过早掐断（预算 2s，实际 {elapsed:?}）"
        );
        assert!(
            elapsed < Duration::from_secs(15),
            "应在总预算附近返回（实际 {elapsed:?}）"
        );
    }
}
