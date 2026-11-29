use crate::db::MetroDb;
use crate::error::{MetroError, MetroResult};
use crate::fs_util::now_epoch_ms;
use crate::ids::{
    BrowseId, ChannelId, LocalDbKey, PlaylistId, PlaylistOccurrenceId, VideoId, parse_youtube_url,
};
use crate::media::{
    AlbumItem, AlbumPage, AlbumTiny, ArtistItem, ArtistTiny, MediaItem, MetadataOverrides,
    PlaybackResume, PlaylistItem, PlaylistOccurrence, SongItem,
};
use crate::policy::speed_dial_item_id;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

pub const MAX_SPEED_DIAL_ITEMS: usize = 24;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedAudioRecord {
    pub song_id: VideoId,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub thumbnail_url: Option<String>,
    pub file_path: String,
    pub mime_type: Option<String>,
    pub file_size: i64,
    pub cached_at: i64,
    pub last_accessed_at: i64,
    pub cache_location: String,
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LyricsRecord {
    pub id: String,
    pub lyrics: String,
    pub provider: String,
    pub translated_lyrics: String,
    pub translation_language: String,
    pub translation_mode: String,
    pub translation_source_hash: String,
    pub translation_config_key: String,
    pub translation_not_needed: bool,
    pub offset_ms: i32,
    pub is_user_selected: bool,
    pub is_legacy_protected: bool,
    pub user_lyrics: Option<String>,
    pub user_lyrics_draft: Option<String>,
    pub stashed_user_lyrics: Option<String>,
    pub stashed_user_lyrics_draft: Option<String>,
    pub miss_lookup_key: Option<String>,
    pub miss_expires_at: Option<i64>,
}

impl LyricsRecord {
    pub fn blank(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            lyrics: String::new(),
            provider: "Unknown".to_owned(),
            translated_lyrics: String::new(),
            translation_language: String::new(),
            translation_mode: String::new(),
            translation_source_hash: String::new(),
            translation_config_key: String::new(),
            translation_not_needed: false,
            offset_ms: 0,
            is_user_selected: false,
            is_legacy_protected: false,
            user_lyrics: None,
            user_lyrics_draft: None,
            stashed_user_lyrics: None,
            stashed_user_lyrics_draft: None,
            miss_lookup_key: None,
            miss_expires_at: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingScrobbleRecord {
    pub id: String,
    pub provider: String,
    pub account: String,
    pub track: String,
    pub artist: String,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub duration: Option<i64>,
    pub timestamp: i64,
    pub attempt_count: i32,
    pub next_attempt_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeedDialRecord {
    pub id: String,
    pub secondary_id: Option<String>,
    pub title: String,
    pub subtitle: Option<String>,
    pub subtitle_ids: Option<String>,
    pub thumbnail_url: Option<String>,
    pub kind: String,
    pub explicit: bool,
    pub index: i32,
    pub create_date: i64,
    pub album_id: Option<String>,
    pub album_name: Option<String>,
    pub music_video_type: Option<String>,
    pub explicitness: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEventRecord {
    pub id: i64,
    pub song_id: VideoId,
    pub timestamp: i64,
    pub play_time_ms: i64,
    pub play_time_known: bool,
    pub source: String,
    pub snapshot_title: Option<String>,
    pub snapshot_artists: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SongTotals {
    pub play_count: i64,
    pub play_time_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryPlayInput {
    pub song: SongItem,
    pub played_at_ms: i64,
    pub play_time_ms: i64,
    pub play_time_known: bool,
    pub source: String,
    pub remote_feedback_token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecognitionHistoryRecord {
    pub id: i64,
    pub track_id: String,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub cover_art_url: Option<String>,
    pub cover_art_hq_url: Option<String>,
    pub genre: Option<String>,
    pub release_date: Option<String>,
    pub label: Option<String>,
    pub shazam_url: Option<String>,
    pub apple_music_url: Option<String>,
    pub spotify_url: Option<String>,
    pub isrc: Option<String>,
    pub youtube_video_id: Option<String>,
    pub recognized_at_ms: i64,
    pub liked: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportTrackMatchRecord {
    pub playlist_id: PlaylistId,
    pub provider: String,
    pub track_key: String,
    pub song_id: VideoId,
}

fn storage_err(ctx: &str, err: rusqlite::Error) -> MetroError {
    MetroError::Storage(format!("{ctx}: {err}"))
}

impl MetroDb {
    /// Upserts a song and its artist relations while preserving existing local user fields
    /// (`liked`, `likedDate`, `inLibrary`, `totalPlayTime`, `customTitle`, `customArtist`, `playbackPosition`).
    pub fn upsert_song(&self, song: &SongItem) -> MetroResult<()> {
        let now = now_epoch_ms();
        self.with_tx(|tx| upsert_song_in_tx(tx, song, now))
    }

    pub fn get_song(&self, id: &VideoId) -> MetroResult<Option<SongItem>> {
        self.with_conn(|conn| get_song_on_conn(conn, id))
    }

    pub fn update_song_custom_metadata(
        &self,
        id: &VideoId,
        custom_title: Option<&str>,
        custom_artist: Option<&str>,
    ) -> MetroResult<bool> {
        let now = now_epoch_ms();
        self.with_tx(|tx| {
            let changed = tx
                .execute(
                    "UPDATE song SET customTitle = ?1, customArtist = ?2, dateModified = ?3 WHERE id = ?4",
                    params![custom_title, custom_artist, now, id.as_str()],
                )
                .map_err(|e| storage_err("update custom metadata", e))?;
            Ok(changed > 0)
        })
    }

    pub fn set_song_liked(&self, id: &VideoId, liked: bool) -> MetroResult<bool> {
        let liked_at = liked.then(now_epoch_ms);
        self.with_tx(|tx| {
            let changed = tx
                .execute(
                    "UPDATE song SET liked = ?1, likedDate = COALESCE(?2, likedDate) WHERE id = ?3",
                    params![i64::from(liked), liked_at, id.as_str()],
                )
                .map_err(|e| storage_err("set_song_liked", e))?;
            Ok(changed > 0)
        })
    }

    pub fn set_song_in_library(&self, id: &VideoId, in_library: bool) -> MetroResult<bool> {
        let ts = in_library.then(now_epoch_ms);
        self.with_tx(|tx| {
            let changed = tx
                .execute(
                    "UPDATE song SET inLibrary = ?1 WHERE id = ?2",
                    params![ts, id.as_str()],
                )
                .map_err(|e| storage_err("set_song_in_library", e))?;
            Ok(changed > 0)
        })
    }

    pub fn create_local_playlist(
        &self,
        id: &PlaylistId,
        name: &str,
        description: Option<&str>,
    ) -> MetroResult<()> {
        let now = now_epoch_ms();
        self.with_tx(|tx| {
            tx.execute(
                "INSERT INTO playlist (id, name, browseId, createdAt, lastUpdateTime, isEditable, bookmarkedAt, isLocal, description)
                 VALUES (?1, ?2, NULL, ?3, ?3, 1, ?3, 1, ?4)
                 ON CONFLICT(id) DO UPDATE SET name = excluded.name, lastUpdateTime = excluded.lastUpdateTime, description = COALESCE(excluded.description, playlist.description)",
                params![id.as_str(), name, now, description],
            )
            .map_err(|e| storage_err("create_local_playlist", e))?;
            Ok(())
        })
    }

    /// Appends songs to a playlist preserving repeated occurrences of identical `VideoId`s.
    pub fn append_playlist_songs(
        &self,
        playlist_id: &PlaylistId,
        songs: &[(SongItem, Option<PlaylistOccurrenceId>)],
    ) -> MetroResult<Vec<LocalDbKey>> {
        let now = now_epoch_ms();
        self.with_tx(|tx| {
            let exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM playlist WHERE id = ?1)",
                    params![playlist_id.as_str()],
                    |r| r.get(0),
                )
                .map_err(|e| storage_err("check playlist exists", e))?;
            if !exists {
                return Err(MetroError::InvalidInput(format!(
                    "playlist {playlist_id} does not exist"
                )));
            }

            let next_pos: i32 = tx
                .query_row(
                    "SELECT COALESCE(MAX(position) + 1, 0) FROM playlist_song_map WHERE playlistId = ?1",
                    params![playlist_id.as_str()],
                    |r| r.get(0),
                )
                .map_err(|e| storage_err("next playlist position", e))?;

            let mut inserted_keys = Vec::with_capacity(songs.len());
            for (offset, (song, set_video_id)) in songs.iter().enumerate() {
                upsert_song_in_tx(tx, song, now)?;
                let pos = next_pos + offset as i32;
                tx.execute(
                    "INSERT INTO playlist_song_map (playlistId, songId, position, setVideoId) VALUES (?1, ?2, ?3, ?4)",
                    params![
                        playlist_id.as_str(),
                        song.id.as_str(),
                        pos,
                        set_video_id.as_ref().map(PlaylistOccurrenceId::as_str),
                    ],
                )
                .map_err(|e| storage_err("insert playlist_song_map", e))?;
                let row_id = tx.last_insert_rowid();
                inserted_keys.push(LocalDbKey::new(row_id)?);
            }

            tx.execute(
                "UPDATE playlist SET lastUpdateTime = ?1 WHERE id = ?2",
                params![now, playlist_id.as_str()],
            )
            .map_err(|e| storage_err("touch playlist", e))?;
            Ok(inserted_keys)
        })
    }

    pub fn list_playlist_songs(&self, playlist_id: &PlaylistId) -> MetroResult<Vec<SongItem>> {
        self.with_conn(|conn| list_playlist_songs_on_conn(conn, playlist_id))
    }

    /// Removes a single occurrence by `playlist_song_map.id` and re-compacts positions cleanly.
    pub fn remove_playlist_occurrence(
        &self,
        playlist_id: &PlaylistId,
        mapping_id: LocalDbKey,
    ) -> MetroResult<bool> {
        let now = now_epoch_ms();
        self.with_tx(|tx| {
            let deleted = tx
                .execute(
                    "DELETE FROM playlist_song_map WHERE id = ?1 AND playlistId = ?2",
                    params![mapping_id.get(), playlist_id.as_str()],
                )
                .map_err(|e| storage_err("delete playlist occurrence", e))?;
            if deleted == 0 {
                return Ok(false);
            }
            recompact_playlist_positions(tx, playlist_id)?;
            tx.execute(
                "UPDATE playlist SET lastUpdateTime = ?1 WHERE id = ?2",
                params![now, playlist_id.as_str()],
            )
            .map_err(|e| storage_err("touch playlist on delete", e))?;
            Ok(true)
        })
    }

    pub fn list_bookmarked_playlists(&self) -> MetroResult<Vec<PlaylistItem>> {
        self.with_conn(list_bookmarked_playlists_on_conn)
    }

    /// Transactionally logs a play event, immutable history snapshot, song total playtime, and monthly playCount.
    pub fn record_play(&self, input: &HistoryPlayInput) -> MetroResult<i64> {
        let now = now_epoch_ms();
        self.with_tx(|tx| {
            upsert_song_in_tx(tx, &input.song, now)?;
            tx.execute(
                "INSERT INTO event (songId, timestamp, playTime, playTimeKnown, source, remoteFeedbackToken)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    input.song.id.as_str(),
                    input.played_at_ms,
                    input.play_time_ms,
                    i64::from(input.play_time_known),
                    &input.source,
                    input.remote_feedback_token,
                ],
            )
            .map_err(|e| storage_err("insert event", e))?;
            let event_id = tx.last_insert_rowid();

            let artists_display = input
                .song
                .artists
                .iter()
                .map(|a| a.name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let artist_names_json = serde_json::to_string(
                &input
                    .song
                    .artists
                    .iter()
                    .map(|a| a.name.as_str())
                    .collect::<Vec<_>>(),
            )
            .map_err(|e| MetroError::Decode(e.to_string()))?;

            tx.execute(
                "INSERT INTO history_snapshot (eventId, title, artists, album, duration, thumbnailUrl, remoteFeedbackToken, artistNamesJson, albumId)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    event_id,
                    &input.song.title,
                    artists_display,
                    input.song.album.as_ref().map(|a| a.name.as_str()),
                    input.song.duration_secs,
                    input.song.thumbnail.as_deref(),
                    input.remote_feedback_token.as_deref(),
                    artist_names_json,
                    input
                        .song
                        .album
                        .as_ref()
                        .and_then(|a| a.id.as_ref())
                        .map(BrowseId::as_str),
                ],
            )
            .map_err(|e| storage_err("insert history_snapshot", e))?;

            if input.play_time_known && input.play_time_ms > 0 {
                tx.execute(
                    "UPDATE song SET totalPlayTime = totalPlayTime + ?1 WHERE id = ?2",
                    params![input.play_time_ms, input.song.id.as_str()],
                )
                .map_err(|e| storage_err("update song totalPlayTime", e))?;
            }

            let (year, month) = utc_year_month(input.played_at_ms);
            tx.execute(
                "INSERT INTO playCount (song, year, month, count) VALUES (?1, ?2, ?3, 1)
                 ON CONFLICT(song, year, month) DO UPDATE SET count = count + 1",
                params![input.song.id.as_str(), year, month],
            )
            .map_err(|e| storage_err("upsert playCount", e))?;

            Ok(event_id)
        })
    }

    pub fn song_listening_totals(&self, song_id: &VideoId) -> MetroResult<SongTotals> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(CASE WHEN playTimeKnown THEN playTime ELSE 0 END), 0)
                 FROM event WHERE songId = ?1",
                params![song_id.as_str()],
                |r| {
                    Ok(SongTotals {
                        play_count: r.get(0)?,
                        play_time_ms: r.get(1)?,
                    })
                },
            )
            .map_err(|e| storage_err("song_listening_totals", e))
        })
    }

    pub fn recent_history(&self, limit: usize) -> MetroResult<Vec<HistoryEventRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT e.id, e.songId, e.timestamp, e.playTime, e.playTimeKnown, e.source, h.title, h.artists
                     FROM event e
                     LEFT JOIN history_snapshot h ON h.eventId = e.id
                     ORDER BY e.timestamp DESC, e.remoteOrder DESC, e.id DESC
                     LIMIT ?1",
                )
                .map_err(|e| storage_err("recent_history", e))?;
            let rows = stmt
                .query_map(params![limit as i64], |r| {
                    Ok(HistoryEventRecord {
                        id: r.get(0)?,
                        song_id: VideoId::new(r.get::<_, String>(1)?).map_err(|e| {
                            rusqlite::Error::FromSqlConversionFailure(
                                1,
                                rusqlite::types::Type::Text,
                                Box::new(e),
                            )
                        })?,
                        timestamp: r.get(2)?,
                        play_time_ms: r.get(3)?,
                        play_time_known: r.get::<_, i64>(4)? != 0,
                        source: r.get(5)?,
                        snapshot_title: r.get(6)?,
                        snapshot_artists: r.get(7)?,
                    })
                })
                .map_err(|e| storage_err("query recent_history", e))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| storage_err("collect recent_history", e))
        })
    }

    /// Caches provider lyrics without overwriting user-authored/selected or legacy-protected rows.
    pub fn cache_lyrics_if_unchanged(
        &self,
        incoming: &LyricsRecord,
        expected_lyrics: Option<&str>,
        allow_legacy_overwrite: bool,
    ) -> MetroResult<LyricsRecord> {
        self.with_tx(|tx| {
            let current = get_lyrics_on_conn(tx, &incoming.id)?;
            if let Some(ref cur) = current {
                if cur.is_legacy_protected
                    && !allow_legacy_overwrite
                    && (incoming.lyrics != cur.lyrics || incoming.provider != cur.provider)
                {
                    return Ok(cur.clone());
                }
                if cur.is_user_selected
                    && (incoming.lyrics != cur.lyrics || incoming.provider != cur.provider)
                {
                    return Ok(cur.clone());
                }
                if let Some(exp) = expected_lyrics
                    && cur.lyrics != exp
                {
                    return Ok(cur.clone());
                }
            }

            let merged = LyricsRecord {
                offset_ms: current
                    .as_ref()
                    .map(|c| c.offset_ms)
                    .unwrap_or(incoming.offset_ms),
                is_user_selected: incoming.is_user_selected
                    || current.as_ref().is_some_and(|c| c.is_user_selected),
                is_legacy_protected: incoming.is_legacy_protected
                    || current
                        .as_ref()
                        .is_some_and(|c| c.is_legacy_protected && !allow_legacy_overwrite),
                user_lyrics: incoming
                    .user_lyrics
                    .clone()
                    .or_else(|| current.as_ref().and_then(|c| c.user_lyrics.clone())),
                user_lyrics_draft: incoming
                    .user_lyrics_draft
                    .clone()
                    .or_else(|| current.as_ref().and_then(|c| c.user_lyrics_draft.clone())),
                stashed_user_lyrics: incoming
                    .stashed_user_lyrics
                    .clone()
                    .or_else(|| current.as_ref().and_then(|c| c.stashed_user_lyrics.clone())),
                stashed_user_lyrics_draft: incoming.stashed_user_lyrics_draft.clone().or_else(
                    || {
                        current
                            .as_ref()
                            .and_then(|c| c.stashed_user_lyrics_draft.clone())
                    },
                ),
                ..incoming.clone()
            };

            tx.execute(
                "INSERT INTO lyrics (
                    id, lyrics, provider, translatedLyrics, translationLanguage, translationMode,
                    translationSourceHash, translationConfigKey, translationNotNeeded, offsetMs,
                    isUserSelected, isLegacyProtected, userLyrics, userLyricsDraft,
                    stashedUserLyrics, stashedUserLyricsDraft, missLookupKey, missExpiresAt
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)
                 ON CONFLICT(id) DO UPDATE SET
                    lyrics = excluded.lyrics,
                    provider = excluded.provider,
                    translatedLyrics = excluded.translatedLyrics,
                    translationLanguage = excluded.translationLanguage,
                    translationMode = excluded.translationMode,
                    translationSourceHash = excluded.translationSourceHash,
                    translationConfigKey = excluded.translationConfigKey,
                    translationNotNeeded = excluded.translationNotNeeded,
                    offsetMs = excluded.offsetMs,
                    isUserSelected = excluded.isUserSelected,
                    isLegacyProtected = excluded.isLegacyProtected,
                    userLyrics = excluded.userLyrics,
                    userLyricsDraft = excluded.userLyricsDraft,
                    stashedUserLyrics = excluded.stashedUserLyrics,
                    stashedUserLyricsDraft = excluded.stashedUserLyricsDraft,
                    missLookupKey = excluded.missLookupKey,
                    missExpiresAt = excluded.missExpiresAt",
                params![
                    merged.id,
                    merged.lyrics,
                    merged.provider,
                    merged.translated_lyrics,
                    merged.translation_language,
                    merged.translation_mode,
                    merged.translation_source_hash,
                    merged.translation_config_key,
                    i64::from(merged.translation_not_needed),
                    merged.offset_ms,
                    i64::from(merged.is_user_selected),
                    i64::from(merged.is_legacy_protected),
                    merged.user_lyrics,
                    merged.user_lyrics_draft,
                    merged.stashed_user_lyrics,
                    merged.stashed_user_lyrics_draft,
                    merged.miss_lookup_key,
                    merged.miss_expires_at,
                ],
            )
            .map_err(|e| storage_err("upsert lyrics", e))?;
            Ok(merged)
        })
    }

    pub fn upsert_pending_scrobble(&self, row: &PendingScrobbleRecord) -> MetroResult<()> {
        self.with_tx(|tx| {
            tx.execute(
                "INSERT INTO pending_scrobble (id, provider, account, track, artist, album, albumArtist, duration, timestamp, attemptCount, nextAttemptAtMs)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)
                 ON CONFLICT(id) DO UPDATE SET
                    attemptCount = excluded.attemptCount,
                    nextAttemptAtMs = excluded.nextAttemptAtMs",
                params![
                    row.id,
                    row.provider,
                    row.account,
                    row.track,
                    row.artist,
                    row.album,
                    row.album_artist,
                    row.duration,
                    row.timestamp,
                    row.attempt_count,
                    row.next_attempt_at_ms,
                ],
            )
            .map_err(|e| storage_err("upsert pending_scrobble", e))?;
            Ok(())
        })
    }

    pub fn list_pending_scrobbles(&self) -> MetroResult<Vec<PendingScrobbleRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, provider, account, track, artist, album, albumArtist, duration, timestamp, attemptCount, nextAttemptAtMs
                     FROM pending_scrobble ORDER BY rowid ASC",
                )
                .map_err(|e| storage_err("list pending_scrobble", e))?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(PendingScrobbleRecord {
                        id: r.get(0)?,
                        provider: r.get(1)?,
                        account: r.get(2)?,
                        track: r.get(3)?,
                        artist: r.get(4)?,
                        album: r.get(5)?,
                        album_artist: r.get(6)?,
                        duration: r.get(7)?,
                        timestamp: r.get(8)?,
                        attempt_count: r.get(9)?,
                        next_attempt_at_ms: r.get(10)?,
                    })
                })
                .map_err(|e| storage_err("query pending_scrobble", e))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| storage_err("collect pending_scrobble", e))
        })
    }

    pub fn pin_speed_dial(&self, item: SpeedDialRecord) -> MetroResult<()> {
        self.with_tx(|tx| {
            let mut existing = list_speed_dial_on_conn(tx)?;
            let target_key = speed_dial_item_id(&item.id);
            if let Some(pos) = existing
                .iter()
                .position(|row| speed_dial_item_id(&row.id) == target_key)
            {
                let stored = existing[pos].clone();
                existing[pos] = SpeedDialRecord {
                    id: stored.id,
                    index: stored.index,
                    create_date: stored.create_date,
                    ..item
                };
            } else {
                if existing.len() >= MAX_SPEED_DIAL_ITEMS {
                    return Ok(());
                }
                existing.push(item);
            }
            write_speed_dial_order(tx, &existing)
        })
    }

    pub fn list_speed_dial(&self) -> MetroResult<Vec<SpeedDialRecord>> {
        self.with_conn(list_speed_dial_on_conn)
    }

    pub fn upsert_cached_audio(&self, item: &CachedAudioRecord) -> MetroResult<()> {
        self.with_tx(|tx| {
            tx.execute(
                "INSERT INTO cached_audio (songId, title, artist, album, thumbnailUrl, filePath, mimeType, fileSize, cachedAt, lastAccessedAt, cacheLocation, kind)
                 VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)
                 ON CONFLICT(songId) DO UPDATE SET
                    filePath = excluded.filePath,
                    mimeType = excluded.mimeType,
                    fileSize = excluded.fileSize,
                    lastAccessedAt = excluded.lastAccessedAt,
                    cacheLocation = excluded.cacheLocation,
                    kind = excluded.kind",
                params![
                    item.song_id.as_str(),
                    item.title,
                    item.artist,
                    item.album,
                    item.thumbnail_url,
                    item.file_path,
                    item.mime_type,
                    item.file_size,
                    item.cached_at,
                    item.last_accessed_at,
                    item.cache_location,
                    item.kind,
                ],
            )
            .map_err(|e| storage_err("upsert cached_audio", e))?;
            Ok(())
        })
    }

    pub fn total_cached_audio_bytes(&self) -> MetroResult<i64> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT COALESCE(SUM(fileSize), 0) FROM cached_audio",
                [],
                |r| r.get(0),
            )
            .map_err(|e| storage_err("sum cached_audio", e))
        })
    }

    pub fn get_lyrics(&self, id: &str) -> MetroResult<Option<LyricsRecord>> {
        self.with_conn(|conn| get_lyrics_on_conn(conn, id))
    }

    pub fn set_lyrics_offset(&self, id: &str, offset_ms: i32) -> MetroResult<bool> {
        self.with_tx(|tx| {
            let changed = tx
                .execute(
                    "UPDATE lyrics SET offsetMs = ?1 WHERE id = ?2",
                    params![offset_ms, id],
                )
                .map_err(|e| storage_err("set_lyrics_offset", e))?;
            Ok(changed > 0)
        })
    }

    pub fn set_user_lyrics_selection(
        &self,
        id: &str,
        lyrics: &str,
        provider: &str,
        user_lyrics: Option<&str>,
    ) -> MetroResult<LyricsRecord> {
        let existing = self.get_lyrics(id)?;
        let mut next = existing.unwrap_or_else(|| LyricsRecord::blank(id));
        next.lyrics = lyrics.to_owned();
        next.provider = provider.to_owned();
        next.is_user_selected = true;
        if user_lyrics.is_some() {
            next.user_lyrics = user_lyrics.map(ToOwned::to_owned);
        }
        next.miss_lookup_key = None;
        next.miss_expires_at = None;
        self.cache_lyrics_if_unchanged(&next, None, true)
    }

    pub fn clear_user_lyrics_selection(&self, id: &str) -> MetroResult<bool> {
        self.with_tx(|tx| {
            let changed = tx
                .execute(
                    "UPDATE lyrics SET isUserSelected = 0 WHERE id = ?1",
                    params![id],
                )
                .map_err(|e| storage_err("clear_user_lyrics_selection", e))?;
            Ok(changed > 0)
        })
    }

    pub fn update_lyrics_translation(
        &self,
        id: &str,
        translated_lyrics: &str,
        target_language: &str,
        mode: &str,
        source_hash: &str,
        config_key: &str,
    ) -> MetroResult<bool> {
        self.with_tx(|tx| {
            let changed = tx
                .execute(
                    "UPDATE lyrics
                     SET translatedLyrics = ?1, translationLanguage = ?2, translationMode = ?3,
                         translationSourceHash = ?4, translationConfigKey = ?5, translationNotNeeded = 0
                     WHERE id = ?6",
                    params![
                        translated_lyrics,
                        target_language,
                        mode,
                        source_hash,
                        config_key,
                        id,
                    ],
                )
                .map_err(|e| storage_err("update_lyrics_translation", e))?;
            Ok(changed > 0)
        })
    }

    pub fn get_pending_scrobble(&self, id: &str) -> MetroResult<Option<PendingScrobbleRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT id, provider, account, track, artist, album, albumArtist, duration, timestamp, attemptCount, nextAttemptAtMs
                 FROM pending_scrobble WHERE id = ?1",
                params![id],
                |r| {
                    Ok(PendingScrobbleRecord {
                        id: r.get(0)?,
                        provider: r.get(1)?,
                        account: r.get(2)?,
                        track: r.get(3)?,
                        artist: r.get(4)?,
                        album: r.get(5)?,
                        album_artist: r.get(6)?,
                        duration: r.get(7)?,
                        timestamp: r.get(8)?,
                        attempt_count: r.get(9)?,
                        next_attempt_at_ms: r.get(10)?,
                    })
                },
            )
            .optional()
            .map_err(|e| storage_err("get_pending_scrobble", e))
        })
    }

    pub fn replace_pending_scrobble_if_unchanged(
        &self,
        previous: &PendingScrobbleRecord,
        updated: &PendingScrobbleRecord,
    ) -> MetroResult<bool> {
        let Some(current) = self.get_pending_scrobble(&previous.id)? else {
            return Ok(false);
        };
        if current != *previous {
            return Ok(false);
        }
        self.upsert_pending_scrobble(updated)?;
        Ok(true)
    }

    pub fn remove_pending_scrobble(&self, id: &str) -> MetroResult<bool> {
        self.with_tx(|tx| {
            let deleted = tx
                .execute("DELETE FROM pending_scrobble WHERE id = ?1", params![id])
                .map_err(|e| storage_err("remove_pending_scrobble", e))?;
            Ok(deleted > 0)
        })
    }

    pub fn clear_pending_scrobbles(&self, provider: &str) -> MetroResult<usize> {
        self.with_tx(|tx| {
            let deleted = tx
                .execute(
                    "DELETE FROM pending_scrobble WHERE provider = ?1",
                    params![provider],
                )
                .map_err(|e| storage_err("clear_pending_scrobbles", e))?;
            Ok(deleted)
        })
    }

    pub fn clear_pending_scrobbles_except_account(
        &self,
        provider: &str,
        keep_account: &str,
    ) -> MetroResult<usize> {
        self.with_tx(|tx| {
            let deleted = tx
                .execute(
                    "DELETE FROM pending_scrobble WHERE provider = ?1 AND account != ?2",
                    params![provider, keep_account],
                )
                .map_err(|e| storage_err("clear_pending_scrobbles_except_account", e))?;
            Ok(deleted)
        })
    }

    pub fn insert_recognition_history(&self, row: &RecognitionHistoryRecord) -> MetroResult<i64> {
        self.with_tx(|tx| {
            tx.execute(
                "INSERT INTO recognition_history (
                    trackId, title, artist, album, coverArtUrl, coverArtHqUrl, genre,
                    releaseDate, label, shazamUrl, appleMusicUrl, spotifyUrl, isrc,
                    youtubeVideoId, recognizedAt, liked
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
                params![
                    row.track_id,
                    row.title,
                    row.artist,
                    row.album,
                    row.cover_art_url,
                    row.cover_art_hq_url,
                    row.genre,
                    row.release_date,
                    row.label,
                    row.shazam_url,
                    row.apple_music_url,
                    row.spotify_url,
                    row.isrc,
                    row.youtube_video_id,
                    row.recognized_at_ms,
                    i64::from(row.liked),
                ],
            )
            .map_err(|e| storage_err("insert_recognition_history", e))?;
            Ok(tx.last_insert_rowid())
        })
    }

    pub fn list_recognition_history(&self) -> MetroResult<Vec<RecognitionHistoryRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, trackId, title, artist, album, coverArtUrl, coverArtHqUrl, genre,
                            releaseDate, label, shazamUrl, appleMusicUrl, spotifyUrl, isrc,
                            youtubeVideoId, recognizedAt, liked
                     FROM recognition_history ORDER BY recognizedAt DESC, id DESC",
                )
                .map_err(|e| storage_err("list_recognition_history", e))?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(RecognitionHistoryRecord {
                        id: r.get(0)?,
                        track_id: r.get(1)?,
                        title: r.get(2)?,
                        artist: r.get(3)?,
                        album: r.get(4)?,
                        cover_art_url: r.get(5)?,
                        cover_art_hq_url: r.get(6)?,
                        genre: r.get(7)?,
                        release_date: r.get(8)?,
                        label: r.get(9)?,
                        shazam_url: r.get(10)?,
                        apple_music_url: r.get(11)?,
                        spotify_url: r.get(12)?,
                        isrc: r.get(13)?,
                        youtube_video_id: r.get(14)?,
                        recognized_at_ms: r.get(15)?,
                        liked: r.get::<_, i64>(16)? != 0,
                    })
                })
                .map_err(|e| storage_err("query recognition_history", e))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| storage_err("collect recognition_history", e))
        })
    }

    pub fn delete_recognition_history(&self, id: i64) -> MetroResult<bool> {
        self.with_tx(|tx| {
            let deleted = tx
                .execute("DELETE FROM recognition_history WHERE id = ?1", params![id])
                .map_err(|e| storage_err("delete_recognition_history", e))?;
            Ok(deleted > 0)
        })
    }

    pub fn clear_recognition_history(&self) -> MetroResult<usize> {
        self.with_tx(|tx| {
            let deleted = tx
                .execute("DELETE FROM recognition_history", [])
                .map_err(|e| storage_err("clear_recognition_history", e))?;
            Ok(deleted)
        })
    }

    pub fn prune_recognition_history(
        &self,
        cutoff_ms: Option<i64>,
        max_entries: Option<usize>,
    ) -> MetroResult<usize> {
        self.with_tx(|tx| {
            let mut removed = 0usize;
            if let Some(cutoff) = cutoff_ms {
                removed += tx
                    .execute(
                        "DELETE FROM recognition_history WHERE recognizedAt < ?1",
                        params![cutoff],
                    )
                    .map_err(|e| storage_err("prune recognition cutoff", e))?;
            }
            if let Some(cap) = max_entries {
                removed += tx
                    .execute(
                        "DELETE FROM recognition_history WHERE id NOT IN (
                            SELECT id FROM recognition_history ORDER BY recognizedAt DESC, id DESC LIMIT ?1
                         )",
                        params![cap as i64],
                    )
                    .map_err(|e| storage_err("prune recognition max_entries", e))?;
            }
            Ok(removed)
        })
    }

    pub fn upsert_import_track_matches(
        &self,
        matches: &[ImportTrackMatchRecord],
    ) -> MetroResult<()> {
        if matches.is_empty() {
            return Ok(());
        }
        self.with_tx(|tx| {
            for m in matches {
                tx.execute(
                    "INSERT INTO import_track_match (playlistId, provider, trackKey, songId)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(playlistId, provider, trackKey) DO UPDATE SET songId = excluded.songId",
                    params![
                        m.playlist_id.as_str(),
                        &m.provider,
                        &m.track_key,
                        m.song_id.as_str(),
                    ],
                )
                .map_err(|e| storage_err("upsert_import_track_matches", e))?;
            }
            Ok(())
        })
    }

    pub fn list_import_track_matches(
        &self,
        playlist_id: &PlaylistId,
        provider: &str,
    ) -> MetroResult<Vec<ImportTrackMatchRecord>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT playlistId, provider, trackKey, songId
                     FROM import_track_match WHERE playlistId = ?1 AND provider = ?2",
                )
                .map_err(|e| storage_err("list_import_track_matches", e))?;
            let rows = stmt
                .query_map(params![playlist_id.as_str(), provider], |r| {
                    let pid = PlaylistId::new(r.get::<_, String>(0)?).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?;
                    let sid = VideoId::new(r.get::<_, String>(3)?).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            3,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?;
                    Ok(ImportTrackMatchRecord {
                        playlist_id: pid,
                        provider: r.get(1)?,
                        track_key: r.get(2)?,
                        song_id: sid,
                    })
                })
                .map_err(|e| storage_err("query import_track_match", e))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| storage_err("collect import_track_match", e))
        })
    }

    pub fn delete_song(&self, id: &VideoId) -> MetroResult<bool> {
        self.with_tx(|tx| {
            let deleted = tx
                .execute("DELETE FROM song WHERE id = ?1", params![id.as_str()])
                .map_err(|e| storage_err("delete_song", e))?;
            Ok(deleted > 0)
        })
    }

    pub fn set_song_playback_position(
        &self,
        id: &VideoId,
        position_ms: Option<i64>,
    ) -> MetroResult<bool> {
        let clamped = position_ms.map(|p| p.max(0));
        self.with_tx(|tx| {
            let updated = tx
                .execute(
                    "UPDATE song SET playbackPosition = ?1 WHERE id = ?2",
                    params![clamped, id.as_str()],
                )
                .map_err(|e| storage_err("set_song_playback_position", e))?;
            Ok(updated > 0)
        })
    }

    pub fn list_library_songs(&self) -> MetroResult<Vec<SongItem>> {
        self.with_conn(|conn| {
            query_songs_where(
                conn,
                "WHERE inLibrary IS NOT NULL ORDER BY inLibrary DESC, rowid DESC",
                [],
            )
        })
    }

    pub fn list_liked_songs(&self) -> MetroResult<Vec<SongItem>> {
        self.with_conn(|conn| {
            query_songs_where(
                conn,
                "WHERE liked = 1 ORDER BY COALESCE(likedDate, 0) DESC, rowid DESC",
                [],
            )
        })
    }

    pub fn list_downloaded_song_ids(&self) -> MetroResult<HashSet<VideoId>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id FROM song WHERE isDownloaded = 1
                     UNION
                     SELECT songId FROM cached_audio WHERE kind = 'DOWNLOAD'",
                )
                .map_err(|e| storage_err("list_downloaded_song_ids", e))?;
            let rows = stmt
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(|e| storage_err("query downloaded ids", e))?;
            let mut out = HashSet::new();
            for r in rows {
                let raw = r.map_err(|e| storage_err("row downloaded id", e))?;
                if let Ok(vid) = VideoId::new(raw) {
                    out.insert(vid);
                }
            }
            Ok(out)
        })
    }

    pub fn upsert_artist(&self, artist: &ArtistItem, bookmarked: Option<bool>) -> MetroResult<()> {
        let now = now_epoch_ms();
        self.with_tx(|tx| upsert_artist_item_in_tx(tx, artist, bookmarked, now))
    }

    pub fn set_artist_bookmarked(&self, id: &ChannelId, bookmarked: bool) -> MetroResult<bool> {
        let ts = bookmarked.then(now_epoch_ms);
        self.with_tx(|tx| {
            let changed = tx
                .execute(
                    "UPDATE artist SET bookmarkedAt = ?1 WHERE id = ?2",
                    params![ts, id.as_str()],
                )
                .map_err(|e| storage_err("set_artist_bookmarked", e))?;
            Ok(changed > 0)
        })
    }

    pub fn list_bookmarked_artists(&self) -> MetroResult<Vec<ArtistItem>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, name, thumbnailUrl, channelId, bookmarkedAt
                     FROM artist WHERE bookmarkedAt IS NOT NULL AND isLocal = 0
                     ORDER BY bookmarkedAt DESC, rowid DESC",
                )
                .map_err(|e| storage_err("list_bookmarked_artists", e))?;
            let rows = stmt
                .query_map([], |r| {
                    let id = ChannelId::new(r.get::<_, String>(0)?).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?;
                    let chan = r
                        .get::<_, Option<String>>(3)?
                        .and_then(|s| ChannelId::new(s).ok());
                    Ok(ArtistItem {
                        id,
                        title: r.get(1)?,
                        thumbnail: r.get(2)?,
                        subscribers: None,
                        banner: None,
                        description: None,
                        monthly_listeners: None,
                        view_count: None,
                        radio_endpoint_params: None,
                        is_subscribed: true,
                        song_count: None,
                        playtime_ms: None,
                        is_blocked: false,
                        library_added_at: r.get(4)?,
                        library_updated_at: None,
                        channel_id: chan,
                    })
                })
                .map_err(|e| storage_err("query bookmarked artists", e))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| storage_err("collect bookmarked artists", e))
        })
    }

    /// Transactionally syncs remote songs, albums, and artists while preserving local user edits,
    /// likes, upload state, and any explicitly preserved bookmark keys (`RemoteLibrarySync.kt`).
    pub fn sync_remote_library_items(
        &self,
        songs: &[SongItem],
        albums: &[AlbumItem],
        artists: &[ArtistItem],
        now_ms: i64,
        preserve_bookmark_keys: &HashSet<String>,
    ) -> MetroResult<()> {
        self.with_tx(|tx| {
            for song in songs {
                upsert_song_in_tx(tx, song, now_ms)?;
                if !preserve_bookmark_keys.contains(&format!("song:{}", song.id.as_str())) {
                    tx.execute(
                        "UPDATE song SET inLibrary = COALESCE(inLibrary, ?1), isUploaded = isUploaded OR ?2 WHERE id = ?3",
                        params![now_ms, i64::from(song.is_uploaded), song.id.as_str()],
                    )
                    .map_err(|e| storage_err("sync song library timestamp", e))?;
                }
            }
            for artist in artists {
                let preserve = preserve_bookmark_keys.contains(&format!("artist:{}", artist.id.as_str()));
                let bookmarked = if preserve { None } else { Some(true) };
                upsert_artist_item_in_tx(tx, artist, bookmarked, now_ms)?;
            }
            for album in albums {
                let preserve = preserve_bookmark_keys.contains(&format!("album:{}", album.id.as_str()));
                let existing_bookmark: Option<i64> = tx
                    .query_row(
                        "SELECT bookmarkedAt FROM album WHERE id = ?1",
                        params![album.id.as_str()],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| storage_err("query album bookmark", e))?
                    .flatten();
                let bookmark = if preserve {
                    existing_bookmark
                } else {
                    Some(existing_bookmark.unwrap_or(now_ms))
                };
                let year_num = album.year.as_deref().and_then(|y| y.parse::<i32>().ok());
                tx.execute(
                    "INSERT INTO album (
                        id, playlistId, title, year, thumbnailUrl, songCount, duration, explicit,
                        lastUpdateTime, bookmarkedAt, isLocal, isUploaded
                     ) VALUES (?1, ?2, ?3, ?4, ?5, 0, 0, ?6, ?7, ?8, 0, 0)
                     ON CONFLICT(id) DO UPDATE SET
                        playlistId = COALESCE(excluded.playlistId, album.playlistId),
                        title = excluded.title,
                        year = COALESCE(excluded.year, album.year),
                        thumbnailUrl = COALESCE(excluded.thumbnailUrl, album.thumbnailUrl),
                        explicit = excluded.explicit OR album.explicit,
                        lastUpdateTime = excluded.lastUpdateTime,
                        bookmarkedAt = ?8",
                    params![
                        album.id.as_str(),
                        album.playlist_id.as_ref().map(PlaylistId::as_str),
                        &album.title,
                        year_num,
                        album.thumbnail.as_deref(),
                        i64::from(album.is_explicit),
                        now_ms,
                        bookmark,
                    ],
                )
                .map_err(|e| storage_err("sync album", e))?;
                upsert_album_artists_in_tx(tx, album, now_ms)?;
            }
            Ok(())
        })
    }

    pub fn set_album_bookmarked(&self, id: &BrowseId, bookmarked: bool) -> MetroResult<bool> {
        let ts = bookmarked.then(now_epoch_ms);
        self.with_tx(|tx| {
            let changed = tx
                .execute(
                    "UPDATE album SET bookmarkedAt = ?1 WHERE id = ?2",
                    params![ts, id.as_str()],
                )
                .map_err(|e| storage_err("set_album_bookmarked", e))?;
            Ok(changed > 0)
        })
    }

    pub fn list_bookmarked_albums(&self) -> MetroResult<Vec<AlbumItem>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT id, playlistId, title, year, thumbnailUrl, explicit, songCount, duration, bookmarkedAt, lastUpdateTime
                     FROM album WHERE bookmarkedAt IS NOT NULL
                     ORDER BY bookmarkedAt DESC, rowid DESC",
                )
                .map_err(|e| storage_err("list_bookmarked_albums", e))?;
            let rows = stmt
                .query_map([], |r| {
                    let id = BrowseId::new(r.get::<_, String>(0)?).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?;
                    Ok((
                        id,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<i32>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, i64>(5)? != 0,
                        r.get::<_, i32>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, Option<i64>>(8)?,
                        r.get::<_, i64>(9)?,
                    ))
                })
                .map_err(|e| storage_err("query bookmarked albums", e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| storage_err("collect bookmarked albums", e))?;
            drop(stmt);

            let mut out = Vec::with_capacity(rows.len());
            for row in rows {
                let artists = load_album_artists_on_conn(conn, &row.0)?;
                out.push(AlbumItem {
                    id: row.0,
                    title: row.2,
                    thumbnail: row.4,
                    artists,
                    year: row.3.map(|y| y.to_string()),
                    playlist_id: row.1.and_then(|s| PlaylistId::new(s).ok()),
                    is_explicit: row.5,
                    album_type: None,
                    is_new: false,
                    song_count: (row.6 > 0).then_some(row.6),
                    duration_secs: (row.7 > 0).then_some(row.7),
                    playtime_ms: None,
                    library_added_at: row.8,
                    library_updated_at: Some(row.9),
                    is_downloaded: false,
                });
            }
            Ok(out)
        })
    }

    /// Saves an album page (`StoredAlbum.kt`). Refuses to overwrite an already-complete
    /// stored album with an incomplete remote page (`returns Ok(false)`).
    pub fn store_album_page(
        &self,
        page: &AlbumPage,
        incremental_songs: Option<&[SongItem]>,
        is_complete: bool,
        has_header_metadata: bool,
    ) -> MetroResult<bool> {
        let now = now_epoch_ms();
        self.with_tx(|tx| {
            let existing = tx
                .query_row(
                    "SELECT playlistId, year, thumbnailUrl, songCount, duration, description, otherVersions, tracksComplete, bookmarkedAt
                     FROM album WHERE id = ?1",
                    params![page.album.id.as_str()],
                    |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?,
                            r.get::<_, Option<i32>>(1)?,
                            r.get::<_, Option<String>>(2)?,
                            r.get::<_, i32>(3)?,
                            r.get::<_, i32>(4)?,
                            r.get::<_, Option<String>>(5)?,
                            r.get::<_, Option<String>>(6)?,
                            r.get::<_, Option<i64>>(7)?,
                            r.get::<_, Option<i64>>(8)?,
                        ))
                    },
                )
                .optional()
                .map_err(|e| storage_err("load existing album", e))?;

            let existing_complete = existing
                .as_ref()
                .and_then(|e| e.7)
                .is_some_and(|v| v != 0);
            if existing_complete && !is_complete {
                return Ok(false);
            }

            let song_count = if is_complete {
                page.songs.len() as i32
            } else {
                page.album
                    .song_count
                    .filter(|&c| c > 0)
                    .or_else(|| existing.as_ref().map(|e| e.3).filter(|&c| c > 0))
                    .unwrap_or(0)
            };
            let duration = page
                .album
                .duration_secs
                .unwrap_or_else(|| {
                    if is_complete {
                        page.songs
                            .iter()
                            .filter_map(|s| s.duration_secs.filter(|&d| d > 0))
                            .sum()
                    } else {
                        existing
                            .as_ref()
                            .map(|e| i64::from(e.4))
                            .filter(|&d| d > 0)
                            .unwrap_or(0)
                    }
                })
                .clamp(0, i64::from(i32::MAX)) as i32;

            let other_versions_json = if has_header_metadata {
                Some(
                    serde_json::to_string(&page.other_versions)
                        .map_err(|e| MetroError::Decode(e.to_string()))?,
                )
            } else {
                existing.as_ref().and_then(|e| e.6.clone())
            };
            let description = if has_header_metadata {
                page.description.clone()
            } else {
                existing.as_ref().and_then(|e| e.5.clone())
            };

            tx.execute(
                "INSERT INTO album (
                    id, playlistId, title, year, thumbnailUrl, songCount, duration, explicit,
                    lastUpdateTime, bookmarkedAt, isLocal, isUploaded, description, otherVersions, tracksComplete
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,0,0,?11,?12,?13)
                 ON CONFLICT(id) DO UPDATE SET
                    playlistId = COALESCE(excluded.playlistId, album.playlistId),
                    title = excluded.title,
                    year = COALESCE(excluded.year, album.year),
                    thumbnailUrl = COALESCE(excluded.thumbnailUrl, album.thumbnailUrl),
                    songCount = excluded.songCount,
                    duration = excluded.duration,
                    explicit = excluded.explicit,
                    lastUpdateTime = excluded.lastUpdateTime,
                    description = excluded.description,
                    otherVersions = excluded.otherVersions,
                    tracksComplete = excluded.tracksComplete",
                params![
                    page.album.id.as_str(),
                    page.album
                        .playlist_id
                        .as_ref()
                        .map(PlaylistId::as_str)
                        .or_else(|| existing.as_ref().and_then(|e| e.0.as_deref())),
                    &page.album.title,
                    page.album
                        .year
                        .as_deref()
                        .and_then(|y| y.parse::<i32>().ok())
                        .or_else(|| existing.as_ref().and_then(|e| e.1)),
                    page.album
                        .thumbnail
                        .as_deref()
                        .or_else(|| existing.as_ref().and_then(|e| e.2.as_deref())),
                    song_count,
                    duration,
                    i64::from(page.album.is_explicit),
                    now,
                    existing.as_ref().and_then(|e| e.8),
                    description,
                    other_versions_json,
                    i64::from(is_complete),
                ],
            )
            .map_err(|e| storage_err("upsert album page", e))?;

            let mut saved_positions: HashMap<String, i32> = HashMap::new();
            if is_complete {
                tx.execute(
                    "DELETE FROM song_album_map WHERE albumId = ?1",
                    params![page.album.id.as_str()],
                )
                .map_err(|e| storage_err("clear album songs", e))?;
            } else {
                let mut stmt = tx
                    .prepare("SELECT songId, `index` FROM song_album_map WHERE albumId = ?1")
                    .map_err(|e| storage_err("load existing album songs", e))?;
                let rows = stmt
                    .query_map(params![page.album.id.as_str()], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, i32>(1)?))
                    })
                    .map_err(|e| storage_err("query album song map", e))?;
                for row in rows {
                    let (sid, idx) = row.map_err(|e| storage_err("row album song map", e))?;
                    saved_positions.insert(sid, idx);
                }
            }

            let mut next_pos = saved_positions.values().copied().max().unwrap_or(-1) + 1;
            let songs_to_write = if is_complete {
                page.songs.as_slice()
            } else {
                incremental_songs.unwrap_or(page.songs.as_slice())
            };
            for (idx, song) in songs_to_write.iter().enumerate() {
                upsert_song_in_tx(tx, song, now)?;
                let pos = if is_complete {
                    idx as i32
                } else if let Some(&existing_pos) = saved_positions.get(song.id.as_str()) {
                    existing_pos
                } else {
                    let assigned = next_pos;
                    next_pos += 1;
                    assigned
                };
                tx.execute(
                    "INSERT INTO song_album_map (songId, albumId, `index`) VALUES (?1, ?2, ?3)
                     ON CONFLICT(songId, albumId) DO UPDATE SET `index` = excluded.`index`",
                    params![song.id.as_str(), page.album.id.as_str(), pos],
                )
                .map_err(|e| storage_err("upsert song_album_map", e))?;
            }

            upsert_album_artists_in_tx(tx, &page.album, now)?;
            Ok(true)
        })
    }

    pub fn load_stored_album(&self, album_id: &BrowseId) -> MetroResult<Option<AlbumPage>> {
        self.load_offline_album(album_id, None, false)
    }

    /// Loads a stored album for offline use (`OfflineAlbum.kt`).
    /// When `require_complete` is true, enforces `tracksComplete == 1`, present `otherVersions`,
    /// and all expected tracks passing `is_available_offline`.
    pub fn load_offline_album(
        &self,
        album_id: &BrowseId,
        available_song_ids: Option<&HashSet<VideoId>>,
        require_complete: bool,
    ) -> MetroResult<Option<AlbumPage>> {
        self.with_conn(|conn| {
            load_offline_album_on_conn(conn, album_id, available_song_ids, require_complete)
        })
    }

    pub fn get_playlist(&self, id: &PlaylistId) -> MetroResult<Option<PlaylistItem>> {
        let stripped = id.as_str().strip_prefix("VL").unwrap_or(id.as_str());
        self.with_conn(|conn| find_playlist_item_on_conn(conn, id.as_str(), stripped))
    }

    pub fn set_playlist_bookmarked(
        &self,
        id: &PlaylistId,
        playlist: &PlaylistItem,
        bookmarked: bool,
    ) -> MetroResult<()> {
        let now = now_epoch_ms();
        let bookmark_ts = bookmarked.then_some(now);
        let stripped = id.as_str().strip_prefix("VL").unwrap_or(id.as_str());
        let remote_id = if playlist.is_local || id.as_str().starts_with("LP") {
            None
        } else {
            Some(stripped.to_owned())
        };
        let remote_count = playlist
            .song_count
            .as_deref()
            .and_then(|s| s.parse::<i32>().ok());
        self.with_tx(|tx| {
            tx.execute(
                "INSERT INTO playlist (
                    id, name, browseId, createdAt, lastUpdateTime, isEditable, bookmarkedAt,
                    remoteSongCount, playEndpointParams, thumbnailUrl, radioEndpointParams,
                    isLocal, isAutoSync, description
                 ) VALUES (?1,?2,?3,?4,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    thumbnailUrl = COALESCE(excluded.thumbnailUrl, playlist.thumbnailUrl),
                    remoteSongCount = COALESCE(excluded.remoteSongCount, playlist.remoteSongCount),
                    isEditable = excluded.isEditable,
                    description = COALESCE(excluded.description, playlist.description),
                    bookmarkedAt = excluded.bookmarkedAt,
                    lastUpdateTime = excluded.lastUpdateTime",
                params![
                    id.as_str(),
                    &playlist.title,
                    remote_id.as_deref(),
                    now,
                    i64::from(playlist.can_edit()),
                    bookmark_ts,
                    remote_count,
                    playlist.play_endpoint_params.as_deref(),
                    playlist.thumbnail.as_deref(),
                    playlist.radio_endpoint_params.as_deref(),
                    i64::from(remote_id.is_none()),
                    i64::from(remote_id.is_some()),
                    playlist.description.as_deref(),
                ],
            )
            .map_err(|e| storage_err("set_playlist_bookmarked", e))?;
            Ok(())
        })
    }

    pub fn update_playlist_metadata(
        &self,
        id: &PlaylistId,
        name: &str,
        description: Option<&str>,
        custom_thumbnail_url: Option<&str>,
    ) -> MetroResult<bool> {
        let now = now_epoch_ms();
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(MetroError::InvalidInput(
                "playlist name must not be empty".to_owned(),
            ));
        }
        self.with_tx(|tx| {
            let changed = tx
                .execute(
                    "UPDATE playlist
                     SET name = ?1, description = ?2, customThumbnailUrl = COALESCE(?3, customThumbnailUrl), lastUpdateTime = ?4
                     WHERE id = ?5",
                    params![trimmed, description, custom_thumbnail_url, now, id.as_str()],
                )
                .map_err(|e| storage_err("update_playlist_metadata", e))?;
            Ok(changed > 0)
        })
    }

    pub fn delete_playlist(&self, id: &PlaylistId) -> MetroResult<bool> {
        let stripped = id.as_str().strip_prefix("VL").unwrap_or(id.as_str());
        let with_vl = format!("VL{stripped}");
        self.with_tx(|tx| {
            let changed = tx
                .execute(
                    "DELETE FROM playlist WHERE id IN (?1, ?2, ?3) OR browseId IN (?1, ?2)",
                    params![id.as_str(), stripped, with_vl],
                )
                .map_err(|e| storage_err("delete_playlist", e))?;
            Ok(changed > 0)
        })
    }

    /// Reorders one specific occurrence (`playlist_song_map.id`) cleanly (`PlaylistDao.moveMappingBefore`),
    /// normalizing tied positions first so duplicate track rows reorder independently without collisions.
    pub fn move_playlist_occurrence(
        &self,
        playlist_id: &PlaylistId,
        mapping_id: LocalDbKey,
        successor_mapping_id: Option<LocalDbKey>,
    ) -> MetroResult<()> {
        let now = now_epoch_ms();
        self.with_tx(|tx| {
            let editable: Option<i64> = tx
                .query_row(
                    "SELECT isEditable FROM playlist WHERE id = ?1",
                    params![playlist_id.as_str()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| storage_err("check playlist editable", e))?;
            let Some(is_ed) = editable else {
                return Err(MetroError::InvalidInput(format!(
                    "playlist {playlist_id} does not exist"
                )));
            };
            if is_ed == 0 {
                return Err(MetroError::InvalidInput(format!(
                    "playlist {playlist_id} is not editable"
                )));
            }

            let mut stmt = tx
                .prepare(
                    "SELECT id FROM playlist_song_map WHERE playlistId = ?1 ORDER BY position ASC, id ASC",
                )
                .map_err(|e| storage_err("load playlist mappings", e))?;
            let mut ids = stmt
                .query_map(params![playlist_id.as_str()], |r| r.get::<_, i64>(0))
                .map_err(|e| storage_err("query playlist mappings", e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| storage_err("collect playlist mappings", e))?;
            drop(stmt);

            let Some(from_idx) = ids.iter().position(|&id| id == mapping_id.get()) else {
                return Err(MetroError::InvalidInput(format!(
                    "occurrence {} not found in playlist {playlist_id}",
                    mapping_id.get()
                )));
            };

            let to_idx = match successor_mapping_id {
                None => ids.len() - 1,
                Some(succ) => {
                    if succ == mapping_id {
                        return Err(MetroError::InvalidInput(
                            "cannot move playlist occurrence before itself".to_owned(),
                        ));
                    }
                    let Some(succ_idx) = ids.iter().position(|&id| id == succ.get()) else {
                        return Err(MetroError::InvalidInput(format!(
                            "successor occurrence {} not found in playlist {playlist_id}",
                            succ.get()
                        )));
                    };
                    if succ_idx > from_idx {
                        succ_idx - 1
                    } else {
                        succ_idx
                    }
                }
            };

            let moved = ids.remove(from_idx);
            ids.insert(to_idx, moved);

            for (pos, id) in ids.into_iter().enumerate() {
                tx.execute(
                    "UPDATE playlist_song_map SET position = ?1 WHERE id = ?2",
                    params![pos as i32, id],
                )
                .map_err(|e| storage_err("update moved position", e))?;
            }
            tx.execute(
                "UPDATE playlist SET lastUpdateTime = ?1 WHERE id = ?2",
                params![now, playlist_id.as_str()],
            )
            .map_err(|e| storage_err("touch playlist on move", e))?;
            Ok(())
        })
    }

    /// Caches a complete fetched remote playlist atomically while preserving existing occurrence IDs.
    /// Returns `Ok(false)` (refusing replacement) if the playlist is local-only or `is_complete == false`.
    pub fn cache_remote_playlist(
        &self,
        requested_id: &PlaylistId,
        playlist: &PlaylistItem,
        songs: &[SongItem],
        is_complete: bool,
    ) -> MetroResult<bool> {
        if !is_complete {
            return Ok(false);
        }
        let now = now_epoch_ms();
        let browse_clean = requested_id
            .as_str()
            .strip_prefix("VL")
            .unwrap_or(requested_id.as_str());
        self.with_tx(|tx| {
            let existing = tx
                .query_row(
                    "SELECT id, browseId, bookmarkedAt, thumbnailUrl, customThumbnailUrl, createdAt
                     FROM playlist WHERE id = ?1 OR browseId = ?2 LIMIT 1",
                    params![requested_id.as_str(), browse_clean],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, Option<i64>>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, Option<i64>>(5)?,
                        ))
                    },
                )
                .optional()
                .map_err(|e| storage_err("lookup existing playlist cache", e))?;

            if let Some(ref ex) = existing
                && ex.1.is_none()
            {
                return Ok(false);
            }

            let target_id = existing
                .as_ref()
                .map(|e| e.0.clone())
                .unwrap_or_else(|| requested_id.as_str().to_owned());
            let browse_val = existing
                .as_ref()
                .and_then(|e| e.1.as_deref())
                .unwrap_or(browse_clean)
                .strip_prefix("VL")
                .unwrap_or(browse_clean)
                .to_owned();
            let header_json = serde_json::to_string(playlist)
                .map_err(|e| MetroError::Decode(e.to_string()))?;
            let thumb = playlist
                .thumbnail
                .as_deref()
                .filter(|t| playlist.custom_thumbnail.as_deref() != Some(*t))
                .or_else(|| existing.as_ref().and_then(|e| e.3.as_deref()));

            tx.execute(
                "INSERT INTO playlist (
                    id, name, browseId, createdAt, lastUpdateTime, isEditable, bookmarkedAt,
                    remoteSongCount, playEndpointParams, thumbnailUrl, radioEndpointParams,
                    isLocal, isAutoSync, description, customThumbnailUrl, remoteHeader
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,0,1,?12,?13,?14)
                 ON CONFLICT(id) DO UPDATE SET
                    name = excluded.name,
                    browseId = excluded.browseId,
                    lastUpdateTime = excluded.lastUpdateTime,
                    isEditable = excluded.isEditable,
                    remoteSongCount = excluded.remoteSongCount,
                    playEndpointParams = excluded.playEndpointParams,
                    thumbnailUrl = excluded.thumbnailUrl,
                    radioEndpointParams = excluded.radioEndpointParams,
                    isLocal = 0,
                    isAutoSync = 1,
                    description = excluded.description,
                    remoteHeader = excluded.remoteHeader",
                params![
                    target_id,
                    &playlist.title,
                    browse_val,
                    existing.as_ref().and_then(|e| e.5),
                    now,
                    i64::from(playlist.can_edit()),
                    existing.as_ref().and_then(|e| e.2),
                    songs.len() as i32,
                    playlist.play_endpoint_params.as_deref(),
                    thumb,
                    playlist.radio_endpoint_params.as_deref(),
                    playlist.description.as_deref(),
                    existing.as_ref().and_then(|e| e.4.as_deref()),
                    header_json,
                ],
            )
            .map_err(|e| storage_err("upsert cached remote playlist", e))?;

            let mut stmt = tx
                .prepare(
                    "SELECT id, songId, position, setVideoId FROM playlist_song_map
                     WHERE playlistId = ?1 ORDER BY position ASC, id ASC",
                )
                .map_err(|e| storage_err("load existing playlist occurrences", e))?;
            let old_mappings = stmt
                .query_map(params![&target_id], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(3)?,
                    ))
                })
                .map_err(|e| storage_err("query old playlist occurrences", e))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| storage_err("collect old playlist occurrences", e))?;
            drop(stmt);

            let by_id: HashMap<i64, usize> = old_mappings
                .iter()
                .enumerate()
                .map(|(i, (id, _, _))| (*id, i))
                .collect();
            let by_set_id: HashMap<&str, usize> = old_mappings
                .iter()
                .enumerate()
                .filter_map(|(i, (_, _, sv))| sv.as_deref().map(|s| (s, i)))
                .collect();
            let mut matched_idx: HashMap<usize, i64> = HashMap::new();
            let mut claimed = HashSet::new();

            for (pos, song) in songs.iter().enumerate() {
                let old_i = song
                    .occurrence
                    .local_mapping_id
                    .and_then(|k| by_id.get(&k.get()).copied())
                    .or_else(|| {
                        song.occurrence
                            .set_video_id
                            .as_ref()
                            .and_then(|sv| by_set_id.get(sv.as_str()).copied())
                    });
                if let Some(i) = old_i
                    && claimed.insert(old_mappings[i].0)
                {
                    matched_idx.insert(pos, old_mappings[i].0);
                }
            }

            let mut unmatched_by_song: HashMap<&str, Vec<usize>> = HashMap::new();
            for (pos, song) in songs.iter().enumerate() {
                if !matched_idx.contains_key(&pos) {
                    unmatched_by_song
                        .entry(song.id.as_str())
                        .or_default()
                        .push(pos);
                }
            }
            let mut old_by_song: HashMap<&str, Vec<usize>> = HashMap::new();
            for (i, (id, sid, _)) in old_mappings.iter().enumerate() {
                if !claimed.contains(id) {
                    old_by_song.entry(sid.as_str()).or_default().push(i);
                }
            }
            for (sid, positions) in unmatched_by_song {
                if let Some(old_indices) = old_by_song.get(sid)
                    && old_indices.len() == positions.len()
                {
                    for (&pos, &oi) in positions.iter().zip(old_indices.iter()) {
                        let tok = songs[pos]
                            .occurrence
                            .set_video_id
                            .as_ref()
                            .map(PlaylistOccurrenceId::as_str);
                        let old_tok = old_mappings[oi].2.as_deref();
                        if tok.is_none() || old_tok.is_none() || tok == old_tok {
                            matched_idx.insert(pos, old_mappings[oi].0);
                        }
                    }
                }
            }

            tx.execute(
                "DELETE FROM playlist_song_map WHERE playlistId = ?1",
                params![&target_id],
            )
            .map_err(|e| storage_err("clear playlist before cache write", e))?;

            for (pos, song) in songs.iter().enumerate() {
                upsert_song_in_tx(tx, song, now)?;
                let set_vid = song
                    .occurrence
                    .set_video_id
                    .as_ref()
                    .map(PlaylistOccurrenceId::as_str);
                if let Some(&preserved_id) = matched_idx.get(&pos) {
                    tx.execute(
                        "INSERT INTO playlist_song_map (id, playlistId, songId, position, setVideoId)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![preserved_id, &target_id, song.id.as_str(), pos as i32, set_vid],
                    )
                    .map_err(|e| storage_err("reinsert mapped playlist song", e))?;
                } else {
                    tx.execute(
                        "INSERT INTO playlist_song_map (playlistId, songId, position, setVideoId)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![&target_id, song.id.as_str(), pos as i32, set_vid],
                    )
                    .map_err(|e| storage_err("insert cached playlist song", e))?;
                }
            }
            Ok(true)
        })
    }

    pub fn cached_remote_playlist_if_complete(
        &self,
        id: &PlaylistId,
    ) -> MetroResult<Option<(PlaylistItem, Vec<SongItem>)>> {
        let stripped = id.as_str().strip_prefix("VL").unwrap_or(id.as_str());
        self.with_conn(|conn| {
            let meta = conn
                .query_row(
                    "SELECT id, browseId, isEditable, isLocal, isAutoSync, remoteSongCount, remoteHeader
                     FROM playlist WHERE id = ?1 OR browseId = ?2 LIMIT 1",
                    params![id.as_str(), stripped],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, i64>(2)? != 0,
                            r.get::<_, i64>(3)? != 0,
                            r.get::<_, i64>(4)? != 0,
                            r.get::<_, Option<i32>>(5)?,
                            r.get::<_, Option<String>>(6)?,
                        ))
                    },
                )
                .optional()
                .map_err(|e| storage_err("load cached playlist header", e))?;
            let Some((db_id, browse_id, is_editable, is_local, is_auto_sync, remote_count, header_json)) = meta else {
                return Ok(None);
            };
            let songs = list_playlist_songs_on_conn(conn, &PlaylistId::new(&db_id)?)?;
            if is_local || browse_id.is_none() {
                let header = find_playlist_item_on_conn(conn, &db_id, stripped)?
                    .ok_or_else(|| MetroError::Unavailable("missing playlist header".to_owned()))?;
                return Ok(Some((header, songs)));
            }
            let Some(ref raw_hdr) = header_json else {
                return Ok(None);
            };
            let expected = remote_count.filter(|&c| c > 0 || (c == 0 && is_auto_sync));
            let Some(exp) = expected else {
                return Ok(None);
            };
            if songs.len() < usize::try_from(exp).unwrap_or(usize::MAX) {
                return Ok(None);
            }
            if is_editable && !songs.iter().all(|s| s.occurrence.set_video_id.is_some()) {
                return Ok(None);
            }
            let header: PlaylistItem = serde_json::from_str(raw_hdr)
                .map_err(|e| MetroError::Decode(format!("corrupt remoteHeader JSON: {e}")))?;
            Ok(Some((header, songs)))
        })
    }

    pub fn add_search_history(&self, query: &str) -> MetroResult<bool> {
        let trimmed = query.trim();
        if trimmed.is_empty() || parse_youtube_url(trimmed).is_some() {
            return Ok(false);
        }
        self.with_tx(|tx| {
            tx.execute(
                "DELETE FROM search_history WHERE query = ?1",
                params![trimmed],
            )
            .map_err(|e| storage_err("dedupe search_history", e))?;
            tx.execute(
                "INSERT INTO search_history (query) VALUES (?1)",
                params![trimmed],
            )
            .map_err(|e| storage_err("insert search_history", e))?;
            Ok(true)
        })
    }

    pub fn list_search_history(&self, limit: usize) -> MetroResult<Vec<String>> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare("SELECT query FROM search_history ORDER BY id DESC LIMIT ?1")
                .map_err(|e| storage_err("list_search_history", e))?;
            let rows = stmt
                .query_map(params![limit as i64], |r| r.get::<_, String>(0))
                .map_err(|e| storage_err("query search_history", e))?;
            rows.collect::<Result<Vec<_>, _>>()
                .map_err(|e| storage_err("collect search_history", e))
        })
    }

    pub fn remove_search_history(&self, query: &str) -> MetroResult<bool> {
        self.with_tx(|tx| {
            let changed = tx
                .execute(
                    "DELETE FROM search_history WHERE query = ?1",
                    params![query.trim()],
                )
                .map_err(|e| storage_err("remove_search_history", e))?;
            Ok(changed > 0)
        })
    }

    pub fn clear_search_history(&self) -> MetroResult<usize> {
        self.with_tx(|tx| {
            let deleted = tx
                .execute("DELETE FROM search_history", [])
                .map_err(|e| storage_err("clear_search_history", e))?;
            Ok(deleted)
        })
    }

    /// Searches offline-playable local/downloaded/cached songs, albums, artists, and playlists (`OfflineMedia.kt`).
    pub fn search_offline_media(
        &self,
        query: &str,
        available_song_ids: Option<&HashSet<VideoId>>,
    ) -> MetroResult<Vec<MediaItem>> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let needle = trimmed.to_ascii_lowercase();
        self.with_conn(|conn| {
            let all_songs = query_songs_where(
                conn,
                "WHERE isLocal = 1 OR isDownloaded = 1 OR isCached = 1 ORDER BY rowid DESC",
                [],
            )?;
            let mut offline_songs = Vec::new();
            let mut results: Vec<MediaItem> = Vec::new();
            for song in all_songs {
                let avail =
                    song.is_local || available_song_ids.is_none_or(|ids| ids.contains(&song.id));
                if avail {
                    if song.matches_query(trimmed) {
                        results.push(MediaItem::from(song.clone()));
                    }
                    offline_songs.push(song);
                }
            }

            let mut seen_albums = HashSet::new();
            for song in &offline_songs {
                if let Some(ref alb) = song.album
                    && let Some(ref aid) = alb.id
                    && seen_albums.insert(aid.clone())
                    && let Ok(Some(page)) =
                        load_offline_album_on_conn(conn, aid, available_song_ids, false)
                {
                    let matches = page.album.title.to_ascii_lowercase().contains(&needle)
                        || page
                            .album
                            .artists
                            .iter()
                            .any(|a| a.name.to_ascii_lowercase().contains(&needle));
                    if matches {
                        results.push(MediaItem::from(page.album));
                    }
                }
            }

            let mut seen_artists = HashSet::new();
            for song in &offline_songs {
                for artist in &song.artists {
                    if let Some(ref cid) = artist.id
                        && seen_artists.insert(cid.clone())
                        && artist.name.to_ascii_lowercase().contains(&needle)
                    {
                        results.push(MediaItem::from(ArtistItem {
                            id: cid.clone(),
                            title: artist.name.clone(),
                            thumbnail: artist.thumbnail.clone(),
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
                            channel_id: Some(cid.clone()),
                        }));
                    }
                }
            }

            let offline_song_set: HashSet<VideoId> =
                offline_songs.iter().map(|s| s.id.clone()).collect();
            for pl in list_bookmarked_playlists_on_conn(conn)? {
                if pl.title.to_ascii_lowercase().contains(&needle) {
                    let pl_songs = list_playlist_songs_on_conn(conn, &pl.id)?;
                    if pl_songs
                        .iter()
                        .any(|s| s.is_local || offline_song_set.contains(&s.id))
                    {
                        results.push(MediaItem::from(pl));
                    }
                }
            }

            Ok(results)
        })
    }
}

