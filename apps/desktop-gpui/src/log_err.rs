/// Logs a failed `Result` at `ERROR` where it's called and evaluates to its value as an
/// `Option`. Sentry groups tracing events by the line that emitted them, so each call site is its
/// own issue. GPUI's `log_err` and `detach_and_log_err` go through the `log` bridge, which
/// carries no location, so every failure they report lands in one issue.
#[macro_export]
macro_rules! log_err {
    ($result:expr $(,)?) => {
        match $result {
            Ok(value) => Some(value),
            Err(error) => {
                ::tracing::error!(%error);
                None
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use tracing_subscriber::layer::SubscriberExt as _;

    use crate::telemetry;

    #[test]
    fn each_log_err_call_site_is_its_own_sentry_issue() {
        let _consent = telemetry::consent_test_guard();
        telemetry::set_crash_reporting_enabled(true);
        let mut values = Vec::new();
        let captured = telemetry::capture_sanitized(|| {
            tracing::subscriber::with_default(
                tracing_subscriber::registry().with(telemetry::sentry_tracing_layer()),
                || {
                    values.push(crate::log_err!(Err::<u8, _>("the stop failed")));
                    values.push(crate::log_err!(Err::<u8, _>("the stop failed")));
                    values.push(crate::log_err!(Ok::<u8, &str>(7)));
                },
            );
        });
        telemetry::set_crash_reporting_enabled(false);

        assert_eq!(values, [None, None, Some(7)]);
        let fingerprints = telemetry::fingerprints(&captured);
        assert_eq!(fingerprints.len(), 2);
        assert!(fingerprints[0][0].starts_with("desktop_gpui::log_err::tests:"));
        assert_ne!(
            fingerprints[0][0], fingerprints[1][0],
            "the same error from two lines is two issues"
        );
    }
}
