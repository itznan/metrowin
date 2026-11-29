use metro_core::win_dpapi::platform_secret_cipher;
use metro_core::{
    AlbumItem, AlbumPage, AlbumTiny, ArtistItem, ArtistTiny, BrowseId, CachedAudioRecord,
    ChannelId, HistoryPlayInput, HistorySyncOutcome, LocalDbKey, MetroDb, MetroError, MetroPaths,
    PlaybackResume, PlaylistId, PlaylistItem, PlaylistOccurrence, PlaylistOccurrenceId,
    QueuePositionCheckpoint, QueueRepeatMode, RemoteHistoryEntryInput, SettingsStore, SongItem,
    VideoId,
};
use metro_services::{
    KIND_CACHE, KIND_DOWNLOAD, MetroBackend, QUARANTINED_DOWNLOAD_LOCATION, QueueRadioContext,
    RemoteLibraryBatch, audio_cache_budget, can_write_audio_chunk, is_complete_audio_download,
    is_quarantined_download, rebased_audio_path, safe_audio_file_id,
    should_keep_download_instead_of_cache, storage_usage_fraction,
};
use metro_yt::{HttpTransportConfig, InnerTubeClient, InnerTubeEndpoints, YouTubeLocale};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn sample_song(id: &str, title: &str, artist_id: &str, artist_name: &str) -> SongItem {
    SongItem {
        id: VideoId::new(id).expect("vid"),
        title: title.to_owned(),
        thumbnail: Some(format!("https://img.example.invalid/{id}.jpg")),
        artists: vec![ArtistTiny {
            id: Some(ChannelId::new(artist_id).expect("cid")),
            name: artist_name.to_owned(),
            thumbnail: Some("https://img.example.invalid/artist.jpg".to_owned()),
        }],
        album: Some(AlbumTiny {
            id: Some(BrowseId::new("MPREb_testalbum1").expect("aid")),
            name: "Test Album".to_owned(),
        }),
        duration_secs: Some(210),
        is_explicit: false,
        explicitness: Some(false),
        endpoint_params: None,
        library_add_token: None,
        library_remove_token: None,
        music_video_type: None,
        is_uploaded: false,
        is_local: false,
        upload_entity_id: None,
        occurrence: PlaylistOccurrence::default(),
        podcast_id: None,
        year: Some(2025),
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
        resume: PlaybackResume::default(),
        is_unavailable: false,
        downloaded_at: None,
    }
}

fn wiremock_client(music: &MockServer, www: &MockServer) -> Arc<InnerTubeClient> {
    let music_url = Url::parse(&format!("{}/youtubei/v1/", music.uri())).expect("music uri");
    let www_url = Url::parse(&format!("{}/youtubei/v1/", www.uri())).expect("www uri");
    let cfg = HttpTransportConfig {
        connect_timeout: Duration::from_secs(3),
        request_timeout: Duration::from_secs(3),
        endpoints: InnerTubeEndpoints::custom(music_url, www_url).expect("endpoints"),
    };
    Arc::new(InnerTubeClient::new(cfg, YouTubeLocale::default()).expect("client"))
}

