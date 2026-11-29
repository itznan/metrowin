use crate::error::{MetroError, MetroResult};
use serde::{Deserialize, Serialize};
use std::fmt;
use url::Url;

macro_rules! validated_string_id {
    ($name:ident, $doc:literal, $validate:expr) => {
        #[doc = $doc]
        #[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        #[serde(try_from = "String", into = "String")]
        pub struct $name(String);

        impl $name {
            pub fn new(raw: impl Into<String>) -> MetroResult<Self> {
                let s = raw.into();
                $validate(stringify!($name), &s)?;
                Ok(Self(s))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl TryFrom<String> for $name {
            type Error = MetroError;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                Self::new(value)
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                value.0
            }
        }
    };
}

fn validate_non_blank_no_ws(kind: &str, value: &str) -> MetroResult<()> {
    if value.trim().is_empty() || value.chars().any(char::is_whitespace) {
        return Err(MetroError::InvalidInput(format!(
            "{kind} must be non-empty without whitespace"
        )));
    }
    Ok(())
}

fn validate_non_empty_no_ctrl(kind: &str, value: &str) -> MetroResult<()> {
    if value.trim().is_empty() || value.chars().any(char::is_control) {
        return Err(MetroError::InvalidInput(format!(
            "{kind} must be non-empty without control characters"
        )));
    }
    Ok(())
}

fn validate_youtube_token(kind: &str, value: &str) -> MetroResult<()> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(MetroError::InvalidInput(format!(
            "{kind} must match [A-Za-z0-9_-]+"
        )));
    }
    Ok(())
}

validated_string_id!(
    VideoId,
    "Validated YouTube video ID or local track ID matching `[A-Za-z0-9_-]+`.",
    validate_youtube_token
);
validated_string_id!(
    BrowseId,
    "Validated YouTube browse ID (album, show, hub, chip, etc.).",
    validate_non_blank_no_ws
);
validated_string_id!(
    PlaylistId,
    "Validated remote or local playlist identifier (`VL...`, `PL...`, `LP...`, `auto:...`).",
    validate_non_blank_no_ws
);
validated_string_id!(
    ChannelId,
    "Validated YouTube channel/artist identifier (`UC...`).",
    validate_non_blank_no_ws
);
validated_string_id!(
    PlaylistOccurrenceId,
    "Unique playlist item occurrence / setVideoId distinguishing duplicate tracks.",
    validate_non_empty_no_ctrl
);
validated_string_id!(
    AccountId,
    "Account session or dataSyncId identifier binding paged results to one identity.",
    validate_non_empty_no_ctrl
);
validated_string_id!(
    ContinuationToken,
    "Opaque pagination continuation cursor returned by YouTube Music.",
    validate_non_empty_no_ctrl
);

/// Strong local SQLite primary/mapping key preventing accidental mixing with remote IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "i64", into = "i64")]
pub struct LocalDbKey(i64);

impl LocalDbKey {
    pub fn new(raw: i64) -> MetroResult<Self> {
        if raw <= 0 {
            return Err(MetroError::InvalidInput(
                "LocalDbKey must be strictly positive".to_owned(),
            ));
        }
        Ok(Self(raw))
    }

    pub fn get(self) -> i64 {
        self.0
    }
}

impl TryFrom<i64> for LocalDbKey {
    type Error = MetroError;

    fn try_from(value: i64) -> Result<Self, Self::Error> {
        Self::new(value)
    }
}

impl From<LocalDbKey> for i64 {
    fn from(value: LocalDbKey) -> Self {
        value.0
    }
}

impl fmt::Display for LocalDbKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "id", rename_all = "snake_case")]
pub enum ParsedYouTubeUrl {
    Video(VideoId),
    Playlist(PlaylistId),
    Artist(ChannelId),
    Album(BrowseId),
    Podcast(BrowseId),
}

fn normalized_host(url: &Url) -> Option<String> {
    url.host_str()
        .map(|h| h.to_ascii_lowercase().trim_end_matches('.').to_owned())
}

fn is_metrolist_host(host: &str) -> bool {
    host == "metrolist.cc" || host.ends_with(".metrolist.cc")
}

fn is_youtube_host(host: &str) -> bool {
    host == "youtube.com" || host.ends_with(".youtube.com")
}

fn parse_lenient_url(raw: &str) -> Option<Url> {
    if raw.contains("://") {
        Url::parse(raw).ok()
    } else {
        Url::parse(&format!("https://{raw}")).ok()
    }
}

fn query_param(url: &Url, key: &str) -> Option<String> {
    url.query_pairs()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.into_owned())
}

