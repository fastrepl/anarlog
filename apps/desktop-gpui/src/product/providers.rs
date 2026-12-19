use std::collections::BTreeMap;

use anlg_db_execute::TransactionStatement;
use desktop_runtime::{CancellationToken, Result, ServiceError};
use gpui::{
    ClipboardItem, Context, Div, Entity, Focusable, FontWeight, Render, SharedString, Stateful,
    Subscription, Window, div, prelude::*, px,
};
use serde_json::{Value, json};

use crate::{
    meeting::{
        config::{ProviderKind, ProviderServices},
        subscription::{
            self, CodeConnectSession, DeviceConnectSession, LoopbackServer, OAuthEndpoints,
        },
    },
    ui::{
        components::{Button, ButtonVariant},
        input::{InputEvent, TextInput},
        theme::{Theme, monospace_font, radius, theme},
    },
};

use super::{
    controls::{self, section_title as heading},
    provider_catalog::{self, ProviderInfo},
};
use crate::ui::a11y::Accessible;

mod antigravity;

impl gpui::Global for ProviderServices {}

/// Asks for the on-device model with this id to be downloaded.
pub struct DownloadModel(pub String);

/// Counts transcription picks across Settings, so a model picked to download in a Settings that
/// has since closed is saved only if nothing was picked after it.
#[derive(Default)]
struct TranscriptionPicks(u64);

impl gpui::Global for TranscriptionPicks {}

impl gpui::EventEmitter<DownloadModel> for ProviderView {}

/// Shipping's `BillingProvider` runs `configurePaidSettings` each time the account turns paid,
/// including when the plan loads at launch: a missing transcription provider becomes Anarlog's
/// hosted model and a missing or unusable language model becomes Anarlog's "Auto". The
/// choices are saved, so meetings, summaries, chat and the provider notices all use them.
/// An EU account (FAS-78) is asked where its meetings are processed instead; `os_in_eu` is
/// this computer's region signal, and a sign-in from an EU IP country counts too.
pub fn configure_when_paid(
    services: ProviderServices,
    os_in_eu: bool,
    cx: &mut gpui::App,
) -> Subscription {
    // Unpaid until the plan loads, like shipping's pending claims.
    let mut paid = false;
    let mut check = move |cx: &mut gpui::App| {
        let now = super::account::is_paid(cx);
        if now
            && !paid
            && let Some(user) = cx
                .try_global::<super::account::Account>()
                .and_then(|account| account.user.clone())
        {
            let in_eu = os_in_eu
                || cx
                    .try_global::<super::processing::SignedInFromEu>()
                    .is_some_and(|signed_in| signed_in.0);
            configure(services.clone(), user.id, in_eu, cx);
        }
        paid = now;
    };
    check(cx);
    cx.observe_global::<super::account::Account>(check)
}

/// Saves the paid defaults, or asks an EU account where its meetings are processed.
pub fn configure(
    services: ProviderServices,
    account: std::sync::Arc<str>,
    os_in_eu: bool,
    cx: &mut gpui::App,
) {
    // The API key lookup needs Tokio, so the whole check runs as a runtime job.
    let job = services.runtime.clone().service({
        let account = account.clone();
        move |_| async move { configure_paid(&services, &account, os_in_eu).await }
    });
    match job {
        Ok(reply) => cx
            .spawn(async move |cx| match reply.receive().await {
                Ok(Paid::Ask { device }) => {
                    let question = super::processing::Question { account, device };
                    cx.update(|cx| cx.set_global(super::processing::Ask(Some(question))));
                }
                Ok(Paid::Done) => {}
                Err(error) => tracing::warn!(%error, "paid AI defaults were not saved"),
            })
            .detach(),
        Err(error) => tracing::warn!(%error, "paid AI defaults were not saved"),
    }
}

/// The settings `configure_paid` may write.
const PAID_KEYS: [&str; 4] = [
    "current_stt_provider",
    "current_stt_model",
    "current_llm_provider",
    "current_llm_model",
];

enum Paid {
    Done,
    /// `device` is false when a remote provider the user or managed settings chose stays
    /// active, so this computer would not take over all processing.
    Ask {
        device: bool,
    },
}

/// Only an account whose region is (or pins as) Anarlog Cloud (US) gets the defaults.
async fn configure_paid(
    services: &ProviderServices,
    account: &str,
    os_in_eu: bool,
) -> Result<Paid> {
    use super::processing::{DEVICE_AVAILABLE, ProcessingRegion, pin};
    let (statements, local) = paid_defaults(services).await?;
    if statements.is_empty() {
        return Ok(Paid::Done);
    }
    let default = if os_in_eu {
        ProcessingRegion::Pending
    } else {
        ProcessingRegion::Us
    };
    match pin(&services.runtime, account, default).await? {
        Some(ProcessingRegion::Us) => {}
        Some(ProcessingRegion::Pending) => {
            return Ok(Paid::Ask {
                device: DEVICE_AVAILABLE && local,
            });
        }
        _ => return Ok(Paid::Done),
    }
    services
        .runtime
        .submit(move |services| async move {
            services
                .executor
                .execute_transaction(statements)
                .await
                .map_err(failure)?;
            Ok(())
        })?
        .receive()
        .await?;
    Ok(Paid::Done)
}

/// The writes that give a paid account Anarlog's hosted models where it has no usable choice.
/// Each applies only while its setting still holds the value read here, so a choice saved in
/// between wins and the whole fallback rolls back. A kind with a setting locked by
/// `managed_settings.json` keeps the managed choice.
/// Also returns whether no remote provider the user or managed settings chose stays active:
/// each kind either gets a default or already runs on this computer.
async fn paid_defaults(services: &ProviderServices) -> Result<(Vec<TransactionStatement>, bool)> {
    // Read before deciding: a save landing after this read fails the comparison below.
    let (stored, managed) = services
        .runtime
        .submit(|services| async move {
            let read = |sql: &str| {
                services
                    .executor
                    .execute(sql.into(), PAID_KEYS.iter().map(|key| json!(key)).collect())
            };
            let rows = read("SELECT id, value_json FROM app_settings WHERE id IN (?,?,?,?)")
                .await
                .map_err(failure)?;
            let managed = read("SELECT id FROM managed_app_settings WHERE id IN (?,?,?,?)")
                .await
                .map_err(failure)?;
            Ok((
                rows.iter()
                    .filter_map(|row| {
                        Some((
                            row["id"].as_str()?.to_owned(),
                            row["value_json"].as_str()?.to_owned(),
                        ))
                    })
                    .collect::<BTreeMap<_, _>>(),
                managed
                    .iter()
                    .filter_map(|row| Some(row["id"].as_str()?.to_owned()))
                    .collect::<std::collections::BTreeSet<_>>(),
            ))
        })?
        .receive()
        .await?;
    let unmanaged = |kind: &str| {
        !["provider", "model"]
            .iter()
            .any(|field| managed.contains(&format!("current_{kind}_{field}")))
    };
    let preferences = crate::meeting::config::preferences(&services.runtime).await?;
    let mut values = Vec::new();
    let stt = unmanaged("stt") && preferences.text("current_stt_provider").is_empty();
    if stt {
        values.extend([
            ("current_stt_provider", "anarlog"),
            ("current_stt_model", "cloud"),
        ]);
    }
    let llm = unmanaged("llm") && uses_hosted_llm(services, &preferences).await;
    if llm {
        values.extend([
            ("current_llm_provider", "anarlog"),
            ("current_llm_model", "Auto"),
        ]);
    }
    Ok((
        values
            .into_iter()
            .map(|(key, value)| {
                compare_and_set(key, &json!(value), stored.get(key).map(String::as_str))
            })
            .collect(),
        (stt || crate::meeting::config::is_local(
            &preferences.text("current_stt_provider"),
            &preferences.text("current_stt_model"),
        )) && (llm || preferences.text("current_llm_provider") == "apple_foundation"),
    ))
}

/// Writes `key` only while it still holds `original` (`None`: absent), else affects no row,
/// which fails the transaction's expected row count.
fn compare_and_set(key: &str, value: &Value, original: Option<&str>) -> TransactionStatement {
    TransactionStatement {
        sql: "INSERT INTO app_settings (id,value_json,updated_at) SELECT ?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE (SELECT value_json FROM app_settings WHERE id=?1) IS ?3 ON CONFLICT(id) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at".into(),
        params: vec![json!(key), json!(value.to_string()), json!(original)],
        expected_rows_affected: Some(1),
    }
}

/// Shipping's `shouldUseHostedLlm`: the saved language model is missing, unknown, or its
/// provider lacks a required base URL or API key.
async fn uses_hosted_llm(
    services: &ProviderServices,
    preferences: &crate::meeting::config::Preferences,
) -> bool {
    let provider = preferences.text("current_llm_provider");
    if provider == "scaleway" {
        return false;
    }
    if provider.is_empty() || preferences.text("current_llm_model").is_empty() {
        return true;
    }
    // The native app's on-device language model, which shipping's list lacks.
    if provider == "local" {
        return false;
    }
    let Some(info) = provider_catalog::LLM
        .iter()
        .find(|info| info.id == provider)
    else {
        return true;
    };
    let blocked = |base: &str, key: &str| {
        info.needs_base_url && base.trim().is_empty() || info.needs_api_key && key.trim().is_empty()
    };
    if !blocked(info.base_url, "") {
        return false;
    }
    let config = preferences.provider(ProviderKind::Llm, &provider);
    let base = config["base_url"]
        .as_str()
        .filter(|base| !base.is_empty())
        .unwrap_or(info.base_url)
        .to_owned();
    match (services.secret)(ProviderKind::Llm, provider).await {
        Ok(key) => blocked(
            &base,
            &key.unwrap_or_else(|| config["api_key"].as_str().unwrap_or_default().into()),
        ),
        Err(_) => true,
    }
}

#[derive(Clone, Default)]
struct Snapshot {
    values: BTreeMap<String, String>,
    parsed: BTreeMap<String, Value>,
    legacy: Value,
    /// The provider keys `managed_settings.json` pins on this device.
    managed: std::collections::BTreeSet<String>,
    /// `managed_settings.json` sets `intelligence_disabled`, turning AI summaries and chat off.
    intelligence_off: bool,
}

fn failure(message: impl ToString) -> ServiceError {
    ServiceError::Failed(message.to_string().into())
}

fn is_private_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        // RFC 6598 CGNAT / tailnet range (`100.64.0.0/10`)
        || (a == 100 && (64..=127).contains(&b))
}

fn is_private_ipv6(ip: std::net::Ipv6Addr) -> bool {
    if ip.is_loopback() {
        return true;
    }
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_private_ipv4(mapped);
    }
    let first = ip.segments()[0];
    // ULA (`fc00::/7`) or unicast link-local (`fe80::/10`)
    (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
}

/// Hosts where plaintext HTTP never leaves the machine or local network:
/// loopback, RFC 1918, link-local, CGNAT/tailnet, IPv6 ULA/link-local,
/// IPv4-mapped private addresses, and mDNS `.local` names.
pub(crate) fn is_private_network_host(host: &str) -> bool {
    let trimmed = host.trim().trim_end_matches('.');
    let lower = trimmed.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return true;
    }
    if lower.ends_with(".local") && lower.len() > ".local".len() {
        return true;
    }
    let unbracketed = lower
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(&lower);
    if let Ok(ip) = unbracketed.parse::<std::net::Ipv4Addr>() {
        return is_private_ipv4(ip);
    }
    if let Ok(ip) = unbracketed.parse::<std::net::Ipv6Addr>() {
        return is_private_ipv6(ip);
    }
    false
}

pub(crate) fn is_private_network_url(url: &reqwest::Url) -> bool {
    url.host_str().is_some_and(is_private_network_host)
}

fn api_key_required(kind: ProviderKind, provider: &str) -> bool {
    catalog(kind)
        .iter()
        .find(|info| info.id == provider)
        .is_none_or(|info| info.needs_api_key)
}

fn needs_keyring_check(kind: ProviderKind, provider: &str, base: &str) -> bool {
    !api_key_required(kind, provider)
        && reqwest::Url::parse(base)
            .is_ok_and(|url| url.scheme() == "http" && !is_private_network_url(&url))
}

impl Snapshot {
    fn choice(&self, key: &str) -> String {
        self.parsed
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    /// Matches `Preferences::provider` / `read_stored_credential`: dedicated `ai_provider:` row
    /// takes precedence over `legacy_settings_document.ai.<kind>.<provider>`.
    fn provider_config_value(&self, kind: ProviderKind, provider: &str) -> Option<&Value> {
        if let Some(row) = self
            .parsed
            .get(&format!("ai_provider:{}:{provider}", kind.key()))
        {
            return Some(row);
        }
        self.legacy
            .get("ai")
            .and_then(|ai| ai.get(kind.key()))
            .and_then(|section| section.get(provider))
            .filter(|value| value.is_object())
    }

    fn provider_api_key(&self, kind: ProviderKind, provider: &str) -> Option<String> {
        self.provider_config_value(kind, provider)
            .and_then(|value| value["api_key"].as_str())
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_owned)
    }

    fn has_stored_api_key(&self, kind: ProviderKind, provider: &str) -> bool {
        self.provider_api_key(kind, provider).is_some()
    }

    fn statements(
        &self,
        kind: ProviderKind,
        provider: &str,
        model: &str,
        base: &str,
        has_api_key: bool,
    ) -> Result<Vec<TransactionStatement>> {
        if provider.is_empty()
            || provider.len() > 128
            || !provider
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
            // Shipping saves a transcription provider before its model is chosen.
            || (kind == ProviderKind::Llm && model.trim().is_empty())
            || model.len() > 512
        {
            return Err(failure("Enter a provider ID and model name."));
        }
        if provider == "local" {
            return Err(failure("Start local models in Settings > Intelligence."));
        }
        if provider == "local_file" && model == "local-file" {
            return Err(failure("Choose a .bin model"));
        }
        let key = format!("ai_provider:{}:{provider}", kind.key());
        let config = self.provider_config(kind, provider, &key, base, has_api_key, false)?;
        let mut values = vec![
            (format!("current_{}_provider", kind.key()), json!(provider)),
            (format!("current_{}_model", kind.key()), json!(model.trim())),
        ];
        // When a provider is configured only via `legacy_settings_document`, do not create a new
        // dedicated `ai_provider:` row on a model/provider choice save: an empty-`api_key` row
        // would shadow and disable the legacy credential, and copying it would duplicate the
        // secret into a second row.
        let legacy_only =
            !self.values.contains_key(&key) && self.provider_config_value(kind, provider).is_some();
        if !legacy_only {
            values.push((key, config));
        }
        // Effort support differs per model, so shipping resets it with every choice.
        if kind == ProviderKind::Llm {
            values.push(("current_llm_reasoning_effort".into(), json!("default")));
        }
        Ok(values
            .into_iter()
            .map(|(key, value)| self.upsert(key, value))
            .collect())
    }

    /// Saves one provider's row (base URL) without changing the active provider.
    fn provider_statement(
        &self,
        kind: ProviderKind,
        provider: &str,
        base: &str,
        has_api_key: bool,
        clear_inline_key: bool,
    ) -> Result<TransactionStatement> {
        let key = format!("ai_provider:{}:{provider}", kind.key());
        let config =
            self.provider_config(kind, provider, &key, base, has_api_key, clear_inline_key)?;
        Ok(self.upsert(key, config))
    }

