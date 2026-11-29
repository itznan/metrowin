use crate::db::{CURRENT_SCHEMA_VERSION, MetroDb, open_readonly_sqlite};
use crate::error::{MetroError, MetroResult};
use crate::fs_util::{sqlite_escape_identifier, sqlite_escape_literal};
use rusqlite::{Connection, backup::Backup, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::time::Duration;
use tempfile::NamedTempFile;

pub const LEGACY_SPEED_DIAL_MAX_ROWS: usize = 1_000;

const ROOM_DATA_TABLES: &[&str] = &[
    "song",
    "artist",
    "album",
    "playlist",
    "song_artist_map",
    "song_album_map",
    "album_artist_map",
    "playlist_song_map",
    "search_history",
    "format",
    "lyrics",
    "event",
    "related_song_map",
    "set_video_id",
    "playCount",
    "recognition_history",
    "speed_dial",
    "podcast",
];

const VERSION_ONE_EXPLICIT_TABLES: &[&str] = &[
    "song",
    "artist",
    "playlist",
    "song_artist_map",
    "playlist_song_map",
];

const PROTECT_LEGACY_LYRICS_SQL: &str = "UPDATE lyrics SET isLegacyProtected = 1 \
    WHERE trim(lyrics) != '' AND lyrics NOT IN ('LYRICS_NOT_FOUND', 'LYRICS_NOT_FOUND_V2') \
    AND provider NOT IN ('LYRICS_NOT_FOUND', 'LYRICS_NOT_FOUND_V2')";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReport {
    pub source_version: i32,
    pub songs_imported: usize,
    pub artists_imported: usize,
    pub albums_imported: usize,
    pub playlists_imported: usize,
    pub playlist_entries_imported: usize,
    pub events_imported: usize,
    pub repaired_or_skipped: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ForeignLibraryFamily {
    Innertune,
    Vimusic,
    Kreate,
    Simpmusic,
    Prism,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignArtist {
    pub id: Option<String>,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignSong {
    pub id: String,
    pub title: String,
    pub artists: Vec<ForeignArtist>,
    pub album_id: Option<String>,
    pub album_name: Option<String>,
    pub duration_seconds: Option<i32>,
    pub thumbnail_url: Option<String>,
    pub explicit: bool,
    pub liked: bool,
    pub liked_at: Option<i64>,
    pub in_library_at: Option<i64>,
    pub total_play_time_ms: i64,
    pub is_local: bool,
    pub is_video: bool,
    pub is_uploaded: bool,
    pub is_episode: bool,
    pub is_live: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignPlaylist {
    pub name: String,
    pub browse_id: Option<String>,
    pub song_ids: Vec<String>,
    pub is_editable: bool,
    pub local_copy: bool,
    pub description: Option<String>,
    pub created_at: Option<i64>,
    pub updated_at: Option<i64>,
    pub thumbnail_url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignPlay {
    pub song_id: String,
    pub played_at: i64,
    pub play_time_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignBookmark {
    pub id: String,
    pub name: String,
    pub thumbnail_url: Option<String>,
    pub bookmarked_at: i64,
    pub year: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForeignLibrary {
    pub family: ForeignLibraryFamily,
    pub songs: Vec<ForeignSong>,
    pub playlists: Vec<ForeignPlaylist>,
    pub plays: Vec<ForeignPlay>,
    pub artists: Vec<ForeignBookmark>,
    pub albums: Vec<ForeignBookmark>,
}

pub fn require_supported_backup_database_version(version: i32) -> MetroResult<()> {
    if version != 1 && !(36..=CURRENT_SCHEMA_VERSION).contains(&version) {
        return Err(MetroError::InvalidInput(format!(
            "backup database version {version} is not supported"
        )));
    }
    Ok(())
}

/// Validates table names against Metrolist's versioned Room schema matrix.
pub fn require_supported_backup_database_tables(
    version: i32,
    all_tables: &BTreeSet<String>,
) -> MetroResult<()> {
    require_supported_backup_database_version(version)?;
    let tables: BTreeSet<&str> = all_tables
        .iter()
        .map(String::as_str)
        .filter(|t| *t != "history_stat_exclusion")
        .collect();

    let mut required: BTreeSet<&str> = if version == 1 {
        ["song", "artist", "playlist", "playlist_song"]
            .into_iter()
            .collect()
    } else if version < 40 {
        ROOM_DATA_TABLES
            .iter()
            .copied()
            .filter(|t| *t != "speed_dial")
            .collect()
    } else if version < 50 {
        ROOM_DATA_TABLES.iter().copied().collect()
    } else if version < 51 {
        ROOM_DATA_TABLES
            .iter()
            .copied()
            .chain(["import_track_match"])
            .collect()
    } else {
        ROOM_DATA_TABLES
            .iter()
            .copied()
            .chain([
                "import_track_match",
                "history_snapshot",
                "history_provenance",
                "history_import_policy",
            ])
            .collect()
    };
    if version >= 58 {
        required.insert("pending_scrobble");
    }

    let mut supported: BTreeSet<&str> = if version == 1 {
        ROOM_DATA_TABLES
            .iter()
            .copied()
            .chain([
                "cached_audio",
                "playlist_song",
                "speed_dial_item",
                "download",
            ])
            .collect()
    } else if version < 40 {
        ROOM_DATA_TABLES
            .iter()
            .copied()
            .chain(["speed_dial_item"])
            .collect()
    } else {
        let mut s: BTreeSet<&str> = ROOM_DATA_TABLES
            .iter()
            .copied()
            .chain(["cached_audio"])
            .collect();
        if version >= 50 {
            s.insert("import_track_match");
        }
        if version >= 51 {
            s.extend([
                "history_snapshot",
                "history_provenance",
                "history_import_policy",
            ]);
        }
        if version >= 58 {
            s.insert("pending_scrobble");
        }
        s
    };
    supported.insert("room_master_table");

    let has_speed_dial = tables.contains("speed_dial");
    let has_speed_dial_item = tables.contains("speed_dial_item");
    let missing = !required.is_subset(&tables);
    let unexpected = !tables.is_subset(&supported);
    if missing
        || unexpected
        || (has_speed_dial && has_speed_dial_item)
        || ((36..=39).contains(&version) && !has_speed_dial && !has_speed_dial_item)
    {
        return Err(MetroError::InvalidInput(format!(
            "backup database schema does not match declared version {version}"
        )));
    }
    Ok(())
}

/// Validates a SQLite file read-only (`integrity_check`, core columns, `user_version`).
pub fn validate_sqlite_database(path: &Path) -> MetroResult<i32> {
    let conn = open_readonly_sqlite(path)?;
    let integrity: String = conn
        .pragma_query_value(None, "integrity_check", |r| r.get(0))
        .map_err(|e| MetroError::Storage(format!("backup integrity_check failed: {e}")))?;
    if integrity != "ok" {
        return Err(MetroError::InvalidInput(format!(
            "backup database failed integrity check: {integrity}"
        )));
    }

    let mut cols_stmt = conn
        .prepare("PRAGMA main.table_info('song')")
        .map_err(|e| MetroError::Storage(format!("inspect song columns failed: {e}")))?;
    let song_cols: HashSet<String> = cols_stmt
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(|e| MetroError::Storage(format!("query song columns failed: {e}")))?
        .collect::<Result<_, _>>()
        .map_err(|e| MetroError::Storage(format!("collect song columns failed: {e}")))?;
    if !song_cols.contains("id") || !song_cols.contains("title") {
        return Err(MetroError::InvalidInput(
            "backup database schema is missing required song columns".to_owned(),
        ));
    }

    let version: i32 = conn
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|e| MetroError::Storage(format!("read user_version failed: {e}")))?;
    require_supported_backup_database_version(version)?;
    Ok(version)
}

/// Snapshots any live SQLite database into a standalone disposable copy without modifying source WAL/SHM.
pub fn snapshot_readonly_copy(source: &Path, destination: &Path) -> MetroResult<()> {
    let src = open_readonly_sqlite(source)?;
    let mut dst = Connection::open(destination)
        .map_err(|e| MetroError::Storage(format!("open snapshot target failed: {e}")))?;
    let backup = Backup::new(&src, &mut dst)
        .map_err(|e| MetroError::Storage(format!("init sqlite backup failed: {e}")))?;
    backup
        .run_to_completion(256, Duration::from_millis(5), None)
        .map_err(|e| MetroError::Storage(format!("sqlite backup copy failed: {e}")))?;
    Ok(())
}

/// Imports an existing Metrolist SQLite database (v1 or 36..=68) from a read-only snapshot
/// cleanly into a target `MetroDb` file in one staged transaction, preserving source DB untouched.
pub fn import_metrolist_db_readonly(source: &Path, target: &MetroDb) -> MetroResult<ImportReport> {
    let snapshot = NamedTempFile::new()
        .map_err(|e| MetroError::Storage(format!("create temp snapshot failed: {e}")))?;
    snapshot_readonly_copy(source, snapshot.path())?;
    let source_version = validate_sqlite_database(snapshot.path())?;

    // Stage into a fresh Room-68 DB first so legacy schema conversion cannot fail half-way into target.
    let staged = NamedTempFile::new()
        .map_err(|e| MetroError::Storage(format!("create staged conversion db failed: {e}")))?;
    let staged_db = MetroDb::open(staged.path())?;
    staged_db.with_conn(|conn| copy_legacy_backup_tables(conn, snapshot.path(), source_version))?;
    staged_db.verify_integrity()?;

    let staged_path = staged.path().to_path_buf();
    let merge_res = target.with_conn(|dst_conn| {
        let escaped = sqlite_escape_literal(&staged_path.to_string_lossy());
        dst_conn
            .execute_batch(&format!(
                "PRAGMA foreign_keys = OFF; ATTACH DATABASE '{escaped}' AS src;"
            ))
            .map_err(|e| MetroError::Storage(format!("attach staged import db failed: {e}")))?;

        let merge_res = (|| -> MetroResult<ImportReport> {
            dst_conn
                .execute_batch("BEGIN IMMEDIATE TRANSACTION")
                .map_err(|e| MetroError::Storage(format!("begin import tx failed: {e}")))?;

            let run = (|| -> MetroResult<ImportReport> {
                let songs_imported = insert_ignore_shared_columns(dst_conn, "song")?;
                let artists_imported = insert_ignore_shared_columns(dst_conn, "artist")?;
                let albums_imported = insert_ignore_shared_columns(dst_conn, "album")?;
                let playlists_imported = insert_ignore_shared_columns(dst_conn, "playlist")?;
                for junction in [
                    "song_artist_map",
                    "song_album_map",
                    "album_artist_map",
                    "related_song_map",
                    "set_video_id",
                    "format",
                    "lyrics",
                    "podcast",
                    "speed_dial",
                    "pending_scrobble",
                    "import_track_match",
                    "search_history",
                    "playCount",
                    "recognition_history",
                    "cached_audio",
                ] {
                    insert_ignore_shared_columns(dst_conn, junction)?;
                }

                // Append playlist_song_map entries only for newly inserted playlists so repeat imports stay idempotent.
                let playlist_entries_imported = dst_conn
                    .execute(
                        "INSERT INTO main.playlist_song_map (playlistId, songId, position, setVideoId)
                         SELECT s.playlistId, s.songId, s.position, s.setVideoId
                         FROM src.playlist_song_map s
                         WHERE NOT EXISTS (
                             SELECT 1 FROM main.playlist_song_map m
                             WHERE m.playlistId = s.playlistId AND m.position = s.position AND m.songId = s.songId
                         )",
                        [],
                    )
                    .map_err(|e| MetroError::Storage(format!("merge playlist_song_map failed: {e}")))?;

                // Deduplicate history events using natural key (songId, timestamp, source) to stay repeat-idempotent.
                let events_imported = dst_conn
                    .execute(
                        "INSERT INTO main.event (songId, timestamp, playTime, playTimeKnown, source, remoteFeedbackToken, remoteSynced, remoteDateLabel, remoteAccountKey, remoteOrder)
                         SELECT s.songId, s.timestamp, s.playTime, s.playTimeKnown, s.source, s.remoteFeedbackToken, s.remoteSynced, s.remoteDateLabel, s.remoteAccountKey, s.remoteOrder
                         FROM src.event s
                         WHERE NOT EXISTS (
                             SELECT 1 FROM main.event m
                             WHERE m.songId = s.songId AND m.timestamp = s.timestamp AND m.source = s.source
                         )",
                        [],
                    )
                    .map_err(|e| MetroError::Storage(format!("merge event failed: {e}")))?;

                dst_conn
                    .execute_batch(
                        "INSERT OR IGNORE INTO main.history_snapshot (eventId, title, artists, album, duration, thumbnailUrl, remoteFeedbackToken, artistNamesJson, albumId)
                         SELECT me.id, hs.title, hs.artists, hs.album, hs.duration, hs.thumbnailUrl, hs.remoteFeedbackToken, hs.artistNamesJson, hs.albumId
                         FROM src.history_snapshot hs
                         JOIN src.event se ON se.id = hs.eventId
                         JOIN main.event me ON me.songId = se.songId AND me.timestamp = se.timestamp AND me.source = se.source;",
                    )
                    .map_err(|e| MetroError::Storage(format!("merge history_snapshot failed: {e}")))?;

                dst_conn
                    .execute_batch("INSERT OR REPLACE INTO history_import_policy (id, enabled) VALUES (1, 0)")
                    .map_err(|e| MetroError::Storage(format!("update history_import_policy failed: {e}")))?;

                Ok(ImportReport {
                    source_version,
                    songs_imported,
                    artists_imported,
                    albums_imported,
                    playlists_imported,
                    playlist_entries_imported,
                    events_imported,
                    repaired_or_skipped: 0,
                })
            })();

            match run {
                Ok(report) => {
                    dst_conn
                        .execute_batch("COMMIT")
                        .map_err(|e| MetroError::Storage(format!("commit import tx failed: {e}")))?;
                    Ok(report)
                }
                Err(err) => {
                    let _ = dst_conn.execute_batch("ROLLBACK");
                    Err(err)
                }
            }
        })();

        let _ = dst_conn.execute_batch("DETACH DATABASE src; PRAGMA foreign_keys = ON;");
        merge_res
    })?;

    target.verify_integrity()?;
    Ok(merge_res)
}

/// Converts any legacy Metrolist DB (`version == 1` or `36..=68`) cleanly into `dst_conn` (at Room 68).
pub fn copy_legacy_backup_tables(
    dst_conn: &Connection,
    legacy_path: &Path,
    legacy_version: i32,
) -> MetroResult<()> {
    let escaped = sqlite_escape_literal(&legacy_path.to_string_lossy());
    dst_conn
        .execute_batch(&format!(
            "PRAGMA foreign_keys = OFF; ATTACH DATABASE '{escaped}' AS legacy;"
        ))
        .map_err(|e| MetroError::Storage(format!("attach legacy db failed: {e}")))?;

    let result = (|| -> MetroResult<()> {
        dst_conn
            .execute_batch("BEGIN IMMEDIATE TRANSACTION")
            .map_err(|e| MetroError::Storage(format!("begin legacy tx failed: {e}")))?;

        let inner = (|| -> MetroResult<()> {
            let legacy_tables = user_tables(dst_conn, "legacy")?;
            require_supported_backup_database_tables(legacy_version, &legacy_tables)?;
            let main_tables = user_tables(dst_conn, "main")?;
            for table in &main_tables {
                copy_legacy_table(dst_conn, table, legacy_version)?;
            }
            if legacy_version == 1 {
                import_version_one(dst_conn)?;
            }
            apply_legacy_data_migrations(dst_conn, legacy_version)?;
            if legacy_version < 66 {
                dst_conn
                    .execute_batch(PROTECT_LEGACY_LYRICS_SQL)
                    .map_err(|e| {
                        MetroError::Storage(format!("protect legacy lyrics failed: {e}"))
                    })?;
            }
            remove_legacy_orphans(dst_conn)?;

            let mut fk = dst_conn
                .prepare("PRAGMA foreign_key_check")
                .map_err(|e| MetroError::Storage(format!("legacy fk check failed: {e}")))?;
            let mut rows = fk
                .query([])
                .map_err(|e| MetroError::Storage(format!("legacy fk query failed: {e}")))?;
            if rows
                .next()
                .map_err(|e| MetroError::Storage(format!("legacy fk step failed: {e}")))?
                .is_some()
            {
                return Err(MetroError::InvalidInput(
                    "legacy database contains invalid foreign-key relationships".to_owned(),
                ));
            }
            Ok(())
        })();

        match inner {
            Ok(()) => {
                dst_conn
                    .execute_batch("COMMIT")
                    .map_err(|e| MetroError::Storage(format!("commit legacy tx failed: {e}")))?;
                Ok(())
            }
            Err(err) => {
                let _ = dst_conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    })();

    let _ = dst_conn.execute_batch("DETACH DATABASE legacy; PRAGMA foreign_keys = ON;");
    result
}

fn insert_ignore_shared_columns(conn: &Connection, table: &str) -> MetroResult<usize> {
    let main_cols = table_columns(conn, "main", table)?;
    let src_cols = table_columns(conn, "src", table)?;
    let shared: Vec<String> = main_cols
        .into_iter()
        .filter(|c| src_cols.contains(c))
        .map(|c| sqlite_escape_identifier(&c))
        .collect();
    if shared.is_empty() {
        return Ok(0);
    }
    let cols_sql = shared.join(",");
    let tbl_sql = sqlite_escape_identifier(table);
    conn.execute(
        &format!(
            "INSERT OR IGNORE INTO main.{tbl_sql} ({cols_sql}) SELECT {cols_sql} FROM src.{tbl_sql}"
        ),
        [],
    )
    .map_err(|e| MetroError::Storage(format!("merge table {table} failed: {e}")))
}

fn user_tables(conn: &Connection, schema: &str) -> MetroResult<BTreeSet<String>> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT name FROM {schema}.sqlite_master WHERE type='table' \
             AND name NOT LIKE 'sqlite_%' AND name NOT IN ('room_master_table','android_metadata')"
        ))
        .map_err(|e| MetroError::Storage(format!("list user tables in {schema} failed: {e}")))?;
    let rows = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| MetroError::Storage(format!("query user tables failed: {e}")))?
        .collect::<Result<BTreeSet<_>, _>>()
        .map_err(|e| MetroError::Storage(format!("collect user tables failed: {e}")))?;
    Ok(rows)
}

fn legacy_table_exists(conn: &Connection, table: &str) -> MetroResult<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM legacy.sqlite_master WHERE type='table' AND name=?1)",
        params![table],
        |r| r.get(0),
    )
    .map_err(|e| MetroError::Storage(format!("check legacy table exists failed: {e}")))
}

fn table_columns(conn: &Connection, schema: &str, table: &str) -> MetroResult<Vec<String>> {
    let ident = sqlite_escape_identifier(table);
    let mut stmt = conn
        .prepare(&format!("PRAGMA {schema}.table_info({ident})"))
        .map_err(|e| MetroError::Storage(format!("table_info {schema}.{table} failed: {e}")))?;
    stmt.query_map([], |r| r.get::<_, String>(1))
        .map_err(|e| MetroError::Storage(format!("query table_info failed: {e}")))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| MetroError::Storage(format!("collect table_info failed: {e}")))
}

fn required_columns(conn: &Connection, table: &str) -> MetroResult<BTreeSet<String>> {
    let ident = sqlite_escape_identifier(table);
    let mut stmt = conn
        .prepare(&format!("PRAGMA main.table_info({ident})"))
        .map_err(|e| MetroError::Storage(format!("required_columns {table} failed: {e}")))?;
    let mut out = BTreeSet::new();
    let mut rows = stmt
        .query([])
        .map_err(|e| MetroError::Storage(format!("query required_columns failed: {e}")))?;
    while let Some(row) = rows
        .next()
        .map_err(|e| MetroError::Storage(format!("step required_columns failed: {e}")))?
    {
        let not_null: i64 = row.get(3).unwrap_or(0);
        let default_is_null = matches!(row.get_ref(4), Ok(rusqlite::types::ValueRef::Null));
        if not_null != 0 && default_is_null {
            out.insert(row.get::<_, String>(1).unwrap_or_default());
        }
    }
    Ok(out)
}

fn copy_legacy_table(conn: &Connection, table: &str, legacy_version: i32) -> MetroResult<()> {
    let tbl_sql = sqlite_escape_identifier(table);
    conn.execute(&format!("DELETE FROM main.{tbl_sql}"), [])
        .map_err(|e| MetroError::Storage(format!("clear main.{table} failed: {e}")))?;

    if legacy_version == 1 && VERSION_ONE_EXPLICIT_TABLES.contains(&table) {
        return Ok(());
    }
    let source_table = if legacy_table_exists(conn, table)? {
        table
    } else if table == "speed_dial" && legacy_table_exists(conn, "speed_dial_item")? {
        "speed_dial_item"
    } else {
        return Ok(());
    };

    let legacy_cols: BTreeSet<String> = table_columns(conn, "legacy", source_table)?
        .into_iter()
        .collect();
    let main_cols = table_columns(conn, "main", table)?;
    let mut shared: Vec<String> = main_cols
        .into_iter()
        .filter(|c| legacy_cols.contains(c))
        .collect();

    let needs_speed_dial_index = table == "speed_dial" && !legacy_cols.contains("index");
    if needs_speed_dial_index {
        let src_sql = sqlite_escape_identifier(source_table);
        let count: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM legacy.{src_sql}"), [], |r| {
                r.get(0)
            })
            .map_err(|e| MetroError::Storage(format!("count speed_dial failed: {e}")))?;
        if count as usize > LEGACY_SPEED_DIAL_MAX_ROWS {
            return Err(MetroError::InvalidInput(
                "legacy speed dial exceeds max row limit".to_owned(),
            ));
        }
        shared.retain(|c| c != "index");
    }
    let needs_cached_kind = table == "cached_audio" && !legacy_cols.contains("kind");

    let required = required_columns(conn, table)?;
    for req in &required {
        if req == "id"
            && (table == "playlist_song_map"
                || table == "event"
                || table == "related_song_map"
                || table == "recognition_history"
                || table == "search_history")
            && !legacy_cols.contains("id")
        {
            continue;
        }
        let supplied =
            (needs_speed_dial_index && req == "index") || (needs_cached_kind && req == "kind");
        if !legacy_cols.contains(req) && !supplied {
            return Err(MetroError::InvalidInput(format!(
                "legacy table {table} missing required column {req}"
            )));
        }
    }

    if shared.is_empty() && !needs_speed_dial_index && !needs_cached_kind {
        return Ok(());
    }

    let mut target_cols: Vec<String> = shared.iter().map(|c| sqlite_escape_identifier(c)).collect();
    let mut source_cols = target_cols.clone();
    let src_sql = sqlite_escape_identifier(source_table);
    if needs_speed_dial_index {
        target_cols.push("\"index\"".to_owned());
        source_cols.push(format!(
            "(SELECT COUNT(*) - 1 FROM legacy.{src_sql} AS earlier \
             WHERE earlier.createDate < legacy_sd.createDate \
             OR (earlier.createDate = legacy_sd.createDate AND earlier.id <= legacy_sd.id))"
        ));
    }
    if needs_cached_kind {
        target_cols.push("\"kind\"".to_owned());
        source_cols.push("'CACHE'".to_owned());
    }

    let from_clause = if needs_speed_dial_index {
        format!("legacy.{src_sql} AS legacy_sd")
    } else {
        format!("legacy.{src_sql}")
    };

    conn.execute(
        &format!(
            "INSERT INTO main.{tbl_sql} ({}) SELECT {} FROM {from_clause}",
            target_cols.join(","),
            source_cols.join(",")
        ),
        [],
    )
    .map_err(|e| MetroError::Storage(format!("copy legacy table {table} failed: {e}")))?;
    Ok(())
}

