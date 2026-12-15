//! `settings/general/account-profile.tsx`: the personal contact card on the Profile page.
//! Edits save as you type, through the same upsert shipping's `savePersonalContact` uses.

use std::{sync::Arc, time::Duration};

use desktop_runtime::{CancellationToken, RuntimeHandle, ServiceError};
use gpui::{
    Context, Div, Entity, FontWeight, SharedString, Subscription, Task, Window, div, prelude::*, px,
};
use serde_json::{Value, json};

use super::controls;
use crate::ui::{
    input::{InputEvent, TextInput},
    theme::{Theme, radius, theme},
};

/// Shipping's `useOwnerUserId`: the local library's owner when nobody is signed in.
const OWNER_SQL: &str = "SELECT user_id FROM (
    SELECT owner_user_id AS user_id, updated_at, 0 AS source_priority FROM sessions
      WHERE owner_user_id <> '' AND deleted_at IS NULL
    UNION ALL SELECT id AS user_id, updated_at, 1 FROM humans
      WHERE id = owner_user_id AND id <> '' AND deleted_at IS NULL
    UNION ALL SELECT owner_user_id AS user_id, updated_at, 2 FROM chat_groups
      WHERE owner_user_id <> '' AND deleted_at IS NULL
  ) ORDER BY source_priority, updated_at DESC, user_id LIMIT 1";

const FIELDS: [(&str, &str, &str); 5] = [
    ("name", "Name", ""),
    ("job_title", "Job Title", ""),
    ("email", "Contact email", ""),
    ("phone", "Phone", "+1 202 555 0123"),
    ("linkedin_username", "LinkedIn", ""),
];

enum Load {
    Loading,
    Failed,
    Ready,
}

#[derive(PartialEq)]
enum Save {
    Idle,
    Saving,
    Saved,
    Failed,
}

