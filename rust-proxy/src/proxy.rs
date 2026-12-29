use crate::app_state::AppState;
use crate::auth;
use crate::circuit_breaker::{self, Admission};
use crate::concurrency_limit::ConcurrencyPermit;
use crate::failover::{self, FailoverTrigger};
use crate::ipc::RustToTsMessage;
use crate::rate_limit_cooldown;
use crate::responses::{self, ChatSseToResponsesSse};
use crate::routing::{self, RouteResult};
use crate::sse_observer::{ObservingSseStream, SseObserverHandle};
use crate::transform::{self, ModelRewriter};
use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri},
    response::Response,
};
use bytes::Bytes;
use futures::TryStreamExt;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::borrow::Cow;
use std::collections::HashSet;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

const HOP_BY_HOP_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "accept-encoding",
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

const CLIENT_CLOSED_REQUEST_STATUS: u16 = 499;
const CONFIG_SYNC_WAIT_TIMEOUT_SECS: u64 = 15;
const MAX_NON_STREAM_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const MAX_IPC_PAYLOAD_BYTES: usize = 4 * 1024 * 1024;
const MAX_CACHED_ERROR_BYTES: usize = 4 * 1024 * 1024;

const SENSITIVE_HEADERS: &[&str] = &[
    "authorization",
    "x-api-key",
    "x-goog-api-key",
    "api-key",
    "x-auth-token",
    "cookie",
    "set-cookie",
    "proxy-authorization",
];

pub(crate) fn is_sensitive_header(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SENSITIVE_HEADERS.contains(&lower.as_str())
}

/// 剥离 URL 中的 query、fragment 与 userinfo（username:password@），防止凭据落入日志。
pub(crate) fn sanitize_url(raw: &str) -> String {
    if let Ok(mut parsed) = reqwest::Url::parse(raw) {
        let _ = parsed.set_username("");
        let _ = parsed.set_password(None);
        parsed.set_query(None);
        parsed.set_fragment(None);
        return parsed.to_string();
    }
    let without_query = raw.split(['?', '#']).next().unwrap_or(raw);
    if let Some(scheme_end) = without_query.find("://") {
        let rest = &without_query[scheme_end + 3..];
        let authority_end = rest.find('/').unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        if let Some(at_pos) = authority.rfind('@') {
            return format!(
                "{}{}{}",
                &without_query[..scheme_end + 3],
                &authority[at_pos + 1..],
                &rest[authority_end..]
            );
        }
    }
    without_query.to_string()
}

fn truncate_ipc_payload(bytes: &[u8]) -> Option<String> {
    if bytes.is_empty() {
        return None;
    }
    if bytes.len() <= MAX_IPC_PAYLOAD_BYTES {
        return Some(String::from_utf8_lossy(bytes).into_owned());
    }
    let slice = &bytes[..MAX_IPC_PAYLOAD_BYTES];
    Some(format!(
        "{}\n...[truncated {} bytes]",
        String::from_utf8_lossy(slice),
        bytes.len() - MAX_IPC_PAYLOAD_BYTES
    ))
}

fn truncate_ipc_string(text: &str) -> String {
    if text.len() <= MAX_IPC_PAYLOAD_BYTES {
        return text.to_string();
    }
    let mut end = MAX_IPC_PAYLOAD_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n...[truncated {} bytes]", &text[..end], text.len() - end)
}

async fn read_bounded_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Bytes, String> {
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.without_url().to_string())? {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!("upstream response exceeded {max_bytes} bytes limit"));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(buf))
}

/// 为流式响应增加逐 chunk 空闲超时保护，防止僵死上游永久占用连接与并发槽位。
struct IdleTimeoutStream<S> {
    inner: S,
    idle_timeout: Option<std::time::Duration>,
    sleep: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl<S> IdleTimeoutStream<S> {
    fn new(inner: S, idle_timeout_ms: u64) -> Self {
        let idle_timeout =
            (idle_timeout_ms > 0).then(|| std::time::Duration::from_millis(idle_timeout_ms));
        let sleep = idle_timeout.map(|d| Box::pin(tokio::time::sleep(d)));
        Self { inner, idle_timeout, sleep }
    }
}

impl<S, E> futures::Stream for IdleTimeoutStream<S>
where
    S: futures::Stream<Item = Result<Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    type Item = Result<Bytes, String>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match Pin::new(&mut self.inner).poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                if let (Some(dur), Some(sleep)) = (self.idle_timeout, self.sleep.as_mut()) {
                    sleep.as_mut().reset(tokio::time::Instant::now() + dur);
                }
                Poll::Ready(Some(Ok(chunk)))
            }
            Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(err.to_string()))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => {
                if let Some(sleep) = self.sleep.as_mut()
                    && sleep.as_mut().poll(cx).is_ready()
                {
                    return Poll::Ready(Some(Err("upstream stream idle timeout".to_string())));
                }
                Poll::Pending
            }
        }
    }
}

/// 将并发 permit 绑定到下游 body 的生命周期；SSE 直到客户端/上游关闭才释放槽位。
struct ReleaseConcurrencyBody {
    inner: Body,
    _permit: ConcurrencyPermit,
}

impl http_body::Body for ReleaseConcurrencyBody {
    type Data = Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// Records a downstream disconnect when Axum drops the in-flight handler future.
/// The guard is armed only after RequestLog has entered the same IPC queue, so the
/// sequential TS consumer always has a row to update with the 499 terminal event.
struct ClientDisconnectLogGuard {
    ipc: Arc<crate::ipc::IpcSender>,
    request_id: String,
    armed: AtomicBool,
}

impl ClientDisconnectLogGuard {
    fn new(ipc: Arc<crate::ipc::IpcSender>, request_id: String) -> Self {
        Self { ipc, request_id, armed: AtomicBool::new(false) }
    }

    fn arm(&self) {
        self.armed.store(true, Ordering::Release);
    }

    fn disarm(&self) {
        self.armed.store(false, Ordering::Release);
    }
}

impl Drop for ClientDisconnectLogGuard {
    fn drop(&mut self) {
        if !self.armed.swap(false, Ordering::AcqRel) {
            return;
        }
        let disconnected_at =
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        self.ipc.send(RustToTsMessage::ResponseLog {
            request_id: self.request_id.clone(),
            response_status: CLIENT_CLOSED_REQUEST_STATUS,
            response_status_text: "Client Closed Request".to_string(),
            response_headers: serde_json::json!({}),
            response_body_bytes: 0,
            first_chunk_at: None,
            first_token_at: None,
            completed_at: Some(disconnected_at),
            has_streaming_content: false,
            response_model: None,
            stop_reason: None,
            input_tokens: None,
            output_tokens: None,
            total_tokens: None,
            cache_creation_input_tokens: None,
            cache_read_input_tokens: None,
            cached_input_tokens: None,
            response_payload: Some("客户端在响应完成前断开连接".to_string()),
            disconnect_source: Some("client".to_string()),
            disconnected_at: Some(disconnected_at),
        });
    }
}

fn hop_by_hop_set() -> &'static HashSet<String> {
    use std::sync::OnceLock;
    static SET: OnceLock<HashSet<String>> = OnceLock::new();
    SET.get_or_init(|| HOP_BY_HOP_HEADERS.iter().map(|s| s.to_string()).collect())
}

fn build_forward_headers(
    original_headers: &HeaderMap,
    route: &RouteResult,
) -> reqwest::header::HeaderMap {
    let hop_by_hop = hop_by_hop_set();
    let mut fwd = reqwest::header::HeaderMap::new();

    for (key, value) in original_headers.iter() {
        let name = key.as_str();
        // 剥离 hop-by-hop 头及全部敏感鉴权/Cookie 头（含 x-goog-api-key/api-key/x-auth-token）
        if hop_by_hop.contains(name) || is_sensitive_header(name) {
            continue;
        }
        if let Ok(v) = value.to_str()
            && let (Ok(hname), Ok(val)) = (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                reqwest::header::HeaderValue::from_str(v),
            )
        {
            let _ = fwd.insert(hname, val);
        }
    }

    if let (Some(header), Some(value)) = (&route.auth_header, &route.auth_value) {
        if let (Ok(name), Ok(val)) = (
            reqwest::header::HeaderName::from_bytes(header.as_bytes()),
            reqwest::header::HeaderValue::from_str(value),
        ) {
            let _ = fwd.insert(name, val);
        } else {
            warn!("Invalid upstream auth header/value configured for {}", route.channel_name);
        }
    }

    fwd
}

fn redacted_headers(headers: &HeaderMap) -> Value {
    let mut values = Map::new();
    for (name, value) in headers {
        let value = if is_sensitive_header(name.as_str()) {
            "[REDACTED]".to_string()
        } else {
            String::from_utf8_lossy(value.as_bytes()).into_owned()
        };
        values.insert(name.to_string(), Value::String(value));
    }
    Value::Object(values)
}

pub(crate) fn redacted_reqwest_headers(headers: &reqwest::header::HeaderMap) -> Value {
    let mut values = Map::new();
    for (name, value) in headers {
        let value = if is_sensitive_header(name.as_str()) {
            "[REDACTED]".to_string()
        } else {
            String::from_utf8_lossy(value.as_bytes()).into_owned()
        };
        values.insert(name.to_string(), Value::String(value));
    }
    Value::Object(values)
}

