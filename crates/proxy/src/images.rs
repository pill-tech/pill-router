//! `/v1/images/generations`: routed through the model route like chat traffic.

use axum::http::StatusCode;
use axum::response::Response;
use futures::StreamExt;
use pill_router_core::config::ApiProviderConfig;
use pill_router_core::routing::{
    LockKind, PlannedTierKind, RouteError, account_key, api_key, api_model_key,
};
use pill_router_core::usage::{ErrorEvent, ErrorProvenance, UsageRecord};
use pill_router_core::{ApiDialect, CallerIdentity, RouterConfig};
use serde_json::{Value, json};

use crate::backend::ExecContext;
use crate::canonical::{CanonMessage, CanonicalRequest, ContentPart, Role, StreamEvent};
use crate::dialect;
use crate::engine::{auth_headers, json_response, reference_pricing, retry_hint};
use crate::state::ProxyState;

fn err(status: StatusCode, msg: &str) -> Response {
    json_response(
        status,
        dialect::error_body(ApiDialect::OpenaiChat, "invalid_request_error", msg),
    )
}

fn record(state: &ProxyState, model: &str, target: &str, images: u64, actual: f64, equiv: f64) {
    let _ = state.ledger.record(&UsageRecord {
        ts: state.clock.now(),
        model: model.to_string(),
        target: target.to_string(),
        requests: 1,
        api_equiv_usd: equiv,
        actual_api_usd: actual,
        output_tokens: 0,
        ..Default::default()
    });
    let _ = images;
}

fn upstream_error(state: &ProxyState, model: &str, target: &str, status: Option<u16>, msg: &str) {
    let _ = state.ledger.record_error(&ErrorEvent {
        ts: state.clock.now(),
        provenance: ErrorProvenance::Upstream,
        model: Some(model.to_string()),
        target: Some(target.to_string()),
        status,
        kind: "image_generation".into(),
        message: msg.chars().take(2000).collect(),
    });
}

fn images_json(images: &[(String, String)]) -> Value {
    json!({
        "created": chrono::Utc::now().timestamp(),
        "data": images.iter().map(|(_, b64)| json!({"b64_json": b64})).collect::<Vec<_>>()
    })
}

enum Attempt {
    Done(Vec<(String, String)>, Value),
    Client(Response),
    Next(String),
}

