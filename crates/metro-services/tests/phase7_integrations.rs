use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use metro_core::win_dpapi::platform_secret_cipher;
use metro_core::{
    AlbumTiny, ArtistTiny, BrowseId, ChannelId, LyricsProvider, LyricsRecord, MetroDb, MetroError,
    MetroPaths, PlaybackResume, PlaylistOccurrence, SecretString, SettingsStore, SongItem, VideoId,
    combined_lyrics_offset_ms, lyrics_position_for_offset,
};
use metro_services::{
    DownloadQueueEntry, DownloadQueueService, DownloadState, DownloadsConfig, ImportSourceType,
    KIND_DOWNLOAD, LastFmCredentials, LyricsAiCredentials, LyricsConfig, LyricsLookupQuery,
    MatchConfidence, MetroBackend, PlaylistImportConfig, RecognitionConfig, RecognitionRequest,
    ScrobbleConfig, ScrobbleProvider, SourceProviderCredentials, generate_shazam_signature,
    md5_hex, normalize_listenbrainz_api_root, parse_amazon_music_json_or_html,
    parse_apple_music_html_or_json, parse_deezer_json, parse_tidal_html_or_json,
    parse_universal_playlist, romanize_kana, sign_lastfm_params,
};
use metro_yt::{HttpTransportConfig, InnerTubeClient, InnerTubeEndpoints, YouTubeLocale};
use reqwest::Client;
use serde_json::json;
use std::collections::BTreeMap;
use std::f64::consts::PI;
use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn sample_song(id: &str, title: &str, artist_name: &str, duration_secs: i64) -> SongItem {
    SongItem {
        id: VideoId::new(id).expect("vid"),
        title: title.to_owned(),
        thumbnail: Some(format!("https://img.example.invalid/{id}.jpg")),
        artists: vec![ArtistTiny {
            id: Some(ChannelId::new("UC_test_artist").expect("cid")),
            name: artist_name.to_owned(),
            thumbnail: None,
        }],
        album: Some(AlbumTiny {
            id: Some(BrowseId::new("MPREb_testalbum").expect("aid")),
            name: "Test Album".to_owned(),
        }),
        duration_secs: Some(duration_secs),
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

fn wiremock_yt_client(music: &MockServer, www: &MockServer) -> Arc<InnerTubeClient> {
    let music_url = Url::parse(&format!("{}/youtubei/v1/", music.uri())).expect("music uri");
    let www_url = Url::parse(&format!("{}/youtubei/v1/", www.uri())).expect("www uri");
    let cfg = HttpTransportConfig {
        connect_timeout: Duration::from_secs(3),
        request_timeout: Duration::from_secs(3),
        endpoints: InnerTubeEndpoints::custom(music_url, www_url).expect("endpoints"),
    };
    Arc::new(InnerTubeClient::new(cfg, YouTubeLocale::default()).expect("client"))
}

fn temp_settings_store(dir: &TempDir) -> Arc<Mutex<SettingsStore>> {
    let paths = MetroPaths::from_root(dir.path());
    let store = SettingsStore::open_with_cipher(paths, platform_secret_cipher()).expect("settings");
    Arc::new(Mutex::new(store))
}

fn test_crc32(bytes: &[u8]) -> u32 {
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

#[tokio::test]
async fn lyrics_provider_order_miss_cache_protection_romanization_translation_and_opt_out() {
    let mock = MockServer::start().await;
    let db = MetroDb::open_in_memory().expect("db");
    let backend = MetroBackend::new();
    let cancel = CancellationToken::new();

    let cfg = LyricsConfig {
        enabled: true,
        youtube_captions_enabled: false,
        prefer_video_providers: true,
        provider_order_csv: "LrcLib,BetterLyrics,KuGou".to_owned(),
        romanization_enabled: true,
        romanize_japanese: true,
        translation_enabled: true,
        translation_target_language: "DE".to_owned(),
        ..LyricsConfig::default()
    };
    let svc = backend.lyrics_service(db.clone(), Client::new(), cfg);
    svc.set_provider_endpoint(LyricsProvider::LrcLib, mock.uri());
    svc.set_provider_endpoint(LyricsProvider::BetterLyrics, mock.uri());
    svc.set_provider_endpoint(LyricsProvider::KuGou, mock.uri());

    // Priority order honors video preference when enabled, and exact CSV ordering when disabled.
    let video_first = svc.ordered_providers();
    assert_eq!(video_first[0], LyricsProvider::YouTube);
    svc.set_config(LyricsConfig {
        prefer_video_providers: false,
        ..svc.config()
    });
    let order = svc.ordered_providers();
    assert_eq!(order[0], LyricsProvider::LrcLib);
    assert_eq!(order[1], LyricsProvider::BetterLyrics);

    // LrcLib candidate filtering: skips instrumental, skips distant duration, picks exact match.
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {
                "id": 1,
                "name": "Wake Me Up",
                "artistName": "Avicii",
                "duration": 247.0,
                "instrumental": true,
                "syncedLyrics": "[00:01.00]should ignore"
            },
            {
                "id": 2,
                "name": "Wake Me Up",
                "artistName": "Avicii",
                "duration": 180.0,
                "instrumental": false,
                "syncedLyrics": "[00:01.00]wrong duration"
            },
            {
                "id": 3,
                "name": "Wake Me Up",
                "artistName": "Avicii",
                "duration": 248.0,
                "instrumental": false,
                "syncedLyrics": "[00:02.00]さくらが さく\n[00:05.00]Second line"
            }
        ])))
        .mount(&mock)
        .await;

    let song = sample_song("lyr_song_1", "Wake Me Up", "Avicii", 247);
    db.upsert_song(&song).expect("upsert song");

    let q = LyricsLookupQuery {
        song_id: song.id.as_str().to_owned(),
        title: song.title.clone(),
        artist: "Avicii".to_owned(),
        album: None,
        duration_secs: song.duration_secs,
    };
    let resolved = svc
        .fetch_or_load(&q, false, 10_000, &cancel)
        .await
        .expect("fetch ok")
        .expect("lyrics found");
    assert!(!resolved.from_cache);
    assert_eq!(resolved.record.provider, "LrcLib");
    assert_eq!(resolved.entries.len(), 2);
    assert_eq!(
        resolved.entries[0].romanized_text.as_deref(),
        Some("sakuraga saku")
    );
    assert_eq!(romanize_kana("トウキョウ カタカナ"), "toukyou katakana");

    // Per-song & global offsets
    assert!(
        svc.set_offset(song.id.as_str(), -350)
            .await
            .expect("offset")
    );
    let combined = combined_lyrics_offset_ms(-350, 150);
    assert_eq!(combined, -200);
    assert_eq!(lyrics_position_for_offset(1_000, combined), 800);

    // AI DeepL translation: redacted Debug, 401 -> AuthExpired, 200 -> cached across repeated calls.
    let ai_creds = LyricsAiCredentials {
        provider_id: "DeepL".to_owned(),
        base_url: mock.uri(),
        model: "deepl-v2".to_owned(),
        api_key: None,
        deepl_api_key: Some(SecretString::new("DEEPL_SECRET_XYZ")),
        keyless_free_tier: false,
    };
    let dbg_str = format!("{ai_creds:?}");
    assert!(!dbg_str.contains("DEEPL_SECRET_XYZ"));
    svc.set_ai_credentials(Some(ai_creds));

    let deepl_401 = Mock::given(method("POST"))
        .and(path("/v2/translate"))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount_as_scoped(&mock)
        .await;
    let auth_err = svc
        .translate_and_cache(song.id.as_str(), &cancel)
        .await
        .expect_err("401 should fail auth");
    assert!(matches!(auth_err, MetroError::AuthExpired { .. }));
    drop(deepl_401);

    let deepl_ok = Mock::given(method("POST"))
        .and(path("/v2/translate"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "translations": [
                {"text": "Die Kirschblüten blühen"},
                {"text": "Zweite Zeile"}
            ]
        })))
        .expect(1)
        .mount_as_scoped(&mock)
        .await;
    let first_tx = svc
        .translate_and_cache(song.id.as_str(), &cancel)
        .await
        .expect("deepl ok");
    assert_eq!(first_tx, vec!["Die Kirschblüten blühen", "Zweite Zeile"]);
    // Second call with identical source hash + config uses cached DB translations (expect(1) verifies 0 extra HTTP).
    let second_tx = svc
        .translate_and_cache(song.id.as_str(), &cancel)
        .await
        .expect("cached translation");
    assert_eq!(second_tx, first_tx);
    drop(deepl_ok);

    // User-selected lyrics must remain protected even on force_refresh = true!
    let custom = svc
        .save_user_lyrics(
            song.id.as_str(),
            "[00:00.00]User custom line",
            Some("Verified manually"),
        )
        .await
        .expect("save user lyrics");
    assert!(custom.is_user_selected);
    let refreshed = svc
        .fetch_or_load(&q, true, 20_000, &cancel)
        .await
        .expect("force refresh returns user selection")
        .expect("still present");
    assert!(refreshed.from_cache);
    assert_eq!(refreshed.entries[0].text, "User custom line");

    // Miss caching when no providers return matches.
    let miss_song = sample_song("lyr_miss_1", "Unknown Instrumental", "Nobody", 123);
    db.upsert_song(&miss_song).expect("upsert miss song");
    mock.reset().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(404))
        .expect(2)
        .mount(&mock)
        .await;
    let miss_q = LyricsLookupQuery {
        song_id: miss_song.id.as_str().to_owned(),
        title: "Unknown Instrumental".to_owned(),
        artist: "Nobody".to_owned(),
        album: None,
        duration_secs: Some(123),
    };
    assert!(
        svc.fetch_or_load(&miss_q, false, 100_000, &cancel)
            .await
            .expect("first miss ok")
            .is_none()
    );
    // Subsequent call within miss TTL must return None cleanly WITHOUT hitting HTTP again.
    assert!(
        svc.fetch_or_load(&miss_q, false, 100_500, &cancel)
            .await
            .expect("cached miss ok")
            .is_none()
    );

    // Legacy protected row immutability check.
    let legacy_song = sample_song("lyr_legacy_1", "Legacy Track", "Artist", 200);
    db.upsert_song(&legacy_song).expect("upsert legacy");
    let mut leg = LyricsRecord::blank(legacy_song.id.as_str());
    leg.lyrics = "[00:01.00]Legacy line".to_owned();
    leg.is_legacy_protected = true;
    db.cache_lyrics_if_unchanged(&leg, None, true)
        .expect("seed legacy");
    let leg_res = svc
        .fetch_or_load(
            &LyricsLookupQuery {
                song_id: legacy_song.id.as_str().to_owned(),
                title: "Legacy Track".to_owned(),
                artist: "Artist".to_owned(),
                album: None,
                duration_secs: Some(200),
            },
            true,
            200_000,
            &cancel,
        )
        .await
        .expect("legacy protected")
        .expect("legacy present");
    assert_eq!(leg_res.entries[0].text, "Legacy line");

    // Disabled opt-in feature flag blocks requests cleanly.
    svc.set_enabled(false);
    let disabled_err = svc
        .fetch_or_load(&q, false, 300_000, &cancel)
        .await
        .expect_err("disabled flag should fail");
    assert!(matches!(disabled_err, MetroError::Unsupported(_)));
}

