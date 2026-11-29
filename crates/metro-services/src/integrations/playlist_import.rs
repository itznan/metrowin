use metro_core::{
    ArtistTiny, ImportTrackMatchRecord, MetroDb, MetroError, MetroResult, PlaylistId, PlaylistItem,
    SearchFilter, SecretString, SongItem, VideoId, parse_youtube_url,
};
use metro_yt::InnerTubeClient;
use regex::Regex;
use reqwest::Client;
use reqwest::header::USER_AGENT;
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, OnceLock};
use tokio_util::sync::CancellationToken;
use url::Url;

const DEFAULT_EMBED_TRACK_LIMIT: usize = 100;
const USER_AGENT_HEADER: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistImportConfig {
    pub enabled: bool,
    pub prefer_songs_filter: bool,
    pub embed_track_limit: usize,
}

impl Default for PlaylistImportConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            prefer_songs_filter: true,
            embed_track_limit: DEFAULT_EMBED_TRACK_LIMIT,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ImportSourceType {
    Csv,
    M3u,
    Json,
    PlainText,
    Spotify,
    AppleMusic,
    Deezer,
    Tidal,
    AmazonMusic,
    YouTube,
}

impl ImportSourceType {
    pub fn as_db_provider(self) -> &'static str {
        match self {
            Self::Csv => "CSV",
            Self::M3u => "M3U",
            Self::Json => "JSON",
            Self::PlainText => "PLAIN_TEXT",
            Self::Spotify => "SPOTIFY",
            Self::AppleMusic => "APPLE_MUSIC",
            Self::Deezer => "DEEZER",
            Self::Tidal => "TIDAL",
            Self::AmazonMusic => "AMAZON_MUSIC",
            Self::YouTube => "YOUTUBE",
        }
    }

    pub fn from_url(raw: &str) -> Option<Self> {
        let lower = raw.trim().to_ascii_lowercase();
        if lower.contains("open.spotify.com") || lower.starts_with("spotify:") {
            Some(Self::Spotify)
        } else if lower.contains("music.apple.com") {
            Some(Self::AppleMusic)
        } else if lower.contains("deezer.com") || lower.contains("deezer.page.link") {
            Some(Self::Deezer)
        } else if lower.contains("tidal.com") || lower.contains("listen.tidal.com") {
            Some(Self::Tidal)
        } else if lower.contains("music.amazon.") {
            Some(Self::AmazonMusic)
        } else if lower.contains("youtube.com")
            || lower.contains("music.youtube.com")
            || lower.contains("youtu.be")
        {
            Some(Self::YouTube)
        } else {
            None
        }
    }
}

/// Optional credentials belonging strictly to the third-party import source provider.
/// Never attached to YouTube / InnerTube catalog requests.
#[derive(Clone, Default)]
pub struct SourceProviderCredentials {
    pub provider: Option<ImportSourceType>,
    pub bearer_token: Option<SecretString>,
    pub cookie: Option<SecretString>,
}

impl fmt::Debug for SourceProviderCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SourceProviderCredentials")
            .field("provider", &self.provider)
            .field("has_bearer_token", &self.bearer_token.is_some())
            .field("has_cookie", &self.cookie.is_some())
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportedTrack {
    pub title: String,
    pub artist: String,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub duration_secs: Option<i64>,
    #[serde(default)]
    pub video_id: Option<VideoId>,
    #[serde(default)]
    pub isrc: Option<String>,
    #[serde(default)]
    pub track_key: Option<String>,
    #[serde(default)]
    pub direct_reference: Option<String>,
}