pub struct ProfileCard {
    runtime: RuntimeHandle,
    human_id: Option<Arc<str>>,
    inputs: Vec<(&'static str, &'static str, Entity<TextInput>)>,
    organizations: Vec<(String, String)>,
    organization: String,
    menu: bool,
    load: Load,
    save: Save,
    loading: bool,
    /// An edit waits out the debounce before it is written.
    dirty: bool,
    pending: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl ProfileCard {
    #[cfg(test)]
    pub(super) fn loaded_for_test(&self) -> bool {
        !matches!(self.load, Load::Loading)
    }

    /// `account` is the signed-in user's id; signed out, the card edits the library owner.
    pub fn new(
        runtime: RuntimeHandle,
        account: Option<(Arc<str>, Option<Arc<str>>)>,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = Vec::new();
        let mut watch = |input: &Entity<TextInput>, cx: &mut Context<Self>| {
            subscriptions.push(cx.subscribe(input, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Changed) && !this.loading {
                    this.schedule_save(cx);
                }
            }));
        };
        let inputs = FIELDS
            .iter()
            .map(|(key, label, placeholder)| {
                let localized_label = crate::i18n::t(label, cx);
                let input = cx.new(|cx| {
                    TextInput::new(*placeholder, cx)
                        .inline()
                        .label(localized_label)
                });
                watch(&input, cx);
                (*key, *label, input)
            })
            .collect();
        let mut this = Self {
            runtime,
            human_id: None,
            inputs,
            organizations: Vec::new(),
            organization: String::new(),
            menu: false,
            load: Load::Loading,
            save: Save::Idle,
            loading: true,
            dirty: false,
            pending: None,
            _subscriptions: subscriptions,
        };
        this.reload(account, cx);
        this
    }

    fn reload(&mut self, account: Option<(Arc<str>, Option<Arc<str>>)>, cx: &mut Context<Self>) {
        let reply = self
            .runtime
            .read(CancellationToken::new(), move |services| async move {
                let execute = |sql: &str, params: Vec<Value>| {
                    services.executor.execute(sql.into(), params)
                };
                let (id, email) = match account {
                    Some((id, email)) => (id.to_string(), email),
                    None => {
                        let owner = execute(OWNER_SQL, vec![]).await.map_err(failure)?;
                        let id = owner
                            .first()
                            .and_then(|row| row["user_id"].as_str())
                            .map(str::trim)
                            .filter(|id| !id.is_empty())
                            .unwrap_or(anlg_db_app::DEFAULT_USER_ID)
                            .to_owned();
                        (id, None)
                    }
                };
                let human = execute(
                    "SELECT name, email, phone, job_title, linkedin_username, organization_id FROM humans WHERE id = ? AND deleted_at IS NULL",
                    vec![json!(id)],
                )
                .await
                .map_err(failure)?;
                let organizations = execute(
                    "SELECT id, name FROM organizations WHERE deleted_at IS NULL ORDER BY name, id",
                    vec![],
                )
                .await
                .map_err(failure)?;
                Ok((id, email, human.into_iter().next(), organizations))
            });
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| match result {
                Ok((id, email, human, organizations)) => {
                    this.loading = true;
                    let text = |key: &str| {
                        human
                            .as_ref()
                            .and_then(|row| row[key].as_str())
                            .unwrap_or_default()
                            .to_owned()
                    };
                    for (key, _, input) in &this.inputs {
                        let mut value = text(key);
                        if *key == "email" && human.is_none() {
                            value = email.as_deref().unwrap_or_default().to_owned();
                        }
                        input.update(cx, |input, cx| input.set_text(value, cx));
                    }
                    this.organization = text("organization_id");
                    this.organizations = organizations
                        .iter()
                        .map(|row| {
                            let field =
                                |key: &str| row[key].as_str().unwrap_or_default().to_owned();
                            (field("id"), field("name"))
                        })
                        .collect();
                    this.human_id = Some(id.into());
                    this.load = Load::Ready;
                    this.loading = false;
                    cx.notify();
                }
                Err(_) => {
                    this.load = Load::Failed;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn label(&self, cx: &gpui::App) -> String {
        ["name", "email"]
            .into_iter()
            .map(|key| self.value(key, cx).trim().to_owned())
            .find(|value| !value.is_empty())
            .unwrap_or_default()
    }

    fn value(&self, key: &str, cx: &gpui::App) -> String {
        self.inputs
            .iter()
            .find(|(name, _, _)| *name == key)
            .map(|(_, _, input)| input.read(cx).buffer.text.clone())
            .unwrap_or_default()
    }

    /// Coalesces keystrokes into one write; the latest values always win.
    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        self.dirty = true;
        self.save = Save::Saving;
        cx.notify();
        self.pending = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            let _ = this.update(cx, |this, cx| this.save_now(cx));
        }));
    }

    /// Writes a debounced edit now, before the card goes away with its timer; the runtime
    /// finishes accepted writes even after the card is dropped.
    pub fn flush(&mut self, cx: &mut Context<Self>) {
        if self.dirty {
            self.save_now(cx);
        }
    }

    fn save_now(&mut self, cx: &mut Context<Self>) {
        self.dirty = false;
        let Some(id) = self.human_id.clone() else {
            return;
        };
        let values = ["name", "email", "phone", "job_title", "linkedin_username"]
            .map(|key| self.value(key, cx));
        let organization = self.organization.clone();
        let reply = self.runtime.submit(move |services| async move {
            let [name, email, phone, job_title, linkedin] = values;
            let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            let mut tx = services
                .db
                .pool()
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(failure)?;
            let memo: Option<String> =
                sqlx::query_scalar("SELECT memo FROM humans WHERE id = ? AND deleted_at IS NULL")
                    .bind(id.as_ref())
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(failure)?;
            anlg_db_app::upsert_personal_contact(
                &mut tx,
                &id,
                &name,
                &email,
                &phone,
                &job_title,
                &linkedin,
                &memo.unwrap_or_default(),
                &organization,
                &anlg_db_app::AvatarChange::Keep,
                &now,
            )
            .await
            .map_err(failure)?;
            tx.commit().await.map_err(failure)?;
            Ok(())
        });
        self.pending = Some(cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| {
                this.save = if result.is_ok() {
                    Save::Saved
                } else {
                    Save::Failed
                };
                cx.notify();
            });
        }));
    }
}

