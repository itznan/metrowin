use crate::comparison::{ComparisonConfig, ComparisonReport, compare_fixture_outputs};
use crate::protocol::{HostEvent, HostEventEnvelope, HostRequest, HostResponse, method_slice};
use crate::slices::{BackendOwner, MigrationSlice, SliceOwnershipManager};
use crate::ytdlp::YtDlpStreamResolver;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use metro_core::{
    AudioQuality, BrowseId, ChannelId, ContentHints, HistoryPlayInput, LocalDbKey, MetroDb,
    MetroError, MetroResult, PlaybackNetworkState, PlaybackOutcomeReport, PlaylistId,
    PlaylistOccurrenceId, QueueRepeatMode, RemoteHistoryEntryInput, SearchFilter, SecretString,
    SettingsStore, SongItem, StreamResolver, VideoId,
};
use metro_services::{
    CachePolicyService, DownloadQueueService, DownloadsConfig, HistoryService, LibraryService,
    LyricsConfig, LyricsLookupQuery, LyricsService, MetroBackend, PlaylistImportConfig,
    PlaylistImportService, QueueRadioContext, QueueService, RecognitionConfig, RecognitionRequest,
    RecognitionService, ScrobbleConfig, ScrobbleService,
};
use metro_yt::{AuthCredentials, InnerTubeClient};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tokio::sync::{Mutex as AsyncMutex, broadcast};
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub struct HostAdapterConfig {
    pub downloads_dir: PathBuf,
    pub comparison: ComparisonConfig,
    pub lyrics: LyricsConfig,
    pub scrobble: ScrobbleConfig,
    pub playlist_import: PlaylistImportConfig,
    pub downloads: DownloadsConfig,
    pub recognition: RecognitionConfig,
}

impl HostAdapterConfig {
    pub fn with_downloads_dir(downloads_dir: PathBuf) -> Self {
        Self {
            downloads_dir,
            comparison: ComparisonConfig::default(),
            lyrics: LyricsConfig::default(),
            scrobble: ScrobbleConfig::default(),
            playlist_import: PlaylistImportConfig::default(),
            downloads: DownloadsConfig::default(),
            recognition: RecognitionConfig::default(),
        }
    }
}

/// Thin Phase 8 host adapter converting host requests into backend use cases without
/// duplicating business logic, while enforcing single-owner slice parity flags and rollback.
pub struct HostAdapter {
    backend: MetroBackend,
    ownership: SliceOwnershipManager,
    settings: Arc<Mutex<SettingsStore>>,
    comparison: RwLock<ComparisonConfig>,
    yt_client: Arc<InnerTubeClient>,
    stream_resolver: Arc<dyn StreamResolver>,
    library: LibraryService,
    queue: QueueService,
    history: HistoryService,
    cache_policy: CachePolicyService,
    lyrics: LyricsService,
    scrobble: ScrobbleService,
    playlist_import: PlaylistImportService,
    downloads: DownloadQueueService,
    recognition: RecognitionService,
    inflight: Arc<AsyncMutex<HashMap<String, CancellationToken>>>,
    events_tx: broadcast::Sender<HostEventEnvelope>,
    event_seq: AtomicU64,
}

impl std::fmt::Debug for HostAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostAdapter")
            .field("ownership", &self.ownership)
            .finish_non_exhaustive()
    }
}

