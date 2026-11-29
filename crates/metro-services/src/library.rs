use metro_core::fs_util::now_epoch_ms;
use metro_core::{
    AlbumItem, AlbumPage, ArtistItem, BrowseId, ChannelId, LocalDbKey, MediaItem, MetroDb,
    MetroError, MetroResult, PageCompletion, PlaylistId, PlaylistItem, PlaylistOccurrenceId,
    SongItem, VideoId,
};
use metro_yt::InnerTubeClient;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

const DELETION_SUPPRESSION_TIMEOUT_MS: i64 = 10 * 60 * 1000;

/// Suppresses deleted remote items from reappearing during background sync (`LibraryDeletionTracker.kt`).
#[derive(Debug, Default)]
pub struct LibraryDeletionTracker {
    deleted: StdMutex<HashMap<String, i64>>,
}

impl LibraryDeletionTracker {
    pub fn track_deleted_playlist(&self, id: &str, now_ms: i64) {
        let key = format!("playlist:{}", id.strip_prefix("VL").unwrap_or(id));
        self.deleted
            .lock()
            .expect("deletion tracker poisoned")
            .insert(key, now_ms);
    }

    pub fn track_deleted_song(&self, id: &VideoId, now_ms: i64) {
        self.deleted
            .lock()
            .expect("deletion tracker poisoned")
            .insert(format!("song:{}", id.as_str()), now_ms);
    }

    pub fn is_deleted(&self, key: &str, now_ms: i64) -> bool {
        let mut g = self.deleted.lock().expect("deletion tracker poisoned");
        let Some(&ts) = g.get(key) else {
            return false;
        };
        if now_ms - ts > DELETION_SUPPRESSION_TIMEOUT_MS {
            g.remove(key);
            false
        } else {
            true
        }
    }

    pub fn reconcile(&self, current_remote_keys: &HashSet<String>) {
        let mut g = self.deleted.lock().expect("deletion tracker poisoned");
        g.retain(|k, _| current_remote_keys.contains(k));
    }
}

/// Tracks recent explicit bookmark/unbookmark mutations per account to avoid sync overwrite races.
#[derive(Debug, Default)]
pub struct BookmarkMutationTracker {
    state: StdMutex<BookmarkState>,
}

#[derive(Debug, Default)]
struct BookmarkState {
    revision: u64,
    choices: HashMap<String, HashMap<String, (u64, bool)>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BookmarkSnapshot {
    pub account_key: String,
    pub revision: u64,
}

impl BookmarkMutationTracker {
    pub fn capture(&self, account_key: impl Into<String>) -> BookmarkSnapshot {
        let g = self.state.lock().expect("bookmark tracker poisoned");
        BookmarkSnapshot {
            account_key: account_key.into(),
            revision: g.revision,
        }
    }

    pub fn record(&self, account_key: impl Into<String>, key: impl Into<String>, bookmarked: bool) {
        let mut g = self.state.lock().expect("bookmark tracker poisoned");
        g.revision = g.revision.saturating_add(1);
        let rev = g.revision;
        g.choices
            .entry(account_key.into())
            .or_default()
            .insert(key.into(), (rev, bookmarked));
    }

    pub fn preserve_keys_since(&self, snap: &BookmarkSnapshot) -> HashSet<String> {
        let g = self.state.lock().expect("bookmark tracker poisoned");
        g.choices
            .get(&snap.account_key)
            .map(|map| {
                map.iter()
                    .filter(|&(_, &(rev, bookmarked))| rev > snap.revision && !bookmarked)
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Default)]
pub struct RemoteLibraryBatch {
    pub songs: Vec<SongItem>,
    pub albums: Vec<AlbumItem>,
    pub artists: Vec<ArtistItem>,
    pub playlists: Vec<(PlaylistItem, Vec<SongItem>, bool)>,
}

/// Application service for local library CRUD, playlists, offline snapshots, and safe remote sync.
#[derive(Clone)]
pub struct LibraryService {
    db: MetroDb,
    client: Option<Arc<InnerTubeClient>>,
    deletions: Arc<LibraryDeletionTracker>,
    bookmarks: Arc<BookmarkMutationTracker>,
    sync_lock: Arc<Mutex<()>>,
}

impl std::fmt::Debug for LibraryService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LibraryService")
            .field("has_remote_client", &self.client.is_some())
            .finish_non_exhaustive()
    }
}

impl LibraryService {
    pub fn new(db: MetroDb, client: Option<Arc<InnerTubeClient>>) -> Self {
        Self {
            db,
            client,
            deletions: Arc::new(LibraryDeletionTracker::default()),
            bookmarks: Arc::new(BookmarkMutationTracker::default()),
            sync_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn deletions(&self) -> &LibraryDeletionTracker {
        &self.deletions
    }

    pub fn bookmarks(&self) -> &BookmarkMutationTracker {
        &self.bookmarks
    }

    async fn run_db<T, F>(&self, f: F) -> MetroResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&MetroDb) -> MetroResult<T> + Send + 'static,
    {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || f(&db))
            .await
            .map_err(|e| MetroError::Storage(format!("library db task failed: {e}")))?
    }