#[tokio::test]
async fn scrobble_md5_auth_lifecycle_backoff_expiry_hold_and_opt_out() {
    // RFC 1321 MD5 + Last.fm signature test vectors
    assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
    let mut params = BTreeMap::new();
    params.insert("api_key".to_owned(), "KEY1".to_owned());
    params.insert("method".to_owned(), "track.scrobble".to_owned());
    let sig = sign_lastfm_params(&params, "SECRET1");
    assert_eq!(sig, md5_hex(b"api_keyKEY1methodtrack.scrobbleSECRET1"));

    assert_eq!(
        normalize_listenbrainz_api_root(" https://lb.example.test/1/ "),
        Some("https://lb.example.test/1".to_owned())
    );
    assert!(normalize_listenbrainz_api_root("ftp://bad.host").is_none());

    let lfm_mock = MockServer::start().await;
    let lb_mock = MockServer::start().await;
    let db = MetroDb::open_in_memory().expect("db");
    let backend = MetroBackend::new();
    let svc = backend.scrobble_service(db.clone(), Client::new(), ScrobbleConfig::default());
    let cancel = CancellationToken::new();

    // Invalid Last.fm credentials -> AuthExpired
    let bad_lfm = Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"error": 4, "message": "Invalid authentication token"})),
        )
        .mount_as_scoped(&lfm_mock)
        .await;
    let err = svc
        .connect_lastfm_mobile_session(
            &lfm_mock.uri(),
            SecretString::new("LFM_KEY_SECRET"),
            SecretString::new("LFM_API_SECRET"),
            "alice",
            &SecretString::new("WRONG_PASS"),
            &cancel,
        )
        .await
        .expect_err("bad creds rejected");
    assert!(matches!(err, MetroError::AuthExpired { .. }));
    drop(bad_lfm);

    // Valid Last.fm auth + redacted Debug check
    let ok_lfm_auth = Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"session": {"name": "alice", "key": "SK_ALICE_1"}})),
        )
        .mount_as_scoped(&lfm_mock)
        .await;
    let creds = svc
        .connect_lastfm_mobile_session(
            &lfm_mock.uri(),
            SecretString::new("LFM_KEY_SECRET"),
            SecretString::new("LFM_API_SECRET"),
            "alice",
            &SecretString::new("GOOD_PASS"),
            &cancel,
        )
        .await
        .expect("lfm auth ok");
    let creds_dbg = format!("{creds:?}");
    assert!(!creds_dbg.contains("SK_ALICE_1"));
    assert!(!creds_dbg.contains("LFM_API_SECRET"));
    drop(ok_lfm_auth);

    // ListenBrainz /validate-token reject vs accept
    let bad_lb = Mock::given(method("GET"))
        .and(path("/1/validate-token"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"valid": false})))
        .mount_as_scoped(&lb_mock)
        .await;
    let lb_err = svc
        .connect_listenbrainz(
            &format!("{}/1", lb_mock.uri()),
            SecretString::new("BAD_LB_TOKEN"),
            &cancel,
        )
        .await
        .expect_err("invalid lb token");
    assert!(matches!(lb_err, MetroError::AuthExpired { .. }));
    drop(bad_lb);

    let ok_lb_auth = Mock::given(method("GET"))
        .and(path("/1/validate-token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"valid": true, "user_name": "alice_lb"})),
        )
        .mount_as_scoped(&lb_mock)
        .await;
    let lb_creds = svc
        .connect_listenbrainz(
            &format!("{}/1", lb_mock.uri()),
            SecretString::new("GOOD_LB_TOKEN"),
            &cancel,
        )
        .await
        .expect("lb auth ok");
    assert!(!format!("{lb_creds:?}").contains("GOOD_LB_TOKEN"));
    drop(ok_lb_auth);

    // Threshold enforcement
    assert!(!svc.should_scrobble(10_000, Some(20), false));
    assert!(!svc.should_scrobble(40_000, Some(200), true));
    assert!(svc.should_scrobble(100_000, Some(200), false));

    let song = sample_song("scr_song_1", "Levels", "Avicii", 200);
    let queued = svc
        .enqueue_scrobble(&song, 1_700_000_000, "sub-1")
        .await
        .expect("enqueue both providers");
    assert_eq!(queued.len(), 2);

    // First flush:
    // - Last.fm returns error 9 (session expired) -> held for reauth WITHOUT removing row!
    // - ListenBrainz returns 429 Retry-After: 120 -> backed off >= 120_000 ms!
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"error": 9, "message": "Invalid session key"})),
        )
        .mount(&lfm_mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/1/submit-listens"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "120"))
        .mount(&lb_mock)
        .await;

    let report1 = svc
        .flush_pending_scrobbles(1_000_000, &cancel)
        .await
        .expect("flush 1");
    assert_eq!(report1.held_for_reauth, 1);
    assert_eq!(report1.retried, 1);
    assert!(svc.lastfm_session().expect("session").session_expired);

    let pending_after_1 = svc.list_pending().await.expect("list pending");
    assert_eq!(pending_after_1.len(), 2);
    let lb_row = pending_after_1
        .iter()
        .find(|p| p.provider == ScrobbleProvider::ListenBrainz.as_db_str())
        .expect("lb row");
    assert_eq!(lb_row.attempt_count, 1);
    assert!(lb_row.next_attempt_at_ms >= 1_000_000 + 120_000);

    // Reconnect SAME Last.fm user with fresh session + ListenBrainz returns 200 ok
    lfm_mock.reset().await;
    lb_mock.reset().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"scrobbles": {"@attr": {"accepted": 1, "ignored": 0}}})),
        )
        .mount(&lfm_mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/1/submit-listens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "ok"})))
        .mount(&lb_mock)
        .await;

    svc.connect_lastfm(LastFmCredentials {
        session_key: SecretString::new("SK_ALICE_2"),
        session_expired: false,
        ..creds.clone()
    })
    .await
    .expect("reauth same user");

    let report2 = svc
        .flush_pending_scrobbles(lb_row.next_attempt_at_ms + 1, &cancel)
        .await
        .expect("flush 2");
    assert_eq!(report2.succeeded, 2);
    assert!(svc.list_pending().await.expect("empty").is_empty());

    // Simulate app restart restore: same account preserves offline queued scrobbles; switching accounts purges!
    svc.enqueue_scrobble(&song, 1_700_000_050, "sub-restart")
        .await
        .expect("enqueue before restart");
    let restarted = backend.scrobble_service(db.clone(), Client::new(), ScrobbleConfig::default());
    restarted
        .connect_lastfm(creds.clone())
        .await
        .expect("restore same user on restart");
    let preserved = restarted.list_pending().await.expect("preserved");
    assert_eq!(preserved.len(), 2);
    assert_eq!(
        preserved
            .iter()
            .filter(|r| r.provider == ScrobbleProvider::LastFm.as_db_str())
            .count(),
        1
    );
    restarted
        .connect_lastfm(LastFmCredentials {
            username: "bob".to_owned(),
            ..creds
        })
        .await
        .expect("switch user purges alice lfm queue");
    assert!(
        restarted
            .list_pending()
            .await
            .expect("after switch")
            .into_iter()
            .all(|r| r.provider != ScrobbleProvider::LastFm.as_db_str())
    );
    // Notice ListenBrainz queue row from `sub-restart` stayed intact until ListenBrainz user switch/flush.
    let _ = db.clear_pending_scrobbles(ScrobbleProvider::ListenBrainz.as_db_str());

    // Now-playing sends updates when enabled.
    svc.send_now_playing(&song, &cancel)
        .await
        .expect("now playing ok");

    // Permanent 400 failure removes pending ListenBrainz row; disconnect purges Last.fm pending rows.
    svc.enqueue_scrobble(&song, 1_700_000_100, "sub-2")
        .await
        .expect("enqueue 2");
    lb_mock.reset().await;
    Mock::given(method("POST"))
        .and(path("/1/submit-listens"))
        .respond_with(ResponseTemplate::new(400).set_body_string("bad payload"))
        .mount(&lb_mock)
        .await;
    // Disconnect Last.fm verifies disconnect purge, leaving only LB row for permanent drop test.
    svc.disconnect_lastfm().await.expect("disconnect lfm");
    assert_eq!(svc.list_pending().await.expect("only lb").len(), 1);

    let report3 = svc
        .flush_pending_scrobbles(2_000_000, &cancel)
        .await
        .expect("flush 3");
    assert_eq!(report3.dropped_permanent, 1);
    assert!(svc.list_pending().await.expect("purged").is_empty());

    // Disabled opt-in flag
    svc.set_enabled(false);
    let err = svc
        .flush_pending_scrobbles(3_000_000, &cancel)
        .await
        .expect_err("disabled rejected");
    assert!(matches!(err, MetroError::Unsupported(_)));
}

