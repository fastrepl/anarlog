use gpui::{AnyElement, Context, KeyDownEvent, SharedString, Task, Window, div, prelude::*, px};

use super::{MenuAction, MenuItem, NoteView, Theme, icon};
use crate::{
    application::toasts,
    i18n,
    meeting::live::SessionMode,
    product::{account, cloud::cloud_api::CloudApi},
    ui::a11y::Accessible,
    workspace::resource_list as list,
};

pub(super) const HOME_SQL: &str = "(SELECT CASE
       WHEN EXISTS(SELECT 1 FROM note_home_moves
             WHERE session_id = sessions.id AND phase = 'attachments') THEN 'moving'
       ELSE CASE sessions.workspace_id
       WHEN (SELECT json_extract(value_json, '$') FROM app_settings
             WHERE id = 'device_home_workspace_id') THEN 'device'
       WHEN (SELECT json_extract(value_json, '$.workspace_id') FROM app_settings
             WHERE id = 'cloudsync_workspace_binding') THEN 'personal'
       ELSE '' END END
     FROM sessions WHERE sessions.id = s.id) AS home";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Home {
    #[default]
    Other,
    Personal,
    Device,
    Moving,
}

impl Home {
    pub(super) fn parse(value: Option<&str>) -> Self {
        match value {
            Some("personal") => Self::Personal,
            Some("device") => Self::Device,
            Some("moving") => Self::Moving,
            _ => Self::Other,
        }
    }
}

#[derive(Default)]
pub(super) struct HomeState {
    confirm: Option<i64>,
    moving: Option<Task<()>>,
}

pub(super) fn device_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "This Mac"
    } else if cfg!(target_os = "windows") {
        "This PC"
    } else {
        "This computer"
    }
}

fn keep_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "Keep on this Mac"
    } else if cfg!(target_os = "windows") {
        "Keep on this PC"
    } else {
        "Keep on this computer"
    }
}

fn moving_label() -> &'static str {
    if cfg!(target_os = "macos") {
        "Moving to this Mac"
    } else if cfg!(target_os = "windows") {
        "Moving to this PC"
    } else {
        "Moving to this computer"
    }
}

const DEVICE_DESCRIPTION: &str = "Not synced to your other devices or backed up.";

const NOT_ON_THIS_DEVICE: &str =
    "Some of this note's recordings or files aren't on this device, so it stays in Personal.";

impl NoteView {
    fn shows_home(&self, cx: &gpui::App) -> bool {
        let account = account::current(cx);
        match self.details.home {
            Home::Device | Home::Moving => account.signed_in(),
            Home::Personal => account.is_pro(account::now()),
            Home::Other => false,
        }
    }

    pub(super) fn home_menu_item(&self, cx: &gpui::App) -> Option<MenuItem> {
        if !self.shows_home(cx) {
            return None;
        }
        let busy = self.home.moving.is_some() || self.mode != SessionMode::Inactive;
        Some(
            match self.details.home {
                Home::Device => MenuItem::new(
                    MenuAction::Home,
                    "catalog/CloudIcon.svg",
                    i18n::t("Move to Personal", cx),
                ),
                Home::Moving => MenuItem::new(
                    MenuAction::Home,
                    "catalog/CloudIcon.svg",
                    i18n::t("Keep in Personal", cx),
                ),
                _ => MenuItem::new(
                    MenuAction::Home,
                    "product/CloudOffIcon.svg",
                    i18n::t(keep_label(), cx),
                ),
            }
            .disabled(busy),
        )
    }

    pub(super) fn choose_home(&mut self, cx: &mut Context<Self>) {
        match self.details.home {
            Home::Personal => self.preview_home_move(cx),
            Home::Device => self.move_home(Home::Personal, cx),
            Home::Moving => self.cancel_home_move(cx),
            Home::Other => {}
        }
    }