pub async fn proxy_handler(
    State(state): State<Arc<AppState>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, StatusCode> {
    let request_id = uuid::Uuid::new_v4().to_string();
    let created_at =
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    let disconnect_guard = ClientDisconnectLogGuard::new(state.ipc.clone(), request_id.clone());
    let result = proxy_handler_inner(
        state,
        method,
        uri,
        headers,
        body,
        request_id,
        created_at,
        &disconnect_guard,
    )
    .await;
    disconnect_guard.disarm();
    result
}

#[allow(clippy::too_many_arguments)]
async fn proxy_handler_inner(
    state: Arc<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
    request_id: String,
    created_at: u64,
    disconnect_guard: &ClientDisconnectLogGuard,
) -> Result<Response, StatusCode> {
    if !state
        .wait_for_config_sync_timeout(std::time::Duration::from_secs(CONFIG_SYNC_WAIT_TIMEOUT_SECS))
        .await
    {
        warn!("Timed out waiting for initial config sync from TS bridge");
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }

    let _t_start = Instant::now();

    let pathname = uri.path();
    let search = uri.query().unwrap_or("");

    // 入口拦截目录穿越段（`..` / `%2e%2e` / `\`），防止认证客户端携带上游凭据越出 targetBaseUrl 路径前缀
    if routing::has_path_traversal(pathname) {
        warn!(method = %method, path = pathname, "Rejected path traversal attempt");
        return Err(StatusCode::BAD_REQUEST);
    }

    // 鉴权优先于大请求体解析与路由解析，防止未认证请求通过 404/401 枚举隐藏渠道或放大解析开销
    let auth_result = {
        let rt = state.routing.read().await;
        match auth::authenticate(&headers, &state.gateway_admin_key, &rt.api_keys) {
            Ok(a) => a,
            Err((status, msg)) => {
                warn!("Auth failed: {msg}");
                return Err(status);
            }
        }
    };

    let (stripped_path, forced_type) = routing::parse_type_forced_prefix(pathname);
    let (model, client_requested_stream) = if method == Method::POST {
        extract_model_and_stream_from_body(&body)
    } else {
        (String::new(), false)
    };

    // Enforce per-key model allowlist
    if !auth_result.allowed_models.is_empty() {
        if model.is_empty() || model == "unknown" {
            warn!("Cannot determine request model for API key with model restrictions");
            return Err(StatusCode::FORBIDDEN);
        }
        if !auth::is_model_allowed(&model, &auth_result.allowed_models) {
            warn!("Model '{model}' not in API key allowlist");
            return Err(StatusCode::FORBIDDEN);
        }
    }

    let (initial_route, failover_policy, timeouts) = {
        let rt = state.routing.read().await;
        let initial_route = resolve_route(
            &stripped_path,
            search,
            &model,
            forced_type.clone(),
            &rt.providers,
            &rt.aliases,
        );
        let failover_policy = rt.failover.clone();
        let timeouts = rt.timeouts.clone();
        (initial_route, failover_policy, timeouts)
    };

    let initial_route = match initial_route {
        Some(r) => r,
        None => {
            let headers = redacted_headers(&headers);
            let preview_len = body.len().min(4 * 1024);
            let body_preview = String::from_utf8_lossy(&body[..preview_len]);
            warn!(
                method = %method,
                path = pathname,
                model,
                headers = %headers,
                body_preview = %body_preview,
                "No route found"
            );
            return Err(StatusCode::NOT_FOUND);
        }
    };

    // Authoritative provider type for this request (from the resolved initial route).
    // All failover fallbacks are constrained to this type so an Anthropic request can
    // never be forwarded to an OpenAI upstream (whose body format is incompatible) —
    // forwarding across types is always invalid, and the last same-type upstream's
    // error is what we want to surface to the client when everything fails.
    let request_type = initial_route.upstream_type.clone();

    // Collect all candidate routes (initial + potential fallbacks)
    let mut active_routes = vec![initial_route.clone()];
    let mut attempt_index: usize = 0;
    let mut retry_count: u32 = 0;

    // Failover observability: accumulate failed route labels + last trigger reason so the
    // request log can show the failover trajectory (matches TS `index.ts` semantics).
    let mut failed_route_chain: Vec<String> = Vec::new();
    let mut failover_reason: Option<String> = None;
    let mut initial_response_status: Option<u16> = None;
    let mut initial_response_status_text: Option<String> = None;
    let mut initial_completed_at: Option<u64> = None;
    // 链上最后一个真实收到的上游错误响应快照:当后续渠道只出网络错误/超时/全部冷却
    // 耗尽时,回传该响应而不是网关自造的 502/504,保证客户端拿到真实的 HTTP 错误。
    let mut last_upstream_error: Option<CachedUpstreamError> = None;
    let mut initial_rate_limit_snapshot_sent = false;
    let mut request_log_emitted = false;
    let rate_limit_cooldown_enabled =
        failover_policy.enabled && failover_policy.retry_on_status_codes.contains(&429);

    loop {
        if attempt_index >= active_routes.len() {
            warn!("All routes exhausted for {}", pathname);
            if let Some(cached) = last_upstream_error.as_ref() {
                return Ok(return_cached_upstream_error(&state, &request_id, created_at, cached));
            }
            emit_terminal_response_log(
                &state,
                &request_id,
                created_at,
                502,
                "BAD_GATEWAY",
                serde_json::json!({}),
                Some(format!("所有上游路由均已失败: {pathname}")),
                0,
                None,
                None,
            );
            return Err(StatusCode::BAD_GATEWAY);
        }

        let route = active_routes[attempt_index].clone();
        let is_retry = attempt_index == 0 && retry_count > 0;
        let route_model = rate_limit_cooldown::route_model(
            route.upstream_request_model.as_deref().or(route.resolved_model.as_deref()),
            &model,
        );

        let t_total = Instant::now();

        // ── OpenAI Responses API handling ──────────────────────────────
        let is_responses = responses::is_responses_request(&stripped_path, &route.target_url);
        let responses_mode = route.responses_mode.as_ref();
        let mut converting_responses = false;

        let responses_blocked = is_responses
            && matches!(responses_mode, Some(crate::config::OpenAiResponsesMode::Disabled) | None);

        if !responses_blocked
            && is_responses
            && matches!(responses_mode, Some(crate::config::OpenAiResponsesMode::ChatCompat))
        {
            converting_responses = true;
        }

        let target_url = if converting_responses {
            responses::rewrite_responses_to_chat_url(&route.target_url)
        } else {
            route.target_url.clone()
        };

        let fwd_headers = build_forward_headers(&headers, &route);

        // 先判断 Responses 支持度、429 冷却、建连熔断，全部通过后再占并发槽与改写大请求体，
        // 避免跳过路由白占并发槽及对 50MB 请求体做无谓解析拷贝。
        if responses_blocked {
            let was_fallback = attempt_index > 0;
            warn!(
                "Responses API unsupported on {} (responsesMode={:?}), trying next route",
                route.channel_name, responses_mode
            );
            if advance_to_next_route(
                &mut active_routes,
                &mut attempt_index,
                &failover_policy,
                &model,
                &state,
                pathname,
                search,
                request_type.clone(),
                &stripped_path,
            )
            .await
            {
                let label = describe_route(&route);
                if !failed_route_chain.contains(&label) {
                    failed_route_chain.push(label);
                }
                failover_reason = Some("responses_unsupported".to_string());
                if initial_response_status.is_none() {
                    initial_response_status = Some(501);
                    initial_response_status_text = Some("Not Implemented".to_string());
                    initial_completed_at = Some(
                        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis()
                            as u64,
                    );
                }
                send_request_log(
                    &state,
                    &request_id,
                    created_at,
                    &method,
                    &uri,
                    pathname,
                    &route,
                    &target_url,
                    &model,
                    route_model,
                    &headers,
                    &fwd_headers,
                    &body,
                    &body,
                    auth_result.api_key_id.clone(),
                    auth_result.api_key_name.clone(),
                    if was_fallback { Some(describe_route(&initial_route)) } else { None },
                    failed_route_chain.clone(),
                    failover_reason.clone(),
                    initial_response_status,
                    initial_response_status_text.clone(),
                    initial_completed_at,
                    if was_fallback { Some(initial_route.channel_name.clone()) } else { None },
                    if was_fallback {
                        Some(initial_route.resolved_model.clone().unwrap_or_else(|| model.clone()))
                    } else {
                        None
                    },
                    retry_count,
                );
                request_log_emitted = true;
                disconnect_guard.arm();
                retry_count = 0;
                continue;
            }

            // 所有路由都不支持 Responses API: 确保先有 RequestLog 再补发 501 终态 ResponseLog。
            if !request_log_emitted {
                send_request_log(
                    &state,
                    &request_id,
                    created_at,
                    &method,
                    &uri,
                    pathname,
                    &route,
                    &target_url,
                    &model,
                    route_model,
                    &headers,
                    &fwd_headers,
                    &body,
                    &body,
                    auth_result.api_key_id.clone(),
                    auth_result.api_key_name.clone(),
                    if was_fallback { Some(describe_route(&initial_route)) } else { None },
                    failed_route_chain.clone(),
                    failover_reason.clone(),
                    Some(501),
                    Some("Not Implemented".to_string()),
                    None,
                    if was_fallback { Some(initial_route.channel_name.clone()) } else { None },
                    if was_fallback {
                        Some(initial_route.resolved_model.clone().unwrap_or_else(|| model.clone()))
                    } else {
                        None
                    },
                    retry_count,
                );
            }
            let message = format!(
                "渠道 {} 未启用 OpenAI Responses API（responsesMode={:?}），无法转发该请求",
                route.channel_name, responses_mode
            );
            let payload = serde_json::json!({
                "error": {
                    "message": message,
                    "type": "not_implemented_error",
                    "code": "responses_not_supported",
                    "param": null,
                },
            });
            let body_text = payload.to_string();
            emit_terminal_response_log(
                &state,
                &request_id,
                created_at,
                501,
                "NOT_IMPLEMENTED",
                serde_json::json!({}),
                Some(body_text.clone()),
                body_text.len() as u64,
                route.resolved_model.clone(),
                None,
            );
            return Ok(Response::builder()
                .status(StatusCode::NOT_IMPLEMENTED)
                .header("content-type", "application/json")
                .body(Body::from(body_text))
                .unwrap_or_else(|_| Response::new(Body::empty())));
        }

        if let Some(remaining) = state.rate_limit_cooldowns.remaining(
            &route.channel_name,
            route_model,
            rate_limit_cooldown_enabled,
        ) {
            let retry_after_seconds = rate_limit_cooldown::retry_after_seconds(remaining);
            let was_fallback = attempt_index > 0;
            if advance_to_next_route(
                &mut active_routes,
                &mut attempt_index,
                &failover_policy,
                &model,
                &state,
                pathname,
                search,
                request_type.clone(),
                &stripped_path,
            )
            .await
            {
                let label = describe_route(&route);
                if !failed_route_chain.contains(&label) {
                    failed_route_chain.push(label);
                }
                failover_reason = Some(format!(
                    "429 冷却中：渠道 {}，模型 {}，剩余 {} 秒",
                    route.channel_name, route_model, retry_after_seconds
                ));

                send_request_log(
                    &state,
                    &request_id,
                    created_at,
                    &method,
                    &uri,
                    pathname,
                    &route,
                    &target_url,
                    &model,
                    route_model,
                    &headers,
                    &fwd_headers,
                    &body,
                    &body,
                    auth_result.api_key_id.clone(),
                    auth_result.api_key_name.clone(),
                    if was_fallback { Some(describe_route(&initial_route)) } else { None },
                    failed_route_chain.clone(),
                    failover_reason.clone(),
                    initial_response_status,
                    initial_response_status_text.clone(),
                    initial_completed_at,
                    if was_fallback { Some(initial_route.channel_name.clone()) } else { None },
                    if was_fallback {
                        Some(initial_route.resolved_model.clone().unwrap_or_else(|| model.clone()))
                    } else {
                        None
                    },
                    retry_count,
                );
                request_log_emitted = true;
                disconnect_guard.arm();
                warn!(
                    "Rate-limit cooldown active for {} ({route_model}), skipping for {retry_after_seconds}s",
                    route.channel_name
                );
                retry_count = 0;
                continue;
            }

            warn!(
                "All candidate routes in rate-limit cooldown; bypassing cooldown for {} ({}) as last resort",
                route.channel_name, route_model
            );
        }

        let circuit_key = circuit_breaker::route_key(&route.channel_name, &target_url);
        let circuit_enabled = failover_policy.enabled
            && failover_policy.retry_on_network_error
            && failover_policy.circuit_breaker_enabled;
        match state
            .circuit_breaker
            .admit(&circuit_key, circuit_enabled, failover_policy.circuit_breaker_cooldown_ms)
            .await
        {
            Admission::Allow => {}
            Admission::HalfOpenProbe => {
                info!("Circuit half-open probe for {}", route.channel_name);
            }
            Admission::SkipOpen => {
                let label = describe_route(&route);
                if !failed_route_chain.contains(&label) {
                    failed_route_chain.push(label);
                }
                failover_reason = Some("circuit_open".to_string());
                if initial_response_status.is_none() {
                    initial_response_status = Some(503);
                    initial_response_status_text = Some("Circuit Open".to_string());
                    initial_completed_at = Some(
                        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis()
                            as u64,
                    );
                }

                let is_fallback = attempt_index > 0;
                send_request_log(
                    &state,
                    &request_id,
                    created_at,
                    &method,
                    &uri,
                    pathname,
                    &route,
                    &target_url,
                    &model,
                    route_model,
                    &headers,
                    &fwd_headers,
                    &body,
                    &body,
                    auth_result.api_key_id.clone(),
                    auth_result.api_key_name.clone(),
                    if is_fallback { Some(describe_route(&initial_route)) } else { None },
                    failed_route_chain.clone(),
                    failover_reason.clone(),
                    initial_response_status,
                    initial_response_status_text.clone(),
                    initial_completed_at,
                    if is_fallback { Some(initial_route.channel_name.clone()) } else { None },
                    if is_fallback {
                        Some(initial_route.resolved_model.clone().unwrap_or_else(|| model.clone()))
                    } else {
                        None
                    },
                    retry_count,
                );
                request_log_emitted = true;
                disconnect_guard.arm();
                warn!("Circuit open, skipping {}", route.channel_name);

                if advance_to_next_route(
                    &mut active_routes,
                    &mut attempt_index,
                    &failover_policy,
                    &model,
                    &state,
                    pathname,
                    search,
                    request_type.clone(),
                    &stripped_path,
                )
                .await
                {
                    retry_count = 0;
                    continue;
                }

                if let Some(cached) = last_upstream_error.as_ref() {
                    return Ok(return_cached_upstream_error(
                        &state,
                        &request_id,
                        created_at,
                        cached,
                    ));
                }
                emit_terminal_response_log(
                    &state,
                    &request_id,
                    created_at,
                    503,
                    "CIRCUIT_OPEN",
                    serde_json::json!({}),
                    Some(format!("上游路由熔断中: {}", route.channel_name)),
                    0,
                    None,
                    None,
                );
                return Err(StatusCode::SERVICE_UNAVAILABLE);
            }
        }

        // 并发准入放在可用性检查之后、发上游请求之前，避免被跳过的路由占槽或持槽 .await；
        // 所有候选满载兜底放行时走 acquire_unbounded 仍计入规则计数，防止持续超卖。
        let concurrency_rule = {
            let rt = state.routing.read().await;
            route.concurrency_rule_id.as_ref().and_then(|id| rt.concurrency_rules.get(id).cloned())
        };
        let mut concurrency_permit = if let Some(rule) = concurrency_rule.as_ref() {
            match state.concurrency_limits.try_acquire(
                &rule.id,
                rule.max_concurrency,
                &route.channel_name,
                route_model,
            ) {
                Some(permit) => Some(permit),
                None => {
                    let skipped =
                        format!("{} (并发规则 {} 已满)", describe_route(&route), rule.name);
                    failed_route_chain.push(skipped);
                    if advance_to_next_route(
                        &mut active_routes,
                        &mut attempt_index,
                        &failover_policy,
                        &model,
                        &state,
                        pathname,
                        search,
                        request_type.clone(),
                        &stripped_path,
                    )
                    .await
                    {
                        let current = state.concurrency_limits.current(&rule.id);
                        failover_reason = Some(format!(
                            "并发规则已满：渠道 {}，模型 {}，规则 {}，当前 {}/{}",
                            route.channel_name,
                            route_model,
                            rule.name,
                            current,
                            rule.max_concurrency
                        ));
                        continue;
                    }
                    warn!(
                        "All candidate routes are concurrency-limited; bypassing limit for {}",
                        route.channel_name
                    );
                    Some(state.concurrency_limits.acquire_unbounded(
                        &rule.id,
                        &route.channel_name,
                        route_model,
                    ))
                }
            }
        } else {
            Some(state.concurrency_limits.track(&route.channel_name, route_model))
        };

        // 仅在实际需要变换（Responses 兼容转换 / 模型名变化 / Anthropic system 或 claude_code_compat）
        // 时才解析并序列化 JSON，常规直通请求直接复用 Bytes 零拷贝。
        let request_body: Bytes =
            match prepare_upstream_body(&body, &model, &route, converting_responses) {
                Ok(b) => b,
                Err((status_u16, msg)) => {
                    warn!("Responses chat compat error: {msg}");
                    let status =
                        StatusCode::from_u16(status_u16).unwrap_or(StatusCode::BAD_REQUEST);
                    if request_log_emitted {
                        emit_terminal_response_log(
                            &state,
                            &request_id,
                            created_at,
                            status.as_u16(),
                            status.canonical_reason().unwrap_or("BAD_REQUEST"),
                            serde_json::json!({}),
                            Some(msg),
                            0,
                            route.resolved_model.clone(),
                            None,
                        );
                    }
                    return Err(status);
                }
            };

        let upstream_method =
            reqwest::Method::from_bytes(method.as_str().as_bytes()).unwrap_or(reqwest::Method::GET);

        let http_client = state.upstream_http_client().await;
        let mut upstream_req =
            http_client.request(upstream_method, &target_url).headers(fwd_headers.clone());

        if !request_body.is_empty() {
            upstream_req = upstream_req.body(request_body.clone());
        }

        let timeout_ms =
            select_first_byte_timeout(&route, pathname, client_requested_stream, &timeouts);
        let timeout_dur = std::time::Duration::from_millis(timeout_ms);

        info!(
            "Proxying {} {} → {} ({})",
            method,
            pathname,
            sanitize_url(&target_url),
            route.channel_name,
        );

        let is_fallback = attempt_index > 0;
        let failover_from = if is_fallback { Some(describe_route(&initial_route)) } else { None };
        let original_route_prefix =
            if is_fallback { Some(initial_route.channel_name.clone()) } else { None };
        let original_request_model = if is_fallback {
            Some(initial_route.resolved_model.clone().unwrap_or_else(|| model.clone()))
        } else {
            None
        };
        let request_model_for_log = &model;
        let upstream_request_model_for_log = route_model;

        send_request_log(
            &state,
            &request_id,
            created_at,
            &method,
            &uri,
            pathname,
            &route,
            &target_url,
            request_model_for_log,
            upstream_request_model_for_log,
            &headers,
            &fwd_headers,
            &request_body,
            &body,
            auth_result.api_key_id.clone(),
            auth_result.api_key_name.clone(),
            failover_from.clone(),
            failed_route_chain.clone(),
            failover_reason.clone(),
            initial_response_status,
            initial_response_status_text.clone(),
            initial_completed_at,
            original_route_prefix,
            original_request_model,
            retry_count,
        );
        request_log_emitted = true;
        disconnect_guard.arm();

        let t_send = Instant::now();
        let upstream_result = tokio::time::timeout(timeout_dur, upstream_req.send()).await;
        let t_ttfb = t_send.elapsed();

        match upstream_result {
            Ok(Ok(mut upstream_resp)) => {
                state.circuit_breaker.record_connect_success(&circuit_key).await;
                let status = upstream_resp.status().as_u16();
                let status_reason =
                    upstream_resp.status().canonical_reason().unwrap_or("OK").to_string();
                if initial_response_status.is_none() {
                    initial_response_status = Some(status);
                    initial_response_status_text = Some(status_reason.clone());
                    initial_completed_at = Some(
                        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis()
                            as u64,
                    );
                }
                if (200..300).contains(&status) {
                    state.rate_limit_cooldowns.record_success(&route.channel_name, route_model);
                    let is_sse_val = upstream_resp
                        .headers()
                        .get("content-type")
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|ct| ct.contains("text/event-stream"));
                    let resp_hdrs = upstream_resp.headers().clone();

                    let result = build_response(
                        upstream_resp,
                        &route,
                        converting_responses,
                        &model,
                        timeouts.response_idle_timeout_ms,
                        created_at,
                    )
                    .await;
                    let t_total = t_total.elapsed();

                    let rh = redacted_reqwest_headers(&resp_hdrs);

                    let result = match result {
                        Ok(r) => r,
                        Err(BuildResponseError::Status(err_status)) => {
                            emit_terminal_response_log(
                                &state,
                                &request_id,
                                created_at,
                                err_status.as_u16(),
                                err_status.canonical_reason().unwrap_or("INTERNAL_SERVER_ERROR"),
                                rh,
                                Some("构造上游响应失败".to_string()),
                                0,
                                route.resolved_model.clone(),
                                None,
                            );
                            return Err(err_status);
                        }
                        Err(BuildResponseError::UpstreamDisconnected(error)) => {
                            emit_terminal_response_log(
                                &state,
                                &request_id,
                                created_at,
                                502,
                                "Upstream Disconnected",
                                rh,
                                Some(format!("读取上游响应时连接中断: {error}")),
                                0,
                                route.resolved_model.clone(),
                                Some("upstream"),
                            );
                            return Err(StatusCode::BAD_GATEWAY);
                        }
                    };

                    let ResponseWithUsage {
                        mut response,
                        usage,
                        stop_reason,
                        body_bytes,
                        body_content,
                        sse_observer,
                    } = result;
                    let resp_model = route.resolved_model.clone();
                    let resp_hdrs = rh.clone();
                    let ttfb_ms = t_ttfb.as_millis() as u64;
                    let first_chunk = created_at.checked_add(ttfb_ms);
                    {
                        let now = SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as u64;
                        let (input_tokens, output_tokens, total_tokens) =
                            extract_token_counts(&usage);
                        let cache = extract_cache_tokens(&usage);
                        state.ipc.send(RustToTsMessage::ResponseLog {
                            request_id: request_id.clone(),
                            response_status: status,
                            response_status_text: status_reason.clone(),
                            response_headers: rh,
                            response_body_bytes: body_bytes,
                            first_chunk_at: first_chunk,
                            first_token_at: first_chunk,
                            // SSE 流刚建立时尚未结束，completed_at 留给流结束后的终态日志填充
                            completed_at: if sse_observer.is_some() { None } else { Some(now) },
                            has_streaming_content: is_sse_val,
                            response_model: resp_model.clone(),
                            stop_reason,
                            input_tokens,
                            output_tokens,
                            total_tokens,
                            cache_creation_input_tokens: cache.cache_creation,
                            cache_read_input_tokens: cache.cache_read,
                            cached_input_tokens: cache.cached,
                            response_payload: body_content.as_deref().map(truncate_ipc_string),
                            disconnect_source: None,
                            disconnected_at: None,
                        });
                    }
                    if let Some(handle) = sse_observer {
                        let ipc = state.ipc.clone();
                        let rid = request_id.clone();
                        let hdrs = resp_hdrs;
                        let ok_status = status;
                        let ok_reason = status_reason;
                        tokio::spawn(async move {
                            handle.notify.notified().await;
                            let obs_opt = {
                                let mut guard =
                                    handle.observer.lock().unwrap_or_else(|e| e.into_inner());
                                guard.take()
                            };
                            if let Some(mut obs) = obs_opt {
                                let (usage, body_text) = obs.finish_and_extract();
                                let disconnect_source =
                                    obs.disconnect_source.map(ToString::to_string);
                                let disconnected_at = obs.disconnected_at_ms;
                                let (final_status, final_status_text) = match obs.disconnect_source
                                {
                                    Some("client") => (
                                        CLIENT_CLOSED_REQUEST_STATUS,
                                        "Client Closed Request".to_string(),
                                    ),
                                    Some("upstream") => (502, "Upstream Disconnected".to_string()),
                                    _ => (ok_status, ok_reason),
                                };
                                let now = SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_millis() as u64;
                                ipc.send(RustToTsMessage::ResponseLog {
                                    request_id: rid,
                                    response_status: final_status,
                                    response_status_text: final_status_text,
                                    response_headers: hdrs,
                                    response_body_bytes: obs.total_bytes,
                                    first_chunk_at: obs.first_chunk_at_ms,
                                    first_token_at: obs.first_token_at_ms.or(obs.first_chunk_at_ms),
                                    completed_at: disconnected_at.or(Some(now)),
                                    has_streaming_content: true,
                                    response_model: resp_model,
                                    stop_reason: usage.stop_reason,
                                    input_tokens: usage.input_tokens,
                                    output_tokens: usage.output_tokens,
                                    total_tokens: usage.total_tokens,
                                    cache_creation_input_tokens: usage.cache_creation_input_tokens,
                                    cache_read_input_tokens: usage.cache_read_input_tokens,
                                    cached_input_tokens: usage.cached_input_tokens,
                                    response_payload: Some(body_text),
                                    disconnect_source,
                                    disconnected_at,
                                });
                            }
                        });
                    }
                    info!(
                        "{} {} → {} ({}): ttfb={:.0}ms total={:.0}ms status={}",
                        method,
                        pathname,
                        route.channel_name,
                        if is_retry { format!("retry {retry_count}") } else { "ok".into() },
                        t_ttfb.as_secs_f64() * 1000.0,
                        t_total.as_secs_f64() * 1000.0,
                        status,
                    );
                    if let Some(permit) = concurrency_permit.take() {
                        *response.body_mut() = Body::new(ReleaseConcurrencyBody {
                            inner: std::mem::take(response.body_mut()),
                            _permit: permit,
                        });
                    }
                    return Ok(response);
                }

                if status == 429 {
                    let retry_after = upstream_resp
                        .headers()
                        .get("retry-after")
                        .and_then(|value| value.to_str().ok());
                    let cooldown = state.rate_limit_cooldowns.record_429(
                        &route.channel_name,
                        route_model,
                        retry_after,
                        rate_limit_cooldown_enabled,
                    );
                    if !cooldown.is_zero() {
                        let retry_after_seconds =
                            rate_limit_cooldown::retry_after_seconds(cooldown);
                        if let Ok(value) =
                            reqwest::header::HeaderValue::from_str(&retry_after_seconds.to_string())
                        {
                            upstream_resp.headers_mut().insert("retry-after", value);
                        }
                        warn!(
                            "Rate limited by {} ({route_model}); cooling down for {retry_after_seconds}s",
                            route.channel_name
                        );
                    }
                }

                let trigger = FailoverTrigger::Status(status);
                {
                    let label = describe_route(&route);
                    if !failed_route_chain.contains(&label) {
                        failed_route_chain.push(label);
                    }
                    failover_reason = Some(match trigger {
                        FailoverTrigger::Status(429) => {
                            format!("HTTP 429：渠道 {}，模型 {}", route.channel_name, route_model)
                        }
                        _ => describe_trigger(&trigger),
                    });
                }
                if failover_policy.enabled
                    && failover::should_trigger_failover(&failover_policy, &trigger)
                {
                    let captured =
                        CachedUpstreamError::capture(upstream_resp, route.resolved_model.clone())
                            .await;
                    if failover::should_retry_same_route(&trigger)
                        && retry_count < failover_policy.retry_attempts
                    {
                        if let Ok(cached) = captured {
                            last_upstream_error = Some(cached);
                        }
                        retry_count += 1;
                        warn!(
                            "Status {status}, retrying same route ({retry_count}/{})",
                            failover_policy.retry_attempts
                        );
                        drop(concurrency_permit);
                        tokio::time::sleep(same_route_retry_backoff(retry_count)).await;
                        continue;
                    }
                    drop(concurrency_permit);
                    if advance_to_next_route(
                        &mut active_routes,
                        &mut attempt_index,
                        &failover_policy,
                        &model,
                        &state,
                        pathname,
                        search,
                        request_type.clone(),
                        &stripped_path,
                    )
                    .await
                    {
                        if status == 429
                            && !initial_rate_limit_snapshot_sent
                            && let Ok(cached) = captured.as_ref()
                        {
                            initial_rate_limit_snapshot_sent = true;
                            emit_initial_rate_limit_snapshot(
                                &state,
                                &request_id,
                                &route,
                                &target_url,
                                request_model_for_log,
                                &fwd_headers,
                                &request_body,
                                cached,
                            );
                        }
                        if let Ok(cached) = captured {
                            last_upstream_error = Some(cached);
                        }
                        retry_count = 0;
                        continue;
                    }

                    return match captured {
                        Ok(cached) => Ok(return_cached_upstream_error(
                            &state,
                            &request_id,
                            created_at,
                            &cached,
                        )),
                        Err(error) => {
                            emit_terminal_response_log(
                                &state,
                                &request_id,
                                created_at,
                                502,
                                "Upstream Disconnected",
                                serde_json::json!({}),
                                Some(format!("读取上游错误响应时连接中断: {error}")),
                                0,
                                route.resolved_model.clone(),
                                Some("upstream"),
                            );
                            Err(StatusCode::BAD_GATEWAY)
                        }
                    };
                }

                // 非 failover 错误状态码（如 3xx/400/401/403/404）：统一有界读体并经 redacted_headers 脱敏落库，
                // 不按 SSE 流放行，防止错误响应头泄密或提前释放并发许可。
                return match CachedUpstreamError::capture(
                    upstream_resp,
                    route.resolved_model.clone(),
                )
                .await
                {
                    Ok(cached) => {
                        Ok(return_cached_upstream_error(&state, &request_id, created_at, &cached))
                    }
                    Err(error) => {
                        emit_terminal_response_log(
                            &state,
                            &request_id,
                            created_at,
                            502,
                            "Upstream Disconnected",
                            serde_json::json!({}),
                            Some(format!("读取上游错误响应时连接中断: {error}")),
                            0,
                            route.resolved_model.clone(),
                            Some("upstream"),
                        );
                        Err(StatusCode::BAD_GATEWAY)
                    }
                };
            }
            Ok(Err(e)) => {
                let safe_err = e.without_url();
                let is_connect_error = safe_err.is_connect();
                let is_timeout = safe_err.is_timeout();
                if initial_response_status.is_none() {
                    initial_response_status = Some(if is_timeout { 504 } else { 502 });
                    initial_response_status_text = Some(
                        if is_timeout { "Gateway Timeout" } else { "Bad Gateway" }.to_string(),
                    );
                    initial_completed_at = Some(
                        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis()
                            as u64,
                    );
                }
                // 共享 Client 仅配置了 connect_timeout，因此 reqwest 层 is_timeout 也属建连故障，
                // 纳入熔断并归为 ConnectError 避免对黑洞上游无意义同路由重试。
                let trigger = if is_connect_error || is_timeout {
                    if is_connect_error {
                        FailoverTrigger::ConnectError(safe_err.to_string())
                    } else {
                        FailoverTrigger::Timeout
                    }
                } else {
                    FailoverTrigger::NetworkError(safe_err.to_string())
                };
                if is_connect_error || is_timeout {
                    let opened = state
                        .circuit_breaker
                        .record_connect_failure(
                            &circuit_key,
                            circuit_enabled,
                            failover_policy.circuit_breaker_failure_threshold,
                        )
                        .await;
                    if opened {
                        warn!(
                            "Circuit opened for {} after connect failure/timeout",
                            route.channel_name
                        );
                    }
                }
                {
                    let label = describe_route(&route);
                    if !failed_route_chain.contains(&label) {
                        failed_route_chain.push(label);
                    }
                    failover_reason = Some(describe_trigger(&trigger));
                }

                if failover_policy.enabled
                    && failover::should_trigger_failover(&failover_policy, &trigger)
                {
                    if !is_timeout
                        && failover::should_retry_same_route(&trigger)
                        && retry_count < failover_policy.retry_attempts
                    {
                        retry_count += 1;
                        warn!(
                            "{} — retrying ({}/{})",
                            trigger.kind_str(),
                            retry_count,
                            failover_policy.retry_attempts
                        );
                        drop(concurrency_permit);
                        tokio::time::sleep(same_route_retry_backoff(retry_count)).await;
                        continue;
                    }
                    drop(concurrency_permit);
                    if advance_to_next_route(
                        &mut active_routes,
                        &mut attempt_index,
                        &failover_policy,
                        &model,
                        &state,
                        pathname,
                        search,
                        request_type.clone(),
                        &stripped_path,
                    )
                    .await
                    {
                        retry_count = 0;
                        continue;
                    }
                }

                warn!("Upstream error: {safe_err}");
                if let Some(cached) = last_upstream_error.as_ref() {
                    return Ok(return_cached_upstream_error(
                        &state,
                        &request_id,
                        created_at,
                        cached,
                    ));
                }
                let (err_status, err_text) = if is_timeout {
                    (StatusCode::GATEWAY_TIMEOUT, "GATEWAY_TIMEOUT")
                } else {
                    (StatusCode::BAD_GATEWAY, "BAD_GATEWAY")
                };
                emit_terminal_response_log(
                    &state,
                    &request_id,
                    created_at,
                    err_status.as_u16(),
                    err_text,
                    serde_json::json!({}),
                    Some(format!("连接上游失败: {safe_err}")),
                    0,
                    None,
                    Some("upstream"),
                );
                return Err(err_status);
            }
            Err(_) => {
                // Timeout on first byte
                if initial_response_status.is_none() {
                    initial_response_status = Some(504);
                    initial_response_status_text = Some("Gateway Timeout".to_string());
                    initial_completed_at = Some(
                        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis()
                            as u64,
                    );
                }
                let trigger = FailoverTrigger::Timeout;
                {
                    let label = describe_route(&route);
                    if !failed_route_chain.contains(&label) {
                        failed_route_chain.push(label);
                    }
                    failover_reason = Some(describe_trigger(&trigger));
                }
                if failover_policy.enabled
                    && failover::should_trigger_failover(&failover_policy, &trigger)
                {
                    if failover::should_retry_same_route(&trigger)
                        && retry_count < failover_policy.retry_attempts
                    {
                        retry_count += 1;
                        warn!(
                            "Timeout — retrying ({}/{})",
                            retry_count, failover_policy.retry_attempts
                        );
                        drop(concurrency_permit);
                        tokio::time::sleep(same_route_retry_backoff(retry_count)).await;
                        continue;
                    }
                    drop(concurrency_permit);
                    if advance_to_next_route(
                        &mut active_routes,
                        &mut attempt_index,
                        &failover_policy,
                        &model,
                        &state,
                        pathname,
                        search,
                        request_type.clone(),
                        &stripped_path,
                    )
                    .await
                    {
                        retry_count = 0;
                        continue;
                    }
                }
                warn!("Upstream timeout");
                if let Some(cached) = last_upstream_error.as_ref() {
                    return Ok(return_cached_upstream_error(
                        &state,
                        &request_id,
                        created_at,
                        cached,
                    ));
                }
                emit_terminal_response_log(
                    &state,
                    &request_id,
                    created_at,
                    504,
                    "GATEWAY_TIMEOUT",
                    serde_json::json!({}),
                    Some("上游响应超时".to_string()),
                    0,
                    None,
                    None,
                );
                return Err(StatusCode::GATEWAY_TIMEOUT);
            }
        }
    }
}

