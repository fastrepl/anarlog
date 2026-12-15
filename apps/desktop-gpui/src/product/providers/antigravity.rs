//! Google Antigravity's card in Settings → Intelligence: download Google's agent, sign in to
//! Google through it, and sign out or remove the download again.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use desktop_antigravity::{Account, Error, Source, release};

use super::*;
use crate::meeting::antigravity::MANAGED_OFF;

const TERMS_URL: &str = "https://antigravity.google/terms";

#[derive(Default)]
pub(super) struct Card {
    /// Where the agent would come from, found without starting it; `None` until Settings looked.
    agent: Option<std::result::Result<Source, Error>>,
    account: Option<Account>,
    downloaded: bool,
    pub(super) managed_off: bool,
    task: Option<Task>,
    cancel: CancellationToken,
    error: Option<String>,
    received: Arc<AtomicU64>,
}

enum Task {
    Checking,
    Downloading,
    SigningIn { link: Option<String> },
    SigningOut,
    Removing,
}

impl Card {
    pub(super) fn status(&self) -> SubscriptionStatus {
        if !self.managed_off
            && matches!(self.agent, Some(Ok(_)))
            && self
                .account
                .as_ref()
                .is_some_and(|account| !account.models.is_empty())
        {
            SubscriptionStatus::Connected
        } else {
            SubscriptionStatus::Disconnected
        }
    }

    /// The account's models, its default first.
    pub(super) fn models(&self) -> Vec<(String, String, Option<SharedString>)> {
        let Some(account) = &self.account else {
            return Vec::new();
        };
        let mut models = account.models.clone();
        if let Some(default) = &account.default_model
            && let Some(index) = models.iter().position(|model| &model.id == default)
        {
            let model = models.remove(index);
            models.insert(0, model);
        }
        models
            .into_iter()
            .map(|model| (model.id, model.name, None))
            .collect()
    }

    pub(super) fn stop(&self) {
        self.cancel.cancel();
    }

    /// A sign-in waiting on the browser, for tests.
    #[cfg(test)]
    pub(super) fn start_test_sign_in(&mut self) -> CancellationToken {
        self.task = Some(Task::SigningIn { link: None });
        self.cancel = CancellationToken::new();
        self.cancel.clone()
    }
}

fn megabytes(bytes: u64) -> u64 {
    bytes.div_ceil(1_000_000)
}

/// Runs `work` as a runtime service. Quitting presses the card's Cancel, so the work still
/// stops its agent and deletes its session itself, within the runtime's shutdown grace.
fn service<T: Send + 'static>(
    view: &ProviderView,
    work: impl Future<Output = std::result::Result<T, Error>> + Send + 'static,
) -> Result<desktop_runtime::Reply<std::result::Result<T, Error>>> {
    let cancel = view.antigravity.cancel.clone();
    view.services.runtime.service(move |services| async move {
        tokio::pin!(work);
        tokio::select! {
            result = &mut work => return Ok(result),
            _ = services.shutdown_requested.cancelled() => cancel.cancel(),
        }
        Ok(work.await)
    })
}

