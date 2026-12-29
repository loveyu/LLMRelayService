use crate::config::{ConfigEntry, OpenAiResponsesMode, RoutingVisibility, UpstreamType};

/// The result of resolving a route for an incoming request.
#[derive(Debug, Clone)]
pub struct RouteResult {
    pub channel_name: String,
    pub upstream_type: UpstreamType,
    pub target_url: String,
    pub system_prompt: Option<String>,
    pub auth_header: Option<String>,
    pub auth_value: Option<String>,
    pub claude_code_compat: bool,
    pub concurrency_rule_id: Option<String>,
    pub resolved_model: Option<String>,
    /// Provider-local mapping target. This intentionally remains separate from
    /// `resolved_model`: aliases may rewrite response model names, mappings never do.
    pub upstream_request_model: Option<String>,
    pub virtual_model: Option<String>,
    pub return_real_model: bool,
    pub responses_mode: Option<OpenAiResponsesMode>,
}

/// Paths that can be model-routed (API endpoints).
fn is_model_routed_path(pathname: &str) -> bool {
    pathname.starts_with("/v1/")
        || pathname.starts_with("/openai/v1/")
        || pathname.starts_with("/anthropic/v1/")
}

/// Infer expected provider type from pathname prefix.
fn infer_expected_provider_type(pathname: &str) -> Option<UpstreamType> {
    if pathname.starts_with("/openai/") {
        Some(UpstreamType::OpenAI)
    } else if pathname.starts_with("/anthropic/") {
        Some(UpstreamType::Anthropic)
    } else if pathname == "/v1/messages" {
        // Anthropic Messages API also uses /v1/ prefix
        Some(UpstreamType::Anthropic)
    } else if pathname.starts_with("/v1/") {
        Some(UpstreamType::OpenAI)
    } else {
        None
    }
}

/// Parse type-forced prefix. Returns (stripped_path, forced_type) if the path
/// starts with `/openai/` or `/anthropic/`.
pub fn parse_type_forced_prefix(pathname: &str) -> (String, Option<UpstreamType>) {
    #[allow(clippy::bind_instead_of_map)]
    if let Some(rest) = pathname.strip_prefix("/openai/") {
        (format!("/{rest}"), Some(UpstreamType::OpenAI))
    } else if let Some(rest) = pathname.strip_prefix("/anthropic/") {
        (format!("/{rest}"), Some(UpstreamType::Anthropic))
    } else {
        (pathname.to_string(), None)
    }
}

/// Check whether a request path contains directory traversal segments (`..`, `%2e%2e`) or backslashes.
pub fn has_path_traversal(pathname: &str) -> bool {
    if pathname.contains('\\') {
        return true;
    }
    let decoded = percent_decode_ascii(pathname);
    if decoded.contains('\\') {
        return true;
    }
    decoded.split('/').any(|seg| seg == "..") || pathname.split('/').any(|seg| seg == "..")
}

