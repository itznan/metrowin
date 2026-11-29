use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum LyricsProvider {
    Auto,
    User,
    Lyprio,
    BetterLyrics,
    LrcRed,
    Unison,
    SimpMusic,
    LrcLib,
    KuGou,
    Paxsenix,
    YouTubeSubtitle,
    YouTube,
}

impl LyricsProvider {
    pub const AFTER_USER_FALLBACKS: [Self; 2] = [Self::YouTubeSubtitle, Self::YouTube];
    pub const USER_CONFIGURABLE: [Self; 7] = [
        Self::Lyprio,
        Self::BetterLyrics,
        Self::LrcRed,
        Self::Unison,
        Self::LrcLib,
        Self::KuGou,
        Self::Paxsenix,
    ];

    pub fn parse_token(token: &str) -> Option<Self> {
        match token.trim() {
            "AUTO" | "Auto" => Some(Self::Auto),
            "USER" | "User" => Some(Self::User),
            "LYPRIO" | "Lyprio" => Some(Self::Lyprio),
            "BETTERLYRICS" | "BetterLyrics" => Some(Self::BetterLyrics),
            "LRCRED" | "lrc.red" => Some(Self::LrcRed),
            "UNISON" | "Unison" => Some(Self::Unison),
            "SIMPMUSIC" | "SimpMusic" => Some(Self::SimpMusic),
            "LRCLIB" | "LrcLib" => Some(Self::LrcLib),
            "KUGOU" | "KuGou" => Some(Self::KuGou),
            "PAXSENIX" | "Paxsenix" => Some(Self::Paxsenix),
            "YOUTUBESUBTITLE" | "YouTubeSubtitle" | "YouTube Subtitle" => {
                Some(Self::YouTubeSubtitle)
            }
            "YOUTUBE" | "YouTube" | "YouTube Music" => Some(Self::YouTube),
            _ => None,
        }
    }

    pub fn canonical_name(self) -> &'static str {
        match self {
            Self::Auto => "AUTO",
            Self::User => "USER",
            Self::Lyprio => "LYPRIO",
            Self::BetterLyrics => "BETTERLYRICS",
            Self::LrcRed => "LRCRED",
            Self::Unison => "UNISON",
            Self::SimpMusic => "SIMPMUSIC",
            Self::LrcLib => "LRCLIB",
            Self::KuGou => "KUGOU",
            Self::Paxsenix => "PAXSENIX",
            Self::YouTubeSubtitle => "YOUTUBESUBTITLE",
            Self::YouTube => "YOUTUBE",
        }
    }

    pub fn parse_user_order_from_csv(csv: &str) -> Vec<Self> {
        let parsed: Vec<Self> = csv
            .split(',')
            .filter_map(Self::parse_token)
            .filter(|&p| p != Self::Auto)
            .collect();
        if parsed.is_empty() || is_legacy_default_user_order(csv, &parsed) {
            return Self::USER_CONFIGURABLE.to_vec();
        }
        let mut seen = HashSet::new();
        let mut ordered = Vec::new();
        for p in parsed {
            if Self::USER_CONFIGURABLE.contains(&p) && seen.insert(p) {
                ordered.push(p);
            }
        }
        for p in Self::USER_CONFIGURABLE {
            if !ordered.contains(&p) {
                ordered.push(p);
            }
        }
        ordered
    }

    pub fn parse_enabled_from_csv(csv: &str) -> HashSet<Self> {
        let trimmed = csv.trim();
        if trimmed.eq_ignore_ascii_case("NONE") {
            return HashSet::new();
        }
        if trimmed.is_empty() {
            return Self::USER_CONFIGURABLE.into_iter().collect();
        }
        let parsed: Vec<Self> = trimmed
            .split(',')
            .filter_map(Self::parse_token)
            .filter(|p| Self::USER_CONFIGURABLE.contains(p))
            .collect();
        if is_legacy_default_user_order(csv, &parsed) {
            return Self::USER_CONFIGURABLE.into_iter().collect();
        }
        parsed.into_iter().collect()
    }

    pub fn preferred_providers_for_fetch(
        user_order: &[Self],
        enabled: &HashSet<Self>,
        youtube_captions_enabled: bool,
        prefer_video_providers: bool,
    ) -> Vec<Self> {
        let user_enabled: Vec<Self> = user_order
            .iter()
            .copied()
            .filter(|p| enabled.contains(p))
            .collect();
        let fallbacks: Vec<Self> = Self::AFTER_USER_FALLBACKS
            .into_iter()
            .filter(|&p| p != Self::YouTubeSubtitle || youtube_captions_enabled)
            .collect();

        if user_enabled.is_empty() {
            return fallbacks;
        }
        if !prefer_video_providers {
            let mut out = user_enabled;
            out.extend(fallbacks);
            return out;
        }
        let mut out = Vec::with_capacity(fallbacks.len() + user_enabled.len());
        let mut seen = HashSet::new();
        for p in fallbacks.into_iter().chain(user_enabled) {
            if seen.insert(p) {
                out.push(p);
            }
        }
        out
    }
}