#[tokio::test]
async fn transactions_rollback_on_failure_and_preserve_custom_metadata() {
    let db = MetroDb::open_in_memory().expect("db");
    let backend = MetroBackend::new();
    let lib = backend.library_service(db.clone(), None);

    let s1 = sample_song("trk_tx_01", "Original Name", "UCart_1", "Original Artist");
    lib.upsert_song(s1.clone()).await.expect("upsert");
    lib.set_song_liked(s1.id.clone(), true).await.expect("like");
    lib.set_song_in_library("acct-1".to_owned(), s1.id.clone(), true)
        .await
        .expect("in library");
    lib.update_song_custom_metadata(
        s1.id.clone(),
        Some("User Renamed Title".to_owned()),
        Some("User Renamed Artist".to_owned()),
    )
    .await
    .expect("custom metadata");

    // Failed transaction inside MetroDb::with_tx must roll back all partial writes cleanly.
    let err = db
        .with_tx(|tx| {
            tx.execute(
                "UPDATE song SET title = 'Corrupted Mid-Tx' WHERE id = ?1",
                [s1.id.as_str()],
            )
            .map_err(|e| MetroError::Storage(e.to_string()))?;
            Err::<(), _>(MetroError::Storage("simulated mid-tx crash".to_owned()))
        })
        .expect_err("simulated error");
    assert!(matches!(err, MetroError::Storage(_)));

    // Refreshing canonical metadata must not erase local custom overrides or liked/library state.
    let refreshed = sample_song(
        "trk_tx_01",
        "Canonical Provider Name",
        "UCart_1",
        "Canonical Artist",
    );
    lib.upsert_song(refreshed).await.expect("refresh");

    let stored = lib
        .get_song(s1.id.clone())
        .await
        .expect("get")
        .expect("present");
    assert_eq!(stored.title, "Canonical Provider Name");
    assert_eq!(
        stored.overrides.custom_title.as_deref(),
        Some("User Renamed Title")
    );
    assert_eq!(
        stored.overrides.custom_artist.as_deref(),
        Some("User Renamed Artist")
    );
    assert!(stored.library_added_at.is_some());
    assert_eq!(lib.list_liked_songs().await.expect("liked").len(), 1);
    assert_eq!(lib.list_library_songs().await.expect("lib").len(), 1);

    // Appending to non-existent playlist fails transactionally without mutating song state or FKs.
    let missing_pl = PlaylistId::new("LP_missing_01").expect("pl");
    let append_err = lib
        .append_playlist_songs(
            missing_pl,
            vec![(sample_song("trk_tx_new", "New Track", "UCart_1", "A"), None)],
        )
        .await
        .expect_err("missing playlist must fail");
    assert!(matches!(append_err, MetroError::InvalidInput(_)));
    assert!(
        lib.get_song(VideoId::new("trk_tx_new").expect("v"))
            .await
            .expect("q")
            .is_none()
    );
    db.verify_integrity().expect("integrity clean");
}

#[tokio::test]
async fn duplicate_playlist_occurrences_and_tied_position_reordering() {
    let db = MetroDb::open_in_memory().expect("db");
    let backend = MetroBackend::new();
    let lib = backend.library_service(db.clone(), None);

    let pl_id = PlaylistId::new("LP_dups_001").expect("pl");
    lib.create_local_playlist(
        pl_id.clone(),
        "Repeat Test".to_owned(),
        Some("Desc".to_owned()),
    )
    .await
    .expect("create");

    let s_a = sample_song("dup_song_A", "Track A", "UCartA", "Artist A");
    let s_b = sample_song("dup_song_B", "Track B", "UCartB", "Artist B");
    let keys = lib
        .append_playlist_songs(
            pl_id.clone(),
            vec![
                (
                    s_a.clone(),
                    Some(PlaylistOccurrenceId::new("set_A1").expect("o")),
                ),
                (
                    s_b.clone(),
                    Some(PlaylistOccurrenceId::new("set_B1").expect("o")),
                ),
                (
                    s_a.clone(),
                    Some(PlaylistOccurrenceId::new("set_A2").expect("o")),
                ),
                (
                    s_a.clone(),
                    Some(PlaylistOccurrenceId::new("set_A3").expect("o")),
                ),
            ],
        )
        .await
        .expect("append");
    assert_eq!(keys.len(), 4);
    assert_ne!(keys[0], keys[2]);
    assert_ne!(keys[2], keys[3]);

    // Simulate legacy tied positions (all rows position = 0) before move; moving first occurrence must
    // normalize positions so tied siblings never move together.
    db.with_tx(|tx| {
        tx.execute(
            "UPDATE playlist_song_map SET position = 0 WHERE playlistId = ?1",
            [pl_id.as_str()],
        )
        .map_err(|e| MetroError::Storage(e.to_string()))?;
        Ok(())
    })
    .expect("tie positions");

    // Moving occurrence onto itself is rejected cleanly.
    let self_move_err = lib
        .move_playlist_occurrence(pl_id.clone(), keys[0], Some(keys[0]))
        .await
        .expect_err("self move rejected");
    assert!(matches!(self_move_err, MetroError::InvalidInput(_)));

    // Move first Track A occurrence (`keys[0]`) to the end (`None`).
    lib.move_playlist_occurrence(pl_id.clone(), keys[0], None)
        .await
        .expect("move to end");

    // Delete only the middle Track A (`keys[2]`).
    assert!(
        lib.remove_playlist_occurrence(pl_id.clone(), keys[2])
            .await
            .expect("remove occurrence")
    );

    let ordered = lib.list_playlist_songs(pl_id.clone()).await.expect("list");
    let expected_ids: Vec<LocalDbKey> = ordered
        .iter()
        .map(|s| s.occurrence.local_mapping_id.expect("mapping id"))
        .collect();
    assert_eq!(expected_ids, vec![keys[1], keys[3], keys[0]]);
    assert_eq!(
        ordered
            .iter()
            .map(|s| s.occurrence.added_order)
            .collect::<Vec<_>>(),
        vec![Some(0), Some(1), Some(2)]
    );
    assert_eq!(
        ordered[2]
            .occurrence
            .set_video_id
            .as_ref()
            .expect("sv")
            .as_str(),
        "set_A1"
    );
}