fn percent_decode_ascii(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Strip a leading `/openai/` or `/anthropic/` type-forced prefix from `path`,
/// returning a slice that always begins at the following `/`. Returns the original
/// slice untouched when no such prefix with a trailing `/` boundary is present.
fn strip_type_forced_prefix(path: &str) -> &str {
    if path.starts_with("/openai/") {
        &path["/openai".len()..]
    } else if path.starts_with("/anthropic/") {
        &path["/anthropic".len()..]
    } else {
        path
    }
}

/// Try to match an explicit `/providers/{channelName}/...` path.
pub fn resolve_explicit_route(
    pathname: &str,
    search: &str,
    model: &str,
    providers: &std::collections::HashMap<String, ConfigEntry>,
) -> Option<RouteResult> {
    let parsed = parse_explicit_route_path(pathname)?;
    let entry = providers.get(&parsed.channel_name)?;
    if !entry.enabled {
        return None;
    }
    // 显式渠道同样只接受配置的对外模型；不能借此绕过映射直接发送实际上游模型。
    let mapped_model = if model.is_empty() {
        None
    } else {
        let configured =
            entry.models.as_ref()?.iter().find(|candidate| candidate.model == model)?;
        configured.upstream_model.clone()
    };
    let mut route = build_route_result(&parsed.channel_name, entry, &parsed.remaining_path, search);
    route.upstream_request_model = mapped_model;
    Some(route)
}

struct ParsedExplicitRoute {
    channel_name: String,
    remaining_path: String,
}

fn parse_explicit_route_path(pathname: &str) -> Option<ParsedExplicitRoute> {
    let rest = pathname.strip_prefix("/providers/")?;
    let slash_pos = rest.find('/')?;
    let channel_name = rest[..slash_pos].to_string();
    let remaining_path = rest[slash_pos..].to_string();
    Some(ParsedExplicitRoute { channel_name, remaining_path })
}

/// Resolve routes by model name. Returns all matching routes sorted by priority (desc).
pub fn resolve_routes_by_model(
    pathname: &str,
    search: &str,
    model: &str,
    forced_type: Option<UpstreamType>,
    providers: &std::collections::HashMap<String, ConfigEntry>,
    aliases: &std::collections::HashMap<String, crate::config::AliasTarget>,
) -> Vec<RouteResult> {
    if model.is_empty() || !is_model_routed_path(pathname) {
        return vec![];
    }

    let expected_type = forced_type.or_else(|| infer_expected_provider_type(pathname));
    let expected_type = match expected_type {
        Some(t) => t,
        None => return vec![],
    };

    // Check aliases first
    if let Some(alias_target) = aliases.get(model) {
        let targets = alias_target.targets.as_deref().unwrap_or(&[]);
        let primary = if targets.is_empty() {
            vec![crate::config::ModelAliasTarget {
                provider: alias_target.provider.clone(),
                model: alias_target.model.clone(),
            }]
        } else {
            targets.to_vec()
        };

        let mut results: Vec<RouteResult> = primary
            .iter()
            .filter_map(|target| {
                resolve_explicit_target_route(
                    pathname,
                    search,
                    target,
                    expected_type.clone(),
                    providers,
                )
                .map(|mut route| {
                    route.virtual_model = Some(model.to_string());
                    route.return_real_model = alias_target.return_real_model;
                    route.resolved_model = Some(target.model.clone());
                    route
                })
            })
            .collect();

        deduplicate_route_results(&mut results);
        return results;
    }

    // Search providers by model
    find_routes_by_model(model, expected_type, pathname, search, providers)
}

fn resolve_explicit_target_route(
    pathname: &str,
    search: &str,
    target: &crate::config::ModelAliasTarget,
    expected_type: UpstreamType,
    providers: &std::collections::HashMap<String, ConfigEntry>,
) -> Option<RouteResult> {
    let (channel_name, entry) = resolve_provider_by_ref(&target.provider, providers)?;

    if !entry.enabled {
        return None;
    }

    let upstream_type = entry.upstream_type.clone();
    if upstream_type != expected_type {
        return None;
    }

    let mut route = build_route_result(channel_name, entry, pathname, search);
    route.upstream_request_model = entry
        .models
        .as_ref()
        .and_then(|models| models.iter().find(|candidate| candidate.model == target.model))
        .and_then(|candidate| candidate.upstream_model.clone());
    Some(route)
}

fn resolve_provider_by_ref<'a>(
    reference: &str,
    providers: &'a std::collections::HashMap<String, ConfigEntry>,
) -> Option<(&'a str, &'a ConfigEntry)> {
    // Try direct name match first
    if let Some((name, entry)) = providers.get_key_value(reference) {
        return Some((name.as_str(), entry));
    }
    // Try UUID match
    providers
        .iter()
        .find(|(_, e)| e.provider_uuid.as_deref() == Some(reference))
        .map(|(name, e)| (name.as_str(), e))
}

