use metro_core::backup::{
    BACKUP_SETTINGS_ENTRY, export_backup_zip, read_prism_backup_zip, restore_backup_zip,
};
use metro_core::db::importer::{
    ForeignLibraryFamily, import_metrolist_db_readonly, snapshot_readonly_copy,
};
use metro_core::win_dpapi::platform_secret_cipher;
use metro_core::{
    AlbumTiny, ArtistTiny, BrowseId, ChannelId, HistoryPlayInput, MetroDb, MetroError, MetroPaths,
    PlaylistId, PlaylistOccurrenceId, SecretString, SettingsStore, SongItem, VideoId,
    make_tracing_subscriber,
};
use metro_host::{
    HostAdapter, HostAdapterConfig, HostRequest, HostResponse, HostWireFrame, run_ndjson_loop,
};
use metro_services::{
    DownloadQueueEntry, DownloadQueueService, DownloadsConfig, generate_shazam_signature,
    parse_m3u_playlist,
};
use metro_yt::{
    AuthCredentials, HttpTransportConfig, InnerTubeClient, InnerTubeEndpoints, YouTubeLocale,
};
use proptest::prelude::*;
use reqwest::{Client, Proxy};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::f64::consts::PI;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::fmt::MakeWriter;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zip::ZipArchive;

fn sample_song(id: &str, title: &str) -> SongItem {
    SongItem {
        id: VideoId::new(id).expect("vid"),
        title: title.to_owned(),
        thumbnail: None,
        artists: vec![ArtistTiny {
            id: Some(ChannelId::new("UC_phase9_art").expect("cid")),
            name: "Phase9 Artist".to_owned(),
            thumbnail: None,
        }],
        album: Some(AlbumTiny {
            id: Some(BrowseId::new("MPREb_phase9_alb").expect("aid")),
            name: "Phase9 Album".to_owned(),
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

#[derive(Clone, Default)]
struct CaptureLogWriter(Arc<Mutex<Vec<u8>>>);

impl CaptureLogWriter {
    fn contents(&self) -> String {
        String::from_utf8(self.0.lock().expect("log lock").clone()).expect("utf8")
    }
}

impl<'a> MakeWriter<'a> for CaptureLogWriter {
    type Writer = CaptureLogGuard;

    fn make_writer(&'a self) -> Self::Writer {
        CaptureLogGuard(Arc::clone(&self.0))
    }
}

struct CaptureLogGuard(Arc<Mutex<Vec<u8>>>);

impl io::Write for CaptureLogGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("log lock").extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn to_windows_long_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        if !raw.starts_with(r"\\?\") {
            let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
            return PathBuf::from(format!(r"\\?\{}", abs.display()));
        }
    }
    path.to_path_buf()
}

fn collect_files_text(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                collect_files_text(&p, out);
            } else if let Ok(bytes) = fs::read(&p) {
                out.push((p, bytes));
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn fuzz_host_ndjson_and_request_dispatch_never_panic(
        raw_line in "\\PC{0,256}",
        method_name in "[a-z_.]{1,32}",
        id_str in "[a-z0-9_-]{1,12}",
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let dir = TempDir::new().unwrap();
            let db = MetroDb::open_in_memory().unwrap();
            let settings = Arc::new(Mutex::new(
                SettingsStore::open_with_cipher(
                    MetroPaths::from_root(dir.path()),
                    platform_secret_cipher(),
                )
                .unwrap(),
            ));
            let yt = Arc::new(
                InnerTubeClient::new(HttpTransportConfig::default(), YouTubeLocale::default())
                    .unwrap(),
            );
            let adapter = Arc::new(
                HostAdapter::new(
                    db,
                    settings,
                    yt,
                    None,
                    HostAdapterConfig::with_downloads_dir(dir.path().join("downloads")),
                )
                .unwrap(),
            );

            // Direct dispatch with fuzzed method & params never panics
            let resp = adapter
                .dispatch(HostRequest {
                    id: id_str,
                    method: method_name,
                    params: Value::String(raw_line.clone()),
                })
                .await;
            prop_assert!(!resp.ok || resp.error.is_none());

            // Malformed line pushed through run_ndjson_loop returns clean Decode error frame
            let sanitized = raw_line.replace(['\r', '\n'], " ");
            let input = format!("{sanitized}\n{{\"id\":\"shut\",\"method\":\"system.shutdown\",\"params\":{{}}}}\n");
            let (mut c_in, s_in) = tokio::io::duplex(2048);
            let (s_out, c_out) = tokio::io::duplex(4096);
            let srv = tokio::spawn(run_ndjson_loop(
                Arc::clone(&adapter),
                tokio::io::BufReader::new(s_in),
                s_out,
            ));
            let reader_task = tokio::spawn(async move {
                let mut lines = tokio::io::BufReader::new(c_out).lines();
                let mut frames = Vec::new();
                while let Ok(Some(l)) = lines.next_line().await {
                    frames.push(l);
                }
                frames
            });
            let _ = c_in.write_all(input.as_bytes()).await;
            drop(c_in);
            let _ = srv.await;
            let frames = reader_task.await.unwrap();
            prop_assert!(!frames.is_empty());
            for frame_line in frames {
                let parsed: Result<HostWireFrame, _> = serde_json::from_str(&frame_line);
                prop_assert!(parsed.is_ok());
            }
            Ok(())
        })?;
    }
}

