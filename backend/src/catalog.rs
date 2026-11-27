use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Mutex,
    time::{Duration, Instant},
};

use gateway_plugin_sdk::{
    PluginFault,
    call::middleware::{MiddlewareHeader, http::Version},
    client::{HostClient, HttpBody, HttpFrame, HttpRequest},
};
use serde_json::{Map, Value, json};

use crate::config::BridgeConfig;

const CODEX_BASE_INSTRUCTIONS: &str = "You are Codex, a coding agent. Follow the user's instructions and use the available tools to complete software engineering tasks. Inspect relevant files before editing, preserve unrelated changes, and verify the result.";
const MAX_CATALOG_BODY_BYTES: usize = 8 * 1024 * 1024;
const MAX_CACHED_KEYS: usize = 128;

/// Antigravity 思考档位标准顺序（与 `codex-proxy-rs` 保持一致）
pub const REASONING_EFFORT_ORDER: &[&str] =
    &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// 单个 GenAI 可用模型条目
#[derive(Debug, Clone)]
pub struct GenAiModelEntry {
    pub id: String,
    pub display_name: String,
    pub input_token_limit: Option<u64>,
}

/// 按 Client Key 缓存的模型路由视图（含 Antigravity 思考档位变体索引）
#[derive(Debug, Clone)]
pub struct KeyModelSnapshot {
    pub native_responses: BTreeSet<String>,
    pub genai_models: Vec<GenAiModelEntry>,
    pub genai_ids: BTreeSet<String>,
    /// `基础分组模型 ID -> (思考档位 -> 具体变体模型 ID)`，例如 `gemini-3-pro -> {"low": "gemini-3-pro-low", "high": "gemini-3-pro-high"}`
    pub reasoning_variants: HashMap<String, BTreeMap<String, String>>,
    pub fetched_at: Instant,
}

/// 路由与思考档位变体解析结果
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelResolution {
    /// 网关原生支持通过 Responses 调用，应直接透传给宿主
    NativeResponses,
    /// 需要由本插件桥接到内部原生 GenAI 端点
    BridgeToGenAi {
        /// 发送到 `/v1beta/models/{dispatch_model}:streamGenerateContent?alt=sse` 的模型名
        ///
        /// 对具备思考变体分组的模型（如 `gemini-4-neon`）保留基础名并附带 `thinkingLevel`，
        /// 让宿主 Core 原生路由到 `gemini-4-neon-high` 并在日志中同时记录基础模型、变体与推理强度
        dispatch_model: String,
        /// 写入 `generationConfig.thinkingConfig.thinkingLevel` 的思考档位（如 `"high"`）
        thinking_level: Option<String>,
    },
    /// 请求的基础分组模型存在思考档位变体，但当前 Key 下没有请求档位对应的可用变体
    UnsupportedReasoningEffort {
        requested: String,
        available: Vec<String>,
    },
    /// 既不在原生 Responses 也不在可桥接 GenAI 列表中，交回宿主产生标准错误
    Passthrough,
}

#[derive(Default)]
pub struct CatalogCache {
    entries: Mutex<HashMap<String, KeyModelSnapshot>>,
}

impl CatalogCache {
    /// 解析目标模型与可选 `reasoning.effort` 对应的实际路由目标
    pub async fn resolve_model_target(
        &self,
        host: &HostClient,
        config: &BridgeConfig,
        auth_scope: &str,
        auth_headers: &[MiddlewareHeader],
        model: &str,
        reasoning_effort: Option<&str>,
    ) -> ModelResolution {
        if !config.allows_model(model) {
            return ModelResolution::Passthrough;
        }
        let ttl = Duration::from_secs(config.catalog_cache_seconds);
        if let Some(snapshot) = self.get_fresh(auth_scope, ttl) {
            let resolution = resolve_from_snapshot(&snapshot, config, model, reasoning_effort);
            // 若命中明确分类则直接返回；若两者均未命中则刷新一次以兼容刚新增账号/模型
            if resolution != ModelResolution::Passthrough {
                return resolution;
            }
        }
        let Ok(snapshot) = fetch_key_snapshot(host, auth_headers).await else {
            return ModelResolution::Passthrough;
        };
        let resolution = resolve_from_snapshot(&snapshot, config, model, reasoning_effort);
        if config.catalog_cache_seconds > 0 {
            self.put(auth_scope.to_owned(), snapshot);
        }
        resolution
    }

