use std::{
    collections::{hash_map::Entry, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Local, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use walkdir::WalkDir;

use crate::{
    pricing::{ModelPricing, TokenBreakdown},
    storage::Storage,
};

use super::{
    daily_usage::DailyUsageAccumulator,
    log_usage::{load_or_parse_log, parse_log_timestamp, LogCacheError},
};

const LOG_CACHE_SCHEMA_VERSION: u8 = 3;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
struct PiUsageEvent {
    id: Option<String>,
    session: PiSession,
    timestamp: DateTime<Utc>,
    card_id: String,
    model: String,
    carried_cost: Option<f64>,
    tokens: PiTokenBreakdown,
    reported_total_tokens: u64,
}

/// The session header of the file an event was read from. Pi entry IDs are short and only unique
/// inside one session, so the header is what tells independent sessions from forks.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct PiSession {
    id: Option<String>,
    started: Option<DateTime<Utc>>,
    /// Set by `/fork`, `/clone` and `newSession({ parentSession })`; such a file starts with a
    /// verbatim copy of the entries leading to the fork point.
    is_fork: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
struct PiTokenBreakdown {
    input: u64,
    cache_write_5m: u64,
    cache_write_1h: u64,
    cache_read: u64,
    output: u64,
}

impl PiTokenBreakdown {
    fn pricing_tokens(self) -> TokenBreakdown {
        TokenBreakdown {
            input: self.input,
            cache_write_5m: self.cache_write_5m,
            cache_write_1h: self.cache_write_1h,
            cache_read: self.cache_read,
            output: self.output,
            is_fast: false,
        }
    }
}

/// Folds usage written by pi into the card of the underlying model provider. Returns whether at
/// least one event contributed usage or an unknown-model marker to that card.
pub fn scan_into(
    storage: &Storage,
    now: DateTime<Utc>,
    pricing: &ModelPricing,
    card_id: &str,
    accumulator: &mut DailyUsageAccumulator,
) -> Result<bool, LogCacheError> {
    let home = home_directory();
    let directory = sessions_directory(
        env_text("PI_CODING_AGENT_SESSION_DIR").as_deref(),
        env_text("PI_CODING_AGENT_DIR").as_deref(),
        &home,
    );
    scan_directory_into(storage, &directory, now, pricing, card_id, accumulator)
}

fn scan_directory_into(
    storage: &Storage,
    directory: &Path,
    now: DateTime<Utc>,
    pricing: &ModelPricing,
    card_id: &str,
    accumulator: &mut DailyUsageAccumulator,
) -> Result<bool, LogCacheError> {
    let paths = discover_files(directory);
    let mut seen_paths = HashSet::with_capacity(paths.len());
    let mut events = Vec::new();
    for path in paths {
        seen_paths.insert(path.clone());
        let Some(parsed) = load_or_parse_log(
            storage,
            "pi",
            &path,
            LOG_CACHE_SCHEMA_VERSION,
            None,
            parse_jsonl,
        )?
        else {
            continue;
        };
        events.extend(parsed);
    }
    storage.prune_log_events("pi", &seen_paths)?;

    let since = now
        .with_timezone(&Local)
        .date_naive()
        .checked_sub_days(crate::policy::USAGE_HISTORY_LOOKBACK)
        .unwrap_or(NaiveDate::MIN);
    Ok(aggregate_into(
        deduplicate(events),
        card_id,
        since,
        now,
        pricing,
        accumulator,
    ))
}

fn sessions_directory(
    session_override: Option<&str>,
    config_override: Option<&str>,
    home: &Path,
) -> PathBuf {
    if let Some(path) = session_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return expand_home(path, home);
    }
    if let Some(path) = config_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return expand_home(path, home).join("sessions");
    }
    home.join(".pi").join("agent").join("sessions")
}

fn discover_files(directory: &Path) -> Vec<PathBuf> {
    let directory = fs::canonicalize(directory).unwrap_or_else(|_| directory.to_path_buf());
    let mut paths = WalkDir::new(directory)
        .follow_links(false)
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.file_type().is_file()
                && entry.path().extension().and_then(|value| value.to_str()) == Some("jsonl")
        })
        .map(|entry| entry.into_path())
        .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    paths
}

