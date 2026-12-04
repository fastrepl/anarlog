//! The personal Pro trial dialogs from `auth/billing.tsx`: trial started, payment reminder
//! (7 and 3 days before the end, without a payment method) and trial ended. Each shows once
//! per account; shipping keeps that in localStorage, the native app in `app_settings`. A channel
//! run also counts the dialogs shipping showed, from its bridge release's mirror.
//! The reminder ends with shipping's referral nudge when the account can still refer friends.
//! An EU account that just turned paid also chooses here where its meetings are processed
//! (FAS-78, `processing`).

use std::collections::BTreeSet;

use anlg_desktop_identity::webview_storage::{
    Snapshot, TRIAL_ENDED_SEEN, TRIAL_PAYMENT_REMINDER_SEEN, TRIAL_STARTED_SEEN, WebviewStorage,
};
use desktop_runtime::{RuntimeHandle, ServiceError};
use gpui::{
    Context, EventEmitter, FocusHandle, FontWeight, Hsla, KeyDownEvent, Render, SharedString,
    Window, div, prelude::*, px,
};
use serde_json::json;

use crate::ui::theme::{Theme, radius, theme};

use super::{
    account::{self, Account},
    cloud::{CloudServices, Referrals},
    processing::{self, ProcessingRegion},
};
use crate::ui::a11y::Accessible;

const SEEN_KEY: &str = "gpui_trial_dialogs_seen";
const PRO_TRIAL_DAYS: i64 = super::onboarding::PRO_TRIAL_DAYS as i64;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dialog {
    Started {
        days: i64,
        has_payment_method: bool,
    },
    Reminder {
        days: i64,
    },
    Ended,
    /// Where the account's meetings are processed; it has no close button. `device` offers
    /// this computer as the second choice.
    Processing {
        account: std::sync::Arc<str>,
        device: bool,
    },
}

/// Shipping's `canShowPersonalTrialDialogs`: signed in, account loaded, and every workspace
/// seat on the free tier.
fn personal(account: &Account) -> bool {
    account.user.is_some()
        && account.claims.is_some()
        && account.workspaces.as_ref().is_some_and(|workspaces| {
            workspaces
                .iter()
                .all(|workspace| workspace.tier == account::WorkspaceTier::Free)
        })
}

/// The dialog to show now and the key that marks it seen.
pub fn next(account: &Account, now: i64, seen: &BTreeSet<String>) -> Option<(Dialog, String)> {
    if !personal(account) {
        return None;
    }
    let user = &account.user.as_ref()?.id;
    let billing = account.billing(now);
    let unseen = |key: String| (!seen.contains(&key)).then_some(key);
    if billing.is_trialing {
        if let Some(key) = unseen(format!("trial_started_seen:{user}")) {
            let dialog = Dialog::Started {
                days: billing.trial_days_remaining.unwrap_or(PRO_TRIAL_DAYS),
                has_payment_method: billing.has_payment_method,
            };
            return Some((dialog, key));
        }
        let days = billing.trial_days_remaining?;
        let threshold = if days <= 3 {
            3
        } else if days <= 7 {
            7
        } else {
            return None;
        };
        if billing.has_payment_method {
            return None;
        }
        let end = billing.trial_end.unwrap_or_default() * 1000;
        let key = unseen(format!(
            "trial_payment_reminder_seen:{user}:{end}:{threshold}"
        ))?;
        return Some((Dialog::Reminder { days }, key));
    }
    if billing.trial_end.is_some() && !billing.is_paid {
        let key = unseen(format!("trial_ended_seen:{user}"))?;
        return Some((Dialog::Ended, key));
    }
    None
}

/// The dialogs shipping marked seen (`anarlog:<key>` = `"1"`); the keys here are the same without
/// the `anarlog:` prefix.
fn shipping_seen(mirror: &Snapshot) -> impl Iterator<Item = String> + '_ {
    [
        TRIAL_STARTED_SEEN,
        TRIAL_ENDED_SEEN,
        TRIAL_PAYMENT_REMINDER_SEEN,
    ]
    .into_iter()
    .flat_map(move |prefix| {
        let key = prefix.strip_prefix("anarlog:").unwrap_or(prefix);
        mirror
            .with_prefix(prefix)
            .filter(|(_, value)| *value == "1")
            .map(move |(rest, _)| format!("{key}{rest}"))
    })
}

