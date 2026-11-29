use metro_core::{AccountId, ContinuationOwnership, MetroError, MetroResult, SecretString};
use serde_json::{Value, json};
use sha1::{Digest, Sha1};
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock};
use url::Url;

pub const WEB_REMIX_CLIENT_NAME: &str = "WEB_REMIX";
pub const WEB_REMIX_CLIENT_VERSION: &str = "1.20260707.12.00";
pub const WEB_CLIENT_NAME: &str = "WEB";
pub const WEB_CLIENT_VERSION: &str = "2.20260707.01.00";
pub const MUSIC_ORIGIN: &str = "https://music.youtube.com";
pub const WWW_ORIGIN: &str = "https://www.youtube.com";
pub const DESKTOP_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YouTubeLocale {
    pub hl: String,
    pub gl: String,
}

impl Default for YouTubeLocale {
    fn default() -> Self {
        Self {
            hl: "en".to_owned(),
            gl: "US".to_owned(),
        }
    }
}

impl YouTubeLocale {
    pub fn new(hl: impl AsRef<str>, gl: impl AsRef<str>) -> MetroResult<Self> {
        let hl_clean = sanitize_locale_part(hl.as_ref(), "hl", "en")?;
        let gl_clean = sanitize_locale_part(gl.as_ref(), "gl", "US")?;
        Ok(Self {
            hl: hl_clean,
            gl: gl_clean,
        })
    }
}

fn sanitize_locale_part(raw: &str, field: &str, default: &str) -> MetroResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(default.to_owned());
    }
    if trimmed.chars().any(char::is_control) {
        return Err(MetroError::InvalidInput(format!(
            "locale {field} must not contain control characters"
        )));
    }
    // Strip Unicode extensions (e.g., `en-US-u-rg-uszzzz`) that InnerTube rejects with HTTP 400.
    let base = trimmed.split("-u-").next().unwrap_or(trimmed).trim();
    if base.is_empty() {
        Ok(default.to_owned())
    } else {
        Ok(base.to_owned())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InnerTubeClientKind {
    WebRemix,
    Web,
}

impl InnerTubeClientKind {
    pub fn client_name(self) -> &'static str {
        match self {
            Self::WebRemix => WEB_REMIX_CLIENT_NAME,
            Self::Web => WEB_CLIENT_NAME,
        }
    }

    pub fn client_version(self) -> &'static str {
        match self {
            Self::WebRemix => WEB_REMIX_CLIENT_VERSION,
            Self::Web => WEB_CLIENT_VERSION,
        }
    }

    pub fn origin(self) -> &'static str {
        match self {
            Self::WebRemix => MUSIC_ORIGIN,
            Self::Web => WWW_ORIGIN,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InnerTubeEndpoints {
    pub music_base_url: Url,
    pub www_base_url: Url,
}

impl Default for InnerTubeEndpoints {
    fn default() -> Self {
        Self {
            music_base_url: Url::parse("https://music.youtube.com/youtubei/v1/")
                .expect("valid default music URL"),
            www_base_url: Url::parse("https://www.youtube.com/youtubei/v1/")
                .expect("valid default www URL"),
        }
    }
}

impl InnerTubeEndpoints {
    pub fn custom(music_base_url: Url, www_base_url: Url) -> MetroResult<Self> {
        Ok(Self {
            music_base_url: ensure_trailing_slash(music_base_url)?,
            www_base_url: ensure_trailing_slash(www_base_url)?,
        })
    }

    pub fn endpoint_url(&self, client: InnerTubeClientKind, path: &str) -> MetroResult<Url> {
        let base = match client {
            InnerTubeClientKind::WebRemix => &self.music_base_url,
            InnerTubeClientKind::Web => &self.www_base_url,
        };
        let clean = path.trim_start_matches('/');
        base.join(clean)
            .map_err(|e| MetroError::InvalidInput(format!("invalid endpoint path '{clean}': {e}")))
    }
}

fn ensure_trailing_slash(mut url: Url) -> MetroResult<Url> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(MetroError::InvalidInput(
            "endpoint base URL must use http or https".to_owned(),
        ));
    }
    if !url.path().ends_with('/') {
        let with_slash = format!("{}/", url.path());
        url.set_path(&with_slash);
    }
    Ok(url)
}