    /// 供 `GET /v1/models?client_version=...` 更新缓存并拉取当前 Key 可用的 GenAI 模型列表及变体索引
    pub async fn fetch_genai_models_and_cache(
        &self,
        host: &HostClient,
        config: &BridgeConfig,
        auth_scope: &str,
        auth_headers: &[MiddlewareHeader],
        native_responses: BTreeSet<String>,
    ) -> Result<
        (
            Vec<GenAiModelEntry>,
            HashMap<String, BTreeMap<String, String>>,
        ),
        PluginFault,
    > {
        let genai_models = fetch_genai_models(host, auth_headers).await?;
        let genai_ids: BTreeSet<String> =
            genai_models.iter().map(|entry| entry.id.clone()).collect();
        let reasoning_variants = discover_reasoning_variants(&genai_ids);
        if config.catalog_cache_seconds > 0 {
            self.put(
                auth_scope.to_owned(),
                KeyModelSnapshot {
                    native_responses,
                    genai_models: genai_models.clone(),
                    genai_ids,
                    reasoning_variants: reasoning_variants.clone(),
                    fetched_at: Instant::now(),
                },
            );
        }
        Ok((genai_models, reasoning_variants))
    }

    fn get_fresh(&self, scope: &str, ttl: Duration) -> Option<KeyModelSnapshot> {
        if ttl.is_zero() {
            return None;
        }
        let guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = guard.get(scope)?;
        (entry.fetched_at.elapsed() <= ttl).then(|| entry.clone())
    }

    fn put(&self, scope: String, snapshot: KeyModelSnapshot) {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() >= MAX_CACHED_KEYS && !guard.contains_key(&scope) {
            guard.clear();
        }
        guard.insert(scope, snapshot);
    }
}

/// 从模型快照与可选 `reasoning.effort` 解析最终路由决策
#[must_use]
pub fn resolve_from_snapshot(
    snapshot: &KeyModelSnapshot,
    config: &BridgeConfig,
    model: &str,
    reasoning_effort: Option<&str>,
) -> ModelResolution {
    if snapshot.native_responses.contains(model) {
        return ModelResolution::NativeResponses;
    }
    if !config.allows_model(model) {
        return ModelResolution::Passthrough;
    }

    // 优先检查该模型是否有已发现的 Antigravity 思考档位变体（如 gemini-4-neon -> gemini-4-neon-{effort}）
    if let Some(variants) = snapshot.reasoning_variants.get(model)
        && !variants.is_empty()
    {
        let chosen = if let Some(effort) = reasoning_effort {
            let normalized = effort.trim().to_ascii_lowercase();
            if let Some(target) = variants.get(&normalized) {
                Some((normalized, target.clone()))
            } else {
                return ModelResolution::UnsupportedReasoningEffort {
                    requested: normalized,
                    available: ordered_efforts(variants),
                };
            }
        } else {
            preferred_default_effort(variants).and_then(|effort| {
                variants
                    .get(effort)
                    .map(|target| (effort.to_owned(), target.clone()))
            })
        };

        if let Some((effort, variant_target)) = chosen {
            // 若基础分组模型本身在宿主目录中存在，则传基础名 + thinkingLevel，
            // 让宿主原生完成 `model -> model-{effort}` 映射并准确记录推理强度
            let dispatch_model = if snapshot.genai_ids.contains(model) {
                model.to_owned()
            } else {
                variant_target
            };
            return ModelResolution::BridgeToGenAi {
                dispatch_model,
                thinking_level: Some(effort),
            };
        }
    }

    if snapshot.genai_ids.contains(model) {
        let lower = model.to_ascii_lowercase();
        let thinking_level = if lower.contains("claude") {
            None
        } else {
            reasoning_effort
                .map(str::trim)
                .filter(|effort| !effort.is_empty())
                .map(str::to_ascii_lowercase)
        };
        return ModelResolution::BridgeToGenAi {
            dispatch_model: model.to_owned(),
            thinking_level,
        };
    }

    ModelResolution::Passthrough
}

