use metro_core::win_dpapi::platform_secret_cipher;
use metro_core::{
    AlbumTiny, ArtistTiny, BoxFuture, BrowseId, ChannelId, ContentHints, ErrorCategory, MetroDb,
    MetroPaths, MetroResult, PlaybackNetworkState, PlaybackResource, PlaybackResourceKind,
    PoTokenRequirement, SettingsStore, SongItem, StreamResolver, VideoId,
};
use metro_host::{
    BackendOwner, HostAdapter, HostAdapterConfig, HostEvent, HostRequest, HostResponse,
    HostWireFrame, MigrationSlice, run_ndjson_loop,
};
use metro_yt::{HttpTransportConfig, InnerTubeClient, InnerTubeEndpoints, YouTubeLocale};
use serde_json::json;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn sample_song(id: &str, title: &str) -> SongItem {
    SongItem {
        id: VideoId::new(id).expect("vid"),
        title: title.to_owned(),
        thumbnail: None,
        artists: vec![ArtistTiny {
            id: Some(ChannelId::new("UC_phase8_art").expect("cid")),
            name: "Phase8 Artist".to_owned(),
            thumbnail: None,
        }],
        album: Some(AlbumTiny {
            id: Some(BrowseId::new("MPREb_phase8_alb").expect("aid")),
            name: "Phase8 Album".to_owned(),
        }),
        duration_secs: Some(180),
        is_explicit: false,
        explicitness: Some(false),
        endpoint_params: None,
        library_add_token: None,
        library_remove_token: None,
        music_video_type: None,
        is_uploaded: false,
        is_local: false,
        upload_entity_id: None,
        occurrence: Default::default(),
        podcast_id: None,
        year: Some(2026),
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
    }
}

#[derive(Debug, Default)]
struct StubResolver {
    failure_reports: AtomicUsize,
}

impl StreamResolver for StubResolver {
    fn resolve<'a>(
        &'a self,
        video_id: &'a VideoId,
        _hints: ContentHints,
        _quality: metro_core::AudioQuality,
        _source_song: Option<&'a SongItem>,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, MetroResult<PlaybackResource>> {
        let vid = video_id.clone();
        Box::pin(async move {
            Ok(PlaybackResource {
                video_id: vid,
                kind: PlaybackResourceKind::Direct {
                    url: "https://rr1---sn.googlevideo.com/videoplayback?id=ok".to_owned(),
                },
                headers: Default::default(),
                required_po_token: PoTokenRequirement::None,
                expires_at_ms: Some(9_999_999),
                loudness_db: None,
                perceptual_loudness_db: None,
                content_length_bytes: Some(123_456),
                itag: Some(140),
                mime_type: Some("audio/mp4".to_owned()),
                codecs: None,
                bitrate: Some(128_000),
                sample_rate: Some(44_100),
                duration_secs: Some(180),
                is_live: false,
                cache_eligible: true,
                require_bounded_range: true,
                use_range_chunks: false,
                range_chunk_size_bytes: 1_048_576,
                video_url: None,
                video_width: None,
                video_height: None,
                video_itag: None,
                video_mime_type: None,
                video_codecs: None,
                video_bitrate: None,
                client_name: "ANDROID_VR".to_owned(),
                profile_id: "android_vr".to_owned(),
                playback_tracking: None,
                counterpart_video_id: None,
                counterpart_source: None,
            })
        })
    }

    fn refresh<'a>(
        &'a self,
        video_id: &'a VideoId,
        hints: ContentHints,
        quality: metro_core::AudioQuality,
        source_song: Option<&'a SongItem>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, MetroResult<PlaybackResource>> {
        self.resolve(video_id, hints, quality, source_song, cancel)
    }

    fn resolve_remote<'a>(
        &'a self,
        video_id: &'a VideoId,
        hints: ContentHints,
        quality: metro_core::AudioQuality,
        source_song: Option<&'a SongItem>,
        _refresh: bool,
        _excluded_profiles: &'a [String],
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, MetroResult<PlaybackResource>> {
        self.resolve(video_id, hints, quality, source_song, cancel)
    }

    fn clear_playback_failures<'a>(&'a self, _video_id: &'a VideoId) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn invalidate_network_scope<'a>(&'a self, _state: PlaybackNetworkState) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }

    fn invalidate_attestation(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }

    fn report_playback_failure(
        &self,
        _report: metro_core::PlaybackOutcomeReport,
    ) -> BoxFuture<'_, ()> {
        self.failure_reports.fetch_add(1, Ordering::Relaxed);
        Box::pin(async {})
    }

    fn report_playback_success<'a>(
        &'a self,
        _profile_id: Option<&'a str>,
        _hints: ContentHints,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

