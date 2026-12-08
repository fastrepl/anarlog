//! The onboarding chrome and each step's section, from `onboarding/index.tsx`, `shared.tsx`
//! and the step components.

use std::time::Duration;

use gpui::{
    Animation, AnimationExt, AnyElement, App, BoxShadow, ClickEvent, Context, Div, ElementId,
    FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    Stateful, StatefulInteractiveElement, Styled, Transformation, Window, div, img,
    linear_color_stop, linear_gradient, percentage, point, prelude::FluentBuilder, px, relative,
    rgb, rgba,
};

use super::OnboardingView;
use crate::i18n;
use crate::product::onboarding::OnDevice;
use crate::ui::a11y::Accessible;
use crate::{
    product::{
        controls::{dropdown, icon, menu_panel, switch},
        onboarding::{
            Access, PRO_TRIAL_DAYS, Permission, Section, Step, TrialPhase, login_completed_title,
            optional_completed_title, section,
        },
    },
    ui::theme::{Theme, radius, system_font, theme},
    workspace::{
        calendar,
        calendar_sidebar::{self, Provider},
    },
};

const GREEN_600: u32 = 0x00a63e;
const EMERALD_600: u32 = 0x009966;
const AMBER_800: u32 = 0x973c00;
const AMBER_900: u32 = 0x7b3306;
const RED_400: u32 = 0xff6467;
const RED_500: u32 = 0xfb2c36;
const RED_600: u32 = 0xe7000b;
/// Shipping's warm shadow tint, `rgba(87,83,78,…)`.
const SHADOW: u32 = 0x57534e;
/// `onboarding-video.mp4`'s frame size.
const FRAME: (f32, f32) = (832., 464.);

fn shadow(color: u32, alpha: f32, y: f32, blur: f32, spread: f32) -> BoxShadow {
    BoxShadow {
        color: Hsla::from(rgb(color)).opacity(alpha),
        offset: point(px(0.), px(y)),
        blur_radius: px(blur),
        spread_radius: px(spread),
        inset: false,
    }
}

fn text(size: f32, line: f32) -> Div {
    div().text_size(px(size)).line_height(px(line))
}

fn spinner(id: impl Into<ElementId>, size: f32, color: Hsla) -> impl IntoElement {
    icon("product/LoaderCircleIcon.svg", size, color).with_animation(
        id,
        Animation::new(Duration::from_secs(1)).repeat(),
        |icon, delta| icon.with_transformation(Transformation::rotate(percentage(delta))),
    )
}

/// `OnboardingButton` (`shared.tsx`) before its variant.
fn button(id: impl Into<ElementId>) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .flex()
        .items_center()
        .gap_2()
        .px_6()
        .py(px(10.))
        .rounded(radius::FULL)
        .text_size(px(14.))
        .line_height(px(20.))
        .font_weight(crate::ui::theme::MEDIUM)
        .cursor_pointer()
}

fn primary_button(id: impl Into<ElementId>, colors: &Theme) -> Stateful<Div> {
    button(id)
        .border_2()
        .border_color(colors.primary)
        .bg(colors.primary)
        .text_color(colors.primary_foreground)
        .shadow(vec![
            shadow(SHADOW, 0.22, 2., 6., 0.),
            shadow(SHADOW, 0.65, 10., 18., -10.),
        ])
        .hover(|style| style.bg(colors.primary.opacity(0.9)))
}

fn secondary_button(id: impl Into<ElementId>, colors: &Theme) -> Stateful<Div> {
    let muted = colors.muted_foreground;
    let foreground = colors.foreground;
    let card = colors.card;
    div()
        .id(id)
        .flex_none()
        .px_6()
        .py_2()
        .rounded(radius::FULL)
        .border_1()
        .border_color(colors.border.opacity(0.6))
        .bg(card.opacity(0.55))
        .text_color(muted)
        .text_size(px(14.))
        .line_height(px(20.))
        .font_weight(crate::ui::theme::MEDIUM)
        .shadow(vec![BoxShadow {
            color: rgba(0xffffff8c).into(),
            offset: point(px(0.), px(1.)),
            blur_radius: px(0.),
            spread_radius: px(0.),
            inset: true,
        }])
        .cursor_pointer()
        .hover(move |style| style.bg(card.opacity(0.75)).text_color(foreground))
}

