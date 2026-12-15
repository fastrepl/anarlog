//! The open note's conflict banner and version history act on the memo through these.

use std::sync::Arc;

use desktop_runtime::{DocumentSnapshot, ServiceError};
use gpui::{Context, Entity, Task, Window};

use super::{DocumentLifecycle, EditorPane, SyncState, normalize_stored_prosemirror, with_title};
use crate::editor::{
    document::Document,
    model::{EditorModel, Selection},
};

impl EditorPane {
    /// A save that lost to another revision of the note, once that revision has loaded.
    pub fn save_conflict(&self) -> bool {
        self.conflict_external().is_some()
    }

    /// The conflict banner's "Keep this version": saves the draft over the other revision.
    pub fn keep_draft(&mut self, cx: &mut Context<Self>) {
        let Some(external) = self.conflict_external().cloned() else {
            return;
        };
        if self.read_only || self.is_remotely_deleted() {
            self.message = "Finish composition and enable editing first".into();
            cx.notify();
            return;
        }
        let (Some(model), Some(journal)) = (&mut self.model, &self.journal) else {
            return;
        };
        if model.composing() || model.read_only {
            self.message = "Finish composition and enable editing first".into();
            cx.notify();
            return;
        }
        let remote = external.snapshot;
        let next = model.revision + 1;
        match journal.resolve_conflict(remote.clone(), next, model.document.clone()) {
            Ok(()) => {
                model.revision = next;
                self.adopt_document_snapshot(remote);
                self.pending_composition_publish = false;
                self.lifecycle = DocumentLifecycle::Loaded(SyncState::Dirty { external: None });
                self.message.clear();
                self.record_share_source_edit(cx);
            }
            Err(error) => self.message = error.to_string(),
        }
        cx.notify();
    }

