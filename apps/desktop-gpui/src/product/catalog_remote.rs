use std::{
    collections::{HashMap, HashSet},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, OnceLock, PoisonError, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use desktop_runtime::CancellationToken;
use serde::{Deserialize, Serialize};

use super::settings::Snapshot;

const MANIFEST_URL: &str = "https://fastrepl.github.io/model-catalog/v1/manifest.json";
/// Hosts the manifest may redirect to, once. A new host is listed here a release before the
/// catalog moves to it, so installed versions follow the move.
const REDIRECT_HOSTS: &[&str] = &["fastrepl.github.io"];
const MAX_BYTES: usize = 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);
const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const BUNDLED: &str = include_str!("model-catalog.gen.json");
const MANIFEST_FILE: &str = "manifest.json";
const META_FILE: &str = "meta.json";

static ENABLED: AtomicBool = AtomicBool::new(false);
static REMOTE: OnceLock<Remote> = OnceLock::new();

/// The provider/model manifest shared with Char. Only model ids and labels are read from it;
/// where a request or an API key goes always comes from the app's own provider catalog.
#[derive(Debug, Deserialize)]
pub struct Catalog {
    schema_version: u32,
    models: Vec<Model>,
    defaults: Defaults,
}

#[derive(Debug, Deserialize)]
struct Model {
    id: String,
    kind: Kind,
    label: String,
    route_ids: HashMap<String, Option<String>>,
    listed: Listed,
    retired: Option<serde::de::IgnoredAny>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Llm,
    Stt,
}

#[derive(Debug, Deserialize)]
struct Listed {
    anarlog: bool,
}

#[derive(Debug, Deserialize)]
struct Defaults {
    anarlog: AppDefaults,
}

#[derive(Debug, Deserialize)]
struct AppDefaults {
    llm: Option<ModelRef>,
    #[serde(default)]
    providers: HashMap<String, ProviderDefaults>,
}

#[derive(Debug, Deserialize)]
struct ModelRef {
    provider: String,
    model: String,
}

#[derive(Debug, Deserialize)]
struct ProviderDefaults {
    llm: Option<String>,
    stt: Option<String>,
}

impl Catalog {
    /// Whether `provider` serves `id` only as a retired model.
    pub fn is_retired(&self, kind: Kind, provider: &str, id: &str) -> bool {
        let routed: Vec<&Model> = self
            .models
            .iter()
            .filter(|model| {
                model.kind == kind
                    && model
                        .route_ids
                        .get(provider)
                        .is_some_and(|route| route.as_deref() == Some(id))
            })
            .collect();
        !routed.is_empty() && routed.iter().all(|model| model.retired.is_some())
    }

    /// `provider`'s models of `kind` listed for Anarlog and not retired, as `(native id, label)`:
    /// the one preselected for the provider first, the rest in catalog order.
    pub fn models(&self, kind: Kind, provider: &str) -> Vec<(&str, &str)> {
        let mut models: Vec<(&str, &str)> = self
            .models
            .iter()
            .filter(|model| model.kind == kind && model.listed.anarlog && model.retired.is_none())
            .filter_map(|model| {
                let id = model.route_ids.get(provider)?.as_deref()?;
                Some((id, model.label.trim()))
            })
            .collect();
        let preselected = self.preselected(kind, provider);
        if let Some(index) = models.iter().position(|(id, _)| Some(*id) == preselected) {
            models[..=index].rotate_right(1);
        }
        models
    }

    /// The label of the model `provider` serves as `id`, even when it is no longer listed or is
    /// retired, so a saved choice still shows by name.
    pub fn label(&self, kind: Kind, provider: &str, id: &str) -> Option<&str> {
        self.models
            .iter()
            .find(|model| {
                model.kind == kind
                    && model
                        .route_ids
                        .get(provider)
                        .is_some_and(|route| route.as_deref() == Some(id))
            })
            .map(|model| model.label.trim())
    }