fn query_songs_where(
    conn: &rusqlite::Connection,
    where_clause: &str,
    params_iter: impl rusqlite::Params,
) -> MetroResult<Vec<SongItem>> {
    let sql = format!("SELECT id FROM song {where_clause}");
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| storage_err("prepare query_songs_where", e))?;
    let ids = stmt
        .query_map(params_iter, |r| r.get::<_, String>(0))
        .map_err(|e| storage_err("query song ids", e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| storage_err("collect song ids", e))?;
    drop(stmt);

    let mut out = Vec::with_capacity(ids.len());
    for raw in ids {
        let vid = VideoId::new(raw)?;
        if let Some(song) = get_song_on_conn(conn, &vid)? {
            out.push(song);
        }
    }
    Ok(out)
}

fn upsert_artist_item_in_tx(
    tx: &rusqlite::Connection,
    artist: &ArtistItem,
    bookmarked: Option<bool>,
    now_ms: i64,
) -> MetroResult<()> {
    let existing_bookmark: Option<i64> = tx
        .query_row(
            "SELECT bookmarkedAt FROM artist WHERE id = ?1",
            params![artist.id.as_str()],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| storage_err("check artist bookmark", e))?
        .flatten();
    let final_bookmark = match bookmarked {
        Some(true) => Some(existing_bookmark.unwrap_or(now_ms)),
        Some(false) => None,
        None => existing_bookmark,
    };
    tx.execute(
        "INSERT INTO artist (id, name, thumbnailUrl, channelId, lastUpdateTime, bookmarkedAt, isLocal)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)
         ON CONFLICT(id) DO UPDATE SET
            name = excluded.name,
            thumbnailUrl = COALESCE(excluded.thumbnailUrl, artist.thumbnailUrl),
            channelId = COALESCE(excluded.channelId, artist.channelId),
            lastUpdateTime = excluded.lastUpdateTime,
            bookmarkedAt = excluded.bookmarkedAt",
        params![
            artist.id.as_str(),
            &artist.title,
            artist.thumbnail.as_deref(),
            artist.channel_id.as_ref().map(ChannelId::as_str),
            now_ms,
            final_bookmark,
        ],
    )
    .map_err(|e| storage_err("upsert_artist", e))?;
    Ok(())
}