impl ImportedTrack {
    pub fn canonical_track_key(&self) -> String {
        if let Some(ref k) = self.track_key
            && !k.trim().is_empty()
        {
            return k.trim().to_owned();
        }
        format!(
            "{}::{}",
            normalize_text(&self.title),
            normalize_text(&self.artist)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedPlaylist {
    pub title: String,
    pub source: ImportSourceType,
    pub tracks: Vec<ImportedTrack>,
    #[serde(default)]
    pub cover_url: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CsvColumnMapping {
    pub title_col: Option<usize>,
    pub artist_col: Option<usize>,
    pub album_col: Option<usize>,
    pub duration_col: Option<usize>,
    pub video_id_col: Option<usize>,
    pub isrc_col: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MatchConfidence {
    None,
    Medium,
    High,
    ExactVideoId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedImportTrack {
    pub source: ImportedTrack,
    pub song: SongItem,
    pub confidence: MatchConfidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistMatchReport {
    pub playlist_title: String,
    pub source: ImportSourceType,
    pub total_tracks: usize,
    pub matched: Vec<ResolvedImportTrack>,
    pub unresolved: Vec<ImportedTrack>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistImportOutcome {
    pub playlist: PlaylistItem,
    pub imported_count: usize,
    pub unresolved: Vec<ImportedTrack>,
}

#[derive(Debug, Clone)]
pub struct PlaylistImportService {
    db: MetroDb,
    yt_client: Option<Arc<InnerTubeClient>>,
    source_http: Client,
    config: PlaylistImportConfig,
}

impl PlaylistImportService {
    pub fn new(
        db: MetroDb,
        yt_client: Option<Arc<InnerTubeClient>>,
        config: PlaylistImportConfig,
    ) -> MetroResult<Self> {
        let source_http = Client::builder()
            .redirect(Policy::limited(5))
            .cookie_store(false)
            .build()
            .map_err(|e| MetroError::Transport {
                message: format!("failed to build source import HTTP client: {e}"),
                retryable: false,
            })?;
        Ok(Self {
            db,
            yt_client,
            source_http,
            config,
        })
    }

    pub fn config(&self) -> &PlaylistImportConfig {
        &self.config
    }

    pub fn set_config(&mut self, config: PlaylistImportConfig) {
        self.config = config;
    }

    fn ensure_enabled(&self) -> MetroResult<()> {
        if !self.config.enabled {
            return Err(MetroError::InvalidInput(
                "playlist import integration is disabled".to_owned(),
            ));
        }
        Ok(())
    }

    pub fn parse_bytes(
        &self,
        bytes: &[u8],
        hint_name: Option<&str>,
    ) -> MetroResult<ParsedPlaylist> {
        self.ensure_enabled()?;
        parse_universal_playlist(bytes, hint_name)
    }

    pub async fn fetch_remote_playlist(
        &self,
        url_str: &str,
        source_creds: Option<&SourceProviderCredentials>,
        cancel: &CancellationToken,
    ) -> MetroResult<ParsedPlaylist> {
        self.ensure_enabled()?;
        if cancel.is_cancelled() {
            return Err(MetroError::Cancelled);
        }
        let url = Url::parse(url_str.trim())
            .map_err(|e| MetroError::InvalidInput(format!("invalid playlist URL: {e}")))?;
        if !matches!(url.scheme(), "https" | "http") {
            return Err(MetroError::InvalidInput(
                "playlist URL must use HTTP(S)".to_owned(),
            ));
        }
        let source = ImportSourceType::from_url(url.as_str()).unwrap_or(ImportSourceType::Json);
        let mut req = self
            .source_http
            .get(url.as_str())
            .header(USER_AGENT, USER_AGENT_HEADER);

        // Enforce strict isolation: only send source provider credentials if they match the target source
        // (or source URL), and never forward InnerTube/YouTube credentials to third-party providers.
        if let Some(creds) = source_creds
            && (creds.provider.is_none() || creds.provider == Some(source))
        {
            if let Some(ref token) = creds.bearer_token {
                req = req.header("Authorization", format!("Bearer {}", token.expose()));
            }
            if let Some(ref cookie) = creds.cookie {
                req = req.header("Cookie", cookie.expose());
            }
        }

        let resp = tokio::select! {
            () = cancel.cancelled() => return Err(MetroError::Cancelled),
            res = req.send() => res.map_err(|e| MetroError::transport(format!("playlist fetch failed: {e}"), true))?,
        };
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| MetroError::transport(format!("playlist read failed: {e}"), true))?;
        if !status.is_success() {
            return Err(match status.as_u16() {
                401 | 403 => MetroError::auth_expired(format!(
                    "source provider rejected request (HTTP {status})"
                )),
                429 => MetroError::rate_limited(None, "source provider rate limited (HTTP 429)"),
                _ => MetroError::transport(
                    format!("source provider HTTP {status}"),
                    status.as_u16() >= 500,
                ),
            });
        }
        let detected_from_body = detect_source_from_payload(&body);
        let effective_source = if matches!(source, ImportSourceType::Json) {
            detected_from_body.unwrap_or(source)
        } else {
            source
        };
        self.parse_provider_payload(effective_source, &body, Some(url.as_str()))
    }

    pub fn parse_provider_payload(
        &self,
        source: ImportSourceType,
        payload: &str,
        fallback_url: Option<&str>,
    ) -> MetroResult<ParsedPlaylist> {
        self.ensure_enabled()?;
        match source {
            ImportSourceType::Spotify => parse_spotify_html_or_json(payload, fallback_url),
            ImportSourceType::Deezer => parse_deezer_json(payload),
            ImportSourceType::AppleMusic => parse_apple_music_html_or_json(payload),
            ImportSourceType::Tidal => {
                parse_tidal_html_or_json(payload, self.config.embed_track_limit)
            }
            ImportSourceType::AmazonMusic => parse_amazon_music_json_or_html(payload),
            ImportSourceType::Csv
            | ImportSourceType::M3u
            | ImportSourceType::Json
            | ImportSourceType::PlainText
            | ImportSourceType::YouTube => {
                parse_universal_playlist(payload.as_bytes(), fallback_url)
            }
        }
    }

    /// Resolves source tracks against the catalog without leaking source-provider auth to YouTube.
    /// Returns explicit match confidences and any unresolved source tracks instead of dropping them silently.
    pub async fn match_tracks(
        &self,
        parsed: &ParsedPlaylist,
        target_playlist_id: Option<&PlaylistId>,
        local_candidates: &[SongItem],
        cancel: &CancellationToken,
    ) -> MetroResult<PlaylistMatchReport> {
        self.ensure_enabled()?;
        let mut cached_by_key: HashMap<String, VideoId> = HashMap::new();
        if let Some(pid) = target_playlist_id {
            let pid_owned = pid.clone();
            let provider = parsed.source.as_db_provider().to_owned();
            let db = self.db.clone();
            let rows = tokio::task::spawn_blocking(move || {
                db.list_import_track_matches(&pid_owned, &provider)
            })
            .await
            .map_err(|e| MetroError::Storage(format!("join match cache failed: {e}")))??;
            for r in rows {
                cached_by_key.insert(r.track_key, r.song_id);
            }
        }

        let mut matched = Vec::new();
        let mut unresolved = Vec::new();
        let mut new_cache_rows = Vec::new();

        for track in &parsed.tracks {
            if cancel.is_cancelled() {
                return Err(MetroError::Cancelled);
            }
            if let Some(resolved) = self
                .resolve_single_track(
                    track,
                    target_playlist_id,
                    &cached_by_key,
                    local_candidates,
                    cancel,
                )
                .await?
            {
                if let Some(pid) = target_playlist_id {
                    new_cache_rows.push(ImportTrackMatchRecord {
                        playlist_id: pid.clone(),
                        provider: parsed.source.as_db_provider().to_owned(),
                        track_key: track.canonical_track_key(),
                        song_id: resolved.song.id.clone(),
                    });
                }
                matched.push(resolved);
            } else {
                unresolved.push(track.clone());
            }
        }

        if !new_cache_rows.is_empty() {
            let db = self.db.clone();
            tokio::task::spawn_blocking(move || db.upsert_import_track_matches(&new_cache_rows))
                .await
                .map_err(|e| MetroError::Storage(format!("join match upsert failed: {e}")))??;
        }

        Ok(PlaylistMatchReport {
            playlist_title: parsed.title.clone(),
            source: parsed.source,
            total_tracks: parsed.tracks.len(),
            matched,
            unresolved,
        })
    }

    /// Creates a local playlist, appends matched songs, and persists source-track match cache rows.
    pub async fn import_to_local_playlist(
        &self,
        report: &PlaylistMatchReport,
        cover_url: Option<String>,
    ) -> MetroResult<PlaylistImportOutcome> {
        self.ensure_enabled()?;
        if report.matched.is_empty() {
            return Err(MetroError::InvalidInput(
                "cannot create playlist with zero resolved tracks".to_owned(),
            ));
        }
        let title = report.playlist_title.clone();
        let songs: Vec<SongItem> = report.matched.iter().map(|m| m.song.clone()).collect();
        let provider = report.source.as_db_provider().to_owned();
        let keys: Vec<(String, VideoId)> = report
            .matched
            .iter()
            .map(|m| (m.source.canonical_track_key(), m.song.id.clone()))
            .collect();
        let unresolved = report.unresolved.clone();
        let db = self.db.clone();

        let playlist = tokio::task::spawn_blocking(move || -> MetroResult<PlaylistItem> {
            let pid = PlaylistId::new(format!(
                "LP-{}-{}",
                metro_core::fs_util::now_epoch_ms(),
                metro_core::CorrelationId::next().as_u64()
            ))?;
            db.create_local_playlist(&pid, &title, cover_url.as_deref())?;
            let pairs: Vec<(SongItem, Option<metro_core::PlaylistOccurrenceId>)> =
                songs.into_iter().map(|s| (s, None)).collect();
            db.append_playlist_songs(&pid, &pairs)?;
            let records: Vec<ImportTrackMatchRecord> = keys
                .into_iter()
                .map(|(track_key, song_id)| ImportTrackMatchRecord {
                    playlist_id: pid.clone(),
                    provider: provider.clone(),
                    track_key,
                    song_id,
                })
                .collect();
            db.upsert_import_track_matches(&records)?;
            let mut created = db
                .get_playlist(&pid)?
                .ok_or_else(|| MetroError::Storage("created local playlist missing".to_owned()))?;
            created.song_count = Some(pairs.len().to_string());
            Ok(created)
        })
        .await
        .map_err(|e| MetroError::Storage(format!("join local import failed: {e}")))??;

        Ok(PlaylistImportOutcome {
            playlist,
            imported_count: report.matched.len(),
            unresolved,
        })
    }

    async fn resolve_single_track(
        &self,
        track: &ImportedTrack,
        _pid: Option<&PlaylistId>,
        cached_by_key: &HashMap<String, VideoId>,
        local_candidates: &[SongItem],
        cancel: &CancellationToken,
    ) -> MetroResult<Option<ResolvedImportTrack>> {
        // 1. Persisted match cache hit in local DB
        if let Some(cached_id) = cached_by_key.get(&track.canonical_track_key()) {
            let cid = cached_id.clone();
            let db = self.db.clone();
            if let Ok(Some(song)) = tokio::task::spawn_blocking(move || db.get_song(&cid))
                .await
                .map_err(|e| MetroError::Storage(format!("join cached song failed: {e}")))?
            {
                return Ok(Some(ResolvedImportTrack {
                    source: track.clone(),
                    song,
                    confidence: MatchConfidence::High,
                }));
            }
        }

        // 2. Direct VideoId reference
        if let Some(ref vid) = track.video_id {
            if let Some(local) = local_candidates.iter().find(|s| &s.id == vid) {
                return Ok(Some(ResolvedImportTrack {
                    source: track.clone(),
                    song: local.clone(),
                    confidence: MatchConfidence::ExactVideoId,
                }));
            }
            if !track.title.trim().is_empty() {
                return Ok(Some(ResolvedImportTrack {
                    source: track.clone(),
                    song: SongItem {
                        id: vid.clone(),
                        title: track.title.clone(),
                        thumbnail: None,
                        artists: if track.artist.trim().is_empty() {
                            vec![]
                        } else {
                            vec![ArtistTiny {
                                id: None,
                                name: track.artist.clone(),
                                thumbnail: None,
                            }]
                        },
                        album: None,
                        duration_secs: track.duration_secs,
                        is_explicit: false,
                        explicitness: None,
                        endpoint_params: None,
                        library_add_token: None,
                        library_remove_token: None,
                        music_video_type: None,
                        is_uploaded: false,
                        is_local: false,
                        upload_entity_id: None,
                        occurrence: Default::default(),
                        podcast_id: None,
                        year: None,
                        track_number: None,
                        total_track_count: None,
                        genre: None,
                        queue_source_title: None,
                        play_count_text: None,
                        is_new: false,
                        overrides: Default::default(),
                        original_queue_item_id: None,
                        library_added_at: None,
                        library_updated_at: None,
                        resume: Default::default(),
                        is_unavailable: false,
                        downloaded_at: None,
                    },
                    confidence: MatchConfidence::ExactVideoId,
                }));
            }
        }

        // 3. Score injected candidates first, then remote YouTube Music catalog search
        let mut pool: Vec<SongItem> = local_candidates.to_vec();
        if let Some(ref yt) = self.yt_client {
            let query = build_catalog_query(track);
            if !query.is_empty() {
                let filter = if self.config.prefer_songs_filter {
                    SearchFilter::Song
                } else {
                    SearchFilter::Video
                };
                if let Ok(page) = yt
                    .search_filtered(&query, filter, None, false, cancel)
                    .await
                {
                    for item in page.items {
                        if let metro_core::MediaItem::Song(song) = item {
                            pool.push(*song);
                        }
                    }
                }
            }
        }

        let mut best: Option<(SongItem, MatchConfidence, i32)> = None;
        for cand in pool {
            let (conf, score) = score_candidate(track, &cand);
            if conf == MatchConfidence::None {
                continue;
            }
            if best.as_ref().is_none_or(|(_, _, s)| score > *s) {
                best = Some((cand, conf, score));
            }
        }

        Ok(best.map(|(song, confidence, _)| ResolvedImportTrack {
            source: track.clone(),
            song,
            confidence,
        }))
    }
}

fn build_catalog_query(track: &ImportedTrack) -> String {
    let title = track.title.trim();
    let artist = track.artist.trim();
    if title.is_empty() && artist.is_empty() {
        track.isrc.as_deref().unwrap_or("").trim().to_owned()
    } else if artist.is_empty() {
        title.to_owned()
    } else {
        format!("{artist} - {title}")
    }
}

fn score_candidate(track: &ImportedTrack, cand: &SongItem) -> (MatchConfidence, i32) {
    let target_title = normalize_text(&track.title);
    let cand_title = normalize_text(&cand.title);
    if target_title.is_empty() || cand_title.is_empty() {
        return (MatchConfidence::None, 0);
    }

    let mut score = 0i32;
    let exact_title = target_title == cand_title;
    let partial_title = cand_title.contains(&target_title) || target_title.contains(&cand_title);
    if exact_title {
        score += 50;
    } else if partial_title {
        score += 30;
    } else {
        let overlap = token_overlap(&target_title, &cand_title);
        if overlap < 0.5 {
            return (MatchConfidence::None, 0);
        }
        score += 20;
    }

    let target_artist = normalize_text(&track.artist);
    let cand_artists = normalize_text(
        &cand
            .artists
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(" "),
    );
    let mut artist_matched = true;
    if !target_artist.is_empty() {
        if !cand_artists.is_empty() {
            if cand_artists == target_artist
                || cand_artists.contains(&target_artist)
                || target_artist.contains(&cand_artists)
            {
                score += 40;
            } else if token_overlap(&target_artist, &cand_artists) >= 0.5 {
                score += 25;
            } else {
                artist_matched = false;
                score -= 25;
            }
        } else {
            artist_matched = false;
        }
    }

    if let (Some(td), Some(cd)) = (track.duration_secs, cand.duration_secs) {
        let diff = (td - cd).abs();
        if diff <= 5 {
            score += 10;
        } else if diff > 30 {
            score -= 30;
        }
    }

    if score >= 80 && exact_title && artist_matched {
        (MatchConfidence::High, score)
    } else if score >= 45 && (partial_title || artist_matched) {
        (MatchConfidence::Medium, score)
    } else {
        (MatchConfidence::None, score)
    }
}

fn token_overlap(a: &str, b: &str) -> f32 {
    let set_a: HashSet<&str> = a.split_whitespace().collect();
    let set_b: HashSet<&str> = b.split_whitespace().collect();
    if set_a.is_empty() || set_b.is_empty() {
        return 0.0;
    }
    let common = set_a.intersection(&set_b).count();
    common as f32 / set_a.len().max(set_b.len()) as f32
}

fn normalize_text(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Decodes UTF-8 or UTF-16 (LE/BE with BOM) text payloads safely without replacement corruption.
pub fn decode_text_bytes(bytes: &[u8]) -> MetroResult<String> {
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8(bytes[3..].to_vec())
            .map_err(|e| MetroError::Decode(format!("invalid UTF-8 playlist text: {e}")));
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        let rest = &bytes[2..];
        if !rest.len().is_multiple_of(2) {
            return Err(MetroError::Decode(
                "odd byte length in UTF-16LE payload".to_owned(),
            ));
        }
        let u16s: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes(*c))
            .collect();
        return String::from_utf16(&u16s)
            .map_err(|e| MetroError::Decode(format!("invalid UTF-16LE text: {e}")));
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        let rest = &bytes[2..];
        if !rest.len().is_multiple_of(2) {
            return Err(MetroError::Decode(
                "odd byte length in UTF-16BE payload".to_owned(),
            ));
        }
        let u16s: Vec<u16> = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_be_bytes(*c))
            .collect();
        return String::from_utf16(&u16s)
            .map_err(|e| MetroError::Decode(format!("invalid UTF-16BE text: {e}")));
    }
    String::from_utf8(bytes.to_vec())
        .map_err(|e| MetroError::Decode(format!("invalid UTF-8 playlist text: {e}")))
}

fn detect_source_from_payload(payload: &str) -> Option<ImportSourceType> {
    if payload.contains("window.tidalMediaSessionMetadata") {
        Some(ImportSourceType::Tidal)
    } else if payload.contains("serialized-server-data") {
        Some(ImportSourceType::AppleMusic)
    } else if payload.contains("__NEXT_DATA__") {
        Some(ImportSourceType::Spotify)
    } else {
        None
    }
}

pub fn parse_universal_playlist(
    bytes: &[u8],
    hint_name: Option<&str>,
) -> MetroResult<ParsedPlaylist> {
    let text = decode_text_bytes(bytes)?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(MetroError::InvalidInput(
            "playlist input is empty".to_owned(),
        ));
    }
    let default_title = hint_name
        .and_then(|n| n.rsplit(['/', '\\']).next())
        .map(|n| n.split('.').next().unwrap_or(n).trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Imported Playlist".to_owned());

    match detect_source_from_payload(trimmed) {
        Some(ImportSourceType::Tidal) => {
            return parse_tidal_html_or_json(trimmed, DEFAULT_EMBED_TRACK_LIMIT);
        }
        Some(ImportSourceType::AppleMusic) => return parse_apple_music_html_or_json(trimmed),
        Some(ImportSourceType::Spotify) => {
            return parse_spotify_html_or_json(trimmed, hint_name);
        }
        _ => {}
    }

    if (trimmed.starts_with('{') || trimmed.starts_with('['))
        && let Ok(parsed) = parse_json_playlist(trimmed, &default_title)
    {
        return Ok(parsed);
    }
    if trimmed.starts_with("#EXTM3U")
        || trimmed
            .lines()
            .any(|l| l.starts_with("#EXTINF:") || l.starts_with("#METROLIST:"))
    {
        return parse_m3u_playlist(trimmed, &default_title);
    }

    if let Ok(csv_parsed) = parse_csv_playlist(trimmed, &default_title, None)
        && !csv_parsed.tracks.is_empty()
    {
        return Ok(csv_parsed);
    }

    parse_plain_text_playlist(trimmed, &default_title)
}

pub fn parse_json_playlist(text: &str, default_title: &str) -> MetroResult<ParsedPlaylist> {
    let val: Value = serde_json::from_str(text)
        .map_err(|e| MetroError::Decode(format!("invalid playlist JSON: {e}")))?;
    let (title, arr) = match &val {
        Value::Array(items) => (default_title.to_owned(), items.as_slice()),
        Value::Object(obj) => {
            let title = obj
                .get("title")
                .or_else(|| obj.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(default_title)
                .to_owned();
            let items = obj
                .get("tracks")
                .or_else(|| obj.get("items"))
                .or_else(|| obj.get("songs"))
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    MetroError::InvalidInput("JSON playlist has no tracks array".to_owned())
                })?;
            (title, items.as_slice())
        }
        _ => {
            return Err(MetroError::InvalidInput(
                "unsupported JSON playlist root".to_owned(),
            ));
        }
    };

    let mut tracks = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let title_str = obj
            .get("title")
            .or_else(|| obj.get("name"))
            .or_else(|| obj.get("track"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let artist_str = obj
            .get("artist")
            .or_else(|| obj.get("artists"))
            .map(|v| match v {
                Value::String(s) => s.clone(),
                Value::Array(arr) => arr
                    .iter()
                    .filter_map(|e| e.as_str().or_else(|| e.get("name").and_then(Value::as_str)))
                    .collect::<Vec<_>>()
                    .join(", "),
                _ => String::new(),
            })
            .unwrap_or_default();
        let video_id = obj
            .get("videoId")
            .or_else(|| obj.get("video_id"))
            .or_else(|| obj.get("id"))
            .and_then(Value::as_str)
            .and_then(|s| VideoId::new(s.trim()).ok());
        if title_str.is_empty() && video_id.is_none() {
            continue;
        }
        let duration_secs = obj
            .get("durationSecs")
            .or_else(|| obj.get("duration"))
            .and_then(Value::as_i64);
        tracks.push(ImportedTrack {
            title: title_str.to_owned(),
            artist: artist_str.trim().to_owned(),
            album: obj
                .get("album")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_owned()),
            duration_secs,
            video_id,
            isrc: obj
                .get("isrc")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_owned()),
            track_key: None,
            direct_reference: None,
        });
    }
    if tracks.is_empty() {
        return Err(MetroError::InvalidInput(
            "no recognizable tracks in JSON playlist".to_owned(),
        ));
    }
    Ok(ParsedPlaylist {
        title,
        source: ImportSourceType::Json,
        tracks,
        cover_url: None,
    })
}

pub fn parse_m3u_playlist(text: &str, default_title: &str) -> MetroResult<ParsedPlaylist> {
    let mut playlist_title = default_title.to_owned();
    let mut tracks = Vec::new();
    let mut pending_title: Option<String> = None;
    let mut pending_artist: Option<String> = None;
    let mut pending_duration: Option<i64> = None;
    let mut next_title_only = false;
    let mut next_artist_len: Option<usize> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(pl_name) = line.strip_prefix("#PLAYLIST:") {
            let trimmed = pl_name.trim();
            if !trimmed.is_empty() {
                playlist_title = trimmed.to_owned();
            }
            continue;
        }
        if line == "#METROLIST:TITLE-ONLY" {
            next_title_only = true;
            continue;
        }
        if let Some(len_str) = line.strip_prefix("#METROLIST:ARTIST-LENGTH:") {
            next_artist_len = len_str.trim().parse::<usize>().ok();
            continue;
        }
        if let Some(ext) = line.strip_prefix("#EXTINF:") {
            let (dur_part, label_part) = ext.split_once(',').unwrap_or((ext, ""));
            pending_duration = dur_part.trim().parse::<i64>().ok().filter(|&d| d > 0);
            let label = label_part.trim();
            if next_title_only {
                pending_title = Some(label.to_owned());
                pending_artist = Some(String::new());
            } else if let Some(alen) = next_artist_len
                && label.chars().count() > alen + 3
            {
                let artist: String = label.chars().take(alen).collect();
                let rest: String = label.chars().skip(alen).collect();
                let title = rest
                    .strip_prefix(" - ")
                    .or_else(|| rest.strip_prefix(" – "))
                    .or_else(|| rest.strip_prefix(" — "))
                    .unwrap_or_else(|| rest.trim_start_matches([' ', '-', '–']))
                    .trim()
                    .to_owned();
                pending_artist = Some(artist.trim().to_owned());
                pending_title = Some(title);
            } else if let Some((a, t)) = split_artist_title(label) {
                pending_artist = Some(a);
                pending_title = Some(t);
            } else {
                pending_title = Some(label.to_owned());
                pending_artist = Some(String::new());
            }
            next_title_only = false;
            next_artist_len = None;
            continue;
        }
        if line.starts_with('#') {
            continue;
        }

        let video_id = match parse_youtube_url(line) {
            Some(metro_core::ParsedYouTubeUrl::Video(id)) => Some(id),
            _ => None,
        };
        let title = pending_title.take().unwrap_or_else(|| {
            if video_id.is_some() {
                String::new()
            } else {
                line.to_owned()
            }
        });
        let artist = pending_artist.take().unwrap_or_default();
        let duration_secs = pending_duration.take();
        if !title.is_empty() || video_id.is_some() {
            tracks.push(ImportedTrack {
                title,
                artist,
                album: None,
                duration_secs,
                video_id,
                isrc: None,
                track_key: None,
                direct_reference: if !line.starts_with("http") && !line.is_empty() {
                    Some(line.to_owned())
                } else {
                    None
                },
            });
        }
    }

    if tracks.is_empty() {
        return Err(MetroError::InvalidInput(
            "M3U playlist contains no tracks".to_owned(),
        ));
    }
    Ok(ParsedPlaylist {
        title: playlist_title,
        source: ImportSourceType::M3u,
        tracks,
        cover_url: None,
    })
}

pub fn parse_csv_playlist(
    text: &str,
    default_title: &str,
    explicit_mapping: Option<CsvColumnMapping>,
) -> MetroResult<ParsedPlaylist> {
    let mut lines: Vec<&str> = text.lines().collect();
    let mut explicit_sep: Option<char> = None;
    if let Some(first) = lines.first()
        && let Some(sep_val) = first.trim().strip_prefix("sep=")
        && let Some(c) = sep_val.chars().next()
    {
        explicit_sep = Some(c);
        lines.remove(0);
    }
    let body = lines.join("\n");
    let delimiter = explicit_sep.unwrap_or_else(|| detect_csv_delimiter(&body));
    let rows = parse_csv_rows(&body, delimiter);
    if rows.is_empty() {
        return Err(MetroError::InvalidInput("CSV input has no rows".to_owned()));
    }
    let has_header = looks_like_header(&rows[0]);
    let mapping = explicit_mapping.unwrap_or_else(|| guess_csv_mapping(&rows));
    let start_idx = usize::from(has_header);

    let mut tracks = Vec::new();
    for row in rows.iter().skip(start_idx) {
        if row.iter().all(|c| c.trim().is_empty()) {
            continue;
        }
        let raw_title = mapping
            .title_col
            .and_then(|i| row.get(i))
            .map(|s| s.trim())
            .unwrap_or("");
        let raw_artist = mapping
            .artist_col
            .and_then(|i| row.get(i))
            .map(|s| s.trim())
            .unwrap_or("");
        let video_id = mapping.video_id_col.and_then(|i| row.get(i)).and_then(|s| {
            VideoId::new(s.trim())
                .ok()
                .or_else(|| match parse_youtube_url(s.trim()) {
                    Some(metro_core::ParsedYouTubeUrl::Video(id)) => Some(id),
                    _ => None,
                })
        });

        let (title, artist) =
            if raw_artist.is_empty() && raw_title.contains(" - ") && mapping.artist_col.is_none() {
                split_artist_title(raw_title)
                    .map(|(a, t)| (t, a))
                    .unwrap_or_else(|| (raw_title.to_owned(), String::new()))
            } else {
                (raw_title.to_owned(), raw_artist.to_owned())
            };

        if title.is_empty() && video_id.is_none() {
            continue;
        }
        tracks.push(ImportedTrack {
            title,
            artist,
            album: mapping
                .album_col
                .and_then(|i| row.get(i))
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            duration_secs: mapping
                .duration_col
                .and_then(|i| row.get(i))
                .and_then(|s| parse_duration_secs(s)),
            video_id,
            isrc: mapping
                .isrc_col
                .and_then(|i| row.get(i))
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty()),
            track_key: None,
            direct_reference: None,
        });
    }

    if tracks.is_empty() {
        return Err(MetroError::InvalidInput(
            "no tracks parsed from CSV".to_owned(),
        ));
    }
    Ok(ParsedPlaylist {
        title: default_title.to_owned(),
        source: ImportSourceType::Csv,
        tracks,
        cover_url: None,
    })
}

pub fn guess_csv_mapping(rows: &[Vec<String>]) -> CsvColumnMapping {
    let mut map = CsvColumnMapping::default();
    let Some(header) = rows.first() else {
        return map;
    };
    if looks_like_header(header) {
        for (i, col) in header.iter().enumerate() {
            let h = col.trim().to_ascii_lowercase();
            if map.video_id_col.is_none()
                && (h == "videoid"
                    || h == "video_id"
                    || h == "youtube_id"
                    || h == "url"
                    || h == "link")
            {
                map.video_id_col = Some(i);
            } else if map.title_col.is_none()
                && (h.contains("title")
                    || h == "track"
                    || h == "track name"
                    || h == "song"
                    || h == "name")
            {
                map.title_col = Some(i);
            } else if map.artist_col.is_none() && h.contains("artist") {
                map.artist_col = Some(i);
            } else if map.album_col.is_none() && h.contains("album") {
                map.album_col = Some(i);
            } else if map.duration_col.is_none()
                && (h.contains("duration") || h == "length" || h == "time")
            {
                map.duration_col = Some(i);
            } else if map.isrc_col.is_none() && h == "isrc" {
                map.isrc_col = Some(i);
            }
        }
    } else {
        let width = header.len();
        if width == 1 {
            map.title_col = Some(0);
        } else if width >= 2 {
            map.title_col = Some(0);
            map.artist_col = Some(1);
            if width >= 3 {
                if header.get(2).and_then(|s| parse_duration_secs(s)).is_some() {
                    map.duration_col = Some(2);
                } else {
                    map.album_col = Some(2);
                }
            }
        }
    }
    if map.title_col.is_none() {
        map.title_col = Some(0);
    }
    map
}

fn looks_like_header(row: &[String]) -> bool {
    row.iter().any(|c| {
        let l = c.trim().to_ascii_lowercase();
        matches!(
            l.as_str(),
            "title"
                | "track"
                | "track name"
                | "song"
                | "artist"
                | "artist name(s)"
                | "artists"
                | "album"
                | "duration"
                | "videoid"
                | "video_id"
                | "isrc"
        )
    })
}

fn detect_csv_delimiter(body: &str) -> char {
    let first = body.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let candidates = ['\t', ';', '|', ','];
    candidates
        .into_iter()
        .max_by_key(|&d| first.matches(d).count())
        .filter(|&d| first.contains(d))
        .unwrap_or(',')
}

fn parse_csv_rows(text: &str, delimiter: char) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut cell = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();

    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cell.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cell.push(c);
            }
        } else if c == '"' && cell.trim().is_empty() {
            cell.clear();
            in_quotes = true;
        } else if c == delimiter {
            row.push(cell.trim().to_owned());
            cell.clear();
        } else if c == '\n' {
            row.push(cell.trim_end_matches('\r').trim().to_owned());
            if !row.iter().all(String::is_empty) {
                rows.push(row);
            }
            row = Vec::new();
            cell.clear();
        } else if c != '\r' {
            cell.push(c);
        }
    }
    if !cell.is_empty() || !row.is_empty() {
        row.push(cell.trim().to_owned());
        if !row.iter().all(String::is_empty) {
            rows.push(row);
        }
    }
    rows
}