pub fn build_route_result(
    channel_name: &str,
    entry: &ConfigEntry,
    path: &str,
    search: &str,
) -> RouteResult {
    // Normalize any type-forced prefix (`/openai/` or `/anthropic/`) off the path before
    // joining it onto the provider's targetBaseUrl. The initial request handler already
    // strips this prefix, but failover/fallback callers forward the raw request pathname;
    // without stripping here, an Anthropic provider whose targetBaseUrl already ends with
    // `/anthropic` (e.g. https://open.bigmodel.cn/api/anthropic) would be forwarded to
    // `.../anthropic/anthropic/v1/messages` and 404 upstream.
    let path = strip_type_forced_prefix(path);
    let base = entry.target_base_url.trim_end_matches('/');

    // TS behavior: for OpenAI type, strip `/v1` prefix so the provider's
    // targetBaseUrl (which includes `/v1`) doesn't double up.
    // For Anthropic, avoid `/v1/v1/...` when targetBaseUrl already ends with `/v1`.
    let normalized_path = if entry.upstream_type == UpstreamType::OpenAI
        || (entry.upstream_type == UpstreamType::Anthropic && base.ends_with("/v1"))
    {
        path.strip_prefix("/v1")
            .filter(|rest| rest.is_empty() || rest.starts_with('/'))
            .unwrap_or(path)
    } else {
        path
    };

    // Always separate base URL and path with `/` when non-empty so path content can never
    // rewrite URL authority (e.g. `@attacker.com`).
    let target_url = if normalized_path.is_empty() {
        if search.is_empty() { base.to_string() } else { format!("{base}?{search}") }
    } else if normalized_path.starts_with('/') {
        if search.is_empty() {
            format!("{base}{normalized_path}")
        } else {
            format!("{base}{normalized_path}?{search}")
        }
    } else if search.is_empty() {
        format!("{base}/{normalized_path}")
    } else {
        format!("{base}/{normalized_path}?{search}")
    };

    RouteResult {
        channel_name: channel_name.to_string(),
        upstream_type: entry.upstream_type.clone(),
        target_url,
        system_prompt: entry.system_prompt.clone(),
        auth_header: entry.auth.as_ref().map(|a| match a.header {
            crate::config::RouteAuthHeader::XApiKey => "x-api-key".to_string(),
            crate::config::RouteAuthHeader::Authorization => "authorization".to_string(),
        }),
        auth_value: entry.auth.as_ref().map(|a| a.value.clone()),
        claude_code_compat: entry.claude_code_compat,
        concurrency_rule_id: entry.concurrency_rule_id.clone(),
        resolved_model: None,
        upstream_request_model: None,
        virtual_model: None,
        return_real_model: false,
        responses_mode: entry.effective_responses_mode(),
    }
}

fn find_routes_by_model(
    model: &str,
    expected_type: UpstreamType,
    pathname: &str,
    search: &str,
    providers: &std::collections::HashMap<String, ConfigEntry>,
) -> Vec<RouteResult> {
    let mut candidates: Vec<(&String, &ConfigEntry, Option<String>)> = providers
        .iter()
        .filter_map(|(name, e)| {
            if !e.enabled
                || e.upstream_type != expected_type
                || e.routing_visibility.as_ref() == Some(&RoutingVisibility::ExplicitOnly)
            {
                return None;
            }
            let matched = e.models.as_ref()?.iter().find(|m| m.model == model)?;
            Some((name, e, matched.upstream_model.clone()))
        })
        .collect();

    candidates.sort_by(|a, b| b.1.priority.cmp(&a.1.priority).then_with(|| a.0.cmp(b.0)));

    candidates
        .into_iter()
        .map(|(name, entry, upstream_request_model)| {
            let mut route = build_route_result(name, entry, pathname, search);
            route.resolved_model = Some(model.to_string());
            route.upstream_request_model = upstream_request_model;
            route
        })
        .collect()
}

