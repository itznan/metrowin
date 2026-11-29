use crate::db::MetroDb;
use crate::db::library::{upsert_song_in_tx, utc_year_month};
use crate::error::{MetroError, MetroResult};
use crate::ids::VideoId;
use crate::media::SongItem;
use crate::policy::{MONTHLY_MOST_PLAYLIST_ID, WEEKLY_MOST_PLAYLIST_ID};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};

const DAY_MS: i64 = 86_400_000;
const HISTORY_PLAYLIST_TRACK_LIMIT: usize = 30;

fn storage_err(ctx: &str, err: rusqlite::Error) -> MetroError {
    MetroError::Storage(format!("{ctx}: {err}"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteHistoryEntryInput {
    pub song: SongItem,
    pub played_at_ms: i64,
    #[serde(default)]
    pub remote_date_label: Option<String>,
    #[serde(default)]
    pub remote_feedback_token: Option<String>,
    pub remote_order: i32,
    #[serde(default)]
    pub remote_account_key: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum HistorySyncOutcome {
    Skipped,
    Unchanged,
    Updated { inserted: usize, updated: usize },
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryCursor {
    pub played_at_ms: i64,
    pub id: i64,
    pub remote_order: i32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryStatGroup {
    pub song_id: VideoId,
    pub title: String,
    pub artists: String,
    pub album: Option<String>,
    pub album_id: Option<String>,
    pub thumbnail_url: Option<String>,
    pub play_count: i64,
    pub play_time_ms: i64,
    pub measured_play_count: i64,
    pub last_played_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryArtistStat {
    pub name: String,
    pub id: Option<String>,
    pub thumbnail_url: Option<String>,
    pub play_count: i64,
    pub play_time_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryAlbumStat {
    pub name: String,
    pub id: Option<String>,
    pub artists: String,
    pub thumbnail_url: Option<String>,
    pub play_count: i64,
    pub play_time_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryBucket {
    pub bucket: String,
    pub play_count: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryStatsSnapshot {
    pub total_plays: i64,
    pub total_play_time_ms: i64,
    pub songs: Vec<HistoryStatGroup>,
    pub artists: Vec<HistoryArtistStat>,
    pub albums: Vec<HistoryAlbumStat>,
    pub daily: Vec<HistoryBucket>,
    pub hourly: Vec<HistoryBucket>,
}

#[derive(Debug, Clone)]
struct ExistingSyncRow {
    id: i64,
    song_id: String,
    played_at_ms: i64,
    source: String,
    remote_feedback_token: Option<String>,
    remote_date_label: Option<String>,
    remote_account_key: Option<String>,
    remote_order: i32,
    remote_synced: bool,
}

impl MetroDb {
    /// Cursor-paginated local + synced history events (`HISTORY_CURSOR`).
    pub fn list_history_page(
        &self,
        limit: usize,
        since_ms: Option<i64>,
        until_ms: Option<i64>,
        before: Option<HistoryCursor>,
    ) -> MetroResult<Vec<crate::db::library::HistoryEventRecord>> {
        self.with_conn(|conn| {
            let lo = since_ms.unwrap_or(i64::MIN);
            let hi = until_ms.unwrap_or(i64::MAX);
            let sql = if before.is_some() {
                "SELECT e.id, e.songId, e.timestamp, e.playTime, e.playTimeKnown, e.source, h.title, h.artists
                 FROM event e
                 LEFT JOIN history_snapshot h ON h.eventId = e.id
                 WHERE e.timestamp BETWEEN ?1 AND ?2
                   AND (
                       e.timestamp < ?3
                       OR (e.timestamp = ?3 AND (e.remoteOrder < ?4 OR (e.remoteOrder = ?4 AND e.id < ?5)))
                   )
                 ORDER BY e.timestamp DESC, e.remoteOrder DESC, e.id DESC
                 LIMIT ?6"
            } else {
                "SELECT e.id, e.songId, e.timestamp, e.playTime, e.playTimeKnown, e.source, h.title, h.artists
                 FROM event e
                 LEFT JOIN history_snapshot h ON h.eventId = e.id
                 WHERE e.timestamp BETWEEN ?1 AND ?2
                 ORDER BY e.timestamp DESC, e.remoteOrder DESC, e.id DESC
                 LIMIT ?3"
            };
            let mut stmt = conn.prepare(sql).map_err(|e| storage_err("list_history_page", e))?;
            let map_row = |r: &rusqlite::Row<'_>| {
                let raw_sid: String = r.get(1)?;
                let song_id = VideoId::new(raw_sid).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        1,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?;
                Ok(crate::db::library::HistoryEventRecord {
                    id: r.get(0)?,
                    song_id,
                    timestamp: r.get(2)?,
                    play_time_ms: r.get(3)?,
                    play_time_known: r.get::<_, i64>(4)? != 0,
                    source: r.get(5)?,
                    snapshot_title: r.get(6)?,
                    snapshot_artists: r.get(7)?,
                })
            };
            let rows = if let Some(cur) = before {
                stmt.query_map(
                    params![lo, hi, cur.played_at_ms, cur.remote_order, cur.id, limit as i64],
                    map_row,
                )
                .map_err(|e| storage_err("query history cursor", e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| storage_err("collect history cursor", e))?
            } else {
                stmt.query_map(params![lo, hi, limit as i64], map_row)
                    .map_err(|e| storage_err("query history page", e))?
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|e| storage_err("collect history page", e))?
            };
            Ok(rows)
        })
    }

    /// Returns distinct non-empty remote feedback tokens for the given history event IDs.
    pub fn history_feedback_tokens(&self, ids: &[i64]) -> MetroResult<Vec<String>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.with_conn(|conn| history_tokens_on_conn(conn, ids))
    }

    /// Transactionally deletes history events and returns their unique remote feedback tokens.
    pub fn delete_history_entries(&self, ids: &[i64]) -> MetroResult<Vec<String>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.with_tx(|tx| {
            let tokens = history_tokens_on_conn(tx, ids)?;
            for chunk in ids.chunks(500) {
                let placeholders = vec!["?"; chunk.len()].join(",");
                let del_sql = format!("DELETE FROM event WHERE id IN ({placeholders})");
                tx.execute(&del_sql, rusqlite::params_from_iter(chunk.iter()))
                    .map_err(|e| storage_err("delete history entries", e))?;
            }
            Ok(tokens)
        })
    }

    /// Reconciles remote YouTube history inside one transaction (`HistoryStore.kt`).
    /// Never overwrites locally measured (`source != 'YOUTUBE'`) timestamps or playtime.
    pub fn sync_remote_youtube_history(
        &self,
        entries: &[RemoteHistoryEntryInput],
        account_key: Option<&str>,
        local_tz_offset_secs: i32,
    ) -> MetroResult<HistorySyncOutcome> {
        let now_ms = crate::fs_util::now_epoch_ms();
        self.with_tx(|tx| {
            sync_remote_history_in_tx(tx, entries, account_key, local_tz_offset_secs, now_ms)
        })
    }

    /// Computes filtered listening statistics across songs, artists, albums, daily & hourly buckets.
    pub fn history_statistics_snapshot(
        &self,
        since_ms: i64,
        until_ms: i64,
        blocked_song_ids: &HashSet<String>,
        blocked_artist_names: &HashSet<String>,
        blocked_artist_ids: &HashSet<String>,
        local_tz_offset_secs: i32,
    ) -> MetroResult<HistoryStatsSnapshot> {
        self.with_conn(|conn| {
            compute_history_stats_on_conn(
                conn,
                since_ms,
                until_ms,
                blocked_song_ids,
                blocked_artist_names,
                blocked_artist_ids,
                local_tz_offset_secs,
            )
        })
    }

    /// Updates or removes `LP_WEEKLY_MOST` and `LP_MONTHLY_MOST` top-30 built-in playlists.
    pub fn refresh_history_playlists(
        &self,
        now_ms: i64,
        enabled: bool,
        weekly_title: &str,
        monthly_title: &str,
    ) -> MetroResult<()> {
        let empty = HashSet::new();
        self.with_tx(|tx| {
            let periods = [
                (WEEKLY_MOST_PLAYLIST_ID, weekly_title, 7 * DAY_MS),
                (MONTHLY_MOST_PLAYLIST_ID, monthly_title, 30 * DAY_MS),
            ];
            if !enabled {
                for (pid, _, _) in periods {
                    tx.execute("DELETE FROM playlist WHERE id = ?1", params![pid])
                        .map_err(|e| storage_err("disable history playlist", e))?;
                }
                return Ok(());
            }

            for (pid, title, window_ms) in periods {
                let stats = compute_history_stats_on_conn(
                    tx,
                    now_ms.saturating_sub(window_ms),
                    now_ms,
                    &empty,
                    &empty,
                    &empty,
                    0,
                )?;
                let mut songs = stats.songs;
                songs.sort_by(|a, b| {
                    b.play_count
                        .cmp(&a.play_count)
                        .then_with(|| b.play_time_ms.cmp(&a.play_time_ms))
                        .then_with(|| b.last_played_at_ms.cmp(&a.last_played_at_ms))
                });
                songs.truncate(HISTORY_PLAYLIST_TRACK_LIMIT);

                if songs.is_empty() {
                    tx.execute("DELETE FROM playlist WHERE id = ?1", params![pid])
                        .map_err(|e| storage_err("delete empty history playlist", e))?;
                    continue;
                }

                let existing_thumb: Option<String> =
                    songs.iter().find_map(|s| s.thumbnail_url.clone());
                tx.execute(
                    "INSERT INTO playlist (
                        id, name, browseId, createdAt, lastUpdateTime, isEditable, bookmarkedAt,
                        remoteSongCount, thumbnailUrl, isLocal, isAutoSync
                     ) VALUES (?1, ?2, NULL, ?3, ?3, 0, ?3, ?4, ?5, 1, 0)
                     ON CONFLICT(id) DO UPDATE SET
                        name = excluded.name,
                        lastUpdateTime = excluded.lastUpdateTime,
                        remoteSongCount = excluded.remoteSongCount,
                        thumbnailUrl = COALESCE(playlist.thumbnailUrl, excluded.thumbnailUrl)",
                    params![pid, title, now_ms, songs.len() as i64, existing_thumb],
                )
                .map_err(|e| storage_err("upsert history playlist", e))?;

                tx.execute(
                    "DELETE FROM playlist_song_map WHERE playlistId = ?1",
                    params![pid],
                )
                .map_err(|e| storage_err("clear history playlist", e))?;
                for (pos, grp) in songs.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO playlist_song_map (playlistId, songId, position, setVideoId)
                         VALUES (?1, ?2, ?3, NULL)",
                        params![pid, grp.song_id.as_str(), pos as i32],
                    )
                    .map_err(|e| storage_err("insert history playlist row", e))?;
                }
            }
            Ok(())
        })
    }

    pub fn get_cached_audio(
        &self,
        song_id: &VideoId,
    ) -> MetroResult<Option<crate::db::library::CachedAudioRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT songId, title, artist, album, thumbnailUrl, filePath, mimeType, fileSize,
                        cachedAt, lastAccessedAt, cacheLocation, kind
                 FROM cached_audio WHERE songId = ?1",
                params![song_id.as_str()],
                map_cached_audio_row,
            )
            .optional()
            .map_err(|e| storage_err("get_cached_audio", e))
        })
    }

    pub fn list_cached_audio(&self) -> MetroResult<Vec<crate::db::library::CachedAudioRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT songId, title, artist, album, thumbnailUrl, filePath, mimeType, fileSize,
                            cachedAt, lastAccessedAt, cacheLocation, kind
                     FROM cached_audio ORDER BY lastAccessedAt ASC, rowid ASC",
                )
                .map_err(|e| storage_err("list_cached_audio", e))?;
            let rows = stmt
                .query_map([], map_cached_audio_row)
                .map_err(|e| storage_err("query cached_audio", e))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| storage_err("collect cached_audio", e))
        })
    }

    pub fn touch_cached_audio(&self, song_id: &VideoId, accessed_at_ms: i64) -> MetroResult<bool> {
        self.with_tx(|tx| {
            let updated = tx
                .execute(
                    "UPDATE cached_audio SET lastAccessedAt = ?1 WHERE songId = ?2",
                    params![accessed_at_ms, song_id.as_str()],
                )
                .map_err(|e| storage_err("touch_cached_audio", e))?;
            Ok(updated > 0)
        })
    }

    pub fn remove_cached_audio(
        &self,
        song_id: &VideoId,
    ) -> MetroResult<Option<crate::db::library::CachedAudioRecord>> {
        self.with_tx(|tx| {
            let existing = tx
                .query_row(
                    "SELECT songId, title, artist, album, thumbnailUrl, filePath, mimeType, fileSize,
                            cachedAt, lastAccessedAt, cacheLocation, kind
                     FROM cached_audio WHERE songId = ?1",
                    params![song_id.as_str()],
                    map_cached_audio_row,
                )
                .optional()
                .map_err(|e| storage_err("select cached_audio before delete", e))?;
            if existing.is_some() {
                tx.execute(
                    "DELETE FROM cached_audio WHERE songId = ?1",
                    params![song_id.as_str()],
                )
                .map_err(|e| storage_err("delete cached_audio", e))?;
                tx.execute(
                    "UPDATE song SET isCached = 0 WHERE id = ?1",
                    params![song_id.as_str()],
                )
                .map_err(|e| storage_err("clear song isCached", e))?;
            }
            Ok(existing)
        })
    }

    /// Evicts oldest `kind = 'CACHE'` entries until total cache size `<= max_cache_bytes`.
    /// Pinned `kind = 'DOWNLOAD'` entries are never evicted.
    pub fn evict_cached_audio_lru(
        &self,
        max_cache_bytes: i64,
    ) -> MetroResult<Vec<crate::db::library::CachedAudioRecord>> {
        let cap = max_cache_bytes.max(0);
        self.with_tx(|tx| {
            let mut stmt = tx
                .prepare(
                    "SELECT songId, title, artist, album, thumbnailUrl, filePath, mimeType, fileSize,
                            cachedAt, lastAccessedAt, cacheLocation, kind
                     FROM cached_audio
                     WHERE kind = 'CACHE'
                     ORDER BY lastAccessedAt ASC, rowid ASC",
                )
                .map_err(|e| storage_err("prepare lru eviction", e))?;
            let entries = stmt
                .query_map([], map_cached_audio_row)
                .map_err(|e| storage_err("query lru eviction", e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| storage_err("collect lru eviction", e))?;
            drop(stmt);

            let mut total: i64 = entries.iter().map(|e| e.file_size.max(0)).sum();
            let mut evicted = Vec::new();
            for entry in entries {
                if total <= cap {
                    break;
                }
                tx.execute(
                    "DELETE FROM cached_audio WHERE songId = ?1",
                    params![entry.song_id.as_str()],
                )
                .map_err(|e| storage_err("evict cached_audio row", e))?;
                tx.execute(
                    "UPDATE song SET isCached = 0 WHERE id = ?1",
                    params![entry.song_id.as_str()],
                )
                .map_err(|e| storage_err("clear song isCached on evict", e))?;
                total = (total - entry.file_size.max(0)).max(0);
                evicted.push(entry);
            }
            Ok(evicted)
        })
    }
}

