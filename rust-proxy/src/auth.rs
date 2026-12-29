use crate::config::ApiKeyInfo;
use sha2::{Digest, Sha256};
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub struct AuthResult {
    pub api_key_id: Option<String>,
    pub api_key_name: Option<String>,
    #[expect(dead_code)]
    pub quota_exhausted: bool,
    pub allowed_models: Vec<String>,
}

/// Constant-time string comparison to avoid timing side channels on secret keys.
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn authenticate(
    headers: &axum::http::HeaderMap,
    gateway_admin_key: &str,
    api_keys: &HashMap<String, ApiKeyInfo>,
) -> Result<AuthResult, (axum::http::StatusCode, String)> {
    let credentials = extract_credentials(headers);

    if credentials.is_empty() {
        return Err((axum::http::StatusCode::UNAUTHORIZED, "Missing API key".to_string()));
    }

    if !gateway_admin_key.is_empty() {
        for cred in &credentials {
            if constant_time_eq(cred, gateway_admin_key) {
                return Ok(AuthResult {
                    api_key_id: None,
                    api_key_name: Some("gateway_admin".to_string()),
                    quota_exhausted: false,
                    allowed_models: vec![],
                });
            }
        }
    }

    for cred in &credentials {
        let hash = sha256_hex(cred);
        if let Some(key_info) = api_keys.get(&hash) {
            if key_info.quota_exhausted {
                return Err((
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    format!("API key quota exhausted: {}", key_info.name),
                ));
            }
            return Ok(AuthResult {
                api_key_id: Some(key_info.id.clone()),
                api_key_name: Some(key_info.name.clone()),
                quota_exhausted: false,
                allowed_models: key_info.allowed_models.clone(),
            });
        }
    }

    Err((axum::http::StatusCode::UNAUTHORIZED, "Invalid API key".to_string()))
}

/// Match model name against allowlist patterns.
/// Supports exact match and suffix wildcard (e.g. "claude-*").
pub fn is_model_allowed(model: &str, patterns: &[String]) -> bool {
    if patterns.is_empty() {
        return true;
    }
    patterns.iter().any(|p| {
        if let Some(prefix) = p.strip_suffix('*') { model.starts_with(prefix) } else { model == p }
    })
}

pub(crate) fn extract_credentials(headers: &axum::http::HeaderMap) -> Vec<String> {
    let mut creds = Vec::new();

    if let Some(val) = headers.get("x-api-key").and_then(|v| v.to_str().ok()) {
        let trimmed = val.trim();
        if !trimmed.is_empty() {
            creds.push(trimmed.to_string());
        }
    }

    if let Some(val) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        let trimmed = val.trim();
        if trimmed.len() > 6
            && trimmed.is_char_boundary(6)
            && trimmed[..6].eq_ignore_ascii_case("bearer")
            && trimmed.as_bytes()[6].is_ascii_whitespace()
        {
            let token = trimmed[6..].trim();
            if !token.is_empty() {
                creds.push(token.to_string());
            }
        }
    }

    creds
}

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}
