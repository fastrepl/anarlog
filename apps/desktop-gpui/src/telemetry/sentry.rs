use std::io::{self, Write};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anlg_desktop_identity::Channel;
use regex::Regex;
use sentry::integrations::tracing::EventFilter;
use sentry::protocol::{Context, Event, Stacktrace, User, Value};
use sentry::transports::DefaultTransportFactory;
use sentry::{ClientOptions, Envelope, SessionMode, Transport, TransportFactory};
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
        scope.set_user(posthog_ids().map(|(distinct_id, _)| posthog_user(distinct_id)));
    });
    ::sentry::init((
        dsn,
        ClientOptions {
            release: Some(format!("anarlog-desktop@{}", crate::platform::package::VERSION).into()),
            environment: Some(channel.name().into()),
            traces_sample_rate: 0.0,
            auto_session_tracking: super::crash_reporting_enabled(),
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
                    .map(with_posthog_identity)
            })),
            before_breadcrumb: Some(Arc::new(|breadcrumb| {
                super::crash_reporting_enabled().then_some(breadcrumb)
            })),
            ..Default::default()
        },
    ))
}

/// Holds back everything Sentry sends, release-health sessions included, which `before_send`
/// never sees, while crash reporting is off.
struct ConsentGate(Arc<dyn Transport>);

