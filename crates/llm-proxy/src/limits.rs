use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::model::{EU_GEMINI_HYDROGEN, MODEL_LATEST_SONNET};
use crate::types::ChatCompletionRequest;

pub const MAX_OUTPUT_TOKENS: u32 = 32_000;

pub const MAX_CONCURRENT_COMPLETIONS: usize = 8;

const FORWARDED_FIELDS: &[&str] = &[
    "frequency_penalty",
    "parallel_tool_calls",
    "presence_penalty",
    "response_format",
    "seed",
    "stop",
    "stream_options",
    "top_p",
];

const TRIAL_MODELS: &[&str] = &[
    MODEL_LATEST_SONNET,
    "~anthropic/claude-haiku-latest",
    "~openai/gpt-sol-latest",
    "~openai/gpt-terra-latest",
    "~openai/gpt-luna-latest",
    "~google/gemini-flash-latest",
    "~google/gemini-hydrogen-latest",
    "~x-ai/grok-latest",
    "~moonshotai/kimi-latest",
    "~moonshotai/kimi-pro-latest",
    "~deepseek/deepseek-pro-latest",
    "~deepseek/deepseek-flash-latest",
    "~z-ai/glm-latest",
    "~z-ai/glm-flash-latest",
    EU_GEMINI_HYDROGEN,
];

const LEDGER_TIMEOUT: Duration = Duration::from_secs(2);

const FALLBACK_INPUT_USD_PER_TOKEN: f64 = 8.0 / 1_000_000.0;
const FALLBACK_OUTPUT_USD_PER_TOKEN: f64 = 40.0 / 1_000_000.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmPlan {
    Free,
    Trial,
    Paid,
}

impl LlmPlan {
    pub fn daily_budget_usd(self) -> f64 {
        match self {
            Self::Free => 2.0,
            Self::Trial => 10.0,
            Self::Paid => 50.0,
        }
    }

    pub fn allows_model(self, model: &str) -> bool {
        match self {
            Self::Free => false,
            Self::Trial => TRIAL_MODELS.contains(&model),
            Self::Paid => true,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LlmAccount {
    pub user_id: String,
    pub plan: LlmPlan,
}

pub(crate) fn restrict_request(request: &mut ChatCompletionRequest, plan: LlmPlan) {
    request
        .extra
        .retain(|field, _| FORWARDED_FIELDS.contains(&field.as_str()));
    request.max_tokens = Some(
        request
            .max_tokens
            .map_or(MAX_OUTPUT_TOKENS, |tokens| tokens.min(MAX_OUTPUT_TOKENS)),
    );
    if request
        .model
        .as_deref()
        .is_some_and(|model| !plan.allows_model(model))
    {
        request.model = None;
    }
}

pub(crate) fn fallback_cost_usd(input_tokens: u32, output_tokens: u32) -> f64 {
    f64::from(input_tokens) * FALLBACK_INPUT_USD_PER_TOKEN
        + f64::from(output_tokens) * FALLBACK_OUTPUT_USD_PER_TOKEN
}

pub(crate) fn seconds_until_budget_reset() -> u64 {
    const DAY_SECS: u64 = 24 * 60 * 60;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    DAY_SECS - now % DAY_SECS
}

#[derive(Clone)]
pub struct SpendLedger {
    client: reqwest::Client,
    supabase_url: String,
    service_role_key: String,
    running: Arc<Mutex<HashMap<String, usize>>>,
}

impl SpendLedger {
    pub fn new(supabase_url: impl Into<String>, service_role_key: impl Into<String>) -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(LEDGER_TIMEOUT)
                .build()
                .expect("valid ledger client"),
            supabase_url: supabase_url.into().trim_end_matches('/').to_string(),
            service_role_key: service_role_key.into(),
            running: Arc::default(),
        }
    }

    pub(crate) fn start(&self, user_id: &str) -> Option<MeteredCompletion> {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        let count = running.entry(user_id.to_string()).or_default();
        if *count >= MAX_CONCURRENT_COMPLETIONS {
            return None;
        }
        *count += 1;
        Some(MeteredCompletion {
            running: self.running.clone(),
            user_id: user_id.to_string(),
        })
    }

    pub(crate) async fn spent_today_usd(&self, user_id: &str) -> Result<f64, reqwest::Error> {
        self.rpc(
            "get_llm_spend_today",
            serde_json::json!({ "p_user_id": user_id }),
        )
        .await?
        .json()
        .await
    }

    pub(crate) async fn record(&self, user_id: &str, cost_usd: f64) -> Result<(), reqwest::Error> {
        self.rpc(
            "record_llm_spend",
            serde_json::json!({ "p_user_id": user_id, "p_cost_usd": cost_usd }),
        )
        .await
        .map(drop)
    }

    async fn rpc(
        &self,
        function: &str,
        body: serde_json::Value,
    ) -> Result<reqwest::Response, reqwest::Error> {
        self.client
            .post(format!("{}/rest/v1/rpc/{function}", self.supabase_url))
            .header("apikey", &self.service_role_key)
            .bearer_auth(&self.service_role_key)
            .json(&body)
            .send()
            .await?
            .error_for_status()
    }
}

pub(crate) struct MeteredCompletion {
    running: Arc<Mutex<HashMap<String, usize>>>,
    pub(crate) user_id: String,
}

impl Drop for MeteredCompletion {
    fn drop(&mut self) {
        let mut running = self.running.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = running.get_mut(&self.user_id) {
            *count -= 1;
            if *count == 0 {
                running.remove(&self.user_id);
            }
        }
    }
}
