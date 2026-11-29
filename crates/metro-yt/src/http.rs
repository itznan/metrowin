use crate::session::{
    DESKTOP_USER_AGENT, InnerTubeClientKind, InnerTubeEndpoints, SessionManager, SessionSnapshot,
    compute_sapisid_authorization, is_expired_youtube_status, is_youtube_logged_out,
};
use metro_core::{CorrelationId, MetroError, MetroResult, SecretString};
use reqwest::header::{
    AUTHORIZATION, CONTENT_TYPE, COOKIE, HeaderMap, ORIGIN, REFERER, USER_AGENT,
};
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode};
use serde_json::Value;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;

pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub const SMALL_RESPONSE_LIMIT: usize = 2 * 1024 * 1024;
pub const FEED_RESPONSE_LIMIT: usize = 12 * 1024 * 1024;
const MAX_RETRY_AFTER_SECS: u64 = 120;

#[derive(Debug, Clone)]
pub struct HttpTransportConfig {
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
    pub endpoints: InnerTubeEndpoints,
}

impl Default for HttpTransportConfig {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            endpoints: InnerTubeEndpoints::default(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryMode {
    /// Used for idempotent read endpoints (`browse`, `search`, `account_menu`, `next`).
    Idempotent { max_attempts: u8 },
    /// Mandatory for mutations (`create`, `edit_playlist`, `like`, `subscribe`, `feedback`).
    SingleAttempt,
}

#[derive(Debug, Clone, Copy)]
pub struct PostRequest<'a> {
    pub client_kind: InnerTubeClientKind,
    pub endpoint_path: &'a str,
    pub body: &'a Value,
    pub snapshot: &'a SessionSnapshot,
    pub include_login: bool,
    pub forbidden_expires_session: bool,
    pub max_bytes: usize,
    pub retry_mode: RetryMode,
}

impl<'a> PostRequest<'a> {
    pub fn remix_read(
        endpoint_path: &'a str,
        body: &'a Value,
        snapshot: &'a SessionSnapshot,
        include_login: bool,
        max_bytes: usize,
        max_attempts: u8,
    ) -> Self {
        Self {
            client_kind: InnerTubeClientKind::WebRemix,
            endpoint_path,
            body,
            snapshot,
            include_login,
            forbidden_expires_session: false,
            max_bytes,
            retry_mode: RetryMode::Idempotent { max_attempts },
        }
    }

    pub fn remix_mutation(
        endpoint_path: &'a str,
        body: &'a Value,
        snapshot: &'a SessionSnapshot,
    ) -> Self {
        Self {
            client_kind: InnerTubeClientKind::WebRemix,
            endpoint_path,
            body,
            snapshot,
            include_login: true,
            forbidden_expires_session: false,
            max_bytes: SMALL_RESPONSE_LIMIT,
            retry_mode: RetryMode::SingleAttempt,
        }
    }
}

#[derive(Debug, Clone)]
pub struct InnerTubeHttp {
    client: Client,
    config: HttpTransportConfig,
    sessions: SessionManager,
}

impl InnerTubeHttp {
    pub fn new(config: HttpTransportConfig, sessions: SessionManager) -> MetroResult<Self> {
        // Explicit redirect ban prevents accidentally forwarding cookies/auth headers off-origin.
        let client = Client::builder()
            .redirect(Policy::none())
            .connect_timeout(config.connect_timeout)
            .timeout(config.request_timeout)
            .build()
            .map_err(|e| {
                MetroError::transport(format!("failed to build HTTP client: {e}"), false)
            })?;
        Ok(Self {
            client,
            config,
            sessions,
        })
    }

    pub fn sessions(&self) -> &SessionManager {
        &self.sessions
    }

    pub fn endpoints(&self) -> &InnerTubeEndpoints {
        &self.config.endpoints
    }

