use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    sync::Arc,
};

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Timelike, Utc};
use chrono_tz::Tz;
use desktop_runtime::{CancellationToken, Result, RuntimeHandle, SessionId};
use gpui::{
    Context, Entity, EventEmitter, FocusHandle, Focusable, Hsla, KeyDownEvent, Pixels, Render,
    SharedString, Subscription, Task, WeakEntity, Window, div, prelude::*, px, rgb,
};
use serde_json::{Value, json};
use sqlx::SqliteConnection;

use super::super::{
    calendar_rules::{self, SeriesRules, TemplateRuleChange},
    contacts::avatar,
    mutations::failure,
    series_template_picker::{
        SeriesTemplatePicker, SeriesTemplatePickerEvent, resolve_series_template,
    },
    templates::{self, Library as TemplateLibrary},
};
use crate::ui::a11y::Accessible;
use crate::{
    application::toasts,
    meeting::{
        speaker::{PROFILE_SQL, SelfIdentity, self_display_label},
        widgets::spinner,
    },
    ui::{
        components::{Button, ButtonVariant, floating},
        input::{InputEvent, TextInput, TitleDate},
        theme::{MEDIUM, Theme, radius, theme},
        wrapped_text::wrapped_text,
    },
};

const CONTENT_WIDTH: f32 = 248.;
const ADD_FAILED: &str = "meeting-info-add-participant-failed";
const REMOVE_FAILED: &str = "meeting-info-remove-participant-failed";
const TEMPLATE_FAILED: &str = "meeting-info-default-template-failed";
const DATE_FAILED: &str = "meeting-info-date-failed";
const TEMPLATE_RADIUS: Pixels = px(16.);
const PERSON_ROW_HEIGHT: f32 = 28.;
const PERSON_SLOT: f32 = 20.;
const PERSON_AVATAR: f32 = 18.;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Clock {
    pub use_24_hour_time: bool,
    pub timezone: Option<Tz>,
}

pub(super) const INFO_QUERY: &str = "SELECT s.id, s.folder_path, s.started_at, s.created_at, s.event_json, s.series_id, e.title AS calendar_title, e.started_at AS calendar_start, e.is_all_day AS calendar_all_day,
               COALESCE(e.recurrence_series_id, '') AS event_series_id,
               (SELECT json_group_array(json_object('id', p.id, 'human_id', p.human_id, 'contact', p.contact,
                   'source', p.source, 'name', p.name, 'own_name', p.own_name, 'email', p.email,
                   'avatar', p.avatar))
                FROM (SELECT participant.id, participant.human_id, participant.source, human.id AS contact,
                        COALESCE(NULLIF(human.name, ''), participant.display_name) AS name,
                        COALESCE(human.name, '') AS own_name,
                        COALESCE(NULLIF(human.email, ''), participant.email) AS email,
                        CASE WHEN json_valid(human.metadata_json)
                          THEN json_extract(human.metadata_json, '$.avatarDataUrl') END AS avatar
                      FROM session_participants AS participant
                      LEFT JOIN humans AS human
                        ON human.id = participant.human_id AND human.deleted_at IS NULL
                      WHERE participant.session_id = s.id AND participant.deleted_at IS NULL
                      ORDER BY name, email, participant.id) p) AS participants,
               me.id AS self_human_id, me.name AS self_name, s.owner_user_id AS owner_id,
               (SELECT json_group_array(human.email) FROM humans AS human
                 WHERE human.deleted_at IS NULL AND human.email <> ''
                   AND (human.id = s.owner_user_id OR human.id = me.id)) AS self_emails,
               COALESCE(
                 (SELECT COALESCE(event.participants_json, '[]') FROM events AS event
                   WHERE event.deleted_at IS NULL AND event.id = s.event_id),
                 (SELECT event.participants_json FROM events AS event
                   WHERE event.deleted_at IS NULL AND event.tracking_id_event <> ''
                     AND event.tracking_id_event = CASE WHEN json_valid(s.event_json)
                       THEN json_extract(s.event_json, '$.tracking_id') ELSE '' END
                     AND event.calendar_id = CASE WHEN json_valid(s.event_json)
                       THEN json_extract(s.event_json, '$.calendar_id') ELSE '' END
                   ORDER BY event.started_at, event.id
                   LIMIT 1)) AS attendees
             FROM sessions s
             LEFT JOIN events e ON e.id = s.event_id AND e.deleted_at IS NULL
             LEFT JOIN (SELECT human.id, human.name FROM app_settings AS setting
                 JOIN humans AS human ON human.deleted_at IS NULL AND human.id = CASE
                   WHEN json_valid(setting.value_json) THEN json_extract(setting.value_json, '$')
                   ELSE trim(setting.value_json) END
                 WHERE setting.id = 'self_human_id') AS me ON 1
             WHERE s.id = ?1 AND s.deleted_at IS NULL";

impl Clock {
    fn format(&self, at: DateTime<Utc>, date: bool) -> String {
        let time = if self.use_24_hour_time {
            "%H:%M"
        } else {
            "%-I:%M %p"
        };
        let pattern = if date {
            format!("%b %-d, %Y {time}")
        } else {
            time.to_owned()
        };
        match self.timezone {
            Some(zone) => at.with_timezone(&zone).format(&pattern).to_string(),
            None => at.with_timezone(&Local).format(&pattern).to_string(),
        }
    }

    fn time(&self, at: DateTime<Utc>, locale: &str) -> String {
        let at = match self.timezone {
            Some(zone) => at.with_timezone(&zone).fixed_offset(),
            None => at.with_timezone(&Local).fixed_offset(),
        };
        if self.use_24_hour_time {
            return at.format("%H:%M").to_string();
        }
        let msgid = if at.hour() < 12 {
            "{time} AM"
        } else {
            "{time} PM"
        };
        crate::i18n::tf_for(locale, msgid, &[("time", &at.format("%-I:%M").to_string())])
    }

    pub(super) fn day(&self, at: DateTime<Utc>) -> NaiveDate {
        match self.timezone {
            Some(zone) => at.with_timezone(&zone).date_naive(),
            None => at.with_timezone(&Local).date_naive(),
        }
    }
}

fn parse_time(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|date| date.with_timezone(&Utc))
        .ok()
}

fn event_time(start: &str, end: &str, clock: Clock) -> String {
    let Some(start) = parse_time(start) else {
        return String::new();
    };
    let first = clock.format(start, true);
    match parse_time(end) {
        Some(end) => {
            let same_day = clock.day(start) == clock.day(end);
            format!("{first} to {}", clock.format(end, !same_day))
        }
        None => first,
    }
}

fn parse_local(value: &str) -> Option<DateTime<Utc>> {
    let value = value.trim();
    let naive = ["%Y-%m-%dT%H:%M", "%Y-%m-%d %H:%M", "%Y-%m-%dT%H:%M:%S"]
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(value, format).ok())?;
    Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|local| local.with_timezone(&Utc))
}

fn link_domain(link: &str) -> Option<String> {
    url::Url::parse(link)
        .ok()?
        .host_str()
        .map(|host| host.replacen("www.", "", 1))
}

