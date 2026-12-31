use std::sync::Arc;

use desktop_runtime::{RuntimeHandle, ServiceError};
use gpui::{Context, Render, SharedString, Task, Window, div, prelude::*, px};

use crate::{
    i18n,
    product::{account, controls},
    ui::{a11y::Accessible, theme::theme},
};

const ACCOUNTS_SQL: &str = "SELECT account, MIN(provider) AS provider,
       COALESCE(MAX(identity), MIN(NULLIF(source, '')), MIN(NULLIF(fallback, '')), MIN(provider))
         AS label,
       (SELECT home_workspace_id FROM note_home_rules
        WHERE match_kind = 'calendar_account' AND match_value = account) AS home
     FROM (
       SELECT calendars.provider || ':' || CASE calendars.provider
           WHEN 'apple' THEN calendars.source ELSE calendars.connection_id END AS account,
         calendars.provider, calendars.source, '' AS fallback,
         NULLIF(json_extract(owner.value_json, '$.account_identity'), '') AS identity
       FROM calendars
       LEFT JOIN app_settings AS owner
         ON owner.id = 'calendar_connection_owner:' || calendars.provider || ':'
           || calendars.connection_id
       WHERE calendars.deleted_at IS NULL AND calendars.enabled = 1
         AND CASE calendars.provider WHEN 'apple' THEN calendars.source
           ELSE calendars.connection_id END <> ''
       UNION ALL
       SELECT rule.match_value, substr(rule.match_value, 1, instr(rule.match_value, ':') - 1),
         COALESCE((SELECT MIN(NULLIF(calendar.source, '')) FROM calendars AS calendar
             WHERE calendar.provider || ':' || CASE calendar.provider
               WHEN 'apple' THEN calendar.source ELSE calendar.connection_id END = rule.match_value),
           CASE WHEN rule.match_value LIKE 'apple:%' THEN substr(rule.match_value, 7) ELSE '' END),
         rule.match_value,
         NULLIF(json_extract(owner.value_json, '$.account_identity'), '')
       FROM note_home_rules AS rule
       LEFT JOIN app_settings AS owner
         ON owner.id = 'calendar_connection_owner:' || rule.match_value
       WHERE rule.match_kind = 'calendar_account'
     )
     GROUP BY account ORDER BY label, account";

const CALENDARS_SQL: &str = "SELECT id, account, name, home, active FROM (
       SELECT id,
         provider || ':' || CASE provider WHEN 'apple' THEN source ELSE connection_id END
           AS account,
         COALESCE(NULLIF(name, ''), id) AS name,
         (SELECT home_workspace_id FROM note_home_rules
          WHERE match_kind = 'calendar' AND match_value = calendars.id) AS home,
         deleted_at IS NULL AND enabled = 1 AS active
       FROM calendars
       WHERE CASE provider WHEN 'apple' THEN source ELSE connection_id END <> ''
       UNION ALL
       SELECT match_value, '', match_value, home_workspace_id, 0
       FROM note_home_rules
       WHERE match_kind = 'calendar'
         AND NOT EXISTS(SELECT 1 FROM calendars WHERE calendars.id = match_value)
     )
     WHERE active OR home IS NOT NULL
     ORDER BY name, id";

const FOLDERS_SQL: &str = "SELECT path,
       MAX((SELECT home_workspace_id FROM note_home_folder_rules WHERE folder_id = folders.id))
         AS home
     FROM folders WHERE deleted_at IS NULL AND path <> ''
     GROUP BY path ORDER BY path";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Home {
    Personal,
    Device,
}

#[derive(Clone, Debug, PartialEq)]
struct Account {
    key: Arc<str>,
    provider: Arc<str>,
    label: Arc<str>,
    home: Option<Home>,
}

#[derive(Clone, Debug, PartialEq)]
struct Calendar {
    id: Arc<str>,
    account: Arc<str>,
    name: Arc<str>,
    home: Option<Home>,
    active: bool,
}

#[derive(Clone, Debug, PartialEq)]
struct Folder {
    path: Arc<str>,
    home: Option<Home>,
}

#[derive(Clone, Debug, PartialEq)]
struct Settings {
    personal: Arc<str>,
    device: Arc<str>,
    default: Home,
    accounts: Vec<Account>,
    calendars: Vec<Calendar>,
    folders: Vec<Folder>,
}

