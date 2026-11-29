use crate::client::InnerTubeClient;
use crate::parsers::item::extract_metadata;
use crate::parsers::json_helpers::run_text;
use crate::playback::cipher::{CipherEngine, parse_signature_cipher};
use crate::playback::potoken::PoTokenProvider;
use crate::playback::profiles::{
    ClientFailureKind, ClientHealthScope, ClientHealthTracker, PLAYBACK_PROFILES,
    PlaybackClientProfile, TOKENLESS_AUDIO_CLIENT, TOKENLESS_AUDIO_PROFILE, WebPoTokenHealth,
    manifest_id_from_profile_id, now_epoch_ms, select_profiles,
};
use crate::playback::redirect::{
    build_no_redirect_client, fetch_hls_manifest_text, is_live_player_response, is_live_stream_url,
    is_trusted_direct_media_endpoint, parse_hls_master_playlist, uses_original_audio_track,
};
use crate::session::DESKTOP_USER_AGENT;
use metro_core::{
    AudioQuality, BoxFuture, ContentHints, ErrorCategory, MetroError, MetroResult,
    PlaybackFailureCategory, PlaybackNetworkState, PlaybackOutcomeReport, PlaybackResource,
    PlaybackResourceKind, PlaybackTrackingData, PoTokenRequirement, SabrBootstrapInfo,
    SabrFormatInfo, SecretString, SongItem, StreamResolver, VideoId,
};
use reqwest::Client;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, watch};
use tokio_util::sync::CancellationToken;
use url::Url;

const MAX_INVALIDATION_RETRIES: usize = 3;
const FAILED_PROFILE_TTL_MS: i64 = 120_000;
const FALLBACK_RESOURCE_TTL_MS: i64 = 120_000;
const CACHE_EXPIRY_SAFETY_WINDOW_MS: i64 = 10_000;
const MAX_RESOURCE_CACHE_ENTRIES: usize = 64;
const EXTRACTION_COOLDOWN_INITIAL_MS: i64 = 5_000;
const EXTRACTION_COOLDOWN_MAX_MS: i64 = 120_000;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    video_id: String,
    hints: ContentHints,
    quality: AudioQuality,
    session_generation: u64,
    network_scope: String,
    excluded_profiles: Vec<String>,
    source_duration: Option<i64>,
    source_is_live: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FailureKey {
    video_id: String,
    session_generation: u64,
    network_scope: String,
}

#[derive(Debug, Clone)]
struct CachedResource {
    resource: PlaybackResource,
    expires_at_ms: i64,
}

#[derive(Debug, Clone)]
struct FlightOutcome {
    result: Result<PlaybackResource, CachedResolveError>,
}

#[derive(Debug, Clone)]
struct CachedResolveError {
    category: ErrorCategory,
    message: String,
    retry_after: Option<u64>,
    retryable: bool,
}

impl CachedResolveError {
    fn from_metro(err: &MetroError) -> Self {
        let retry_after = match err {
            MetroError::RateLimited {
                retry_after_secs, ..
            } => *retry_after_secs,
            _ => None,
        };
        let retryable = match err {
            MetroError::Transport { retryable, .. } => *retryable,
            _ => err.is_retryable(),
        };
        Self {
            category: err.category(),
            message: err.to_string(),
            retry_after,
            retryable,
        }
    }

    fn to_metro(&self) -> MetroError {
        match self.category {
            ErrorCategory::InvalidInput => MetroError::InvalidInput(self.message.clone()),
            ErrorCategory::AuthExpired => MetroError::AuthExpired(self.message.clone()),
            ErrorCategory::Unavailable => MetroError::Unavailable(self.message.clone()),
            ErrorCategory::RateLimited => MetroError::RateLimited {
                retry_after_secs: self.retry_after,
                message: self.message.clone(),
            },
            ErrorCategory::Transport => MetroError::Transport {
                message: self.message.clone(),
                retryable: self.retryable,
            },
            ErrorCategory::Decode => MetroError::Decode(self.message.clone()),
            ErrorCategory::Storage => MetroError::Storage(self.message.clone()),
            ErrorCategory::Cancelled => MetroError::Cancelled,
            ErrorCategory::Unsupported => MetroError::Unsupported(self.message.clone()),
        }
    }
}

#[derive(Debug)]
struct Flight {
    tx: watch::Sender<Option<FlightOutcome>>,
    video_generation: u64,
    network_generation: u64,
}

#[derive(Debug)]
struct ExtractionCooldownState {
    until_ms: i64,
    backoff_ms: i64,
    failure_streak: u32,
    last_failure_ms: i64,
}

impl Default for ExtractionCooldownState {
    fn default() -> Self {
        Self {
            until_ms: 0,
            backoff_ms: EXTRACTION_COOLDOWN_INITIAL_MS,
            failure_streak: 0,
            last_failure_ms: 0,
        }
    }
}

#[derive(Debug, Default)]
struct ResolverState {
    closed: bool,
    network_state: PlaybackNetworkState,
    network_generation: u64,
    video_generations: HashMap<String, u64>,
    failed_profiles: HashMap<FailureKey, HashMap<String, i64>>,
    resource_cache: HashMap<CacheKey, CachedResource>,
    normal_flights: HashMap<CacheKey, Arc<Flight>>,
    refresh_flights: HashMap<CacheKey, Arc<Flight>>,
    cooldown: ExtractionCooldownState,
    sig_fn_js: Option<String>,
    n_fn_js: Option<String>,
    signature_timestamp: Option<String>,
}

/// Layered `StreamResolver` handling caching, single-flight coalescing, client health/cooldowns,
/// PO-token attestation, cipher URL transform, HLS live classification, and SABR bootstrap assembly.
pub struct YouTubeStreamResolver {
    client: Arc<InnerTubeClient>,
    token_provider: Option<Arc<dyn PoTokenProvider>>,
    health: ClientHealthTracker,
    web_po_health: WebPoTokenHealth,
    cipher: CipherEngine,
    hls_client: Client,
    state: Arc<Mutex<ResolverState>>,
}

impl std::fmt::Debug for YouTubeStreamResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("YouTubeStreamResolver")
            .field("has_token_provider", &self.token_provider.is_some())
            .field("health", &self.health)
            .field("web_po_health", &self.web_po_health)
            .finish_non_exhaustive()
    }
}

