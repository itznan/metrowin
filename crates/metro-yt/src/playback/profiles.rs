use metro_core::{ContentHints, PlaybackNetworkState};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

const CLIENT_HEALTH_SCHEMA: u32 = 2;
const MAX_SUCCESS_BONUS_COUNT: i32 = 5;
const SUCCESS_BONUS: i32 = 2;
const MAX_CONSECUTIVE_FAILURES: i32 = 5;
const FAILURE_PENALTY: i32 = 18;
const COOLDOWN_PENALTY: i32 = 1_000;
const FAILURES_BEFORE_COOLDOWN: u32 = 2;
const DEFAULT_COOLDOWN_MS: i64 = 2 * 60 * 1_000;
const FORBIDDEN_COOLDOWN_MS: i64 = 10 * 60 * 1_000;
const MAX_PERSISTED_ENTRIES: usize = 128;
const WEB_PO_REJECTION_TTL_MS: i64 = 30 * 60 * 1_000;

pub const TOKENLESS_AUDIO_CLIENT: &str = "VISIONOS_0_1";
pub const TOKENLESS_AUDIO_PROFILE: &str = "VISIONOS_0_1__nopo";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PlayerClientProfileKind {
    WebRemix,
    Android,
    Ios,
    VisionOs,
    TvHtml5Embedded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PlaybackClientProfile {
    pub manifest_id: &'static str,
    pub profile_id: &'static str,
    pub client_name: &'static str,
    pub client_version: &'static str,
    pub kind: PlayerClientProfileKind,
    pub requires_po_token: bool,
    pub supports_video: bool,
    pub supports_sabr: bool,
    pub supports_direct: bool,
    pub base_priority: i32,
}

pub const PLAYBACK_PROFILES: &[PlaybackClientProfile] = &[
    PlaybackClientProfile {
        manifest_id: "IOS",
        profile_id: "IOS__nopo",
        client_name: "IOS",
        client_version: "20.10.4",
        kind: PlayerClientProfileKind::Ios,
        requires_po_token: false,
        supports_video: true,
        supports_sabr: true,
        supports_direct: true,
        base_priority: 100,
    },
    PlaybackClientProfile {
        manifest_id: "ANDROID",
        profile_id: "ANDROID__nopo",
        client_name: "ANDROID",
        client_version: "20.10.38",
        kind: PlayerClientProfileKind::Android,
        requires_po_token: false,
        supports_video: true,
        supports_sabr: false,
        supports_direct: true,
        base_priority: 95,
    },
    PlaybackClientProfile {
        manifest_id: "WEB_REMIX",
        profile_id: "WEB_REMIX__po",
        client_name: "WEB_REMIX",
        client_version: "1.20260707.12.00",
        kind: PlayerClientProfileKind::WebRemix,
        requires_po_token: true,
        supports_video: true,
        supports_sabr: true,
        supports_direct: true,
        base_priority: 90,
    },
    PlaybackClientProfile {
        manifest_id: "WEB_REMIX",
        profile_id: "WEB_REMIX__nopo",
        client_name: "WEB_REMIX",
        client_version: "1.20260707.12.00",
        kind: PlayerClientProfileKind::WebRemix,
        requires_po_token: false,
        supports_video: true,
        supports_sabr: true,
        supports_direct: true,
        base_priority: 80,
    },
    PlaybackClientProfile {
        manifest_id: "TVHTML5_SIMPLY_EMBEDDED_PLAYER",
        profile_id: "TVHTML5_SIMPLY_EMBEDDED_PLAYER__nopo",
        client_name: "TVHTML5_SIMPLY_EMBEDDED_PLAYER",
        client_version: "2.0",
        kind: PlayerClientProfileKind::TvHtml5Embedded,
        requires_po_token: false,
        supports_video: true,
        supports_sabr: false,
        supports_direct: true,
        base_priority: 75,
    },
    PlaybackClientProfile {
        manifest_id: "VISIONOS_0_1",
        profile_id: "VISIONOS_0_1__nopo",
        client_name: "VISIONOS",
        client_version: "0.1",
        kind: PlayerClientProfileKind::VisionOs,
        requires_po_token: false,
        supports_video: false,
        supports_sabr: false,
        supports_direct: true,
        base_priority: 65,
    },
];

pub fn manifest_id_from_profile_id(profile_id: Option<&str>) -> Option<&str> {
    let raw = profile_id?.trim();
    if raw.is_empty() {
        return None;
    }
    Some(
        raw.strip_suffix("__po")
            .or_else(|| raw.strip_suffix("__nopo"))
            .unwrap_or(raw),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ClientFailureKind {
    MediaForbidden,
    Token,
    Playability,
    PlayerRequest,
    MediaFailure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ClientHealthContent {
    Music,
    Podcast,
    Uploaded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ClientHealthScope {
    pub content: ClientHealthContent,
    pub authenticated: bool,
    pub want_video: bool,
}

impl ClientHealthScope {
    pub fn from_hints(hints: &ContentHints, authenticated: bool) -> Self {
        let content = if hints.is_uploaded == Some(true) {
            ClientHealthContent::Uploaded
        } else {
            ClientHealthContent::Music
        };
        Self {
            content,
            authenticated,
            want_video: hints.want_video,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientHealth {
    pub successes: u32,
    pub failures: u32,
    pub consecutive_failures: u32,
    pub last_failure: Option<ClientFailureKind>,
    pub last_failure_at_ms: Option<i64>,
    pub cooldown_until_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct HealthKey {
    client_id: String,
    scope: Option<ClientHealthScope>,
    account_hash: String,
    network_scope: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct PersistedEntry {
    client_id: String,
    scope: Option<ClientHealthScope>,
    account: String,
    network: String,
    health: ClientHealth,
}

#[derive(Debug, Serialize, Deserialize)]
struct HealthSnapshot {
    schema: u32,
    entries: Vec<PersistedEntry>,
}

/// Tracks per-client success/failure streaks and cooldowns scoped to `(account_hash, network_scope)`.
#[derive(Debug, Clone)]
pub struct ClientHealthTracker {
    entries: Arc<RwLock<HashMap<HealthKey, ClientHealth>>>,
}

impl Default for ClientHealthTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientHealthTracker {
    pub fn new() -> Self {
        Self {
            entries: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub fn account_fingerprint_hash(account_hint: &str) -> String {
        let digest = Sha1::digest(account_hint.as_bytes());
        let mut hex = String::with_capacity(32);
        for b in &digest[..16] {
            use std::fmt::Write;
            let _ = write!(hex, "{b:02x}");
        }
        hex
    }

    pub fn score_adjustment(
        &self,
        client_id: &str,
        scope: Option<ClientHealthScope>,
        account_hint: &str,
        net: &PlaybackNetworkState,
        now_ms: i64,
    ) -> i32 {
        let account_hash = Self::account_fingerprint_hash(account_hint);
        let net_scope = net.health_scope();
        let guard = self.entries.read().expect("health lock");
        let global = guard
            .get(&HealthKey {
                client_id: client_id.to_owned(),
                scope: None,
                account_hash: account_hash.clone(),
                network_scope: net_scope.clone(),
            })
            .cloned()
            .unwrap_or_default();
        let scoped = scope.and_then(|sc| {
            guard
                .get(&HealthKey {
                    client_id: client_id.to_owned(),
                    scope: Some(sc),
                    account_hash,
                    network_scope: net_scope,
                })
                .cloned()
        });
        health_score(&global, now_ms) + scoped.as_ref().map_or(0, |s| health_score(s, now_ms))
    }

    pub fn clients_in_cooldown(
        &self,
        scope: ClientHealthScope,
        account_hint: &str,
        net: &PlaybackNetworkState,
        now_ms: i64,
    ) -> HashSet<String> {
        let account_hash = Self::account_fingerprint_hash(account_hint);
        let net_scope = net.health_scope();
        let guard = self.entries.read().expect("health lock");
        guard
            .iter()
            .filter(|(k, h)| {
                k.account_hash == account_hash
                    && k.network_scope == net_scope
                    && (k.scope.is_none() || k.scope == Some(scope))
                    && h.cooldown_until_ms.is_some_and(|until| until > now_ms)
                    && matches!(
                        h.last_failure,
                        Some(ClientFailureKind::Playability | ClientFailureKind::PlayerRequest)
                    )
            })
            .map(|(k, _)| k.client_id.clone())
            .collect()
    }

    pub fn record_success(
        &self,
        client_id: &str,
        scope: Option<ClientHealthScope>,
        account_hint: &str,
        net: &PlaybackNetworkState,
    ) {
        let key = HealthKey {
            client_id: client_id.to_owned(),
            scope,
            account_hash: Self::account_fingerprint_hash(account_hint),
            network_scope: net.health_scope(),
        };
        let mut guard = self.entries.write().expect("health lock");
        let entry = guard.entry(key).or_default();
        entry.successes = entry.successes.saturating_add(1);
        entry.consecutive_failures = 0;
        entry.cooldown_until_ms = None;
    }

    pub fn record_failure(
        &self,
        client_id: &str,
        kind: ClientFailureKind,
        scope: Option<ClientHealthScope>,
        account_hint: &str,
        net: &PlaybackNetworkState,
        now_ms: i64,
    ) {
        let key = HealthKey {
            client_id: client_id.to_owned(),
            scope,
            account_hash: Self::account_fingerprint_hash(account_hint),
            network_scope: net.health_scope(),
        };
        let mut guard = self.entries.write().expect("health lock");
        let entry = guard.entry(key).or_default();
        entry.failures = entry.failures.saturating_add(1);
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        let cooldown = if kind == ClientFailureKind::MediaForbidden {
            FORBIDDEN_COOLDOWN_MS
        } else if entry.consecutive_failures >= FAILURES_BEFORE_COOLDOWN {
            DEFAULT_COOLDOWN_MS
        } else {
            0
        };
        entry.last_failure = Some(kind);
        entry.last_failure_at_ms = Some(now_ms);
        entry.cooldown_until_ms = (cooldown > 0).then_some(now_ms.saturating_add(cooldown));
    }

    /// Clears PLAYABILITY cooldowns recorded during a track resolve where EVERY client failed
    /// (indicating track unavailability, not client blockage).
    pub fn forgive_playability_failures_since(
        &self,
        since_ms: i64,
        account_hint: &str,
        net: &PlaybackNetworkState,
    ) {
        let account_hash = Self::account_fingerprint_hash(account_hint);
        let net_scope = net.health_scope();
        let mut guard = self.entries.write().expect("health lock");
        for (k, h) in guard.iter_mut() {
            if k.account_hash == account_hash
                && k.network_scope == net_scope
                && h.last_failure == Some(ClientFailureKind::Playability)
                && h.last_failure_at_ms.is_some_and(|t| t >= since_ms)
            {
                h.consecutive_failures = 0;
                h.cooldown_until_ms = None;
            }
        }
    }

    pub fn export_json(&self) -> String {
        let guard = self.entries.read().expect("health lock");
        let entries: Vec<PersistedEntry> = guard
            .iter()
            .take(MAX_PERSISTED_ENTRIES)
            .map(|(k, h)| PersistedEntry {
                client_id: k.client_id.clone(),
                scope: k.scope,
                account: k.account_hash.clone(),
                network: k.network_scope.clone(),
                health: h.clone(),
            })
            .collect();
        serde_json::to_string(&HealthSnapshot {
            schema: CLIENT_HEALTH_SCHEMA,
            entries,
        })
        .unwrap_or_default()
    }

    pub fn import_json(&self, raw: &str) {
        let Ok(snapshot) = serde_json::from_str::<HealthSnapshot>(raw) else {
            return;
        };
        if snapshot.schema != CLIENT_HEALTH_SCHEMA {
            return;
        }
        let mut guard = self.entries.write().expect("health lock");
        guard.clear();
        for entry in snapshot.entries.into_iter().take(MAX_PERSISTED_ENTRIES) {
            guard.insert(
                HealthKey {
                    client_id: entry.client_id,
                    scope: entry.scope,
                    account_hash: entry.account,
                    network_scope: entry.network,
                },
                entry.health,
            );
        }
    }
}

fn health_score(h: &ClientHealth, now_ms: i64) -> i32 {
    let ok = i32::try_from(h.successes)
        .unwrap_or(MAX_SUCCESS_BONUS_COUNT)
        .min(MAX_SUCCESS_BONUS_COUNT)
        * SUCCESS_BONUS;
    let streak = i32::try_from(h.consecutive_failures)
        .unwrap_or(MAX_CONSECUTIVE_FAILURES)
        .min(MAX_CONSECUTIVE_FAILURES)
        * FAILURE_PENALTY;
    let cooldown = if h.cooldown_until_ms.is_some_and(|u| u > now_ms) {
        COOLDOWN_PENALTY
    } else {
        0
    };
    ok - streak - cooldown
}

/// Remembers temporary web PO-token rejections (`WebPoTokenHealth.kt`) so resolver prefers `VISIONOS_0_1__nopo`.
#[derive(Debug, Default)]
pub struct WebPoTokenHealth {
    rejected_until_ms: RwLock<i64>,
}

impl WebPoTokenHealth {
    pub fn record_rejection(&self, now_ms: i64) {
        let mut g = self.rejected_until_ms.write().expect("po health lock");
        *g = now_ms.saturating_add(WEB_PO_REJECTION_TTL_MS);
    }

    pub fn tokens_rejected(&self, now_ms: i64) -> bool {
        now_ms < *self.rejected_until_ms.read().expect("po health lock")
    }

    pub fn reset(&self) {
        *self.rejected_until_ms.write().expect("po health lock") = 0;
    }
}

/// Ordered candidate selection policy for a resolution request given hints, health, and exclusions.
pub fn select_profiles(
    hints: &ContentHints,
    excluded: &HashSet<String>,
    health: &ClientHealthTracker,
    account_hint: &str,
    net: &PlaybackNetworkState,
    po_tokens_rejected: bool,
    now_ms: i64,
) -> Vec<PlaybackClientProfile> {
    if let Some(override_id) = hints.playback_client_override_id.as_deref() {
        let matching: Vec<_> = PLAYBACK_PROFILES
            .iter()
            .copied()
            .filter(|p| {
                (p.manifest_id == override_id || p.profile_id == override_id)
                    && !excluded.contains(p.profile_id)
                    && !excluded.contains(p.client_name)
            })
            .collect();
        if !matching.is_empty() {
            return matching;
        }
    }

    let scope = ClientHealthScope::from_hints(hints, !account_hint.is_empty());
    let cooling = health.clients_in_cooldown(scope, account_hint, net, now_ms);

    let mut candidates: Vec<(i32, PlaybackClientProfile)> = PLAYBACK_PROFILES
        .iter()
        .copied()
        .filter(|p| !excluded.contains(p.profile_id) && !excluded.contains(p.client_name))
        .filter(|p| !hints.want_video || p.supports_video)
        .filter(|p| hints.allow_sabr || !p.supports_sabr || p.supports_direct)
        .filter(|p| !cooling.contains(p.manifest_id) && !cooling.contains(p.client_name))
        .map(|p| {
            let mut score = p.base_priority
                + health.score_adjustment(p.manifest_id, Some(scope), account_hint, net, now_ms);
            if hints.sabr_first && p.supports_sabr {
                score += 40;
            }
            if po_tokens_rejected && !hints.want_video && p.profile_id == TOKENLESS_AUDIO_PROFILE {
                score += 200;
            }
            (score, p)
        })
        .collect();

    candidates.sort_by(|(sa, _), (sb, _)| sb.cmp(sa));
    candidates.into_iter().map(|(_, p)| p).collect()
}

pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}
