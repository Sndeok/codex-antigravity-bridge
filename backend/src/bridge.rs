use std::{collections::VecDeque, sync::Arc};

use gateway_plugin_sdk::{
    ErrorCode, PluginFault, Stage,
    call::middleware::{
        MiddlewareHeader,
        http::{Body as WireBody, Response as WireResponse, Version},
    },
    client::{
        CallReply, HttpBody, HttpCall, HttpFrame, HttpRequest, HttpResponse, MiddlewareInput,
        MiddlewareOutput, PluginCall, PullResponseFuture, PullResponseStream, ResponseStream,
    },
};
use serde_json::{Map, Value};

use crate::{
    catalog::{
        CatalogCache, ModelResolution, auth_scope_key, collect_body, extract_auth_headers,
        extract_reasoning_effort, merge_codex_catalog,
    },
    config::BridgeConfig,
    continuation::{ContinuationStore, expand_continuation, extract_completed_turn},
    translate::{
        DEFAULT_MAX_BODY_BYTES, DecompressError, GenAiToResponsesTranslator, decompress_body,
        derive_upstream_session_id, encode_responses_sse_events, extract_codex_session_id,
        genai_error_to_openai_json, openai_error_json, responses_to_genai_request,
    },
    websocket::serve_responses_websocket,
};

/// 桥接插件共享运行态
pub struct BridgeState {
    pub config: BridgeConfig,
    pub catalog: CatalogCache,
    pub continuations: ContinuationStore,
}

impl BridgeState {
    #[must_use]
    pub fn new(config: BridgeConfig) -> Self {
        Self {
            config,
            catalog: CatalogCache::default(),
            continuations: ContinuationStore::default(),
        }
    }
}

/// 自定义 HTTP 中间件输入包装，允许返回带 EOF 刷新的自定义流式响应
pub struct BridgeHttpCall(pub HttpCall);

/// 支持普通 `HttpResponse` 透传或带真正 EOF `finish()` 刷新的流式响应
pub enum BridgeHttpResponse {
    Standard(HttpResponse),
    Stream {
        status: u16,
        version: Version,
        headers: Vec<MiddlewareHeader>,
        stream: ResponseStream,
    },
}

impl From<HttpResponse> for BridgeHttpResponse {
    fn from(response: HttpResponse) -> Self {
        Self::Standard(response)
    }
}

impl MiddlewareInput for BridgeHttpCall {
    type Output = BridgeHttpResponse;

    fn accepts(stage: Stage) -> bool {
        stage == Stage::Http
    }

    fn decode(call: PluginCall) -> Result<Self, PluginFault> {
        HttpCall::try_from(call).map(Self)
    }
}

impl MiddlewareOutput for BridgeHttpResponse {
    fn encode(self) -> Result<CallReply, PluginFault> {
        match self {
            Self::Standard(response) => response.into_reply(),
            Self::Stream {
                status,
                version,
                headers,
                stream,
            } => {
                let wire = WireResponse {
                    status,
                    version,
                    headers,
                    body: WireBody::Stream,
                    response: None,
                    session: false,
                };
                let result = serde_json::to_value(wire).map_err(|_| {
                    PluginFault::new(ErrorCode::InvalidInput, "invalid bridge response metadata")
                })?;
                Ok(CallReply::stream(result, Vec::new(), stream))
            }
        }
    }
}