    pub async fn upsert_song(&self, song: SongItem) -> MetroResult<()> {
        self.run_db(move |db| db.upsert_song(&song)).await
    }

    pub async fn get_song(&self, id: VideoId) -> MetroResult<Option<SongItem>> {
        self.run_db(move |db| db.get_song(&id)).await
    }

    pub async fn update_song_custom_metadata(
        &self,
        id: VideoId,
        custom_title: Option<String>,
        custom_artist: Option<String>,
    ) -> MetroResult<bool> {
        self.run_db(move |db| {
            db.update_song_custom_metadata(&id, custom_title.as_deref(), custom_artist.as_deref())
        })
        .await
    }

    pub async fn set_song_liked(&self, id: VideoId, liked: bool) -> MetroResult<bool> {
        self.run_db(move |db| db.set_song_liked(&id, liked)).await
    }

    pub async fn set_song_in_library(
        &self,
        account_key: String,
        id: VideoId,
        in_library: bool,
    ) -> MetroResult<bool> {
        if !in_library {
            self.bookmarks
                .record(account_key, format!("song:{}", id.as_str()), false);
        } else {
            self.bookmarks
                .record(account_key, format!("song:{}", id.as_str()), true);
        }
        self.run_db(move |db| db.set_song_in_library(&id, in_library))
            .await
    }

    pub async fn delete_song(&self, id: VideoId) -> MetroResult<bool> {
        self.deletions.track_deleted_song(&id, now_epoch_ms());
        self.run_db(move |db| db.delete_song(&id)).await
    }

    pub async fn list_library_songs(&self) -> MetroResult<Vec<SongItem>> {
        self.run_db(|db| db.list_library_songs()).await
    }

    pub async fn list_liked_songs(&self) -> MetroResult<Vec<SongItem>> {
        self.run_db(|db| db.list_liked_songs()).await
    }

    pub async fn set_song_playback_position(
        &self,
        id: VideoId,
        position_ms: Option<i64>,
    ) -> MetroResult<bool> {
        self.run_db(move |db| db.set_song_playback_position(&id, position_ms))
            .await
    }

    pub async fn upsert_artist(
        &self,
        artist: ArtistItem,
        bookmarked: Option<bool>,
    ) -> MetroResult<()> {
        self.run_db(move |db| db.upsert_artist(&artist, bookmarked))
            .await
    }

    pub async fn set_artist_bookmarked(
        &self,
        account_key: String,
        id: ChannelId,
        bookmarked: bool,
    ) -> MetroResult<bool> {
        self.bookmarks
            .record(account_key, format!("artist:{}", id.as_str()), bookmarked);
        self.run_db(move |db| db.set_artist_bookmarked(&id, bookmarked))
            .await
    }

    pub async fn list_bookmarked_artists(&self) -> MetroResult<Vec<ArtistItem>> {
        self.run_db(|db| db.list_bookmarked_artists()).await
    }

    pub async fn set_album_bookmarked(
        &self,
        account_key: String,
        id: BrowseId,
        bookmarked: bool,
    ) -> MetroResult<bool> {
        self.bookmarks
            .record(account_key, format!("album:{}", id.as_str()), bookmarked);
        self.run_db(move |db| db.set_album_bookmarked(&id, bookmarked))
            .await
    }

    pub async fn list_bookmarked_albums(&self) -> MetroResult<Vec<AlbumItem>> {
        self.run_db(|db| db.list_bookmarked_albums()).await
    }

    pub async fn store_album_page(
        &self,
        page: AlbumPage,
        incremental_songs: Option<Vec<SongItem>>,
        is_complete: bool,
        has_header_metadata: bool,
    ) -> MetroResult<bool> {
        self.run_db(move |db| {
            db.store_album_page(
                &page,
                incremental_songs.as_deref(),
                is_complete,
                has_header_metadata,
            )
        })
        .await
    }

