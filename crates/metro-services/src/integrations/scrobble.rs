use metro_core::{MetroDb, MetroError, MetroResult, PendingScrobbleRecord, SecretString, SongItem};
use reqwest::Client;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, RETRY_AFTER};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use url::Url;

pub const DEFAULT_LASTFM_API_URL: &str = "https://ws.audioscrobbler.com/2.0/";
pub const DEFAULT_LISTENBRAINZ_API_ROOT: &str = "https://api.listenbrainz.org/1";
const BASE_RETRY_MS: i64 = 30_000;
const MAX_RETRY_MS: i64 = 6 * 60 * 60 * 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ScrobbleProvider {
    LastFm,
    ListenBrainz,
}

impl ScrobbleProvider {
    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::LastFm => "LAST_FM",
            Self::ListenBrainz => "LISTEN_BRAINZ",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ScrobbleFailureDisposition {
    Authentication,
    Retry,
    Permanent,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScrobbleConfig {
    pub enabled: bool,
    pub lastfm_enabled: bool,
    pub lastfm_now_playing: bool,
    pub listenbrainz_enabled: bool,
    pub listenbrainz_now_playing: bool,
    pub min_song_duration_secs: i64,
    pub scrobble_delay_percent: f32,
    pub scrobble_max_delay_secs: i64,
}

impl Default for ScrobbleConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            lastfm_enabled: true,
            lastfm_now_playing: true,
            listenbrainz_enabled: true,
            listenbrainz_now_playing: true,
            min_song_duration_secs: 30,
            scrobble_delay_percent: 0.5,
            scrobble_max_delay_secs: 240,
        }
    }
}

#[derive(Clone)]
pub struct LastFmCredentials {
    pub api_key: SecretString,
    pub api_secret: SecretString,
    pub username: String,
    pub session_key: SecretString,
    pub session_expired: bool,
    pub api_url: String,
}

impl std::fmt::Debug for LastFmCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LastFmCredentials")
            .field("username", &self.username)
            .field("session_expired", &self.session_expired)
            .field("api_url", &self.api_url)
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct ListenBrainzCredentials {
    pub username: String,
    pub token: SecretString,
    pub api_root: String,
}

impl std::fmt::Debug for ListenBrainzCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListenBrainzCredentials")
            .field("username", &self.username)
            .field("api_root", &self.api_root)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Default)]
struct ScrobbleState {
    config: ScrobbleConfig,
    lastfm: Option<LastFmCredentials>,
    listenbrainz: Option<ListenBrainzCredentials>,
}

/// Validates and normalizes a ListenBrainz API root (`ListenBrainz.normalizeApiRoot`).
pub fn normalize_listenbrainz_api_root(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Some(DEFAULT_LISTENBRAINZ_API_ROOT.to_owned());
    }
    let url = Url::parse(trimmed).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none_or(str::is_empty) {
        return None;
    }
    Some(trimmed.to_owned())
}

pub fn scrobble_status_disposition(status_code: u16) -> ScrobbleFailureDisposition {
    if matches!(status_code, 401 | 403) {
        ScrobbleFailureDisposition::Authentication
    } else if matches!(status_code, 408 | 429) || status_code >= 500 {
        ScrobbleFailureDisposition::Retry
    } else {
        ScrobbleFailureDisposition::Permanent
    }
}

pub fn lastfm_error_disposition(code: i64) -> ScrobbleFailureDisposition {
    match code {
        4 | 9 | 14 => ScrobbleFailureDisposition::Authentication,
        11 | 16 | 29 => ScrobbleFailureDisposition::Retry,
        _ => ScrobbleFailureDisposition::Permanent,
    }
}

pub fn sign_lastfm_params(params: &BTreeMap<String, String>, api_secret: &str) -> String {
    let mut input = String::new();
    for (k, v) in params {
        input.push_str(k);
        input.push_str(v);
    }
    input.push_str(api_secret);
    md5_hex(input.as_bytes())
}