/// Shipping's `canRefer`: referrals are on, the account is eligible and has friends left.
pub fn can_refer(referrals: &Referrals) -> bool {
    referrals.enabled && referrals.eligible && referrals.remaining > 0
}

/// The reminder's "Invite friends" link; the host opens Settings › Invite friends in a new tab.
pub struct ReferFriend;

/// A processing choice other than Anarlog Cloud; the host opens Settings › Transcription.
pub struct OpenProviderSettings;

pub struct TrialDialogs {
    runtime: RuntimeHandle,
    cloud: Option<CloudServices>,
    seen: Option<BTreeSet<String>>,
    open: Option<Dialog>,
    can_refer: bool,
    /// The processing choice keeps keyboard focus inside the dialog, on its choices.
    focus: FocusHandle,
    choices: [FocusHandle; 3],
    _account: gpui::Subscription,
    _ask: gpui::Subscription,
}

impl EventEmitter<ReferFriend> for TrialDialogs {}
impl EventEmitter<OpenProviderSettings> for TrialDialogs {}

impl TrialDialogs {
    /// `shipping`: the bridge release's mirror, in a channel run.
    pub fn new(
        runtime: RuntimeHandle,
        shipping: Option<WebviewStorage>,
        cx: &mut Context<Self>,
    ) -> Self {
        let account = cx.observe_global::<Account>(|this, cx| this.evaluate(cx));
        let ask = cx.observe_global::<processing::Ask>(|this, cx| this.evaluate(cx));
        let this = Self {
            runtime: runtime.clone(),
            cloud: None,
            seen: None,
            open: None,
            can_refer: false,
            focus: cx.focus_handle(),
            choices: [
                cx.focus_handle().tab_stop(true),
                cx.focus_handle().tab_stop(true),
                cx.focus_handle().tab_stop(true),
            ],
            _account: account,
            _ask: ask,
        };
        cx.spawn(async move |this, cx| {
            // Before the runtime is ready, reads fail as busy and every dialog would show again; a
            // channel run is ready only after the replaced app released its locks, so its mirror
            // below holds that app's last writes too.
            if !crate::runtime_bridge::ready(&runtime).await {
                return;
            }
            let stored = super::local::data::setting_value(&runtime, SEEN_KEY.into()).await;
            let mut seen = stored
                .ok()
                .flatten()
                .and_then(|value| serde_json::from_value::<BTreeSet<String>>(value).ok())
                .unwrap_or_default();
            // Showing a dialog saves the merged set to `app_settings`.
            if let Some(shipping) = shipping {
                match cx.background_spawn(async move { shipping.read() }).await {
                    Ok(Some(mirror)) => seen.extend(shipping_seen(&mirror)),
                    Ok(None) => {}
                    Err(error) => {
                        tracing::warn!(%error, "shipping's trial dialog state is unreadable")
                    }
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.seen = Some(seen);
                this.evaluate(cx);
            });
        })
        .detach();
        this
    }

    pub fn set_cloud(&mut self, cloud: CloudServices) {
        self.cloud = Some(cloud);
    }

    /// For previews without a cloud account: whether the reminder offers referrals.
    pub fn set_can_refer(&mut self, can_refer: bool, cx: &mut Context<Self>) {
        self.can_refer = can_refer;
        cx.notify();
    }

