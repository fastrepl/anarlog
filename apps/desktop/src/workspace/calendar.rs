use std::{collections::HashMap, sync::Arc, time::Duration};

use chrono::{DateTime, Datelike, Days, Local, Months, NaiveDate, NaiveDateTime, Utc};
use chrono_tz::Tz;
use desktop_runtime::{
    CancellationToken, Generation, Reply, Result, RuntimeHandle, ServiceError, SessionId,
};
use futures::{
    FutureExt,
    future::{Either, select},
};
use gpui::{
    Animation, AnimationExt, App, Context, Entity, EventEmitter, FocusHandle, Hsla, KeyDownEvent,
    MouseButton, MouseDownEvent, Pixels, Point, Render, ScrollEvent, ScrollHandle, SharedString,
    Subscription, Task, Transformation, Window, anchored, canvas, deferred, div, percentage, point,
    prelude::*, px, rgb, svg,
};
use serde_json::{Value, json};

use super::{
    calendar_accounts::{CalendarSync, SyncStatus},
    calendar_rules::{self, RuleChange, SeriesRules, TemplateRuleChange},
    folder_picker::{FolderPicker, FolderPickerEvent},
    mutations::{failure, statement, transaction},
    resource_list::{MenuItem, drawn_context_menu, native_context_menu},
    series_template_picker::{
        SeriesTemplatePicker, SeriesTemplatePickerEvent, resolve_series_template,
    },
    templates::{self, Library as TemplateLibrary},
};
use crate::ui::a11y::Accessible;
use crate::ui::{
    components::{Button, ButtonVariant, floating},
    theme::{Theme, monospace_font, radius, theme},
    wrapped_text::wrapped_text,
};

const COMPACT_PAST_DAYS: u64 = 42;
const COMPACT_FUTURE_DAYS: u64 = 42;
const MAX_ITEMS: usize = 1000;
const HEADER_HEIGHT: f32 = 48.;
const HEADER_TITLE_MIN_WIDTH: f32 = 152.;
const WEEKDAY_HEIGHT: f32 = 33.;
const CELL_CHROME: f32 = 45.;
const CHIP_HEIGHT: f32 = 15.;
const ALL_DAY_CHIP_HEIGHT: f32 = 19.;
const CHIP_GAP: f32 = 2.;
const PICKER_PADDING: Pixels = px(8.);
const WEEKDAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

pub fn visible_columns(width: f32) -> usize {
    if width >= 700. {
        7
    } else if width >= 400. {
        4
    } else if width >= 200. {
        2
    } else {
        1
    }
}

pub fn week_start(preference: &str, locale: Option<&str>) -> u8 {
    match preference {
        "monday" => 1,
        "sunday" => 0,
        _ => u8::from(crate::product::locale::week_start_for_locale(locale) == "monday"),
    }
}

pub fn month_days(month: NaiveDate, week_start: u8) -> Vec<NaiveDate> {
    let week_start = u32::from(week_start.min(6));
    let first = month.with_day(1).unwrap_or(month);
    let last = first
        .checked_add_months(Months::new(1))
        .and_then(|next| next.pred_opt())
        .unwrap_or(first);
    let lead = (first.weekday().num_days_from_sunday() + 7 - week_start) % 7;
    let trail = (week_start + 6 - last.weekday().num_days_from_sunday()) % 7;
    let start = first - Days::new(lead.into());
    let end = last + Days::new(trail.into());
    start.iter_days().take_while(|day| *day <= end).collect()
}

pub fn compact_days(start: NaiveDate) -> Vec<NaiveDate> {
    let first = start - Days::new(COMPACT_PAST_DAYS);
    first
        .iter_days()
        .take((COMPACT_PAST_DAYS + COMPACT_FUTURE_DAYS) as usize)
        .collect()
}

fn weekend(day: NaiveDate) -> bool {
    matches!(day.weekday(), chrono::Weekday::Sat | chrono::Weekday::Sun)
}

fn is_weekend_weekday_index(weekday_index: usize) -> bool {
    matches!(weekday_index % 7, 0 | 6)
}

