use crate::client::InnerTubeClient;
use crate::playback::redirect::normalize_playback_stats_url;
use metro_core::{MetroError, MetroResult, PlaybackTrackingData, VideoId};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;
use url::Url;

pub const MIN_SEGMENT_MS: i64 = 500;
const REAL_SEEK_MIN_MS: i64 = 3_000;
const OFFLINE_CHECKPOINT_MS: i64 = 30_000;
const MAX_PENDING_REPORTS: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchTimeDrained {
    pub start_seconds: String,
    pub end_seconds: String,
    pub segments: Vec<(i64, i64)>,
}

/// Exact port of `WatchTimeSegments.kt`: merges intervals, subtracts already-reported ranges,
/// enforces `MIN_SEGMENT_MS = 500`, and formats tenths cleanly (`"12.3"`).
#[derive(Debug, Clone, Default)]
pub struct WatchTimeSegments {
    pending: Vec<(i64, i64)>,
    reported: Vec<(i64, i64)>,
    open_start_ms: Option<i64>,
    last_position_ms: i64,
}

impl WatchTimeSegments {
    pub fn is_open(&self) -> bool {
        self.open_start_ms.is_some()
    }

    pub fn last_known_position_ms(&self) -> i64 {
        self.last_position_ms
    }

    pub fn on_play(&mut self, position_ms: i64) {
        let pos = position_ms.max(0);
        if self.open_start_ms.is_none() {
            self.open_start_ms = Some(pos);
        }
        self.last_position_ms = pos;
    }

    pub fn on_progress(&mut self, position_ms: i64) {
        if self.open_start_ms.is_none() {
            return;
        }
        let pos = position_ms.max(0);
        if pos >= self.last_position_ms {
            self.last_position_ms = pos;
        }
    }

    pub fn on_pause(&mut self, position_ms: i64) {
        self.close_at(position_ms);
    }

    pub fn on_seek(&mut self, from_ms: i64, to_ms: i64, continue_playing: bool) {
        self.close_at(from_ms);
        let target = to_ms.max(0);
        if continue_playing {
            self.open_start_ms = Some(target);
        }
        self.last_position_ms = target;
    }

    pub fn drain(
        &mut self,
        current_position_ms: i64,
        continue_playing: bool,
    ) -> Option<WatchTimeDrained> {
        if self.open_start_ms.is_some() {
            let end = current_position_ms.max(self.last_position_ms);
            self.close_at(end);
        }
        let merged = merge_intervals(std::mem::take(&mut self.pending));
        let mut emitted = Vec::new();
        for seg in merged {
            for uncovered in subtract_reported(seg, &self.reported) {
                if uncovered.1 - uncovered.0 >= MIN_SEGMENT_MS {
                    emitted.push(uncovered);
                }
            }
        }
        if continue_playing {
            let pos = current_position_ms.max(0);
            self.open_start_ms = Some(pos);
            self.last_position_ms = pos;
        }
        if emitted.is_empty() {
            return None;
        }
        let mut combined = self.reported.clone();
        combined.extend(emitted.iter().copied());
        self.reported = merge_intervals(combined);
        let start_seconds = emitted
            .iter()
            .map(|(s, _)| format_seconds(*s))
            .collect::<Vec<_>>()
            .join(",");
        let end_seconds = emitted
            .iter()
            .map(|(_, e)| format_seconds(*e))
            .collect::<Vec<_>>()
            .join(",");
        Some(WatchTimeDrained {
            start_seconds,
            end_seconds,
            segments: emitted,
        })
    }

    fn close_at(&mut self, position_ms: i64) {
        let Some(start) = self.open_start_ms.take() else {
            return;
        };
        let end = position_ms.max(start);
        if end > start {
            self.pending.push((start, end));
        }
        self.last_position_ms = end;
    }

    pub fn format_seconds(ms: i64) -> String {
        format_seconds(ms)
    }
}

pub fn format_seconds(milliseconds: i64) -> String {
    let clamped = milliseconds.max(0);
    let tenths = clamped.saturating_add(50) / 100;
    format!("{}.{}", tenths / 10, tenths % 10)
}

fn merge_intervals(mut intervals: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    intervals.retain(|(s, e)| e > s);
    if intervals.is_empty() {
        return Vec::new();
    }
    intervals.sort_by_key(|(s, _)| *s);
    let mut out = vec![intervals[0]];
    for seg in intervals.into_iter().skip(1) {
        let last = out.last_mut().expect("non-empty");
        if seg.0 <= last.1 {
            last.1 = last.1.max(seg.1);
        } else {
            out.push(seg);
        }
    }
    out
}