/// 从 `/v1beta/models` 返回的全部 GenAI 模型 ID 中发现 `{base}-{effort}` 思考档位变体关系
#[must_use]
pub fn discover_reasoning_variants(
    genai_ids: &BTreeSet<String>,
) -> HashMap<String, BTreeMap<String, String>> {
    let mut variants: HashMap<String, BTreeMap<String, String>> = HashMap::new();
    for id in genai_ids {
        for &effort in REASONING_EFFORT_ORDER {
            let suffix = format!("-{effort}");
            if let Some(base) = id.strip_suffix(&suffix)
                && !base.is_empty()
                && (genai_ids.contains(base) || has_sibling_variant(genai_ids, base, id))
            {
                variants
                    .entry(base.to_owned())
                    .or_default()
                    .insert(effort.to_owned(), id.clone());
            }
        }
    }
    variants
}

fn has_sibling_variant(genai_ids: &BTreeSet<String>, base: &str, current: &str) -> bool {
    REASONING_EFFORT_ORDER.iter().any(|&effort| {
        let candidate = format!("{base}-{effort}");
        candidate != current && genai_ids.contains(&candidate)
    })
}

/// 从 Responses 请求对象中提取 `reasoning.effort`
#[must_use]
pub fn extract_reasoning_effort(body: &Map<String, Value>) -> Option<String> {
    body.get("reasoning")
        .and_then(|reasoning| reasoning.get("effort"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|effort| !effort.is_empty())
        .map(str::to_ascii_lowercase)
}

fn ordered_efforts(variants: &BTreeMap<String, String>) -> Vec<String> {
    let mut ordered = Vec::new();
    for &effort in REASONING_EFFORT_ORDER {
        if variants.contains_key(effort) {
            ordered.push(effort.to_owned());
        }
    }
    for key in variants.keys() {
        if !ordered.iter().any(|existing| existing == key) {
            ordered.push(key.clone());
        }
    }
    ordered
}

fn preferred_default_effort(variants: &BTreeMap<String, String>) -> Option<&str> {
    for &candidate in &["medium", "high", "low", "minimal", "xhigh", "max", "none"] {
        if let Some((key, _)) = variants.get_key_value(candidate) {
            return Some(key.as_str());
        }
    }
    variants.keys().next().map(String::as_str)
}

fn reasoning_effort_description(effort: &str) -> &'static str {
    match effort {
        "none" => "No reasoning",
        "minimal" => "Minimal reasoning",
        "low" => "Fast responses with lighter reasoning",
        "medium" => "Balances speed and reasoning depth for everyday tasks",
        "high" => "Greater reasoning depth for complex problems",
        "xhigh" => "Extra high reasoning depth for complex problems",
        "max" => "Maximum reasoning depth for the hardest problems",
        _ => "Antigravity reasoning level",
    }
}

async fn fetch_key_snapshot(
    host: &HostClient,
    auth_headers: &[MiddlewareHeader],
) -> Result<KeyModelSnapshot, PluginFault> {
    let (native_responses, genai_models) = tokio::try_join!(
        fetch_native_responses_models(host, auth_headers),
        fetch_genai_models(host, auth_headers),
    )?;
    let genai_ids: BTreeSet<String> = genai_models.iter().map(|entry| entry.id.clone()).collect();
    let reasoning_variants = discover_reasoning_variants(&genai_ids);
    Ok(KeyModelSnapshot {
        native_responses,
        genai_models,
        genai_ids,
        reasoning_variants,
        fetched_at: Instant::now(),
    })
}

