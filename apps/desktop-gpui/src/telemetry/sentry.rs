use std::io::{self, Write};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, RwLock};
use std::time::Duration;

use anlg_desktop_identity::Channel;
use regex::Regex;
use sentry::integrations::tracing::EventFilter;
use sentry::protocol::{Context, EnvelopeItem, Event, Stacktrace, User, Value};
use sentry::transports::DefaultTransportFactory;
use sentry::{ClientOptions, Envelope, Hub, SessionMode, Transport, TransportFactory};
use tracing_subscriber::fmt::MakeWriter;

static EMAIL_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}").expect("valid regex")
});
static IP_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b(?:\d{1,3}\.){3}\d{1,3}\b").expect("valid regex"));
static IPV6_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\b(?:[0-9a-fA-F]{1,4}:){2,7}[0-9a-fA-F]{1,4}\b").expect("valid regex")
});
static UUID_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b")
        .expect("valid regex")
});
static SECRET_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(bearer\s+|api[_ -]?key[=:]\s*|token[=:]\s*)[a-z0-9._~+/=-]{8,}")
        .expect("valid regex")
});

const SAFE_TAGS: &[&str] = &[
    "anarlog.error.stage",
    "anarlog.operation",
    "anarlog.session.type",
    "anarlog.stt.provider.name",
    "anarlog.surface",
    "error.code",
    "error.type",
    "http.response.status_code",
    "release_channel",
    "service.name",
    "service.namespace",
];

/// Tracing fields an error event may keep: counts only, never text.
const SAFE_COUNT_FIELDS: &[&str] = &[
    "transcript.empty_on_speech_window_count",
    "transcript.failed_window_count",
    "transcript.truncated_window_count",
    "transcript.window_count",
];

/// The distinct id analytics sends as, as analytics last reported it.
static DISTINCT_ID: RwLock<Option<String>> = RwLock::new(None);
static RELEASE_HEALTH: Mutex<Option<ReleaseHealth>> = Mutex::new(None);

/// The hub `start` bound the client to, which holds the release-health session, and the `did`
/// of the session running there, if one is.
struct ReleaseHealth {
    hub: Arc<Hub>,
    running: Option<Option<String>>,
}

fn parse_dsn(raw: Option<&str>) -> Option<::sentry::types::Dsn> {
    raw.map(str::trim)
        .filter(|dsn| !dsn.is_empty())
        .and_then(|dsn| dsn.parse::<::sentry::types::Dsn>().ok())
}

pub(super) fn init(channel: Option<Channel>) -> Option<::sentry::ClientInitGuard> {
    let channel = channel?;
    if std::env::var_os("ANARLOG_DISABLE_SENTRY").is_some() {
        return None;
    }
    let dsn = parse_dsn(option_env!("SENTRY_DSN"))?;
    Some(start(dsn, channel, Arc::new(DefaultTransportFactory)))
}

fn start(
    dsn: ::sentry::types::Dsn,
    channel: Channel,
    transport: Arc<dyn TransportFactory>,
) -> ::sentry::ClientInitGuard {
    ::sentry::configure_scope(|scope| {
        scope.set_tag("service.namespace", "anarlog");
        scope.set_tag("service.name", "desktop");
        scope.set_tag("anarlog.surface", "desktop-gpui");
        scope.set_tag("release_channel", channel.name());
    });
    let guard = ::sentry::init((
        dsn,
        ClientOptions {
            release: Some(format!("anarlog-desktop@{}", crate::platform::package::VERSION).into()),
            environment: Some(channel.name().into()),
            traces_sample_rate: 0.0,
            auto_session_tracking: false,
            session_mode: SessionMode::Application,
            transport: Some(Arc::new(
                move |options: &ClientOptions| -> Arc<dyn Transport> {
                    Arc::new(ConsentGate(transport.create_transport(options)))
                },
            )),
            before_send: Some(Arc::new(|event| {
                super::crash_reporting_enabled()
                    .then(|| sanitize_sentry_event(event))
                    .flatten()
                    .map(|mut event| {
                        event.user = reported_distinct_id().map(posthog_user);
                        event
                    })
            })),
            before_breadcrumb: Some(Arc::new(|breadcrumb| {
                super::crash_reporting_enabled().then_some(breadcrumb)
            })),
            ..Default::default()
        },
    ));
    *RELEASE_HEALTH
        .lock()
        .unwrap_or_else(PoisonError::into_inner) = Some(ReleaseHealth {
        hub: Hub::current(),
        running: None,
    });
    refresh_session();
    guard
}

/// Holds back everything Sentry sends while crash reporting is off, release-health sessions
/// included, which `before_send` never sees. Sentry sends an ended session's last update later,
/// from its flusher, so an update whose `did` is no longer the reported id is dropped then.
struct ConsentGate(Arc<dyn Transport>);

impl Transport for ConsentGate {
    fn send_envelope(&self, envelope: Envelope) {
        if !super::crash_reporting_enabled() {
            return;
        }
        let did = reported_distinct_id();
        let stale = |item: &EnvelopeItem| {
            matches!(item, EnvelopeItem::SessionUpdate(session)
                if session.distinct_id.is_some() && session.distinct_id != did)
        };
        let envelope = if envelope.items().any(stale) {
            envelope.filter(|item| !stale(item))
        } else {
            Some(envelope)
        };
        if let Some(envelope) = envelope {
            self.0.send_envelope(envelope);
        }
    }

    fn flush(&self, timeout: Duration) -> bool {
        self.0.flush(timeout)
    }

    fn shutdown(&self, timeout: Duration) -> bool {
        self.0.shutdown(timeout)
    }
}

/// The distinct id a report made now carries: the one analytics sends as, only while crash
/// reporting and usage data are both on.
fn reported_distinct_id() -> Option<String> {
    let id = DISTINCT_ID
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()?;
    (super::crash_reporting_enabled() && super::telemetry_enabled()).then_some(id)
}

/// The PostHog distinct id is the only user field a report carries.
fn posthog_user(distinct_id: String) -> User {
    User {
        id: Some(distinct_id),
        ..Default::default()
    }
}

/// Follows a sign-in, sign-out or account switch, so reports and sessions use the new id from now.
pub(super) fn set_distinct_id(id: Option<String>) {
    *DISTINCT_ID.write().unwrap_or_else(PoisonError::into_inner) = id;
    refresh_session();
}

/// Keeps a release-health session running while crash reporting is on, whose `did` is the
/// reported distinct id or unset. A session's `did` can't change, so a new id or consent ends it
/// and starts another. Sentry starts it on the hub `start` used only: threads whose hub copied
/// the scope earlier keep the ended session, so their errors stop counting toward release health.
pub(super) fn refresh_session() {
    let mut release_health = RELEASE_HEALTH
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let Some(ReleaseHealth { hub, running }) = release_health.as_mut() else {
        return;
    };
    let wanted = super::crash_reporting_enabled().then(reported_distinct_id);
    if *running == wanted {
        return;
    }
    if running.is_some() {
        hub.end_session();
    }
    if let Some(did) = &wanted {
        hub.configure_scope(|scope| scope.set_user(did.clone().map(posthog_user)));
        hub.start_session();
    }
    *running = wanted;
}