fn subtract_reported(seg: (i64, i64), reported: &[(i64, i64)]) -> Vec<(i64, i64)> {
    let mut rem = vec![seg];
    for &(cov_start, cov_end) in reported {
        let mut next = Vec::with_capacity(rem.len());
        for (c_start, c_end) in rem {
            if cov_end <= c_start || cov_start >= c_end {
                next.push((c_start, c_end));
            } else if cov_start <= c_start && cov_end >= c_end {
                // completely covered
            } else if cov_start <= c_start {
                next.push((cov_end, c_end));
            } else if cov_end >= c_end {
                next.push((c_start, cov_start));
            } else {
                next.push((c_start, cov_start));
                next.push((cov_end, c_end));
            }
        }
        rem = next;
    }
    rem
}

#[derive(Debug, Clone, Default)]
pub struct WatchTimeSchedule {
    scheduled_offsets_ms: Vec<i64>,
    default_interval_ms: Option<i64>,
}

impl WatchTimeSchedule {
    pub fn new(scheduled_seconds: &[u32], default_interval_seconds: Option<u32>) -> Self {
        let mut offsets: Vec<i64> = scheduled_seconds
            .iter()
            .copied()
            .filter(|&s| s > 0)
            .map(|s| i64::from(s) * 1_000)
            .collect();
        offsets.sort_unstable();
        offsets.dedup();
        Self {
            scheduled_offsets_ms: offsets,
            default_interval_ms: default_interval_seconds
                .filter(|&s| s > 0)
                .map(|s| i64::from(s) * 1_000),
        }
    }