    /// Loads an album remotely when online and persists complete pages atomically without overwriting
    /// existing complete snapshots with partial responses; falls back to offline DB when offline.
    pub async fn load_album_with_offline_fallback(
        &self,
        album_id: &BrowseId,
        require_complete_offline: bool,
        cancel: &CancellationToken,
    ) -> MetroResult<AlbumPage> {
        if cancel.is_cancelled() {
            return Err(MetroError::Cancelled);
        }
        if let Some(ref client) = self.client {
            match client.get_album(album_id, true, cancel).await {
                Ok(page) => {
                    let is_complete = page.album.song_count.is_none_or(|expected| {
                        expected <= 0 || page.songs.len() >= expected as usize
                    });
                    let to_store = page.clone();
                    let _ = self
                        .run_db(move |db| db.store_album_page(&to_store, None, is_complete, true))
                        .await?;
                    return Ok(page);
                }
                Err(MetroError::Cancelled) => return Err(MetroError::Cancelled),
                Err(err) if err.is_retryable() || matches!(err, MetroError::Transport { .. }) => {
                    tracing::debug!(error = %err, "remote album fetch unavailable, trying offline cache");
                }
                Err(err) => return Err(err),
            }
        }
        let aid = album_id.clone();
        self.run_db(move |db| db.load_offline_album(&aid, None, require_complete_offline))
            .await?
            .ok_or_else(|| MetroError::Unavailable(format!("offline album {album_id} unavailable")))
    }

    pub async fn create_local_playlist(
        &self,
        id: PlaylistId,
        name: String,
        description: Option<String>,
    ) -> MetroResult<()> {
        self.run_db(move |db| db.create_local_playlist(&id, &name, description.as_deref()))
            .await
    }

    pub async fn append_playlist_songs(
        &self,
        playlist_id: PlaylistId,
        songs: Vec<(SongItem, Option<PlaylistOccurrenceId>)>,
    ) -> MetroResult<Vec<LocalDbKey>> {
        self.run_db(move |db| db.append_playlist_songs(&playlist_id, &songs))
            .await
    }

    pub async fn list_playlist_songs(&self, playlist_id: PlaylistId) -> MetroResult<Vec<SongItem>> {
        self.run_db(move |db| db.list_playlist_songs(&playlist_id))
            .await
    }

    pub async fn remove_playlist_occurrence(
        &self,
        playlist_id: PlaylistId,
        mapping_id: LocalDbKey,
    ) -> MetroResult<bool> {
        self.run_db(move |db| db.remove_playlist_occurrence(&playlist_id, mapping_id))
            .await
    }

    pub async fn move_playlist_occurrence(
        &self,
        playlist_id: PlaylistId,
        mapping_id: LocalDbKey,
        successor_mapping_id: Option<LocalDbKey>,
    ) -> MetroResult<()> {
        self.run_db(move |db| {
            db.move_playlist_occurrence(&playlist_id, mapping_id, successor_mapping_id)
        })
        .await
    }

    pub async fn update_playlist_metadata(
        &self,
        playlist_id: PlaylistId,
        name: String,
        description: Option<String>,
        custom_thumbnail_url: Option<String>,
    ) -> MetroResult<bool> {
        self.run_db(move |db| {
            db.update_playlist_metadata(
                &playlist_id,
                &name,
                description.as_deref(),
                custom_thumbnail_url.as_deref(),
            )
        })
        .await
    }

    pub async fn set_playlist_bookmarked(
        &self,
        account_key: String,
        id: PlaylistId,
        playlist: PlaylistItem,
        bookmarked: bool,
    ) -> MetroResult<()> {
        let stripped = id.as_str().strip_prefix("VL").unwrap_or(id.as_str());
        self.bookmarks
            .record(account_key, format!("playlist:{stripped}"), bookmarked);
        self.run_db(move |db| db.set_playlist_bookmarked(&id, &playlist, bookmarked))
            .await
    }

    pub async fn list_bookmarked_playlists(&self) -> MetroResult<Vec<PlaylistItem>> {
        self.run_db(|db| db.list_bookmarked_playlists()).await
    }

    pub async fn delete_playlist(&self, playlist_id: PlaylistId) -> MetroResult<bool> {
        self.deletions
            .track_deleted_playlist(playlist_id.as_str(), now_epoch_ms());
        self.run_db(move |db| db.delete_playlist(&playlist_id))
            .await
    }

