//! Async HTTP-client met connection pooling (HTTP/2) en single-flight Client-ID beheer voor SoundCloud.

use futures::stream::{self, StreamExt};
use regex::Regex;
use reqwest::{Client, Response};
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};

use super::constants::{TIMEOUT_SECS, USER_AGENT};
use super::error::SoundCloudError;

const DEFAULT_HOMEPAGE_URL: &str = "https://soundcloud.com";
const DEFAULT_API_BASE_URL: &str = "https://api-v2.soundcloud.com";

/// Gedeelde async SoundCloud HTTP-client met gecachete `client_id` en single-flight refresh.
pub struct SoundCloudClient {
    http: Client,
    homepage_url: String,
    api_base_url: String,
    allow_test_script_origins: bool,
    cached_client_id: RwLock<Option<String>>,
    refresh_lock: Mutex<()>,
}

impl SoundCloudClient {
    /// Maakt een nieuwe productie-client aan met HTTP/2 pooling, gzip en standaard timeouts.
    pub fn new() -> Result<Self, SoundCloudError> {
        Self::build(DEFAULT_HOMEPAGE_URL, DEFAULT_API_BASE_URL, false)
    }

    /// Maakt een client aan met aangepaste basis-URL's (bedoeld voor geïsoleerde `wiremock` tests).
    #[cfg(test)]
    pub fn with_base_urls(
        homepage_url: impl Into<String>,
        api_base_url: impl Into<String>,
    ) -> Result<Self, SoundCloudError> {
        Self::build(homepage_url, api_base_url, true)
    }

    fn build(
        homepage_url: impl Into<String>,
        api_base_url: impl Into<String>,
        allow_test_script_origins: bool,
    ) -> Result<Self, SoundCloudError> {
        let http = Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(TIMEOUT_SECS))
            .pool_max_idle_per_host(16)
            .build()
            .map_err(|exc| {
                SoundCloudError::api(format!("Kon HTTP-client niet initialiseren: {exc}"))
            })?;