    /// The conflict banner's "Use the other version": the draft gives way to the other
    /// revision, which is saved back as the note.
    pub fn use_external(&mut self, cx: &mut Context<Self>) {
        let (Some(model), Some(external)) = (&self.model, self.conflict_external().cloned()) else {
            return;
        };
        let revision = model.revision;
        let expected_generation = external.generation;
        let remote = external.snapshot;
        let job = self.parse_stored(remote.body.clone(), remote.body_format.clone(), cx);
        cx.spawn(async move |this, cx| {
            let parsed = job.await;
            let _ = this.update(cx, |this, cx| {
                if !this.save_conflict() {
                    return;
                }
                if this.external_generation != expected_generation
                    || this
                        .conflict_external()
                        .is_none_or(|current| current.generation != expected_generation)
                {
                    this.message = "A newer remote revision arrived; choose again.".into();
                } else if this
                    .model
                    .as_ref()
                    .is_none_or(|model| model.revision != revision)
                {
                    this.message = "The draft changed meanwhile; choose again.".into();
                } else {
                    match parsed.and_then(|document| this.replace_model(remote, document, cx)) {
                        Ok(()) => this.message.clear(),
                        Err(error) => this.message = error,
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Version history's Restore and the banner's "Use the other version": the note becomes
    /// `body` in one undoable edit, and the task ends once that edit is saved (shipping awaits
    /// the write), so a conflict is only dismissed for content that is stored. The body it
    /// replaces is saved and kept in version history first: the history keeps one version per
    /// ten-minute editing session, so the latest edits would otherwise be lost.
    pub fn restore(
        &mut self,
        body: Arc<str>,
        format: Arc<str>,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), String>> {
        let Some(model) = &self.model else {
            return Task::ready(Err("The note is still loading.".into()));
        };
        if self.read_only || model.read_only {
            return Task::ready(Err("Document is read-only".into()));
        }
        if model.composing() {
            return Task::ready(Err("Finish composition before restoring.".into()));
        }
        let revision = model.revision;
        let source = model.document.original.clone();
        let job = self.parse_stored(body, format, cx);
        let current = self.flush();
        let runtime = self.context.runtime.clone();
        let document_id = self.init.document.id.clone();
        cx.spawn(async move |this, cx| {
            let document = job.await?;
            current
                .await
                .map_err(|_| "The note was closed.".to_string())?
                .map_err(|error| format!("The note was not saved before restoring: {error}"))?;
            if !this
                .read_with(cx, |this, _| this.still_at(revision, &source))
                .map_err(|_| "The note was closed.".to_string())?
            {
                return Err(CHANGED_WHILE_RESTORING.into());
            }
            async {
                runtime
                    .submit(move |services| async move {
                        let failed =
                            |error: sqlx::Error| ServiceError::Failed(error.to_string().into());
                        let mut connection = services.db.pool().acquire().await.map_err(failed)?;
                        anlg_db_app::keep_session_document_version(&mut connection, &document_id.0)
                            .await
                            .map_err(failed)?;
                        Ok(())
                    })?
                    .receive()
                    .await
            }
            .await
            .map_err(|error| format!("The current version was not kept: {error}"))?;
            let saved = this
                .update(cx, |this, cx| {
                    if !this.still_at(revision, &source) {
                        return Err(CHANGED_WHILE_RESTORING.to_string());
                    }
                    let model = this.model.as_mut().ok_or("The note is still loading.")?;
                    if model.composing() {
                        return Err("Finish composition before restoring.".to_string());
                    }
                    let before = model.revision;
                    let result = model.replace_all(document);
                    this.edited(before, result.clone(), cx);
                    result.map(|()| this.flush())
                })
                .map_err(|_| "The note was closed.".to_string())??;
            saved
                .await
                .map_err(|_| "The note was closed.".to_string())?
                .map_err(|error| format!("The restored version was not saved: {error}"))
        })
    }

    /// Whether the note still shows revision `revision` of the model parsed from `source`. A
    /// reload replaces the model, which starts again at revision 0.
    fn still_at(&self, revision: u64, source: &Arc<str>) -> bool {
        self.model.as_ref().is_some_and(|model| {
            model.revision == revision && Arc::ptr_eq(&model.document.original, source)
        })
    }

    /// A stored body as the editor opens it, for a read-only preview such as another device's
    /// version of the note.
    pub fn stored_document(body: Arc<str>, format: &str) -> Result<Document, String> {
        Document::parse(stored_prosemirror(body, format)?)
    }

    /// `document` read-only, as another version of `memo`'s note: its images and files resolve
    /// through the memo's attachments.
    pub fn preview_of(
        memo: &Entity<EditorPane>,
        document: Document,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (context, init, attachments) = {
            let memo = memo.read(cx);
            (
                memo.context.clone(),
                memo.init.clone(),
                memo.attachment_service.clone(),
            )
        };
        let mut preview = Self::external(
            context,
            document,
            true,
            init.return_focus.clone(),
            window,
            cx,
        );
        preview.init.session_id = init.session_id;
        preview.init.document.id = init.document.id;
        preview.init.document.session_id = init.document.session_id;
        preview.attachment_service = attachments;
        preview
    }

    /// Copies the whole document, as Select All then Copy would.
    pub fn copy_all(&mut self, cx: &mut Context<Self>) {
        if let Some(model) = &mut self.model {
            model.selection = Selection {
                anchor: 0,
                head: model.document.units(),
            };
        }
        self.copy(false, cx);
    }

    fn parse_stored(
        &self,
        body: Arc<str>,
        format: Arc<str>,
        cx: &mut Context<Self>,
    ) -> Task<Result<Document, String>> {
        let title = self.title.clone();
        cx.background_executor().spawn(async move {
            let body = stored_prosemirror(body, &format)?;
            Document::parse(with_title(body, title.as_deref()))
        })
    }

    fn replace_model(
        &mut self,
        remote: DocumentSnapshot,
        document: Document,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let model = self.model.as_ref().ok_or("The note is still loading.")?;
        if model.composing() || model.read_only || self.read_only || self.is_remotely_deleted() {
            return Err("Finish composition and enable editing first".into());
        }
        let next = model.revision + 1;
        self.journal
            .as_ref()
            .ok_or(ServiceError::Closed)
            .and_then(|journal| journal.resolve_conflict(remote.clone(), next, document.clone()))
            .map_err(|error| error.to_string())?;
        let mut model = EditorModel::new(document);
        model.revision = next;
        model.read_only = self.read_only;
        self.list_count = model.document.root.children.render_blocks();
        self.model = Some(model);
        self.brief_preview_base_model = None;
        self.reset_list(cx);
        self.adopt_document_snapshot(remote);
        self.pending_composition_publish = false;
        self.lifecycle = DocumentLifecycle::Loaded(SyncState::Dirty { external: None });
        self.projection.clear();
        self.invalidate_spellcheck();
        self.record_share_source_edit(cx);
        Ok(())
    }
}

const CHANGED_WHILE_RESTORING: &str = "The note changed while restoring. Try again.";

fn stored_prosemirror(body: Arc<str>, format: &str) -> Result<Arc<str>, String> {
    match format {
        "prosemirror_json" => Ok(normalize_stored_prosemirror(body)),
        "markdown" => Ok(anlg_tiptap::md_to_tiptap_json(&body)?.to_string().into()),
        format => Err(format!("Unsupported stored format: {format}")),
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use desktop_runtime::{
        CancellationToken, DocumentId, DocumentWatchEvent, Profile, RuntimeHandle, SessionId,
    };
    use futures::executor::block_on;
    use gpui::TestAppContext;
    use serde_json::{Value, json};

    use super::*;
    use crate::contracts::{EditorInit, LaneContext};

    fn wait(cx: &mut TestAppContext, step: &str, done: impl Fn(&mut TestAppContext) -> bool) {
        let start = Instant::now();
        while !done(cx) {
            assert!(
                start.elapsed() < Duration::from_secs(30),
                "editor did not settle: {step}"
            );
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn execute(runtime: &RuntimeHandle, sql: &'static str, params: Vec<Value>) -> Vec<Value> {
        let reply = runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(sql.into(), params)
                    .await
                    .map_err(|error| ServiceError::Failed(error.to_string().into()))
            })
            .unwrap();
        block_on(reply.receive()).unwrap()
    }

    fn paragraph(text: &str) -> String {
        json!({"type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": text}]}
        ]})
        .to_string()
    }

    #[gpui::test]
    fn save_conflicts_resolve_to_the_kept_draft_or_the_other_revision(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        execute(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Note')",
            vec![],
        );
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body)
             VALUES ('s', 's', 'note', 'prosemirror_json', ?)",
            vec![json!(paragraph("Original"))],
        );
        let session = SessionId("s".into());
        let document = block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let window = cx.add_window(|window, cx| {
            let init = EditorInit {
                session_id: session,
                document,
                return_focus: cx.focus_handle(),
            };
            EditorPane::new(context, init, window, cx)
        });
        let editor = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait(cx, "load", |cx| {
            editor.read_with(cx, |editor, _| editor.model.is_some())
        });
        let body = || {
            execute(
                &runtime,
                "SELECT body FROM session_documents WHERE id = 's'",
                vec![],
            )[0]["body"]
                .as_str()
                .unwrap()
                .to_owned()
        };

        for (keep, mine, theirs) in [
            (true, "Mine one", "Theirs one"),
            (false, "Mine two", "Theirs two"),
        ] {
            // An edit left to the debounced save, unlike Restore, which saves at once.
            editor.update(cx, |editor, cx| {
                let model = editor.model.as_mut().unwrap();
                let before = model.revision;
                let result = Document::parse(paragraph(mine).into())
                    .and_then(|document| model.replace_all(document));
                editor.edited(before, result, cx);
            });
            wait(cx, "edit", |cx| {
                editor.read_with(cx, |editor, _| editor.is_dirty())
            });
            // Another writer replaces the note before the draft's debounced save runs.
            execute(
                &runtime,
                "UPDATE session_documents SET body = ?,
                   updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+1 second')
                 WHERE id = 's'",
                vec![json!(paragraph(theirs))],
            );
            wait(cx, "conflict", |cx| {
                editor.read_with(cx, |editor, _| editor.save_conflict())
            });
            // The note's conflict banner explains it; the editor adds no status of its own.
            editor.read_with(cx, |editor, _| assert_eq!(editor.message, ""));
            editor.update(cx, |editor, cx| {
                if keep {
                    editor.keep_draft(cx);
                    assert!(
                        !editor.shows_retry_save(),
                        "keep_draft must not flash 'Unsaved · Retry save' mid-resolution"
                    );
                } else {
                    editor.use_external(cx);
                }
            });
            let expected = if keep { mine } else { theirs };
            wait(cx, "resolve", |cx| {
                body().contains(expected)
                    && editor.read_with(cx, |editor, _| {
                        !editor.is_dirty() && !editor.save_conflict()
                    })
            });
        }

        // A restore once reported success before its save, so the banner dismissed a conflict
        // whose chosen version was never stored.
        execute(
            &runtime,
            "UPDATE session_documents SET body = ?,
               updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+2 seconds')
             WHERE id = 's'",
            vec![json!(paragraph("Theirs three"))],
        );
        wait(cx, "remote revision", |cx| {
            editor.read_with(cx, |editor, _| editor.has_external())
        });
        let restore = editor.update(cx, |editor, cx| {
            editor.restore(
                paragraph("Mine three").into(),
                "prosemirror_json".into(),
                cx,
            )
        });
        let restored = std::rc::Rc::new(std::cell::RefCell::new(None));
        let result = restored.clone();
        cx.spawn(|_| async move { *result.borrow_mut() = Some(restore.await) })
            .detach();
        wait(cx, "restore", |_| restored.borrow().is_some());
        assert!(restored.borrow_mut().take().unwrap().is_err());
        assert!(body().contains("Theirs three"));
        wait(cx, "restore conflict", |cx| {
            editor.read_with(cx, |editor, _| editor.save_conflict())
        });
        editor.update(cx, |editor, cx| editor.use_external(cx));
        wait(cx, "restore resolved", |cx| {
            editor.read_with(cx, |editor, _| {
                !editor.is_dirty() && !editor.save_conflict()
            })
        });

        // Version history keeps one body per ten-minute editing session, so a restore once
        // replaced the session's latest edits without keeping them anywhere.
        let kept = || {
            execute(
                &runtime,
                "SELECT body FROM session_document_versions WHERE document_id = 's'",
                vec![],
            )
            .iter()
            .map(|row| row["body"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
        };
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = Document::parse(paragraph("Latest edit").into())
                .and_then(|document| model.replace_all(document));
            editor.edited(before, result, cx);
        });
        let flush = editor.update(cx, |editor, _| editor.flush());
        block_on(flush).unwrap().unwrap();
        assert!(!kept().iter().any(|body| body.contains("Latest edit")));
        let restore = editor.update(cx, |editor, cx| {
            editor.restore(
                paragraph("Theirs four").into(),
                "prosemirror_json".into(),
                cx,
            )
        });
        let result = restored.clone();
        cx.spawn(|_| async move { *result.borrow_mut() = Some(restore.await) })
            .detach();
        wait(cx, "restore with history", |_| restored.borrow().is_some());
        restored.borrow_mut().take().unwrap().unwrap();
        assert!(body().contains("Theirs four"));
        assert!(
            kept().iter().any(|body| body.contains("Latest edit")),
            "{:?}",
            kept()
        );
        drop(editor);
        cx.update(|cx| {
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap()
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn empty_prosemirror_memo_opens_without_error_and_saves_first_edit(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        execute(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Note')",
            vec![],
        );
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body)
             VALUES ('s', 's', 'note', 'prosemirror_json', '')",
            vec![],
        );
        let session = SessionId("s".into());
        let document = block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let window = cx.add_window(|window, cx| {
            let init = EditorInit {
                session_id: session,
                document,
                return_focus: cx.focus_handle(),
            };
            EditorPane::new(context, init, window, cx)
        });
        let editor = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait(cx, "load", |cx| {
            editor.read_with(cx, |editor, _| editor.model.is_some())
        });
        editor.read_with(cx, |editor, _| assert_eq!(editor.message, ""));
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = model.replace(model.selection.range(), "hello");
            editor.edited(before, result, cx);
        });
        let flush = editor.update(cx, |editor, _| editor.flush());
        block_on(flush).unwrap().unwrap();
        let saved = execute(
            &runtime,
            "SELECT body FROM session_documents WHERE id = 's'",
            vec![],
        )[0]["body"]
            .as_str()
            .unwrap()
            .to_owned();
        let parsed: Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(parsed["type"], "doc");
        assert!(saved.contains("hello"), "{saved}");
        drop(editor);
        cx.update(|cx| {
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap()
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn empty_prosemirror_memo_merges_remote_revision(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        execute(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Note')",
            vec![],
        );
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body)
             VALUES ('s', 's', 'note', 'prosemirror_json', '')",
            vec![],
        );
        let session = SessionId("s".into());
        let document = block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let window = cx.add_window(|window, cx| {
            let init = EditorInit {
                session_id: session,
                document,
                return_focus: cx.focus_handle(),
            };
            EditorPane::new(context, init, window, cx)
        });
        let editor = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait(cx, "load", |cx| {
            editor.read_with(cx, |editor, _| editor.model.is_some())
        });
        execute(
            &runtime,
            "UPDATE session_documents SET body = ?,
               updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+1 second')
             WHERE id = 's'",
            vec![json!(paragraph("Remote edit"))],
        );
        wait(cx, "remote revision", |cx| {
            editor.read_with(cx, |editor, _| editor.has_external())
        });
        editor.update(cx, |editor, cx| editor.merge_external(cx));
        wait(cx, "merge", |cx| {
            editor.read_with(cx, |editor, _| !editor.has_external() && !editor.is_dirty())
        });
        let flush = editor.update(cx, |editor, _| editor.flush());
        block_on(flush).unwrap().unwrap();
        editor.read_with(cx, |editor, _| {
            assert!(
                !editor.message.contains("EOF") && !editor.message.contains("Invalid JSON"),
                "{}",
                editor.message
            );
        });
        let saved = execute(
            &runtime,
            "SELECT body FROM session_documents WHERE id = 's'",
            vec![],
        )[0]["body"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(saved.contains("Remote edit"), "{saved}");
        drop(editor);
        cx.update(|cx| {
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap()
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn clean_external_reload_updates_silently_without_remote_revision_banner(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        execute(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Note')",
            vec![],
        );
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body)
             VALUES ('s', 's', 'note', 'prosemirror_json', ?)",
            vec![json!(paragraph("Original summary"))],
        );
        let session = SessionId("s".into());
        let document = block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let window = cx.add_window(|window, cx| {
            let init = EditorInit {
                session_id: session,
                document,
                return_focus: cx.focus_handle(),
            };
            EditorPane::new(context, init, window, cx)
        });
        let editor = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait(cx, "load", |cx| {
            editor.read_with(cx, |editor, _| editor.model.is_some())
        });
        // Blur editor (e.g. user moved focus to Chat) so clean remote updates apply directly.
        window
            .update(cx, |editor, window, cx| {
                editor.init.return_focus.focus(window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        // Simulate Chat `edit_summary` updating the document in SQLite.
        execute(
            &runtime,
            "UPDATE session_documents SET body = ?,
               updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+1 second')
             WHERE id = 's'",
            vec![json!(paragraph("Updated by chat"))],
        );
        wait(cx, "clean reload", |cx| {
            editor.read_with(cx, |editor, _| {
                editor
                    .document_body()
                    .is_some_and(|body| body.contains("Updated by chat"))
            })
        });
        editor.read_with(cx, |editor, _| {
            assert_eq!(
                editor.message, "",
                "clean remote reload must not show a 'Remote revision loaded' banner"
            );
            assert!(!editor.is_dirty());
            assert!(!editor.save_conflict());
            assert!(!editor.has_external());
        });

        drop(editor);
        cx.update(|cx| {
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap()
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn non_conflict_save_error_with_deferred_external_revision_stays_recoverable(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        execute(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Note')",
            vec![],
        );
        let two_paragraphs = |first: &str, second: &str| {
            json!({"type": "doc", "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": first}]},
                {"type": "paragraph", "content": [{"type": "text", "text": second}]}
            ]})
            .to_string()
        };
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body)
             VALUES ('s', 's', 'note', 'prosemirror_json', ?)",
            vec![json!(two_paragraphs("Alpha", "Beta"))],
        );
        let session = SessionId("s".into());
        let document = block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let window = cx.add_window(|window, cx| {
            let init = EditorInit {
                session_id: session,
                document,
                return_focus: cx.focus_handle(),
            };
            EditorPane::new(context, init, window, cx)
        });
        let editor = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait(cx, "load", |cx| {
            editor.read_with(cx, |editor, _| editor.model.is_some())
        });
        let body = || {
            execute(
                &runtime,
                "SELECT body FROM session_documents WHERE id = 's'",
                vec![],
            )[0]["body"]
                .as_str()
                .unwrap()
                .to_owned()
        };

        // 1. Force a non-conflict SQLite save failure while an external revision also arrives.
        execute(
            &runtime,
            "CREATE TRIGGER fail_local_draft BEFORE UPDATE ON session_documents
             WHEN NEW.body LIKE '%transient-io%'
             BEGIN
               SELECT RAISE(ABORT, 'simulated transient io failure');
             END",
            vec![],
        );
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = Document::parse(two_paragraphs("Alpha transient-io", "Beta").into())
                .and_then(|document| model.replace_all(document));
            editor.edited(before, result, cx);
        });
        let failed_flush = editor.update(cx, |editor, _| editor.flush());
        let flush_err = block_on(failed_flush).unwrap();
        assert!(
            matches!(flush_err, Err(ServiceError::Failed(_))),
            "expected non-conflict save failure, got {flush_err:?}"
        );
        wait(cx, "save error", |cx| {
            editor.read_with(cx, |editor, _| editor.shows_retry_save())
        });

        // External revision arrives while in non-conflict SaveError.
        execute(
            &runtime,
            "UPDATE session_documents SET body = ?,
               updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+1 second')
             WHERE id = 's'",
            vec![json!(two_paragraphs("Alpha", "Beta remote"))],
        );
        wait(cx, "deferred external during save error", |cx| {
            editor.read_with(cx, |editor, _| editor.has_external())
        });

        // Non-conflict SaveError + deferred external revision must NEVER masquerade as SaveConflict.
        editor.read_with(cx, |editor, _| {
            assert!(
                !editor.save_conflict(),
                "non-conflict save error must not enter SaveConflict deadlock"
            );
            assert!(editor.shows_retry_save());
            assert!(editor.shows_merge_external());
            assert!(editor.is_dirty());
        });

        // 2. Recovery path A: clear the transient fault and Retry -> transitions to genuine
        // SaveConflict against the newer DB row, which keep_draft resolves without Busy or flash.
        execute(&runtime, "DROP TRIGGER fail_local_draft", vec![]);
        editor.update(cx, |editor, cx| editor.retry_save(cx));
        wait(cx, "genuine conflict after retry", |cx| {
            editor.read_with(cx, |editor, _| editor.save_conflict())
        });
        editor.update(cx, |editor, cx| {
            editor.keep_draft(cx);
            assert!(
                !editor.save_conflict() && !editor.shows_retry_save(),
                "keep_draft must atomically clear error/conflict state without flashing retry"
            );
        });
        wait(cx, "resolved keep_draft", |cx| {
            body().contains("Alpha transient-io")
                && editor.read_with(cx, |editor, _| {
                    !editor.is_dirty() && !editor.save_conflict() && !editor.shows_retry_save()
                })
        });

        // 3. Recovery path B: merge_external directly from non-conflict SaveError succeeds cleanly.
        execute(
            &runtime,
            "CREATE TRIGGER fail_local_merge BEFORE UPDATE ON session_documents
             WHEN NEW.body LIKE '%local-only-edit%' AND NEW.body NOT LIKE '%Beta remote 2%'
             BEGIN
               SELECT RAISE(ABORT, 'simulated transient io failure 2');
             END",
            vec![],
        );
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = Document::parse(two_paragraphs("Alpha local-only-edit", "Beta").into())
                .and_then(|document| model.replace_all(document));
            editor.edited(before, result, cx);
        });
        let failed_flush_2 = editor.update(cx, |editor, _| editor.flush());
        assert!(matches!(
            block_on(failed_flush_2).unwrap(),
            Err(ServiceError::Failed(_))
        ));
        wait(cx, "second save error", |cx| {
            editor.read_with(cx, |editor, _| editor.shows_retry_save())
        });
        execute(
            &runtime,
            "UPDATE session_documents SET body = ?,
               updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+2 seconds')
             WHERE id = 's'",
            vec![json!(two_paragraphs("Alpha transient-io", "Beta remote 2"))],
        );
        wait(cx, "second deferred external", |cx| {
            editor.read_with(cx, |editor, _| editor.shows_merge_external())
        });
        editor.read_with(cx, |editor, _| assert!(!editor.save_conflict()));
        editor.update(cx, |editor, cx| editor.merge_external(cx));
        wait(cx, "merged from save error", |cx| {
            let stored = body();
            stored.contains("Alpha local-only-edit")
                && stored.contains("Beta remote 2")
                && editor.read_with(cx, |editor, _| {
                    !editor.is_dirty() && !editor.has_external() && !editor.shows_retry_save()
                })
        });

        drop(editor);
        cx.update(|cx| {
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap()
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn stale_use_external_is_rejected_when_newer_external_revision_arrives(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        execute(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Note')",
            vec![],
        );
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body)
             VALUES ('s', 's', 'note', 'prosemirror_json', ?)",
            vec![json!(paragraph("Original"))],
        );
        let session = SessionId("s".into());
        let document = block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let window = cx.add_window(|window, cx| {
            let init = EditorInit {
                session_id: session.clone(),
                document,
                return_focus: cx.focus_handle(),
            };
            EditorPane::new(context, init, window, cx)
        });
        let editor = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait(cx, "load", |cx| {
            editor.read_with(cx, |editor, _| editor.model.is_some())
        });

        // Trigger a genuine SaveConflict against R1.
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = Document::parse(paragraph("Local draft").into())
                .and_then(|document| model.replace_all(document));
            editor.edited(before, result, cx);
        });
        execute(
            &runtime,
            "UPDATE session_documents SET body = ?,
               updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+1 second')
             WHERE id = 's'",
            vec![json!(paragraph("Remote R1"))],
        );
        wait(cx, "conflict with R1", |cx| {
            editor.read_with(cx, |editor, _| editor.save_conflict())
        });

