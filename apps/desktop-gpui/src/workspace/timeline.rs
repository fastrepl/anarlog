//! Home's timeline model: upcoming calendar events and notes by day, then the notes that have
//! started in date (or folder) buckets, with the upcoming-meeting status.

use std::{cmp::Ordering as CmpOrdering, sync::Arc, time::Duration};

use anlg_fs_sync_core::normalize_folder_path;
use chrono::{
    DateTime, Datelike, FixedOffset, Local, NaiveDate, NaiveDateTime, TimeDelta, TimeZone, Utc,
};
use chrono_tz::Tz;
use desktop_runtime::{
    CancellationToken, QueryWatch, Reply, Result, RuntimeHandle, SessionId, SessionSummary,
};
use serde_json::Value;

use super::mutations::failure;

const UPCOMING_WINDOW_MS: i64 = 5 * 60 * 1000;
/// Upcoming lists today and the three days after it.
const UPCOMING_DAYS: u64 = 4;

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

/// Events Upcoming can show: not over yet and starting before the end of its last day in any
/// timezone. An all-day event is over once its last date is before `?1`, the viewer's local
/// date. Events that already have a note, matched as Calendar matches them, are shown through
/// that note instead. A note without the provider's ids is scoped to its linked event's
/// calendar, else the one it saved; only a note with neither still matches by tracking id alone.
/// The outer join always returns a row, so the watch also sees a calendar being connected or
/// removed.
const EVENT_QUERY: &str = concat!(
    "SELECT EXISTS(SELECT 1 FROM calendars WHERE enabled = 1 AND deleted_at IS NULL) AS connected,
        e.* FROM (SELECT 1) LEFT JOIN (
    SELECT e.id, substr(e.title,1,4096) AS title, e.started_at, e.ended_at, e.is_all_day,
        e.tracking_id_event AS tracking, e.recurrence_series_id AS series,
        COALESCE(c.color,'') AS color
    FROM events e LEFT JOIN calendars c ON c.id = e.calendar_id AND c.deleted_at IS NULL WHERE ",
    event_filter!(),
    " AND NOT EXISTS(SELECT 1 FROM sessions s LEFT JOIN events linked ON linked.id = s.event_id
        WHERE s.deleted_at IS NULL AND (s.event_id = e.id
        OR (e.tracking_id_event <> '' AND s.external_event_id = '' AND CASE WHEN json_valid(s.event_json)
            THEN json_extract(s.event_json,'$.tracking_id') = e.tracking_id_event
                AND COALESCE(NULLIF(linked.calendar_id,''),
                    NULLIF(json_extract(s.event_json,'$.calendar_id'),''),
                    e.calendar_id) = e.calendar_id END)))
    AND NOT EXISTS(SELECT 1 ",
    super::calendar::note_by_identity!(),
    ")
    AND CASE WHEN e.is_all_day = 1
        THEN max(COALESCE(date(substr(e.ended_at,1,19),'-1 second'),''),
            date(substr(e.started_at,1,10))) >= ?1
        ELSE julianday(COALESCE(NULLIF(e.ended_at,''), e.started_at)) > julianday('now') END
    AND julianday(e.started_at) < julianday('now','+5 days')
    ORDER BY e.started_at, e.id LIMIT 200) e ON 1
    ORDER BY e.started_at, e.id"
);

#[derive(Clone, Debug, PartialEq)]
pub struct TimelineEvent {
    pub id: Arc<str>,
    pub title: Arc<str>,
    pub start: DateTime<Utc>,
    pub end: Option<DateTime<Utc>>,
    pub all_day: bool,
    /// The provider's id for hiding the event; empty when it has none.
    pub tracking: Arc<str>,
    /// Recurring series; empty for one-off events.
    pub series: Arc<str>,
    /// Its calendar's colour; empty when unknown.
    pub color: Arc<str>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct EventWindow {
    pub events: Arc<[TimelineEvent]>,
    /// An enabled calendar exists, so Home keeps its Upcoming section even when it is empty.
    pub connected: bool,
}

/// Upcoming's events as of `today`, the viewer's local date.
pub fn load_events(
    runtime: &RuntimeHandle,
    cancel: CancellationToken,
    today: NaiveDate,
) -> Result<Reply<EventWindow>> {
    runtime.read(cancel, move |services| async move {
        let rows = services
            .executor
            .execute(EVENT_QUERY.into(), vec![Value::from(today.to_string())])
            .await
            .map_err(failure)?;
        Ok(EventWindow {
            connected: rows
                .first()
                .and_then(|row| row.get("connected"))
                .and_then(Value::as_i64)
                == Some(1),
            events: rows.iter().filter_map(event_row).collect(),
        })
    })
}

/// Fires whenever events, notes linked to them or ignored-event settings change.
pub fn watch_events(runtime: &RuntimeHandle, today: NaiveDate) -> Result<Reply<QueryWatch>> {
    runtime.watch_query(EVENT_QUERY.into(), vec![Value::from(today.to_string())])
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
    })
}

