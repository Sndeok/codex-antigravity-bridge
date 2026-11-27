use std::{collections::BTreeSet, io::Write, time::Instant};

use codex_antigravity_bridge::{
    PLUGIN_ID,
    catalog::{
        KeyModelSnapshot, ModelResolution, discover_reasoning_variants, merge_codex_catalog,
        parse_genai_model_list, resolve_from_snapshot,
    },
    config::{BridgeConfig, SystemInstructionMode},
    continuation::{ContinuationStore, expand_continuation, extract_completed_turn},
    manifest, plugin,
    translate::{
        DecompressError, GenAiToResponsesTranslator, decompress_body, derive_upstream_session_id,
        encode_responses_sse_events, extract_codex_session_id, genai_error_to_openai_json,
        responses_to_genai_request,
    },
};
use flate2::{Compression, write::GzEncoder};
use gateway_plugin_sdk::call::middleware::MiddlewareHeader;
use serde_json::{Value, json};

#[test]
fn manifest_and_plugin_builder_validate_cleanly() {
    let parsed = manifest().expect("plugin.json should pass author validation");
    assert_eq!(parsed.plugin_id().unwrap(), PLUGIN_ID);
    plugin(BridgeConfig::default()).expect("PluginBuilder should accept middleware declaration");
}

#[test]
fn translates_responses_request_to_genai_with_thinking_level_and_session_id() {
    let request = json!({
        "model": "gemini-4-neon",
        "instructions": "You are a helpful coding assistant.",
        "reasoning": { "effort": "high" },
        "input": [
            {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "Say hi"}]
            }
        ],
        "tools": [
            {
                "type": "function",
                "name": "read_file",
                "description": "Read a file",
                "parameters": {
                    "type": "object",
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                }
            }
        ],
        "stream": true
    });
    let obj = request.as_object().unwrap();
    let sid = derive_upstream_session_id("scope_1", "gemini-4-neon", "sess_abc");

    // 1. 默认 Strip 模式：移除客户端 systemInstruction，兼容 v3.57+ Antigravity
    let genai =
        responses_to_genai_request(obj, Some("high"), Some(&sid), SystemInstructionMode::Strip)
            .expect("translation should succeed");
    assert!(genai.contains_key("contents"));
    assert!(
        !genai.contains_key("systemInstruction"),
        "Strip mode must remove systemInstruction so v3.57+ sends only the Antigravity platform prompt"
    );
    assert!(genai.contains_key("tools"));
    assert_eq!(
        genai.get("sessionId").and_then(Value::as_str),
        Some(sid.as_str())
    );
    // 验证 sessionId 为有符号 64 位十进制字符串（对齐 Antigravity 格式）
    assert!(sid.parse::<i64>().is_ok());

    let gen_cfg = genai.get("generationConfig").unwrap();
    assert!(
        gen_cfg.get("maxOutputTokens").is_none(),
        "max_output_tokens was omitted, so maxOutputTokens must not be injected"
    );
    let thinking = gen_cfg.get("thinkingConfig").unwrap();
    assert_eq!(thinking["thinkingLevel"], "HIGH");
    assert_eq!(thinking["includeThoughts"], true);
    assert!(
        thinking.get("thinkingBudget").is_none(),
        "thinkingBudget must not coexist with thinkingLevel"
    );

    // 2. MoveToUser 模式：移除 systemInstruction 并前插到首条 user 消息
    let moved = responses_to_genai_request(
        obj,
        Some("high"),
        Some(&sid),
        SystemInstructionMode::MoveToUser,
    )
    .expect("move_to_user translation should succeed");
    assert!(!moved.contains_key("systemInstruction"));
    let first_parts = moved["contents"][0]["parts"].as_array().unwrap();
    assert!(
        first_parts[0]["text"]
            .as_str()
            .is_some_and(|text| text.contains("You are a helpful coding assistant."))
    );
    assert_eq!(first_parts[1]["text"], "Say hi");

    // 3. Preserve 模式：保留 systemInstruction
    let preserved = responses_to_genai_request(
        obj,
        Some("high"),
        Some(&sid),
        SystemInstructionMode::Preserve,
    )
    .expect("preserve translation should succeed");
    assert!(preserved.contains_key("systemInstruction"));
}

