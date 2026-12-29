use serde_json::{Value, json};

const REQUEST_DIRECT_FIELDS: &[&str] = &[
    "model",
    "temperature",
    "top_p",
    "stop",
    "presence_penalty",
    "frequency_penalty",
    "logit_bias",
    "user",
    "seed",
    "stream",
    "stream_options",
    "store",
    "metadata",
    "service_tier",
    "parallel_tool_calls",
    "logprobs",
    "top_logprobs",
];

pub fn is_responses_endpoint(pathname: &str) -> bool {
    pathname == "/v1/responses"
}

pub fn is_responses_request(pathname: &str, target_url: &str) -> bool {
    let (target_path, _) = split_url_suffix(target_url);
    is_responses_endpoint(pathname) || target_path.ends_with("/responses")
}

pub fn rewrite_responses_to_chat_url(target_url: &str) -> String {
    let (target_path, suffix) = split_url_suffix(target_url);
    let rewritten = if let Some(stripped) = target_path.strip_suffix("/responses") {
        format!("{stripped}/chat/completions")
    } else if target_path.ends_with('/') {
        format!("{target_path}chat/completions")
    } else {
        format!("{target_path}/chat/completions")
    };
    format!("{rewritten}{suffix}")
}

fn split_url_suffix(target_url: &str) -> (&str, &str) {
    let suffix_start = target_url
        .char_indices()
        .find_map(|(index, character)| matches!(character, '?' | '#').then_some(index))
        .unwrap_or(target_url.len());
    target_url.split_at(suffix_start)
}

pub fn convert_responses_to_chat_request(body: &[u8]) -> Result<Vec<u8>, (u16, String)> {
    let input: Value =
        serde_json::from_slice(body).map_err(|e| (400, format!("Invalid JSON: {e}")))?;

    let mut chat = serde_json::Map::new();

    for &field in REQUEST_DIRECT_FIELDS {
        if let Some(v) = input.get(field) {
            chat.insert(field.to_string(), v.clone());
        }
    }

    let messages = convert_input_to_messages(&input)?;
    chat.insert("messages".to_string(), Value::Array(messages));

    if let Some(mt) = input.get("max_output_tokens") {
        chat.insert("max_tokens".to_string(), mt.clone());
    }
    if let Some(mt) = input.get("max_completion_tokens") {
        chat.insert("max_completion_tokens".to_string(), mt.clone());
    }

    let has_tools = convert_tools(&input, &mut chat);

    if let Some(tc) = input.get("tool_choice")
        && has_tools
        && let Some(converted) = convert_tool_choice(tc)
    {
        chat.insert("tool_choice".to_string(), converted);
    }

    if let Some(text) = input.get("text")
        && let Some(rf) = convert_text_format(text)
    {
        chat.insert("response_format".to_string(), rf);
    }

    if let Some(reasoning) = input.get("reasoning")
        && let Some(effort) = reasoning.get("effort").and_then(|v| v.as_str())
    {
        chat.insert("reasoning_effort".to_string(), Value::String(effort.to_string()));
    }

    serde_json::to_vec(&Value::Object(chat)).map_err(|e| (500, format!("Serialization error: {e}")))
}

fn convert_input_to_messages(input: &Value) -> Result<Vec<Value>, (u16, String)> {
    let mut messages: Vec<Value> = Vec::new();

    match &input["input"] {
        Value::String(s) => {
            messages.push(json!({"role": "user", "content": s}));
        }
        Value::Array(arr) => {
            for (i, item) in arr.iter().enumerate() {
                let prefix = format!("input[{}]", i);
                if let Some(msg) = convert_input_item(item, &prefix)? {
                    // Responses API 的并行工具调用表现为连续多条 function_call item；
                    // 合并到同一条 assistant 消息的 tool_calls 数组以满足 Chat Completions 契约。
                    let is_fc_msg = msg.get("role").and_then(|r| r.as_str()) == Some("assistant")
                        && msg.get("content").is_none_or(Value::is_null)
                        && msg.get("tool_calls").and_then(|t| t.as_array()).is_some();
                    if is_fc_msg
                        && let Some(last) = messages.last_mut()
                        && last.get("role").and_then(|r| r.as_str()) == Some("assistant")
                        && let Some(last_tcs) =
                            last.get_mut("tool_calls").and_then(|t| t.as_array_mut())
                        && let Some(new_tcs) = msg.get("tool_calls").and_then(|t| t.as_array())
                    {
                        last_tcs.extend(new_tcs.iter().cloned());
                        continue;
                    }
                    messages.push(msg);
                }
            }
        }
        _ => {
            return Err((400, "input must be a string or array".into()));
        }
    }

    if let Some(instructions) = input.get("instructions").and_then(|v| v.as_str())
        && !instructions.is_empty()
    {
        messages.insert(0, json!({"role": "system", "content": instructions}));
    }

    merge_leading_system_messages(&mut messages);

    Ok(messages)
}

fn convert_input_item(item: &Value, prefix: &str) -> Result<Option<Value>, (u16, String)> {
    if item.is_string() {
        return Ok(Some(json!({"role": "user", "content": item})));
    }
    let obj = match item.as_object() {
        Some(o) => o,
        None => return Ok(Some(json!({"role": "user", "content": item.to_string()}))),
    };

    let item_type = obj.get("type").and_then(|v| v.as_str()).unwrap_or("");

    match item_type {
        "reasoning" => return Ok(None),
        "function_call" => return convert_function_call(item, prefix),
        "function_call_output" => return convert_function_call_output(item, prefix),
        // Codex 的内置工具（例如 exec）使用 custom_tool_call，而不是 OpenAI
        // Chat Completions 可表达的 function_call。不能让它落入通用分支，否则
        // 会生成 role="" 的空消息，智谱会以 1214 拒绝整个请求。保留其上下文，
        // 但将其降级为一对合法的文本消息。
        "custom_tool_call" => return convert_custom_tool_call(item, prefix),
        "custom_tool_call_output" => return convert_custom_tool_call_output(item, prefix),
        "item_reference" => {
            return Err((400, format!("item_reference not supported in chat compat ({})", prefix)));
        }
        _ => {}
    }

    let role = normalize_role(obj.get("role").and_then(|v| v.as_str()).unwrap_or(""));
    let mut msg = json!({"role": role});
    let content = convert_content(obj.get("content"), role, prefix);

    if role == "assistant" && content.is_null() {
        if obj.get("tool_calls").is_some() {
            msg["content"] = Value::Null;
            msg["tool_calls"] = obj["tool_calls"].clone();
        } else {
            msg["content"] = Value::Null;
        }
    } else {
        msg["content"] = content;
    }

    if role == "tool"
        && let Some(call_id) = obj.get("tool_call_id").or(obj.get("call_id"))
    {
        msg["tool_call_id"] = call_id.clone();
    }
    if role == "assistant"
        && let Some(tool_calls) = obj.get("tool_calls")
    {
        msg["tool_calls"] = tool_calls.clone();
    }

    Ok(Some(msg))
}

