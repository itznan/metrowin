use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use metro_core::{MetroError, MetroResult, PlaybackFailureCategory, SecretString};
use reqwest::Client;
use reqwest::header::USER_AGENT;
use reqwest::redirect::Policy;
use serde_json::Value;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use url::Url;

const MAX_REDIRECT_HOPS: usize = 6;
const HLS_MANIFEST_MAX_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HlsStreamVariant {
    pub url: String,
    pub bandwidth: u32,
    pub width: Option<u32>,
    pub height: u32,
    pub codecs: Option<String>,
}

/// Validates direct googlevideo/youtube media URLs (`DirectMediaRedirectInterceptor.kt`).
/// Enforces HTTPS, port 443, empty userinfo, exact path `/videoplayback`, and trusted host suffixes.
pub fn is_trusted_direct_media_endpoint(url: &Url) -> bool {
    if url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/videoplayback"
    {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    lower == "googlevideo.com"
        || lower.ends_with(".googlevideo.com")
        || lower == "youtube.com"
        || lower.ends_with(".youtube.com")
}

/// Resolves redirects safely for direct media URLs without forwarding credentials off-origin.
pub async fn resolve_trusted_direct_media_redirects(
    client: &Client,
    initial: &Url,
    headers: &[(String, SecretString)],
    cancel: &CancellationToken,
) -> MetroResult<reqwest::Response> {
    let mut current = initial.clone();
    for _ in 0..MAX_REDIRECT_HOPS {
        if cancel.is_cancelled() {
            return Err(MetroError::Cancelled);
        }
        if !is_trusted_direct_media_endpoint(&current) {
            return Err(MetroError::transport(
                "direct media redirect rejected: untrusted endpoint",
                false,
            ));
        }
        let mut req = client.get(current.as_str());
        for (k, v) in headers {
            req = req.header(k.as_str(), v.expose());
        }
        let resp = tokio::select! {
            () = cancel.cancelled() => return Err(MetroError::Cancelled),
            r = req.send() => r.map_err(|e| MetroError::transport(format!("direct media request error: {e}"), true))?,
        };
        if !resp.status().is_redirection() {
            let status = resp.status().as_u16();
            if resp.status().is_success() {
                return Ok(resp);
            }
            let cat = PlaybackFailureCategory::from_http_status(status);
            return Err(match cat {
                PlaybackFailureCategory::Token => MetroError::auth_expired("CDN rejected token"),
                PlaybackFailureCategory::RateLimit => {
                    MetroError::rate_limited(None, format!("CDN rate limited HTTP {status}"))
                }
                PlaybackFailureCategory::CdnForbidden => {
                    MetroError::Unavailable("CDN forbidden (HTTP 403)".to_owned())
                }
                PlaybackFailureCategory::UrlExpired => {
                    MetroError::Unavailable(format!("media URL expired (HTTP {status})"))
                }
                _ => MetroError::transport(
                    format!("media HTTP {status}"),
                    status >= 500 || status == 408,
                ),
            });
        }
        let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok()) else {
            return Err(MetroError::transport(
                "redirect missing Location header",
                false,
            ));
        };
        current = current
            .join(loc)
            .map_err(|e| MetroError::transport(format!("invalid redirect target: {e}"), false))?;
    }
    Err(MetroError::transport(
        "direct media exceeded 6 redirect hops",
        false,
    ))
}

/// Builds a direct reqwest client with redirects disabled (`Policy::none()`).
pub fn build_no_redirect_client(timeout: Duration) -> MetroResult<Client> {
    Client::builder()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(timeout)
        .build()
        .map_err(|e| MetroError::transport(format!("failed to build client: {e}"), false))
}