impl HostAdapter {
    pub fn new(
        db: MetroDb,
        settings: Arc<Mutex<SettingsStore>>,
        yt_client: Arc<InnerTubeClient>,
        stream_resolver: Option<Arc<dyn StreamResolver>>,
        config: HostAdapterConfig,
    ) -> MetroResult<Self> {
        let backend = MetroBackend::new();
        let ownership = {
            let store = settings
                .lock()
                .map_err(|_| MetroError::Storage("settings store lock poisoned".to_owned()))?;
            SliceOwnershipManager::load(&store)
        };
        let resolver: Arc<dyn StreamResolver> = match stream_resolver {
            Some(r) => r,
            None => Arc::new(YtDlpStreamResolver),
        };
        let http = Client::new();
        let library = backend.library_service(db.clone(), Some(Arc::clone(&yt_client)));
        let queue = backend.queue_service(Arc::clone(&settings));
        let history = backend.history_service(db.clone(), Some(Arc::clone(&yt_client)));
        let cache_policy = backend.cache_policy_service(db.clone());
        let lyrics = backend.lyrics_service(db.clone(), http.clone(), config.lyrics);
        let scrobble = backend.scrobble_service(db.clone(), http, config.scrobble);
        let playlist_import = backend.playlist_import_service(
            db.clone(),
            Some(Arc::clone(&yt_client)),
            config.playlist_import,
        )?;
        let downloads = backend.download_queue_service(
            db.clone(),
            Arc::clone(&settings),
            config.downloads_dir,
            config.downloads,
        )?;
        let recognition = backend.recognition_service(db, config.recognition)?;

        let (events_tx, _) = broadcast::channel(256);
        let adapter = Self {
            backend,
            ownership,
            settings,
            comparison: RwLock::new(config.comparison),
            yt_client,
            stream_resolver: resolver,
            library,
            queue,
            history,
            cache_policy,
            lyrics,
            scrobble,
            playlist_import,
            downloads,
            recognition,
            inflight: Arc::new(AsyncMutex::new(HashMap::new())),
            events_tx,
            event_seq: AtomicU64::new(1),
        };
        adapter.emit_event(HostEvent::BackendReady {
            api_version: metro_core::API_VERSION,
            ownership: adapter.ownership.snapshot(),
        });
        Ok(adapter)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<HostEventEnvelope> {
        self.events_tx.subscribe()
    }

    pub fn ownership_snapshot(&self) -> BTreeMap<MigrationSlice, BackendOwner> {
        self.ownership.snapshot()
    }

    pub fn is_shutdown(&self) -> bool {
        self.backend.is_shutdown()
    }

    fn emit_event(&self, event: HostEvent) {
        let seq = self.event_seq.fetch_add(1, Ordering::Relaxed);
        let _ = self.events_tx.send(HostEventEnvelope { seq, event });
    }

    /// Cancels all active requests and marks the adapter shut down.
    pub async fn shutdown(&self) {
        self.backend.shutdown();
        let mut guard = self.inflight.lock().await;
        for (_, tok) in guard.drain() {
            tok.cancel();
        }
        drop(guard);
        self.emit_event(HostEvent::ShutdownCompleted);
    }

    /// Dispatches one host request through slice ownership enforcement, per-request cancellation,
    /// typed error mapping, and event relay.
    pub async fn dispatch(&self, req: HostRequest) -> HostResponse {
        let corr_id = self.backend.new_correlation_id();
        if self.backend.is_shutdown() && req.method != "system.info" {
            return HostResponse::err(req.id, corr_id, &MetroError::Cancelled);
        }

        // Control plane bypasses request token registration when managing cancellation/shutdown itself.
        if req.method == "system.cancel" {
            return match self.handle_cancel(&req.params).await {
                Ok(val) => HostResponse::ok(req.id, corr_id, val),
                Err(err) => HostResponse::err(req.id, corr_id, &err),
            };
        }
        if req.method == "system.shutdown" {
            self.shutdown().await;
            return HostResponse::ok(req.id, corr_id, json!({"shutting_down": true}));
        }

        let token = self.backend.cancellation_token();
        self.inflight
            .lock()
            .await
            .insert(req.id.clone(), token.clone());

        let outcome = tokio::select! {
            () = token.cancelled() => Err(MetroError::Cancelled),
            res = self.dispatch_inner(&req.method, req.params, &token) => res,
        };

        self.inflight.lock().await.remove(&req.id);
        match outcome {
            Ok(val) => HostResponse::ok(req.id, corr_id, val),
            Err(err) => HostResponse::err(req.id, corr_id, &err),
        }
    }

    async fn handle_cancel(&self, params: &Value) -> MetroResult<Value> {
        #[derive(Deserialize)]
        struct Params {
            request_id: String,
        }
        let p: Params = decode_params(params)?;
        let cancelled = if let Some(tok) = self.inflight.lock().await.get(&p.request_id) {
            tok.cancel();
            true
        } else {
            false
        };
        Ok(json!({ "cancelled": cancelled }))
    }

    async fn dispatch_inner(
        &self,
        method: &str,
        params: Value,
        cancel: &CancellationToken,
    ) -> MetroResult<Value> {
        if let Some(slice) = method_slice(method) {
            self.ownership.require_rust(slice)?;
        }

        match method {
            "system.info" => self.handle_system_info().await,
            "system.ownership.list" => serialize_ok(self.ownership.snapshot()),
            "system.ownership.set" => self.handle_set_ownership(params),
            "system.comparison.set_enabled" => self.handle_set_comparison_enabled(params),
            "system.comparison.run" => self.handle_comparison(params),

            // ---- Slice 1: LocalReadOnly ----
            "local.get_song" => {
                #[derive(Deserialize)]
                struct P {
                    id: VideoId,
                }
                let p: P = decode_params(&params)?;
                serialize_ok(self.library.get_song(p.id).await?)
            }
            "local.list_library_songs" => serialize_ok(self.library.list_library_songs().await?),
            "local.list_bookmarked_artists" => {
                serialize_ok(self.library.list_bookmarked_artists().await?)
            }
            "local.list_bookmarked_albums" => {
                serialize_ok(self.library.list_bookmarked_albums().await?)
            }
            "local.list_bookmarked_playlists" => {
                serialize_ok(self.library.list_bookmarked_playlists().await?)
            }
            "local.search_offline" => {
                #[derive(Deserialize)]
                struct P {
                    query: String,
                }
                let p: P = decode_params(&params)?;
                serialize_ok(self.library.search_offline_media(p.query, None).await?)
            }
            "local.recent_history" => {
                #[derive(Deserialize)]
                struct P {
                    limit: usize,
                }
                let p: P = decode_params(&params)?;
                serialize_ok(self.history.recent_history(p.limit).await?)
            }
            "local.queue.restore" => serialize_ok(self.queue.restore()?),
            "local.cache.usage" => serialize_ok(self.cache_policy.usage_summary().await?),
            "local.lyrics.get" => {
                #[derive(Deserialize)]
                struct P {
                    song_id: String,
                }
                let p: P = decode_params(&params)?;
                serialize_ok(self.lyrics.get_cached(&p.song_id).await?)
            }

            // ---- Slice 2: SearchAndBrowse ----
            "browse.search_filtered" => {
                #[derive(Deserialize)]
                struct P {
                    query: String,
                    filter: SearchFilter,
                }
                let p: P = decode_params(&params)?;
                let page = self
                    .yt_client
                    .search_filtered(&p.query, p.filter, None, false, cancel)
                    .await?;
                serialize_ok(page)
            }
            "browse.search_suggestions" => {
                #[derive(Deserialize)]
                struct P {
                    query: String,
                }
                let p: P = decode_params(&params)?;
                let sugg = self
                    .yt_client
                    .search_suggestions(&p.query, false, cancel)
                    .await?;
                serialize_ok(sugg)
            }
            "browse.home" => {
                serialize_ok(self.yt_client.fetch_home_page(None, None, cancel).await?)
            }
            "browse.artist" => {
                #[derive(Deserialize)]
                struct P {
                    id: ChannelId,
                }
                let p: P = decode_params(&params)?;
                serialize_ok(self.yt_client.get_artist(&p.id, false, cancel).await?)
            }
            "browse.album" => {
                #[derive(Deserialize)]
                struct P {
                    id: BrowseId,
                    #[serde(default)]
                    load_all_pages: bool,
                }
                let p: P = decode_params(&params)?;
                serialize_ok(
                    self.yt_client
                        .get_album(&p.id, p.load_all_pages, cancel)
                        .await?,
                )
            }
            "browse.playlist" => {
                #[derive(Deserialize)]
                struct P {
                    id: PlaylistId,
                }
                let p: P = decode_params(&params)?;
                let (header, page) = self.yt_client.get_playlist_page(&p.id, cancel).await?;
                serialize_ok(json!({ "header": header, "page": page }))
            }
            "browse.podcast" => {
                #[derive(Deserialize)]
                struct P {
                    id: BrowseId,
                }
                let p: P = decode_params(&params)?;
                serialize_ok(
                    self.yt_client
                        .get_podcast(&p.id, &[], false, cancel)
                        .await?,
                )
            }

            // ---- Slice 3: LibraryWrites ----
            "library.upsert_song" => {
                #[derive(Deserialize)]
                struct P {
                    song: SongItem,
                }
                let p: P = decode_params(&params)?;
                self.library.upsert_song(p.song).await?;
                Ok(json!({ "updated": true }))
            }
            "library.set_song_liked" => {
                #[derive(Deserialize)]
                struct P {
                    id: VideoId,
                    liked: bool,
                }
                let p: P = decode_params(&params)?;
                let changed = self.library.set_song_liked(p.id, p.liked).await?;
                Ok(json!({ "changed": changed }))
            }
            "library.create_local_playlist" => {
                #[derive(Deserialize)]
                struct P {
                    id: PlaylistId,
                    name: String,
                    #[serde(default)]
                    description: Option<String>,
                }
                let p: P = decode_params(&params)?;
                self.library
                    .create_local_playlist(p.id, p.name, p.description)
                    .await?;
                Ok(json!({ "created": true }))
            }
            "library.append_playlist_songs" => {
                #[derive(Deserialize)]
                struct SongWithOcc {
                    song: SongItem,
                    #[serde(default)]
                    set_video_id: Option<PlaylistOccurrenceId>,
                }
                #[derive(Deserialize)]
                struct P {
                    playlist_id: PlaylistId,
                    songs: Vec<SongWithOcc>,
                }
                let p: P = decode_params(&params)?;
                let pairs = p
                    .songs
                    .into_iter()
                    .map(|x| (x.song, x.set_video_id))
                    .collect();
                let keys = self
                    .library
                    .append_playlist_songs(p.playlist_id, pairs)
                    .await?;
                serialize_ok(keys)
            }
            "library.move_playlist_occurrence" => {
                #[derive(Deserialize)]
                struct P {
                    playlist_id: PlaylistId,
                    mapping_id: LocalDbKey,
                    #[serde(default)]
                    successor_mapping_id: Option<LocalDbKey>,
                }
                let p: P = decode_params(&params)?;
                self.library
                    .move_playlist_occurrence(p.playlist_id, p.mapping_id, p.successor_mapping_id)
                    .await?;
                Ok(json!({ "moved": true }))
            }
            "library.record_play" => {
                #[derive(Deserialize)]
                struct P {
                    song: SongItem,
                    played_at_ms: i64,
                    play_time_ms: i64,
                    play_time_known: bool,
                    source: String,
                    #[serde(default)]
                    remote_feedback_token: Option<String>,
                }
                let p: P = decode_params(&params)?;
                let row_id = self
                    .history
                    .record_play(HistoryPlayInput {
                        song: p.song,
                        played_at_ms: p.played_at_ms,
                        play_time_ms: p.play_time_ms,
                        play_time_known: p.play_time_known,
                        source: p.source,
                        remote_feedback_token: p.remote_feedback_token,
                    })
                    .await?;
                Ok(json!({ "event_id": row_id }))
            }
            "library.sync_remote_history" => {
                #[derive(Deserialize)]
                struct P {
                    entries: Vec<RemoteHistoryEntryInput>,
                    #[serde(default)]
                    account_key: Option<String>,
                    #[serde(default)]
                    local_tz_offset_secs: i32,
                }
                let p: P = decode_params(&params)?;
                let out = self
                    .history
                    .sync_remote_history(p.entries, p.account_key, p.local_tz_offset_secs, cancel)
                    .await?;
                serialize_ok(out)
            }
            "library.queue.commit" => {
                #[derive(Deserialize, Default)]
                struct RadioParams {
                    #[serde(default)]
                    queue_title: Option<String>,
                    #[serde(default)]
                    radio_seed_song_id: Option<String>,
                    #[serde(default)]
                    radio_playlist_id: Option<String>,
                    #[serde(default)]
                    radio_params: Option<String>,
                }
                #[derive(Deserialize)]
                struct P {
                    original_items: Vec<SongItem>,
                    original_indices: Vec<usize>,
                    #[serde(default)]
                    current_index: Option<usize>,
                    #[serde(default)]
                    is_shuffled: bool,
                    #[serde(default)]
                    position_ms: i64,
                    #[serde(default)]
                    repeat_mode: QueueRepeatMode,
                    #[serde(default)]
                    radio: RadioParams,
                }
                let p: P = decode_params(&params)?;
                let snap = self.queue.commit_queue_state(
                    &p.original_items,
                    p.original_indices,
                    p.current_index,
                    p.is_shuffled,
                    p.position_ms,
                    p.repeat_mode,
                    QueueRadioContext {
                        queue_title: p.radio.queue_title,
                        radio_seed_song_id: p.radio.radio_seed_song_id,
                        radio_playlist_id: p.radio.radio_playlist_id,
                        radio_params: p.radio.radio_params,
                    },
                )?;
                serialize_ok(snap)
            }
            "library.queue.update_position" => {
                #[derive(Deserialize)]
                struct P {
                    revision: String,
                    position_ms: i64,
                    #[serde(default)]
                    current_index: Option<usize>,
                    #[serde(default)]
                    repeat_mode: QueueRepeatMode,
                }
                let p: P = decode_params(&params)?;
                self.queue.update_position(
                    &p.revision,
                    p.position_ms,
                    p.current_index,
                    p.repeat_mode,
                )?;
                Ok(json!({ "updated": true }))
            }

            // ---- Slice 4: SessionAuth ----
            "session.status" => {
                let snap = self.yt_client.snapshot().await;
                Ok(json!({
                    "authenticated": snap.has_sap_cookie_auth(),
                    "generation": snap.generation,
                    "has_visitor_data": snap.effective_visitor_data().is_some(),
                    "use_login_for_browse": snap.use_login_for_browse,
                }))
            }
            "session.replace" => {
                #[derive(Deserialize)]
                struct P {
                    #[serde(default)]
                    cookie: Option<String>,
                    #[serde(default)]
                    visitor_data: Option<String>,
                    #[serde(default)]
                    data_sync_id: Option<String>,
                    #[serde(default)]
                    auth_user: Option<String>,
                    #[serde(default)]
                    use_login_for_browse: bool,
                }
                let p: P = decode_params(&params)?;
                let creds = match p.cookie {
                    Some(c) => Some(AuthCredentials::new(
                        c,
                        p.visitor_data.as_deref(),
                        p.data_sync_id.as_deref(),
                        p.auth_user.as_deref(),
                    )?),
                    None => None,
                };
                let snap = self
                    .yt_client
                    .replace_session(
                        creds,
                        p.visitor_data.map(SecretString::new),
                        p.use_login_for_browse,
                    )
                    .await;
                let authed = snap.has_sap_cookie_auth();
                self.emit_event(HostEvent::AccountSessionChanged {
                    authenticated: authed,
                    generation: snap.generation,
                });
                Ok(json!({
                    "authenticated": authed,
                    "generation": snap.generation,
                }))
            }
            "session.clear" => {
                let snap = self.yt_client.replace_session(None, None, false).await;
                self.emit_event(HostEvent::AccountSessionChanged {
                    authenticated: false,
                    generation: snap.generation,
                });
                Ok(json!({ "authenticated": false, "generation": snap.generation }))
            }
            "session.account_info" => {
                let info = self.yt_client.fetch_account_info(cancel).await?;
                serialize_ok(info)
            }

            // ---- Slice 5: StreamResolution ----
            "stream.resolve" => {
                #[derive(Deserialize)]
                struct P {
                    video_id: VideoId,
                    #[serde(default)]
                    hints: ContentHints,
                    #[serde(default)]
                    quality: AudioQuality,
                    #[serde(default)]
                    source_song: Option<SongItem>,
                    #[serde(default)]
                    refresh: bool,
                }
                let p: P = decode_params(&params)?;
                let resource = if p.refresh {
                    self.stream_resolver
                        .refresh(
                            &p.video_id,
                            p.hints,
                            p.quality,
                            p.source_song.as_ref(),
                            cancel,
                        )
                        .await?
                } else {
                    self.stream_resolver
                        .resolve(
                            &p.video_id,
                            p.hints,
                            p.quality,
                            p.source_song.as_ref(),
                            cancel,
                        )
                        .await?
                };
                self.emit_event(HostEvent::StreamResolved {
                    video_id: p.video_id,
                    resource_kind: resource.kind.clone(),
                });
                serialize_ok(resource)
            }
            "stream.invalidate_network" => {
                #[derive(Deserialize)]
                struct P {
                    scope: String,
                    connected: bool,
                    is_cellular: bool,
                }
                let p: P = decode_params(&params)?;
                let net = PlaybackNetworkState::new(p.scope, p.connected, p.is_cellular)?;
                self.stream_resolver.invalidate_network_scope(net).await;
                Ok(json!({ "invalidated": true }))
            }
            "stream.report_playback_outcome" => {
                #[derive(Deserialize)]
                struct P {
                    report: PlaybackOutcomeReport,
                }
                let p: P = decode_params(&params)?;
                let vid = p.report.video_id.clone();
                self.stream_resolver.report_playback_failure(p.report).await;
                self.emit_event(HostEvent::PlaybackOutcomeRecorded {
                    video_id: vid,
                    reported_to_youtube: false,
                });
                Ok(json!({ "recorded": true }))
            }

            // ---- Slice 6: Integrations ----
            "integration.lyrics.fetch" => {
                #[derive(Deserialize)]
                struct P {
                    query: LyricsLookupQuery,
                    #[serde(default)]
                    force_refresh: bool,
                    now_ms: i64,
                }
                let p: P = decode_params(&params)?;
                serialize_ok(
                    self.lyrics
                        .fetch_or_load(&p.query, p.force_refresh, p.now_ms, cancel)
                        .await?,
                )
            }
            "integration.scrobble.flush" => {
                #[derive(Deserialize)]
                struct P {
                    now_ms: i64,
                }
                let p: P = decode_params(&params)?;
                let report = self
                    .scrobble
                    .flush_pending_scrobbles(p.now_ms, cancel)
                    .await?;
                self.emit_event(HostEvent::ScrobbleFlushed {
                    report: report.clone(),
                });
                serialize_ok(report)
            }
            "integration.import.parse" => {
                #[derive(Deserialize)]
                struct P {
                    text: String,
                    #[serde(default)]
                    hint_name: Option<String>,
                }
                let p: P = decode_params(&params)?;
                serialize_ok(
                    self.playlist_import
                        .parse_bytes(p.text.as_bytes(), p.hint_name.as_deref())?,
                )
            }
            "integration.downloads.recover" => serialize_ok(self.downloads.recover_queue()?),
            "integration.recognition.recognize" => {
                #[derive(Deserialize)]
                struct P {
                    pcm_base64: String,
                    user_initiated: bool,
                    locale_hl: String,
                    locale_gl: String,
                }
                let p: P = decode_params(&params)?;
                let pcm = STANDARD
                    .decode(p.pcm_base64.trim())
                    .map_err(|e| MetroError::Decode(format!("invalid base64 PCM: {e}")))?;
                let req = RecognitionRequest {
                    pcm_i16_le: pcm,
                    user_initiated: p.user_initiated,
                    locale_hl: p.locale_hl,
                    locale_gl: p.locale_gl,
                    timestamp_secs: None,
                };
                serialize_ok(self.recognition.recognize(&req, cancel).await?)
            }

            _ => Err(MetroError::InvalidInput(format!(
                "unknown host method '{method}'"
            ))),
        }
    }

    async fn handle_system_info(&self) -> MetroResult<Value> {
        let info = self.backend.info(None)?;
        let snap = self.yt_client.snapshot().await;
        let cmp_enabled = self
            .comparison
            .read()
            .expect("comparison config lock")
            .dev_enabled;
        Ok(json!({
            "backend": info,
            "ownership": self.ownership.snapshot(),
            "session_authenticated": snap.has_sap_cookie_auth(),
            "dev_comparison_enabled": cmp_enabled,
        }))
    }

    fn handle_set_ownership(&self, params: Value) -> MetroResult<Value> {
        #[derive(Deserialize)]
        struct P {
            slice: MigrationSlice,
            owner: BackendOwner,
        }
        let p: P = decode_params(&params)?;
        let report = self.ownership.set_owner(&self.settings, p.slice, p.owner)?;
        self.emit_event(HostEvent::SliceOwnershipChanged {
            slice: report.slice,
            owner: report.owner,
            cascaded_rollbacks: report.cascaded_rollbacks.clone(),
        });
        serialize_ok(report)
    }

    fn handle_set_comparison_enabled(&self, params: Value) -> MetroResult<Value> {
        #[derive(Deserialize)]
        struct P {
            enabled: bool,
        }
        let p: P = decode_params(&params)?;
        self.comparison
            .write()
            .expect("comparison config lock")
            .dev_enabled = p.enabled;
        Ok(json!({ "dev_comparison_enabled": p.enabled }))
    }

    fn handle_comparison(&self, params: Value) -> MetroResult<Value> {
        #[derive(Deserialize)]
        struct P {
            method: String,
            kotlin_fixture: Value,
            rust_output: Value,
        }
        let p: P = decode_params(&params)?;
        let cfg = self
            .comparison
            .read()
            .expect("comparison config lock")
            .clone();
        let report: ComparisonReport =
            compare_fixture_outputs(&cfg, &p.method, &p.kotlin_fixture, &p.rust_output)?;
        self.emit_event(HostEvent::ComparisonChecked {
            method: report.method.clone(),
            matched: report.matched,
            diff_count: report.diffs.len(),
        });
        serialize_ok(report)
    }
}

fn decode_params<T: serde::de::DeserializeOwned>(params: &Value) -> MetroResult<T> {
    let target = if params.is_null() {
        json!({})
    } else {
        params.clone()
    };
    serde_json::from_value(target)
        .map_err(|e| MetroError::InvalidInput(format!("invalid host request params: {e}")))
}

fn serialize_ok<T: serde::Serialize>(val: T) -> MetroResult<Value> {
    serde_json::to_value(val).map_err(|e| MetroError::Decode(format!("serialize host result: {e}")))
}
