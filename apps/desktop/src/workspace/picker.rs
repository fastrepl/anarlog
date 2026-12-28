use std::{collections::VecDeque, sync::Arc, time::Duration};

use anlg_desktop_identity::store_json::StoreJson;
use chrono::{DateTime, Utc};
use desktop_runtime::{
    CancellationToken, Generation, Reply, RuntimeHandle, ServiceError, Services, SessionId,
};
use futures::TryStreamExt;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent,
    ListAlignment, ListState, MouseButton, Pixels, Render, SharedString, Subscription, Task,
    TextRun, Window, div, list, prelude::*, px, svg,
};
use serde_json::json;

use super::{
    mutations::failure,
    navigation::Route,
    search::{self, Kind, MAX_RECENT, Move, Note, Row},
};
use crate::shipping_store::{DESKTOP, RECENTLY_OPENED_SESSIONS};
use crate::ui::a11y::Accessible;
use crate::{
    product::account,
    ui::{
        heading_script,
        input::{InputEvent, TextInput},
        theme::{heading_font, radius, theme},
    },
};

pub(super) const NOTES_QUERY: &str = "WITH base AS (
    SELECT id, substr(title,1,4096) AS title, created_at, event_id, owner_user_id, locked,
        CASE WHEN json_valid(event_json) THEN event_json END AS saved,
        CASE WHEN event_id <> '' OR event_json <> '' THEN 1 ELSE 0 END AS has_event
    FROM sessions WHERE deleted_at IS NULL
), linked AS (
    SELECT base.*, COALESCE(
        (SELECT e.id FROM events e WHERE e.id = base.event_id AND e.deleted_at IS NULL),
        (SELECT e.id FROM events e
            WHERE e.deleted_at IS NULL AND e.tracking_id_event <> ''
                AND e.calendar_id = COALESCE(json_extract(base.saved, '$.calendar_id'), '')
                AND e.tracking_id_event = json_extract(base.saved, '$.tracking_id')
            ORDER BY e.started_at, e.id LIMIT 1)) AS live
    FROM base
), local_sessions AS (
    SELECT linked.id, linked.title, linked.created_at, linked.has_event,
        COALESCE(CAST(CASE WHEN live IS NULL THEN json_extract(saved, '$.started_at')
            ELSE (SELECT started_at FROM events WHERE id = live) END AS TEXT), '') AS event_start,
        COALESCE(CAST(CASE WHEN live IS NULL THEN json_extract(saved, '$.ended_at')
            ELSE (SELECT ended_at FROM events WHERE id = live) END AS TEXT), '') AS event_end,
        CASE WHEN linked.locked <> 0
            OR EXISTS(SELECT 1 FROM session_documents d WHERE d.session_id = linked.id
                AND d.kind <> 'note' AND d.deleted_at IS NULL)
            OR EXISTS(SELECT 1 FROM transcripts t WHERE t.session_id = linked.id
                AND t.deleted_at IS NULL
                AND (trim(t.memo) <> '' OR (trim(t.words_json) <> '' AND trim(t.words_json) <> '[]')))
            OR EXISTS(SELECT 1 FROM session_attachments a WHERE a.session_id = linked.id
                AND a.deleted_at IS NULL)
            OR EXISTS(SELECT 1 FROM session_participants p WHERE p.session_id = linked.id
                AND p.source NOT IN ('auto', 'excluded')
                AND p.human_id <> linked.owner_user_id AND p.deleted_at IS NULL)
            OR EXISTS(SELECT 1 FROM session_tags st WHERE st.session_id = linked.id
                AND st.deleted_at IS NULL)
            OR EXISTS(SELECT 1 FROM app_settings ap
                WHERE ap.id = 'capture_lifecycle_pending:' || linked.id)
        THEN 1 ELSE 0 END AS has_related_content
    FROM linked
)
SELECT kind, id, title, created_at, event_start, event_end, has_event, has_related_content, note_body, note_format, participants FROM (
    SELECT 'session' AS kind, s.id, s.title, s.created_at AS date, 0 AS source,
        s.created_at, s.event_start, s.event_end, s.has_event, s.has_related_content,
        CASE WHEN s.has_related_content = 0 THEN COALESCE(
            (SELECT d.body FROM session_documents d
                WHERE d.session_id = s.id AND +d.kind = 'note' AND d.deleted_at IS NULL
                ORDER BY CASE WHEN d.id = d.session_id THEN 0 ELSE 1 END, d.created_at, d.id LIMIT 1), '')
        ELSE '' END AS note_body,
        CASE WHEN s.has_related_content = 0 THEN COALESCE(
            (SELECT d.body_format FROM session_documents d
                WHERE d.session_id = s.id AND +d.kind = 'note' AND d.deleted_at IS NULL
                ORDER BY CASE WHEN d.id = d.session_id THEN 0 ELSE 1 END, d.created_at, d.id LIMIT 1), '')
        ELSE '' END AS note_format,
        COALESCE((SELECT group_concat(COALESCE(NULLIF(h.name, ''), p.display_name) || ' '
                || COALESCE(NULLIF(h.email, ''), p.email), ' ')
            FROM session_participants p
            LEFT JOIN humans h ON h.id = p.human_id AND h.deleted_at IS NULL
            WHERE p.session_id = s.id AND p.deleted_at IS NULL AND p.source <> 'excluded'), '')
            AS participants
    FROM local_sessions s
    UNION ALL
    SELECT 'shared', c.share_id, substr(c.title,1,4096), c.published_at, 1,
        '', '', '', 0, 1, '', '', ''
    FROM shared_session_cache c WHERE c.viewer_user_id = ?1
        AND NOT (c.manage_access = 1 AND EXISTS(
            SELECT 1 FROM sessions s WHERE s.id = c.session_id AND s.deleted_at IS NULL))
) ORDER BY julianday(date) DESC, source, date DESC, id";

