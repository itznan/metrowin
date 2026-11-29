use metro_core::{BoxFuture, MetroError, MetroResult, PlaybackNetworkState, SecretString};
use reqwest::Client;
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;
use url::Url;

const MAX_POT_RESPONSE_BYTES: usize = 1024 * 1024;
const TOKEN_COOLDOWN_INITIAL: Duration = Duration::from_secs(30);
const TOKEN_COOLDOWN_MAX: Duration = Duration::from_secs(120);
const TOKEN_CACHE_TTL: Duration = Duration::from_secs(10 * 60);
const MAX_CACHED_STREAM_TOKENS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PoTokenProviderKind {
    BgutilHttp,
    WebPageAttestation,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PoTokenProviderCapabilities {
    pub providers: Vec<PoTokenProviderKind>,
    pub supports_page_bound_attestation: bool,
}

#[derive(Debug, Clone)]
pub struct PoTokenResult {
    pub player_request_token: SecretString,
    pub streaming_data_token: SecretString,
    pub visitor_data: SecretString,
    pub obtained_at: Instant,
}

/// Asynchronous capability-declared PO token provider enforcing binding & deadline safety.
pub trait PoTokenProvider: Send + Sync {
    fn capabilities(&self) -> PoTokenProviderCapabilities;

    fn get_po_token<'a>(
        &'a self,
        video_id: &'a str,
        visitor_data: &'a str,
        cookie: Option<&'a SecretString>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, MetroResult<Option<PoTokenResult>>>;

    fn invalidate_attestation(&self) -> BoxFuture<'_, ()>;
}

/// Validates trusted BotGuard interpreter endpoints before any execution (`PageBoundPoTokenMinter.kt`).
pub fn is_trusted_attestation_interpreter_url(raw: &str) -> bool {
    let Ok(url) = Url::parse(raw.trim()) else {
        return false;
    };
    if url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    (lower == "google.com"
        || lower.ends_with(".google.com")
        || lower == "gstatic.com"
        || lower.ends_with(".gstatic.com")
        || lower == "youtube.com"
        || lower.ends_with(".youtube.com"))
        && url.path().ends_with(".js")
}

/// Parses trusted attestation challenge/interpreter metadata from a YouTube watch page JSON snippet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebPageAttestationContext {
    pub event_id: String,
    pub interpreter_url: Url,
    pub challenge: String,
}

