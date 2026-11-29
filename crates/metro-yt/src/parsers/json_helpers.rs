use regex::Regex;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::LazyLock;

static THUMB_SIZE_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"=w\d+-h\d+.*$").expect("valid thumb size regex"));

pub fn upscale_thumb_s0(url: &str) -> String {
    THUMB_SIZE_REGEX.replace(url, "=s0").into_owned()
}

pub fn upscale_thumb_w1000(url: &str) -> String {
    THUMB_SIZE_REGEX.replace(url, "=w1000-h1000").into_owned()
}

pub fn primitive_text(val: Option<&Value>) -> Option<String> {
    let v = val?;
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

pub fn run_text(obj: &Value) -> Option<String> {
    if let Some(simple) = obj.get("simpleText").and_then(Value::as_str) {
        return Some(simple.to_owned());
    }
    if let Some(runs) = obj.get("runs").and_then(Value::as_array) {
        let joined: String = runs
            .iter()
            .filter_map(|r| r.get("text").and_then(Value::as_str))
            .collect();
        if !joined.trim().is_empty() {
            return Some(joined);
        }
    }
    if let Some(content) = obj.get("content").and_then(Value::as_str) {
        return Some(content.to_owned());
    }
    if let Some(text) = obj.get("text").and_then(Value::as_str) {
        return Some(text.to_owned());
    }
    if let Some(s) = obj.as_str() {
        return Some(s.to_owned());
    }
    None
}

/// Joins text or run arrays including URLs matching `YouTubeResponseParser.descriptionRunsToTextWithUrls`
/// and nested `musicDescriptionShelfRenderer.description`.
pub fn description_text(val: Option<&Value>) -> Option<String> {
    let v = val?;
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if let Some(runs) = v.get("runs").and_then(Value::as_array) {
        let joined = description_runs_to_text_with_urls(runs);
        let trimmed = joined.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    if let Some(text) = run_text(v)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
    {
        return Some(text);
    }
    description_text(v.get("description"))
        .or_else(|| description_text(v.get("musicDescriptionShelfRenderer")))
}

pub fn description_runs_to_text_with_urls(runs: &[Value]) -> String {
    let mut out = String::new();
    for run in runs {
        let Some(text) = run.get("text").and_then(Value::as_str) else {
            continue;
        };
        if let Some(url) = run
            .get("navigationEndpoint")
            .and_then(|e| e.get("urlEndpoint"))
            .and_then(|u| u.get("url"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            let trimmed = text.trim();
            if trimmed == url || trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                out.push_str(url);
            } else {
                out.push_str(text);
                if !text.ends_with(' ') && !text.ends_with('\n') {
                    out.push(' ');
                }
                out.push_str(url);
            }
        } else {
            out.push_str(text);
        }
    }
    out
}

pub fn find_first_object<'a>(val: &'a Value, target_key: &str) -> Option<&'a Value> {
    match val {
        Value::Object(map) => {
            if let Some(found) = map.get(target_key).filter(|v| v.is_object()) {
                return Some(found);
            }
            for child in map.values() {
                if let Some(found) = find_first_object(child, target_key) {
                    return Some(found);
                }
            }
            None
        }
        Value::Array(arr) => {
            for child in arr {
                if let Some(found) = find_first_object(child, target_key) {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

pub fn find_all_objects<'a>(val: &'a Value, target_key: &str) -> Vec<&'a Value> {
    let mut out = Vec::new();
    collect_all_objects(val, target_key, &mut out);
    out
}

fn collect_all_objects<'a>(val: &'a Value, target_key: &str, out: &mut Vec<&'a Value>) {
    match val {
        Value::Object(map) => {
            if let Some(found) = map.get(target_key).filter(|v| v.is_object()) {
                out.push(found);
            }
            for child in map.values() {
                collect_all_objects(child, target_key, out);
            }
        }
        Value::Array(arr) => {
            for child in arr {
                collect_all_objects(child, target_key, out);
            }
        }
        _ => {}
    }
}

pub fn browse_id(endpoint: Option<&Value>) -> Option<String> {
    endpoint?
        .get("browseEndpoint")
        .and_then(|b| b.get("browseId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

pub fn browse_params(endpoint: Option<&Value>) -> Option<String> {
    endpoint?
        .get("browseEndpoint")
        .and_then(|b| b.get("params"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

pub fn browse_page_type(endpoint: Option<&Value>) -> Option<String> {
    endpoint?
        .get("browseEndpoint")
        .and_then(|b| b.get("browseEndpointContextSupportedConfigs"))
        .and_then(|c| c.get("browseEndpointContextMusicConfig"))
        .and_then(|m| m.get("pageType"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

pub fn music_video_type(val: &Value) -> Option<String> {
    find_first_object(val, "watchEndpointMusicConfig")
        .and_then(|c| c.get("musicVideoType"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

pub fn largest_thumbnail_url(container: &Value) -> Option<String> {
    let mut best_width: i64 = -1;
    let mut best_url: Option<String> = None;
    let mut last_url: Option<String> = None;

    fn visit(
        val: &Value,
        best_width: &mut i64,
        best_url: &mut Option<String>,
        last_url: &mut Option<String>,
    ) {
        match val {
            Value::Object(map) => {
                if let Some(arr) = map.get("thumbnails").and_then(Value::as_array) {
                    for thumb in arr {
                        if let Some(url) = thumb
                            .get("url")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            *last_url = Some(url.to_owned());
                            let w = thumb.get("width").and_then(Value::as_i64).unwrap_or(0);
                            if w >= *best_width {
                                *best_width = w;
                                *best_url = Some(url.to_owned());
                            }
                        }
                    }
                }
                for child in map.values() {
                    visit(child, best_width, best_url, last_url);
                }
            }
            Value::Array(arr) => {
                for child in arr {
                    visit(child, best_width, best_url, last_url);
                }
            }
            _ => {}
        }
    }

    visit(container, &mut best_width, &mut best_url, &mut last_url);
    best_url.or(last_url)
}

pub fn best_channel_thumbnail_url(container: &Value) -> Option<String> {
    fn from_thumbs_or_sources(obj: &Value) -> Option<String> {
        for arr_key in ["thumbnails", "sources"] {
            if let Some(url) = obj
                .get(arr_key)
                .and_then(Value::as_array)
                .and_then(|arr| arr.last())
                .and_then(|item| item.get("url"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                return Some(url.to_owned());
            }
        }
        obj.get("url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    }

    fn from_avatar_object(val: &Value) -> Option<String> {
        if !val.is_object() {
            return None;
        }
        if let Some(u) = from_thumbs_or_sources(val) {
            return Some(u);
        }
        for nested in [
            "thumbnail",
            "musicThumbnailRenderer",
            "croppedSquareThumbnailRenderer",
            "avatar",
            "image",
            "avatarViewModel",
            "channelAvatarViewModel",
        ] {
            if let Some(child) = val.get(nested)
                && let Some(u) = from_avatar_object(child)
            {
                return Some(u);
            }
        }
        None
    }

    fn find_avatar_recursive(val: &Value) -> Option<String> {
        match val {
            Value::Object(map) => {
                for (k, v) in map {
                    let lower = k.to_ascii_lowercase();
                    if (lower.contains("avatar")
                        || lower.contains("profilephoto")
                        || lower.contains("channelphoto"))
                        && let Some(u) = from_avatar_object(v)
                    {
                        return Some(u);
                    }
                    if let Some(u) = find_avatar_recursive(v) {
                        return Some(u);
                    }
                }
                None
            }
            Value::Array(arr) => arr.iter().find_map(find_avatar_recursive),
            _ => None,
        }
    }

    for direct_key in [
        "channelAvatarViewModel",
        "avatarViewModel",
        "thumbnail",
        "foregroundThumbnail",
        "musicThumbnailRenderer",
        "backgroundImage",
    ] {
        if let Some(sub) = container.get(direct_key)
            && let Some(u) = from_avatar_object(sub)
        {
            return Some(upscale_thumb_s0(&u));
        }
    }
    find_avatar_recursive(container)
        .or_else(|| largest_thumbnail_url(container))
        .map(|u| upscale_thumb_s0(&u))
}

/// Parses `MM:SS`, `H:MM:SS`, or Indonesian `MM.SS` duration strings to seconds (`YouTubeMetadataParsing.kt`).
pub fn parse_duration_seconds(raw: Option<&str>) -> Option<i64> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.replace('.', ":");
    let parts: Vec<&str> = normalized.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let nums: Option<Vec<i64>> = parts.iter().map(|p| p.trim().parse::<i64>().ok()).collect();
    let nums = nums?;
    if nums.iter().any(|&n| n < 0) {
        return None;
    }
    let total = match nums.as_slice() {
        [m, s] => m.checked_mul(60)?.checked_add(*s)?,
        [h, m, s] => h
            .checked_mul(3600)?
            .checked_add(m.checked_mul(60)?)?
            .checked_add(*s)?,
        _ => return None,
    };
    Some(total)
}

pub fn playlist_id_from_canonical_url(url: &str) -> Option<String> {
    let query = url.split_once('?')?.1;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=')
            && k == "list"
            && !v.is_empty()
        {
            return Some(v.to_owned());
        }
    }
    None
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RendererFlags {
    pub is_explicit: bool,
    pub is_new: bool,
    pub is_podcast: bool,
    pub is_editable: bool,
}

/// Single-pass recursive scanner matching `YouTubeJsonFlags.kt` (`rendererFlags`).
pub fn renderer_flags(val: &Value) -> RendererFlags {
    let mut flags = RendererFlags::default();
    fn visit(val: &Value, flags: &mut RendererFlags) {
        match val {
            Value::Object(map) => {
                for (k, v) in map {
                    match k.as_str() {
                        "iconType" => {
                            if let Some(s) = v.as_str() {
                                if s == "MUSIC_EXPLICIT_BADGE" {
                                    flags.is_explicit = true;
                                } else if s == "MUSIC_NEW_RELEASE_BADGE" {
                                    flags.is_new = true;
                                }
                            }
                        }
                        "pageType" | "musicVideoType" => {
                            if let Some(s) = v.as_str()
                                && (s == "MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE"
                                    || s == "MUSIC_PAGE_TYPE_NON_MUSIC_AUDIO_TRACK_PAGE"
                                    || s == "MUSIC_VIDEO_TYPE_PODCAST_EPISODE")
                            {
                                flags.is_podcast = true;
                            }
                        }
                        "editPlaylistEndpoint" | "deletePlaylistEndpoint" => {
                            flags.is_editable = true;
                        }
                        _ => {}
                    }
                    visit(v, flags);
                }
            }
            Value::Array(arr) => {
                for child in arr {
                    visit(child, flags);
                }
            }
            _ => {}
        }
    }
    visit(val, &mut flags);
    flags
}

/// Detects edit actions inside a playlist browse response (`YouTubeJsonFlags.hasPlaylistEditControls`).
pub fn has_playlist_edit_controls(val: &Value) -> bool {
    let mut found = false;
    fn visit(val: &Value, found: &mut bool) {
        if *found {
            return;
        }
        match val {
            Value::Object(map) => {
                if map.contains_key("musicEditablePlaylistDetailHeaderRenderer")
                    || map.contains_key("deletePlaylistEndpoint")
                {
                    *found = true;
                    return;
                }
                if let Some(action) = map.get("action").and_then(Value::as_str)
                    && matches!(
                        action,
                        "ACTION_MOVE_VIDEO_BEFORE" | "ACTION_REMOVE_VIDEO" | "ACTION_ADD_VIDEO"
                    )
                {
                    *found = true;
                    return;
                }
                for child in map.values() {
                    visit(child, found);
                }
            }
            Value::Array(arr) => {
                for child in arr {
                    visit(child, found);
                }
            }
            _ => {}
        }
    }
    visit(val, &mut found);
    found
}

pub fn find_continuation_tokens(val: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    fn visit(val: &Value, out: &mut Vec<String>, seen: &mut HashSet<String>) {
        match val {
            Value::Object(map) => {
                for key in ["nextContinuationData", "nextRadioContinuationData"] {
                    if let Some(token) = map
                        .get(key)
                        .and_then(|d| d.get("continuation"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        && seen.insert(token.to_owned())
                    {
                        out.push(token.to_owned());
                    }
                }
                if let Some(token) = map
                    .get("continuationCommand")
                    .and_then(|c| c.get("token"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    && seen.insert(token.to_owned())
                {
                    out.push(token.to_owned());
                }
                for (k, child) in map {
                    // Never descend into menu or playlist rows for global shelf continuations.
                    if !matches!(k.as_str(), "menu" | "reloadContinuationData") {
                        visit(child, out, seen);
                    }
                }
            }
            Value::Array(arr) => {
                for child in arr {
                    visit(child, out, seen);
                }
            }
            _ => {}
        }
    }
    visit(val, &mut out, &mut seen);
    out
}

pub fn feedback_token(endpoint: Option<&Value>) -> Option<String> {
    endpoint?
        .get("feedbackEndpoint")
        .and_then(|f| f.get("feedbackToken"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

pub fn is_metadata_separator(text: &str) -> bool {
    let t = text.trim();
    t.is_empty() || matches!(t, "•" | "·" | "&" | ",")
}

pub fn page_title(response: &Value) -> Option<String> {
    let header = response.get("header")?;
    for key in [
        "musicHeaderRenderer",
        "musicDetailHeaderRenderer",
        "musicImmersiveHeaderRenderer",
        "musicVisualHeaderRenderer",
        "musicResponsiveHeaderRenderer",
    ] {
        if let Some(title) = header
            .get(key)
            .and_then(|h| h.get("title"))
            .and_then(run_text)
            && !title.trim().is_empty()
        {
            return Some(title);
        }
    }
    None
}
