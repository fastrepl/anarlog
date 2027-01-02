use std::collections::BTreeMap;

use anlg_db_execute::TransactionStatement;
use desktop_runtime::{CancellationToken, Result, ServiceError};
use gpui::{
    ClipboardItem, Context, Div, Entity, FocusHandle, Focusable, FontWeight, Render, SharedString,
    Stateful, Subscription, Window, div, prelude::*, px,
};
use serde_json::{Value, json};

use crate::{
    meeting::{
        config::{ProviderKind, ProviderServices},
        litellm, openrouter,
        subscription::{
            self, CodeConnectSession, DeviceConnectSession, LoopbackServer, OAuthEndpoints,
        },
    },
    ui::{
        components::{Button, ButtonVariant},
        input::{InputEvent, TextInput},
        theme::{Theme, monospace_font, radius, theme},
    },
    workspace::resource_list::scroll_into_view,
};

use super::{
    controls::{self, section_title as heading},
    provider_catalog::{self, ProviderInfo},
};
use crate::ui::a11y::Accessible;

mod antigravity;

impl gpui::Global for ProviderServices {}

pub struct DownloadModel(pub String);

#[derive(Default)]
struct TranscriptionPicks(u64);

impl gpui::Global for TranscriptionPicks {}

impl gpui::EventEmitter<DownloadModel> for ProviderView {}

