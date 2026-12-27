use std::{sync::Arc, time::Duration};

use desktop_runtime::{CancellationToken, RuntimeHandle, ServiceError};
use gpui::{
    Context, Div, Entity, EventEmitter, FontWeight, SharedString, Subscription, Task, Window, div,
    prelude::*, px,
};
use serde_json::{Value, json};
use sqlx::Row;

use super::controls;
use crate::ui::{
    input::{InputEvent, TextInput},
    theme::{Theme, radius, theme},
};

const OWNER_SQL: &str = "SELECT user_id FROM (
    SELECT owner_user_id AS user_id, updated_at, 0 AS source_priority FROM sessions
      WHERE owner_user_id <> '' AND deleted_at IS NULL
    UNION ALL SELECT id AS user_id, updated_at, 1 FROM humans
      WHERE id = owner_user_id AND id <> '' AND deleted_at IS NULL
    UNION ALL SELECT owner_user_id AS user_id, updated_at, 2 FROM chat_groups
      WHERE owner_user_id <> '' AND deleted_at IS NULL
  ) ORDER BY source_priority, updated_at DESC, user_id LIMIT 1";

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

pub struct OpenOwnContact(pub Arc<str>);

pub struct ProfileCard {
    runtime: RuntimeHandle,
    human_id: Option<Arc<str>>,
    name: Entity<TextInput>,
    email: String,
    photo: Option<SharedString>,
    exists: bool,
    open_after_save: bool,
    name_edited: bool,
    load: Load,
    save: Save,
    loading: bool,
    dirty: bool,
    pending: Option<Task<()>>,
    _subscription: Subscription,
}

impl EventEmitter<OpenOwnContact> for ProfileCard {}

impl ProfileCard {
    #[cfg(test)]
    pub(super) fn loaded_for_test(&self) -> bool {
        !matches!(self.load, Load::Loading)
    }

