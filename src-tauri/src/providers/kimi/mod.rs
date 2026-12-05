mod auth;
mod client;
mod mapper;

use std::sync::Arc;

use chrono::Utc;
use reqwest::StatusCode;
use thiserror::Error;

use crate::models::{
    ApiKeyStatus, MetricDefinition, MetricSection, ProviderDefinition, ProviderErrorKind,
    ProviderLink, ProviderSnapshot, UsageHistory,
};

use self::{
    auth::KimiAuthStore,
    client::{EndpointResponse, KimiClient},
    mapper::map_usage,
};

use super::{ProviderError, UsageProvider};

pub(crate) fn definition() -> ProviderDefinition {
    ProviderDefinition {
        id: "kimi".into(),
        display_name: "Kimi".into(),
        short_name: "K".into(),
        fallback_enabled: false,
        local_usage_source_note: None,
        links: vec![
            ProviderLink::new("Dashboard", "https://www.kimi.com/code/console"),
            ProviderLink::new("API Keys", "https://www.kimi.com/code/console"),
        ],
        metrics: vec![
            MetricDefinition::quota(
                "kimi.session",
                "Session",
                "session",
                false,
                true,
                MetricSection::AlwaysVisible,
                true,
                "S",
            ),
            MetricDefinition::quota(
                "kimi.monthly",
                "Monthly",
                "monthly",
                false,
                true,
                MetricSection::AlwaysVisible,
                true,
                "M",
            ),
            MetricDefinition::quota(
                "kimi.weekly",
                "Weekly",
                "weekly",
                false,
                true,
                MetricSection::OnDemand,
                false,
                "W",
            ),
        ],
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub(super) enum KimiError {
    #[error("Add a Kimi API key in Customize or set KIMI_API_KEY.")]
    MissingKey,
    #[error("The Kimi API key is invalid. Check it in the Kimi Code console.")]
    InvalidKey,
    #[error("Could not reach Kimi. Check your internet connection.")]
    ConnectionFailed,
    #[error("Kimi usage data is temporarily unavailable.")]
    InvalidResponse,
    #[error("Kimi request failed (HTTP {0}).")]
    RequestFailed(u16),
    #[error("The Kimi API key could not be read or updated.")]
    CredentialStorage,
}

impl From<KimiError> for ProviderError {
    fn from(error: KimiError) -> Self {
        let kind = match error {
            KimiError::MissingKey | KimiError::InvalidKey => ProviderErrorKind::Authentication,
            KimiError::ConnectionFailed => ProviderErrorKind::Network,
            KimiError::RequestFailed(429) => ProviderErrorKind::RateLimited,
            KimiError::RequestFailed(401) => ProviderErrorKind::Authentication,
            KimiError::RequestFailed(403) => ProviderErrorKind::Permission,
            KimiError::RequestFailed(_) | KimiError::InvalidResponse => {
                ProviderErrorKind::InvalidResponse
            }
            KimiError::CredentialStorage => ProviderErrorKind::CredentialStorage,
        };
        ProviderError::new(kind, error.to_string())
    }
}

pub struct KimiProvider {
    auth: KimiAuthStore,
    client: Arc<KimiClient>,
}

impl KimiProvider {
    pub fn new() -> Result<Self, ProviderError> {
        Ok(Self {
            auth: KimiAuthStore::new(),
            client: Arc::new(KimiClient::new().map_err(ProviderError::from)?),
        })
    }

    #[cfg(test)]
    fn with_dependencies(auth: KimiAuthStore, client: KimiClient) -> Self {
        Self {
            auth,
            client: Arc::new(client),
        }
    }

    fn refresh_snapshot(&self, api_key: &str) -> Result<ProviderSnapshot, ProviderError> {
        let response = required_response(self.client.fetch(api_key))?;
        let mapped = map_usage(&response.body)?;
        Ok(ProviderSnapshot {
            provider_id: "kimi".into(),
            plan: mapped.plan,
            quotas: mapped.quotas,
            value_metrics: Vec::new(),
            status_metrics: Vec::new(),
            notices: Vec::new(),
            usage: UsageHistory::default(),
            warnings: Vec::new(),
            refreshed_at: Utc::now(),
        })
    }
}

impl UsageProvider for KimiProvider {
    fn definition(&self) -> ProviderDefinition {
        definition()
    }

    fn has_local_credentials(&self) -> bool {
        self.auth.has_local_credentials()
    }

    fn refresh(&self) -> Result<ProviderSnapshot, ProviderError> {
        let api_key = self
            .auth
            .load()
            .map_err(ProviderError::from)?
            .ok_or_else(|| ProviderError::from(KimiError::MissingKey))?;
        self.refresh_snapshot(api_key.as_str())
    }

    fn api_key_status(&self) -> Option<Result<ApiKeyStatus, ProviderError>> {
        Some(self.auth.status().map_err(ProviderError::from))
    }

    fn supports_api_key_configuration(&self) -> bool {
        true
    }

    fn save_api_key(&self, value: &str) -> Result<(), ProviderError> {
        self.auth.save(value).map_err(ProviderError::from)
    }

    fn delete_api_key(&self) -> Result<(), ProviderError> {
        self.auth.delete().map_err(ProviderError::from)
    }
}

fn required_response(
    response: Result<EndpointResponse, KimiError>,
) -> Result<EndpointResponse, KimiError> {
    let response = response?;
    if matches!(response.status, StatusCode::UNAUTHORIZED) {
        return Err(KimiError::InvalidKey);
    }
    if !response.status.is_success() {
        return Err(KimiError::RequestFailed(response.status.as_u16()));
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        io::{Read, Write},
        net::TcpListener,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc, Mutex,
        },
        time::Duration,
    };

    use crate::{
        models::ProviderErrorKind,
        providers::{api_key::*, test_http, UsageProvider},
    };

    use super::{auth::KimiAuthStore, client::KimiClient, definition, KimiProvider};

    #[derive(Default)]
    struct MemorySecrets(Mutex<HashMap<String, Vec<u8>>>);

    impl SecretBackend for MemorySecrets {
        fn read(&self, account: &str) -> Result<Option<SecretBytes>, String> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .get(account)
                .cloned()
                .map(SecretBytes::new))
        }
        fn write(&self, account: &str, value: &[u8]) -> Result<(), String> {
            self.0
                .lock()
                .unwrap()
                .insert(account.to_owned(), value.to_vec());
            Ok(())
        }
        fn delete(&self, account: &str) -> Result<(), String> {
            self.0.lock().unwrap().remove(account);
            Ok(())
        }
    }

    struct Environment(HashMap<String, String>);
    impl EnvironmentReader for Environment {
        fn value(&self, name: &str) -> Option<String> {
            self.0.get(name).cloned()
        }
    }

    fn auth(key: Option<&str>) -> KimiAuthStore {
        KimiAuthStore::with_store(ApiKeyStore::with_backends(
            "kimi",
            "KIMI_API_KEY",
            Arc::new(MemorySecrets::default()),
            Arc::new(Environment(
                key.map(|value| HashMap::from([("KIMI_API_KEY".into(), value.into())]))
                    .unwrap_or_default(),
            )),
        ))
    }

    const QUOTA_BODY: &str = r#"{"user":{"membership":{"level":"LEVEL_BASIC"}},
        "usage":{"limit":"100","used":"25","resetTime":"2026-08-10T02:17:43.139020Z"},
        "limits":[{"window":{"duration":300,"timeUnit":"TIME_UNIT_MINUTE"},
        "detail":{"limit":"100","remaining":"80","resetTime":"2026-08-07T06:17:43.139020Z"}}]}"#;

    #[test]
    fn refresh_maps_usage_and_window() {
        let url = test_http::serve_once(200, &[], QUOTA_BODY);
        let provider = KimiProvider::with_dependencies(
            auth(Some("secret")),
            KimiClient::for_test(&url, Duration::from_secs(1)),
        );

        let snapshot = provider.refresh().unwrap();
        assert_eq!(snapshot.provider_id, "kimi");
        assert_eq!(snapshot.plan.as_deref(), Some("Basic"));
        assert_eq!(
            snapshot
                .quotas
                .iter()
                .map(|quota| quota.id.as_str())
                .collect::<Vec<_>>(),
            ["session", "weekly"]
        );
    }

    #[test]
    fn missing_invalid_and_rate_limited_keys_are_distinct() {
        let missing = KimiProvider::with_dependencies(
            auth(None),
            KimiClient::for_test(
                &test_http::serve_once(200, &[], QUOTA_BODY),
                Duration::from_secs(1),
            ),
        )
        .refresh()
        .unwrap_err();
        assert_eq!(missing.kind(), ProviderErrorKind::Authentication);

        let invalid = KimiProvider::with_dependencies(
            auth(Some("bad-key")),
            KimiClient::for_test(
                &test_http::serve_once(401, &[], "{}"),
                Duration::from_secs(1),
            ),
        )
        .refresh()
        .unwrap_err();
        assert_eq!(invalid.kind(), ProviderErrorKind::Authentication);
        assert!(!invalid.to_string().contains("bad-key"));

        let forbidden = KimiProvider::with_dependencies(
            auth(Some("secret")),
            KimiClient::for_test(
                &test_http::serve_once(403, &[], "{}"),
                Duration::from_secs(1),
            ),
        )
        .refresh()
        .unwrap_err();
        assert_eq!(forbidden.kind(), ProviderErrorKind::Permission);

        let rate_limited = KimiProvider::with_dependencies(
            auth(Some("secret")),
            KimiClient::for_test(
                &test_http::serve_once(429, &[], "{}"),
                Duration::from_secs(1),
            ),
        )
        .refresh()
        .unwrap_err();
        assert_eq!(rate_limited.kind(), ProviderErrorKind::RateLimited);
    }

    /// Serves `status` for every request and counts the hits.
    fn serve_counting(status: u16, body: &'static str) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let mut request = [0_u8; 4096];
                let _ = stream.read(&mut request);
                counter.fetch_add(1, Ordering::SeqCst);
                let response = format!(
                    "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (url, hits)
    }

    fn two_hosts(
        first: (u16, &'static str),
        second: (u16, &'static str),
    ) -> (KimiProvider, Arc<AtomicUsize>, Arc<AtomicUsize>) {
        let (first_url, first_hits) = serve_counting(first.0, first.1);
        let (second_url, second_hits) = serve_counting(second.0, second.1);
        let provider = KimiProvider::with_dependencies(
            auth(Some("secret")),
            KimiClient::for_test_hosts(&[&first_url, &second_url], Duration::from_secs(1)),
        );
        (provider, first_hits, second_hits)
    }

    #[test]
    fn international_key_succeeds_on_first_host() {
        let (provider, first, second) = two_hosts((200, QUOTA_BODY), (401, "{}"));
        assert!(provider.refresh().is_ok());
        assert_eq!(first.load(Ordering::SeqCst), 1);
        assert_eq!(second.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn rejected_key_retries_other_host_and_remembers_it() {
        let (provider, first, second) = two_hosts((401, "{}"), (200, QUOTA_BODY));
        assert!(provider.refresh().is_ok());
        assert_eq!(first.load(Ordering::SeqCst), 1);
        assert_eq!(second.load(Ordering::SeqCst), 1);

        assert!(provider.refresh().is_ok());
        assert_eq!(first.load(Ordering::SeqCst), 1);
        assert_eq!(second.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn forbidden_on_first_host_also_retries() {
        let (provider, _, second) = two_hosts((403, "{}"), (200, QUOTA_BODY));
        assert!(provider.refresh().is_ok());
        assert_eq!(second.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn key_rejected_by_both_hosts_is_invalid() {
        let (provider, first, second) = two_hosts((401, "{}"), (401, "{}"));
        let error = provider.refresh().unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Authentication);
        assert_eq!(first.load(Ordering::SeqCst), 1);
        assert_eq!(second.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn non_auth_failures_do_not_switch_host() {
        for status in [429, 500, 503] {
            let (provider, first, second) = two_hosts((status, "{}"), (200, QUOTA_BODY));
            assert!(provider.refresh().is_err());
            assert_eq!(first.load(Ordering::SeqCst), 1);
            assert_eq!(second.load(Ordering::SeqCst), 0);
        }
    }

    #[test]
    fn transport_failure_does_not_switch_host() {
        let dead = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead_url = format!("http://{}", dead.local_addr().unwrap());
        drop(dead);
        let (second_url, second) = serve_counting(200, QUOTA_BODY);
        let provider = KimiProvider::with_dependencies(
            auth(Some("secret")),
            KimiClient::for_test_hosts(&[&dead_url, &second_url], Duration::from_secs(1)),
        );
        let error = provider.refresh().unwrap_err();
        assert_eq!(error.kind(), ProviderErrorKind::Network);
        assert_eq!(second.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn definition_exposes_expected_identity_and_metrics() {
        let definition = definition();
        assert_eq!(definition.id, "kimi");
        assert_eq!(definition.display_name, "Kimi");
        assert_eq!(
            definition
                .links
                .iter()
                .map(|link| link.label.as_str())
                .collect::<Vec<_>>(),
            ["Dashboard", "API Keys"]
        );
        assert_eq!(
            definition
                .metrics
                .iter()
                .map(|metric| metric.id.as_str())
                .collect::<Vec<_>>(),
            ["kimi.session", "kimi.monthly", "kimi.weekly"]
        );
        let monthly = definition
            .metrics
            .iter()
            .find(|metric| metric.id == "kimi.monthly")
            .unwrap();
        assert_eq!(
            monthly.default_section,
            crate::models::MetricSection::AlwaysVisible
        );
        assert!(monthly.default_enabled);
        assert!(monthly.default_pinned);

        let weekly = definition
            .metrics
            .iter()
            .find(|metric| metric.id == "kimi.weekly")
            .unwrap();
        assert_eq!(
            weekly.default_section,
            crate::models::MetricSection::OnDemand
        );
        assert!(weekly.default_enabled);
        assert!(!weekly.default_pinned);
    }
}
