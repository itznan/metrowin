use crate::playback::redirect::{read_varint, resolve_trusted_direct_media_redirects};
use metro_core::{MetroError, MetroResult, SabrBootstrapInfo, SecretString};
use reqwest::Client;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use url::Url;

pub const MAX_NO_PROGRESS_REQUESTS: usize = 2;
pub const PROTECTION_ATTESTATION_PENDING: u32 = 2;
pub const MAX_SABR_TOKEN_BYTES: usize = 16 * 1024;
pub const DEFAULT_MAX_SABR_BYTES: u64 = 512 * 1024 * 1024;

pub const UMP_PART_MEDIA_HEADER: u64 = 20;
pub const UMP_PART_MEDIA: u64 = 21;
pub const UMP_PART_NEXT_REQUEST_POLICY: u64 = 35;
pub const UMP_PART_STREAM_PROTECTION_STATUS: u64 = 58;
pub const UMP_PART_RELOAD_PLAYER_RESPONSE: u64 = 46;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UmpPart {
    pub part_type: u64,
    pub payload: Vec<u8>,
}

/// Decodes UMP binary parts (`[varint type][varint len][payload]`) safely with bounded validation.
pub fn parse_ump_parts(data: &[u8]) -> MetroResult<Vec<UmpPart>> {
    let mut parts = Vec::new();
    let mut off = 0usize;
    while off < data.len() {
        let (part_type, next1) = read_ump_varint(data, off)
            .ok_or_else(|| MetroError::Decode("truncated UMP part type".to_owned()))?;
        let (part_len, next2) = read_ump_varint(data, next1)
            .ok_or_else(|| MetroError::Decode("truncated UMP part size".to_owned()))?;
        let len_usize = usize::try_from(part_len)
            .map_err(|_| MetroError::Decode("UMP part size overflow".to_owned()))?;
        let end = next2
            .checked_add(len_usize)
            .ok_or_else(|| MetroError::Decode("UMP part end overflow".to_owned()))?;
        if end > data.len() {
            return Err(MetroError::Decode("truncated UMP part payload".to_owned()));
        }
        parts.push(UmpPart {
            part_type,
            payload: data[next2..end].to_vec(),
        });
        off = end;
    }
    Ok(parts)
}

pub fn encode_ump_part(part_type: u64, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    write_ump_varint(&mut out, part_type);
    write_ump_varint(&mut out, payload.len() as u64);
    out.extend_from_slice(payload);
    out
}

fn read_ump_varint(data: &[u8], start: usize) -> Option<(u64, usize)> {
    let first = *data.get(start)?;
    let leading_ones = (!first).leading_zeros() as usize;
    let total_bytes = if leading_ones == 0 {
        1
    } else if leading_ones < 5 {
        leading_ones + 1
    } else {
        5
    };
    if start + total_bytes > data.len() {
        return None;
    }
    if total_bytes == 5 {
        let mut raw = [0u8; 4];
        raw.copy_from_slice(&data[start + 1..start + 5]);
        return Some((u64::from(u32::from_le_bytes(raw)), start + 5));
    }
    let mask = 0xffu8 >> total_bytes;
    let mut val = u64::from(first & mask);
    let mut shift = 8 - total_bytes;
    for i in 1..total_bytes {
        val |= u64::from(data[start + i]) << shift;
        shift += 8;
    }
    Some((val, start + total_bytes))
}

