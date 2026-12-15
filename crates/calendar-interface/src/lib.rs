use chrono::{DateTime, Utc};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CalendarProviderType {
    Apple,
    Google,
    Outlook,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EventFilter {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub calendar_tracking_id: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CalendarListItem {
    pub provider: CalendarProviderType,
    pub id: String,
    pub title: String,
    pub source: Option<String>,
    pub color: Option<String>,
    pub is_primary: Option<bool>,
    pub can_edit: Option<bool>,
    pub raw: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CreateEventInput {
    pub calendar_tracking_id: String,
    pub title: String,
    pub started_at: String,
    pub ended_at: String,
    pub is_all_day: Option<bool>,
    pub location: Option<String>,
    pub notes: Option<String>,
    pub url: Option<String>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CalendarEvent {
    pub provider: CalendarProviderType,

    pub id: String,
    #[serde(default)]
    pub legacy_ids: Vec<String>,
    pub calendar_id: String,

    pub external_id: String,

    pub title: String,
    pub description: Option<String>,
    pub location: Option<String>,
    pub url: Option<String>,
    pub meeting_link: Option<String>,

    pub started_at: String,
    pub ended_at: String,
    pub timezone: Option<String>,
    pub is_all_day: bool,

    pub status: EventStatus,
    pub organizer: Option<EventPerson>,
    pub attendees: Vec<EventAttendee>,
    #[serde(default)]
    pub attendance: Option<EventAttendance>,

    pub has_recurrence_rules: bool,
    pub recurring_event_id: Option<String>,

    pub raw: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EventStatus {
    Confirmed,
    Tentative,
    Cancelled,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EventPerson {
    pub name: Option<String>,
    pub email: Option<String>,
    pub is_current_user: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct EventAttendee {
    pub name: Option<String>,
    pub email: Option<String>,
    pub is_current_user: bool,
    pub status: AttendeeStatus,
    pub role: AttendeeRole,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttendeeStatus {
    #[default]
    Pending,
    Accepted,
    Tentative,
    Declined,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttendeeRole {
    Chair,
    #[default]
    Required,
    Optional,
    NonParticipant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SelfAttendanceStatus {
    Organizer,
    Accepted,
    Tentative,
    Pending,
    Declined,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttendanceRosterStatus {
    Complete,
    Incomplete,
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AttendanceResponseCounts {
    pub accepted: u32,
    pub tentative: u32,
    pub pending: u32,
    pub declined: u32,
    pub unknown: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EventAttendance {
    pub self_status: SelfAttendanceStatus,
    pub roster_status: AttendanceRosterStatus,
    pub others: AttendanceResponseCounts,
}