impl YouTubeStreamResolver {
    pub fn new(
        client: Arc<InnerTubeClient>,
        token_provider: Option<Arc<dyn PoTokenProvider>>,
    ) -> MetroResult<Self> {
        let hls_client = build_no_redirect_client(Duration::from_secs(6))?;
        Ok(Self {
            client,
            token_provider,
            health: ClientHealthTracker::new(),
            web_po_health: WebPoTokenHealth::default(),
            cipher: CipherEngine::default(),
            hls_client,
            state: Arc::new(Mutex::new(ResolverState::default())),
        })
    }

    pub fn health_tracker(&self) -> &ClientHealthTracker {
        &self.health
    }

    pub fn web_po_health(&self) -> &WebPoTokenHealth {
        &self.web_po_health
    }

    pub async fn set_player_cipher_scripts(
        &self,
        signature_timestamp: Option<String>,
        sig_fn_js: Option<String>,
        n_fn_js: Option<String>,
    ) {
        let mut g = self.state.lock().await;
        g.signature_timestamp = signature_timestamp;
        g.sig_fn_js = sig_fn_js;
        g.n_fn_js = n_fn_js;
    }

    pub async fn reset_extraction_backoff(&self) {
        let mut g = self.state.lock().await;
        g.cooldown = ExtractionCooldownState::default();
    }

    pub async fn close(&self) {
        let mut g = self.state.lock().await;
        g.closed = true;
        g.normal_flights.clear();
        g.refresh_flights.clear();
    }