#[test]
fn queue_checkpoint_recovery_rejects_stale_and_torn_interrupted_writes() {
    let temp = TempDir::new().expect("tempdir");
    let paths = MetroPaths::from_root(temp.path());
    let store =
        SettingsStore::open_with_cipher(paths.clone(), platform_secret_cipher()).expect("store");
    let store_arc = Arc::new(Mutex::new(store));

    let backend = MetroBackend::new();
    let queue = backend.queue_service(Arc::clone(&store_arc));

    let s1 = sample_song("q_trk_1", "Song 1", "UCq1", "Q Artist 1");
    let s2 = sample_song("q_trk_2", "Song 2", "UCq2", "Q Artist 2");
    // Repeat s1 twice to verify distinct occurrences share one deduplicated song entry.
    let original = vec![s1.clone(), s2.clone(), s1.clone()];
    let snap1 = queue
        .commit_queue_state(
            &original,
            vec![2, 0, 1],
            Some(1),
            true,
            1_000,
            QueueRepeatMode::Off,
            QueueRadioContext {
                queue_title: Some("Mixed Radio".to_owned()),
                radio_seed_song_id: Some("q_trk_1".to_owned()),
                ..Default::default()
            },
        )
        .expect("commit snap1");
    assert_eq!(snap1.songs.len(), 2);
    assert_eq!(snap1.occurrences, vec![0, 1, 0]);
    assert_eq!(
        snap1
            .displayed_songs()
            .expect("displayed")
            .iter()
            .map(|s| s.id.as_str().to_owned())
            .collect::<Vec<_>>(),
        vec!["q_trk_1", "q_trk_1", "q_trk_2"]
    );

    queue
        .update_position(&snap1.revision, 42_500, Some(2), QueueRepeatMode::All)
        .expect("update pos");
    let restored = queue.restore().expect("restore").expect("present");
    assert_eq!(restored.position_ms, 42_500);
    assert_eq!(restored.current_index, Some(2));
    assert_eq!(restored.repeat_mode, QueueRepeatMode::All);

    // Simulate torn/interrupted write truncating the position checkpoint file on disk.
    let pos_path = paths
        .blob_file("persistentPlaybackPosition")
        .expect("pos path");
    fs::write(&pos_path, "{\"revision\": \"qrev-torn").expect("write torn file");
    let recovered_after_tear = queue
        .restore()
        .expect("recover gracefully after torn position write")
        .expect("queue still intact");
    assert_eq!(recovered_after_tear.revision, snap1.revision);
    assert_eq!(recovered_after_tear.position_ms, 1_000);
    assert_eq!(recovered_after_tear.current_index, Some(1));

    // Commit a new queue revision2; old revision1 position checkpoints must be rejected and ignored!
    let snap2 = queue
        .commit_queue_state(
            std::slice::from_ref(&s2),
            vec![0],
            Some(0),
            false,
            0,
            QueueRepeatMode::One,
            QueueRadioContext::default(),
        )
        .expect("commit snap2");
    let stale_err = queue
        .update_position(&snap1.revision, 88_000, Some(0), QueueRepeatMode::Off)
        .expect_err("stale revision must fail");
    assert!(matches!(stale_err, MetroError::InvalidInput(_)));

    // Even if a rogue/old checkpoint JSON from snap1 lands in the position file on disk,
    // load must refuse to attach snap1's position to snap2's queue state!
    let stale_cp = QueuePositionCheckpoint {
        revision: snap1.revision,
        position_ms: 99_999,
        current_index: Some(0),
        repeat_mode: QueueRepeatMode::All,
    };
    fs::write(
        &pos_path,
        serde_json::to_vec(&stale_cp).expect("serialize stale cp"),
    )
    .expect("write rogue stale cp");
    let recovered2 = queue.restore().expect("restore2").expect("present");
    assert_eq!(recovered2.revision, snap2.revision);
    assert_eq!(recovered2.position_ms, 0);
    assert_eq!(recovered2.repeat_mode, QueueRepeatMode::One);
}