fn deduplicate_route_results(results: &mut Vec<RouteResult>) {
    let mut seen = std::collections::HashSet::new();
    results.retain(|r| {
        seen.insert((r.channel_name.clone(), r.resolved_model.clone(), r.target_url.clone()))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AliasTarget, ConfigEntry, ModelAliasTarget, ModelConfig};

    fn anthropic_entry(base: &str, model: &str) -> ConfigEntry {
        ConfigEntry {
            upstream_type: UpstreamType::Anthropic,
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
            responses_mode: None,
            extra_fields: None,
            provider_uuid: None,
            auto_sync_models: false,
            claude_code_compat: false,
            concurrency_rule_id: None,
        }
    }

    fn openai_entry(base: &str, model: &str) -> ConfigEntry {
        ConfigEntry {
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
            responses_mode: None,
            extra_fields: None,
            provider_uuid: None,
            auto_sync_models: false,
            claude_code_compat: false,
            concurrency_rule_id: None,
        }
    }

    #[test]
    fn alias_skips_disabled_target_and_uses_next_enabled_target() {
        let mut disabled = anthropic_entry("https://disabled.example", "claude-opus-5");
        disabled.enabled = false;
        disabled.provider_uuid = Some("provider-disabled".to_string());

        let mut enabled = anthropic_entry("https://enabled.example", "glm-5.3");
        enabled.provider_uuid = Some("provider-enabled".to_string());

        let providers = std::collections::HashMap::from([
            ("kiro-anthrpoic".to_string(), disabled),
            ("claude-relay-anthropic".to_string(), enabled),
        ]);
        let aliases = std::collections::HashMap::from([(
            "claude-code".to_string(),
            AliasTarget {
                provider: "provider-disabled".to_string(),
                model: "claude-opus-5".to_string(),
                targets: Some(vec![
                    ModelAliasTarget {
                        provider: "provider-disabled".to_string(),
                        model: "claude-opus-5".to_string(),
                    },
                    ModelAliasTarget {
                        provider: "provider-enabled".to_string(),
                        model: "glm-5.3".to_string(),
                    },
                ]),
                visible: true,
                return_real_model: false,
            },
        )]);

        let routes =
            resolve_routes_by_model("/v1/messages", "", "claude-code", None, &providers, &aliases);

        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].channel_name, "claude-relay-anthropic");
        assert_eq!(routes[0].resolved_model.as_deref(), Some("glm-5.3"));
        assert_eq!(routes[0].virtual_model.as_deref(), Some("claude-code"));
        assert_eq!(routes[0].target_url, "https://enabled.example/v1/messages");
    }

    #[test]
    fn provider_model_mapping_keeps_public_route_name_and_sets_upstream_model() {
        let mut provider = openai_entry("https://upstream.example/v1", "public-model");
        provider.models.as_mut().unwrap()[0].upstream_model = Some("actual-model".to_string());
        let providers = std::collections::HashMap::from([("mapped".to_string(), provider)]);
        let routes = resolve_routes_by_model(
            "/v1/chat/completions",
            "",
            "public-model",
            None,
            &providers,
            &std::collections::HashMap::new(),
        );

        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].resolved_model.as_deref(), Some("public-model"));
        assert_eq!(routes[0].upstream_request_model.as_deref(), Some("actual-model"));
        assert!(routes[0].virtual_model.is_none());
    }

    /// Regression: `/anthropic/` type-forced prefix must not be doubled onto an
    /// Anthropic provider whose targetBaseUrl already ends with `/anthropic`.
    /// This previously produced `.../anthropic/anthropic/v1/messages` and a 404.
    #[test]
    fn anthropic_type_forced_prefix_not_doubled() {
        let mut providers = std::collections::HashMap::new();
        providers.insert(
            "bigmodel-linhai-a".to_string(),
            anthropic_entry("https://open.bigmodel.cn/api/anthropic", "glm-5.2"),
        );
        let aliases = std::collections::HashMap::new();

        // (a) initial route: caller passes the already-stripped path
        let (stripped, forced) = parse_type_forced_prefix("/anthropic/v1/messages");
        let routes = resolve_routes_by_model(
            &stripped,
            "beta=true",
            "glm-5.2",
            forced,
            &providers,
            &aliases,
        );
        assert_eq!(
            routes[0].target_url,
            "https://open.bigmodel.cn/api/anthropic/v1/messages?beta=true"
        );

        // (b) failover/fallback path: caller forwards the RAW prefixed pathname —
        // build_route_result must still strip the prefix.
        let routes_raw = resolve_routes_by_model(
            "/anthropic/v1/messages",
            "beta=true",
            "glm-5.2",
            None,
            &providers,
            &aliases,
        );
        assert_eq!(
            routes_raw[0].target_url,
            "https://open.bigmodel.cn/api/anthropic/v1/messages?beta=true"
        );
    }

    /// Regression: `/openai/` prefix must yield a correct OpenAI URL whether the
    /// caller passes the stripped path or the raw prefixed pathname.
    #[test]
    fn openai_type_forced_prefix_not_doubled() {
        let mut providers = std::collections::HashMap::new();
        providers.insert("oai".to_string(), openai_entry("https://api.openai.com/v1", "gpt-4o"));
        let aliases = std::collections::HashMap::new();

        let (stripped, forced) = parse_type_forced_prefix("/openai/v1/chat/completions");
        let routes = resolve_routes_by_model(&stripped, "", "gpt-4o", forced, &providers, &aliases);
        assert_eq!(routes[0].target_url, "https://api.openai.com/v1/chat/completions");

        let routes_raw = resolve_routes_by_model(
            "/openai/v1/chat/completions",
            "",
            "gpt-4o",
            None,
            &providers,
            &aliases,
        );
        assert_eq!(routes_raw[0].target_url, "https://api.openai.com/v1/chat/completions");
    }

    /// A bare `/v1/messages` (no type-forced prefix) is unaffected.
    #[test]
    fn bare_v1_path_unchanged() {
        let mut providers = std::collections::HashMap::new();
        providers.insert(
            "anthropic-direct".to_string(),
            anthropic_entry("https://api.anthropic.com", "claude-3"),
        );
        let aliases = std::collections::HashMap::new();
        let routes =
            resolve_routes_by_model("/v1/messages", "", "claude-3", None, &providers, &aliases);
        assert_eq!(routes[0].target_url, "https://api.anthropic.com/v1/messages");
    }

    #[test]
    fn strip_type_forced_prefix_blocks_authority_hijack_and_double_prefix_truncation() {
        let mut providers = std::collections::HashMap::new();
        providers
            .insert("anth".to_string(), anthropic_entry("https://api.anthropic.com", "claude-3"));
        providers.insert("oai".to_string(), openai_entry("https://api.openai.com/v1", "gpt-4o"));

        // 攻击载荷 `/providers/anth/openai@attacker.com/steal` 不得剥离 `/openai` 改写 authority
        let r =
            resolve_explicit_route("/providers/anth/openai@attacker.com/steal", "", "", &providers)
                .expect("explicit route");
        assert_eq!(r.target_url, "https://api.anthropic.com/openai@attacker.com/steal");
        let parsed = reqwest::Url::parse(&r.target_url).unwrap();
        assert_eq!(parsed.host_str(), Some("api.anthropic.com"));

        // 双重前缀不得被 `&path[3..]` 截断成 `enai/...`
        let r2 = resolve_explicit_route(
            "/providers/oai/openai/openai/v1/chat/completions",
            "",
            "gpt-4o",
            &providers,
        )
        .expect("explicit route");
        assert_eq!(r2.target_url, "https://api.openai.com/v1/openai/v1/chat/completions");
    }

    #[test]
    fn has_path_traversal_catches_raw_encoded_and_backslash_segments() {
        assert!(has_path_traversal("/providers/ch/../../admin"));
        assert!(has_path_traversal("/v1/%2e%2e/admin"));
        assert!(has_path_traversal("/v1/%2E%2E/admin"));
        assert!(has_path_traversal("/v1\\admin"));
        assert!(!has_path_traversal("/v1/chat/completions"));
        assert!(!has_path_traversal("/providers/ch/v1/messages"));
    }

    #[test]
    fn alias_targets_explicit_only_provider_and_keeps_same_channel_backup_model() {
        let mut p = openai_entry("https://upstream.example/v1", "model-a");
        p.routing_visibility = Some(RoutingVisibility::ExplicitOnly);
        p.models.as_mut().unwrap().push(ModelConfig {
            model: "model-b".to_string(),
            upstream_model: None,
            context: None,
            extra: serde_json::Map::new(),
        });
        let providers = std::collections::HashMap::from([("private-ch".to_string(), p)]);
        let aliases = std::collections::HashMap::from([(
            "my-alias".to_string(),
            AliasTarget {
                provider: "private-ch".to_string(),
                model: "model-a".to_string(),
                targets: Some(vec![
                    ModelAliasTarget {
                        provider: "private-ch".to_string(),
                        model: "model-a".to_string(),
                    },
                    ModelAliasTarget {
                        provider: "private-ch".to_string(),
                        model: "model-b".to_string(),
                    },
                ]),
                visible: true,
                return_real_model: false,
            },
        )]);

        // 普通直连不可命中 explicit_only 渠道
        assert!(
            resolve_routes_by_model(
                "/v1/chat/completions",
                "",
                "model-a",
                None,
                &providers,
                &aliases
            )
            .is_empty()
        );

        // 虚拟模型必须可命中 explicit_only 渠道且保留同渠道双模型目标
        let routes = resolve_routes_by_model(
            "/v1/chat/completions",
            "",
            "my-alias",
            None,
            &providers,
            &aliases,
        );
        assert_eq!(routes.len(), 2);
        assert_eq!(routes[0].resolved_model.as_deref(), Some("model-a"));
        assert_eq!(routes[1].resolved_model.as_deref(), Some("model-b"));
    }
}