impl Settings {
    fn keeps_device(&self) -> bool {
        let device = Some(Home::Device);
        self.default == Home::Device
            || self.accounts.iter().any(|account| account.home == device)
            || self
                .calendars
                .iter()
                .any(|calendar| calendar.home == device)
            || self.folders.iter().any(|folder| folder.home == device)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Menu {
    Default,
    Account(Arc<str>),
    Calendar(Arc<str>),
    Folder(Arc<str>),
}

pub struct NoteHomesView {
    runtime: RuntimeHandle,
    settings: Option<Settings>,
    menu: Option<Menu>,
    folders_open: bool,
    error: Option<SharedString>,
    _load: Option<Task<()>>,
}

pub(crate) fn device_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "This Mac"
    } else if cfg!(target_os = "windows") {
        "This PC"
    } else {
        "This computer"
    }
}

fn this_device() -> &'static str {
    if cfg!(target_os = "macos") {
        "this Mac"
    } else if cfg!(target_os = "windows") {
        "this PC"
    } else {
        "this computer"
    }
}

fn failure(error: impl ToString) -> ServiceError {
    ServiceError::Failed(error.to_string().into())
}

impl NoteHomesView {
    pub fn new(runtime: RuntimeHandle, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            runtime,
            settings: None,
            menu: None,
            folders_open: false,
            error: None,
            _load: None,
        };
        this.load(cx);
        this
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let reply = self.runtime.submit(|services| async move {
            let pool = services.db.pool();
            let mut conn = pool.acquire().await.map_err(failure)?;
            let homes = anlg_db_app::list_note_homes(&mut conn)
                .await
                .map_err(failure)?;
            let id = |kind| {
                homes
                    .iter()
                    .find(|home| home.kind == kind)
                    .map(|home| Arc::<str>::from(home.workspace_id.as_str()))
                    .ok_or_else(|| failure(anlg_db_app::NoteHomeError::UnknownHome))
            };
            let personal = id(anlg_db_app::NoteHomeKind::Personal)?;
            let device = id(anlg_db_app::NoteHomeKind::Device)?;
            let default = anlg_db_app::resolve_note_home(&mut conn, Default::default())
                .await
                .map_err(failure)?;
            let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(ACCOUNTS_SQL)
                .fetch_all(&mut *conn)
                .await
                .map_err(failure)?;
            let calendars: Vec<(String, String, String, Option<String>, bool)> =
                sqlx::query_as(CALENDARS_SQL)
                    .fetch_all(&mut *conn)
                    .await
                    .map_err(failure)?;
            let folders: Vec<(String, Option<String>)> = sqlx::query_as(FOLDERS_SQL)
                .fetch_all(&mut *conn)
                .await
                .map_err(failure)?;
            let home = |workspace: &str| {
                if workspace == device.as_ref() {
                    Some(Home::Device)
                } else if workspace == personal.as_ref() {
                    Some(Home::Personal)
                } else {
                    None
                }
            };
            Ok(Settings {
                default: home(&default).unwrap_or(Home::Personal),
                accounts: rows
                    .into_iter()
                    .map(|(key, provider, label, rule)| Account {
                        key: key.into(),
                        provider: provider.into(),
                        label: label.into(),
                        home: rule.as_deref().and_then(home),
                    })
                    .collect(),
                calendars: calendars
                    .into_iter()
                    .map(|(id, account, name, rule, active)| Calendar {
                        id: id.into(),
                        account: account.into(),
                        name: name.into(),
                        home: rule.as_deref().and_then(home),
                        active,
                    })
                    .collect(),
                folders: folders
                    .into_iter()
                    .map(|(path, rule)| Folder {
                        path: path.into(),
                        home: rule.as_deref().and_then(home),
                    })
                    .collect(),
                personal: personal.clone(),
                device: device.clone(),
            })
        });
        self._load = Some(cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(settings) => {
                        this.settings = Some(settings);
                        this.error = None;
                    }
                    Err(error) => {
                        tracing::error!(%error, "note home settings failed to load");
                        this.error = Some("Couldn't load where notes are kept.".into());
                    }
                }
                cx.notify();
            });
        }));
    }

    fn choose(&mut self, menu: Menu, home: Option<Home>, cx: &mut Context<Self>) {
        self.menu = None;
        let Some(settings) = &self.settings else {
            return;
        };
        let workspace = home.map(|home| match home {
            Home::Personal => settings.personal.clone(),
            Home::Device => settings.device.clone(),
        });
        let reply = self.runtime.submit(move |services| async move {
            let saved = async {
                let mut conn = services.db.pool().acquire().await.map_err(failure)?;
                match menu {
                    Menu::Default => anlg_db_app::set_note_home_default(
                        &mut conn,
                        workspace.as_deref().unwrap_or_default(),
                    )
                    .await
                    .map_err(failure),
                    Menu::Account(key) => anlg_db_app::set_note_home_rule(
                        &mut conn,
                        anlg_db_app::NoteHomeRuleKind::CalendarAccount,
                        &key,
                        workspace.as_deref(),
                    )
                    .await
                    .map_err(failure),
                    Menu::Calendar(id) => anlg_db_app::set_note_home_rule(
                        &mut conn,
                        anlg_db_app::NoteHomeRuleKind::Calendar,
                        &id,
                        workspace.as_deref(),
                    )
                    .await
                    .map_err(failure),
                    Menu::Folder(path) => anlg_db_app::set_note_home_folder_rule(
                        &mut conn,
                        &path,
                        workspace.as_deref(),
                    )
                    .await
                    .map_err(failure),
                }
            }
            .await;
            if let Err(error) = &saved {
                tracing::error!(%error, "note home setting failed to save");
            }
            saved
        });
        if let Err(error) = &reply {
            tracing::error!(%error, "note home setting failed to save");
        }
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                if result.is_err() {
                    crate::application::toasts::localized_error(
                        i18n::t_resolved("Couldn't save this setting.", cx),
                        cx,
                    );
                }
                this.load(cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn calendar_row(
        &self,
        calendar: &Calendar,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let colors = theme(window);
        let detail =
            (!calendar.active).then(|| i18n::t_resolved("Disabled or removed calendar", cx));
        controls::setting_row(
            SharedString::from(calendar.name.to_string()),
            detail.map(|detail| detail.text.into()),
            true,
            self.picker(
                Menu::Calendar(calendar.id.clone()),
                calendar.name.to_string(),
                calendar.home,
                Some("Same as account"),
                window,
                cx,
            ),
            &colors,
        )
        .when_some(detail, |row, detail| row.a11y_language(detail.locale))
    }

    fn home_label(home: Option<Home>, unset: &'static str, cx: &gpui::App) -> i18n::LocalizedText {
        i18n::t_resolved(
            match home {
                None => unset,
                Some(Home::Personal) => "Personal",
                Some(Home::Device) => device_name(),
            },
            cx,
        )
    }

    fn picker(
        &self,
        menu: Menu,
        name: impl Into<SharedString>,
        current: Option<Home>,
        unset: Option<&'static str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = theme(window);
        let id: SharedString = match &menu {
            Menu::Default => "note-home-default".into(),
            Menu::Account(key) => format!("note-home-account-{key}").into(),
            Menu::Calendar(id) => format!("note-home-calendar-{id}").into(),
            Menu::Folder(path) => format!("note-home-folder-{path}").into(),
        };
        let open = self.menu.as_ref() == Some(&menu);
        let device_allowed = account::is_pro(cx) || current == Some(Home::Device);
        let options = unset
            .map(|_| None)
            .into_iter()
            .chain([Some(Home::Personal), Some(Home::Device)])
            .filter(move |home| device_allowed || *home != Some(Home::Device));
        let toggle = menu.clone();
        let label = Self::home_label(current, unset.unwrap_or_default(), cx);
        let options_height = open.then(|| controls::options_height(options.clone().count()));
        div()
            .relative()
            .w(px(controls::CONTROL_WIDTH))
            .child(
                controls::select_trigger(id.clone(), Some(label.text.into()), "", true, &colors)
                    .aria_label(name)
                    .aria_expanded(open)
                    .a11y_language(label.locale)
                    .a11y_press_when_uncovered()
                    .when(open, |view| view.opacity(0.))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.menu = if this.menu.as_ref() == Some(&toggle) {
                            None
                        } else {
                            Some(toggle.clone())
                        };
                        cx.notify();
                    })),
            )
            .child(controls::connected_dropdown(
                SharedString::from(format!("{id}-menu")),
                options_height,
                |connection, close, cx| {
                    let options = options
                        .enumerate()
                        .map(|(index, home)| {
                            let menu = menu.clone();
                            let label = Self::home_label(home, unset.unwrap_or_default(), cx);
                            controls::menu_item(
                                SharedString::from(format!("{id}-{index}")),
                                label.text,
                                None,
                                home == current,
                                &colors,
                            )
                            .a11y_language(label.locale)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.choose(menu.clone(), home, cx)
                            }))
                            .into_any_element()
                        })
                        .collect();
                    let value = controls::select_value(Some(label.text.into()), "", &colors);
                    controls::connected_panel(connection, value, None, &colors, close).child(
                        controls::options_list("note-home-options", options, &colors, cx),
                    )
                },
                None,
                |this: &mut Self| this.menu = None,
                window,
                cx,
            ))
    }
}

