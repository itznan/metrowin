use metro_core::backup::{
    BackupManifest, BackupPlatform, PRISM_MAX_ZIP_ENTRIES, export_backup_zip,
    parse_prism_artist_preferences_xml, read_prism_backup_zip, restore_backup_zip,
};
use metro_core::db::importer::{
    ForeignLibraryFamily, copy_legacy_backup_tables, import_metrolist_db_readonly,
    require_supported_backup_database_tables, validate_sqlite_database,
};
use metro_core::win_dpapi::SecretCipher;
use metro_core::{
    AlbumTiny, ArtistTiny, CachedAudioRecord, ChannelId, HistoryPlayInput, LyricsRecord,
    MetadataOverrides, MetroDb, MetroError, MetroPaths, MetroResult, PendingScrobbleRecord,
    PlaybackResume, PlaylistId, PlaylistOccurrence, PlaylistOccurrenceId, PortableSetting,
    PortableSettings, QueueCheckpoint, SecretString, SettingType, SettingsStore, SongItem,
    SpeedDialRecord, VideoId,
};
use rusqlite::Connection;
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use tempfile::TempDir;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

fn sample_song(id: &str, title: &str) -> SongItem {
    SongItem {
        id: VideoId::new(id).unwrap(),
        title: title.to_owned(),
        thumbnail: Some(format!("https://img.example.invalid/{id}.jpg")),
        artists: vec![ArtistTiny {
            id: Some(ChannelId::new("UCartist1").unwrap()),
            name: "Artist One".to_owned(),
            thumbnail: None,
        }],
        album: Some(AlbumTiny {
            id: None,
            name: "Album One".to_owned(),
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
        occurrence: PlaylistOccurrence::default(),
        podcast_id: None,
        year: Some(2026),
        track_number: None,
        total_track_count: None,
        genre: None,
        queue_source_title: None,
        play_count_text: None,
        is_new: false,
        overrides: MetadataOverrides::default(),
        original_queue_item_id: None,
        library_added_at: None,
        library_updated_at: None,
        resume: PlaybackResume::default(),
        is_unavailable: false,
        downloaded_at: None,
    }
}

#[derive(Debug)]
struct FailingTestCipher;

impl SecretCipher for FailingTestCipher {
    fn protect(&self, plaintext: &[u8]) -> MetroResult<Vec<u8>> {
        Ok(plaintext.to_vec())
    }

    fn unprotect(&self, _ciphertext: &[u8]) -> MetroResult<Vec<u8>> {
        Err(MetroError::Storage(
            "simulated corrupt DPAPI blob".to_owned(),
        ))
    }
}

#[derive(Debug)]
struct PrefixCipher;

impl SecretCipher for PrefixCipher {
    fn protect(&self, plaintext: &[u8]) -> MetroResult<Vec<u8>> {
        let mut out = b"ENCv1:".to_vec();
        out.extend_from_slice(plaintext);
        Ok(out)
    }

    fn unprotect(&self, ciphertext: &[u8]) -> MetroResult<Vec<u8>> {
        ciphertext
            .strip_prefix(b"ENCv1:")
            .map(|b| b.to_vec())
            .ok_or_else(|| MetroError::Storage("bad ciphertext header".to_owned()))
    }
}

#[test]
fn room68_baseline_creates_all_tables_and_rejects_newer_schema() {
    let dir = TempDir::new().unwrap();
    let db_path = dir.path().join("metrolist.db");
    let db = MetroDb::open(&db_path).unwrap();
    assert_eq!(db.schema_version().unwrap(), 68);

    let (tables, views) = db
        .with_conn(|c| {
            let mut ts = c
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
                )
                .unwrap();
            let t: Vec<String> = ts
                .query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            let mut vs = c
                .prepare("SELECT name FROM sqlite_master WHERE type='view' ORDER BY name")
                .unwrap();
            let v: Vec<String> = vs
                .query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            Ok((t, v))
        })
        .unwrap();

    assert_eq!(tables.len(), 25);
    assert_eq!(
        views,
        vec![
            "playlist_song_map_preview",
            "sorted_song_album_map",
            "sorted_song_artist_map"
        ]
    );
    drop(db);

    // Bump version to 69 and confirm MetroDb refuses to open future incompatible schema.
    let raw = Connection::open(&db_path).unwrap();
    raw.pragma_update(None, "user_version", 69).unwrap();
    drop(raw);

    let err = MetroDb::open(&db_path).expect_err("newer schema must fail cleanly");
    assert!(matches!(err, MetroError::Storage(_)));
}

#[test]
fn songs_playlists_history_lyrics_scrobbles_and_speed_dial_preserve_invariants() {
    let db = MetroDb::open_in_memory().unwrap();
    let song = sample_song("track000001", "Original Title");
    db.upsert_song(&song).unwrap();
    db.set_song_liked(&song.id, true).unwrap();
    db.set_song_in_library(&song.id, true).unwrap();
    db.update_song_custom_metadata(&song.id, Some("Custom Title"), Some("Custom Artist"))
        .unwrap();

    // Provider re-upsert must preserve local custom metadata & library/like fields.
    db.upsert_song(&sample_song("track000001", "Provider Refresh"))
        .unwrap();
    let stored = db.get_song(&song.id).unwrap().unwrap();
    assert_eq!(stored.title, "Provider Refresh");
    assert_eq!(
        stored.overrides.custom_title.as_deref(),
        Some("Custom Title")
    );
    assert!(stored.library_added_at.is_some());

    // Playlist duplicate occurrences retain insertion order & unique mapping IDs.
    let pl_id = PlaylistId::new("LPtest123").unwrap();
    db.create_local_playlist(&pl_id, "Duplicates", Some("Test"))
        .unwrap();
    let keys = db
        .append_playlist_songs(
            &pl_id,
            &[
                (
                    song.clone(),
                    Some(PlaylistOccurrenceId::new("set1").unwrap()),
                ),
                (
                    song.clone(),
                    Some(PlaylistOccurrenceId::new("set2").unwrap()),
                ),
            ],
        )
        .unwrap();
    assert_eq!(keys.len(), 2);
    assert_ne!(keys[0], keys[1]);

    let items = db.list_playlist_songs(&pl_id).unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].occurrence.added_order, Some(0));
    assert_eq!(items[1].occurrence.added_order, Some(1));

    // Removing the first occurrence leaves the second intact and re-compacts position to 0.
    assert!(db.remove_playlist_occurrence(&pl_id, keys[0]).unwrap());
    let remaining = db.list_playlist_songs(&pl_id).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(
        remaining[0]
            .occurrence
            .set_video_id
            .as_ref()
            .unwrap()
            .as_str(),
        "set2"
    );
    assert_eq!(remaining[0].occurrence.added_order, Some(0));

    // Transactional play history + totalPlayTime + immutable history snapshot.
    db.record_play(&HistoryPlayInput {
        song: song.clone(),
        played_at_ms: 1_760_000_000_000,
        play_time_ms: 45_000,
        play_time_known: true,
        source: "LOCAL".to_owned(),
        remote_feedback_token: Some("tok_1".to_owned()),
    })
    .unwrap();
    let totals = db.song_listening_totals(&song.id).unwrap();
    assert_eq!(totals.play_count, 1);
    assert_eq!(totals.play_time_ms, 45_000);
    let hist = db.recent_history(10).unwrap();
    assert_eq!(hist.len(), 1);
    assert_eq!(hist[0].snapshot_title.as_deref(), Some("Original Title"));

    // Legacy/user-protected lyrics cannot be overwritten silently by provider cache writes.
    let mut protected = LyricsRecord::blank("track000001");
    protected.lyrics = "[00:01.00] User edited".to_owned();
    protected.provider = "User".to_owned();
    protected.is_legacy_protected = true;
    protected.offset_ms = 250;
    db.cache_lyrics_if_unchanged(&protected, None, false)
        .unwrap();

    let mut remote = LyricsRecord::blank("track000001");
    remote.lyrics = "[00:01.00] Remote overwrite attempt".to_owned();
    remote.provider = "LrcLib".to_owned();
    let kept = db.cache_lyrics_if_unchanged(&remote, None, false).unwrap();
    assert_eq!(kept.lyrics, "[00:01.00] User edited");
    assert_eq!(kept.offset_ms, 250);

    // Pending scrobbles + cached audio + speed dial.
    db.upsert_pending_scrobble(&PendingScrobbleRecord {
        id: "scrob_1".to_owned(),
        provider: "LASTFM".to_owned(),
        account: "user".to_owned(),
        track: "Song".to_owned(),
        artist: "Artist".to_owned(),
        album: None,
        album_artist: None,
        duration: Some(180),
        timestamp: 1_760_000_000,
        attempt_count: 1,
        next_attempt_at_ms: 1_760_000_060_000,
    })
    .unwrap();
    assert_eq!(db.list_pending_scrobbles().unwrap().len(), 1);

    db.upsert_cached_audio(&CachedAudioRecord {
        song_id: song.id.clone(),
        title: "Original Title".to_owned(),
        artist: "Artist One".to_owned(),
        album: None,
        thumbnail_url: None,
        file_path: "cache/track000001.opus".to_owned(),
        mime_type: Some("audio/opus".to_owned()),
        file_size: 4096,
        cached_at: 100,
        last_accessed_at: 100,
        cache_location: "INTERNAL".to_owned(),
        kind: "CACHE".to_owned(),
    })
    .unwrap();
    assert_eq!(db.total_cached_audio_bytes().unwrap(), 4096);

    for i in 0..30 {
        db.pin_speed_dial(SpeedDialRecord {
            id: if i == 0 {
                "VLLM".to_owned()
            } else {
                format!("item_{i}")
            },
            secondary_id: None,
            title: format!("Item {i}"),
            subtitle: None,
            subtitle_ids: None,
            thumbnail_url: None,
            kind: "PLAYLIST".to_owned(),
            explicit: false,
            index: i,
            create_date: i64::from(i),
            album_id: None,
            album_name: None,
            music_video_type: None,
            explicitness: None,
        })
        .unwrap();
    }
    assert_eq!(db.list_speed_dial().unwrap().len(), 24);
}