/// HTTP 中间件主入口
pub async fn handle_http(
    state: Arc<BridgeState>,
    call: BridgeHttpCall,
) -> Result<BridgeHttpResponse, PluginFault> {
    let call = call.0;
    // 子调用直接放行，避免任何递归干扰
    if call.parent_call_id.is_some() {
        return call.next.run(call.request).await.map(Into::into);
    }

    let (path, query) = split_uri(&call.request.uri);

    if call.request.method.eq_ignore_ascii_case("GET")
        && path == "/v1/models"
        && state.config.inject_codex_catalog
        && has_client_version(query)
    {
        return handle_codex_models(state, call).await;
    }

    if call.request.method.eq_ignore_ascii_case("POST") && path == "/v1/responses" {
        return handle_responses_post(state, call).await;
    }

    if call.request.method.eq_ignore_ascii_case("GET")
        && path == "/v1/responses"
        && state.config.enable_web_socket
        && is_websocket_upgrade(&call.request.headers)
    {
        return handle_responses_ws_upgrade(state, call).await;
    }

    call.next.run(call.request).await.map(Into::into)
}

async fn handle_codex_models(
    state: Arc<BridgeState>,
    call: HttpCall,
) -> Result<BridgeHttpResponse, PluginFault> {
    let auth_headers = extract_auth_headers(&call.request.headers);
    let auth_scope = auth_scope_key(&call.request.headers);
    let host = call.host.clone();

    let mut response = call.next.run(call.request).await?;
    if response.status != 200 {
        return Ok(response.into());
    }
    let raw = collect_body(&mut response.body, 8 * 1024 * 1024).await?;
    let Ok(mut codex_json) = serde_json::from_slice::<Value>(&raw) else {
        response.body = HttpBody::from_bytes(raw);
        return Ok(response.into());
    };

    let existing_slugs = codex_json
        .get("models")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("slug").and_then(Value::as_str).map(str::to_owned))
        .collect();

    if let Ok((genai_models, reasoning_variants)) = state
        .catalog
        .fetch_genai_models_and_cache(
            &host,
            &state.config,
            &auth_scope,
            &auth_headers,
            existing_slugs,
        )
        .await
    {
        merge_codex_catalog(
            &mut codex_json,
            &genai_models,
            &reasoning_variants,
            &state.config,
        );
    }

    let updated = serde_json::to_vec(&codex_json).unwrap_or(raw);
    let mut headers = response.headers;
    headers.retain(|header| {
        !header.name.eq_ignore_ascii_case("content-length")
            && !header.name.eq_ignore_ascii_case("etag")
    });
    let mut out = HttpResponse::new(response.status, HttpBody::from_bytes(updated));
    out.version = response.version;
    out.headers = headers;
    Ok(out.into())
}

