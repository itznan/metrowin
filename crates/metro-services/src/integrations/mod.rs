pub mod downloads;
pub mod lyrics;
pub mod playlist_import;
pub mod recognition;
pub mod scrobble;

pub use downloads::{
    DownloadQueueEntry, DownloadQueueService, DownloadState, DownloadsConfig,
    validate_existing_download_file,
};
pub use lyrics::{
    LyricsAiCredentials, LyricsConfig, LyricsLookupQuery, LyricsService, ResolvedLyrics,
    romanize_entries_in_place, romanize_kana,
};
pub use playlist_import::{
    CsvColumnMapping, ImportSourceType, ImportedTrack, MatchConfidence, ParsedPlaylist,
    PlaylistImportConfig, PlaylistImportOutcome, PlaylistImportService, PlaylistMatchReport,
    ResolvedImportTrack, SourceProviderCredentials, decode_text_bytes, guess_csv_mapping,
    parse_amazon_music_json_or_html, parse_apple_music_html_or_json, parse_csv_playlist,
    parse_deezer_json, parse_json_playlist, parse_m3u_playlist, parse_spotify_html_or_json,
    parse_tidal_html_or_json, parse_universal_playlist,
};
pub use recognition::{
    RecognitionConfig, RecognitionOutcome, RecognitionRequest, RecognitionService,
    generate_shazam_signature, parse_shazam_response,
};
pub use scrobble::{
    DEFAULT_LASTFM_API_URL, DEFAULT_LISTENBRAINZ_API_ROOT, LastFmCredentials,
    ListenBrainzCredentials, ScrobbleBatchReport, ScrobbleConfig, ScrobbleFailureDisposition,
    ScrobbleProvider, ScrobbleService, lastfm_error_disposition, md5_hex, next_scrobble_attempt_ms,
    normalize_listenbrainz_api_root, scrobble_status_disposition, sign_lastfm_params,
};

pub(crate) fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if (crc & 1) != 0 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}
