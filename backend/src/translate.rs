use std::{borrow::Cow, io::Read};

use gateway_plugin_sdk::call::middleware::MiddlewareHeader;
use gateway_protocol::{
    anthropic::{
        MessagesModelCapabilities, MessagesToResponsesStream, responses_to_messages_request,
    },
    genai::{GenAiToMessagesStream, messages_to_genai_request},
    openai::sse::{SseEventDecoder, encode_sse_event},
};
use serde_json::{Map, Value, json};

/// 解压请求体上限默认 32 MiB（若宿主快照提供了 `responses_max_decompressed_body_bytes` 则优先采用）
pub const DEFAULT_MAX_BODY_BYTES: usize = 32 * 1024 * 1024;

#[derive(Debug)]
pub enum DecompressError {
    TooLarge(usize),
    Unsupported(String),
    Malformed,
}

/// 按 `Content-Encoding` 有界解压请求体（支持 identity / gzip / deflate / zstd，纯 Rust 实现）
pub fn decompress_body<'a>(
    body: &'a [u8],
    headers: &[MiddlewareHeader],
    max_bytes: usize,
) -> Result<Cow<'a, [u8]>, DecompressError> {
    let mut encodings = Vec::new();
    for header in headers {
        if header.name.eq_ignore_ascii_case("content-encoding") {
            let value = std::str::from_utf8(&header.value)
                .map_err(|_| DecompressError::Malformed)?
                .trim();
            if !value.is_empty() {
                encodings.push(value.to_ascii_lowercase());
            }
        }
    }
    let encoding = encodings.join(",");
    match encoding.as_str() {
        "" | "identity" => {
            if body.len() > max_bytes {
                return Err(DecompressError::TooLarge(max_bytes));
            }
            Ok(Cow::Borrowed(body))
        }
        "gzip" => {
            let decoder = flate2::read::MultiGzDecoder::new(body);
            read_bounded(decoder, max_bytes).map(Cow::Owned)
        }
        "deflate" => {
            let decoder = flate2::read::ZlibDecoder::new(body);
            read_bounded(decoder, max_bytes).map(Cow::Owned)
        }
        "zstd" => {
            let decoder = ruzstd::decoding::StreamingDecoder::new(body)
                .map_err(|_| DecompressError::Malformed)?;
            read_bounded(decoder, max_bytes).map(Cow::Owned)
        }
        other => Err(DecompressError::Unsupported(other.to_owned())),
    }
}

fn read_bounded<R: Read>(mut reader: R, max_bytes: usize) -> Result<Vec<u8>, DecompressError> {
    let mut decoded = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let remaining = max_bytes - decoded.len();
        let limit = chunk.len().min(remaining.saturating_add(1));
        let read = reader
            .read(&mut chunk[..limit])
            .map_err(|_| DecompressError::Malformed)?;
        if read == 0 {
            return Ok(decoded);
        }
        if read > remaining {
            return Err(DecompressError::TooLarge(max_bytes));
        }
        decoded.extend_from_slice(&chunk[..read]);
    }
}

use crate::config::SystemInstructionMode;