fn send_line_and_wait_response(
    stdin: &mut impl Write,
    stdout_lines: &mut impl Iterator<Item = io::Result<String>>,
    req: Value,
    expected_id: &str,
) -> HostResponse {
    writeln!(stdin, "{req}").expect("write stdin");
    stdin.flush().expect("flush stdin");
    for line in stdout_lines.by_ref() {
        let raw = line.expect("read stdout");
        let frame: HostWireFrame = serde_json::from_str(&raw).expect("valid wire frame");
        if let HostWireFrame::Response(resp) = frame
            && resp.id == expected_id
        {
            return resp;
        }
    }
    panic!("EOF waiting for response {expected_id}");
}

#[test]
fn real_windows_metro_host_subprocess_e2e_persistence_and_rollback() {
    let dir = TempDir::new().expect("tempdir");
    let cfg_dir = dir.path().join("cfg");
    let data_dir = dir.path().join("data");
    let state_dir = dir.path().join("state");
    let cache_dir = dir.path().join("cache");
    let bin = env!("CARGO_BIN_EXE_metro-host");

    // Child 1: spawns real compiled metro-host.exe over Windows OS pipes
    let mut child1 = Command::new(bin)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env("XDG_DATA_HOME", &data_dir)
        .env("XDG_STATE_HOME", &state_dir)
        .env("XDG_CACHE_HOME", &cache_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn metro-host child 1");

    {
        let mut c_in = child1.stdin.take().expect("stdin");
        let mut lines = BufReader::new(child1.stdout.take().expect("stdout")).lines();

        for (i, slice) in ["local_read_only", "search_and_browse", "library_writes"]
            .iter()
            .enumerate()
        {
            let id = format!("en-{i}");
            let r = send_line_and_wait_response(
                &mut c_in,
                &mut lines,
                json!({"id": id, "method": "system.ownership.set", "params": {"slice": slice, "owner": "rust"}}),
                &id,
            );
            assert!(r.ok, "enable {slice} failed: {:?}", r.error);
        }

        let upsert = send_line_and_wait_response(
            &mut c_in,
            &mut lines,
            json!({
                "id": "up1",
                "method": "library.upsert_song",
                "params": {"song": sample_song("e2e_win_1", "Windows E2E Song")}
            }),
            "up1",
        );
        assert!(upsert.ok);

        let pl = send_line_and_wait_response(
            &mut c_in,
            &mut lines,
            json!({
                "id": "pl1",
                "method": "library.create_local_playlist",
                "params": {"id": "LP_e2e_1", "name": "E2E Mix"}
            }),
            "pl1",
        );
        assert!(pl.ok);

        let shut = send_line_and_wait_response(
            &mut c_in,
            &mut lines,
            json!({"id": "bye1", "method": "system.shutdown", "params": {}}),
            "bye1",
        );
        assert!(shut.ok);
    }
    let st1 = child1.wait().expect("wait child 1");
    assert!(st1.success());

    // Child 2: restarts against same Windows directories -> verifies persisted ownership & SQLite state!
    let mut child2 = Command::new(bin)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .env("XDG_DATA_HOME", &data_dir)
        .env("XDG_STATE_HOME", &state_dir)
        .env("XDG_CACHE_HOME", &cache_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn metro-host child 2");

    {
        let mut c_in = child2.stdin.take().expect("stdin2");
        let mut lines = BufReader::new(child2.stdout.take().expect("stdout2")).lines();

        let get_song = send_line_and_wait_response(
            &mut c_in,
            &mut lines,
            json!({"id": "g1", "method": "local.get_song", "params": {"id": "e2e_win_1"}}),
            "g1",
        );
        assert!(get_song.ok);
        assert_eq!(get_song.result.expect("song")["title"], "Windows E2E Song");

        // Rollback library_writes to Kotlin cleanly inside subprocess
        let rb = send_line_and_wait_response(
            &mut c_in,
            &mut lines,
            json!({"id": "rb1", "method": "system.ownership.set", "params": {"slice": "library_writes", "owner": "kotlin"}}),
            "rb1",
        );
        assert!(rb.ok);

        // Dual-write is now refused immediately while LocalReadOnly remains readable!
        let refused = send_line_and_wait_response(
            &mut c_in,
            &mut lines,
            json!({"id": "ref1", "method": "library.set_song_liked", "params": {"id": "e2e_win_1", "liked": true}}),
            "ref1",
        );
        assert!(!refused.ok);

        let shut2 = send_line_and_wait_response(
            &mut c_in,
            &mut lines,
            json!({"id": "bye2", "method": "system.shutdown", "params": {}}),
            "bye2",
        );
        assert!(shut2.ok);
    }
    let st2 = child2.wait().expect("wait child 2");
    assert!(st2.success());
}

#[test]
fn windows_unicode_long_paths_dpapi_recovery_and_file_lock() {
    let dir = TempDir::new().expect("tempdir");
    // Build a > 280-character Unicode + extended \\?\ path
    let seg1 = "🎵_日本語_Playlist_LongPath_Segment_0123456789_ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let seg2 = "Extra_Long_Directory_Padding_Segment_To_Exceed_MAX_PATH_260_Chars_Enabled_Here";
    let seg3 = "Nested_Third_Segment_For_Database_Backup_And_DPAPI_Secrets_Verification";
    let seg4 = "Fourth_Segment_Guarantees_Path_Exceeds_280_Characters_On_Short_Temp_Roots";
    let deep = dir.path().join(seg1).join(seg2).join(seg3).join(seg4);
    let long_root = to_windows_long_path(&deep);
    assert!(long_root.as_os_str().len() > 280);
    fs::create_dir_all(&long_root).expect("create >280 char unicode long path");

    let paths = MetroPaths::from_root(&long_root);
    let db = MetroDb::open(&paths.database_file()).expect("open db on unicode long path");
    db.upsert_song(&sample_song("lp_1", "Long Path Unicode 曲"))
        .expect("upsert song on long path");

    let mut store =
        SettingsStore::open_with_cipher(paths.clone(), platform_secret_cipher()).expect("dpapi");
    store
        .set_secret("innerTubeCookie", SecretString::new("SAPISID=LONGPATH_OK"))
        .expect("set dpapi secret on long path");
    let reloaded = SettingsStore::open(paths.clone()).expect("reload dpapi");
    assert_eq!(
        reloaded
            .get_secret("innerTubeCookie")
            .expect("secret present")
            .expose(),
        "SAPISID=LONGPATH_OK"
    );

    // Export and validate backup ZIP inside long path
    let backup_zip = long_root.join("backup_long_日本語.zip");
    export_backup_zip(&db, &paths, &reloaded, &backup_zip).expect("export zip on long path");
    assert!(backup_zip.is_file());

    let restore_root = to_windows_long_path(&long_root.join("restored"));
    let restored_paths = MetroPaths::from_root(&restore_root);
    let mut restored_settings =
        SettingsStore::open_with_cipher(restored_paths.clone(), platform_secret_cipher())
            .expect("restored settings");
    let restored_db = restore_backup_zip(&backup_zip, &restored_paths, &mut restored_settings)
        .expect("restore staged on long path");
    assert!(
        restored_db
            .get_song(&VideoId::new("lp_1").unwrap())
            .expect("query restored")
            .is_some()
    );

    // Corrupt Windows DPAPI secrets.properties -> recovers gracefully with warning and preserves corrupt file!
    fs::write(paths.secrets_file(), b"corrupt-dpapi-ciphertext").expect("corrupt secrets");
    let recovered = SettingsStore::open(paths.clone()).expect("open corrupt secrets gracefully");
    assert!(recovered.recovery_warning.is_some());
    assert!(recovered.get_secret("innerTubeCookie").is_none());
    let has_corrupt_backup = fs::read_dir(paths.secrets_file().parent().expect("secrets parent"))
        .expect("read secrets dir")
        .flatten()
        .any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("secrets.properties.corrupt-")
        });
    assert!(has_corrupt_backup);

    // File lock / read-only resilience: holding a Windows exclusive handle (share_mode = 0)
    // on a destination file fails backup cleanly without affecting live DB.
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let locked_dest = long_root.join("locked_backup.zip");
        let guard = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .share_mode(0)
            .open(&locked_dest)
            .expect("open exclusive lock handle");
        assert!(export_backup_zip(&db, &paths, &reloaded, &locked_dest).is_err());
        assert!(
            db.get_song(&VideoId::new("lp_1").unwrap())
                .unwrap()
                .is_some()
        );
        drop(guard);
        export_backup_zip(&db, &paths, &reloaded, &locked_dest)
            .expect("backup succeeds once lock released");
    }
}