    /// Loads a remote playlist through pagination and only replaces local cache when pagination
    /// completed cleanly (`PageCompletion::Complete`). Incomplete pages never clobber complete local state.
    pub async fn load_playlist_with_offline_fallback(
        &self,
        playlist_id: &PlaylistId,
        cancel: &CancellationToken,
    ) -> MetroResult<(PlaylistItem, Vec<SongItem>, bool)> {
        if cancel.is_cancelled() {
            return Err(MetroError::Cancelled);
        }
        if let Some(ref client) = self.client {
            match client.get_playlist_page(playlist_id, cancel).await {
                Ok((header, mut page)) => {
                    while matches!(page.completion, PageCompletion::HasMore { .. }) {
                        if cancel.is_cancelled() {
                            return Err(MetroError::Cancelled);
                        }
                        if !client
                            .continue_playlist_page(&mut page, playlist_id, cancel)
                            .await?
                        {
                            break;
                        }
                    }
                    let is_complete = matches!(page.completion, PageCompletion::Complete);
                    let pid = playlist_id.clone();
                    let hdr_c = header.clone();
                    let songs_c = page.items.clone();
                    let _ = self
                        .run_db(move |db| {
                            db.cache_remote_playlist(&pid, &hdr_c, &songs_c, is_complete)
                        })
                        .await?;
                    return Ok((header, page.items, is_complete));
                }
                Err(MetroError::Cancelled) => return Err(MetroError::Cancelled),
                Err(err) if err.is_retryable() || matches!(err, MetroError::Transport { .. }) => {
                    tracing::debug!(error = %err, "remote playlist unavailable, trying offline cache");
                }
                Err(err) => return Err(err),
            }
        }
        let pid = playlist_id.clone();
        let (header, songs) = self
            .run_db(move |db| db.cached_remote_playlist_if_complete(&pid))
            .await?
            .ok_or_else(|| {
                MetroError::Unavailable(format!(
                    "offline playlist {playlist_id} incomplete/missing"
                ))
            })?;
        Ok((header, songs, true))
    }

    pub async fn add_search_history(&self, query: String) -> MetroResult<bool> {
        self.run_db(move |db| db.add_search_history(&query)).await
    }

    pub async fn list_search_history(&self, limit: usize) -> MetroResult<Vec<String>> {
        self.run_db(move |db| db.list_search_history(limit)).await
    }

    pub async fn remove_search_history(&self, query: String) -> MetroResult<bool> {
        self.run_db(move |db| db.remove_search_history(&query))
            .await
    }

    pub async fn clear_search_history(&self) -> MetroResult<usize> {
        self.run_db(|db| db.clear_search_history()).await
    }

    pub async fn search_offline_media(
        &self,
        query: String,
        available_song_ids: Option<HashSet<VideoId>>,
    ) -> MetroResult<Vec<MediaItem>> {
        self.run_db(move |db| db.search_offline_media(&query, available_song_ids.as_ref()))
            .await
    }

    /// Synchronizes remote library collections transactionally with cancellation checks,
    /// suppression of recently deleted items, and bookmark-removal conflict protection.
    pub async fn sync_remote_library(
        &self,
        account_key: &str,
        batch: RemoteLibraryBatch,
        cancel: &CancellationToken,
    ) -> MetroResult<()> {
        let snap = self.bookmarks.capture(account_key);
        self.sync_remote_library_with_snapshot(&snap, batch, cancel)
            .await
    }

    pub async fn sync_remote_library_with_snapshot(
        &self,
        snap: &BookmarkSnapshot,
        batch: RemoteLibraryBatch,
        cancel: &CancellationToken,
    ) -> MetroResult<()> {
        let _guard = self.sync_lock.lock().await;
        if cancel.is_cancelled() {
            return Err(MetroError::Cancelled);
        }
        let now = now_epoch_ms();
        let preserve_keys = self.bookmarks.preserve_keys_since(snap);

        let songs: Vec<SongItem> = batch
            .songs
            .into_iter()
            .filter(|s| {
                !self
                    .deletions
                    .is_deleted(&format!("song:{}", s.id.as_str()), now)
            })
            .collect();
        let albums = batch.albums;
        let artists = batch.artists;
        let playlists: Vec<(PlaylistItem, Vec<SongItem>, bool)> = batch
            .playlists
            .into_iter()
            .filter(|(pl, _, _)| {
                let key = format!(
                    "playlist:{}",
                    pl.id.as_str().strip_prefix("VL").unwrap_or(pl.id.as_str())
                );
                !self.deletions.is_deleted(&key, now) && !preserve_keys.contains(&key)
            })
            .collect();

        if cancel.is_cancelled() {
            return Err(MetroError::Cancelled);
        }

        self.run_db(move |db| {
            db.sync_remote_library_items(&songs, &albums, &artists, now, &preserve_keys)?;
            for (pl, pl_songs, complete) in playlists {
                let _ = db.cache_remote_playlist(&pl.id, &pl, &pl_songs, complete)?;
            }
            Ok(())
        })
        .await
    }
}