fn same_route_retry_backoff(retry_count: u32) -> std::time::Duration {
    // 短退避（150ms / 300ms / 450ms，封顶 500ms），避免瞬时 5xx 0ms 连续重打放大抖动
    let ms = (u64::from(retry_count) * 150).min(500);
    std::time::Duration::from_millis(ms)
}

fn prepare_upstream_body(
    body: &Bytes,
    requested_model: &str,
    route: &RouteResult,
    converting_responses: bool,
) -> Result<Bytes, (u16, String)> {
    if body.is_empty() {
        return Ok(body.clone());
    }

    let upstream_model =
        route.upstream_request_model.as_deref().or(route.resolved_model.as_deref());
    let needs_model_rewrite = upstream_model.is_some_and(|m| !m.is_empty() && m != requested_model);
    let needs_anthropic_transform = transform::is_anthropic(&route.upstream_type)
        && (route.system_prompt.is_some() || route.claude_code_compat);

    if !converting_responses && !needs_model_rewrite && !needs_anthropic_transform {
        return Ok(body.clone());
    }

    let mut buf = if converting_responses {
        responses::convert_responses_to_chat_request(body)?
    } else {
        body.to_vec()
    };

    if needs_model_rewrite
        && let Some(resolved) = upstream_model
        && let Ok(mut json) = serde_json::from_slice::<serde_json::Value>(&buf)
    {
        json["model"] = serde_json::Value::String(resolved.to_string());
        buf = serde_json::to_vec(&json).unwrap_or(buf);
    }

    if needs_anthropic_transform
        && let Some(transformed) = transform::prepare_anthropic_request(
            &buf,
            route.system_prompt.as_deref(),
            route.claude_code_compat,
        )
    {
        buf = transformed;
    }

    Ok(Bytes::from(buf))
}