/// Sanitized authentication credentials for YouTube Music requests.
/// Secrets stay wrapped in `SecretString` so Debug/Display output always redacts.
#[derive(Debug, Clone)]
pub struct AuthCredentials {
    pub cookie: SecretString,
    pub visitor_data: Option<SecretString>,
    pub data_sync_id: Option<SecretString>,
    pub auth_user: String,
}

impl AuthCredentials {
    pub fn new(
        raw_cookie: impl AsRef<str>,
        visitor_data: Option<&str>,
        data_sync_id: Option<&str>,
        auth_user: Option<&str>,
    ) -> MetroResult<Self> {
        let cookie = sanitize_cookie_string(raw_cookie.as_ref());
        if cookie.is_empty() {
            return Err(MetroError::InvalidInput(
                "cookie string must not be empty".to_owned(),
            ));
        }
        let visitor = visitor_data
            .map(sanitize_single_line)
            .filter(|v| !v.is_empty())
            .map(SecretString::new);
        let data_sync = data_sync_id
            .map(sanitize_data_sync_id)
            .filter(|d| !d.is_empty())
            .map(SecretString::new);
        let auth_user_clean = auth_user
            .map(sanitize_auth_user)
            .unwrap_or_else(|| "0".to_owned());

        Ok(Self {
            cookie: SecretString::new(cookie),
            visitor_data: visitor,
            data_sync_id: data_sync,
            auth_user: auth_user_clean,
        })
    }

    pub fn has_sap_cookie_auth(&self) -> bool {
        has_sap_cookie(self.cookie.expose())
    }
}

pub fn sanitize_cookie_string(raw: &str) -> String {
    let no_ctrl: String = raw.chars().filter(|c| !c.is_control()).collect();
    let trimmed = no_ctrl.trim();
    let without_prefix = trimmed
        .strip_prefix("Cookie:")
        .or_else(|| trimmed.strip_prefix("cookie:"))
        .unwrap_or(trimmed)
        .trim();
    without_prefix.trim_end_matches(';').trim().to_owned()
}

pub fn sanitize_data_sync_id(raw: &str) -> String {
    let trimmed = raw.trim();
    let before = trimmed.split("||").next().unwrap_or("").trim();
    if !before.is_empty() {
        before.to_owned()
    } else {
        trimmed
            .split_once("||")
            .map(|(_, after)| after.trim().to_owned())
            .unwrap_or_default()
    }
}

pub fn sanitize_auth_user(raw: &str) -> String {
    let digits: String = raw.chars().filter(char::is_ascii_digit).collect();
    if digits.is_empty() {
        "0".to_owned()
    } else {
        digits
    }
}

fn sanitize_single_line(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_owned()
}

pub fn has_sap_cookie(cookie_header: &str) -> bool {
    extract_cookie_pair(cookie_header, "SAPISID").is_some()
        || extract_cookie_pair(cookie_header, "__Secure-3PAPISID").is_some()
        || extract_cookie_pair(cookie_header, "__Secure-1PAPISID").is_some()
}

fn extract_cookie_pair<'a>(cookie_header: &'a str, name: &str) -> Option<&'a str> {
    for part in cookie_header.split(';') {
        let entry = part.trim();
        if let Some((k, v)) = entry.split_once('=')
            && k.trim() == name
        {
            let val = v.trim();
            if !val.is_empty() {
                return Some(val);
            }
        }
    }
    None
}

/// Computes `SAPISIDHASH` (and optional `SAPISID1PHASH`) Authorization value for YouTube hosts.
pub fn compute_sapisid_authorization(
    cookie_header: &str,
    origin: &str,
    timestamp_secs: u64,
) -> Option<SecretString> {
    let primary = extract_cookie_pair(cookie_header, "SAPISID")
        .or_else(|| extract_cookie_pair(cookie_header, "__Secure-3PAPISID"));
    let p1 = extract_cookie_pair(cookie_header, "__Secure-1PAPISID");

    let mut parts = Vec::new();
    if let Some(sap) = primary.or(p1) {
        let sig = sapisid_sha1(timestamp_secs, sap, origin);
        parts.push(format!("SAPISIDHASH {timestamp_secs}_{sig}"));
    }
    if let Some(one_p) = p1 {
        let sig = sapisid_sha1(timestamp_secs, one_p, origin);
        parts.push(format!("SAPISID1PHASH {timestamp_secs}_{sig}"));
    }
    if parts.is_empty() {
        None
    } else {
        Some(SecretString::new(parts.join(" ")))
    }
}