async fn fetch_native_responses_models(
    host: &HostClient,
    auth_headers: &[MiddlewareHeader],
) -> Result<BTreeSet<String>, PluginFault> {
    let mut response = host
        .dispatch_http(HttpRequest {
            settings: Value::Null,
            method: "GET".to_owned(),
            uri: "/v1/models?client_version=0.1.0".to_owned(),
            version: Version::Http11,
            headers: auth_headers.to_vec(),
            timeout_ms: Some(15_000),
            body: HttpBody::empty(),
        })
        .await?;
    let bytes = collect_body(&mut response.body, MAX_CATALOG_BODY_BYTES).await?;
    if response.status != 200 {
        return Ok(BTreeSet::new());
    }
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(BTreeSet::new());
    };
    let slugs = value
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("slug").and_then(Value::as_str).map(str::to_owned))
        .collect();
    Ok(slugs)
}

async fn fetch_genai_models(
    host: &HostClient,
    auth_headers: &[MiddlewareHeader],
) -> Result<Vec<GenAiModelEntry>, PluginFault> {
    let mut response = host
        .dispatch_http(HttpRequest {
            settings: Value::Null,
            method: "GET".to_owned(),
            uri: "/v1beta/models?pageSize=1000".to_owned(),
            version: Version::Http11,
            headers: auth_headers.to_vec(),
            timeout_ms: Some(15_000),
            body: HttpBody::empty(),
        })
        .await?;
    let bytes = collect_body(&mut response.body, MAX_CATALOG_BODY_BYTES).await?;
    if response.status != 200 {
        return Ok(Vec::new());
    }
    let Ok(value) = serde_json::from_slice::<Value>(&bytes) else {
        return Ok(Vec::new());
    };
    Ok(parse_genai_model_list(&value))
}

/// 从 `GET /v1beta/models` JSON 响应中提取可用于生成请求的模型列表
#[must_use]
pub fn parse_genai_model_list(value: &Value) -> Vec<GenAiModelEntry> {
    let mut models = Vec::new();
    let mut seen = BTreeSet::new();
    for item in value
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let id = name.strip_prefix("models/").unwrap_or(name).trim();
        if id.is_empty() || !seen.insert(id.to_owned()) {
            continue;
        }
        let supports_generate = item
            .get("supportedGenerationMethods")
            .and_then(Value::as_array)
            .is_none_or(|methods| {
                methods.iter().any(|method| {
                    matches!(
                        method.as_str(),
                        Some("streamGenerateContent" | "generateContent")
                    )
                })
            });
        if !supports_generate {
            continue;
        }
        let display_name = item
            .get("displayName")
            .and_then(Value::as_str)
            .filter(|name| !name.trim().is_empty())
            .unwrap_or(id)
            .to_owned();
        let input_token_limit = item
            .get("inputTokenLimit")
            .and_then(Value::as_u64)
            .filter(|&limit| limit > 0);
        models.push(GenAiModelEntry {
            id: id.to_owned(),
            display_name,
            input_token_limit,
        });
    }
    models
}

/// 构造符合 Codex `GET /v1/models?client_version=...` 合同的目录条目
#[must_use]
pub fn codex_model_entry(
    entry: &GenAiModelEntry,
    variants: Option<&BTreeMap<String, String>>,
    priority: usize,
) -> Value {
    let lower = entry.id.to_ascii_lowercase();
    let context_window = entry.input_token_limit.unwrap_or_else(|| {
        if lower.contains("claude") {
            200_000_u64
        } else {
            1_000_000_u64
        }
    });

    let (default_effort, levels): (&str, Vec<String>) = match variants {
        Some(map) if !map.is_empty() => (
            preferred_default_effort(map).unwrap_or("medium"),
            ordered_efforts(map),
        ),
        _ => (
            "medium",
            vec!["low".to_owned(), "medium".to_owned(), "high".to_owned()],
        ),
    };

    let reasoning_levels = levels
        .iter()
        .map(|effort| {
            json!({
                "effort": effort,
                "description": reasoning_effort_description(effort),
            })
        })
        .collect::<Vec<_>>();

    json!({
        "slug": entry.id,
        "display_name": entry.display_name,
        "description": "Antigravity (GenAI) model bridged to Codex Responses",
        "default_reasoning_level": default_effort,
        "supported_reasoning_levels": reasoning_levels,
        "shell_type": "shell_command",
        "visibility": "list",
        "supported_in_api": true,
        "priority": priority.saturating_add(1),
        "additional_speed_tiers": [],
        "service_tiers": [],
        "availability_nux": Value::Null,
        "upgrade": Value::Null,
        "base_instructions": CODEX_BASE_INSTRUCTIONS,
        "model_messages": Value::Null,
        "include_skills_usage_instructions": false,
        "supports_reasoning_summary_parameter": true,
        "default_reasoning_summary": "auto",
        "support_verbosity": false,
        "default_verbosity": Value::Null,
        "apply_patch_tool_type": "freeform",
        "web_search_tool_type": "text",
        "truncation_policy": { "mode": "tokens", "limit": 10_000 },
        "supports_parallel_tool_calls": true,
        "supports_image_detail_original": false,
        "context_window": context_window,
        "max_context_window": context_window,
        "effective_context_window_percent": 95,
        "experimental_supported_tools": [],
        "input_modalities": ["text", "image"],
        "supports_search_tool": false,
        "use_responses_lite": false,
    })
}

