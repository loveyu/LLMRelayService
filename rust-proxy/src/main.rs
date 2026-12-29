mod app_state;
mod auth;
mod circuit_breaker;
mod concurrency_limit;
mod config;
mod failover;
mod ipc;
mod logging;
mod provider_test;
mod proxy;
mod rate_limit_admin;
mod rate_limit_cooldown;
mod responses;
mod routing;
mod sse_observer;
mod transform;

use crate::app_state::{AppState, RoutingTable};
use crate::config::SyncConfigPayload;
use axum::{
    Json, Router,
    extract::DefaultBodyLimit,
    routing::{get, post},
};
use std::sync::Arc;
use tower_http::cors::{Any, CorsLayer};
use tracing::info;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // 轻量一次性子命令：供 TS 侧在无 curl 的 distroless 容器内经 HTTP/HTTPS/SOCKS5 代理拉取外部 JSON
    if std::env::args().nth(1).as_deref() == Some("--fetch-json") {
        return run_fetch_json_cli().await;
    }

    let _log_guard = logging::init()?;

    info!("Starting LRS Rust Proxy Engine");

    let bridge = ipc::IpcBridge::start().await?;
    info!("IPC bridge started");
    let config_rx = bridge.config_rx;
    let ipc_sender = bridge.sender;
    let ipc_shutdown = bridge.shutdown_handle;

    let routing = RoutingTable::from_payload(SyncConfigPayload::default());
    let app_state = Arc::new(AppState::new(routing, ipc_sender));

    let cors = CorsLayer::new().allow_origin(Any).allow_methods(Any).allow_headers(Any);

    // 请求体上限：默认 100MB，可通过 RUST_PROXY_MAX_BODY_BYTES 覆盖。
    // 10MB 对带图片的请求（codex responses 里 base64 图 + 长 system prompt + 上下文）不够，会 413。
    let max_body_bytes = std::env::var("RUST_PROXY_MAX_BODY_BYTES")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(100 * 1024 * 1024);

    const ADMIN_MAX_BODY_BYTES: usize = 16 * 1024;
    let admin_routes = Router::new()
        // 渠道连通性测试：本机 TS 控制台/OpenAPI 经此走 Rust 测试上游，TS 旧实现逐步废弃。
        .route("/admin/providers/{channel_name}/test", post(provider_test::test_provider_handler))
        .route("/admin/rate-limit-cooldowns", get(rate_limit_admin::list_cooldowns_handler))
        .route("/admin/rate-limit-cooldowns/clear", post(rate_limit_admin::clear_cooldowns_handler))
        .route("/admin/concurrency-rules", get(concurrency_rules_handler))
        .layer(axum::middleware::from_fn_with_state(app_state.clone(), require_admin_middleware))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(ADMIN_MAX_BODY_BYTES))
        .layer(DefaultBodyLimit::max(ADMIN_MAX_BODY_BYTES));

    let app = Router::new()
        .route("/health", get(health_handler))
        // 部分客户端会在配置 Base URL 时用 HEAD {base}/api/hello 探测服务可达性。
        // 类型强制前缀是 LRS 的公开入口，因此在本地终止探测，避免落入需要模型的代理路由。
        .route("/api/hello", get(health_handler))
        .route("/openai/api/hello", get(health_handler))
        .route("/anthropic/api/hello", get(health_handler))
        .route("/v1/models", get(models_handler))
        .route("/openai/v1/models", get(models_handler))
        .route("/anthropic/v1/models", get(models_handler))
        .fallback(proxy::proxy_handler)
        .layer(tower_http::limit::RequestBodyLimitLayer::new(max_body_bytes))
        // axum 的 body 提取器(Bytes/String/Json)另有 DefaultBodyLimit(默认仅 2MB),
        // 跟上面 tower-http 层是两套机制;必须同步抬高,否则大 body(图片)在提取阶段就被 413。
        .layer(DefaultBodyLimit::max(max_body_bytes))
        .merge(admin_routes)
        .layer(cors)
        .with_state(app_state.clone());

    // Listen for config updates from IPC
    tokio::spawn({
        let app_state = app_state.clone();
        let mut config_rx = config_rx;
        async move {
            while let Some(config) = config_rx.recv().await {
                info!(
                    "Config updated: {} providers, {} aliases, {} api keys",
                    config.providers.len(),
                    config.aliases.len(),
                    config.api_keys.len(),
                );
                if !config.failover.enabled || !config.failover.retry_on_status_codes.contains(&429)
                {
                    app_state.rate_limit_cooldowns.clear(None, None);
                }
                if !config.failover.enabled || !config.failover.circuit_breaker_enabled {
                    app_state.circuit_breaker.clear().await;
                } else {
                    let valid_keys: std::collections::HashSet<String> = config
                        .providers
                        .iter()
                        .filter(|(_, entry)| entry.enabled)
                        .map(|(name, entry)| {
                            circuit_breaker::route_key(name, &entry.target_base_url)
                        })
                        .collect();
                    app_state.circuit_breaker.retain_active_keys(&valid_keys).await;
                }
                app_state.test_requires_stream.write().await.clear();
                app_state.update_connect_timeout(config.timeouts.connect_timeout_ms).await;
                let new_routing = RoutingTable::from_payload(config);
                {
                    let mut rt = app_state.routing.write().await;
                    *rt = new_routing;
                }
                app_state.mark_config_synced().await;
            }
        }
    });

    let port = std::env::var("RUST_PROXY_PORT").unwrap_or_else(|_| "3301".to_string());
    let host = std::env::var("RUST_PROXY_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let addr = format!("{host}:{port}");
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    info!("Rust proxy listening on {addr}");

    axum::serve(listener, app).with_graceful_shutdown(shutdown_signal()).await?;
    ipc_shutdown.shutdown().await;

    info!("Rust proxy shut down gracefully");
    Ok(())
}