const ENTITIES_QUERY: &str = "SELECT * FROM (
SELECT 'person' AS kind, id, name, email FROM humans
WHERE deleted_at IS NULL AND id <> COALESCE(?1, (SELECT user_id FROM (
    SELECT owner_user_id AS user_id, updated_at, 0 AS source_priority FROM sessions
      WHERE owner_user_id <> '' AND deleted_at IS NULL
    UNION ALL SELECT id, updated_at, 1 FROM humans
      WHERE id = owner_user_id AND id <> '' AND deleted_at IS NULL
    UNION ALL SELECT owner_user_id, updated_at, 2 FROM chat_groups
      WHERE owner_user_id <> '' AND deleted_at IS NULL
  ) ORDER BY source_priority, updated_at DESC, user_id LIMIT 1), '00000000-0000-0000-0000-000000000000')
UNION ALL SELECT 'organization', id, name, '' FROM organizations WHERE deleted_at IS NULL
UNION ALL SELECT 'folder', id, path, '' FROM folders WHERE deleted_at IS NULL AND path <> ''
) ORDER BY CASE WHEN name <> '' THEN name ELSE email END COLLATE NOCASE, id";

const RECENT_KEY: &str = "gpui_recent_sessions";

#[derive(Clone)]
pub enum PickerEvent {
    Open(Route, bool),
    Dismiss,
}

pub struct NotePicker {
    runtime: RuntimeHandle,
    input: Entity<TextInput>,
    notes: Arc<[Note]>,
    entities: Arc<[search::Entity]>,
    recent: VecDeque<SessionId>,
    shipping: Option<Arc<StoreJson>>,
    restored: bool,
    viewer: Option<Arc<str>>,
    active: Option<SessionId>,
    rows: Vec<Row>,
    selected: Option<usize>,
    list: ListState,
    offset: Pixels,
    generation: Generation,
    cancel: CancellationToken,
    search_task: Option<Task<()>>,
    _subscription: Subscription,
    _locale_subscription: Subscription,
}

impl EventEmitter<PickerEvent> for NotePicker {}

impl Focusable for NotePicker {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl NotePicker {
    pub fn new(runtime: RuntimeHandle, cx: &mut Context<Self>) -> Self {
        let placeholder = crate::i18n::t("Search notes and pages...", cx);
        let input = cx.new(|cx| {
            TextInput::new(placeholder, cx)
                .inline()
                .label("Search notes and pages")
        });
        let subscription = cx.subscribe(&input, |this, _, event, cx| {
            if let InputEvent::Changed = event {
                this.refilter(false, cx);
            }
        });
        let locale_subscription = cx.observe_global::<crate::i18n::LocaleState>(|this, cx| {
            let placeholder = crate::i18n::t("Search notes and pages...", cx);
            this.input.update(cx, |input, cx| {
                input.set_placeholder(placeholder);
                cx.notify();
            });
            this.refilter(true, cx);
        });
        let mut picker = Self {
            runtime,
            input,
            notes: Arc::from([]),
            entities: Arc::from([]),
            recent: VecDeque::new(),
            shipping: crate::shipping_store::ShippingStore::get(cx),
            restored: false,
            viewer: None,
            active: None,
            rows: Vec::new(),
            selected: None,
            list: ListState::new(0, ListAlignment::Top, px(320.)),
            offset: px(0.),
            generation: Generation::default(),
            cancel: CancellationToken::new(),
            search_task: None,
            _subscription: subscription,
            _locale_subscription: locale_subscription,
        };
        picker.refilter(false, cx);
        picker
    }

    pub fn set_viewer(&mut self, viewer: Option<Arc<str>>, cx: &mut Context<Self>) {
        self.cancel.cancel();
        self.generation.advance();
        self.viewer = viewer;
        self.notes = Arc::from([]);
        self.entities = Arc::from([]);
        self.refilter(true, cx);
    }

    pub fn remember(&mut self, id: SessionId, cx: &mut Context<Self>) {
        if self.recent.front() == Some(&id) {
            return;
        }
        self.recent.retain(|existing| existing != &id);
        self.recent.push_front(id);
        self.recent.truncate(MAX_RECENT);
        if self.restored {
            self.save_recent(cx);
        }
    }

    pub fn open(
        &mut self,
        offset: Pixels,
        active: Option<SessionId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.offset = offset;
        self.active = active;
        self.input
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        self.input.focus_handle(cx).focus(window, cx);
        self.refilter(false, cx);
        self.load(cx);
    }

