//! The prompt that asks before another device gets this account's recovery key. The user
//! continues, checks that both devices show the same verification code, then approves or
//! denies. The app raises it for new requests with [`ask`]; the Sync page opens it with
//! [`review`].

use std::{collections::HashSet, sync::Arc, time::Duration};

use chrono::Local;
use chrono_tz::Tz;
use desktop_runtime::ServiceError;
use gpui::{
    AnyElement, App, Context, Entity, FontWeight, Global, Render, SharedString, Task, Window, div,
    prelude::*, px,
};
use zeroize::Zeroizing;

use super::{
    calls::{
        self, CloudCalls, DeviceRequest, REQUEST_CHANGED, REVIEWED_ELSEWHERE, SyncCommand,
        UNVERIFIED_DEVICE,
    },
    sync_view::grouped,
    teams_view::{Variant, button, spinner},
};
use crate::{
    application::toasts,
    ui::theme::{Theme, monospace_font, radius, theme},
    workspace::resource_list as list,
};

const CODE_POLL: Duration = Duration::from_secs(2);

enum Step {
    Ask,
    /// Waiting for the new device to reveal its nonce.
    Waiting,
    Code(Zeroizing<String>),
    Failed {
        message: String,
        deny: bool,
    },
}

struct Prompt {
    calls: Arc<dyn CloudCalls>,
    request: DeviceRequest,
    step: Step,
    pending: bool,
    error: Option<String>,
    _poll: Option<Task<()>>,
}

#[derive(Default)]
pub struct DeviceApproval {
    prompt: Option<Prompt>,
    /// Requests the user answered or put off in this session, by ID and commitment: a request
    /// the new device restarted asks again.
    dismissed: HashSet<(Arc<str>, Arc<str>)>,
    use_24_hour_time: bool,
    timezone: Option<Tz>,
}

struct Store(Entity<DeviceApproval>);

impl Global for Store {}

/// Creates the app-wide prompt; the main window renders the returned view.
pub fn install(cx: &mut App) -> Entity<DeviceApproval> {
    let view = cx.new(|_| DeviceApproval::default());
    cx.set_global(Store(view.clone()));
    view
}

/// Asks about the first request the user hasn't answered or put off in this session.
pub fn ask(requests: Vec<DeviceRequest>, cx: &mut App) {
    update(cx, |this, cx| {
        if let Some(request) = requests.into_iter().find(|request| {
            !this
                .dismissed
                .contains(&(request.request_id.clone(), request.commitment.clone()))
        }) {
            this.open(request, cx);
        }
    });
}

/// Opens the prompt for a request the user picked on the Sync page.
pub fn review(request: DeviceRequest, cx: &mut App) {
    update(cx, |this, cx| this.open(request, cx));
}

fn update(cx: &mut App, update: impl FnOnce(&mut DeviceApproval, &mut Context<DeviceApproval>)) {
    if let Some(view) = cx.try_global::<Store>().map(|store| store.0.clone()) {
        view.update(cx, update);
    }
}

impl DeviceApproval {
    pub fn set_clock(&mut self, use_24_hour_time: bool, timezone: Option<Tz>) {
        self.use_24_hour_time = use_24_hour_time;
        self.timezone = timezone;
    }

    fn open(&mut self, request: DeviceRequest, cx: &mut Context<Self>) {
        if self.prompt.is_some() {
            return;
        }
        let Some(calls) = calls::installed(cx) else {
            return;
        };
        self.prompt = Some(Prompt {
            calls,
            request,
            step: Step::Ask,
            pending: false,
            error: None,
            _poll: None,
        });
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if let Some(prompt) = self.prompt.take() {
            self.dismissed
                .insert((prompt.request.request_id, prompt.request.commitment));
        }
        cx.notify();
    }

