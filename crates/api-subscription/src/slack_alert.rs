use std::time::Duration;

const SLACK_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub(crate) struct SlackAlerts {
    http_client: reqwest::Client,
    webhook_url: Option<String>,
}

impl SlackAlerts {
    pub(crate) fn new(webhook_url: Option<String>) -> Self {
        Self {
            http_client: reqwest::Client::new(),
            webhook_url,
        }
    }

    pub(crate) fn is_enabled(&self) -> bool {
        self.webhook_url.is_some()
    }

    pub(crate) async fn post_account_event(&self, account: &str, event: &str) {
        let Some(webhook_url) = &self.webhook_url else {
            return;
        };
        let text = format!("{} {event}", escape_slack_text(account));
        let result = self
            .http_client
            .post(webhook_url)
            .timeout(SLACK_TIMEOUT)
            .json(&serde_json::json!({ "text": text }))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status);
        if let Err(error) = result {
            tracing::warn!(error = %error.without_url(), "account_deletion_alert_failed");
        }
    }
}

fn escape_slack_text(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