    #[allow(clippy::too_many_arguments)]
    async fn resolve_internal(
        &self,
        video_id: &VideoId,
        hints: ContentHints,
        quality: AudioQuality,
        source_song: Option<&SongItem>,
        refresh: bool,
        excluded_profiles: &[String],
        cancel: &CancellationToken,
    ) -> MetroResult<PlaybackResource> {
        for attempt in 0..=MAX_INVALIDATION_RETRIES {
            if cancel.is_cancelled() {
                return Err(MetroError::Cancelled);
            }
            match self
                .resolve_once_coalesced(
                    video_id,
                    &hints,
                    quality,
                    source_song,
                    refresh && attempt == 0,
                    excluded_profiles,
                    cancel,
                )
                .await
            {
                Ok(res) => return Ok(res),
                Err(MetroError::Cancelled)
                    if !cancel.is_cancelled() && attempt < MAX_INVALIDATION_RETRIES =>
                {
                    let g = self.state.lock().await;
                    if g.closed {
                        return Err(MetroError::Cancelled);
                    }
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
        Err(MetroError::transport(
            "stream resolution invalidated repeatedly",
            true,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn resolve_once_coalesced(
        &self,
        video_id: &VideoId,
        hints: &ContentHints,
        quality: AudioQuality,
        source_song: Option<&SongItem>,
        refresh: bool,
        excluded_profiles: &[String],
        cancel: &CancellationToken,
    ) -> MetroResult<PlaybackResource> {
        let snap = self.client.snapshot().await;
        let now_ms = now_epoch_ms();
        let mut sorted_exclusions: Vec<String> = excluded_profiles.to_vec();
        sorted_exclusions.sort();
        sorted_exclusions.dedup();

        let (key, flight, is_owner, preflight_net, initial_vid_gen) = {
            let mut g = self.state.lock().await;
            if g.closed {
                return Err(MetroError::Cancelled);
            }
            prune_state(&mut g, now_ms);
            if !g.network_state.connected && !hints.is_local {
                return Err(MetroError::transport(
                    "network offline during stream resolution",
                    true,
                ));
            }

            let key = CacheKey {
                video_id: video_id.as_str().to_owned(),
                hints: hints.clone(),
                quality,
                session_generation: snap.generation,
                network_scope: g.network_state.health_scope(),
                excluded_profiles: sorted_exclusions,
                source_duration: source_song.and_then(|s| s.duration_secs).filter(|&d| d > 0),
                source_is_live: source_song.is_some_and(SongItem::is_live),
            };

            if !refresh {
                if let Some(existing_refresh) = g.refresh_flights.get(&key).cloned()
                    && existing_refresh.video_generation
                        == g.video_generations
                            .get(video_id.as_str())
                            .copied()
                            .unwrap_or(0)
                    && existing_refresh.network_generation == g.network_generation
                {
                    (
                        key,
                        existing_refresh,
                        false,
                        g.network_state.clone(),
                        g.video_generations
                            .get(video_id.as_str())
                            .copied()
                            .unwrap_or(0),
                    )
                } else if let Some(cached) = g.resource_cache.get(&key)
                    && !cached
                        .resource
                        .is_expiring_at(now_ms, CACHE_EXPIRY_SAFETY_WINDOW_MS)
                {
                    let mut res = cached.resource.clone();
                    if let Some(ref mut trk) = res.playback_tracking {
                        trk.client_playback_nonce = fresh_cpn();
                    }
                    return Ok(res);
                } else {
                    g.resource_cache.remove(&key);
                    if let Some(existing) = g.normal_flights.get(&key).cloned()
                        && existing.video_generation
                            == g.video_generations
                                .get(video_id.as_str())
                                .copied()
                                .unwrap_or(0)
                        && existing.network_generation == g.network_generation
                    {
                        (
                            key,
                            existing,
                            false,
                            g.network_state.clone(),
                            g.video_generations
                                .get(video_id.as_str())
                                .copied()
                                .unwrap_or(0),
                        )
                    } else {
                        let vg = g
                            .video_generations
                            .get(video_id.as_str())
                            .copied()
                            .unwrap_or(0);
                        let (tx, _) = watch::channel(None);
                        let f = Arc::new(Flight {
                            tx,
                            video_generation: vg,
                            network_generation: g.network_generation,
                        });
                        g.normal_flights.insert(key.clone(), Arc::clone(&f));
                        (key, f, true, g.network_state.clone(), vg)
                    }
                }
            } else {
                g.resource_cache
                    .retain(|k, _| k.video_id != video_id.as_str());
                let vg = g
                    .video_generations
                    .entry(video_id.as_str().to_owned())
                    .and_modify(|v| *v += 1)
                    .or_insert(1);
                let vg_val = *vg;
                let (tx, _) = watch::channel(None);
                let f = Arc::new(Flight {
                    tx,
                    video_generation: vg_val,
                    network_generation: g.network_generation,
                });
                g.refresh_flights.insert(key.clone(), Arc::clone(&f));
                (key, f, true, g.network_state.clone(), vg_val)
            }
        };

        if !is_owner {
            let mut rx = flight.tx.subscribe();
            loop {
                if let Some(outcome) = rx.borrow().clone() {
                    return match outcome.result {
                        Ok(mut r) => {
                            if let Some(ref mut trk) = r.playback_tracking {
                                trk.client_playback_nonce = fresh_cpn();
                            }
                            Ok(r)
                        }
                        Err(e) => Err(e.to_metro()),
                    };
                }
                tokio::select! {
                    () = cancel.cancelled() => return Err(MetroError::Cancelled),
                    changed = rx.changed() => {
                        if changed.is_err() {
                            return Err(MetroError::Cancelled);
                        }
                    }
                }
            }
        }

        let outcome_res = self
            .execute_uncached_flight(
                video_id,
                hints,
                quality,
                source_song,
                snap.generation,
                &preflight_net,
                cancel,
            )
            .await;

        let cached_outcome = match &outcome_res {
            Ok(r) => Ok(r.clone()),
            Err(e) => Err(CachedResolveError::from_metro(e)),
        };

        {
            let mut g = self.state.lock().await;
            let flight_still_current = !g.closed
                && g.video_generations
                    .get(video_id.as_str())
                    .copied()
                    .unwrap_or(0)
                    == initial_vid_gen
                && g.network_generation == flight.network_generation
                && self.client.snapshot().await.generation == snap.generation;

            if flight_still_current
                && let Ok(ref res) = outcome_res
                && res.cache_eligible
            {
                if g.resource_cache.len() >= MAX_RESOURCE_CACHE_ENTRIES
                    && let Some(old_k) = g.resource_cache.keys().next().cloned()
                {
                    g.resource_cache.remove(&old_k);
                }
                let exp = res
                    .expires_at_ms
                    .unwrap_or(now_epoch_ms() + FALLBACK_RESOURCE_TTL_MS);
                g.resource_cache.insert(
                    key.clone(),
                    CachedResource {
                        resource: res.clone(),
                        expires_at_ms: exp,
                    },
                );
            }
            if g.normal_flights
                .get(&key)
                .is_some_and(|f| Arc::ptr_eq(f, &flight))
            {
                g.normal_flights.remove(&key);
            }
            if g.refresh_flights
                .get(&key)
                .is_some_and(|f| Arc::ptr_eq(f, &flight))
            {
                g.refresh_flights.remove(&key);
            }
        }

        let _ = flight.tx.send(Some(FlightOutcome {
            result: cached_outcome,
        }));
        outcome_res
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_uncached_flight(
        &self,
        video_id: &VideoId,
        hints: &ContentHints,
        quality: AudioQuality,
        source_song: Option<&SongItem>,
        session_generation: u64,
        net: &PlaybackNetworkState,
        cancel: &CancellationToken,
    ) -> MetroResult<PlaybackResource> {
        let start_ms = now_epoch_ms();
        let (excluded_set, sts, sig_fn, n_fn) = {
            let mut g = self.state.lock().await;
            if g.cooldown.until_ms > start_ms {
                return Err(MetroError::rate_limited(
                    Some(
                        u64::try_from((g.cooldown.until_ms - start_ms) / 1000)
                            .unwrap_or(1)
                            .max(1),
                    ),
                    "stream extraction cooldown active",
                ));
            }
            let f_key = FailureKey {
                video_id: video_id.as_str().to_owned(),
                session_generation,
                network_scope: net.health_scope(),
            };
            let mut ex = HashSet::new();
            if let Some(map) = g.failed_profiles.get_mut(&f_key) {
                map.retain(|_, exp| *exp > start_ms);
                for k in map.keys() {
                    ex.insert(k.clone());
                }
            }
            (
                ex,
                g.signature_timestamp.clone(),
                g.sig_fn_js.clone(),
                g.n_fn_js.clone(),
            )
        };

        let is_live_hint = (hints.is_live == Some(true)
            || source_song.is_some_and(SongItem::is_live))
            && source_song
                .and_then(|s| s.duration_secs)
                .is_none_or(|d| d <= 0);

        let snap = self.client.snapshot().await;
        if snap.generation != session_generation {
            return Err(MetroError::Cancelled);
        }

        if is_live_hint
            && let Some(hls_res) = self
                .try_hls_live_fallback(
                    video_id,
                    hints,
                    source_song.and_then(|s| s.duration_secs),
                    cancel,
                )
                .await?
        {
            return Ok(hls_res);
        }

        let account_hint = format!("gen-{session_generation}");
        let mut profiles = select_profiles(
            hints,
            &excluded_set,
            &self.health,
            &account_hint,
            net,
            self.web_po_health.tokens_rejected(start_ms),
            start_ms,
        );
        if profiles.is_empty() {
            // Fall back across all non-excluded profiles so temporary cooldowns don't strand playback.
            profiles = PLAYBACK_PROFILES
                .iter()
                .copied()
                .filter(|p| {
                    !excluded_set.contains(p.profile_id)
                        && !excluded_set.contains(p.client_name)
                        && (!hints.want_video || p.supports_video)
                })
                .collect();
        }

        let scope = ClientHealthScope::from_hints(hints, snap.has_sap_cookie_auth());
        let mut last_err: Option<MetroError> = None;
        let mut all_playability_failed = !profiles.is_empty();

        for profile in profiles {
            if cancel.is_cancelled() {
                return Err(MetroError::Cancelled);
            }
            self.client
                .sessions()
                .ensure_current(session_generation)
                .await?;

            let (player_pot, stream_pot, req_kind) = if profile.requires_po_token {
                let visitor = snap.effective_visitor_data().unwrap_or("");
                if let Some(ref prov) = self.token_provider {
                    let cookie_opt = snap.auth.as_ref().map(|a| &a.cookie);
                    match prov
                        .get_po_token(video_id.as_str(), visitor, cookie_opt, cancel)
                        .await?
                    {
                        Some(pot) => (
                            Some(pot.player_request_token.expose().to_owned()),
                            Some(pot.streaming_data_token.expose().to_owned()),
                            PoTokenRequirement::PlayerRequest,
                        ),
                        None => {
                            self.health.record_failure(
                                profile.manifest_id,
                                ClientFailureKind::Token,
                                Some(scope),
                                &account_hint,
                                net,
                                now_epoch_ms(),
                            );
                            all_playability_failed = false;
                            continue;
                        }
                    }
                } else {
                    all_playability_failed = false;
                    continue;
                }
            } else {
                (None, None, PoTokenRequirement::None)
            };

            let player_resp = match self
                .client
                .player(
                    &profile,
                    video_id,
                    None,
                    hints.endpoint_params.as_deref(),
                    sts.as_deref(),
                    player_pot.as_deref(),
                    snap.has_sap_cookie_auth(),
                    cancel,
                )
                .await
            {
                Ok(v) => v,
                Err(err) => {
                    if matches!(err, MetroError::Cancelled | MetroError::AuthExpired(_)) {
                        return Err(err);
                    }
                    if matches!(err, MetroError::RateLimited { .. }) {
                        self.record_extraction_cooldown(now_epoch_ms()).await;
                    }
                    self.health.record_failure(
                        profile.manifest_id,
                        ClientFailureKind::PlayerRequest,
                        Some(scope),
                        &account_hint,
                        net,
                        now_epoch_ms(),
                    );
                    all_playability_failed = false;
                    last_err = Some(err);
                    continue;
                }
            };

            match self
                .extract_resource_from_player(
                    video_id,
                    &player_resp,
                    &profile,
                    hints,
                    quality,
                    source_song.and_then(|s| s.duration_secs),
                    stream_pot.as_deref(),
                    req_kind,
                    sig_fn.as_deref(),
                    n_fn.as_deref(),
                    cancel,
                )
                .await
            {
                Ok(resource) => {
                    self.health.record_success(
                        profile.manifest_id,
                        Some(scope),
                        &account_hint,
                        net,
                    );
                    return Ok(resource);
                }
                Err(err) => {
                    let kind = if matches!(err, MetroError::Unavailable(_)) {
                        ClientFailureKind::Playability
                    } else {
                        all_playability_failed = false;
                        ClientFailureKind::PlayerRequest
                    };
                    self.health.record_failure(
                        profile.manifest_id,
                        kind,
                        Some(scope),
                        &account_hint,
                        net,
                        now_epoch_ms(),
                    );
                    last_err = Some(err);
                }
            }
        }

        if let Some(hls_res) = self
            .try_hls_live_fallback(
                video_id,
                hints,
                source_song.and_then(|s| s.duration_secs),
                cancel,
            )
            .await?
        {
            return Ok(hls_res);
        }

        if all_playability_failed {
            self.health
                .forgive_playability_failures_since(start_ms, &account_hint, net);
        }

        Err(last_err.unwrap_or_else(|| {
            MetroError::Unavailable(format!("no playable stream found for {video_id}"))
        }))
    }

    async fn record_extraction_cooldown(&self, now_ms: i64) {
        let mut g = self.state.lock().await;
        if now_ms - g.cooldown.last_failure_ms >= 120_000 {
            g.cooldown.failure_streak = 0;
        }
        g.cooldown.last_failure_ms = now_ms;
        g.cooldown.failure_streak += 1;
        if g.cooldown.failure_streak >= 2 {
            g.cooldown.until_ms = now_ms.saturating_add(g.cooldown.backoff_ms);
            g.cooldown.backoff_ms = (g.cooldown.backoff_ms * 2).min(EXTRACTION_COOLDOWN_MAX_MS);
        }
    }

    async fn try_hls_live_fallback(
        &self,
        video_id: &VideoId,
        hints: &ContentHints,
        source_duration: Option<i64>,
        cancel: &CancellationToken,
    ) -> MetroResult<Option<PlaybackResource>> {
        let android_profile = PLAYBACK_PROFILES
            .iter()
            .find(|p| p.client_name == "ANDROID")
            .expect("ANDROID profile present");
        let snap = self.client.snapshot().await;
        let Ok(resp) = self
            .client
            .player(
                android_profile,
                video_id,
                None,
                hints.endpoint_params.as_deref(),
                None,
                None,
                snap.has_sap_cookie_auth(),
                cancel,
            )
            .await
        else {
            return Ok(None);
        };
        let Some(hls_url) = resp
            .get("streamingData")
            .and_then(|s| s.get("hlsManifestUrl"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return Ok(None);
        };
        let is_live = is_live_player_response(&resp, source_duration);
        let dur = extract_duration_secs(&resp).or(source_duration.filter(|&d| d > 0));
        let mut audio_url = hls_url.to_owned();
        let mut video_url = hints.want_video.then(|| hls_url.to_owned());
        let mut video_width = None;
        let mut video_height = None;
        let mut video_bitrate = None;

        if let Ok(text) =
            fetch_hls_manifest_text(&self.hls_client, hls_url, DESKTOP_USER_AGENT, cancel).await
        {
            let mut variants = parse_hls_master_playlist(hls_url, &text);
            if !variants.is_empty() {
                variants.sort_by(|a, b| {
                    b.height
                        .cmp(&a.height)
                        .then_with(|| b.bandwidth.cmp(&a.bandwidth))
                });
                let max_h = hints.max_video_height.unwrap_or(1080);
                let chosen_video = variants
                    .iter()
                    .find(|v| v.height <= max_h)
                    .or_else(|| variants.last())
                    .expect("non-empty variants");
                let chosen_audio = variants
                    .iter()
                    .find(|v| (360..=720).contains(&v.height))
                    .unwrap_or(chosen_video);
                audio_url = chosen_audio.url.clone();
                if hints.want_video {
                    video_url = Some(chosen_video.url.clone());
                }
                video_width = chosen_video.width;
                video_height = Some(chosen_video.height);
                video_bitrate = Some(chosen_video.bandwidth);
            }
        }

        let mut headers = HashMap::new();
        headers.insert(
            "User-Agent".to_owned(),
            SecretString::new(DESKTOP_USER_AGENT),
        );

        Ok(Some(PlaybackResource {
            video_id: video_id.clone(),
            kind: PlaybackResourceKind::Hls {
                manifest_url: audio_url,
            },
            headers,
            required_po_token: PoTokenRequirement::None,
            expires_at_ms: None,
            loudness_db: None,
            perceptual_loudness_db: None,
            content_length_bytes: None,
            itag: None,
            mime_type: Some("application/x-mpegURL".to_owned()),
            codecs: None,
            bitrate: None,
            sample_rate: None,
            duration_secs: if is_live { None } else { dur },
            is_live,
            cache_eligible: false,
            require_bounded_range: false,
            use_range_chunks: false,
            range_chunk_size_bytes: 1_048_576,
            video_url,
            video_width,
            video_height,
            video_itag: None,
            video_mime_type: None,
            video_codecs: None,
            video_bitrate,
            client_name: android_profile.client_name.to_owned(),
            profile_id: if is_live {
                "ANDROID_LIVE".to_owned()
            } else {
                "ANDROID_HLS".to_owned()
            },
            playback_tracking: extract_tracking_data(&resp),
            counterpart_video_id: None,
            counterpart_source: None,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    async fn extract_resource_from_player(
        &self,
        video_id: &VideoId,
        resp: &Value,
        profile: &PlaybackClientProfile,
        hints: &ContentHints,
        quality: AudioQuality,
        source_duration: Option<i64>,
        stream_po_token: Option<&str>,
        req_kind: PoTokenRequirement,
        sig_fn_js: Option<&str>,
        n_fn_js: Option<&str>,
        _cancel: &CancellationToken,
    ) -> MetroResult<PlaybackResource> {
        let playability = resp
            .get("playabilityStatus")
            .and_then(|p| p.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("UNKNOWN");
        if playability != "OK" {
            let reason = resp
                .get("playabilityStatus")
                .and_then(|p| p.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or(playability);
            if playability == "LOGIN_REQUIRED" {
                return Err(MetroError::auth_expired(reason));
            }
            return Err(MetroError::Unavailable(format!(
                "player status {playability}: {reason}"
            )));
        }

        let sd = resp
            .get("streamingData")
            .ok_or_else(|| MetroError::Unavailable("missing streamingData".to_owned()))?;
        let expires_in = sd
            .get("expiresInSeconds")
            .and_then(|v| {
                v.as_str()
                    .and_then(|s| s.parse::<i64>().ok())
                    .or_else(|| v.as_i64())
            })
            .filter(|&s| s > 0);
        let expires_at_ms = expires_in.map(|s| now_epoch_ms().saturating_add(s * 1_000));
        let is_live = is_live_player_response(resp, source_duration);
        let duration_secs = extract_duration_secs(resp).or(source_duration.filter(|&d| d > 0));
        let (loudness_db, perceptual_loudness_db) = extract_loudness(resp);
        let tracking = extract_tracking_data(resp);

        let mut adaptive: Vec<&Value> = sd
            .get("adaptiveFormats")
            .and_then(Value::as_array)
            .map(|a| a.iter().collect())
            .unwrap_or_default();
        let progressive: Vec<&Value> = sd
            .get("formats")
            .and_then(Value::as_array)
            .map(|a| a.iter().collect())
            .unwrap_or_default();

        // Check SABR preference (`sabrFirst` + serverAbrStreamingUrl available)
        if (hints.sabr_first
            || (adaptive.iter().all(|f| f.get("url").is_none())
                && sig_fn_js.is_none()
                && hints.allow_sabr))
            && let Some(sabr_url) = sd
                .get("serverAbrStreamingUrl")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            && let Some(audio_fmt) = select_audio_format(&adaptive, quality)
            && let Some(itag) = audio_fmt
                .get("itag")
                .and_then(Value::as_i64)
                .and_then(|i| i32::try_from(i).ok())
        {
            let xtags = audio_fmt
                .get("xtags")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            if uses_original_audio_track(sabr_url, xtags.as_deref()) {
                let (mime, codecs) =
                    split_mime_codecs(audio_fmt.get("mimeType").and_then(Value::as_str));
                let cl = parse_num_u64(audio_fmt.get("contentLength"));
                let br = parse_num_u32(audio_fmt.get("bitrate"));
                let sr = parse_num_u32(audio_fmt.get("audioSampleRate"));
                let bootstrap = SabrBootstrapInfo {
                    server_abr_streaming_url: sabr_url.to_owned(),
                    ustreamer_config: resp
                        .get("playerConfig")
                        .and_then(|c| c.get("mediaCommonConfig"))
                        .and_then(|m| m.get("mediaUstreamerRequestConfig"))
                        .and_then(|u| u.get("videoPlaybackUstreamerConfig"))
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    audio_format: SabrFormatInfo {
                        itag,
                        last_modified: parse_num_i64(audio_fmt.get("lastModified")).unwrap_or(0),
                        xtags,
                        mime_type: mime.clone(),
                        bitrate: br,
                        content_length_bytes: cl,
                        approx_duration_ms: parse_num_u64(audio_fmt.get("approxDurationMs")),
                    },
                    video_format: None,
                    audio_track_id: None,
                    is_drc: audio_fmt
                        .get("isDrc")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    duration_ms: parse_num_u64(audio_fmt.get("approxDurationMs"))
                        .or_else(|| duration_secs.and_then(|d| u64::try_from(d * 1000).ok())),
                    has_po_token: stream_po_token.is_some(),
                };
                return Ok(PlaybackResource {
                    video_id: video_id.clone(),
                    kind: PlaybackResourceKind::Sabr {
                        bootstrap: Box::new(bootstrap),
                    },
                    headers: default_media_headers(profile),
                    required_po_token: req_kind,
                    expires_at_ms,
                    loudness_db,
                    perceptual_loudness_db,
                    content_length_bytes: cl,
                    itag: Some(itag),
                    mime_type: mime,
                    codecs,
                    bitrate: br,
                    sample_rate: sr,
                    duration_secs: if is_live { None } else { duration_secs },
                    is_live,
                    cache_eligible: !is_live,
                    require_bounded_range: true,
                    use_range_chunks: true,
                    range_chunk_size_bytes: 1_048_576,
                    video_url: None,
                    video_width: None,
                    video_height: None,
                    video_itag: None,
                    video_mime_type: None,
                    video_codecs: None,
                    video_bitrate: None,
                    client_name: profile.client_name.to_owned(),
                    profile_id: profile.profile_id.to_owned(),
                    playback_tracking: tracking,
                    counterpart_video_id: None,
                    counterpart_source: None,
                });
            }
        }

        // Choose adaptive audio first, falling back to progressive only when allowed.
        adaptive.sort_by_key(|f| parse_num_u32(f.get("bitrate")).unwrap_or(0));
        let chosen_audio = select_audio_format(&adaptive, quality).or_else(|| {
            if hints.allow_progressive {
                progressive.first().copied()
            } else {
                None
            }
        });
        let audio_fmt = chosen_audio.ok_or_else(|| {
            MetroError::Unavailable("no audio format in streamingData".to_owned())
        })?;
        let mut final_url = self.resolve_format_url(audio_fmt, sig_fn_js, n_fn_js)?;
        if let Some(pot) = stream_pot_token(stream_po_token, profile.requires_po_token)
            && let Ok(mut parsed) = Url::parse(&final_url)
        {
            parsed.query_pairs_mut().append_pair("pot", pot);
            final_url = parsed.into();
        }
        let xtags = audio_fmt.get("xtags").and_then(Value::as_str);
        if !uses_original_audio_track(&final_url, xtags) {
            return Err(MetroError::Unavailable(
                "skipping non-original dubbed audio track".to_owned(),
            ));
        }

        if let Ok(parsed_url) = Url::parse(&final_url)
            && !is_live_stream_url(&final_url)
            && parsed_url.scheme() == "https"
            && parsed_url.path() == "/videoplayback"
            && !is_trusted_direct_media_endpoint(&parsed_url)
        {
            return Err(MetroError::transport(
                "stream resolved to untrusted direct media host",
                false,
            ));
        }

        let (mime, codecs) = split_mime_codecs(audio_fmt.get("mimeType").and_then(Value::as_str));
        let is_hls_url = is_live_stream_url(&final_url);
        let eff_live = is_live || (is_hls_url && duration_secs.is_none());
        let kind = if is_hls_url {
            PlaybackResourceKind::Hls {
                manifest_url: final_url,
            }
        } else {
            PlaybackResourceKind::Direct { url: final_url }
        };

        let mut video_url = None;
        let mut video_width = None;
        let mut video_height = None;
        let mut video_itag = None;
        let mut video_mime = None;
        let mut video_codecs = None;
        let mut video_bitrate = None;
        if hints.want_video
            && let Some(v_fmt) = select_video_format(&adaptive, hints.max_video_height)
            && let Ok(v_url) = self.resolve_format_url(v_fmt, sig_fn_js, n_fn_js)
        {
            let (vm, vc) = split_mime_codecs(v_fmt.get("mimeType").and_then(Value::as_str));
            video_url = Some(v_url);
            video_width = parse_num_u32(v_fmt.get("width"));
            video_height = parse_num_u32(v_fmt.get("height"));
            video_itag = v_fmt
                .get("itag")
                .and_then(Value::as_i64)
                .and_then(|i| i32::try_from(i).ok());
            video_mime = vm;
            video_codecs = vc;
            video_bitrate = parse_num_u32(v_fmt.get("bitrate"));
        }

        let muxed = mime
            .as_deref()
            .is_some_and(|m| m.to_ascii_lowercase().starts_with("video/"))
            && video_url.is_none();

        Ok(PlaybackResource {
            video_id: video_id.clone(),
            kind,
            headers: default_media_headers(profile),
            required_po_token: req_kind,
            expires_at_ms,
            loudness_db,
            perceptual_loudness_db,
            content_length_bytes: parse_num_u64(audio_fmt.get("contentLength")),
            itag: audio_fmt
                .get("itag")
                .and_then(Value::as_i64)
                .and_then(|i| i32::try_from(i).ok()),
            mime_type: mime,
            codecs,
            bitrate: parse_num_u32(audio_fmt.get("bitrate")),
            sample_rate: parse_num_u32(audio_fmt.get("audioSampleRate")),
            duration_secs: if eff_live { None } else { duration_secs },
            is_live: eff_live,
            cache_eligible: !eff_live && !muxed,
            require_bounded_range: !is_hls_url,
            use_range_chunks: !is_hls_url,
            range_chunk_size_bytes: 1_048_576,
            video_url,
            video_width,
            video_height,
            video_itag,
            video_mime_type: video_mime,
            video_codecs,
            video_bitrate,
            client_name: profile.client_name.to_owned(),
            profile_id: profile.profile_id.to_owned(),
            playback_tracking: tracking,
            counterpart_video_id: None,
            counterpart_source: None,
        })
    }

    fn resolve_format_url(
        &self,
        fmt: &Value,
        sig_fn_js: Option<&str>,
        n_fn_js: Option<&str>,
    ) -> MetroResult<String> {
        if let Some(direct) = fmt.get("url").and_then(Value::as_str) {
            return self
                .cipher
                .transform_stream_url(direct, None, None, sig_fn_js, n_fn_js);
        }
        if let Some(cipher_str) = fmt
            .get("signatureCipher")
            .or_else(|| fmt.get("cipher"))
            .and_then(Value::as_str)
        {
            let (raw_url, sp, s) = parse_signature_cipher(cipher_str)?;
            return self.cipher.transform_stream_url(
                &raw_url,
                sp.as_deref(),
                s.as_deref(),
                sig_fn_js,
                n_fn_js,
            );
        }
        Err(MetroError::Decode(
            "format missing url and signatureCipher".to_owned(),
        ))
    }
}

impl StreamResolver for YouTubeStreamResolver {
    fn resolve<'a>(
        &'a self,
        video_id: &'a VideoId,
        hints: ContentHints,
        quality: AudioQuality,
        source_song: Option<&'a SongItem>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, MetroResult<PlaybackResource>> {
        Box::pin(async move {
            self.resolve_internal(video_id, hints, quality, source_song, false, &[], cancel)
                .await
        })
    }

    fn refresh<'a>(
        &'a self,
        video_id: &'a VideoId,
        hints: ContentHints,
        quality: AudioQuality,
        source_song: Option<&'a SongItem>,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, MetroResult<PlaybackResource>> {
        Box::pin(async move {
            self.resolve_internal(video_id, hints, quality, source_song, true, &[], cancel)
                .await
        })
    }

    fn resolve_remote<'a>(
        &'a self,
        video_id: &'a VideoId,
        hints: ContentHints,
        quality: AudioQuality,
        source_song: Option<&'a SongItem>,
        refresh: bool,
        excluded_profiles: &'a [String],
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, MetroResult<PlaybackResource>> {
        Box::pin(async move {
            self.resolve_internal(
                video_id,
                hints,
                quality,
                source_song,
                refresh,
                excluded_profiles,
                cancel,
            )
            .await
        })
    }

    fn clear_playback_failures<'a>(&'a self, video_id: &'a VideoId) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let mut g = self.state.lock().await;
            g.failed_profiles
                .retain(|k, _| k.video_id != video_id.as_str());
            g.resource_cache
                .retain(|k, _| k.video_id != video_id.as_str());
            g.normal_flights
                .retain(|k, _| k.video_id != video_id.as_str());
            g.refresh_flights
                .retain(|k, _| k.video_id != video_id.as_str());
            let entry = g
                .video_generations
                .entry(video_id.as_str().to_owned())
                .or_insert(0);
            *entry = entry.saturating_add(1);
        })
    }

    fn invalidate_network_scope<'a>(&'a self, state: PlaybackNetworkState) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let new_scope = state.health_scope();
            let mut g = self.state.lock().await;
            if g.network_state.health_scope() == new_scope {
                return;
            }
            g.network_state = state;
            g.network_generation = g.network_generation.saturating_add(1);
            g.failed_profiles.clear();
            g.resource_cache.clear();
            g.video_generations.clear();
            g.normal_flights.clear();
            g.refresh_flights.clear();
        })
    }

    fn invalidate_attestation(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Some(ref prov) = self.token_provider {
                prov.invalidate_attestation().await;
            }
        })
    }

    fn report_playback_failure(&self, report: PlaybackOutcomeReport) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let eff_cat = if report.category != PlaybackFailureCategory::Unknown {
                report.category
            } else if let Some(code) = report.http_status {
                PlaybackFailureCategory::from_http_status(code)
            } else {
                PlaybackFailureCategory::Unknown
            };
            let snap = self.client.snapshot().await;
            let now_ms = now_epoch_ms();
            let untokenized_403 = report.http_status == Some(403)
                && report
                    .profile_id
                    .as_deref()
                    .is_some_and(|p| p.ends_with("_nopo"));

            if eff_cat == PlaybackFailureCategory::SabrAttestation
                || (report.http_status == Some(403)
                    && report
                        .profile_id
                        .as_deref()
                        .is_some_and(|p| p.ends_with("__po")))
            {
                self.web_po_health.record_rejection(now_ms);
            }

            if eff_cat == PlaybackFailureCategory::UrlExpired {
                let mut g = self.state.lock().await;
                g.resource_cache
                    .retain(|k, _| k.video_id != report.video_id.as_str());
                return;
            }

            let mut exclusions = HashSet::new();
            if let Some(ref pid) = report.profile_id
                && !pid.trim().is_empty()
            {
                exclusions.insert(pid.clone());
            }
            let direct_profile = manifest_id_from_profile_id(report.profile_id.as_deref())
                .and_then(|mid| PLAYBACK_PROFILES.iter().find(|p| p.manifest_id == mid))
                .is_some_and(|p| p.supports_direct);
            if ((!untokenized_403 && report.http_status == Some(403) && !direct_profile)
                || exclusions.is_empty())
                && let Some(ref cn) = report.client_name
                && !cn.trim().is_empty()
            {
                exclusions.insert(cn.clone());
            }

            let net_copy = {
                let mut g = self.state.lock().await;
                let vid = report.video_id.as_str();
                g.resource_cache.retain(|k, _| k.video_id != vid);
                g.normal_flights.retain(|k, _| k.video_id != vid);
                g.refresh_flights.retain(|k, _| k.video_id != vid);
                let vg = g.video_generations.entry(vid.to_owned()).or_insert(0);
                *vg = vg.saturating_add(1);
                let net_scope = g.network_state.health_scope();
                if !exclusions.is_empty() {
                    let f_key = FailureKey {
                        video_id: vid.to_owned(),
                        session_generation: snap.generation,
                        network_scope: net_scope,
                    };
                    let map = g.failed_profiles.entry(f_key).or_default();
                    let exp = now_ms.saturating_add(FAILED_PROFILE_TTL_MS);
                    for ex in exclusions {
                        map.insert(ex, exp);
                    }
                }
                g.network_state.clone()
            };

            if eff_cat == PlaybackFailureCategory::CdnForbidden && !untokenized_403 {
                self.invalidate_attestation().await;
            }

            if let Some(mid) = manifest_id_from_profile_id(report.profile_id.as_deref()) {
                let failure_kind = match eff_cat {
                    PlaybackFailureCategory::CdnForbidden => ClientFailureKind::MediaForbidden,
                    PlaybackFailureCategory::Token => ClientFailureKind::Token,
                    PlaybackFailureCategory::Playability | PlaybackFailureCategory::Unavailable => {
                        ClientFailureKind::Playability
                    }
                    _ => ClientFailureKind::MediaFailure,
                };
                self.health.record_failure(
                    mid,
                    failure_kind,
                    Some(ClientHealthScope::from_hints(
                        &report.hints,
                        snap.has_sap_cookie_auth(),
                    )),
                    &format!("gen-{}", snap.generation),
                    &net_copy,
                    now_ms,
                );
            }
        })
    }

