use crate::ids::{
    AccountId, BrowseId, ChannelId, LocalDbKey, PlaylistId, PlaylistOccurrenceId, VideoId,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

pub const MUSIC_VIDEO_TYPE_OMV: &str = "MUSIC_VIDEO_TYPE_OMV";
pub const MUSIC_VIDEO_TYPE_UNSPECIFIED_VIDEO: &str = "MUSIC_VIDEO_TYPE_UNSPECIFIED_VIDEO";
pub const MUSIC_VIDEO_TYPE_VIDEO: &str = "MUSIC_VIDEO_TYPE_VIDEO";
pub const MUSIC_VIDEO_TYPE_LIVE: &str = "MUSIC_VIDEO_TYPE_LIVE";
pub const MUSIC_VIDEO_TYPE_PODCAST_EPISODE: &str = "MUSIC_VIDEO_TYPE_PODCAST_EPISODE";
pub const MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK: &str = "MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum MusicVideoType {
    Omv,
    Ugc,
    Video,
    Live,
    Atv,
    PodcastEpisode,
    Unknown,
}

pub fn parse_music_video_type(raw: Option<&str>) -> MusicVideoType {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return MusicVideoType::Unknown;
    };
    let upper = trimmed.to_ascii_uppercase();
    let normalized = upper.strip_prefix("MUSIC_VIDEO_TYPE_").unwrap_or(&upper);

    if ["OMV", "OFFICIAL_SOURCE_MUSIC_VIDEO", "OFFICIAL_SOURCE"]
        .iter()
        .any(|m| normalized.contains(m))
    {
        return MusicVideoType::Omv;
    }
    if ["UGC", "USER_GENERATED"]
        .iter()
        .any(|m| normalized.contains(m))
    {
        return MusicVideoType::Ugc;
    }
    if normalized.contains("ATV") {
        return MusicVideoType::Atv;
    }
    if normalized.contains("PODCAST") {
        return MusicVideoType::PodcastEpisode;
    }
    if normalized.contains("LIVE") {
        return MusicVideoType::Live;
    }
    if normalized.contains("VIDEO") {
        return MusicVideoType::Video;
    }
    MusicVideoType::Unknown
}

pub fn is_video_type(raw: Option<&str>) -> bool {
    matches!(
        parse_music_video_type(raw),
        MusicVideoType::Omv | MusicVideoType::Ugc | MusicVideoType::Video | MusicVideoType::Live
    )
}

pub fn is_live_type(raw: Option<&str>) -> bool {
    parse_music_video_type(raw) == MusicVideoType::Live
}

pub fn is_official_video_type(raw: Option<&str>) -> bool {
    parse_music_video_type(raw) == MusicVideoType::Omv
}

