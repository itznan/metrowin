//! Shared domain primitives, validated IDs, typed errors, paging contracts,
//! SQLite Room-68 persistence, DPAPI settings, ZIP backups, and redacted tracing for MetroWin.

#[cfg(not(target_os = "windows"))]
compile_error!("MetroWin is supported on Windows only.");

pub mod backup;
pub mod db;
pub mod error;
pub mod fs_util;
pub mod ids;
pub mod lyrics;
pub mod media;
pub mod paging;
pub mod playback;
pub mod policy;
pub mod redact;
pub mod settings;
pub mod win_dpapi;

pub use backup::{
    BackupManifest, BackupPlatform, export_backup_zip, parse_prism_artist_preferences_xml,
    read_prism_backup_zip, restore_backup_zip,
};
pub use db::history::{
    HistoryAlbumStat, HistoryArtistStat, HistoryBucket, HistoryCursor, HistoryStatGroup,
    HistoryStatsSnapshot, HistorySyncOutcome, RemoteHistoryEntryInput,
};
pub use db::importer::{
    ForeignArtist, ForeignBookmark, ForeignLibrary, ForeignLibraryFamily, ForeignPlay,
    ForeignPlaylist, ForeignSong, ImportReport, detect_foreign_library_family,
    import_metrolist_db_readonly, read_prism_sqlite, require_supported_backup_database_tables,
    require_supported_backup_database_version, snapshot_readonly_copy, validate_sqlite_database,
};
pub use db::library::{
    CachedAudioRecord, HistoryEventRecord, HistoryPlayInput, ImportTrackMatchRecord, LyricsRecord,
    PendingScrobbleRecord, RecognitionHistoryRecord, SongTotals, SpeedDialRecord,
};
pub use db::{CURRENT_SCHEMA_VERSION, MetroDb, open_readonly_sqlite};
pub use error::{ErrorCategory, MetroError, MetroResult};
pub use ids::{
    AccountId, BrowseId, ChannelId, ContinuationToken, LocalDbKey, ParsedYouTubeUrl, PlaylistId,
    PlaylistOccurrenceId, VideoId, extract_listen_together_room_code, is_listen_together_url,
    normalize_metrolist_share_url, parse_youtube_podcast_id, parse_youtube_start_position_ms,
    parse_youtube_url,
};
pub use lyrics::{
    AgentInfo, AgentType, LYRICS_LINE_LOOK_AHEAD_MS, LyricsEntry, LyricsProvider, MlxColors,
    MlxDocument, MlxMeta, MlxSong, MlxSongPart, WordTimestamp, combined_lyrics_offset_ms,
    find_current_line_index, lyrics_position_for_offset, parse_lrc_entries, to_plain_text,
};
pub use media::{
    AccountInfo, AlbumItem, AlbumPage, AlbumTiny, ArtistItem, ArtistPageResult, ArtistSource,
    ArtistTiny, BrowseItem, EpisodeItem, MUSIC_VIDEO_TYPE_LIVE, MUSIC_VIDEO_TYPE_OMV,
    MUSIC_VIDEO_TYPE_PODCAST_EPISODE, MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK,
    MUSIC_VIDEO_TYPE_UNSPECIFIED_VIDEO, MUSIC_VIDEO_TYPE_VIDEO, MediaItem, MetadataOverrides,
    MusicVideoType, PlaybackResume, PlaylistItem, PlaylistOccurrence, PodcastItem, PodcastPage,
    SearchFilter, SearchResultPage, SearchSuggestions, SongDisplayMetadata, SongItem,
    album_total_duration, is_live_type, is_official_video_type, is_uploaded_type, is_video_type,
    parse_music_video_type,
};
pub use paging::{ContinuationOwnership, PageCompletion, Paged, should_load_playlist_page};
pub use playback::{
    AudioQuality, BoxFuture, ContentHints, PlaybackFailureCategory, PlaybackNetworkState,
    PlaybackOutcomeReport, PlaybackResource, PlaybackResourceKind, PlaybackTrackingData,
    PoTokenRequirement, SabrBootstrapInfo, SabrFormatInfo, StreamResolver, matching_live_state,
};
pub use policy::{
    BrowsePageData, BuiltinPlaylist, Chip, HomePageData, HomeSection, HomeSectionLayout,
    RadioQueueChip, RadioQueuePage, SearchSummary, SearchSummaryPage, UserPlaylist,
    build_radio_queue_recommendations, canonical_home_item_id, is_episode_complete,
    is_podcast_browse_id, merge_and_deduplicate_home_sections, podcast_resume_position,
    select_radio_queue_chip, speed_dial_item_id, vary_radio_recommendations,
};
pub use redact::{
    CorrelationId, SecretString, init_tracing, make_tracing_subscriber, redact_sensitive_text,
};
pub use settings::{
    MetroPaths, PortableSetting, PortableSettings, QueueCheckpoint, QueuePositionCheckpoint,
    QueueRepeatMode, QueueStateSnapshot, SECRET_SETTING_KEYS, SettingType, SettingsStore,
};
pub use win_dpapi::{SecretCipher, WINDOWS_SECRET_ENTROPY, platform_secret_cipher};

/// Monotonic backend contract version exposed to future host adapters.
pub const API_VERSION: u32 = 1;