fn upsert_album_artists_in_tx(
    tx: &rusqlite::Connection,
    album: &AlbumItem,
    now_ms: i64,
) -> MetroResult<()> {
    if album.artists.is_empty() {
        return Ok(());
    }
    tx.execute(
        "DELETE FROM album_artist_map WHERE albumId = ?1",
        params![album.id.as_str()],
    )
    .map_err(|e| storage_err("clear album_artist_map", e))?;
    for (pos, artist) in album.artists.iter().enumerate() {
        let aid = artist
            .id
            .as_ref()
            .map(ChannelId::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("LA:{}:{pos}", album.id.as_str()));
        tx.execute(
            "INSERT INTO artist (id, name, thumbnailUrl, channelId, lastUpdateTime, isLocal)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                thumbnailUrl = COALESCE(excluded.thumbnailUrl, artist.thumbnailUrl)",
            params![
                aid,
                &artist.name,
                artist.thumbnail.as_deref(),
                artist.id.as_ref().map(ChannelId::as_str),
                now_ms,
                i64::from(artist.id.is_none()),
            ],
        )
        .map_err(|e| storage_err("upsert album artist", e))?;
        tx.execute(
            "INSERT INTO album_artist_map (albumId, artistId, `order`) VALUES (?1, ?2, ?3)
             ON CONFLICT(albumId, artistId) DO UPDATE SET `order` = excluded.`order`",
            params![album.id.as_str(), aid, pos as i32],
        )
        .map_err(|e| storage_err("upsert album_artist_map", e))?;
    }
    Ok(())
}