/// Reads every entry pi bills: assistant messages, `usage` entries, and the usage attached to
/// `compaction` and `branch_summary` entries. The latter two carry no provider or model, so they
/// are attributed to the model most recently active in the session (a model change or an
/// assistant message), as pi itself resolves it.
fn parse_jsonl(content: &str) -> Vec<PiUsageEvent> {
    let mut active_model: Option<(String, String)> = None;
    let session = content.lines().next().map(parse_header).unwrap_or_default();
    content
        .lines()
        .filter(|line| line.contains("\"usage\"") || line.contains("\"model_change\""))
        .filter_map(|line| parse_line(line, &session, &mut active_model))
        .collect()
}

fn parse_header(line: &str) -> PiSession {
    let Ok(object) = serde_json::from_str::<Value>(line) else {
        return PiSession::default();
    };
    if object.get("type").and_then(Value::as_str) != Some("session") {
        return PiSession::default();
    }
    PiSession {
        id: object.get("id").and_then(Value::as_str).map(str::to_owned),
        started: object
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_log_timestamp),
        is_fork: object
            .get("parentSession")
            .and_then(Value::as_str)
            .is_some_and(|parent| !parent.trim().is_empty()),
    }
}

fn parse_line(
    line: &str,
    session: &PiSession,
    active_model: &mut Option<(String, String)>,
) -> Option<PiUsageEvent> {
    let object = serde_json::from_str::<Value>(line).ok()?;
    let entry_type = object.get("type").and_then(Value::as_str)?;
    if entry_type == "model_change" {
        *active_model = text_pair(object.get("provider"), object.get("modelId"));
        return None;
    }
    let (provider, model, usage) = match entry_type {
        "message" => {
            let message = object.get("message")?.as_object()?;
            if message.get("role").and_then(Value::as_str) != Some("assistant") {
                return None;
            }
            *active_model = text_pair(message.get("provider"), message.get("model"));
            (
                message.get("provider")?.as_str()?.to_owned(),
                message
                    .get("model")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                message.get("usage")?.as_object()?,
            )
        }
        "usage" => (
            object.get("provider")?.as_str()?.to_owned(),
            object
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            object.get("usage")?.as_object()?,
        ),
        "compaction" | "branch_summary" => {
            let (provider, model) = active_model.clone()?;
            (provider, model, object.get("usage")?.as_object()?)
        }
        _ => return None,
    };
    let timestamp = parse_log_timestamp(object.get("timestamp")?.as_str()?)?;
    let card_id = mapped_card(&provider)?;
    let cache_write = unsigned_number(usage.get("cacheWrite")).unwrap_or_default();
    let cache_write_1h = unsigned_number(usage.get("cacheWrite1h")).unwrap_or_default();
    let carried_cost = usage
        .get("cost")
        .and_then(Value::as_object)
        .and_then(|cost| finite_number(cost.get("total")));

    Some(PiUsageEvent {
        id: object.get("id").and_then(Value::as_str).map(str::to_owned),
        session: session.clone(),
        timestamp,
        card_id: card_id.to_owned(),
        model: model.trim().to_owned(),
        carried_cost,
        tokens: PiTokenBreakdown {
            input: unsigned_number(usage.get("input")).unwrap_or_default(),
            cache_write_5m: cache_write.saturating_sub(cache_write_1h),
            cache_write_1h,
            cache_read: unsigned_number(usage.get("cacheRead")).unwrap_or_default(),
            output: unsigned_number(usage.get("output")).unwrap_or_default(),
        },
        reported_total_tokens: unsigned_number(usage.get("totalTokens")).unwrap_or_default(),
    })
}

fn text_pair(first: Option<&Value>, second: Option<&Value>) -> Option<(String, String)> {
    Some((
        first?.as_str()?.to_owned(),
        second
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
    ))
}

