//! Classification of failures that must not be emitted to error telemetry.
//!
//! This includes the end user's own account state (exhausted credits, expired
//! plans, bad API keys) and issue types that were already archived as solved.

use sentry::protocol::{Context, Event, Value};

// Keep in sync with packages/user-error/src/index.js.
const USER_ERROR_MARKERS: &[&str] = &[
    "billing_hard_limit_reached",
    "api key is invalid",
    "apikey is invalid",
    "credit balance is too low",
    "exceeded your current quota",
    "incorrect api key",
    "insufficient balance",
    "insufficient credits",
    "insufficient funds",
    "insufficient_quota",
    "invalid api key",
    "invalid apikey",
    "invalid x-api-key",
    "invalid_api_key",
    "not enough credits",
    "no quota",
    "payment required",
    "plans & billing",
    "plans and billing",
    "quota exceeded",
    "upgrade or purchase credits",
];

// Archived Sentry issue types. Local error logs stay; Sentry should not reopen
// or bill for issues that were already solved.
const IGNORED_ERROR_MARKERS: &[&str] = &[
    "[runbatch]",
    "post-stop transcript repair failed",
    "[audio-retention]",
    "batch transcription failed",
    "connect_async_failed",
    "acquired connection, but time to acquire exceeded",
    "slow statement",
    "samples_dropped",
    "mic_samples_dropped",
    "zoom_mic_usage_check_failed",
    "e2ee recovery key setup is required",
    "couldn't find callback id",
    "[sessionpersister]",
    "update_check_failed",
    "failed to check for updates",
    "failed_to_check_for_updates",
    "listen_ws_connect_failed",
    "listener_retry_failed",
    "failed to fetch remote connection ids",
];

const WEBVIEW_CONSOLE_LOGGERS: &[&str] = &[
    "anarlog.webview.console",
    "hyprnote.webview.console",
    "tauri_plugin_tracing::ext",
];

pub fn is_user_error_text(text: &str) -> bool {
    contains_marker(text, USER_ERROR_MARKERS)
}

pub fn is_ignored_error_text(text: &str) -> bool {
    contains_marker(text, IGNORED_ERROR_MARKERS) || is_webview_console_dump(text)
}

fn contains_marker(text: &str, markers: &[&str]) -> bool {
    let text = text.to_lowercase();
    markers.iter().any(|marker| text.contains(marker))
}

fn is_webview_console_dump(text: &str) -> bool {
    text.starts_with("[String(") || text.starts_with("[Object {")
}

fn is_webview_console_logger(logger: Option<&str>) -> bool {
    logger.is_some_and(|logger| {
        WEBVIEW_CONSOLE_LOGGERS.contains(&logger) || logger.starts_with("tauri_plugin_tracing")
    })
}

fn value_matches(value: &Value, predicate: fn(&str) -> bool) -> bool {
    match value {
        Value::String(text) => predicate(text),
        Value::Array(values) => values.iter().any(|value| value_matches(value, predicate)),
        Value::Object(values) => values.values().any(|value| value_matches(value, predicate)),
        _ => false,
    }
}

fn event_matches_text(event: &Event<'_>, predicate: fn(&str) -> bool) -> bool {
    let message = event.message.as_deref().is_some_and(predicate);
    let logentry = event.logentry.as_ref().is_some_and(|entry| {
        predicate(&entry.message)
            || entry
                .params
                .iter()
                .any(|value| value_matches(value, predicate))
    });
    let exception = event.exception.iter().any(|exception| {
        exception.value.as_deref().is_some_and(predicate) || predicate(&exception.ty)
    });
    let extra = event
        .extra
        .values()
        .any(|value| value_matches(value, predicate));
    let tags = event.tags.values().any(|tag| predicate(tag));
    let contexts = event.contexts.values().any(|context| match context {
        Context::Other(values) => values.values().any(|value| value_matches(value, predicate)),
        _ => false,
    });

    message || logentry || exception || extra || tags || contexts
}

