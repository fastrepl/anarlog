//! Schedules pre-meeting brief preparation before upcoming calendar meetings start.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use chrono::{DateTime, Local, NaiveDate, TimeZone};
use serde_json::Value;

const RETRY_COOLDOWN_MS: i64 = 60_000;
pub const MAX_FAILED_ATTEMPTS: u32 = 3;
pub const MAX_BRIEFS_PER_DAY: u32 = 20;

/// Non-all-day calendar events with a start timestamp, attendees, and shipping's ignored flags.
pub const UPCOMING_BRIEF_SQL: &str = "SELECT e.id, e.started_at, e.participants_json, e.attendance_json,
        EXISTS(SELECT 1 FROM app_settings a,
            json_each(CASE WHEN json_valid(a.value_json) AND json_type(a.value_json) = 'array' THEN a.value_json ELSE '[]' END) ignored
            WHERE ignored.type = 'object' AND (
                (a.id = 'ignored_events' AND e.tracking_id_event <> '' AND json_extract(ignored.value,'$.tracking_id') = e.tracking_id_event)
                OR (a.id = 'ignored_recurring_series' AND e.recurrence_series_id <> ''
                    AND json_extract(ignored.value,'$.id') = e.recurrence_series_id))) AS ignored
    FROM events e
    WHERE e.deleted_at IS NULL AND e.is_all_day = 0 AND e.started_at <> ''";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BriefMeeting {
    pub id: Arc<str>,
    pub started_at: Arc<str>,
    pub has_attendees: bool,
    pub declined: bool,
    pub ignored: bool,
}

impl BriefMeeting {
    pub fn from_row(row: &Value) -> Self {
        let participants_raw = row["participants_json"].as_str().unwrap_or("[]");
        let has_attendees = serde_json::from_str::<Vec<Value>>(participants_raw)
            .unwrap_or_default()
            .iter()
            .any(|participant| {
                participant.is_object()
                    && participant["is_current_user"] != true
                    && (!participant["email"]
                        .as_str()
                        .unwrap_or("")
                        .trim()
                        .is_empty()
                        || !participant["name"].as_str().unwrap_or("").trim().is_empty())
            });
        let declined = row["attendance_json"]
            .as_str()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
            .is_some_and(|attendance| attendance["self_status"] == "declined");
        Self {
            id: row["id"].as_str().unwrap_or_default().into(),
            started_at: row["started_at"].as_str().unwrap_or_default().into(),
            has_attendees,
            declined,
            ignored: row["ignored"].as_i64() == Some(1) || row["ignored"] == true,
        }
    }

    pub fn start_ms(&self) -> Option<i64> {
        DateTime::parse_from_rfc3339(&self.started_at)
            .ok()
            .map(|time| time.timestamp_millis())
    }

    pub fn eligible(&self) -> bool {
        !self.id.is_empty() && !self.ignored && !self.declined && self.has_attendees
    }

