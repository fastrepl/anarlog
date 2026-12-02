use std::collections::HashSet;

use anlg_http::HttpClient;

use crate::error::Error;
use crate::types::{
    CreateEventRequest, Event, ListCalendarsResponse, ListEventsRequest, ListEventsResponse,
};

const GRAPH_V1_PREFIX: &str = "https://graph.microsoft.com/v1.0";
const MAX_PAGES: usize = 1_000;

#[derive(Clone, Copy)]
enum CollectionTarget<'a> {
    Calendars,
    CalendarEvents {
        calendar_id: &'a str,
        endpoint: &'static str,
    },
}

pub struct OutlookCalendarClient<C> {
    http: C,
}

impl<C: HttpClient> OutlookCalendarClient<C> {
    pub fn new(http: C) -> Self {
        Self { http }
    }

    pub async fn list_calendars(&self) -> Result<ListCalendarsResponse, Error> {
        let bytes = self.http.get("/me/calendars").await.map_err(Error::Http)?;
        let mut response: ListCalendarsResponse = serde_json::from_slice(&bytes)?;
        let mut seen = HashSet::new();
        while let Some(link) = response.odata_next_link.take() {
            let path = next_page_path(&link, CollectionTarget::Calendars, &mut seen)?;
            let bytes = self.http.get(&path).await.map_err(Error::Http)?;
            let page: ListCalendarsResponse = serde_json::from_slice(&bytes)?;
            response.value.extend(page.value);
            response.odata_next_link = page.odata_next_link;
        }
        Ok(response)
    }

    pub async fn list_events(&self, req: ListEventsRequest) -> Result<ListEventsResponse, Error> {
        let encoded_calendar_id = urlencoding::encode(&req.calendar_id);

        let use_calendar_view = req.start_date_time.is_some() && req.end_date_time.is_some();
        let endpoint = if use_calendar_view {
            "calendarView"
        } else {
            "events"
        };
        let base_path = format!("/me/calendars/{encoded_calendar_id}/{endpoint}");

        let mut query_parts: Vec<String> = Vec::new();

        if let Some(ref start) = req.start_date_time {
            query_parts.push(format!(
                "startDateTime={}",
                urlencoding::encode(&start.to_rfc3339())
            ));
        }
        if let Some(ref end) = req.end_date_time {
            query_parts.push(format!(
                "endDateTime={}",
                urlencoding::encode(&end.to_rfc3339())
            ));
        }
        if let Some(top) = req.top {
            query_parts.push(format!("$top={top}"));
        }
        if let Some(skip) = req.skip {
            query_parts.push(format!("$skip={skip}"));
        }
        if let Some(ref filter) = req.filter {
            query_parts.push(format!("$filter={}", urlencoding::encode(filter)));
        }
        if let Some(ref select) = req.select {
            query_parts.push(format!("$select={}", select.join(",")));
        }
        if let Some(ref order_by) = req.order_by {
            query_parts.push(format!("$orderby={}", urlencoding::encode(order_by)));
        }

        let full_path = if query_parts.is_empty() {
            base_path
        } else {
            format!("{}?{}", base_path, query_parts.join("&"))
        };

        let bytes = self.http.get(&full_path).await.map_err(Error::Http)?;
        let mut response: ListEventsResponse = serde_json::from_slice(&bytes)?;
        // Explicit limits retain the public API's bounded page and continuation link.
        if req.top.is_some() {
            return Ok(response);
        }
        let target = CollectionTarget::CalendarEvents {
            calendar_id: &req.calendar_id,
            endpoint,
        };
        let mut seen = HashSet::new();
        while let Some(link) = response.odata_next_link.take() {
            let path = next_page_path(&link, target, &mut seen)?;
            let bytes = self.http.get(&path).await.map_err(Error::Http)?;
            let page: ListEventsResponse = serde_json::from_slice(&bytes)?;
            response.value.extend(page.value);
            response.odata_next_link = page.odata_next_link;
        }
        Ok(response)
    }

    pub async fn create_event(&self, req: CreateEventRequest) -> Result<Event, Error> {
        let encoded_calendar_id = urlencoding::encode(&req.calendar_id);
        let path = format!("/me/calendars/{encoded_calendar_id}/events");

        let body = serde_json::to_vec(&req.event)?;
        let bytes = self
            .http
            .post(&path, body, "application/json")
            .await
            .map_err(Error::Http)?;
        let event: Event = serde_json::from_slice(&bytes)?;
        Ok(event)
    }
}

fn next_page_path(
    link: &str,
    target: CollectionTarget<'_>,
    seen: &mut HashSet<String>,
) -> Result<String, Error> {
    // Keep Graph's opaque query intact, but never send the connection to another resource.
    let path = link
        .strip_prefix(GRAPH_V1_PREFIX)
        .filter(|path| !path.contains('#'))
        .and_then(|path| {
            let (resource, query) = path.split_once('?')?;
            if query.is_empty() {
                return None;
            }
            let normalized_resource = normalize_collection_resource(resource, target)?;
            Some(format!("{normalized_resource}?{query}"))
        })
        .ok_or(Error::InvalidNextLink)?;
    if seen.len() >= MAX_PAGES - 1 {
        return Err(Error::TooManyPages);
    }
    if !seen.insert(path.clone()) {
        return Err(Error::RepeatedNextLink);
    }
    Ok(path)
}