pub fn visible_count(total: usize, chip: f32, available: Option<f32>) -> usize {
    let Some(available) = available else {
        return total;
    };
    let all = total as f32 * chip + total.saturating_sub(1) as f32 * CHIP_GAP;
    if all <= available {
        return total;
    }
    let (mut count, mut used) = (0, 0.);
    while count < total {
        let next = chip + if count > 0 { CHIP_GAP } else { 0. };
        let more = if total - count - 1 > 0 {
            chip + CHIP_GAP
        } else {
            0.
        };
        if used + next + more > available {
            break;
        }
        used += next;
        count += 1;
    }
    count.max(1).min(total)
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Clock {
    pub use_24_hour_time: bool,
    pub timezone: Option<Tz>,
}

impl Clock {
    fn local(&self, instant: DateTime<Utc>) -> NaiveDateTime {
        match self.timezone {
            Some(timezone) => instant.with_timezone(&timezone).naive_local(),
            None => instant.with_timezone(&Local).naive_local(),
        }
    }

    fn today(&self) -> NaiveDate {
        self.local(Utc::now()).date()
    }

    fn time(&self, at: NaiveDateTime) -> String {
        at.format(if self.use_24_hour_time {
            "%H:%M"
        } else {
            "%-I:%M %p"
        })
        .to_string()
    }

    fn date_time(&self, at: NaiveDateTime) -> String {
        format!("{} {}", at.format("%b %-d, %Y"), self.time(at))
    }
}

pub(crate) fn parse_instant(value: &str) -> Option<DateTime<Utc>> {
    let value = value.trim();
    DateTime::parse_from_rfc3339(value)
        .map(|date| date.to_utc())
        .ok()
        .or_else(|| {
            ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"]
                .iter()
                .find_map(|format| NaiveDateTime::parse_from_str(value, format).ok())
                .map(|date| date.and_utc())
        })
        .or_else(|| {
            NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .ok()
                .and_then(|date| date.and_hms_opt(0, 0, 0))
                .map(|date| date.and_utc())
        })
}

pub(crate) fn parse_color(value: &str) -> Option<Hsla> {
    let hex = value.trim().strip_prefix('#')?;
    let expanded = match hex.len() {
        3 => hex.chars().flat_map(|c| [c, c]).collect::<String>(),
        6 | 8 => hex[..6].to_owned(),
        _ => return None,
    };
    u32::from_str_radix(&expanded, 16)
        .ok()
        .map(|value| rgb(value).into())
}

#[derive(Clone)]
enum ChipMenu {
    Note(SessionId),
    Event(Arc<str>, Arc<str>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CalendarItem {
    pub id: Arc<str>,
    pub note: bool,
    pub title: Arc<str>,
    pub start: Arc<str>,
    pub end: Arc<str>,
    pub all_day: bool,
    pub color: Arc<str>,
    pub location: Arc<str>,
    pub meeting_link: Arc<str>,
    pub description: Arc<str>,
    pub session: Option<SessionId>,
    pub folder: Arc<str>,
    pub series: Arc<str>,
    pub tracking: Arc<str>,
}

impl CalendarItem {
    fn day(&self, clock: &Clock) -> Option<NaiveDate> {
        if self.all_day {
            NaiveDate::parse_from_str(self.start.trim().get(..10)?, "%Y-%m-%d").ok()
        } else {
            parse_instant(&self.start).map(|at| clock.local(at).date())
        }
    }

    fn title(&self, cx: &App) -> SharedString {
        if self.title.trim().is_empty() {
            crate::i18n::t_shared("Busy", cx)
        } else {
            SharedString::from(self.title.clone())
        }
    }

    fn chip_height(&self) -> f32 {
        if self.all_day && !self.note {
            ALL_DAY_CHIP_HEIGHT
        } else {
            CHIP_HEIGHT
        }
    }
}

pub fn by_day(items: &[CalendarItem], clock: &Clock) -> HashMap<NaiveDate, Vec<CalendarItem>> {
    let mut days = HashMap::<NaiveDate, Vec<CalendarItem>>::new();
    for item in items {
        if let Some(day) = item.day(clock) {
            days.entry(day).or_default().push(item.clone());
        }
    }
    for items in days.values_mut() {
        items.sort_by_cached_key(|item| {
            let start = parse_instant(&item.start);
            (
                item.note,
                !item.all_day,
                start.is_none(),
                start,
                item.title.clone(),
                item.id.clone(),
            )
        });
    }
    days
}

#[derive(Clone, Debug, PartialEq)]
pub struct CalendarPage {
    pub from: NaiveDate,
    pub to: NaiveDate,
    pub items: Arc<[CalendarItem]>,
    pub overflow: bool,
    pub rules: Arc<SeriesRules>,
    pub templates: Arc<TemplateLibrary>,
}

fn field(row: &Value, key: &str) -> Arc<str> {
    row.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .into()
}

macro_rules! note_by_identity {
    () => {
        "FROM sessions s
                 LEFT JOIN events linked_event ON linked_event.id = s.event_id
                 LEFT JOIN calendars linked_cal ON linked_cal.id = COALESCE(
                     NULLIF(linked_event.calendar_id, ''),
                     CASE WHEN json_valid(s.event_json)
                         THEN NULLIF(json_extract(s.event_json, '$.calendar_id'), '')
                     END,
                     ''
                 )
                 WHERE s.deleted_at IS NULL
                     AND s.external_event_id <> ''
                     AND e.tracking_id_event <> ''
                     AND s.external_provider = e.provider
                     AND s.external_event_id = e.tracking_id_event
                     AND (
                         (e.calendar_id <> '' AND COALESCE(
                             NULLIF(linked_event.calendar_id, ''),
                             CASE WHEN json_valid(s.event_json)
                                 THEN NULLIF(json_extract(s.event_json, '$.calendar_id'), '')
                             END,
                             ''
                         ) = e.calendar_id)
                         OR (
                             COALESCE(c.tracking_id_calendar, '') <> ''
                             AND COALESCE(
                                 CASE WHEN json_valid(s.event_json)
                                     THEN NULLIF(json_extract(s.event_json, '$.tracking_id_calendar'), '')
                                 END,
                                 CASE WHEN linked_cal.provider = e.provider
                                     THEN NULLIF(linked_cal.tracking_id_calendar, '')
                                 END,
                                 ''
                             ) = c.tracking_id_calendar
                         )
                     )
                 "
    };
}
pub(super) use note_by_identity;

const ITEM_QUERY: &str = concat!(
    "WITH visible_events AS MATERIALIZED (
        SELECT e.id, e.calendar_id, e.tracking_id_event, e.provider,
            substr(e.title,1,4096) AS title, e.started_at AS start, e.ended_at AS end,
            e.is_all_day AS all_day, COALESCE(c.color,'') AS color,
            substr(e.location,1,4096) AS location, substr(e.meeting_link,1,4096) AS meeting_link,
            substr(e.description,1,16384) AS description, e.recurrence_series_id AS series,
            COALESCE(
                (SELECT s.id FROM sessions s
                 WHERE s.event_id = e.id AND s.deleted_at IS NULL
                 ORDER BY s.created_at, s.id LIMIT 1),
                (SELECT s.id ",
    note_by_identity!(),
    "ORDER BY s.created_at, s.id LIMIT 1)
            ) AS resolved_session_id
        FROM events e LEFT JOIN calendars c ON c.id = e.calendar_id AND c.deleted_at IS NULL
        WHERE e.deleted_at IS NULL AND e.started_at >= ?1 AND e.started_at < ?2
            AND NOT EXISTS(
                SELECT 1 FROM app_settings a,
                    json_each(CASE WHEN json_valid(a.value_json) AND json_type(a.value_json) = 'array' THEN a.value_json ELSE '[]' END) ignored
                WHERE a.id IN ('ignored_events', 'ignored_recurring_series')
                    AND ((a.id = 'ignored_events' AND json_extract(ignored.value,'$.tracking_id') = e.tracking_id_event)
                        OR (a.id = 'ignored_recurring_series' AND json_extract(ignored.value,'$.id') = e.recurrence_series_id))
            )
    )
    SELECT 0 AS note, ve.id, ve.title, ve.start, ve.end, ve.all_day, ve.color,
        ve.location, ve.meeting_link, ve.description,
        ve.resolved_session_id AS session_id,
        COALESCE(linked.folder_path, '') AS folder,
        ve.series, ve.tracking_id_event AS tracking
    FROM visible_events ve
    LEFT JOIN sessions linked ON linked.id = ve.resolved_session_id
    UNION ALL
    SELECT 1, s.id, substr(s.title,1,4096), s.created_at, '', 0, '', '', '', '', s.id, s.folder_path, '', ''
    FROM sessions s
    WHERE s.deleted_at IS NULL AND s.title <> '' AND s.event_json = ''
        AND s.created_at >= ?1 AND s.created_at < ?2
        AND (
            s.event_id = ''
            OR NOT EXISTS(SELECT 1 FROM events e WHERE e.id = s.event_id AND e.deleted_at IS NULL)
        )
        AND (
            s.event_id = ''
            OR s.external_event_id = ''
            OR s.external_provider = ''
            OR NOT EXISTS(
                SELECT 1 FROM events e
                LEFT JOIN calendars c ON c.id = e.calendar_id AND c.deleted_at IS NULL
                JOIN events linked_event ON linked_event.id = s.event_id
                LEFT JOIN calendars linked_cal ON linked_cal.id = linked_event.calendar_id
                WHERE e.deleted_at IS NULL
                    AND e.tracking_id_event <> ''
                    AND e.provider = s.external_provider
                    AND e.tracking_id_event = s.external_event_id
                    AND (
                        (e.calendar_id <> '' AND linked_event.calendar_id = e.calendar_id)
                        OR (
                            COALESCE(c.tracking_id_calendar, '') <> ''
                            AND linked_cal.provider = e.provider
                            AND COALESCE(linked_cal.tracking_id_calendar, '') = c.tracking_id_calendar
                        )
                    )
            )
        )
    ORDER BY start, id LIMIT 1001"
);

pub(crate) const ITEM_CHANGES: &str = "SELECT EXISTS(SELECT 1 FROM events) AS events,
    EXISTS(SELECT 1 FROM calendars) AS calendars, EXISTS(SELECT 1 FROM sessions) AS sessions,
    EXISTS(SELECT 1 FROM app_settings) AS app_settings";

fn query_bounds(from: NaiveDate, to: NaiveDate) -> [Value; 2] {
    [
        json!((from - Days::new(1)).to_string()),
        json!((to + Days::new(2)).to_string()),
    ]
}

pub fn load_calendar(
    runtime: &RuntimeHandle,
    from: NaiveDate,
    to: NaiveDate,
    cancel: CancellationToken,
) -> Result<Reply<CalendarPage>> {
    runtime.read(cancel, move |services| async move {
        let rows = services
            .executor
            .execute_for_display(ITEM_QUERY.into(), query_bounds(from, to).to_vec(), "title")
            .await
            .map_err(failure)?;
        let rules = services
            .executor
            .execute(calendar_rules::QUERY.into(), vec![])
            .await
            .map_err(failure)?;
        let templates = services
            .executor
            .execute(templates::LIBRARY_SQL.into(), vec![])
            .await
            .map_err(failure)?;
        let items = rows
            .iter()
            .take(MAX_ITEMS)
            .map(|row| CalendarItem {
                id: field(row, "id"),
                note: row["note"] == 1,
                title: field(row, "title"),
                start: field(row, "start"),
                end: field(row, "end"),
                all_day: row["all_day"] == 1,
                color: field(row, "color"),
                location: field(row, "location"),
                meeting_link: field(row, "meeting_link"),
                description: field(row, "description"),
                session: row["session_id"].as_str().map(|id| SessionId(id.into())),
                folder: field(row, "folder"),
                series: field(row, "series"),
                tracking: field(row, "tracking"),
            })
            .collect();
        Ok(CalendarPage {
            from,
            to,
            items,
            overflow: rows.len() > MAX_ITEMS,
            rules: Arc::new(SeriesRules::from_rows(&rules)),
            templates: Arc::new(templates::decode_library(&templates)),
        })
    })
}

pub struct CalendarOpen(pub SessionId);

async fn resolve_event_session(
    executor: &anlg_db_execute::DbExecutor,
    event_id: &str,
    tracking: &str,
    provider: &str,
    calendar_id: &str,
    calendar_tracking_id: &str,
) -> Result<Option<SessionId>> {
    let rows = executor
        .execute(
            "SELECT id FROM (
                SELECT s.id, 0 AS priority, s.created_at FROM sessions s
                WHERE s.deleted_at IS NULL AND s.event_id = ?1
                UNION ALL
                SELECT s.id, 1 AS priority, s.created_at FROM sessions s
                LEFT JOIN events linked_event ON linked_event.id = s.event_id
                LEFT JOIN calendars linked_cal ON linked_cal.id = COALESCE(
                    NULLIF(linked_event.calendar_id, ''),
                    CASE WHEN json_valid(s.event_json)
                        THEN NULLIF(json_extract(s.event_json, '$.calendar_id'), '')
                    END,
                    ''
                )
                WHERE s.deleted_at IS NULL
                    AND s.external_event_id <> ''
                    AND ?2 <> ''
                    AND s.external_event_id = ?2
                    AND s.external_provider = ?3
                    AND (
                        (?4 <> '' AND COALESCE(
                            NULLIF(linked_event.calendar_id, ''),
                            CASE WHEN json_valid(s.event_json)
                                THEN NULLIF(json_extract(s.event_json, '$.calendar_id'), '')
                            END,
                            ''
                        ) = ?4)
                        OR (
                            ?5 <> ''
                            AND COALESCE(
                                CASE WHEN json_valid(s.event_json)
                                    THEN NULLIF(json_extract(s.event_json, '$.tracking_id_calendar'), '')
                                END,
                                CASE WHEN linked_cal.provider = ?3
                                    THEN NULLIF(linked_cal.tracking_id_calendar, '')
                                END,
                                ''
                            ) = ?5
                        )
                    )
            ) ORDER BY priority, created_at, id LIMIT 1"
                .into(),
            vec![
                json!(event_id),
                json!(tracking),
                json!(provider),
                json!(calendar_id),
                json!(calendar_tracking_id),
            ],
        )
        .await
        .map_err(failure)?;
    Ok(rows
        .first()
        .and_then(|row| row["id"].as_str())
        .map(|id| SessionId(id.into())))
}

pub(super) async fn find_event_session(
    executor: &anlg_db_execute::DbExecutor,
    event_id: &str,
) -> Result<Option<SessionId>> {
    let rows = executor
        .execute(
            "SELECT e.tracking_id_event, e.provider, e.calendar_id, COALESCE(c.tracking_id_calendar, '') AS calendar_tracking_id
                FROM events e
                LEFT JOIN calendars c ON c.id = e.calendar_id
                WHERE e.id=? AND e.deleted_at IS NULL"
                .into(),
            vec![json!(event_id)],
        )
        .await
        .map_err(failure)?;
    let Some(event) = rows.first() else {
        return Ok(None);
    };
    let tracking = event["tracking_id_event"].as_str().unwrap_or("");
    let provider = event["provider"].as_str().unwrap_or("");
    let calendar_id = event["calendar_id"].as_str().unwrap_or("");
    let calendar_tracking_id = event["calendar_tracking_id"].as_str().unwrap_or("");
    resolve_event_session(
        executor,
        event_id,
        tracking,
        provider,
        calendar_id,
        calendar_tracking_id,
    )
    .await
}

fn build_event_json(
    event: &Value,
    tracking: &str,
    calendar_id: &str,
    calendar_tracking_id: &str,
) -> Value {
    json!({
        "tracking_id": tracking,
        "calendar_id": calendar_id,
        "tracking_id_calendar": calendar_tracking_id,
        "title": event["title"],
        "started_at": event["started_at"],
        "ended_at": event["ended_at"],
        "is_all_day": event["is_all_day"] == 1,
        "has_recurrence_rules": event["has_recurrence_rules"] == 1,
        "location": event["location"],
        "meeting_link": event["meeting_link"],
        "description": event["description"],
        "recurrence_series_id": event["recurrence_series_id"]
    })
}

pub(super) const LIVE_NOW_MS_SQL: &str = "CAST(unixepoch('now', 'subsec') * 1000 AS INTEGER)";

#[cfg(test)]
type BriefCommitHook = (
    std::sync::mpsc::Sender<()>,
    tokio::sync::oneshot::Receiver<()>,
);

#[cfg(test)]
fn brief_commit_hooks() -> &'static std::sync::Mutex<HashMap<Arc<str>, BriefCommitHook>> {
    static HOOKS: std::sync::OnceLock<std::sync::Mutex<HashMap<Arc<str>, BriefCommitHook>>> =
        std::sync::OnceLock::new();
    HOOKS.get_or_init(std::sync::Mutex::default)
}

#[cfg(test)]
pub(super) struct BriefCommitPauseGuard(Arc<str>);

#[cfg(test)]
impl Drop for BriefCommitPauseGuard {
    fn drop(&mut self) {
        if let Ok(mut hooks) = brief_commit_hooks().lock() {
            hooks.remove(&self.0);
        }
    }
}

#[cfg(test)]
pub(super) fn pause_before_brief_commit_for_test(
    event_id: Arc<str>,
) -> (
    std::sync::mpsc::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
    BriefCommitPauseGuard,
) {
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (continue_tx, continue_rx) = tokio::sync::oneshot::channel();
    brief_commit_hooks()
        .lock()
        .unwrap()
        .insert(event_id.clone(), (entered_tx, continue_rx));
    (entered_rx, continue_tx, BriefCommitPauseGuard(event_id))
}

#[cfg(test)]
async fn maybe_pause_before_brief_commit(event_id: &str) {
    let hook = brief_commit_hooks()
        .lock()
        .ok()
        .and_then(|mut hooks| hooks.remove(event_id));
    if let Some((entered_tx, continue_rx)) = hook {
        let _ = entered_tx.send(());
        let _ = continue_rx.await;
    }
}

fn event_session_insert_statement(
    id: &str,
    event_json: &Value,
    event_id: &str,
    tracking: &str,
    provider: &str,
    viewer: Option<&str>,
    calendar_id: &str,
    calendar_tracking_id: &str,
    folder: Option<&str>,
    schedule_guard: Option<(&str, i64)>,
    expected_rows: Option<u64>,
) -> anlg_db_execute::TransactionStatement {
    let mut params = vec![
        json!(id),
        json!(event_json.to_string()),
        json!(event_id),
        json!(tracking),
        json!(provider),
        json!(viewer),
        json!(calendar_id),
        json!(calendar_tracking_id),
        json!(folder),
    ];
    let schedule_guard = if let Some((started_at, deadline_ms)) = schedule_guard {
        params.push(json!(started_at));
        params.push(json!(deadline_ms));
        format!(" AND is_all_day = 0 AND started_at = ?10 AND {LIVE_NOW_MS_SQL} <= ?11")
    } else {
        String::new()
    };
    let live_folder = "?9<>'' AND EXISTS(SELECT 1 FROM (SELECT path AS live FROM folders WHERE deleted_at IS NULL UNION ALL SELECT folder_path FROM sessions WHERE deleted_at IS NULL UNION ALL SELECT folder_path FROM folder_attachments WHERE deleted_at IS NULL) WHERE live=?9 OR substr(live,1,length(?9)+1)=?9||'/')";
    statement(
        format!(
            "INSERT INTO sessions(id,workspace_id,owner_user_id,title,started_at,ended_at,event_id,external_event_id,external_provider,series_id,event_json,folder_path)
                SELECT ?1,COALESCE((SELECT workspace_id FROM new_note_folder_homes WHERE {live_folder} AND workspace_id IS NOT NULL AND (folder_path=?9 OR substr(?9,1,length(folder_path)+1)=folder_path||'/') ORDER BY length(folder_path) DESC LIMIT 1),(SELECT workspace_id FROM new_note_homes WHERE event_id=?3)),
                    COALESCE((SELECT library_workspace_id FROM local_library_connections WHERE active=1),NULLIF(NULLIF(?6,''),'00000000-0000-0000-0000-000000000000'),NULLIF((SELECT json_extract(value_json,'$.workspace_id') FROM app_settings WHERE id='cloudsync_workspace_binding'),'')),
                    title,started_at,ended_at,id,tracking_id_event,provider,recurrence_series_id,?2,
                    CASE WHEN {live_folder} THEN ?9 ELSE '' END
                FROM events WHERE id=?3 AND deleted_at IS NULL{schedule_guard}
                    AND NOT EXISTS(SELECT 1 FROM sessions WHERE deleted_at IS NULL AND event_id=?3)
                    AND (?4='' OR NOT EXISTS(
                        SELECT 1 FROM sessions s
                        LEFT JOIN events linked_event ON linked_event.id = s.event_id
                        LEFT JOIN calendars linked_cal ON linked_cal.id = COALESCE(
                            NULLIF(linked_event.calendar_id, ''),
                            CASE WHEN json_valid(s.event_json)
                                THEN NULLIF(json_extract(s.event_json, '$.calendar_id'), '')
                            END,
                            ''
                        )
                        WHERE s.deleted_at IS NULL
                            AND s.external_event_id <> ''
                            AND s.external_event_id = ?4
                            AND s.external_provider = ?5
                            AND (
                                (?7 <> '' AND COALESCE(
                                    NULLIF(linked_event.calendar_id, ''),
                                    CASE WHEN json_valid(s.event_json)
                                        THEN NULLIF(json_extract(s.event_json, '$.calendar_id'), '')
                                    END,
                                    ''
                                ) = ?7)
                                OR (
                                    ?8 <> ''
                                    AND COALESCE(
                                        CASE WHEN json_valid(s.event_json)
                                            THEN NULLIF(json_extract(s.event_json, '$.tracking_id_calendar'), '')
                                        END,
                                        CASE WHEN linked_cal.provider = ?5
                                            THEN NULLIF(linked_cal.tracking_id_calendar, '')
                                        END,
                                        ''
                                    ) = ?8
                                )
                            )
                    ))"
        ),
        params,
        expected_rows,
    )
}

async fn series_folder(
    executor: &anlg_db_execute::DbExecutor,
    event: &Value,
) -> Result<Option<Arc<str>>> {
    let series = event["recurrence_series_id"].as_str().unwrap_or("");
    if series.is_empty() {
        return Ok(None);
    }
    let rules = executor
        .execute(calendar_rules::QUERY.into(), vec![])
        .await
        .map_err(failure)?;
    Ok(SeriesRules::from_rows(&rules).folder(series).cloned())
}

fn event_session_follow_up_statements(
    session_id: &str,
    participants: &[Value],
) -> Vec<anlg_db_execute::TransactionStatement> {
    let mut statements = Vec::new();
    let mut emails = std::collections::HashSet::new();
    for person in participants {
        if person["is_current_user"] == true {
            continue;
        }
        let email = person["email"].as_str().unwrap_or("").trim().to_lowercase();
        if email.is_empty() || !emails.insert(email.clone()) {
            continue;
        }
        let human = uuid::Uuid::new_v4().to_string();
        let name = person["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .unwrap_or(&email);
        statements.push(statement(
            "INSERT INTO humans(id,workspace_id,owner_user_id,name,email) SELECT ?1,workspace_id,owner_user_id,?2,?3 FROM sessions WHERE id=?4 AND NOT EXISTS(SELECT 1 FROM humans WHERE lower(email)=?3 AND deleted_at IS NULL)".into(),
            vec![json!(human), json!(name), json!(email), json!(session_id)],
            None,
        ));
        statements.push(statement(
            "INSERT INTO session_participants(id,workspace_id,owner_user_id,session_id,human_id,display_name,email,source)
                SELECT ?1,s.workspace_id,s.owner_user_id,s.id,h.id,?2,?3,'auto' FROM sessions s JOIN humans h ON lower(h.email)=?3 AND h.deleted_at IS NULL
                WHERE s.id=?4 AND h.id IS NOT s.owner_user_id
                AND NOT EXISTS(SELECT 1 FROM humans owner WHERE owner.id=s.owner_user_id AND lower(owner.email)=?3 AND owner.deleted_at IS NULL)
                AND NOT EXISTS(SELECT 1 FROM session_participants p WHERE p.session_id=s.id AND p.deleted_at IS NULL AND (p.human_id=h.id OR lower(p.email)=?3))
                ORDER BY h.id LIMIT 1".into(),
            vec![
                json!(uuid::Uuid::new_v4().to_string()),
                json!(name),
                json!(email),
                json!(session_id),
            ],
            None,
        ));
    }
    statements
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum AtomicBriefCommit {
    Written(SessionId),
    SkippedNonEmpty(SessionId),
    SkippedExpired,
    SkippedRescheduled,
}

async fn load_scheduled_brief_event(
    executor: &anlg_db_execute::DbExecutor,
    event_id: &str,
) -> Result<Option<Value>> {
    let rows = executor
        .execute(
            "SELECT e.*, COALESCE(c.tracking_id_calendar, '') AS calendar_tracking_id,
                EXISTS(SELECT 1 FROM app_settings a,
                    json_each(CASE WHEN json_valid(a.value_json) AND json_type(a.value_json) = 'array' THEN a.value_json ELSE '[]' END) ignored
                    WHERE ignored.type = 'object' AND (
                        (a.id = 'ignored_events' AND e.tracking_id_event <> '' AND json_extract(ignored.value,'$.tracking_id') = e.tracking_id_event)
                        OR (a.id = 'ignored_recurring_series' AND e.recurrence_series_id <> ''
                            AND json_extract(ignored.value,'$.id') = e.recurrence_series_id))) AS ignored
             FROM events e
             LEFT JOIN calendars c ON c.id = e.calendar_id
             WHERE e.id = ? AND e.deleted_at IS NULL AND e.is_all_day = 0 AND e.started_at <> ''
             LIMIT 1"
                .into(),
            vec![json!(event_id)],
        )
        .await
        .map_err(failure)?;
    Ok(rows.into_iter().next())
}

async fn classify_brief_commit_conflict(
    executor: &anlg_db_execute::DbExecutor,
    event_id: &str,
    expected_start_ms: Option<i64>,
    previous_started_at: &str,
    tracking: &str,
    provider: &str,
    calendar_id: &str,
    calendar_tracking_id: &str,
    existing_session: Option<SessionId>,
) -> Result<AtomicBriefCommit> {
    let Some(event) = load_scheduled_brief_event(executor, event_id).await? else {
        return Ok(AtomicBriefCommit::SkippedExpired);
    };
    let meeting = crate::meeting::schedule::brief_schedule::BriefMeeting::from_row(&event);
    if !meeting.eligible() {
        return Ok(AtomicBriefCommit::SkippedExpired);
    }
    let Some(latest_start_ms) = meeting.start_ms() else {
        return Ok(AtomicBriefCommit::SkippedExpired);
    };
    if Utc::now().timestamp_millis() > latest_start_ms {
        return Ok(AtomicBriefCommit::SkippedExpired);
    }
    if expected_start_ms.is_some_and(|expected| latest_start_ms != expected)
        || meeting.started_at.as_ref() != previous_started_at
    {
        return Ok(AtomicBriefCommit::SkippedRescheduled);
    }
    if let Some(session) = existing_session {
        let doc_rows = executor
            .execute(
                "SELECT body, body_format FROM session_documents
                 WHERE session_id = ? AND kind = 'note' AND deleted_at IS NULL
                 LIMIT 1"
                    .into(),
                vec![json!(session.0)],
            )
            .await
            .map_err(failure)?;
        let still_empty = doc_rows.first().is_none_or(|doc| {
            super::open_note::brief::is_empty_memo_body(
                doc["body"].as_str().unwrap_or_default(),
                doc["body_format"].as_str().unwrap_or_default(),
            )
        });
        if still_empty {
            return Ok(AtomicBriefCommit::SkippedExpired);
        }
        return Ok(AtomicBriefCommit::SkippedNonEmpty(session));
    }
    if let Some(winner) = resolve_event_session(
        executor,
        event_id,
        tracking,
        provider,
        calendar_id,
        calendar_tracking_id,
    )
    .await?
    {
        Ok(AtomicBriefCommit::SkippedNonEmpty(winner))
    } else {
        Ok(AtomicBriefCommit::SkippedExpired)
    }
}

pub(super) fn commit_scheduled_brief_for_event(
    runtime: &RuntimeHandle,
    event_id: Arc<str>,
    viewer: Option<Arc<str>>,
    expected_start_ms: Option<i64>,
    brief_body: String,
    cancellation: CancellationToken,
) -> Result<Reply<AtomicBriefCommit>> {
    let brief_marker = super::open_note::brief::brief_marker(&brief_body);
    runtime.submit(move |services| async move {
        if cancellation.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let executor = &services.executor;
        let Some(event) = load_scheduled_brief_event(executor, &event_id).await? else {
            return Ok(AtomicBriefCommit::SkippedExpired);
        };
        let meeting = crate::meeting::schedule::brief_schedule::BriefMeeting::from_row(&event);
        if !meeting.eligible() {
            return Ok(AtomicBriefCommit::SkippedExpired);
        }
        let Some(current_start_ms) = meeting.start_ms() else {
            return Ok(AtomicBriefCommit::SkippedExpired);
        };
        if Utc::now().timestamp_millis() > current_start_ms {
            return Ok(AtomicBriefCommit::SkippedExpired);
        }
        if expected_start_ms.is_some_and(|expected| current_start_ms != expected) {
            return Ok(AtomicBriefCommit::SkippedRescheduled);
        }

        let started_at = event["started_at"].as_str().unwrap_or("");
        let tracking = event["tracking_id_event"].as_str().unwrap_or("");
        let provider = event["provider"].as_str().unwrap_or("");
        let calendar_id = event["calendar_id"].as_str().unwrap_or("");
        let calendar_tracking_id = event["calendar_tracking_id"].as_str().unwrap_or("");

        if let Some(existing_session) = resolve_event_session(
            executor,
            &event_id,
            tracking,
            provider,
            calendar_id,
            calendar_tracking_id,
        )
        .await?
        {
            let doc_rows = executor
                .execute(
                    "SELECT id, body_format, body, updated_at FROM session_documents
                     WHERE session_id = ? AND kind = 'note' AND deleted_at IS NULL
                     LIMIT 1"
                        .into(),
                    vec![json!(existing_session.0)],
                )
                .await
                .map_err(failure)?;
            #[cfg(test)]
            maybe_pause_before_brief_commit(&event_id).await;
            if cancellation.is_cancelled() {
                return Err(ServiceError::Cancelled);
            }
            if let Some(doc) = doc_rows.first() {
                let doc_id = doc["id"].as_str().unwrap_or_default();
                let body_format = doc["body_format"].as_str().unwrap_or_default();
                let body = doc["body"].as_str().unwrap_or_default();
                let updated_at = doc["updated_at"].as_str().unwrap_or_default();
                if !super::open_note::brief::is_empty_memo_body(body, body_format) {
                    return Ok(AtomicBriefCommit::SkippedNonEmpty(existing_session));
                }
                match transaction(
                    executor,
                    vec![statement(
                        format!(
                            "UPDATE session_documents
                             SET body = ?1, body_format = 'prosemirror_json',
                                 generation_metadata_json = json_set(CASE WHEN json_valid(generation_metadata_json) THEN generation_metadata_json ELSE '{{}}' END, '$.pre_meeting_brief', ?10),
                                 updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now')
                             WHERE id = ?2 AND session_id = ?3 AND body = ?4 AND body_format = ?5
                               AND updated_at = ?6 AND deleted_at IS NULL
                               AND EXISTS (SELECT 1 FROM sessions WHERE id = ?3 AND deleted_at IS NULL)
                               AND EXISTS (SELECT 1 FROM events WHERE id = ?7 AND deleted_at IS NULL AND is_all_day = 0 AND started_at = ?8)
                               AND {LIVE_NOW_MS_SQL} <= ?9"
                        ),
                        vec![
                            json!(brief_body),
                            json!(doc_id),
                            json!(existing_session.0),
                            json!(body),
                            json!(body_format),
                            json!(updated_at),
                            json!(event_id),
                            json!(started_at),
                            json!(current_start_ms),
                            json!(brief_marker),
                        ],
                        Some(1),
                    )],
                )
                .await
                {
                    Ok(()) => {
                        services.observe_document(
                            &desktop_runtime::DocumentId(doc_id.into()),
                            &existing_session,
                        );
                        return Ok(AtomicBriefCommit::Written(existing_session));
                    }
                    Err(ServiceError::Conflict) => {
                        return classify_brief_commit_conflict(
                            executor,
                            &event_id,
                            expected_start_ms,
                            started_at,
                            tracking,
                            provider,
                            calendar_id,
                            calendar_tracking_id,
                            Some(existing_session),
                        )
                        .await;
                    }
                    Err(error) => return Err(error),
                }
            } else {
                let doc_id = existing_session.0.clone();
                match transaction(
                    executor,
                    vec![statement(
                        format!(
                            "INSERT INTO session_documents (id, workspace_id, session_id, kind, body_format, body, generation_metadata_json, created_by, updated_by)
                             SELECT ?1, workspace_id, id, 'note', 'prosemirror_json', ?2, json_object('pre_meeting_brief', ?7), owner_user_id, owner_user_id
                             FROM sessions
                             WHERE id = ?3 AND deleted_at IS NULL
                               AND NOT EXISTS (SELECT 1 FROM session_documents WHERE session_id = sessions.id AND kind = 'note' AND deleted_at IS NULL)
                               AND EXISTS (SELECT 1 FROM events WHERE id = ?4 AND deleted_at IS NULL AND is_all_day = 0 AND started_at = ?5)
                               AND {LIVE_NOW_MS_SQL} <= ?6
                             ON CONFLICT(id) DO UPDATE SET
                               kind = 'note',
                               body_format = excluded.body_format,
                               body = excluded.body,
                               generation_metadata_json = excluded.generation_metadata_json,
                               updated_by = excluded.updated_by,
                               updated_at = strftime('%Y-%m-%dT%H:%M:%fZ','now'),
                               deleted_at = NULL
                             WHERE session_documents.deleted_at IS NOT NULL
                               AND session_documents.session_id = excluded.session_id"
                        ),
                        vec![
                            json!(doc_id),
                            json!(brief_body),
                            json!(existing_session.0),
                            json!(event_id),
                            json!(started_at),
                            json!(current_start_ms),
                            json!(brief_marker),
                        ],
                        Some(1),
                    )],
                )
                .await
                {
                    Ok(()) => {
                        services.observe_document(
                            &desktop_runtime::DocumentId(doc_id),
                            &existing_session,
                        );
                        return Ok(AtomicBriefCommit::Written(existing_session));
                    }
                    Err(ServiceError::Conflict) => {
                        return classify_brief_commit_conflict(
                            executor,
                            &event_id,
                            expected_start_ms,
                            started_at,
                            tracking,
                            provider,
                            calendar_id,
                            calendar_tracking_id,
                            Some(existing_session),
                        )
                        .await;
                    }
                    Err(error) => return Err(error),
                }
            }
        }

        let participants: Value =
            serde_json::from_str(event["participants_json"].as_str().unwrap_or("[]"))
                .map_err(failure)?;
        let participants = participants
            .as_array()
            .ok_or_else(|| failure("Invalid event participants"))?;
        let id = uuid::Uuid::new_v4().to_string();
        let event_json = build_event_json(&event, tracking, calendar_id, calendar_tracking_id);
        let folder = series_folder(executor, &event).await?;

        let mut statements = vec![
            event_session_insert_statement(
                &id,
                &event_json,
                &event_id,
                tracking,
                provider,
                viewer.as_deref(),
                calendar_id,
                calendar_tracking_id,
                folder.as_deref(),
                Some((started_at, current_start_ms)),
                Some(1),
            ),
            statement(
                "INSERT INTO session_documents(id,workspace_id,session_id,kind,body_format,body,generation_metadata_json,created_by,updated_by)
                 SELECT id,workspace_id,id,'note','prosemirror_json',?2,json_object('pre_meeting_brief',?3),owner_user_id,owner_user_id
                 FROM sessions WHERE id=?1"
                    .into(),
                vec![json!(id), json!(brief_body), json!(brief_marker)],
                Some(1),
            ),
        ];
        statements.extend(event_session_follow_up_statements(
            &id,
            participants,
        ));
        #[cfg(test)]
        maybe_pause_before_brief_commit(&event_id).await;
        if cancellation.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        match transaction(executor, statements).await {
            Ok(()) => {
                crate::telemetry::track("note_created", &[("has_event_id", json!(true))]);
                let session_id = SessionId(id.as_str().into());
                services.observe_document(&desktop_runtime::DocumentId(id.into()), &session_id);
                Ok(AtomicBriefCommit::Written(session_id))
            }
            Err(ServiceError::Conflict) => {
                classify_brief_commit_conflict(
                    executor,
                    &event_id,
                    expected_start_ms,
                    started_at,
                    tracking,
                    provider,
                    calendar_id,
                    calendar_tracking_id,
                    None,
                )
                .await
            }
            Err(error) => Err(error),
        }
    })
}

pub(crate) const UNREADABLE_EVENT: &str = "The event could not be read: ";

fn unreadable_event(error: impl std::fmt::Display) -> ServiceError {
    failure(format!("{UNREADABLE_EVENT}{error}"))
}

pub fn open_event(
    runtime: &RuntimeHandle,
    event_id: Arc<str>,
    viewer: Option<Arc<str>>,
) -> Result<Reply<SessionId>> {
    open_event_in(runtime, event_id, viewer, None, false)
}

pub fn open_event_in(
    runtime: &RuntimeHandle,
    event_id: Arc<str>,
    viewer: Option<Arc<str>>,
    folder: Option<Arc<str>>,
    create: bool,
) -> Result<Reply<SessionId>> {
    runtime.submit(move |services| async move {
        let executor = &services.executor;
        let rows = executor
            .execute(
                "SELECT e.*, COALESCE(c.tracking_id_calendar, '') AS calendar_tracking_id FROM events e LEFT JOIN calendars c ON c.id = e.calendar_id WHERE e.id=? AND e.deleted_at IS NULL".into(),
                vec![json!(event_id)],
            )
            .await
            .map_err(|error| match error {
                anlg_db_execute::Error::Sqlx(sqlx::Error::ColumnDecode { .. }) => {
                    unreadable_event(error)
                }
                error => failure(error),
            })?;
        let event = rows.first().ok_or(ServiceError::Conflict)?;
        let participants: Value = serde_json::from_str(event["participants_json"].as_str().unwrap_or("[]")).map_err(unreadable_event)?;
        let participants = participants.as_array().ok_or_else(|| unreadable_event("Invalid event participants"))?;
        let id = uuid::Uuid::new_v4().to_string();
        let tracking = event["tracking_id_event"].as_str().unwrap_or("");
        let provider = event["provider"].as_str().unwrap_or("");
        let calendar_id = event["calendar_id"].as_str().unwrap_or("");
        let calendar_tracking_id = event["calendar_tracking_id"].as_str().unwrap_or("");
        let event_json = build_event_json(event, tracking, calendar_id, calendar_tracking_id);
        let folder = match folder {
            Some(folder) => Some(folder),
            None => series_folder(executor, event).await?,
        };
        if let Some(folder) = folder.as_deref().filter(|_| create) {
            super::folders::ensure(executor, &folder.into()).await?;
            super::folders::filesystem(&services.vault)
                .create_folder(folder)
                .map_err(failure)?;
        }
        transaction(
            executor,
            vec![
                event_session_insert_statement(
                    &id,
                    &event_json,
                    &event_id,
                    tracking,
                    provider,
                    viewer.as_deref(),
                    calendar_id,
                    calendar_tracking_id,
                    folder.as_deref(),
                    None,
                    None,
                ),
                statement("INSERT INTO session_documents(id,workspace_id,session_id,kind,body_format,body,created_by,updated_by) SELECT id,workspace_id,id,'note','prosemirror_json','{\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\"}]}',owner_user_id,owner_user_id FROM sessions WHERE id=?".into(), vec![json!(id)], None),
            ],
        )
        .await?;
        let created = id;
        let id = resolve_event_session(
            executor,
            &event_id,
            tracking,
            provider,
            calendar_id,
            calendar_tracking_id,
        )
        .await?
        .ok_or(ServiceError::Conflict)?
        .0
        .to_string();
        if id == created {
            crate::telemetry::track("note_created", &[("has_event_id", json!(true))]);
        }
        let statements = event_session_follow_up_statements(
            &id,
            participants,
        );
        transaction(executor, statements).await?;
        Ok(id.into())
    })
}

async fn file_event_note(
    runtime: &RuntimeHandle,
    session: Option<SessionId>,
    event: Arc<str>,
    viewer: Option<Arc<str>>,
    folder: Arc<str>,
    create: bool,
) -> Result<SessionId> {
    let filed = session.is_some();
    let folder = if create && !filed {
        let path = anlg_fs_sync_core::normalize_folder_path(&folder).map_err(failure)?;
        let trimmed = anlg_fs_sync_core::normalize_folder_path(folder.trim()).map_err(failure)?;
        if trimmed.is_empty() {
            return Err(failure("A folder name is required"));
        }
        path.into()
    } else {
        folder
    };
    let id = match session {
        Some(id) => id,
        None => {
            open_event_in(runtime, event, viewer, Some(folder.clone()), create)?
                .receive()
                .await?
        }
    };
    super::folder_picker::move_notes(runtime, vec![id.clone()].into(), folder, create && filed)
        .await?;
    Ok(id)
}

#[derive(Clone, Debug, PartialEq)]
enum Popover {
    Item(NaiveDate, Arc<str>),
    More(NaiveDate),
}

impl Popover {
    fn day(&self) -> NaiveDate {
        match self {
            Self::Item(day, _) | Self::More(day) => *day,
        }
    }
}

pub struct CalendarView {
    runtime: RuntimeHandle,
    clock: Clock,
    today: NaiveDate,
    week_start: u8,
    columns: usize,
    month: NaiveDate,
    compact_start: NaiveDate,
    compact_scroll: ScrollHandle,
    compact_recentre: bool,
    width: f32,
    body_height: Option<f32>,
    page: Option<Arc<CalendarPage>>,
    days: Arc<HashMap<NaiveDate, Vec<CalendarItem>>>,
    cancel: CancellationToken,
    generation: Generation,
    stale: bool,
    loading: bool,
    watch_cancel: CancellationToken,
    watch_range: Option<(NaiveDate, NaiveDate)>,
    popover: Option<Popover>,
    dismissed: Option<Popover>,
    opening: bool,
    panel: Panel,
    picker_closed: bool,
    folder_at_open: Arc<str>,
    menu: Option<(Point<Pixels>, ChipMenu)>,
    focus: FocusHandle,
    refresh_focus: FocusHandle,
    sync: Entity<CalendarSync>,
    snap: Option<Task<()>>,
    folder_picker: Entity<FolderPicker>,
    template_picker: Entity<SeriesTemplatePicker>,
    picking: Option<CalendarItem>,
    filing: bool,
    saving_template: bool,
    refreshing: Generation,
    showing_refresh: bool,
    message: String,
    pub(super) viewer: Option<Arc<str>>,
    _search: Subscription,
    _template_picker: Subscription,
    _sync: Subscription,
    _locale: Subscription,
}

impl EventEmitter<CalendarOpen> for CalendarView {}
impl EventEmitter<super::library::OpenNote> for CalendarView {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Panel {
    Main,
    Folders { rule: bool },
    Manage,
    Templates,
}

pub struct CalendarFolders;
impl EventEmitter<CalendarFolders> for CalendarView {}

pub struct CalendarTemplates;
impl EventEmitter<CalendarTemplates> for CalendarView {}

fn folder_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

impl CalendarView {
    pub fn new(runtime: RuntimeHandle, sync: Entity<CalendarSync>, cx: &mut Context<Self>) -> Self {
        let clock = Clock::default();
        let today = clock.today();
        let folder_picker = cx.new(|cx| {
            FolderPicker::new(runtime.clone(), floating::inner_radius(PICKER_PADDING), cx)
        });
        let search = cx.subscribe(&folder_picker, |this, _, event, cx| this.picked(event, cx));
        let template_picker = cx.new(|cx| {
            SeriesTemplatePicker::new(runtime.clone(), floating::inner_radius(PICKER_PADDING), cx)
        });
        let template_picker_sub = cx.subscribe(&template_picker, |this, _, event, cx| {
            this.picked_template(event, cx)
        });
        let sync_subscription = cx.observe(&sync, |_, _, cx| cx.notify());
        let locale_subscription =
            cx.observe_global::<crate::i18n::LocaleState>(|_, cx| cx.notify());
        Self {
            runtime,
            clock,
            today,
            week_start: 0,
            columns: 7,
            month: today.with_day(1).unwrap_or(today),
            compact_start: today,
            compact_scroll: ScrollHandle::new(),
            compact_recentre: true,
            width: 0.,
            body_height: None,
            page: None,
            days: Arc::default(),
            cancel: CancellationToken::new(),
            generation: Generation::default(),
            stale: false,
            loading: false,
            watch_cancel: CancellationToken::new(),
            watch_range: None,
            popover: None,
            dismissed: None,
            opening: false,
            panel: Panel::Main,
            picker_closed: false,
            folder_at_open: "".into(),
            menu: None,
            focus: cx.focus_handle(),
            refresh_focus: cx.focus_handle().tab_stop(true),
            sync,
            snap: None,
            folder_picker,
            template_picker,
            picking: None,
            filing: false,
            saving_template: false,
            refreshing: Generation::default(),
            showing_refresh: false,
            message: String::new(),
            viewer: None,
            _search: search,
            _template_picker: template_picker_sub,
            _sync: sync_subscription,
            _locale: locale_subscription,
        }
    }

    pub fn set_week_start(&mut self, week_start: u8, cx: &mut Context<Self>) {
        if self.week_start != week_start.min(6) {
            self.week_start = week_start.min(6);
            if self.watch_range.is_some() {
                self.load(cx);
            }
        }
    }

    pub fn set_clock(&mut self, clock: Clock, cx: &mut Context<Self>) {
        if self.clock != clock {
            self.clock = clock;
            if let Some(page) = &self.page {
                self.days = Arc::new(by_day(&page.items, &self.clock));
            }
            cx.notify();
        }
    }

    pub fn suspend(&mut self) {
        self.cancel.cancel();
        self.generation.advance();
        self.stale = false;
        self.watch_cancel.cancel();
        self.watch_range = None;
        self.popover = None;
    }

    pub fn activate(&mut self, cx: &mut Context<Self>) {
        self.load(cx);
    }

    fn visible_days(&self) -> Vec<NaiveDate> {
        if self.columns == 7 {
            month_days(self.month, self.week_start)
        } else {
            compact_days(self.compact_start)
        }
    }

    fn watch_range(&mut self, from: NaiveDate, to: NaiveDate, cx: &mut Context<Self>) {
        if self.watch_range == Some((from, to)) {
            return;
        }
        self.watch_range = Some((from, to));
        self.watch_cancel.cancel();
        self.watch_cancel = CancellationToken::new();
        let cancel = self.watch_cancel.clone();
        let runtime = self.runtime.clone();
        let generation = self.generation;
        let reply = runtime.watch_changes(ITEM_CHANGES.into(), vec![]);
        let queue_full = matches!(reply, Err(ServiceError::Busy));
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let mut watch = match result {
                Ok(watch) => watch,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| {
                        if !cancel.is_cancelled() {
                            this.message = format!(
                                "Calendar watch failed: {error}. Use refresh for stored changes."
                            );
                            this.watch_range = None;
                            cx.notify();
                        }
                    });
                    if queue_full && runtime.queue_space().await.is_ok() {
                        let _ = this.update(cx, |this, cx| {
                            if generation == this.generation {
                                this.refresh(cx);
                            }
                        });
                    }
                    return;
                }
            };
            let mut shown = None;
            loop {
                if cancel.is_cancelled() {
                    break;
                }
                watch.snapshots.borrow_and_update();
                let Some(result) = cancel
                    .run_until_cancelled(async {
                        if let Some(error) = watch
                            .terminal_error()
                            .or_else(|| watch.errors.try_recv().ok())
                        {
                            return Err(error);
                        }
                        runtime
                            .read_display_rows(
                                cancel.clone(),
                                ITEM_QUERY.into(),
                                query_bounds(from, to).to_vec(),
                                "title",
                            )?
                            .receive()
                            .await
                    })
                    .await
                else {
                    break;
                };
                if cancel.is_cancelled() {
                    break;
                }
                let queue_full = matches!(result, Err(ServiceError::Busy));
                if this
                    .update(cx, |this, cx| match result {
                        Ok(rows) => {
                            if shown.as_ref() != Some(&rows) {
                                shown = Some(rows);
                                this.refresh(cx);
                            }
                        }
                        Err(error) => {
                            shown = None;
                            this.message =
                                format!("Calendar watch failed: {error}. Previous dates retained.");
                            cx.notify();
                        }
                    })
                    .is_err()
                    || watch.terminal_error().is_some()
                {
                    break;
                }
                if queue_full
                    && matches!(
                        cancel.run_until_cancelled(runtime.queue_space()).await,
                        Some(Ok(()))
                    )
                {
                    continue;
                }
                match select(
                    watch.snapshots.changed().boxed(),
                    cancel.cancelled().boxed(),
                )
                .await
                {
                    Either::Left((Ok(()), _)) => {}
                    _ => break,
                }
            }
            let _ = watch.unsubscribe().await;
        })
        .detach();
    }

    pub fn load(&mut self, cx: &mut Context<Self>) {
        self.refresh(cx);
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let days = self.visible_days();
        let (Some(&from), Some(&to)) = (days.first(), days.last()) else {
            return;
        };
        self.sync
            .update(cx, |sync, cx| sync.sync_range(from, to, cx));
        self.cancel.cancel();
        self.cancel = CancellationToken::new();
        self.generation.advance();
        self.stale = true;
        if std::mem::replace(&mut self.loading, true) {
            return;
        }
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            while let Ok(Some((generation, reply))) = this.update(cx, |this, _| this.next_load()) {
                let queue_full = matches!(reply, Err(ServiceError::Busy));
                let result = async { reply?.receive().await }.await;
                let _ = this.update(cx, |this, cx| {
                    if generation != this.generation {
                        return;
                    }
                    match result {
                        Ok(page) => {
                            this.watch_range(page.from, page.to, cx);
                            this.message = if page.overflow {
                                "Only the first 1,000 items in this range are shown.".into()
                            } else {
                                String::new()
                            };
                            if this.page.as_deref() != Some(&page) {
                                this.days = Arc::new(by_day(&page.items, &this.clock));
                                this.page = Some(Arc::new(page));
                            }
                        }
                        Err(error) => {
                            this.message =
                                format!("Calendar load failed: {error}. Previous dates retained.")
                        }
                    }
                    cx.notify();
                });
                if queue_full && runtime.queue_space().await.is_ok() {
                    let _ = this.update(cx, |this, _| {
                        this.stale |= generation == this.generation;
                    });
                }
            }
        })
        .detach();
    }

    fn next_load(&mut self) -> Option<(Generation, Result<Reply<CalendarPage>>)> {
        self.loading = std::mem::take(&mut self.stale);
        if !self.loading {
            return None;
        }
        let days = self.visible_days();
        let reply = load_calendar(
            &self.runtime,
            *days.first()?,
            *days.last()?,
            self.cancel.clone(),
        );
        Some((self.generation, reply))
    }

    fn compact_day_width(&self) -> f32 {
        self.width / self.columns.max(1) as f32
    }

    fn compact_left(&self, index: usize) -> f32 {
        (index as f32 * self.compact_day_width()).round()
    }

    fn compact_visible_start(&self) -> NaiveDate {
        let width = self.compact_day_width();
        if self.compact_recentre || width <= 0. {
            return self.compact_start;
        }
        let total = (COMPACT_PAST_DAYS + COMPACT_FUTURE_DAYS) as usize;
        let index = (-f32::from(self.compact_scroll.offset().x) / width)
            .round()
            .max(0.) as usize;
        compact_days(self.compact_start)[index.min(total.saturating_sub(self.columns))]
    }

    fn scroll_compact_to(&self, start: NaiveDate) {
        let first = self.compact_start - Days::new(COMPACT_PAST_DAYS);
        let index = (start - first).num_days().max(0) as usize;
        self.compact_scroll
            .set_offset(point(px(-self.compact_left(index)), px(0.)));
    }

    fn step(&mut self, direction: i32, cx: &mut Context<Self>) {
        self.popover = None;
        if self.columns == 7 {
            self.month = if direction < 0 {
                self.month - Months::new(1)
            } else {
                self.month + Months::new(1)
            };
        } else {
            let shift = Days::new(self.columns as u64);
            let start = self.compact_visible_start();
            self.compact_start = if direction < 0 {
                start - shift
            } else {
                start + shift
            };
            self.compact_recentre = true;
        }
        self.load(cx);
    }

    fn go_to_today(&mut self, cx: &mut Context<Self>) {
        let today = self.clock.today();
        self.today = today;
        self.popover = None;
        self.month = today.with_day(1).unwrap_or(today);
        self.compact_start = today;
        self.compact_recentre = true;
        self.load(cx);
    }

    fn manual_refresh(&mut self, cx: &mut Context<Self>) {
        let generation = self.refreshing.advance();
        self.showing_refresh = true;
        self.sync.update(cx, |sync, cx| {
            sync.cancel_debounced(cx);
            sync.schedule(cx);
        });
        self.load(cx);
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1500))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.refreshing == generation {
                    this.showing_refresh = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn toggle_popover(&mut self, popover: Popover, window: &mut Window, cx: &mut Context<Self>) {
        if self.dismissed.as_ref() == Some(&popover) {
            return;
        }
        self.popover = Some(popover);
        self.panel = Panel::Main;
        self.picker_closed = false;
        self.menu = None;
        self.focus.focus(window, cx);
        cx.notify();
    }

    pub(super) fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.focus.contains_focused(window, cx)
    }

    pub(super) fn header_focused(&self, window: &Window, cx: &App) -> bool {
        self.popover.is_none()
            && !self.focus.is_focused(window)
            && self.focus.contains_focused(window, cx)
    }

    pub(super) fn tab(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modifiers = event.keystroke.modifiers;
        if event.keystroke.key != "tab"
            || modifiers.control
            || modifiers.alt
            || modifiers.platform
            || modifiers.function
            || self.popover.is_some()
            || self.menu.is_some()
        {
            return;
        }
        if modifiers.shift {
            window.focus_prev(cx);
        } else {
            window.focus_next(cx);
        }
        cx.stop_propagation();
    }

    fn dismiss_popover(&mut self, cx: &mut Context<Self>) {
        self.dismissed = self.popover.take();
        self.panel = Panel::Main;
        self.picker_closed = false;
        cx.notify();
    }

    fn rules(&self) -> Arc<SeriesRules> {
        self.page
            .as_ref()
            .map(|page| page.rules.clone())
            .unwrap_or_default()
    }

    fn templates(&self) -> Arc<TemplateLibrary> {
        self.page
            .as_ref()
            .map(|page| page.templates.clone())
            .unwrap_or_default()
    }

    fn close_picker(&mut self) {
        self.picker_closed = true;
        self.panel = Panel::Main;
    }

    fn open_templates(&mut self, item: &CalendarItem, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving_template || item.series.is_empty() {
            return;
        }
        self.panel = Panel::Templates;
        self.picking = Some(item.clone());
        let current = self.rules().template(&item.series).cloned();
        let cached = self.page.as_ref().map(|page| page.templates.clone());
        self.template_picker
            .update(cx, |picker, cx| picker.open(current, cached, window, cx));
        cx.notify();
    }

    fn picked_template(&mut self, event: &SeriesTemplatePickerEvent, cx: &mut Context<Self>) {
        let Some(item) = self.picking.clone() else {
            return;
        };
        match event {
            SeriesTemplatePickerEvent::Choose(chosen) => {
                self.panel = Panel::Main;
                let change = match chosen {
                    Some(template_id) => TemplateRuleChange::Set(template_id.clone()),
                    None => TemplateRuleChange::Clear,
                };
                self.change_template_rule(&item, change, cx);
            }
            SeriesTemplatePickerEvent::SeeAll => {
                self.panel = Panel::Main;
                self.popover = None;
                cx.emit(CalendarTemplates);
            }
            SeriesTemplatePickerEvent::Dismiss => {
                self.panel = Panel::Main;
            }
        }
        cx.notify();
    }

    fn change_template_rule(
        &mut self,
        item: &CalendarItem,
        change: TemplateRuleChange,
        cx: &mut Context<Self>,
    ) {
        if item.series.is_empty() {
            return;
        }
        self.saving_template = true;
        let runtime = self.runtime.clone();
        let series = item.series.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = async {
                calendar_rules::update_template(&runtime, series, change)?
                    .receive()
                    .await
            }
            .await;
            let _ = this.update(cx, |this, cx| {
                this.saving_template = false;
                match result {
                    Ok(()) => this.load(cx),
                    Err(error) => {
                        let (error, _) = crate::i18n::action_error(&error, cx);
                        this.message = crate::i18n::tf(
                            "Could not update default template: {error}",
                            &[("error", &error)],
                            cx,
                        )
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_folders(
        &mut self,
        item: &CalendarItem,
        rule: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.filing {
            return;
        }
        self.folder_at_open = item.folder.clone();
        self.picker_closed = false;
        self.panel = Panel::Folders { rule };
        let current = if rule {
            self.rules()
                .folder(&item.series)
                .cloned()
                .unwrap_or_default()
        } else {
            item.folder.clone()
        };
        self.picking = Some(item.clone());
        self.folder_picker
            .update(cx, |picker, cx| picker.open(current, window, cx));
        cx.notify();
    }

    fn picked(&mut self, event: &FolderPickerEvent, cx: &mut Context<Self>) {
        let Some(item) = self.picking.clone() else {
            return;
        };
        let rule = matches!(self.panel, Panel::Folders { rule: true });
        match event {
            FolderPickerEvent::Choose { path, create } if rule => {
                self.choose_rule_folder(&item, path.clone(), *create, cx)
            }
            FolderPickerEvent::Choose { path, create } => {
                self.file_item(&item, path.clone(), *create, cx)
            }
            FolderPickerEvent::SeeAll => {
                self.close_picker();
                self.popover = None;
                cx.emit(CalendarFolders);
            }
            FolderPickerEvent::Dismiss => self.close_picker(),
        }
        cx.notify();
    }

    fn file_item(
        &mut self,
        item: &CalendarItem,
        folder: Arc<str>,
        create: bool,
        cx: &mut Context<Self>,
    ) {
        self.close_picker();
        if self.filing || (folder.is_empty() && item.session.is_none()) {
            cx.notify();
            return;
        }
        self.filing = true;
        cx.notify();
        let runtime = self.runtime.clone();
        let session = item.session.clone();
        let event = item.id.clone();
        let viewer = self.viewer.clone();
        cx.spawn(async move |this, cx| {
            let result = file_event_note(&runtime, session, event, viewer, folder, create).await;
            let _ = this.update(cx, |this, cx| {
                this.filing = false;
                if let Err(error) = result {
                    let (error, _) = crate::i18n::action_error(&error, cx);
                    this.message = crate::i18n::tf(
                        "Could not file the event note: {error}",
                        &[("error", &error)],
                        cx,
                    );
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn choose_rule_folder(
        &mut self,
        item: &CalendarItem,
        path: Arc<str>,
        create: bool,
        cx: &mut Context<Self>,
    ) {
        self.close_picker();
        let change = if path.is_empty() {
            RuleChange::Clear
        } else {
            RuleChange::Set(path.clone())
        };
        let new_folder = (create && matches!(change, RuleChange::Set(_)))
            .then(|| super::folders::create(&self.runtime, path.clone()));
        self.change_rule(item, change, new_folder, cx);
    }

    fn change_rule(
        &mut self,
        item: &CalendarItem,
        change: RuleChange,
        before: Option<Result<Reply<Arc<str>>>>,
        cx: &mut Context<Self>,
    ) {
        if item.series.is_empty() {
            return;
        }
        let runtime = self.runtime.clone();
        let series = item.series.clone();
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = async {
                if let Some(reply) = before {
                    reply?.receive().await?;
                }
                calendar_rules::update(&runtime, series, change)?
                    .receive()
                    .await
            }
            .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => this.load(cx),
                    Err(error) => this.message = format!("Could not update auto-add: {error}"),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn snap_compact(&mut self, cx: &mut Context<Self>) {
        self.snap = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(150))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.columns != 7 && !this.compact_recentre {
                    let start = this.compact_visible_start();
                    this.scroll_compact_to(start);
                    cx.notify();
                }
            });
        }));
    }

    fn open_item(&mut self, item: &CalendarItem, cx: &mut Context<Self>) {
        if let Some(session) = item.session.clone() {
            self.popover = None;
            cx.emit(CalendarOpen(session));
            return;
        }
        if self.opening {
            return;
        }
        let reply = open_event(&self.runtime, item.id.clone(), self.viewer.clone());
        self.opening = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| {
                this.opening = false;
                match result {
                    Ok(id) => {
                        this.popover = None;
                        cx.emit(CalendarOpen(id));
                        this.load(cx);
                    }
                    Err(error) => {
                        let (error, _) = crate::i18n::action_error(&error, cx);
                        this.message = crate::i18n::tf(
                            "Could not open event: {error}",
                            &[("error", &error)],
                            cx,
                        )
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Drop for CalendarView {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.watch_cancel.cancel();
    }
}

fn icon(path: &'static str, size: f32, color: Hsla) -> gpui::Svg {
    svg()
        .path(path)
        .size(px(size))
        .flex_shrink_0()
        .text_color(color)
}

fn primary_button(id: &'static str, label: &'static str, busy: bool, colors: Theme) -> Button {
    Button::new(id, ButtonVariant::Primary, &colors)
        .w_full()
        .when(busy, |button| {
            button.child(spinner(id, colors.primary_foreground))
        })
        .label(label)
        .a11y_disabled(busy)
        .disabled(busy)
}

fn secondary_button(
    id: &'static str,
    label: &'static str,
    disabled: bool,
    colors: Theme,
) -> Button {
    Button::new(id, ButtonVariant::Secondary, &colors)
        .w_full()
        .label(label)
        .a11y_disabled(disabled)
        .disabled(disabled)
}

fn spinner(id: &'static str, color: Hsla) -> impl IntoElement {
    icon("chat/LoaderCircleIcon.svg", 14., color).with_animation(
        SharedString::from(format!("{id}-spinner")),
        Animation::new(Duration::from_secs(1)).repeat(),
        |icon, delta| icon.with_transformation(Transformation::rotate(percentage(delta))),
    )
}

fn separator(colors: Theme) -> gpui::Div {
    div().h(px(1.)).flex_shrink_0().bg(colors.accent)
}

fn meeting_domain(link: &str) -> Option<String> {
    let url = url::Url::parse(link).ok()?;
    url.host_str()
        .map(|host| host.strip_prefix("www.").unwrap_or(host).to_owned())
}

impl CalendarView {
    fn chip(
        &self,
        day: NaiveDate,
        item: &CalendarItem,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let color = parse_color(&item.color).unwrap_or_else(|| rgb(0x888888).into());
        let popover = Popover::Item(day, item.id.clone());
        let selected = self.popover.as_ref() == Some(&popover);
        let start = parse_instant(&item.start).map(|at| self.clock.time(self.clock.local(at)));
        let title = item.title(cx);
        let chip = div()
            .id(SharedString::from(format!(
                "calendar-item:{day}:{}",
                item.id
            )))
            .a11y_button(match &start {
                Some(start) => format!("{title}, {start}"),
                None => title.to_string(),
            })
            .aria_expanded(selected)
            .relative()
            .w_full()
            .flex_shrink_0()
            .text_xs()
            .line_height(px(CHIP_HEIGHT))
            .cursor_pointer()
            .hover(|style| style.opacity(0.8))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.toggle_popover(popover.clone(), window, cx)
            }))
            .when_some(
                item.session.clone().filter(|_| item.note),
                |chip, session| {
                    chip.on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                            this.open_chip_menu(
                                event.position,
                                ChipMenu::Note(session.clone()),
                                window,
                                cx,
                            )
                        }),
                    )
                },
            )
            .when(!item.note && !item.tracking.is_empty(), |chip| {
                let menu = ChipMenu::Event(item.tracking.clone(), item.series.clone());
                chip.on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                        this.open_chip_menu(event.position, menu.clone(), window, cx)
                    }),
                )
            });
        let chip = if item.all_day && !item.note {
            chip.px_2()
                .py(px(2.))
                .rounded(radius::FULL)
                .truncate()
                .bg(color)
                .text_color(Theme::light().primary_foreground)
                .child(title)
        } else {
            let marker = div()
                .w(px(if item.note { 4. } else { 2.5 }))
                .rounded(radius::FULL)
                .flex_shrink_0()
                .self_stretch();
            chip.flex()
                .items_center()
                .gap_1()
                .pl(px(2.))
                .child(if item.note {
                    marker.border_1().border_color(colors.border)
                } else {
                    marker.bg(color)
                })
                .child(div().min_w_0().truncate().child(title))
                .when_some(start, |chip, start| {
                    chip.child(
                        div()
                            .ml_auto()
                            .flex_shrink_0()
                            .font_family(monospace_font(cx))
                            .text_color(colors.muted_foreground)
                            .child(start),
                    )
                })
        };
        chip.when(selected, |chip| {
            chip.child(self.anchor(item.chip_height(), self.item_popover(item, colors, cx)))
        })
    }

    fn anchor(&self, below: f32, content: impl IntoElement) -> gpui::Div {
        div()
            .absolute()
            .left_0()
            .top(px(below + 4.))
            .child(deferred(
                anchored()
                    .snap_to_window_with_margin(px(16.))
                    .child(content),
            ))
    }

    fn item_popover(
        &self,
        item: &CalendarItem,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let open = {
            let item = item.clone();
            cx.listener(move |this, _, _, cx| this.open_item(&item, cx))
        };
        let rules = self.rules();
        let rule = rules.folder(&item.series).cloned();
        let panel = match self.panel {
            Panel::Manage if rule.is_none() => Panel::Main,
            Panel::Templates if item.series.is_empty() => Panel::Main,
            panel => panel,
        };
        let auto_add = panel == Panel::Main
            && !item.series.is_empty()
            && rule.is_none()
            && self.picker_closed
            && !item.folder.is_empty()
            && item.folder != self.folder_at_open
            && !rules.declined.contains(&item.series);
        let content = if let (Panel::Folders { .. }, false) = (panel, item.note) {
            self.folder_list(colors, cx)
        } else if let (Panel::Templates, false) = (panel, item.note) {
            self.template_list(colors, cx)
        } else if let (Some(rule), Panel::Manage, false) = (rule.as_ref(), panel, item.note) {
            self.manage_view(item, rule, colors, cx)
        } else if auto_add && !item.note {
            self.auto_add_view(item, colors, cx)
        } else if item.note {
            let created =
                parse_instant(&item.start).map(|at| self.clock.date_time(self.clock.local(at)));
            div()
                .flex()
                .flex_col()
                .gap_3()
                .p_4()
                .child(
                    div()
                        .text_base()
                        .line_height(px(24.))
                        .font_weight(crate::ui::theme::MEDIUM)
                        .text_color(colors.foreground)
                        .child(item.title(cx)),
                )
                .child(separator(colors))
                .when_some(created, |view, created| {
                    view.child(
                        div()
                            .text_sm()
                            .line_height(px(20.))
                            .text_color(colors.muted_foreground)
                            .child(created),
                    )
                })
                .child(
                    primary_button("calendar-open-note", "Open note", false, colors).on_click(open),
                )
        } else {
            let when = parse_instant(&item.start).map(|start| {
                let start = self.clock.local(start);
                let mut text = self.clock.date_time(start);
                if let Some(end) = parse_instant(&item.end).map(|end| self.clock.local(end)) {
                    text.push_str(" to ");
                    text.push_str(&if end.date() == start.date() {
                        self.clock.time(end)
                    } else {
                        self.clock.date_time(end)
                    });
                }
                text
            });
            let location = (!item.location.trim().is_empty()
                && url::Url::parse(&item.location).is_err())
            .then(|| item.location.clone());
            let link = (!item.meeting_link.trim().is_empty()).then(|| item.meeting_link.clone());
            let muted_row = |icon_path: &'static str| {
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .text_sm()
                    .line_height(px(20.))
                    .text_color(colors.muted_foreground)
                    .child(icon(icon_path, 16., colors.muted_foreground))
            };
            div()
                .flex()
                .flex_col()
                .gap_3()
                .p_4()
                .child(
                    div()
                        .min_w_0()
                        .text_base()
                        .line_height(px(24.))
                        .font(crate::ui::theme::heading_font())
                        .text_color(colors.foreground)
                        .child(item.title(cx)),
                )
                .child(separator(colors))
                .when_some(location, |view, location| {
                    view.child(
                        muted_row("workspace/MapPinIcon.svg")
                            .child(div().min_w_0().child(SharedString::from(location))),
                    )
                })
                .when_some(link, |view, link| {
                    let target = link.to_string();
                    view.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(muted_row("workspace/Video01Icon.svg").child(
                                div().min_w_0().truncate().child(
                                    meeting_domain(&link).unwrap_or_else(|| "Meeting link".into()),
                                ),
                            ))
                            .child(
                                Button::new("calendar-join", ButtonVariant::Primary, &colors)
                                    .label("Join")
                                    .on_click(move |_, _, cx: &mut App| cx.open_url(&target)),
                            ),
                    )
                })
                .when_some(when, |view, when| {
                    view.child(
                        div()
                            .text_sm()
                            .line_height(px(20.))
                            .text_color(colors.muted_foreground)
                            .child(when),
                    )
                })
                .when(!item.description.trim().is_empty(), |view| {
                    view.child(separator(colors)).child(
                        div()
                            .text_sm()
                            .line_height(px(20.))
                            .text_color(colors.muted_foreground)
                            .child(SharedString::from(item.description.clone())),
                    )
                })
                .child(self.folder_button(item, rule.is_some(), colors, cx))
                .when(!item.series.is_empty(), |view| {
                    view.child(self.template_button(item, colors, cx))
                })
                .child(
                    primary_button("calendar-open-note", "Open note", self.opening, colors)
                        .on_click(open),
                )
        };
        div()
            .id("calendar-popover")
            .a11y_dialog(item.title(cx))
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.dismiss_popover(cx)))
            .child(
                floating::ring(colors)
                    .w(px(if item.note { 280. } else { 320. }))
                    .child(floating::panel(colors).overflow_hidden().child(content)),
            )
    }

    fn folder_button(
        &self,
        item: &CalendarItem,
        has_rule: bool,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let folder = icon(
            "workspace/Folder01Icon.svg",
            14.,
            colors.secondary_foreground,
        );
        let add_to_folder = crate::i18n::t_resolved("Add to folder", cx);
        let (folder_a11y_text, folder_a11y_locale) = if item.folder.is_empty() {
            (add_to_folder.text.to_owned(), add_to_folder.locale)
        } else {
            crate::i18n::tf_resolved(
                "Folder: {currentPath}",
                &[("currentPath", folder_name(&item.folder))],
                cx,
            )
        };
        let target = item.clone();
        div()
            .id("calendar-add-folder")
            .a11y_button(folder_a11y_text)
            .a11y_language(folder_a11y_locale)
            .w_full()
            .min_h(px(32.))
            .px_3()
            .rounded(radius::FULL)
            .flex()
            .items_center()
            .gap_2()
            .bg(colors.secondary)
            .text_color(colors.secondary_foreground)
            .text_xs()
            .font_weight(crate::ui::theme::MEDIUM)
            .cursor_pointer()
            .hover(move |style| style.bg(colors.secondary.opacity(0.8)))
            .child(if self.filing {
                spinner("calendar-filing", colors.secondary_foreground).into_any_element()
            } else {
                folder.into_any_element()
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(if item.folder.is_empty() {
                        SharedString::new_static(add_to_folder.text)
                    } else {
                        SharedString::from(folder_name(&item.folder).to_owned())
                    }),
            )
            .child(icon(
                "ArrowDown01Icon.svg",
                14.,
                colors.secondary_foreground,
            ))
            .on_click(cx.listener(move |this, _, window, cx| {
                if this.filing {
                    return;
                }
                if has_rule {
                    this.panel = Panel::Manage;
                    cx.notify();
                } else {
                    this.open_folders(&target, false, window, cx);
                }
            }))
    }

    fn template_button(
        &self,
        item: &CalendarItem,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let rules = self.rules();
        let templates = self.templates();
        let active = resolve_series_template(&rules, &templates, &item.series);
        let default_label = crate::i18n::t_resolved("Default template", cx);
        let default_auto = crate::i18n::t_resolved("Default (Auto)", cx);
        let (a11y_text, a11y_locale) = match active {
            Some(template) => crate::i18n::tf_resolved(
                "Default template: {title}",
                &[("title", template.localized_display_title(cx))],
                cx,
            ),
            None => crate::i18n::tf_resolved(
                "Default template: {title}",
                &[("title", default_auto.text)],
                cx,
            ),
        };
        let target = item.clone();
        div()
            .id("calendar-series-template")
            .a11y_button(a11y_text)
            .a11y_language(a11y_locale)
            .w_full()
            .min_h(px(32.))
            .px_3()
            .rounded(radius::FULL)
            .flex()
            .items_center()
            .gap_2()
            .bg(colors.secondary)
            .text_color(colors.secondary_foreground)
            .text_xs()
            .font_weight(crate::ui::theme::MEDIUM)
            .cursor_pointer()
            .hover(move |style| style.bg(colors.secondary.opacity(0.8)))
            .child(if self.saving_template {
                spinner("calendar-saving-template", colors.secondary_foreground).into_any_element()
            } else if let Some(template) = active {
                template.icon.render(14.)
            } else {
                icon("editor/SparklesIcon.svg", 14., colors.secondary_foreground).into_any_element()
            })
            .child(div().flex_1().min_w_0().truncate().child(match active {
                Some(template) => {
                    SharedString::from(template.localized_display_title(cx).to_owned())
                }
                None => SharedString::new_static(default_label.text),
            }))
            .child(icon(
                "workspace/RepeatIcon.svg",
                12.,
                colors.muted_foreground,
            ))
            .child(icon(
                "ArrowDown01Icon.svg",
                14.,
                colors.secondary_foreground,
            ))
            .on_click(cx.listener(move |this, _, window, cx| {
                if this.saving_template {
                    return;
                }
                this.open_templates(&target, window, cx);
            }))
    }

    fn back_link(
        &self,
        id: &'static str,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let back = crate::i18n::t_resolved("Back", cx);
        div()
            .id(id)
            .a11y_button(back.text)
            .a11y_language(back.locale)
            .flex()
            .items_center()
            .gap_1()
            .text_xs()
            .line_height(px(16.))
            .text_color(colors.muted_foreground)
            .cursor_pointer()
            .hover(move |style| style.text_color(colors.foreground))
            .child(icon(
                "workspace/ArrowLeft01Icon.svg",
                14.,
                colors.muted_foreground,
            ))
            .child(back.text)
            .on_click(cx.listener(|this, _, _, cx| {
                this.panel = Panel::Main;
                cx.notify();
            }))
    }

    fn manage_view(
        &self,
        item: &CalendarItem,
        rule: &Arc<str>,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let row = |label: gpui::AnyElement, value: SharedString| {
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .text_sm()
                .line_height(px(20.))
                .child(label)
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_weight(crate::ui::theme::MEDIUM)
                        .text_color(colors.foreground)
                        .child(value),
                )
        };
        let (occurrence, for_rule, stop) = (item.clone(), item.clone(), item.clone());
        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .child(self.back_link("calendar-manage-back", colors, cx))
            .child(row(
                div()
                    .text_color(colors.muted_foreground)
                    .child(crate::i18n::t("This note", cx))
                    .into_any_element(),
                if item.folder.is_empty() {
                    crate::i18n::t_shared("Unfiled", cx)
                } else {
                    folder_name(&item.folder).to_owned().into()
                },
            ))
            .child(row(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_color(colors.muted_foreground)
                    .child(icon(
                        "workspace/RepeatIcon.svg",
                        14.,
                        colors.muted_foreground,
                    ))
                    .child(crate::i18n::t("Future meetings", cx))
                    .into_any_element(),
                folder_name(rule).to_owned().into(),
            ))
            .child(
                secondary_button(
                    "calendar-move-note",
                    crate::i18n::t("Move this note", cx),
                    self.filing,
                    colors,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_folders(&occurrence, false, window, cx)
                })),
            )
            .child(
                secondary_button(
                    "calendar-change-rule",
                    crate::i18n::t("Change auto-add folder", cx),
                    self.filing,
                    colors,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_folders(&for_rule, true, window, cx)
                })),
            )
            .child(
                secondary_button(
                    "calendar-stop-rule",
                    crate::i18n::t("Stop auto-add", cx),
                    false,
                    colors,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.panel = Panel::Main;
                    this.change_rule(&stop, RuleChange::Clear, None, cx);
                })),
            )
    }

    fn auto_add_view(
        &self,
        item: &CalendarItem,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let (accept, decline) = (item.clone(), item.clone());
        div()
            .flex()
            .flex_col()
            .gap_3()
            .p_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_sm()
                    .line_height(px(20.))
                    .font_weight(crate::ui::theme::MEDIUM)
                    .text_color(colors.foreground)
                    .child(icon("workspace/RepeatIcon.svg", 16., colors.foreground))
                    .child(crate::i18n::t("Auto-add future meetings?", cx)),
            )
            .child(
                div()
                    .text_sm()
                    .line_height(px(20.))
                    .text_color(colors.muted_foreground)
                    .child(crate::i18n::t(
                        "Automatically put all future instances of this recurring meeting into a folder.",
                        cx,
                    )),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        primary_button(
                            "calendar-auto-add",
                            crate::i18n::t("Auto-add", cx),
                            false,
                            colors,
                        )
                        .flex_1()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.picker_closed = false;
                            let folder = accept.folder.clone();
                            this.change_rule(&accept, RuleChange::Set(folder), None, cx);
                        })),
                    )
                    .child(
                        secondary_button(
                            "calendar-auto-add-no",
                            crate::i18n::t("No", cx),
                            false,
                            colors,
                        )
                        .flex_1()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.picker_closed = false;
                            this.change_rule(&decline, RuleChange::Decline, None, cx);
                        })),
                    ),
            )
    }

    fn folder_list(&self, colors: Theme, cx: &mut Context<Self>) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .p(PICKER_PADDING)
            .child(
                self.back_link("calendar-folder-back", colors, cx)
                    .px_2()
                    .py_1(),
            )
            .child(self.folder_picker.clone())
    }

    fn template_list(&self, colors: Theme, cx: &mut Context<Self>) -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .p(PICKER_PADDING)
            .child(
                self.back_link("calendar-template-back", colors, cx)
                    .px_2()
                    .py_1(),
            )
            .child(self.template_picker.clone())
    }

    fn more_popover(
        &self,
        day: NaiveDate,
        items: &[CalendarItem],
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let room = window.viewport_size().height
            - window.client_inset().unwrap_or_default() * 2.
            - px(40.);
        let rows = items
            .iter()
            .map(|item| self.chip(day, item, colors, cx))
            .collect::<Vec<_>>();
        div()
            .id("calendar-more-popover")
            .a11y_dialog(day.format("%A, %B %-d").to_string())
            .occlude()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.dismiss_popover(cx)))
            .child(
                floating::ring(colors).w(px(220.)).child(
                    floating::panel(colors).overflow_hidden().child(
                        div()
                            .id("calendar-more-list")
                            .debug_selector(|| "calendar-more-list".into())
                            .max_h(px(296.).min(room))
                            .overflow_y_scroll()
                            .p_2()
                            .child(
                                div()
                                    .mb_2()
                                    .text_sm()
                                    .line_height(px(20.))
                                    .font(crate::ui::theme::heading_font())
                                    .text_color(colors.foreground)
                                    .child(day.format("%b %-d, %Y").to_string()),
                            )
                            .child(div().flex().flex_col().gap(px(CHIP_GAP)).children(rows)),
                    ),
                ),
            )
    }

    fn day_cell(
        &self,
        day: NaiveDate,
        in_month: bool,
        cell_height: Option<f32>,
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let items = self.days.get(&day).map(Vec::as_slice).unwrap_or_default();
        let today = day == self.today;
        let chip = items
            .first()
            .map(CalendarItem::chip_height)
            .unwrap_or(CHIP_HEIGHT);
        let shown = visible_count(
            items.len(),
            chip,
            cell_height.map(|height| height - CELL_CHROME),
        );
        let hidden = items.len() - shown;
        let popover_here = self.popover.as_ref().filter(|popover| popover.day() == day);
        let detached = popover_here.and_then(|popover| match popover {
            Popover::Item(_, id) => items[shown..].iter().find(|item| &item.id == id),
            Popover::More(_) => None,
        });
        let weekend = weekend(day);
        div()
            .id(SharedString::from(format!("calendar-day:{day}")))
            .a11y_group(
                gpui::Role::Group,
                if today {
                    format!("Today, {}", day.format("%A, %B %-d"))
                } else {
                    day.format("%A, %B %-d").to_string()
                },
            )
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .p(px(6.))
            .border_r_1()
            .border_b_1()
            .border_color(colors.border)
            .when(weekend, |cell| cell.bg(colors.muted))
            .child(
                div().flex().flex_shrink_0().justify_end().child(
                    div()
                        .mb_1()
                        .size(px(28.))
                        .rounded(radius::FULL)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_sm()
                        .font_weight(crate::ui::theme::MEDIUM)
                        .text_color(if today {
                            colors.background
                        } else if !in_month {
                            colors.muted_foreground.opacity(0.7)
                        } else if weekend {
                            colors.muted_foreground
                        } else {
                            colors.foreground
                        })
                        .when(today, |badge| badge.bg(colors.foreground))
                        .child(day.day().to_string()),
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .gap(px(CHIP_GAP))
                    .overflow_hidden()
                    .children(
                        items[..shown]
                            .iter()
                            .map(|item| self.chip(day, item, colors, cx)),
                    )
                    .when(hidden > 0, |list| {
                        let popover = Popover::More(day);
                        list.child(
                            div()
                                .id(SharedString::from(format!("calendar-more:{day}")))
                                .a11y_button(format!("{hidden} more"))
                                .relative()
                                .flex_shrink_0()
                                .pl_1()
                                .text_xs()
                                .line_height(px(16.))
                                .text_color(colors.muted_foreground)
                                .cursor_pointer()
                                .child(format!("+{hidden} more"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.toggle_popover(popover.clone(), window, cx)
                                }))
                                .when_some(detached, |more, item| {
                                    more.child(
                                        self.anchor(16., self.item_popover(item, colors, cx)),
                                    )
                                })
                                .when(popover_here == Some(&Popover::More(day)), |more| {
                                    more.child(self.anchor(
                                        16.,
                                        self.more_popover(day, items, colors, window, cx),
                                    ))
                                }),
                        )
                    }),
            )
    }

    fn header(&self, title: String, colors: Theme, cx: &mut Context<Self>) -> gpui::Div {
        let focus_ring = move |style: gpui::StyleRefinement| {
            style.shadow(vec![
                gpui::BoxShadow::new(px(0.), px(0.), colors.ring)
                    .spread_radius(px(1.))
                    .inset(),
            ])
        };
        let segment = |id: &'static str| {
            div()
                .id(id)
                .tab_index(0)
                .focus_visible(focus_ring)
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |style| style.bg(colors.accent))
        };
        let divider = || div().w(px(1.)).h_full().bg(colors.accent);
        div()
            .min_h(px(HEADER_HEIGHT))
            .flex_shrink_0()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_end()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(colors.border)
            .child(
                div()
                    .flex_1()
                    .min_w(px(HEADER_TITLE_MIN_WIDTH))
                    .self_stretch()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("calendar-title")
                            .a11y_heading(title.clone(), 1)
                            .min_w_0()
                            .text_sm()
                            .line_height(px(20.))
                            .font(crate::ui::theme::heading_font())
                            .text_color(colors.foreground)
                            .child(title),
                    )
                    .child(
                        if self.showing_refresh || self.sync.read(cx).status() != SyncStatus::Idle {
                            div()
                                .id("calendar-syncing")
                                .a11y_status("Syncing calendars", false)
                                .flex_shrink_0()
                                .track_focus(&self.refresh_focus)
                                .focus_visible(focus_ring)
                                .rounded(radius::FULL)
                                .size(px(24.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(crate::meeting::widgets::spinner(
                                    "calendar-syncing",
                                    12.,
                                    colors.muted_foreground,
                                ))
                                .into_any_element()
                        } else {
                            let refresh = crate::i18n::t_resolved("Refresh calendars", cx);
                            div()
                                .id("calendar-refresh")
                                .a11y_button(refresh.text)
                                .a11y_language(refresh.locale)
                                .flex_shrink_0()
                                .track_focus(&self.refresh_focus)
                                .focus_visible(focus_ring)
                                .size(px(24.))
                                .rounded(radius::FULL)
                                .flex()
                                .items_center()
                                .justify_center()
                                .cursor_pointer()
                                .hover(move |style| style.bg(colors.accent))
                                .child(icon("workspace/RefreshIcon.svg", 14., colors.foreground))
                                .on_click(cx.listener(|this, _, _, cx| this.manual_refresh(cx)))
                                .into_any_element()
                        },
                    )
                    .children(
                        crate::platform::windows::title_bar_space()
                            .map(|space| space.h_auto().self_stretch().my(px(-8.)).mr(px(-8.))),
                    ),
            )
            .child(
                div()
                    .h(px(28.))
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .rounded(radius::FULL)
                    .overflow_hidden()
                    .border_1()
                    .border_color(colors.border)
                    .bg(colors.card)
                    .child(
                        segment("calendar-previous")
                            .a11y_button("Previous")
                            .w(px(28.))
                            .rounded_l(radius::FULL)
                            .child(icon(
                                "workspace/ArrowLeft01Icon.svg",
                                14.,
                                colors.foreground,
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.step(-1, cx))),
                    )
                    .child(divider())
                    .child({
                        let today = crate::i18n::t_resolved("Today", cx);
                        segment("calendar-today")
                            .a11y_button(today.text)
                            .a11y_language(today.locale)
                            .px_2()
                            .text_xs()
                            .font_weight(crate::ui::theme::MEDIUM)
                            .text_color(colors.foreground)
                            .child(today.text)
                            .on_click(cx.listener(|this, _, _, cx| this.go_to_today(cx)))
                    })
                    .child(divider())
                    .child(
                        segment("calendar-next")
                            .a11y_button("Next")
                            .w(px(28.))
                            .rounded_r(radius::FULL)
                            .child(icon(
                                "workspace/ArrowRight01Icon.svg",
                                14.,
                                colors.foreground,
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.step(1, cx))),
                    ),
            )
    }

    fn chip_menu_items(menu: &ChipMenu, cx: &App) -> Vec<MenuItem> {
        match menu {
            ChipMenu::Note(_) => vec![
                MenuItem::new(crate::i18n::t(
                    if cfg!(target_os = "macos") {
                        "Show in Finder"
                    } else {
                        "Show in folder"
                    },
                    cx,
                )),
                MenuItem::new(crate::i18n::t("Delete Note", cx)).after_separator(),
            ],
            ChipMenu::Event(_, series) => super::timeline::event_menu_labels_for(
                !series.is_empty(),
                crate::i18n::current_locale(cx),
            )
            .into_iter()
            .map(MenuItem::new)
            .collect(),
        }
    }

    fn open_chip_menu(
        &mut self,
        position: Point<Pixels>,
        menu: ChipMenu,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus.focus(window, cx);
        cx.stop_propagation();
        let items = Self::chip_menu_items(&menu, cx);
        let chosen = menu.clone();
        if !native_context_menu(position, &items, window, cx, move |this, index, _, cx| {
            this.choose_chip(chosen, index, cx)
        }) {
            self.menu = Some((position, menu));
        }
        cx.notify();
    }

    fn choose_chip(&mut self, menu: ChipMenu, index: usize, cx: &mut Context<Self>) {
        use super::library::OpenNote;
        use anlg_db_app::IgnoredCalendarItemKind;
        self.menu = None;
        cx.emit(match menu {
            ChipMenu::Note(id) if index == 0 => OpenNote::Reveal(id),
            ChipMenu::Note(id) => OpenNote::Delete(vec![id].into()),
            ChipMenu::Event(tracking, _) if index == 0 => {
                OpenNote::Ignore(IgnoredCalendarItemKind::Events, tracking)
            }
            ChipMenu::Event(_, series) => OpenNote::Ignore(IgnoredCalendarItemKind::Series, series),
        });
        cx.notify();
    }

    fn weekday_label(
        &self,
        id: gpui::ElementId,
        weekday_index: usize,
        colors: Theme,
    ) -> gpui::Stateful<gpui::Div> {
        let weekday_index = weekday_index % 7;
        div()
            .id(id)
            .a11y_text(WEEKDAYS[weekday_index])
            .a11y_language(crate::i18n::SOURCE_LOCALE)
            .py_2()
            .flex()
            .justify_center()
            .text_xs()
            .line_height(px(16.))
            .font(crate::ui::theme::heading_font())
            .text_color(if is_weekend_weekday_index(weekday_index) {
                colors.muted_foreground
            } else {
                colors.foreground
            })
            .child(WEEKDAYS[weekday_index])
    }

    fn month_view(&self, colors: Theme, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let days = month_days(self.month, self.week_start);
        let rows = days.len() / 7;
        let row_height = self.body_height.map(|height| height / rows.max(1) as f32);
        let weekdays = (0..7).map(|index| (index + usize::from(self.week_start)) % 7);
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .border_b_1()
                    .border_color(colors.border)
                    .children(weekdays.enumerate().map(|(index, weekday)| {
                        self.weekday_label(("calendar-weekday", index).into(), weekday, colors)
                            .flex_1()
                            .min_w_0()
                            .when(index < 6, |label| {
                                label.border_r_1().border_color(colors.border)
                            })
                    })),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .children(days.chunks(7).map(|week| {
                        div()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .children(week.iter().map(|day| {
                                let in_month = day.month() == self.month.month();
                                self.day_cell(*day, in_month, row_height, colors, window, cx)
                            }))
                    }))
                    .child(self.measure_body(cx)),
            )
    }

    fn compact_view(
        &self,
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let cell_height = self.body_height.map(|height| height - WEEKDAY_HEIGHT);
        let days = compact_days(self.compact_start);
        div()
            .id("calendar-compact")
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_x_scroll()
            .track_scroll(&self.compact_scroll)
            .on_scroll(cx.listener(|this, _: &ScrollEvent, _, cx| this.snap_compact(cx)))
            .child(
                div()
                    .h_full()
                    .flex()
                    .w(px(self.compact_left(days.len())))
                    .children(days.into_iter().enumerate().map(|(index, day)| {
                        div()
                            .w(px(self.compact_left(index + 1) - self.compact_left(index)))
                            .flex_shrink_0()
                            .h_full()
                            .flex()
                            .flex_col()
                            .child(
                                self.weekday_label(
                                    ("calendar-compact-weekday", index).into(),
                                    day.weekday().num_days_from_sunday() as usize,
                                    colors,
                                )
                                .flex_shrink_0()
                                .border_r_1()
                                .border_b_1()
                                .border_color(colors.border),
                            )
                            .child(self.day_cell(day, true, cell_height, colors, window, cx))
                    })),
            )
            .child(self.measure_body(cx))
    }

    fn measure_body(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let entity = cx.entity().downgrade();
        let known = self.body_height;
        canvas(
            move |bounds, window, cx| {
                let height = f32::from(bounds.size.height);
                if known != Some(height) {
                    window.defer(cx, move |_, cx| {
                        let _ = entity.update(cx, |this, cx| {
                            this.body_height = Some(height);
                            cx.notify();
                        });
                    });
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }
}

impl Render for CalendarView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        self.today = self.clock.today();
        let entity = cx.entity().downgrade();
        let columns = self.columns;
        let width = self.width;
        if self.columns != 7 && self.compact_recentre && self.width > 0. {
            self.scroll_compact_to(self.compact_start);
            self.compact_recentre = false;
        }
        let title = if self.columns == 7 {
            self.month.format("%B %Y").to_string()
        } else {
            self.compact_visible_start().format("%B %Y").to_string()
        };
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape"
                    && (this.popover.is_some() || this.menu.is_some())
                {
                    this.menu = None;
                    this.dismiss_popover(cx);
                    this.dismissed = None;
                    cx.stop_propagation();
                }
            }))
            .capture_any_mouse_down(cx.listener(|this, _, _, _| this.dismissed = None))
            .child(self.header(title, colors, cx))
            .map(|view| {
                if self.columns == 7 {
                    view.child(self.month_view(colors, window, cx))
                } else {
                    view.child(self.compact_view(colors, window, cx))
                }
            })
            .when_some(self.menu.clone(), |view, (position, menu)| {
                let id = match menu {
                    ChipMenu::Note(_) => "calendar-note-menu",
                    ChipMenu::Event(..) => "calendar-event-menu",
                };
                view.child(drawn_context_menu(
                    id,
                    position,
                    Self::chip_menu_items(&menu, cx),
                    colors,
                    cx.listener(move |this, index: &usize, _, cx| {
                        this.choose_chip(menu.clone(), *index, cx)
                    }),
                    cx.listener(|this, _: &(), _, cx| {
                        this.menu = None;
                        cx.notify();
                    }),
                ))
            })
            .map(|view| {
                let line = div()
                    .px_3()
                    .py_1()
                    .flex_shrink_0()
                    .text_xs()
                    .text_color(colors.muted_foreground);
                match super::library_not_opened(&self.runtime, cx) {
                    Some((message, locale)) => view.child(
                        line.id("calendar-library-unavailable")
                            .a11y_status_language(message.clone(), false, locale)
                            .child(wrapped_text(message)),
                    ),
                    None if self.message.is_empty() => view,
                    None => view.child(line.child(self.message.clone())),
                }
            })
            .child(
                canvas(
                    move |bounds, window, cx| {
                        let measured = f32::from(bounds.size.width);
                        let next = visible_columns(measured);
                        if next != columns || measured != width {
                            window.defer(cx, move |_, cx| {
                                let _ = entity.update(cx, |this, cx| {
                                    let compact_changed = (this.columns == 7) != (next == 7);
                                    let keep =
                                        (this.columns == next && next != 7 && this.width > 0.)
                                            .then(|| this.compact_visible_start());
                                    if this.columns != next {
                                        this.compact_recentre = true;
                                    }
                                    this.columns = next;
                                    this.width = measured;
                                    if let Some(start) = keep {
                                        this.scroll_compact_to(start);
                                    }
                                    if compact_changed {
                                        this.body_height = None;
                                        this.load(cx);
                                    }
                                    cx.notify();
                                });
                            });
                        }
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .size_full(),
            )
    }
}