fn load_album_artists_on_conn(
    conn: &rusqlite::Connection,
    album_id: &BrowseId,
) -> MetroResult<Vec<ArtistTiny>> {
    let mut stmt = conn
        .prepare(
            "SELECT a.id, a.name, a.thumbnailUrl, a.isLocal
             FROM album_artist_map m
             JOIN artist a ON a.id = m.artistId
             WHERE m.albumId = ?1
             ORDER BY m.`order` ASC",
        )
        .map_err(|e| storage_err("prepare load_album_artists", e))?;
    let rows = stmt
        .query_map(params![album_id.as_str()], |a| {
            let aid: String = a.get(0)?;
            let is_local = a.get::<_, i64>(3)? != 0;
            Ok(ArtistTiny {
                id: if is_local {
                    None
                } else {
                    ChannelId::new(aid).ok()
                },
                name: a.get(1)?,
                thumbnail: a.get(2)?,
            })
        })
        .map_err(|e| storage_err("query album artists", e))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| storage_err("collect album artists", e))
}

fn find_playlist_item_on_conn(
    conn: &rusqlite::Connection,
    raw_id: &str,
    stripped_id: &str,
) -> MetroResult<Option<PlaylistItem>> {
    conn.query_row(
        "SELECT id, name, browseId, isEditable, isLocal, description, thumbnailUrl, customThumbnailUrl, bookmarkedAt, lastUpdateTime,
                playEndpointParams, radioEndpointParams,
                (SELECT COUNT(*) FROM playlist_song_map WHERE playlistId = playlist.id)
         FROM playlist WHERE id = ?1 OR browseId = ?2 LIMIT 1",
        params![raw_id, stripped_id],
        |r| {
            let id: String = r.get(0)?;
            let browse_id: Option<String> = r.get(2)?;
            let display_id = browse_id.clone().unwrap_or(id);
            Ok(PlaylistItem {
                id: PlaylistId::new(display_id).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?,
                title: r.get(1)?,
                thumbnail: r.get(6)?,
                author: None,
                song_count: Some(r.get::<_, i64>(12)?.to_string()),
                play_endpoint_params: r.get(10)?,
                radio_endpoint_params: r.get(11)?,
                is_editable: r.get::<_, i64>(3)? != 0,
                description: r.get(5)?,
                is_local: r.get::<_, i64>(4)? != 0 || browse_id.is_none(),
                artwork_thumbnails: Vec::new(),
                playtime_ms: None,
                library_added_at: r.get(8)?,
                library_updated_at: r.get(9)?,
                is_downloaded: false,
                custom_thumbnail: r.get(7)?,
                author_id: None,
                author_thumbnail: None,
                view_count: None,
                duration_text: None,
                subtitle: None,
            })
        },
    )
    .optional()
    .map_err(|e| storage_err("find_playlist_item_on_conn", e))
}

