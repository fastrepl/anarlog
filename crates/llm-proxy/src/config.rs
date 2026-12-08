use std::sync::Arc;
use std::time::Duration;

use crate::analytics::AnalyticsReporter;
use crate::env::ApiKey;
use crate::limits::SpendLedger;
use crate::model::{
    ANARLOG_MODELS, ModelContext, ModelResolver, SelectableModel, StaticModelResolver,
    anarlog_eu_models,
};
use crate::provider::{OPENROUTER_EU_URL, OpenRouterProvider, Provider};

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const DEFAULT_NUM_RETRIES: usize = 1;
const DEFAULT_MAX_DELAY_SECS: u64 = 2;

#[derive(Clone)]
pub struct RetryConfig {
    pub num_retries: usize,
    pub max_delay_secs: u64,
}

impl Default for RetryConfig {
    fn default() -> Self {
        Self {
            num_retries: DEFAULT_NUM_RETRIES,
            max_delay_secs: DEFAULT_MAX_DELAY_SECS,
        }
    }
}

#[derive(Clone)]
pub struct LlmProxyConfig {
    pub api_key: String,
    pub timeout: Duration,
    resolver: Arc<dyn ModelResolver>,
    pub(crate) models: Vec<SelectableModel>,
    pub analytics: Option<Arc<dyn AnalyticsReporter>>,
    pub spend_ledger: Option<SpendLedger>,
    pub provider: Arc<dyn Provider>,
    pub retry_config: RetryConfig,
}

impl LlmProxyConfig {
    pub fn new(api_key: impl Into<ApiKey>) -> Self {
        Self {
            api_key: api_key.into().0,
            timeout: Duration::from_millis(DEFAULT_TIMEOUT_MS),
            resolver: Arc::new(StaticModelResolver::default()),
            models: ANARLOG_MODELS.to_vec(),
            analytics: None,
            spend_ledger: None,
            provider: Arc::new(OpenRouterProvider::default()),
            retry_config: RetryConfig::default(),
        }
    }

    pub fn resolve(&self, ctx: &ModelContext) -> Vec<String> {
        self.resolver.resolve(ctx)
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_model_resolver(mut self, resolver: Arc<dyn ModelResolver>) -> Self {
        self.resolver = resolver;
        self
    }

    pub fn with_analytics(mut self, reporter: Arc<dyn AnalyticsReporter>) -> Self {
        self.analytics = Some(reporter);
        self
    }

    pub fn with_spend_ledger(mut self, ledger: SpendLedger) -> Self {
        self.spend_ledger = Some(ledger);
        self
    }

    pub fn with_provider(mut self, provider: Arc<dyn Provider>) -> Self {
        self.provider = provider;
        self
    }

    /// Sends requests to OpenRouter's EU host, which routes only to EU endpoints, and offers
    /// only models that have one.
    pub fn with_eu_residency(mut self) -> Self {
        self.provider = Arc::new(OpenRouterProvider::new(OPENROUTER_EU_URL));
        self.resolver = Arc::new(StaticModelResolver::eu());
        self.models = anarlog_eu_models();
        self
    }

    pub fn with_retry_config(mut self, retry_config: RetryConfig) -> Self {
        self.retry_config = retry_config;
        self
    }
}
