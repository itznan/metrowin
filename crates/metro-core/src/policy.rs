use crate::ids::PlaylistId;
use crate::media::{AlbumItem, MediaItem, SongItem};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

pub const LIKED_PLAYLIST_ID: &str = "LP_LIKED";
pub const DOWNLOADED_PLAYLIST_ID: &str = "LP_DOWNLOADED";
pub const WEEKLY_MOST_PLAYLIST_ID: &str = "LP_WEEKLY_MOST";
pub const MONTHLY_MOST_PLAYLIST_ID: &str = "LP_MONTHLY_MOST";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum BuiltinPlaylist {
    Liked,
    Downloaded,
    Top,
    Cached,
    Uploaded,
    NewEpisodes,
    SavedEpisodes,
    History,
    Weekly,
    Monthly,
}

impl BuiltinPlaylist {
    pub fn id(self) -> &'static str {
        match self {
            Self::Liked => "auto:liked",
            Self::Downloaded => "auto:downloaded",
            Self::Top => "auto:top100",
            Self::Cached => "auto:cached",
            Self::Uploaded => "auto:uploaded",
            Self::NewEpisodes => "auto:podcasts",
            Self::SavedEpisodes => "auto:SE",
            Self::History => "auto:history",
            Self::Weekly => WEEKLY_MOST_PLAYLIST_ID,
            Self::Monthly => MONTHLY_MOST_PLAYLIST_ID,
        }
    }

    pub fn collection_type(self) -> Option<&'static str> {
        match self {
            Self::Liked => Some("liked"),
            Self::Downloaded => Some("downloaded"),
            Self::Top => Some("top100"),
            Self::Cached => Some("cached"),
            Self::Uploaded => Some("uploaded"),
            Self::NewEpisodes => Some("podcasts"),
            Self::SavedEpisodes => Some("SE"),
            Self::History => Some("history"),
            Self::Weekly | Self::Monthly => None,
        }
    }

    pub fn from_id(raw: &str) -> Option<Self> {
        let all = [
            Self::Liked,
            Self::Downloaded,
            Self::Top,
            Self::Cached,
            Self::Uploaded,
            Self::NewEpisodes,
            Self::SavedEpisodes,
            Self::History,
            Self::Weekly,
            Self::Monthly,
        ];
        if let Some(exact) = all
            .into_iter()
            .find(|b| b.id() == raw || b.collection_type() == Some(raw))
        {
            return Some(exact);
        }
        let no_vl = raw.strip_prefix("VL").unwrap_or(raw);
        if raw == "LM" || raw == "VLLM" || raw.starts_with("LM:") || raw == LIKED_PLAYLIST_ID {
            Some(Self::Liked)
        } else if raw == DOWNLOADED_PLAYLIST_ID {
            Some(Self::Downloaded)
        } else if no_vl == "RDPN" {
            Some(Self::NewEpisodes)
        } else if no_vl == "SE" {
            Some(Self::SavedEpisodes)
        } else {
            None
        }
    }
}

pub fn speed_dial_item_id(id: &str) -> String {
    BuiltinPlaylist::from_id(id)
        .map(|b| b.id().to_owned())
        .unwrap_or_else(|| id.to_owned())
}