fn import_version_one(conn: &Connection) -> MetroResult<()> {
    conn.execute_batch(
        "INSERT INTO main.song (id, title, duration, liked, totalPlayTime, inLibrary, isDownloaded)
         SELECT id, title, duration, liked, 0, create_date, CASE WHEN download_state != 0 THEN 1 ELSE 0 END FROM legacy.song;
         INSERT INTO main.artist (id, name, lastUpdateTime) SELECT CAST(id AS TEXT), name, 0 FROM legacy.artist;
         INSERT INTO main.playlist (id, name) SELECT CAST(playlistId AS TEXT), name FROM legacy.playlist;
         INSERT INTO main.song_artist_map (songId, artistId, position)
         SELECT id, CAST(artistId AS TEXT), 0 FROM legacy.song WHERE artistId IS NOT NULL;
         INSERT INTO main.playlist_song_map (id, playlistId, songId, position)
         SELECT id, CAST(playlistId AS TEXT), songId, idInPlaylist FROM legacy.playlist_song;",
    )
    .map_err(|e| MetroError::Storage(format!("import version-1 backup tables failed: {e}")))
}

fn apply_legacy_data_migrations(conn: &Connection, version: i32) -> MetroResult<()> {
    if version < 45 {
        conn.execute_batch(
            "UPDATE lyrics SET offsetMs = COALESCE((SELECT lyricsOffset FROM song WHERE song.id = lyrics.id), 0);
             UPDATE speed_dial SET type = 'PODCAST' WHERE type = 'PLAYLIST' AND id LIKE 'MPSP%';
             UPDATE song SET customArtist = (
                 SELECT group_concat(name, ', ') FROM (
                     SELECT artist.name FROM song_artist_map JOIN artist ON artist.id = song_artist_map.artistId
                     WHERE song_artist_map.songId = song.id ORDER BY song_artist_map.position
                 )
             )
             WHERE customArtist IS NULL AND isLocal NOT IN (1, 'true')
               AND EXISTS (SELECT 1 FROM song_artist_map WHERE song_artist_map.songId = song.id)
               AND NOT EXISTS (
                   SELECT 1 FROM song_artist_map JOIN artist ON artist.id = song_artist_map.artistId
                   WHERE song_artist_map.songId = song.id AND NOT (artist.isLocal IN (1, 'true') AND artist.id LIKE 'LA%')
               );",
        )
        .map_err(|e| MetroError::Storage(format!("legacy migration <45 failed: {e}")))?;
    }
    if version < 46 {
        conn.execute_batch(
            "DELETE FROM playlist
             WHERE id GLOB 'LP????????' AND browseId IS NULL AND name = 'Playlist'
               AND isEditable = 0 AND isLocal = 0 AND remoteSongCount = 0 AND thumbnailUrl IS NULL
               AND NOT EXISTS (SELECT 1 FROM playlist_song_map WHERE playlistId = playlist.id);",
        )
        .map_err(|e| MetroError::Storage(format!("legacy migration <46 failed: {e}")))?;
    }
    if version < 51 {
        conn.execute_batch(
            "UPDATE event SET playTimeKnown = 0 WHERE source = 'YOUTUBE';
             INSERT OR REPLACE INTO history_import_policy (id, enabled) VALUES (1, 0);",
        )
        .map_err(|e| MetroError::Storage(format!("legacy migration <51 failed: {e}")))?;
    }
    Ok(())
}