#[test]
fn extracts_codex_session_id_from_headers_metadata_and_prompt_cache_key() {
    // 1. session-id（连字符形式，Codex HTTP 默认头）
    let body = json!({"model": "gemini-4-neon", "input": "hi"});
    let headers = vec![MiddlewareHeader {
        name: "session-id".to_owned(),
        value: b"sess-hyphen-1".to_vec(),
    }];
    assert_eq!(
        extract_codex_session_id(body.as_object().unwrap(), &headers, false).as_deref(),
        Some("sess-hyphen-1")
    );

    // 2. x-codex-turn-metadata JSON 头优先于普通 session-id
    let headers_meta = vec![
        MiddlewareHeader {
            name: "x-codex-turn-metadata".to_owned(),
            value: br#"{"session_id":"meta-sess-42","turn_id":"turn-1"}"#.to_vec(),
        },
        MiddlewareHeader {
            name: "session-id".to_owned(),
            value: b"fallback-sess".to_vec(),
        },
    ];
    assert_eq!(
        extract_codex_session_id(body.as_object().unwrap(), &headers_meta, false).as_deref(),
        Some("meta-sess-42")
    );

    // 3. 正文 prompt_cache_key 回退
    let cache_body = json!({
        "model": "gemini-4-neon",
        "prompt_cache_key": "cache-key-xyz",
        "input": "hi"
    });
    assert_eq!(
        extract_codex_session_id(cache_body.as_object().unwrap(), &[], false).as_deref(),
        Some("cache-key-xyz")
    );
}

#[test]
fn translates_genai_sse_stream_with_thinking_text_and_tool_call_to_responses() {
    let original = json!({
        "model": "gemini-4-neon",
        "input": "Inspect Cargo.toml",
        "stream": true
    });
    let mut translator =
        GenAiToResponsesTranslator::new("gemini-4-neon", original.as_object().unwrap());

    let chunk1 = concat!(
        "data: {\"responseId\":\"resp_ag_1\",\"modelVersion\":\"gemini-4-neon-high\",",
        "\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[",
        "{\"thought\":true,\"text\":\"Checking files\",\"thoughtSignature\":\"sig123\"}",
        "]}}]}\n\n"
    );
    let chunk2 = concat!(
        "data: {\"candidates\":[{\"index\":0,\"content\":{\"role\":\"model\",\"parts\":[",
        "{\"text\":\"Let me inspect it.\"},",
        "{\"functionCall\":{\"id\":\"call_1\",\"name\":\"read_file\",\"args\":{\"path\":\"Cargo.toml\"}}}",
        "]},\"finishReason\":\"STOP\"}],",
        "\"usageMetadata\":{\"promptTokenCount\":100,\"candidatesTokenCount\":25,\"cachedContentTokenCount\":80}}\n\n"
    );

    let mut all_events = Vec::new();
    all_events.extend(translator.push_sse_chunk(chunk1.as_bytes()).unwrap());
    all_events.extend(translator.push_sse_chunk(chunk2.as_bytes()).unwrap());
    all_events.extend(translator.finish().unwrap());

    let types: Vec<&str> = all_events
        .iter()
        .filter_map(|event| event.get("type").and_then(Value::as_str))
        .collect();
    assert!(types.contains(&"response.created"), "types: {types:?}");
    assert!(
        types.contains(&"response.output_text.delta"),
        "types: {types:?}"
    );
    assert!(types.contains(&"response.completed"), "types: {types:?}");

    let completed = all_events.last().unwrap();
    assert_eq!(
        completed["response"]["usage"]["input_tokens_details"]["cached_tokens"],
        80
    );
    let (resp_id, output) = extract_completed_turn(completed).expect("completed turn");
    assert_eq!(resp_id, "resp_ag_1");
    assert!(
        output
            .iter()
            .any(|item| item.get("type").and_then(Value::as_str) == Some("function_call")),
        "output should contain function_call: {output:?}"
    );

    let sse = String::from_utf8(encode_responses_sse_events(&all_events)).unwrap();
    assert!(sse.contains("event: response.completed\n"));
}