/// Ends the session and sends what is queued, for quits that exit before `main` drops the guard.
/// Returns within `timeout`: a stalled transport can block Sentry's flush for longer, so that runs
/// on its own thread.
pub(super) fn close(timeout: Duration) {
    let release_health = RELEASE_HEALTH
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take();
    let Some(ReleaseHealth { hub, running }) = release_health else {
        return;
    };
    let (closed, done) = std::sync::mpsc::channel();
    let closing = std::thread::Builder::new()
        .name("sentry-close".into())
        .spawn(move || {
            if running.is_some() {
                hub.end_session();
            }
            if let Some(client) = hub.client() {
                client.flush(Some(timeout));
            }
            let _ = closed.send(());
        });
    if closing.is_ok() {
        let _ = done.recv_timeout(timeout);
    }
}

pub(super) fn tracing_layer<S>() -> impl tracing_subscriber::Layer<S>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
{
    ::sentry::integrations::tracing::layer().event_filter(|metadata| {
        if metadata.target().starts_with("desktop_gpui::telemetry") {
            return EventFilter::Ignore;
        }
        match *metadata.level() {
            // sqlx logs every retry of a failed `after_connect` at ERROR; the CloudSync
            // initializer reports its own failure once.
            tracing::Level::ERROR if !metadata.target().starts_with("sqlx_core::pool") => {
                EventFilter::Event
            }
            tracing::Level::ERROR | tracing::Level::WARN | tracing::Level::INFO => {
                EventFilter::Breadcrumb
            }
            _ => EventFilter::Ignore,
        }
    })
}

