use metro_core::{
    LyricsEntry, LyricsProvider, LyricsRecord, MetroDb, MetroError, MetroResult, SecretString,
    parse_lrc_entries,
};
use regex::Regex;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, OnceLock, RwLock};
use tokio_util::sync::CancellationToken;

const LRCLIB_DEFAULT_BASE_URL: &str = "https://lrclib.net/api";
const MISS_CACHE_TTL_MS: i64 = 24 * 60 * 60 * 1_000;
const LYRICS_MAX_DURATION_DELTA_SECS: f64 = 10.0;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsConfig {
    pub enabled: bool,
    pub youtube_captions_enabled: bool,
    pub prefer_video_providers: bool,
    pub prefer_word_synced: bool,
    pub provider_order_csv: String,
    pub enabled_providers_csv: String,
    pub lrclib_base_url: String,
    pub translation_enabled: bool,
    pub romanization_enabled: bool,
    pub romanize_japanese: bool,
    pub translation_target_language: String,
    pub translation_mode: String,
}

impl Default for LyricsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            youtube_captions_enabled: true,
            prefer_video_providers: false,
            prefer_word_synced: true,
            provider_order_csv: String::new(),
            enabled_providers_csv: String::new(),
            lrclib_base_url: LRCLIB_DEFAULT_BASE_URL.to_owned(),
            translation_enabled: false,
            romanization_enabled: false,
            romanize_japanese: true,
            translation_target_language: "en".to_owned(),
            translation_mode: "Literal".to_owned(),
        }
    }
}

/// Redacted AI / translation credentials (`SECRET_SETTING_KEYS`).
#[derive(Clone)]
pub struct LyricsAiCredentials {
    pub provider_id: String,
    pub base_url: String,
    pub model: String,
    pub api_key: Option<SecretString>,
    pub deepl_api_key: Option<SecretString>,
    pub keyless_free_tier: bool,
}

impl std::fmt::Debug for LyricsAiCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LyricsAiCredentials")
            .field("provider_id", &self.provider_id)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field(
                "has_api_key",
                &self.api_key.as_ref().is_some_and(|s| !s.is_empty()),
            )
            .field(
                "has_deepl_key",
                &self.deepl_api_key.as_ref().is_some_and(|s| !s.is_empty()),
            )
            .field("keyless_free_tier", &self.keyless_free_tier)
            .finish()
    }
}

impl LyricsAiCredentials {
    pub fn config_key(&self) -> String {
        format!("{}:{}:{}", self.provider_id, self.base_url, self.model)
    }