/// 将 OpenAI Responses 请求体转换为原生 GenAI `generateContent` 请求体
///
/// 复用 `codex-proxy-rs` v3.55.3 的共享转换路径：`Responses → Messages → GenAI`，
/// 并补齐原生 GenAI 所需的：
/// 1. `generationConfig.thinkingConfig.thinkingLevel`（让网关记录推理强度并原生完成分组模型路由，且不与 `thinkingBudget` 冲突）
/// 2. `sessionId`（让宿主完成账号粘性亲和并让 Google Cloud Code 上游稳定命中服务端 Prompt Cache）
/// 3. 按 `system_instruction_mode` 处理客户端 `systemInstruction`（默认 `Strip`，避免 v3.57+ 拼接 Codex 系统提示词触发 Google 上游 429）
pub fn responses_to_genai_request(
    original: &Map<String, Value>,
    thinking_level: Option<&str>,
    session_id: Option<&str>,
    system_instruction_mode: SystemInstructionMode,
) -> Result<Map<String, Value>, String> {
    let mut messages = responses_to_messages_request(
        original,
        &MessagesModelCapabilities {
            hosted_web_search: Some(false),
            ..Default::default()
        },
    )
    .map_err(|error| error.to_string())?;

    // Messages 的必填输出上限不能成为 GenAI 的隐式默认值（对齐 v3.55.3 translation.rs）
    if !original.contains_key("max_output_tokens") {
        messages.remove("max_tokens");
    }

    let mut genai = messages_to_genai_request(&messages).map_err(|error| error.to_string())?;

    match system_instruction_mode {
        SystemInstructionMode::Strip => {
            genai.remove("systemInstruction");
            genai.remove("system_instruction");
        }
        SystemInstructionMode::MoveToUser => {
            let removed = genai
                .remove("systemInstruction")
                .or_else(|| genai.remove("system_instruction"));
            if let Some(system_value) = removed {
                prepend_system_instruction_to_contents(&mut genai, &system_value);
            }
        }
        SystemInstructionMode::Preserve => {}
    }

    if let Some(level) = thinking_level
        .map(str::trim)
        .filter(|level| !level.is_empty())
    {
        let generation = genai
            .entry("generationConfig".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(gen_obj) = generation.as_object_mut() {
            let normalized = level.to_ascii_uppercase();
            let thinking_cfg = if normalized == "NONE" {
                json!({ "thinkingLevel": "NONE" })
            } else {
                json!({
                    "thinkingLevel": normalized,
                    "includeThoughts": true,
                })
            };
            gen_obj.insert("thinkingConfig".to_owned(), thinking_cfg);
        }
    }

    if let Some(sid) = session_id.map(str::trim).filter(|sid| !sid.is_empty()) {
        genai.insert("sessionId".to_owned(), Value::String(sid.to_owned()));
    }

    Ok(genai)
}

fn prepend_system_instruction_to_contents(genai: &mut Map<String, Value>, system: &Value) {
    let texts: Vec<&str> = system
        .get("parts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .collect();
    if texts.is_empty() {
        return;
    }
    let merged = format!("[System Instructions]\n{}\n", texts.join("\n\n"));
    let prefix_part = json!({ "text": merged });

    let contents = genai
        .entry("contents".to_owned())
        .or_insert_with(|| Value::Array(Vec::new()));
    let Some(items) = contents.as_array_mut() else {
        return;
    };
    if let Some(first_user) = items.first_mut().filter(|item| {
        item.get("role")
            .and_then(Value::as_str)
            .is_some_and(|role| role == "user")
    }) && let Some(parts) = first_user.get_mut("parts").and_then(Value::as_array_mut)
    {
        parts.insert(0, prefix_part);
        return;
    }
    items.insert(0, json!({ "role": "user", "parts": [prefix_part] }));
}

/// 从 Codex Responses 请求体与请求头中提取稳定的会话标识（用于账号粘性亲和与 Prompt Cache 命中）
///
/// 对齐 `codex-proxy-rs` 的 `codex_account_session_id`、`responses/request.rs` 与 `prompt_cache_key`
#[must_use]
pub fn extract_codex_session_id(
    body: &Map<String, Value>,
    headers: &[MiddlewareHeader],
    websocket_frame: bool,
) -> Option<String> {
    let mut context = Map::new();
    if websocket_frame {
        context.insert(
            gateway_protocol::openai::WEBSOCKET_FRAME_CONTEXT_KEY.to_owned(),
            Value::Bool(true),
        );
    }
    if let Some(turn_meta) = find_header_str(headers, &["x-codex-turn-metadata"]) {
        context.insert("turn_metadata".to_owned(), Value::String(turn_meta));
    }
    if let Some(session_id) = find_header_str(
        headers,
        &[
            "session-id",
            "session_id",
            "x-session-id",
            "x-http-session-id",
        ],
    ) {
        context.insert("session_id".to_owned(), Value::String(session_id));
    }
    if let Some(conversation_id) = find_header_str(headers, &["conversation-id", "conversation_id"])
    {
        context.insert("conversation_id".to_owned(), Value::String(conversation_id));
    }

    gateway_protocol::openai::codex_account_session_id(body, &context)
        .or_else(|| non_empty_body_str(body, "prompt_cache_key"))
        .or_else(|| non_empty_body_str(body, "conversation_id"))
        .or_else(|| find_header_str(headers, &["conversation-id", "conversation_id"]))
        .map(|value| value.trim().to_owned())
        .filter(|value| {
            !value.is_empty() && value.len() <= 1024 && !value.chars().any(char::is_control)
        })
}

/// 生成符合 Antigravity（Cloud Code）格式的 FNV-1a 64 位有符号十进制 `sessionId`
///
/// 按认证范围、模型和逻辑会话 ID 隔离，确保同会话多轮稳定命中服务端缓存且不跨租户串扰
#[must_use]
pub fn derive_upstream_session_id(auth_scope: &str, model: &str, session_id: &str) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for part in [auth_scope, model, session_id] {
        for &byte in &(part.len() as u64).to_be_bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
        for &byte in part.as_bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    (hash as i64).to_string()
}

fn find_header_str(headers: &[MiddlewareHeader], names: &[&str]) -> Option<String> {
    for &name in names {
        if let Some(value) = headers.iter().find_map(|header| {
            header
                .name
                .eq_ignore_ascii_case(name)
                .then(|| std::str::from_utf8(&header.value).ok())
                .flatten()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(str::to_owned)
        }) {
            return Some(value);
        }
    }
    None
}

fn non_empty_body_str(body: &Map<String, Value>, key: &str) -> Option<String> {
    body.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

/// 将 GenAI SSE 字节流实时翻译为 OpenAI Responses JSON 事件序列
pub struct GenAiToResponsesTranslator {
    sse: SseEventDecoder,
    genai: GenAiToMessagesStream,
    responses: MessagesToResponsesStream,
    finished: bool,
}

impl GenAiToResponsesTranslator {
    #[must_use]
    pub fn new(model: impl Into<String>, original_request: &Map<String, Value>) -> Self {
        Self {
            sse: SseEventDecoder::default(),
            genai: GenAiToMessagesStream::new(model),
            responses: MessagesToResponsesStream::new(original_request),
            finished: false,
        }
    }

    /// 消费一块上游 GenAI SSE 原始字节，返回产生的 Responses JSON 事件列表
    pub fn push_sse_chunk(&mut self, chunk: &[u8]) -> Result<Vec<Value>, String> {
        let events = self.sse.push(chunk).map_err(|error| error.to_string())?;
        self.process_sse_events(events)
    }

    /// 上游流 EOF 时刷新末尾未分隔的 SSE 帧并产出 `response.completed` 等终态事件
    pub fn finish(&mut self) -> Result<Vec<Value>, String> {
        if self.finished {
            return Ok(Vec::new());
        }
        self.finished = true;
        let tail = self.sse.finish().map_err(|error| error.to_string())?;
        let mut out = self.process_sse_events(tail)?;
        let final_messages = self.genai.finish().map_err(|error| error.to_string())?;
        out.extend(self.push_messages_events(final_messages)?);
        Ok(out)
    }

    fn process_sse_events(
        &mut self,
        sse_events: Vec<gateway_protocol::openai::sse::SseEvent>,
    ) -> Result<Vec<Value>, String> {
        let mut out = Vec::new();
        for sse_event in sse_events {
            let data = sse_event.data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let value: Value = serde_json::from_str(data)
                .map_err(|error| format!("invalid GenAI SSE JSON frame: {error}"))?;
            // 若上游流内直接返回 GenAI error 对象，则转为 Responses error 事件
            if let Some(error_obj) = value.get("error").and_then(Value::as_object) {
                let message = error_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Upstream GenAI stream error.");
                let code = error_obj
                    .get("status")
                    .and_then(Value::as_str)
                    .map(genai_status_to_openai_code)
                    .unwrap_or("server_error");
                out.push(json!({
                    "type": "error",
                    "error": {
                        "type": "server_error",
                        "code": code,
                        "message": message,
                        "param": Value::Null,
                    }
                }));
                self.finished = true;
                return Ok(out);
            }
            let messages = self.genai.push(&value).map_err(|error| error.to_string())?;
            out.extend(self.push_messages_events(messages)?);
        }
        Ok(out)
    }

    fn push_messages_events(&mut self, events: Vec<Value>) -> Result<Vec<Value>, String> {
        let mut out = Vec::new();
        for event in events {
            let translated = self
                .responses
                .push(&event)
                .map_err(|error| error.to_string())?;
            out.extend(translated);
        }
        Ok(out)
    }
}

/// 将 Responses JSON 事件编码为标准 SSE 帧字节（`event: <type>\ndata: <json>\n\n`）
pub fn encode_responses_sse_events(events: &[Value]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for event in events {
        let event_type = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("message");
        let data = event.to_string();
        let frame = encode_sse_event(event_type, &data);
        bytes.extend_from_slice(frame.as_bytes());
    }
    bytes
}

/// 构造 OpenAI 风格错误 JSON 字节
#[must_use]
pub fn openai_error_json(kind: &str, code: &str, message: &str) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "error": {
            "message": message,
            "type": kind,
            "param": Value::Null,
            "code": code,
        }
    }))
    .unwrap_or_else(|_| {
        b"{\"error\":{\"message\":\"Internal error\",\"type\":\"server_error\",\"param\":null,\"code\":\"internal_error\"}}".to_vec()
    })
}

