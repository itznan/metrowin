use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

use crate::parsers::json_helpers::run_text;

static AUDIENCE_NUMBER_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\p{Nd}+(?:[\p{Zs}.,٬٫'’]\p{Nd}+)*").expect("valid audience number regex")
});

static AUDIENCE_FORMAT_CONTROLS_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\p{Cf}").expect("valid format controls regex"));

static AUDIENCE_LATIN_OR_WORD_UNIT_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(?:mln|mio|milj|mil|mrd|mi|mn|jt|rb|tr|[kmbt]|тыс|млн|млрд|трлн|ألف|مليون|مليار|هزار|میلیون|میلیارد|কো|লাখ|কোটি|क॰|लाख|करोड़|ล้าน|พัน)\.?",
    )
    .expect("valid audience unit regex")
});

static AUDIENCE_CJK_UNIT_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[万萬亿億兆만억조]").expect("valid cjk unit regex"));

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudienceCount {
    pub text: String,
    pub is_count_only: bool,
}

impl AudienceCount {
    pub fn with_label(&self, label: &str) -> String {
        if self.is_count_only {
            format!("{} {label}", self.text)
        } else {
            self.text.clone()
        }
    }
}

fn is_letter_or_mark(c: char) -> bool {
    c.is_alphabetic()
        || matches!(c as u32, 0x0300..=0x036F | 0x0900..=0x097F | 0x0980..=0x09FF)
            && !c.is_alphanumeric()
}

fn match_unit_at_start(slice: &str) -> Option<&str> {
    if let Some(m) = AUDIENCE_LATIN_OR_WORD_UNIT_REGEX.find(slice)
        && m.start() == 0
    {
        let next_ch = slice[m.end()..].chars().next();
        if next_ch.is_none_or(|c| !is_letter_or_mark(c)) {
            return Some(m.as_str());
        }
    }
    if let Some(m) = AUDIENCE_CJK_UNIT_REGEX.find(slice)
        && m.start() == 0
    {
        let next_ch = slice[m.end()..].chars().next();
        if next_ch.is_none_or(|c| matches!(c, '人' | '位' | '명') || !is_letter_or_mark(c)) {
            return Some(m.as_str());
        }
    }
    None
}

fn match_unit_at_end(before: &str) -> Option<usize> {
    if before.is_empty() {
        return None;
    }
    let last_word = AUDIENCE_LATIN_OR_WORD_UNIT_REGEX
        .find_iter(before)
        .filter(|m| m.end() == before.len())
        .find(|m| {
            before[..m.start()]
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_alphabetic())
        });
    if let Some(m) = last_word {
        return Some(m.start());
    }
    if let Some(m) = AUDIENCE_CJK_UNIT_REGEX
        .find_iter(before)
        .filter(|m| m.end() == before.len())
        .find(|_| true)
    {
        return Some(m.start());
    }
    None
}

/// Parses localized audience / subscriber strings matching `FormatUtils.kt` `parseAudienceCount`.
/// Preserves ambiguous or non-numeric strings as `is_count_only: false`.
pub fn parse_audience_count(raw: Option<&str>) -> Option<AudienceCount> {
    let raw = raw?;
    if raw.trim().is_empty() {
        return None;
    }
    let text = AUDIENCE_FORMAT_CONTROLS_REGEX
        .replace_all(raw, "")
        .trim()
        .to_owned();
    let original = AudienceCount {
        text: raw.to_owned(),
        is_count_only: false,
    };

    let mut matches = AUDIENCE_NUMBER_REGEX.find_iter(&text);
    let number = matches.next()?;
    if matches.next().is_some() {
        return Some(original);
    }

    let before = text[..number.start()].trim_end();
    let trailing = &text[number.end()..];
    let ws_len = trailing.len() - trailing.trim_start().len();
    let ws = &trailing[..ws_len];
    let after = &trailing[ws_len..];

    let suffix = match_unit_at_start(after);
    let prefix_start = match_unit_at_end(before);

    if suffix.is_some() && prefix_start.is_some() {
        return Some(original);
    }

    let count = if let Some(suf) = suffix {
        format!("{}{ws}{suf}", number.as_str())
    } else if let Some(p_start) = prefix_start {
        text[p_start..number.end()].to_owned()
    } else if before.is_empty() && after.is_empty() {
        number.as_str().to_owned()
    } else {
        return Some(original);
    };

    Some(AudienceCount {
        text: count,
        is_count_only: true,
    })
}

/// Cleans count strings while keeping uncertain localized text intact (`YouTubeArtistParser.kt`).
pub fn clean_audience_count(raw: Option<&str>) -> Option<String> {
    parse_audience_count(raw).map(|a| a.text)
}

pub fn parse_subscriber_count(header: &Value) -> Option<String> {
    let sub_btn = header
        .get("subscriptionButton")
        .and_then(|s| s.get("subscribeButtonRenderer"));
    let raw = sub_btn
        .and_then(|b| b.get("subscriberCountText"))
        .and_then(run_text)
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            sub_btn
                .and_then(|b| b.get("longSubscriberCountText"))
                .and_then(run_text)
                .filter(|s| !s.trim().is_empty())
        });
    clean_audience_count(raw.as_deref())
}

pub fn parse_monthly_listener_count(header: &Value) -> Option<String> {
    let raw = header
        .get("monthlyListenerCount")
        .and_then(run_text)
        .filter(|s| !s.trim().is_empty());
    clean_audience_count(raw.as_deref())
}

pub fn monthly_audience_text(raw: Option<&str>, label: &str) -> Option<String> {
    parse_audience_count(raw).map(|a| a.with_label(label))
}