    fn run(
        &mut self,
        command: impl FnOnce(String) -> SyncCommand,
        done: impl FnOnce(
            &mut Self,
            Result<Option<Zeroizing<String>>, ServiceError>,
            &mut Context<Self>,
        ) + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(prompt) = &mut self.prompt else {
            return;
        };
        if prompt.pending {
            return;
        }
        prompt.pending = true;
        prompt.error = None;
        let work = prompt
            .calls
            .sync(command(prompt.request.request_id.to_string()));
        cx.spawn(async move |this, cx| {
            let result = work.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(prompt) = &mut this.prompt {
                    prompt.pending = false;
                }
                done(this, result, cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn fail(&mut self, error: ServiceError) {
        if let Some(prompt) = &mut self.prompt {
            let message = error.to_string();
            prompt.step = Step::Failed {
                deny: message == UNVERIFIED_DEVICE || message == REVIEWED_ELSEWHERE,
                message,
            };
        }
    }

    fn show_error(&mut self, error: ServiceError) {
        if let Some(prompt) = &mut self.prompt {
            prompt.error = Some(error.to_string());
        }
    }

    fn proceed(&mut self, cx: &mut Context<Self>) {
        self.run(
            SyncCommand::ReviewDevice,
            |this, result, cx| match result {
                Ok(_) => this.wait_for_code(cx),
                Err(error) => this.fail(error),
            },
            cx,
        );
    }

    /// Checks for the new device's code now, then every 2 seconds until it arrives.
    fn wait_for_code(&mut self, cx: &mut Context<Self>) {
        let Some(prompt) = &mut self.prompt else {
            return;
        };
        prompt.step = Step::Waiting;
        let calls = prompt.calls.clone();
        let id = prompt.request.request_id.to_string();
        prompt._poll = Some(cx.spawn(async move |this, cx| {
            loop {
                let result = calls.sync(SyncCommand::DeviceCode(id.clone())).await;
                let waiting = this
                    .update(cx, |this, cx| {
                        cx.notify();
                        match result {
                            Ok(Some(code)) => {
                                if let Some(prompt) = &mut this.prompt {
                                    prompt.step = Step::Code(code);
                                }
                                false
                            }
                            // Not revealed yet, or a failed check that the next one retries.
                            Ok(None) => true,
                            Err(error) => {
                                this.fail(error);
                                false
                            }
                        }
                    })
                    .unwrap_or(false);
                if !waiting {
                    break;
                }
                cx.background_executor().timer(CODE_POLL).await;
            }
        }));
        cx.notify();
    }

    fn approve(&mut self, cx: &mut Context<Self>) {
        self.run(
            SyncCommand::ApproveDevice,
            |this, result, cx| match result {
                Ok(_) => {
                    this.close(cx);
                    toasts::success("New device approved", cx);
                }
                Err(error) => this.refused(error, cx),
            },
            cx,
        );
    }

    fn deny(&mut self, cx: &mut Context<Self>) {
        self.run(
            SyncCommand::DenyDevice,
            |this, result, cx| match result {
                Ok(_) => this.close(cx),
                Err(error) => this.refused(error, cx),
            },
            cx,
        );
    }

    /// A request that changed under the prompt closes it, so the next listing can ask about the
    /// new one; any other error stays on the prompt.
    fn refused(&mut self, error: ServiceError, cx: &mut Context<Self>) {
        if error.to_string() == REQUEST_CHANGED {
            self.close(cx);
            toasts::info(REQUEST_CHANGED, cx);
        } else {
            self.show_error(error);
        }
    }
}

fn device_name(request: &DeviceRequest) -> String {
    request.name.as_deref().unwrap_or("A new device").to_owned()
}

/// "John's iPhone (iOS) asked to sync at 12:03."
fn asked(request: &DeviceRequest, use_24_hour_time: bool, timezone: Option<Tz>) -> String {
    let mut text = device_name(request);
    if let Some(platform) = request.platform {
        text.push_str(&format!(" ({platform})"));
    }
    text.push_str(" asked to sync");
    if let Some(at) = request.created_at {
        let format = if use_24_hour_time {
            "%H:%M"
        } else {
            "%-I:%M %p"
        };
        let time = match timezone {
            Some(zone) => at.with_timezone(&zone).format(format).to_string(),
            None => at.with_timezone(&Local).format(format).to_string(),
        };
        text.push_str(&format!(" at {time}"));
    }
    text.push('.');
    text
}

fn muted(text: impl Into<SharedString>, colors: &Theme) -> gpui::Div {
    div()
        .text_sm()
        .line_height(px(20.))
        .text_color(colors.muted_foreground)
        .child(text.into())
}

impl Render for DeviceApproval {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(prompt) = &self.prompt else {
            return div().into_any_element();
        };
        let colors = theme(window);
        let pending = prompt.pending;
        let name = device_name(&prompt.request);
        let asked = asked(&prompt.request, self.use_24_hour_time, self.timezone);
        let action = |id: &'static str,
                      label: &'static str,
                      variant: Variant,
                      act: fn(&mut Self, &mut Context<Self>),
                      cx: &mut Context<Self>| {
            button(id, label, variant, false, None, !pending, &colors)
                .when(!pending, |view| {
                    view.on_click(cx.listener(move |this, _, _, cx| act(this, cx)))
                })
                .into_any_element()
        };
        let deny = |cx: &mut Context<Self>| {
            action(
                "device-approval-deny",
                "Deny",
                Variant::OutlineDestructive,
                Self::deny,
                cx,
            )
        };
        let (title, body, buttons): (String, AnyElement, Vec<AnyElement>) = match &prompt.step {
            Step::Ask => (
                "Approve new device?".into(),
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().text_sm().line_height(px(20.)).child(asked))
                    .child(muted(
                        "Only continue if you're setting up this device.",
                        &colors,
                    ))
                    .into_any_element(),
                vec![
                    deny(cx),
                    action(
                        "device-approval-later",
                        "Not now",
                        Variant::Ghost,
                        Self::close,
                        cx,
                    ),
                    action(
                        "device-approval-continue",
                        "Continue",
                        Variant::Primary,
                        Self::proceed,
                        cx,
                    ),
                ],
            ),
            Step::Waiting => (
                "Approve new device?".into(),
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(spinner(16., colors.muted_foreground))
                    .child(muted(
                        format!("Waiting for {name} to show a code…"),
                        &colors,
                    ))
                    .into_any_element(),
                vec![
                    deny(cx),
                    action(
                        "device-approval-cancel",
                        "Cancel",
                        Variant::Outline,
                        Self::close,
                        cx,
                    ),
                ],
            ),
            Step::Code(code) => (
                format!("Check that {name} shows this code"),
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .py_4()
                            .rounded(radius::LG)
                            .bg(colors.muted)
                            .flex()
                            .justify_center()
                            .font_family(monospace_font(cx))
                            .text_size(px(32.))
                            .line_height(px(40.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(grouped(code)),
                    )
                    .child(muted("Only approve if the codes match.", &colors))
                    .into_any_element(),
                vec![
                    deny(cx),
                    action(
                        "device-approval-not-now",
                        "Not now",
                        Variant::Ghost,
                        Self::close,
                        cx,
                    ),
                    action(
                        "device-approval-approve",
                        "Approve",
                        Variant::Primary,
                        Self::approve,
                        cx,
                    ),
                ],
            ),
            Step::Failed {
                message,
                deny: can_deny,
            } => {
                let mut buttons = Vec::new();
                if *can_deny {
                    buttons.push(deny(cx));
                }
                buttons.push(action(
                    "device-approval-close",
                    "Close",
                    Variant::Outline,
                    Self::close,
                    cx,
                ));
                (
                    message.clone(),
                    muted(asked, &colors).into_any_element(),
                    buttons,
                )
            }
        };
        list::modal(
            window,
            div()
                .id("device-approval")
                .w(px(384.))
                .p_6()
                .flex()
                .flex_col()
                .gap_4()
                .rounded(radius::XL)
                .border_1()
                .border_color(colors.border)
                .bg(colors.background)
                .shadow_lg()
                .occlude()
                .child(
                    div()
                        .text_lg()
                        .line_height(px(28.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title),
                )
                .child(body)
                .children(prompt.error.clone().map(|error| {
                    div()
                        .text_xs()
                        .line_height(px(16.))
                        .text_color(colors.destructive)
                        .child(error)
                }))
                .child(div().flex().justify_end().gap_2().children(buttons))
                .into_any_element(),
        )
    }
}