fn list_playlist_songs_on_conn(
    conn: &rusqlite::Connection,
    playlist_id: &PlaylistId,
) -> MetroResult<Vec<SongItem>> {
    let mut stmt = conn
        .prepare(
            "SELECT m.id, m.songId, m.position, m.setVideoId
             FROM playlist_song_map m
             WHERE m.playlistId = ?1
             ORDER BY m.position ASC, m.id ASC",
        )
        .map_err(|e| storage_err("prepare list_playlist_songs", e))?;
    let rows = stmt
        .query_map(params![playlist_id.as_str()], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i32>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|e| storage_err("query list_playlist_songs", e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| storage_err("collect list_playlist_songs", e))?;
    drop(stmt);

    let mut out = Vec::with_capacity(rows.len());
    for (mapping_id, song_id, position, set_video_id) in rows {
        let vid = VideoId::new(song_id)?;
        if let Some(mut song) = get_song_on_conn(conn, &vid)? {
            song.occurrence = PlaylistOccurrence {
                local_mapping_id: Some(LocalDbKey::new(mapping_id)?),
                added_order: Some(position),
                set_video_id: set_video_id.map(PlaylistOccurrenceId::new).transpose()?,
                occurrence_id: Some(PlaylistOccurrenceId::new(mapping_id.to_string())?),
            };
            out.push(song);
        }
    }
    Ok(out)
}

fn list_bookmarked_playlists_on_conn(
    conn: &rusqlite::Connection,
) -> MetroResult<Vec<PlaylistItem>> {
    let mut stmt = conn
        .prepare(
            "SELECT id, name, browseId, isEditable, isLocal, description, thumbnailUrl, customThumbnailUrl, bookmarkedAt, lastUpdateTime,
                    (SELECT COUNT(*) FROM playlist_song_map WHERE playlistId = playlist.id)
             FROM playlist WHERE bookmarkedAt IS NOT NULL ORDER BY rowid ASC",
        )
        .map_err(|e| storage_err("list_bookmarked_playlists", e))?;
    let rows = stmt
        .query_map([], |r| {
            let id: String = r.get(0)?;
            let browse_id: Option<String> = r.get(2)?;
            let display_id = browse_id.clone().unwrap_or(id);
            Ok(PlaylistItem {
                id: PlaylistId::new(display_id).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        0,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?,
                title: r.get(1)?,
                thumbnail: r.get(6)?,
                author: None,
                song_count: Some(r.get::<_, i64>(10)?.to_string()),
                play_endpoint_params: None,
                radio_endpoint_params: None,
                is_editable: r.get::<_, i64>(3)? != 0,
                description: r.get(5)?,
                is_local: r.get::<_, i64>(4)? != 0 || browse_id.is_none(),
                artwork_thumbnails: Vec::new(),
                playtime_ms: None,
                library_added_at: r.get(8)?,
                library_updated_at: r.get(9)?,
                is_downloaded: false,
                custom_thumbnail: r.get(7)?,
                author_id: None,
                author_thumbnail: None,
                view_count: None,
                duration_text: None,
                subtitle: None,
            })
        })
        .map_err(|e| storage_err("map bookmarked playlists", e))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| storage_err("collect playlists", e))
}