async fn handle_responses_post(
    state: Arc<BridgeState>,
    mut call: HttpCall,
) -> Result<BridgeHttpResponse, PluginFault> {
    let max_body = max_body_bytes(&call.request.settings);
    let raw_bytes = match collect_body(&mut call.request.body, max_body).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return Ok(json_error_response(
                413,
                "invalid_request_error",
                "request_too_large",
                &format!("Request body exceeds the allowed size ({max_body} bytes)."),
            ));
        }
    };

    let decompressed = match decompress_body(&raw_bytes, &call.request.headers, max_body) {
        Ok(bytes) => bytes,
        Err(DecompressError::TooLarge(limit)) => {
            return Ok(json_error_response(
                413,
                "invalid_request_error",
                "request_too_large",
                &format!("Decompressed request body exceeds the allowed size ({limit} bytes)."),
            ));
        }
        Err(DecompressError::Unsupported(_)) | Err(DecompressError::Malformed) => {
            // 交给原生入口返回一致的解压/协议报错
            call.request.body = HttpBody::from_bytes(raw_bytes);
            return call.next.run(call.request).await.map(Into::into);
        }
    };

    let Ok(Value::Object(mut body_obj)) = serde_json::from_slice::<Value>(&decompressed) else {
        call.request.body = HttpBody::from_bytes(raw_bytes);
        return call.next.run(call.request).await.map(Into::into);
    };

    let Some(model) = body_obj
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_owned)
    else {
        call.request.body = HttpBody::from_bytes(raw_bytes);
        return call.next.run(call.request).await.map(Into::into);
    };

    let auth_headers = extract_auth_headers(&call.request.headers);
    let auth_scope = auth_scope_key(&call.request.headers);
    let effort = extract_reasoning_effort(&body_obj);
    let (dispatch_model, thinking_level) = match state
        .catalog
        .resolve_model_target(
            &call.host,
            &state.config,
            &auth_scope,
            &auth_headers,
            &model,
            effort.as_deref(),
        )
        .await
    {
        ModelResolution::BridgeToGenAi {
            dispatch_model,
            thinking_level,
        } => (dispatch_model, thinking_level),
        ModelResolution::UnsupportedReasoningEffort {
            requested,
            available,
        } => {
            return Ok(json_error_response(
                400,
                "invalid_request_error",
                "unsupported_reasoning_effort",
                &format!(
                    "This Antigravity model has no accessible variant for reasoning effort `{requested}`. Available levels: {}.",
                    available.join(", ")
                ),
            ));
        }
        ModelResolution::NativeResponses | ModelResolution::Passthrough => {
            call.request.body = HttpBody::from_bytes(raw_bytes);
            return call.next.run(call.request).await.map(Into::into);
        }
    };

    // 命中 GenAI / Antigravity 模型：消费内部原生 GenAI 端点并实时翻译回 Responses
    let stream_requested = body_obj
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let expanded_input = match expand_continuation(&state.continuations, &auth_scope, &mut body_obj)
    {
        Ok(items) => items,
        Err(_) => {
            return Ok(json_error_response(
                400,
                "invalid_request_error",
                "previous_response_not_found",
                "The requested previous_response_id was not found in the Antigravity bridge session cache.",
            ));
        }
    };

    let saved_instructions = body_obj.get("instructions").cloned();
    let saved_tools = body_obj.get("tools").cloned();

    let logical_session_id = extract_codex_session_id(&body_obj, &call.request.headers, false);
    let upstream_session_id = logical_session_id
        .as_deref()
        .map(|sid| derive_upstream_session_id(&auth_scope, &dispatch_model, sid));

    let genai_request = match responses_to_genai_request(
        &body_obj,
        thinking_level.as_deref(),
        upstream_session_id.as_deref(),
        state.config.system_instruction_mode,
    ) {
        Ok(payload) => payload,
        Err(message) => {
            return Ok(json_error_response(
                400,
                "invalid_request_error",
                "invalid_request_error",
                &message,
            ));
        }
    };

    let genai_bytes = match serde_json::to_vec(&genai_request) {
        Ok(bytes) => bytes,
        Err(error) => {
            return Ok(json_error_response(
                500,
                "server_error",
                "internal_error",
                &format!("Failed to encode GenAI request: {error}"),
            ));
        }
    };

    let client_ip = call
        .context
        .request
        .as_ref()
        .and_then(|req| req.client_ip.as_deref());
    let internal_headers = build_genai_dispatch_headers(&call.request.headers, client_ip);
    let mut upstream = call
        .host
        .dispatch_http(HttpRequest {
            settings: Value::Null,
            method: "POST".to_owned(),
            uri: format!("/v1beta/models/{dispatch_model}:streamGenerateContent?alt=sse"),
            version: Version::Http11,
            headers: internal_headers,
            timeout_ms: call.request.timeout_ms,
            body: HttpBody::from_bytes(genai_bytes),
        })
        .await?;

    if !(200..300).contains(&upstream.status) {
        let error_bytes = collect_body(&mut upstream.body, 2 * 1024 * 1024)
            .await
            .unwrap_or_default();
        let translated = genai_error_to_openai_json(upstream.status, &error_bytes);
        let mut headers = vec![MiddlewareHeader {
            name: "content-type".to_owned(),
            value: b"application/json".to_vec(),
        }];
        for header in upstream.headers {
            if header.name.eq_ignore_ascii_case("retry-after")
                || header.name.eq_ignore_ascii_case("x-request-id")
            {
                headers.push(header);
            }
        }
        let mut resp = HttpResponse::new(upstream.status, HttpBody::from_bytes(translated));
        resp.headers = headers;
        return Ok(resp.into());
    }

    if !stream_requested {
        return collect_non_streaming_response(
            state,
            auth_scope,
            model,
            &body_obj,
            expanded_input,
            saved_instructions,
            saved_tools,
            upstream,
        )
        .await;
    }

    // 每个流式数据帧附加 1 字节帧类型标记，限制单帧载荷不超过 32 KiB 以满足宿主默认 Credit/分块上限
    const MAX_STREAM_CHUNK_DATA_BYTES: usize = 32 * 1024;
    let max_chunk_bytes = MAX_STREAM_CHUNK_DATA_BYTES;

    let mut headers = vec![
        MiddlewareHeader {
            name: "content-type".to_owned(),
            value: b"text/event-stream; charset=utf-8".to_vec(),
        },
        MiddlewareHeader {
            name: "cache-control".to_owned(),
            value: b"no-cache".to_vec(),
        },
    ];
    for header in upstream.headers {
        if header.name.eq_ignore_ascii_case("x-request-id") {
            headers.push(header);
        }
    }

    let pull_stream = GenAiToResponsesSseStream {
        upstream_body: upstream.body,
        translator: GenAiToResponsesTranslator::new(model, &body_obj),
        pending: VecDeque::new(),
        max_chunk_bytes,
        eof_flushed: false,
        state,
        auth_scope,
        expanded_input,
        saved_instructions,
        saved_tools,
    };

    Ok(BridgeHttpResponse::Stream {
        status: 200,
        version: Version::Http11,
        headers,
        stream: ResponseStream::pull(Box::new(pull_stream)),
    })
}

