use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    time::{Duration, SystemTime},
};

use anlg_http::ANARLOG_USER_AGENT;
use desktop_runtime::{CancellationToken, Result, ServiceError};
use futures::{
    StreamExt,
    future::BoxFuture,
    stream::{self, BoxStream},
};
use serde_json::{Value, json};

use super::{
    ai::{
        Message, Part, ProviderAdapter, ProviderEvent, ProviderResolver, Request, Role, Structured,
    },
    config::{Connection, Preferences, ProviderKind, ProviderServices, preferences},
    model::{MAX_TEXT, failure},
};

const CLOUD_TIMEOUT: Duration = Duration::from_secs(60);
const LOCAL_TIMEOUT: Duration = Duration::from_secs(300);
const PLAN_ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RETRIES: u32 = 4;
const FIRST_RETRY_DELAY: Duration = Duration::from_secs(2);
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

pub(crate) fn is_local_provider(provider: &str, base_url: &str) -> bool {
    matches!(
        provider,
        "ollama" | "lmstudio" | "apple_foundation" | "unsloth" | "local"
    ) || reqwest::Url::parse(base_url.trim())
        .is_ok_and(|url| crate::product::providers::is_private_network_url(&url))
}

fn request_timeout(provider: &str, base_url: &str) -> Duration {
    if is_local_provider(provider, base_url) {
        LOCAL_TIMEOUT
    } else {
        CLOUD_TIMEOUT
    }
}

fn backoff(retries: u32) -> Duration {
    FIRST_RETRY_DELAY * 2u32.pow(retries)
}

fn retry_delay(
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
    retries: u32,
) -> Option<Duration> {
    if !matches!(status.as_u16(), 408 | 409 | 429 | 500..=599) {
        return None;
    }
    let header = |name| headers.get(name).and_then(|value| value.to_str().ok());
    let requested = header("retry-after-ms")
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_millis)
        .or_else(|| {
            let value = header("retry-after")?.trim();
            value
                .parse::<u64>()
                .map(Duration::from_secs)
                .ok()
                .or_else(|| {
                    let at = httpdate::parse_http_date(value).ok()?;
                    Some(at.duration_since(SystemTime::now()).unwrap_or_default())
                })
        });
    match requested {
        Some(wait) if wait > MAX_RETRY_AFTER => None,
        Some(wait) => Some(wait),
        None => Some(backoff(retries)),
    }
}

fn retryable_send_error(error: &reqwest::Error) -> bool {
    if error.is_timeout() {
        return false;
    }
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            return matches!(
                io.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
            );
        }
        source = cause.source();
    }
    false
}

#[derive(Clone, Copy)]
enum Protocol {
    OpenAi,
    Responses,
    Anthropic,
    Google,
}

pub struct HttpProvider {
    client: reqwest::Client,
    connection: Connection,
    protocol: Protocol,
    timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Destination {
    pub provider: String,
    pub model: String,
    pub base_url: String,
}

impl Destination {
    pub fn custom_host(&self) -> Option<String> {
        if self.provider == "anarlog"
            || default_base(&self.provider).as_ref() == Some(&self.base_url)
        {
            return None;
        }
        let url = reqwest::Url::parse(&self.base_url).ok()?;
        let host = url.host_str()?;
        Some(match url.port() {
            Some(port) => format!("{host}:{port}"),
            None => host.into(),
        })
    }

    pub fn is_local(&self) -> bool {
        is_local_provider(&self.provider, &self.base_url)
    }
}

impl ProviderServices {
    pub fn ai_resolver(&self) -> ProviderResolver {
        let services = self.clone();
        Arc::new(move |_| {
            let services = services.clone();
            Box::pin(async move {
                let settings = preferences(&services.runtime).await?;
                services.adapter(&settings).await
            })
        })
    }

    pub async fn destination(&self) -> Result<Option<Destination>> {
        Ok(self.destination_in(&preferences(&self.runtime).await?))
    }

    pub async fn adapter_for(&self, expected: &Destination) -> Result<Arc<dyn ProviderAdapter>> {
        let settings = preferences(&self.runtime).await?;
        if self.destination_in(&settings).as_ref() != Some(expected) {
            return Err(ServiceError::Conflict);
        }
        self.adapter(&settings).await
    }

    fn destination_in(&self, settings: &Preferences) -> Option<Destination> {
        let mut provider = settings.text("current_llm_provider");
        let model = settings.text("current_llm_model");
        if settings.value("intelligence_disabled") == &Value::Bool(true)
            || provider.is_empty()
            || model.is_empty()
        {
            return None;
        }
        let kind = super::litellm::connection_kind(ProviderKind::Llm, &provider);
        let base_url = match provider.as_str() {
            "anarlog" | "hyprnote" => {
                provider = "anarlog".into();
                self.api_url.clone()
            }
            super::openrouter::PROVIDER => super::openrouter::base(
                ProviderKind::Llm,
                settings.provider(ProviderKind::Llm, &provider),
                settings.provider(ProviderKind::Stt, &provider),
            ),
            _ => settings.provider(kind, &provider)["base_url"]
                .as_str()
                .map(str::trim)
                .filter(|base| !base.is_empty())
                .map(str::to_owned)
                .or_else(|| default_base(&provider))
                .unwrap_or_default(),
        };
        Some(Destination {
            provider,
            model,
            base_url,
        })
    }

    async fn adapter(&self, settings: &Preferences) -> Result<Arc<dyn ProviderAdapter>> {
        if settings.text("current_llm_provider") == "apple_foundation" {
            return Ok(Arc::new(super::foundation::FoundationModel));
        }
        if settings.text("current_llm_provider") == super::antigravity::PROVIDER {
            let model = super::antigravity::resolve(self.antigravity.as_ref(), settings).await?;
            return Ok(Arc::new(model));
        }
        let mut connection = self.connection(settings, ProviderKind::Llm, false).await?;
        connection.api_key =
            super::subscription::resolve(self, &connection.provider, connection.api_key).await?;
        Ok(Arc::new(HttpProvider::new(connection)?))
    }
}

impl HttpProvider {
    pub fn new(connection: Connection) -> Result<Self> {
        let protocol = match connection.provider.as_str() {
            "anthropic" | "claude" => Protocol::Anthropic,
            "google_generative_ai" => Protocol::Google,
            "openai" | "chatgpt" | "azure_openai" => Protocol::Responses,
            _ => Protocol::OpenAi,
        };
        let timeout = request_timeout(&connection.provider, &connection.base_url);
        let mut client = reqwest::Client::builder()
            .user_agent(ANARLOG_USER_AGENT)
            .connect_timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none());
        if reqwest::Url::parse(connection.base_url.trim())
            .is_ok_and(|url| url.host_str().is_some_and(anlg_http::is_loopback_host))
        {
            client = client.no_proxy();
        }
        Ok(Self {
            client: client.build().map_err(failure)?,
            connection,
            protocol,
            timeout,
        })
    }