/// 将 GenAI 模型列表合并注入到 Codex 目录 JSON 对象中
pub fn merge_codex_catalog(
    codex_json: &mut Value,
    genai_models: &[GenAiModelEntry],
    reasoning_variants: &HashMap<String, BTreeMap<String, String>>,
    config: &BridgeConfig,
) -> BTreeSet<String> {
    let mut existing = BTreeSet::new();
    let Some(models) = codex_json.get_mut("models").and_then(Value::as_array_mut) else {
        return existing;
    };
    for item in models.iter() {
        if let Some(slug) = item.get("slug").and_then(Value::as_str) {
            existing.insert(slug.to_owned());
        }
    }
    let mut next_priority = models.len();
    for entry in genai_models {
        if existing.contains(&entry.id) || !config.allows_model(&entry.id) {
            continue;
        }
        models.push(codex_model_entry(
            entry,
            reasoning_variants.get(&entry.id),
            next_priority,
        ));
        next_priority = next_priority.saturating_add(1);
    }
    existing
}

/// 将 `HttpBody` 收集为有界字节数组
pub async fn collect_body(body: &mut HttpBody, max_bytes: usize) -> Result<Vec<u8>, PluginFault> {
    let mut out = Vec::new();
    while let Some(frame) = body.read().await? {
        if let HttpFrame::Data(chunk) = frame {
            if out.len().saturating_add(chunk.len()) > max_bytes {
                let _ = body.close().await;
                return Err(PluginFault::new(
                    gateway_plugin_sdk::ErrorCode::InvalidInput,
                    "http body exceeded maximum buffer size",
                ));
            }
            out.extend_from_slice(&chunk);
        }
    }
    Ok(out)
}

/// 从请求头构造仅用于内部鉴权与版本识别的头部子集
#[must_use]
pub fn extract_auth_headers(headers: &[MiddlewareHeader]) -> Vec<MiddlewareHeader> {
    headers
        .iter()
        .filter(|header| {
            header.name.eq_ignore_ascii_case("authorization")
                || header.name.eq_ignore_ascii_case("x-goog-api-key")
                || header.name.eq_ignore_ascii_case("user-agent")
        })
        .cloned()
        .collect()
}

/// 为当前请求的认证凭据计算稳定的进程内哈希键（不留存明文密钥）
#[must_use]
pub fn auth_scope_key(headers: &[MiddlewareHeader]) -> String {
    let raw = headers
        .iter()
        .find(|header| header.name.eq_ignore_ascii_case("authorization"))
        .or_else(|| {
            headers
                .iter()
                .find(|header| header.name.eq_ignore_ascii_case("x-goog-api-key"))
        })
        .map(|header| header.value.as_slice())
        .unwrap_or_default();
    let hash = fnv1a_128(raw);
    format!("{hash:032x}")
}

fn fnv1a_128(bytes: &[u8]) -> u128 {
    const OFFSET_BASIS: u128 = 0x6c62272e07bb014262b821756295c58d;
    const PRIME: u128 = 0x0000000001000000000000000000013b;
    let mut hash = OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}