    fn evaluate(&mut self, cx: &mut Context<Self>) {
        if self.open.is_some() {
            return;
        }
        if let Some(question) = cx
            .try_global::<processing::Ask>()
            .and_then(|ask| ask.0.clone())
            && account::current(cx)
                .user
                .is_some_and(|user| user.id == question.account)
        {
            self.open = Some(Dialog::Processing {
                account: question.account,
                device: question.device,
            });
            cx.notify();
            return;
        }
        let Some(seen) = &mut self.seen else {
            return;
        };
        let Some((dialog, key)) = next(&account::current(cx), account::now(), seen) else {
            return;
        };
        seen.insert(key);
        let stored = json!(seen).to_string();
        match &dialog {
            Dialog::Reminder { days } => {
                crate::telemetry::track(
                    "trial_payment_reminder_shown",
                    &[
                        ("days_remaining", json!(days)),
                        ("reminder_threshold", json!(if *days <= 3 { 3 } else { 7 })),
                    ],
                );
                self.load_referrals(cx);
            }
            Dialog::Ended => {
                crate::telemetry::track(
                    "paywall_viewed",
                    &[
                        ("entry_point", json!("trial_ended_dialog")),
                        ("feature", json!("pro_plan")),
                    ],
                );
            }
            Dialog::Started { .. } | Dialog::Processing { .. } => {}
        }
        self.open = Some(dialog);
        let write = self.runtime.submit(move |services| async move {
            services
                .executor
                .execute(
                    "INSERT INTO app_settings (id, value_json, updated_at) VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')) ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at".into(),
                    vec![json!(SEEN_KEY), json!(stored)],
                )
                .await
                .map(|_| ())
                .map_err(|error| ServiceError::Failed(error.to_string().into()))
        });
        cx.background_executor()
            .spawn(async move {
                if let Ok(reply) = write
                    && let Err(error) = reply.receive().await
                {
                    tracing::warn!(%error, "trial dialog state was not saved");
                }
            })
            .detach();
        cx.notify();
    }