    fn preselected(&self, kind: Kind, provider: &str) -> Option<&str> {
        let defaults = &self.defaults.anarlog;
        defaults
            .providers
            .get(provider)
            .and_then(|preset| match kind {
                Kind::Llm => preset.llm.as_deref(),
                Kind::Stt => preset.stt.as_deref(),
            })
            .or_else(|| {
                defaults
                    .llm
                    .as_ref()
                    .filter(|default| kind == Kind::Llm && default.provider == provider)
                    .map(|default| default.model.as_str())
            })
    }
}

/// Keeps downloaded catalogs in `dir`. Until this is called only the bundled snapshot is used.
pub fn init(dir: PathBuf) {
    let _ = REMOTE.set(Remote::new(MANIFEST_URL.into(), dir, TIMEOUT));
}

/// Model lists always update unless managed settings lock `model_catalog_updates` off; then
/// nothing is requested and the bundled snapshot is used. A device value left by the removed
/// "Update model lists" toggle is ignored.
pub fn apply_settings(snapshot: &Snapshot) {
    ENABLED.store(enabled(snapshot), Ordering::SeqCst);
}

fn enabled(snapshot: &Snapshot) -> bool {
    !snapshot
        .get("model_catalog_updates")
        .is_some_and(|setting| setting.source == "Managed")
}

/// The downloaded catalog when updates are on and one is stored, else the bundled snapshot.
pub fn effective() -> Arc<Catalog> {
    REMOTE.get().map_or_else(bundled, |remote| {
        remote.effective(ENABLED.load(Ordering::SeqCst))
    })
}

/// Checks for a newer catalog unless one was checked in the last day or `open`, the lifetime of
/// the page showing model lists, has ended; true when one was stored.
pub async fn refresh_if_due(open: &CancellationToken) -> bool {
    match REMOTE.get() {
        Some(remote) => {
            remote
                .refresh_if_due(ENABLED.load(Ordering::SeqCst), open, SystemTime::now())
                .await
        }
        None => false,
    }
}

fn bundled() -> Arc<Catalog> {
    static CATALOG: OnceLock<Arc<Catalog>> = OnceLock::new();
    CATALOG
        .get_or_init(|| Arc::new(parse(BUNDLED.as_bytes()).expect("bundled model catalog")))
        .clone()
}

fn parse(bytes: &[u8]) -> Option<Catalog> {
    let catalog: Catalog = serde_json::from_slice(bytes).ok()?;
    let mut ids = HashSet::new();
    let valid = catalog.schema_version == 1
        && !catalog.models.is_empty()
        && catalog
            .models
            .iter()
            .all(|model| ids.insert(model.id.as_str()));
    valid.then_some(catalog)
}

#[derive(Deserialize, Serialize)]
struct Meta {
    etag: Option<String>,
    checked_at: u64,
}

struct Remote {
    url: String,
    dir: PathBuf,
    timeout: Duration,
    stored: OnceLock<RwLock<Option<Arc<Catalog>>>>,
    refreshing: tokio::sync::Mutex<()>,
}

impl Remote {
    fn new(url: String, dir: PathBuf, timeout: Duration) -> Self {
        Self {
            url,
            dir,
            timeout,
            stored: OnceLock::new(),
            refreshing: tokio::sync::Mutex::new(()),
        }
    }

    fn effective(&self, enabled: bool) -> Arc<Catalog> {
        enabled
            .then(|| self.stored())
            .flatten()
            .unwrap_or_else(bundled)
    }