fn remove_legacy_orphans(conn: &Connection) -> MetroResult<()> {
    conn.execute_batch(
        "DELETE FROM song_artist_map WHERE songId NOT IN (SELECT id FROM song) OR artistId NOT IN (SELECT id FROM artist);
         DELETE FROM song_album_map WHERE songId NOT IN (SELECT id FROM song) OR albumId NOT IN (SELECT id FROM album);
         DELETE FROM album_artist_map WHERE albumId NOT IN (SELECT id FROM album) OR artistId NOT IN (SELECT id FROM artist);
         DELETE FROM playlist_song_map WHERE songId NOT IN (SELECT id FROM song) OR playlistId NOT IN (SELECT id FROM playlist);
         DELETE FROM import_track_match WHERE songId NOT IN (SELECT id FROM song) OR playlistId NOT IN (SELECT id FROM playlist);
         DELETE FROM related_song_map WHERE songId NOT IN (SELECT id FROM song) OR relatedSongId NOT IN (SELECT id FROM song);
         DELETE FROM event WHERE songId NOT IN (SELECT id FROM song);
         DELETE FROM history_snapshot WHERE eventId NOT IN (SELECT id FROM event);
         UPDATE history_provenance SET eventId = NULL WHERE eventId NOT IN (SELECT id FROM event);",
    )
    .map_err(|e| MetroError::Storage(format!("remove legacy orphans failed: {e}")))
}