fn description_parts(description: &str) -> Vec<(String, bool)> {
    let pattern = regex::Regex::new(r#"(?i)https?://[^\s<>"'`]+"#).expect("constant expression");
    let mut parts = Vec::new();
    let mut last = 0;
    for found in pattern.find_iter(description) {
        if found.start() > last {
            parts.push((description[last..found.start()].to_owned(), false));
        }
        let mut url = found.as_str();
        while !url.is_empty() && url::Url::parse(url).is_err() {
            if !url.ends_with(['.', ',', '!', '?', ';', ':', ')', ']', '}']) {
                break;
            }
            url = &url[..url.len() - 1];
        }
        if url.is_empty() || url::Url::parse(url).is_err() {
            parts.push((found.as_str().to_owned(), false));
        } else {
            parts.push((url.to_owned(), true));
            if url.len() < found.as_str().len() {
                parts.push((found.as_str()[url.len()..].to_owned(), false));
            }
        }
        last = found.end();
    }
    if last < description.len() {
        parts.push((description[last..].to_owned(), false));
    }
    parts
}

#[derive(Clone, Debug, Default, PartialEq)]
struct Event {
    title: String,
    started_at: String,
    ended_at: String,
    location: String,
    meeting_link: String,
    description: String,
}

impl Event {
    fn parse(raw: &str) -> Option<Self> {
        let value: Value = serde_json::from_str(raw).ok()?;
        let text = |key: &str| value[key].as_str().unwrap_or_default().to_owned();
        value.is_object().then(|| Self {
            title: text("title"),
            started_at: text("started_at"),
            ended_at: text("ended_at"),
            location: text("location"),
            meeting_link: text("meeting_link"),
            description: text("description"),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Participant {
    id: Arc<str>,
    human: Arc<str>,
    name: Arc<str>,
    own_name: Arc<str>,
    is_me: bool,
    contact: bool,
    avatar: Option<SharedString>,
}

struct People {
    me: SelfIdentity,
    participants: Vec<Participant>,
    attended: bool,
    visible: Vec<(Arc<str>, Arc<str>)>,
}

fn people(row: &Value) -> People {
    let rows: Vec<Value> = row["participants"]
        .as_str()
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default();
    let me = SelfIdentity::from_human(
        row["self_human_id"].as_str().map(str::to_owned),
        row["self_name"].as_str(),
    )
    .with_profile(&row["profile"]);
    let ids: Vec<&str> = [me.human_id.as_deref(), row["owner_id"].as_str()]
        .into_iter()
        .flatten()
        .filter(|id| !id.is_empty())
        .collect();
    let normalized = |email: &str| email.trim().to_lowercase();
    let emails: Vec<String> = row["self_emails"]
        .as_str()
        .and_then(|json| serde_json::from_str::<Vec<String>>(json).ok())
        .unwrap_or_default()
        .iter()
        .map(|email| normalized(email))
        .filter(|email| !email.is_empty())
        .collect();
    let is_me =
        |human: &str, email: &str| ids.contains(&human) || emails.contains(&normalized(email));
    let mut visible = Vec::new();
    let participants = rows
        .iter()
        .filter(|p| p["source"] != "excluded")
        .filter_map(|p| {
            let id = p["id"].as_str()?;
            let human = p["human_id"].as_str().unwrap_or_default();
            let name = p["name"].as_str().unwrap_or_default().trim();
            let email = p["email"].as_str().unwrap_or_default().trim();
            let is_me = is_me(human, email);
            let label = if name.is_empty() { email } else { name };
            if !is_me && !label.is_empty() {
                visible.push((
                    p["contact"].as_str().unwrap_or_default().into(),
                    label.into(),
                ));
            }
            Some(Participant {
                id: id.into(),
                human: human.into(),
                name: name.into(),
                own_name: p["own_name"].as_str().unwrap_or_default().trim().into(),
                is_me,
                contact: p["contact"].as_str().is_some_and(|id| !id.is_empty()),
                avatar: p["avatar"]
                    .as_str()
                    .filter(|avatar| !avatar.is_empty())
                    .map(|avatar| SharedString::from(avatar.to_owned())),
            })
        })
        .collect();
    let attendees: Vec<Value> = row["attendees"]
        .as_str()
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default();
    let current_user = |attendee: &Value| {
        attendee["is_current_user"] == true
            || attendee["is_current_user"] == 1
            || is_me("", attendee["email"].as_str().unwrap_or_default())
    };
    let attended = attendees.iter().any(current_user);
    if visible.is_empty() && !rows.iter().any(|row| row["source"] == "excluded") {
        visible.extend(
            attendees
                .iter()
                .filter(|entry| !current_user(entry))
                .filter_map(|entry| {
                    let name = [entry["name"].as_str(), entry["email"].as_str()]
                        .into_iter()
                        .flatten()
                        .map(str::trim)
                        .find(|s| !s.is_empty())?;
                    Some(("".into(), name.into()))
                }),
        );
    }
    People {
        me,
        participants,
        attended,
        visible,
    }
}

impl Participant {
    fn shown(&self) -> bool {
        self.is_me || !self.name.is_empty()
    }
}

fn series_id<'a>(row: &'a Value, event: &'a Value) -> &'a str {
    [
        row["series_id"].as_str(),
        event["recurrence_series_id"].as_str(),
        row["event_series_id"].as_str(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|id| !id.is_empty())
    .unwrap_or_default()
}

fn day_label(day: NaiveDate) -> String {
    day.format("%b %-d, %Y").to_string()
}

#[derive(Clone, Copy)]
enum AllDay {
    On(NaiveDate),
    From(DateTime<Utc>),
}

impl AllDay {
    fn parse(start: &str) -> Option<Self> {
        match parse_time(start) {
            Some(at) if at.time() != NaiveTime::MIN => Some(Self::From(at)),
            _ => start.get(..10)?.parse().ok().map(Self::On),
        }
    }
}

#[derive(Default)]
pub(super) struct Metadata {
    pub event: Option<SharedString>,
    pub people: Vec<(Arc<str>, Arc<str>)>,
    start: Option<DateTime<Utc>>,
    all_day: Option<AllDay>,
    series_titles: Vec<String>,
}

pub(super) struct Upcoming {
    pub relative: SharedString,
    pub full: SharedString,
}

impl Metadata {
    pub fn from_row(row: &Value) -> Self {
        let event = row["event_json"].as_str().and_then(Event::parse);
        let title = row["calendar_title"]
            .as_str()
            .or_else(|| event.as_ref().map(|e| e.title.as_str()));
        let start = [
            row["calendar_start"].as_str(),
            event.as_ref().map(|e| e.started_at.as_str()),
            row["started_at"].as_str(),
            row["created_at"].as_str(),
        ]
        .into_iter()
        .flatten()
        .find_map(parse_time);
        let details = row["event_json"]
            .as_str()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .unwrap_or_default();
        let all_day = match row["calendar_all_day"].as_i64() {
            Some(all_day) => all_day == 1,
            None => details["is_all_day"] == true,
        }
        .then(|| {
            row["calendar_start"]
                .as_str()
                .or_else(|| details["started_at"].as_str())
                .and_then(AllDay::parse)
        })
        .flatten();
        let series_titles = if series_id(row, &details).is_empty() {
            Vec::new()
        } else {
            [
                row["calendar_title"].as_str(),
                event.as_ref().map(|e| e.title.as_str()),
            ]
            .into_iter()
            .flatten()
            .map(|title| title.trim().to_owned())
            .filter(|title| !title.is_empty())
            .collect()
        };
        Self {
            event: title.map(|s| SharedString::from(s.trim().to_owned())),
            people: people(row).visible,
            start,
            all_day,
            series_titles,
        }
    }

    fn day(&self, clock: Clock) -> Option<NaiveDate> {
        match self.all_day {
            Some(AllDay::On(day)) => Some(day),
            Some(AllDay::From(start)) => Some(clock.day(start)),
            None => self.start.map(|start| clock.day(start)),
        }
    }

    pub fn title_date(&self, title: &str, clock: Clock) -> Option<TitleDate> {
        self.series_titles
            .iter()
            .any(|series| series == title.trim())
            .then(|| {
                Some(TitleDate {
                    title: title.to_owned().into(),
                    date: day_label(self.day(clock)?).into(),
                })
            })
            .flatten()
    }

    pub fn upcoming(&self, clock: Clock, cx: &gpui::App) -> Option<Upcoming> {
        self.upcoming_for(clock, Utc::now(), crate::i18n::current_locale(cx))
    }

    fn upcoming_for(&self, clock: Clock, now: DateTime<Utc>, locale: &str) -> Option<Upcoming> {
        let day = self.day(clock)?;
        let days = (day - clock.day(now)).num_days();
        let time = self
            .start
            .filter(|_| self.all_day.is_none())
            .map(|start| clock.time(start, locale));
        let relative = match (days, &time) {
            (0, Some(time)) => crate::i18n::tf_for(locale, "today at {time}", &[("time", time)]),
            (1, Some(time)) => crate::i18n::tf_for(locale, "tomorrow at {time}", &[("time", time)]),
            (0, None) => crate::i18n::t_static(locale, "Today").to_lowercase(),
            (1, None) => crate::i18n::t_static(locale, "Tomorrow").to_lowercase(),
            (2.., _) => crate::i18n::tf_for(
                locale,
                "in {absDays} days",
                &[("absDays", &days.to_string())],
            ),
            _ => return None,
        };
        let full = match &time {
            Some(time) => crate::i18n::tf_for(
                locale,
                "{day}, {time}",
                &[("day", &day_label(day)), ("time", time)],
            ),
            None => day_label(day),
        };
        Some(Upcoming {
            relative: relative.into(),
            full: full.into(),
        })
    }

    pub fn date(&self, clock: Clock, cx: &gpui::App) -> Option<String> {
        self.date_for(clock, crate::i18n::current_locale(cx))
    }

    fn date_for(&self, clock: Clock, locale: &str) -> Option<String> {
        let start = self.start?;
        let days = (clock.day(start) - clock.day(Utc::now())).num_days();
        let day = match days {
            0 => crate::i18n::t_static(locale, "Today").to_owned(),
            1 => crate::i18n::t_static(locale, "Tomorrow").to_owned(),
            -1 => crate::i18n::t_static(locale, "Yesterday").to_owned(),
            _ => day_label(clock.day(start)),
        };
        Some(crate::i18n::tf_for(
            locale,
            "{day}, {time}",
            &[("day", &day), ("time", &clock.time(start, locale))],
        ))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Candidate {
    id: Arc<str>,
    name: Arc<str>,
    email: Arc<str>,
    phones: Arc<str>,
    job_title: Arc<str>,
}

const CANDIDATES_SQL: &str = "SELECT id, name, email, job_title,
    phone || char(10) || COALESCE((SELECT group_concat(value, char(10)) FROM json_each(
        CASE WHEN json_valid(metadata_json) AND json_type(metadata_json, '$.additionalPhones') = 'array'
        THEN json_extract(metadata_json, '$.additionalPhones') ELSE '[]' END) WHERE type = 'text'), '') AS phones
  FROM humans WHERE deleted_at IS NULL ORDER BY name, email, id LIMIT 5000";

fn candidates(rows: &[Value]) -> Vec<Candidate> {
    let text =
        |row: &Value, key: &str| -> Arc<str> { row[key].as_str().unwrap_or_default().into() };
    rows.iter()
        .map(|row| Candidate {
            id: text(row, "id"),
            name: text(row, "name"),
            email: text(row, "email"),
            phones: text(row, "phones"),
            job_title: text(row, "job_title"),
        })
        .collect()
}

pub(super) fn options(input: &str, humans: &[Candidate], added: &[Arc<str>]) -> Vec<Candidate> {
    let search = input.to_lowercase();
    let mut matches: Vec<Candidate> = humans
        .iter()
        .filter(|human| !added.contains(&human.id))
        .filter(|human| {
            [&human.name, &human.email, &human.phones]
                .iter()
                .any(|field| field.to_lowercase().contains(&search))
        })
        .cloned()
        .collect();
    let trimmed = input.trim();
    if !trimmed.is_empty()
        && !matches
            .iter()
            .any(|human| human.name.to_lowercase() == search)
    {
        matches.insert(
            0,
            Candidate {
                id: "".into(),
                name: trimmed.into(),
                email: "".into(),
                phones: "".into(),
                job_title: "".into(),
            },
        );
    }
    matches
}

pub enum MeetingInfoEvent {
    OpenContact(Arc<str>),
    OpenTemplates,
    DateChanged,
}

struct Pending {
    key: usize,
    human: Option<Arc<str>>,
    name: Arc<str>,
}

struct Removing {
    human: Arc<str>,
    replaced: CancellationToken,
}

struct Adding {
    rows: Vec<Arc<str>>,
    replaced: CancellationToken,
}

struct Failure {
    number: usize,
    text: SharedString,
    locale: &'static str,
}

pub struct MeetingInfo {
    runtime: RuntimeHandle,
    session: SessionId,
    clock: Clock,
    created_at: Arc<str>,
    pending_created_at: Option<Arc<str>>,
    event: Option<Event>,
    series_id: Arc<str>,
    rules: Arc<SeriesRules>,
    templates: Arc<TemplateLibrary>,
    series_templates_loaded: bool,
    template_picker: Entity<SeriesTemplatePicker>,
    focus: FocusHandle,
    template_focus: FocusHandle,
    refocus_template: bool,
    picking_template: bool,
    saving_template: bool,
    stored_participants: Vec<Participant>,
    participants: Vec<Participant>,
    removing: HashMap<Arc<str>, Removing>,
    adding: HashMap<Arc<str>, Adding>,
    refocus: Option<(Arc<str>, FocusHandle)>,
    me: SelfIdentity,
    attended: bool,
    humans: Vec<Candidate>,
    input: Entity<TextInput>,
    dropdown: bool,
    selected: usize,
    pending: Vec<Pending>,
    next_pending: usize,
    date: Option<(Entity<TextInput>, Subscription)>,
    date_error: Option<&'static str>,
    message: Option<crate::i18n::LocalizedText>,
    pub(super) keep_open: bool,
    failure: Option<Failure>,
    failures: usize,
    window: gpui::AnyWindowHandle,
    enriched: HashSet<Arc<str>>,
    enriching: Option<Task<()>>,
    viewer: Option<Arc<str>>,
    remove_focus: RefCell<HashMap<Arc<str>, FocusHandle>>,
    cancel: CancellationToken,
    _watch: Option<Task<()>>,
    _account: Subscription,
    _input: Subscription,
    _template_picker: Subscription,
}

impl EventEmitter<MeetingInfoEvent> for MeetingInfo {}

impl MeetingInfo {
    pub fn new(
        runtime: RuntimeHandle,
        session: SessionId,
        clock: Clock,
        window: gpui::AnyWindowHandle,
        cx: &mut Context<Self>,
    ) -> Self {
        let participants_label = crate::i18n::t("Participants", cx);
        let input = cx.new(|cx| {
            TextInput::new("Add participants", cx)
                .inline()
                .label(participants_label)
        });
        let subscription = cx.subscribe(&input, |this, _, event, cx| match event {
            InputEvent::Changed => {
                this.dropdown = true;
                this.selected = 0;
                this.refocus = None;
                cx.notify();
            }
            InputEvent::Submitted => this.add_selected(cx),
            InputEvent::Rejected => {}
        });
        let account = cx.observe_global::<crate::product::account::Account>(|this, cx| {
            let viewer = crate::product::account::current(cx)
                .user
                .map(|user| user.id);
            if this.viewer != viewer {
                this.me.profile = None;
                this.watch(cx);
                cx.notify();
            }
        });
        let template_picker = cx.new(|cx| {
            SeriesTemplatePicker::new(
                runtime.clone(),
                radius::nested(TEMPLATE_RADIUS, floating::BORDER),
                cx,
            )
            .inline()
        });
        let template_picker_sub = cx.subscribe(&template_picker, |this, _, event, cx| {
            this.picked_template(event, cx)
        });
        let mut this = Self {
            runtime,
            session,
            clock,
            created_at: "".into(),
            pending_created_at: None,
            event: None,
            series_id: "".into(),
            rules: Arc::default(),
            templates: Arc::default(),
            series_templates_loaded: false,
            template_picker,
            focus: cx.focus_handle(),
            template_focus: cx.focus_handle(),
            refocus_template: false,
            picking_template: false,
            saving_template: false,
            stored_participants: Vec::new(),
            participants: Vec::new(),
            removing: HashMap::new(),
            adding: HashMap::new(),
            refocus: None,
            me: SelfIdentity::default(),
            attended: false,
            humans: Vec::new(),
            input,
            dropdown: false,
            selected: 0,
            pending: Vec::new(),
            next_pending: 0,
            date: None,
            date_error: None,
            message: None,
            keep_open: false,
            failure: None,
            failures: 0,
            window,
            enriched: HashSet::new(),
            enriching: None,
            viewer: None,
            remove_focus: RefCell::default(),
            cancel: CancellationToken::new(),
            _watch: None,
            _account: account,
            _input: subscription,
            _template_picker: template_picker_sub,
        };
        this.watch(cx);
        this.load_humans(cx);
        this
    }

    pub(super) fn cancel_on_drop(&self) -> Subscription {
        let cancel = self.cancel.clone();
        Subscription::new(move || cancel.cancel())
    }

    pub(super) fn details_failed(&self) -> bool {
        self.message.is_some()
    }

    pub fn set_clock(&mut self, clock: Clock, cx: &mut Context<Self>) {
        self.clock = clock;
        cx.notify();
    }

    fn watch(&mut self, cx: &mut Context<Self>) {
        self.viewer = crate::product::account::current(cx)
            .user
            .map(|user| user.id);
        let reply = self.runtime.follow_query(
            format!("SELECT info.*, {PROFILE_SQL} AS profile FROM ({INFO_QUERY}) info"),
            vec![json!(self.session), json!(self.viewer)],
        );
        self._watch = Some(cx.spawn(async move |this, cx| {
            let Ok(mut watch) = async { reply?.receive().await }.await else {
                return;
            };
            loop {
                let rows = watch.snapshots.borrow_and_update().rows.clone();
                let terminal = watch
                    .terminal_error()
                    .or_else(|| watch.errors.try_recv().ok());
                if this
                    .update(cx, |this, cx| {
                        if let Some(error) = &terminal {
                            tracing::debug!(%error, "meeting info could not be loaded");
                            this.message = Some(crate::i18n::t_resolved(super::DETAILS_FAILED, cx));
                        } else if let Some(row) = rows.first() {
                            this.apply(row, cx);
                        }
                        cx.notify();
                    })
                    .is_err()
                    || terminal.is_some()
                    || watch.snapshots.changed().await.is_err()
                {
                    break;
                }
            }
            let _ = watch.unsubscribe().await;
        }));
    }

    fn apply(&mut self, row: &Value, cx: &mut Context<Self>) {
        let created = row["created_at"].as_str().unwrap_or_default();
        if self.pending_created_at.as_deref() == Some(created) {
            self.pending_created_at = None;
        }
        self.created_at = created.into();
        let event_json = row["event_json"].as_str().unwrap_or_default();
        self.event = Event::parse(event_json);
        let event_value: Value = serde_json::from_str(event_json).unwrap_or(Value::Null);
        let series: Arc<str> = series_id(row, &event_value).into();
        let series_changed = self.series_id != series;
        self.series_id = series;
        if self.series_id.is_empty() {
            self.picking_template = false;
        } else if series_changed || !self.series_templates_loaded {
            self.load_series_templates(cx);
        }
        let people = people(row);
        self.me = people.me;
        self.stored_participants = people.participants;
        self.list_participants();
        self.attended = people.attended;
        self.remove_focus.borrow_mut().retain(|id, _| {
            self.stored_participants.iter().any(|participant| {
                &participant.id == id && !participant.is_me && participant.shown()
            })
        });
        let added: Vec<Arc<str>> = self.participants.iter().map(|p| p.human.clone()).collect();
        self.pending.retain(|pending| {
            pending
                .human
                .as_ref()
                .is_none_or(|human| !added.contains(human))
        });
        self.enrich(cx);
    }

    fn list_participants(&mut self) {
        self.participants = self
            .stored_participants
            .iter()
            .filter(|participant| !self.removing.contains_key(&participant.id))
            .cloned()
            .collect();
    }

    fn enrich(&mut self, cx: &mut Context<Self>) {
        let described = self.event.as_ref().is_some_and(|event| {
            !event.title.trim().is_empty() || !event.description.trim().is_empty()
        });
        if self.enriching.is_some() || !described {
            return;
        }
        let humans: Vec<Arc<str>> = self
            .participants
            .iter()
            .filter(|participant| !participant.is_me && participant.contact)
            .map(|participant| participant.human.clone())
            .collect();
        let humans: Vec<Arc<str>> = humans
            .into_iter()
            .filter(|human| self.enriched.insert(human.clone()))
            .collect();
        if humans.is_empty() {
            return;
        }
        let runtime = self.runtime.clone();
        let session = self.session.clone();
        self.enriching = Some(cx.spawn(async move |this, cx| {
            for human in humans {
                crate::log_err!(
                    super::event_contacts::enhance(&runtime, session.clone(), human.to_string())
                        .await
                );
            }
            let _ = this.update(cx, |this, cx| {
                this.enriching = None;
                this.enrich(cx);
            });
        }));
    }

    fn load_series_templates(&mut self, cx: &mut Context<Self>) {
        let reply = self
            .runtime
            .read(self.cancel.clone(), |services| async move {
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
                Ok((
                    Arc::new(SeriesRules::from_rows(&rules)),
                    Arc::new(templates::decode_library(&templates)),
                ))
            });
        cx.spawn(async move |this, cx| {
            if let Ok((rules, templates)) = async { reply?.receive().await }.await {
                let _ = this.update(cx, |this, cx| {
                    this.rules = rules;
                    this.templates = templates;
                    this.series_templates_loaded = true;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn open_template_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saving_template || self.series_id.is_empty() {
            return;
        }
        self.picking_template = true;
        let current = self.rules.template(&self.series_id).cloned();
        let cached = self.series_templates_loaded.then(|| self.templates.clone());
        self.template_picker
            .update(cx, |picker, cx| picker.open(current, cached, window, cx));
        cx.notify();
    }

    fn close_template_picker(&mut self, cx: &mut Context<Self>) {
        self.picking_template = false;
        self.refocus_template = true;
        cx.notify();
    }

    fn picked_template(&mut self, event: &SeriesTemplatePickerEvent, cx: &mut Context<Self>) {
        match event {
            SeriesTemplatePickerEvent::Choose(chosen) => {
                self.close_template_picker(cx);
                let change = match chosen {
                    Some(template_id) => TemplateRuleChange::Set(template_id.clone()),
                    None => TemplateRuleChange::Clear,
                };
                self.save_series_template(change, cx);
            }
            SeriesTemplatePickerEvent::SeeAll => {
                self.picking_template = false;
                cx.emit(MeetingInfoEvent::OpenTemplates);
            }
            SeriesTemplatePickerEvent::Dismiss => self.close_template_picker(cx),
        }
        cx.notify();
    }

    fn save_series_template(&mut self, change: TemplateRuleChange, cx: &mut Context<Self>) {
        if self.series_id.is_empty() {
            return;
        }
        self.saving_template = true;
        self.failure = None;
        let runtime = self.runtime.clone();
        let series = self.series_id.clone();
        let window = self.window;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = async {
                calendar_rules::update_template(&runtime, series, change)?
                    .receive()
                    .await
            }
            .await;
            let failed = result.is_err();
            let _ = this.update(cx, |this, cx| {
                this.saving_template = false;
                if !failed {
                    this.load_series_templates(cx);
                }
                cx.notify();
            });
            if let Err(error) = result {
                cx.update(|cx| {
                    let (error, _) = crate::i18n::action_error(&error, cx);
                    fail(
                        window,
                        TEMPLATE_FAILED,
                        crate::i18n::tf_resolved(
                            "Could not update default template: {error}",
                            &[("error", &error)],
                            cx,
                        ),
                        &this,
                        cx,
                    )
                });
            }
        })
        .detach();
    }

    fn load_humans(&mut self, cx: &mut Context<Self>) {
        let reply = self
            .runtime
            .read(self.cancel.clone(), |services| async move {
                services
                    .executor
                    .execute(CANDIDATES_SQL.into(), vec![])
                    .await
                    .map_err(failure)
            });
        cx.spawn(async move |this, cx| {
            if let Ok(rows) = async { reply?.receive().await }.await {
                let _ = this.update(cx, |this, cx| {
                    this.humans = candidates(&rows);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn options(&self, cx: &gpui::App) -> Vec<Candidate> {
        let added: Vec<Arc<str>> = self.participants.iter().map(|p| p.human.clone()).collect();
        options(&self.input.read(cx).buffer.text, &self.humans, &added)
    }

    fn add_selected(&mut self, cx: &mut Context<Self>) {
        if self.input.read(cx).buffer.text.trim().is_empty() {
            return;
        }
        let options = self.options(cx);
        if let Some(option) = options.get(self.selected.min(options.len().saturating_sub(1))) {
            self.add(option.clone(), cx);
        }
    }

    fn reset_input(&mut self, cx: &mut Context<Self>) {
        self.input
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        self.dropdown = false;
        self.selected = 0;
        cx.notify();
    }

    fn add(&mut self, option: Candidate, cx: &mut Context<Self>) {
        let key = self.next_pending;
        self.next_pending += 1;
        self.failure = None;
        let new = option.id.is_empty();
        let replaced = CancellationToken::new();
        let row: Arc<str> = uuid::Uuid::new_v4().to_string().into();
        if !new {
            let mut rows = self.cancel_add(&option.id);
            rows.push(row.clone());
            self.removing.retain(|id, removing| {
                if removing.human != option.id {
                    return true;
                }
                removing.replaced.cancel();
                rows.push(id.clone());
                false
            });
            self.adding.insert(
                option.id.clone(),
                Adding {
                    rows,
                    replaced: replaced.clone(),
                },
            );
            self.list_participants();
        }
        self.pending.push(Pending {
            key,
            human: (!new).then(|| option.id.clone()),
            name: option.name.clone(),
        });
        self.reset_input(cx);
        let reply = add_participant(
            &self.runtime,
            self.session.clone(),
            row,
            (!new).then(|| option.id.clone()),
            option.name.clone(),
        );
        let window = self.window;
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            if replaced.is_cancelled() {
                crate::log_err!(result);
                return;
            }
            let error = result.as_ref().err().cloned();
            let _ = this.update(cx, |this, cx| {
                let added: Vec<Arc<str>> =
                    this.participants.iter().map(|p| p.human.clone()).collect();
                this.pending.retain_mut(|pending| {
                    if pending.key != key {
                        return true;
                    }
                    pending.human = result.as_ref().ok().cloned();
                    pending
                        .human
                        .as_ref()
                        .is_some_and(|human| !added.contains(human))
                });
                if result.is_ok() && new {
                    this.load_humans(cx);
                }
                cx.notify();
            });
            if let Some(error) = error {
                cx.update(|cx| {
                    let (error, _) = crate::i18n::action_error(&error, cx);
                    fail(
                        window,
                        ADD_FAILED,
                        crate::i18n::tf_resolved(
                            "Could not add participant: {error}",
                            &[("error", &error)],
                            cx,
                        ),
                        &this,
                        cx,
                    )
                });
            }
        })
        .detach();
        cx.notify();
    }

    fn remove(&mut self, participant: Participant, cx: &mut Context<Self>) {
        let Participant { id, human, .. } = participant;
        if self.removing.contains_key(&id) {
            return;
        }
        let replaced = CancellationToken::new();
        let mut rows = if self
            .adding
            .get(&human)
            .is_some_and(|adding| adding.rows.contains(&id))
        {
            self.cancel_add(&human)
        } else {
            Vec::new()
        };
        rows.push(id);
        for row in &rows {
            self.removing.insert(
                row.clone(),
                Removing {
                    human: human.clone(),
                    replaced: replaced.clone(),
                },
            );
        }
        self.refocus = None;
        self.failure = None;
        self.list_participants();
        let reply = remove_participant(&self.runtime, self.session.clone(), rows.clone(), human);
        let window = self.window;
        cx.spawn(async move |this, cx| {
            let result = async { reply?.receive().await }.await;
            if replaced.is_cancelled() {
                crate::log_err!(result);
                return;
            }
            let _ = this.update(cx, |this, cx| {
                this.removing.retain(|id, _| !rows.contains(id));
                if result.is_ok() {
                    this.stored_participants.retain(|p| !rows.contains(&p.id));
                }
                this.list_participants();
                cx.notify();
            });
            if let Err(error) = result {
                cx.update(|cx| {
                    let (error, _) = crate::i18n::action_error(&error, cx);
                    fail(
                        window,
                        REMOVE_FAILED,
                        crate::i18n::tf_resolved(
                            "Could not remove participant: {error}",
                            &[("error", &error)],
                            cx,
                        ),
                        &this,
                        cx,
                    )
                });
                let _ = window.update(cx, |_, window, cx| {
                    this.update(cx, |this, cx| this.return_focus(&rows, window, cx))
                });
            }
        })
        .detach();
        cx.notify();
    }

    fn cancel_add(&mut self, human: &Arc<str>) -> Vec<Arc<str>> {
        let Some(adding) = self.adding.remove(human) else {
            return Vec::new();
        };
        adding.replaced.cancel();
        self.pending
            .retain(|pending| pending.human.as_ref() != Some(human));
        adding.rows
    }

    fn return_focus(&mut self, rows: &[Arc<str>], window: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, moved_to)) = self.refocus.take_if(|(removed, _)| rows.contains(removed))
            && moved_to.is_focused(window)
            && let Some(participant) = self
                .participants
                .iter()
                .find(|p| rows.contains(&p.id) && !p.is_me && p.shown())
        {
            self.remove_focus
                .borrow_mut()
                .entry(participant.id.clone())
                .or_insert_with(|| cx.focus_handle())
                .focus(window, cx);
        }
    }

    fn edit_date(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let value = parse_time(self.shown_created_at())
            .map(|at| {
                at.with_timezone(&Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_default();
        let date_label = crate::i18n::t("Date", cx);
        let input = cx.new(|cx| {
            let mut input = TextInput::new("", cx).inline().label(date_label);
            input.set_text(value, cx);
            input
        });
        let subscription = cx.subscribe(&input, |this, _, event, cx| match event {
            InputEvent::Submitted => this.save_date(cx),
            _ => {
                this.validate_date(cx);
                cx.notify();
            }
        });
        cx.focus_view(&input, window);
        self.date = Some((input, subscription));
        self.date_error = None;
        cx.notify();
    }

    fn validate_date(&mut self, cx: &gpui::App) -> Option<DateTime<Utc>> {
        let text = self
            .date
            .as_ref()
            .map(|(input, _)| input.read(cx).buffer.text.clone())
            .unwrap_or_default();
        let parsed = parse_local(&text);
        self.date_error = if text.trim().is_empty() {
            Some("Date and time are required")
        } else if parsed.is_none() {
            Some("Enter a valid date and time")
        } else {
            None
        };
        parsed
    }

    fn save_date(&mut self, cx: &mut Context<Self>) {
        let Some(at) = self.validate_date(cx) else {
            cx.notify();
            return;
        };
        let value: Arc<str> = at
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            .into();
        self.date = None;
        self.failure = None;
        self.pending_created_at = Some(value.clone());
        let session = self.session.clone();
        let reply = self.runtime.submit(move |services| async move {
            let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
            services
                .executor
                .execute(
                    "UPDATE sessions SET created_at = ?, updated_at = ? WHERE id = ? AND deleted_at IS NULL"
                        .into(),
                    vec![json!(value), json!(now), json!(session)],
                )
                .await
                .map_err(failure)?;
            Ok(())
        });
        let window = self.window;
        cx.spawn(async move |this, cx| {
            let saved = async { reply?.receive().await }.await;
            let _ = this.update(cx, |this, cx| match saved {
                Ok(()) => cx.emit(MeetingInfoEvent::DateChanged),
                Err(_) => {
                    this.pending_created_at = None;
                    cx.notify();
                }
            });
            if saved.is_err() {
                cx.update(|cx| {
                    let message = crate::i18n::t_resolved("Could not update the note date.", cx);
                    fail(window, DATE_FAILED, message, &this, cx)
                });
            }
        })
        .detach();
        cx.notify();
    }

    fn shown_created_at(&self) -> &str {
        self.pending_created_at
            .as_deref()
            .unwrap_or(&self.created_at)
    }

    fn input_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.input.focus_handle(cx).is_focused(window) {
            return;
        }
        let empty = self.input.read(cx).buffer.text.is_empty();
        let count = self.options(cx).len();
        match event.keystroke.key.as_str() {
            "down" => self.selected = (self.selected + 1).min(count.saturating_sub(1)),
            "up" => self.selected = self.selected.saturating_sub(1),
            "escape" if !empty || self.dropdown => self.reset_input(cx),
            "tab" if !empty => self.add_selected(cx),
            "backspace" if empty => {
                if let Some(last) = self
                    .participants
                    .iter()
                    .rfind(|participant| !participant.is_me && participant.shown())
                    .cloned()
                {
                    self.remove(last, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn tab_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key != "tab" {
            return;
        }
        self.refocus = None;
        let input = self.input.focus_handle(cx);
        if input.is_focused(window) && !self.input.read(cx).buffer.text.is_empty() {
            return;
        }
        let mut stops = Vec::new();
        if self.event.is_some() && !self.series_id.is_empty() {
            stops.push(self.template_focus.clone());
        }
        stops.extend(self.remove_stops().into_iter().map(|(_, focus)| focus));
        stops.push(input);
        let count = stops.len();
        let next = match (
            stops.iter().position(|stop| stop.is_focused(window)),
            event.keystroke.modifiers.shift,
        ) {
            (Some(index), false) => (index + 1) % count,
            (Some(index), true) => (index + count - 1) % count,
            (None, false) => 0,
            (None, true) => count - 1,
        };
        stops[next].focus(window, cx);
        cx.stop_propagation();
    }

    fn remove_stops(&self) -> Vec<(Arc<str>, FocusHandle)> {
        let remove = self.remove_focus.borrow();
        self.participants
            .iter()
            .filter(|participant| !participant.is_me && participant.shown())
            .filter_map(|participant| {
                remove
                    .get(&participant.id)
                    .map(|focus| (participant.id.clone(), focus.clone()))
            })
            .collect()
    }

    fn date_key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key == "escape" && self.date.is_some() {
            self.date = None;
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn date_editor(&self, colors: Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let muted = colors.muted_foreground;
        if let Some((input, _)) = &self.date {
            let dark = colors.background.l < 0.5;
            return div()
                .flex()
                .flex_col()
                .gap_2()
                .capture_key_down(cx.listener(Self::date_key))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .h(px(28.))
                                .w_full()
                                .flex()
                                .items_center()
                                .text_sm()
                                .line_height(px(20.))
                                .child(input.clone()),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_shrink_0()
                                .items_center()
                                .justify_end()
                                .child({
                                    let cancel_date =
                                        crate::i18n::t_resolved("Cancel date edit", cx);
                                    round_button("cancel-date-edit", "editor/XIcon.svg", colors)
                                        .a11y_button(cancel_date.text)
                                        .a11y_language(cancel_date.locale)
                                        .hover(move |style| {
                                            style
                                                .bg(rgb(if dark { 0x450a0a } else { 0xfef2f2 }))
                                                .text_color(rgb(if dark {
                                                    0xfca5a5
                                                } else {
                                                    0xdc2626
                                                }))
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.date = None;
                                            cx.notify();
                                        }))
                                })
                                .child({
                                    let save_date = crate::i18n::t_resolved("Save date", cx);
                                    round_button("save-date", "editor/CheckIcon.svg", colors)
                                        .a11y_button(save_date.text)
                                        .a11y_language(save_date.locale)
                                        .when(self.date_error.is_some(), |button| {
                                            button.opacity(0.5)
                                        })
                                        .hover(move |style| {
                                            style
                                                .bg(rgb(if dark { 0x052e16 } else { 0xf0fdf4 }))
                                                .text_color(rgb(if dark {
                                                    0x86efac
                                                } else {
                                                    0x16a34a
                                                }))
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| this.save_date(cx)))
                                }),
                        ),
                )
                .when_some(self.date_error, |view, error| {
                    let error = crate::i18n::t_resolved(error, cx);
                    view.child(crate::i18n::locale_scope(
                        "date-error-locale",
                        error.locale,
                        div()
                            .id("date-error")
                            .a11y_status(error.text, true)
                            .text_xs()
                            .text_color(colors.alert_foreground)
                            .child(error.text),
                    ))
                })
                .into_any_element();
        }
        let date = parse_time(self.shown_created_at())
            .map(|at| self.clock.format(at, true))
            .unwrap_or_else(|| crate::i18n::t("Unknown date", cx).to_owned());
        let edit_date = crate::i18n::t_resolved("Edit date", cx);
        div()
            .h(px(28.))
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .child(
                div()
                    .id("meeting-date")
                    .a11y_text(date.clone())
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .line_height(px(20.))
                    .text_color(muted)
                    .child(date),
            )
            .child(
                round_button("edit-date", "workspace/PencilIcon.svg", colors)
                    .a11y_button(edit_date.text)
                    .a11y_language(edit_date.locale)
                    .hover(move |style| style.bg(colors.accent).text_color(colors.foreground))
                    .on_click(cx.listener(|this, _, window, cx| this.edit_date(window, cx))),
            )
            .into_any_element()
    }

    fn event_display(
        &self,
        event: &Event,
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let muted = colors.muted_foreground;
        let location = (!event.location.is_empty() && url::Url::parse(&event.location).is_err())
            .then(|| event.location.clone());
        let link = (!event.meeting_link.is_empty()).then(|| event.meeting_link.clone());
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .min_w_0()
                    .text_base()
                    .font_weight(MEDIUM)
                    .text_color(colors.foreground)
                    .child(if event.title.is_empty() {
                        "Untitled Event".to_owned()
                    } else {
                        event.title.clone()
                    }),
            )
            .child(separator(colors))
            .when_some(location, |view, location| {
                view.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_sm()
                        .line_height(px(20.))
                        .text_color(muted)
                        .child(icon("workspace/MapPinIcon.svg", 16., muted))
                        .child(div().min_w_0().child(location)),
                )
            })
            .when_some(link, |view, link| {
                let domain = link_domain(&link).unwrap_or_else(|| "Meeting link".into());
                view.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .min_w_0()
                                .items_center()
                                .gap_2()
                                .text_sm()
                                .line_height(px(20.))
                                .text_color(muted)
                                .child(platform_icon(&link, muted))
                                .child(div().min_w_0().truncate().child(domain)),
                        )
                        .child(
                            Button::new("join-meeting", ButtonVariant::Primary, &colors)
                                .a11y_link("Join")
                                .child("Join")
                                .on_click(move |_, _, cx| cx.open_url(&link)),
                        ),
                )
            })
            .when(!event.started_at.is_empty(), |view| {
                view.child(
                    div()
                        .text_sm()
                        .line_height(px(20.))
                        .text_color(muted)
                        .child(event_time(&event.started_at, &event.ended_at, self.clock)),
                )
            })
            .when(!self.series_id.is_empty(), |view| {
                view.child(self.series_template(colors, cx))
            })
            .child(self.participants_view(colors, window, cx))
            .when(!event.description.is_empty(), |view| {
                view.child(separator(colors))
                    .child(description(&event.description, colors))
            })
            .into_any_element()
    }

    fn series_template(&self, colors: Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let trigger = self.series_template_button(colors, cx);
        if !self.picking_template {
            return trigger.into_any_element();
        }
        div()
            .flex()
            .flex_col()
            .rounded(TEMPLATE_RADIUS)
            .border_1()
            .border_color(colors.border)
            .bg(colors.popover)
            .overflow_hidden()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" && this.picking_template {
                    this.close_template_picker(cx);
                    cx.stop_propagation();
                }
            }))
            .child(trigger)
            .child(self.template_picker.clone())
            .into_any_element()
    }

    fn series_template_button(
        &self,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let expanded = self.picking_template;
        let active = resolve_series_template(&self.rules, &self.templates, &self.series_id);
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
        div()
            .id("meeting-info-series-template")
            .a11y_button(a11y_text)
            .a11y_language(a11y_locale)
            .aria_expanded(expanded)
            .track_focus(&self.template_focus)
            .tab_index(0)
            .w_full()
            .min_h(px(32.))
            .px_3()
            .flex()
            .items_center()
            .gap_2()
            .bg(colors.secondary)
            .text_color(colors.secondary_foreground)
            .text_xs()
            .font_weight(MEDIUM)
            .cursor_pointer()
            .when_else(
                expanded,
                |trigger| trigger.border_b_1().border_color(colors.border),
                |trigger| trigger.rounded(radius::FULL),
            )
            .hover(move |style| style.bg(colors.secondary.opacity(0.8)))
            .focus_visible(move |style| style.bg(colors.accent))
            .child(if self.saving_template {
                spinner(
                    "meeting-info-saving-template",
                    14.,
                    colors.secondary_foreground,
                )
                .into_any_element()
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
                if expanded {
                    "ArrowUp01Icon.svg"
                } else {
                    "ArrowDown01Icon.svg"
                },
                14.,
                colors.secondary_foreground,
            ))
            .on_key_down(|event: &KeyDownEvent, _, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    cx.stop_propagation();
                }
            })
            .on_click(cx.listener(|this, _, window, cx| {
                if this.picking_template {
                    this.close_template_picker(cx);
                } else {
                    this.open_template_picker(window, cx);
                }
            }))
    }

    fn person_row(
        &self,
        key: SharedString,
        label: SharedString,
        avatar: gpui::AnyElement,
        open: Option<Arc<str>>,
        remove: Option<Participant>,
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let group = SharedString::from(format!("participant-row:{key}"));
        let name = div()
            .id(SharedString::from(format!("participant:{key}")))
            .flex_1()
            .min_w_0()
            .truncate()
            .text_sm()
            .line_height(px(20.))
            .text_color(colors.popover_foreground)
            .child(label.clone());
        let name = match open {
            Some(human) => name
                .a11y_button(label.clone())
                .when(!human.is_empty(), |name| name.cursor_pointer())
                .on_click(cx.listener(move |_, _, _, cx| {
                    if !human.is_empty() {
                        cx.emit(MeetingInfoEvent::OpenContact(human.clone()))
                    }
                })),
            None => name.a11y_text(label.clone()),
        };
        let slot = match remove {
            Some(participant) => {
                let focus = self
                    .remove_focus
                    .borrow_mut()
                    .entry(participant.id.clone())
                    .or_insert_with(|| cx.focus_handle())
                    .clone();
                let revealed = focus.is_focused(window) && window.last_input_was_keyboard();
                div()
                    .id(SharedString::from(format!("remove-participant:{key}")))
                    .a11y_button(crate::i18n::tf("Remove {0}", &[("0", label.as_ref())], cx))
                    .track_focus(&focus)
                    .tab_index(0)
                    .relative()
                    .size_full()
                    .rounded(radius::FULL)
                    .cursor_pointer()
                    .hover(move |style| style.bg(colors.accent))
                    .focus_visible(move |style| style.bg(colors.accent))
                    .on_key_down(|event: &KeyDownEvent, _, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            cx.stop_propagation();
                        }
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        let stops = this.remove_stops();
                        let index = stops.iter().position(|(id, focus)| {
                            *id == participant.id && focus.is_focused(window)
                        });
                        this.remove(participant.clone(), cx);
                        if let Some(index) = index {
                            let left = this.remove_stops();
                            let listed = |(id, _): &&(Arc<str>, FocusHandle)| {
                                left.iter().any(|(other, _)| other == id)
                            };
                            let next = stops[index..]
                                .iter()
                                .find(listed)
                                .or_else(|| stops[..index].iter().rfind(listed))
                                .map(|(_, focus)| focus.clone())
                                .unwrap_or_else(|| this.input.focus_handle(cx));
                            next.focus(window, cx);
                            this.refocus = Some((participant.id.clone(), next));
                        }
                    }))
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(revealed, |view| view.opacity(0.))
                            .group_hover(group.clone(), |style| style.opacity(0.))
                            .child(avatar),
                    )
                    .child(
                        div()
                            .absolute()
                            .inset_0()
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(!revealed, |view| view.opacity(0.))
                            .group_hover(group.clone(), |style| style.opacity(1.))
                            .child(icon("editor/XIcon.svg", 12., colors.foreground)),
                    )
                    .into_any_element()
            }
            None => div()
                .flex()
                .items_center()
                .justify_center()
                .child(avatar)
                .into_any_element(),
        };
        div()
            .group(group)
            .relative()
            .h(px(PERSON_ROW_HEIGHT))
            .pl(px(PERSON_SLOT + 8.))
            .flex()
            .items_center()
            .child(name)
            .child(
                div()
                    .absolute()
                    .left_0()
                    .top(px((PERSON_ROW_HEIGHT - PERSON_SLOT) / 2.))
                    .size(px(PERSON_SLOT))
                    .child(slot),
            )
            .into_any_element()
    }

    fn self_row(
        &self,
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        if !self.attended
            || self
                .participants
                .iter()
                .any(|participant| participant.is_me)
        {
            return None;
        }
        let label = SharedString::from(self_display_label(self.me.display_name(), cx));
        let avatar = avatar::facehash(&label, PERSON_AVATAR).into_any_element();
        Some(self.person_row(
            "self".into(),
            label,
            avatar,
            self.me.human_id.as_deref().map(Into::into),
            None,
            colors,
            window,
            cx,
        ))
    }

    fn participants_view(
        &self,
        colors: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let options = self.options(cx);
        let typed = !self.input.read(cx).buffer.text.trim().is_empty();
        let selected = self.selected.min(options.len().saturating_sub(1));
        let rows: Vec<gpui::AnyElement> = self
            .participants
            .iter()
            .filter(|participant| participant.shown())
            .map(|participant| {
                let name: SharedString = if participant.is_me {
                    let own = participant.own_name.as_ref();
                    self_display_label(self.me.display_name().or(Some(own)), cx).into()
                } else {
                    participant.name.clone().into()
                };
                let avatar = avatar::person(participant.avatar.as_ref(), &name, PERSON_AVATAR)
                    .into_any_element();
                self.person_row(
                    participant.id.to_string().into(),
                    name,
                    avatar,
                    Some(participant.human.clone()),
                    (!participant.is_me).then(|| participant.clone()),
                    colors,
                    window,
                    cx,
                )
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(separator(colors))
            .child(
                div()
                    .relative()
                    .capture_key_down(cx.listener(Self::input_key))
                    .child(
                        div()
                            .id("participants-field")
                            .w_full()
                            .flex()
                            .flex_col()
                            .children(self.self_row(colors, window, cx))
                            .children(rows)
                            .children(
                                self.pending
                                    .iter()
                                    .filter(|pending| {
                                        pending.human.as_ref().is_none_or(|human| {
                                            !self.participants.iter().any(|p| &p.human == human)
                                        })
                                    })
                                    .map(|pending| {
                                        div()
                                            .id(("pending-participant", pending.key))
                                            .a11y_text(format!("Adding {}", pending.name))
                                            .h(px(PERSON_ROW_HEIGHT))
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .opacity(0.6)
                                            .text_sm()
                                            .line_height(px(20.))
                                            .text_color(colors.popover_foreground)
                                            .child(
                                                div()
                                                    .size(px(PERSON_SLOT))
                                                    .flex()
                                                    .flex_shrink_0()
                                                    .items_center()
                                                    .justify_center()
                                                    .child(spinner(
                                                        SharedString::from(format!(
                                                            "pending-spinner-{}",
                                                            pending.key
                                                        )),
                                                        12.,
                                                        colors.muted_foreground,
                                                    )),
                                            )
                                            .child(
                                                div().min_w_0().truncate().child(
                                                    SharedString::from(pending.name.clone()),
                                                ),
                                            )
                                    }),
                            )
                            .child(
                                div()
                                    .id("participants-input")
                                    .min_h(px(PERSON_ROW_HEIGHT))
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .cursor_text()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        cx.focus_view(&this.input, window);
                                        this.dropdown = true;
                                    }))
                                    .child(
                                        div()
                                            .size(px(PERSON_SLOT))
                                            .flex()
                                            .flex_shrink_0()
                                            .items_center()
                                            .justify_center()
                                            .child(icon(
                                                "workspace/PlusIcon.svg",
                                                14.,
                                                colors.muted_foreground,
                                            )),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_sm()
                                            .line_height(px(20.))
                                            .child(self.input.clone()),
                                    ),
                            ),
                    )
                    .when(self.dropdown && typed && !options.is_empty(), |view| {
                        view.child(
                            div().absolute().top_full().left_0().child(
                                gpui::deferred(
                                    gpui::anchored()
                                        .snap_to_window()
                                        .child(self.dropdown_view(&options, selected, colors, cx)),
                                )
                                .with_priority(3),
                            ),
                        )
                    }),
            )
            .into_any_element()
    }

    fn dropdown_view(
        &self,
        options: &[Candidate],
        selected: usize,
        colors: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let contacts_label = crate::i18n::t_resolved("Contacts", cx);
        let add_template = crate::i18n::t("Add \"{0}\"", cx);
        let (add_prefix, add_suffix) = add_template.split_once("{0}").unwrap_or(("Add \"", "\""));
        div()
            .id("participant-dropdown")
            .a11y_group(gpui::Role::ListBox, contacts_label.text)
            .a11y_language(contacts_label.locale)
            .mt_1()
            .w(px(CONTENT_WIDTH))
            .occlude()
            .rounded(radius::LG)
            .overflow_hidden()
            .border_1()
            .border_color(colors.border)
            .bg(colors.popover)
            .shadow_md()
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .id("participant-options")
                    .max_h(px(200.))
                    .overflow_y_scroll()
                    .py_1()
                    .children(options.iter().enumerate().map(|(index, option)| {
                        let chosen = option.clone();
                        let active = index == selected;
                        div()
                            .id(("participant-option", index))
                            .a11y_option(
                                if option.id.is_empty() {
                                    crate::i18n::tf(
                                        "Add \"{0}\"",
                                        &[("0", option.name.as_ref())],
                                        cx,
                                    )
                                } else if option.job_title.is_empty() {
                                    option.name.to_string()
                                } else {
                                    format!("{}, {}", option.name, option.job_title)
                                },
                                active,
                            )
                            .w_full()
                            .px_3()
                            .py(px(6.))
                            .text_sm()
                            .line_height(px(20.))
                            .line_height(px(20.))
                            .text_color(colors.popover_foreground)
                            .cursor_pointer()
                            .when_else(
                                active,
                                |row| row.bg(colors.muted),
                                |row| row.hover(move |style| style.bg(colors.accent)),
                            )
                            .on_hover(cx.listener(move |this, hovering: &bool, _, cx| {
                                if *hovering {
                                    this.selected = index;
                                    cx.notify();
                                }
                            }))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.add(chosen.clone(), cx);
                                cx.focus_view(&this.input, window);
                            }))
                            .child(
                                div()
                                    .flex()
                                    .w_full()
                                    .items_center()
                                    .justify_between()
                                    .child(if option.id.is_empty() {
                                        div()
                                            .flex()
                                            .child(add_prefix)
                                            .child(
                                                div()
                                                    .font_weight(MEDIUM)
                                                    .child(SharedString::from(option.name.clone())),
                                            )
                                            .child(add_suffix)
                                    } else {
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .font_weight(MEDIUM)
                                                    .child(SharedString::from(option.name.clone())),
                                            )
                                            .when(!option.job_title.is_empty(), |row| {
                                                row.child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(colors.muted_foreground)
                                                        .child(SharedString::from(
                                                            option.job_title.clone(),
                                                        )),
                                                )
                                            })
                                    })
                                    .when(active, |row| {
                                        row.child(icon(
                                            "workspace/ArrowTurnBackwardIcon.svg",
                                            12.,
                                            colors.muted_foreground,
                                        ))
                                    }),
                            )
                    })),
            )
    }
}