/// Validates playback/watchtime reporting hosts (`YouTubePlaybackTracking.kt`).
pub fn normalize_playback_stats_url(raw: &str) -> Option<Url> {
    let parsed = Url::parse(raw.trim()).ok()?;
    if parsed.scheme() != "https"
        || parsed.port_or_known_default() != Some(443)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    let path = parsed.path();
    if path != "/api/stats/playback" && path != "/api/stats/watchtime" {
        return None;
    }
    match parsed.host_str()?.to_ascii_lowercase().as_str() {
        "music.youtube.com" | "s.youtube.com" => Some(parsed),
        _ => None,
    }
}

pub fn is_live_stream_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.contains("yt_live_broadcast")
        || lower.contains("/live/1")
        || lower.contains("live=1")
        || lower.contains("/hls_playlist/")
        || lower.contains("/hls_variant/")
}

/// Port of `YouTubePlayerLiveStatus.kt`: avoids treating recorded premieres with finite duration as live.
pub fn is_live_player_response(response: &Value, fallback_duration_secs: Option<i64>) -> bool {
    let details = response.get("videoDetails");
    let duration = details
        .and_then(|d| d.get("lengthSeconds"))
        .and_then(|v| {
            v.as_str()
                .and_then(|s| s.parse::<i64>().ok())
                .or_else(|| v.as_i64())
        })
        .filter(|&d| d > 0)
        .or_else(|| fallback_duration_secs.filter(|&d| d > 0));

    let live_flags: Vec<bool> = [
        details
            .and_then(|d| d.get("isLive"))
            .and_then(Value::as_bool),
        details
            .and_then(|d| d.get("isLiveNow"))
            .and_then(Value::as_bool),
        find_is_live_now(response),
    ]
    .into_iter()
    .flatten()
    .collect();

    let sd = response.get("streamingData");
    let hls_only = sd
        .and_then(|s| s.get("hlsManifestUrl"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
        && sd
            .and_then(|s| s.get("formats"))
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty)
        && sd
            .and_then(|s| s.get("adaptiveFormats"))
            .and_then(Value::as_array)
            .is_none_or(Vec::is_empty);

    live_flags.contains(&true) || (!live_flags.contains(&false) && duration.is_none() && hls_only)
}

fn find_is_live_now(val: &Value) -> Option<bool> {
    match val {
        Value::Object(map) => {
            if let Some(b) = map
                .get("liveBroadcastDetails")
                .and_then(|d| d.get("isLiveNow"))
                .and_then(Value::as_bool)
            {
                return Some(b);
            }
            map.values().find_map(find_is_live_now)
        }
        Value::Array(arr) => arr.iter().find_map(find_is_live_now),
        _ => None,
    }
}

pub fn parse_hls_master_playlist(base_url: &str, manifest: &str) -> Vec<HlsStreamVariant> {
    let Ok(base) = Url::parse(base_url) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut pending_info: Option<(u32, Option<u32>, u32, Option<String>)> = None;

    for raw_line in manifest.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(attrs) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            let bw = extract_attr_value(attrs, "BANDWIDTH")
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            let (width, height) = extract_attr_value(attrs, "RESOLUTION")
                .and_then(|res| res.split_once('x'))
                .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
                .map_or((None, 0), |(w, h)| (Some(w), h));
            let codecs = extract_quoted_attr(attrs, "CODECS");
            pending_info = Some((bw, width, height, codecs));
        } else if !line.starts_with('#')
            && let Some((bandwidth, width, height, codecs)) = pending_info.take()
            && let Ok(resolved) = base.join(line)
        {
            out.push(HlsStreamVariant {
                url: resolved.to_string(),
                bandwidth,
                width,
                height,
                codecs,
            });
        }
    }
    out
}

fn extract_attr_value<'a>(attrs: &'a str, key: &str) -> Option<&'a str> {
    for part in attrs.split(',') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=')
            && k.eq_ignore_ascii_case(key)
        {
            return Some(v.trim_matches('"'));
        }
    }
    None
}

fn extract_quoted_attr(attrs: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let start = attrs.find(&needle)? + needle.len();
    let end = attrs[start..].find('"')?;
    Some(attrs[start..start + end].to_owned())
}