#[allow(clippy::too_many_arguments)]
async fn advance_to_next_route(
    active_routes: &mut Vec<RouteResult>,
    attempt_index: &mut usize,
    policy: &crate::config::GatewayFailoverPolicy,
    model: &str,
    state: &AppState,
    pathname: &str,
    search: &str,
    request_type: crate::config::UpstreamType,
    stripped_path: &str,
) -> bool {
    if *attempt_index + 1 < active_routes.len()
        || try_add_fallbacks(
            active_routes,
            policy,
            model,
            state,
            pathname,
            search,
            request_type,
            stripped_path,
        )
        .await
    {
        *attempt_index += 1;
        return true;
    }
    false
}

#[allow(clippy::too_many_arguments)]
async fn try_add_fallbacks(
    active_routes: &mut Vec<RouteResult>,
    policy: &crate::config::GatewayFailoverPolicy,
    model: &str,
    state: &AppState,
    pathname: &str,
    search: &str,
    request_type: crate::config::UpstreamType,
    stripped_path: &str,
) -> bool {
    use crate::config::{ModelFallbackMode, RoutingVisibility};

    if policy.max_fallback_attempts == 0 {
        return false;
    }
    let max_fallbacks = policy.max_fallback_attempts as usize;
    let already_added = active_routes.len().saturating_sub(1);
    if already_added >= max_fallbacks {
        return false;
    }
    let remaining_fallbacks = max_fallbacks - already_added;

    let rt = state.routing.read().await;
    let route_dedup_key =
        |r: &RouteResult| (r.channel_name.clone(), r.resolved_model.clone(), r.target_url.clone());
    let existing: HashSet<_> = active_routes.iter().map(route_dedup_key).collect();

    // 1) Virtual model / same-model fallback: resolve by model name
    let all_routes = routing::resolve_routes_by_model(
        pathname,
        search,
        model,
        Some(request_type.clone()),
        &rt.providers,
        &rt.aliases,
    );
    let mut candidates: Vec<RouteResult> =
        all_routes.into_iter().filter(|r| !existing.contains(&route_dedup_key(r))).collect();

    // 2) Custom per-model fallback models
    for fallback_model in &failover::get_custom_model_fallbacks(policy, model) {
        for r in routing::resolve_routes_by_model(
            pathname,
            search,
            fallback_model,
            Some(request_type.clone()),
            &rt.providers,
            &rt.aliases,
        ) {
            if !existing.contains(&route_dedup_key(&r)) {
                candidates.push(r);
            }
        }
    }

    // 3) Site policy: any_model — 按 priority 降序 + 渠道名升序稳定排序，且仅限同协议类型
    if policy.model_fallback_mode == ModelFallbackMode::AnyModel {
        let mut any_providers: Vec<(&String, &crate::config::ConfigEntry)> = rt
            .providers
            .iter()
            .filter(|(_, entry)| {
                entry.enabled
                    && entry.upstream_type == request_type
                    && entry.routing_visibility.as_ref() != Some(&RoutingVisibility::ExplicitOnly)
            })
            .collect();
        any_providers.sort_by(|a, b| b.1.priority.cmp(&a.1.priority).then_with(|| a.0.cmp(b.0)));
        for (name, entry) in any_providers {
            let candidate = routing::build_route_result(name, entry, pathname, search);
            if !existing.contains(&route_dedup_key(&candidate)) {
                candidates.push(candidate);
            }
        }
    }
    drop(rt);

    // Deduplicate and enforce maxFallbackAttempts
    let mut seen = existing;
    let mut added = 0;
    let mut new_routes = Vec::new();
    let circuit_enabled =
        policy.enabled && policy.retry_on_network_error && policy.circuit_breaker_enabled;
    for r in candidates {
        let key = route_dedup_key(&r);
        let candidate_model = rate_limit_cooldown::route_model(
            r.upstream_request_model.as_deref().or(r.resolved_model.as_deref()),
            model,
        );
        let cooling_down = state
            .rate_limit_cooldowns
            .remaining(
                &r.channel_name,
                candidate_model,
                policy.enabled && policy.retry_on_status_codes.contains(&429),
            )
            .is_some();
        let circuit_key = circuit_breaker::route_key(&r.channel_name, &r.target_url);
        let circuit_open = state
            .circuit_breaker
            .is_open(&circuit_key, circuit_enabled, policy.circuit_breaker_cooldown_ms)
            .await;
        let responses_unsupported = responses::is_responses_request(stripped_path, &r.target_url)
            && !matches!(
                r.responses_mode,
                Some(crate::config::OpenAiResponsesMode::Native)
                    | Some(crate::config::OpenAiResponsesMode::ChatCompat)
            );
        if !cooling_down
            && !circuit_open
            && !responses_unsupported
            && !seen.contains(&key)
            && added < remaining_fallbacks
        {
            seen.insert(key);
            new_routes.push(r);
            added += 1;
        }
    }

    if !new_routes.is_empty() {
        active_routes.extend(new_routes);
        true
    } else {
        false
    }
}