    pub fn validate(&self) -> MetroResult<()> {
        if self.provider_id.eq_ignore_ascii_case("DeepL") {
            if self
                .deepl_api_key
                .as_ref()
                .is_none_or(SecretString::is_empty)
            {
                return Err(MetroError::InvalidInput(
                    "DeepL API key is required".to_owned(),
                ));
            }
            return Ok(());
        }
        if !self.keyless_free_tier && self.api_key.as_ref().is_none_or(SecretString::is_empty) {
            return Err(MetroError::InvalidInput(format!(
                "API key is required for AI provider {}",
                self.provider_id
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LyricsLookupQuery {
    pub song_id: String,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration_secs: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedLyrics {
    pub record: LyricsRecord,
    pub entries: Vec<LyricsEntry>,
    pub from_cache: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LrcLibSearchCandidate {
    #[allow(dead_code)]
    id: i64,
    name: String,
    artist_name: String,
    #[serde(default)]
    album_name: Option<String>,
    duration: f64,
    instrumental: bool,
    #[serde(default)]
    plain_lyrics: Option<String>,
    #[serde(default)]
    synced_lyrics: Option<String>,
}

#[derive(Debug, Clone)]
struct LyricsRuntimeState {
    config: LyricsConfig,
    ai_credentials: Option<LyricsAiCredentials>,
    custom_endpoints: HashMap<LyricsProvider, String>,
}

/// Manages lyrics fetching, provider ordering, user-authored lyrics preservation,
/// miss-caching, per-song offsets, local Japanese romanization, and AI translation.
pub struct LyricsService {
    db: MetroDb,
    http: Client,
    state: Arc<RwLock<LyricsRuntimeState>>,
}

impl std::fmt::Debug for LyricsService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LyricsService").finish_non_exhaustive()
    }
}

impl LyricsService {
    pub fn new(db: MetroDb, http: Client, config: LyricsConfig) -> Self {
        Self {
            db,
            http,
            state: Arc::new(RwLock::new(LyricsRuntimeState {
                config,
                ai_credentials: None,
                custom_endpoints: HashMap::new(),
            })),
        }
    }

    pub fn config(&self) -> LyricsConfig {
        self.state.read().expect("lyrics lock").config.clone()
    }

    pub fn set_config(&self, config: LyricsConfig) {
        self.state.write().expect("lyrics lock").config = config;
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.state.write().expect("lyrics lock").config.enabled = enabled;
    }

    pub fn set_ai_credentials(&self, creds: Option<LyricsAiCredentials>) {
        self.state.write().expect("lyrics lock").ai_credentials = creds;
    }

    pub fn set_provider_endpoint(&self, provider: LyricsProvider, base_url: impl Into<String>) {
        self.state
            .write()
            .expect("lyrics lock")
            .custom_endpoints
            .insert(provider, base_url.into());
    }

    pub fn ordered_providers(&self) -> Vec<LyricsProvider> {
        let cfg = self.config();
        let order = LyricsProvider::parse_user_order_from_csv(&cfg.provider_order_csv);
        let enabled = LyricsProvider::parse_enabled_from_csv(&cfg.enabled_providers_csv);
        LyricsProvider::preferred_providers_for_fetch(
            &order,
            &enabled,
            cfg.youtube_captions_enabled,
            cfg.prefer_video_providers,
        )
    }

    async fn run_db<T, F>(&self, f: F) -> MetroResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&MetroDb) -> MetroResult<T> + Send + 'static,
    {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || f(&db))
            .await
            .map_err(|e| MetroError::Storage(format!("lyrics db task failed: {e}")))?
    }

    pub async fn get_cached(&self, song_id: &str) -> MetroResult<Option<LyricsRecord>> {
        let id = song_id.to_owned();
        self.run_db(move |db| db.get_lyrics(&id)).await
    }

    pub async fn set_offset(&self, song_id: &str, offset_ms: i32) -> MetroResult<bool> {
        let id = song_id.to_owned();
        self.run_db(move |db| db.set_lyrics_offset(&id, offset_ms))
            .await
    }

    pub async fn save_user_lyrics(
        &self,
        song_id: &str,
        lyrics: &str,
        user_lyrics_note: Option<&str>,
    ) -> MetroResult<LyricsRecord> {
        let id = song_id.to_owned();
        let body = lyrics.to_owned();
        let note = user_lyrics_note.map(ToOwned::to_owned);
        self.run_db(move |db| db.set_user_lyrics_selection(&id, &body, "User", note.as_deref()))
            .await
    }

    pub async fn clear_user_selection(&self, song_id: &str) -> MetroResult<bool> {
        let id = song_id.to_owned();
        self.run_db(move |db| db.clear_user_lyrics_selection(&id))
            .await
    }

    /// Resolves lyrics across configured providers while preserving any user-selected or
    /// legacy-protected lyrics and recording miss-cache entries cleanly.
    pub async fn fetch_or_load(
        &self,
        query: &LyricsLookupQuery,
        force_refresh: bool,
        now_ms: i64,
        cancel: &CancellationToken,
    ) -> MetroResult<Option<ResolvedLyrics>> {
        if cancel.is_cancelled() {
            return Err(MetroError::Cancelled);
        }
        let cfg = self.config();
        if !cfg.enabled {
            return Err(MetroError::Unsupported(
                "lyrics integration is disabled".to_owned(),
            ));
        }

        let lookup_key = format!(
            "{}|{}|{}|{}",
            query.title.trim().to_ascii_lowercase(),
            query.artist.trim().to_ascii_lowercase(),
            query.duration_secs.unwrap_or(-1),
            cfg.enabled_providers_csv
        );

        let existing = self.get_cached(&query.song_id).await?;
        if let Some(ref cur) = existing {
            if cur.is_user_selected || cur.is_legacy_protected {
                let mut entries = parse_lrc_entries(&cur.lyrics);
                if cfg.romanization_enabled && cfg.romanize_japanese {
                    romanize_entries_in_place(&mut entries);
                }
                return Ok(Some(ResolvedLyrics {
                    record: cur.clone(),
                    entries,
                    from_cache: true,
                }));
            }
            if !force_refresh && !cur.lyrics.trim().is_empty() {
                let mut entries = parse_lrc_entries(&cur.lyrics);
                if cfg.romanization_enabled && cfg.romanize_japanese {
                    romanize_entries_in_place(&mut entries);
                }
                return Ok(Some(ResolvedLyrics {
                    record: cur.clone(),
                    entries,
                    from_cache: true,
                }));
            }
            if !force_refresh
                && cur.miss_lookup_key.as_deref() == Some(lookup_key.as_str())
                && cur.miss_expires_at.is_some_and(|exp| exp > now_ms)
            {
                return Ok(None);
            }
        }

        let providers = self.ordered_providers();
        let endpoints = self
            .state
            .read()
            .expect("lyrics lock")
            .custom_endpoints
            .clone();

        let mut best_candidate: Option<LyricsRecord> = None;
        for provider in providers {
            if cancel.is_cancelled() {
                return Err(MetroError::Cancelled);
            }
            let fetched = match provider {
                LyricsProvider::LrcLib => {
                    let base = endpoints
                        .get(&LyricsProvider::LrcLib)
                        .unwrap_or(&cfg.lrclib_base_url);
                    self.fetch_from_lrclib(base, query, cancel).await
                }
                other => {
                    if let Some(base) = endpoints.get(&other) {
                        self.fetch_from_generic_provider(other, base, query, cancel)
                            .await
                    } else {
                        Ok(None)
                    }
                }
            };
            match fetched {
                Ok(Some(rec)) => {
                    let replace = match &best_candidate {
                        None => true,
                        Some(cur) => prefers_lyrics_candidate(
                            &rec.lyrics,
                            &cur.lyrics,
                            cfg.prefer_word_synced,
                        ),
                    };
                    if replace {
                        best_candidate = Some(rec);
                    }
                }
                Ok(None) => continue,
                Err(MetroError::Cancelled) => return Err(MetroError::Cancelled),
                Err(err) => {
                    tracing::debug!(provider = ?provider, error = %err, "lyrics provider fetch failed");
                }
            }
        }

        if let Some(candidate) = best_candidate {
            let expected = existing.as_ref().map(|e| e.lyrics.clone());
            let stored = self
                .run_db(move |db| {
                    db.cache_lyrics_if_unchanged(&candidate, expected.as_deref(), false)
                })
                .await?;
            let mut entries = parse_lrc_entries(&stored.lyrics);
            if cfg.romanization_enabled && cfg.romanize_japanese {
                romanize_entries_in_place(&mut entries);
            }
            return Ok(Some(ResolvedLyrics {
                record: stored,
                entries,
                from_cache: false,
            }));
        }

        // Persist temporary negative miss cache cleanly without clearing protected rows.
        let mut miss = existing.unwrap_or_else(|| LyricsRecord::blank(&query.song_id));
        if !miss.is_user_selected && !miss.is_legacy_protected && miss.lyrics.is_empty() {
            miss.miss_lookup_key = Some(lookup_key);
            miss.miss_expires_at = Some(now_ms.saturating_add(MISS_CACHE_TTL_MS));
            let _ = self
                .run_db(move |db| db.cache_lyrics_if_unchanged(&miss, None, false))
                .await?;
        }
        Ok(None)
    }

    async fn fetch_from_lrclib(
        &self,
        base_url: &str,
        query: &LyricsLookupQuery,
        cancel: &CancellationToken,
    ) -> MetroResult<Option<LyricsRecord>> {
        let mut url = reqwest::Url::parse(&format!("{}/search", base_url.trim_end_matches('/')))
            .map_err(|e| MetroError::InvalidInput(format!("invalid LrcLib URL: {e}")))?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("track_name", query.title.trim());
            if !query.artist.trim().is_empty() {
                pairs.append_pair("artist_name", query.artist.trim());
            }
            if let Some(ref album) = query.album
                && !album.trim().is_empty()
            {
                pairs.append_pair("album_name", album.trim());
            }
            if let Some(dur) = query.duration_secs.filter(|&d| d > 0) {
                pairs.append_pair("duration", &dur.to_string());
            }
        }
        let resp = tokio::select! {
            () = cancel.cancelled() => return Err(MetroError::Cancelled),
            r = self.http.get(url).send() => r.map_err(|e| MetroError::transport(format!("LrcLib request failed: {e}"), true))?,
        };
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            return Err(MetroError::transport(
                format!("LrcLib HTTP {status}"),
                status >= 500 || status == 429,
            ));
        }
        let candidates: Vec<LrcLibSearchCandidate> = tokio::select! {
            () = cancel.cancelled() => return Err(MetroError::Cancelled),
            r = resp.json() => r.map_err(|e| MetroError::Decode(format!("invalid LrcLib JSON: {e}")))?,
        };
        Ok(select_best_lrclib_candidate(query, &candidates))
    }

    async fn fetch_from_generic_provider(
        &self,
        provider: LyricsProvider,
        base_url: &str,
        query: &LyricsLookupQuery,
        cancel: &CancellationToken,
    ) -> MetroResult<Option<LyricsRecord>> {
        let mut url = reqwest::Url::parse(base_url.trim())
            .map_err(|e| MetroError::InvalidInput(format!("invalid provider URL: {e}")))?;
        url.query_pairs_mut()
            .append_pair("songId", &query.song_id)
            .append_pair("title", &query.title)
            .append_pair("artist", &query.artist);
        let resp = tokio::select! {
            () = cancel.cancelled() => return Err(MetroError::Cancelled),
            r = self.http.get(url).send() => r.map_err(|e| MetroError::transport(e.to_string(), true))?,
        };
        if resp.status().as_u16() == 404 {
            return Ok(None);
        }
        if !resp.status().is_success() {
            let status = resp.status().as_u16();
            return Err(MetroError::transport(
                format!("provider HTTP {status}"),
                status >= 500 || status == 429,
            ));
        }
        let val: serde_json::Value = tokio::select! {
            () = cancel.cancelled() => return Err(MetroError::Cancelled),
            r = resp.json() => r.map_err(|e| MetroError::Decode(e.to_string()))?,
        };
        let text = val
            .get("lyrics")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        Ok(text.map(|lyrics| LyricsRecord {
            lyrics: lyrics.to_owned(),
            provider: provider.canonical_name().to_owned(),
            ..LyricsRecord::blank(&query.song_id)
        }))
    }

    /// Translates lyrics via configured AI/DeepL provider and caches result cleanly against source hash.
    pub async fn translate_and_cache(
        &self,
        song_id: &str,
        cancel: &CancellationToken,
    ) -> MetroResult<Vec<String>> {
        if cancel.is_cancelled() {
            return Err(MetroError::Cancelled);
        }
        let cfg = self.config();
        if !cfg.enabled || !cfg.translation_enabled {
            return Err(MetroError::Unsupported(
                "lyrics translation integration is disabled".to_owned(),
            ));
        }
        let creds = self
            .state
            .read()
            .expect("lyrics lock")
            .ai_credentials
            .clone()
            .ok_or_else(|| {
                MetroError::InvalidInput("AI translation credentials are not configured".to_owned())
            })?;
        creds.validate()?;

        let stored = self
            .get_cached(song_id)
            .await?
            .filter(|r| !r.lyrics.trim().is_empty())
            .ok_or_else(|| MetroError::Unavailable("no cached lyrics to translate".to_owned()))?;

        let entries = parse_lrc_entries(&stored.lyrics);
        let source_lines: Vec<String> = entries.iter().map(|e| e.text.clone()).collect();
        if source_lines.is_empty() {
            return Ok(Vec::new());
        }

        let source_hash = simple_stable_hash(&stored.lyrics);
        let config_key = creds.config_key();
        if stored.translation_source_hash == source_hash
            && stored.translation_config_key == config_key
            && stored.translation_language == cfg.translation_target_language
            && stored.translation_mode == cfg.translation_mode
            && !stored.translated_lyrics.trim().is_empty()
            && let Ok(cached_lines) = serde_json::from_str::<Vec<String>>(&stored.translated_lyrics)
        {
            return Ok(cached_lines);
        }

        let translated = self
            .call_translation_provider(&creds, &cfg, &source_lines, cancel)
            .await?;
        let serialized =
            serde_json::to_string(&translated).map_err(|e| MetroError::Decode(e.to_string()))?;
        let sid = song_id.to_owned();
        let target_lang = cfg.translation_target_language.clone();
        let mode = cfg.translation_mode.clone();
        self.run_db(move |db| {
            db.update_lyrics_translation(
                &sid,
                &serialized,
                &target_lang,
                &mode,
                &source_hash,
                &config_key,
            )
        })
        .await?;
        Ok(translated)
    }

    async fn call_translation_provider(
        &self,
        creds: &LyricsAiCredentials,
        cfg: &LyricsConfig,
        lines: &[String],
        cancel: &CancellationToken,
    ) -> MetroResult<Vec<String>> {
        if creds.provider_id.eq_ignore_ascii_case("DeepL") {
            let endpoint = format!("{}/v2/translate", creds.base_url.trim_end_matches('/'));
            let key = creds
                .deepl_api_key
                .as_ref()
                .ok_or_else(|| MetroError::InvalidInput("DeepL API key missing".to_owned()))?;
            let payload = serde_json::json!({
                "text": lines,
                "target_lang": cfg.translation_target_language.to_ascii_uppercase(),
            });
            let resp = tokio::select! {
                () = cancel.cancelled() => return Err(MetroError::Cancelled),
                r = self.http
                    .post(endpoint)
                    .header("Authorization", format!("DeepL-Auth-Key {}", key.expose()))
                    .json(&payload)
                    .send() => r.map_err(|e| MetroError::transport(e.to_string(), true))?,
            };
            let status = resp.status().as_u16();
            if status == 401 || status == 403 {
                return Err(MetroError::auth_expired(format!(
                    "DeepL auth HTTP {status}"
                )));
            }
            if status == 429 {
                return Err(MetroError::rate_limited(None, "DeepL HTTP 429"));
            }
            if !resp.status().is_success() {
                return Err(MetroError::transport(
                    format!("DeepL HTTP {status}"),
                    status >= 500,
                ));
            }
            let body: serde_json::Value = resp
                .json()
                .await
                .map_err(|e| MetroError::Decode(e.to_string()))?;
            let out = body["translations"]
                .as_array()
                .ok_or_else(|| MetroError::Decode("DeepL missing translations".to_owned()))?
                .iter()
                .map(|t| t["text"].as_str().unwrap_or("").to_owned())
                .collect();
            return Ok(out);
        }

        let endpoint = format!("{}/chat/completions", creds.base_url.trim_end_matches('/'));
        let mut req = self.http.post(endpoint).json(&serde_json::json!({
            "model": creds.model,
            "messages": [
                {
                    "role": "system",
                    "content": format!(
                        "Translate lyrics lines into {} ({}) preserving line count as JSON array",
                        cfg.translation_target_language, cfg.translation_mode
                    )
                },
                {
                    "role": "user",
                    "content": serde_json::to_string(lines).unwrap_or_default()
                }
            ]
        }));
        if let Some(ref k) = creds.api_key
            && !k.is_empty()
        {
            req = req.header("Authorization", format!("Bearer {}", k.expose()));
        }
        let resp = tokio::select! {
            () = cancel.cancelled() => return Err(MetroError::Cancelled),
            r = req.send() => r.map_err(|e| MetroError::transport(e.to_string(), true))?,
        };
        let status = resp.status().as_u16();
        if status == 401 || status == 403 {
            return Err(MetroError::auth_expired(format!("AI auth HTTP {status}")));
        }
        if status == 429 {
            return Err(MetroError::rate_limited(None, "AI HTTP 429"));
        }
        if !resp.status().is_success() {
            return Err(MetroError::transport(
                format!("AI HTTP {status}"),
                status >= 500,
            ));
        }
        let body: serde_json::Value = resp
            .json()
            .await
            .map_err(|e| MetroError::Decode(e.to_string()))?;
        let content = body["choices"][0]["message"]["content"]
            .as_str()
            .ok_or_else(|| MetroError::Decode("AI response missing choices content".to_owned()))?;
        if let Ok(parsed) = serde_json::from_str::<Vec<String>>(content) {
            return Ok(parsed);
        }
        Ok(content.lines().map(ToOwned::to_owned).collect())
    }
}

fn select_best_lrclib_candidate(
    query: &LyricsLookupQuery,
    candidates: &[LrcLibSearchCandidate],
) -> Option<LyricsRecord> {
    let norm_title = normalize_token(&query.title);
    let core_title = normalize_token(&strip_feat(&query.title));
    let norm_artist = normalize_token(&query.artist);
    let norm_album = query
        .album
        .as_deref()
        .map(normalize_token)
        .unwrap_or_default();
    let known_dur = query.duration_secs.filter(|&d| d > 0).map(|d| d as f64);

    let mut matching: Vec<&LrcLibSearchCandidate> = candidates
        .iter()
        .filter(|c| {
            if c.instrumental {
                return false;
            }
            let c_title = normalize_token(&c.name);
            let c_core = normalize_token(&strip_feat(&c.name));
            let title_ok = !c_title.is_empty()
                && (c_title == norm_title || (!core_title.is_empty() && c_core == core_title));
            if !title_ok {
                return false;
            }
            let c_artist = normalize_token(&c.artist_name);
            let artist_ok = norm_artist.is_empty()
                || c_artist == norm_artist
                || c_artist.contains(&norm_artist)
                || norm_artist.contains(&c_artist);
            if !artist_ok {
                return false;
            }
            let dur_ok =
                known_dur.is_none_or(|d| (c.duration - d).abs() <= LYRICS_MAX_DURATION_DELTA_SECS);
            let has_text = c
                .synced_lyrics
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
                || c.plain_lyrics
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
            dur_ok && has_text
        })
        .collect();

    matching.sort_by(|a, b| {
        let a_exact_t = normalize_token(&a.name) == norm_title;
        let b_exact_t = normalize_token(&b.name) == norm_title;
        let a_exact_a = !norm_artist.is_empty() && normalize_token(&a.artist_name) == norm_artist;
        let b_exact_a = !norm_artist.is_empty() && normalize_token(&b.artist_name) == norm_artist;
        let a_exact_alb = !norm_album.is_empty()
            && a.album_name
                .as_deref()
                .map(normalize_token)
                .is_some_and(|n| n == norm_album);
        let b_exact_alb = !norm_album.is_empty()
            && b.album_name
                .as_deref()
                .map(normalize_token)
                .is_some_and(|n| n == norm_album);
        let a_sync = a
            .synced_lyrics
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        let b_sync = b
            .synced_lyrics
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());
        b_exact_t
            .cmp(&a_exact_t)
            .then_with(|| b_exact_a.cmp(&a_exact_a))
            .then_with(|| b_exact_alb.cmp(&a_exact_alb))
            .then_with(|| b_sync.cmp(&a_sync))
    });

    let best = matching.first()?;
    let body = best
        .synced_lyrics
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            best.plain_lyrics
                .as_deref()
                .filter(|s| !s.trim().is_empty())
        })?;
    Some(LyricsRecord {
        lyrics: body.to_owned(),
        provider: "LrcLib".to_owned(),
        ..LyricsRecord::blank(&query.song_id)
    })
}

