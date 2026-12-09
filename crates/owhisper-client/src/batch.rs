use std::marker::PhantomData;
use std::path::Path;
use std::sync::Arc;

use owhisper_interface::ListenParams;
use owhisper_interface::batch::Response as BatchResponse;
use reqwest_middleware::ClientWithMiddleware;

use crate::adapter::{BatchSttAdapter, append_provider_param, is_anarlog_proxy};
use crate::error::Error;
use crate::http_client::{RequestHeaders, create_client_with_headers};
use crate::{DeepgramAdapter, ListenClientBuilder, normalize_listen_params};

pub struct BatchClientBuilder<A: BatchSttAdapter = DeepgramAdapter> {
    api_base: Option<String>,
    api_key: Option<String>,
    params: Option<ListenParams>,
    extra_headers: Vec<(String, String)>,
    request_headers: Option<RequestHeaders>,
    _marker: PhantomData<A>,
}

impl Default for BatchClientBuilder {
    fn default() -> Self {
        Self {
            api_base: None,
            api_key: None,
            params: None,
            extra_headers: Vec::new(),
            request_headers: None,
            _marker: PhantomData,
        }
    }
}

impl<A: BatchSttAdapter> BatchClientBuilder<A> {
    pub fn api_base(mut self, api_base: impl Into<String>) -> Self {
        self.api_base = Some(api_base.into());
        self
    }

    pub fn api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    pub fn params(mut self, params: ListenParams) -> Self {
        self.params = Some(params);
        self
    }

    pub fn extra_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }

    /// Adds headers chosen for every request the client sends, from that request's destination
    /// at the moment it is sent, including uploads to other origins and later attempts. `None`
    /// marks a destination outside the headers' scope; redirects into or out of it are refused.
    pub fn request_headers(
        mut self,
        headers: impl Fn(&url::Url) -> Option<Vec<(String, String)>> + Send + Sync + 'static,
    ) -> Self {
        self.request_headers = Some(Arc::new(headers));
        self
    }

    pub fn adapter<B: BatchSttAdapter>(self) -> BatchClientBuilder<B> {
        BatchClientBuilder {
            api_base: self.api_base,
            api_key: self.api_key,
            params: self.params,
            extra_headers: self.extra_headers,
            request_headers: self.request_headers,
            _marker: PhantomData,
        }
    }

    pub fn build(self) -> BatchClient<A> {
        BatchClient::with_request_headers(
            self.api_base.expect("api_base is required"),
            self.api_key.unwrap_or_default(),
            self.params.unwrap_or_default(),
            self.extra_headers,
            self.request_headers,
        )
    }
}

#[derive(Clone)]
pub struct BatchClient<A: BatchSttAdapter = DeepgramAdapter> {
    client: ClientWithMiddleware,
    api_base: String,
    api_key: String,
    params: ListenParams,
    _marker: PhantomData<A>,
}

impl<A: BatchSttAdapter> BatchClient<A> {
    fn normalize_api_base(api_base: String) -> String {
        if !is_anarlog_proxy(&api_base) {
            return api_base;
        }
        let provider_name = A::default().provider_name();
        if provider_name == "unknown" {
            return api_base;
        }
        append_provider_param(&api_base, provider_name)
    }

    pub fn builder() -> BatchClientBuilder<A> {
        BatchClientBuilder {
            api_base: None,
            api_key: None,
            params: None,
            extra_headers: Vec::new(),
            request_headers: None,
            _marker: PhantomData,
        }
    }

    pub fn new(api_base: String, api_key: String, params: ListenParams) -> Self {
        Self::new_with_headers(api_base, api_key, params, Vec::new())
    }

    pub fn new_with_headers(
        api_base: String,
        api_key: String,
        params: ListenParams,
        extra_headers: Vec<(String, String)>,
    ) -> Self {
        Self::with_request_headers(api_base, api_key, params, extra_headers, None)
    }

    fn with_request_headers(
        api_base: String,
        api_key: String,
        params: ListenParams,
        extra_headers: Vec<(String, String)>,
        request_headers: Option<RequestHeaders>,
    ) -> Self {
        let extra_headers = if is_anarlog_proxy(&api_base) {
            extra_headers
        } else {
            Vec::new()
        };
        let client = create_client_with_headers(&api_base, &extra_headers, request_headers);
        let api_base = Self::normalize_api_base(api_base);
        let params = normalize_listen_params(params);

        Self {
            client,
            api_base,
            api_key,
            params,
            _marker: PhantomData,
        }
    }