fn load_offline_album_on_conn(
    conn: &rusqlite::Connection,
    album_id: &BrowseId,
    available_song_ids: Option<&HashSet<VideoId>>,
    require_complete: bool,
) -> MetroResult<Option<AlbumPage>> {
    let stored = conn
        .query_row(
            "SELECT playlistId, title, year, thumbnailUrl, explicit, songCount, duration, description, otherVersions, tracksComplete, bookmarkedAt, lastUpdateTime
             FROM album WHERE id = ?1",
            params![album_id.as_str()],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<i32>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, i64>(4)? != 0,
                    r.get::<_, i32>(5)?,
                    r.get::<_, i32>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, Option<i64>>(9)?,
                    r.get::<_, Option<i64>>(10)?,
                    r.get::<_, i64>(11)?,
                ))
            },
        )
        .optional()
        .map_err(|e| storage_err("load album header", e))?;

    let mut stmt = conn
        .prepare(
            "SELECT m.songId, s.isDownloaded, s.isCached
             FROM song_album_map m
             JOIN song s ON s.id = m.songId
             WHERE m.albumId = ?1
             ORDER BY m.`index` ASC, m.rowid ASC",
        )
        .map_err(|e| storage_err("prepare offline album songs", e))?;
    let raw_rows = stmt
        .query_map(params![album_id.as_str()], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? != 0,
                r.get::<_, i64>(2)? != 0,
            ))
        })
        .map_err(|e| storage_err("query offline album songs", e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| storage_err("collect offline album songs", e))?;
    drop(stmt);

    let mut stored_songs = Vec::with_capacity(raw_rows.len());
    let mut filtered_songs = Vec::with_capacity(raw_rows.len());
    for (raw_vid, is_downloaded, is_cached) in raw_rows {
        let vid = VideoId::new(raw_vid)?;
        if let Some(song) = get_song_on_conn(conn, &vid)? {
            let avail = if song.is_local {
                true
            } else if let Some(ids) = available_song_ids {
                ids.contains(&song.id)
            } else if require_complete {
                is_downloaded || is_cached
            } else {
                true
            };
            stored_songs.push(song.clone());
            if avail {
                filtered_songs.push(song);
            }
        }
    }

    if require_complete {
        let Some(ref alb) = stored else {
            return Ok(None);
        };
        let tracks_complete = alb.9.is_some_and(|v| v != 0);
        if !tracks_complete
            || alb.8.is_none()
            || filtered_songs.len() != stored_songs.len()
            || filtered_songs.len() != usize::try_from(alb.5.max(0)).unwrap_or(usize::MAX)
        {
            return Ok(None);
        }
    }

    let Some(first_song) = filtered_songs.first() else {
        return Ok(None);
    };
    let artists = {
        let stored_artists = load_album_artists_on_conn(conn, album_id)?;
        if stored_artists.is_empty() {
            first_song.artists.clone()
        } else {
            stored_artists
        }
    };
    let title = stored
        .as_ref()
        .map(|s| s.1.clone())
        .or_else(|| first_song.album.as_ref().map(|a| a.name.clone()))
        .ok_or_else(|| MetroError::Unavailable("missing offline album title".to_owned()))?;
    let other_versions: Vec<AlbumItem> = stored
        .as_ref()
        .and_then(|s| s.8.as_deref())
        .and_then(|j| serde_json::from_str(j).ok())
        .unwrap_or_default();

    let album = AlbumItem {
        id: album_id.clone(),
        title,
        thumbnail: stored
            .as_ref()
            .and_then(|s| s.3.clone())
            .or_else(|| first_song.thumbnail.clone()),
        artists,
        year: stored.as_ref().and_then(|s| s.2).map(|y| y.to_string()),
        playlist_id: stored
            .as_ref()
            .and_then(|s| s.0.as_ref())
            .and_then(|p| PlaylistId::new(p).ok()),
        is_explicit: stored
            .as_ref()
            .map(|s| s.4)
            .unwrap_or_else(|| filtered_songs.iter().any(|s| s.is_explicit)),
        album_type: None,
        is_new: false,
        song_count: stored.as_ref().map(|s| s.5).filter(|&c| c > 0),
        duration_secs: stored.as_ref().map(|s| i64::from(s.6)).filter(|&d| d > 0),
        playtime_ms: None,
        library_added_at: stored.as_ref().and_then(|s| s.10),
        library_updated_at: stored.as_ref().map(|s| s.11),
        is_downloaded: false,
    };

    Ok(Some(AlbumPage {
        album,
        songs: filtered_songs,
        other_versions,
        artist_albums: Vec::new(),
        description: stored.and_then(|s| s.7),
    }))
}

