//! YouTube Music InnerTube provider crate (isolated from SQLite, Windows OS, and UI).

pub mod client;
pub mod http;
pub mod parsers;
pub mod playback;
pub mod session;

pub use client::InnerTubeClient;
pub use http::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_REQUEST_TIMEOUT, FEED_RESPONSE_LIMIT, HttpTransportConfig,
    SMALL_RESPONSE_LIMIT,
};
pub use playback::cipher::{CipherEngine, extract_signature_timestamp};
pub use playback::potoken::{
    BgutilHttpPoTokenProvider, PoTokenProvider, PoTokenProviderCapabilities, PoTokenProviderKind,
    PoTokenResult, is_trusted_attestation_interpreter_url, parse_webpage_attestation_context,
};
pub use playback::profiles::{
    ClientFailureKind, ClientHealth, ClientHealthScope, ClientHealthTracker, PlaybackClientProfile,
    WebPoTokenHealth, select_profiles,
};
pub use playback::redirect::{
    HlsStreamVariant, is_live_player_response, is_live_stream_url,
    is_trusted_direct_media_endpoint, normalize_playback_stats_url, parse_hls_master_playlist,
    uses_original_audio_track,
};
pub use playback::reporting::{
    PendingPlaybackPing, WatchTimeDrained, WatchTimeSchedule, WatchTimeSegments,
    YouTubePlaybackReporter,
};
pub use playback::resolver::YouTubeStreamResolver;
pub use playback::sabr::{
    MAX_NO_PROGRESS_REQUESTS, MAX_SABR_TOKEN_BYTES, PROTECTION_ATTESTATION_PENDING, SabrChunk,
    SabrChunkCollector, SabrResponseStatus, UmpPart, parse_sabr_response_packet, parse_ump_parts,
};
pub use session::{
    AuthCredentials, InnerTubeClientKind, InnerTubeEndpoints, SessionManager, SessionSnapshot,
    YouTubeLocale, compute_sapisid_authorization, has_sap_cookie, is_expired_youtube_status,
    is_youtube_logged_out, sanitize_auth_user, sanitize_cookie_string, sanitize_data_sync_id,
};

use metro_core::{API_VERSION, CorrelationId, MetroError, MetroResult, SecretString};
use serde::{Deserialize, Serialize};

pub const PROVIDER_NAME: &str = "youtube-music";

/// Summary of provider readiness and configuration without exposing credential internals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStatus {
    pub provider: &'static str,
    pub api_version: u32,
    pub authenticated: bool,
}

/// Validates session cookie input cleanly without leaking the secret into logs or errors.
pub fn probe_provider_status(
    corr_id: CorrelationId,
    cookie: Option<&SecretString>,
) -> MetroResult<ProviderStatus> {
    let authenticated = match cookie {
        Some(c) if c.expose().trim().is_empty() => {
            return Err(MetroError::InvalidInput(format!(
                "[{corr_id}] cookie header must not be blank"
            )));
        }
        Some(c) => has_sap_cookie(c.expose()),
        None => false,
    };

    tracing::debug!(
        corr_id = %corr_id,
        provider = PROVIDER_NAME,
        authenticated,
        "checked provider status"
    );
    Ok(ProviderStatus {
        provider: PROVIDER_NAME,
        api_version: API_VERSION,
        authenticated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_handles_anonymous_authenticated_and_blank_cookie() {
        let anon = probe_provider_status(CorrelationId::next(), None).expect("anon ok");
        assert!(!anon.authenticated);
        assert_eq!(anon.api_version, API_VERSION);

        let secret = SecretString::new("SAPISID=abc");
        let authed =
            probe_provider_status(CorrelationId::next(), Some(&secret)).expect("authed ok");
        assert!(authed.authenticated);

        let missing_sap = SecretString::new("VISITOR_INFO1_LIVE=xyz");
        let non_auth =
            probe_provider_status(CorrelationId::next(), Some(&missing_sap)).expect("non-sap ok");
        assert!(!non_auth.authenticated);

        let blank = SecretString::new("   ");
        let err = probe_provider_status(CorrelationId::next(), Some(&blank))
            .expect_err("blank cookie rejected");
        assert!(matches!(err, MetroError::InvalidInput(_)));
    }
}