    pub fn new(
        runtime: RuntimeHandle,
        account: Option<(Arc<str>, Option<Arc<str>>)>,
        cx: &mut Context<Self>,
    ) -> Self {
        let label = crate::i18n::t("Name", cx);
        let name = cx.new(|cx| TextInput::new(label, cx).inline().label(label));
        let subscription = cx.subscribe(&name, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Changed) && !this.loading {
                this.schedule_save(cx);
            }
        });
        let mut this = Self {
            runtime,
            human_id: None,
            name,
            email: String::new(),
            photo: None,
            exists: false,
            open_after_save: false,
            name_edited: false,
            load: Load::Loading,
            save: Save::Idle,
            loading: true,
            dirty: false,
            pending: None,
            _subscription: subscription,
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
                    "SELECT name, email, CASE WHEN json_valid(metadata_json) THEN json_extract(metadata_json, '$.avatarDataUrl') END AS avatar, deleted_at IS NULL AS live FROM humans WHERE id = ?",
                    vec![json!(id)],
                )
                .await
                .map_err(failure)?;
                Ok((id, email, human.into_iter().next()))
            });
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| match result {
                Ok((id, email, human)) => {
                    this.loading = true;
                    let text = |key: &str| {
                        human
                            .as_ref()
                            .and_then(|row| row[key].as_str())
                            .unwrap_or_default()
                            .to_owned()
                    };
                    this.name
                        .update(cx, |input, cx| input.set_text(text("name"), cx));
                    this.email = match &human {
                        Some(_) => text("email"),
                        None => email.as_deref().unwrap_or_default().to_owned(),
                    };
                    this.photo = Some(text("avatar"))
                        .filter(|avatar| !avatar.is_empty())
                        .map(SharedString::from);
                    this.exists = human.as_ref().is_some_and(|row| row["live"] == 1);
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
        [self.name.read(cx).buffer.text.as_str(), self.email.as_str()]
            .into_iter()
            .map(str::trim)
            .find(|value| !value.is_empty())
            .unwrap_or_default()
            .to_owned()
    }

    pub fn set_account_email(&mut self, email: &str) {
        if !self.exists && self.email.is_empty() {
            self.email = email.to_owned();
        }
    }

    pub fn photo(&self) -> Option<&SharedString> {
        self.photo.as_ref()
    }

    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        self.dirty = true;
        self.name_edited = true;
        self.save = Save::Saving;
        cx.notify();
        self.pending = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(250))
                .await;
            let _ = this.update(cx, |this, cx| this.save_now(cx));
        }));
    }

    pub fn flush(&mut self, cx: &mut Context<Self>) {
        if self.dirty {
            self.save_now(cx);
        }
    }

    fn open_in_contacts(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.load, Load::Ready) {
            return;
        }
        self.open_after_save = true;
        self.save_now(cx);
    }

    fn save_now(&mut self, cx: &mut Context<Self>) {
        let edited = self.name_edited;
        self.dirty = false;
        let Some(id) = self.human_id.clone() else {
            return;
        };
        let name = self.name.read(cx).buffer.text.clone();
        let email = self.email.clone();
        let human_id = id.clone();
        let reply = self.runtime.submit(move |services| async move {
            let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            let mut tx = services
                .db
                .pool()
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(failure)?;
            let stored = sqlx::query(
                "SELECT name, email, phone, job_title, linkedin_username, memo, organization_id, deleted_at IS NULL AS live FROM humans WHERE id = ?",
            )
            .bind(human_id.as_ref())
            .fetch_optional(&mut *tx)
            .await
            .map_err(failure)?;
            let column = |key: &str| {
                stored
                    .as_ref()
                    .and_then(|row| row.try_get::<Option<String>, _>(key).ok().flatten())
                    .unwrap_or_default()
            };
            if !edited {
                if stored
                    .as_ref()
                    .is_some_and(|row| row.try_get::<bool, _>("live").unwrap_or(false))
                {
                    return Ok((human_id, true));
                }
                let setting = |key: &'static str| {
                    sqlx::query_scalar::<_, String>(
                        "SELECT value_json FROM app_settings WHERE id = ?",
                    )
                    .bind(key)
                };
                let marked = setting(crate::meeting::speaker::SELF_HUMAN_ID_SETTING_KEY)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(failure)?
                    .as_deref()
                    .and_then(crate::meeting::speaker::parse_self_human_id);
                if let Some(marked) = marked {
                    let live: Option<i64> = sqlx::query_scalar(
                        "SELECT 1 FROM humans WHERE id = ? AND deleted_at IS NULL",
                    )
                    .bind(&marked)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(failure)?;
                    if live.is_some() {
                        let binding = setting(crate::meeting::speaker::SELF_HUMAN_OWNER_SETTING_KEY)
                            .fetch_optional(&mut *tx)
                            .await
                            .map_err(failure)?
                            .and_then(|json| serde_json::from_str::<Value>(&json).ok());
                        let bound = binding.is_some_and(|binding| {
                            binding["owner"].as_str() == Some(human_id.as_ref())
                                && binding["human"].as_str() == Some(marked.as_str())
                        });
                        return Ok(if bound {
                            (Arc::from(marked), false)
                        } else {
                            (human_id, false)
                        });
                    }
                }
            }
            let name = match &stored {
                Some(_) if !edited => column("name"),
                _ => name,
            };
            let email = if stored.is_some() {
                column("email")
            } else {
                email
            };
            anlg_db_app::upsert_personal_contact(
                &mut tx,
                &human_id,
                &name,
                &email,
                &column("phone"),
                &column("job_title"),
                &column("linkedin_username"),
                &column("memo"),
                &column("organization_id"),
                &anlg_db_app::AvatarChange::Keep,
                &now,
            )
            .await
            .map_err(failure)?;
            tx.commit().await.map_err(failure)?;
            Ok((human_id, true))
        });
        self.pending = Some(cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            crate::log_err!(result.as_ref());
            let _ = this.update(cx, |this, cx| {
                if let Ok((target, exists)) = result {
                    if exists {
                        this.exists = true;
                        this.save = Save::Saved;
                    }
                    if !this.dirty {
                        this.name_edited = false;
                    }
                    if std::mem::take(&mut this.open_after_save) && !this.dirty {
                        cx.emit(OpenOwnContact(target));
                    }
                } else {
                    this.open_after_save = false;
                    this.save = Save::Failed;
                }
                cx.notify();
            });
        }));
    }
}