impl ProviderView {
    /// Looks for the agent and the signed-in account again.
    pub(super) fn refresh_antigravity(&mut self, cx: &mut Context<Self>) {
        let Some(antigravity) = self.services.antigravity.clone() else {
            return;
        };
        if self.antigravity.task.is_some() {
            return;
        }
        let runtime = self.services.runtime.clone();
        let Ok(reply) = self.services.runtime.service(move |_| async move {
            let settings = crate::meeting::config::preferences(&runtime).await?;
            let managed_off = crate::meeting::antigravity::managed_off(&settings);
            // Turned off, the agent isn't started, but a sign-in or download left from before
            // can still be removed.
            let found = (!managed_off).then(|| antigravity.located());
            Ok((
                managed_off,
                found,
                antigravity.account(),
                antigravity.downloaded(),
            ))
        }) else {
            self.antigravity.agent = Some(Err(Error::Failed(
                "Anarlog couldn't check Google Antigravity. Try again.".into(),
            )));
            cx.notify();
            return;
        };
        self.antigravity.task = Some(Task::Checking);
        cx.spawn(async move |this, cx| {
            let result = reply.receive().await;
            let _ = this.update(cx, |this, cx| {
                let card = &mut this.antigravity;
                card.task = None;
                match result {
                    Ok((managed_off, found, account, downloaded)) => {
                        card.managed_off = managed_off;
                        card.agent = found;
                        card.account = account;
                        card.downloaded = downloaded;
                    }
                    Err(error) => card.agent = Some(Err(Error::Failed(error.to_string()))),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Starts `task` with a fresh cancel token, then refreshes the card when `reply` ends.
    fn run_antigravity<T: Send + 'static>(
        &mut self,
        task: Task,
        reply: Result<desktop_runtime::Reply<std::result::Result<T, Error>>>,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Card, T) + 'static,
    ) {
        let reply = match reply {
            Ok(reply) => reply,
            Err(error) => {
                self.antigravity.error = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        self.antigravity.task = Some(task);
        self.antigravity.error = None;
        cx.spawn(async move |this, cx| {
            let result = reply.receive().await;
            let _ = this.update(cx, |this, cx| {
                this.antigravity.task = None;
                match result {
                    Ok(Ok(value)) => done(&mut this.antigravity, value),
                    Ok(Err(Error::Cancelled)) | Err(ServiceError::Cancelled) => {}
                    Ok(Err(error)) => this.antigravity.error = Some(error.to_string()),
                    Err(error) => this.antigravity.error = Some(error.to_string()),
                }
                this.refresh_antigravity(cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn fresh_antigravity_cancel(&mut self) -> CancellationToken {
        self.antigravity.cancel.cancel();
        self.antigravity.cancel = CancellationToken::new();
        self.antigravity.cancel.clone()
    }

    fn download_antigravity(&mut self, cx: &mut Context<Self>) {
        let (Some(antigravity), Some(asset)) =
            (self.services.antigravity.clone(), release::current())
        else {
            return;
        };
        let cancel = self.fresh_antigravity_cancel();
        let received = Arc::new(AtomicU64::new(0));
        self.antigravity.received = received.clone();
        let reply = service(self, async move {
            let client = reqwest::Client::builder()
                .connect_timeout(std::time::Duration::from_secs(30))
                .build()
                .map_err(|error| Error::Failed(error.to_string()))?;
            let progress = move |bytes: u64, _total: u64| received.store(bytes, Ordering::Relaxed);
            antigravity
                .install(asset, &client, &progress, &cancel)
                .await
        });
        self.run_antigravity(Task::Downloading, reply, cx, |_, _| {});
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(250))
                    .await;
                let downloading = this
                    .update(cx, |this, cx| {
                        cx.notify();
                        matches!(this.antigravity.task, Some(Task::Downloading))
                    })
                    .unwrap_or(false);
                if !downloading {
                    break;
                }
            }
        })
        .detach();
    }

    fn sign_in_antigravity(&mut self, cx: &mut Context<Self>) {
        let Some(antigravity) = self.services.antigravity.clone() else {
            return;
        };
        let cancel = self.fresh_antigravity_cancel();
        let cancelled = cancel.clone();
        let (links_tx, mut links) = futures::channel::mpsc::unbounded();
        let reply = service(self, async move {
            let on_link = move |link: String| {
                let _ = links_tx.unbounded_send(link);
            };
            // Finding a PATH agent can start it to check it, which Cancel also stops.
            let runtime = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(Error::Cancelled),
                runtime = antigravity.runtime() => runtime?,
            };
            antigravity.sign_in(&runtime, &on_link, &cancel).await
        });
        self.run_antigravity(
            Task::SigningIn { link: None },
            reply,
            cx,
            |card, account| {
                card.account = Some(account);
            },
        );
        cx.spawn(async move |this, cx| {
            while let Some(link) = futures::StreamExt::next(&mut links).await {
                let _ = this.update(cx, |this, cx| {
                    if let Some(Task::SigningIn { link: shown }) = &mut this.antigravity.task {
                        if shown.is_none() && !cancelled.is_cancelled() {
                            cx.open_url(&link);
                        }
                        *shown = Some(link);
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn sign_out_antigravity(&mut self, cx: &mut Context<Self>) {
        let Some(antigravity) = self.services.antigravity.clone() else {
            return;
        };
        // Turned off, the profile is deleted without starting the agent to sign it out.
        let managed_off = self.antigravity.managed_off;
        self.fresh_antigravity_cancel();
        let reply = service(self, async move {
            let runtime = if managed_off {
                None
            } else {
                antigravity.runtime().await.ok()
            };
            antigravity.sign_out(runtime.as_ref()).await
        });
        self.run_antigravity(Task::SigningOut, reply, cx, |card, ()| card.account = None);
    }

    fn remove_antigravity(&mut self, cx: &mut Context<Self>) {
        let Some(antigravity) = self.services.antigravity.clone() else {
            return;
        };
        self.fresh_antigravity_cancel();
        let reply = service(self, async move { antigravity.remove_runtime().await });
        self.run_antigravity(Task::Removing, reply, cx, |card, ()| {
            card.downloaded = false
        });
    }

    fn cancel_antigravity(&mut self, cx: &mut Context<Self>) {
        self.antigravity.cancel.cancel();
        cx.notify();
    }

    /// Stops a sign-in or agent download started from the card, as its Cancel does.
    pub(super) fn cancel_antigravity_setup(&mut self, cx: &mut Context<Self>) {
        if matches!(
            self.antigravity.task,
            Some(Task::SigningIn { .. } | Task::Downloading)
        ) {
            self.cancel_antigravity(cx);
        }
    }

    pub(super) fn render_antigravity_section(
        &self,
        info: &'static ProviderInfo,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let card = &self.antigravity;
        let idle = card.task.is_none();
        let note = |text: String| {
            div()
                .text_xs()
                .line_height(px(16.))
                .text_color(colors.muted_foreground)
                .child(text)
        };
        let mut section = div()
            .flex()
            .flex_col()
            .gap_3()
            .child(controls::description(
                "Uses the Gemini models in your Google AI plan through Google's own Antigravity agent, signed in with your Google account. Summaries and chat send the note's transcript and your messages to Google. Google's Antigravity terms let Google use what you send to improve its products, with human reviewers, and ask you not to send confidential information.",
                colors,
            ));
        let mut actions = div().flex().flex_wrap().items_center().gap_2();
        match (&card.task, &card.agent) {
            (None, _) if card.managed_off => section = section.child(note(MANAGED_OFF.into())),
            (Some(Task::Downloading), _) => {
                let total = release::current().map_or(0, |asset| asset.bytes);
                let received = card.received.load(Ordering::Relaxed).min(total);
                section = section.child(note(format!(
                    "Downloading Google Antigravity… {} of {} MB",
                    megabytes(received),
                    megabytes(total)
                )));
                actions = actions.child(ghost_pill_button(
                    "antigravity-cancel",
                    "Cancel",
                    true,
                    colors,
                    Some(Box::new(
                        cx.listener(|this, _, _, cx| this.cancel_antigravity(cx)),
                    )),
                ));
            }
            (Some(Task::SigningIn { link }), _) => {
                section = section.child(note(
                    "Finish signing in with Google in your browser. Google sends you back to the agent on this computer.".into(),
                ));
                if let Some(link) = link.clone() {
                    actions = actions.child(outline_pill_button(
                        "antigravity-open-sign-in",
                        "Open sign-in page",
                        true,
                        colors,
                        Some(Box::new(move |_, _, cx: &mut gpui::App| cx.open_url(&link))),
                    ));
                }
                actions = actions.child(ghost_pill_button(
                    "antigravity-cancel",
                    "Cancel",
                    true,
                    colors,
                    Some(Box::new(
                        cx.listener(|this, _, _, cx| this.cancel_antigravity(cx)),
                    )),
                ));
            }
            (Some(Task::SigningOut), _) => section = section.child(note("Signing out…".into())),
            (Some(Task::Removing), _) => {
                section = section.child(note("Removing the download…".into()));
            }
            (Some(Task::Checking), _) | (None, None) => {
                section = section.child(note("Looking for Google Antigravity…".into()));
            }
            (None, Some(Err(Error::NotInstalled))) => {
                if let Some(asset) = release::current() {
                    section = section.child(note(format!(
                        "Anarlog downloads Google's agent, version {}, from dl.google.com: {} MB, {} MB once unpacked. An antigravity-acp on your PATH is used instead when there is one.",
                        asset.version,
                        megabytes(asset.bytes),
                        megabytes(asset.unpacked_bytes)
                    )));
                    actions = actions.child(outline_pill_button_with_icon(
                        "antigravity-download",
                        provider_logo(info, 12., colors),
                        format!(
                            "Download Google Antigravity ({} MB)",
                            megabytes(asset.bytes)
                        ),
                        true,
                        colors,
                        Some(Box::new(
                            cx.listener(|this, _, _, cx| this.download_antigravity(cx)),
                        )),
                    ));
                }
            }
            (None, Some(Err(error))) => {
                section = section.child(note(error.to_string()));
                actions = actions.child(outline_pill_button(
                    "antigravity-retry",
                    "Try again",
                    true,
                    colors,
                    Some(Box::new(cx.listener(|this, _, _, cx| {
                        this.antigravity.error = None;
                        this.refresh_antigravity(cx);
                    }))),
                ));
            }
            (None, Some(Ok(source))) => {
                section = section.child(note(
                    match source {
                        Source::Path => "Uses the antigravity-acp on your PATH.",
                        Source::Managed => "Uses Google's agent that Anarlog downloaded.",
                    }
                    .into(),
                ));
                match &card.account {
                    Some(account) => {
                        let names = account
                            .models
                            .iter()
                            .map(|model| model.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ");
                        section = section.child(note(if names.is_empty() {
                            "Signed in, but Google Antigravity listed no models. Sign out and sign in again.".into()
                        } else {
                            format!("Signed in. Models from your plan: {names}.")
                        }));
                    }
                    None => {
                        actions = actions.child(primary_pill_button(
                            "antigravity-sign-in",
                            "Sign in with Google",
                            true,
                            colors,
                            Some(Box::new(
                                cx.listener(|this, _, _, cx| this.sign_in_antigravity(cx)),
                            )),
                        ));
                    }
                }
            }
        }
        // Offered whatever the agent's state, so a sign-in can be removed without it.
        if idle && card.account.is_some() {
            actions = actions.child(destructive_ghost_button(
                "antigravity-sign-out",
                "Sign out",
                true,
                colors,
                Some(Box::new(
                    cx.listener(|this, _, _, cx| this.sign_out_antigravity(cx)),
                )),
            ));
        }
        if idle && card.downloaded {
            actions = actions.child(ghost_pill_button(
                "antigravity-remove",
                "Remove download",
                true,
                colors,
                Some(Box::new(
                    cx.listener(|this, _, _, cx| this.remove_antigravity(cx)),
                )),
            ));
        }
        if idle {
            actions = actions.child(ghost_pill_button(
                "antigravity-terms",
                "Google's terms",
                true,
                colors,
                Some(Box::new(|_, _, cx: &mut gpui::App| cx.open_url(TERMS_URL))),
            ));
        }
        section
            .when_some(card.error.clone(), |view, error| {
                view.child(
                    div()
                        .text_xs()
                        .line_height(px(16.))
                        .text_color(colors.destructive)
                        .child(error),
                )
            })
            .child(actions)
    }
}