pub async fn fetch_hls_manifest_text(
    client: &Client,
    url: &str,
    user_agent: &str,
    cancel: &CancellationToken,
) -> MetroResult<String> {
    if cancel.is_cancelled() {
        return Err(MetroError::Cancelled);
    }
    let resp = tokio::select! {
        () = cancel.cancelled() => return Err(MetroError::Cancelled),
        r = client.get(url).header(USER_AGENT, user_agent).send() => r.map_err(|e| MetroError::transport(format!("HLS fetch error: {e}"), true))?,
    };
    if !resp.status().is_success() {
        return Err(MetroError::transport(
            format!("HLS manifest HTTP {}", resp.status().as_u16()),
            resp.status().is_server_error(),
        ));
    }
    let bytes = crate::http::read_bounded_bytes(resp, HLS_MANIFEST_MAX_BYTES, cancel).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Validates that a stream uses the original audio track (rejects dubbed tracks, `DefaultStreamResolver.kt` line 1294).
pub fn uses_original_audio_track(url: &str, format_xtags: Option<&str>) -> bool {
    let mut tags = Vec::new();
    if let Ok(parsed) = Url::parse(url) {
        for (k, v) in parsed.query_pairs() {
            if k == "xtags" {
                tags.push(v.into_owned());
            }
        }
    }
    if let Some(ft) = format_xtags {
        tags.push(ft.to_owned());
    }
    let contents: Vec<String> = tags
        .iter()
        .filter_map(|t| extract_audio_content_tag(t))
        .collect();
    contents.is_empty() || contents.iter().all(|c| c == "original")
}

fn extract_audio_content_tag(raw: &str) -> Option<String> {
    for part in raw.split([':', '&']) {
        if let Some(val) = part.strip_prefix("acont=") {
            return Some(val.to_owned());
        }
    }
    if raw.len() > 2048 {
        return None;
    }
    let normalized = raw.replace('-', "+").replace('_', "/");
    let padded = format!(
        "{}{}",
        normalized,
        "=".repeat((4 - normalized.len() % 4) % 4)
    );
    let bytes = URL_SAFE_NO_PAD
        .decode(raw.trim_end_matches('='))
        .or_else(|_| base64::engine::general_purpose::STANDARD.decode(&padded))
        .ok()?;
    let mut offset = 0usize;
    while offset < bytes.len() {
        let (outer_tag, next1) = read_varint(&bytes, offset, bytes.len())?;
        let (outer_len, next2) = read_varint(&bytes, next1, bytes.len())?;
        if outer_tag != 10 {
            return None;
        }
        let end = next2.checked_add(usize::try_from(outer_len).ok()?)?;
        if end > bytes.len() {
            return None;
        }
        let mut entry_off = next2;
        let mut key: Option<String> = None;
        let mut value: Option<String> = None;
        while entry_off < end {
            let (tag, e1) = read_varint(&bytes, entry_off, end)?;
            let (len, e2) = read_varint(&bytes, e1, end)?;
            if (tag & 7) != 2 {
                return None;
            }
            let field_end = e2.checked_add(usize::try_from(len).ok()?)?;
            if field_end > end {
                return None;
            }
            let text = std::str::from_utf8(&bytes[e2..field_end]).ok()?.to_owned();
            match tag >> 3 {
                1 => key = Some(text),
                2 => value = Some(text),
                _ => {}
            }
            entry_off = field_end;
        }
        if key.as_deref() == Some("acont") && value.is_some() {
            return value;
        }
        offset = end;
    }
    None
}

pub fn read_varint(bytes: &[u8], start: usize, limit: usize) -> Option<(u64, usize)> {
    let mut val = 0u64;
    let mut shift = 0u32;
    let mut idx = start;
    while idx < limit && shift < 64 {
        let b = bytes[idx];
        idx += 1;
        val |= u64::from(b & 0x7f) << shift;
        if (b & 0x80) == 0 {
            return Some((val, idx));
        }
        shift += 7;
    }
    None
}