async fn handle_responses_ws_upgrade(
    state: Arc<BridgeState>,
    call: HttpCall,
) -> Result<BridgeHttpResponse, PluginFault> {
    let headers = call.request.headers.clone();
    let host = call.host.clone();
    let timeout_ms = call.request.timeout_ms;
    let client_ip = call
        .context
        .request
        .as_ref()
        .and_then(|req| req.client_ip.clone());
    let response = call
        .upgrade(Vec::new(), move |session| {
            serve_responses_websocket(state, host, headers, client_ip, timeout_ms, session)
        })
        .await?;
    Ok(response.into())
}

#[allow(clippy::too_many_arguments)]
async fn collect_non_streaming_response(
    state: Arc<BridgeState>,
    auth_scope: String,
    model: String,
    original_request: &Map<String, Value>,
    expanded_input: Vec<Value>,
    saved_instructions: Option<Value>,
    saved_tools: Option<Value>,
    mut upstream: HttpResponse,
) -> Result<BridgeHttpResponse, PluginFault> {
    let mut translator = GenAiToResponsesTranslator::new(model, original_request);
    let mut completed_response: Option<Value> = None;
    let mut stream_error: Option<Value> = None;

    while let Some(frame) = upstream.body.read().await? {
        if let HttpFrame::Data(chunk) = frame {
            match translator.push_sse_chunk(&chunk) {
                Ok(events) => {
                    for event in events {
                        if let Some((id, output)) = extract_completed_turn(&event) {
                            state.continuations.save(
                                &auth_scope,
                                id,
                                expanded_input.clone(),
                                output,
                                saved_instructions.clone(),
                                saved_tools.clone(),
                            );
                            completed_response = event.get("response").cloned();
                        } else if event.get("type").and_then(Value::as_str) == Some("error") {
                            stream_error = Some(event);
                        }
                    }
                }
                Err(message) => {
                    let _ = upstream.body.close().await;
                    return Ok(json_error_response(
                        502,
                        "server_error",
                        "bad_gateway",
                        &message,
                    ));
                }
            }
        }
    }

    if let Some(error_event) = stream_error {
        let message = error_event
            .pointer("/error/message")
            .and_then(Value::as_str)
            .unwrap_or("Upstream GenAI stream error.");
        let code = error_event
            .pointer("/error/code")
            .and_then(Value::as_str)
            .unwrap_or("server_error");
        return Ok(json_error_response(502, "server_error", code, message));
    }

    match translator.finish() {
        Ok(events) => {
            for event in events {
                if let Some((id, output)) = extract_completed_turn(&event) {
                    state.continuations.save(
                        &auth_scope,
                        id,
                        expanded_input.clone(),
                        output,
                        saved_instructions.clone(),
                        saved_tools.clone(),
                    );
                    completed_response = event.get("response").cloned();
                }
            }
        }
        Err(message) => {
            return Ok(json_error_response(
                502,
                "server_error",
                "incomplete_stream",
                &message,
            ));
        }
    }

    let Some(response_obj) = completed_response else {
        return Ok(json_error_response(
            502,
            "server_error",
            "incomplete_stream",
            "GenAI stream ended without producing a completed response.",
        ));
    };

    let bytes = serde_json::to_vec(&response_obj).unwrap_or_default();
    let mut resp = HttpResponse::new(200, HttpBody::from_bytes(bytes));
    resp.headers = vec![MiddlewareHeader {
        name: "content-type".to_owned(),
        value: b"application/json".to_vec(),
    }];
    Ok(resp.into())
}