async fn require_admin_middleware(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if !provider_test::is_admin(req.headers(), &state.gateway_admin_key) {
        return (
            axum::http::StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "未授权" })),
        )
            .into_response();
    }
    next.run(req).await
}

fn collect_visible_models(
    rt: &RoutingTable,
    forced_type: Option<&config::UpstreamType>,
) -> std::collections::BTreeSet<String> {
    let mut model_set = std::collections::BTreeSet::new();
    for entry in rt.providers.values() {
        if !entry.enabled
            || entry.routing_visibility.as_ref() == Some(&config::RoutingVisibility::ExplicitOnly)
        {
            continue;
        }
        if let Some(expected) = forced_type
            && &entry.upstream_type != expected
        {
            continue;
        }
        if let Some(ref entry_models) = entry.models {
            for m in entry_models {
                model_set.insert(m.model.clone());
            }
        }
    }
    for (alias, target) in &rt.aliases {
        if !target.visible {
            continue;
        }
        let targets = target.targets.as_deref().unwrap_or(&[]);
        let has_enabled_target = if targets.is_empty() {
            provider_matches_type(&rt.providers, &target.provider, forced_type)
        } else {
            targets.iter().any(|t| provider_matches_type(&rt.providers, &t.provider, forced_type))
        };
        if has_enabled_target {
            model_set.insert(alias.clone());
        }
    }
    model_set
}

fn provider_matches_type(
    providers: &std::collections::HashMap<String, config::ConfigEntry>,
    reference: &str,
    forced_type: Option<&config::UpstreamType>,
) -> bool {
    let entry = providers
        .get(reference)
        .or_else(|| providers.values().find(|e| e.provider_uuid.as_deref() == Some(reference)));
    let Some(entry) = entry else {
        return false;
    };
    if !entry.enabled {
        return false;
    }
    forced_type.is_none_or(|expected| &entry.upstream_type == expected)
}