/// Normalizes `metrolist://` and `metrolist.cc` deep links to canonical YouTube Music URLs.
pub fn normalize_metrolist_share_url(text: &str) -> String {
    let trimmed = text.trim();
    if let Some(after_scheme) = strip_prefix_ignore_ascii_case(trimmed, "metrolist://") {
        let after_scheme = after_scheme.trim_start_matches('/');
        if strip_prefix_ignore_ascii_case(after_scheme, "open?").is_some()
            && let Some(query) = after_scheme.split_once('?').map(|(_, q)| q)
            && let Ok(parsed) = Url::parse(&format!("https://metrolist.internal/?{query}"))
            && let Some(target) = query_param(&parsed, "url")
        {
            return normalize_metrolist_share_url(&target);
        }
        if strip_prefix_ignore_ascii_case(after_scheme, "http://").is_some()
            || strip_prefix_ignore_ascii_case(after_scheme, "https://").is_some()
        {
            return normalize_metrolist_share_url(after_scheme);
        }
        if let Some(artist) = strip_prefix_ignore_ascii_case(after_scheme, "artist/") {
            return format!("https://music.youtube.com/channel/{artist}");
        }
        if let Some(album) = strip_prefix_ignore_ascii_case(after_scheme, "album/") {
            return format!("https://music.youtube.com/browse/{album}");
        }
        return format!("https://music.youtube.com/{after_scheme}");
    }

    let Some(url) = parse_lenient_url(trimmed) else {
        return trimmed.to_owned();
    };
    let Some(host) = normalized_host(&url) else {
        return trimmed.to_owned();
    };
    if !is_metrolist_host(&host) {
        return trimmed.to_owned();
    }

    let path = url.path();
    if path == "/open"
        && let Some(target) = query_param(&url, "url")
    {
        return normalize_metrolist_share_url(&target);
    }
    if path == "/watch" {
        let query = url
            .query()
            .filter(|q| !q.is_empty())
            .map(|q| format!("?{q}"))
            .unwrap_or_default();
        let fragment = url
            .fragment()
            .filter(|f| !f.is_empty())
            .map(|f| format!("#{f}"))
            .unwrap_or_default();
        return format!("https://music.youtube.com/watch{query}{fragment}");
    }
    if path == "/playlist" {
        let query = url
            .query()
            .filter(|q| !q.is_empty())
            .map(|q| format!("?{q}"))
            .unwrap_or_default();
        return format!("https://music.youtube.com/playlist{query}");
    }
    if path.starts_with("/channel/") || path.starts_with("/browse/") {
        return format!("https://music.youtube.com{path}");
    }
    if let Some(artist) = path.strip_prefix("/artist/") {
        let id = artist.split('/').next().unwrap_or("");
        return format!("https://music.youtube.com/channel/{id}");
    }
    if let Some(album) = path.strip_prefix("/album/") {
        let id = album.split('/').next().unwrap_or("");
        return format!("https://music.youtube.com/browse/{id}");
    }

    trimmed.to_owned()
}

/// Parses a validated YouTube, YouTube Music, `youtu.be`, or Metrolist share URL.
pub fn parse_youtube_url(value: &str) -> Option<ParsedYouTubeUrl> {
    let normalized = normalize_metrolist_share_url(value.trim());
    let url = parse_lenient_url(&normalized)?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = normalized_host(&url)?;

    if host == "youtu.be" {
        let seg = url.path().trim_matches('/').split('/').next()?;
        return VideoId::new(seg).ok().map(ParsedYouTubeUrl::Video);
    }
    if !is_youtube_host(&host) {
        return None;
    }

    let path = url.path();
    if path == "/watch" {
        return query_param(&url, "v")
            .and_then(|v| VideoId::new(v).ok())
            .map(ParsedYouTubeUrl::Video);
    }
    if let Some(rest) = path
        .strip_prefix("/shorts/")
        .or_else(|| path.strip_prefix("/live/"))
        .or_else(|| path.strip_prefix("/embed/"))
    {
        let seg = rest.split('/').next()?;
        return VideoId::new(seg).ok().map(ParsedYouTubeUrl::Video);
    }
    if path == "/playlist" {
        return query_param(&url, "list")
            .and_then(|l| PlaylistId::new(l).ok())
            .map(ParsedYouTubeUrl::Playlist);
    }
    if let Some(rest) = path.strip_prefix("/channel/") {
        let seg = rest.split('/').next()?;
        return ChannelId::new(seg).ok().map(ParsedYouTubeUrl::Artist);
    }
    if let Some(browse_id) = path
        .strip_prefix("/browse/")
        .map(|s| s.trim_end_matches('/'))
        .filter(|s| !s.is_empty() && !s.contains('/'))
    {
        if browse_id == "MPSP" {
            return None;
        }
        if browse_id.starts_with("MPSP") {
            return VideoId::new(browse_id)
                .ok()
                .and_then(|v| BrowseId::new(v.as_str()).ok())
                .map(ParsedYouTubeUrl::Podcast);
        }
        return BrowseId::new(browse_id).ok().map(ParsedYouTubeUrl::Album);
    }

    None
}