#[cfg(test)]
pub(in crate::workspace) mod tests {
    use super::*;

    type Range = Option<(DateTime<Utc>, DateTime<Utc>)>;

    #[derive(Default)]
    struct Recorder(std::sync::Mutex<Vec<Range>>);

    impl super::super::calendar_accounts::CalendarAccounts for Recorder {
        fn connections(
            &self,
        ) -> futures::future::BoxFuture<
            'static,
            Result<Vec<super::super::calendar_accounts::Connection>>,
        > {
            Box::pin(async { Ok(Vec::new()) })
        }
        fn open(
            &self,
            _: super::super::calendar_sidebar::Provider,
            _: super::super::calendar_accounts::Flow,
            _: Option<Arc<str>>,
        ) -> futures::future::BoxFuture<'static, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn apple_access(&self) -> super::super::calendar_accounts::AppleAccess {
            super::super::calendar_accounts::AppleAccess::NotDetermined
        }
        fn request_apple(&self) -> futures::future::BoxFuture<'static, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn open_apple_settings(&self) -> Result<()> {
            Ok(())
        }
        fn disconnect_apple(&self) -> futures::future::BoxFuture<'static, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn sync(&self, range: Range) -> futures::future::BoxFuture<'static, Result<()>> {
            self.0.lock().unwrap().push(range);
            Box::pin(async { Ok(()) })
        }
    }

    pub(in crate::workspace) fn library(
        cx: &mut gpui::TestAppContext,
    ) -> (tempfile::TempDir, RuntimeHandle) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        (directory, runtime)
    }

    #[gpui::test]
    fn showing_another_month_syncs_its_days_from_the_providers(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime) = library(cx);
        let accounts = Arc::new(Recorder::default());
        let sync = cx.new(|_| super::super::calendar_accounts::CalendarSync::new());
        sync.update(cx, |sync, cx| sync.set_services(Some(accounts.clone()), cx));
        let view = cx.new(|cx| CalendarView::new(runtime.clone(), sync, cx));
        view.update(cx, |view, cx| view.load(cx));
        cx.run_until_parked();
        view.update(cx, |view, cx| view.load(cx));
        cx.run_until_parked();
        let next = view.update(cx, |view, cx| {
            view.step(1, cx);
            view.visible_days()
        });
        cx.run_until_parked();
        let ranges = accounts.0.lock().unwrap().clone();
        assert_eq!(ranges.len(), 2, "{ranges:?}");
        let (from, to) = ranges[1].expect("a visible range");
        let midnight = |day: NaiveDate| day.and_hms_opt(0, 0, 0).unwrap().and_utc();
        assert!(from <= midnight(next[0]));
        assert!(to >= midnight(*next.last().unwrap() + Days::new(1)));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn the_keyboard_reaches_and_presses_the_header_buttons(cx: &mut gpui::TestAppContext) {
        use crate::{
            test_support::wait_until,
            workspace::{navigation::Route, shell::tests::shortcut_workspace},
        };

        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        workspace.update(window, |workspace, cx| {
            workspace.open_route(Route::Calendar, false, cx)
        });
        window.simulate_resize(gpui::size(px(1200.), px(800.)));
        let calendar = workspace.read_with(window, |workspace, _| workspace.calendar.clone());
        wait_until(window.executor(), "the month", || {
            calendar.read_with(window, |calendar, _| {
                calendar.columns == 7 && calendar.page.is_some()
            })
        });
        let press = |key: &'static str, cx: &mut gpui::VisualTestContext| {
            let keystroke = gpui::Keystroke::parse(key).unwrap();
            cx.simulate_event(KeyDownEvent {
                keystroke: keystroke.clone(),
                is_held: false,
                prefer_character_input: false,
            });
            cx.simulate_event(gpui::KeyUpEvent { keystroke });
        };
        let month =
            |cx: &mut gpui::VisualTestContext| calendar.read_with(cx, |calendar, _| calendar.month);
        let today = month(window);

        press("tab", window);
        press("enter", window);
        assert!(calendar.read_with(window, |calendar, _| calendar.showing_refresh));
        for (step, key, shown) in [
            ("tab", "space", today - Months::new(1)),
            ("tab", "enter", today),
            ("tab", "space", today + Months::new(1)),
            ("shift-tab", "enter", today),
        ] {
            press(step, window);
            press(key, window);
            assert_eq!(month(window), shown, "{step} {key}");
        }

        let page = calendar.update_in(window, |calendar, window, cx| {
            calendar.toggle_popover(Popover::More(today), window, cx);
            calendar.focus.clone()
        });
        press("tab", window);
        assert!(window.update(|window, _| page.is_focused(window)));

        calendar.update(window, |calendar, cx| calendar.dismiss_popover(cx));
        press("tab", window);
        press("tab", window);
        workspace.update_in(window, |workspace, window, cx| {
            workspace.chat.update(cx, |chat, cx| {
                chat.event(crate::chat::state::ChatEvent::Open, window, cx)
            })
        });
        for key in ["enter", "tab", "enter"] {
            press(key, window);
            assert_eq!(month(window), today, "the chat covers the header");
            assert!(!calendar.update_in(window, |calendar, window, cx| {
                calendar.header_focused(window, cx)
            }));
        }
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_unreadable_title_does_not_empty_or_freeze_the_calendar(cx: &mut gpui::TestAppContext) {
        use crate::{
            test_support::wait_until,
            workspace::{navigation::Route, shell::tests::shortcut_workspace},
        };

        let sql = |runtime: &RuntimeHandle, sql: &str| {
            futures::executor::block_on(runtime.read_rows(sql.into(), vec![]).unwrap().receive())
                .unwrap()
        };
        let shows = |workspace: &Entity<crate::workspace::WorkspaceView>,
                     expected: [&str; 3],
                     cx: &mut gpui::VisualTestContext| {
            wait_until(cx.executor(), "the titles", || {
                workspace.read_with(cx, |workspace, cx| {
                    let calendar = workspace.calendar.read(cx);
                    calendar.message.is_empty()
                        && calendar.page.as_ref().is_some_and(|page| {
                            page.items.iter().map(|item| &*item.title).eq(expected)
                        })
                })
            })
        };
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        for statement in [
            "INSERT INTO sessions(id,title,created_at) VALUES
             ('healthy','Budget',strftime('%Y-%m-%dT08:00:00Z','now')),
             ('damaged','Planning',strftime('%Y-%m-%dT09:00:00Z','now'))",
            "INSERT INTO events(id,title,started_at,ended_at) VALUES
             ('event','Standup',strftime('%Y-%m-%dT10:00:00Z','now'),strftime('%Y-%m-%dT11:00:00Z','now'))",
        ] {
            sql(&runtime, statement);
        }
        workspace.update(window, |workspace, cx| {
            workspace.open_route(Route::Calendar, false, cx)
        });
        shows(&workspace, ["Budget", "Planning", "Standup"], window);
        sql(
            &runtime,
            "UPDATE sessions SET title=CAST(CAST(title AS BLOB) || x'20ff' AS TEXT) WHERE id='damaged'",
        );
        shows(
            &workspace,
            ["Budget", "Planning \u{fffd}", "Standup"],
            window,
        );
        sql(
            &runtime,
            "UPDATE sessions SET title='Budget 예산' WHERE id='healthy'",
        );
        let refreshed = ["Budget 예산", "Planning \u{fffd}", "Standup"];
        shows(&workspace, refreshed, window);
        futures::executor::block_on(runtime.shutdown()).unwrap();

        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        workspace.update(window, |workspace, cx| {
            workspace.open_route(Route::Calendar, false, cx)
        });
        shows(&workspace, refreshed, window);
        let stored = sql(
            &runtime,
            "SELECT hex(title) AS title FROM sessions WHERE id='damaged'",
        );
        assert_eq!(stored[0]["title"], "506C616E6E696E6720FF");
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_unreadable_event_is_not_reported_as_worth_retrying(cx: &mut gpui::TestAppContext) {
        let (_directory, runtime) = library(cx);
        let sql = |sql: &str| {
            futures::executor::block_on(runtime.read_rows(sql.into(), vec![]).unwrap().receive())
                .unwrap()
        };
        sql("INSERT INTO folders(id,path) VALUES ('folder','Clients')");
        let sync = cx.new(|_| CalendarSync::new());
        let view = cx.new(|cx| CalendarView::new(runtime.clone(), sync, cx));
        let item = item("event", "2026-01-02T10:00:00Z", false, false);
        let retry = "Something went wrong. Try again.";
        let unreadable = "Anarlog can't read this event. Create a new note instead.";
        for (damage, advice) in [
            ("title=CAST(x'ff' AS TEXT)", unreadable),
            ("participants_json='{'", unreadable),
            ("participants_json='{}'", unreadable),
            ("title='Planning'", retry),
        ] {
            sql(
                "INSERT OR REPLACE INTO events(id,title,started_at,ended_at) VALUES
                 ('event','Planning','2026-01-02T10:00:00Z','2026-01-02T11:00:00Z')",
            );
            sql(&format!("UPDATE events SET {damage}"));
            if advice == retry {
                sql("CREATE TRIGGER refuse BEFORE INSERT ON sessions
                     BEGIN SELECT RAISE(ABORT,'no such column'); END");
            }
            for (file, action) in [
                (false, "Could not open event: "),
                (true, "Could not file the event note: "),
            ] {
                view.update(cx, |view, cx| {
                    view.message.clear();
                    if file {
                        view.file_item(&item, "Clients".into(), false, cx);
                    } else {
                        view.open_item(&item, cx);
                    }
                });
                crate::test_support::wait_until(cx.executor(), "the refusal", || {
                    view.read_with(cx, |view, _| !view.message.is_empty())
                });
                assert_eq!(
                    view.read_with(cx, |view, _| view.message.clone()),
                    format!("{action}{advice}"),
                    "{damage}"
                );
            }
        }
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn the_last_event_of_a_busy_day_opens_in_a_short_window(cx: &mut gpui::TestAppContext) {
        use crate::test_support::wait_until;

        let (_directory, runtime) = library(cx);
        cx.update(crate::ui::theme::UiFonts::init);
        let (view, window) = cx.add_window_view(|_, cx| {
            let sync = cx.new(|_| CalendarSync::new());
            let mut view = CalendarView::new(runtime.clone(), sync, cx);
            view.set_clock(
                Clock {
                    use_24_hour_time: false,
                    timezone: Some(chrono_tz::UTC),
                },
                cx,
            );
            view
        });
        let day = view.read_with(window, |view, _| view.compact_start);
        futures::executor::block_on(
            runtime
                .read_rows(
                    format!(
                        "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i+1 FROM n WHERE i<15)
                         INSERT INTO events(id,title,started_at,ended_at)
                         SELECT printf('busy-%02d',i),printf('Busy %02d',i),
                             printf('{day}T%02d:00:00Z',i),printf('{day}T%02d:30:00Z',i) FROM n"
                    ),
                    vec![],
                )
                .unwrap()
                .receive(),
        )
        .unwrap();
        view.update(window, |view, cx| view.load(cx));
        let viewport = gpui::size(px(427.), px(266.));
        window.simulate_resize(viewport);
        wait_until(window.executor(), "the busy day", || {
            view.read_with(window, |view, _| {
                view.columns == 4 && view.days.get(&day).is_some_and(|items| items.len() == 16)
            })
        });
        view.update_in(window, |view, window, cx| {
            view.toggle_popover(Popover::More(day), window, cx)
        });
        window.run_until_parked();
        let list = window.debug_bounds("calendar-more-list").unwrap();
        window.simulate_event(ScrollEvent {
            position: list.center(),
            delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-1000.))),
            ..Default::default()
        });
        assert!(list.bottom() <= viewport.height, "{list:?}");
        window.simulate_click(
            point(list.center().x, list.bottom() - px(8. + CHIP_HEIGHT / 2.)),
            gpui::Modifiers::none(),
        );
        assert_eq!(
            view.read_with(window, |view, _| view.popover.clone()),
            Some(Popover::Item(day, "busy-15".into()))
        );
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn an_oversized_calendar_update_keeps_the_earlier_rows(cx: &mut gpui::TestAppContext) {
        use crate::{
            test_support::wait_until,
            workspace::{navigation::Route, shell::tests::shortcut_workspace},
        };

        let read = |reply: Result<Reply<Vec<Value>>>| {
            futures::executor::block_on(reply.unwrap().receive()).unwrap()
        };
        let sql = |runtime: &RuntimeHandle, sql: String| read(runtime.read_rows(sql, vec![]));
        let directory = tempfile::tempdir().unwrap();
        let (runtime, workspace, _, window) = shortcut_workspace(cx, directory.path());
        sql(
            &runtime,
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<900)
             INSERT INTO events(id,title,started_at,ended_at)
             SELECT printf('%04d',i),printf('%.*c',4096,'a'),strftime('%Y-%m-%dT10:00:00Z','now'),
                 strftime('%Y-%m-%dT11:00:00Z','now') FROM n"
                .into(),
        );
        workspace.update(window, |workspace, cx| {
            workspace.open_route(Route::Calendar, false, cx)
        });
        let shows = |last: usize, cx: &mut gpui::VisualTestContext| {
            wait_until(cx.executor(), "the rows", || {
                workspace.read_with(cx, |workspace, cx| {
                    let calendar = workspace.calendar.read(cx);
                    calendar.message.is_empty()
                        && calendar.page.as_ref().is_some_and(|page| {
                            page.items.len() == 900 && page.items[899].description.len() == last
                        })
                })
            })
        };
        let grows_past_the_limit = |id: &str, cx: &mut gpui::VisualTestContext| {
            sql(
                &runtime,
                format!("UPDATE events SET description=description||'b' WHERE id='{id}'"),
            );
            wait_until(cx.executor(), "the refusal", || {
                workspace.read_with(cx, |workspace, cx| {
                    !workspace.calendar.read(cx).message.is_empty()
                })
            });
            workspace.update(cx, |workspace, cx| {
                workspace.calendar.update(cx, |calendar, _| {
                    calendar.message.clear();
                    calendar.page.clone().unwrap()
                })
            })
        };
        shows(0, window);
        let (from, to) = workspace
            .read_with(window, |workspace, cx| {
                workspace.calendar.read(cx).watch_range
            })
            .unwrap();
        let rows = read(runtime.read_display_rows(
            CancellationToken::new(),
            ITEM_QUERY.into(),
            query_bounds(from, to).to_vec(),
            "title",
        ));
        let room = desktop_runtime::MAX_DOCUMENT_BYTES - serde_json::to_vec(&rows).unwrap().len();
        let last = room / 900;
        sql(
            &runtime,
            format!(
                "UPDATE events SET description=printf('%.*c',{last}+(CAST(id AS INTEGER)<={}),'b')",
                room % 900
            ),
        );
        shows(last, window);
        let earlier = grows_past_the_limit("0900", window);
        let kept = grows_past_the_limit("0001", window);
        assert_eq!(kept.items.len(), 900);
        assert!(earlier == kept);
        sql(&runtime, "UPDATE events SET description=''".into());
        shows(0, window);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_busy_library_holds_one_load_and_a_refused_load_recovers_unless_the_page_moved_on(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::test_support::{block_queue, run_queued, wait_until};

        let (_directory, runtime) = library(cx);
        let block = |title: &str, full: bool| {
            let sql = format!(
                "INSERT OR REPLACE INTO events(id,title,started_at,ended_at) VALUES
                 ('one','{title}',date('now')||'T12:00:00Z',date('now')||'T12:30:00Z')"
            );
            block_queue(&runtime, sql, full)
        };
        let sync = cx.new(|_| super::super::calendar_accounts::CalendarSync::new());
        let view = cx.new(|cx| CalendarView::new(runtime.clone(), sync, cx));
        let shows = |cx: &gpui::TestAppContext, title: &str| {
            view.read_with(cx, |view, _| {
                view.message.is_empty()
                    && view
                        .page
                        .as_ref()
                        .is_some_and(|page| page.items.iter().any(|item| &*item.title == title))
            })
        };
        let refused = |cx: &mut gpui::TestAppContext| {
            cx.run_until_parked();
            assert!(view.read_with(cx, |view, _| view.message.contains("queue is full")));
        };

        let release = block("Visited", false);
        for _ in 0..desktop_runtime::QUEUE_CAPACITY {
            view.update(cx, |view, cx| view.activate(cx));
            cx.run_until_parked();
            view.update(cx, |view, _| view.suspend());
        }
        view.update(cx, |view, cx| view.activate(cx));
        cx.run_until_parked();
        assert_eq!(runtime.metrics().queued, 1);
        release();
        wait_until(cx.executor(), "the last visit", || shows(cx, "Visited"));

        view.update(cx, |view, _| view.suspend());
        run_queued(cx.executor(), &runtime);
        let release = block("Recovered", true);
        view.update(cx, |view, cx| view.activate(cx));
        refused(cx);
        release();
        wait_until(cx.executor(), "the refused load", || shows(cx, "Recovered"));

        view.update(cx, |view, _| view.suspend());
        run_queued(cx.executor(), &runtime);
        let release = block("Loaded", false);
        view.update(cx, |view, cx| view.activate(cx));
        cx.run_until_parked();
        release();
        futures::executor::block_on(runtime.flush().unwrap().receive()).unwrap();
        let release = block("Watched", true);
        refused(cx);
        release();
        wait_until(cx.executor(), "the refused watch", || shows(cx, "Watched"));

        let release = block("Left", true);
        view.update(cx, |view, cx| view.load(cx));
        refused(cx);
        view.update(cx, |view, _| view.suspend());
        release();
        assert_eq!(run_queued(cx.executor(), &runtime), 0);
        view.read_with(cx, |view, _| {
            assert!(view.watch_range.is_none());
            assert_eq!(&*view.page.as_ref().unwrap().items[0].title, "Watched");
        });

        let release = block("Another month", true);
        view.update(cx, |view, cx| view.activate(cx));
        refused(cx);
        view.update(cx, |view, cx| view.step(1, cx));
        release();
        let next = view.read_with(cx, |view, _| view.visible_days()[0]);
        let shows_next = |cx: &gpui::TestAppContext| {
            view.read_with(cx, |view, _| {
                view.message.is_empty() && view.page.as_ref().is_some_and(|page| page.from == next)
            })
        };
        wait_until(cx.executor(), "the changed month", || shows_next(cx));
        run_queued(cx.executor(), &runtime);
        assert!(shows_next(cx));

        let release = block("Later load", true);
        view.update(cx, |view, cx| view.load(cx));
        refused(cx);
        release();
        view.update(cx, |view, cx| view.step(-1, cx));
        wait_until(cx.executor(), "the later load", || shows(cx, "Later load"));
        run_queued(cx.executor(), &runtime);
        assert!(shows(cx, "Later load"));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_calendar_change_refused_by_a_full_queue_shows_once_there_is_space(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::test_support::{block_queue, run_queued, wait_until};

        let (_directory, runtime) = library(cx);
        let change = |sql: &str| {
            let sql = sql.to_owned();
            let reply = runtime.service(move |services| async move {
                services
                    .executor
                    .execute(sql, vec![])
                    .await
                    .map_err(failure)
            });
            futures::executor::block_on(reply.unwrap().receive()).unwrap();
        };
        let sync = cx.new(|_| super::super::calendar_accounts::CalendarSync::new());
        let view = cx.new(|cx| CalendarView::new(runtime.clone(), sync, cx));
        let shows = |cx: &gpui::TestAppContext, title: &str| {
            view.read_with(cx, |view, _| {
                view.message.is_empty()
                    && view.page.as_ref().is_some_and(|page| {
                        page.items.first().is_some_and(|item| &*item.title == title)
                    })
            })
        };
        change(
            "INSERT INTO events(id,title,started_at,ended_at) VALUES
             ('one','First',date('now')||'T12:00:00Z',date('now')||'T12:30:00Z')",
        );
        view.update(cx, |view, cx| view.activate(cx));
        wait_until(cx.executor(), "the first load", || shows(cx, "First"));
        run_queued(cx.executor(), &runtime);
        change("UPDATE events SET title='Second' WHERE id='one'");
        wait_until(cx.executor(), "a followed change", || shows(cx, "Second"));
        run_queued(cx.executor(), &runtime);

        let release = block_queue(&runtime, "SELECT 1".into(), true);
        change("UPDATE events SET title='Third' WHERE id='one'");
        wait_until(cx.executor(), "the refused change", || {
            view.read_with(cx, |view, _| view.message.contains("queue is full"))
        });
        release();
        wait_until(cx.executor(), "the refused change to show", || {
            shows(cx, "Third")
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_page_without_a_free_watch_loads_once(cx: &mut gpui::TestAppContext) {
        use crate::test_support::run_queued;

        let (_directory, runtime) = library(cx);
        let watches = std::iter::from_fn(|| {
            let reply = runtime.watch_query("SELECT 1".into(), vec![]).unwrap();
            futures::executor::block_on(reply.receive()).ok()
        })
        .collect::<Vec<_>>();
        let sync = cx.new(|_| super::super::calendar_accounts::CalendarSync::new());
        let view = cx.new(|cx| CalendarView::new(runtime.clone(), sync, cx));
        view.update(cx, |view, cx| view.activate(cx));
        assert_eq!(run_queued(cx.executor(), &runtime), 2);
        assert!(view.read_with(cx, |view, _| view.message.contains("watch failed")));
        drop(watches);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn leaving_the_calendar_frees_its_watch_while_a_read_waits(cx: &mut gpui::TestAppContext) {
        use crate::test_support::{block_queue, run_queued, wait_until};

        for full in [false, true] {
            let (_directory, runtime) = library(cx);
            let sync = cx.new(|_| super::super::calendar_accounts::CalendarSync::new());
            let view = cx.new(|cx| CalendarView::new(runtime.clone(), sync, cx));
            view.update(cx, |view, cx| view.activate(cx));
            run_queued(cx.executor(), &runtime);
            let watches = std::iter::from_fn(|| {
                let reply = runtime.watch_query("SELECT 1".into(), vec![]).unwrap();
                futures::executor::block_on(reply.receive()).ok()
            })
            .collect::<Vec<_>>();

            let release = block_queue(&runtime, "SELECT 1".into(), full);
            let change = runtime.service(|services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO events(id,title) VALUES('one','First')".into(),
                        vec![],
                    )
                    .await
                    .map_err(failure)
            });
            futures::executor::block_on(change.unwrap().receive()).unwrap();
            wait_until(cx.executor(), "a read that has to wait", || {
                if full {
                    view.read_with(cx, |view, _| view.message.contains("queue is full"))
                } else {
                    runtime.metrics().queued == 1
                }
            });
            view.update(cx, |view, _| view.suspend());
            cx.run_until_parked();
            release();
            let handle = runtime.clone();
            let freed = runtime.service(move |_| async move {
                tokio::time::timeout(std::time::Duration::from_secs(20), async {
                    while handle
                        .watch_query("SELECT 1".into(), vec![])?
                        .receive()
                        .await
                        .is_err()
                    {}
                    Ok(())
                })
                .await
                .map_err(failure)?
            });
            futures::executor::block_on(freed.unwrap().receive())
                .expect("the calendar's watch should be free");
            drop(watches);
            futures::executor::block_on(runtime.shutdown()).unwrap();
        }
    }

    #[test]
    fn week_start_prefers_the_setting_then_the_locale_region() {
        assert_eq!(week_start("monday", Some("en-US")), 1);
        assert_eq!(week_start("sunday", Some("de-DE")), 0);
        assert_eq!(week_start("", Some("de-DE")), 1);
        assert_eq!(week_start("", Some("en_US")), 0);
        assert_eq!(week_start("", Some("zh-Hant-TW")), 0);
        assert_eq!(week_start("", Some("ar-EG")), 0);
        assert_eq!(week_start("", Some("ko")), 0);
        assert_eq!(week_start("", None), 0);
    }

    fn date(value: &str) -> NaiveDate {
        NaiveDate::parse_from_str(value, "%Y-%m-%d").unwrap()
    }

    fn item(id: &str, start: &str, all_day: bool, note: bool) -> CalendarItem {
        CalendarItem {
            id: id.into(),
            note,
            title: id.into(),
            start: start.into(),
            end: "".into(),
            all_day,
            color: "#4f46e5".into(),
            location: "".into(),
            meeting_link: "".into(),
            description: "".into(),
            session: None,
            folder: "".into(),
            series: "".into(),
            tracking: "".into(),
        }
    }

    #[test]
    fn shipping_calendar_breakpoints_are_exact() {
        for (width, cols) in [
            (0., 1),
            (199., 1),
            (200., 2),
            (399., 2),
            (400., 4),
            (699., 4),
            (700., 7),
        ] {
            assert_eq!(visible_columns(width), cols);
        }
    }

    #[test]
    fn month_grid_covers_whole_weeks_from_the_configured_start() {
        let sunday = month_days(date("2026-11-01"), 0);
        assert_eq!(sunday.first(), Some(&date("2026-11-01")));
        assert_eq!(sunday.last(), Some(&date("2026-12-05")));
        assert_eq!(sunday.len(), 35);
        let monday = month_days(date("2026-11-01"), 1);
        assert_eq!(monday.first(), Some(&date("2026-10-26")));
        assert_eq!(monday.last(), Some(&date("2026-12-06")));
        assert_eq!(monday.len() % 7, 0);
    }

    #[test]
    fn items_land_on_their_local_start_day_in_shipping_order() {
        let clock = Clock {
            use_24_hour_time: false,
            timezone: Some(chrono_tz::America::Los_Angeles),
        };
        let items = [
            item("note", "2026-11-17T01:00:00Z", false, true),
            item("late", "2026-11-17T02:00:00Z", false, false),
            item("early", "2026-11-16T17:00:00Z", false, false),
            item("holiday", "2026-11-16", true, false),
            item("next-day", "2026-11-17T09:00:00Z", false, false),
        ];
        let days = by_day(&items, &clock);
        let order = days[&date("2026-11-16")]
            .iter()
            .map(|item| &*item.id)
            .collect::<Vec<_>>();
        assert_eq!(order, ["holiday", "early", "late", "note"]);
        assert_eq!(&*days[&date("2026-11-17")][0].id, "next-day");
    }

    #[tokio::test]
    async fn new_notes_of_a_recurring_meeting_go_into_its_auto_add_folder() {
        let root = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: root.path().join("rules.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        runtime
            .submit(|services| async move {
                for sql in [
                    "INSERT INTO folders(id,path) VALUES ('f','Weekly')",
                    "INSERT INTO events(id,tracking_id_event,calendar_id,title,started_at,ended_at,recurrence_series_id) VALUES
                        ('sync-1','t1','c','Sync','2026-11-16T09:00:00Z','2026-11-16T10:00:00Z','series'),
                        ('other','t3','c','Other','2026-11-23T09:00:00Z','2026-11-23T10:00:00Z','gone')",
                    r#"INSERT INTO app_settings(id,value_json) VALUES ('auto_add_series_folders','[{"series_id":"series","folder_path":"Weekly"},{"series_id":"gone","folder_path":"Missing"}]')"#,
                ] {
                    services.executor.execute(sql.into(), vec![]).await.map_err(failure)?;
                }
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let folder = |event: &'static str| {
            let runtime = runtime.clone();
            async move {
                let id = open_event(&runtime, event.into(), None)
                    .unwrap()
                    .receive()
                    .await
                    .unwrap();
                runtime
                    .submit(move |services| async move {
                        let rows = services
                            .executor
                            .execute(
                                "SELECT folder_path FROM sessions WHERE id = ?".into(),
                                vec![json!(id.0)],
                            )
                            .await
                            .map_err(failure)?;
                        Ok(field(&rows[0], "folder_path"))
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
            }
        };
        assert_eq!(&*folder("sync-1").await, "Weekly");
        assert_eq!(&*folder("other").await, "");
        runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute("UPDATE sessions SET folder_path=''".into(), vec![])
                    .await
                    .map_err(failure)?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(&*folder("sync-1").await, "");
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn new_notes_follow_their_calendar_account_and_default_home() {
        let root = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: root.path().join("homes.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        runtime
            .submit(|services| async move {
                for sql in [
                    "INSERT INTO calendars(id,provider,connection_id) VALUES ('work','google','connection-1'),('family','google','connection-2')",
                    "INSERT INTO events(id,tracking_id_event,calendar_id,title,started_at,ended_at) VALUES
                        ('review','t1','work','Review','2026-11-16T09:00:00Z','2026-11-16T10:00:00Z'),
                        ('dinner','t2','family','Dinner','2026-11-16T19:00:00Z','2026-11-16T20:00:00Z')",
                    "INSERT INTO app_settings(id,value_json) SELECT 'note_home_default',value_json FROM app_settings WHERE id='device_home_workspace_id'",
                    "INSERT INTO note_home_rules(id,match_kind,match_value,home_workspace_id)
                        SELECT 'work','calendar_account','google:connection-1',json_extract(value_json,'$.workspace_id')
                        FROM app_settings WHERE id='cloudsync_workspace_binding'",
                ] {
                    services.executor.execute(sql.into(), vec![]).await.map_err(failure)?;
                }
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let home = |id: String| {
            let runtime = runtime.clone();
            async move {
                runtime
                    .submit(move |services| async move {
                        let rows = services
                            .executor
                            .execute(
                                "SELECT CASE workspace_id
                                    WHEN (SELECT json_extract(value_json,'$') FROM app_settings WHERE id='device_home_workspace_id') THEN 'device'
                                    WHEN (SELECT json_extract(value_json,'$.workspace_id') FROM app_settings WHERE id='cloudsync_workspace_binding') THEN 'personal'
                                    ELSE workspace_id END AS home
                                 FROM sessions WHERE id = ?"
                                    .into(),
                                vec![json!(id)],
                            )
                            .await
                            .map_err(failure)?;
                        Ok(field(&rows[0], "home"))
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
            }
        };
        let event_note = |event: &'static str| {
            let runtime = runtime.clone();
            async move {
                open_event(&runtime, event.into(), None)
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
                    .0
                    .to_string()
            }
        };
        let note = runtime
            .create_note("Ad hoc".into())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(&*home(note.summary.id.0.to_string()).await, "device");
        assert_eq!(&*home(event_note("review").await).await, "personal");
        assert_eq!(&*home(event_note("dinner").await).await, "device");
        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn notes_created_inside_a_folder_take_its_home_and_filing_moves_nothing() {
        let root = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: root.path().join("folder_homes.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let sql = |query: &'static str| {
            let runtime = runtime.clone();
            async move {
                runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(query.into(), vec![])
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
            }
        };
        for query in [
            "INSERT INTO folders(id,path) VALUES ('clients','Clients'),('archive','Archive')",
            "INSERT INTO sessions(id,title,folder_path) VALUES ('acme','Acme','Clients/Acme/Notes')",
            "INSERT INTO calendars(id,provider,connection_id) VALUES ('work','google','connection-1'),('standups','google','connection-1')",
            "INSERT INTO events(id,tracking_id_event,calendar_id,title,started_at,ended_at,recurrence_series_id) VALUES
                ('review','t1','work','Review','2026-11-16T09:00:00Z','2026-11-16T10:00:00Z',''),
                ('standup','t2','standups','Standup','2026-11-16T11:00:00Z','2026-11-16T11:15:00Z',''),
                ('retro','t3','standups','Retro','2026-11-16T15:00:00Z','2026-11-16T16:00:00Z','retros'),
                ('planning','t4','standups','Planning','2026-11-16T17:00:00Z','2026-11-16T18:00:00Z',''),
                ('sync','t5','standups','Sync','2026-11-16T19:00:00Z','2026-11-16T20:00:00Z','syncs'),
                ('kickoff','t6','standups','Kickoff','2026-11-16T21:00:00Z','2026-11-16T22:00:00Z','')",
            r#"INSERT INTO app_settings(id,value_json) VALUES ('auto_add_series_folders','[{"series_id":"retros","folder_path":"Clients"},{"series_id":"syncs","folder_path":"Clients/Old"}]')"#,
            "INSERT INTO app_settings(id,value_json) SELECT 'note_home_default',value_json FROM app_settings WHERE id='device_home_workspace_id'",
            "INSERT INTO note_home_rules(id,match_kind,match_value,home_workspace_id)
                SELECT 'work','calendar_account','google:connection-1',json_extract(value_json,'$.workspace_id')
                FROM app_settings WHERE id='cloudsync_workspace_binding'",
            "INSERT INTO note_home_rules(id,match_kind,match_value,home_workspace_id)
                SELECT 'standups','calendar','standups',json_extract(value_json,'$')
                FROM app_settings WHERE id='device_home_workspace_id'",
            "INSERT INTO note_home_folder_rules(folder_id,home_workspace_id)
                SELECT 'clients',json_extract(value_json,'$.workspace_id')
                FROM app_settings WHERE id='cloudsync_workspace_binding'",
        ] {
            sql(query).await;
        }
        let note = |id: String| {
            let runtime = runtime.clone();
            async move {
                runtime
                    .submit(move |services| async move {
                        let rows = services
                            .executor
                            .execute(
                                "SELECT CASE s.workspace_id
                                    WHEN (SELECT json_extract(value_json,'$') FROM app_settings WHERE id='device_home_workspace_id') THEN 'device'
                                    WHEN (SELECT json_extract(value_json,'$.workspace_id') FROM app_settings WHERE id='cloudsync_workspace_binding') THEN 'personal'
                                    ELSE s.workspace_id END || ':' || s.folder_path || ':'
                                    || COALESCE((SELECT group_concat(a.workspace_id = s.workspace_id AND a.cloud_sync_enabled, '') FROM session_attachments a WHERE a.session_id = s.id), '') AS note
                                 FROM sessions s WHERE s.id = ?"
                                    .into(),
                                vec![json!(id)],
                            )
                            .await
                            .map_err(failure)?;
                        Ok(field(&rows[0], "note"))
                    })
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
            }
        };
        let event_note = |event: &'static str| {
            let runtime = runtime.clone();
            async move {
                open_event(&runtime, event.into(), None)
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
                    .0
                    .to_string()
            }
        };
        let created = |folder: &'static str| {
            let runtime = runtime.clone();
            async move {
                runtime
                    .create_note_in("Note".into(), folder.into())
                    .unwrap()
                    .receive()
                    .await
                    .unwrap()
                    .summary
                    .id
                    .0
                    .to_string()
            }
        };

        assert_eq!(&*note(event_note("review").await).await, "personal::");
        assert_eq!(&*note(event_note("standup").await).await, "device::");
        assert_eq!(&*note(event_note("retro").await).await, "personal:Clients:");
        assert_eq!(&*note(event_note("sync").await).await, "device::");
        assert_eq!(&*note(created("Clients").await).await, "personal:Clients:");
        assert_eq!(&*note(created("Archive").await).await, "device:Archive:");
        assert_eq!(&*note(created("Gone").await).await, "device::");
        assert_eq!(
            &*note(created("Clients/Acme").await).await,
            "personal:Clients/Acme:"
        );
        let filed = open_event_in(
            &runtime,
            "planning".into(),
            None,
            Some("Clients".into()),
            false,
        )
        .unwrap()
        .receive()
        .await
        .unwrap();
        assert_eq!(&*note(filed.0.to_string()).await, "personal:Clients:");
        let fresh = file_event_note(
            &runtime,
            None,
            "kickoff".into(),
            None,
            "Clients/New".into(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(&*note(fresh.0.to_string()).await, "personal:Clients/New:");

        let loose = created("").await;
        let attachment = loose.clone();
        runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO session_attachments
                           (id, workspace_id, session_id, filename, relative_path, content_type, size_bytes,
                            sha256, storage_kind, cloud_object_key, cloud_sync_enabled, source_type, source_id)
                         SELECT 'audio', workspace_id, id, 'a.mp3', 'a.mp3', 'audio/mpeg', 1, '', 'private_cloud',
                                '', 1, 'session_audio', 'primary'
                         FROM sessions WHERE id = ?"
                            .into(),
                        vec![json!(attachment)],
                    )
                    .await
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(&*note(loose.clone()).await, "device::1");
        super::super::folder_picker::move_notes(
            &runtime,
            Arc::from([SessionId(loose.as_str().into())]),
            "Clients".into(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(&*note(loose).await, "device:Clients:1");
        assert!(sql("SELECT 1 FROM note_home_moves").await.is_empty());
        runtime.shutdown().await.unwrap();
    }

    #[gpui::test]
    fn filing_an_unreadable_event_into_a_new_folder_leaves_no_folder(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::executor::block_on;

        let (directory, runtime) = library(cx);
        let on_disk = directory.path().join("vault/sessions/Clients");
        let sql =
            |sql: &str| block_on(runtime.read_rows(sql.into(), vec![]).unwrap().receive()).unwrap();
        sql("INSERT INTO events(id,title,started_at,ended_at) VALUES
             ('event',CAST(CAST('Planning ' AS BLOB) || x'ff' AS TEXT),'2026-01-02T10:00:00Z','2026-01-02T11:00:00Z')");
        let file = || {
            block_on(file_event_note(
                &runtime,
                None,
                "event".into(),
                None,
                "Clients/New".into(),
                true,
            ))
        };
        assert!(file().is_err());
        assert!(sql("SELECT path FROM folders UNION ALL SELECT id FROM sessions").is_empty());
        assert!(!on_disk.exists());
        assert_eq!(
            sql("SELECT hex(title) AS title FROM events")[0]["title"],
            "506C616E6E696E6720FF"
        );

        sql("UPDATE events SET title='Planning'");
        sql(
            "CREATE TRIGGER refuse BEFORE INSERT ON folders BEGIN SELECT RAISE(ABORT,'refused'); END",
        );
        assert!(file().is_err());
        assert!(!on_disk.exists());

        sql("DROP TRIGGER refuse");
        file().unwrap();
        assert_eq!(
            sql("SELECT folder_path FROM sessions")[0]["folder_path"],
            "Clients/New"
        );
        assert_eq!(sql("SELECT path FROM folders").len(), 2);
        assert!(on_disk.join("New").is_dir());
        block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn filing_an_event_refuses_a_blank_new_folder_and_keeps_other_names_exact(
        cx: &mut gpui::TestAppContext,
    ) {
        use futures::executor::block_on;

        let (directory, runtime) = library(cx);
        let sql =
            |sql: &str| block_on(runtime.read_rows(sql.into(), vec![]).unwrap().receive()).unwrap();
        sql("INSERT INTO events(id,title,started_at,ended_at) VALUES
             ('legacy','Planning','2026-01-02T10:00:00Z','2026-01-02T11:00:00Z'),
             ('child','Review','2026-01-03T10:00:00Z','2026-01-03T11:00:00Z')");
        let file = |event: &'static str, folder: &'static str| {
            block_on(file_event_note(
                &runtime,
                None,
                event.into(),
                None,
                folder.into(),
                true,
            ))
        };
        for blank in [
            "",
            "  ",
            "\u{3000}",
            "  /",
            " / ",
            " \\ ",
            " /Clients",
            " \\Clients",
            "\u{3000}/Clients",
            " ../Clients",
            "Clients/.. ",
        ] {
            assert!(file("legacy", blank).is_err(), "{blank:?}");
            assert!(sql("SELECT path FROM folders UNION ALL SELECT id FROM sessions").is_empty());
            assert!(!directory.path().join("vault/sessions").exists());
        }

        file("legacy", "Legacy ").unwrap();
        file("child", "Clients/ ").unwrap();
        assert_eq!(
            sql(
                "SELECT group_concat(folder_path, '|' ORDER BY folder_path) AS paths FROM sessions"
            )[0]["paths"],
            "Clients/ |Legacy "
        );
        assert_eq!(
            sql("SELECT group_concat(path, '|' ORDER BY path) AS paths FROM folders")[0]["paths"],
            "Clients|Clients/ |Legacy "
        );
        block_on(runtime.shutdown()).unwrap();
    }

    #[tokio::test]
    async fn calendar_load_resolves_filed_note_by_external_event_identity_scoped_to_calendar() {
        let root = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: root.path().join("external_link.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        runtime
            .submit(|services| async move {
                for sql in [
                    "INSERT INTO calendars(id,tracking_id_calendar,name,enabled,provider,connection_id,deleted_at) VALUES
                        ('cal-sales-old','track-sales-cal','Sales',0,'outlook','outlook-old','2026-11-15T00:00:00Z'),
                        ('cal-sales-new','track-sales-cal','Sales',1,'outlook','outlook-new',NULL)",
                    "INSERT INTO events(id,tracking_id_event,calendar_id,title,started_at,ended_at,provider,deleted_at) VALUES
                        ('evt-old','ext-1','cal-sales-old','Sales Sync','2026-11-16T09:00:00Z','2026-11-16T10:00:00Z','outlook','2026-11-15T00:00:00Z'),
                        ('evt-recreated','ext-1','cal-sales-new','Sales Sync','2026-11-16T09:00:00Z','2026-11-16T10:00:00Z','outlook',NULL)",
                    "INSERT INTO sessions(id,title,event_id,external_event_id,external_provider,folder_path,event_json,created_at) VALUES
                        ('sess-filed','Sales Sync','evt-old','ext-1','outlook','Sales','{\"tracking_id\":\"ext-1\",\"calendar_id\":\"cal-sales-old\"}','2026-11-16T09:00:00Z')",
                    "INSERT INTO calendars(id,tracking_id_calendar,name,enabled,provider,connection_id) VALUES
                        ('cal-g-work','work@gmail.com','Work',1,'google','google-1'),
                        ('cal-g-personal','personal@gmail.com','Personal',1,'google','google-1')",
                    "INSERT INTO events(id,tracking_id_event,calendar_id,title,started_at,ended_at,provider,deleted_at) VALUES
                        ('evt-g-work-old','abcde','cal-g-work','Work Standup','2026-11-16T11:00:00Z','2026-11-16T11:30:00Z','google','2026-11-15T00:00:00Z'),
                        ('evt-g-personal','abcde','cal-g-personal','Dentist','2026-11-16T12:00:00Z','2026-11-16T12:30:00Z','google',NULL)",
                    "INSERT INTO sessions(id,title,event_id,external_event_id,external_provider,folder_path,event_json,created_at) VALUES
                        ('sess-g-work','Work Standup','evt-g-work-old','abcde','google','Work','{\"tracking_id\":\"abcde\",\"calendar_id\":\"cal-g-work\"}','2026-11-16T11:00:00Z'),
                        ('sess-g-work-standalone','Orphan Work Note','evt-g-work-old','abcde','google','','','2026-11-16T11:05:00Z')",
                ] {
                    services
                        .executor
                        .execute(sql.into(), vec![])
                        .await
                        .map_err(failure)?;
                }
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let day = date("2026-11-16");
        let page = load_calendar(&runtime, day, day, CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();

        let sales_item = page
            .items
            .iter()
            .find(|item| !item.note && &*item.id == "evt-recreated")
            .expect("recreated calendar event");
        assert_eq!(sales_item.session, Some(SessionId("sess-filed".into())));
        assert_eq!(&*sales_item.folder, "Sales");

        let personal_item = page
            .items
            .iter()
            .find(|item| !item.note && &*item.id == "evt-g-personal")
            .expect("personal Google event");
        assert_eq!(personal_item.session, None);
        assert_eq!(&*personal_item.folder, "");

        assert!(
            page.items
                .iter()
                .any(|item| item.note && &*item.id == "sess-g-work-standalone")
        );

        let opened_personal = open_event(&runtime, "evt-g-personal".into(), None)
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_ne!(opened_personal, SessionId("sess-g-work".into()));

        runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        "INSERT INTO events(id,tracking_id_event,calendar_id,title,started_at,ended_at,provider) VALUES ('evt-g-work-live','abcde','cal-g-work','Work Standup','2026-11-16T11:00:00Z','2026-11-16T11:30:00Z','google')".into(),
                        vec![],
                    )
                    .await
                    .map_err(failure)?;
                Ok(())
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let after_work_live = load_calendar(&runtime, day, day, CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert!(
            !after_work_live
                .items
                .iter()
                .any(|item| item.note && &*item.id == "sess-g-work-standalone")
        );
        let work_item = after_work_live
            .items
            .iter()
            .find(|item| !item.note && &*item.id == "evt-g-work-live")
            .expect("live work event");
        assert_eq!(work_item.session, Some(SessionId("sess-g-work".into())));
        assert_eq!(&*work_item.folder, "Work");

        runtime.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn calendar_item_query_plan_uses_indexes_without_scanning_library_history() {
        let root = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: root.path().join("query_plan.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let day = date("2026-11-16");
        runtime
            .submit(|services| async move {
                let mut statements = Vec::new();
                for c in 0..25 {
                    statements.push(statement(
                        "INSERT INTO calendars(id,tracking_id_calendar,name,enabled,provider,connection_id) VALUES (?,?,?,1,'google','google-1')".into(),
                        vec![
                            json!(format!("cal-{c}")),
                            json!(format!("track-cal-{c}")),
                            json!(format!("Calendar {c}")),
                        ],
                        None,
                    ));
                    statements.push(statement(
                        "INSERT INTO app_settings(id,value_json) VALUES (?,?)".into(),
                        vec![json!(format!("setting-{c}")), json!("true")],
                        None,
                    ));
                }
                for i in 0..200 {
                    let event_date = if i < 10 {
                        format!("2026-11-16T{:02}:00:00Z", 8 + i)
                    } else {
                        format!("2025-01-{:02}T09:00:00Z", 1 + (i % 28))
                    };
                    statements.push(statement(
                        "INSERT INTO events(id,tracking_id_event,calendar_id,title,started_at,ended_at,provider) VALUES (?,?,?,?,?,?,?)".into(),
                        vec![
                            json!(format!("evt-{i}")),
                            json!(format!("ext-{i}")),
                            json!("cal-1"),
                            json!(format!("Event {i}")),
                            json!(event_date),
                            json!(event_date),
                            json!("google"),
                        ],
                        None,
                    ));
                    statements.push(statement(
                        "INSERT INTO sessions(id,title,event_id,external_event_id,external_provider,folder_path,event_json,created_at) VALUES (?,?,?,?,?,?,?,?)".into(),
                        vec![
                            json!(format!("sess-{i}")),
                            json!(format!("Note {i}")),
                            json!(if i % 2 == 0 { "" } else { "evt-missing" }),
                            json!(if i % 2 == 0 { "" } else { "ext-other" }),
                            json!(if i % 2 == 0 { "" } else { "google" }),
                            json!(""),
                            json!(""),
                            json!(event_date),
                        ],
                        None,
                    ));
                }
                statements.push(statement("ANALYZE".into(), vec![], None));
                transaction(&services.executor, statements).await
            })
            .unwrap()
            .receive()
            .await
            .unwrap();

        let plan_rows = runtime
            .submit(move |services| async move {
                services
                    .executor
                    .execute(
                        format!("EXPLAIN QUERY PLAN {ITEM_QUERY}"),
                        query_bounds(day, day).to_vec(),
                    )
                    .await
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let details: Vec<String> = plan_rows
            .iter()
            .filter_map(|row| row["detail"].as_str().map(str::to_owned))
            .collect();
        for forbidden in [
            "SCAN events",
            "SCAN e ",
            "SCAN sessions",
            "SCAN s ",
            "SCAN calendars",
            "SCAN c ",
            "SCAN linked_cal",
            "SCAN app_settings",
            "SCAN a ",
        ] {
            assert!(
                details.iter().all(|line| !line.contains(forbidden)),
                "unexpected full table scan ({forbidden}) in query plan:\n{}",
                details.join("\n")
            );
        }
        for required in [
            "MATERIALIZE visible_events",
            "idx_events_started_at",
            "idx_sessions_event_id",
            "idx_sessions_external_event",
            "idx_sessions_created_at",
            "sqlite_autoindex_events_1",
            "idx_events_provider_tracking_id",
        ] {
            assert!(
                details.iter().any(|line| line.contains(required)),
                "expected {required} in plan:\n{}",
                details.join("\n")
            );
        }

        let page = load_calendar(&runtime, day, day, CancellationToken::new())
            .unwrap()
            .receive()
            .await
            .unwrap();
        assert_eq!(page.items.iter().filter(|item| !item.note).count(), 10);
        assert_eq!(page.items.iter().filter(|item| item.note).count(), 10);
        runtime.shutdown().await.unwrap();
    }

    #[test]
    fn overflowing_days_reserve_a_row_for_more() {
        assert_eq!(visible_count(3, 15., None), 3);
        assert_eq!(visible_count(3, 15., Some(49.)), 3);
        assert_eq!(visible_count(4, 15., Some(49.)), 2);
        assert_eq!(visible_count(5, 15., Some(10.)), 1);
        assert_eq!(visible_count(0, 15., Some(10.)), 0);
    }

    #[test]
    fn calendar_view_renders_weekday_headers_and_localized_today_button() {
        use gpui::Role;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("calendar_i18n.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let open_calendar = |width: f32, locale: &'static str| {
            let view_runtime = runtime.clone();
            crate::ui::a11y::TestA11yWindow::open(
                gpui::size(px(width), px(600.)),
                move |cx| cx.set_global(crate::i18n::LocaleState::new(locale)),
                move |_, cx| {
                    let sync = cx.new(|_| super::super::calendar_accounts::CalendarSync::new());
                    CalendarView::new(view_runtime, sync, cx)
                },
            )
        };

        let month_window = open_calendar(900., "en");
        let en_tree = month_window.draw_tree();
        assert_eq!(
            en_tree.find(Role::Button, "Today").effective_language(),
            Some("en")
        );
        let weekday_labels = |tree: &crate::ui::a11y::test_tree::Tree| {
            tree.root()
                .items(Role::Label)
                .into_iter()
                .filter_map(|node| node.value().map(str::to_owned))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            weekday_labels(&en_tree),
            ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"]
        );

        month_window.update_view(|view, _, cx| {
            view.set_week_start(1, cx);
            cx.notify();
        });
        month_window.set_locale("ko");
        let ko_tree = month_window.draw_tree();
        assert_eq!(
            ko_tree.find(Role::Button, "오늘").effective_language(),
            Some("ko")
        );
        assert!(ko_tree.try_find(Role::Button, "Today").is_none());
        assert_eq!(
            weekday_labels(&ko_tree),
            ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"]
        );
        for label in ko_tree.root().items(Role::Label) {
            assert_eq!(label.effective_language(), Some("en"));
        }

        month_window.set_locale("es");
        let es_tree = month_window.draw_tree();
        assert_eq!(
            es_tree.find(Role::Button, "Hoy").effective_language(),
            Some("es")
        );

        let compact_window = open_calendar(320., "es");
        let _ = compact_window.draw_tree();
        let compact_tree = compact_window.draw_tree();
        assert_eq!(
            compact_tree.find(Role::Button, "Hoy").effective_language(),
            Some("es")
        );
        let compact_weekdays = weekday_labels(&compact_tree);
        assert!(compact_weekdays.len() > 7, "{compact_weekdays:?}");
        assert!(
            compact_weekdays
                .iter()
                .all(|label| WEEKDAYS.contains(&label.as_str()))
        );

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn narrow_calendars_keep_the_month_and_its_navigation_in_view() {
        use gpui::Role;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let view_runtime = runtime.clone();
        let window = crate::ui::a11y::TestA11yWindow::open(
            gpui::size(px(218.), px(600.)),
            |cx| cx.set_global(crate::i18n::LocaleState::new("fr")),
            move |_, cx| {
                let sync = cx.new(|_| super::super::calendar_accounts::CalendarSync::new());
                CalendarView::new(view_runtime, sync, cx)
            },
        );
        let mut next = Vec::new();
        for (month, title) in [(5, "May 2026"), (9, "September 2026")] {
            window.update_view(|view, _, cx| {
                view.compact_start = NaiveDate::from_ymd_opt(2026, month, 10).unwrap();
                view.compact_recentre = true;
                cx.notify();
            });
            let tree = window.draw_tree();
            let bounds = [
                (Role::Heading, title),
                (Role::Button, "Actualiser les calendriers"),
                (Role::Button, "Previous"),
                (Role::Button, "Aujourd'hui"),
                (Role::Button, "Next"),
            ]
            .map(|(role, name)| tree.find(role, name).raw().bounds().unwrap());
            for bounds in bounds {
                assert!(bounds.x0 >= 12. && bounds.x1 <= 206., "{title}: {bounds:?}");
            }
            next.push(bounds[4]);
        }
        assert_eq!(next[0], next[1]);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn recurring_event_popover_sets_changes_clears_and_falls_back_when_template_deleted() {
        use gpui::Role;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("calendar_series_template.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let sql = |query: &'static str, params: Vec<Value>| {
            let runtime = runtime.clone();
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
            .unwrap()
        };

        let today = Clock {
            use_24_hour_time: false,
            timezone: Some(chrono_tz::UTC),
        }
        .today();
        let start = format!("{today}T10:00:00Z");
        let end = format!("{today}T10:30:00Z");
        let single_start = format!("{today}T11:00:00Z");
        let single_end = format!("{today}T11:30:00Z");

        sql(
            "INSERT INTO templates (id,title,description,pinned,icon_json,sections_json) VALUES
             ('tpl-standup','Standup','Daily sync',1,'','[]'),
             ('tpl-retro','Retro','Sprint retro',0,'','[]')",
            vec![],
        );
        sql(
            "INSERT INTO events (id,tracking_id_event,calendar_id,title,started_at,ended_at,recurrence_series_id) VALUES
             ('ev-rec','t-rec','cal','Weekly Sync',?,?,'weekly-sync'),
             ('ev-one','t-one','cal','One-Off Chat',?,?,'')",
            vec![json!(start), json!(end), json!(single_start), json!(single_end)],
        );

        let view_runtime = runtime.clone();
        let window = crate::ui::a11y::TestA11yWindow::open(
            gpui::size(px(900.), px(600.)),
            |cx| cx.set_global(crate::i18n::LocaleState::new("en")),
            move |_, cx| {
                let sync = cx.new(|_| super::super::calendar_accounts::CalendarSync::new());
                let mut view = CalendarView::new(view_runtime, sync, cx);
                view.set_clock(
                    Clock {
                        use_24_hour_time: false,
                        timezone: Some(chrono_tz::UTC),
                    },
                    cx,
                );
                view.load(cx);
                view
            },
        );

        let settle = |ready: &dyn Fn(&CalendarView) -> bool| {
            for _ in 0..400 {
                window.platform.dispatcher.run_until_parked();
                if window.update_view(|view, _, _| ready(view)) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            panic!(
                "calendar view did not settle: message={:?} page={:?} panel={:?} saving={} rules={:?}",
                window.update_view(|view, _, _| view.message.clone()),
                window.update_view(|view, _, _| view.page.is_some()),
                window.update_view(|view, _, _| view.panel),
                window.update_view(|view, _, _| view.saving_template),
                window.update_view(|view, _, _| view.rules().templates.clone()),
            );
        };

        settle(&|view| view.page.is_some());

        window.update_view(|view, window, cx| {
            view.toggle_popover(Popover::Item(today, "ev-one".into()), window, cx);
        });
        let single_tree = window.draw_tree();
        assert!(
            single_tree
                .try_find(Role::Button, "Default template: Default (Auto)")
                .is_none()
        );

        window.update_view(|view, window, cx| {
            view.dismiss_popover(cx);
            view.dismissed = None;
            view.toggle_popover(Popover::Item(today, "ev-rec".into()), window, cx);
        });
        let tree = window.draw_tree();
        let template_btn = tree.find(Role::Button, "Default template: Default (Auto)");
        window.press(template_btn.id);

        let picker_tree = window.draw_tree();
        let standup = picker_tree.find(Role::MenuItemCheckBox, "Standup");
        window.press(standup.id);
        settle(&|view| {
            !view.saving_template
                && view
                    .rules()
                    .template("weekly-sync")
                    .is_some_and(|id| &**id == "tpl-standup")
        });
        let after_set = window.draw_tree();
        let set_btn = after_set.find(Role::Button, "Default template: Standup");

        window.press(set_btn.id);
        let picker_tree = window.draw_tree();
        let retro = picker_tree.find(Role::MenuItemCheckBox, "Retro");
        window.press(retro.id);
        settle(&|view| {
            !view.saving_template
                && view
                    .rules()
                    .template("weekly-sync")
                    .is_some_and(|id| &**id == "tpl-retro")
        });
        let after_change = window.draw_tree();
        let retro_btn = after_change.find(Role::Button, "Default template: Retro");

        window.press(retro_btn.id);
        let picker_tree = window.draw_tree();
        let default_auto = picker_tree.find(Role::MenuItemCheckBox, "Default (Auto)");
        window.press(default_auto.id);
        settle(&|view| !view.saving_template && view.rules().template("weekly-sync").is_none());
        let after_clear = window.draw_tree();
        let cleared_btn = after_clear.find(Role::Button, "Default template: Default (Auto)");

        window.press(cleared_btn.id);
        let picker_tree = window.draw_tree();
        let retro = picker_tree.find(Role::MenuItemCheckBox, "Retro");
        window.press(retro.id);
        settle(&|view| {
            !view.saving_template
                && view
                    .rules()
                    .template("weekly-sync")
                    .is_some_and(|id| &**id == "tpl-retro")
        });
        sql("DELETE FROM templates WHERE id = 'tpl-retro'", vec![]);
        window.update_view(|view, _, cx| view.load(cx));
        settle(&|view| {
            view.templates()
                .templates
                .iter()
                .all(|template| template.id.as_ref() != "tpl-retro")
        });
        let after_delete = window.draw_tree();
        after_delete.find(Role::Button, "Default template: Default (Auto)");

        window.update_view(|view, _, _| view.suspend());
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }
}