impl Transport for ConsentGate {
    fn send_envelope(&self, envelope: Envelope) {
        if super::crash_reporting_enabled() {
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

/// The PostHog distinct and session ids, only while usage data is shared and analytics has
/// started: no hardware id stands in before then.
fn posthog_ids() -> Option<(String, Option<String>)> {
    if !super::telemetry_enabled() {
        return None;
    }
    Some((
        super::analytics_distinct_id()?,
        super::analytics_session_id(),
    ))
}

/// The PostHog distinct id is the only user field a report carries.
fn posthog_user(distinct_id: String) -> User {
    User {
        id: Some(distinct_id),
        ..Default::default()
    }
}

/// Runs after sanitizing, so it reads the current PostHog ids, which change on sign-in, sign-out
/// and session rotation, rather than whatever a thread's scope copied earlier.
fn with_posthog_identity(event: Event<'static>) -> Event<'static> {
    link_posthog_identity(event, posthog_ids())
}

fn link_posthog_identity(
    mut event: Event<'static>,
    ids: Option<(String, Option<String>)>,
) -> Event<'static> {
    event.user = None;
    if let Some((distinct_id, session_id)) = ids {
        event.user = Some(posthog_user(distinct_id.clone()));
        event.tags.insert("posthog_distinct_id".into(), distinct_id);
        if let Some(session_id) = session_id {
            event.tags.insert("posthog_session_id".into(), session_id);
        }
    }
    event
}

/// Stops release-health tracking once crash reporting is turned off. Turning it back on resumes
/// tracking at the next launch: a session started mid-run would miss errors on threads whose hub
/// copied the scope before it started.
pub(super) fn end_session() {
    ::sentry::end_session();
}

/// Ends the session and sends what is queued, for quits that exit before `main` drops the guard.
pub(super) fn close(timeout: Duration) {
    ::sentry::end_session();
    if let Some(client) = ::sentry::Hub::current().client() {
        client.flush(Some(timeout));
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
            tracing::Level::ERROR => EventFilter::Event,
            tracing::Level::WARN | tracing::Level::INFO => EventFilter::Breadcrumb,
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

/// A frame's source file from the crate directory down, such as
/// `tokio-1.47.1/src/runtime/park.rs`, else its file name: never a directory above the crate.
fn source_file(path: &str, home_dir: Option<&str>) -> Option<String> {
    let path = home_dir
        .and_then(|home| path.strip_prefix(home))
        .unwrap_or(path);
    let parts = path
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    let relative = match parts.iter().rposition(|part| *part == "src") {
        Some(src) => parts[src.saturating_sub(1)..].join("/"),
        None => parts.last()?.to_string(),
    };
    safe_identifier(&relative).map(str::to_owned)
}

/// An exception type such as `PoolTimedOut` or `sqlx_core::error::Error`. The SDK takes it from
/// the start of the error's `Debug` output, which for some errors is their message instead.
fn safe_exception_type(value: &str) -> &str {
    let is_type_path = value.len() <= 128
        && value
            .chars()
            .next()
            .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && value
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_:".contains(character));
    if is_type_path { value } else { "Error" }
}

/// The enumerated cause PostHog failure events send as `error_code`, read from an error's text so
/// Sentry groups the same failures without the text leaving the device.
fn error_code_text(message: &str) -> &'static str {
    let text = message.to_ascii_lowercase();
    if anlg_user_error::is_user_error_text(&text) {
        return "provider_account";
    }
    if let Some(status) = http_status(&text) {
        return match status {
            401 | 403 => "provider_auth",
            402 => "provider_account",
            404 => "model_not_found",
            408 => "timeout",
            429 => "rate_limited",
            500..=599 => "provider_unavailable",
            _ => "provider_rejected",
        };
    }
    ERROR_CODE_MARKERS
        .iter()
        .find(|(_, markers)| markers.iter().any(|marker| text.contains(marker)))
        .map_or("other", |(code, _)| code)
}

const ERROR_CODE_MARKERS: &[(&str, &[&str])] = &[
    ("timeout", &["timed out", "timeout", "stalled"]),
    (
        "network",
        &[
            "connection failed",
            "error sending request",
            "dns error",
            "connection refused",
            "connection reset",
            "network",
        ],
    ),
    (
        "stream_interrupted",
        &[
            "stream interrupted",
            "ended before completion",
            "did not complete",
        ],
    ),
    (
        "input_too_large",
        &[
            "exceeds the bounded",
            "exceeds context limit",
            "exceeds safe stream bounds",
        ],
    ),
    ("empty_output", &["returned no content"]),
    (
        "output_truncated",
        &["output limit", "stopped before completing"],
    ),
    (
        "bad_response",
        &[
            "malformed",
            "invalid utf-8",
            "unexpected tool call",
            "reported a stream error",
            "stream limit",
            "incomplete provider tool call",
        ],
    ),
    ("already_recording", &["already active"]),
    ("account_changed", &["belongs to another account"]),
    ("stale", &["no longer current"]),
    ("session_unavailable", &["missing or locked"]),
    (
        "audio_unavailable",
        &[
            "audio_capture_unavailable",
            "audio_mic_unavailable",
            "audio_speaker_unavailable",
        ],
    ),
    ("transcript_incomplete", &["incomplete"]),
    (
        "transcription_pending",
        &["still waiting for transcription"],
    ),
    ("permission_denied", &["permission"]),
    ("recovery_key_unavailable", &["recovery key"]),
    (
        "keyring_unavailable",
        &["credential storage", "keychain", "keyring"],
    ),
    ("reauth_required", &["reconnect"]),
    (
        "storage",
        &[
            "audio_storage_unavailable",
            "audio_disk_low",
            "no space left",
            "disk full",
            "read-only file system",
            "database",
            "os error",
        ],
    ),
];

fn http_status(text: &str) -> Option<u16> {
    let rest = &text[text.find("http ")? + 5..];
    let digits = rest.get(..3)?;
    let status = digits.parse().ok()?;
    (rest.len() == 3 || !rest.as_bytes()[3].is_ascii_digit()).then_some(status)
}

/// The cause of a `tracing` error whose `error` field holds the error's text.
fn tracing_error_code(event: &Event<'_>) -> Option<&'static str> {
    let Context::Other(fields) = event.contexts.get("Rust Tracing Fields")? else {
        return None;
    };
    fields.get("error")?.as_str().map(error_code_text)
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

fn sanitize_stacktrace(stacktrace: &mut Stacktrace, home_dir: Option<&str>) {
    for frame in &mut stacktrace.frames {
        frame.function = frame.function.take().and_then(safe_frame_symbol);
        frame.filename = frame
            .abs_path
            .take()
            .or(frame.filename.take())
            .and_then(|path| source_file(&path, home_dir))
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
    let operation = event
        .message
        .as_deref()
        .and_then(safe_identifier)
        .map(str::to_owned);
    let location = tracing_location_key(&event);
    let field_code = tracing_error_code(&event);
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
        exception.ty = safe_exception_type(&exception.ty).to_owned();
        exception.value = Some(format!("{} captured", exception.ty));
        if let Some(mechanism) = &mut exception.mechanism {
            mechanism.description = None;
            mechanism.help_link = None;
            mechanism.data.clear();
        }
        if let Some(stacktrace) = &mut exception.stacktrace {
            sanitize_stacktrace(stacktrace, home_dir);
        }
        if let Some(stacktrace) = &mut exception.raw_stacktrace {
            sanitize_stacktrace(stacktrace, home_dir);
        }
    }
    if let Some(stacktrace) = &mut event.stacktrace {
        sanitize_stacktrace(stacktrace, home_dir);
    }
    for thread in &mut event.threads {
        if let Some(stacktrace) = &mut thread.stacktrace {
            sanitize_stacktrace(stacktrace, home_dir);
        }
        if let Some(stacktrace) = &mut thread.raw_stacktrace {
            sanitize_stacktrace(stacktrace, home_dir);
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
            .any(|exception| exception.stacktrace.is_some())
        || event
            .threads
            .iter()
            .any(|thread| thread.stacktrace.is_some());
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
            .or_else(|| event.exception.last().map(|exception| exception.ty.clone()))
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
            scope.set_tag("error.code", error_code_text(error));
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
mod tests {
    use super::*;
    use ::sentry::protocol::{
        Breadcrumb, EnvelopeItem, Exception, Frame, LogEntry, OsContext, Request, SessionStatus,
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
    fn stack_frames_keep_function_names_and_only_crate_relative_source_files() {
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
                            "/Users/runner/work/anarlog/anarlog/apps/desktop-gpui/src/meeting/capture.rs",
                        ),
                        frame(
                            "<tokio::runtime::task::Task<T> as core::future::future::Future>::poll",
                            "/Users/alice/.cargo/registry/src/index.crates.io-6f17d22bba15001f/tokio-1.47.1/src/runtime/task/mod.rs",
                        ),
                        frame("main", "/Users/alice/src/main.rs"),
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

        let sanitized = sanitize_sentry_event_with_home(event, Some("/Users/alice"));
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
                    Some("desktop-gpui/src/meeting/capture.rs"),
                    None
                ),
                (
                    Some("<tokio::runtime::task::Task<T> as core::future::future::Future>::poll"),
                    Some("tokio-1.47.1/src/runtime/task/mod.rs"),
                    None
                ),
                (Some("main"), Some("src/main.rs"), None),
                (None, Some("bindings.rs"), None),
            ]
        );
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
        capture_operational_error("cloud_sync_manual", Some("push"), "timeout", None, None);

        super::super::set_crash_reporting_enabled(true);
        capture_operational_error(
            "cloud_sync_manual",
            Some("push"),
            "insufficient_quota: upgrade plan",
            None,
            None,
        );
        capture_operational_error(
            "cloud_sync_manual",
            Some("push"),
            "connection reset by alice@example.com",
            Some("anarlog"),
            Some(502),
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
    fn capture_sanitized(report: impl FnOnce()) -> Vec<Event<'static>> {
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

    fn fingerprints(events: &[Event<'static>]) -> Vec<Vec<String>> {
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
                capture_operational_error("transcription", Some("provider"), error, None, None);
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
                f.write_str("/Users/alice/Meeting with Bob.m4a is missing")
            }
        }
        impl fmt::Display for NamedError {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Debug::fmt(self, f)
            }
        }
        impl std::error::Error for NamedError {}

        let _consent = super::super::consent_test_guard();

        super::super::set_crash_reporting_enabled(true);
        let report = |error: &(dyn std::error::Error + 'static)| {
            tracing::error!(target: "sqlx_core::pool::inner", error, "pool error");
        };
        let captured = capture_sanitized(|| {
            tracing::subscriber::with_default(
                tracing_subscriber::registry().with(tracing_layer()),
                || {
                    report(&PoolTimedOut);
                    report(&NamedError);
                    tracing::error!(
                        target: "sqlx_core::pool::inner",
                        error = %"error returned from database: database is locked at /Users/alice/app.db",
                        "error returned from after_connect"
                    );
                },
            );
        });
        super::super::set_crash_reporting_enabled(false);

        let fingerprints = fingerprints(&captured);
        assert_eq!(fingerprints.len(), 3);
        let emit_site = &fingerprints[0][0];
        assert!(emit_site.starts_with("desktop_gpui::telemetry::sentry::tests:"));
        assert_eq!(
            fingerprints[0],
            [emit_site.as_str(), "none", "PoolTimedOut"]
        );
        assert_eq!(fingerprints[1], [emit_site.as_str(), "none", "Error"]);
        assert_eq!(fingerprints[2][1..], ["none", "storage"]);
        assert_ne!(&fingerprints[2][0], emit_site);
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
            capture_operational_error("cloud_sync_manual", Some("push"), "timeout", None, None);
            ::sentry::capture_message("right_after_opt_out", ::sentry::Level::Error);
            saved.receive().await.unwrap();

            let stored = read().await;
            assert_eq!(stored["crash_reporting_consent"].source, "Default");
            super::super::apply_consent(&stored);
            capture_operational_error("cloud_sync_manual", Some("push"), "timeout", None, None);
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
    }

    #[test]
    fn release_health_sessions_leave_the_device_only_while_crash_reporting_is_on() {
        let _consent = super::super::consent_test_guard();
        super::super::set_telemetry_enabled(false);

        super::super::set_crash_reporting_enabled(true);
        let tracked = Arc::new(Outbox::default());
        drop(tracked.launch());
        let sessions = tracked
            .0
            .lock()
            .unwrap()
            .iter()
            .flat_map(|envelope| envelope.items().cloned().collect::<Vec<_>>())
            .filter_map(|item| match item {
                EnvelopeItem::SessionUpdate(session) => Some(session),
                _ => None,
            })
            .collect::<Vec<_>>();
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
    fn crash_reports_carry_only_posthog_ids_and_only_while_usage_data_is_shared() {
        let stale = || Event {
            user: Some(User {
                id: Some("stale".into()),
                email: Some("alice@example.com".into()),
                username: Some("alice".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let linked = link_posthog_identity(
            stale(),
            Some(("device-id".into(), Some("session-id".into()))),
        );
        assert_eq!(linked.user, Some(posthog_user("device-id".into())));
        assert_eq!(
            linked.tags.get("posthog_distinct_id").map(String::as_str),
            Some("device-id")
        );
        assert_eq!(
            linked.tags.get("posthog_session_id").map(String::as_str),
            Some("session-id")
        );
        let unlinked = link_posthog_identity(stale(), None);
        assert_eq!(unlinked.user, None);
        assert!(unlinked.tags.is_empty());

        let _consent = super::super::consent_test_guard();
        super::super::set_crash_reporting_enabled(true);
        super::super::set_telemetry_enabled(true);
        let outbox = Arc::new(Outbox::default());
        let _guard = outbox.launch();
        ::sentry::configure_scope(|scope| scope.set_user(stale().user));
        ::sentry::capture_message("cloud_sync_manual", ::sentry::Level::Error);
        super::super::set_telemetry_enabled(false);
        ::sentry::capture_message("cloud_sync_manual", ::sentry::Level::Error);
        super::super::set_crash_reporting_enabled(false);

        let events = outbox.events();
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|event| event.user.is_none()));
        assert!(
            !serde_json::to_string(&events)
                .unwrap()
                .contains(&anlg_host::fingerprint()),
            "a hardware id stood in for the PostHog id before analytics started"
        );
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