    fn preview_home_move(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.current.as_ref().map(|s| s.summary.id.clone()) else {
            return;
        };
        let reply = self.runtime.submit(move |services| async move {
            let mut conn = services.db.pool().acquire().await.map_err(failure)?;
            anlg_db_app::preview_session_home_move(&mut conn, &session.0)
                .await
                .map_err(failure)
        });
        self.home.moving = Some(cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                this.home.moving = None;
                match result {
                    Ok(preview) if preview.shared => toasts::localized_error(
                        i18n::t_resolved("Stop sharing this note first.", cx),
                        cx,
                    ),
                    Ok(preview) if preview.not_on_this_device => {
                        toasts::localized_error(i18n::t_resolved(NOT_ON_THIS_DEVICE, cx), cx)
                    }
                    Ok(preview) => this.home.confirm = Some(preview.backed_up_attachments),
                    Err(error) => {
                        tracing::error!(%error, "note home preview failed");
                        toasts::localized_error(
                            i18n::t_resolved("Couldn't move this note.", cx),
                            cx,
                        )
                    }
                }
                cx.notify();
            });
        }));
    }

    fn close_home_confirm(&mut self, cx: &mut Context<Self>) {
        self.home.confirm = None;
        cx.notify();
    }

    fn move_home(&mut self, target: Home, cx: &mut Context<Self>) {
        let clean_up_remote = target != Home::Device || self.home.confirm.take().unwrap_or(0) > 0;
        let Some(session) = self.current.as_ref().map(|s| s.summary.id.clone()) else {
            return;
        };
        if self.home.moving.is_some() {
            return;
        }
        let reply = self.runtime.submit(move |services| async move {
            let pool = services.db.pool();
            let kind = match target {
                Home::Device => anlg_db_app::NoteHomeKind::Device,
                _ => anlg_db_app::NoteHomeKind::Personal,
            };
            let home = home_workspace(pool, kind).await?;
            match anlg_db_app::begin_session_home_move(pool, &session.0, &home, clean_up_remote)
                .await
            {
                Ok(moved) => Ok(Ok(moved)),
                Err(anlg_db_app::NoteHomeError::AttachmentBackups) if !clean_up_remote => {
                    Ok(Err(None))
                }
                Err(anlg_db_app::NoteHomeError::AttachmentBackups) => Ok(Err(Some(
                    "Remove this note's attachments from cloud backup first.",
                ))),
                Err(anlg_db_app::NoteHomeError::Shared) => {
                    Ok(Err(Some("Stop sharing this note first.")))
                }
                Err(anlg_db_app::NoteHomeError::NotOnThisDevice) => {
                    Ok(Err(Some(NOT_ON_THIS_DEVICE)))
                }
                Err(error) => Err(failure(error)),
            }
        });
        self.home.moving = Some(cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| {
                this.home.moving = None;
                match result {
                    Ok(Ok(anlg_db_app::HomeMove::Moved)) => toasts::localized_success(
                        match target {
                            Home::Device => i18n::t_resolved(DEVICE_DESCRIPTION, cx),
                            _ => i18n::t_resolved("Moved to Personal.", cx),
                        },
                        cx,
                    ),
                    Ok(Ok(anlg_db_app::HomeMove::Pending)) => toasts::localized_success(
                        i18n::t_resolved(
                            "Deleting its files from cloud backup. The note moves once that's done.",
                            cx,
                        ),
                        cx,
                    ),
                    Ok(Err(None)) => this.preview_home_move(cx),
                    Ok(Err(Some(refusal))) => {
                        toasts::localized_error(i18n::t_resolved(refusal, cx), cx)
                    }
                    Err(error) => {
                        tracing::error!(%error, "note home move failed");
                        toasts::localized_error(
                            i18n::t_resolved("Couldn't move this note.", cx),
                            cx,
                        )
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn cancel_home_move(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.current.as_ref().map(|s| s.summary.id.clone()) else {
            return;
        };
        let reply = self.runtime.submit(move |services| async move {
            let pool = services.db.pool();
            let personal = home_workspace(pool, anlg_db_app::NoteHomeKind::Personal).await?;
            let restoring: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM note_home_backups_off WHERE session_id = ?",
            )
            .bind(&session.0)
            .fetch_one(pool)
            .await
            .map_err(failure)?;
            anlg_db_app::begin_session_home_move(pool, &session.0, &personal, true)
                .await
                .map_err(failure)?;
            Ok(restoring)
        });
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            let _ = this.update(cx, |_, cx| match result {
                Ok(0) => toasts::localized_success(
                    i18n::t_resolved("This note stays in Personal.", cx),
                    cx,
                ),
                Ok(_) => toasts::localized_success(
                    i18n::t_resolved(
                        "This note stays in Personal. Backup is back on for its files, and any already deleted upload again.",
                        cx,
                    ),
                    cx,
                ),
                Err(error) => {
                    tracing::error!(%error, "note home move cancel failed");
                    toasts::localized_error(
                        i18n::t_resolved("Couldn't move this note.", cx),
                        cx,
                    )
                }
            });
        })
        .detach();
    }

    pub(super) fn home_chip(&self, colors: Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.shows_home(cx) {
            return None;
        }
        let (label, tooltip) = match self.details.home {
            Home::Device => (device_name(), DEVICE_DESCRIPTION),
            Home::Moving => (
                moving_label(),
                "Waiting for its files to leave cloud backup.",
            ),
            Home::Personal | Home::Other => return None,
        };
        let label: SharedString = i18n::t(label, cx).into();
        let tooltip = i18n::t(tooltip, cx);
        Some(
            div()
                .id("note-home")
                .debug_selector(|| "note-home".into())
                .a11y_button(label.clone())
                .flex()
                .items_center()
                .gap_1()
                .cursor_pointer()
                .hover(|s| s.text_color(colors.foreground))
                .tooltip(crate::ui::components::tooltip(tooltip))
                .on_click(cx.listener(|this, _, window, cx| this.open_menu(window, cx)))
                .a11y_run_when_uncovered(cx, |this, window, cx| this.open_menu(window, cx))
                .child(icon(
                    "product/CloudOffIcon.svg",
                    14.,
                    colors.muted_foreground,
                ))
                .child(label)
                .into_any_element(),
        )
    }

    pub(super) fn is_choosing_home(&self) -> bool {
        self.home.confirm.is_some() || self.home.moving.is_some()
    }

    pub(super) fn home_dialog(
        &self,
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let backed_up = self.home.confirm?;
        let title = i18n::t(
            if cfg!(target_os = "macos") {
                "Keep this note only on this Mac?"
            } else if cfg!(target_os = "windows") {
                "Keep this note only on this PC?"
            } else {
                "Keep this note only on this computer?"
            },
            cx,
        );
        let body = i18n::t(
            if backed_up > 0 {
                "Its recordings and files are deleted from cloud backup first, which can't be undone. The copies on this device stay, and the note moves once that's done. It then stops syncing and is removed from your other devices. Earlier encrypted copies can stay in sync history for a while. AI, transcription and integrations you've turned on still use it."
            } else {
                "It stops syncing and is removed from your other devices. Earlier encrypted copies can stay in sync history for a while. AI, transcription and integrations you've turned on still use it."
            },
            cx,
        );
        let cloud_api = cx
            .try_global::<CloudApi>()
            .is_some_and(CloudApi::may_have_copies)
            .then(|| {
                i18n::t(
                    "If Cloud API is on, a copy it already made can stay on Anarlog's server until you delete the note or turn off Cloud API.",
                    cx,
                )
            });
        let dialog = list::glass_dialog(colors)
            .bg(colors.card)
            .debug_selector(|| "note-home-confirm".into())
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.close_home_confirm(cx);
                    cx.stop_propagation();
                }
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_home_confirm(cx)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_center()
                            .text_size(px(13.))
                            .line_height(px(20.))
                            .font(crate::ui::theme::heading_font())
                            .child(title),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_center()
                            .text_size(px(13.))
                            .line_height(px(17.7))
                            .text_color(colors.muted_foreground)
                            .child(body),
                    )
                    .children(cloud_api.map(|text| {
                        div()
                            .w_full()
                            .text_center()
                            .text_size(px(13.))
                            .line_height(px(17.7))
                            .text_color(colors.muted_foreground)
                            .child(text)
                    })),
            )
            .child(
                div()
                    .grid()
                    .grid_cols(2)
                    .gap_2()
                    .child(
                        list::dialog_button("dialog-cancel", i18n::t("Cancel", cx), false, colors)
                            .on_click(cx.listener(|this, _, _, cx| this.close_home_confirm(cx))),
                    )
                    .child(
                        list::dialog_button(
                            "dialog-confirm",
                            i18n::t(keep_label(), cx),
                            false,
                            colors,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.move_home(Home::Device, cx))),
                    ),
            );
        Some(list::modal(window, dialog.into_any_element()))
    }
}

