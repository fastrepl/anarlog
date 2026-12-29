use desktop_runtime::{RuntimeHandle, SaveDocument, ServiceError};
use gpui::{
    Context, Entity, FocusHandle, KeyDownEvent, Render, ScrollHandle, SharedString, Task, Window,
    div, prelude::*, px,
};
use serde_json::{Value, json};

use super::{SharingCloud, popover::icon};
use crate::{
    product::{
        account,
        cloud::resources::{ResourceKind, SharedResource},
    },
    ui::{a11y::Accessible, input::TextInput, theme::theme},
    workspace::{
        folders,
        resource_list::{
            dialog_button, glass_dialog, list_row, modal, row_label, scroll_into_view,
        },
    },
};

pub struct SharedLibrary {
    runtime: RuntimeHandle,
    kind: ResourceKind,
    search: Entity<TextInput>,
    scroll: ScrollHandle,
    reveal: Option<FocusHandle>,
    resources: Vec<SharedResource>,
    loading: Task<()>,
    selected: Option<SharedResource>,
    dialog_focus: FocusHandle,
    return_focus: Option<FocusHandle>,
    importing: bool,
    error: Option<SharedString>,
    _subscriptions: Vec<gpui::Subscription>,
}

impl SharedLibrary {
    pub fn new(
        runtime: RuntimeHandle,
        kind: ResourceKind,
        search: Entity<TextInput>,
        scroll: ScrollHandle,
        cx: &mut Context<Self>,
    ) -> Self {
        let subscriptions = vec![
            cx.observe(&search, |_, _, cx| cx.notify()),
            cx.observe_global::<account::Account>(|this, cx| this.load(cx)),
        ];
        let mut this = Self {
            runtime,
            kind,
            search,
            scroll,
            reveal: None,
            resources: Vec::new(),
            loading: Task::ready(()),
            selected: None,
            dialog_focus: cx.focus_handle(),
            return_focus: None,
            importing: false,
            error: None,
            _subscriptions: subscriptions,
        };
        this.load(cx);
        this
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        let cloud = cx
            .try_global::<SharingCloud>()
            .map(|cloud| cloud.0.clone())
            .filter(|_| account::current(cx).signed_in());
        let Some(cloud) = cloud else {
            self.loading = Task::ready(());
            self.set_resources(Vec::new());
            cx.notify();
            return;
        };
        let kind = self.kind;
        self.loading = cx.spawn(async move |this, cx| {
            let resources = cloud.shared_resources(kind).await.unwrap_or_default();
            let _ = this.update(cx, |this, cx| {
                this.set_resources(resources);
                cx.notify();
            });
        });
    }

    fn set_resources(&mut self, resources: Vec<SharedResource>) {
        self.resources = resources.into_iter().filter(|r| !r.owned).collect();
        let resources = &self.resources;
        self.selected
            .take_if(|selected| !resources.iter().any(|r| r.share_id == selected.share_id));
    }

    fn matching(&self, cx: &gpui::App) -> impl Iterator<Item = &SharedResource> {
        let query = self.search.read(cx).buffer.text.trim().to_lowercase();
        self.resources.iter().filter(move |resource| {
            query.is_empty() || resource.title.to_lowercase().contains(&query)
        })
    }

    pub fn has_matches(&self, cx: &gpui::App) -> bool {
        self.matching(cx).next().is_some()
    }

    pub fn reveal_focused(&mut self, window: &Window, cx: &gpui::App) {
        self.reveal = window.focused(cx);
    }

    fn open(
        &mut self,
        resource: SharedResource,
        row: FocusHandle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.importing {
            return;
        }
        self.selected = Some(resource);
        self.error = None;
        self.return_focus = Some(row);
        self.dialog_focus.focus(window, cx);
        cx.notify();
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.importing {
            return;
        }
        if self.dialog_focus.contains_focused(window, cx)
            && let Some(row) = self
                .return_focus
                .take()
                .filter(|row| row.is_rendered(window))
        {
            row.focus(window, cx);
        }
        self.selected = None;
        cx.notify();
    }

