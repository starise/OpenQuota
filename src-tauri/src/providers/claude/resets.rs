//! Claude rate limit resets: the one-off "reset for free" grants Anthropic lists in the
//! `cedar_ember` block of the OAuth usage response when the request opts in with
//! `cedar_ember=1`.

use chrono::{DateTime, Utc};
use reqwest::StatusCode;
use serde_json::Value;

use crate::{
    models::{MetricValue, MetricValueKind, ValueMetric},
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
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResetGrantStatus {
    pub eligible: bool,
    pub grants: Vec<ResetGrant>,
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
            });
        }
        Some(Self {
            eligible: block.get("eligible").and_then(Value::as_bool) == Some(true),
            grants,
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

    /// The grant holding the reset that expires at `expiry`, as the reset row listed it.
    pub fn grant_for_expiry(
        &self,
        expiry: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Option<&ResetGrant> {
        self.available_grants(now).find(|grant| {
            grant.ends_at.is_some_and(|ends_at| {
                ends_at
                    .signed_duration_since(expiry)
                    .num_milliseconds()
                    .abs()
                    < 1_000
            })
        })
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
        for grant in self.available_grants(now) {
            count += grant.resets_left;
            if let Some(ends_at) = grant.ends_at {
                expiries_at.extend(std::iter::repeat_n(ends_at, grant.resets_left as usize));
            }
        }
        expiries_at.sort();
        ValueMetric {
            id: "rateLimitResets".into(),
            label: "Rate Limit Resets".into(),
            values: vec![MetricValue {
                number: count as f64,
                kind: MetricValueKind::Count,
                label: Some("available".into()),
                estimated: false,
            }],
            expiries_at,
        }
    }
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
    fn finds_the_grant_by_the_expiry_the_row_listed() {
        let now = Utc.with_ymd_and_hms(2026, 11, 29, 0, 0, 0).unwrap();
        let block = json!({
            "eligible": true,
            "grants": [
                grant("spent", 0, "2026-12-10T22:00:00Z"),
                grant("chosen", 1, "2026-12-10T22:00:00.400Z"),
                grant("later", 1, "2026-12-20T22:00:00Z")
            ]
        });
        let mut status = ResetGrantStatus::parse(Some(&block)).unwrap();
        let expiry = Utc.with_ymd_and_hms(2026, 12, 10, 22, 0, 0).unwrap();

        assert_eq!(
            status
                .grant_for_expiry(expiry, now)
                .map(|grant| grant.id.as_str()),
            Some("chosen")
        );
        status.record_claim("chosen", None);
        assert_eq!(status.grant_for_expiry(expiry, now), None);
        assert_eq!(status.metric(now).values[0].number, 1.0);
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
                ResetClaimOutcome::Failed,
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
