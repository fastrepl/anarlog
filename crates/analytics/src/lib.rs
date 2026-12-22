use std::collections::HashMap;
use std::sync::Arc;

mod error;

pub use error::*;

use posthog_rs::{ClientOptions, Event};

fn is_valid_session_id(value: &str) -> bool {
    let mut parts = value.split('-');
    let lengths = [8usize, 4, 4, 4, 12];
    value.len() == 36
        && lengths.into_iter().all(|len| {
            parts.next().is_some_and(|part| {
                part.len() == len && part.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        })
        && parts.next().is_none()
}

fn is_sensitive_property(key: &str, value: &serde_json::Value) -> bool {
    let key = key.to_ascii_lowercase();
    if key == "bundle_id" {
        return false;
    }
    if matches!(key.as_str(), "has_email" | "has_event_id") && value.is_boolean() {
        return false;
    }
    matches!(
        key.as_str(),
        "email"
            | "address"
            | "condition"
            | "contact"
            | "customer_id"
            | "diagnosis"
            | "error"
            | "health"
            | "medical"
            | "name"
            | "user_id"
            | "account_id"
            | "team_id"
            | "session_id"
            | "file_id"
            | "note_id"
            | "meeting_id"
            | "transcript"
            | "title"
            | "prompt"
            | "content"
            | "body"
            | "text"
            | "message"
            | "participant"
            | "patient"
            | "request"
            | "response"
            | "speaker"
            | "ip"
            | "ip_address"
            | "url"
            | "path"
            | "query"
    ) || key.ends_with("_id")
        || key.ends_with("_email")
        || key.ends_with("_url")
        || key.ends_with("_path")
}

fn sanitized_properties(
    properties: &HashMap<String, serde_json::Value>,
) -> HashMap<String, serde_json::Value> {
    properties
        .iter()
        .filter_map(|(key, value)| {
            sanitized_entry(key, value, true).map(|value| (key.clone(), value))
        })
        .collect()
}

fn sanitized_entry(
    key: &str,
    value: &serde_json::Value,
    allow_revision: bool,
) -> Option<serde_json::Value> {
    if key == "sentry_event_id" && allow_revision {
        return value
            .as_str()
            .filter(|id| is_sentry_event_id(id))
            .map(|id| serde_json::Value::String(id.to_string()));
    }
    if is_sensitive_property(key, value) {
        return None;
    }
    match key {
        "serving_revision" if allow_revision => value
            .as_str()
            .filter(|revision| {
                revision.len() == 40 && revision.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
            .map(|revision| serde_json::Value::String(revision.to_string())),
        "git_hash" if allow_revision => value
            .as_str()
            .filter(|hash| is_safe_git_hash(hash))
            .map(|hash| serde_json::Value::String(hash.to_string())),
        "account_created_date" | "trial_end_date" | "created_at" => match value {
            serde_json::Value::Null => Some(serde_json::Value::Null),
            serde_json::Value::String(ts) if is_safe_rfc3339_timestamp(ts) => {
                Some(serde_json::Value::String(ts.clone()))
            }
            _ => None,
        },
        "$ai_model" | "llm_model" | "stt_model" | "current_llm_model" | "current_stt_model" => {
            match value {
                serde_json::Value::Null => Some(serde_json::Value::Null),
                serde_json::Value::String(model) if is_safe_model_id(model) => {
                    Some(serde_json::Value::String(model.clone()))
                }
                _ => None,
            }
        }
        _ => sanitized_value(value),
    }
}

fn sanitized_value(value: &serde_json::Value) -> Option<serde_json::Value> {
    match value {
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
            Some(value.clone())
        }
        serde_json::Value::String(value) => {
            is_safe_analytics_string(value).then(|| serde_json::Value::String(value.clone()))
        }
        serde_json::Value::Array(values) => values
            .iter()
            .map(sanitized_value)
            .collect::<Option<Vec<_>>>()
            .map(serde_json::Value::Array),
        serde_json::Value::Object(values) => Some(serde_json::Value::Object(
            values
                .iter()
                .filter_map(|(key, value)| {
                    sanitized_entry(key, value, false).map(|value| (key.clone(), value))
                })
                .collect(),
        )),
    }
}

/// Sentry's own event id form: a random UUID as 32 lowercase hex digits.
fn is_sentry_event_id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_safe_git_hash(value: &str) -> bool {
    ((7..=40).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        || is_safe_analytics_string(value)
}

fn is_safe_rfc3339_timestamp(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() < 20 || bytes.len() > 35 {
        return false;
    }
    let digits = |range: std::ops::Range<usize>| {
        bytes
            .get(range)
            .is_some_and(|slice| slice.iter().all(u8::is_ascii_digit))
    };
    if !(digits(0..4)
        && bytes[4] == b'-'
        && digits(5..7)
        && bytes[7] == b'-'
        && digits(8..10)
        && matches!(bytes[10], b'T' | b't')
        && digits(11..13)
        && bytes[13] == b':'
        && digits(14..16)
        && bytes[16] == b':'
        && digits(17..19))
    {
        return false;
    }
    let mut rest = &bytes[19..];
    if let Some(after_dot) = rest.strip_prefix(b".") {
        let frac_len = after_dot
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        if !(1..=9).contains(&frac_len) {
            return false;
        }
        rest = &after_dot[frac_len..];
    }
    matches!(rest, [b'Z' | b'z'])
        || (rest.len() == 6
            && matches!(rest[0], b'+' | b'-')
            && rest[1].is_ascii_digit()
            && rest[2].is_ascii_digit()
            && rest[3] == b':'
            && rest[4].is_ascii_digit()
            && rest[5].is_ascii_digit())
}

fn has_secret_prefix(lower: &str) -> bool {
    [
        "sk-",
        "sk_",
        "pk_",
        "hf_",
        "phc_",
        "phx_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "glpat-",
        "gsk_",
        "r8_",
        "xox",
        "aiza",
        "akia",
        "bearer",
        "sb_",
        "eyj",
    ]
    .iter()
    .any(|prefix| lower.starts_with(prefix))
}

fn is_safe_model_id(value: &str) -> bool {
    if value == "System Language Model" {
        return true;
    }
    let body = if let Some(alias) = value.strip_prefix('~') {
        let Some((provider, model)) = alias.split_once('/') else {
            return false;
        };
        if provider.is_empty() || model.is_empty() || model.contains('/') {
            return false;
        }
        alias
    } else {
        value
    };
    let lower = body.to_ascii_lowercase();
    !body.is_empty()
        && value.len() <= 96
        && body.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b':' | b'/')
        })
        && !body.starts_with('/')
        && !body.contains("..")
        && !body.contains(":/")
        && !is_valid_session_id(body)
        && !(body.len() >= 32 && body.bytes().all(|byte| byte.is_ascii_hexdigit()))
        && !has_secret_prefix(&lower)
        && body
            .split(['-', '_', '/', '.', ':'])
            .all(|segment| segment.len() <= 20)
}

fn is_safe_analytics_string(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 96
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(
                    byte,
                    b'_' | b'-' | b'.' | b':' | b'/' | b'{' | b'}' | b'<' | b'>'
                )
        })
        && !value.starts_with('/')
        && !value.contains("..")
        && !(value.len() >= 32
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')))
}