fn convert_custom_tool_call(item: &Value, _prefix: &str) -> Result<Option<Value>, (u16, String)> {
    let name = item["name"].as_str().unwrap_or("custom_tool");
    let input = item.get("input").map(Value::to_string).unwrap_or_default();
    Ok(Some(json!({
        "role": "assistant",
        "content": format!("[调用自定义工具 {name}]\n{input}"),
    })))
}

fn convert_custom_tool_call_output(
    item: &Value,
    _prefix: &str,
) -> Result<Option<Value>, (u16, String)> {
    let output = item.get("output").map(Value::to_string).unwrap_or_default();
    Ok(Some(json!({
        "role": "user",
        "content": format!("[自定义工具输出]\n{output}"),
    })))
}

fn convert_function_call(item: &Value, prefix: &str) -> Result<Option<Value>, (u16, String)> {
    let call_id = item["call_id"].as_str().or(item["id"].as_str()).unwrap_or(prefix).to_string();
    let name = item["name"]
        .as_str()
        .ok_or_else(|| (400, format!("function_call requires name ({})", prefix)))?;
    let arguments = normalize_arguments(&item["arguments"]);

    Ok(Some(json!({
        "role": "assistant",
        "content": null,
        "tool_calls": [{
            "id": call_id,
            "type": "function",
            "function": {
                "name": name,
                "arguments": arguments,
            }
        }]
    })))
}

fn convert_function_call_output(
    item: &Value,
    prefix: &str,
) -> Result<Option<Value>, (u16, String)> {
    let call_id = item["call_id"]
        .as_str()
        .ok_or_else(|| (400, format!("function_call_output requires call_id ({})", prefix)))?;
    let output = match item.get("output") {
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
        None => String::new(),
    };
    Ok(Some(json!({
        "role": "tool",
        "tool_call_id": call_id,
        "content": output,
    })))
}

fn normalize_role(role: &str) -> &str {
    if role == "developer" { "system" } else { role }
}

fn normalize_arguments(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        _ => serde_json::to_string(value).unwrap_or_else(|_| value.to_string()),
    }
}

fn convert_content(content: Option<&Value>, role: &str, prefix: &str) -> Value {
    let content = match content {
        Some(c) => c,
        None => {
            return if role == "assistant" { Value::Null } else { Value::String(String::new()) };
        }
    };

    match content {
        Value::String(s) => Value::String(s.clone()),
        Value::Null if role == "assistant" => Value::Null,
        Value::Null => Value::String(String::new()),
        Value::Array(parts) => convert_content_parts(parts, prefix),
        v => {
            if let Some(text) = v.get("text").and_then(|t| t.as_str()) {
                Value::String(text.to_string())
            } else {
                Value::String(v.to_string())
            }
        }
    }
}

fn convert_content_parts(parts: &[Value], _prefix: &str) -> Value {
    let mut text_parts: Vec<String> = Vec::new();
    let mut converted: Vec<Value> = Vec::new();

    for part in parts {
        if let Some(s) = part.as_str() {
            text_parts.push(s.to_string());
            converted.push(json!({"type": "text", "text": s}));
            continue;
        }

        let part_type = part["type"].as_str().unwrap_or("");
        match part_type {
            "input_text" | "output_text" | "text" => {
                if let Some(text) = part["text"].as_str() {
                    text_parts.push(text.to_string());
                    converted.push(json!({"type": "text", "text": text}));
                }
            }
            "refusal" => {
                if let Some(text) = part["refusal"].as_str() {
                    text_parts.push(text.to_string());
                    converted.push(json!({"type": "text", "text": text}));
                }
            }
            "input_image" | "image_url" => {
                if let Some(image_url) = part.get("image_url") {
                    let normalized = match image_url {
                        Value::String(url) => {
                            let mut obj = serde_json::Map::new();
                            obj.insert("url".to_string(), Value::String(url.clone()));
                            if let Some(detail) = part.get("detail").and_then(|d| d.as_str()) {
                                obj.insert("detail".to_string(), Value::String(detail.to_string()));
                            }
                            Value::Object(obj)
                        }
                        other => other.clone(),
                    };
                    converted.push(json!({"type": "image_url", "image_url": normalized}));
                }
            }
            _ => {
                if let Some(text) = part["text"].as_str() {
                    text_parts.push(text.to_string());
                    converted.push(json!({"type": "text", "text": text}));
                }
            }
        }
    }

    if converted
        .iter()
        .all(|p| p.get("type").and_then(|t| t.as_str()).map(|t| t == "text").unwrap_or(false))
    {
        Value::String(text_parts.join(""))
    } else {
        Value::Array(converted)
    }
}

fn merge_leading_system_messages(messages: &mut Vec<Value>) {
    if messages.len() < 2 {
        return;
    }
    let first_role = messages[0]["role"].as_str();
    let second_role = messages[1]["role"].as_str();
    if first_role != Some("system") || second_role != Some("system") {
        return;
    }

    let mut system_texts: Vec<String> = Vec::new();
    let mut idx = 0;
    while idx < messages.len() && messages[idx]["role"].as_str() == Some("system") {
        let content = content_to_text(&messages[idx]["content"]);
        if !content.is_empty() {
            system_texts.push(content);
        }
        idx += 1;
    }

    let merged = json!({
        "role": "system",
        "content": system_texts.join("\n\n"),
    });

    messages.drain(..idx);
    messages.insert(0, merged);
}

fn content_to_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| {
                if let Some(s) = p.as_str() {
                    Some(s.to_string())
                } else {
                    p.get("text").and_then(|t| t.as_str()).map(|s| s.to_string())
                }
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        v => v.to_string(),
    }
}

fn convert_tools(input: &Value, chat: &mut serde_json::Map<String, Value>) -> bool {
    let tools = match input.get("tools") {
        Some(Value::Array(arr)) => arr,
        _ => return false,
    };

    let converted: Vec<Value> = tools
        .iter()
        .filter_map(|tool| {
            let obj = tool.as_object()?;
            if obj.get("type")?.as_str()? != "function" {
                return None;
            }

            if let Some(func_obj) = obj.get("function") {
                return Some(json!({
                    "type": "function",
                    "function": func_obj,
                }));
            }

            let name = obj.get("name")?.as_str()?;
            let mut func = json!({
                "name": name,
            });
            if let Some(desc) = obj.get("description") {
                func["description"] = desc.clone();
            }
            if let Some(params) = obj.get("parameters") {
                func["parameters"] = params.clone();
            }
            Some(json!({
                "type": "function",
                "function": func,
            }))
        })
        .collect();

    if converted.is_empty() {
        false
    } else {
        chat.insert("tools".to_string(), Value::Array(converted));
        true
    }
}