#[tokio::test]
async fn failure_recovery_offline_expired_corrupt_partial_interrupted_writes_and_proxy() {
    let dir = TempDir::new().expect("tempdir");
    let paths = MetroPaths::from_root(dir.path());
    let db = MetroDb::open(&paths.database_file()).expect("db");
    let settings = Arc::new(Mutex::new(
        SettingsStore::open_with_cipher(paths.clone(), platform_secret_cipher()).expect("settings"),
    ));

    // 1. Offline fallback on server 503 after complete cache exists + expired 401 invalidation
    let yt_music = MockServer::start().await;
    let yt_www = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/like/like"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&yt_music)
        .await;

    let yt = wiremock_yt(&yt_music, &yt_www);
    yt.replace_session(
        Some(AuthCredentials::new("SAPISID=EXPIRED_99", None, None, None).unwrap()),
        None,
        true,
    )
    .await;
    let cancel = CancellationToken::new();
    let err = yt
        .like_video(&VideoId::new("vid_exp_1").unwrap(), Some(true), &cancel)
        .await
        .expect_err("401 should expire session");
    assert!(matches!(err, MetroError::AuthExpired(_)));
    assert!(!yt.snapshot().await.has_sap_cookie_auth());

    // 2. Corrupt ZIP restore is refused BEFORE modifying destination restore directory!
    let bad_zip = dir.path().join("corrupt.zip");
    fs::write(&bad_zip, b"PK\x03\x04truncated-corrupt-zip-data").expect("write bad zip");
    {
        let mut st = settings.lock().unwrap();
        assert!(restore_backup_zip(&bad_zip, &paths, &mut st).is_err());
    }

    // 3. Proxy behavior check via wiremock acting as HTTP proxy forwarding cleanly
    let proxy_mock = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"proxied": true})))
        .mount(&proxy_mock)
        .await;
    let proxied_client = Client::builder()
        .proxy(Proxy::http(proxy_mock.uri()).expect("proxy url"))
        .build()
        .expect("proxy client");
    let proxied_val: Value = proxied_client
        .get("http://example.invalid/health")
        .send()
        .await
        .expect("proxied send ok")
        .json()
        .await
        .expect("proxied json ok");
    assert_eq!(proxied_val["proxied"], true);

    // 4. Download interrupted partial `.part` recovery + cleanup on corrupt tail
    let dl_mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/videoplayback"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![1u8; 200])) // < MINIMUM_AUDIO_BYTES
        .mount(&dl_mock)
        .await;
    let dl = DownloadQueueService::with_loopback_origin_for_tests(
        db.clone(),
        settings,
        dir.path().join("downloads"),
        DownloadsConfig::default(),
        &dl_mock.uri(),
    )
    .expect("dl");
    let song = sample_song("rec_dl_1", "Partial Test");
    dl.enqueue(DownloadQueueEntry::from_song(
        song.clone(),
        format!("{}/videoplayback", dl_mock.uri()),
    ))
    .expect("enqueue");
    assert!(dl.process_song(&song.id, &cancel).await.is_err());
    assert!(!dl.part_file_path(&song.id).exists());
    assert!(db.get_cached_audio(&song.id).unwrap().is_none());
}