#[tokio::test]
async fn playlist_import_formats_isolation_confidence_unresolved_and_opt_out() {
    // 1. UTF-16LE BOM + CSV `sep=;` + quotes
    let csv_src = "sep=;\r\nTitle;Artist;Duration\r\n\"Wake Me Up\";\"Avicii\";4:07\r\n\"Lonely Track\";\"\";180\r\n";
    let mut utf16_bytes = vec![0xFFu8, 0xFEu8];
    for u in csv_src.encode_utf16() {
        utf16_bytes.extend_from_slice(&u.to_le_bytes());
    }
    let csv_parsed = parse_universal_playlist(&utf16_bytes, Some("my_list.csv")).expect("csv ok");
    assert_eq!(csv_parsed.source, ImportSourceType::Csv);
    assert_eq!(csv_parsed.tracks.len(), 2);
    assert_eq!(csv_parsed.tracks[0].title, "Wake Me Up");
    assert_eq!(csv_parsed.tracks[0].artist, "Avicii");
    assert_eq!(csv_parsed.tracks[0].duration_secs, Some(247));

    // 2. M3U with Metrolist extensions & YouTube URL (including `#METROLIST:ARTIST-LENGTH` with leading dash title)
    let m3u = "\
#EXTM3U
#PLAYLIST:Roadtrip Mix
#METROLIST:TITLE-ONLY
#EXTINF:215,Title - Kept Intact
https://music.youtube.com/watch?v=vidExact001
#METROLIST:ARTIST-LENGTH:4
#EXTINF:190,ABBA - Dancing Queen
local/dancing_queen.mp3
#METROLIST:ARTIST-LENGTH:5
#EXTINF:120,A - B - - Intro
local/intro.mp3
";
    let m3u_parsed = parse_universal_playlist(m3u.as_bytes(), None).expect("m3u ok");
    assert_eq!(m3u_parsed.title, "Roadtrip Mix");
    assert_eq!(m3u_parsed.tracks.len(), 3);
    assert_eq!(m3u_parsed.tracks[0].title, "Title - Kept Intact");
    assert_eq!(m3u_parsed.tracks[0].artist, "");
    assert_eq!(
        m3u_parsed.tracks[0].video_id.as_ref().map(VideoId::as_str),
        Some("vidExact001")
    );
    assert_eq!(m3u_parsed.tracks[1].artist, "ABBA");
    assert_eq!(m3u_parsed.tracks[1].title, "Dancing Queen");
    assert_eq!(m3u_parsed.tracks[2].artist, "A - B");
    assert_eq!(m3u_parsed.tracks[2].title, "- Intro");

    // 3. Checked-in Tidal HTML fixture (`playlist-avicii.html`)
    let tidal_html = include_str!("fixtures/tidal/playlist-avicii.html");
    let tidal_parsed = parse_tidal_html_or_json(tidal_html, 100).expect("tidal fixture ok");
    assert_eq!(tidal_parsed.source, ImportSourceType::Tidal);
    assert!(!tidal_parsed.tracks.is_empty());

    // 4. Deezer / Apple Music / Amazon Music / Spotify parsers
    let deezer_parsed = parse_deezer_json(
        r#"{"title":"DZ Mix","tracks":{"data":[{"title":"Hey Brother","artist":{"name":"Avicii"},"duration":255}]}}"#,
    )
    .expect("deezer ok");
    assert_eq!(deezer_parsed.tracks[0].title, "Hey Brother");

    let apple_html = r#"<html><script type="application/json" id="serialized-server-data">{"data":{"title":"Apple List","items":[{"attributes":{"name":"Levels","artistName":"Avicii","durationInMillis":200000}}]}}</script></html>"#;
    let apple_parsed = parse_apple_music_html_or_json(apple_html).expect("apple ok");
    assert_eq!(apple_parsed.tracks[0].title, "Levels");

    let amazon_parsed = parse_amazon_music_json_or_html(
        r#"{"title":"AMZ List","items":[{"primaryText":"Silhouettes","secondaryText":"Avicii"}]}"#,
    )
    .expect("amazon ok");
    assert_eq!(amazon_parsed.tracks[0].title, "Silhouettes");

    // 5. Isolation + Catalog Match Confidence + Explicit Unresolved + DB Persistence
    let source_server = MockServer::start().await;
    let yt_music = MockServer::start().await;
    let yt_www = MockServer::start().await;
    let cancel = CancellationToken::new();

    // Source embed server expects Spotify bearer token
    Mock::given(method("GET"))
        .and(path("/playlist/123"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            r#"<html><script id="__NEXT_DATA__">{"props":{"pageProps":{"state":{"data":{"entity":{"name":"Spotify Set","trackList":[{"title":"Wake Me Up","subtitle":"Avicii","duration":247000},{"title":"Nonexistent Ghost Song","subtitle":"Phantom Artist","duration":180000}]}}}}}}</script></html>"#,
        ))
        .mount(&source_server)
        .await;

    // YouTube Music catalog search mock: returns match for Wake Me Up, empty for Phantom
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .respond_with(|req: &wiremock::Request| {
            let body = std::str::from_utf8(&req.body).unwrap_or("");
            if body.contains("Wake Me Up") {
                ResponseTemplate::new(200).set_body_json(json!({
                    "contents": {
                        "sectionListRenderer": {
                            "contents": [{
                                "musicShelfRenderer": {
                                    "contents": [{
                                        "musicResponsiveListItemRenderer": {
                                            "flexColumns": [
                                                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Wake Me Up"}]}}},
                                                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Avicii"}]}}}
                                            ],
                                            "playlistItemData": {"videoId": "vid_wake_me_up"}
                                        }
                                    }]
                                }
                            }]
                        }
                    }
                }))
            } else {
                ResponseTemplate::new(200).set_body_json(json!({}))
            }
        })
        .mount(&yt_music)
        .await;

    let db = MetroDb::open_in_memory().expect("db");
    let backend = MetroBackend::new();
    let yt_client = wiremock_yt_client(&yt_music, &yt_www);
    let mut svc = backend
        .playlist_import_service(db.clone(), Some(yt_client), PlaylistImportConfig::default())
        .expect("import service");

    let source_creds = SourceProviderCredentials {
        provider: None,
        bearer_token: Some(SecretString::new("SOURCE_SECRET_TOKEN_XYZ")),
        cookie: Some(SecretString::new("source_cookie=SECRET_ABC")),
    };
    assert!(!format!("{source_creds:?}").contains("SOURCE_SECRET_TOKEN_XYZ"));

    let fetch_url = format!("{}/playlist/123", source_server.uri());
    let fetched = svc
        .fetch_remote_playlist(&fetch_url, Some(&source_creds), &cancel)
        .await
        .expect("fetch source ok");
    let src_reqs = source_server.received_requests().await.unwrap();
    assert_eq!(src_reqs.len(), 1);
    assert_eq!(
        src_reqs[0]
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some("Bearer SOURCE_SECRET_TOKEN_XYZ")
    );

    let report = svc
        .match_tracks(&fetched, None, &[], &cancel)
        .await
        .expect("match ok");
    assert_eq!(report.matched.len(), 1);
    assert_eq!(report.matched[0].song.id.as_str(), "vid_wake_me_up");
    assert_eq!(report.matched[0].confidence, MatchConfidence::High);
    assert_eq!(report.unresolved.len(), 1);
    assert_eq!(report.unresolved[0].title, "Nonexistent Ghost Song");

    // Verify ZERO source-provider Authorization / Cookie headers reached YouTube catalog endpoint!
    let yt_reqs = yt_music.received_requests().await.unwrap();
    assert!(!yt_reqs.is_empty());
    for req in yt_reqs {
        assert!(!req.headers.contains_key("authorization"));
        assert!(!req.headers.contains_key("cookie"));
    }

    // Import into local playlist and confirm persisted `import_track_match` rows
    let outcome = svc
        .import_to_local_playlist(&report, None)
        .await
        .expect("import local ok");
    assert_eq!(outcome.imported_count, 1);
    assert_eq!(outcome.unresolved.len(), 1);
    let cached_matches = db
        .list_import_track_matches(&outcome.playlist.id, report.source.as_db_provider())
        .expect("list cache");
    assert_eq!(cached_matches.len(), 1);
    assert_eq!(cached_matches[0].song_id.as_str(), "vid_wake_me_up");

    // Disabled opt-in flag
    svc.set_config(PlaylistImportConfig {
        enabled: false,
        ..PlaylistImportConfig::default()
    });
    assert!(matches!(
        svc.parse_bytes(m3u.as_bytes(), None),
        Err(MetroError::InvalidInput(_))
    ));
}

