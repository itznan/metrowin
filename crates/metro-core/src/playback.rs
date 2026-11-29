use crate::error::{MetroError, MetroResult};
use crate::ids::VideoId;
use crate::media::{
    MUSIC_VIDEO_TYPE_LIVE, MusicVideoType, SongItem, is_live_type, is_uploaded_type,
    parse_music_video_type,
};
use crate::redact::SecretString;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use tokio_util::sync::CancellationToken;

/// Compact boxed future alias keeping `StreamResolver` cleanly object-safe without proc macros.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AudioQuality {
    #[default]
    Auto,
    Low,
    Medium,
    High,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoTokenRequirement {
    #[default]
    None,
    PlayerRequest,
    StreamingData,
    WebPageAttestation,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ContentHints {
    #[serde(default)]
    pub is_explicit: Option<bool>,
    #[serde(default)]
    pub is_kids_content: Option<bool>,
    #[serde(default)]
    pub is_live: Option<bool>,
    #[serde(default)]
    pub is_uploaded: Option<bool>,
    #[serde(default)]
    pub is_local: bool,
    #[serde(default)]
    pub endpoint_params: Option<String>,
    #[serde(default)]
    pub playback_client_override_id: Option<String>,
    #[serde(default)]
    pub sabr_first: bool,
    #[serde(default)]
    pub want_video: bool,
    #[serde(default)]
    pub max_video_height: Option<u32>,
    #[serde(default = "default_true")]
    pub allow_sabr: bool,
    #[serde(default = "default_true")]
    pub allow_progressive: bool,
}

impl Default for ContentHints {
    fn default() -> Self {
        Self {
            is_explicit: None,
            is_kids_content: None,
            is_live: None,
            is_uploaded: None,
            is_local: false,
            endpoint_params: None,
            playback_client_override_id: None,
            sabr_first: false,
            want_video: false,
            max_video_height: None,
            allow_sabr: true,
            allow_progressive: true,
        }
    }
}

fn default_true() -> bool {
    true
}

impl ContentHints {
    pub fn from_song(
        song: &SongItem,
        want_video: Option<bool>,
        allow_progressive: bool,
        max_video_height: Option<u32>,
        devtools_override: Option<&str>,
    ) -> Self {
        let uploaded = song.is_uploaded || is_uploaded_type(song.music_video_type.as_deref());
        let upper_type = song
            .music_video_type
            .as_deref()
            .map(str::to_ascii_uppercase);
        let is_kids = upper_type
            .as_deref()
            .is_some_and(|t| t.contains("KIDS") || t.contains("YTKIDS"))
            .then_some(true);
        let is_live =
            (song.is_live() || is_live_type(song.music_video_type.as_deref())).then_some(true);
        let override_trimmed = devtools_override
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "AUTOMATIC" && *s != "SABR_FIRST");

        Self {
            is_explicit: Some(song.is_explicit),
            is_kids_content: is_kids,
            is_live,
            is_uploaded: Some(uploaded),
            is_local: song.is_local,
            endpoint_params: song.endpoint_params.clone(),
            playback_client_override_id: override_trimmed
                .map(ToOwned::to_owned)
                .or_else(|| is_live.map(|_| "ANDROID".to_owned())),
            sabr_first: devtools_override == Some("SABR_FIRST"),
            want_video: !uploaded
                && want_video.unwrap_or_else(|| song.is_video_song() || is_live == Some(true)),
            max_video_height,
            allow_sabr: true,
            allow_progressive: allow_progressive
                && parse_music_video_type(song.music_video_type.as_deref()) != MusicVideoType::Live,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ContentHints;

    #[test]
    fn default_content_hints_match_serde_defaults() {
        let hints = ContentHints::default();
        assert!(hints.allow_sabr);
        assert!(hints.allow_progressive);
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackNetworkState {
    pub scope: String,
    pub connected: bool,
    pub is_cellular: bool,
}

impl Default for PlaybackNetworkState {
    fn default() -> Self {
        Self {
            scope: String::new(),
            connected: true,
            is_cellular: false,
        }
    }
}

impl PlaybackNetworkState {
    pub fn new(scope: impl Into<String>, connected: bool, is_cellular: bool) -> MetroResult<Self> {
        let s = scope.into();
        if s.len() > 128 || s.chars().any(char::is_whitespace) {
            return Err(MetroError::InvalidInput(
                "network scope must be <= 128 chars with no whitespace".to_owned(),
            ));
        }
        Ok(Self {
            scope: s,
            connected,
            is_cellular,
        })
    }

    pub fn health_scope(&self) -> String {
        format!(
            "{}:{}",
            self.scope,
            if self.connected {
                "validated"
            } else {
                "offline"
            }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SabrFormatInfo {
    pub itag: i32,
    pub last_modified: i64,
    #[serde(default)]
    pub xtags: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub bitrate: Option<u32>,
    #[serde(default)]
    pub content_length_bytes: Option<u64>,
    #[serde(default)]
    pub approx_duration_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SabrBootstrapInfo {
    pub server_abr_streaming_url: String,
    #[serde(default)]
    pub ustreamer_config: Option<String>,
    pub audio_format: SabrFormatInfo,
    #[serde(default)]
    pub video_format: Option<SabrFormatInfo>,
    #[serde(default)]
    pub audio_track_id: Option<String>,
    #[serde(default)]
    pub is_drc: bool,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub has_po_token: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PlaybackResourceKind {
    Direct { url: String },
    Hls { manifest_url: String },
    Sabr { bootstrap: Box<SabrBootstrapInfo> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackTrackingData {
    pub client_playback_nonce: String,
    #[serde(default)]
    pub playback_url: Option<String>,
    #[serde(default)]
    pub watchtime_url: Option<String>,
    #[serde(default)]
    pub scheduled_flush_seconds: Vec<u32>,
    #[serde(default)]
    pub default_flush_interval_seconds: Option<u32>,
    pub resolved_at_ms: i64,
}

/// Typed playback resource returned to the host without exposing cookies, auth headers, or raw tokens in logs.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlaybackResource {
    pub video_id: VideoId,
    pub kind: PlaybackResourceKind,
    /// Required request headers for the host media pipeline (secret-redacted in Debug/Display).
    #[serde(skip)]
    pub headers: HashMap<String, SecretString>,
    pub required_po_token: PoTokenRequirement,
    #[serde(default)]
    pub expires_at_ms: Option<i64>,
    #[serde(default)]
    pub loudness_db: Option<f64>,
    #[serde(default)]
    pub perceptual_loudness_db: Option<f64>,
    #[serde(default)]
    pub content_length_bytes: Option<u64>,
    #[serde(default)]
    pub itag: Option<i32>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub codecs: Option<String>,
    #[serde(default)]
    pub bitrate: Option<u32>,
    #[serde(default)]
    pub sample_rate: Option<u32>,
    #[serde(default)]
    pub duration_secs: Option<i64>,
    #[serde(default)]
    pub is_live: bool,
    #[serde(default)]
    pub cache_eligible: bool,
    #[serde(default = "default_true")]
    pub require_bounded_range: bool,
    #[serde(default)]
    pub use_range_chunks: bool,
    #[serde(default = "default_chunk_size")]
    pub range_chunk_size_bytes: u64,
    #[serde(default)]
    pub video_url: Option<String>,
    #[serde(default)]
    pub video_width: Option<u32>,
    #[serde(default)]
    pub video_height: Option<u32>,
    #[serde(default)]
    pub video_itag: Option<i32>,
    #[serde(default)]
    pub video_mime_type: Option<String>,
    #[serde(default)]
    pub video_codecs: Option<String>,
    #[serde(default)]
    pub video_bitrate: Option<u32>,
    pub client_name: String,
    pub profile_id: String,
    #[serde(default)]
    pub playback_tracking: Option<PlaybackTrackingData>,
    #[serde(default)]
    pub counterpart_video_id: Option<VideoId>,
    #[serde(default)]
    pub counterpart_source: Option<String>,
}

fn default_chunk_size() -> u64 {
    1_048_576
}

impl PlaybackResource {
    pub fn network_url(&self) -> Option<&str> {
        let candidate = match &self.kind {
            PlaybackResourceKind::Direct { url } => url.as_str(),
            PlaybackResourceKind::Hls { manifest_url } => manifest_url.as_str(),
            PlaybackResourceKind::Sabr { bootstrap } => bootstrap.server_abr_streaming_url.as_str(),
        };
        let lower = candidate.to_ascii_lowercase();
        (lower.starts_with("https://") || lower.starts_with("http://")).then_some(candidate)
    }

    pub fn is_sabr(&self) -> bool {
        matches!(self.kind, PlaybackResourceKind::Sabr { .. })
    }

    pub fn is_direct_file(&self) -> bool {
        match &self.kind {
            PlaybackResourceKind::Direct { url } => {
                let mime = self.mime_type.as_deref().unwrap_or("");
                let path = url.split('?').next().unwrap_or(url);
                !mime.to_ascii_lowercase().contains("mpegurl")
                    && !mime.to_ascii_lowercase().contains("dash+xml")
                    && !path.to_ascii_lowercase().ends_with(".m3u8")
                    && !path.to_ascii_lowercase().ends_with(".mpd")
            }
            PlaybackResourceKind::Hls { .. } | PlaybackResourceKind::Sabr { .. } => false,
        }
    }

    pub fn is_muxed_progressive(&self) -> bool {
        self.is_direct_file()
            && self.video_url.is_none()
            && self
                .mime_type
                .as_deref()
                .is_some_and(|m| m.to_ascii_lowercase().starts_with("video/"))
    }

    pub fn is_expiring_at(&self, now_ms: i64, safety_window_ms: i64) -> bool {
        self.expires_at_ms
            .is_some_and(|exp| now_ms.saturating_add(safety_window_ms) >= exp)
    }
}

/// Synchronizes a `SongItem`'s live flag/duration with resolved stream metadata.
pub fn matching_live_state(song: &SongItem, resource: &PlaybackResource) -> SongItem {
    let mut copy = song.clone();
    if resource.is_live && !song.is_live() {
        copy.music_video_type = Some(MUSIC_VIDEO_TYPE_LIVE.to_owned());
        copy.duration_secs = None;
    } else if !resource.is_live
        && song.is_live()
        && let Some(dur) = resource.duration_secs.filter(|&d| d > 0)
    {
        copy.duration_secs = Some(dur);
    }
    copy
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PlaybackFailureCategory {
    CdnForbidden,
    Token,
    UrlExpired,
    Decoder,
    SabrProtocol,
    SabrAttestation,
    Timeout,
    RateLimit,
    Network,
    Renderer,
    Playability,
    Unavailable,
    #[default]
    Unknown,
}

impl PlaybackFailureCategory {
    pub fn from_http_status(status: u16) -> Self {
        match status {
            401 | 407 => Self::Token,
            403 => Self::CdnForbidden,
            404 | 410 => Self::UrlExpired,
            408 => Self::Timeout,
            425 => Self::Network,
            429 => Self::RateLimit,
            500..=599 => Self::Network,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackOutcomeReport {
    pub video_id: VideoId,
    pub client_name: Option<String>,
    pub profile_id: Option<String>,
    pub http_status: Option<u16>,
    pub category: PlaybackFailureCategory,
    pub hints: ContentHints,
}

/// Provider-agnostic host interface for resolving playable resources without audio UI coupling.
pub trait StreamResolver: Send + Sync {
    fn resolve<'a>(
        &'a self,
        video_id: &'a VideoId,
        hints: ContentHints,
        quality: AudioQuality,
        source_song: Option<&'a SongItem>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, MetroResult<PlaybackResource>>;

    fn refresh<'a>(
        &'a self,
        video_id: &'a VideoId,
        hints: ContentHints,
        quality: AudioQuality,
        source_song: Option<&'a SongItem>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, MetroResult<PlaybackResource>>;

    #[allow(clippy::too_many_arguments)]
    fn resolve_remote<'a>(
        &'a self,
        video_id: &'a VideoId,
        hints: ContentHints,
        quality: AudioQuality,
        source_song: Option<&'a SongItem>,
        refresh: bool,
        excluded_profiles: &'a [String],
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, MetroResult<PlaybackResource>>;

    fn clear_playback_failures<'a>(&'a self, video_id: &'a VideoId) -> BoxFuture<'a, ()>;

    fn invalidate_network_scope<'a>(&'a self, state: PlaybackNetworkState) -> BoxFuture<'a, ()>;

    fn invalidate_attestation(&self) -> BoxFuture<'_, ()>;

    fn report_playback_failure(&self, report: PlaybackOutcomeReport) -> BoxFuture<'_, ()>;

    fn report_playback_success<'a>(
        &'a self,
        profile_id: Option<&'a str>,
        hints: ContentHints,
    ) -> BoxFuture<'a, ()>;
}