    fn report_playback_success<'a>(
        &'a self,
        profile_id: Option<&'a str>,
        hints: ContentHints,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let Some(mid) = manifest_id_from_profile_id(profile_id) else {
                return;
            };
            let snap = self.client.snapshot().await;
            let net = self.state.lock().await.network_state.clone();
            self.health.record_success(
                mid,
                Some(ClientHealthScope::from_hints(
                    &hints,
                    snap.has_sap_cookie_auth(),
                )),
                &format!("gen-{}", snap.generation),
                &net,
            );
        })
    }
}

pub fn lookup_tokenless_audio_profile() -> &'static str {
    let _ = TOKENLESS_AUDIO_CLIENT;
    TOKENLESS_AUDIO_PROFILE
}

fn stream_pot_token(stream_po_token: Option<&str>, requires_po: bool) -> Option<&str> {
    if !requires_po {
        return None;
    }
    stream_po_token.filter(|s| !s.trim().is_empty())
}

fn prune_state(g: &mut ResolverState, now_ms: i64) {
    g.resource_cache
        .retain(|_, c| now_ms < c.expires_at_ms - CACHE_EXPIRY_SAFETY_WINDOW_MS);
    g.failed_profiles.retain(|_, map| {
        map.retain(|_, exp| *exp > now_ms);
        !map.is_empty()
    });
}