#[tokio::test]
async fn downloads_url_validation_recovery_range_integrity_cleanup_and_opt_out() {
    let dir = TempDir::new().expect("tempdir");
    let settings = temp_settings_store(&dir);
    let db = MetroDb::open_in_memory().expect("db");
    let downloads_dir = dir.path().join("downloads");
    let backend = MetroBackend::new();
    let cancel = CancellationToken::new();

    // Production service enforces strict HTTPS googlevideo/youtube /videoplayback URL validation.
    let strict_svc = backend
        .download_queue_service(
            db.clone(),
            settings.clone(),
            downloads_dir.clone(),
            DownloadsConfig::default(),
        )
        .expect("strict download service");
    assert!(
        strict_svc
            .validate_media_url("https://rr1---sn.googlevideo.com/videoplayback?id=abc")
            .is_ok()
    );
    assert!(
        strict_svc
            .validate_media_url("http://rr1---sn.googlevideo.com/videoplayback")
            .is_err()
    );
    assert!(
        strict_svc
            .validate_media_url("https://evil.example/videoplayback")
            .is_err()
    );
    assert!(
        strict_svc
            .validate_media_url("https://user:pass@rr1---sn.googlevideo.com/videoplayback")
            .is_err()
    );
    assert!(
        strict_svc
            .validate_media_url("https://rr1---sn.googlevideo.com/other")
            .is_err()
    );

    // Range resume, redirect rejection, integrity verification, and atomic staging on loopback mock.
    let mock = MockServer::start().await;
    let svc = DownloadQueueService::with_loopback_origin_for_tests(
        db.clone(),
        settings.clone(),
        downloads_dir.clone(),
        DownloadsConfig::default(),
        &mock.uri(),
    )
    .expect("loopback service");

    let payload: Vec<u8> = (0..1_600usize).map(|i| (i % 251) as u8).collect();
    let full_crc = test_crc32(&payload);
    let url = format!("{}/videoplayback?id=dl_ok", mock.uri());

    let song = sample_song("dl_ok_1", "Downloaded Track", "Artist", 210);
    let mut entry = DownloadQueueEntry::from_song(song.clone(), &url);
    entry.expected_bytes = Some(payload.len() as i64);
    entry.expected_crc32 = Some(full_crc);
    svc.enqueue(entry.clone()).expect("enqueue ok");

    // Pause preserves state if enqueue is called again
    assert!(svc.pause(&song.id).expect("pause ok"));
    let re = svc
        .enqueue(entry.clone())
        .expect("enqueue preserves paused");
    assert_eq!(re.state, DownloadState::Paused);
    assert!(svc.resume(&song.id).expect("resume ok"));

    // Simulate crash recovery: write Running manually in blob, verify recover_queue -> Queued
    {
        let blob_path = settings
            .lock()
            .unwrap()
            .paths()
            .blob_file("downloadQueueState")
            .unwrap();
        let mut q: Vec<DownloadQueueEntry> =
            serde_json::from_str(&fs::read_to_string(&blob_path).unwrap()).unwrap();
        q[0].state = DownloadState::Running;
        fs::write(&blob_path, serde_json::to_vec(&q).unwrap()).unwrap();
    }
    let recovered = svc.recover_queue().expect("recover ok");
    assert_eq!(recovered[0].state, DownloadState::Queued);

    // Seed partial `.part` file (first 600 bytes) to exercise HTTP Range resume (`206 Partial Content`)
    fs::create_dir_all(&downloads_dir).expect("mkdir");
    let part_path = svc.part_file_path(&song.id);
    fs::write(&part_path, &payload[..600]).expect("seed partial");

    let tail = payload[600..].to_vec();
    Mock::given(method("GET"))
        .and(path("/videoplayback"))
        .respond_with(move |req: &wiremock::Request| {
            let range = req.headers.get("range").and_then(|v| v.to_str().ok());
            assert_eq!(range, Some("bytes=600-"));
            ResponseTemplate::new(206)
                .insert_header("Content-Range", "bytes 600-1599/1600")
                .insert_header("Content-Type", "audio/mp4")
                .set_body_bytes(tail.clone())
        })
        .mount(&mock)
        .await;

    let cached = svc
        .process_song(&song.id, &cancel)
        .await
        .expect("range download + integrity ok");
    assert_eq!(cached.kind, KIND_DOWNLOAD);
    assert_eq!(cached.file_size, 1_600);
    assert!(!part_path.exists());
    let final_path = svc.final_file_path(&song.id);
    assert_eq!(fs::read(&final_path).expect("final bytes"), payload);
    assert!(db.get_song(&song.id).expect("get song").is_some());
    assert!(
        db.get_cached_audio(&song.id)
            .expect("cached audio")
            .is_some()
    );

    // Untrusted redirect host is rejected cleanly
    let bad_redir_song = sample_song("dl_redir", "Bad Redirect", "Artist", 210);
    mock.reset().await;
    Mock::given(method("GET"))
        .and(path("/videoplayback"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", "http://evil.example/videoplayback"),
        )
        .mount(&mock)
        .await;
    svc.enqueue(DownloadQueueEntry::from_song(
        bad_redir_song.clone(),
        format!("{}/videoplayback", mock.uri()),
    ))
    .expect("enqueue redir");
    assert!(svc.process_song(&bad_redir_song.id, &cancel).await.is_err());
    assert!(
        db.get_cached_audio(&bad_redir_song.id)
            .expect("no poison")
            .is_none()
    );

    // Bad CRC32 removes `.part` and marks Failed without poisoning `cached_audio`
    let bad_crc_song = sample_song("dl_badcrc", "Corrupt Download", "Artist", 210);
    mock.reset().await;
    Mock::given(method("GET"))
        .and(path("/videoplayback"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(payload.clone()))
        .mount(&mock)
        .await;
    let mut bad_crc_entry = DownloadQueueEntry::from_song(
        bad_crc_song.clone(),
        format!("{}/videoplayback", mock.uri()),
    );
    bad_crc_entry.expected_bytes = Some(payload.len() as i64);
    bad_crc_entry.expected_crc32 = Some(full_crc ^ 0xFFFF_FFFF);
    svc.enqueue(bad_crc_entry).expect("enqueue crc");
    assert!(svc.process_song(&bad_crc_song.id, &cancel).await.is_err());
    assert!(!svc.part_file_path(&bad_crc_song.id).exists());
    assert!(
        db.get_cached_audio(&bad_crc_song.id)
            .expect("no poison")
            .is_none()
    );

    // Opt-out feature flag
    let mut disabled_svc = svc;
    disabled_svc.set_config(DownloadsConfig {
        enabled: false,
        ..DownloadsConfig::default()
    });
    assert!(matches!(
        disabled_svc.enqueue(entry),
        Err(MetroError::InvalidInput(_))
    ));
}

#[tokio::test]
async fn recognition_user_guard_fft_signature_isolation_status_privacy_retention_and_opt_out() {
    let mock = MockServer::start().await;
    let db = MetroDb::open_in_memory().expect("db");
    let backend = MetroBackend::new();
    let cancel = CancellationToken::new();

    // Synthesize 2.5 seconds of 16 kHz mono 16-bit LE PCM containing rich tonal peaks
    // across all 4 Shazam bands (440 Hz, 900 Hz, 2100 Hz, 4200 Hz).
    let sample_count = 16_000 * 5 / 2;
    let mut pcm_bytes = Vec::with_capacity(sample_count * 2);
    for n in 0..sample_count {
        let t = n as f64 / 16_000.0;
        let v = 6_000.0 * (2.0 * PI * 440.0 * t).sin()
            + 5_000.0 * (2.0 * PI * 900.0 * t).sin()
            + 4_000.0 * (2.0 * PI * 2_100.0 * t).sin()
            + 3_000.0 * (2.0 * PI * 4_200.0 * t).sin();
        pcm_bytes.extend_from_slice(&(v as i16).to_le_bytes());
    }

    // Pure-Rust FFT signature verification (prefix, determinism, magic header + IEEE CRC-32)
    let (sig1, dur1) = generate_shazam_signature(&pcm_bytes).expect("sig1");
    let (sig2, dur2) = generate_shazam_signature(&pcm_bytes).expect("sig2");
    assert_eq!(sig1, sig2);
    assert_eq!(dur1, 2_500);
    assert_eq!(dur2, 2_500);
    let b64 = sig1
        .strip_prefix("data:audio/vnd.shazam.sig;base64,")
        .expect("shazam prefix");
    let raw = STANDARD.decode(b64).expect("base64 valid");
    assert_eq!(&raw[0..4], &0xcafe_2580u32.to_le_bytes());
    let stored_crc = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
    assert_eq!(stored_crc, test_crc32(&raw[8..]));

    let mut svc = backend
        .recognition_service(
            db.clone(),
            RecognitionConfig {
                enabled: true,
                save_to_history: true,
                retention_days: Some(30),
                max_history_entries: Some(2),
                min_request_interval_ms: 0,
                endpoint_base_url: mock.uri(),
            },
        )
        .expect("recog svc");

    // 1. User-initiated safety guard rejects background calls!
    let bg_req = RecognitionRequest {
        pcm_i16_le: pcm_bytes.clone(),
        user_initiated: false,
        locale_hl: "en-US".to_owned(),
        locale_gl: "US".to_owned(),
        timestamp_secs: Some(1_700_000_000),
    };
    assert!(matches!(
        svc.recognize(&bg_req, &cancel).await,
        Err(MetroError::InvalidInput(_))
    ));

    // 2. HTTP 404 returns non-retryable Unavailable
    let not_found_guard = Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount_as_scoped(&mock)
        .await;
    let user_req = RecognitionRequest {
        user_initiated: true,
        ..bg_req
    };
    let e404 = svc
        .recognize(&user_req, &cancel)
        .await
        .expect_err("404 unavailable");
    assert!(matches!(e404, MetroError::Unavailable(_)));
    assert!(!e404.is_retryable());
    drop(not_found_guard);

    // 3. HTTP 429 retries and succeeds on retry with HTTP 200; verifies third-party isolation (no cookies/auth).
    let retry_guard = Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "1"))
        .up_to_n_times(1)
        .mount_as_scoped(&mock)
        .await;
    let ok_guard = Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "tagid": "tag-1",
            "track": {
                "key": "shz_42",
                "title": "Levels",
                "subtitle": "Avicii",
                "isrc": "SEUM71101428",
                "url": "https://www.shazam.com/track/42",
                "images": {"coverart": "https://img.example/c.jpg", "coverarthq": "https://img.example/chq.jpg"},
                "genres": {"primary": "Electronic"},
                "sections": [{
                    "type": "SONG",
                    "metadata": [
                        {"title": "Album", "text": "True"},
                        {"title": "Released", "text": "2011"},
                        {"title": "Label", "text": "LE7ELS"}
                    ]
                }],
                "hub": {
                    "options": [
                        {"type": "openin", "providername": "applemusic", "actions": [{"uri": "https://music.apple.com/x"}]},
                        {"type": "video", "actions": [{"uri": "https://www.youtube.com/watch?v=videoShz001"}]}
                    ],
                    "providers": [
                        {"caption": "Spotify", "actions": [{"uri": "spotify:track:123"}]}
                    ]
                }
            }
        })))
        .mount_as_scoped(&mock)
        .await;

    let outcome = svc
        .recognize(&user_req, &cancel)
        .await
        .expect("recognize ok");
    assert_eq!(outcome.title, "Levels");
    assert_eq!(outcome.artist, "Avicii");
    assert_eq!(outcome.album.as_deref(), Some("True"));
    assert_eq!(outcome.youtube_video_id.as_deref(), Some("videoShz001"));
    assert!(outcome.history_id.is_some());

    let reqs = mock.received_requests().await.unwrap();
    assert!(!reqs.is_empty());
    for req in reqs {
        assert!(!req.headers.contains_key("cookie"));
        assert!(!req.headers.contains_key("authorization"));
    }
    drop(retry_guard);
    drop(ok_guard);

    // 4. Privacy toggle `save_to_history = false` must NOT write DB history rows.
    svc.set_config(RecognitionConfig {
        save_to_history: false,
        ..svc.config().clone()
    });
    let outcome_priv = svc
        .recognize(&user_req, &cancel)
        .await
        .expect("cached hit ok");
    assert!(outcome_priv.history_id.is_none());
    assert_eq!(svc.list_history().await.expect("list").len(), 1);

    // 5. Retention pruning enforces cutoff_ms and max_history_entries (2).
    let base_now = metro_core::fs_util::now_epoch_ms();
    db.insert_recognition_history(&metro_core::RecognitionHistoryRecord {
        id: 0,
        track_id: "old".to_owned(),
        title: "Old Track".to_owned(),
        artist: "A".to_owned(),
        album: None,
        cover_art_url: None,
        cover_art_hq_url: None,
        genre: None,
        release_date: None,
        label: None,
        shazam_url: None,
        apple_music_url: None,
        spotify_url: None,
        isrc: None,
        youtube_video_id: None,
        recognized_at_ms: base_now - (45 * 86_400_000),
        liked: false,
    })
    .expect("seed old row");
    db.insert_recognition_history(&metro_core::RecognitionHistoryRecord {
        id: 0,
        track_id: "recent1".to_owned(),
        title: "Recent 1".to_owned(),
        artist: "A".to_owned(),
        album: None,
        cover_art_url: None,
        cover_art_hq_url: None,
        genre: None,
        release_date: None,
        label: None,
        shazam_url: None,
        apple_music_url: None,
        spotify_url: None,
        isrc: None,
        youtube_video_id: None,
        recognized_at_ms: base_now - 1_000,
        liked: false,
    })
    .expect("seed recent 1");
    db.insert_recognition_history(&metro_core::RecognitionHistoryRecord {
        id: 0,
        track_id: "recent2".to_owned(),
        title: "Recent 2".to_owned(),
        artist: "A".to_owned(),
        album: None,
        cover_art_url: None,
        cover_art_hq_url: None,
        genre: None,
        release_date: None,
        label: None,
        shazam_url: None,
        apple_music_url: None,
        spotify_url: None,
        isrc: None,
        youtube_video_id: None,
        recognized_at_ms: base_now - 500,
        liked: false,
    })
    .expect("seed recent 2");

    svc.prune_history(base_now).await.expect("prune ok");
    let after_prune = svc.list_history().await.expect("after prune");
    assert_eq!(after_prune.len(), 2);
    assert!(after_prune.iter().all(|r| r.track_id != "old"));

    // 6. Opt-out feature flag
    svc.set_config(RecognitionConfig {
        enabled: false,
        ..svc.config().clone()
    });
    assert!(matches!(
        svc.recognize(&user_req, &cancel).await,
        Err(MetroError::InvalidInput(_))
    ));
}