#[tokio::test]
async fn offline_album_and_playlist_never_clobber_complete_with_partial() {
    let db = MetroDb::open_in_memory().expect("db");
    let music = MockServer::start().await;
    let www = MockServer::start().await;
    let client = wiremock_client(&music, &www);
    let backend = MetroBackend::new();
    let lib = backend.library_service(db.clone(), Some(client));
    let cancel = CancellationToken::new();

    // 1. Store complete 2-track album with cached audio availability.
    let album_id = BrowseId::new("MPREb_complete1").expect("aid");
    let s1 = sample_song("alb_s1", "Track 1", "UCa", "Album Artist");
    let s2 = sample_song("alb_s2", "Track 2", "UCa", "Album Artist");
    let full_album = AlbumPage {
        album: AlbumItem {
            id: album_id.clone(),
            title: "Complete Album".to_owned(),
            thumbnail: Some("https://img.example.invalid/alb.jpg".to_owned()),
            artists: vec![ArtistTiny {
                id: Some(ChannelId::new("UCa").expect("c")),
                name: "Album Artist".to_owned(),
                thumbnail: None,
            }],
            year: Some("2025".to_owned()),
            playlist_id: None,
            is_explicit: false,
            album_type: None,
            is_new: false,
            song_count: Some(2),
            duration_secs: Some(420),
            playtime_ms: None,
            library_added_at: None,
            library_updated_at: None,
            is_downloaded: false,
        },
        songs: vec![s1.clone(), s2.clone()],
        other_versions: vec![],
        artist_albums: vec![],
        description: Some("Full notes".to_owned()),
    };
    assert!(
        lib.store_album_page(full_album.clone(), None, true, true)
            .await
            .expect("store full album")
    );

    let mut avail = HashSet::new();
    avail.insert(s1.id.clone());
    // Missing s2 offline -> require_complete returns None!
    assert!(
        db.load_offline_album(&album_id, Some(&avail), true)
            .expect("offline check")
            .is_none()
    );
    avail.insert(s2.id.clone());
    let loaded = db
        .load_offline_album(&album_id, Some(&avail), true)
        .expect("offline complete")
        .expect("album present");
    assert_eq!(loaded.songs.len(), 2);

    // Incomplete remote album page must NOT overwrite complete stored album!
    let mut partial_album = full_album.clone();
    partial_album.songs = vec![s1.clone()];
    partial_album.album.song_count = Some(1);
    assert!(
        !lib.store_album_page(partial_album, None, false, true)
            .await
            .expect("incomplete rejected")
    );
    let intact = db
        .load_offline_album(&album_id, Some(&avail), true)
        .expect("still complete")
        .expect("intact");
    assert_eq!(intact.songs.len(), 2);

    // 2. Cache a complete remote playlist, then verify FailedPartial continuation never replaces it,
    // and offline HTTP failure falls back cleanly to the complete cached playlist!
    let pl_id = PlaylistId::new("PLcompleteSync1").expect("pl");
    let pl_header = PlaylistItem {
        id: pl_id.clone(),
        title: "Synced Complete Playlist".to_owned(),
        thumbnail: Some("https://img.example.invalid/pl.jpg".to_owned()),
        author: Some("Owner".to_owned()),
        song_count: Some("2".to_owned()),
        play_endpoint_params: None,
        radio_endpoint_params: None,
        is_editable: true,
        description: Some("Complete playlist".to_owned()),
        is_local: false,
        artwork_thumbnails: vec![],
        playtime_ms: None,
        library_added_at: None,
        library_updated_at: None,
        is_downloaded: false,
        custom_thumbnail: None,
        author_id: None,
        author_thumbnail: None,
        view_count: None,
        duration_text: None,
        subtitle: None,
    };
    let mut ps1 = s1.clone();
    ps1.occurrence.set_video_id = Some(PlaylistOccurrenceId::new("sv_1").expect("sv"));
    let mut ps2 = s2.clone();
    ps2.occurrence.set_video_id = Some(PlaylistOccurrenceId::new("sv_2").expect("sv"));
    assert!(
        db.cache_remote_playlist(&pl_id, &pl_header, &[ps1, ps2], true)
            .expect("cache full playlist")
    );

    // Remote returns page 1 + continuation cursor, then continuation returns 503 -> incomplete!
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .respond_with(|req: &wiremock::Request| {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or_default();
            if body.get("browseId").is_some() {
                ResponseTemplate::new(200).set_body_json(json!({
                    "header": {"musicDetailHeaderRenderer": {"title": {"simpleText": "Partial Overwrite Attempt"}}},
                    "contents": {
                        "singleColumnBrowseResultsRenderer": {
                            "tabs": [{
                                "tabRenderer": {
                                    "content": {
                                        "sectionListRenderer": {
                                            "contents": [{
                                                "musicPlaylistShelfRenderer": {
                                                    "contents": [{
                                                        "musicResponsiveListItemRenderer": {
                                                            "flexColumns": [
                                                                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Only Page 1"}]}}},
                                                                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Artist"}]}}}
                                                            ],
                                                            "playlistItemData": {"videoId": "only_p1_trk", "playlistSetVideoId": "sv_only"}
                                                        }
                                                    }],
                                                    "continuations": [{"nextContinuationData": {"continuation": "cont_fail"}}]
                                                }
                                            }]
                                        }
                                    }
                                }
                            }]
                        }
                    }
                }))
            } else {
                ResponseTemplate::new(503)
            }
        })
        .mount(&music)
        .await;

    let cont_err = lib
        .load_playlist_with_offline_fallback(&pl_id, &cancel)
        .await
        .expect_err("incomplete continuation returns transport error");
    assert!(!matches!(cont_err, MetroError::Cancelled));

    // Local complete playlist cache MUST remain completely intact!
    let (cached_hdr, cached_songs) = db
        .cached_remote_playlist_if_complete(&pl_id)
        .expect("cache query")
        .expect("complete cache preserved");
    assert_eq!(cached_hdr.title, "Synced Complete Playlist");
    assert_eq!(cached_songs.len(), 2);

    // When mock server becomes unavailable (all browse calls fail 503 / offline), offline fallback returns complete cache!
    music.reset().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&music)
        .await;
    let (offline_hdr, offline_songs, is_complete) = lib
        .load_playlist_with_offline_fallback(&pl_id, &cancel)
        .await
        .expect("offline fallback succeeds");
    assert!(is_complete);
    assert_eq!(offline_hdr.title, "Synced Complete Playlist");
    assert_eq!(offline_songs.len(), 2);
}