pub fn is_editable_playlist_id(raw: &str) -> bool {
    let id = raw.strip_prefix("VL").unwrap_or(raw);
    !id.trim().is_empty()
        && !matches!(id, "LM" | "SE" | "liked" | "downloaded")
        && !["VL", "MPRE", "OLAK", "RD", "FE", "MPSP", "LP", "LM:"]
            .iter()
            .any(|prefix| id.starts_with(prefix))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserPlaylist {
    pub id: PlaylistId,
    pub name: String,
    #[serde(default)]
    pub thumbnail_url: Option<String>,
    #[serde(default)]
    pub song_count: Option<i32>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub is_auto_playlist: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chip {
    pub title: String,
    #[serde(default)]
    pub params: Option<String>,
    #[serde(default)]
    pub browse_id: Option<String>,
}

pub fn is_podcast_browse_id(id: &str) -> bool {
    id.starts_with("FEmusic_podcast") || id.starts_with("FEmusic_episode") || id.starts_with("MPSP")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomeSection {
    pub title: String,
    pub items: Vec<MediaItem>,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub browse_id: Option<String>,
    #[serde(default)]
    pub params: Option<String>,
    #[serde(default)]
    pub is_list_style: bool,
    #[serde(default)]
    pub is_category_component: bool,
    #[serde(default)]
    pub is_multi_row: bool,
    #[serde(default)]
    pub continuation: Option<String>,
    #[serde(default = "default_true")]
    pub has_title: bool,
    #[serde(default)]
    pub is_personal: bool,
    #[serde(default)]
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub header_browse_id: Option<String>,
    #[serde(default)]
    pub num_items_per_column: Option<i32>,
    #[serde(default)]
    pub is_responsive_list: bool,
    #[serde(default)]
    pub excluded_item_ids: HashSet<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum HomeSectionLayout {
    Grid,
    Videos,
    List,
}

impl HomeSection {
    /// Desktop Home must exclude library/local-only shelves (`AGENTS.md` rule).
    pub fn is_desktop_home_discovery_section(&self, user_playlist_ids: &HashSet<String>) -> bool {
        if !self.has_title
            || self
                .browse_id
                .as_deref()
                .is_some_and(|b| b.starts_with("FEmusic_library"))
        {
            return false;
        }
        !self.is_library_section(user_playlist_ids)
    }

    pub fn is_library_section(&self, user_playlist_ids: &HashSet<String>) -> bool {
        if let Some(browse) = self.browse_id.as_deref() {
            let lower = browse.to_ascii_lowercase();
            if browse == "VLSE"
                || lower.contains("library")
                || lower.starts_with("femusic_liked")
                || lower.starts_with("femusic_history")
            {
                return true;
            }
        }
        let all_playlists = !self.items.is_empty()
            && self
                .items
                .iter()
                .all(|i| matches!(i, MediaItem::Playlist(_)));
        if self.is_personal && all_playlists {
            return true;
        }
        if all_playlists {
            let non_library_prefix = self.browse_id.as_deref().is_some_and(|b| {
                [
                    "FEmusic_community",
                    "FEmusic_charts",
                    "FEmusic_new_releases",
                    "FEmusic_listening_review",
                    "FEmusic_immersive",
                ]
                .iter()
                .any(|p| b.starts_with(p))
            });
            if non_library_prefix {
                return false;
            }
            if self
                .items
                .iter()
                .any(|i| matches!(i, MediaItem::Playlist(p) if p.is_editable))
            {
                return true;
            }
            if !user_playlist_ids.is_empty() {
                let canonical_user: HashSet<String> = user_playlist_ids
                    .iter()
                    .map(|s| speed_dial_item_id(s))
                    .collect();
                if self
                    .items
                    .iter()
                    .any(|i| canonical_user.contains(&canonical_home_item_id(i)))
                {
                    return true;
                }
            }
        }
        false
    }

    pub fn is_heard_in_shorts_section(&self) -> bool {
        if self
            .browse_id
            .as_deref()
            .is_some_and(|b| b.starts_with("FEmusic_similar"))
            || self
                .header_browse_id
                .as_deref()
                .is_some_and(|b| b.starts_with("UC"))
        {
            return false;
        }
        if let Some(norm) = self
            .browse_id
            .as_deref()
            .map(|b| b.trim().strip_prefix("VL").unwrap_or(b.trim()))
            && (norm.eq_ignore_ascii_case("SS") || norm.to_ascii_lowercase().contains("shorts"))
        {
            return true;
        }
        if !self.has_title || !self.items.iter().any(|i| matches!(i, MediaItem::Song(_))) {
            return false;
        }
        // shortcut: Match "Heard in Shorts" shelf by title because YTM omits browseId on it.
        contains_heard_in_shorts_token(&self.title)
    }

    pub fn layout(&self) -> HomeSectionLayout {
        if !self.items.is_empty()
            && self
                .items
                .iter()
                .all(|i| matches!(i, MediaItem::Song(s) if !s.is_uploaded && s.is_video_song()))
        {
            HomeSectionLayout::Videos
        } else if !self.items.is_empty()
            && self.items.iter().all(|i| {
                matches!(
                    i,
                    MediaItem::Playlist(_)
                        | MediaItem::Album(_)
                        | MediaItem::Podcast(_)
                        | MediaItem::Artist(_)
                )
            })
        {
            HomeSectionLayout::Grid
        } else {
            HomeSectionLayout::List
        }
    }
}

fn contains_heard_in_shorts_token(title: &str) -> bool {
    if title.contains("ショート") || title.contains("쇼츠") || title.contains("शॉर्ट्स")
    {
        return true;
    }
    let lower = title.to_lowercase();
    let bytes = lower.as_bytes();
    let mut offset = 0;
    while let Some(pos) = lower[offset..].find("shorts") {
        let start = offset + pos;
        let end = start + "shorts".len();
        let before_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let after_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        offset = end;
    }
    false
}

pub fn canonical_home_item_id(item: &MediaItem) -> String {
    match item {
        MediaItem::Playlist(p) => {
            if let Some(builtin) = BuiltinPlaylist::from_id(p.id.as_str()) {
                return builtin.id().to_owned();
            }
            p.id.as_str()
                .strip_prefix("VL")
                .unwrap_or(p.id.as_str())
                .to_owned()
        }
        MediaItem::Browse(b) if b.params.as_deref().is_some_and(|p| !p.trim().is_empty()) => {
            format!("{}_{}", b.id, b.params.as_deref().unwrap_or_default())
        }
        _ => {
            let s = item.id_str();
            let no_vl = s.strip_prefix("VL").unwrap_or(s);
            no_vl.strip_prefix("MPREb_").unwrap_or(no_vl).to_owned()
        }
    }
}

pub fn merge_and_deduplicate_home_sections(sections: Vec<HomeSection>) -> Vec<HomeSection> {
    let mut out: Vec<HomeSection> = Vec::with_capacity(sections.len());
    let mut seen_destinations: HashMap<(String, Option<String>), usize> = HashMap::new();
    let mut seen_titles: HashMap<String, usize> = HashMap::new();

    for mut section in sections {
        let mut seen_items = HashSet::new();
        section
            .items
            .retain(|item| seen_items.insert(canonical_home_item_id(item)));
        if section.items.is_empty() {
            continue;
        }

        let destination = section
            .browse_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|b| (b.to_owned(), section.params.clone()));
        let title_key = section.title.trim().to_lowercase();

        let existing_idx = destination
            .as_ref()
            .and_then(|d| seen_destinations.get(d).copied())
            .or_else(|| {
                if destination.is_none() && !title_key.is_empty() {
                    seen_titles.get(&title_key).copied()
                } else {
                    None
                }
            });

        if let Some(idx) = existing_idx {
            let mut present: HashSet<String> =
                out[idx].items.iter().map(canonical_home_item_id).collect();
            for item in section.items {
                if present.insert(canonical_home_item_id(&item)) {
                    out[idx].items.push(item);
                }
            }
        } else {
            let idx = out.len();
            if let Some(dest) = destination {
                seen_destinations.insert(dest, idx);
            } else if !title_key.is_empty() {
                seen_titles.insert(title_key, idx);
            }
            out.push(section);
        }
    }

    out
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomePageData {
    #[serde(default)]
    pub chips: Vec<Chip>,
    #[serde(default)]
    pub sections: Vec<HomeSection>,
    #[serde(default)]
    pub continuation: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowsePageData {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub sections: Vec<HomeSection>,
    #[serde(default)]
    pub continuation: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchSummary {
    pub title: String,
    pub items: Vec<MediaItem>,
    #[serde(default)]
    pub is_top_result: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchSummaryPage {
    pub summaries: Vec<SearchSummary>,
    #[serde(default)]
    pub online_search_failed: bool,
}

pub fn is_episode_complete(position_ms: Option<i64>, duration_ms: i64) -> bool {
    matches!(position_ms, Some(pos) if pos > 0 && duration_ms > 0 && duration_ms.saturating_sub(pos) < 30_000)
}

pub fn podcast_resume_position(
    song: &SongItem,
    saved_position_ms: Option<i64>,
    duration_ms: Option<i64>,
    requested_position_ms: Option<i64>,
) -> i64 {
    if let Some(req) = requested_position_ms {
        return req.max(0);
    }
    if !song.is_podcast() {
        return 0;
    }
    let dur_ms = duration_ms.unwrap_or_else(|| {
        song.duration_secs
            .filter(|&d| d > 0)
            .map(|d| d.saturating_mul(1000))
            .unwrap_or(0)
    });
    let pos = saved_position_ms
        .filter(|&p| p >= 0)
        .or_else(|| song.resume.position_ms.filter(|&p| p > 0))
        .or_else(|| {
            song.resume
                .progress_percent
                .filter(|&pct| pct <= 100 && dur_ms > 0)
                .map(|pct| dur_ms.saturating_mul(i64::from(pct)) / 100)
        })
        .unwrap_or(0);
    if is_episode_complete(Some(pos), dur_ms) {
        0
    } else {
        pos
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RadioQueueChip {
    pub id: String,
    pub title: String,
    pub playlist_id: PlaylistId,
    #[serde(default)]
    pub params: Option<String>,
    #[serde(default)]
    pub is_selected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RadioQueuePage {
    pub songs: Vec<SongItem>,
    pub chips: Vec<RadioQueueChip>,
    #[serde(default)]
    pub continuation: Option<String>,
}

pub fn select_radio_queue_chip(
    chips: Vec<RadioQueueChip>,
    selected_id: &str,
) -> Vec<RadioQueueChip> {
    chips
        .into_iter()
        .map(|mut c| {
            c.is_selected = c.id == selected_id;
            c
        })
        .collect()
}

pub fn vary_radio_recommendations(songs: Vec<SongItem>, classic: bool) -> Vec<SongItem> {
    if classic || songs.len() < 2 {
        return songs;
    }
    let mut rotated = songs;
    let mid = rotated.len() / 2;
    rotated.rotate_left(mid);
    rotated
}

pub fn build_radio_queue_recommendations<F>(
    songs: Vec<SongItem>,
    queued_song_ids: &HashSet<String>,
    generated_queue_source_title: &str,
    mut is_blocked: F,
    songs_only: bool,
) -> Vec<SongItem>
where
    F: FnMut(&SongItem) -> bool,
{
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for mut song in songs {
        if songs_only && (song.is_video_song() || song.is_podcast()) {
            continue;
        }
        if is_blocked(&song) || queued_song_ids.contains(song.id.as_str()) {
            continue;
        }
        if !seen.insert(song.id.clone()) {
            continue;
        }
        if song.queue_source_title.is_none() {
            song.queue_source_title = Some(generated_queue_source_title.to_owned());
        }
        out.push(song);
    }
    out
}

pub fn album_is_download_complete(album: &AlbumItem, cached_songs: usize) -> bool {
    album.is_downloaded
        && album
            .song_count
            .is_some_and(|c| c > 0 && cached_songs >= c as usize)
}