fn looks_like_absolute_path(value: &str) -> bool {
    value.starts_with('/')
        || value.starts_with('\\')
        || matches!(value.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
}

fn safe_identifier(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()
        && value.len() <= 128
        && !looks_like_absolute_path(value)
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_.:/-".contains(character)))
    .then_some(value)
}

/// Keeps demangled Rust names such as `<T as Trait>::poll` and `run::{{closure}}`, which carry no
/// runtime data, but nothing that could hold a path.
fn safe_frame_symbol(value: String) -> Option<String> {
    (!value.is_empty()
        && value.len() <= 512
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_:.$<>-[]{}(),&*'#! ".contains(&byte)))
    .then_some(value)
}

/// The SDK names other exceptions after the first word of the error's `Debug` output, which can be
/// its message, so only the names the SDK assigns itself are kept.
const SDK_EXCEPTION_TYPES: &[&str] = &["panic", "tracing::error!"];

/// The cause of a `tracing` error whose `error` field holds the error's text.
fn tracing_error_code(event: &Event<'_>) -> Option<&'static str> {
    let Context::Other(fields) = event.contexts.get("Rust Tracing Fields")? else {
        return None;
    };
    fields
        .get("error")?
        .as_str()
        .map(super::reason::error_code_text)
}

fn safe_tag_value(value: &Value) -> Option<String> {
    match value {
        Value::String(value) => safe_identifier(value).map(str::to_owned),
        Value::Number(value) => Some(value.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        _ => None,
    }
}

fn tracing_location_key(event: &Event<'_>) -> Option<String> {
    let Context::Other(location) = event.contexts.get("Rust Tracing Location")? else {
        return None;
    };
    let module_path = location
        .get("module_path")?
        .as_str()
        .and_then(safe_identifier)?;
    let line = location.get("line")?.as_u64()?;
    Some(format!("{module_path}:{line}"))
}

fn redact_sensitive_text(value: &str, home_dir: Option<&str>) -> String {
    let mut redacted = value.to_string();
    if let Some(home) = home_dir {
        redacted = redacted.replace(home, "[HOME]");
    }
    redacted = EMAIL_REGEX
        .replace_all(&redacted, "[EMAIL_REDACTED]")
        .into_owned();
    redacted = IP_REGEX
        .replace_all(&redacted, "[IP_REDACTED]")
        .into_owned();
    redacted = IPV6_REGEX
        .replace_all(&redacted, "[IP_REDACTED]")
        .into_owned();
    redacted = UUID_REGEX
        .replace_all(&redacted, "[ID_REDACTED]")
        .into_owned();
    SECRET_REGEX
        .replace_all(&redacted, "$1[SECRET_REDACTED]")
        .into_owned()
}

fn sanitize_stacktrace(stacktrace: &mut Stacktrace) {
    for frame in &mut stacktrace.frames {
        frame.function = frame.function.take().and_then(safe_frame_symbol);
        frame.filename = frame
            .abs_path
            .take()
            .or(frame.filename.take())
            .and_then(|path| anlg_user_error::build_source_file(&path))
            .or_else(|| Some("source".to_string()));
        frame.module = None;
        frame.package = None;
        frame.symbol = None;
        frame.pre_context.clear();
        frame.context_line = None;
        frame.post_context.clear();
        frame.vars.clear();
        frame.addr_mode = None;
    }
}

fn sanitize_context(key: &str, context: &mut Context, home_dir: Option<&str>) -> bool {
    match context {
        Context::Device(device) => {
            device.name = None;
            device.other.clear();
        }
        Context::Os(os) => os.other.clear(),
        Context::Runtime(runtime) => runtime.other.clear(),
        Context::App(app) => {
            app.device_app_hash = None;
            app.other.clear();
        }
        Context::Browser(browser) => browser.other.clear(),
        Context::Trace(trace) => {
            trace.description = None;
            trace.data.clear();
        }
        Context::Gpu(gpu) => gpu.other.clear(),
        Context::Other(values) if key == "Rust Tracing Location" => {
            values.retain(|field, value| match field.as_str() {
                "module_path" => {
                    let Value::String(text) = value else {
                        return false;
                    };
                    *text = redact_sensitive_text(text, home_dir);
                    true
                }
                "line" => matches!(value, Value::Number(_)),
                _ => false,
            });
            return !values.is_empty();
        }
        Context::Other(values) if key == "Rust Tracing Fields" => {
            values.retain(|field, value| {
                SAFE_COUNT_FIELDS.contains(&field.as_str()) && matches!(value, Value::Number(_))
            });
            return !values.is_empty();
        }
        Context::Other(values) if key == "anarlog.session" => {
            values.retain(|field, value| match field.as_str() {
                "anarlog.session.onboarding" => matches!(value, Value::Bool(_)),
                "anarlog.session.transcription_mode" => {
                    value.as_str().and_then(safe_identifier).is_some()
                }
                _ => false,
            });
            return !values.is_empty();
        }
        _ => return false,
    }
    true
}

fn sanitize_sentry_event_with_home(
    mut event: Event<'static>,
    home_dir: Option<&str>,
) -> Event<'static> {
    let default_fingerprint = Event::default().fingerprint;
    let location = tracing_location_key(&event);
    // Only `capture_operational_error` and `report_failure` name an operation; a tracing event
    // is keyed by where it was emitted, never by its text.
    let operation = location
        .is_none()
        .then(|| event.tags.get("anarlog.operation"))
        .flatten()
        .and_then(|operation| safe_identifier(operation))
        .map(str::to_owned);
    // A tracing event without a message gets its `error` field as the message instead.
    let field_code = tracing_error_code(&event)
        .or_else(|| {
            location
                .as_ref()
                .filter(|_| event.exception.is_empty())
                .and(event.message.as_deref())
                .map(super::reason::error_code_text)
        })
        .or_else(|| {
            // The outermost error is last; a generic wrapper takes its source's cause.
            event
                .exception
                .iter()
                .rev()
                .filter_map(|exception| exception.value.as_deref())
                .map(super::reason::error_code_text)
                .reduce(|outer, source| if outer == "other" { source } else { outer })
        });
    if event.fingerprint != default_fingerprint
        && !event
            .fingerprint
            .iter()
            .all(|part| safe_identifier(part).is_some())
    {
        event.fingerprint = default_fingerprint.clone();
    }
    event.culprit = None;
    event.transaction = None;
    event.message = None;
    event.logentry = None;
    event.server_name = None;
    event.request = None;
    let safe_extra_tags = event
        .extra
        .iter()
        .filter_map(|(key, value)| {
            if !SAFE_TAGS.contains(&key.as_str()) {
                return None;
            }
            safe_tag_value(value).map(|value| (key.clone(), value))
        })
        .collect::<Vec<_>>();
    event.extra.clear();
    event.tags.extend(safe_extra_tags);
    event.user = None;

    for breadcrumb in &mut event.breadcrumbs {
        breadcrumb.message = None;
        breadcrumb.data.retain(|key, value| {
            SAFE_TAGS.contains(&key.as_str()) && safe_tag_value(value).is_some()
        });
    }
    for exception in &mut event.exception {
        if !SDK_EXCEPTION_TYPES.contains(&exception.ty.as_str()) {
            exception.ty = "Error".to_owned();
        }
        exception.value = Some(format!("{} captured", exception.ty));
        if let Some(mechanism) = &mut exception.mechanism {
            mechanism.description = None;
            mechanism.help_link = None;
            mechanism.data.clear();
        }
        if let Some(stacktrace) = &mut exception.stacktrace {
            sanitize_stacktrace(stacktrace);
        }
        if let Some(stacktrace) = &mut exception.raw_stacktrace {
            sanitize_stacktrace(stacktrace);
        }
    }
    if let Some(stacktrace) = &mut event.stacktrace {
        sanitize_stacktrace(stacktrace);
    }
    for thread in &mut event.threads {
        if let Some(stacktrace) = &mut thread.stacktrace {
            sanitize_stacktrace(stacktrace);
        }
        if let Some(stacktrace) = &mut thread.raw_stacktrace {
            sanitize_stacktrace(stacktrace);
        }
    }
    if let Some(template) = &mut event.template {
        template.filename = Some("source".to_string());
        template.abs_path = None;
        template.pre_context.clear();
        template.context_line = None;
        template.post_context.clear();
    }
    event
        .contexts
        .retain(|key, context| sanitize_context(key, context, home_dir));
    event
        .tags
        .retain(|key, _| SAFE_TAGS.contains(&key.as_str()));
    if !event.debug_meta.images.is_empty() {
        for image in &mut event.debug_meta.to_mut().images {
            match image {
                ::sentry::protocol::DebugImage::Apple(apple) => {
                    apple.name = basename_only(&apple.name);
                }
                ::sentry::protocol::DebugImage::Symbolic(symbolic) => {
                    symbolic.name = basename_only(&symbolic.name);
                    if let Some(debug_file) = symbolic.debug_file.as_mut() {
                        *debug_file = basename_only(debug_file);
                    }
                }
                ::sentry::protocol::DebugImage::Wasm(wasm) => {
                    wasm.name = basename_only(&wasm.name);
                    wasm.code_file = basename_only(&wasm.code_file);
                    if let Some(debug_file) = wasm.debug_file.as_mut() {
                        *debug_file = basename_only(debug_file);
                    }
                }
                ::sentry::protocol::DebugImage::Proguard(_) => {}
            }
        }
    }

    let has_stacktrace = event.stacktrace.is_some()
        || event
            .exception
            .iter()
            .any(|exception| exception.stacktrace.is_some() || exception.raw_stacktrace.is_some())
        || event
            .threads
            .iter()
            .any(|thread| thread.stacktrace.is_some() || thread.raw_stacktrace.is_some());
    if !has_stacktrace {
        let logger = event
            .logger
            .as_deref()
            .and_then(safe_identifier)
            .map(str::to_owned);
        let grouping_key = operation
            .clone()
            .or(location)
            .or(logger)
            .unwrap_or_else(|| "native_error".to_string());
        if event.exception.is_empty() {
            event.message =
                Some(operation.unwrap_or_else(|| format!("native_error:{grouping_key}")));
        }
        event
            .tags
            .insert("anarlog.operation".to_string(), grouping_key.clone());
        if let Some(code) = field_code {
            event
                .tags
                .entry("error.code".to_string())
                .or_insert_with(|| code.to_string());
        }
        let stage = event
            .tags
            .get("anarlog.error.stage")
            .cloned()
            .unwrap_or_else(|| "none".to_string());
        let cause = event
            .tags
            .get("error.code")
            .cloned()
            .unwrap_or_else(|| "other".to_string());
        if event.fingerprint == default_fingerprint {
            event.fingerprint = vec![grouping_key.into(), stage.into(), cause.into()].into();
        }
    }

    event
}

fn basename_only(path: &str) -> String {
    path.rsplit(['/', '\\'])
        .find(|segment| !segment.is_empty())
        .unwrap_or(path)
        .to_string()
}

pub(super) fn sanitize_sentry_event(event: Event<'static>) -> Option<Event<'static>> {
    if anlg_user_error::should_drop_sentry_event(&event) {
        return None;
    }
    let home_dir = dirs::home_dir().map(|path| path.to_string_lossy().into_owned());
    Some(sanitize_sentry_event_with_home(event, home_dir.as_deref()))
}

pub(super) fn capture_operational_error(
    operation: &'static str,
    stage: Option<&'static str>,
    error: &str,
    provider: Option<&str>,
    status_code: Option<u16>,
    error_code: Option<&'static str>,
) {
    if !super::crash_reporting_enabled() {
        return;
    }
    if anlg_user_error::is_user_error_text(error) || anlg_user_error::is_ignored_error_text(error) {
        return;
    }
    ::sentry::with_scope(
        |scope| {
            scope.set_tag("anarlog.operation", operation);
            if let Some(stage) = stage.and_then(safe_identifier) {
                scope.set_tag("anarlog.error.stage", stage);
            }
            if let Some(provider) = provider.and_then(safe_identifier) {
                scope.set_tag("anarlog.stt.provider.name", provider);
            }
            if let Some(code) = status_code {
                scope.set_tag("http.response.status_code", code.to_string());
            }
            scope.set_tag(
                "error.code",
                error_code.unwrap_or_else(|| super::reason::error_code_text(error)),
            );
        },
        || {
            ::sentry::capture_message(operation, ::sentry::Level::Error);
        },
    );
}

/// Captures a Sentry event for a failure that is also reported to PostHog and returns its id in
/// Sentry's 32-hex form. Only identifier-like codes are sent, never error text.
pub(super) fn report_failure(event: &str, failure_stage: &str, error_code: &str) -> Option<String> {
    if !super::crash_reporting_enabled() {
        return None;
    }
    let event = safe_identifier(event)?;
    let id = ::sentry::with_scope(
        |scope| {
            scope.set_tag("anarlog.operation", event);
            if let Some(stage) = safe_identifier(failure_stage) {
                scope.set_tag("anarlog.error.stage", stage);
            }
            if let Some(code) = safe_identifier(error_code) {
                scope.set_tag("error.code", code);
            }
        },
        || ::sentry::capture_message(event, ::sentry::Level::Error),
    );
    (!id.is_nil()).then(|| id.simple().to_string())
}

pub struct RedactingWriter<W: Write> {
    inner: W,
    buffer: Vec<u8>,
    home_dir: Option<String>,
}

impl<W: Write> RedactingWriter<W> {
    pub fn new(inner: W) -> Self {
        Self::with_home_dir(
            inner,
            dirs::home_dir().map(|path| path.to_string_lossy().into_owned()),
        )
    }

    fn with_home_dir(inner: W, home_dir: Option<String>) -> Self {
        Self {
            inner,
            buffer: Vec::with_capacity(1024),
            home_dir,
        }
    }

    fn flush_buffer(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let line = String::from_utf8_lossy(&self.buffer);
        if !anlg_user_error::is_user_error_text(&line) {
            let redacted = redact_sensitive_text(&line, self.home_dir.as_deref());
            self.inner.write_all(redacted.as_bytes())?;
        }
        self.buffer.clear();
        Ok(())
    }
}

impl<W: Write> Write for RedactingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        for &byte in buf {
            self.buffer.push(byte);
            if byte == b'\n' {
                self.flush_buffer()?;
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_buffer()?;
        self.inner.flush()
    }
}

impl<W: Write> Drop for RedactingWriter<W> {
    fn drop(&mut self) {
        let _ = self.flush_buffer();
    }
}

pub struct RedactingStderr;

impl<'a> MakeWriter<'a> for RedactingStderr {
    type Writer = RedactingWriter<io::StderrLock<'a>>;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter::new(io::stderr().lock())
    }
}

pub(super) fn redacting_stderr() -> RedactingStderr {
    RedactingStderr
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use ::sentry::protocol::{
        Breadcrumb, Exception, Frame, LogEntry, OsContext, Request, SessionStatus, SessionUpdate,
    };
    use serde_json::json;

    #[test]
    fn sanitize_strips_pii_and_keeps_safe_gpui_tags() {
        let mut event = Event {
            message: Some("failed at /Users/alice/private.wav for alice@example.com".into()),
            logentry: Some(LogEntry {
                message: "private".into(),
                params: vec![json!("secret")],
            }),
            request: Some(Request {
                data: Some("body".into()),
                ..Default::default()
            }),
            user: Some(User {
                id: Some("u".into()),
                email: Some("alice@example.com".into()),
                ..Default::default()
            }),
            breadcrumbs: vec![Breadcrumb {
                message: Some("note".into()),
                data: [("body".into(), json!("secret"))].into_iter().collect(),
                ..Default::default()
            }]
            .into(),
            exception: vec![Exception {
                ty: "IoError".into(),
                value: Some("/Users/alice/file".into()),
                stacktrace: Some(Stacktrace {
                    frames: vec![Frame {
                        abs_path: Some("/Users/alice/file.rs".into()),
                        vars: [("note".into(), json!("secret"))].into_iter().collect(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            }]
            .into(),
            tags: [
                ("service.name".into(), "desktop".into()),
                ("anarlog.surface".into(), "desktop-gpui".into()),
                ("release_channel".into(), "stable".into()),
                ("private-tag".into(), "secret".into()),
            ]
            .into_iter()
            .collect(),
            contexts: [(
                "os".into(),
                OsContext {
                    name: Some("macOS".into()),
                    other: [("note".into(), json!("secret"))].into_iter().collect(),
                    ..Default::default()
                }
                .into(),
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        event.extra.insert("body".into(), json!("secret"));

        let sanitized = sanitize_sentry_event_with_home(event, Some("/Users/alice"));
        assert!(sanitized.message.is_none());
        assert!(sanitized.logentry.is_none());
        assert!(sanitized.request.is_none());
        assert!(sanitized.user.is_none());
        assert!(sanitized.extra.is_empty());
        assert_eq!(
            sanitized.tags.get("anarlog.surface").map(String::as_str),
            Some("desktop-gpui")
        );
        assert_eq!(
            sanitized.tags.get("release_channel").map(String::as_str),
            Some("stable")
        );
        assert!(!sanitized.tags.contains_key("private-tag"));
    }

    #[test]
    fn sanitize_drops_user_account_errors() {
        let event = Event {
            message: Some("insufficient_quota: upgrade plan".into()),
            ..Default::default()
        };
        assert!(sanitize_sentry_event(event).is_none());
    }

    #[test]
    fn parse_dsn_rejects_empty_and_malformed_values_without_panicking() {
        assert!(parse_dsn(None).is_none());
        assert!(parse_dsn(Some("")).is_none());
        assert!(parse_dsn(Some("   ")).is_none());
        assert!(parse_dsn(Some("not-a-dsn")).is_none());
        assert!(parse_dsn(Some("https://public@example.ingest.sentry.io/123456")).is_some());
        assert!(parse_dsn(Some("  https://public@example.ingest.sentry.io/123456  ")).is_some());
    }

    #[test]
    fn sanitize_strips_debug_image_paths_while_keeping_symbolication_ids() {
        use std::str::FromStr;

        let debug_id =
            ::sentry::types::DebugId::from_str("41e825a2-82c5-3b88-902f-2a5b62b1c3d4").unwrap();
        let code_id = ::sentry::types::CodeId::new("abcd1234".into());
        let apple_uuid =
            ::sentry::types::Uuid::from_str("41e825a2-82c5-3b88-902f-2a5b62b1c3d4").unwrap();
        let mut event = Event::default();
        event.debug_meta.to_mut().images = vec![
            ::sentry::protocol::DebugImage::Symbolic(::sentry::protocol::SymbolicDebugImage {
                name: "/Users/alice/Applications/Anarlog.app/Contents/MacOS/Anarlog".into(),
                arch: Some("arm64".into()),
                image_addr: ::sentry::protocol::Addr(0x1000_0000),
                image_size: 4096,
                image_vmaddr: ::sentry::protocol::Addr(0x1000_0000),
                id: debug_id,
                code_id: Some(code_id.clone()),
                debug_file: Some("/Users/alice/builds/Anarlog.dSYM".into()),
            }),
            ::sentry::protocol::DebugImage::Apple(::sentry::protocol::AppleDebugImage {
                name: "/Users/alice/lib/libfoo.dylib".into(),
                arch: Some("arm64".into()),
                cpu_type: None,
                cpu_subtype: None,
                image_addr: ::sentry::protocol::Addr(0x2000_0000),
                image_size: 2048,
                image_vmaddr: ::sentry::protocol::Addr(0x2000_0000),
                uuid: apple_uuid,
            }),
        ];

        let sanitized = sanitize_sentry_event_with_home(event, Some("/Users/alice"));
        assert_eq!(sanitized.debug_meta.images.len(), 2);
        match &sanitized.debug_meta.images[0] {
            ::sentry::protocol::DebugImage::Symbolic(symbolic) => {
                assert_eq!(symbolic.name, "Anarlog");
                assert_eq!(symbolic.debug_file.as_deref(), Some("Anarlog.dSYM"));
                assert_eq!(symbolic.id, debug_id);
                assert_eq!(symbolic.code_id.as_ref(), Some(&code_id));
                assert_eq!(symbolic.image_addr, ::sentry::protocol::Addr(0x1000_0000));
                assert_eq!(symbolic.image_size, 4096);
            }
            other => panic!("unexpected image variant: {other:?}"),
        }
        match &sanitized.debug_meta.images[1] {
            ::sentry::protocol::DebugImage::Apple(apple) => {
                assert_eq!(apple.name, "libfoo.dylib");
                assert_eq!(apple.uuid, apple_uuid);
                assert_eq!(apple.image_addr, ::sentry::protocol::Addr(0x2000_0000));
                assert_eq!(apple.image_size, 2048);
            }
            other => panic!("unexpected image variant: {other:?}"),
        }
    }

    #[test]
    fn stack_frames_keep_function_names_and_only_build_root_source_files() {
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap()
            .display()
            .to_string();
        let frame = |function: &str, abs_path: &str| Frame {
            function: Some(function.into()),
            filename: abs_path.rsplit(['/', '\\']).next().map(str::to_owned),
            abs_path: Some(abs_path.into()),
            ..Default::default()
        };
        let event = Event {
            exception: vec![Exception {
                ty: "panic".into(),
                stacktrace: Some(Stacktrace {
                    frames: vec![
                        frame(
                            "desktop_gpui::meeting::capture::run::{{closure}}",
                            &format!("{repo}/apps/desktop-gpui/src/meeting/capture.rs"),
                        ),
                        frame("main", "/Users/alice/src/main.rs"),
                        frame("plugin", "/Users/alice/local-plugin/ClientAcme.rs"),
                        frame(
                            "{closure@/Users/alice/notes.rs:1:1}",
                            "C:\\Users\\alice\\build\\bindings.rs",
                        ),
                    ],
                    ..Default::default()
                }),
                ..Default::default()
            }]
            .into(),
            ..Default::default()
        };

        let sanitized = sanitize_sentry_event_with_home(event, Some("/Users/bob"));
        let frames = &sanitized.exception[0].stacktrace.as_ref().unwrap().frames;
        assert_eq!(
            frames
                .iter()
                .map(|frame| (
                    frame.function.as_deref(),
                    frame.filename.as_deref(),
                    frame.abs_path.as_deref()
                ))
                .collect::<Vec<_>>(),
            [
                (
                    Some("desktop_gpui::meeting::capture::run::{{closure}}"),
                    Some("apps/desktop-gpui/src/meeting/capture.rs"),
                    None
                ),
                (Some("main"), Some("source"), None),
                (Some("plugin"), Some("source"), None),
                (None, Some("source"), None),
            ]
        );
    }

    #[test]
    fn events_with_only_raw_stacks_keep_sentry_stack_grouping() {
        let event = Event {
            exception: vec![Exception {
                ty: "panic".into(),
                raw_stacktrace: Some(Stacktrace {
                    frames: vec![Frame {
                        function: Some("main".into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                }),
                ..Default::default()
            }]
            .into(),
            ..Default::default()
        };

        let sanitized = sanitize_sentry_event_with_home(event, None);
        assert_eq!(sanitized.fingerprint, Event::default().fingerprint);
    }

    #[test]
    fn sanitize_keeps_only_safe_anarlog_session_fields() {
        let mut session = ::sentry::protocol::Map::new();
        session.insert("anarlog.session.onboarding".into(), Value::Bool(true));
        session.insert("anarlog.session.transcription_mode".into(), json!("live"));
        session.insert("anarlog.session.id".into(), json!("secret-session-uuid"));
        session.insert("anarlog.session.secret".into(), json!("should-drop"));
        let mut event = Event::default();
        event
            .contexts
            .insert("anarlog.session".into(), Context::Other(session));

        let sanitized = sanitize_sentry_event_with_home(event, None);
        let Context::Other(kept) = sanitized.contexts.get("anarlog.session").unwrap() else {
            panic!("expected anarlog.session context");
        };
        assert_eq!(
            kept.get("anarlog.session.onboarding"),
            Some(&Value::Bool(true))
        );
        assert_eq!(
            kept.get("anarlog.session.transcription_mode"),
            Some(&json!("live"))
        );
        assert!(!kept.contains_key("anarlog.session.id"));
        assert!(!kept.contains_key("anarlog.session.secret"));
    }

    #[test]
    fn sanitize_keeps_only_window_counts_from_tracing_fields() {
        let mut fields = ::sentry::protocol::Map::new();
        fields.insert("transcript.window_count".into(), json!(4));
        fields.insert("transcript.empty_on_speech_window_count".into(), json!(1));
        fields.insert("transcript.truncated_window_count".into(), json!(1));
        fields.insert("transcript.failed_window_count".into(), json!("1"));
        fields.insert("transcript.text".into(), json!("private words"));
        fields.insert("file.path".into(), json!("/Users/alice/private.wav"));
        let mut event = Event::default();
        event
            .contexts
            .insert("Rust Tracing Fields".into(), Context::Other(fields));

        let sanitized = sanitize_sentry_event_with_home(event, None);
        let Context::Other(kept) = sanitized.contexts.get("Rust Tracing Fields").unwrap() else {
            panic!("expected Rust Tracing Fields context");
        };
        assert_eq!(
            kept.keys().map(String::as_str).collect::<Vec<_>>(),
            [
                "transcript.empty_on_speech_window_count",
                "transcript.truncated_window_count",
                "transcript.window_count"
            ]
        );
    }

    #[test]
    fn redacting_writer_strips_pii_and_suppresses_user_errors() {
        let mut out = Vec::new();
        {
            let mut writer = RedactingWriter::with_home_dir(&mut out, Some("/Users/alice".into()));
            writeln!(
                writer,
                "WARN sync failed for alice@example.com at /Users/alice/notes/secret"
            )
            .unwrap();
            writeln!(writer, "ERROR insufficient_quota: please upgrade").unwrap();
            writer.flush().unwrap();
        }
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("[EMAIL_REDACTED]"));
        assert!(text.contains("[HOME]/notes/secret"));
        assert!(!text.contains("alice@example.com"));
        assert!(!text.contains("insufficient_quota"));
    }

    #[test]
    fn sqlx_after_connect_retries_are_breadcrumbs_not_events() {
        use tracing_subscriber::layer::SubscriberExt;

        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = captured.clone();
        let client = ::sentry::Client::from(::sentry::apply_defaults(::sentry::ClientOptions {
            dsn: parse_dsn(Some("https://public@example.ingest.sentry.io/123456")),
            before_send: Some(Arc::new(move |event| {
                sink.lock().unwrap().push(event);
                None
            })),
            ..Default::default()
        }));
        let hub = Arc::new(::sentry::Hub::new(
            Some(Arc::new(client)),
            Arc::new(::sentry::Scope::default()),
        ));
        let subscriber = tracing_subscriber::registry().with(tracing_layer());
        ::sentry::Hub::run(hub, || {
            tracing::subscriber::with_default(subscriber, || {
                for _ in 0..3 {
                    tracing::error!(
                        target: "sqlx_core::pool::inner",
                        "error returned from after_connect"
                    );
                }
                tracing::error!(target: "desktop_gpui::product", "native failure");
            });
        });

        let captured = captured.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].logger.as_deref(), Some("desktop_gpui::product"));
        let categories = captured[0]
            .breadcrumbs
            .iter()
            .map(|breadcrumb| breadcrumb.category.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(categories, [Some("sqlx_core::pool::inner"); 3]);
    }

    #[test]
    fn operational_error_respects_consent_and_filters_user_errors() {
        let _consent = super::super::consent_test_guard();
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = captured.clone();
        let _guard = ::sentry::init((
            "https://public@example.ingest.sentry.io/123456",
            ::sentry::ClientOptions {
                traces_sample_rate: 0.0,
                auto_session_tracking: false,
                before_send: Some(Arc::new(move |event| {
                    if super::super::crash_reporting_enabled()
                        && let Some(sanitized) = sanitize_sentry_event(event)
                    {
                        sink.lock().unwrap().push(sanitized);
                    }
                    None
                })),
                ..Default::default()
            },
        ));

        super::super::set_crash_reporting_enabled(false);
        capture_operational_error(
            "cloud_sync_manual",
            Some("push"),
            "timeout",
            None,
            None,
            None,
        );

        super::super::set_crash_reporting_enabled(true);
        capture_operational_error(
            "cloud_sync_manual",
            Some("push"),
            "insufficient_quota: upgrade plan",
            None,
            None,
            None,
        );
        capture_operational_error(
            "cloud_sync_manual",
            Some("push"),
            "connection reset by alice@example.com",
            Some("anarlog"),
            Some(502),
            None,
        );
        super::super::set_crash_reporting_enabled(false);

        let captured = captured.lock().unwrap();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].message.as_deref(), Some("cloud_sync_manual"));
        assert_eq!(
            captured[0]
                .tags
                .get("anarlog.operation")
                .map(String::as_str),
            Some("cloud_sync_manual")
        );
        assert_eq!(
            captured[0]
                .tags
                .get("anarlog.error.stage")
                .map(String::as_str),
            Some("push")
        );
        assert_eq!(
            captured[0]
                .tags
                .get("http.response.status_code")
                .map(String::as_str),
            Some("502")
        );
    }

    /// Runs `report` on a hub no other test thread can inherit, and returns what it sent after
    /// sanitizing, so other tests' events can't reach these assertions.
    pub(crate) fn capture_sanitized(report: impl FnOnce()) -> Vec<Event<'static>> {
        let outbox = Arc::new(Outbox::default());
        let client = ::sentry::Client::from(ClientOptions {
            dsn: parse_dsn(Some("https://public@example.ingest.sentry.io/123456")),
            transport: Some(Arc::new(outbox.clone())),
            before_send: Some(Arc::new(sanitize_sentry_event)),
            ..Default::default()
        });
        ::sentry::Hub::run(
            Arc::new(::sentry::Hub::new(
                Some(Arc::new(client)),
                Default::default(),
            )),
            report,
        );
        outbox.events()
    }

    pub(crate) fn fingerprints(events: &[Event<'static>]) -> Vec<Vec<String>> {
        events
            .iter()
            .map(|event| {
                event
                    .fingerprint
                    .iter()
                    .map(|part| part.to_string())
                    .collect()
            })
            .collect()
    }

    fn assert_no_raw_text(events: &[Event<'static>], texts: &[&str]) {
        let sent = serde_json::to_string(events).unwrap();
        for text in texts {
            assert!(!sent.contains(text), "{text:?} left the device: {sent}");
        }
    }

    #[test]
    fn operational_errors_group_by_cause_without_their_text() {
        let _consent = super::super::consent_test_guard();

        super::super::set_crash_reporting_enabled(true);
        let captured = capture_sanitized(|| {
            for error in [
                "Provider returned HTTP 503 while transcribing alice@example.com",
                "Provider connection timed out uploading /Users/alice/Meeting with Bob.m4a",
            ] {
                capture_operational_error(
                    "transcription",
                    Some("provider"),
                    error,
                    None,
                    None,
                    None,
                );
            }
        });
        super::super::set_crash_reporting_enabled(false);

        assert_eq!(
            fingerprints(&captured),
            [
                ["transcription", "provider", "provider_unavailable"],
                ["transcription", "provider", "timeout"],
            ]
        );
        assert_no_raw_text(
            &captured,
            &["alice", "Bob", "Meeting", "Provider", "transcribing"],
        );
    }

    #[test]
    fn tracing_errors_group_by_emit_site_and_cause_without_their_text() {
        use std::fmt;
        use tracing_subscriber::layer::SubscriberExt;

        #[derive(Debug)]
        struct PoolTimedOut;
        impl fmt::Display for PoolTimedOut {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("pool timed out opening /Users/alice/app.db")
            }
        }
        impl std::error::Error for PoolTimedOut {}

        struct NamedError;
        impl fmt::Debug for NamedError {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Alice(Budget) missing from /Users/alice/Meeting with Bob.m4a")
            }
        }
        impl fmt::Display for NamedError {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Debug::fmt(self, f)
            }
        }
        impl std::error::Error for NamedError {}

        #[derive(Debug)]
        struct CaptureFailed(PoolTimedOut);
        impl fmt::Display for CaptureFailed {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("could not start capture")
            }
        }
        impl std::error::Error for CaptureFailed {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }

        let _consent = super::super::consent_test_guard();

        super::super::set_crash_reporting_enabled(true);
        let report = |error: &(dyn std::error::Error + 'static)| {
            tracing::error!(target: "db_core::app_db", error, "pool error");
        };
        let captured = capture_sanitized(|| {
            tracing::subscriber::with_default(
                tracing_subscriber::registry().with(tracing_layer()),
                || {
                    report(&PoolTimedOut);
                    report(&NamedError);
                    tracing::error!(
                        target: "db_core::app_db",
                        error = %"error returned from database: database is locked at /Users/alice/app.db",
                        "error returned from after_connect"
                    );
                    tracing::error!(target: "db_core::app_db", error = %"notes/Alice.md");
                    report(&CaptureFailed(PoolTimedOut));
                },
            );
        });
        super::super::set_crash_reporting_enabled(false);

        let fingerprints = fingerprints(&captured);
        assert_eq!(fingerprints.len(), 5);
        let emit_site = &fingerprints[0][0];
        assert!(emit_site.starts_with("desktop_gpui::telemetry::sentry::tests:"));
        assert_eq!(fingerprints[0], [emit_site.as_str(), "none", "timeout"]);
        assert_eq!(fingerprints[1], [emit_site.as_str(), "none", "other"]);
        assert_eq!(
            captured
                .iter()
                .flat_map(|event| event.exception.iter())
                .map(|exception| exception.ty.as_str())
                .collect::<Vec<_>>(),
            ["Error"; 4]
        );
        assert_eq!(fingerprints[2][1..], ["none", "storage"]);
        assert_ne!(&fingerprints[2][0], emit_site);
        assert!(fingerprints[3][0].starts_with("desktop_gpui::telemetry::sentry::tests:"));
        assert_ne!(fingerprints[3][0], fingerprints[2][0]);
        assert_eq!(fingerprints[3][1..], ["none", "other"]);
        assert_eq!(fingerprints[4], [emit_site.as_str(), "none", "timeout"]);
        assert_eq!(
            captured
                .iter()
                .map(|event| event.tags.get("anarlog.operation"))
                .collect::<Vec<_>>(),
            fingerprints
                .iter()
                .map(|fingerprint| Some(&fingerprint[0]))
                .collect::<Vec<_>>()
        );
        assert_no_raw_text(
            &captured,
            &[
                "alice",
                "Alice",
                "Budget",
                "PoolTimedOut",
                "Bob",
                "Meeting",
                "app.db",
                "timed out",
                "locked",
                "returned from",
                "pool error",
            ],
        );
    }

    #[test]
    fn share_usage_data_off_stops_error_reports_while_their_consent_is_default() {
        let _consent = super::super::consent_test_guard();
        let captured = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = captured.clone();
        let _guard = ::sentry::init((
            "https://public@example.ingest.sentry.io/123456",
            ::sentry::ClientOptions {
                traces_sample_rate: 0.0,
                auto_session_tracking: false,
                before_send: Some(Arc::new(move |event| {
                    if super::super::crash_reporting_enabled() {
                        sink.lock().unwrap().push(event.message.clone());
                    }
                    None
                })),
                ..Default::default()
            },
        ));
        let dir = tempfile::tempdir().unwrap();
        futures::executor::block_on(async {
            let (settings, ready) =
                desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
                    database: dir.path().join("library.sqlite"),
                })
                .unwrap();
            ready.receive().await.unwrap();
            let read = || async {
                let watch = crate::product::settings::watch(&settings)
                    .unwrap()
                    .receive()
                    .await
                    .unwrap();
                let snapshot =
                    crate::product::settings::decode(&watch.snapshots.borrow().rows).unwrap();
                watch.unsubscribe().await.unwrap();
                snapshot
            };
            let snapshot = read().await;
            super::super::apply_consent(&snapshot);
            ::sentry::capture_message("before_opt_out", ::sentry::Level::Error);

            let saved = crate::product::settings::save(
                &settings,
                "telemetry_consent".into(),
                snapshot["telemetry_consent"].clone(),
                json!(false),
            )
            .unwrap();
            capture_operational_error(
                "cloud_sync_manual",
                Some("push"),
                "timeout",
                None,
                None,
                None,
            );
            ::sentry::capture_message("right_after_opt_out", ::sentry::Level::Error);
            saved.receive().await.unwrap();

            let stored = read().await;
            assert_eq!(stored["crash_reporting_consent"].source, "Default");
            super::super::apply_consent(&stored);
            capture_operational_error(
                "cloud_sync_manual",
                Some("push"),
                "timeout",
                None,
                None,
                None,
            );
            settings.shutdown().await.unwrap();
        });
        assert_eq!(
            *captured.lock().unwrap(),
            [Some("before_opt_out".to_owned())]
        );
    }

    #[derive(Default)]
    struct Outbox(std::sync::Mutex<Vec<Envelope>>);

    impl Transport for Outbox {
        fn send_envelope(&self, envelope: Envelope) {
            self.0.lock().unwrap().push(envelope);
        }
    }

    impl Outbox {
        fn launch(self: &Arc<Self>) -> ::sentry::ClientInitGuard {
            start(
                "https://public@example.ingest.sentry.io/123456"
                    .parse()
                    .unwrap(),
                Channel::Stable,
                Arc::new(self.clone()),
            )
        }

        fn events(&self) -> Vec<Event<'static>> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .filter_map(|envelope| envelope.event().cloned())
                .collect()
        }

        fn is_empty(&self) -> bool {
            self.0.lock().unwrap().is_empty()
        }

        fn len(&self) -> usize {
            self.0.lock().unwrap().len()
        }

        /// Session updates sent from the `from`th envelope on, in order.
        fn sessions(&self, from: usize) -> Vec<SessionUpdate<'static>> {
            self.0.lock().unwrap()[from..]
                .iter()
                .flat_map(|envelope| envelope.items().cloned().collect::<Vec<_>>())
                .filter_map(|item| match item {
                    EnvelopeItem::SessionUpdate(session) => Some(session),
                    _ => None,
                })
                .collect()
        }

        fn dids(&self, from: usize) -> Vec<Option<String>> {
            self.sessions(from)
                .into_iter()
                .map(|session| session.distinct_id)
                .collect()
        }
    }

    #[test]
    fn release_health_sessions_leave_the_device_only_while_crash_reporting_is_on() {
        let _consent = super::super::consent_test_guard();
        super::super::set_telemetry_enabled(false);

        super::super::set_crash_reporting_enabled(true);
        let tracked = Arc::new(Outbox::default());
        drop(tracked.launch());
        let sessions = tracked.sessions(0);
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].attributes.release,
            format!("anarlog-desktop@{}", crate::platform::package::VERSION)
        );
        assert_eq!(
            sessions[0].attributes.environment.as_deref(),
            Some("stable")
        );
        assert_eq!(sessions[0].status, SessionStatus::Exited);

        super::super::set_crash_reporting_enabled(false);
        let off_at_launch = Arc::new(Outbox::default());
        let guard = off_at_launch.launch();
        ::sentry::capture_message("cloud_sync_manual", ::sentry::Level::Error);
        drop(guard);
        assert!(off_at_launch.is_empty());

        super::super::set_crash_reporting_enabled(true);
        let revoked = Arc::new(Outbox::default());
        let guard = revoked.launch();
        super::super::consent_saving("crash_reporting_consent", &json!(false));
        drop(guard);
        assert!(revoked.is_empty());
    }

    #[test]
    fn reports_carry_the_posthog_id_as_their_only_user_field_only_while_both_consents_are_on() {
        let _consent = super::super::consent_test_guard();
        super::super::set_crash_reporting_enabled(true);
        super::super::set_telemetry_enabled(true);
        set_distinct_id(Some("account-a".into()));
        let outbox = Arc::new(Outbox::default());
        let guard = outbox.launch();
        ::sentry::configure_scope(|scope| {
            scope.set_user(Some(User {
                id: Some("stale".into()),
                email: Some("alice@example.com".into()),
                username: Some("alice".into()),
                ..Default::default()
            }))
        });
        ::sentry::capture_message("both_consents", ::sentry::Level::Error);
        super::super::set_telemetry_enabled(false);
        ::sentry::capture_message("usage_data_off", ::sentry::Level::Error);
        drop(guard);
        super::super::set_crash_reporting_enabled(false);

        let users = outbox
            .events()
            .into_iter()
            .map(|event| event.user)
            .collect::<Vec<_>>();
        assert_eq!(users, [Some(posthog_user("account-a".into())), None]);
    }

    #[test]
    fn reports_with_the_posthog_id_carry_no_posthog_session_or_other_identifying_tag() {
        let _consent = super::super::consent_test_guard();
        super::super::set_crash_reporting_enabled(true);
        super::super::set_telemetry_enabled(true);
        set_distinct_id(Some("account-a".into()));
        let outbox = Arc::new(Outbox::default());
        let guard = outbox.launch();
        ::sentry::capture_message("cloud_sync_manual", ::sentry::Level::Error);
        drop(guard);
        super::super::set_crash_reporting_enabled(false);

        let events = outbox.events();
        assert_eq!(events.len(), 1);
        assert!(events[0].user.is_some());
        assert!(!events[0].tags.contains_key("posthog_session_id"));
        assert!(
            events[0]
                .tags
                .keys()
                .all(|tag| SAFE_TAGS.contains(&tag.as_str()))
        );
    }

    #[test]
    fn session_did_is_unset_without_usage_data_and_never_carries_an_id_past_opt_out_or_sign_out() {
        let _consent = super::super::consent_test_guard();
        super::super::set_crash_reporting_enabled(true);
        super::super::set_telemetry_enabled(true);
        set_distinct_id(Some("account-a".into()));
        let outbox = Arc::new(Outbox::default());
        let guard = outbox.launch();
        ::sentry::capture_message("signed_in", ::sentry::Level::Error);
        let usage_data_off = outbox.len();
        super::super::set_telemetry_enabled(false);
        ::sentry::capture_message("usage_data_off", ::sentry::Level::Error);
        let usage_data_on = outbox.len();
        super::super::set_telemetry_enabled(true);
        set_distinct_id(Some("install-id".into()));
        ::sentry::capture_message("signed_out", ::sentry::Level::Error);
        drop(guard);
        super::super::set_crash_reporting_enabled(false);

        assert_eq!(outbox.dids(0)[..1], [Some("account-a".to_owned())]);
        let after_opt_out = outbox.dids(usage_data_off);
        assert_eq!(after_opt_out[..1], [None]);
        assert!(!after_opt_out.contains(&Some("account-a".to_owned())));
        assert!(
            outbox
                .dids(usage_data_on)
                .contains(&Some("install-id".to_owned()))
        );
    }

    #[test]
    fn an_account_switch_leaves_no_report_or_session_with_the_previous_account() {
        let _consent = super::super::consent_test_guard();
        super::super::set_crash_reporting_enabled(true);
        super::super::set_telemetry_enabled(true);
        set_distinct_id(Some("account-a".into()));
        let outbox = Arc::new(Outbox::default());
        let guard = outbox.launch();
        let copied_before_switch = Arc::new(Hub::new_from_top(Hub::current()));
        set_distinct_id(Some("account-b".into()));
        ::sentry::capture_message("switched", ::sentry::Level::Error);
        Hub::run(copied_before_switch, || {
            ::sentry::capture_message("switched_elsewhere", ::sentry::Level::Error);
        });
        drop(guard);
        super::super::set_crash_reporting_enabled(false);

        let users = outbox
            .events()
            .into_iter()
            .map(|event| event.user)
            .collect::<Vec<_>>();
        assert_eq!(users, vec![Some(posthog_user("account-b".into())); 2]);
        let dids = outbox.dids(0);
        assert!(dids.contains(&Some("account-b".to_owned())));
        assert!(!dids.contains(&Some("account-a".to_owned())));
    }

    #[test]
    fn closing_returns_on_time_while_the_transport_stalls() {
        struct Stalled(Mutex<std::sync::mpsc::Receiver<()>>);

        impl Transport for Stalled {
            fn send_envelope(&self, _: Envelope) {}

            fn flush(&self, _: Duration) -> bool {
                let _ = self.0.lock().unwrap().recv_timeout(Duration::from_secs(10));
                true
            }
        }

        let _consent = super::super::consent_test_guard();
        super::super::set_crash_reporting_enabled(true);
        let (release, stalled) = std::sync::mpsc::channel();
        let guard = start(
            "https://public@example.ingest.sentry.io/123456"
                .parse()
                .unwrap(),
            Channel::Stable,
            Arc::new(Arc::new(Stalled(Mutex::new(stalled)))),
        );
        let closing = std::time::Instant::now();
        close(Duration::from_millis(100));
        assert!(closing.elapsed() < Duration::from_secs(5));
        drop(release);
        drop(guard);
        super::super::set_crash_reporting_enabled(false);
    }

    #[test]
    fn report_failure_returns_the_sent_event_id_only_with_crash_consent() {
        let _consent = super::super::consent_test_guard();
        super::super::set_telemetry_enabled(false);
        super::super::set_crash_reporting_enabled(true);
        let outbox = Arc::new(Outbox::default());
        let _guard = outbox.launch();

        let id = report_failure(
            "recording_failed",
            "/Users/alice/mic.wav",
            "permission_denied",
        )
        .unwrap();
        super::super::set_crash_reporting_enabled(false);
        assert_eq!(
            report_failure("recording_failed", "start", "permission_denied"),
            None
        );

        let events = outbox.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_id.simple().to_string(), id);
        assert_eq!(events[0].message.as_deref(), Some("recording_failed"));
        assert_eq!(
            events[0].tags.get("error.code").map(String::as_str),
            Some("permission_denied")
        );
        assert!(!events[0].tags.contains_key("anarlog.error.stage"));
    }
}
