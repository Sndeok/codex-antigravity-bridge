use std::sync::Arc;

use gateway_plugin_sdk::{
    PluginFault,
    call::middleware::{MiddlewareHeader, http::Version},
    client::{
        HostClient, HttpBody, HttpFrame, HttpRequest, WebSocketKind, WebSocketMessage,
        WebSocketSender, WebSocketSession,
    },
};
use gateway_protocol::openai::sse::SseEventDecoder;
use serde_json::{Map, Value, json};

use crate::{
    bridge::{BridgeState, build_genai_dispatch_headers},
    catalog::{
        ModelResolution, auth_scope_key, collect_body, extract_auth_headers,
        extract_reasoning_effort,
    },
    continuation::{expand_continuation, extract_completed_turn, normalize_input_items},
    translate::{
        GenAiToResponsesTranslator, derive_upstream_session_id, extract_codex_session_id,
        genai_error_to_openai_json, responses_to_genai_request,
    },
};

/// 处理升级后的 Codex Responses WebSocket 会话
///
/// - Antigravity / GenAI 模型：支持 `generate: false` 本地 prewarm 应答、`previous_response_id` 历史展开、
///   思考档位变体路由、会话粘性与 Prompt Cache `sessionId`，以及流式调用内部原生 GenAI 端点并实时回传 Responses JSON 文本帧
/// - OpenAI / xAI 原生模型：通过内部 `POST /v1/responses` HTTP SSE 转发并逐帧回写到 WebSocket
pub async fn serve_responses_websocket(
    state: Arc<BridgeState>,
    host: HostClient,
    handshake_headers: Vec<MiddlewareHeader>,
    client_ip: Option<String>,
    timeout_ms: Option<u64>,
    mut session: WebSocketSession,
) -> Result<(), PluginFault> {
    let auth_headers = extract_auth_headers(&handshake_headers);
    let auth_scope = auth_scope_key(&handshake_headers);
    let connection_fallback_session = format!("ws_{}", uuid::Uuid::new_v4().simple());
    let sender = session.sender.clone();

    while let Some(message) = session.receive().await? {
        match message.kind {
            WebSocketKind::Text => {
                let bytes = message.payload.collect().await?;
                let Ok(text) = std::str::from_utf8(&bytes) else {
                    send_ws_error(
                        &sender,
                        400,
                        "invalid_request_error",
                        "invalid_json",
                        "WebSocket text frame must be valid UTF-8.",
                    )
                    .await?;
                    continue;
                };
                handle_ws_text_frame(
                    &state,
                    &host,
                    &handshake_headers,
                    &auth_headers,
                    &auth_scope,
                    &connection_fallback_session,
                    client_ip.as_deref(),
                    timeout_ms,
                    &sender,
                    text,
                )
                .await?;
            }
            WebSocketKind::Binary => {
                let mut payload = message.payload;
                let _ = payload.close().await;
                send_ws_error(
                    &sender,
                    400,
                    "invalid_request_error",
                    "invalid_request_error",
                    "Responses WebSocket accepts text frames only.",
                )
                .await?;
            }
            WebSocketKind::Close { .. } => {
                let mut payload = message.payload;
                let _ = payload.close().await;
                break;
            }
            WebSocketKind::Ping | WebSocketKind::Pong => {
                let mut payload = message.payload;
                let _ = payload.close().await;
            }
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_ws_text_frame(
    state: &Arc<BridgeState>,
    host: &HostClient,
    handshake_headers: &[MiddlewareHeader],
    auth_headers: &[MiddlewareHeader],
    auth_scope: &str,
    connection_fallback_session: &str,
    client_ip: Option<&str>,
    timeout_ms: Option<u64>,
    sender: &WebSocketSender,
    text: &str,
) -> Result<(), PluginFault> {
    let Ok(Value::Object(mut body)) = serde_json::from_str::<Value>(text) else {
        return send_ws_error(
            sender,
            400,
            "invalid_request_error",
            "invalid_json",
            "response.create frame must be a valid JSON object.",
        )
        .await;
    };

    match body.shift_remove("type") {
        Some(Value::String(kind)) if kind == "response.create" => {}
        _ => {
            return send_ws_error(
                sender,
                400,
                "invalid_request_error",
                "invalid_value",
                "Unsupported Responses WebSocket message type.",
            )
            .await;
        }
    }

    let Some(model) = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .map(str::to_owned)
    else {
        return send_ws_error(
            sender,
            400,
            "invalid_request_error",
            "missing_required_parameter",
            "Required parameter `model` is missing.",
        )
        .await;
    };

    let effort = extract_reasoning_effort(&body);
    match state
        .catalog
        .resolve_model_target(
            host,
            &state.config,
            auth_scope,
            auth_headers,
            &model,
            effort.as_deref(),
        )
        .await
    {
        ModelResolution::BridgeToGenAi {
            dispatch_model,
            thinking_level,
        } => {
            handle_ws_genai_turn(
                state,
                host,
                handshake_headers,
                auth_scope,
                connection_fallback_session,
                client_ip,
                timeout_ms,
                sender,
                model,
                dispatch_model,
                thinking_level,
                body,
            )
            .await
        }
        ModelResolution::UnsupportedReasoningEffort {
            requested,
            available,
        } => {
            send_ws_error(
                sender,
                400,
                "invalid_request_error",
                "unsupported_reasoning_effort",
                &format!(
                    "This Antigravity model has no accessible variant for reasoning effort `{requested}`. Available levels: {}.",
                    available.join(", ")
                ),
            )
            .await
        }
        ModelResolution::NativeResponses | ModelResolution::Passthrough => {
            handle_ws_native_forward(host, handshake_headers, client_ip, timeout_ms, sender, body)
                .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_ws_genai_turn(
    state: &Arc<BridgeState>,
    host: &HostClient,
    handshake_headers: &[MiddlewareHeader],
    auth_scope: &str,
    connection_fallback_session: &str,
    client_ip: Option<&str>,
    timeout_ms: Option<u64>,
    sender: &WebSocketSender,
    requested_model: String,
    dispatch_model: String,
    thinking_level: Option<String>,
    mut body: Map<String, Value>,
) -> Result<(), PluginFault> {
    // 处理 Codex WebSocket 的 prewarm 帧（`generate: false`）
    if body.get("generate") == Some(&Value::Bool(false)) {
        let response_id = format!("resp_{}", uuid::Uuid::new_v4().simple());
        let input_items = normalize_input_items(body.get("input"));
        state.continuations.save(
            auth_scope,
            response_id.clone(),
            input_items,
            Vec::new(),
            body.get("instructions").cloned(),
            body.get("tools").cloned(),
        );
        let response_obj = json!({
            "id": response_id,
            "object": "response",
            "status": "completed",
            "model": requested_model,
            "output": [],
            "usage": {
                "input_tokens": 0,
                "output_tokens": 0,
                "total_tokens": 0,
            }
        });
        send_ws_json(
            sender,
            &json!({"type": "response.created", "response": response_obj}),
        )
        .await?;
        send_ws_json(
            sender,
            &json!({"type": "response.completed", "response": response_obj}),
        )
        .await?;
        return Ok(());
    }

    body.insert("stream".to_owned(), Value::Bool(true));
    let expanded_input = match expand_continuation(&state.continuations, auth_scope, &mut body) {
        Ok(items) => items,
        Err(_) => {
            return send_ws_error(
                sender,
                400,
                "invalid_request_error",
                "previous_response_not_found",
                "The requested previous_response_id was not found in the Antigravity bridge session cache.",
            )
            .await;
        }
    };

    let saved_instructions = body.get("instructions").cloned();
    let saved_tools = body.get("tools").cloned();

    let logical_session_id = extract_codex_session_id(&body, handshake_headers, true)
        .unwrap_or_else(|| connection_fallback_session.to_owned());
    let upstream_session_id =
        derive_upstream_session_id(auth_scope, &dispatch_model, &logical_session_id);

    let genai_request = match responses_to_genai_request(
        &body,
        thinking_level.as_deref(),
        Some(&upstream_session_id),
        state.config.system_instruction_mode,
    ) {
        Ok(payload) => payload,
        Err(message) => {
            return send_ws_error(
                sender,
                400,
                "invalid_request_error",
                "invalid_request_error",
                &message,
            )
            .await;
        }
    };
    let genai_bytes = serde_json::to_vec(&genai_request).unwrap_or_default();

    let mut upstream = host
        .dispatch_http(HttpRequest {
            settings: Value::Null,
            method: "POST".to_owned(),
            uri: format!("/v1beta/models/{dispatch_model}:streamGenerateContent?alt=sse"),
            version: Version::Http11,
            headers: build_genai_dispatch_headers(handshake_headers, client_ip),
            timeout_ms,
            body: HttpBody::from_bytes(genai_bytes),
        })
        .await?;

    if !(200..300).contains(&upstream.status) {
        let error_bytes = collect_body(&mut upstream.body, 2 * 1024 * 1024)
            .await
            .unwrap_or_default();
        let translated = genai_error_to_openai_json(upstream.status, &error_bytes);
        let parsed: Value = serde_json::from_slice(&translated).unwrap_or_else(|_| json!({}));
        let error_obj = parsed.get("error").cloned().unwrap_or_else(|| json!({}));
        return send_ws_json(
            sender,
            &json!({
                "type": "error",
                "status": upstream.status,
                "error": error_obj,
            }),
        )
        .await;
    }

    let mut translator = GenAiToResponsesTranslator::new(requested_model, &body);
    while let Some(frame) = upstream.body.read().await? {
        if let HttpFrame::Data(chunk) = frame {
            match translator.push_sse_chunk(&chunk) {
                Ok(events) => {
                    for event in events {
                        if let Some((id, output)) = extract_completed_turn(&event) {
                            state.continuations.save(
                                auth_scope,
                                id,
                                expanded_input.clone(),
                                output,
                                saved_instructions.clone(),
                                saved_tools.clone(),
                            );
                        }
                        send_ws_json(sender, &event).await?;
                    }
                }
                Err(message) => {
                    let _ = upstream.body.close().await;
                    return send_ws_error(sender, 502, "server_error", "protocol_error", &message)
                        .await;
                }
            }
        }
    }

    match translator.finish() {
        Ok(events) => {
            for event in events {
                if let Some((id, output)) = extract_completed_turn(&event) {
                    state.continuations.save(
                        auth_scope,
                        id,
                        expanded_input.clone(),
                        output,
                        saved_instructions.clone(),
                        saved_tools.clone(),
                    );
                }
                send_ws_json(sender, &event).await?;
            }
        }
        Err(message) => {
            send_ws_error(sender, 502, "server_error", "incomplete_stream", &message).await?;
        }
    }
    Ok(())
}

async fn handle_ws_native_forward(
    host: &HostClient,
    handshake_headers: &[MiddlewareHeader],
    client_ip: Option<&str>,
    timeout_ms: Option<u64>,
    sender: &WebSocketSender,
    mut body: Map<String, Value>,
) -> Result<(), PluginFault> {
    body.insert("stream".to_owned(), Value::Bool(true));
    let payload = serde_json::to_vec(&body).unwrap_or_default();
    let mut headers = Vec::new();
    for header in handshake_headers {
        let name = header.name.to_ascii_lowercase();
        if matches!(
            name.as_str(),
            "authorization"
                | "user-agent"
                | "openai-beta"
                | "originator"
                | "session-id"
                | "session_id"
                | "x-session-id"
                | "x-codex-turn-metadata"
                | "x-codex-turn-state"
                | "x-openai-internal-codex-responses-lite"
                | "x-openai-subagent"
        ) {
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

    let mut upstream = host
        .dispatch_http(HttpRequest {
            settings: Value::Null,
            method: "POST".to_owned(),
            uri: "/v1/responses".to_owned(),
            version: Version::Http11,
            headers,
            timeout_ms,
            body: HttpBody::from_bytes(payload),
        })
        .await?;

    if !(200..300).contains(&upstream.status) {
        let error_bytes = collect_body(&mut upstream.body, 2 * 1024 * 1024)
            .await
            .unwrap_or_default();
        let parsed: Value = serde_json::from_slice(&error_bytes).unwrap_or_else(|_| {
            json!({
                "error": {
                    "type": "server_error",
                    "code": "upstream_error",
                    "message": format!("Upstream Responses request failed with HTTP {}.", upstream.status),
                    "param": Value::Null,
                }
            })
        });
        let error_obj = parsed.get("error").cloned().unwrap_or(parsed);
        return send_ws_json(
            sender,
            &json!({
                "type": "error",
                "status": upstream.status,
                "error": error_obj,
            }),
        )
        .await;
    }

    let mut decoder = SseEventDecoder::default();
    while let Some(frame) = upstream.body.read().await? {
        if let HttpFrame::Data(chunk) = frame
            && let Ok(events) = decoder.push(&chunk)
        {
            for event in events {
                let data = event.data.trim();
                if data.is_empty() || data == "[DONE]" {
                    continue;
                }
                sender
                    .send(WebSocketMessage::new(
                        WebSocketKind::Text,
                        data.as_bytes().to_vec(),
                    ))
                    .await?;
            }
        }
    }
    if let Ok(events) = decoder.finish() {
        for event in events {
            let data = event.data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            sender
                .send(WebSocketMessage::new(
                    WebSocketKind::Text,
                    data.as_bytes().to_vec(),
                ))
                .await?;
        }
    }
    Ok(())
}

async fn send_ws_json(sender: &WebSocketSender, value: &Value) -> Result<(), PluginFault> {
    let bytes = serde_json::to_vec(value).unwrap_or_default();
    sender
        .send(WebSocketMessage::new(WebSocketKind::Text, bytes))
        .await
}

async fn send_ws_error(
    sender: &WebSocketSender,
    status: u16,
    kind: &str,
    code: &str,
    message: &str,
) -> Result<(), PluginFault> {
    send_ws_json(
        sender,
        &json!({
            "type": "error",
            "status": status,
            "error": {
                "type": kind,
                "code": code,
                "message": message,
                "param": Value::Null,
            }
        }),
    )
    .await
}