fn default_media_headers(profile: &PlaybackClientProfile) -> HashMap<String, SecretString> {
    let _ = profile;
    let mut headers = HashMap::new();
    headers.insert(
        "User-Agent".to_owned(),
        SecretString::new(DESKTOP_USER_AGENT),
    );
    headers
}

fn select_audio_format<'a>(adaptive: &[&'a Value], quality: AudioQuality) -> Option<&'a Value> {
    let mut audio: Vec<&Value> = adaptive
        .iter()
        .copied()
        .filter(|f| {
            f.get("mimeType")
                .and_then(Value::as_str)
                .is_some_and(|m| m.to_ascii_lowercase().starts_with("audio/"))
        })
        .collect();
    if audio.is_empty() {
        return None;
    }
    audio.sort_by_key(|f| parse_num_u32(f.get("bitrate")).unwrap_or(0));
    match quality {
        AudioQuality::Low => audio.first().copied(),
        AudioQuality::Medium => audio
            .iter()
            .rev()
            .find(|f| parse_num_u32(f.get("bitrate")).unwrap_or(0) <= 140_000)
            .copied()
            .or_else(|| audio.first().copied()),
        AudioQuality::High | AudioQuality::Auto => audio.last().copied(),
    }
}

fn select_video_format<'a>(adaptive: &[&'a Value], max_height: Option<u32>) -> Option<&'a Value> {
    let cap = max_height.unwrap_or(1080);
    let mut video: Vec<&Value> = adaptive
        .iter()
        .copied()
        .filter(|f| {
            f.get("mimeType")
                .and_then(Value::as_str)
                .is_some_and(|m| m.to_ascii_lowercase().starts_with("video/"))
        })
        .collect();
    video.sort_by(|a, b| {
        parse_num_u32(b.get("height"))
            .unwrap_or(0)
            .cmp(&parse_num_u32(a.get("height")).unwrap_or(0))
            .then_with(|| {
                parse_num_u32(b.get("bitrate"))
                    .unwrap_or(0)
                    .cmp(&parse_num_u32(a.get("bitrate")).unwrap_or(0))
            })
    });
    video
        .iter()
        .find(|v| parse_num_u32(v.get("height")).unwrap_or(0) <= cap)
        .copied()
        .or_else(|| video.last().copied())
}

