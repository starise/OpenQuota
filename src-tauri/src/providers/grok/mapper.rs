use chrono::{DateTime, Utc};
use reqwest::StatusCode;
use serde_json::Value;

use crate::models::{QuotaFormat, QuotaWindow, StatusMetric, StatusTone};

use super::{client::GrokResponse, GrokError};

const WEEKLY_PERIOD_TYPE: &str = "USAGE_PERIOD_TYPE_WEEKLY";
const WEEK_SECONDS: i64 = 7 * 24 * 60 * 60;

#[derive(Debug, PartialEq)]
pub struct GrokMetrics {
    pub quotas: Vec<QuotaWindow>,
    pub status_metrics: Vec<StatusMetric>,
}

#[derive(Debug, PartialEq)]
struct CreditsConfig {
    period_type: Option<String>,
    used_percent: Option<f64>,
    period: Option<(DateTime<Utc>, DateTime<Utc>)>,
    on_demand_cap_usd: f64,
}

pub fn map_credits(response: &GrokResponse) -> Result<GrokMetrics, GrokError> {
    require_success(response.status)?;
    let config = decode_credits(&response.body)?;
    let status_metrics = vec![StatusMetric {
        id: "payAsYouGo".into(),
        label: "Pay as you go".into(),
        text: if config.on_demand_cap_usd > 0.0 {
            format!("${:.2} cap", config.on_demand_cap_usd)
        } else {
            "Disabled".into()
        },
        tone: if config.on_demand_cap_usd > 0.0 {
            StatusTone::Positive
        } else {
            StatusTone::Neutral
        },
        subtitle: None,
    }];
    let quotas = weekly_quota(&config).into_iter().collect();
    Ok(GrokMetrics {
        quotas,
        status_metrics,
    })
}

/// The weekly meter needs a known usage and a known weekly period; anything less is left out
/// rather than guessed. A period without a type counts as weekly only when it spans seven days.
fn weekly_quota(config: &CreditsConfig) -> Option<QuotaWindow> {
    let used_percent = config.used_percent?;
    let (period_start, period_end) = config.period?;
    let period_seconds = period_end.signed_duration_since(period_start).num_seconds();
    let weekly = match config.period_type.as_deref() {
        Some(period_type) => period_type == WEEKLY_PERIOD_TYPE,
        None => period_seconds == WEEK_SECONDS,
    };
    weekly.then(|| QuotaWindow {
        id: "weekly".into(),
        label: "Weekly".into(),
        used_percent: used_percent.clamp(0.0, 100.0),
        resets_at: Some(period_end),
        period_seconds: period_seconds as u64,
        format: QuotaFormat::Percent,
        used_value: None,
        limit_value: None,
        unit: None,
        estimated: false,
        source_note: None,
        currency: None,
    })
}

pub fn plan_name(response: &GrokResponse) -> Option<String> {
    if !response.status.is_success() {
        return None;
    }
    response
        .body
        .get("subscription_tier_display")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn require_success(status: StatusCode) -> Result<(), GrokError> {
    if status.is_success() {
        Ok(())
    } else if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
        Err(GrokError::Expired)
    } else {
        Err(GrokError::RequestFailed(status.as_u16()))
    }
}

