use desktop_grok_build::{Error, Event, GrokBuild, Runtime};
use desktop_runtime::{Result, ServiceError};
use futures::{
    StreamExt,
    future::BoxFuture,
    stream::{self, BoxStream},
};
use tokio::sync::{mpsc, oneshot};

use super::{
    ai::{ProviderAdapter, ProviderEvent, Request},
    antigravity::{prompt, unfence},
    config::Preferences,
    model::failure,
};

pub const PROVIDER: &str = "grok_build";

pub fn service_error(error: Error) -> ServiceError {
    match error {
        Error::Cancelled => ServiceError::Cancelled,
        error => failure(error),
    }
}

pub struct GrokBuildModel {
    grok: GrokBuild,
    runtime: Runtime,
    model: String,
}

pub fn resolve(grok: Option<&GrokBuild>, settings: &Preferences) -> Result<GrokBuildModel> {
    let grok = grok.ok_or_else(|| failure("Grok Build isn't available in this window."))?;
    let runtime = grok.runtime().map_err(service_error)?;
    Ok(GrokBuildModel {
        grok: grok.clone(),
        runtime,
        model: settings.text("current_llm_model"),
    })
}

impl ProviderAdapter for GrokBuildModel {
    fn stream(
        &self,
        request: Request,
    ) -> BoxFuture<'static, Result<BoxStream<'static, Result<ProviderEvent>>>> {
        let grok = self.grok.clone();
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
                let result = grok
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
                        Err(_) => Err(Error::Failed("Grok Build stopped unexpectedly.".into())),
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
    use crate::meeting::ai::{Message, Part, Role};

    #[tokio::test]
    async fn a_missing_grok_build_fails_the_reply_instead_of_falling_back() {
        let root = tempfile::tempdir().unwrap();
        let model = GrokBuildModel {
            grok: GrokBuild::new(root.path().to_owned(), "test"),
            runtime: Runtime {
                program: root.path().join("no-such-grok"),
                args: Vec::new(),
            },
            model: String::new(),
        };
        let request = Request {
            session: desktop_runtime::SessionId("s".into()),
            messages: vec![Message {
                id: "m".into(),
                role: Role::User,
                parts: vec![Part::Text {
                    text: "Summarize.".into(),
                }],
            }],
            tools_allowed: false,
            structured: None,
            cancellation: Default::default(),
        };
        let events: Vec<_> = model.stream(request).await.unwrap().collect().await;
        assert!(matches!(
            events.as_slice(),
            [Err(ServiceError::Failed(message))] if message.contains("Install Grok Build")
        ));
    }
}