/// Shipping's event menu (`useIgnoredEvents`): hide one occurrence, or its whole series.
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

/// Hides an event by its tracking id, or a recurring series by its id.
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

/// Accepts RFC 3339 timestamps and the date-only form all-day events can use.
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

/// An all-day event's days as Calendar reads them, wherever the provider wrote them: its first
/// day and the day after its last, each as that date's UTC midnight.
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
    // An end at midnight is exclusive; one later in the day (EventKit's 23:59:59) is its last day.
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

/// The item time; date precision (week and month buckets, folder grouping) adds the date and,
/// outside the current year, the year.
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

/// A Past notes row's time. An all-day item has no clock time: it shows its date where its
/// bucket needs one, else nothing.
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Grouping {
    #[default]
    Date,
    Folder,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Ordering {
    #[default]
    Newest,
    Oldest,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct View {
    pub grouping: Grouping,
    pub ordering: Ordering,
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
    /// A section's label: Upcoming or Past notes.
    Section {
        label: Arc<str>,
        locale: &'static str,
    },
    /// The Upcoming card.
    Upcoming,
    Heading {
        label: Arc<str>,
        /// Resolved BCP 47 locale for translated headings (`None` for user-named folders).
        locale: Option<&'static str>,
    },
    Item {
        item: usize,
    },
}

/// One day of the Upcoming card, with its items in order.
#[derive(Clone, Debug, PartialEq)]
pub struct UpcomingDay {
    pub date: NaiveDate,
    pub items: Vec<usize>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Timeline {
    pub rows: Vec<Row>,
    pub items: Vec<Item>,
    /// The Upcoming card's days; `None` leaves the section out.
    pub upcoming: Option<Vec<UpcomingDay>>,
    /// The meeting in progress, or else one starting within five minutes.
    pub meeting: Option<usize>,
    pub now: Option<DateTime<Utc>>,
}

impl Timeline {
    /// Items in the order Home shows them: Upcoming, then Past notes.
    pub fn order(&self) -> impl Iterator<Item = usize> + '_ {
        let upcoming = self.upcoming.iter().flatten();
        upcoming
            .flat_map(|day| day.items.iter().copied())
            .chain(self.rows.iter().filter_map(|row| match row {
                Row::Item { item } => Some(*item),
                _ => None,
            }))
    }

    /// The heading of the bucket a row belongs to.
    pub fn heading_for(&self, row: usize) -> Option<(usize, &Arc<str>)> {
        self.rows
            .get(..=row.min(self.rows.len().checked_sub(1)?))?
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, row)| match row {
                Row::Heading { label, .. } => Some((index, label)),
                _ => None,
            })
    }

    /// Shipping's sticky bucket heading while `row` is the first visible row: the heading's row,
    /// its label and the row where the next bucket starts and pushes it out.
    pub fn sticky(&self, row: usize) -> Option<(usize, &Arc<str>, Option<usize>)> {
        let (index, label) = self.heading_for(row)?;
        let end = (index + 1..self.rows.len())
            .find(|next| matches!(self.rows[*next], Row::Heading { .. }));
        end.is_none_or(|end| row < end)
            .then_some((index, label, end))
    }

    /// When the clock next changes what the timeline shows: the next minute, or sooner when an
    /// item starts, ends or comes within five minutes of starting.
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
            for deadline in [Some(start - UPCOMING_WINDOW_MS), Some(start), end]
                .into_iter()
                .flatten()
            {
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

/// Whether a session has no user content and its meeting (or creation time) is already in the past.
///
/// Event-linked notes carry their calendar event's title by default, so title alone does not count
/// as meeting notes taken. Non-event notes with a manually edited title stay visible.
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

/// Whether a session holds nothing but its event's title or a default one.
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
        || title == crate::i18n::t_for(locale, "Untitled")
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
    view: View,
    now: DateTime<Utc>,
    timezone: Option<Tz>,
) -> Timeline {
    build_for_locale(
        sessions,
        events,
        view,
        now,
        timezone,
        crate::i18n::SOURCE_LOCALE,
        |_| false,
    )
}

pub fn build_for_locale(
    sessions: &[SessionSummary],
    events: &EventWindow,
    view: View,
    now: DateTime<Utc>,
    timezone: Option<Tz>,
    locale: &str,
    keep_empty: impl Fn(&SessionId) -> bool,
) -> Timeline {
    let today = local_time(now, timezone).date_naive();
    let last = today + chrono::Days::new(UPCOMING_DAYS);
    let upper = day_start(last, timezone);
    // All-day items hold their days as UTC midnights, so they compare by date: one stays until
    // its last day ends here.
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
    let mut past = Vec::new();
    for (index, session) in sessions.iter().enumerate() {
        // Notes created from a calendar event sit at the event's time, like shipping.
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
        // An all-day note's last day ends at midnight here, as Upcoming reads it.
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
        if ahead(&item, event.all_day) && soon(&item, event.all_day) {
            upcoming.push(items.len());
            items.push(item);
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

    // A meeting in progress leads Today, then soonest first.
    let day = |item: &Item| {
        item.start
            .map_or(today, |start| date(item, start).max(today))
    };
    let leads = |item: &Item| item.start.is_some_and(|start| start <= now) && !all_day(item);
    upcoming.sort_by(|&left, &right| {
        let (left, right) = (&items[left], &items[right]);
        day(left)
            .cmp(&day(right))
            .then_with(|| leads(right).cmp(&leads(left)))
            .then_with(|| left.start.cmp(&right.start))
            .then_with(|| title(left).cmp(title(right)))
    });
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

    // An all-day note has no time of its own, so it goes by its date, at the start of it.
    past.sort_by(|&left, &right| {
        let (left, right) = (&items[left], &items[right]);
        let on = |item: &Item| item.start.map(|start| date(item, start));
        let order = on(left)
            .cmp(&on(right))
            .then_with(|| all_day(right).cmp(&all_day(left)))
            .then_with(|| left.start.cmp(&right.start));
        let order = match view.ordering {
            Ordering::Newest => order.reverse(),
            Ordering::Oldest => order,
        };
        order.then_with(|| title(left).cmp(title(right)))
    });
    let mut buckets: Vec<Bucket> = Vec::new();
    match view.grouping {
        Grouping::Date => {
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
        }
        Grouping::Folder => {
            let mut folders: Vec<(String, Vec<usize>)> = Vec::new();
            for index in past.iter().copied() {
                let Source::Session(session) = items[index].source else {
                    continue;
                };
                let key = folder_label(&sessions[session].folder_path);
                match folders.iter_mut().find(|(folder, _)| *folder == key) {
                    Some((_, members)) => members.push(index),
                    None => folders.push((key, vec![index])),
                }
            }
            folders.sort_by(
                |(left, _), (right, _)| match (left.is_empty(), right.is_empty()) {
                    (true, false) => CmpOrdering::Greater,
                    (false, true) => CmpOrdering::Less,
                    _ => left
                        .to_lowercase()
                        .cmp(&right.to_lowercase())
                        .then(left.cmp(right)),
                },
            );
            let no_folder = crate::i18n::t_resolved_for(locale, "No folder");
            let no_folder_label: Arc<str> = no_folder.text.into();
            buckets = folders
                .into_iter()
                .map(|(folder, items)| {
                    let (label, locale) = if folder.is_empty() {
                        (no_folder_label.clone(), Some(no_folder.locale))
                    } else {
                        (folder.into(), None)
                    };
                    Bucket {
                        label,
                        locale,
                        items,
                    }
                })
                .collect();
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
    if !past.is_empty() {
        rows.push(section("Past notes"));
    }
    for bucket in buckets {
        rows.push(Row::Heading {
            label: bucket.label,
            locale: bucket.locale,
        });
        rows.extend(bucket.items.into_iter().map(|item| Row::Item { item }));
    }

    let meeting = meeting(&items, now, all_day);
    Timeline {
        rows,
        items,
        upcoming,
        meeting,
        now: Some(now),
    }
}

/// Start of a local day.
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

/// The meeting in progress that ends first, or else the next one starting within five minutes.
fn meeting(items: &[Item], now: DateTime<Utc>, all_day: impl Fn(&Item) -> bool) -> Option<usize> {
    let mut active: Option<(usize, DateTime<Utc>)> = None;
    let mut nearest: Option<(usize, i64)> = None;
    for (index, item) in items.iter().enumerate() {
        let Some(start) = item.start else {
            continue;
        };
        if all_day(item) {
            continue;
        }
        if let Some(end) = item.end
            && end > start
            && start <= now
            && now <= end
        {
            if active.is_none_or(|(_, current)| end < current) {
                active = Some((index, end));
            }
            continue;
        }
        let diff = (start - now).num_milliseconds();
        if diff > 0 && diff <= UPCOMING_WINDOW_MS && nearest.is_none_or(|(_, best)| diff < best) {
            nearest = Some((index, diff));
        }
    }
    active
        .map(|(index, _)| index)
        .or(nearest.map(|(index, _)| index))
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
            has_event: false,
            has_content: false,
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
        }
    }

    fn window(events: Vec<TimelineEvent>) -> EventWindow {
        EventWindow {
            events: events.into(),
            connected: false,
        }
    }

    /// Section labels as `##`, Upcoming items as `MM-DD title`, bucket headings as `#`.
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
        let timeline = build(&sessions, &events, View::default(), now, UTC);
        // Today and the three days after it, not just through tomorrow; Prep notes stays out
        // of Past notes until its meeting is over.
        assert_eq!(
            labels(&timeline, &sessions, &events),
            [
                "## Upcoming",
                "11-16 Review",
                "11-17 Prep notes",
                "11-17 Standup",
                "11-19 Planning",
                "## Past notes",
                "# Today",
                "Morning notes",
                "# a week ago",
                "Last week"
            ]
        );
        assert_eq!(timeline.meeting, None);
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
        let timeline = build(&sessions, &events, View::default(), now, UTC);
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
        // The meeting that ends first marks the sidebar badge.
        assert_eq!(timeline.meeting, Some(0));
    }

    /// All-day dates were read as UTC instants, so west of UTC an all-day event left Upcoming
    /// during its own day and a note made from one sat under the day before.
    #[test]
    fn all_day_events_and_their_notes_keep_their_dates_outside_utc() {
        let los_angeles = Some(chrono_tz::America::Los_Angeles);
        // 23:00 on December 10 in Los Angeles.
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
        let timeline = build(&sessions, &events, View::default(), now, los_angeles);
        assert_eq!(
            labels(&timeline, &sessions, &events),
            ["## Upcoming", "12-10 Holiday", "12-11 Retreat notes"]
        );
    }

    /// Empty notes from all-day events were judged past by their bounds as UTC instants: west of
    /// UTC one left during its own day, and one with Outlook's offsetless bounds never left.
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
            let timeline = build(&sessions, &events, View::default(), at(now), los_angeles);
            labels(&timeline, &sessions, &events)
        };
        // The last second of December 10 in Los Angeles, then its midnight.
        assert_eq!(
            shown("2026-12-11T07:59:59Z"),
            ["## Upcoming", "12-10 Holiday", "12-10 Offsite"]
        );
        assert_eq!(shown("2026-12-11T08:00:00Z"), Vec::<String>::new());
    }

    /// Past notes sorted an all-day note by its date's UTC midnight among real times, so west of
    /// UTC its date's heading came twice and its row showed that midnight as a local time.
    #[test]
    fn all_day_past_notes_sit_on_their_own_date_without_a_time() {
        let los_angeles = Some(chrono_tz::America::Los_Angeles);
        // Noon on December 12 in Los Angeles.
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
        let timeline = build(&sessions, &events, View::default(), now, los_angeles);
        assert_eq!(
            labels(&timeline, &sessions, &events),
            [
                "## Past notes",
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
        events_on(Utc::now().date_naive(), statements)
    }

    /// Upcoming's event titles after `statements`, for a viewer whose local date is `today`.
    fn events_on(today: NaiveDate, statements: &[&'static str]) -> Vec<String> {
        use futures::executor::block_on;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        block_on(ready.receive()).unwrap();
        for &statement in statements {
            let reply = runtime.submit(move |services| async move {
                services
                    .executor
                    .execute(statement.into(), vec![])
                    .await
                    .map_err(failure)
            });
            block_on(reply.unwrap().receive()).unwrap();
        }
        let events = block_on(
            load_events(&runtime, CancellationToken::new(), today)
                .unwrap()
                .receive(),
        )
        .unwrap();
        block_on(runtime.shutdown()).unwrap();
        events
            .events
            .iter()
            .map(|event| event.title.to_string())
            .collect()
    }

    /// Upcoming hid every event sharing a note's tracking id, so the same meeting id in another
    /// calendar vanished along with the event the note was made from.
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
            // One note made here from the work event, and one synced from another device for
            // the gym event, whose local event id it never had.
            "INSERT INTO sessions (id, title, event_id, external_event_id, external_provider, event_json)
             VALUES
                ('work-notes', 'Work review', 'evt-work', 'shared', 'google',
                    '{\"tracking_id\":\"shared\",\"calendar_id\":\"cal-work\"}'),
                ('gym-notes', 'Gym', '', 'gym', 'google',
                    '{\"tracking_id\":\"gym\",\"calendar_id\":\"cal-home\"}')",
            // Older notes without the provider's ids: one linked to its event but saved with the
            // tracking id alone, and one saved with its calendar but no event link.
            "INSERT INTO sessions (id, title, event_id, event_json) VALUES
                ('linked-notes', 'Linked work', 'evt-linked-work', '{\"tracking_id\":\"linked\"}'),
                ('saved-notes', 'Saved work', '',
                    '{\"tracking_id\":\"saved\",\"calendar_id\":\"cal-work\"}')",
        ]);
        assert_eq!(titles, ["Home review", "Linked home", "Saved home"]);
    }

    /// Upcoming read 200 events before dropping the finished ones, so a day of finished
    /// meetings hid the next one behind "No upcoming events".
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

    /// Upcoming gave every all-day event a day's grace before its 200-event limit, so all-day
    /// events already over in every timezone could still hide the next meeting.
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

    /// Upcoming cut all-day events at the oldest date current anywhere, up to a day before the
    /// viewer's own: for a UTC viewer at 11:59:59 on December 11, 200 all-day events that ended
    /// at that day's midnight still hid its 14:00 meeting.
    #[test]
    fn all_day_events_over_on_the_viewers_date_do_not_crowd_out_its_meetings() {
        // The viewer's date is a day past the database clock's, so the old cutoff always lags.
        let today = Utc::now().date_naive() + chrono::Days::new(1);
        let titles = events_on(
            today,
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

    /// The event query read an all-day event without an end as over the day before it started,
    /// while Upcoming shows it through its start day.
    #[test]
    fn an_all_day_event_without_an_end_stays_through_its_start_day() {
        let titles = events_after(&[
            "INSERT INTO events (id, title, is_all_day, started_at, ended_at)
             VALUES ('open', 'Open', 1, date('now'), '')",
        ]);
        assert_eq!(titles, ["Open"]);
    }

    #[test]
    fn meetings_within_five_minutes_mark_the_upcoming_meeting() {
        let now = at("2026-11-16T11:55:30Z");
        let events = window(vec![
            event("Soon", "2026-11-16T11:59:00Z", "2026-11-16T12:30:00Z"),
            event("Later", "2026-11-16T12:01:00Z", "2026-11-16T12:30:00Z"),
        ]);
        let timeline = build(&[], &events, View::default(), now, UTC);
        assert_eq!(
            timeline.items[timeline.meeting.unwrap()].start,
            Some(at("2026-11-16T11:59:00Z"))
        );
        // Later comes within five minutes at 11:56.
        assert_eq!(timeline.next_refresh(), Duration::from_secs(30));

        let quiet = build(&[], &EventWindow::default(), View::default(), now, UTC);
        assert_eq!(quiet.meeting, None);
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

        let notes_only = build(&past, &nothing, View::default(), now, UTC);
        assert_eq!(notes_only.upcoming, None);
        assert_eq!(
            labels(&notes_only, &past, &nothing),
            ["## Past notes", "# Today", "Morning notes"]
        );

        let quiet_calendar = build(&[], &connected, View::default(), now, UTC);
        assert_eq!(
            labels(&quiet_calendar, &[], &connected),
            ["## Upcoming", "(nothing upcoming)"]
        );

        assert!(
            build(&[], &nothing, View::default(), now, UTC)
                .rows
                .is_empty()
        );

        let events = window(vec![event(
            "Standup",
            "2026-11-18T09:30:00Z",
            "2026-11-18T09:45:00Z",
        )]);
        assert_eq!(
            labels(
                &build(&[], &events, View::default(), now, UTC),
                &[],
                &events
            ),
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
        let events = EventWindow::default();
        let timeline = build(&sessions, &events, View::default(), now, UTC);
        assert_eq!(
            labels(&timeline, &sessions, &events),
            [
                "## Past notes",
                "# Yesterday",
                "Yesterday note",
                "# 4 days ago",
                "Older"
            ]
        );
        let sticky = |row| {
            timeline
                .sticky(row)
                .map(|(index, label, end)| (index, label.to_string(), end))
        };
        assert_eq!(sticky(0), None);
        assert_eq!(sticky(2), Some((1, "Yesterday".into(), Some(3))));
        assert_eq!(sticky(4), Some((3, "4 days ago".into(), None)));
    }

    #[test]
    fn folder_grouping_sorts_past_notes_with_unfiled_last_and_leaves_upcoming_alone() {
        let now = at("2026-11-16T12:00:00Z");
        let sessions = [
            session("a", "Plain", "2026-11-16T09:00:00Z", ""),
            session("b", "Research one", "2026-11-10T09:00:00Z", "research"),
            session("c", "Admin", "2026-11-11T09:00:00Z", "Admin"),
            session("d", "Research two", "2026-11-12T09:00:00Z", "research"),
            session("e", "Future", "2026-11-18T09:00:00Z", ""),
        ];
        let events = window(vec![event(
            "Review",
            "2026-11-16T14:00:00Z",
            "2026-11-16T15:00:00Z",
        )]);
        let view = View {
            grouping: Grouping::Folder,
            ordering: Ordering::Oldest,
        };
        let timeline = build(&sessions, &events, view, now, UTC);
        assert_eq!(
            labels(&timeline, &sessions, &events),
            [
                "## Upcoming",
                "11-16 Review",
                "11-18 Future",
                "## Past notes",
                "# Admin",
                "Admin",
                "# research",
                "Research one",
                "Research two",
                "# No folder",
                "Plain",
            ]
        );
    }

    #[test]
    fn oldest_first_orders_only_past_notes() {
        let now = at("2026-11-16T12:00:00Z");
        let sessions = [
            session("a", "Late", "2026-11-16T10:00:00Z", ""),
            session("b", "Early", "2026-11-16T08:00:00Z", ""),
        ];
        let events = window(vec![
            event("Review", "2026-11-16T14:00:00Z", "2026-11-16T15:00:00Z"),
            event("Debrief", "2026-11-16T16:00:00Z", "2026-11-16T17:00:00Z"),
        ]);
        let view = View {
            grouping: Grouping::Date,
            ordering: Ordering::Oldest,
        };
        let timeline = build(&sessions, &events, view, now, UTC);
        assert_eq!(
            labels(&timeline, &sessions, &events),
            [
                "## Upcoming",
                "11-16 Review",
                "11-16 Debrief",
                "## Past notes",
                "# Today",
                "Early",
                "Late"
            ]
        );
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
        for (locale, upcoming, past, today) in [
            ("ko", "## 예정", "## 지난 노트", "# 오늘"),
            ("es", "## Próximos", "## Notas anteriores", "# Hoy"),
        ] {
            let timeline = build_for_locale(
                &sessions,
                &events,
                View::default(),
                now,
                UTC,
                locale,
                |_| false,
            );
            assert_eq!(
                labels(&timeline, &sessions, &events),
                [
                    upcoming,
                    "11-16 Review",
                    "11-17 Standup",
                    past,
                    today,
                    "Morning notes",
                    "# a week ago",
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

        let date_timeline = build(&sessions, &events, View::default(), now, UTC);
        assert_eq!(
            labels(&date_timeline, &sessions, &events),
            [
                "## Upcoming",
                "11-16 DEFCON 1",
                "## Past notes",
                "# Today",
                "1:1 Sync",
                "# Yesterday",
                "Scratchpad",
            ]
        );

        let folder_timeline = build(
            &sessions,
            &events,
            View {
                grouping: Grouping::Folder,
                ordering: Ordering::Newest,
            },
            now,
            UTC,
        );
        assert_eq!(
            labels(&folder_timeline, &sessions, &events),
            [
                "## Upcoming",
                "11-16 DEFCON 1",
                "## Past notes",
                "# Work",
                "1:1 Sync",
                "# No folder",
                "Scratchpad"
            ]
        );

        // An empty past event stays visible while actively open/recording, then disappears once left.
        let active_id = SessionId("past-empty".into());
        let kept_while_active = build_for_locale(
            &sessions,
            &events,
            View::default(),
            now,
            UTC,
            crate::i18n::SOURCE_LOCALE,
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
}