fn sapisid_sha1(timestamp_secs: u64, cookie_val: &str, origin: &str) -> String {
    let input = format!("{timestamp_secs} {cookie_val} {origin}");
    let digest = Sha1::digest(input.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[derive(Debug, Clone)]
pub struct SessionSnapshot {
    pub generation: u64,
    pub auth: Option<AuthCredentials>,
    pub visitor_data: Option<SecretString>,
    pub use_login_for_browse: bool,
    pub locale: YouTubeLocale,
}

impl SessionSnapshot {
    pub fn has_sap_cookie_auth(&self) -> bool {
        self.auth
            .as_ref()
            .is_some_and(AuthCredentials::has_sap_cookie_auth)
    }

    pub fn effective_visitor_data(&self) -> Option<&str> {
        self.auth
            .as_ref()
            .and_then(|a| a.visitor_data.as_ref())
            .or(self.visitor_data.as_ref())
            .map(SecretString::expose)
            .filter(|s| !s.is_empty())
    }

    pub fn ownership(&self) -> ContinuationOwnership {
        if self.has_sap_cookie_auth() {
            // Bind ownership to monotonic session generation without exposing tokens/dataSyncId.
            let id = AccountId::new(format!("session-{}", self.generation))
                .expect("generation account id is always valid");
            ContinuationOwnership::Account(id)
        } else if self.effective_visitor_data().is_some() {
            ContinuationOwnership::Visitor(format!("visitor-gen-{}", self.generation))
        } else {
            ContinuationOwnership::Anonymous
        }
    }

    pub fn build_context_json(&self, client: InnerTubeClientKind, include_login: bool) -> Value {
        let mut client_obj = serde_json::Map::new();
        client_obj.insert("clientName".to_owned(), json!(client.client_name()));
        client_obj.insert("clientVersion".to_owned(), json!(client.client_version()));
        client_obj.insert("hl".to_owned(), json!(self.locale.hl));
        client_obj.insert("gl".to_owned(), json!(self.locale.gl));
        if let Some(visitor) = self.effective_visitor_data() {
            client_obj.insert("visitorData".to_owned(), json!(visitor));
        }

        let mut user_obj = serde_json::Map::new();
        user_obj.insert("lockedSafetyMode".to_owned(), json!(false));
        if include_login
            && let Some(sync_id) = self
                .auth
                .as_ref()
                .and_then(|a| a.data_sync_id.as_ref())
                .map(SecretString::expose)
                .filter(|s| !s.is_empty())
        {
            user_obj.insert("onBehalfOfUser".to_owned(), json!(sync_id));
        }

        json!({
            "client": Value::Object(client_obj),
            "request": {
                "internalExperimentFlags": [],
                "useSsl": true,
            },
            "user": Value::Object(user_obj),
        })
    }
}

#[derive(Debug, Clone)]
struct SessionState {
    generation: u64,
    auth: Option<AuthCredentials>,
    visitor_data: Option<SecretString>,
    use_login_for_browse: bool,
    locale: YouTubeLocale,
}

#[derive(Debug, Clone)]
pub struct SessionManager {
    state: Arc<RwLock<SessionState>>,
    switch_lock: Arc<Mutex<()>>,
}

impl Default for SessionManager {
    fn default() -> Self {
        Self::new(YouTubeLocale::default())
    }
}

impl SessionManager {
    pub fn new(locale: YouTubeLocale) -> Self {
        Self {
            state: Arc::new(RwLock::new(SessionState {
                generation: 1,
                auth: None,
                visitor_data: None,
                use_login_for_browse: true,
                locale,
            })),
            switch_lock: Arc::new(Mutex::new(())),
        }
    }

    pub async fn snapshot(&self) -> SessionSnapshot {
        let guard = self.state.read().await;
        SessionSnapshot {
            generation: guard.generation,
            auth: guard.auth.clone(),
            visitor_data: guard.visitor_data.clone(),
            use_login_for_browse: guard.use_login_for_browse,
            locale: guard.locale.clone(),
        }
    }

    pub async fn replace_session(
        &self,
        auth: Option<AuthCredentials>,
        visitor_data: Option<SecretString>,
        use_login_for_browse: bool,
    ) -> SessionSnapshot {
        let _switch_guard = self.switch_lock.lock().await;
        let mut guard = self.state.write().await;
        guard.generation = guard.generation.saturating_add(1);
        guard.auth = auth;
        if visitor_data.is_some() {
            guard.visitor_data = visitor_data;
        }
        guard.use_login_for_browse = use_login_for_browse;
        SessionSnapshot {
            generation: guard.generation,
            auth: guard.auth.clone(),
            visitor_data: guard.visitor_data.clone(),
            use_login_for_browse: guard.use_login_for_browse,
            locale: guard.locale.clone(),
        }
    }

    pub async fn set_visitor_data_if_current(
        &self,
        expected_generation: u64,
        visitor_data: SecretString,
    ) -> bool {
        let _switch_guard = self.switch_lock.lock().await;
        let mut guard = self.state.write().await;
        if guard.generation != expected_generation {
            return false;
        }
        guard.visitor_data = Some(visitor_data);
        true
    }

    pub async fn set_locale(&self, locale: YouTubeLocale) -> SessionSnapshot {
        let _switch_guard = self.switch_lock.lock().await;
        let mut guard = self.state.write().await;
        if guard.locale != locale {
            guard.locale = locale;
            guard.generation = guard.generation.saturating_add(1);
        }
        SessionSnapshot {
            generation: guard.generation,
            auth: guard.auth.clone(),
            visitor_data: guard.visitor_data.clone(),
            use_login_for_browse: guard.use_login_for_browse,
            locale: guard.locale.clone(),
        }
    }

    /// Invalidates authenticated credentials ONLY when the active generation still matches.
    pub async fn invalidate_if_current(&self, expected_generation: u64) -> bool {
        let _switch_guard = self.switch_lock.lock().await;
        let mut guard = self.state.write().await;
        if guard.generation != expected_generation || guard.auth.is_none() {
            return false;
        }
        guard.auth = None;
        guard.generation = guard.generation.saturating_add(1);
        true
    }

    pub async fn ensure_current(&self, expected_generation: u64) -> MetroResult<()> {
        let guard = self.state.read().await;
        if guard.generation != expected_generation {
            return Err(MetroError::auth_expired(
                "YouTube session changed during in-flight request",
            ));
        }
        Ok(())
    }
}

pub fn is_expired_youtube_status(
    status: u16,
    has_authenticated_session: bool,
    forbidden_expires_session: bool,
) -> bool {
    has_authenticated_session && (status == 401 || (forbidden_expires_session && status == 403))
}

/// Detects signed-out responses from either `mainAppWebResponseContext.loggedOut` or
/// `serviceTrackingParams` `GFEEDBACK.logged_in == "0"` (`YouTubeRepository.kt` line 2907).
pub fn is_youtube_logged_out(response: &Value) -> bool {
    let Some(context) = response.get("responseContext").and_then(Value::as_object) else {
        return false;
    };
    if let Some(logged_out) = context
        .get("mainAppWebResponseContext")
        .and_then(|v| v.get("loggedOut"))
        .and_then(Value::as_bool)
    {
        return logged_out;
    }
    context
        .get("serviceTrackingParams")
        .and_then(Value::as_array)
        .is_some_and(|services| {
            services.iter().any(|svc| {
                svc.get("service").and_then(Value::as_str) == Some("GFEEDBACK")
                    && svc
                        .get("params")
                        .and_then(Value::as_array)
                        .is_some_and(|params| {
                            params.iter().any(|p| {
                                p.get("key").and_then(Value::as_str) == Some("logged_in")
                                    && p.get("value").and_then(Value::as_str) == Some("0")
                            })
                        })
            })
        })
}