struct ResponseWithUsage {
    response: Response,
    usage: Option<serde_json::Value>,
    stop_reason: Option<String>,
    body_bytes: u64,
    body_content: Option<String>,
    sse_observer: Option<SseObserverHandle>,
}

enum BuildResponseError {
    Status(StatusCode),
    UpstreamDisconnected(String),
}

async fn build_response(
    upstream_resp: reqwest::Response,
    route: &RouteResult,
    converting_responses: bool,
    responses_model: &str,
    idle_timeout_ms: u64,
    created_at: u64,
) -> Result<ResponseWithUsage, BuildResponseError> {
    let status = StatusCode::from_u16(upstream_resp.status().as_u16())
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let upstream_headers = upstream_resp.headers().clone();

    let mut response_builder = Response::builder().status(status);
    let hop_by_hop = hop_by_hop_set();

    let is_sse = upstream_headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.contains("text/event-stream"));

    for (key, value) in upstream_headers.iter() {
        let name = key.as_str();
        if hop_by_hop.contains(name) {
            continue;
        }
        if let Ok(hname) = HeaderName::from_bytes(name.as_bytes())
            && let Ok(val) = HeaderValue::from_bytes(value.as_bytes())
        {
            response_builder = response_builder.header(hname, val);
        }
    }

    if is_sse {
        response_builder =
            response_builder.header("cache-control", "no-cache").header("x-accel-buffering", "no");
    }

    // Model name rewriting: if this is an alias route (has virtual_model) and
    // should hide the real model (return_real_model is false), rewrite the
    // upstream model name back to the alias in the response body.
    let rewriter = if let (Some(from), Some(to)) =
        (route.resolved_model.as_deref(), route.virtual_model.as_deref())
    {
        if !route.return_real_model && from != to { ModelRewriter::new(from, to) } else { None }
    } else {
        None
    };

    if converting_responses && !is_sse {
        // Non-streaming chat completions → Responses（保留上游非 hop-by-hop 头、应用模型回写并提取 usage）
        let body_bytes = read_bounded_bytes(upstream_resp, MAX_NON_STREAM_RESPONSE_BYTES)
            .await
            .map_err(BuildResponseError::UpstreamDisconnected)?;
        let converted = crate::responses::convert_chat_to_responses(&body_bytes)
            .map_err(|_| BuildResponseError::Status(StatusCode::INTERNAL_SERVER_ERROR))?;
        let raw_str = String::from_utf8_lossy(&converted).into_owned();
        let body_str = match rewriter {
            Some(rw) => rw.rewrite_chunk(&raw_str),
            None => raw_str,
        };
        let len = body_str.len() as u64;
        let (usage, stop_reason) = extract_usage_and_stop_reason(&body_str);
        let body_bytes_out = Bytes::from(body_str.clone());
        let response = response_builder
            .header("content-type", "application/json")
            .body(Body::from(body_bytes_out))
            .map_err(|_| BuildResponseError::Status(StatusCode::INTERNAL_SERVER_ERROR))?;
        return Ok(ResponseWithUsage {
            response,
            usage,
            stop_reason,
            body_bytes: len,
            body_content: Some(body_str),
            sse_observer: None,
        });
    }

    if is_sse {
        let observer_handle = SseObserverHandle::new(created_at);
        // 流式错误统一剥离 URL，避免 query 凭据泄露至日志
        let sanitized_stream =
            upstream_resp.bytes_stream().map_err(|e| e.without_url().to_string());
        let raw_stream = IdleTimeoutStream::new(sanitized_stream, idle_timeout_ms);
        let response = if converting_responses {
            let conv = ChatSseToResponsesSse::new(responses_model);
            let sse_stream = ResponsesSseStream::new(raw_stream, conv);
            let observed = ObservingSseStream::new(sse_stream, observer_handle.clone());
            response_builder
                .header("content-type", "text/event-stream")
                .body(Body::from_stream(observed))
        } else if let Some(rw) = rewriter {
            let body_stream = ModelRewriteStream::new(raw_stream, rw);
            let observed = ObservingSseStream::new(body_stream, observer_handle.clone());
            response_builder.body(Body::from_stream(observed))
        } else {
            let observed = ObservingSseStream::new(raw_stream, observer_handle.clone());
            response_builder.body(Body::from_stream(observed))
        }
        .map_err(|_| BuildResponseError::Status(StatusCode::INTERNAL_SERVER_ERROR))?;
        return Ok(ResponseWithUsage {
            response,
            usage: None,
            stop_reason: None,
            body_bytes: 0,
            body_content: None,
            sse_observer: Some(observer_handle),
        });
    }

    // Non-SSE: read bounded body, optionally rewrite model, extract usage & stop_reason in one pass
    let body_bytes = read_bounded_bytes(upstream_resp, MAX_NON_STREAM_RESPONSE_BYTES)
        .await
        .map_err(BuildResponseError::UpstreamDisconnected)?;
    let (response_bytes, body_str) = if let Some(rw) = rewriter {
        let rewritten = rw.rewrite_chunk(&String::from_utf8_lossy(&body_bytes));
        let out = Bytes::from(rewritten.clone());
        (out, rewritten)
    } else {
        let s = String::from_utf8_lossy(&body_bytes).into_owned();
        (body_bytes, s)
    };
    let len = response_bytes.len() as u64;
    let (usage, stop_reason) = extract_usage_and_stop_reason(&body_str);
    let response = response_builder
        .body(Body::from(response_bytes))
        .map_err(|_| BuildResponseError::Status(StatusCode::INTERNAL_SERVER_ERROR))?;
    Ok(ResponseWithUsage {
        response,
        usage,
        stop_reason,
        body_bytes: len,
        body_content: Some(body_str),
        sse_observer: None,
    })
}