pub fn configure_when_paid(
    services: ProviderServices,
    os_in_eu: bool,
    cx: &mut gpui::App,
) -> Subscription {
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

pub fn configure(
    services: ProviderServices,
    account: std::sync::Arc<str>,
    os_in_eu: bool,
    cx: &mut gpui::App,
) {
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

const PAID_KEYS: [&str; 4] = [
    "current_stt_provider",
    "current_stt_model",
    "current_llm_provider",
    "current_llm_model",
];

enum Paid {
    Done,
    Ask { device: bool },
}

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

async fn paid_defaults(services: &ProviderServices) -> Result<(Vec<TransactionStatement>, bool)> {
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

fn compare_and_set(key: &str, value: &Value, original: Option<&str>) -> TransactionStatement {
    TransactionStatement {
        sql: "INSERT INTO app_settings (id,value_json,updated_at) SELECT ?1,?2,strftime('%Y-%m-%dT%H:%M:%fZ','now') WHERE (SELECT value_json FROM app_settings WHERE id=?1) IS ?3 ON CONFLICT(id) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at".into(),
        params: vec![json!(key), json!(value.to_string()), json!(original)],
        expected_rows_affected: Some(1),
    }
}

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
    managed: std::collections::BTreeSet<String>,
    intelligence_off: bool,
    keyed: std::collections::BTreeSet<String>,
}

fn failure(message: impl ToString) -> ServiceError {
    ServiceError::Failed(message.to_string().into())
}

fn is_private_ipv4(ip: std::net::Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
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
    (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
}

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

    async fn keyed_providers(
        &self,
        secret_reader: &crate::meeting::config::SecretResolver,
    ) -> std::collections::BTreeSet<String> {
        let mut keyed = std::collections::BTreeSet::new();
        for kind in [ProviderKind::Stt, ProviderKind::Llm] {
            for info in catalog(kind) {
                if info.built_in
                    || info.subscription
                    || !info.shows_api_key()
                    || self.provider_config_value(kind, info.id).is_none()
                {
                    continue;
                }
                let has_key = if info.id == openrouter::PROVIDER {
                    let row = |kind| {
                        self.provider_config_value(kind, openrouter::PROVIDER)
                            .cloned()
                            .unwrap_or_default()
                    };
                    let (llm, stt) = (row(ProviderKind::Llm), row(ProviderKind::Stt));
                    !openrouter::inline_key(kind, &llm, &stt).is_empty()
                        || matches!(
                            openrouter::key(kind, &llm, &stt, secret_reader).await,
                            Ok(key) if !key.is_empty()
                        )
                } else {
                    self.has_stored_api_key(kind, info.id)
                        || matches!(
                            secret_reader(kind, info.id.to_owned()).await,
                            Ok(Some(key)) if !key.trim().is_empty()
                        )
                };
                if has_key {
                    keyed.insert(format!("ai_provider:{}:{}", kind.key(), info.id));
                }
            }
        }
        keyed
    }

    fn statements(
        &self,
        kind: ProviderKind,
        provider: &str,
        model: &str,
        base: &str,
        has_api_key: bool,
    ) -> Result<Vec<TransactionStatement>> {
        self.statements_with_effort(kind, provider, model, base, has_api_key, "default")
    }

    fn statements_with_effort(
        &self,
        kind: ProviderKind,
        provider: &str,
        model: &str,
        base: &str,
        has_api_key: bool,
        effort: &str,
    ) -> Result<Vec<TransactionStatement>> {
        if provider.is_empty()
            || provider.len() > 128
            || !provider
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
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
        let legacy_only =
            !self.values.contains_key(&key) && self.provider_config_value(kind, provider).is_some();
        if !legacy_only {
            values.push((key, config));
        }
        if kind == ProviderKind::Llm {
            values.push(("current_llm_reasoning_effort".into(), json!(effort)));
        }
        Ok(values
            .into_iter()
            .map(|(key, value)| self.upsert(key, value))
            .collect())
    }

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

    fn openrouter_voice_statement(
        &self,
        base: &str,
        shared: bool,
        clear_inline_key: bool,
    ) -> Result<TransactionStatement> {
        let key = format!("ai_provider:stt:{}", openrouter::PROVIDER);
        let mut config = self.provider_config(
            ProviderKind::Stt,
            openrouter::PROVIDER,
            &key,
            base,
            true,
            clear_inline_key,
        )?;
        config[openrouter::SHARED] = json!(shared);
        Ok(self.upsert(key, config))
    }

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

#[derive(Clone, Copy)]
enum Step {
    Load(ReloadRestore),
    Save,
    Saving,
    Unqueue,
    Done(Option<ReloadRestore>),
}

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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum ReloadRestore {
    None,
    PreserveDirtyCard,
    All,
}

#[derive(Clone, Copy)]
enum Saved {
    Choice,
    Card {
        provider: &'static str,
        wrote_secret: bool,
        inline: bool,
    },
    Effort,
}

const OPENROUTER_INTELLIGENCE_KEY_ADDED: &str = "Intelligence saved an OpenRouter key meanwhile, so nothing was changed. Press Save again to keep a separate key for Voice.";

#[derive(Clone, Copy)]
struct OpenRouterVoice {
    shared: bool,
    keep_sharing: bool,
    new_connection: bool,
}

impl OpenRouterVoice {
    fn statements(
        self,
        snapshot: &Snapshot,
        base: &str,
        clear_inline_key: bool,
    ) -> Result<Vec<TransactionStatement>> {
        if !self.new_connection {
            return Ok(vec![snapshot.openrouter_voice_statement(
                base,
                self.keep_sharing,
                clear_inline_key,
            )?]);
        }
        Ok(vec![
            snapshot.openrouter_voice_statement("", true, true)?,
            snapshot.provider_statement(
                ProviderKind::Llm,
                openrouter::PROVIDER,
                base,
                true,
                true,
            )?,
        ])
    }
}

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
    Saving,
    Repairing,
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
    downloading: Option<String>,
    draft: Option<&'static str>,
    remembered: std::collections::HashMap<(ProviderKind, String), (String, bool)>,
    saved_from_catalog: std::collections::HashMap<(ProviderKind, String), bool>,
    queued: bool,
    model: Entity<TextInput>,
    pub(super) model_focus: FocusHandle,
    pub(super) reveal_model: Option<gpui::ScrollHandle>,
    picker_search: Entity<TextInput>,
    search: Entity<TextInput>,
    picker_scroll: gpui::ScrollHandle,
    picker_group: Option<&'static str>,
    picker_pinned: bool,
    picker_follow: bool,
    picker_highlight: Option<(&'static str, String)>,
    effort_highlight: Option<&'static str>,
    effort_for: Option<(&'static str, String)>,
    pending_effort: Option<&'static str>,
    model_menu: bool,
    manual_model: bool,
    keys: std::collections::HashMap<(ProviderKind, &'static str), Entity<TextInput>>,
    submitted_keys: std::collections::HashMap<(ProviderKind, &'static str), String>,
    address_open: bool,
    expanded: Option<&'static str>,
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
    chatgpt_accounts: Vec<(String, String)>,
    chatgpt_active: Option<String>,
    chatgpt_connect_account: Option<Option<String>>,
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
    pub fn hide(&mut self) {
        self.model_lists_open.cancel();
    }

    pub fn set_window_hidden(&mut self, hidden: bool) {
        self.window_hidden = hidden;
        if hidden {
            self.hide();
        }
    }

    pub fn select_kind(&mut self, kind: ProviderKind, cx: &mut Context<Self>) {
        if self.has_unsaved(cx) {
            return;
        }
        if self.kind != kind {
            self.kind = kind;
            self.expanded = None;
            self.adding = None;
            self.search
                .update(cx, |input, cx| input.set_text(String::new(), cx));
            if kind != ProviderKind::Llm {
                self.cancel_subscription_connect(cx);
            }
        }
        self.model_menu = false;
        self.effort_for = None;
        self.manual_model = false;
        self.refresh_on_device(cx);
        self.refresh_model_catalog(cx);
        if kind == ProviderKind::Llm {
            self.refresh_antigravity(cx);
        }
        let active = self.provider();
        if !active.is_empty() {
            self.ensure_models(active, false, cx);
        }
        if self.downloading.is_none() {
            self.restore_choice(cx);
        }
        self.restore_card(cx);
    }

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
        model.focus_handle(cx).tab_stop(true);
        let picker_search =
            cx.new(|cx| TextInput::new(crate::i18n::t("Search models", cx), cx).inline());
        let search = cx.new(|cx| {
            TextInput::new(crate::i18n::t("Search providers...", cx), cx)
                .inline()
                .label(crate::i18n::t("Search providers...", cx))
        });
        let mut keys = std::collections::HashMap::new();
        for kind in [ProviderKind::Stt, ProviderKind::Llm] {
            for info in catalog(kind).iter().filter(|info| inline_key(info)) {
                let (placeholder, label) = key_texts(info, cx);
                let input = cx.new(|cx| {
                    TextInput::new(placeholder, cx)
                        .inline()
                        .secret()
                        .label(label)
                });
                keys.insert((kind, info.id), input);
            }
        }
        let base = cx.new(|cx| {
            TextInput::new(crate::i18n::t("Base URL", cx), cx)
                .inline()
                .label(crate::i18n::t("Base URL", cx))
        });
        let secret = cx.new(|cx| {
            TextInput::new(crate::i18n::t("Enter your API key", cx), cx)
                .inline()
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
        subscriptions.push(
            cx.subscribe(
                &picker_search,
                |this, input, event: &InputEvent, cx| match event {
                    InputEvent::Submitted => this.submit_picker(cx),
                    InputEvent::Changed | InputEvent::Rejected => {
                        this.effort_for = None;
                        this.picker_group = None;
                        this.picker_highlight = None;
                        this.picker_follow = false;
                        this.picker_pinned &= input.read(cx).buffer.text.is_empty();
                        cx.notify();
                    }
                },
            ),
        );
        subscriptions.push(cx.subscribe(&search, |_, _, _: &InputEvent, cx| cx.notify()));
        for (&(kind, provider), input) in &keys {
            subscriptions.push(cx.subscribe(input, move |this, _, event, cx| match event {
                InputEvent::Changed => cx.notify(),
                InputEvent::Submitted if this.kind == kind => this.save_key(provider, cx),
                InputEvent::Submitted | InputEvent::Rejected => {}
            }));
        }
        subscriptions.push(cx.observe_global::<crate::i18n::LocaleState>(|this, cx| {
            let model_ph = crate::i18n::t("Select a model", cx);
            let model_label = crate::i18n::t("Model", cx);
            this.model.update(cx, |input, _| {
                input.set_placeholder(model_ph);
                input.set_label(model_label);
            });
            let search_ph = crate::i18n::t("Search models", cx);
            this.picker_search
                .update(cx, |input, _| input.set_placeholder(search_ph));
            let providers_ph = crate::i18n::t("Search providers...", cx);
            this.search.update(cx, |input, _| {
                input.set_placeholder(providers_ph);
                input.set_label(providers_ph);
            });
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
            for (&(kind, provider), input) in &this.keys {
                if let Some(info) = catalog(kind).iter().find(|info| info.id == provider) {
                    let (placeholder, label) = key_texts(info, cx);
                    input.update(cx, |input, _| {
                        input.set_placeholder(placeholder);
                        input.set_label(label);
                    });
                }
            }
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
            model_focus: cx.focus_handle().tab_stop(true),
            reveal_model: None,
            picker_search,
            search,
            picker_scroll: gpui::ScrollHandle::new(),
            picker_group: None,
            picker_pinned: false,
            picker_follow: false,
            picker_highlight: None,
            effort_highlight: None,
            effort_for: None,
            pending_effort: None,
            model_menu: false,
            manual_model: false,
            keys,
            submitted_keys: Default::default(),
            address_open: false,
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
            chatgpt_accounts: Vec::new(),
            chatgpt_active: None,
            chatgpt_connect_account: None,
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

    fn advance(&mut self, step: Step, cx: &mut Context<Self>) -> bool {
        let idle = self.operation.is_none();
        match step {
            Step::Load(restore) if !idle => {
                self.pending_reload = self.pending_reload.max(Some(restore));
            }
            Step::Load(_) => self.operation = Some(Operation::Loading),
            Step::Save if !idle => self.queued = true,
            Step::Save => {}
            Step::Saving => self.operation = Some(Operation::Saving),
            Step::Unqueue => self.queued = false,
            Step::Done(next) => {
                self.operation = None;
                match self.pending_reload.take().max(next) {
                    Some(ReloadRestore::All) if next.is_none() && self.has_unsaved(cx) => {
                        self.reload(ReloadRestore::PreserveDirtyCard, cx);
                    }
                    Some(restore) => self.reload(restore, cx),
                    None if std::mem::take(&mut self.queued) => self.save_choice(cx),
                    None => {}
                }
            }
        }
        idle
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

    pub fn has_unsaved_besides_adding(&self, cx: &gpui::App) -> bool {
        self.dirty_choice
            || (self.adding.is_none() && self.has_unsaved_card_typing(cx))
            || self.typed_key(cx)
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
        if !self.advance(Step::Load(restore), cx) {
            return;
        }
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
                        keyed: Default::default(),
                    })
                })?
                .receive()
                .await?;
            let snapshot = Snapshot {
                keyed: snapshot.keyed_providers(&secret_reader).await,
                ..snapshot
            };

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
            let chatgpt_accounts = secret_reader(
                ProviderKind::Llm,
                subscription::chatgpt_plan::REGISTRATION_SLOT.to_owned(),
            )
            .await
            .ok()
            .flatten()
            .and_then(|raw| subscription::chatgpt_plan::Registration::parse(&raw))
            .map(|registration| registration.labels())
            .unwrap_or_default();
            let chatgpt_active = secret_reader(ProviderKind::Llm, "chatgpt".to_owned())
                .await
                .ok()
                .flatten()
                .and_then(|raw| subscription::parse(&raw))
                .and_then(|credential| credential.client_id);
            Ok((snapshot, sub_states, (chatgpt_accounts, chatgpt_active)))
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
                this.on_device = Some(status);
                this.on_device_loading = false;
                match result {
                    Ok((snapshot, sub_states, (chatgpt_accounts, chatgpt_active))) => {
                        this.chatgpt_accounts = chatgpt_accounts;
                        this.chatgpt_active = chatgpt_active;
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
                this.advance(Step::Done(None), cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn managed(&self, key: &str) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.managed.contains(key))
    }

    fn model_locked(&self) -> bool {
        self.managed(&format!("current_{}_model", self.kind.key()))
    }

    fn provider_locked(&self) -> bool {
        self.model_locked() || self.managed(&format!("current_{}_provider", self.kind.key()))
    }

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

    fn openrouter_rows(&self) -> (Value, Value) {
        let row = |kind| {
            self.snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.provider_config_value(kind, openrouter::PROVIDER))
                .cloned()
                .unwrap_or_default()
        };
        (row(ProviderKind::Llm), row(ProviderKind::Stt))
    }

    fn stored_base(&self, provider: &str) -> String {
        if provider == openrouter::PROVIDER {
            let (llm, stt) = self.openrouter_rows();
            return openrouter::base(self.kind, &llm, &stt);
        }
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

    fn restore(&mut self, cx: &mut Context<Self>) {
        self.restore_choice(cx);
        self.restore_card(cx);
    }

    fn choice_from_catalog(&self, provider: &str, model: &str) -> bool {
        self.saved_from_catalog
            .get(&(self.kind, provider.to_owned()))
            .copied()
            .unwrap_or_else(|| {
                provider == openrouter::PROVIDER
                    && super::provider_models::catalog_label(self.kind, provider, model).is_some()
            })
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

    fn download_model(&mut self, provider: String, model: String, cx: &mut Context<Self>) {
        if self.downloading.as_ref() == Some(&model) {
            return;
        }
        let label = provider_catalog::stt_model_label(&model).to_owned();
        self.downloading = Some(model.clone());
        self.status.clear();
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
            (ProviderKind::Stt, litellm::PROVIDER) => self
                .discovery_base(litellm::PROVIDER)
                .is_empty()
                .then(|| litellm::NEEDS_GATEWAY.into()),
            _ => None,
        }
    }

    fn pick_provider(&mut self, provider: &'static str, cx: &mut Context<Self>) {
        let current = self.current("provider");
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
        let own_file =
            self.kind == ProviderKind::Stt && provider == "local_file" && model == "local-file";
        let path = self.model_file_path();
        if own_file && !path.is_empty() {
            self.use_model_file(path.into(), cx);
            cx.notify();
            return;
        }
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
            let from_catalog = self.choice_from_catalog(&current, &saved);
            self.remembered
                .insert((self.kind, current), (saved, from_catalog));
        }
        self.draft = Some(provider);
        self.dirty_choice = false;
        self.manual_model = false;
        self.ensure_models(provider.to_owned(), false, cx);
        self.model
            .update(cx, |input, cx| input.set_text(model.clone(), cx));
        if (self.kind == ProviderKind::Stt && provider != litellm::PROVIDER) || !model.is_empty() {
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
        self.advance(Step::Saving, cx);
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.draft = None;
                        this.dirty_choice = false;
                        this.status = "Model file saved. Meetings are transcribed on this device after recording.".into();
                        this.advance(Step::Done(Some(ReloadRestore::PreserveDirtyCard)), cx);
                    }
                    Err(error) => {
                        this.status = format!(
                            "{}: {error}",
                            crate::i18n::t("Could not use the selected model", cx)
                        );
                        this.advance(Step::Done(None), cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn discovery_base(&self, provider: &str) -> String {
        if provider == "anarlog" {
            return self.services.api_url.clone();
        }
        let kind = litellm::connection_kind(self.kind, provider);
        if kind == self.kind {
            return self.stored_base(provider);
        }
        self.snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.provider_config_value(kind, provider))
            .and_then(|value| value["base_url"].as_str())
            .unwrap_or_default()
            .to_owned()
    }

    fn discovery_signature(&self, provider: &str, cx: &gpui::App) -> String {
        let base_url = self.discovery_base(provider);
        let kind = litellm::connection_kind(self.kind, provider);
        let key_marker = self
            .snapshot
            .as_ref()
            .and_then(|snapshot| {
                snapshot
                    .values
                    .get(&format!("ai_provider:{}:{provider}", kind.key()))
            })
            .cloned()
            .unwrap_or_default();
        let cloud_paid = provider == "anarlog" && super::account::is_paid(cx);
        let secret_rev = self
            .secret_revisions
            .get(&(kind, provider.to_owned()))
            .copied()
            .unwrap_or(0);
        let mut signature = if secret_rev == 0 {
            format!("{base_url}|{key_marker}|{cloud_paid}")
        } else {
            format!("{base_url}|{key_marker}|{cloud_paid}|{secret_rev}")
        };
        if provider == litellm::PROVIDER {
            signature.push_str(&format!(
                "|{}",
                litellm::KEY_REVISION.load(std::sync::atomic::Ordering::Relaxed)
            ));
        }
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
        if provider == openrouter::PROVIDER {
            signature.push_str(&format!(
                "|{}",
                openrouter::KEY_REVISION.load(std::sync::atomic::Ordering::Relaxed)
            ));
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

    fn next_model(&self, provider: &str, cx: &gpui::App) -> String {
        let models = self.models(provider, cx);
        let allow_unlisted = self.has_fresh_models(provider, cx)
            && models.is_empty()
            && (self.kind == ProviderKind::Llm
                || matches!(provider, "custom" | "nvidia" | litellm::PROVIDER))
            && self
                .openrouter_listed(provider, &self.discovery_signature(provider, cx))
                .is_none();
        if self.kind == ProviderKind::Stt && provider == litellm::PROVIDER {
            return self
                .remembered
                .get(&(self.kind, provider.to_owned()))
                .map(|(model, _)| model.clone())
                .unwrap_or_default();
        }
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
                (self.kind == ProviderKind::Stt
                    && !is_local_stt_provider(self.kind, provider)
                    && self
                        .openrouter_listed(provider, &self.discovery_signature(provider, cx))
                        .is_none())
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
        let base_url = self.discovery_base(&provider);
        if provider == "scaleway" && !owhisper_client::ScalewayAdapter::is_valid_base(&base_url) {
            return;
        }
        let key_kind = litellm::connection_kind(kind, &provider);
        let saved_api_key = self
            .snapshot
            .as_ref()
            .filter(|_| provider != litellm::PROVIDER)
            .and_then(|snapshot| snapshot.provider_api_key(kind, &provider));
        let openrouter_rows = self.openrouter_rows();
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
                } else if provider_for_task == openrouter::PROVIDER {
                    let (llm, stt) = &openrouter_rows;
                    let key = openrouter::key(kind, llm, stt, &services.secret)
                        .await
                        .ok()
                        .filter(|key| !key.is_empty());
                    (key, None, None, false)
                } else {
                    let stored = (services.secret)(key_kind, provider_for_task.clone())
                        .await
                        .ok()
                        .flatten();
                    let raw_key = if provider_for_task == litellm::PROVIDER {
                        stored.and_then(|stored| {
                            litellm::key_for(&stored, &base_for_task).ok().flatten()
                        })
                    } else {
                        stored
                            .map(|key| key.trim().to_owned())
                            .filter(|key| !key.is_empty())
                            .or(saved_api_key)
                    };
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
                if provider_for_task == openrouter::PROVIDER {
                    let listed = super::provider_models::fetch_openrouter_models(
                        kind,
                        &base_for_task,
                        api_key.as_deref(),
                    )
                    .await;
                    let unavailable = listed.is_none();
                    return Ok((listed.unwrap_or_default(), None, unavailable));
                }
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

    fn models(
        &self,
        provider: &str,
        cx: &gpui::App,
    ) -> Vec<(String, String, Option<SharedString>)> {
        let signature = self.discovery_signature(provider, cx);
        match self.kind {
            ProviderKind::Stt => {
                let mut entries = match self.openrouter_listed(provider, &signature) {
                    Some(listed) => listed,
                    None => super::provider_models::fallback_models(ProviderKind::Stt, provider),
                };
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
                        let disabled_reason = if provider == "anarlog"
                            && entry.id == "cloud"
                            && !super::account::is_paid(cx)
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
            ProviderKind::Llm if self.openrouter_listed(provider, &signature).is_some() => self
                .openrouter_listed(provider, &signature)
                .unwrap_or_default()
                .into_iter()
                .map(|entry| (entry.id, entry.label, None))
                .collect(),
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

    fn openrouter_listed(
        &self,
        provider: &str,
        signature: &str,
    ) -> Option<Vec<super::provider_models::ModelEntry>> {
        self.fetched_models
            .get(&(self.kind, provider.to_owned()))
            .filter(|slot| provider == openrouter::PROVIDER && slot.loaded)
            .filter(|slot| slot.signature == signature)
            .map(|slot| slot.models.clone())
    }

    fn toggle_card(&mut self, provider: &'static str, cx: &mut Context<Self>) {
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

    fn save_choice(&mut self, cx: &mut Context<Self>) {
        if !self.advance(Step::Save, cx) {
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
        let effort = self.pending_effort.take().unwrap_or("default");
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
            let statements = snapshot.statements_with_effort(
                kind,
                &provider,
                &model,
                &base,
                has_api_key,
                effort,
            )?;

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

    fn save_provider(&mut self, cx: &mut Context<Self>) {
        let Some(provider) = self.expanded.filter(|_| self.snapshot.is_some()) else {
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
        self.store_provider(provider, base, secret, false, false, cx);
    }

    fn store_provider(
        &mut self,
        provider: &'static str,
        base: String,
        secret: String,
        remove: bool,
        inline: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(snapshot) = self.snapshot.clone() else {
            return;
        };
        if self.busy(cx) {
            return;
        }
        if !secret.is_ascii() || secret.contains(['\r', '\n']) || secret.len() > 8192 {
            self.status = "Enter an ASCII API key.".into();
            cx.notify();
            return;
        }
        let wrote_secret = remove || !secret.is_empty();
        let kind = self.kind;
        if inline && !remove {
            self.submitted_keys.insert((kind, provider), secret.clone());
        }
        let voice = (provider == openrouter::PROVIDER && kind == ProviderKind::Stt)
            .then(|| self.openrouter_voice_save(&base, !secret.is_empty(), remove));
        let key_kind = if voice.is_some_and(|voice| voice.new_connection) {
            ProviderKind::Llm
        } else {
            kind
        };
        let shared_voice = voice.is_some_and(|voice| voice.shared && remove);
        let gateway = kind == ProviderKind::Llm && provider == litellm::PROVIDER;
        let stored_secret = if gateway && !remove && !secret.is_empty() {
            match litellm::bind_key(&base, &secret) {
                Some(bound) => bound,
                None => {
                    self.status = "Enter the LiteLLM gateway URL before its key.".into();
                    cx.notify();
                    return;
                }
            }
        } else {
            secret.clone()
        };
        let gateway_changed = gateway
            && !wrote_secret
            && litellm::endpoint(&self.stored_base(provider))
                .is_some_and(|saved| Some(saved) != litellm::endpoint(&base));
        let secret_reader = self.services.secret.clone();
        let writer = self.services.secret_write.clone();
        let runtime = self.services.runtime.clone();
        let reply = if inline {
            self.services.runtime.service(move |_| async move {
                let statements = match voice {
                    Some(voice) => voice.statements(&snapshot, &base, true)?,
                    None => {
                        vec![snapshot.provider_statement(kind, provider, &base, !remove, true)?]
                    }
                };
                let apply = move || async move {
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
                };
                store_inline_key(
                    key_kind,
                    provider,
                    secret,
                    remove,
                    (key_kind != kind).then_some(OPENROUTER_INTELLIGENCE_KEY_ADDED),
                    secret_reader,
                    writer,
                    apply,
                )
                .await?;
                if provider == openrouter::PROVIDER {
                    openrouter::KEY_REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                Ok(())
            })
        } else {
            self.services.runtime.service(move |_| async move {
                let known_key = !remove
                    && (!secret.trim().is_empty() || snapshot.has_stored_api_key(kind, provider));
                let has_keyring_key =
                    if !remove && !known_key && needs_keyring_check(kind, provider, &base) {
                        match secret_reader(kind, provider.to_owned()).await {
                            Ok(Some(key)) => !key.trim().is_empty(),
                            Ok(None) => false,
                            Err(_) => true,
                        }
                    } else {
                        false
                    };
                let has_api_key = known_key || has_keyring_key;
                let statements = match voice {
                    Some(voice) => voice.statements(&snapshot, &base, wrote_secret)?,
                    None => vec![snapshot.provider_statement(
                        kind,
                        provider,
                        &base,
                        has_api_key,
                        wrote_secret,
                    )?],
                };
                let apply = move || async move {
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
                };
                if gateway && wrote_secret {
                    let stored = store_inline_key(
                        kind,
                        provider,
                        stored_secret,
                        remove,
                        None,
                        secret_reader,
                        writer,
                        apply,
                    )
                    .await;
                    litellm::KEY_REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    return stored;
                }
                if wrote_secret {
                    writer(key_kind, provider.to_owned(), stored_secret).await?;
                }
                apply().await
            })
        };
        self.finish(
            reply,
            Saved::Card {
                provider,
                wrote_secret,
                inline,
            },
            if shared_voice {
                "Voice no longer uses the OpenRouter key from Intelligence."
            } else if remove && gateway {
                "Virtual key removed. Summaries, chat and Voice now call this gateway without a key."
            } else if remove {
                "API key removed."
            } else if gateway_changed {
                "Gateway saved. Enter its virtual key if it needs one; a key saved for another gateway is never sent here."
            } else {
                "Provider saved. API keys are stored in the system keyring."
            },
            cx,
        );
    }

    fn openrouter_voice_save(&self, base: &str, new_key: bool, remove: bool) -> OpenRouterVoice {
        let (llm, stt) = self.openrouter_rows();
        let llm_base = openrouter::row_base(&llm);
        let shared = openrouter::shares_intelligence(&stt);
        if remove {
            return OpenRouterVoice {
                shared,
                keep_sharing: false,
                new_connection: false,
            };
        }
        if !new_key {
            return OpenRouterVoice {
                shared,
                keep_sharing: shared && openrouter::same_endpoint(base, llm_base),
                new_connection: false,
            };
        }
        let new_connection = !self.openrouter_keyed(ProviderKind::Llm)
            && !self.openrouter_keyed(ProviderKind::Stt)
            && !self.managed(&format!("ai_provider:llm:{}", openrouter::PROVIDER))
            && openrouter::official_endpoint(base).is_some()
            && (llm_base.is_empty() || openrouter::same_endpoint(base, llm_base));
        OpenRouterVoice {
            shared,
            keep_sharing: new_connection,
            new_connection,
        }
    }

    fn openrouter_keyed(&self, kind: ProviderKind) -> bool {
        self.snapshot.as_ref().is_some_and(|snapshot| {
            snapshot.keyed.contains(&format!(
                "ai_provider:{}:{}",
                kind.key(),
                openrouter::PROVIDER
            ))
        })
    }

    fn openrouter_shareable(&self) -> bool {
        let (llm, stt) = self.openrouter_rows();
        self.kind == ProviderKind::Stt
            && !openrouter::shares_intelligence(&stt)
            && !self.openrouter_keyed(ProviderKind::Stt)
            && self.openrouter_keyed(ProviderKind::Llm)
            && openrouter::official_endpoint(openrouter::row_base(&llm)).is_some()
    }

    fn share_openrouter_key(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.clone() else {
            return;
        };
        if !self.openrouter_shareable() || self.card_managed(openrouter::PROVIDER) || self.busy(cx)
        {
            return;
        }
        let runtime = self.services.runtime.clone();
        let reply = self.services.runtime.service(move |_| async move {
            let statement = snapshot.openrouter_voice_statement("", true, false)?;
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
                .await?;
            openrouter::KEY_REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(())
        });
        self.finish(
            reply,
            Saved::Card {
                provider: openrouter::PROVIDER,
                wrote_secret: false,
                inline: true,
            },
            "Voice now uses the OpenRouter key and region from Intelligence.",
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
        self.advance(Step::Saving, cx);
        let generation = self.generation;
        cx.spawn(async move |this, cx| {
            let result = match reply {
                Ok(reply) => reply.receive().await,
                Err(error) => Err(error),
            };
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.status = saved.into();
                        if this.generation == generation {
                            match part {
                                Saved::Choice => this.dirty_choice = false,
                                Saved::Card { inline: false, .. } => {
                                    this.dirty_card = false;
                                    this.secret
                                        .update(cx, |input, cx| input.set_text(String::new(), cx));
                                }
                                Saved::Card { inline: true, .. } => {}
                                Saved::Effort => {}
                            }
                        }
                        if let Saved::Card {
                            provider,
                            wrote_secret,
                            ..
                        } = part
                        {
                            let sent = this.submitted_keys.remove(&(this.kind, provider));
                            if let Some(input) = this.keys.get(&(this.kind, provider)).cloned()
                                && let Some(sent) = sent
                                && input.read(cx).buffer.text.trim() == sent
                            {
                                input.update(cx, |input, cx| input.set_text(String::new(), cx));
                            }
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
                        this.advance(Step::Done(Some(ReloadRestore::None)), cx);
                    }
                    Err(error) => {
                        let gateway_key = this.kind == ProviderKind::Llm
                            && matches!(
                                part,
                                Saved::Card {
                                    provider: litellm::PROVIDER,
                                    wrote_secret: true,
                                    ..
                                }
                            );
                        this.status = if gateway_key
                            || matches!(part, Saved::Card { inline: true, .. })
                        {
                            error.to_string()
                        } else {
                            format!(
                                "{error}. Draft retained; reload to resolve a concurrent change."
                            )
                        };
                        if let Saved::Card {
                            provider,
                            wrote_secret: true,
                            inline,
                        } = part
                            && (inline || gateway_key)
                        {
                            this.submitted_keys.remove(&(this.kind, provider));
                            let rev = this
                                .secret_revisions
                                .entry((this.kind, provider.to_owned()))
                                .or_insert(0);
                            *rev = rev.wrapping_add(1);
                            this.advance(Step::Done(Some(ReloadRestore::PreserveDirtyCard)), cx);
                        } else {
                            this.advance(Step::Done(None), cx);
                        }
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
            if active.provider_id == "chatgpt" {
                self.chatgpt_connect_account = None;
                if let ConnectPhase::SaveRetry { pending, .. } = active.phase {
                    self.abandon_chatgpt_grant(pending.encoded, cx);
                }
            }
            self.subscription_input
                .update(cx, |input, cx| input.set_text(String::new(), cx));
            self.subscription_secret_input
                .update(cx, |input, cx| input.set_text(String::new(), cx));
            cx.notify();
        }
    }

    fn reconnect_from_banner(&mut self, provider_id: &'static str, cx: &mut Context<Self>) {
        self.expand_card_for_subscription(provider_id, cx);
        if self.subscription_card_visible_and_expanded(provider_id, cx) {
            let name = subscription::provider_display_name(provider_id);
            self.search
                .update(cx, |input, cx| input.set_text(name.into(), cx));
        }
        self.reconnect_subscription(provider_id, cx);
    }

    fn abandon_chatgpt_grant(&mut self, encoded: String, cx: &mut Context<Self>) {
        let Some(credential) = subscription::parse(&encoded) else {
            return;
        };
        let services = self.services.clone();
        let endpoints = self.oauth_endpoints.clone();
        let Some(reply) = crate::log_err!(self.services.runtime.service(move |_| async move {
            Ok(subscription::chatgpt_plan::abandon(&services, &credential, &endpoints).await)
        })) else {
            return;
        };
        let status = self.status.clone();
        cx.spawn(async move |this, cx| {
            if let Ok(outcome) = reply.receive().await {
                let _ = this.update(cx, |this, cx| {
                    if this.subscription_connect.is_none() && this.status == status {
                        this.status = format!("ChatGPT sign-in cancelled. {outcome}");
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn expand_card_for_subscription(&mut self, provider_id: &'static str, cx: &mut Context<Self>) {
        let target = subscription_card_host(provider_id, true);
        if (self.expanded == Some(target) && !self.address_open)
            || self.has_unsaved_card_edits(cx)
            || self.operation.is_some()
        {
            return;
        }
        self.expanded = Some(target);
        self.address_open = false;
        self.restore_card(cx);
    }

    fn reconnect_subscription(&mut self, provider_id: &'static str, cx: &mut Context<Self>) {
        if provider_id == "chatgpt" {
            self.start_chatgpt_connect(self.chatgpt_active.clone(), cx);
        } else {
            self.start_subscription_connect(provider_id, cx);
        }
    }

    fn start_chatgpt_connect(&mut self, account: Option<String>, cx: &mut Context<Self>) {
        self.chatgpt_connect_account = Some(account);
        self.start_subscription_connect("chatgpt", cx);
    }

    fn start_subscription_connect(&mut self, provider_id: &'static str, cx: &mut Context<Self>) {
        let chatgpt_account = self
            .chatgpt_connect_account
            .clone()
            .unwrap_or_else(|| self.chatgpt_active.clone());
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
            let account = chatgpt_account;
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
                    let account = account
                        .as_deref()
                        .and_then(|client_id| registration.account(client_id));
                    let session =
                        subscription::chatgpt_plan::start(&registration, account, server.port());
                    Ok((server, session))
                });
            cx.spawn(async move |this, cx| {
                let started = match bind_reply {
                    Ok(reply) => reply.receive().await,
                    Err(error) => Err(error),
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
        let abandoned = pending.encoded.clone();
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
                        if provider_id == "chatgpt" {
                            this.chatgpt_connect_account = None;
                            this.abandon_chatgpt_grant(abandoned, cx);
                        }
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
                let plan = session.plan.is_some();
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => Err(ServiceError::Cancelled),
                    _ = exchange_cancel.cancelled(), if !plan => Err(ServiceError::Cancelled),
                    result = async {
                        let credential = if plan {
                            let credential = subscription::complete_chatgpt_plan_connect(
                                &plan_services,
                                &session,
                                &raw_input,
                                &endpoints,
                            )
                            .await?;
                            if exchange_cancel.is_cancelled() {
                                subscription::chatgpt_plan::abandon(
                                    &plan_services,
                                    &credential,
                                    &endpoints,
                                )
                                .await;
                                return Err(ServiceError::Cancelled);
                            }
                            credential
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
        let endpoints = self.oauth_endpoints.clone();
        let reply = self.services.runtime.service(move |_| async move {
            Ok(if provider_id == "chatgpt" {
                subscription::commit_chatgpt_credential(&services, pending, &cancel, &endpoints)
                    .await
            } else {
                subscription::commit_subscription_credential(
                    &services,
                    provider_id,
                    pending,
                    &cancel,
                )
                .await
                .map(|()| None)
            })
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
                Ok(notice) => {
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
                        if provider_id == "chatgpt" {
                            this.chatgpt_connect_account = None;
                        }
                        let name = subscription::provider_display_name(provider_id);
                        this.status =
                            notice.unwrap_or_else(|| format!("Connected {name} subscription."));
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
            Ok(if provider_id == "chatgpt" {
                subscription::disconnect_chatgpt_credential(&services, is_active, &endpoints).await
            } else {
                (
                    subscription::disconnect_subscription_credential(
                        &services,
                        provider_id,
                        is_active,
                    )
                    .await,
                    true,
                )
            })
        });
        self.advance(Step::Saving, cx);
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
                match result {
                    Ok(()) => {
                        this.subscription_states
                            .insert(provider_id, SubscriptionStatus::Disconnected);
                        this.bump_subscription_state_epoch(provider_id);
                        this.fetched_models
                            .remove(&(ProviderKind::Llm, provider_id.to_owned()));
                        if this.draft == Some(provider_id) {
                            this.advance(Step::Unqueue, cx);
                            this.restore_choice(cx);
                        } else if is_active
                            && this.draft.is_none()
                            && this.model.read(cx).buffer.marked.is_none()
                        {
                            this.advance(Step::Unqueue, cx);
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
                        this.advance(Step::Done(Some(ReloadRestore::PreserveDirtyCard)), cx);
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
                                this.advance(Step::Unqueue, cx);
                                this.restore_choice(cx);
                            } else if is_active
                                && this.draft.is_none()
                                && this.model.read(cx).buffer.marked.is_none()
                            {
                                this.advance(Step::Unqueue, cx);
                                this.dirty_choice = false;
                            }
                            this.advance(Step::Done(Some(ReloadRestore::PreserveDirtyCard)), cx);
                        } else {
                            this.advance(Step::Done(None), cx);
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn add_provider(&mut self, provider: &'static str, cx: &mut Context<Self>) {
        self.drop_draft(cx);
        if self.has_unsaved_card_edits(cx) {
            self.status = "Press Return to save the provider, or clear the API key field.".into();
            cx.notify();
            return;
        }
        self.adding = Some(provider);
        self.expanded = Some(provider);
        self.address_open = true;
        self.status.clear();
        self.restore_card(cx);
        cx.notify();
    }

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
        _cx: &gpui::App,
    ) -> bool {
        let Some(expanded_id) = self.expanded else {
            return false;
        };
        if expanded_id != provider_id
            && (self.address_open
                || subscription::subscription_twin_id(expanded_id) != Some(provider_id))
        {
            return false;
        }
        catalog(self.kind)
            .iter()
            .any(|info| info.id == expanded_id && !info.built_in)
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
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .flex_basis(px(150.))
                            .min_w_0()
                            .flex()
                            .items_start()
                            .gap_2()
                            .child(div().pt(px(2.)).child(controls::icon(
                                "product/TriangleAlertIcon.svg",
                                16.,
                                colors.alert_foreground,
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
                            this.reconnect_from_banner(provider_id, cx)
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
        let chatgpt_label = (id == "chatgpt")
            .then_some(self.chatgpt_active.as_deref())
            .flatten()
            .and_then(|active| {
                self.chatgpt_accounts
                    .iter()
                    .find(|(client_id, _)| client_id == active)
            })
            .map(|(_, label)| label.clone());

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(controls::description(subscription_description(id), colors))
            .when_some(active_flow, |view, flow| {
                view.child(self.render_connect_flow(flow, colors, cx))
            })
            .when(active_flow.is_none(), |view| match state {
                SubscriptionStatus::Disconnected if id == "chatgpt" && !self.chatgpt_accounts.is_empty() => view.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_2()
                        .children(self.chatgpt_accounts.iter().enumerate().map(
                            |(index, (client_id, label))| {
                                let client_id = client_id.clone();
                                outline_pill_button_with_icon(
                                    SharedString::from(format!("subscription-connect-{id}-{index}")),
                                    provider_logo(info, 12., colors),
                                    format!("Continue as {label}"),
                                    !self.has_pending_subscription_save(),
                                    colors,
                                    Some(Box::new(cx.listener(move |this, _, _, cx| {
                                        this.start_chatgpt_connect(Some(client_id.clone()), cx);
                                    }))),
                                )
                            },
                        ))
                        .child(outline_pill_button(
                            SharedString::from(format!("subscription-connect-{id}-new")),
                            "Use another account",
                            !self.has_pending_subscription_save(),
                            colors,
                            Some(Box::new(cx.listener(move |this, _, _, cx| {
                                this.start_chatgpt_connect(None, cx);
                            }))),
                        )),
                ),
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
                                .flex_wrap()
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
                                .min_w_0()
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
                                        .min_w_0()
                                        .text_xs()
                                        .text_color(colors.muted_foreground)
                                        .child(match &chatgpt_label {
                                            Some(label) => format!("Connected as {label}."),
                                            None => format!("Connected with your {name} subscription."),
                                        }),
                                ),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .flex()
                                .flex_wrap()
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
                                        this.reconnect_subscription(id, cx);
                                    }))),
                                ))
                                .when(chatgpt_label.is_some(), |row| {
                                    row.child(outline_pill_button(
                                        SharedString::from(format!("subscription-switch-{id}")),
                                        "Use another account",
                                        can_mutate,
                                        colors,
                                        Some(Box::new(cx.listener(move |this, _, _, cx| {
                                            this.start_chatgpt_connect(None, cx);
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
                                        this.reconnect_subscription(id, cx);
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
                                        colors.alert_foreground,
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
                                .flex_wrap()
                                .items_center()
                                .gap_2()
                                .child(primary_pill_button(
                                    SharedString::from(format!("subscription-reconnect-{id}")),
                                    format!("Reconnect {name}"),
                                    can_mutate,
                                    colors,
                                    Some(Box::new(cx.listener(move |this, _, _, cx| {
                                        this.reconnect_subscription(id, cx);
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
                            .text_color(colors.alert_foreground)
                            .child(err),
                    )
                })
                .child(
                    div()
                        .flex()
                        .flex_wrap()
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
                                .text_color(colors.alert_foreground)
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
                            .flex_wrap()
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
                                .text_color(colors.alert_foreground)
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
                                .text_color(colors.alert_foreground)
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
                        .flex_wrap()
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
                            .text_color(colors.alert_foreground)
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

    fn connected(&self, info: &ProviderInfo) -> bool {
        if self.kind == ProviderKind::Stt && info.id == litellm::PROVIDER {
            return !self.discovery_base(info.id).is_empty();
        }
        let Some(snapshot) = self.snapshot.as_ref() else {
            return false;
        };
        snapshot.provider_config_value(self.kind, info.id).is_some()
            && if info.needs_api_key {
                snapshot
                    .keyed
                    .contains(&format!("ai_provider:{}:{}", self.kind.key(), info.id))
            } else {
                !self.stored_base(info.id).is_empty()
            }
    }

    fn address_visible(&self, info: &ProviderInfo) -> bool {
        self.expanded == Some(info.id)
            && (self.address_open
                || self.adding == Some(info.id)
                || (self.kind == ProviderKind::Llm
                    && subscription::subscription_twin_id(info.id).is_none())
                || self.kind == ProviderKind::Stt)
    }

    fn subscription_visible(&self, info: &ProviderInfo) -> bool {
        let host = subscription_card_host(info.id, true);
        self.expanded == Some(host) && (host == info.id || !self.address_open)
    }

    fn toggle_address(&mut self, provider: &'static str, cx: &mut Context<Self>) {
        if self.expanded == Some(provider) && !self.address_open && self.adding.is_none() {
            let twin_open = self.kind == ProviderKind::Llm
                && subscription::subscription_twin_id(provider).is_some();
            if twin_open {
                self.address_open = true;
                self.restore_card(cx);
                cx.notify();
                return;
            }
        }
        self.toggle_card(provider, cx);
        self.address_open = self.expanded == Some(provider);
        cx.notify();
    }

    fn toggle_subscription(&mut self, provider: &'static str, cx: &mut Context<Self>) {
        let host = subscription_card_host(provider, true);
        if host != provider && self.expanded == Some(host) && self.address_open {
            if self.has_unsaved_card_edits(cx) {
                self.status =
                    "Press Return to save the provider, or clear the API key field.".into();
            } else {
                self.address_open = false;
            }
            cx.notify();
            return;
        }
        let before = self.expanded;
        self.toggle_card(host, cx);
        if self.expanded != before {
            self.address_open = false;
        }
        cx.notify();
    }

    fn save_key(&mut self, provider: &'static str, cx: &mut Context<Self>) {
        let Some(input) = self.keys.get(&(self.kind, provider)).cloned() else {
            return;
        };
        let secret = input.read(cx).buffer.text.trim().to_owned();
        if secret.is_empty() || self.card_managed(provider) {
            return;
        }
        let base = self.stored_base(provider);
        self.store_provider(provider, base, secret, false, true, cx);
    }

    fn remove_key(&mut self, provider: &'static str, cx: &mut Context<Self>) {
        if self.card_managed(provider) {
            return;
        }
        let inline = !(self.kind == ProviderKind::Llm && provider == litellm::PROVIDER);
        if !inline && self.has_unsaved_card_edits(cx) {
            self.status = "Save or undo the gateway changes before removing the key.".into();
            cx.notify();
            return;
        }
        let base = self.stored_base(provider);
        self.store_provider(provider, base, String::new(), true, inline, cx);
    }

    fn typed_key(&self, cx: &gpui::App) -> bool {
        self.keys.iter().any(|((kind, _), input)| {
            let input = input.read(cx);
            *kind == self.kind && (!input.buffer.text.is_empty() || input.buffer.marked.is_some())
        })
    }

    fn row_listed(&self, info: &ProviderInfo, query: &str, cx: &gpui::App) -> bool {
        query.is_empty()
            || info.name.to_lowercase().contains(query)
            || info.id.contains(query)
            || self.adding == Some(info.id)
            || self.expanded == Some(info.id)
            || self
                .subscription_connect
                .as_ref()
                .is_some_and(|flow| flow.provider_id == info.id)
            || self.keys.get(&(self.kind, info.id)).is_some_and(|input| {
                let input = input.read(cx);
                !input.buffer.text.is_empty() || input.buffer.marked.is_some()
            })
    }

    fn key_rows(&self) -> Vec<&'static ProviderInfo> {
        let (mut connected, rest): (Vec<_>, Vec<_>) = catalog(self.kind)
            .iter()
            .filter(|info| key_row(info))
            .partition(|info| self.connected(info));
        connected.extend(rest);
        connected
    }

    fn key_row_view(
        &self,
        info: &'static ProviderInfo,
        colors: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let id = info.id;
        let base_url = crate::i18n::t_resolved("Base URL", cx);
        let api_key = crate::i18n::t_resolved("API Key", cx);
        let key_saved = crate::i18n::t_resolved("Key saved", cx);
        let remove_key = crate::i18n::t_resolved("Remove key", cx);
        let save = crate::i18n::t_resolved("Save", cx);
        let discard = crate::i18n::t_resolved("Discard", cx);
        let connected = self.connected(info);
        let managed = self.card_managed(id);
        let inline = inline_key(info);
        let openrouter_shareable = id == openrouter::PROVIDER && self.openrouter_shareable();
        let narrow =
            window.viewport_size().width < px(if openrouter_shareable { 1100. } else { 760. });
        let open = self.address_visible(info);
        let saving = self.operation == Some(Operation::Saving);
        let typed = self
            .keys
            .get(&(self.kind, id))
            .is_some_and(|input| !input.read(cx).buffer.text.trim().is_empty());
        let drafted = self.keys.get(&(self.kind, id)).is_some_and(|input| {
            let input = input.read(cx);
            !input.buffer.text.is_empty() || input.buffer.marked.is_some()
        });
        let openrouter_voice_shared = id == openrouter::PROVIDER
            && self.kind == ProviderKind::Stt
            && openrouter::shares_intelligence(&self.openrouter_rows().1);
        let detail: Option<SharedString> = if managed {
            None
        } else if id == openrouter::PROVIDER {
            self.openrouter_detail(connected, openrouter_voice_shared, openrouter_shareable, cx)
        } else if id == litellm::PROVIDER {
            Some(
                match (self.kind, connected) {
                    (ProviderKind::Stt, true) => "Uses the LiteLLM gateway and key saved in Intelligence. After recording, your gateway receives the meeting audio, language and hints such as the meeting title, participant names and dictionary terms.".into(),
                    (ProviderKind::Stt, false) => litellm::NEEDS_GATEWAY.into(),
                    (ProviderKind::Llm, true) => host_of(&self.stored_base(id)).into(),
                    (ProviderKind::Llm, false) => "Enter your LiteLLM proxy URL, including any path prefix, and a virtual key if your gateway needs one. The key is sent only to this gateway. Your gateway receives chat or summary context, including messages, notes, transcripts, participants and dictionary terms.".into(),
                },
            )
        } else if connected && !inline && !info.needs_api_key {
            Some(host_of(&self.stored_base(id)).into())
        } else if connected {
            Some(key_saved.text.into())
        } else if id == "scaleway" {
            Some(
                match self.kind {
                    ProviderKind::Stt => "Anarlog uses your API key to list models at api.scaleway.ai. During and after recording, Scaleway receives audio, language and hints such as the meeting title, participant names and dictionary terms.",
                    ProviderKind::Llm => "Anarlog uses your API key to list models at api.scaleway.ai. Scaleway receives chat or summary context, including messages, notes, transcripts, participants and dictionary terms. Chat tools can also send other meetings, contacts and calendar events.",
                }
                .into(),
            )
        } else if self.kind == ProviderKind::Stt {
            provider_catalog::stt_description(id).map(SharedString::from)
        } else {
            None
        };
        let address_button = (!info.base_url.is_empty() && inline && !managed).then(|| {
            div()
                .id(SharedString::from(format!("provider-address-{id}")))
                .debug_selector(move || format!("provider-address-{id}"))
                .a11y_button(base_url.text)
                .a11y_language(base_url.locale)
                .a11y_press_when_uncovered()
                .aria_expanded(open)
                .size(px(28.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded(radius::FULL)
                .cursor_pointer()
                .when(open, |view| view.bg(colors.accent))
                .hover(|style| style.bg(colors.accent))
                .child(controls::icon(
                    "product/MoreHorizontalIcon.svg",
                    14.,
                    colors.muted_foreground,
                ))
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_address(id, cx)))
        });
        let voice_gateway = self.kind == ProviderKind::Stt && id == litellm::PROVIDER;
        let card_edited = self.has_unsaved_card_edits(cx);
        let gateway_key = self.kind == ProviderKind::Llm
            && id == litellm::PROVIDER
            && !managed
            && self.adding != Some(id)
            && self.snapshot.as_ref().is_some_and(|snapshot| {
                snapshot
                    .keyed
                    .contains(&format!("ai_provider:llm:{}", litellm::PROVIDER))
            });
        let removable = inline && connected && !drafted;
        let control: Option<gpui::AnyElement> = if managed || voice_gateway {
            None
        } else if removable {
            let remove = if openrouter_voice_shared {
                crate::i18n::t_resolved("Disconnect", cx)
            } else {
                remove_key
            };
            Some(
                controls::wrapping_label(
                    Button::new(
                        SharedString::from(format!("provider-remove-{id}")),
                        ButtonVariant::Outline,
                        colors,
                    ),
                    remove.text,
                )
                .rounded(radius::WRAPPING_FIELD)
                .a11y_language(remove.locale)
                .disabled(saving)
                .debug_selector(move || format!("provider-remove-{id}"))
                .on_click(cx.listener(move |this, _, _, cx| this.remove_key(id, cx)))
                .into_any_element(),
            )
        } else if inline {
            let share = crate::i18n::t_resolved("Use Intelligence key", cx);
            let locale = crate::i18n::t_resolved("API key", cx).locale;
            self.keys.get(&(self.kind, id)).map(|input| {
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .when(openrouter_shareable, |view| view.flex_wrap())
                    .when(openrouter_shareable && !typed, |view| {
                        view.child(
                            controls::wrapping_label(
                                Button::new(
                                    "provider-share-openrouter",
                                    ButtonVariant::Outline,
                                    colors,
                                ),
                                share.text,
                            )
                            .rounded(radius::WRAPPING_FIELD)
                            .a11y_language(share.locale)
                            .disabled(saving)
                            .debug_selector(|| "provider-share-openrouter".into())
                            .on_click(cx.listener(|this, _, _, cx| this.share_openrouter_key(cx))),
                        )
                    })
                    .when(typed, |view| {
                        view.child(
                            Button::new(
                                SharedString::from(format!("provider-save-{id}")),
                                ButtonVariant::Primary,
                                colors,
                            )
                            .label(save.text)
                            .a11y_language(save.locale)
                            .disabled(saving)
                            .debug_selector(move || format!("provider-save-{id}"))
                            .on_click(cx.listener(move |this, _, _, cx| this.save_key(id, cx))),
                        )
                    })
                    .when(narrow, |view| view.flex_1().min_w_0())
                    .child(
                        field_frame(input, locale, window, colors, cx)
                            .id(SharedString::from(format!("provider-key-{id}")))
                            .debug_selector(move || format!("provider-key-{id}"))
                            .when_else(
                                narrow,
                                |field| {
                                    field
                                        .flex_1()
                                        .flex_basis(px(controls::CONTROL_WIDTH / 2.))
                                        .min_w_0()
                                },
                                |field| field.w(px(224.)),
                            ),
                    )
                    .into_any_element()
            })
        } else {
            let adding = self.adding == Some(id);
            let label = if adding {
                "Cancel"
            } else if connected {
                if open { "Done" } else { "Edit" }
            } else {
                "Set up"
            };
            let label = crate::i18n::t_resolved(label, cx);
            Some(
                Button::new(
                    SharedString::from(format!("provider-action-{id}")),
                    ButtonVariant::Outline,
                    colors,
                )
                .label(label.text)
                .a11y_language(label.locale)
                .debug_selector(move || format!("provider-action-{id}"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.adding == Some(id) {
                        this.drop_draft(cx);
                    } else if this.connected_by_id(id) || this.expanded == Some(id) {
                        this.toggle_address(id, cx);
                    } else {
                        this.add_provider(id, cx);
                    }
                }))
                .into_any_element(),
            )
        };
        let (control, address_button, below) = if narrow && inline && control.is_some() {
            let below = div()
                .pl(px(52.))
                .pr_4()
                .pb_3()
                .flex()
                .items_end()
                .when(removable, |view| view.flex_wrap())
                .gap_3()
                .children(control)
                .children(address_button.map(|button| button.my(px(2.))));
            (None, None, Some(below))
        } else {
            (control, address_button, None)
        };
        let info_width = if inline {
            0.
        } else if id == litellm::PROVIDER && !connected {
            200.
        } else {
            84.
        };
        let summary = div()
            .flex_1()
            .flex_basis(px(info_width))
            .min_w_0()
            .flex()
            .items_center()
            .gap_3()
            .child(provider_icon(info, connected, colors, cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_x_2()
                            .gap_y_1()
                            .child(
                                div()
                                    .min_w_0()
                                    .text_sm()
                                    .line_height(px(20.))
                                    .font_weight(crate::ui::theme::MEDIUM)
                                    .child(info.name),
                            )
                            .when_some(info.badge, |view, badge| {
                                view.child(row_tag(badge, colors))
                            }),
                    )
                    .when_some(detail, |view, detail| {
                        let locale = if detail == key_saved.text {
                            key_saved.locale
                        } else {
                            crate::i18n::SOURCE_LOCALE
                        };
                        view.child(controls::description(detail, colors).a11y_language(locale))
                    })
                    .when(managed, |view| {
                        view.child(controls::lock_note(
                            SharedString::from(format!("lock:provider-{id}")),
                            crate::i18n::t_resolved("Set by your IT administrator", cx),
                            colors,
                        ))
                    }),
            );
        div()
            .id(SharedString::from(format!("provider-card-{id}")))
            .debug_selector(move || format!("provider-card-{id}"))
            .a11y_group(gpui::Role::Group, info.name)
            .flex()
            .flex_col()
            .child(
                div()
                    .min_h(px(60.))
                    .px_4()
                    .py_3()
                    .flex()
                    .when(!inline, |row| row.flex_wrap())
                    .items_center()
                    .gap_3()
                    .child(summary)
                    .children(control)
                    .children(address_button),
            )
            .children(below)
            .when(open, |view| {
                view.child(
                    div()
                        .px_4()
                        .pb_4()
                        .pl(px(48.))
                        .flex()
                        .flex_col()
                        .gap_3()
                        .when(info.needs_base_url || !info.base_url.is_empty(), |view| {
                            view.child(field(
                                base_url,
                                &self.base,
                                window,
                                colors,
                                cx,
                            ))
                        })
                        .when(info.shows_api_key() && !inline, |view| {
                            view.child(field(
                                api_key,
                                &self.secret,
                                window,
                                colors,
                                cx,
                            ))
                        })
                        .when(!managed && self.adding != Some(id) && card_edited, |view| {
                            view.child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .justify_end()
                                    .gap_2()
                                    .child(
                                        Button::new("provider-address-discard", ButtonVariant::Outline, colors)
                                            .label(discard.text)
                                            .a11y_language(discard.locale)
                                            .disabled(saving)
                                            .debug_selector(|| "provider-address-discard".into())
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.restore_card(cx);
                                                this.status.clear();
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("provider-address-save", ButtonVariant::Primary, colors)
                                            .label(save.text)
                                            .a11y_language(save.locale)
                                            .disabled(self.busy(cx))
                                            .debug_selector(|| "provider-address-save".into())
                                            .on_click(cx.listener(|this, _, _, cx| this.save_provider(cx))),
                                    ),
                            )
                        })
                        .when(gateway_key, |view| {
                            view.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .child(div().flex_1().min_w_0().child(
                                        controls::description(
                                            "Removing the saved virtual key also stops Voice from using it. This gateway is then called without a key.",
                                            colors,
                                        ),
                                    ))
                                    .child(
                                        Button::new(
                                            "provider-remove-litellm",
                                            ButtonVariant::Outline,
                                            colors,
                                        )
                                        .label(remove_key.text)
                                        .a11y_language(remove_key.locale)
                                        .disabled(saving || card_edited)
                                        .debug_selector(|| "provider-remove-litellm".into())
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.remove_key(id, cx)
                                        })),
                                    ),
                            )
                        })
                        .when(self.adding == Some(id), |view| {
                            view.child(
                                div().flex().justify_end().child(
                                    Button::new("adding-save", ButtonVariant::Primary, colors)
                                        .label(save.text)
                                        .a11y_language(save.locale)
                                        .debug_selector(|| "adding-save".into())
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.save_provider(cx)),
                                        ),
                                ),
                            )
                        }),
                )
            })
    }

    fn openrouter_detail(
        &self,
        connected: bool,
        voice_shared: bool,
        shareable: bool,
        cx: &gpui::App,
    ) -> Option<SharedString> {
        const AUDIO: &str = "After recording, OpenRouter and the model's provider receive the meeting audio, its language and, for some models, dictionary terms.";
        let (llm, stt) = self.openrouter_rows();
        let llm_official = openrouter::official_endpoint(openrouter::row_base(&llm)).is_some();
        let text = match self.kind {
            ProviderKind::Stt if connected && voice_shared => format!(
                "Uses the key and region from Intelligence ({}). {AUDIO}",
                host_of(&openrouter::base(self.kind, &llm, &stt))
            ),
            ProviderKind::Stt if connected => crate::i18n::t("Key saved", cx).to_owned(),
            ProviderKind::Stt if voice_shared && !llm_official => openrouter::NOT_OFFICIAL.into(),
            ProviderKind::Stt if shareable => {
                format!("Use the key from Intelligence, or enter a separate key that Voice alone uses. {AUDIO}")
            }
            ProviderKind::Stt
                if self
                    .openrouter_voice_save(&self.stored_base(openrouter::PROVIDER), true, false)
                    .new_connection =>
            {
                format!("A key saved here also connects OpenRouter for Intelligence, so one key serves both. {AUDIO}")
            }
            ProviderKind::Stt => format!("A key saved here is used by Voice alone. {AUDIO}"),
            ProviderKind::Llm if connected && openrouter::shares_intelligence(&stt) && llm_official => {
                "Key saved. Voice also uses this key and region.".into()
            }
            ProviderKind::Llm if connected => crate::i18n::t("Key saved", cx).to_owned(),
            ProviderKind::Llm => "The model list shows what your key's guardrails, privacy and region settings allow. For a regional workspace, set https://eu.openrouter.ai/api/v1 or https://us.openrouter.ai/api/v1 as the base URL under ⋯ before entering your key. OpenRouter and the model's provider receive chat or summary context, including messages, notes, transcripts, participants and dictionary terms.".into(),
        };
        Some(text.into())
    }

    fn connected_by_id(&self, provider: &str) -> bool {
        catalog(self.kind)
            .iter()
            .find(|info| info.id == provider)
            .is_some_and(|info| self.connected(info))
    }

    fn subscription_row(
        &self,
        info: &'static ProviderInfo,
        window: &Window,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let id = info.id;
        let open = self.subscription_visible(info);
        let narrow = window.viewport_size().width < px(640.);
        let status = self.subscription_state(id);
        let connected = !matches!(
            status,
            SubscriptionStatus::Disconnected
                | SubscriptionStatus::CleanupRequired
                | SubscriptionStatus::NeedsReauth(_)
        );
        let tag: Option<(&'static str, bool)> = match status {
            SubscriptionStatus::NeedsReauth(_) => Some(("Reconnect", true)),
            SubscriptionStatus::CleanupRequired => Some(("Cleanup required", true)),
            SubscriptionStatus::Disconnected => None,
            _ => Some(("Connected", false)),
        };
        div()
            .id(SharedString::from(format!("provider-card-{id}")))
            .debug_selector(move || format!("provider-card-{id}"))
            .flex()
            .flex_col()
            .child(
                div()
                    .id(SharedString::from(format!("provider-header-{id}")))
                    .a11y_button(info.name)
                    .aria_expanded(open)
                    .min_h(px(60.))
                    .px_4()
                    .py_3()
                    .flex()
                    .items_center()
                    .gap_3()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_subscription(id, cx)))
                    .child(provider_icon(info, connected, colors, cx))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_x_2()
                            .gap_y_1()
                            .child(
                                div()
                                    .min_w_0()
                                    .text_sm()
                                    .line_height(px(20.))
                                    .font_weight(crate::ui::theme::MEDIUM)
                                    .child(info.name),
                            )
                            .when_some(info.badge, |view, badge| view.child(row_tag(badge, colors)))
                            .when_some(tag, |view, (label, alert)| {
                                view.child(
                                    div()
                                        .px_2()
                                        .rounded(radius::FULL)
                                        .border_1()
                                        .border_color(if alert {
                                            colors.destructive.opacity(0.5)
                                        } else {
                                            colors.border
                                        })
                                        .text_xs()
                                        .text_color(if alert {
                                            colors.alert_foreground
                                        } else {
                                            colors.muted_foreground
                                        })
                                        .child(label),
                                )
                            }),
                    )
                    .child(controls::icon(
                        if open {
                            "ArrowUp01Icon.svg"
                        } else {
                            "ArrowDown01Icon.svg"
                        },
                        16.,
                        colors.muted_foreground,
                    )),
            )
            .when(open, |view| {
                view.child(
                    div()
                        .px_4()
                        .pb_4()
                        .when(!narrow, |view| view.pl(px(48.)))
                        .child(self.render_subscription_section(info, colors, cx)),
                )
            })
    }
}

type PickerGroup = (
    &'static ProviderInfo,
    Vec<(String, String, Option<SharedString>)>,
    bool,
);

const EFFORTS: [(&str, &str); 4] = [
    ("default", "Default"),
    ("low", "Low"),
    ("medium", "Medium"),
    ("high", "High"),
];

pub(super) fn stepped(index: Option<usize>, step: isize, len: usize) -> Option<usize> {
    let last = len.checked_sub(1)?;
    Some(match index {
        Some(index) => index.saturating_add_signed(step).min(last),
        None if step < 0 => last,
        None => 0,
    })
}

async fn store_inline_key<F, Fut>(
    kind: ProviderKind,
    provider: &'static str,
    secret: String,
    remove: bool,
    keep_existing: Option<&'static str>,
    reader: crate::meeting::config::SecretResolver,
    writer: crate::meeting::subscription::SecretWriter,
    apply: F,
) -> Result<()>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<()>>,
{
    if remove {
        apply().await.map_err(|_| {
            failure("Settings couldn't be updated, so the API key was not removed. Press Remove key to try again.")
        })?;
        return writer(kind, provider.to_owned(), String::new())
            .await
            .map_err(|_| {
                failure("Couldn't remove the API key from the system keyring, so Anarlog can still use it. Press Remove key to try again.")
            });
    }
    let previous = reader(kind, provider.to_owned())
        .await
        .map_err(|_| failure("Couldn't read the system keyring. Nothing was changed."))?;
    if let Some(refusal) = keep_existing
        && previous
            .as_deref()
            .is_some_and(|key| !key.trim().is_empty())
    {
        return Err(failure(refusal));
    }
    writer(kind, provider.to_owned(), secret.clone())
        .await
        .map_err(|_| {
            failure("Couldn't save the API key to the system keyring. Nothing was changed.")
        })?;
    if apply().await.is_ok() {
        return Ok(());
    }
    match reader(kind, provider.to_owned()).await {
        Err(_) => {
            return Err(failure(
                "Settings couldn't be updated, and the system keyring couldn't be checked, so it may still hold the new API key. Press Save to try again.",
            ));
        }
        Ok(None) => {
            return Err(failure(
                "Settings couldn't be updated, and the API key is no longer in the system keyring. Press Save to try again.",
            ));
        }
        Ok(Some(current)) if current != secret => {
            return Err(failure(
                "Settings couldn't be updated, and another API key was saved meanwhile. That key was kept; press Save to replace it.",
            ));
        }
        Ok(Some(_)) => {}
    }
    match writer(kind, provider.to_owned(), previous.unwrap_or_default()).await {
        Ok(()) => Err(failure(
            "Settings couldn't be updated, so the API key was not saved and the previous key was kept. Press Save to try again.",
        )),
        Err(_) => Err(failure(
            "The new API key is in the system keyring, but settings did not update. Press Save to finish.",
        )),
    }
}

fn key_row(info: &ProviderInfo) -> bool {
    !info.built_in && !info.subscription
}

fn inline_key(info: &ProviderInfo) -> bool {
    key_row(info) && info.needs_api_key && !info.needs_base_url
}

fn key_placeholder(provider: &str) -> Option<&'static str> {
    Some(match provider {
        "openai" | "deepseek" | "moonshot" | "siliconflow" | "dashscope" | "alibaba_cloud" => {
            "sk-…"
        }
        "anthropic" => "sk-ant-…",
        "google_generative_ai" => "AIza…",
        "openrouter" => "sk-or-…",
        "xai" => "xai-…",
        "groq" => "gsk_…",
        "cerebras" => "csk-…",
        "fireworks" => "fw_…",
        "elevenlabs" => "sk_…",
        _ => return None,
    })
}

fn key_texts(info: &ProviderInfo, cx: &gpui::App) -> (&'static str, String) {
    let key = crate::i18n::t("API key", cx);
    (
        key_placeholder(info.id).unwrap_or(key),
        format!("{} {key}", info.name),
    )
}

fn host_of(base: &str) -> String {
    reqwest::Url::parse(base)
        .ok()
        .and_then(|url| {
            url.host_str().map(|host| match url.port() {
                Some(port) => format!("{host}:{port}"),
                None => host.to_owned(),
            })
        })
        .unwrap_or_else(|| base.to_owned())
}

fn success(colors: &Theme) -> gpui::Hsla {
    if colors.background.l < 0.5 {
        gpui::rgb(0x34d399).into()
    } else {
        gpui::rgb(0x059669).into()
    }
}

fn check_badge(size: f32, ring: gpui::Hsla, colors: &Theme) -> Div {
    div()
        .absolute()
        .right(px(-size / 3.))
        .bottom(px(-size / 3.))
        .size(px(size))
        .rounded(radius::FULL)
        .border_2()
        .border_color(ring)
        .bg(success(colors))
        .flex()
        .items_center()
        .justify_center()
        .child(controls::icon(
            "product/CheckIconBold.svg",
            size * 0.55,
            colors.background,
        ))
}

fn provider_icon(
    info: &'static ProviderInfo,
    connected: bool,
    colors: &Theme,
    cx: &gpui::App,
) -> Div {
    let id = info.id;
    let saved = crate::i18n::t_resolved("Saved", cx);
    div()
        .relative()
        .size(px(20.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .child(provider_logo(info, 16., colors))
        .when(connected, |view| {
            view.child(
                div()
                    .id(SharedString::from(format!("provider-connected-{id}")))
                    .debug_selector(move || format!("provider-connected-{id}"))
                    .a11y_text(saved.text)
                    .a11y_language(saved.locale)
                    .absolute()
                    .inset_0()
                    .child(check_badge(14., colors.card, colors)),
            )
        })
}

fn selected_logo(info: &ProviderInfo, selected: bool, colors: &Theme) -> Div {
    div()
        .relative()
        .size(px(16.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .child(provider_logo(info, 14., colors))
        .when(selected, |view| {
            view.child(check_badge(12., colors.popover, colors))
        })
}

fn row_tag(text: &'static str, colors: &Theme) -> Div {
    div()
        .flex_shrink_0()
        .px(px(6.))
        .h(px(20.))
        .flex()
        .items_center()
        .rounded(radius::MD)
        .bg(colors.muted)
        .text_xs()
        .font_weight(FontWeight::NORMAL)
        .text_color(colors.muted_foreground)
        .child(text)
}

fn group(colors: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .rounded(radius::GROUP)
        .border_1()
        .border_color(colors.border)
        .bg(colors.card)
}

fn divided<E: IntoElement + Styled>(rows: Vec<E>, colors: &Theme) -> Vec<E> {
    rows.into_iter()
        .enumerate()
        .map(|(index, row)| {
            if index == 0 {
                row
            } else {
                row.border_t_1().border_color(colors.border)
            }
        })
        .collect()
}

type ClickHandler = Box<dyn Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static>;

fn primary_pill_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    enabled: bool,
    colors: &Theme,
    on_click: Option<ClickHandler>,
) -> Button {
    pill_button(
        id,
        ButtonVariant::Primary,
        None,
        label,
        enabled,
        colors,
        on_click,
    )
}

fn outline_pill_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    enabled: bool,
    colors: &Theme,
    on_click: Option<ClickHandler>,
) -> Button {
    pill_button(
        id,
        ButtonVariant::Outline,
        None,
        label,
        enabled,
        colors,
        on_click,
    )
}

fn outline_pill_button_with_icon(
    id: impl Into<gpui::ElementId>,
    leading: gpui::AnyElement,
    label: impl Into<SharedString>,
    enabled: bool,
    colors: &Theme,
    on_click: Option<ClickHandler>,
) -> Button {
    pill_button(
        id,
        ButtonVariant::Outline,
        Some(leading),
        label,
        enabled,
        colors,
        on_click,
    )
}

fn pill_button(
    id: impl Into<gpui::ElementId>,
    variant: ButtonVariant,
    leading: Option<gpui::AnyElement>,
    label: impl Into<SharedString>,
    enabled: bool,
    colors: &Theme,
    on_click: Option<ClickHandler>,
) -> Button {
    let id: gpui::ElementId = id.into();
    let selector = id.to_string();
    controls::wrapping_label(
        Button::new(id, variant, colors)
            .debug_selector(move || selector.clone())
            .when_some(leading, |button, icon| button.child(icon)),
        label,
    )
    .rounded(radius::WRAPPING_FIELD)
    .a11y_disabled(!enabled)
    .disabled(!enabled)
    .when_some(on_click.filter(|_| enabled), |button, on_click| {
        button.on_click(on_click)
    })
}

fn ghost_pill_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    enabled: bool,
    colors: &Theme,
    on_click: Option<ClickHandler>,
) -> Button {
    pill_button(
        id,
        ButtonVariant::Muted,
        None,
        label,
        enabled,
        colors,
        on_click,
    )
}

fn destructive_ghost_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    enabled: bool,
    colors: &Theme,
    on_click: Option<ClickHandler>,
) -> Button {
    pill_button(
        id,
        ButtonVariant::GhostDestructive,
        None,
        label,
        enabled,
        colors,
        on_click,
    )
}

const FIELD_RADIUS: gpui::Pixels = px(10.);

fn field_frame(
    input: &Entity<TextInput>,
    locale: &'static str,
    window: &Window,
    colors: &Theme,
    cx: &gpui::App,
) -> Div {
    let focused = input.focus_handle(cx).is_focused(window);
    div()
        .h(px(32.))
        .px(px(10.))
        .flex()
        .flex_shrink_0()
        .items_center()
        .rounded(FIELD_RADIUS)
        .border_1()
        .border_color(if focused { colors.ring } else { colors.input })
        .bg(colors.background)
        .text_sm()
        .child(controls::localized_input(input, locale))
}

fn field(
    label: crate::i18n::LocalizedText,
    input: &Entity<TextInput>,
    window: &Window,
    colors: &Theme,
    cx: &gpui::App,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_sm()
                .font_weight(crate::ui::theme::MEDIUM)
                .child(label.text),
        )
        .child(field_frame(input, label.locale, window, colors, cx))
}

impl ProviderView {
    fn effort_applies(&self, provider: &str) -> bool {
        self.kind == ProviderKind::Llm
            && !provider.is_empty()
            && !matches!(provider, "anarlog" | "apple_foundation")
    }

    fn model_efforts(&self, provider: &str, model: &str) -> Vec<(&'static str, &'static str)> {
        if !self.effort_applies(provider) {
            return Vec::new();
        }
        let catalog = super::catalog_remote::effective();
        let Some(listed) = catalog.efforts(super::catalog_remote::Kind::Llm, provider, model)
        else {
            return EFFORTS.to_vec();
        };
        let efforts = EFFORTS
            .into_iter()
            .filter(|(value, _)| *value == "default" || listed.iter().any(|effort| effort == value))
            .collect::<Vec<_>>();
        if efforts.len() > 1 {
            efforts
        } else {
            Vec::new()
        }
    }

    fn needs_model_id(&self, provider: &str, cx: &gpui::App) -> bool {
        self.kind == ProviderKind::Stt
            && !is_local_stt_provider(self.kind, provider)
            && catalog(self.kind)
                .iter()
                .any(|info| info.id == provider && !info.built_in)
            && self.models(provider, cx).is_empty()
    }

    fn allows_manual(&self, provider: &str, cx: &gpui::App) -> bool {
        (self.kind == ProviderKind::Llm && !matches!(provider, "anarlog" | "apple_foundation"))
            || self.needs_model_id(provider, cx)
    }

    fn stored_effort(&self) -> &'static str {
        let stored = self
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.choice("current_llm_reasoning_effort"))
            .unwrap_or_default();
        EFFORTS
            .iter()
            .find(|(value, _)| *value == stored)
            .map_or(EFFORTS[0].0, |(value, _)| value)
    }

    fn picker_providers(&self) -> Vec<&'static ProviderInfo> {
        let current = self.provider();
        let locked = self.provider_locked();
        catalog(self.kind)
            .iter()
            .filter(|info| {
                if info.id == current {
                    return true;
                }
                if locked {
                    return false;
                }
                if info.built_in {
                    info.id == "anarlog"
                        || self.provider_unavailable_reason(self.kind, info).is_none()
                } else if info.subscription {
                    self.subscription_visible_in_menu(info.id, &current)
                } else {
                    self.connected(info)
                }
            })
            .collect()
    }

    fn toggle_picker(&mut self, cx: &mut Context<Self>) {
        self.model_menu = !self.model_menu;
        self.effort_for = None;
        self.picker_group = None;
        self.picker_scroll = gpui::ScrollHandle::new();
        self.picker_pinned = true;
        self.picker_follow = false;
        self.picker_highlight = None;
        self.effort_highlight = None;
        if self.model_menu {
            self.picker_search
                .update(cx, |input, cx| input.set_text(String::new(), cx));
            self.refresh_on_device(cx);
            for info in self.picker_providers() {
                self.ensure_models(info.id.to_owned(), false, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn leave_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.model_menu {
            self.model_menu = false;
            self.effort_for = None;
            self.model_focus.focus(window, cx);
            cx.notify();
        }
    }

    fn draft_provider(&mut self, provider: &'static str) {
        let saved_provider = self.current("provider");
        let saved = self.current("model");
        if !saved_provider.is_empty() && !saved.is_empty() {
            let from_catalog = self.choice_from_catalog(&saved_provider, &saved);
            self.remembered
                .insert((self.kind, saved_provider), (saved, from_catalog));
        }
        self.draft = Some(provider);
        self.dirty_choice = false;
    }

    fn choose_model(
        &mut self,
        provider: &'static str,
        model: String,
        effort: Option<&'static str>,
        cx: &mut Context<Self>,
    ) {
        self.model_menu = false;
        self.effort_for = None;
        let current = self.provider();
        if provider == current
            && self.downloading.is_none()
            && self.operation.is_none()
            && !self.queued
            && model == self.current("model")
            && provider == self.current("provider")
        {
            if let Some(effort) = effort.filter(|effort| *effort != self.stored_effort()) {
                self.save_effort(effort, cx);
            }
            cx.notify();
            return;
        }
        if provider != current {
            if let Some(info) = catalog(self.kind).iter().find(|info| info.id == provider)
                && let Some(reason) = self.provider_unavailable_reason(self.kind, info)
            {
                self.status = reason;
                cx.notify();
                return;
            }
            self.replace_pending_pick(cx);
            self.draft_provider(provider);
        }
        self.pending_effort = effort.or_else(|| {
            (provider == self.current("provider") && model == self.current("model"))
                .then(|| self.stored_effort())
        });
        self.pick_model(model, cx);
    }

    fn enter_model_id(
        &mut self,
        provider: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.model_menu = false;
        self.effort_for = None;
        self.pending_effort = None;
        if provider != self.provider() {
            self.replace_pending_pick(cx);
            self.draft_provider(provider);
            self.model
                .update(cx, |input, cx| input.set_text(String::new(), cx));
        }
        self.manual_model = true;
        self.model.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn model_source(&self, info: &ProviderInfo, cx: &gpui::App) -> SharedString {
        let source = if info.id == "anarlog" {
            "Cloud"
        } else if info.subscription {
            "Subscription"
        } else if info.built_in {
            "On device"
        } else if !info.needs_api_key {
            return host_of(&self.stored_base(info.id)).into();
        } else {
            "API key"
        };
        crate::i18n::t(source, cx).into()
    }

    fn model_trigger(
        &mut self,
        provider: &str,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let reveal = self.reveal_model.take();
        let view = cx.entity_id();
        let locked = self.model_locked();
        let info = catalog(self.kind).iter().find(|info| info.id == provider);
        let current = self.model.read(cx).buffer.text.clone();
        let select_model = crate::i18n::t("Select a model", cx);
        if self.allows_manual(provider, cx) && self.manual_model && !locked {
            return div().w(px(320.)).max_w_full().min_w_0().child(
                pill(colors)
                    .h(px(32.))
                    .gap_2()
                    .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                        if event.keystroke.key == "escape" && this.operation.is_none() {
                            this.restore_choice(cx);
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }))
                    .when_some(info, |view, info| {
                        view.child(provider_logo(info, 14., colors))
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h(px(20.))
                            .line_height(px(20.))
                            .flex()
                            .items_center()
                            .child(controls::localized_input(
                                &self.model,
                                crate::i18n::t_resolved("Model", cx).locale,
                            )),
                    )
                    .child(
                        div()
                            .id("model-presets")
                            .debug_selector(|| "model-presets".into())
                            .a11y_button("Choose from model list")
                            .tab_index(0)
                            .focus_visible(|style| style.bg(colors.accent))
                            .cursor_pointer()
                            .px_1()
                            .rounded(radius::MD)
                            .text_xs()
                            .text_color(colors.muted_foreground)
                            .hover(|style| style.text_color(colors.foreground))
                            .child("List")
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.restore_choice(cx);
                                this.model_focus.focus(window, cx);
                                this.model_menu = false;
                                this.toggle_picker(cx);
                            })),
                    ),
            );
        }
        if self.model.focus_handle(cx).is_focused(window) {
            self.model_focus.focus(window, cx);
        }
        let models = self.models(provider, cx);
        let own_file =
            (self.kind == ProviderKind::Stt && provider == "local_file" && current == "local-file")
                .then(|| {
                    std::path::Path::new(&self.model_file_path())
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                })
                .flatten();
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
            .or(own_file.clone())
            .or_else(|| {
                models
                    .iter()
                    .find(|(id, ..)| id == &current)
                    .map(|(_, label, _)| label.clone())
            })
            .or_else(|| super::provider_models::catalog_label(self.kind, provider, &current))
            .or_else(|| {
                (!current.trim().is_empty()).then(|| match self.kind {
                    ProviderKind::Stt => provider_catalog::stt_model_label(&current).to_owned(),
                    ProviderKind::Llm => current.clone(),
                })
            });
        let effort = (self.effort_applies(provider) && display.is_some())
            .then(|| self.stored_effort())
            .filter(|effort| *effort != "default")
            .and_then(|effort| EFFORTS.iter().find(|(value, _)| *value == effort))
            .map(|(_, label)| crate::i18n::t(label, cx));
        let enabled = !locked && self.snapshot.is_some();
        let open = self.model_menu && enabled;
        let pinned_file = locked
            && self.kind == ProviderKind::Stt
            && provider == "local_file"
            && current == "local-file";
        let choose_file = pinned_file.then(|| {
            let label = crate::i18n::t_resolved("Choose a transcription model", cx);
            crate::i18n::locale_scope(
                "locale:model-file",
                label.locale,
                controls::wrapping_button(
                    "model-file",
                    label.text,
                    self.operation.is_none(),
                    colors,
                    Some(Box::new(
                        cx.listener(|this, _, _, cx| this.choose_model_file(cx)),
                    )),
                )
                .track_focus(&self.model_focus)
                .debug_selector(|| "model-file".into()),
            )
        });
        let value: SharedString = display
            .clone()
            .unwrap_or_else(|| select_model.to_owned())
            .into();
        let default_model = crate::i18n::t_resolved("Default model", cx);
        let trigger = div()
            .id("model-select")
            .debug_selector(|| "model-select".into())
            .role(gpui::Role::ComboBox)
            .aria_label(default_model.text)
            .aria_value(value.clone())
            .aria_expanded(open)
            .a11y_disabled_language(!enabled, default_model.locale)
            .h(px(32.))
            .max_w(px(340.))
            .min_w_0()
            .px_3()
            .flex()
            .items_center()
            .gap(px(6.))
            .rounded(radius::FULL)
            .border_1()
            .border_color(colors.input)
            .bg(if open {
                colors.accent
            } else {
                colors.background
            })
            .text_sm()
            .font_weight(crate::ui::theme::MEDIUM)
            .when(!enabled, |view| view.opacity(0.5))
            .when(enabled, |view| {
                view.track_focus(&self.model_focus)
                    .a11y_press_when_uncovered()
                    .cursor_pointer()
                    .hover(|style| style.bg(colors.accent))
                    .focus_visible(|style| style.bg(colors.accent).border_color(colors.ring))
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_picker(cx)))
            })
            .children(reveal.map(|scroll| {
                div()
                    .absolute()
                    .top(px(-48.))
                    .bottom_0()
                    .w_full()
                    .child(scroll_into_view(scroll, move |cx| cx.notify(view)))
            }))
            .when_some(info, |view, info| {
                view.child(provider_logo(info, 14., colors))
            })
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .when(display.is_none(), |view| {
                        view.text_color(colors.muted_foreground)
                    })
                    .child(value),
            )
            .when_some(effort, |view, effort| {
                view.child(
                    div()
                        .flex_shrink_0()
                        .text_xs()
                        .font_weight(FontWeight::NORMAL)
                        .text_color(colors.muted_foreground)
                        .child(effort),
                )
            })
            .children(progress.map(|progress| {
                div()
                    .flex_shrink_0()
                    .text_xs()
                    .font_weight(FontWeight::NORMAL)
                    .text_color(colors.muted_foreground)
                    .child(progress)
            }))
            .child(controls::icon(
                "ArrowDown01Icon.svg",
                14.,
                colors.muted_foreground,
            ));
        let picker = open.then(|| {
            crate::i18n::locale_scope(
                "locale:model-picker",
                crate::i18n::SOURCE_LOCALE,
                self.model_picker(colors, window, cx),
            )
        });
        div()
            .min_w_0()
            .max_w_full()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .children(choose_file)
            .child(
                div()
                    .relative()
                    .min_w_0()
                    .child(trigger)
                    .child(controls::dropdown_focusing(
                        "model-picker-menu",
                        picker,
                        true,
                        Some(self.picker_search.focus_handle(cx)),
                        |this: &mut Self| {
                            this.model_menu = false;
                            this.effort_for = None;
                        },
                        window,
                        cx,
                    )),
            )
    }

    fn picker_groups(&self, cx: &gpui::App) -> Vec<PickerGroup> {
        let current_provider = self.provider();
        let current_model = self.model.read(cx).buffer.text.clone();
        let query = self
            .picker_search
            .read(cx)
            .buffer
            .text
            .trim()
            .to_lowercase();
        self.picker_providers()
            .into_iter()
            .map(|info| {
                let mut models = self.models(info.id, cx);
                let kept = if info.id == current_provider {
                    Some((
                        current_model.clone(),
                        self.choice_from_catalog(info.id, &current_model),
                    ))
                } else {
                    self.remembered
                        .get(&(self.kind, info.id.to_owned()))
                        .cloned()
                };
                if let Some((kept, from_catalog)) = kept.filter(|(kept, _)| {
                    !kept.trim().is_empty() && !models.iter().any(|(id, ..)| id == kept)
                }) {
                    let label = super::provider_models::catalog_label(self.kind, info.id, &kept)
                        .unwrap_or_else(|| kept.clone());
                    let unlisted = from_catalog
                        && self
                            .openrouter_listed(info.id, &self.discovery_signature(info.id, cx))
                            .is_some();
                    models.insert(
                        0,
                        (
                            kept,
                            label,
                            unlisted.then(|| crate::i18n::t_shared("Not listed for your key", cx)),
                        ),
                    );
                }
                if !query.is_empty() && !info.name.to_lowercase().contains(&query) {
                    models.retain(|(id, label, _)| {
                        label.to_lowercase().contains(&query) || id.to_lowercase().contains(&query)
                    });
                }
                let manual = query.is_empty() && self.allows_manual(info.id, cx);
                (info, models, manual)
            })
            .filter(|(_, models, manual)| !models.is_empty() || *manual)
            .collect()
    }

    fn picker_options(&self, cx: &gpui::App) -> Vec<(&'static str, String)> {
        let paid = super::account::is_paid(cx);
        self.picker_groups(cx)
            .into_iter()
            .flat_map(|(info, models, manual)| {
                let locked = self.kind == ProviderKind::Llm && info.id == "anarlog" && !paid;
                models
                    .into_iter()
                    .filter(move |(model, _, disabled)| {
                        !locked && (disabled.is_none() || self.downloads_on_pick(info.id, model))
                    })
                    .map(move |(model, ..)| (info.id, model))
                    .chain(manual.then(|| (info.id, String::new())))
            })
            .collect()
    }

    fn picker_active(&self, cx: &gpui::App) -> Option<(&'static str, String)> {
        let options = self.picker_options(cx);
        let current = self.provider();
        let model = self.model.read(cx).buffer.text.clone();
        self.picker_highlight
            .clone()
            .filter(|active| options.contains(active))
            .or_else(|| {
                let mut models = options.iter().filter(|(_, id)| !id.is_empty());
                models
                    .clone()
                    .find(|(provider, id)| *provider == current && *id == model)
                    .or_else(|| models.next())
                    .cloned()
            })
    }

    fn effort_active(
        &self,
        provider: &'static str,
        model: &str,
        cx: &gpui::App,
    ) -> Option<&'static str> {
        let efforts = self.model_efforts(provider, model);
        let selected = (provider == self.provider() && model == self.model.read(cx).buffer.text)
            .then(|| self.stored_effort());
        self.effort_highlight
            .or(selected)
            .filter(|value| efforts.iter().any(|(effort, _)| effort == value))
            .or_else(|| efforts.first().map(|(value, _)| *value))
    }

    fn move_picker_highlight(&mut self, step: isize, cx: &mut Context<Self>) {
        if let Some((provider, model)) = self.effort_for.clone() {
            let efforts = self.model_efforts(provider, &model);
            let index = self
                .effort_active(provider, &model, cx)
                .and_then(|active| efforts.iter().position(|(value, _)| *value == active));
            if let Some(next) = stepped(index, step, efforts.len()) {
                self.effort_highlight = Some(efforts[next].0);
            }
            cx.notify();
            return;
        }
        let options = self.picker_options(cx);
        let index = self
            .picker_active(cx)
            .and_then(|active| options.iter().position(|option| *option == active));
        if let Some(next) = stepped(index, step, options.len()) {
            self.picker_highlight = Some(options[next].clone());
            self.picker_pinned = false;
            self.picker_follow = true;
        }
        cx.notify();
    }

    fn submit_picker(&mut self, cx: &mut Context<Self>) {
        if let Some((provider, model)) = self.effort_for.clone() {
            if let Some(effort) = self.effort_active(provider, &model, cx) {
                self.choose_model(provider, model, Some(effort), cx);
            }
            return;
        }
        if let Some((provider, model)) = self.picker_active(cx) {
            self.choose_model(provider, model, None, cx);
        }
    }

    fn open_effort(&mut self, provider: &'static str, model: String, cx: &mut Context<Self>) {
        self.picker_highlight = Some((provider, model.clone()));
        self.effort_for = Some((provider, model));
        self.effort_highlight = None;
        cx.notify();
    }

    fn picker_key(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let searching = !self.picker_search.read(cx).buffer.text.is_empty();
        match event.keystroke.key.as_str() {
            "down" => self.move_picker_highlight(1, cx),
            "up" => self.move_picker_highlight(-1, cx),
            "enter" if self.effort_for.is_none() => match self.picker_active(cx) {
                Some((provider, model)) if model.is_empty() => {
                    self.enter_model_id(provider, window, cx)
                }
                _ => return,
            },
            "right" if self.effort_for.is_none() && !searching => match self.picker_active(cx) {
                Some((provider, model))
                    if !model.is_empty() && !self.model_efforts(provider, &model).is_empty() =>
                {
                    self.open_effort(provider, model, cx)
                }
                _ => return,
            },
            "left" if self.effort_for.is_some() && !searching => {
                self.effort_for = None;
                cx.notify();
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    fn model_picker(
        &self,
        colors: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let current_provider = self.provider();
        let current_model = self.model.read(cx).buffer.text.clone();
        let paid = super::account::is_paid(cx);
        let groups = self.picker_groups(cx);
        let searching = !self.picker_search.read(cx).buffer.text.trim().is_empty();
        let show_rail = !searching && groups.len() > 1;
        let highlighted = self.picker_active(cx);
        let reasoning_effort = crate::i18n::t_resolved("Reasoning effort", cx);
        let enter_model = crate::i18n::t_resolved("Enter a model ID…", cx);
        let mut items: Vec<gpui::AnyElement> = Vec::new();
        let mut headers: Vec<(&'static ProviderInfo, usize)> = Vec::new();
        let mut highlighted_index = None;
        for (index, (info, models, manual)) in groups.into_iter().enumerate() {
            let provider = info.id;
            let locked = self.kind == ProviderKind::Llm && provider == "anarlog" && !paid;
            let source = self.model_source(info, cx);
            let shared_source = provider != "anarlog"
                && !info.subscription
                && !info.built_in
                && !info.needs_api_key;
            headers.push((info, items.len()));
            items.push(
                div()
                    .id(SharedString::from(format!("model-group-{provider}")))
                    .debug_selector(move || format!("model-group-{provider}"))
                    .flex_shrink_0()
                    .when(index > 0, |view| {
                        view.mt(px(6.))
                            .pt(px(6.))
                            .border_t_1()
                            .border_color(colors.border.opacity(0.6))
                    })
                    .child(
                        div()
                            .h(px(24.))
                            .px_2()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_xs()
                            .font_weight(crate::ui::theme::MEDIUM)
                            .text_color(colors.muted_foreground)
                            .child(provider_logo(info, 12., colors))
                            .child(div().flex_1().min_w_0().truncate().child(info.name))
                            .when(shared_source, |view| {
                                view.child(
                                    div()
                                        .flex_shrink_0()
                                        .max_w(px(160.))
                                        .truncate()
                                        .font_weight(FontWeight::NORMAL)
                                        .child(source.clone()),
                                )
                            }),
                    )
                    .into_any_element(),
            );
            let tail_first = models.iter().enumerate().any(|(index, (_, a, _))| {
                models[index + 1..].iter().any(|(_, b, _)| {
                    a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count() >= 16
                })
            });
            for (model, label, disabled_reason) in models {
                let offered = !locked
                    && (disabled_reason.is_none() || self.downloads_on_pick(provider, &model));
                let selected = provider == current_provider && model == current_model;
                let active = highlighted
                    .as_ref()
                    .is_some_and(|(id, active)| *id == provider && *active == model);
                if active {
                    highlighted_index = Some(items.len());
                }
                let pro =
                    provider == "anarlog" && (self.kind == ProviderKind::Llm || model == "cloud");
                let efforts = offered && !self.model_efforts(provider, &model).is_empty();
                let option = SharedString::from(format!("model-option-{provider}:{model}"));
                let effort_id = SharedString::from(format!("model-effort-{provider}:{model}"));
                let click_model = model.clone();
                let hover_model = model.clone();
                let effort_model = model.clone();
                let detail = (label != model).then(|| SharedString::from(model.clone()));
                let tag = disabled_reason.or_else(|| (!shared_source).then(|| source.clone()));
                items.push(
                    div()
                        .id(option.clone())
                        .debug_selector(move || option.to_string())
                        .a11y_option(SharedString::from(label.clone()), selected)
                        .a11y_disabled(!offered)
                        .min_h(px(32.))
                        .py_1()
                        .px_2()
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .gap_2()
                        .rounded(radius::LG)
                        .text_sm()
                        .when_some(detail, |view, detail| {
                            view.tooltip(crate::ui::components::tooltip(detail))
                        })
                        .when(active, |view| view.bg(colors.accent))
                        .when(selected, |view| view.font_weight(crate::ui::theme::MEDIUM))
                        .when(!offered, |view| view.text_color(colors.muted_foreground))
                        .when(offered, |view| {
                            view.cursor_pointer()
                                .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                                    let target = Some((provider, hover_model.clone()));
                                    if *hovered && this.picker_highlight != target {
                                        this.picker_highlight = target;
                                        this.picker_follow = false;
                                        cx.notify();
                                    }
                                }))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.choose_model(provider, click_model.clone(), None, cx)
                                }))
                        })
                        .child(selected_logo(info, selected, colors))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .when(active, |view| view.whitespace_normal())
                                .when(!active && !tail_first, |view| view.truncate())
                                .when(!active && tail_first, |view| {
                                    view.overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis_start()
                                })
                                .child(label),
                        )
                        .when_some(tag, |view, tag| {
                            view.child(
                                div()
                                    .flex_shrink_0()
                                    .max_w(px(110.))
                                    .truncate()
                                    .text_xs()
                                    .font_weight(FontWeight::NORMAL)
                                    .text_color(colors.muted_foreground)
                                    .child(tag),
                            )
                        })
                        .when(pro, |view| view.child(row_tag("Pro", colors)))
                        .when(efforts, |view| {
                            view.child(
                                div()
                                    .id(effort_id.clone())
                                    .debug_selector(move || effort_id.to_string())
                                    .a11y_button(reasoning_effort.text)
                                    .a11y_language(reasoning_effort.locale)
                                    .size(px(20.))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(radius::MD)
                                    .cursor_pointer()
                                    .hover(|style| style.bg(colors.muted))
                                    .child(controls::icon(
                                        "product/ArrowRight01Icon.svg",
                                        12.,
                                        colors.muted_foreground,
                                    ))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.open_effort(provider, effort_model.clone(), cx);
                                    })),
                            )
                        })
                        .into_any_element(),
                );
            }
            if manual {
                let active = highlighted
                    .as_ref()
                    .is_some_and(|(id, model)| *id == provider && model.is_empty());
                if active {
                    highlighted_index = Some(items.len());
                }
                items.push(
                    div()
                        .id(SharedString::from(format!("model-custom-{provider}")))
                        .debug_selector(move || format!("model-custom-{provider}"))
                        .a11y_button(enter_model.text)
                        .a11y_language(enter_model.locale)
                        .h(px(32.))
                        .px_2()
                        .pl(px(32.))
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .rounded(radius::LG)
                        .text_sm()
                        .text_color(colors.muted_foreground)
                        .when(active, |view| {
                            view.bg(colors.accent).text_color(colors.foreground)
                        })
                        .cursor_pointer()
                        .hover(|style| style.bg(colors.accent).text_color(colors.foreground))
                        .child(enter_model.text)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.enter_model_id(provider, window, cx)
                        }))
                        .into_any_element(),
                );
            }
        }
        if self.picker_pinned
            && let Some((_, index)) = headers.iter().find(|(info, _)| info.id == current_provider)
        {
            self.picker_scroll.scroll_to_top_of_item(*index);
        } else if self.picker_follow
            && let Some(index) = highlighted_index
        {
            self.picker_scroll.scroll_to_item(index);
        }
        let rail_active = self.picker_group.or_else(|| {
            headers
                .iter()
                .find(|(info, _)| info.id == current_provider)
                .map(|(info, _)| info.id)
        });
        let rail = show_rail.then(|| {
            div()
                .id("model-rail")
                .debug_selector(|| "model-rail".into())
                .a11y_group(gpui::Role::Navigation, "Model providers")
                .w(px(40.))
                .flex_shrink_0()
                .py(px(6.))
                .flex()
                .flex_col()
                .items_center()
                .gap(px(2.))
                .overflow_y_scroll()
                .border_r_1()
                .border_color(colors.border)
                .children(headers.iter().map(|(info, index)| {
                    let id = info.id;
                    let index = *index;
                    let is_active = rail_active == Some(id);
                    div()
                        .id(SharedString::from(format!("model-rail-{id}")))
                        .debug_selector(move || format!("model-rail-{id}"))
                        .a11y_button(info.name)
                        .size(px(28.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(radius::LG)
                        .cursor_pointer()
                        .when(is_active, |view| view.bg(colors.accent))
                        .when(!is_active, |view| {
                            view.opacity(0.7)
                                .hover(|style| style.bg(colors.muted).opacity(1.))
                        })
                        .child(provider_logo(info, 14., colors))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.effort_for = None;
                            this.picker_group = Some(id);
                            this.picker_pinned = false;
                            this.picker_follow = false;
                            this.picker_scroll.scroll_to_top_of_item(index);
                            cx.notify();
                        }))
                }))
        });
        let search = div()
            .h(px(36.))
            .px_3()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap_2()
            .border_b_1()
            .border_color(colors.border)
            .text_sm()
            .child(controls::icon(
                "Search01Icon.svg",
                14.,
                colors.muted_foreground,
            ))
            .child(div().flex_1().min_w_0().child(controls::localized_input(
                &self.picker_search,
                crate::i18n::t_resolved("Search models", cx).locale,
            )));
        let body = match self.effort_for.clone() {
            Some((provider, model)) => self.effort_panel(provider, model, colors, cx),
            None => {
                let empty = items.is_empty();
                div()
                    .id("model-picker-list")
                    .debug_selector(|| "model-picker-list".into())
                    .role(gpui::Role::ListBox)
                    .track_scroll(&self.picker_scroll)
                    .on_scroll(cx.listener(|this, _, _, _| {
                        this.picker_pinned = false;
                        this.picker_follow = false;
                    }))
                    .flex_1()
                    .min_h_0()
                    .max_h(px(288.))
                    .overflow_y_scroll()
                    .p(px(6.))
                    .flex()
                    .flex_col()
                    .when(empty, |view| {
                        view.child(
                            div()
                                .py_6()
                                .text_center()
                                .text_sm()
                                .text_color(colors.muted_foreground)
                                .child(crate::i18n::t("No models found.", cx)),
                        )
                    })
                    .children(items)
            }
        };
        div()
            .id("model-picker")
            .debug_selector(|| "model-picker".into())
            .mt_1()
            .w(px(if show_rail { 360. } else { 320. }))
            .max_w(window.viewport_size().width - px(32.))
            .max_h(px(352.).min(window.viewport_size().height - px(20.)))
            .flex()
            .items_stretch()
            .overflow_hidden()
            .rounded(radius::XL)
            .border_1()
            .border_color(colors.border)
            .bg(colors.popover)
            .text_color(colors.popover_foreground)
            .shadow_md()
            .occlude()
            .capture_key_down(cx.listener(Self::picker_key))
            .children(rail)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .child(search)
                    .child(body),
            )
    }

    fn effort_panel(
        &self,
        provider: &'static str,
        model: String,
        colors: &Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let info = catalog(self.kind).iter().find(|info| info.id == provider);
        let selected_model =
            provider == self.provider() && model == self.model.read(cx).buffer.text;
        let current = selected_model.then(|| self.stored_effort());
        let highlighted = self.effort_active(provider, &model, cx);
        let label = self
            .models(provider, cx)
            .into_iter()
            .find(|(id, ..)| id == &model)
            .map(|(_, label, _)| label)
            .unwrap_or_else(|| model.clone());
        let back = crate::i18n::t_resolved("Back", cx);
        div()
            .id("model-effort")
            .debug_selector(|| "model-effort".into())
            .role(gpui::Role::ListBox)
            .flex_1()
            .p(px(6.))
            .flex()
            .flex_col()
            .child(
                div()
                    .id("effort-back")
                    .debug_selector(|| "effort-back".into())
                    .a11y_button(back.text)
                    .a11y_language(back.locale)
                    .h(px(32.))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_2()
                    .rounded(radius::LG)
                    .text_sm()
                    .font_weight(crate::ui::theme::MEDIUM)
                    .cursor_pointer()
                    .hover(|style| style.bg(colors.accent))
                    .child(
                        controls::icon(
                            "product/ArrowRight01Icon.svg",
                            12.,
                            colors.muted_foreground,
                        )
                        .with_transformation(gpui::Transformation::rotate(
                            gpui::radians(std::f32::consts::PI),
                        )),
                    )
                    .when_some(info, |view, info| {
                        view.child(provider_logo(info, 14., colors))
                    })
                    .child(div().min_w_0().truncate().child(label))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.effort_for = None;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .h(px(24.))
                    .px_2()
                    .mt(px(6.))
                    .pt(px(6.))
                    .border_t_1()
                    .border_color(colors.border.opacity(0.6))
                    .flex()
                    .items_center()
                    .text_xs()
                    .font_weight(crate::ui::theme::MEDIUM)
                    .text_color(colors.muted_foreground)
                    .child(crate::i18n::t("Reasoning effort", cx)),
            )
            .children(
                self.model_efforts(provider, &model)
                    .into_iter()
                    .map(|(value, name)| {
                        let name = crate::i18n::t_resolved(name, cx);
                        let selected = current == Some(value);
                        let active = highlighted == Some(value);
                        let model = model.clone();
                        div()
                            .id(SharedString::from(format!("effort-{value}")))
                            .debug_selector(move || format!("effort-{value}"))
                            .a11y_option(name.text, selected)
                            .a11y_language(name.locale)
                            .h(px(32.))
                            .px_2()
                            .pl(px(32.))
                            .flex()
                            .items_center()
                            .gap_2()
                            .rounded(radius::LG)
                            .text_sm()
                            .cursor_pointer()
                            .when(active, |view| view.bg(colors.accent))
                            .when(selected, |view| view.font_weight(crate::ui::theme::MEDIUM))
                            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                                if *hovered && this.effort_highlight != Some(value) {
                                    this.effort_highlight = Some(value);
                                    cx.notify();
                                }
                            }))
                            .child(div().flex_1().child(name.text))
                            .when(selected, |view| {
                                view.child(controls::icon(
                                    "product/CheckIcon.svg",
                                    14.,
                                    colors.foreground,
                                ))
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.choose_model(provider, model.clone(), Some(value), cx)
                            }))
                    }),
            )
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
        let trigger = self.model_trigger(&provider, &colors, window, cx);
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
        let query = self.search.read(cx).buffer.text.trim().to_lowercase();
        let key_rows = self
            .key_rows()
            .into_iter()
            .filter(|info| self.row_listed(info, &query, cx))
            .collect::<Vec<_>>()
            .into_iter()
            .map(|info| self.key_row_view(info, &colors, window, cx))
            .collect::<Vec<_>>();
        let subscription_rows = if self.kind == ProviderKind::Llm {
            catalog(self.kind)
                .iter()
                .filter(|info| info.subscription && self.row_listed(info, &query, cx))
                .collect::<Vec<_>>()
                .into_iter()
                .map(|info| self.subscription_row(info, window, &colors, cx))
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let no_match = !query.is_empty() && key_rows.is_empty() && subscription_rows.is_empty();
        let subscriptions = crate::i18n::t_resolved(
            "Sign in with a plan you already pay for. Calls count against that plan's limits.",
            cx,
        );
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
                    .gap_3()
                    .child(heading(crate::i18n::t_resolved("Model", cx)))
                    .child(
                        group(&colors).child(
                            div()
                                .min_h(px(60.))
                                .px_4()
                                .py_3()
                                .flex()
                                .flex_wrap()
                                .items_center()
                                .justify_between()
                                .gap_x_4()
                                .gap_y_2()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w(px(128.))
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.))
                                        .child(
                                            div()
                                                .text_sm()
                                                .line_height(px(20.))
                                                .font_weight(crate::ui::theme::MEDIUM)
                                                .child(crate::i18n::t("Default model", cx)),
                                        )
                                        .when(provider_locked, |view| {
                                            view.child(controls::lock_note(
                                                "lock:model-being-used",
                                                crate::i18n::t_resolved(
                                                    "Set by your IT administrator",
                                                    cx,
                                                ),
                                                &colors,
                                            ))
                                        }),
                                )
                                .child(trigger),
                        ),
                    )
                    .when_some(reauth_banner, |view, (provider_id, reason)| {
                        view.child(self.render_reauth_banner(provider_id, &reason, &colors, cx))
                    })
                    .when_some(standalone_flow, |view, flow| {
                        view.child(self.render_connect_flow(flow, &colors, cx))
                    })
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
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .child(heading(crate::i18n::t_resolved("API keys", cx)))
                            .child(
                                controls::search_field(
                                    self.search.focus_handle(cx).is_focused(window),
                                    controls::localized_input(
                                        &self.search,
                                        crate::i18n::t_resolved("Search providers...", cx).locale,
                                    ),
                                    &colors,
                                )
                                .id("provider-search")
                                .debug_selector(|| "provider-search".into())
                                .w(px(224.))
                                .max_w_full(),
                            ),
                    )
                    .when(!self.status.is_empty(), |view| {
                        view.child(controls::description(self.status.clone(), &colors))
                    })
                    .when(no_match, |view| {
                        let text = crate::i18n::t_resolved("No providers found.", cx);
                        view.child(
                            controls::description(text.text, &colors).a11y_language(text.locale),
                        )
                    })
                    .when(!key_rows.is_empty(), |view| {
                        view.child(group(&colors).children(divided(key_rows, &colors)))
                    }),
            )
            .when(!subscription_rows.is_empty(), |view| {
                view.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(heading(crate::i18n::t_resolved("Subscriptions", cx)))
                                .child(
                                    controls::description(subscriptions.text, &colors)
                                        .a11y_language(subscriptions.locale),
                                ),
                        )
                        .child(group(&colors).children(divided(subscription_rows, &colors))),
                )
            })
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
    fn openrouter_voice_shares_the_intelligence_key_only_when_asked(cx: &mut TestAppContext) {
        use crate::meeting::config::preferences;

        let fixture = fixture(cx);
        let eu = "https://eu.openrouter.ai/api/v1";
        let key = |kind: ProviderKind| {
            let secret = fixture.services.secret.clone();
            futures::executor::block_on(
                fixture
                    .runtime
                    .service(
                        move |_| async move { secret(kind, openrouter::PROVIDER.into()).await },
                    )
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        let set_key = |kind: ProviderKind, value: &str| {
            futures::executor::block_on((fixture.services.secret_write)(
                kind,
                openrouter::PROVIDER.into(),
                value.into(),
            ))
            .unwrap();
        };
        let connect = |kind: ProviderKind| {
            let services = fixture.services.clone();
            let runtime = fixture.runtime.clone();
            let pending = fixture
                .runtime
                .service(move |_| async move {
                    let preferences = preferences(&runtime).await?;
                    services
                        .connection(&preferences, kind, true)
                        .await
                        .map(|connection| (connection.base_url, connection.api_key))
                })
                .unwrap();
            futures::executor::block_on(pending.receive()).map_err(|error| error.to_string())
        };
        let reload = |cx: &mut TestAppContext| {
            fixture
                .view
                .update(cx, |view, cx| view.reload(ReloadRestore::None, cx));
            fixture.settle(cx);
        };
        let save_key = |kind: ProviderKind, value: &str, cx: &mut TestAppContext| {
            let value = value.to_owned();
            fixture.view.update(cx, |view, cx| {
                view.select_kind(kind, cx);
                view.keys[&(kind, openrouter::PROVIDER)]
                    .update(cx, |input, cx| input.set_text(value, cx));
                view.save_key(openrouter::PROVIDER, cx);
            });
            fixture.settle(cx);
        };
        let remove_key = |kind: ProviderKind, cx: &mut TestAppContext| {
            fixture.view.update(cx, |view, cx| {
                view.select_kind(kind, cx);
                view.remove_key(openrouter::PROVIDER, cx);
            });
            fixture.settle(cx);
        };
        let voice_row = |cx: &mut TestAppContext| {
            fixture.view.read_with(cx, |view, _| {
                view.snapshot.as_ref().unwrap().parsed["ai_provider:stt:openrouter"].clone()
            })
        };
        let status =
            |cx: &mut TestAppContext| fixture.view.read_with(cx, |view, _| view.status.clone());
        let stt_before = fixture.setting("current_stt_provider");

        save_key(ProviderKind::Stt, "sk-or-v1-new", cx);
        assert_eq!(key(ProviderKind::Llm).as_deref(), Some("sk-or-v1-new"));
        assert_eq!(key(ProviderKind::Stt), None);
        assert_eq!(fixture.setting("current_stt_provider"), stt_before);
        seed(
            &fixture,
            vec![
                ("current_llm_provider", json!(openrouter::PROVIDER)),
                ("current_llm_model", json!("anthropic/claude-sonnet-5")),
                ("current_stt_provider", json!(openrouter::PROVIDER)),
                ("current_stt_model", json!("openai/whisper-large-v3")),
            ],
        );
        for kind in [ProviderKind::Llm, ProviderKind::Stt] {
            assert_eq!(
                connect(kind),
                Ok((openrouter::DEFAULT_BASE.into(), "sk-or-v1-new".into()))
            );
        }

        seed(
            &fixture,
            vec![
                (
                    "ai_provider:llm:openrouter",
                    json!({"type": "llm", "base_url": "https://proxy.example.com/v1", "api_key": ""}),
                ),
                (
                    "ai_provider:stt:openrouter",
                    json!({"type": "stt", "base_url": "", "api_key": "", openrouter::SHARED: true}),
                ),
            ],
        );
        assert_eq!(
            connect(ProviderKind::Stt),
            Err(openrouter::NOT_OFFICIAL.into())
        );

        seed(
            &fixture,
            vec![
                (
                    "ai_provider:llm:openrouter",
                    json!({"type": "llm", "base_url": openrouter::DEFAULT_BASE, "api_key": ""}),
                ),
                (
                    "ai_provider:stt:openrouter",
                    json!({"type": "stt", "base_url": eu, "api_key": ""}),
                ),
            ],
        );
        set_key(ProviderKind::Llm, "sk-or-v1-intelligence");
        set_key(ProviderKind::Stt, "sk-or-v1-voice");
        reload(cx);
        assert_eq!(
            connect(ProviderKind::Stt),
            Ok((eu.into(), "sk-or-v1-voice".into()))
        );
        assert_eq!(
            connect(ProviderKind::Llm),
            Ok((
                openrouter::DEFAULT_BASE.into(),
                "sk-or-v1-intelligence".into()
            ))
        );

        save_key(ProviderKind::Stt, "sk-or-v1-voice-2", cx);
        assert_eq!(
            key(ProviderKind::Llm).as_deref(),
            Some("sk-or-v1-intelligence")
        );
        assert_eq!(
            connect(ProviderKind::Stt),
            Ok((eu.into(), "sk-or-v1-voice-2".into()))
        );

        remove_key(ProviderKind::Stt, cx);
        assert_eq!(key(ProviderKind::Stt), None);
        assert_eq!(
            key(ProviderKind::Llm).as_deref(),
            Some("sk-or-v1-intelligence")
        );
        assert!(connect(ProviderKind::Stt).is_err());
        assert_eq!(voice_row(cx)["base_url"], eu);

        fixture.view.update(cx, |view, cx| {
            view.select_kind(ProviderKind::Stt, cx);
            assert!(view.openrouter_shareable());
            view.share_openrouter_key(cx);
        });
        fixture.settle(cx);
        assert_eq!(voice_row(cx)[openrouter::SHARED], true);
        assert_eq!(
            connect(ProviderKind::Stt),
            Ok((
                openrouter::DEFAULT_BASE.into(),
                "sk-or-v1-intelligence".into()
            ))
        );

        save_key(ProviderKind::Stt, "sk-or-v1-voice-3", cx);
        assert_eq!(
            key(ProviderKind::Llm).as_deref(),
            Some("sk-or-v1-intelligence")
        );
        assert_eq!(voice_row(cx)[openrouter::SHARED], false);
        assert_eq!(
            connect(ProviderKind::Stt),
            Ok((openrouter::DEFAULT_BASE.into(), "sk-or-v1-voice-3".into()))
        );

        seed(
            &fixture,
            vec![(
                "ai_provider:stt:openrouter",
                json!({"type": "stt", "base_url": "", "api_key": "", openrouter::SHARED: true}),
            )],
        );
        reload(cx);
        remove_key(ProviderKind::Stt, cx);
        assert_eq!(
            key(ProviderKind::Llm).as_deref(),
            Some("sk-or-v1-intelligence")
        );
        assert_eq!(voice_row(cx)[openrouter::SHARED], false);
        assert!(status(cx).contains("no longer uses"), "{}", status(cx));
        assert!(connect(ProviderKind::Stt).is_err());

        fixture.shutdown();
    }

    #[gpui::test]
    fn an_openrouter_listing_that_approves_nothing_offers_no_public_models(
        cx: &mut TestAppContext,
    ) {
        let fixture = fixture(cx);
        seed(
            &fixture,
            vec![
                (
                    "ai_provider:llm:openrouter",
                    json!({"type": "llm", "base_url": "", "api_key": "sk-or-v1-fixture"}),
                ),
                (
                    "ai_provider:stt:openrouter",
                    json!({"type": "stt", "base_url": "", "api_key": "sk-or-v1-fixture"}),
                ),
            ],
        );
        fixture
            .view
            .update(cx, |view, cx| view.reload(ReloadRestore::None, cx));
        fixture.settle(cx);
        for kind in [ProviderKind::Llm, ProviderKind::Stt] {
            fixture.view.update(cx, |view, cx| {
                view.select_kind(kind, cx);
                let offered = |view: &ProviderView, model: &str, cx: &gpui::App| {
                    view.picker_options(cx)
                        .contains(&(openrouter::PROVIDER, model.to_owned()))
                };
                let listing =
                    |view: &mut ProviderView, loaded: bool, cx: &mut Context<ProviderView>| {
                        let signature = view.discovery_signature(openrouter::PROVIDER, cx);
                        view.fetched_models.insert(
                            (kind, openrouter::PROVIDER.into()),
                            FetchedModels {
                                signature,
                                request_id: 0,
                                models: Vec::new(),
                                loading: false,
                                loaded,
                            },
                        );
                    };
                let remember = |view: &mut ProviderView, model: &str, from_catalog: bool| {
                    view.remembered.insert(
                        (kind, openrouter::PROVIDER.into()),
                        (model.into(), from_catalog),
                    );
                };

                listing(view, false, cx);
                assert!(!view.models(openrouter::PROVIDER, cx).is_empty());
                remember(view, "vendor/private-model", false);
                assert_eq!(
                    view.next_model(openrouter::PROVIDER, cx),
                    "vendor/private-model"
                );

                listing(view, true, cx);
                assert!(view.models(openrouter::PROVIDER, cx).is_empty());
                assert_eq!(
                    view.next_model(openrouter::PROVIDER, cx),
                    "vendor/private-model"
                );
                assert!(offered(view, "vendor/private-model", cx));
                remember(view, "catalog/listed-model", true);
                assert!(!offered(view, "catalog/listed-model", cx));
                assert_eq!(view.next_model(openrouter::PROVIDER, cx), "");

                let restored =
                    crate::product::provider_models::fallback_models(kind, openrouter::PROVIDER)
                        .into_iter()
                        .next()
                        .unwrap()
                        .id;
                view.remembered.clear();
                view.saved_from_catalog.clear();
                view.draft = Some(openrouter::PROVIDER);
                view.model
                    .update(cx, |input, cx| input.set_text(restored.clone(), cx));
                assert!(!offered(view, &restored, cx));
                view.model.update(cx, |input, cx| {
                    input.set_text("vendor/private-model".to_owned(), cx)
                });
                assert!(offered(view, "vendor/private-model", cx));
                view.restore_choice(cx);
            });
        }
        fixture.shutdown();
    }

    #[gpui::test]
    fn the_voice_openrouter_row_says_where_a_new_key_will_go(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        let eu = "https://eu.openrouter.ai/api/v1";
        let key = |kind: ProviderKind| {
            let secret = fixture.services.secret.clone();
            futures::executor::block_on(
                fixture
                    .runtime
                    .service(
                        move |_| async move { secret(kind, openrouter::PROVIDER.into()).await },
                    )
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        let set_key = |kind: ProviderKind, value: &str| {
            futures::executor::block_on((fixture.services.secret_write)(
                kind,
                openrouter::PROVIDER.into(),
                value.into(),
            ))
            .unwrap();
        };
        let arrange = |llm: Value, stt: Value, llm_key: &str, cx: &mut TestAppContext| {
            set_key(ProviderKind::Llm, llm_key);
            set_key(ProviderKind::Stt, "");
            seed(
                &fixture,
                vec![
                    ("ai_provider:llm:openrouter", llm),
                    ("ai_provider:stt:openrouter", stt),
                ],
            );
            fixture
                .view
                .update(cx, |view, cx| view.reload(ReloadRestore::None, cx));
            fixture.settle(cx);
        };
        let detail = |kind: ProviderKind, managed: bool, cx: &mut TestAppContext| {
            fixture.view.update(cx, |view, cx| {
                view.select_kind(kind, cx);
                if managed {
                    view.snapshot
                        .as_mut()
                        .unwrap()
                        .managed
                        .insert("ai_provider:llm:openrouter".into());
                }
                let shared = kind == ProviderKind::Stt
                    && openrouter::shares_intelligence(&view.openrouter_rows().1);
                view.openrouter_detail(
                    view.connected_by_id(openrouter::PROVIDER),
                    shared,
                    view.openrouter_shareable(),
                    cx,
                )
                .unwrap()
                .to_string()
            })
        };
        let save_voice_key = |cx: &mut TestAppContext| {
            fixture.view.update(cx, |view, cx| {
                view.keys[&(ProviderKind::Stt, openrouter::PROVIDER)]
                    .update(cx, |input, cx| input.set_text("sk-or-v1-typed".into(), cx));
                view.save_key(openrouter::PROVIDER, cx);
            });
            fixture.settle(cx);
            (key(ProviderKind::Llm), key(ProviderKind::Stt))
        };
        let row = |base: &str| json!({"type": "llm", "base_url": base, "api_key": ""});
        let voice = |base: &str, shared: bool| json!({"type": "stt", "base_url": base, "api_key": "", openrouter::SHARED: shared});
        fixture.settle(cx);

        arrange(row(eu), voice(openrouter::DEFAULT_BASE, false), "", cx);
        let copy = detail(ProviderKind::Stt, false, cx);
        assert!(copy.contains("used by Voice alone"), "{copy}");
        assert_eq!(save_voice_key(cx), (None, Some("sk-or-v1-typed".into())));

        arrange(row(""), voice("", false), "", cx);
        let copy = detail(ProviderKind::Stt, true, cx);
        assert!(copy.contains("used by Voice alone"), "{copy}");
        assert_eq!(save_voice_key(cx), (None, Some("sk-or-v1-typed".into())));

        arrange(row(eu), voice("", true), "", cx);
        let copy = detail(ProviderKind::Stt, false, cx);
        assert!(
            copy.contains("also connects OpenRouter for Intelligence"),
            "{copy}"
        );
        assert_eq!(save_voice_key(cx), (Some("sk-or-v1-typed".into()), None));

        arrange(
            row("https://proxy.example.com/v1"),
            voice("", true),
            "sk-or-v1-intelligence",
            cx,
        );
        let copy = detail(ProviderKind::Llm, false, cx);
        assert!(!copy.contains("Voice"), "{copy}");
        assert_eq!(
            detail(ProviderKind::Stt, false, cx),
            openrouter::NOT_OFFICIAL
        );

        fixture.shutdown();
    }

    #[test]
    fn a_first_voice_key_never_replaces_an_intelligence_key_that_appears_mid_save() {
        let written = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let run = |read: Result<Option<String>>| {
            let read = Arc::new(std::sync::Mutex::new(Some(read)));
            let reader: crate::meeting::config::SecretResolver = Arc::new(move |_, _| {
                let value = read.lock().unwrap().take().unwrap_or(Ok(None));
                Box::pin(async move { value })
            });
            let writes = written.clone();
            let writer: crate::meeting::subscription::SecretWriter =
                Arc::new(move |_, _, value: String| {
                    writes.lock().unwrap().push(value);
                    Box::pin(async { Ok(()) })
                });
            futures::executor::block_on(store_inline_key(
                ProviderKind::Llm,
                openrouter::PROVIDER,
                "sk-or-v1-typed".into(),
                false,
                Some(OPENROUTER_INTELLIGENCE_KEY_ADDED),
                reader,
                writer,
                || async { Ok(()) },
            ))
            .map_err(|error| error.to_string())
        };

        assert_eq!(
            run(Ok(Some("sk-or-v1-intelligence".into()))),
            Err(OPENROUTER_INTELLIGENCE_KEY_ADDED.into())
        );
        let unreadable = run(Err(failure("keyring locked"))).unwrap_err();
        assert!(unreadable.contains("Nothing was changed"), "{unreadable}");
        assert!(written.lock().unwrap().is_empty());
        assert_eq!(run(Ok(None)), Ok(()));
        assert_eq!(*written.lock().unwrap(), ["sk-or-v1-typed"]);
    }

    #[gpui::test]
    fn a_failed_or_raced_openrouter_voice_save_changes_no_key(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        let key = |kind: ProviderKind| {
            let secret = fixture.services.secret.clone();
            futures::executor::block_on(
                fixture
                    .runtime
                    .service(
                        move |_| async move { secret(kind, openrouter::PROVIDER.into()).await },
                    )
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        let type_key = |value: &str, cx: &mut TestAppContext| {
            let value = value.to_owned();
            fixture.view.update(cx, |view, cx| {
                view.select_kind(ProviderKind::Stt, cx);
                view.keys[&(ProviderKind::Stt, openrouter::PROVIDER)]
                    .update(cx, |input, cx| input.set_text(value, cx));
            });
        };
        let save = |cx: &mut TestAppContext| {
            fixture
                .view
                .update(cx, |view, cx| view.save_key(openrouter::PROVIDER, cx));
            fixture.settle(cx);
            fixture.view.read_with(cx, |view, _| view.status.clone())
        };
        fixture.settle(cx);

        type_key("sk-or-v1-new", cx);
        fixture.view.update(cx, |view, _| {
            view.snapshot.as_mut().unwrap().values.insert(
                "ai_provider:stt:openrouter".into(),
                r#"{"type":"stt","base_url":"","api_key":"","stale":true}"#.into(),
            );
        });
        let status = save(cx);
        assert!(status.contains("was not saved"), "{status}");
        assert!(!status.contains("sk-"), "{status}");
        assert_eq!(key(ProviderKind::Llm), None);
        assert_eq!(key(ProviderKind::Stt), None);
        assert_eq!(fixture.setting("ai_provider:stt:openrouter"), None);

        type_key("sk-or-v1-new", cx);
        futures::executor::block_on((fixture.services.secret_write)(
            ProviderKind::Llm,
            openrouter::PROVIDER.into(),
            "sk-or-v1-intelligence".into(),
        ))
        .unwrap();
        let status = save(cx);
        assert_eq!(status, OPENROUTER_INTELLIGENCE_KEY_ADDED);
        assert_eq!(
            key(ProviderKind::Llm).as_deref(),
            Some("sk-or-v1-intelligence")
        );
        assert_eq!(key(ProviderKind::Stt), None);
        assert_eq!(fixture.setting("ai_provider:stt:openrouter"), None);

        fixture.shutdown();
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
        fixture.pick("openai", cx);
        fixture.pick("deepgram", cx);
        assert_eq!(fixture.setting("current_stt_provider").unwrap(), "deepgram");
        assert_eq!(
            fixture.setting("current_stt_model").unwrap(),
            "nova-3-general"
        );
        assert!(fixture.view.read_with(cx, |view, cx| !view.has_unsaved(cx)));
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

    #[gpui::test]
    fn picks_and_reloads_made_while_providers_load_or_save_run_after_it(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        fixture.view.update(cx, |view, cx| {
            view.reload(ReloadRestore::All, cx);
            assert_eq!(view.operation, Some(Operation::Loading));
            view.pick_provider("deepgram", cx);
        });
        fixture.settle(cx);
        assert_eq!(fixture.setting("current_stt_provider").unwrap(), "deepgram");

        fixture.view.update(cx, |view, cx| {
            view.pick_provider("assemblyai", cx);
            assert_eq!(view.operation, Some(Operation::Saving));
            view.reload(ReloadRestore::All, cx);
            view.reload(ReloadRestore::None, cx);
            assert_eq!(view.pending_reload, Some(ReloadRestore::All));
            view.pick_provider("deepgram", cx);
            view.pick_provider("openai", cx);
        });
        fixture.settle(cx);
        assert_eq!(fixture.setting("current_stt_provider").unwrap(), "openai");
        fixture.view.read_with(cx, |view, cx| {
            assert_eq!(view.current("provider"), "openai");
            assert_eq!(view.model.read(cx).buffer.text, view.current("model"));
            assert!(!view.has_unsaved(cx));
        });
        fixture.shutdown();
    }

    #[gpui::test]
    fn turning_paid_saves_anarlog_for_missing_and_unusable_choices(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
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

    #[gpui::test]
    fn a_locked_provider_keeps_this_device_out_of_the_eu_choice(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        assert!(local(&fixture));
        lock(&fixture, "current_stt_provider", "\"deepgram\"");
        assert!(!local(&fixture));
        fixture.shutdown();
    }

    #[gpui::test]
    fn a_chosen_provider_keeps_this_device_out_of_the_eu_choice(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        fixture.pick("deepgram", cx);
        assert!(!local(&fixture));
        fixture.shutdown();
    }

    #[gpui::test]
    fn an_on_device_provider_keeps_this_device_in_the_eu_choice(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        fixture.pick("soniqo", cx);
        assert!(local(&fixture));
        fixture.shutdown();
    }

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

    fn seed(fixture: &Fixture, rows: Vec<(&'static str, Value)>) {
        futures::executor::block_on(
            fixture
                .runtime
                .submit(move |services| async move {
                    for (id, value) in rows {
                        services
                            .executor
                            .execute(
                                "INSERT OR REPLACE INTO app_settings (id, value_json) VALUES (?1, ?2)".into(),
                                vec![json!(id), json!(value.to_string())],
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

    fn stored_key(fixture: &Fixture, provider: &'static str) -> Option<String> {
        let secret = fixture.services.secret.clone();
        futures::executor::block_on(
            fixture
                .runtime
                .service(move |_| async move { secret(ProviderKind::Llm, provider.into()).await })
                .unwrap()
                .receive(),
        )
        .unwrap()
    }

    fn draw_until(
        cx: &mut gpui::VisualTestContext,
        selector: &'static str,
    ) -> gpui::Bounds<gpui::Pixels> {
        for _ in 0..400 {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.run_until_parked();
            if let Some(bounds) = cx.debug_bounds(selector) {
                return bounds;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        panic!("{selector} never rendered");
    }

    fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        let bounds = draw_until(cx, selector);
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    fn redraw(cx: &mut gpui::VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear(cx));
    }

    #[gpui::test]
    fn invalid_provider_address_can_be_discarded(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        seed(
            &fixture,
            vec![(
                "ai_provider:llm:openrouter",
                json!({"type": "llm", "base_url": openrouter::DEFAULT_BASE, "api_key": ""}),
            )],
        );
        cx.update(crate::ui::theme::UiFonts::init);
        let services = fixture.services.clone();
        let (view, cx) = cx.add_window_view(|_, cx| ProviderView::new(services, cx));
        cx.simulate_resize(gpui::size(px(900.), px(4000.)));
        view.update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        click(cx, "provider-address-openrouter");

        let original = view.read_with(cx, |view, cx| view.base.read(cx).buffer.text.clone());
        assert!(!original.is_empty());
        view.update(cx, |view, cx| {
            view.base.update(cx, |input, cx| {
                input.set_text(String::new(), cx);
                cx.emit(InputEvent::Changed);
            });
        });
        redraw(cx);
        view.update(cx, |view, cx| {
            assert!(view.has_unsaved_besides_adding(cx));
            view.select_kind(ProviderKind::Stt, cx);
            assert!(view.kind == ProviderKind::Llm);
        });
        assert!(cx.debug_bounds("provider-address-save").is_some());
        click(cx, "provider-address-discard");
        view.read_with(cx, |view, cx| {
            assert_eq!(view.base.read(cx).buffer.text, original);
            assert!(!view.has_unsaved_besides_adding(cx));
        });
        view.update(cx, |view, cx| {
            view.select_kind(ProviderKind::Stt, cx);
            assert!(view.kind == ProviderKind::Stt);
        });
        drop(view);
        fixture.shutdown();
    }

    #[gpui::test]
    fn api_keys_are_typed_saved_and_removed_on_their_rows(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        cx.update(crate::ui::theme::UiFonts::init);
        let services = fixture.services.clone();
        let (view, cx) = cx.add_window_view(|_, cx| ProviderView::new(services.clone(), cx));
        cx.simulate_resize(gpui::size(px(900.), px(4000.)));
        view.update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        draw_until(cx, "provider-key-deepseek");
        assert!(cx.debug_bounds("provider-key-anthropic").is_some());
        assert!(cx.debug_bounds("provider-connected-deepseek").is_none());
        assert!(cx.debug_bounds("provider-action-azure_openai").is_some());
        assert!(cx.debug_bounds("provider-key-azure_openai").is_none());

        click(cx, "provider-key-deepseek");
        cx.simulate_input("sk-synthetic");
        redraw(cx);
        assert!(cx.debug_bounds("provider-save-deepseek").is_some());
        assert!(view.read_with(cx, |view, cx| view.has_unsaved(cx)));
        cx.simulate_keystrokes("enter");
        crate::test_support::wait_until(cx.executor(), "the key saved", || {
            view.read_with(cx, |view, _| {
                view.connected_by_id("deepseek")
                    && view.operation.is_none()
                    && view.pending_reload.is_none()
            })
        });
        let stored = stored_key(&fixture, "deepseek");
        assert_eq!(stored.as_deref(), Some("sk-synthetic"));
        redraw(cx);
        assert!(cx.debug_bounds("provider-connected-deepseek").is_some());
        assert!(cx.debug_bounds("provider-key-deepseek").is_none());
        assert!(!view.read_with(cx, |view, cx| view.has_unsaved(cx)));

        click(cx, "provider-remove-deepseek");
        crate::test_support::wait_until(cx.executor(), "the key removed", || {
            view.read_with(cx, |view, _| {
                !view.connected_by_id("deepseek")
                    && view.operation.is_none()
                    && view.pending_reload.is_none()
            })
        });
        let stored = stored_key(&fixture, "deepseek");
        assert_eq!(stored, None);
        redraw(cx);
        assert!(cx.debug_bounds("provider-connected-deepseek").is_none());
        assert!(cx.debug_bounds("provider-key-deepseek").is_some());

        click(cx, "provider-action-azure_openai");
        assert_eq!(
            view.read_with(cx, |view, _| (view.adding, view.address_open)),
            (Some("azure_openai"), true)
        );
        click(cx, "provider-action-azure_openai");
        assert_eq!(view.read_with(cx, |view, _| view.adding), None);
        drop(view);
        fixture.shutdown();
    }

    #[gpui::test]
    fn saving_one_key_keeps_unsaved_key_drafts_elsewhere(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        cx.update(crate::ui::theme::UiFonts::init);
        let services = fixture.services.clone();
        let (view, cx) = cx.add_window_view(|_, cx| ProviderView::new(services.clone(), cx));
        cx.simulate_resize(gpui::size(px(900.), px(4000.)));
        view.update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        draw_until(cx, "provider-key-deepseek");

        click(cx, "provider-action-azure_openai");
        view.update(cx, |view, cx| {
            view.secret
                .update(cx, |input, cx| input.set_text("azure-draft".into(), cx))
        });
        click(cx, "provider-key-openai");
        cx.simulate_input("sk-openai-draft");
        click(cx, "provider-key-deepseek");
        cx.simulate_input("sk-synthetic");
        cx.simulate_keystrokes("enter");
        crate::test_support::wait_until(cx.executor(), "the key saved", || {
            view.read_with(cx, |view, _| {
                view.connected_by_id("deepseek")
                    && view.operation.is_none()
                    && view.pending_reload.is_none()
            })
        });
        view.read_with(cx, |view, cx| {
            assert_eq!(view.secret.read(cx).buffer.text, "azure-draft");
            assert_eq!(
                view.keys[&(ProviderKind::Llm, "openai")]
                    .read(cx)
                    .buffer
                    .text,
                "sk-openai-draft"
            );
        });
        assert_eq!(stored_key(&fixture, "openai"), None);

        view.update(cx, |view, cx| {
            view.keys[&(ProviderKind::Llm, "deepseek")]
                .update(cx, |input, cx| input.set_text("sk-newer".into(), cx))
        });
        redraw(cx);
        assert!(cx.debug_bounds("provider-key-deepseek").is_some());
        assert!(cx.debug_bounds("provider-save-deepseek").is_some());
        assert!(cx.debug_bounds("provider-remove-deepseek").is_none());
        drop(view);
        fixture.shutdown();
    }

    #[gpui::test]
    fn provider_search_filters_rows_keeps_drafts_and_reveals_reconnect(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        cx.update(crate::ui::theme::UiFonts::init);
        let services = fixture.services.clone();
        let (view, cx) = cx.add_window_view(|_, cx| ProviderView::new(services.clone(), cx));
        cx.simulate_resize(gpui::size(px(900.), px(4000.)));
        view.update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        draw_until(cx, "provider-key-deepseek");
        assert!(cx.debug_bounds("provider-card-chatgpt").is_some());

        click(cx, "provider-key-deepseek");
        cx.simulate_input("sk-draft");
        click(cx, "provider-search");
        cx.simulate_input("chatgpt");
        redraw(cx);
        assert!(cx.debug_bounds("provider-card-chatgpt").is_some());
        assert!(cx.debug_bounds("provider-card-claude").is_none());
        assert!(cx.debug_bounds("provider-key-openrouter").is_none());
        assert!(cx.debug_bounds("provider-key-deepseek").is_some());

        view.update(cx, |view, cx| {
            view.search
                .update(cx, |input, cx| input.set_text("custom".into(), cx))
        });
        redraw(cx);
        assert!(cx.debug_bounds("provider-action-custom").is_some());
        assert!(cx.debug_bounds("provider-card-chatgpt").is_none());

        view.update(cx, |view, cx| {
            view.search
                .update(cx, |input, cx| input.set_text(String::new(), cx));
            view.keys[&(ProviderKind::Llm, "deepseek")]
                .update(cx, |input, cx| input.set_text(String::new(), cx));
        });
        redraw(cx);
        assert!(cx.debug_bounds("provider-key-openrouter").is_some());
        assert!(cx.debug_bounds("provider-card-claude").is_some());
        assert_eq!(
            view.read_with(cx, |view, cx| view.keys[&(ProviderKind::Llm, "deepseek")]
                .read(cx)
                .buffer
                .text
                .clone()),
            ""
        );

        view.update(cx, |view, cx| {
            view.subscription_states.insert(
                "claude",
                SubscriptionStatus::NeedsReauth("Refresh token expired".into()),
            );
            view.reconnect_from_banner("claude", cx);
        });
        redraw(cx);
        assert_eq!(
            view.read_with(cx, |view, cx| view.search.read(cx).buffer.text.clone()),
            "Claude"
        );
        assert!(cx.debug_bounds("provider-card-claude").is_some());
        assert!(cx.debug_bounds("provider-key-openrouter").is_none());
        let claude = cx.debug_bounds("provider-card-claude").unwrap();
        let search = cx.debug_bounds("provider-search").unwrap();
        assert!(claude.origin.y - search.origin.y < px(400.));
        drop(view);
        fixture.shutdown();
    }

    #[gpui::test]
    fn saved_chatgpt_controls_and_refused_subscription_switch(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        seed(
            &fixture,
            vec![(
                "ai_provider:llm:anthropic",
                json!({"type": "llm", "base_url": "http://127.0.0.1:9/v1", "api_key": "sk-ant-synthetic"}),
            )],
        );
        cx.update(crate::ui::theme::UiFonts::init);
        let services = fixture.services.clone();
        let (view, cx) = cx.add_window_view(|_, cx| ProviderView::new(services, cx));
        cx.simulate_resize(gpui::size(px(900.), px(4000.)));
        view.update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        draw_until(cx, "provider-connected-anthropic");

        view.update(cx, |view, cx| {
            view.subscription_states
                .insert("chatgpt", SubscriptionStatus::Connected);
            view.chatgpt_accounts = vec![
                ("oaiapp_a".into(), "alex@example.com".into()),
                ("oaiapp_b".into(), "sam@example.com".into()),
            ];
            view.chatgpt_active = Some("oaiapp_a".into());
            cx.notify();
        });
        view.update(cx, |view, cx| view.toggle_subscription("chatgpt", cx));
        redraw(cx);
        for id in [
            "subscription-reconnect-chatgpt",
            "subscription-switch-chatgpt",
            "subscription-disconnect-chatgpt",
        ] {
            assert!(cx.debug_bounds(id).is_some(), "{id} missing");
        }
        view.update(cx, |view, cx| {
            view.subscription_states
                .insert("chatgpt", SubscriptionStatus::Disconnected);
            cx.notify();
        });
        redraw(cx);
        for id in [
            "subscription-connect-chatgpt-0",
            "subscription-connect-chatgpt-1",
            "subscription-connect-chatgpt-new",
        ] {
            assert!(cx.debug_bounds(id).is_some(), "{id} missing");
        }
        view.update(cx, |view, cx| view.toggle_subscription("chatgpt", cx));

        view.update(cx, |view, cx| view.toggle_address("anthropic", cx));
        redraw(cx);
        view.update(cx, |view, cx| {
            view.base.update(cx, |input, cx| {
                input.set_text("http://127.0.0.1:8/v1".into(), cx)
            })
        });
        view.update(cx, |view, cx| {
            view.toggle_subscription("github_copilot", cx)
        });
        view.read_with(cx, |view, cx| {
            assert_eq!(view.expanded, Some("anthropic"));
            assert!(view.address_open);
            assert_eq!(view.base.read(cx).buffer.text, "http://127.0.0.1:8/v1");
        });
        drop(view);
        fixture.shutdown();
    }

    #[test]
    fn inline_key_save_never_overwrites_a_newer_key_and_reports_a_failed_restore() {
        type Store = Arc<std::sync::Mutex<Option<String>>>;
        let keyring = |store: &Store, fail_after: Option<usize>, reads_before_failing: usize| {
            let reads = store.clone();
            let writes = store.clone();
            let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let read_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let reader: crate::meeting::config::SecretResolver = Arc::new(move |_, _| {
                let readable = read_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    < reads_before_failing;
                let value = reads.lock().unwrap().clone();
                Box::pin(async move {
                    if readable {
                        Ok(value)
                    } else {
                        Err(failure("keyring locked"))
                    }
                })
            });
            let writer: crate::meeting::subscription::SecretWriter =
                Arc::new(move |_, _, value: String| {
                    let writes = Some(count.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
                        .filter(|written| fail_after.is_none_or(|limit| *written < limit))
                        .map(|_| writes.clone());
                    Box::pin(async move {
                        let store = writes.ok_or_else(|| failure("keyring unavailable"))?;
                        *store.lock().unwrap() = (!value.is_empty()).then_some(value);
                        Ok(())
                    })
                });
            (reader, writer)
        };
        let run = |store: &Store, fail_after, reads, apply: Box<dyn FnOnce() -> Result<()>>| {
            let (reader, writer) = keyring(store, fail_after, reads);
            futures::executor::block_on(store_inline_key(
                ProviderKind::Llm,
                "openai",
                "sk-new".into(),
                false,
                None,
                reader,
                writer,
                move || async move { apply() },
            ))
        };

        let store: Store = Arc::new(std::sync::Mutex::new(Some("sk-old".into())));
        let newer = store.clone();
        let error = run(
            &store,
            None,
            usize::MAX,
            Box::new(move || {
                *newer.lock().unwrap() = Some("sk-newer".into());
                Err(failure("stale"))
            }),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(store.lock().unwrap().as_deref(), Some("sk-newer"));
        assert!(error.contains("another API key was saved"), "{error}");

        let store: Store = Arc::new(std::sync::Mutex::new(None));
        let error = run(
            &store,
            Some(1),
            usize::MAX,
            Box::new(|| Err(failure("stale"))),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(store.lock().unwrap().as_deref(), Some("sk-new"));
        assert!(error.contains("settings did not update"), "{error}");
        assert!(!error.contains("sk-"), "{error}");

        let store: Store = Arc::new(std::sync::Mutex::new(Some("sk-old".into())));
        let error = run(&store, None, 1, Box::new(|| Err(failure("stale"))))
            .unwrap_err()
            .to_string();
        assert_eq!(store.lock().unwrap().as_deref(), Some("sk-new"));
        assert!(error.contains("couldn't be checked"), "{error}");
        assert!(!error.contains("another API key"), "{error}");

        let store: Store = Arc::new(std::sync::Mutex::new(Some("sk-old".into())));
        let cleared = store.clone();
        let error = run(
            &store,
            None,
            usize::MAX,
            Box::new(move || {
                *cleared.lock().unwrap() = None;
                Err(failure("stale"))
            }),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(store.lock().unwrap().as_deref(), None);
        assert!(error.contains("no longer in the system keyring"), "{error}");
        assert!(!error.contains("another API key"), "{error}");
    }

    #[gpui::test]
    fn inline_key_changes_keep_the_keyring_when_settings_are_stale(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        seed(
            &fixture,
            vec![(
                "ai_provider:llm:deepseek",
                json!({"type": "llm", "base_url": "", "api_key": ""}),
            )],
        );
        futures::executor::block_on((fixture.services.secret_write)(
            ProviderKind::Llm,
            "deepseek".into(),
            "sk-old-synthetic".into(),
        ))
        .unwrap();
        cx.update(crate::ui::theme::UiFonts::init);
        let services = fixture.services.clone();
        let (view, cx) = cx.add_window_view(|_, cx| ProviderView::new(services.clone(), cx));
        cx.simulate_resize(gpui::size(px(900.), px(4000.)));
        view.update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        draw_until(cx, "provider-remove-deepseek");
        let settled = |cx: &mut gpui::VisualTestContext| {
            crate::test_support::wait_until(cx.executor(), "the key change settled", || {
                view.read_with(cx, |view, _| {
                    view.operation.is_none() && view.pending_reload.is_none()
                })
            });
            redraw(cx);
        };

        let stale = |view: &mut ProviderView, key: &str| {
            view.snapshot.as_mut().unwrap().values.insert(
                key.into(),
                r#"{"type":"llm","base_url":"","api_key":"","stale":true}"#.into(),
            );
        };
        view.update(cx, |view, _| stale(view, "ai_provider:llm:deepseek"));
        click(cx, "provider-remove-deepseek");
        settled(cx);
        assert_eq!(
            stored_key(&fixture, "deepseek").as_deref(),
            Some("sk-old-synthetic")
        );
        let status = view.read_with(cx, |view, _| view.status.clone());
        assert!(status.contains("was not removed"), "{status}");
        assert!(!status.contains("sk-"), "{status}");
        assert!(cx.debug_bounds("provider-remove-deepseek").is_some());

        view.update(cx, |view, _| {
            view.snapshot
                .as_mut()
                .unwrap()
                .values
                .remove("ai_provider:llm:openai");
        });
        seed(
            &fixture,
            vec![(
                "ai_provider:llm:openai",
                json!({"type": "llm", "base_url": "", "api_key": ""}),
            )],
        );
        click(cx, "provider-key-openai");
        cx.simulate_input("sk-new-synthetic");
        cx.simulate_keystrokes("enter");
        settled(cx);
        assert_eq!(stored_key(&fixture, "openai"), None);
        let status = view.read_with(cx, |view, _| view.status.clone());
        assert!(status.contains("was not saved"), "{status}");
        assert!(!status.contains("sk-"), "{status}");
        view.read_with(cx, |view, cx| {
            assert_eq!(
                view.keys[&(ProviderKind::Llm, "openai")]
                    .read(cx)
                    .buffer
                    .text,
                "sk-new-synthetic"
            );
        });
        assert!(cx.debug_bounds("provider-save-openai").is_some());

        cx.simulate_keystrokes("enter");
        settled(cx);
        assert_eq!(
            stored_key(&fixture, "openai").as_deref(),
            Some("sk-new-synthetic")
        );
        click(cx, "provider-remove-deepseek");
        settled(cx);
        assert_eq!(stored_key(&fixture, "deepseek"), None);
        drop(view);
        fixture.shutdown();
    }

    #[gpui::test]
    fn inline_key_remove_that_cannot_delete_keeps_remove_available(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        seed(
            &fixture,
            vec![(
                "ai_provider:llm:deepseek",
                json!({"type": "llm", "base_url": "", "api_key": ""}),
            )],
        );
        futures::executor::block_on((fixture.services.secret_write)(
            ProviderKind::Llm,
            "deepseek".into(),
            "sk-old-synthetic".into(),
        ))
        .unwrap();
        let locked = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut services = fixture.services.clone();
        let write = fixture.services.secret_write.clone();
        let gate = locked.clone();
        services.secret_write = Arc::new(move |kind, provider, value: String| {
            if value.is_empty() && gate.load(std::sync::atomic::Ordering::SeqCst) {
                return Box::pin(async { Err(failure("keyring locked")) });
            }
            write(kind, provider, value)
        });
        cx.update(crate::ui::theme::UiFonts::init);
        let (view, cx) = cx.add_window_view(|_, cx| ProviderView::new(services, cx));
        cx.simulate_resize(gpui::size(px(900.), px(4000.)));
        view.update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        draw_until(cx, "provider-remove-deepseek");
        let settled = |cx: &mut gpui::VisualTestContext| {
            crate::test_support::wait_until(cx.executor(), "the key change settled", || {
                view.read_with(cx, |view, _| {
                    view.operation.is_none() && view.pending_reload.is_none()
                })
            });
            redraw(cx);
        };

        click(cx, "provider-remove-deepseek");
        settled(cx);
        assert_eq!(
            stored_key(&fixture, "deepseek").as_deref(),
            Some("sk-old-synthetic")
        );
        let status = view.read_with(cx, |view, _| view.status.clone());
        assert!(status.contains("can still use it"), "{status}");
        assert!(!status.contains("sk-"), "{status}");
        assert!(cx.debug_bounds("provider-remove-deepseek").is_some());

        locked.store(false, std::sync::atomic::Ordering::SeqCst);
        click(cx, "provider-remove-deepseek");
        settled(cx);
        assert_eq!(stored_key(&fixture, "deepseek"), None);
        drop(view);
        fixture.shutdown();
    }

    #[gpui::test]
    fn default_model_picker_tells_long_similar_model_ids_apart(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        let long_a = "team-responses-reasoning-high-2026-12-01";
        let long_b = "team-responses-reasoning-high-2026-11-15";
        let server = futures::executor::block_on(async {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/v1/models"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": [{ "id": long_a }, { "id": long_b }]
                })))
                .mount(&server)
                .await;
            server
        });
        seed(
            &fixture,
            vec![
                (
                    "ai_provider:llm:custom",
                    json!({"type": "llm", "base_url": format!("{}/v1", server.uri()), "api_key": ""}),
                ),
                ("current_llm_provider", json!("custom")),
                ("current_llm_model", json!("")),
            ],
        );
        cx.update(crate::ui::theme::UiFonts::init);
        let services = fixture.services.clone();
        let (view, cx) = cx.add_window_view(|_, cx| ProviderView::new(services, cx));
        cx.simulate_resize(gpui::size(px(900.), px(2000.)));
        view.update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        draw_until(cx, "model-select");
        click(cx, "model-select");
        let a = format!("model-option-custom:{long_a}");
        let b = format!("model-option-custom:{long_b}");
        let a: &'static str = Box::leak(a.into_boxed_str());
        let b: &'static str = Box::leak(b.into_boxed_str());
        draw_until(cx, a);

        cx.simulate_keystrokes("down down");
        redraw(cx);
        let idle = cx.debug_bounds(a).unwrap();
        let active = cx.debug_bounds(b).unwrap();
        assert!(active.size.height > idle.size.height);
        cx.simulate_keystrokes("enter");
        crate::test_support::wait_until(cx.executor(), "the long model ID saved", || {
            view.read_with(cx, |view, _| {
                view.operation.is_none() && view.pending_reload.is_none() && view.draft.is_none()
            })
        });
        assert_eq!(fixture.setting("current_llm_model").unwrap(), long_b);
        drop(view);
        fixture.shutdown();
    }

    #[gpui::test]
    fn narrow_settings_give_the_default_model_its_own_line(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        seed(
            &fixture,
            vec![
                ("current_stt_provider", json!("custom")),
                (
                    "current_stt_model",
                    json!("team-whisper-large-v3-turbo-swedish-2026-12-01"),
                ),
                ("current_llm_provider", json!("custom")),
                (
                    "current_llm_model",
                    json!("team-responses-reasoning-high-2026-12-01"),
                ),
            ],
        );
        cx.update(crate::ui::theme::UiFonts::init);
        let services = fixture.services.clone();
        let (view, cx) = cx.add_window_view(|_, cx| ProviderView::new(services, cx));
        cx.simulate_resize(gpui::size(px(240.), px(2000.)));
        crate::test_support::wait_until(cx.executor(), "the saved models", || {
            view.read_with(cx, |view, _| view.snapshot.is_some())
        });
        for kind in [ProviderKind::Stt, ProviderKind::Llm] {
            view.update(cx, |view, cx| view.select_kind(kind, cx));
            draw_until(cx, "model-select");
            redraw(cx);
            let select = cx.debug_bounds("model-select").unwrap();
            assert!(select.size.width >= px(120.), "{:?}", select.size.width);
            assert!(select.right() <= px(224.), "{:?}", select.right());
        }
        drop(view);
        fixture.shutdown();
    }

    #[gpui::test]
    fn a_long_intelligence_key_offer_fits_beside_the_settings_navigation(cx: &mut TestAppContext) {
        struct Page(Entity<ProviderView>);
        impl Render for Page {
            fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                div()
                    .pl(super::super::navigation_width(cx))
                    .child(self.0.clone())
            }
        }

        let fixture = fixture(cx);
        futures::executor::block_on((fixture.services.secret_write)(
            ProviderKind::Llm,
            openrouter::PROVIDER.into(),
            "sk-or-synthetic".into(),
        ))
        .unwrap();
        seed(
            &fixture,
            vec![(
                "ai_provider:llm:openrouter",
                json!({"type": "llm", "base_url": openrouter::DEFAULT_BASE, "api_key": ""}),
            )],
        );
        cx.update(|cx| {
            crate::ui::theme::UiFonts::init(cx);
            cx.set_global(crate::i18n::LocaleState::new("ru"));
        });
        let services = fixture.services.clone();
        let (page, cx) =
            cx.add_window_view(|_, cx| Page(cx.new(|cx| ProviderView::new(services, cx))));
        page.update(cx, |page, cx| {
            page.0
                .update(cx, |view, cx| view.select_kind(ProviderKind::Stt, cx))
        });
        for width in [500., 725., 760., 910.] {
            cx.simulate_resize(gpui::size(px(width), px(6000.)));
            draw_until(cx, "provider-share-openrouter");
            redraw(cx);
            let card = cx.debug_bounds("provider-card-openrouter").unwrap();
            let share = cx.debug_bounds("provider-share-openrouter").unwrap();
            let key = cx.debug_bounds("provider-key-openrouter").unwrap();
            let more = cx.debug_bounds("provider-address-openrouter").unwrap();
            assert!(card.right() <= px(width), "{width}: {card:?}");
            assert!(share.right() < card.right(), "{width}: {share:?} {card:?}");
            assert!(more.right() < card.right(), "{width}: {more:?} {card:?}");
            assert!(!share.intersects(&key), "{width}: {share:?} {key:?}");
            assert!(!share.intersects(&more), "{width}: {share:?} {more:?}");
            assert!(key.right() < more.left(), "{width}: {key:?} {more:?}");
            assert!(key.size.width >= px(96.), "{width}: {key:?}");
            assert!(card.size.height < px(500.), "{width}: {card:?}");
        }
        drop(page);
        fixture.shutdown();
    }

    #[gpui::test]
    fn a_long_disconnect_label_leaves_room_for_the_address_button(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        futures::executor::block_on((fixture.services.secret_write)(
            ProviderKind::Llm,
            openrouter::PROVIDER.into(),
            "sk-or-synthetic".into(),
        ))
        .unwrap();
        seed(
            &fixture,
            vec![
                (
                    "ai_provider:llm:openrouter",
                    json!({"type": "llm", "base_url": openrouter::DEFAULT_BASE, "api_key": ""}),
                ),
                (
                    "ai_provider:stt:openrouter",
                    json!({"type": "stt", "base_url": "", "api_key": "", "shared_with_intelligence": true}),
                ),
            ],
        );
        cx.update(|cx| {
            crate::ui::theme::UiFonts::init(cx);
            cx.set_global(crate::i18n::LocaleState::new("ru"));
        });
        let services = fixture.services.clone();
        let (view, cx) = cx.add_window_view(|_, cx| ProviderView::new(services, cx));
        view.update(cx, |view, cx| view.select_kind(ProviderKind::Stt, cx));
        for window_width in [427., 512.] {
            let width = px(window_width) - cx.update(|_, cx| super::super::navigation_width(cx));
            cx.simulate_resize(gpui::size(width, px(6000.)));
            draw_until(cx, "provider-remove-openrouter");
            redraw(cx);
            let card = cx.debug_bounds("provider-card-openrouter").unwrap();
            let disconnect = cx.debug_bounds("provider-remove-openrouter").unwrap();
            let more = cx.debug_bounds("provider-address-openrouter").unwrap();
            assert!(
                disconnect.right() < card.right(),
                "{window_width}: {disconnect:?} {card:?}"
            );
            assert!(
                more.right() < card.right(),
                "{window_width}: {more:?} {card:?}"
            );
            assert!(
                !disconnect.intersects(&more),
                "{window_width}: {disconnect:?} {more:?}"
            );
        }
        drop(view);
        fixture.shutdown();
    }

    #[gpui::test]
    fn subscription_buttons_stay_inside_a_narrow_card(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        cx.update(crate::ui::theme::UiFonts::init);
        let services = fixture.services.clone();
        let (view, cx) = cx.add_window_view(|_, cx| ProviderView::new(services, cx));
        view.update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        let width = px(500.) - cx.update(|_, cx| super::super::navigation_width(cx)) - px(40.);
        cx.simulate_resize(gpui::size(width, px(12000.)));
        draw_until(cx, "provider-card-github_copilot");
        view.update(cx, |view, cx| {
            view.toggle_subscription("github_copilot", cx)
        });
        let connect = "subscription-connect-github_copilot";
        let switch = "subscription-use-github_copilot";
        let reconnect = "subscription-reconnect-github_copilot";
        let disconnect = "subscription-disconnect-github_copilot";
        for (state, buttons) in [
            (SubscriptionStatus::Disconnected, vec![connect]),
            (
                SubscriptionStatus::CleanupRequired,
                vec![connect, disconnect],
            ),
            (
                SubscriptionStatus::Connected,
                vec![switch, reconnect, disconnect],
            ),
            (
                SubscriptionStatus::NeedsReauth("Expired".into()),
                vec![reconnect, disconnect],
            ),
        ] {
            view.update(cx, |view, cx| {
                view.subscription_states
                    .insert("github_copilot", state.clone());
                cx.notify();
            });
            redraw(cx);
            let card = cx.debug_bounds("provider-card-github_copilot").unwrap();
            let bounds: Vec<_> = buttons
                .iter()
                .map(|button| cx.debug_bounds(button).unwrap())
                .collect();
            for (index, button) in bounds.iter().enumerate() {
                assert!(
                    button.right() <= card.right() - px(16.),
                    "{state:?} {button:?} {card:?}"
                );
                assert!(
                    bounds[index + 1..]
                        .iter()
                        .all(|other| !other.intersects(button)),
                    "{state:?} {bounds:?}"
                );
            }
        }
        drop(view);
        fixture.shutdown();
    }

    #[gpui::test]
    fn provider_search_and_set_up_buttons_fit_at_high_zoom(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        cx.update(|cx| {
            crate::ui::theme::UiFonts::init(cx);
            cx.set_global(crate::i18n::LocaleState::new("uk"));
        });
        let services = fixture.services.clone();
        let (view, cx) = cx.add_window_view(|_, cx| ProviderView::new(services, cx));
        view.update(cx, |view, cx| view.select_kind(ProviderKind::Stt, cx));
        let width = px(427.) - cx.update(|_, cx| super::super::navigation_width(cx)) - px(40.);
        cx.simulate_resize(gpui::size(width, px(12000.)));
        draw_until(cx, "provider-action-custom");
        redraw(cx);
        let search = cx.debug_bounds("provider-search").unwrap();
        let card = cx.debug_bounds("provider-card-custom").unwrap();
        let action = cx.debug_bounds("provider-action-custom").unwrap();
        assert!(search.right() <= width, "{search:?}");
        assert!(action.right() < card.right(), "{action:?} {card:?}");
        view.update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        let width = px(500.) - cx.update(|_, cx| super::super::navigation_width(cx)) - px(40.);
        cx.simulate_resize(gpui::size(width, px(12000.)));
        draw_until(cx, "provider-action-litellm");
        redraw(cx);
        let card = cx.debug_bounds("provider-card-litellm").unwrap();
        assert!(card.size.height < px(400.), "{card:?}");
        drop(view);
        fixture.shutdown();
    }

    #[gpui::test]
    fn default_model_picker_searches_jumps_and_saves_model_with_effort(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        let local = "http://127.0.0.1:9/v1";
        let server = futures::executor::block_on(async {
            let server = wiremock::MockServer::start().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/v1/models"))
                .and(wiremock::matchers::header(
                    "authorization",
                    "Bearer xai-synthetic",
                ))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "data": [{ "id": "grok-synthetic-1" }, { "id": "grok-synthetic-2" }]
                })))
                .mount(&server)
                .await;
            server
        });
        let discovered = format!("{}/v1", server.uri());
        seed(
            &fixture,
            vec![
                (
                    "ai_provider:llm:xai",
                    json!({"type": "llm", "base_url": discovered, "api_key": "xai-synthetic"}),
                ),
                (
                    "ai_provider:llm:anthropic",
                    json!({"type": "llm", "base_url": local, "api_key": "sk-ant-synthetic"}),
                ),
                (
                    "ai_provider:llm:openai",
                    json!({"type": "llm", "base_url": local, "api_key": "sk-synthetic"}),
                ),
                ("current_llm_provider", json!("openai")),
                ("current_llm_model", json!("gpt-synthetic")),
            ],
        );
        cx.update(crate::ui::theme::UiFonts::init);
        let services = fixture.services.clone();
        let (view, cx) = cx.add_window_view(|_, cx| ProviderView::new(services, cx));
        cx.simulate_resize(gpui::size(px(900.), px(2000.)));
        view.update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        draw_until(cx, "provider-connected-anthropic");
        assert!(cx.debug_bounds("model-picker").is_none());

        click(cx, "model-select");
        draw_until(cx, "model-picker");
        assert!(cx.debug_bounds("model-rail-anthropic").is_some());
        assert!(cx.debug_bounds("model-rail-openai").is_some());
        assert!(cx.debug_bounds("model-rail-xai").is_some());
        assert!(cx.debug_bounds("model-rail-deepseek").is_none());
        assert!(
            cx.debug_bounds("model-option-openai:gpt-synthetic")
                .is_some()
        );
        assert_eq!(
            view.read_with(cx, |view, cx| view.picker_active(cx)),
            Some(("openai", "gpt-synthetic".to_owned()))
        );
        cx.simulate_keystrokes("down");
        assert_eq!(
            view.read_with(cx, |view, cx| view.picker_active(cx)),
            Some(("openai", String::new())),
            "the row that takes a model ID"
        );
        cx.simulate_keystrokes("down");
        let next = view
            .read_with(cx, |view, cx| view.picker_active(cx))
            .unwrap();
        assert_eq!(next.0, "anthropic");
        cx.simulate_keystrokes("right");
        assert_eq!(
            view.read_with(cx, |view, _| view.effort_for.clone()),
            Some(next)
        );
        cx.simulate_keystrokes("left");
        assert_eq!(view.read_with(cx, |view, _| view.effort_for.clone()), None);
        cx.simulate_keystrokes("up up");
        assert_eq!(
            view.read_with(cx, |view, cx| view.picker_active(cx)),
            Some(("openai", "gpt-synthetic".to_owned()))
        );

        click(cx, "model-rail-xai");
        draw_until(cx, "model-option-xai:grok-synthetic-1");
        assert!(
            cx.debug_bounds("model-option-xai:grok-synthetic-2")
                .is_some()
        );

        click(cx, "model-rail-anthropic");
        assert_eq!(
            view.read_with(cx, |view, _| view.picker_group),
            Some("anthropic")
        );

        cx.simulate_input("sonnet");
        redraw(cx);
        assert!(
            cx.debug_bounds("model-option-anthropic:claude-sonnet-5-5")
                .is_some()
        );
        assert!(
            cx.debug_bounds("model-option-anthropic:claude-opus-5-5")
                .is_none()
        );
        assert!(cx.debug_bounds("model-group-openai").is_none());

        click(cx, "model-effort-anthropic:claude-sonnet-5-5");
        assert!(cx.debug_bounds("effort-high").is_some());
        assert!(cx.debug_bounds("model-picker-list").is_none());
        click(cx, "effort-high");
        crate::test_support::wait_until(cx.executor(), "the model and effort saved", || {
            view.read_with(cx, |view, _| {
                view.operation.is_none() && view.pending_reload.is_none() && view.draft.is_none()
            })
        });
        assert!(!view.read_with(cx, |view, _| view.model_menu));
        assert_eq!(
            fixture.setting("current_llm_provider").unwrap(),
            "anthropic"
        );
        assert_eq!(
            fixture.setting("current_llm_model").unwrap(),
            "claude-sonnet-5-5"
        );
        assert_eq!(
            fixture.setting("current_llm_reasoning_effort").unwrap(),
            "high"
        );

        click(cx, "model-select");
        click(cx, "model-rail-openai");
        click(cx, "model-option-openai:gpt-synthetic");
        crate::test_support::wait_until(cx.executor(), "the other provider saved", || {
            view.read_with(cx, |view, _| {
                view.operation.is_none() && view.pending_reload.is_none() && view.draft.is_none()
            })
        });
        assert_eq!(fixture.setting("current_llm_provider").unwrap(), "openai");
        assert_eq!(
            fixture.setting("current_llm_model").unwrap(),
            "gpt-synthetic"
        );
        assert_eq!(
            fixture.setting("current_llm_reasoning_effort").unwrap(),
            "default"
        );

        click(cx, "model-select");
        cx.simulate_input("sonnet");
        redraw(cx);
        assert!(cx.debug_bounds("model-rail").is_none());
        view.update(cx, |view, cx| {
            view.picker_search
                .update(cx, |input, cx| input.set_text(String::new(), cx))
        });
        redraw(cx);
        assert!(cx.debug_bounds("model-rail").is_some());
        cx.simulate_input("opus 5");
        redraw(cx);
        cx.simulate_keystrokes("enter");
        crate::test_support::wait_until(cx.executor(), "the searched model saved", || {
            view.read_with(cx, |view, _| {
                view.operation.is_none() && view.pending_reload.is_none() && view.draft.is_none()
            })
        });
        assert_eq!(
            fixture.setting("current_llm_provider").unwrap(),
            "anthropic"
        );
        assert_eq!(
            fixture.setting("current_llm_model").unwrap(),
            "claude-opus-5-5"
        );

        click(cx, "model-select");
        cx.simulate_keystrokes("escape");
        redraw(cx);
        assert!(cx.debug_bounds("model-picker").is_none());
        drop(view);
        fixture.shutdown();
    }

    #[gpui::test]
    fn default_model_picker_takes_a_model_id_for_a_custom_transcription_endpoint(
        cx: &mut TestAppContext,
    ) {
        let fixture = fixture(cx);
        let local = "http://127.0.0.1:9/v1";
        seed(
            &fixture,
            vec![
                (
                    "ai_provider:stt:deepgram",
                    json!({"type": "stt", "base_url": local, "api_key": "dg-synthetic"}),
                ),
                (
                    "ai_provider:stt:custom",
                    json!({"type": "stt", "base_url": local, "api_key": ""}),
                ),
                ("current_stt_provider", json!("deepgram")),
                ("current_stt_model", json!("nova-3-general")),
            ],
        );
        cx.update(crate::ui::theme::UiFonts::init);
        let services = fixture.services.clone();
        let (view, cx) = cx.add_window_view(|_, cx| ProviderView::new(services, cx));
        cx.simulate_resize(gpui::size(px(900.), px(2000.)));
        view.update(cx, |view, cx| view.select_kind(ProviderKind::Stt, cx));
        draw_until(cx, "model-select");

        click(cx, "model-select");
        draw_until(cx, "model-custom-custom");
        assert!(cx.debug_bounds("model-option-custom:").is_none());
        click(cx, "model-custom-custom");
        cx.simulate_input("whisper-synthetic");
        cx.simulate_keystrokes("enter");
        crate::test_support::wait_until(cx.executor(), "the custom model ID saved", || {
            view.read_with(cx, |view, _| {
                view.operation.is_none() && view.pending_reload.is_none() && view.draft.is_none()
            })
        });
        assert_eq!(fixture.setting("current_stt_provider").unwrap(), "custom");
        assert_eq!(
            fixture.setting("current_stt_model").unwrap(),
            "whisper-synthetic"
        );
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
        let (statements, _) = futures::executor::block_on(
            fixture
                .runtime
                .service(move |_| async move { paid_defaults(&services).await })
                .unwrap()
                .receive(),
        )
        .unwrap();
        assert!(!statements.is_empty());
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

        fixture.pick("soniqo", cx);
        assert_eq!(fixture.setting("current_stt_provider").unwrap(), "deepgram");
        fixture.view.read_with(cx, |view, _| {
            assert!(
                view.status.contains("Pick a model to download"),
                "{}",
                view.status
            );
        });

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

        if crate::product::local::whisper::unavailable().is_none() {
            fixture.pick("local_file", cx);
            fixture.view.read_with(cx, |view, _| {
                assert_eq!(view.provider(), "local_file");
                assert!(view.model_menu);
            });
            assert_eq!(fixture.setting("current_stt_provider").unwrap(), "deepgram");
        }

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
        cx.simulate_resize(gpui::size(px(900.), px(4000.)));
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
        transcription.update(cx, |view, cx| {
            view.expanded = Some("assemblyai");
            view.secret
                .update(cx, |input, cx| input.set_text("typed-key".into(), cx));
            view.dirty_card = true;
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));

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
        let profile = tempfile::tempdir().unwrap();
        cx.update(|window, cx| {
            cx.set_global(crate::zoom::Zoom::load_or(
                profile.path().join("zoom"),
                Some("2".into()),
            ));
            assert_eq!(crate::zoom::factor(cx), 2.);
            window.refresh();
        });
        cx.run_until_parked();
        let zoomed = cx.debug_bounds("add-model").expect("Add model at 200%");
        assert!(zoomed.top() >= px(0.), "{zoomed:?} is cut off at the top");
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
    fn a_litellm_key_stays_with_the_gateway_it_was_saved_for(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        let save = |base: &str, key: &str, cx: &mut TestAppContext| {
            let (base, key) = (base.to_owned(), key.to_owned());
            fixture.view.update(cx, |view, cx| {
                view.select_kind(ProviderKind::Llm, cx);
                view.expanded = Some(litellm::PROVIDER);
                view.base.update(cx, |input, cx| input.set_text(base, cx));
                view.secret.update(cx, |input, cx| input.set_text(key, cx));
                view.save_provider(cx);
            });
            fixture.settle(cx);
        };
        let saved_key = || {
            let secret = fixture.services.secret.clone();
            futures::executor::block_on(
                fixture
                    .runtime
                    .service(move |_| async move {
                        secret(ProviderKind::Llm, litellm::PROVIDER.into()).await
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap()
        };
        let key_for = |base: &str| litellm::key_for(&saved_key().unwrap_or_default(), base);
        let status =
            |cx: &mut TestAppContext| fixture.view.read_with(cx, |view, _| view.status.clone());

        save(
            "https://gw.example.com/litellm/v1",
            "sk-virtual-fixture",
            cx,
        );
        assert_eq!(
            key_for("https://gw.example.com/litellm/v1"),
            Ok(Some("sk-virtual-fixture".into()))
        );
        assert!(!saved_key().unwrap().starts_with("sk-"));
        let row = fixture.view.read_with(cx, |view, _| {
            view.snapshot.as_ref().unwrap().parsed["ai_provider:llm:litellm"].clone()
        });
        assert_eq!(
            row,
            json!({"type": "llm", "base_url": "https://gw.example.com/litellm/v1", "api_key": ""})
        );

        save("https://gw.example.com/litellm/", "", cx);
        assert_eq!(
            key_for("https://gw.example.com/litellm/"),
            Ok(Some("sk-virtual-fixture".into()))
        );

        save("https://other.example.net/v1", "", cx);
        assert_eq!(
            key_for("https://other.example.net/v1"),
            Err(litellm::KEY_FOR_OTHER_GATEWAY)
        );
        assert_eq!(
            key_for("https://gw.example.com/litellm/v1"),
            Ok(Some("sk-virtual-fixture".into()))
        );
        assert!(status(cx).contains("never sent here"));

        save("https://other.example.net/v1", "sk-other-fixture", cx);
        assert_eq!(
            key_for("https://other.example.net"),
            Ok(Some("sk-other-fixture".into()))
        );
        fixture.shutdown();
    }

    #[gpui::test]
    fn a_rejected_litellm_key_change_keeps_the_working_key(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        let (first, second) = (
            "https://gw.example.com/litellm/v1",
            "https://other.example.net/v1",
        );
        fixture
            .view
            .update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        fixture.settle(cx);
        let stale = |view: &mut ProviderView| {
            view.snapshot.as_mut().unwrap().values.insert(
                "ai_provider:llm:litellm".into(),
                r#"{"type":"llm","base_url":"","api_key":"","stale":true}"#.into(),
            );
        };
        let save = |base: &str, key: &str, rejected: bool, cx: &mut TestAppContext| {
            let (base, key) = (base.to_owned(), key.to_owned());
            fixture.view.update(cx, |view, cx| view.refresh(cx));
            fixture.settle(cx);
            fixture.view.update(cx, |view, cx| {
                if rejected {
                    stale(view);
                }
                view.expanded = Some(litellm::PROVIDER);
                view.base.update(cx, |input, cx| input.set_text(base, cx));
                view.secret.update(cx, |input, cx| input.set_text(key, cx));
                view.save_provider(cx);
            });
            fixture.settle(cx);
            fixture.view.read_with(cx, |view, _| view.status.clone())
        };
        let key_for = |base: &str| {
            litellm::key_for(
                &stored_key(&fixture, litellm::PROVIDER).unwrap_or_default(),
                base,
            )
        };
        let saved_base = || {
            let rows = futures::executor::block_on(
                fixture
                    .runtime
                    .submit(|services| async move {
                        services
                            .executor
                            .execute(
                                "SELECT value_json ->> 'base_url' AS base FROM app_settings WHERE id = 'ai_provider:llm:litellm'".into(),
                                vec![],
                            )
                            .await
                            .map_err(failure)
                    })
                    .unwrap()
                    .receive(),
            )
            .unwrap();
            rows[0]["base"].clone()
        };

        save(first, "sk-first-fixture", false, cx);
        let status = save(second, "sk-second-fixture", true, cx);
        assert!(status.contains("was not saved"), "{status}");
        assert!(!status.contains("sk-"), "{status}");
        assert_eq!(saved_base(), json!(first));
        assert_eq!(key_for(first), Ok(Some("sk-first-fixture".into())));

        let writer = fixture.services.secret_write.clone();
        let newer = litellm::bind_key(second, "sk-newer-fixture").unwrap();
        fixture.view.update(cx, |view, _| {
            let writer = writer.clone();
            view.services.secret_write = Arc::new(move |kind, provider, value: String| {
                let (writer, newer) = (writer.clone(), newer.clone());
                Box::pin(async move {
                    let concurrent = value.contains("sk-second-fixture");
                    writer(kind, provider.clone(), value).await?;
                    if concurrent {
                        writer(kind, provider, newer).await?;
                    }
                    Ok(())
                })
            });
        });
        let status = save(second, "sk-second-fixture", true, cx);
        assert!(status.contains("another API key was saved"), "{status}");
        assert_eq!(key_for(second), Ok(Some("sk-newer-fixture".into())));
        fixture
            .view
            .update(cx, |view, _| view.services.secret_write = writer.clone());

        save(first, "sk-first-fixture", false, cx);
        assert_eq!(key_for(first), Ok(Some("sk-first-fixture".into())));

        futures::executor::block_on(writer(
            ProviderKind::Llm,
            litellm::PROVIDER.into(),
            String::new(),
        ))
        .unwrap();
        let status = save(second, "sk-second-fixture", true, cx);
        assert!(status.contains("was not saved"), "{status}");
        assert_eq!(stored_key(&fixture, litellm::PROVIDER), None);
        assert_eq!(saved_base(), json!(first));

        save(second, "sk-second-fixture", false, cx);
        assert_eq!(saved_base(), json!(second));
        assert_eq!(key_for(second), Ok(Some("sk-second-fixture".into())));
        fixture.shutdown();
    }

    #[gpui::test]
    fn removing_a_litellm_key_lets_a_new_gateway_run_without_one(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        let (first, second) = (
            "https://gw.example.com/litellm/v1",
            "https://open.example.net/v1",
        );
        seed(
            &fixture,
            vec![(
                "ai_provider:llm:litellm",
                json!({"type": "llm", "base_url": second, "api_key": ""}),
            )],
        );
        futures::executor::block_on((fixture.services.secret_write)(
            ProviderKind::Llm,
            litellm::PROVIDER.into(),
            litellm::bind_key(first, "sk-first-fixture").unwrap(),
        ))
        .unwrap();
        cx.update(crate::ui::theme::UiFonts::init);
        let services = fixture.services.clone();
        let (view, cx) = cx.add_window_view(|_, cx| ProviderView::new(services.clone(), cx));
        cx.simulate_resize(gpui::size(px(900.), px(4000.)));
        view.update(cx, |view, cx| view.select_kind(ProviderKind::Llm, cx));
        let settled = |cx: &mut gpui::VisualTestContext| {
            crate::test_support::wait_until(cx.executor(), "the provider view settled", || {
                view.read_with(cx, |view, _| {
                    view.snapshot.is_some()
                        && view.operation.is_none()
                        && view.pending_reload.is_none()
                })
            });
            redraw(cx);
        };
        settled(cx);
        click(cx, "provider-action-litellm");
        draw_until(cx, "provider-remove-litellm");
        let status =
            |cx: &mut gpui::VisualTestContext| view.read_with(cx, |view, _| view.status.clone());

        view.update(cx, |view, _| {
            view.snapshot.as_mut().unwrap().values.insert(
                "ai_provider:llm:litellm".into(),
                r#"{"type":"llm","base_url":"","api_key":"","stale":true}"#.into(),
            );
        });
        click(cx, "provider-remove-litellm");
        settled(cx);
        assert!(status(cx).contains("was not removed"), "{}", status(cx));
        assert_eq!(
            litellm::key_for(&stored_key(&fixture, litellm::PROVIDER).unwrap(), first),
            Ok(Some("sk-first-fixture".into()))
        );

        view.update(cx, |view, cx| {
            view.base.update(cx, |input, cx| {
                input.set_text("https://draft.example.org/v1".into(), cx)
            });
            view.remove_key(litellm::PROVIDER, cx);
        });
        assert!(
            status(cx).contains("before removing the key"),
            "{}",
            status(cx)
        );
        assert!(stored_key(&fixture, litellm::PROVIDER).is_some());
        view.update(cx, |view, cx| {
            view.base
                .update(cx, |input, cx| input.set_text(second.into(), cx));
        });

        click(cx, "provider-remove-litellm");
        settled(cx);
        assert!(status(cx).contains("without a key"), "{}", status(cx));
        assert_eq!(stored_key(&fixture, litellm::PROVIDER), None);
        assert_eq!(litellm::key_for("", second), Ok(None));
        assert!(cx.debug_bounds("provider-remove-litellm").is_none());
        let row = view.read_with(cx, |view, _| {
            view.snapshot.as_ref().unwrap().parsed["ai_provider:llm:litellm"].clone()
        });
        assert_eq!(row["base_url"], json!(second));
        drop(view);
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

            view.ensure_models("openai".into(), true, cx);
            assert!(has_stale(view, cx));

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

        fixture.view.read_with(cx, |view, _| {
            let chatgpt_info = subscription_info("chatgpt").unwrap();
            let reason = view
                .provider_unavailable_reason(ProviderKind::Llm, chatgpt_info)
                .unwrap();
            assert!(reason.contains("Connect ChatGPT"), "{reason}");
            assert!(!reason.contains("does not have yet"), "{reason}");
        });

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
        assert_eq!(
            fixture.view.read_with(cx, |view, _| (
                view.chatgpt_accounts.clone(),
                view.chatgpt_active.clone()
            )),
            (
                vec![("oaiapp_test".to_owned(), "your ChatGPT account".to_owned())],
                Some("oaiapp_test".to_owned())
            )
        );

        fixture.view.update(cx, |view, cx| {
            view.draft = Some("chatgpt");
            view.model
                .update(cx, |input, cx| input.set_text("gpt-5.4".into(), cx));
            view.save_choice(cx);
        });
        fixture.settle(cx);
        assert_eq!(fixture.setting("current_llm_provider").unwrap(), "chatgpt");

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
        futures::executor::block_on(chatgpt_fixture.runtime.shutdown())
            .expect("normal shutdown must cancel pending ChatGPT loopback wait without timing out");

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

        fixture.pick("custom", cx);
        wait_custom_discovery(&fixture, cx);
        let keyless_ids: Vec<String> = fixture.view.read_with(cx, |view, cx| {
            view.models("custom", cx)
                .into_iter()
                .map(|(id, ..)| id)
                .collect()
        });
        assert_eq!(keyless_ids, vec!["local/llama-3.3"]);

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
        let sign_out = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let sign_out_url = format!("http://{}/", sign_out.local_addr().unwrap());
        view.update(cx, |view, cx| {
            view.oauth_endpoints.chatgpt_plan_discovery_url = sign_out_url;
            view.chatgpt_callback_port = 0;
            view.select_kind(ProviderKind::Llm, cx);
        });
        assert_eq!(
            view.read_with(cx, |view, _| view.subscription_state("chatgpt")),
            SubscriptionStatus::Outdated
        );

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