fn history_tokens_on_conn(conn: &Connection, ids: &[i64]) -> MetroResult<Vec<String>> {
    let mut tokens = HashSet::new();
    for chunk in ids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(",");
        let tok_sql = format!(
            "SELECT COALESCE(h.remoteFeedbackToken, e.remoteFeedbackToken)
             FROM event e
             LEFT JOIN history_snapshot h ON h.eventId = e.id
             WHERE e.id IN ({placeholders})"
        );
        let mut tok_stmt = conn
            .prepare(&tok_sql)
            .map_err(|e| storage_err("prepare history tokens", e))?;
        let rows = tok_stmt
            .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                r.get::<_, Option<String>>(0)
            })
            .map_err(|e| storage_err("query history tokens", e))?;
        for tok in rows {
            if let Some(t) = tok
                .map_err(|e| storage_err("row history token", e))?
                .filter(|s| !s.trim().is_empty())
            {
                tokens.insert(t);
            }
        }
    }
    let mut out: Vec<String> = tokens.into_iter().collect();
    out.sort();
    Ok(out)
}

fn map_cached_audio_row(
    r: &rusqlite::Row<'_>,
) -> rusqlite::Result<crate::db::library::CachedAudioRecord> {
    let song_id = VideoId::new(r.get::<_, String>(0)?).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(crate::db::library::CachedAudioRecord {
        song_id,
        title: r.get(1)?,
        artist: r.get(2)?,
        album: r.get(3)?,
        thumbnail_url: r.get(4)?,
        file_path: r.get(5)?,
        mime_type: r.get(6)?,
        file_size: r.get(7)?,
        cached_at: r.get(8)?,
        last_accessed_at: r.get(9)?,
        cache_location: r.get(10)?,
        kind: r.get(11)?,
    })
}

