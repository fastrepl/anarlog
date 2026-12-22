use gpui::{
    AnyElement, Context, Entity, SharedString, Subscription, Window, div, prelude::*, px, svg,
};

use super::{
    Contacts, Page, Selection, avatar,
    data::Organization,
    ops::{Kind, Write},
    text_sm, text_xs,
};
use crate::ui::a11y::Accessible;
use crate::ui::{
    input::{InputEvent, TextInput},
    theme::{radius, theme},
};

pub(super) struct OrganizationPage {
    pub id: SharedString,
    name: Entity<TextInput>,
    _subscriptions: [Subscription; 2],
}

impl OrganizationPage {
    pub fn new(organization: &Organization, cx: &mut Context<Contacts>) -> Self {
        let name = cx.new(|cx| {
            let label = crate::i18n::t("Organization name", cx);
            let mut input = TextInput::new(label, cx).inline().label(label);
            input.set_text(organization.name.to_string(), cx);
            input
        });
        let id = organization.id.to_string();
        let subscription = cx.subscribe(&name, move |this, input, event, cx| {
            if matches!(event, InputEvent::Changed) {
                let name = input.read(cx).buffer.text.clone();
                this.write(
                    Write::RenameOrganization {
                        id: id.clone(),
                        name,
                    },
                    cx,
                );
            }
        });
        let name_for_locale = name.clone();
        let locale_subscription = cx.observe_global::<crate::i18n::LocaleState>(move |_, cx| {
            let label = crate::i18n::t("Organization name", cx);
            name_for_locale.update(cx, |input, cx| {
                input.set_placeholder(label);
                cx.notify();
            });
            cx.notify();
        });
        Self {
            id: organization.id.clone(),
            name,
            _subscriptions: [subscription, locale_subscription],
        }
    }
}