fn mapped_card(provider: &str) -> Option<&'static str> {
    match provider {
        "anthropic" | "claude-agent-sdk" => Some("claude"),
        "openai-codex" => Some("codex"),
        "cursor" => Some("cursor"),
        "zai" | "zhipu" => Some("zai"),
        "google-antigravity" => Some("antigravity"),
        "github-copilot" => Some("copilot"),
        _ => None,
    }
}

/// Pi IDs are unique only within a session, so entries are keyed by session plus ID. The one
/// legitimate repeat is a copy: a forked session starts with verbatim copies (same ID and
/// timestamp) of the entries leading to the fork point, and a duplicated session file repeats
/// its own session ID. Sessions are visited oldest first, so the original is the one kept; a
/// fork whose source is missing keeps its entries.
fn deduplicate(mut events: Vec<PiUsageEvent>) -> Vec<PiUsageEvent> {
    events.sort_by_key(|event| event.session.started);
    let mut seen: HashMap<(String, DateTime<Utc>), Option<String>> = HashMap::new();
    events
        .into_iter()
        .filter(|event| {
            let Some(id) = &event.id else {
                return true;
            };
            match seen.entry((id.clone(), event.timestamp)) {
                Entry::Vacant(slot) => {
                    slot.insert(event.session.id.clone());
                    true
                }
                Entry::Occupied(owner) => {
                    let same_session =
                        event.session.id.is_some() && *owner.get() == event.session.id;
                    !(event.session.is_fork || same_session)
                }
            }
        })
        .collect()
}

fn aggregate_into(
    events: Vec<PiUsageEvent>,
    card_id: &str,
    since: NaiveDate,
    now: DateTime<Utc>,
    pricing: &ModelPricing,
    accumulator: &mut DailyUsageAccumulator,
) -> bool {
    let mut contributed = false;
    for event in events {
        if event.card_id != card_id || event.timestamp > now {
            continue;
        }
        let date = event.timestamp.with_timezone(&Local).date_naive();
        if date < since {
            continue;
        }
        let model = event.model.trim();
        let display_model = if model.is_empty() {
            "Unattributed"
        } else {
            model
        };
        if let Some(cost) = event.carried_cost.filter(|cost| *cost > 0.0) {
            accumulator.add_exact(date, event.reported_total_tokens, cost, display_model);
            contributed = true;
        } else if !model.is_empty() {
            if let Some(cost) =
                pricing.estimated_cost_dollars(model, event.tokens.pricing_tokens(), true)
            {
                accumulator.add(date, event.reported_total_tokens, cost, model);
                contributed = true;
            } else if event.reported_total_tokens > 0 {
                accumulator.add_unpriced(date, event.reported_total_tokens, model);
                contributed = true;
            }
        }
    }
    contributed
}