fn parse_plain_text_playlist(text: &str, default_title: &str) -> MetroResult<ParsedPlaylist> {
    let mut tracks = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cleaned = trimmed
            .trim_start_matches(|c: char| {
                c.is_ascii_digit() || matches!(c, '.' | ')' | '-' | '*' | ' ')
            })
            .trim();
        let entry = if cleaned.is_empty() { trimmed } else { cleaned };
        if let Some((artist, title)) = split_artist_title(entry) {
            tracks.push(ImportedTrack {
                title,
                artist,
                album: None,
                duration_secs: None,
                video_id: None,
                isrc: None,
                track_key: None,
                direct_reference: None,
            });
        } else {
            tracks.push(ImportedTrack {
                title: entry.to_owned(),
                artist: String::new(),
                album: None,
                duration_secs: None,
                video_id: None,
                isrc: None,
                track_key: None,
                direct_reference: None,
            });
        }
    }
    if tracks.is_empty() {
        return Err(MetroError::InvalidInput(
            "no tracks recognized in plain text".to_owned(),
        ));
    }
    Ok(ParsedPlaylist {
        title: default_title.to_owned(),
        source: ImportSourceType::PlainText,
        tracks,
        cover_url: None,
    })
}

fn split_artist_title(raw: &str) -> Option<(String, String)> {
    for sep in [" - ", " – ", " — "] {
        if let Some((left, right)) = raw.split_once(sep) {
            let l = left.trim();
            let r = right.trim();
            if !l.is_empty() && !r.is_empty() {
                return Some((l.to_owned(), r.to_owned()));
            }
        }
    }
    None
}

