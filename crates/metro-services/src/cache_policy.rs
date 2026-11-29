use metro_core::{CachedAudioRecord, MetroDb, MetroError, MetroResult, VideoId};
use serde::{Deserialize, Serialize};

pub const SONG_CACHE_LIMITS_MB: &[i32] = &[0, 128, 256, 512, 1024, 2048, 4096, 8192, 16384];
const IMAGE_CACHE_PRESET_LIMITS_MB: &[i32] = &[0, 128, 256, 512, 1024, 2048, 4096, 8192];
pub const MINIMUM_AUDIO_BYTES: i64 = 1_024;
pub const QUARANTINED_DOWNLOAD_LOCATION: &str = "QUARANTINED_DOWNLOAD";
pub const KIND_CACHE: &str = "CACHE";
pub const KIND_DOWNLOAD: &str = "DOWNLOAD";

/// Computes effective audio cache budget (`AudioCacheBudget.kt`).
pub fn audio_cache_budget(
    configured_bytes: i64,
    cached_bytes: i64,
    usable_bytes: i64,
    reserve_bytes: i64,
    additional_temporary_bytes: i64,
    completed_temporary_bytes: i64,
) -> i64 {
    let available_cap = cached_bytes
        .saturating_add(usable_bytes)
        .saturating_add(completed_temporary_bytes)
        .saturating_sub(reserve_bytes)
        .saturating_sub(additional_temporary_bytes)
        .max(0);
    if configured_bytes < 0 {
        available_cap
    } else {
        configured_bytes.min(available_cap)
    }
}

pub fn storage_usage_fraction(used_bytes: i64, total_bytes: i64) -> f32 {
    if total_bytes <= 0 {
        return 0.0;
    }
    let ratio = (used_bytes.max(0) as f64) / (total_bytes as f64);
    ratio.clamp(0.0, 1.0) as f32
}

pub fn song_cache_limit_index(limit_mb: i32) -> usize {
    SONG_CACHE_LIMITS_MB
        .iter()
        .position(|&v| v == limit_mb)
        .unwrap_or_else(|| {
            if limit_mb < 0 {
                SONG_CACHE_LIMITS_MB.len() - 1
            } else {
                0
            }
        })
}

pub fn image_cache_limit_options(current_limit_mb: i32) -> Vec<i32> {
    if current_limit_mb < 0 || IMAGE_CACHE_PRESET_LIMITS_MB.contains(&current_limit_mb) {
        return IMAGE_CACHE_PRESET_LIMITS_MB.to_vec();
    }
    let mut opts = IMAGE_CACHE_PRESET_LIMITS_MB.to_vec();
    opts.push(current_limit_mb);
    opts.sort_unstable();
    opts
}

pub fn cache_allocation_bytes(limits_mb: &[i32]) -> i64 {
    let max_mb = *SONG_CACHE_LIMITS_MB.last().unwrap_or(&16384);
    limits_mb
        .iter()
        .map(|&mb| i64::from(if mb < 0 { max_mb } else { mb }))
        .fold(0i64, i64::saturating_add)
        .saturating_mul(1024 * 1024)
}

pub fn safe_audio_file_id(raw: &str) -> String {
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = sanitized
        .trim_matches('.')
        .chars()
        .take(120)
        .collect::<String>();
    if trimmed.trim().is_empty() {
        "audio".to_owned()
    } else {
        trimmed
    }
}

pub fn can_write_audio_chunk(
    written_bytes: i64,
    chunk_bytes: i64,
    available_bytes: i64,
    reserved_bytes: i64,
) -> bool {
    if written_bytes < 0 || chunk_bytes <= 0 || available_bytes < 0 || reserved_bytes < 0 {
        return false;
    }
    let writable = (available_bytes - reserved_bytes).max(0);
    written_bytes <= writable && chunk_bytes <= writable - written_bytes
}

