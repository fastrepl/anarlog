use std::collections::BTreeMap;

use anlg_db_execute::TransactionStatement;
use desktop_runtime::{Result, ServiceError};
use gpui::{
    Context, Div, Entity, FontWeight, Render, SharedString, Stateful, Subscription, Window, div,
    prelude::*, px,
};
use serde_json::{Value, json};

use crate::{
    meeting::config::{ProviderKind, ProviderServices},
    ui::{
        input::{InputEvent, TextInput},
        theme::{Theme, radius, theme},
    },
};

use super::{
    controls,
    provider_catalog::{self, ProviderInfo},
};
use crate::ui::a11y::Accessible;

impl gpui::Global for ProviderServices {}

/// Shipping's `BillingProvider` runs `configurePaidSettings` each time the account turns paid,
/// including when the plan loads at launch: a missing transcription provider becomes Anarlog's
/// hosted model and a missing or unusable language model becomes Anarlog's "Auto". The
/// choices are saved, so meetings, summaries, chat and the provider notices all use them.
pub fn configure_when_paid(services: ProviderServices, cx: &mut gpui::App) -> Subscription {
    // Unpaid until the plan loads, like shipping's pending claims.
    let mut paid = false;
    let mut check = move |cx: &mut gpui::App| {
        let now = super::account::is_paid(cx);
        if now && !paid {
            let services = services.clone();
            // The API key lookup needs Tokio, so the whole check runs as a runtime job.
            match services
                .runtime
                .clone()
                .service(move |_| async move { configure_paid(&services).await })
            {
                Ok(reply) => cx
                    .spawn(async move |_| {
                        if let Err(error) = reply.receive().await {
                            tracing::warn!(%error, "paid AI defaults were not saved");
                        }
                    })
                    .detach(),
                Err(error) => tracing::warn!(%error, "paid AI defaults were not saved"),
            }
        }
        paid = now;
    };
    check(cx);
    cx.observe_global::<super::account::Account>(check)
}

/// The settings `configure_paid` may write.
const PAID_KEYS: [&str; 4] = [
    "current_stt_provider",
    "current_stt_model",
    "current_llm_provider",
    "current_llm_model",
];

