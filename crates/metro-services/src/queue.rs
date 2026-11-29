use metro_core::{
    MetroError, MetroResult, QueuePositionCheckpoint, QueueRepeatMode, QueueStateSnapshot,
    SettingsStore, SongItem,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Manages revision-bound queue snapshots and position checkpoints so torn/interrupted
/// writes or stale revisions never splice mismatched positions onto queue state.
pub struct QueueService {
    settings: Arc<Mutex<SettingsStore>>,
    seq: AtomicU64,
    last_revision: Mutex<Option<String>>,
}

impl std::fmt::Debug for QueueService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QueueService").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Default)]
pub struct QueueRadioContext {
    pub queue_title: Option<String>,
    pub radio_seed_song_id: Option<String>,
    pub radio_playlist_id: Option<String>,
    pub radio_params: Option<String>,
}

impl QueueService {
    pub fn new(settings: Arc<Mutex<SettingsStore>>) -> Self {
        Self {
            settings,
            seq: AtomicU64::new(1),
            last_revision: Mutex::new(None),
        }
    }

    fn next_revision(&self) -> String {
        let n = self.seq.fetch_add(1, Ordering::Relaxed);
        format!("qrev-{}-{n}", std::process::id())
    }

    /// Commits a full queue snapshot and its initial position checkpoint cleanly.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_queue_state(
        &self,
        original_items: &[SongItem],
        original_indices: Vec<usize>,
        current_index: Option<usize>,
        is_shuffled: bool,
        position_ms: i64,
        repeat_mode: QueueRepeatMode,
        radio: QueueRadioContext,
    ) -> MetroResult<QueueStateSnapshot> {
        if current_index.is_some_and(|i| i >= original_indices.len()) {
            return Err(MetroError::InvalidInput(
                "current_index exceeds displayed queue length".to_owned(),
            ));
        }
        let rev = self.next_revision();
        let mut snap = QueueStateSnapshot::from_items(
            rev.clone(),
            original_items,
            original_indices,
            current_index,
            is_shuffled,
            position_ms,
            repeat_mode,
        );
        snap.queue_title = radio.queue_title;
        snap.radio_seed_song_id = radio.radio_seed_song_id;
        snap.radio_playlist_id = radio.radio_playlist_id;
        snap.radio_params = radio.radio_params;

        let store = self
            .settings
            .lock()
            .map_err(|_| MetroError::Storage("settings store lock poisoned".to_owned()))?;
        store.save_split_queue_state(Some(&snap))?;
        store.save_split_queue_position(&QueuePositionCheckpoint {
            revision: rev.clone(),
            position_ms: position_ms.max(0),
            current_index,
            repeat_mode,
        })?;
        *self
            .last_revision
            .lock()
            .map_err(|_| MetroError::Storage("revision lock poisoned".to_owned()))? = Some(rev);
        Ok(snap)
    }

    /// Updates only the lightweight position checkpoint, failing if `revision` does not match
    /// the persisted queue snapshot.
    pub fn update_position(
        &self,
        revision: &str,
        position_ms: i64,
        current_index: Option<usize>,
        repeat_mode: QueueRepeatMode,
    ) -> MetroResult<()> {
        let cp = QueuePositionCheckpoint {
            revision: revision.to_owned(),
            position_ms: position_ms.max(0),
            current_index,
            repeat_mode,
        };
        let store = self
            .settings
            .lock()
            .map_err(|_| MetroError::Storage("settings store lock poisoned".to_owned()))?;
        store.save_split_queue_position(&cp)
    }

    pub fn restore(&self) -> MetroResult<Option<QueueStateSnapshot>> {
        let store = self
            .settings
            .lock()
            .map_err(|_| MetroError::Storage("settings store lock poisoned".to_owned()))?;
        let loaded = store.load_split_queue_state()?;
        if let Some(ref snap) = loaded {
            *self
                .last_revision
                .lock()
                .map_err(|_| MetroError::Storage("revision lock poisoned".to_owned()))? =
                Some(snap.revision.clone());
        }
        Ok(loaded)
    }

    pub fn clear(&self) -> MetroResult<()> {
        let store = self
            .settings
            .lock()
            .map_err(|_| MetroError::Storage("settings store lock poisoned".to_owned()))?;
        store.save_split_queue_state(None)?;
        *self
            .last_revision
            .lock()
            .map_err(|_| MetroError::Storage("revision lock poisoned".to_owned()))? = None;
        Ok(())
    }

    pub fn active_revision(&self) -> Option<String> {
        self.last_revision.lock().ok().and_then(|g| g.clone())
    }
}