async fn models_handler(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    uri: axum::http::Uri,
) -> impl axum::response::IntoResponse {
    let (_, forced_type) = routing::parse_type_forced_prefix(uri.path());
    let model_set = {
        let rt = state.routing.read().await;
        collect_visible_models(&rt, forced_type.as_ref())
    };
    let data: Vec<serde_json::Value> = model_set
        .iter()
        .map(|id| {
            serde_json::json!({
                "id": id,
                "object": "model",
                "created": 1,
                "owned_by": "lrs",
            })
        })
        .collect();
    // codex-cli(>=0.148) 启动时请求 {base_url}/models 并按自有 ModelInfo 结构
    // (顶层 `models` 数组, codex-rs/protocol/src/openai_models.rs)解码; 缺少该
    // 字段会解码失败并在 TUI 无限重试, 状态栏停在 "model: loading"。
    // 这里为每个模型附加一份最小合法 ModelInfo(与 bun 侧 openai-models-payload.ts
    // 同因同解); codex 的 ModelsResponse 与标准 OpenAI 客户端都忽略未知字段,
    // 双方互不影响。
    let codex_models: Vec<serde_json::Value> = model_set
        .iter()
        .enumerate()
        .map(|(index, id)| {
            serde_json::json!({
                "slug": id,
                "display_name": id,
                "description": null,
                // 通用档位: 不假设上游模型支持 xhigh 及以上
                "default_reasoning_level": "medium",
                "supported_reasoning_levels": [
                    {"effort": "low", "description": "Fast responses with lighter reasoning"},
                    {"effort": "medium", "description": "Balances speed and reasoning depth for everyday tasks"},
                    {"effort": "high", "description": "Greater reasoning depth for complex problems"},
                ],
                "shell_type": "shell_command",
                "visibility": "list",
                "supported_in_api": true,
                "priority": index + 1,
                "availability_nux": null,
                "upgrade": null,
                "support_verbosity": true,
                "default_verbosity": "medium",
                "apply_patch_tool_type": "freeform",
                "truncation_policy": {"mode": "tokens", "limit": 10000},
                "experimental_supported_tools": [],
            })
        })
        .collect();
    (
        axum::http::StatusCode::OK,
        [("content-type", "application/json")],
        serde_json::to_string(&serde_json::json!({
            "object": "list",
            "data": data,
            "models": codex_models,
        }))
        .unwrap_or_default(),
    )
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    info!("Shutdown signal received, draining connections...");
}

async fn health_handler(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
) -> Json<serde_json::Value> {
    let synced = *state.config_synced.read().await;
    Json(serde_json::json!({
        "status": "ok",
        "service": "rust-proxy",
        "config_synced": synced,
    }))
}

async fn concurrency_rules_handler(
    axum::extract::State(state): axum::extract::State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    if !provider_test::is_admin(&headers, &state.gateway_admin_key) {
        return (
            axum::http::StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "未授权" })),
        )
            .into_response();
    }
    let rules = state.routing.read().await.concurrency_rules.clone();
    Json(serde_json::json!({
        "rules": state.concurrency_limits.snapshot(&rules),
        "channels": state.concurrency_limits.channel_snapshot(),
    }))
    .into_response()
}

#[derive(serde::Deserialize)]
struct FetchJsonCliRequest {
    url: String,
    proxy: Option<String>,
    timeout_ms: u64,
    max_bytes: usize,
}

async fn run_fetch_json_cli() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    use std::io::{Read, Write};

    const MAX_STDIN_BYTES: u64 = 64 * 1024;
    let mut input = String::new();
    std::io::stdin().take(MAX_STDIN_BYTES + 1).read_to_string(&mut input)?;
    if input.len() as u64 > MAX_STDIN_BYTES {
        return Err("stdin request exceeded 64KB limit".into());
    }
    let req: FetchJsonCliRequest = serde_json::from_str(&input)?;
    if !req.url.starts_with("http://") && !req.url.starts_with("https://") {
        return Err("External resource URL must use http:// or https://".into());
    }

    let mut builder = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(req.timeout_ms.max(1000)))
        .redirect(reqwest::redirect::Policy::limited(3));
    if let Some(proxy_url) = req.proxy.as_deref()
        && !proxy_url.is_empty()
    {
        let proxy = reqwest::Proxy::all(proxy_url).map_err(|e| e.without_url())?;
        builder = builder.proxy(proxy);
    }
    let client = builder.build().map_err(|e| e.without_url())?;
    let mut resp = client.get(&req.url).send().await.map_err(|e| e.without_url())?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("External resource responded with HTTP {}", status.as_u16()).into());
    }

    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.without_url())? {
        if body.len().saturating_add(chunk.len()) > req.max_bytes {
            return Err(format!("External resource exceeded {} bytes", req.max_bytes).into());
        }
        body.extend_from_slice(&chunk);
    }
    std::io::stdout().write_all(&body)?;
    Ok(())
}