fn is_safe_event_name(value: &str) -> bool {
    let body = value.strip_prefix('$').unwrap_or(value);
    !body.is_empty()
        && value.len() <= 64
        && body.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'_' | b'-' | b'.' | b':')
        })
        && !body.contains("..")
        && !is_valid_session_id(body)
        && !(body.len() >= 32 && body.bytes().all(|byte| byte.is_ascii_hexdigit()))
        && !has_secret_prefix(body)
        && (body.len() < 32
            || (body.contains('_')
                && body.split('_').all(|segment| {
                    !segment.is_empty()
                        && segment.len() <= 16
                        && segment.bytes().all(|byte| byte.is_ascii_lowercase())
                })))
}

fn safe_event_name(value: &str) -> &str {
    if is_safe_event_name(value) {
        value
    } else {
        "analytics_event"
    }
}

#[derive(Clone)]
pub struct AuthenticatedUserId(pub String);

/// Sent by clients whose user turned usage data off; the server then captures no analytics for
/// the request.
pub const USAGE_DATA_HEADER: &str = "x-anarlog-usage-data";

/// Request extension set when [`USAGE_DATA_HEADER`] is `off`.
#[derive(Clone, Copy)]
pub struct AnalyticsOptOut;

struct PosthogState {
    client: posthog_rs::Client,
}