fn prefers_lyrics_candidate(candidate: &str, current: &str, _prefer_word_synced: bool) -> bool {
    let cand_synced = parse_lrc_entries(candidate).iter().any(|e| e.time_ms > 0);
    let curr_synced = parse_lrc_entries(current).iter().any(|e| e.time_ms > 0);
    cand_synced && !curr_synced
}

fn normalize_token(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn strip_feat(raw: &str) -> String {
    static BRACKET_FEAT: OnceLock<Regex> = OnceLock::new();
    let re = BRACKET_FEAT.get_or_init(|| {
        Regex::new(r"(?i)[\(\[](?:feat\.?|ft\.?|featuring|with)\b[^\)\]]*[\)\]]")
            .expect("valid feat regex")
    });
    re.replace_all(raw, " ").trim().to_owned()
}

fn simple_stable_hash(text: &str) -> String {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in text.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Converts Japanese Hiragana/Katakana characters into Hepburn-style Romaji offline.
pub fn romanize_kana(input: &str) -> String {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len() * 2);
    let mut i = 0usize;
    while i < chars.len() {
        let ch = to_hiragana(chars[i]);
        if ch == 'っ' {
            if let Some(&next_ch) = chars.get(i + 1)
                && let Some(rom) = kana_lookup(&[to_hiragana(next_ch)])
                && let Some(c) = rom.chars().next()
                && c.is_ascii_alphabetic()
            {
                out.push(c);
            }
            i += 1;
            continue;
        }
        if ch == 'ー' {
            if let Some(last) = out.chars().last()
                && matches!(last, 'a' | 'i' | 'u' | 'e' | 'o')
            {
                out.push(last);
            }
            i += 1;
            continue;
        }
        if i + 1 < chars.len() {
            let pair = [ch, to_hiragana(chars[i + 1])];
            if let Some(digraph) = kana_lookup(&pair) {
                out.push_str(digraph);
                i += 2;
                continue;
            }
        }
        if let Some(mono) = kana_lookup(&[ch]) {
            out.push_str(mono);
        } else {
            out.push(chars[i]);
        }
        i += 1;
    }
    out
}

pub fn romanize_entries_in_place(entries: &mut [LyricsEntry]) {
    let _seen: HashSet<&str> = HashSet::new();
    for entry in entries {
        if entry
            .romanized_text
            .as_deref()
            .is_none_or(|s| s.trim().is_empty())
        {
            let rom = romanize_kana(&entry.text);
            if rom != entry.text {
                entry.romanized_text = Some(rom);
            }
        }
    }
}

fn to_hiragana(ch: char) -> char {
    let code = ch as u32;
    if (0x30A1..=0x30F6).contains(&code) {
        char::from_u32(code - 0x60).unwrap_or(ch)
    } else {
        ch
    }
}

fn kana_lookup(seq: &[char]) -> Option<&'static str> {
    match seq {
        ['き', 'ゃ'] => Some("kya"),
        ['き', 'ゅ'] => Some("kyu"),
        ['き', 'ょ'] => Some("kyo"),
        ['し', 'ゃ'] => Some("sha"),
        ['し', 'ゅ'] => Some("shu"),
        ['し', 'ょ'] => Some("sho"),
        ['ち', 'ゃ'] => Some("cha"),
        ['ち', 'ゅ'] => Some("chu"),
        ['ち', 'ょ'] => Some("cho"),
        ['に', 'ゃ'] => Some("nya"),
        ['に', 'ゅ'] => Some("nyu"),
        ['に', 'ょ'] => Some("nyo"),
        ['ひ', 'ゃ'] => Some("hya"),
        ['ひ', 'ゅ'] => Some("hyu"),
        ['ひ', 'ょ'] => Some("hyo"),
        ['み', 'ゃ'] => Some("mya"),
        ['み', 'ゅ'] => Some("myu"),
        ['み', 'ょ'] => Some("myo"),
        ['り', 'ゃ'] => Some("rya"),
        ['り', 'ゅ'] => Some("ryu"),
        ['り', 'ょ'] => Some("ryo"),
        ['あ'] => Some("a"),
        ['い'] => Some("i"),
        ['う'] => Some("u"),
        ['え'] => Some("e"),
        ['お'] => Some("o"),
        ['か'] => Some("ka"),
        ['き'] => Some("ki"),
        ['く'] => Some("ku"),
        ['け'] => Some("ke"),
        ['こ'] => Some("ko"),
        ['さ'] => Some("sa"),
        ['し'] => Some("shi"),
        ['す'] => Some("su"),
        ['せ'] => Some("se"),
        ['そ'] => Some("so"),
        ['た'] => Some("ta"),
        ['ち'] => Some("chi"),
        ['つ'] => Some("tsu"),
        ['て'] => Some("te"),
        ['と'] => Some("to"),
        ['な'] => Some("na"),
        ['に'] => Some("ni"),
        ['ぬ'] => Some("nu"),
        ['ね'] => Some("ne"),
        ['の'] => Some("no"),
        ['は'] => Some("ha"),
        ['ひ'] => Some("hi"),
        ['ふ'] => Some("fu"),
        ['へ'] => Some("he"),
        ['ほ'] => Some("ho"),
        ['ま'] => Some("ma"),
        ['み'] => Some("mi"),
        ['む'] => Some("mu"),
        ['め'] => Some("me"),
        ['も'] => Some("mo"),
        ['や'] => Some("ya"),
        ['ゆ'] => Some("yu"),
        ['よ'] => Some("yo"),
        ['ら'] => Some("ra"),
        ['り'] => Some("ri"),
        ['る'] => Some("ru"),
        ['れ'] => Some("re"),
        ['ろ'] => Some("ro"),
        ['わ'] => Some("wa"),
        ['を'] => Some("o"),
        ['ん'] => Some("n"),
        ['が'] => Some("ga"),
        ['ぎ'] => Some("gi"),
        ['ぐ'] => Some("gu"),
        ['げ'] => Some("ge"),
        ['ご'] => Some("go"),
        ['ざ'] => Some("za"),
        ['じ'] => Some("ji"),
        ['ず'] => Some("zu"),
        ['ぜ'] => Some("ze"),
        ['ぞ'] => Some("zo"),
        ['だ'] => Some("da"),
        ['ぢ'] => Some("ji"),
        ['づ'] => Some("zu"),
        ['で'] => Some("de"),
        ['ど'] => Some("do"),
        ['ば'] => Some("ba"),
        ['び'] => Some("bi"),
        ['ぶ'] => Some("bu"),
        ['べ'] => Some("be"),
        ['ぼ'] => Some("bo"),
        ['ぱ'] => Some("pa"),
        ['ぴ'] => Some("pi"),
        ['ぷ'] => Some("pu"),
        ['ぺ'] => Some("pe"),
        ['ぽ'] => Some("po"),
        _ => None,
    }
}