    #[cfg(test)]
    fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl ProviderAdapter for HttpProvider {
    fn stream(
        &self,
        request: Request,
    ) -> BoxFuture<'static, Result<BoxStream<'static, Result<ProviderEvent>>>> {
        let protocol = self.protocol;
        let subscription = super::subscription::parse(&self.connection.api_key);
        let plan = self.connection.provider == "chatgpt"
            && subscription
                .as_ref()
                .is_some_and(super::subscription::chatgpt_plan::is_plan_credential);
        let base = if plan {
            super::subscription::chatgpt_plan::inference_base(&self.connection.base_url)
        } else if self.connection.provider == "chatgpt" && subscription.is_some() {
            super::subscription::chatgpt_codex_url(
                self.connection.base_url.trim().trim_end_matches('/'),
            )
        } else {
            self.connection
                .base_url
                .trim()
                .trim_end_matches('/')
                .to_owned()
        };
        let base = base.trim_end_matches('/');
        let model = &self.connection.model;
        let tools = tool_definitions();
        let key = subscription
            .as_ref()
            .map_or(self.connection.api_key.as_str(), |s| &s.access)
            .trim();
        let systems = request
            .messages
            .iter()
            .filter(|m| m.role == Role::System)
            .flat_map(|m| &m.parts)
            .filter_map(|p| {
                if let Part::Text { text } = p {
                    Some(text.as_str())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        let (url, mut body) = match protocol {
            Protocol::OpenAi => (
                openai_compat_endpoint(&self.connection.base_url, "chat/completions")
                    .unwrap_or_else(|| format!("{base}/chat/completions")),
                json!({
                    "model": model, "stream": true, "messages": openai_messages(&request.messages),
                }),
            ),
            Protocol::Responses => (
                format!("{base}/responses"),
                json!({
                    "model": model, "stream": true, "store": false,
                    "instructions": systems, "input": responses_messages(&request.messages, plan.then_some(PLAN_TOOL_NAMESPACE)),
                }),
            ),
            Protocol::Anthropic => (
                format!("{base}/messages"),
                json!({
                    "model": model, "stream": true, "max_tokens": 8192, "system": systems,
                    "messages": anthropic_messages(&request.messages),
                }),
            ),
            Protocol::Google => (
                format!("{base}/models/{model}:streamGenerateContent?alt=sse"),
                json!({
                    "systemInstruction": {"parts": [{"text": systems}]},
                    "contents": google_messages(&request.messages),
                }),
            ),
        };
        if request.tools_allowed {
            body["tools"] = match protocol {
                Protocol::OpenAi => json!(tools.iter().map(|tool| json!({"type": "function", "function": tool})).collect::<Vec<_>>()),
                Protocol::Responses => {
                    let functions = tools.iter().map(|tool| json!({"type":"function", "name":tool["name"], "description":tool["description"], "parameters":tool["parameters"], "strict":false})).collect::<Vec<_>>();
                    if plan {
                        json!([{"type": "namespace", "name": PLAN_TOOL_NAMESPACE, "description": "Read and update the user's local Anarlog meetings and notes.", "tools": functions}])
                    } else {
                        json!(functions)
                    }
                }
                Protocol::Anthropic => json!(tools.iter().map(|tool| json!({"name": tool["name"], "description": tool["description"], "input_schema": tool["parameters"]})).collect::<Vec<_>>()),
                Protocol::Google => json!([{"functionDeclarations": tools.iter().map(google_schema).collect::<Vec<_>>()}]),
            };
        }
        if let Some(structured) = &request.structured {
            structured_output(protocol, &self.connection.provider, structured, &mut body);
        }
        if self.connection.provider == "claude" && subscription.is_some() {
            body["system"] = if systems.is_empty() {
                json!([{"type":"text","text":super::subscription::CLAUDE_CODE_IDENTITY}])
            } else {
                json!([
                    {"type":"text","text":super::subscription::CLAUDE_CODE_IDENTITY},
                    {"type":"text","text":systems}
                ])
            };
        }
        let mut builder = self.client.post(url).json(&body);
        match protocol {
            Protocol::Anthropic => {
                builder = builder.header("anthropic-version", "2023-06-01");
                builder = if subscription.is_some() {
                    builder.bearer_auth(key).header(
                        "anthropic-beta",
                        "oauth-2025-04-20,interleaved-thinking-2025-05-14",
                    )
                } else {
                    builder.header("x-api-key", key)
                };
            }
            Protocol::Google => {
                builder = builder.header("x-goog-api-key", key);
            }
            Protocol::OpenAi | Protocol::Responses => {
                if !key.is_empty() {
                    builder = builder.bearer_auth(key);
                }
                if matches!(
                    self.connection.provider.as_str(),
                    "azure_ai" | "azure_openai"
                ) {
                    builder = builder.header("api-key", key);
                }
            }
        }
        if self.connection.provider == "chatgpt"
            && !plan
            && let Some(subscription) = subscription.as_ref()
        {
            builder = builder
                .header("originator", "codex_cli_rs")
                .header("OpenAI-Beta", "responses=experimental")
                .header("User-Agent", "codex_cli_rs")
                .header("session_id", uuid::Uuid::new_v4().to_string());
            if let Some(account) = subscription
                .account_id
                .clone()
                .or_else(|| super::subscription::parse_chatgpt_account_id(&subscription.access))
            {
                builder = builder.header("ChatGPT-Account-ID", account);
            }
            if let Some(residency) =
                super::subscription::parse_chatgpt_residency(&subscription.access)
            {
                builder = builder.header("x-openai-internal-codex-residency", residency);
            }
        }
        if self.connection.provider == "github_copilot" {
            builder = builder
                .header("User-Agent", super::subscription::COPILOT_USER_AGENT)
                .header(
                    "Editor-Version",
                    super::subscription::COPILOT_EDITOR_VERSION,
                )
                .header(
                    "Editor-Plugin-Version",
                    super::subscription::COPILOT_PLUGIN_VERSION,
                )
                .header(
                    "Copilot-Integration-Id",
                    super::subscription::COPILOT_INTEGRATION_ID,
                );
        }
        if self.connection.provider == "ollama"
            && let Ok(url) = reqwest::Url::parse(base)
        {
            builder = builder.header("Origin", url.origin().ascii_serialization());
        }
        if self.connection.provider == "anarlog" {
            builder = builder.header(
                "x-char-task",
                if request.tools_allowed {
                    "chat"
                } else {
                    "enhance"
                },
            );
            if let Some((name, value)) = anlg_host::usage_data_header() {
                builder = builder.header(name, value);
            }
        }
        let subscription_provider = subscription
            .is_some()
            .then(|| self.connection.provider.clone());
        let openrouter = self.connection.provider == super::openrouter::PROVIDER;
        let litellm = self.connection.provider == super::litellm::PROVIDER;
        let timeout = self.timeout;
        Box::pin(async move {
            if body.to_string().len() > MAX_TEXT {
                return Err(failure("Provider input exceeds context limit."));
            }
            let mut retries = 0;
            let response = loop {
                let attempt = builder
                    .try_clone()
                    .ok_or_else(|| failure("Provider request can't be repeated."))?;
                let result = tokio::select! {
                    _ = request.cancellation.cancelled() => return Err(ServiceError::Cancelled),
                    result = tokio::time::timeout(timeout, attempt.send()) =>
                        result.map_err(|_| failure("Provider connection timed out."))?,
                };
                let delay = match &result {
                    Ok(response) if plan && response.status().as_u16() == 429 => None,
                    Ok(response) => retry_delay(response.status(), response.headers(), retries),
                    Err(error) if retryable_send_error(error) => Some(backoff(retries)),
                    Err(_) => None,
                };
                match delay {
                    Some(delay) if retries < MAX_RETRIES => {
                        retries += 1;
                        tokio::select! {
                            _ = request.cancellation.cancelled() => return Err(ServiceError::Cancelled),
                            _ = tokio::time::sleep(delay) => {}
                        }
                    }
                    _ => {
                        break result.map_err(|_| {
                            failure(if litellm {
                                super::litellm::UNREACHABLE
                            } else {
                                "Provider connection failed."
                            })
                        })?;
                    }
                }
            };
            if !response.status().is_success() {
                let code = response.status().as_u16();
                if plan {
                    let body = tokio::select! {
                        _ = request.cancellation.cancelled() => return Err(ServiceError::Cancelled),
                        body = tokio::time::timeout(PLAN_ERROR_BODY_TIMEOUT, response.json::<Value>()) => {
                            body.ok().and_then(std::result::Result::ok).unwrap_or_default()
                        }
                    };
                    return Err(super::subscription::chatgpt_plan::request_error(
                        code, &body,
                    ));
                }
                if matches!(code, 401 | 403)
                    && let Some(provider) = subscription_provider.as_deref()
                {
                    return Err(failure(format!(
                        "Provider returned HTTP {code}. Reconnect {} in Settings → Intelligence.",
                        super::subscription::provider_display_name(provider)
                    )));
                }
                if openrouter {
                    return Err(failure(super::openrouter::http_failure(code)));
                }
                if litellm {
                    let error_type = tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        read_error_type(response),
                    )
                    .await
                    .ok()
                    .flatten();
                    return Err(failure(super::litellm::http_failure(
                        code,
                        error_type.as_deref(),
                    )));
                }
                return Err(failure(format!("Provider returned HTTP {code}.")));
            }
            let state = StreamState {
                source: response
                    .bytes_stream()
                    .map(|result| {
                        result
                            .map(|bytes| bytes.to_vec())
                            .map_err(|_| failure("Provider stream interrupted."))
                    })
                    .boxed(),
                decoder: Decoder::new(protocol),
                pending: VecDeque::new(),
                cancellation: request.cancellation,
                timeout,
                ended: false,
            };
            Ok(stream::try_unfold(state, |mut state| async move {
                loop {
                    if state.cancellation.is_cancelled() {
                        return Err(ServiceError::Cancelled);
                    }
                    if let Some(event) = state.pending.pop_front() {
                        return Ok(Some((event, state)));
                    }
                    if state.ended {
                        return Ok(None);
                    }
                    let bytes = tokio::select! {
                        _ = state.cancellation.cancelled() => return Err(ServiceError::Cancelled),
                        result = tokio::time::timeout(state.timeout, state.source.next()) =>
                            result.map_err(|_| failure("Provider stream stalled."))?,
                    };
                    match bytes {
                        Some(bytes) => state.pending.extend(state.decoder.push(&bytes?)?),
                        None => {
                            if !state.decoder.finished {
                                return Err(failure("Provider stream ended before completion."));
                            }
                            state.ended = true;
                        }
                    }
                    if state.decoder.finished {
                        state.ended = true;
                    }
                }
            })
            .boxed())
        })
    }
}

async fn read_error_type(mut response: reqwest::Response) -> Option<String> {
    let mut body = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        if body.len() + chunk.len() > 16 * 1024 {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    super::litellm::error_type(&body)
}

struct StreamState {
    source: BoxStream<'static, Result<Vec<u8>>>,
    decoder: Decoder,
    pending: VecDeque<ProviderEvent>,
    cancellation: CancellationToken,
    timeout: Duration,
    ended: bool,
}

#[derive(Default)]
struct Tool {
    id: String,
    name: String,
    input: String,
}

struct Decoder {
    protocol: Protocol,
    buffer: Vec<u8>,
    tools: BTreeMap<u64, Tool>,
    finished: bool,
}

impl Decoder {
    fn new(protocol: Protocol) -> Self {
        Self {
            protocol,
            buffer: Vec::new(),
            tools: BTreeMap::new(),
            finished: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Result<Vec<ProviderEvent>> {
        if self.buffer.len() + bytes.len() > MAX_TEXT {
            return Err(failure("Provider event exceeds stream limit."));
        }
        self.buffer.extend_from_slice(bytes);
        let mut events = Vec::new();
        loop {
            let boundary = self
                .buffer
                .windows(2)
                .position(|v| v == b"\n\n")
                .map(|p| (p, 2))
                .or_else(|| {
                    self.buffer
                        .windows(4)
                        .position(|v| v == b"\r\n\r\n")
                        .map(|p| (p, 4))
                });
            let Some((end, length)) = boundary else { break };
            let frame: Vec<u8> = self.buffer.drain(..end + length).collect();
            let frame = std::str::from_utf8(&frame)
                .map_err(|_| failure("Invalid UTF-8 provider event."))?;
            let data = frame
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(str::trim_start)
                .collect::<Vec<_>>()
                .join("\n");
            if data.is_empty() {
                continue;
            }
            if data == "[DONE]" {
                self.finish(&mut events)?;
                continue;
            }
            let value: Value =
                serde_json::from_str(&data).map_err(|_| failure("Malformed provider event."))?;
            if value.get("error").is_some_and(|error| !error.is_null()) || value["type"] == "error"
            {
                return Err(failure("Provider reported a stream error."));
            }
            match self.protocol {
                Protocol::OpenAi => {
                    if let Some(choices) = value["choices"].as_array() {
                        for choice in choices {
                            if choice["index"].as_u64().unwrap_or(0) != 0 {
                                continue;
                            }
                            let delta = &choice["delta"];
                            text(&mut events, &delta["content"], false);
                            if !text(&mut events, &delta["reasoning_content"], true) {
                                text(&mut events, &delta["reasoning"], true);
                            }
                            if let Some(tools) = delta["tool_calls"].as_array() {
                                for tool in tools {
                                    let index = tool["index"]
                                        .as_u64()
                                        .ok_or_else(|| failure("Missing tool call index."))?;
                                    let item = self.tools.entry(index).or_default();
                                    append(&mut item.id, &tool["id"]);
                                    append(&mut item.name, &tool["function"]["name"]);
                                    append(&mut item.input, &tool["function"]["arguments"]);
                                }
                            }
                            if choice["finish_reason"] == "content_filter" {
                                return Err(failure(
                                    "Provider stopped before completing its response.",
                                ));
                            }
                        }
                    }
                }
                Protocol::Anthropic => {
                    let index = value["index"].as_u64().unwrap_or(0);
                    match value["type"].as_str() {
                        Some("content_block_start")
                            if value["content_block"]["type"] == "tool_use" =>
                        {
                            let block = &value["content_block"];
                            self.tools.insert(
                                index,
                                Tool {
                                    id: block["id"].as_str().unwrap_or_default().into(),
                                    name: block["name"].as_str().unwrap_or_default().into(),
                                    input: String::new(),
                                },
                            );
                        }
                        Some("content_block_delta") => {
                            text(&mut events, &value["delta"]["text"], false);
                            text(&mut events, &value["delta"]["thinking"], true);
                            if let Some(tool) = self.tools.get_mut(&index) {
                                append(&mut tool.input, &value["delta"]["partial_json"]);
                            }
                        }
                        Some("message_stop") => self.finish(&mut events)?,
                        _ => {}
                    }
                }
                Protocol::Responses => match value["type"].as_str() {
                    Some("response.output_text.delta") => {
                        text(&mut events, &value["delta"], false);
                    }
                    Some("response.reasoning_summary_text.delta") => {
                        text(&mut events, &value["delta"], true);
                    }
                    Some("response.output_item.added")
                        if value["item"]["type"] == "function_call" =>
                    {
                        let item = &value["item"];
                        self.tools.insert(
                            value["output_index"].as_u64().unwrap_or(0),
                            Tool {
                                id: item["call_id"].as_str().unwrap_or_default().into(),
                                name: item["name"].as_str().unwrap_or_default().into(),
                                input: item["arguments"].as_str().unwrap_or_default().into(),
                            },
                        );
                    }
                    Some("response.function_call_arguments.delta") => {
                        if let Some(tool) = self
                            .tools
                            .get_mut(&value["output_index"].as_u64().unwrap_or(0))
                        {
                            append(&mut tool.input, &value["delta"]);
                        }
                    }
                    Some("response.completed") => self.finish(&mut events)?,
                    Some("response.incomplete")
                        if value["response"]["incomplete_details"]["reason"]
                            == "max_output_tokens" =>
                    {
                        self.finish(&mut events)?
                    }
                    Some("response.failed" | "response.incomplete") => {
                        return Err(failure("Provider did not complete its response."));
                    }
                    _ => {}
                },
                Protocol::Google => {
                    if let Some(candidates) = value["candidates"].as_array() {
                        for candidate in candidates {
                            if let Some(parts) = candidate["content"]["parts"].as_array() {
                                for part in parts {
                                    text(&mut events, &part["text"], part["thought"] == true);
                                    if part["functionCall"].is_object() {
                                        let call = &part["functionCall"];
                                        events.push(ProviderEvent::Tool {
                                            call_id: uuid::Uuid::new_v4().to_string(),
                                            name: call["name"].as_str().unwrap_or_default().into(),
                                            input: call["args"].clone(),
                                        });
                                    }
                                }
                            }
                            if let Some(reason) = candidate["finishReason"].as_str() {
                                if !matches!(reason, "STOP" | "MAX_TOKENS") {
                                    return Err(failure(
                                        "Provider response was blocked or truncated.",
                                    ));
                                }
                                self.finish(&mut events)?;
                            }
                        }
                    }
                }
            }
            if self.tools.len() > 32
                || self
                    .tools
                    .values()
                    .map(|t| t.input.len() + t.name.len() + t.id.len())
                    .sum::<usize>()
                    > MAX_TEXT
            {
                return Err(failure("Provider tool calls exceed stream limits."));
            }
        }
        Ok(events)
    }

    fn finish(&mut self, events: &mut Vec<ProviderEvent>) -> Result<()> {
        for (_, tool) in std::mem::take(&mut self.tools) {
            if tool.id.is_empty() || tool.name.is_empty() {
                return Err(failure("Incomplete provider tool call."));
            }
            events.push(ProviderEvent::Tool {
                call_id: tool.id,
                name: tool.name,
                input: serde_json::from_str(if tool.input.is_empty() {
                    "{}"
                } else {
                    &tool.input
                })
                .map_err(|_| failure("Invalid tool arguments."))?,
            });
        }
        self.finished = true;
        Ok(())
    }
}

fn append(target: &mut String, value: &Value) {
    if let Some(text) = value.as_str() {
        target.push_str(text);
    }
}
fn text(events: &mut Vec<ProviderEvent>, value: &Value, reasoning: bool) -> bool {
    if let Some(text) = value.as_str().filter(|text| !text.is_empty()) {
        events.push(if reasoning {
            ProviderEvent::Reasoning(text.into())
        } else {
            ProviderEvent::Text(text.into())
        });
        true
    } else {
        false
    }
}

fn openai_messages(messages: &[Message]) -> Vec<Value> {
    let mut result = Vec::new();
    for message in messages {
        let content = message
            .parts
            .iter()
            .filter_map(|p| {
                if let Part::Text { text } = p {
                    Some(text.as_str())
                } else {
                    None
                }
            })
            .collect::<String>();
        let tools: Vec<_> = message.parts.iter().filter_map(|p| if let Part::Tool { call_id, name, input, .. } = p { Some(json!({"id": call_id, "type": "function", "function": {"name": name, "arguments": input.to_string()}})) } else { None }).collect();
        let mut value = json!({"role": message.role, "content": content});
        if !tools.is_empty() {
            value["tool_calls"] = json!(tools);
        }
        result.push(value);
        for part in &message.parts {
            if let Part::Tool {
                call_id, output, ..
            } = part
            {
                result.push(
                    json!({"role": "tool", "tool_call_id": call_id, "content": output.to_string()}),
                );
            }
        }
    }
    result
}

const PLAN_TOOL_NAMESPACE: &str = "anarlog";

fn responses_messages(messages: &[Message], namespace: Option<&str>) -> Vec<Value> {
    let mut result = Vec::new();
    for message in messages.iter().filter(|m| m.role != Role::System) {
        for part in &message.parts {
            match part {
                Part::Text { text } => result.push(json!({"role":message.role,"content":[{"type":if message.role == Role::Assistant { "output_text" } else { "input_text" },"text":text}]})),
                Part::Tool { call_id, name, input, output, .. } => {
                    let mut call = json!({"type":"function_call","call_id":call_id,"name":name,"arguments":input.to_string()});
                    if let Some(namespace) = namespace {
                        call["namespace"] = json!(namespace);
                    }
                    result.push(call);
                    result.push(json!({"type":"function_call_output","call_id":call_id,"output":output.to_string()}));
                }
                Part::Reasoning { .. } => {}
            }
        }
    }
    result
}

fn anthropic_messages(messages: &[Message]) -> Vec<Value> {
    let mut result = Vec::new();
    for message in messages.iter().filter(|m| m.role != Role::System) {
        let mut content = Vec::new();
        let mut outputs = Vec::new();
        for part in &message.parts {
            match part {
                Part::Text { text } => content.push(json!({"type": "text", "text": text})),
                Part::Tool {
                    call_id,
                    name,
                    input,
                    output,
                    ..
                } => {
                    content.push(
                        json!({"type": "tool_use", "id": call_id, "name": name, "input": input}),
                    );
                    outputs.push(json!({"type": "tool_result", "tool_use_id": call_id, "content": output.to_string()}));
                }
                Part::Reasoning { .. } => {}
            }
        }
        if !content.is_empty() {
            result.push(json!({"role": message.role, "content": content}));
        }
        if !outputs.is_empty() {
            result.push(json!({"role": "user", "content": outputs}));
        }
    }
    result
}

fn google_messages(messages: &[Message]) -> Vec<Value> {
    let mut result = Vec::new();
    for message in messages.iter().filter(|m| m.role != Role::System) {
        let mut parts = Vec::new();
        let mut outputs = Vec::new();
        for part in &message.parts {
            match part {
                Part::Text { text } => parts.push(json!({"text": text})),
                Part::Tool {
                    name,
                    input,
                    output,
                    ..
                } => {
                    parts.push(json!({"functionCall": {"name": name, "args": input}}));
                    outputs.push(
                        json!({"functionResponse": {"name": name, "response": {"result": output}}}),
                    );
                }
                Part::Reasoning { .. } => {}
            }
        }
        if !parts.is_empty() {
            result.push(json!({"role": if message.role == Role::Assistant { "model" } else { "user" }, "parts": parts}));
        }
        if !outputs.is_empty() {
            result.push(json!({"role": "user", "parts": outputs}));
        }
    }
    result
}

fn structured_output(
    protocol: Protocol,
    provider: &str,
    structured: &Structured,
    body: &mut Value,
) {
    let schema = &structured.schema;
    let tokens = structured.max_tokens;
    match protocol {
        Protocol::OpenAi => {
            body["max_tokens"] = json!(tokens);
            body["response_format"] = if matches!(provider, "anarlog" | "openrouter") {
                json!({"type": "json_schema", "json_schema": {"schema": schema, "strict": true, "name": "response"}})
            } else {
                json!({"type": "json_object"})
            };
        }
        Protocol::Responses => {
            if provider != "chatgpt" {
                body["max_output_tokens"] = json!(tokens);
            }
            body["text"] = json!({"format": {"type": "json_schema", "strict": true, "name": "response", "schema": schema}});
        }
        Protocol::Anthropic => {
            body["max_tokens"] = json!(tokens);
            body["tools"] = json!([{"name": "json", "description": "Respond with a JSON object.", "input_schema": schema}]);
            body["tool_choice"] = json!({"type": "any", "disable_parallel_tool_use": true});
        }
        Protocol::Google => {
            body["generationConfig"] = json!({
                "maxOutputTokens": tokens,
                "responseMimeType": "application/json",
                "responseSchema": google_schema(schema),
            });
        }
    }
}

fn google_schema(value: &Value) -> Value {
    match value {
        Value::Object(object) => Value::Object(
            object
                .iter()
                .filter(|(key, _)| !matches!(key.as_str(), "additionalProperties" | "default"))
                .map(|(key, value)| match key.as_str() {
                    "const" => ("enum".to_owned(), json!([value])),
                    _ => (key.clone(), google_schema(value)),
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(google_schema).collect()),
        value => value.clone(),
    }
}

fn tool_definitions() -> Vec<Value> {
    let string = |description: &str| json!({"type": "string", "description": description});
    let integer = |min: u32, max: u32, description: &str| json!({"type": "integer", "minimum": min, "maximum": max, "description": description});
    let session = string(
        "Session ID of the note to edit. Omit to edit the current note (the one marked as current in context). Pass another note's Session ID only when the user asks to edit that note.",
    );
    let bound = |description: &str| json!({"type": "number", "description": description});
    let folder_path = json!({"type": "string", "description": "Exact destination folder path, or an empty string to remove folder assignment"});
    let tool = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({"name": name, "description": description, "parameters": {
            "type": "object", "properties": properties, "required": required, "additionalProperties": false,
        }})
    };
    vec![
        tool(
            "list_folders",
            "List existing meeting folders, including empty folders and parent folders. Use their exact paths for folder operations. Query matches a case-insensitive path substring; follow next_offset for more results.",
            json!({"query": {"type": "string"}, "limit": {"type": "integer", "minimum": 1, "maximum": 200}, "offset": {"type": "integer", "minimum": 0}}),
            &[],
        ),
        tool(
            "create_folder",
            "Create a named meeting folder, including parent folders for a nested path. List folders first and reuse an existing destination when it matches the user's request. This does not move any meetings.",
            json!({"folder_path": {"type": "string"}}),
            &["folder_path"],
        ),
        tool(
            "move_meetings_to_folder",
            "Move up to 200 existing meetings into an existing folder, or use an empty folder_path to unfile them. This changes folder assignment only; it does not merge meetings or move contents between meetings. Resolve meeting IDs with list_meetings or get_recurring_meeting_history and use the exact destination from list_folders or create_folder. For all/every requests, follow meeting pagination and submit each batch. Results report moved, unchanged, and failed meetings separately; never claim failures succeeded.",
            json!({"meeting_ids": {"type": "array", "items": {"type": "string", "minLength": 1}, "minItems": 1, "maxItems": 200}, "folder_path": folder_path}),
            &["meeting_ids", "folder_path"],
        ),
        tool(
            "list_meetings",
            "List recent Anarlog meetings with pagination metadata. Use query to narrow by title or meeting id and folder_path to scope to a folder and its subfolders, then pass next_offset as offset to continue.",
            json!({
                "query": string("Case-insensitive title or meeting id substring"),
                "series_id": string("Exact recurring series id"),
                "folder_path": string("Folder path from list_folders, such as Projects/Launch; includes meetings in its subfolders"),
                "limit": integer(1, 200, "Maximum results; defaults to 20 and is capped at 200"),
                "offset": {"type": "integer", "minimum": 0, "description": "Number of results to skip; defaults to 0"},
            }),
            &[],
        ),
        tool(
            "get_meeting",
            "Get one Anarlog meeting with its canonical note, summaries, participants, and action items. Use get_meeting_transcript separately for transcript words.",
            json!({"meeting_id": string("Anarlog meeting id")}),
            &["meeting_id"],
        ),
        tool(
            "get_meeting_transcript",
            "Get a bounded page of transcript words and readable text for an Anarlog meeting. Pass pagination.next_offset as offset to continue.",
            json!({
                "meeting_id": string("Anarlog meeting id"),
                "offset": {"type": "integer", "minimum": 0, "description": "Word offset; defaults to 0"},
                "limit": integer(1, 500, "Maximum words; defaults to 200 and is capped at 500"),
            }),
            &["meeting_id"],
        ),
        tool(
            "get_recurring_meeting_history",
            "List meetings in the same recurring series as the supplied meeting, newest first, with pagination metadata.",
            json!({
                "meeting_id": string("A meeting id used to resolve its recurring series"),
                "limit": integer(1, 200, "Maximum meetings; defaults to 20 and is capped at 200"),
                "offset": {"type": "integer", "minimum": 0, "description": "Number of meetings to skip; defaults to 0"},
            }),
            &["meeting_id"],
        ),
        tool(
            "search_meeting_content",
            "Search local meeting notes and transcripts for exact words or phrases. Use search_meetings first for open-ended questions about past meetings, people, decisions, or topics. This is lexical content search, not vector search.",
            json!({
                "query": string("Text to search for in meeting content"),
                "meeting_ids": {"type": "array", "items": {"type": "string"}, "description": "Optional meeting ids to restrict the content search"},
                "limit": integer(1, 10, "Maximum matching notes to return"),
            }),
            &["query"],
        ),
        tool(
            "read_folder_material",
            "Read a folder material such as a syllabus, PDF, or text file attached to the current folder. Use the material IDs listed in folder context.",
            json!({
                "materialId": string("Folder material id from the folder context list"),
                "maxChars": integer(1_000, 30_000, "Maximum material characters to return to the model"),
            }),
            &["materialId"],
        ),
        tool(
            "find_related_meetings",
            "Find meetings related to the current or given meeting by shared participants, the same calendar event, or nearby dates.",
            json!({
                "meeting_id": string("Meeting id to find related meetings for. Defaults to the current note (the one marked as current in context)."),
                "limit": integer(1, 10, "Maximum related meetings to return"),
            }),
            &[],
        ),
        tool(
            "search_meetings",
            "Search for meetings using note and transcript content plus optional date filters.\nUse this first for open-ended questions about past meetings, people, decisions, or topics when the answer may be in meeting notes and no meeting note context is attached.\nUse filters.created_at.kind=\"relative\" with recent_days for natural-language date ranges.\nUse an empty query string when the user only wants meetings by date/time filter.\nReturns relevant meetings with matching content excerpts.",
            json!({
                "query": string("Optional text query for finding relevant meetings. Omit this when filtering only by date/time."),
                "filters": {"type": "object", "description": "Optional meeting filters", "additionalProperties": false, "properties": {
                    "created_at": {"description": "Date filter for meetings. Uses event started_at for event-backed meetings, otherwise meeting created_at.", "anyOf": [
                        {"type": "object", "description": "Absolute timestamp bounds using Unix milliseconds. Use this only when you already know the exact timestamps.", "additionalProperties": false, "required": ["kind"], "properties": {
                            "kind": {"type": "string", "const": "absolute"},
                            "gte": bound("Include meetings on or after this Unix timestamp in milliseconds"),
                            "lte": bound("Include meetings on or before this Unix timestamp in milliseconds"),
                            "gt": bound("Include meetings after this Unix timestamp in milliseconds"),
                            "lt": bound("Include meetings before this Unix timestamp in milliseconds"),
                            "eq": bound("Include only meetings at this exact Unix timestamp in milliseconds"),
                        }},
                        {"type": "object", "description": "Relative date filter. Prefer this over absolute timestamps for natural-language time ranges.", "additionalProperties": false, "required": ["kind", "recent_days"], "properties": {
                            "kind": {"type": "string", "const": "relative"},
                            "recent_days": integer(1, 365, "Use for requests like 'last N days'. Includes today and counts backward in local time."),
                        }},
                    ]},
                }},
                "limit": integer(0, 10, "Maximum number of meetings to return"),
            }),
            &[],
        ),
        tool(
            "search_contacts",
            "Search contacts and return names, emails, phone numbers, roles, and organizations.",
            json!({"query": string("Search query for contacts"), "limit": integer(1, 20, "Maximum number of contacts to return")}),
            &["query"],
        ),
        tool(
            "search_calendar_events",
            "Search calendar events and return schedule, location, and linked session info.",
            json!({"query": string("Search query for calendar events"), "limit": integer(1, 20, "Maximum number of events to return")}),
            &["query"],
        ),
        tool(
            "web_search",
            "Search the public web for current or external information.\nUse this for questions about public websites, URLs, companies, products, people, news, or facts that may not be in local notes.\nReturn source URLs in the final answer when web results are used.\nDo not use this when the user is asking only about local notes, meetings, contacts, or calendar events.",
            json!({
                "query": {"type": "string", "minLength": 1, "description": "Search query for public web information."},
                "includeDomains": {"type": "array", "items": {"type": "string", "minLength": 1}, "maxItems": 5, "description": "Optional domains to search within, for example ['char.com']. Use only when the user names a specific site or domain."},
                "excludeDomains": {"type": "array", "items": {"type": "string", "minLength": 1}, "maxItems": 5, "description": "Optional domains to exclude from the search results."},
                "limit": integer(1, 10, "Maximum number of web results to return."),
            }),
            &["query"],
        ),
        tool(
            "edit_memo",
            "Propose a complete replacement for a session memo and open a diff review where the user can apply or cancel it. Use this to create or revise meeting preparation, agendas, talking points, and notes before or during a meeting. Preserve relevant existing memo content in the replacement markdown.",
            json!({"sessionId": session, "content": string("The complete replacement memo in markdown format")}),
            &["content"],
        ),
        tool(
            "edit_summary",
            "Propose a complete replacement for an existing session summary and open a diff review where the user can apply or cancel it. Use this for broad rewrites such as refocusing, shortening, or restructuring a summary. The content must be the full replacement markdown, not instructions or a partial patch.",
            json!({
                "sessionId": session,
                "enhancedNoteId": string("The specific summary ID (enhanced note ID) to edit. Defaults to the active summary in the session tab when possible."),
                "content": string("The complete replacement summary in markdown format"),
            }),
            &["content"],
        ),
        tool(
            "apply_session_correction",
            "Apply a correction to a session summary, visible session title, and/or transcript. Use this when the user corrects note content, for example 'it's not X but Y'. Prefer summary_and_transcript for factual meeting corrections unless the user explicitly asks for one target only. Read the note first if you need exact summary text.",
            json!({
                "sessionId": session,
                "target": {"type": "string", "enum": ["summary", "transcript", "summary_and_transcript"], "default": "summary_and_transcript", "description": "Which session content to correct. Use summary only or transcript only when the user explicitly scopes the correction."},
                "enhancedNoteId": string("Optional summary ID to restrict summary edits. Defaults to summaries in the target session."),
                "oldText": {"type": "string", "minLength": 1, "description": "Exact text currently present in the note or transcript."},
                "newText": string("Replacement text."),
                "dictionaryTerms": {"type": "array", "items": {"type": "string", "minLength": 1}, "default": [], "description": "Uncommon names, company/product names, acronyms, or jargon from the correction to save for future transcription. Skip common names."},
            }),
            &["oldText", "newText"],
        ),
        tool(
            "move_meeting_contents",
            "Move a finished recording, transcript, generated summaries, notes, and action items from one meeting onto another existing meeting. Use this when the user says a recording or notes landed on the wrong meeting. Resolve both meeting IDs with list_meetings or search_meetings first and never guess IDs. The target meeting must not already have a recording or transcript.",
            json!({
                "sourceMeetingId": string("Meeting that currently has the recording or notes. Defaults to the current note (the one marked as current in context)."),
                "targetMeetingId": string("Existing meeting that should receive the recording and notes."),
            }),
            &["targetMeetingId"],
        ),
    ]
}

fn strip_suffix_ci<'a>(value: &'a str, suffix: &str) -> &'a str {
    if value.len() >= suffix.len()
        && value.is_char_boundary(value.len() - suffix.len())
        && value[value.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
    {
        &value[..value.len() - suffix.len()]
    } else {
        value
    }
}

pub(crate) fn openai_compat_endpoint(base_url: &str, endpoint: &str) -> Option<String> {
    let trimmed = base_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut url = reqwest::Url::parse(trimmed).ok()?;
    if url.cannot_be_a_base() {
        return None;
    }
    url.set_fragment(None);
    let base_path = strip_suffix_ci(url.path().trim_end_matches('/'), "/chat/completions")
        .trim_end_matches('/');
    let suffix = endpoint.trim_matches('/');
    let joined = if suffix.is_empty() {
        if base_path.is_empty() {
            "/".to_owned()
        } else {
            base_path.to_owned()
        }
    } else {
        format!("{base_path}/{suffix}")
    };
    url.set_path(&joined);
    Some(url.into())
}

pub fn default_base(provider: &str) -> Option<String> {
    Some(
        match provider {
            "anthropic" | "claude" => "https://api.anthropic.com/v1",
            "openai" => "https://api.openai.com/v1",
            "openrouter" => "https://openrouter.ai/api/v1",
            "google_generative_ai" => "https://generativelanguage.googleapis.com/v1beta",
            "ollama" => "http://127.0.0.1:11434/v1",
            "lmstudio" => "http://127.0.0.1:1234/v1",
            "unsloth" => "http://127.0.0.1:8888/v1",
            "venice" => "https://api.venice.ai/api/v1",
            "moonshot" => "https://api.moonshot.ai/v1",
            "kimi_code" => "https://api.kimi.com/coding/v1",
            "zai" => "https://api.z.ai/api/paas/v4",
            "deepseek" => "https://api.deepseek.com",
            "alibaba_cloud" => "https://dashscope-intl.aliyuncs.com/compatible-mode/v1",
            "siliconflow" => "https://api.siliconflow.com/v1",
            "cohere" => "https://api.cohere.ai/compatibility/v1",
            "groq" => "https://api.groq.com/openai/v1",
            "xai" | "grok" => "https://api.x.ai/v1",
            "together" => "https://api.together.xyz/v1",
            "fireworks" => "https://api.fireworks.ai/inference/v1",
            "cerebras" => "https://api.cerebras.ai/v1",
            "aimlapi" => owhisper_client::AimlapiAdapter::API_BASE,
            "scaleway" => owhisper_client::ScalewayAdapter::API_BASE,
            "mistral" => "https://api.mistral.ai/v1",
            "meta" => "https://api.meta.ai/v1",
            "github_copilot" => "https://api.githubcopilot.com",
            "chatgpt" => "https://chatgpt.com/backend-api/codex",
            _ => return None,
        }
        .into(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragmented_unicode_and_tool_arguments_survive_stream_boundaries() {
        let mut decoder = Decoder::new(Protocol::OpenAi);
        let payload = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"회의\"}}]}\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call\",\"function\":{\"name\":\"meeting\",\"arguments\":\"{\\\"session_id\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"abc\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let mut events = Vec::new();
        for byte in payload.bytes() {
            events.extend(decoder.push(&[byte]).unwrap());
        }
        assert!(decoder.finished);
        assert!(matches!(&events[0], ProviderEvent::Text(text) if text == "회의"));
        assert!(
            matches!(&events[1], ProviderEvent::Tool { input, .. } if input["session_id"] == "abc")
        );
    }

    #[test]
    fn output_limit_finish_keeps_streamed_summary_instead_of_failing() {
        for (protocol, payload) in [
            (
                Protocol::OpenAi,
                concat!(
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"# Summary\"}}]}\n\n",
                    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
                    "data: [DONE]\n\n"
                ),
            ),
            (
                Protocol::Responses,
                concat!(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"# Summary\"}\n\n",
                    "data: {\"type\":\"response.incomplete\",\"response\":{\"incomplete_details\":{\"reason\":\"max_output_tokens\"}}}\n\n"
                ),
            ),
            (
                Protocol::Anthropic,
                concat!(
                    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"# Summary\"}}\n\n",
                    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"}}\n\n",
                    "data: {\"type\":\"message_stop\"}\n\n"
                ),
            ),
            (
                Protocol::Google,
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"# Summary\"}]},\"finishReason\":\"MAX_TOKENS\"}]}\n\n",
            ),
        ] {
            let mut decoder = Decoder::new(protocol);
            let events = decoder.push(payload.as_bytes()).unwrap();
            assert!(decoder.finished);
            assert!(matches!(&events[..], [ProviderEvent::Text(text)] if text == "# Summary"));
        }
    }

    #[test]
    fn responses_anthropic_and_google_preserve_tools_and_terminal_errors() {
        for (protocol, payload) in [
            (
                Protocol::Responses,
                concat!(
                    "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"call_id\":\"call\",\"name\":\"meeting\",\"arguments\":\"\"}}\n\n",
                    "data: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"delta\":\"{\\\"session_id\\\":\\\"abc\\\"}\"}\n\n",
                    "data: {\"type\":\"response.completed\"}\n\n"
                ),
            ),
            (
                Protocol::Anthropic,
                concat!(
                    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call\",\"name\":\"meeting\"}}\n\n",
                    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"session_id\\\":\\\"abc\\\"}\"}}\n\n",
                    "data: {\"type\":\"message_stop\"}\n\n"
                ),
            ),
            (
                Protocol::Google,
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"functionCall\":{\"name\":\"meeting\",\"args\":{\"session_id\":\"abc\"}}}]},\"finishReason\":\"STOP\"}]}\n\n",
            ),
        ] {
            let mut decoder = Decoder::new(protocol);
            let mut events = Vec::new();
            for bytes in payload.as_bytes().chunks(3) {
                events.extend(decoder.push(bytes).unwrap());
            }
            assert!(decoder.finished);
            assert!(
                matches!(&events[0], ProviderEvent::Tool { name, input, .. } if name == "meeting" && input["session_id"] == "abc")
            );
        }
        let mut decoder = Decoder::new(Protocol::Responses);
        assert!(
            decoder
                .push(b"data: {\"type\":\"response.incomplete\"}\n\n")
                .is_err()
        );
        let mut decoder = Decoder::new(Protocol::Google);
        assert!(
            decoder
                .push(b"data: {\"candidates\":[{\"finishReason\":\"SAFETY\"}]}\n\n")
                .is_err()
        );
    }

    #[test]
    fn tool_results_are_returned_with_provider_call_ids() {
        let messages = openai_messages(&[Message {
            id: "m".into(),
            role: Role::Assistant,
            parts: vec![Part::Tool {
                call_id: "call".into(),
                name: "get_meeting".into(),
                state: "output-available".into(),
                input: json!({"meeting_id": "abc"}),
                output: json!({"title": "회의"}),
                error: None,
            }],
        }]);
        assert_eq!(messages[0]["tool_calls"][0]["id"], "call");
        assert_eq!(messages[1]["tool_call_id"], "call");
        assert_eq!(messages[1]["role"], "tool");
    }

    #[tokio::test]
    async fn custom_gateway_requests_send_anarlog_user_agent() {
        assert_chat_stream("custom", "test-model").await;
    }

    #[tokio::test]
    async fn aimlapi_streams_the_selected_chat_model() {
        assert_chat_stream("aimlapi", "openai/gpt-4.1-mini").await;
    }

    async fn assert_chat_stream(provider_id: &str, model: &str) {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .and(header("user-agent", "Anarlog"))
            .and(header("authorization", "Bearer test-key"))
            .and(wiremock::matchers::body_partial_json(
                json!({"model":model}),
            ))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
                        "data: [DONE]\n\n"
                    )),
            )
            .expect(1)
            .mount(&server)
            .await;

        let provider = HttpProvider::new(Connection {
            provider: provider_id.into(),
            model: model.into(),
            base_url: format!("{}/v1", server.uri()),
            api_key: "test-key".into(),
            self_human_id: None,
        })
        .unwrap();

        let mut stream = provider
            .stream(Request {
                session: Some(desktop_runtime::SessionId("s1".into())),
                messages: vec![Message {
                    id: "m1".into(),
                    role: Role::User,
                    parts: vec![Part::Text { text: "hi".into() }],
                }],
                tools_allowed: false,
                structured: None,
                cancellation: CancellationToken::new(),
            })
            .await
            .unwrap();

        let mut text = String::new();
        while let Some(event) = stream.next().await {
            if let ProviderEvent::Text(chunk) = event.unwrap() {
                text.push_str(&chunk);
            }
        }
        assert_eq!(text, "ok");
    }

    #[tokio::test]
    async fn chatgpt_plan_requests_use_the_public_responses_api_without_codex_headers() {
        use wiremock::matchers::{body_partial_json, header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let plan = super::super::subscription::serialize(&super::super::subscription::Credential {
            kind: "oauth".into(),
            refresh: "plan-refresh".into(),
            access: "plan-access".into(),
            expires: u64::MAX,
            account_id: Some("user-sub".into()),
            reauth_required: None,
            client_id: Some("oaiapp_test".into()),
        })
        .unwrap();
        let provider = |server: &MockServer| {
            HttpProvider::new(Connection {
                provider: "chatgpt".into(),
                model: "gpt-test".into(),
                base_url: format!("{}/v1", server.uri()),
                api_key: plan.clone(),
                self_human_id: None,
            })
            .unwrap()
        };
        let request = || Request {
            session: Some(desktop_runtime::SessionId("s1".into())),
            messages: vec![
                Message {
                    id: "m0".into(),
                    role: Role::System,
                    parts: vec![Part::Text {
                        text: "Be brief.".into(),
                    }],
                },
                Message {
                    id: "m1".into(),
                    role: Role::User,
                    parts: vec![Part::Text { text: "hi".into() }],
                },
            ],
            tools_allowed: true,
            structured: None,
            cancellation: CancellationToken::new(),
        };

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .and(header("authorization", "Bearer plan-access"))
            .and(body_partial_json(json!({
                "model": "gpt-test", "store": false, "stream": true, "instructions": "Be brief.",
            })))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(concat!(
                        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                        "data: {\"type\":\"response.completed\",\"response\":{}}\n\n"
                    )),
            )
            .expect(1)
            .mount(&server)
            .await;
        let mut stream = provider(&server).stream(request()).await.unwrap();
        let mut text = String::new();
        while let Some(event) = stream.next().await {
            if let ProviderEvent::Text(chunk) = event.unwrap() {
                text.push_str(&chunk);
            }
        }
        assert_eq!(text, "ok");
        let sent = &server.received_requests().await.unwrap()[0];
        for name in [
            "originator",
            "chatgpt-account-id",
            "openai-beta",
            "session_id",
        ] {
            assert!(!sent.headers.contains_key(name), "{name}");
        }
        let body: Value = serde_json::from_slice(&sent.body).unwrap();
        assert_eq!(body["tools"].as_array().unwrap().len(), 1);
        assert_eq!(
            (&body["tools"][0]["type"], &body["tools"][0]["name"]),
            (&json!("namespace"), &json!("anarlog"))
        );
        assert!(
            body["tools"][0]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .all(|tool| tool["type"] == "function")
        );
        let echoed = responses_messages(
            &[Message {
                id: "m2".into(),
                role: Role::Assistant,
                parts: vec![Part::Tool {
                    call_id: "call_1".into(),
                    name: "list_meetings".into(),
                    state: "output-available".into(),
                    input: json!({}),
                    output: json!({"meetings": []}),
                    error: None,
                }],
            }],
            Some("anarlog"),
        );
        assert_eq!(echoed[0]["namespace"], "anarlog");
        assert_eq!(echoed[1]["type"], "function_call_output");

        let limited = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/responses"))
            .respond_with(ResponseTemplate::new(429).set_body_json(json!({
                "error": {"code": "subscription_sharing_usage_limit_exceeded"}
            })))
            .mount(&limited)
            .await;
        let error = provider(&limited)
            .stream(request())
            .await
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("chatgpt.com/settings/usage"), "{error}");
        assert_eq!(limited.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn refused_and_reset_requests_retry_but_tls_failures_fail_at_once() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let client = reqwest::Client::new();
        let refused = client.get("http://127.0.0.1:1/").send().await.unwrap_err();
        assert!(retryable_send_error(&refused));

        let resetting = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let reset_url = format!("http://{}/", resetting.local_addr().unwrap());
        let reset_server = tokio::spawn(async move {
            while let Ok((mut socket, _)) = resetting.accept().await {
                let _ = socket.read(&mut [0; 1024]).await;
                let _ = socket.set_zero_linger();
            }
        });
        let reset = client.post(reset_url).body("{}").send().await.unwrap_err();
        assert!(!reset.is_connect());
        assert!(retryable_send_error(&reset));
        reset_server.abort();

        let plain = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tls_url = format!("https://{}/", plain.local_addr().unwrap());
        let tls_server = tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok((mut socket, _)) = plain.accept().await {
                let _ = socket.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await;
                open.push(socket);
            }
        });
        let tls = client.get(tls_url).send().await.unwrap_err();
        assert!(tls.is_connect());
        assert!(!retryable_send_error(&tls));
        tls_server.abort();
    }

    #[tokio::test]
    async fn overloaded_and_rate_limited_requests_retry_unless_the_wait_is_long() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let request = || Request {
            session: Some(desktop_runtime::SessionId("s1".into())),
            messages: vec![Message {
                id: "m1".into(),
                role: Role::User,
                parts: vec![Part::Text {
                    text: "Summarize".into(),
                }],
            }],
            tools_allowed: false,
            structured: None,
            cancellation: CancellationToken::new(),
        };
        let provider = |server: &MockServer| {
            HttpProvider::new(Connection {
                provider: "custom".into(),
                model: "test-model".into(),
                base_url: format!("{}/v1", server.uri()),
                api_key: "test-key".into(),
                self_human_id: None,
            })
            .unwrap()
        };

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(529).insert_header("retry-after-ms", "10"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "0"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
                        "data: [DONE]\n\n"
                    )),
            )
            .mount(&server)
            .await;
        let mut stream = provider(&server).stream(request()).await.unwrap();
        let mut text = String::new();
        while let Some(event) = stream.next().await {
            if let ProviderEvent::Text(chunk) = event.unwrap() {
                text.push_str(&chunk);
            }
        }
        assert_eq!(text, "ok");
        assert_eq!(server.received_requests().await.unwrap().len(), 3);

        let quota = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "3600"))
            .mount(&quota)
            .await;
        assert!(provider(&quota).stream(request()).await.is_err());
        assert_eq!(quota.received_requests().await.unwrap().len(), 1);

        let dated = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(429)
                    .insert_header("retry-after", "Thu, 31 Dec 2099 23:59:59 GMT"),
            )
            .mount(&dated)
            .await;
        assert!(provider(&dated).stream(request()).await.is_err());
        assert_eq!(dated.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn custom_gateway_normalizes_base_url_paths_and_omits_empty_auth_header() {
        use wiremock::matchers::{header, method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for (base, endpoint, expected) in [
            (
                "http://127.0.0.1:8080/v1",
                "models",
                "http://127.0.0.1:8080/v1/models",
            ),
            (
                "http://127.0.0.1:8080/v1///",
                "chat/completions",
                "http://127.0.0.1:8080/v1/chat/completions",
            ),
            (
                "https://gateway.example.com/openai/v1/",
                "models",
                "https://gateway.example.com/openai/v1/models",
            ),
            (
                "https://gateway.example.com/openai/v1/",
                "chat/completions",
                "https://gateway.example.com/openai/v1/chat/completions",
            ),
            (
                "http://127.0.0.1:8080/",
                "models",
                "http://127.0.0.1:8080/models",
            ),
            (
                "https://gateway.example.com/openai/v1/chat/completions/",
                "models",
                "https://gateway.example.com/openai/v1/models",
            ),
            (
                "https://gateway.example.com/openai/v1/chat/completions",
                "chat/completions",
                "https://gateway.example.com/openai/v1/chat/completions",
            ),
            (
                "https://gateway.example.com/openai/v1/?api-version=2024-06-01#frag",
                "chat/completions",
                "https://gateway.example.com/openai/v1/chat/completions?api-version=2024-06-01",
            ),
        ] {
            assert_eq!(
                openai_compat_endpoint(base, endpoint).as_deref(),
                Some(expected),
                "base={base} endpoint={endpoint}"
            );
        }

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/openai/v1/chat/completions"))
            .and(query_param("api-version", "2024-06-01"))
            .and(header("user-agent", ANARLOG_USER_AGENT))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("content-type", "text/event-stream")
                    .set_body_string(concat!(
                        "data: {\"choices\":[{\"delta\":{\"content\":\"prefixed\"}}]}\n\n",
                        "data: [DONE]\n\n"
                    )),
            )
            .expect(1)
            .mount(&server)
            .await;

        let provider = HttpProvider::new(Connection {
            provider: "custom".into(),
            model: "anthropic/claude-sonnet-4".into(),
            base_url: format!("{}/openai/v1///?api-version=2024-06-01", server.uri()),
            api_key: "   ".into(),
            self_human_id: None,
        })
        .unwrap();

        let mut stream = provider
            .stream(Request {
                session: Some(desktop_runtime::SessionId("s1".into())),
                messages: vec![Message {
                    id: "m1".into(),
                    role: Role::User,
                    parts: vec![Part::Text { text: "hi".into() }],
                }],
                tools_allowed: false,
                structured: None,
                cancellation: CancellationToken::new(),
            })
            .await
            .unwrap();

        let mut text = String::new();
        while let Some(event) = stream.next().await {
            if let ProviderEvent::Text(chunk) = event.unwrap() {
                text.push_str(&chunk);
            }
        }
        assert_eq!(text, "prefixed");

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        assert!(
            !requests[0]
                .headers
                .contains_key(reqwest::header::AUTHORIZATION),
            "keyless custom gateway chat requests must omit Authorization header"
        );
    }

    #[test]
    fn local_and_private_network_providers_use_five_minute_timeout() {
        let connection = |provider: &str, base_url: &str| {
            HttpProvider::new(Connection {
                provider: provider.into(),
                model: "test-model".into(),
                base_url: base_url.into(),
                api_key: String::new(),
                self_human_id: None,
            })
            .unwrap()
            .timeout
        };

        for (provider, base_url, expected) in [
            ("ollama", "http://127.0.0.1:11434/v1", LOCAL_TIMEOUT),
            ("ollama", "https://ollama.example.com/v1", LOCAL_TIMEOUT),
            ("lmstudio", "http://127.0.0.1:1234/v1", LOCAL_TIMEOUT),
            ("apple_foundation", "", LOCAL_TIMEOUT),
            ("unsloth", "http://127.0.0.1:8888/v1", LOCAL_TIMEOUT),
            ("custom", "http://localhost:11434/v1", LOCAL_TIMEOUT),
            ("custom", "http://127.0.0.1:8080/v1", LOCAL_TIMEOUT),
            ("custom", "http://[::1]:11434/v1", LOCAL_TIMEOUT),
            ("custom", "http://mac-studio.local:11434/v1", LOCAL_TIMEOUT),
            ("custom", "http://192.168.1.50:11434/v1", LOCAL_TIMEOUT),
            ("custom", "http://10.0.0.5:8000/v1", LOCAL_TIMEOUT),
            ("custom", "http://172.16.0.10:8000/v1", LOCAL_TIMEOUT),
            ("openai", "https://api.openai.com/v1", CLOUD_TIMEOUT),
            ("anthropic", "https://api.anthropic.com/v1", CLOUD_TIMEOUT),
            ("openrouter", "https://openrouter.ai/api/v1", CLOUD_TIMEOUT),
            ("custom", "https://api.example.com/v1", CLOUD_TIMEOUT),
        ] {
            assert_eq!(
                connection(provider, base_url),
                expected,
                "unexpected timeout for provider={provider:?} base_url={base_url:?}"
            );
        }
    }

    #[tokio::test]
    async fn streaming_reasoning_chunks_keep_stream_alive_until_visible_text_arrives() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        async fn read_request(socket: &mut tokio::net::TcpStream) -> (String, Value) {
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            let body_start = loop {
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0);
                raw.extend_from_slice(&buf[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            let headers = std::str::from_utf8(&raw[..body_start]).unwrap().to_owned();
            let content_length: usize = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().ok())
                        .flatten()
                })
                .unwrap_or(0);
            while raw.len() < body_start + content_length {
                let n = socket.read(&mut buf).await.unwrap();
                assert!(n > 0);
                raw.extend_from_slice(&buf[..n]);
            }
            let body: Value =
                serde_json::from_slice(&raw[body_start..body_start + content_length]).unwrap();
            (headers, body)
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (headers, body) = read_request(&mut socket).await;
            assert!(headers.starts_with("POST /v1/chat/completions "));
            assert!(body.get("think").is_none());

            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            socket.flush().await.unwrap();

            for frame in [
                "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"\",\"reasoning\":\"Thinking step 1. \"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"Step 2. \",\"reasoning\":\"Step 2. \"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"reasoning\":\"Step 3.\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"Summary body\"}}]}\n\ndata: [DONE]\n\n",
            ] {
                tokio::time::sleep(Duration::from_millis(100)).await;
                socket.write_all(frame.as_bytes()).await.unwrap();
                socket.flush().await.unwrap();
            }

            let (mut stalled, _) = listener.accept().await.unwrap();
            let _ = read_request(&mut stalled).await;
            stalled
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            stalled.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(250)).await;
        });

        let make_request = || Request {
            session: Some(desktop_runtime::SessionId("s1".into())),
            messages: vec![Message {
                id: "m1".into(),
                role: Role::User,
                parts: vec![Part::Text {
                    text: "Summarize".into(),
                }],
            }],
            tools_allowed: false,
            structured: None,
            cancellation: CancellationToken::new(),
        };

        let provider = HttpProvider::new(Connection {
            provider: "ollama".into(),
            model: "qwen3:8b".into(),
            base_url: format!("http://{addr}/v1"),
            api_key: String::new(),
            self_human_id: None,
        })
        .unwrap();
        assert_eq!(provider.timeout, LOCAL_TIMEOUT);

        let mut stream = provider
            .with_timeout(Duration::from_millis(300))
            .stream(make_request())
            .await
            .unwrap();

        let mut reasoning = String::new();
        let mut text = String::new();
        while let Some(event) = stream.next().await {
            match event.unwrap() {
                ProviderEvent::Reasoning(chunk) => reasoning.push_str(&chunk),
                ProviderEvent::Text(chunk) => text.push_str(&chunk),
                ProviderEvent::Tool { .. } => panic!("unexpected tool event"),
            }
        }
        assert_eq!(reasoning, "Thinking step 1. Step 2. Step 3.");
        assert_eq!(text, "Summary body");

        let mut stalled_stream = HttpProvider::new(Connection {
            provider: "ollama".into(),
            model: "qwen3:8b".into(),
            base_url: format!("http://{addr}/v1"),
            api_key: String::new(),
            self_human_id: None,
        })
        .unwrap()
        .with_timeout(Duration::from_millis(60))
        .stream(make_request())
        .await
        .unwrap();
        assert!(matches!(
            stalled_stream.next().await,
            Some(Err(ServiceError::Failed(_)))
        ));

        server.await.unwrap();
    }

    #[tokio::test]
    async fn litellm_failures_say_what_to_fix_without_repeating_the_gateway_body() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        for (model, status, error_type) in [
            ("denied", 403, "key_model_access_denied"),
            ("spent", 400, "budget_exceeded"),
            ("responses-only", 400, "invalid_request_error"),
        ] {
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .and(wiremock::matchers::body_partial_json(
                    json!({"model": model}),
                ))
                .respond_with(ResponseTemplate::new(status).set_body_json(json!({
                    "error": {
                        "message": "Received API Key = sk-...fixture, upstream=10.0.0.9",
                        "type": error_type,
                        "code": status.to_string()
                    }
                })))
                .mount(&server)
                .await;
        }
        let failure = |model: &str| {
            let provider = HttpProvider::new(Connection {
                provider: "litellm".into(),
                model: model.into(),
                base_url: format!("{}/v1", server.uri()),
                api_key: "sk-virtual-fixture".into(),
                self_human_id: None,
            })
            .unwrap();
            async move {
                provider
                    .stream(Request {
                        session: Some(desktop_runtime::SessionId("s1".into())),
                        messages: vec![Message {
                            id: "m1".into(),
                            role: Role::User,
                            parts: vec![Part::Text { text: "hi".into() }],
                        }],
                        tools_allowed: false,
                        structured: None,
                        cancellation: CancellationToken::new(),
                    })
                    .await
                    .err()
                    .unwrap()
                    .to_string()
            }
        };

        let denied = failure("denied").await;
        assert!(denied.contains("can't use the selected model"), "{denied}");
        let spent = failure("spent").await;
        assert!(spent.contains("budget"), "{spent}");
        let rejected = failure("responses-only").await;
        assert!(rejected.contains("Responses API"), "{rejected}");
        for message in [denied, spent, rejected] {
            assert!(!message.contains("sk-"));
            assert!(!message.contains("10.0.0.9"));
        }
    }
}