    /// Shipping's referral summary query; the nudge appears once it says the account can refer.
    fn load_referrals(&mut self, cx: &mut Context<Self>) {
        let Some(cloud) = self.cloud.clone() else {
            return;
        };
        self.can_refer = false;
        cx.spawn(async move |this, cx| {
            let can = cloud
                .referrals()
                .await
                .is_ok_and(|summary| can_refer(&summary));
            let _ = this.update(cx, |this, cx| {
                this.can_refer = can;
                if can && let Some(Dialog::Reminder { days }) = &this.open {
                    crate::telemetry::track(
                        "referral_nudge_shown",
                        &[
                            ("surface", json!("desktop")),
                            ("reminder_threshold", json!(if *days <= 3 { 3 } else { 7 })),
                        ],
                    );
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.open = None;
        cx.notify();
        self.evaluate(cx);
    }

    /// Saves the answer; only Anarlog Cloud (EU or US) then saves the paid defaults, and the
    /// other choice opens the provider settings instead.
    fn choose(&mut self, region: ProcessingRegion, cx: &mut Context<Self>) {
        let Some(Dialog::Processing { account, device }) = self.open.clone() else {
            return;
        };
        cx.set_global(processing::Ask(None));
        let hosted = matches!(region, ProcessingRegion::Us | ProcessingRegion::Eu);
        let runtime = self.runtime.clone();
        let services = cx
            .try_global::<crate::meeting::config::ProviderServices>()
            .cloned();
        cx.spawn(async move |_, cx| {
            if let Err(error) = processing::choose(&runtime, &account, region).await {
                tracing::warn!(%error, "processing choice was not saved");
                let question = processing::Question { account, device };
                cx.update(|cx| cx.set_global(processing::Ask(Some(question))));
                return;
            }
            if hosted && let Some(services) = services {
                cx.update(|cx| super::providers::configure(services, account, false, cx));
            }
        })
        .detach();
        if !hosted {
            cx.emit(OpenProviderSettings);
        }
        self.close(cx);
    }

    fn open_web(
        &mut self,
        path: &'static str,
        params: Vec<(&'static str, String)>,
        cx: &mut Context<Self>,
    ) {
        if let Some(cloud) = self.cloud.clone() {
            cx.background_executor()
                .spawn(async move {
                    if let Err(error) = cloud.open_web(path, params, None).await {
                        tracing::warn!(%error, "billing page did not open");
                    }
                })
                .detach();
        }
        self.close(cx);
    }
}

fn button(
    id: &'static str,
    label: crate::i18n::LocalizedText,
    primary: bool,
    colors: &Theme,
) -> gpui::Stateful<gpui::Div> {
    let base = div()
        .id(id)
        .a11y_button(label.text)
        .a11y_language(label.locale)
        .h(px(32.))
        .px_4()
        .flex()
        .items_center()
        .justify_center()
        .rounded(radius::FULL)
        .text_xs()
        .font_weight(crate::ui::theme::MEDIUM)
        .cursor_pointer()
        .child(label.text);
    if primary {
        let dark = colors.background.l < 0.5;
        let (bg, fg): (Hsla, Hsla) = if dark {
            (gpui::white(), gpui::black())
        } else {
            (colors.primary, colors.primary_foreground)
        };
        base.bg(bg)
            .text_color(fg)
            .shadow_sm()
            .hover(move |style| style.bg(bg.opacity(0.9)))
    } else {
        let hover = colors.background.opacity(0.8);
        base.border_1()
            .border_color(colors.border.opacity(0.7))
            .bg(colors.background.opacity(0.5))
            .shadow_xs()
            .hover(move |style| style.bg(hover))
    }
}

/// One processing choice. They all look the same so none reads as the default.
fn choice(
    id: &'static str,
    title: crate::i18n::LocalizedText,
    description: &'static str,
    focus: &FocusHandle,
    window: &Window,
    colors: &Theme,
) -> gpui::Stateful<gpui::Div> {
    let hover = colors.muted.opacity(0.6);
    div()
        .id(id)
        .track_focus(focus)
        .a11y_button(title.text)
        .a11y_language(title.locale)
        .aria_description(description)
        .w_full()
        .px_3()
        .py_2p5()
        .flex()
        .flex_col()
        .gap_0p5()
        .rounded(radius::LG)
        .border_1()
        .border_color(if focus.is_focused(window) {
            colors.ring
        } else {
            colors.border.opacity(0.7)
        })
        .bg(colors.background.opacity(0.5))
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(
            div()
                .text_size(px(13.))
                .line_height(px(18.))
                .font_weight(crate::ui::theme::MEDIUM)
                .child(title.text),
        )
        .child(
            div()
                .text_xs()
                .line_height(px(16.5))
                .text_color(colors.muted_foreground)
                .child(description),
        )
}

/// `TrialDialogIcon`: the app icon, warm for an active trial and dimmed once it ended.
fn icon(started: bool) -> impl IntoElement {
    div()
        .size(px(56.))
        .rounded(radius::XL)
        .overflow_hidden()
        .shadow(vec![gpui::BoxShadow {
            color: if started {
                gpui::rgba(0xb4530938).into()
            } else {
                gpui::rgba(0x0000002e).into()
            },
            offset: gpui::point(px(0.), px(14.)),
            blur_radius: px(22.),
            spread_radius: px(0.),
            inset: false,
        }])
        .child(
            gpui::img("product/AnarlogIcon.png")
                .size_full()
                .when(!started, |image| image.grayscale(true).opacity(0.58)),
        )
}

impl Render for TrialDialogs {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(dialog) = self.open.clone() else {
            return div().into_any_element();
        };
        let colors = theme(window);
        let (started, (title, title_locale), description) = match &dialog {
            Dialog::Started {
                days,
                has_payment_method,
            } => {
                let heading = crate::i18n::t_resolved("Your Pro trial just started", cx);
                let days_str = days.to_string();
                let desc = crate::i18n::tf(
                    if *has_payment_method {
                        "Your {days}-day Pro trial starts now. Pro will continue automatically when it ends."
                    } else {
                        "Your {days}-day Pro trial starts now. Add a payment method before it ends to keep Pro."
                    },
                    &[("days", &days_str)],
                    cx,
                );
                (true, (heading.text.to_owned(), heading.locale), desc)
            }
            Dialog::Reminder { days } => {
                let title = if *days == 1 {
                    let heading = crate::i18n::t_resolved("Your Pro trial ends in 1 day", cx);
                    (heading.text.to_owned(), heading.locale)
                } else {
                    let days_str = days.to_string();
                    crate::i18n::tf_resolved(
                        "Your Pro trial ends in {daysRemaining} days",
                        &[("daysRemaining", &days_str)],
                        cx,
                    )
                };
                let desc = crate::i18n::t(
                    "Add a payment method before it ends to keep using Pro without an interruption.",
                    cx,
                )
                .to_owned();
                (true, title, desc)
            }
            Dialog::Ended => {
                let heading = crate::i18n::t_resolved("Your Pro trial has ended", cx);
                let desc = crate::i18n::t(
                    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
                        "Your notes and recordings are safe. Free local transcription still works. Upgrade anytime to keep Pro features."
                    } else {
                        "Your notes and recordings are safe. Upgrade anytime to keep cloud transcription and Pro features, or configure your own transcription provider."
                    },
                    cx,
                )
                .to_owned();
                (false, (heading.text.to_owned(), heading.locale), desc)
            }
            Dialog::Processing { .. } => {
                let heading =
                    crate::i18n::t_resolved("Where should your meetings be processed?", cx);
                let desc = crate::i18n::t(
                    "Pro includes transcription and summaries on Anarlog Cloud, in the EU or the US. Nothing is sent to either unless you choose it.",
                    cx,
                )
                .to_owned();
                (true, (heading.text.to_owned(), heading.locale), desc)
            }
        };
        let reminder_days = match &dialog {
            Dialog::Reminder { days } => Some(*days),
            _ => None,
        };
        let nudge = (matches!(dialog, Dialog::Reminder { .. }) && self.can_refer).then(|| {
            let threshold = reminder_days.map_or(7, |d| if d <= 3 { 3 } else { 7 });
            let invite_friends = crate::i18n::t_resolved("Invite friends", cx);
            div()
                .pt_4()
                .border_t_1()
                .border_color(colors.border.opacity(0.6))
                .flex()
                .flex_col()
                .items_center()
                .gap_2()
                .text_center()
                .child(
                    div()
                        .text_size(px(13.))
                        .line_height(px(20.))
                        .font_weight(crate::ui::theme::MEDIUM)
                        .child(crate::i18n::t("Need more time? Refer a friend.", cx)),
                )
                .child(
                    div()
                        .text_xs()
                        .line_height(px(19.5))
                        .text_color(colors.muted_foreground)
                        .child(crate::i18n::t(
                            "When they start their free trial, yours gets one more month. Up to 3 friends.",
                            cx,
                        )),
                )
                .child(
                    div()
                        .id("trial-refer-friend")
                        .a11y_button(invite_friends.text)
                        .a11y_language(invite_friends.locale)
                        .text_xs()
                        .line_height(px(16.))
                        .font_weight(crate::ui::theme::MEDIUM)
                        .text_color(colors.primary)
                        .cursor_pointer()
                        .hover(|style| style.underline())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            crate::telemetry::track(
                                "referral_nudge_clicked",
                                &[
                                    ("surface", json!("desktop")),
                                    ("reminder_threshold", json!(threshold)),
                                ],
                            );
                            cx.emit(ReferFriend);
                            this.close(cx);
                        }))
                        .child(invite_friends.text),
                )
        });
        let processing = matches!(dialog, Dialog::Processing { .. });
        if processing && !self.focus.contains_focused(window, cx) {
            window.focus(&self.focus, cx);
        }
        let [eu_focus, us_focus, second_focus] = self.choices.clone();
        let footer = match dialog {
            Dialog::Processing { device, .. } => {
                let (second, id, title, description) = if device {
                    (
                        ProcessingRegion::Device,
                        "processing-device",
                        "This device",
                        "Transcription and summaries run on this Mac, so nothing is sent out for processing. You pick and download the on-device models next.",
                    )
                } else {
                    (
                        ProcessingRegion::OwnProvider,
                        "processing-own-provider",
                        "Use my own provider",
                        "Pick a transcription and AI provider in Settings, including ones that process data in the EU.",
                    )
                };
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        choice(
                            "processing-eu",
                            crate::i18n::t_resolved("Anarlog Cloud (EU)", cx),
                            crate::i18n::t(
                                "Audio and transcripts are processed in the EU, on Anarlog's servers and its AI providers' EU infrastructure. Your account, billing and encrypted sync stay in the US.",
                                cx,
                            ),
                            &eu_focus,
                            window,
                            &colors,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.choose(ProcessingRegion::Eu, cx)
                        })),
                    )
                    .child(
                        choice(
                            "processing-us",
                            crate::i18n::t_resolved("Anarlog Cloud (US)", cx),
                            crate::i18n::t(
                                "Audio and transcripts are processed on Anarlog's servers in the US and by its AI providers.",
                                cx,
                            ),
                            &us_focus,
                            window,
                            &colors,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.choose(ProcessingRegion::Us, cx)
                        })),
                    )
                    .child(
                        choice(
                            id,
                            crate::i18n::t_resolved(title, cx),
                            crate::i18n::t(description, cx),
                            &second_focus,
                            window,
                            &colors,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| this.choose(second, cx))),
                    )
                    .child(
                        div()
                            .pt_1()
                            .text_xs()
                            .text_center()
                            .text_color(colors.muted_foreground)
                            .child(crate::i18n::t("You can change this later in Settings.", cx)),
                    )
            }
            Dialog::Started { .. } => div().child(
                button(
                    "trial-got-it",
                    crate::i18n::t_resolved("Got it", cx),
                    true,
                    &colors,
                )
                .w_full()
                .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            ),
            Dialog::Reminder { days } => {
                let threshold = if days <= 3 { 3 } else { 7 };
                div()
                    .grid()
                    .grid_cols(2)
                    .gap_2()
                    .child(
                        button(
                            "trial-not-now",
                            crate::i18n::t_resolved("Not now", cx),
                            false,
                            &colors,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                    )
                    .child(
                        button(
                            "trial-add-payment",
                            crate::i18n::t_resolved("Add payment method", cx),
                            true,
                            &colors,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            crate::telemetry::track(
                                "trial_payment_method_clicked",
                                &[
                                    ("days_remaining", json!(days)),
                                    ("reminder_threshold", json!(threshold)),
                                ],
                            );
                            this.open_web(
                                "/app/portal",
                                vec![("intent", "payment_method_update".into())],
                                cx,
                            )
                        })),
                    )
            }
            Dialog::Ended => div()
                .grid()
                .grid_cols(2)
                .gap_2()
                .child(
                    button(
                        "trial-later",
                        crate::i18n::t_resolved("Maybe later", cx),
                        false,
                        &colors,
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                )
                .child(
                    button(
                        "trial-upgrade",
                        crate::i18n::t_resolved("Upgrade to Pro", cx),
                        true,
                        &colors,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        crate::telemetry::track(
                            "upgrade_clicked",
                            &[
                                ("plan", json!("pro")),
                                ("period", json!("monthly")),
                                ("source", json!("trial_ended")),
                            ],
                        );
                        this.open_web("/app/checkout", vec![("source", "trial_ended".into())], cx)
                    })),
                ),
        };
        let size = window.viewport_size();
        gpui::deferred(
            gpui::anchored()
                .position(gpui::point(px(0.), px(0.)))
                .child(
                    div()
                        .id("trial-dialog-backdrop")
                        .w(size.width)
                        .h(size.height)
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(gpui::black().opacity(0.4))
                        .occlude()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !processing {
                                this.close(cx)
                            }
                        }))
                        .child(
                            div()
                                .id("trial-dialog")
                                .a11y_dialog_language(title.clone(), title_locale)
                                .aria_description(description.clone())
                                .when(processing, |dialog| {
                                    dialog
                                        .track_focus(&self.focus)
                                        .capture_key_down(cx.listener(
                                            |this, event: &KeyDownEvent, window, cx| {
                                                let stroke = &event.keystroke;
                                                if stroke.key != "tab"
                                                    || stroke.modifiers.control
                                                    || stroke.modifiers.alt
                                                    || stroke.modifiers.platform
                                                    || stroke.modifiers.function
                                                {
                                                    return;
                                                }
                                                let count = this.choices.len();
                                                let next = match (
                                                    this.choices.iter().position(|choice| {
                                                        choice.is_focused(window)
                                                    }),
                                                    stroke.modifiers.shift,
                                                ) {
                                                    (Some(index), false) => (index + 1) % count,
                                                    (Some(index), true) => {
                                                        (index + count - 1) % count
                                                    }
                                                    (None, false) => 0,
                                                    (None, true) => count - 1,
                                                };
                                                window.focus(&this.choices[next], cx);
                                                cx.stop_propagation();
                                            },
                                        ))
                                })
                                .w(px(if processing { 360. } else { 320. }))
                                .p_5()
                                .flex()
                                .flex_col()
                                .gap_4()
                                .rounded(radius::XL)
                                .border_1()
                                .border_color(colors.border.opacity(0.45))
                                .bg(colors.card)
                                .text_color(colors.foreground)
                                .shadow_xl()
                                .on_click(|_, _, cx| cx.stop_propagation())
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .gap_2()
                                        .text_center()
                                        .text_size(px(13.))
                                        .child(icon(started))
                                        .child(
                                            div()
                                                .line_height(px(20.))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .child(SharedString::from(title)),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .line_height(px(17.7))
                                                .child(SharedString::from(description)),
                                        ),
                                )
                                .child(footer)
                                .children(nudge),
                        ),
                ),
        )
        .with_priority(2)
        .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::product::account::{Claims, User, Workspace, WorkspaceTier};

    fn account(claims: Claims, tier: Option<WorkspaceTier>) -> Account {
        Account {
            user: Some(User {
                id: "user".into(),
                email: None,
                created_at: None,
            }),
            claims: Some(claims),
            workspaces: Some(
                tier.map(|tier| Workspace {
                    id: "ws".into(),
                    name: "Acme".into(),
                    tier,
                    seat_limit: None,
                    used_seats: 1,
                })
                .into_iter()
                .collect::<Vec<_>>()
                .into(),
            ),
            trial_eligible: false,
            devices: None,
        }
    }

    #[test]
    fn referral_nudge_needs_an_eligible_account_with_friends_left() {
        let summary = |enabled, eligible, remaining| Referrals {
            enabled,
            eligible,
            code: None,
            accepted: 3 - remaining,
            remaining,
            months_earned: 0,
            invites: Vec::new(),
            link: None,
        };
        assert!(can_refer(&summary(true, true, 1)));
        assert!(!can_refer(&summary(true, true, 0)));
        assert!(!can_refer(&summary(true, false, 3)));
        assert!(!can_refer(&summary(false, true, 3)));
    }

    #[test]
    fn trial_dialogs_show_once_in_shipping_order() {
        let now = 1_000_000;
        let trialing = |days: i64| Claims {
            subscription_status: Some("trialing".into()),
            trial_end: Some(now + days * 86_400 - 60),
            has_payment_method: Some(false),
            ..Claims::default()
        };
        let mut seen = BTreeSet::new();
        let (dialog, key) = next(&account(trialing(14), None), now, &seen).unwrap();
        assert_eq!(
            dialog,
            Dialog::Started {
                days: 14,
                has_payment_method: false
            }
        );
        seen.insert(key);
        assert_eq!(next(&account(trialing(14), None), now, &seen), None);
        let (dialog, key) = next(&account(trialing(5), None), now, &seen).unwrap();
        assert_eq!(dialog, Dialog::Reminder { days: 5 });
        seen.insert(key);
        assert_eq!(next(&account(trialing(5), None), now, &seen), None);
        assert!(matches!(
            next(&account(trialing(2), None), now, &seen),
            Some((Dialog::Reminder { days: 2 }, _))
        ));
        let ended = Claims {
            trial_end: Some(now - 60),
            ..Claims::default()
        };
        assert!(matches!(
            next(&account(ended.clone(), None), now, &seen),
            Some((Dialog::Ended, _))
        ));
        // Team seats are billed by the workspace, so no personal trial dialogs.
        assert_eq!(
            next(&account(ended, Some(WorkspaceTier::Team)), now, &seen),
            None
        );
    }

    #[test]
    fn trial_dialogs_shown_by_the_shipping_app_are_not_shown_again() {
        let now = 1_000_000;
        let trial_end = now + 5 * 86_400;
        let trialing = Claims {
            subscription_status: Some("trialing".into()),
            trial_end: Some(trial_end),
            has_payment_method: Some(false),
            ..Claims::default()
        };
        let mirror = Snapshot {
            id: "mirror".into(),
            entries: [
                ("anarlog:trial_started_seen:user".into(), "1".into()),
                (
                    format!(
                        "anarlog:trial_payment_reminder_seen:user:{}:7",
                        trial_end * 1000
                    ),
                    "1".into(),
                ),
                ("anarlog:trial_ended_seen:other".into(), "1".into()),
            ]
            .into(),
        };
        let seen = shipping_seen(&mirror).collect::<BTreeSet<_>>();

        assert_eq!(next(&account(trialing.clone(), None), now, &seen), None);
        let three_days_left = now + 2 * 86_400;
        assert!(matches!(
            next(&account(trialing, None), three_days_left, &seen),
            Some((Dialog::Reminder { days: 3 }, _))
        ));
    }

    /// Created before the runtime was ready, the dialogs read their seen state as busy and showed
    /// an already seen dialog again: in a channel run the runtime waits for the replaced app.
    #[gpui::test]
    fn a_seen_dialog_stays_seen_when_created_before_the_runtime_is_ready(
        cx: &mut gpui::TestAppContext,
    ) {
        use std::time::Duration;

        use desktop_runtime::{Profile, Startup};
        use futures::executor::block_on;

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let profile = || Profile {
            database: directory.path().join("app.db"),
        };
        let (previous, ready) = RuntimeHandle::start(profile()).unwrap();
        block_on(ready.receive()).unwrap();
        let seen = json!(["trial_started_seen:user"]).to_string();
        let saved = previous
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO app_settings (id, value_json) VALUES (?1, ?2)".into(),
                        vec![json!(SEEN_KEY), json!(seen)],
                    )
                    .await
                    .map(|_| ())
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))
            })
            .unwrap();
        block_on(saved.receive()).unwrap();
        // The previous process still holds the profile, so this runtime is starting.
        let startup = Startup {
            lock_wait: Duration::from_secs(30),
            ..Startup::default()
        };
        let (runtime, ready) = RuntimeHandle::start_with(profile(), startup).unwrap();
        let trialing = Claims {
            subscription_status: Some("trialing".into()),
            // Five days left: the 7-day reminder is due, the started dialog was seen.
            trial_end: Some(account::now() + 5 * 86_400),
            has_payment_method: Some(false),
            ..Claims::default()
        };
        cx.update(|cx| cx.set_global(account(trialing, None)));
        let dialogs = cx.new(|cx| TrialDialogs::new(runtime.clone(), None, cx));
        cx.run_until_parked();

        block_on(previous.shutdown()).unwrap();
        block_on(ready.receive()).unwrap();
        for _ in 0..2000 {
            cx.run_until_parked();
            if dialogs.read_with(cx, |dialogs, _| dialogs.open.is_some()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            dialogs.read_with(cx, |dialogs, _| dialogs.open.clone()),
            Some(Dialog::Reminder { days: 5 })
        );
        drop(dialogs);
        block_on(runtime.shutdown()).unwrap();
    }

    /// A processing choice that failed to save closed the dialog anyway, so the account stayed
    /// pending with no way to answer until the app restarted. The question now comes back.
    #[gpui::test]
    fn a_processing_choice_that_fails_to_save_is_asked_again(cx: &mut gpui::TestAppContext) {
        use desktop_runtime::Profile;
        use futures::executor::block_on;

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("app.db"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        cx.update(|cx| cx.set_global(account(Claims::default(), None)));
        let dialogs = cx.new(|cx| TrialDialogs::new(runtime.clone(), None, cx));
        let question = processing::Question {
            account: "user".into(),
            device: false,
        };
        cx.update(|cx| cx.set_global(processing::Ask(Some(question.clone()))));
        cx.run_until_parked();
        let asking = |cx: &mut gpui::TestAppContext| {
            matches!(
                dialogs.read_with(cx, |dialogs, _| dialogs.open.clone()),
                Some(Dialog::Processing { .. })
            )
        };
        assert!(asking(cx));

        block_on(runtime.shutdown()).unwrap();
        dialogs.update(cx, |dialogs, cx| {
            dialogs.choose(ProcessingRegion::OwnProvider, cx)
        });
        cx.run_until_parked();
        assert_eq!(
            cx.read(|cx| cx
                .try_global::<processing::Ask>()
                .and_then(|ask| ask.0.clone())),
            Some(question)
        );
        assert!(asking(cx));
    }
}
