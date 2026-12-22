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
    Waiting,
    Code(Zeroizing<String>),
    Failed { message: String, deny: bool },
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
    dismissed: HashSet<(Arc<str>, Arc<str>)>,
    use_24_hour_time: bool,
    timezone: Option<Tz>,
}

struct Store(Entity<DeviceApproval>);

impl Global for Store {}

pub fn install(cx: &mut App) -> Entity<DeviceApproval> {
    let view = cx.new(|_| DeviceApproval::default());
    cx.set_global(Store(view.clone()));
    view
}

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

    fn refused(&mut self, error: ServiceError, cx: &mut Context<Self>) {
        if error.to_string() == REQUEST_CHANGED {
            self.close(cx);
            toasts::info(REQUEST_CHANGED, cx);
        } else {
            self.show_error(error);
        }
    }
}

fn asked(
    request: &DeviceRequest,
    locale: &str,
    use_24_hour_time: bool,
    timezone: Option<Tz>,
) -> String {
    let time = request.created_at.map(|at| {
        let format = if use_24_hour_time {
            "%H:%M"
        } else {
            "%-I:%M %p"
        };
        match timezone {
            Some(zone) => at.with_timezone(&zone).format(format).to_string(),
            None => at.with_timezone(&Local).format(format).to_string(),
        }
    });
    let msgid = match (
        request.name.is_some(),
        request.platform.is_some(),
        time.is_some(),
    ) {
        (true, true, true) => "{name} ({platform}) asked to sync at {time}.",
        (true, true, false) => "{name} ({platform}) asked to sync.",
        (true, false, true) => "{name} asked to sync at {time}.",
        (true, false, false) => "{name} asked to sync.",
        (false, true, true) => "A new device ({platform}) asked to sync at {time}.",
        (false, true, false) => "A new device ({platform}) asked to sync.",
        (false, false, true) => "A new device asked to sync at {time}.",
        (false, false, false) => "A new device asked to sync.",
    };
    crate::i18n::tf_for(
        locale,
        msgid,
        &[
            ("name", request.name.as_deref().unwrap_or_default()),
            ("platform", request.platform.unwrap_or_default()),
            ("time", time.as_deref().unwrap_or_default()),
        ],
    )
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
        let locale = crate::i18n::current_locale(cx);
        let tr = |msgid: &'static str| crate::i18n::t_static(locale, msgid);
        let name = prompt.request.name.as_deref();
        let asked = asked(
            &prompt.request,
            locale,
            self.use_24_hour_time,
            self.timezone,
        );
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
                tr("Deny"),
                Variant::OutlineDestructive,
                Self::deny,
                cx,
            )
        };
        let (title, body, buttons): (String, AnyElement, Vec<AnyElement>) = match &prompt.step {
            Step::Ask => (
                tr("Approve new device?").into(),
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().text_sm().line_height(px(20.)).child(asked))
                    .child(muted(
                        tr("Only continue if you're setting up this device."),
                        &colors,
                    ))
                    .into_any_element(),
                vec![
                    deny(cx),
                    action(
                        "device-approval-later",
                        tr("Not now"),
                        Variant::Ghost,
                        Self::close,
                        cx,
                    ),
                    action(
                        "device-approval-continue",
                        tr("Continue"),
                        Variant::Primary,
                        Self::proceed,
                        cx,
                    ),
                ],
            ),
            Step::Waiting => (
                tr("Approve new device?").into(),
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(spinner(16., colors.muted_foreground))
                    .child(muted(
                        match name {
                            Some(name) => crate::i18n::tf_for(
                                locale,
                                "Waiting for {name} to show a code…",
                                &[("name", name)],
                            ),
                            None => tr("Waiting for the new device to show a code…").to_owned(),
                        },
                        &colors,
                    ))
                    .into_any_element(),
                vec![
                    deny(cx),
                    action(
                        "device-approval-cancel",
                        tr("Cancel"),
                        Variant::Outline,
                        Self::close,
                        cx,
                    ),
                ],
            ),
            Step::Code(code) => (
                match name {
                    Some(name) => crate::i18n::tf_for(
                        locale,
                        "Check that {name} shows this code",
                        &[("name", name)],
                    ),
                    None => tr("Check that the new device shows this code").to_owned(),
                },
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
                    .child(muted(tr("Only approve if the codes match."), &colors))
                    .into_any_element(),
                vec![
                    deny(cx),
                    action(
                        "device-approval-not-now",
                        tr("Not now"),
                        Variant::Ghost,
                        Self::close,
                        cx,
                    ),
                    action(
                        "device-approval-approve",
                        tr("Approve"),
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
                    tr("Close"),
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
                        .font(crate::ui::theme::heading_font())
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
