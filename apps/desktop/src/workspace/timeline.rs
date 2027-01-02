use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use anlg_fs_sync_core::normalize_folder_path;
use chrono::{
    DateTime, Datelike, FixedOffset, Local, NaiveDate, NaiveDateTime, TimeDelta, TimeZone, Utc,
};
use chrono_tz::Tz;
use desktop_runtime::{
    CancellationToken, QueryWatch, Reply, Result, RuntimeHandle, Services, SessionId,
    SessionSummary,
};
use futures::TryStreamExt;
use serde_json::Value;

use super::mutations::failure;

pub(super) const UPCOMING_DAYS: u64 = 4;
const WINDOW_PAGE: usize = 200;
const LATER_PAGE: usize = 20;

macro_rules! event_filter {
    () => {
        "e.deleted_at IS NULL
        AND COALESCE(CASE WHEN json_valid(e.attendance_json) THEN json_extract(e.attendance_json,'$.self_status') END,'')
            NOT IN ('pending','tentative','declined')
        AND NOT EXISTS(
            SELECT 1 FROM app_settings a,
                json_each(CASE WHEN json_valid(a.value_json) AND json_type(a.value_json) = 'array' THEN a.value_json ELSE '[]' END) ignored
            WHERE e.tracking_id_event <> '' AND ignored.type = 'object' AND (
                (a.id = 'ignored_events' AND json_extract(ignored.value,'$.tracking_id') = e.tracking_id_event)
                OR (a.id = 'ignored_recurring_series' AND e.recurrence_series_id <> ''
                    AND json_extract(ignored.value,'$.id') = e.recurrence_series_id)))"
    };
}

macro_rules! has_note {
    () => {
        concat!(
            "(EXISTS(SELECT 1 FROM sessions s LEFT JOIN events linked ON linked.id = s.event_id
        WHERE s.deleted_at IS NULL AND (s.event_id = e.id
        OR (e.tracking_id_event <> '' AND s.external_event_id = '' AND CASE WHEN json_valid(s.event_json)
            THEN json_extract(s.event_json,'$.tracking_id') = e.tracking_id_event
                AND COALESCE(NULLIF(linked.calendar_id,''),
                    NULLIF(json_extract(s.event_json,'$.calendar_id'),''),
                    e.calendar_id) = e.calendar_id END)))
    OR EXISTS(SELECT 1 ",
            super::calendar::note_by_identity!(),
            "))"
        )
    };
}