    pub fn load(&mut self, cx: &mut Context<Self>) {
        self.cancel.cancel();
        self.cancel = CancellationToken::new();
        let generation = self.generation.advance();
        let viewer = self.viewer.clone();
        let active = self.active.clone();
        let locale = crate::i18n::current_locale(cx).to_owned();
        let now = Utc::now();
        let notes = self
            .runtime
            .read(self.cancel.clone(), move |services| async move {
                let viewer = viewer.as_deref();
                let notes = read_notes(&services, viewer, active.as_ref(), now, &locale).await?;
                Ok((notes, read_entities(&services, viewer).await?))
            });
        let stored = (!self.restored)
            .then(|| load_recent(&self.runtime, self.shipping.clone(), self.cancel.clone()));
        cx.spawn(async move |this, cx| {
            let notes = match notes {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let stored = match stored {
                Some(Ok(reply)) => Some(reply.receive().await),
                Some(Err(error)) => Some(Err(error)),
                None => None,
            };
            let _ = this.update(cx, |this, cx| {
                if generation != this.generation {
                    return;
                }
                match stored {
                    Some(Ok(stored)) if !this.restored => {
                        let opened = this.recent.len();
                        this.recent.extend(stored);
                        let mut seen = std::collections::HashSet::new();
                        this.recent.retain(|id| seen.insert(id.clone()));
                        this.recent.truncate(MAX_RECENT);
                        this.restored = true;
                        if opened > 0 {
                            this.save_recent(cx);
                        }
                    }
                    Some(Err(ServiceError::Cancelled)) | Some(Ok(_)) | None => {}
                    Some(Err(error)) => {
                        tracing::warn!(%error, "recently opened notes could not be read")
                    }
                }
                match notes {
                    Ok((notes, entities)) => {
                        this.notes = notes;
                        this.entities = entities;
                    }
                    Err(ServiceError::Cancelled) => return,
                    Err(error) => tracing::warn!(%error, "open-note dialog could not read notes"),
                }
                this.refilter(true, cx);
            });
        })
        .detach();
    }

    fn save_recent(&self, cx: &mut Context<Self>) {
        let reply = save_recent(
            &self.runtime,
            self.shipping.clone(),
            self.recent.iter().cloned().collect(),
        );
        cx.background_spawn(async move {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                tracing::warn!(%error, "recently opened notes were not saved");
            }
        })
        .detach();
    }

