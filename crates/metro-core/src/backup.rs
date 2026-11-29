use crate::db::importer::{
    ForeignBookmark, ForeignLibrary, ForeignPlaylist, copy_legacy_backup_tables, read_prism_sqlite,
    require_supported_backup_database_version, validate_sqlite_database,
};
use crate::db::{CURRENT_SCHEMA_VERSION, MetroDb};
use crate::error::{MetroError, MetroResult};
use crate::fs_util::{
    atomic_write_bytes, copy_bounded, now_epoch_ms, replace_file, temp_sibling_path,
};
use crate::settings::{MetroPaths, PortableSettings, SettingsStore};
use quick_xml::Reader;
use quick_xml::events::Event;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

pub const BACKUP_MANIFEST_ENTRY: &str = "backup.json";
pub const BACKUP_DATABASE_ENTRY: &str = "song.db";
pub const BACKUP_SETTINGS_ENTRY: &str = "settings.json";
pub const PRISM_MAX_ZIP_ENTRIES: usize = 4_096;

/// Mirrors `BackupArchiveLimits` from `BackupFormat.kt`.
pub mod limits {
    pub const DATABASE_BYTES: u64 = 512 * 1024 * 1024;
    pub const SETTINGS_BYTES: u64 = 10 * 1024 * 1024;
    pub const MANIFEST_BYTES: u64 = 64 * 1024;
    pub const UNKNOWN_ENTRY_BYTES: u64 = 10 * 1024 * 1024;
    pub const ENTRY_COUNT: usize = 16;
    pub const TOTAL_UNCOMPRESSED_BYTES: u64 = 600 * 1024 * 1024;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum BackupPlatform {
    Android,
    Desktop,
    Ios,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackupManifest {
    pub format_version: i32,
    pub platform: BackupPlatform,
    pub database_version: Option<i32>,
}

/// Exports database snapshot, portable settings, and v2 manifest into a ZIP archive safely.
/// Refuses overwriting the live database path or its `-wal`/`-shm`/`-journal` sidecars.
pub fn export_backup_zip(
    db: &MetroDb,
    paths: &MetroPaths,
    settings: &SettingsStore,
    destination: &Path,
) -> MetroResult<()> {
    let protected = protected_db_paths(&paths.database_file());
    let dest_norm = canonical_or_parent(destination);
    if protected.iter().any(|p| p == &dest_norm) {
        return Err(MetroError::InvalidInput(
            "refusing to overwrite active database or sidecar file with backup archive".to_owned(),
        ));
    }

    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| MetroError::Storage(format!("create backup dir failed: {e}")))?;
    }

    let tmp_dir =
        TempDir::new().map_err(|e| MetroError::Storage(format!("create temp dir failed: {e}")))?;
    let db_snapshot = tmp_dir.path().join("snapshot.db");
    db.snapshot_to(&db_snapshot)?;
    validate_sqlite_database(&db_snapshot)?;

    let settings_json = serde_json::to_vec(&settings.export_portable_settings())
        .map_err(|e| MetroError::Decode(e.to_string()))?;
    if settings_json.len() as u64 > limits::SETTINGS_BYTES {
        return Err(MetroError::InvalidInput(
            "settings payload exceeds backup size limit".to_owned(),
        ));
    }

    let manifest_json = serde_json::to_vec(&BackupManifest {
        format_version: 2,
        platform: BackupPlatform::Desktop,
        database_version: Some(CURRENT_SCHEMA_VERSION),
    })
    .map_err(|e| MetroError::Decode(e.to_string()))?;