fn decode_credits(body: &Value) -> Result<CreditsConfig, GrokError> {
    let config = body
        .get("config")
        .and_then(Value::as_object)
        .ok_or(GrokError::InvalidResponse)?;
    let current = config.get("currentPeriod").and_then(Value::as_object);
    let period_type = current
        .and_then(|period| period.get("type"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let period_start = date(current.and_then(|period| period.get("start")))
        .or_else(|| date(config.get("billingPeriodStart")));
    let period_end = date(current.and_then(|period| period.get("end")))
        .or_else(|| date(config.get("billingPeriodEnd")));
    let period = match (period_start, period_end) {
        (Some(start), Some(end)) if end > start => Some((start, end)),
        (Some(_), Some(_)) => return Err(GrokError::InvalidResponse),
        _ => None,
    };

    let reported_percent = match config.get("creditUsagePercent") {
        Some(value) => Some(finite_number(value).ok_or(GrokError::InvalidResponse)?),
        None => None,
    };
    let on_demand_cap = money_cents(config, "onDemandCap")?;
    let on_demand_used = money_cents(config, "onDemandUsed")?;
    // Amounts arrive in cents; convert once.
    let on_demand_cap_usd = on_demand_cap.unwrap_or_default() / 100.0;
    let used_percent = reported_percent.or_else(|| {
        let cap = on_demand_cap.filter(|cap| *cap > 0.0)?;
        Some(on_demand_used? / cap * 100.0)
    });

    if used_percent.is_none()
        && period.is_none()
        && on_demand_cap.is_none()
        && on_demand_used.is_none()
    {
        return Err(GrokError::InvalidResponse);
    }
    Ok(CreditsConfig {
        period_type,
        used_percent,
        period,
        on_demand_cap_usd,
    })
}

/// Reads a `{"val": cents}` amount. An absent object is unknown; a present object without `val`
/// is the omitted zero of proto-JSON.
fn money_cents(
    config: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<f64>, GrokError> {
    let Some(value) = config.get(key) else {
        return Ok(None);
    };
    let object = value.as_object().ok_or(GrokError::InvalidResponse)?;
    match object.get("val") {
        Some(value) => finite_number(value)
            .map(Some)
            .ok_or(GrokError::InvalidResponse),
        None => Ok(Some(0.0)),
    }
}

fn date(value: Option<&Value>) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value?.as_str()?.trim())
        .ok()
        .map(|date| date.to_utc())
}

fn finite_number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
        .filter(|value: &f64| value.is_finite())
}

#[cfg(test)]
mod tests {
    use reqwest::StatusCode;
    use serde_json::{json, Value};

    use super::{map_credits, plan_name, GrokResponse};
    use crate::{models::StatusTone, providers::grok::GrokError};

    fn response(body: Value) -> GrokResponse {
        GrokResponse {
            status: StatusCode::OK,
            body,
        }
    }