fn sync_remote_history_in_tx(
    tx: &rusqlite::Transaction<'_>,
    entries: &[RemoteHistoryEntryInput],
    account_key: Option<&str>,
    local_tz_offset_secs: i32,
    now_ms: i64,
) -> MetroResult<HistorySyncOutcome> {
    let incoming_tokens: HashSet<&str> = entries
        .iter()
        .filter_map(|e| e.remote_feedback_token.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();

    let mut stmt = tx
        .prepare(
            "SELECT e.id, e.songId, e.timestamp, e.source,
                    COALESCE(h.remoteFeedbackToken, e.remoteFeedbackToken) AS tok,
                    e.remoteDateLabel, e.remoteAccountKey, e.remoteOrder, e.remoteSynced
             FROM event e
             LEFT JOIN history_snapshot h ON h.eventId = e.id
             ORDER BY e.timestamp DESC, e.remoteOrder DESC, e.id DESC",
        )
        .map_err(|e| storage_err("load history index", e))?;
    let existing_rows = stmt
        .query_map([], |r| {
            Ok(ExistingSyncRow {
                id: r.get(0)?,
                song_id: r.get(1)?,
                played_at_ms: r.get(2)?,
                source: r.get(3)?,
                remote_feedback_token: r.get(4)?,
                remote_date_label: r.get(5)?,
                remote_account_key: r.get(6)?,
                remote_order: r.get(7)?,
                remote_synced: r.get::<_, i64>(8)? != 0,
            })
        })
        .map_err(|e| storage_err("query history index", e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| storage_err("collect history index", e))?;
    drop(stmt);

    let mut token_map: HashMap<String, usize> = HashMap::new();
    let mut day_buckets: HashMap<(String, i64), Vec<usize>> = HashMap::new();
    let mut reserved_ids = HashSet::new();
    for (idx, row) in existing_rows.iter().enumerate() {
        if let Some(tok) = row
            .remote_feedback_token
            .as_deref()
            .filter(|s| !s.is_empty())
        {
            token_map.entry(tok.to_owned()).or_insert(idx);
            if incoming_tokens.contains(tok) {
                reserved_ids.insert(row.id);
            }
        }
        let account_compatible = account_key.is_none()
            || row.source != "YOUTUBE"
            || row.remote_account_key.is_none()
            || row.remote_account_key.as_deref() == account_key;
        if row.source == "YOUTUBE" && account_compatible {
            let day = local_epoch_day(row.played_at_ms, local_tz_offset_secs);
            day_buckets
                .entry((row.song_id.clone(), day))
                .or_default()
                .push(idx);
        }
    }

    let mut matched_ids = HashSet::new();
    let mut inserted = 0usize;
    let mut updated = 0usize;

    for entry in entries {
        if entry.played_at_ms <= 0 {
            continue;
        }
        let token = entry
            .remote_feedback_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let exact_idx = token.as_deref().and_then(|t| token_map.get(t)).copied();
        let day = local_epoch_day(entry.played_at_ms, local_tz_offset_secs);
        let bucket_idx = exact_idx.or_else(|| {
            day_buckets
                .get(&(entry.song.id.as_str().to_owned(), day))
                .and_then(|indices| {
                    indices
                        .iter()
                        .copied()
                        .filter(|&i| {
                            let row = &existing_rows[i];
                            !matched_ids.contains(&row.id) && !reserved_ids.contains(&row.id)
                        })
                        .find(|&i| existing_rows[i].remote_order == entry.remote_order)
                        .or_else(|| {
                            indices.iter().copied().find(|&i| {
                                let row = &existing_rows[i];
                                !matched_ids.contains(&row.id) && !reserved_ids.contains(&row.id)
                            })
                        })
                })
        });

        if let Some(idx) = bucket_idx {
            let cur = &existing_rows[idx];
            matched_ids.insert(cur.id);
            // Provenance conflict rule: NEVER overwrite local measured plays or timestamps!
            if cur.source != "YOUTUBE" {
                continue;
            }
            let refreshed_token = token.clone().or_else(|| cur.remote_feedback_token.clone());
            if let Some(ref new_tok) = token
                && cur.remote_feedback_token.as_deref() != Some(new_tok.as_str())
                && token_exists_for_other_event(tx, new_tok, cur.id)?
            {
                continue;
            }
            let effective_account = entry.remote_account_key.as_deref().or(account_key);
            if cur.played_at_ms == entry.played_at_ms
                && cur.remote_date_label == entry.remote_date_label
                && cur.remote_order == entry.remote_order
                && cur.remote_synced
                && cur.remote_account_key.as_deref() == effective_account
                && cur.remote_feedback_token == refreshed_token
            {
                continue;
            }
            tx.execute(
                "UPDATE event
                 SET timestamp = ?1, remoteDateLabel = ?2, remoteOrder = ?3, remoteAccountKey = ?4,
                     remoteSynced = 1, remoteFeedbackToken = ?5
                 WHERE id = ?6",
                params![
                    entry.played_at_ms,
                    entry.remote_date_label.as_deref(),
                    entry.remote_order,
                    effective_account,
                    refreshed_token.as_deref(),
                    cur.id,
                ],
            )
            .map_err(|e| storage_err("update remote youtube event", e))?;
            tx.execute(
                "UPDATE history_snapshot SET remoteFeedbackToken = ?1 WHERE eventId = ?2",
                params![refreshed_token.as_deref(), cur.id],
            )
            .map_err(|e| storage_err("update snapshot token", e))?;
            updated += 1;
            continue;
        }

        if let Some(ref tok) = token
            && token_exists_for_other_event(tx, tok, -1)?
        {
            continue;
        }

        upsert_song_in_tx(tx, &entry.song, now_ms)?;
        let effective_account = entry.remote_account_key.as_deref().or(account_key);
        tx.execute(
            "INSERT INTO event (
                songId, timestamp, playTime, playTimeKnown, source, remoteFeedbackToken,
                remoteSynced, remoteDateLabel, remoteAccountKey, remoteOrder
             ) VALUES (?1, ?2, 0, 0, 'YOUTUBE', ?3, 1, ?4, ?5, ?6)",
            params![
                entry.song.id.as_str(),
                entry.played_at_ms,
                token.as_deref(),
                entry.remote_date_label.as_deref(),
                effective_account,
                entry.remote_order,
            ],
        )
        .map_err(|e| storage_err("insert remote youtube event", e))?;
        let event_id = tx.last_insert_rowid();
        let artists_display = entry
            .song
            .artists
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let artist_names_json = serde_json::to_string(
            &entry
                .song
                .artists
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>(),
        )
        .map_err(|e| MetroError::Decode(e.to_string()))?;
        tx.execute(
            "INSERT INTO history_snapshot (
                eventId, title, artists, album, duration, thumbnailUrl, remoteFeedbackToken, artistNamesJson, albumId
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                event_id,
                &entry.song.title,
                artists_display,
                entry.song.album.as_ref().map(|a| a.name.as_str()),
                entry.song.duration_secs,
                entry.song.thumbnail.as_deref(),
                token.as_deref(),
                artist_names_json,
                entry
                    .song
                    .album
                    .as_ref()
                    .and_then(|a| a.id.as_ref())
                    .map(|id| id.as_str()),
            ],
        )
        .map_err(|e| storage_err("insert remote history snapshot", e))?;
        let (year, month) = utc_year_month(entry.played_at_ms);
        tx.execute(
            "INSERT INTO playCount (song, year, month, count) VALUES (?1, ?2, ?3, 1)
             ON CONFLICT(song, year, month) DO UPDATE SET count = count + 1",
            params![entry.song.id.as_str(), year, month],
        )
        .map_err(|e| storage_err("upsert remote playCount", e))?;
        matched_ids.insert(event_id);
        inserted += 1;
    }

    if inserted == 0 && updated == 0 {
        Ok(HistorySyncOutcome::Unchanged)
    } else {
        Ok(HistorySyncOutcome::Updated { inserted, updated })
    }
}