pub(crate) fn upsert_song_in_tx(
    tx: &rusqlite::Connection,
    song: &SongItem,
    now_ms: i64,
) -> MetroResult<()> {
    tx.execute(
        "INSERT INTO song (
            id, title, customTitle, customArtist, duration, thumbnailUrl, albumId, albumName,
            explicit, year, liked, totalPlayTime, inLibrary, isLocal,
            libraryAddToken, libraryRemoveToken, isDownloaded, isUploaded, isVideo, isEpisode,
            playbackPosition, uploadEntityId, isCached, explicitness, isUnavailable
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,0,0,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,0,?21,?22)
         ON CONFLICT(id) DO UPDATE SET
            title = excluded.title,
            duration = CASE WHEN excluded.duration > 0 THEN excluded.duration ELSE song.duration END,
            thumbnailUrl = COALESCE(excluded.thumbnailUrl, song.thumbnailUrl),
            albumId = COALESCE(excluded.albumId, song.albumId),
            albumName = COALESCE(excluded.albumName, song.albumName),
            explicit = excluded.explicit OR song.explicit,
            explicitness = COALESCE(excluded.explicitness, song.explicitness),
            libraryAddToken = COALESCE(excluded.libraryAddToken, song.libraryAddToken),
            libraryRemoveToken = COALESCE(excluded.libraryRemoveToken, song.libraryRemoveToken),
            isUnavailable = excluded.isUnavailable",
        params![
            song.id.as_str(),
            &song.title,
            song.overrides.custom_title.as_deref(),
            song.overrides.custom_artist.as_deref(),
            song.duration_secs.unwrap_or(-1),
            song.thumbnail.as_deref(),
            song.album.as_ref().and_then(|a| a.id.as_ref()).map(BrowseId::as_str),
            song.album.as_ref().map(|a| a.name.as_str()),
            i64::from(song.is_explicit),
            song.year,
            song.library_added_at,
            i64::from(song.is_local),
            song.library_add_token.as_deref(),
            song.library_remove_token.as_deref(),
            i64::from(song.downloaded_at.is_some()),
            i64::from(song.is_uploaded),
            i64::from(song.is_video_song()),
            i64::from(song.is_podcast()),
            song.resume.position_ms,
            song.upload_entity_id.as_deref(),
            song.explicitness.map(i64::from),
            i64::from(song.is_unavailable),
        ],
    )
    .map_err(|e| storage_err("upsert_song", e))?;

    for (pos, artist) in song.artists.iter().enumerate() {
        let artist_id = artist
            .id
            .as_ref()
            .map(ChannelId::as_str)
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("LA:{}", artist.name));
        tx.execute(
            "INSERT INTO artist (id, name, thumbnailUrl, channelId, lastUpdateTime, isLocal)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(id) DO UPDATE SET name = excluded.name, thumbnailUrl = COALESCE(excluded.thumbnailUrl, artist.thumbnailUrl)",
            params![
                artist_id,
                artist.name,
                artist.thumbnail.as_deref(),
                artist.id.as_ref().map(ChannelId::as_str),
                now_ms,
                i64::from(artist.id.is_none()),
            ],
        )
        .map_err(|e| storage_err("upsert artist", e))?;

        tx.execute(
            "INSERT INTO song_artist_map (songId, artistId, position) VALUES (?1, ?2, ?3)
             ON CONFLICT(songId, artistId) DO UPDATE SET position = excluded.position",
            params![song.id.as_str(), artist_id, pos as i32],
        )
        .map_err(|e| storage_err("upsert song_artist_map", e))?;
    }
    Ok(())
}