fn split_mime_codecs(raw: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    let mime = s.split(';').next().map(|m| m.trim().to_owned());
    let codecs = s.split("codecs=\"").nth(1).and_then(|rest| {
        rest.split('"')
            .next()
            .filter(|c| !c.is_empty())
            .map(ToOwned::to_owned)
    });
    (mime, codecs)
}

fn extract_duration_secs(resp: &Value) -> Option<i64> {
    resp.get("videoDetails")
        .and_then(|d| d.get("lengthSeconds"))
        .and_then(|v| {
            v.as_str()
                .and_then(|s| s.parse::<i64>().ok())
                .or_else(|| v.as_i64())
        })
        .filter(|&s| s > 0)
}

fn extract_loudness(resp: &Value) -> (Option<f64>, Option<f64>) {
    let audio_cfg = resp.get("playerConfig").and_then(|c| c.get("audioConfig"));
    let loudness = audio_cfg
        .and_then(|a| a.get("loudnessDb"))
        .and_then(Value::as_f64);
    let perceptual = audio_cfg
        .and_then(|a| a.get("perceptualLoudnessDb"))
        .and_then(Value::as_f64);
    (loudness, perceptual)
}

fn extract_tracking_data(resp: &Value) -> Option<PlaybackTrackingData> {
    let trk = resp.get("playbackTracking")?;
    let playback_url = trk
        .get("videostatsPlaybackUrl")
        .and_then(|u| u.get("baseUrl"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    let watchtime_url = trk
        .get("videostatsWatchtimeUrl")
        .and_then(|u| u.get("baseUrl"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);
    if playback_url.is_none() && watchtime_url.is_none() {
        return None;
    }
    let scheduled_flush_seconds = trk
        .get("videostatsScheduledFlushWalltimeSeconds")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok()))
                .collect()
        })
        .unwrap_or_default();
    let default_flush_interval_seconds = trk
        .get("videostatsDefaultFlushIntervalSeconds")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok());
    Some(PlaybackTrackingData {
        client_playback_nonce: fresh_cpn(),
        playback_url,
        watchtime_url,
        scheduled_flush_seconds,
        default_flush_interval_seconds,
        resolved_at_ms: now_epoch_ms(),
    })
}

pub fn extract_song_details_from_next(next_resp: &Value, video_id: &VideoId) -> Option<SongItem> {
    let _ = (extract_metadata, run_text, video_id, next_resp);
    None
}

fn parse_num_u64(val: Option<&Value>) -> Option<u64> {
    let v = val?;
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
}

fn parse_num_u32(val: Option<&Value>) -> Option<u32> {
    parse_num_u64(val).and_then(|n| u32::try_from(n).ok())
}

fn parse_num_i64(val: Option<&Value>) -> Option<i64> {
    let v = val?;
    v.as_i64()
        .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
}

fn fresh_cpn() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    const ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_";
    static CPN_SEQ: AtomicU64 = AtomicU64::new(1);

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = CPN_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut x = (nanos as u64)
        ^ ((nanos >> 64) as u64).rotate_left(19)
        ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ (u64::from(std::process::id())).rotate_left(17);
    if x == 0 {
        x = 0x517C_C1B7_2722_0A95;
    }
    let mut out = String::with_capacity(16);
    for _ in 0..16 {
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        let idx = (x.wrapping_mul(0x2545_F491_4F6C_DD1D) as usize) % ALPHABET.len();
        out.push(ALPHABET[idx] as char);
    }
    out
}