pub fn is_uploaded_type(raw: Option<&str>) -> bool {
    raw.map(str::trim)
        .is_some_and(|s| s.eq_ignore_ascii_case(MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountInfo {
    pub id: AccountId,
    pub name: String,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub channel_handle: Option<String>,
    #[serde(default)]
    pub thumbnail_url: Option<String>,
    #[serde(default)]
    pub page_id: Option<String>,
    #[serde(default)]
    pub is_selected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtistTiny {
    #[serde(default)]
    pub id: Option<ChannelId>,
    pub name: String,
    #[serde(default)]
    pub thumbnail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumTiny {
    #[serde(default)]
    pub id: Option<BrowseId>,
    pub name: String,
}

/// Playlist entry occurrence metadata preserving duplicate track entries within one playlist.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistOccurrence {
    #[serde(default)]
    pub set_video_id: Option<PlaylistOccurrenceId>,
    #[serde(default)]
    pub added_order: Option<i32>,
    #[serde(default)]
    pub local_mapping_id: Option<LocalDbKey>,
    #[serde(default)]
    pub occurrence_id: Option<PlaylistOccurrenceId>,
}

/// Local user metadata overrides alongside canonical provider values.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetadataOverrides {
    #[serde(default)]
    pub custom_title: Option<String>,
    #[serde(default)]
    pub custom_artist: Option<String>,
    #[serde(default)]
    pub canonical_title: Option<String>,
    #[serde(default)]
    pub canonical_artists: Option<Vec<ArtistTiny>>,
}

/// Snapshot used by library/metadata overlays to apply local renames cleanly.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SongDisplayMetadata {
    pub canonical_title: String,
    pub canonical_artists: Vec<ArtistTiny>,
    #[serde(default)]
    pub custom_title: Option<String>,
    #[serde(default)]
    pub custom_artist: Option<String>,
    #[serde(default)]
    pub replaced_canonical_title: Option<String>,
    #[serde(default)]
    pub replaced_canonical_artists: Option<Vec<ArtistTiny>>,
}

/// Podcast or long-form track playback resume state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaybackResume {
    #[serde(default)]
    pub position_ms: Option<i64>,
    #[serde(default)]
    pub progress_percent: Option<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SongItem {
    pub id: VideoId,
    pub title: String,
    #[serde(default)]
    pub thumbnail: Option<String>,
    pub artists: Vec<ArtistTiny>,
    #[serde(default)]
    pub album: Option<AlbumTiny>,
    #[serde(default)]
    pub duration_secs: Option<i64>,
    #[serde(default)]
    pub is_explicit: bool,
    /// `None` preserves unknown explicitness distinct from known `Some(false)`.
    #[serde(default)]
    pub explicitness: Option<bool>,
    #[serde(default)]
    pub endpoint_params: Option<String>,
    #[serde(default)]
    pub library_add_token: Option<String>,
    #[serde(default)]
    pub library_remove_token: Option<String>,
    #[serde(default)]
    pub music_video_type: Option<String>,
    #[serde(default)]
    pub is_uploaded: bool,
    #[serde(default)]
    pub is_local: bool,
    #[serde(default)]
    pub upload_entity_id: Option<String>,
    #[serde(default)]
    pub occurrence: PlaylistOccurrence,
    #[serde(default)]
    pub podcast_id: Option<BrowseId>,
    #[serde(default)]
    pub year: Option<i32>,
    #[serde(default)]
    pub track_number: Option<i32>,
    #[serde(default)]
    pub total_track_count: Option<i32>,
    #[serde(default)]
    pub genre: Option<String>,
    #[serde(default)]
    pub queue_source_title: Option<String>,
    #[serde(default)]
    pub play_count_text: Option<String>,
    #[serde(default)]
    pub is_new: bool,
    #[serde(default)]
    pub overrides: MetadataOverrides,
    #[serde(default)]
    pub original_queue_item_id: Option<String>,
    #[serde(default)]
    pub library_added_at: Option<i64>,
    #[serde(default)]
    pub library_updated_at: Option<i64>,
    #[serde(default)]
    pub resume: PlaybackResume,
    #[serde(default)]
    pub is_unavailable: bool,
    #[serde(default)]
    pub downloaded_at: Option<i64>,
}

impl SongItem {
    pub fn artwork_explicitness(&self) -> Option<bool> {
        if self.is_explicit {
            Some(true)
        } else {
            self.explicitness
        }
    }

    pub fn is_video_song(&self) -> bool {
        !self.is_uploaded && is_video_type(self.music_video_type.as_deref())
    }

    pub fn is_live(&self) -> bool {
        is_live_type(self.music_video_type.as_deref()) && !self.duration_secs.is_some_and(|d| d > 0)
    }

    pub fn is_official_music_video(&self) -> bool {
        is_official_video_type(self.music_video_type.as_deref())
    }

    pub fn is_non_musical_video(&self) -> bool {
        self.is_video_song()
            && self.music_video_type.as_deref() != Some(MUSIC_VIDEO_TYPE_UNSPECIFIED_VIDEO)
            && !self.is_official_music_video()
    }

    pub fn is_podcast(&self) -> bool {
        self.podcast_id.is_some()
            || parse_music_video_type(self.music_video_type.as_deref())
                == MusicVideoType::PodcastEpisode
    }

    pub fn can_switch_to_music_video(&self) -> bool {
        !self.is_video_song() && self.can_switch_stream_variant()
    }

    pub fn can_switch_to_audio_track(&self) -> bool {
        self.is_video_song() && self.can_switch_stream_variant()
    }

    fn can_switch_stream_variant(&self) -> bool {
        !self.is_uploaded
            && !is_uploaded_type(self.music_video_type.as_deref())
            && !self.is_local
            && !self.id.as_str().starts_with("local_")
            && !self.is_podcast()
    }

    pub fn preview_thumbnail_url(&self) -> Option<String> {
        let should_upgrade = self.is_video_song()
            && self
                .thumbnail
                .as_deref()
                .is_none_or(|t| t.contains("i.ytimg.com/vi/"));
        if should_upgrade {
            Some(format!("https://i.ytimg.com/vi/{}/mqdefault.jpg", self.id))
        } else {
            self.thumbnail.clone()
        }
    }

    pub fn is_available_offline(&self, cached_song_ids: &HashSet<VideoId>) -> bool {
        self.is_local || cached_song_ids.contains(&self.id)
    }

    pub fn with_download_playable(&self, downloaded_song_ids: &HashSet<VideoId>) -> Self {
        if self.is_unavailable && downloaded_song_ids.contains(&self.id) {
            let mut copy = self.clone();
            copy.is_unavailable = false;
            copy
        } else {
            self.clone()
        }
    }

    /// Applies stored custom metadata while tracking replaced canonical fields safely.
    pub fn with_stored_metadata(&self, stored: &SongDisplayMetadata) -> Self {
        let mut copy = self.clone();
        if stored.custom_title.is_none() && stored.custom_artist.is_none() {
            let incoming_title = self
                .overrides
                .canonical_title
                .as_deref()
                .unwrap_or(&self.title);
            let incoming_artists = self
                .overrides
                .canonical_artists
                .as_deref()
                .unwrap_or(&self.artists);
            let is_replaced = stored.replaced_canonical_title.as_deref() == Some(incoming_title)
                && stored.replaced_canonical_artists.as_deref() == Some(incoming_artists);
            if !is_replaced {
                copy.title = incoming_title.to_owned();
                copy.artists = incoming_artists.to_vec();
                copy.overrides.canonical_title = Some(incoming_title.to_owned());
                copy.overrides.canonical_artists = Some(incoming_artists.to_vec());
                copy.overrides.custom_title = None;
                copy.overrides.custom_artist = None;
                return copy;
            }
        }
        copy.title = stored
            .custom_title
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&stored.canonical_title)
            .to_owned();
        if let Some(custom_artist) = stored
            .custom_artist
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            let mut base = stored
                .canonical_artists
                .first()
                .cloned()
                .unwrap_or_else(|| ArtistTiny {
                    id: None,
                    name: String::new(),
                    thumbnail: None,
                });
            base.name = custom_artist.to_owned();
            copy.artists = vec![base];
        } else {
            copy.artists = stored.canonical_artists.clone();
        }
        copy.overrides = MetadataOverrides {
            custom_title: stored.custom_title.clone(),
            custom_artist: stored.custom_artist.clone(),
            canonical_title: Some(stored.canonical_title.clone()),
            canonical_artists: Some(stored.canonical_artists.clone()),
        };
        copy
    }

    pub fn matches_query(&self, term: &str) -> bool {
        let needle = term.to_lowercase();
        let haystacks = [
            Some(self.title.as_str()),
            self.overrides.canonical_title.as_deref(),
            self.album.as_ref().map(|a| a.name.as_str()),
        ];
        if haystacks
            .into_iter()
            .flatten()
            .any(|h| h.to_lowercase().contains(&needle))
        {
            return true;
        }
        self.artists
            .iter()
            .chain(self.overrides.canonical_artists.iter().flatten())
            .any(|a| a.name.to_lowercase().contains(&needle))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumItem {
    pub id: BrowseId,
    pub title: String,
    #[serde(default)]
    pub thumbnail: Option<String>,
    pub artists: Vec<ArtistTiny>,
    #[serde(default)]
    pub year: Option<String>,
    #[serde(default)]
    pub playlist_id: Option<PlaylistId>,
    #[serde(default)]
    pub is_explicit: bool,
    #[serde(default)]
    pub album_type: Option<String>,
    #[serde(default)]
    pub is_new: bool,
    #[serde(default)]
    pub song_count: Option<i32>,
    #[serde(default)]
    pub duration_secs: Option<i64>,
    #[serde(default)]
    pub playtime_ms: Option<i64>,
    #[serde(default)]
    pub library_added_at: Option<i64>,
    #[serde(default)]
    pub library_updated_at: Option<i64>,
    #[serde(default)]
    pub is_downloaded: bool,
}

pub fn album_total_duration(album: &AlbumItem, songs: &[SongItem]) -> Option<i64> {
    if let Some(d) = album.duration_secs.filter(|&d| d > 0) {
        return Some(d);
    }
    if album.song_count != Some(songs.len() as i32) || songs.is_empty() {
        return None;
    }
    songs
        .iter()
        .map(|s| s.duration_secs.filter(|&d| d > 0))
        .sum()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtistItem {
    pub id: ChannelId,
    pub title: String,
    #[serde(default)]
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub subscribers: Option<String>,
    #[serde(default)]
    pub banner: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub monthly_listeners: Option<String>,
    #[serde(default)]
    pub view_count: Option<String>,
    #[serde(default)]
    pub radio_endpoint_params: Option<String>,
    #[serde(default)]
    pub is_subscribed: bool,
    #[serde(default)]
    pub song_count: Option<i32>,
    #[serde(default)]
    pub playtime_ms: Option<i64>,
    #[serde(default)]
    pub is_blocked: bool,
    #[serde(default)]
    pub library_added_at: Option<i64>,
    #[serde(default)]
    pub library_updated_at: Option<i64>,
    #[serde(default)]
    pub channel_id: Option<ChannelId>,
}

impl ArtistItem {
    pub fn for_artist_screen_menu(&self) -> Self {
        let mut copy = self.clone();
        if let Some(banner) = &self.banner {
            copy.thumbnail = Some(banner.clone());
        }
        copy
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaylistItem {
    pub id: PlaylistId,
    pub title: String,
    #[serde(default)]
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub song_count: Option<String>,
    #[serde(default)]
    pub play_endpoint_params: Option<String>,
    #[serde(default)]
    pub radio_endpoint_params: Option<String>,
    #[serde(default)]
    pub is_editable: bool,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub is_local: bool,
    #[serde(default)]
    pub artwork_thumbnails: Vec<String>,
    #[serde(default)]
    pub playtime_ms: Option<i64>,
    #[serde(default)]
    pub library_added_at: Option<i64>,
    #[serde(default)]
    pub library_updated_at: Option<i64>,
    #[serde(default)]
    pub is_downloaded: bool,
    #[serde(default)]
    pub custom_thumbnail: Option<String>,
    #[serde(default)]
    pub author_id: Option<ChannelId>,
    #[serde(default)]
    pub author_thumbnail: Option<String>,
    #[serde(default)]
    pub view_count: Option<String>,
    #[serde(default)]
    pub duration_text: Option<String>,
    #[serde(default)]
    pub subtitle: Option<String>,
}

impl PlaylistItem {
    pub fn can_edit(&self) -> bool {
        self.is_editable
            && (self.is_local || crate::policy::is_editable_playlist_id(self.id.as_str()))
    }

    pub fn with_navigation_thumbnail(&self, thumbnail: Option<&str>) -> Self {
        let Some(thumb) = thumbnail.map(str::trim).filter(|s| !s.is_empty()) else {
            return self.clone();
        };
        if self.is_local {
            return self.clone();
        }
        let mut copy = self.clone();
        copy.thumbnail = Some(thumb.to_owned());
        copy
    }

    pub fn with_local_artwork(&self, songs: &[SongItem]) -> Self {
        if !self.is_local
            || self
                .custom_thumbnail
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
        {
            return self.clone();
        }
        let mut thumbs = Vec::new();
        let mut seen = HashSet::new();
        for song in songs {
            if let Some(t) = song.thumbnail.as_deref().filter(|s| !s.trim().is_empty())
                && seen.insert(t.to_owned())
            {
                thumbs.push(t.to_owned());
                if thumbs.len() == 4 {
                    break;
                }
            }
        }
        let mut copy = self.clone();
        copy.artwork_thumbnails = thumbs;
        copy
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodcastItem {
    pub id: BrowseId,
    pub title: String,
    #[serde(default)]
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub episode_count: Option<String>,
    #[serde(default)]
    pub channel_id: Option<ChannelId>,
    #[serde(default)]
    pub library_added_at: Option<i64>,
    #[serde(default)]
    pub library_updated_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EpisodeItem {
    pub id: VideoId,
    pub title: String,
    #[serde(default)]
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub author: Option<ArtistTiny>,
    #[serde(default)]
    pub publish_date_text: Option<String>,
    #[serde(default)]
    pub view_count_text: Option<String>,
    #[serde(default)]
    pub duration_secs: Option<i64>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub podcast_id: Option<BrowseId>,
    #[serde(default)]
    pub saved: bool,
    #[serde(default)]
    pub playlist_set_video_id: Option<PlaylistOccurrenceId>,
    #[serde(default)]
    pub library_added_at: Option<i64>,
    #[serde(default)]
    pub library_updated_at: Option<i64>,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub duration_text: Option<String>,
    #[serde(default)]
    pub resume: PlaybackResume,
    #[serde(default)]
    pub is_unavailable: bool,
}

impl EpisodeItem {
    pub fn to_song_item(&self, podcast_title: Option<&str>) -> SongItem {
        let album_name = podcast_title
            .map(ToOwned::to_owned)
            .or_else(|| self.author.as_ref().map(|a| a.name.clone()))
            .unwrap_or_default();
        SongItem {
            id: self.id.clone(),
            title: self.title.clone(),
            thumbnail: self.thumbnail.clone(),
            artists: self.author.iter().cloned().collect(),
            album: self.podcast_id.as_ref().map(|pid| AlbumTiny {
                id: Some(pid.clone()),
                name: album_name,
            }),
            duration_secs: self.duration_secs,
            is_explicit: false,
            explicitness: None,
            endpoint_params: None,
            library_add_token: None,
            library_remove_token: None,
            music_video_type: Some(MUSIC_VIDEO_TYPE_PODCAST_EPISODE.to_owned()),
            is_uploaded: false,
            is_local: false,
            upload_entity_id: None,
            occurrence: PlaylistOccurrence {
                set_video_id: self.playlist_set_video_id.clone(),
                ..Default::default()
            },
            podcast_id: self.podcast_id.clone(),
            year: None,
            track_number: None,
            total_track_count: None,
            genre: None,
            queue_source_title: None,
            play_count_text: None,
            is_new: false,
            overrides: MetadataOverrides::default(),
            original_queue_item_id: None,
            library_added_at: self.library_added_at,
            library_updated_at: self.library_updated_at,
            resume: self.resume.clone(),
            is_unavailable: self.is_unavailable,
            downloaded_at: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowseItem {
    pub id: BrowseId,
    pub title: String,
    #[serde(default)]
    pub thumbnail: Option<String>,
    #[serde(default)]
    pub params: Option<String>,
    #[serde(default)]
    pub subtitle: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MediaItem {
    Song(Box<SongItem>),
    Album(Box<AlbumItem>),
    Artist(Box<ArtistItem>),
    Playlist(Box<PlaylistItem>),
    Podcast(Box<PodcastItem>),
    Episode(Box<EpisodeItem>),
    Browse(Box<BrowseItem>),
}

macro_rules! impl_from_media {
    ($($variant:ident => $ty:ty),+ $(,)?) => {
        $(
            impl From<$ty> for MediaItem {
                fn from(value: $ty) -> Self {
                    Self::$variant(Box::new(value))
                }
            }
        )+
    };
}

impl_from_media!(
    Song => SongItem,
    Album => AlbumItem,
    Artist => ArtistItem,
    Playlist => PlaylistItem,
    Podcast => PodcastItem,
    Episode => EpisodeItem,
    Browse => BrowseItem,
);

impl MediaItem {
    pub fn id_str(&self) -> &str {
        match self {
            Self::Song(s) => s.id.as_str(),
            Self::Album(a) => a.id.as_str(),
            Self::Artist(a) => a.id.as_str(),
            Self::Playlist(p) => p.id.as_str(),
            Self::Podcast(p) => p.id.as_str(),
            Self::Episode(e) => e.id.as_str(),
            Self::Browse(b) => b.id.as_str(),
        }
    }

    pub fn title(&self) -> &str {
        match self {
            Self::Song(s) => &s.title,
            Self::Album(a) => &a.title,
            Self::Artist(a) => &a.title,
            Self::Playlist(p) => &p.title,
            Self::Podcast(p) => &p.title,
            Self::Episode(e) => &e.title,
            Self::Browse(b) => &b.title,
        }
    }

    pub fn display_thumbnail_url(&self) -> Option<String> {
        match self {
            Self::Song(s) => s.preview_thumbnail_url(),
            Self::Album(a) => a.thumbnail.clone(),
            Self::Artist(a) => a.thumbnail.clone(),
            Self::Playlist(p) => p.thumbnail.clone(),
            Self::Podcast(p) => p.thumbnail.clone(),
            Self::Episode(e) => e.thumbnail.clone(),
            Self::Browse(b) => b.thumbnail.clone(),
        }
    }

    pub fn is_podcast(&self) -> bool {
        match self {
            Self::Podcast(_) | Self::Episode(_) => true,
            Self::Browse(b) => crate::policy::is_podcast_browse_id(b.id.as_str()),
            Self::Playlist(p) => crate::policy::is_podcast_browse_id(p.id.as_str()),
            Self::Song(s) => s.is_podcast(),
            Self::Album(_) | Self::Artist(_) => false,
        }
    }

    pub fn is_available_offline(&self, cached_song_ids: &HashSet<VideoId>) -> bool {
        match self {
            Self::Song(s) => s.is_available_offline(cached_song_ids),
            Self::Episode(e) => cached_song_ids.contains(&e.id),
            _ => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumPage {
    pub album: AlbumItem,
    pub songs: Vec<SongItem>,
    #[serde(default)]
    pub other_versions: Vec<AlbumItem>,
    #[serde(default)]
    pub artist_albums: Vec<AlbumItem>,
    #[serde(default)]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodcastPage {
    pub podcast: PodcastItem,
    pub episodes: Vec<EpisodeItem>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub saved: bool,
    #[serde(default)]
    pub continuations: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtistPageResult {
    pub sections: HashMap<String, Vec<MediaItem>>,
    #[serde(default)]
    pub section_browse_ids: HashMap<String, (Option<String>, Option<String>)>,
}

impl ArtistPageResult {
    pub fn library_section(&self) -> Option<&str> {
        self.sections
            .keys()
            .find(|title| {
                self.section_browse_ids
                    .get(*title)
                    .and_then(|(browse, _)| browse.as_deref())
                    .is_some_and(|b| b.starts_with("MPLA"))
            })
            .map(String::as_str)
    }

    pub fn top_tracks_section(&self) -> Option<&str> {
        self.sections
            .iter()
            .find(|(title, items)| {
                self.section_browse_ids
                    .get(*title)
                    .and_then(|(browse, _)| browse.as_deref())
                    .is_some_and(|b| b.starts_with("VLOL"))
                    && !items.is_empty()
                    && items
                        .iter()
                        .all(|item| matches!(item, MediaItem::Song(s) if !s.is_video_song()))
            })
            .map(|(title, _)| title.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SearchFilter {
    Song,
    Video,
    Album,
    Artist,
    FeaturedPlaylist,
    CommunityPlaylist,
    Podcast,
    Episode,
    Profile,
}

impl SearchFilter {
    pub fn all() -> &'static [SearchFilter] {
        &[
            Self::Song,
            Self::Video,
            Self::Album,
            Self::Artist,
            Self::FeaturedPlaylist,
            Self::CommunityPlaylist,
            Self::Podcast,
            Self::Episode,
            Self::Profile,
        ]
    }

    pub fn param_value(self) -> &'static str {
        match self {
            Self::Song => "EgWKAQIIAWoKEAkQBRAKEAMQBA%3D%3D",
            Self::Video => "EgWKAQIQAWoKEAkQChAFEAMQBA%3D%3D",
            Self::Album => "EgWKAQIYAWoKEAkQChAFEAMQBA%3D%3D",
            Self::Artist => "EgWKAQIgAWoKEAkQChAFEAMQBA%3D%3D",
            Self::FeaturedPlaylist => "EgeKAQQoADgBagwQDhAKEAMQBRAJEAQ%3D",
            Self::CommunityPlaylist => "EgeKAQQoAEABagoQAxAEEAoQCRAF",
            Self::Podcast => "EgWKAQJQAWoKEAkQChAFEAMQBA%3D%3D",
            Self::Episode => "EgWKAQJIAWoKEAkQChAFEAMQBA%3D%3D",
            Self::Profile => "EgWKAQJYAWoSEAUQCRADEAQQEBAVEAoQDhAR",
        }
    }

    pub fn filter_available(hide_video_songs: bool, hide_podcasts: bool) -> Vec<SearchFilter> {
        Self::all()
            .iter()
            .copied()
            .filter(|f| {
                !(hide_video_songs && *f == Self::Video)
                    && !(hide_podcasts && matches!(f, Self::Podcast | Self::Episode))
            })
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResultPage {
    pub items: Vec<MediaItem>,
    #[serde(default)]
    pub continuation: Option<String>,
    #[serde(default)]
    pub online_search_failed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchSuggestions {
    pub queries: Vec<String>,
    pub recommended_items: Vec<MediaItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ArtistSource {
    Youtube,
    Itunes,
    Lastfm,
    Custom,
}