impl Render for NoteHomesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let error = self.error.as_ref().map(|error| {
            let (text, locale) = i18n::message_resolved(error, cx);
            controls::description(text, &colors).a11y_language(locale)
        });
        let Some(settings) = self.settings.clone() else {
            return div().children(error);
        };
        if !account::is_pro(cx) && !settings.keeps_device() {
            return div();
        }
        let device = i18n::t(this_device(), cx);
        let (description, description_locale) = if account::is_pro(cx) {
            i18n::tf_resolved(
                "Personal notes sync to your devices, end-to-end encrypted, while sync is on. Notes kept only on {device} aren't synced or backed up, though AI, transcription and integrations you've turned on still use them. Changing these doesn't move existing notes.",
                &[("device", device)],
                cx,
            )
        } else {
            i18n::tf_resolved(
                "Your plan doesn't include sync. Notes kept only on {device} aren't synced or backed up. You can set new notes back to Personal; this doesn't turn on sync or move existing notes.",
                &[("device", device)],
                cx,
            )
        };
        let new_notes = i18n::t_resolved("New notes", cx);
        let folders = i18n::t_resolved("Folders", cx);
        div()
            .debug_selector(|| "note-homes".into())
            .flex()
            .flex_col()
            .gap_4()
            .child(controls::section_title(i18n::t_resolved(
                "Where notes are kept",
                cx,
            )))
            .child(controls::description(description, &colors).a11y_language(description_locale))
            .child(
                controls::setting_row(
                    new_notes.text,
                    Some(i18n::t_shared(
                        "Notes and recordings you start yourself.",
                        cx,
                    )),
                    true,
                    self.picker(
                        Menu::Default,
                        new_notes.text,
                        Some(settings.default),
                        None,
                        window,
                        cx,
                    ),
                    &colors,
                )
                .a11y_language(new_notes.locale),
            )
            .children(settings.accounts.iter().map(|account| {
                let provider = i18n::t_resolved(
                    match account.provider.as_ref() {
                        "google" => "Meetings from Google Calendar",
                        "outlook" => "Meetings from Outlook",
                        "apple" => "Meetings from Apple Calendar",
                        _ => "Meetings from this calendar",
                    },
                    cx,
                );
                let calendars = settings
                    .calendars
                    .iter()
                    .filter(|calendar| calendar.account == account.key)
                    .map(|calendar| self.calendar_row(calendar, window, cx))
                    .collect::<Vec<_>>();
                div()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        controls::setting_row(
                            SharedString::from(account.label.to_string()),
                            Some(provider.text.into()),
                            true,
                            self.picker(
                                Menu::Account(account.key.clone()),
                                account.label.to_string(),
                                account.home,
                                Some("Same as new notes"),
                                window,
                                cx,
                            ),
                            &colors,
                        )
                        .a11y_language(provider.locale),
                    )
                    .when(!calendars.is_empty(), |view| {
                        view.child(controls::nested(&colors).children(calendars))
                    })
            }))
            .children(
                settings
                    .calendars
                    .iter()
                    .filter(|calendar| {
                        !settings
                            .accounts
                            .iter()
                            .any(|account| account.key == calendar.account)
                    })
                    .map(|calendar| self.calendar_row(calendar, window, cx))
                    .collect::<Vec<_>>(),
            )
            .when(!settings.folders.is_empty(), |view| {
                let open = self.folders_open;
                view.child(controls::disclosure_section(
                    controls::disclosure(
                        "note-home-folders",
                        folders.text,
                        open,
                        &colors,
                        cx.listener(|this, _, _, cx| {
                            this.folders_open = !this.folders_open;
                            cx.notify();
                        }),
                    )
                    .a11y_language(folders.locale)
                    .into_any_element(),
                    open.then(|| {
                        let detail = i18n::t_resolved(
                            "Notes you create inside a folder or its subfolders.",
                            cx,
                        );
                        div()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .child(
                                controls::description(detail.text, &colors)
                                    .a11y_language(detail.locale),
                            )
                            .children(settings.folders.iter().map(|folder| {
                                controls::setting_row(
                                    SharedString::from(folder.path.to_string()),
                                    None,
                                    true,
                                    self.picker(
                                        Menu::Folder(folder.path.clone()),
                                        folder.path.to_string(),
                                        folder.home,
                                        Some(if folder.path.contains('/') {
                                            "Same as parent folder"
                                        } else {
                                            "Not set"
                                        }),
                                        window,
                                        cx,
                                    ),
                                    &colors,
                                )
                            }))
                    }),
                ))
            })
            .children(error)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::{test_support::block_until, ui::a11y::TestA11yWindow};

    #[test]
    fn calendar_accounts_list_once_with_their_rule() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let sql = |query: &'static str| -> Vec<Value> {
            futures::executor::block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(query.into(), vec![])
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        sql(
            "INSERT INTO calendars (id, provider, connection_id, source, enabled) VALUES
               ('work', 'google', 'conn-1', 'work@example.com', 1),
               ('team', 'google', 'conn-1', 'work@example.com', 1),
               ('family', 'apple', 'apple', 'iCloud', 1),
               ('off', 'outlook', 'conn-2', '', 0)",
        );
        sql(r#"INSERT INTO app_settings (id, value_json) VALUES
               ('calendar_connection_owner:google:conn-1',
                '{"account_id":"a","provider":"google","connection_id":"conn-1","account_identity":"ada@example.com"}')"#);
        sql(
            "INSERT INTO note_home_rules (id, match_kind, match_value, home_workspace_id)
               VALUES ('rule', 'calendar_account', 'apple:iCloud', 'device-home')",
        );

        assert_eq!(
            sql(ACCOUNTS_SQL),
            [
                json!({"account": "google:conn-1", "provider": "google",
                       "label": "ada@example.com", "home": null}),
                json!({"account": "apple:iCloud", "provider": "apple",
                       "label": "iCloud", "home": "device-home"}),
            ]
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn rules_stay_listed_after_their_calendar_is_disabled_or_removed() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let sql = |query: &'static str| -> Vec<Value> {
            futures::executor::block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(query.into(), vec![])
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        sql(
            "INSERT INTO calendars (id, provider, connection_id, source, enabled, deleted_at) VALUES
               ('work', 'google', 'conn-1', '', 1, NULL),
               ('family', 'apple', 'apple', 'iCloud', 0, NULL),
               ('team', 'google', 'conn-2', '', 1, '2026-12-01T00:00:00Z'),
               ('sales', 'outlook', 'conn-3', 'sales@example.com', 0, NULL)",
        );
        sql(r#"INSERT INTO app_settings (id, value_json) VALUES
               ('calendar_connection_owner:google:conn-2',
                '{"account_id":"a","provider":"google","connection_id":"conn-2","account_identity":"ada@example.com"}')"#);
        sql(
            "INSERT INTO note_home_rules (id, match_kind, match_value, home_workspace_id) VALUES
               ('a', 'calendar_account', 'apple:iCloud', 'device-home'),
               ('b', 'calendar_account', 'google:conn-2', 'device-home'),
               ('c', 'calendar_account', 'outlook:conn-9', 'device-home'),
               ('d', 'calendar_account', 'outlook:conn-3', 'device-home')",
        );

        assert_eq!(
            sql(ACCOUNTS_SQL)
                .iter()
                .map(|row| (
                    row["account"].clone(),
                    row["label"].clone(),
                    row["home"].clone()
                ))
                .collect::<Vec<_>>(),
            [
                (
                    json!("google:conn-2"),
                    json!("ada@example.com"),
                    json!("device-home")
                ),
                (json!("google:conn-1"), json!("google"), json!(null)),
                (json!("apple:iCloud"), json!("iCloud"), json!("device-home")),
                (
                    json!("outlook:conn-9"),
                    json!("outlook:conn-9"),
                    json!("device-home")
                ),
                (
                    json!("outlook:conn-3"),
                    json!("sales@example.com"),
                    json!("device-home")
                ),
            ]
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn rapid_choices_end_on_the_last_one_saved() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let view_runtime = runtime.clone();
        let window = TestA11yWindow::open(
            gpui::size(px(800.), px(600.)),
            |cx| cx.set_global(i18n::LocaleState::new("en")),
            move |_, cx| NoteHomesView::new(view_runtime, cx),
        );
        block_until("the settings", || {
            window.update_view(|view, _, _| view.settings.is_some())
        });

        window.update_view(|view, _, cx| {
            for home in [Home::Device, Home::Personal, Home::Device] {
                view.choose(Menu::Default, Some(home), cx);
            }
        });

        block_until("the last choice", || {
            window.update_view(|view, _, _| {
                view.settings.as_ref().map(|settings| settings.default) == Some(Home::Device)
            })
        });
        let saved = futures::executor::block_on(
            runtime
                .submit(|services| async move {
                    let mut conn = services.db.pool().acquire().await.map_err(failure)?;
                    anlg_db_app::resolve_note_home(&mut conn, Default::default())
                        .await
                        .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let device =
            window.update_view(|view, _, _| view.settings.as_ref().unwrap().device.clone());
        assert_eq!(saved, device.as_ref());
        assert_eq!(window.update_view(|view, _, _| view.error.clone()), None);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn pressing_a_covered_picker_never_picks_from_the_menu_over_it() {
        use gpui::Role;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        futures::executor::block_on(
            runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO calendars (id, provider, connection_id, source, name, enabled) VALUES
                               ('work', 'google', 'conn-1', 'Mail', 'Work', 1),
                               ('team', 'google', 'conn-1', 'Mail', 'Team', 1)"
                                .into(),
                            vec![],
                        )
                        .await
                        .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let view_runtime = runtime.clone();
        let window = TestA11yWindow::open(
            gpui::size(px(800.), px(900.)),
            |cx| {
                cx.set_global(i18n::LocaleState::new("en"));
                cx.set_global(account::Account {
                    user: Some(account::User {
                        id: "user".into(),
                        email: None,
                        created_at: None,
                    }),
                    claims: Some(account::Claims {
                        entitlements: vec!["hyprnote_pro".into()],
                        ..account::Claims::default()
                    }),
                    ..account::Account::default()
                });
            },
            move |_, cx| NoteHomesView::new(view_runtime, cx),
        );
        block_until("the settings", || {
            window.update_view(|view, _, _| view.settings.is_some())
        });
        let loaded = window.update_view(|view, _, _| view.settings.clone());

        window.press(window.draw_tree().find(Role::ComboBox, "Mail").id);
        let tree = window.draw_tree();
        let covered = tree.find(Role::ComboBox, "Team");
        let at = covered.raw().bounds().unwrap();
        let (x, y) = ((at.x0 + at.x1) / 2., (at.y0 + at.y1) / 2.);
        assert!(
            tree.root()
                .items(Role::ListBoxOption)
                .iter()
                .filter_map(|option| option.raw().bounds())
                .any(|b| b.x0 < x && x < b.x1 && b.y0 < y && y < b.y1),
            "{}",
            tree.outline()
        );
        window.press(covered.id);
        window.update_view(|view, _, cx| {
            assert_eq!(
                view.menu,
                Some(Menu::Account("google:conn-1".into())),
                "the open menu took the press"
            );
            view.menu = None;
            cx.notify();
        });
        window.press(window.draw_tree().find(Role::ComboBox, "Team").id);
        window.update_view(|view, _, _| {
            assert_eq!(view.menu, Some(Menu::Calendar("team".into())));
            assert_eq!(view.settings, loaded);
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn calendar_rules_stay_listed_after_their_calendar_is_disabled_or_removed() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let sql = |query: &'static str| -> Vec<Value> {
            futures::executor::block_on(
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(query.into(), vec![])
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        sql(
            "INSERT INTO calendars (id, provider, connection_id, source, name, enabled, deleted_at) VALUES
               ('work', 'google', 'conn-1', '', 'Work', 1, NULL),
               ('standups', 'google', 'conn-1', '', 'Standups', 0, NULL),
               ('family', 'apple', 'apple', 'iCloud', 'Family', 1, '2026-12-01T00:00:00Z'),
               ('quiet', 'google', 'conn-1', '', 'Quiet', 0, NULL)",
        );
        sql(
            "INSERT INTO note_home_rules (id, match_kind, match_value, home_workspace_id) VALUES
               ('c', 'calendar', 'standups', 'device-home'),
               ('d', 'calendar', 'family', 'device-home'),
               ('e', 'calendar', 'gone', 'device-home')",
        );

        assert_eq!(
            sql(CALENDARS_SQL),
            [
                json!({"id": "family", "account": "apple:iCloud", "name": "Family",
                       "home": "device-home", "active": 0}),
                json!({"id": "standups", "account": "google:conn-1", "name": "Standups",
                       "home": "device-home", "active": 0}),
                json!({"id": "work", "account": "google:conn-1", "name": "Work",
                       "home": null, "active": 1}),
                json!({"id": "gone", "account": "", "name": "gone",
                       "home": "device-home", "active": 0}),
            ]
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }
}