pub fn next_scrobble_attempt_ms(
    attempt: i32,
    now_ms: i64,
    retry_after_ms: Option<i64>,
    seed: u32,
) -> i64 {
    let exp = (attempt - 1).clamp(0, 10) as u32;
    let backoff = BASE_RETRY_MS.saturating_mul(1i64 << exp).min(MAX_RETRY_MS);
    let jitter = i64::from(seed % 10_000);
    let wait = backoff
        .saturating_add(jitter)
        .max(retry_after_ms.unwrap_or(0));
    now_ms.saturating_add(wait)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScrobbleBatchReport {
    pub attempted: usize,
    pub succeeded: usize,
    pub retried: usize,
    pub dropped_permanent: usize,
    pub held_for_reauth: usize,
}

/// Last.fm + ListenBrainz scrobbling backend with durable pending queue,
/// exponential backoff, credential expiry hold/recovery, and opt-in flags.
pub struct ScrobbleService {
    db: MetroDb,
    http: Client,
    state: Arc<std::sync::RwLock<ScrobbleState>>,
    submit_mutex: Arc<Mutex<()>>,
}

impl std::fmt::Debug for ScrobbleService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScrobbleService").finish_non_exhaustive()
    }
}

impl ScrobbleService {
    pub fn new(db: MetroDb, http: Client, config: ScrobbleConfig) -> Self {
        Self {
            db,
            http,
            state: Arc::new(std::sync::RwLock::new(ScrobbleState {
                config,
                lastfm: None,
                listenbrainz: None,
            })),
            submit_mutex: Arc::new(Mutex::new(())),
        }
    }

    pub fn config(&self) -> ScrobbleConfig {
        self.state.read().expect("scrobble lock").config.clone()
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.state.write().expect("scrobble lock").config.enabled = enabled;
    }

    pub fn set_config(&self, config: ScrobbleConfig) {
        self.state.write().expect("scrobble lock").config = config;
    }

    pub fn lastfm_session(&self) -> Option<LastFmCredentials> {
        self.state.read().expect("scrobble lock").lastfm.clone()
    }

    pub fn listenbrainz_session(&self) -> Option<ListenBrainzCredentials> {
        self.state
            .read()
            .expect("scrobble lock")
            .listenbrainz
            .clone()
    }