pub fn is_complete_audio_download(downloaded_bytes: i64, expected_bytes: Option<i64>) -> bool {
    downloaded_bytes >= MINIMUM_AUDIO_BYTES
        && expected_bytes.is_none_or(|exp| exp == downloaded_bytes)
}

pub fn rebased_audio_path(file_path: &str, directory: &str) -> Option<String> {
    let prefix = format!("{directory}/");
    if file_path.starts_with(&prefix) {
        None
    } else {
        let leaf = file_path.rsplit(['/', '\\']).next().unwrap_or(file_path);
        Some(format!("{directory}/{leaf}"))
    }
}

pub fn is_quarantined_download(entry: &CachedAudioRecord) -> bool {
    entry.kind == KIND_DOWNLOAD && entry.cache_location == QUARANTINED_DOWNLOAD_LOCATION
}

pub fn should_keep_download_instead_of_cache(
    entry: &CachedAudioRecord,
    file_is_valid: bool,
) -> bool {
    entry.kind == KIND_DOWNLOAD && (is_quarantined_download(entry) || file_is_valid)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheUsageSummary {
    pub cache_bytes: i64,
    pub download_bytes: i64,
    pub total_bytes: i64,
    pub cache_count: usize,
    pub download_count: usize,
}

/// Backend storage accounting and cache policy service (`AudioCacheBudget.kt` / `AudioStorage.kt`).
/// Does not own audio decoders or playback hardware.
#[derive(Debug, Clone)]
pub struct CachePolicyService {
    db: MetroDb,
}

impl CachePolicyService {
    pub fn new(db: MetroDb) -> Self {
        Self { db }
    }

    async fn run_db<T, F>(&self, f: F) -> MetroResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&MetroDb) -> MetroResult<T> + Send + 'static,
    {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || f(&db))
            .await
            .map_err(|e| MetroError::Storage(format!("cache policy db task failed: {e}")))?
    }

    pub async fn record_cached_audio(&self, entry: CachedAudioRecord) -> MetroResult<()> {
        self.run_db(move |db| db.upsert_cached_audio(&entry)).await
    }

    pub async fn get_cached_audio(
        &self,
        song_id: VideoId,
    ) -> MetroResult<Option<CachedAudioRecord>> {
        self.run_db(move |db| db.get_cached_audio(&song_id)).await
    }

    pub async fn touch_cached_audio(
        &self,
        song_id: VideoId,
        accessed_at_ms: i64,
    ) -> MetroResult<bool> {
        self.run_db(move |db| db.touch_cached_audio(&song_id, accessed_at_ms))
            .await
    }

    pub async fn remove_cached_audio(
        &self,
        song_id: VideoId,
    ) -> MetroResult<Option<CachedAudioRecord>> {
        self.run_db(move |db| db.remove_cached_audio(&song_id))
            .await
    }

    pub async fn usage_summary(&self) -> MetroResult<CacheUsageSummary> {
        self.run_db(|db| {
            let entries = db.list_cached_audio()?;
            let mut cache_bytes = 0i64;
            let mut download_bytes = 0i64;
            let mut cache_count = 0usize;
            let mut download_count = 0usize;
            for entry in entries {
                if entry.kind == KIND_DOWNLOAD {
                    download_bytes = download_bytes.saturating_add(entry.file_size.max(0));
                    download_count += 1;
                } else {
                    cache_bytes = cache_bytes.saturating_add(entry.file_size.max(0));
                    cache_count += 1;
                }
            }
            Ok(CacheUsageSummary {
                cache_bytes,
                download_bytes,
                total_bytes: cache_bytes.saturating_add(download_bytes),
                cache_count,
                download_count,
            })
        })
        .await
    }

    /// Evicts oldest `CACHE` rows to bring total cache usage `<= budget_bytes`,
    /// never touching pinned `DOWNLOAD` entries.
    pub async fn enforce_cache_budget(
        &self,
        budget_bytes: i64,
    ) -> MetroResult<Vec<CachedAudioRecord>> {
        self.run_db(move |db| db.evict_cached_audio_lru(budget_bytes))
            .await
    }
}