/// 将网关 GenAI 端点返回的非 2xx 错误体转换为 OpenAI Responses 错误 JSON
#[must_use]
pub fn genai_error_to_openai_json(status: u16, body: &[u8]) -> Vec<u8> {
    let parsed: Option<Value> = serde_json::from_slice(body).ok();
    let error_obj = parsed
        .as_ref()
        .and_then(|value| value.get("error"))
        .and_then(Value::as_object);

    let message = error_obj
        .and_then(|obj| obj.get("message"))
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Upstream GenAI request failed with HTTP {status}."));

    let genai_status = error_obj
        .and_then(|obj| obj.get("status"))
        .and_then(Value::as_str);

    let (kind, code) = match status {
        400 => ("invalid_request_error", "invalid_request_error"),
        401 => ("authentication_error", "invalid_api_key"),
        403 => ("permission_error", "permission_denied"),
        404 => ("invalid_request_error", "model_not_found"),
        413 => ("invalid_request_error", "request_too_large"),
        429 => ("rate_limit_error", "rate_limit_exceeded"),
        503 => ("server_error", "service_unavailable"),
        _ => (
            "server_error",
            genai_status
                .map(genai_status_to_openai_code)
                .unwrap_or("server_error"),
        ),
    };
    openai_error_json(kind, code, &message)
}

fn genai_status_to_openai_code(status: &str) -> &'static str {
    match status {
        "INVALID_ARGUMENT" => "invalid_request_error",
        "UNAUTHENTICATED" => "invalid_api_key",
        "PERMISSION_DENIED" => "permission_denied",
        "NOT_FOUND" => "model_not_found",
        "RESOURCE_EXHAUSTED" => "rate_limit_exceeded",
        "UNAVAILABLE" => "service_unavailable",
        "DEADLINE_EXCEEDED" => "timeout",
        _ => "server_error",
    }
}