    pub fn minutes_until_start(&self, now_ms: i64) -> Option<i64> {
        let start = self.start_ms()?;
        Some(((start - now_ms).max(0) + 59_999) / 60_000)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BriefAttemptOutcome {
    Written,
    Skipped,
    RetryLater,
    Failed,
}

#[derive(Default)]
pub struct BriefScheduler {
    meetings: Vec<BriefMeeting>,
    written: HashSet<Arc<str>>,
    skipped: HashSet<Arc<str>>,
    retry_after: HashMap<Arc<str>, i64>,
    failures: HashMap<Arc<str>, u32>,
    written_today: Option<(NaiveDate, u32)>,
}

fn local_day(now_ms: i64) -> Option<NaiveDate> {
    Local
        .timestamp_millis_opt(now_ms)
        .single()
        .map(|time| time.date_naive())
}

fn next_local_midnight(now_ms: i64) -> Option<i64> {
    next_midnight(&Local, now_ms)
}

fn next_midnight<Tz: TimeZone>(zone: &Tz, now_ms: i64) -> Option<i64> {
    let day = zone
        .timestamp_millis_opt(now_ms)
        .single()?
        .date_naive()
        .succ_opt()?;
    (0..=2)
        .find_map(|hour| {
            zone.from_local_datetime(&day.and_hms_opt(hour, 0, 0)?)
                .earliest()
        })
        .map(|time| time.timestamp_millis())
}

impl BriefScheduler {
    /// Replaces the tracked meetings, clearing unwritten skip/retry guards for any meeting whose
    /// scheduled start time changed. Returns `true` when at least one meeting's start time moved.
    pub fn replace(&mut self, meetings: Vec<BriefMeeting>) -> bool {
        let previous_starts: HashMap<Arc<str>, Arc<str>> = self
            .meetings
            .iter()
            .map(|meeting| (meeting.id.clone(), meeting.started_at.clone()))
            .collect();
        let live: HashSet<Arc<str>> = meetings.iter().map(|meeting| meeting.id.clone()).collect();
        self.written.retain(|id| live.contains(id));
        self.skipped.retain(|id| live.contains(id));
        self.retry_after.retain(|id, _| live.contains(id));
        self.failures.retain(|id, _| live.contains(id));
        let mut rescheduled = false;
        for meeting in &meetings {
            if previous_starts
                .get(&meeting.id)
                .is_some_and(|prev| prev != &meeting.started_at)
            {
                self.skipped.remove(&meeting.id);
                self.retry_after.remove(&meeting.id);
                self.failures.remove(&meeting.id);
                rescheduled = true;
            }
        }
        self.meetings = meetings;
        rescheduled
    }

    fn written_on(&self, now_ms: i64) -> u32 {
        match (self.written_today, local_day(now_ms)) {
            (Some((day, count)), Some(today)) if day == today => count,
            _ => 0,
        }
    }

    fn capped_until(&self, now_ms: i64) -> Option<i64> {
        (self.written_on(now_ms) >= MAX_BRIEFS_PER_DAY)
            .then(|| next_local_midnight(now_ms).unwrap_or(i64::MAX))
    }

    pub fn select_due(&self, now_ms: i64, lead_minutes: u32) -> Vec<BriefMeeting> {
        if self.capped_until(now_ms).is_some() {
            return Vec::new();
        }
        let lead_ms = i64::from(lead_minutes.max(1)) * 60_000;
        let mut due: Vec<&BriefMeeting> = self
            .meetings
            .iter()
            .filter(|meeting| meeting.eligible())
            .filter(|meeting| !self.settled(&meeting.id))
            .filter(|meeting| {
                self.retry_after
                    .get(&meeting.id)
                    .is_none_or(|until| now_ms >= *until)
            })
            .filter(|meeting| {
                meeting
                    .start_ms()
                    .is_some_and(|start| now_ms <= start && start - now_ms <= lead_ms)
            })
            .collect();
        due.sort_by(|a, b| {
            a.start_ms()
                .unwrap_or(i64::MAX)
                .cmp(&b.start_ms().unwrap_or(i64::MAX))
                .then_with(|| a.id.cmp(&b.id))
        });
        due.into_iter().cloned().collect()
    }

    pub fn mark_outcome(&mut self, event_id: &str, outcome: BriefAttemptOutcome, now_ms: i64) {
        match outcome {
            BriefAttemptOutcome::Written => {
                self.retry_after.remove(event_id);
                self.skipped.remove(event_id);
                self.failures.remove(event_id);
                if self.written.insert(event_id.into())
                    && let Some(today) = local_day(now_ms)
                {
                    self.written_today = Some((today, self.written_on(now_ms) + 1));
                }
            }
            BriefAttemptOutcome::Skipped => {
                self.retry_after.remove(event_id);
                self.skipped.insert(event_id.into());
            }
            BriefAttemptOutcome::RetryLater => {
                self.retry_after
                    .insert(event_id.into(), now_ms + RETRY_COOLDOWN_MS);
            }
            BriefAttemptOutcome::Failed => {
                *self.failures.entry(event_id.into()).or_default() += 1;
                self.mark_outcome(event_id, BriefAttemptOutcome::RetryLater, now_ms);
            }
        }
    }

    fn settled(&self, event_id: &str) -> bool {
        self.written.contains(event_id)
            || self.skipped.contains(event_id)
            || self
                .failures
                .get(event_id)
                .is_some_and(|failures| *failures >= MAX_FAILED_ATTEMPTS)
    }

    /// Clears only unwritten (skipped or cooled-down) in-memory attempts, e.g. after a CRM
    /// integration reconnects, while keeping already-written meetings suppressed.
    pub fn reset_skipped_attempts(&mut self) {
        self.skipped.clear();
        self.retry_after.clear();
    }

    /// Clears all in-memory completion and retry guards when brief settings or account/client
    /// state change so events can be re-evaluated. Already-written notes stay deduplicated in
    /// SQLite.
    pub fn reset_attempts(&mut self) {
        self.written.clear();
        self.skipped.clear();
        self.retry_after.clear();
    }

    pub fn next_wake(&self, now_ms: i64, lead_minutes: u32) -> Option<Duration> {
        let lead_ms = i64::from(lead_minutes.max(1)) * 60_000;
        let capped_until = self.capped_until(now_ms);
        let mut earliest: Option<i64> = None;
        for meeting in self.meetings.iter().filter(|meeting| meeting.eligible()) {
            if self.settled(&meeting.id) {
                continue;
            }
            let Some(start) = meeting.start_ms() else {
                continue;
            };
            if start < now_ms {
                continue;
            }
            let mut wake_at = (start - lead_ms).max(now_ms);
            if let Some(retry_at) = self.retry_after.get(&meeting.id) {
                wake_at = wake_at.max(*retry_at);
            }
            if let Some(until) = capped_until {
                wake_at = wake_at.max(until);
            }
            if wake_at <= start {
                earliest = Some(earliest.map_or(wake_at, |best| best.min(wake_at)));
            }
        }
        earliest.map(|at| Duration::from_millis((at - now_ms).max(0) as u64))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn row(
        id: &str,
        started_at: &str,
        participants: Value,
        declined: bool,
        ignored: bool,
    ) -> BriefMeeting {
        BriefMeeting::from_row(&json!({
            "id": id,
            "started_at": started_at,
            "participants_json": participants.to_string(),
            "attendance_json": if declined {
                json!({"self_status": "declined"}).to_string()
            } else {
                json!({"self_status": "accepted"}).to_string()
            },
            "ignored": ignored,
        }))
    }

    #[test]
    fn selects_due_upcoming_meetings_in_lead_window_and_computes_wake() {
        let now = DateTime::parse_from_rfc3339("2026-11-25T10:00:00Z")
            .unwrap()
            .timestamp_millis();
        let attendees = json!([{"name": "Ada", "email": "ada@acme.com", "is_current_user": false}]);
        let solo = json!([{"name": "Me", "email": "me@acme.com", "is_current_user": true}]);

        let mut scheduler = BriefScheduler::default();
        scheduler.replace(vec![
            row(
                "past",
                "2026-11-25T09:59:00Z",
                attendees.clone(),
                false,
                false,
            ),
            row("solo", "2026-11-25T10:05:00Z", solo, false, false),
            row(
                "declined",
                "2026-11-25T10:05:00Z",
                attendees.clone(),
                true,
                false,
            ),
            row(
                "ignored",
                "2026-11-25T10:05:00Z",
                attendees.clone(),
                false,
                true,
            ),
            row(
                "due-soon",
                "2026-11-25T10:10:00Z",
                attendees.clone(),
                false,
                false,
            ),
            row("later", "2026-11-25T10:25:00Z", attendees, false, false),
        ]);

        let due = scheduler.select_due(now, 15);
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].id.as_ref(), "due-soon");
        assert_eq!(due[0].minutes_until_start(now), Some(10));

        assert_eq!(scheduler.next_wake(now, 15), Some(Duration::ZERO));
        scheduler.mark_outcome("due-soon", BriefAttemptOutcome::Written, now);
        assert!(scheduler.select_due(now, 15).is_empty());
        assert_eq!(
            scheduler.next_wake(now, 15),
            Some(Duration::from_secs(10 * 60))
        );
    }

    #[test]
    fn transient_failure_waits_for_cooldown_before_retry() {
        let now = DateTime::parse_from_rfc3339("2026-11-25T10:00:00Z")
            .unwrap()
            .timestamp_millis();
        let attendees = json!([{"name": "Ada", "email": "ada@acme.com", "is_current_user": false}]);

        let mut scheduler = BriefScheduler::default();
        scheduler.replace(vec![row(
            "due",
            "2026-11-25T10:10:00Z",
            attendees,
            false,
            false,
        )]);

        scheduler.mark_outcome("due", BriefAttemptOutcome::RetryLater, now);
        assert!(scheduler.select_due(now + 10_000, 15).is_empty());
        assert_eq!(
            scheduler.next_wake(now + 10_000, 15),
            Some(Duration::from_millis(50_000))
        );
        assert_eq!(scheduler.select_due(now + RETRY_COOLDOWN_MS, 15).len(), 1);
    }

    #[test]
    fn reset_skipped_attempts_revisits_skipped_and_retry_events_but_keeps_written_done() {
        let now = DateTime::parse_from_rfc3339("2026-11-25T10:00:00Z")
            .unwrap()
            .timestamp_millis();
        let attendees = json!([{"name": "Ada", "email": "ada@acme.com", "is_current_user": false}]);

        let mut scheduler = BriefScheduler::default();
        scheduler.replace(vec![
            row(
                "written",
                "2026-11-25T10:05:00Z",
                attendees.clone(),
                false,
                false,
            ),
            row(
                "skipped-crm",
                "2026-11-25T10:08:00Z",
                attendees.clone(),
                false,
                false,
            ),
            row("retrying", "2026-11-25T10:10:00Z", attendees, false, false),
        ]);

        scheduler.mark_outcome("written", BriefAttemptOutcome::Written, now);
        scheduler.mark_outcome("skipped-crm", BriefAttemptOutcome::Skipped, now);
        scheduler.mark_outcome("retrying", BriefAttemptOutcome::RetryLater, now);
        assert!(scheduler.select_due(now + 5_000, 15).is_empty());

        scheduler.reset_skipped_attempts();
        let revisited: Vec<String> = scheduler
            .select_due(now + 5_000, 15)
            .into_iter()
            .map(|meeting| meeting.id.to_string())
            .collect();
        assert_eq!(revisited, ["skipped-crm", "retrying"]);
    }

    #[test]
    fn failed_generations_stop_after_three_attempts_but_other_retries_do_not_count() {
        let now = DateTime::parse_from_rfc3339("2026-11-25T10:00:00Z")
            .unwrap()
            .timestamp_millis();
        let attendees = json!([{"name": "Ada", "email": "ada@acme.com", "is_current_user": false}]);

        let mut scheduler = BriefScheduler::default();
        scheduler.replace(vec![row(
            "due",
            "2026-11-25T10:50:00Z",
            attendees,
            false,
            false,
        )]);

        let mut at = now;
        for _ in 0..5 {
            scheduler.mark_outcome("due", BriefAttemptOutcome::RetryLater, at);
            at += RETRY_COOLDOWN_MS;
        }
        for attempt in 1..=MAX_FAILED_ATTEMPTS {
            assert_eq!(scheduler.select_due(at, 60).len(), 1, "attempt {attempt}");
            scheduler.mark_outcome("due", BriefAttemptOutcome::Failed, at);
            at += RETRY_COOLDOWN_MS;
        }
        assert!(scheduler.select_due(at, 60).is_empty());
        assert_eq!(scheduler.next_wake(at, 60), None);

        scheduler.reset_skipped_attempts();
        scheduler.reset_attempts();
        assert!(scheduler.select_due(at, 60).is_empty());
        assert_eq!(scheduler.next_wake(at, 60), None);

        scheduler.replace(vec![row(
            "due",
            "2026-11-25T10:55:00Z",
            json!([{"name": "Ada", "email": "ada@acme.com", "is_current_user": false}]),
            false,
            false,
        )]);
        assert_eq!(scheduler.select_due(at, 60).len(), 1);
    }

    #[test]
    fn the_daily_cap_ends_at_the_first_valid_hour_when_midnight_is_skipped() {
        use chrono_tz::America::Havana;

        let before_gap = Havana
            .with_ymd_and_hms(2026, 3, 7, 12, 0, 0)
            .unwrap()
            .timestamp_millis();
        let first_hour = Havana
            .with_ymd_and_hms(2026, 3, 8, 1, 0, 0)
            .unwrap()
            .timestamp_millis();
        assert_eq!(next_midnight(&Havana, before_gap), Some(first_hour));
    }

    #[test]
    fn written_briefs_stop_at_the_daily_cap_until_the_next_day() {
        let now = DateTime::parse_from_rfc3339("2026-11-25T10:00:00Z")
            .unwrap()
            .timestamp_millis();
        let attendees = json!([{"name": "Ada", "email": "ada@acme.com", "is_current_user": false}]);
        let start = |minutes: i64| {
            DateTime::from_timestamp_millis(now + minutes * 60_000)
                .unwrap()
                .to_rfc3339()
        };

        let mut meetings: Vec<BriefMeeting> = (0..=MAX_BRIEFS_PER_DAY)
            .map(|index| {
                row(
                    &format!("today-{index}"),
                    &start(30),
                    attendees.clone(),
                    false,
                    false,
                )
            })
            .collect();
        meetings.push(row(
            "tomorrow",
            &start(24 * 60 + 30),
            attendees,
            false,
            false,
        ));
        let mut scheduler = BriefScheduler::default();
        scheduler.replace(meetings);

        for index in 0..MAX_BRIEFS_PER_DAY {
            scheduler.mark_outcome(&format!("today-{index}"), BriefAttemptOutcome::Written, now);
        }
        assert!(scheduler.select_due(now, 60).is_empty());
        let wake = scheduler.next_wake(now, 60).expect("tomorrow's meeting");
        assert!(wake >= Duration::from_millis((next_local_midnight(now).unwrap() - now) as u64));

        let tomorrow = now + 24 * 60 * 60_000;
        let due: Vec<String> = scheduler
            .select_due(tomorrow, 60)
            .into_iter()
            .map(|meeting| meeting.id.to_string())
            .collect();
        assert_eq!(due, ["tomorrow"]);
    }
}