fn token_exists_for_other_event(
    tx: &Connection,
    token: &str,
    self_event_id: i64,
) -> MetroResult<bool> {
    let exists: bool = tx
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM event WHERE remoteFeedbackToken = ?1 AND id != ?2
                UNION ALL
                SELECT 1 FROM history_snapshot WHERE remoteFeedbackToken = ?1 AND eventId != ?2
             )",
            params![token, self_event_id],
            |r| r.get(0),
        )
        .map_err(|e| storage_err("check feedback token conflict", e))?;
    Ok(exists)
}

#[derive(Debug)]
struct RawEventRow {
    song_id: String,
    timestamp_ms: i64,
    play_time_ms: i64,
    play_time_known: bool,
    source: String,
    remote_date_label: Option<String>,
    title: String,
    artists_display: String,
    artist_names_json: Option<String>,
    album: Option<String>,
    album_id: Option<String>,
    thumbnail_url: Option<String>,
}

fn compute_history_stats_on_conn(
    conn: &Connection,
    since_ms: i64,
    until_ms: i64,
    blocked_song_ids: &HashSet<String>,
    blocked_artist_names: &HashSet<String>,
    blocked_artist_ids: &HashSet<String>,
    local_tz_offset_secs: i32,
) -> MetroResult<HistoryStatsSnapshot> {
    let mut artist_stmt = conn
        .prepare(
            "SELECT m.songId, a.id, a.name, a.thumbnailUrl
             FROM song_artist_map m
             JOIN artist a ON a.id = m.artistId
             ORDER BY m.position ASC",
        )
        .map_err(|e| storage_err("prepare stats artist map", e))?;
    let mut song_artists: HashMap<String, Vec<(String, String, Option<String>)>> = HashMap::new();
    let artist_rows = artist_stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|e| storage_err("query stats artist map", e))?;
    for row in artist_rows {
        let (sid, aid, name, thumb) = row.map_err(|e| storage_err("row stats artist map", e))?;
        song_artists
            .entry(sid)
            .or_default()
            .push((aid, name, thumb));
    }
    drop(artist_stmt);

    let blocked_names_lower: HashSet<String> = blocked_artist_names
        .iter()
        .map(|n| n.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let mut stmt = conn
        .prepare(
            "SELECT e.songId, e.timestamp, e.playTime, e.playTimeKnown, e.source, e.remoteDateLabel,
                    COALESCE(h.title, s.title),
                    COALESCE(h.artists, ''),
                    h.artistNamesJson,
                    CASE WHEN h.eventId IS NOT NULL THEN h.album ELSE s.albumName END,
                    CASE WHEN h.eventId IS NOT NULL THEN h.albumId ELSE s.albumId END,
                    CASE WHEN h.eventId IS NOT NULL THEN h.thumbnailUrl ELSE s.thumbnailUrl END
             FROM event e
             JOIN song s ON s.id = e.songId
             LEFT JOIN history_snapshot h ON h.eventId = e.id
             WHERE e.timestamp BETWEEN ?1 AND ?2",
        )
        .map_err(|e| storage_err("prepare history stats query", e))?;
    let events = stmt
        .query_map(params![since_ms, until_ms], |r| {
            Ok(RawEventRow {
                song_id: r.get(0)?,
                timestamp_ms: r.get(1)?,
                play_time_ms: r.get(2)?,
                play_time_known: r.get::<_, i64>(3)? != 0,
                source: r.get(4)?,
                remote_date_label: r.get(5)?,
                title: r.get(6)?,
                artists_display: r.get(7)?,
                artist_names_json: r.get(8)?,
                album: r.get(9)?,
                album_id: r.get(10)?,
                thumbnail_url: r.get(11)?,
            })
        })
        .map_err(|e| storage_err("query history stats", e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| storage_err("collect history stats", e))?;

    let mut total_plays = 0i64;
    let mut total_play_time_ms = 0i64;
    let mut by_song: HashMap<String, HistoryStatGroup> = HashMap::new();
    let mut by_artist: HashMap<String, HistoryArtistStat> = HashMap::new();
    let mut by_album: HashMap<String, HistoryAlbumStat> = HashMap::new();
    let mut daily_map: BTreeMap<String, i64> = BTreeMap::new();
    let mut hourly_map: BTreeMap<String, i64> = BTreeMap::new();

    for ev in events {
        if blocked_song_ids.contains(&ev.song_id) {
            continue;
        }
        let catalog_credits = song_artists.get(&ev.song_id);
        let parsed_names: Vec<String> = ev
            .artist_names_json
            .as_deref()
            .and_then(|j| serde_json::from_str::<Vec<String>>(j).ok())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| {
                if !ev.artists_display.trim().is_empty() {
                    vec![ev.artists_display.clone()]
                } else if let Some(cats) = catalog_credits {
                    cats.iter().map(|(_, n, _)| n.clone()).collect()
                } else {
                    Vec::new()
                }
            });

        let artist_is_blocked = parsed_names
            .iter()
            .any(|n| blocked_names_lower.contains(&n.trim().to_ascii_lowercase()))
            || catalog_credits.is_some_and(|cats| {
                cats.iter().any(|(id, name, _)| {
                    blocked_artist_ids.contains(id)
                        || blocked_names_lower.contains(&name.trim().to_ascii_lowercase())
                })
            });
        if artist_is_blocked {
            continue;
        }

        let artists_joined = if !ev.artists_display.trim().is_empty() {
            ev.artists_display.clone()
        } else {
            parsed_names.join(", ")
        };
        let measured_ms = if ev.play_time_known && ev.play_time_ms > 0 {
            ev.play_time_ms
        } else {
            0
        };
        total_plays += 1;
        total_play_time_ms += measured_ms;

        if let Ok(vid) = VideoId::new(ev.song_id.clone()) {
            let entry = by_song
                .entry(ev.song_id.clone())
                .or_insert_with(|| HistoryStatGroup {
                    song_id: vid,
                    title: ev.title.clone(),
                    artists: artists_joined.clone(),
                    album: ev.album.clone(),
                    album_id: ev.album_id.clone(),
                    thumbnail_url: ev.thumbnail_url.clone(),
                    play_count: 0,
                    play_time_ms: 0,
                    measured_play_count: 0,
                    last_played_at_ms: ev.timestamp_ms,
                });
            entry.play_count += 1;
            entry.play_time_ms += measured_ms;
            if measured_ms > 0 {
                entry.measured_play_count += 1;
            }
            if ev.timestamp_ms > entry.last_played_at_ms {
                entry.last_played_at_ms = ev.timestamp_ms;
                entry.title = ev.title.clone();
                entry.artists = artists_joined.clone();
                if ev.thumbnail_url.is_some() {
                    entry.thumbnail_url = ev.thumbnail_url.clone();
                }
            }
        }

        for name in &parsed_names {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                continue;
            }
            let matched = catalog_credits.and_then(|c| c.iter().find(|(_, n, _)| n == trimmed));
            let key = matched
                .and_then(|(id, _, _)| {
                    (!id.starts_with("LA:") && !id.starts_with("LH:") && id != "unknown")
                        .then(|| id.clone())
                })
                .unwrap_or_else(|| format!("name:{}", trimmed.to_ascii_lowercase()));
            let art = by_artist.entry(key).or_insert_with(|| HistoryArtistStat {
                name: trimmed.to_owned(),
                id: matched.and_then(|(id, _, _)| {
                    (!id.starts_with("LA:") && !id.starts_with("LH:") && id != "unknown")
                        .then(|| id.clone())
                }),
                thumbnail_url: matched
                    .and_then(|(_, _, t)| t.clone())
                    .or_else(|| ev.thumbnail_url.clone()),
                play_count: 0,
                play_time_ms: 0,
            });
            art.play_count += 1;
            art.play_time_ms += measured_ms;
        }

        if let Some(ref album_name) = ev.album
            && !album_name.trim().is_empty()
        {
            let album_key = ev
                .album_id
                .clone()
                .unwrap_or_else(|| format!("title:{}:{}", album_name, artists_joined));
            let alb = by_album
                .entry(album_key)
                .or_insert_with(|| HistoryAlbumStat {
                    name: album_name.clone(),
                    id: ev.album_id.clone(),
                    artists: artists_joined.clone(),
                    thumbnail_url: ev.thumbnail_url.clone(),
                    play_count: 0,
                    play_time_ms: 0,
                });
            alb.play_count += 1;
            alb.play_time_ms += measured_ms;
        }

        let (day_key, hour_key) = format_local_day_hour(ev.timestamp_ms, local_tz_offset_secs);
        *daily_map.entry(day_key).or_insert(0) += 1;
        // Date buckets and remote date-label imports without measured playtime do not establish an hour (`HistoryStats.kt`).
        if ev.remote_date_label.is_none() && (ev.source != "YOUTUBE" || ev.play_time_known) {
            *hourly_map.entry(hour_key).or_insert(0) += 1;
        }
    }

    let mut songs: Vec<HistoryStatGroup> = by_song.into_values().collect();
    songs.sort_by(|a, b| {
        b.play_count
            .cmp(&a.play_count)
            .then_with(|| b.last_played_at_ms.cmp(&a.last_played_at_ms))
    });
    let mut artists: Vec<HistoryArtistStat> = by_artist.into_values().collect();
    artists.sort_by_key(|a| std::cmp::Reverse(a.play_count));
    let mut albums: Vec<HistoryAlbumStat> = by_album.into_values().collect();
    albums.sort_by_key(|a| std::cmp::Reverse(a.play_count));

    let daily = daily_map
        .into_iter()
        .map(|(bucket, play_count)| HistoryBucket { bucket, play_count })
        .collect();
    let hourly = hourly_map
        .into_iter()
        .map(|(bucket, play_count)| HistoryBucket { bucket, play_count })
        .collect();

    Ok(HistoryStatsSnapshot {
        total_plays,
        total_play_time_ms,
        songs,
        artists,
        albums,
        daily,
        hourly,
    })
}

fn local_epoch_day(epoch_ms: i64, local_tz_offset_secs: i32) -> i64 {
    let local_ms = epoch_ms.saturating_add(i64::from(local_tz_offset_secs) * 1_000);
    local_ms.div_euclid(DAY_MS)
}

fn format_local_day_hour(epoch_ms: i64, local_tz_offset_secs: i32) -> (String, String) {
    let local_ms = epoch_ms.saturating_add(i64::from(local_tz_offset_secs) * 1_000);
    let secs_in_day = local_ms.div_euclid(1_000).rem_euclid(86_400);
    let hour = secs_in_day / 3_600;
    let (year, month, day) = civil_from_days(local_ms.div_euclid(DAY_MS));
    (
        format!("{year:04}-{month:02}-{day:02}"),
        format!("{hour:02}"),
    )
}

/// Howard Hinnant's civil-from-days conversion matching SQLite `unixepoch` calendar dates.
fn civil_from_days(days_since_epoch: i64) -> (i64, i64, i64) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}
