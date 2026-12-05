//! Claude rate limit resets: the one-off "reset for free" grants Anthropic lists in the
//! `cedar_ember` block of the OAuth usage response when the request opts in with
//! `cedar_ember=1`.

use chrono::{DateTime, Utc};
use reqwest::StatusCode;
use serde_json::Value;

use crate::{
    models::{MetricValue, MetricValueKind, ResetEntry, ValueMetric},
    providers::reset_claim::ResetClaimOutcome,
};

use super::mapper::reset_date;

/// Grants seen so far hold one reset each; a larger count is treated as malformed.
const MAX_RESETS_PER_GRANT: u64 = 50;

#[derive(Debug, Clone, PartialEq)]
pub struct ResetGrant {
    pub id: String,
    pub resets_left: u64,
    pub ends_at: Option<DateTime<Utc>>,
    /// The usage windows the grant refills, such as `five_hour`.
    pub clears: Vec<String>,
    pub grant_type: Option<String>,
    /// Whether Anthropic says the grant can be used now; `None` when the answer leaves it out.
    pub usable_now: Option<bool>,
    pub paused: bool,
}

impl ResetGrant {
    /// A grant is offered for a claim unless Anthropic says it can't be used now.
    pub fn claimable(&self) -> bool {
        self.usable_now != Some(false) && !self.paused
    }

    /// The limits the grant refills, by their card labels. A window this doesn't recognize leaves
    /// the list empty rather than understating it.
    pub fn restores(&self) -> Vec<String> {
        if self.clears.is_empty() {
            return match self.grant_type.as_deref() {
                Some("session") => vec!["Session".into()],
                Some("weekly") => vec!["Weekly".into()],
                _ => Vec::new(),
            };
        }
        self.clears
            .iter()
            .map(|window| match window.as_str() {
                "five_hour" => Some("Session".to_owned()),
                "seven_day" => Some("Weekly".to_owned()),
                "seven_day_overage_included" => Some("Fable".to_owned()),
                _ => None,
            })
            .collect::<Option<Vec<_>>>()
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResetGrantStatus {
    pub eligible: bool,
    pub grants: Vec<ResetGrant>,
    /// The grant Anthropic wants used first, when it names one.
    pub next_grant_id: Option<String>,
}

impl ResetGrantStatus {
    /// Reads the `cedar_ember` block. A missing block or a malformed grant yields `None`, which
    /// leaves the usage windows untouched.
    pub fn parse(block: Option<&Value>) -> Option<Self> {
        let block = block?.as_object()?;
        let mut grants = Vec::new();
        for grant in block
            .get("grants")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let id = grant
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())?;
            let resets_left = grant
                .get("resets_left")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite() && *value <= MAX_RESETS_PER_GRANT as f64)?
                .max(0.0)
                .floor() as u64;
            grants.push(ResetGrant {
                id: id.to_owned(),
                resets_left,
                ends_at: grant.get("ends_at").and_then(reset_date),
                clears: grant
                    .get("clears")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
                grant_type: non_empty_text(grant.get("type")),
                usable_now: grant.get("usable_now").and_then(Value::as_bool),
                paused: grant.get("paused").and_then(Value::as_bool) == Some(true),
            });
        }
        Some(Self {
            eligible: block.get("eligible").and_then(Value::as_bool) == Some(true),
            grants,
            next_grant_id: non_empty_text(block.get("next_grant_id")),
        })
    }

    /// The grants that still hold a reset the account can spend.
    pub fn available_grants(&self, now: DateTime<Utc>) -> impl Iterator<Item = &ResetGrant> {
        self.grants.iter().filter(move |grant| {
            self.eligible
                && grant.resets_left > 0
                && grant.ends_at.is_none_or(|ends_at| ends_at > now)
        })
    }

    /// The grant a claim names, while it still holds a reset.
    pub fn grant_for_id(&self, grant_id: &str, now: DateTime<Utc>) -> Option<&ResetGrant> {
        self.available_grants(now)
            .find(|grant| grant.id == grant_id)
    }

    /// Records a claim Anthropic accepted, so the row drops the spent reset before the next read.
    pub fn record_claim(&mut self, grant_id: &str, resets_left: Option<u64>) {
        if let Some(grant) = self.grants.iter_mut().find(|grant| grant.id == grant_id) {
            grant.resets_left = resets_left.unwrap_or_else(|| grant.resets_left.saturating_sub(1));
        }
    }

    pub fn metric(&self, now: DateTime<Utc>) -> ValueMetric {
        let mut count = 0;
        let mut expiries_at = Vec::new();
        let mut resets = Vec::new();
        for grant in self.available_grants(now) {
            count += grant.resets_left;
            if let Some(ends_at) = grant.ends_at {
                expiries_at.extend(std::iter::repeat_n(ends_at, grant.resets_left as usize));
                let entry = ResetEntry {
                    grant_id: grant.id.clone(),
                    expires_at: ends_at,
                    claimable: grant.claimable(),
                    next: self.next_grant_id.as_deref() == Some(grant.id.as_str()),
                    restores: grant.restores(),
                };
                resets.extend(std::iter::repeat_n(entry, grant.resets_left as usize));
            }
        }
        expiries_at.sort();
        // A stable sort keeps grants that share an expiry in the order Anthropic listed them.
        resets.sort_by_key(|entry| entry.expires_at);
        ValueMetric {
            id: "rateLimitResets".into(),
            label: "Rate Limit Resets".into(),
            values: vec![MetricValue {
                number: count as f64,
                kind: MetricValueKind::Count,
                label: Some("available".into()),
                estimated: false,
                currency: None,
            }],
            expiries_at,
            resets,
        }
    }
}