fn extract_usage_and_stop_reason(body: &str) -> (Option<serde_json::Value>, Option<String>) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(body) else {
        return (None, None);
    };
    let usage = v.get("usage").cloned();
    let stop_reason = v
        .get("stop_reason")
        .or_else(|| v.get("status"))
        .and_then(|s| s.as_str())
        .map(ToString::to_string)
        .or_else(|| {
            v.get("choices")
                .and_then(|c| c.as_array())
                .and_then(|arr| arr.first())
                .and_then(|c| c.get("finish_reason"))
                .and_then(|s| s.as_str())
                .map(ToString::to_string)
        });
    (usage, stop_reason)
}

struct CacheTokens {
    cache_creation: Option<u32>,
    cache_read: Option<u32>,
    cached: Option<u32>,
}

fn clamp_u32(val: u64) -> u32 {
    val.min(u32::MAX as u64) as u32
}

fn extract_cache_tokens(usage: &Option<serde_json::Value>) -> CacheTokens {
    match usage {
        Some(u) => CacheTokens {
            cache_creation: u
                .get("cache_creation_input_tokens")
                .or(u.get("cacheCreationInputTokens"))
                .and_then(|v| v.as_u64().map(clamp_u32)),
            cache_read: u
                .get("cache_read_input_tokens")
                .or(u.get("cacheReadInputTokens"))
                .and_then(|v| v.as_u64().map(clamp_u32)),
            cached: u
                .get("cached_tokens")
                .or(u.get("cachedTokens"))
                .or_else(|| {
                    u.get("prompt_tokens_details")
                        .or_else(|| u.get("input_tokens_details"))
                        .and_then(|d| d.get("cached_tokens"))
                })
                .and_then(|v| v.as_u64().map(clamp_u32)),
        },
        None => CacheTokens { cache_creation: None, cache_read: None, cached: None },
    }
}

fn extract_token_counts(
    usage: &Option<serde_json::Value>,
) -> (Option<u32>, Option<u32>, Option<u32>) {
    match usage {
        Some(u) => (
            u.get("prompt_tokens")
                .or(u.get("input_tokens"))
                .and_then(|v| v.as_u64().map(clamp_u32)),
            u.get("completion_tokens")
                .or(u.get("output_tokens"))
                .and_then(|v| v.as_u64().map(clamp_u32)),
            u.get("total_tokens").and_then(|v| v.as_u64().map(clamp_u32)),
        ),
        None => (None, None, None),
    }
}

/// A stream wrapper that applies ModelRewriter to each chunk with a safe tail buffer
/// and preserves incomplete multi-byte UTF-8 sequences across chunk boundaries.
struct ModelRewriteStream<S> {
    inner: S,
    rewriter: ModelRewriter,
    pending_utf8: Vec<u8>,
    buffer: String,
    safe_tail: usize,
    drained: bool,
}

impl<S> ModelRewriteStream<S> {
    fn new(inner: S, rewriter: ModelRewriter) -> Self {
        let safe_tail = rewriter.min_safe_tail();
        Self {
            inner,
            rewriter,
            pending_utf8: Vec::new(),
            buffer: String::new(),
            safe_tail,
            drained: false,
        }
    }

    fn decode_into_buffer(&mut self, chunk: &[u8]) {
        self.pending_utf8.extend_from_slice(chunk);
        loop {
            match std::str::from_utf8(&self.pending_utf8) {
                Ok(valid) => {
                    self.buffer.push_str(valid);
                    self.pending_utf8.clear();
                    break;
                }
                Err(err) => {
                    let valid_up_to = err.valid_up_to();
                    if valid_up_to > 0 {
                        // SAFETY: std::str::from_utf8 guarantees `..valid_up_to` is valid UTF-8.
                        if let Ok(valid) = std::str::from_utf8(&self.pending_utf8[..valid_up_to]) {
                            self.buffer.push_str(valid);
                        }
                        self.pending_utf8.drain(..valid_up_to);
                    }
                    match err.error_len() {
                        Some(invalid_len) => {
                            // 真正非法字节序列：替换为 U+FFFD 后跳过
                            self.buffer.push('\u{FFFD}');
                            self.pending_utf8.drain(..invalid_len);
                        }
                        None => {
                            // 仅末尾 1..3 字节被 chunk 截断：留待下一 chunk 拼接
                            break;
                        }
                    }
                }
            }
        }
    }
}

