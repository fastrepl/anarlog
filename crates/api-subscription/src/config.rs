use std::sync::Arc;

use anlg_analytics::AnalyticsClient;

use crate::StripeEnv;
use anlg_api_env::{LoopsEnv, SupabaseEnv};

#[derive(Clone)]
pub struct SubscriptionConfig {
    pub supabase: SupabaseEnv,
    pub stripe: StripeEnv,
    pub loops: LoopsEnv,
    pub analytics: Option<Arc<AnalyticsClient>>,
    pub durable_cleanup_enabled: bool,
    pub slack_alert_webhook_url: Option<String>,
}

impl SubscriptionConfig {
    pub fn new(supabase: &SupabaseEnv, stripe: &StripeEnv, loops: &LoopsEnv) -> Self {
        Self {
            supabase: supabase.clone(),
            stripe: stripe.clone(),
            loops: loops.clone(),
            analytics: None,
            durable_cleanup_enabled: false,
            slack_alert_webhook_url: None,
        }
    }

    pub fn with_analytics(mut self, analytics: Arc<AnalyticsClient>) -> Self {
        self.analytics = Some(analytics);
        self
    }

    pub fn with_durable_cleanup_enabled(mut self, enabled: bool) -> Self {
        self.durable_cleanup_enabled = enabled;
        self
    }

    pub fn with_slack_alert_webhook_url(mut self, webhook_url: Option<String>) -> Self {
        self.slack_alert_webhook_url = webhook_url;
        self
    }
}