macro_rules! event_query {
    ($range:literal) => {
        concat!(
            "SELECT EXISTS(SELECT 1 FROM calendars WHERE enabled = 1 AND deleted_at IS NULL) AS connected,
        e.* FROM (SELECT 1) LEFT JOIN (
    SELECT e.id, CAST(substr(e.title,1,4096) AS BLOB) AS title, e.started_at, e.ended_at, e.is_all_day,
        e.tracking_id_event AS tracking, e.recurrence_series_id AS series,
        COALESCE(c.color,'') AS color, trim(e.meeting_link) <> '' AS has_link
    FROM events e LEFT JOIN calendars c ON c.id = e.calendar_id AND c.deleted_at IS NULL WHERE ",
            event_filter!(),
            " AND NOT ",
            has_note!(),
            "
    AND CASE WHEN e.is_all_day = 1
        THEN max(COALESCE(date(substr(e.ended_at,1,19),'-1 second'),''),
            date(substr(e.started_at,1,10))) >= ?1
        ELSE julianday(COALESCE(NULLIF(e.ended_at,''), e.started_at)) > julianday('now') END ",
            $range,
            ") e ON 1
    ORDER BY e.started_at, e.id"
        )
    };
}

const EVENT_QUERY: &str = event_query!(
    "AND julianday(CASE WHEN e.is_all_day = 1 THEN substr(e.started_at,1,10) ELSE e.started_at END) < julianday(?2)
    AND (e.started_at, e.id) > (?3, ?4)
    ORDER BY e.started_at, e.id LIMIT ?5"
);

const LATER_QUERY: &str = event_query!(
    "AND julianday(CASE WHEN e.is_all_day = 1 THEN substr(e.started_at,1,10) ELSE e.started_at END) >= julianday(?2)
    AND (e.started_at, e.id) > (?3, ?4)
    ORDER BY e.started_at, e.id LIMIT ?5"
);

pub const MENU_BAR_QUERY: &str = concat!(
    "SELECT e.id, CAST(substr(e.title,1,4096) AS BLOB) AS title, e.started_at, e.ended_at,
        e.is_all_day, trim(e.meeting_link) <> '' AS has_link, ",
    has_note!(),
    " AS noted
    FROM events e LEFT JOIN calendars c ON c.id = e.calendar_id AND c.deleted_at IS NULL
    WHERE e.deleted_at IS NULL AND (noted OR (",
    event_filter!(),
    "))
    AND julianday(COALESCE(NULLIF(e.ended_at,''), e.started_at)) > julianday('now')
    AND julianday(e.started_at) < julianday('now','+7 days')
    ORDER BY e.started_at, e.id LIMIT 200"
);

#[derive(Clone, Debug, PartialEq)]
pub struct TimelineEvent {
    pub id: Arc<str>,
    pub title: Arc<str>,
    pub start: DateTime<Utc>,
    pub end: Option<DateTime<Utc>>,
    pub all_day: bool,
    pub tracking: Arc<str>,
    pub series: Arc<str>,
    pub color: Arc<str>,
    pub meeting: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct EventWindow {
    pub events: Arc<[TimelineEvent]>,
    pub spare: usize,
    pub connected: bool,
}

pub fn load_events(
    runtime: &RuntimeHandle,
    cancel: CancellationToken,
    (today, end): (NaiveDate, DateTime<Utc>),
) -> Result<Reply<EventWindow>> {
    runtime.read(cancel, move |services| async move {
        let now = Utc::now();
        let horizon = now + TimeDelta::days(5);
        let day_before = (horizon - TimeDelta::days(1)).to_rfc3339();
        let bounds = [today.to_string(), horizon.to_rfc3339()].map(Value::from);
        let lasting = |event: &TimelineEvent| {
            event.all_day || event.end.max(Some(event.start)) > Some(now + TimeDelta::hours(1))
        };
        let last = today + chrono::Days::new(UPCOMING_DAYS);
        let soon = |event: &TimelineEvent| {
            if event.all_day {
                event.start.date_naive() < last
            } else {
                event.start < end
            }
        };
        let mut events: Vec<TimelineEvent> = Vec::new();
        let mut next: [Option<TimelineEvent>; 2] = [None, None];
        let mut brief: Vec<TimelineEvent> = Vec::new();
        let mut window = true;
        let mut filled = false;
        let mut connected = true;
        let mut meeting: Option<DateTime<Utc>> = None;
        for (query, limit, start) in [
            (EVENT_QUERY, WINDOW_PAGE, ""),
            (LATER_QUERY, LATER_PAGE, &day_before),
        ] {
            if !connected || meeting.is_some() {
                break;
            }
            let mut after = Some([Value::from(start), Value::from("")]);
            while let Some(cursor) = after.take() {
                let mut params = bounds.to_vec();
                params.extend(cursor);
                params.push(limit.into());
                let (rows, page) = read_events(&services, query, params).await?;
                connected = rows
                    .first()
                    .is_some_and(|row| row["connected"].as_i64() == Some(1));
                let meetings = page
                    .iter()
                    .filter(|event| event.meeting && !event.all_day && lasting(event));
                meeting = meeting
                    .into_iter()
                    .chain(meetings.map(|event| event.start))
                    .min();
                let found = meeting.is_some_and(|meeting| {
                    page.last()
                        .is_some_and(|event| event.start > meeting + TimeDelta::days(2))
                });
                if connected && !found {
                    after = rows
                        .get(limit - 1)
                        .map(|last| [last["started_at"].clone(), last["id"].clone()]);
                }
                for event in page {
                    let next = &mut next[usize::from(event.all_day)];
                    if window || event.meeting {
                        events.push(event);
                    } else if !lasting(&event) {
                        brief.push(event);
                    } else if next
                        .as_ref()
                        .is_none_or(|next| (event.start, &event.title) < (next.start, &next.title))
                    {
                        *next = Some(event);
                    }
                }
                if window {
                    filled = events.iter().any(|event| lasting(event) && soon(event));
                    window = false;
                }
            }
        }
        let next = next.into_iter().flatten();
        if filled {
            brief.extend(next.filter(soon));
        } else {
            events.extend(next);
        }
        let spare = brief.len();
        events.extend(brief);
        Ok(EventWindow {
            connected,
            spare,
            events: events.into(),
        })
    })
}

async fn read_events(
    services: &Services,
    sql: &str,
    params: Vec<Value>,
) -> Result<(Vec<Value>, Vec<TimelineEvent>)> {
    let rows = services
        .executor
        .execute_for_display(sql.into(), params, "title")
        .await
        .map_err(failure)?;
    let mut events: Vec<_> = rows.iter().filter_map(event_row).collect();
    let unknown = events.iter().filter(|event| !event.meeting);
    let unknown = unknown.map(|event| &*event.id).collect();
    let meetings = with_attendees(services.db.pool(), unknown).await?;
    for event in &mut events {
        event.meeting |= meetings.contains(&*event.id);
    }
    Ok((rows, events))
}

async fn with_attendees(pool: &sqlx::SqlitePool, ids: Vec<&str>) -> Result<HashSet<String>> {
    let mut people = sqlx::query_as::<_, (String, Vec<u8>)>(
        "SELECT id, CAST(participants_json AS BLOB) FROM events
         WHERE typeof(participants_json) = 'text' AND id IN (SELECT value FROM json_each(?))",
    )
    .bind(Value::from(ids).to_string())
    .fetch(pool);
    let mut meetings = HashSet::new();
    while let Some((id, people)) = people.try_next().await.map_err(failure)? {
        if std::str::from_utf8(&people).map_or(
            true,
            crate::meeting::schedule::brief_schedule::has_other_attendees,
        ) {
            meetings.insert(id);
        }
    }
    Ok(meetings)
}

pub fn watch_events(runtime: &RuntimeHandle) -> Result<Reply<QueryWatch>> {
    runtime.watch_changes(super::calendar::ITEM_CHANGES.into(), vec![])
}

fn event_row(row: &Value) -> Option<TimelineEvent> {
    let text = |key: &str| row.get(key).and_then(Value::as_str).unwrap_or_default();
    let all_day = row.get("is_all_day").and_then(Value::as_i64) == Some(1);
    let (start, end) = if all_day {
        let (start, end) = all_day_span(text("started_at"), text("ended_at"))?;
        (start, Some(end))
    } else {
        (
            parse_time(text("started_at"))?,
            parse_time(text("ended_at")),
        )
    };
    Some(TimelineEvent {
        id: text("id").into(),
        title: text("title").into(),
        start,
        end,
        all_day,
        tracking: text("tracking").into(),
        series: text("series").into(),
        color: text("color").into(),
        meeting: row["has_link"].as_i64() == Some(1),
    })
}

pub(crate) async fn read_links_and_people(
    pool: &sqlx::SqlitePool,
    rows: &mut Vec<Value>,
    meetings_only: bool,
) -> Result<()> {
    let ids: Vec<_> = rows.iter().map(|row| row["id"].clone()).collect();
    let mut details = sqlx::query_as::<_, (String, Vec<u8>, Option<Vec<u8>>)>(
        "SELECT id, CASE typeof(meeting_link) WHEN 'text' THEN CAST(meeting_link AS BLOB) ELSE x'' END,
            CASE WHEN ?2 AND trim(meeting_link) = '' AND typeof(participants_json) = 'text'
                THEN CAST(participants_json AS BLOB) END
         FROM events WHERE id IN (SELECT value FROM json_each(?1))",
    )
    .bind(Value::from(ids).to_string())
    .bind(meetings_only)
    .fetch(pool);
    let mut found = HashMap::new();
    while let Some((id, link, people)) = details.try_next().await.map_err(failure)? {
        let others = people.is_some_and(|people| {
            std::str::from_utf8(&people).map_or(
                true,
                crate::meeting::schedule::brief_schedule::has_other_attendees,
            )
        });
        found.insert(id, (String::from_utf8(link).ok(), others));
    }
    rows.retain_mut(|row| {
        let Some((link, others)) = row["id"].as_str().and_then(|id| found.remove(id)) else {
            return false;
        };
        row["meeting_link"] = link.into();
        !meetings_only || row["noted"] == 1 || row["has_link"] == 1 || others
    });
    Ok(())
}

pub fn event_menu_labels_for(recurring: bool, locale: &str) -> Vec<String> {
    if recurring {
        vec![
            crate::i18n::t_for(locale, "Delete This Event").into_owned(),
            crate::i18n::t_for(locale, "Delete All Recurring Events").into_owned(),
        ]
    } else {
        vec![crate::i18n::t_for(locale, "Delete Event").into_owned()]
    }
}

pub fn ignore(
    runtime: &RuntimeHandle,
    kind: anlg_db_app::IgnoredCalendarItemKind,
    id: Arc<str>,
) -> Result<Reply<()>> {
    runtime.submit(move |services| async move {
        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        anlg_db_app::update_ignored_calendar_item(services.db.pool(), kind, &id, true, &now)
            .await
            .map_err(failure)
    })
}

pub fn parse_time(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|date| date.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            NaiveDate::parse_from_str(value, "%Y-%m-%d")
                .ok()
                .map(|date| date.and_hms_opt(0, 0, 0).unwrap().and_utc())
        })
}

fn all_day_span(start: &str, end: &str) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let first = NaiveDate::parse_from_str(start.trim().get(..10)?, "%Y-%m-%d").ok()?;
    let end = end.trim();
    let written = DateTime::parse_from_rfc3339(end)
        .map(|end| end.naive_local())
        .ok()
        .or_else(|| NaiveDateTime::parse_from_str(end, "%Y-%m-%dT%H:%M:%S").ok())
        .or_else(|| {
            NaiveDate::parse_from_str(end, "%Y-%m-%d")
                .ok()
                .and_then(|end| end.and_hms_opt(0, 0, 0))
        });
    let last = written.map_or(first, |end| (end - TimeDelta::seconds(1)).date());
    let midnight = |day: NaiveDate| day.and_hms_opt(0, 0, 0).map(|day| day.and_utc());
    Some((
        midnight(first)?,
        midnight(last.max(first) + chrono::Days::new(1))?,
    ))
}

pub fn local_time(date: DateTime<Utc>, timezone: Option<Tz>) -> DateTime<FixedOffset> {
    match timezone {
        Some(timezone) => date.with_timezone(&timezone).fixed_offset(),
        None => date.with_timezone(&Local).fixed_offset(),
    }
}

pub fn folder_label(path: &str) -> String {
    let normalized = normalize_folder_path(path.trim()).unwrap_or_default();
    if normalized.encode_utf16().count() > 200
        || normalized
            .split('/')
            .any(|segment| segment.encode_utf16().count() > 80)
    {
        String::new()
    } else {
        normalized
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Precision {
    Time,
    Date,
}

#[cfg(test)]
pub fn bucket(date: NaiveDate, today: NaiveDate) -> (String, Precision) {
    let (label, _, precision) = bucket_for_locale(date, today, crate::i18n::SOURCE_LOCALE);
    (label, precision)
}

fn bucket_for_locale(
    date: NaiveDate,
    today: NaiveDate,
    locale: &str,
) -> (String, &'static str, Precision) {
    let days = date.signed_duration_since(today).num_days();
    let (label, resolved_locale) = match days {
        0 => {
            let text = crate::i18n::t_resolved_for(locale, "Today");
            (text.text.to_owned(), text.locale)
        }
        -1 => {
            let text = crate::i18n::t_resolved_for(locale, "Yesterday");
            (text.text.to_owned(), text.locale)
        }
        1 => {
            let text = crate::i18n::t_resolved_for(locale, "Tomorrow");
            (text.text.to_owned(), text.locale)
        }
        -6..=-2 => {
            let abs_days = (-days).to_string();
            crate::i18n::tf_resolved_for(
                locale,
                "{absDays} days ago",
                &[("absDays", abs_days.as_str())],
            )
        }
        2..=6 => {
            let abs_days = days.to_string();
            crate::i18n::tf_resolved_for(
                locale,
                "in {absDays} days",
                &[("absDays", abs_days.as_str())],
            )
        }
        -27..=27 => {
            let weeks = (days.unsigned_abs() + 3) / 7;
            let weeks_str = weeks.to_string();
            let (label, resolved_locale) = match (days < 0, weeks) {
                (true, 1) => {
                    let text = crate::i18n::t_resolved_for(locale, "a week ago");
                    (text.text.to_owned(), text.locale)
                }
                (true, _) => crate::i18n::tf_resolved_for(
                    locale,
                    "{weeks} weeks ago",
                    &[("weeks", weeks_str.as_str())],
                ),
                (false, 1) => {
                    let text = crate::i18n::t_resolved_for(locale, "next week");
                    (text.text.to_owned(), text.locale)
                }
                (false, _) => crate::i18n::tf_resolved_for(
                    locale,
                    "in {weeks} weeks",
                    &[("weeks", weeks_str.as_str())],
                ),
            };
            return (label, resolved_locale, Precision::Date);
        }
        _ => {
            let months = ((date.year() - today.year()) * 12 + date.month() as i32
                - today.month() as i32)
                .unsigned_abs()
                .max(1);
            let months_str = months.to_string();
            let (label, resolved_locale) = match (days < 0, months) {
                (true, 1) => {
                    let text = crate::i18n::t_resolved_for(locale, "a month ago");
                    (text.text.to_owned(), text.locale)
                }
                (true, _) => crate::i18n::tf_resolved_for(
                    locale,
                    "{months} months ago",
                    &[("months", months_str.as_str())],
                ),
                (false, 1) => {
                    let text = crate::i18n::t_resolved_for(locale, "next month");
                    (text.text.to_owned(), text.locale)
                }
                (false, _) => crate::i18n::tf_resolved_for(
                    locale,
                    "in {months} months",
                    &[("months", months_str.as_str())],
                ),
            };
            return (label, resolved_locale, Precision::Date);
        }
    };
    (label, resolved_locale, Precision::Time)
}

pub fn timestamp(
    date: DateTime<FixedOffset>,
    precision: Precision,
    current_year: i32,
    use_24_hour_time: bool,
) -> String {
    let time = date
        .format(if use_24_hour_time {
            "%H:%M"
        } else {
            "%-I:%M %p"
        })
        .to_string();
    if precision == Precision::Time {
        return time;
    }
    format!("{}, {time}", day_label(date.date_naive(), current_year))
}

pub fn item_time(
    item: &Item,
    all_day: bool,
    timezone: Option<Tz>,
    current_year: i32,
    use_24_hour_time: bool,
) -> String {
    let Some(start) = item.start else {
        return String::new();
    };
    match (all_day, item.precision) {
        (false, precision) => timestamp(
            local_time(start, timezone),
            precision,
            current_year,
            use_24_hour_time,
        ),
        (true, Precision::Time) => String::new(),
        (true, Precision::Date) => day_label(start.date_naive(), current_year),
    }
}

fn day_label(day: NaiveDate, current_year: i32) -> String {
    day.format(if day.year() == current_year {
        "%b %-d"
    } else {
        "%b %-d, %Y"
    })
    .to_string()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Session(usize),
    Event(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Item {
    pub source: Source,
    pub start: Option<DateTime<Utc>>,
    pub end: Option<DateTime<Utc>>,
    pub precision: Precision,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Row {
    Section {
        label: Arc<str>,
        locale: &'static str,
    },
    Upcoming,
    Heading {
        label: Arc<str>,
        locale: Option<&'static str>,
    },
    Item {
        item: usize,
    },
}

impl Row {
    fn label(&self) -> Option<&Arc<str>> {
        match self {
            Row::Section { label, .. } | Row::Heading { label, .. } => Some(label),
            Row::Upcoming | Row::Item { .. } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct UpcomingDay {
    pub date: NaiveDate,
    pub items: Vec<usize>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Timeline {
    pub rows: Vec<Row>,
    pub items: Vec<Item>,
    pub upcoming: Option<Vec<UpcomingDay>>,
    pub now: Option<DateTime<Utc>>,
}

impl Timeline {
    pub fn order(&self) -> impl Iterator<Item = usize> + '_ {
        let upcoming = self.upcoming.iter().flatten();
        upcoming
            .flat_map(|day| day.items.iter().copied())
            .chain(self.rows.iter().filter_map(|row| match row {
                Row::Item { item } => Some(*item),
                _ => None,
            }))
    }

    pub fn label_for(&self, row: usize) -> Option<(usize, &Arc<str>)> {
        self.rows
            .get(..=row.min(self.rows.len().checked_sub(1)?))?
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, row)| row.label().map(|label| (index, label)))
    }

    pub fn next_refresh(&self) -> Duration {
        let Some(now) = self.now else {
            return Duration::from_secs(60);
        };
        let now_ms = now.timestamp_millis();
        let mut next = now_ms - now_ms.rem_euclid(60_000) + 60_000 + 100;
        for item in &self.items {
            let Some(start) = item.start.map(|start| start.timestamp_millis()) else {
                continue;
            };
            let end = item.end.map(|end| end.timestamp_millis() + 1);
            for deadline in std::iter::once(start).chain(end) {
                if deadline > now_ms && deadline < next {
                    next = deadline;
                }
            }
        }
        Duration::from_millis((next - now_ms).max(1) as u64)
    }
}

struct Bucket {
    label: Arc<str>,
    locale: Option<&'static str>,
    items: Vec<usize>,
}

pub struct SessionActivity<'a> {
    pub title: &'a str,
    pub created_at: &'a str,
    pub event_start: &'a str,
    pub event_end: &'a str,
    pub has_event: bool,
    pub has_content: bool,
}

pub fn is_empty_past_session_fields(
    activity: SessionActivity<'_>,
    now: DateTime<Utc>,
    locale: &str,
) -> bool {
    if !is_untouched(&activity, locale) {
        return false;
    }
    let start = if activity.event_start.is_empty() {
        parse_time(activity.created_at)
    } else {
        parse_time(activity.event_start)
    };
    let end = parse_time(activity.event_end).filter(|_| !activity.event_start.is_empty());
    end.or(start).is_some_and(|until| until <= now)
}

fn is_untouched(activity: &SessionActivity<'_>, locale: &str) -> bool {
    if activity.has_content {
        return false;
    }
    let title = activity.title.trim();
    activity.has_event
        || title.is_empty()
        || title.eq_ignore_ascii_case("untitled note")
        || title.eq_ignore_ascii_case("untitled")
        || title == crate::i18n::t_for(locale, "Untitled Note")
}

fn activity(session: &SessionSummary) -> SessionActivity<'_> {
    SessionActivity {
        title: &session.title,
        created_at: &session.created_at,
        event_start: &session.event_start,
        event_end: &session.event_end,
        has_event: session.has_event,
        has_content: session.has_content,
    }
}

#[cfg(test)]
pub fn build(
    sessions: &[SessionSummary],
    events: &EventWindow,
    now: DateTime<Utc>,
    timezone: Option<Tz>,
) -> Timeline {
    build_for_locale(
        sessions,
        events,
        now,
        timezone,
        crate::i18n::SOURCE_LOCALE,
        false,
        |_| false,
    )
}

pub fn build_for_locale(
    sessions: &[SessionSummary],
    events: &EventWindow,
    now: DateTime<Utc>,
    timezone: Option<Tz>,
    locale: &str,
    meetings_only: bool,
    keep_empty: impl Fn(&SessionId) -> bool,
) -> Timeline {
    let (today, upper) = upcoming_range(now, timezone);
    let last = today + chrono::Days::new(UPCOMING_DAYS);
    let ahead = |item: &Item, all_day: bool| {
        if all_day {
            item.end.is_some_and(|end| end.date_naive() > today)
        } else {
            item.start.is_some_and(|start| start > now) || item.end.is_some_and(|end| end > now)
        }
    };
    let soon = |item: &Item, all_day: bool| {
        item.start.is_some_and(|start| {
            if all_day {
                start.date_naive() < last
            } else {
                start < upper
            }
        })
    };
    let mut items = Vec::new();
    let mut upcoming = Vec::new();
    let mut later = Vec::new();
    let mut spare = Vec::new();
    let mut past = Vec::new();
    for (index, session) in sessions.iter().enumerate() {
        let all_day = session.event_all_day;
        let span = all_day
            .then(|| all_day_span(&session.event_start, &session.event_end))
            .flatten();
        let (start, end) = match span {
            Some((start, end)) => (Some(start), Some(end)),
            None => (
                parse_time(session.starts_at()),
                parse_time(&session.event_end).filter(|_| !session.event_start.is_empty()),
            ),
        };
        let item = Item {
            source: Source::Session(index),
            start,
            end,
            precision: Precision::Date,
        };
        let empty_past = match span {
            Some(_) => !ahead(&item, true) && is_untouched(&activity(session), locale),
            None => is_empty_past_session_fields(activity(session), now, locale),
        };
        if empty_past && !keep_empty(&session.id) {
            continue;
        }
        if !ahead(&item, all_day) {
            past.push(items.len());
        } else if soon(&item, all_day) {
            upcoming.push(items.len());
        } else {
            later.push(item);
            continue;
        }
        items.push(item);
    }
    for (index, event) in events.events.iter().enumerate() {
        let item = Item {
            source: Source::Event(index),
            start: Some(event.start),
            end: event.end,
            precision: Precision::Time,
        };
        if (meetings_only && !event.meeting) || !ahead(&item, event.all_day) {
            continue;
        }
        if !soon(&item, event.all_day) {
            later.push(item);
        } else if index < events.events.len() - events.spare {
            upcoming.push(items.len());
            items.push(item);
        } else {
            spare.push(item);
        }
    }
    let title = |item: &Item| -> &str {
        match item.source {
            Source::Session(index) => &sessions[index].title,
            Source::Event(index) => &events.events[index].title,
        }
    };
    let all_day = |item: &Item| match item.source {
        Source::Event(index) => events.events[index].all_day,
        Source::Session(index) => sessions[index].event_all_day,
    };
    let date = |item: &Item, start: DateTime<Utc>| {
        if all_day(item) {
            start.date_naive()
        } else {
            local_time(start, timezone).date_naive()
        }
    };

    let day = |item: &Item| {
        item.start
            .map_or(today, |start| date(item, start).max(today))
    };
    let leads = |item: &Item| item.start.is_some_and(|start| start <= now) && !all_day(item);
    let order = |left: &Item, right: &Item| {
        day(left)
            .cmp(&day(right))
            .then_with(|| leads(right).cmp(&leads(left)))
            .then_with(|| left.start.cmp(&right.start))
            .then_with(|| title(left).cmp(title(right)))
    };
    upcoming.sort_by(|&left, &right| order(&items[left], &items[right]));
    if let Some(next) = spare.into_iter().min_by(order)
        && upcoming
            .first()
            .is_none_or(|&first| order(&next, &items[first]).is_lt())
    {
        upcoming.insert(0, items.len());
        items.push(next);
    }
    if events.connected
        && upcoming.is_empty()
        && let Some(next) = later.into_iter().min_by(order)
    {
        upcoming.push(items.len());
        items.push(next);
    }
    let mut days: Vec<UpcomingDay> = Vec::new();
    for index in upcoming {
        let date = day(&items[index]);
        match days.last_mut() {
            Some(last) if last.date == date => last.items.push(index),
            _ => days.push(UpcomingDay {
                date,
                items: vec![index],
            }),
        }
    }

    past.sort_by(|&left, &right| {
        let (left, right) = (&items[left], &items[right]);
        let on = |item: &Item| item.start.map(|start| date(item, start));
        let order = on(left)
            .cmp(&on(right))
            .then_with(|| all_day(right).cmp(&all_day(left)))
            .then_with(|| left.start.cmp(&right.start));
        order.reverse().then_with(|| title(left).cmp(title(right)))
    });
    let mut buckets: Vec<Bucket> = Vec::new();
    for index in past.iter().copied() {
        let (label, resolved_locale, precision) = match items[index].start {
            Some(start) => bucket_for_locale(date(&items[index], start), today, locale),
            None => (
                "Undated".into(),
                crate::i18n::SOURCE_LOCALE,
                Precision::Date,
            ),
        };
        items[index].precision = precision;
        match buckets.last_mut() {
            Some(bucket) if *bucket.label == *label => bucket.items.push(index),
            _ => buckets.push(Bucket {
                label: label.into(),
                locale: Some(resolved_locale),
                items: vec![index],
            }),
        }
    }

    let section = |msgid| {
        let label = crate::i18n::t_resolved_for(locale, msgid);
        Row::Section {
            label: label.text.into(),
            locale: label.locale,
        }
    };
    let upcoming = (events.connected || !days.is_empty()).then_some(days);
    let mut rows = Vec::new();
    if upcoming.is_some() {
        rows.extend([section("Upcoming"), Row::Upcoming]);
    }
    for bucket in buckets {
        rows.push(Row::Heading {
            label: bucket.label,
            locale: bucket.locale,
        });
        rows.extend(bucket.items.into_iter().map(|item| Row::Item { item }));
    }

    Timeline {
        rows,
        items,
        upcoming,
        now: Some(now),
    }
}

pub fn upcoming_range(now: DateTime<Utc>, timezone: Option<Tz>) -> (NaiveDate, DateTime<Utc>) {
    let today = local_time(now, timezone).date_naive();
    let end = day_start(today + chrono::Days::new(UPCOMING_DAYS), timezone);
    (today, end)
}

fn day_start(day: NaiveDate, timezone: Option<Tz>) -> DateTime<Utc> {
    let midnight = day.and_hms_opt(0, 0, 0).unwrap();
    let local = match timezone {
        Some(timezone) => timezone
            .from_local_datetime(&midnight)
            .earliest()
            .map(|date| date.with_timezone(&Utc)),
        None => Local
            .from_local_datetime(&midnight)
            .earliest()
            .map(|date| date.with_timezone(&Utc)),
    };
    local.unwrap_or_else(|| midnight.and_utc())
}

#[cfg(test)]
mod tests {
    use super::*;
    use desktop_runtime::SessionId;

    fn at(value: &str) -> DateTime<Utc> {
        parse_time(value).unwrap()
    }

    fn session(id: &str, title: &str, created_at: &str, folder: &str) -> SessionSummary {
        SessionSummary {
            id: SessionId(id.into()),
            title: title.into(),
            updated_at: created_at.into(),
            created_at: created_at.into(),
            folder_path: folder.into(),
            tag_line: "".into(),
            event_start: "".into(),
            event_end: "".into(),
            event_all_day: false,
            event_color: "".into(),
            has_event: false,
            has_content: false,
            meeting_kind: None,
        }
    }

    fn event(id: &str, start: &str, end: &str) -> TimelineEvent {
        TimelineEvent {
            id: id.into(),
            title: id.into(),
            start: at(start),
            end: parse_time(end),
            all_day: false,
            tracking: "".into(),
            series: "".into(),
            color: "".into(),
            meeting: true,
        }
    }

    fn window(events: Vec<TimelineEvent>) -> EventWindow {
        EventWindow {
            events: events.into(),
            ..EventWindow::default()
        }
    }

    fn labels(
        timeline: &Timeline,
        sessions: &[SessionSummary],
        events: &EventWindow,
    ) -> Vec<String> {
        let title = |item: usize| match timeline.items[item].source {
            Source::Session(index) => sessions[index].title.to_string(),
            Source::Event(index) => events.events[index].title.to_string(),
        };
        timeline
            .rows
            .iter()
            .flat_map(|row| match row {
                Row::Section { label, .. } => vec![format!("## {label}")],
                Row::Upcoming => match timeline.upcoming.as_deref() {
                    Some([]) => vec!["(nothing upcoming)".into()],
                    days => days
                        .unwrap_or_default()
                        .iter()
                        .flat_map(|day| {
                            day.items.iter().map(|&item| {
                                format!("{} {}", day.date.format("%m-%d"), title(item))
                            })
                        })
                        .collect(),
                },
                Row::Heading { label, .. } => vec![format!("# {label}")],
                Row::Item { item } => vec![title(*item)],
            })
            .collect()
    }

    const UTC: Option<Tz> = Some(chrono_tz::UTC);

    #[test]
    fn upcoming_lists_events_and_future_notes_by_day_and_past_notes_only_started_ones() {
        let now = at("2026-11-16T12:00:00Z");
        let mut prep = session("c", "Prep notes", "2026-11-10T09:00:00Z", "");
        prep.event_start = "2026-11-17T08:00:00Z".into();
        prep.event_end = "2026-11-17T08:30:00Z".into();
        let mut offsite = session("d", "Offsite notes", "2026-11-10T09:00:00Z", "");
        offsite.event_start = "2026-11-21T09:00:00Z".into();
        let sessions = [
            session("a", "Morning notes", "2026-11-16T09:00:00Z", ""),
            session("b", "Last week", "2026-11-09T09:00:00Z", ""),
            prep,
            offsite,
        ];
        let events = window(vec![
            event("Review", "2026-11-16T14:00:00Z", "2026-11-16T15:00:00Z"),
            event("Standup", "2026-11-17T09:30:00Z", "2026-11-17T09:45:00Z"),
            event("Planning", "2026-11-19T23:00:00Z", "2026-11-19T23:30:00Z"),
            event("Retro", "2026-11-20T09:00:00Z", "2026-11-20T10:00:00Z"),
            event("Finished", "2026-11-16T08:00:00Z", "2026-11-16T09:00:00Z"),
        ]);
        let timeline = build(&sessions, &events, now, UTC);
        assert_eq!(
            labels(&timeline, &sessions, &events),
            [
                "## Upcoming",
                "11-16 Review",
                "11-17 Prep notes",
                "11-17 Standup",
                "11-19 Planning",
                "# Today",
                "Morning notes",
                "# a week ago",
                "Last week"
            ]
        );
    }

    #[test]
    fn an_empty_upcoming_shows_only_the_nearest_later_item() {
        let now = at("2026-11-16T12:00:00Z");
        let shown = |sessions: &[SessionSummary], events: Vec<TimelineEvent>, timezone| {
            let events = EventWindow {
                events: events.into(),
                connected: true,
                ..EventWindow::default()
            };
            labels(&build(sessions, &events, now, timezone), sessions, &events)
        };
        let mut holiday = event("Holiday", "2026-11-30", "2026-12-01");
        holiday.all_day = true;
        let call = event("Call", "2026-11-30T01:00:00Z", "2026-11-30T02:00:00Z");
        let review = event("Review", "2027-02-01T09:00:00Z", "2027-02-01T10:00:00Z");
        let edge = event("Edge", "2026-11-20T00:00:00Z", "2026-11-20T01:00:00Z");
        let near = event("Near", "2026-11-19T23:00:00Z", "2026-11-20T00:00:00Z");
        let mut noted = session("a", "Noted", "2026-11-10T09:00:00Z", "");
        noted.event_start = "2026-11-25T09:00:00Z".into();

        let later = vec![review.clone(), holiday, call];
        assert_eq!(
            shown(&[], later.clone(), UTC),
            ["## Upcoming", "11-30 Holiday"]
        );
        assert_eq!(
            shown(&[], later.clone(), Some(chrono_tz::America::Los_Angeles)),
            ["## Upcoming", "11-29 Call"]
        );
        assert_eq!(shown(&[noted], later, UTC), ["## Upcoming", "11-25 Noted"]);
        assert_eq!(
            shown(&[], vec![review, edge.clone()], UTC),
            ["## Upcoming", "11-20 Edge"]
        );
        assert_eq!(
            shown(&[], vec![near, edge], UTC),
            ["## Upcoming", "11-19 Near"]
        );
    }

    #[test]
    fn a_meeting_in_progress_leads_upcoming_then_soonest_first() {
        let now = at("2026-11-16T12:15:00Z");
        let mut design = session("a", "Design review notes", "2026-11-16T10:00:00Z", "");
        design.event_start = "2026-11-16T11:00:00Z".into();
        design.event_end = "2026-11-16T12:30:00Z".into();
        let sessions = [design];
        let mut all_hands = event("All hands", "2026-11-16", "2026-11-17");
        all_hands.all_day = true;
        let events = window(vec![
            all_hands,
            event("Early", "2026-11-16T09:00:00Z", "2026-11-16T09:30:00Z"),
            event("Lunch", "2026-11-16T12:30:00Z", "2026-11-16T13:00:00Z"),
            event("Sync", "2026-11-16T12:00:00Z", "2026-11-16T13:00:00Z"),
        ]);
        let timeline = build(&sessions, &events, now, UTC);
        assert_eq!(
            labels(&timeline, &sessions, &events),
            [
                "## Upcoming",
                "11-16 Design review notes",
                "11-16 Sync",
                "11-16 All hands",
                "11-16 Lunch",
            ]
        );
    }

    #[test]
    fn all_day_events_and_their_notes_keep_their_dates_outside_utc() {
        let los_angeles = Some(chrono_tz::America::Los_Angeles);
        let now = at("2026-12-11T07:00:00Z");
        let mut retreat = session("a", "Retreat notes", "2026-12-01T10:00:00Z", "");
        retreat.has_event = true;
        retreat.event_all_day = true;
        retreat.event_start = "2026-12-11T00:00:00+00:00".into();
        retreat.event_end = "2026-12-12T00:00:00+00:00".into();
        let sessions = [retreat];
        let holiday = event_row(&serde_json::json!({
            "id": "holiday",
            "title": "Holiday",
            "started_at": "2026-12-10",
            "ended_at": "2026-12-11",
            "is_all_day": 1,
        }))
        .unwrap();
        let events = window(vec![holiday]);
        let timeline = build(&sessions, &events, now, los_angeles);
        assert_eq!(
            labels(&timeline, &sessions, &events),
            ["## Upcoming", "12-10 Holiday", "12-11 Retreat notes"]
        );
    }

    #[test]
    fn empty_all_day_notes_leave_once_their_last_day_ends_here() {
        let los_angeles = Some(chrono_tz::America::Los_Angeles);
        let sessions = [
            ("a", "Holiday", "2026-12-10", "2026-12-11"),
            ("b", "Offsite", "2026-12-10T00:00:00", "2026-12-11T00:00:00"),
        ]
        .map(|(id, title, start, end)| {
            let mut note = session(id, title, "2026-12-01T10:00:00Z", "");
            note.has_event = true;
            note.event_all_day = true;
            note.event_start = start.into();
            note.event_end = end.into();
            note
        });
        let events = window(vec![]);
        let shown = |now: &str| {
            let timeline = build(&sessions, &events, at(now), los_angeles);
            labels(&timeline, &sessions, &events)
        };
        assert_eq!(
            shown("2026-12-11T07:59:59Z"),
            ["## Upcoming", "12-10 Holiday", "12-10 Offsite"]
        );
        assert_eq!(shown("2026-12-11T08:00:00Z"), Vec::<String>::new());
    }

    #[test]
    fn all_day_past_notes_sit_on_their_own_date_without_a_time() {
        let los_angeles = Some(chrono_tz::America::Los_Angeles);
        let now = at("2026-12-12T20:00:00Z");
        let sessions = [
            (
                "a",
                "Morning",
                "2026-12-10T18:00:00Z",
                "2026-12-10T19:00:00Z",
            ),
            ("b", "Holiday", "2026-12-10", "2026-12-11"),
            (
                "c",
                "Evening",
                "2026-12-10T01:00:00Z",
                "2026-12-10T02:00:00Z",
            ),
        ]
        .map(|(id, title, start, end)| {
            let mut note = session(id, title, "2026-12-01T10:00:00Z", "");
            note.has_event = true;
            note.has_content = true;
            note.event_all_day = !start.contains('T');
            note.event_start = start.into();
            note.event_end = end.into();
            note
        });
        let events = window(vec![]);
        let timeline = build(&sessions, &events, now, los_angeles);
        assert_eq!(
            labels(&timeline, &sessions, &events),
            [
                "# 2 days ago",
                "Morning",
                "Holiday",
                "# 3 days ago",
                "Evening"
            ]
        );
        let mut holiday = timeline
            .items
            .iter()
            .find(|item| item.source == Source::Session(1))
            .unwrap()
            .clone();
        assert_eq!(item_time(&holiday, true, los_angeles, 2026, false), "");
        holiday.precision = Precision::Date;
        assert_eq!(
            item_time(&holiday, true, los_angeles, 2026, false),
            "Dec 10"
        );
    }

    fn events_after(statements: &[&'static str]) -> Vec<String> {
        events_on(upcoming_range(Utc::now(), UTC), statements)
    }

    fn events_on(range: (NaiveDate, DateTime<Utc>), statements: &[&'static str]) -> Vec<String> {
        window_on(range, statements)
            .events
            .iter()
            .map(|event| event.title.to_string())
            .collect()
    }

    fn window_on(range: (NaiveDate, DateTime<Utc>), statements: &[&str]) -> EventWindow {
        use futures::executor::block_on;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        for statement in statements {
            let statement = statement.to_string();
            let reply = runtime.submit(move |services| async move {
                services
                    .executor
                    .execute(statement, vec![])
                    .await
                    .map_err(failure)
            });
            block_on(reply.unwrap().receive()).unwrap();
        }
        let events = block_on(
            load_events(&runtime, CancellationToken::new(), range)
                .unwrap()
                .receive(),
        )
        .unwrap();
        block_on(runtime.shutdown()).unwrap();
        events
    }

    fn shown(events: &EventWindow, timezone: Tz, meetings_only: bool) -> Vec<String> {
        shown_at(events, Utc::now(), timezone, meetings_only)
    }

    fn shown_at(
        events: &EventWindow,
        now: DateTime<Utc>,
        timezone: Tz,
        meetings_only: bool,
    ) -> Vec<String> {
        let timeline = build_for_locale(
            &[],
            events,
            now,
            Some(timezone),
            crate::i18n::SOURCE_LOCALE,
            meetings_only,
            |_| false,
        );
        timeline
            .order()
            .map(|item| match timeline.items[item].source {
                Source::Event(index) => events.events[index].title.to_string(),
                Source::Session(_) => unreachable!(),
            })
            .collect()
    }

    #[test]
    fn meetings_only_upcoming_hides_personal_events_without_leaving_empty_days() {
        let events = window_on(
            upcoming_range(Utc::now(), UTC),
            &[
                "INSERT INTO calendars (id, tracking_id_calendar, enabled, provider)
                 VALUES ('cal', 'me@example.com', 1, 'google')",
                r#"INSERT INTO events (id, tracking_id_event, calendar_id, provider, title, started_at, ended_at, is_all_day, meeting_link, participants_json)
                 VALUES
                    ('in-person', 'a', 'cal', 'google', 'Design review',
                        strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+1 hour'),
                        strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+2 hours'), 0, '',
                        '[{"name":"Me","email":"me@example.com","is_current_user":true},{"name":"Ana","email":"ana@example.com","is_current_user":false}]'),
                    ('call', 'b', 'cal', 'google', 'Focus call',
                        strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+3 hours'),
                        strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+4 hours'), 0,
                        'https://meet.google.com/abc-defg-hij',
                        '[{"name":"Me","email":"me@example.com","is_current_user":true}]'),
                    ('flight', 'c', 'cal', 'google', 'Flight',
                        strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+1 day', '+5 hours'),
                        strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+1 day', '+7 hours'), 0, '',
                        '[{"name":"Me","email":"me@example.com","is_organizer":true,"is_current_user":true}]'),
                    ('gym', 'd', 'cal', 'google', 'Gym',
                        strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+2 days'),
                        strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+2 days', '+1 hour'), 0, '', NULL),
                    ('holiday', 'e', 'cal', 'google', 'Holiday',
                        date('now', '+3 days'), date('now', '+4 days'), 1, '', '[]'),
                    ('offsite', 'f', 'cal', 'google', 'Offsite',
                        date('now', '+3 days'), date('now', '+4 days'), 1, '',
                        '[{"email":"team@example.com"}]')"#,
            ],
        );
        let now = Utc::now();
        let upcoming = |meetings_only: bool| {
            let timeline = build_for_locale(
                &[],
                &events,
                now,
                UTC,
                crate::i18n::SOURCE_LOCALE,
                meetings_only,
                |_| false,
            );
            let days = timeline.upcoming.clone().unwrap();
            assert!(days.iter().all(|day| !day.items.is_empty()));
            days.iter()
                .flat_map(|day| &day.items)
                .map(|&item| match timeline.items[item].source {
                    Source::Event(index) => events.events[index].title.to_string(),
                    Source::Session(_) => unreachable!(),
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(upcoming(true), ["Design review", "Focus call", "Offsite"]);
        assert_eq!(
            upcoming(false),
            [
                "Design review",
                "Focus call",
                "Flight",
                "Gym",
                "Holiday",
                "Offsite"
            ]
        );

        let personal = EventWindow {
            events: events
                .events
                .iter()
                .filter(|event| !event.meeting)
                .cloned()
                .collect(),
            connected: true,
            ..EventWindow::default()
        };
        let timeline = build_for_locale(
            &[],
            &personal,
            now,
            UTC,
            crate::i18n::SOURCE_LOCALE,
            true,
            |_| false,
        );
        assert_eq!(timeline.upcoming, Some(Vec::new()));
    }

    #[test]
    fn the_next_meeting_is_found_past_a_long_run_of_events_that_do_not_count() {
        let events = window_on(
            upcoming_range(Utc::now(), UTC),
            &[
                "INSERT INTO calendars (id, enabled) VALUES ('cal', 1)",
                "INSERT INTO events (id, calendar_id, title, started_at, ended_at)
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 120)
                 SELECT 'gym-' || i, 'cal', 'Gym ' || i,
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+6 days', '+' || i || ' hours'),
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+6 days', '+' || (i + 1) || ' hours')
                 FROM n",
                r#"INSERT INTO events (id, calendar_id, title, tracking_id_event, recurrence_series_id,
                    attendance_json, deleted_at, meeting_link, started_at, ended_at)
                 SELECT key, 'cal', value->>0, value->>0, value->>1, value->>2, value->>3,
                    'https://meet.example/' || key,
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+' || (key + 40) || ' days'),
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+' || (key + 40) || ' days', '+1 hour')
                 FROM json_each('[
                    ["Removed", "", null, "2026-01-01T00:00:00Z"],
                    ["Declined", "", "{\"self_status\":\"declined\"}", null],
                    ["Ignored", "", null, null],
                    ["Ignored weekly", "weekly", null, null],
                    ["Weekly review", "review", null, null],
                    ["Next weekly review", "review", null, null]
                 ]')"#,
                r#"INSERT INTO app_settings (id, value_json) VALUES
                    ('ignored_events', '[{"tracking_id":"Ignored"}]'),
                    ('ignored_recurring_series', '[{"id":"weekly"}]')"#,
            ],
        );
        assert!(events.events.len() < 40);
        assert_eq!(shown(&events, chrono_tz::UTC, true), ["Weekly review"]);
        assert_eq!(shown(&events, chrono_tz::UTC, false), ["Gym 1"]);
    }

    #[test]
    fn a_crowded_window_does_not_hide_the_next_meeting() {
        let near = "INSERT INTO events (id, calendar_id, title, meeting_link, started_at, ended_at)
            VALUES ('near', 'cal', 'Near', 'https://meet.example/near',
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+4 days', '+1 hour'),
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+4 days', '+2 hours'))";
        let far = "INSERT INTO events (id, calendar_id, title, meeting_link, started_at, ended_at)
            VALUES ('far', 'cal', 'Far', 'https://meet.example/far',
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+8 days'),
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+8 days', '+1 hour'))";
        let next = |meetings: &[&'static str]| {
            let mut statements = vec![
                "INSERT INTO calendars (id, enabled) VALUES ('cal', 1)",
                "INSERT INTO events (id, calendar_id, title, started_at, ended_at)
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 230)
                 SELECT 'gym-' || i, 'cal', 'Gym',
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+' || (i * 20) || ' minutes'),
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+' || (i * 20 + 20) || ' minutes')
                 FROM n",
            ];
            statements.extend(meetings);
            let window = window_on(upcoming_range(Utc::now(), UTC), &statements);
            shown(&window, chrono_tz::UTC, true)
        };
        assert_eq!(next(&[near, far]), ["Near"]);
        assert_eq!(next(&[near]), ["Near"]);
        assert_eq!(next(&[far]), ["Far"]);
    }

    #[test]
    fn a_crowd_of_all_day_events_does_not_hide_the_day_before() {
        let zone = chrono_tz::America::Los_Angeles;
        let range = upcoming_range(Utc::now(), Some(zone));
        for days in [4, 8] {
            let day = range.0 + chrono::Days::new(days);
            let after = day + chrono::Days::new(1);
            let window = window_on(
                range,
                &[
                    "INSERT INTO calendars (id, enabled) VALUES ('cal', 1)",
                    &format!(
                        "INSERT INTO events (id, calendar_id, title, started_at, ended_at, is_all_day)
                         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200)
                         SELECT 'day-' || i, 'cal', 'Holiday', '{day}', '{after}', 1 FROM n"
                    ),
                    &format!(
                        "INSERT INTO events (id, calendar_id, title, meeting_link, started_at, ended_at)
                         VALUES
                            ('errand', 'cal', 'Errand', '', '{day}T01:00:00Z', '{day}T02:00:00Z'),
                            ('sync', 'cal', 'Sync', 'https://meet.example/sync',
                                '{after}T18:00:00Z', '{after}T19:00:00Z')"
                    ),
                ],
            );
            assert_eq!(shown(&window, zone, false), ["Errand"], "{days} days out");
            assert_eq!(shown(&window, zone, true), ["Sync"], "{days} days out");
        }
    }

    #[test]
    fn a_meeting_past_the_first_page_does_not_hide_an_earlier_event() {
        let zone = chrono_tz::America::Los_Angeles;
        let range = upcoming_range(Utc::now(), Some(zone));
        let day = range.0 + chrono::Days::new(4);
        let after = day + chrono::Days::new(1);
        for (meetings, start, end, link, only_meetings) in [
            (1, "01:00:00Z", "01:45:00Z", "", "Sync"),
            (200, "15:00:00+14:00", "15:45:00+14:00", "", "Sync"),
            (
                200,
                "15:00:00+14:00",
                "15:45:00+14:00",
                "https://meet.example/first",
                "First",
            ),
        ] {
            let window = window_on(
                range,
                &[
                    "INSERT INTO calendars (id, enabled) VALUES ('cal', 1)",
                    &format!(
                        "INSERT INTO events (id, calendar_id, title, started_at, ended_at, is_all_day)
                         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200)
                         SELECT 'day-' || i, 'cal', 'Holiday', '{day}', '{after}', 1 FROM n"
                    ),
                    &format!(
                        "INSERT INTO events (id, calendar_id, title, meeting_link, started_at, ended_at)
                         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {meetings})
                         SELECT 'sync-' || i, 'cal', 'Sync', 'https://meet.example/sync',
                            '{day}T02:00:00Z', '{day}T03:00:00Z' FROM n"
                    ),
                    &format!(
                        "INSERT INTO events (id, calendar_id, title, meeting_link, started_at, ended_at)
                         VALUES ('first', 'cal', 'First', '{link}', '{day}T{start}', '{day}T{end}')"
                    ),
                ],
            );
            assert_eq!(shown(&window, zone, false)[0], "First");
            assert_eq!(shown(&window, zone, true)[0], only_meetings);
        }
    }

    #[test]
    fn a_meeting_ending_a_full_page_does_not_hide_an_earlier_one() {
        let zone = chrono_tz::America::Los_Angeles;
        let range = upcoming_range(Utc::now(), Some(zone));
        let busy = range.0 + chrono::Days::new(2);
        let day = range.0 + chrono::Days::new(3);
        let window = window_on(
            range,
            &[
                "INSERT INTO calendars (id, enabled) VALUES ('cal', 1)",
                &format!(
                    "INSERT INTO events (id, calendar_id, title, started_at, ended_at)
                     WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 199)
                     SELECT 'gym-' || i, 'cal', 'Gym', '{busy}T18:00:00Z', '{busy}T19:00:00Z' FROM n"
                ),
                &format!(
                    "INSERT INTO events (id, calendar_id, title, meeting_link, started_at, ended_at)
                     VALUES
                        ('later', 'cal', 'Later', 'https://meet.example/later',
                            '{day}T10:00:00-12:00', '{day}T11:00:00-12:00'),
                        ('earlier', 'cal', 'Earlier', 'https://meet.example/earlier',
                            '{day}T20:00:00Z', '{day}T21:00:00Z')"
                ),
            ],
        );
        assert_eq!(shown(&window, zone, true), ["Earlier", "Later"]);
        assert_eq!(shown(&window, zone, false)[0], "Gym");
    }

    #[test]
    fn a_full_page_gains_only_the_personal_event_that_comes_before_it() {
        let zone = chrono_tz::America::Los_Angeles;
        let range = upcoming_range(Utc::now(), Some(zone));
        let day = range.0 + chrono::Days::new(2);
        let after = day + chrono::Days::new(1);
        let next = after + chrono::Days::new(1);
        let early = format!("('early', 'cal', 'Early', '{day}T20:00:00Z', '{day}T21:00:00Z', 0)");
        let evening =
            format!("('evening', 'cal', 'Evening', '{after}T01:00:00Z', '{after}T02:00:00Z', 0)");
        let tied = format!("('tied', 'cal', 'Page', '{after}T03:00:00Z', '{after}T04:00:00Z', 0)");
        let late = format!("('late', 'cal', 'Late', '{after}T04:00:00Z', '{after}T05:00:00Z', 0)");
        let today =
            format!("('today', 'cal', 'Holiday', '{day}T23:59:59Z', '{after}T23:59:59Z', 1)");
        let tomorrow = format!("('tomorrow', 'cal', 'Holiday', '{after}', '{next}', 1)");
        for (rows, first) in [
            (early.clone(), Some("Early")),
            (format!("{early}, {today}"), Some("Holiday")),
            (format!("{evening}, {tomorrow}"), Some("Evening")),
            (tied, None),
            (format!("{late}, {tomorrow}"), None),
        ] {
            for (link, meetings) in [("", 0), ("https://meet.example/page", 200)] {
                let window = window_on(
                    range,
                    &[
                        "INSERT INTO calendars (id, enabled) VALUES ('cal', 1)",
                        &format!(
                            "INSERT INTO events (id, calendar_id, title, meeting_link, started_at, ended_at)
                             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200)
                             SELECT 'page-' || i, 'cal', 'Page', '{link}',
                                '{day}T15:00:00-12:00', '{day}T16:00:00-12:00' FROM n"
                        ),
                        &format!(
                            "INSERT INTO events (id, calendar_id, title, started_at, ended_at, is_all_day)
                             VALUES {rows}"
                        ),
                    ],
                );
                let mut expected = vec!["Page"; 200];
                expected.splice(0..0, first);
                assert_eq!(shown(&window, zone, false), expected);
                assert_eq!(shown(&window, zone, true), vec!["Page"; meetings]);
            }
        }
    }

    #[test]
    fn a_full_page_does_not_hide_earlier_events_that_end_before_the_next_refresh() {
        let zone = chrono_tz::America::Los_Angeles;
        let now = Utc::now();
        let at = |minutes| now + TimeDelta::minutes(minutes);
        let row = |title: &str, start, end| {
            format!(
                "('{title}', 'cal', '{title}', '{}', '{}')",
                at(start).to_rfc3339(),
                at(end).to_rfc3339()
            )
        };
        let page = |minutes| at(minutes).with_timezone(&chrono_tz::Etc::GMTPlus12);
        for (link, meetings) in [("", 0), ("https://meet.example/page", 200)] {
            let window = window_on(
                upcoming_range(now, Some(zone)),
                &[
                    "INSERT INTO calendars (id, enabled) VALUES ('cal', 1)",
                    &format!(
                        "INSERT INTO events (id, calendar_id, title, meeting_link, started_at, ended_at)
                         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200)
                         SELECT 'page-' || i, 'cal', 'Page', '{link}', '{}', '{}' FROM n",
                        page(240).to_rfc3339(),
                        page(300).to_rfc3339(),
                    ),
                    &format!(
                        "INSERT INTO events (id, calendar_id, title, started_at, ended_at)
                         VALUES {}, {}, {}",
                        row("Errand", 10, 35),
                        row("Call", 20, 50),
                        row("Lunch", 120, 180),
                    ),
                ],
            );
            for (minutes, first) in [
                (0, Some("Errand")),
                (40, Some("Call")),
                (55, Some("Lunch")),
                (185, None),
            ] {
                let mut expected = vec!["Page"; 200];
                expected.splice(0..0, first);
                assert_eq!(shown_at(&window, at(minutes), zone, false), expected);
                assert_eq!(
                    shown_at(&window, at(minutes), zone, true),
                    vec!["Page"; meetings]
                );
            }
        }
    }

    #[test]
    fn an_all_day_event_stored_with_a_time_keeps_its_date_in_the_lookahead() {
        let day = (Utc::now() + TimeDelta::days(5)).date_naive();
        let after = day + chrono::Days::new(1);
        for (link, meetings_only) in [("", false), ("https://meet.example/offsite", true)] {
            let window = window_on(
                upcoming_range(Utc::now(), UTC),
                &[
                    "INSERT INTO calendars (id, enabled) VALUES ('cal', 1)",
                    &format!(
                        "INSERT INTO events (id, calendar_id, title, meeting_link, started_at, ended_at, is_all_day)
                         VALUES
                            ('sync', 'cal', 'Sync', 'https://meet.example/sync',
                                '{day}T00:00:00Z', '{day}T01:00:00Z', 0),
                            ('offsite', 'cal', 'Offsite', '{link}',
                                '{day}T23:59:59Z', '{after}T23:59:59Z', 1)"
                    ),
                ],
            );
            assert_eq!(shown(&window, chrono_tz::UTC, meetings_only), ["Offsite"]);
        }
    }

    #[test]
    fn a_crowd_just_past_the_end_of_upcoming_does_not_hide_an_earlier_event() {
        let now = Utc::now();
        let first = now + TimeDelta::hours(67);
        let crowd = (first + TimeDelta::minutes(30)).with_timezone(&chrono_tz::Etc::GMTPlus12);
        for end in [first - TimeDelta::minutes(1), first + TimeDelta::hours(20)] {
            for link in ["", "https://meet.example/crowd"] {
                let window = window_on(
                    (now.date_naive(), end),
                    &[
                        "INSERT INTO calendars (id, enabled) VALUES ('cal', 1)",
                        &format!(
                            "INSERT INTO events (id, calendar_id, title, meeting_link, started_at, ended_at)
                             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200)
                             SELECT 'crowd-' || i, 'cal', 'Crowd', '{link}', '{}', '{}' FROM n",
                            crowd.to_rfc3339(),
                            (crowd + TimeDelta::hours(1)).to_rfc3339(),
                        ),
                        &format!(
                            "INSERT INTO events (id, calendar_id, title, started_at, ended_at)
                             VALUES ('errand', 'cal', 'Errand', '{}', '{}')",
                            first.to_rfc3339(),
                            (first + TimeDelta::hours(1)).to_rfc3339(),
                        ),
                    ],
                );
                let earliest = window
                    .events
                    .iter()
                    .min_by_key(|event| event.start)
                    .unwrap();
                assert_eq!(&*earliest.title, "Errand");
            }
        }
    }

    #[test]
    fn later_events_are_read_only_until_a_meeting_outlasts_the_next_refresh() {
        let loaded = |soon: &'static str| {
            events_on(
                upcoming_range(Utc::now(), UTC),
                &[
                    "INSERT INTO calendars (id, enabled) VALUES ('cal', 1)",
                    "INSERT INTO events (id, calendar_id, title, meeting_link, started_at, ended_at)
                     VALUES ('later', 'cal', 'Later', 'https://meet.example/later',
                        strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+8 days'),
                        strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+8 days', '+1 hour'))",
                    soon,
                ],
            )
        };
        assert_eq!(
            loaded(
                "INSERT INTO events (id, calendar_id, title, meeting_link, started_at, ended_at)
                 VALUES ('soon', 'cal', 'Soon', 'https://meet.example/soon',
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+1 hour'),
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+2 hours'))"
            ),
            ["Soon"]
        );
        assert_eq!(
            loaded(
                "INSERT INTO events (id, calendar_id, title, meeting_link, started_at, ended_at)
                 VALUES ('soon', 'cal', 'Soon', 'https://meet.example/soon',
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-10 minutes'),
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+10 minutes'))"
            ),
            ["Soon", "Later"]
        );
    }

    #[test]
    fn a_note_hides_only_its_own_event_when_calendars_share_a_tracking_id() {
        let titles = events_after(&[
            "INSERT INTO calendars (id, tracking_id_calendar, enabled, provider) VALUES
                ('cal-work', 'work@example.com', 1, 'google'),
                ('cal-home', 'home@example.com', 1, 'google')",
            "INSERT INTO events (id, tracking_id_event, calendar_id, provider, title, started_at, ended_at)
             VALUES
                ('evt-work', 'shared', 'cal-work', 'google', 'Work review',
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+1 hour'),
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+2 hours')),
                ('evt-home', 'shared', 'cal-home', 'google', 'Home review',
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+1 hour'),
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+2 hours')),
                ('evt-gym', 'gym', 'cal-home', 'google', 'Gym',
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+3 hours'),
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+4 hours')),
                ('evt-linked-work', 'linked', 'cal-work', 'google', 'Linked work',
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+1 hour'),
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+2 hours')),
                ('evt-linked-home', 'linked', 'cal-home', 'google', 'Linked home',
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+1 hour'),
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+2 hours')),
                ('evt-saved-work', 'saved', 'cal-work', 'google', 'Saved work',
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+1 hour'),
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+2 hours')),
                ('evt-saved-home', 'saved', 'cal-home', 'google', 'Saved home',
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+1 hour'),
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+2 hours'))",
            "INSERT INTO sessions (id, title, event_id, external_event_id, external_provider, event_json)
             VALUES
                ('work-notes', 'Work review', 'evt-work', 'shared', 'google',
                    '{\"tracking_id\":\"shared\",\"calendar_id\":\"cal-work\"}'),
                ('gym-notes', 'Gym', '', 'gym', 'google',
                    '{\"tracking_id\":\"gym\",\"calendar_id\":\"cal-home\"}')",
            "INSERT INTO sessions (id, title, event_id, event_json) VALUES
                ('linked-notes', 'Linked work', 'evt-linked-work', '{\"tracking_id\":\"linked\"}'),
                ('saved-notes', 'Saved work', '',
                    '{\"tracking_id\":\"saved\",\"calendar_id\":\"cal-work\"}')",
        ]);
        assert_eq!(titles, ["Home review", "Linked home", "Saved home"]);
    }

    #[test]
    fn finished_events_do_not_crowd_the_next_one_out_of_upcoming() {
        let titles = events_after(&[
            "INSERT INTO events (id, title, started_at, ended_at)
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200)
             SELECT 'done-' || i, 'Done',
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-3 hours'),
                strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-2 hours')
             FROM n",
            "INSERT INTO events (id, title, started_at, ended_at) VALUES
                ('next', 'Next',
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+1 hour'),
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+2 hours'))",
        ]);
        assert_eq!(titles, ["Next"]);
    }

    #[test]
    fn ended_all_day_events_do_not_crowd_the_next_one_out_of_upcoming() {
        let titles = events_after(&[
            "INSERT INTO events (id, title, is_all_day, started_at, ended_at)
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200)
             SELECT 'over-' || i, 'Over', 1,
                date('now', '-12 hours', '-1 day'), date('now', '-12 hours')
             FROM n",
            "INSERT INTO events (id, title, started_at, ended_at) VALUES
                ('next', 'Next',
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+1 hour'),
                    strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '+2 hours'))",
        ]);
        assert_eq!(titles, ["Next"]);
    }

    #[test]
    fn all_day_events_over_on_the_viewers_date_do_not_crowd_out_its_meetings() {
        let titles = events_on(
            upcoming_range(Utc::now() + TimeDelta::days(1), UTC),
            &[
                "INSERT INTO events (id, title, is_all_day, started_at, ended_at)
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 200)
                 SELECT 'over-' || i, 'Over', 1, date('now'), date('now', '+1 day') FROM n",
                "INSERT INTO events (id, title, started_at, ended_at) VALUES
                    ('meeting', 'Meeting',
                        strftime('%Y-%m-%dT14:00:00Z', 'now', '+1 day'),
                        strftime('%Y-%m-%dT15:00:00Z', 'now', '+1 day'))",
            ],
        );
        assert_eq!(titles, ["Meeting"]);
    }

    #[test]
    fn an_all_day_event_without_an_end_stays_through_its_start_day() {
        let titles = events_after(&[
            "INSERT INTO events (id, title, is_all_day, started_at, ended_at)
             VALUES ('open', 'Open', 1, date('now'), '')",
        ]);
        assert_eq!(titles, ["Open"]);
    }

    #[test]
    fn the_timeline_refreshes_when_a_meeting_starts_or_at_the_next_minute() {
        let now = at("2026-11-16T11:55:30Z");
        let events = window(vec![event(
            "Soon",
            "2026-11-16T11:56:00Z",
            "2026-11-16T12:30:00Z",
        )]);
        let timeline = build(&[], &events, now, UTC);
        assert_eq!(timeline.next_refresh(), Duration::from_secs(30));

        let quiet = build(&[], &EventWindow::default(), now, UTC);
        assert_eq!(quiet.next_refresh(), Duration::from_millis(30_100));
    }

    #[test]
    fn upcoming_shows_while_a_calendar_is_connected_or_something_is_upcoming() {
        let now = at("2026-11-16T12:00:00Z");
        let past = [session("a", "Morning notes", "2026-11-16T09:00:00Z", "")];
        let nothing = EventWindow::default();
        let connected = EventWindow {
            connected: true,
            ..EventWindow::default()
        };

        let notes_only = build(&past, &nothing, now, UTC);
        assert_eq!(notes_only.upcoming, None);
        assert_eq!(
            labels(&notes_only, &past, &nothing),
            ["# Today", "Morning notes"]
        );

        let quiet_calendar = build(&[], &connected, now, UTC);
        assert_eq!(
            labels(&quiet_calendar, &[], &connected),
            ["## Upcoming", "(nothing upcoming)"]
        );

        assert!(build(&[], &nothing, now, UTC).rows.is_empty());

        let events = window(vec![event(
            "Standup",
            "2026-11-18T09:30:00Z",
            "2026-11-18T09:45:00Z",
        )]);
        assert_eq!(
            labels(&build(&[], &events, now, UTC), &[], &events),
            ["## Upcoming", "11-18 Standup"]
        );
    }

    #[test]
    fn the_next_bucket_pushes_the_sticky_heading_out() {
        let now = at("2026-11-16T12:00:00Z");
        let sessions = [
            session("a", "Yesterday note", "2026-11-15T09:00:00Z", ""),
            session("b", "Older", "2026-11-12T09:00:00Z", ""),
        ];
        let events = EventWindow {
            connected: true,
            ..EventWindow::default()
        };
        let timeline = build(&sessions, &events, now, UTC);
        assert_eq!(
            labels(&timeline, &sessions, &events),
            [
                "## Upcoming",
                "(nothing upcoming)",
                "# Yesterday",
                "Yesterday note",
                "# 4 days ago",
                "Older"
            ]
        );
        let sticky = |row| {
            let (index, label) = timeline.label_for(row).unwrap();
            (index, label.to_string())
        };
        assert_eq!(sticky(1), (0, "Upcoming".into()));
        assert_eq!(sticky(3), (2, "Yesterday".into()));
        assert_eq!(sticky(5), (4, "4 days ago".into()));
    }

    #[test]
    fn sidebar_folders_follow_shipping_normalization_and_utf16_limits() {
        for (input, expected) in [
            ("  Work\\日本語/  ", "Work/日本語"),
            ("   ", ""),
            ("/Work", ""),
            ("Work//Meetings", ""),
            ("Work/../Meetings", ""),
            ("./Work", ""),
        ] {
            assert_eq!(folder_label(input), expected);
        }
        assert_eq!(folder_label(&"🚀".repeat(40)), "🚀".repeat(40));
        assert_eq!(folder_label(&"🚀".repeat(41)), "");
        assert_eq!(folder_label(&format!("{0}/{0}/{0}", "a".repeat(70))), "");
    }

    fn time(date: DateTime<FixedOffset>, today: NaiveDate, use_24_hour_time: bool) -> String {
        let precision = bucket(date.date_naive(), today).1;
        timestamp(date, precision, today.year(), use_24_hour_time)
    }

    #[test]
    fn timeline_timestamps_keep_time_and_only_show_the_year_when_needed() {
        let today = NaiveDate::from_ymd_opt(2026, 1, 15).unwrap();
        for (date, twelve_hour, twenty_four_hour) in [
            ("2026-01-15T00:05:00Z", "12:05 AM", "00:05"),
            ("2026-01-15T12:05:00Z", "12:05 PM", "12:05"),
            ("2026-01-09T23:59:00Z", "11:59 PM", "23:59"),
            ("2026-01-08T13:02:00Z", "Jan 8, 1:02 PM", "Jan 8, 13:02"),
            ("2026-01-21T13:02:00Z", "1:02 PM", "13:02"),
            ("2026-01-22T13:02:00Z", "Jan 22, 1:02 PM", "Jan 22, 13:02"),
            (
                "2025-12-31T13:02:00Z",
                "Dec 31, 2025, 1:02 PM",
                "Dec 31, 2025, 13:02",
            ),
        ] {
            let date = DateTime::parse_from_rfc3339(date).unwrap();
            assert_eq!(time(date, today, false), twelve_hour);
            assert_eq!(time(date, today, true), twenty_four_hour);
        }
    }

    #[test]
    fn timeline_timezone_applies_to_grouping_year_boundaries_and_dst() {
        let zone = Some(chrono_tz::America::Los_Angeles);
        let date = |value: &str| local_time(at(value), zone);
        let previous_year = date("2026-01-01T00:30:00Z");
        let today = date("2026-01-08T00:00:00Z").date_naive();
        assert_eq!(bucket(previous_year.date_naive(), today).0, "a week ago");
        assert_eq!(time(previous_year, today, false), "Dec 31, 2025, 4:30 PM");

        let before = date("2026-03-08T09:59:00Z");
        let after = date("2026-03-08T10:00:00Z");
        assert_eq!(time(before, after.date_naive(), false), "1:59 AM");
        assert_eq!(time(after, after.date_naive(), false), "3:00 AM");
        assert_eq!(bucket(before.date_naive(), after.date_naive()).0, "Today");

        for instant in ["2026-11-01T08:30:00Z", "2026-11-01T09:30:00Z"] {
            let repeated_hour = date(instant);
            assert_eq!(
                time(repeated_hour, repeated_hour.date_naive(), true),
                "01:30"
            );
        }
    }

    #[test]
    fn timeline_buckets_match_the_source_relative_day_week_and_month_boundaries() {
        let today = NaiveDate::from_ymd_opt(2026, 9, 21).unwrap();
        for (days, label) in [
            (0, "Today"),
            (-1, "Yesterday"),
            (1, "Tomorrow"),
            (-6, "6 days ago"),
            (-7, "a week ago"),
            (-11, "2 weeks ago"),
            (-28, "a month ago"),
            (14, "in 2 weeks"),
        ] {
            assert_eq!(bucket(today + chrono::Duration::days(days), today).0, label);
        }
    }

    #[test]
    fn localized_timeline_labels_sections_and_buckets_without_english_prefix_matching() {
        let now = at("2026-11-16T12:00:00Z");
        let sessions = [
            session("a", "Morning notes", "2026-11-16T09:00:00Z", ""),
            session("b", "Last week", "2026-11-09T09:00:00Z", ""),
        ];
        let events = window(vec![
            event("Review", "2026-11-16T14:00:00Z", "2026-11-16T15:00:00Z"),
            event("Standup", "2026-11-17T09:30:00Z", "2026-11-17T09:45:00Z"),
        ]);
        for (locale, upcoming, today, week_ago) in [
            ("ko", "## 예정", "# 오늘", "# 1주 전"),
            ("es", "## Próximos", "# Hoy", "# hace una semana"),
        ] {
            let timeline = build_for_locale(&sessions, &events, now, UTC, locale, false, |_| false);
            assert_eq!(
                labels(&timeline, &sessions, &events),
                [
                    upcoming,
                    "11-16 Review",
                    "11-17 Standup",
                    today,
                    "Morning notes",
                    week_ago,
                    "Last week",
                ]
            );
        }
    }

    #[test]
    fn hides_empty_past_event_and_untitled_sessions_while_keeping_upcoming_active_and_populated() {
        let now = at("2026-11-16T12:00:00Z");
        let mut past_empty_event =
            session("past-empty", "DEFCON 1", "2026-11-11T10:00:00Z", "Work");
        past_empty_event.has_event = true;
        past_empty_event.event_start = "2026-11-11T10:00:00Z".into();
        past_empty_event.event_end = "2026-11-11T11:00:00Z".into();

        let mut past_noted_event =
            session("past-noted", "1:1 Sync", "2026-11-16T09:00:00Z", "Work");
        past_noted_event.has_event = true;
        past_noted_event.has_content = true;
        past_noted_event.event_start = "2026-11-16T09:00:00Z".into();
        past_noted_event.event_end = "2026-11-16T10:00:00Z".into();

        let mut upcoming_empty_event =
            session("upcoming-empty", "DEFCON 1", "2026-11-16T14:00:00Z", "Work");
        upcoming_empty_event.has_event = true;
        upcoming_empty_event.event_start = "2026-11-16T14:00:00Z".into();
        upcoming_empty_event.event_end = "2026-11-16T15:00:00Z".into();

        let past_untitled = session("past-untitled", "Untitled note", "2026-11-15T10:00:00Z", "");
        let past_titled = session("past-titled", "Scratchpad", "2026-11-15T11:00:00Z", "");

        let sessions = [
            past_empty_event,
            past_noted_event,
            upcoming_empty_event,
            past_untitled,
            past_titled,
        ];
        let events = EventWindow::default();

        let date_timeline = build(&sessions, &events, now, UTC);
        assert_eq!(
            labels(&date_timeline, &sessions, &events),
            [
                "## Upcoming",
                "11-16 DEFCON 1",
                "# Today",
                "1:1 Sync",
                "# Yesterday",
                "Scratchpad",
            ]
        );

        let active_id = SessionId("past-empty".into());
        let kept_while_active = build_for_locale(
            &sessions,
            &events,
            now,
            UTC,
            crate::i18n::SOURCE_LOCALE,
            false,
            |id| id == &active_id,
        );
        assert_eq!(
            labels(&kept_while_active, &sessions, &events)
                .iter()
                .filter(|label| label.ends_with("DEFCON 1"))
                .count(),
            2
        );
    }

    #[test]
    fn an_empty_note_titled_like_the_translated_placeholder_stays_listed() {
        let now = at("2026-11-16T12:00:00Z");
        let sessions = ["Nota sin título", "Sin título"]
            .map(|title| session(title, title, "2026-11-15T10:00:00Z", ""));
        let events = EventWindow::default();
        let timeline = build_for_locale(&sessions, &events, now, UTC, "es", false, |_| false);
        let listed = labels(&timeline, &sessions, &events);
        assert!(listed.contains(&"Sin título".into()));
        assert!(!listed.contains(&"Nota sin título".into()));
    }
}