impl<S, E> futures::Stream for ModelRewriteStream<S>
where
    S: futures::Stream<Item = Result<Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    type Item = Result<Bytes, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.drained {
            return Poll::Ready(None);
        }

        loop {
            match Pin::new(&mut self.inner).poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    self.decode_into_buffer(&chunk);
                    if self.buffer.len() > self.safe_tail {
                        let flush_end_raw = self.buffer.len() - self.safe_tail;
                        let flush_end = self.buffer.floor_char_boundary(flush_end_raw);
                        if flush_end > 0 {
                            let flush_part = self.buffer[..flush_end].to_string();
                            self.buffer.drain(..flush_end);
                            return Poll::Ready(Some(Ok(Bytes::from(
                                self.rewriter.rewrite_chunk(&flush_part),
                            ))));
                        }
                    }
                }
                Poll::Ready(Some(Err(e))) => {
                    return Poll::Ready(Some(Err(axum::Error::new(e.to_string()))));
                }
                Poll::Ready(None) => {
                    self.drained = true;
                    if !self.pending_utf8.is_empty() {
                        let leftover = std::mem::take(&mut self.pending_utf8);
                        self.buffer.push_str(&String::from_utf8_lossy(&leftover));
                    }
                    if !self.buffer.is_empty() {
                        let rewritten = self.rewriter.rewrite_chunk(&self.buffer);
                        self.buffer.clear();
                        return Poll::Ready(Some(Ok(Bytes::from(rewritten))));
                    }
                    return Poll::Ready(None);
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

struct ResponsesSseStream<S> {
    inner: S,
    converter: ChatSseToResponsesSse,
    pending: std::vec::IntoIter<String>,
}

impl<S> ResponsesSseStream<S> {
    fn new(inner: S, converter: ChatSseToResponsesSse) -> Self {
        Self { inner, converter, pending: Vec::new().into_iter() }
    }
}

impl<S, E> futures::Stream for ResponsesSseStream<S>
where
    S: futures::Stream<Item = Result<Bytes, E>> + Unpin,
    E: std::fmt::Display,
{
    type Item = Result<Bytes, axum::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        loop {
            if let Some(event) = self.pending.next() {
                return Poll::Ready(Some(Ok(Bytes::from(event))));
            }

            match Pin::new(&mut self.inner).poll_next(cx) {
                Poll::Ready(Some(Ok(chunk))) => {
                    let events = self.converter.feed(&chunk);
                    self.pending = events.into_iter();
                }
                Poll::Ready(Some(Err(e))) => {
                    return Poll::Ready(Some(Err(axum::Error::new(e.to_string()))));
                }
                Poll::Ready(None) => {
                    let events = self.converter.finish();
                    if events.is_empty() {
                        return Poll::Ready(None);
                    }
                    self.pending = events.into_iter();
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

fn resolve_route(
    pathname: &str,
    search: &str,
    model: &str,
    forced_type: Option<crate::config::UpstreamType>,
    providers: &std::collections::HashMap<String, crate::config::ConfigEntry>,
    aliases: &std::collections::HashMap<String, crate::config::AliasTarget>,
) -> Option<RouteResult> {
    if let Some(route) = routing::resolve_explicit_route(pathname, search, model, providers) {
        return Some(route);
    }
    let routes =
        routing::resolve_routes_by_model(pathname, search, model, forced_type, providers, aliases);
    routes.into_iter().next()
}

#[derive(Deserialize)]
struct RequestMeta<'a> {
    #[serde(default)]
    model: Option<Cow<'a, str>>,
    #[serde(default)]
    stream: Option<bool>,
}

fn extract_model_and_stream_from_body(body: &[u8]) -> (String, bool) {
    if body.is_empty() {
        return (String::new(), false);
    }
    serde_json::from_slice::<RequestMeta<'_>>(body)
        .ok()
        .map(|meta| {
            (meta.model.map(|m| m.into_owned()).unwrap_or_default(), meta.stream.unwrap_or(false))
        })
        .unwrap_or_default()
}

fn select_first_byte_timeout(
    _route: &RouteResult,
    pathname: &str,
    is_stream: bool,
    timeouts: &crate::config::GatewayTimeoutSettings,
) -> u64 {
    if pathname.contains("/images/generations") {
        timeouts.image_first_byte_timeout_ms
    } else if is_stream {
        timeouts.stream_first_byte_timeout_ms
    } else {
        timeouts.default_first_byte_timeout_ms
    }
}

/// Human-readable route label for failover chain logs: `channel` or `channel (model)`.
/// Matches TS `describeRoute` in `index.ts`.
fn describe_route(route: &RouteResult) -> String {
    match &route.resolved_model {
        Some(m) if !m.is_empty() => format!("{} ({})", route.channel_name, m),
        _ => route.channel_name.clone(),
    }
}

/// One-line failover trigger description for the request log.
fn describe_trigger(trigger: &failover::FailoverTrigger) -> String {
    match trigger {
        failover::FailoverTrigger::ConnectError(msg) => format!("connect_error: {msg}"),
        failover::FailoverTrigger::Status(status) => format!("HTTP {status}"),
        failover::FailoverTrigger::Timeout => "timeout".to_string(),
        failover::FailoverTrigger::NetworkError(msg) => format!("network_error: {msg}"),
    }
}

/// 链上最后一个真实收到的上游错误响应快照。failover 链路最终失败(后续渠道网络
/// 错误/超时/全部冷却耗尽)时回传它,保证客户端拿到真实的上游 HTTP 错误(状态码、
/// 头、含 Retry-After 的错误体),而不是网关自造的 502/504。
struct CachedUpstreamError {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
    response_model: Option<String>,
}

impl CachedUpstreamError {
    /// 消费上游错误响应并读全量 body 做快照（有界 4MB）。
    async fn capture(
        upstream_resp: reqwest::Response,
        response_model: Option<String>,
    ) -> Result<Self, String> {
        let status = upstream_resp.status();
        let headers = upstream_resp.headers().clone();
        let body = read_bounded_bytes(upstream_resp, MAX_CACHED_ERROR_BYTES).await?;
        Ok(Self { status, headers, body, response_model })
    }

    fn headers_json(&self) -> Value {
        redacted_headers(&self.headers)
    }

    fn body_content(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// 把快照透传给客户端(过滤 hop-by-hop 头,body 定长无需再写 content-length)。
    fn to_response(&self) -> Response {
        let mut builder = Response::builder().status(self.status);
        for (key, value) in self.headers.iter() {
            if hop_by_hop_set().contains(key.as_str()) {
                continue;
            }
            if let Ok(name) = HeaderName::from_bytes(key.as_str().as_bytes())
                && let Ok(val) = HeaderValue::from_bytes(value.as_bytes())
            {
                builder = builder.header(name, val);
            }
        }
        builder.body(Body::from(self.body.clone())).unwrap_or_else(|_| Response::new(Body::empty()))
    }
}

/// 回传缓存的上游错误响应,并补发终端响应日志(日志页才能看到结束时间与错误体)。
fn return_cached_upstream_error(
    state: &AppState,
    request_id: &str,
    created_at: u64,
    cached: &CachedUpstreamError,
) -> Response {
    emit_terminal_response_log(
        state,
        request_id,
        created_at,
        cached.status.as_u16(),
        "ERROR",
        cached.headers_json(),
        Some(cached.body_content()),
        cached.body.len() as u64,
        cached.response_model.clone(),
        None,
    );
    cached.to_response()
}

/// 429 会在自动故障转移时被消费；单独透过 IPC 保存，不能让最终 200 的响应覆盖它。
#[expect(
    clippy::too_many_arguments,
    reason = "Snapshot captures the full upstream attempt context"
)]
fn emit_initial_rate_limit_snapshot(
    state: &AppState,
    request_id: &str,
    route: &RouteResult,
    target_url: &str,
    request_model: &str,
    forward_headers: &reqwest::header::HeaderMap,
    forwarded_body: &[u8],
    response: &CachedUpstreamError,
) {
    let headers = redacted_reqwest_headers(forward_headers);
    state.ipc.send(RustToTsMessage::InitialRateLimitSnapshot {
        request_id: request_id.to_string(),
        route_prefix: route.channel_name.clone(),
        target_url: sanitize_url(target_url),
        request_model: request_model.to_string(),
        forwarded_payload: truncate_ipc_payload(forwarded_body),
        forward_headers: headers,
        response_headers: response.headers_json(),
        response_payload: Some(truncate_ipc_string(&response.body_content())),
        response_payload_truncated: response.body.len() > MAX_IPC_PAYLOAD_BYTES,
    });
}

#[allow(clippy::too_many_arguments)]
fn send_request_log(
    state: &AppState,
    request_id: &str,
    created_at: u64,
    method: &Method,
    uri: &Uri,
    pathname: &str,
    route: &RouteResult,
    actual_target_url: &str,
    model: &str,
    upstream_request_model: &str,
    headers: &HeaderMap,
    fwd_headers: &reqwest::header::HeaderMap,
    forwarded_body: &[u8],
    original_body: &[u8],
    api_key_id: Option<String>,
    api_key_name: Option<String>,
    failover_from: Option<String>,
    failover_chain: Vec<String>,
    failover_reason: Option<String>,
    initial_response_status: Option<u16>,
    initial_response_status_text: Option<String>,
    initial_completed_at: Option<u64>,
    original_route_prefix: Option<String>,
    original_request_model: Option<String>,
    retry_attempt: u32,
) {
    let rid = request_id.to_string();
    let m = method.to_string();
    let p = pathname.to_string();
    let fu = sanitize_url(&uri.to_string());
    let tu = sanitize_url(actual_target_url);
    let rp = route.channel_name.clone();
    let rm = model.to_string();
    let urm = upstream_request_model.to_string();
    let ut = format!("{:?}", route.upstream_type).to_lowercase();
    let oh = redacted_headers(headers);
    let fh = redacted_reqwest_headers(fwd_headers);
    let fp = truncate_ipc_payload(forwarded_body);
    let op = truncate_ipc_payload(original_body);

    state.ipc.send(RustToTsMessage::RequestLog {
        request_id: rid,
        created_at,
        method: m,
        route_prefix: rp,
        upstream_type: ut,
        path: p,
        url: fu,
        target_url: tu,
        request_model: rm,
        upstream_request_model: Some(urm),
        original_payload: op,
        forwarded_payload: fp,
        original_headers: oh,
        forward_headers: fh,
        api_key_id,
        api_key_name,
        source_request_type: "chat_completion".to_string(),
        failover_from,
        failover_chain,
        failover_reason,
        initial_response_status,
        initial_response_status_text,
        initial_completed_at,
        original_route_prefix,
        original_request_model,
        retry_attempt,
    });
}

#[allow(clippy::too_many_arguments)]
fn emit_terminal_response_log(
    state: &AppState,
    request_id: &str,
    created_at: u64,
    status: u16,
    status_text: &str,
    response_headers: serde_json::Value,
    body_content: Option<String>,
    body_bytes: u64,
    response_model: Option<String>,
    disconnect_source: Option<&str>,
) {
    let (usage, stop_reason) =
        body_content.as_deref().map(extract_usage_and_stop_reason).unwrap_or((None, None));
    let (input_tokens, output_tokens, total_tokens) = extract_token_counts(&usage);
    let cache = extract_cache_tokens(&usage);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;

    let disconnect_source = disconnect_source.map(ToString::to_string);
    let disconnected_at = disconnect_source.as_ref().map(|_| now);
    state.ipc.send(RustToTsMessage::ResponseLog {
        request_id: request_id.to_string(),
        response_status: status,
        response_status_text: status_text.to_string(),
        response_headers,
        response_body_bytes: body_bytes,
        first_chunk_at: Some(created_at),
        first_token_at: Some(created_at),
        completed_at: Some(now),
        has_streaming_content: false,
        response_model,
        stop_reason,
        input_tokens,
        output_tokens,
        total_tokens,
        cache_creation_input_tokens: cache.cache_creation,
        cache_read_input_tokens: cache.cache_read,
        cached_input_tokens: cache.cached,
        response_payload: body_content.as_deref().map(truncate_ipc_string),
        disconnect_source,
        disconnected_at,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn client_disconnect_guard_emits_499_with_source_and_timestamp() {
        let (sender, mut receiver) = crate::ipc::IpcSender::test_channel();
        let guard = ClientDisconnectLogGuard::new(Arc::new(sender), "request-1".to_string());
        guard.arm();
        drop(guard);

        let message = receiver.recv().await.expect("client disconnect log");
        match message {
            RustToTsMessage::ResponseLog {
                request_id,
                response_status,
                disconnect_source,
                disconnected_at,
                completed_at,
                ..
            } => {
                assert_eq!(request_id, "request-1");
                assert_eq!(response_status, CLIENT_CLOSED_REQUEST_STATUS);
                assert_eq!(disconnect_source.as_deref(), Some("client"));
                assert!(disconnected_at.is_some());
                assert_eq!(completed_at, disconnected_at);
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }

    #[test]
    fn disarmed_client_disconnect_guard_emits_nothing() {
        let (sender, mut receiver) = crate::ipc::IpcSender::test_channel();
        let guard = ClientDisconnectLogGuard::new(Arc::new(sender), "request-2".to_string());
        guard.arm();
        guard.disarm();
        drop(guard);

        assert!(receiver.try_recv().is_err());
    }

    fn failover_test_state() -> AppState {
        use crate::app_state::RoutingTable;
        use crate::config::{
            ConfigEntry, GatewayFailoverPolicy, ModelConfig, ModelFallbackMode,
            OpenAiResponsesMode, SyncConfigPayload, UpstreamType,
        };

        let entry =
            |base: &str, model: &str, responses_mode: Option<OpenAiResponsesMode>| ConfigEntry {
                upstream_type: UpstreamType::OpenAI,
                target_base_url: base.to_string(),
                system_prompt: None,
                auth: None,
                models: Some(vec![ModelConfig {
                    model: model.to_string(),
                    upstream_model: None,
                    context: None,
                    extra: serde_json::Map::new(),
                }]),
                priority: 0,
                enabled: true,
                routing_visibility: None,
                responses_mode,
                extra_fields: None,
                provider_uuid: None,
                auto_sync_models: false,
                claude_code_compat: false,
                concurrency_rule_id: None,
            };

        let mut routing = RoutingTable::from_payload(SyncConfigPayload::default());
        routing.providers = std::collections::HashMap::from([
            (
                "primary".to_string(),
                entry("http://primary.example/v1", "gpt-5", Some(OpenAiResponsesMode::Native)),
            ),
            (
                "chat-only".to_string(),
                entry("http://chat-only.example/v1", "gpt-4", Some(OpenAiResponsesMode::Disabled)),
            ),
            (
                "compat".to_string(),
                entry("http://compat.example/v1", "gpt-4o", Some(OpenAiResponsesMode::ChatCompat)),
            ),
        ]);
        routing.failover = GatewayFailoverPolicy {
            enabled: true,
            retry_attempts: 0,
            model_fallback_mode: ModelFallbackMode::AnyModel,
            max_fallback_attempts: 5,
            custom_model_fallbacks: vec![],
            retry_on_timeout: true,
            retry_on_network_error: true,
            retry_on_status_codes: vec![429],
            retry_on_status_ranges: vec![],
            circuit_breaker_enabled: true,
            circuit_breaker_failure_threshold: 3,
            circuit_breaker_cooldown_ms: 10_000,
        };

        let (ipc, _rx) = crate::ipc::IpcSender::test_channel();
        AppState::new(routing, ipc)
    }

    fn resolve_initial(state: &AppState, model: &str) -> RouteResult {
        let rt = state.routing.try_read().expect("Routing lock");
        routing::resolve_routes_by_model(
            "/v1/responses",
            "",
            model,
            Some(crate::config::UpstreamType::OpenAI),
            &rt.providers,
            &rt.aliases,
        )
        .pop()
        .expect("initial route")
    }

    /// /v1/responses 请求的 fallback 候选必须排除 responsesMode=disabled 的渠道,
    /// 否则唯一可用渠道冷却/失败时会把请求转发给只会 501 的渠道。
    #[tokio::test]
    async fn responses_fallback_excludes_disabled_channels() {
        let state = failover_test_state();
        let policy = state.routing.read().await.failover.clone();
        let mut active_routes = vec![resolve_initial(&state, "gpt-5")];

        let added = try_add_fallbacks(
            &mut active_routes,
            &policy,
            "gpt-5",
            &state,
            "/v1/responses",
            "",
            crate::config::UpstreamType::OpenAI,
            "/v1/responses",
        )
        .await;

        assert!(added);
        let channels: Vec<&str> = active_routes.iter().map(|r| r.channel_name.as_str()).collect();
        assert!(
            !channels.contains(&"chat-only"),
            "disabled channel must be excluded: {channels:?}"
        );
        assert!(channels.contains(&"compat"), "chat_compat channel should be usable: {channels:?}");
    }

    /// 非 Responses 端点的请求不受 responsesMode 过滤限制,disabled 渠道仍可作为 fallback。
    #[tokio::test]
    async fn chat_fallback_keeps_disabled_channels() {
        let state = failover_test_state();
        let policy = state.routing.read().await.failover.clone();
        let mut active_routes = vec![resolve_initial(&state, "gpt-5")];

        let added = try_add_fallbacks(
            &mut active_routes,
            &policy,
            "gpt-5",
            &state,
            "/v1/chat/completions",
            "",
            crate::config::UpstreamType::OpenAI,
            "/v1/chat/completions",
        )
        .await;

        assert!(added);
        let channels: Vec<&str> = active_routes.iter().map(|r| r.channel_name.as_str()).collect();
        assert!(
            channels.contains(&"chat-only"),
            "chat requests should keep disabled-responses channel: {channels:?}"
        );
    }

    /// 全部候选都不可用(disabled 被排除、可用渠道冷却中)时不再添加 fallback,
    /// 调用方应忽略冷却放行最后一个渠道,而不是返回网关自造的 429。
    #[tokio::test]
    async fn responses_fallback_returns_false_when_only_cooldown_free_channel_is_disabled() {
        let state = failover_test_state();
        // 把两个支持 Responses 的渠道全部打入 429 冷却(any_model 候选不改写模型名,
        // 冷却按请求模型 gpt-5 查询)
        state.rate_limit_cooldowns.record_429("primary", "gpt-5", Some("30"), true);
        state.rate_limit_cooldowns.record_429("compat", "gpt-5", Some("30"), true);

        let policy = state.routing.read().await.failover.clone();
        let mut active_routes = vec![resolve_initial(&state, "gpt-5")];

        let added = try_add_fallbacks(
            &mut active_routes,
            &policy,
            "gpt-5",
            &state,
            "/v1/responses",
            "",
            crate::config::UpstreamType::OpenAI,
            "/v1/responses",
        )
        .await;

        assert!(!added, "no usable fallback should be added");
        assert_eq!(active_routes.len(), 1);
    }

    #[test]
    fn build_forward_headers_strips_client_auth_and_cookie_even_without_route_auth() {
        let mut incoming = HeaderMap::new();
        incoming.insert("authorization", HeaderValue::from_static("Bearer gateway-secret"));
        incoming.insert("x-api-key", HeaderValue::from_static("gateway-secret"));
        incoming.insert("cookie", HeaderValue::from_static("CONSOLE_COOKIE_NAME=v1:deadbeef"));
        incoming.insert("content-type", HeaderValue::from_static("application/json"));

        let route = RouteResult {
            channel_name: "no-auth".to_string(),
            upstream_type: crate::config::UpstreamType::OpenAI,
            target_url: "https://example.com/v1/chat/completions".to_string(),
            auth_header: None,
            auth_value: None,
            resolved_model: Some("gpt-5".to_string()),
            upstream_request_model: None,
            virtual_model: None,
            return_real_model: false,
            claude_code_compat: false,
            system_prompt: None,
            responses_mode: None,
            concurrency_rule_id: None,
        };

        let fwd = build_forward_headers(&incoming, &route);
        assert!(fwd.get("authorization").is_none());
        assert!(fwd.get("x-api-key").is_none());
        assert!(fwd.get("cookie").is_none());
        assert_eq!(fwd.get("content-type").unwrap(), "application/json");
    }

    #[test]
    fn redacted_headers_masks_all_sensitive_keys() {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", HeaderValue::from_static("Bearer secret"));
        headers.insert("x-api-key", HeaderValue::from_static("sk-123"));
        headers.insert("x-goog-api-key", HeaderValue::from_static("AIza-123"));
        headers.insert("cookie", HeaderValue::from_static("sid=1"));
        headers.insert("content-type", HeaderValue::from_static("application/json"));

        let redacted = redacted_headers(&headers);
        assert_eq!(redacted["authorization"], "[REDACTED]");
        assert_eq!(redacted["x-api-key"], "[REDACTED]");
        assert_eq!(redacted["x-goog-api-key"], "[REDACTED]");
        assert_eq!(redacted["cookie"], "[REDACTED]");
        assert_eq!(redacted["content-type"], "application/json");
    }

    #[test]
    fn build_forward_headers_strips_all_sensitive_headers_and_sanitizes_url() {
        let mut incoming = HeaderMap::new();
        incoming.insert("x-goog-api-key", HeaderValue::from_static("AIza-secret"));
        incoming.insert("api-key", HeaderValue::from_static("azure-secret"));
        incoming.insert("x-auth-token", HeaderValue::from_static("tok-secret"));
        incoming.insert("content-type", HeaderValue::from_static("application/json"));

        let route = RouteResult {
            channel_name: "no-auth".to_string(),
            upstream_type: crate::config::UpstreamType::OpenAI,
            target_url: "https://example.com/v1/chat/completions".to_string(),
            auth_header: None,
            auth_value: None,
            resolved_model: None,
            upstream_request_model: None,
            virtual_model: None,
            return_real_model: false,
            claude_code_compat: false,
            system_prompt: None,
            responses_mode: None,
            concurrency_rule_id: None,
        };
        let fwd = build_forward_headers(&incoming, &route);
        assert!(fwd.get("x-goog-api-key").is_none());
        assert!(fwd.get("api-key").is_none());
        assert!(fwd.get("x-auth-token").is_none());
        assert_eq!(fwd.get("content-type").unwrap(), "application/json");

        assert_eq!(
            sanitize_url("https://user:pass@api.example.com/v1/models?key=secret#frag"),
            "https://api.example.com/v1/models"
        );
    }

    #[tokio::test]
    async fn model_rewrite_stream_preserves_multibyte_utf8_across_chunks_and_long_models() {
        use futures::StreamExt;
        let long_real =
            "us.anthropic.claude-sonnet-4-20250514-v1:0-very-long-arn-suffix-1234567890";
        let rewriter = ModelRewriter::new(long_real, "my-alias").expect("rewriter");
        let payload = format!(r#"data: {{"model":"{long_real}","text":"你好世界🚀"}}"#);
        let bytes = payload.as_bytes();
        // 故意按 1 字节/chunk 切分，确保所有多字节 UTF-8 字符与长模型名均跨 chunk 边界
        let chunks: Vec<Result<Bytes, String>> =
            bytes.iter().map(|&b| Ok(Bytes::copy_from_slice(&[b]))).collect();
        let mut stream = ModelRewriteStream::new(futures::stream::iter(chunks), rewriter);
        let mut out = Vec::new();
        while let Some(item) = stream.next().await {
            out.extend_from_slice(&item.expect("chunk ok"));
        }
        let text = String::from_utf8(out).expect("valid utf8 without replacement chars");
        assert!(text.contains("你好世界🚀"), "got: {text}");
        assert!(text.contains("\"model\":\"my-alias\""), "got: {text}");
        assert!(!text.contains(long_real), "real model leaked: {text}");
    }
}