fn is_legacy_default_user_order(csv: &str, parsed: &[LyricsProvider]) -> bool {
    let normalized: Vec<&'static str> = csv
        .split(',')
        .filter_map(|raw| {
            let token = raw.trim();
            match token {
                "LyricsPlus" | "LYRICSPLUS" => Some("LYRICSPLUS"),
                "Zemer" | "ZEMER" => Some("ZEMER"),
                _ => LyricsProvider::parse_token(token)
                    .filter(|p| parsed.contains(p))
                    .map(LyricsProvider::canonical_name),
            }
        })
        .collect();

    normalized == ["LYRICSPLUS", "BETTERLYRICS", "LRCLIB", "KUGOU"]
        || normalized
            == [
                "BETTERLYRICS",
                "UNISON",
                "LRCLIB",
                "KUGOU",
                "PAXSENIX",
                "LYRICSPLUS",
                "ZEMER",
            ]
        || normalized
            == [
                "LYPRIO",
                "BETTERLYRICS",
                "UNISON",
                "LRCLIB",
                "KUGOU",
                "PAXSENIX",
                "LYRICSPLUS",
                "ZEMER",
            ]
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WordTimestamp {
    pub text: String,
    pub start_time: f64,
    pub end_time: f64,
    #[serde(default = "default_true")]
    pub has_trailing_space: bool,
    #[serde(default)]
    pub is_background: bool,
    #[serde(default)]
    pub is_line_timed: bool,
}

fn default_true() -> bool {
    true
}

fn default_translation_mode() -> String {
    "Literal".to_owned()
}

fn default_mlx_version() -> String {
    "1.0".to_owned()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LyricsEntry {
    pub time_ms: i64,
    pub text: String,
    #[serde(default)]
    pub words: Option<Vec<WordTimestamp>>,
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub end_time_ms: Option<i64>,
    #[serde(default)]
    pub is_background: bool,
    #[serde(default)]
    pub translated_text: Option<String>,
    #[serde(default)]
    pub romanized_text: Option<String>,
    #[serde(default)]
    pub romanized_words: Option<Vec<WordTimestamp>>,
    #[serde(default)]
    pub song_part: Option<String>,
    #[serde(default)]
    pub background_text: Option<String>,
    #[serde(default)]
    pub background_translated_text: Option<String>,
    #[serde(default)]
    pub translation_language: Option<String>,
    #[serde(default = "default_translation_mode")]
    pub translation_mode: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum AgentType {
    Person,
    Group,
    Other,
}

impl AgentType {
    pub fn from_str_lossy(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "group" => Self::Group,
            "other" => Self::Other,
            _ => Self::Person,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInfo {
    pub id: String,
    pub agent_type: AgentType,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MlxMeta {
    #[serde(default = "default_mlx_version")]
    pub version: String,
    #[serde(default)]
    pub lyric_source: Option<String>,
    #[serde(default)]
    pub last_fetched: Option<String>,
    #[serde(default)]
    pub ignore_retiming: bool,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub subprovider: Option<String>,
    #[serde(default)]
    pub source_format: Option<String>,
    #[serde(default)]
    pub sync_type: Option<String>,
    #[serde(default)]
    pub source_id: Option<String>,
    #[serde(default)]
    pub curator: Option<String>,
    #[serde(default)]
    pub lyrics_curator: Option<String>,
    #[serde(default)]
    pub lyrics_curator_id: Option<String>,
    #[serde(default)]
    pub copyright: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MlxSong {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub artist: Option<String>,
    #[serde(default)]
    pub youtube_id: Option<String>,
    #[serde(default)]
    pub songwriters: Vec<String>,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<i64>,
    #[serde(default)]
    pub isrc: Option<String>,
    #[serde(default)]
    pub platform_id: Option<String>,
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub romanization_language: Option<String>,
    #[serde(default)]
    pub translation_language: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MlxColors {
    #[serde(default)]
    pub background: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub highlight: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MlxSongPart {
    pub name: String,
    pub start_ms: i64,
    #[serde(default)]
    pub end_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MlxDocument {
    #[serde(default)]
    pub meta: MlxMeta,
    #[serde(default)]
    pub song: MlxSong,
    #[serde(default)]
    pub agents: HashMap<String, AgentInfo>,
    #[serde(default)]
    pub lines: Vec<LyricsEntry>,
    #[serde(default)]
    pub song_parts: Vec<MlxSongPart>,
    #[serde(default)]
    pub colors: Option<MlxColors>,
}

pub const LYRICS_LINE_LOOK_AHEAD_MS: i64 = 100;

/// Combines song-specific and global lyrics timing offsets with i32 saturation (`LyricsUtils.kt`).
pub fn combined_lyrics_offset_ms(song_offset_ms: i32, global_offset_ms: i32) -> i32 {
    song_offset_ms.saturating_add(global_offset_ms)
}

pub fn lyrics_position_for_offset(playback_position_ms: i64, offset_ms: i32) -> i64 {
    playback_position_ms.saturating_add(i64::from(offset_ms))
}

pub fn find_current_line_index(lines: &[LyricsEntry], position_ms: i64) -> isize {
    for (idx, line) in lines.iter().enumerate() {
        if line.time_ms >= position_ms.saturating_add(LYRICS_LINE_LOOK_AHEAD_MS) {
            return (idx as isize) - 1;
        }
    }
    (lines.len() as isize) - 1
}

/// Parses standard LRC (`[mm:ss.xx] line`, `[offset:N]`) or plain text lines into `LyricsEntry`s.
pub fn parse_lrc_entries(raw: &str) -> Vec<LyricsEntry> {
    let mut file_offset_ms: i64 = 0;
    let mut entries = Vec::new();
    for raw_line in raw.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(inner) = trimmed
            .strip_prefix("[offset:")
            .and_then(|s| s.strip_suffix(']'))
        {
            if let Ok(off) = inner.trim().parse::<i64>() {
                file_offset_ms = off;
            }
            continue;
        }
        let mut cursor = trimmed;
        let mut timestamps = Vec::new();
        while cursor.starts_with('[') {
            let Some(end_bracket) = cursor.find(']') else {
                break;
            };
            let tag = &cursor[1..end_bracket];
            if let Some(ms) = parse_lrc_timestamp_ms(tag) {
                timestamps.push(ms);
                cursor = &cursor[end_bracket + 1..];
            } else {
                break;
            }
        }
        let text = cursor.trim();
        if !timestamps.is_empty() {
            for ts in timestamps {
                entries.push(LyricsEntry {
                    time_ms: (ts + file_offset_ms).max(0),
                    text: text.to_owned(),
                    words: None,
                    agent: None,
                    end_time_ms: None,
                    is_background: false,
                    translated_text: None,
                    romanized_text: None,
                    romanized_words: None,
                    song_part: None,
                    background_text: None,
                    background_translated_text: None,
                    translation_language: None,
                    translation_mode: default_translation_mode(),
                });
            }
        } else if !(trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.contains(':')) {
            entries.push(LyricsEntry {
                time_ms: 0,
                text: trimmed.to_owned(),
                words: None,
                agent: None,
                end_time_ms: None,
                is_background: false,
                translated_text: None,
                romanized_text: None,
                romanized_words: None,
                song_part: None,
                background_text: None,
                background_translated_text: None,
                translation_language: None,
                translation_mode: default_translation_mode(),
            });
        }
    }
    entries.sort_by_key(|e| e.time_ms);
    entries
}

pub fn to_plain_text(lines: &[LyricsEntry]) -> String {
    lines
        .iter()
        .map(|l| {
            match l
                .background_text
                .as_deref()
                .filter(|s| !s.trim().is_empty())
            {
                Some(bg) => format!("{}\n{}", l.text, bg),
                None => l.text.clone(),
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_lrc_timestamp_ms(tag: &str) -> Option<i64> {
    let (mins_s, rest) = tag.split_once(':')?;
    let mins: i64 = mins_s.trim().parse().ok()?;
    let (secs_s, frac_s) = match rest.split_once('.').or_else(|| rest.split_once(':')) {
        Some((s, f)) => (s, f),
        None => (rest, "0"),
    };
    let secs: i64 = secs_s.trim().parse().ok()?;
    let frac_trimmed = frac_s.trim();
    let ms: i64 = match frac_trimmed.len() {
        0 => 0,
        1 => frac_trimmed.parse::<i64>().ok()? * 100,
        2 => frac_trimmed.parse::<i64>().ok()? * 10,
        _ => frac_trimmed[..3].parse::<i64>().ok()?,
    };
    Some(mins * 60_000 + secs * 1_000 + ms)
}