#[test]
fn merges_genai_models_with_discovered_reasoning_variants() {
    let genai_payload = json!({
        "models": [
            {
                "name": "models/gemini-4-neon",
                "displayName": "Gemini 4 Neon",
                "inputTokenLimit": 1048576,
                "supportedGenerationMethods": ["generateContent", "streamGenerateContent"]
            },
            {
                "name": "models/gemini-4-neon-low",
                "displayName": "Gemini 4 Neon (Low)",
                "supportedGenerationMethods": ["streamGenerateContent"]
            },
            {
                "name": "models/gemini-4-neon-high",
                "displayName": "Gemini 4 Neon (High)",
                "supportedGenerationMethods": ["streamGenerateContent"]
            },
            {
                "name": "models/gpt-5",
                "displayName": "Duplicate Native",
                "supportedGenerationMethods": ["streamGenerateContent"]
            },
            {
                "name": "models/text-embedding-004",
                "displayName": "Embedding Only",
                "supportedGenerationMethods": ["embedContent"]
            }
        ]
    });
    let genai_models = parse_genai_model_list(&genai_payload);
    let genai_ids: BTreeSet<String> = genai_models.iter().map(|entry| entry.id.clone()).collect();
    let variants = discover_reasoning_variants(&genai_ids);

    let mut codex = json!({
        "models": [
            { "slug": "gpt-5", "display_name": "GPT-5" }
        ]
    });
    let config = BridgeConfig::default();
    merge_codex_catalog(&mut codex, &genai_models, &variants, &config);

    let models = codex["models"].as_array().unwrap();
    let neon = models
        .iter()
        .find(|item| item["slug"] == "gemini-4-neon")
        .expect("gemini-4-neon should be injected");
    assert_eq!(neon["context_window"], 1_048_576);
    assert_eq!(neon["default_reasoning_level"], "high");
    let efforts: Vec<&str> = neon["supported_reasoning_levels"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|lvl| lvl["effort"].as_str())
        .collect();
    assert_eq!(efforts, vec!["low", "high"]);
}

#[test]
fn routes_grouped_models_with_base_name_and_thinking_level() {
    let genai_ids: BTreeSet<String> = [
        "gemini-4-neon",
        "gemini-4-neon-low",
        "gemini-4-neon-high",
        "claude-opus-4-6-thinking",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let variants = discover_reasoning_variants(&genai_ids);
    let snapshot = KeyModelSnapshot {
        native_responses: BTreeSet::from(["gpt-5".to_owned()]),
        genai_models: Vec::new(),
        genai_ids,
        reasoning_variants: variants,
        fetched_at: Instant::now(),
    };
    let config = BridgeConfig::default();

    // 原生 OpenAI 模型始终走原生 Responses
    assert_eq!(
        resolve_from_snapshot(&snapshot, &config, "gpt-5", Some("high")),
        ModelResolution::NativeResponses
    );
    // 分组模型保留基础名并附带 thinkingLevel，让宿主记录 `gemini-4-neon -> gemini-4-neon-high` 及推理强度
    assert_eq!(
        resolve_from_snapshot(&snapshot, &config, "gemini-4-neon", Some("low")),
        ModelResolution::BridgeToGenAi {
            dispatch_model: "gemini-4-neon".to_owned(),
            thinking_level: Some("low".to_owned()),
        }
    );
    assert_eq!(
        resolve_from_snapshot(&snapshot, &config, "gemini-4-neon", Some("HIGH")),
        ModelResolution::BridgeToGenAi {
            dispatch_model: "gemini-4-neon".to_owned(),
            thinking_level: Some("high".to_owned()),
        }
    );
    // 未指定 effort 时落到默认档位（high 优先于 low）
    assert_eq!(
        resolve_from_snapshot(&snapshot, &config, "gemini-4-neon", None),
        ModelResolution::BridgeToGenAi {
            dispatch_model: "gemini-4-neon".to_owned(),
            thinking_level: Some("high".to_owned()),
        }
    );
    // 请求了当前 Key 不存在的档位时明确报错
    assert_eq!(
        resolve_from_snapshot(&snapshot, &config, "gemini-4-neon", Some("xhigh")),
        ModelResolution::UnsupportedReasoningEffort {
            requested: "xhigh".to_owned(),
            available: vec!["low".to_owned(), "high".to_owned()],
        }
    );
    // Claude 模型保留 thinkingBudget，不强制注入 thinkingLevel
    assert_eq!(
        resolve_from_snapshot(&snapshot, &config, "claude-opus-4-6-thinking", Some("high")),
        ModelResolution::BridgeToGenAi {
            dispatch_model: "claude-opus-4-6-thinking".to_owned(),
            thinking_level: None,
        }
    );
}

#[test]
fn expands_previous_response_id_for_multi_turn_continuation() {
    let store = ContinuationStore::default();
    store.save(
        "scope_a",
        "resp_1".to_owned(),
        vec![json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]})],
        vec![json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "hello"}]})],
        Some(json!("system prompt")),
        None,
    );

    let mut turn2 = json!({
        "model": "gemini-4-neon",
        "previous_response_id": "resp_1",
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "next"}]}]
    });
    let obj = turn2.as_object_mut().unwrap();
    let expanded = expand_continuation(&store, "scope_a", obj).expect("should expand");
    assert_eq!(expanded.len(), 3);
    assert!(!obj.contains_key("previous_response_id"));
    assert_eq!(obj["instructions"], "system prompt");

    let mut bad_scope = json!({
        "model": "gemini-4-neon",
        "previous_response_id": "resp_1",
        "input": "next"
    });
    assert!(expand_continuation(&store, "scope_b", bad_scope.as_object_mut().unwrap()).is_err());
}

