use metro_core::{MetroError, MetroResult};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparisonConfig {
    /// Developer-only opt-in guard; disabled by default so production runs carry zero overhead.
    pub dev_enabled: bool,
    #[serde(default)]
    pub volatile_fields: HashSet<String>,
}

impl Default for ComparisonConfig {
    fn default() -> Self {
        Self {
            dev_enabled: false,
            volatile_fields: [
                "correlation_id",
                "timestamp",
                "revision",
                "downloaded_at",
                "library_added_at",
                "library_updated_at",
                "updated_at_ms",
                "recognized_at_ms",
            ]
            .into_iter()
            .map(ToOwned::to_owned)
            .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldDiff {
    pub path: String,
    pub expected: Value,
    pub actual: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparisonReport {
    pub method: String,
    pub matched: bool,
    pub diffs: Vec<FieldDiff>,
}

/// Rejects any mutating, account-modifying, or playback-reporting operation so the comparison
/// harness can never trigger dual-writes or duplicate external pings (`backend-migration-plan.md` line 185).
pub fn is_forbidden_comparison_method(method: &str) -> bool {
    let lower = method.trim().to_ascii_lowercase();
    lower.starts_with("library.")
        || lower.starts_with("session.replace")
        || lower.starts_with("session.clear")
        || lower.starts_with("stream.report")
        || lower.starts_with("integration.scrobble")
        || lower.starts_with("integration.downloads")
        || lower.starts_with("integration.recognition")
        || [
            "write",
            "upsert",
            "delete",
            "like",
            "subscribe",
            "create",
            "append",
            "move",
            "remove",
            "commit",
            "sync",
            "report",
            "scrobble",
            "download",
            "replace",
            "clear",
            "recognize",
        ]
        .iter()
        .any(|tok| lower.contains(tok))
}

/// Compares a sanitized Kotlin baseline fixture JSON against normalized Rust output.
pub fn compare_fixture_outputs(
    cfg: &ComparisonConfig,
    method: &str,
    kotlin_fixture: &Value,
    rust_output: &Value,
) -> MetroResult<ComparisonReport> {
    if !cfg.dev_enabled {
        return Err(MetroError::Unsupported(
            "developer comparison harness is disabled".to_owned(),
        ));
    }
    if is_forbidden_comparison_method(method) {
        return Err(MetroError::InvalidInput(format!(
            "comparison harness forbids mutating or playback-reporting method '{method}'"
        )));
    }
    let norm_expected = normalize_value(kotlin_fixture, &cfg.volatile_fields);
    let norm_actual = normalize_value(rust_output, &cfg.volatile_fields);
    let mut diffs = Vec::new();
    collect_diffs("$", &norm_expected, &norm_actual, &mut diffs);
    Ok(ComparisonReport {
        method: method.to_owned(),
        matched: diffs.is_empty(),
        diffs,
    })
}

fn normalize_value(val: &Value, volatile_fields: &HashSet<String>) -> Value {
    match val {
        Value::Object(obj) => {
            let mut out = Map::new();
            for (k, v) in obj {
                if volatile_fields.contains(k) {
                    continue;
                }
                out.insert(k.clone(), normalize_value(v, volatile_fields));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|v| normalize_value(v, volatile_fields))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn collect_diffs(path: &str, expected: &Value, actual: &Value, out: &mut Vec<FieldDiff>) {
    if expected == actual {
        return;
    }
    match (expected, actual) {
        (Value::Object(exp_map), Value::Object(act_map)) => {
            let mut keys: HashSet<&str> = exp_map.keys().map(String::as_str).collect();
            keys.extend(act_map.keys().map(String::as_str));
            let mut sorted: Vec<&str> = keys.into_iter().collect();
            sorted.sort_unstable();
            for k in sorted {
                let child = format!("{path}.{k}");
                match (exp_map.get(k), act_map.get(k)) {
                    (Some(ev), Some(av)) => collect_diffs(&child, ev, av, out),
                    (Some(ev), None) => out.push(FieldDiff {
                        path: child,
                        expected: ev.clone(),
                        actual: Value::Null,
                    }),
                    (None, Some(av)) => out.push(FieldDiff {
                        path: child,
                        expected: Value::Null,
                        actual: av.clone(),
                    }),
                    (None, None) => {}
                }
            }
        }
        (Value::Array(exp_arr), Value::Array(act_arr)) if exp_arr.len() == act_arr.len() => {
            for (i, (ev, av)) in exp_arr.iter().zip(act_arr.iter()).enumerate() {
                collect_diffs(&format!("{path}[{i}]"), ev, av, out);
            }
        }
        _ => out.push(FieldDiff {
            path: path.to_owned(),
            expected: expected.clone(),
            actual: actual.clone(),
        }),
    }
}
