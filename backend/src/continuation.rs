use std::{
    collections::{HashMap, VecDeque},
    sync::Mutex,
};

use serde_json::{Map, Value, json};

const MAX_STORED_TURNS: usize = 256;

/// 保存的 Responses 轮次历史，用于为无状态的 GenAI 上游恢复 `previous_response_id` 续接
#[derive(Debug, Clone)]
pub struct StoredTurn {
    pub items: Vec<Value>,
    pub instructions: Option<Value>,
    pub tools: Option<Value>,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<(String, String), StoredTurn>,
    order: VecDeque<(String, String)>,
}

/// 内存态的 `previous_response_id` 会话历史缓存（按认证范围隔离）
#[derive(Default)]
pub struct ContinuationStore {
    inner: Mutex<Inner>,
}

impl ContinuationStore {
    /// 记录一次成功完成的 Responses 轮次（原始输入项 + 模型输出项）
    pub fn save(
        &self,
        scope: &str,
        response_id: String,
        input_items: Vec<Value>,
        output_items: Vec<Value>,
        instructions: Option<Value>,
        tools: Option<Value>,
    ) {
        if response_id.is_empty() {
            return;
        }
        let mut items = input_items;
        items.extend(output_items);
        let key = (scope.to_owned(), response_id);
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !guard.entries.contains_key(&key) {
            guard.order.push_back(key.clone());
        }
        guard.entries.insert(
            key,
            StoredTurn {
                items,
                instructions,
                tools,
            },
        );
        while guard.entries.len() > MAX_STORED_TURNS {
            if let Some(oldest) = guard.order.pop_front() {
                guard.entries.remove(&oldest);
            } else {
                break;
            }
        }
    }

    /// 查找指定认证范围下的历史轮次
    pub fn get(&self, scope: &str, response_id: &str) -> Option<StoredTurn> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .entries
            .get(&(scope.to_owned(), response_id.to_owned()))
            .cloned()
    }
}

/// 将 Responses 请求中的 `input` 规范化为条目数组
#[must_use]
pub fn normalize_input_items(input: Option<&Value>) -> Vec<Value> {
    match input {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(Value::String(text)) => vec![json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": text}],
        })],
        Some(other) => vec![other.clone()],
    }
}

/// 指定的 `previous_response_id` 未在当前认证范围的缓存中找到
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContinuationNotFound;

/// 若请求携带 `previous_response_id`，尝试将其展开为完整历史 `input` 并移除该字段
///
/// 返回 `Ok(expanded_input_items)`，或当 `previous_response_id` 无法找到时返回 `Err(ContinuationNotFound)`
pub fn expand_continuation(
    store: &ContinuationStore,
    scope: &str,
    body: &mut Map<String, Value>,
) -> Result<Vec<Value>, ContinuationNotFound> {
    let current_items = normalize_input_items(body.get("input"));
    let Some(prev_value) = body.get("previous_response_id").cloned() else {
        return Ok(current_items);
    };
    if prev_value.is_null() {
        body.remove("previous_response_id");
        return Ok(current_items);
    }
    let Some(prev_id) = prev_value.as_str().filter(|id| !id.is_empty()) else {
        return Err(ContinuationNotFound);
    };
    let Some(previous) = store.get(scope, prev_id) else {
        return Err(ContinuationNotFound);
    };
    let mut combined = previous.items;
    combined.extend(current_items);
    body.remove("previous_response_id");
    body.insert("input".to_owned(), Value::Array(combined.clone()));
    if !body.contains_key("instructions")
        && let Some(instructions) = previous.instructions
    {
        body.insert("instructions".to_owned(), instructions);
    }
    if !body.contains_key("tools")
        && let Some(tools) = previous.tools
    {
        body.insert("tools".to_owned(), tools);
    }
    Ok(combined)
}

/// 从 `response.completed` 事件中提取 `(response_id, output_items)`
#[must_use]
pub fn extract_completed_turn(event: &Value) -> Option<(String, Vec<Value>)> {
    if event.get("type").and_then(Value::as_str) != Some("response.completed") {
        return None;
    }
    let response = event.get("response")?;
    let id = response.get("id")?.as_str()?.to_owned();
    let output = response
        .get("output")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Some((id, output))
}