/// One provider: rotate keys on 401/403, fail over on 429/5xx/network/empty.
async fn try_provider(
    state: &ProxyState,
    p: &ApiProviderConfig,
    model: &str,
    body: &Value,
    prompt: &str,
    n: u64,
) -> Attempt {
    let key = api_key(&p.id);
    let upstream_model = p.upstream_model(model).to_string();
    let base = p.base_url.trim_end_matches('/');
    let (url, req_body) = match p.dialect {
        ApiDialect::GeminiNative => (
            format!("{base}/v1beta/models/{upstream_model}:generateContent"),
            json!({
                "contents": [{"role": "user", "parts": [{"text": prompt}]}],
                "generationConfig": {"responseModalities": ["TEXT", "IMAGE"], "candidateCount": n}
            }),
        ),
        _ => {
            let mut b = body.clone();
            b["model"] = json!(upstream_model);
            (format!("{base}/images/generations"), b)
        }
    };
    let keys = state.pool.keys(&p.id);
    let secrets: Vec<Option<String>> = if keys.is_empty() {
        vec![None]
    } else {
        keys.iter()
            .map(|(_, k)| Some(k.expose().to_string()))
            .collect()
    };
    let timeout = std::time::Duration::from_secs(p.timeout_secs.max(1));
    let mut last = String::new();
    for secret in secrets {
        // Dialect auth + custom headers, deduplicated case-insensitively.
        let headers = auth_headers(p, secret.as_deref(), None);
        let mut rb = state.http.post(&url).timeout(timeout).json(&req_body);
        for (h, v) in &headers {
            rb = rb.header(h.as_str(), v.as_str());
        }
        let _inflight = state.pool.start(&p.id);
        let sent_at = state.router.now();
        let resp = match rb.send().await {
            Ok(r) => r,
            Err(e) => {
                state.pool.record_failure(p, &upstream_model);
                upstream_error(state, model, &key, None, &e.to_string());
                return Attempt::Next(e.to_string());
            }
        };
        let status = resp.status().as_u16();
        let resp_headers = resp.headers().clone();
        let text = match tokio::time::timeout(timeout, resp.text()).await {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => {
                state.pool.record_failure(p, &upstream_model);
                upstream_error(state, model, &key, Some(status), &e.to_string());
                return Attempt::Next(e.to_string());
            }
            Err(_) => {
                state.pool.record_failure(p, &upstream_model);
                upstream_error(state, model, &key, Some(status), "timed out reading body");
                return Attempt::Next("timed out reading upstream body".into());
            }
        };
        if !(200..300).contains(&status) {
            upstream_error(state, model, &key, Some(status), &text);
            match status {
                401 | 403 => {
                    // Next key of this provider; then the next provider.
                    last = text;
                    continue;
                }
                429 => {
                    // Rate limits lock this upstream model, not the provider.
                    state.router.observe_rejection_at(
                        &api_model_key(&p.id, &upstream_model),
                        LockKind::Transient,
                        retry_hint(&resp_headers, &text),
                        None,
                        "429",
                        Some(sent_at),
                    );
                    return Attempt::Next(text);
                }
                408 | 409 | 425 => return Attempt::Next(text),
                s if s >= 500 => {
                    state.pool.record_failure(p, &upstream_model);
                    return Attempt::Next(text);
                }
                _ => {
                    return Attempt::Client(err(
                        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST),
                        &text,
                    ));
                }
            }
        }
        let v: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        let images: Vec<(String, String)> = if p.dialect == ApiDialect::GeminiNative {
            dialect::decode_json(ApiDialect::GeminiNative, &v)
                .into_iter()
                .filter_map(|e| match e {
                    StreamEvent::ImageOutput { media_type, data } => Some((media_type, data)),
                    _ => None,
                })
                .collect()
        } else {
            v.get("data")
                .and_then(Value::as_array)
                .map(|d| {
                    d.iter()
                        .map(|i| {
                            (
                                "image/png".to_string(),
                                i.get("b64_json")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                            )
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        if images.is_empty() {
            state.pool.record_failure(p, &upstream_model);
            upstream_error(
                state,
                model,
                &key,
                Some(status),
                "upstream returned no images",
            );
            return Attempt::Next("upstream returned no images".into());
        }
        return Attempt::Done(images, v);
    }
    Attempt::Next(format!("all keys rejected: {last}"))
}

pub async fn handle_images(
    state: &ProxyState,
    body: Value,
    caller: Option<CallerIdentity>,
    private: bool,
) -> Response {
    let _guard = state.inflight.enter();
    let Some(model) = body
        .get("model")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return err(StatusCode::BAD_REQUEST, "missing `model`");
    };
    let Some(prompt) = body
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::to_string)
    else {
        return err(StatusCode::BAD_REQUEST, "missing `prompt`");
    };
    if let Some(c) = &caller {
        if !c.allows(&model) {
            return json_response(
                StatusCode::FORBIDDEN,
                dialect::error_body(
                    ApiDialect::OpenaiChat,
                    "permission_error",
                    "this API key is not allowed to use this model",
                ),
            );
        }
    }
    let cfg: std::sync::Arc<RouterConfig> = state.config.current();
    match cfg.route(&model) {
        None => return err(StatusCode::NOT_FOUND, &format!("unknown model `{model}`")),
        Some(r) if !r.image_generation => {
            return err(
                StatusCode::BAD_REQUEST,
                &format!("model `{model}` is not an image generation model"),
            );
        }
        _ => {}
    }
    let plan = match state.router.plan(&cfg, &model, None) {
        Ok(p) => p,
        Err(RouteError::UnknownModel(m)) => {
            return err(StatusCode::NOT_FOUND, &format!("unknown model `{m}`"));
        }
        Err(e) => return err(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()),
    };
    if let Some(msg) = state.plan_subscription_refusal(&plan) {
        return json_response(
            StatusCode::FORBIDDEN,
            dialect::error_body(ApiDialect::OpenaiChat, "permission_error", &msg),
        );
    }
    let n = body.get("n").and_then(Value::as_u64).unwrap_or(1);
    let mut last = String::from("no eligible target");
    for tier in &plan.tiers {
        match &tier.kind {
            PlannedTierKind::Api { providers } => {
                for id in state.pool.order(providers, tier.strategy, &cfg) {
                    let Some(p) = cfg.api_provider(&id) else {
                        continue;
                    };
                    if p.dialect == ApiDialect::AnthropicMessages {
                        last = format!("provider `{id}` cannot generate images");
                        continue;
                    }
                    let estimate = p.pricing.per_image * n as f64;
                    let upstream_model = p.upstream_model(&plan.model);
                    // Probe + spend reservation, released on every exit path.
                    let _admission = match state.pool.admit(p, upstream_model, estimate) {
                        Ok(a) => a,
                        Err(reason) => {
                            last = format!("provider `{id}` skipped: {}", reason.as_str());
                            continue;
                        }
                    };
                    match try_provider(state, p, &plan.model, &body, &prompt, n).await {
                        Attempt::Done(images, v) => {
                            let key = api_key(&p.id);
                            state.pool.record_success(&p.id, upstream_model, None);
                            state.router.observe_success(
                                &api_model_key(&p.id, upstream_model),
                                plan.sent_at,
                            );
                            state.router.observe_success(&key, plan.sent_at);
                            let cost = p.pricing.per_image * images.len() as f64;
                            record(state, &plan.model, &key, images.len() as u64, cost, cost);
                            if let Some(k) = caller.as_ref().and_then(|c| c.api_key_id.as_ref()) {
                                if cost > 0.0 {
                                    let _ = state.db.add_api_key_spend(k, cost, state.clock.now());
                                }
                            }
                            let out = if p.dialect == ApiDialect::GeminiNative {
                                images_json(&images)
                            } else {
                                v
                            };
                            return json_response(StatusCode::OK, out);
                        }
                        Attempt::Client(resp) => return resp,
                        Attempt::Next(e) => last = e,
                    }
                }
            }
            PlannedTierKind::Subscription { candidates, .. } => {
                let Some(backend) = state.backend.clone() else {
                    continue;
                };
                for cand in candidates {
                    let Some(acct) = cfg.account(&cand.account_id) else {
                        continue;
                    };
                    let key = account_key(&acct.id);
                    let req = CanonicalRequest {
                        model: plan.model.clone(),
                        messages: vec![CanonMessage {
                            role: Role::User,
                            content: vec![ContentPart::Text {
                                text: prompt.clone(),
                            }],
                        }],
                        stream: true,
                        ..Default::default()
                    };
                    let ctx = ExecContext {
                        private,
                        session: None,
                        sent_at: state.router.now(),
                        model: plan.model.clone(),
                    };
                    let mut stream = match backend.execute(acct, &req, &ctx).await {
                        Ok(s) => s,
                        Err(e) => {
                            upstream_error(state, &plan.model, &key, None, &e.to_string());
                            last = e.to_string();
                            continue;
                        }
                    };
                    let mut images = Vec::new();
                    while let Some(ev) = stream.next().await {
                        if let Ok(StreamEvent::ImageOutput { media_type, data }) = ev {
                            images.push((media_type, data));
                        }
                    }
                    if images.is_empty() {
                        last = "harness returned no images".into();
                        continue;
                    }
                    state.router.observe_success(&key, ctx.sent_at);
                    let equiv = reference_pricing(&cfg, &plan.model)
                        .map(|p| p.per_image * images.len() as f64)
                        .unwrap_or(0.0);
                    record(state, &plan.model, &key, images.len() as u64, 0.0, equiv);
                    return json_response(StatusCode::OK, images_json(&images));
                }
            }
        }
    }
    err(
        StatusCode::SERVICE_UNAVAILABLE,
        &format!("every target failed; last error: {last}"),
    )
}