/// Validates and extracts a podcast show browse ID (`MPSP...`) from a YouTube/Metrolist link.
pub fn parse_youtube_podcast_id(value: &str) -> Option<BrowseId> {
    match parse_youtube_url(value) {
        Some(ParsedYouTubeUrl::Podcast(id)) => Some(id),
        _ => None,
    }
}

/// Parses start timestamp (`?t=143s`, `?start=143`, `?t=1h2m3s`, `#t=2m`) for validated video links.
pub fn parse_youtube_start_position_ms(value: &str) -> i64 {
    if !matches!(parse_youtube_url(value), Some(ParsedYouTubeUrl::Video(_))) {
        return 0;
    }
    let normalized = normalize_metrolist_share_url(value);
    let Some(url) = parse_lenient_url(&normalized) else {
        return 0;
    };
    let timestamp = query_param(&url, "t")
        .or_else(|| query_param(&url, "start"))
        .or_else(|| {
            url.fragment()
                .and_then(|f| f.strip_prefix("t=").map(ToOwned::to_owned))
        });
    let Some(ts) = timestamp else {
        return 0;
    };
    let Some(secs) = parse_hms_seconds(&ts) else {
        return 0;
    };
    secs.checked_mul(1000).unwrap_or(0)
}

fn parse_hms_seconds(raw: &str) -> Option<i64> {
    if raw.is_empty() {
        return None;
    }
    if raw.bytes().all(|b| b.is_ascii_digit()) {
        return raw.parse::<i64>().ok();
    }

    // Order must be strictly monotonic h -> m -> s, matching Metrolist's regex.
    let mut rest = raw;
    let mut total: i64 = 0;
    let mut matched_any = false;
    for (unit, factor) in [(b'h', 3600i64), (b'm', 60i64), (b's', 1i64)] {
        if let Some(pos) = rest.bytes().position(|b| b == unit) {
            let digits = &rest[..pos];
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let amount = digits.parse::<i64>().ok()?;
            let part = amount.checked_mul(factor)?;
            total = total.checked_add(part)?;
            rest = &rest[pos + 1..];
            matched_any = true;
        }
    }
    if matched_any && rest.is_empty() {
        Some(total)
    } else {
        None
    }
}

/// Extracts and uppercases an invitation code from `metrolist://` or `metrolist.cc` Listen Together links.
pub fn extract_listen_together_room_code(value: Option<&str>) -> Option<String> {
    let raw = value?.trim();
    let trimmed = raw.trim_matches('"').trim_matches('\'').trim();
    if trimmed.is_empty() {
        return None;
    }

    let target = if let Some(after) = strip_prefix_ignore_ascii_case(trimmed, "metrolist://open?") {
        Url::parse(&format!("https://internal/?{after}"))
            .ok()
            .and_then(|u| query_param(&u, "url"))
            .unwrap_or_else(|| trimmed.to_owned())
    } else {
        trimmed.to_owned()
    };

    let url = if let Some(after) = strip_prefix_ignore_ascii_case(&target, "metrolist://") {
        Url::parse(&format!(
            "https://metrolist.cc/{}",
            after.trim_start_matches('/')
        ))
        .ok()?
    } else {
        parse_lenient_url(&target)?
    };

    let host = normalized_host(&url)?;
    if !is_metrolist_host(&host) {
        return None;
    }

    let path = url.path().trim_matches('/');
    let param_code = query_param(&url, "r").or_else(|| query_param(&url, "code"));
    if path == "party" || path.starts_with("party/") {
        let candidate = param_code.unwrap_or_else(|| {
            path.strip_prefix("party/")
                .and_then(|s| s.split('/').next())
                .unwrap_or("")
                .to_owned()
        });
        if is_valid_party_code(&candidate) {
            return Some(candidate.to_ascii_uppercase());
        }
    } else if path == "listen"
        || path.starts_with("listen/")
        || path.starts_with("listen-together/")
    {
        let candidate = param_code.unwrap_or_else(|| {
            path.strip_prefix("listen-together/")
                .or_else(|| path.strip_prefix("listen/"))
                .and_then(|s| s.split('/').next())
                .unwrap_or("")
                .to_owned()
        });
        if candidate.len() == 8 && candidate.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Some(candidate.to_ascii_uppercase());
        }
    }

    None
}

pub fn is_listen_together_url(value: Option<&str>) -> bool {
    extract_listen_together_room_code(value).is_some()
}

fn is_valid_party_code(candidate: &str) -> bool {
    (1..=64).contains(&candidate.len())
        && candidate
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s.is_char_boundary(prefix.len()) {
        let (head, tail) = s.split_at(prefix.len());
        if head.eq_ignore_ascii_case(prefix) {
            return Some(tail);
        }
    }
    None
}