#[tokio::test]
async fn history_sync_conflicts_provenance_statistics_and_cancellation() {
    let db = MetroDb::open_in_memory().expect("db");
    let backend = MetroBackend::new();
    let history = backend.history_service(db.clone(), None);
    let cancel = CancellationToken::new();

    // 1. Pre-cancelled sync must abort cleanly with ZERO DB writes.
    let pre_cancel = CancellationToken::new();
    pre_cancel.cancel();
    let s1 = sample_song("hist_trk_1", "Measured Track", "UCh1", "Artist Measured");
    let s2 = sample_song("hist_trk_2", "Remote Only Track", "UCh2", "Artist Remote");
    let cancelled_err = history
        .sync_remote_history(
            vec![RemoteHistoryEntryInput {
                song: s2.clone(),
                played_at_ms: 1_760_000_000_000,
                remote_date_label: Some("Today".to_owned()),
                remote_feedback_token: Some("yt_tok_1".to_owned()),
                remote_order: 0,
                remote_account_key: Some("acct-1".to_owned()),
            }],
            Some("acct-1".to_owned()),
            0,
            &pre_cancel,
        )
        .await
        .expect_err("cancelled sync");
    assert!(matches!(cancelled_err, MetroError::Cancelled));
    assert!(history.recent_history(10).await.expect("hist").is_empty());

    // 2. Record local measured play with token `local_tok_shared` at timestamp `1_760_010_000_000` (95s measured).
    let local_event_id = history
        .record_play(HistoryPlayInput {
            song: s1.clone(),
            played_at_ms: 1_760_010_000_000,
            play_time_ms: 95_000,
            play_time_known: true,
            source: "LOCAL".to_owned(),
            remote_feedback_token: Some("shared_tok_1".to_owned()),
        })
        .await
        .expect("record local play");
    assert!(local_event_id > 0);

    // 3. Remote YouTube history tries to overwrite `shared_tok_1` with a midnight date estimate (`1_760_000_000_000`,
    // `remote_date_label = Some("Today")`) + inserts genuine remote-only track `s2`.
    let outcome = history
        .sync_remote_history(
            vec![
                RemoteHistoryEntryInput {
                    song: s1.clone(),
                    played_at_ms: 1_760_000_000_000,
                    remote_date_label: Some("Today".to_owned()),
                    remote_feedback_token: Some("shared_tok_1".to_owned()),
                    remote_order: 0,
                    remote_account_key: Some("acct-1".to_owned()),
                },
                RemoteHistoryEntryInput {
                    song: s2.clone(),
                    played_at_ms: 1_760_020_000_000,
                    remote_date_label: Some("Today".to_owned()),
                    remote_feedback_token: Some("yt_only_tok".to_owned()),
                    remote_order: -1,
                    remote_account_key: Some("acct-1".to_owned()),
                },
            ],
            Some("acct-1".to_owned()),
            0,
            &cancel,
        )
        .await
        .expect("sync remote history");
    assert_eq!(
        outcome,
        HistorySyncOutcome::Updated {
            inserted: 1,
            updated: 0
        }
    );

    // Local event MUST retain exact measured timestamp, LOCAL source, and 95_000ms playtime!
    let rows = history.recent_history(10).await.expect("recent");
    assert_eq!(rows.len(), 2);
    let local_row = rows
        .iter()
        .find(|r| r.id == local_event_id)
        .expect("local row");
    assert_eq!(local_row.source, "LOCAL");
    assert_eq!(local_row.timestamp, 1_760_010_000_000);
    assert_eq!(local_row.play_time_ms, 95_000);
    assert!(local_row.play_time_known);

    // Repeating same remote batch is idempotent (`Unchanged`).
    let second = history
        .sync_remote_history(
            vec![RemoteHistoryEntryInput {
                song: s2.clone(),
                played_at_ms: 1_760_020_000_000,
                remote_date_label: Some("Today".to_owned()),
                remote_feedback_token: Some("yt_only_tok".to_owned()),
                remote_order: -1,
                remote_account_key: Some("acct-1".to_owned()),
            }],
            Some("acct-1".to_owned()),
            0,
            &cancel,
        )
        .await
        .expect("repeat sync");
    assert_eq!(second, HistorySyncOutcome::Unchanged);

    // 4. Stats verification: remote `Today` date-label entry MUST count in daily bucket (2 plays total),
    // but MUST NOT fabricate an hourly bucket (hourly total = 1 from the locally measured play)!
    let stats = history
        .statistics_snapshot(
            1_759_000_000_000,
            1_761_000_000_000,
            HashSet::new(),
            HashSet::new(),
            HashSet::new(),
            0,
        )
        .await
        .expect("stats");
    assert_eq!(stats.total_plays, 2);
    assert_eq!(stats.total_play_time_ms, 95_000);
    assert_eq!(stats.daily.iter().map(|b| b.play_count).sum::<i64>(), 2);
    assert_eq!(stats.hourly.iter().map(|b| b.play_count).sum::<i64>(), 1);

    // History weekly playlist generation populates `LP_WEEKLY_MOST`.
    history
        .refresh_history_playlists(
            1_760_030_000_000,
            true,
            "Weekly Top".to_owned(),
            "Monthly Top".to_owned(),
        )
        .await
        .expect("refresh history playlists");
    let weekly = db
        .list_playlist_songs(&PlaylistId::new("LP_WEEKLY_MOST").expect("lp"))
        .expect("weekly songs");
    assert_eq!(weekly.len(), 2);

    // Transactional deletion returns remote tokens cleanly.
    let deleted_tokens = history
        .delete_history_entries(vec![local_event_id], false, &cancel)
        .await
        .expect("delete");
    assert_eq!(deleted_tokens, vec!["shared_tok_1".to_owned()]);
    assert_eq!(
        history.recent_history(10).await.expect("remaining").len(),
        1
    );
}

