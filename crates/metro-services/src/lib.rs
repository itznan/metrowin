//! Transport-neutral application facade and backend services entrypoint.

pub mod cache_policy;
pub mod history;
pub mod integrations;
pub mod library;
pub mod queue;

pub use cache_policy::{
    CachePolicyService, CacheUsageSummary, KIND_CACHE, KIND_DOWNLOAD, MINIMUM_AUDIO_BYTES,
    QUARANTINED_DOWNLOAD_LOCATION, SONG_CACHE_LIMITS_MB, audio_cache_budget,
    cache_allocation_bytes, can_write_audio_chunk, image_cache_limit_options,
    is_complete_audio_download, is_quarantined_download, rebased_audio_path, safe_audio_file_id,
    should_keep_download_instead_of_cache, song_cache_limit_index, storage_usage_fraction,
};
pub use history::HistoryService;
pub use integrations::{
    CsvColumnMapping, DEFAULT_LASTFM_API_URL, DEFAULT_LISTENBRAINZ_API_ROOT, DownloadQueueEntry,
    DownloadQueueService, DownloadState, DownloadsConfig, ImportSourceType, ImportedTrack,
    LastFmCredentials, ListenBrainzCredentials, LyricsAiCredentials, LyricsConfig,
    LyricsLookupQuery, LyricsService, MatchConfidence, ParsedPlaylist, PlaylistImportConfig,
    PlaylistImportOutcome, PlaylistImportService, PlaylistMatchReport, RecognitionConfig,
    RecognitionOutcome, RecognitionRequest, RecognitionService, ResolvedImportTrack,
    ResolvedLyrics, ScrobbleBatchReport, ScrobbleConfig, ScrobbleFailureDisposition,
    ScrobbleProvider, ScrobbleService, SourceProviderCredentials, decode_text_bytes,
    generate_shazam_signature, guess_csv_mapping, lastfm_error_disposition, md5_hex,
    next_scrobble_attempt_ms, normalize_listenbrainz_api_root, parse_amazon_music_json_or_html,
    parse_apple_music_html_or_json, parse_csv_playlist, parse_deezer_json, parse_json_playlist,
    parse_m3u_playlist, parse_shazam_response, parse_spotify_html_or_json,
    parse_tidal_html_or_json, parse_universal_playlist, romanize_entries_in_place, romanize_kana,
    scrobble_status_disposition, sign_lastfm_params, validate_existing_download_file,
};
pub use library::{
    BookmarkMutationTracker, BookmarkSnapshot, LibraryDeletionTracker, LibraryService,
    RemoteLibraryBatch,
};
pub use queue::{QueueRadioContext, QueueService};

use metro_core::{
    API_VERSION, CorrelationId, MetroDb, MetroError, MetroResult, SecretString, SettingsStore,
};
use metro_yt::{InnerTubeClient, ProviderStatus, probe_provider_status};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

/// Versioned runtime metadata returned to any host transport or CLI runner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendInfo {
    pub api_version: u32,
    pub crate_version: &'static str,
    pub provider: ProviderStatus,
}

/// Root backend handle owning cancellation lifecycle and transport-free use cases.
#[derive(Debug, Clone)]
pub struct MetroBackend {
    shutdown: CancellationToken,
}

impl Default for MetroBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl MetroBackend {
    pub fn new() -> Self {
        Self {
            shutdown: CancellationToken::new(),
        }
    }

    pub fn new_correlation_id(&self) -> CorrelationId {
        CorrelationId::next()
    }

    pub fn cancellation_token(&self) -> CancellationToken {
        self.shutdown.child_token()
    }

    pub fn shutdown(&self) {
        self.shutdown.cancel();
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.is_cancelled()
    }

    pub fn info(&self, youtube_cookie: Option<&SecretString>) -> MetroResult<BackendInfo> {
        if self.is_shutdown() {
            return Err(MetroError::Cancelled);
        }
        let corr_id = self.new_correlation_id();
        let provider = probe_provider_status(corr_id, youtube_cookie)?;
        Ok(BackendInfo {
            api_version: API_VERSION,
            crate_version: env!("CARGO_PKG_VERSION"),
            provider,
        })
    }

    pub fn library_service(
        &self,
        db: MetroDb,
        client: Option<Arc<InnerTubeClient>>,
    ) -> LibraryService {
        LibraryService::new(db, client)
    }

    pub fn queue_service(&self, settings: Arc<Mutex<SettingsStore>>) -> QueueService {
        QueueService::new(settings)
    }

    pub fn history_service(
        &self,
        db: MetroDb,
        client: Option<Arc<InnerTubeClient>>,
    ) -> HistoryService {
        HistoryService::new(db, client)
    }

    pub fn cache_policy_service(&self, db: MetroDb) -> CachePolicyService {
        CachePolicyService::new(db)
    }

    pub fn lyrics_service(&self, db: MetroDb, http: Client, config: LyricsConfig) -> LyricsService {
        LyricsService::new(db, http, config)
    }

    pub fn scrobble_service(
        &self,
        db: MetroDb,
        http: Client,
        config: ScrobbleConfig,
    ) -> ScrobbleService {
        ScrobbleService::new(db, http, config)
    }

    pub fn playlist_import_service(
        &self,
        db: MetroDb,
        yt_client: Option<Arc<InnerTubeClient>>,
        config: PlaylistImportConfig,
    ) -> MetroResult<PlaylistImportService> {
        PlaylistImportService::new(db, yt_client, config)
    }

    pub fn download_queue_service(
        &self,
        db: MetroDb,
        settings: Arc<Mutex<SettingsStore>>,
        downloads_dir: PathBuf,
        config: DownloadsConfig,
    ) -> MetroResult<DownloadQueueService> {
        DownloadQueueService::new(db, settings, downloads_dir, config)
    }

    pub fn recognition_service(
        &self,
        db: MetroDb,
        config: RecognitionConfig,
    ) -> MetroResult<RecognitionService> {
        RecognitionService::new(db, config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn backend_respects_cancellation_and_redacts_secrets() {
        let backend = MetroBackend::new();
        let child = backend.cancellation_token();
        assert!(!child.is_cancelled());

        let cookie = SecretString::new("SAPISID=secret-token-value");
        let info = backend.info(Some(&cookie)).expect("backend info ok");
        assert_eq!(info.api_version, 1);
        assert!(info.provider.authenticated);

        let serialized = serde_json::to_string(&info).expect("json");
        assert!(!serialized.contains("secret-token-value"));

        backend.shutdown();
        assert!(child.is_cancelled());
        assert!(matches!(backend.info(None), Err(MetroError::Cancelled)));
    }
}