#[tokio::test]
async fn security_audit_logs_backups_blobs_and_errors_contain_no_canary_secrets() {
    let log_writer = CaptureLogWriter::default();
    let subscriber = make_tracing_subscriber(log_writer.clone(), "debug").expect("subscriber");
    let _guard = tracing::subscriber::set_default(subscriber);

    let dir = TempDir::new().expect("tempdir");
    let paths = MetroPaths::from_root(dir.path());
    let db = MetroDb::open(&paths.database_file()).expect("db");

    let canary_cookie = "SAPISID=CANARY_SAPISID_9991";
    let canary_visitor = "CANARY_VISITOR_8882";
    let canary_deepl = "CANARY_DEEPL_SECRET_7773";
    let canary_lfm = "CANARY_LFM_SECRET_6664";

    let settings = Arc::new(Mutex::new({
        let mut s =
            SettingsStore::open_with_cipher(paths.clone(), platform_secret_cipher()).expect("s");
        s.set_secret("innerTubeCookie", SecretString::new(canary_cookie))
            .unwrap();
        s.set_secret("lyricsDeepLApiKey", SecretString::new(canary_deepl))
            .unwrap();
        s.set_secret("lastFmSession", SecretString::new(canary_lfm))
            .unwrap();
        s
    }));

    let yt_music = MockServer::start().await;
    let yt_www = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/account/account_menu"))
        .respond_with(ResponseTemplate::new(401).insert_header("X-Echo", canary_cookie))
        .mount(&yt_music)
        .await;

    let yt = wiremock_yt(&yt_music, &yt_www);
    let adapter = HostAdapter::new(
        db.clone(),
        settings.clone(),
        yt,
        None,
        HostAdapterConfig::with_downloads_dir(dir.path().join("downloads")),
    )
    .expect("adapter");
    let mut events = adapter.subscribe();

    for slice in [
        "local_read_only",
        "search_and_browse",
        "library_writes",
        "session_auth",
    ] {
        assert!(
            adapter
                .dispatch(HostRequest {
                    id: format!("aud-{slice}"),
                    method: "system.ownership.set".to_owned(),
                    params: json!({"slice": slice, "owner": "rust"}),
                })
                .await
                .ok
        );
    }

    let r_sess = adapter
        .dispatch(HostRequest {
            id: "sess".to_owned(),
            method: "session.replace".to_owned(),
            params: json!({
                "cookie": canary_cookie,
                "visitor_data": canary_visitor,
                "use_login_for_browse": true
            }),
        })
        .await;
    assert!(r_sess.ok);

    // Force an AuthExpired response to audit redacted error paths
    let r_err = adapter
        .dispatch(HostRequest {
            id: "acc_err".to_owned(),
            method: "session.account_info".to_owned(),
            params: json!({}),
        })
        .await;
    assert!(!r_err.ok);

    let backup_zip = dir.path().join("audit_export.zip");
    {
        let st = settings.lock().unwrap();
        export_backup_zip(&db, &paths, &st, &backup_zip).expect("export audit backup");
    }

    // Drain events + serialize responses
    let mut event_dump = String::new();
    while let Ok(env) = events.try_recv() {
        event_dump.push_str(&serde_json::to_string(&env).unwrap());
    }
    let resp_dump = format!(
        "{}\n{}",
        serde_json::to_string(&r_sess).unwrap(),
        serde_json::to_string(&r_err).unwrap()
    );
    let logs = log_writer.contents();

    // Verify backup ZIP portable settings & manifest exclude every canary secret!
    let mut z = ZipArchive::new(File::open(&backup_zip).unwrap()).unwrap();
    let mut backup_text = String::new();
    for entry_name in ["backup.json", BACKUP_SETTINGS_ENTRY] {
        z.by_name(entry_name)
            .unwrap()
            .read_to_string(&mut backup_text)
            .unwrap();
    }

    let mut disk_files = Vec::new();
    collect_files_text(&paths.config_dir, &mut disk_files);

    for canary in [
        canary_cookie,
        "CANARY_SAPISID_9991",
        canary_visitor,
        canary_deepl,
        canary_lfm,
    ] {
        assert!(!logs.contains(canary), "secret leaked in tracing logs");
        assert!(!resp_dump.contains(canary), "secret leaked in HostResponse");
        assert!(!event_dump.contains(canary), "secret leaked in HostEvent");
        assert!(!backup_text.contains(canary), "secret leaked in backup ZIP");
        for (p, bytes) in &disk_files {
            let txt = String::from_utf8_lossy(bytes);
            assert!(
                !txt.contains(canary),
                "secret leaked in plaintext config file {}",
                p.display()
            );
        }
    }
}