    fn refilter(&mut self, keep: bool, cx: &mut Context<Self>) {
        let recent = self.recent.iter().cloned().collect::<Vec<_>>();
        let rows = search::rows_for_locale(
            &self.notes,
            &self.entities,
            &recent,
            &self.input.read(cx).buffer.text,
            crate::i18n::current_locale(cx),
        );
        let key = self
            .selected
            .filter(|_| keep)
            .and_then(|index| self.rows.get(index))
            .and_then(Row::key);
        let kept = key.and_then(|key| rows.iter().position(|row| row.key().as_ref() == Some(&key)));
        let old = self.rows.len();
        self.rows = rows;
        self.selected = kept.or_else(|| search::step(&self.rows, None, Move::Next));
        if keep {
            self.list.splice(0..old, self.rows.len());
        } else {
            self.list.reset(self.rows.len());
            let has_query = !self.input.read(cx).buffer.text.trim().is_empty();
            if has_query {
                self.search_task = Some(cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(Duration::from_millis(300))
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        if this.input.read(cx).buffer.text.trim().is_empty() {
                            return;
                        }
                        let mut result_count = 0usize;
                        let mut entity_types = std::collections::BTreeSet::new();
                        for row in &this.rows {
                            match row {
                                Row::Page(_) => {
                                    result_count += 1;
                                    entity_types.insert("page");
                                }
                                Row::Note { note, .. } => {
                                    result_count += 1;
                                    entity_types.insert(match note.route {
                                        Route::SharedSession(_) => "shared_session",
                                        _ => "session",
                                    });
                                }
                                Row::Entity(entity) => {
                                    result_count += 1;
                                    entity_types.insert(entity.kind.key());
                                }
                                Row::Heading { .. } | Row::Gap => {}
                            }
                        }
                        let entity_types: Vec<&'static str> = entity_types.into_iter().collect();
                        crate::telemetry::track(
                            "search_performed",
                            &[
                                ("entry_point", json!("open_note_dialog")),
                                ("result_count", json!(result_count)),
                                ("entity_types", json!(entity_types)),
                            ],
                        );
                    });
                }));
            } else {
                self.search_task = None;
            }
        }
        cx.notify();
    }

    fn select(&mut self, movement: Move) {
        self.selected = search::step(&self.rows, self.selected, movement);
        let Some(selected) = self.selected else {
            return;
        };
        if let Some(Row::Heading { .. }) = selected.checked_sub(1).map(|index| &self.rows[index]) {
            self.list.scroll_to_reveal_item(selected - 1);
        }
        self.list.scroll_to_reveal_item(selected);
    }

    fn choose(&mut self, cx: &mut Context<Self>) {
        if let Some(row) = self.selected.and_then(|index| self.rows.get(index))
            && let Some((route, new_tab)) = row.destination()
        {
            let result_type = match row {
                Row::Page(_) => "page",
                Row::Note { note, .. } => match note.route {
                    Route::SharedSession(_) => "shared_session",
                    _ => "session",
                },
                Row::Entity(entity) => entity.kind.key(),
                Row::Heading { .. } | Row::Gap => "unknown",
            };
            let had_query = !self.input.read(cx).buffer.text.trim().is_empty();
            crate::telemetry::track(
                "search_result_opened",
                &[
                    ("entry_point", json!("open_note_dialog")),
                    ("result_type", json!(result_type)),
                    ("had_query", json!(had_query)),
                ],
            );
            cx.emit(PickerEvent::Open(route, new_tab));
        }
    }

    fn key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.input.read(cx).buffer.marked.is_some() || event.prefer_character_input {
            return;
        }
        let modifiers = event.keystroke.modifiers;
        let (down, up) = if modifiers.platform {
            (Move::Last, Move::First)
        } else if modifiers.alt {
            (Move::NextGroup, Move::PreviousGroup)
        } else {
            (Move::Next, Move::Previous)
        };
        match event.keystroke.key.as_str() {
            "escape" => cx.emit(PickerEvent::Dismiss),
            "enter" => self.choose(cx),
            "down" => self.select(down),
            "up" => self.select(up),
            "n" | "j" if modifiers.control => self.select(Move::Next),
            "p" | "k" if modifiers.control => self.select(Move::Previous),
            "home" => self.select(Move::First),
            "end" => self.select(Move::Last),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn render_row(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = theme(window);
        let muted = colors.muted_foreground;
        let (icon, title, title_locale, hint, locked): (&'static str, SharedString, _, _, _) =
            match &self.rows[index] {
                Row::Heading { label, separator } => {
                    let heading = crate::i18n::t_resolved(label, cx);
                    return div()
                        .id(index)
                        .a11y_heading(heading.text, 3)
                        .a11y_language(heading.locale)
                        .w_full()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .when(*separator, |view| {
                            view.child(div().mx_2().h(px(1.)).bg(colors.accent))
                        })
                        .child(
                            div()
                                .px_2()
                                .py(px(6.))
                                .flex()
                                .text_size(px(12.))
                                .line_height(px(16.))
                                .font(heading_font())
                                .text_color(muted)
                                .children(tracked(&heading.to_uppercase(), 12., window)),
                        )
                        .into_any_element();
                }
                Row::Gap => return div().h(px(6.)).into_any_element(),
                Row::Page(page) => {
                    let page_label = crate::i18n::t_resolved(page.label, cx);
                    (
                        page.icon,
                        SharedString::new_static(page_label.text),
                        page_label.locale,
                        search::hint(*page).map(|hint| crate::i18n::t_shared(hint, cx)),
                        account::locked(page.id, page.requires_pro, &account::current(cx)),
                    )
                }
                Row::Note { note, .. } => {
                    let (note_title, locale) = if note.title.is_empty() {
                        let untitled = crate::i18n::t_resolved("Untitled", cx);
                        (SharedString::new_static(untitled.text), untitled.locale)
                    } else {
                        (note.title.clone().into(), crate::i18n::SOURCE_LOCALE)
                    };
                    (
                        if matches!(note.route, Route::SharedSession(_)) {
                            "workspace/UsersIcon.svg"
                        } else {
                            "workspace/FileTextIcon.svg"
                        },
                        note_title,
                        locale,
                        None,
                        false,
                    )
                }
                Row::Entity(entity) => (
                    entity.kind.icon(),
                    entity.label.clone().into(),
                    crate::i18n::SOURCE_LOCALE,
                    (!entity.hint.is_empty()).then(|| entity.hint.clone().into()),
                    false,
                ),
            };
        let requires_pro = crate::i18n::t("Requires Anarlog Pro", cx);
        div()
            .id(index)
            .a11y_option(
                match &self.rows[index] {
                    Row::Entity(entity) => SharedString::from(entity.spoken_label()),
                    _ if locked => SharedString::from(format!("{title}, {requires_pro}")),
                    _ => title.clone(),
                },
                self.selected == Some(index),
            )
            .a11y_language(title_locale)
            .w_full()
            .flex()
            .items_center()
            .gap_3()
            .px_3()
            .py(px(10.))
            .rounded(radius::FULL)
            .text_size(px(14.))
            .line_height(px(20.))
            .text_color(muted)
            .cursor_pointer()
            .when(self.selected == Some(index), |view| {
                view.bg(colors.accent.opacity(0.6))
            })
            .on_mouse_move(cx.listener(move |this, _, _, cx| {
                if this.selected != Some(index) {
                    this.selected = Some(index);
                    cx.notify();
                }
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.selected = Some(index);
                this.choose(cx);
            }))
            .child(
                svg()
                    .path(icon)
                    .size(px(16.))
                    .flex_shrink_0()
                    .text_color(muted),
            )
            .child(div().min_w_0().truncate().child(title))
            .when_some(hint, |view, hint| {
                view.child(
                    div()
                        .ml_auto()
                        .flex_shrink_0()
                        .max_w(gpui::relative(0.5))
                        .truncate()
                        .text_size(px(12.))
                        .line_height(px(16.))
                        .child(hint),
                )
            })
            .when(locked, |view| {
                view.child(
                    svg()
                        .path("product/LockPasswordIcon.svg")
                        .size(px(14.))
                        .flex_shrink_0()
                        .text_color(muted),
                )
            })
            .into_any_element()
    }
}

#[derive(sqlx::FromRow)]
struct NoteRow {
    kind: String,
    id: String,
    title: Vec<u8>,
    created_at: String,
    event_start: String,
    event_end: String,
    has_event: i64,
    has_related_content: i64,
    note_body: Vec<u8>,
    note_format: String,
    participants: Vec<u8>,
}

impl NoteRow {
    fn has_content(&self) -> bool {
        self.has_related_content != 0
            || std::str::from_utf8(&self.note_body).map_or(true, |body| {
                desktop_runtime::has_note_body_content(body, &self.note_format)
            })
    }
}

#[derive(sqlx::FromRow)]
struct EntityRow {
    kind: String,
    id: String,
    name: Vec<u8>,
    email: Vec<u8>,
}

pub(super) async fn read_notes(
    services: &Services,
    viewer: Option<&str>,
    active: Option<&SessionId>,
    now: DateTime<Utc>,
    locale: &str,
) -> desktop_runtime::Result<Arc<[Note]>> {
    let mut rows = sqlx::query_as::<_, NoteRow>(NOTES_QUERY)
        .bind(viewer)
        .fetch(services.db.pool());
    let mut notes = Vec::new();
    while let Some(row) = rows.try_next().await.map_err(failure)? {
        let title = String::from_utf8_lossy(&row.title);
        let shared = row.kind == "shared";
        let open = active.is_some_and(|open| *open.0 == *row.id);
        if !shared
            && !open
            && super::timeline::is_empty_past_session_fields(
                super::timeline::SessionActivity {
                    title: &title,
                    created_at: &row.created_at,
                    event_start: &row.event_start,
                    event_end: &row.event_end,
                    has_event: row.has_event != 0,
                    has_content: row.has_content(),
                },
                now,
                locale,
            )
        {
            continue;
        }
        notes.push(Note {
            title: title.into(),
            participants: search::participant_words(&String::from_utf8_lossy(&row.participants)),
            route: if shared {
                Route::SharedSession(row.id.into())
            } else {
                Route::Session(SessionId(row.id.into()))
            },
        });
    }
    Ok(notes.into())
}

pub(super) async fn read_entities(
    services: &Services,
    viewer: Option<&str>,
) -> desktop_runtime::Result<Arc<[search::Entity]>> {
    sqlx::query_as::<_, EntityRow>(ENTITIES_QUERY)
        .bind(viewer)
        .fetch(services.db.pool())
        .map_ok(entity)
        .try_collect::<Vec<_>>()
        .await
        .map(Into::into)
        .map_err(failure)
}

fn entity(row: EntityRow) -> search::Entity {
    let name = &*String::from_utf8_lossy(&row.name);
    let email = &*String::from_utf8_lossy(&row.email);
    let (kind, label, hint) = match row.kind.as_str() {
        "folder" => {
            let (parent, folder) = name.rsplit_once('/').unwrap_or(("", name));
            (Kind::Folder, folder, parent)
        }
        "organization" => (Kind::Organization, name, ""),
        _ if name.is_empty() => (Kind::Person, email, ""),
        _ => (Kind::Person, name, email),
    };
    search::Entity {
        kind,
        id: row.id.into(),
        label: label.into(),
        hint: hint.into(),
        words: search::participant_words(&match kind {
            Kind::Person => format!("{label} {hint}"),
            _ => format!("{label} {hint}").replace('@', " "),
        }),
    }
}

fn tracking_units(text: &str) -> Vec<SharedString> {
    if heading_script::needs_sans(text) {
        return vec![text.to_owned().into()];
    }
    text.chars()
        .map(|letter| letter.to_string().into())
        .collect()
}

fn tracked(text: &str, size: f32, window: &Window) -> Vec<gpui::Div> {
    let font = heading_font();
    tracking_units(text)
        .into_iter()
        .map(|letter| {
            let run = TextRun {
                len: letter.len(),
                font: font.clone(),
                color: gpui::black(),
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let advance = window
                .text_system()
                .shape_line(letter.clone(), px(size), &[run], None)
                .width;
            div().flex_none().w(advance + px(size * 0.05)).child(letter)
        })
        .collect()
}

fn row_height(row: &Row) -> f32 {
    match row {
        Row::Heading { separator, .. } => 28. + if *separator { 13. } else { 0. },
        Row::Page(_) | Row::Note { .. } | Row::Entity(_) => 40.,
        Row::Gap => 6.,
    }
}

pub(super) fn load_recent(
    runtime: &RuntimeHandle,
    shipping: Option<Arc<StoreJson>>,
    cancel: CancellationToken,
) -> desktop_runtime::Result<Reply<Vec<SessionId>>> {
    runtime.read(cancel, |services| async move {
        let raw = match shipping {
            Some(store) => crate::shipping_store::read(store, DESKTOP, RECENTLY_OPENED_SESSIONS)
                .await?
                .and_then(|value| value.as_str().map(str::to_owned)),
            None => services
                .executor
                .execute(
                    "SELECT value_json FROM app_settings WHERE id = ?".into(),
                    vec![json!(RECENT_KEY)],
                )
                .await
                .map_err(failure)?
                .first()
                .and_then(|row| row["value_json"].as_str().map(str::to_owned)),
        };
        Ok(raw
            .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
            .unwrap_or_default()
            .into_iter()
            .filter(|id| !id.is_empty())
            .take(MAX_RECENT)
            .map(|id| SessionId(id.into()))
            .collect())
    })
}

pub(super) fn save_recent(
    runtime: &RuntimeHandle,
    shipping: Option<Arc<StoreJson>>,
    recent: Vec<SessionId>,
) -> desktop_runtime::Result<Reply<()>> {
    let value = json!(recent.iter().map(|id| id.0.as_ref()).collect::<Vec<_>>()).to_string();
    runtime.submit(move |services| async move {
        if let Some(store) = shipping {
            let value = json!(value);
            return crate::shipping_store::write(store, DESKTOP, RECENTLY_OPENED_SESSIONS, value)
                .await;
        }
        services
            .executor
            .execute(
                "INSERT INTO app_settings (id, value_json, updated_at) VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')) ON CONFLICT(id) DO UPDATE SET value_json = excluded.value_json, updated_at = excluded.updated_at".into(),
                vec![json!(RECENT_KEY), json!(value)],
            )
            .await
            .map(|_| ())
            .map_err(failure)
    })
}

impl Drop for NotePicker {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Render for NotePicker {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let muted = colors.muted_foreground;
        let viewport = window.viewport_size();
        let width = viewport.width.min(px(512.));
        let top = viewport.height * 0.15;
        let header = div()
            .flex()
            .items_center()
            .gap_3()
            .border_b_1()
            .border_color(colors.border.opacity(0.6))
            .px_4()
            .py_3()
            .child(
                svg()
                    .path("Search01Icon.svg")
                    .size(px(16.))
                    .flex_shrink_0()
                    .text_color(muted),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h(px(20.))
                    .flex()
                    .items_center()
                    .child(self.input.clone()),
            )
            .child({
                let close = crate::i18n::t_resolved("Close", cx);
                div()
                    .id("close-open-note-dialog")
                    .a11y_button(close.text)
                    .a11y_language(close.locale)
                    .size(px(20.))
                    .rounded(radius::FULL)
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(colors.accent.opacity(0.8))
                    .child(
                        svg()
                            .path("product/XIcon.svg")
                            .size(px(12.))
                            .text_color(muted),
                    )
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(PickerEvent::Dismiss)))
            });
        let results = if self.rows.is_empty() {
            let empty_text = crate::i18n::t_resolved("No results found.", cx);
            div()
                .p_2()
                .child(crate::i18n::locale_scope(
                    "open-note-empty-locale",
                    empty_text.locale,
                    div()
                        .id("open-note-empty")
                        .a11y_status(empty_text.text, false)
                        .py_6()
                        .text_center()
                        .text_size(px(14.))
                        .line_height(px(20.))
                        .text_color(muted)
                        .child(empty_text.text),
                ))
                .into_any_element()
        } else {
            let height = self.rows.iter().map(row_height).sum::<f32>() + 16.;
            div()
                .id("open-note-results")
                .a11y_group(gpui::Role::ListBox, "Notes and pages")
                .w_full()
                .child(
                    list(
                        self.list.clone(),
                        cx.processor(|this, index: usize, window, cx| {
                            this.render_row(index, window, cx)
                        }),
                    )
                    .w_full()
                    .h(px(height.min(320.)))
                    .p_2(),
                )
                .into_any_element()
        };
        let highlighted = self.selected.and_then(|index| match &self.rows[index] {
            Row::Page(page) => Some(crate::i18n::t_shared(page.label, cx)),
            Row::Note { note, .. } => Some(if note.title.is_empty() {
                crate::i18n::t_shared("Untitled", cx)
            } else {
                SharedString::from(note.title.clone())
            }),
            Row::Entity(entity) => Some(SharedString::from(entity.spoken_label())),
            _ => None,
        });
        let dialog_title = crate::i18n::t_resolved("Search notes and pages...", cx);
        div()
            .id("open-note-dialog")
            .a11y_dialog(dialog_title.text)
            .absolute()
            .inset_0()
            .occlude()
            .bg(gpui::black().opacity(0.2))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _, _, cx| cx.emit(PickerEvent::Dismiss)),
            )
            .capture_key_down(cx.listener(Self::key))
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .h(top)
                    .on_mouse_down(MouseButton::Left, |event, window, cx| {
                        cx.stop_propagation();
                        if !crate::platform::windows::title_bar_double_click(event, window) {
                            crate::platform::windows::start_window_move(window);
                        }
                    }),
            )
            .child(
                div()
                    .absolute()
                    .top(top)
                    .left((viewport.width - width) / 2. + self.offset)
                    .w(width)
                    .px_4()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .rounded(radius::XL)
                            .overflow_hidden()
                            .border_1()
                            .border_color(colors.border.opacity(0.8))
                            .bg(colors.background)
                            .shadow_2xl()
                            .child(header)
                            .child(results)
                            .when_some(highlighted, |view, title| {
                                view.child(
                                    div().id("open-note-highlight").a11y_status(title, false),
                                )
                            }),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use desktop_runtime::{RuntimeHandle, SessionId};
    use futures::executor::block_on;
    use gpui::{Entity, VisualTestContext};

    use super::{NotePicker, Route, Row, failure, tracking_units};
    use crate::workspace::shell::tests::{settle, shortcut_workspace};

    fn execute(runtime: &RuntimeHandle, sql: &'static str) {
        let reply = runtime
            .submit(move |services| async move {
                sqlx::raw_sql(sql)
                    .execute(services.db.pool())
                    .await
                    .map(|_| ())
                    .map_err(failure)
            })
            .unwrap();
        block_on(reply.receive()).unwrap();
    }

    fn load(picker: &Entity<NotePicker>, expected: &[&str], cx: &mut VisualTestContext) {
        picker.update(cx, |picker, cx| {
            picker.viewer = Some("viewer".into());
            picker.load(cx);
        });
        settle(cx, |cx| {
            picker.read_with(cx, |picker, _| {
                let titles = picker.notes.iter().map(|note| &*note.title);
                titles.eq(expected.iter().copied())
            })
        });
    }

    fn search(
        picker: &Entity<NotePicker>,
        query: &str,
        cx: &mut VisualTestContext,
    ) -> Vec<(Route, String)> {
        picker.update(cx, |picker, cx| {
            picker
                .input
                .update(cx, |input, cx| input.set_text(query.into(), cx));
            picker.refilter(false, cx);
            picker
                .rows
                .iter()
                .filter_map(|row| match row {
                    Row::Note { note, .. } => Some((note.route.clone(), note.title.to_string())),
                    Row::Entity(entity) => Some((row.destination()?.0, entity.spoken_label())),
                    _ => None,
                })
                .collect()
        })
    }

    #[gpui::test]
    fn an_unreadable_title_does_not_empty_or_freeze_note_search(cx: &mut gpui::TestAppContext) {
        fn stored(runtime: &RuntimeHandle) -> Vec<Vec<u8>> {
            let reply = runtime
                .submit(|services| async move {
                    sqlx::query_scalar(
                        "SELECT CAST(title AS BLOB) FROM sessions WHERE id IN ('damaged','locked')
                         UNION ALL SELECT CAST(title AS BLOB) FROM shared_session_cache",
                    )
                    .fetch_all(services.db.pool())
                    .await
                    .map_err(failure)
                })
                .unwrap();
            block_on(reply.receive()).unwrap()
        }
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        let picker = workspace.read_with(window, |workspace, _| workspace.picker.clone());
        execute(
            &runtime,
            "INSERT INTO sessions(id,title,created_at,locked) VALUES
             ('healthy','Budget review','2026-01-05T00:00:00Z',0),
             ('damaged','Roadmap','2026-01-04T00:00:00Z',0),
             ('locked','Salary','2026-01-03T00:00:00Z',1),
             ('blank','','2026-01-02T00:00:00Z',0);
             INSERT INTO shared_session_cache(share_id,viewer_user_id,workspace_id,session_id,content_revision,access_version,published_at,title,manage_access)
             VALUES ('share','viewer','workspace','remote',1,1,'2026-01-01T00:00:00Z','Launch',0)",
        );
        load(
            &picker,
            &["Budget review", "Roadmap", "Salary", "Launch"],
            window,
        );

        execute(
            &runtime,
            "UPDATE sessions SET title=CAST(CAST(title AS BLOB) || x'20ff' AS TEXT) WHERE id IN ('damaged','locked');
             UPDATE shared_session_cache SET title=CAST(CAST(title AS BLOB) || x'20ff' AS TEXT);
             UPDATE sessions SET title='Budget 예산' WHERE id='healthy'",
        );
        let damaged = [&b"Roadmap \xff"[..], b"Salary \xff", b"Launch \xff"];
        assert_eq!(stored(&runtime), damaged);
        let refreshed = [
            "Budget 예산",
            "Roadmap \u{fffd}",
            "Salary \u{fffd}",
            "Launch \u{fffd}",
        ];
        load(&picker, &refreshed, window);
        block_on(runtime.shutdown()).unwrap();

        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        let picker = workspace.read_with(window, |workspace, _| workspace.picker.clone());
        load(&picker, &refreshed, window);
        for (query, id, title) in [
            ("예산", "healthy", "Budget 예산"),
            ("roadmap", "damaged", "Roadmap \u{fffd}"),
        ] {
            assert_eq!(
                search(&picker, query, window),
                [(Route::Session(SessionId(id.into())), title.to_owned())]
            );
        }
        assert_eq!(stored(&runtime), damaged);
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn unreadable_bodies_and_names_do_not_empty_or_freeze_note_search(
        cx: &mut gpui::TestAppContext,
    ) {
        fn stored(runtime: &RuntimeHandle) -> Vec<Vec<u8>> {
            let reply = runtime
                .submit(|services| async move {
                    sqlx::query_scalar(
                        "SELECT CAST(body AS BLOB) FROM session_documents
                         UNION ALL SELECT CAST(display_name || email AS BLOB) FROM session_participants
                         UNION ALL SELECT CAST(name || email AS BLOB) FROM humans
                         UNION ALL SELECT CAST(name AS BLOB) FROM organizations
                         UNION ALL SELECT CAST(path AS BLOB) FROM folders",
                    )
                    .fetch_all(services.db.pool())
                    .await
                    .map_err(failure)
                })
                .unwrap();
            block_on(reply.receive()).unwrap()
        }

        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        let picker = workspace.read_with(window, |workspace, _| workspace.picker.clone());
        execute(
            &runtime,
            r#"INSERT INTO sessions(id,title,created_at,locked) VALUES
             ('healthy','Budget review','2026-01-06T00:00:00Z',0),
             ('guest','Planning','2026-01-05T00:00:00Z',0),
             ('body','','2026-01-04T00:00:00Z',0),
             ('locked','Salary','2026-01-03T00:00:00Z',1),
             ('blank','','2026-01-02T00:00:00Z',0);
             INSERT INTO session_documents(id,session_id,kind,body_format,body)
             SELECT id,id,'note','prosemirror_json','{"type":"doc","content":[{"type":"paragraph"}]}'
             FROM sessions WHERE id IN ('body','locked','blank');
             INSERT INTO shared_session_cache(share_id,viewer_user_id,workspace_id,session_id,content_revision,access_version,published_at,title,manage_access)
             VALUES ('share','viewer','workspace','remote',1,1,'2026-01-01T00:00:00Z','Launch',0);
             INSERT INTO humans(id,name,email) VALUES
             ('dana','Dana Whitfield','dana@example.com'),('omar','Omar Lindqvist','omar@example.com');
             INSERT INTO session_participants(id,session_id,human_id,display_name,email,source) VALUES
             ('p1','healthy','dana','','','auto'),('p2','guest','','Mina Castell','mina@example.net','auto');
             INSERT INTO organizations(id,name) VALUES ('acme','Acme Studio'),('north','Northwind Studio');
             INSERT INTO folders(id,path) VALUES ('clients','Clients'),('nested','Clients/Retail')"#,
        );
        load(
            &picker,
            &["Budget review", "Planning", "Salary", "Launch"],
            window,
        );

        execute(
            &runtime,
            "UPDATE session_documents SET body=CAST(x'7b2274797065223a22646f63222c2278223a22ff227d' AS TEXT) WHERE id<>'blank';
             UPDATE session_participants SET display_name=CAST(x'4d696e6120ff2043617374656c6c' AS TEXT) WHERE id='p2';
             UPDATE humans SET name=CAST(CAST(name AS BLOB) || x'20ff' AS TEXT), email=CAST(x'ff' || CAST(email AS BLOB) AS TEXT) WHERE id='omar';
             UPDATE organizations SET name=CAST(CAST(name AS BLOB) || x'20ff' AS TEXT) WHERE id='north';
             UPDATE folders SET path=CAST(x'436c69656e747320ff2f52657461696c20ff' AS TEXT) WHERE id='nested';
             UPDATE sessions SET title='Budget 예산' WHERE id='healthy'",
        );
        let damaged = stored(&runtime);
        assert_eq!(
            damaged
                .iter()
                .filter(|text| std::str::from_utf8(text).is_err())
                .count(),
            6
        );
        let refreshed = ["Budget 예산", "Planning", "", "Salary", "Launch"];
        load(&picker, &refreshed, window);
        block_on(runtime.shutdown()).unwrap();

        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        let picker = workspace.read_with(window, |workspace, _| workspace.picker.clone());
        load(&picker, &refreshed, window);
        let session = |id: &str| Route::Session(SessionId(id.into()));
        for (query, expected) in [
            ("untitled", vec![(session("body"), "")]),
            ("castell", vec![(session("guest"), "Planning")]),
            (
                "dana",
                vec![
                    (
                        Route::Human("dana".into()),
                        "Dana Whitfield, dana@example.com",
                    ),
                    (session("healthy"), "Budget 예산"),
                ],
            ),
            (
                "omar",
                vec![(
                    Route::Human("omar".into()),
                    "Omar Lindqvist \u{fffd}, \u{fffd}omar@example.com",
                )],
            ),
            (
                "studio",
                vec![
                    (Route::Organization("acme".into()), "Acme Studio"),
                    (
                        Route::Organization("north".into()),
                        "Northwind Studio \u{fffd}",
                    ),
                ],
            ),
            (
                "clients",
                vec![
                    (Route::Folder("clients".into()), "Clients"),
                    (
                        Route::Folder("nested".into()),
                        "Retail \u{fffd}, Clients \u{fffd}",
                    ),
                ],
            ),
        ] {
            assert_eq!(
                search(&picker, query, window),
                expected
                    .into_iter()
                    .map(|(route, title)| (route, title.to_owned()))
                    .collect::<Vec<_>>(),
                "{query}"
            );
        }
        assert_eq!(stored(&runtime), damaged);
        block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn tracking_keeps_scripts_the_heading_font_breaks_whole() {
        for text in [
            "الانتقال إلى",
            "מעבר אל",
            "Anarlog الآن 2",
            "यहाँ जाएँ",
            "ไปที่",
            "ĐI ĐẾN",
        ] {
            assert_eq!(tracking_units(text), [text]);
        }
        assert_eq!(tracking_units("GO É가"), ["G", "O", " ", "É", "가"]);
    }
}