    let tmp_zip = temp_sibling_path(destination, "backup")?;
    let write_res = (|| -> MetroResult<()> {
        let file = File::create(&tmp_zip)
            .map_err(|e| MetroError::Storage(format!("create archive failed: {e}")))?;
        let mut zip = ZipWriter::new(BufWriter::new(file));
        let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

        zip.start_file(BACKUP_MANIFEST_ENTRY, opts)
            .map_err(|e| MetroError::Storage(e.to_string()))?;
        zip.write_all(&manifest_json)
            .map_err(|e| MetroError::Storage(e.to_string()))?;

        zip.start_file(BACKUP_SETTINGS_ENTRY, opts)
            .map_err(|e| MetroError::Storage(e.to_string()))?;
        zip.write_all(&settings_json)
            .map_err(|e| MetroError::Storage(e.to_string()))?;

        zip.start_file(BACKUP_DATABASE_ENTRY, opts)
            .map_err(|e| MetroError::Storage(e.to_string()))?;
        let mut snap_file = File::open(&db_snapshot)
            .map_err(|e| MetroError::Storage(format!("open db snapshot failed: {e}")))?;
        copy_bounded(
            &mut snap_file,
            &mut zip,
            limits::DATABASE_BYTES,
            BACKUP_DATABASE_ENTRY,
        )?;
        zip.finish()
            .map_err(|e| MetroError::Storage(e.to_string()))?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_zip);
        return Err(err);
    }
    if let Err(err) = replace_file(&tmp_zip, destination) {
        let _ = fs::remove_file(&tmp_zip);
        return Err(err);
    }
    Ok(())
}