fn wiremock_yt(music: &MockServer, www: &MockServer) -> Arc<InnerTubeClient> {
    let music_url = Url::parse(&format!("{}/youtubei/v1/", music.uri())).expect("music url");
    let www_url = Url::parse(&format!("{}/youtubei/v1/", www.uri())).expect("www url");
    let cfg = HttpTransportConfig {
        connect_timeout: Duration::from_secs(3),
        request_timeout: Duration::from_secs(3),
        endpoints: InnerTubeEndpoints::custom(music_url, www_url).expect("endpoints"),
    };
    Arc::new(InnerTubeClient::new(cfg, YouTubeLocale::default()).expect("yt client"))
}

#[tokio::test]
async fn slice_cutover_single_owner_enforcement_and_safe_rollback() {
    let dir = TempDir::new().expect("tempdir");
    let paths = MetroPaths::from_root(dir.path());
    let db = MetroDb::open_in_memory().expect("db");
    let settings = Arc::new(Mutex::new(
        SettingsStore::open_with_cipher(paths.clone(), platform_secret_cipher()).expect("settings"),
    ));
    let yt_music = MockServer::start().await;
    let yt_www = MockServer::start().await;

    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "contents": {
                "sectionListRenderer": {
                    "contents": [{
                        "musicShelfRenderer": {
                            "contents": [{
                                "musicResponsiveListItemRenderer": {
                                    "flexColumns": [
                                        {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Phase8 Song"}]}}},
                                        {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Phase8 Artist"}]}}}
                                    ],
                                    "playlistItemData": {"videoId": "ph8_vid_1"}
                                }
                            }]
                        }
                    }]
                }
            }
        })))
        .mount(&yt_music)
        .await;

    let resolver = Arc::new(StubResolver::default());
    let adapter = HostAdapter::new(
        db.clone(),
        settings.clone(),
        wiremock_yt(&yt_music, &yt_www),
        Some(resolver),
        HostAdapterConfig::with_downloads_dir(dir.path().join("downloads")),
    )
    .expect("adapter");
    let mut events = adapter.subscribe();

    // 1. All 6 slices default to Kotlin ownership and refuse Rust dual-execution!
    for (method, params) in [
        ("local.list_library_songs", json!({})),
        (
            "browse.search_filtered",
            json!({"query": "x", "filter": "SONG"}),
        ),
        (
            "library.upsert_song",
            json!({"song": sample_song("s_refuse", "Refused")}),
        ),
        ("session.status", json!({})),
        ("stream.resolve", json!({"video_id": "s_refuse"})),
        (
            "integration.import.parse",
            json!({"text": "Title,Artist\nA,B"}),
        ),
    ] {
        let resp = adapter
            .dispatch(HostRequest {
                id: format!("refuse-{method}"),
                method: method.to_owned(),
                params,
            })
            .await;
        assert!(!resp.ok, "{method} should be refused while owned by Kotlin");
        assert_eq!(
            resp.error.expect("err").category,
            ErrorCategory::Unsupported
        );
    }
    assert!(db.list_library_songs().expect("empty db").is_empty());

    // 2. Enabling out-of-order slice fails prerequisite guard cleanly.
    let ooo = adapter
        .dispatch(HostRequest {
            id: "ooo".to_owned(),
            method: "system.ownership.set".to_owned(),
            params: json!({"slice": "search_and_browse", "owner": "rust"}),
        })
        .await;
    assert!(!ooo.ok);
    assert_eq!(
        ooo.error.expect("err").category,
        ErrorCategory::InvalidInput
    );

    // 3. Switch slices progressively in vertical order: LocalReadOnly -> SearchAndBrowse -> LibraryWrites -> SessionAuth -> StreamResolution -> Integrations.
    for (idx, slice) in MigrationSlice::ORDERED.iter().enumerate() {
        let r = adapter
            .dispatch(HostRequest {
                id: format!("enable-{idx}"),
                method: "system.ownership.set".to_owned(),
                params: json!({"slice": slice, "owner": "rust"}),
            })
            .await;
        assert!(r.ok, "enable slice {slice:?} failed: {:?}", r.error);
        let env = events.recv().await.expect("event");
        assert!(matches!(
            env.event,
            HostEvent::SliceOwnershipChanged {
                owner: BackendOwner::Rust,
                ..
            }
        ));
    }

    // Verify each switched slice executes cleanly end-to-end and session secrets stay redacted!
    let r_write = adapter
        .dispatch(HostRequest {
            id: "w1".to_owned(),
            method: "library.upsert_song".to_owned(),
            params: json!({"song": sample_song("ph8_vid_1", "Phase8 Song")}),
        })
        .await;
    assert!(r_write.ok);

    let r_read = adapter
        .dispatch(HostRequest {
            id: "r1".to_owned(),
            method: "local.get_song".to_owned(),
            params: json!({"id": "ph8_vid_1"}),
        })
        .await;
    assert!(r_read.ok);
    assert_eq!(r_read.result.expect("song")["title"], "Phase8 Song");

    let r_search = adapter
        .dispatch(HostRequest {
            id: "b1".to_owned(),
            method: "browse.search_filtered".to_owned(),
            params: json!({"query": "Phase8", "filter": "SONG"}),
        })
        .await;
    assert!(r_search.ok);
    assert_eq!(
        r_search.result.expect("page")["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let r_sess = adapter
        .dispatch(HostRequest {
            id: "s1".to_owned(),
            method: "session.replace".to_owned(),
            params: json!({
                "cookie": "SAPISID=PHASE8_TOP_SECRET_COOKIE",
                "use_login_for_browse": true
            }),
        })
        .await;
    assert!(r_sess.ok);
    let sess_json = serde_json::to_string(&r_sess).unwrap();
    assert!(!sess_json.contains("PHASE8_TOP_SECRET_COOKIE"));

    let r_stream = adapter
        .dispatch(HostRequest {
            id: "st1".to_owned(),
            method: "stream.resolve".to_owned(),
            params: json!({"video_id": "ph8_vid_1"}),
        })
        .await;
    assert!(r_stream.ok);
    assert_eq!(r_stream.result.expect("res")["itag"], 140);

    let r_imp = adapter
        .dispatch(HostRequest {
            id: "i1".to_owned(),
            method: "integration.import.parse".to_owned(),
            params: json!({"text": "Title,Artist\nTrack One,Artist One"}),
        })
        .await;
    assert!(r_imp.ok);
    assert_eq!(
        r_imp.result.expect("parsed")["tracks"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // 4. Restart adapter cleanly from persisted SettingsStore -> ownership restored identically!
    let restarted = HostAdapter::new(
        db.clone(),
        settings.clone(),
        wiremock_yt(&yt_music, &yt_www),
        Some(Arc::new(StubResolver::default())),
        HostAdapterConfig::with_downloads_dir(dir.path().join("downloads")),
    )
    .expect("restart adapter");
    assert_eq!(restarted.ownership_snapshot(), adapter.ownership_snapshot());

    // 5. Rollback upstream slice (`LibraryWrites` -> `Kotlin`) cascades dependent slices
    // (`SessionAuth`, `StreamResolution`, `Integrations`) cleanly without corrupting SQLite data!
    let rb = restarted
        .dispatch(HostRequest {
            id: "rb".to_owned(),
            method: "system.ownership.set".to_owned(),
            params: json!({"slice": "library_writes", "owner": "kotlin"}),
        })
        .await;
    assert!(rb.ok);
    let rb_res = rb.result.expect("rb res");
    assert_eq!(rb_res["cascaded_rollbacks"].as_array().unwrap().len(), 3);
    // Rolled-back slices now refuse execution, while remaining Rust slice (`LocalReadOnly`) still serves data!
    assert_eq!(
        restarted
            .dispatch(HostRequest {
                id: "st_after_rb".to_owned(),
                method: "stream.resolve".to_owned(),
                params: json!({"video_id": "ph8_vid_1"}),
            })
            .await
            .error
            .expect("err")
            .category,
        ErrorCategory::Unsupported
    );
    let still_intact = restarted
        .dispatch(HostRequest {
            id: "read_after_rb".to_owned(),
            method: "local.get_song".to_owned(),
            params: json!({"id": "ph8_vid_1"}),
        })
        .await;
    assert!(still_intact.ok);
    assert_eq!(still_intact.result.unwrap()["title"], "Phase8 Song");
}

#[tokio::test]
async fn comparison_harness_refuses_mutations_and_normalizes_fixtures() {
    let dir = TempDir::new().expect("tempdir");
    let db = MetroDb::open_in_memory().expect("db");
    let settings = Arc::new(Mutex::new(
        SettingsStore::open_with_cipher(
            MetroPaths::from_root(dir.path()),
            platform_secret_cipher(),
        )
        .expect("settings"),
    ));
    let yt_music = MockServer::start().await;
    let yt_www = MockServer::start().await;
    let adapter = HostAdapter::new(
        db,
        settings,
        wiremock_yt(&yt_music, &yt_www),
        None,
        HostAdapterConfig::with_downloads_dir(dir.path().join("downloads")),
    )
    .expect("adapter");

    // Disabled by default
    let disabled = adapter
        .dispatch(HostRequest {
            id: "cmp_off".to_owned(),
            method: "system.comparison.run".to_owned(),
            params: json!({
                "method": "browse.search_filtered",
                "kotlin_fixture": {"title": "A"},
                "rust_output": {"title": "A"}
            }),
        })
        .await;
    assert_eq!(
        disabled.error.expect("err").category,
        ErrorCategory::Unsupported
    );

    // Enable dev harness
    assert!(
        adapter
            .dispatch(HostRequest {
                id: "cmp_on".to_owned(),
                method: "system.comparison.set_enabled".to_owned(),
                params: json!({"enabled": true}),
            })
            .await
            .ok
    );

    // Refuses mutating or playback-reporting operations (zero shadow writes!)
    for forbidden in [
        "library.set_song_liked",
        "stream.report_playback_outcome",
        "integration.scrobble.flush",
        "session.replace",
    ] {
        let resp = adapter
            .dispatch(HostRequest {
                id: format!("forbid-{forbidden}"),
                method: "system.comparison.run".to_owned(),
                params: json!({
                    "method": forbidden,
                    "kotlin_fixture": {},
                    "rust_output": {}
                }),
            })
            .await;
        assert_eq!(
            resp.error.expect("err").category,
            ErrorCategory::InvalidInput
        );
    }

    // Matches read-only fixture ignoring volatile correlation_id / timestamp fields
    let ok_cmp = adapter
        .dispatch(HostRequest {
            id: "cmp_match".to_owned(),
            method: "system.comparison.run".to_owned(),
            params: json!({
                "method": "browse.search_filtered",
                "kotlin_fixture": {
                    "correlation_id": "kt-1",
                    "timestamp": 100,
                    "items": [{"id": "trk_1", "title": "Song"}]
                },
                "rust_output": {
                    "correlation_id": "rs-999",
                    "timestamp": 200,
                    "items": [{"id": "trk_1", "title": "Song"}]
                }
            }),
        })
        .await;
    assert!(ok_cmp.ok);
    assert_eq!(ok_cmp.result.expect("cmp")["matched"], true);

    // Surfaces structured path diffs on mismatch
    let diff_cmp = adapter
        .dispatch(HostRequest {
            id: "cmp_diff".to_owned(),
            method: "system.comparison.run".to_owned(),
            params: json!({
                "method": "local.get_song",
                "kotlin_fixture": {"title": "Kotlin Title"},
                "rust_output": {"title": "Rust Title"}
            }),
        })
        .await;
    assert!(diff_cmp.ok);
    let report = diff_cmp.result.expect("diff");
    assert_eq!(report["matched"], false);
    assert_eq!(report["diffs"][0]["path"], "$.title");
}

#[tokio::test]
async fn ndjson_pipe_transport_handles_concurrent_cancel_and_shutdown() {
    let dir = TempDir::new().expect("tempdir");
    let db = MetroDb::open_in_memory().expect("db");
    let settings = Arc::new(Mutex::new(
        SettingsStore::open_with_cipher(
            MetroPaths::from_root(dir.path()),
            platform_secret_cipher(),
        )
        .expect("settings"),
    ));
    let yt_music = MockServer::start().await;
    let yt_www = MockServer::start().await;

    // Slow search endpoint so system.cancel cancels it mid-flight!
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(5))
                .set_body_json(json!({})),
        )
        .mount(&yt_music)
        .await;

    let adapter = Arc::new(
        HostAdapter::new(
            db,
            settings,
            wiremock_yt(&yt_music, &yt_www),
            None,
            HostAdapterConfig::with_downloads_dir(dir.path().join("downloads")),
        )
        .expect("adapter"),
    );

    let (client_in, server_in) = tokio::io::duplex(4096);
    let (server_out, client_out) = tokio::io::duplex(4096);

    let srv = tokio::spawn(run_ndjson_loop(
        Arc::clone(&adapter),
        BufReader::new(server_in),
        server_out,
    ));

    let reader_task = tokio::spawn(async move {
        let mut reader = BufReader::new(client_out).lines();
        let mut responses: Vec<HostResponse> = Vec::new();
        let mut saw_shutdown_event = false;
        while let Some(line) = reader.next_line().await.unwrap() {
            match serde_json::from_str::<HostWireFrame>(&line).expect("wire frame") {
                HostWireFrame::Response(r) => responses.push(r),
                HostWireFrame::Event(e) => {
                    if matches!(e.event, HostEvent::ShutdownCompleted) {
                        saw_shutdown_event = true;
                    }
                }
            }
        }
        (responses, saw_shutdown_event)
    });

    let mut writer = client_in;
    for line in [
        json!({"id": "c1", "method": "system.ownership.set", "params": {"slice": "local_read_only", "owner": "rust"}}),
        json!({"id": "c2", "method": "system.ownership.set", "params": {"slice": "search_and_browse", "owner": "rust"}}),
        json!({"id": "slow_req", "method": "browse.search_filtered", "params": {"query": "delay", "filter": "SONG"}}),
    ] {
        writer
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
    }
    writer.flush().await.unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;

    for line in [
        json!({"id": "cancel_it", "method": "system.cancel", "params": {"request_id": "slow_req"}}),
        json!({"id": "info_req", "method": "system.info", "params": {}}),
        json!({"id": "bye", "method": "system.shutdown", "params": {}}),
    ] {
        writer
            .write_all(format!("{line}\n").as_bytes())
            .await
            .unwrap();
    }
    writer.flush().await.unwrap();
    drop(writer);

    srv.await.expect("join loop").expect("loop ok");
    assert!(adapter.is_shutdown());
    let (responses, saw_shutdown_event) = reader_task.await.expect("join reader");

    assert!(saw_shutdown_event);
    let slow = responses
        .iter()
        .find(|r| r.id == "slow_req")
        .expect("slow response present");
    assert!(!slow.ok);
    assert_eq!(
        slow.error.as_ref().expect("err").category,
        ErrorCategory::Cancelled
    );
    let info = responses
        .iter()
        .find(|r| r.id == "info_req")
        .expect("info response present");
    assert!(info.ok);
}