async fn home_workspace(
    pool: &sqlx::SqlitePool,
    kind: anlg_db_app::NoteHomeKind,
) -> Result<String, desktop_runtime::ServiceError> {
    let mut conn = pool.acquire().await.map_err(failure)?;
    anlg_db_app::list_note_homes(&mut conn)
        .await
        .map_err(failure)?
        .into_iter()
        .find(|home| home.kind == kind)
        .map(|home| home.workspace_id)
        .ok_or_else(|| failure(anlg_db_app::NoteHomeError::UnknownHome))
}

fn failure(error: impl ToString) -> desktop_runtime::ServiceError {
    desktop_runtime::ServiceError::Failed(error.to_string().into())
}

#[cfg(test)]
mod tests {
    use desktop_runtime::{RuntimeHandle, SessionId};
    use serde_json::json;

    use super::*;
    use crate::{
        contracts::{EditorInit, LaneContext},
        editor::EditorPane,
        test_support::block_until,
        ui::a11y::TestA11yWindow,
    };

    fn account(pro: bool) -> account::Account {
        account::Account {
            user: Some(account::User {
                id: "user-1".into(),
                email: Some("owner@example.com".into()),
                created_at: None,
            }),
            claims: pro.then(|| account::Claims {
                entitlements: vec!["hyprnote_pro".into()],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn sql(runtime: &RuntimeHandle, query: &'static str, params: Vec<serde_json::Value>) {
        futures::executor::block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(query.into(), params)
                        .await
                        .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
    }

    fn workspace_of(runtime: &RuntimeHandle, session: &str) -> (String, String) {
        let session = session.to_owned();
        let rows = futures::executor::block_on(
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute(
                            "SELECT workspace_id,
                               (SELECT json_extract(value_json, '$') FROM app_settings
                                WHERE id = 'device_home_workspace_id') AS device
                             FROM sessions WHERE id = ?"
                                .into(),
                            vec![json!(session)],
                        )
                        .await
                        .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let text = |key: &str| rows[0][key].as_str().unwrap_or_default().to_owned();
        (text("workspace_id"), text("device"))
    }

    fn start(directory: &tempfile::TempDir, title: &str) -> (RuntimeHandle, SessionId) {
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let open =
            futures::executor::block_on(runtime.create_note(title.into()).unwrap().receive())
                .unwrap();
        (runtime, open.summary.id)
    }

    fn open(runtime: &RuntimeHandle, session: &SessionId, pro: bool) -> TestA11yWindow<NoteView> {
        let view_runtime = runtime.clone();
        let window = TestA11yWindow::open(
            gpui::size(px(800.), px(600.)),
            move |cx| {
                cx.set_global(i18n::LocaleState::new("en"));
                account::set(account(pro), cx);
            },
            move |window, cx| NoteView::new(view_runtime, window, cx),
        );
        let session = session.clone();
        window.update_view(|note, _, cx| note.open(session, cx));
        window
    }

    fn settle(window: &TestA11yWindow<NoteView>, home: Home) {
        block_until("the note's home", || {
            window.draw_tree();
            window.update_view(|note, _, _| note.details.home == home)
        });
    }

    fn home_item(window: &TestA11yWindow<NoteView>) -> Option<(&'static str, bool)> {
        window.update_view(|note, _, cx| {
            note.home_menu_item(cx)
                .map(|item| (item.label, item.disabled))
        })
    }

    fn has_chip(window: &TestA11yWindow<NoteView>, label: &str) -> bool {
        window
            .draw_tree()
            .try_find(gpui::Role::Button, label)
            .is_some()
    }

    fn set_pro(window: &TestA11yWindow<NoteView>, pro: bool) {
        window.app.update(|cx| account::set(account(pro), cx));
    }

    #[test]
    fn keeping_a_note_on_this_device_asks_first_and_moves_it() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, session) = start(&directory, "Therapy");
        let window = open(&runtime, &session, false);
        settle(&window, Home::Personal);
        assert_eq!(home_item(&window), None);

        set_pro(&window, true);
        assert_eq!(home_item(&window), Some((keep_label(), false)));
        assert!(!has_chip(&window, "Personal"));
        window.update_view(|note, window, cx| {
            let init = EditorInit {
                session_id: session.clone(),
                document: note.current.as_ref().unwrap().note.clone().unwrap(),
                return_focus: cx.focus_handle(),
            };
            let context = LaneContext {
                runtime: runtime.clone(),
            };
            let memo = cx.new(|cx| EditorPane::new(context, init, window, cx));
            note.set_content(&session, memo.into(), cx);
        });
        block_until("the note's text", || {
            window.draw_tree();
            window.update_view(|note, window, cx| note.tab_to_text(window, cx))
        });
        window.update_view(|note, window, cx| {
            note.choose_home(cx);
            assert!(!note.tab_to_text(window, cx));
        });
        let (before, device) = workspace_of(&runtime, &session.0);
        assert_ne!(before, device);
        block_until("the confirm", || {
            window.update_view(|note, _, _| note.home.confirm == Some(0))
        });
        assert!(
            !window.update_view(|note, window, cx| note.tab_to_text(window, cx)),
            "Tab does not reach the text behind the question"
        );

        window.update_view(|note, _, cx| note.move_home(Home::Device, cx));
        settle(&window, Home::Device);
        assert_eq!(workspace_of(&runtime, &session.0), (device.clone(), device));
        assert!(has_chip(&window, device_name()));
        assert_eq!(home_item(&window), Some(("Move to Personal", false)));

        set_pro(&window, false);
        assert_eq!(home_item(&window), Some(("Move to Personal", false)));
        window.update_view(|note, _, cx| note.choose_home(cx));
        settle(&window, Home::Personal);
        assert_eq!(workspace_of(&runtime, &session.0).0, before);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    fn back_up_audio(runtime: &RuntimeHandle, session: &SessionId, id: &'static str) {
        let personal = workspace_of(runtime, &session.0).0;
        sql(
            runtime,
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, sha256, size_bytes,
               cloud_sync_enabled, cloud_object_key
             ) VALUES (?, ?, ?, ?, 1, 1, 'objects/' || ?)",
            vec![
                json!(id),
                json!(personal),
                json!(session.0),
                json!("a".repeat(64)),
                json!(id),
            ],
        );
        sql(
            runtime,
            "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path)
             VALUES (?, ?, ? || '.wav')",
            vec![json!(id), json!(session.0), json!(id)],
        );
    }

    fn current(window: &TestA11yWindow<NoteView>) -> Option<SessionId> {
        window.update_view(|note, _, _| note.current.as_ref().map(|s| s.summary.id.clone()))
    }

    #[test]
    fn a_preview_started_on_one_note_never_confirms_on_the_next() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, first) = start(&directory, "Recording");
        back_up_audio(&runtime, &first, "audio");
        let second =
            futures::executor::block_on(runtime.create_note("Next".into()).unwrap().receive())
                .unwrap()
                .summary
                .id;
        let window = open(&runtime, &first, true);
        settle(&window, Home::Personal);

        window.update_view(|note, _, cx| {
            note.choose_home(cx);
            note.open(second.clone(), cx);
        });
        block_until("the next note", || {
            window.draw_tree();
            current(&window).as_ref() == Some(&second)
        });
        settle(&window, Home::Personal);
        assert_eq!(window.update_view(|note, _, _| note.home.confirm), None);
        assert!(window.update_view(|note, _, _| note.home.moving.is_none()));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn a_backup_added_after_the_check_asks_again_before_deleting_it() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, session) = start(&directory, "Recording");
        let personal = workspace_of(&runtime, &session.0).0;
        let window = open(&runtime, &session, true);
        settle(&window, Home::Personal);
        window.update_view(|note, _, cx| note.choose_home(cx));
        block_until("the confirm", || {
            window.update_view(|note, _, _| note.home.confirm == Some(0))
        });

        back_up_audio(&runtime, &session, "audio");
        window.update_view(|note, _, cx| note.move_home(Home::Device, cx));
        block_until("the updated confirm", || {
            window.draw_tree();
            window.update_view(|note, _, _| note.home.confirm == Some(1))
        });
        assert_eq!(workspace_of(&runtime, &session.0).0, personal);
        let backup = futures::executor::block_on(
            runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "SELECT cloud_sync_enabled,
                               (SELECT count(*) FROM attachment_transfer_jobs) AS jobs
                             FROM session_attachments WHERE id = 'audio'"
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
        assert_eq!(backup[0]["cloud_sync_enabled"], json!(1));
        assert_eq!(backup[0]["jobs"], json!(0));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn keeping_in_personal_after_the_move_finished_brings_the_note_back() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, session) = start(&directory, "Recording");
        let personal = workspace_of(&runtime, &session.0).0;
        back_up_audio(&runtime, &session, "audio");
        let window = open(&runtime, &session, true);
        settle(&window, Home::Personal);
        window.update_view(|note, _, cx| note.choose_home(cx));
        block_until("the confirm", || {
            window.update_view(|note, _, _| note.home.confirm == Some(1))
        });
        window.update_view(|note, _, cx| note.move_home(Home::Device, cx));
        settle(&window, Home::Moving);

        sql(
            &runtime,
            "UPDATE attachment_transfer_jobs SET phase = 'completed';
             UPDATE session_attachments SET cloud_object_key = '' WHERE id = 'audio'",
            vec![],
        );
        futures::executor::block_on(
            runtime
                .submit(|services| async move {
                    anlg_db_app::resume_session_home_moves(services.db.pool())
                        .await
                        .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let (moved, device) = workspace_of(&runtime, &session.0);
        assert_eq!(moved, device);

        window.update_view(|note, _, cx| note.cancel_home_move(cx));
        block_until("the note back in Personal", || {
            window.draw_tree();
            workspace_of(&runtime, &session.0).0 == personal
        });
        let backup = futures::executor::block_on(
            runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "SELECT cloud_sync_enabled FROM session_attachments WHERE id = 'audio'"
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
        assert_eq!(backup[0]["cloud_sync_enabled"], json!(1));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn a_backed_up_note_waits_for_its_cloud_copies_and_can_stay() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, session) = start(&directory, "Recording");
        let personal = workspace_of(&runtime, &session.0).0;
        sql(
            &runtime,
            "INSERT INTO session_attachments (
               id, workspace_id, session_id, sha256, size_bytes,
               cloud_sync_enabled, cloud_object_key
             ) VALUES ('audio', ?, ?, ?, 1, 1, 'objects/audio')",
            vec![json!(personal), json!(session.0), json!("a".repeat(64))],
        );
        sql(
            &runtime,
            "INSERT INTO attachment_local_state (attachment_id, session_id, relative_path)
             VALUES ('audio', ?, 'audio.wav')",
            vec![json!(session.0)],
        );
        let window = open(&runtime, &session, true);
        settle(&window, Home::Personal);

        window.update_view(|note, _, cx| note.choose_home(cx));
        block_until("the confirm", || {
            window.update_view(|note, _, _| note.home.confirm == Some(1))
        });
        window.update_view(|note, _, cx| note.move_home(Home::Device, cx));
        settle(&window, Home::Moving);
        assert_eq!(workspace_of(&runtime, &session.0).0, personal);
        assert_eq!(home_item(&window), Some(("Keep in Personal", false)));

        window.update_view(|note, _, cx| note.choose_home(cx));
        settle(&window, Home::Personal);
        assert_eq!(workspace_of(&runtime, &session.0).0, personal);
        let backup = futures::executor::block_on(
            runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "SELECT cloud_sync_enabled FROM session_attachments WHERE id = 'audio'"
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
        assert_eq!(backup[0]["cloud_sync_enabled"], json!(1));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }
}
