//! Google Antigravity as the summary and chat model: one reply per request from Google's
//! `antigravity-acp` agent, never a quiet switch to another provider. The agent takes no output
//! token cap, so a structured request's `max_tokens` isn't sent; replies stop at 1 MB instead.

use desktop_antigravity::{Antigravity, Error, Event, Runtime};
use desktop_runtime::{Result, ServiceError};
use futures::{
    StreamExt,
    future::BoxFuture,
    stream::{self, BoxStream},
};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use super::{
    ai::{Part, ProviderAdapter, ProviderEvent, Request, Role},
    config::Preferences,
    model::failure,
};

pub const PROVIDER: &str = "antigravity";
/// Only an administrator's managed `false` counts, so removing the policy turns the provider back
/// on. Nothing runs until a person sets it up in Settings either way.
pub const ENABLED: &str = "antigravity_enabled";
pub const MANAGED_OFF: &str = "Your IT administrator turned off Google Antigravity.";

pub fn service_error(error: Error) -> ServiceError {
    match error {
        Error::Cancelled => ServiceError::Cancelled,
        error => failure(error),
    }
}

pub fn managed_off(settings: &Preferences) -> bool {
    settings.managed(ENABLED) && settings.value(ENABLED) == &Value::Bool(false)
}

pub struct AntigravityModel {
    antigravity: Antigravity,
    runtime: Runtime,
    model: String,
}

pub async fn resolve(
    antigravity: Option<&Antigravity>,
    settings: &Preferences,
) -> Result<AntigravityModel> {
    if managed_off(settings) {
        return Err(failure(MANAGED_OFF));
    }
    let antigravity =
        antigravity.ok_or_else(|| failure("Google Antigravity isn't available in this window."))?;
    let runtime = antigravity.runtime().await.map_err(service_error)?;
    Ok(AntigravityModel {
        antigravity: antigravity.clone(),
        runtime,
        model: settings.text("current_llm_model"),
    })
}

/// The conversation as the agent's system prompt and one prompt. Anarlog's chat tools aren't
/// offered to the agent, so tool results only carry over as text.
fn prompt(request: &Request) -> (String, String) {
    let mut instructions = Vec::new();
    let mut turns = Vec::new();
    for message in &request.messages {
        let text = message
            .parts
            .iter()
            .filter_map(|part| match part {
                Part::Text { text } => Some(text.clone()),
                Part::Tool {
                    name,
                    input,
                    output,
                    ..
                } => Some(format!("Tool {name}({input}) returned {output}")),
                Part::Reasoning { .. } => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        match message.role {
            Role::System => instructions.push(text),
            Role::User => turns.push(("User", text)),
            Role::Assistant => turns.push(("Assistant", text)),
        }
    }
    let mut prompt = match turns.as_slice() {
        [("User", text)] => text.clone(),
        _ => turns
            .iter()
            .map(|(role, text)| format!("{role}: {text}"))
            .collect::<Vec<_>>()
            .join("\n\n"),
    };
    if let Some(structured) = &request.structured {
        prompt.push_str(
            "\n\nReply with only one JSON object, without code fences, that matches this JSON Schema:\n",
        );
        prompt.push_str(&structured.schema.to_string());
    }
    (instructions.join("\n\n"), prompt)
}

/// A structured reply as bare JSON, in case the model fenced it anyway.
fn unfence(text: &str) -> String {
    let trimmed = text.trim();
    trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|rest| rest.strip_suffix("```"))
        .map_or(trimmed, str::trim)
        .to_owned()
}

impl ProviderAdapter for AntigravityModel {
    fn stream(
        &self,
        request: Request,
    ) -> BoxFuture<'static, Result<BoxStream<'static, Result<ProviderEvent>>>> {
        let antigravity = self.antigravity.clone();
        let runtime = self.runtime.clone();
        let model = self.model.clone();
        Box::pin(async move {
            let (instructions, prompt) = prompt(&request);
            let structured = request.structured.is_some();
            let cancel = request.cancellation.child_token();
            let (events, received) = mpsc::unbounded_channel();
            let (done, finished) = oneshot::channel();
            let task_cancel = cancel.clone();
            tokio::spawn(async move {
                let result = antigravity
                    .generate(
                        &runtime,
                        &model,
                        &instructions,
                        &prompt,
                        &events,
                        &task_cancel,
                    )
                    .await;
                let _ = done.send(result);
            });
            // Dropping the stream stops the agent.
            let guard = cancel.drop_guard();
            let state = (received, Some(finished), String::new(), guard);
            Ok(stream::unfold(
                state,
                move |(mut received, finished, mut json, guard)| async move {
                    loop {
                        match received.recv().await {
                            Some(Event::Reasoning(text)) => {
                                return Some((
                                    Ok(ProviderEvent::Reasoning(text)),
                                    (received, finished, json, guard),
                                ));
                            }
                            Some(Event::Text(text)) if structured => json.push_str(&text),
                            Some(Event::Text(text)) => {
                                return Some((
                                    Ok(ProviderEvent::Text(text)),
                                    (received, finished, json, guard),
                                ));
                            }
                            None => break,
                        }
                    }
                    let result = match finished?.await {
                        Ok(result) => result,
                        Err(_) => Err(Error::Failed(
                            "Google Antigravity stopped unexpectedly.".into(),
                        )),
                    };
                    let item = match result {
                        Ok(()) if structured => {
                            Ok(ProviderEvent::Text(unfence(&std::mem::take(&mut json))))
                        }
                        Ok(()) => return None,
                        Err(error) => Err(service_error(error)),
                    };
                    Some((item, (received, None, json, guard)))
                },
            )
            .boxed())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::meeting::ai::{Message, Structured};

    fn message(role: Role, text: &str) -> Message {
        Message {
            id: text.into(),
            role,
            parts: vec![Part::Text { text: text.into() }],
        }
    }

    #[test]
    fn chat_history_and_structured_schema_reach_the_single_prompt() {
        let request = Request {
            session: desktop_runtime::SessionId("s".into()),
            messages: vec![
                message(Role::System, "Be brief."),
                message(Role::User, "What was decided?"),
                message(Role::Assistant, "Ship on Friday."),
                message(Role::User, "Who owns it?"),
            ],
            tools_allowed: true,
            structured: Some(Structured {
                schema: serde_json::json!({"type": "object"}),
                max_tokens: 100,
            }),
            cancellation: Default::default(),
        };
        let (instructions, prompt) = prompt(&request);
        assert_eq!(instructions, "Be brief.");
        assert!(prompt.starts_with(
            "User: What was decided?\n\nAssistant: Ship on Friday.\n\nUser: Who owns it?"
        ));
        assert!(prompt.ends_with("{\"type\":\"object\"}"));
        assert_eq!(unfence("```json\n{\"a\":1}\n```"), "{\"a\":1}");
    }
}
