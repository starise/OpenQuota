use chrono::{DateTime, Utc};
use reqwest::{blocking::Client, StatusCode};
use serde_json::Value;

use super::{auth::ClaudeOAuthConfig, ClaudeError};

/// The oldest Claude Code version OpenQuota identifies as. Anthropic decides some answers, such as
/// rate limit reset eligibility, by the client version, and refuses old ones.
const MIN_CLAUDE_CODE_VERSION: &str = "2.1.332";

#[derive(Clone)]
pub struct ClaudeClient {
    client: Client,
}

impl ClaudeClient {
    pub fn new() -> Result<Self, ClaudeError> {
        Self::with_timeout(std::time::Duration::from_secs(15))
    }

    fn with_timeout(timeout: std::time::Duration) -> Result<Self, ClaudeError> {
        Ok(Self {
            client: Client::builder()
                .timeout(timeout)
                .build()
                .map_err(|_| ClaudeError::ConnectionFailed)?,
        })
    }

    pub fn fetch_usage(
        &self,
        token: &str,
        config: &ClaudeOAuthConfig,
        user_agent: &str,
    ) -> Result<(StatusCode, Value, Option<u64>), ClaudeError> {
        self.get_json(&config.usage_url(), token, user_agent, "usage")
    }

    /// Reads the account's rate limit reset grants. Anthropic rate-limits this request hard, so
    /// callers ask at most once an hour.
    pub fn fetch_reset_grants(
        &self,
        token: &str,
        config: &ClaudeOAuthConfig,
        user_agent: &str,
    ) -> Result<(StatusCode, Value), ClaudeError> {
        self.get_json(
            &config.reset_grants_url(),
            token,
            user_agent,
            "reset grants",
        )
        .map(|(status, body, _)| (status, body))
    }

    /// Reads the signed-in account and its organization.
    pub fn fetch_profile(
        &self,
        token: &str,
        config: &ClaudeOAuthConfig,
        user_agent: &str,
    ) -> Result<(StatusCode, Value), ClaudeError> {
        self.get_json(&config.profile_url(), token, user_agent, "profile")
            .map(|(status, body, _)| (status, body))
    }

    /// Spends one reset of `grant_id`. Anthropic answers a retry with the same `request_id` as
    /// `already_used` instead of spending a second reset.
    pub fn claim_reset(
        &self,
        token: &str,
        config: &ClaudeOAuthConfig,
        user_agent: &str,
        organization_uuid: &str,
        grant_id: &str,
        request_id: &str,
    ) -> Result<(StatusCode, Value), ClaudeError> {
        let response = self
            .client
            .post(config.reset_claim_url(organization_uuid))
            .timeout(std::time::Duration::from_secs(25))
            .bearer_auth(token.trim())
            .header("Accept", "application/json")
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("User-Agent", user_agent)
            .json(&serde_json::json!({
                "program": "cedar_ember",
                "grant_id": grant_id,
                "request_id": request_id,
            }))
            .send()
            .map_err(|_| {
                crate::app_warn!("http", "claude reset claim request failed (transport)");
                ClaudeError::ConnectionFailed
            })?;
        let status = response.status();
        crate::app_debug!("http", "claude reset claim HTTP {}", status.as_u16());
        let body = response.json().unwrap_or(Value::Null);
        Ok((status, body))
    }

    fn get_json(
        &self,
        url: &str,
        token: &str,
        user_agent: &str,
        what: &str,
    ) -> Result<(StatusCode, Value, Option<u64>), ClaudeError> {
        let started = std::time::Instant::now();
        let response = self
            .client
            .get(url)
            .bearer_auth(token.trim())
            .header("Accept", "application/json")
            .header("anthropic-beta", "oauth-2025-04-20")
            .header("User-Agent", user_agent)
            .send()
            .map_err(|_| {
                crate::app_warn!("http", "claude {what} request failed (transport)");
                ClaudeError::ConnectionFailed
            })?;
        let status = response.status();
        crate::app_debug!(
            "http",
            "claude {what} HTTP {} ({}ms)",
            status.as_u16(),
            started.elapsed().as_millis()
        );
        let retry_after = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| parse_retry_after(value, Utc::now()));
        let body = if status.is_success() {
            response.json().map_err(|_| ClaudeError::InvalidResponse)?
        } else {
            Value::Null
        };
        Ok((status, body, retry_after))
    }
}