        Ok(Self {
            http,
            homepage_url: homepage_url.into(),
            api_base_url: api_base_url.into(),
            allow_test_script_origins,
            cached_client_id: RwLock::new(None),
            refresh_lock: Mutex::new(()),
        })
    }

    pub fn http(&self) -> &Client {
        &self.http
    }

    pub fn api_base_url(&self) -> &str {
        &self.api_base_url
    }

    /// Maakt de gecachete `client_id` ongeldig.
    pub async fn reset_client_id(&self) {
        let mut guard = self.cached_client_id.write().await;
        *guard = None;
    }

    /// Stelt expliciet een `client_id` in (o.a. nuttig voor tests).
    pub async fn set_client_id(&self, client_id: impl Into<String>) {
        let mut guard = self.cached_client_id.write().await;
        *guard = Some(client_id.into());
    }

    /// Geeft de huidige gecachete `client_id` terug zonder een netwerkverzoek te doen.
    pub async fn peek_cached_client_id(&self) -> Option<String> {
        self.cached_client_id.read().await.clone()
    }

    /// Haalt de gecachete `client_id` op of vraagt een verse op via de SoundCloud-homepage.
    /// Gebruikt een single-flight lock zodat gelijktijdige aanroepen slechts één keer scrapen.
    pub async fn get_cached_client_id(&self) -> Result<String, SoundCloudError> {
        if let Some(cid) = self.cached_client_id.read().await.clone() {
            return Ok(cid);
        }

        let _refresh_guard = self.refresh_lock.lock().await;
        if let Some(cid) = self.cached_client_id.read().await.clone() {
            return Ok(cid);
        }

        let fresh = self.fetch_fresh_client_id().await?;
        *self.cached_client_id.write().await = Some(fresh.clone());
        Ok(fresh)
    }

    /// Ververst de `client_id` éénmalig wanneer `stale_id` is afgewezen met 401/403.
    /// Als een andere parallelle taak de `client_id` inmiddels al vernieuwd heeft, wordt die hergebruikt.
    async fn refresh_client_id_if_stale(&self, stale_id: &str) -> Result<String, SoundCloudError> {
        let _refresh_guard = self.refresh_lock.lock().await;

        if let Some(current) = self.cached_client_id.read().await.clone() {
            if current != stale_id {
                return Ok(current);
            }
        }

        *self.cached_client_id.write().await = None;
        let fresh = self.fetch_fresh_client_id().await?;
        *self.cached_client_id.write().await = Some(fresh.clone());
        Ok(fresh)
    }

    /// Haalt dynamisch een actieve 32-tekens `client_id` op uit de SoundCloud-frontend JS-bundels.
    /// Downloadt JS-bundels parallel (max 6 tegelijk) en stopt direct bij de eerste match.
    pub async fn fetch_fresh_client_id(&self) -> Result<String, SoundCloudError> {
        static PROD_SCRIPT_RE: OnceLock<Regex> = OnceLock::new();
        static TEST_SCRIPT_RE: OnceLock<Regex> = OnceLock::new();
        static CLIENT_ID_RE: OnceLock<Regex> = OnceLock::new();

        let homepage_resp = self
            .http
            .get(&self.homepage_url)
            .send()
            .await
            .map_err(|exc| {
                SoundCloudError::api(format!("Kan SoundCloud homepage niet bereiken: {exc}"))
            })?;

        if !homepage_resp.status().is_success() {
            return Err(SoundCloudError::api(format!(
                "Kan SoundCloud homepage niet bereiken: HTTP {}",
                homepage_resp.status().as_u16()
            )));
        }

        let html = homepage_resp.text().await.map_err(|exc| {
            SoundCloudError::api(format!("Kan SoundCloud homepage niet lezen: {exc}"))
        })?;

        let script_re = if self.allow_test_script_origins {
            TEST_SCRIPT_RE.get_or_init(|| {
                Regex::new(r#"<script crossorigin src="(https?://[^"]+/assets/[^"]+\.js)"></script>"#)
                    .expect("geldige test script regex")
            })
        } else {
            PROD_SCRIPT_RE.get_or_init(|| {
                Regex::new(
                    r#"<script crossorigin src="(https://a-v2\.sndcdn\.com/assets/[^"]+\.js)"></script>"#,
                )
                .expect("geldige prod script regex")
            })
        };

        let script_urls: Vec<String> = script_re
            .captures_iter(&html)
            .filter_map(|cap| cap.get(1).map(|m| m.as_str().to_string()))
            .collect();

        if script_urls.is_empty() {
            return Err(SoundCloudError::api(
                "Geen JS-bestanden gevonden op de SoundCloud-homepage.",
            ));
        }

        let cid_re = CLIENT_ID_RE.get_or_init(|| {
            Regex::new(r#"client_id:"([a-zA-Z0-9]{32})""#).expect("geldige client_id regex")
        });

        let mut js_stream = stream::iter(script_urls)
            .map(|script_url| {
                let http = self.http.clone();
                async move {
                    let resp = http.get(&script_url).send().await.ok()?;
                    if !resp.status().is_success() {
                        return None;
                    }
                    resp.text().await.ok()
                }
            })
            .buffer_unordered(6);

        while let Some(maybe_js) = js_stream.next().await {
            if let Some(js_text) = maybe_js {
                if let Some(cap) = cid_re.captures(&js_text) {
                    if let Some(m) = cap.get(1) {
                        return Ok(m.as_str().to_string());
                    }
                }
            }
        }

        Err(SoundCloudError::api(
            "Kon geen geldige client_id vinden in de SoundCloud JS-bestanden.",
        ))
    }

    /// Voert een GET-verzoek uit met een `client_id`.
    /// Bij HTTP 401 of 403 wordt de gecachete `client_id` automatisch vernieuwd (single-flight)
    /// en wordt het verzoek eenmalig herhaald.
    pub async fn fetch_with_retry(
        &self,
        url: &str,
        params: &[(&str, &str)],
        override_client_id: Option<&str>,
    ) -> Result<(Response, String), SoundCloudError> {
        let mut active_client_id = match override_client_id {
            Some(cid) if !cid.is_empty() => cid.to_string(),
            _ => self.get_cached_client_id().await?,
        };

        let resp = self
            .send_with_client_id(url, params, &active_client_id)
            .await
            .map_err(|exc| {
                SoundCloudError::api(format!("Netwerkfout bij SoundCloud-verzoek: {exc}"))
            })?;

        if resp.status().as_u16() == 401 || resp.status().as_u16() == 403 {
            active_client_id = self.refresh_client_id_if_stale(&active_client_id).await?;
            let retry_resp = self
                .send_with_client_id(url, params, &active_client_id)
                .await
                .map_err(|exc| {
                    SoundCloudError::api(format!("Netwerkfout na vernieuwen client_id: {exc}"))
                })?;
            return Ok((retry_resp, active_client_id));
        }

        Ok((resp, active_client_id))
    }

    async fn send_with_client_id(
        &self,
        url: &str,
        params: &[(&str, &str)],
        client_id: &str,
    ) -> Result<Response, reqwest::Error> {
        static REPLACE_CID_RE: OnceLock<Regex> = OnceLock::new();

        let (req_url, include_cid_param) = if url.contains("client_id=") {
            let re = REPLACE_CID_RE.get_or_init(|| {
                Regex::new(r"([?&]client_id=)[^&]+").expect("geldige replace client_id regex")
            });
            let replaced = re
                .replace(url, format!("${{1}}{client_id}").as_str())
                .into_owned();
            (replaced, false)
        } else {
            (url.to_string(), true)
        };

        let mut query_pairs: Vec<(&str, &str)> = params.to_vec();
        if include_cid_param {
            query_pairs.push(("client_id", client_id));
        }

        self.http.get(&req_url).query(&query_pairs).send().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const VALID_CID_1: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const VALID_CID_2: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[tokio::test]
    async fn test_get_cached_client_id_scrapes_parallel_and_caches() {
        let server = MockServer::start().await;

        let homepage_html = format!(
            r#"<html>
                <script crossorigin src="{uri}/assets/app-1.js"></script>
                <script crossorigin src="{uri}/assets/app-2.js"></script>
            </html>"#,
            uri = server.uri()
        );

        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_string(homepage_html))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/assets/app-1.js"))
            .respond_with(ResponseTemplate::new(200).set_body_string("console.log('no id');"))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/assets/app-2.js"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(format!(r#"var cfg={{client_id:"{VALID_CID_1}"}};"#)),
            )
            .mount(&server)
            .await;

        let client = SoundCloudClient::with_base_urls(server.uri(), server.uri()).unwrap();

        let cid1 = client.get_cached_client_id().await.unwrap();
        let cid2 = client.get_cached_client_id().await.unwrap();
        assert_eq!(cid1, VALID_CID_1);
        assert_eq!(cid2, VALID_CID_1);
    }

    #[tokio::test]
    async fn test_reset_client_id_clears_cache() {
        let client = SoundCloudClient::new().unwrap();
        client.set_client_id(VALID_CID_1).await;
        assert_eq!(
            client.peek_cached_client_id().await.as_deref(),
            Some(VALID_CID_1)
        );

        client.reset_client_id().await;
        assert!(client.peek_cached_client_id().await.is_none());
    }

    #[tokio::test]
    async fn test_fetch_with_retry_auto_refreshes_on_401() {
        let server = MockServer::start().await;

        // Homepage + JS met verse client_id
        let homepage_html = format!(
            r#"<script crossorigin src="{uri}/assets/fresh.js"></script>"#,
            uri = server.uri()
        );
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_string(homepage_html))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/assets/fresh.js"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(format!(r#"client_id:"{VALID_CID_2}""#)),
            )
            .mount(&server)
            .await;

        // Verlopen client_id -> 401
        Mock::given(method("GET"))
            .and(path("/resolve"))
            .and(query_param("client_id", VALID_CID_1))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&server)
            .await;

        // Verse client_id -> 200
        Mock::given(method("GET"))
            .and(path("/resolve"))
            .and(query_param("client_id", VALID_CID_2))
            .respond_with(ResponseTemplate::new(200).set_body_string(r#"{"title":"OK"}"#))
            .expect(1)
            .mount(&server)
            .await;

        let client = SoundCloudClient::with_base_urls(server.uri(), server.uri()).unwrap();
        client.set_client_id(VALID_CID_1).await;

        let target_url = format!("{}/resolve?url=https://soundcloud.com/a/b&client_id={VALID_CID_1}", server.uri());
        let (resp, used_cid) = client.fetch_with_retry(&target_url, &[], None).await.unwrap();

        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(used_cid, VALID_CID_2);
        assert_eq!(
            client.peek_cached_client_id().await.as_deref(),
            Some(VALID_CID_2)
        );
    }

    #[tokio::test]
    async fn test_single_flight_refresh_only_scrapes_once_under_concurrency() {
        let server = MockServer::start().await;

        let homepage_html = format!(
            r#"<script crossorigin src="{uri}/assets/fresh.js"></script>"#,
            uri = server.uri()
        );
        // Homepage mag maximaal 1x worden aangeroepen ondanks 6 gelijktijdige 401-responses
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_string(homepage_html))
            .expect(1)
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/assets/fresh.js"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(format!(r#"client_id:"{VALID_CID_2}""#)),
            )
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/tracks"))
            .and(query_param("client_id", VALID_CID_1))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        Mock::given(method("GET"))
            .and(path("/tracks"))
            .and(query_param("client_id", VALID_CID_2))
            .respond_with(ResponseTemplate::new(200).set_body_string("[]"))
            .mount(&server)
            .await;

        let client = Arc::new(SoundCloudClient::with_base_urls(server.uri(), server.uri()).unwrap());
        client.set_client_id(VALID_CID_1).await;

        let mut handles = Vec::new();
        for _ in 0..6 {
            let c = Arc::clone(&client);
            let url = format!("{}/tracks", server.uri());
            handles.push(tokio::spawn(async move {
                let (resp, cid) = c.fetch_with_retry(&url, &[], None).await.unwrap();
                (resp.status().as_u16(), cid)
            }));
        }

        for h in handles {
            let (status, cid) = h.await.unwrap();
            assert_eq!(status, 200);
            assert_eq!(cid, VALID_CID_2);
        }
    }

    #[tokio::test]
    async fn test_fetch_fresh_client_id_error_when_missing() {
        let server = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>Geen scripts</html>"))
            .mount(&server)
            .await;

        let client = SoundCloudClient::with_base_urls(server.uri(), server.uri()).unwrap();
        let err = client.fetch_fresh_client_id().await.unwrap_err();
        assert!(err.to_string().contains("Geen JS-bestanden gevonden"));
    }
}