    /// The stored row with `base_url` replaced, in shipping's `{type, base_url, api_key}`
    /// shape; keys live in the keyring, so `api_key` stays empty unless preserving an existing
    /// inline/legacy credential. Unknown fields are kept.
    fn provider_config(
        &self,
        kind: ProviderKind,
        provider: &str,
        key: &str,
        base: &str,
        has_api_key: bool,
        clear_inline_key: bool,
    ) -> Result<Value> {
        if !base.is_empty() {
            if provider == "scaleway" && !owhisper_client::ScalewayAdapter::is_valid_base(base) {
                return Err(failure("Use the HTTPS endpoint at api.scaleway.ai."));
            }
            let url = reqwest::Url::parse(base).map_err(|_| failure("Invalid provider URL"))?;
            let allow_http =
                is_private_network_url(&url) || (!api_key_required(kind, provider) && !has_api_key);
            if (url.scheme() != "https" && !(allow_http && url.scheme() == "http"))
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err(failure(
                    "Use HTTPS, or HTTP on a local network, without embedded credentials.",
                ));
            }
        }
        let mut config: Value = match self.values.get(key) {
            Some(value) => serde_json::from_str(value).map_err(failure)?,
            None => self
                .provider_config_value(kind, provider)
                .cloned()
                .unwrap_or_else(|| json!({})),
        };
        let object = config.as_object_mut().ok_or_else(|| {
            failure("Stored provider configuration is malformed; it was preserved.")
        })?;
        object.insert("base_url".into(), json!(base));
        object.entry("type").or_insert(json!(kind.key()));
        if clear_inline_key {
            object.insert("api_key".into(), json!(""));
        } else {
            object.entry("api_key").or_insert(json!(""));
        }
        Ok(config)
    }

    /// Shipping's BYO-model choice: the provider, its single model and the checked file, saved
    /// together.
    fn local_file_statements(&self, path: &str) -> Vec<TransactionStatement> {
        [
            ("current_stt_provider", json!("local_file")),
            ("current_stt_model", json!("local-file")),
            ("local_stt_model_path", json!(path)),
        ]
        .into_iter()
        .map(|(key, value)| self.upsert(key.into(), value))
        .collect()
    }

    fn upsert(&self, key: String, value: Value) -> TransactionStatement {
        compare_and_set(&key, &value, self.values.get(&key).map(String::as_str))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Operation {
    Loading,
    Saving,
}

/// `ProviderLobeIcon` / `ProviderBrandImage`: logos without their own colors take the text
/// color, like shipping's `currentColor` icons and brand filter.
pub(super) fn provider_logo(info: &ProviderInfo, size: f32, colors: &Theme) -> gpui::AnyElement {
    let tinted = |path: SharedString| {
        gpui::svg()
            .path(path)
            .size(px(size))
            .flex_shrink_0()
            .text_color(colors.foreground)
            .into_any_element()
    };
    let image = |path: SharedString| {
        gpui::img(path)
            .size(px(size))
            .flex_shrink_0()
            .into_any_element()
    };
    let lobe = SharedString::from(format!("product/providers/{}.svg", info.id));
    if let Some(bytes) = super::assets::load(&lobe) {
        let mono = bytes.windows(12).any(|window| window == b"currentColor");
        return if mono { tinted(lobe) } else { image(lobe) };
    }
    if let Some((id, path, _)) = super::assets::BRAND_IMAGES
        .iter()
        .find(|(id, _, _)| *id == info.id)
    {
        let path = SharedString::from(*path);
        let keeps_color = matches!(*id, "alebex" | "meta");
        return if path.ends_with(".svg") && !keeps_color {
            tinted(path)
        } else {
            image(path)
        };
    }
    if info.id == "soniqo" {
        return tinted("product/AudioWaveformIcon.svg".into());
    }
    div()
        .size(px(size + 4.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(radius::SM)
        .bg(colors.border)
        .text_size(px(10.))
        .font_weight(FontWeight::SEMIBOLD)
        .child(info.name.chars().next().unwrap_or_default().to_string())
        .into_any_element()
}

fn catalog(kind: ProviderKind) -> &'static [ProviderInfo] {
    match kind {
        ProviderKind::Stt => provider_catalog::STT,
        ProviderKind::Llm => provider_catalog::LLM,
    }
}

/// Subscription twins of API providers stay out of the list unless searched for
/// (`settings/ai/llm/subscriptions/twins.ts`).
fn folded(kind: ProviderKind, id: &str) -> bool {
    kind == ProviderKind::Llm && matches!(id, "chatgpt" | "claude" | "grok" | "kimi_code")
}

/// What a provider being added needs before it can be saved.
fn missing_field(
    kind: ProviderKind,
    provider: &str,
    base: &str,
    secret: &str,
) -> Option<&'static str> {
    let info = catalog(kind).iter().find(|info| info.id == provider)?;
    if info.needs_base_url && base.is_empty() {
        Some("Enter a base URL.")
    } else if info.needs_api_key && secret.trim().is_empty() {
        Some("Enter an API key.")
    } else {
        None
    }
}

fn is_local_stt_provider(kind: ProviderKind, provider: &str) -> bool {
    kind == ProviderKind::Stt && matches!(provider, "soniqo" | "apple_speech" | "local_file")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReloadRestore {
    None,
    All,
    PreserveDirtyCard,
}

/// What a save submitted, so only those edits become clean.
#[derive(Clone, Copy)]
enum Saved {
    Choice,
    Card {
        provider: &'static str,
        wrote_secret: bool,
    },
    Effort,
}

/// `settings/ai/{stt,llm}`: "Model" plus the provider cards. Choices save as one
/// compare-and-swap transaction; API keys go to the system keyring.
#[derive(Clone, Default)]
struct FetchedModels {
    signature: String,
    request_id: u64,
    models: Vec<super::provider_models::ModelEntry>,
    loading: bool,
    loaded: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum SubscriptionStatus {
    Disconnected,
    /// Settings were cleared during a partial disconnect, but a credential remains in secure
    /// storage (or could not be verified deleted) so the user can retry Disconnect to remove it.
    CleanupRequired,
    Connected,
    Outdated,
    NeedsReauth(String),
}

struct ActiveSubscriptionConnect {
    provider_id: &'static str,
    provider_name: &'static str,
    generation: u64,
    cancel: CancellationToken,
    phase: ConnectPhase,
    error: Option<String>,
}

enum ConnectPhase {
    Starting,
    AwaitingCode {
        session: CodeConnectSession,
        listening_loopback: bool,
        #[cfg(test)]
        loopback_port: Option<u16>,
        show_paste_input: bool,
        exchanging: bool,
    },
    AwaitingDevice {
        session: DeviceConnectSession,
        copied: bool,
    },
    AwaitingApiKey {
        docs_url: &'static str,
    },
    /// Keyring and database commit has started; cancellation is no longer safe.
    Saving,
    /// Restoring the prior settings row after a failed credential save left settings dirty.
    Repairing,
    /// An issued credential could not finish saving locally; retrying saves it without
    /// re-exchanging the authorization code. When `settings_dirty` is true, rolling back the
    /// settings row also failed, so the user must retry saving or explicitly restore settings.
    SaveRetry {
        pending: subscription::PendingSubscriptionSave,
        settings_dirty: bool,
    },
}

const SUBSCRIPTION_PROVIDERS: [&str; 5] =
    ["claude", "chatgpt", "grok", "github_copilot", "kimi_code"];

fn subscription_info(provider_id: &str) -> Option<&'static ProviderInfo> {
    provider_catalog::LLM
        .iter()
        .find(|info| info.id == provider_id && info.subscription)
}

fn subscription_card_host(provider_id: &'static str, query_empty: bool) -> &'static str {
    if query_empty {
        match provider_id {
            "chatgpt" => "openai",
            "claude" => "anthropic",
            "grok" => "xai",
            "kimi_code" => "moonshot",
            _ => provider_id,
        }
    } else {
        provider_id
    }
}

fn subscription_description(provider_id: &str) -> &'static str {
    match provider_id {
        "claude" => "Uses your Claude Pro or Max plan. No Anthropic API key needed.",
        "chatgpt" => {
            "Uses your ChatGPT plan through Sign in with ChatGPT. Anarlog's usage shows in ChatGPT Settings → Usage."
        }
        "grok" => "Uses your SuperGrok or X Premium+ plan through xAI's subscription sign-in.",
        "github_copilot" => {
            "Uses your GitHub Copilot plan. Approve the device code in your browser."
        }
        "kimi_code" => "Uses your Kimi Code membership with a coding API key.",
        _ => "Uses your existing subscription.",
    }
}

pub struct ProviderView {
    services: ProviderServices,
    kind: ProviderKind,
    snapshot: Option<Snapshot>,
    on_device: Option<crate::meeting::config::OnDeviceStatus>,
    on_device_loading: bool,
    /// An on-device model picked in the menu that is downloading, used once it is on disk.
    downloading: Option<String>,
    /// A provider picked in the menu until its choice is saved, or until a language model
    /// is entered for it. It is not an unsaved edit: leaving drops it, as in shipping.
    draft: Option<&'static str>,
    /// Each provider's last model this session, per kind (shipping's `lastSelectedModelsRef`),
    /// paired with whether that choice came from a discovered/preset catalog.
    remembered: std::collections::HashMap<(ProviderKind, String), (String, bool)>,
    /// Tracks whether each provider's persisted model came from clicking a catalog entry rather
    /// than restoring an existing row or typing a custom ID, independent of text-entry UI mode.
    saved_from_catalog: std::collections::HashMap<(ProviderKind, String), bool>,
    /// A choice to save once the load or save in flight finishes.
    queued: bool,
    model: Entity<TextInput>,
    search: Entity<TextInput>,
    menu: bool,
    model_menu: bool,
    manual_model: bool,
    effort_menu: bool,
    expanded: Option<&'static str>,
    /// The provider picked in Add model, an open card that isn't saved until its fields are.
    /// Cancel, closing its card or leaving its tab drops it.
    adding: Option<&'static str>,
    base: Entity<TextInput>,
    secret: Entity<TextInput>,
    subscription_input: Entity<TextInput>,
    subscription_secret_input: Entity<TextInput>,
    subscription_states: std::collections::HashMap<&'static str, SubscriptionStatus>,
    subscription_state_epochs: std::collections::HashMap<&'static str, u64>,
    subscription_connect: Option<ActiveSubscriptionConnect>,
    connect_generation: u64,
    antigravity: antigravity::Card,
    oauth_endpoints: OAuthEndpoints,
    chatgpt_callback_port: u16,
    /// Unsaved edits to the model choice and to the expanded card, which save separately.
    dirty_choice: bool,
    dirty_card: bool,
    fetched_models: std::collections::HashMap<(ProviderKind, String), FetchedModels>,
    discovery_seq: u64,
    secret_revisions: std::collections::HashMap<(ProviderKind, String), u64>,
    generation: u64,
    model_lists_open: CancellationToken,
    window_hidden: bool,
    operation: Option<Operation>,
    pending_reload: Option<ReloadRestore>,
    status: String,
    _subscriptions: Vec<Subscription>,
}

impl Drop for ProviderView {
    fn drop(&mut self) {
        self.model_lists_open.cancel();
        self.antigravity.stop();
        if let Some(active) = self.subscription_connect.take()
            && !matches!(active.phase, ConnectPhase::Saving | ConnectPhase::Repairing)
        {
            active.cancel.cancel();
        }
    }
}

impl ProviderView {
    /// The Transcription and Intelligence pages are no longer shown: a pending model list check
    /// is dropped and one in flight is abandoned, though an abandoned request still counts as the
    /// day's check.
    pub fn hide(&mut self) {
        self.model_lists_open.cancel();
    }

    /// While the main window is hidden or inactive, which also covers app hiding and
    /// minimizing, no check starts, even if a background change re-selects this page. Activating
    /// the window again lifts this.
    pub fn set_window_hidden(&mut self, hidden: bool) {
        self.window_hidden = hidden;
        if hidden {
            self.hide();
        }
    }

    /// Shows `kind`'s page, starting from the saved choice unless edits are unsaved.
    pub fn select_kind(&mut self, kind: ProviderKind, cx: &mut Context<Self>) {
        if self.has_unsaved(cx) {
            return;
        }
        if self.kind != kind {
            self.kind = kind;
            self.expanded = None;
            self.adding = None;
            if kind != ProviderKind::Llm {
                self.cancel_subscription_connect(cx);
            }
        }
        self.menu = false;
        self.model_menu = false;
        self.manual_model = false;
        self.effort_menu = false;
        self.refresh_on_device(cx);
        self.refresh_model_catalog(cx);
        if kind == ProviderKind::Llm {
            self.refresh_antigravity(cx);
        }
        let active = self.provider();
        if !active.is_empty() {
            self.ensure_models(active, false, cx);
        }
        // A model picked to download keeps its provider until the download ends.
        if self.downloading.is_none() {
            self.restore_choice(cx);
        }
        self.restore_card(cx);
    }

    /// Checks for newer model lists while a list is on screen, at most once a day.
    fn refresh_model_catalog(&mut self, cx: &mut Context<Self>) {
        if self.window_hidden {
            return;
        }
        if self.model_lists_open.is_cancelled() {
            self.model_lists_open = CancellationToken::new();
        }
        let open = self.model_lists_open.clone();
        let Ok(reply) = self.services.runtime.service(move |_| async move {
            Ok(super::catalog_remote::refresh_if_due(&open).await)
        }) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            if matches!(reply.receive().await, Ok(true)) {
                let _ = this.update(cx, |_, cx| cx.notify());
            }
        })
        .detach();
    }

    pub fn new(services: ProviderServices, cx: &mut Context<Self>) -> Self {
        let model = cx.new(|cx| {
            TextInput::new(crate::i18n::t("Select a model", cx), cx)
                .inline()
                .label(crate::i18n::t("Model", cx))
        });
        let search =
            cx.new(|cx| TextInput::new(crate::i18n::t("Search providers...", cx), cx).inline());
        let base = cx.new(|cx| {
            TextInput::new(crate::i18n::t("Base URL", cx), cx).label(crate::i18n::t("Base URL", cx))
        });
        let secret = cx.new(|cx| {
            TextInput::new(crate::i18n::t("Enter your API key", cx), cx)
                .secret()
                .label(crate::i18n::t("API Key", cx))
        });
        let subscription_input = cx.new(|cx| TextInput::new("Paste the authorization code", cx));
        let subscription_secret_input =
            cx.new(|cx| TextInput::new("Kimi Code API key", cx).secret());
        let mut subscriptions: Vec<Subscription> = [&model, &base, &secret]
            .into_iter()
            .map(|input| {
                cx.subscribe(input, |this, input, event, cx| match event {
                    InputEvent::Changed => {
                        if input == this.model {
                            this.dirty_choice = true;
                            this.manual_model = true;
                        } else {
                            this.dirty_card = true;
                        }
                        this.generation = this.generation.wrapping_add(1);
                        cx.notify();
                    }
                    InputEvent::Submitted if input == this.model => this.save_choice(cx),
                    InputEvent::Submitted => this.save_provider(cx),
                    InputEvent::Rejected => {}
                })
            })
            .collect();
        for input in [&subscription_input, &subscription_secret_input] {
            subscriptions.push(cx.subscribe(input, |this, _, event, cx| match event {
                InputEvent::Changed => cx.notify(),
                InputEvent::Submitted => this.submit_subscription_input(cx),
                InputEvent::Rejected => {}
            }));
        }
        subscriptions.push(cx.subscribe(&search, |_, _, _: &InputEvent, cx| cx.notify()));
        subscriptions.push(cx.observe_global::<crate::i18n::LocaleState>(|this, cx| {
            let model_ph = crate::i18n::t("Select a model", cx);
            let model_label = crate::i18n::t("Model", cx);
            this.model.update(cx, |input, _| {
                input.set_placeholder(model_ph);
                input.set_label(model_label);
            });
            let search_ph = crate::i18n::t("Search providers...", cx);
            this.search
                .update(cx, |input, _| input.set_placeholder(search_ph));
            let base_ph = crate::i18n::t("Base URL", cx);
            this.base.update(cx, |input, _| {
                input.set_placeholder(base_ph);
                input.set_label(base_ph);
            });
            let secret_ph = crate::i18n::t("Enter your API key", cx);
            let secret_label = crate::i18n::t("API Key", cx);
            this.secret.update(cx, |input, _| {
                input.set_placeholder(secret_ph);
                input.set_label(secret_label);
            });
            cx.notify();
        }));
        let mut view = Self {
            services,
            kind: ProviderKind::Stt,
            snapshot: None,
            on_device: None,
            on_device_loading: false,
            downloading: None,
            draft: None,
            remembered: Default::default(),
            saved_from_catalog: std::collections::HashMap::new(),
            queued: false,
            model,
            search,
            menu: false,
            model_menu: false,
            manual_model: false,
            effort_menu: false,
            expanded: None,
            adding: None,
            base,
            secret,
            subscription_input,
            subscription_secret_input,
            subscription_states: std::collections::HashMap::new(),
            subscription_state_epochs: std::collections::HashMap::new(),
            subscription_connect: None,
            connect_generation: 0,
            antigravity: Default::default(),
            oauth_endpoints: OAuthEndpoints::default(),
            chatgpt_callback_port: 0,
            dirty_choice: false,
            dirty_card: false,
            fetched_models: std::collections::HashMap::new(),
            discovery_seq: 0,
            secret_revisions: std::collections::HashMap::new(),
            generation: 0,
            model_lists_open: CancellationToken::new(),
            window_hidden: false,
            operation: None,
            pending_reload: None,
            status: String::new(),
            _subscriptions: subscriptions,
        };
        view.reload(ReloadRestore::All, cx);
        view
    }

    fn is_subscription_saving(&self) -> bool {
        self.subscription_connect.as_ref().is_some_and(|active| {
            matches!(active.phase, ConnectPhase::Saving | ConnectPhase::Repairing)
        })
    }

    fn has_dirty_subscription_settings(&self) -> bool {
        self.subscription_connect.as_ref().is_some_and(|active| {
            matches!(
                active.phase,
                ConnectPhase::Repairing
                    | ConnectPhase::SaveRetry {
                        settings_dirty: true,
                        ..
                    }
            )
        })
    }

    fn has_pending_subscription_save(&self) -> bool {
        self.subscription_connect.as_ref().is_some_and(|active| {
            matches!(
                active.phase,
                ConnectPhase::Saving | ConnectPhase::Repairing | ConnectPhase::SaveRetry { .. }
            )
        })
    }

    fn bump_subscription_state_epoch(&mut self, provider_id: &'static str) {
        let entry = self
            .subscription_state_epochs
            .entry(provider_id)
            .or_insert(0);
        *entry = entry.wrapping_add(1);
    }

    fn merge_reload_restore(a: ReloadRestore, b: ReloadRestore) -> ReloadRestore {
        match (a, b) {
            (ReloadRestore::All, _) | (_, ReloadRestore::All) => ReloadRestore::All,
            (ReloadRestore::PreserveDirtyCard, _) | (_, ReloadRestore::PreserveDirtyCard) => {
                ReloadRestore::PreserveDirtyCard
            }
            (ReloadRestore::None, ReloadRestore::None) => ReloadRestore::None,
        }
    }

    fn drain_pending_work(&mut self, cx: &mut Context<Self>) {
        if self.operation.is_some() {
            return;
        }
        if let Some(mut restore) = self.pending_reload.take() {
            if restore == ReloadRestore::All && self.has_unsaved(cx) {
                restore = ReloadRestore::PreserveDirtyCard;
            }
            self.reload(restore, cx);
            return;
        }
        self.save_queued(cx);
    }

    fn has_unsaved_card_edits(&self, cx: &gpui::App) -> bool {
        self.dirty_card
            || self.base.read(cx).buffer.text
                != self
                    .expanded
                    .map(|id| self.stored_base(id))
                    .unwrap_or_default()
            || !self.secret.read(cx).buffer.text.is_empty()
            || [&self.base, &self.secret]
                .into_iter()
                .any(|input| input.read(cx).buffer.marked.is_some())
    }

    pub fn has_unsaved(&self, cx: &gpui::App) -> bool {
        self.has_unsaved_besides_adding(cx) || self.has_unsaved_card_typing(cx)
    }

    /// Unsaved edits that keep Settings open: a provider being added isn't one, since leaving
    /// drops it.
    pub fn has_unsaved_besides_adding(&self, cx: &gpui::App) -> bool {
        self.dirty_choice
            || (self.adding.is_none() && self.has_unsaved_card_typing(cx))
            || self.queued
            || self.operation == Some(Operation::Saving)
            || self.has_pending_subscription_save()
            || self.model.read(cx).buffer.marked.is_some()
    }

    fn has_unsaved_card_typing(&self, cx: &gpui::App) -> bool {
        self.dirty_card
            || [&self.base, &self.secret]
                .into_iter()
                .any(|input| input.read(cx).buffer.marked.is_some())
    }

    /// Reloads the saved choice after something else saved it, such as an on-device model's
    /// Use, keeping what is typed into a card.
    pub fn reload_saved(&mut self, cx: &mut Context<Self>) {
        if self.dirty_choice
            || self.queued
            || self.downloading.is_some()
            || self.model.read(cx).buffer.marked.is_some()
        {
            self.refresh_on_device(cx);
        } else {
            self.reload(ReloadRestore::PreserveDirtyCard, cx);
        }
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        // A model picked to download keeps its provider on screen until the download ends.
        if !self.has_unsaved(cx) && self.downloading.is_none() {
            self.reload(ReloadRestore::All, cx);
        } else {
            self.refresh_on_device(cx);
        }
    }

    fn refresh_on_device(&mut self, cx: &mut Context<Self>) {
        if self.on_device_loading {
            return;
        }
        self.on_device_loading = true;
        let on_device = (self.services.on_device)();
        cx.spawn(async move |this, cx| {
            let status = on_device.await;
            let _ = this.update(cx, |this, cx| {
                this.on_device = Some(status);
                this.on_device_loading = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn reload(&mut self, restore: ReloadRestore, cx: &mut Context<Self>) {
        let restore = match self.pending_reload.take() {
            Some(pending) => Self::merge_reload_restore(pending, restore),
            None => restore,
        };
        if self.operation.is_some() {
            self.pending_reload = Some(restore);
            return;
        }
        self.operation = Some(Operation::Loading);
        self.on_device_loading = true;
        let generation = self.generation;
        let reload_sub_epochs = self.subscription_state_epochs.clone();
        let cleanup_providers: Vec<&'static str> = self
            .subscription_states
            .iter()
            .filter_map(|(&provider_id, state)| {
                matches!(state, SubscriptionStatus::CleanupRequired).then_some(provider_id)
            })
            .collect();
        let secret_reader = self.services.secret.clone();
        let runtime = self.services.runtime.clone();
        let reload = move |shutdown: CancellationToken| async move {
            let snapshot = runtime
                .read(shutdown, |services| async move {
                    let rows = services.executor.execute("SELECT id,value_json FROM app_settings WHERE (id LIKE 'ai_provider:%' OR id IN ('legacy_settings_document','current_stt_provider','current_stt_model','local_stt_model_path','current_llm_provider','current_llm_model','current_llm_reasoning_effort')) AND length(CAST(value_json AS BLOB)) <= 524288 LIMIT 256".into(), vec![]).await.map_err(failure)?;
                    let mut values = BTreeMap::new();
                    let mut parsed = BTreeMap::new();
                    let mut legacy = Value::Null;
                    for row in &rows {
                        let id = row["id"].as_str().ok_or_else(|| failure("Invalid setting ID"))?;
                        let raw = row["value_json"]
                            .as_str()
                            .ok_or_else(|| failure("Invalid setting value"))?;
                        if id == "legacy_settings_document" {
                            legacy = serde_json::from_str(raw).unwrap_or(Value::Null);
                        } else {
                            let value = serde_json::from_str(raw).map_err(failure)?;
                            values.insert(id.to_owned(), raw.to_owned());
                            parsed.insert(id.to_owned(), value);
                        }
                    }
                    let managed = services
                        .executor
                        .execute("SELECT id FROM managed_app_settings WHERE id LIKE 'ai_provider:%' OR id IN ('current_stt_provider','current_stt_model','current_llm_provider','current_llm_model')".into(), vec![])
                        .await
                        .map_err(failure)?
                        .iter()
                        .filter_map(|row| row["id"].as_str().map(str::to_owned))
                        .collect();
                    let intelligence_off = !services
                        .executor
                        .execute("SELECT 1 FROM managed_app_settings WHERE id = 'intelligence_disabled' AND value_json = 'true'".into(), vec![])
                        .await
                        .map_err(failure)?
                        .is_empty();
                    Ok(Snapshot {
                        values,
                        parsed,
                        legacy,
                        managed,
                        intelligence_off,
                    })
                })?
                .receive()
                .await?;
            let active_llm = snapshot.choice("current_llm_provider");
            let mut sub_states = std::collections::HashMap::new();
            for provider_id in SUBSCRIPTION_PROVIDERS {
                let config = snapshot.provider_config_value(ProviderKind::Llm, provider_id);
                let has_settings = config.is_some();
                let keyring_read = secret_reader(ProviderKind::Llm, provider_id.to_owned()).await;
                let keyring_secret = keyring_read
                    .as_ref()
                    .ok()
                    .and_then(|value| value.as_deref())
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned);
                if !has_settings && active_llm != provider_id {
                    let state = if keyring_secret.is_some()
                        || (keyring_read.is_err() && cleanup_providers.contains(&provider_id))
                    {
                        SubscriptionStatus::CleanupRequired
                    } else {
                        SubscriptionStatus::Disconnected
                    };
                    sub_states.insert(provider_id, state);
                    continue;
                }
                let settings_key_value = config
                    .and_then(|value| value["api_key"].as_str())
                    .map(str::trim)
                    .filter(|key| !key.is_empty())
                    .map(str::to_owned);
                let raw_secret = keyring_secret.or(settings_key_value);
                let state = match raw_secret {
                    None => SubscriptionStatus::Disconnected,
                    Some(secret) if provider_id == "kimi_code" => {
                        if secret.is_empty() {
                            SubscriptionStatus::Disconnected
                        } else {
                            SubscriptionStatus::Connected
                        }
                    }
                    Some(secret) => match subscription::is_reauth_required(&secret) {
                        Some(reason) => SubscriptionStatus::NeedsReauth(reason),
                        None if provider_id == "chatgpt"
                            && subscription::parse(&secret).is_some_and(|credential| {
                                !subscription::chatgpt_plan::is_plan_credential(&credential)
                            }) =>
                        {
                            SubscriptionStatus::Outdated
                        }
                        None => SubscriptionStatus::Connected,
                    },
                };
                sub_states.insert(provider_id, state);
            }
            Ok((snapshot, sub_states))
        };
        let reply = self.services.runtime.service(move |services| async move {
            tokio::select! {
                biased;
                _ = services.shutdown_requested.cancelled() => Err(ServiceError::Cancelled),
                reload = reload(services.shutdown_requested.clone()) => reload,
            }
        });
        let on_device = (self.services.on_device)();
        cx.spawn(async move |this, cx| {
            let snapshot = async {
                match reply {
                    Ok(reply) => reply.receive().await,
                    Err(error) => Err(error),
                }
            };
            let (result, status) = futures::future::join(snapshot, on_device).await;
            let _ = this.update(cx, |this, cx| {
                this.operation = None;
                this.on_device = Some(status);
                this.on_device_loading = false;
                match result {
                    Ok((snapshot, sub_states)) => {
                        // Evaluate dirty card state against the previous snapshot before replacing it.
                        let card_dirty = this.has_unsaved_card_edits(cx);
                        let choice_dirty =
                            this.dirty_choice || this.model.read(cx).buffer.marked.is_some();
                        this.snapshot = Some(snapshot);
                        for (provider_id, state) in sub_states {
                            if this
                                .subscription_state_epochs
                                .get(provider_id)
                                .copied()
                                .unwrap_or(0)
                                == reload_sub_epochs.get(provider_id).copied().unwrap_or(0)
                            {
                                this.subscription_states.insert(provider_id, state);
                            }
                        }
                        match restore {
                            ReloadRestore::None => {}
                            ReloadRestore::All => {
                                if this.generation == generation
                                    && !this.queued
                                    && this.draft.is_none()
                                {
                                    this.restore(cx);
                                }
                            }
                            ReloadRestore::PreserveDirtyCard => {
                                if !this.queued && this.draft.is_none() {
                                    if !choice_dirty {
                                        this.restore_choice(cx);
                                    }
                                    if !card_dirty {
                                        this.restore_card(cx);
                                    }
                                }
                            }
                        }
                        if this
                            .draft
                            .is_some_and(|draft| this.current("provider") == draft)
                        {
                            this.draft = None;
                        }
                        if this.pending_reload.is_none() {
                            let active = this.provider();
                            if !active.is_empty() {
                                this.ensure_models(active, restore == ReloadRestore::None, cx);
                            }
                        }
                    }
                    Err(ServiceError::Cancelled) => {}
                    Err(error) => this.status = error.to_string(),
                }
                this.drain_pending_work(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Whether `managed_settings.json` pins `key` on this device.
    fn managed(&self, key: &str) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.managed.contains(key))
    }

    /// Whether the policy pins this page's model. Picking another provider would change it too.
    fn model_locked(&self) -> bool {
        self.managed(&format!("current_{}_model", self.kind.key()))
    }

    /// Whether this page's provider can't change: the policy pins it or its model.
    fn provider_locked(&self) -> bool {
        self.model_locked() || self.managed(&format!("current_{}_provider", self.kind.key()))
    }

    /// Whether the policy pins `provider`'s endpoint.
    fn card_managed(&self, provider: &str) -> bool {
        self.managed(&format!("ai_provider:{}:{provider}", self.kind.key()))
    }

    fn current(&self, field: &str) -> String {
        self.snapshot
            .as_ref()
            .map(|snapshot| snapshot.choice(&format!("current_{}_{field}", self.kind.key())))
            .unwrap_or_default()
    }

    fn provider(&self) -> String {
        self.draft
            .map(str::to_owned)
            .unwrap_or_else(|| self.current("provider"))
    }

    /// The base URL stored for `provider`, else the catalog default.
    fn stored_base(&self, provider: &str) -> String {
        self.snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.provider_config_value(self.kind, provider))
            .and_then(|value| value["base_url"].as_str())
            .filter(|base| !base.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                catalog(self.kind)
                    .iter()
                    .find(|info| info.id == provider)
                    .map(|info| info.base_url.to_owned())
            })
            .unwrap_or_default()
    }

    fn configured(&self, provider: &str) -> bool {
        self.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot
                .values
                .contains_key(&format!("ai_provider:{}:{provider}", self.kind.key()))
        })
    }

    fn restore(&mut self, cx: &mut Context<Self>) {
        self.restore_choice(cx);
        self.restore_card(cx);
    }

    fn restore_choice(&mut self, cx: &mut Context<Self>) {
        let model = self.current("model");
        self.draft = None;
        self.manual_model = false;
        self.model.update(cx, |input, cx| input.set_text(model, cx));
        self.dirty_choice = false;
    }

    fn restore_card(&mut self, cx: &mut Context<Self>) {
        let base = self
            .expanded
            .map(|provider| self.stored_base(provider))
            .unwrap_or_default();
        let locked = self
            .expanded
            .is_some_and(|provider| self.card_managed(provider));
        self.base.update(cx, |input, cx| {
            input.set_text(base, cx);
            input.set_read_only(locked, cx);
        });
        self.secret
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        self.dirty_card = false;
    }

    fn is_local_model_installed(&self, model_id: &str) -> bool {
        self.on_device
            .as_ref()
            .is_some_and(|status| status.installed_stt_models.contains(model_id))
    }

    /// Whether picking `model` downloads it first: an on-device transcription model not on disk.
    fn downloads_on_pick(&self, provider: &str, model: &str) -> bool {
        is_local_stt_provider(self.kind, provider)
            && model != "local-file"
            && !self.is_local_model_installed(model)
    }

    fn download_percent(&self, model: &str) -> Option<u8> {
        match self.on_device.as_ref()?.stt_downloads.get(model)? {
            anlg_model_downloader::DownloadStatus::Downloading(percent) => Some(*percent),
            _ => None,
        }
    }

    /// A model picked in the menu: an on-device model that isn't on disk downloads first, and
    /// the rest are saved right away.
    fn pick_model(&mut self, model: String, cx: &mut Context<Self>) {
        let provider = self.provider();
        self.model_menu = false;
        if self.downloading.as_ref() != Some(&model) {
            self.replace_pending_pick(cx);
        }
        if self.kind == ProviderKind::Stt && provider == "local_file" && model == "local-file" {
            self.choose_model_file(cx);
        } else if self.downloads_on_pick(&provider, &model) {
            self.download_model(provider, model, cx);
        } else {
            self.use_model(provider, model, cx);
        }
        cx.notify();
    }

    /// A pick replaces a model still downloading from an earlier one, here or in a Settings
    /// that has since closed.
    fn replace_pending_pick(&mut self, cx: &mut Context<Self>) {
        self.downloading = None;
        if self.kind == ProviderKind::Stt {
            cx.default_global::<TranscriptionPicks>().0 += 1;
        }
    }

    fn use_model(&mut self, provider: String, model: String, cx: &mut Context<Self>) {
        self.manual_model = false;
        self.saved_from_catalog.insert((self.kind, provider), true);
        self.model.update(cx, |input, cx| input.set_text(model, cx));
        self.save_choice(cx);
    }

    /// Starts downloading `model` and checks on it each second. Once it is on disk it becomes
    /// the transcription model, unless another choice was made meanwhile. If Settings closes
    /// first, the model is still saved, unless the stored choice changed since this view read it.
    fn download_model(&mut self, provider: String, model: String, cx: &mut Context<Self>) {
        if self.downloading.as_ref() == Some(&model) {
            return;
        }
        let label = provider_catalog::stt_model_label(&model).to_owned();
        self.downloading = Some(model.clone());
        self.status.clear();
        // A download already started from the on-device list is followed, not restarted.
        if self.download_percent(&model).is_none() {
            cx.emit(DownloadModel(model.clone()));
        }
        let mut earlier_failure = match self
            .on_device
            .as_ref()
            .and_then(|status| status.stt_downloads.get(&model))
        {
            Some(anlg_model_downloader::DownloadStatus::Failed(error)) => Some(error.clone()),
            _ => None,
        };
        let pick = cx.default_global::<TranscriptionPicks>().0;
        let on_device = self.services.on_device.clone();
        let runtime = self.services.runtime.clone();
        let mut statements = self.snapshot.as_ref().and_then(|snapshot| {
            let has_api_key = snapshot.has_stored_api_key(ProviderKind::Stt, &provider);
            let base = self.stored_base(&provider);
            crate::log_err!(snapshot.statements(
                ProviderKind::Stt,
                &provider,
                &model,
                &base,
                has_api_key
            ))
        });
        cx.spawn(async move |this, cx| {
            // Checks without progress before giving up on a download that never started.
            let mut idle = 0;
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_secs(1))
                    .await;
                if this
                    .read_with(cx, |this, _| this.downloading.as_ref() != Some(&model))
                    .unwrap_or(false)
                {
                    return;
                }
                let status = on_device().await;
                let installed = status.installed_stt_models.contains(&model);
                let failed = match status.stt_downloads.get(&model) {
                    Some(anlg_model_downloader::DownloadStatus::Failed(error))
                        if earlier_failure.as_ref() != Some(error) =>
                    {
                        Some(error.clone())
                    }
                    Some(anlg_model_downloader::DownloadStatus::Downloading(_)) => {
                        earlier_failure = None;
                        idle = 0;
                        None
                    }
                    _ => {
                        idle += usize::from(!installed);
                        None
                    }
                };
                let gave_up = idle >= 10;
                let open = this
                    .update(cx, |this, cx| {
                        if this.downloading.as_ref() != Some(&model) {
                            return;
                        }
                        this.on_device = Some(status);
                        cx.notify();
                        if installed {
                            this.downloading = None;
                            this.status.clear();
                            if this.provider() == provider {
                                this.use_model(provider.clone(), model.clone(), cx);
                            }
                        } else if let Some(error) = &failed {
                            this.downloading = None;
                            this.status = format!("Couldn't download {label}: {error}");
                        } else if gave_up {
                            this.downloading = None;
                            this.status = format!("{label} didn't start downloading. Try again.");
                        }
                    })
                    .is_ok();
                // Settings closed with this pick waiting. The statements compare against the
                // stored choice this view read, so they roll back if another was saved since.
                if !open
                    && installed
                    && cx.update(|cx| cx.try_global::<TranscriptionPicks>().map(|picks| picks.0))
                        == Some(pick)
                    && let Some(statements) = statements.take()
                {
                    let saved = match runtime.submit(move |services| async move {
                        services
                            .executor
                            .execute_transaction(statements)
                            .await
                            .map_err(failure)?;
                        Ok(())
                    }) {
                        Ok(reply) => reply.receive().await,
                        Err(error) => Err(error),
                    };
                    if let Err(error) = saved {
                        tracing::error!(%error, "a downloaded transcription model was not saved");
                    }
                    return;
                }
                if installed || failed.is_some() || gave_up {
                    return;
                }
            }
        })
        .detach();
    }

    /// The download `model`'s pick asked for couldn't start.
    pub fn download_failed(&mut self, model: &str, error: String, cx: &mut Context<Self>) {
        if self.downloading.as_deref() == Some(model) {
            self.downloading = None;
            self.status = error;
            cx.notify();
        }
    }

    fn subscription_state(&self, provider: &str) -> SubscriptionStatus {
        if provider == crate::meeting::antigravity::PROVIDER {
            return self.antigravity.status();
        }
        self.subscription_states
            .get(provider)
            .cloned()
            .unwrap_or(SubscriptionStatus::Disconnected)
    }

    fn subscription_visible_in_menu(&self, provider: &str, current: &str) -> bool {
        provider == current
            || !matches!(
                self.subscription_state(provider),
                SubscriptionStatus::Disconnected | SubscriptionStatus::CleanupRequired
            )
    }

    fn provider_unavailable_reason(
        &self,
        kind: ProviderKind,
        provider: &ProviderInfo,
    ) -> Option<String> {
        if provider.id == crate::meeting::antigravity::PROVIDER && self.antigravity.managed_off {
            return Some(crate::meeting::antigravity::MANAGED_OFF.into());
        }
        if provider.subscription {
            return match self.subscription_state(provider.id) {
                SubscriptionStatus::Connected | SubscriptionStatus::Outdated => None,
                SubscriptionStatus::NeedsReauth(_) => Some(format!(
                    "Session expired. Reconnect {} below.",
                    provider.name
                )),
                SubscriptionStatus::Disconnected | SubscriptionStatus::CleanupRequired => Some(
                    format!("Connect {} below to use this subscription.", provider.name),
                ),
            };
        }
        match (kind, provider.id) {
            (ProviderKind::Stt, "soniqo") => match &self.on_device {
                Some(status) if status.soniqo_available => None,
                Some(_) => Some("Requires Apple Silicon.".into()),
                None => Some("Checking on-device availability…".into()),
            },
            (ProviderKind::Stt, "apple_speech") => match &self.on_device {
                Some(status) if status.apple_speech_available => None,
                Some(_) => Some("Requires macOS 26 or later.".into()),
                None => Some("Checking on-device availability…".into()),
            },
            (ProviderKind::Stt, "local_file") => {
                super::local::whisper::unavailable().map(str::to_owned)
            }
            (ProviderKind::Llm, "apple_foundation") => match &self.on_device {
                Some(status) => status.apple_foundation_unavailable.clone(),
                None => Some("Checking Apple Intelligence availability…".into()),
            },
            _ => None,
        }
    }

    /// Shipping's `handleProviderChange`: switches to `provider` with a model chosen for it and
    /// saves right away. A transcription provider with no model to default to is saved
    /// without one; a language model provider waits until one is entered.
    fn pick_provider(&mut self, provider: &'static str, cx: &mut Context<Self>) {
        self.menu = false;
        let current = self.current("provider");
        // While a save is in flight the stored choice is about to change, so picking it again
        // is a new choice to queue, not a no-op.
        if provider == current && self.operation.is_none() {
            self.replace_pending_pick(cx);
            self.restore(cx);
            self.ensure_models(provider.to_owned(), false, cx);
            cx.notify();
            return;
        }
        if let Some(info) = catalog(self.kind).iter().find(|info| info.id == provider)
            && let Some(reason) = self.provider_unavailable_reason(self.kind, info)
        {
            self.status = reason;
            cx.notify();
            return;
        }
        self.replace_pending_pick(cx);
        let model = self.next_model(provider, cx);
        // Without a downloaded model, Whisper uses the user's own file, as 1.4's BYO-model did.
        let own_file =
            self.kind == ProviderKind::Stt && provider == "local_file" && model == "local-file";
        let path = self.model_file_path();
        if own_file && !path.is_empty() {
            self.use_model_file(path.into(), cx);
            cx.notify();
            return;
        }
        // With nothing on disk, the provider is saved once a model picked here downloads, or
        // once Whisper's own file is chosen.
        if is_local_stt_provider(self.kind, provider) && (model.is_empty() || own_file) {
            self.draft = Some(provider);
            self.dirty_choice = false;
            self.manual_model = false;
            self.model
                .update(cx, |input, cx| input.set_text(String::new(), cx));
            self.model_menu = true;
            self.status = "Pick a model to download.".into();
            cx.notify();
            return;
        }
        let saved = self.current("model");
        if !current.is_empty() && !saved.is_empty() {
            let from_catalog = self
                .saved_from_catalog
                .get(&(self.kind, current.clone()))
                .copied()
                .unwrap_or(false);
            self.remembered
                .insert((self.kind, current), (saved, from_catalog));
        }
        self.draft = Some(provider);
        self.dirty_choice = false;
        self.manual_model = false;
        self.ensure_models(provider.to_owned(), false, cx);
        self.model
            .update(cx, |input, cx| input.set_text(model.clone(), cx));
        if self.kind == ProviderKind::Stt || !model.is_empty() {
            let next_from_catalog = self
                .remembered
                .get(&(self.kind, provider.to_owned()))
                .map(|(_, from_catalog)| *from_catalog)
                .unwrap_or_else(|| {
                    self.models(provider, cx)
                        .iter()
                        .any(|(id, _, disabled)| disabled.is_none() && id == &model)
                });
            self.saved_from_catalog
                .insert((self.kind, provider.to_owned()), next_from_catalog);
            self.save_choice(cx);
        } else {
            self.saved_from_catalog
                .insert((self.kind, provider.to_owned()), false);
            self.status = "Enter a model and press Return to use this provider.".into();
        }
        cx.notify();
    }

    fn model_file_path(&self) -> String {
        self.snapshot
            .as_ref()
            .map(|snapshot| snapshot.choice("local_stt_model_path"))
            .unwrap_or_default()
    }

    /// Shipping's BYO-model picker: a whisper.cpp model file chosen in the file dialog.
    fn choose_model_file(&mut self, cx: &mut Context<Self>) {
        let title = crate::i18n::t("Choose a transcription model", cx);
        let filter = crate::i18n::t("whisper.cpp models", cx);
        let current = std::path::PathBuf::from(self.model_file_path());
        cx.spawn(async move |this, cx| {
            let file = crate::platform::os::dialog(|| {
                let dialog = crate::platform::os::file_dialog()
                    .set_title(title)
                    .add_filter(filter, &["bin", "gguf"]);
                match current.parent().filter(|folder| folder.is_dir()) {
                    Some(folder) => dialog.set_directory(folder),
                    None => dialog,
                }
                .pick_file()
            })
            .await;
            if let Some(file) = file {
                let _ = this.update(cx, |this, cx| {
                    this.use_model_file(file.path().to_owned(), cx)
                });
            }
        })
        .detach();
    }

    /// Checks the file and starts whisper.cpp on it before saving it as the BYO-model choice,
    /// so a file that can't load is never saved.
    fn use_model_file(&mut self, path: std::path::PathBuf, cx: &mut Context<Self>) {
        if self.operation.is_some() || self.busy(cx) {
            self.status =
                "Wait for the current change to finish, then choose the model again.".into();
            cx.notify();
            return;
        }
        let Some(snapshot) = self.snapshot.clone() else {
            return;
        };
        let local = self.services.local.clone();
        let runtime = self.services.runtime.clone();
        let reply = self.services.runtime.service(move |_| async move {
            let file = super::local::whisper::inspect(&path)?;
            local(crate::meeting::config::LocalRequest {
                model: "local-file".into(),
                file: Some(file.path.clone()),
                batch: true,
            })
            .await?;
            let statements = snapshot.local_file_statements(&file.path.to_string_lossy());
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute_transaction(statements)
                        .await
                        .map_err(failure)?;
                    Ok(())
                })?
                .receive()
                .await
        });
        self.operation = Some(Operation::Saving);
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| {
                this.operation = None;
                match result {
                    Ok(()) => {
                        this.draft = None;
                        this.dirty_choice = false;
                        this.status = "Model file saved. Meetings are transcribed on this device after recording.".into();
                        this.reload(ReloadRestore::PreserveDirtyCard, cx);
                    }
                    Err(error) => {
                        this.status = format!(
                            "{}: {error}",
                            crate::i18n::t("Could not use the selected model", cx)
                        );
                        this.drain_pending_work(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn discovery_signature(&self, provider: &str, cx: &gpui::App) -> String {
        let base_url = if provider == "anarlog" {
            self.services.api_url.clone()
        } else {
            self.stored_base(provider)
        };
        let key_marker = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| {
                snapshot
                    .values
                    .get(&format!("ai_provider:{}:{provider}", self.kind.key()))
            })
            .cloned()
            .unwrap_or_default();
        let cloud_paid = provider == "anarlog" && super::account::is_paid(cx);
        let secret_rev = self
            .secret_revisions
            .get(&(self.kind, provider.to_owned()))
            .copied()
            .unwrap_or(0);
        let mut signature = if secret_rev == 0 {
            format!("{base_url}|{key_marker}|{cloud_paid}")
        } else {
            format!("{base_url}|{key_marker}|{cloud_paid}|{secret_rev}")
        };
        if self.kind == ProviderKind::Llm && subscription::is_subscription_provider(provider) {
            let sub_tag = match self.subscription_state(provider) {
                SubscriptionStatus::Disconnected => "disconnected",
                SubscriptionStatus::CleanupRequired => "cleanup_required",
                SubscriptionStatus::Connected => "connected",
                SubscriptionStatus::Outdated => "outdated",
                SubscriptionStatus::NeedsReauth(_) => "reauth",
            };
            signature.push('|');
            signature.push_str(sub_tag);
        }
        signature
    }

    fn has_fresh_models(&self, provider: &str, cx: &gpui::App) -> bool {
        if !super::provider_models::supports_live_models(self.kind, provider) {
            return true;
        }
        let signature = self.discovery_signature(provider, cx);
        self.fetched_models
            .get(&(self.kind, provider.to_owned()))
            .is_some_and(|slot| slot.loaded && slot.signature == signature)
    }

    /// The model `provider` starts with: its last model this session if still offered (or custom /
    /// restored without catalog provenance), else the first one offered, else its default
    /// (`getPreferredProviderModel` and `getDefaultSttModel`).
    fn next_model(&self, provider: &str, cx: &gpui::App) -> String {
        let models = self.models(provider, cx);
        let allow_unlisted = self.has_fresh_models(provider, cx)
            && models.is_empty()
            && (self.kind == ProviderKind::Llm || matches!(provider, "custom" | "nvidia"));
        self.remembered
            .get(&(self.kind, provider.to_owned()))
            .filter(|(model, from_catalog)| {
                (!*from_catalog && !is_local_stt_provider(self.kind, provider))
                    || allow_unlisted
                    || models
                        .iter()
                        .any(|(id, _, disabled_reason)| disabled_reason.is_none() && id == model)
            })
            .map(|(model, _)| model.clone())
            .or_else(|| {
                models
                    .iter()
                    .find(|(_, _, disabled_reason)| disabled_reason.is_none())
                    .map(|(id, ..)| id.clone())
            })
            .or_else(|| {
                (self.kind == ProviderKind::Stt && !is_local_stt_provider(self.kind, provider))
                    .then(|| provider_catalog::default_stt_model(provider))
                    .flatten()
                    .filter(|model| {
                        !super::catalog_remote::effective().is_retired(
                            super::catalog_remote::Kind::Stt,
                            provider,
                            model,
                        )
                    })
                    .map(str::to_owned)
            })
            .unwrap_or_default()
    }

    fn ensure_models(&mut self, provider: String, force: bool, cx: &mut Context<Self>) {
        let kind = self.kind;
        if provider.is_empty() || !super::provider_models::supports_live_models(kind, &provider) {
            return;
        }
        let base_url = if provider == "anarlog" {
            self.services.api_url.clone()
        } else {
            self.stored_base(&provider)
        };
        if provider == "scaleway" && !owhisper_client::ScalewayAdapter::is_valid_base(&base_url) {
            return;
        }
        let saved_api_key = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.provider_api_key(kind, &provider));
        let signature = self.discovery_signature(&provider, cx);
        if let Some(existing) = self.fetched_models.get(&(kind, provider.clone()))
            && !force
            && existing.signature == signature
            && (existing.loading || existing.loaded)
        {
            return;
        }
        self.discovery_seq = self.discovery_seq.wrapping_add(1);
        let request_id = self.discovery_seq;
        let entry = self
            .fetched_models
            .entry((kind, provider.clone()))
            .or_default();
        if entry.signature != signature {
            entry.models.clear();
            entry.loaded = false;
        }
        entry.signature = signature.clone();
        entry.request_id = request_id;
        entry.loading = true;

        let services = self.services.clone();
        let endpoints = self.oauth_endpoints.clone();
        let provider_for_task = provider.clone();
        let base_for_task = base_url;
        let reply = self
            .services
            .runtime
            .abandonable_service(move |runtime_services| async move {
                let (api_key, cloud_token, reauth_reason, retryable_failure) = if provider_for_task
                    == "anarlog"
                {
                    let token = (services.cloud)()
                        .await
                        .ok()
                        .map(|access| access.access_token)
                        .filter(|token| !token.is_empty());
                    (None, token, None, false)
                } else {
                    let raw_key = (services.secret)(kind, provider_for_task.clone())
                        .await
                        .ok()
                        .flatten()
                        .map(|key| key.trim().to_owned())
                        .filter(|key| !key.is_empty())
                        .or(saved_api_key);
                    if kind == ProviderKind::Llm
                        && subscription::is_oauth_provider(&provider_for_task)
                    {
                        match raw_key {
                            Some(raw) => {
                                match subscription::resolve_in_service(
                                    &services,
                                    &runtime_services,
                                    &provider_for_task,
                                    raw,
                                    &endpoints,
                                )
                                .await
                                {
                                    Ok(resolved) => (Some(resolved), None, None, false),
                                    Err(_) => {
                                        let reauth =
                                            (services.secret)(kind, provider_for_task.clone())
                                                .await
                                                .ok()
                                                .flatten()
                                                .and_then(|s| subscription::is_reauth_required(&s));
                                        let transient = reauth.is_none();
                                        (None, None, reauth, transient)
                                    }
                                }
                            }
                            None => (None, None, None, false),
                        }
                    } else {
                        (raw_key, None, None, false)
                    }
                };
                let fetched = if reauth_reason.is_some() || retryable_failure {
                    Vec::new()
                } else {
                    super::provider_models::fetch_models(
                        kind,
                        &provider_for_task,
                        &base_for_task,
                        api_key.as_deref(),
                        cloud_token.as_deref(),
                    )
                    .await
                };
                Ok((fetched, reauth_reason, retryable_failure))
            });
        cx.spawn(async move |this, cx| {
            let (models, reauth_reason, retryable_failure) = match reply {
                Ok(reply) => reply
                    .receive()
                    .await
                    .unwrap_or_else(|_| (Vec::new(), None, true)),
                Err(_) => (Vec::new(), None, true),
            };
            let _ = this.update(cx, |this, cx| {
                let current_request = this
                    .fetched_models
                    .get(&(kind, provider.clone()))
                    .is_some_and(|slot| {
                        slot.signature == signature && slot.request_id == request_id
                    });
                if !current_request {
                    return;
                }
                if let Some(reason) = reauth_reason
                    && let Some(info) = subscription_info(&provider)
                {
                    this.subscription_states
                        .insert(info.id, SubscriptionStatus::NeedsReauth(reason));
                    this.bump_subscription_state_epoch(info.id);
                }
                if let Some(slot) = this.fetched_models.get_mut(&(kind, provider.clone())) {
                    slot.loading = false;
                    if !retryable_failure {
                        slot.loaded = true;
                        slot.models = models;
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// `provider`'s models as `(id, label, disabled_reason)`; without them the model is typed.
    /// Anarlog's transcription model is offered on a paid plan, where shipping lists it as
    /// downloaded.
    fn models(
        &self,
        provider: &str,
        cx: &gpui::App,
    ) -> Vec<(String, String, Option<SharedString>)> {
        let signature = self.discovery_signature(provider, cx);
        match self.kind {
            ProviderKind::Stt => {
                let mut entries =
                    super::provider_models::fallback_models(ProviderKind::Stt, provider);
                if let Some(fetched) = self
                    .fetched_models
                    .get(&(ProviderKind::Stt, provider.to_owned()))
                    .filter(|slot| slot.signature == signature)
                {
                    for candidate in &fetched.models {
                        if !entries.iter().any(|existing| existing.id == candidate.id) {
                            entries.push(candidate.clone());
                        }
                    }
                }
                entries
                    .into_iter()
                    .map(|entry| {
                        let disabled_reason = if entry.id == "cloud" && !super::account::is_paid(cx)
                        {
                            Some(SharedString::from(crate::i18n::t("Upgrade to use", cx)))
                        } else if self.downloads_on_pick(provider, &entry.id) {
                            Some(SharedString::from(match self.download_percent(&entry.id) {
                                Some(percent) => {
                                    format!("{} {percent}%", crate::i18n::t("Downloading", cx))
                                }
                                None => crate::i18n::t("Download", cx).to_owned(),
                            }))
                        } else {
                            None
                        };
                        (entry.id, entry.label, disabled_reason)
                    })
                    .collect()
            }
            ProviderKind::Llm if provider == crate::meeting::antigravity::PROVIDER => {
                self.antigravity.models()
            }
            ProviderKind::Llm if provider == "apple_foundation" => vec![(
                provider_catalog::APPLE_FOUNDATION_MODEL.to_owned(),
                provider_catalog::APPLE_FOUNDATION_MODEL.to_owned(),
                self.on_device
                    .as_ref()
                    .and_then(|status| status.apple_foundation_unavailable.clone())
                    .map(SharedString::from),
            )],
            ProviderKind::Llm => {
                let entries = self
                    .fetched_models
                    .get(&(ProviderKind::Llm, provider.to_owned()))
                    .filter(|slot| slot.signature == signature && !slot.models.is_empty())
                    .map(|slot| slot.models.clone())
                    .unwrap_or_else(|| {
                        super::provider_models::fallback_models(ProviderKind::Llm, provider)
                    });
                entries
                    .into_iter()
                    .map(|entry| (entry.id, entry.label, None))
                    .collect()
            }
        }
    }

    fn toggle_card(&mut self, provider: &'static str, cx: &mut Context<Self>) {
        // Closing the card being added drops it, and so does opening another.
        if let Some(adding) = self.adding {
            self.drop_draft(cx);
            if adding == provider {
                return;
            }
        }
        if self.has_unsaved_card_edits(cx) {
            self.status = "Press Return to save the provider, or clear the API key field.".into();
            cx.notify();
            return;
        }
        self.expanded = (self.expanded != Some(provider)).then_some(provider);
        self.restore_card(cx);
        cx.notify();
    }

    fn busy(&self, cx: &gpui::App) -> bool {
        self.operation.is_some()
            || [&self.model, &self.base, &self.secret]
                .into_iter()
                .any(|input| input.read(cx).buffer.marked.is_some())
    }

    /// Saves the active provider and model, after the load or save in
    /// flight if there is one.
    fn save_choice(&mut self, cx: &mut Context<Self>) {
        if self.operation.is_some() {
            self.queued = true;
            return;
        }
        let Some(snapshot) = self.snapshot.clone().filter(|_| !self.busy(cx)) else {
            return;
        };
        let provider = self.provider();
        let model = self.model.read(cx).buffer.text.clone();
        if let Some(info) = catalog(self.kind).iter().find(|info| info.id == provider)
            && let Some(reason) = self.provider_unavailable_reason(self.kind, info)
        {
            self.status = reason;
            self.restore_choice(cx);
            cx.notify();
            return;
        }
        if is_local_stt_provider(self.kind, &provider)
            && !self.is_local_model_installed(model.trim())
        {
            self.status = "Download this model before selecting it.".into();
            self.restore_choice(cx);
            cx.notify();
            return;
        }
        if self.manual_model {
            self.saved_from_catalog
                .insert((self.kind, provider.clone()), false);
        }
        let base = self.stored_base(&provider);
        let kind = self.kind;
        let secret_reader = self.services.secret.clone();
        let runtime = self.services.runtime.clone();
        let reply = self.services.runtime.service(move |_| async move {
            let stored_row_key = snapshot.has_stored_api_key(kind, &provider);
            let has_keyring_key = if !stored_row_key && needs_keyring_check(kind, &provider, &base)
            {
                match secret_reader(kind, provider.clone()).await {
                    Ok(Some(key)) => !key.trim().is_empty(),
                    Ok(None) => false,
                    Err(_) => true,
                }
            } else {
                false
            };
            let has_api_key = stored_row_key || has_keyring_key;
            let statements = snapshot.statements(kind, &provider, &model, &base, has_api_key)?;
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute_transaction(statements)
                        .await
                        .map_err(failure)?;
                    Ok(())
                })?
                .receive()
                .await
        });
        self.finish(
            reply,
            Saved::Choice,
            "Provider choice saved. Credentials are checked when the provider is used.",
            cx,
        );
    }

    fn save_queued(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.queued) {
            self.save_choice(cx);
        }
    }

    /// Saves the expanded card: its base URL row, and a new API key to the keyring.
    fn save_provider(&mut self, cx: &mut Context<Self>) {
        let (Some(snapshot), Some(provider)) = (self.snapshot.clone(), self.expanded) else {
            return;
        };
        if self.busy(cx) {
            return;
        }
        let base = self.base.read(cx).buffer.text.trim().to_owned();
        let secret = self.secret.read(cx).buffer.text.clone();
        if self.adding == Some(provider)
            && let Some(missing) = missing_field(self.kind, provider, &base, &secret)
        {
            self.status = missing.into();
            cx.notify();
            return;
        }
        if !secret.is_ascii() || secret.contains(['\r', '\n']) || secret.len() > 8192 {
            self.status = "Enter an ASCII API key.".into();
            cx.notify();
            return;
        }
        let wrote_secret = !secret.is_empty();
        let kind = self.kind;
        let secret_reader = self.services.secret.clone();
        let writer = self.services.secret_write.clone();
        let runtime = self.services.runtime.clone();
        let reply = self.services.runtime.service(move |_| async move {
            let known_key =
                !secret.trim().is_empty() || snapshot.has_stored_api_key(kind, provider);
            let has_keyring_key = if !known_key && needs_keyring_check(kind, provider, &base) {
                match secret_reader(kind, provider.to_owned()).await {
                    Ok(Some(key)) => !key.trim().is_empty(),
                    Ok(None) => false,
                    Err(_) => true,
                }
            } else {
                false
            };
            let has_api_key = known_key || has_keyring_key;
            let statement =
                snapshot.provider_statement(kind, provider, &base, has_api_key, wrote_secret)?;
            if !secret.is_empty() {
                writer(kind, provider.to_owned(), secret).await?;
            }
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute_transaction(vec![statement])
                        .await
                        .map_err(failure)?;
                    Ok(())
                })?
                .receive()
                .await
        });
        self.finish(
            reply,
            Saved::Card {
                provider,
                wrote_secret,
            },
            "Provider saved. API keys are stored in the system keyring.",
            cx,
        );
    }

    fn finish(
        &mut self,
        reply: Result<desktop_runtime::Reply<()>>,
        part: Saved,
        saved: &'static str,
        cx: &mut Context<Self>,
    ) {
        self.operation = Some(Operation::Saving);
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| {
                this.operation = None;
                match result {
                    Ok(()) => {
                        this.status = saved.into();
                        // Only what this save submitted is clean; other edits stay unsaved.
                        if this.generation == generation {
                            match part {
                                Saved::Choice => this.dirty_choice = false,
                                Saved::Card { .. } => {
                                    this.dirty_card = false;
                                    this.secret
                                        .update(cx, |input, cx| input.set_text(String::new(), cx));
                                }
                                Saved::Effort => {}
                            }
                        }
                        if let Saved::Card {
                            provider,
                            wrote_secret,
                        } = part
                        {
                            if this.adding == Some(provider) {
                                this.adding = None;
                            }
                            if wrote_secret {
                                let rev = this
                                    .secret_revisions
                                    .entry((this.kind, provider.to_owned()))
                                    .or_insert(0);
                                *rev = rev.wrapping_add(1);
                            }
                            crate::telemetry::track(
                                "ai_provider_configured",
                                &[
                                    ("provider", serde_json::json!(provider)),
                                    ("type", serde_json::json!(this.kind.key())),
                                ],
                            );
                            let mut set = serde_json::Map::new();
                            set.insert("has_configured_ai".into(), serde_json::json!(true));
                            crate::telemetry::set_properties(set, serde_json::Map::new());
                        }
                        this.reload(ReloadRestore::None, cx);
                    }
                    Err(error) => {
                        this.status = format!(
                            "{error}. Draft retained; reload to resolve a concurrent change."
                        );
                        this.drain_pending_work(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn cancel_subscription_connect(&mut self, cx: &mut Context<Self>) {
        if self.is_subscription_saving() || self.has_dirty_subscription_settings() {
            return;
        }
        if let Some(active) = self.subscription_connect.take() {
            active.cancel.cancel();
            self.subscription_input
                .update(cx, |input, cx| input.set_text(String::new(), cx));
            self.subscription_secret_input
                .update(cx, |input, cx| input.set_text(String::new(), cx));
            cx.notify();
        }
    }

    fn expand_card_for_subscription(&mut self, provider_id: &'static str, cx: &mut Context<Self>) {
        let query_empty = self.search.read(cx).buffer.text.trim().is_empty();
        let target = subscription_card_host(provider_id, query_empty);
        if self.expanded == Some(target)
            || self.has_unsaved_card_edits(cx)
            || self.operation.is_some()
        {
            return;
        }
        self.expanded = Some(target);
        self.restore_card(cx);
    }

    fn start_subscription_connect(&mut self, provider_id: &'static str, cx: &mut Context<Self>) {
        if self.has_pending_subscription_save() {
            return;
        }
        let Some(info) = subscription_info(provider_id) else {
            return;
        };
        if let Some(previous) = self.subscription_connect.take() {
            previous.cancel.cancel();
        }
        self.connect_generation = self.connect_generation.wrapping_add(1);
        let generation = self.connect_generation;
        let cancel = CancellationToken::new();
        self.subscription_input
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        self.subscription_secret_input
            .update(cx, |input, cx| input.set_text(String::new(), cx));

        if provider_id == "kimi_code" {
            self.subscription_connect = Some(ActiveSubscriptionConnect {
                provider_id,
                provider_name: info.name,
                generation,
                cancel,
                phase: ConnectPhase::AwaitingApiKey {
                    docs_url: subscription::KIMI_CODE_DOCS_URL,
                },
                error: None,
            });
            cx.notify();
            return;
        }

        if provider_id == "claude" {
            let session = subscription::start_claude_connect();
            let auth_url = session.url.clone();
            let expected_state = session.state.clone();
            self.subscription_input.update(cx, |input, _| {
                input.set_placeholder("Paste the authorization code")
            });
            self.subscription_connect = Some(ActiveSubscriptionConnect {
                provider_id,
                provider_name: info.name,
                generation,
                cancel: cancel.clone(),
                phase: ConnectPhase::AwaitingCode {
                    session,
                    listening_loopback: false,
                    #[cfg(test)]
                    loopback_port: None,
                    show_paste_input: true,
                    exchanging: false,
                },
                error: None,
            });
            cx.open_url(&auth_url);
            // Anthropic's callback page displays `code#state` to copy; auto-complete only on exact state match.
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor()
                        .timer(std::time::Duration::from_secs(1))
                        .await;
                    if cancel.is_cancelled() {
                        break;
                    }
                    let keep_polling = this.update(cx, |this, cx| {
                        let Some(active) = this.subscription_connect.as_ref() else {
                            return false;
                        };
                        if active.generation != generation || active.provider_id != "claude" {
                            return false;
                        }
                        let ConnectPhase::AwaitingCode {
                            session,
                            exchanging: false,
                            ..
                        } = &active.phase
                        else {
                            return false;
                        };
                        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text())
                            && subscription::looks_like_authorization_input(&text)
                            && let Ok(parsed) = subscription::parse_authorization_input(&text)
                            && parsed.state.as_deref() == Some(expected_state.as_str())
                        {
                            let session = session.clone();
                            this.complete_code_connect("claude", session, text, generation, cx);
                            return false;
                        }
                        true
                    });
                    if !matches!(keep_polling, Ok(true)) {
                        break;
                    }
                }
            })
            .detach();
            cx.notify();
            return;
        }

        self.subscription_connect = Some(ActiveSubscriptionConnect {
            provider_id,
            provider_name: info.name,
            generation,
            cancel: cancel.clone(),
            phase: ConnectPhase::Starting,
            error: None,
        });
        cx.notify();

        if provider_id == "chatgpt" {
            let port = self.chatgpt_callback_port;
            let bind_cancel = cancel.clone();
            let plan_services = self.services.clone();
            let bind_reply = self
                .services
                .runtime
                .service(move |runtime_services| async move {
                    if runtime_services.shutdown_requested.is_cancelled()
                        || bind_cancel.is_cancelled()
                    {
                        return Err(ServiceError::Cancelled);
                    }
                    let registration =
                        subscription::chatgpt_plan::registration(&plan_services).await?;
                    let server = LoopbackServer::bind(port).await.map_err(|error| {
                        ServiceError::Failed(
                            format!("Couldn't start ChatGPT sign-in on this computer: {error}")
                                .into(),
                        )
                    })?;
                    let session = subscription::chatgpt_plan::start(&registration, server.port());
                    Ok((server, session))
                });
            cx.spawn(async move |this, cx| {
                let started = match bind_reply {
                    Ok(reply) => reply.receive().await,
                    Err(_) => return,
                };
                if cancel.is_cancelled() {
                    return;
                }
                let (server, session) = match started {
                    Ok(started) => started,
                    Err(ServiceError::Cancelled) => return,
                    Err(error) => {
                        let _ = this.update(cx, |this, cx| {
                            if let Some(active) = this.subscription_connect.as_mut()
                                && active.generation == generation
                            {
                                active.error = Some(error.to_string());
                                cx.notify();
                            }
                        });
                        return;
                    }
                };
                let auth_url = session.url.clone();
                let expected_state = session.state.clone();
                let session_for_wait = session.clone();
                let server = Some(server);
                let listening_loopback = server.is_some();
                #[cfg(test)]
                let loopback_port = server.as_ref().map(LoopbackServer::port);
                let updated = this.update(cx, |this, cx| {
                    let Some(active) = this.subscription_connect.as_mut() else {
                        return false;
                    };
                    if active.generation != generation {
                        return false;
                    }
                    this.subscription_input.update(cx, |input, _| {
                        input.set_placeholder("Paste the 127.0.0.1 redirect URL")
                    });
                    active.phase = ConnectPhase::AwaitingCode {
                        session,
                        listening_loopback,
                        #[cfg(test)]
                        loopback_port,
                        show_paste_input: !listening_loopback,
                        exchanging: false,
                    };
                    cx.open_url(&auth_url);
                    cx.notify();
                    true
                });
                if !matches!(updated, Ok(true)) {
                    return;
                }
                if let Some(server) = server {
                    let wait_cancel = cancel.clone();
                    let wait_reply = this
                        .update(cx, |this, _| {
                            this.services
                                .runtime
                                .service(move |runtime_services| async move {
                                    let shutdown = runtime_services.shutdown_requested;
                                    tokio::select! {
                                        biased;
                                        _ = shutdown.cancelled() => Err(ServiceError::Cancelled),
                                        result = server.wait_for_code(expected_state, wait_cancel) => result,
                                    }
                                })
                        })
                        .ok();
                    let outcome = match wait_reply {
                        Some(Ok(reply)) => reply.receive().await,
                        Some(Err(error)) => Err(error),
                        None => return,
                    };
                    if cancel.is_cancelled() {
                        return;
                    }
                    let _ = this.update(cx, |this, cx| {
                        let Some(active) = this.subscription_connect.as_mut() else {
                            return;
                        };
                        if active.generation != generation {
                            return;
                        }
                        match outcome {
                            Ok(code) => {
                                this.complete_code_connect(
                                    "chatgpt",
                                    session_for_wait,
                                    code,
                                    generation,
                                    cx,
                                );
                            }
                            Err(ServiceError::Cancelled) => {}
                            Err(error) => {
                                if let ConnectPhase::AwaitingCode {
                                    listening_loopback,
                                    show_paste_input,
                                    ..
                                } = &mut active.phase
                                {
                                    *listening_loopback = false;
                                    *show_paste_input = true;
                                }
                                active.error = Some(error.to_string());
                                cx.notify();
                            }
                        }
                    });
                }
            })
            .detach();
            return;
        }

        // Device code flow: GitHub Copilot and Grok.
        let endpoints = self.oauth_endpoints.clone();
        let endpoints_for_poll = endpoints.clone();
        let start_cancel = cancel.clone();
        let start_reply = self
            .services
            .runtime
            .service(move |runtime_services| async move {
                let shutdown = runtime_services.shutdown_requested;
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => Err(ServiceError::Cancelled),
                    _ = start_cancel.cancelled() => Err(ServiceError::Cancelled),
                    result = subscription::start_device_connect_with_endpoints(provider_id, &endpoints) => result,
                }
            });
        cx.spawn(async move |this, cx| {
            let started = match start_reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            if cancel.is_cancelled() {
                return;
            }
            let session = match started {
                Ok(session) => session,
                Err(ServiceError::Cancelled) => return,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| {
                        if let Some(active) = this.subscription_connect.as_mut()
                            && active.generation == generation
                        {
                            active.error = Some(error.to_string());
                            cx.notify();
                        }
                    });
                    return;
                }
            };
            let verification_url = session.verification_url.clone();
            let poll_session = session.clone();
            let updated = this.update(cx, |this, cx| {
                let Some(active) = this.subscription_connect.as_mut() else {
                    return false;
                };
                if active.generation != generation {
                    return false;
                }
                active.phase = ConnectPhase::AwaitingDevice {
                    session,
                    copied: false,
                };
                active.error = None;
                cx.open_url(&verification_url);
                cx.notify();
                true
            });
            if !matches!(updated, Ok(true)) {
                return;
            }
            let poll_cancel = cancel.clone();
            let poll_reply = this
                .update(cx, |this, _| {
                    this.services
                        .runtime
                        .service(move |runtime_services| async move {
                            let shutdown = runtime_services.shutdown_requested;
                            tokio::select! {
                                biased;
                                _ = shutdown.cancelled() => Err(ServiceError::Cancelled),
                                result = subscription::wait_for_device_connect_with_endpoints(
                                    provider_id,
                                    poll_session,
                                    poll_cancel,
                                    &endpoints_for_poll,
                                ) => result,
                            }
                        })
                })
                .ok();
            let outcome = match poll_reply {
                Some(Ok(reply)) => reply.receive().await,
                Some(Err(error)) => Err(error),
                None => return,
            };
            if cancel.is_cancelled() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                let Some(active) = this.subscription_connect.as_mut() else {
                    return;
                };
                if active.generation != generation {
                    return;
                }
                match outcome {
                    Ok(credential) => match subscription::serialize(&credential) {
                        Ok(encoded) => {
                            this.persist_subscription_secret(provider_id, encoded, generation, cx);
                        }
                        Err(error) => {
                            active.error = Some(error.to_string());
                            cx.notify();
                        }
                    },
                    Err(ServiceError::Cancelled) => {}
                    Err(error) => {
                        active.error = Some(error.to_string());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn submit_subscription_input(&mut self, cx: &mut Context<Self>) {
        let Some(active) = self.subscription_connect.as_mut() else {
            return;
        };
        let provider_id = active.provider_id;
        let generation = active.generation;
        match &mut active.phase {
            ConnectPhase::AwaitingCode {
                session,
                exchanging,
                ..
            } => {
                if *exchanging {
                    return;
                }
                let raw = self.subscription_input.read(cx).buffer.text.clone();
                let session = session.clone();
                self.complete_code_connect(provider_id, session, raw, generation, cx);
            }
            ConnectPhase::AwaitingApiKey { .. } => {
                let key = self
                    .subscription_secret_input
                    .read(cx)
                    .buffer
                    .text
                    .trim()
                    .to_owned();
                if key.is_empty()
                    || !key.is_ascii()
                    || key.contains(['\r', '\n'])
                    || key.len() > 8192
                {
                    active.error = Some("Paste a valid Kimi Code API key.".into());
                    cx.notify();
                    return;
                }
                active.error = None;
                self.persist_subscription_secret(provider_id, key, generation, cx);
            }
            ConnectPhase::SaveRetry { .. } => {
                self.retry_subscription_save(cx);
            }
            ConnectPhase::Starting
            | ConnectPhase::AwaitingDevice { .. }
            | ConnectPhase::Saving
            | ConnectPhase::Repairing => {}
        }
    }

    fn retry_subscription_save(&mut self, cx: &mut Context<Self>) {
        let Some(active) = self.subscription_connect.as_mut() else {
            return;
        };
        let provider_id = active.provider_id;
        let generation = active.generation;
        let current = std::mem::replace(&mut active.phase, ConnectPhase::Starting);
        let ConnectPhase::SaveRetry { pending, .. } = current else {
            active.phase = current;
            return;
        };
        self.commit_pending_subscription_save(provider_id, pending, generation, cx);
    }

    fn repair_subscription_settings(&mut self, cx: &mut Context<Self>) {
        let Some(active) = self.subscription_connect.as_mut() else {
            return;
        };
        let provider_id = active.provider_id;
        let generation = active.generation;
        let current = std::mem::replace(&mut active.phase, ConnectPhase::Starting);
        let ConnectPhase::SaveRetry {
            pending,
            settings_dirty: true,
        } = current
        else {
            active.phase = current;
            return;
        };
        active.phase = ConnectPhase::Repairing;
        active.error = None;
        cx.notify();

        let services = self.services.clone();
        let pending_fallback = pending.clone();
        let reply = self.services.runtime.service(move |_| async move {
            Ok(
                subscription::rollback_dirty_subscription_settings(&services, provider_id, pending)
                    .await,
            )
        });
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => match reply.receive().await {
                    Ok(outcome) => outcome,
                    Err(error) => Err(subscription::SaveCredentialError {
                        error,
                        pending: pending_fallback,
                        settings_dirty: true,
                    }),
                },
                Err(error) => Err(subscription::SaveCredentialError {
                    error,
                    pending: pending_fallback,
                    settings_dirty: true,
                }),
            };
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        if this
                            .subscription_connect
                            .as_ref()
                            .is_some_and(|active| active.generation == generation)
                        {
                            if let Some(active) = this.subscription_connect.take() {
                                active.cancel.cancel();
                            }
                            this.subscription_input
                                .update(cx, |input, cx| input.set_text(String::new(), cx));
                            this.subscription_secret_input
                                .update(cx, |input, cx| input.set_text(String::new(), cx));
                        }
                        this.bump_subscription_state_epoch(provider_id);
                        this.fetched_models
                            .remove(&(ProviderKind::Llm, provider_id.to_owned()));
                        let name = subscription::provider_display_name(provider_id);
                        this.status = format!("Restored previous {name} settings.");
                        this.reload(ReloadRestore::PreserveDirtyCard, cx);
                    }
                    Err(subscription::SaveCredentialError {
                        error,
                        pending,
                        settings_dirty,
                    }) => {
                        if let Some(active) = this.subscription_connect.as_mut()
                            && active.generation == generation
                        {
                            active.phase = ConnectPhase::SaveRetry {
                                pending,
                                settings_dirty,
                            };
                            active.error = Some(error.to_string());
                        } else {
                            this.status = error.to_string();
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn complete_code_connect(
        &mut self,
        provider_id: &'static str,
        session: CodeConnectSession,
        raw_input: String,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(active) = self.subscription_connect.as_mut() else {
            return;
        };
        if active.generation != generation {
            return;
        }
        let ConnectPhase::AwaitingCode { exchanging, .. } = &mut active.phase else {
            return;
        };
        if *exchanging {
            return;
        }
        *exchanging = true;
        active.error = None;
        let cancel = active.cancel.clone();
        let exchange_cancel = cancel.clone();
        let endpoints = self.oauth_endpoints.clone();
        let plan_services = self.services.clone();
        cx.notify();

        let reply = self
            .services
            .runtime
            .service(move |runtime_services| async move {
                let shutdown = runtime_services.shutdown_requested;
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => Err(ServiceError::Cancelled),
                    _ = exchange_cancel.cancelled() => Err(ServiceError::Cancelled),
                    result = async {
                        let credential = if session.plan.is_some() {
                            subscription::complete_chatgpt_plan_connect(
                                &plan_services,
                                &session,
                                &raw_input,
                                &endpoints,
                            )
                            .await?
                        } else {
                            subscription::complete_code_connect_with_endpoints(
                                provider_id,
                                &session,
                                &raw_input,
                                &endpoints,
                            )
                            .await?
                        };
                        subscription::serialize(&credential)
                    } => result,
                }
            });
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            if cancel.is_cancelled() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                let Some(active) = this.subscription_connect.as_mut() else {
                    return;
                };
                if active.generation != generation {
                    return;
                }
                match result {
                    Ok(encoded) => {
                        this.persist_subscription_secret(provider_id, encoded, generation, cx);
                    }
                    Err(ServiceError::Cancelled) => {}
                    Err(error) => {
                        if let ConnectPhase::AwaitingCode {
                            exchanging,
                            show_paste_input,
                            ..
                        } = &mut active.phase
                        {
                            *exchanging = false;
                            *show_paste_input = true;
                        }
                        active.error = Some(error.to_string());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    fn persist_subscription_secret(
        &mut self,
        provider_id: &'static str,
        encoded: String,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        let plan = subscription::parse(&encoded)
            .is_some_and(|credential| subscription::chatgpt_plan::is_plan_credential(&credential));
        let base_url = if plan {
            subscription::chatgpt_plan::API_BASE_URL.to_owned()
        } else {
            subscription_info(provider_id)
                .map(|info| info.base_url.to_owned())
                .unwrap_or_default()
        };
        let pending = subscription::PendingSubscriptionSave::new(encoded, base_url);
        self.commit_pending_subscription_save(provider_id, pending, generation, cx);
    }

    fn commit_pending_subscription_save(
        &mut self,
        provider_id: &'static str,
        pending: subscription::PendingSubscriptionSave,
        generation: u64,
        cx: &mut Context<Self>,
    ) {
        let Some(active) = self.subscription_connect.as_mut() else {
            return;
        };
        if active.generation != generation
            || active.cancel.is_cancelled()
            || matches!(active.phase, ConnectPhase::Saving | ConnectPhase::Repairing)
        {
            return;
        }
        let started_dirty = pending.settings_dirty();
        active.phase = ConnectPhase::Saving;
        active.error = None;
        let cancel = active.cancel.clone();
        cx.notify();

        let services = self.services.clone();
        let pending_fallback = pending.clone();
        let reply = self.services.runtime.service(move |_| async move {
            Ok(subscription::commit_subscription_credential(
                &services,
                provider_id,
                pending,
                &cancel,
            )
            .await)
        });
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => match reply.receive().await {
                    Ok(outcome) => outcome,
                    Err(error) => Err(subscription::SaveCredentialError {
                        error,
                        settings_dirty: pending_fallback.settings_dirty(),
                        pending: pending_fallback,
                    }),
                },
                Err(error) => Err(subscription::SaveCredentialError {
                    error,
                    settings_dirty: pending_fallback.settings_dirty(),
                    pending: pending_fallback,
                }),
            };
            match result {
                Ok(()) => {
                    let _ = this.update(cx, |this, cx| {
                        if this
                            .subscription_connect
                            .as_ref()
                            .is_some_and(|active| active.generation == generation)
                        {
                            if let Some(active) = this.subscription_connect.take() {
                                active.cancel.cancel();
                            }
                            this.subscription_input
                                .update(cx, |input, cx| input.set_text(String::new(), cx));
                            this.subscription_secret_input
                                .update(cx, |input, cx| input.set_text(String::new(), cx));
                        }
                        this.subscription_states
                            .insert(provider_id, SubscriptionStatus::Connected);
                        this.bump_subscription_state_epoch(provider_id);
                        let rev = this
                            .secret_revisions
                            .entry((ProviderKind::Llm, provider_id.to_owned()))
                            .or_insert(0);
                        *rev = rev.wrapping_add(1);
                        this.fetched_models
                            .remove(&(ProviderKind::Llm, provider_id.to_owned()));
                        let name = subscription::provider_display_name(provider_id);
                        this.status = format!("Connected {name} subscription.");
                        crate::telemetry::track(
                            "ai_provider_configured",
                            &[
                                ("provider", serde_json::json!(provider_id)),
                                ("type", serde_json::json!("llm")),
                            ],
                        );
                        let mut set = serde_json::Map::new();
                        set.insert("has_configured_ai".into(), serde_json::json!(true));
                        crate::telemetry::set_properties(set, serde_json::Map::new());
                        this.ensure_models(provider_id.to_owned(), true, cx);
                        this.reload(ReloadRestore::None, cx);
                        cx.notify();
                    });
                }
                Err(subscription::SaveCredentialError {
                    error: ServiceError::Cancelled,
                    settings_dirty: false,
                    ..
                }) => {
                    let _ = this.update(cx, |this, cx| {
                        if this
                            .subscription_connect
                            .as_ref()
                            .is_some_and(|active| active.generation == generation)
                        {
                            this.subscription_connect.take();
                            this.subscription_input
                                .update(cx, |input, cx| input.set_text(String::new(), cx));
                            this.subscription_secret_input
                                .update(cx, |input, cx| input.set_text(String::new(), cx));
                        }
                        if started_dirty {
                            this.bump_subscription_state_epoch(provider_id);
                            this.reload(ReloadRestore::PreserveDirtyCard, cx);
                        }
                        cx.notify();
                    });
                }
                Err(subscription::SaveCredentialError {
                    error,
                    pending,
                    settings_dirty,
                }) => {
                    let _ = this.update(cx, |this, cx| {
                        if let Some(active) = this.subscription_connect.as_mut()
                            && active.generation == generation
                        {
                            active.phase = ConnectPhase::SaveRetry {
                                pending,
                                settings_dirty,
                            };
                            active.error = Some(error.to_string());
                        } else {
                            this.status = error.to_string();
                        }
                        if settings_dirty || started_dirty {
                            this.bump_subscription_state_epoch(provider_id);
                            this.fetched_models
                                .remove(&(ProviderKind::Llm, provider_id.to_owned()));
                            this.reload(ReloadRestore::PreserveDirtyCard, cx);
                        }
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    fn disconnect_subscription(&mut self, provider_id: &'static str, cx: &mut Context<Self>) {
        if self.operation.is_some() || self.has_pending_subscription_save() {
            return;
        }
        if self
            .subscription_connect
            .as_ref()
            .is_some_and(|active| active.provider_id == provider_id)
            && let Some(active) = self.subscription_connect.take()
        {
            active.cancel.cancel();
            self.subscription_input
                .update(cx, |input, cx| input.set_text(String::new(), cx));
            self.subscription_secret_input
                .update(cx, |input, cx| input.set_text(String::new(), cx));
        }
        let services = self.services.clone();
        let endpoints = self.oauth_endpoints.clone();
        let is_active = self.current("provider") == provider_id;
        let reply = self.services.runtime.service(move |_| async move {
            let mut revoked = true;
            if provider_id == "chatgpt" {
                let stored = (services.secret)(ProviderKind::Llm, provider_id.to_owned())
                    .await
                    .ok()
                    .flatten()
                    .and_then(|raw| subscription::parse(&raw));
                revoked =
                    subscription::chatgpt_plan::sign_out(&services, stored.as_ref(), &endpoints)
                        .await
                        .unwrap_or(false);
            }
            Ok((
                subscription::disconnect_subscription_credential(&services, provider_id, is_active)
                    .await,
                revoked,
            ))
        });
        self.operation = Some(Operation::Saving);
        cx.spawn(async move |this, cx| {
            let (result, revoked) = match reply {
                Ok(reply) => match reply.receive().await {
                    Ok(outcome) => outcome,
                    Err(error) => (
                        Err(subscription::DisconnectCredentialError {
                            error,
                            settings_changed: false,
                        }),
                        true,
                    ),
                },
                Err(error) => (
                    Err(subscription::DisconnectCredentialError {
                        error,
                        settings_changed: false,
                    }),
                    true,
                ),
            };
            let _ = this.update(cx, |this, cx| {
                this.operation = None;
                match result {
                    Ok(()) => {
                        this.subscription_states
                            .insert(provider_id, SubscriptionStatus::Disconnected);
                        this.bump_subscription_state_epoch(provider_id);
                        this.fetched_models
                            .remove(&(ProviderKind::Llm, provider_id.to_owned()));
                        if this.draft == Some(provider_id) {
                            this.queued = false;
                            this.restore_choice(cx);
                        } else if is_active
                            && this.draft.is_none()
                            && this.model.read(cx).buffer.marked.is_none()
                        {
                            this.queued = false;
                            this.dirty_choice = false;
                        }
                        let name = subscription::provider_display_name(provider_id);
                        this.status = if revoked {
                            format!("Disconnected {name} subscription.")
                        } else {
                            format!(
                                "Disconnected {name} in Anarlog, but {name} didn't confirm the sign-out. You can remove Anarlog in {name} Settings."
                            )
                        };
                        this.reload(ReloadRestore::PreserveDirtyCard, cx);
                    }
                    Err(subscription::DisconnectCredentialError {
                        error,
                        settings_changed,
                    }) => {
                        this.status = error.to_string();
                        if settings_changed {
                            this.subscription_states
                                .insert(provider_id, SubscriptionStatus::CleanupRequired);
                            this.bump_subscription_state_epoch(provider_id);
                            this.fetched_models
                                .remove(&(ProviderKind::Llm, provider_id.to_owned()));
                            if this.draft == Some(provider_id) {
                                this.queued = false;
                                this.restore_choice(cx);
                            } else if is_active
                                && this.draft.is_none()
                                && this.model.read(cx).buffer.marked.is_none()
                            {
                                this.queued = false;
                                this.dirty_choice = false;
                            }
                            this.reload(ReloadRestore::PreserveDirtyCard, cx);
                        } else {
                            this.drain_pending_work(cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// Whether the provider list shows `info`: every match while searching, otherwise the
    /// providers in use or being set up.
    fn listed(&self, info: &ProviderInfo, query: &str) -> bool {
        if info.built_in {
            return false;
        }
        if !query.is_empty() {
            return info.name.to_lowercase().contains(query) || info.id.contains(query);
        }
        if folded(self.kind, info.id) {
            return false;
        }
        // A folded subscription such as ChatGPT shows on its API provider's card.
        let twin = (self.kind == ProviderKind::Llm)
            .then(|| subscription::subscription_twin_id(info.id))
            .flatten();
        let subscription_id = if info.subscription {
            Some(info.id)
        } else {
            twin
        };
        let subscribed = subscription_id
            .is_some_and(|id| self.subscription_state(id) != SubscriptionStatus::Disconnected);
        let current = self.provider();
        let in_use = |id: &str| {
            current == id
                || self
                    .snapshot
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.provider_config_value(self.kind, id).is_some())
        };
        self.expanded == Some(info.id) || in_use(info.id) || twin.is_some_and(in_use) || subscribed
    }

    /// The providers Add model offers: those not in the list.
    pub fn addable(&self) -> Vec<&'static ProviderInfo> {
        catalog(self.kind)
            .iter()
            .filter(|info| !info.built_in && !folded(self.kind, info.id) && !self.listed(info, ""))
            .collect()
    }

    /// Opens `provider`'s card in the list, unsaved until its fields are.
    pub fn add_provider(&mut self, provider: &'static str, cx: &mut Context<Self>) {
        self.drop_draft(cx);
        if self.has_unsaved_card_edits(cx) {
            self.status = "Press Return to save the provider, or clear the API key field.".into();
            cx.notify();
            return;
        }
        self.search
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        self.adding = Some(provider);
        self.expanded = Some(provider);
        self.status.clear();
        self.restore_card(cx);
        cx.notify();
    }

    /// Drops the provider being added, with what was typed into its card and a sign-in started
    /// from it that isn't saving yet.
    pub fn drop_draft(&mut self, cx: &mut Context<Self>) {
        let Some(provider) = self.adding.take() else {
            return;
        };
        let twin = (self.kind == ProviderKind::Llm)
            .then(|| subscription::subscription_twin_id(provider))
            .flatten();
        if self
            .subscription_connect
            .as_ref()
            .is_some_and(|flow| flow.provider_id == provider || Some(flow.provider_id) == twin)
        {
            self.cancel_subscription_connect(cx);
        }
        if provider == crate::meeting::antigravity::PROVIDER {
            self.cancel_antigravity_setup(cx);
        }
        if self.expanded == Some(provider) {
            self.expanded = None;
            self.restore_card(cx);
        }
        self.status.clear();
        cx.notify();
    }

    fn subscription_card_visible_and_expanded(
        &self,
        provider_id: &'static str,
        cx: &gpui::App,
    ) -> bool {
        let Some(expanded_id) = self.expanded else {
            return false;
        };
        if expanded_id != provider_id
            && subscription::subscription_twin_id(expanded_id) != Some(provider_id)
        {
            return false;
        }
        let query = self.search.read(cx).buffer.text.trim().to_lowercase();
        catalog(self.kind)
            .iter()
            .any(|info| info.id == expanded_id && self.listed(info, &query))
    }

    fn render_reauth_banner(
        &self,
        provider_id: &'static str,
        reason: &str,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let name = subscription::provider_display_name(provider_id);
        let detail = if reason.trim().is_empty() {
            format!("Reconnect {name} to resume summaries and chat.")
        } else {
            format!("{reason}. Reconnect {name} to resume summaries and chat.")
        };
        let active_here = self
            .subscription_connect
            .as_ref()
            .filter(|active| active.provider_id == provider_id);
        let host_expanded = self.subscription_card_visible_and_expanded(provider_id, cx);
        let can_start_reconnect = !self.has_pending_subscription_save();
        div()
            .id(SharedString::from(format!(
                "subscription-reauth-banner-{provider_id}"
            )))
            .p_3()
            .rounded(radius::LG)
            .border_1()
            .border_color(colors.destructive.opacity(0.4))
            .bg(colors.destructive.opacity(0.08))
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .items_start()
                            .gap_2()
                            .child(div().pt(px(2.)).child(controls::icon(
                                "product/TriangleAlertIcon.svg",
                                16.,
                                colors.destructive,
                            )))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .text_sm()
                                            .font(crate::ui::theme::heading_font())
                                            .text_color(colors.foreground)
                                            .child(format!("{name} session expired")),
                                    )
                                    .child(
                                        div()
                                            .text_xs()
                                            .line_height(px(16.))
                                            .text_color(colors.muted_foreground)
                                            .child(detail),
                                    ),
                            ),
                    )
                    .child(primary_pill_button(
                        SharedString::from(format!("banner-reconnect-{provider_id}")),
                        format!("Reconnect {name}"),
                        can_start_reconnect,
                        colors,
                        Some(Box::new(cx.listener(move |this, _, _, cx| {
                            this.expand_card_for_subscription(provider_id, cx);
                            this.start_subscription_connect(provider_id, cx);
                        }))),
                    )),
            )
            .when_some(active_here.filter(|_| !host_expanded), |view, flow| {
                view.child(self.render_connect_flow(flow, colors, cx))
            })
    }

    fn render_subscription_section(
        &self,
        info: &'static ProviderInfo,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        if info.id == crate::meeting::antigravity::PROVIDER {
            return self.render_antigravity_section(info, colors, cx);
        }
        let id = info.id;
        let name = info.name;
        let state = self.subscription_state(id);
        let active_flow = self
            .subscription_connect
            .as_ref()
            .filter(|active| active.provider_id == id);
        let is_current = self.provider() == id;
        let can_mutate = self.operation.is_none() && !self.has_pending_subscription_save();

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(controls::description(subscription_description(id), colors))
            .when_some(active_flow, |view, flow| {
                view.child(self.render_connect_flow(flow, colors, cx))
            })
            .when(active_flow.is_none(), |view| match state {
                SubscriptionStatus::Disconnected => view.child(
                    div().flex().items_center().gap_2().child(
                        outline_pill_button_with_icon(
                            SharedString::from(format!("subscription-connect-{id}")),
                            provider_logo(info, 12., colors),
                            if id == "chatgpt" {
                                format!("Continue with {name}")
                            } else {
                                format!("Connect {name}")
                            },
                            !self.has_pending_subscription_save(),
                            colors,
                            Some(Box::new(cx.listener(move |this, _, _, cx| {
                                this.start_subscription_connect(id, cx);
                            }))),
                        ),
                    ),
                ),
                SubscriptionStatus::CleanupRequired => view.child(
                    div()
                        .p_3()
                        .rounded(radius::LG)
                        .border_1()
                        .border_color(colors.destructive.opacity(0.4))
                        .bg(colors.destructive.opacity(0.08))
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(
                            div()
                                .text_xs()
                                .line_height(px(16.))
                                .text_color(colors.foreground)
                                .child(format!(
                                    "{name} was removed from settings, but its saved credential is still in secure storage. Clear the saved credential to finish disconnecting, or connect again."
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(outline_pill_button_with_icon(
                                    SharedString::from(format!("subscription-connect-{id}")),
                                    provider_logo(info, 12., colors),
                                    format!("Connect {name}"),
                                    !self.has_pending_subscription_save(),
                                    colors,
                                    Some(Box::new(cx.listener(move |this, _, _, cx| {
                                        this.start_subscription_connect(id, cx);
                                    }))),
                                ))
                                .child(destructive_ghost_button(
                                    SharedString::from(format!("subscription-disconnect-{id}")),
                                    "Clear saved credential",
                                    can_mutate,
                                    colors,
                                    Some(Box::new(cx.listener(move |this, _, _, cx| {
                                        this.disconnect_subscription(id, cx);
                                    }))),
                                )),
                        ),
                ),
                SubscriptionStatus::Connected => view.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(controls::icon(
                                    "product/CheckIcon.svg",
                                    14.,
                                    colors.foreground,
                                ))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(colors.muted_foreground)
                                        .child(format!("Connected with your {name} subscription.")),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .when(!is_current, |row| {
                                    row.child(outline_pill_button(
                                        SharedString::from(format!("subscription-use-{id}")),
                                        format!("Use {name}"),
                                        can_mutate,
                                        colors,
                                        Some(Box::new(cx.listener(move |this, _, _, cx| {
                                            this.pick_provider(id, cx);
                                        }))),
                                    ))
                                })
                                .child(outline_pill_button(
                                    SharedString::from(format!("subscription-reconnect-{id}")),
                                    "Reconnect",
                                    can_mutate,
                                    colors,
                                    Some(Box::new(cx.listener(move |this, _, _, cx| {
                                        this.start_subscription_connect(id, cx);
                                    }))),
                                ))
                                .child(destructive_ghost_button(
                                    SharedString::from(format!("subscription-disconnect-{id}")),
                                    "Disconnect",
                                    can_mutate,
                                    colors,
                                    Some(Box::new(cx.listener(move |this, _, _, cx| {
                                        this.disconnect_subscription(id, cx);
                                    }))),
                                )),
                        ),
                ),
                SubscriptionStatus::Outdated => view.child(
                    div()
                        .p_3()
                        .rounded(radius::LG)
                        .border_1()
                        .border_color(colors.border)
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(
                            div()
                                .text_xs()
                                .line_height(px(16.))
                                .text_color(colors.foreground)
                                .child(format!(
                                    "Connected with an older {name} sign-in. Continue with {name} to connect through OpenAI's Sign in with ChatGPT, which shows Anarlog's usage in {name} Settings."
                                )),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(primary_pill_button(
                                    SharedString::from(format!("subscription-reconnect-{id}")),
                                    format!("Continue with {name}"),
                                    can_mutate,
                                    colors,
                                    Some(Box::new(cx.listener(move |this, _, _, cx| {
                                        this.start_subscription_connect(id, cx);
                                    }))),
                                ))
                                .when(!is_current, |row| {
                                    row.child(outline_pill_button(
                                        SharedString::from(format!("subscription-use-{id}")),
                                        format!("Use {name}"),
                                        can_mutate,
                                        colors,
                                        Some(Box::new(cx.listener(move |this, _, _, cx| {
                                            this.pick_provider(id, cx);
                                        }))),
                                    ))
                                })
                                .child(destructive_ghost_button(
                                    SharedString::from(format!("subscription-disconnect-{id}")),
                                    "Disconnect",
                                    can_mutate,
                                    colors,
                                    Some(Box::new(cx.listener(move |this, _, _, cx| {
                                        this.disconnect_subscription(id, cx);
                                    }))),
                                )),
                        ),
                ),
                SubscriptionStatus::NeedsReauth(reason) => view.child(
                    div()
                        .p_3()
                        .rounded(radius::LG)
                        .border_1()
                        .border_color(colors.destructive.opacity(0.4))
                        .bg(colors.destructive.opacity(0.08))
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .items_start()
                                .gap_2()
                                .child(
                                    div().pt(px(2.)).child(controls::icon(
                                        "product/TriangleAlertIcon.svg",
                                        14.,
                                        colors.destructive,
                                    )),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .text_xs()
                                        .line_height(px(16.))
                                        .text_color(colors.foreground)
                                        .child(format!(
                                            "Session expired ({reason}). Reconnect {name} to keep using it."
                                        )),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(primary_pill_button(
                                    SharedString::from(format!("subscription-reconnect-{id}")),
                                    format!("Reconnect {name}"),
                                    can_mutate,
                                    colors,
                                    Some(Box::new(cx.listener(move |this, _, _, cx| {
                                        this.start_subscription_connect(id, cx);
                                    }))),
                                ))
                                .child(destructive_ghost_button(
                                    SharedString::from(format!("subscription-disconnect-{id}")),
                                    "Disconnect",
                                    can_mutate,
                                    colors,
                                    Some(Box::new(cx.listener(move |this, _, _, cx| {
                                        this.disconnect_subscription(id, cx);
                                    }))),
                                )),
                        ),
                ),
            })
    }

    fn render_connect_flow(
        &self,
        flow: &ActiveSubscriptionConnect,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let id = flow.provider_id;
        let name = flow.provider_name;
        let container = div()
            .id(SharedString::from(format!("subscription-flow-{id}")))
            .p_3()
            .rounded(radius::LG)
            .border_1()
            .border_color(colors.border)
            .bg(colors.background)
            .flex()
            .flex_col()
            .gap_3();

        match &flow.phase {
            ConnectPhase::Starting => container
                .child(controls::description(
                    format!("Opening {name} sign-in in your browser…"),
                    colors,
                ))
                .when_some(flow.error.clone(), |view, err| {
                    view.child(
                        div()
                            .text_xs()
                            .line_height(px(16.))
                            .text_color(colors.destructive)
                            .child(err),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .when(flow.error.is_some(), |row| {
                            row.child(outline_pill_button(
                                SharedString::from(format!("subscription-retry-{id}")),
                                "Try again",
                                true,
                                colors,
                                Some(Box::new(cx.listener(move |this, _, _, cx| {
                                    this.start_subscription_connect(id, cx);
                                }))),
                            ))
                        })
                        .child(ghost_pill_button(
                            SharedString::from(format!("subscription-cancel-{id}")),
                            "Cancel",
                            true,
                            colors,
                            Some(Box::new(cx.listener(|this, _, _, cx| {
                                this.cancel_subscription_connect(cx);
                            }))),
                        )),
                ),
            ConnectPhase::AwaitingCode {
                session,
                listening_loopback,
                show_paste_input,
                exchanging,
                ..
            } => {
                let auth_url = session.url.clone();
                let instruction = if id == "claude" {
                    "Sign in with your Claude account in your browser. After you authorize, copy the code and paste it below."
                } else if *listening_loopback && !*show_paste_input {
                    "Sign in with ChatGPT Plus or Pro in your browser. Anarlog will finish connecting automatically."
                } else {
                    "Sign in with ChatGPT Plus or Pro in your browser, then paste the localhost redirect URL below."
                };
                let can_submit = !*exchanging
                    && !self
                        .subscription_input
                        .read(cx)
                        .buffer
                        .text
                        .trim()
                        .is_empty();
                container
                    .child(controls::description(instruction, colors))
                    .when(*exchanging, |view| {
                        view.child(controls::description("Finishing connection…", colors))
                    })
                    .when(*listening_loopback && !*exchanging, |view| {
                        view.child(controls::description(
                            "Waiting for authorization in your browser…",
                            colors,
                        ))
                    })
                    .when(
                        *listening_loopback && !*show_paste_input && !*exchanging,
                        |view| {
                            view.child(
                                div()
                                    .id("subscription-paste-fallback")
                                    .a11y_button("Having trouble? Paste the redirect URL")
                                    .self_start()
                                    .text_xs()
                                    .text_color(colors.muted_foreground)
                                    .hover(|style| style.text_color(colors.foreground))
                                    .cursor_pointer()
                                    .child("Having trouble? Paste the redirect URL")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(active) = this.subscription_connect.as_mut()
                                            && let ConnectPhase::AwaitingCode {
                                                show_paste_input,
                                                ..
                                            } = &mut active.phase
                                        {
                                            *show_paste_input = true;
                                            cx.notify();
                                        }
                                    })),
                            )
                        },
                    )
                    .when(*show_paste_input, |view| {
                        view.child(self.subscription_input.clone())
                    })
                    .when_some(flow.error.clone(), |view, err| {
                        view.child(
                            div()
                                .text_xs()
                                .line_height(px(16.))
                                .text_color(colors.destructive)
                                .child(err),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .when(*show_paste_input, |row| {
                                row.child(primary_pill_button(
                                    SharedString::from(format!("subscription-submit-{id}")),
                                    if *exchanging {
                                        "Connecting…"
                                    } else {
                                        "Connect"
                                    },
                                    can_submit,
                                    colors,
                                    Some(Box::new(cx.listener(|this, _, _, cx| {
                                        this.submit_subscription_input(cx);
                                    }))),
                                ))
                            })
                            .child(outline_pill_button(
                                SharedString::from(format!("subscription-reopen-{id}")),
                                "Open browser again",
                                !*exchanging,
                                colors,
                                Some(Box::new(move |_, _, cx| cx.open_url(&auth_url))),
                            ))
                            .child(ghost_pill_button(
                                SharedString::from(format!("subscription-cancel-{id}")),
                                "Cancel",
                                true,
                                colors,
                                Some(Box::new(cx.listener(|this, _, _, cx| {
                                    this.cancel_subscription_connect(cx);
                                }))),
                            )),
                    )
            }
            ConnectPhase::AwaitingDevice { session, copied } => {
                let user_code = session.user_code.clone();
                let copy_code = user_code.clone();
                let verify_url = session.verification_url.clone();
                let instruction = if id == "github_copilot" {
                    "Sign in with GitHub Copilot in your browser and enter this code:"
                } else {
                    "Sign in with SuperGrok or X Premium+ in your browser and enter this code:"
                };
                container
                    .child(controls::description(instruction, colors))
                    .child(
                        div()
                            .px_3()
                            .py_2()
                            .rounded(radius::LG)
                            .border_1()
                            .border_color(colors.border)
                            .bg(colors.card)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(
                                div()
                                    .id(SharedString::from(format!(
                                        "subscription-device-code-{id}"
                                    )))
                                    .a11y_text(user_code.clone())
                                    .font_family(monospace_font(cx))
                                    .text_base()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(user_code),
                            )
                            .child(outline_pill_button(
                                SharedString::from(format!("subscription-copy-code-{id}")),
                                if *copied { "Copied" } else { "Copy" },
                                true,
                                colors,
                                Some(Box::new(cx.listener(move |this, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(
                                        copy_code.clone(),
                                    ));
                                    if let Some(active) = this.subscription_connect.as_mut()
                                        && let ConnectPhase::AwaitingDevice { copied, .. } =
                                            &mut active.phase
                                    {
                                        *copied = true;
                                        cx.notify();
                                    }
                                }))),
                            )),
                    )
                    .child(controls::description(
                        "Waiting for authorization in your browser…",
                        colors,
                    ))
                    .when_some(flow.error.clone(), |view, err| {
                        view.child(
                            div()
                                .text_xs()
                                .line_height(px(16.))
                                .text_color(colors.destructive)
                                .child(err),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(outline_pill_button(
                                SharedString::from(format!("subscription-reopen-{id}")),
                                "Open browser again",
                                true,
                                colors,
                                Some(Box::new(move |_, _, cx| cx.open_url(&verify_url))),
                            ))
                            .when(flow.error.is_some(), |row| {
                                row.child(outline_pill_button(
                                    SharedString::from(format!("subscription-retry-{id}")),
                                    "Try again",
                                    true,
                                    colors,
                                    Some(Box::new(cx.listener(move |this, _, _, cx| {
                                        this.start_subscription_connect(id, cx);
                                    }))),
                                ))
                            })
                            .child(ghost_pill_button(
                                SharedString::from(format!("subscription-cancel-{id}")),
                                "Cancel",
                                true,
                                colors,
                                Some(Box::new(cx.listener(|this, _, _, cx| {
                                    this.cancel_subscription_connect(cx);
                                }))),
                            )),
                    )
            }
            ConnectPhase::AwaitingApiKey { docs_url } => {
                let docs = *docs_url;
                let can_submit = !self
                    .subscription_secret_input
                    .read(cx)
                    .buffer
                    .text
                    .trim()
                    .is_empty();
                container
                    .child(controls::description(
                        "Paste the coding API key from your Kimi Code membership.",
                        colors,
                    ))
                    .child(self.subscription_secret_input.clone())
                    .child(
                        div()
                            .id("kimi-code-docs-link")
                            .a11y_button("How to get a Kimi Code key")
                            .self_start()
                            .text_xs()
                            .text_color(colors.muted_foreground)
                            .hover(|style| style.text_color(colors.foreground))
                            .cursor_pointer()
                            .child("How to get a Kimi Code key")
                            .on_click(move |_, _, cx| cx.open_url(docs)),
                    )
                    .when_some(flow.error.clone(), |view, err| {
                        view.child(
                            div()
                                .text_xs()
                                .line_height(px(16.))
                                .text_color(colors.destructive)
                                .child(err),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(primary_pill_button(
                                SharedString::from(format!("subscription-submit-{id}")),
                                "Connect",
                                can_submit,
                                colors,
                                Some(Box::new(cx.listener(|this, _, _, cx| {
                                    this.submit_subscription_input(cx);
                                }))),
                            ))
                            .child(ghost_pill_button(
                                SharedString::from(format!("subscription-cancel-{id}")),
                                "Cancel",
                                true,
                                colors,
                                Some(Box::new(cx.listener(|this, _, _, cx| {
                                    this.cancel_subscription_connect(cx);
                                }))),
                            )),
                    )
            }
            ConnectPhase::Saving => container
                .child(controls::description(
                    format!("Saving {name} credentials…"),
                    colors,
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(primary_pill_button(
                            SharedString::from(format!("subscription-submit-{id}")),
                            "Saving…",
                            false,
                            colors,
                            None,
                        ))
                        .child(ghost_pill_button(
                            SharedString::from(format!("subscription-cancel-{id}")),
                            "Cancel",
                            false,
                            colors,
                            None,
                        )),
                ),
            ConnectPhase::Repairing => container
                .child(controls::description(
                    format!("Restoring previous {name} settings…"),
                    colors,
                ))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(outline_pill_button(
                            SharedString::from(format!("subscription-repair-{id}")),
                            "Restoring…",
                            false,
                            colors,
                            None,
                        )),
                ),
            ConnectPhase::SaveRetry { settings_dirty, .. } => container
                .child(controls::description(
                    if *settings_dirty {
                        format!(
                            "{name} sign-in succeeded, but saving credentials to secure storage failed and previous settings could not be restored automatically. Retry saving, or restore previous settings."
                        )
                    } else {
                        format!(
                            "{name} sign-in succeeded, but saving credentials failed. Retry saving without signing in again, or cancel."
                        )
                    },
                    colors,
                ))
                .when_some(flow.error.clone(), |view, err| {
                    view.child(
                        div()
                            .text_xs()
                            .line_height(px(16.))
                            .text_color(colors.destructive)
                            .child(err),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .child(primary_pill_button(
                            SharedString::from(format!("subscription-submit-{id}")),
                            "Retry save",
                            true,
                            colors,
                            Some(Box::new(cx.listener(|this, _, _, cx| {
                                this.retry_subscription_save(cx);
                            }))),
                        ))
                        .when(*settings_dirty, |row| {
                            row.child(outline_pill_button(
                                SharedString::from(format!("subscription-repair-{id}")),
                                "Restore previous settings",
                                true,
                                colors,
                                Some(Box::new(cx.listener(|this, _, _, cx| {
                                    this.repair_subscription_settings(cx);
                                }))),
                            ))
                        })
                        .when(!*settings_dirty, |row| {
                            row.child(ghost_pill_button(
                                SharedString::from(format!("subscription-cancel-{id}")),
                                "Cancel",
                                true,
                                colors,
                                Some(Box::new(cx.listener(|this, _, _, cx| {
                                    this.cancel_subscription_connect(cx);
                                }))),
                            ))
                        }),
                ),
        }
    }

    /// The provider `SelectContent`: each item is the provider's icon and name, with the
    /// upgrade note or description under it (`settings/ai/{stt,llm}/select.tsx`).
    fn provider_menu(&self, colors: &Theme, cx: &mut Context<Self>) -> gpui::Stateful<Div> {
        let current = self.provider();
        controls::menu_panel(colors).child(
            div()
                .id("provider-options")
                .max_h(px(300.))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .children(
                    catalog(self.kind)
                        .iter()
                        .filter(|info| {
                            !folded(self.kind, info.id)
                                || self.subscription_visible_in_menu(info.id, &current)
                        })
                        .map(|info| {
                            // Shipping's hosted language model requires a paid plan.
                            let locked = self.kind == ProviderKind::Llm
                                && info.id == "anarlog"
                                && !super::account::is_paid(cx);
                            let unavailable = self.provider_unavailable_reason(self.kind, info);
                            let needs_download = unavailable.is_none()
                                && is_local_stt_provider(self.kind, info.id)
                                && info.id != "local_file"
                                && !provider_catalog::stt_models(info.id)
                                    .iter()
                                    .any(|model| self.is_local_model_installed(model));
                            let enabled = !locked && unavailable.is_none();
                            let id = info.id;
                            let note: Option<String> = if locked {
                                Some(
                                    crate::i18n::t("Upgrade to Pro to use this provider.", cx)
                                        .into(),
                                )
                            } else if let Some(reason) = unavailable {
                                Some(reason)
                            } else if needs_download {
                                Some(crate::i18n::t("Pick a model to download.", cx).into())
                            } else if self.kind == ProviderKind::Stt {
                                provider_catalog::stt_description(id).map(str::to_owned)
                            } else {
                                None
                            };
                            controls::select_item(
                                SharedString::from(format!("provider-option-{id}")),
                                match note.as_deref() {
                                    Some(note) => format!("{}, {note}", info.name).into(),
                                    None => info.name.into(),
                                },
                                id == current,
                                colors,
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .size(px(20.))
                                                    .flex_shrink_0()
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .child(provider_logo(info, 12., colors)),
                                            )
                                            .child(info.name),
                                    )
                                    .when_some(note, |view, note| {
                                        view.child(
                                            div()
                                                .text_size(px(11.))
                                                .line_height(px(16.))
                                                .text_color(colors.muted_foreground)
                                                .child(note),
                                        )
                                    }),
                            )
                            .when(locked, |view| {
                                view.text_color(colors.muted_foreground).cursor_default()
                            })
                            .when(!enabled && !locked, |view| {
                                view.opacity(0.5).cursor_default()
                            })
                            .a11y_disabled(!enabled)
                            .when(enabled, |view| {
                                view.on_click(
                                    cx.listener(move |this, _, _, cx| this.pick_provider(id, cx)),
                                )
                            })
                        }),
                ),
        )
    }

    fn card(
        &self,
        info: &'static ProviderInfo,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let open = self.expanded == Some(info.id);
        let twin = (self.kind == ProviderKind::Llm)
            .then(|| subscription::subscription_twin_id(info.id))
            .flatten()
            .and_then(subscription_info);
        let sub_status = if info.subscription {
            Some(self.subscription_state(info.id))
        } else {
            twin.map(|twin| self.subscription_state(twin.id))
        };
        let sub_connected = matches!(
            sub_status,
            Some(SubscriptionStatus::Connected | SubscriptionStatus::Outdated)
        );
        let sub_needs_reauth = matches!(sub_status, Some(SubscriptionStatus::NeedsReauth(_)));
        let sub_cleanup_required = matches!(sub_status, Some(SubscriptionStatus::CleanupRequired));
        let ready = if info.subscription {
            sub_connected
        } else {
            self.configured(info.id) || sub_connected
        };
        let id = info.id;
        div()
            .id(SharedString::from(format!("provider-card-{id}")))
            .debug_selector(move || format!("provider-card-{id}"))
            .rounded(radius::LG)
            .border_2()
            .border_color(if sub_needs_reauth || sub_cleanup_required {
                colors.destructive.opacity(0.5)
            } else {
                colors.border
            })
            .when(!ready, |view| view.border_dashed().corner_smoothing(0.))
            .bg(colors.muted)
            .child(
                div()
                    .id(SharedString::from(format!("provider-header-{id}")))
                    .a11y_button(info.name)
                    .aria_expanded(open)
                    .px_4()
                    .py_4()
                    .flex()
                    .items_center()
                    .gap_2()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_card(id, cx)))
                    .child(
                        div()
                            .size(px(16.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(provider_logo(info, 12., colors)),
                    )
                    .child(
                        div()
                            .text_sm()
                            .line_height(px(20.))
                            .font_weight(crate::ui::theme::MEDIUM)
                            .child(info.name),
                    )
                    .when_some(info.badge, |view, badge| {
                        view.child(
                            div()
                                .px_2()
                                .rounded(radius::FULL)
                                .border_1()
                                .border_color(colors.border)
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .child(badge),
                        )
                    })
                    .when(sub_needs_reauth, |view| {
                        view.child(
                            div()
                                .px_2()
                                .rounded(radius::FULL)
                                .border_1()
                                .border_color(colors.destructive.opacity(0.5))
                                .text_xs()
                                .text_color(colors.destructive)
                                .child("Reconnect"),
                        )
                    })
                    .when(sub_cleanup_required && !sub_needs_reauth, |view| {
                        view.child(
                            div()
                                .px_2()
                                .rounded(radius::FULL)
                                .border_1()
                                .border_color(colors.destructive.opacity(0.5))
                                .text_xs()
                                .text_color(colors.destructive)
                                .child("Cleanup required"),
                        )
                    })
                    .when(sub_connected && !sub_needs_reauth, |view| {
                        view.child(
                            div()
                                .px_2()
                                .rounded(radius::FULL)
                                .border_1()
                                .border_color(colors.border)
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .child("Connected"),
                        )
                    })
                    .child(div().flex_1())
                    .child(controls::icon(
                        if open {
                            "ArrowUp01Icon.svg"
                        } else {
                            "ArrowDown01Icon.svg"
                        },
                        16.,
                        colors.foreground,
                    )),
            )
            .when(open, |view| {
                view.child(
                    div()
                        .px_4()
                        .pb_4()
                        .flex()
                        .flex_col()
                        .gap_4()
                        .when(info.subscription, |view| {
                            view.child(self.render_subscription_section(info, colors, cx))
                        })
                        .when(id == "scaleway", |view| {
                            view.child(controls::description(
                                match self.kind {
                                    ProviderKind::Stt => "Anarlog uses your API key to list models at api.scaleway.ai. During and after recording, Scaleway receives audio, language and hints such as the meeting title, participant names and dictionary terms.",
                                    ProviderKind::Llm => "Anarlog uses your API key to list models at api.scaleway.ai. Scaleway receives chat or summary context, including messages, notes, transcripts, participants and dictionary terms. Chat tools can also send other meetings, contacts and calendar events.",
                                },
                                colors,
                            ))
                        })
                        .when(!info.subscription && self.card_managed(id), |view| {
                            view.child(controls::lock_note(
                                SharedString::from(format!("lock:provider-{id}")),
                                crate::i18n::t_resolved("Set by your IT administrator", cx),
                                colors,
                            ))
                        })
                        .when(
                            !info.subscription
                                && (info.needs_base_url || !info.base_url.is_empty()),
                            |view| {
                                view.child(field(crate::i18n::t("Base URL", cx), self.base.clone()))
                            },
                        )
                        .when(!info.subscription && info.shows_api_key(), |view| {
                            view.child(field(crate::i18n::t("API Key", cx), self.secret.clone()))
                        })
                        .when(!info.subscription, |view| {
                            view.child(controls::description("Press Return to save.", colors))
                        })
                        .when(self.adding == Some(id), |view| {
                            view.child(
                                div()
                                    .flex()
                                    .justify_end()
                                    .gap_2()
                                    .child(
                                        Button::new(
                                            "adding-cancel",
                                            ButtonVariant::Outline,
                                            colors,
                                        )
                                        .label(crate::i18n::t("Cancel", cx))
                                        .debug_selector(|| "adding-cancel".into())
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.drop_draft(cx)),
                                        ),
                                    )
                                    .when(!info.subscription, |view| {
                                        view.child(
                                            Button::new(
                                                "adding-save",
                                                ButtonVariant::Primary,
                                                colors,
                                            )
                                            .label(crate::i18n::t("Save", cx))
                                            .debug_selector(|| "adding-save".into())
                                            .on_click(
                                                cx.listener(|this, _, _, cx| {
                                                    this.save_provider(cx)
                                                }),
                                            ),
                                        )
                                    }),
                            )
                        })
                        .when_some(twin, |view, twin_info| {
                            view.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .child(div().h(px(1.)).flex_1().bg(colors.border))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(colors.muted_foreground)
                                            .child("or"),
                                    )
                                    .child(div().h(px(1.)).flex_1().bg(colors.border)),
                            )
                            .child(self.render_subscription_section(twin_info, colors, cx))
                        }),
                )
            })
    }
}

type ClickHandler = Box<dyn Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static>;

fn primary_pill_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    enabled: bool,
    colors: &Theme,
    on_click: Option<ClickHandler>,
) -> Stateful<Div> {
    let label = label.into();
    div()
        .id(id)
        .a11y_button(label.clone())
        .a11y_disabled(!enabled)
        .h(px(32.))
        .px_3()
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap_2()
        .rounded(radius::FULL)
        .bg(colors.primary)
        .text_color(colors.primary_foreground)
        .text_xs()
        .font_weight(crate::ui::theme::MEDIUM)
        .child(label)
        .when(!enabled, |view| view.opacity(0.5))
        .when_some(on_click.filter(|_| enabled), |view, on_click| {
            view.cursor_pointer()
                .hover(|style| style.opacity(0.9))
                .on_click(on_click)
        })
}

fn outline_pill_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    enabled: bool,
    colors: &Theme,
    on_click: Option<ClickHandler>,
) -> Stateful<Div> {
    outline_pill_button_inner(id, None, label, enabled, colors, on_click)
}

fn outline_pill_button_with_icon(
    id: impl Into<gpui::ElementId>,
    leading: gpui::AnyElement,
    label: impl Into<SharedString>,
    enabled: bool,
    colors: &Theme,
    on_click: Option<ClickHandler>,
) -> Stateful<Div> {
    outline_pill_button_inner(id, Some(leading), label, enabled, colors, on_click)
}

fn outline_pill_button_inner(
    id: impl Into<gpui::ElementId>,
    leading: Option<gpui::AnyElement>,
    label: impl Into<SharedString>,
    enabled: bool,
    colors: &Theme,
    on_click: Option<ClickHandler>,
) -> Stateful<Div> {
    let label = label.into();
    div()
        .id(id)
        .a11y_button(label.clone())
        .a11y_disabled(!enabled)
        .h(px(32.))
        .px_3()
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap_2()
        .rounded(radius::FULL)
        .border_1()
        .border_color(colors.input)
        .bg(colors.background)
        .text_color(colors.foreground)
        .text_xs()
        .font_weight(crate::ui::theme::MEDIUM)
        .when_some(leading, |view, icon| view.child(icon))
        .child(label)
        .when(!enabled, |view| view.opacity(0.5))
        .when_some(on_click.filter(|_| enabled), |view, on_click| {
            view.cursor_pointer()
                .hover(|style| style.bg(colors.accent))
                .on_click(on_click)
        })
}

fn ghost_pill_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    enabled: bool,
    colors: &Theme,
    on_click: Option<ClickHandler>,
) -> Stateful<Div> {
    let label = label.into();
    div()
        .id(id)
        .a11y_button(label.clone())
        .a11y_disabled(!enabled)
        .h(px(32.))
        .px_3()
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap_2()
        .rounded(radius::FULL)
        .text_color(colors.muted_foreground)
        .text_xs()
        .font_weight(crate::ui::theme::MEDIUM)
        .child(label)
        .when(!enabled, |view| view.opacity(0.5))
        .when_some(on_click.filter(|_| enabled), |view, on_click| {
            view.cursor_pointer()
                .hover(|style| style.bg(colors.accent).text_color(colors.foreground))
                .on_click(on_click)
        })
}

fn destructive_ghost_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    enabled: bool,
    colors: &Theme,
    on_click: Option<ClickHandler>,
) -> Stateful<Div> {
    let label = label.into();
    div()
        .id(id)
        .a11y_button(label.clone())
        .a11y_disabled(!enabled)
        .h(px(32.))
        .px_3()
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .gap_2()
        .rounded(radius::FULL)
        .text_color(colors.destructive)
        .text_xs()
        .font_weight(crate::ui::theme::MEDIUM)
        .child(label)
        .when(!enabled, |view| view.opacity(0.5))
        .when_some(on_click.filter(|_| enabled), |view, on_click| {
            view.cursor_pointer()
                .hover(|style| style.bg(colors.destructive.opacity(0.1)))
                .on_click(on_click)
        })
}

fn field(label: &'static str, input: Entity<TextInput>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_sm()
                .font_weight(crate::ui::theme::MEDIUM)
                .child(label),
        )
        .child(input)
}

impl ProviderView {
    /// The model half of "Model": a menu of the provider's models when it has a
    /// fixed list, else the typed identifier.
    fn model_select(
        &self,
        provider: &str,
        locked: bool,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let models = self.models(provider, cx);
        let field = div().relative().flex_grow(3.).flex_basis(px(0.)).min_w_0();
        let select_model = crate::i18n::t("Select a model", cx);
        if locked {
            let current = self.model.read(cx).buffer.text.clone();
            // A policy can pin the user's own whisper.cpp model without naming its file, which
            // stays theirs to choose.
            let own_file = self.kind == ProviderKind::Stt
                && provider == "local_file"
                && current == "local-file";
            let display = own_file
                .then(|| {
                    std::path::Path::new(&self.model_file_path())
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .flatten()
                .or_else(|| {
                    models
                        .iter()
                        .find(|(id, ..)| id == &current)
                        .map(|(_, label, _)| label.clone())
                })
                .or_else(|| super::provider_models::catalog_label(self.kind, provider, &current))
                .or_else(|| (!current.trim().is_empty()).then(|| current.clone()))
                .unwrap_or_else(|| select_model.into());
            let choose_file = own_file.then(|| {
                let label = crate::i18n::t_resolved("Choose a transcription model", cx);
                crate::i18n::locale_scope(
                    "locale:model-file",
                    label.locale,
                    controls::outline_button(
                        "model-file",
                        label.text,
                        self.operation.is_none(),
                        colors,
                        Some(Box::new(
                            cx.listener(|this, _, _, cx| this.choose_model_file(cx)),
                        )),
                    )
                    .debug_selector(|| "model-file".into()),
                )
            });
            return field
                .flex()
                .items_center()
                .gap_2()
                .child(
                    pill(colors)
                        .id("model-select")
                        .role(gpui::Role::ComboBox)
                        .aria_label("Model")
                        .aria_value(display.clone())
                        .a11y_disabled(true)
                        .flex_1()
                        .min_w_0()
                        .justify_between()
                        .opacity(0.5)
                        .child(div().min_w_0().truncate().child(display))
                        .child(controls::icon(
                            "ArrowDown01Icon.svg",
                            16.,
                            colors.foreground.opacity(0.5),
                        )),
                )
                .children(choose_file);
        }
        if provider.is_empty() {
            return field.child(
                pill(colors)
                    .justify_between()
                    .opacity(0.5)
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(colors.muted_foreground)
                            .child(select_model),
                    )
                    .child(controls::icon(
                        "ArrowDown01Icon.svg",
                        16.,
                        colors.foreground.opacity(0.5),
                    )),
            );
        }
        let allow_manual =
            self.kind == ProviderKind::Llm && !matches!(provider, "anarlog" | "apple_foundation");
        if models.is_empty() || (allow_manual && self.manual_model) {
            return field.child(
                pill(colors)
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h(px(20.))
                            .line_height(px(20.))
                            .flex()
                            .items_center()
                            .child(self.model.clone()),
                    )
                    .when(!models.is_empty(), |view| {
                        view.child(
                            div()
                                .id("model-presets")
                                .a11y_button("Choose from model list")
                                .cursor_pointer()
                                .px_1()
                                .text_xs()
                                .text_color(colors.muted_foreground)
                                .hover(|style| style.text_color(colors.foreground))
                                .child("List")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.manual_model = false;
                                    this.model_menu = true;
                                    cx.notify();
                                })),
                        )
                    }),
            );
        }
        let current = self.model.read(cx).buffer.text.clone();
        let selected = models
            .iter()
            .find(|(id, ..)| id == &current)
            .map(|(id, label, _)| (id.clone(), label.clone()));
        let own_file =
            (self.kind == ProviderKind::Stt && provider == "local_file" && current == "local-file")
                .then(|| {
                    std::path::Path::new(&self.model_file_path())
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .flatten();
        // The model downloading for this provider shows in the picker with its progress.
        let downloading = self
            .downloading
            .as_deref()
            .filter(|_| is_local_stt_provider(self.kind, provider));
        let progress = downloading.map(|model| match self.download_percent(model) {
            Some(percent) => format!("{} {percent}%", crate::i18n::t("Downloading", cx)),
            None => crate::i18n::t("Downloading", cx).to_owned(),
        });
        let display = downloading
            .map(|model| provider_catalog::stt_model_label(model).to_owned())
            .or(own_file)
            .or_else(|| selected.as_ref().map(|(_, label)| label.clone()))
            .or_else(|| super::provider_models::catalog_label(self.kind, provider, &current))
            .or_else(|| {
                (!current.trim().is_empty()).then(|| match self.kind {
                    ProviderKind::Stt => provider_catalog::stt_model_label(&current).to_owned(),
                    ProviderKind::Llm => current.clone(),
                })
            });
        let muted = colors.muted_foreground;
        // Shipping heads Anarlog's cloud model with its "latest" category.
        let recommended = self.kind == ProviderKind::Stt && provider == "anarlog";
        let menu = self.model_menu.then(|| {
            controls::menu_panel(colors).child(
                div()
                    .id("model-options")
                    .max_h(px(300.))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .when(recommended, |view| {
                        view.child(
                            div()
                                .px_2()
                                .pt_2()
                                .pb_1()
                                .text_size(px(11.))
                                .font(crate::ui::theme::heading_font())
                                .text_color(muted)
                                .child("RECOMMENDED"),
                        )
                    })
                    .children(models.into_iter().map(|(model, label, disabled_reason)| {
                        let offered =
                            disabled_reason.is_none() || self.downloads_on_pick(provider, &model);
                        let is_selected =
                            selected.as_ref().map(|(id, _)| id.as_str()) == Some(model.as_str());
                        let click_model = model.clone();
                        controls::menu_item(
                            SharedString::from(format!("model-option-{model}")),
                            label,
                            disabled_reason,
                            is_selected,
                            colors,
                        )
                        .a11y_disabled(!offered)
                        .when(!offered, |view| view.text_color(muted).cursor_default())
                        .when(offered, |view| {
                            view.on_click(cx.listener(move |this, _, _, cx| {
                                this.pick_model(click_model.clone(), cx)
                            }))
                        })
                    }))
                    .when(allow_manual, |view| {
                        view.child(
                            controls::menu_item(
                                "model-custom",
                                "Enter custom model ID…",
                                None,
                                false,
                                colors,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.model_menu = false;
                                this.manual_model = true;
                                cx.notify();
                            })),
                        )
                    }),
            )
        });
        field
            .child(
                pill(colors)
                    .id("model-select")
                    .role(gpui::Role::ComboBox)
                    .aria_label("Model")
                    .aria_value(display.clone().unwrap_or_else(|| select_model.into()))
                    .aria_expanded(self.model_menu)
                    .justify_between()
                    .cursor_pointer()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.model_menu = !this.model_menu;
                        if this.model_menu {
                            this.refresh_on_device(cx);
                            this.ensure_models(this.provider(), false, cx);
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .when(display.is_none(), |view| {
                                        view.text_color(colors.muted_foreground)
                                    })
                                    .child(display.unwrap_or_else(|| select_model.into())),
                            )
                            .children(progress.map(|progress| {
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(colors.muted_foreground)
                                    .child(progress)
                            })),
                    )
                    .child(controls::icon(
                        "ArrowDown01Icon.svg",
                        16.,
                        colors.foreground.opacity(0.5),
                    )),
            )
            .child(controls::dropdown(
                "model-select-menu",
                menu,
                true,
                |this: &mut Self| this.model_menu = false,
                window,
                cx,
            ))
    }
}

impl ProviderView {
    /// `Reasoning effort` (`settings/ai/llm/select.tsx`), stored for providers that take one.
    fn reasoning_effort(
        &self,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        const EFFORTS: [(&str, &str); 4] = [
            ("default", "Default"),
            ("low", "Low"),
            ("medium", "Medium"),
            ("high", "High"),
        ];
        let stored = self
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.choice("current_llm_reasoning_effort"))
            .unwrap_or_default();
        let current = EFFORTS
            .iter()
            .find(|(value, _)| *value == stored)
            .unwrap_or(&EFFORTS[0]);
        let enabled = self.snapshot.is_some() && !self.busy(cx);
        let effort_title = crate::i18n::t_resolved("Reasoning effort", cx);
        let effort_detail = crate::i18n::t(
            "How much the model thinks before answering. Default leaves it to the provider.",
            cx,
        );
        controls::setting_row(
            effort_title.text,
            Some(effort_detail.into()),
            true,
            div()
                .relative()
                .w_full()
                .child(
                    controls::select_trigger(
                        "reasoning-effort",
                        Some(crate::i18n::t(current.1, cx).into()),
                        "",
                        enabled,
                        colors,
                    )
                    .aria_label(effort_title.text)
                    .aria_expanded(self.effort_menu)
                    .when(enabled, |view| {
                        view.on_click(cx.listener(|this, _, _, cx| {
                            this.effort_menu = !this.effort_menu;
                            cx.notify();
                        }))
                    }),
                )
                .child(controls::dropdown(
                    "reasoning-effort-menu",
                    self.effort_menu.then(|| {
                        controls::menu_panel(colors).children(EFFORTS.into_iter().map(
                            |(value, label)| {
                                let label = crate::i18n::t_resolved(label, cx);
                                controls::menu_item(
                                    SharedString::from(format!("effort-{value}")),
                                    label.text,
                                    None,
                                    value == current.0,
                                    colors,
                                )
                                .a11y_language(label.locale)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.effort_menu = false;
                                        this.save_effort(value, cx);
                                    },
                                ))
                            },
                        ))
                    }),
                    false,
                    |this: &mut Self| this.effort_menu = false,
                    window,
                    cx,
                )),
            colors,
        )
        .a11y_language(effort_title.locale)
    }

    fn save_effort(&mut self, effort: &'static str, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.clone().filter(|_| !self.busy(cx)) else {
            return;
        };
        let statement = snapshot.upsert("current_llm_reasoning_effort".into(), json!(effort));
        let reply = self.services.runtime.submit(move |services| async move {
            services
                .executor
                .execute_transaction(vec![statement])
                .await
                .map_err(failure)?;
            Ok(())
        });
        self.finish(reply, Saved::Effort, "Reasoning effort saved.", cx);
    }
}

fn pill(colors: &Theme) -> Div {
    div()
        .h(px(36.))
        .px_3()
        .flex()
        .items_center()
        .gap_2()
        .rounded(radius::FULL)
        .border_1()
        .border_color(colors.input)
        .bg(colors.card)
        .text_sm()
}

impl Render for ProviderView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = theme(window);
        let provider = self.provider();
        let provider_info = catalog(self.kind).iter().find(|info| info.id == provider);
        let provider_name = provider_info
            .map(|info| SharedString::from(info.name))
            .or_else(|| (!provider.is_empty()).then(|| provider.clone().into()));
        let query = self.search.read(cx).buffer.text.trim().to_lowercase();
        let cards = catalog(self.kind)
            .iter()
            .filter(|info| self.listed(info, &query))
            .collect::<Vec<_>>();
        let empty = cards.is_empty() && !query.is_empty();
        let none_added = cards.is_empty() && query.is_empty();
        let reauth_banner = (self.kind == ProviderKind::Llm)
            .then(|| subscription_info(&provider))
            .flatten()
            .and_then(|info| match self.subscription_state(info.id) {
                SubscriptionStatus::NeedsReauth(reason) => Some((info.id, reason)),
                _ => None,
            });
        let standalone_flow = (self.kind == ProviderKind::Llm)
            .then_some(self.subscription_connect.as_ref())
            .flatten()
            .filter(|flow| {
                reauth_banner.as_ref().map(|(id, _)| *id) != Some(flow.provider_id)
                    && !self.subscription_card_visible_and_expanded(flow.provider_id, cx)
            });
        let notice = |text: &'static str, cx: &mut Context<Self>| {
            let text = crate::i18n::t_resolved(text, cx);
            controls::lock_banner(text.text, &colors).a11y_language(text.locale)
        };
        let kind = self.kind.key();
        let page_managed = self.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot.managed.iter().any(|key| {
                key.starts_with(&format!("current_{kind}_"))
                    || key.starts_with(&format!("ai_provider:{kind}:"))
            })
        });
        let intelligence_off = self.kind == ProviderKind::Llm
            && self
                .snapshot
                .as_ref()
                .is_some_and(|snapshot| snapshot.intelligence_off);
        let provider_locked = self.provider_locked();
        let model_locked = self.model_locked();
        div()
            .flex()
            .flex_col()
            .gap_6()
            .when(intelligence_off, |view| {
                view.child(notice(
                    "Your IT administrator turned off AI summaries and chat on this device.",
                    cx,
                ))
            })
            .when(page_managed, |view| {
                view.child(notice(
                    "Some settings on this page are set by your IT administrator.",
                    cx,
                ))
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(heading(crate::i18n::t("Model", cx)))
                            .when(provider_locked, |view| {
                                view.child(controls::lock_note(
                                    "lock:model-being-used",
                                    crate::i18n::t_resolved("Set by your IT administrator", cx),
                                    &colors,
                                ))
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_4()
                            .child(
                                div()
                                    .relative()
                                    .flex_grow(2.)
                                    .flex_basis(px(0.))
                                    .min_w_0()
                                    .child(
                                        pill(&colors)
                                            .id("provider-select")
                                            .role(gpui::Role::ComboBox)
                                            .aria_label("Provider")
                                            .aria_expanded(self.menu && !provider_locked)
                                            .a11y_disabled(provider_locked)
                                            .justify_between()
                                            .when(provider_locked, |view| view.opacity(0.5))
                                            .when(!provider_locked, |view| {
                                                view.cursor_pointer().on_click(cx.listener(
                                                    |this, _, _, cx| {
                                                        this.menu = !this.menu;
                                                        if this.menu {
                                                            this.refresh_on_device(cx);
                                                        }
                                                        cx.notify();
                                                    },
                                                ))
                                            })
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .when_some(provider_info, |view, info| {
                                                        view.child(provider_logo(
                                                            info, 14., &colors,
                                                        ))
                                                    })
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .truncate()
                                                            .when(provider_name.is_none(), |view| {
                                                                view.text_color(
                                                                    colors.muted_foreground,
                                                                )
                                                            })
                                                            .child(provider_name.unwrap_or_else(
                                                                || {
                                                                    crate::i18n::t(
                                                                        "Select a provider",
                                                                        cx,
                                                                    )
                                                                    .into()
                                                                },
                                                            )),
                                                    ),
                                            )
                                            .child(controls::icon(
                                                "ArrowDown01Icon.svg",
                                                16.,
                                                colors.foreground.opacity(0.5),
                                            )),
                                    )
                                    .child(controls::dropdown(
                                        "provider-select-menu",
                                        (self.menu && !provider_locked)
                                            .then(|| self.provider_menu(&colors, cx)),
                                        false,
                                        |this: &mut Self| this.menu = false,
                                        window,
                                        cx,
                                    )),
                            )
                            .child(div().text_color(colors.muted_foreground).child("/"))
                            .child(self.model_select(
                                &provider,
                                model_locked,
                                &colors,
                                window,
                                cx,
                            )),
                    )
                    .when_some(reauth_banner, |view, (provider_id, reason)| {
                        view.child(self.render_reauth_banner(provider_id, &reason, &colors, cx))
                    })
                    .when_some(standalone_flow, |view, flow| {
                        view.child(self.render_connect_flow(flow, &colors, cx))
                    })
                    .when(
                        self.kind == ProviderKind::Llm
                            && !provider.is_empty()
                            && !matches!(provider.as_str(), "anarlog" | "apple_foundation"),
                        |view| view.child(self.reasoning_effort(&colors, window, cx)),
                    )
                    .when(
                        self.kind == ProviderKind::Stt
                            && matches!(provider.as_str(), "soniqo" | "apple_speech" | "local_file"),
                        |view| {
                            view.child(controls::description(
                                "Picking a model downloads it. Downloaded models are listed under On-device models.",
                                &colors,
                            ))
                        },
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .child(heading(crate::i18n::t("Your own providers", cx)))
                            .child(
                                controls::search_field(
                                    self.search.focus_handle(cx).is_focused(window),
                                    self.search.clone(),
                                    &colors,
                                )
                                .w(px(224.)),
                            ),
                    )
                    .when(!self.status.is_empty(), |view| {
                        view.child(controls::description(self.status.clone(), &colors))
                    })
                    .children(cards.into_iter().map(|info| self.card(info, &colors, cx)))
                    .when(none_added, |view| {
                        view.child(controls::description(
                            "Add a provider with your own API key using Add model.",
                            &colors,
                        ))
                    })
                    .when(empty, |view| {
                        view.child(
                            div()
                                .py_8()
                                .text_center()
                                .text_sm()
                                .text_color(colors.muted_foreground)
                                .child(crate::i18n::t("No providers found.", cx)),
                        )
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui::{AppContext, TestAppContext};

    use super::*;

    struct Fixture {
        view: Entity<ProviderView>,
        runtime: desktop_runtime::RuntimeHandle,
        services: ProviderServices,
        on_device: Arc<std::sync::Mutex<crate::meeting::config::OnDeviceStatus>>,
        _directory: tempfile::TempDir,
    }

    fn set_paid(cx: &mut TestAppContext) {
        use super::super::account::{self, Account, Claims, User};
        cx.update(|cx| {
            account::set(
                Account {
                    user: Some(User {
                        id: "user".into(),
                        email: None,
                        created_at: None,
                    }),
                    claims: Some(Claims {
                        entitlements: vec!["hyprnote_pro".into()],
                        subscription_status: Some("active".into()),
                        current_period_end: Some(account::now() + 86_400),
                        ..Claims::default()
                    }),
                    workspaces: Some(vec![].into()),
                    ..Account::default()
                },
                cx,
            )
        });
    }

    fn fixture(cx: &mut TestAppContext) -> Fixture {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let on_device = Arc::new(std::sync::Mutex::new(
            crate::meeting::config::OnDeviceStatus {
                soniqo_available: true,
                apple_speech_available: true,
                installed_stt_models: Default::default(),
                stt_downloads: Default::default(),
                apple_foundation_unavailable: None,
            },
        ));
        let on_device_state = on_device.clone();
        let keyring: Arc<
            std::sync::Mutex<std::collections::HashMap<(ProviderKind, String), String>>,
        > = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let keyring_read = keyring.clone();
        let keyring_write = keyring.clone();
        let services = ProviderServices {
            runtime: runtime.clone(),
            api_url: String::new(),
            cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
            local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
            on_device: Arc::new(move || {
                let status = on_device_state.lock().unwrap().clone();
                Box::pin(async move { status })
            }),
            // Like the keyring resolver, which reads on Tokio's blocking pool.
            secret: Arc::new(move |kind, provider| {
                let keyring = keyring_read.clone();
                Box::pin(async move {
                    tokio::task::spawn_blocking(move || {
                        keyring.lock().unwrap().get(&(kind, provider)).cloned()
                    })
                    .await
                    .map_err(failure)
                })
            }),
            secret_write: Arc::new(move |kind, provider, value| {
                let keyring = keyring_write.clone();
                Box::pin(async move {
                    let mut map = keyring.lock().unwrap();
                    if value.is_empty() {
                        map.remove(&(kind, provider));
                    } else {
                        map.insert((kind, provider), value);
                    }
                    Ok(())
                })
            }),
            subscription_coordinator: Default::default(),
            antigravity: None,
        };
        let view = cx.new(|cx| ProviderView::new(services.clone(), cx));
        let fixture = Fixture {
            view,
            runtime,
            services,
            on_device,
            _directory: directory,
        };
        fixture.settle(cx);
        fixture
    }

    impl Fixture {
        /// Runs until the view has loaded and nothing is in flight or queued.
        fn settle(&self, cx: &mut TestAppContext) {
            for _ in 0..400 {
                cx.run_until_parked();
                if self.view.read_with(cx, |view, _| {
                    view.snapshot.is_some()
                        && view.operation.is_none()
                        && view.pending_reload.is_none()
                        && !view.queued
                        && view.on_device.is_some()
                        && !view.on_device_loading
                }) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("provider view did not settle");
        }

        fn set_on_device(
            &self,
            status: crate::meeting::config::OnDeviceStatus,
            cx: &mut TestAppContext,
        ) {
            *self.on_device.lock().unwrap() = status;
            self.view.update(cx, |view, cx| view.refresh(cx));
            self.settle(cx);
        }

        fn pick(&self, provider: &'static str, cx: &mut TestAppContext) {
            self.view
                .update(cx, |view, cx| view.pick_provider(provider, cx));
            self.settle(cx);
        }

        /// A stored setting's string value.
        fn setting(&self, key: &'static str) -> Option<String> {
            let rows = futures::executor::block_on(
                self.runtime
                    .submit(move |services| async move {
                        services
                            .executor
                            .execute(
                                "SELECT value_json FROM app_settings WHERE id = ?1".into(),
                                vec![json!(key)],
                            )
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
            rows.first().map(|row| {
                serde_json::from_str::<String>(row["value_json"].as_str().unwrap()).unwrap()
            })
        }

        fn save_subscription(&self, provider: &'static str, encoded: String, base_url: &str) {
            let services = self.services.clone();
            let base_url = base_url.to_owned();
            futures::executor::block_on(
                self.runtime
                    .service(move |_| async move {
                        subscription::save_subscription_credential(
                            &services,
                            provider,
                            encoded,
                            base_url,
                            &CancellationToken::new(),
                        )
                        .await
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
        }

        fn shutdown(self) {
            futures::executor::block_on(self.runtime.shutdown()).unwrap();
        }
    }

    #[gpui::test]
    fn zoom_model_survives_reload_and_uses_its_own_language(cx: &mut TestAppContext) {
        use crate::meeting::config::{preferences, transcription_languages};
        use owhisper_client::{RealtimeSttAdapter, ZoomScribeAdapter};

        let fixture = fixture(cx);
        fixture.pick("zoom_scribe", cx);
        assert_eq!(
            fixture.setting("current_stt_model").unwrap(),
            "zoom-scribe-multilingual"
        );
        fixture.view.update(cx, |view, cx| {
            let models = view.models("zoom_scribe", cx);
            assert!(models.iter().any(|(id, _, _)| id == "zoom-scribe-en"));
            assert!(models.iter().any(|(id, _, _)| id == "zoom-scribe-zh"));
            view.saved_from_catalog
                .insert((ProviderKind::Stt, "zoom_scribe".into()), true);
            view.model
                .update(cx, |input, cx| input.set_text("zoom-scribe-zh".into(), cx));
            view.save_choice(cx);
        });
        fixture.settle(cx);
        assert_eq!(
            fixture.setting("current_stt_model").unwrap(),
            "zoom-scribe-zh"
        );
        fixture.view.update(cx, |view, cx| view.refresh(cx));
        fixture.settle(cx);
        fixture.view.read_with(cx, |view, cx| {
            assert_eq!(view.model.read(cx).buffer.text, "zoom-scribe-zh");
        });
        let preferences = futures::executor::block_on(preferences(&fixture.runtime)).unwrap();
        let params = owhisper_interface::ListenParams {
            model: Some(preferences.text("current_stt_model")),
            languages: transcription_languages(
                &preferences.text("current_stt_provider"),
                &preferences.text("current_stt_model"),
                &["en".parse().unwrap(), "ru".parse().unwrap()],
            ),
            ..Default::default()
        };
        let message = ZoomScribeAdapter::default()
            .initial_message(None, &params, 1)
            .unwrap();
        let request: Value = serde_json::from_str(&message.into_text().unwrap()).unwrap();
        assert_eq!(request["config"]["model"], "zoom-scribe-zh");
        assert_eq!(request["config"]["language"], "zh-CN");
        fixture.pick("deepgram", cx);
        fixture.pick("zoom_scribe", cx);
        assert_eq!(
            fixture.setting("current_stt_model").unwrap(),
            "zoom-scribe-zh"
        );
        fixture.shutdown();
    }

    #[gpui::test]
    fn whisper_saves_a_downloaded_model_or_a_file_whisper_cpp_loaded(cx: &mut TestAppContext) {
        let mut fixture = fixture(cx);
        let started = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = started.clone();
        fixture.services.local = Arc::new(move |request| {
            let file = request.file.clone().unwrap();
            seen.lock().unwrap().push(file.clone());
            Box::pin(async move {
                if file.ends_with("broken.bin") {
                    Err(failure(
                        "Could not load the whisper.cpp model: invalid model data",
                    ))
                } else {
                    Ok("http://127.0.0.1:1/v1".into())
                }
            })
        });
        let services = fixture.services.clone();
        fixture.view = cx.new(|cx| ProviderView::new(services, cx));
        fixture.settle(cx);

        if crate::product::local::whisper::unavailable().is_none() {
            fixture.set_on_device(
                crate::meeting::config::OnDeviceStatus {
                    soniqo_available: true,
                    apple_speech_available: true,
                    installed_stt_models: ["whisper-small".to_owned()].into_iter().collect(),
                    stt_downloads: Default::default(),
                    apple_foundation_unavailable: None,
                },
                cx,
            );
            fixture.pick("local_file", cx);
            assert_eq!(
                fixture.setting("current_stt_provider").as_deref(),
                Some("local_file")
            );
            assert_eq!(
                fixture.setting("current_stt_model").as_deref(),
                Some("whisper-small")
            );
        }

        let directory = tempfile::tempdir().unwrap();
        let broken = directory.path().join("broken.bin");
        let model = directory.path().join("ggml-small.bin");
        std::fs::write(&broken, b"ggml").unwrap();
        std::fs::write(&model, b"ggml").unwrap();
        fixture
            .view
            .update(cx, |view, cx| view.use_model_file(broken.clone(), cx));
        fixture.settle(cx);
        assert_eq!(fixture.setting("local_stt_model_path"), None);
        fixture.view.read_with(cx, |view, _| {
            assert!(
                view.status.contains("invalid model data"),
                "{}",
                view.status
            );
        });

        fixture
            .view
            .update(cx, |view, cx| view.use_model_file(model.clone(), cx));
        fixture.settle(cx);
        let model = std::fs::canonicalize(&model).unwrap();
        assert_eq!(
            fixture.setting("current_stt_provider").as_deref(),
            Some("local_file")
        );
        assert_eq!(
            fixture.setting("current_stt_model").as_deref(),
            Some("local-file")
        );
        assert_eq!(
            fixture.setting("local_stt_model_path"),
            Some(model.to_string_lossy().into_owned())
        );
        assert_eq!(started.lock().unwrap().last(), Some(&model));
        fixture.view.read_with(cx, |view, cx| {
            assert_eq!(view.model.read(cx).buffer.text, "local-file");
        });
        fixture.shutdown();
    }

    #[gpui::test]
    fn saving_the_model_keeps_an_api_key_typed_but_not_saved(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        let view = fixture.view.clone();
        view.update(cx, |view, cx| {
            view.expanded = Some("deepgram");
            view.secret.update(cx, |input, cx| {
                input.set_text("typed-key".into(), cx);
                cx.emit(InputEvent::Changed);
            });
        });
        cx.run_until_parked();
        // Picking a model from its menu saves the choice right away.
        view.update(cx, |view, cx| {
            view.draft = Some("deepgram");
            view.model
                .update(cx, |input, cx| input.set_text("nova-3".into(), cx));
            view.save_choice(cx);
        });
        fixture.settle(cx);
        view.read_with(cx, |view, cx| {
            assert_eq!(view.secret.read(cx).buffer.text, "typed-key");
            assert!(view.has_unsaved(cx));
        });
        fixture.shutdown();
    }

    #[gpui::test]
    fn rejected_model_choice_keeps_unsaved_provider_card_drafts(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        fixture.set_on_device(
            crate::meeting::config::OnDeviceStatus {
                soniqo_available: true,
                apple_speech_available: true,
                installed_stt_models: Default::default(),
                stt_downloads: Default::default(),
                apple_foundation_unavailable: Some(
                    "Enable Apple Intelligence in System Settings.".into(),
                ),
            },
            cx,
        );
        let view = fixture.view.clone();
        view.update(cx, |view, cx| {
            view.select_kind(ProviderKind::Llm, cx);
            view.expanded = Some("openai");
            view.secret.update(cx, |input, cx| {
                input.set_text("unsaved-openai-key".into(), cx);
                cx.emit(InputEvent::Changed);
            });
            view.dirty_card = true;
            view.draft = Some("apple_foundation");
            view.model.update(cx, |input, cx| {
                input.set_text(provider_catalog::APPLE_FOUNDATION_MODEL.into(), cx);
            });
            view.save_choice(cx);
        });
        fixture.settle(cx);
        view.read_with(cx, |view, cx| {
            assert_eq!(view.secret.read(cx).buffer.text, "unsaved-openai-key");
            assert!(view.has_unsaved(cx));
            assert!(
                view.status.contains("Enable Apple Intelligence"),
                "{}",
                view.status
            );
        });
        fixture.shutdown();
    }

    #[gpui::test]
    fn picking_a_provider_saves_a_model_for_it_and_never_blocks_leaving(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        // Leaves OpenAI's transcription model remembered for this session.
        fixture.pick("openai", cx);
        fixture.pick("deepgram", cx);
        assert_eq!(fixture.setting("current_stt_provider").unwrap(), "deepgram");
        assert_eq!(
            fixture.setting("current_stt_model").unwrap(),
            "nova-3-general"
        );
        assert!(fixture.view.read_with(cx, |view, cx| !view.has_unsaved(cx)));
        // A language model provider whose models are typed waits for one, without
        // holding the page, and never takes its transcription model.
        fixture
            .view
            .update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        fixture.pick("openai", cx);
        assert_eq!(fixture.setting("current_llm_provider"), None);
        assert!(fixture.view.read_with(cx, |view, cx| !view.has_unsaved(cx)));
        fixture.shutdown();
    }

    #[gpui::test]
    fn switching_providers_drops_retired_presets_while_keeping_manual_models(
        cx: &mut TestAppContext,
    ) {
        let fixture = fixture(cx);
        fixture
            .view
            .update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        fixture.settle(cx);

        // 1. Catalog selection keeps provenance across tab switches and drops retired presets.
        fixture.view.update(cx, |view, cx| {
            let signature = view.discovery_signature("lmstudio", cx);
            view.discovery_seq = view.discovery_seq.wrapping_add(1);
            let request_id = view.discovery_seq;
            view.fetched_models.insert(
                (ProviderKind::Llm, "lmstudio".into()),
                FetchedModels {
                    signature,
                    request_id,
                    models: vec![crate::product::provider_models::ModelEntry {
                        id: "old-preset".into(),
                        label: "old-preset".into(),
                    }],
                    loading: false,
                    loaded: true,
                },
            );
            view.manual_model = false;
            view.saved_from_catalog
                .insert((ProviderKind::Llm, "lmstudio".into()), true);
            view.draft = Some("lmstudio");
            view.model
                .update(cx, |input, cx| input.set_text("old-preset".into(), cx));
            view.save_choice(cx);
        });
        fixture.settle(cx);
        fixture
            .view
            .update(cx, |view, cx| view.select_kind(ProviderKind::Stt, cx));
        fixture.settle(cx);
        fixture
            .view
            .update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        fixture.settle(cx);
        fixture.view.update(cx, |view, cx| {
            let signature = view.discovery_signature("lmstudio", cx);
            view.discovery_seq = view.discovery_seq.wrapping_add(1);
            let request_id = view.discovery_seq;
            view.fetched_models.insert(
                (ProviderKind::Llm, "lmstudio".into()),
                FetchedModels {
                    signature,
                    request_id,
                    models: vec![crate::product::provider_models::ModelEntry {
                        id: "new-preset".into(),
                        label: "new-preset".into(),
                    }],
                    loading: false,
                    loaded: true,
                },
            );
        });
        fixture.pick("google_vertex_ai", cx);
        fixture.pick("lmstudio", cx);
        assert_eq!(fixture.setting("current_llm_model").unwrap(), "new-preset");

        // 2. A saved unlisted custom ID survives reopening settings even with a populated catalog.
        fixture.view.update(cx, |view, cx| {
            view.manual_model = true;
            view.model
                .update(cx, |input, cx| input.set_text("custom-local".into(), cx));
            view.save_choice(cx);
        });
        fixture.settle(cx);
        let reopened = cx.new(|cx| ProviderView::new(fixture.services.clone(), cx));
        for _ in 0..400 {
            cx.run_until_parked();
            if reopened.read_with(cx, |view, _| {
                view.snapshot.is_some()
                    && view.operation.is_none()
                    && view.on_device.is_some()
                    && !view.on_device_loading
            }) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        reopened.update(cx, |view, cx| {
            view.select_kind(ProviderKind::Llm, cx);
            let signature = view.discovery_signature("lmstudio", cx);
            view.discovery_seq = view.discovery_seq.wrapping_add(1);
            let request_id = view.discovery_seq;
            view.fetched_models.insert(
                (ProviderKind::Llm, "lmstudio".into()),
                FetchedModels {
                    signature,
                    request_id,
                    models: vec![crate::product::provider_models::ModelEntry {
                        id: "new-preset".into(),
                        label: "new-preset".into(),
                    }],
                    loading: false,
                    loaded: true,
                },
            );
            view.pick_provider("google_vertex_ai", cx);
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if reopened.read_with(cx, |view, _| view.operation.is_none() && !view.queued) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        reopened.update(cx, |view, cx| view.pick_provider("lmstudio", cx));
        for _ in 0..400 {
            cx.run_until_parked();
            if reopened.read_with(cx, |view, _| view.operation.is_none() && !view.queued) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(
            fixture.setting("current_llm_model").unwrap(),
            "custom-local"
        );
        fixture.shutdown();
    }

    #[gpui::test]
    fn a_provider_picked_while_another_saves_is_saved_after_it(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        fixture.view.update(cx, |view, cx| {
            view.pick_provider("deepgram", cx);
            assert!(view.operation.is_some(), "the first choice is still saving");
            view.pick_provider("assemblyai", cx);
        });
        fixture.settle(cx);
        assert_eq!(
            fixture.setting("current_stt_provider").unwrap(),
            "assemblyai"
        );
        assert_eq!(
            fixture.setting("current_stt_model").unwrap(),
            "assemblyai-stt-3-7"
        );
        // Picking the saved provider again before another pick's save finishes keeps it.
        fixture.view.update(cx, |view, cx| {
            view.pick_provider("deepgram", cx);
            view.pick_provider("assemblyai", cx);
        });
        fixture.settle(cx);
        assert_eq!(
            fixture.setting("current_stt_provider").unwrap(),
            "assemblyai"
        );
        fixture.shutdown();
    }

    /// A Pro account with nothing chosen kept "Transcription provider needed" until Anarlog
    /// was picked by hand. Turning paid now saves Anarlog's hosted models for a missing
    /// transcription choice and an unusable language model, as shipping does.
    #[gpui::test]
    fn turning_paid_saves_anarlog_for_missing_and_unusable_choices(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        // OpenAI without an API key cannot answer.
        futures::executor::block_on(
            fixture
                .runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO app_settings (id, value_json) VALUES ('current_llm_provider', '\"openai\"'), ('current_llm_model', '\"gpt-5\"')".into(),
                            vec![],
                        )
                        .await
                        .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        let services = fixture.services.clone();
        let _watch = cx.update(|cx| configure_when_paid(services, false, cx));
        cx.run_until_parked();
        assert_eq!(fixture.setting("current_stt_provider"), None);
        set_paid(cx);
        for _ in 0..400 {
            cx.run_until_parked();
            if fixture.setting("current_llm_model").as_deref() == Some("Auto") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(fixture.setting("current_stt_provider").unwrap(), "anarlog");
        assert_eq!(fixture.setting("current_stt_model").unwrap(), "cloud");
        assert_eq!(fixture.setting("current_llm_provider").unwrap(), "anarlog");
        assert_eq!(fixture.setting("current_llm_model").unwrap(), "Auto");
        fixture.shutdown();
    }

    #[gpui::test]
    fn reopening_ai_shows_the_saved_provider_instead_of_an_unsaved_pick(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        futures::executor::block_on(
            fixture
                .runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute(
                            "INSERT INTO app_settings (id, value_json) VALUES ('current_llm_provider', '\"ollama\"'), ('current_llm_model', '\"llama3.2\"')".into(),
                            vec![],
                        )
                        .await
                        .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        cx.update(crate::ui::theme::UiFonts::init);
        let services = fixture.services.clone();
        cx.update(|cx| cx.set_global(services));
        let runtime = fixture.runtime.clone();
        let (pane, cx) = cx.add_window_view(|window, cx| {
            super::super::ProductPane::new(
                super::super::LaneContext { runtime },
                super::super::ProductRoute::Intelligence,
                window,
                cx,
            )
        });
        let summaries = pane.read_with(cx, |pane, _| pane.providers[1].clone());
        let settle = |cx: &mut gpui::VisualTestContext| {
            for _ in 0..400 {
                cx.run_until_parked();
                if summaries.read_with(cx, |view, _| {
                    view.snapshot.is_some()
                        && view.operation.is_none()
                        && view.pending_reload.is_none()
                        && !view.queued
                }) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("provider view did not settle");
        };
        settle(cx);
        assert_eq!(summaries.read_with(cx, |view, _| view.provider()), "ollama");

        summaries.update(cx, |view, cx| view.pick_provider("custom", cx));
        settle(cx);
        assert_eq!(summaries.read_with(cx, |view, _| view.provider()), "custom");
        assert_eq!(fixture.setting("current_llm_provider").unwrap(), "ollama");

        for page in ["app", "intelligence"] {
            pane.update(cx, |pane, cx| {
                pane.select_page(super::super::navigation::page(page), cx)
            });
        }
        settle(cx);
        assert_eq!(summaries.read_with(cx, |view, _| view.provider()), "ollama");

        drop(pane);
        fixture.shutdown();
    }

    /// FAS-78: an EU account turning paid was switched to Anarlog Cloud (US) without being
    /// asked. It now waits for its processing choice, and only Anarlog Cloud (US) saves the
    /// hosted models.
    /// The processing question the paid check asks, once its runtime job lands.
    fn asked(cx: &mut TestAppContext) -> Option<super::super::processing::Question> {
        let read = |cx: &mut TestAppContext| {
            cx.read(|cx| {
                cx.try_global::<super::super::processing::Ask>()
                    .and_then(|ask| ask.0.clone())
            })
        };
        for _ in 0..400 {
            cx.run_until_parked();
            if read(cx).is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        read(cx)
    }

    /// Locks `key` to `value_json` the way managed_settings.json does.
    fn lock(fixture: &Fixture, key: &'static str, value_json: &'static str) {
        futures::executor::block_on(
            fixture
                .runtime
                .submit(move |services| async move {
                    for table in ["app_settings", "managed_app_settings"] {
                        services
                            .executor
                            .execute(
                                format!("INSERT INTO {table} (id, value_json) VALUES (?1, ?2)"),
                                vec![json!(key), json!(value_json)],
                            )
                            .await
                            .map_err(failure)?;
                    }
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
    }

    #[gpui::test]
    fn an_eu_account_is_asked_before_paid_defaults_switch_it_to_anarlog_cloud(
        cx: &mut TestAppContext,
    ) {
        use super::super::processing::{DEVICE_AVAILABLE, ProcessingRegion, Question, choose};
        let fixture = fixture(cx);
        let services = fixture.services.clone();
        let _watch = cx.update(|cx| configure_when_paid(services, true, cx));
        set_paid(cx);
        assert_eq!(
            asked(cx),
            Some(Question {
                account: "user".into(),
                device: DEVICE_AVAILABLE,
            })
        );
        assert_eq!(fixture.setting("current_stt_provider"), None);
        assert_eq!(fixture.setting("current_llm_provider"), None);

        let answer = |region| {
            futures::executor::block_on(choose(&fixture.runtime, "user", region)).unwrap();
            let services = fixture.services.clone();
            futures::executor::block_on(
                fixture
                    .runtime
                    .service(move |_| async move { configure_paid(&services, "user", true).await })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        assert!(matches!(answer(ProcessingRegion::Device), Paid::Done));
        assert_eq!(fixture.setting("current_stt_provider"), None);
        assert_eq!(fixture.setting("current_llm_provider"), None);
        assert!(matches!(answer(ProcessingRegion::Us), Paid::Done));
        assert_eq!(fixture.setting("current_stt_provider").unwrap(), "anarlog");
        assert_eq!(fixture.setting("current_llm_provider").unwrap(), "anarlog");
        fixture.shutdown();
    }

    /// The plan can load before the sign-in pins the account's EU region. The sign-in country
    /// still keeps the paid defaults from switching it to Anarlog Cloud (US).
    #[gpui::test]
    fn an_eu_sign_in_is_asked_even_when_the_plan_loads_before_its_region_is_pinned(
        cx: &mut TestAppContext,
    ) {
        let fixture = fixture(cx);
        let services = fixture.services.clone();
        cx.update(|cx| cx.set_global(super::super::processing::SignedInFromEu(true)));
        let _watch = cx.update(|cx| configure_when_paid(services, false, cx));
        set_paid(cx);
        assert_eq!(
            asked(cx).map(|question| question.account).as_deref(),
            Some("user")
        );
        assert_eq!(fixture.setting("current_stt_provider"), None);
        assert_eq!(fixture.setting("current_llm_provider"), None);
        fixture.shutdown();
    }

    /// Whether no remote provider stays active, which lets the EU choice offer "This device".
    fn local(fixture: &Fixture) -> bool {
        let services = fixture.services.clone();
        futures::executor::block_on(
            fixture
                .runtime
                .service(move |_| async move { paid_defaults(&services).await })
                .unwrap()
                .receive(),
        )
        .unwrap()
        .1
    }

    /// With transcription locked to a cloud provider, "This device" would not keep meetings on
    /// this computer, so the EU choice offers the user's own provider instead.
    #[gpui::test]
    fn a_locked_provider_keeps_this_device_out_of_the_eu_choice(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        assert!(local(&fixture));
        lock(&fixture, "current_stt_provider", "\"deepgram\"");
        assert!(!local(&fixture));
        fixture.shutdown();
    }

    /// A cloud transcription provider the user already chose stays active after "This device",
    /// so the EU choice offers the user's own provider instead.
    #[gpui::test]
    fn a_chosen_provider_keeps_this_device_out_of_the_eu_choice(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        fixture.pick("deepgram", cx);
        assert!(!local(&fixture));
        fixture.shutdown();
    }

    /// An on-device transcription provider the user already chose keeps meetings on this
    /// computer, so "This device" stays on offer.
    #[gpui::test]
    fn an_on_device_provider_keeps_this_device_in_the_eu_choice(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        fixture.pick("soniqo", cx);
        assert!(local(&fixture));
        fixture.shutdown();
    }

    /// A language model locked by managed_settings.json failed the whole paid-defaults
    /// transaction, so a missing transcription provider was never saved either. The managed
    /// kind now keeps its value and the other one still gets Anarlog's hosted model.
    /// A provider choice, endpoint or AI switch that `managed_settings.json` pins reads as managed,
    /// so the page locks it and says who set it.
    #[gpui::test]
    fn provider_settings_pinned_by_policy_read_as_managed(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        lock(&fixture, "current_llm_provider", "\"ollama\"");
        lock(
            &fixture,
            "ai_provider:llm:ollama",
            r#"{"type":"llm","base_url":"http://localhost:11434/v1","api_key":""}"#,
        );
        lock(&fixture, "intelligence_disabled", "true");
        fixture.view.update(cx, |view, cx| {
            view.reload(ReloadRestore::All, cx);
            view.select_kind(ProviderKind::Llm, cx);
        });
        fixture.settle(cx);
        fixture.view.read_with(cx, |view, _| {
            assert!(view.provider_locked());
            assert!(!view.model_locked());
            assert!(view.card_managed("ollama"));
            assert!(!view.card_managed("openai"));
            assert!(view.snapshot.as_ref().unwrap().intelligence_off);
        });
        fixture
            .view
            .update(cx, |view, cx| view.select_kind(ProviderKind::Stt, cx));
        fixture
            .view
            .read_with(cx, |view, _| assert!(!view.provider_locked()));
        fixture.shutdown();
    }

    #[gpui::test]
    fn a_pinned_own_model_file_can_still_be_chosen(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        lock(&fixture, "current_stt_provider", "\"local_file\"");
        lock(&fixture, "current_stt_model", "\"local-file\"");
        cx.update(crate::ui::theme::UiFonts::init);
        let services = fixture.services.clone();
        let (view, cx) = cx.add_window_view(|_, cx| ProviderView::new(services, cx));
        for _ in 0..400 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
            if cx.debug_bounds("model-file").is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        view.read_with(cx, |view, _| assert!(view.model_locked()));
        assert!(cx.debug_bounds("model-file").is_some());
        drop(view);
        fixture.shutdown();
    }

    #[gpui::test]
    fn providers_not_in_use_are_added_from_add_model_and_saved_once_complete(
        cx: &mut TestAppContext,
    ) {
        let fixture = fixture(cx);
        fixture.pick("deepgram", cx);
        // Settings kept only in the pre-2.0 document still count as in use, and ChatGPT, folded
        // into OpenAI's card, keeps that card listed while selected without its credential.
        futures::executor::block_on(
            fixture
                .runtime
                .submit(move |services| async move {
                    for (id, value) in [
                        (
                            "legacy_settings_document",
                            json!({"ai": {"stt": {"gladia": {"api_key": "key"}}}}).to_string(),
                        ),
                        ("current_llm_provider", json!("chatgpt").to_string()),
                    ] {
                        services
                            .executor
                            .execute(
                                "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES (?1, ?2)".into(),
                                vec![json!(id), json!(value)],
                            )
                            .await
                            .map_err(failure)?;
                    }
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        cx.update(crate::ui::theme::UiFonts::init);
        let services = fixture.services.clone();
        let (view, cx) = cx.add_window_view(|_, cx| ProviderView::new(services, cx));
        cx.simulate_resize(gpui::size(px(900.), px(4000.)));
        for _ in 0..400 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
            if cx.debug_bounds("provider-card-deepgram").is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(cx.debug_bounds("provider-card-deepgram").is_some());
        assert!(cx.debug_bounds("provider-card-gladia").is_some());
        assert!(cx.debug_bounds("provider-card-assemblyai").is_none());

        let offered = view.read_with(cx, |view, _| {
            view.addable()
                .iter()
                .map(|info| info.id)
                .collect::<Vec<_>>()
        });
        assert!(offered.contains(&"assemblyai"), "{offered:?}");
        assert!(!offered.contains(&"deepgram"), "{offered:?}");

        // Picked in Add model, a provider opens as a card that Cancel drops unsaved.
        view.update(cx, |view, cx| view.add_provider("assemblyai", cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("provider-card-assemblyai").is_some());
        let cancel = cx
            .debug_bounds("adding-cancel")
            .expect("the added card's Cancel");
        cx.simulate_click(cancel.center(), gpui::Modifiers::none());
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("provider-card-assemblyai").is_none());

        // It isn't saved without its API key, and stays listed once it is.
        view.update(cx, |view, cx| {
            view.add_provider("assemblyai", cx);
            view.save_provider(cx);
        });
        assert_eq!(
            view.read_with(cx, |view, _| (view.adding, view.status.clone())),
            (Some("assemblyai"), "Enter an API key.".to_owned())
        );
        view.update(cx, |view, cx| {
            view.secret
                .update(cx, |input, cx| input.set_text("key".into(), cx));
            view.save_provider(cx);
        });
        crate::test_support::wait_until(cx.executor(), "the added provider saved", || {
            view.read_with(cx, |view, _| {
                view.adding.is_none() && view.operation.is_none() && view.pending_reload.is_none()
            })
        });
        assert!(view.read_with(cx, |view, _| view.configured("assemblyai")));
        view.update(cx, |view, cx| view.toggle_card("assemblyai", cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("provider-card-assemblyai").is_some());

        view.update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        for _ in 0..400 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
            if cx.debug_bounds("provider-card-openai").is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(cx.debug_bounds("provider-card-openai").is_some());
        assert!(cx.debug_bounds("provider-card-anthropic").is_none());
        drop(view);
        fixture.shutdown();
    }

    #[gpui::test]
    fn dropping_an_added_card_cancels_the_sign_in_started_from_it(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        fixture.view.update(cx, |view, cx| {
            view.select_kind(ProviderKind::Llm, cx);
            view.add_provider("moonshot", cx);
            view.start_subscription_connect("kimi_code", cx);
        });
        let cancel = fixture.view.read_with(cx, |view, _| {
            view.subscription_connect.as_ref().unwrap().cancel.clone()
        });
        fixture.view.update(cx, |view, cx| view.drop_draft(cx));
        assert!(cancel.is_cancelled());
        assert!(
            fixture
                .view
                .read_with(cx, |view, _| view.subscription_connect.is_none())
        );
        fixture.shutdown();
    }

    #[gpui::test]
    fn dropping_an_added_antigravity_card_cancels_its_sign_in(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        let cancel = fixture.view.update(cx, |view, cx| {
            view.select_kind(ProviderKind::Llm, cx);
            view.add_provider(crate::meeting::antigravity::PROVIDER, cx);
            view.antigravity.start_test_sign_in()
        });
        fixture.view.update(cx, |view, cx| view.drop_draft(cx));
        assert!(cancel.is_cancelled());
        fixture.shutdown();
    }

    #[gpui::test]
    fn paid_defaults_leave_managed_provider_settings_alone(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        lock(&fixture, "current_llm_provider", "\"\"");
        let services = fixture.services.clone();
        futures::executor::block_on(
            fixture
                .runtime
                .service(move |_| async move { configure_paid(&services, "user", false).await })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(fixture.setting("current_stt_provider").unwrap(), "anarlog");
        assert_eq!(fixture.setting("current_llm_provider").unwrap(), "");
        assert_eq!(fixture.setting("current_llm_model"), None);
        fixture.shutdown();
    }

    #[gpui::test]
    fn a_choice_saved_while_paid_defaults_are_decided_is_kept(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        let services = fixture.services.clone();
        // Decided with nothing saved, so both kinds would get Anarlog.
        let (statements, _) = futures::executor::block_on(
            fixture
                .runtime
                .service(move |_| async move { paid_defaults(&services).await })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(!statements.is_empty());
        // The user saves a provider before those defaults are written.
        fixture.pick("deepgram", cx);
        let written = futures::executor::block_on(
            fixture
                .runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute_transaction(statements)
                        .await
                        .map_err(failure)
                })
                .unwrap()
                .receive(),
        );
        assert!(written.is_err(), "the stale defaults are rejected");
        assert_eq!(fixture.setting("current_stt_provider").unwrap(), "deepgram");
        assert_eq!(fixture.setting("current_llm_provider"), None);
        fixture.shutdown();
    }

    #[gpui::test]
    fn picking_anarlog_saves_its_hosted_model(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        // Picked while the hosted model is locked, it was saved with no model, which no start
        // could use even after the plan began.
        fixture.pick("anarlog", cx);
        assert_eq!(fixture.setting("current_stt_model").unwrap(), "cloud");
        fixture.pick("deepgram", cx);
        set_paid(cx);
        fixture.pick("anarlog", cx);
        assert_eq!(fixture.setting("current_stt_model").unwrap(), "cloud");
        fixture
            .view
            .update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        fixture.pick("anarlog", cx);
        assert_eq!(fixture.setting("current_llm_model").unwrap(), "Auto");
        fixture.shutdown();
    }

    #[gpui::test]
    fn picking_on_device_providers_saves_soniqo_and_apple_foundation(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        fixture.pick("deepgram", cx);

        // Undownloaded local providers must not replace the working provider.
        fixture.pick("soniqo", cx);
        assert_eq!(fixture.setting("current_stt_provider").unwrap(), "deepgram");
        fixture.view.read_with(cx, |view, _| {
            assert!(
                view.status.contains("Pick a model to download"),
                "{}",
                view.status
            );
        });

        // With only Batch downloaded, picking Soniqo defaults to Batch and rejects Streaming.
        fixture.set_on_device(
            crate::meeting::config::OnDeviceStatus {
                soniqo_available: true,
                apple_speech_available: true,
                installed_stt_models: ["soniqo-parakeet-batch".to_owned()].into_iter().collect(),
                stt_downloads: Default::default(),
                apple_foundation_unavailable: Some(
                    "Enable Apple Intelligence in System Settings.".into(),
                ),
            },
            cx,
        );
        fixture.pick("soniqo", cx);
        assert_eq!(fixture.setting("current_stt_provider").unwrap(), "soniqo");
        assert_eq!(
            fixture.setting("current_stt_model").unwrap(),
            "soniqo-parakeet-batch"
        );
        fixture.view.update(cx, |view, cx| {
            view.model.update(cx, |input, cx| {
                input.set_text("soniqo-parakeet-streaming".into(), cx)
            });
            view.save_choice(cx);
        });
        fixture.settle(cx);
        assert_eq!(
            fixture.setting("current_stt_model").unwrap(),
            "soniqo-parakeet-batch"
        );

        // Unavailable Apple Intelligence refuses selection until availability changes on refresh.
        set_paid(cx);
        fixture
            .view
            .update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        fixture.settle(cx);
        fixture.pick("anarlog", cx);
        assert_eq!(fixture.setting("current_llm_provider").unwrap(), "anarlog");
        fixture.pick("apple_foundation", cx);
        assert_eq!(fixture.setting("current_llm_provider").unwrap(), "anarlog");
        fixture.view.read_with(cx, |view, _| {
            assert!(
                view.status.contains("Enable Apple Intelligence"),
                "{}",
                view.status
            );
        });

        *fixture.on_device.lock().unwrap() = crate::meeting::config::OnDeviceStatus {
            soniqo_available: true,
            apple_speech_available: true,
            installed_stt_models: Default::default(),
            stt_downloads: Default::default(),
            apple_foundation_unavailable: None,
        };
        fixture.view.update(cx, |view, cx| view.refresh(cx));
        fixture.settle(cx);
        fixture.pick("apple_foundation", cx);
        assert_eq!(
            fixture.setting("current_llm_provider").unwrap(),
            "apple_foundation"
        );
        assert_eq!(
            fixture.setting("current_llm_model").unwrap(),
            provider_catalog::APPLE_FOUNDATION_MODEL
        );
        fixture.shutdown();
    }

    #[gpui::test]
    fn picking_an_undownloaded_model_downloads_it_then_uses_it(cx: &mut TestAppContext) {
        use anlg_model_downloader::DownloadStatus;

        let fixture = fixture(cx);
        fixture.pick("deepgram", cx);
        let requested = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = requested.clone();
        let _subscription = cx.update(|cx| {
            cx.subscribe(&fixture.view, move |_, DownloadModel(model), _| {
                recorded.lock().unwrap().push(model.clone())
            })
        });

        // Whisper with neither a downloaded model nor its own file waits for a pick too, rather
        // than asking for a file straight away.
        if crate::product::local::whisper::unavailable().is_none() {
            fixture.pick("local_file", cx);
            fixture.view.read_with(cx, |view, _| {
                assert_eq!(view.provider(), "local_file");
                assert!(view.model_menu);
            });
            assert_eq!(fixture.setting("current_stt_provider").unwrap(), "deepgram");
        }

        // With nothing on disk, Soniqo waits as a draft that offers its models for download.
        fixture.pick("soniqo", cx);
        fixture.view.update(cx, |view, cx| {
            assert_eq!(view.provider(), "soniqo");
            assert!(view.models("soniqo", cx).iter().any(|(id, _, detail)| {
                id == "soniqo-parakeet-batch" && detail.as_deref() == Some("Download")
            }));
            view.pick_model("soniqo-parakeet-batch".into(), cx);
        });
        assert_eq!(*requested.lock().unwrap(), ["soniqo-parakeet-batch"]);
        assert_eq!(fixture.setting("current_stt_provider").unwrap(), "deepgram");

        let mut status = fixture.on_device.lock().unwrap().clone();
        status.stt_downloads.insert(
            "soniqo-parakeet-batch".into(),
            DownloadStatus::Downloading(42),
        );
        *fixture.on_device.lock().unwrap() = status.clone();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        fixture.view.read_with(cx, |view, _| {
            assert_eq!(view.downloading.as_deref(), Some("soniqo-parakeet-batch"));
            assert_eq!(view.download_percent("soniqo-parakeet-batch"), Some(42));
        });

        // Once it's on disk, it becomes the transcription model.
        status
            .stt_downloads
            .insert("soniqo-parakeet-batch".into(), DownloadStatus::Completed);
        status
            .installed_stt_models
            .insert("soniqo-parakeet-batch".into());
        *fixture.on_device.lock().unwrap() = status;
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        fixture.settle(cx);
        assert_eq!(fixture.setting("current_stt_provider").unwrap(), "soniqo");
        assert_eq!(
            fixture.setting("current_stt_model").unwrap(),
            "soniqo-parakeet-batch"
        );
        fixture.shutdown();
    }

    #[gpui::test]
    fn a_pick_made_while_a_model_downloads_replaces_it(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        let mut status = fixture.on_device.lock().unwrap().clone();
        status
            .installed_stt_models
            .insert("soniqo-parakeet-batch".into());
        fixture.set_on_device(status.clone(), cx);
        fixture.pick("soniqo", cx);
        fixture.view.update(cx, |view, cx| {
            view.pick_model("soniqo-parakeet-streaming".into(), cx);
            view.pick_model("soniqo-parakeet-batch".into(), cx);
        });
        fixture.settle(cx);

        // Streaming finishing later doesn't replace Batch, picked after it.
        status
            .installed_stt_models
            .insert("soniqo-parakeet-streaming".into());
        *fixture.on_device.lock().unwrap() = status;
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        fixture.settle(cx);
        assert_eq!(
            fixture.setting("current_stt_model").unwrap(),
            "soniqo-parakeet-batch"
        );
        fixture.shutdown();
    }

    #[gpui::test]
    fn picking_a_model_already_downloading_follows_that_download(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        let mut status = fixture.on_device.lock().unwrap().clone();
        status.stt_downloads.insert(
            "soniqo-parakeet-batch".into(),
            anlg_model_downloader::DownloadStatus::Downloading(30),
        );
        fixture.set_on_device(status, cx);
        let requested = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = requested.clone();
        let _subscription = cx.update(|cx| {
            cx.subscribe(&fixture.view, move |_, DownloadModel(model), _| {
                recorded.lock().unwrap().push(model.clone())
            })
        });
        fixture.pick("soniqo", cx);
        fixture.view.update(cx, |view, cx| {
            view.pick_model("soniqo-parakeet-batch".into(), cx)
        });
        assert!(requested.lock().unwrap().is_empty());
        fixture.view.read_with(cx, |view, _| {
            assert_eq!(view.downloading.as_deref(), Some("soniqo-parakeet-batch"))
        });
        fixture.shutdown();
    }

    #[gpui::test]
    fn a_retry_after_a_failed_download_is_saved_once_it_finishes(cx: &mut TestAppContext) {
        use anlg_model_downloader::DownloadStatus;

        let fixture = fixture(cx);
        fixture.pick("deepgram", cx);
        let mut status = fixture.on_device.lock().unwrap().clone();
        status.stt_downloads.insert(
            "soniqo-parakeet-batch".into(),
            DownloadStatus::Failed("connection reset".into()),
        );
        fixture.set_on_device(status.clone(), cx);
        let requested = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = requested.clone();
        let _subscription = cx.update(|cx| {
            cx.subscribe(&fixture.view, move |_, DownloadModel(model), _| {
                recorded.lock().unwrap().push(model.clone())
            })
        });
        fixture.pick("soniqo", cx);
        fixture.view.update(cx, |view, cx| {
            view.pick_model("soniqo-parakeet-batch".into(), cx)
        });
        assert_eq!(*requested.lock().unwrap(), ["soniqo-parakeet-batch"]);

        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        fixture.view.read_with(cx, |view, _| {
            assert_eq!(view.downloading.as_deref(), Some("soniqo-parakeet-batch"));
            assert!(view.status.is_empty(), "{}", view.status);
        });

        status.stt_downloads.insert(
            "soniqo-parakeet-batch".into(),
            DownloadStatus::Downloading(10),
        );
        *fixture.on_device.lock().unwrap() = status.clone();
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        cx.run_until_parked();
        status
            .stt_downloads
            .insert("soniqo-parakeet-batch".into(), DownloadStatus::Completed);
        status
            .installed_stt_models
            .insert("soniqo-parakeet-batch".into());
        *fixture.on_device.lock().unwrap() = status;
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        fixture.settle(cx);
        assert_eq!(fixture.setting("current_stt_provider").unwrap(), "soniqo");
        assert_eq!(
            fixture.setting("current_stt_model").unwrap(),
            "soniqo-parakeet-batch"
        );
        fixture.shutdown();
    }

    #[gpui::test]
    fn a_model_picked_to_download_is_saved_after_settings_closes(cx: &mut TestAppContext) {
        let mut fixture = fixture(cx);
        fixture.pick("deepgram", cx);
        fixture.pick("soniqo", cx);
        fixture.view.update(cx, |view, cx| {
            view.pick_model("soniqo-parakeet-batch".into(), cx)
        });

        // Settings closes before the download ends, and its views go with it.
        let services = fixture.services.clone();
        drop(std::mem::replace(
            &mut fixture.view,
            cx.new(|cx| ProviderView::new(services, cx)),
        ));
        fixture.settle(cx);
        let mut status = fixture.on_device.lock().unwrap().clone();
        status
            .installed_stt_models
            .insert("soniqo-parakeet-batch".into());
        *fixture.on_device.lock().unwrap() = status;
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        crate::test_support::wait_until(cx.executor(), "the downloaded model saved", || {
            fixture.setting("current_stt_provider").as_deref() == Some("soniqo")
        });
        assert_eq!(fixture.setting("current_stt_provider").unwrap(), "soniqo");
        assert_eq!(
            fixture.setting("current_stt_model").unwrap(),
            "soniqo-parakeet-batch"
        );
        fixture.shutdown();
    }

    #[gpui::test]
    fn the_last_model_picked_to_download_wins_across_closed_settings(cx: &mut TestAppContext) {
        let mut fixture = fixture(cx);
        fixture.pick("deepgram", cx);
        let reopen = |fixture: &mut Fixture, cx: &mut TestAppContext| {
            let services = fixture.services.clone();
            drop(std::mem::replace(
                &mut fixture.view,
                cx.new(|cx| ProviderView::new(services, cx)),
            ));
            fixture.settle(cx);
        };
        fixture.pick("soniqo", cx);
        fixture.view.update(cx, |view, cx| {
            view.pick_model("soniqo-parakeet-batch".into(), cx)
        });
        reopen(&mut fixture, cx);
        fixture.pick("soniqo", cx);
        fixture.view.update(cx, |view, cx| {
            view.pick_model("soniqo-parakeet-streaming".into(), cx)
        });
        reopen(&mut fixture, cx);

        // Batch, picked first, finishes first; Streaming, picked last, is the one saved.
        let install = |fixture: &Fixture, model: &str, cx: &mut TestAppContext| {
            fixture
                .on_device
                .lock()
                .unwrap()
                .installed_stt_models
                .insert(model.into());
            cx.executor()
                .advance_clock(std::time::Duration::from_secs(1));
        };
        install(&fixture, "soniqo-parakeet-batch", cx);
        cx.run_until_parked();
        install(&fixture, "soniqo-parakeet-streaming", cx);
        crate::test_support::wait_until(cx.executor(), "the last pick saved", || {
            fixture.setting("current_stt_model").as_deref() == Some("soniqo-parakeet-streaming")
        });
        assert_eq!(fixture.setting("current_stt_provider").unwrap(), "soniqo");
        assert_eq!(
            fixture.setting("current_stt_model").unwrap(),
            "soniqo-parakeet-streaming"
        );
        fixture.shutdown();
    }

    #[gpui::test]
    fn a_model_picked_to_download_survives_leaving_and_reopening_ai(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        fixture.pick("deepgram", cx);
        fixture.pick("soniqo", cx);
        fixture.view.update(cx, |view, cx| {
            view.pick_model("soniqo-parakeet-batch".into(), cx)
        });

        // Coming back to AI selects its kind and refreshes, as the page change does.
        fixture.view.update(cx, |view, cx| {
            view.select_kind(ProviderKind::Stt, cx);
            view.refresh(cx);
        });
        fixture.settle(cx);
        assert_eq!(
            fixture.view.read_with(cx, |view, _| view.provider()),
            "soniqo"
        );

        fixture
            .on_device
            .lock()
            .unwrap()
            .installed_stt_models
            .insert("soniqo-parakeet-batch".into());
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(1));
        fixture.settle(cx);
        assert_eq!(fixture.setting("current_stt_provider").unwrap(), "soniqo");
        assert_eq!(
            fixture.setting("current_stt_model").unwrap(),
            "soniqo-parakeet-batch"
        );
        fixture.shutdown();
    }

    /// The Models surface with one downloaded transcription model, whose Use saves Deepgram as
    /// the transcription choice.
    struct UseSavesDeepgram(desktop_runtime::RuntimeHandle);

    impl super::super::services::ProductServices for UseSavesDeepgram {
        fn load(
            &self,
            _: super::super::services::Surface,
            _: super::super::services::Request,
        ) -> futures::future::BoxFuture<'static, Result<super::super::services::Panel>> {
            use super::super::services::{Action, Panel, Row, Scope};
            let operations = [
                ("use", "Use", Action::StartModel),
                ("delete", "Delete", Action::DeleteModel),
            ]
            .map(|(suffix, label, action)| {
                super::super::local::operation(
                    &format!("parakeet:{suffix}"),
                    label,
                    action,
                    Some("parakeet"),
                )
            });
            Box::pin(async move {
                Ok(Panel {
                    scope: Scope::default(),
                    status: "".into(),
                    rows: Arc::from([Row {
                        id: "parakeet".into(),
                        title: "Parakeet".into(),
                        detail: "Downloaded".into(),
                    }]),
                    fields: Arc::from([]),
                    operations: Arc::from(operations),
                    permissions_ready: true,
                })
            })
        }

        fn perform(
            &self,
            _: super::super::services::Surface,
            _: super::super::services::Request,
            _: super::super::services::Mutation,
        ) -> futures::future::BoxFuture<'static, Result<super::super::services::Outcome>> {
            let saved = self.0.submit(|services| async move {
                services
                    .executor
                    .execute(
                        "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES ('current_stt_provider', '\"deepgram\"'), ('current_stt_model', '\"nova-3\"')".into(),
                        vec![],
                    )
                    .await
                    .map_err(failure)?;
                Ok(())
            });
            Box::pin(async move {
                saved?.receive().await?;
                Ok(super::super::services::Outcome::Refresh)
            })
        }
    }

    #[gpui::test]
    fn a_model_used_on_device_shows_in_the_transcription_picker(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        cx.update(crate::ui::theme::UiFonts::init);
        let services = fixture.services.clone();
        cx.update(|cx| cx.set_global(services));
        let runtime = fixture.runtime.clone();
        let models = Arc::new(UseSavesDeepgram(runtime.clone()));
        let (pane, cx) = cx.add_window_view(|window, cx| {
            super::super::ProductPane::with_services(
                super::super::LaneContext { runtime },
                super::super::ProductRoute::Models,
                models,
                None,
                Default::default(),
                window,
                cx,
            )
        });
        cx.simulate_resize(gpui::size(px(900.), px(1600.)));
        let transcription = pane.read_with(cx, |pane, _| pane.providers[0].clone());
        let settle = |cx: &mut gpui::VisualTestContext| {
            crate::test_support::wait_until(cx.executor(), "the provider view settle", || {
                transcription.read_with(cx, |view, _| {
                    view.snapshot.is_some()
                        && view.operation.is_none()
                        && view.pending_reload.is_none()
                        && !view.queued
                })
            });
        };
        settle(cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));
        // A key typed into a card stays while the saved choice reloads.
        transcription.update(cx, |view, cx| {
            view.expanded = Some("assemblyai");
            view.secret
                .update(cx, |input, cx| input.set_text("typed-key".into(), cx));
            view.dirty_card = true;
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

        // The on-device list's Use saves the transcription choice itself.
        let use_model = cx
            .debug_bounds("operation-parakeet:use")
            .expect("the downloaded model's Use");
        cx.simulate_click(use_model.center(), gpui::Modifiers::none());
        crate::test_support::wait_until(cx.executor(), "Use saving Deepgram", || {
            transcription.read_with(cx, |view, _| view.provider()) == "deepgram"
        });
        settle(cx);
        assert_eq!(
            transcription.read_with(cx, |view, cx| (
                view.provider(),
                view.secret.read(cx).buffer.text.to_string()
            )),
            ("deepgram".to_owned(), "typed-key".to_owned())
        );

        drop(pane);
        fixture.shutdown();
    }

    /// The Models surface with one transcription model that isn't downloaded.
    struct ModelToDownload;

    impl super::super::services::ProductServices for ModelToDownload {
        fn load(
            &self,
            _: super::super::services::Surface,
            _: super::super::services::Request,
        ) -> futures::future::BoxFuture<'static, Result<super::super::services::Panel>> {
            use super::super::services::{Action, Panel, Row, Scope};
            Box::pin(async move {
                Ok(Panel {
                    scope: Scope::default(),
                    status: "".into(),
                    rows: Arc::from([Row {
                        id: "parakeet".into(),
                        title: "Parakeet".into(),
                        detail: "Not downloaded".into(),
                    }]),
                    fields: Arc::from([]),
                    operations: Arc::from([super::super::local::operation(
                        "parakeet:download",
                        "Download",
                        Action::DownloadModel,
                        Some("parakeet"),
                    )]),
                    permissions_ready: true,
                })
            })
        }

        fn perform(
            &self,
            _: super::super::services::Surface,
            _: super::super::services::Request,
            _: super::super::services::Mutation,
        ) -> futures::future::BoxFuture<'static, Result<super::super::services::Outcome>> {
            Box::pin(async { Ok(super::super::services::Outcome::Refresh) })
        }
    }

    #[gpui::test]
    fn an_on_device_model_picked_in_add_model_is_listed_until_left(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        cx.update(crate::ui::theme::UiFonts::init);
        let services = fixture.services.clone();
        cx.update(|cx| cx.set_global(services));
        let runtime = fixture.runtime.clone();
        let (pane, cx) = cx.add_window_view(|window, cx| {
            super::super::ProductPane::with_services(
                super::super::LaneContext { runtime },
                super::super::ProductRoute::Models,
                Arc::new(ModelToDownload),
                None,
                Default::default(),
                window,
                cx,
            )
        });
        cx.simulate_resize(gpui::size(px(900.), px(1600.)));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        // The Models route opens Voice, whose header holds Add model on the back arrow's line.
        assert_eq!(
            pane.read_with(cx, |pane, _| pane.active.id),
            "transcription"
        );
        let back = cx.debug_bounds("settings-back").expect("the back arrow");
        let button = cx
            .debug_bounds("add-model")
            .expect("Add model in the header");
        assert_eq!(
            button.center().y,
            back.center().y,
            "{button:?} beside {back:?}"
        );
        let listed = |pane: &gpui::Entity<super::super::ProductPane>,
                      cx: &mut gpui::VisualTestContext| {
            pane.read_with(cx, |pane, cx| {
                !pane
                    .local_models
                    .as_ref()
                    .unwrap()
                    .0
                    .read(cx)
                    .shows_nothing()
            })
        };
        assert!(!listed(&pane, cx));

        let add = |cx: &mut gpui::VisualTestContext| {
            let button = cx.debug_bounds("add-model").expect("Add model");
            cx.simulate_click(button.center(), gpui::Modifiers::none());
            cx.update(|window, cx| window.draw(cx).clear(cx));
            // On-device models follow the providers, below the list's fold.
            let list = cx
                .debug_bounds("add-model-options")
                .expect("the Add model list");
            cx.simulate_event(gpui::ScrollEvent {
                position: list.center(),
                delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-10_000.))),
                ..Default::default()
            });
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let model = cx
                .debug_bounds("add-model-parakeet")
                .expect("the transcription model in Add model");
            cx.simulate_click(model.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        };
        add(cx);
        assert!(listed(&pane, cx));
        assert!(!pane.read_with(cx, |pane, _| pane.add_model));

        // Reopening Add model drops it, and so does leaving its page.
        pane.update(cx, |pane, cx| pane.open_add_model(cx));
        assert!(!listed(&pane, cx));
        pane.update(cx, |pane, cx| {
            pane.add_model = false;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        add(cx);
        assert!(listed(&pane, cx));
        for page in ["intelligence", "transcription"] {
            pane.update(cx, |pane, cx| {
                pane.select_page(super::super::navigation::page(page), cx)
            });
        }
        assert!(!listed(&pane, cx));
        // Leaving AI's pages suspends the on-device list.
        pane.update(cx, |pane, cx| {
            pane.select_page(super::super::navigation::page("app"), cx)
        });
        assert!(pane.read_with(cx, |pane, _| pane.local_models.is_none()));

        drop(pane);
        fixture.shutdown();
    }

    #[test]
    fn stale_provider_choice_rolls_back_the_whole_transaction() {
        futures::executor::block_on(async {
            let directory = tempfile::tempdir().unwrap();
            let (runtime, ready) =
                desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
                    database: directory.path().join("library.sqlite"),
                })
                .unwrap();
            ready.receive().await.unwrap();
            let initial = Snapshot::default()
                .statements(
                    ProviderKind::Llm,
                    "custom",
                    "old",
                    "https://old.example",
                    false,
                )
                .unwrap();
            runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute_transaction(initial)
                        .await
                        .map_err(failure)?;
                    Ok(())
                })
                .unwrap()
                .receive()
                .await
                .unwrap();
            let mut stale = Snapshot::default();
            stale
                .values
                .insert("current_llm_provider".into(), json!("custom").to_string());
            stale.values.insert(
                "current_llm_model".into(),
                json!("concurrent-version").to_string(),
            );
            let changes = stale
                .statements(
                    ProviderKind::Llm,
                    "openai",
                    "new",
                    "https://new.example",
                    true,
                )
                .unwrap();
            let rejected = runtime
                .submit(move |services| async move {
                    services
                        .executor
                        .execute_transaction(changes)
                        .await
                        .map_err(failure)?;
                    Ok(())
                })
                .unwrap()
                .receive()
                .await;
            assert!(rejected.is_err());
            let rows = runtime.submit(|services| async move {
                services.executor.execute("SELECT id,value_json FROM app_settings WHERE id IN ('current_llm_provider','current_llm_model','ai_provider:llm:openai') ORDER BY id".into(), vec![]).await.map_err(failure)
            }).unwrap().receive().await.unwrap();
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0]["value_json"], json!("old").to_string());
            assert_eq!(rows[1]["value_json"], json!("custom").to_string());
            runtime.shutdown().await.unwrap();
            directory.close().unwrap();
        });
    }

    #[test]
    fn provider_choice_preserves_extra_fields_and_rejects_insecure_credentials() {
        let mut snapshot = Snapshot::default();
        snapshot.values.insert(
            "ai_provider:llm:custom".into(),
            json!({"base_url":"https://old.example","extra":42}).to_string(),
        );
        let statements = snapshot
            .statements(
                ProviderKind::Llm,
                "custom",
                "fixture",
                "https://new.example",
                true,
            )
            .unwrap();
        let stored: Value =
            serde_json::from_str(statements[2].params[1].as_str().unwrap()).unwrap();
        assert_eq!(stored["extra"], 42);
        let created = Snapshot::default()
            .provider_statement(ProviderKind::Stt, "deepgram", "", false, false)
            .unwrap();
        let created: Value = serde_json::from_str(created.params[1].as_str().unwrap()).unwrap();
        assert_eq!(
            created,
            json!({"type": "stt", "base_url": "", "api_key": ""})
        );
        // Plaintext HTTP on loopback and local networks is accepted even with a key.
        for base in [
            "http://localhost:8000/v1",
            "http://127.0.0.1:8000/v1",
            "http://[::1]:8000/v1",
            "http://192.168.1.2:11435/v1",
            "http://10.0.0.5:8080/v1",
            "http://172.16.4.2/v1",
            "http://172.31.255.254/v1",
            "http://169.254.10.20/v1",
            "http://100.100.1.1:11434/v1",
            "http://studio.local:8081/v1",
            "http://[fd00::2]:8000/v1",
            "http://[fe80::1]:8000/v1",
            "http://[::ffff:192.168.1.2]:8000/v1",
        ] {
            assert!(
                snapshot
                    .provider_statement(ProviderKind::Llm, "custom", base, true, false)
                    .is_ok(),
                "expected local-network URL to be accepted: {base}"
            );
            assert!(
                snapshot
                    .provider_statement(ProviderKind::Llm, "openai", base, true, false)
                    .is_ok(),
                "expected local-network URL for keyed provider to be accepted: {base}"
            );
        }
        // Keyless Custom accepts plaintext HTTP to any valid host; keyed or required-key providers reject public HTTP.
        assert!(
            snapshot
                .statements(
                    ProviderKind::Llm,
                    "custom",
                    "fixture",
                    "http://remote.example/v1",
                    false
                )
                .is_ok()
        );
        for base in [
            "http://remote.example/v1",
            "http://8.8.8.8/v1",
            "http://192.169.1.1/v1",
            "http://172.32.0.1/v1",
            "http://100.128.0.1/v1",
            "http://10.example/v1",
            "http://[2606:4700::1111]/v1",
            "http://[::ffff:8.8.8.8]/v1",
        ] {
            assert!(
                snapshot
                    .statements(ProviderKind::Llm, "custom", "fixture", base, true)
                    .is_err(),
                "expected public HTTP with key to be rejected: {base}"
            );
            assert!(
                snapshot
                    .statements(ProviderKind::Llm, "openai", "gpt-5", base, false)
                    .is_err(),
                "expected required-key provider to reject public HTTP: {base}"
            );
        }
        assert!(
            snapshot
                .statements(
                    ProviderKind::Llm,
                    "custom",
                    "fixture",
                    "https://user:password@example.com",
                    false
                )
                .is_err()
        );
        assert!(
            snapshot
                .statements(ProviderKind::Llm, "local", "fixture", "", false)
                .is_err()
        );
    }

    #[gpui::test]
    fn paid_defaults_keep_scaleway_when_the_keyring_is_unavailable(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        fixture.view.update(cx, |view, cx| {
            view.select_kind(ProviderKind::Llm, cx);
            view.draft = Some("scaleway");
            view.model.update(cx, |input, cx| {
                input.set_text("llama-3.3-70b-instruct".into(), cx);
            });
            view.save_choice(cx);
        });
        fixture.settle(cx);
        let mut services = fixture.services.clone();
        services.secret =
            std::sync::Arc::new(|_, _| Box::pin(async { Err(failure("Keyring locked")) }));
        futures::executor::block_on(configure_paid(&services, "account", false)).unwrap();
        assert_eq!(
            fixture.setting("current_stt_provider").as_deref(),
            Some("anarlog")
        );
        assert_eq!(
            fixture.setting("current_llm_provider").as_deref(),
            Some("scaleway")
        );
        assert_eq!(
            fixture.setting("current_llm_model").as_deref(),
            Some("llama-3.3-70b-instruct")
        );
        fixture.shutdown();
    }

    #[gpui::test]
    fn keyless_custom_lan_provider_saves_and_is_kept_by_paid_defaults(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        fixture.view.update(cx, |view, cx| {
            view.select_kind(ProviderKind::Llm, cx);
            view.expanded = Some("custom");
            view.base.update(cx, |input, cx| {
                input.set_text("http://192.168.1.2:11435/v1".into(), cx);
            });
            view.save_provider(cx);
        });
        fixture.settle(cx);
        fixture.view.update(cx, |view, cx| {
            view.draft = Some("custom");
            view.model
                .update(cx, |input, cx| input.set_text("qwen3.8-27b".into(), cx));
            view.save_choice(cx);
        });
        fixture.settle(cx);
        assert_eq!(fixture.setting("current_llm_provider").unwrap(), "custom");
        assert_eq!(fixture.setting("current_llm_model").unwrap(), "qwen3.8-27b");
        assert_eq!(
            fixture
                .view
                .read_with(cx, |view, _| view.stored_base("custom")),
            "http://192.168.1.2:11435/v1"
        );
        // Keyless Custom with a configured base URL is usable, so turning Pro keeps it.
        let services = fixture.services.clone();
        let prefs =
            futures::executor::block_on(crate::meeting::config::preferences(&fixture.runtime))
                .unwrap();
        let hosted = futures::executor::block_on(
            fixture
                .runtime
                .service(move |_| async move { Ok(uses_hosted_llm(&services, &prefs).await) })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(!hosted);

        // Once Custom has a saved keyring key, downgrading it to public HTTP is rejected.
        fixture.view.update(cx, |view, cx| {
            view.expanded = Some("custom");
            view.base.update(cx, |input, cx| {
                input.set_text("https://custom.example/v1".into(), cx);
            });
            view.secret.update(cx, |input, cx| {
                input.set_text("sk-custom-key".into(), cx);
            });
            view.save_provider(cx);
        });
        fixture.settle(cx);
        assert_eq!(
            fixture
                .view
                .read_with(cx, |view, _| view.stored_base("custom")),
            "https://custom.example/v1"
        );
        fixture.view.update(cx, |view, cx| {
            view.expanded = Some("custom");
            view.base.update(cx, |input, cx| {
                input.set_text("http://custom.example/v1".into(), cx);
            });
            view.secret
                .update(cx, |input, cx| input.set_text(String::new(), cx));
            view.save_provider(cx);
        });
        fixture.settle(cx);
        assert_eq!(
            fixture
                .view
                .read_with(cx, |view, _| view.stored_base("custom")),
            "https://custom.example/v1"
        );
        fixture.shutdown();
    }

    #[gpui::test]
    fn changing_provider_base_url_clears_stale_cached_models_while_loading(
        cx: &mut TestAppContext,
    ) {
        let fixture = fixture(cx);
        fixture.view.update(cx, |view, cx| {
            view.select_kind(ProviderKind::Llm, cx);
        });
        fixture.settle(cx);

        fixture.view.update(cx, |view, cx| {
            let has_stale = |view: &ProviderView, cx: &gpui::App| {
                view.models("openai", cx)
                    .iter()
                    .any(|(id, ..)| id == "stale-model")
            };
            let row_one = json!({
                "type": "llm",
                "base_url": "https://one.example/v1",
                "api_key": ""
            });
            let raw_one = row_one.to_string();
            if let Some(snapshot) = view.snapshot.as_mut() {
                snapshot
                    .values
                    .insert("ai_provider:llm:openai".into(), raw_one.clone());
                snapshot
                    .parsed
                    .insert("ai_provider:llm:openai".into(), row_one);
            }
            view.fetched_models.insert(
                (ProviderKind::Llm, "openai".into()),
                FetchedModels {
                    signature: format!("https://one.example/v1|{raw_one}|false"),
                    request_id: 0,
                    models: vec![crate::product::provider_models::ModelEntry {
                        id: "stale-model".into(),
                        label: "stale-model".into(),
                    }],
                    loading: false,
                    loaded: true,
                },
            );

            // Forced refresh for the exact same configuration keeps existing models visible in the picker.
            view.ensure_models("openai".into(), true, cx);
            assert!(has_stale(view, cx));

            // Changing the base URL hides the previous endpoint's models from the picker while loading.
            let row_two = json!({
                "type": "llm",
                "base_url": "https://two.example/v1",
                "api_key": ""
            });
            if let Some(snapshot) = view.snapshot.as_mut() {
                snapshot
                    .values
                    .insert("ai_provider:llm:openai".into(), row_two.to_string());
                snapshot
                    .parsed
                    .insert("ai_provider:llm:openai".into(), row_two);
            }
            view.ensure_models("openai".into(), false, cx);
            assert!(!has_stale(view, cx));
        });
        fixture.shutdown();
    }

    #[gpui::test]
    fn showing_the_page_in_a_hidden_main_window_starts_no_model_list_check(
        cx: &mut TestAppContext,
    ) {
        let fixture = fixture(cx);
        fixture.view.update(cx, |view, cx| {
            view.set_window_hidden(true);
            view.select_kind(ProviderKind::Stt, cx);
            assert!(view.model_lists_open.is_cancelled());

            view.set_window_hidden(false);
            view.select_kind(ProviderKind::Stt, cx);
            assert!(!view.model_lists_open.is_cancelled());
        });
        fixture.shutdown();
    }

    #[gpui::test]
    fn deleted_restored_soniqo_model_falls_back_to_installed_model(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        fixture.set_on_device(
            crate::meeting::config::OnDeviceStatus {
                soniqo_available: true,
                apple_speech_available: true,
                installed_stt_models: [
                    "soniqo-parakeet-streaming".to_owned(),
                    "soniqo-parakeet-batch".to_owned(),
                ]
                .into_iter()
                .collect(),
                stt_downloads: Default::default(),
                apple_foundation_unavailable: None,
            },
            cx,
        );
        // Restore Soniqo from persisted settings so it lacks catalog provenance.
        futures::executor::block_on(
            fixture
                .runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute_transaction(vec![TransactionStatement {
                            sql: "INSERT OR REPLACE INTO app_settings (id, value_json)
                                  VALUES ('current_stt_provider', '\"soniqo\"'),
                                         ('current_stt_model', '\"soniqo-parakeet-streaming\"')"
                                .into(),
                            params: vec![],
                            expected_rows_affected: None,
                        }])
                        .await
                        .map_err(failure)?;
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        fixture.view.update(cx, |view, cx| view.refresh(cx));
        fixture.settle(cx);

        fixture.pick("deepgram", cx);
        fixture.set_on_device(
            crate::meeting::config::OnDeviceStatus {
                soniqo_available: true,
                apple_speech_available: true,
                installed_stt_models: ["soniqo-parakeet-batch".to_owned()].into_iter().collect(),
                stt_downloads: Default::default(),
                apple_foundation_unavailable: None,
            },
            cx,
        );
        fixture.pick("soniqo", cx);
        assert_eq!(fixture.setting("current_stt_provider").unwrap(), "soniqo");
        assert_eq!(
            fixture.setting("current_stt_model").unwrap(),
            "soniqo-parakeet-batch"
        );
        fixture.shutdown();
    }

    #[gpui::test]
    fn discovery_uses_saved_row_api_key_when_keyring_empty(cx: &mut TestAppContext) {
        let server = futures::executor::block_on(async {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/models"))
                .and(wiremock::matchers::header(
                    "authorization",
                    "Bearer row-key",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "data": [{ "id": "gpt-4.1-mini" }]
                    }),
                ))
                .mount(&server)
                .await;
            server
        });

        let fixture = fixture(cx);
        futures::executor::block_on(
            fixture
                .runtime
                .submit({
                    let base_url = server.uri();
                    move |services| async move {
                        services
                            .executor
                            .execute_transaction(vec![TransactionStatement {
                                sql: "INSERT INTO app_settings (id, value_json) VALUES (?1, ?2)"
                                    .into(),
                                params: vec![
                                    json!("ai_provider:llm:openai"),
                                    json!(
                                        json!({
                                            "type": "llm",
                                            "base_url": base_url,
                                            "api_key": "row-key"
                                        })
                                        .to_string()
                                    ),
                                ],
                                expected_rows_affected: None,
                            }])
                            .await
                            .map_err(failure)?;
                        Ok(())
                    }
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        fixture.view.update(cx, |view, cx| {
            view.reload(ReloadRestore::All, cx);
            view.select_kind(ProviderKind::Llm, cx);
        });
        fixture.settle(cx);
        fixture.view.update(cx, |view, cx| {
            view.ensure_models("openai".into(), true, cx);
        });

        let mut loaded = false;
        for _ in 0..400 {
            cx.run_until_parked();
            if fixture.view.read_with(cx, |view, _| {
                view.fetched_models
                    .get(&(ProviderKind::Llm, "openai".into()))
                    .is_some_and(|slot| !slot.loading && slot.loaded)
            }) {
                loaded = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(loaded, "OpenAI discovery should finish");
        fixture.view.read_with(cx, |view, _| {
            let slot = view
                .fetched_models
                .get(&(ProviderKind::Llm, "openai".into()))
                .unwrap();
            assert_eq!(
                slot.models,
                vec![crate::product::provider_models::ModelEntry {
                    id: "gpt-4.1-mini".into(),
                    label: "gpt-4.1-mini".into(),
                }]
            );
        });
        fixture.shutdown();
    }

    #[gpui::test]
    fn subscription_connect_reconnect_and_disconnect_lifecycle(cx: &mut TestAppContext) {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_string_contains, method, path},
        };

        let server = futures::executor::block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/oauth/token"))
                .and(body_string_contains("grant_type=authorization_code"))
                .and(body_string_contains("code=cgpt-loopback-code"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": "chatgpt-live-access",
                    "refresh_token": "chatgpt-live-refresh",
                    "account_id": "acct_gpui",
                    "expires_in": 3600
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/oauth/token"))
                .and(body_string_contains("grant_type=refresh_token"))
                .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                    "error": "invalid_grant",
                    "error_description": "Refresh token expired"
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/v1/oauth/token"))
                .and(body_string_contains("claude-paste-code"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": "claude-live-access",
                    "refresh_token": "claude-live-refresh",
                    "expires_in": 3600
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/login/device/code"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "device_code": "gh-dev-gpui",
                    "user_code": "GPUI-4242",
                    "verification_uri": format!("{}/login/device", server.uri()),
                    "interval": 1,
                    "expires_in": 600
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/login/oauth/access_token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": "gho_gpui"
                })))
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/copilot_internal/v2/token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "token": "copilot-gpui-access",
                    "expires_at": 4_102_444_800_u64
                })))
                .mount(&server)
                .await;
            subscription::chatgpt_plan::test_support::mount_openid(&server).await;
            Mock::given(method("POST"))
                .and(path("/oauth/revoke"))
                .and(body_string_contains("client_id=oaiapp_test"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
            server
        });

        let base = server.uri();
        let mount_plan_token = |nonce: &str| {
            let exp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs()
                + 600;
            let id_token = subscription::chatgpt_plan::test_support::id_token(json!({
                "iss": base, "aud": "oaiapp_test", "exp": exp, "sub": "acct_gpui", "nonce": nonce,
            }));
            futures::executor::block_on(
                Mock::given(method("POST"))
                    .and(path("/api/accounts/oauth/token"))
                    .and(body_string_contains("grant_type=authorization_code"))
                    .and(body_string_contains("code=cgpt-loopback-code"))
                    .and(body_string_contains("client_id=oaiapp_test"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                        "access_token": "chatgpt-live-access",
                        "refresh_token": "chatgpt-live-refresh",
                        "id_token": id_token,
                        "scope": "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
                        "expires_in": 3600
                    })))
                    .up_to_n_times(1)
                    .mount(&server),
            );
        };
        let endpoints = OAuthEndpoints {
            claude_token_url: format!("{base}/v1/oauth/token"),
            chatgpt_token_url: format!("{base}/oauth/token"),
            copilot_device_code_url: format!("{base}/login/device/code"),
            copilot_access_token_url: format!("{base}/login/oauth/access_token"),
            copilot_session_token_url: format!("{base}/copilot_internal/v2/token"),
            grok_device_code_url: format!("{base}/oauth2/device/code"),
            grok_token_url: format!("{base}/oauth2/token"),
            chatgpt_plan_token_url: format!("{base}/api/accounts/oauth/token"),
            chatgpt_plan_discovery_url: format!("{base}/.well-known/openid-configuration"),
            chatgpt_plan_issuer: base.clone(),
            strict_verification_hosts: false,
        };

        let fixture = fixture(cx);
        fixture.view.update(cx, |view, cx| {
            view.oauth_endpoints = endpoints;
            view.chatgpt_callback_port = 0;
            view.select_kind(ProviderKind::Llm, cx);
        });
        fixture.settle(cx);

        // Unconnected subscription reports actionable connect prompt rather than the old stub.
        fixture.view.read_with(cx, |view, _| {
            let chatgpt_info = subscription_info("chatgpt").unwrap();
            let reason = view
                .provider_unavailable_reason(ProviderKind::Llm, chatgpt_info)
                .unwrap();
            assert!(reason.contains("Connect ChatGPT"), "{reason}");
            assert!(!reason.contains("does not have yet"), "{reason}");
        });

        // 1. ChatGPT browser PKCE + loopback callback connects and persists credential.
        fixture.view.update(cx, |view, cx| {
            view.start_subscription_connect("chatgpt", cx);
        });
        let mut loopback_info = None;
        for _ in 0..400 {
            cx.run_until_parked();
            loopback_info = fixture.view.read_with(cx, |view, _| {
                let active = view.subscription_connect.as_ref()?;
                if let ConnectPhase::AwaitingCode {
                    session,
                    listening_loopback: true,
                    loopback_port: Some(port),
                    ..
                } = &active.phase
                {
                    Some((
                        *port,
                        session.state.clone(),
                        session.plan.as_ref()?.nonce.clone(),
                    ))
                } else {
                    None
                }
            });
            if loopback_info.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let (port, state, nonce) = loopback_info.expect("ChatGPT loopback listener should start");
        mount_plan_token(&nonce);
        let callback_status = futures::executor::block_on(
            fixture
                .runtime
                .service(move |_| async move {
                    let status = reqwest::Client::new()
                        .get(format!(
                            "http://127.0.0.1:{port}/auth/callback?code=cgpt-loopback-code&state={state}&client_id=oaiapp_test"
                        ))
                        .send()
                        .await
                        .map_err(failure)?
                        .status();
                    Ok(status)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(callback_status, reqwest::StatusCode::OK);

        for _ in 0..400 {
            cx.run_until_parked();
            if fixture.view.read_with(cx, |view, _| {
                view.subscription_state("chatgpt") == SubscriptionStatus::Connected
                    && view.subscription_connect.is_none()
            }) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        fixture.settle(cx);
        assert_eq!(
            fixture
                .view
                .read_with(cx, |view, _| view.subscription_state("chatgpt")),
            SubscriptionStatus::Connected
        );
        let secret_read = fixture.services.secret.clone();
        let stored_chatgpt = futures::executor::block_on(
            fixture
                .runtime
                .service(
                    move |_| async move { secret_read(ProviderKind::Llm, "chatgpt".into()).await },
                )
                .unwrap()
                .receive(),
        )
        .unwrap()
        .unwrap();
        let parsed_chatgpt = subscription::parse(&stored_chatgpt).unwrap();
        assert_eq!(parsed_chatgpt.access, "chatgpt-live-access");
        assert_eq!(parsed_chatgpt.account_id.as_deref(), Some("acct_gpui"));
        assert_eq!(parsed_chatgpt.client_id.as_deref(), Some("oaiapp_test"));

        // Save ChatGPT as active LLM provider.
        fixture.view.update(cx, |view, cx| {
            view.draft = Some("chatgpt");
            view.model
                .update(cx, |input, cx| input.set_text("gpt-5.4".into(), cx));
            view.save_choice(cx);
        });
        fixture.settle(cx);
        assert_eq!(fixture.setting("current_llm_provider").unwrap(), "chatgpt");

        // 2. Expired ChatGPT token hitting 400 invalid_grant marks NeedsReauth in ProviderView.
        let expired = subscription::serialize(&subscription::Credential {
            kind: "oauth".into(),
            refresh: "stale-refresh".into(),
            access: "old-access".into(),
            expires: 1,
            account_id: Some("acct_gpui".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        futures::executor::block_on((fixture.services.secret_write)(
            ProviderKind::Llm,
            "chatgpt".into(),
            expired,
        ))
        .unwrap();
        fixture.view.update(cx, |view, cx| {
            view.ensure_models("chatgpt".into(), true, cx);
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if fixture.view.read_with(cx, |view, _| {
                matches!(
                    view.subscription_state("chatgpt"),
                    SubscriptionStatus::NeedsReauth(_)
                )
            }) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(matches!(
            fixture
                .view
                .read_with(cx, |view, _| view.subscription_state("chatgpt")),
            SubscriptionStatus::NeedsReauth(ref msg) if msg.contains("Refresh token expired")
        ));

        // Reconnecting after NeedsReauth via paste fallback restores Connected state.
        fixture.view.update(cx, |view, cx| {
            view.start_subscription_connect("chatgpt", cx);
        });
        let mut reconnect_state = None;
        for _ in 0..400 {
            cx.run_until_parked();
            reconnect_state = fixture.view.read_with(cx, |view, _| {
                let active = view.subscription_connect.as_ref()?;
                if let ConnectPhase::AwaitingCode { session, .. } = &active.phase {
                    Some((session.state.clone(), session.plan.as_ref()?.nonce.clone()))
                } else {
                    None
                }
            });
            if reconnect_state.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let (reconnect_state, reconnect_nonce) =
            reconnect_state.expect("ChatGPT reconnect session should start");
        mount_plan_token(&reconnect_nonce);
        fixture.view.update(cx, |view, cx| {
            view.subscription_input.update(cx, |input, cx| {
                input.set_text(
                    format!(
                        "http://127.0.0.1:1455/auth/callback?code=cgpt-loopback-code&state={reconnect_state}"
                    ),
                    cx,
                );
            });
            view.submit_subscription_input(cx);
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if fixture.view.read_with(cx, |view, _| {
                view.subscription_state("chatgpt") == SubscriptionStatus::Connected
                    && view.subscription_connect.is_none()
            }) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        fixture.settle(cx);
        assert_eq!(
            fixture
                .view
                .read_with(cx, |view, _| view.subscription_state("chatgpt")),
            SubscriptionStatus::Connected
        );

        // 3. Claude PKCE code paste flow exchanges code and persists Connected state.
        fixture.view.update(cx, |view, cx| {
            view.start_subscription_connect("claude", cx);
        });
        let claude_state = fixture.view.read_with(cx, |view, _| {
            let active = view.subscription_connect.as_ref().unwrap();
            let ConnectPhase::AwaitingCode { session, .. } = &active.phase else {
                panic!("expected Claude AwaitingCode phase");
            };
            session.state.clone()
        });
        fixture.view.update(cx, |view, cx| {
            view.subscription_input.update(cx, |input, cx| {
                input.set_text(format!("claude-paste-code#{claude_state}"), cx);
            });
            view.submit_subscription_input(cx);
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if fixture.view.read_with(cx, |view, _| {
                view.subscription_state("claude") == SubscriptionStatus::Connected
                    && view.subscription_connect.is_none()
            }) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        fixture.settle(cx);
        assert_eq!(
            fixture
                .view
                .read_with(cx, |view, _| view.subscription_state("claude")),
            SubscriptionStatus::Connected
        );

        // 4. GitHub Copilot device code flow shows user code and completes via polling.
        fixture.view.update(cx, |view, cx| {
            view.start_subscription_connect("github_copilot", cx);
        });
        for _ in 0..800 {
            cx.run_until_parked();
            if fixture.view.read_with(cx, |view, _| {
                view.subscription_state("github_copilot") == SubscriptionStatus::Connected
                    && view.subscription_connect.is_none()
            }) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        fixture.settle(cx);
        assert_eq!(
            fixture
                .view
                .read_with(cx, |view, _| view.subscription_state("github_copilot")),
            SubscriptionStatus::Connected
        );

        // 5. Disconnect removes keyring credential, provider row, and clears active selection.
        fixture.view.update(cx, |view, cx| {
            view.disconnect_subscription("chatgpt", cx);
        });
        fixture.settle(cx);
        assert_eq!(
            fixture
                .view
                .read_with(cx, |view, _| view.subscription_state("chatgpt")),
            SubscriptionStatus::Disconnected
        );
        let secret_read = fixture.services.secret.clone();
        assert_eq!(
            futures::executor::block_on(
                fixture
                    .runtime
                    .service(move |_| async move {
                        secret_read(ProviderKind::Llm, "chatgpt".into()).await
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap(),
            None
        );
        assert_eq!(fixture.setting("current_llm_provider").as_deref(), Some(""));

        fixture.shutdown();
    }

    #[gpui::test]
    fn runtime_shutdown_cancels_pending_oauth_and_device_sign_in_waits(cx: &mut TestAppContext) {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{method, path},
        };

        // 1. Pending ChatGPT loopback callback wait exits cleanly on runtime shutdown even while
        //    ProviderView is still alive (matching request_quit_inner draining before window close).
        let chatgpt_fixture = fixture(cx);
        chatgpt_fixture.view.update(cx, |view, cx| {
            view.chatgpt_callback_port = 0;
            view.select_kind(ProviderKind::Llm, cx);
            view.start_subscription_connect("chatgpt", cx);
        });
        let mut listening = false;
        for _ in 0..400 {
            cx.run_until_parked();
            if chatgpt_fixture.view.read_with(cx, |view, _| {
                matches!(
                    view.subscription_connect
                        .as_ref()
                        .map(|active| &active.phase),
                    Some(ConnectPhase::AwaitingCode {
                        listening_loopback: true,
                        loopback_port: Some(_),
                        ..
                    })
                )
            }) {
                listening = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(listening, "ChatGPT loopback listener should be pending");
        assert!(
            !chatgpt_fixture
                .view
                .read_with(cx, |view, cx| view.has_unsaved(cx)),
            "waiting for browser auth must not block quitting"
        );
        // Keep `chatgpt_fixture.view` alive during shutdown so only runtime shutdown cancels wait.
        futures::executor::block_on(chatgpt_fixture.runtime.shutdown())
            .expect("normal shutdown must cancel pending ChatGPT loopback wait without timing out");

        // 2. Pending device-code polling also exits cleanly on runtime shutdown while view lives.
        let server = futures::executor::block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/login/device/code"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "device_code": "gh-dev-shutdown",
                    "user_code": "QUIT-1234",
                    "verification_uri": format!("{}/login/device", server.uri()),
                    "interval": 60,
                    "expires_in": 600
                })))
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/login/oauth/access_token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "error": "authorization_pending"
                })))
                .mount(&server)
                .await;
            server
        });
        let base = server.uri();
        let copilot_fixture = fixture(cx);
        copilot_fixture.view.update(cx, |view, cx| {
            view.oauth_endpoints = OAuthEndpoints {
                copilot_device_code_url: format!("{base}/login/device/code"),
                copilot_access_token_url: format!("{base}/login/oauth/access_token"),
                strict_verification_hosts: false,
                ..OAuthEndpoints::default()
            };
            view.select_kind(ProviderKind::Llm, cx);
            view.start_subscription_connect("github_copilot", cx);
        });
        let mut polling = false;
        for _ in 0..400 {
            cx.run_until_parked();
            if copilot_fixture.view.read_with(cx, |view, _| {
                matches!(
                    view.subscription_connect
                        .as_ref()
                        .map(|active| &active.phase),
                    Some(ConnectPhase::AwaitingDevice { .. })
                )
            }) {
                polling = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(polling, "Copilot device-code polling should be pending");
        assert!(
            !copilot_fixture
                .view
                .read_with(cx, |view, cx| view.has_unsaved(cx)),
            "waiting for device-code auth must not block quitting"
        );
        futures::executor::block_on(copilot_fixture.runtime.shutdown())
            .expect("normal shutdown must cancel pending device-code polling without timing out");
    }

    #[gpui::test]
    fn cancelling_before_commit_preserves_credential_and_saving_disables_cancel(
        cx: &mut TestAppContext,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
            sync::watch,
        };

        let fixture = fixture(cx);
        fixture.view.update(cx, |view, cx| {
            view.select_kind(ProviderKind::Llm, cx);
        });
        fixture.settle(cx);

        // 1. Cancelling during Claude token exchange (before commit) preserves the existing credential.
        let existing_claude = subscription::serialize(&subscription::Credential {
            kind: "oauth".into(),
            refresh: "existing-claude-refresh".into(),
            access: "existing-claude-access".into(),
            expires: 4_102_444_800_000,
            account_id: None,
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        fixture.save_subscription(
            "claude",
            existing_claude.clone(),
            "https://api.anthropic.com/v1",
        );

        let (arrived_tx, arrived_rx) = watch::channel(false);
        let (release_tx, mut release_rx) = watch::channel(false);
        let token_url = futures::executor::block_on(
            fixture
                .runtime
                .service(move |_| async move {
                    let listener = TcpListener::bind("127.0.0.1:0").await.map_err(failure)?;
                    let addr = listener.local_addr().map_err(failure)?;
                    tokio::spawn(async move {
                        if let Ok((mut stream, _)) = listener.accept().await {
                            let mut buf = [0u8; 4096];
                            let _ = stream.read(&mut buf).await;
                            let _ = arrived_tx.send(true);
                            let _ = release_rx.wait_for(|&released| released).await;
                            let body = json!({
                                "access_token": "cancelled-claude-access",
                                "refresh_token": "cancelled-claude-refresh",
                                "expires_in": 3600
                            })
                            .to_string();
                            let response = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = stream.write_all(response.as_bytes()).await;
                            let _ = stream.shutdown().await;
                        }
                    });
                    Ok(format!("http://{addr}/v1/oauth/token"))
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        fixture.view.update(cx, |view, cx| {
            view.oauth_endpoints.claude_token_url = token_url;
            view.start_subscription_connect("claude", cx);
        });
        let claude_state = fixture.view.read_with(cx, |view, _| {
            let ConnectPhase::AwaitingCode { session, .. } =
                &view.subscription_connect.as_ref().unwrap().phase
            else {
                panic!("expected Claude AwaitingCode phase");
            };
            session.state.clone()
        });
        fixture.view.update(cx, |view, cx| {
            view.subscription_input.update(cx, |input, cx| {
                input.set_text(format!("cancelled-code#{claude_state}"), cx);
            });
            view.submit_subscription_input(cx);
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if *arrived_rx.borrow() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            *arrived_rx.borrow(),
            "token exchange request should be in flight"
        );

        // Cancel before the token exchange commits.
        fixture.view.update(cx, |view, cx| {
            view.cancel_subscription_connect(cx);
        });
        let _ = release_tx.send(true);
        for _ in 0..20 {
            cx.run_until_parked();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let secret_read = fixture.services.secret.clone();
        let stored_claude = futures::executor::block_on(
            fixture
                .runtime
                .service(
                    move |_| async move { secret_read(ProviderKind::Llm, "claude".into()).await },
                )
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(
            stored_claude.as_deref(),
            Some(existing_claude.as_str()),
            "cancelling before commit must preserve the existing Claude credential"
        );
        fixture.view.read_with(cx, |view, _| {
            assert!(view.subscription_connect.is_none());
            assert!(!view.status.contains("Connected Claude"));
        });

        // 2. Once Kimi Code enters Saving (e.g., waiting on a keyring prompt), Cancel is disabled
        //    and cannot dismiss the flow until the commit finishes.
        fixture.save_subscription(
            "kimi_code",
            "old-kimi-key".into(),
            "https://api.kimi.com/coding/v1",
        );
        let write_started = Arc::new(AtomicBool::new(false));
        let (release_write_tx, release_write_rx) = watch::channel(false);
        let original_writer = fixture.services.secret_write.clone();
        let write_started_hook = write_started.clone();
        fixture.view.update(cx, |view, _| {
            view.services.secret_write = Arc::new(move |kind, provider, value| {
                let original_writer = original_writer.clone();
                let write_started = write_started_hook.clone();
                let mut release_rx = release_write_rx.clone();
                Box::pin(async move {
                    write_started.store(true, Ordering::SeqCst);
                    let _ = release_rx.wait_for(|&released| released).await;
                    original_writer(kind, provider, value).await
                })
            });
        });

        fixture.view.update(cx, |view, cx| {
            view.start_subscription_connect("kimi_code", cx);
            view.subscription_secret_input.update(cx, |input, cx| {
                input.set_text("new-kimi-key".into(), cx);
            });
            view.submit_subscription_input(cx);
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if write_started.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(write_started.load(Ordering::SeqCst));
        fixture.view.read_with(cx, |view, cx| {
            assert!(view.is_subscription_saving());
            assert!(view.has_unsaved(cx));
            assert!(matches!(
                view.subscription_connect
                    .as_ref()
                    .map(|active| &active.phase),
                Some(ConnectPhase::Saving)
            ));
        });

        // Attempting to cancel after the commit point must be ignored while saving.
        fixture.view.update(cx, |view, cx| {
            view.cancel_subscription_connect(cx);
        });
        fixture.view.read_with(cx, |view, _| {
            assert!(
                view.is_subscription_saving(),
                "Cancel must not dismiss an irreversible credential save"
            );
            assert!(!view.status.contains("Connected Kimi Code"));
        });

        let _ = release_write_tx.send(true);
        for _ in 0..400 {
            cx.run_until_parked();
            if fixture.view.read_with(cx, |view, _| {
                view.subscription_state("kimi_code") == SubscriptionStatus::Connected
                    && view.subscription_connect.is_none()
            }) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        fixture.settle(cx);
        let secret_read = fixture.services.secret.clone();
        let stored_kimi = futures::executor::block_on(
            fixture
                .runtime
                .service(move |_| async move {
                    secret_read(ProviderKind::Llm, "kimi_code".into()).await
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert_eq!(stored_kimi.as_deref(), Some("new-kimi-key"));
        fixture.view.read_with(cx, |view, _| {
            assert!(view.status.contains("Connected Kimi Code"));
        });

        fixture.shutdown();
    }

    #[gpui::test]
    fn reconnecting_from_banner_preserves_unsaved_provider_edits(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        fixture.view.update(cx, |view, cx| {
            view.select_kind(ProviderKind::Llm, cx);
            view.subscription_states.insert(
                "claude",
                SubscriptionStatus::NeedsReauth("Refresh token expired".into()),
            );
        });
        fixture.settle(cx);

        // 1. Typing unsaved edits in Anthropic's own card and clicking Reconnect Claude keeps
        //    the typed base URL and API key intact.
        fixture.view.update(cx, |view, cx| {
            view.expanded = Some("anthropic");
            view.base.update(cx, |input, cx| {
                input.set_text("https://custom.anthropic.example/v1".into(), cx);
                cx.emit(InputEvent::Changed);
            });
            view.secret.update(cx, |input, cx| {
                input.set_text("sk-unsaved-anthropic".into(), cx);
                cx.emit(InputEvent::Changed);
            });
            view.expand_card_for_subscription("claude", cx);
            view.start_subscription_connect("claude", cx);
        });
        fixture.view.read_with(cx, |view, cx| {
            assert_eq!(view.expanded, Some("anthropic"));
            assert_eq!(
                view.base.read(cx).buffer.text,
                "https://custom.anthropic.example/v1"
            );
            assert_eq!(view.secret.read(cx).buffer.text, "sk-unsaved-anthropic");
            assert!(view.has_unsaved(cx));
            assert_eq!(
                view.subscription_connect
                    .as_ref()
                    .map(|active| active.provider_id),
                Some("claude")
            );
            assert!(view.subscription_card_visible_and_expanded("claude", cx));
        });

        // 2. Typing unsaved edits in a different card (OpenAI) and clicking Reconnect Claude
        //    keeps OpenAI expanded and untouched so the reconnect flow renders inside the banner.
        fixture.view.update(cx, |view, cx| {
            view.cancel_subscription_connect(cx);
            view.expanded = Some("openai");
            view.base.update(cx, |input, cx| {
                input.set_text("https://custom.openai.example/v1".into(), cx);
                cx.emit(InputEvent::Changed);
            });
            view.secret.update(cx, |input, cx| {
                input.set_text("sk-unsaved-openai".into(), cx);
                cx.emit(InputEvent::Changed);
            });
            view.expand_card_for_subscription("claude", cx);
            view.start_subscription_connect("claude", cx);
        });
        fixture.view.read_with(cx, |view, cx| {
            assert_eq!(view.expanded, Some("openai"));
            assert_eq!(
                view.base.read(cx).buffer.text,
                "https://custom.openai.example/v1"
            );
            assert_eq!(view.secret.read(cx).buffer.text, "sk-unsaved-openai");
            assert!(view.has_unsaved(cx));
            assert_eq!(
                view.subscription_connect
                    .as_ref()
                    .map(|active| active.provider_id),
                Some("claude")
            );
            assert!(
                !view.subscription_card_visible_and_expanded("claude", cx),
                "reconnect flow must render inline in the banner while another card has unsaved edits"
            );
        });

        fixture.shutdown();
    }

    #[gpui::test]
    fn claude_save_failure_retains_credential_for_retry_and_restores_keyring_on_cancel(
        cx: &mut TestAppContext,
    ) {
        use wiremock::{
            Mock, MockServer, ResponseTemplate,
            matchers::{body_string_contains, method, path},
        };

        let server = futures::executor::block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/oauth/token"))
                .and(body_string_contains("claude-retry-code"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": "claude-retried-access",
                    "refresh_token": "claude-retried-refresh",
                    "expires_in": 3600
                })))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/v1/oauth/token"))
                .and(body_string_contains("claude-abandon-empty-code"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": "claude-abandoned-access",
                    "refresh_token": "claude-abandoned-refresh",
                    "expires_in": 3600
                })))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/v1/oauth/token"))
                .and(body_string_contains("claude-abandon-restore-code"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "access_token": "claude-replaced-access",
                    "refresh_token": "claude-replaced-refresh",
                    "expires_in": 3600
                })))
                .expect(1)
                .mount(&server)
                .await;
            server
        });

        let fixture = fixture(cx);
        fixture.view.update(cx, |view, cx| {
            view.oauth_endpoints.claude_token_url = format!("{}/v1/oauth/token", server.uri());
            view.select_kind(ProviderKind::Llm, cx);
        });
        fixture.settle(cx);

        let read_claude_secret = |fixture: &Fixture| -> Option<String> {
            let secret_read = fixture.services.secret.clone();
            futures::executor::block_on(
                fixture
                    .runtime
                    .service(move |_| async move {
                        secret_read(ProviderKind::Llm, "claude".into()).await
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        let install_fail_trigger = |fixture: &Fixture| {
            futures::executor::block_on(
                fixture
                    .runtime
                    .submit(|services| async move {
                        services
                            .executor
                            .execute(
                                "CREATE TRIGGER fail_claude_settings_write BEFORE INSERT ON app_settings WHEN NEW.id = 'ai_provider:llm:claude' BEGIN SELECT RAISE(ABORT, 'simulated settings write failure'); END".into(),
                                vec![],
                            )
                            .await
                            .map_err(failure)?;
                        Ok(())
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
        };
        let drop_fail_trigger = |fixture: &Fixture| {
            futures::executor::block_on(
                fixture
                    .runtime
                    .submit(|services| async move {
                        services
                            .executor
                            .execute(
                                "DROP TRIGGER IF EXISTS fail_claude_settings_write".into(),
                                vec![],
                            )
                            .await
                            .map_err(failure)?;
                        Ok(())
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
        };
        let wait_for_save_retry = |fixture: &Fixture, cx: &mut TestAppContext| {
            for _ in 0..400 {
                cx.run_until_parked();
                if fixture.view.read_with(cx, |view, _| {
                    matches!(
                        view.subscription_connect
                            .as_ref()
                            .map(|active| &active.phase),
                        Some(ConnectPhase::SaveRetry { .. })
                    )
                }) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("expected ConnectPhase::SaveRetry after settings write failure");
        };

        // 1. Settings save failure keeps the new credential out of the live keyring and retains it
        //    in memory so retrying completes locally without re-exchanging the single-use code.
        install_fail_trigger(&fixture);
        fixture.view.update(cx, |view, cx| {
            view.start_subscription_connect("claude", cx);
        });
        let state = fixture.view.read_with(cx, |view, _| {
            let ConnectPhase::AwaitingCode { session, .. } =
                &view.subscription_connect.as_ref().unwrap().phase
            else {
                panic!("expected Claude AwaitingCode phase");
            };
            session.state.clone()
        });
        fixture.view.update(cx, |view, cx| {
            view.subscription_input.update(cx, |input, cx| {
                input.set_text(format!("claude-retry-code#{state}"), cx);
            });
            view.submit_subscription_input(cx);
        });
        wait_for_save_retry(&fixture, cx);
        fixture.view.read_with(cx, |view, cx| {
            let active = view.subscription_connect.as_ref().unwrap();
            assert!(
                active
                    .error
                    .as_deref()
                    .is_some_and(|err| err.contains("simulated settings write failure"))
            );
            assert!(view.has_unsaved(cx));
            assert_eq!(
                view.subscription_state("claude"),
                SubscriptionStatus::Disconnected
            );
        });
        assert_eq!(
            read_claude_secret(&fixture),
            None,
            "uncommitted credential must not enter the live keyring before settings save succeeds"
        );

        drop_fail_trigger(&fixture);
        fixture.view.update(cx, |view, cx| {
            view.submit_subscription_input(cx);
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if fixture.view.read_with(cx, |view, _| {
                view.subscription_state("claude") == SubscriptionStatus::Connected
                    && view.subscription_connect.is_none()
            }) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        fixture.settle(cx);
        assert_eq!(
            fixture
                .view
                .read_with(cx, |view, _| view.subscription_state("claude")),
            SubscriptionStatus::Connected
        );
        assert_eq!(
            subscription::parse(&read_claude_secret(&fixture).unwrap())
                .unwrap()
                .access,
            "claude-retried-access"
        );

        // 2. Abandoning a failed save when no credential existed before leaves the keyring empty.
        fixture.view.update(cx, |view, cx| {
            view.disconnect_subscription("claude", cx);
        });
        fixture.settle(cx);
        assert_eq!(read_claude_secret(&fixture), None);

        install_fail_trigger(&fixture);
        fixture.view.update(cx, |view, cx| {
            view.start_subscription_connect("claude", cx);
        });
        let state = fixture.view.read_with(cx, |view, _| {
            let ConnectPhase::AwaitingCode { session, .. } =
                &view.subscription_connect.as_ref().unwrap().phase
            else {
                panic!("expected Claude AwaitingCode phase");
            };
            session.state.clone()
        });
        fixture.view.update(cx, |view, cx| {
            view.subscription_input.update(cx, |input, cx| {
                input.set_text(format!("claude-abandon-empty-code#{state}"), cx);
            });
            view.submit_subscription_input(cx);
        });
        wait_for_save_retry(&fixture, cx);
        assert_eq!(read_claude_secret(&fixture), None);

        fixture.view.update(cx, |view, cx| {
            view.cancel_subscription_connect(cx);
        });
        fixture.settle(cx);
        assert_eq!(read_claude_secret(&fixture), None);
        assert_eq!(
            fixture
                .view
                .read_with(cx, |view, _| view.subscription_state("claude")),
            SubscriptionStatus::Disconnected
        );
        drop_fail_trigger(&fixture);

        // 3. Failing a reconnect keeps the previous keyring credential live throughout SaveRetry and Cancel.
        let prior_claude = subscription::serialize(&subscription::Credential {
            kind: "oauth".into(),
            refresh: "prior-claude-refresh".into(),
            access: "prior-claude-access".into(),
            expires: 4_102_444_800_000,
            account_id: None,
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        fixture.save_subscription(
            "claude",
            prior_claude.clone(),
            "https://api.anthropic.com/v1",
        );
        fixture.view.update(cx, |view, cx| {
            view.reload(ReloadRestore::All, cx);
        });
        fixture.settle(cx);

        install_fail_trigger(&fixture);
        fixture.view.update(cx, |view, cx| {
            view.start_subscription_connect("claude", cx);
        });
        let state = fixture.view.read_with(cx, |view, _| {
            let ConnectPhase::AwaitingCode { session, .. } =
                &view.subscription_connect.as_ref().unwrap().phase
            else {
                panic!("expected Claude AwaitingCode phase");
            };
            session.state.clone()
        });
        fixture.view.update(cx, |view, cx| {
            view.subscription_input.update(cx, |input, cx| {
                input.set_text(format!("claude-abandon-restore-code#{state}"), cx);
            });
            view.submit_subscription_input(cx);
        });
        wait_for_save_retry(&fixture, cx);
        assert_eq!(
            read_claude_secret(&fixture).as_deref(),
            Some(prior_claude.as_str()),
            "previous credential must remain live in keyring while reconnect waits in SaveRetry"
        );

        fixture.view.update(cx, |view, cx| {
            view.cancel_subscription_connect(cx);
        });
        fixture.settle(cx);
        assert_eq!(
            read_claude_secret(&fixture).as_deref(),
            Some(prior_claude.as_str()),
            "cancelling an abandoned retry must keep the previous keyring credential intact"
        );
        assert_eq!(
            fixture
                .view
                .read_with(cx, |view, _| view.subscription_state("claude")),
            SubscriptionStatus::Connected
        );

        drop_fail_trigger(&fixture);
        fixture.shutdown();
    }

    #[gpui::test]
    fn disconnecting_subscription_preserves_dirty_card_and_restores_clean_card(
        cx: &mut TestAppContext,
    ) {
        let fixture = fixture(cx);
        fixture.view.update(cx, |view, cx| {
            view.select_kind(ProviderKind::Llm, cx);
        });
        fixture.settle(cx);

        let connect_and_select_chatgpt = |fixture: &Fixture, cx: &mut TestAppContext| {
            let cred = subscription::serialize(&subscription::Credential {
                kind: "oauth".into(),
                refresh: "chatgpt-refresh".into(),
                access: "chatgpt-access".into(),
                expires: 4_102_444_800_000,
                account_id: Some("acct_dirty".into()),
                reauth_required: None,
                client_id: None,
            })
            .unwrap();
            fixture.save_subscription("chatgpt", cred, "https://api.openai.com/v1");
            fixture.view.update(cx, |view, cx| {
                view.reload(ReloadRestore::All, cx);
            });
            fixture.settle(cx);
            fixture.view.update(cx, |view, cx| {
                view.draft = Some("chatgpt");
                view.model
                    .update(cx, |input, cx| input.set_text("gpt-5.4".into(), cx));
                view.save_choice(cx);
            });
            fixture.settle(cx);
        };

        // 1. Disconnecting ChatGPT while the shared OpenAI card has unsaved API settings
        //    refreshes subscription state and active selection without wiping dirty card fields.
        connect_and_select_chatgpt(&fixture, cx);
        fixture.view.update(cx, |view, cx| {
            view.toggle_card("openai", cx);
            view.base.update(cx, |input, cx| {
                input.set_text("https://custom.openai.example/v1".into(), cx);
                cx.emit(InputEvent::Changed);
            });
            view.secret.update(cx, |input, cx| {
                input.set_text("sk-unsaved-openai".into(), cx);
                cx.emit(InputEvent::Changed);
            });
            view.disconnect_subscription("chatgpt", cx);
        });
        fixture.settle(cx);
        fixture.view.read_with(cx, |view, cx| {
            assert_eq!(
                view.subscription_state("chatgpt"),
                SubscriptionStatus::Disconnected
            );
            assert_eq!(view.current("provider"), "");
            assert_eq!(view.model.read(cx).buffer.text, "");
            assert_eq!(view.expanded, Some("openai"));
            assert_eq!(
                view.base.read(cx).buffer.text,
                "https://custom.openai.example/v1"
            );
            assert_eq!(view.secret.read(cx).buffer.text, "sk-unsaved-openai");
            assert!(view.dirty_card);
            assert!(view.has_unsaved(cx));
        });

        // 2. When the expanded card is clean, disconnecting still restores card fields normally.
        fixture.view.update(cx, |view, cx| {
            view.restore_card(cx);
        });
        connect_and_select_chatgpt(&fixture, cx);
        futures::executor::block_on(
            fixture
                .runtime
                .submit(|services| async move {
                    services
                        .executor
                        .execute_transaction(vec![TransactionStatement {
                            sql: "INSERT OR REPLACE INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now'))".into(),
                            params: vec![
                                json!("ai_provider:llm:openai"),
                                json!(json!({
                                    "type": "llm",
                                    "base_url": "https://persisted.openai.example/v1",
                                    "api_key": ""
                                }).to_string()),
                            ],
                            expected_rows_affected: Some(1),
                        }])
                        .await
                        .map_err(failure)?;
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        fixture.view.update(cx, |view, cx| {
            assert!(!view.has_unsaved_card_edits(cx));
            view.disconnect_subscription("chatgpt", cx);
        });
        fixture.settle(cx);
        fixture.view.read_with(cx, |view, cx| {
            assert_eq!(
                view.subscription_state("chatgpt"),
                SubscriptionStatus::Disconnected
            );
            assert_eq!(view.current("provider"), "");
            assert_eq!(view.model.read(cx).buffer.text, "");
            assert_eq!(
                view.base.read(cx).buffer.text,
                "https://persisted.openai.example/v1"
            );
            assert_eq!(view.secret.read(cx).buffer.text, "");
            assert!(!view.dirty_card);
        });

        fixture.shutdown();
    }

    #[gpui::test]
    fn disconnecting_draft_subscription_restores_saved_model_and_dirty_card_guard_stays_active(
        cx: &mut TestAppContext,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::sync::Notify;

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();
        let keyring: Arc<
            std::sync::Mutex<std::collections::HashMap<(ProviderKind, String), String>>,
        > = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let gate_delete = Arc::new(AtomicBool::new(false));
        let delete_arrived = Arc::new(Notify::new());
        let delete_release = Arc::new(Notify::new());
        let services = ProviderServices {
            runtime: runtime.clone(),
            api_url: String::new(),
            cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
            local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
            on_device: Arc::new(|| {
                Box::pin(async {
                    crate::meeting::config::OnDeviceStatus {
                        soniqo_available: true,
                        apple_speech_available: true,
                        installed_stt_models: Default::default(),
                        stt_downloads: Default::default(),
                        apple_foundation_unavailable: None,
                    }
                })
            }),
            secret: {
                let keyring = keyring.clone();
                Arc::new(move |kind, provider| {
                    let keyring = keyring.clone();
                    Box::pin(
                        async move { Ok(keyring.lock().unwrap().get(&(kind, provider)).cloned()) },
                    )
                })
            },
            secret_write: {
                let keyring = keyring.clone();
                let gate_delete = gate_delete.clone();
                let delete_arrived = delete_arrived.clone();
                let delete_release = delete_release.clone();
                Arc::new(move |kind, provider, value| {
                    let keyring = keyring.clone();
                    let gate_delete = gate_delete.clone();
                    let delete_arrived = delete_arrived.clone();
                    let delete_release = delete_release.clone();
                    Box::pin(async move {
                        if value.is_empty() && gate_delete.swap(false, Ordering::SeqCst) {
                            delete_arrived.notify_one();
                            delete_release.notified().await;
                        }
                        let mut map = keyring.lock().unwrap();
                        if value.is_empty() {
                            map.remove(&(kind, provider));
                        } else {
                            map.insert((kind, provider), value);
                        }
                        Ok(())
                    })
                })
            },
            subscription_coordinator: Default::default(),
            antigravity: None,
        };
        let view = cx.new(|cx| ProviderView::new(services.clone(), cx));
        let settle = |view: &Entity<ProviderView>, cx: &mut TestAppContext| {
            for _ in 0..400 {
                cx.run_until_parked();
                if view.read_with(cx, |view, _| {
                    view.snapshot.is_some()
                        && view.operation.is_none()
                        && view.pending_reload.is_none()
                        && !view.queued
                        && view.on_device.is_some()
                        && !view.on_device_loading
                }) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("provider view did not settle");
        };
        settle(&view, cx);

        // Seed OpenAI ("gpt-4o") as the saved provider and connect ChatGPT as a separate subscription.
        keyring.lock().unwrap().insert(
            (ProviderKind::Llm, "openai".into()),
            "sk-saved-openai".into(),
        );
        let chatgpt_cred = subscription::serialize(&subscription::Credential {
            kind: "oauth".into(),
            refresh: "chatgpt-refresh".into(),
            access: "chatgpt-access".into(),
            expires: 4_102_444_800_000,
            account_id: Some("acct_draft".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        let services_for_seed = services.clone();
        let cred_for_seed = chatgpt_cred.clone();
        futures::executor::block_on(
            runtime
                .service(move |_| async move {
                    subscription::save_subscription_credential(
                        &services_for_seed,
                        "chatgpt",
                        cred_for_seed,
                        "https://api.openai.com/v1".into(),
                        &CancellationToken::new(),
                    )
                    .await
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        view.update(cx, |view, cx| {
            view.select_kind(ProviderKind::Llm, cx);
            view.reload(ReloadRestore::All, cx);
        });
        settle(&view, cx);
        view.update(cx, |view, cx| {
            view.draft = Some("openai");
            view.model
                .update(cx, |input, cx| input.set_text("gpt-4o".into(), cx));
            view.save_choice(cx);
        });
        settle(&view, cx);

        // 1. Select ChatGPT only as a draft with an unsaved model, then disconnect ChatGPT.
        //    Disconnecting must drop both the draft and its model so Enter does not pair gpt-5.4 with openai.
        view.update(cx, |view, cx| {
            view.draft = Some("chatgpt");
            view.model.update(cx, |input, cx| {
                input.set_text("gpt-5.4".into(), cx);
                cx.emit(InputEvent::Changed);
            });
            view.disconnect_subscription("chatgpt", cx);
        });
        settle(&view, cx);
        view.read_with(cx, |view, cx| {
            assert_eq!(view.draft, None);
            assert_eq!(view.provider(), "openai");
            assert_eq!(view.model.read(cx).buffer.text, "gpt-4o");
            assert!(!view.dirty_choice);
        });
        view.update(cx, |view, cx| view.save_choice(cx));
        settle(&view, cx);
        view.read_with(cx, |view, _| {
            assert_eq!(view.current("provider"), "openai");
            assert_eq!(view.current("model"), "gpt-4o");
        });

        // 2. While Disconnect is pending (`Operation::Saving`), a dirty card cannot be switched away
        //    (protecting unsaved edits), while a clean card remains switchable.
        let services_for_reseed = services.clone();
        let cred_for_reseed = chatgpt_cred.clone();
        futures::executor::block_on(
            runtime
                .service(move |_| async move {
                    subscription::save_subscription_credential(
                        &services_for_reseed,
                        "chatgpt",
                        cred_for_reseed,
                        "https://api.openai.com/v1".into(),
                        &CancellationToken::new(),
                    )
                    .await
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        view.update(cx, |view, cx| view.reload(ReloadRestore::All, cx));
        settle(&view, cx);

        gate_delete.store(true, Ordering::SeqCst);
        view.update(cx, |view, cx| {
            view.toggle_card("openai", cx);
            view.secret.update(cx, |input, cx| {
                input.set_text("sk-unsaved-during-disconnect".into(), cx);
                cx.emit(InputEvent::Changed);
            });
            view.disconnect_subscription("chatgpt", cx);
        });
        futures::executor::block_on(delete_arrived.notified());
        view.update(cx, |view, cx| {
            assert_eq!(view.operation, Some(Operation::Saving));
            view.toggle_card("anthropic", cx);
        });
        view.read_with(cx, |view, cx| {
            assert_eq!(
                view.expanded,
                Some("openai"),
                "dirty card must not switch away while Disconnect is pending"
            );
            assert_eq!(
                view.secret.read(cx).buffer.text,
                "sk-unsaved-during-disconnect"
            );
        });
        delete_release.notify_one();
        settle(&view, cx);
        view.read_with(cx, |view, cx| {
            assert_eq!(
                view.secret.read(cx).buffer.text,
                "sk-unsaved-during-disconnect"
            );
        });

        // Reconnect ChatGPT and verify clean cards stay switchable during a pending Disconnect.
        let services_for_reseed2 = services.clone();
        futures::executor::block_on(
            runtime
                .service(move |_| async move {
                    subscription::save_subscription_credential(
                        &services_for_reseed2,
                        "chatgpt",
                        chatgpt_cred,
                        "https://api.openai.com/v1".into(),
                        &CancellationToken::new(),
                    )
                    .await
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        view.update(cx, |view, cx| {
            view.restore_card(cx);
            view.reload(ReloadRestore::All, cx);
        });
        settle(&view, cx);

        gate_delete.store(true, Ordering::SeqCst);
        view.update(cx, |view, cx| {
            assert!(!view.has_unsaved_card_edits(cx));
            view.disconnect_subscription("chatgpt", cx);
        });
        futures::executor::block_on(delete_arrived.notified());
        view.update(cx, |view, cx| {
            assert_eq!(view.operation, Some(Operation::Saving));
            view.toggle_card("anthropic", cx);
        });
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.expanded,
                Some("anthropic"),
                "clean card must remain switchable while Disconnect is pending"
            );
        });
        delete_release.notify_one();
        settle(&view, cx);

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn stale_reload_does_not_overwrite_reconnected_subscription_status(cx: &mut TestAppContext) {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::sync::Notify;

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let keyring: Arc<
            std::sync::Mutex<std::collections::HashMap<(ProviderKind, String), String>>,
        > = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let gate_on_device = Arc::new(AtomicBool::new(false));
        let on_device_release = Arc::new(Notify::new());
        let read_secret_done = Arc::new(Notify::new());
        let notify_read = Arc::new(AtomicBool::new(false));
        let services = ProviderServices {
            runtime: runtime.clone(),
            api_url: String::new(),
            cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
            local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
            on_device: Arc::new(|| {
                Box::pin(async {
                    crate::meeting::config::OnDeviceStatus {
                        soniqo_available: true,
                        apple_speech_available: true,
                        installed_stt_models: Default::default(),
                        stt_downloads: Default::default(),
                        apple_foundation_unavailable: None,
                    }
                })
            }),
            secret: {
                let keyring = keyring.clone();
                let read_secret_done = read_secret_done.clone();
                let notify_read = notify_read.clone();
                Arc::new(move |kind, provider| {
                    let keyring = keyring.clone();
                    let read_secret_done = read_secret_done.clone();
                    let notify_read = notify_read.clone();
                    Box::pin(async move {
                        let result = keyring
                            .lock()
                            .unwrap()
                            .get(&(kind, provider.clone()))
                            .cloned();
                        if provider == "chatgpt" && notify_read.swap(false, Ordering::SeqCst) {
                            read_secret_done.notify_one();
                        }
                        Ok(result)
                    })
                })
            },
            secret_write: {
                let keyring = keyring.clone();
                Arc::new(move |kind, provider, value| {
                    let keyring = keyring.clone();
                    Box::pin(async move {
                        let mut map = keyring.lock().unwrap();
                        if value.is_empty() {
                            map.remove(&(kind, provider));
                        } else {
                            map.insert((kind, provider), value);
                        }
                        Ok(())
                    })
                })
            },
            subscription_coordinator: Default::default(),
            antigravity: None,
        };

        // Start with ChatGPT in NeedsReauth state.
        let expired_cred = subscription::serialize(&subscription::Credential {
            kind: "oauth".into(),
            refresh: "expired-refresh".into(),
            access: String::new(),
            expires: 0,
            account_id: Some("acct_stale".into()),
            reauth_required: Some("Refresh token expired".into()),
            client_id: None,
        })
        .unwrap();
        let fresh_cred = subscription::serialize(&subscription::Credential {
            kind: "oauth".into(),
            refresh: "fresh-refresh".into(),
            access: "fresh-access".into(),
            expires: 4_102_444_800_000,
            account_id: Some("acct_fresh".into()),
            reauth_required: None,
            client_id: Some("oaiapp_test".into()),
        })
        .unwrap();
        let seed_services = services.clone();
        futures::executor::block_on(
            runtime
                .service(move |_| async move {
                    subscription::save_subscription_credential(
                        &seed_services,
                        "chatgpt",
                        expired_cred,
                        "https://api.openai.com/v1".into(),
                        &CancellationToken::new(),
                    )
                    .await
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        let view = cx.new(|cx| ProviderView::new(services.clone(), cx));
        let settle = |view: &Entity<ProviderView>, cx: &mut TestAppContext| {
            for _ in 0..400 {
                cx.run_until_parked();
                if view.read_with(cx, |view, _| {
                    view.snapshot.is_some()
                        && view.operation.is_none()
                        && view.pending_reload.is_none()
                        && !view.queued
                        && view.on_device.is_some()
                        && !view.on_device_loading
                }) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("provider view did not settle");
        };
        settle(&view, cx);
        view.update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        assert_eq!(
            view.read_with(cx, |view, _| view.subscription_state("chatgpt")),
            SubscriptionStatus::NeedsReauth("Refresh token expired".into())
        );

        // Start a reload that reads NeedsReauth, then blocks waiting for on-device status.
        let on_device_started = Arc::new(AtomicBool::new(false));
        let on_device_started_flag = on_device_started.clone();
        let on_device_release_for_service = on_device_release.clone();
        let gate_for_reload = gate_on_device.clone();
        view.update(cx, |view, _| {
            view.chatgpt_callback_port = 0;
            view.services.on_device = Arc::new(move || {
                let gate = gate_for_reload.clone();
                let started = on_device_started_flag.clone();
                let release = on_device_release_for_service.clone();
                Box::pin(async move {
                    if gate.swap(false, Ordering::SeqCst) {
                        started.store(true, Ordering::SeqCst);
                        release.notified().await;
                    }
                    crate::meeting::config::OnDeviceStatus {
                        soniqo_available: true,
                        apple_speech_available: true,
                        installed_stt_models: Default::default(),
                        stt_downloads: Default::default(),
                        apple_foundation_unavailable: None,
                    }
                })
            });
        });
        gate_on_device.store(true, Ordering::SeqCst);
        notify_read.store(true, Ordering::SeqCst);
        view.update(cx, |view, cx| view.reload(ReloadRestore::All, cx));
        for _ in 0..400 {
            cx.run_until_parked();
            if on_device_started.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            on_device_started.load(Ordering::SeqCst),
            "expected reload to block on on_device"
        );
        futures::executor::block_on(read_secret_done.notified());

        // While the older reload still holds Operation::Loading, finish a ChatGPT reconnect.
        view.update(cx, |view, cx| {
            view.start_subscription_connect("chatgpt", cx);
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if view.read_with(cx, |view, _| {
                matches!(
                    view.subscription_connect
                        .as_ref()
                        .map(|active| &active.phase),
                    Some(ConnectPhase::AwaitingCode { .. })
                )
            }) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        view.update(cx, |view, cx| {
            let generation = view.subscription_connect.as_ref().unwrap().generation;
            view.commit_pending_subscription_save(
                "chatgpt",
                subscription::PendingSubscriptionSave::new(
                    fresh_cred.clone(),
                    "https://api.openai.com/v1".into(),
                ),
                generation,
                cx,
            );
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if view.read_with(cx, |view, _| {
                view.subscription_state("chatgpt") == SubscriptionStatus::Connected
                    && view.subscription_connect.is_none()
            }) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        view.read_with(cx, |view, _| {
            assert_eq!(view.operation, Some(Operation::Loading));
            assert_eq!(view.pending_reload, Some(ReloadRestore::None));
            assert_eq!(
                view.subscription_state("chatgpt"),
                SubscriptionStatus::Connected
            );
        });

        // Release the stale reload; it must not regress ChatGPT to NeedsReauth and must run the queued reload.
        on_device_release.notify_one();
        settle(&view, cx);
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.subscription_state("chatgpt"),
                SubscriptionStatus::Connected,
                "stale reload must not overwrite the reconnected Connected status"
            );
        });

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn disconnect_unrecoverable_failure_refreshes_card_out_of_connected(cx: &mut TestAppContext) {
        use std::sync::atomic::{AtomicBool, Ordering};

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let keyring: Arc<
            std::sync::Mutex<std::collections::HashMap<(ProviderKind, String), String>>,
        > = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let fail_writes = Arc::new(AtomicBool::new(false));
        let services = ProviderServices {
            runtime: runtime.clone(),
            api_url: String::new(),
            cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
            local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: {
                let keyring = keyring.clone();
                Arc::new(move |kind, provider| {
                    let keyring = keyring.clone();
                    Box::pin(
                        async move { Ok(keyring.lock().unwrap().get(&(kind, provider)).cloned()) },
                    )
                })
            },
            secret_write: {
                let keyring = keyring.clone();
                let fail_writes = fail_writes.clone();
                Arc::new(move |kind, provider, value| {
                    let keyring = keyring.clone();
                    let fail_writes = fail_writes.clone();
                    Box::pin(async move {
                        if fail_writes.load(Ordering::SeqCst) {
                            return Err(failure("simulated keyring delete failure"));
                        }
                        let mut map = keyring.lock().unwrap();
                        if value.is_empty() {
                            map.remove(&(kind, provider));
                        } else {
                            map.insert((kind, provider), value);
                        }
                        Ok(())
                    })
                })
            },
            subscription_coordinator: Default::default(),
            antigravity: None,
        };

        let cred = subscription::serialize(&subscription::Credential {
            kind: "oauth".into(),
            refresh: "r".into(),
            access: "a".into(),
            expires: 4_102_444_800_000,
            account_id: Some("acct_unrec".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        let seed_services = services.clone();
        futures::executor::block_on(
            runtime
                .service(move |_| async move {
                    subscription::save_subscription_credential(
                        &seed_services,
                        "chatgpt",
                        cred,
                        "https://api.openai.com/v1".into(),
                        &CancellationToken::new(),
                    )
                    .await
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        let view = cx.new(|cx| ProviderView::new(services.clone(), cx));
        let settle = |view: &Entity<ProviderView>, cx: &mut TestAppContext| {
            for _ in 0..400 {
                cx.run_until_parked();
                if view.read_with(cx, |view, _| {
                    view.snapshot.is_some()
                        && view.operation.is_none()
                        && view.pending_reload.is_none()
                        && !view.queued
                        && view.on_device.is_some()
                        && !view.on_device_loading
                }) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("provider view did not settle");
        };
        settle(&view, cx);
        view.update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        assert_eq!(
            view.read_with(cx, |view, _| view.subscription_state("chatgpt")),
            SubscriptionStatus::Outdated
        );

        // Fail both keyring deletion and settings restore so settings_changed = true.
        fail_writes.store(true, Ordering::SeqCst);
        futures::executor::block_on(
            runtime
                .submit(|runtime_services| async move {
                    runtime_services
                        .executor
                        .execute(
                            "CREATE TRIGGER fail_chatgpt_restore BEFORE INSERT ON app_settings WHEN NEW.id = 'ai_provider:llm:chatgpt' BEGIN SELECT RAISE(ABORT, 'simulated restore failure'); END".into(),
                            vec![],
                        )
                        .await
                        .map_err(failure)?;
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        view.update(cx, |view, cx| view.disconnect_subscription("chatgpt", cx));
        settle(&view, cx);
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.subscription_state("chatgpt"),
                SubscriptionStatus::CleanupRequired,
                "unrecoverable partial disconnect must move out of Connected while keeping credential cleanup available"
            );
            assert!(
                view.status.contains("simulated keyring delete failure"),
                "{}",
                view.status
            );
        });

        // Once secure storage recovers, retrying Disconnect clears the lingering credential.
        fail_writes.store(false, Ordering::SeqCst);
        view.update(cx, |view, cx| view.disconnect_subscription("chatgpt", cx));
        settle(&view, cx);
        view.read_with(cx, |view, _| {
            assert_eq!(
                view.subscription_state("chatgpt"),
                SubscriptionStatus::Disconnected,
                "retrying Disconnect after partial failure should finish credential cleanup"
            );
        });
        assert!(
            !keyring
                .lock()
                .unwrap()
                .contains_key(&(ProviderKind::Llm, "chatgpt".into())),
            "lingering keyring credential must be removed on retry"
        );

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn discovery_retries_after_transient_subscription_refresh_failure(cx: &mut TestAppContext) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let fixture = fixture(cx);
        let server = futures::executor::block_on(MockServer::start());
        let base = server.uri();
        let refresh_attempts = Arc::new(AtomicUsize::new(0));
        let model_requests = Arc::new(AtomicUsize::new(0));
        let refresh_counter = refresh_attempts.clone();
        let model_counter = model_requests.clone();

        futures::executor::block_on(async {
            Mock::given(method("POST"))
                .and(path("/oauth/token"))
                .respond_with(move |_req: &wiremock::Request| {
                    if refresh_counter.fetch_add(1, Ordering::SeqCst) == 0 {
                        ResponseTemplate::new(503)
                            .set_body_json(json!({"error": "temporarily_unavailable"}))
                    } else {
                        ResponseTemplate::new(200).set_body_json(json!({
                            "access_token": "fresh-chatgpt-access",
                            "refresh_token": "rt-new",
                            "expires_in": 3600
                        }))
                    }
                })
                .mount(&server)
                .await;

            Mock::given(method("GET"))
                .and(path("/v1/models"))
                .respond_with(move |req: &wiremock::Request| {
                    model_counter.fetch_add(1, Ordering::SeqCst);
                    let auth = req
                        .headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok());
                    if auth == Some("Bearer fresh-chatgpt-access") {
                        ResponseTemplate::new(200).set_body_json(json!({
                            "models": [{"slug": "gpt-5.4", "visibility": "list"}]
                        }))
                    } else {
                        ResponseTemplate::new(401)
                    }
                })
                .mount(&server)
                .await;
        });

        let expired_cred = subscription::serialize(&subscription::Credential {
            kind: "oauth".into(),
            refresh: "rt-old".into(),
            access: "expired-access".into(),
            expires: 1,
            account_id: Some("acct-1".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        let seed_services = fixture.services.clone();
        let api_base = format!("{base}/v1");
        futures::executor::block_on(
            fixture
                .runtime
                .service(move |_| async move {
                    subscription::save_subscription_credential(
                        &seed_services,
                        "chatgpt",
                        expired_cred,
                        api_base,
                        &CancellationToken::new(),
                    )
                    .await
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        fixture.view.update(cx, |view, cx| {
            view.oauth_endpoints = subscription::OAuthEndpoints {
                chatgpt_token_url: format!("{base}/oauth/token"),
                ..subscription::OAuthEndpoints::default()
            };
            view.select_kind(ProviderKind::Llm, cx);
            view.reload(ReloadRestore::All, cx);
        });
        fixture.settle(cx);

        // First discovery attempt hits 503 during token refresh: it must NOT mark loaded=true or
        // send an unauthenticated /v1/models request.
        fixture.view.update(cx, |view, cx| {
            view.ensure_models("chatgpt".into(), false, cx);
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if fixture.view.read_with(cx, |view, _| {
                view.fetched_models
                    .get(&(ProviderKind::Llm, "chatgpt".into()))
                    .is_some_and(|slot| !slot.loading)
            }) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        fixture.view.read_with(cx, |view, _| {
            let slot = view
                .fetched_models
                .get(&(ProviderKind::Llm, "chatgpt".into()))
                .expect("chatgpt discovery slot");
            assert!(
                !slot.loaded,
                "transient 503 refresh failure must leave loaded=false so discovery can retry"
            );
            assert_eq!(
                view.subscription_state("chatgpt"),
                SubscriptionStatus::Outdated
            );
        });
        assert_eq!(model_requests.load(Ordering::SeqCst), 0);

        // A subsequent non-forced ensure_models retries refresh and discovers models.
        fixture.view.update(cx, |view, cx| {
            view.ensure_models("chatgpt".into(), false, cx);
        });
        let mut loaded = false;
        for _ in 0..400 {
            cx.run_until_parked();
            if fixture.view.read_with(cx, |view, _| {
                view.fetched_models
                    .get(&(ProviderKind::Llm, "chatgpt".into()))
                    .is_some_and(|slot| slot.loaded && !slot.loading)
            }) {
                loaded = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(loaded, "retry after 503 should complete model discovery");
        fixture.view.read_with(cx, |view, _| {
            let slot = view
                .fetched_models
                .get(&(ProviderKind::Llm, "chatgpt".into()))
                .unwrap();
            assert!(slot.models.iter().any(|m| m.id == "gpt-5.4"));
        });
        assert_eq!(refresh_attempts.load(Ordering::SeqCst), 2);
        assert_eq!(model_requests.load(Ordering::SeqCst), 1);

        futures::executor::block_on(fixture.runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn custom_llm_discovers_live_models_and_falls_back_to_manual_model_id(cx: &mut TestAppContext) {
        let wait_custom_discovery = |fixture: &Fixture, cx: &mut TestAppContext| {
            for _ in 0..400 {
                cx.run_until_parked();
                if fixture.view.read_with(cx, |view, _| {
                    view.fetched_models
                        .get(&(ProviderKind::Llm, "custom".into()))
                        .is_some_and(|slot| !slot.loading && slot.loaded)
                }) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("custom LLM model discovery did not finish");
        };

        let (keyless_server, keyed_server, fallback_server) = futures::executor::block_on(async {
            let keyless = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/v1/models"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "models": [{ "id": "local/llama-3.3" }]
                    }),
                ))
                .mount(&keyless)
                .await;

            let keyed = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/openai/v1/models"))
                .and(wiremock::matchers::header("authorization", "Bearer gw-key"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "data": [
                            { "id": "anthropic/claude-sonnet-4" },
                            { "id": "openai/gpt-5" }
                        ]
                    }),
                ))
                .mount(&keyed)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/openai/v1/models"))
                .and(wiremock::matchers::header(
                    "authorization",
                    "Bearer gw-key-2",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "data": [{ "id": "tenant-b/chat" }]
                    }),
                ))
                .mount(&keyed)
                .await;

            let fallback = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/no-models/models"))
                .respond_with(wiremock::ResponseTemplate::new(404))
                .mount(&fallback)
                .await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/bad-json/models"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_string("{not-json"))
                .mount(&fallback)
                .await;

            (keyless, keyed, fallback)
        });

        let fixture = fixture(cx);
        fixture.view.update(cx, |view, cx| {
            view.select_kind(ProviderKind::Llm, cx);
            view.expanded = Some("custom");
            view.base.update(cx, |input, cx| {
                input.set_text(format!("{}/v1/", keyless_server.uri()), cx);
            });
            view.save_provider(cx);
        });
        fixture.settle(cx);

        // 1. Keyless localhost custom gateway discovers live models automatically.
        fixture.pick("custom", cx);
        wait_custom_discovery(&fixture, cx);
        let keyless_ids: Vec<String> = fixture.view.read_with(cx, |view, cx| {
            view.models("custom", cx)
                .into_iter()
                .map(|(id, ..)| id)
                .collect()
        });
        assert_eq!(keyless_ids, vec!["local/llama-3.3"]);

        // 2. Pointing custom at an authenticated gateway without its key falls back cleanly,
        //    and saving the keyring key afterward (even while another provider is active)
        //    invalidates the cache so switching back discovers the live gateway models.
        fixture.view.update(cx, |view, cx| {
            view.expanded = Some("custom");
            view.base.update(cx, |input, cx| {
                input.set_text(format!("{}/openai/v1/", keyed_server.uri()), cx);
            });
            view.save_provider(cx);
        });
        fixture.settle(cx);
        wait_custom_discovery(&fixture, cx);
        assert!(
            fixture
                .view
                .read_with(cx, |view, cx| view.models("custom", cx).is_empty())
        );

        fixture.pick("google_vertex_ai", cx);
        fixture.view.update(cx, |view, cx| {
            view.expanded = Some("custom");
            view.secret
                .update(cx, |input, cx| input.set_text("gw-key".into(), cx));
            view.save_provider(cx);
        });
        fixture.settle(cx);

        fixture.pick("custom", cx);
        wait_custom_discovery(&fixture, cx);
        let keyed_ids: Vec<String> = fixture.view.read_with(cx, |view, cx| {
            view.models("custom", cx)
                .into_iter()
                .map(|(id, ..)| id)
                .collect()
        });
        assert_eq!(keyed_ids, vec!["anthropic/claude-sonnet-4", "openai/gpt-5"]);

        // Picking a discovered model and overriding with a manual model ID both save cleanly.
        fixture.view.update(cx, |view, cx| {
            view.manual_model = false;
            view.saved_from_catalog
                .insert((ProviderKind::Llm, "custom".into()), true);
            view.model.update(cx, |input, cx| {
                input.set_text("anthropic/claude-sonnet-4".into(), cx)
            });
            view.save_choice(cx);
        });
        fixture.settle(cx);
        assert_eq!(fixture.setting("current_llm_provider").unwrap(), "custom");
        assert_eq!(
            fixture.setting("current_llm_model").unwrap(),
            "anthropic/claude-sonnet-4"
        );

        // Changing the Anarlog account plan must not invalidate an inactive custom gateway's
        // discovered catalog or block reselecting its remembered catalog model.
        fixture.pick("google_vertex_ai", cx);
        set_paid(cx);
        fixture.view.update(cx, |view, cx| view.refresh(cx));
        fixture.settle(cx);
        fixture.pick("custom", cx);
        assert_eq!(fixture.setting("current_llm_provider").unwrap(), "custom");
        assert_eq!(
            fixture.setting("current_llm_model").unwrap(),
            "anthropic/claude-sonnet-4"
        );

        // Rekeying an inactive Custom gateway invalidates the old catalog so picking Custom again
        // does not auto-save the previous key's catalog model before the new catalog loads.
        fixture.pick("google_vertex_ai", cx);
        fixture.view.update(cx, |view, cx| {
            view.expanded = Some("custom");
            view.secret
                .update(cx, |input, cx| input.set_text("gw-key-2".into(), cx));
            view.save_provider(cx);
        });
        fixture.settle(cx);
        assert!(
            fixture
                .view
                .read_with(cx, |view, cx| view.models("custom", cx).is_empty()),
            "stale catalog from previous key must not be offered after rekeying"
        );
        fixture.pick("custom", cx);
        assert_ne!(
            fixture.setting("current_llm_model").unwrap(),
            "anthropic/claude-sonnet-4"
        );
        wait_custom_discovery(&fixture, cx);
        let rekeyed_ids: Vec<String> = fixture.view.read_with(cx, |view, cx| {
            view.models("custom", cx)
                .into_iter()
                .map(|(id, ..)| id)
                .collect()
        });
        assert_eq!(rekeyed_ids, vec!["tenant-b/chat"]);

        fixture.view.update(cx, |view, cx| {
            view.manual_model = true;
            view.model.update(cx, |input, cx| {
                input.set_text("magpie/unlisted-route".into(), cx)
            });
            view.save_choice(cx);
        });
        fixture.settle(cx);
        assert_eq!(
            fixture.setting("current_llm_model").unwrap(),
            "magpie/unlisted-route"
        );

        // Switching away and rekeying preserves an explicitly entered manual custom model ID.
        fixture.pick("google_vertex_ai", cx);
        fixture.view.update(cx, |view, cx| {
            view.expanded = Some("custom");
            view.secret
                .update(cx, |input, cx| input.set_text("gw-key".into(), cx));
            view.save_provider(cx);
        });
        fixture.settle(cx);
        fixture.pick("custom", cx);
        fixture.settle(cx);
        assert_eq!(
            fixture.setting("current_llm_model").unwrap(),
            "magpie/unlisted-route"
        );
        wait_custom_discovery(&fixture, cx);

        // 3. When `/models` returns 404 or malformed JSON, models clear and manual entry works.
        for (suffix, manual_model) in [
            ("/no-models", "manual-after-404"),
            ("/bad-json", "manual-after-malformed"),
        ] {
            fixture.view.update(cx, |view, cx| {
                view.expanded = Some("custom");
                view.base.update(cx, |input, cx| {
                    input.set_text(format!("{}{suffix}", fallback_server.uri()), cx);
                });
                view.save_provider(cx);
            });
            fixture.settle(cx);
            wait_custom_discovery(&fixture, cx);
            assert!(
                fixture
                    .view
                    .read_with(cx, |view, cx| view.models("custom", cx).is_empty()),
                "expected empty model list for {suffix}"
            );
            fixture.view.update(cx, |view, cx| {
                view.manual_model = true;
                view.model
                    .update(cx, |input, cx| input.set_text(manual_model.into(), cx));
                view.save_choice(cx);
            });
            fixture.settle(cx);
            assert_eq!(fixture.setting("current_llm_model").unwrap(), manual_model);
        }

        fixture.shutdown();
    }

    #[gpui::test]
    fn failed_save_rollback_keeps_recovery_action_and_blocks_cancel_until_repaired(
        cx: &mut TestAppContext,
    ) {
        use std::sync::atomic::{AtomicBool, Ordering};

        cx.executor().allow_parking();
        let directory = tempfile::tempdir().unwrap();
        let (runtime, ready) = desktop_runtime::RuntimeHandle::start(desktop_runtime::Profile {
            database: directory.path().join("library.sqlite"),
        })
        .unwrap();
        futures::executor::block_on(ready.receive()).unwrap();

        let keyring: Arc<
            std::sync::Mutex<std::collections::HashMap<(ProviderKind, String), String>>,
        > = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let fail_writes = Arc::new(AtomicBool::new(true));
        let services = ProviderServices {
            runtime: runtime.clone(),
            api_url: String::new(),
            cloud: Arc::new(|| Box::pin(async { Err(ServiceError::Closed) })),
            local: Arc::new(|_| Box::pin(async { Err(ServiceError::Closed) })),
            on_device: Arc::new(|| Box::pin(async { Default::default() })),
            secret: {
                let keyring = keyring.clone();
                Arc::new(move |kind, provider| {
                    let keyring = keyring.clone();
                    Box::pin(
                        async move { Ok(keyring.lock().unwrap().get(&(kind, provider)).cloned()) },
                    )
                })
            },
            secret_write: {
                let keyring = keyring.clone();
                let fail_writes = fail_writes.clone();
                Arc::new(move |kind, provider, value| {
                    let keyring = keyring.clone();
                    let fail_writes = fail_writes.clone();
                    Box::pin(async move {
                        if fail_writes.load(Ordering::SeqCst) {
                            return Err(failure("simulated keyring write failure"));
                        }
                        let mut map = keyring.lock().unwrap();
                        if value.is_empty() {
                            map.remove(&(kind, provider));
                        } else {
                            map.insert((kind, provider), value);
                        }
                        Ok(())
                    })
                })
            },
            subscription_coordinator: Default::default(),
            antigravity: None,
        };

        let legacy_cred = subscription::serialize(&subscription::Credential {
            kind: "oauth".into(),
            refresh: "legacy-refresh".into(),
            access: "legacy-access".into(),
            expires: 4_102_444_800_000,
            account_id: Some("acct_legacy".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        let new_cred = subscription::serialize(&subscription::Credential {
            kind: "oauth".into(),
            refresh: "new-refresh".into(),
            access: "new-access".into(),
            expires: 4_102_444_800_000,
            account_id: Some("acct_new".into()),
            reauth_required: None,
            client_id: Some("oaiapp_test".into()),
        })
        .unwrap();
        let legacy_doc = json!({
            "ai": {
                "llm": {
                    "chatgpt": {
                        "type": "llm",
                        "base_url": "https://api.openai.com/v1",
                        "api_key": legacy_cred
                    }
                }
            }
        });
        futures::executor::block_on(
            runtime
                .submit(move |runtime_services| async move {
                    runtime_services
                        .executor
                        .execute_transaction(vec![TransactionStatement {
                            sql: "INSERT OR REPLACE INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now'))".into(),
                            params: vec![
                                json!("legacy_settings_document"),
                                json!(legacy_doc.to_string()),
                            ],
                            expected_rows_affected: Some(1),
                        }])
                        .await
                        .map_err(failure)?;
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        let view = cx.new(|cx| ProviderView::new(services.clone(), cx));
        let settle = |view: &Entity<ProviderView>, cx: &mut TestAppContext| {
            for _ in 0..400 {
                cx.run_until_parked();
                if view.read_with(cx, |view, _| {
                    view.snapshot.is_some()
                        && view.operation.is_none()
                        && view.pending_reload.is_none()
                        && !view.queued
                        && view.on_device.is_some()
                        && !view.on_device_loading
                }) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("provider view did not settle");
        };
        let wait_save_retry = |view: &Entity<ProviderView>, cx: &mut TestAppContext| {
            for _ in 0..400 {
                cx.run_until_parked();
                if view.read_with(cx, |view, _| {
                    matches!(
                        view.subscription_connect
                            .as_ref()
                            .map(|active| &active.phase),
                        Some(ConnectPhase::SaveRetry { .. })
                    )
                }) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            panic!("expected ConnectPhase::SaveRetry");
        };

        settle(&view, cx);
        view.update(cx, |view, cx| {
            view.chatgpt_callback_port = 0;
            view.select_kind(ProviderKind::Llm, cx);
        });
        assert_eq!(
            view.read_with(cx, |view, _| view.subscription_state("chatgpt")),
            SubscriptionStatus::Outdated
        );

        // 1. Keyring failure + failed DB rollback leaves settings_dirty=true and blocks Cancel.
        futures::executor::block_on(
            runtime
                .submit(|runtime_services| async move {
                    runtime_services
                        .executor
                        .execute(
                            "CREATE TRIGGER fail_chatgpt_rollback BEFORE DELETE ON app_settings WHEN OLD.id = 'ai_provider:llm:chatgpt' BEGIN SELECT RAISE(ABORT, 'simulated rollback failure'); END".into(),
                            vec![],
                        )
                        .await
                        .map_err(failure)?;
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        view.update(cx, |view, cx| {
            view.start_subscription_connect("chatgpt", cx);
            let generation = view.subscription_connect.as_ref().unwrap().generation;
            view.commit_pending_subscription_save(
                "chatgpt",
                subscription::PendingSubscriptionSave::new(
                    new_cred.clone(),
                    "https://api.openai.com/v1".into(),
                ),
                generation,
                cx,
            );
        });
        wait_save_retry(&view, cx);
        settle(&view, cx);
        view.read_with(cx, |view, cx| {
            let active = view.subscription_connect.as_ref().unwrap();
            assert!(matches!(
                active.phase,
                ConnectPhase::SaveRetry {
                    settings_dirty: true,
                    ..
                }
            ));
            let err = active.error.as_deref().unwrap_or_default();
            assert!(err.contains("simulated keyring write failure"), "{err}");
            assert!(err.contains("simulated rollback failure"), "{err}");
            assert!(view.has_unsaved(cx));
            assert!(view.has_dirty_subscription_settings());
            assert_eq!(
                view.subscription_state("chatgpt"),
                SubscriptionStatus::Disconnected,
                "reload after dirty rollback failure must reflect the shadowing empty dedicated row"
            );
        });

        // Cancel must NOT silently discard the recovery flow while settings are dirty.
        view.update(cx, |view, cx| {
            view.cancel_subscription_connect(cx);
        });
        view.read_with(cx, |view, _| {
            assert!(
                matches!(
                    view.subscription_connect
                        .as_ref()
                        .map(|active| &active.phase),
                    Some(ConnectPhase::SaveRetry {
                        settings_dirty: true,
                        ..
                    })
                ),
                "Cancel must not dismiss SaveRetry while settings rollback failed"
            );
        });

        // Repairing while DB delete still fails retains the dirty SaveRetry state and error.
        view.update(cx, |view, cx| {
            view.repair_subscription_settings(cx);
        });
        wait_save_retry(&view, cx);
        view.read_with(cx, |view, _| {
            let active = view.subscription_connect.as_ref().unwrap();
            assert!(matches!(
                active.phase,
                ConnectPhase::SaveRetry {
                    settings_dirty: true,
                    ..
                }
            ));
            assert!(
                active
                    .error
                    .as_deref()
                    .is_some_and(|err| err.contains("simulated rollback failure"))
            );
        });

        // Once DB delete recovers, repairing deletes the shadowing row and restores legacy Connected.
        futures::executor::block_on(
            runtime
                .submit(|runtime_services| async move {
                    runtime_services
                        .executor
                        .execute(
                            "DROP TRIGGER IF EXISTS fail_chatgpt_rollback".into(),
                            vec![],
                        )
                        .await
                        .map_err(failure)?;
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        view.update(cx, |view, cx| {
            view.repair_subscription_settings(cx);
        });
        for _ in 0..400 {
            cx.run_until_parked();
            if view.read_with(cx, |view, _| {
                view.subscription_connect.is_none()
                    && view.subscription_state("chatgpt") == SubscriptionStatus::Outdated
            }) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        settle(&view, cx);
        view.read_with(cx, |view, cx| {
            assert!(view.subscription_connect.is_none());
            assert!(!view.has_unsaved(cx));
            assert_eq!(
                view.subscription_state("chatgpt"),
                SubscriptionStatus::Outdated,
                "repairing settings must unshadow legacy_settings_document and restore Outdated"
            );
            assert!(
                view.status.contains("Restored previous ChatGPT settings"),
                "{}",
                view.status
            );
        });

        // 2. Normal keyring failure when DB rollback succeeds sets settings_dirty=false and allows Cancel / Retry.
        view.update(cx, |view, cx| {
            view.start_subscription_connect("chatgpt", cx);
            let generation = view.subscription_connect.as_ref().unwrap().generation;
            view.commit_pending_subscription_save(
                "chatgpt",
                subscription::PendingSubscriptionSave::new(
                    new_cred.clone(),
                    "https://api.openai.com/v1".into(),
                ),
                generation,
                cx,
            );
        });
        wait_save_retry(&view, cx);
        view.read_with(cx, |view, _| {
            assert!(matches!(
                view.subscription_connect
                    .as_ref()
                    .map(|active| &active.phase),
                Some(ConnectPhase::SaveRetry {
                    settings_dirty: false,
                    ..
                })
            ));
            assert_eq!(
                view.subscription_state("chatgpt"),
                SubscriptionStatus::Outdated
            );
        });
        view.update(cx, |view, cx| {
            view.cancel_subscription_connect(cx);
        });
        view.read_with(cx, |view, _| {
            assert!(
                view.subscription_connect.is_none(),
                "Cancel remains allowed when settings rollback succeeded"
            );
        });

        futures::executor::block_on(runtime.shutdown()).unwrap();
    }

    #[gpui::test]
    fn reload_detects_legacy_only_subscription_status_and_keeps_keyring_only_cleanup_required(
        cx: &mut TestAppContext,
    ) {
        let fixture = fixture(cx);
        let valid_chatgpt = subscription::serialize(&subscription::Credential {
            kind: "oauth".into(),
            refresh: "legacy-cgpt-refresh".into(),
            access: "legacy-cgpt-access".into(),
            expires: 4_102_444_800_000,
            account_id: Some("acct_legacy".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();
        let reauth_claude = subscription::serialize(&subscription::Credential {
            kind: "oauth".into(),
            refresh: "legacy-claude-refresh".into(),
            access: String::new(),
            expires: 0,
            account_id: None,
            reauth_required: Some("Token revoked".into()),
            client_id: None,
        })
        .unwrap();
        let copilot_keyring_only = subscription::serialize(&subscription::Credential {
            kind: "oauth".into(),
            refresh: "gho_orphaned".into(),
            access: "copilot-orphaned".into(),
            expires: 4_102_444_800_000,
            account_id: None,
            reauth_required: None,
            client_id: None,
        })
        .unwrap();

        let legacy_doc = json!({
            "ai": {
                "llm": {
                    "chatgpt": {
                        "type": "llm",
                        "base_url": "https://api.openai.com/v1",
                        "api_key": valid_chatgpt
                    },
                    "claude": {
                        "type": "llm",
                        "base_url": "https://api.anthropic.com/v1",
                        "api_key": reauth_claude
                    },
                    "kimi_code": {
                        "type": "llm",
                        "base_url": "https://api.kimi.com/coding/v1",
                        "api_key": "sk-legacy-kimi"
                    }
                }
            }
        });
        futures::executor::block_on(
            fixture
                .runtime
                .submit(move |runtime_services| async move {
                    runtime_services
                        .executor
                        .execute_transaction(vec![TransactionStatement {
                            sql: "INSERT OR REPLACE INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now'))".into(),
                            params: vec![
                                json!("legacy_settings_document"),
                                json!(legacy_doc.to_string()),
                            ],
                            expected_rows_affected: Some(1),
                        }])
                        .await
                        .map_err(failure)?;
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        // Seed a keyring-only leftover credential for GitHub Copilot with no settings row or legacy entry.
        futures::executor::block_on((fixture.services.secret_write)(
            ProviderKind::Llm,
            "github_copilot".into(),
            copilot_keyring_only,
        ))
        .unwrap();

        fixture.view.update(cx, |view, cx| {
            view.select_kind(ProviderKind::Llm, cx);
            view.reload(ReloadRestore::All, cx);
        });
        fixture.settle(cx);

        fixture.view.read_with(cx, |view, _| {
            assert_eq!(
                view.subscription_state("chatgpt"),
                SubscriptionStatus::Outdated,
                "legacy-only valid OAuth credential must report Outdated on reload"
            );
            assert_eq!(
                view.subscription_state("claude"),
                SubscriptionStatus::NeedsReauth("Token revoked".into()),
                "legacy-only revoked OAuth credential must report NeedsReauth on reload"
            );
            assert_eq!(
                view.subscription_state("kimi_code"),
                SubscriptionStatus::Connected,
                "legacy-only Kimi Code key must report Connected on reload"
            );
            assert_eq!(
                view.subscription_state("github_copilot"),
                SubscriptionStatus::CleanupRequired,
                "keyring-only credential with no matching settings must stay CleanupRequired"
            );
            assert_eq!(
                view.subscription_state("grok"),
                SubscriptionStatus::Disconnected
            );
        });

        // Disconnecting a legacy-only subscription scrubs legacy_settings_document and marks Disconnected.
        fixture.view.update(cx, |view, cx| {
            view.disconnect_subscription("chatgpt", cx);
        });
        fixture.settle(cx);
        fixture.view.read_with(cx, |view, _| {
            assert_eq!(
                view.subscription_state("chatgpt"),
                SubscriptionStatus::Disconnected
            );
            assert_eq!(
                view.subscription_state("claude"),
                SubscriptionStatus::NeedsReauth("Token revoked".into())
            );
            assert_eq!(
                view.subscription_state("kimi_code"),
                SubscriptionStatus::Connected
            );
        });

        // Dedicated ai_provider row takes precedence over legacy_settings_document (matching config.rs).
        futures::executor::block_on(
            fixture
                .runtime
                .submit(|runtime_services| async move {
                    runtime_services
                        .executor
                        .execute_transaction(vec![TransactionStatement {
                            sql: "INSERT OR REPLACE INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now'))".into(),
                            params: vec![
                                json!("ai_provider:llm:claude"),
                                json!(json!({
                                    "type": "llm",
                                    "base_url": "https://api.anthropic.com/v1",
                                    "api_key": ""
                                })
                                .to_string()),
                            ],
                            expected_rows_affected: Some(1),
                        }])
                        .await
                        .map_err(failure)?;
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        fixture.view.update(cx, |view, cx| {
            view.reload(ReloadRestore::All, cx);
        });
        fixture.settle(cx);
        fixture.view.read_with(cx, |view, _| {
            assert_eq!(
                view.subscription_state("claude"),
                SubscriptionStatus::Disconnected,
                "dedicated empty-key row must shadow legacy_settings_document consistently with config.rs"
            );
        });

        fixture.shutdown();
    }

    #[gpui::test]
    fn saving_model_preserves_legacy_only_subscription_credential(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        let valid_oauth = subscription::serialize(&subscription::Credential {
            kind: "oauth".into(),
            refresh: "legacy-chatgpt-refresh".into(),
            access: "legacy-chatgpt-access".into(),
            expires: 4_102_444_800_000,
            account_id: Some("acct-legacy".into()),
            reauth_required: None,
            client_id: None,
        })
        .unwrap();

        let valid_oauth_for_db = valid_oauth.clone();
        futures::executor::block_on(
            fixture
                .runtime
                .submit(move |runtime_services| async move {
                    runtime_services
                        .executor
                        .execute_transaction(vec![
                            TransactionStatement {
                                sql: "INSERT OR REPLACE INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now'))".into(),
                                params: vec![
                                    json!("legacy_settings_document"),
                                    json!(json!({
                                        "ai": {
                                            "llm": {
                                                "chatgpt": {
                                                    "base_url": "https://chatgpt.com/backend-api/codex",
                                                    "api_key": valid_oauth_for_db,
                                                }
                                            }
                                        }
                                    })
                                    .to_string()),
                                ],
                                expected_rows_affected: Some(1),
                            },
                            TransactionStatement {
                                sql: "INSERT OR REPLACE INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now'))".into(),
                                params: vec![
                                    json!("current_llm_provider"),
                                    json!(json!("chatgpt").to_string()),
                                ],
                                expected_rows_affected: Some(1),
                            },
                            TransactionStatement {
                                sql: "INSERT OR REPLACE INTO app_settings (id,value_json,updated_at) VALUES (?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now'))".into(),
                                params: vec![
                                    json!("current_llm_model"),
                                    json!(json!("gpt-5.1").to_string()),
                                ],
                                expected_rows_affected: Some(1),
                            },
                        ])
                        .await
                        .map_err(failure)?;
                    Ok(())
                })
                .unwrap()
                .receive(),
        )
        .unwrap();

        fixture.view.update(cx, |view, cx| {
            view.select_kind(ProviderKind::Llm, cx);
            view.reload(ReloadRestore::All, cx);
        });
        fixture.settle(cx);

        fixture.view.read_with(cx, |view, _| {
            assert_eq!(
                view.subscription_state("chatgpt"),
                SubscriptionStatus::Outdated
            );
        });

        // Change the model on the legacy-only subscription provider and save.
        fixture.view.update(cx, |view, cx| {
            view.model
                .update(cx, |input, cx| input.set_text("gpt-5.2".into(), cx));
            view.dirty_choice = true;
            view.save_choice(cx);
        });
        fixture.settle(cx);

        fixture.view.read_with(cx, |view, _| {
            assert_eq!(view.current("provider"), "chatgpt");
            assert_eq!(view.current("model"), "gpt-5.2");
            assert_eq!(
                view.subscription_state("chatgpt"),
                SubscriptionStatus::Outdated,
                "saving a model choice must not create a shadowing empty-key row over a legacy subscription"
            );
            assert_eq!(
                view.snapshot
                    .as_ref()
                    .and_then(|snapshot| snapshot.provider_api_key(ProviderKind::Llm, "chatgpt")),
                Some(valid_oauth.clone()),
                "legacy subscription credential must remain readable after saving a model choice"
            );
        });

        // Verify no shadowing ai_provider:llm:chatgpt row was created in app_settings.
        let dedicated_rows = futures::executor::block_on(
            fixture
                .runtime
                .submit(|runtime_services| async move {
                    runtime_services
                        .executor
                        .execute(
                            "SELECT value_json FROM app_settings WHERE id = 'ai_provider:llm:chatgpt'".into(),
                            vec![],
                        )
                        .await
                        .map_err(failure)
                })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(dedicated_rows.is_empty());

        fixture.shutdown();
    }
}