fn non_empty_text(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Grant ids seen so far look like `full-reset-2611`.
pub fn is_valid_grant_id(value: &str) -> bool {
    (1..=40).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b"_-".contains(&byte))
}

pub fn is_valid_request_id(value: &str) -> bool {
    (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
}

/// The organization a profile answer names, when it is a well-formed UUID safe to put in a URL.
pub fn organization_uuid(profile: &Value) -> Option<&str> {
    let uuid = profile.pointer("/organization/uuid")?.as_str()?;
    (uuid.len() == 36
        && uuid
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-'))
    .then_some(uuid)
}

/// The resets the grant has left after a claim, when Anthropic says.
pub fn claimed_resets_left(body: &Value) -> Option<u64> {
    body.get("resets_left")?.as_u64()
}

pub fn outcome_from_claim(status: StatusCode, body: &Value) -> ResetClaimOutcome {
    if !status.is_success() {
        return ResetClaimOutcome::Failed;
    }
    let code = match body.get("result").and_then(Value::as_str) {
        Some("unavailable") => body.get("reason").and_then(Value::as_str),
        result => result,
    };
    match code {
        Some("reset" | "already_used") => ResetClaimOutcome::Success,
        Some("not_limited") => ResetClaimOutcome::NothingToReset,
        Some("ineligible" | "no_grant" | "unknown_grant") => ResetClaimOutcome::NoCredit,
        Some("not_next_grant") => ResetClaimOutcome::NotNextGrant,
        Some("cooldown") => ResetClaimOutcome::Cooldown,
        Some("paused") => ResetClaimOutcome::Paused,
        Some("reset_unconfirmed") => ResetClaimOutcome::ResetUnconfirmed,
        Some("stamp_indeterminate") => ResetClaimOutcome::StampIndeterminate,
        _ => ResetClaimOutcome::Failed,
    }
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use reqwest::StatusCode;
    use serde_json::json;

    use super::{
        is_valid_grant_id, is_valid_request_id, organization_uuid, outcome_from_claim,
        ResetGrantStatus,
    };
    use crate::providers::reset_claim::ResetClaimOutcome;

    fn grant(id: &str, resets_left: u64, ends_at: &str) -> serde_json::Value {
        json!({
            "id": id,
            "label": "One full limit reset",
            "resets_total": 1,
            "resets_left": resets_left,
            "ends_at": ends_at,
            "clears": ["five_hour", "seven_day"],
            "usable_now": true,
            "type": "full"
        })
    }

    #[test]
    fn counts_each_reset_left_with_its_expiry() {
        let now = Utc.with_ymd_and_hms(2026, 11, 29, 0, 0, 0).unwrap();
        let block = json!({
            "eligible": true,
            "grants": [
                grant("later", 2, "2026-12-20T22:00:00+00:00"),
                grant("spent", 0, "2026-12-05T22:00:00+00:00"),
                grant("expired", 1, "2026-11-01T22:00:00+00:00"),
                grant("sooner", 1, "2026-12-10T22:00:00+00:00")
            ]
        });
        let metric = ResetGrantStatus::parse(Some(&block)).unwrap().metric(now);

        assert_eq!(metric.id, "rateLimitResets");
        assert_eq!(metric.values[0].number, 3.0);
        assert_eq!(
            metric
                .expiries_at
                .iter()
                .map(|date| date.to_rfc3339())
                .collect::<Vec<_>>(),
            [
                "2026-12-10T22:00:00+00:00",
                "2026-12-20T22:00:00+00:00",
                "2026-12-20T22:00:00+00:00"
            ]
        );
    }

    #[test]
    fn an_ineligible_account_has_no_resets_to_spend() {
        let block = json!({
            "eligible": false,
            "ineligible_reason": "surface",
            "grants": [grant("full", 1, "2099-01-01T00:00:00Z")]
        });
        let metric = ResetGrantStatus::parse(Some(&block))
            .unwrap()
            .metric(Utc::now());
        assert_eq!(metric.values[0].number, 0.0);
        assert!(metric.expiries_at.is_empty());
    }

    #[test]
    fn a_missing_or_malformed_block_is_ignored() {
        assert_eq!(ResetGrantStatus::parse(None), None);
        assert_eq!(ResetGrantStatus::parse(Some(&json!(null))), None);
        for malformed in [
            json!({"eligible": true, "grants": [{"resets_left": 1}]}),
            json!({"eligible": true, "grants": [{"id": "full", "resets_left": "many"}]}),
            json!({"eligible": true, "grants": [{"id": "full", "resets_left": 1e12}]}),
        ] {
            assert_eq!(ResetGrantStatus::parse(Some(&malformed)), None);
        }
    }

    #[test]
    fn finds_each_grant_by_its_id_even_when_expiries_match() {
        let now = Utc.with_ymd_and_hms(2026, 11, 29, 0, 0, 0).unwrap();
        let block = json!({
            "eligible": true,
            "grants": [
                grant("spent", 0, "2026-12-10T22:00:00Z"),
                grant("first", 1, "2026-12-10T22:00:00Z"),
                grant("second", 1, "2026-12-10T22:00:00Z")
            ]
        });
        let mut status = ResetGrantStatus::parse(Some(&block)).unwrap();

        for id in ["first", "second"] {
            assert_eq!(
                status.grant_for_id(id, now).map(|grant| grant.id.as_str()),
                Some(id)
            );
        }
        assert_eq!(status.grant_for_id("spent", now), None);
        assert_eq!(status.grant_for_id("missing", now), None);
        status.record_claim("second", None);
        assert_eq!(status.grant_for_id("second", now), None);
        assert!(status.grant_for_id("first", now).is_some());
        assert_eq!(status.metric(now).values[0].number, 1.0);
    }

    #[test]
    fn keeps_grant_identity_and_claimability() {
        let now = Utc.with_ymd_and_hms(2026, 11, 29, 0, 0, 0).unwrap();
        let block = json!({
            "eligible": true,
            "next_grant_id": "second",
            "grants": [
                grant("first", 1, "2026-12-10T22:00:00Z"),
                grant("second", 1, "2026-12-10T22:00:00Z"),
                {
                    "id": "paused",
                    "resets_left": 1,
                    "ends_at": "2026-12-11T22:00:00Z",
                    "clears": ["five_hour"],
                    "usable_now": true,
                    "paused": true
                },
                {
                    "id": "later",
                    "resets_left": 1,
                    "ends_at": "2026-12-12T22:00:00Z",
                    "type": "weekly",
                    "usable_now": false
                },
                {"id": "sparse", "resets_left": 2, "ends_at": "2026-12-13T22:00:00Z"}
            ]
        });
        let status = ResetGrantStatus::parse(Some(&block)).unwrap();
        assert_eq!(status.next_grant_id.as_deref(), Some("second"));
        assert_eq!(status.grants[0].grant_type.as_deref(), Some("full"));
        assert_eq!(status.grants[4].grant_type, None);

        let resets = status.metric(now).resets;
        let summary = resets
            .iter()
            .map(|entry| {
                (
                    entry.grant_id.as_str(),
                    entry.expires_at.to_rfc3339(),
                    entry.claimable,
                    entry.next,
                    entry.restores.join("+"),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            summary,
            [
                (
                    "first",
                    "2026-12-10T22:00:00+00:00".to_owned(),
                    true,
                    false,
                    "Session+Weekly".to_owned()
                ),
                (
                    "second",
                    "2026-12-10T22:00:00+00:00".to_owned(),
                    true,
                    true,
                    "Session+Weekly".to_owned()
                ),
                (
                    "paused",
                    "2026-12-11T22:00:00+00:00".to_owned(),
                    false,
                    false,
                    "Session".to_owned()
                ),
                (
                    "later",
                    "2026-12-12T22:00:00+00:00".to_owned(),
                    false,
                    false,
                    "Weekly".to_owned()
                ),
                (
                    "sparse",
                    "2026-12-13T22:00:00+00:00".to_owned(),
                    true,
                    false,
                    String::new()
                ),
                (
                    "sparse",
                    "2026-12-13T22:00:00+00:00".to_owned(),
                    true,
                    false,
                    String::new()
                ),
            ]
        );
    }

    #[test]
    fn names_restored_limits_only_when_every_window_is_known() {
        let now = Utc.with_ymd_and_hms(2026, 11, 29, 0, 0, 0).unwrap();
        let block = json!({
            "eligible": true,
            "grants": [
                {
                    "id": "fable",
                    "resets_left": 1,
                    "ends_at": "2026-12-10T22:00:00Z",
                    "clears": ["seven_day_overage_included"]
                },
                {
                    "id": "unknown",
                    "resets_left": 1,
                    "ends_at": "2026-12-11T22:00:00Z",
                    "clears": ["five_hour", "something_new"]
                },
                {
                    "id": "malformed",
                    "resets_left": 1,
                    "ends_at": "2026-12-12T22:00:00Z",
                    "clears": "five_hour",
                    "type": 7,
                    "usable_now": "yes"
                }
            ]
        });
        let resets = ResetGrantStatus::parse(Some(&block))
            .unwrap()
            .metric(now)
            .resets;
        assert_eq!(resets[0].restores, ["Fable"]);
        assert!(resets[1].restores.is_empty());
        assert!(resets[2].restores.is_empty());
        assert!(resets[2].claimable);
    }

    #[test]
    fn maps_claim_answers_to_outcomes() {
        let cases = [
            (
                json!({"result": "reset", "resets_left": 0}),
                ResetClaimOutcome::Success,
            ),
            (
                json!({"result": "already_used"}),
                ResetClaimOutcome::Success,
            ),
            (
                json!({"result": "not_limited"}),
                ResetClaimOutcome::NothingToReset,
            ),
            (json!({"result": "no_grant"}), ResetClaimOutcome::NoCredit),
            (
                json!({"result": "unavailable", "reason": "unknown_grant"}),
                ResetClaimOutcome::NoCredit,
            ),
            (
                json!({"result": "unavailable", "reason": "cooldown"}),
                ResetClaimOutcome::Cooldown,
            ),
            (
                json!({"result": "unavailable", "reason": "paused"}),
                ResetClaimOutcome::Paused,
            ),
            (
                json!({"result": "not_next_grant"}),
                ResetClaimOutcome::NotNextGrant,
            ),
            (
                json!({"result": "reset_unconfirmed"}),
                ResetClaimOutcome::ResetUnconfirmed,
            ),
            (
                json!({"result": "stamp_indeterminate"}),
                ResetClaimOutcome::StampIndeterminate,
            ),
            (
                json!({"result": "something_new"}),
                ResetClaimOutcome::Failed,
            ),
        ];
        for (body, outcome) in cases {
            assert_eq!(outcome_from_claim(StatusCode::OK, &body), outcome, "{body}");
        }
        assert_eq!(
            outcome_from_claim(StatusCode::FORBIDDEN, &json!({"result": "reset"})),
            ResetClaimOutcome::Failed
        );
    }

    #[test]
    fn only_well_formed_ids_reach_a_claim() {
        assert!(is_valid_grant_id("full-reset-2611"));
        assert!(!is_valid_grant_id("../reset"));
        assert!(!is_valid_grant_id(""));
        assert!(is_valid_request_id("6f1c2a5e-4b7d-4a3e-9f0a-1c2b3d4e5f60"));
        assert!(!is_valid_request_id("id with spaces"));
        assert_eq!(
            organization_uuid(
                &json!({"organization": {"uuid": "0a1b2c3d-4e5f-6071-8293-a4b5c6d7e8f9"}})
            ),
            Some("0a1b2c3d-4e5f-6071-8293-a4b5c6d7e8f9")
        );
        assert_eq!(
            organization_uuid(&json!({"organization": {"uuid": "../../admin"}})),
            None
        );
    }
}