fn finite_number(value: Option<&Value>) -> Option<f64> {
    let number = match value? {
        Value::Number(value) => value.as_f64()?,
        Value::String(value) => value.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    number.is_finite().then_some(number)
}

fn unsigned_number(value: Option<&Value>) -> Option<u64> {
    let number = finite_number(value)?;
    if number < 0.0 || number > u64::MAX as f64 {
        return None;
    }
    Some(number.trunc() as u64)
}

fn env_text(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn home_directory() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn expand_home(value: &str, home: &Path) -> PathBuf {
    if value == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        return home.join(rest);
    }
    PathBuf::from(value)
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, fs, path::Path};

    use chrono::{TimeZone, Utc};
    use tempfile::tempdir;

    use super::{
        aggregate_into, mapped_card, parse_jsonl, parse_line, scan_directory_into,
        sessions_directory,
    };
    use crate::{
        pricing::{ModelPricing, ModelRates, PricingCatalog, PricingSupplement},
        providers::daily_usage::DailyUsageAccumulator,
        storage::Storage,
    };

    fn now() -> chrono::DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 7, 12, 12, 0, 0).unwrap()
    }

    fn line(id: &str, provider: &str, model: &str, cost: &str) -> String {
        let cost = serde_json::from_str::<serde_json::Value>(cost).unwrap();
        serde_json::json!({
            "type": "message",
            "id": id,
            "timestamp": "2026-07-12T10:00:00.000Z",
            "message": {
                "role": "assistant",
                "provider": provider,
                "model": model,
                "usage": {
                    "input": 100,
                    "output": 50,
                    "cacheRead": 10,
                    "cacheWrite": 30,
                    "cacheWrite1h": 12,
                    "totalTokens": 202,
                    "cost": {"total": cost}
                }
            }
        })
        .to_string()
    }

    fn parse_line_alone(line: &str) -> Option<super::PiUsageEvent> {
        parse_line(line, &Default::default(), &mut None)
    }

    fn pricing() -> ModelPricing {
        ModelPricing::new(
            PricingSupplement::default(),
            PricingCatalog {
                entries: HashMap::from([("priced-model".into(), ModelRates::new(10.0, 20.0))]),
                ..PricingCatalog::default()
            },
            PricingCatalog::default(),
        )
    }

    #[test]
    fn path_resolution_uses_session_then_config_then_default() {
        let home = Path::new("/home/tester");
        assert_eq!(
            sessions_directory(Some("~/pi-sessions"), Some("~/ignored"), home),
            home.join("pi-sessions")
        );
        assert_eq!(
            sessions_directory(None, Some("~/pi-config"), home),
            home.join("pi-config").join("sessions")
        );
        assert_eq!(
            sessions_directory(Some("  "), Some("  "), home),
            home.join(".pi").join("agent").join("sessions")
        );
    }

    #[test]
    fn parser_maps_cards_splits_cache_and_accepts_numeric_strings() {
        let event = parse_line_alone(&line("one", "anthropic", "claude-model", "\"0.5\"")).unwrap();
        assert_eq!(event.card_id, "claude");
        assert_eq!(event.carried_cost, Some(0.5));
        assert_eq!(event.tokens.cache_write_5m, 18);
        assert_eq!(event.tokens.cache_write_1h, 12);
        assert_eq!(event.reported_total_tokens, 202);
        assert_eq!(mapped_card("openai-codex"), Some("codex"));
        assert_eq!(mapped_card("nvidia-nim"), None);
    }

    #[test]
    fn parser_rejects_unmapped_and_non_assistant_messages() {
        assert!(parse_line_alone(&line("one", "nvidia-nim", "model", "1")).is_none());
        let user = r#"{"type":"message","timestamp":"2026-07-12T10:00:00Z","message":{"role":"user","provider":"anthropic","usage":{}}}"#;
        assert!(parse_line_alone(user).is_none());
    }

    #[test]
    fn carried_cost_is_exact_zero_cost_is_priced_and_unknowns_are_reported() {
        let events = vec![
            parse_line_alone(&line("exact", "anthropic", "unknown-exact", "0.5")).unwrap(),
            parse_line_alone(&line("priced", "anthropic", "priced-model", "0")).unwrap(),
            parse_line_alone(&line("unknown", "anthropic", "missing-model", "0")).unwrap(),
        ];
        let mut accumulator = DailyUsageAccumulator::default();
        assert!(aggregate_into(
            events,
            "claude",
            chrono::NaiveDate::MIN,
            now(),
            &pricing(),
            &mut accumulator,
        ));
        let history = accumulator.build(now(), "From pi");
        let period = history.today.unwrap();
        assert_eq!(period.tokens, 606);
        assert!(period.cost_estimated);
        assert!((period.estimated_cost_usd.unwrap() - 0.502_43).abs() < 0.000_001);
        assert_eq!(period.unknown_models, ["missing-model"]);
    }

    const CACHE_WARM: &str = r#"{"type":"usage","id":"f6g7h8i9","parentId":"e5f6g7h8","timestamp":"2026-07-12T10:08:00.000Z","kind":"cache_warm","provider":"anthropic","model":"claude-sonnet-4-5","usage":{"input":0,"output":0,"cacheRead":50000,"cacheWrite":0,"totalTokens":50000,"cost":{"input":0,"output":0,"cacheRead":0.015,"cacheWrite":0,"total":0.015}}}"#;

    #[test]
    fn usage_entries_are_counted_with_their_own_provider_and_model() {
        let events = parse_jsonl(CACHE_WARM);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].card_id, "claude");
        assert_eq!(events[0].model, "claude-sonnet-4-5");
        assert_eq!(events[0].reported_total_tokens, 50_000);
        assert_eq!(events[0].tokens.cache_read, 50_000);
        assert_eq!(events[0].carried_cost, Some(0.015));

        let mut accumulator = DailyUsageAccumulator::default();
        assert!(aggregate_into(
            events,
            "claude",
            chrono::NaiveDate::MIN,
            now(),
            &pricing(),
            &mut accumulator,
        ));
        let period = accumulator.build(now(), "From pi").today.unwrap();
        assert_eq!(period.tokens, 50_000);
        assert!(!period.cost_estimated);
        assert!((period.estimated_cost_usd.unwrap() - 0.015).abs() < 0.000_001);
    }

    #[test]
    fn summary_usage_is_attributed_to_the_model_active_in_the_session() {
        let summary_usage = serde_json::json!({
            "input": 1000, "output": 200, "cacheRead": 0, "cacheWrite": 0,
            "totalTokens": 1200, "cost": {"total": 0.02}
        });
        let session = [
            r#"{"type":"session","version":3,"id":"s","timestamp":"2026-07-12T09:00:00.000Z","cwd":"/p"}"#.to_owned(),
            r#"{"type":"model_change","id":"m0000000","parentId":null,"timestamp":"2026-07-12T09:00:01.000Z","provider":"openai-codex","modelId":"gpt-model"}"#.to_owned(),
            serde_json::json!({
                "type": "compaction", "id": "c0000000", "parentId": "m0000000",
                "timestamp": "2026-07-12T09:30:00.000Z", "summary": "s",
                "firstKeptEntryId": "c0000000", "tokensBefore": 10, "usage": summary_usage
            })
            .to_string(),
            line("a0000000", "anthropic", "claude-model", "0.5"),
            serde_json::json!({
                "type": "branch_summary", "id": "b0000000", "parentId": "a0000000",
                "timestamp": "2026-07-12T10:30:00.000Z", "fromId": "a0000000",
                "summary": "s", "usage": summary_usage
            })
            .to_string(),
            r#"{"type":"compaction","id":"n0000000","parentId":null,"timestamp":"2026-07-12T10:31:00.000Z","summary":"s","firstKeptEntryId":"n0000000","tokensBefore":1}"#.to_owned(),
        ]
        .join("
");

        let events = parse_jsonl(&session);
        assert_eq!(events.len(), 3);
        assert_eq!(events[0].card_id, "codex");
        assert_eq!(events[0].model, "gpt-model");
        assert_eq!(events[0].reported_total_tokens, 1200);
        assert_eq!(events[0].carried_cost, Some(0.02));
        assert_eq!(events[2].card_id, "claude");
        assert_eq!(events[2].model, "claude-model");
        assert_eq!(events[2].id.as_deref(), Some("b0000000"));
    }

    #[test]
    fn summary_usage_without_a_known_model_is_skipped() {
        let compaction = r#"{"type":"compaction","id":"c0000000","parentId":null,"timestamp":"2026-07-12T09:30:00.000Z","summary":"s","firstKeptEntryId":"c0000000","tokensBefore":10,"usage":{"input":1,"output":1,"totalTokens":2}}"#;
        assert!(parse_jsonl(compaction).is_empty());
    }

    #[test]
    fn future_dated_events_do_not_contribute_usage() {
        let mut event =
            parse_line_alone(&line("future", "anthropic", "priced-model", "0.5")).unwrap();
        event.timestamp = now() + chrono::Duration::seconds(1);
        let mut accumulator = DailyUsageAccumulator::default();

        assert!(!aggregate_into(
            vec![event],
            "claude",
            chrono::NaiveDate::MIN,
            now(),
            &pricing(),
            &mut accumulator,
        ));
        assert!(accumulator.build(now(), "From pi").today.is_none());
    }

    fn header(id: &str, started: &str, parent: Option<&str>) -> String {
        let mut header = serde_json::json!({
            "type": "session", "version": 3, "id": id, "timestamp": started, "cwd": "/p"
        });
        if let Some(parent) = parent {
            header["parentSession"] = parent.into();
        }
        header.to_string()
    }

    fn scan_tokens(files: &[(&str, Vec<String>)]) -> u64 {
        let directory = tempdir().unwrap();
        let sessions = directory.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        for (name, lines) in files {
            fs::write(
                sessions.join(name),
                lines.join(
                    "
",
                ),
            )
            .unwrap();
        }
        let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
        let mut accumulator = DailyUsageAccumulator::default();
        scan_directory_into(
            &storage,
            &sessions,
            now(),
            &pricing(),
            "claude",
            &mut accumulator,
        )
        .unwrap();
        accumulator
            .build(now(), "From pi")
            .today
            .map_or(0, |period| period.tokens)
    }

    #[test]
    fn independent_sessions_sharing_an_entry_id_both_count() {
        let entry = line("deadbeef", "anthropic", "model", "0.5");
        let tokens = scan_tokens(&[
            (
                "a.jsonl",
                vec![
                    header("one", "2026-07-12T09:00:00.000Z", None),
                    entry.clone(),
                ],
            ),
            (
                "b.jsonl",
                vec![header("two", "2026-07-12T09:30:00.000Z", None), entry],
            ),
        ]);
        assert_eq!(tokens, 404);
    }

    #[test]
    fn entries_copied_into_a_fork_are_counted_once() {
        let copied = line("deadbeef", "anthropic", "model", "0.5");
        let own = line("cafef00d", "anthropic", "model", "0.5");
        let tokens = scan_tokens(&[
            (
                "parent.jsonl",
                vec![
                    header("one", "2026-07-12T09:00:00.000Z", None),
                    copied.clone(),
                ],
            ),
            (
                "fork.jsonl",
                vec![
                    header(
                        "two",
                        "2026-07-12T09:30:00.000Z",
                        Some("/sessions/parent.jsonl"),
                    ),
                    copied.clone(),
                    own,
                ],
            ),
            (
                "grandchild.jsonl",
                vec![
                    header(
                        "three",
                        "2026-07-12T09:45:00.000Z",
                        Some("/sessions/fork.jsonl"),
                    ),
                    copied,
                ],
            ),
        ]);
        assert_eq!(tokens, 404);
    }

    #[test]
    fn a_fork_is_counted_when_its_parent_file_is_gone() {
        let copied = line("deadbeef", "anthropic", "model", "0.5");
        let tokens = scan_tokens(&[(
            "fork.jsonl",
            vec![
                header("two", "2026-07-12T09:30:00.000Z", Some("/gone.jsonl")),
                copied,
            ],
        )]);
        assert_eq!(tokens, 202);
    }

    #[test]
    fn a_duplicated_session_file_is_counted_once() {
        let entry = line("deadbeef", "anthropic", "model", "0.5");
        let lines = vec![header("one", "2026-07-12T09:00:00.000Z", None), entry];
        let tokens = scan_tokens(&[("a.jsonl", lines.clone()), ("backup.jsonl", lines)]);
        assert_eq!(tokens, 202);
    }

    #[test]
    fn recursive_scan_uses_cache_and_folds_only_the_requested_card() {
        let directory = tempdir().unwrap();
        let sessions = directory.path().join("sessions");
        let log = sessions.join("project").join("session.jsonl");
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(
            &log,
            [
                line("claude", "anthropic", "claude-model", "0.5"),
                line("codex", "openai-codex", "gpt-model", "0.25"),
            ]
            .join("\n"),
        )
        .unwrap();
        let storage = Storage::open(&directory.path().join("cache.db")).unwrap();
        let mut accumulator = DailyUsageAccumulator::default();

        assert!(scan_directory_into(
            &storage,
            &sessions,
            now(),
            &pricing(),
            "claude",
            &mut accumulator,
        )
        .unwrap());
        let history = accumulator.build(now(), "From pi");
        assert_eq!(history.today.unwrap().tokens, 202);

        let mut second = DailyUsageAccumulator::default();
        assert!(
            scan_directory_into(&storage, &sessions, now(), &pricing(), "codex", &mut second,)
                .unwrap()
        );
        assert_eq!(second.build(now(), "From pi").today.unwrap().tokens, 202);
    }
}