/// Validates and atomically restores a Metrolist ZIP backup with automatic rollback on DB/verification failure.
pub fn restore_backup_zip(
    source_zip: &Path,
    paths: &MetroPaths,
    settings: &mut SettingsStore,
) -> MetroResult<MetroDb> {
    let file = File::open(source_zip)
        .map_err(|e| MetroError::Storage(format!("open backup archive failed: {e}")))?;
    let mut zip = ZipArchive::new(BufReader::new(file))
        .map_err(|e| MetroError::InvalidInput(format!("invalid backup zip archive: {e}")))?;

    if zip.len() > limits::ENTRY_COUNT {
        return Err(MetroError::InvalidInput(format!(
            "backup contains too many entries ({} > {})",
            zip.len(),
            limits::ENTRY_COUNT
        )));
    }

    let stage_dir = paths.restore_dir();
    let _ = fs::remove_dir_all(&stage_dir);
    fs::create_dir_all(&stage_dir)
        .map_err(|e| MetroError::Storage(format!("create restore dir failed: {e}")))?;

    let mut manifest: Option<BackupManifest> = None;
    let mut found_data = false;
    let mut total_bytes: u64 = 0;

    for i in 0..zip.len() {
        let mut entry = zip
            .by_index(i)
            .map_err(|e| MetroError::InvalidInput(format!("read zip entry {i} failed: {e}")))?;
        let safe_name = safe_zip_entry_name(&entry, "backup zip")?;

        match safe_name.as_str() {
            BACKUP_MANIFEST_ENTRY => {
                if manifest.is_some() {
                    return Err(MetroError::InvalidInput(
                        "duplicate backup manifest".to_owned(),
                    ));
                }
                let mut buf = Vec::new();
                total_bytes +=
                    copy_bounded(&mut entry, &mut buf, limits::MANIFEST_BYTES, "manifest")?;
                let parsed: BackupManifest = serde_json::from_slice(&buf)
                    .map_err(|e| MetroError::InvalidInput(format!("invalid manifest json: {e}")))?;
                if !(1..=2).contains(&parsed.format_version) {
                    return Err(MetroError::InvalidInput(format!(
                        "unsupported backup format version {}",
                        parsed.format_version
                    )));
                }
                if let Some(v) = parsed.database_version {
                    require_supported_backup_database_version(v)?;
                }
                manifest = Some(parsed);
            }
            BACKUP_DATABASE_ENTRY | "song.db-wal" => {
                let out_path = stage_dir.join(&safe_name);
                if out_path.exists() {
                    return Err(MetroError::InvalidInput(format!(
                        "duplicate zip entry {safe_name}"
                    )));
                }
                let mut out = File::create(&out_path)
                    .map_err(|e| MetroError::Storage(format!("extract {safe_name} failed: {e}")))?;
                total_bytes +=
                    copy_bounded(&mut entry, &mut out, limits::DATABASE_BYTES, &safe_name)?;
                found_data = true;
            }
            BACKUP_SETTINGS_ENTRY => {
                let out_path = stage_dir.join(BACKUP_SETTINGS_ENTRY);
                if out_path.exists() {
                    return Err(MetroError::InvalidInput(
                        "duplicate settings.json".to_owned(),
                    ));
                }
                let mut out = File::create(&out_path).map_err(|e| {
                    MetroError::Storage(format!("extract settings.json failed: {e}"))
                })?;
                total_bytes += copy_bounded(
                    &mut entry,
                    &mut out,
                    limits::SETTINGS_BYTES,
                    BACKUP_SETTINGS_ENTRY,
                )?;
                found_data = true;
            }
            _ => {
                let mut sink = std::io::sink();
                total_bytes += copy_bounded(
                    &mut entry,
                    &mut sink,
                    limits::UNKNOWN_ENTRY_BYTES,
                    "unknown",
                )?;
            }
        }
        if total_bytes > limits::TOTAL_UNCOMPRESSED_BYTES {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(MetroError::InvalidInput(
                "backup uncompressed size exceeds safety budget".to_owned(),
            ));
        }
    }

    if !found_data {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err(MetroError::InvalidInput(
            "backup archive contains no database or settings".to_owned(),
        ));
    }

    let staged_wal = stage_dir.join("song.db-wal");
    let staged_db = stage_dir.join(BACKUP_DATABASE_ENTRY);
    if staged_wal.exists() && !staged_db.exists() {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err(MetroError::InvalidInput(
            "backup contains WAL without database".to_owned(),
        ));
    }

    let staged_settings = stage_dir.join(BACKUP_SETTINGS_ENTRY);
    let restored_settings: Option<PortableSettings> = if staged_settings.is_file() {
        let text = fs::read_to_string(&staged_settings)
            .map_err(|e| MetroError::Storage(format!("read staged settings failed: {e}")))?;
        let parsed: PortableSettings = serde_json::from_str(&text)
            .map_err(|e| MetroError::InvalidInput(format!("invalid settings.json: {e}")))?;
        parsed.validate()?;
        Some(parsed)
    } else {
        None
    };

    if staged_db.is_file() {
        if staged_wal.is_file() {
            // Checkpoint staged WAL before validating.
            let conn = rusqlite::Connection::open(&staged_db)
                .map_err(|e| MetroError::Storage(format!("open staged db failed: {e}")))?;
            conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .map_err(|e| MetroError::Storage(format!("checkpoint staged db failed: {e}")))?;
        }
        let version = validate_sqlite_database(&staged_db)?;
        if let Some(m) = &manifest
            && let Some(declared) = m.database_version
            && declared != version
        {
            return Err(MetroError::InvalidInput(
                "backup database version mismatches manifest".to_owned(),
            ));
        }
        if version != CURRENT_SCHEMA_VERSION {
            let converted_path = stage_dir.join("converted.db");
            let _ = fs::remove_file(&converted_path);
            let converted = MetroDb::open(&converted_path)?;
            converted.with_conn(|conn| copy_legacy_backup_tables(conn, &staged_db, version))?;
            converted.verify_integrity()?;
            drop(converted);
            replace_file(&converted_path, &staged_db)?;
        }
    }

    // Preserve previous live files for rollback before atomic swap.
    let live_db = paths.database_file();
    let prev_settings = settings.export_portable_settings();
    let backup_db = stage_dir.join("previous.db");
    let backup_wal = stage_dir.join("previous.db-wal");
    let backup_shm = stage_dir.join("previous.db-shm");

    if live_db.is_file() {
        let _ = fs::copy(&live_db, &backup_db);
    }
    let live_wal = sidecar_path(&live_db, "-wal");
    let live_shm = sidecar_path(&live_db, "-shm");
    if live_wal.is_file() {
        let _ = fs::copy(&live_wal, &backup_wal);
    }
    if live_shm.is_file() {
        let _ = fs::copy(&live_shm, &backup_shm);
    }

    let apply_res = (|| -> MetroResult<MetroDb> {
        if staged_db.is_file() {
            let _ = fs::remove_file(&live_wal);
            let _ = fs::remove_file(&live_shm);
            let bytes = fs::read(&staged_db)
                .map_err(|e| MetroError::Storage(format!("read converted db failed: {e}")))?;
            atomic_write_bytes(&live_db, &bytes)?;
        }
        if let Some(ref s) = restored_settings {
            settings.import_portable_settings(s)?;
        }
        let opened = MetroDb::open(&live_db)?;
        opened.verify_integrity()?;
        Ok(opened)
    })();

    match apply_res {
        Ok(db) => {
            let _ = fs::remove_dir_all(&stage_dir);
            Ok(db)
        }
        Err(err) => {
            if backup_db.is_file() {
                let _ = fs::copy(&backup_db, &live_db);
            }
            if backup_wal.is_file() {
                let _ = fs::copy(&backup_wal, &live_wal);
            } else {
                let _ = fs::remove_file(&live_wal);
            }
            if backup_shm.is_file() {
                let _ = fs::copy(&backup_shm, &live_shm);
            } else {
                let _ = fs::remove_file(&live_shm);
            }
            let _ = settings.import_portable_settings(&prev_settings);
            let _ = fs::remove_dir_all(&stage_dir);
            Err(err)
        }
    }
}