pub fn is_valid_youtube_video_id_11(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Detects supported third-party Android/desktop music library schemas read-only.
pub fn detect_foreign_library_family(
    conn: &Connection,
) -> MetroResult<Option<ForeignLibraryFamily>> {
    let tables = foreign_table_columns(conn)?;
    let has = |table: &str, cols: &[&str]| {
        tables
            .get(&table.to_ascii_lowercase())
            .is_some_and(|set| cols.iter().all(|c| set.contains(&c.to_ascii_lowercase())))
    };

    if has("song", &["id", "title", "liked"])
        && has("playlist", &["id", "name"])
        && has("playlist_song_map", &["playlistid", "songid", "position"])
    {
        return Ok(Some(ForeignLibraryFamily::Innertune));
    }
    if has("song", &["id", "title", "likedat", "totalplaytimems"])
        && has("playlist", &["id", "name"])
        && has("songplaylistmap", &["songid", "playlistid", "position"])
    {
        return Ok(Some(ForeignLibraryFamily::Vimusic));
    }
    if has("songs", &["id", "title", "liked_at", "total_playtime"])
        && has("playlists", &["id", "name"])
        && has("song_playlist_map", &["song_id", "playlist_id", "position"])
    {
        return Ok(Some(ForeignLibraryFamily::Kreate));
    }
    if has("song", &["videoid", "title", "liked"])
        && has("local_playlist", &["id", "title"])
        && has(
            "pair_song_local_playlist",
            &["playlistid", "songid", "position"],
        )
    {
        return Ok(Some(ForeignLibraryFamily::Simpmusic));
    }
    if has(
        "songs",
        &[
            "id",
            "title",
            "artistname",
            "durationsec",
            "liked",
            "likedat",
            "lastplayed",
        ],
    ) && has("play_events", &["id", "songid", "timestamp", "playedms"])
    {
        return Ok(Some(ForeignLibraryFamily::Prism));
    }
    Ok(None)
}

fn foreign_table_columns(conn: &Connection) -> MetroResult<HashMap<String, HashSet<String>>> {
    let mut stmt = conn
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .map_err(|e| MetroError::Storage(format!("list foreign tables failed: {e}")))?;
    let names = stmt
        .query_map([], |r| r.get::<_, String>(0))
        .map_err(|e| MetroError::Storage(format!("query foreign tables failed: {e}")))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| MetroError::Storage(format!("collect foreign tables failed: {e}")))?;

    let mut out = HashMap::new();
    for table in names {
        let cols: HashSet<String> = table_columns(conn, "main", &table)?
            .into_iter()
            .map(|c| c.to_ascii_lowercase())
            .collect();
        out.insert(table.to_ascii_lowercase(), cols);
    }
    Ok(out)
}