#[tokio::test]
async fn async_read_and_write_run_cleanly_on_tokio() {
    let db = MetroDb::open_in_memory().unwrap();
    let s = sample_song("async_song1", "Async Track");
    let cloned = s.clone();
    db.write_async(move |tx| {
        tx.execute(
            "INSERT INTO search_history (query) VALUES (?1)",
            [cloned.title.as_str()],
        )
        .map_err(|e| MetroError::Storage(e.to_string()))?;
        Ok(())
    })
    .await
    .unwrap();

    let count = db
        .read_async(|c| {
            c.query_row("SELECT COUNT(*) FROM search_history", [], |r| {
                r.get::<_, i64>(0)
            })
            .map_err(|e| MetroError::Storage(e.to_string()))
        })
        .await
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn readonly_importer_handles_android_v1_sql_fixture_idempotently() {
    let fixture_sql = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../metrolist/desktopApp/src/jvmTest/resources/backup/android-v1.sql");
    let sql = fs::read_to_string(&fixture_sql).expect("android-v1.sql fixture missing");

    let dir = TempDir::new().unwrap();
    let src_path = dir.path().join("legacy-v1.db");
    let src = Connection::open(&src_path).unwrap();
    src.execute_batch(&sql).unwrap();
    drop(src);
    let src_bytes_before = fs::read(&src_path).unwrap();

    let target_path = dir.path().join("rust-metrowin.db");
    let target = MetroDb::open(&target_path).unwrap();

    let first = import_metrolist_db_readonly(&src_path, &target).unwrap();
    assert_eq!(first.source_version, 1);
    assert_eq!(first.songs_imported, 1);
    assert_eq!(first.playlists_imported, 1);
    assert_eq!(first.playlist_entries_imported, 1);

    // Repeat import must be idempotent with zero duplicate playlist rows.
    let second = import_metrolist_db_readonly(&src_path, &target).unwrap();
    assert_eq!(second.songs_imported, 0);
    assert_eq!(second.playlist_entries_imported, 0);
    let songs = target
        .list_playlist_songs(&PlaylistId::new("9").unwrap())
        .unwrap();
    assert_eq!(songs.len(), 1);
    assert_eq!(songs[0].id.as_str(), "fixture-song");

    // Source database bytes were never touched.
    assert_eq!(fs::read(&src_path).unwrap(), src_bytes_before);
}

#[test]
fn table_validator_and_legacy_lyrics_protection_cover_edge_cases() {
    let bad_tables: BTreeSet<String> = ["song".to_owned()].into_iter().collect();
    assert!(require_supported_backup_database_tables(68, &bad_tables).is_err());

    // Build a Room v44-like DB with legacy lyrics & convert cleanly to v68.
    let dir = TempDir::new().unwrap();
    let legacy_path = dir.path().join("legacy-v44.db");
    let v68_temp = MetroDb::open(&dir.path().join("base.db")).unwrap();
    v68_temp.snapshot_to(&legacy_path).unwrap();
    drop(v68_temp);

    let legacy = Connection::open(&legacy_path).unwrap();
    legacy
        .execute_batch(
            "PRAGMA user_version = 44;
             DROP TABLE import_track_match;
             DROP TABLE history_snapshot;
             DROP TABLE history_provenance;
             DROP TABLE history_import_policy;
             DROP TABLE pending_scrobble;
             INSERT INTO song (id,title,duration,liked,totalPlayTime,lyricsOffset) VALUES ('s_leg','Legacy Song',120,1,0,300);
             INSERT INTO lyrics (id,lyrics,provider,offsetMs,isLegacyProtected) VALUES ('s_leg','Keep me','Unknown',0,0);",
        )
        .unwrap();
    drop(legacy);

    assert_eq!(validate_sqlite_database(&legacy_path).unwrap(), 44);
    let converted = MetroDb::open(&dir.path().join("converted.db")).unwrap();
    converted
        .with_conn(|c| copy_legacy_backup_tables(c, &legacy_path, 44))
        .unwrap();
    converted
        .with_conn(|c| {
            let (protected, offset): (i64, i64) = c
                .query_row(
                    "SELECT isLegacyProtected, offsetMs FROM lyrics WHERE id = 's_leg'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(protected, 1);
            assert_eq!(offset, 300);
            Ok(())
        })
        .unwrap();

    // Also test Room v39 `speed_dial_item` -> `speed_dial` with inferred order index.
    let v39_path = dir.path().join("legacy-v39.db");
    let v39_base = MetroDb::open(&dir.path().join("base39.db")).unwrap();
    v39_base.snapshot_to(&v39_path).unwrap();
    drop(v39_base);
    let v39 = Connection::open(&v39_path).unwrap();
    v39.execute_batch(
        "PRAGMA user_version = 39;
         CREATE TABLE speed_dial_item (id TEXT NOT NULL PRIMARY KEY, title TEXT NOT NULL, type TEXT NOT NULL, explicit INTEGER NOT NULL, createDate INTEGER NOT NULL);
         DROP TABLE speed_dial;
         DROP TABLE cached_audio;
         DROP TABLE import_track_match;
         DROP TABLE history_snapshot;
         DROP TABLE history_provenance;
         DROP TABLE history_import_policy;
         DROP TABLE pending_scrobble;
         INSERT INTO speed_dial_item VALUES ('sd_b','B','SONG',0,200);
         INSERT INTO speed_dial_item VALUES ('sd_a','A','SONG',0,100);",
    )
    .unwrap();
    drop(v39);
    let v39_conv = MetroDb::open(&dir.path().join("converted39.db")).unwrap();
    v39_conv
        .with_conn(|c| copy_legacy_backup_tables(c, &v39_path, 39))
        .unwrap();
    let sd = v39_conv.list_speed_dial().unwrap();
    assert_eq!(sd.len(), 2);
    assert_eq!(sd[0].id, "sd_a");
    assert_eq!(sd[0].index, 0);
    assert_eq!(sd[1].id, "sd_b");
    assert_eq!(sd[1].index, 1);
}

#[test]
fn settings_secret_isolation_corrupt_preservation_and_queue_checkpoint() {
    let dir = TempDir::new().unwrap();
    let paths = MetroPaths::from_root(dir.path());
    fs::create_dir_all(&paths.config_dir).unwrap();

    // Simulate legacy plaintext secret left inside settings.properties before migration.
    fs::write(
        paths.settings_file(),
        "audioQuality=HIGH\ninnerTubeCookie=SAPISID=migrated-cookie\n",
    )
    .unwrap();

    let mut store = SettingsStore::open_with_cipher(paths.clone(), Box::new(PrefixCipher)).unwrap();
    assert!(store.recovery_warning.is_none());
    assert_eq!(store.get_public("audioQuality"), Some("HIGH"));
    assert_eq!(
        store.get_secret("innerTubeCookie").unwrap().expose(),
        "SAPISID=migrated-cookie"
    );
    // Secret was scrubbed from public settings.properties and encrypted in secrets.properties.
    let public_disk = fs::read_to_string(paths.settings_file()).unwrap();
    assert!(!public_disk.contains("migrated-cookie"));
    let secret_disk = fs::read(paths.secrets_file()).unwrap();
    assert!(secret_disk.starts_with(b"ENCv1:"));

    // Writing a secret key via set_public is forbidden.
    assert!(store.set_public("lastFmSession", "raw").is_err());

    // Queue checkpoints refuse stale older revisions.
    store
        .save_queue_checkpoint(&QueueCheckpoint {
            revision: 5,
            current_index: 2,
            position_ms: 42_000,
            shuffled: false,
            items_json: "[\"a\",\"b\",\"c\"]".to_owned(),
        })
        .unwrap();
    assert!(
        store
            .save_queue_checkpoint(&QueueCheckpoint {
                revision: 4,
                current_index: 0,
                position_ms: 0,
                shuffled: false,
                items_json: "[]".to_owned(),
            })
            .is_err()
    );
    assert_eq!(store.load_queue_checkpoint().unwrap().unwrap().revision, 5);
    drop(store);

    // Corrupt secrets file must be preserved as .corrupt-* rather than silently overwritten.
    let recovered =
        SettingsStore::open_with_cipher(paths.clone(), Box::new(FailingTestCipher)).unwrap();
    assert!(recovered.recovery_warning.is_some());
    assert!(recovered.get_secret("innerTubeCookie").is_none());
    let preserved = fs::read_dir(&paths.state_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| e.file_name().to_string_lossy().contains(".corrupt-"));
    assert!(preserved);
}

#[cfg(windows)]
#[test]
fn real_windows_dpapi_settings_store_persists_large_secrets_safely() {
    let dir = TempDir::new().unwrap();
    let paths = MetroPaths::from_root(dir.path());
    let mut store = SettingsStore::open(paths.clone()).unwrap();

    // Exceeds Windows Credential Manager's 2,560-byte limit to prove DPAPI handles large cookie jars.
    let large_cookie = format!("SAPISID=root; __Secure-3PSID={}", "X".repeat(4000));
    store
        .set_secret("innerTubeCookie", SecretString::new(large_cookie.clone()))
        .unwrap();

    let raw_bytes = fs::read(paths.secrets_file()).unwrap();
    assert!(!String::from_utf8_lossy(&raw_bytes).contains("SAPISID=root"));

    let reloaded = SettingsStore::open(paths).unwrap();
    assert!(reloaded.recovery_warning.is_none());
    assert_eq!(
        reloaded.get_secret("innerTubeCookie").unwrap().expose(),
        large_cookie
    );
}

#[test]
fn zip_backup_export_restore_sidecar_guard_limits_and_rollback() {
    let dir = TempDir::new().unwrap();
    let paths = MetroPaths::from_root(dir.path());
    let db = MetroDb::open(&paths.database_file()).unwrap();
    let mut settings =
        SettingsStore::open_with_cipher(paths.clone(), Box::new(PrefixCipher)).unwrap();
    settings.set_public("audioQuality", "HIGH").unwrap();

    let song = sample_song("bkp_song_1", "Backup Song");
    db.upsert_song(&song).unwrap();

    // Must refuse writing backup archive over live database or sidecars.
    for forbidden in [
        paths.database_file(),
        PathBuf::from(format!("{}-wal", paths.database_file().display())),
        PathBuf::from(format!("{}-shm", paths.database_file().display())),
        PathBuf::from(format!("{}-journal", paths.database_file().display())),
    ] {
        assert!(export_backup_zip(&db, &paths, &settings, &forbidden).is_err());
    }

    let archive = dir.path().join("metrolist-backup.zip");
    export_backup_zip(&db, &paths, &settings, &archive).unwrap();

    // Mutate live DB and settings, then restore and verify exact rollback/recovery.
    db.upsert_song(&sample_song("temp_after", "Should Vanish"))
        .unwrap();
    settings.set_public("audioQuality", "LOW").unwrap();
    drop(db);

    let restored_db = restore_backup_zip(&archive, &paths, &mut settings).unwrap();
    assert!(restored_db.get_song(&song.id).unwrap().is_some());
    assert!(
        restored_db
            .get_song(&VideoId::new("temp_after").unwrap())
            .unwrap()
            .is_none()
    );
    assert_eq!(settings.get_public("audioQuality"), Some("HIGH"));
    drop(restored_db);

    // Malformed archive (WAL without DB) fails cleanly without corrupting live DB/settings.
    let bad_wal_zip = dir.path().join("wal-only.zip");
    {
        let f = File::create(&bad_wal_zip).unwrap();
        let mut zw = ZipWriter::new(f);
        let opts = SimpleFileOptions::default();
        zw.start_file("backup.json", opts).unwrap();
        zw.write_all(
            &serde_json::to_vec(&BackupManifest {
                format_version: 2,
                platform: BackupPlatform::Desktop,
                database_version: Some(68),
            })
            .unwrap(),
        )
        .unwrap();
        zw.start_file("song.db-wal", opts).unwrap();
        zw.write_all(b"fake wal").unwrap();
        zw.finish().unwrap();
    }
    assert!(restore_backup_zip(&bad_wal_zip, &paths, &mut settings).is_err());

    // Live DB and settings stayed completely intact after failed restore.
    let still_ok = MetroDb::open(&paths.database_file()).unwrap();
    assert!(still_ok.get_song(&song.id).unwrap().is_some());
    assert_eq!(settings.get_public("audioQuality"), Some("HIGH"));

    // Corrupt song.db triggers atomic rollback restoring original DB and settings!
    let corrupt_zip = dir.path().join("corrupt-db.zip");
    {
        let f = File::create(&corrupt_zip).unwrap();
        let mut zw = ZipWriter::new(f);
        let opts = SimpleFileOptions::default();
        zw.start_file("song.db", opts).unwrap();
        zw.write_all(b"not a valid sqlite file").unwrap();
        zw.start_file("settings.json", opts).unwrap();
        zw.write_all(
            &serde_json::to_vec(&PortableSettings {
                format_version: 1,
                entries: vec![PortableSetting {
                    key: "audioQuality".to_owned(),
                    kind: SettingType::String,
                    value: "LOW".to_owned(),
                }],
            })
            .unwrap(),
        )
        .unwrap();
        zw.finish().unwrap();
    }
    drop(still_ok);
    assert!(restore_backup_zip(&corrupt_zip, &paths, &mut settings).is_err());
    let after_rollback = MetroDb::open(&paths.database_file()).unwrap();
    assert!(after_rollback.get_song(&song.id).unwrap().is_some());
    assert_eq!(settings.get_public("audioQuality"), Some("HIGH"));
}

#[test]
fn prism_backup_import_reads_fixture_and_blocks_xxe_and_entry_bombs() {
    // Reject DOCTYPE / XXE payloads immediately.
    let xxe = r#"<?xml version="1.0"?>
<!DOCTYPE foo [ <!ENTITY xxe SYSTEM "file:///C:/Windows/win.ini"> ]>
<map><string name="favorites">[]</string></map>"#;
    assert!(parse_prism_artist_preferences_xml(xxe).is_err());

    let prism_sql_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../metrolist/shared/src/desktopTest/resources/backup/prism.sql");
    let prism_sql = fs::read_to_string(&prism_sql_path).expect("prism.sql fixture missing");

    let dir = TempDir::new().unwrap();
    let prism_db_path = dir.path().join("prism.db");
    let prism_conn = Connection::open(&prism_db_path).unwrap();
    prism_conn.execute_batch(&prism_sql).unwrap();
    drop(prism_conn);

    let archive = dir.path().join("prism-backup.zip");
    {
        let f = File::create(&archive).unwrap();
        let mut zw = ZipWriter::new(f);
        let opts = SimpleFileOptions::default();
        zw.start_file("databases/prism.db", opts).unwrap();
        zw.write_all(&fs::read(&prism_db_path).unwrap()).unwrap();

        zw.start_file("files/library/prism.json", opts).unwrap();
        zw.write_all(
            br#"{"lists":[{"title":"Local Prism List","songs":[{"id":"aaaaaaaaaaa"}]}],"albums":[]}"#,
        )
        .unwrap();

        zw.start_file("files/offline/library.json", opts).unwrap();
        zw.write_all(
            br#"{"playlists":[{"kind":"playlist","id":"VLPLoffline1","title":"Offline PL","isMix":false}],"artists":[],"albums":[]}"#,
        )
        .unwrap();

        zw.start_file("files/offline/pages/VLPLoffline1.json", opts)
            .unwrap();
        zw.write_all(br#"{"owned":true,"album":false,"songs":[{"id":"bbbbbbbbbbb"}]}"#)
            .unwrap();

        zw.start_file("shared_prefs/artist_prefs.xml", opts)
            .unwrap();
        zw.write_all(
            br#"<?xml version='1.0' encoding='utf-8'?><map><string name="favorites">[{"id":"UCfav1","name":"Fav Artist","at":1700000500000}]</string></map>"#,
        )
        .unwrap();
        zw.finish().unwrap();
    }

    let imported = read_prism_backup_zip(&archive).unwrap();
    assert_eq!(imported.family, ForeignLibraryFamily::Prism);
    assert_eq!(imported.songs.len(), 5);
    assert_eq!(imported.songs[0].artists.len(), 2);
    // Excluded/unplayed rows with 0 playedMs must stay skipped, keeping real play_events (4).
    assert_eq!(imported.plays.len(), 4);
    assert_eq!(imported.playlists.len(), 2);
    assert_eq!(imported.playlists[0].name, "Local Prism List");
    assert!(imported.playlists[1].is_editable);
    assert_eq!(imported.artists.len(), 1);
    assert_eq!(imported.artists[0].id, "UCfav1");

    // Verify >4,096 entry bomb rejection.
    let bomb_zip = dir.path().join("prism-bomb.zip");
    {
        let f = File::create(&bomb_zip).unwrap();
        let mut zw = ZipWriter::new(f);
        let opts = SimpleFileOptions::default();
        for idx in 0..=PRISM_MAX_ZIP_ENTRIES {
            zw.start_file(format!("e/{idx}"), opts).unwrap();
        }
        zw.finish().unwrap();
    }
    assert!(read_prism_backup_zip(&bomb_zip).is_err());
}