async fn configure_paid(services: &ProviderServices) -> Result<()> {
    let statements = paid_defaults(services).await?;
    if statements.is_empty() {
        return Ok(());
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
        .await
}

/// The writes that give a paid account Anarlog's hosted models where it has no usable choice.
/// Each applies only while its setting still holds the value read here, so a choice saved in
/// between wins and the whole fallback rolls back.
async fn paid_defaults(services: &ProviderServices) -> Result<Vec<TransactionStatement>> {
    // Read before deciding: a save landing after this read fails the comparison below.
    let stored = services
        .runtime
        .submit(|services| async move {
            let rows = services
                .executor
                .execute(
                    "SELECT id, value_json FROM app_settings WHERE id IN (?,?,?,?)".into(),
                    PAID_KEYS.iter().map(|key| json!(key)).collect(),
                )
                .await
                .map_err(failure)?;
            Ok(rows
                .iter()
                .filter_map(|row| {
                    Some((
                        row["id"].as_str()?.to_owned(),
                        row["value_json"].as_str()?.to_owned(),
                    ))
                })
                .collect::<BTreeMap<_, _>>())
        })?
        .receive()
        .await?;
    let preferences = crate::meeting::config::preferences(&services.runtime).await?;
    let mut values = Vec::new();
    if preferences.text("current_stt_provider").is_empty() {
        values.extend([
            ("current_stt_provider", "anarlog"),
            ("current_stt_model", "cloud"),
        ]);
    }
    if uses_hosted_llm(services, &preferences).await {
        values.extend([
            ("current_llm_provider", "anarlog"),
            ("current_llm_model", "Auto"),
        ]);
    }
    Ok(values
        .into_iter()
        .map(|(key, value)| {
            compare_and_set(key, &json!(value), stored.get(key).map(String::as_str))
        })
        .collect())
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

    fn has_stored_api_key(&self, kind: ProviderKind, provider: &str) -> bool {
        self.parsed
            .get(&format!("ai_provider:{}:{provider}", kind.key()))
            .and_then(|value| value["api_key"].as_str())
            .is_some_and(|key| !key.trim().is_empty())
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
        if matches!(provider, "local" | "local_file") {
            return Err(failure("Start local models using Manage local models."));
        }
        let key = format!("ai_provider:{}:{provider}", kind.key());
        let config = self.provider_config(kind, provider, &key, base, has_api_key)?;
        let mut values = vec![
            (format!("current_{}_provider", kind.key()), json!(provider)),
            (format!("current_{}_model", kind.key()), json!(model.trim())),
            (key, config),
        ];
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
    ) -> Result<TransactionStatement> {
        let key = format!("ai_provider:{}:{provider}", kind.key());
        let config = self.provider_config(kind, provider, &key, base, has_api_key)?;
        Ok(self.upsert(key, config))
    }

    /// The stored row with `base_url` replaced, in shipping's `{type, base_url, api_key}`
    /// shape; keys live in the keyring, so `api_key` stays empty. Unknown fields are kept.
    fn provider_config(
        &self,
        kind: ProviderKind,
        provider: &str,
        key: &str,
        base: &str,
        has_api_key: bool,
    ) -> Result<Value> {
        if !base.is_empty() {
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
        let mut config: Value = self
            .values
            .get(key)
            .map(|value| serde_json::from_str(value))
            .transpose()
            .map_err(failure)?
            .unwrap_or_else(|| json!({}));
        let object = config.as_object_mut().ok_or_else(|| {
            failure("Stored provider configuration is malformed; it was preserved.")
        })?;
        object.insert("base_url".into(), json!(base));
        object.entry("type").or_insert(json!(kind.key()));
        object.entry("api_key").or_insert(json!(""));
        Ok(config)
    }

    fn upsert(&self, key: String, value: Value) -> TransactionStatement {
        compare_and_set(&key, &value, self.values.get(&key).map(String::as_str))
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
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

fn is_local_stt_provider(kind: ProviderKind, provider: &str) -> bool {
    kind == ProviderKind::Stt && matches!(provider, "soniqo" | "apple_speech")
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

/// `settings/ai/{stt,llm}`: "Model being used" plus the provider cards. Choices save as one
/// compare-and-swap transaction; API keys go to the system keyring.
#[derive(Clone, Default)]
struct FetchedModels {
    signature: String,
    request_id: u64,
    models: Vec<super::provider_models::ModelEntry>,
    loading: bool,
    loaded: bool,
}

pub struct ProviderView {
    services: ProviderServices,
    kind: ProviderKind,
    snapshot: Option<Snapshot>,
    on_device: Option<crate::meeting::config::OnDeviceStatus>,
    on_device_loading: bool,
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
    base: Entity<TextInput>,
    secret: Entity<TextInput>,
    /// Unsaved edits to the model choice and to the expanded card, which save separately.
    dirty_choice: bool,
    dirty_card: bool,
    fetched_models: std::collections::HashMap<(ProviderKind, String), FetchedModels>,
    discovery_seq: u64,
    secret_revisions: std::collections::HashMap<(ProviderKind, String), u64>,
    generation: u64,
    operation: Option<Operation>,
    status: String,
    _subscriptions: Vec<Subscription>,
}

impl ProviderView {
    /// Shows `kind`'s page, starting from the saved choice unless edits are unsaved.
    pub fn select_kind(&mut self, kind: ProviderKind, cx: &mut Context<Self>) {
        if self.has_unsaved(cx) {
            return;
        }
        if self.kind != kind {
            self.kind = kind;
            self.expanded = None;
        }
        self.menu = false;
        self.model_menu = false;
        self.manual_model = false;
        self.effort_menu = false;
        self.refresh_on_device(cx);
        let active = self.provider();
        if !active.is_empty() {
            self.ensure_models(active, false, cx);
        }
        self.restore(cx);
    }

    pub fn new(services: ProviderServices, cx: &mut Context<Self>) -> Self {
        let model = cx.new(|cx| TextInput::new(crate::i18n::t("Select a model", cx), cx).inline());
        let search =
            cx.new(|cx| TextInput::new(crate::i18n::t("Search providers...", cx), cx).inline());
        let base = cx.new(|cx| TextInput::new(crate::i18n::t("Base URL", cx), cx));
        let secret =
            cx.new(|cx| TextInput::new(crate::i18n::t("Enter your API key", cx), cx).secret());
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
        subscriptions.push(cx.subscribe(&search, |_, _, _: &InputEvent, cx| cx.notify()));
        subscriptions.push(cx.observe_global::<crate::i18n::LocaleState>(|this, cx| {
            let model_ph = crate::i18n::t("Select a model", cx);
            this.model
                .update(cx, |input, _| input.set_placeholder(model_ph));
            let search_ph = crate::i18n::t("Search providers...", cx);
            this.search
                .update(cx, |input, _| input.set_placeholder(search_ph));
            let base_ph = crate::i18n::t("Base URL", cx);
            this.base
                .update(cx, |input, _| input.set_placeholder(base_ph));
            let secret_ph = crate::i18n::t("Enter your API key", cx);
            this.secret
                .update(cx, |input, _| input.set_placeholder(secret_ph));
            cx.notify();
        }));
        let mut view = Self {
            services,
            kind: ProviderKind::Stt,
            snapshot: None,
            on_device: None,
            on_device_loading: false,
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
            base,
            secret,
            dirty_choice: false,
            dirty_card: false,
            fetched_models: std::collections::HashMap::new(),
            discovery_seq: 0,
            secret_revisions: std::collections::HashMap::new(),
            generation: 0,
            operation: None,
            status: String::new(),
            _subscriptions: subscriptions,
        };
        view.reload(true, cx);
        view
    }

    pub fn has_unsaved(&self, cx: &gpui::App) -> bool {
        self.dirty_choice
            || self.dirty_card
            || self.queued
            || self.operation == Some(Operation::Saving)
            || [&self.model, &self.base, &self.secret]
                .into_iter()
                .any(|input| input.read(cx).buffer.marked.is_some())
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if !self.has_unsaved(cx) {
            self.reload(true, cx);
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

    fn reload(&mut self, restore: bool, cx: &mut Context<Self>) {
        if self.operation.is_some() {
            return;
        }
        self.operation = Some(Operation::Loading);
        self.on_device_loading = true;
        let generation = self.generation;
        let reply = self.services.runtime.read(desktop_runtime::CancellationToken::new(), |services| async move {
            let rows = services.executor.execute("SELECT id,value_json FROM app_settings WHERE (id LIKE 'ai_provider:%' OR id IN ('current_stt_provider','current_stt_model','current_llm_provider','current_llm_model','current_llm_reasoning_effort')) AND length(CAST(value_json AS BLOB)) <= 524288 LIMIT 256".into(), vec![]).await.map_err(failure)?;
            let values: BTreeMap<String, String> = rows.iter().map(|row| Ok((row["id"].as_str().ok_or_else(|| failure("Invalid setting ID"))?.to_owned(), row["value_json"].as_str().ok_or_else(|| failure("Invalid setting value"))?.to_owned()))).collect::<Result<_>>()?;
            let parsed = values.iter().map(|(key, value)| Ok((key.clone(), serde_json::from_str(value).map_err(failure)?))).collect::<Result<_>>()?;
            Ok(Snapshot { values, parsed })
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
                    Ok(snapshot) => {
                        this.snapshot = Some(snapshot);
                        if restore
                            && this.generation == generation
                            && !this.queued
                            && this.draft.is_none()
                        {
                            this.restore(cx);
                        }
                        if this
                            .draft
                            .is_some_and(|draft| this.current("provider") == draft)
                        {
                            this.draft = None;
                        }
                        let active = this.provider();
                        if !active.is_empty() {
                            this.ensure_models(active, !restore, cx);
                        }
                    }
                    Err(error) => this.status = error.to_string(),
                }
                this.save_queued(cx);
                cx.notify();
            });
        })
        .detach();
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
            .and_then(|snapshot| {
                snapshot
                    .parsed
                    .get(&format!("ai_provider:{}:{provider}", self.kind.key()))
            })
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
        self.base.update(cx, |input, cx| input.set_text(base, cx));
        self.secret
            .update(cx, |input, cx| input.set_text(String::new(), cx));
        self.dirty_card = false;
    }

    fn is_local_model_installed(&self, model_id: &str) -> bool {
        self.on_device
            .as_ref()
            .is_some_and(|status| status.installed_stt_models.contains(model_id))
    }

    fn provider_unavailable_reason(
        &self,
        kind: ProviderKind,
        provider: &ProviderInfo,
    ) -> Option<String> {
        if provider.subscription {
            return Some(
                "Connecting a subscription needs the browser sign-in flow, which the native app does not have yet."
                    .into(),
            );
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
            (ProviderKind::Stt, "local_file") => Some("Not available in this build.".into()),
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
        let model = self.next_model(provider, cx);
        if is_local_stt_provider(self.kind, provider) && model.is_empty() {
            self.status =
                "Download a model in Manage local models before selecting this provider.".into();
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
        if secret_rev == 0 {
            format!("{base_url}|{key_marker}|{cloud_paid}")
        } else {
            format!("{base_url}|{key_marker}|{cloud_paid}|{secret_rev}")
        }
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
        let saved_api_key = serde_json::from_str::<Value>(&key_marker)
            .ok()
            .and_then(|row| {
                row["api_key"]
                    .as_str()
                    .map(str::trim)
                    .filter(|key| !key.is_empty())
                    .map(str::to_owned)
            });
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
        let provider_for_task = provider.clone();
        let base_for_task = base_url;
        let reply = self
            .services
            .runtime
            .service(move |runtime_services| async move {
                let cancel = runtime_services.shutdown_requested;
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Ok(Vec::new()),
                    models = async {
                        let (api_key, cloud_token) = if provider_for_task == "anarlog" {
                            let token = (services.cloud)()
                                .await
                                .ok()
                                .map(|access| access.access_token)
                                .filter(|token| !token.is_empty());
                            (None, token)
                        } else {
                            let key = (services.secret)(kind, provider_for_task.clone())
                                .await
                                .ok()
                                .flatten()
                                .map(|key| key.trim().to_owned())
                                .filter(|key| !key.is_empty())
                                .or(saved_api_key);
                            (key, None)
                        };
                        Ok(super::provider_models::fetch_models(
                            kind,
                            &provider_for_task,
                            &base_for_task,
                            api_key.as_deref(),
                            cloud_token.as_deref(),
                        )
                        .await)
                    } => models,
                }
            });
        cx.spawn(async move |this, cx| {
            let models = match reply {
                Ok(reply) => reply.receive().await.unwrap_or_default(),
                Err(_) => Vec::new(),
            };
            let _ = this.update(cx, |this, cx| {
                if let Some(slot) = this.fetched_models.get_mut(&(kind, provider.clone()))
                    && slot.signature == signature
                    && slot.request_id == request_id
                {
                    slot.loading = false;
                    slot.loaded = true;
                    slot.models = models;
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
                        } else if is_local_stt_provider(self.kind, provider)
                            && !self.is_local_model_installed(&entry.id)
                        {
                            Some(SharedString::from("Download in Manage local models"))
                        } else {
                            None
                        };
                        (entry.id, entry.label, disabled_reason)
                    })
                    .collect()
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
        let editing = self.base.read(cx).buffer.text
            != self
                .expanded
                .map(|id| self.stored_base(id))
                .unwrap_or_default()
            || !self.secret.read(cx).buffer.text.is_empty();
        if editing && self.operation.is_none() {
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

    /// Saves the active provider and model ("Model being used"), after the load or save in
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
            self.status = "Download this model in Manage local models before selecting it.".into();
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
            let statement = snapshot.provider_statement(kind, provider, &base, has_api_key)?;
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
                        this.reload(false, cx);
                    }
                    Err(error) => {
                        this.status = format!(
                            "{error}. Draft retained; reload to resolve a concurrent change."
                        );
                        this.save_queued(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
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
                        .filter(|info| !folded(self.kind, info.id))
                        .map(|info| {
                            // Shipping's hosted language model requires a paid plan.
                            let locked = self.kind == ProviderKind::Llm
                                && info.id == "anarlog"
                                && !super::account::is_paid(cx);
                            let unavailable = self.provider_unavailable_reason(self.kind, info);
                            let needs_download = unavailable.is_none()
                                && is_local_stt_provider(self.kind, info.id)
                                && !provider_catalog::stt_models(info.id)
                                    .iter()
                                    .any(|model| self.is_local_model_installed(model));
                            let enabled = !locked && unavailable.is_none() && !needs_download;
                            let id = info.id;
                            let note: Option<String> = if locked {
                                Some(
                                    crate::i18n::t("Upgrade to Pro to use this provider.", cx)
                                        .into(),
                                )
                            } else if info.subscription {
                                None
                            } else if let Some(reason) = unavailable {
                                Some(reason)
                            } else if needs_download {
                                Some("Download a model in Manage local models to use.".into())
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
        let ready = self.configured(info.id);
        let id = info.id;
        div()
            .id(SharedString::from(format!("provider-card-{id}")))
            .rounded(radius::LG)
            .border_2()
            .border_color(colors.border)
            .when(!ready, |view| view.border_dashed())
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
                    .child(div().flex_1())
                    .child(controls::icon(
                        if open { "ArrowUp01Icon.svg" } else { "ArrowDown01Icon.svg" },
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
                            view.child(controls::description(
                                "Connecting a subscription needs the browser sign-in flow, which the native app does not have yet.",
                                colors,
                            ))
                        })
                        .when(!info.subscription && (info.needs_base_url || !info.base_url.is_empty()), |view| {
                            view.child(field(crate::i18n::t("Base URL", cx), self.base.clone()))
                        })
                        .when(!info.subscription && info.shows_api_key(), |view| {
                            view.child(field(crate::i18n::t("API Key", cx), self.secret.clone()))
                        })
                        .when(!info.subscription, |view| {
                            view.child(controls::description("Press Return to save.", colors))
                        }),
                )
            })
    }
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
    /// The model half of "Model being used": a menu of the provider's models when it has a
    /// fixed list, else the typed identifier.
    fn model_select(
        &self,
        provider: &str,
        colors: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Div {
        let models = self.models(provider, cx);
        let field = div().relative().flex_grow(3.).flex_basis(px(0.)).min_w_0();
        let select_model = crate::i18n::t("Select a model", cx);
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
        let display = selected
            .as_ref()
            .map(|(_, label)| label.clone())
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
                                .font_weight(crate::ui::theme::MEDIUM)
                                .text_color(muted)
                                .child("RECOMMENDED"),
                        )
                    })
                    .children(models.into_iter().map(|(model, label, disabled_reason)| {
                        let offered = disabled_reason.is_none();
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
                                let provider = this.provider();
                                this.model_menu = false;
                                this.manual_model = false;
                                this.saved_from_catalog.insert((this.kind, provider), true);
                                this.model.update(cx, |input, cx| {
                                    input.set_text(click_model.clone(), cx)
                                });
                                this.save_choice(cx);
                                cx.notify();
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
                            .truncate()
                            .when(display.is_none(), |view| {
                                view.text_color(colors.muted_foreground)
                            })
                            .child(display.unwrap_or_else(|| select_model.into())),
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
            .filter(|info| !info.built_in)
            .filter(|info| !folded(self.kind, info.id) || !query.is_empty())
            .filter(|info| {
                query.is_empty()
                    || info.name.to_lowercase().contains(&query)
                    || info.id.contains(&query)
            })
            .collect::<Vec<_>>();
        let empty = cards.is_empty();
        let heading = |text: &'static str| {
            div()
                .text_base()
                .line_height(px(24.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(text)
        };
        div()
            .flex()
            .flex_col()
            .gap_6()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(heading(crate::i18n::t("Model being used", cx)))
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
                                            .aria_expanded(self.menu)
                                            .justify_between()
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.menu = !this.menu;
                                                if this.menu {
                                                    this.refresh_on_device(cx);
                                                }
                                                cx.notify();
                                            }))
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
                                        self.menu.then(|| self.provider_menu(&colors, cx)),
                                        false,
                                        |this: &mut Self| this.menu = false,
                                        window,
                                        cx,
                                    )),
                            )
                            .child(div().text_color(colors.muted_foreground).child("/"))
                            .child(self.model_select(&provider, &colors, window, cx)),
                    )
                    .when(
                        self.kind == ProviderKind::Llm
                            && !provider.is_empty()
                            && !matches!(provider.as_str(), "anarlog" | "apple_foundation"),
                        |view| view.child(self.reasoning_effort(&colors, window, cx)),
                    )
                    .when(
                        self.kind == ProviderKind::Stt
                            && matches!(provider.as_str(), "soniqo" | "apple_speech"),
                        |view| {
                            view.child(controls::description(
                                "Download or remove on-device transcription models in Manage local models.",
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
                            .child(heading(crate::i18n::t("Configure Providers", cx)))
                            .child(
                                div()
                                    .w(px(224.))
                                    .h(px(32.))
                                    .px_3()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .rounded(radius::FULL)
                                    .border_1()
                                    .border_color(colors.border)
                                    .bg(colors.accent.opacity(0.5))
                                    .text_sm()
                                    .child(controls::icon(
                                        "Search01Icon.svg",
                                        16.,
                                        colors.muted_foreground,
                                    ))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .h(px(20.))
                                            .line_height(px(20.))
                                            .child(self.search.clone()),
                                    ),
                            ),
                    )
                    .when(!self.status.is_empty(), |view| {
                        view.child(controls::description(self.status.clone(), &colors))
                    })
                    .children(cards.into_iter().map(|info| self.card(info, &colors, cx)))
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
            device_fingerprint: String::new(),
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
                    keyring.lock().unwrap().insert((kind, provider), value);
                    Ok(())
                })
            }),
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

        fn shutdown(self) {
            futures::executor::block_on(self.runtime.shutdown()).unwrap();
        }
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
            "flux-general-multi"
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
        let _watch = cx.update(|cx| configure_when_paid(services, cx));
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
    fn a_choice_saved_while_paid_defaults_are_decided_is_kept(cx: &mut TestAppContext) {
        let fixture = fixture(cx);
        let services = fixture.services.clone();
        // Decided with nothing saved, so both kinds would get Anarlog.
        let statements = futures::executor::block_on(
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
        set_paid(cx);
        let fixture = fixture(cx);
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
                view.status.contains("Manage local models"),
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
            .provider_statement(ProviderKind::Stt, "deepgram", "", false)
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
                    .provider_statement(ProviderKind::Llm, "custom", base, true)
                    .is_ok(),
                "expected local-network URL to be accepted: {base}"
            );
            assert!(
                snapshot
                    .provider_statement(ProviderKind::Llm, "openai", base, true)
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
            view.reload(true, cx);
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
}
