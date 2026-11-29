use crate::cache_policy::{
    KIND_DOWNLOAD, can_write_audio_chunk, is_complete_audio_download, safe_audio_file_id,
};
use crate::integrations::crc32_ieee;
use metro_core::fs_util::now_epoch_ms;
use metro_core::{
    CachedAudioRecord, MetroDb, MetroError, MetroResult, SettingsStore, SongItem, VideoId,
};
use metro_yt::is_trusted_direct_media_endpoint;
use reqwest::Client;
use reqwest::header::RANGE;
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use url::Url;

const DOWNLOAD_QUEUE_BLOB_KEY: &str = "downloadQueueState";
const MAX_REDIRECT_HOPS: usize = 6;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadsConfig {
    pub enabled: bool,
    pub max_concurrent_downloads: usize,
    pub default_extension: String,
    pub available_storage_bytes: i64,
    pub reserve_storage_bytes: i64,
}

impl Default for DownloadsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_concurrent_downloads: 3,
            default_extension: "m4a".to_owned(),
            available_storage_bytes: i64::MAX / 2,
            reserve_storage_bytes: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DownloadState {
    Queued,
    Running,
    Paused,
    Failed,
    Completed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadQueueEntry {
    pub song_id: VideoId,
    pub title: String,
    pub artist: String,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub thumbnail_url: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    pub url: String,
    pub state: DownloadState,
    pub downloaded_bytes: i64,
    #[serde(default)]
    pub expected_bytes: Option<i64>,
    #[serde(default)]
    pub expected_crc32: Option<u32>,
    #[serde(default)]
    pub song_metadata: Option<SongItem>,
    #[serde(default)]
    pub error: Option<String>,
    pub updated_at_ms: i64,
}

impl DownloadQueueEntry {
    pub fn from_song(song: SongItem, url: impl Into<String>) -> Self {
        let artist = song
            .artists
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        Self {
            song_id: song.id.clone(),
            title: song.title.clone(),
            artist,
            album: song.album.as_ref().map(|a| a.name.clone()),
            thumbnail_url: song.thumbnail.clone(),
            mime_type: None,
            url: url.into(),
            state: DownloadState::Queued,
            downloaded_bytes: 0,
            expected_bytes: None,
            expected_crc32: None,
            song_metadata: Some(song),
            error: None,
            updated_at_ms: now_epoch_ms(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DownloadQueueService {
    db: MetroDb,
    settings: Arc<Mutex<SettingsStore>>,
    downloads_dir: PathBuf,
    http: Client,
    config: DownloadsConfig,
    /// Optional exact loopback `http://127.0.0.1:<port>` origin restricted to automated tests.
    trusted_loopback_origin: Option<(String, u16)>,
    cancel_tokens: Arc<AsyncMutex<HashMap<VideoId, CancellationToken>>>,
}

impl DownloadQueueService {
    pub fn new(
        db: MetroDb,
        settings: Arc<Mutex<SettingsStore>>,
        downloads_dir: PathBuf,
        config: DownloadsConfig,
    ) -> MetroResult<Self> {
        let http = Client::builder()
            .redirect(Policy::none())
            .cookie_store(false)
            .build()
            .map_err(|e| MetroError::Transport {
                message: format!("failed to build downloads HTTP client: {e}"),
                retryable: false,
            })?;
        Ok(Self {
            db,
            settings,
            downloads_dir,
            http,
            config,
            trusted_loopback_origin: None,
            cancel_tokens: Arc::new(AsyncMutex::new(HashMap::new())),
        })
    }

    /// Test-only constructor allowing a single verified loopback mock server (`127.0.0.1` / `localhost`).
    /// Production callers must use `DownloadQueueService::new`, which enforces HTTPS YouTube/GoogleVideo URLs.
    pub fn with_loopback_origin_for_tests(
        db: MetroDb,
        settings: Arc<Mutex<SettingsStore>>,
        downloads_dir: PathBuf,
        config: DownloadsConfig,
        loopback_base_url: &str,
    ) -> MetroResult<Self> {
        let url = Url::parse(loopback_base_url)
            .map_err(|e| MetroError::InvalidInput(format!("invalid loopback origin: {e}")))?;
        let host = url.host_str().unwrap_or("");
        if url.scheme() != "http" || !matches!(host, "127.0.0.1" | "localhost") {
            return Err(MetroError::InvalidInput(
                "test origin override only permits local loopback HTTP".to_owned(),
            ));
        }
        let port = url.port().ok_or_else(|| {
            MetroError::InvalidInput("loopback origin must include explicit port".to_owned())
        })?;
        let mut service = Self::new(db, settings, downloads_dir, config)?;
        service.trusted_loopback_origin = Some((host.to_owned(), port));
        Ok(service)
    }

    pub fn config(&self) -> &DownloadsConfig {
        &self.config
    }

    pub fn set_config(&mut self, config: DownloadsConfig) {
        self.config = config;
    }

    fn ensure_enabled(&self) -> MetroResult<()> {
        if !self.config.enabled {
            return Err(MetroError::InvalidInput(
                "downloads integration is disabled".to_owned(),
            ));
        }
        Ok(())
    }

    fn blob_path(&self) -> MetroResult<PathBuf> {
        let store = self
            .settings
            .lock()
            .map_err(|_| MetroError::Storage("settings store mutex poisoned".to_owned()))?;
        store.paths().blob_file(DOWNLOAD_QUEUE_BLOB_KEY)
    }

    fn read_queue(&self) -> MetroResult<Vec<DownloadQueueEntry>> {
        let path = self.blob_path()?;
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(&path)
            .map_err(|e| MetroError::Storage(format!("read download queue failed: {e}")))?;
        if raw.trim().is_empty() {
            return Ok(Vec::new());
        }
        serde_json::from_str(&raw)
            .map_err(|e| MetroError::Decode(format!("corrupt download queue blob: {e}")))
    }

    fn write_queue(&self, entries: &[DownloadQueueEntry]) -> MetroResult<()> {
        let path = self.blob_path()?;
        let json = serde_json::to_vec(entries)
            .map_err(|e| MetroError::Decode(format!("serialize download queue failed: {e}")))?;
        metro_core::fs_util::atomic_write_bytes(&path, &json)
    }

    /// Loads the persisted download queue, resetting interrupted `Running` entries back to `Queued`.
    pub fn recover_queue(&self) -> MetroResult<Vec<DownloadQueueEntry>> {
        let mut entries = self.read_queue()?;
        let mut changed = false;
        let now = now_epoch_ms();
        for entry in &mut entries {
            if entry.state == DownloadState::Running {
                entry.state = DownloadState::Queued;
                entry.updated_at_ms = now;
                changed = true;
            }
        }
        if changed {
            self.write_queue(&entries)?;
        }
        Ok(entries)
    }

    pub fn list_queue(&self) -> MetroResult<Vec<DownloadQueueEntry>> {
        self.read_queue()
    }

    /// Enqueues a download while preserving explicit `Paused` or `Cancelled` states for tracked items.
    pub fn enqueue(&self, mut entry: DownloadQueueEntry) -> MetroResult<DownloadQueueEntry> {
        self.ensure_enabled()?;
        self.validate_media_url(&entry.url)?;
        let mut entries = self.read_queue()?;
        if let Some(existing) = entries.iter_mut().find(|e| e.song_id == entry.song_id) {
            if matches!(
                existing.state,
                DownloadState::Paused | DownloadState::Cancelled | DownloadState::Running
            ) {
                return Ok(existing.clone());
            }
            entry.state = DownloadState::Queued;
            entry.error = None;
            entry.updated_at_ms = now_epoch_ms();
            *existing = entry.clone();
        } else {
            entry.state = DownloadState::Queued;
            entry.error = None;
            entry.updated_at_ms = now_epoch_ms();
            entries.push(entry.clone());
        }
        self.write_queue(&entries)?;
        Ok(entry)
    }

    pub fn pause(&self, song_id: &VideoId) -> MetroResult<bool> {
        let mut entries = self.read_queue()?;
        let Some(entry) = entries.iter_mut().find(|e| &e.song_id == song_id) else {
            return Ok(false);
        };
        entry.state = DownloadState::Paused;
        entry.updated_at_ms = now_epoch_ms();
        self.write_queue(&entries)?;
        Ok(true)
    }

    pub fn resume(&self, song_id: &VideoId) -> MetroResult<bool> {
        self.ensure_enabled()?;
        let mut entries = self.read_queue()?;
        let Some(entry) = entries.iter_mut().find(|e| &e.song_id == song_id) else {
            return Ok(false);
        };
        if matches!(
            entry.state,
            DownloadState::Paused | DownloadState::Failed | DownloadState::Cancelled
        ) {
            entry.state = DownloadState::Queued;
            entry.error = None;
            entry.updated_at_ms = now_epoch_ms();
            self.write_queue(&entries)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub async fn cancel(&self, song_id: &VideoId) -> MetroResult<bool> {
        if let Some(tok) = self.cancel_tokens.lock().await.remove(song_id) {
            tok.cancel();
        }
        let mut entries = self.read_queue()?;
        let Some(entry) = entries.iter_mut().find(|e| &e.song_id == song_id) else {
            return Ok(false);
        };
        entry.state = DownloadState::Cancelled;
        entry.updated_at_ms = now_epoch_ms();
        let part = self.part_file_path(song_id);
        let _ = fs::remove_file(&part);
        self.write_queue(&entries)?;
        Ok(true)
    }

    pub fn final_file_path(&self, song_id: &VideoId) -> PathBuf {
        let id = safe_audio_file_id(song_id.as_str());
        let ext = self.config.default_extension.trim_start_matches('.');
        self.downloads_dir.join(format!("{id}.{ext}"))
    }

    pub fn part_file_path(&self, song_id: &VideoId) -> PathBuf {
        let final_path = self.final_file_path(song_id);
        let name = final_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("audio.m4a");
        self.downloads_dir.join(format!("{name}.part"))
    }

    pub fn validate_media_url(&self, raw: &str) -> MetroResult<Url> {
        let url = Url::parse(raw.trim())
            .map_err(|e| MetroError::InvalidInput(format!("invalid download URL: {e}")))?;
        if is_trusted_direct_media_endpoint(&url) {
            return Ok(url);
        }
        if let Some((ref host, port)) = self.trusted_loopback_origin
            && url.scheme() == "http"
            && url.host_str() == Some(host.as_str())
            && url.port() == Some(port)
            && url.username().is_empty()
            && url.password().is_none()
            && url.path() == "/videoplayback"
        {
            return Ok(url);
        }
        Err(MetroError::InvalidInput(
            "download endpoint rejected: untrusted host, scheme, or path".to_owned(),
        ))
    }

    /// Executes a queued download with range resume, storage reservation enforcement,
    /// integrity check (`expected_bytes` / `expected_crc32`), atomic promotion, and DB enrichment.
    pub async fn process_song(
        &self,
        song_id: &VideoId,
        parent_cancel: &CancellationToken,
    ) -> MetroResult<CachedAudioRecord> {
        self.ensure_enabled()?;
        let mut entry = self
            .read_queue()?
            .into_iter()
            .find(|e| &e.song_id == song_id)
            .ok_or_else(|| {
                MetroError::Unavailable(format!("song '{}' not queued", song_id.as_str()))
            })?;
        if matches!(
            entry.state,
            DownloadState::Paused | DownloadState::Cancelled
        ) {
            return Err(MetroError::Cancelled);
        }

        let item_cancel = parent_cancel.child_token();
        self.cancel_tokens
            .lock()
            .await
            .insert(song_id.clone(), item_cancel.clone());

        self.set_entry_state(
            song_id,
            DownloadState::Running,
            None,
            entry.downloaded_bytes,
        )?;

        let result = self.run_transfer(&mut entry, &item_cancel).await;
        self.cancel_tokens.lock().await.remove(song_id);

        match result {
            Ok(cached) => {
                self.mark_completed(song_id, cached.file_size, entry.expected_bytes)?;
                Ok(cached)
            }
            Err(err) => {
                if matches!(err, MetroError::Cancelled) || item_cancel.is_cancelled() {
                    let _ = fs::remove_file(self.part_file_path(song_id));
                    let _ = self.set_entry_state(song_id, DownloadState::Cancelled, None, 0);
                } else {
                    if !err.is_retryable() {
                        // Discard corrupt/truncated partial file on terminal integrity/security failure.
                        let _ = fs::remove_file(self.part_file_path(song_id));
                    }
                    let existing_len = fs::metadata(self.part_file_path(song_id))
                        .map(|m| i64::try_from(m.len()).unwrap_or(0))
                        .unwrap_or(0);
                    let _ = self.set_entry_state(
                        song_id,
                        DownloadState::Failed,
                        Some(err.to_string()),
                        existing_len,
                    );
                }
                Err(err)
            }
        }
    }

    async fn run_transfer(
        &self,
        entry: &mut DownloadQueueEntry,
        cancel: &CancellationToken,
    ) -> MetroResult<CachedAudioRecord> {
        fs::create_dir_all(&self.downloads_dir)
            .map_err(|e| MetroError::Storage(format!("create downloads dir failed: {e}")))?;
        let part_path = self.part_file_path(&entry.song_id);
        let final_path = self.final_file_path(&entry.song_id);

        let existing_len = fs::metadata(&part_path)
            .map(|m| i64::try_from(m.len()).unwrap_or(0))
            .unwrap_or(0);

        let resp = self
            .send_validated_range_request(&entry.url, existing_len, cancel)
            .await?;

        let status = resp.status();
        if status.as_u16() == 416 && existing_len > 0 {
            let _ = fs::remove_file(&part_path);
            return Err(MetroError::transport(
                "range not satisfiable (HTTP 416); cleared stale part file",
                true,
            ));
        }
        if !status.is_success() {
            return Err(MetroError::transport(
                format!("download HTTP {status}"),
                status.as_u16() >= 500 || status.as_u16() == 429 || status.as_u16() == 408,
            ));
        }

        let is_partial = status.as_u16() == 206 && existing_len > 0;
        let expected_total_from_header = parse_expected_total_bytes(
            is_partial,
            existing_len,
            resp.headers()
                .get("content-range")
                .and_then(|h| h.to_str().ok()),
            resp.content_length(),
        );
        let expected_bytes = entry.expected_bytes.or(expected_total_from_header);

        let mime_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(';').next().unwrap_or(s).trim().to_owned())
            .or_else(|| entry.mime_type.clone());

        let bytes = tokio::select! {
            () = cancel.cancelled() => return Err(MetroError::Cancelled),
            b = resp.bytes() => b.map_err(|e| MetroError::transport(format!("download stream error: {e}"), true))?,
        };

        let chunk_len = i64::try_from(bytes.len())
            .map_err(|_| MetroError::Storage("download chunk size overflow".to_owned()))?;
        let base_written = if is_partial { existing_len } else { 0 };
        if !can_write_audio_chunk(
            base_written,
            chunk_len,
            self.config.available_storage_bytes,
            self.config.reserve_storage_bytes,
        ) {
            return Err(MetroError::Storage(
                "insufficient storage budget for audio download chunk".to_owned(),
            ));
        }

        let mut file = if is_partial {
            let mut f = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&part_path)
                .map_err(|e| MetroError::Storage(format!("open part file failed: {e}")))?;
            f.seek(SeekFrom::End(0))
                .map_err(|e| MetroError::Storage(format!("seek part file failed: {e}")))?;
            f
        } else {
            File::create(&part_path)
                .map_err(|e| MetroError::Storage(format!("create part file failed: {e}")))?
        };
        file.write_all(&bytes)
            .and_then(|()| file.sync_all())
            .map_err(|e| MetroError::Storage(format!("write part file failed: {e}")))?;
        drop(file);

        if cancel.is_cancelled() {
            return Err(MetroError::Cancelled);
        }

        let total_written = base_written.saturating_add(chunk_len);
        if !is_complete_audio_download(total_written, expected_bytes) {
            return Err(MetroError::Storage(format!(
                "download failed completeness check: wrote {total_written} bytes (expected {:?})",
                expected_bytes
            )));
        }

        if let Some(expected_crc) = entry.expected_crc32 {
            let mut all_bytes = Vec::with_capacity(usize::try_from(total_written).unwrap_or(0));
            File::open(&part_path)
                .and_then(|mut f| f.read_to_end(&mut all_bytes))
                .map_err(|e| {
                    MetroError::Storage(format!("re-read part file for CRC check failed: {e}"))
                })?;
            let actual_crc = crc32_ieee(&all_bytes);
            if actual_crc != expected_crc {
                return Err(MetroError::Storage(format!(
                    "download integrity check failed: CRC32 {actual_crc:#010x} != expected {expected_crc:#010x}"
                )));
            }
        }

        metro_core::fs_util::replace_file(&part_path, &final_path)?;

        let now = now_epoch_ms();
        let record = CachedAudioRecord {
            song_id: entry.song_id.clone(),
            title: entry.title.clone(),
            artist: entry.artist.clone(),
            album: entry.album.clone(),
            thumbnail_url: entry.thumbnail_url.clone(),
            file_path: final_path.to_string_lossy().into_owned(),
            mime_type,
            file_size: total_written,
            cached_at: now,
            last_accessed_at: now,
            cache_location: self.downloads_dir.to_string_lossy().into_owned(),
            kind: KIND_DOWNLOAD.to_owned(),
        };

        let db = self.db.clone();
        let song_meta = entry.song_metadata.clone();
        let rec_clone = record.clone();
        tokio::task::spawn_blocking(move || -> MetroResult<()> {
            if let Some(song) = song_meta {
                db.upsert_song(&song)?;
            }
            db.upsert_cached_audio(&rec_clone)
        })
        .await
        .map_err(|e| MetroError::Storage(format!("join download DB persist failed: {e}")))??;

        Ok(record)
    }

    async fn send_validated_range_request(
        &self,
        initial_url: &str,
        resume_from: i64,
        cancel: &CancellationToken,
    ) -> MetroResult<reqwest::Response> {
        let mut current = self.validate_media_url(initial_url)?;
        for _ in 0..MAX_REDIRECT_HOPS {
            if cancel.is_cancelled() {
                return Err(MetroError::Cancelled);
            }
            let mut req = self.http.get(current.as_str());
            if resume_from > 0 {
                req = req.header(RANGE, format!("bytes={resume_from}-"));
            }
            let resp = tokio::select! {
                () = cancel.cancelled() => return Err(MetroError::Cancelled),
                r = req.send() => r.map_err(|e| MetroError::transport(format!("download transport error: {e}"), true))?,
            };
            if !resp.status().is_redirection() {
                return Ok(resp);
            }
            let loc = resp
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| MetroError::transport("redirect missing Location", false))?;
            let resolved = current
                .join(loc)
                .map_err(|e| MetroError::InvalidInput(format!("invalid redirect URL: {e}")))?;
            // Reject any redirect pointing to an untrusted host or path
            current = self.validate_media_url(resolved.as_str())?;
        }
        Err(MetroError::transport("too many download redirects", false))
    }

    fn set_entry_state(
        &self,
        song_id: &VideoId,
        state: DownloadState,
        error: Option<String>,
        downloaded_bytes: i64,
    ) -> MetroResult<()> {
        let mut entries = self.read_queue()?;
        if let Some(e) = entries.iter_mut().find(|x| &x.song_id == song_id) {
            e.state = state;
            e.error = error;
            e.downloaded_bytes = downloaded_bytes;
            e.updated_at_ms = now_epoch_ms();
            self.write_queue(&entries)?;
        }
        Ok(())
    }

    fn mark_completed(
        &self,
        song_id: &VideoId,
        downloaded_bytes: i64,
        expected_bytes: Option<i64>,
    ) -> MetroResult<()> {
        let mut entries = self.read_queue()?;
        if let Some(e) = entries.iter_mut().find(|x| &x.song_id == song_id) {
            e.state = DownloadState::Completed;
            e.downloaded_bytes = downloaded_bytes;
            if e.expected_bytes.is_none() {
                e.expected_bytes = expected_bytes.or(Some(downloaded_bytes));
            }
            e.error = None;
            e.updated_at_ms = now_epoch_ms();
            self.write_queue(&entries)?;
        }
        Ok(())
    }
}

fn parse_expected_total_bytes(
    is_partial: bool,
    resume_offset: i64,
    content_range: Option<&str>,
    content_length: Option<u64>,
) -> Option<i64> {
    if is_partial
        && let Some(cr) = content_range
        && let Some((_, total_str)) = cr.rsplit_once('/')
        && let Ok(total) = total_str.trim().parse::<i64>()
    {
        return Some(total);
    }
    content_length
        .and_then(|n| i64::try_from(n).ok())
        .map(|len| if is_partial { resume_offset + len } else { len })
}

pub fn validate_existing_download_file(path: &Path, expected_bytes: Option<i64>) -> bool {
    fs::metadata(path)
        .ok()
        .and_then(|m| i64::try_from(m.len()).ok())
        .is_some_and(|len| is_complete_audio_download(len, expected_bytes))
}
