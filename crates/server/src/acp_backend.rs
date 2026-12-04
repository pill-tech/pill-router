//! Serves subscription accounts to HTTP `/v1/*` clients through their official
//! ACP harness (the default, ACP-first execution path).
//!
//! The proxy picks the account and owns failover; this adapter runs one prompt
//! on exactly that account and maps ACP `session/update` notifications to
//! canonical stream events.

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Value, json};
use std::sync::Arc;
use tokio_stream::wrappers::ReceiverStream;

use chrono::{DateTime, Utc};
use pill_router_acp::{AcpError, AcpRouter, PromptEvent};
use pill_router_core::AccountConfig;
use pill_router_core::routing::LockKind;
use pill_router_proxy::canonical::Role;
use pill_router_proxy::{
    CanonicalRequest, CanonicalStream, ContentPart, ErrorKind, ExecContext, ExecError, ImageSource,
    StreamEvent, SubscriptionBackend,
};

pub struct AcpBackend {
    acp: Arc<AcpRouter>,
}

impl AcpBackend {
    pub fn new(acp: Arc<AcpRouter>) -> Self {
        Self { acp }
    }
}

/// Flatten a canonical request into ACP prompt content blocks.
///
/// HTTP clients are stateless (every request carries the full transcript),
/// while an ACP session is stateful, so each request runs in a fresh harness
/// session that receives the transcript as its prompt.
pub fn to_acp_prompt(req: &CanonicalRequest) -> Vec<Value> {
    let mut blocks = Vec::new();
    let mut text = String::new();
    if let Some(s) = req.system.as_deref().filter(|s| !s.trim().is_empty()) {
        text.push_str("<system>\n");
        text.push_str(s);
        text.push_str("\n</system>\n\n");
    }
    let multi_turn = req.messages.len() > 1;
    for m in &req.messages {
        if multi_turn {
            text.push_str(match m.role {
                Role::User => "<user>\n",
                Role::Assistant => "<assistant>\n",
            });
        }
        for part in &m.content {
            match part {
                ContentPart::Text { text: t } => {
                    text.push_str(t);
                    text.push('\n');
                }
                ContentPart::Image { source } => {
                    if !text.is_empty() {
                        blocks.push(json!({"type": "text", "text": std::mem::take(&mut text)}));
                    }
                    match source {
                        ImageSource::Base64 { media_type, data } => blocks
                            .push(json!({"type": "image", "mimeType": media_type, "data": data})),
                        ImageSource::Url { url } => blocks
                            .push(json!({"type": "resource_link", "uri": url, "name": "image"})),
                    }
                }
                ContentPart::ToolUse { name, input, .. } => {
                    text.push_str(&format!("[tool call {name}: {input}]\n"));
                }
                ContentPart::ToolResult {
                    content, is_error, ..
                } => {
                    text.push_str(if *is_error {
                        "[tool error] "
                    } else {
                        "[tool result] "
                    });
                    text.push_str(content);
                    text.push('\n');
                }
                // Prior reasoning is provider-private; never replayed as prompt text.
                ContentPart::Thinking { .. } => {}
            }
        }
        if multi_turn {
            text.push_str(match m.role {
                Role::User => "</user>\n",
                Role::Assistant => "</assistant>\n",
            });
        }
    }
    if !text.trim().is_empty() || blocks.is_empty() {
        blocks.push(json!({"type": "text", "text": text}));
    }
    blocks
}

/// Map one ACP `session/update` payload to canonical events.
pub fn map_update(update: &Value) -> Option<StreamEvent> {
    let kind = update.get("sessionUpdate").and_then(Value::as_str)?;
    let content = update.get("content");
    let ctype = content.and_then(|c| c.get("type")).and_then(Value::as_str);
    match (kind, ctype) {
        ("agent_message_chunk", Some("text")) => content
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(|t| StreamEvent::TextDelta {
                text: t.to_string(),
            }),
        ("agent_thought_chunk", Some("text")) => content
            .and_then(|c| c.get("text"))
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(|t| StreamEvent::ThinkingDelta {
                text: t.to_string(),
            }),
        ("agent_message_chunk", Some("image")) => {
            let c = content?;
            Some(StreamEvent::ImageOutput {
                media_type: c
                    .get("mimeType")
                    .and_then(Value::as_str)
                    .unwrap_or("image/png")
                    .to_string(),
                data: c.get("data").and_then(Value::as_str)?.to_string(),
            })
        }
        _ => None,
    }
}