/// Reads a Prism SQLite library read-only (`songs` + `play_events`, never fabricating play duration from `lastPlayed`).
pub fn read_prism_sqlite(path: &Path) -> MetroResult<ForeignLibrary> {
    let conn = open_readonly_sqlite(path)?;
    if detect_foreign_library_family(&conn)? != Some(ForeignLibraryFamily::Prism) {
        return Err(MetroError::InvalidInput(
            "selected database is not a Prism backup".to_owned(),
        ));
    }

    let mut song_stmt = conn
        .prepare(
            "SELECT id, title, artistName, artistId, albumTitle, albumId, durationSec, thumbnail,
                    isVideo, liked, likedAt, primaryArtist, artistsJson
             FROM songs",
        )
        .map_err(|e| MetroError::Storage(format!("read prism songs failed: {e}")))?;

    let songs = song_stmt
        .query_map([], |r| {
            let id: String = r.get(0)?;
            let artist_name: String = r.get(2)?;
            let artist_id: Option<String> = r.get(3)?;
            let primary_artist: String = r.get(11)?;
            let artists_json: Option<String> = r.get(12)?;
            let parsed_artists = parse_prism_artists(
                artists_json.as_deref(),
                &primary_artist,
                &artist_name,
                artist_id,
            );
            let dur: i32 = r.get(6)?;
            let liked = r.get::<_, i64>(9)? != 0;
            let liked_at: i64 = r.get(10)?;
            Ok(ForeignSong {
                is_local: id.starts_with("local:"),
                id,
                title: r.get(1)?,
                artists: parsed_artists,
                album_id: r.get(5)?,
                album_name: r.get(4)?,
                duration_seconds: (dur > 0).then_some(dur),
                thumbnail_url: r.get(7)?,
                explicit: false,
                liked,
                liked_at: (liked && liked_at > 0).then_some(liked_at),
                in_library_at: None,
                total_play_time_ms: 0,
                is_video: r.get::<_, i64>(8)? != 0,
                is_uploaded: false,
                is_episode: false,
                is_live: false,
            })
        })
        .map_err(|e| MetroError::Storage(format!("query prism songs failed: {e}")))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| MetroError::Storage(format!("collect prism songs failed: {e}")))?;

    let mut play_stmt = conn
        .prepare("SELECT songId, timestamp, playedMs FROM play_events WHERE playedMs > 0")
        .map_err(|e| MetroError::Storage(format!("read prism play_events failed: {e}")))?;
    let plays = play_stmt
        .query_map([], |r| {
            Ok(ForeignPlay {
                song_id: r.get(0)?,
                played_at: r.get(1)?,
                play_time_ms: r.get(2)?,
            })
        })
        .map_err(|e| MetroError::Storage(format!("query prism play_events failed: {e}")))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| MetroError::Storage(format!("collect prism play_events failed: {e}")))?;

    Ok(ForeignLibrary {
        family: ForeignLibraryFamily::Prism,
        songs,
        playlists: Vec::new(),
        plays,
        artists: Vec::new(),
        albums: Vec::new(),
    })
}

fn parse_prism_artists(
    artists_json: Option<&str>,
    primary_artist: &str,
    artist_name: &str,
    artist_id: Option<String>,
) -> Vec<ForeignArtist> {
    if let Some(raw) = artists_json
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(raw)
        && let Some(arr) = val.as_array()
    {
        let parsed: Vec<ForeignArtist> = arr
            .iter()
            .filter_map(|item| {
                let name = item.get("name")?.as_str()?.trim();
                if name.is_empty() {
                    return None;
                }
                let id = item
                    .get("id")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned);
                Some(ForeignArtist {
                    id,
                    name: name.to_owned(),
                })
            })
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    let fallback = if !primary_artist.trim().is_empty() {
        primary_artist.trim()
    } else {
        artist_name.trim()
    };
    if fallback.is_empty() {
        Vec::new()
    } else {
        vec![ForeignArtist {
            id: artist_id,
            name: fallback.to_owned(),
        }]
    }
}
