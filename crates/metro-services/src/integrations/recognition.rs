use crate::integrations::crc32_ieee;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use metro_core::fs_util::now_epoch_ms;
use metro_core::{
    CorrelationId, MetroDb, MetroError, MetroResult, ParsedYouTubeUrl, RecognitionHistoryRecord,
    parse_youtube_url,
};
use reqwest::Client;
use reqwest::header::{CONTENT_LANGUAGE, CONTENT_TYPE, RETRY_AFTER, USER_AGENT};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::f64::consts::PI;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

const SAMPLE_RATE: usize = 16_000;
const FFT_SIZE: usize = 2_048;
const FFT_OUTPUT_SIZE: usize = FFT_SIZE / 2 + 1;
const MAX_PEAKS: usize = 255;
const MAX_TIME_SECONDS: f64 = 12.0;
const RING_BUF_SIZE: usize = 256;
const RESULT_CACHE_MAX_ENTRIES: usize = 32;
const RESULT_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const SHAZAM_DEFAULT_BASE_URL: &str = "https://amp.shazam.com/discovery/v5";

const USER_AGENTS: &[&str] = &[
    "Dalvik/2.1.0 (Linux; U; Android 13; Pixel 7 Build/TQ3A)",
    "Dalvik/2.1.0 (Linux; U; Android 12; SM-G991B Build/SP1A)",
    "Dalvik/2.1.0 (Linux; U; Android 14; Pixel 8 Build/UQ1A)",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecognitionConfig {
    pub enabled: bool,
    pub save_to_history: bool,
    pub retention_days: Option<u32>,
    pub max_history_entries: Option<usize>,
    pub min_request_interval_ms: u64,
    pub endpoint_base_url: String,
}

impl Default for RecognitionConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            save_to_history: true,
            retention_days: Some(90),
            max_history_entries: Some(200),
            min_request_interval_ms: 1_200,
            endpoint_base_url: SHAZAM_DEFAULT_BASE_URL.to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecognitionRequest {
    /// Raw 16 kHz mono 16-bit signed little-endian PCM bytes captured by the host.
    pub pcm_i16_le: Vec<u8>,
    /// Safety guard: recognition is strictly rejected unless initiated directly by a user action.
    pub user_initiated: bool,
    pub locale_hl: String,
    pub locale_gl: String,
    #[serde(default)]
    pub timestamp_secs: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecognitionOutcome {
    pub track_id: String,
    pub title: String,
    pub artist: String,
    #[serde(default)]
    pub album: Option<String>,
    #[serde(default)]
    pub cover_art_url: Option<String>,
    #[serde(default)]
    pub cover_art_hq_url: Option<String>,
    #[serde(default)]
    pub genre: Option<String>,
    #[serde(default)]
    pub release_date: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub shazam_url: Option<String>,
    #[serde(default)]
    pub apple_music_url: Option<String>,
    #[serde(default)]
    pub spotify_url: Option<String>,
    #[serde(default)]
    pub isrc: Option<String>,
    #[serde(default)]
    pub youtube_video_id: Option<String>,
    /// Row ID in `recognition_history` if `save_to_history` is true.
    #[serde(default)]
    pub history_id: Option<i64>,
}

#[derive(Debug, Default)]
struct RecognitionCache {
    order: VecDeque<String>,
    entries: HashMap<String, (Instant, RecognitionOutcome)>,
}

impl RecognitionCache {
    fn get(&mut self, sig: &str) -> Option<RecognitionOutcome> {
        let (ts, outcome) = self.entries.get(sig)?;
        if ts.elapsed() >= RESULT_CACHE_TTL {
            self.entries.remove(sig);
            return None;
        }
        Some(outcome.clone())
    }

    fn put(&mut self, sig: String, outcome: RecognitionOutcome) {
        let now = Instant::now();
        self.entries
            .retain(|_, (ts, _)| now.duration_since(*ts) < RESULT_CACHE_TTL);
        if !self.entries.contains_key(&sig) {
            self.order.push_back(sig.clone());
        }
        self.entries.insert(sig, (now, outcome));
        while self.entries.len() > RESULT_CACHE_MAX_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
    }
}

/// Isolated Shazam fingerprint generator and HTTP client.
/// Holds no YouTube cookies, tokens, or microphone hardware handles.
#[derive(Debug, Clone)]
pub struct RecognitionService {
    db: MetroDb,
    http: Client,
    config: RecognitionConfig,
    last_request_at: Arc<Mutex<Option<Instant>>>,
    cache: Arc<Mutex<RecognitionCache>>,
}

impl RecognitionService {
    pub fn new(db: MetroDb, config: RecognitionConfig) -> MetroResult<Self> {
        // Explicit cookie_store(false) + no shared InnerTube client guarantees zero YouTube credential leakage.
        let http = Client::builder()
            .redirect(Policy::none())
            .cookie_store(false)
            .build()
            .map_err(|e| MetroError::Transport {
                message: format!("failed to build recognition HTTP client: {e}"),
                retryable: false,
            })?;
        Ok(Self {
            db,
            http,
            config,
            last_request_at: Arc::new(Mutex::new(None)),
            cache: Arc::new(Mutex::new(RecognitionCache::default())),
        })
    }

    pub fn config(&self) -> &RecognitionConfig {
        &self.config
    }

    pub fn set_config(&mut self, config: RecognitionConfig) {
        self.config = config;
    }

    fn ensure_enabled(&self) -> MetroResult<()> {
        if !self.config.enabled {
            return Err(MetroError::InvalidInput(
                "music recognition integration is disabled".to_owned(),
            ));
        }
        Ok(())
    }

    pub async fn recognize(
        &self,
        request: &RecognitionRequest,
        cancel: &CancellationToken,
    ) -> MetroResult<RecognitionOutcome> {
        self.ensure_enabled()?;
        if !request.user_initiated {
            return Err(MetroError::InvalidInput(
                "music recognition requires explicit user initiation".to_owned(),
            ));
        }
        if cancel.is_cancelled() {
            return Err(MetroError::Cancelled);
        }

        let (signature, duration_ms) = generate_shazam_signature(&request.pcm_i16_le)?;
        if let Some(mut cached) = self.cache.lock().await.get(&signature) {
            cached.history_id = self.maybe_persist_history(&cached).await?;
            return Ok(cached);
        }

        let mut last_err = None;
        for attempt in 0u64..3 {
            if cancel.is_cancelled() {
                return Err(MetroError::Cancelled);
            }
            self.enforce_min_interval(cancel).await?;

            match self
                .perform_recognition_request(&signature, duration_ms, request, cancel)
                .await
            {
                Ok(mut outcome) => {
                    self.cache
                        .lock()
                        .await
                        .put(signature.clone(), outcome.clone());
                    outcome.history_id = self.maybe_persist_history(&outcome).await?;
                    return Ok(outcome);
                }
                Err(err) => {
                    let retryable = err.is_retryable() && attempt < 2;
                    last_err = Some(err);
                    if !retryable {
                        break;
                    }
                    let backoff = Duration::from_millis(25 * (attempt + 1));
                    tokio::select! {
                        () = cancel.cancelled() => return Err(MetroError::Cancelled),
                        () = tokio::time::sleep(backoff) => {}
                    }
                }
            }
        }

        Err(last_err.unwrap_or_else(|| MetroError::Unavailable("recognition failed".to_owned())))
    }

    async fn enforce_min_interval(&self, cancel: &CancellationToken) -> MetroResult<()> {
        let min_gap = Duration::from_millis(self.config.min_request_interval_ms);
        if min_gap.is_zero() {
            return Ok(());
        }
        let mut guard = self.last_request_at.lock().await;
        if let Some(prev) = *guard {
            let elapsed = prev.elapsed();
            if elapsed < min_gap {
                tokio::select! {
                    () = cancel.cancelled() => return Err(MetroError::Cancelled),
                    () = tokio::time::sleep(min_gap - elapsed) => {}
                }
            }
        }
        *guard = Some(Instant::now());
        Ok(())
    }

    async fn perform_recognition_request(
        &self,
        signature: &str,
        duration_ms: i64,
        request: &RecognitionRequest,
        cancel: &CancellationToken,
    ) -> MetroResult<RecognitionOutcome> {
        let hl = request
            .locale_hl
            .split('-')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("en");
        let gl = request.locale_gl.trim();
        let gl = if gl.is_empty() { "US" } else { gl };

        let tag_a = pseudo_uuid_hex(true);
        let tag_b = pseudo_uuid_hex(false);
        let base = self.config.endpoint_base_url.trim_end_matches('/');
        let endpoint = format!(
            "{base}/{hl}/{gl}/android/-/tag/{tag_a}/{tag_b}?sync=true&webv3=true&sampling=true&connected=&shazamapiversion=v3&sharehub=true&video=v3"
        );

        let timestamp = request
            .timestamp_secs
            .unwrap_or_else(|| now_epoch_ms() / 1_000);
        let body = json!({
            "geolocation": {
                "altitude": 250.0,
                "latitude": 0.0,
                "longitude": 0.0
            },
            "signature": {
                "samplems": duration_ms,
                "timestamp": timestamp,
                "uri": signature
            },
            "timestamp": timestamp,
            "timezone": "UTC"
        });

        let ua_idx = (timestamp.unsigned_abs() as usize) % USER_AGENTS.len();
        let req = self
            .http
            .post(endpoint)
            .header(USER_AGENT, USER_AGENTS[ua_idx])
            .header(CONTENT_LANGUAGE, format!("{hl}_{gl}"))
            .header(CONTENT_TYPE, "application/json")
            .json(&body);

        let resp = tokio::select! {
            () = cancel.cancelled() => return Err(MetroError::Cancelled),
            r = req.send() => r.map_err(|e| MetroError::transport(format!("Shazam HTTP error: {e}"), true))?,
        };
        let status = resp.status().as_u16();
        let retry_after = resp
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok());
        let text = resp
            .text()
            .await
            .map_err(|e| MetroError::transport(format!("Shazam read error: {e}"), true))?;

        match status {
            200..=299 => parse_shazam_response(&text)
                .ok_or_else(|| MetroError::Unavailable("no recognition match found".to_owned())),
            404 => Err(MetroError::Unavailable(
                "no recognition match found (HTTP 404)".to_owned(),
            )),
            429 => Err(MetroError::rate_limited(
                retry_after,
                "recognition service rate limited (HTTP 429)",
            )),
            500..=599 => Err(MetroError::transport(
                format!("recognition service temporarily unavailable (HTTP {status})"),
                true,
            )),
            _ => Err(MetroError::transport(
                format!("Shazam request failed with HTTP {status}"),
                false,
            )),
        }
    }

    async fn maybe_persist_history(
        &self,
        outcome: &RecognitionOutcome,
    ) -> MetroResult<Option<i64>> {
        if !self.config.save_to_history {
            return Ok(None);
        }
        let now_ms = now_epoch_ms();
        let cutoff_ms = self
            .config
            .retention_days
            .map(|days| now_ms - i64::from(days) * 86_400_000);
        let max_entries = self.config.max_history_entries;
        let row = RecognitionHistoryRecord {
            id: 0,
            track_id: outcome.track_id.clone(),
            title: outcome.title.clone(),
            artist: outcome.artist.clone(),
            album: outcome.album.clone(),
            cover_art_url: outcome.cover_art_url.clone(),
            cover_art_hq_url: outcome.cover_art_hq_url.clone(),
            genre: outcome.genre.clone(),
            release_date: outcome.release_date.clone(),
            label: outcome.label.clone(),
            shazam_url: outcome.shazam_url.clone(),
            apple_music_url: outcome.apple_music_url.clone(),
            spotify_url: outcome.spotify_url.clone(),
            isrc: outcome.isrc.clone(),
            youtube_video_id: outcome.youtube_video_id.clone(),
            recognized_at_ms: now_ms,
            liked: false,
        };
        let db = self.db.clone();
        let inserted_id = tokio::task::spawn_blocking(move || -> MetroResult<i64> {
            let id = db.insert_recognition_history(&row)?;
            db.prune_recognition_history(cutoff_ms, max_entries)?;
            Ok(id)
        })
        .await
        .map_err(|e| {
            MetroError::Storage(format!("join recognition history insert failed: {e}"))
        })??;
        Ok(Some(inserted_id))
    }

    pub async fn list_history(&self) -> MetroResult<Vec<RecognitionHistoryRecord>> {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || db.list_recognition_history())
            .await
            .map_err(|e| MetroError::Storage(format!("join list history failed: {e}")))?
    }

    pub async fn prune_history(&self, now_ms: i64) -> MetroResult<usize> {
        let cutoff_ms = self
            .config
            .retention_days
            .map(|days| now_ms - i64::from(days) * 86_400_000);
        let max_entries = self.config.max_history_entries;
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || db.prune_recognition_history(cutoff_ms, max_entries))
            .await
            .map_err(|e| MetroError::Storage(format!("join prune history failed: {e}")))?
    }

    pub async fn delete_history_entry(&self, id: i64) -> MetroResult<bool> {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || db.delete_recognition_history(id))
            .await
            .map_err(|e| MetroError::Storage(format!("join delete history failed: {e}")))?
    }

    pub async fn clear_history(&self) -> MetroResult<usize> {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || db.clear_recognition_history())
            .await
            .map_err(|e| MetroError::Storage(format!("join clear history failed: {e}")))?
    }
}