/// `StepRow`.
fn step_row(
    id: &'static str,
    status: StepStatus,
    label: impl Into<SharedString>,
    colors: &Theme,
) -> Div {
    div()
        .flex()
        .items_center()
        .gap_2()
        .child(match status {
            StepStatus::Done => icon(
                "product/CheckmarkCircle02Icon.svg",
                16.,
                rgb(EMERALD_600).into(),
            )
            .into_any_element(),
            StepStatus::Active => spinner(id, 16., colors.muted_foreground).into_any_element(),
            StepStatus::Failed => {
                icon("product/CancelCircleIcon.svg", 16., rgb(RED_400).into()).into_any_element()
            }
        })
        .child(
            text(14., 20.)
                .text_color(if status == StepStatus::Failed {
                    rgb(RED_500).into()
                } else {
                    colors.muted_foreground
                })
                .child(label.into()),
        )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StepStatus {
    Done,
    Active,
    Failed,
}

/// `TrialOfferCard` (`account/offer-card.tsx`).
fn offer_card(
    days: u32,
    icon_path: Option<&'static str>,
    title: impl Into<SharedString>,
    subtitle: Option<SharedString>,
    colors: &Theme,
) -> Div {
    let amber = Hsla::from(rgb(AMBER_800));
    div()
        .w_full()
        .max_w(px(400.))
        .flex()
        .items_center()
        .gap_5()
        .py_4()
        .pr_6()
        .pl_5()
        .rounded(radius::XL)
        .border_1()
        .border_color(Hsla::from(rgb(AMBER_900)).opacity(0.1))
        // `bg-white/75` over the page, made opaque: GPUI paints box shadows under translucent
        // fills, where CSS clips them to the outside of the box.
        .bg(colors.background.blend(gpui::white().opacity(0.75)))
        .shadow(vec![
            BoxShadow {
                color: rgba(0xffffffcc).into(),
                offset: point(px(0.), px(1.)),
                blur_radius: px(0.),
                spread_radius: px(0.),
                inset: true,
            },
            shadow(0x78350f, 0.35, 12., 32., -16.),
        ])
        .child(
            div()
                .w(px(56.))
                .flex_none()
                .flex()
                .flex_col()
                .items_center()
                .child(
                    div()
                        .h(px(40.))
                        .w_full()
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(
                            text(36., 40.)
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(amber)
                                .child(days.to_string()),
                        ),
                )
                // `tracking-[0.22em]` with `pl-[0.22em]`: GPUI has no letter spacing.
                .child(
                    text(10., 15.)
                        .mt_1()
                        .pl(px(2.2))
                        .flex()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(amber.opacity(0.7))
                        .children("DAYS".chars().map(|letter| {
                            div()
                                .mr(px(2.2))
                                .child(SharedString::from(letter.to_string()))
                        })),
                ),
        )
        .child(
            div()
                .h(px(44.))
                .w(px(1.))
                .flex_none()
                .bg(Hsla::from(rgb(AMBER_900)).opacity(0.1)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .min_w_0()
                .child(
                    text(15., 22.5)
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.foreground)
                        .when_some(icon_path, |row, path| {
                            row.child(icon(path, 16., rgb(EMERALD_600).into()))
                        })
                        .child(title.into()),
                )
                .when_some(subtitle, |column, subtitle| {
                    column.child(
                        text(13., 19.5)
                            .truncate()
                            .text_color(colors.muted_foreground)
                            .child(subtitle),
                    )
                }),
        )
}

/// `OnboardingSection`'s heading props.
struct Heading {
    title: &'static str,
    completed: &'static str,
    description: Option<AnyElement>,
    skippable: bool,
}

impl OnboardingView {
    fn section(
        &self,
        step: Step,
        heading: Heading,
        colors: &Theme,
        cx: &mut Context<Self>,
        content: impl FnOnce(&Self, &Theme, &mut Context<Self>) -> AnyElement,
    ) -> Option<AnyElement> {
        let Heading {
            title,
            completed: completed_title,
            description,
            skippable,
        } = heading;
        let status = section(self.steps, step, self.current)?;
        if status == Section::Upcoming {
            return None;
        }
        let active = status == Section::Active;
        let heading_text = i18n::t_resolved(if active { title } else { completed_title }, cx);
        let skip = i18n::t_resolved("Skip", cx);
        let header = div()
            .id(title)
            .a11y_heading(heading_text.text, 2)
            .a11y_language(heading_text.locale)
            .flex()
            .items_center()
            .gap_2()
            .when(active, |row| row.mb_3().pt_4())
            .when(!active, |row| {
                row.child(icon(
                    "product/CheckIconBold.svg",
                    16.,
                    rgb(GREEN_600).into(),
                ))
            })
            .child(
                div()
                    .flex()
                    .min_w_0()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(if active {
                                text(20., 28.)
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(colors.foreground)
                                    .child(heading_text.text)
                            } else {
                                text(12., 16.)
                                    .text_color(colors.muted_foreground.opacity(0.7))
                                    .child(heading_text.text)
                            })
                            .when(active && skippable, |row| {
                                row.child(
                                    div()
                                        .id(SharedString::from(format!("onboarding-skip-{step:?}")))
                                        .a11y_button(skip.text)
                                        .a11y_language(skip.locale)
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .text_size(px(14.))
                                        .line_height(px(20.))
                                        .text_color(colors.muted_foreground)
                                        .cursor_pointer()
                                        .on_click(
                                            cx.listener(|this, _: &ClickEvent, _, cx| {
                                                this.skip(cx)
                                            }),
                                        )
                                        .child(skip.text)
                                        .child(icon(
                                            "product/ArrowRight01Icon.svg",
                                            12.,
                                            colors.muted_foreground,
                                        )),
                                )
                            }),
                    )
                    .when(active, |column| {
                        column.when_some(description, |column, description| {
                            column.child(
                                text(14., 20.)
                                    .text_color(colors.muted_foreground)
                                    .child(description),
                            )
                        })
                    }),
            );
        Some(
            div()
                .flex_none()
                .child(header)
                .when(active, |section| {
                    section.child(div().pt_3().child(content(self, colors, cx)))
                })
                .into_any_element(),
        )
    }

    fn permissions(&self, colors: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let block = |permission: Permission,
                     enabled: &'static str,
                     enable: &'static str,
                     path: &'static str,
                     cx: &mut Context<Self>| {
            let access = match permission {
                Permission::Microphone => self.state.microphone,
                Permission::SystemAudio => self.state.system_audio,
                _ => self.state.accessibility,
            };
            let authorized = access == Access::Authorized;
            let pending = self.state.pending == Some(permission);
            let label = i18n::t_resolved(if authorized { enabled } else { enable }, cx);
            let primary = colors.primary;
            div()
                .id(SharedString::from(format!(
                    "onboarding-permission-{}",
                    permission.id()
                )))
                .a11y_button(label.text)
                .a11y_disabled_language(pending, label.locale)
                .group("permission")
                .w_full()
                .min_w_0()
                .flex()
                .items_center()
                .gap_3()
                .px_4()
                .py(px(10.))
                .rounded(radius::FULL)
                .border_1()
                .map(|block| {
                    if authorized {
                        block.border_color(colors.border).bg(colors.card)
                    } else {
                        block
                            .border_color(primary)
                            .bg(primary)
                            .shadow(vec![shadow(SHADOW, 0.18, 4., 14., 0.)])
                            .cursor_pointer()
                            .hover(move |style| style.bg(primary.opacity(0.9)))
                    }
                })
                .when(pending, |block| block.opacity(0.5))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.act_on_permission(permission, cx)
                }))
                .child(
                    div()
                        .size(px(24.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(radius::FULL)
                        .when(!authorized, |icon| {
                            icon.bg(colors.primary_foreground.opacity(0.1))
                        })
                        .child(if authorized {
                            icon("product/CheckIcon.svg", 14., rgb(GREEN_600).into())
                        } else {
                            icon(path, 14., colors.primary_foreground)
                        }),
                )
                .child(
                    text(14., 20.)
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_weight(crate::ui::theme::MEDIUM)
                        .text_color(if authorized {
                            colors.foreground
                        } else {
                            colors.primary_foreground
                        })
                        .child(label.text),
                )
                .when(!authorized, |block| {
                    block.child(
                        icon(
                            "product/ArrowRight02Icon.svg",
                            16.,
                            colors.primary_foreground.opacity(0.7),
                        )
                        .group_hover("permission", |style| style.ml(px(2.)).mr(px(-2.))),
                    )
                })
        };
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(block(
                Permission::Microphone,
                "Anarlog can hear your voice",
                "Help Anarlog listen to you",
                "product/Mic01Icon.svg",
                cx,
            ))
            .child(block(
                Permission::SystemAudio,
                "Anarlog can hear others",
                "Help Anarlog listen to others",
                "product/VolumeHighIcon.svg",
                cx,
            ))
            .child(block(
                Permission::Accessibility,
                "Anarlog can read meeting details",
                "Help Anarlog read meeting activity",
                "product/Cursor01Icon.svg",
                cx,
            ))
            .into_any_element()
    }

    fn login(&self, colors: &Theme, cx: &mut Context<Self>) -> AnyElement {
        if !self.state.signed_in {
            let get_started = i18n::t_resolved("Get started", cx);
            let on_device = self
                .state
                .on_device
                .filter(|state| *state != OnDevice::Chosen);
            return div()
                .flex()
                .flex_col()
                .items_start()
                .gap_4()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            primary_button("onboarding-sign-in", colors)
                                .a11y_button(get_started.text)
                                .a11y_language(get_started.locale)
                                .py_2()
                                .when(self.state.signing_in, |button| {
                                    button.opacity(0.7).child(spinner(
                                        "onboarding-sign-in-spinner",
                                        14.,
                                        colors.primary_foreground,
                                    ))
                                })
                                .on_click(
                                    cx.listener(|this, _: &ClickEvent, _, cx| this.sign_in(cx)),
                                )
                                .child(get_started.text),
                        )
                        .when_some(on_device, |row, state| {
                            row.child(self.on_device_button(state, colors, cx))
                        }),
                )
                .when(on_device.is_some(), |column| {
                    column.child(
                        text(12., 16.)
                            .text_color(colors.muted_foreground)
                            .child(i18n::t(
                                "On-device AI uses Apple Speech and Apple Intelligence on this Mac, with no account.",
                                cx,
                            )),
                    )
                })
                .when(on_device == Some(OnDevice::Failed), |column| {
                    column.child(
                        text(12., 16.)
                            .text_color(rgb(RED_600))
                            .child(i18n::t("Couldn't set up on-device AI. Please try again.", cx)),
                    )
                })
                .when(self.state.switch_failed, |column| {
                    column.child(
                        text(12., 16.)
                            .text_color(rgb(RED_600))
                            .child(i18n::t("Couldn't switch accounts. Please try again.", cx)),
                    )
                })
                .into_any_element();
        }
        let Some(phase) = self.state.trial.as_ref() else {
            return div()
                .flex()
                .items_center()
                .gap_2()
                .child(icon(
                    "product/CheckmarkCircle02Icon.svg",
                    16.,
                    rgb(EMERALD_600).into(),
                ))
                .child(
                    text(14., 20.)
                        .text_color(rgb(EMERALD_600))
                        .child(i18n::t("Signed in", cx)),
                )
                .into_any_element();
        };
        if let TrialPhase::Choose { email } = phase {
            let switching = self.state.switching_account;
            let use_work = i18n::t_resolved("Use work email", cx);
            let keep_label = i18n::tf_resolved(
                "Keep {PRO_TRIAL_DAYS} days",
                &[("PRO_TRIAL_DAYS", &PRO_TRIAL_DAYS.to_string())],
                cx,
            );
            return div()
                .flex()
                .flex_col()
                .items_start()
                .gap_4()
                .child(offer_card(
                    PRO_TRIAL_DAYS,
                    None,
                    i18n::t("Personal email", cx),
                    email.clone().map(SharedString::from),
                    colors,
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            primary_button("onboarding-use-work-email", colors)
                                .a11y_button(use_work.text)
                                .a11y_disabled_language(switching, use_work.locale)
                                .py_2()
                                .when(switching, |button| {
                                    button.opacity(0.7).child(spinner(
                                        "onboarding-switch-work-spinner",
                                        14.,
                                        colors.primary_foreground,
                                    ))
                                })
                                .when(!switching, |button| {
                                    button.on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.switch_to_work_email(cx)
                                    }))
                                })
                                .child(use_work.text),
                        )
                        .child(
                            secondary_button("onboarding-keep-personal-trial", colors)
                                .a11y_button(keep_label.0.clone())
                                .a11y_disabled_language(switching, keep_label.1)
                                .when(switching, |button| button.opacity(0.7))
                                .when(!switching, |button| {
                                    button.on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.keep_personal_trial(cx)
                                    }))
                                })
                                .child(keep_label.0),
                        ),
                )
                .when(self.state.switch_failed, |column| {
                    column.child(
                        text(12., 16.)
                            .text_color(rgb(RED_600))
                            .child(i18n::t("Couldn't switch accounts. Please try again.", cx)),
                    )
                })
                .into_any_element();
        }
        if let TrialPhase::Started { days: Some(days) } = *phase {
            let ends = chrono::Local::now() + chrono::Duration::days(days.into());
            let ends_on = ends.format("%b %-d").to_string();
            return offer_card(
                days,
                Some("product/CheckmarkCircle02Icon.svg"),
                i18n::t("Pro trial started", cx),
                Some(i18n::tf("Until {endsOn}", &[("endsOn", &ends_on)], cx).into()),
                colors,
            )
            .into_any_element();
        }
        let (status, label) = match phase {
            TrialPhase::Checking => (StepStatus::Active, "Checking trial eligibility..."),
            TrialPhase::Starting => (StepStatus::Active, "Starting your trial..."),
            TrialPhase::AlreadyPaid => (StepStatus::Done, "You have an active plan"),
            TrialPhase::AlreadyTrialing => (StepStatus::Done, "You're on a Pro trial"),
            TrialPhase::Choose { .. } => unreachable!(),
            TrialPhase::Started { .. } => (StepStatus::Done, "Pro trial started"),
            TrialPhase::NotEligible => (StepStatus::Done, "Continuing without trial"),
            TrialPhase::Failed => (StepStatus::Failed, "Could not start trial"),
        };
        let started = matches!(phase, TrialPhase::Started { .. });
        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .when(!started, |rows| {
                rows.child(step_row(
                    "trial-signed-in",
                    StepStatus::Done,
                    i18n::t("Signed in", cx),
                    colors,
                ))
            })
            .child(step_row("trial-phase", status, i18n::t(label, cx), colors))
            .into_any_element()
    }

    fn on_device_button(
        &self,
        state: OnDevice,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let preparing = matches!(state, OnDevice::Preparing(_));
        let (label, locale) = match state {
            OnDevice::Preparing(Some(percent)) => i18n::tf_resolved(
                "Downloading Apple Speech {percent}%",
                &[("percent", &percent.to_string())],
                cx,
            ),
            OnDevice::Preparing(None) => {
                let label = i18n::t_resolved("Setting up on-device AI…", cx);
                (label.text.to_string(), label.locale)
            }
            _ => {
                let label = i18n::t_resolved("Use on-device AI", cx);
                (label.text.to_string(), label.locale)
            }
        };
        secondary_button("onboarding-use-on-device", colors)
            .a11y_button(label.clone())
            .a11y_disabled_language(preparing, locale)
            .flex()
            .items_center()
            .gap_2()
            .when(preparing, |button| {
                button.opacity(0.7).child(spinner(
                    "onboarding-on-device-spinner",
                    14.,
                    colors.foreground,
                ))
            })
            .when(!preparing, |button| {
                button.on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.use_on_device(cx)))
            })
            .child(label)
    }

    fn calendar(&self, colors: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let signed_in = self.state.signed_in;
        let outline = |id: &'static str| {
            let accent = colors.accent;
            button(id)
                .w_full()
                .h_full()
                .justify_center()
                .gap_3()
                .border_1()
                .border_color(colors.border)
                .bg(colors.card)
                .text_color(colors.foreground)
                .shadow(vec![
                    shadow(SHADOW, 0.08, 2., 6., 0.),
                    shadow(SHADOW, 0.22, 10., 18., -10.),
                ])
                .hover(move |style| style.bg(accent))
        };
        let provider = |id: &'static str,
                        name: &'static str,
                        connect: &'static str,
                        connected: bool,
                        logo: AnyElement,
                        cx: &mut Context<Self>| {
            let primary = colors.primary;
            let primary_foreground = colors.primary_foreground;
            let opening = self.state.calendar_opening == Some(id);
            let connect_label = i18n::t_resolved(connect, cx);
            let add_another = i18n::t("Add another account", cx);
            let sign_in_to_connect = i18n::t("Sign in to connect", cx);
            let control = if signed_in {
                outline(if id == "google" {
                    "onboarding-calendar-google"
                } else {
                    "onboarding-calendar-outlook"
                })
                .when(opening, |button| button.opacity(0.6))
                .child(if opening {
                    spinner(
                        SharedString::from(format!("calendar-{id}-spinner")),
                        16.,
                        colors.foreground,
                    )
                    .into_any_element()
                } else {
                    logo
                })
                .child(if connected {
                    add_another
                } else {
                    connect_label.text
                })
            } else {
                // Signed out, hovering swaps the provider for "Sign in to connect".
                let group = SharedString::from(format!("calendar-{id}"));
                button(SharedString::from(format!("onboarding-calendar-{id}")))
                    .group(group.clone())
                    .w_full()
                    .h_full()
                    .justify_center()
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.muted)
                    .text_color(colors.foreground)
                    .shadow(vec![
                        shadow(SHADOW, 0.01, 2., 6., 0.),
                        shadow(SHADOW, 0.1, 10., 18., -10.),
                    ])
                    .hover(move |style| {
                        style
                            .border_color(primary)
                            .bg(primary)
                            .text_color(primary_foreground)
                    })
                    .child(
                        div()
                            .relative()
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(div().invisible().child(sign_in_to_connect))
                            .child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .gap_3()
                                    .group_hover(group.clone(), |style| style.invisible())
                                    .child(logo)
                                    .child(
                                        div()
                                            .font_weight(FontWeight::NORMAL)
                                            .text_color(colors.foreground)
                                            .child(name),
                                    ),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .invisible()
                                    .group_hover(group, |style| style.visible())
                                    .child(sign_in_to_connect),
                            ),
                    )
            };
            let (a11y_label, a11y_locale) = if connected {
                (SharedString::from(name), i18n::SOURCE_LOCALE)
            } else {
                (SharedString::from(connect_label.text), connect_label.locale)
            };
            div().flex().flex_1().min_w(px(224.)).child(
                control
                    .a11y_button(a11y_label)
                    .a11y_language(a11y_locale)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.connect_provider(id, cx)
                    })),
            )
        };
        let apple_authorized = self.state.calendar == Access::Authorized;
        let apple_pending = self.state.pending == Some(Permission::Calendar);
        let apple_a11y = i18n::t_resolved(
            if apple_authorized {
                "Apple Calendar connected"
            } else {
                "Connect Apple Calendar"
            },
            cx,
        );
        let continue_label = i18n::t_resolved("Continue", cx);
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_stretch()
                    .gap_3()
                    .when(cfg!(target_os = "macos"), |row| {
                        row.child(
                            div().flex().flex_1().min_w(px(224.)).child(
                                outline("onboarding-calendar-apple")
                                    .a11y_button(apple_a11y.text)
                                    .a11y_disabled_language(apple_pending, apple_a11y.locale)
                                    .when(apple_pending, |button| button.opacity(0.6))
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.connect_apple(cx)
                                    }))
                                    .child(img("workspace/AppleCalendar.png").size(px(24.)))
                                    .child(i18n::t("Connect calendar", cx)),
                            ),
                        )
                    })
                    .child(provider(
                        "google",
                        "Google",
                        "Connect Google Calendar",
                        self.state.google_connected,
                        img("workspace/GoogleCalendar.svg")
                            .w(px(15.))
                            .h(px(16.))
                            .into_any_element(),
                        cx,
                    ))
                    .child(provider(
                        "outlook",
                        "Outlook",
                        "Connect Outlook",
                        self.state.outlook_connected,
                        img("workspace/OutlookIcon.svg")
                            .w(px(16.))
                            .h(px(15.))
                            .into_any_element(),
                        cx,
                    )),
            )
            .when(!self.state.calendars.is_empty(), |column| {
                column.child(self.calendar_selection(colors, cx))
            })
            .when(self.state.enabled_calendars > 0, |column| {
                // `w-fit`: the button keeps its own width in the column.
                column.child(
                    div().flex().child(
                        primary_button("onboarding-calendar-continue", colors)
                            .a11y_button(continue_label.text)
                            .a11y_language(continue_label.locale)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.advance(cx)))
                            .child(continue_label.text),
                    ),
                )
            })
            .when(self.state.troubleshooting && !apple_authorized, |column| {
                column.child(self.troubleshooting(colors, cx))
            })
            .into_any_element()
    }

    /// Shipping's `CalendarSelection` under the providers: discovered calendars start disabled,
    /// so each account's calendars are listed to turn on.
    fn calendar_selection(&self, colors: &Theme, cx: &mut Context<Self>) -> Div {
        let untitled = i18n::t_resolved("Untitled", cx);
        let mut list = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .rounded(radius::LG)
            .border_1()
            .border_color(colors.border);
        for provider in Provider::visible() {
            for group in calendar_sidebar::groups(*provider, &self.state.calendars) {
                list = list.child(
                    text(13., 18.)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.muted_foreground)
                        .child(group.source.to_string()),
                );
                for row in group.calendars {
                    let (name, name_locale) = if row.name.is_empty() {
                        (SharedString::from(untitled.text), untitled.locale)
                    } else {
                        (
                            SharedString::from(row.name.to_string()),
                            i18n::SOURCE_LOCALE,
                        )
                    };
                    let color =
                        calendar::parse_color(&row.color).unwrap_or_else(|| rgb(0x888888).into());
                    let id = row.id.clone();
                    list = list.child(
                        div()
                            .id(SharedString::from(format!(
                                "onboarding-calendar:{}",
                                row.id
                            )))
                            .a11y_checkbox(name.clone(), row.enabled)
                            .a11y_language(name_locale)
                            .flex()
                            .items_center()
                            .gap_2()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.toggle_calendar(id.clone(), cx)
                            }))
                            .child(
                                div()
                                    .size(px(16.))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(radius::SM)
                                    .border_1()
                                    .border_color(color)
                                    .when(row.enabled, |check| {
                                        check.bg(color).child(
                                            gpui::svg()
                                                .path("workspace/CheckIcon.svg")
                                                .size(px(12.))
                                                .text_color(colors.primary_foreground),
                                        )
                                    }),
                            )
                            .child(
                                text(14., 20.)
                                    .min_w_0()
                                    .truncate()
                                    .text_color(colors.foreground)
                                    .child(name),
                            ),
                    );
                }
            }
        }
        list
    }

    /// `TroubleShootingLink`; the native permission service has no reset.
    fn troubleshooting(&self, colors: &Theme, cx: &mut Context<Self>) -> Div {
        let foreground = colors.foreground;
        let link = |id: &'static str, label: &'static str, cx: &App| {
            let resolved = i18n::t_resolved(label, cx);
            div()
                .id(id)
                .a11y_button(resolved.text)
                .a11y_language(resolved.locale)
                .underline()
                .cursor_pointer()
                .hover(move |style| style.text_color(foreground))
                .child(resolved.text)
        };
        let row = text(14., 20.).text_color(colors.muted_foreground);
        if !self.troubleshooting_actions {
            return row.child(
                link("onboarding-calendar-trouble", "Having trouble?", cx).on_click(cx.listener(
                    |this, _: &ClickEvent, _, cx| {
                        this.troubleshooting_actions = true;
                        cx.notify();
                    },
                )),
            );
        }
        row.flex()
            .flex_wrap()
            .gap_1()
            .child(i18n::t("You can", cx))
            .child(
                link("onboarding-calendar-request", "Request", cx).on_click(cx.listener(
                    |this, _: &ClickEvent, _, cx| {
                        if this.live && this.state.pending.is_none() {
                            this.request_calendar(cx)
                        }
                    },
                )),
            )
            .child(i18n::t("or", cx))
            .child(link("onboarding-calendar-open", "Open", cx).on_click(
                cx.listener(|this, _: &ClickEvent, _, cx| this.open_calendar_settings(cx)),
            ))
            .child(i18n::t("permission panel.", cx))
            .child(
                link("onboarding-calendar-back", "Back", cx).on_click(cx.listener(
                    |this, _: &ClickEvent, _, cx| {
                        this.troubleshooting_actions = false;
                        cx.notify();
                    },
                )),
            )
    }

    /// The compact `MeetingImportScreen`. Without installed-app detection only the
    /// always-available Google Meet import is listed, as shipping does when nothing is found.
    fn imports(&self, colors: &Theme, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let signed_in = self.state.signed_in;
        let muted = colors.muted_foreground;
        let (group_bg, text_color) = if signed_in {
            (colors.primary, colors.primary_foreground)
        } else {
            (colors.muted, colors.foreground)
        };
        let primary = colors.primary;
        let primary_foreground = colors.primary_foreground;
        let connect_a11y = i18n::t_resolved(
            if signed_in {
                "Connect a meeting app"
            } else {
                "Sign in to connect"
            },
            cx,
        );
        let more_import_options = i18n::t_resolved("More import options", cx);
        let use_files = i18n::t_resolved("Use files", cx);
        let continue_label = i18n::t_resolved("Continue", cx);
        let skip_for_now = i18n::t_resolved("Skip for now", cx);
        let connect = div()
            .w(px(160.))
            .h(px(28.))
            .flex_none()
            .flex()
            .rounded(radius::FULL)
            .overflow_hidden()
            .bg(group_bg)
            .when(!signed_in, |group| {
                group.border_1().border_color(colors.input)
            })
            .child(
                div()
                    .id("onboarding-import-connect")
                    .a11y_button(connect_a11y.text)
                    .a11y_language(connect_a11y.locale)
                    .group("import-connect")
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .pl_3()
                    .pr_2()
                    .rounded_l(radius::FULL)
                    .text_size(px(12.))
                    .font_weight(crate::ui::theme::MEDIUM)
                    .text_color(text_color)
                    .cursor_pointer()
                    .map(|button| {
                        if signed_in {
                            button.hover(move |style| style.bg(primary_foreground.opacity(0.1)))
                        } else {
                            button.hover(move |style| {
                                style.bg(primary).text_color(primary_foreground)
                            })
                        }
                    })
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.connect_import(cx)))
                    .map(|button| {
                        if signed_in || self.state.signing_in {
                            return button
                                .child(if self.state.signing_in {
                                    spinner("import-sign-in", 14., text_color).into_any_element()
                                } else {
                                    icon("product/ElectricPlugsIcon.svg", 14., text_color)
                                        .into_any_element()
                                })
                                .child(if self.state.signing_in {
                                    i18n::t("Opening…", cx)
                                } else {
                                    i18n::t("Connect", cx)
                                });
                        }
                        button
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .group_hover("import-connect", |style| style.invisible())
                                    .child(icon(
                                        "product/ElectricPlugsIcon.svg",
                                        14.,
                                        colors.foreground,
                                    ))
                                    .child(i18n::t("Connect", cx)),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .inset_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .invisible()
                                    .group_hover("import-connect", |style| style.visible())
                                    .child(i18n::t("Sign in to connect", cx)),
                            )
                    }),
            )
            .child(
                div()
                    .id("onboarding-import-files")
                    .a11y_button(more_import_options.text)
                    .a11y_language(more_import_options.locale)
                    .w(px(26.))
                    .h_full()
                    .pr(px(2.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_r(radius::FULL)
                    .relative()
                    .cursor_pointer()
                    .child(
                        div()
                            .absolute()
                            .left_0()
                            .top(px(6.))
                            .bottom(px(6.))
                            .w(px(1.))
                            .bg(if signed_in {
                                colors.primary_foreground.opacity(0.2)
                            } else {
                                colors.border
                            }),
                    )
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.import_menu = !this.import_menu;
                        cx.notify();
                    }))
                    .child(icon("product/ArrowDown01Icon.svg", 14., text_color)),
            );
        let menu = self.import_menu.then(|| {
            menu_panel(colors).w(px(160.)).child(
                div()
                    .id("onboarding-import-use-files")
                    .a11y_button(use_files.text)
                    .a11y_language(use_files.locale)
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py(px(6.))
                    .rounded(radius::FULL)
                    .text_size(px(14.))
                    .line_height(px(20.))
                    .cursor_pointer()
                    .hover(|style| style.bg(colors.accent))
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.import_files(cx)))
                    .child(icon("product/Download01Icon.svg", 16., colors.foreground))
                    .child(use_files.text),
            )
        });
        let menu = dropdown(
            "onboarding-import-menu",
            menu,
            true,
            |this: &mut Self| this.import_menu = false,
            window,
            cx,
        );
        div()
            .max_w(px(768.))
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .rounded(radius::LG)
                    .overflow_hidden()
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.card)
                    .child(
                        div()
                            .min_h(px(64.))
                            .flex()
                            .items_center()
                            .gap_3()
                            .px_4()
                            .py_3()
                            .child(
                                div()
                                    .id("onboarding-import-google-meet")
                                    .a11y_button("Google Meet")
                                    .a11y_language(i18n::SOURCE_LOCALE)
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.imports_open = !this.imports_open;
                                        cx.notify();
                                    }))
                                    .child(
                                        div()
                                            .size(px(32.))
                                            .flex_none()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .child(img("product/GoogleMeet.png").size(px(32.))),
                                    )
                                    .child(
                                        text(14., 20.)
                                            .truncate()
                                            .font_weight(crate::ui::theme::MEDIUM)
                                            .child("Google Meet"),
                                    )
                                    .child(icon("product/ArrowDown01Icon.svg", 14., muted).when(
                                        self.imports_open,
                                        |icon| {
                                            icon.with_transformation(Transformation::rotate(
                                                percentage(0.5),
                                            ))
                                        },
                                    )),
                            )
                            .child(div().relative().child(connect).child(menu)),
                    )
                    .when(self.imports_open, |card| {
                        card.child(
                            text(12., 16.)
                                .px_4()
                                .pb_4()
                                .pl(px(60.))
                                .mt_1()
                                .text_color(muted)
                                .child(
                                    self.state
                                        .imported
                                        .clone()
                                        .unwrap_or_else(|| i18n::t_shared("No imports yet.", cx)),
                                ),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .when(self.state.imported.is_some(), |row| {
                        row.child(
                            primary_button("onboarding-imports-continue", colors)
                                .a11y_button(continue_label.text)
                                .a11y_language(continue_label.locale)
                                .on_click(
                                    cx.listener(|this, _: &ClickEvent, _, cx| this.advance(cx)),
                                )
                                .child(continue_label.text),
                        )
                    })
                    .child(
                        secondary_button("onboarding-imports-skip", colors)
                            .a11y_button(skip_for_now.text)
                            .a11y_language(skip_for_now.locale)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.skip(cx)))
                            .child(skip_for_now.text),
                    ),
            )
            .into_any_element()
    }

    fn final_description(&self, colors: &Theme, cx: &App) -> AnyElement {
        let social = |id: &'static str, path: &'static str, size: f32, url: &'static str| {
            div()
                .id(id)
                .a11y_link(match id {
                    "onboarding-discord" => "Discord",
                    "onboarding-github" => "GitHub",
                    _ => "X",
                })
                .a11y_language(i18n::SOURCE_LOCALE)
                .size(px(20.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .on_click(move |_, _, cx: &mut App| cx.open_url(url))
                .child(icon(path, size, colors.muted_foreground))
        };
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x_3()
            .gap_y_2()
            .child(i18n::t("Join our community and stay updated:", cx))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(social(
                        "onboarding-discord",
                        "product/DiscordLogo.svg",
                        18.,
                        "https://anarlog.so/discord",
                    ))
                    .child(social(
                        "onboarding-github",
                        "product/GithubLogo.svg",
                        18.,
                        "https://github.com/fastrepl/anarlog",
                    ))
                    .child(social(
                        "onboarding-x",
                        "product/XLogo.svg",
                        14.,
                        "https://x.com/anarlogapp",
                    )),
            )
            .into_any_element()
    }

    fn finish_section(&self, colors: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let open_anarlog = i18n::t_resolved("Open Anarlog", cx);
        div()
            .flex()
            .flex_col()
            .items_start()
            .gap_2()
            .child(
                primary_button("onboarding-finish", colors)
                    .a11y_button(open_anarlog.text)
                    .a11y_language(open_anarlog.locale)
                    .py_2()
                    .when(self.state.finishing, |button| {
                        button.opacity(0.7).child(spinner(
                            "onboarding-finish-spinner",
                            16.,
                            colors.primary_foreground,
                        ))
                    })
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.finish(cx)))
                    .child(open_anarlog.text),
            )
            .when(self.state.finish_failed, |column| {
                column.child(
                    text(14., 20.)
                        .text_color(rgb(RED_500))
                        .child(i18n::t("Couldn't open Anarlog. Please try again.", cx)),
                )
            })
            .into_any_element()
    }

    /// Settings → Privacy's "Share usage data", so the opt-out shows from the first step.
    fn usage_sharing(&self, colors: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let label = i18n::t_resolved("Share usage data", cx);
        let detail = i18n::t(
            "Covers usage events and sanitized error reports. You can change this later in Settings → Privacy.",
            cx,
        );
        let enabled = !self.state.usage_sharing_locked
            && !self.usage_saving
            && (self.usage.is_some() || !self.live);
        div()
            .id("onboarding-usage-sharing")
            .a11y_group(gpui::Role::Group, label.text)
            .aria_description(detail)
            .a11y_language(label.locale)
            .relative()
            .flex_none()
            .flex()
            .items_center()
            .gap_3()
            .px_12()
            .py_4()
            .child(
                switch(
                    "onboarding-share-usage-data",
                    !self.state.usage_sharing_off,
                    enabled,
                    colors,
                    cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_usage_sharing(cx)),
                )
                .aria_label(label.text)
                .a11y_disabled_language(!enabled, label.locale),
            )
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(
                        text(13., 18.)
                            .font_weight(crate::ui::theme::MEDIUM)
                            .text_color(colors.foreground)
                            .child(label.text),
                    )
                    .child(
                        text(12., 16.)
                            .text_color(colors.muted_foreground)
                            .child(detail),
                    ),
            )
            .into_any_element()
    }

    /// The video layer and its fades. The frame covers the window from the bottom like
    /// `object-cover object-bottom`; its blur is baked into the image.
    fn backdrop(&self, window: &Window, colors: &Theme) -> Div {
        let size = window.viewport_size();
        let (width, height) = (f32::from(size.width), f32::from(size.height));
        let scale = (width / FRAME.0).max(height / FRAME.1);
        let (frame_width, frame_height) = (FRAME.0 * scale, FRAME.1 * scale);
        let background = colors.background;
        let fade = |angle: f32, from: f32, to: f32| {
            linear_gradient(
                angle,
                linear_color_stop(background.opacity(from), 0.),
                linear_color_stop(background.opacity(to), 1.),
            )
        };
        div()
            .absolute()
            .inset_0()
            .overflow_hidden()
            .child(
                img("product/OnboardingBackground.png")
                    .absolute()
                    .left(px((width - frame_width) / 2.))
                    .top(px(height - frame_height))
                    .w(px(frame_width))
                    .h(px(frame_height))
                    .opacity(0.28),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .flex_col()
                    .child(div().h(relative(0.5)).bg(fade(0., 0.18, 0.)))
                    .child(div().flex_1().bg(fade(0., 0.08, 0.18))),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(relative(0.84))
                    .flex()
                    .flex_col()
                    .child(div().h(relative(0.42)).bg(fade(180., 1., 0.97)))
                    .child(div().flex_1().bg(fade(180., 0.97, 0.))),
            )
    }
}