fn parse_duration_secs(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains(':') {
        let parts: Vec<i64> = trimmed
            .split(':')
            .map(|p| p.trim().parse::<i64>().ok())
            .collect::<Option<Vec<_>>>()?;
        return match parts.as_slice() {
            [m, s] => Some(m * 60 + s),
            [h, m, s] => Some(h * 3600 + m * 60 + s),
            _ => None,
        };
    }
    let val = trimmed.parse::<i64>().ok()?;
    if val > 10_000 {
        Some(val / 1_000)
    } else if val > 0 {
        Some(val)
    } else {
        None
    }
}

pub fn parse_spotify_html_or_json(
    payload: &str,
    _fallback_url: Option<&str>,
) -> MetroResult<ParsedPlaylist> {
    let json_text = extract_script_json_by_id(payload, "__NEXT_DATA__")
        .unwrap_or_else(|| payload.trim().to_owned());
    let val: Value = serde_json::from_str(&json_text)
        .map_err(|e| MetroError::Decode(format!("invalid Spotify payload: {e}")))?;

    let entity = val
        .pointer("/props/pageProps/state/data/entity")
        .unwrap_or(&val);
    let title = entity
        .get("name")
        .or_else(|| entity.get("title"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Spotify Playlist")
        .to_owned();

    let mut tracks = Vec::new();
    if let Some(list) = entity.get("trackList").and_then(Value::as_array) {
        for item in list {
            let Some(t_title) = item.get("title").and_then(Value::as_str).map(str::trim) else {
                continue;
            };
            if t_title.is_empty() {
                continue;
            }
            let artist = item
                .get("subtitle")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let duration_secs = item
                .get("duration")
                .and_then(Value::as_i64)
                .map(|ms| if ms > 10_000 { ms / 1_000 } else { ms });
            tracks.push(ImportedTrack {
                title: t_title.to_owned(),
                artist,
                album: None,
                duration_secs,
                video_id: None,
                isrc: None,
                track_key: item.get("uri").and_then(Value::as_str).map(str::to_owned),
                direct_reference: None,
            });
        }
    } else if let Some(items) = entity.pointer("/tracks/items").and_then(Value::as_array) {
        for entry in items {
            let t = entry.get("track").unwrap_or(entry);
            let Some(t_title) = t.get("name").and_then(Value::as_str).map(str::trim) else {
                continue;
            };
            let artists = t
                .get("artists")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.get("name").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            let album = t
                .pointer("/album/name")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let duration_secs = t
                .get("duration_ms")
                .and_then(Value::as_i64)
                .map(|ms| ms / 1_000);
            let isrc = t
                .pointer("/external_ids/isrc")
                .and_then(Value::as_str)
                .map(str::to_owned);
            tracks.push(ImportedTrack {
                title: t_title.to_owned(),
                artist: artists,
                album,
                duration_secs,
                video_id: None,
                isrc,
                track_key: t.get("id").and_then(Value::as_str).map(str::to_owned),
                direct_reference: None,
            });
        }
    }

    if tracks.is_empty() {
        return Err(MetroError::InvalidInput(
            "no Spotify tracks recognized".to_owned(),
        ));
    }
    Ok(ParsedPlaylist {
        title,
        source: ImportSourceType::Spotify,
        tracks,
        cover_url: None,
    })
}

pub fn parse_deezer_json(payload: &str) -> MetroResult<ParsedPlaylist> {
    let val: Value = serde_json::from_str(payload.trim())
        .map_err(|e| MetroError::Decode(format!("invalid Deezer JSON: {e}")))?;
    let title = val
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Deezer Playlist")
        .to_owned();
    let mut tracks = Vec::new();
    let list_opt = val.pointer("/tracks/data").and_then(Value::as_array);
    if let Some(list) = list_opt {
        for item in list {
            let Some(t_title) = item.get("title").and_then(Value::as_str).map(str::trim) else {
                continue;
            };
            let artist = item
                .pointer("/artist/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            tracks.push(ImportedTrack {
                title: t_title.to_owned(),
                artist,
                album: item
                    .pointer("/album/title")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                duration_secs: item.get("duration").and_then(Value::as_i64),
                video_id: None,
                isrc: item.get("isrc").and_then(Value::as_str).map(str::to_owned),
                track_key: item.get("id").and_then(|v| {
                    v.as_i64()
                        .map(|n| n.to_string())
                        .or_else(|| v.as_str().map(str::to_owned))
                }),
                direct_reference: None,
            });
        }
    } else if let Some(t_title) = val.get("title").and_then(Value::as_str)
        && let Some(artist) = val.pointer("/artist/name").and_then(Value::as_str)
    {
        tracks.push(ImportedTrack {
            title: t_title.trim().to_owned(),
            artist: artist.trim().to_owned(),
            album: val
                .pointer("/album/title")
                .and_then(Value::as_str)
                .map(str::to_owned),
            duration_secs: val.get("duration").and_then(Value::as_i64),
            video_id: None,
            isrc: val.get("isrc").and_then(Value::as_str).map(str::to_owned),
            track_key: None,
            direct_reference: None,
        });
    }

    if tracks.is_empty() {
        return Err(MetroError::InvalidInput(
            "no Deezer tracks recognized".to_owned(),
        ));
    }
    Ok(ParsedPlaylist {
        title,
        source: ImportSourceType::Deezer,
        tracks,
        cover_url: val
            .get("picture_big")
            .or_else(|| val.get("cover_big"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

pub fn parse_apple_music_html_or_json(payload: &str) -> MetroResult<ParsedPlaylist> {
    let json_text = extract_script_json_by_id(payload, "serialized-server-data")
        .unwrap_or_else(|| payload.trim().to_owned());
    let val: Value = serde_json::from_str(&json_text)
        .map_err(|e| MetroError::Decode(format!("invalid Apple Music payload: {e}")))?;

    let title = find_first_string_key(&val, "title")
        .or_else(|| find_first_string_key(&val, "name"))
        .unwrap_or_else(|| "Apple Music Playlist".to_owned());

    let mut tracks = Vec::new();
    collect_apple_tracks(&val, &mut tracks);
    if tracks.is_empty() {
        return Err(MetroError::InvalidInput(
            "no Apple Music tracks recognized".to_owned(),
        ));
    }
    Ok(ParsedPlaylist {
        title,
        source: ImportSourceType::AppleMusic,
        tracks,
        cover_url: None,
    })
}

fn collect_apple_tracks(val: &Value, out: &mut Vec<ImportedTrack>) {
    match val {
        Value::Array(arr) => {
            for item in arr {
                collect_apple_tracks(item, out);
            }
        }
        Value::Object(obj) => {
            let attrs = obj
                .get("attributes")
                .and_then(Value::as_object)
                .unwrap_or(obj);
            if let Some(title) = attrs
                .get("name")
                .or_else(|| attrs.get("title"))
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                && let Some(artist) = attrs.get("artistName").and_then(Value::as_str)
            {
                out.push(ImportedTrack {
                    title: title.trim().to_owned(),
                    artist: artist.trim().to_owned(),
                    album: attrs
                        .get("albumName")
                        .and_then(Value::as_str)
                        .map(|s| s.trim().to_owned()),
                    duration_secs: attrs
                        .get("durationInMillis")
                        .and_then(Value::as_i64)
                        .map(|ms| ms / 1_000),
                    video_id: None,
                    isrc: attrs.get("isrc").and_then(Value::as_str).map(str::to_owned),
                    track_key: obj.get("id").and_then(Value::as_str).map(str::to_owned),
                    direct_reference: None,
                });
                return;
            }
            for v in obj.values() {
                collect_apple_tracks(v, out);
            }
        }
        _ => {}
    }
}

pub fn parse_tidal_html_or_json(
    html: &str,
    embed_track_limit: usize,
) -> MetroResult<ParsedPlaylist> {
    if let Some(metadata) = extract_tidal_session_metadata(html)? {
        static MEDIA_LIST_RE: OnceLock<Regex> = OnceLock::new();
        static LIST_ITEM_RE: OnceLock<Regex> = OnceLock::new();
        static H1_RE: OnceLock<Regex> = OnceLock::new();
        static CLOSE_LI_RE: OnceLock<Regex> = OnceLock::new();

        let list_re = MEDIA_LIST_RE.get_or_init(|| {
            Regex::new(r"(?s)<media-item-list\b[^>]*>(.*?)</media-item-list\s*>").unwrap()
        });
        let item_re = LIST_ITEM_RE.get_or_init(|| Regex::new(r"<list-item\b([^>]*)>").unwrap());
        let close_li_re = CLOSE_LI_RE.get_or_init(|| Regex::new(r"</list-item\s*>").unwrap());
        let h1_re = H1_RE.get_or_init(|| Regex::new(r"(?s)<h1\b[^>]*>(.*?)</h1\s*>").unwrap());

        let list_matches: Vec<_> = list_re.captures_iter(html).collect();
        if list_matches.len() == 1 {
            let inner = &list_matches[0][1];
            let entries: Vec<_> = item_re.captures_iter(inner).collect();
            if entries.len() >= embed_track_limit {
                return Err(MetroError::InvalidInput(
                    "Tidal embed exceeded safe track limit (incomplete source)".to_owned(),
                ));
            }
            if entries.is_empty() || close_li_re.find_iter(inner).count() != entries.len() {
                return Err(MetroError::InvalidInput(
                    "malformed or incomplete Tidal media-item-list".to_owned(),
                ));
            }
            let mut ids = Vec::with_capacity(entries.len());
            for cap in entries {
                let attrs = &cap[1];
                let product_type = extract_xml_attr(attrs, "product-type")?;
                if product_type.as_deref() != Some("track") {
                    return Err(MetroError::InvalidInput(
                        "unsupported Tidal playlist entry product-type".to_owned(),
                    ));
                }
                let pid = extract_xml_attr(attrs, "product-id")?
                    .filter(|id| !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()))
                    .ok_or_else(|| {
                        MetroError::InvalidInput("missing Tidal track product-id".to_owned())
                    })?;
                ids.push(pid);
            }
            let id_set: HashSet<&str> = ids.iter().map(String::as_str).collect();
            if id_set.len() != metadata.len() || !id_set.iter().all(|id| metadata.contains_key(*id))
            {
                return Err(MetroError::InvalidInput(
                    "Tidal metadata keys do not match media-item-list entries".to_owned(),
                ));
            }
            let mut tracks = Vec::with_capacity(ids.len());
            for id in ids {
                let item = metadata
                    .get(&id)
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        MetroError::InvalidInput("missing Tidal track metadata object".to_owned())
                    })?;
                let title = item
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        MetroError::InvalidInput("missing Tidal track title".to_owned())
                    })?;
                let artist = item
                    .get("artist")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                tracks.push(ImportedTrack {
                    title: title.to_owned(),
                    artist,
                    album: None,
                    duration_secs: None,
                    video_id: None,
                    isrc: None,
                    track_key: Some(id),
                    direct_reference: None,
                });
            }
            let headings: Vec<_> = h1_re.captures_iter(html).collect();
            let raw_heading = headings
                .first()
                .filter(|_| headings.len() == 1)
                .map(|c| c[1].trim())
                .ok_or_else(|| {
                    MetroError::InvalidInput("missing Tidal playlist heading".to_owned())
                })?;
            let title = decode_html_text(raw_heading);
            if title.is_empty() {
                return Err(MetroError::InvalidInput(
                    "empty Tidal playlist title".to_owned(),
                ));
            }
            return Ok(ParsedPlaylist {
                title,
                source: ImportSourceType::Tidal,
                tracks,
                cover_url: None,
            });
        }
    }

    if html.trim_start().starts_with('{') {
        let mut parsed = parse_json_playlist(html, "Tidal Playlist")?;
        parsed.source = ImportSourceType::Tidal;
        return Ok(parsed);
    }

    Err(MetroError::InvalidInput(
        "no Tidal tracks recognized".to_owned(),
    ))
}

fn extract_tidal_session_metadata(
    html: &str,
) -> MetroResult<Option<serde_json::Map<String, Value>>> {
    static ASSIGN_RE: OnceLock<Regex> = OnceLock::new();
    let re =
        ASSIGN_RE.get_or_init(|| Regex::new(r"window\.tidalMediaSessionMetadata\s*=\s*").unwrap());
    let Some(m) = re.find(html) else {
        return Ok(None);
    };
    let rest = &html[m.end()..];
    if !rest.starts_with('{') {
        return Err(MetroError::Decode(
            "invalid Tidal metadata object".to_owned(),
        ));
    }
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    for (idx, ch) in rest.char_indices() {
        if quoted {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = false;
            }
        } else {
            match ch {
                '"' => quoted = true,
                '{' => depth += 1,
                '}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        let json_slice = &rest[..=idx];
                        let obj: serde_json::Map<String, Value> = serde_json::from_str(json_slice)
                            .map_err(|e| {
                                MetroError::Decode(format!("corrupt Tidal metadata JSON: {e}"))
                            })?;
                        return Ok(Some(obj));
                    }
                }
                _ => {}
            }
        }
    }
    Err(MetroError::Decode(
        "unterminated Tidal metadata object".to_owned(),
    ))
}