    async fn run_db<T, F>(&self, f: F) -> MetroResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&MetroDb) -> MetroResult<T> + Send + 'static,
    {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || f(&db))
            .await
            .map_err(|e| MetroError::Storage(format!("scrobble db task failed: {e}")))?
    }

    pub fn should_scrobble(
        &self,
        played_ms: i64,
        duration_secs: Option<i64>,
        is_live: bool,
    ) -> bool {
        let cfg = self.config();
        if !cfg.enabled || is_live {
            return false;
        }
        let Some(dur) = duration_secs.filter(|&d| d >= cfg.min_song_duration_secs) else {
            return false;
        };
        let threshold_ms = ((dur as f64) * 1_000.0 * f64::from(cfg.scrobble_delay_percent))
            .min((cfg.scrobble_max_delay_secs as f64) * 1_000.0)
            .max(1_000.0) as i64;
        played_ms >= threshold_ms
    }

    pub async fn connect_lastfm(&self, creds: LastFmCredentials) -> MetroResult<()> {
        if creds.username.trim().is_empty() || creds.session_key.is_empty() {
            return Err(MetroError::InvalidInput(
                "Last.fm username and session key must not be empty".to_owned(),
            ));
        }
        let username = creds.username.clone();
        {
            let mut g = self.state.write().expect("scrobble lock");
            g.lastfm = Some(LastFmCredentials {
                session_expired: false,
                ..creds
            });
        }
        // Keep durable offline queue intact for the same account across restarts and reauth; purge other accounts.
        self.run_db(move |db| {
            db.clear_pending_scrobbles_except_account(
                ScrobbleProvider::LastFm.as_db_str(),
                &username,
            )
        })
        .await?;
        Ok(())
    }

    pub async fn connect_lastfm_mobile_session(
        &self,
        api_url: &str,
        api_key: SecretString,
        api_secret: SecretString,
        username: &str,
        password: &SecretString,
        cancel: &CancellationToken,
    ) -> MetroResult<LastFmCredentials> {
        if cancel.is_cancelled() {
            return Err(MetroError::Cancelled);
        }
        let mut params = BTreeMap::new();
        params.insert("method".to_owned(), "auth.getMobileSession".to_owned());
        params.insert("username".to_owned(), username.to_owned());
        params.insert("password".to_owned(), password.expose().to_owned());
        params.insert("api_key".to_owned(), api_key.expose().to_owned());
        let api_sig = sign_lastfm_params(&params, api_secret.expose());
        let body = encode_form_body(&params, &api_sig);

        let resp = tokio::select! {
            () = cancel.cancelled() => return Err(MetroError::Cancelled),
            r = self.http
                .post(api_url)
                .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(body)
                .send() => r.map_err(|e| MetroError::transport(e.to_string(), true))?,
        };
        let status = resp.status().as_u16();
        let text = resp
            .text()
            .await
            .map_err(|e| MetroError::Decode(e.to_string()))?;
        let val: serde_json::Value = serde_json::from_str(&text)
            .map_err(|e| MetroError::Decode(format!("invalid Last.fm auth JSON: {e}")))?;
        if let Some(code) = val.get("error").and_then(|v| v.as_i64()) {
            let msg = val["message"].as_str().unwrap_or("Last.fm auth failed");
            return Err(match lastfm_error_disposition(code) {
                ScrobbleFailureDisposition::Authentication => {
                    MetroError::auth_expired(format!("Last.fm error {code}: {msg}"))
                }
                ScrobbleFailureDisposition::Retry => {
                    MetroError::transport(format!("Last.fm error {code}: {msg}"), true)
                }
                ScrobbleFailureDisposition::Permanent => {
                    MetroError::InvalidInput(format!("Last.fm error {code}: {msg}"))
                }
            });
        }
        if !(200..300).contains(&status) {
            return Err(MetroError::transport(
                format!("Last.fm auth HTTP {status}"),
                status >= 500 || status == 429,
            ));
        }
        let session_key = val["session"]["key"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| MetroError::Decode("Last.fm auth missing session key".to_owned()))?;
        let resolved_name = val["session"]["name"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(username);
        let creds = LastFmCredentials {
            api_key,
            api_secret,
            username: resolved_name.to_owned(),
            session_key: SecretString::new(session_key),
            session_expired: false,
            api_url: api_url.to_owned(),
        };
        self.connect_lastfm(creds.clone()).await?;
        Ok(creds)
    }

    pub async fn disconnect_lastfm(&self) -> MetroResult<()> {
        self.state.write().expect("scrobble lock").lastfm = None;
        self.run_db(|db| db.clear_pending_scrobbles(ScrobbleProvider::LastFm.as_db_str()))
            .await?;
        Ok(())
    }

    pub async fn connect_listenbrainz(
        &self,
        api_root: &str,
        token: SecretString,
        cancel: &CancellationToken,
    ) -> MetroResult<ListenBrainzCredentials> {
        if cancel.is_cancelled() {
            return Err(MetroError::Cancelled);
        }
        if token.is_empty() {
            return Err(MetroError::InvalidInput(
                "ListenBrainz token is empty".to_owned(),
            ));
        }
        let normalized_root = normalize_listenbrainz_api_root(api_root).ok_or_else(|| {
            MetroError::InvalidInput("ListenBrainz API root must be an http(s) URL".to_owned())
        })?;
        let resp = tokio::select! {
            () = cancel.cancelled() => return Err(MetroError::Cancelled),
            r = self.http
                .get(format!("{normalized_root}/validate-token"))
                .header(AUTHORIZATION, format!("Token {}", token.expose()))
                .send() => r.map_err(|e| MetroError::transport(e.to_string(), true))?,
        };
        let status = resp.status().as_u16();
        let val: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| MetroError::Decode(e.to_string()))?;
        if !(200..300).contains(&status) {
            return Err(match scrobble_status_disposition(status) {
                ScrobbleFailureDisposition::Authentication => {
                    MetroError::auth_expired(format!("ListenBrainz HTTP {status}"))
                }
                ScrobbleFailureDisposition::Retry => {
                    MetroError::transport(format!("ListenBrainz HTTP {status}"), true)
                }
                ScrobbleFailureDisposition::Permanent => {
                    MetroError::InvalidInput(format!("ListenBrainz HTTP {status}"))
                }
            });
        }
        if !val["valid"].as_bool().unwrap_or(false) && val["valid"].as_str() != Some("true") {
            return Err(MetroError::auth_expired("ListenBrainz token is invalid"));
        }
        let username = val["user_name"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| MetroError::Decode("ListenBrainz missing user_name".to_owned()))?
            .to_owned();
        let keep_user = username.clone();
        let creds = ListenBrainzCredentials {
            username,
            token,
            api_root: normalized_root,
        };
        {
            let mut g = self.state.write().expect("scrobble lock");
            g.listenbrainz = Some(creds.clone());
            g.config.listenbrainz_enabled = true;
        }
        self.run_db(move |db| {
            db.clear_pending_scrobbles_except_account(
                ScrobbleProvider::ListenBrainz.as_db_str(),
                &keep_user,
            )
        })
        .await?;
        Ok(creds)
    }

    pub async fn disconnect_listenbrainz(&self) -> MetroResult<()> {
        self.state.write().expect("scrobble lock").listenbrainz = None;
        self.run_db(|db| db.clear_pending_scrobbles(ScrobbleProvider::ListenBrainz.as_db_str()))
            .await?;
        Ok(())
    }

    pub async fn enqueue_scrobble(
        &self,
        song: &SongItem,
        started_at_secs: i64,
        submission_id: &str,
    ) -> MetroResult<Vec<PendingScrobbleRecord>> {
        let cfg = self.config();
        if !cfg.enabled {
            return Err(MetroError::Unsupported(
                "scrobbling integration is disabled".to_owned(),
            ));
        }
        let artist = song
            .artists
            .first()
            .map(|a| a.name.clone())
            .unwrap_or_default();
        let mut created = Vec::new();
        if cfg.lastfm_enabled
            && let Some(lfm) = self.lastfm_session()
        {
            created.push(PendingScrobbleRecord {
                id: format!(
                    "{}:{}:{}",
                    ScrobbleProvider::LastFm.as_db_str(),
                    lfm.username,
                    submission_id
                ),
                provider: ScrobbleProvider::LastFm.as_db_str().to_owned(),
                account: lfm.username,
                track: song.title.clone(),
                artist: artist.clone(),
                album: song.album.as_ref().map(|a| a.name.clone()),
                album_artist: song.artists.first().map(|a| a.name.clone()),
                duration: song.duration_secs,
                timestamp: started_at_secs,
                attempt_count: 0,
                next_attempt_at_ms: 0,
            });
        }
        if cfg.listenbrainz_enabled
            && let Some(lb) = self.listenbrainz_session()
        {
            created.push(PendingScrobbleRecord {
                id: format!(
                    "{}:{}:{}",
                    ScrobbleProvider::ListenBrainz.as_db_str(),
                    lb.username,
                    submission_id
                ),
                provider: ScrobbleProvider::ListenBrainz.as_db_str().to_owned(),
                account: lb.username,
                track: song.title.clone(),
                artist,
                album: song.album.as_ref().map(|a| a.name.clone()),
                album_artist: None,
                duration: song.duration_secs,
                timestamp: started_at_secs,
                attempt_count: 0,
                next_attempt_at_ms: 0,
            });
        }
        let to_store = created.clone();
        self.run_db(move |db| {
            for rec in &to_store {
                db.upsert_pending_scrobble(rec)?;
            }
            Ok(())
        })
        .await?;
        Ok(created)
    }

    pub async fn list_pending(&self) -> MetroResult<Vec<PendingScrobbleRecord>> {
        self.run_db(|db| db.list_pending_scrobbles()).await
    }

    /// Sends transient `now playing` updates to enabled providers when feature flags permit.
    pub async fn send_now_playing(
        &self,
        song: &SongItem,
        cancel: &CancellationToken,
    ) -> MetroResult<()> {
        if cancel.is_cancelled() {
            return Err(MetroError::Cancelled);
        }
        let cfg = self.config();
        if !cfg.enabled || song.is_live() {
            return Ok(());
        }
        let artist = song
            .artists
            .first()
            .map(|a| a.name.clone())
            .unwrap_or_default();
        if artist.trim().is_empty() || song.title.trim().is_empty() {
            return Ok(());
        }
        if cfg.lastfm_enabled
            && cfg.lastfm_now_playing
            && let Some(lfm) = self.lastfm_session()
            && !lfm.session_expired
        {
            let mut params = BTreeMap::new();
            params.insert("method".to_owned(), "track.updateNowPlaying".to_owned());
            params.insert("artist".to_owned(), artist.clone());
            params.insert("track".to_owned(), song.title.clone());
            params.insert("api_key".to_owned(), lfm.api_key.expose().to_owned());
            params.insert("sk".to_owned(), lfm.session_key.expose().to_owned());
            if let Some(ref alb) = song.album {
                params.insert("album".to_owned(), alb.name.clone());
            }
            if let Some(dur) = song.duration_secs {
                params.insert("duration".to_owned(), dur.to_string());
            }
            let sig = sign_lastfm_params(&params, lfm.api_secret.expose());
            let body = encode_form_body(&params, &sig);
            let _ = tokio::select! {
                () = cancel.cancelled() => return Err(MetroError::Cancelled),
                r = self.http
                    .post(&lfm.api_url)
                    .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                    .body(body)
                    .send() => r,
            };
        }
        if cfg.listenbrainz_enabled
            && cfg.listenbrainz_now_playing
            && let Some(lb) = self.listenbrainz_session()
        {
            let payload = serde_json::json!({
                "listen_type": "playing_now",
                "payload": [{
                    "track_metadata": {
                        "artist_name": artist,
                        "track_name": song.title,
                    }
                }]
            });
            let _ = tokio::select! {
                () = cancel.cancelled() => return Err(MetroError::Cancelled),
                r = self.http
                    .post(format!("{}/submit-listens", lb.api_root.trim_end_matches('/')))
                    .header(AUTHORIZATION, format!("Token {}", lb.token.expose()))
                    .json(&payload)
                    .send() => r,
            };
        }
        Ok(())
    }

    /// Processes due pending scrobbles in SQLite with backoff, permanent removal,
    /// and Last.fm expired-session queue preservation (`ScrobbleManager.kt`).
    pub async fn flush_pending_scrobbles(
        &self,
        now_ms: i64,
        cancel: &CancellationToken,
    ) -> MetroResult<ScrobbleBatchReport> {
        let _lock = self.submit_mutex.lock().await;
        let cfg = self.config();
        if !cfg.enabled {
            return Err(MetroError::Unsupported(
                "scrobbling integration is disabled".to_owned(),
            ));
        }

        let mut report = ScrobbleBatchReport {
            attempted: 0,
            succeeded: 0,
            retried: 0,
            dropped_permanent: 0,
            held_for_reauth: 0,
        };
        let mut blocked_providers = HashSet::new();
        let all = self.list_pending().await?;

        for pending in all {
            if cancel.is_cancelled() {
                return Err(MetroError::Cancelled);
            }
            if blocked_providers.contains(&pending.provider) || pending.next_attempt_at_ms > now_ms
            {
                continue;
            }
            match pending.provider.as_str() {
                "LAST_FM" => {
                    if !cfg.lastfm_enabled {
                        continue;
                    }
                    let Some(lfm) = self.lastfm_session() else {
                        continue;
                    };
                    if lfm.account_matches(&pending.account) && lfm.session_expired {
                        report.held_for_reauth += 1;
                        continue;
                    }
                    if !lfm.account_matches(&pending.account) {
                        continue;
                    }
                    report.attempted += 1;
                    match self.submit_lastfm(&lfm, &pending, cancel).await {
                        Ok(()) => {
                            let id = pending.id.clone();
                            self.run_db(move |db| db.remove_pending_scrobble(&id))
                                .await?;
                            report.succeeded += 1;
                        }
                        Err((ScrobbleFailureDisposition::Authentication, Some(9), _)) => {
                            if let Some(ref mut cur) = self.state.write().expect("lock").lastfm
                                && cur.username == lfm.username
                            {
                                cur.session_expired = true;
                            }
                            blocked_providers.insert(pending.provider.clone());
                            report.held_for_reauth += 1;
                        }
                        Err((
                            ScrobbleFailureDisposition::Authentication
                            | ScrobbleFailureDisposition::Permanent,
                            _,
                            _,
                        )) => {
                            let id = pending.id.clone();
                            self.run_db(move |db| db.remove_pending_scrobble(&id))
                                .await?;
                            report.dropped_permanent += 1;
                        }
                        Err((ScrobbleFailureDisposition::Retry, _, retry_after_ms)) => {
                            let next_attempts = pending.attempt_count + 1;
                            let next_ms = next_scrobble_attempt_ms(
                                next_attempts,
                                now_ms,
                                retry_after_ms,
                                stable_u32_hash(&pending.id),
                            );
                            let updated = PendingScrobbleRecord {
                                attempt_count: next_attempts,
                                next_attempt_at_ms: next_ms,
                                ..pending.clone()
                            };
                            let prev = pending.clone();
                            self.run_db(move |db| {
                                db.replace_pending_scrobble_if_unchanged(&prev, &updated)
                            })
                            .await?;
                            blocked_providers.insert(pending.provider.clone());
                            report.retried += 1;
                        }
                    }
                }
                "LISTEN_BRAINZ" => {
                    if !cfg.listenbrainz_enabled {
                        continue;
                    }
                    let Some(lb) = self.listenbrainz_session() else {
                        continue;
                    };
                    if lb.username != pending.account {
                        continue;
                    }
                    report.attempted += 1;
                    match self.submit_listenbrainz(&lb, &pending, cancel).await {
                        Ok(()) => {
                            let id = pending.id.clone();
                            self.run_db(move |db| db.remove_pending_scrobble(&id))
                                .await?;
                            report.succeeded += 1;
                        }
                        Err((
                            ScrobbleFailureDisposition::Authentication
                            | ScrobbleFailureDisposition::Permanent,
                            _,
                        )) => {
                            let id = pending.id.clone();
                            self.run_db(move |db| db.remove_pending_scrobble(&id))
                                .await?;
                            report.dropped_permanent += 1;
                        }
                        Err((ScrobbleFailureDisposition::Retry, retry_after_ms)) => {
                            let next_attempts = pending.attempt_count + 1;
                            let next_ms = next_scrobble_attempt_ms(
                                next_attempts,
                                now_ms,
                                retry_after_ms,
                                stable_u32_hash(&pending.id),
                            );
                            let updated = PendingScrobbleRecord {
                                attempt_count: next_attempts,
                                next_attempt_at_ms: next_ms,
                                ..pending.clone()
                            };
                            let prev = pending.clone();
                            self.run_db(move |db| {
                                db.replace_pending_scrobble_if_unchanged(&prev, &updated)
                            })
                            .await?;
                            blocked_providers.insert(pending.provider.clone());
                            report.retried += 1;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(report)
    }

    async fn submit_lastfm(
        &self,
        creds: &LastFmCredentials,
        pending: &PendingScrobbleRecord,
        cancel: &CancellationToken,
    ) -> Result<(), (ScrobbleFailureDisposition, Option<i64>, Option<i64>)> {
        let mut params = BTreeMap::new();
        params.insert("method".to_owned(), "track.scrobble".to_owned());
        params.insert("artist".to_owned(), pending.artist.clone());
        params.insert("track".to_owned(), pending.track.clone());
        params.insert("timestamp".to_owned(), pending.timestamp.to_string());
        params.insert("api_key".to_owned(), creds.api_key.expose().to_owned());
        params.insert("sk".to_owned(), creds.session_key.expose().to_owned());
        params.insert("chosenByUser".to_owned(), "1".to_owned());
        if let Some(ref alb) = pending.album {
            params.insert("album".to_owned(), alb.clone());
        }
        if let Some(ref aa) = pending.album_artist {
            params.insert("albumArtist".to_owned(), aa.clone());
        }
        if let Some(dur) = pending.duration {
            params.insert("duration".to_owned(), dur.to_string());
        }
        let sig = sign_lastfm_params(&params, creds.api_secret.expose());
        let body = encode_form_body(&params, &sig);

        let resp = tokio::select! {
            () = cancel.cancelled() => return Err((ScrobbleFailureDisposition::Retry, None, None)),
            r = self.http
                .post(&creds.api_url)
                .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(body)
                .send() => r.map_err(|_| (ScrobbleFailureDisposition::Retry, None, None))?,
        };
        let status = resp.status().as_u16();
        let retry_after_ms = resp
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<i64>().ok())
            .map(|s| s.max(0).saturating_mul(1_000));
        let text = resp
            .text()
            .await
            .map_err(|_| (scrobble_status_disposition(status), None, retry_after_ms))?;
        let val: serde_json::Value = serde_json::from_str(&text)
            .map_err(|_| (scrobble_status_disposition(status), None, retry_after_ms))?;
        if let Some(code) = val.get("error").and_then(|v| v.as_i64()) {
            return Err((lastfm_error_disposition(code), Some(code), retry_after_ms));
        }
        if !(200..300).contains(&status) {
            return Err((scrobble_status_disposition(status), None, retry_after_ms));
        }
        let accepted = val["scrobbles"]["@attr"]["accepted"]
            .as_i64()
            .or_else(|| {
                val["scrobbles"]["@attr"]["accepted"]
                    .as_str()
                    .and_then(|s| s.parse().ok())
            })
            .unwrap_or(0);
        if accepted <= 0 {
            return Err((ScrobbleFailureDisposition::Permanent, None, None));
        }
        Ok(())
    }

    async fn submit_listenbrainz(
        &self,
        creds: &ListenBrainzCredentials,
        pending: &PendingScrobbleRecord,
        cancel: &CancellationToken,
    ) -> Result<(), (ScrobbleFailureDisposition, Option<i64>)> {
        let mut metadata = serde_json::Map::new();
        metadata.insert("artist_name".to_owned(), serde_json::json!(pending.artist));
        metadata.insert("track_name".to_owned(), serde_json::json!(pending.track));
        if let Some(ref alb) = pending.album {
            metadata.insert("release_name".to_owned(), serde_json::json!(alb));
        }
        if let Some(dur) = pending.duration {
            metadata.insert(
                "additional_info".to_owned(),
                serde_json::json!({
                    "duration_ms": dur.saturating_mul(1_000),
                    "submission_client": "MetroWin",
                }),
            );
        }
        let payload = serde_json::json!({
            "listen_type": "single",
            "payload": [{
                "listened_at": pending.timestamp,
                "track_metadata": metadata,
            }]
        });
        let resp = tokio::select! {
            () = cancel.cancelled() => return Err((ScrobbleFailureDisposition::Retry, None)),
            r = self.http
                .post(format!("{}/submit-listens", creds.api_root.trim_end_matches('/')))
                .header(AUTHORIZATION, format!("Token {}", creds.token.expose()))
                .json(&payload)
                .send() => r.map_err(|_| (ScrobbleFailureDisposition::Retry, None))?,
        };
        let status = resp.status().as_u16();
        let retry_after_ms = resp
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<i64>().ok())
            .map(|s| s.max(0).saturating_mul(1_000));
        if !(200..300).contains(&status) {
            return Err((scrobble_status_disposition(status), retry_after_ms));
        }
        let val: serde_json::Value = resp
            .json()
            .await
            .map_err(|_| (ScrobbleFailureDisposition::Permanent, None))?;
        if val["status"].as_str() != Some("ok") {
            return Err((ScrobbleFailureDisposition::Permanent, None));
        }
        Ok(())
    }
}

impl LastFmCredentials {
    fn account_matches(&self, account: &str) -> bool {
        self.username == account
    }
}

fn encode_form_body(params: &BTreeMap<String, String>, api_sig: &str) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in params {
        ser.append_pair(k, v);
    }
    ser.append_pair("api_sig", api_sig);
    ser.append_pair("format", "json");
    ser.finish()
}

fn stable_u32_hash(s: &str) -> u32 {
    let mut h = 0x811c_9dc5u32;
    for &b in s.as_bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// Safe pure-Rust RFC 1321 MD5 digest returning lowercase hex (for Last.fm `api_sig`).
pub fn md5_hex(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let (mut a0, mut b0, mut c0, mut d0) = (
        0x6745_2301u32,
        0xefcd_ab89u32,
        0x98ba_dcfeu32,
        0x1032_5476u32,
    );
    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, w) in m.iter_mut().enumerate() {
            let b = i * 4;
            *w = u32::from_le_bytes([chunk[b], chunk[b + 1], chunk[b + 2], chunk[b + 3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for (i, (&s, &k)) in S.iter().zip(K.iter()).enumerate() {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(k).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(s));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut digest = Vec::with_capacity(16);
    for w in [a0, b0, c0, d0] {
        digest.extend_from_slice(&w.to_le_bytes());
    }
    let mut out = String::with_capacity(32);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}