impl Focusable for MeetingInfo {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Drop for MeetingInfo {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Render for MeetingInfo {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let event = self.event.clone();
        if std::mem::take(&mut self.refocus_template) {
            let focus = self.template_focus.clone();
            window.defer(cx, move |window, cx| focus.focus(window, cx));
        }
        floating::panel(colors)
            .id("meeting-info")
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::tab_key))
            .max_h(window.viewport_size().height * 0.8)
            .flex()
            .flex_col()
            .text_color(colors.popover_foreground)
            .child(
                div()
                    .id("meeting-info-content")
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .flex()
                            .min_w_0()
                            .flex_col()
                            .gap_4()
                            .p_4()
                            .map(|view| match &event {
                                Some(event) => {
                                    view.child(self.event_display(event, colors, window, cx))
                                }
                                None => view
                                    .child(self.date_editor(colors, cx))
                                    .child(self.participants_view(colors, window, cx)),
                            })
                            .when_some(self.message, |view, message| {
                                let message = if self.keep_open {
                                    crate::i18n::t_resolved(super::DETAILS_INCOMPLETE, cx)
                                } else {
                                    message
                                };
                                view.child(
                                    div()
                                        .id("meeting-info-failed")
                                        .a11y_status_language(message.text, false, message.locale)
                                        .text_xs()
                                        .text_color(colors.muted_foreground)
                                        .child(message.text),
                                )
                            }),
                    ),
            )
            .when_some(self.failure.as_ref(), |view, failure| {
                view.child(
                    div()
                        .id(("meeting-info-failure", failure.number))
                        .a11y_status_language(failure.text.clone(), true, failure.locale)
                        .flex_shrink_0()
                        .px_4()
                        .py_3()
                        .border_t_1()
                        .border_color(colors.accent)
                        .text_xs()
                        .text_color(colors.alert_foreground)
                        .child(wrapped_text(failure.text.clone())),
                )
            })
    }
}