        // Write R2 to SQLite, then start use_external (capturing R1) and deliver R2 synchronously
        // before R1's background parse callback runs.
        execute(
            &runtime,
            "UPDATE session_documents SET body = ?,
               updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+2 seconds')
             WHERE id = 's'",
            vec![json!(paragraph("Remote R2"))],
        );
        let r2 = block_on(
            runtime
                .open_session(session, CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();
        editor.update(cx, |editor, cx| {
            editor.use_external(cx);
            editor.remote_revision(r2, cx);
        });
        cx.run_until_parked();

        // Stale R1 completion must be rejected: conflict with R2 remains intact and draft is not
        // overwritten by R1.
        editor.read_with(cx, |editor, _| {
            assert!(editor.save_conflict(), "R2 conflict must remain active");
            let current = editor.document_body().unwrap();
            assert!(current.contains("Local draft"), "{current}");
            assert!(!current.contains("Remote R1"), "{current}");
        });

        // Choosing "Use the other version" again now resolves cleanly to R2 without flashing retry.
        editor.update(cx, |editor, cx| editor.use_external(cx));
        wait(cx, "resolved to R2", |cx| {
            editor.read_with(cx, |editor, _| {
                !editor.is_dirty()
                    && !editor.save_conflict()
                    && !editor.shows_retry_save()
                    && editor
                        .document_body()
                        .is_some_and(|body| body.contains("Remote R2"))
            })
        });

        drop(editor);
        cx.update(|cx| {
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap()
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn initial_load_reconciles_early_watch_revision_and_preserves_remote_deletion_banner(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();

        // Subcase A: watch delivers a newer revision R1 before initial load settles.
        execute(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s1', 'Early Revision')",
            vec![],
        );
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body)
             VALUES ('s1', 's1', 'note', 'prosemirror_json', ?)",
            vec![json!(paragraph("Stale initial"))],
        );
        let session_a = SessionId("s1".into());
        let stale_init = block_on(
            runtime
                .open_session(session_a.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();
        execute(
            &runtime,
            "UPDATE session_documents SET body = ?,
               updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+1 second')
             WHERE id = 's1'",
            vec![json!(paragraph("Fresh before load"))],
        );
        let fresh = block_on(
            runtime
                .open_session(session_a.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();

        let context_a = LaneContext {
            runtime: runtime.clone(),
        };
        let window_a = cx.add_window(|window, cx| {
            let return_focus = cx.focus_handle();
            let mut pane = EditorPane::new(
                context_a,
                EditorInit {
                    session_id: session_a,
                    document: stale_init,
                    return_focus: return_focus.clone(),
                },
                window,
                cx,
            );
            // Blur while still Loading (exact race where watch fires before journal starts).
            return_focus.focus(window, cx);
            pane.handle_watch_result(Ok(DocumentWatchEvent::Present(fresh)), window, cx);
            pane
        });
        let editor_a = window_a.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait(cx, "early watch revision drained", |cx| {
            editor_a.read_with(cx, |editor, _| {
                editor
                    .document_body()
                    .is_some_and(|body| body.contains("Fresh before load"))
                    && !editor.has_external()
            })
        });
        editor_a.read_with(cx, |editor, _| {
            assert_eq!(editor.message, "");
            assert!(!editor.is_dirty());
            assert!(!editor.has_external());
        });

        // Subcase B: watch delivers remote deletion Ok(None) before initial load settles, beating
        // any queued revision or watch error.
        execute(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s2', 'Deleted Before Load')",
            vec![],
        );
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body)
             VALUES ('s2', 's2', 'note', 'prosemirror_json', ?)",
            vec![json!(paragraph("Retained locally"))],
        );
        let session_b = SessionId("s2".into());
        let doc_b = block_on(
            runtime
                .open_session(session_b.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();
        execute(
            &runtime,
            "UPDATE session_documents
             SET deleted_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = 's2'",
            vec![],
        );
        let context_b = LaneContext {
            runtime: runtime.clone(),
        };
        let window_b = cx.add_window(|window, cx| {
            let mut pane = EditorPane::new(
                context_b,
                EditorInit {
                    session_id: session_b,
                    document: doc_b,
                    return_focus: cx.focus_handle(),
                },
                window,
                cx,
            );
            // Deliver remote deletion and a subsequent watch error while lifecycle is still Loading.
            pane.handle_watch_result(
                Ok(DocumentWatchEvent::Absent { observed_seq: None }),
                window,
                cx,
            );
            pane.handle_watch_result(Err("watch disconnected".into()), window, cx);
            pane
        });
        let editor_b = window_b.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait(cx, "load after remote deletion", |cx| {
            editor_b.read_with(cx, |editor, _| editor.model.is_some())
        });
        editor_b.read_with(cx, |editor, _| {
            assert!(editor.is_read_only());
            assert_eq!(
                editor.message,
                "This document was removed remotely; local content retained."
            );
        });

        // Subcase C: watch delivers a newer revision R1 and then stops with an error while still
        // Loading — R1 must still be reconciled after load without hiding the watch warning even
        // while the editor remains focused, and then load cleanly once blurred.
        execute(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s3', 'Revision Then Watch Stop')",
            vec![],
        );
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body)
             VALUES ('s3', 's3', 'note', 'prosemirror_json', ?)",
            vec![json!(paragraph("Stale before stop"))],
        );
        let session_c = SessionId("s3".into());
        let stale_c = block_on(
            runtime
                .open_session(session_c.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();
        execute(
            &runtime,
            "UPDATE session_documents SET body = ?,
               updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+1 second')
             WHERE id = 's3'",
            vec![json!(paragraph("Fresh before watch stop"))],
        );
        let fresh_c = block_on(
            runtime
                .open_session(session_c.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();
        let context_c = LaneContext {
            runtime: runtime.clone(),
        };
        let window_c = cx.add_window(|window, cx| {
            let return_focus = cx.focus_handle();
            let mut pane = EditorPane::new(
                context_c,
                EditorInit {
                    session_id: session_c,
                    document: stale_c,
                    return_focus,
                },
                window,
                cx,
            );
            // Keep the editor focused when both events arrive during Loading.
            pane.handle_watch_result(Ok(DocumentWatchEvent::Present(fresh_c)), window, cx);
            pane.handle_watch_result(Err("watch disconnected".into()), window, cx);
            pane
        });
        let editor_c = window_c.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait(
            cx,
            "focused load with queued revision and watch stop",
            |cx| {
                editor_c.read_with(cx, |editor, _| {
                    editor.model.is_some() && editor.has_external()
                })
            },
        );
        {
            let mut visual = gpui::VisualTestContext::from_window(window_c.into(), cx);
            visual.update(|window, _| window.activate_window());
            visual.run_until_parked();
            visual.update(|window, cx| window.draw(cx).clear(cx));
        }
        editor_c.read_with(cx, |editor, _| {
            assert!(
                editor.message.contains("watch disconnected"),
                "deferring queued revision while focused must preserve watch-stopped warning, got: {}",
                editor.message
            );
            assert!(
                editor
                    .document_body()
                    .is_some_and(|body| body.contains("Stale before stop")),
                "focused editor must defer queued revision until blur"
            );
            assert!(!editor.is_dirty());
        });
        window_c
            .update(cx, |editor, window, cx| {
                editor.init.return_focus.focus(window, cx);
            })
            .unwrap();
        {
            let mut visual = gpui::VisualTestContext::from_window(window_c.into(), cx);
            visual.update(|window, cx| window.draw(cx).clear(cx));
        }
        wait(
            cx,
            "early watch revision reconciled after watch stop and blur",
            |cx| {
                editor_c.read_with(cx, |editor, _| {
                    editor
                        .document_body()
                        .is_some_and(|body| body.contains("Fresh before watch stop"))
                        && !editor.has_external()
                })
            },
        );
        editor_c.read_with(cx, |editor, _| {
            assert!(
                editor.message.contains("watch disconnected"),
                "expected watch-stopped notice to remain after blur reload, got: {}",
                editor.message
            );
            assert!(!editor.is_dirty());
        });

        drop((editor_a, editor_b, editor_c));
        cx.update(|cx| {
            window_a
                .update(cx, |_, window, _| window.remove_window())
                .unwrap();
            window_b
                .update(cx, |_, window, _| window.remove_window())
                .unwrap();
            window_c
                .update(cx, |_, window, _| window.remove_window())
                .unwrap();
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn stale_deferred_remote_snapshot_cannot_overwrite_just_saved_edit_on_blur(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        execute(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Note')",
            vec![],
        );
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body, updated_at)
             VALUES ('s', 's', 'note', 'prosemirror_json', ?, '2026-01-01T00:00:01.000Z')",
            vec![json!(paragraph("Base R1"))],
        );
        let session = SessionId("s".into());
        let r1 = block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let window = cx.add_window(|window, cx| {
            let init = EditorInit {
                session_id: session.clone(),
                document: r1.clone(),
                return_focus: cx.focus_handle(),
            };
            EditorPane::new(context, init, window, cx)
        });
        let editor = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait(cx, "load", |cx| {
            editor.read_with(cx, |editor, _| editor.model.is_some())
        });

        // Hold DB writes so R2 stays dirty while older and intermediate remote snapshots arrive.
        let (gate_tx, gate_rx) = futures::channel::oneshot::channel::<()>();
        let gate = runtime
            .submit(move |_| async move {
                let _ = gate_rx.await;
                Ok(())
            })
            .unwrap();
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = Document::parse(paragraph("Saved R2").into())
                .and_then(|document| model.replace_all(document));
            editor.edited(before, result, cx);
        });

        // Snapshot older than R1 is rejected immediately.
        let mut r0 = r1.clone();
        r0.observed_seq = None;
        r0.updated_at = "2026-01-01T00:00:00.000Z".into();
        r0.body = paragraph("Older R0").into();
        editor.update(cx, |editor, cx| editor.remote_revision(r0, cx));
        editor.read_with(cx, |editor, _| {
            assert!(
                !editor.has_external(),
                "snapshot older than base must be ignored"
            );
        });

        // Snapshot newer than R1 but older than the upcoming R2 save is deferred while R2 is dirty,
        // and must be discarded once Saved(R2) completes on a blurred pane.
        let mut r_mid = r1.clone();
        r_mid.observed_seq = None;
        r_mid.updated_at = "2026-01-01T00:00:02.000Z".into();
        r_mid.body = paragraph("Stale intermediate").into();
        editor.update(cx, |editor, cx| editor.remote_revision(r_mid, cx));
        editor.read_with(cx, |editor, _| {
            assert!(editor.has_external());
        });

        // Blur the pane so handle_save_event would auto-load any remaining deferred revision.
        window
            .update(cx, |editor, window, cx| {
                editor.init.return_focus.focus(window, cx);
                assert!(
                    !editor.focus.is_focused(window),
                    "pane must be blurred before save completes"
                );
            })
            .unwrap();
        cx.run_until_parked();
        let flush_r2 = editor.update(cx, |editor, _| editor.flush());
        gate_tx.send(()).unwrap();
        block_on(gate.receive()).unwrap();
        block_on(flush_r2).unwrap().unwrap();
        wait(cx, "R2 saved and settled", |cx| {
            editor.read_with(cx, |editor, _| !editor.is_dirty())
        });
        cx.run_until_parked();
        editor.read_with(cx, |editor, _| {
            let body = editor.document_body().unwrap();
            assert!(
                body.contains("Saved R2"),
                "just-saved R2 disappeared: {body}"
            );
            assert!(!body.contains("Stale intermediate"), "{body}");
            assert!(!editor.has_external());
            assert_eq!(editor.message, "");
            assert!(editor.init.document.body.contains("Saved R2"));
        });

        // Strictly newer deferred remote snapshot still loads cleanly once R3 finishes saving.
        let (gate2_tx, gate2_rx) = futures::channel::oneshot::channel::<()>();
        let gate2 = runtime
            .submit(move |_| async move {
                let _ = gate2_rx.await;
                Ok(())
            })
            .unwrap();
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = Document::parse(paragraph("Saved R3").into())
                .and_then(|document| model.replace_all(document));
            editor.edited(before, result, cx);
        });
        let mut r4 = r1;
        r4.observed_seq = None;
        r4.updated_at = "2099-01-01T00:00:00.000Z".into();
        r4.body = paragraph("Newer Remote R4").into();
        editor.update(cx, |editor, cx| editor.remote_revision(r4, cx));
        editor.read_with(cx, |editor, _| {
            assert!(editor.has_external());
        });

        let flush_r3 = editor.update(cx, |editor, _| editor.flush());
        gate2_tx.send(()).unwrap();
        block_on(gate2.receive()).unwrap();
        block_on(flush_r3).unwrap().unwrap();
        wait(cx, "strictly newer deferred R4 loaded", |cx| {
            editor.read_with(cx, |editor, _| {
                !editor.is_dirty()
                    && !editor.has_external()
                    && editor
                        .document_body()
                        .is_some_and(|body| body.contains("Newer Remote R4"))
            })
        });
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.message, "");
            assert!(editor.init.document.body.contains("Newer Remote R4"));
        });

        drop(editor);
        cx.update(|cx| {
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap()
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn synced_commit_with_earlier_timestamp_applies_while_stale_pre_save_watch_is_rejected(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        execute(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Note')",
            vec![],
        );
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body, updated_at)
             VALUES ('s', 's', 'note', 'prosemirror_json', ?, '2099-01-01T10:01:00.000Z')",
            vec![json!(paragraph("Initial high clock"))],
        );
        let session = SessionId("s".into());
        let initial = block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();
        // Capture a watch-style read taken before later commits (with the future 2099 timestamp).
        let stale_pre_save = block_on(
            runtime
                .load_document(initial.id.clone(), None, CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .unwrap();
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let window = cx.add_window(|window, cx| {
            let init = EditorInit {
                session_id: session,
                document: initial,
                return_focus: cx.focus_handle(),
            };
            EditorPane::new(context, init, window, cx)
        });
        let editor = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait(cx, "load", |cx| {
            editor.read_with(cx, |editor, _| editor.model.is_some())
        });
        window
            .update(cx, |editor, window, cx| {
                editor.init.return_focus.focus(window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        // Simulate CloudSync committing a newer row whose peer updated_at precedes the loaded row.
        execute(
            &runtime,
            "UPDATE session_documents
             SET body = ?, updated_at = '2026-01-01T10:00:00.000Z'
             WHERE id = 's'",
            vec![json!(paragraph("Synced rollback"))],
        );
        wait(cx, "cloudsync rollback applied", |cx| {
            editor.read_with(cx, |editor, _| {
                editor
                    .document_body()
                    .is_some_and(|body| body.contains("Synced rollback"))
                    && !editor.has_external()
            })
        });
        editor.read_with(cx, |editor, _| {
            assert_eq!(editor.message, "");
            assert!(!editor.is_dirty());
            assert_eq!(
                editor.init.document.updated_at.as_ref(),
                "2026-01-01T10:00:00.000Z"
            );
        });

        // A local edit now saves cleanly without conflicting against the synced base.
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = Document::parse(paragraph("Local after sync").into())
                .and_then(|document| model.replace_all(document));
            editor.edited(before, result, cx);
        });
        let flush = editor.update(cx, |editor, _| editor.flush());
        block_on(flush).unwrap().unwrap();
        wait(cx, "local save after sync", |cx| {
            editor.read_with(cx, |editor, _| !editor.is_dirty())
        });

        // A delayed pre-save watch delivery polled before the save is rejected by observation
        // order even though its wall-clock updated_at (2099) is greater than the local save.
        editor.update(cx, |editor, cx| {
            editor.remote_revision(stale_pre_save, cx);
        });
        cx.run_until_parked();
        editor.read_with(cx, |editor, _| {
            assert!(!editor.has_external());
            assert!(
                editor
                    .document_body()
                    .is_some_and(|body| body.contains("Local after sync"))
            );
            assert!(editor.init.document.body.contains("Local after sync"));
        });

        drop(editor);
        cx.update(|cx| {
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap()
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn second_focus_cycle_does_not_restart_older_deferred_revision_over_newer_in_flight_parse(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        execute(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Note')",
            vec![],
        );
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body, updated_at)
             VALUES ('s', 's', 'note', 'prosemirror_json', ?, '2026-01-01T00:00:01.000Z')",
            vec![json!(paragraph("Base R0"))],
        );
        let session = SessionId("s".into());
        let r0 = block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let window = cx.add_window(|window, cx| {
            let init = EditorInit {
                session_id: session,
                document: r0.clone(),
                return_focus: cx.focus_handle(),
            };
            EditorPane::new(context, init, window, cx)
        });
        let editor = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait(cx, "load", |cx| {
            editor.read_with(cx, |editor, _| editor.model.is_some())
        });
        // Activate and draw once so GPUI registers `track_focus` and delivers real focus/blur hooks.
        {
            let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
            visual.update(|window, _| window.activate_window());
            visual.run_until_parked();
            visual.update(|window, cx| window.draw(cx).clear(cx));
        }

        let mut r1 = r0.clone();
        r1.observed_seq = None;
        r1.updated_at = "2099-01-01T00:00:01.000Z".into();
        r1.body = paragraph("Older Remote R1").into();

        let mut r2 = r0.clone();
        r2.observed_seq = None;
        r2.updated_at = "2099-01-01T00:00:02.000Z".into();
        r2.body = paragraph("Newer Remote R2").into();

        // 1. Defer R1 while focused, blur to start R1 parse, deliver R2 while blurred, then
        // focus and blur again before R2 finishes parsing: R2 must win, not R1.
        let draw = |cx: &mut TestAppContext| {
            let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
            visual.update(|window, cx| window.draw(cx).clear(cx));
        };
        window
            .update(cx, |editor, window, cx| {
                editor.focus.focus(window, cx);
            })
            .unwrap();
        draw(cx);
        window
            .update(cx, |editor, window, cx| {
                editor.apply_external_revision(r1, window, cx);
                assert!(editor.has_external());
                editor.init.return_focus.focus(window, cx);
            })
            .unwrap();
        draw(cx);
        window
            .update(cx, |editor, window, cx| {
                editor.apply_external_revision(r2, window, cx);
                editor.focus.focus(window, cx);
            })
            .unwrap();
        draw(cx);
        window
            .update(cx, |editor, window, cx| {
                editor.init.return_focus.focus(window, cx);
            })
            .unwrap();
        draw(cx);
        wait(cx, "R2 applies instead of older R1", |cx| {
            editor.read_with(cx, |editor, _| {
                editor
                    .document_body()
                    .is_some_and(|body| body.contains("Newer Remote R2"))
                    && !editor.has_external()
            })
        });
        editor.read_with(cx, |editor, _| {
            assert!(editor.init.document.body.contains("Newer Remote R2"));
            assert_eq!(editor.message, "");
        });

        // 2. If focus returns while R3 is parsing, preserve R3 as deferred without applying while
        // focused, then apply cleanly on the next blur.
        let mut r3 = r0;
        r3.observed_seq = None;
        r3.updated_at = "2099-01-01T00:00:03.000Z".into();
        r3.body = paragraph("Deferred Remote R3").into();
        window
            .update(cx, |editor, window, cx| {
                editor.apply_external_revision(r3, window, cx);
                editor.focus.focus(window, cx);
            })
            .unwrap();
        draw(cx);
        wait(cx, "R3 deferred when focus returned during parse", |cx| {
            editor.read_with(cx, |editor, _| editor.has_external())
        });
        editor.read_with(cx, |editor, _| {
            assert!(
                editor
                    .document_body()
                    .is_some_and(|body| body.contains("Newer Remote R2")),
                "R3 must not overwrite editor while focused"
            );
        });
        window
            .update(cx, |editor, window, cx| {
                editor.init.return_focus.focus(window, cx);
            })
            .unwrap();
        draw(cx);
        wait(cx, "R3 applies on subsequent blur", |cx| {
            editor.read_with(cx, |editor, _| {
                editor
                    .document_body()
                    .is_some_and(|body| body.contains("Deferred Remote R3"))
                    && !editor.has_external()
            })
        });

        drop(editor);
        cx.update(|cx| {
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap()
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn deferred_external_revision_is_cleared_when_sqlite_reverts_to_loaded_base_while_focused(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        execute(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Note')",
            vec![],
        );
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body, updated_at)
             VALUES ('s', 's', 'note', 'prosemirror_json', ?, '2026-01-01T00:00:01.000Z')",
            vec![json!(paragraph("Revision A"))],
        );
        let session = SessionId("s".into());
        let initial_a = block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();
        let initial_seq = initial_a
            .observed_seq
            .expect("loaded base has observed_seq");
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let window = cx.add_window(|window, cx| {
            let init = EditorInit {
                session_id: session,
                document: initial_a.clone(),
                return_focus: cx.focus_handle(),
            };
            EditorPane::new(context, init, window, cx)
        });
        let editor = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait(cx, "load", |cx| {
            editor.read_with(cx, |editor, _| editor.model.is_some())
        });
        {
            let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
            visual.update(|window, _| window.activate_window());
            visual.run_until_parked();
            visual.update(|window, cx| window.draw(cx).clear(cx));
        }
        let draw = |cx: &mut TestAppContext| {
            let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
            visual.update(|window, cx| window.draw(cx).clear(cx));
        };
        window
            .update(cx, |editor, window, cx| {
                editor.focus.focus(window, cx);
            })
            .unwrap();
        draw(cx);

        // Deliver B (same updated_at, newer observed_seq) while focused -> deferred.
        execute(
            &runtime,
            "UPDATE session_documents
             SET body = ?, updated_at = '2026-01-01T00:00:01.000Z'
             WHERE id = 's'",
            vec![json!(paragraph("Revision B"))],
        );
        wait(cx, "B deferred while focused", |cx| {
            editor.read_with(cx, |editor, _| editor.has_external())
        });
        let deferred_b = editor.read_with(cx, |editor, _| {
            assert!(
                editor
                    .document_body()
                    .is_some_and(|body| body.contains("Revision A"))
            );
            editor.current_external().unwrap().snapshot.clone()
        });
        assert!(deferred_b.body.contains("Revision B"));
        assert!(deferred_b.observed_seq.unwrap() > initial_seq);

        // Revert SQLite back to A with the exact same updated_at and body while still focused.
        execute(
            &runtime,
            "UPDATE session_documents
             SET body = ?, updated_at = '2026-01-01T00:00:01.000Z'
             WHERE id = 's'",
            vec![json!(paragraph("Revision A"))],
        );
        wait(cx, "revert to A supersedes deferred B", |cx| {
            editor.read_with(cx, |editor, _| {
                !editor.has_external()
                    && editor.init.document.observed_seq > deferred_b.observed_seq
            })
        });

        // Blurring must keep both the editor text and journal base at A (never applying B).
        window
            .update(cx, |editor, window, cx| {
                editor.init.return_focus.focus(window, cx);
            })
            .unwrap();
        draw(cx);
        cx.run_until_parked();
        editor.read_with(cx, |editor, _| {
            assert!(
                editor
                    .document_body()
                    .is_some_and(|body| body.contains("Revision A"))
            );
            assert!(editor.init.document.body.contains("Revision A"));
            assert!(editor.init.document.observed_seq > deferred_b.observed_seq);
            assert!(!editor.has_external());
            assert_eq!(editor.message, "");
            assert_eq!(
                editor
                    .journal
                    .as_ref()
                    .unwrap()
                    .rebase_if_clean(deferred_b.clone()),
                crate::editor::persistence::RebaseOutcome::Stale,
                "journal base must have advanced past superseded B"
            );
        });
        let clean_flush = editor.update(cx, |editor, _| editor.flush());
        block_on(clean_flush).unwrap().unwrap();

        // A follow-up local edit saves cleanly against SQLite holding A without conflict.
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = Document::parse(paragraph("Edited after revert").into())
                .and_then(|document| model.replace_all(document));
            editor.edited(before, result, cx);
        });
        let flush = editor.update(cx, |editor, _| editor.flush());
        block_on(flush).unwrap().unwrap();
        wait(cx, "follow-up edit saves cleanly", |cx| {
            editor.read_with(cx, |editor, _| !editor.is_dirty())
        });
        editor.read_with(cx, |editor, _| {
            assert!(
                editor
                    .document_body()
                    .is_some_and(|body| body.contains("Edited after revert"))
            );
            assert!(editor.init.document.body.contains("Edited after revert"));
            assert!(!editor.save_conflict());
        });

        drop(editor);
        cx.update(|cx| {
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap()
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn buffered_deletion_followed_by_newer_restore_unlocks_clean_and_preserves_dirty_draft(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        execute(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Note')",
            vec![],
        );
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body, updated_at)
             VALUES ('s', 's', 'note', 'prosemirror_json', ?, '2026-01-01T00:00:01.000Z')",
            vec![json!(paragraph("Original note"))],
        );
        let session = SessionId("s".into());
        let initial = block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let window = cx.add_window(|window, cx| {
            let init = EditorInit {
                session_id: session,
                document: initial.clone(),
                return_focus: cx.focus_handle(),
            };
            EditorPane::new(context, init, window, cx)
        });
        let editor = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait(cx, "load", |cx| {
            editor.read_with(cx, |editor, _| editor.model.is_some())
        });
        // Settle the initial watch delivery so our synthetic sequence numbers stay strictly above it.
        cx.run_until_parked();

        // 1. Clean restore: a buffered Absent locks the pane, an older Present stays rejected,
        // and a strictly newer restored Present unlocks it and allows saving again.
        // Obtain real monotonic sequences from the runtime so subsequent real DB writes stay
        // strictly ordered above these observations.
        let stale_present = block_on(
            runtime
                .load_document(initial.id.clone(), None, CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .unwrap();
        let deleted_seq = match block_on(
            runtime
                .load_document_observation(
                    DocumentId("missing-for-seq".into()),
                    None,
                    CancellationToken::new(),
                )
                .unwrap()
                .receive(),
        )
        .unwrap()
        {
            DocumentWatchEvent::Absent {
                observed_seq: Some(seq),
            } => seq,
            other => panic!("expected Absent with observed_seq, got {other:?}"),
        };
        let restored_same = block_on(
            runtime
                .load_document(initial.id.clone(), None, CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .unwrap();
        assert!(stale_present.observed_seq.unwrap() < deleted_seq);
        assert!(restored_same.observed_seq.unwrap() > deleted_seq);

        window
            .update(cx, |editor, window, cx| {
                editor.handle_watch_result(
                    Ok(DocumentWatchEvent::Absent {
                        observed_seq: Some(deleted_seq),
                    }),
                    window,
                    cx,
                );
                assert!(editor.is_remotely_deleted());
                assert!(editor.is_read_only());

                editor.handle_watch_result(
                    Ok(DocumentWatchEvent::Present(stale_present)),
                    window,
                    cx,
                );
                assert!(
                    editor.is_remotely_deleted() && editor.is_read_only(),
                    "present observation older than deletion must not unlock a deleted note"
                );

                editor.handle_watch_result(
                    Ok(DocumentWatchEvent::Present(restored_same)),
                    window,
                    cx,
                );
                assert!(!editor.is_remotely_deleted());
                assert!(!editor.is_read_only());
                assert_eq!(editor.message, "");
            })
            .unwrap();

        // Follow-up local edit saves cleanly; a delayed stale Absent after that save is ignored.
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = Document::parse(paragraph("After clean restore").into())
                .and_then(|document| model.replace_all(document));
            editor.edited(before, result, cx);
        });
        let flush = editor.update(cx, |editor, _| editor.flush());
        block_on(flush).unwrap().unwrap();
        wait(cx, "clean edit after restore saves", |cx| {
            editor.read_with(cx, |editor, _| !editor.is_dirty())
        });
        window
            .update(cx, |editor, window, cx| {
                editor.handle_watch_result(
                    Ok(DocumentWatchEvent::Absent {
                        observed_seq: Some(deleted_seq),
                    }),
                    window,
                    cx,
                );
                assert!(
                    !editor.is_remotely_deleted() && !editor.is_read_only(),
                    "stale Absent older than saved snapshot must be ignored"
                );
            })
            .unwrap();

        // 2. Dirty-draft restore: tombstone while dirty causes save conflict + remote deletion;
        // restoring with different remote content unlocks into SaveConflict without overwriting
        // the unsaved local draft, and Keep this version persists the local draft.
        execute(
            &runtime,
            "UPDATE session_documents
             SET deleted_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = 's'",
            vec![],
        );
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = Document::parse(paragraph("Unsaved local draft").into())
                .and_then(|document| model.replace_all(document));
            editor.edited(before, result, cx);
        });
        let failed_flush = editor.update(cx, |editor, _| editor.flush());
        assert!(matches!(
            block_on(failed_flush).unwrap(),
            Err(ServiceError::Conflict)
        ));
        wait(cx, "remotely deleted while dirty", |cx| {
            editor.read_with(cx, |editor, _| {
                editor.is_remotely_deleted() && editor.is_dirty()
            })
        });
        execute(
            &runtime,
            "UPDATE session_documents
             SET deleted_at = NULL, body = ?,
                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+2 seconds')
             WHERE id = 's'",
            vec![json!(paragraph("Restored remote text"))],
        );
        wait(
            cx,
            "restored dirty note transitions to SaveConflict",
            |cx| {
                editor.read_with(cx, |editor, _| {
                    !editor.is_remotely_deleted()
                        && !editor.is_read_only()
                        && editor.save_conflict()
                })
            },
        );
        editor.read_with(cx, |editor, _| {
            let body = editor.document_body().unwrap();
            assert!(
                body.contains("Unsaved local draft"),
                "restoring a deleted note must never silently overwrite an unsaved local draft: {body}"
            );
            assert!(editor.is_dirty());
        });
        editor.update(cx, |editor, cx| editor.keep_draft(cx));
        wait(cx, "kept local draft persists over restored row", |cx| {
            editor.read_with(cx, |editor, _| {
                !editor.is_dirty() && !editor.save_conflict()
            })
        });
        let stored = execute(
            &runtime,
            "SELECT body FROM session_documents WHERE id = 's'",
            vec![],
        )[0]["body"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(stored.contains("Unsaved local draft"), "{stored}");

        drop(editor);
        cx.update(|cx| {
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap()
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn watch_revert_to_pane_base_after_journal_saves_reconciles_when_saved_event_arrives(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        execute(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Note')",
            vec![],
        );
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body, updated_at)
             VALUES ('s', 's', 'note', 'prosemirror_json', ?, '2026-01-01T00:00:01.000Z')",
            vec![json!(paragraph("Revision A"))],
        );
        let session = SessionId("s".into());
        let initial_a = block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let window = cx.add_window(|window, cx| {
            let init = EditorInit {
                session_id: session,
                document: initial_a.clone(),
                return_focus: cx.focus_handle(),
            };
            EditorPane::new(context, init, window, cx)
        });
        let editor = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait(cx, "load", |cx| {
            editor.read_with(cx, |editor, _| editor.model.is_some())
        });
        // Blur so clean deferred revisions reconcile automatically once Saved(B) settles.
        window
            .update(cx, |editor, window, cx| {
                editor.init.return_focus.focus(window, cx);
            })
            .unwrap();
        cx.run_until_parked();

        // Edit locally to B and flush SaveJournal on its worker thread WITHOUT pumping the UI
        // event loop, so journal.base has already moved to B while the pane still holds base A.
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = Document::parse(paragraph("Revision B").into())
                .and_then(|document| model.replace_all(document));
            editor.edited(before, result, cx);
        });
        let flush = editor.update(cx, |editor, _| editor.flush());
        block_on(flush).unwrap().unwrap();
        let (_, saved_b) = editor
            .read_with(cx, |editor, _| editor.saved_snapshot())
            .expect("journal must have committed B");
        assert!(saved_b.body.contains("Revision B"));
        editor.read_with(cx, |editor, _| {
            assert!(
                editor.init.document.body.contains("Revision A"),
                "pane must still hold base A before Saved(B) is drained"
            );
            assert!(editor.is_dirty());
        });

        // Revert SQLite back to A (identical body + updated_at) and deliver that newer watch
        // observation BEFORE SaveEvent::Saved(B) is processed by the pane.
        execute(
            &runtime,
            "UPDATE session_documents
             SET body = ?, updated_at = '2026-01-01T00:00:01.000Z'
             WHERE id = 's'",
            vec![json!(paragraph("Revision A"))],
        );
        let reverted_a = block_on(
            runtime
                .load_document(initial_a.id.clone(), None, CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .unwrap();
        assert!(reverted_a.same_revision_content(&initial_a));
        assert!(reverted_a.observed_seq.unwrap() > saved_b.observed_seq.unwrap());

        editor.update(cx, |editor, cx| {
            editor.remote_revision(reverted_a.clone(), cx);
            assert!(
                editor.has_external(),
                "revert to A must be retained when journal base has already moved to B"
            );
        });

        // Pumping the UI now drains Saved(B), which must reconcile cleanly to the newer revert A
        // instead of staying clean at B while SQLite holds A.
        wait(cx, "Saved(B) reconciles to newer revert A", |cx| {
            editor.read_with(cx, |editor, _| {
                !editor.is_dirty()
                    && !editor.has_external()
                    && editor
                        .document_body()
                        .is_some_and(|body| body.contains("Revision A"))
                    && editor.init.document.body.contains("Revision A")
            })
        });
        editor.read_with(cx, |editor, _| {
            assert!(editor.init.document.observed_seq >= reverted_a.observed_seq);
            assert_eq!(editor.message, "");
        });

        // A follow-up edit saves cleanly against SQLite holding A without conflict.
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = Document::parse(paragraph("Revision C").into())
                .and_then(|document| model.replace_all(document));
            editor.edited(before, result, cx);
        });
        let flush_c = editor.update(cx, |editor, _| editor.flush());
        block_on(flush_c).unwrap().unwrap();
        wait(cx, "follow-up edit C saves cleanly", |cx| {
            editor.read_with(cx, |editor, _| !editor.is_dirty())
        });
        let stored = execute(
            &runtime,
            "SELECT body FROM session_documents WHERE id = 's'",
            vec![],
        )[0]["body"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(stored.contains("Revision C"), "{stored}");

        drop(editor);
        cx.update(|cx| {
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap()
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn conflict_recovery_changing_document_id_resets_attachment_import_ownership(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();

        for (keep, session_str, remote_doc_str) in [
            (true, "sess-keep", "remote-doc-keep"),
            (false, "sess-use", "remote-doc-use"),
        ] {
            execute(
                &runtime,
                "INSERT INTO sessions (id, title) VALUES (?, 'Unsaved Memo')",
                vec![json!(session_str)],
            );
            let session = SessionId(session_str.into());
            let unsaved = DocumentSnapshot::unsaved_note(session.clone());
            let old_doc_id = unsaved.id.clone();
            let context = LaneContext {
                runtime: runtime.clone(),
            };
            let window = cx.add_window(|window, cx| {
                let init = EditorInit {
                    session_id: session.clone(),
                    document: unsaved,
                    return_focus: cx.focus_handle(),
                };
                EditorPane::new(context, init, window, cx)
            });
            let editor = window.update(cx, |_, _, cx| cx.entity()).unwrap();
            wait(cx, "load unsaved memo", |cx| {
                editor.read_with(cx, |editor, _| editor.model.is_some())
            });

            // Start an attachment import under the unsaved document ID before conflict recovery.
            let old_epoch = editor.update(cx, |editor, _| {
                let epoch = editor.attachment_epoch;
                editor.begin_attachment_import(epoch);
                assert!(editor.is_attachment_importing());
                epoch
            });

            // A concurrent writer creates this session's memo under a different DocumentId.
            execute(
                &runtime,
                "INSERT INTO session_documents (id, session_id, kind, body_format, body)
                 VALUES (?, ?, 'note', 'prosemirror_json', ?)",
                vec![
                    json!(remote_doc_str),
                    json!(session_str),
                    json!(paragraph("Remote created")),
                ],
            );

            editor.update(cx, |editor, cx| {
                let model = editor.model.as_mut().unwrap();
                let before = model.revision;
                let result = Document::parse(paragraph("Local draft").into())
                    .and_then(|document| model.replace_all(document));
                editor.edited(before, result, cx);
            });
            let failed_flush = editor.update(cx, |editor, _| editor.flush());
            assert!(matches!(
                block_on(failed_flush).unwrap(),
                Err(ServiceError::Conflict)
            ));
            wait(cx, "conflict ready", |cx| {
                editor.read_with(cx, |editor, _| editor.save_conflict())
            });

            let expected_id = DocumentId(remote_doc_str.into());
            editor.update(cx, |editor, cx| {
                if keep {
                    editor.keep_draft(cx);
                } else {
                    editor.use_external(cx);
                }
            });
            wait(cx, "adopted new document id", |cx| {
                editor.read_with(cx, |editor, _| {
                    editor.init.document.id == expected_id
                        && !editor.save_conflict()
                        && !editor.is_dirty()
                })
            });

            // Adopting the stored DocumentId must immediately clear old import ownership while
            // still rejecting late callbacks for the old DocumentId.
            let stale_preview = crate::editor::AttachmentPreview {
                id: "stale-att".into(),
                name: "stale.png".into(),
                mime: "image/png".into(),
                size: 16,
                path: Arc::new(directory.path().join("stale.png")),
                backup: None,
            };
            editor.update(cx, |editor, cx| {
                assert!(!editor.is_attachment_importing());
                assert_ne!(editor.attachment_epoch, old_epoch);
                editor.finish_picker_attachment_import(
                    old_epoch,
                    &old_doc_id,
                    Ok(Some(stale_preview)),
                    cx,
                );
                assert!(!editor.is_attachment_importing());
                assert!(editor.pending_attachment_previews().is_empty());
                assert!(
                    !editor.document_body().unwrap().contains("stale-att"),
                    "late callback for old DocumentId must remain rejected"
                );
            });

            drop(editor);
            cx.update(|cx| {
                window
                    .update(cx, |_, window, _| window.remove_window())
                    .unwrap()
            });
        }

        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn pending_ime_edit_survives_remote_deletion_and_restore_to_storage(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler;

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        execute(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Note')",
            vec![],
        );
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body, updated_at)
             VALUES ('s', 's', 'note', 'prosemirror_json', ?, '2026-01-01T00:00:01.000Z')",
            vec![json!(paragraph("Original"))],
        );
        let session = SessionId("s".into());
        let initial = block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let window = cx.add_window(|window, cx| {
            let init = EditorInit {
                session_id: session,
                document: initial,
                return_focus: cx.focus_handle(),
            };
            EditorPane::new(context, init, window, cx)
        });
        let editor = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait(cx, "load", |cx| {
            editor.read_with(cx, |editor, _| editor.model.is_some())
        });
        cx.run_until_parked();

        // Enter JournalStatus::Failed with revision 1.
        execute(
            &runtime,
            "CREATE TRIGGER fail_first_save BEFORE UPDATE ON session_documents
             WHEN NEW.body LIKE '%Draft 1%'
             BEGIN
               SELECT RAISE(ABORT, 'simulated transient io failure');
             END",
            vec![],
        );
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = Document::parse(paragraph("Draft 1").into())
                .and_then(|document| model.replace_all(document));
            editor.edited(before, result, cx);
        });
        let failed_flush = editor.update(cx, |editor, _| editor.flush());
        assert!(matches!(
            block_on(failed_flush).unwrap(),
            Err(ServiceError::Failed(_))
        ));
        wait(cx, "save error", |cx| {
            editor.read_with(cx, |editor, _| editor.shows_retry_save())
        });

        // Compose IME text into revision 2, lock, and unmark so publication stays pending.
        window
            .update(cx, |editor, window, cx| {
                let end = editor.model.as_ref().unwrap().document.edge_caret(true);
                editor
                    .model
                    .as_mut()
                    .unwrap()
                    .select(crate::editor::model::Selection::caret(end));
                EntityInputHandler::replace_and_mark_text_in_range(
                    editor, None, " 漢", None, window, cx,
                );
                editor.lock_read_only(crate::editor::EditorReadOnlyReason::WritersPaused, cx);
                EntityInputHandler::unmark_text(editor, window, cx);
                assert!(!editor.model.as_ref().unwrap().composing());
                assert!(editor.pending_composition_publish);
            })
            .unwrap();

        // Remote deletion keeps the unpublished IME edit pending while still refusing writes.
        execute(
            &runtime,
            "UPDATE session_documents
             SET deleted_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = 's'",
            vec![],
        );
        wait(cx, "remotely deleted", |cx| {
            editor.read_with(cx, |editor, _| {
                editor.is_remotely_deleted() && editor.is_dirty()
            })
        });
        editor.read_with(cx, |editor, _| {
            assert!(editor.is_read_only());
            assert!(editor.pending_composition_publish);
        });
        let mut deleted_flush = editor.update(cx, |editor, _| editor.flush());
        assert!(
            matches!(
                deleted_flush.try_recv(),
                Ok(Some(Err(ServiceError::Conflict)))
            ),
            "flush must keep refusing writes while remotely deleted"
        );

        // Restoring the row leaves SaveError locked until the external read-only lock clears,
        // then publishes the pending IME revision so retry persists the composed text.
        execute(&runtime, "DROP TRIGGER fail_first_save", vec![]);
        execute(
            &runtime,
            "UPDATE session_documents SET deleted_at = NULL WHERE id = 's'",
            vec![],
        );
        wait(cx, "restored to SaveError", |cx| {
            editor.read_with(cx, |editor, _| {
                !editor.is_remotely_deleted() && editor.shows_retry_save()
            })
        });
        editor.read_with(cx, |editor, _| {
            assert!(
                editor.is_read_only() && editor.pending_composition_publish,
                "external read-only lock must keep pending IME edit deferred until unlock"
            );
        });
        editor.update(cx, |editor, cx| {
            editor.unlock_read_only(crate::editor::EditorReadOnlyReason::WritersPaused, cx);
            assert!(!editor.is_read_only());
            assert!(!editor.pending_composition_publish);
            editor.retry_save(cx);
        });
        wait(cx, "retried save persists composed revision", |cx| {
            editor.read_with(cx, |editor, _| {
                !editor.is_dirty() && !editor.shows_retry_save()
            })
        });
        let stored = execute(
            &runtime,
            "SELECT body FROM session_documents WHERE id = 's'",
            vec![],
        )[0]["body"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            stored.contains("Draft 1 漢"),
            "restored IME composition must reach storage on retry: {stored}"
        );

        drop(editor);
        cx.update(|cx| {
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap()
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn first_save_conflict_stays_editable_and_retryable_when_competing_memo_vanishes(
        cx: &mut TestAppContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();

        // 1. Competing memo disappears before fetch_conflict: editor stays editable and retry_save
        // creates and persists the draft.
        execute(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s1', 'Unsaved 1')",
            vec![],
        );
        let session_1 = SessionId("s1".into());
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let window_1 = cx.add_window(|window, cx| {
            let init = EditorInit {
                session_id: session_1.clone(),
                document: DocumentSnapshot::unsaved_note(session_1),
                return_focus: cx.focus_handle(),
            };
            EditorPane::new(context.clone(), init, window, cx)
        });
        let editor_1 = window_1.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait(cx, "load unsaved memo 1", |cx| {
            editor_1.read_with(cx, |editor, _| editor.model.is_some())
        });
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body)
             VALUES ('competing-1', 's1', 'note', 'prosemirror_json', ?)",
            vec![json!(paragraph("Competing memo"))],
        );
        editor_1.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = Document::parse(paragraph("Unsaved draft").into())
                .and_then(|document| model.replace_all(document));
            editor.edited(before, result, cx);
        });
        let failed_flush_1 = editor_1.update(cx, |editor, _| editor.flush());
        assert!(matches!(
            block_on(failed_flush_1).unwrap(),
            Err(ServiceError::Conflict)
        ));
        // Delete the competing memo before the UI drains SaveEvent::Failed and runs fetch_conflict.
        execute(
            &runtime,
            "UPDATE session_documents
             SET deleted_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = 'competing-1'",
            vec![],
        );
        wait(cx, "absent conflict becomes retryable", |cx| {
            editor_1.read_with(cx, |editor, _| editor.shows_retry_save())
        });
        editor_1.read_with(cx, |editor, _| {
            assert!(!editor.is_remotely_deleted());
            assert!(!editor.is_read_only());
            assert!(editor.can_mutate_document());
            assert!(!editor.save_conflict());
            assert!(editor.is_dirty());
        });
        editor_1.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = Document::parse(paragraph("Unsaved draft edited").into())
                .and_then(|document| model.replace_all(document));
            editor.edited(before, result, cx);
            editor.retry_save(cx);
        });
        wait(cx, "retry creates unsaved memo", |cx| {
            editor_1.read_with(cx, |editor, _| {
                !editor.is_dirty() && !editor.shows_retry_save()
            })
        });
        let stored_1 = execute(
            &runtime,
            "SELECT body FROM session_documents
             WHERE session_id = 's1' AND kind = 'note' AND deleted_at IS NULL",
            vec![],
        )[0]["body"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(stored_1.contains("Unsaved draft edited"), "{stored_1}");
        drop(editor_1);
        cx.update(|cx| {
            window_1
                .update(cx, |_, window, _| window.remove_window())
                .unwrap()
        });

        // 2. If another competing memo reappears before retry_save, the create-only guard still
        // produces SaveConflict instead of overwriting it.
        execute(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s2', 'Unsaved 2')",
            vec![],
        );
        let session_2 = SessionId("s2".into());
        let window_2 = cx.add_window(|window, cx| {
            let init = EditorInit {
                session_id: session_2.clone(),
                document: DocumentSnapshot::unsaved_note(session_2),
                return_focus: cx.focus_handle(),
            };
            EditorPane::new(context, init, window, cx)
        });
        let editor_2 = window_2.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait(cx, "load unsaved memo 2", |cx| {
            editor_2.read_with(cx, |editor, _| editor.model.is_some())
        });
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body)
             VALUES ('competing-2', 's2', 'note', 'prosemirror_json', ?)",
            vec![json!(paragraph("First competing"))],
        );
        editor_2.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = Document::parse(paragraph("Local draft 2").into())
                .and_then(|document| model.replace_all(document));
            editor.edited(before, result, cx);
        });
        let failed_flush_2 = editor_2.update(cx, |editor, _| editor.flush());
        assert!(matches!(
            block_on(failed_flush_2).unwrap(),
            Err(ServiceError::Conflict)
        ));
        execute(
            &runtime,
            "UPDATE session_documents
             SET deleted_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = 'competing-2'",
            vec![],
        );
        wait(cx, "absent conflict 2 becomes retryable", |cx| {
            editor_2.read_with(cx, |editor, _| editor.shows_retry_save())
        });
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body)
             VALUES ('reappeared-2', 's2', 'note', 'prosemirror_json', ?)",
            vec![json!(paragraph("Reappeared remote memo"))],
        );
        editor_2.update(cx, |editor, cx| editor.retry_save(cx));
        wait(
            cx,
            "reappeared memo conflicts instead of being overwritten",
            |cx| editor_2.read_with(cx, |editor, _| editor.save_conflict()),
        );
        let stored_2 = execute(
            &runtime,
            "SELECT body FROM session_documents WHERE id = 'reappeared-2'",
            vec![],
        )[0]["body"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            stored_2.contains("Reappeared remote memo"),
            "create-only guard must not overwrite a reappeared memo: {stored_2}"
        );

        drop(editor_2);
        cx.update(|cx| {
            window_2
                .update(cx, |_, window, _| window.remove_window())
                .unwrap()
        });
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn merge_external_rejects_stale_ancestor_when_journal_base_advances(cx: &mut TestAppContext) {
        let three_paragraphs = |a: &str, b: &str, c: &str| {
            json!({"type": "doc", "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": a}]},
                {"type": "paragraph", "content": [{"type": "text", "text": b}]},
                {"type": "paragraph", "content": [{"type": "text", "text": c}]}
            ]})
            .to_string()
        };

        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        execute(
            &runtime,
            "INSERT INTO sessions (id, title) VALUES ('s', 'Note')",
            vec![],
        );
        execute(
            &runtime,
            "INSERT INTO session_documents (id, session_id, kind, body_format, body, updated_at)
             VALUES ('s', 's', 'note', 'prosemirror_json', ?, '2026-01-01T00:00:01.000Z')",
            vec![json!(three_paragraphs("Alpha", "Beta", "Gamma"))],
        );
        let session = SessionId("s".into());
        let initial = block_on(
            runtime
                .open_session(session.clone(), CancellationToken::new())
                .unwrap()
                .receive(),
        )
        .unwrap()
        .note
        .unwrap();
        let context = LaneContext {
            runtime: runtime.clone(),
        };
        let window = cx.add_window(|window, cx| {
            let init = EditorInit {
                session_id: session.clone(),
                document: initial.clone(),
                return_focus: cx.focus_handle(),
            };
            EditorPane::new(context, init, window, cx)
        });
        let editor = window.update(cx, |_, _, cx| cx.entity()).unwrap();
        wait(cx, "load", |cx| {
            editor.read_with(cx, |editor, _| editor.model.is_some())
        });
        cx.run_until_parked();

        // Keep queued revision 2 from auto-committing if debounce elapses before retry; allows
        // both revision 1 ([Alpha 1, Beta, Gamma]) and the true merge ([Alpha, Beta remote, Gamma 2]).
        execute(
            &runtime,
            "CREATE TRIGGER block_unmerged_rev2 BEFORE UPDATE ON session_documents
             WHEN NEW.body LIKE '%Alpha 1%' AND NEW.body LIKE '%Gamma 2%'
             BEGIN
               SELECT RAISE(ABORT, 'block unmerged rev2');
             END",
            vec![],
        );

        // Hold revision 1 in-flight on the runtime worker so journal.base is still [Alpha, Beta, Gamma].
        let (release, resume) = futures::channel::oneshot::channel::<()>();
        let gate = runtime
            .submit(move |_| async move {
                let _ = resume.await;
                Ok(())
            })
            .unwrap();
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = Document::parse(three_paragraphs("Alpha 1", "Beta", "Gamma").into())
                .and_then(|document| model.replace_all(document));
            editor.edited(before, result, cx);
        });
        let first_flush = editor.update(cx, |editor, _| editor.flush());
        let spin_start = Instant::now();
        while !editor.read_with(cx, |editor, _| editor.journal.as_ref().unwrap().is_saving()) {
            assert!(
                spin_start.elapsed() < Duration::from_secs(5),
                "save worker did not enter Saving"
            );
            std::thread::yield_now();
        }

        // Queue revision 2 ([Alpha 1, Beta, Gamma 2]) and attach a remote revision that reverts
        // block 1 to Alpha while editing block 2 to Beta remote.
        let remote_body = three_paragraphs("Alpha", "Beta remote", "Gamma");
        let synthetic_remote = DocumentSnapshot {
            id: initial.id.clone(),
            session_id: session,
            body_format: "prosemirror_json".into(),
            body: remote_body.clone().into(),
            updated_at: "2099-01-01T00:00:00.000Z".into(),
            observed_seq: None,
        };
        editor.update(cx, |editor, cx| {
            let model = editor.model.as_mut().unwrap();
            let before = model.revision;
            let result = Document::parse(three_paragraphs("Alpha 1", "Beta", "Gamma 2").into())
                .and_then(|document| model.replace_all(document));
            editor.edited(before, result, cx);
            editor.remote_revision(synthetic_remote, cx);
            assert!(editor.shows_merge_external());
            // Starts merge capturing ancestor [Alpha, Beta, Gamma] before rev 1 commits.
            editor.merge_external(cx);
        });

        // Advance journal.base to [Alpha 1, Beta, Gamma] BEFORE apply_merge runs on the UI thread.
        release.send(()).unwrap();
        block_on(gate.receive()).unwrap();
        block_on(first_flush).unwrap().unwrap();
        editor.read_with(cx, |editor, _| {
            let journal = editor.journal.as_ref().unwrap();
            assert!(journal.base().body.contains("Alpha 1"));
            assert!(!journal.is_saving());
        });

        // Pumping the UI must reject the stale merge (StaleBase) and retain both drafts for retry.
        wait(cx, "stale merge rejected", |cx| {
            editor.read_with(cx, |editor, _| editor.message.contains("base changed"))
        });
        editor.read_with(cx, |editor, _| {
            let body = editor.document_body().unwrap();
            assert!(
                body.contains("Alpha 1") && body.contains("Gamma 2"),
                "{body}"
            );
            assert!(
                !body.contains("Beta remote"),
                "stale merge must not overwrite local draft: {body}"
            );
            assert!(editor.shows_merge_external());
            assert!(editor.is_dirty());
        });

        // Let revision 2's debounced save hit the trigger before the remote revert lands. Landing
        // after it, the save loses its CAS instead, and the save-conflict banner replaces merge.
        wait(cx, "revision 2 autosave is blocked", |cx| {
            editor.read_with(cx, |editor, _| {
                editor.shows_retry_save() && editor.shows_merge_external()
            })
        });

        // Persist the remote revert in SQLite, let watch deliver it, and retry merge_external:
        // with the unchanged journal base [Alpha 1, Beta, Gamma], the retry succeeds and keeps
        // the remote revert to Alpha ([Alpha, Beta remote, Gamma 2]).
        execute(
            &runtime,
            "UPDATE session_documents
             SET body = ?, updated_at = '2099-01-01T00:00:01.000Z'
             WHERE id = 's'",
            vec![json!(remote_body)],
        );
        wait(cx, "watch delivers live remote revert", |cx| {
            editor.read_with(cx, |editor, _| {
                editor
                    .current_external()
                    .is_some_and(|ext| ext.snapshot.observed_seq.is_some())
            })
        });
        editor.update(cx, |editor, cx| editor.merge_external(cx));
        wait(cx, "retried merge succeeds and saves", |cx| {
            editor.read_with(cx, |editor, _| !editor.is_dirty() && !editor.has_external())
        });
        let stored = execute(
            &runtime,
            "SELECT body FROM session_documents WHERE id = 's'",
            vec![],
        )[0]["body"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(
            stored.contains("Alpha")
                && !stored.contains("Alpha 1")
                && stored.contains("Beta remote")
                && stored.contains("Gamma 2"),
            "retried merge against current base must preserve remote revert: {stored}"
        );

        drop(editor);
        cx.update(|cx| {
            window
                .update(cx, |_, window, _| window.remove_window())
                .unwrap()
        });
        block_on(runtime.shutdown()).unwrap();
    }
}