fn failure(error: impl std::fmt::Display) -> ServiceError {
    ServiceError::Failed(error.to_string().into())
}

pub fn avatar(label: &str, photo: Option<&SharedString>, size: f32, colors: &Theme) -> Div {
    if photo.is_some() || !label.trim().is_empty() {
        return crate::workspace::contacts::avatar::person(photo, label, size);
    }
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
        .child(controls::icon(
            "product/UserIcon.svg",
            size * 0.5,
            colors.muted_foreground,
        ))
}

pub type ProfileKey = Option<Arc<str>>;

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
        let edit = crate::i18n::t_resolved("Edit in Contacts", cx);
        let name = crate::i18n::t_resolved("Name", cx);
        self.name.update(cx, |input, _| {
            input.set_placeholder(name.text);
            input.set_label(name.text);
        });
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(controls::section_title(crate::i18n::t_resolved(
                "Your info",
                cx,
            )))
            .child(
                div()
                    .min_w_0()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_4()
                    .child(avatar(&label, self.photo.as_ref(), 48., &colors))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(128.))
                            .h(px(36.))
                            .px_3()
                            .flex()
                            .items_center()
                            .rounded(radius::FULL)
                            .border_1()
                            .border_color(colors.input)
                            .text_sm()
                            .child(
                                div()
                                    .w_full()
                                    .child(controls::localized_input(&self.name, name.locale)),
                            ),
                    )
                    .child(crate::i18n::locale_scope(
                        "locale:profile-edit-in-contacts",
                        edit.locale,
                        controls::wrapping_button(
                            "profile-edit-in-contacts",
                            edit.text,
                            true,
                            &colors,
                            Some(Box::new(
                                cx.listener(|this, _, _, cx| this.open_in_contacts(cx)),
                            )),
                        )
                        .debug_selector(|| "profile-edit-in-contacts".into()),
                    )),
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

    fn start() -> (tempfile::TempDir, RuntimeHandle) {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        (directory, runtime)
    }

    fn rows(runtime: &RuntimeHandle, sql: &'static str) -> Vec<Value> {
        futures::executor::block_on(async {
            runtime.flush()?.receive().await?;
            runtime
                .read(CancellationToken::new(), move |services| async move {
                    services
                        .executor
                        .execute(sql.into(), vec![])
                        .await
                        .map_err(failure)
                })?
                .receive()
                .await
        })
        .unwrap()
    }

    #[gpui::test]
    fn an_edit_still_in_its_debounce_keeps_the_latest_memo_when_settings_close(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        let (_directory, runtime) = start();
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
                    sqlx::query(
                        "UPDATE humans SET memo = 'Met again in Berlin', job_title = 'Engineer' WHERE id = 'me'",
                    )
                    .execute(services.db.pool())
                    .await
                    .map_err(failure)
                })?
                .receive()
                .await
        })
        .unwrap();
        card.update(cx, |card, cx| {
            card.name
                .update(cx, |input, cx| input.set_text("Ada".into(), cx));
            card.schedule_save(cx);
            card.flush(cx);
        });
        drop(card);
        cx.run_until_parked();
        let rows = rows(
            &runtime,
            "SELECT name, memo, job_title FROM humans WHERE id = 'me'",
        );
        assert_eq!(rows[0]["name"], "Ada");
        assert_eq!(rows[0]["memo"], "Met again in Berlin");
        assert_eq!(rows[0]["job_title"], "Engineer");

        let card = cx.new(|cx| {
            ProfileCard::new(
                runtime.clone(),
                Some(("you".into(), Some("ada@example.com".into()))),
                cx,
            )
        });
        let opened = std::rc::Rc::new(std::cell::RefCell::new(Vec::<Arc<str>>::new()));
        let recorded = opened.clone();
        let _subscription = cx.update(|cx| {
            cx.subscribe(&card, move |_, OpenOwnContact(id), _| {
                recorded.borrow_mut().push(id.clone())
            })
        });
        wait_until(cx.executor(), "the new profile card load", || {
            card.read_with(cx, |card, _| matches!(card.load, Load::Ready))
        });
        card.update(cx, |card, cx| card.open_in_contacts(cx));
        wait_until(cx.executor(), "Contacts to open", || {
            !opened.borrow().is_empty()
        });
        assert_eq!(*opened.borrow(), vec![Arc::<str>::from("you")]);
        let created = super::tests::rows(&runtime, "SELECT email FROM humans WHERE id = 'you'");
        assert_eq!(created[0]["email"], "ada@example.com");
        let before = super::tests::rows(
            &runtime,
            "SELECT (SELECT COUNT(*) FROM humans) AS count, (SELECT updated_at FROM humans WHERE id = 'you') AS updated_at",
        );
        card.update(cx, |card, cx| card.open_in_contacts(cx));
        wait_until(cx.executor(), "Contacts to open again", || {
            opened.borrow().len() == 2
        });
        let after = super::tests::rows(
            &runtime,
            "SELECT (SELECT COUNT(*) FROM humans) AS count, (SELECT updated_at FROM humans WHERE id = 'you') AS updated_at",
        );
        assert_eq!(after, before);

        futures::executor::block_on(async {
            runtime
                .submit(|services| async move {
                    sqlx::query(
                        "UPDATE humans SET deleted_at = '2026-02-01T00:00:00.000Z' WHERE id = 'me'",
                    )
                    .execute(services.db.pool())
                    .await
                    .map_err(failure)
                })?
                .receive()
                .await
        })
        .unwrap();
        let card = cx.new(|cx| ProfileCard::new(runtime.clone(), Some(("me".into(), None)), cx));
        let _subscription = cx.update(|cx| {
            let recorded = opened.clone();
            cx.subscribe(&card, move |_, OpenOwnContact(id), _| {
                recorded.borrow_mut().push(id.clone())
            })
        });
        wait_until(cx.executor(), "the deleted profile card load", || {
            card.read_with(cx, |card, _| matches!(card.load, Load::Ready))
        });
        card.update(cx, |card, cx| card.open_in_contacts(cx));
        wait_until(cx.executor(), "Contacts to open the restored card", || {
            opened.borrow().len() == 3
        });
        let restored = super::tests::rows(
            &runtime,
            "SELECT name, memo, job_title, deleted_at FROM humans WHERE id = 'me'",
        );
        assert_eq!(restored[0]["name"], "Ada");
        assert_eq!(restored[0]["memo"], "Met again in Berlin");
        assert_eq!(restored[0]["job_title"], "Engineer");
        assert_eq!(restored[0]["deleted_at"], Value::Null);

        futures::executor::block_on(async {
            runtime
                .submit(|services| async move {
                    sqlx::query(
                        "INSERT INTO humans (id, name) VALUES ('x', 'Sam'); INSERT INTO app_settings (id, value_json) VALUES ('self_human_id', '\"x\"')",
                    )
                    .execute(services.db.pool())
                    .await
                    .map_err(failure)
                })?
                .receive()
                .await
        })
        .unwrap();
        let card = cx.new(|cx| ProfileCard::new(runtime.clone(), Some(("late".into(), None)), cx));
        let _subscription = cx.update(|cx| {
            let recorded = opened.clone();
            cx.subscribe(&card, move |_, OpenOwnContact(id), _| {
                recorded.borrow_mut().push(id.clone())
            })
        });
        wait_until(cx.executor(), "the late profile card load", || {
            card.read_with(cx, |card, _| matches!(card.load, Load::Ready))
        });
        futures::executor::block_on(async {
            runtime
                .submit(|services| async move {
                    let mut connection = services.db.pool().acquire().await.map_err(failure)?;
                    anlg_db_app::upsert_personal_contact(
                        &mut connection,
                        "late",
                        "Grace",
                        "grace@example.com",
                        "",
                        "",
                        "",
                        "",
                        "",
                        &anlg_db_app::AvatarChange::Keep,
                        "2026-03-01T00:00:00.000Z",
                    )
                    .await
                    .map_err(failure)
                })?
                .receive()
                .await
        })
        .unwrap();
        card.update(cx, |card, cx| card.open_in_contacts(cx));
        wait_until(cx.executor(), "Contacts to open the synced card", || {
            opened.borrow().len() == 4
        });
        let synced = super::tests::rows(
            &runtime,
            "SELECT name, updated_at FROM humans WHERE id = 'late'",
        );
        assert_eq!(synced[0]["name"], "Grace");
        assert_eq!(synced[0]["updated_at"], "2026-03-01T00:00:00.000Z");

        let count = "SELECT COUNT(*) AS count FROM humans";
        let before = super::tests::rows(&runtime, count);
        let card = cx.new(|cx| {
            ProfileCard::new(
                runtime.clone(),
                Some(("solo".into(), Some("solo@example.com".into()))),
                cx,
            )
        });
        let _subscription = cx.update(|cx| {
            let recorded = opened.clone();
            cx.subscribe(&card, move |_, OpenOwnContact(id), _| {
                recorded.borrow_mut().push(id.clone())
            })
        });
        wait_until(cx.executor(), "the solo profile card load", || {
            card.read_with(cx, |card, _| matches!(card.load, Load::Ready))
        });
        card.update(cx, |card, cx| card.open_in_contacts(cx));
        wait_until(cx.executor(), "Contacts to open the marked contact", || {
            opened.borrow().len() == 5
        });
        assert_eq!(opened.borrow()[4], Arc::<str>::from("solo"));
        assert_eq!(super::tests::rows(&runtime, count), before);

        let bind = |owner: &'static str| {
            futures::executor::block_on(async {
                runtime
                    .submit(move |services| async move {
                        let mut connection = services.db.pool().acquire().await.map_err(failure)?;
                        crate::meeting::speaker::bind_self_human_owner(
                            &mut connection,
                            owner,
                            "x",
                            "2026-04-01T00:00:00.000Z",
                        )
                        .await
                    })?
                    .receive()
                    .await
            })
            .unwrap()
        };
        bind("solo");
        card.update(cx, |card, cx| card.open_in_contacts(cx));
        wait_until(cx.executor(), "Contacts to open the bound contact", || {
            opened.borrow().len() == 6
        });
        assert_eq!(opened.borrow()[5], Arc::<str>::from("x"));
        assert_eq!(super::tests::rows(&runtime, count), before);

        bind("someone-else");
        card.update(cx, |card, cx| card.open_in_contacts(cx));
        wait_until(cx.executor(), "Contacts to open without a person", || {
            opened.borrow().len() == 7
        });
        assert_eq!(opened.borrow()[6], Arc::<str>::from("solo"));
        assert_eq!(super::tests::rows(&runtime, count), before);

        futures::executor::block_on(async {
            runtime
                .submit(|services| async move {
                    sqlx::query(
                        "UPDATE humans SET deleted_at = '2026-04-01T00:00:00.000Z' WHERE id = 'x'",
                    )
                    .execute(services.db.pool())
                    .await
                    .map_err(failure)
                })?
                .receive()
                .await
        })
        .unwrap();
        card.update(cx, |card, cx| card.open_in_contacts(cx));
        wait_until(cx.executor(), "Contacts to open the new owner card", || {
            opened.borrow().len() == 8
        });
        assert_eq!(opened.borrow()[7], Arc::<str>::from("solo"));
        let solo = super::tests::rows(&runtime, "SELECT email FROM humans WHERE id = 'solo'");
        assert_eq!(solo[0]["email"], "solo@example.com");

        futures::executor::block_on(async {
            runtime
                .submit(|services| async move {
                    sqlx::query("UPDATE humans SET deleted_at = '2026-05-01T00:00:00.000Z' WHERE id = 'solo'")
                        .execute(services.db.pool())
                        .await
                        .map_err(failure)
                })?
                .receive()
                .await
        })
        .unwrap();
        card.update(cx, |card, cx| card.open_in_contacts(cx));
        wait_until(
            cx.executor(),
            "Contacts to open the restored owner card",
            || opened.borrow().len() == 9,
        );
        assert_eq!(opened.borrow()[8], Arc::<str>::from("solo"));
        let solo = super::tests::rows(&runtime, "SELECT deleted_at FROM humans WHERE id = 'solo'");
        assert_eq!(solo[0]["deleted_at"], Value::Null);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }
}