fn convert_tool_choice(tool_choice: &Value) -> Option<Value> {
    match tool_choice {
        Value::String(_) => Some(tool_choice.clone()),
        Value::Object(obj) => {
            let name = obj.get("name").and_then(|v| v.as_str()).or_else(|| {
                obj.get("function").and_then(|f| f.get("name")).and_then(|v| v.as_str())
            })?;
            if obj.get("type")?.as_str()? == "function" {
                Some(json!({
                    "type": "function",
                    "function": {"name": name},
                }))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn convert_text_format(text: &Value) -> Option<Value> {
    let format = text.get("format")?;
    let format_type = format.get("type")?.as_str()?;

    match format_type {
        "text" => None,
        "json_object" => Some(json!({"type": "json_object"})),
        "json_schema" => {
            let schema_source = format.get("json_schema").unwrap_or(format);
            let name = schema_source.get("name").and_then(|v| v.as_str()).unwrap_or("Output");
            let schema = schema_source.get("schema").cloned().unwrap_or(json!({"type": "object"}));
            let mut result = json!({
                "type": "json_schema",
                "json_schema": {
                    "name": name,
                    "schema": schema,
                }
            });
            if let Some(strict) = schema_source.get("strict") {
                result["json_schema"]["strict"] = strict.clone();
            }
            Some(result)
        }
        _ => None,
    }
}

/// Chat Completions usage(prompt_tokens/completion_tokens)→ Responses usage
/// (input_tokens/output_tokens)。Responses 客户端(codex 等)对 completed 事件与
/// 响应对象里的 usage 做强类型解析,缺 input_tokens 会直接解析失败断流重连。
/// 对齐 TS `convertChatUsageToResponsesUsage`:双向兼容读取,输出统一为
/// Responses 规范结构;输入不是对象(或缺失)时返回全 0,保证字段始终齐全。
fn convert_chat_usage_to_responses_usage(usage: Option<&Value>) -> Value {
    let usage = match usage.filter(|u| u.is_object()) {
        Some(u) => u,
        None => {
            return json!({
                "input_tokens": 0,
                "output_tokens": 0,
                "total_tokens": 0,
                "input_tokens_details": { "cached_tokens": 0 },
                "output_tokens_details": { "reasoning_tokens": 0 },
            });
        }
    };
    let pick = |names: &[&str]| -> u64 {
        names.iter().find_map(|name| usage.get(*name).and_then(|v| v.as_u64())).unwrap_or(0)
    };
    let detail = |containers: &[&str], field: &str| -> u64 {
        containers
            .iter()
            .find_map(|name| usage.get(*name).and_then(|d| d.get(field)).and_then(|v| v.as_u64()))
            .unwrap_or(0)
    };
    let input_tokens = pick(&["input_tokens", "prompt_tokens"]);
    let output_tokens = pick(&["output_tokens", "completion_tokens"]);
    json!({
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "total_tokens": usage.get("total_tokens").and_then(|v| v.as_u64())
            .unwrap_or_else(|| input_tokens.saturating_add(output_tokens)),
        "input_tokens_details": {
            "cached_tokens": detail(&["input_tokens_details", "prompt_tokens_details"], "cached_tokens"),
        },
        "output_tokens_details": {
            "reasoning_tokens": detail(&["output_tokens_details", "completion_tokens_details"], "reasoning_tokens"),
        },
    })
}

fn map_finish_reason_to_status(finish_reason: Option<&str>) -> &'static str {
    match finish_reason {
        Some("length") | Some("content_filter") => "incomplete",
        _ => "completed",
    }
}

/// Convert a non-streaming Chat Completions response to Responses API format.
pub fn convert_chat_to_responses(body: &[u8]) -> Result<Vec<u8>, (u16, String)> {
    let chat: Value = serde_json::from_slice(body)
        .map_err(|e| (500, format!("Failed to parse chat response: {e}")))?;

    let model = chat["model"].as_str().unwrap_or("");
    let choice = chat["choices"].as_array().and_then(|c| c.first()).unwrap_or(&Value::Null);
    let message = choice.get("message").unwrap_or(&Value::Null);
    let finish_reason = choice["finish_reason"].as_str();
    let status = map_finish_reason_to_status(finish_reason);
    let usage = convert_chat_usage_to_responses_usage(chat.get("usage"));

    let mut output: Vec<Value> = Vec::new();
    let raw_content = message["content"].as_str().unwrap_or("");
    let (tagged_think, cleaned_text) = split_think_tags(raw_content);
    let explicit_reasoning = message
        .get("reasoning_content")
        .or_else(|| message.get("reasoning"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let has_reasoning = !explicit_reasoning.is_empty() || !tagged_think.is_empty();
    if has_reasoning {
        output.push(json!({
            "type": "reasoning",
            "id": format!("rs_{}", uuid::Uuid::new_v4()),
            "status": "completed",
            "summary": [],
        }));
    }

    let tool_calls = message.get("tool_calls").and_then(|v| v.as_array());
    if !cleaned_text.is_empty() || tool_calls.is_none_or(|t| t.is_empty()) {
        output.push(json!({
            "type": "message",
            "id": format!("msg_{}", uuid::Uuid::new_v4()),
            "status": "completed",
            "role": "assistant",
            "content": [{"type": "output_text", "text": cleaned_text, "annotations": []}],
        }));
    }

    if let Some(tcs) = tool_calls {
        for (idx, tc) in tcs.iter().enumerate() {
            let call_id = tc["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("call_{idx}"));
            let name = tc["function"]["name"].as_str().unwrap_or("");
            let arguments = normalize_arguments(&tc["function"]["arguments"]);
            output.push(json!({
                "id": format!("fc_{call_id}"),
                "type": "function_call",
                "call_id": call_id,
                "name": name,
                "arguments": arguments,
                "status": "completed",
            }));
        }
    }

    let response = json!({
        "id": format!("resp_{}", uuid::Uuid::new_v4()),
        "object": "response",
        "created_at": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
        "status": status,
        "model": model,
        "output": output,
        "usage": usage,
    });

    serde_json::to_vec(&response).map_err(|e| (500, format!("Serialization error: {e}")))
}

const MAX_SSE_BUF_BYTES: usize = 4 * 1024 * 1024;
const MAX_ACCUMULATED_TEXT_BYTES: usize = 4 * 1024 * 1024;
const DOUBLE_END_THINK_TAG: &str = "<｜end▁of▁thinking｜><｜end▁of▁thinking｜>";
const SINGLE_END_THINK_TAG: &str = "<｜end▁of▁thinking｜>";

#[derive(Debug, Clone)]
struct ActiveToolCall {
    output_index: usize,
    item_id: String,
    call_id: String,
    name: String,
    arguments: String,
    done_emitted: bool,
}

/// SSE event state machine for converting Chat Completions SSE to Responses API SSE.
pub struct ChatSseToResponsesSse {
    response_id: String,
    msg_id: String,
    reasoning_id: String,
    model: String,
    started: bool,
    next_output_index: usize,
    reasoning_output_index: Option<usize>,
    reasoning_done_emitted: bool,
    message_output_index: Option<usize>,
    message_done_emitted: bool,
    /// `response.completed` 是 Responses SSE 的终结事件，全流只能发一次。
    completed_sent: bool,
    /// 收到 finish_reason 但当时尚无 usage 时暂存状态，待后续 include_usage 尾包 / [DONE] / finish() 时发 completed。
    finish_reason: Option<String>,
    last_usage: Option<Value>,
    thinking_text: String,
    message_text: String,
    /// 仅保留不足完整思考结束标签长度的尾部切片，用于实时流式输出同时剥离跨分片思考结束标签。
    pending_content_tail: String,
    /// 按 Chat Completions `tool_calls[].index` 追踪流式工具调用分片。
    tool_calls: std::collections::BTreeMap<u64, ActiveToolCall>,
    buf: Vec<u8>,
}

impl ChatSseToResponsesSse {
    pub fn new(model: &str) -> Self {
        let suffix = uuid::Uuid::new_v4().to_string();
        Self {
            response_id: format!("resp_{suffix}"),
            msg_id: format!("msg_{suffix}"),
            reasoning_id: format!("rs_{suffix}"),
            model: model.to_string(),
            started: false,
            next_output_index: 0,
            reasoning_output_index: None,
            reasoning_done_emitted: false,
            message_output_index: None,
            message_done_emitted: false,
            completed_sent: false,
            finish_reason: None,
            last_usage: None,
            thinking_text: String::new(),
            message_text: String::new(),
            pending_content_tail: String::new(),
            tool_calls: std::collections::BTreeMap::new(),
            buf: Vec::new(),
        }
    }

    fn ensure_started(&mut self, events: &mut Vec<String>) {
        if self.started {
            return;
        }
        self.started = true;
        events.push(format!(
            "event: response.created\ndata: {}\n\n",
            json!({
                "type": "response.created",
                "response": {
                    "id": self.response_id,
                    "object": "response",
                    "status": "in_progress",
                    "model": self.model,
                    "output": [],
                }
            })
        ));
    }

    fn emit_reasoning_delta(&mut self, delta: &str, events: &mut Vec<String>) {
        if delta.is_empty() {
            return;
        }
        self.ensure_started(events);
        let output_index = match self.reasoning_output_index {
            Some(idx) => idx,
            None => {
                let idx = self.next_output_index;
                self.next_output_index += 1;
                self.reasoning_output_index = Some(idx);
                events.push(format!(
                    "event: response.output_item.added\ndata: {}\n\n",
                    json!({
                        "type": "response.output_item.added",
                        "output_index": idx,
                        "item": {
                            "id": self.reasoning_id,
                            "type": "reasoning",
                            "status": "in_progress",
                        },
                        "response_id": self.response_id,
                    })
                ));
                idx
            }
        };
        events.push(format!(
            "event: response.reasoning_text.delta\ndata: {}\n\n",
            json!({
                "type": "response.reasoning_text.delta",
                "item_id": self.reasoning_id,
                "delta": delta,
                "output_index": output_index,
                "response_id": self.response_id,
            })
        ));
        push_bounded(&mut self.thinking_text, delta, MAX_ACCUMULATED_TEXT_BYTES);
    }

    fn close_reasoning_if_open(&mut self, events: &mut Vec<String>) {
        if let Some(output_index) = self.reasoning_output_index
            && !self.reasoning_done_emitted
        {
            self.reasoning_done_emitted = true;
            events.push(format!(
                "event: response.reasoning_text.done\ndata: {}\n\n",
                json!({
                    "type": "response.reasoning_text.done",
                    "item_id": self.reasoning_id,
                    "output_index": output_index,
                    "response_id": self.response_id,
                })
            ));
            events.push(format!(
                "event: response.output_item.done\ndata: {}\n\n",
                json!({
                    "type": "response.output_item.done",
                    "output_index": output_index,
                    "item": {
                        "id": self.reasoning_id,
                        "type": "reasoning",
                        "status": "completed",
                        "summary": [],
                    },
                    "response_id": self.response_id,
                })
            ));
        }
    }

    fn emit_text_delta(&mut self, delta: &str, events: &mut Vec<String>) {
        if delta.is_empty() {
            return;
        }
        self.ensure_started(events);
        self.close_reasoning_if_open(events);
        let output_index = match self.message_output_index {
            Some(idx) => idx,
            None => {
                let idx = self.next_output_index;
                self.next_output_index += 1;
                self.message_output_index = Some(idx);
                events.push(format!(
                    "event: response.output_item.added\ndata: {}\n\n",
                    json!({
                        "type": "response.output_item.added",
                        "output_index": idx,
                        "item": {
                            "id": self.msg_id,
                            "type": "message",
                            "status": "in_progress",
                            "role": "assistant",
                            "content": [],
                        },
                        "response_id": self.response_id,
                    })
                ));
                events.push(format!(
                    "event: response.content_part.added\ndata: {}\n\n",
                    json!({
                        "type": "response.content_part.added",
                        "item_id": self.msg_id,
                        "output_index": idx,
                        "content_index": 0,
                        "part": {
                            "type": "output_text",
                            "text": "",
                            "annotations": [],
                        },
                        "response_id": self.response_id,
                    })
                ));
                idx
            }
        };
        events.push(format!(
            "event: response.output_text.delta\ndata: {}\n\n",
            json!({
                "type": "response.output_text.delta",
                "item_id": self.msg_id,
                "output_index": output_index,
                "content_index": 0,
                "delta": delta,
                "response_id": self.response_id,
            })
        ));
        push_bounded(&mut self.message_text, delta, MAX_ACCUMULATED_TEXT_BYTES);
    }

    /// 增量送入 `delta.content`：使用有界短尾缓冲检测并剥离 `<｜end▁of▁thinking｜>` 标记，
    /// 其余字符立即实时输出为 `response.output_text.delta`，不囤积整段正文。
    fn push_content_chunk(&mut self, chunk: &str, events: &mut Vec<String>) {
        if chunk.is_empty() {
            return;
        }
        self.pending_content_tail.push_str(chunk);
        self.drain_content_tail(false, events);
    }

    fn drain_content_tail(&mut self, flush_all: bool, events: &mut Vec<String>) {
        loop {
            if let Some(pos) = self.pending_content_tail.find(DOUBLE_END_THINK_TAG) {
                let before = self.pending_content_tail[..pos].to_string();
                let after_start = pos + DOUBLE_END_THINK_TAG.len();
                self.pending_content_tail.drain(..after_start);
                self.emit_text_delta(&before, events);
                continue;
            }
            if let Some(pos) = self.pending_content_tail.find(SINGLE_END_THINK_TAG) {
                let after_start = pos + SINGLE_END_THINK_TAG.len();
                if !flush_all && after_start == self.pending_content_tail.len() {
                    if pos > 0 {
                        let before = self.pending_content_tail[..pos].to_string();
                        self.pending_content_tail.drain(..pos);
                        self.emit_text_delta(&before, events);
                    }
                    return;
                }
                let before = self.pending_content_tail[..pos].to_string();
                self.pending_content_tail.drain(..after_start);
                self.emit_text_delta(&before, events);
                continue;
            }
            break;
        }

        if flush_all {
            if !self.pending_content_tail.is_empty() {
                let rest = std::mem::take(&mut self.pending_content_tail);
                self.emit_text_delta(&rest, events);
            }
            return;
        }

        // 仅当末尾存在可能构成 `<｜end▁of▁thinking｜>` 前缀的 `<` 时才暂留尾部，
        // 常规文本 0 字节延迟实时输出为 response.output_text.delta。
        let max_prefix = SINGLE_END_THINK_TAG.len().saturating_sub(1);
        let safe_end = match self.pending_content_tail.rfind('<') {
            Some(lt_pos) if self.pending_content_tail.len() - lt_pos <= max_prefix => {
                let suffix = &self.pending_content_tail[lt_pos..];
                if SINGLE_END_THINK_TAG.starts_with(suffix) {
                    lt_pos
                } else {
                    self.pending_content_tail.len()
                }
            }
            _ => self.pending_content_tail.len(),
        };
        if safe_end > 0 {
            let emit = self.pending_content_tail[..safe_end].to_string();
            self.pending_content_tail.drain(..safe_end);
            self.emit_text_delta(&emit, events);
        }
    }

    fn close_message_if_open(&mut self, events: &mut Vec<String>) {
        self.drain_content_tail(true, events);
        if let Some(output_index) = self.message_output_index
            && !self.message_done_emitted
        {
            self.message_done_emitted = true;
            events.push(format!(
                "event: response.output_text.done\ndata: {}\n\n",
                json!({
                    "type": "response.output_text.done",
                    "item_id": self.msg_id,
                    "output_index": output_index,
                    "content_index": 0,
                    "text": self.message_text,
                    "response_id": self.response_id,
                })
            ));
            events.push(format!(
                "event: response.content_part.done\ndata: {}\n\n",
                json!({
                    "type": "response.content_part.done",
                    "item_id": self.msg_id,
                    "output_index": output_index,
                    "content_index": 0,
                    "part": {
                        "type": "output_text",
                        "text": self.message_text,
                        "annotations": [],
                    },
                    "response_id": self.response_id,
                })
            ));
            events.push(format!(
                "event: response.output_item.done\ndata: {}\n\n",
                json!({
                    "type": "response.output_item.done",
                    "output_index": output_index,
                    "item": {
                        "id": self.msg_id,
                        "type": "message",
                        "status": "completed",
                        "role": "assistant",
                        "content": [{
                            "type": "output_text",
                            "text": self.message_text,
                            "annotations": [],
                        }],
                    },
                    "response_id": self.response_id,
                })
            ));
        }
    }

    fn handle_tool_call_delta(&mut self, tc: &Value, events: &mut Vec<String>) {
        self.ensure_started(events);
        self.close_reasoning_if_open(events);
        self.close_message_if_open(events);

        let tc_index = tc["index"].as_u64().unwrap_or(0);
        let id_delta = tc["id"].as_str().unwrap_or("");
        let name_delta = tc["function"]["name"].as_str().unwrap_or("");
        let args_delta = tc["function"]["arguments"].as_str().unwrap_or("");

        if !self.tool_calls.contains_key(&tc_index) {
            let output_index = self.next_output_index;
            self.next_output_index += 1;
            let call_id = if id_delta.is_empty() {
                format!("call_{}_{}", tc_index, uuid::Uuid::new_v4().simple())
            } else {
                id_delta.to_string()
            };
            let item_id = format!("fc_{call_id}");
            let name = name_delta.to_string();
            events.push(format!(
                "event: response.output_item.added\ndata: {}\n\n",
                json!({
                    "type": "response.output_item.added",
                    "output_index": output_index,
                    "item": {
                        "id": item_id,
                        "type": "function_call",
                        "call_id": call_id,
                        "name": name,
                        "arguments": "",
                        "status": "in_progress",
                    },
                    "response_id": self.response_id,
                })
            ));
            self.tool_calls.insert(
                tc_index,
                ActiveToolCall {
                    output_index,
                    item_id,
                    call_id,
                    name,
                    arguments: String::new(),
                    done_emitted: false,
                },
            );
        }

        if let Some(active) = self.tool_calls.get_mut(&tc_index) {
            if !id_delta.is_empty()
                && active.call_id.starts_with("call_")
                && active.call_id != id_delta
            {
                active.call_id = id_delta.to_string();
                active.item_id = format!("fc_{id_delta}");
            }
            if !name_delta.is_empty() && active.name.is_empty() {
                active.name = name_delta.to_string();
            }
            if !args_delta.is_empty() {
                push_bounded(&mut active.arguments, args_delta, MAX_ACCUMULATED_TEXT_BYTES);
                events.push(format!(
                    "event: response.function_call_arguments.delta\ndata: {}\n\n",
                    json!({
                        "type": "response.function_call_arguments.delta",
                        "item_id": active.item_id,
                        "output_index": active.output_index,
                        "delta": args_delta,
                        "response_id": self.response_id,
                    })
                ));
            }
        }
    }

    fn close_tool_calls_if_open(&mut self, events: &mut Vec<String>) {
        for active in self.tool_calls.values_mut() {
            if active.done_emitted {
                continue;
            }
            active.done_emitted = true;
            events.push(format!(
                "event: response.function_call_arguments.done\ndata: {}\n\n",
                json!({
                    "type": "response.function_call_arguments.done",
                    "item_id": active.item_id,
                    "output_index": active.output_index,
                    "arguments": active.arguments,
                    "response_id": self.response_id,
                })
            ));
            events.push(format!(
                "event: response.output_item.done\ndata: {}\n\n",
                json!({
                    "type": "response.output_item.done",
                    "output_index": active.output_index,
                    "item": {
                        "id": active.item_id,
                        "type": "function_call",
                        "call_id": active.call_id,
                        "name": active.name,
                        "arguments": active.arguments,
                        "status": "completed",
                    },
                    "response_id": self.response_id,
                })
            ));
        }
    }

    fn emit_completed(&mut self, events: &mut Vec<String>) {
        if self.completed_sent {
            return;
        }
        self.completed_sent = true;
        self.ensure_started(events);
        self.close_reasoning_if_open(events);
        self.close_message_if_open(events);
        self.close_tool_calls_if_open(events);

        let usage = convert_chat_usage_to_responses_usage(self.last_usage.as_ref());
        let status = map_finish_reason_to_status(self.finish_reason.as_deref());
        let output = self.build_output_items();
        events.push(format!(
            "event: response.completed\ndata: {}\n\n",
            json!({
                "type": "response.completed",
                "response": {
                    "id": self.response_id,
                    "object": "response",
                    "status": status,
                    "model": self.model,
                    "output": output,
                    "usage": usage,
                }
            })
        ));
    }

    fn process_sse_block(&mut self, block_str: &str, events: &mut Vec<String>) {
        // 按行提取所有 `data:` 载荷（兼容 `data: ` 与无空格 `data:`，忽略 `event:`/`id:`/`:` 注释行）
        let mut data_lines: Vec<&str> = Vec::new();
        for raw_line in block_str.lines() {
            let line = raw_line.trim_end_matches('\r');
            if let Some(rest) = line.strip_prefix("data:") {
                let payload = rest.strip_prefix(' ').unwrap_or(rest);
                data_lines.push(payload);
            }
        }
        if data_lines.is_empty() {
            return;
        }
        let data = data_lines.join("\n");
        let trimmed = data.trim();
        if trimmed.is_empty() {
            return;
        }
        if trimmed == "[DONE]" {
            self.emit_completed(events);
            return;
        }

        let Ok(parsed) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };

        // 先于 `choices` 判空提取 usage，兼容 OpenAI `stream_options.include_usage` 尾包（choices: []）
        let has_usage_in_chunk = parsed.get("usage").is_some_and(|u| !u.is_null());
        if has_usage_in_chunk {
            self.last_usage = parsed.get("usage").cloned();
        }

        let Some(choice) = parsed["choices"].as_array().and_then(|c| c.first()) else {
            if self.finish_reason.is_some() && has_usage_in_chunk {
                self.emit_completed(events);
            }
            return;
        };

        if let Some(delta) = choice.get("delta") {
            if let Some(reasoning) = delta
                .get("reasoning_content")
                .or_else(|| delta.get("reasoning"))
                .and_then(|v| v.as_str())
                && !reasoning.is_empty()
            {
                self.emit_reasoning_delta(reasoning, events);
            }

            if let Some(content) = delta.get("content").and_then(|v| v.as_str())
                && !content.is_empty()
            {
                self.push_content_chunk(content, events);
            }

            if let Some(tool_calls) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                for tc in tool_calls {
                    self.handle_tool_call_delta(tc, events);
                }
            }
        }

        if let Some(fr) = choice["finish_reason"].as_str() {
            if self.finish_reason.is_none() {
                self.finish_reason = Some(fr.to_string());
            }
            self.close_reasoning_if_open(events);
            self.close_message_if_open(events);
            self.close_tool_calls_if_open(events);
            // 若当前帧已带 usage 则立即发射 completed；否则等待后续 include_usage 尾包或 [DONE]/finish()
            if has_usage_in_chunk {
                self.emit_completed(events);
            }
        }
    }

    /// Feed raw bytes. Returns Vec of SSE event strings ready to send.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<String> {
        let mut events = Vec::new();
        self.buf.extend_from_slice(chunk);

        let mut offset = 0usize;
        while offset < self.buf.len() {
            let slice = &self.buf[offset..];
            let lf_pos = slice.windows(2).position(|w| w == b"\n\n").map(|i| (i, 2usize));
            let crlf_pos = slice.windows(4).position(|w| w == b"\r\n\r\n").map(|i| (i, 4usize));
            let Some((rel_idx, sep_len)) = (match (lf_pos, crlf_pos) {
                (Some(a), Some(b)) => Some(if a.0 <= b.0 { a } else { b }),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            }) else {
                break;
            };
            let block_end = offset + rel_idx;
            let block_bytes = self.buf[offset..block_end].to_vec();
            offset = block_end + sep_len;
            if let Ok(block_str) = std::str::from_utf8(&block_bytes) {
                self.process_sse_block(block_str, &mut events);
            }
        }

        if offset > 0 {
            self.buf.drain(..offset);
        }
        // 单帧超 4MB 未见分隔符时直接丢弃，避免每来 1KB 触发 4MB memmove 风暴
        if self.buf.len() > MAX_SSE_BUF_BYTES {
            self.buf.clear();
        }

        events
    }

    /// 汇总 completed 事件的 response.output，按 output_index 递增顺序排列。
    fn build_output_items(&self) -> Vec<Value> {
        let mut keyed: Vec<(usize, Value)> = Vec::new();
        if let Some(idx) = self.reasoning_output_index {
            keyed.push((
                idx,
                json!({
                    "id": self.reasoning_id,
                    "type": "reasoning",
                    "status": "completed",
                    "summary": [],
                }),
            ));
        }
        if let Some(idx) = self.message_output_index {
            keyed.push((
                idx,
                json!({
                    "id": self.msg_id,
                    "type": "message",
                    "status": "completed",
                    "role": "assistant",
                    "content": [{
                        "type": "output_text",
                        "text": self.message_text,
                        "annotations": [],
                    }],
                }),
            ));
        }
        for active in self.tool_calls.values() {
            keyed.push((
                active.output_index,
                json!({
                    "id": active.item_id,
                    "type": "function_call",
                    "call_id": active.call_id,
                    "name": active.name,
                    "arguments": active.arguments,
                    "status": "completed",
                }),
            ));
        }
        keyed.sort_by_key(|(idx, _)| *idx);
        keyed.into_iter().map(|(_, item)| item).collect()
    }

    /// Flush any remaining buffered SSE block and emit completion events.
    pub fn finish(&mut self) -> Vec<String> {
        let mut events = Vec::new();
        if !self.buf.is_empty() {
            let tail = std::mem::take(&mut self.buf);
            if let Ok(block_str) = std::str::from_utf8(&tail) {
                self.process_sse_block(block_str, &mut events);
            }
        }
        self.emit_completed(&mut events);
        events
    }
}

fn push_bounded(dst: &mut String, src: &str, max_bytes: usize) {
    let remaining = max_bytes.saturating_sub(dst.len());
    if remaining == 0 {
        return;
    }
    if src.len() <= remaining {
        dst.push_str(src);
    } else {
        let end = src.floor_char_boundary(remaining);
        dst.push_str(&src[..end]);
    }
}

fn split_think_tags(text: &str) -> (String, String) {
    if let Some(start) = text.find(DOUBLE_END_THINK_TAG) {
        let before = &text[..start];
        let after = &text[start + DOUBLE_END_THINK_TAG.len()..];
        (before.to_string(), after.to_string())
    } else if let Some(start) = text.find(SINGLE_END_THINK_TAG) {
        let before = &text[..start];
        let after = &text[start + SINGLE_END_THINK_TAG.len()..];
        if let Some(stripped) = before.strip_suffix(' ') {
            (stripped.to_string(), after.to_string())
        } else {
            (before.to_string(), after.to_string())
        }
    } else {
        (String::new(), text.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_type_forced_responses_after_path_normalization() {
        let (stripped_path, _) = crate::routing::parse_type_forced_prefix("/openai/v1/responses");

        assert_eq!(stripped_path, "/v1/responses");
        assert!(is_responses_request(&stripped_path, "https://upstream.example/v1/not-responses"));
    }

    #[test]
    fn recognizes_responses_from_explicit_route_target() {
        assert!(is_responses_request(
            "/providers/kiro-openai/v1/responses",
            "https://upstream.example/v1/responses?trace=true"
        ));
    }

    #[test]
    fn ignores_non_responses_requests() {
        assert!(!is_responses_request(
            "/v1/chat/completions",
            "https://upstream.example/v1/chat/completions"
        ));
    }

    #[test]
    fn rewrites_responses_url_and_preserves_query() {
        assert_eq!(
            rewrite_responses_to_chat_url(
                "https://upstream.example/v1/responses?trace=true&mode=compat"
            ),
            "https://upstream.example/v1/chat/completions?trace=true&mode=compat"
        );
    }

    #[test]
    fn converts_codex_custom_tool_items_to_valid_chat_messages() {
        let body = json!({
            "model": "gpt-5.6-sol",
            "input": [
                {"role": "user", "content": "继续处理"},
                {
                    "type": "custom_tool_call",
                    "call_id": "call_1",
                    "name": "functions.exec",
                    "input": "rg --files"
                },
                {
                    "type": "custom_tool_call_output",
                    "call_id": "call_1",
                    "output": "src/main.rs"
                }
            ]
        });

        let converted = convert_responses_to_chat_request(&serde_json::to_vec(&body).unwrap())
            .expect("custom tool items should be converted");
        let chat: Value = serde_json::from_slice(&converted).unwrap();
        let messages = chat["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 3);
        assert_eq!(messages[1]["role"], "assistant");
        assert!(messages[1]["content"].as_str().unwrap().contains("functions.exec"));
        assert_eq!(messages[2]["role"], "user");
        assert!(messages[2]["content"].as_str().unwrap().contains("src/main.rs"));
        assert!(
            messages
                .iter()
                .all(|message| { message["role"].as_str().is_some_and(|role| !role.is_empty()) })
        );
    }

    /// 中转上游在流尾发多个带 finish_reason 的 chunk 时,`response.completed`
    /// 只能产生一次(含流结束兜底),否则客户端会在第一个 completed 后关闭
    /// 连接,后续重复事件把请求记成 499。
    #[test]
    fn chat_sse_emits_single_completed_despite_repeated_finish_chunks() {
        let mut converter = ChatSseToResponsesSse::new("gpt-5.6-sol");

        let chunk = |finish: serde_json::Value, usage: serde_json::Value| {
            format!(
                "data: {}\n\n",
                json!({
                    "id": "chatcmpl-1",
                    "choices": [{
                        "index": 0,
                        "delta": { "content": "hi" },
                        "finish_reason": finish,
                    }],
                    "usage": usage,
                })
            )
        };

        let events = converter.feed(chunk(Value::Null, Value::Null).as_bytes());
        assert_eq!(events.iter().filter(|e| e.contains("response.completed")).count(), 0);

        // 第一个 finish chunk → 唯一一次 completed(带 usage)
        let events =
            converter.feed(chunk(json!("stop"), json!({ "total_tokens": 7718 })).as_bytes());
        assert_eq!(events.iter().filter(|e| e.contains("response.completed")).count(), 1);
        assert!(events.last().is_some_and(|e| e.contains("7718")));

        // 第二个 finish chunk(中转上游重复下发)→ 不再产生 completed
        let events = converter.feed(chunk(json!("stop"), Value::Null).as_bytes());
        assert_eq!(events.iter().filter(|e| e.contains("response.completed")).count(), 0);

        // 流结束兜底 → 已经发过,不补发
        let events = converter.finish();
        assert_eq!(events.iter().filter(|e| e.contains("response.completed")).count(), 0);
    }

    /// 上游异常截断(从未出现 finish_reason)时,finish() 兜底仍应补一个 completed,
    /// 保证客户端能收到终结事件。
    #[test]
    fn chat_sse_finish_emits_completed_when_stream_never_finished() {
        let mut converter = ChatSseToResponsesSse::new("gpt-5.6-sol");

        let events = converter.feed(
            format!(
                "data: {}\n\n",
                json!({
                    "id": "chatcmpl-1",
                    "choices": [{
                        "index": 0,
                        "delta": { "content": "hi" },
                        "finish_reason": null,
                    }],
                })
            )
            .as_bytes(),
        );
        assert!(!events.is_empty());

        let events = converter.finish();
        assert_eq!(events.iter().filter(|e| e.contains("response.completed")).count(), 1);
        // 兜底 usage 是全 0 对象,字段齐全(强类型客户端解析要求 input_tokens 存在)
        assert!(events.iter().any(|e| e.contains("\"input_tokens\":0")));
        // 异常截断时残留文本也要进入 completed.output,不能丢
        assert!(
            events.iter().any(|e| e.contains("hi") && e.contains("response.completed")),
            "truncated text must appear in completed.output"
        );
    }

    /// 正文必须真正发出去:finish chunk 触发 flush 生成 output_text 事件,
    /// 且 completed.output 的 message item 携带全量文本。此前 text_started
    /// 永远不会被置位,flush 从不执行 → 客户端只收到 created+completed 的
    /// 空响应(codex 表现为"不可用")。
    #[test]
    fn chat_sse_emits_text_output_events_and_completed_output() {
        let mut converter = ChatSseToResponsesSse::new("gpt-5.6-sol");

        let chunk = |content: &str, finish: serde_json::Value| {
            format!(
                "data: {}\n\n",
                json!({
                    "id": "chatcmpl-1",
                    "choices": [{
                        "index": 0,
                        "delta": { "content": content },
                        "finish_reason": finish,
                    }],
                })
            )
        };

        let mut events = converter.feed(chunk("你好，", Value::Null).as_bytes());
        events.extend(converter.feed(chunk("世界", Value::Null).as_bytes()));
        events.extend(converter.feed(chunk("", json!("stop")).as_bytes()));
        events.extend(converter.finish());

        // message item 事件序列(added + delta + done)
        assert!(
            events
                .iter()
                .any(|e| e.contains("response.output_item.added")
                    && e.contains("\"type\":\"message\"")),
            "message item added missing"
        );
        assert!(
            events.iter().any(|e| e.contains("response.output_text.delta")),
            "text delta missing"
        );
        assert!(
            events.iter().any(|e| e.contains("response.output_text.done")),
            "text done missing"
        );

        // completed.output 的 message item 携带全量文本
        let completed =
            events.iter().find(|e| e.contains("response.completed")).expect("completed event");
        assert!(
            completed.contains("你好，世界"),
            "full text missing in completed.output: {completed}"
        );
        assert!(completed.contains("\"output\":"), "completed.output missing");
    }

    /// 文本与 tool_calls 交错时,message item 的 added 事件只发一次。
    #[test]
    fn chat_sse_dedupes_message_item_added_across_flushes() {
        let mut converter = ChatSseToResponsesSse::new("gpt-5.6-sol");

        let text_chunk = format!(
            "data: {}\n\n",
            json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "index": 0,
                    "delta": { "content": "前半段" },
                    "finish_reason": null,
                }],
            })
        );
        let tool_chunk = format!(
            "data: {}\n\n",
            json!({
                "id": "chatcmpl-1",
                "choices": [{
                    "index": 0,
                    "delta": { "tool_calls": [{
                        "index": 2,
                        "id": "call_1",
                        "function": { "name": "exec", "arguments": "{}" },
                    }] },
                    "finish_reason": null,
                }],
            })
        );

        let mut events = converter.feed(text_chunk.as_bytes());
        events.extend(converter.feed(tool_chunk.as_bytes()));

        let message_added = events
            .iter()
            .filter(|e| {
                e.contains("response.output_item.added") && e.contains("\"type\":\"message\"")
            })
            .count();
        assert_eq!(message_added, 1, "message item added must be emitted once");
        // function_call item 同时进入事件流
        assert!(events.iter().any(|e| e.contains("\"type\":\"function_call\"")));
    }

    /// completed 事件的 usage 必须是 Responses 规范字段(input_tokens/output_tokens):
    /// 直接透传 chat 格式(prompt_tokens)会让 codex 等客户端解析
    /// `ResponseCompleted` 时报 `missing field input_tokens` 并断流重连。
    #[test]
    fn chat_sse_completed_usage_uses_responses_field_names() {
        let mut converter = ChatSseToResponsesSse::new("gpt-5.6-sol");

        let events = converter.feed(
            format!(
                "data: {}\n\n",
                json!({
                    "id": "chatcmpl-1",
                    "choices": [{
                        "index": 0,
                        "delta": {},
                        "finish_reason": "stop",
                    }],
                    "usage": {
                        "prompt_tokens": 15671,
                        "completion_tokens": 3,
                        "total_tokens": 15674,
                        "prompt_tokens_details": { "cached_tokens": 100 },
                    },
                })
            )
            .as_bytes(),
        );

        let completed =
            events.iter().find(|e| e.contains("response.completed")).expect("completed event");
        assert!(completed.contains("\"input_tokens\":15671"), "got: {completed}");
        assert!(completed.contains("\"output_tokens\":3"), "got: {completed}");
        assert!(completed.contains("\"total_tokens\":15674"), "got: {completed}");
        assert!(completed.contains("\"cached_tokens\":100"), "got: {completed}");
        assert!(!completed.contains("prompt_tokens"), "chat field leaked: {completed}");
    }

    /// 上游 finish chunk 不带 usage 时,completed 的 usage 仍应是字段齐全的全 0 对象。
    #[test]
    fn chat_sse_completed_usage_falls_back_to_zeroed_object() {
        let mut converter = ChatSseToResponsesSse::new("gpt-5.6-sol");

        let mut events = converter.feed(
            format!(
                "data: {}\n\n",
                json!({
                    "id": "chatcmpl-1",
                    "choices": [{
                        "index": 0,
                        "delta": {},
                        "finish_reason": "stop",
                    }],
                })
            )
            .as_bytes(),
        );
        events.extend(converter.finish());

        let completed =
            events.iter().find(|e| e.contains("response.completed")).expect("completed event");
        assert!(completed.contains("\"input_tokens\":0"), "got: {completed}");
        assert!(completed.contains("\"output_tokens\":0"), "got: {completed}");
    }

    #[test]
    fn chat_sse_handles_crlf_delimiters() {
        let mut converter = ChatSseToResponsesSse::new("gpt-5");
        let mut events = converter.feed(
            format!(
                "data: {}\r\n\r\ndata: {}\r\n\r\n",
                json!({"choices": [{"delta": {"content": "hello"}, "finish_reason": null}]}),
                json!({"choices": [{"delta": {}, "finish_reason": "stop"}]}),
            )
            .as_bytes(),
        );
        events.extend(converter.finish());
        assert!(
            events.iter().any(|e| e.contains("response.output_text.delta") && e.contains("hello"))
        );
        assert!(events.iter().any(|e| e.contains("response.completed")));
    }

    #[test]
    fn chat_sse_streams_tool_calls_incrementally_without_corrupting_arguments() {
        let mut converter = ChatSseToResponsesSse::new("gpt-5");
        let mut all = Vec::new();
        all.extend(
            converter.feed(
                format!(
                    "data: {}\n\n",
                    json!({"choices": [{"delta": {"content": "checking..."}, "finish_reason": null}]})
                )
                .as_bytes(),
            ),
        );
        // 流式文本在未到 finish 前就应立刻发出 delta（不再退化为全量缓冲）
        assert!(
            all.iter()
                .any(|e| e.contains("response.output_text.delta") && e.contains("checking..."))
        );

        all.extend(
            converter.feed(
                format!(
                    "data: {}\n\n",
                    json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "call_abc", "function": {"name": "get_weather", "arguments": "{\"city\":"}}]}, "finish_reason": null}]})
                )
                .as_bytes(),
            ),
        );
        all.extend(
            converter.feed(
                format!(
                    "data: {}\n\n",
                    json!({"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"arguments": "\"Tokyo\"}"}}]}, "finish_reason": null}]})
                )
                .as_bytes(),
            ),
        );
        all.extend(
            converter.feed(
                format!(
                    "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                    json!({"choices": [{"delta": {}, "finish_reason": "tool_calls"}]}),
                    json!({"choices": [], "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}}),
                )
                .as_bytes(),
            ),
        );

        let arg_deltas: Vec<_> =
            all.iter().filter(|e| e.contains("response.function_call_arguments.delta")).collect();
        assert_eq!(arg_deltas.len(), 2);
        assert!(all.iter().any(|e| e.contains("response.function_call_arguments.done")));

        let completed =
            all.iter().find(|e| e.contains("response.completed")).expect("completed event");
        let json_str = completed.split("data: ").nth(1).unwrap().trim();
        let val: Value = serde_json::from_str(json_str).unwrap();
        let output = val["response"]["output"].as_array().unwrap();
        assert_eq!(output.len(), 2);
        assert_eq!(output[0]["type"], "message");
        assert_eq!(output[1]["type"], "function_call");
        assert_eq!(output[1]["call_id"], "call_abc");
        assert_eq!(output[1]["name"], "get_weather");
        assert_eq!(output[1]["arguments"], "{\"city\":\"Tokyo\"}");
        // include_usage 尾包 usage 必须正确保留
        assert_eq!(val["response"]["usage"]["input_tokens"], 10);
        assert_eq!(val["response"]["usage"]["output_tokens"], 5);
    }

    #[test]
    fn convert_input_preserves_instructions_for_string_and_merges_parallel_tool_calls() {
        let str_req = json!({
            "model": "gpt-5",
            "instructions": "Be concise",
            "input": "hello",
        });
        let converted = convert_responses_to_chat_request(&serde_json::to_vec(&str_req).unwrap())
            .expect("string input with instructions");
        let chat: Value = serde_json::from_slice(&converted).unwrap();
        let msgs = chat["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[0]["content"], "Be concise");
        assert_eq!(msgs[1]["role"], "user");

        let parallel_req = json!({
            "model": "gpt-5",
            "input": [
                {"role": "user", "content": "run two"},
                {"type": "function_call", "call_id": "c1", "name": "f1", "arguments": "{}"},
                {"type": "function_call", "call_id": "c2", "name": "f2", "arguments": "{}"},
                {"type": "function_call_output", "call_id": "c1", "output": "ok1"},
                {"type": "function_call_output", "call_id": "c2", "output": "ok2"},
            ]
        });
        let converted =
            convert_responses_to_chat_request(&serde_json::to_vec(&parallel_req).unwrap()).unwrap();
        let chat: Value = serde_json::from_slice(&converted).unwrap();
        let msgs = chat["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["tool_calls"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn convert_chat_to_responses_preserves_tool_calls_incomplete_and_strips_think_tag() {
        let chat_resp = json!({
            "model": "gpt-5",
            "choices": [{
                "finish_reason": "length",
                "message": {
                    "role": "assistant",
                    "content": "thought<｜end▁of▁thinking｜>answer",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "exec", "arguments": "{\"cmd\":\"ls\"}"}
                    }]
                }
            }],
            "usage": {"prompt_tokens": 3, "completion_tokens": 4, "total_tokens": 7}
        });
        let out = convert_chat_to_responses(&serde_json::to_vec(&chat_resp).unwrap()).unwrap();
        let resp: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(resp["status"], "incomplete");
        let items = resp["output"].as_array().unwrap();
        assert!(items.iter().any(|i| i["type"] == "reasoning"));
        assert!(
            items.iter().any(|i| i["type"] == "message" && i["content"][0]["text"] == "answer")
        );
        assert!(items.iter().any(|i| i["type"] == "function_call" && i["call_id"] == "call_1"));
    }
}