struct LazyPosthogClient {
    api_key: String,
    endpoint: Option<String>,
    state: tokio::sync::OnceCell<PosthogState>,
}

impl LazyPosthogClient {
    fn new(api_key: String, endpoint: Option<String>) -> Self {
        Self {
            api_key,
            endpoint,
            state: tokio::sync::OnceCell::new(),
        }
    }

    async fn get(&self) -> &PosthogState {
        self.state
            .get_or_init(|| {
                let key = self.api_key.clone();
                let endpoint = self.endpoint.clone();
                async move {
                    let client = match endpoint.as_deref() {
                        Some(endpoint) => posthog_rs::client((key.as_str(), endpoint)).await,
                        None => posthog_rs::client(ClientOptions::from(key.as_str())).await,
                    };
                    PosthogState { client }
                }
            })
            .await
    }
}

type Consent = Arc<dyn Fn() -> bool + Send + Sync>;

#[derive(Clone)]
pub struct AnalyticsClient {
    posthog: Option<Arc<LazyPosthogClient>>,
    event_properties: HashMap<String, serde_json::Value>,
    consent: Option<Consent>,
}

#[derive(Default)]
pub struct AnalyticsClientBuilder {
    posthog_key: Option<String>,
    posthog_endpoint: Option<String>,
    event_properties: HashMap<String, serde_json::Value>,
    consent: Option<Consent>,
}

impl AnalyticsClientBuilder {
    pub fn with_event_property(
        mut self,
        key: impl Into<String>,
        value: impl Into<serde_json::Value>,
    ) -> Self {
        self.event_properties.insert(key.into(), value.into());
        self
    }

    /// Checked before every request, so a call that sends several stops once consent is withdrawn.
    pub fn with_consent(mut self, consent: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.consent = Some(Arc::new(consent));
        self
    }

    pub fn with_posthog(mut self, key: impl Into<String>) -> Self {
        self.posthog_key = Some(key.into());
        self.posthog_endpoint = None;
        self
    }

    pub fn with_posthog_endpoint(
        mut self,
        key: impl Into<String>,
        endpoint: impl Into<String>,
    ) -> Self {
        self.posthog_key = Some(key.into());
        self.posthog_endpoint = Some(endpoint.into());
        self
    }

    pub fn build(self) -> AnalyticsClient {
        let endpoint = self.posthog_endpoint;
        let posthog = self
            .posthog_key
            .filter(|_| !anlg_http::is_device_only())
            .map(|key| Arc::new(LazyPosthogClient::new(key, endpoint)));
        AnalyticsClient {
            posthog,
            event_properties: sanitized_properties(&self.event_properties),
            consent: self.consent,
        }
    }
}

impl AnalyticsClient {
    async fn capture(&self, state: &PosthogState, mut event: Event) -> Result<(), Error> {
        if self.consent.as_ref().is_some_and(|consent| !consent()) {
            return Err(Error::NoConsent);
        }
        for (key, value) in &self.event_properties {
            let _ = event.insert_prop(key, value);
        }
        state.client.capture(event).await?;
        Ok(())
    }