pub fn is_user_error_event(event: &Event<'_>) -> bool {
    event_matches_text(event, is_user_error_text)
}

pub fn is_ignored_error_event(event: &Event<'_>) -> bool {
    is_webview_console_logger(event.logger.as_deref())
        || event_matches_text(event, is_ignored_error_text)
}

pub fn should_drop_sentry_event(event: &Event<'_>) -> bool {
    is_user_error_event(event) || is_ignored_error_event(event)
}

pub fn drop_user_error_event(event: Event<'static>) -> Option<Event<'static>> {
    (!is_user_error_event(&event)).then_some(event)
}

fn is_safe_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.:/-".contains(&byte))
}

/// Keeps demangled Rust names such as `<T as Trait>::poll` and `run::{{closure}}`, which carry no
/// runtime data, but nothing that could hold a path.
fn is_safe_frame_symbol(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_:.$<>-[]{}(),&*'#! ".contains(&byte))
}

fn path_parts(path: &str) -> Vec<&str> {
    path.split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .collect()
}

/// Cargo's home on the build machine, where it unpacks dependency sources.
fn cargo_home() -> Vec<&'static str> {
    match (option_env!("CARGO_HOME"), option_env!("HOME")) {
        (Some(cargo_home), _) => path_parts(cargo_home),
        (None, Some(home)) => path_parts(home).into_iter().chain([".cargo"]).collect(),
        (None, None) => Vec::new(),
    }
}

fn strip_root<'a>(parts: &'a [&'a str], root: &[&'a str]) -> Option<&'a [&'a str]> {
    if root.is_empty() {
        return None;
    }
    parts.strip_prefix(root)
}

