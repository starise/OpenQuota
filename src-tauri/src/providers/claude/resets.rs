//! Claude rate limit resets: the one-off "reset for free" grants Anthropic lists in the
//! `cedar_ember` block of the OAuth usage response when the request opts in with
//! `cedar_ember=1`.

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::models::{MetricValue, MetricValueKind, ValueMetric};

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

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};
    use serde_json::json;

    use super::ResetGrantStatus;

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
}