    pub async fn event(
        &self,
        distinct_id: impl Into<String>,
        payload: AnalyticsPayload,
    ) -> Result<(), Error> {
        let distinct_id = distinct_id.into();

        if let Some(lazy) = &self.posthog {
            let state = lazy.get().await;
            let mut event = Event::new(safe_event_name(&payload.event), &distinct_id);
            for (key, value) in sanitized_properties(&payload.props) {
                let _ = event.insert_prop(key, value);
            }
            if let Some(session_id) = payload
                .props
                .get("$session_id")
                .and_then(|value| value.as_str())
                .filter(|value| is_valid_session_id(value))
            {
                let _ = event.insert_prop("$session_id", session_id);
            }
            if let Some(groups) = &payload.groups {
                for (group_type, group_key) in groups {
                    event.add_group(safe_event_name(group_type), group_key);
                }
            }
            self.capture(state, event).await?;
        } else {
            tracing::info!(
                event.name = safe_event_name(&payload.event),
                "analytics_backend_unavailable"
            );
        }

        Ok(())
    }

    pub async fn set_properties(
        &self,
        distinct_id: impl Into<String>,
        payload: PropertiesPayload,
    ) -> Result<(), Error> {
        let distinct_id = distinct_id.into();

        if let Some(lazy) = &self.posthog {
            let state = lazy.get().await;
            let mut event = Event::new("$set", &distinct_id);
            let set_props = sanitized_properties(&payload.set);
            if !set_props.is_empty() {
                let _ = event.insert_prop("$set", &set_props);
            }
            let set_once = sanitized_properties(&payload.set_once);
            if !set_once.is_empty() {
                let _ = event.insert_prop("$set_once", &set_once);
            }
            self.capture(state, event).await?;
        } else {
            tracing::info!("analytics_backend_unavailable");
        }

        Ok(())
    }