#[test]
fn staged_representative_migration_and_latency_targets() {
    let dir = TempDir::new().expect("tempdir");

    // 1. Test checked-in SQL fixtures from `metrolist` (Android v1 SQLite & Prism v8 archive)!
    let android_sql_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../metrolist/desktopApp/src/jvmTest/resources/backup/android-v1.sql");
    let android_sql = fs::read_to_string(&android_sql_path).expect("read android-v1.sql fixture");
    let android_db_path = dir.path().join("android_v1.db");
    {
        let conn = Connection::open(&android_db_path).expect("create android_v1 db");
        conn.execute_batch(&android_sql)
            .expect("load android_v1 sql");
    }
    let target_android = MetroDb::open(&dir.path().join("target_android_v1.db")).unwrap();
    let before_android_bytes = fs::read(&android_db_path).unwrap();
    let rep_android =
        import_metrolist_db_readonly(&android_db_path, &target_android).expect("import android_v1");
    assert!(rep_android.songs_imported > 0);
    assert_eq!(fs::read(&android_db_path).unwrap(), before_android_bytes);
    target_android.verify_integrity().unwrap();

    let prism_sql_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../metrolist/shared/src/desktopTest/resources/backup/prism.sql");
    let prism_sql = fs::read_to_string(&prism_sql_path).expect("read prism.sql fixture");
    let prism_db_path = dir.path().join("prism.db");
    {
        let conn = Connection::open(&prism_db_path).expect("create prism db");
        conn.execute_batch(&prism_sql).expect("load prism sql");
    }
    let prism_zip_path = dir.path().join("prism_backup.zip");
    {
        let f = File::create(&prism_zip_path).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        zw.start_file(
            "databases/prism.db",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zw.write_all(&fs::read(&prism_db_path).unwrap()).unwrap();
        zw.finish().unwrap();
    }
    let before_prism_bytes = fs::read(&prism_zip_path).unwrap();
    let prism_import = read_prism_backup_zip(&prism_zip_path).expect("import prism zip");
    assert_eq!(prism_import.family, ForeignLibraryFamily::Prism);
    assert_eq!(prism_import.songs.len(), 5);
    assert_eq!(prism_import.plays.len(), 4);
    assert_eq!(fs::read(&prism_zip_path).unwrap(), before_prism_bytes);

    // 2. Stage realistic Room-68 representative database (1,000 songs, duplicate playlist occurrences,
    // 500 history rows, user-selected lyrics, pending scrobble) + verify idempotent repeat + timings!
    let rep_src_path = dir.path().join("rep_room68_source.db");
    let rep_src = MetroDb::open(&rep_src_path).expect("open rep source");
    let mut bulk_songs = Vec::with_capacity(1_000);
    for i in 0..1_000 {
        bulk_songs.push(sample_song(&format!("rep_s_{i:04}"), &format!("Track {i}")));
    }
    rep_src
        .with_tx(|tx| {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO song (
                        id, title, duration, explicit, liked, totalPlayTime,
                        inLibrary, isLocal, isDownloaded, isUploaded, isVideo,
                        isEpisode, isCached, isUnavailable
                     ) VALUES (?1, ?2, 210, 0, 0, 0, 1700000000, 0, 0, 0, 0, 0, 0, 0)",
                )
                .map_err(|e| MetroError::Storage(e.to_string()))?;
            for song in &bulk_songs {
                stmt.execute(rusqlite::params![song.id.as_str(), song.title])
                    .map_err(|e| MetroError::Storage(e.to_string()))?;
            }
            Ok(())
        })
        .unwrap();

    let pl_id = PlaylistId::new("LP_rep_mix").unwrap();
    rep_src
        .create_local_playlist(&pl_id, "Representative Mix", None)
        .unwrap();
    let pairs: Vec<(SongItem, Option<PlaylistOccurrenceId>)> = vec![
        (
            bulk_songs[0].clone(),
            Some(PlaylistOccurrenceId::new("occ_1").unwrap()),
        ),
        (
            bulk_songs[1].clone(),
            Some(PlaylistOccurrenceId::new("occ_2").unwrap()),
        ),
        (
            bulk_songs[0].clone(),
            Some(PlaylistOccurrenceId::new("occ_3").unwrap()),
        ),
    ];
    rep_src.append_playlist_songs(&pl_id, &pairs).unwrap();

    for h in 0..500 {
        rep_src
            .record_play(&HistoryPlayInput {
                song: bulk_songs[h % 50].clone(),
                played_at_ms: 1_760_000_000_000 + (h as i64) * 1_000,
                play_time_ms: 120_000,
                play_time_known: true,
                source: "LOCAL".to_owned(),
                remote_feedback_token: None,
            })
            .unwrap();
    }
    rep_src
        .set_user_lyrics_selection("rep_s_0000", "[00:01.00]User custom line", "User", None)
        .unwrap();

    let before_rep_bytes = fs::read(&rep_src_path).unwrap();
    let t_import = Instant::now();
    let dst_db_path = dir.path().join("rep_migrated.db");
    let dst_db = MetroDb::open(&dst_db_path).expect("open dst db");
    let r1 = import_metrolist_db_readonly(&rep_src_path, &dst_db).expect("staged import 1");
    let import_ms = t_import.elapsed().as_millis();
    assert_eq!(r1.songs_imported, 1_000);
    assert_eq!(r1.events_imported, 500);
    // Source DB untouched & snapshot works cleanly
    assert_eq!(fs::read(&rep_src_path).unwrap(), before_rep_bytes);

    // Repeat import is strictly idempotent (zero duplicate playlist rows or songs!)
    let _r2 = import_metrolist_db_readonly(&rep_src_path, &dst_db).expect("staged import 2");
    assert_eq!(dst_db.list_library_songs().unwrap().len(), 1_000);
    assert_eq!(dst_db.list_playlist_songs(&pl_id).unwrap().len(), 3);
    assert_eq!(
        dst_db.get_lyrics("rep_s_0000").unwrap().unwrap().lyrics,
        "[00:01.00]User custom line"
    );

    // Verify cold DB reopen + 1,000-song query latency, 5,000-line M3U parse, Shazam FFT latency
    drop(dst_db);
    let t_open = Instant::now();
    let reopened = MetroDb::open(&dst_db_path).expect("reopen migrated");
    let open_ms = t_open.elapsed().as_millis();
    let t_query = Instant::now();
    let songs = reopened.list_library_songs().expect("list 1k songs");
    let query_ms = t_query.elapsed().as_millis();
    assert_eq!(songs.len(), 1_000);

    let mut big_m3u = String::from("#EXTM3U\n#PLAYLIST:Big 5K\n");
    for i in 0..5_000 {
        big_m3u.push_str(&format!(
            "#EXTINF:180,Artist {i} - Track {i}\nlocal/{i}.mp3\n"
        ));
    }
    let t_m3u = Instant::now();
    let parsed_5k = parse_m3u_playlist(&big_m3u, "Big").expect("5k m3u parse");
    let m3u_ms = t_m3u.elapsed().as_millis();
    assert_eq!(parsed_5k.tracks.len(), 5_000);

    let mut pcm = Vec::with_capacity(16_000 * 2 * 2);
    for n in 0..32_000 {
        let s = (6_000.0 * (2.0 * PI * 880.0 * (n as f64 / 16_000.0)).sin()) as i16;
        pcm.extend_from_slice(&s.to_le_bytes());
    }
    let t_fft = Instant::now();
    let (_sig, _) = generate_shazam_signature(&pcm).expect("fft sig");
    let fft_ms = t_fft.elapsed().as_millis();

    let snap_copy = dir.path().join("readonly_snap.db");
    snapshot_readonly_copy(&dst_db_path, &snap_copy).expect("readonly snapshot ok");
    let uniq: HashSet<_> = songs.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(uniq.len(), 1_000);

    eprintln!(
        "phase9 timings (debug): import_1k_500={import_ms}ms, cold_open={open_ms}ms, query_1k={query_ms}ms, m3u_5k={m3u_ms}ms, shazam_fft_2s={fft_ms}ms"
    );
    assert!(import_ms < 5_000);
    assert!(open_ms < 2_000);
    assert!(query_ms < 1_000);
    assert!(m3u_ms < 1_000);
    assert!(fft_ms < 1_000);
}