impl Render for OnboardingView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let muted = colors.muted_foreground;
        let macos = cfg!(target_os = "macos");
        let description = self.final_description(&colors, cx);
        let permissions_description = i18n::t(
            if macos {
                "Anarlog needs microphone and system audio to transcribe your meetings, plus Accessibility to read meeting controls, visible chat."
            } else {
                "Anarlog needs access to your microphone and system audio to record and transcribe your meetings"
            },
            cx,
        );
        let login_description = i18n::t(
            "New accounts start with a free Pro trial for transcripts and summaries.",
            cx,
        );
        let calendar_description = i18n::t(
            "Anarlog will sync your calendar to get meeting reminders",
            cx,
        );
        let imports_description = i18n::t(
            "Import notes and transcripts from the meeting apps you already use.",
            cx,
        );
        let mute_label = i18n::t_resolved(if self.state.muted { "Unmute" } else { "Mute" }, cx);
        let sections = [
            self.section(
                Step::Permissions,
                Heading {
                    title: "Start with permissions",
                    completed: "Permissions granted",
                    description: Some(permissions_description.into_any_element()),
                    skippable: false,
                },
                &colors,
                cx,
                |this, colors, cx| this.permissions(colors, cx),
            ),
            self.section(
                Step::Login,
                Heading {
                    title: "Create account",
                    completed: if !self.state.signed_in
                        && self.state.on_device == Some(OnDevice::Chosen)
                    {
                        "Using on-device AI"
                    } else {
                        login_completed_title(self.state.signed_in, self.state.skipped_login)
                    },
                    description: (!self.state.signed_in)
                        .then(|| login_description.into_any_element()),
                    skippable: true,
                },
                &colors,
                cx,
                |this, colors, cx| this.login(colors, cx),
            ),
            self.section(
                Step::Calendar,
                Heading {
                    title: "Connect calendar",
                    completed: optional_completed_title(
                        self.state.enabled_calendars > 0,
                        "Calendar connected",
                    ),
                    description: Some(calendar_description.into_any_element()),
                    skippable: true,
                },
                &colors,
                cx,
                |this, colors, cx| this.calendar(colors, cx),
            ),
            self.section(
                Step::Imports,
                Heading {
                    title: "Bring your meeting history",
                    completed: optional_completed_title(
                        self.state.imported.is_some(),
                        "Meeting history imported",
                    ),
                    description: Some(imports_description.into_any_element()),
                    skippable: true,
                },
                &colors,
                cx,
                |this, colors, cx| this.imports(colors, window, cx),
            ),
            self.section(
                Step::Final,
                Heading {
                    title: "Ready to go",
                    completed: "Ready to go",
                    description: Some(description),
                    skippable: false,
                },
                &colors,
                cx,
                |this, colors, cx| this.finish_section(colors, cx),
            ),
        ];
        let backdrop = self.backdrop(window, &colors);
        div()
            .id("onboarding")
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(colors.card)
            .text_color(colors.foreground)
            .font_family(system_font(cx))
            .child(backdrop)
            .child(
                div()
                    .relative()
                    .h(px(48.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_end()
                    .pr_3()
                    .pl_12()
                    .child(
                        div()
                            .id("onboarding-mute")
                            .a11y_button(mute_label.text)
                            .a11y_language(mute_label.locale)
                            .p(px(6.))
                            .rounded(radius::FULL)
                            .cursor_pointer()
                            .hover(|style| style.bg(colors.accent))
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.set_muted(cx)))
                            .child(icon(
                                if self.state.muted {
                                    "product/VolumeXIcon.svg"
                                } else {
                                    "product/VolumeHighIcon.svg"
                                },
                                16.,
                                muted,
                            )),
                    ),
            )
            .child(
                div()
                    .relative()
                    .flex_none()
                    .flex()
                    .items_center()
                    .px_12()
                    .pt_4()
                    .pb_8()
                    .child(
                        text(30., 36.)
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(colors.foreground)
                            .child(i18n::t("Welcome to Anarlog", cx)),
                    ),
            )
            .child(
                div()
                    .id("onboarding-sections")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .flex()
                    .flex_col()
                    .gap_4()
                    .px_12()
                    .pb_16()
                    .children(sections.into_iter().flatten()),
            )
            .child(self.usage_sharing(&colors, cx))
    }
}