    pub async fn post_json(
        &self,
        corr_id: CorrelationId,
        req: PostRequest<'_>,
        cancel: &CancellationToken,
    ) -> MetroResult<Value> {
        let url = self
            .config
            .endpoints
            .endpoint_url(req.client_kind, req.endpoint_path)?;
        let use_auth = req.include_login && req.snapshot.has_sap_cookie_auth();
        let max_attempts = match req.retry_mode {
            RetryMode::SingleAttempt => 1,
            RetryMode::Idempotent { max_attempts } => max_attempts.max(1),
        };

        for attempt in 1..=max_attempts {
            if cancel.is_cancelled() {
                return Err(MetroError::Cancelled);
            }
            self.sessions
                .ensure_current(req.snapshot.generation)
                .await?;

            let started = Instant::now();
            let result = self
                .execute_once(corr_id, &url, req, use_auth, cancel)
                .await;

            match result {
                Ok(json) => {
                    self.sessions
                        .ensure_current(req.snapshot.generation)
                        .await?;
                    // Detect silently signed-out HTML/JSON responses before accepting payload.
                    if use_auth && is_youtube_logged_out(&json) {
                        self.sessions
                            .invalidate_if_current(req.snapshot.generation)
                            .await;
                        tracing::warn!(
                            corr_id = %corr_id,
                            endpoint = req.endpoint_path,
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "signed-in request returned logged-out InnerTube context"
                        );
                        return Err(MetroError::auth_expired(
                            "YouTube returned a signed-out session response",
                        ));
                    }
                    if let Some(visitor) = json
                        .get("responseContext")
                        .and_then(|c| c.get("visitorData"))
                        .and_then(Value::as_str)
                        .filter(|v| !v.trim().is_empty())
                        && req.snapshot.effective_visitor_data().is_none()
                    {
                        self.sessions
                            .set_visitor_data_if_current(
                                req.snapshot.generation,
                                SecretString::new(visitor),
                            )
                            .await;
                    }
                    return Ok(json);
                }
                Err(err) => {
                    self.sessions
                        .ensure_current(req.snapshot.generation)
                        .await?;
                    let can_retry =
                        attempt < max_attempts && err.is_retryable() && !cancel.is_cancelled();
                    if !can_retry {
                        return Err(err);
                    }
                    let wait = retry_delay(&err, attempt);
                    tracing::debug!(
                        corr_id = %corr_id,
                        endpoint = req.endpoint_path,
                        attempt,
                        wait_ms = wait.as_millis() as u64,
                        category = ?err.category(),
                        "retrying idempotent InnerTube request"
                    );
                    tokio::select! {
                        () = cancel.cancelled() => return Err(MetroError::Cancelled),
                        () = tokio::time::sleep(wait) => {}
                    }
                }
            }
        }

        Err(MetroError::transport(
            format!(
                "exhausted {max_attempts} attempts for {}",
                req.endpoint_path
            ),
            false,
        ))
    }

    async fn execute_once(
        &self,
        corr_id: CorrelationId,
        url: &url::Url,
        req_opts: PostRequest<'_>,
        use_auth: bool,
        cancel: &CancellationToken,
    ) -> MetroResult<Value> {
        let mut req_url = url.clone();
        req_url
            .query_pairs_mut()
            .append_pair("prettyPrint", "false");
        let client_kind = req_opts.client_kind;
        let snapshot = req_opts.snapshot;
        let mut req = self
            .client
            .post(req_url.as_str())
            .header(USER_AGENT, DESKTOP_USER_AGENT)
            .header(CONTENT_TYPE, "application/json")
            .header(ORIGIN, client_kind.origin())
            .header("X-Origin", client_kind.origin())
            .header(REFERER, format!("{}/", client_kind.origin()));

        if let Some(visitor) = snapshot.effective_visitor_data() {
            req = req.header("X-Goog-Visitor-Id", visitor);
        }

        if use_auth && let Some(auth) = snapshot.auth.as_ref() {
            req = req
                .header(COOKIE, auth.cookie.expose())
                .header("X-Goog-AuthUser", &auth.auth_user);

            let now_secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if let Some(auth_hdr) =
                compute_sapisid_authorization(auth.cookie.expose(), client_kind.origin(), now_secs)
            {
                req = req.header(AUTHORIZATION, auth_hdr.expose());
            }
        }

        let response = tokio::select! {
            () = cancel.cancelled() => return Err(MetroError::Cancelled),
            res = req.json(req_opts.body).send() => res.map_err(|e| classify_reqwest_error(url.path(), &e))?,
        };

        let status = response.status();
        tracing::debug!(
            corr_id = %corr_id,
            path = url.path(),
            status = status.as_u16(),
            authenticated = use_auth,
            "InnerTube HTTP response"
        );

        if status.is_redirection() {
            return Err(MetroError::transport(
                format!(
                    "unexpected HTTP redirect {} rejected by transport policy",
                    status.as_u16()
                ),
                false,
            ));
        }

        if is_expired_youtube_status(
            status.as_u16(),
            use_auth,
            req_opts.forbidden_expires_session,
        ) {
            self.sessions
                .invalidate_if_current(snapshot.generation)
                .await;
            return Err(MetroError::auth_expired(format!(
                "YouTube session expired with HTTP {}",
                status.as_u16()
            )));
        }

        if status == StatusCode::TOO_MANY_REQUESTS {
            let retry_after = parse_retry_after(response.headers());
            return Err(MetroError::rate_limited(
                retry_after,
                format!("HTTP 429 on {}", url.path()),
            ));
        }

        if status == StatusCode::NOT_FOUND {
            return Err(MetroError::Unavailable(format!(
                "resource not found (HTTP 404) at {}",
                url.path()
            )));
        }

        if !status.is_success() {
            let retryable = status.is_server_error() || status == StatusCode::REQUEST_TIMEOUT;
            return Err(MetroError::transport(
                format!("HTTP {} at {}", status.as_u16(), url.path()),
                retryable,
            ));
        }

        let bytes = read_bounded_bytes(response, req_opts.max_bytes, cancel).await?;
        serde_json::from_slice(&bytes)
            .map_err(|e| MetroError::Decode(format!("invalid JSON from {}: {e}", url.path())))
    }