/// Safely extracts `<string name="favorites">[...]</string>` from Android SharedPreferences XML while rejecting DTD/XXE.
pub fn parse_prism_artist_preferences_xml(xml: &str) -> MetroResult<Vec<ForeignBookmark>> {
    if xml.to_ascii_lowercase().contains("<!doctype")
        || xml.to_ascii_lowercase().contains("<!entity")
    {
        return Err(MetroError::InvalidInput(
            "rejecting XML with DOCTYPE/ENTITY declaration".to_owned(),
        ));
    }

    let mut reader = Reader::from_str(xml);
    let mut in_favorites = false;
    let mut favorites_buf = String::new();
    let mut found_favorites = false;

    loop {
        match reader.read_event() {
            Ok(Event::DocType(_)) => {
                return Err(MetroError::InvalidInput(
                    "rejecting XML DocType declaration".to_owned(),
                ));
            }
            Ok(Event::Start(e)) if e.name().as_ref() == "string" => {
                in_favorites = e
                    .attributes()
                    .flatten()
                    .any(|a| a.key.as_ref() == "name" && a.value.as_ref() == "favorites");
                if in_favorites {
                    favorites_buf.clear();
                    found_favorites = true;
                }
            }
            Ok(Event::Text(t)) if in_favorites => {
                favorites_buf.push_str(&t.xml10_content());
            }
            Ok(Event::GeneralRef(r)) if in_favorites => match r.xml10_content().as_ref() {
                "quot" => favorites_buf.push('"'),
                "amp" => favorites_buf.push('&'),
                "lt" => favorites_buf.push('<'),
                "gt" => favorites_buf.push('>'),
                "apos" => favorites_buf.push('\''),
                _ => match r.resolve_char_ref() {
                    Ok(Some(ch)) => favorites_buf.push(ch),
                    _ => {
                        return Err(MetroError::InvalidInput(
                            "unsupported XML entity reference".to_owned(),
                        ));
                    }
                },
            },
            Ok(Event::End(e)) if e.name().as_ref() == "string" => {
                in_favorites = false;
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(MetroError::Decode(format!(
                    "malformed artist_prefs XML: {e}"
                )));
            }
            _ => {}
        }
    }

    if !found_favorites {
        return Ok(Vec::new());
    }
    let arr: Vec<serde_json::Value> = serde_json::from_str(&favorites_buf)
        .map_err(|e| MetroError::InvalidInput(format!("invalid Prism favorites JSON: {e}")))?;

    let now = now_epoch_ms();
    arr.into_iter()
        .map(|item| {
            let id = item
                .get("id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| MetroError::InvalidInput("Prism favorite missing id".to_owned()))?
                .to_owned();
            let name = item
                .get("name")
                .and_then(|v| v.as_str())
                .ok_or_else(|| MetroError::InvalidInput("Prism favorite missing name".to_owned()))?
                .to_owned();
            let thumbnail_url = item
                .get("thumbnail")
                .and_then(|v| v.as_str())
                .map(ToOwned::to_owned);
            let bookmarked_at = item
                .get("at")
                .and_then(|v| v.as_i64())
                .filter(|&ts| ts > 0)
                .unwrap_or(now);
            Ok(ForeignBookmark {
                id,
                name,
                thumbnail_url,
                bookmarked_at,
                year: None,
            })
        })
        .collect()
}

/// Parses a complete Prism ZIP backup (`databases/prism.db` + JSON companion files + XXE-safe `artist_prefs.xml`).
pub fn read_prism_backup_zip(archive_path: &Path) -> MetroResult<ForeignLibrary> {
    let file = File::open(archive_path)
        .map_err(|e| MetroError::Storage(format!("open Prism archive failed: {e}")))?;
    let mut zip = ZipArchive::new(BufReader::new(file))
        .map_err(|e| MetroError::InvalidInput(format!("invalid Prism zip: {e}")))?;
    if zip.len() > PRISM_MAX_ZIP_ENTRIES {
        return Err(MetroError::InvalidInput(
            "Prism archive exceeds 4,096-entry limit".to_owned(),
        ));
    }

    let tmp_dir = TempDir::new()
        .map_err(|e| MetroError::Storage(format!("create Prism temp dir failed: {e}")))?;
    let mut db_path: Option<PathBuf> = None;
    let mut companion_texts: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    let mut artist_prefs_xml: Option<String> = None;

    for i in 0..zip.len() {
        let mut entry = zip
            .by_index(i)
            .map_err(|e| MetroError::InvalidInput(e.to_string()))?;
        let name = safe_zip_entry_name(&entry, "Prism zip")?;

        if name == "databases/prism.db" {
            let dest = tmp_dir.path().join("prism.db");
            let mut out = File::create(&dest).map_err(|e| MetroError::Storage(e.to_string()))?;
            copy_bounded(&mut entry, &mut out, limits::DATABASE_BYTES, &name)?;
            db_path = Some(dest);
        } else if name == "files/library/prism.json"
            || name == "files/offline/library.json"
            || (name.starts_with("files/offline/pages/") && name.ends_with(".json"))
        {
            let mut text = String::new();
            let mut limited = entry.take(limits::SETTINGS_BYTES);
            limited
                .read_to_string(&mut text)
                .map_err(|e| MetroError::Decode(e.to_string()))?;
            companion_texts.insert(name, text);
        } else if name == "shared_prefs/artist_prefs.xml" {
            let mut xml = String::new();
            let mut limited = entry.take(limits::SETTINGS_BYTES);
            limited
                .read_to_string(&mut xml)
                .map_err(|e| MetroError::Decode(e.to_string()))?;
            artist_prefs_xml = Some(xml);
        }
    }

    let db_file = db_path.ok_or_else(|| {
        MetroError::InvalidInput("Prism archive missing databases/prism.db".to_owned())
    })?;
    let mut lib = read_prism_sqlite(&db_file)?;

    if let Some(raw_local) = companion_texts.get("files/library/prism.json") {
        let json: serde_json::Value = serde_json::from_str(raw_local)
            .map_err(|e| MetroError::InvalidInput(format!("invalid prism.json: {e}")))?;
        if let Some(lists) = json.get("lists").and_then(|v| v.as_array()) {
            for list in lists {
                let title = list.get("title").and_then(|v| v.as_str()).ok_or_else(|| {
                    MetroError::InvalidInput("Prism list missing title".to_owned())
                })?;
                let song_ids = extract_prism_song_ids(list);
                lib.playlists.push(ForeignPlaylist {
                    name: title.to_owned(),
                    browse_id: None,
                    song_ids,
                    is_editable: true,
                    local_copy: true,
                    description: list
                        .get("description")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned),
                    created_at: list.get("createdAt").and_then(|v| v.as_i64()),
                    updated_at: list.get("updatedAt").and_then(|v| v.as_i64()),
                    thumbnail_url: None,
                });
            }
        }
    }

    if let Some(raw_remote) = companion_texts.get("files/offline/library.json") {
        let json: serde_json::Value = serde_json::from_str(raw_remote)
            .map_err(|e| MetroError::InvalidInput(format!("invalid offline/library.json: {e}")))?;
        if let Some(playlists) = json.get("playlists").and_then(|v| v.as_array()) {
            let mut seen_ids = HashSet::new();
            for pl in playlists {
                if pl.get("kind").and_then(|v| v.as_str()) != Some("playlist")
                    || pl.get("isMix").and_then(|v| v.as_bool()) == Some(true)
                {
                    continue;
                }
                let Some(src_id) = pl.get("id").and_then(|v| v.as_str()) else {
                    continue;
                };
                if !seen_ids.insert(src_id.to_owned()) {
                    continue;
                }
                let clean_id = src_id.strip_prefix("VL").unwrap_or(src_id);
                if clean_id.is_empty() || matches!(clean_id, "LM" | "SE") {
                    continue;
                }
                let page_key: String = src_id
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();
                let page = companion_texts
                    .get(&format!("files/offline/pages/{page_key}.json"))
                    .map(|s| serde_json::from_str::<serde_json::Value>(s))
                    .transpose()
                    .map_err(|e| {
                        MetroError::InvalidInput(format!("invalid Prism page JSON: {e}"))
                    })?;

                if page
                    .as_ref()
                    .is_some_and(|p| p.get("album").and_then(|a| a.as_bool()) == Some(true))
                {
                    continue;
                }
                let song_ids = page
                    .as_ref()
                    .map(extract_prism_song_ids)
                    .unwrap_or_default();
                lib.playlists.push(ForeignPlaylist {
                    name: pl
                        .get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or(clean_id)
                        .to_owned(),
                    browse_id: Some(clean_id.to_owned()),
                    song_ids,
                    is_editable: page
                        .as_ref()
                        .and_then(|p| p.get("owned").and_then(|o| o.as_bool()))
                        == Some(true),
                    local_copy: false,
                    description: None,
                    created_at: None,
                    updated_at: None,
                    thumbnail_url: pl
                        .get("thumbnail")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned),
                });
            }
        }
    }

    if let Some(xml) = artist_prefs_xml {
        let mut favs = parse_prism_artist_preferences_xml(&xml)?;
        favs.reverse();
        favs.extend(lib.artists);
        lib.artists = favs;
    }

    Ok(lib)
}

fn safe_zip_entry_name<R: Read>(
    entry: &zip::read::ZipFile<'_, R>,
    context: &str,
) -> MetroResult<String> {
    entry
        .enclosed_name()
        .and_then(|p| p.to_str().map(|s| s.replace('\\', "/")))
        .ok_or_else(|| MetroError::InvalidInput(format!("unsafe path inside {context}")))
}

fn extract_prism_song_ids(collection: &serde_json::Value) -> Vec<String> {
    collection
        .get("songs")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|s| s.get("id").and_then(|v| v.as_str()).map(ToOwned::to_owned))
        .collect()
}

fn sidecar_path(base: &Path, suffix: &str) -> PathBuf {
    let mut os = base.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn canonical_or_parent(path: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(path) {
        return c;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
        && let Ok(c_parent) = fs::canonicalize(parent)
    {
        return c_parent.join(name);
    }
    path.to_path_buf()
}

fn protected_db_paths(db_file: &Path) -> Vec<PathBuf> {
    ["", "-wal", "-shm", "-journal"]
        .into_iter()
        .map(|s| canonical_or_parent(&sidecar_path(db_file, s)))
        .collect()
}