impl Contacts {
    pub(super) fn organization(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let Page::Organization(page) = &self.page else {
            return div().into_any_element();
        };
        let organization = self
            .data
            .organization(&page.id)
            .cloned()
            .unwrap_or_default();
        let name_input = page.name.clone();
        let members = self
            .data
            .members(&organization.id)
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        let compact = avatar::organization(
            organization.avatar.as_ref(),
            &organization.name,
            24.,
            colors.muted,
            colors,
        );
        let large = avatar::organization(
            organization.avatar.as_ref(),
            &organization.name,
            64.,
            colors.accent,
            colors,
        );
        let title = if organization.name.is_empty() {
            crate::i18n::t_shared("Unnamed", cx)
        } else {
            organization.name.clone()
        };
        let header = self.header(
            title,
            None,
            compact,
            organization.team_workspace,
            organization.pinned,
            organization.avatar.is_some(),
            None,
            colors,
            cx,
        );
        let count = members.len();
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .id("contact-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .on_scroll(cx.listener(|_, _, _, cx| cx.notify()))
                    .child(
                        div()
                            .py_6()
                            .flex()
                            .items_center()
                            .justify_center()
                            .border_b_1()
                            .border_color(colors.border)
                            .child(self.avatar_upload(
                                Kind::Organization,
                                organization.id.clone(),
                                large,
                                cx,
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .border_b_1()
                            .border_color(colors.border)
                            .px_4()
                            .py_3()
                            .child(
                                text_sm(div())
                                    .w(px(112.))
                                    .flex_shrink_0()
                                    .text_color(colors.muted_foreground)
                                    .child(crate::i18n::t("Name", cx)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .h(px(28.))
                                    .flex()
                                    .items_center()
                                    .child(name_input),
                            ),
                    )
                    .child(
                        div()
                            .p_6()
                            .child(
                                text_sm(div())
                                    .mb_4()
                                    .flex()
                                    .font(crate::ui::theme::heading_font())
                                    .text_color(colors.muted_foreground)
                                    .child(crate::i18n::t("People", cx))
                                    .child(
                                        div()
                                            .font_weight(gpui::FontWeight::NORMAL)
                                            .whitespace_nowrap()
                                            .child(format!(
                                                "\u{a0}· {}",
                                                crate::i18n::tf(
                                                    if count == 1 {
                                                        "{count} member"
                                                    } else {
                                                        "{count} members"
                                                    },
                                                    &[("count", count.to_string().as_str())],
                                                    cx,
                                                )
                                            )),
                                    ),
                            )
                            .map(|view| {
                                if members.is_empty() {
                                    view.child(
                                        text_sm(div())
                                            .text_color(colors.muted_foreground)
                                            .child(crate::i18n::t(
                                                "No people in this organization",
                                                cx,
                                            )),
                                    )
                                } else {
                                    view.child(div().grid().grid_cols(3).gap_4().children(
                                        members.iter().map(|human| {
                                            let id = human.id.clone();
                                            let email = human.email.clone();
                                            let linkedin = human.linkedin.clone();
                                            let email_label = crate::i18n::tf(
                                                "Email {name}",
                                                &[("name", human.name.as_ref())],
                                                cx,
                                            );
                                            let linkedin_label = crate::i18n::tf(
                                                "LinkedIn: {name}",
                                                &[("name", human.name.as_ref())],
                                                cx,
                                            );
                                            div()
                                                .id(SharedString::from(format!("member-{}", human.id)))
                                                .a11y_button(if human.job_title.is_empty() {
                                                    human.name.to_string()
                                                } else {
                                                    format!("{}, {}", human.name, human.job_title)
                                                })
                                                .min_w_0()
                                                .p_4()
                                                .rounded(radius::LG)
                                                .border_1()
                                                .border_color(colors.border)
                                                .bg(colors.card)
                                                .cursor_pointer()
                                                .hover(|style| style.shadow_xs())
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.select(Some(Selection::Person(id.clone())), cx)
                                                }))
                                                .child(
                                                    div()
                                                        .flex()
                                                        .flex_col()
                                                        .items_center()
                                                        .gap_3()
                                                        .child(avatar::person(
                                                            human.avatar.as_ref(),
                                                            &human.avatar_name(),
                                                            48.,
                                                        ))
                                                        .child(
                                                            div()
                                                                .w_full()
                                                                .flex()
                                                                .flex_col()
                                                                .items_center()
                                                                .child(
                                                                    text_sm(div())
                                                                        .max_w_full()
                                                                        .truncate()
                                                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                                                        .child(
                                                                            human.localized_display_name(
                                                                                cx,
                                                                            ),
                                                                        ),
                                                                )
                                                                .when(!human.job_title.is_empty(), |view| {
                                                                    view.child(
                                                                        text_xs(div())
                                                                            .mt_1()
                                                                            .max_w_full()
                                                                            .truncate()
                                                                            .text_color(colors.muted_foreground)
                                                                            .child(human.job_title.clone()),
                                                                    )
                                                                }),
                                                        )
                                                        .child(
                                                            div()
                                                                .mt_1()
                                                                .flex()
                                                                .gap_2()
                                                                .when(!email.is_empty(), |view| {
                                                                    view.child(
                                                                        div()
                                                                            .id(SharedString::from(format!("email-{}", human.id)))
                                                                            .a11y_link(email_label)
                                                                            .size(px(28.))
                                                                            .rounded(radius::FULL)
                                                                            .flex()
                                                                            .items_center()
                                                                            .justify_center()
                                                                            .cursor_pointer()
                                                                            .hover(move |style| style.bg(colors.accent))
                                                                            .child(
                                                                                svg()
                                                                                    .path("chat/Mail01Icon.svg")
                                                                                    .size(px(16.))
                                                                                    .text_color(colors.foreground),
                                                                            )
                                                                        .on_click(move |_, _, cx| {
                                                                            cx.stop_propagation();
                                                                            cx.open_url(&format!("mailto:{email}"));
                                                                        }),
                                                                    )
                                                                })
                                                                .when(!linkedin.is_empty(), |view| {
                                                                    view.child(
                                                                        div()
                                                                            .id(SharedString::from(format!("linkedin-{}", human.id)))
                                                                            .a11y_link(linkedin_label)
                                                                            .size(px(28.))
                                                                            .rounded(radius::FULL)
                                                                            .flex()
                                                                            .items_center()
                                                                            .justify_center()
                                                                            .cursor_pointer()
                                                                            .hover(move |style| style.bg(colors.accent))
                                                                            .on_click(move |_, _, cx| {
                                                                                cx.stop_propagation();
                                                                                cx.open_url(&linkedin_url(&linkedin));
                                                                            })
                                                                            .child(
                                                                                gpui::img("contacts/LinkedInIcon.svg")
                                                                                    .size(px(14.)),
                                                                            ),
                                                                    )
                                                                }),
                                                        ),
                                                )
                                        }),
                                    ))
                                }
                            }),
                    )
                    .child(div().h(px(384.))),
            )
            .into_any_element()
    }
}

fn linkedin_url(value: &str) -> String {
    if value.starts_with("http://") || value.starts_with("https://") {
        value.to_owned()
    } else {
        format!(
            "https://www.linkedin.com/in/{}",
            value.strip_prefix('@').unwrap_or(value)
        )
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn linkedin_handles_become_profile_urls() {
        assert_eq!(
            super::linkedin_url("@ada"),
            "https://www.linkedin.com/in/ada"
        );
        assert_eq!(
            super::linkedin_url("https://www.linkedin.com/in/ada/"),
            "https://www.linkedin.com/in/ada/"
        );
    }
}