    fn dialog_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let modifiers = event.keystroke.modifiers;
        if modifiers.control || modifiers.alt || modifiers.platform || modifiers.function {
            return;
        }
        match event.keystroke.key.as_str() {
            "escape" => self.close(window, cx),
            "tab" => loop {
                if modifiers.shift {
                    window.focus_prev(cx);
                } else {
                    window.focus_next(cx);
                }
                if self.dialog_focus.contains_focused(window, cx) {
                    break;
                }
            },
            _ => {}
        }
    }

    fn import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(resource) = self.selected.clone() else {
            return;
        };
        self.importing = true;
        self.error = None;
        let runtime = self.runtime.clone();
        let kind = self.kind;
        cx.spawn_in(window, async move |this, cx| {
            let result = match kind {
                ResourceKind::Folder => import_folder(&runtime, &resource.payload).await,
                ResourceKind::Template => import_template(&runtime, &resource.payload).await,
                ResourceKind::Automation => import_automation(&runtime, &resource.payload).await,
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.importing = false;
                match result {
                    Ok(()) => this.close(window, cx),
                    Err(error) => this.error = Some(error.to_string().into()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

pub fn describe(kind: ResourceKind, resource: &SharedResource) -> String {
    let count = |items: &Value, one: &str, many: &str| {
        let count = items.as_array().map_or(0, Vec::len);
        format!(
            "{count} {} shared by {}",
            if count == 1 { one } else { many },
            resource.owner_email
        )
    };
    match kind {
        ResourceKind::Folder => count(&resource.payload["notes"], "note", "notes"),
        ResourceKind::Template => resource.payload["template"]["description"]
            .as_str()
            .filter(|description| !description.is_empty())
            .map(Into::into)
            .unwrap_or_else(|| format!("Shared by {}", resource.owner_email)),
        ResourceKind::Automation => count(&resource.payload["workflow"]["steps"], "step", "steps"),
    }
}

pub fn available_path(name: &str, taken: &[String]) -> String {
    let name = name.trim().trim_matches('/');
    let name = if name.is_empty() {
        "Shared folder"
    } else {
        name
    };
    let free = |candidate: &str| !taken.iter().any(|path| path == candidate);
    if free(name) {
        return name.into();
    }
    let (prefix, last_segment) = match name.rsplit_once('/') {
        Some((parent, leaf)) => (format!("{parent}/"), leaf),
        None => (String::new(), name),
    };
    let prefix_len = prefix.chars().count();
    for index in 2u64.. {
        let suffix = format!(" {index}");
        let suffix_len = suffix.chars().count();
        let seg_budget = folders::MAX_FOLDER_SEGMENT_LENGTH.saturating_sub(suffix_len);
        let path_budget = folders::MAX_FOLDER_PATH_LENGTH.saturating_sub(prefix_len + suffix_len);
        let base_budget = seg_budget.min(path_budget);
        if base_budget == 0 {
            return String::new();
        }
        let truncated: String = last_segment.chars().take(base_budget).collect();
        let base = truncated.trim_end();
        let base = if base.is_empty() {
            "Shared".chars().take(base_budget).collect::<String>()
        } else {
            base.to_owned()
        };
        let candidate = format!("{prefix}{base}{suffix}");
        if free(&candidate) {
            return candidate;
        }
    }
    String::new()
}

fn failure(message: &str) -> ServiceError {
    ServiceError::Failed(message.to_owned().into())
}

async fn import_folder(runtime: &RuntimeHandle, payload: &Value) -> desktop_runtime::Result<()> {
    let taken = runtime
        .read(
            desktop_runtime::CancellationToken::new(),
            |services| async move {
                let rows = services
                    .executor
                    .execute(folders::ALL_PATHS_SQL.into(), Vec::new())
                    .await
                    .map_err(|error| failure(&error.to_string()))?;
                Ok(folders::decode_library(&rows)
                    .paths
                    .into_iter()
                    .map(|path| path.to_string())
                    .collect::<Vec<_>>())
            },
        )?
        .receive()
        .await?;
    let notes = payload["notes"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let root = available_path(payload["path"].as_str().unwrap_or_default(), &taken);
    if folders::validate_folder_path(&root).as_deref() != Some(root.as_str()) {
        return Err(failure(
            "This shared folder has a path that can't be imported",
        ));
    }
    let mut destinations = Vec::with_capacity(notes.len());
    for note in notes {
        let folder = match note["relativeFolderPath"]
            .as_str()
            .filter(|path| !path.is_empty())
        {
            Some(relative) => format!("{root}/{relative}"),
            None => root.clone(),
        };
        if folders::validate_folder_path(&folder).as_deref() != Some(folder.as_str()) {
            return Err(failure(
                "A note in this shared folder is nested too deeply to import",
            ));
        }
        destinations.push(folder);
    }
    let root = folders::create_exact(runtime, root.into())?
        .receive()
        .await?;
    if let Some(instructions) = payload["instructions"]
        .as_str()
        .filter(|text| !text.is_empty())
    {
        folders::update(
            runtime,
            root.clone().into(),
            folders::Update::Instructions(instructions.into()),
        )?
        .receive()
        .await?;
    }
    for (note, folder) in notes.iter().zip(destinations) {
        let folder = if folder != *root {
            folders::create_exact(runtime, folder.into())?
                .receive()
                .await?
                .to_string()
        } else {
            folder
        };
        let title = note["title"].as_str().unwrap_or_default();
        let created = runtime.create_note(title.into())?.receive().await?;
        let id = created.summary.id.0.clone();
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "UPDATE sessions SET folder_path = ? WHERE id = ?".into(),
                        vec![json!(folder), json!(id)],
                    )
                    .await
                    .map_err(|error| failure(&error.to_string()))
            })?
            .receive()
            .await?;
        if let Some(base) = created.note {
            runtime
                .save_document(SaveDocument {
                    base,
                    body: note["body"].to_string().into(),
                })?
                .receive()
                .await?;
        }
    }
    Ok(())
}

async fn import_automation(
    runtime: &RuntimeHandle,
    payload: &Value,
) -> desktop_runtime::Result<()> {
    let workflow = payload["workflow"].clone();
    runtime
        .submit(move |services| async move {
            crate::workspace::automations::import_shared(&services.executor, &workflow).await
        })?
        .receive()
        .await?;
    Ok(())
}

async fn import_template(runtime: &RuntimeHandle, payload: &Value) -> desktop_runtime::Result<()> {
    let template = payload["template"].clone();
    if !template.is_object() {
        return Err(failure("This shared template is invalid"));
    }
    runtime
        .submit(move |services| async move {
            let encode = |value: &Value| (!value.is_null()).then(|| value.to_string());
            services
                .executor
                .execute(
                    "INSERT INTO templates (id, title, description, pinned, category, icon_json,
                       targets_json, sections_json, created_at, updated_at)
                     VALUES (?, ?, ?, 0, ?, COALESCE(?, '{\"type\":\"icon\",\"value\":\"notebook-tabs\",\"color\":\"#9ca3af\"}'),
                       ?, ?, strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), strftime('%Y-%m-%dT%H:%M:%SZ', 'now'))"
                        .into(),
                    vec![
                        json!(uuid::Uuid::new_v4().to_string()),
                        json!(template["title"].as_str().unwrap_or_default()),
                        json!(template["description"].as_str().unwrap_or_default()),
                        json!(template["category"].as_str()),
                        json!(encode(&template["icon"])),
                        json!(encode(&template["targets"])),
                        json!(encode(&template["sections"]).unwrap_or_else(|| "[]".into())),
                    ],
                )
                .await
                .map(|_| ())
                .map_err(|error| failure(&error.to_string()))
        })?
        .receive()
        .await
}

impl Render for SharedLibrary {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let available: Vec<SharedResource> = self.matching(cx).cloned().collect();
        if available.is_empty() {
            return div().into_any_element();
        }
        let glyph = match self.kind {
            ResourceKind::Folder => "sharing/Folder01Icon.svg",
            ResourceKind::Template => "sharing/FileTextIcon.svg",
            ResourceKind::Automation => "sharing/ZapIcon.svg",
        };
        let rows = available
            .into_iter()
            .map(|resource| {
                let detail = resource
                    .workspace_name
                    .clone()
                    .unwrap_or_else(|| resource.owner_email.clone());
                let id = SharedString::from(format!("shared-resource-{}", resource.share_id));
                let focus = window
                    .use_keyed_state(id.clone(), cx, |_, cx| cx.focus_handle().tab_stop(true))
                    .read(cx)
                    .clone();
                let revealed = self.reveal.as_ref() == Some(&focus);
                let view = cx.weak_entity();
                let pick = resource.clone();
                list_row(
                    id,
                    format!("{}, {detail}", resource.title),
                    false,
                    true,
                    colors,
                )
                .relative()
                .px(px(7.))
                .py(px(3.))
                .border_1()
                .border_color(gpui::transparent_black())
                .track_focus(&focus)
                .focus_visible(move |style| style.border_color(colors.ring))
                .a11y_press_when_uncovered()
                .when(revealed, |row| {
                    row.child(div().absolute().inset(px(-5.)).child(scroll_into_view(
                        self.scroll.clone(),
                        move |cx| {
                            let _ = view.update(cx, |this, cx| {
                                this.reveal = None;
                                cx.notify();
                            });
                        },
                    )))
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open(pick.clone(), focus.clone(), window, cx)
                }))
                .child(icon(glyph, 16., colors.muted_foreground))
                .child(row_label(
                    resource.title.clone(),
                    Some(detail.into()),
                    colors,
                ))
            })
            .collect::<Vec<_>>();
        div()
            .mt_2()
            .pt_2()
            .border_t_1()
            .border_color(colors.border.opacity(0.6))
            .flex()
            .flex_col()
            .gap(px(2.))
            .child(
                div()
                    .px_2()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(11.))
                    .line_height(px(16.5))
                    .font(crate::ui::theme::heading_font())
                    .text_color(colors.muted_foreground)
                    .child(icon("sharing/AddTeamIcon.svg", 14., colors.muted_foreground))
                    .child("SHARED WITH ME"),
            )
            .children(rows)
            .when_some(self.selected.clone(), |view, resource| {
                let importing = self.importing;
                view.child(modal(
                    window,
                    glass_dialog(colors)
                        .a11y_dialog(resource.title.to_string())
                        .track_focus(&self.dialog_focus)
                        .on_key_down(cx.listener(Self::dialog_key))
                        .text_color(colors.foreground)
                        .on_mouse_down_out(
                            cx.listener(|this, _, window, cx| this.close(window, cx)),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .text_center()
                                .child(
                                    div()
                                        .text_lg()
                                        .line_height(px(18.))
                                        .font(crate::ui::theme::heading_font())
                                        .child(resource.title.to_string()),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .line_height(px(20.))
                                        .text_color(colors.muted_foreground)
                                        .child(describe(self.kind, &resource)),
                                ),
                        )
                        .child(
                            div()
                                .text_xs()
                                .line_height(px(20.))
                                .text_color(colors.muted_foreground)
                                .child(crate::i18n::t(
                                    "This adds a copy you can edit without changing the shared item.",
                                    cx,
                                )),
                        )
                        .when_some(self.error.clone(), |view, error| {
                            view.child(
                                div()
                                    .text_xs()
                                    .text_color(colors.alert_foreground)
                                    .child(error),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .gap_2()
                                .child(
                                    dialog_button(
                                        "dialog-cancel",
                                        crate::i18n::t_static(
                                            crate::i18n::current_locale(cx),
                                            "Cancel",
                                        ),
                                        false,
                                        colors,
                                    )
                                    .tab_index(0)
                                    .flex_1()
                                    .when(!importing, |b| {
                                        b.on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.close(window, cx)
                                            }),
                                        )
                                    }),
                                )
                                .child(
                                    dialog_button(
                                        "shared-resource-import",
                                        crate::i18n::t_static(
                                            crate::i18n::current_locale(cx),
                                            "Add a copy",
                                        ),
                                        false,
                                        colors,
                                    )
                                    .tab_index(0)
                                    .flex_1()
                                    .h(px(36.))
                                    .text_sm()
                                    .when(importing, |b| b.opacity(0.5))
                                    .when(!importing, |b| {
                                        b.on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.import(window, cx)
                                            }),
                                        )
                                    }),
                                ),
                        )
                        .into_any_element(),
                ))
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn resource(payload: Value) -> SharedResource {
        SharedResource {
            share_id: "s".into(),
            source_id: "Research".into(),
            title: "Research".into(),
            owner_email: "maya@northwind.example".into(),
            general_workspace_id: None,
            workspace_name: None,
            owned: false,
            payload,
        }
    }

    #[test]
    fn descriptions_and_copy_names_follow_shipping() {
        assert_eq!(
            describe(ResourceKind::Folder, &resource(json!({"notes":[{}, {}]}))),
            "2 notes shared by maya@northwind.example"
        );
        assert_eq!(
            describe(ResourceKind::Folder, &resource(json!({"notes":[{}]}))),
            "1 note shared by maya@northwind.example"
        );
        assert_eq!(
            describe(
                ResourceKind::Template,
                &resource(json!({"template":{"description":"Hiring loop"}}))
            ),
            "Hiring loop"
        );
        assert_eq!(
            describe(ResourceKind::Template, &resource(json!({"template":{}}))),
            "Shared by maya@northwind.example"
        );
        let taken = vec!["Research".to_owned(), "Research 2".to_owned()];
        assert_eq!(available_path("Research", &taken), "Research 3");
        assert_eq!(available_path("Clients", &taken), "Clients");
        assert_eq!(available_path(" / ", &taken), "Shared folder");
    }

    #[tokio::test]
    async fn import_folder_rejects_overlong_nested_path_before_creating_anything() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("shared.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let relative = ["a", "b", "c"]
            .into_iter()
            .map(|c| c.repeat(64))
            .collect::<Vec<_>>()
            .join("/");
        let payload = json!({
            "version": 1,
            "path": "Archived",
            "instructions": "Keep together",
            "notes": [
                {"title": "Shallow", "relativeFolderPath": "", "body": {"type": "doc", "content": []}},
                {"title": "Deep", "relativeFolderPath": relative, "body": {"type": "doc", "content": []}},
            ],
        });
        let error = import_folder(&runtime, &payload).await.unwrap_err();
        assert!(error.to_string().contains("nested too deeply"));
        let counts = runtime
            .read(
                desktop_runtime::CancellationToken::new(),
                |services| async move {
                    let folders = services
                        .executor
                        .execute("SELECT id FROM folders".into(), Vec::new())
                        .await
                        .map_err(|e| failure(&e.to_string()))?;
                    let sessions = services
                        .executor
                        .execute("SELECT id FROM sessions".into(), Vec::new())
                        .await
                        .map_err(|e| failure(&e.to_string()))?;
                    Ok((folders.len(), sessions.len()))
                },
            )
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(counts, (0, 0));
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn import_folder_copies_boundary_length_names_and_preserves_spaced_subfolders() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("shared-copies.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();

        let boundary = "a".repeat(folders::MAX_FOLDER_SEGMENT_LENGTH);
        let boundary_payload = json!({
            "version": 1,
            "path": boundary,
            "instructions": "Boundary",
            "notes": [
                {"title": "One", "relativeFolderPath": "", "body": {"type": "doc", "content": []}},
            ],
        });
        import_folder(&runtime, &boundary_payload).await.unwrap();
        import_folder(&runtime, &boundary_payload).await.unwrap();

        let spaced_payload = json!({
            "version": 1,
            "path": "Clients",
            "instructions": "",
            "notes": [
                {"title": "Leading", "relativeFolderPath": " Planning", "body": {"type": "doc", "content": []}},
                {"title": "Plain", "relativeFolderPath": "Planning", "body": {"type": "doc", "content": []}},
                {"title": "Trailing", "relativeFolderPath": "Planning ", "body": {"type": "doc", "content": []}},
            ],
        });
        import_folder(&runtime, &spaced_payload).await.unwrap();

        let (paths, folder_rows) = runtime
            .read(
                desktop_runtime::CancellationToken::new(),
                |services| async move {
                    let rows = services
                        .executor
                        .execute(
                            "SELECT title, folder_path FROM sessions ORDER BY title".into(),
                            Vec::new(),
                        )
                        .await
                        .map_err(|e| failure(&e.to_string()))?;
                    let folder_rows = services
                        .executor
                        .execute("SELECT path FROM folders ORDER BY path".into(), Vec::new())
                        .await
                        .map_err(|e| failure(&e.to_string()))?;
                    Ok((
                        rows.into_iter()
                            .map(|row| {
                                (
                                    row["title"].as_str().unwrap().to_owned(),
                                    row["folder_path"].as_str().unwrap().to_owned(),
                                )
                            })
                            .collect::<Vec<_>>(),
                        folder_rows
                            .into_iter()
                            .map(|row| row["path"].as_str().unwrap().to_owned())
                            .collect::<Vec<_>>(),
                    ))
                },
            )
            .unwrap()
            .receive()
            .await
            .unwrap();
        let expected_copy = format!("{} 2", "a".repeat(folders::MAX_FOLDER_SEGMENT_LENGTH - 2));
        assert_eq!(
            expected_copy.chars().count(),
            folders::MAX_FOLDER_SEGMENT_LENGTH
        );
        assert!(paths.contains(&("One".into(), boundary)));
        assert!(paths.contains(&("One".into(), expected_copy)));
        assert!(paths.contains(&("Leading".into(), "Clients/ Planning".into())));
        assert!(paths.contains(&("Plain".into(), "Clients/Planning".into())));
        assert!(paths.contains(&("Trailing".into(), "Clients/Planning ".into())));
        assert!(folder_rows.contains(&"Clients/ Planning".to_owned()));
        assert!(folder_rows.contains(&"Clients/Planning".to_owned()));
        assert!(folder_rows.contains(&"Clients/Planning ".to_owned()));
        runtime.shutdown().await.unwrap();
    }
}
