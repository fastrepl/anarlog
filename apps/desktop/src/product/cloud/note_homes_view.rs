use std::sync::Arc;

use desktop_runtime::{RuntimeHandle, ServiceError};
use gpui::{Context, Render, SharedString, Task, Window, div, prelude::*, px};

use crate::{
    i18n,
    product::{account, controls},
    ui::theme::theme,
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
struct Settings {
    personal: Arc<str>,
    device: Arc<str>,
    default: Home,
    accounts: Vec<Account>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Menu {
    Default,
    Account(Arc<str>),
}

pub struct NoteHomesView {
    runtime: RuntimeHandle,
    settings: Option<Settings>,
    menu: Option<Menu>,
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
                personal: personal.clone(),
                device: device.clone(),
            })
        });
        self._load = Some(cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(settings) => this.settings = Some(settings),
                    Err(error) => {
                        tracing::error!(%error, "note home settings failed to load");
                        this.error =
                            Some(i18n::t_shared("Couldn't load where notes are kept.", cx));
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
                this.error = result
                    .is_err()
                    .then(|| i18n::t_shared("Couldn't save this setting.", cx));
                this.load(cx);
            });
        })
        .detach();
        cx.notify();
    }

    fn home_label(home: Option<Home>, cx: &gpui::App) -> SharedString {
        match home {
            None => i18n::t_shared("Same as new notes", cx),
            Some(Home::Personal) => i18n::t_shared("Personal", cx),
            Some(Home::Device) => i18n::t_shared(device_name(), cx),
        }
    }

    fn picker(
        &self,
        menu: Menu,
        current: Option<Home>,
        inherit: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let colors = theme(window);
        let id: SharedString = match &menu {
            Menu::Default => "note-home-default".into(),
            Menu::Account(key) => format!("note-home-account-{key}").into(),
        };
        let open = self.menu.as_ref() == Some(&menu);
        let device_allowed = account::is_pro(cx) || current == Some(Home::Device);
        let options = inherit
            .then_some(None)
            .into_iter()
            .chain([Some(Home::Personal), Some(Home::Device)])
            .filter(move |home| device_allowed || *home != Some(Home::Device));
        let toggle = menu.clone();
        div()
            .relative()
            .w(px(controls::CONTROL_WIDTH))
            .child(
                controls::select_trigger(
                    id.clone(),
                    Some(Self::home_label(current, cx)),
                    "",
                    true,
                    &colors,
                )
                .aria_expanded(open)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.menu = if this.menu.as_ref() == Some(&toggle) {
                        None
                    } else {
                        Some(toggle.clone())
                    };
                    cx.notify();
                })),
            )
            .child(controls::dropdown(
                SharedString::from(format!("{id}-menu")),
                open.then(|| {
                    controls::menu_panel(&colors).children(options.enumerate().map(
                        |(index, home)| {
                            let menu = menu.clone();
                            controls::menu_item(
                                SharedString::from(format!("{id}-{index}")),
                                Self::home_label(home, cx),
                                None,
                                home == current,
                                &colors,
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| this.choose(menu.clone(), home, cx),
                            ))
                        },
                    ))
                }),
                false,
                |this: &mut Self| this.menu = None,
                window,
                cx,
            ))
    }
}

impl Render for NoteHomesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let Some(settings) = self.settings.clone() else {
            return div().children(
                self.error
                    .clone()
                    .map(|error| controls::description(error, &colors)),
            );
        };
        let keeps_device = settings.default == Home::Device
            || settings
                .accounts
                .iter()
                .any(|account| account.home == Some(Home::Device));
        if !account::is_pro(cx) && !keeps_device {
            return div();
        }
        let device = i18n::t(this_device(), cx);
        let description = if account::is_pro(cx) {
            i18n::tf(
                "Personal notes sync to your devices, end-to-end encrypted, while sync is on. Notes kept only on {device} aren't synced or backed up, though AI, transcription and integrations you've turned on still use them. Changing these doesn't move existing notes.",
                &[("device", device)],
                cx,
            )
        } else {
            i18n::tf(
                "Your plan doesn't include sync. Notes kept only on {device} aren't synced or backed up. You can set new notes back to Personal; this doesn't turn on sync or move existing notes.",
                &[("device", device)],
                cx,
            )
        };
        div()
            .debug_selector(|| "note-homes".into())
            .flex()
            .flex_col()
            .gap_4()
            .child(controls::section_title(i18n::t("Where notes are kept", cx)))
            .child(controls::description(description, &colors))
            .child(controls::setting_row(
                i18n::t("New notes", cx),
                Some(i18n::t_shared(
                    "Notes and recordings you start yourself.",
                    cx,
                )),
                true,
                self.picker(Menu::Default, Some(settings.default), false, window, cx),
                &colors,
            ))
            .children(settings.accounts.iter().map(|account| {
                let provider: SharedString = match account.provider.as_ref() {
                    "google" => i18n::t_shared("Meetings from Google Calendar", cx),
                    "outlook" => i18n::t_shared("Meetings from Outlook", cx),
                    "apple" => i18n::t_shared("Meetings from Apple Calendar", cx),
                    _ => i18n::t_shared("Meetings from this calendar", cx),
                };
                controls::setting_row(
                    SharedString::from(account.label.to_string()),
                    Some(provider),
                    true,
                    self.picker(
                        Menu::Account(account.key.clone()),
                        account.home,
                        true,
                        window,
                        cx,
                    ),
                    &colors,
                )
            }))
            .children(
                self.error
                    .clone()
                    .map(|error| controls::description(error, &colors)),
            )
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
}