    pub fn flush_offset_ms(&self, index: usize) -> Option<i64> {
        if index < self.scheduled_offsets_ms.len() {
            return Some(self.scheduled_offsets_ms[index]);
        }
        let interval = self.default_interval_ms?;
        let base = self.scheduled_offsets_ms.last().copied().unwrap_or(0);
        let step = i64::try_from(index - self.scheduled_offsets_ms.len() + 1).ok()?;
        base.checked_add(step.checked_mul(interval)?)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PendingPlaybackPing {
    Start {
        video_id: VideoId,
        session_generation: u64,
        url: String,
        cpn: String,
        current_media_time: String,
        itag: Option<i32>,
    },
    Watchtime {
        video_id: VideoId,
        session_generation: u64,
        url: String,
        cpn: String,
        start_times: String,
        end_times: String,
        current_media_time: String,
        real_time: String,
        is_final: bool,
        itag: Option<i32>,
    },
}

impl PendingPlaybackPing {
    pub fn build_signed_request_url(
        &self,
        client_name: &str,
        client_version: &str,
    ) -> MetroResult<Url> {
        match self {
            Self::Start {
                url,
                cpn,
                current_media_time,
                itag,
                ..
            } => {
                let mut u = normalize_playback_stats_url(url).ok_or_else(|| {
                    MetroError::InvalidInput("untrusted playback tracking URL".to_owned())
                })?;
                {
                    let mut pairs = u.query_pairs_mut();
                    pairs.append_pair("ver", "2");
                    pairs.append_pair("cpn", cpn);
                    pairs.append_pair("cmt", current_media_time);
                    pairs.append_pair("c", client_name);
                    pairs.append_pair("cver", client_version);
                    if let Some(fmt) = itag {
                        pairs.append_pair("fmt", &fmt.to_string());
                    }
                }
                Ok(u)
            }
            Self::Watchtime {
                url,
                cpn,
                start_times,
                end_times,
                current_media_time,
                real_time,
                is_final,
                itag,
                ..
            } => {
                let mut u = normalize_playback_stats_url(url).ok_or_else(|| {
                    MetroError::InvalidInput("untrusted watchtime tracking URL".to_owned())
                })?;
                {
                    let mut pairs = u.query_pairs_mut();
                    pairs.append_pair("ver", "2");
                    pairs.append_pair("cpn", cpn);
                    pairs.append_pair("st", start_times);
                    pairs.append_pair("et", end_times);
                    pairs.append_pair("cmt", current_media_time);
                    pairs.append_pair("rt", real_time);
                    pairs.append_pair("state", if *is_final { "paused" } else { "playing" });
                    if *is_final {
                        pairs.append_pair("final", "1");
                    }
                    pairs.append_pair("c", client_name);
                    pairs.append_pair("cver", client_version);
                    if let Some(fmt) = itag {
                        pairs.append_pair("fmt", &fmt.to_string());
                    }
                }
                Ok(u)
            }
        }
    }
}

#[derive(Debug)]
struct ActiveReportSession {
    playback_instance_id: u64,
    session_generation: u64,
    video_id: VideoId,
    tracking: PlaybackTrackingData,
    itag: Option<i32>,
    started_at_ms: i64,
    segments: WatchTimeSegments,
    schedule: WatchTimeSchedule,
    next_scheduled_flush: usize,
    accumulating: bool,
    was_rendering: bool,
    last_offline_checkpoint_ms: i64,
}

/// Decoupled playback history reporter collecting watchtime segments and flushing pings
/// only when an authenticated session is active and confirms playback outcomes.
#[derive(Debug)]
pub struct YouTubePlaybackReporter {
    client: Arc<InnerTubeClient>,
    enabled: Arc<Mutex<bool>>,
    active: Arc<Mutex<Option<ActiveReportSession>>>,
    pending_offline: Arc<Mutex<VecDeque<PendingPlaybackPing>>>,
}

impl YouTubePlaybackReporter {
    pub fn new(client: Arc<InnerTubeClient>) -> Self {
        Self {
            client,
            enabled: Arc::new(Mutex::new(true)),
            active: Arc::new(Mutex::new(None)),
            pending_offline: Arc::new(Mutex::new(VecDeque::new())),
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        *self.enabled.lock().expect("enabled lock") = enabled;
        if !enabled {
            *self.active.lock().expect("active lock") = None;
        }
    }

    pub fn pending_count(&self) -> usize {
        self.pending_offline.lock().expect("pending lock").len()
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn on_sample(
        &self,
        playback_instance_id: u64,
        video_id: &VideoId,
        tracking: Option<&PlaybackTrackingData>,
        itag: Option<i32>,
        position_ms: i64,
        monotonic_now_ms: i64,
        is_rendering: bool,
        wants_playback: bool,
    ) -> Vec<PendingPlaybackPing> {
        if !*self.enabled.lock().expect("enabled lock") {
            return Vec::new();
        }
        let snap = self.client.snapshot().await;
        if !snap.has_sap_cookie_auth() {
            *self.active.lock().expect("active lock") = None;
            return Vec::new();
        }

        let mut emitted = Vec::new();
        let mut guard = self.active.lock().expect("active lock");
        let switched = guard.as_ref().is_some_and(|s| {
            s.playback_instance_id != playback_instance_id
                || s.session_generation != snap.generation
        });
        if switched && let Some(mut old) = guard.take() {
            let last_pos = old.segments.last_known_position_ms();
            if let Some(ping) =
                build_watchtime_ping(&mut old, last_pos, monotonic_now_ms, false, true)
            {
                emitted.push(ping);
            }
        }

        if guard.is_none() {
            let Some(trk) = tracking else {
                return emitted;
            };
            if !is_rendering || playback_instance_id == 0 {
                return emitted;
            }
            let mut seg = WatchTimeSegments::default();
            seg.on_play(position_ms);
            if let Some(ref url) = trk.playback_url {
                emitted.push(PendingPlaybackPing::Start {
                    video_id: video_id.clone(),
                    session_generation: snap.generation,
                    url: url.clone(),
                    cpn: trk.client_playback_nonce.clone(),
                    current_media_time: format_seconds(position_ms),
                    itag,
                });
            }
            *guard = Some(ActiveReportSession {
                playback_instance_id,
                session_generation: snap.generation,
                video_id: video_id.clone(),
                schedule: WatchTimeSchedule::new(
                    &trk.scheduled_flush_seconds,
                    trk.default_flush_interval_seconds,
                ),
                tracking: trk.clone(),
                itag,
                started_at_ms: monotonic_now_ms,
                segments: seg,
                next_scheduled_flush: 0,
                accumulating: true,
                was_rendering: true,
                last_offline_checkpoint_ms: 0,
            });
            return emitted;
        }

        let Some(sess) = guard.as_mut() else {
            return emitted;
        };
        if !wants_playback || !is_rendering {
            if sess.accumulating {
                sess.segments.on_pause(position_ms);
                sess.accumulating = false;
                if let Some(ping) =
                    build_watchtime_ping(sess, position_ms, monotonic_now_ms, false, false)
                {
                    emitted.push(ping);
                }
            }
            return emitted;
        }
        if !sess.was_rendering {
            let real = (monotonic_now_ms - sess.started_at_ms).max(0);
            while let Some(due) = sess.schedule.flush_offset_ms(sess.next_scheduled_flush) {
                if due > real {
                    break;
                }
                sess.next_scheduled_flush += 1;
            }
        }
        if !sess.accumulating {
            sess.segments.on_play(position_ms);
            sess.accumulating = true;
        } else {
            sess.segments.on_progress(position_ms);
        }
        sess.was_rendering = true;

        let real_elapsed = (monotonic_now_ms - sess.started_at_ms).max(0);
        if let Some(due) = sess.schedule.flush_offset_ms(sess.next_scheduled_flush)
            && real_elapsed >= due
        {
            sess.next_scheduled_flush += 1;
            if let Some(ping) =
                build_watchtime_ping(sess, position_ms, monotonic_now_ms, true, false)
            {
                emitted.push(ping);
            }
        } else if real_elapsed - sess.last_offline_checkpoint_ms >= OFFLINE_CHECKPOINT_MS
            && sess.tracking.watchtime_url.is_some()
        {
            sess.last_offline_checkpoint_ms = real_elapsed;
        }

        emitted
    }

    pub fn on_seek(
        &self,
        playback_instance_id: u64,
        from_ms: i64,
        to_ms: i64,
        monotonic_now_ms: i64,
        continue_playing: bool,
    ) -> Option<PendingPlaybackPing> {
        let mut guard = self.active.lock().expect("active lock");
        let sess = guard
            .as_mut()
            .filter(|s| s.playback_instance_id == playback_instance_id)?;
        let keep = continue_playing && sess.was_rendering;
        sess.segments.on_seek(from_ms, to_ms, keep);
        sess.accumulating = keep;
        if (to_ms - from_ms).abs() >= REAL_SEEK_MIN_MS {
            build_watchtime_ping(sess, to_ms, monotonic_now_ms, keep, false)
        } else {
            None
        }
    }

    pub fn finish(
        &self,
        playback_instance_id: u64,
        position_ms: i64,
        monotonic_now_ms: i64,
    ) -> Option<PendingPlaybackPing> {
        let mut guard = self.active.lock().expect("active lock");
        let is_match = guard
            .as_ref()
            .is_some_and(|s| s.playback_instance_id == playback_instance_id);
        if !is_match {
            return None;
        }
        let mut sess = guard.take()?;
        sess.segments.on_pause(position_ms);
        build_watchtime_ping(&mut sess, position_ms, monotonic_now_ms, false, true)
    }

    pub fn enqueue_pending(&self, ping: PendingPlaybackPing) {
        let mut q = self.pending_offline.lock().expect("pending lock");
        if q.len() >= MAX_PENDING_REPORTS {
            q.pop_front();
        }
        q.push_back(ping);
    }

    pub async fn dispatch_or_queue(
        &self,
        ping: PendingPlaybackPing,
        cancel: &CancellationToken,
    ) -> MetroResult<()> {
        match self.client.send_playback_ping(&ping, cancel).await {
            Ok(()) => Ok(()),
            Err(err) if err.is_retryable() => {
                self.enqueue_pending(ping);
                Ok(())
            }
            Err(err) => Err(err),
        }
    }

    pub async fn flush_pending(&self, cancel: &CancellationToken) -> MetroResult<usize> {
        let mut flushed = 0usize;
        loop {
            if cancel.is_cancelled() {
                return Err(MetroError::Cancelled);
            }
            let next = {
                let mut q = self.pending_offline.lock().expect("pending lock");
                q.pop_front()
            };
            let Some(ping) = next else {
                break;
            };
            if let Err(err) = self.client.send_playback_ping(&ping, cancel).await {
                if err.is_retryable() {
                    let mut q = self.pending_offline.lock().expect("pending lock");
                    q.push_front(ping);
                    return Ok(flushed);
                }
                if matches!(err, MetroError::Cancelled) {
                    let mut q = self.pending_offline.lock().expect("pending lock");
                    q.push_front(ping);
                    return Err(err);
                }
                // Drop permanently invalid or expired-session pings cleanly without stalling queue.
                continue;
            }
            flushed += 1;
        }
        Ok(flushed)
    }
}

fn build_watchtime_ping(
    sess: &mut ActiveReportSession,
    position_ms: i64,
    monotonic_now_ms: i64,
    continue_playing: bool,
    is_final: bool,
) -> Option<PendingPlaybackPing> {
    let url = sess.tracking.watchtime_url.as_ref()?.clone();
    let drained = sess.segments.drain(position_ms, continue_playing)?;
    let real_ms = (monotonic_now_ms - sess.started_at_ms).max(0);
    Some(PendingPlaybackPing::Watchtime {
        video_id: sess.video_id.clone(),
        session_generation: sess.session_generation,
        url,
        cpn: sess.tracking.client_playback_nonce.clone(),
        start_times: drained.start_seconds,
        end_times: drained.end_seconds,
        current_media_time: format_seconds(position_ms),
        real_time: format_seconds(real_ms),
        is_final,
        itag: sess.itag,
    })
}