/// 带真正 EOF 刷新的流式拉取器：逐块读取内部 GenAI SSE 并编码为 `HttpFrame::Data`（0x00 前缀）
struct GenAiToResponsesSseStream {
    upstream_body: HttpBody,
    translator: GenAiToResponsesTranslator,
    pending: VecDeque<u8>,
    max_chunk_bytes: usize,
    eof_flushed: bool,
    state: Arc<BridgeState>,
    auth_scope: String,
    expanded_input: Vec<Value>,
    saved_instructions: Option<Value>,
    saved_tools: Option<Value>,
}

impl GenAiToResponsesSseStream {
    fn pop_encoded_chunk(&mut self) -> Option<Vec<u8>> {
        if self.pending.is_empty() {
            return None;
        }
        let count = self.pending.len().min(self.max_chunk_bytes);
        let mut frame = Vec::with_capacity(1 + count);
        // `HttpFrame::Data` 在插件线协议中的帧标记为 0
        frame.push(0);
        frame.extend(self.pending.drain(..count));
        Some(frame)
    }

    fn record_and_enqueue(&mut self, events: &[Value]) {
        for event in events {
            if let Some((id, output)) = extract_completed_turn(event) {
                self.state.continuations.save(
                    &self.auth_scope,
                    id,
                    self.expanded_input.clone(),
                    output,
                    self.saved_instructions.clone(),
                    self.saved_tools.clone(),
                );
            }
        }
        let bytes = encode_responses_sse_events(events);
        self.pending.extend(bytes);
    }

    fn enqueue_stream_error(&mut self, message: &str) {
        let error_event = serde_json::json!({
            "type": "error",
            "error": {
                "type": "server_error",
                "code": "protocol_error",
                "message": message,
                "param": Value::Null,
            }
        });
        let bytes = encode_responses_sse_events(&[error_event]);
        self.pending.extend(bytes);
    }
}

impl PullResponseStream for GenAiToResponsesSseStream {
    fn next(&mut self) -> PullResponseFuture<'_> {
        Box::pin(async move {
            loop {
                if let Some(chunk) = self.pop_encoded_chunk() {
                    return Some(Ok(chunk));
                }
                if self.eof_flushed {
                    return None;
                }
                match self.upstream_body.read().await {
                    Ok(Some(HttpFrame::Data(bytes))) => {
                        match self.translator.push_sse_chunk(&bytes) {
                            Ok(events) => self.record_and_enqueue(&events),
                            Err(message) => {
                                let _ = self.upstream_body.close().await;
                                self.eof_flushed = true;
                                self.enqueue_stream_error(&message);
                            }
                        }
                    }
                    Ok(Some(HttpFrame::Trailers(_))) => {}
                    Ok(None) => {
                        self.eof_flushed = true;
                        match self.translator.finish() {
                            Ok(events) => self.record_and_enqueue(&events),
                            Err(message) => self.enqueue_stream_error(&message),
                        }
                    }
                    Err(fault) => {
                        self.eof_flushed = true;
                        return Some(Err(fault));
                    }
                }
            }
        })
    }
}