fn extract_xml_attr(attrs: &str, name: &str) -> MetroResult<Option<String>> {
    let wrapped = format!("<entry {attrs} />");
    let mut reader = quick_xml::Reader::from_str(&wrapped);
    reader.config_mut().trim_text(true);
    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(quick_xml::events::Event::Empty(e) | quick_xml::events::Event::Start(e)) => {
                for a in e.attributes().flatten() {
                    if a.key.0 == name {
                        let decoded =
                            quick_xml::escape::unescape(a.value.as_ref()).map_err(|err| {
                                MetroError::Decode(format!("invalid XML attr: {err}"))
                            })?;
                        return Ok(Some(decoded.into_owned()));
                    }
                }
                return Ok(None);
            }
            Ok(quick_xml::events::Event::Eof) => return Ok(None),
            Err(e) => return Err(MetroError::Decode(format!("invalid XML fragment: {e}"))),
            _ => {}
        }
    }
}

fn decode_html_text(fragment: &str) -> String {
    let stripped = Regex::new(r"<[^>]+>").unwrap().replace_all(fragment, "");
    quick_xml::escape::unescape(&stripped)
        .map(|s| s.trim().to_owned())
        .unwrap_or_else(|_| stripped.trim().to_owned())
}

pub fn parse_amazon_music_json_or_html(payload: &str) -> MetroResult<ParsedPlaylist> {
    if payload.trim_start().starts_with('{') {
        let val: Value = serde_json::from_str(payload.trim())
            .map_err(|e| MetroError::Decode(format!("invalid Amazon Music JSON: {e}")))?;
        let title = find_first_string_key(&val, "title")
            .unwrap_or_else(|| "Amazon Music Playlist".to_owned());
        let mut tracks = Vec::new();
        collect_amazon_tracks(&val, &mut tracks);
        if !tracks.is_empty() {
            return Ok(ParsedPlaylist {
                title,
                source: ImportSourceType::AmazonMusic,
                tracks,
                cover_url: None,
            });
        }
    }
    Err(MetroError::InvalidInput(
        "no Amazon Music tracks recognized".to_owned(),
    ))
}