/// The User-Agent Claude Code sends: the installed version, or the minimum when it is older or
/// unknown.
pub fn user_agent(installed_version: Option<&str>) -> String {
    let version = installed_version
        .map(str::trim)
        .filter(|version| {
            parse_version(version).is_some_and(|installed| {
                parse_version(MIN_CLAUDE_CODE_VERSION).is_some_and(|minimum| installed > minimum)
            })
        })
        .unwrap_or(MIN_CLAUDE_CODE_VERSION);
    format!("claude-cli/{version} (external, cli)")
}

fn parse_version(value: &str) -> Option<(u64, u64, u64)> {
    let mut parts = value.split('.').map(|part| part.parse::<u64>().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(version)
}

fn parse_retry_after(value: &str, now: DateTime<Utc>) -> Option<u64> {
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(seconds);
    }
    let date = DateTime::parse_from_rfc2822(value).ok()?.to_utc();
    let milliseconds = date.signed_duration_since(now).num_milliseconds().max(0) as u64;
    Some(milliseconds.div_ceil(1000))
}

#[cfg(test)]
mod tests {
    use reqwest::StatusCode;

    use chrono::{TimeZone, Utc};

    use super::{parse_retry_after, user_agent, ClaudeClient};
    use crate::providers::{
        claude::{auth::ClaudeOAuthConfig, ClaudeError},
        test_http,
    };

    fn config(base: &str) -> ClaudeOAuthConfig {
        ClaudeOAuthConfig::new(base)
    }

    #[test]
    fn usage_success_reads_json_and_retry_after() {
        let base = test_http::serve_once(200, &[("retry-after", "120")], r#"{"plan":"max"}"#);
        let (status, body, retry_after) = ClaudeClient::new()
            .unwrap()
            .fetch_usage("secret-token", &config(&base), "test-agent")
            .unwrap();

        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["plan"], "max");
        assert_eq!(retry_after, Some(120));
    }

    #[test]
    fn malformed_usage_and_timeout_return_safe_errors() {
        let malformed = test_http::serve_once(200, &[], "secret-token: not-json");
        let error = ClaudeClient::new()
            .unwrap()
            .fetch_usage("secret-token", &config(&malformed), "test-agent")
            .unwrap_err();
        assert!(matches!(error, ClaudeError::InvalidResponse));
        assert!(!error.to_string().contains("secret-token"));

        let timeout = test_http::serve_once_after(
            test_http::TIMEOUT_TEST_RESPONSE_DELAY,
            200,
            &[],
            r#"{"plan":"max"}"#,
        );
        let error = ClaudeClient::with_timeout(test_http::TIMEOUT_TEST_CLIENT_LIMIT)
            .unwrap()
            .fetch_usage("secret-token", &config(&timeout), "test-agent")
            .unwrap_err();
        assert!(matches!(error, ClaudeError::ConnectionFailed));
        assert!(!error.to_string().contains("secret-token"));
    }

    #[test]
    fn user_agent_uses_the_installed_version_unless_it_is_older_than_the_minimum() {
        assert_eq!(
            user_agent(Some(" 2.2.0 ")),
            "claude-cli/2.2.0 (external, cli)"
        );
        assert_eq!(
            user_agent(Some("2.1.10")),
            "claude-cli/2.1.332 (external, cli)"
        );
        for unusable in [
            None,
            Some(""),
            Some("2.1"),
            Some("2.1.x"),
            Some("2.1.400.1"),
        ] {
            assert_eq!(user_agent(unusable), "claude-cli/2.1.332 (external, cli)");
        }
    }

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        let now = Utc.with_ymd_and_hms(2015, 10, 21, 7, 27, 0).unwrap();
        assert_eq!(parse_retry_after("120", now), Some(120));
        assert_eq!(
            parse_retry_after("Wed, 21 Oct 2015 07:28:00 GMT", now),
            Some(60)
        );
    }
}