/// Parses a Shazam discovery v5 JSON response (`ShazamRecognitionClient.parseResult`).
pub fn parse_shazam_response(response_text: &str) -> Option<RecognitionOutcome> {
    let root: Value = serde_json::from_str(response_text).ok()?;
    let track_val = root.get("track")?;
    let track = track_val.as_object()?;
    let title = track.get("title").and_then(Value::as_str)?.trim();
    if title.is_empty() {
        return None;
    }

    let mut metadata = HashMap::new();
    if let Some(sections) = track.get("sections").and_then(Value::as_array)
        && let Some(song_sec) = sections
            .iter()
            .find(|s| s.get("type").and_then(Value::as_str) == Some("SONG"))
        && let Some(items) = song_sec.get("metadata").and_then(Value::as_array)
    {
        for item in items {
            if let (Some(k), Some(v)) = (
                item.get("title").and_then(Value::as_str),
                item.get("text").and_then(Value::as_str),
            ) {
                metadata.insert(k.to_owned(), v.to_owned());
            }
        }
    }

    let youtube_video_id = track_val
        .pointer("/hub/options")
        .and_then(Value::as_array)
        .and_then(|opts| {
            opts.iter().find(|opt| {
                opt.get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.to_ascii_lowercase().contains("video"))
            })
        })
        .and_then(|opt| opt.pointer("/actions/0/uri"))
        .and_then(Value::as_str)
        .and_then(|uri| match parse_youtube_url(uri) {
            Some(ParsedYouTubeUrl::Video(id)) => Some(id.as_str().to_owned()),
            _ => None,
        });

    let spotify_url = track_val
        .pointer("/hub/providers")
        .and_then(Value::as_array)
        .and_then(|provs| {
            provs.iter().find(|p| {
                p.get("caption")
                    .and_then(Value::as_str)
                    .is_some_and(|c| c.to_ascii_lowercase().contains("spotify"))
            })
        })
        .and_then(|p| p.pointer("/actions/0/uri"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    let apple_music_url = track_val
        .pointer("/hub/options")
        .and_then(Value::as_array)
        .and_then(|opts| {
            opts.iter().find(|opt| {
                opt.get("providername")
                    .and_then(Value::as_str)
                    .is_some_and(|n| n.to_ascii_lowercase().contains("apple"))
            })
        })
        .and_then(|opt| opt.pointer("/actions/0/uri"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    Some(RecognitionOutcome {
        track_id: track
            .get("key")
            .and_then(Value::as_str)
            .or_else(|| root.get("tagid").and_then(Value::as_str))
            .unwrap_or("")
            .to_owned(),
        title: title.to_owned(),
        artist: track
            .get("subtitle")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        album: metadata.get("Album").cloned(),
        cover_art_url: track_val
            .pointer("/images/coverart")
            .and_then(Value::as_str)
            .map(str::to_owned),
        cover_art_hq_url: track_val
            .pointer("/images/coverarthq")
            .and_then(Value::as_str)
            .map(str::to_owned),
        genre: track_val
            .pointer("/genres/primary")
            .and_then(Value::as_str)
            .map(str::to_owned),
        release_date: metadata.get("Released").cloned(),
        label: metadata.get("Label").cloned(),
        shazam_url: track.get("url").and_then(Value::as_str).map(str::to_owned),
        apple_music_url,
        spotify_url,
        isrc: track.get("isrc").and_then(Value::as_str).map(str::to_owned),
        youtube_video_id,
        history_id: None,
    })
}

#[derive(Debug, Clone, Copy)]
struct FrequencyPeak {
    fft_pass_number: usize,
    peak_magnitude: u16,
    corrected_peak_frequency_bin: u16,
}

fn hanning_window() -> &'static Vec<f64> {
    static HANNING: OnceLock<Vec<f64>> = OnceLock::new();
    HANNING.get_or_init(|| {
        (0..FFT_SIZE)
            .map(|i| 0.5 * (1.0 - (2.0 * PI * (i + 1) as f64 / 2049.0).cos()))
            .collect()
    })
}

/// Generates a Shazam `data:audio/vnd.shazam.sig;base64,...` signature from 16 kHz mono 16-bit LE PCM.
pub fn generate_shazam_signature(pcm_i16_le: &[u8]) -> MetroResult<(String, i64)> {
    if pcm_i16_le.len() < 2 || !pcm_i16_le.len().is_multiple_of(2) {
        return Err(MetroError::InvalidInput(
            "PCM audio must be non-empty 16-bit little-endian samples".to_owned(),
        ));
    }
    let pcm: Vec<i16> = pcm_i16_le
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| i16::from_le_bytes(*c))
        .collect();
    let sample_duration_ms = ((pcm.len() as f64 / SAMPLE_RATE as f64) * 1_000.0).round() as i64;

    let hanning = hanning_window();
    let mut samples_ring = vec![0i32; FFT_SIZE];
    let mut samples_pos = 0usize;
    let mut fft_re = vec![0.0f64; FFT_SIZE];
    let mut fft_im = vec![0.0f64; FFT_SIZE];
    let mut fft_outputs = vec![vec![0.0f64; FFT_OUTPUT_SIZE]; RING_BUF_SIZE];
    let mut fft_pos = 0usize;
    let mut spread_ffts = vec![vec![0.0f64; FFT_OUTPUT_SIZE]; RING_BUF_SIZE];
    let mut spread_pos = 0usize;
    let mut spread_num_written = 0usize;
    let mut num_samples = 0usize;
    let mut band_peaks: [Vec<FrequencyPeak>; 4] = [vec![], vec![], vec![], vec![]];
    let mut total_peaks = 0usize;

    let mut offset = 0usize;
    while offset + 128 <= pcm.len() {
        if (num_samples as f64 / SAMPLE_RATE as f64) >= MAX_TIME_SECONDS && total_peaks >= MAX_PEAKS
        {
            break;
        }
        num_samples += 128;
        for &sample in &pcm[offset..offset + 128] {
            samples_ring[samples_pos] = i32::from(sample);
            samples_pos = (samples_pos + 1) % FFT_SIZE;
        }

        for i in 0..FFT_SIZE {
            fft_re[i] = f64::from(samples_ring[(samples_pos + i) % FFT_SIZE]) * hanning[i];
        }
        fft_im.fill(0.0);
        compute_rfft(&mut fft_re, &mut fft_im, &mut fft_outputs[fft_pos]);
        let last_fft_idx = fft_pos;
        fft_pos = (fft_pos + 1) % RING_BUF_SIZE;

        spread_ffts[spread_pos].copy_from_slice(&fft_outputs[last_fft_idx]);
        for pos in 0..FFT_OUTPUT_SIZE - 2 {
            let v = spread_ffts[spread_pos][pos]
                .max(spread_ffts[spread_pos][pos + 1])
                .max(spread_ffts[spread_pos][pos + 2]);
            spread_ffts[spread_pos][pos] = v;
        }
        #[allow(clippy::needless_range_loop)]
        for pos in 0..FFT_OUTPUT_SIZE {
            let mut max_val = spread_ffts[spread_pos][pos];
            for off in [-1isize, -3, -6] {
                let idx = (spread_pos as isize + off).rem_euclid(RING_BUF_SIZE as isize) as usize;
                if spread_ffts[idx][pos] > max_val {
                    max_val = spread_ffts[idx][pos];
                }
                spread_ffts[idx][pos] = max_val;
            }
        }
        spread_pos = (spread_pos + 1) % RING_BUF_SIZE;
        spread_num_written += 1;

        if spread_num_written >= 47 {
            let fft_minus46 =
                &fft_outputs[(fft_pos as isize - 46).rem_euclid(RING_BUF_SIZE as isize) as usize];
            let spread_minus49 = &spread_ffts
                [(spread_pos as isize - 49).rem_euclid(RING_BUF_SIZE as isize) as usize];
            const OTHER_OFFSETS: &[isize] = &[
                -53, -45, 165, 172, 179, 186, 193, 200, 214, 221, 228, 235, 242, 249,
            ];

            for bin_pos in 10..FFT_OUTPUT_SIZE - 8 {
                let fft_val = fft_minus46[bin_pos];
                if fft_val < (1.0 / 64.0) || fft_val < spread_minus49[bin_pos] {
                    continue;
                }
                let mut max_neighbor = 0.0f64;
                for noff in [-10isize, -7, -4, -3, 1, 2, 5, 8] {
                    let ni = (bin_pos as isize + noff) as usize;
                    max_neighbor = max_neighbor.max(spread_minus49[ni]);
                }
                if fft_val <= max_neighbor {
                    continue;
                }
                for &ooff in OTHER_OFFSETS {
                    let idx =
                        (spread_pos as isize + ooff).rem_euclid(RING_BUF_SIZE as isize) as usize;
                    max_neighbor = max_neighbor.max(spread_ffts[idx][bin_pos - 1]);
                }
                if fft_val <= max_neighbor {
                    continue;
                }

                let peak_mag = (fft_val.max(1.0 / 64.0)).ln() * 1477.3 + 6144.0;
                let before_mag = (fft_minus46[bin_pos - 1].max(1.0 / 64.0)).ln() * 1477.3 + 6144.0;
                let after_mag = (fft_minus46[bin_pos + 1].max(1.0 / 64.0)).ln() * 1477.3 + 6144.0;
                let denom = peak_mag * 2.0 - before_mag - after_mag;
                if denom.abs() < 1e-12 {
                    continue;
                }
                let corrected_bin =
                    (bin_pos as f64) * 64.0 + (after_mag - before_mag) * 32.0 / denom;
                let freq_hz = corrected_bin * (SAMPLE_RATE as f64 / 2.0 / 1024.0 / 64.0);
                let band = if freq_hz < 250.0 {
                    continue;
                } else if freq_hz < 520.0 {
                    0
                } else if freq_hz < 1450.0 {
                    1
                } else if freq_hz < 3500.0 {
                    2
                } else if freq_hz <= 5500.0 {
                    3
                } else {
                    continue;
                };

                band_peaks[band].push(FrequencyPeak {
                    fft_pass_number: spread_num_written - 46,
                    peak_magnitude: peak_mag.clamp(0.0, 65535.0) as u16,
                    corrected_peak_frequency_bin: corrected_bin.clamp(0.0, 65535.0) as u16,
                });
                total_peaks += 1;
            }
        }

        offset += 128;
    }

    let mut contents = Vec::new();
    for (band_id, peaks) in band_peaks.iter().enumerate() {
        if peaks.is_empty() {
            continue;
        }
        let mut peak_buf = Vec::new();
        let mut previous = 0usize;
        for peak in peaks {
            let diff = peak.fft_pass_number.saturating_sub(previous);
            if diff >= 255 {
                peak_buf.push(0xff);
                peak_buf.extend_from_slice(&(peak.fft_pass_number as u32).to_le_bytes());
                previous = peak.fft_pass_number;
            }
            peak_buf.push((peak.fft_pass_number - previous) as u8);
            peak_buf.extend_from_slice(&peak.peak_magnitude.to_le_bytes());
            peak_buf.extend_from_slice(&peak.corrected_peak_frequency_bin.to_le_bytes());
            previous = peak.fft_pass_number;
        }
        contents.extend_from_slice(&(0x6003_0040u32 + band_id as u32).to_le_bytes());
        contents.extend_from_slice(&(peak_buf.len() as u32).to_le_bytes());
        contents.extend_from_slice(&peak_buf);
        let pad = (4 - (peak_buf.len() % 4)) % 4;
        contents.resize(contents.len() + pad, 0);
    }

    let payload_size = (contents.len() + 8) as u32;
    let mut bytes = Vec::with_capacity(48 + 8 + contents.len());
    bytes.extend_from_slice(&0xcafe_2580u32.to_le_bytes());
    bytes.extend_from_slice(&0u32.to_le_bytes()); // CRC32 placeholder
    bytes.extend_from_slice(&payload_size.to_le_bytes());
    bytes.extend_from_slice(&0x9411_9c00u32.to_le_bytes());
    for _ in 0..3 {
        bytes.extend_from_slice(&0u32.to_le_bytes());
    }
    bytes.extend_from_slice(&(3u32 << 27).to_le_bytes());
    for _ in 0..2 {
        bytes.extend_from_slice(&0u32.to_le_bytes());
    }
    let shifted_samples = (num_samples as f64 + (SAMPLE_RATE as f64) * 0.24) as u32;
    bytes.extend_from_slice(&shifted_samples.to_le_bytes());
    bytes.extend_from_slice(&((15u32 << 19) + 0x40000).to_le_bytes());
    bytes.extend_from_slice(&0x4000_0000u32.to_le_bytes());
    bytes.extend_from_slice(&payload_size.to_le_bytes());
    bytes.extend_from_slice(&contents);

    let crc = crc32_ieee(&bytes[8..]);
    bytes[4..8].copy_from_slice(&crc.to_le_bytes());

    let encoded = format!(
        "data:audio/vnd.shazam.sig;base64,{}",
        STANDARD.encode(bytes)
    );
    Ok((encoded, sample_duration_ms))
}

fn compute_rfft(re: &mut [f64], im: &mut [f64], output: &mut [f64]) {
    let n = re.len();
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while (j & bit) != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2usize;
    while len <= n {
        let half = len >> 1;
        let angle = -PI / (half as f64);
        let (base_im, base_re) = angle.sin_cos();
        let mut i = 0usize;
        while i < n {
            let mut w_re = 1.0f64;
            let mut w_im = 0.0f64;
            for k in 0..half {
                let u = i + k;
                let v = u + half;
                let odd_re = re[v] * w_re - im[v] * w_im;
                let odd_im = re[v] * w_im + im[v] * w_re;
                let even_re = re[u];
                let even_im = im[u];
                re[u] = even_re + odd_re;
                im[u] = even_im + odd_im;
                re[v] = even_re - odd_re;
                im[v] = even_im - odd_im;
                let new_w_re = w_re * base_re - w_im * base_im;
                w_im = w_re * base_im + w_im * base_re;
                w_re = new_w_re;
            }
            i += len;
        }
        len <<= 1;
    }
    let scale = f64::from(1u32 << 17);
    for (idx, out) in output.iter_mut().enumerate() {
        *out = ((re[idx] * re[idx] + im[idx] * im[idx]) / scale).max(1e-10);
    }
}

fn pseudo_uuid_hex(uppercase: bool) -> String {
    let c = CorrelationId::next();
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for b in c.as_u64().to_le_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    let hi = (now_epoch_ms() as u64).rotate_left(17) ^ hash;
    let lo = hash.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ hi.rotate_right(13);
    let b = ((u128::from(hi) << 64) | u128::from(lo)).to_be_bytes();
    let s = format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-4{:01x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6] & 0x0f,
        b[7],
        (b[8] & 0x3f) | 0x80,
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    );
    if uppercase { s.to_ascii_uppercase() } else { s }
}