fn normalize_collection_resource(resource: &str, target: CollectionTarget<'_>) -> Option<String> {
    let stripped = resource.strip_prefix('/')?;
    if stripped.is_empty() || stripped.chars().any(|ch| ch == '\\' || ch.is_control()) {
        return None;
    }

    let (user_prefix, rest) = strip_user_prefix(stripped)?;

    match target {
        CollectionTarget::Calendars => rest
            .eq_ignore_ascii_case("calendars")
            .then(|| format!("/{user_prefix}/{rest}")),
        CollectionTarget::CalendarEvents {
            calendar_id,
            endpoint,
        } => {
            let (cal_part, ep) = rest.rsplit_once('/')?;
            if !ep.eq_ignore_ascii_case(endpoint) {
                return None;
            }
            if let Some((prefix, raw_id)) = cal_part.split_once('/')
                && prefix.eq_ignore_ascii_case("calendars")
            {
                if raw_id.is_empty() || raw_id.contains('/') || is_dot_segment(raw_id) {
                    return None;
                }
                return decode_segment(raw_id, false)
                    .is_some_and(|decoded| decoded == calendar_id)
                    .then(|| format!("/{user_prefix}/{cal_part}/{ep}"));
            }
            let (open_prefix, raw_id, close_suffix) = split_odata_key(cal_part, "calendars")?;
            if decode_segment(raw_id, true).as_deref() != Some(calendar_id) {
                return None;
            }
            // Percent-encode raw slashes inside the validated OData key so downstream proxy
            // URL construction never splits or drops adjacent slashes (`//`).
            let safe_id = raw_id.replace('/', "%2F");
            Some(format!(
                "/{user_prefix}/{open_prefix}{safe_id}{close_suffix}/{ep}"
            ))
        }
    }
}

fn strip_user_prefix(stripped: &str) -> Option<(&str, &str)> {
    let (first, rest) = stripped.split_once('/')?;
    if first.eq_ignore_ascii_case("me") {
        return Some((first, rest));
    }
    if first.eq_ignore_ascii_case("users") {
        let (uid, after_uid) = rest.split_once('/')?;
        if uid.is_empty() || is_dot_segment(uid) || !is_valid_user_id(uid, false) {
            return None;
        }
        let prefix_len = first.len() + 1 + uid.len();
        return Some((&stripped[..prefix_len], after_uid));
    }
    if let Some((_, uid, _)) = split_odata_key(first, "users") {
        return is_valid_user_id(uid, true).then_some((first, rest));
    }
    None
}

fn is_dot_segment(segment: &str) -> bool {
    matches!(segment, "." | "..")
        || urlencoding::decode(segment).is_ok_and(|decoded| matches!(decoded.as_ref(), "." | ".."))
}

fn is_valid_user_id(raw: &str, odata_quoted: bool) -> bool {
    decode_segment(raw, odata_quoted).is_some_and(|decoded| {
        !decoded.is_empty()
            && !matches!(decoded.as_str(), "." | "..")
            && !decoded
                .chars()
                .any(|ch| matches!(ch, '/' | '\\' | '?' | '#') || ch.is_control())
    })
}

fn split_odata_key<'a>(segment: &'a str, entity_set: &str) -> Option<(&'a str, &'a str, &'a str)> {
    let prefix_len = entity_set.len();
    let name = segment.get(..prefix_len)?;
    if !name.eq_ignore_ascii_case(entity_set) {
        return None;
    }
    let inner = segment
        .get(prefix_len..)?
        .strip_prefix('(')?
        .strip_suffix(')')?;
    if let Some(quoted) = inner.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        let open_end = prefix_len + 2;
        let close_start = segment.len() - 2;
        return Some((&segment[..open_end], quoted, &segment[close_start..]));
    }
    let start = inner.get(..3)?;
    let mid = inner.get(3..)?;
    let split = mid.len().checked_sub(3)?;
    let quoted = mid.get(..split)?;
    let end = mid.get(split..)?;
    if start.eq_ignore_ascii_case("%27") && end.eq_ignore_ascii_case("%27") {
        let open_end = prefix_len + 4;
        let close_start = segment.len() - 4;
        return Some((&segment[..open_end], quoted, &segment[close_start..]));
    }
    None
}

fn decode_segment(raw: &str, odata_quoted: bool) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    if odata_quoted {
        // OData string literals escape single quotes as `''`; reject unescaped single quotes.
        let mut unescaped = String::with_capacity(raw.len());
        let mut chars = raw.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\'' {
                if chars.next() != Some('\'') {
                    return None;
                }
                unescaped.push('\'');
            } else {
                unescaped.push(ch);
            }
        }
        let decoded = urlencoding::decode(&unescaped).ok()?;
        Some(decoded.into_owned())
    } else {
        let decoded = urlencoding::decode(raw).ok()?;
        Some(decoded.into_owned())
    }
}

#[cfg(test)]
mod tests;