fn fail(
    window: gpui::AnyWindowHandle,
    id: &'static str,
    message: impl Into<toasts::Localized>,
    view: &WeakEntity<MeetingInfo>,
    cx: &mut gpui::App,
) {
    let (text, locale) = message.into().parts();
    let shown = view.update(cx, |view, cx| {
        if view.cancel.is_cancelled() {
            return false;
        }
        view.failures += 1;
        view.failure = Some(Failure {
            number: view.failures,
            text: text.clone(),
            locale,
        });
        cx.notify();
        true
    });
    if !shown.unwrap_or(false) {
        toasts::show_for(window, toasts::Toast::error(text).locale(locale).id(id), cx);
    }
}

fn separator(colors: Theme) -> gpui::Div {
    div().h(px(1.)).bg(colors.accent)
}

fn round_button(id: &'static str, path: &'static str, colors: Theme) -> gpui::Stateful<gpui::Div> {
    let muted = colors.muted_foreground;
    div()
        .id(id)
        .group(id)
        .size(px(28.))
        .rounded(radius::FULL)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .text_color(muted)
        .cursor_pointer()
        .child(
            icon(path, 16., muted)
                .group_hover(id, move |style| style.text_color(colors.foreground)),
        )
}

fn description(text: &str, colors: Theme) -> impl IntoElement {
    let parts = description_parts(text);
    let mut runs = Vec::new();
    let mut links = Vec::new();
    let mut flat = String::new();
    for (part, link) in parts {
        let start = flat.len();
        flat.push_str(&part);
        if link {
            links.push((start..flat.len(), part.clone()));
        }
        runs.push((start..flat.len(), link));
    }
    let highlights = links
        .iter()
        .map(|(range, _)| {
            (
                range.clone(),
                gpui::HighlightStyle {
                    underline: Some(gpui::UnderlineStyle {
                        thickness: px(1.),
                        color: Some(colors.muted_foreground),
                        wavy: false,
                    }),
                    ..Default::default()
                },
            )
        })
        .collect::<Vec<_>>();
    let ranges: Vec<_> = links.iter().map(|(range, _)| range.clone()).collect();
    let urls: Vec<String> = links.into_iter().map(|(_, url)| url).collect();
    div()
        .text_sm()
        .line_height(px(20.))
        .text_color(colors.muted_foreground)
        .child(
            gpui::InteractiveText::new(
                "meeting-description",
                gpui::StyledText::new(flat).with_highlights(highlights),
            )
            .on_click(ranges, move |index, _, cx| cx.open_url(&urls[index])),
        )
}