/// 构造调用内部 GenAI 端点所需的请求头（保留认证与来源 IP/UA 观测头，不向上游泄露额外会话头）
///
/// 账号粘性亲和与 Google Prompt Cache 均由 GenAI 正文中的 `sessionId` 字段承载，
/// 避免向 Google Cloud Code 透传非原生 `X-Http-Session-Id` 头；
/// 同时通过 `x-real-ip` + 逐跳声明 `connection: x-real-ip` 让宿主 `request_client_context`
/// 准确记录来源 IP（用于并发明细与用量明细），且被宿主 `passthrough_request_headers` 剥离，不向上游泄露
#[must_use]
pub fn build_genai_dispatch_headers(
    incoming: &[MiddlewareHeader],
    client_ip: Option<&str>,
) -> Vec<MiddlewareHeader> {
    let mut headers = Vec::new();
    for header in incoming {
        if header.name.eq_ignore_ascii_case("authorization")
            || header.name.eq_ignore_ascii_case("x-goog-api-key")
            || header.name.eq_ignore_ascii_case("user-agent")
        {
            headers.push(header.clone());
        }
    }
    if let Some(ip) = client_ip.map(str::trim).filter(|ip| !ip.is_empty()) {
        headers.push(MiddlewareHeader {
            name: "x-real-ip".to_owned(),
            value: ip.as_bytes().to_vec(),
        });
        headers.push(MiddlewareHeader {
            name: "connection".to_owned(),
            value: b"x-real-ip".to_vec(),
        });
    }
    headers.push(MiddlewareHeader {
        name: "content-type".to_owned(),
        value: b"application/json".to_vec(),
    });
    headers.push(MiddlewareHeader {
        name: "accept".to_owned(),
        value: b"text/event-stream".to_vec(),
    });
    headers
}

fn json_error_response(status: u16, kind: &str, code: &str, message: &str) -> BridgeHttpResponse {
    let mut resp = HttpResponse::new(
        status,
        HttpBody::from_bytes(openai_error_json(kind, code, message)),
    );
    resp.headers = vec![MiddlewareHeader {
        name: "content-type".to_owned(),
        value: b"application/json".to_vec(),
    }];
    resp.into()
}

fn split_uri(uri: &str) -> (&str, Option<&str>) {
    match uri.split_once('?') {
        Some((path, query)) => (path, Some(query)),
        None => (uri, None),
    }
}

fn has_client_version(query: Option<&str>) -> bool {
    let Some(query) = query else {
        return false;
    };
    url::form_urlencoded::parse(query.as_bytes())
        .any(|(key, value)| key == "client_version" && !value.trim().is_empty())
}

fn is_websocket_upgrade(headers: &[MiddlewareHeader]) -> bool {
    headers.iter().any(|header| {
        header.name.eq_ignore_ascii_case("upgrade")
            && std::str::from_utf8(&header.value)
                .is_ok_and(|value| value.trim().eq_ignore_ascii_case("websocket"))
    })
}

fn max_body_bytes(settings: &Value) -> usize {
    settings
        .get("responses_max_decompressed_body_bytes")
        .and_then(Value::as_u64)
        .and_then(|limit| usize::try_from(limit).ok())
        .filter(|&limit| limit > 0)
        .unwrap_or(DEFAULT_MAX_BODY_BYTES)
}
