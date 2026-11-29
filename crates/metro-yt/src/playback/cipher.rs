use metro_core::{MetroError, MetroResult};
use regex::Regex;
use rquickjs::{Context, Runtime};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};
use url::Url;

static STS_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:signatureTimestamp|sts)\s*:\s*(\d{4,6})").expect("valid sts regex")
});

const DEFAULT_MAX_JS_DURATION: Duration = Duration::from_millis(120);
const DEFAULT_MAX_JS_MEMORY_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MAX_JS_STACK_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedPlayerTransforms {
    pub player_id: String,
    pub signature_timestamp: Option<String>,
    pub sig_fn_js: Option<String>,
    pub n_fn_js: Option<String>,
}

/// Execution-bounded QuickJS evaluator for YouTube player `sig` deciphering and `n`-param transforms.
#[derive(Debug, Clone)]
pub struct CipherEngine {
    max_duration: Duration,
    max_memory_bytes: usize,
    max_stack_bytes: usize,
    cache: Arc<Mutex<HashMap<String, CachedPlayerTransforms>>>,
}

impl Default for CipherEngine {
    fn default() -> Self {
        Self::new(
            DEFAULT_MAX_JS_DURATION,
            DEFAULT_MAX_JS_MEMORY_BYTES,
            DEFAULT_MAX_JS_STACK_BYTES,
        )
    }
}

impl CipherEngine {
    pub fn new(max_duration: Duration, max_memory_bytes: usize, max_stack_bytes: usize) -> Self {
        Self {
            max_duration,
            max_memory_bytes,
            max_stack_bytes,
            cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn register_player_transforms(&self, transforms: CachedPlayerTransforms) {
        let mut g = self.cache.lock().expect("cipher cache lock");
        g.insert(transforms.player_id.clone(), transforms);
    }

    pub fn get_cached(&self, player_id: &str) -> Option<CachedPlayerTransforms> {
        self.cache
            .lock()
            .expect("cipher cache lock")
            .get(player_id)
            .cloned()
    }

    /// Evaluates JS in a tightly memory- and time-bounded QuickJS runtime.
    pub fn eval_bounded_string(&self, script: &str) -> MetroResult<String> {
        let rt = Runtime::new()
            .map_err(|e| MetroError::Decode(format!("QuickJS runtime init failed: {e}")))?;
        rt.set_memory_limit(self.max_memory_bytes);
        rt.set_max_stack_size(self.max_stack_bytes);
        let started = Instant::now();
        let max_dur = self.max_duration;
        rt.set_interrupt_handler(Some(Box::new(move || started.elapsed() > max_dur)));

        let ctx = Context::full(&rt)
            .map_err(|e| MetroError::Decode(format!("QuickJS context init failed: {e}")))?;
        let out = ctx.with(|ctx| {
            ctx.eval::<String, _>(script)
                .map_err(|e| MetroError::Decode(format!("QuickJS cipher evaluation failed: {e}")))
        })?;
        Ok(out)
    }

    /// Applies `sig` deciphering (`sig_fn_js(encrypted_sig)`) and `n`-parameter transform
    /// (`n_fn_js(n_val)`) to produce a playable URL cleanly.
    pub fn transform_stream_url(
        &self,
        raw_url: &str,
        sig_param: Option<&str>,
        encrypted_sig: Option<&str>,
        sig_fn_js: Option<&str>,
        n_fn_js: Option<&str>,
    ) -> MetroResult<String> {
        let mut url = Url::parse(raw_url)
            .map_err(|e| MetroError::Decode(format!("invalid stream URL: {e}")))?;

        let deciphered_sig = match (encrypted_sig, sig_fn_js) {
            (Some(sig), Some(fn_src)) if !sig.is_empty() => {
                let sig_json = serde_json::to_string(sig)
                    .map_err(|e| MetroError::Decode(format!("sig encode error: {e}")))?;
                let script = format!("String(({fn_src})({sig_json}))");
                Some(self.eval_bounded_string(&script)?)
            }
            (Some(_), None) => {
                return Err(MetroError::Decode(
                    "encrypted signature present without decipher function".to_owned(),
                ));
            }
            _ => None,
        };

        let mut existing_pairs: Vec<(String, String)> = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();

        if let Some(n_fn) = n_fn_js
            && let Some(pos) = existing_pairs.iter().position(|(k, _)| k == "n")
        {
            let orig_n = &existing_pairs[pos].1;
            let n_json = serde_json::to_string(orig_n)
                .map_err(|e| MetroError::Decode(format!("n-param encode error: {e}")))?;
            let script = format!("String(({n_fn})({n_json}))");
            let new_n = self.eval_bounded_string(&script)?;
            existing_pairs[pos].1 = new_n;
        }

        if let Some(dec_sig) = deciphered_sig {
            let sp = sig_param
                .filter(|s| !s.is_empty())
                .unwrap_or("sig")
                .to_owned();
            if let Some(pos) = existing_pairs.iter().position(|(k, _)| k == &sp) {
                existing_pairs[pos].1 = dec_sig;
            } else {
                existing_pairs.push((sp, dec_sig));
            }
        }

        {
            let mut pairs = url.query_pairs_mut();
            pairs.clear();
            for (k, v) in existing_pairs {
                pairs.append_pair(&k, &v);
            }
        }
        Ok(url.into())
    }
}

pub fn extract_signature_timestamp(player_js: &str) -> Option<String> {
    STS_REGEX
        .captures(player_js)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_owned())
}

/// Parses `url=...&sp=...&s=...` from YouTube `signatureCipher` / `cipher` fields.
pub fn parse_signature_cipher(raw: &str) -> MetroResult<(String, Option<String>, Option<String>)> {
    let mut url_out: Option<String> = None;
    let mut sp_out: Option<String> = None;
    let mut s_out: Option<String> = None;
    for (k, v) in url::form_urlencoded::parse(raw.as_bytes()) {
        match k.as_ref() {
            "url" => url_out = Some(v.into_owned()),
            "sp" => sp_out = Some(v.into_owned()),
            "s" => s_out = Some(v.into_owned()),
            _ => {}
        }
    }
    let url =
        url_out.ok_or_else(|| MetroError::Decode("signatureCipher missing url".to_owned()))?;
    Ok((url, sp_out, s_out))
}