    fn stored(&self) -> Option<Arc<Catalog>> {
        self.stored_slot()
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn stored_slot(&self) -> &RwLock<Option<Arc<Catalog>>> {
        self.stored.get_or_init(|| {
            let catalog = std::fs::read(self.dir.join(MANIFEST_FILE))
                .ok()
                .and_then(|bytes| parse(&bytes));
            RwLock::new(catalog.map(Arc::new))
        })
    }

    async fn refresh_if_due(
        &self,
        enabled: bool,
        open: &CancellationToken,
        now: SystemTime,
    ) -> bool {
        // Nothing awaits between here and the request, so a check queued behind other work and
        // started after the page closed sends nothing.
        if !enabled || open.is_cancelled() {
            return false;
        }
        let Ok(_refreshing) = self.refreshing.try_lock() else {
            return false;
        };
        let meta = std::fs::read(self.dir.join(META_FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Meta>(&bytes).ok());
        let checked = meta
            .as_ref()
            .map(|meta| UNIX_EPOCH + Duration::from_secs(meta.checked_at));
        // A check stamped in the future, after the clock moved back, still counts unless it is
        // more than a day ahead and so can't be trusted.
        if checked.is_some_and(|checked| match now.duration_since(checked) {
            Ok(age) => age < CHECK_INTERVAL,
            Err(ahead) => ahead.duration() < CHECK_INTERVAL,
        }) {
            return false;
        }
        let etag = meta
            .and_then(|meta| meta.etag)
            .filter(|_| self.stored().is_some());
        let checked_at = now
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let attempt = async {
            // Every attempt counts toward the daily check, so a failing catalog is retried tomorrow.
            write_meta(&self.dir, etag.clone(), checked_at).ok()?;
            self.fetch(etag.as_deref(), open).await
        };
        // The page can close while the cache is read above; cancellation is polled first, so the
        // attempt then never starts, and closing it later abandons the request.
        let fetched = tokio::select! {
            biased;
            _ = open.cancelled() => None,
            fetched = attempt => fetched,
        };
        let Some((catalog, body, etag)) = fetched else {
            return false;
        };
        if write_atomic(&self.dir, MANIFEST_FILE, &body).is_err() {
            return false;
        }
        let _ = write_meta(&self.dir, etag, checked_at);
        *self
            .stored_slot()
            .write()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(catalog));
        true
    }

    /// A plain GET: no user agent, cookies, or other identifiers; only `If-None-Match` when a
    /// stored catalog has an ETag. A 304, like any failure, keeps what is stored.
    async fn fetch(
        &self,
        etag: Option<&str>,
        open: &CancellationToken,
    ) -> Option<(Catalog, Vec<u8>, Option<String>)> {
        let open = open.clone();
        let client = reqwest::Client::builder()
            .timeout(self.timeout)
            .referer(false)
            .redirect(reqwest::redirect::Policy::custom(move |attempt| {
                if !open.is_cancelled() && follows_redirect(attempt.url(), attempt.previous().len())
                {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .build()
            .ok()?;
        let mut request = client.get(&self.url);
        if let Some(etag) = etag {
            request = request.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        let mut response = request.send().await.ok()?;
        if response.status() != reqwest::StatusCode::OK
            || response
                .content_length()
                .is_some_and(|length| length > MAX_BYTES as u64)
        {
            return None;
        }
        let etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.ok()? {
            if body.len() + chunk.len() > MAX_BYTES {
                return None;
            }
            body.extend_from_slice(&chunk);
        }
        Some((parse(&body)?, body, etag))
    }
}

/// `previous` counts the requested URL, so 1 is the first redirect.
fn follows_redirect(next: &reqwest::Url, previous: usize) -> bool {
    previous <= 1
        && next.scheme() == "https"
        && next
            .host_str()
            .is_some_and(|host| REDIRECT_HOSTS.contains(&host))
}

fn write_meta(dir: &Path, etag: Option<String>, checked_at: u64) -> std::io::Result<()> {
    let meta = serde_json::to_vec(&Meta { etag, checked_at }).map_err(std::io::Error::other)?;
    write_atomic(dir, META_FILE, &meta)
}

fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let mut temporary = tempfile::NamedTempFile::new_in(dir)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    temporary
        .persist(dir.join(name))
        .map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path},
    };

    use super::*;

    const EPOCH: Duration = Duration::from_secs(1_765_000_000);
    const DAY: Duration = CHECK_INTERVAL;

    fn at(offset: Duration) -> SystemTime {
        UNIX_EPOCH + EPOCH + offset
    }

    fn manifest(label: &str) -> Value {
        json!({
            "schema_version": 1,
            "generated_at": "2026-12-08T00:00:00Z",
            "models": [{
                "id": "deepgram/nova-3",
                "kind": "stt",
                "label": label,
                "route_ids": { "deepgram": "nova-3-general" },
                "listed": { "anarlog": true, "char": true },
                "deprecated": null
            }],
            "defaults": { "anarlog": { "llm": null, "stt_live": null, "stt_recorded": null } }
        })
    }

    fn label(catalog: &Catalog) -> Option<&str> {
        catalog
            .models(Kind::Stt, "deepgram")
            .first()
            .map(|(_, label)| *label)
    }

    fn remote(server: &MockServer, dir: &Path, timeout: Duration) -> Remote {
        Remote::new(
            format!("{}/manifest.json", server.uri()),
            dir.to_path_buf(),
            timeout,
        )
    }

    async fn seeded(server: &MockServer, dir: &Path) -> Remote {
        Mock::given(method("GET"))
            .and(path("/manifest.json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(manifest("Seeded"))
                    .insert_header("etag", "\"v1\""),
            )
            .up_to_n_times(1)
            .mount(server)
            .await;
        let remote = remote(server, dir, Duration::from_secs(5));
        assert!(
            remote
                .refresh_if_due(true, &CancellationToken::new(), at(Duration::ZERO))
                .await
        );
        remote
    }

    async fn requests(server: &MockServer) -> usize {
        server.received_requests().await.unwrap().len()
    }

    #[test]
    fn bundled_snapshot_is_a_valid_catalog() {
        assert!(parse(BUNDLED.as_bytes()).is_some());
    }

    #[test]
    fn saved_retired_model_still_resolves_to_its_label() {
        let mut retired = manifest("Nova 3");
        retired["models"][0]["retired"] = json!({ "since": "2026-12-01" });
        retired["models"][0]["listed"]["anarlog"] = json!(false);
        let catalog = parse(&serde_json::to_vec(&retired).unwrap()).unwrap();

        assert_eq!(
            catalog.label(Kind::Stt, "deepgram", "nova-3-general"),
            Some("Nova 3")
        );
    }

    #[tokio::test]
    async fn downloaded_catalog_is_kept_across_restarts_and_requested_without_identifiers() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let remote = seeded(&server, dir.path()).await;

        assert_eq!(label(&remote.effective(true)), Some("Seeded"));
        let restarted = self::remote(&server, dir.path(), Duration::from_secs(5));
        assert_eq!(label(&restarted.effective(true)), Some("Seeded"));
        let request = &server.received_requests().await.unwrap()[0];
        for name in [
            "user-agent",
            "cookie",
            "referer",
            "authorization",
            "if-none-match",
        ] {
            assert!(!request.headers.contains_key(name), "{name} was sent");
        }
    }

    #[tokio::test]
    async fn invalid_catalog_keeps_the_previous_copy() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let remote = seeded(&server, dir.path()).await;
        let mut newer_schema = manifest("Newer schema");
        newer_schema["schema_version"] = json!(2);
        let mut no_models = manifest("No models");
        no_models["models"] = json!([]);
        let mut duplicate_ids = manifest("Duplicate ids");
        duplicate_ids["models"] = json!([
            duplicate_ids["models"][0].clone(),
            duplicate_ids["models"][0].clone()
        ]);
        let mut unknown_kind = manifest("Unknown kind");
        unknown_kind["models"][0]["kind"] = json!("tts");

        let bodies = [
            b"{\"schema_version\": 1, \"models\": [".to_vec(),
            serde_json::to_vec(&newer_schema).unwrap(),
            serde_json::to_vec(&no_models).unwrap(),
            serde_json::to_vec(&duplicate_ids).unwrap(),
            serde_json::to_vec(&unknown_kind).unwrap(),
        ];
        for (day, body) in (1..).zip(bodies) {
            let _served = Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
                .expect(1)
                .mount_as_scoped(&server)
                .await;
            assert!(
                !remote
                    .refresh_if_due(true, &CancellationToken::new(), at(DAY * day))
                    .await
            );
            assert_eq!(label(&remote.effective(true)), Some("Seeded"));
        }
        let restarted = self::remote(&server, dir.path(), Duration::from_secs(5));
        assert_eq!(label(&restarted.effective(true)), Some("Seeded"));
    }

    #[tokio::test]
    async fn catalog_over_one_mebibyte_is_rejected() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let mut body = serde_json::to_vec(&manifest("Oversized")).unwrap();
        body.resize(MAX_BYTES + 1, b' ');
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(body))
            .expect(1)
            .mount(&server)
            .await;
        let remote = remote(&server, dir.path(), Duration::from_secs(5));

        assert!(
            !remote
                .refresh_if_due(true, &CancellationToken::new(), at(Duration::ZERO))
                .await
        );
        assert!(Arc::ptr_eq(&remote.effective(true), &bundled()));
        assert!(!dir.path().join(MANIFEST_FILE).exists());
    }

