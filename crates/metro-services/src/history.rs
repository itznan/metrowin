use metro_core::{
    HistoryCursor, HistoryEventRecord, HistoryPlayInput, HistoryStatsSnapshot, HistorySyncOutcome,
    MetroDb, MetroError, MetroResult, RemoteHistoryEntryInput, SongTotals, VideoId,
};
use metro_yt::InnerTubeClient;
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// Application service managing local play history, immutable snapshots,
/// YouTube history sync conflict preservation, and listening statistics.
#[derive(Clone)]
pub struct HistoryService {
    db: MetroDb,
    client: Option<Arc<InnerTubeClient>>,
    sync_lock: Arc<Mutex<()>>,
}

impl std::fmt::Debug for HistoryService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HistoryService")
            .field("has_remote_client", &self.client.is_some())
            .finish_non_exhaustive()
    }
}

impl HistoryService {
    pub fn new(db: MetroDb, client: Option<Arc<InnerTubeClient>>) -> Self {
        Self {
            db,
            client,
            sync_lock: Arc::new(Mutex::new(())),
        }
    }

    async fn run_db<T, F>(&self, f: F) -> MetroResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&MetroDb) -> MetroResult<T> + Send + 'static,
    {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || f(&db))
            .await
            .map_err(|e| MetroError::Storage(format!("history db task failed: {e}")))?
    }

    pub async fn record_play(&self, input: HistoryPlayInput) -> MetroResult<i64> {
        self.run_db(move |db| db.record_play(&input)).await
    }

    pub async fn recent_history(&self, limit: usize) -> MetroResult<Vec<HistoryEventRecord>> {
        self.run_db(move |db| db.recent_history(limit)).await
    }

    pub async fn list_history_page(
        &self,
        limit: usize,
        since_ms: Option<i64>,
        until_ms: Option<i64>,
        before: Option<HistoryCursor>,
    ) -> MetroResult<Vec<HistoryEventRecord>> {
        self.run_db(move |db| db.list_history_page(limit, since_ms, until_ms, before))
            .await
    }

    pub async fn song_listening_totals(&self, song_id: VideoId) -> MetroResult<SongTotals> {
        self.run_db(move |db| db.song_listening_totals(&song_id))
            .await
    }

    /// Deletes local history entries and optionally dispatches remote token removals beforehand.
    pub async fn delete_history_entries(
        &self,
        ids: Vec<i64>,
        remove_remote: bool,
        cancel: &CancellationToken,
    ) -> MetroResult<Vec<String>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        if cancel.is_cancelled() {
            return Err(MetroError::Cancelled);
        }
        if remove_remote && let Some(ref client) = self.client {
            let preview_ids = ids.clone();
            let tokens: Vec<String> = self
                .run_db(move |db| db.history_feedback_tokens(&preview_ids))
                .await?;
            if !tokens.is_empty() {
                client.remove_history_items(&tokens, cancel).await?;
            }
        }
        self.run_db(move |db| db.delete_history_entries(&ids)).await
    }

    /// Reconciles remote YouTube history transactionally while honoring cancellation
    /// and never overwriting locally measured timestamps or playtime.
    pub async fn sync_remote_history(
        &self,
        entries: Vec<RemoteHistoryEntryInput>,
        account_key: Option<String>,
        local_tz_offset_secs: i32,
        cancel: &CancellationToken,
    ) -> MetroResult<HistorySyncOutcome> {
        let _guard = self.sync_lock.lock().await;
        if cancel.is_cancelled() {
            return Err(MetroError::Cancelled);
        }
        self.run_db(move |db| {
            db.sync_remote_youtube_history(&entries, account_key.as_deref(), local_tz_offset_secs)
        })
        .await
    }

    pub async fn statistics_snapshot(
        &self,
        since_ms: i64,
        until_ms: i64,
        blocked_song_ids: HashSet<String>,
        blocked_artist_names: HashSet<String>,
        blocked_artist_ids: HashSet<String>,
        local_tz_offset_secs: i32,
    ) -> MetroResult<HistoryStatsSnapshot> {
        self.run_db(move |db| {
            db.history_statistics_snapshot(
                since_ms,
                until_ms,
                &blocked_song_ids,
                &blocked_artist_names,
                &blocked_artist_ids,
                local_tz_offset_secs,
            )
        })
        .await
    }

    pub async fn refresh_history_playlists(
        &self,
        now_ms: i64,
        enabled: bool,
        weekly_title: String,
        monthly_title: String,
    ) -> MetroResult<()> {
        self.run_db(move |db| {
            db.refresh_history_playlists(now_ms, enabled, &weekly_title, &monthly_title)
        })
        .await
    }
}