    pub async fn transcribe_file<P: AsRef<Path> + Send>(
        &self,
        file_path: P,
    ) -> Result<BatchResponse, Error> {
        A::default()
            .transcribe_file(
                &self.client,
                &self.api_base,
                &self.api_key,
                &self.params,
                file_path,
            )
            .await
    }
}

impl<A: crate::RealtimeSttAdapter + BatchSttAdapter> ListenClientBuilder<A> {
    pub fn build_batch(self) -> BatchClient<A> {
        let params = self.normalized_params();
        let api_base = self.api_base.expect("api_base is required");
        BatchClient::with_request_headers(
            api_base,
            self.api_key.unwrap_or_default(),
            params,
            self.extra_headers,
            self.request_headers,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AnarlogAdapter, DeepgramAdapter, OpenAIAdapter};
    use anlg_language::{ISO639, Language};

    #[test]
    fn injects_or_rewrites_provider_param_for_anarlog_proxy() {
        let client = BatchClient::<AnarlogAdapter>::builder()
            .api_base("https://api.anarlog.so/stt")
            .api_key("test")
            .build();
        assert!(client.api_base.contains("provider=hyprnote"));

        let client = BatchClient::<OpenAIAdapter>::builder()
            .api_base("https://api.openai.com/v1")
            .api_key("test")
            .build();
        assert_eq!(client.api_base, "https://api.openai.com/v1");

        let client = BatchClient::<DeepgramAdapter>::builder()
            .api_base("https://api.anarlog.so/stt")
            .api_key("test")
            .build();
        assert!(client.api_base.contains("provider=deepgram"));

        let client = BatchClient::<OpenAIAdapter>::builder()
            .api_base("https://api.anarlog.so/stt?provider=anarlog&model=whisper-1")
            .api_key("test")
            .build();
        assert!(client.api_base.contains("provider=openai"));
        assert!(!client.api_base.contains("provider=anarlog"));
        assert!(client.api_base.contains("model=whisper-1"));
    }

    #[test]
    fn normalizes_languages_when_constructed() {
        let client = BatchClient::<DeepgramAdapter>::builder()
            .api_base("https://api.deepgram.com/v1")
            .api_key("test")
            .params(ListenParams {
                languages: vec![
                    Language::with_region(ISO639::En, "US"),
                    Language::with_region(ISO639::En, "GB"),
                    ISO639::En.into(),
                    Language::with_region(ISO639::Ko, "KR"),
                ],
                ..Default::default()
            })
            .build();

        assert_eq!(client.params.languages.len(), 2);
        assert_eq!(client.params.languages[0].iso639(), ISO639::En);
        assert_eq!(client.params.languages[0].region(), None);
        assert_eq!(client.params.languages[1].iso639(), ISO639::Ko);
        assert_eq!(client.params.languages[1].region(), Some("KR"));
    }

    #[tokio::test]
    async fn extra_headers_only_sent_to_anarlog_proxy() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/stt/listen"))
            .and(header("x-device-fingerprint", "dev-fp-1"))
            .and(header("user-agent", "Anarlog"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "metadata": {},
                "results": { "channels": [] }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let proxy_client = BatchClient::<crate::AnarlogAdapter>::builder()
            .api_base(format!("{}/stt", server.uri()))
            .api_key("test-key")
            .extra_header("x-device-fingerprint", "dev-fp-1")
            .build();
        proxy_client
            .transcribe_file(anlg_data::english_1::AUDIO_PATH)
            .await
            .unwrap();

        Mock::given(method("POST"))
            .and(path("/v1/listen"))
            .and(header("user-agent", "Anarlog"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "metadata": {},
                "results": { "channels": [] }
            })))
            .expect(1)
            .mount(&server)
            .await;

        let external_client = BatchClient::<DeepgramAdapter>::builder()
            .api_base(format!("{}/v1", server.uri()))
            .api_key("test-key")
            .extra_header("x-device-fingerprint", "dev-fp-1")
            .build();
        external_client
            .transcribe_file(anlg_data::english_1::AUDIO_PATH)
            .await
            .unwrap();

        for request in server.received_requests().await.unwrap() {
            if request.url.path() == "/v1/listen" {
                assert!(
                    !request.headers.contains_key("x-device-fingerprint"),
                    "third-party endpoint must not receive x-device-fingerprint"
                );
            }
        }
    }