fn collect_amazon_tracks(val: &Value, out: &mut Vec<ImportedTrack>) {
    match val {
        Value::Array(arr) => {
            for item in arr {
                collect_amazon_tracks(item, out);
            }
        }
        Value::Object(obj) => {
            if let (Some(title), Some(artist)) = (
                obj.get("primaryText")
                    .or_else(|| obj.get("title"))
                    .and_then(|v| v.as_str().or_else(|| v.get("text").and_then(Value::as_str))),
                obj.get("secondaryText")
                    .or_else(|| obj.get("artist"))
                    .and_then(|v| v.as_str().or_else(|| v.get("text").and_then(Value::as_str))),
            ) && !title.trim().is_empty()
            {
                out.push(ImportedTrack {
                    title: title.trim().to_owned(),
                    artist: artist.trim().to_owned(),
                    album: None,
                    duration_secs: None,
                    video_id: None,
                    isrc: None,
                    track_key: None,
                    direct_reference: None,
                });
                return;
            }
            for v in obj.values() {
                collect_amazon_tracks(v, out);
            }
        }
        _ => {}
    }
}

fn extract_script_json_by_id(html: &str, id: &str) -> Option<String> {
    let pattern = format!(
        r#"(?s)<script[^>]*id\s*=\s*["']{}["'][^>]*>(.*?)</script\s*>"#,
        regex::escape(id)
    );
    let re = Regex::new(&pattern).ok()?;
    re.captures(html).map(|c| c[1].trim().to_owned())
}

fn find_first_string_key(val: &Value, key: &str) -> Option<String> {
    match val {
        Value::Object(obj) => {
            if let Some(s) = obj.get(key).and_then(Value::as_str).map(str::trim)
                && !s.is_empty()
            {
                return Some(s.to_owned());
            }
            for v in obj.values() {
                if let Some(found) = find_first_string_key(v, key) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => arr.iter().find_map(|v| find_first_string_key(v, key)),
        _ => None,
    }
}
