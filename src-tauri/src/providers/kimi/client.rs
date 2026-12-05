use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    sync::Mutex,
    time::Duration,
};

use reqwest::{blocking::Client, StatusCode};
use serde_json::Value;

use super::KimiError;

const USAGES_PATH: &str = "/coding/v1/usages";
// International first, then China, per https://www.kimi.com/code/docs/en/.
const HOSTS: [&str; 2] = ["https://api.kimi.ai", "https://api.kimi.com"];

#[derive(Debug)]
pub struct EndpointResponse {
    pub status: StatusCode,
    pub body: Value,
}

pub struct KimiClient {
    client: Client,
    hosts: Vec<String>,
    // Fingerprint of the key and index of the host that accepted it last.
    working: Mutex<Option<(u64, usize)>>,
}

fn fingerprint(api_key: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    api_key.hash(&mut hasher);
    hasher.finish()
}

fn is_auth_rejection(status: StatusCode) -> bool {
    matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
}

impl KimiClient {
    pub fn new() -> Result<Self, KimiError> {
        Self::with_hosts(&HOSTS, Duration::from_secs(15))
    }

    fn with_hosts(hosts: &[&str], timeout: Duration) -> Result<Self, KimiError> {
        let client = Client::builder()
            .connect_timeout(Duration::from_secs(8))
            .timeout(timeout)
            .user_agent(concat!("OpenQuota/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| KimiError::ConnectionFailed)?;
        Ok(Self {
            client,
            hosts: hosts.iter().map(|host| (*host).to_owned()).collect(),
            working: Mutex::new(None),
        })
    }

    pub fn fetch(&self, api_key: &str) -> Result<EndpointResponse, KimiError> {
        let key = fingerprint(api_key);
        let preferred = match *self.working.lock().unwrap() {
            Some((known, index)) if known == key => index,
            _ => 0,
        };
        let mut first = None;
        for offset in 0..self.hosts.len() {
            let index = (preferred + offset) % self.hosts.len();
            let response = self.fetch_from(&self.hosts[index], api_key)?;
            if !is_auth_rejection(response.status) {
                if response.status.is_success() {
                    *self.working.lock().unwrap() = Some((key, index));
                }
                return Ok(response);
            }
            first.get_or_insert(response);
        }
        Ok(first.expect("at least one host is configured"))
    }

    fn fetch_from(&self, host: &str, api_key: &str) -> Result<EndpointResponse, KimiError> {
        let started = std::time::Instant::now();
        let response = self
            .client
            .get(format!("{host}{USAGES_PATH}"))
            .bearer_auth(api_key)
            .header("Accept", "application/json")
            .send()
            .map_err(|_| {
                crate::app_warn!("http", "kimi usages request failed (transport)");
                KimiError::ConnectionFailed
            })?;
        let status = response.status();
        crate::app_debug!(
            "http",
            "kimi usages HTTP {} ({}ms)",
            status.as_u16(),
            started.elapsed().as_millis()
        );
        let text = response.text().map_err(|_| KimiError::InvalidResponse)?;
        let body = serde_json::from_str(&text).unwrap_or(Value::Null);
        Ok(EndpointResponse { status, body })
    }
}

#[cfg(test)]
impl KimiClient {
    pub fn for_test(url: &str, timeout: Duration) -> Self {
        Self::with_hosts(&[url], timeout).unwrap()
    }

    pub fn for_test_hosts(hosts: &[&str], timeout: Duration) -> Self {
        Self::with_hosts(hosts, timeout).unwrap()
    }
}