    pub async fn get_authed_url(
        &self,
        url: &url::Url,
        snapshot: &SessionSnapshot,
        cancel: &CancellationToken,
    ) -> MetroResult<u16> {
        if cancel.is_cancelled() {
            return Err(MetroError::Cancelled);
        }
        self.sessions.ensure_current(snapshot.generation).await?;
        let mut req = self
            .client
            .get(url.as_str())
            .header(USER_AGENT, DESKTOP_USER_AGENT)
            .header(ORIGIN, InnerTubeClientKind::WebRemix.origin())
            .header(
                REFERER,
                format!("{}/", InnerTubeClientKind::WebRemix.origin()),
            );
        if let Some(visitor) = snapshot.effective_visitor_data() {
            req = req.header("X-Goog-Visitor-Id", visitor);
        }
        if let Some(auth) = snapshot.auth.as_ref() {
            req = req
                .header(COOKIE, auth.cookie.expose())
                .header("X-Goog-AuthUser", &auth.auth_user);
            let now_secs = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            if let Some(auth_hdr) = compute_sapisid_authorization(
                auth.cookie.expose(),
                InnerTubeClientKind::WebRemix.origin(),
                now_secs,
            ) {
                req = req.header(AUTHORIZATION, auth_hdr.expose());
            }
        }
        let resp = tokio::select! {
            () = cancel.cancelled() => return Err(MetroError::Cancelled),
            r = req.send() => r.map_err(|e| classify_reqwest_error(url.path(), &e))?,
        };
        let status = resp.status();
        if status.is_redirection() {
            return Err(MetroError::transport(
                "tracking ping redirect rejected",
                false,
            ));
        }
        if !status.is_success() {
            return Err(MetroError::transport(
                format!("tracking HTTP {}", status.as_u16()),
                status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS,
            ));
        }
        Ok(status.as_u16())
    }
}

pub(crate) async fn read_bounded_bytes(
    mut response: reqwest::Response,
    max_bytes: usize,
    cancel: &CancellationToken,
) -> MetroResult<Vec<u8>> {
    if let Some(len) = response.content_length()
        && len > max_bytes as u64
    {
        return Err(MetroError::Decode(format!(
            "response Content-Length {len} exceeded {max_bytes} byte limit"
        )));
    }

    let initial_cap = response
        .content_length()
        .and_then(|l| usize::try_from(l).ok())
        .map_or(8 * 1024, |l| l.min(max_bytes));
    let mut buf = Vec::with_capacity(initial_cap);

    loop {
        if cancel.is_cancelled() {
            return Err(MetroError::Cancelled);
        }
        let next = tokio::select! {
            () = cancel.cancelled() => return Err(MetroError::Cancelled),
            chunk = response.chunk() => chunk.map_err(|e| MetroError::transport(format!("body read error: {e}"), true))?,
        };
        let Some(chunk) = next else {
            break;
        };
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(MetroError::Decode(format!(
                "response body exceeded {max_bytes} byte limit"
            )));
        }
        buf.extend_from_slice(&chunk);
    }

    Ok(buf)
}

fn classify_reqwest_error(path: &str, err: &reqwest::Error) -> MetroError {
    if err.is_timeout() {
        MetroError::transport(format!("request timeout at {path}"), true)
    } else if err.is_connect() || err.is_request() {
        MetroError::transport(format!("network error at {path}: {err}"), true)
    } else if err.is_decode() || err.is_body() {
        MetroError::transport(
            format!("stream/decode transport error at {path}: {err}"),
            true,
        )
    } else {
        MetroError::transport(format!("HTTP error at {path}: {err}"), false)
    }
}

fn parse_retry_after(headers: &HeaderMap) -> Option<u64> {
    let raw = headers.get("retry-after")?.to_str().ok()?.trim();
    raw.parse::<u64>().ok().map(|s| s.min(MAX_RETRY_AFTER_SECS))
}

fn retry_delay(err: &MetroError, attempt: u8) -> Duration {
    match err {
        MetroError::RateLimited {
            retry_after_secs: Some(secs),
            ..
        } => Duration::from_secs((*secs).min(MAX_RETRY_AFTER_SECS)),
        _ => {
            let backoff_ms = 250u64.saturating_mul(1u64 << (attempt.saturating_sub(1).min(4)));
            Duration::from_millis(backoff_ms.min(4_000))
        }
    }
}