    /// Without `anon_distinct_id`, only sets the person's properties and links no other id.
    pub async fn identify(
        &self,
        user_id: impl Into<String>,
        anon_distinct_id: Option<String>,
        payload: PropertiesPayload,
    ) -> Result<(), Error> {
        let user_id = user_id.into();

        if let Some(lazy) = &self.posthog {
            let state = lazy.get().await;
            let mut event = Event::new("$identify", &user_id);
            if let Some(anon_distinct_id) = &anon_distinct_id {
                let _ = event.insert_prop("$anon_distinct_id", anon_distinct_id);
            }
            if let Some(group) = &payload.group {
                event.add_group(safe_event_name(&group.r#type), &group.key);
            }

            let set_props = sanitized_properties(&payload.set);
            if !set_props.is_empty() {
                let _ = event.insert_prop("$set", &set_props);
            }
            let set_once = sanitized_properties(&payload.set_once);
            if !set_once.is_empty() {
                let _ = event.insert_prop("$set_once", &set_once);
            }
            self.capture(state, event).await?;

            if let Some(group) = payload.group {
                let group_type = safe_event_name(&group.r#type);
                let mut event = Event::new("$groupidentify", &user_id);
                let _ = event.insert_prop("$group_type", group_type);
                let _ = event.insert_prop("$group_key", &group.key);
                let group_properties = sanitized_properties(&group.properties);
                let _ = event.insert_prop("$group_set", &group_properties);
                self.capture(state, event).await?;
            }
        } else {
            tracing::info!("analytics_backend_unavailable");
        }

        Ok(())
    }

    /// Merges the person behind `other_distinct_id` into the person behind `distinct_id`,
    /// even when both are already identified. Only for ids known to belong to the same device.
    pub async fn merge_distinct_ids(
        &self,
        distinct_id: impl Into<String>,
        other_distinct_id: impl Into<String>,
    ) -> Result<(), Error> {
        let distinct_id = distinct_id.into();
        let other_distinct_id = other_distinct_id.into();

        if let Some(lazy) = &self.posthog {
            let state = lazy.get().await;
            let mut event = Event::new("$merge_dangerously", &distinct_id);
            let _ = event.insert_prop("alias", &other_distinct_id);
            self.capture(state, event).await?;
        } else {
            tracing::info!("analytics_backend_unavailable");
        }

        Ok(())
    }
}

pub trait ToAnalyticsPayload {
    fn to_analytics_payload(&self) -> AnalyticsPayload;

    fn to_analytics_properties(&self) -> Option<PropertiesPayload> {
        None
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct AnalyticsPayload {
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<HashMap<String, String>>,
    #[serde(flatten)]
    pub props: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct AnalyticsGroup {
    pub r#type: String,
    pub key: String,
    #[serde(default)]
    pub properties: HashMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, specta::Type)]
pub struct PropertiesPayload {
    #[serde(default)]
    pub set: HashMap<String, serde_json::Value>,
    #[serde(default)]
    pub set_once: HashMap<String, serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<AnalyticsGroup>,
}

#[derive(Default)]
pub struct PropertiesPayloadBuilder {
    set: HashMap<String, serde_json::Value>,
    set_once: HashMap<String, serde_json::Value>,
}

impl PropertiesPayload {
    pub fn builder() -> PropertiesPayloadBuilder {
        PropertiesPayloadBuilder::default()
    }
}

impl PropertiesPayloadBuilder {
    pub fn set(mut self, key: impl Into<String>, value: impl Into<serde_json::Value>) -> Self {
        self.set.insert(key.into(), value.into());
        self
    }

    pub fn set_once(mut self, key: impl Into<String>, value: impl Into<serde_json::Value>) -> Self {
        self.set_once.insert(key.into(), value.into());
        self
    }

    pub fn build(self) -> PropertiesPayload {
        PropertiesPayload {
            set: self.set,
            set_once: self.set_once,
            email: None,
            user_id: None,
            group: None,
        }
    }
}

#[derive(Clone)]
pub struct AnalyticsPayloadBuilder {
    event: Option<String>,
    groups: HashMap<String, String>,
    props: HashMap<String, serde_json::Value>,
}

impl AnalyticsPayload {
    pub fn builder(event: impl Into<String>) -> AnalyticsPayloadBuilder {
        AnalyticsPayloadBuilder {
            event: Some(event.into()),
            groups: HashMap::new(),
            props: HashMap::new(),
        }
    }
}

impl AnalyticsPayloadBuilder {
    pub fn group(mut self, group_type: impl Into<String>, group_key: impl Into<String>) -> Self {
        self.groups.insert(group_type.into(), group_key.into());
        self
    }

    pub fn with(mut self, key: impl Into<String>, value: impl Into<serde_json::Value>) -> Self {
        self.props.insert(key.into(), value.into());
        self
    }

    pub fn build(self) -> AnalyticsPayload {
        if self.event.is_none() {
            panic!("'Event' is not specified");
        }

        AnalyticsPayload {
            event: self.event.unwrap(),
            groups: (!self.groups.is_empty()).then_some(self.groups),
            props: self.props,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn emitted_events_keep_runtime_attribution_without_private_or_person_properties() {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let revision = "2a8459e98f5d91537adc10550449c3e4454008e6";
        let mut client = AnalyticsClientBuilder::default()
            .with_event_property("serving_revision", revision)
            .with_event_property("app_version", "0.0.100")
            .with_event_property("service", "ai")
            .with_event_property("email", "person@example.com")
            .build();
        let lazy = LazyPosthogClient::new("test-key".into(), None);
        lazy.state
            .get_or_init(|| async {
                PosthogState {
                    client: posthog_rs::client(("test-key", server.uri().as_str())).await,
                }
            })
            .await;
        client.posthog = Some(Arc::new(lazy));

        client
            .event(
                "test-user",
                AnalyticsPayload::builder("$ai_generation")
                    .with("serving_revision", "untrusted")
                    .with("service", "untrusted")
                    .with("$ai_model", "openai/gpt-6.1-sol")
                    .with("$session_id", "0194b8c7-6f21-7abc-8def-0123456789ab")
                    .with("prompt", "private-note")
                    .build(),
            )
            .await
            .unwrap();
        let mut properties = PropertiesPayload::builder()
            .set("platform", "desktop")
            .set("email", "person@example.com")
            .set("$session_id", "0194b8c7-6f21-7abc-8def-0123456789ab")
            .set_once("channel", "stable")
            .build();
        client
            .set_properties("test-user", properties.clone())
            .await
            .unwrap();
        properties.group = Some(AnalyticsGroup {
            r#type: "workspace".into(),
            key: "test-group".into(),
            properties: HashMap::from([
                ("plan".into(), serde_json::json!("pro")),
                ("name".into(), serde_json::json!("Private workspace")),
            ]),
        });
        client
            .identify("test-user", Some("test-anon".into()), properties)
            .await
            .unwrap();
        client
            .merge_distinct_ids("test-user", "test-other")
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        let events: Vec<serde_json::Value> = requests
            .iter()
            .map(|request| serde_json::from_slice(&request.body).unwrap())
            .collect();
        assert_eq!(
            events
                .iter()
                .map(|event| event["event"].as_str().unwrap())
                .collect::<Vec<_>>(),
            [
                "$ai_generation",
                "$set",
                "$identify",
                "$groupidentify",
                "$merge_dangerously"
            ]
        );
        for event in &events {
            let properties = &event["properties"];
            assert_eq!(properties["serving_revision"], revision);
            assert_eq!(properties["app_version"], "0.0.100");
            assert_eq!(properties["service"], "ai");
            assert!(properties.get("email").is_none());
            assert!(properties.get("prompt").is_none());
            for key in ["$set", "$set_once", "$group_set"] {
                if let Some(person) = properties.get(key) {
                    assert!(person.get("serving_revision").is_none());
                    assert!(person.get("app_version").is_none());
                    assert!(person.get("service").is_none());
                    assert!(person.get("email").is_none());
                    assert!(person.get("name").is_none());
                }
            }
        }
        assert_eq!(events[0]["properties"]["$ai_model"], "openai/gpt-6.1-sol");
        assert_eq!(
            events[0]["properties"]["$session_id"],
            "0194b8c7-6f21-7abc-8def-0123456789ab"
        );
        assert_eq!(
            events[1]["properties"]["$set"],
            serde_json::json!({"platform": "desktop"})
        );
        assert_eq!(
            events[2]["properties"]["$set_once"],
            serde_json::json!({"channel": "stable"})
        );
        assert_eq!(
            events[3]["properties"]["$group_set"],
            serde_json::json!({"plan": "pro"})
        );
        assert_eq!(events[4]["properties"]["alias"], "test-other");
    }

    #[test]
    fn sensitive_properties_are_removed_at_the_sink() {
        let properties = HashMap::from([
            ("email".to_string(), serde_json::json!("person@example.com")),
            ("recording_id".to_string(), serde_json::json!("recording-1")),
            (
                "request_url".to_string(),
                serde_json::json!("https://example.com/private"),
            ),
            (
                "arbitrary_copy".to_string(),
                serde_json::json!("Jane Doe has diabetes"),
            ),
            (
                "$set".to_string(),
                serde_json::json!({
                    "email": "person@example.com",
                    "platform": "desktop"
                }),
            ),
        ]);

        assert_eq!(
            sanitized_properties(&properties),
            HashMap::from([(
                "$set".to_string(),
                serde_json::json!({ "platform": "desktop" })
            )])
        );
    }

    #[test]
    fn sentry_event_id_is_kept_only_as_a_top_level_sentry_event_id() {
        let event_id = "9f1c2b3a4d5e46f78a9b0c1d2e3f4a5b";
        let sanitize = |value: &str| {
            sanitized_properties(&HashMap::from([
                ("sentry_event_id".to_string(), serde_json::json!(value)),
                (
                    "$set".to_string(),
                    serde_json::json!({ "sentry_event_id": event_id }),
                ),
            ]))
        };

        assert_eq!(
            sanitize(event_id),
            HashMap::from([
                ("sentry_event_id".to_string(), serde_json::json!(event_id)),
                ("$set".to_string(), serde_json::json!({})),
            ])
        );
        for rejected in [
            "9f1c2b3a-4d5e-46f7-8a9b-0c1d2e3f4a5b",
            "9F1C2B3A4D5E46F78A9B0C1D2E3F4A5B",
            "person@example.com",
        ] {
            assert!(!sanitize(rejected).contains_key("sentry_event_id"));
        }
    }

    #[tokio::test]
    async fn client_preserves_boolean_flags_models_timestamps_and_long_event_names_without_tokens()
    {
        use wiremock::{Mock, MockServer, ResponseTemplate, matchers::method};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;

        let full_sha = "7579c53809295074f346dd7c9669666435a84e65";
        let client = AnalyticsClientBuilder::default()
            .with_posthog_endpoint("test-key", server.uri())
            .build();

        client
            .event(
                "test-user",
                AnalyticsPayload::builder("trial_offer_switch_to_work_email")
                    .with("git_hash", full_sha)
                    .with("has_email", true)
                    .with("has_event_id", false)
                    .with("llm_model", "claude-sonnet-4-5-20250929-thinking")
                    .with("stt_model", "/Users/alice/private.gguf")
                    .with("current_llm_model", "aB3dE6gH9jK2mN5pQ8rS1tU4vW7xY0zA")
                    .build(),
            )
            .await
            .unwrap();
        client
            .event(
                "test-user",
                AnalyticsPayload::builder("ghp_token")
                    .with("has_email", "alice@example.com")
                    .with("email", true)
                    .with("llm_model", "hf_token_example")
                    .with("stt_model", "~alice/.ssh/id_rsa")
                    .build(),
            )
            .await
            .unwrap();
        client
            .set_properties(
                "test-user",
                PropertiesPayload::builder()
                    .set("account_created_date", "2026-01-01T00:00:00.123456+00:00")
                    .set("current_llm_model", "System Language Model")
                    .set("current_stt_model", serde_json::Value::Null)
                    .build(),
            )
            .await
            .unwrap();

        let requests = server.received_requests().await.unwrap();
        let events: Vec<serde_json::Value> = requests
            .iter()
            .map(|request| serde_json::from_slice(&request.body).unwrap())
            .collect();

        assert_eq!(events[0]["event"], "trial_offer_switch_to_work_email");
        assert_eq!(events[0]["properties"]["git_hash"], full_sha);
        assert_eq!(events[0]["properties"]["has_email"], true);
        assert_eq!(events[0]["properties"]["has_event_id"], false);
        assert_eq!(
            events[0]["properties"]["llm_model"],
            "claude-sonnet-4-5-20250929-thinking"
        );
        assert!(events[0]["properties"].get("stt_model").is_none());
        assert!(events[0]["properties"].get("current_llm_model").is_none());

        assert_eq!(events[1]["event"], "analytics_event");
        assert!(events[1]["properties"].get("has_email").is_none());
        assert!(events[1]["properties"].get("email").is_none());
        assert!(events[1]["properties"].get("llm_model").is_none());
        assert!(events[1]["properties"].get("stt_model").is_none());

        assert_eq!(
            events[2]["properties"]["$set"],
            serde_json::json!({
                "account_created_date": "2026-01-01T00:00:00.123456+00:00",
                "current_llm_model": "System Language Model",
                "current_stt_model": null
            })
        );
    }
}