fn failure(error: impl std::fmt::Display) -> ServiceError {
    ServiceError::Failed(error.to_string().into())
}

/// `avatarInitials`: the first letter or digit of up to two words.
fn initials(label: &str) -> String {
    label
        .split_whitespace()
        .filter_map(|word| word.chars().find(|c| c.is_alphanumeric()))
        .take(2)
        .collect::<String>()
        .to_uppercase()
}

pub fn avatar(label: &str, size: f32, colors: &Theme) -> Div {
    let initials = initials(label);
    div()
        .size(px(size))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(radius::FULL)
        .border_1()
        .border_color(gpui::black().opacity(0.1))
        .bg(colors.muted)
        .text_color(colors.muted_foreground)
        .text_size(px(size * 0.375))
        .font_weight(FontWeight::SEMIBOLD)
        .map(|view| {
            if initials.is_empty() {
                view.child(controls::icon(
                    "product/UserIcon.svg",
                    size * 0.5,
                    colors.muted_foreground,
                ))
            } else {
                view.child(initials)
            }
        })
}

pub type ProfileKey = Option<Arc<str>>;

pub fn key(account: &super::account::Account) -> ProfileKey {
    account.user.as_ref().map(|user| user.id.clone())
}

impl Render for ProfileCard {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let muted = |text: &'static str| {
            div()
                .text_sm()
                .line_height(px(20.))
                .text_color(colors.muted_foreground)
                .child(text)
        };
        match self.load {
            Load::Loading => {
                return div()
                    .text_sm()
                    .child(crate::i18n::t("Loading...", cx))
                    .into_any_element();
            }
            Load::Failed => {
                return div()
                    .text_sm()
                    .child(crate::i18n::t(
                        "Couldn't load your profile. Reopen this page to try again.",
                        cx,
                    ))
                    .into_any_element();
            }
            Load::Ready => {}
        }
        let label = self.label(cx);
        let field = |label: &'static str, control: gpui::AnyElement| {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .text_sm()
                .line_height(px(20.))
                .child(label)
                .child(control)
        };
        let input_box = |input: Entity<TextInput>| {
            div()
                .w_full()
                .h(px(36.))
                .items_center()
                .px_3()
                .flex()
                .rounded(radius::FULL)
                .border_1()
                .border_color(colors.input)
                .text_sm()
                .child(div().w_full().child(input))
                .into_any_element()
        };
        let organization = self
            .organizations
            .iter()
            .find(|(id, _)| *id == self.organization)
            .map(|(_, name)| SharedString::from(name.clone()));
        let company_label = crate::i18n::t_resolved("Company", cx);
        let company = div()
            .relative()
            .w(px(240.))
            .child(crate::i18n::locale_scope(
                "locale:profile-company",
                company_label.locale,
                controls::select_trigger(
                    "profile-company",
                    organization,
                    "Select company",
                    true,
                    &colors,
                )
                .aria_label(company_label.text)
                .aria_expanded(self.menu)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.menu = !this.menu;
                    cx.notify();
                })),
            ))
            .child(controls::dropdown(
                "profile-company-menu",
                self.menu.then(|| {
                    controls::menu_panel(&colors)
                        .child(
                            controls::menu_item(
                                "profile-company-none",
                                "No company",
                                None,
                                self.organization.is_empty(),
                                &colors,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.organization.clear();
                                this.menu = false;
                                this.schedule_save(cx);
                            })),
                        )
                        .children(self.organizations.iter().map(|(id, name)| {
                            let value = id.clone();
                            controls::menu_item(
                                SharedString::from(format!("profile-company-{id}")),
                                name.clone(),
                                None,
                                *id == self.organization,
                                &colors,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.organization = value.clone();
                                    this.menu = false;
                                    this.schedule_save(cx);
                                },
                            ))
                        }))
                }),
                false,
                |this: &mut Self| this.menu = false,
                window,
                cx,
            ));
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .text_sm()
                    .line_height(px(20.))
                    .font_weight(crate::ui::theme::MEDIUM)
                    .child(crate::i18n::t("Your info", cx)),
            )
            .child(muted(crate::i18n::t(
                "Update your personal contact card. Your sign-in email is managed separately.",
                cx,
            )))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        // The generated dithered avatar is not ported; this is its initials
                        // layer on a neutral tile.
                        div()
                            .flex()
                            .items_center()
                            .gap_4()
                            .child(avatar(&label, 64., &colors)),
                    )
                    .children(self.inputs.iter().map(|(_, label, input)| {
                        field(crate::i18n::t(label, cx), input_box(input.clone()))
                    }))
                    .child(field(company_label.text, company.into_any_element())),
            )
            .when(self.save == Save::Failed, |view| {
                let retry = crate::i18n::t_resolved("Retry", cx);
                view.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .text_sm()
                                .text_color(colors.destructive)
                                .child(crate::i18n::t(
                                    "Couldn't save your profile. Try again.",
                                    cx,
                                )),
                        )
                        .child(crate::i18n::locale_scope(
                            "locale:profile-retry",
                            retry.locale,
                            controls::outline_button(
                                "profile-retry",
                                retry.text,
                                true,
                                &colors,
                                Some(Box::new(cx.listener(|this, _, _, cx| this.save_now(cx)))),
                            ),
                        )),
                )
            })
            .when(matches!(self.save, Save::Saving | Save::Saved), |view| {
                view.child(muted(crate::i18n::t(
                    if self.save == Save::Saving {
                        "Saving..."
                    } else {
                        "Saved"
                    },
                    cx,
                )))
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use desktop_runtime::Profile;
    use gpui::{AppContext, TestAppContext};

    use super::*;
    use crate::test_support::wait_until;

    #[gpui::test]
    fn an_edit_still_in_its_debounce_keeps_the_latest_memo_when_settings_close(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        futures::executor::block_on(async {
            runtime
                .submit(|services| async move {
                    let mut connection = services.db.pool().acquire().await.map_err(failure)?;
                    anlg_db_app::upsert_personal_contact(
                        &mut connection,
                        "me",
                        "",
                        "",
                        "",
                        "",
                        "",
                        "Met at the offsite",
                        "",
                        &anlg_db_app::AvatarChange::Keep,
                        "2026-01-01T00:00:00.000Z",
                    )
                    .await
                    .map_err(failure)
                })?
                .receive()
                .await
        })
        .unwrap();
        let card = cx.new(|cx| ProfileCard::new(runtime.clone(), Some(("me".into(), None)), cx));
        wait_until(cx.executor(), "the profile card load", || {
            card.read_with(cx, |card, _| matches!(card.load, Load::Ready))
        });
        futures::executor::block_on(async {
            runtime
                .submit(|services| async move {
                    sqlx::query("UPDATE humans SET memo = 'Met again in Berlin' WHERE id = 'me'")
                        .execute(services.db.pool())
                        .await
                        .map_err(failure)
                })?
                .receive()
                .await
        })
        .unwrap();
        card.update(cx, |card, cx| {
            card.inputs[0]
                .2
                .update(cx, |input, cx| input.set_text("Ada".into(), cx));
            card.schedule_save(cx);
            // What `ProductPane::can_close` does before settings close.
            card.flush(cx);
        });
        drop(card);
        cx.run_until_parked();
        let rows = futures::executor::block_on(async {
            runtime.flush()?.receive().await?;
            runtime
                .read(CancellationToken::new(), |services| async move {
                    services
                        .executor
                        .execute(
                            "SELECT name, memo FROM humans WHERE id = 'me'".into(),
                            vec![],
                        )
                        .await
                        .map_err(failure)
                })?
                .receive()
                .await
        })
        .unwrap();
        assert_eq!(rows[0]["name"], "Ada");
        assert_eq!(rows[0]["memo"], "Met again in Berlin");
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }
}