/// A frame path's parts below a build-time root whose layout is known: this workspace
/// (`apps/api/src/main.rs`), Cargo's registry (`<cargo home>/registry/src/<index>/tokio-1.47.1/...`
/// keeps `tokio-1.47.1/...`) or its git checkouts (`<repo>-<hash>/<rev>/...`).
fn below_build_root<'a>(parts: &'a [&'a str]) -> Option<&'a [&'a str]> {
    // This crate is built from `<workspace>/crates/user-error`.
    let workspace = path_parts(env!("CARGO_MANIFEST_DIR"));
    let workspace = &workspace[..workspace.len().saturating_sub(2)];
    let relative = match strip_root(parts, &cargo_home()) {
        Some(["registry", "src", _index, dependency @ ..]) => Some(dependency),
        Some(["git", "checkouts", dependency @ ..]) => Some(dependency),
        Some(_) => None,
        None => strip_root(parts, workspace),
    };
    relative.filter(|relative| !relative.is_empty() && !relative.contains(&".."))
}

/// A frame's source file below a build-time root (see `below_build_root`). Any other path keeps
/// only its file name, never a directory the build machine chose.
fn source_file(path: &str) -> Option<String> {
    let parts = path_parts(path);
    let relative = match below_build_root(&parts) {
        Some(relative) => relative.join("/"),
        None => parts.last()?.to_string(),
    };
    is_safe_identifier(&relative).then_some(relative)
}

/// A frame's source file only when it is below a build-time root, without `source_file`'s
/// file-name fallback, for callers that must not send a name from an unknown path.
pub fn build_source_file(path: &str) -> Option<String> {
    let parts = path_parts(path);
    let relative = below_build_root(&parts)?.join("/");
    is_safe_identifier(&relative).then_some(relative)
}

/// Only a signed-in account's UUID, which is also its PostHog distinct id, identifies a user.
fn account_user(user: Option<sentry::User>) -> Option<sentry::User> {
    let id = user?
        .id
        .filter(|id| sentry::types::Uuid::parse_str(id).is_ok())?;
    Some(sentry::User {
        id: Some(id),
        ..Default::default()
    })
}

fn sanitize_stacktrace(stacktrace: &mut sentry::protocol::Stacktrace) {
    stacktrace.registers.clear();
    for frame in &mut stacktrace.frames {
        frame.function = frame
            .function
            .take()
            .filter(|value| is_safe_frame_symbol(value));
        frame.filename = frame
            .abs_path
            .take()
            .or(frame.filename.take())
            .and_then(|path| source_file(&path))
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

fn is_safe_route(value: &str) -> bool {
    value.starts_with('/')
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.:/-{}*".contains(&byte))
}

/// A field of the tracing event, or of its enclosing span as `span:field`.
fn tracing_field(event: &Event<'_>, key: &str) -> Option<String> {
    let Some(Context::Other(fields)) = event.contexts.get("Rust Tracing Fields") else {
        return None;
    };
    match fields.get(key)? {
        Value::String(value) => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

pub fn sanitize_sentry_event(mut event: Event<'static>) -> Option<Event<'static>> {
    if should_drop_sentry_event(&event) {
        return None;
    }

    let operation = event
        .message
        .as_deref()
        .filter(|value| is_safe_identifier(value))
        .map(str::to_owned);
    // The event's own field wins over the one recorded on the request span.
    let first_field = |keys: &[&str], is_safe: fn(&str) -> bool| {
        keys.iter()
            .find_map(|key| tracing_field(&event, key).filter(|value| is_safe(value)))
    };
    let cause_tags = [
        (
            "error.type",
            first_field(
                &["error.type", "http_request:error.type"],
                is_safe_identifier,
            ),
        ),
        (
            "http.response.status_code",
            first_field(
                &[
                    "http.response.status_code",
                    "http_request:http.response.status_code",
                ],
                is_safe_identifier,
            ),
        ),
        (
            "http.route",
            first_field(&["http_request:http.route"], is_safe_route),
        ),
    ];
    event.user = account_user(event.user.take());
    event.request = None;
    event.contexts.clear();
    event.breadcrumbs = Default::default();
    event.extra.clear();
    event.message = None;
    event.logentry = None;
    event.transaction = None;
    event.culprit = None;
    event.fingerprint = Default::default();
    event.tags.retain(|key, value| {
        if key == "serving_revision" {
            return value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit());
        }
        matches!(
            key.as_str(),
            "anarlog.error.stage"
                | "anarlog.honeycomb.span_id"
                | "anarlog.honeycomb.trace_id"
                | "anarlog.operation"
                | "anarlog.surface"
                | "error.code"
                | "error.type"
                | "http.response.status_code"
                | "service.name"
                | "service.namespace"
        ) && is_safe_identifier(value)
    });
    for (tag, value) in cause_tags {
        if let Some(value) = value {
            event.tags.insert(tag.to_string(), value);
        }
    }

    if let Some(stacktrace) = &mut event.stacktrace {
        sanitize_stacktrace(stacktrace);
    }
    for exception in &mut event.exception {
        if !is_safe_identifier(&exception.ty) {
            exception.ty = "Error".to_string();
        }
        exception.value = Some(format!("{} captured", exception.ty));
        exception.module = None;
        if let Some(stacktrace) = &mut exception.stacktrace {
            sanitize_stacktrace(stacktrace);
        }
        if let Some(stacktrace) = &mut exception.raw_stacktrace {
            sanitize_stacktrace(stacktrace);
        }
        if let Some(mechanism) = &mut exception.mechanism {
            mechanism.description = None;
            mechanism.help_link = None;
            mechanism.data.clear();
        }
    }
    for thread in &mut event.threads {
        thread.id = None;
        thread.name = None;
        if let Some(stacktrace) = &mut thread.stacktrace {
            sanitize_stacktrace(stacktrace);
        }
        if let Some(stacktrace) = &mut thread.raw_stacktrace {
            sanitize_stacktrace(stacktrace);
        }
    }

    if event.exception.is_empty() && event.stacktrace.is_none() {
        let grouping_key = operation.unwrap_or_else(|| "server_error".to_string());
        event.message = Some(grouping_key.clone());
        event
            .tags
            .insert("anarlog.operation".to_string(), grouping_key.clone());
        let mut fingerprint = vec!["server_error".to_string(), grouping_key];
        fingerprint.extend(
            ["error.type", "http.route"]
                .into_iter()
                .filter_map(|tag| event.tags.get(tag).cloned()),
        );
        event.fingerprint = fingerprint
            .into_iter()
            .map(Into::into)
            .collect::<Vec<_>>()
            .into();
    }

    Some(event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sentry::protocol::{Breadcrumb, Exception, Frame, LogEntry, Stacktrace};

    const ANTHROPIC_CREDIT_ERROR: &str = "Your credit balance is too low to access the Anthropic API. Please go to Plans & Billing to upgrade or purchase credits.";

    #[test]
    fn detects_billing_and_credential_failures() {
        assert!(is_user_error_text(ANTHROPIC_CREDIT_ERROR));
        assert!(is_user_error_text(
            "{\"code\":\"insufficient_quota\",\"type\":\"invalid_request_error\"}"
        ));
        assert!(is_user_error_text("API key is invalid"));
        assert!(is_user_error_text("Invalid APIKEY"));
        assert!(!is_user_error_text("failed to open database"));
    }

    #[test]
    fn drops_events_carrying_user_error_details() {
        let from_message = Event {
            message: Some(ANTHROPIC_CREDIT_ERROR.to_string()),
            ..Default::default()
        };
        let from_logentry = Event {
            logentry: Some(LogEntry {
                message: "chat_completion_failed: {}".to_string(),
                params: vec![Value::String(ANTHROPIC_CREDIT_ERROR.to_string())],
            }),
            ..Default::default()
        };
        let from_exception = Event {
            exception: vec![Exception {
                ty: "ProviderError".to_string(),
                value: Some(ANTHROPIC_CREDIT_ERROR.to_string()),
                ..Default::default()
            }]
            .into(),
            ..Default::default()
        };
        let from_extra = Event {
            extra: [(
                "error.message".to_string(),
                Value::String(ANTHROPIC_CREDIT_ERROR.into()),
            )]
            .into_iter()
            .collect(),
            ..Default::default()
        };

        for event in [from_message, from_logentry, from_exception, from_extra] {
            assert!(drop_user_error_event(event).is_none());
        }
    }

    #[test]
    fn keeps_events_whose_only_match_is_an_earlier_breadcrumb() {
        let event = Event {
            message: Some("database_migration_failed".to_string()),
            breadcrumbs: vec![Breadcrumb {
                message: Some(ANTHROPIC_CREDIT_ERROR.to_string()),
                ..Default::default()
            }]
            .into(),
            ..Default::default()
        };

        assert!(drop_user_error_event(event).is_some());
    }

    #[test]
    fn keeps_unrelated_events() {
        let event = Event {
            message: Some("database_migration_failed".to_string()),
            ..Default::default()
        };

        assert!(drop_user_error_event(event).is_some());
    }

    #[test]
    fn sanitizer_keeps_function_names_and_only_crate_relative_stack_files() {
        let workspace_file = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap()
            .join("apps/api/src/routes/sync/push.rs");
        let cargo_file = |path: &str| format!("/{}/{path}", cargo_home().join("/"));
        let frame = |function: &str, filename: &str, abs_path: &str| Frame {
            function: Some(function.to_string()),
            filename: Some(filename.to_string()),
            abs_path: Some(abs_path.to_string()),
            module: Some("private.module".to_string()),
            ..Default::default()
        };
        let event = Event {
            exception: vec![Exception {
                ty: "IoError".to_string(),
                stacktrace: Some(Stacktrace {
                    frames: vec![
                        frame(
                            "private@example.com",
                            "private@example.com.rs",
                            "/Users/alice/private.rs",
                        ),
                        frame(
                            "api::routes::sync::push::{{closure}}",
                            "push.rs",
                            workspace_file.to_str().unwrap(),
                        ),
                        frame(
                            "<tokio::runtime::task::Task<T> as core::future::future::Future>::poll",
                            "mod.rs",
                            &cargo_file("registry/src/index.crates.io-1949cf8c6b5b557f/tokio-1.47.1/src/runtime/task/mod.rs"),
                        ),
                        frame(
                            "gpui::app::App::update",
                            "app.rs",
                            &cargo_file("git/checkouts/zed-a1b2c3d4e5f60718/f00dfee/crates/gpui/src/app.rs"),
                        ),
                        frame("ffi_call", "ffi.c", "/srv/git/checkouts/alice/side-project/ffi.c"),
                        frame("ffi_call", "ffi.c", "/srv/registry/src/owners/alice/private/ffi.c"),
                        frame(
                            "build_script_build::main",
                            "build.rs",
                            "C:\\src\\anarlog\\apps\\api\\build.rs",
                        ),
                        frame(
                            "build_script_build::main",
                            "build.rs",
                            "/Users/alice/src/anarlog/apps/api/build.rs",
                        ),
                    ],
                    ..Default::default()
                }),
                ..Default::default()
            }]
            .into(),
            ..Default::default()
        };

        let event = sanitize_sentry_event(event).unwrap();
        let frames = &event.exception[0].stacktrace.as_ref().unwrap().frames;
        assert_eq!(
            frames
                .iter()
                .map(|frame| (
                    frame.function.as_deref(),
                    frame.filename.as_deref(),
                    frame.abs_path.as_deref(),
                    frame.module.as_deref()
                ))
                .collect::<Vec<_>>(),
            [
                (None, Some("private.rs"), None, None),
                (
                    Some("api::routes::sync::push::{{closure}}"),
                    Some("apps/api/src/routes/sync/push.rs"),
                    None,
                    None
                ),
                (
                    Some("<tokio::runtime::task::Task<T> as core::future::future::Future>::poll"),
                    Some("tokio-1.47.1/src/runtime/task/mod.rs"),
                    None,
                    None
                ),
                (
                    Some("gpui::app::App::update"),
                    Some("zed-a1b2c3d4e5f60718/f00dfee/crates/gpui/src/app.rs"),
                    None,
                    None
                ),
                (Some("ffi_call"), Some("ffi.c"), None, None),
                (Some("ffi_call"), Some("ffi.c"), None, None),
                (
                    Some("build_script_build::main"),
                    Some("build.rs"),
                    None,
                    None
                ),
                (
                    Some("build_script_build::main"),
                    Some("build.rs"),
                    None,
                    None
                ),
            ]
        );
    }

    #[test]
    fn drops_archived_operational_noise_and_webview_console() {
        let from_message = Event {
            message: Some(
                r#"[String("[runBatch] error handling batch response"), Object {}]"#.to_string(),
            ),
            logger: Some("tauri_plugin_tracing::ext".to_string()),
            ..Default::default()
        };
        let from_repair = Event {
            message: Some("[listener] post-stop transcript repair failed".to_string()),
            ..Default::default()
        };
        let from_batch = Event {
            message: Some("batch transcription failed".to_string()),
            ..Default::default()
        };

        for event in [from_message, from_repair, from_batch] {
            assert!(should_drop_sentry_event(&event));
        }
    }

    #[test]
    fn ignored_noise_does_not_change_user_error_drop() {
        let event = Event {
            message: Some("batch transcription failed".to_string()),
            ..Default::default()
        };

        assert!(drop_user_error_event(event).is_some());
    }

    #[test]
    fn sanitizer_keeps_only_the_account_id_of_a_signed_in_user() {
        let account = "6f9619ff-8b86-4d01-b42d-00cf4fc964ff";
        let event = Event {
            message: Some("database_write_failed".to_string()),
            user: Some(sentry::User {
                id: Some(account.to_string()),
                email: Some("patient@example.com".to_string()),
                ip_address: Some("203.0.113.7".parse().unwrap()),
                username: Some("patient".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let sanitized = sanitize_sentry_event(event).unwrap();
        assert_eq!(
            sanitized.user,
            Some(sentry::User {
                id: Some(account.to_string()),
                ..Default::default()
            })
        );
    }

    #[test]
    fn sanitizer_removes_identity_and_free_text_but_keeps_safe_diagnostics() {
        let event = Event {
            message: Some("patient@example.com".to_string()),
            user: Some(sentry::User {
                id: Some("user-1".to_string()),
                email: Some("patient@example.com".to_string()),
                ..Default::default()
            }),
            tags: [
                ("error.type".to_string(), "database_error".to_string()),
                (
                    "serving_revision".to_string(),
                    "2a8459e98f5d91537adc10550449c3e4454008e6".to_string(),
                ),
                ("enduser.id".to_string(), "user-1".to_string()),
            ]
            .into_iter()
            .collect(),
            exception: vec![Exception {
                ty: "DatabaseError".to_string(),
                value: Some("patient@example.com".to_string()),
                ..Default::default()
            }]
            .into(),
            ..Default::default()
        };

        let sanitized = sanitize_sentry_event(event).unwrap();
        assert!(sanitized.user.is_none());
        assert!(sanitized.message.is_none());
        assert_eq!(sanitized.tags.get("error.type").unwrap(), "database_error");
        assert_eq!(
            sanitized.tags.get("serving_revision").unwrap(),
            "2a8459e98f5d91537adc10550449c3e4454008e6"
        );
        assert!(!sanitized.tags.contains_key("enduser.id"));
        assert_eq!(
            sanitized.exception[0].value.as_deref(),
            Some("DatabaseError captured")
        );
    }

    #[test]
    fn sanitizer_keeps_safe_grouping_for_stackless_events() {
        let event = Event {
            message: Some("database_write_failed".to_string()),
            ..Default::default()
        };

        let sanitized = sanitize_sentry_event(event).unwrap();
        assert_eq!(sanitized.message.as_deref(), Some("database_write_failed"));
        assert_eq!(
            sanitized.tags.get("anarlog.operation").map(String::as_str),
            Some("database_write_failed")
        );
        assert_eq!(
            sanitized
                .fingerprint
                .iter()
                .map(|value| value.as_ref())
                .collect::<Vec<_>>(),
            vec!["server_error", "database_write_failed"]
        );
    }

    #[test]
    fn sanitizer_groups_stackless_events_by_error_type_and_route() {
        let fields = [
            ("error.type", Value::from("e2ee_witness_unavailable")),
            ("http_request:error.type", Value::from("502")),
            (
                "http_request:http.route",
                Value::from("/sync/e2ee/witness/{user}"),
            ),
            ("http_request:http.response.status_code", Value::from(502)),
            ("http_request:enduser.id", Value::from("user-1")),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect();
        let event = Event {
            message: Some("api_error_response".to_string()),
            contexts: [("Rust Tracing Fields".to_string(), Context::Other(fields))]
                .into_iter()
                .collect(),
            ..Default::default()
        };

        let sanitized = sanitize_sentry_event(event).unwrap();
        assert!(sanitized.contexts.is_empty());
        assert_eq!(
            sanitized.tags,
            [
                ("anarlog.operation", "api_error_response"),
                ("error.type", "e2ee_witness_unavailable"),
                ("http.response.status_code", "502"),
                ("http.route", "/sync/e2ee/witness/{user}"),
            ]
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
        );
        assert_eq!(
            sanitized
                .fingerprint
                .iter()
                .map(|value| value.as_ref())
                .collect::<Vec<_>>(),
            vec![
                "server_error",
                "api_error_response",
                "e2ee_witness_unavailable",
                "/sync/e2ee/witness/{user}"
            ]
        );
    }
}