pub fn parse_webpage_attestation_context(
    raw_json: &Value,
) -> MetroResult<WebPageAttestationContext> {
    let event_id = raw_json
        .get("eventId")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| MetroError::Decode("attestation context missing eventId".to_owned()))?
        .to_owned();
    let challenge = raw_json
        .get("challenge")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| MetroError::Decode("attestation context missing challenge".to_owned()))?
        .to_owned();
    let interp_str = raw_json
        .get("interpreterUrl")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            MetroError::Decode("attestation context missing interpreterUrl".to_owned())
        })?;
    if !is_trusted_attestation_interpreter_url(interp_str) {
        return Err(MetroError::transport(
            "untrusted BotGuard interpreter URL rejected",
            false,
        ));
    }
    let interpreter_url = Url::parse(interp_str)
        .map_err(|e| MetroError::Decode(format!("invalid interpreterUrl: {e}")))?;
    Ok(WebPageAttestationContext {
        event_id,
        interpreter_url,
        challenge,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FailureCooldownScope {
    visitor_data: Option<String>,
    has_cookie: bool,
    network_scope: String,
}

#[derive(Debug)]
struct TokenFailureCooldown {
    scope: Option<FailureCooldownScope>,
    until: Option<Instant>,
    backoff: Duration,
}

impl Default for TokenFailureCooldown {
    fn default() -> Self {
        Self {
            scope: None,
            until: None,
            backoff: TOKEN_COOLDOWN_INITIAL,
        }
    }
}

impl TokenFailureCooldown {
    fn is_cooling_down(&mut self, scope: &FailureCooldownScope, now: Instant) -> bool {
        if self.scope.as_ref() != Some(scope) {
            self.reset();
            self.scope = Some(scope.clone());
            return false;
        }
        self.until.is_some_and(|u| now < u)
    }

    fn record_failure(&mut self, scope: &FailureCooldownScope, now: Instant) {
        if self.scope.as_ref() != Some(scope) {
            self.reset();
            self.scope = Some(scope.clone());
        }
        self.until = Some(now + self.backoff);
        self.backoff = (self.backoff * 2).min(TOKEN_COOLDOWN_MAX);
    }

    fn reset(&mut self) {
        self.scope = None;
        self.until = None;
        self.backoff = TOKEN_COOLDOWN_INITIAL;
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CachedTokenKey {
    visitor_data: String,
    video_id: String,
    has_cookie: bool,
    network_scope: String,
}

#[derive(Debug, Clone)]
struct CachedTokenEntry {
    result: PoTokenResult,
    expires_at: Instant,
}

#[derive(Debug, Default)]
struct ProviderCacheState {
    cooldown: TokenFailureCooldown,
    tokens: HashMap<CachedTokenKey, CachedTokenEntry>,
    network_scope: String,
}

#[derive(Debug, Deserialize)]
struct PotResponsePayload {
    #[serde(rename = "poToken")]
    po_token: String,
    #[serde(rename = "contentBinding")]
    content_binding: String,
}

/// HTTP client for `bgutil-ytdlp-pot-provider-rs` enforcing binding match, deadlines, and cancellation.
#[derive(Debug)]
pub struct BgutilHttpPoTokenProvider {
    client: Client,
    endpoint_url: Url,
    request_timeout: Duration,
    state: Arc<Mutex<ProviderCacheState>>,
}

impl BgutilHttpPoTokenProvider {
    pub fn new(base_url: Url, request_timeout: Duration) -> MetroResult<Self> {
        if !matches!(base_url.scheme(), "http" | "https") {
            return Err(MetroError::InvalidInput(
                "PO token sidecar URL must be http or https".to_owned(),
            ));
        }
        let clean = base_url
            .join("get_pot")
            .map_err(|e| MetroError::InvalidInput(format!("invalid sidecar URL: {e}")))?;
        let client = Client::builder()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(request_timeout)
            .build()
            .map_err(|e| MetroError::transport(format!("sidecar client error: {e}"), false))?;
        Ok(Self {
            client,
            endpoint_url: clean,
            request_timeout,
            state: Arc::new(Mutex::new(ProviderCacheState::default())),
        })
    }

    pub fn set_network_state(&self, net: &PlaybackNetworkState) {
        let mut guard = self.state.lock().expect("pot state lock");
        let s = net.health_scope();
        if guard.network_scope != s {
            guard.network_scope = s;
            guard.tokens.clear();
            guard.cooldown.reset();
        }
    }

    async fn fetch_bound_token(
        &self,
        expected_binding: &str,
        cancel: &CancellationToken,
    ) -> MetroResult<String> {
        if cancel.is_cancelled() {
            return Err(MetroError::Cancelled);
        }
        let fut = self
            .client
            .post(self.endpoint_url.as_str())
            .json(&json!({ "content_binding": expected_binding }))
            .send();
        let resp = tokio::select! {
            () = cancel.cancelled() => return Err(MetroError::Cancelled),
            () = tokio::time::sleep(self.request_timeout) => {
                return Err(MetroError::transport("PO token sidecar timed out", true));
            }
            r = fut => r.map_err(|e| MetroError::transport(format!("PO token sidecar error: {e}"), true))?,
        };
        if !resp.status().is_success() {
            return Err(MetroError::transport(
                format!("PO token sidecar returned HTTP {}", resp.status().as_u16()),
                resp.status().is_server_error(),
            ));
        }
        let bytes = crate::http::read_bounded_bytes(resp, MAX_POT_RESPONSE_BYTES, cancel).await?;
        let parsed: PotResponsePayload = serde_json::from_slice(&bytes)
            .map_err(|e| MetroError::Decode(format!("invalid PO token JSON: {e}")))?;
        // Never substitute an unbound or mismatched contentBinding token.
        if parsed.content_binding != expected_binding || parsed.po_token.trim().is_empty() {
            return Err(MetroError::Decode(
                "PO token contentBinding mismatch or empty token".to_owned(),
            ));
        }
        Ok(parsed.po_token)
    }
}

impl PoTokenProvider for BgutilHttpPoTokenProvider {
    fn capabilities(&self) -> PoTokenProviderCapabilities {
        PoTokenProviderCapabilities {
            providers: vec![PoTokenProviderKind::BgutilHttp],
            supports_page_bound_attestation: false,
        }
    }

    fn get_po_token<'a>(
        &'a self,
        video_id: &'a str,
        visitor_data: &'a str,
        cookie: Option<&'a SecretString>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, MetroResult<Option<PoTokenResult>>> {
        Box::pin(async move {
            if visitor_data.trim().is_empty() || video_id.trim().is_empty() {
                return Ok(None);
            }
            let has_cookie = cookie.is_some_and(|c| !c.expose().trim().is_empty());
            let now = Instant::now();

            let (cache_key, scope) = {
                let mut guard = self.state.lock().expect("pot state lock");
                let net_scope = guard.network_scope.clone();
                let scope = FailureCooldownScope {
                    visitor_data: Some(visitor_data.to_owned()),
                    has_cookie,
                    network_scope: net_scope.clone(),
                };
                if guard.cooldown.is_cooling_down(&scope, now) {
                    return Ok(None);
                }
                let key = CachedTokenKey {
                    visitor_data: visitor_data.to_owned(),
                    video_id: video_id.to_owned(),
                    has_cookie,
                    network_scope: net_scope,
                };
                guard.tokens.retain(|_, v| now < v.expires_at);
                if let Some(entry) = guard.tokens.get(&key) {
                    return Ok(Some(entry.result.clone()));
                }
                (key, scope)
            };

            let (player_res, stream_res) = tokio::join!(
                self.fetch_bound_token(visitor_data, cancel),
                self.fetch_bound_token(video_id, cancel),
            );

            match (player_res, stream_res) {
                (Ok(player_tok), Ok(stream_tok)) => {
                    let result = PoTokenResult {
                        player_request_token: SecretString::new(player_tok),
                        streaming_data_token: SecretString::new(stream_tok),
                        visitor_data: SecretString::new(visitor_data),
                        obtained_at: Instant::now(),
                    };
                    let mut guard = self.state.lock().expect("pot state lock");
                    if guard.network_scope != scope.network_scope {
                        // Reject stale token generated before a network switch.
                        return Ok(None);
                    }
                    guard.cooldown.reset();
                    if guard.tokens.len() >= MAX_CACHED_STREAM_TOKENS
                        && let Some(oldest) = guard.tokens.keys().next().cloned()
                    {
                        guard.tokens.remove(&oldest);
                    }
                    guard.tokens.insert(
                        cache_key,
                        CachedTokenEntry {
                            result: result.clone(),
                            expires_at: Instant::now() + TOKEN_CACHE_TTL,
                        },
                    );
                    Ok(Some(result))
                }
                (Err(MetroError::Cancelled), _) | (_, Err(MetroError::Cancelled)) => {
                    Err(MetroError::Cancelled)
                }
                (Err(e), _) | (_, Err(e)) => {
                    let mut guard = self.state.lock().expect("pot state lock");
                    guard.cooldown.record_failure(&scope, Instant::now());
                    tracing::warn!(category = ?e.category(), "PO token provider failed");
                    Ok(None)
                }
            }
        })
    }

    fn invalidate_attestation(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let mut guard = self.state.lock().expect("pot state lock");
            guard.tokens.clear();
            guard.cooldown.reset();
        })
    }
}