    fn fixture(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    fn captured() -> Value {
        serde_json::from_str(include_str!("fixtures/credits.json")).unwrap()
    }

    fn shaped(period_type: &str, percent: Option<Value>, cap: Option<Value>) -> Value {
        let mut config = json!({
            "currentPeriod": {
                "type": period_type,
                "start": "2026-06-30T21:36:52.140114+00:00",
                "end": "2026-07-07T21:36:52.140114+00:00"
            }
        });
        if let Some(percent) = percent {
            config["creditUsagePercent"] = percent;
        }
        if let Some(cap) = cap {
            config["onDemandCap"] = json!({"val": cap});
        }
        json!({"config": config})
    }

    #[test]
    fn captured_weekly_payload_maps_meter_and_disabled_status() {
        let mapped = map_credits(&response(captured())).unwrap();

        assert_eq!(mapped.quotas.len(), 1);
        let weekly = &mapped.quotas[0];
        assert_eq!(weekly.id, "weekly");
        assert_eq!(weekly.used_percent, 99.0);
        assert_eq!(weekly.period_seconds, 7 * 24 * 60 * 60);
        assert_eq!(
            weekly.resets_at.unwrap().to_rfc3339(),
            "2026-07-07T21:36:52.140114+00:00"
        );
        assert_eq!(mapped.status_metrics[0].text, "Disabled");
        assert_eq!(mapped.status_metrics[0].tone, StatusTone::Neutral);
    }

    #[test]
    fn enabled_cap_maps_to_positive_status() {
        let mapped = map_credits(&response(shaped(
            "USAGE_PERIOD_TYPE_WEEKLY",
            Some(json!(25)),
            Some(json!(2500)),
        )))
        .unwrap();

        assert_eq!(mapped.status_metrics[0].text, "$25.00 cap");
        assert_eq!(mapped.status_metrics[0].tone, StatusTone::Positive);
    }

    #[test]
    fn a_monthly_period_is_not_mislabeled_as_weekly() {
        let mapped = map_credits(&response(shaped(
            "USAGE_PERIOD_TYPE_MONTHLY",
            Some(json!(25)),
            None,
        )))
        .unwrap();

        assert!(mapped.quotas.is_empty());
        assert_eq!(mapped.status_metrics[0].text, "Disabled");
    }

    #[test]
    fn percent_is_clamped_to_the_meter_range() {
        let high = map_credits(&response(shaped(
            "USAGE_PERIOD_TYPE_WEEKLY",
            Some(json!(150)),
            None,
        )))
        .unwrap();
        assert_eq!(high.quotas[0].used_percent, 100.0);
    }

    #[test]
    fn billing_period_fields_stand_in_for_the_current_period() {
        let mapped = map_credits(&response(fixture(include_str!(
            "fixtures/credits_billing_period.json"
        ))))
        .unwrap();

        assert_eq!(mapped.quotas.len(), 1);
        assert_eq!(mapped.quotas[0].used_percent, 40.0);
        assert_eq!(mapped.quotas[0].period_seconds, 7 * 24 * 60 * 60);
        assert_eq!(mapped.status_metrics[0].text, "Disabled");
    }

    #[test]
    fn percent_only_payload_keeps_the_card_without_a_meter() {
        let mapped = map_credits(&response(fixture(include_str!(
            "fixtures/credits_percent_only.json"
        ))))
        .unwrap();

        assert!(mapped.quotas.is_empty());
        assert_eq!(mapped.status_metrics[0].text, "Disabled");
    }

    #[test]
    fn missing_percent_is_derived_from_on_demand_usage() {
        let mapped = map_credits(&response(fixture(include_str!(
            "fixtures/credits_on_demand.json"
        ))))
        .unwrap();

        assert_eq!(mapped.quotas[0].used_percent, 20.0);
        assert_eq!(mapped.status_metrics[0].text, "$25.00 cap");
    }

    #[test]
    fn period_only_payload_does_not_invent_usage() {
        let mapped = map_credits(&response(fixture(include_str!(
            "fixtures/credits_period_only.json"
        ))))
        .unwrap();

        assert!(mapped.quotas.is_empty());
        assert_eq!(mapped.status_metrics[0].text, "Disabled");
    }

    #[test]
    fn schema_drift_and_invalid_periods_fail_loudly() {
        for body in [
            json!({}),
            json!({"config": {}}),
            shaped("USAGE_PERIOD_TYPE_WEEKLY", Some(json!("high")), None),
            shaped(
                "USAGE_PERIOD_TYPE_WEEKLY",
                Some(json!(10)),
                Some(json!("many")),
            ),
            json!({"config": {
                "currentPeriod": {
                    "type": "USAGE_PERIOD_TYPE_WEEKLY",
                    "start": "2026-07-07T00:00:00Z",
                    "end": "2026-07-01T00:00:00Z"
                }
            }}),
        ] {
            assert!(matches!(
                map_credits(&response(body)),
                Err(GrokError::InvalidResponse)
            ));
        }
    }

    #[test]
    fn auth_and_other_http_failures_stay_distinct() {
        for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
            assert!(matches!(
                map_credits(&GrokResponse {
                    status,
                    body: Value::Null
                }),
                Err(GrokError::Expired)
            ));
        }
        assert!(matches!(
            map_credits(&GrokResponse {
                status: StatusCode::SERVICE_UNAVAILABLE,
                body: Value::Null
            }),
            Err(GrokError::RequestFailed(503))
        ));
    }

    #[test]
    fn settings_plan_is_optional_and_trimmed() {
        assert_eq!(
            plan_name(&response(json!({"subscription_tier_display": " Heavy "}))).as_deref(),
            Some("Heavy")
        );
        assert_eq!(plan_name(&response(json!({}))), None);
        assert_eq!(
            plan_name(&GrokResponse {
                status: StatusCode::FORBIDDEN,
                body: json!({"subscription_tier_display": "Hidden"})
            }),
            None
        );
    }
}