/// 构造一个符合 RFC 8878 的单块 Raw Zstd 帧（不依赖 C libzstd）
fn build_raw_zstd_frame(payload: &[u8]) -> Vec<u8> {
    assert!(payload.len() <= 255);
    let mut frame = Vec::with_capacity(9 + payload.len());
    frame.extend_from_slice(&0xFD2F_B528_u32.to_le_bytes());
    frame.push(0x20);
    frame.push(payload.len() as u8);
    let block_header = ((payload.len() as u32) << 3) | 1;
    frame.extend_from_slice(&block_header.to_le_bytes()[..3]);
    frame.extend_from_slice(payload);
    frame
}

#[test]
fn decompresses_gzip_and_pure_rust_zstd_and_enforces_limit() {
    let payload = br#"{"model":"gemini-4-neon","input":"hello"}"#;

    let mut gz = GzEncoder::new(Vec::new(), Compression::default());
    gz.write_all(payload).unwrap();
    let gz_bytes = gz.finish().unwrap();
    let gz_headers = vec![MiddlewareHeader {
        name: "content-encoding".to_owned(),
        value: b"gzip".to_vec(),
    }];
    assert_eq!(
        decompress_body(&gz_bytes, &gz_headers, 1024)
            .unwrap()
            .as_ref(),
        payload
    );
    assert!(matches!(
        decompress_body(&gz_bytes, &gz_headers, 8),
        Err(DecompressError::TooLarge(8))
    ));

    let zstd_bytes = build_raw_zstd_frame(payload);
    let zstd_headers = vec![MiddlewareHeader {
        name: "Content-Encoding".to_owned(),
        value: b"zstd".to_vec(),
    }];
    assert_eq!(
        decompress_body(&zstd_bytes, &zstd_headers, 1024)
            .unwrap()
            .as_ref(),
        payload
    );
    assert!(matches!(
        decompress_body(&zstd_bytes, &zstd_headers, 8),
        Err(DecompressError::TooLarge(8))
    ));
}

#[test]
fn maps_genai_error_to_openai_error() {
    let raw = br#"{"error":{"code":429,"message":"Quota exceeded","status":"RESOURCE_EXHAUSTED"}}"#;
    let mapped: Value = serde_json::from_slice(&genai_error_to_openai_json(429, raw)).unwrap();
    assert_eq!(mapped["error"]["type"], "rate_limit_error");
    assert_eq!(mapped["error"]["code"], "rate_limit_exceeded");
    assert_eq!(mapped["error"]["message"], "Quota exceeded");
}

#[test]
fn builds_dispatch_headers_with_client_ip_and_hop_by_hop_connection() {
    let incoming = vec![
        MiddlewareHeader {
            name: "authorization".to_owned(),
            value: b"Bearer cpr_test".to_vec(),
        },
        MiddlewareHeader {
            name: "user-agent".to_owned(),
            value: b"codex_cli_rs/0.112.0".to_vec(),
        },
        MiddlewareHeader {
            name: "session-id".to_owned(),
            value: b"sess-123".to_vec(),
        },
    ];
    let headers = codex_antigravity_bridge::bridge::build_genai_dispatch_headers(
        &incoming,
        Some("203.0.113.9"),
    );
    let find = |name: &str| {
        headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| String::from_utf8_lossy(&h.value).into_owned())
    };
    assert_eq!(find("authorization").as_deref(), Some("Bearer cpr_test"));
    assert_eq!(find("user-agent").as_deref(), Some("codex_cli_rs/0.112.0"));
    assert_eq!(find("x-http-session-id"), None);
    assert_eq!(find("x-real-ip").as_deref(), Some("203.0.113.9"));
    assert_eq!(find("connection").as_deref(), Some("x-real-ip"));

    let cfg = BridgeConfig::from_value(&json!({"systemInstructionMode": "move_to_user"}))
        .expect("config should parse");
    assert_eq!(
        cfg.system_instruction_mode,
        SystemInstructionMode::MoveToUser
    );
    assert_eq!(
        BridgeConfig::default().system_instruction_mode,
        SystemInstructionMode::Strip
    );
}
