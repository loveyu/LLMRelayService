use crate::config::UpstreamType;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

/// Transform the request body for Anthropic providers.
/// - Injects route-level system prompt
/// - Applies claudeCodeCompat (moves system into first user message)
pub fn prepare_anthropic_request(
    body: &[u8],
    route_system: Option<&str>,
    claude_code_compat: bool,
) -> Option<Vec<u8>> {
    if route_system.is_none() && !claude_code_compat {
        return None;
    }

    let mut json: Value = serde_json::from_slice(body).ok()?;

    // Inject route system prompt
    if let Some(system_text) = route_system {
        inject_system_prompt(&mut json, system_text);
    }

    // Claude Code compat: move system into first user message
    if claude_code_compat {
        move_system_into_first_user_turn(&mut json);
    }

    Some(serde_json::to_vec(&json).unwrap_or_else(|_| body.to_vec()))
}

fn inject_system_prompt(json: &mut Value, route_system: &str) {
    match json.get_mut("system") {
        Some(Value::String(existing)) => {
            *existing = format!("{route_system}\n\n{existing}");
        }
        Some(Value::Array(blocks)) => {
            let new_block = serde_json::json!({
                "type": "text",
                "text": route_system,
            });
            blocks.insert(0, new_block);
        }
        None => {
            json["system"] = Value::String(route_system.to_string());
        }
        _ => {}
    }
}

fn move_system_into_first_user_turn(json: &mut Value) {
    // Extract system text and cache_control BEFORE removing the field
    let (system_text, cache_control) = match json.get("system") {
        Some(Value::String(s)) => (s.clone(), None),
        Some(Value::Array(blocks)) => {
            let text = blocks
                .iter()
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("\n");
            let cc = blocks.iter().rev().find_map(|b| b.get("cache_control").cloned());
            (text, cc)
        }
        _ => return,
    };

    if system_text.is_empty() {
        return;
    }

    let mut moved_block = serde_json::json!({
        "type": "text",
        "text": format!("<system_instructions>\n{system_text}\n</system_instructions>"),
    });
    if let Some(cc) = cache_control {
        moved_block["cache_control"] = cc;
    }

    // 先确认存在可写入的 user 消息后再删除 system，避免异常消息序列静默丢失系统提示词
    let mut injected = false;
    if let Some(msgs) = json.get_mut("messages").and_then(|m| m.as_array_mut()) {
        for msg in msgs.iter_mut() {
            if msg.get("role").and_then(|r| r.as_str()) == Some("user") {
                if let Some(content) = msg.get_mut("content") {
                    match content {
                        Value::String(s) => {
                            let block = serde_json::json!([
                                moved_block,
                                {"type": "text", "text": s.as_str()}
                            ]);
                            *content = block;
                            injected = true;
                        }
                        Value::Array(arr) => {
                            arr.insert(0, moved_block);
                            injected = true;
                        }
                        _ => {}
                    }
                }
                break;
            }
        }
    }

    if injected {
        let _ = json.as_object_mut().map(|o| o.remove("system"));
    }
}

/// Check if this is an Anthropic request (by route type)
pub fn is_anthropic(route_type: &UpstreamType) -> bool {
    matches!(route_type, UpstreamType::Anthropic)
}

const MAX_REWRITER_REGEX_CACHE: usize = 512;

fn cached_model_regex(from_model: &str) -> Option<regex::Regex> {
    static CACHE: OnceLock<Mutex<HashMap<String, regex::Regex>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = guard.get(from_model) {
        return Some(existing.clone());
    }
    let escaped = regex::escape(from_model);
    // 兼容 OpenAI/Anthropic `model`、Gemini `modelVersion` 及常见 `*model` / `modelName` 键
    let pattern_str =
        format!(r#"("(?:[A-Za-z0-9_]*model|modelVersion|modelName)"\s*:\s*"){}(")"#, escaped);
    let compiled = regex::Regex::new(&pattern_str).ok()?;
    if guard.len() >= MAX_REWRITER_REGEX_CACHE {
        guard.clear();
    }
    guard.insert(from_model.to_string(), compiled.clone());
    Some(compiled)
}

/// Build a model name rewriter for response bodies.
pub struct ModelRewriter {
    pattern: regex::Regex,
    escaped_to_model: String,
    from_len: usize,
}

impl ModelRewriter {
    pub fn new(from_model: &str, to_model: &str) -> Option<Self> {
        if from_model == to_model {
            return None;
        }
        let pattern = cached_model_regex(from_model)?;
        // 对替换值做 JSON 字符串转义（去掉外层引号），防止含引号/反斜杠破坏响应 JSON 合法性
        let json_quoted = serde_json::to_string(to_model).ok()?;
        let escaped_to_model = json_quoted.strip_prefix('"')?.strip_suffix('"')?.to_string();
        Some(ModelRewriter { pattern, escaped_to_model, from_len: from_model.len() })
    }

    /// 跨 chunk 替换时需保留的最小尾部字节长度，避免长模型名跨分片漏改。
    pub fn min_safe_tail(&self) -> usize {
        self.from_len.saturating_add(64)
    }

    /// Rewrite model names in a text buffer.
    /// Uses a safe tail strategy to avoid splitting matches across chunk boundaries.
    /// Group 1 captures `"model_field_name": "` (prefix up to value opening quote)
    /// Group 2 captures `"` (value closing quote)
    pub fn rewrite_chunk(&self, buf: &str) -> String {
        let to = &self.escaped_to_model;
        self.pattern
            .replace_all(buf, |caps: &regex::Captures| format!("{}{}{}", &caps[1], to, &caps[2]))
            .into_owned()
    }
}