fn platform_icon(link: &str, fallback: Hsla) -> gpui::AnyElement {
    match crate::meeting::automation::apps::link_icon(link)
        .and_then(super::super::assets::meeting_platform)
    {
        Some(path) => gpui::img(path)
            .size(px(16.))
            .flex_shrink_0()
            .into_any_element(),
        None => icon("workspace/Video01Icon.svg", 16., fallback).into_any_element(),
    }
}

fn icon(path: &'static str, size: f32, color: Hsla) -> gpui::Svg {
    gpui::svg()
        .path(path)
        .size(px(size))
        .flex_shrink_0()
        .text_color(color)
}

fn add_participant(
    runtime: &RuntimeHandle,
    session: SessionId,
    row: Arc<str>,
    human: Option<Arc<str>>,
    name: Arc<str>,
) -> Result<desktop_runtime::Reply<Arc<str>>> {
    runtime.submit(move |services| async move {
        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut transaction = services
            .db
            .pool()
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(failure)?;
        let result = async {
            let conn: &mut SqliteConnection = &mut transaction;
            let human = match human {
                Some(human) => human,
                None => {
                    let owner: Option<String> = sqlx::query_scalar(
                        "SELECT owner_user_id FROM sessions WHERE id = ? AND deleted_at IS NULL",
                    )
                    .bind(&session.0)
                    .fetch_optional(&mut *conn)
                    .await
                    .map_err(failure)?;
                    let owner = owner.ok_or_else(|| failure("This note is unavailable"))?;
                    let id = uuid::Uuid::new_v4().to_string();
                    anlg_db_app::create_human(conn, &id, &owner, &name, "", &now)
                        .await
                        .map_err(failure)?;
                    id.into()
                }
            };
            anlg_db_app::revive_excluded_session_participant(
                conn, &session.0, &human, "manual", &now,
            )
            .await
            .map_err(failure)?;
            anlg_db_app::insert_manual_session_participant(
                conn, &row, &session.0, &human, "manual", &now,
            )
            .await
            .map_err(failure)?;
            Ok::<_, desktop_runtime::ServiceError>(human)
        }
        .await;
        match result {
            Ok(human) => {
                transaction.commit().await.map_err(failure)?;
                Ok(human)
            }
            Err(error) => {
                let _ = transaction.rollback().await;
                Err(error)
            }
        }
    })
}

fn remove_participant(
    runtime: &RuntimeHandle,
    session: SessionId,
    rows: Vec<Arc<str>>,
    human: Arc<str>,
) -> Result<desktop_runtime::Reply<()>> {
    runtime.submit(move |services| async move {
        let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let mut transaction = services
            .db
            .pool()
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(failure)?;
        let conn: &mut SqliteConnection = &mut transaction;
        if !human.is_empty() {
            let transcripts: Vec<(String, String)> = sqlx::query_as(
                "SELECT id, speaker_hints_json FROM transcripts
                 WHERE session_id = ? AND deleted_at IS NULL AND instr(speaker_hints_json, ?) > 0",
            )
            .bind(&session.0)
            .bind(human.as_ref())
            .fetch_all(&mut *conn)
            .await
            .map_err(failure)?;
            for (id, hints) in transcripts {
                let Some(kept) = without_assignments(&hints, &human) else {
                    continue;
                };
                sqlx::query(
                    "UPDATE transcripts SET speaker_hints_json = ?, updated_at = ? WHERE id = ?",
                )
                .bind(kept)
                .bind(&now)
                .bind(id)
                .execute(&mut *conn)
                .await
                .map_err(failure)?;
            }
        }
        for row in rows {
            let excluded: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM session_participants
                 WHERE id = ? AND source = 'excluded')",
            )
            .bind(row.as_ref())
            .fetch_one(&mut *conn)
            .await
            .map_err(failure)?;
            if !excluded {
                anlg_db_app::remove_session_participant_mapping(conn, &row, &now)
                    .await
                    .map_err(failure)?;
            }
        }
        transaction.commit().await.map_err(failure)
    })
}