    #[tokio::test]
    async fn timed_out_check_keeps_the_previous_copy() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        seeded(&server, dir.path()).await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(manifest("Slow"))
                    .set_delay(Duration::from_secs(3)),
            )
            .mount(&server)
            .await;
        let remote = remote(&server, dir.path(), Duration::from_millis(200));

        assert!(
            !remote
                .refresh_if_due(true, &CancellationToken::new(), at(DAY))
                .await
        );
        assert_eq!(label(&remote.effective(true)), Some("Seeded"));
    }

    #[tokio::test]
    async fn not_modified_keeps_the_copy_and_counts_as_the_daily_check() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let remote = seeded(&server, dir.path()).await;
        let _not_modified = Mock::given(method("GET"))
            .and(header("if-none-match", "\"v1\""))
            .respond_with(ResponseTemplate::new(304))
            .expect(1)
            .mount_as_scoped(&server)
            .await;

        assert!(
            !remote
                .refresh_if_due(true, &CancellationToken::new(), at(DAY))
                .await
        );
        assert_eq!(label(&remote.effective(true)), Some("Seeded"));
        let meta: Meta =
            serde_json::from_slice(&std::fs::read(dir.path().join(META_FILE)).unwrap()).unwrap();
        assert_eq!(meta.checked_at, (EPOCH + DAY).as_secs());
        assert_eq!(meta.etag.as_deref(), Some("\"v1\""));
    }

    #[tokio::test]
    async fn redirects_follow_one_https_hop_to_an_allowed_host_only() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .and(path("/manifest.json"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/moved.json", server.uri())),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/moved.json"))
            .respond_with(ResponseTemplate::new(200).set_body_json(manifest("Moved")))
            .expect(0)
            .mount(&server)
            .await;
        let remote = remote(&server, dir.path(), Duration::from_secs(5));

        assert!(
            !remote
                .refresh_if_due(true, &CancellationToken::new(), at(Duration::ZERO))
                .await
        );
        assert!(Arc::ptr_eq(&remote.effective(true), &bundled()));
        let url = |raw: &str| reqwest::Url::parse(raw).unwrap();
        assert!(follows_redirect(&url(MANIFEST_URL), 1));
        assert!(!follows_redirect(&url(MANIFEST_URL), 2));
        assert!(!follows_redirect(
            &url("http://fastrepl.github.io/model-catalog/v1/manifest.json"),
            1
        ));
        assert!(!follows_redirect(
            &url("https://example.com/model-catalog/v1/manifest.json"),
            1
        ));
    }

    #[tokio::test]
    async fn turned_off_sends_nothing_and_uses_the_bundled_snapshot() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let remote = seeded(&server, dir.path()).await;

        assert!(
            !remote
                .refresh_if_due(false, &CancellationToken::new(), at(DAY * 2))
                .await
        );
        assert_eq!(requests(&server).await, 1);
        assert!(Arc::ptr_eq(&remote.effective(false), &bundled()));
    }

    #[test]
    fn a_stored_off_from_the_removed_toggle_no_longer_stops_updates_but_a_managed_lock_does() {
        let stored_off =
            json!({ "id": "model_catalog_updates", "value_json": "false", "source_rank": 0 });
        let managed =
            json!({ "id": "model_catalog_updates", "value_json": null, "source_rank": 2 });
        let decode = |rows: &[Value]| crate::product::settings::decode(rows).unwrap();

        assert!(enabled(&decode(&[])));
        assert!(enabled(&decode(std::slice::from_ref(&stored_off))));
        assert!(!enabled(&decode(&[stored_off, managed])));
    }

    #[tokio::test]
    async fn a_blocked_catalog_host_silently_keeps_the_built_in_lists() {
        let blocked = tokio::net::TcpSocket::new_v4().unwrap();
        blocked.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = blocked.local_addr().unwrap().port();
        let dir = tempfile::tempdir().unwrap();
        let remote = Remote::new(
            format!("http://127.0.0.1:{port}/manifest.json"),
            dir.path().to_path_buf(),
            Duration::from_secs(5),
        );

        assert!(
            !remote
                .refresh_if_due(true, &CancellationToken::new(), at(Duration::ZERO))
                .await
        );
        assert!(Arc::ptr_eq(&remote.effective(true), &bundled()));
        assert!(!dir.path().join(MANIFEST_FILE).exists());
    }

    #[tokio::test]
    async fn checks_at_most_once_a_day_even_after_a_failed_attempt() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let remote = remote(&server, dir.path(), Duration::from_secs(5));

        assert!(
            !remote
                .refresh_if_due(true, &CancellationToken::new(), at(Duration::ZERO))
                .await
        );
        assert!(
            !remote
                .refresh_if_due(
                    true,
                    &CancellationToken::new(),
                    at(DAY - Duration::from_secs(60))
                )
                .await
        );
        assert_eq!(requests(&server).await, 1);
        assert!(
            !remote
                .refresh_if_due(true, &CancellationToken::new(), at(DAY))
                .await
        );
        assert_eq!(requests(&server).await, 2);
    }

    #[tokio::test]
    async fn a_clock_moved_back_does_not_allow_another_check() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let remote = remote(&server, dir.path(), Duration::from_secs(5));

        assert!(
            !remote
                .refresh_if_due(true, &CancellationToken::new(), at(DAY))
                .await
        );
        assert!(
            !remote
                .refresh_if_due(
                    true,
                    &CancellationToken::new(),
                    at(DAY - Duration::from_secs(1))
                )
                .await
        );
        assert_eq!(requests(&server).await, 1);
    }

    #[tokio::test]
    async fn a_check_that_starts_after_the_page_closed_sends_nothing() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let remote = remote(&server, dir.path(), Duration::from_secs(5));
        let closed = CancellationToken::new();
        closed.cancel();

        assert!(!remote.refresh_if_due(true, &closed, at(DAY)).await);
        assert_eq!(requests(&server).await, 0);

        // The skipped check doesn't count as today's.
        assert!(
            !remote
                .refresh_if_due(true, &CancellationToken::new(), at(DAY))
                .await
        );
        assert_eq!(requests(&server).await, 1);
    }

    #[tokio::test]
    async fn closing_the_page_during_a_check_stores_nothing() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(manifest("Late"))
                    .set_delay(Duration::from_millis(500)),
            )
            .mount(&server)
            .await;
        let remote = remote(&server, dir.path(), Duration::from_secs(5));
        let open = CancellationToken::new();
        let close = open.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            close.cancel();
        });

        assert!(!remote.refresh_if_due(true, &open, at(DAY)).await);
        assert!(remote.stored().is_none());
    }
}