fn write_ump_varint(out: &mut Vec<u8>, value: u64) {
    if value < 128 {
        out.push(value as u8);
    } else if value < 16_384 {
        out.push(((value & 0x3f) as u8) | 0x80);
        out.push((value >> 6) as u8);
    } else if value < 2_097_152 {
        out.push(((value & 0x1f) as u8) | 0xc0);
        out.push(((value >> 5) & 0xff) as u8);
        out.push(((value >> 13) & 0xff) as u8);
    } else if value < 268_435_456 {
        out.push(((value & 0x0f) as u8) | 0xe0);
        out.push(((value >> 4) & 0xff) as u8);
        out.push(((value >> 12) & 0xff) as u8);
        out.push(((value >> 20) & 0xff) as u8);
    } else {
        out.push(0xf0);
        out.extend_from_slice(&(value as u32).to_le_bytes());
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SabrChunk {
    pub start_range: u64,
    pub end_range_exclusive: u64,
    pub start_ms: Option<u64>,
    pub duration_ms: Option<u64>,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SabrResponseStatus {
    pub request_number: u32,
    pub protection_status: Option<u32>,
    pub backoff_ms: Option<u64>,
    pub reload_player_requested: bool,
    pub chunks: Vec<SabrChunk>,
}

/// Validates sequential/bounded SABR chunk assembly (`SabrAudioFetch.kt` & `SabrPlaybackStreams.kt`).
#[derive(Debug)]
pub struct SabrChunkCollector {
    expected_content_length: Option<u64>,
    expected_duration_ms: Option<u64>,
    max_bytes: u64,
    written_bytes: u64,
    end_ms: u64,
    no_progress_count: usize,
}

impl SabrChunkCollector {
    pub fn new(
        expected_content_length: Option<u64>,
        expected_duration_ms: Option<u64>,
        max_bytes: u64,
    ) -> MetroResult<Self> {
        if let Some(len) = expected_content_length
            && (len == 0 || len > max_bytes)
        {
            return Err(MetroError::Decode(
                "invalid SABR expected content length".to_owned(),
            ));
        }
        Ok(Self {
            expected_content_length,
            expected_duration_ms,
            max_bytes,
            written_bytes: 0,
            end_ms: 0,
            no_progress_count: 0,
        })
    }

    pub fn written_bytes(&self) -> u64 {
        self.written_bytes
    }

    pub fn accept_response(
        &mut self,
        status: SabrResponseStatus,
        token_observed: bool,
    ) -> MetroResult<Vec<SabrChunk>> {
        if status.reload_player_requested {
            return Err(MetroError::Unavailable(
                "SABR server requested player reload".to_owned(),
            ));
        }
        if token_observed
            && status.protection_status == Some(PROTECTION_ATTESTATION_PENDING)
            && status.request_number > 0
        {
            return Err(MetroError::auth_expired(
                "SABR attestation remains pending with a PO token",
            ));
        }

        if status.chunks.is_empty() {
            self.no_progress_count += 1;
            if self.no_progress_count > MAX_NO_PROGRESS_REQUESTS {
                return Err(MetroError::transport(
                    "SABR exceeded maximum consecutive no-progress responses",
                    true,
                ));
            }
            return Ok(Vec::new());
        }

        self.no_progress_count = 0;
        let bound = self
            .expected_content_length
            .map_or(self.max_bytes, |cl| cl.min(self.max_bytes));
        for chunk in &status.chunks {
            if chunk.start_range != self.written_bytes || chunk.end_range_exclusive > bound {
                return Err(MetroError::Decode(format!(
                    "SABR invalid byte range [{}..{}) expected start {} bound {}",
                    chunk.start_range, chunk.end_range_exclusive, self.written_bytes, bound
                )));
            }
            let expected_end = chunk.start_range.saturating_add(chunk.data.len() as u64);
            if expected_end != chunk.end_range_exclusive {
                return Err(MetroError::Decode(
                    "SABR chunk payload size disagrees with byte range".to_owned(),
                ));
            }
            self.written_bytes = chunk.end_range_exclusive;
            if let (Some(start), Some(dur)) = (chunk.start_ms, chunk.duration_ms)
                && let Some(end) = start.checked_add(dur)
            {
                self.end_ms = self.end_ms.max(end);
            }
        }
        Ok(status.chunks)
    }

    pub fn finish(&self) -> MetroResult<u64> {
        if self.written_bytes < 1024 {
            return Err(MetroError::Decode(
                "SABR stream ended with fewer than 1024 bytes".to_owned(),
            ));
        }
        if let Some(len) = self.expected_content_length
            && self.written_bytes != len
        {
            return Err(MetroError::Decode(format!(
                "SABR stream incomplete: wrote {} of {len} bytes",
                self.written_bytes
            )));
        }
        if let Some(expected_ms) = self.expected_duration_ms {
            let tolerance = (expected_ms / 100).max(2_000);
            if expected_ms == 0 || self.end_ms.abs_diff(expected_ms) > tolerance {
                return Err(MetroError::Decode(format!(
                    "SABR stream ended early: {end_ms}ms vs expected {expected_ms}ms",
                    end_ms = self.end_ms
                )));
            }
        }
        Ok(self.written_bytes)
    }
}

/// Validates a SABR token supplier size (`<= 16 KiB` per `SabrPlaybackStreams.kt`).
pub fn validate_sabr_token_bytes(token: Option<&[u8]>) -> MetroResult<Option<Vec<u8>>> {
    match token {
        Some(bytes) if bytes.len() > MAX_SABR_TOKEN_BYTES => Err(MetroError::InvalidInput(
            "SABR PO token exceeds 16 KiB limit".to_owned(),
        )),
        Some(bytes) if !bytes.is_empty() => Ok(Some(bytes.to_vec())),
        _ => Ok(None),
    }
}

/// Decodes protection status protobuf (`tag 1 varint = status`) and backoff (`tag 1 varint`).
pub fn decode_protection_status_proto(payload: &[u8]) -> Option<u32> {
    let mut off = 0usize;
    while off < payload.len() {
        let (tag, next) = read_varint(payload, off, payload.len())?;
        let wire = tag & 7;
        let field = tag >> 3;
        if wire == 0 {
            let (val, n2) = read_varint(payload, next, payload.len())?;
            if field == 1 {
                return u32::try_from(val).ok();
            }
            off = n2;
        } else if wire == 2 {
            let (len, n2) = read_varint(payload, next, payload.len())?;
            off = n2.checked_add(usize::try_from(len).ok()?)?;
        } else {
            return None;
        }
    }
    None
}

/// Validates and parses an offline/mocked UMP response packet sequence into a `SabrResponseStatus`.
pub fn parse_sabr_response_packet(
    request_number: u32,
    raw_ump: &[u8],
    chunk_meta: &[(u64, Option<u64>, Option<u64>)],
) -> MetroResult<SabrResponseStatus> {
    let parts = parse_ump_parts(raw_ump)?;
    let mut status = SabrResponseStatus {
        request_number,
        ..Default::default()
    };
    let mut media_idx = 0usize;
    let mut running_offset = chunk_meta.first().map_or(0, |m| m.0);

    for part in parts {
        match part.part_type {
            UMP_PART_STREAM_PROTECTION_STATUS => {
                status.protection_status = decode_protection_status_proto(&part.payload);
            }
            UMP_PART_RELOAD_PLAYER_RESPONSE => {
                status.reload_player_requested = true;
            }
            UMP_PART_NEXT_REQUEST_POLICY => {
                if let Some(backoff) = decode_protection_status_proto(&part.payload) {
                    status.backoff_ms = Some(u64::from(backoff));
                }
            }
            UMP_PART_MEDIA => {
                // First byte of UMP MEDIA part is the header_id varint (`SabrAudioStream`).
                if part.payload.is_empty() {
                    continue;
                }
                let (_, data_start) = read_varint(&part.payload, 0, part.payload.len())
                    .ok_or_else(|| MetroError::Decode("invalid SABR media header id".to_owned()))?;
                let audio_bytes = part.payload[data_start..].to_vec();
                let (start_range, start_ms, dur_ms) = chunk_meta
                    .get(media_idx)
                    .copied()
                    .unwrap_or((running_offset, None, None));
                let end_range_exclusive = start_range.saturating_add(audio_bytes.len() as u64);
                running_offset = end_range_exclusive;
                media_idx += 1;
                status.chunks.push(SabrChunk {
                    start_range,
                    end_range_exclusive,
                    start_ms,
                    duration_ms: dur_ms,
                    data: audio_bytes,
                });
            }
            _ => {}
        }
    }
    Ok(status)
}

/// Validates and probes the initial SABR endpoint redirect chain without storing media to audio devices.
pub async fn probe_sabr_endpoint(
    client: &Client,
    bootstrap: &SabrBootstrapInfo,
    headers: &[(String, SecretString)],
    cancel: &CancellationToken,
) -> MetroResult<u16> {
    let url = Url::parse(&bootstrap.server_abr_streaming_url)
        .map_err(|e| MetroError::InvalidInput(format!("invalid SABR URL: {e}")))?;
    let resp = tokio::select! {
        () = cancel.cancelled() => return Err(MetroError::Cancelled),
        () = tokio::time::sleep(Duration::from_secs(15)) => return Err(MetroError::transport("SABR probe timeout", true)),
        r = resolve_trusted_direct_media_redirects(client, &url, headers, cancel) => r?,
    };
    Ok(resp.status().as_u16())
}