fn without_assignments(hints: &str, human: &str) -> Option<String> {
    let hints: Vec<Value> = serde_json::from_str(hints).ok()?;
    let assigned = |hint: &Value| {
        if !matches!(
            hint["type"].as_str(),
            Some("automatic_speaker_assignment" | "user_speaker_assignment")
        ) {
            return false;
        }
        let value = match &hint["value"] {
            Value::String(encoded) => serde_json::from_str(encoded).unwrap_or(Value::Null),
            value => value.clone(),
        };
        value["human_id"] == human
    };
    let kept: Vec<&Value> = hints.iter().filter(|hint| !assigned(hint)).collect();
    (kept.len() != hints.len()).then(|| json!(kept).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::wait_until;

    fn human(id: &str, name: &str, email: &str) -> Candidate {
        Candidate {
            id: id.into(),
            name: name.into(),
            email: email.into(),
            phones: "".into(),
            job_title: "".into(),
        }
    }

    #[test]
    fn participant_search_offers_new_contacts_first_and_skips_added_people() {
        let humans = [
            human("maya", "Maya Chen", "maya@northwind.example"),
            human("priya", "Priya Patel", "priya@northwind.example"),
            human("mark", "Mark", ""),
        ];
        let names = |input: &str, added: &[Arc<str>]| {
            options(input, &humans, added)
                .into_iter()
                .map(|option| (option.id.to_string(), option.name.to_string()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names("northwind", &["priya".into()]),
            [
                ("".into(), "northwind".into()),
                ("maya".into(), "Maya Chen".into())
            ]
        );
        assert_eq!(names("mark", &[]), [("mark".into(), "Mark".into())]);
    }

    #[tokio::test]
    async fn participant_search_finds_people_by_any_of_their_numbers() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        ready.receive().await.unwrap();
        let rows = runtime
            .submit(|services| async move {
                services
                    .executor
                    .execute(
                        r#"INSERT INTO humans (id, name, phone, metadata_json, deleted_at) VALUES
                           ('ana', 'Ana', '206-555-0142', '{"additionalPhones":["425-555-0130","425-555-0131"]}', NULL),
                           ('bo', 'Bo', '', '{"additionalPhones":"425-555-0130"}', NULL),
                           ('cy', 'Cy', '', '{"additionalPhones":[{"value":"425-555-0130"},null]}', NULL),
                           ('di', 'Di', '', '{"additionalPhones":["425-555-0130"]', NULL),
                           ('ed', 'Ed', '', '{"additionalPhones":["425-555-0130"]}', '2026-01-01T00:00:00Z'),
                           ('fay', 'Fay', '', '{"additionalPhones":[7,"425-555-0199"]}', NULL)"#
                            .into(),
                        vec![],
                    )
                    .await
                    .map_err(failure)?;
                services
                    .executor
                    .execute(CANDIDATES_SQL.into(), vec![])
                    .await
                    .map_err(failure)
            })
            .unwrap()
            .receive()
            .await
            .unwrap();
        let found = |number: &str| {
            options(number, &candidates(&rows), &[])
                .into_iter()
                .map(|option| option.id.to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(found("206-555"), ["", "ana"]);
        assert_eq!(found("425-555"), ["", "ana", "fay"]);
        runtime.shutdown().await.unwrap();
    }

    #[test]
    fn note_metadata_omits_self_and_does_not_restore_excluded_invitees() {
        let mut row = json!({
            "created_at": "2026-01-12T02:00:00Z",
            "event_json": json!({"title":"Project kickoff","started_at":"2026-01-13T03:00:00Z"}).to_string(),
            "owner_id": "me",
            "self_emails": "[\"me@example.com\"]",
            "attendees": json!([{"email":"ME@example.com"}, {"email":"guest@example.com"}]).to_string()
        });
        let event = Metadata::from_row(&row);
        assert_eq!(event.event.as_deref(), Some("Project kickoff"));
        assert_eq!(event.start, parse_time("2026-01-13T03:00:00Z"));
        assert_eq!(event.people, vec![("".into(), "guest@example.com".into())]);
        row["participants"] = json!(
            json!([
                {"id":"p1","human_id":"me","name":"Host"},
                {"id":"p2","source":"excluded","name":"Guest"}
            ])
            .to_string()
        );
        assert!(Metadata::from_row(&row).people.is_empty());
        row["event_json"] = json!("");
        row["attendees"] = Value::Null;
        let plain = Metadata::from_row(&row);
        assert!(plain.event.is_none());
        assert_eq!(plain.start, parse_time("2026-01-12T02:00:00Z"));
    }

    #[test]
    fn event_details_follow_shipping_formats() {
        let clock = Clock {
            use_24_hour_time: false,
            timezone: Some(chrono_tz::UTC),
        };
        assert_eq!(
            event_time("2026-11-16T15:00:00Z", "2026-11-16T16:30:00Z", clock),
            "Nov 16, 2026 3:00 PM to 4:30 PM"
        );
        assert_eq!(
            event_time("2026-11-16T15:00:00Z", "2026-11-17T09:00:00Z", clock),
            "Nov 16, 2026 3:00 PM to Nov 17, 2026 9:00 AM"
        );
        let morning = parse_time("2026-11-16T09:05:00Z").unwrap();
        let evening = parse_time("2026-11-16T15:00:00Z").unwrap();
        assert_eq!(clock.time(morning, "en"), "9:05 AM");
        assert_eq!(clock.time(morning, "ko"), "오전 9:05");
        assert_eq!(clock.time(evening, "ko"), "오후 3:00");
        let midnight = parse_time("2026-11-16T00:05:00Z").unwrap();
        let noon = parse_time("2026-11-16T12:00:00Z").unwrap();
        assert_eq!(clock.time(midnight, "ko"), "오전 12:05");
        assert_eq!(clock.time(noon, "ko"), "오후 12:00");
        let use_24_hour_time = Clock {
            use_24_hour_time: true,
            ..clock
        };
        assert_eq!(use_24_hour_time.time(evening, "ko"), "15:00");
        let now = Utc::now();
        let today = Metadata {
            event: None,
            people: Vec::new(),
            start: Some(now),
            ..Metadata::default()
        };
        assert_eq!(
            today.date_for(clock, "en").unwrap(),
            format!("Today, {}", clock.time(now, "en"))
        );
        assert_eq!(
            today.date_for(clock, "ko").unwrap(),
            format!("오늘 {}", clock.time(now, "ko"))
        );
        assert_eq!(
            link_domain("https://www.zoom.us/j/1").as_deref(),
            Some("zoom.us")
        );
        assert_eq!(
            description_parts("Agenda: https://example.com/doc. Thanks"),
            [
                ("Agenda: ".to_owned(), false),
                ("https://example.com/doc.".to_owned(), true),
                (" Thanks".to_owned(), false)
            ]
        );
    }

    #[test]
    fn recurring_titles_and_upcoming_times_follow_the_local_day() {
        let zoned = |timezone| Clock {
            use_24_hour_time: false,
            timezone: Some(timezone),
        };
        let utc = zoned(chrono_tz::UTC);
        let seoul = zoned(chrono_tz::Asia::Seoul);
        let row = |start: &str, series: &str| {
            json!({
                "series_id": series,
                "calendar_title": "Design sync 2",
                "calendar_start": start,
                "event_json": json!({"title": "Design sync 2", "started_at": start}).to_string(),
            })
        };
        let dated = |row: &Value, title: &str, clock| {
            Metadata::from_row(row)
                .title_date(title, clock)
                .and_then(|dated| dated.suffix(title))
                .map(|suffix| suffix.replace('\u{a0}', " "))
        };
        let first = row("2026-12-28T20:00:00Z", "series");
        let next = row("2027-01-04T20:00:00Z", "series");
        assert_eq!(
            dated(&first, "Design sync 2", utc).as_deref(),
            Some(" — Dec 28, 2026")
        );
        assert_eq!(
            dated(&first, "Design sync 2", seoul).as_deref(),
            Some(" — Dec 29, 2026")
        );
        assert_eq!(
            dated(&next, "Design sync 2", utc).as_deref(),
            Some(" — Jan 4, 2027")
        );
        assert_eq!(dated(&first, "Roadmap with Alex", utc), None);
        assert_eq!(
            dated(&row("2026-12-28T20:00:00Z", ""), "Design sync 2", utc),
            None
        );

        let meeting = Metadata::from_row(&first);
        let relative = |now: &str, clock, locale| {
            meeting
                .upcoming_for(clock, parse_time(now).unwrap(), locale)
                .map(|upcoming| upcoming.relative.to_string())
        };
        assert_eq!(
            relative("2026-12-25T23:59:00Z", utc, "en").as_deref(),
            Some("in 3 days")
        );
        assert_eq!(
            relative("2026-12-26T00:00:00Z", utc, "en").as_deref(),
            Some("in 2 days")
        );
        assert_eq!(
            relative("2026-12-26T00:00:00Z", seoul, "en").as_deref(),
            Some("in 3 days")
        );
        assert_eq!(
            relative("2026-12-27T01:00:00Z", utc, "en").as_deref(),
            Some("tomorrow at 8:00 PM")
        );
        assert_eq!(
            relative("2026-12-28T01:00:00Z", utc, "en").as_deref(),
            Some("today at 8:00 PM")
        );
        assert_eq!(relative("2026-12-29T00:00:00Z", utc, "en"), None);
        assert_eq!(
            relative("2026-12-25T01:00:00Z", utc, "ko").as_deref(),
            Some("3일 후")
        );
        let now = parse_time("2026-12-25T01:00:00Z").unwrap();
        assert_eq!(
            meeting.upcoming_for(utc, now, "en").unwrap().full.as_ref(),
            "Dec 28, 2026, 8:00 PM"
        );

        let mut all_day = row("2026-12-28", "series");
        all_day["calendar_all_day"] = json!(1);
        let west = zoned(chrono_tz::America::Los_Angeles);
        assert_eq!(
            dated(&all_day, "Design sync 2", west).as_deref(),
            Some(" — Dec 28, 2026")
        );
        let all_day = Metadata::from_row(&all_day);
        assert_eq!(
            all_day
                .upcoming_for(west, now, "en")
                .unwrap()
                .relative
                .as_ref(),
            "in 4 days"
        );
        let mut from_apple = row("2026-12-27T15:00:00+00:00", "series");
        from_apple["calendar_all_day"] = json!(1);
        assert_eq!(
            dated(&from_apple, "Design sync 2", seoul).as_deref(),
            Some(" — Dec 28, 2026")
        );
    }

    #[test]
    fn typed_participants_become_contacts_and_removed_attendees_stay_excluded() {
        futures::executor::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
                database: directory.path().join("library.sqlite"),
            })
            .unwrap();
            ready.receive().await.unwrap();
            let sql = |sql: &'static str| {
                let runtime = runtime.clone();
                async move {
                    runtime
                        .submit(move |services| async move {
                            services
                                .executor
                                .execute(sql.into(), vec![])
                                .await
                                .map_err(failure)
                        })
                        .unwrap()
                        .receive()
                        .await
                        .unwrap()
                }
            };
            sql("INSERT INTO sessions(id,title,owner_user_id) VALUES ('s','Sync','me')").await;
            sql("INSERT INTO humans(id,name) VALUES ('maya','Maya Chen')").await;
            sql("INSERT INTO session_participants(id,session_id,human_id,display_name,source) VALUES ('p','s','maya','Maya Chen','auto')").await;
            sql(r#"INSERT INTO transcripts(id,session_id,speaker_hints_json) VALUES ('t','s','[{"type":"user_speaker_assignment","value":"{\"human_id\":\"maya\"}"}]')"#).await;
            let session = SessionId("s".into());
            let human =
                add_participant(&runtime, session.clone(), "lee".into(), None, "Lee".into())
                    .unwrap()
                    .receive()
                    .await
                    .unwrap();
            let added = sql("SELECT h.name, p.source FROM session_participants p JOIN humans h ON h.id = p.human_id WHERE p.session_id = 's' AND h.name = 'Lee' AND p.deleted_at IS NULL").await;
            assert_eq!(added.len(), 1);
            assert_eq!(added[0]["source"], "manual");
            assert!(!human.is_empty());
            remove_participant(&runtime, session, vec!["p".into()], "maya".into())
                .unwrap()
                .receive()
                .await
                .unwrap();
            let removed =
                sql("SELECT source, deleted_at FROM session_participants WHERE id = 'p'").await;
            assert_eq!(removed[0]["source"], "excluded");
            assert_eq!(removed[0]["deleted_at"], Value::Null);
            assert_eq!(
                sql("SELECT speaker_hints_json FROM transcripts WHERE id = 't'").await[0]["speaker_hints_json"],
                "[]"
            );
            runtime.shutdown().await.unwrap();
        });
    }

    #[test]
    fn opening_meeting_info_enriches_event_participants_without_a_button() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("meeting_info_enrich.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let sql = |query: &'static str| {
            let runtime = runtime.clone();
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
            r#"INSERT INTO sessions(id,title,owner_user_id,event_id,event_json) VALUES ('s','Pricing','me','e','{"title":"Pricing sync between Ana Lima and Jordan"}')"#,
        );
        sql(
            r#"INSERT INTO events(id,title,participants_json) VALUES ('e','Pricing sync','[{"name":"Ana L.","email":"ana.lima@initech.com"}]')"#,
        );
        sql("INSERT INTO humans(id,owner_user_id,name) VALUES ('ana','me','')");
        sql(
            "INSERT INTO session_participants(id,session_id,human_id,owner_user_id,display_name,source) VALUES ('p','s','ana','me','Ana Lima','auto')",
        );

        let view_runtime = runtime.clone();
        let window = crate::ui::a11y::TestA11yWindow::open(
            gpui::size(px(320.), px(500.)),
            |cx| cx.set_global(crate::i18n::LocaleState::new("en")),
            move |window, cx| {
                MeetingInfo::new(
                    view_runtime,
                    SessionId("s".into()),
                    Clock::default(),
                    window.window_handle(),
                    cx,
                )
            },
        );
        let enriched = || sql("SELECT name, email FROM humans WHERE id = 'ana'");
        crate::test_support::block_until("the contact enriched", || {
            window.platform.dispatcher.run_until_parked();
            enriched()[0]["email"] != ""
        });
        assert_eq!(
            (&enriched()[0]["name"], &enriched()[0]["email"]),
            (&json!("Ana Lima"), &json!("ana.lima@initech.com"))
        );
        window.update_view(|view, _, _| assert!(view.enriched.contains("ana")));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn backspace_on_a_focused_remove_button_keeps_every_participant() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("meeting_info_backspace.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let sql = |query: &'static str| {
            let runtime = runtime.clone();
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
        sql("INSERT INTO humans (id,name,email) VALUES
             ('h-maya','Maya Chen','maya@northwind.example'),
             ('h-jordan','Jordan Lee','jordan@initech.example')");
        sql("INSERT INTO sessions (id,title) VALUES ('s','Pricing sync')");
        sql(
            "INSERT INTO session_participants (id,session_id,human_id,display_name,source) VALUES
             ('p-maya','s','h-maya','Maya Chen','manual'),
             ('p-jordan','s','h-jordan','Jordan Lee','manual')",
        );

        let view_runtime = runtime.clone();
        let window = crate::ui::a11y::TestA11yWindow::open(
            gpui::size(px(320.), px(500.)),
            |cx| cx.set_global(crate::i18n::LocaleState::new("en")),
            move |window, cx| {
                MeetingInfo::new(
                    view_runtime,
                    SessionId("s".into()),
                    Clock::default(),
                    window.window_handle(),
                    cx,
                )
            },
        );
        crate::test_support::block_until("both participants with remove buttons", || {
            window.draw_tree();
            window.update_view(|view, _, _| view.remove_focus.borrow().len() == 2)
        });
        window.update_view(|view, window, cx| {
            let maya = view.remove_focus.borrow()["p-maya"].clone();
            maya.focus(window, cx);
        });
        window.draw_tree();
        let handle: gpui::AnyWindowHandle = window.window.into();
        window.app.update(|cx| {
            cx.update_window(handle, |_, window, cx| {
                window.dispatch_keystroke(gpui::Keystroke::parse("backspace").unwrap(), cx);
            })
            .unwrap()
        });
        window.draw_tree();
        let ids = window.update_view(|view, _, _| {
            view.participants
                .iter()
                .map(|participant| participant.id.to_string())
                .collect::<Vec<_>>()
        });
        assert_eq!(ids, ["p-jordan", "p-maya"]);

        let tree = window.draw_tree();
        window.press(tree.find(gpui::Role::Button, "Remove Maya Chen").id);
        window.draw_tree();
        assert!(window.update_view(|view, window, _| {
            view.participants.len() == 1
                && view.remove_focus.borrow()["p-jordan"].is_focused(window)
        }));
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn backspace_in_the_empty_add_field_never_removes_the_user() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("meeting_info_backspace_self.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let sql = |query: &'static str| {
            let runtime = runtime.clone();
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
        sql("INSERT INTO humans (id,name,email) VALUES
             ('h-ana','Ana Lima','ana@initech.example'),
             ('h-zoe','Zoe Park','zoe@lumen.example')");
        sql(r#"INSERT INTO app_settings (id,value_json) VALUES ('self_human_id','"h-zoe"')"#);
        sql("INSERT INTO sessions (id,title) VALUES ('s','Pricing sync')");
        sql(
            "INSERT INTO session_participants (id,session_id,human_id,display_name,source) VALUES
             ('p-ana','s','h-ana','Ana Lima','manual'),
             ('p-zoe','s','h-zoe','Zoe Park','manual')",
        );

        let view_runtime = runtime.clone();
        let window = crate::ui::a11y::TestA11yWindow::open(
            gpui::size(px(320.), px(500.)),
            |cx| cx.set_global(crate::i18n::LocaleState::new("en")),
            move |window, cx| {
                MeetingInfo::new(
                    view_runtime,
                    SessionId("s".into()),
                    Clock::default(),
                    window.window_handle(),
                    cx,
                )
            },
        );
        crate::test_support::block_until("both participants", || {
            window.draw_tree();
            window.update_view(|view, _, _| view.participants.len() == 2)
        });
        window.update_view(|view, window, cx| cx.focus_view(&view.input, window));
        window.draw_tree();
        let handle: gpui::AnyWindowHandle = window.window.into();
        for _ in 0..2 {
            window.app.update(|cx| {
                cx.update_window(handle, |_, window, cx| {
                    window.dispatch_keystroke(gpui::Keystroke::parse("backspace").unwrap(), cx);
                })
                .unwrap()
            });
            window.draw_tree();
        }
        let ids = window.update_view(|view, _, _| {
            view.participants
                .iter()
                .map(|participant| participant.id.to_string())
                .collect::<Vec<_>>()
        });
        assert_eq!(ids, ["p-zoe"]);
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[test]
    fn meeting_info_shows_the_user_first_among_attendees_without_writing_a_participant() {
        use gpui::Role;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("meeting_info_self.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let sql = |query: &'static str| {
            let runtime = runtime.clone();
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
        sql("INSERT INTO humans (id,name,email) VALUES
             ('h-alex','Alex Rivera','alex@lumen.example'),
             ('h-maya','Maya Chen','maya@northwind.example')");
        sql(r#"INSERT INTO app_settings (id,value_json) VALUES ('self_human_id','"h-alex"')"#);
        sql(
            r#"INSERT INTO events (id,title,participants_json) VALUES ('e','Pricing sync',
             '[{"name":"Maya Chen","email":"maya@northwind.example"},{"name":"Alex Rivera","email":"alex@lumen.example","is_current_user":true}]')"#,
        );
        sql(
            r#"INSERT INTO sessions (id,title,event_id,event_json) VALUES
             ('s','Pricing sync','e','{"title":"Pricing sync"}')"#,
        );
        sql(
            "INSERT INTO session_participants (id,session_id,human_id,display_name,source) VALUES
             ('p-maya','s','h-maya','Maya Chen','auto')",
        );
        let participants = || sql("SELECT id, human_id, source FROM session_participants");
        let before = participants();

        let view_runtime = runtime.clone();
        let window = crate::ui::a11y::TestA11yWindow::open(
            gpui::size(px(320.), px(500.)),
            |cx| cx.set_global(crate::i18n::LocaleState::new("en")),
            move |window, cx| {
                MeetingInfo::new(
                    view_runtime,
                    SessionId("s".into()),
                    Clock {
                        use_24_hour_time: false,
                        timezone: Some(chrono_tz::UTC),
                    },
                    window.window_handle(),
                    cx,
                )
            },
        );
        let settle = |done: &dyn Fn(&MeetingInfo) -> bool| {
            for _ in 0..400 {
                window.platform.dispatcher.run_until_parked();
                if window.update_view(|view, _, _| done(view)) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("Meeting info did not settle");
        };
        let chips = || {
            let tree = window.draw_tree();
            let chips: Vec<String> = tree
                .all()
                .iter()
                .filter(|node| node.role() == Role::Button)
                .map(|node| node.label().to_owned())
                .filter(|label| {
                    ["Maya Chen", "Alex Rivera", "You"].iter().any(|name| {
                        label.starts_with(name) || label.starts_with(&format!("Remove {name}"))
                    })
                })
                .collect();
            chips
        };
        settle(&|view| view.attended && !view.participants.is_empty());
        assert_eq!(
            chips(),
            ["Alex Rivera (You)", "Maya Chen", "Remove Maya Chen"]
        );
        assert_eq!(participants(), before);

        sql("DELETE FROM app_settings WHERE id = 'self_human_id'");
        sql(
            "INSERT INTO humans (id,name) VALUES ('00000000-0000-0000-0000-000000000000','Alex Kim')",
        );
        settle(&|view| view.me.display_name() == Some("Alex Kim"));
        assert!(
            window
                .draw_tree()
                .all()
                .iter()
                .any(|node| node.value() == Some("Alex Kim (You)"))
        );
        let update = |update: &dyn Fn(&MeetingInfo, &mut Context<MeetingInfo>)| {
            window.app.update(|cx| {
                window
                    .window
                    .update(cx, |view, _, cx| update(view, cx))
                    .unwrap()
            })
        };
        update(&|_, cx| {
            cx.set_global(crate::product::account::Account {
                user: Some(crate::product::account::User {
                    id: "h-maya".into(),
                    email: None,
                    created_at: None,
                }),
                ..Default::default()
            })
        });
        update(&|view, _| assert_eq!(view.me.display_name(), None));
        settle(&|view| view.me.display_name() == Some("Maya Chen"));
        update(&|_, cx| cx.set_global(crate::product::account::Account::default()));
        sql("DELETE FROM humans WHERE id = '00000000-0000-0000-0000-000000000000'");
        sql(r#"INSERT INTO app_settings (id,value_json) VALUES ('self_human_id','"h-alex"')"#);

        sql(
            r#"UPDATE sessions SET event_json = '{"title":"Pricing sync","tracking_id":"trk","calendar_id":"cal"}' WHERE id = 's'"#,
        );
        sql(
            r#"UPDATE events SET tracking_id_event = 'trk', calendar_id = 'cal',
             participants_json = '[{"name":"Maya Chen","email":"maya@northwind.example"}]' WHERE id = 'e'"#,
        );
        sql(
            r#"INSERT INTO events (id,title,tracking_id_event,calendar_id,participants_json)
             VALUES ('e-copy','Pricing sync','trk','cal',
             '[{"name":"Alex Rivera","email":"alex@lumen.example","is_current_user":true}]')"#,
        );
        settle(&|view| !view.attended);
        assert_eq!(chips(), ["Maya Chen", "Remove Maya Chen"]);

        sql(
            r#"UPDATE events SET participants_json = '[{"name":"Maya Chen","email":"maya@northwind.example"},{"name":"Alex Rivera","email":" Alex@Lumen.example "}]' WHERE id = 'e'"#,
        );
        sql("DELETE FROM app_settings WHERE id = 'self_human_id'");
        sql("UPDATE sessions SET owner_user_id = 'h-alex' WHERE id = 's'");
        sql(
            "INSERT INTO session_participants (id,session_id,human_id,display_name,source) VALUES
             ('p-alex','s','h-alex','Alex Rivera','manual')",
        );
        settle(&|view| view.attended && view.me.human_id.is_none() && view.participants.len() == 2);
        assert_eq!(
            chips(),
            ["Alex Rivera (You)", "Maya Chen", "Remove Maya Chen"]
        );

        sql("UPDATE sessions SET owner_user_id = '' WHERE id = 's'");
        sql(r#"INSERT INTO app_settings (id,value_json) VALUES ('self_human_id','"h-alex"')"#);
        sql(
            "UPDATE session_participants SET human_id = '', email = 'ALEX@lumen.example' WHERE id = 'p-alex'",
        );
        settle(&|view| {
            view.me.human_id.is_some() && view.participants.iter().any(|p| p.human.is_empty())
        });
        assert_eq!(
            chips(),
            ["Alex Rivera (You)", "Maya Chen", "Remove Maya Chen"]
        );

        sql("UPDATE session_participants SET human_id = 'h-alex', email = '' WHERE id = 'p-alex'");
        sql("UPDATE humans SET name = '' WHERE id = 'h-alex'");
        settle(&|view| {
            view.me.name.is_none() && view.participants.iter().all(|p| !p.human.is_empty())
        });
        assert_eq!(chips(), ["You", "Maya Chen", "Remove Maya Chen"]);
        sql("UPDATE session_participants SET display_name = '' WHERE id = 'p-alex'");
        settle(&|view| view.participants.iter().any(|p| p.name.is_empty()));
        assert_eq!(chips(), ["You", "Maya Chen", "Remove Maya Chen"]);

        window.update_view(|view, _, _| {
            view._watch = None;
            view.cancel.cancel();
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn a_rename_after_changing_the_date_is_saved(cx: &mut gpui::TestAppContext) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let open =
            futures::executor::block_on(runtime.create_note("Sync".into()).unwrap().receive())
                .unwrap();
        let created_at = open.summary.created_at.clone();
        let (note, cx) = cx
            .add_window_view(|window, cx| super::super::NoteView::new(runtime.clone(), window, cx));
        note.update_in(cx, |note, window, cx| {
            note.show(open, cx);
            note.open_meeting_info(window, cx);
        });
        let info = note.read_with(cx, |note, _| note.meeting_info.as_ref().unwrap().0.clone());
        cx.update(|window, cx| info.update(cx, |info, cx| info.edit_date(window, cx)));
        info.update(cx, |info, cx| {
            let input = info.date.as_ref().unwrap().0.clone();
            input.update(cx, |input, cx| {
                input.set_text("2026-01-02 10:00".into(), cx)
            });
            info.save_date(cx);
        });
        wait_until(cx.executor(), "the new date saved", || {
            note.read_with(cx, |note, _| {
                note.current.as_ref().unwrap().summary.created_at != created_at
            })
        });
        note.update(cx, |note, cx| {
            note.title
                .update(cx, |title, cx| title.set_text("Renamed".into(), cx));
            note.rename(cx);
        });
        wait_until(cx.executor(), "the rename finish", || {
            note.read_with(cx, |note, _| !note.is_renaming())
        });
        note.read_with(cx, |note, _| {
            assert!(!note.rename_state.is_failed(), "{}", note.message);
            assert_eq!(
                note.current.as_ref().unwrap().summary.title.as_ref(),
                "Renamed"
            );
        });
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn a_date_change_shows_a_rename_made_in_another_window(cx: &mut gpui::TestAppContext) {
        let (note, runtime, _directory, cx) = change_date_after_a_rename_elsewhere(None, cx);
        note.read_with(cx, |note, cx| {
            assert_eq!(
                note.current.as_ref().unwrap().summary.title.as_ref(),
                "Renamed elsewhere"
            );
            assert_eq!(note.title.read(cx).buffer.text, "Renamed elsewhere");
            assert!(!note.has_unsaved_title(cx));
        });
        shut_down(&runtime, cx);
    }

    #[gpui::test]
    fn discarding_a_title_draft_after_a_date_change_shows_the_rename(
        cx: &mut gpui::TestAppContext,
    ) {
        let (note, runtime, _directory, cx) =
            change_date_after_a_rename_elsewhere(Some("Draft"), cx);
        note.update(cx, |note, cx| {
            assert_eq!(
                note.current.as_ref().unwrap().summary.title.as_ref(),
                "Sync"
            );
            note.restore_title(cx);
            assert_eq!(note.title.read(cx).buffer.text, "Renamed elsewhere");
            assert!(!note.has_unsaved_title(cx));
        });
        shut_down(&runtime, cx);
    }

    fn change_date_after_a_rename_elsewhere<'a>(
        draft: Option<&str>,
        cx: &'a mut gpui::TestAppContext,
    ) -> (
        Entity<super::super::NoteView>,
        RuntimeHandle,
        tempfile::TempDir,
        &'a mut gpui::VisualTestContext,
    ) {
        cx.executor().allow_parking();
        cx.update(crate::ui::theme::UiFonts::init);
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let open =
            futures::executor::block_on(runtime.create_note("Sync".into()).unwrap().receive())
                .unwrap();
        let renamed = desktop_runtime::RenameSession {
            base: open.summary.clone(),
            title: "Renamed elsewhere".into(),
        };
        futures::executor::block_on(runtime.rename_session(renamed).unwrap().receive()).unwrap();
        let (note, cx) = cx
            .add_window_view(|window, cx| super::super::NoteView::new(runtime.clone(), window, cx));
        note.update_in(cx, |note, window, cx| {
            note.show(open, cx);
            if let Some(draft) = draft {
                note.title
                    .update(cx, |title, cx| title.set_text(draft.into(), cx));
            }
            note.open_meeting_info(window, cx);
        });
        let info = note.read_with(cx, |note, _| note.meeting_info.as_ref().unwrap().0.clone());
        cx.update(|window, cx| info.update(cx, |info, cx| info.edit_date(window, cx)));
        info.update(cx, |info, cx| {
            let input = info.date.as_ref().unwrap().0.clone();
            input.update(cx, |input, cx| {
                input.set_text("2026-01-02 10:00".into(), cx)
            });
            info.save_date(cx);
        });
        wait_until(cx.executor(), "the note read the session back", || {
            note.read_with(cx, |note, _| {
                note.newer_session.is_some()
                    || note.current.as_ref().unwrap().summary.title.as_ref() == "Renamed elsewhere"
            })
        });
        (note, runtime, directory, cx)
    }

    fn shut_down(runtime: &RuntimeHandle, cx: &mut gpui::VisualTestContext) {
        let (done, result) = std::sync::mpsc::channel();
        let runtime = runtime.clone();
        std::thread::spawn(move || {
            let _ = done.send(futures::executor::block_on(runtime.shutdown()));
        });
        let mut shutdown = None;
        wait_until(cx.executor(), "the runtime shut down", || {
            shutdown = result.try_recv().ok();
            shutdown.is_some()
        });
        shutdown.unwrap().unwrap();
    }

    #[test]
    fn a_failed_add_of_an_existing_contact_drops_its_pending_chip() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let view_runtime = runtime.clone();
        let window = crate::ui::a11y::TestA11yWindow::open(
            gpui::size(px(320.), px(500.)),
            |cx| cx.set_global(crate::i18n::LocaleState::new("en")),
            move |window, cx| {
                MeetingInfo::new(
                    view_runtime,
                    SessionId("s".into()),
                    Clock {
                        use_24_hour_time: false,
                        timezone: Some(chrono_tz::UTC),
                    },
                    window.window_handle(),
                    cx,
                )
            },
        );
        window.update_view(|view, _, _| view._watch = None);
        futures::executor::block_on(runtime.shutdown()).unwrap();

        window.update_view(|view, _, cx| {
            view.add(human("h-maya", "Maya Chen", "maya@northwind.example"), cx)
        });
        crate::test_support::block_until("the add fail", || {
            window.update_view(|view, _, _| view.failure.is_some())
        });
        let tree = window.draw_tree();
        assert!(
            tree.all()
                .iter()
                .all(|node| node.value() != Some("Adding Maya Chen")),
            "{}",
            tree.outline()
        );
    }

    #[test]
    fn a_removal_that_fails_before_the_closed_panel_is_released_is_still_reported() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let open = futures::executor::block_on(
            runtime
                .create_note("Pricing sync".into())
                .unwrap()
                .receive(),
        )
        .unwrap();
        let view_runtime = runtime.clone();
        let window = crate::ui::a11y::TestA11yWindow::open(
            gpui::size(px(500.), px(500.)),
            |cx| {
                cx.set_global(crate::i18n::LocaleState::new("en"));
                toasts::install(cx);
            },
            move |window, cx| super::super::NoteView::new(view_runtime, window, cx),
        );
        window.update_view(|note, _, cx| note.open(open.summary.id.clone(), cx));
        crate::test_support::block_until("the note", || {
            window.platform.dispatcher.run_until_parked();
            window.update_view(|note, _, _| note.current.is_some())
        });
        let info = window.update_view(|note, window, cx| {
            note.open_meeting_info(window, cx);
            note.meeting_info.as_ref().unwrap().0.clone()
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
        window.update_view(|note, _, cx| {
            info.update(cx, |info, cx| {
                info.remove(
                    Participant {
                        id: "p-maya".into(),
                        human: "h-maya".into(),
                        name: "Maya Chen".into(),
                        own_name: "".into(),
                        is_me: false,
                        contact: true,
                        avatar: None,
                    },
                    cx,
                )
            });
            note.drop_meeting_info();
        });
        window.platform.dispatcher.run_until_parked();
        assert!(window.update_view(|_, _, cx| toasts::is_showing(REMOVE_FAILED, cx)));
        drop(info);
    }

    struct Removals {
        window: crate::ui::a11y::TestA11yWindow<MeetingInfo>,
        runtime: RuntimeHandle,
        _directory: tempfile::TempDir,
    }

    impl Removals {
        fn start() -> Self {
            let removals = Self::watching();
            removals.window.update_view(|view, _, _| view._watch = None);
            removals
        }

        fn watching() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
                database: directory.path().join("library.sqlite"),
            })
            .unwrap();
            futures::executor::block_on(ready.receive()).unwrap();
            let view_runtime = runtime.clone();
            let window = crate::ui::a11y::TestA11yWindow::open(
                gpui::size(px(320.), px(500.)),
                |cx| cx.set_global(crate::i18n::LocaleState::new("en")),
                move |window, cx| {
                    MeetingInfo::new(
                        view_runtime,
                        SessionId("s".into()),
                        Clock::default(),
                        window.window_handle(),
                        cx,
                    )
                },
            );
            let removals = Self {
                window,
                runtime,
                _directory: directory,
            };
            removals.sql(
                "INSERT INTO humans (id,name) VALUES ('h-jordan','Jordan Lee'), ('h-maya','Maya Chen');
                 INSERT INTO sessions (id,title) VALUES ('s','Pricing sync');
                 INSERT INTO session_participants (id,session_id,human_id,display_name,source) VALUES
                 ('p-jordan','s','h-jordan','Jordan Lee','auto'), ('p-maya','s','h-maya','Maya Chen','auto');",
            );
            crate::test_support::block_until("both participants", || {
                removals.window.draw_tree();
                removals.listed() == ["Jordan Lee", "Maya Chen"]
            });
            removals
        }

        fn sql(&self, statement: &'static str) {
            drop(
                self.runtime
                    .submit(move |services| async move {
                        sqlx::raw_sql(statement)
                            .execute(services.db.pool())
                            .await
                            .map_err(failure)
                    })
                    .unwrap(),
            );
        }

        fn live(&self) -> Vec<String> {
            futures::executor::block_on(
                self.runtime
                    .submit(|services| async move {
                        sqlx::query_scalar(
                            "SELECT id FROM session_participants
                             WHERE human_id = 'h-maya' AND deleted_at IS NULL
                               AND source <> 'excluded' ORDER BY id",
                        )
                        .fetch_all(services.db.pool())
                        .await
                        .map_err(failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        }

        fn fail(&self) {
            self.sql(
                "CREATE TRIGGER fail_removal BEFORE UPDATE ON session_participants
                 BEGIN SELECT RAISE(ABORT, 'synthetic'); END;",
            );
        }

        fn hold(
            &self,
        ) -> (
            futures::channel::oneshot::Receiver<()>,
            futures::channel::oneshot::Sender<()>,
        ) {
            let (reached, reach) = futures::channel::oneshot::channel();
            let (release, released) = futures::channel::oneshot::channel::<()>();
            drop(
                self.runtime
                    .submit(move |_| async move {
                        let _ = reached.send(());
                        released.await.map_err(failure)
                    })
                    .unwrap(),
            );
            (reach, release)
        }

        fn finish(&self) {
            futures::executor::block_on(self.runtime.flush().unwrap().receive()).unwrap();
            self.window.platform.dispatcher.run_until_parked();
            self.window.draw_tree();
        }

        fn remove(&self, name: &str) {
            let remove = format!("Remove {name}");
            let tree = self.window.draw_tree();
            self.window.press(tree.find(gpui::Role::Button, &remove).id);
            self.window.draw_tree();
        }

        fn focus(&self, id: &str) {
            self.window.draw_tree();
            self.window.update_view(|view, window, cx| {
                let focus = view.remove_focus.borrow()[id].clone();
                focus.focus(window, cx);
            });
        }

        fn focused(&self, id: &str) -> bool {
            self.window
                .update_view(|view, window, _| view.remove_focus.borrow()[id].is_focused(window))
        }

        fn key(&self, key: &'static str) {
            let handle: gpui::AnyWindowHandle = self.window.window.into();
            self.window.app.update(|cx| {
                cx.update_window(handle, |_, window, cx| {
                    window.dispatch_keystroke(gpui::Keystroke::parse(key).unwrap(), cx);
                })
                .unwrap()
            });
            self.window.draw_tree();
        }

        fn listed(&self) -> Vec<String> {
            self.window.update_view(|view, _, _| {
                view.participants
                    .iter()
                    .map(|participant| participant.name.to_string())
                    .collect()
            })
        }

        fn failed(&self) -> bool {
            self.window.update_view(|view, _, _| view.failure.is_some())
        }

        fn adding(&self) -> bool {
            self.window
                .draw_tree()
                .all()
                .iter()
                .any(|node| node.value() == Some("Adding Maya Chen"))
        }
    }

    impl Drop for Removals {
        fn drop(&mut self) {
            let _ = futures::executor::block_on(self.runtime.shutdown());
        }
    }

    #[test]
    fn an_earlier_failed_removal_leaves_the_same_persons_later_removal_alone() {
        for later_fails in [false, true] {
            let removals = Removals::start();
            removals.fail();
            let (_, release_first) = removals.hold();
            removals.focus("p-maya");
            removals.remove("Maya Chen");
            removals.window.update_view(|view, _, cx| {
                view.add(human("h-maya", "Maya Chen", ""), cx);
            });
            if !later_fails {
                removals.sql("DROP TRIGGER fail_removal;");
            }
            let (first_finished, release_later) = removals.hold();
            removals.focus("p-maya");
            removals.remove("Maya Chen");

            release_first.send(()).unwrap();
            futures::executor::block_on(first_finished).unwrap();
            removals.window.platform.dispatcher.run_until_parked();
            assert_eq!(removals.listed(), ["Jordan Lee"], "{later_fails}");
            assert!(!removals.failed(), "{later_fails}");
            assert!(!removals.adding(), "{later_fails}");
            assert!(removals.focused("p-jordan"), "{later_fails}");

            release_later.send(()).unwrap();
            removals.finish();
            assert_eq!(removals.failed(), later_fails);
            assert!(!removals.adding(), "{later_fails}");
            if later_fails {
                assert_eq!(removals.listed(), ["Jordan Lee", "Maya Chen"]);
                assert!(removals.focused("p-maya"));
            } else {
                assert_eq!(removals.listed(), ["Jordan Lee"]);
                assert!(removals.focused("p-jordan"));
            }
        }
    }

    #[test]
    fn a_person_added_by_hand_and_added_back_during_their_removal_can_be_removed_again() {
        for later_fails in [false, true] {
            let removals = Removals::watching();
            removals.sql("UPDATE session_participants SET source = 'manual';");
            let (_, release_first) = removals.hold();
            removals.focus("p-maya");
            removals.remove("Maya Chen");
            removals.window.update_view(|view, _, cx| {
                view.add(human("h-maya", "Maya Chen", ""), cx);
            });
            if later_fails {
                removals.fail();
            }
            let (_, release_later) = removals.hold();
            removals.focus("p-maya");
            removals.remove("Maya Chen");
            release_first.send(()).unwrap();
            let stored = || {
                removals.window.update_view(|view, _, _| {
                    view.stored_participants
                        .iter()
                        .find(|participant| participant.human.as_ref() == "h-maya")
                        .map(|participant| participant.id.to_string())
                })
            };
            let mut added = String::new();
            crate::test_support::block_until("the new row", || {
                removals.window.draw_tree();
                added = stored().unwrap_or_default();
                !added.is_empty() && added != "p-maya"
            });
            assert_eq!(removals.listed(), ["Jordan Lee"], "{later_fails}");

            release_later.send(()).unwrap();
            removals.finish();
            assert_eq!(removals.live().len(), usize::from(later_fails));
            assert_eq!(removals.failed(), later_fails);
            if later_fails {
                assert_eq!(removals.listed(), ["Jordan Lee", "Maya Chen"]);
                assert!(removals.focused(&added));
            } else {
                assert_eq!(removals.listed(), ["Jordan Lee"]);
                assert!(removals.focused("p-jordan"));
            }
        }
    }

    #[test]
    fn removing_one_of_two_rows_of_a_contact_keeps_the_other() {
        for name in ["Maya Chen", ""] {
            let removals = Removals::watching();
            removals.sql(
                "INSERT INTO session_participants (id,session_id,human_id,display_name,source)
                 VALUES ('p-maya-2','s','h-maya','Priya Patel','manual');",
            );
            if name.is_empty() {
                removals.sql("UPDATE humans SET name = '' WHERE id = 'h-maya';");
            }
            let other = if name.is_empty() { "Priya Patel" } else { name };
            crate::test_support::block_until("the second row", || {
                removals.window.draw_tree();
                removals.listed() == ["Jordan Lee", "Maya Chen", other]
            });
            removals.window.update_view(|view, _, cx| {
                let maya = view.participants[1].clone();
                assert_eq!(maya.id.as_ref(), "p-maya");
                view.remove(maya, cx);
            });
            assert_eq!(removals.listed(), ["Jordan Lee", other]);
            removals.finish();
            assert_eq!(removals.listed(), ["Jordan Lee", other]);
            assert_eq!(removals.live(), ["p-maya-2"]);
        }
    }

    #[test]
    fn removing_a_synced_row_keeps_the_one_just_added() {
        let removals = Removals::watching();
        removals.sql("UPDATE session_participants SET deleted_at = 'now' WHERE id = 'p-maya';");
        let rows = |count: usize| {
            crate::test_support::block_until("the rows", || {
                removals.window.draw_tree();
                removals.listed().len() == count
            });
        };
        rows(1);
        removals.window.update_view(|view, _, cx| {
            view.add(human("h-maya", "Maya Chen", ""), cx);
        });
        rows(2);
        let added = removals.live();
        removals.sql(
            "INSERT INTO session_participants (id,session_id,human_id,display_name,source)
             VALUES ('p-synced','s','h-maya','Maya Chen','manual');",
        );
        rows(3);
        removals.window.update_view(|view, _, cx| {
            let synced = view
                .participants
                .iter()
                .find(|participant| participant.id.as_ref() == "p-synced")
                .cloned()
                .unwrap();
            view.remove(synced, cx);
        });
        assert_eq!(removals.listed(), ["Jordan Lee", "Maya Chen"]);
        removals.finish();
        assert_eq!(removals.live(), added);
    }

    #[test]
    fn a_failed_second_removal_keeps_every_added_row_in_reach() {
        let removals = Removals::start();
        removals.sql("UPDATE session_participants SET source = 'manual';");
        let add = || {
            removals.window.update_view(|view, _, cx| {
                view.add(human("h-maya", "Maya Chen", ""), cx);
            });
        };
        let (_, release) = removals.hold();
        removals.remove("Maya Chen");
        add();
        removals.fail();
        removals.remove("Maya Chen");
        removals.sql("DROP TRIGGER fail_removal;");
        add();
        removals.remove("Maya Chen");
        release.send(()).unwrap();
        removals.finish();
        assert_eq!(removals.listed(), ["Jordan Lee"]);
        assert!(!removals.failed());
        assert!(removals.live().is_empty());
    }

    #[test]
    fn adding_someone_back_after_their_removal_was_saved_keeps_them() {
        let removals = Removals::start();
        let (_, release) = removals.hold();
        removals.remove("Maya Chen");
        removals.window.update_view(|view, _, cx| {
            let maya = view
                .stored_participants
                .iter()
                .position(|participant| participant.id.as_ref() == "p-maya")
                .unwrap();
            let maya = view.stored_participants.remove(maya);
            view.add(human("h-maya", "Maya Chen", ""), cx);
            view.stored_participants.push(maya);
            view.list_participants();
        });
        assert_eq!(removals.listed(), ["Jordan Lee", "Maya Chen"]);
        release.send(()).unwrap();
        removals.finish();
        assert_eq!(removals.listed(), ["Jordan Lee", "Maya Chen"]);
        assert_eq!(removals.live(), ["p-maya"]);
    }

    #[test]
    fn an_earlier_failed_add_leaves_the_same_persons_later_add_alone() {
        let removals = Removals::start();
        removals.sql(
            "INSERT INTO humans (id,name) VALUES ('h-priya','Priya Patel');
             CREATE TRIGGER fail_add BEFORE INSERT ON session_participants
             BEGIN SELECT RAISE(ABORT, 'synthetic'); END;",
        );
        let (_, release) = removals.hold();
        let add = || {
            removals.window.update_view(|view, _, cx| {
                view.add(human("h-priya", "Priya Patel", ""), cx);
            });
        };
        add();
        removals.sql("DROP TRIGGER fail_add;");
        add();
        release.send(()).unwrap();
        removals.finish();
        assert!(!removals.failed());
        assert_eq!(
            removals.window.update_view(|view, _, _| view.pending.len()),
            1
        );
    }

    #[test]
    fn a_failed_add_stays_quiet_once_the_person_is_removed_again() {
        let removals = Removals::start();
        removals.sql(
            "CREATE TRIGGER fail_add BEFORE UPDATE OF source ON session_participants
             WHEN NEW.source = 'manual' BEGIN SELECT RAISE(ABORT, 'synthetic'); END;",
        );
        let (_, release) = removals.hold();
        removals.remove("Maya Chen");
        removals.window.update_view(|view, _, cx| {
            view.add(human("h-maya", "Maya Chen", ""), cx);
        });
        removals.remove("Maya Chen");
        release.send(()).unwrap();
        removals.finish();
        assert_eq!(removals.listed(), ["Jordan Lee"]);
        assert!(!removals.failed());
        assert!(!removals.adding());
    }

    #[test]
    fn a_failed_removal_leaves_focus_the_user_moved_or_is_typing_in() {
        let removals = Removals::start();
        removals.fail();
        let (_, release) = removals.hold();
        removals.focus("p-jordan");
        removals.remove("Jordan Lee");
        assert!(removals.focused("p-maya"));
        removals.key("tab");
        assert!(!removals.focused("p-maya"));
        removals.key("shift-tab");
        assert!(removals.focused("p-maya"));
        release.send(()).unwrap();
        removals.finish();
        assert!(removals.failed());
        assert_eq!(removals.listed(), ["Jordan Lee", "Maya Chen"]);
        assert!(removals.focused("p-maya"));

        let (_, release) = removals.hold();
        removals.remove("Maya Chen");
        assert!(removals.focused("p-jordan"));
        removals.remove("Jordan Lee");
        let input = removals
            .window
            .draw_tree()
            .find(gpui::Role::TextInput, "Participants")
            .id;
        removals.window.a11y_action(gpui::accesskit::ActionRequest {
            action: gpui::accesskit::Action::SetValue,
            target_tree: gpui::accesskit::TreeId::ROOT,
            target_node: input,
            data: Some(gpui::accesskit::ActionData::Value("Ana".into())),
        });
        release.send(()).unwrap();
        removals.finish();
        assert!(removals.failed());
        assert!(removals.window.update_view(|view, window, cx| {
            view.input.focus_handle(cx).is_focused(window)
                && view.input.read(cx).buffer.text == "Ana"
        }));
    }

    #[test]
    fn a_person_added_back_during_their_removal_stays_listed() {
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let view_runtime = runtime.clone();
        let window = crate::ui::a11y::TestA11yWindow::open(
            gpui::size(px(320.), px(500.)),
            |cx| cx.set_global(crate::i18n::LocaleState::new("en")),
            move |window, cx| {
                MeetingInfo::new(
                    view_runtime,
                    SessionId("s".into()),
                    Clock::default(),
                    window.window_handle(),
                    cx,
                )
            },
        );
        let row = json!({
            "participants": json!([
                {"id": "p-maya", "human_id": "h-maya", "contact": "h-maya", "name": "Maya Chen"}
            ])
            .to_string()
        });
        window.update_view(|view, _, cx| {
            view._watch = None;
            view.apply(&row, cx);
            let maya = view.participants[0].clone();
            view.remove(maya, cx);
            assert!(view.participants.is_empty());
            view.add(human("h-maya", "Maya Chen", "maya@northwind.example"), cx);
            view.apply(&row, cx);
        });
        crate::test_support::block_until("both changes to finish", || {
            let metrics = runtime.metrics();
            metrics.completed >= metrics.accepted
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
        window.platform.dispatcher.run_until_parked();
        window.update_view(|view, _, _| assert_eq!(view.participants.len(), 1));
    }

    #[test]
    fn recurring_meeting_info_updates_and_clears_series_default_template() {
        use gpui::Role;

        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("meeting_info_series_template.sqlite"),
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
        sql(
            "INSERT INTO templates (id,title,description,pinned,icon_json,sections_json) VALUES
             ('tpl-standup','Standup','Daily sync',0,'','[]')",
            vec![],
        );
        sql(
            "INSERT INTO sessions (id,title,series_id,event_json) VALUES
             ('s-rec','Weekly Sync','weekly-sync','{\"title\":\"Weekly Sync\",\"started_at\":\"2026-11-16T09:00:00Z\",\"ended_at\":\"2026-11-16T09:30:00Z\",\"recurrence_series_id\":\"weekly-sync\"}')",
            vec![],
        );
        let view_runtime = runtime.clone();
        let window = crate::ui::a11y::TestA11yWindow::open(
            gpui::size(px(320.), px(500.)),
            |cx| cx.set_global(crate::i18n::LocaleState::new("en")),
            move |window, cx| {
                MeetingInfo::new(
                    view_runtime,
                    SessionId("s-rec".into()),
                    Clock {
                        use_24_hour_time: false,
                        timezone: Some(chrono_tz::UTC),
                    },
                    window.window_handle(),
                    cx,
                )
            },
        );
        let settle = |ready: &dyn Fn(&MeetingInfo) -> bool| {
            for _ in 0..400 {
                window.platform.dispatcher.run_until_parked();
                if window.update_view(|view, _, _| ready(view)) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!(
                "meeting info did not settle: message={:?} series_id={:?} loaded={} picking={} saving={} rules={:?}",
                window.update_view(|view, _, _| view.message),
                window.update_view(|view, _, _| view.series_id.clone()),
                window.update_view(|view, _, _| view.series_templates_loaded),
                window.update_view(|view, _, _| view.picking_template),
                window.update_view(|view, _, _| view.saving_template),
                window.update_view(|view, _, _| view.rules.templates.clone()),
            );
        };
        settle(&|view| view.series_templates_loaded && !view.series_id.is_empty());

        let tree = window.draw_tree();
        let btn = tree.find(Role::Button, "Default template: Default (Auto)");
        window.press(btn.id);

        let picker_tree = window.draw_tree();
        let standup = picker_tree.find(Role::MenuItemCheckBox, "Standup");
        window.press(standup.id);
        settle(&|view| {
            !view.saving_template
                && view
                    .rules
                    .template("weekly-sync")
                    .is_some_and(|id| &**id == "tpl-standup")
        });
        let after_set = window.draw_tree();
        let set_btn = after_set.find(Role::Button, "Default template: Standup");

        window.press(set_btn.id);
        let picker_tree = window.draw_tree();
        let auto = picker_tree.find(Role::MenuItemCheckBox, "Default (Auto)");
        window.press(auto.id);
        settle(&|view| !view.saving_template && view.rules.template("weekly-sync").is_none());
        let after_clear = window.draw_tree();
        after_clear.find(Role::Button, "Default template: Default (Auto)");

        window.update_view(|view, _, _| {
            view._watch = None;
            view.cancel.cancel();
        });
        futures::executor::block_on(runtime.shutdown()).unwrap();
    }
}