#[tokio::test]
async fn library_sync_deletions_bookmark_conflicts_search_history_and_cache_policy() {
    let db = MetroDb::open_in_memory().expect("db");
    let backend = MetroBackend::new();
    let lib = backend.library_service(db.clone(), None);
    let cache = backend.cache_policy_service(db.clone());
    let cancel = CancellationToken::new();

    // 1. Search history ignores blanks and YouTube URLs, keeps most recent deduplicated queries.
    assert!(
        !lib.add_search_history("   ".to_owned())
            .await
            .expect("blank")
    );
    assert!(
        !lib.add_search_history("https://music.youtube.com/watch?v=dQw4w9WgXcQ".to_owned())
            .await
            .expect("url rejected")
    );
    assert!(
        lib.add_search_history("lofi beats".to_owned())
            .await
            .expect("q1")
    );
    assert!(
        lib.add_search_history("synthwave".to_owned())
            .await
            .expect("q2")
    );
    assert!(
        lib.add_search_history("lofi beats".to_owned())
            .await
            .expect("q1 again")
    );
    assert_eq!(
        lib.list_search_history(10).await.expect("hist"),
        vec!["lofi beats".to_owned(), "synthwave".to_owned()]
    );
    assert!(
        lib.remove_search_history("synthwave".to_owned())
            .await
            .expect("rm")
    );
    assert_eq!(lib.clear_search_history().await.expect("clear"), 1);

    // 2. Remote library sync honors deletion suppression & recent unbookmark protection.
    let s_del = sample_song("sync_del_1", "Deleted Song", "UCd1", "Artist Del");
    let s_keep = sample_song("sync_keep_1", "Kept Song", "UCk1", "Artist Keep");
    lib.upsert_song(s_del.clone()).await.expect("seed");
    assert!(
        lib.delete_song(s_del.id.clone())
            .await
            .expect("delete song")
    );

    // Record unbookmark on artist while sync runs (snapshot captured before mutation!).
    let unbook_artist = ArtistItem {
        id: ChannelId::new("UC_unbook_1").expect("cid"),
        title: "Unbookmarked Artist".to_owned(),
        thumbnail: None,
        subscribers: None,
        banner: None,
        description: None,
        monthly_listeners: None,
        view_count: None,
        radio_endpoint_params: None,
        is_subscribed: false,
        song_count: None,
        playtime_ms: None,
        is_blocked: false,
        library_added_at: None,
        library_updated_at: None,
        channel_id: None,
    };
    lib.upsert_artist(unbook_artist.clone(), Some(true))
        .await
        .expect("seed artist");
    let sync_snap = lib.bookmarks().capture("acct-1");
    assert!(
        lib.set_artist_bookmarked("acct-1".to_owned(), unbook_artist.id.clone(), false)
            .await
            .expect("unbookmark artist")
    );
    lib.sync_remote_library_with_snapshot(
        &sync_snap,
        RemoteLibraryBatch {
            songs: vec![s_del.clone(), s_keep.clone()],
            albums: vec![],
            artists: vec![unbook_artist.clone()],
            playlists: vec![],
        },
        &cancel,
    )
    .await
    .expect("sync library");

    // Deleted song stayed suppressed; kept song entered library cleanly; concurrently unbookmarked artist stayed unbookmarked!
    assert!(
        lib.get_song(s_del.id.clone())
            .await
            .expect("get del")
            .is_none()
    );
    assert!(
        lib.get_song(s_keep.id.clone())
            .await
            .expect("get keep")
            .is_some()
    );
    assert!(
        lib.list_bookmarked_artists()
            .await
            .expect("artists")
            .is_empty()
    );

    // Offline search finds local song metadata while hiding remote-only non-cached items.
    let mut local_song = sample_song("local_srch_1", "Offline Sunrise", "UCloc1", "Local Artist");
    local_song.is_local = true;
    lib.upsert_song(local_song).await.expect("upsert local");
    let offline_hits = lib
        .search_offline_media("Sunrise".to_owned(), None)
        .await
        .expect("offline search");
    assert!(offline_hits.iter().any(|m| m.id_str() == "local_srch_1"));

    // 3. Cache budget math, safe file IDs, quarantined downloads, and LRU eviction.
    assert_eq!(
        audio_cache_budget(500, 100, 300, 50, 20, 10),
        340 // min(500, 100 + 300 + 10 - 50 - 20 = 340)
    );
    assert_eq!(storage_usage_fraction(250, 1000), 0.25);
    assert_eq!(safe_audio_file_id("../bad:name?"), "_bad_name_");
    assert!(can_write_audio_chunk(100, 50, 500, 350));
    assert!(!can_write_audio_chunk(100, 51, 500, 350));
    assert!(is_complete_audio_download(2_048, Some(2_048)));
    assert!(!is_complete_audio_download(512, None));
    assert_eq!(
        rebased_audio_path("/old/dir/track.opus", "/new/cache"),
        Some("/new/cache/track.opus".to_owned())
    );

    let dl_rec = CachedAudioRecord {
        song_id: s_keep.id.clone(),
        title: "Pinned Download".to_owned(),
        artist: "Artist Keep".to_owned(),
        album: None,
        thumbnail_url: None,
        file_path: "downloads/pinned.m4a".to_owned(),
        mime_type: Some("audio/mp4".to_owned()),
        file_size: 10_000,
        cached_at: 10,
        last_accessed_at: 10,
        cache_location: QUARANTINED_DOWNLOAD_LOCATION.to_owned(),
        kind: KIND_DOWNLOAD.to_owned(),
    };
    assert!(is_quarantined_download(&dl_rec));
    assert!(should_keep_download_instead_of_cache(&dl_rec, false));
    cache.record_cached_audio(dl_rec).await.expect("record dl");

    let c_old = sample_song("cache_old_1", "Old Cached", "UCc1", "Artist C1");
    let c_new = sample_song("cache_new_1", "New Cached", "UCc2", "Artist C2");
    lib.upsert_song(c_old.clone()).await.expect("c1");
    lib.upsert_song(c_new.clone()).await.expect("c2");

    cache
        .record_cached_audio(CachedAudioRecord {
            song_id: c_old.id.clone(),
            title: c_old.title.clone(),
            artist: "Artist C1".to_owned(),
            album: None,
            thumbnail_url: None,
            file_path: "cache/old.opus".to_owned(),
            mime_type: Some("audio/opus".to_owned()),
            file_size: 4_000,
            cached_at: 100,
            last_accessed_at: 100,
            cache_location: "INTERNAL".to_owned(),
            kind: KIND_CACHE.to_owned(),
        })
        .await
        .expect("old cache");
    cache
        .record_cached_audio(CachedAudioRecord {
            song_id: c_new.id.clone(),
            title: c_new.title.clone(),
            artist: "Artist C2".to_owned(),
            album: None,
            thumbnail_url: None,
            file_path: "cache/new.opus".to_owned(),
            mime_type: Some("audio/opus".to_owned()),
            file_size: 5_000,
            cached_at: 200,
            last_accessed_at: 200,
            cache_location: "INTERNAL".to_owned(),
            kind: KIND_CACHE.to_owned(),
        })
        .await
        .expect("new cache");

    let before = cache.usage_summary().await.expect("summary");
    assert_eq!(before.download_bytes, 10_000);
    assert_eq!(before.cache_bytes, 9_000);

    // Budget 6_000 evicts ONLY `c_old` (4_000), retaining `c_new` (5_000 <= 6_000) and NEVER touching `dl_rec`.
    let evicted = cache.enforce_cache_budget(6_000).await.expect("evict");
    assert_eq!(evicted.len(), 1);
    assert_eq!(evicted[0].song_id, c_old.id);
    assert!(
        cache
            .get_cached_audio(c_new.id.clone())
            .await
            .expect("get c_new")
            .is_some()
    );
    assert!(
        cache
            .get_cached_audio(s_keep.id.clone())
            .await
            .expect("get dl")
            .is_some()
    );

    let after = cache.usage_summary().await.expect("after");
    assert_eq!(after.cache_bytes, 5_000);
    assert_eq!(after.download_bytes, 10_000);
}