fn get_song_on_conn(conn: &rusqlite::Connection, id: &VideoId) -> MetroResult<Option<SongItem>> {
    let row = conn
        .query_row(
            "SELECT id, title, customTitle, customArtist, duration, thumbnailUrl, albumId, albumName,
                    explicit, year, libraryAddToken, libraryRemoveToken, isLocal, isUploaded, isVideo,
                    isEpisode, playbackPosition, uploadEntityId, explicitness, isUnavailable, inLibrary
             FROM song WHERE id = ?1",
            params![id.as_str()],
            |r| {
                let explicitness: Option<i64> = r.get(18)?;
                let duration: i64 = r.get(4)?;
                let album_id: Option<String> = r.get(6)?;
                let album_name: Option<String> = r.get(7)?;
                let is_episode = r.get::<_, i64>(15)? != 0;
                let is_video = r.get::<_, i64>(14)? != 0;
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    duration,
                    r.get::<_, Option<String>>(5)?,
                    album_id,
                    album_name,
                    r.get::<_, i64>(8)? != 0,
                    r.get::<_, Option<i32>>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, i64>(12)? != 0,
                    r.get::<_, i64>(13)? != 0,
                    is_video,
                    is_episode,
                    r.get::<_, Option<i64>>(16)?,
                    r.get::<_, Option<String>>(17)?,
                    explicitness.map(|v| v != 0),
                    r.get::<_, i64>(19)? != 0,
                    r.get::<_, Option<i64>>(20)?,
                ))
            },
        )
        .optional()
        .map_err(|e| storage_err("get_song", e))?;

    let Some(r) = row else {
        return Ok(None);
    };

    let mut stmt = conn
        .prepare(
            "SELECT a.id, a.name, a.thumbnailUrl, a.isLocal
             FROM song_artist_map m JOIN artist a ON a.id = m.artistId
             WHERE m.songId = ?1 ORDER BY m.position ASC",
        )
        .map_err(|e| storage_err("prepare song artists", e))?;
    let artists = stmt
        .query_map(params![id.as_str()], |a| {
            let aid: String = a.get(0)?;
            let is_local = a.get::<_, i64>(3)? != 0;
            Ok(ArtistTiny {
                id: if is_local {
                    None
                } else {
                    ChannelId::new(aid).ok()
                },
                name: a.get(1)?,
                thumbnail: a.get(2)?,
            })
        })
        .map_err(|e| storage_err("query song artists", e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| storage_err("collect song artists", e))?;

    let album = r.7.map(|name| AlbumTiny {
        id: r.6.and_then(|aid| BrowseId::new(aid).ok()),
        name,
    });
    let mv_type = if r.15 {
        Some("MUSIC_VIDEO_TYPE_PODCAST_EPISODE".to_owned())
    } else if r.14 {
        Some("MUSIC_VIDEO_TYPE_VIDEO".to_owned())
    } else if r.13 {
        Some("MUSIC_VIDEO_TYPE_PRIVATELY_OWNED_TRACK".to_owned())
    } else {
        None
    };

    Ok(Some(SongItem {
        id: VideoId::new(r.0)?,
        title: r.1,
        thumbnail: r.5,
        artists,
        album,
        duration_secs: (r.4 > 0).then_some(r.4),
        is_explicit: r.8,
        explicitness: r.18,
        endpoint_params: None,
        library_add_token: r.10,
        library_remove_token: r.11,
        music_video_type: mv_type,
        is_uploaded: r.13,
        is_local: r.12,
        upload_entity_id: r.17,
        occurrence: PlaylistOccurrence::default(),
        podcast_id: None,
        year: r.9,
        track_number: None,
        total_track_count: None,
        genre: None,
        queue_source_title: None,
        play_count_text: None,
        is_new: false,
        overrides: MetadataOverrides {
            custom_title: r.2,
            custom_artist: r.3,
            canonical_title: None,
            canonical_artists: None,
        },
        original_queue_item_id: None,
        library_added_at: r.20,
        library_updated_at: None,
        resume: PlaybackResume {
            position_ms: r.16,
            progress_percent: None,
        },
        is_unavailable: r.19,
        downloaded_at: None,
    }))
}

fn get_lyrics_on_conn(conn: &rusqlite::Connection, id: &str) -> MetroResult<Option<LyricsRecord>> {
    conn.query_row(
        "SELECT id, lyrics, provider, translatedLyrics, translationLanguage, translationMode,
                translationSourceHash, translationConfigKey, translationNotNeeded, offsetMs,
                isUserSelected, isLegacyProtected, userLyrics, userLyricsDraft,
                stashedUserLyrics, stashedUserLyricsDraft, missLookupKey, missExpiresAt
         FROM lyrics WHERE id = ?1",
        params![id],
        |r| {
            Ok(LyricsRecord {
                id: r.get(0)?,
                lyrics: r.get(1)?,
                provider: r.get(2)?,
                translated_lyrics: r.get(3)?,
                translation_language: r.get(4)?,
                translation_mode: r.get(5)?,
                translation_source_hash: r.get(6)?,
                translation_config_key: r.get(7)?,
                translation_not_needed: r.get::<_, i64>(8)? != 0,
                offset_ms: r.get(9)?,
                is_user_selected: r.get::<_, i64>(10)? != 0,
                is_legacy_protected: r.get::<_, i64>(11)? != 0,
                user_lyrics: r.get(12)?,
                user_lyrics_draft: r.get(13)?,
                stashed_user_lyrics: r.get(14)?,
                stashed_user_lyrics_draft: r.get(15)?,
                miss_lookup_key: r.get(16)?,
                miss_expires_at: r.get(17)?,
            })
        },
    )
    .optional()
    .map_err(|e| storage_err("get_lyrics", e))
}

fn recompact_playlist_positions(
    tx: &rusqlite::Connection,
    playlist_id: &PlaylistId,
) -> MetroResult<()> {
    let mut stmt = tx
        .prepare(
            "SELECT id FROM playlist_song_map WHERE playlistId = ?1 ORDER BY position ASC, id ASC",
        )
        .map_err(|e| storage_err("prepare recompact", e))?;
    let ids = stmt
        .query_map(params![playlist_id.as_str()], |r| r.get::<_, i64>(0))
        .map_err(|e| storage_err("query recompact", e))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| storage_err("collect recompact", e))?;

    for (pos, id) in ids.into_iter().enumerate() {
        tx.execute(
            "UPDATE playlist_song_map SET position = ?1 WHERE id = ?2",
            params![pos as i32, id],
        )
        .map_err(|e| storage_err("update position", e))?;
    }
    Ok(())
}

fn list_speed_dial_on_conn(conn: &rusqlite::Connection) -> MetroResult<Vec<SpeedDialRecord>> {
    let mut stmt = conn
        .prepare(
            "SELECT id, secondaryId, title, subtitle, subtitleIds, thumbnailUrl, type, explicit, `index`, createDate, albumId, albumName, musicVideoType, explicitness
             FROM speed_dial ORDER BY `index` ASC, createDate ASC, id ASC",
        )
        .map_err(|e| storage_err("list_speed_dial", e))?;
    let rows = stmt
        .query_map([], |r| {
            Ok(SpeedDialRecord {
                id: r.get(0)?,
                secondary_id: r.get(1)?,
                title: r.get(2)?,
                subtitle: r.get(3)?,
                subtitle_ids: r.get(4)?,
                thumbnail_url: r.get(5)?,
                kind: r.get(6)?,
                explicit: r.get::<_, i64>(7)? != 0,
                index: r.get(8)?,
                create_date: r.get(9)?,
                album_id: r.get(10)?,
                album_name: r.get(11)?,
                music_video_type: r.get(12)?,
                explicitness: r.get(13)?,
            })
        })
        .map_err(|e| storage_err("query speed_dial", e))?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|e| storage_err("collect speed_dial", e))
}

fn write_speed_dial_order(tx: &rusqlite::Connection, items: &[SpeedDialRecord]) -> MetroResult<()> {
    tx.execute("DELETE FROM speed_dial", [])
        .map_err(|e| storage_err("clear speed_dial", e))?;
    for (idx, item) in items.iter().enumerate() {
        tx.execute(
            "INSERT INTO speed_dial (id, secondaryId, title, subtitle, subtitleIds, thumbnailUrl, type, explicit, `index`, createDate, albumId, albumName, musicVideoType, explicitness)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            params![
                item.id,
                item.secondary_id,
                item.title,
                item.subtitle,
                item.subtitle_ids,
                item.thumbnail_url,
                item.kind,
                i64::from(item.explicit),
                idx as i32,
                item.create_date,
                item.album_id,
                item.album_name,
                item.music_video_type,
                item.explicitness,
            ],
        )
        .map_err(|e| storage_err("insert speed_dial", e))?;
    }
    Ok(())
}

pub(crate) fn utc_year_month(epoch_ms: i64) -> (i32, i32) {
    let days = epoch_ms.div_euclid(86_400_000);
    let mut year = 1970i32;
    let mut rem = days;
    loop {
        let days_in_year = if is_leap(year) { 366 } else { 365 };
        if rem >= days_in_year {
            rem -= days_in_year;
            year += 1;
        } else if rem < 0 {
            year -= 1;
            rem += if is_leap(year) { 366 } else { 365 };
        } else {
            break;
        }
    }
    let months: [i64; 12] = if is_leap(year) {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };
    for (idx, &len) in months.iter().enumerate() {
        if rem < len {
            return (year, (idx + 1) as i32);
        }
        rem -= len;
    }
    (year, 12)
}

fn is_leap(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}