/// A typed harness limit as the proxy's lock decision.
fn limit_error(kind: LockKind, resets_at: Option<DateTime<Utc>>) -> ExecError {
    match kind {
        LockKind::Hard => ExecError::QuotaExhausted {
            reset_at: resets_at,
        },
        LockKind::Transient => ExecError::RateLimited {
            retry_at: resets_at,
        },
    }
}

fn stop_reason(acp: &str) -> String {
    match acp {
        "max_tokens" => "max_tokens".into(),
        "refusal" => "refusal".into(),
        "cancelled" => "cancelled".into(),
        _ => "end_turn".into(),
    }
}

#[async_trait]
impl SubscriptionBackend for AcpBackend {
    async fn execute(
        &self,
        account: &AccountConfig,
        req: &CanonicalRequest,
        ctx: &ExecContext,
    ) -> Result<CanonicalStream, ExecError> {
        // ACP harnesses run their own tools; the HTTP bridge has no channel to
        // call back into client-side tools, so this target is skipped (the
        // proxy fails over to a tools-capable API tier, or answers 400).
        if !req.tools.is_empty() {
            return Err(ExecError::Unsupported(
                pill_router_proxy::backend::CLIENT_TOOLS_UNSUPPORTED.into(),
            ));
        }
        let rx = self
            .acp
            .run_prompt_on_account(&account.id, &ctx.model, to_acp_prompt(req))
            .await
            .map_err(|e| match e {
                AcpError::Quota {
                    kind, resets_at, ..
                } => limit_error(kind, resets_at),
                other => ExecError::Transient(other.to_string()),
            })?;
        let model = ctx.model.clone();
        let head = futures::stream::once(async move {
            Ok(StreamEvent::MessageStart {
                id: None,
                model: Some(model),
            })
        });
        let body = ReceiverStream::new(rx).filter_map(|ev| async move {
            match ev {
                PromptEvent::Update(u) => map_update(&u).map(Ok),
                PromptEvent::Done { stop_reason: r, .. } => Some(Ok(StreamEvent::Stop {
                    reason: stop_reason(&r),
                })),
                PromptEvent::Error {
                    lock_kind: Some(kind),
                    resets_at,
                    ..
                } => Some(Err(limit_error(kind, resets_at))),
                PromptEvent::Error { quota: true, .. } => {
                    Some(Err(ExecError::QuotaExhausted { reset_at: None }))
                }
                PromptEvent::Error { message, .. } => Some(Ok(StreamEvent::Error {
                    kind: ErrorKind::Transient,
                    message,
                })),
            }
        });
        Ok(head.chain(body).boxed())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pill_router_proxy::CanonMessage;

    #[test]
    fn prompt_flattening() {
        let req = CanonicalRequest {
            model: "m".into(),
            system: Some("be brief".into()),
            messages: vec![
                CanonMessage {
                    role: Role::User,
                    content: vec![ContentPart::Text { text: "hi".into() }],
                },
                CanonMessage {
                    role: Role::Assistant,
                    content: vec![
                        ContentPart::Thinking {
                            text: "secret reasoning".into(),
                            signature: Some("sig".into()),
                        },
                        ContentPart::Text {
                            text: "hello".into(),
                        },
                    ],
                },
                CanonMessage {
                    role: Role::User,
                    content: vec![ContentPart::Image {
                        source: ImageSource::Base64 {
                            media_type: "image/png".into(),
                            data: "AAAA".into(),
                        },
                    }],
                },
            ],
            max_tokens: None,
            temperature: None,
            stream: true,
            tools: Vec::new(),
            tool_choice: None,
            thinking: None,
            extra: Default::default(),
            origin: None,
        };
        let blocks = to_acp_prompt(&req);
        let all = serde_json::to_string(&blocks).unwrap();
        assert!(all.contains("be brief") && all.contains("<assistant>") && all.contains("hello"));
        assert!(!all.contains("secret reasoning"));
        assert!(blocks.iter().any(|b| b["type"] == "image"));
    }

    #[test]
    fn update_mapping() {
        let t = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "x"}});
        assert_eq!(
            map_update(&t),
            Some(StreamEvent::TextDelta { text: "x".into() })
        );
        let th = json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "y"}});
        assert_eq!(
            map_update(&th),
            Some(StreamEvent::ThinkingDelta { text: "y".into() })
        );
        assert_eq!(map_update(&json!({"sessionUpdate": "plan"})), None);
    }
}
