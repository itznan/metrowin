use crate::error::{MetroError, MetroResult};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

const REDACTED: &str = "[REDACTED]";

static NEXT_CORRELATION_ID: AtomicU64 = AtomicU64::new(1);

/// Monotonic request correlation identifier attached to tracing spans.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CorrelationId(u64);

impl CorrelationId {
    pub fn next() -> Self {
        Self(NEXT_CORRELATION_ID.fetch_add(1, Ordering::Relaxed))
    }

    pub fn as_u64(self) -> u64 {
        self.0
    }
}

impl fmt::Display for CorrelationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "c-{:08x}", self.0)
    }
}

/// Sensitive string wrapper whose `Debug` and `Display` output is always redacted.
#[derive(Clone)]
pub struct SecretString {
    // Store bytes so Drop can scrub memory in safe Rust (no unsafe_code needed).
    bytes: Vec<u8>,
}

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self {
            bytes: value.into().into_bytes(),
        }
    }

    pub fn expose(&self) -> &str {
        std::str::from_utf8(&self.bytes).expect("SecretString always stores valid UTF-8")
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

impl Drop for SecretString {
    fn drop(&mut self) {
        self.bytes.fill(0);
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

const SENSITIVE_AUTH_SCHEMES: &[&str] = &["bearer ", "sapisidhash ", "basic "];

const SENSITIVE_KEYS: &[&str] = &[
    "cookie",
    "set-cookie",
    "authorization",
    "sapisid",
    "__secure-1psid",
    "__secure-3psid",
    "__secure-3papisid",
    "hsid",
    "ssid",
    "apisid",
    "sp_dc",
    "sp_key",
    "api_key",
    "apikey",
    "key",
    "access_token",
    "refresh_token",
    "id_token",
    "client_secret",
    "token",
    "pot",
    "po_token",
    "visitordata",
    "datasyncid",
    "x-goog-visitor-id",
    "sig",
];

/// Scrubs credentials, auth headers, cookies, and query tokens from diagnostic strings.
pub fn redact_sensitive_text(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < bytes.len() {
        if let Some((prefix_len, end)) =
            match_auth_scheme(&lower, bytes, i).or_else(|| match_sensitive_kv(&lower, bytes, i))
        {
            out.push_str(&input[i..i + prefix_len]);
            out.push_str(REDACTED);
            i = end;
            continue;
        }
        let ch = input[i..].chars().next().expect("valid utf-8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn is_boundary_before(bytes: &[u8], idx: usize) -> bool {
    idx == 0
        || matches!(
            bytes[idx - 1],
            b'?' | b'&' | b';' | b',' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\''
        )
}

fn match_auth_scheme(lower: &str, bytes: &[u8], idx: usize) -> Option<(usize, usize)> {
    if !is_boundary_before(bytes, idx) {
        return None;
    }
    let rest = &lower[idx..];
    for scheme in SENSITIVE_AUTH_SCHEMES {
        if rest.starts_with(scheme) {
            let val_start = idx + scheme.len();
            let val_end = scan_until(bytes, val_start, b" \t\r\n\"';,");
            return Some((scheme.len(), val_end));
        }
    }
    None
}

fn match_sensitive_kv(lower: &str, bytes: &[u8], idx: usize) -> Option<(usize, usize)> {
    if !is_boundary_before(bytes, idx) {
        return None;
    }
    let rest = &lower[idx..];
    for &key in SENSITIVE_KEYS {
        if !rest.starts_with(key) {
            continue;
        }
        let mut sep = idx + key.len();
        if sep < bytes.len() && bytes[sep] == b'=' {
            sep += 1;
            let val_end = scan_until(bytes, sep, b"&; \t\r\n\"')}");
            return Some((sep - idx, val_end));
        }
        if rest[key.len()..].starts_with(": ") {
            sep += 2;
            let val_end = scan_until(bytes, sep, b"\r\n\"'}");
            return Some((sep - idx, val_end));
        }
    }
    None
}

fn scan_until(bytes: &[u8], mut idx: usize, stops: &[u8]) -> usize {
    while idx < bytes.len() && !stops.contains(&bytes[idx]) {
        idx += 1;
    }
    idx
}

/// Builds a compact structured tracing subscriber writing to the provided sink.
pub fn make_tracing_subscriber<W>(
    writer: W,
    filter_directive: &str,
) -> MetroResult<impl tracing::Subscriber + Send + Sync>
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    let filter = EnvFilter::try_new(filter_directive)
        .map_err(|e| MetroError::InvalidInput(format!("invalid tracing filter: {e}")))?;

    Ok(tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(writer)
        .with_ansi(false)
        .with_target(true)
        .with_thread_ids(false)
        .compact()
        .finish())
}

/// Installs the global tracing subscriber for the process using `RUST_LOG` or `default_filter`.
pub fn init_tracing(default_filter: &str) -> MetroResult<()> {
    let filter = std::env::var("RUST_LOG").unwrap_or_else(|_| default_filter.to_owned());
    let subscriber = make_tracing_subscriber(std::io::stderr, &filter)?;
    tracing::subscriber::set_global_default(subscriber)
        .map_err(|e| MetroError::Unsupported(format!("tracing already initialized: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::{Arc, Mutex};
    use tracing::info;

    #[derive(Clone, Default)]
    struct BufferWriter(Arc<Mutex<Vec<u8>>>);

    impl BufferWriter {
        fn contents(&self) -> String {
            String::from_utf8(self.0.lock().expect("lock").clone()).expect("utf8")
        }
    }

    impl<'a> MakeWriter<'a> for BufferWriter {
        type Writer = BufferGuard;
        fn make_writer(&'a self) -> Self::Writer {
            BufferGuard(self.0.clone())
        }
    }

    struct BufferGuard(Arc<Mutex<Vec<u8>>>);

    impl io::Write for BufferGuard {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn secret_string_redacts_debug_and_display() {
        let secret = SecretString::new("SAPISID=yt-cookie-xyz-999");
        assert_eq!(format!("{secret}"), "[REDACTED]");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert_eq!(secret.expose(), "SAPISID=yt-cookie-xyz-999");
    }

    #[test]
    fn correlation_ids_are_unique_and_formatted() {
        let a = CorrelationId::next();
        let b = CorrelationId::next();
        assert_ne!(a, b);
        assert!(b.as_u64() > a.as_u64());
        assert!(a.to_string().starts_with("c-"));
    }

    #[test]
    fn redacts_cookies_headers_and_tokens_without_corrupting_urls() {
        let url = "https://music.youtube.com/watch?v=dQw4w9WgXcQ&pot=poTokenSecretValue&key=AIzaFakeKey123";
        let scrubbed_url = redact_sensitive_text(url);
        assert!(scrubbed_url.contains("watch?v=dQw4w9WgXcQ"));
        assert!(!scrubbed_url.contains("poTokenSecretValue"));
        assert!(!scrubbed_url.contains("AIzaFakeKey123"));
        assert!(scrubbed_url.contains("pot=[REDACTED]"));
        assert!(scrubbed_url.contains("key=[REDACTED]"));

        let header = "Cookie: SAPISID=abc123; __Secure-3PSID=xyz789; sp_dc=spotifyCookie";
        let scrubbed_header = redact_sensitive_text(header);
        assert!(!scrubbed_header.contains("abc123"));
        assert!(!scrubbed_header.contains("xyz789"));
        assert!(!scrubbed_header.contains("spotifyCookie"));

        let auth = "Authorization: SAPISIDHASH 1730000000_deadbeefdeadbeef";
        let scrubbed_auth = redact_sensitive_text(auth);
        assert!(!scrubbed_auth.contains("1730000000_deadbeefdeadbeef"));
        assert!(scrubbed_auth.contains("[REDACTED]"));

        let unicode =
            "夜に駆ける https://music.youtube.com/player?v=abc&pot=secret99&hl=ja&hotkey=space";
        let scrubbed_unicode = redact_sensitive_text(unicode);
        assert_eq!(
            scrubbed_unicode,
            "夜に駆ける https://music.youtube.com/player?v=abc&pot=[REDACTED]&hl=ja&hotkey=space"
        );
    }

    #[test]
    fn tracing_never_emits_secrets_or_unscrubbed_tokens() {
        let writer = BufferWriter::default();
        let subscriber = make_tracing_subscriber(writer.clone(), "info").expect("valid subscriber");
        let _guard = tracing::subscriber::set_default(subscriber);

        let corr_id = CorrelationId::next();
        let yt_cookie = SecretString::new("RAW_YT_COOKIE_SHOULD_NOT_LOG");
        let lfm_key = SecretString::new("LFM_SESSION_SECRET_9876");
        let diag = redact_sensitive_text(
            "failed request https://music.youtube.com/youtubei/v1/player?key=SECRET_API_KEY&pot=SECRET_POT_VALUE",
        );

        let span = tracing::info_span!("backend_op", corr_id = %corr_id);
        let _entered = span.enter();
        info!(cookie = %yt_cookie, session = ?lfm_key, error_detail = %diag, "provider check");

        let logs = writer.contents();
        assert!(logs.contains(&corr_id.to_string()));
        assert!(logs.contains("provider check"));
        assert!(logs.contains("[REDACTED]"));
        assert!(!logs.contains("RAW_YT_COOKIE_SHOULD_NOT_LOG"));
        assert!(!logs.contains("LFM_SESSION_SECRET_9876"));
        assert!(!logs.contains("SECRET_API_KEY"));
        assert!(!logs.contains("SECRET_POT_VALUE"));
    }
}