    #[tokio::test]
    async fn proxy_redirects_to_nonproxy_do_not_forward_extra_headers() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let proxy_server = MockServer::start().await;
        let external_server = MockServer::start().await;

        Mock::given(method("POST"))
            .and(path("/stt/listen"))
            .respond_with(
                ResponseTemplate::new(303)
                    .insert_header("Location", format!("{}/stt/listen", external_server.uri())),
            )
            .expect(1)
            .mount(&proxy_server)
            .await;

        Mock::given(path("/stt/listen"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "metadata": {},
                "results": { "channels": [] }
            })))
            .mount(&external_server)
            .await;

        let proxy_client = BatchClient::<crate::AnarlogAdapter>::builder()
            .api_base(format!("{}/stt", proxy_server.uri()))
            .api_key("test-key")
            .extra_header("x-device-fingerprint", "dev-fp-1")
            .build();
        let result = proxy_client
            .transcribe_file(anlg_data::english_1::AUDIO_PATH)
            .await;
        assert!(
            result.is_err(),
            "redirect from proxy to third-party host must be rejected even with /stt path"
        );
        assert!(
            external_server
                .received_requests()
                .await
                .unwrap()
                .is_empty(),
            "third-party redirect target must not receive any request"
        );

        let same_host_proxy = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/stt/listen"))
            .respond_with(
                ResponseTemplate::new(303)
                    .insert_header("Location", format!("{}/v1/result", same_host_proxy.uri())),
            )
            .expect(1)
            .mount(&same_host_proxy)
            .await;
        Mock::given(path("/v1/result"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "metadata": {},
                "results": { "channels": [] }
            })))
            .mount(&same_host_proxy)
            .await;

        let same_host_client = BatchClient::<crate::AnarlogAdapter>::builder()
            .api_base(format!("{}/stt", same_host_proxy.uri()))
            .api_key("test-key")
            .extra_header("x-device-fingerprint", "dev-fp-1")
            .build();
        let same_host_result = same_host_client
            .transcribe_file(anlg_data::english_1::AUDIO_PATH)
            .await;
        assert!(
            same_host_result.is_err(),
            "redirect from proxy to non-proxy path must be rejected"
        );
        let received = same_host_proxy.received_requests().await.unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].url.path(), "/stt/listen");

        let same_origin_proxy = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/stt/listen"))
            .respond_with(ResponseTemplate::new(303).insert_header(
                "Location",
                format!("{}/stt/result", same_origin_proxy.uri()),
            ))
            .expect(1)
            .mount(&same_origin_proxy)
            .await;
        Mock::given(method("GET"))
            .and(path("/stt/result"))
            .and(header("x-device-fingerprint", "dev-fp-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "metadata": {},
                "results": { "channels": [] }
            })))
            .expect(1)
            .mount(&same_origin_proxy)
            .await;

        let same_origin_client = BatchClient::<crate::AnarlogAdapter>::builder()
            .api_base(format!("{}/stt", same_origin_proxy.uri()))
            .api_key("test-key")
            .extra_header("x-device-fingerprint", "dev-fp-1")
            .build();
        same_origin_client
            .transcribe_file(anlg_data::english_1::AUDIO_PATH)
            .await
            .expect("same-origin proxy redirect should succeed");
    }

    fn usage_data_off_unless(
        shared: Arc<std::sync::atomic::AtomicBool>,
        first_party: url::Origin,
    ) -> impl Fn(&url::Url) -> Option<Vec<(String, String)>> + Send + Sync + 'static {
        move |destination| {
            if destination.origin() != first_party {
                return None;
            }
            if shared.load(std::sync::atomic::Ordering::SeqCst) {
                return Some(Vec::new());
            }
            Some(vec![("x-anarlog-usage-data".into(), "off".into())])
        }
    }

    fn usage_data_headers(requests: Vec<wiremock::Request>) -> Vec<Option<String>> {
        requests
            .iter()
            .map(|request| {
                request
                    .headers
                    .get("x-anarlog-usage-data")
                    .map(|value| value.to_str().unwrap().to_owned())
            })
            .collect()
    }

    #[tokio::test]
    async fn request_headers_stay_off_a_storage_upload_to_another_origin() {
        use wiremock::matchers::{method, path, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let api = MockServer::start().await;
        let storage = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path_regex("/media/input$"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({ "url": format!("{}/upload", storage.uri()) }),
                ),
            )
            .mount(&api)
            .await;
        Mock::given(method("PUT"))
            .and(path("/upload"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&storage)
            .await;
        Mock::given(method("POST"))
            .and(path_regex("/diarize$"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "jobId": "job-1", "status": "created" })),
            )
            .mount(&api)
            .await;
        Mock::given(method("GET"))
            .and(path_regex("/jobs/job-1$"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({ "jobId": "job-1", "status": "succeeded", "output": {} }),
            ))
            .mount(&api)
            .await;

        let first_party = url::Url::parse(&api.uri()).unwrap().origin();
        let shared = Arc::new(std::sync::atomic::AtomicBool::new(false));
        BatchClient::<crate::PyannoteAdapter>::builder()
            .api_base(api.uri())
            .api_key("test-key")
            .request_headers(usage_data_off_unless(shared, first_party))
            .build()
            .transcribe_file(anlg_data::english_1::AUDIO_PATH)
            .await
            .unwrap();

        let off = Some("off".to_string());
        assert_eq!(
            usage_data_headers(api.received_requests().await.unwrap()),
            [off.clone(), off.clone(), off]
        );
        assert_eq!(
            usage_data_headers(storage.received_requests().await.unwrap()),
            [None]
        );
    }

    #[tokio::test]
    async fn request_headers_follow_consent_revoked_before_a_retry() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/listen"))
            .respond_with(ResponseTemplate::new(429))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/listen"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "metadata": {},
                "results": { "channels": [] }
            })))
            .with_priority(2)
            .mount(&server)
            .await;

        let first_party = url::Url::parse(&server.uri()).unwrap().origin();
        let shared = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let client = BatchClient::<DeepgramAdapter>::builder()
            .api_base(format!("{}/v1", server.uri()))
            .api_key("test-key")
            .request_headers(usage_data_off_unless(shared.clone(), first_party))
            .build();
        assert!(
            client
                .transcribe_file(anlg_data::english_1::AUDIO_PATH)
                .await
                .is_err()
        );
        shared.store(false, std::sync::atomic::Ordering::SeqCst);
        client
            .transcribe_file(anlg_data::english_1::AUDIO_PATH)
            .await
            .unwrap();

        assert_eq!(
            usage_data_headers(server.received_requests().await.unwrap()),
            [None, Some("off".to_string())]
        );
    }

    #[tokio::test]
    async fn request_headers_scope_refuses_redirects_across_a_consent_change() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        for (shared_at_start, cross_origin) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let api = MockServer::start().await;
            let elsewhere = MockServer::start().await;
            let target = if cross_origin { &elsewhere } else { &api };
            let location = format!("{}/v1/result", target.uri());
            let shared = Arc::new(AtomicBool::new(shared_at_start));
            let change_consent = shared.clone();
            Mock::given(method("POST"))
                .and(path("/v1/listen"))
                .respond_with(move |_: &wiremock::Request| {
                    change_consent.store(!shared_at_start, Ordering::SeqCst);
                    ResponseTemplate::new(303).insert_header("Location", location.as_str())
                })
                .mount(&api)
                .await;
            Mock::given(path("/v1/result"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "metadata": {},
                    "results": { "channels": [] }
                })))
                .mount(target)
                .await;

            let first_party = url::Url::parse(&api.uri()).unwrap().origin();
            let result = BatchClient::<DeepgramAdapter>::builder()
                .api_base(format!("{}/v1", api.uri()))
                .api_key("test-key")
                .request_headers(usage_data_off_unless(shared, first_party))
                .build()
                .transcribe_file(anlg_data::english_1::AUDIO_PATH)
                .await;

            assert!(result.is_err());
            for server in [&api, &elsewhere] {
                assert!(
                    server
                        .received_requests()
                        .await
                        .unwrap()
                        .iter()
                        .all(|request| request.url.path() != "/v1/result"),
                    "followed a redirect (shared at start: {shared_at_start}, cross-origin: {cross_origin})"
                );
            }
        }
    }

    #[tokio::test]
    async fn request_headers_scope_keeps_the_default_redirect_limit_outside_it() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let api = MockServer::start().await;
        let byok = MockServer::start().await;
        let hops = 10;
        for hop in 0..hops {
            let from = if hop == 0 {
                "/v1/listen".to_string()
            } else {
                format!("/hop/{hop}")
            };
            Mock::given(path(from.as_str()))
                .respond_with(
                    ResponseTemplate::new(303)
                        .insert_header("Location", format!("/hop/{}", hop + 1).as_str()),
                )
                .mount(&byok)
                .await;
        }
        Mock::given(method("GET"))
            .and(path(format!("/hop/{hops}").as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "metadata": {},
                "results": { "channels": [] }
            })))
            .mount(&byok)
            .await;

        let first_party = url::Url::parse(&api.uri()).unwrap().origin();
        let shared = Arc::new(std::sync::atomic::AtomicBool::new(false));
        BatchClient::<DeepgramAdapter>::builder()
            .api_base(format!("{}/v1", byok.uri()))
            .api_key("test-key")
            .request_headers(usage_data_off_unless(shared, first_party))
            .build()
            .transcribe_file(anlg_data::english_1::AUDIO_PATH)
            .await
            .expect("an out-of-scope chain of ten redirects should be followed");
    }

    #[tokio::test]
    async fn request_headers_scope_refuses_a_redirect_into_it() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let api = MockServer::start().await;
        let byok = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/listen"))
            .respond_with(
                ResponseTemplate::new(303)
                    .insert_header("Location", format!("{}/v1/result", api.uri()).as_str()),
            )
            .mount(&byok)
            .await;
        Mock::given(path("/v1/result"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "metadata": {},
                "results": { "channels": [] }
            })))
            .mount(&api)
            .await;

        let first_party = url::Url::parse(&api.uri()).unwrap().origin();
        let shared = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let result = BatchClient::<DeepgramAdapter>::builder()
            .api_base(format!("{}/v1", byok.uri()))
            .api_key("test-key")
            .request_headers(usage_data_off_unless(shared, first_party))
            .build()
            .transcribe_file(anlg_data::english_1::AUDIO_PATH)
            .await;

        assert!(result.is_err());
        assert!(api.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn keyless_deepgram_batch_upload_omits_authorization_header() {
        use wiremock::matchers::{header, header_exists, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let ok_body = serde_json::json!({
            "metadata": {},
            "results": { "channels": [] }
        });
        Mock::given(method("POST"))
            .and(path("/v1/listen"))
            .and(header("authorization", "Token dg-secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(ok_body.clone()))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/listen"))
            .and(header_exists("authorization"))
            .respond_with(ResponseTemplate::new(401))
            .with_priority(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/listen"))
            .respond_with(ResponseTemplate::new(200).set_body_json(ok_body))
            .with_priority(3)
            .mount(&server)
            .await;

        for blank_key in ["", "   "] {
            let client = BatchClient::<DeepgramAdapter>::builder()
                .api_base(format!("{}/v1", server.uri()))
                .api_key(blank_key)
                .build();
            client
                .transcribe_file(anlg_data::english_1::AUDIO_PATH)
                .await
                .expect("anonymous gateway should accept keyless batch upload");
        }

        let keyed_client = BatchClient::<DeepgramAdapter>::builder()
            .api_base(format!("{}/v1", server.uri()))
            .api_key("dg-secret")
            .build();
        keyed_client
            .transcribe_file(anlg_data::english_1::AUDIO_PATH)
            .await
            .expect("keyed batch upload should send Token authorization");

        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 3);
        assert!(!requests[0].headers.contains_key("authorization"));
        assert!(!requests[1].headers.contains_key("authorization"));
        assert_eq!(
            requests[2]
                .headers
                .get("authorization")
                .and_then(|value| value.to_str().ok()),
            Some("Token dg-secret")
        );
    }
}
