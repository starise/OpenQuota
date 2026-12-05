mod accounts;
pub mod auth;
mod client;
mod local_usage;
mod mapper;
mod resets;

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
};

use chrono::{Duration, Utc};
use reqwest::StatusCode;
use thiserror::Error;

use crate::{
    models::{
        MetricDefinition, MetricSection, ProviderDefinition, ProviderLink, ProviderNotice,
        ProviderNoticeTone, ProviderSnapshot, UsagePeriodSelection,
    },
    pricing::{ModelPricing, PricingStore},
    storage::Storage,
};

pub(crate) fn definition() -> ProviderDefinition {
    definition_for("claude", "Claude", true)
}

fn definition_for(id: &str, display_name: &str, fallback_enabled: bool) -> ProviderDefinition {
    let mut definition = ProviderDefinition {
        id: "claude".into(),
        display_name: display_name.into(),
        short_name: "Cl".into(),
        fallback_enabled,
        local_usage_source_note: Some("From your Claude usage history (estimated)".into()),
        links: vec![
            ProviderLink::new("Status", "https://status.anthropic.com/"),
            ProviderLink::new("Dashboard", "https://claude.ai/settings/usage"),
        ],
        metrics: vec![
            MetricDefinition::quota(
                "claude.session",
                "Session",
                "session",
                true,
                true,
                MetricSection::AlwaysVisible,
                true,
                "S",
            ),
            MetricDefinition::quota(
                "claude.weekly",
                "Weekly",
                "weekly",
                false,
                true,
                MetricSection::AlwaysVisible,
                true,
                "W",
            ),
            MetricDefinition::quota(
                "claude.sonnet",
                "Sonnet",
                "sonnet",
                false,
                false,
                MetricSection::OnDemand,
                false,
                "Sn",
            ),
            MetricDefinition::quota(
                "claude.fable",
                "Fable",
                "fable",
                false,
                false,
                MetricSection::OnDemand,
                false,
                "F",
            ),
            MetricDefinition::quota_or_value(
                "claude.extra",
                "Extra Usage",
                "extra",
                true,
                MetricSection::AlwaysVisible,
                false,
                "E",
            ),
            MetricDefinition::value(
                "claude.rateLimitResets",
                "Rate Limit Resets",
                "rateLimitResets",
                true,
                MetricSection::OnDemand,
                false,
                "R",
                Some("resets"),
            ),
            MetricDefinition::trend("claude.trend"),
            MetricDefinition::usage(
                "claude.today",
                "Today",
                UsagePeriodSelection::Today,
                MetricSection::OnDemand,
                "T",
            ),
            MetricDefinition::usage(
                "claude.yesterday",
                "Yesterday",
                UsagePeriodSelection::Yesterday,
                MetricSection::OnDemand,
                "Y",
            ),
            MetricDefinition::usage(
                "claude.last30",
                "Last 30 Days",
                UsagePeriodSelection::Last30Days,
                MetricSection::OnDemand,
                "M",
            ),
        ],
    };
    if id != "claude" {
        definition.id = id.into();
        for metric in &mut definition.metrics {
            if let Some(suffix) = metric.id.strip_prefix("claude.") {
                metric.id = format!("{id}.{suffix}");
            }
            metric.default_pinned = false;
        }
    }
    definition
}

use self::{
    auth::{
        load_candidates, oauth_config, ClaudeCredential, ClaudeCredentialGeneration,
        ClaudeCredentialScope,
    },
    client::ClaudeClient,
    local_usage::scan_local_usage,
    mapper::map_usage,
    resets::ResetGrantStatus,
};
use crate::providers::{log_usage::scan_or_cached_usage, reset_claim::ResetClaimOutcome};

#[derive(Debug, Error)]
pub enum ClaudeError {
    #[error("Not logged in. Run `claude` to authenticate.")]
    NotLoggedIn,
    #[error(
        "Claude Desktop login found, but its macOS-only encrypted session cannot be reused safely. Run `claude` in a terminal and sign in once."
    )]
    DesktopAppOnly,
    #[error("Open Claude Code to renew this login, then refresh OpenQuota.")]
    TokenExpired,
    #[error("Claude OAuth settings contain an invalid URL.")]
    InvalidOAuthUrl,
    #[error("Claude login changed during refresh. Refresh again.")]
    CredentialsChanged,
    #[error("The Claude account changed while OpenQuota was running. Restart OpenQuota to reconnect it safely.")]
    AccountChanged,
    #[error("Claude usage request failed (HTTP {0}).")]
    RequestFailed(u16),
    #[error("Claude returned an invalid usage response.")]
    InvalidResponse,
    #[error("Could not connect to Claude. Check your internet connection.")]
    ConnectionFailed,
    #[error("Local Claude usage logs could not be processed.")]
    LocalUsage,
    #[error("Claude account settings could not be loaded.")]
    AccountStore(#[from] crate::storage::StorageError),
}

pub struct ClaudeProvider {
    definition: ProviderDefinition,
    credential_scope: ClaudeCredentialScope,
    account_identity: Option<String>,
    log_roots: Vec<PathBuf>,
    include_standard_logs: bool,
    include_pi: bool,
    storage: Arc<Storage>,
    pricing: Arc<PricingStore>,
    client: ClaudeClient,
    cached_credential_fingerprint: Mutex<Option<[u8; 32]>>,
    last_good: Mutex<Option<ProviderSnapshot>>,
    rate_limited_until: Mutex<Option<chrono::DateTime<Utc>>>,
    reset_grants: Mutex<ResetGrantsCache>,
}

/// How often the reset grants are read. Anthropic rate-limits that request hard when polled.
const RESET_GRANTS_INTERVAL: Duration = Duration::hours(1);

#[derive(Default)]
struct ResetGrantsCache {
    /// When the grants were last asked for; `None` makes the next refresh ask.
    asked_at: Option<chrono::DateTime<Utc>>,
    /// The last answer; a failed read keeps it.
    status: Option<ResetGrantStatus>,
}

struct ClaudeRuntimeConfig {
    definition: ProviderDefinition,
    credential_scope: ClaudeCredentialScope,
    account_identity: Option<String>,
    log_roots: Vec<PathBuf>,
    include_standard_logs: bool,
    include_pi: bool,
}

pub(crate) fn runtimes(
    storage: Arc<Storage>,
    pricing: Arc<PricingStore>,
) -> Result<Vec<Arc<dyn crate::providers::UsageProvider>>, ClaudeError> {
    let discovery = accounts::discover(&storage)?;
    let client = ClaudeClient::new()?;
    Ok(runtime_configs(discovery)
        .into_iter()
        .map(|config| {
            Arc::new(ClaudeProvider::new_scoped(
                config,
                storage.clone(),
                pricing.clone(),
                client.clone(),
            )) as Arc<dyn crate::providers::UsageProvider>
        })
        .collect())
}

fn runtime_configs(discovery: accounts::ClaudeAccountDiscovery) -> Vec<ClaudeRuntimeConfig> {
    let mut configs = Vec::new();
    // A bare-ID account that moved to a config dir is still the `claude` card, so it replaces the
    // empty default-login placeholder instead of colliding with a second runtime of the same ID.
    let has_bare_scoped_account = discovery
        .accounts
        .iter()
        .any(|account| account.id == "claude");
    if let Some(account) = discovery.default_account {
        configs.push(ClaudeRuntimeConfig {
            definition: definition_for(&account.id, &account.display_name, true),
            credential_scope: ClaudeCredentialScope::Standard,
            account_identity: Some(account.identity),
            log_roots: account.log_roots,
            include_standard_logs: true,
            include_pi: true,
        });
    } else if !has_bare_scoped_account {
        configs.push(ClaudeRuntimeConfig {
            definition: definition(),
            credential_scope: ClaudeCredentialScope::Standard,
            account_identity: None,
            log_roots: Vec::new(),
            include_standard_logs: true,
            include_pi: true,
        });
    }
    for account in discovery.accounts {
        configs.push(ClaudeRuntimeConfig {
            definition: definition_for(&account.id, &account.display_name, false),
            credential_scope: account.credential_scope,
            account_identity: Some(account.identity),
            log_roots: account.log_roots,
            include_standard_logs: false,
            include_pi: false,
        });
    }
    configs
}

impl ClaudeProvider {
    #[cfg(test)]
    pub fn new(storage: Arc<Storage>, pricing: Arc<PricingStore>) -> Result<Self, ClaudeError> {
        Ok(Self::new_scoped(
            ClaudeRuntimeConfig {
                definition: definition(),
                credential_scope: ClaudeCredentialScope::Standard,
                account_identity: None,
                log_roots: Vec::new(),
                include_standard_logs: true,
                include_pi: true,
            },
            storage,
            pricing,
            ClaudeClient::new()?,
        ))
    }

    fn new_scoped(
        config: ClaudeRuntimeConfig,
        storage: Arc<Storage>,
        pricing: Arc<PricingStore>,
        client: ClaudeClient,
    ) -> Self {
        Self {
            definition: config.definition,
            credential_scope: config.credential_scope,
            account_identity: config.account_identity,
            log_roots: config.log_roots,
            include_standard_logs: config.include_standard_logs,
            include_pi: config.include_pi,
            storage,
            pricing,
            client,
            cached_credential_fingerprint: Mutex::new(None),
            last_good: Mutex::new(None),
            rate_limited_until: Mutex::new(None),
            reset_grants: Mutex::new(ResetGrantsCache::default()),
        }
    }

    fn provider_id(&self) -> &str {
        &self.definition.id
    }

    fn refresh_inner(&self) -> Result<ProviderSnapshot, ClaudeError> {
        let config = oauth_config()?;
        self.refresh_inner_with_config(&config)
    }

    fn refresh_inner_with_config(
        &self,
        config: &auth::ClaudeOAuthConfig,
    ) -> Result<ProviderSnapshot, ClaudeError> {
        let mut credential_reloads_remaining = 1;
        loop {
            match self.refresh_inner_once(config) {
                Err(ClaudeError::CredentialsChanged)
                    if credential_reloads_remaining > 0 && self.account_identity.is_some() =>
                {
                    credential_reloads_remaining -= 1;
                    crate::app_info!(
                        "auth:claude",
                        "credential source changed during refresh; reloading current login"
                    );
                }
                Ok(snapshot) => {
                    self.ensure_account_identity_current()?;
                    return Ok(snapshot);
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn refresh_inner_once(
        &self,
        config: &auth::ClaudeOAuthConfig,
    ) -> Result<ProviderSnapshot, ClaudeError> {
        self.ensure_account_identity_current()?;
        let candidates = load_candidates(&self.credential_scope);
        if candidates.is_empty() {
            crate::app_info!("auth:claude", "no reusable CLI credentials found");
            return Err(
                if matches!(self.credential_scope, ClaudeCredentialScope::Standard)
                    && auth::has_desktop_app_data()
                {
                    ClaudeError::DesktopAppOnly
                } else {
                    ClaudeError::NotLoggedIn
                },
            );
        }
        crate::app_debug!(
            "auth:claude",
            "credential candidates loaded ({})",
            candidates.len()
        );
        let now = Utc::now();
        let pricing = self.pricing.current();
        let credential_generation = ClaudeCredentialGeneration::from_candidates(&candidates);
        let mut last_auth_error = None;
        for credential in candidates {
            if last_auth_error.is_some() && !credential.has_profile_scope() {
                continue;
            }
            match self.refresh_candidate(&credential, config, now, &pricing, &credential_generation)
            {
                Ok(snapshot) => return Ok(snapshot),
                Err(error @ ClaudeError::TokenExpired) => {
                    last_auth_error = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        Err(last_auth_error.unwrap_or(ClaudeError::NotLoggedIn))
    }

    fn ensure_account_identity_current(&self) -> Result<(), ClaudeError> {
        let Some(expected) = self.account_identity.as_deref() else {
            return Ok(());
        };
        (accounts::identity_for_scope(&self.credential_scope).as_deref() == Some(expected))
            .then_some(())
            .ok_or(ClaudeError::AccountChanged)
    }

    fn refresh_candidate(
        &self,
        credential: &ClaudeCredential,
        config: &auth::ClaudeOAuthConfig,
        now: chrono::DateTime<Utc>,
        pricing: &ModelPricing,
        credential_generation: &ClaudeCredentialGeneration,
    ) -> Result<ProviderSnapshot, ClaudeError> {
        let mut warnings = Vec::new();
        let usage = scan_or_cached_usage(
            &self.storage,
            self.provider_id(),
            crate::providers::UsageProvider::cache_identity(self),
            "Claude",
            || {
                scan_local_usage(
                    &self.storage,
                    now,
                    pricing,
                    self.provider_id(),
                    &self.log_roots,
                    self.include_standard_logs,
                    self.include_pi,
                )
            },
            &mut warnings,
        );

        if credential.inference_only {
            return Ok(ProviderSnapshot {
                provider_id: self.provider_id().into(),
                plan: plan_name(credential),
                quotas: Vec::new(),
                value_metrics: Vec::new(),
                status_metrics: Vec::new(),
                notices: Vec::new(),
                usage,
                warnings,
                refreshed_at: now,
            });
        }
        if !credential.has_profile_scope() {
            warnings.push(
                "Re-login for live usage. Run `claude` and sign in again to restore subscription limits."
                    .into(),
            );
            return Ok(ProviderSnapshot {
                provider_id: self.provider_id().into(),
                plan: plan_name(credential),
                quotas: Vec::new(),
                value_metrics: Vec::new(),
                status_metrics: Vec::new(),
                notices: Vec::new(),
                usage,
                warnings,
                refreshed_at: now,
            });
        }
        self.activate_live_usage_cache(credential.fingerprint());
        let cooldown_until = self
            .rate_limited_until
            .lock()
            .ok()
            .and_then(|value| *value)
            .filter(|until| now < *until);
        if let Some(until) = cooldown_until {
            let retry = until.signed_duration_since(now).num_seconds().max(0) as u64;
            if let Some(mut snapshot) = self.last_good.lock().ok().and_then(|value| value.clone()) {
                snapshot.usage = usage;
                snapshot.warnings.push(
                    "Claude live usage is rate limited; showing the last successful limits.".into(),
                );
                snapshot.notices = vec![rate_limit_notice(retry, true)];
                snapshot.refreshed_at = now;
                return Ok(snapshot);
            }
            warnings.push(format!(
                "Claude live usage is rate limited; retrying in about {}.",
                retry_minutes(retry)
            ));
            return Ok(ProviderSnapshot {
                provider_id: self.provider_id().into(),
                plan: plan_name(credential),
                quotas: Vec::new(),
                value_metrics: Vec::new(),
                status_metrics: Vec::new(),
                notices: vec![rate_limit_notice(retry, false)],
                usage,
                warnings,
                refreshed_at: now,
            });
        }

        let token = credential.access_token().ok_or(ClaudeError::NotLoggedIn)?;
        let user_agent =
            client::user_agent(accounts::installed_cli_version(&self.credential_scope).as_deref());
        let (status, body, retry_after) = self.client.fetch_usage(token, config, &user_agent)?;
        if auth::credential_generation(&self.credential_scope) != *credential_generation {
            return Err(ClaudeError::CredentialsChanged);
        }
        self.ensure_account_identity_current()?;
        if status == StatusCode::TOO_MANY_REQUESTS {
            let retry = retry_after.unwrap_or(5 * 60);
            if let Ok(mut until) = self.rate_limited_until.lock() {
                *until = Some(now + Duration::seconds(retry as i64));
            }
            if let Some(mut snapshot) = self.last_good.lock().ok().and_then(|value| value.clone()) {
                snapshot.usage = usage;
                snapshot.warnings.push(format!(
                    "Claude live usage is rate limited; retrying in about {}.",
                    retry_minutes(retry)
                ));
                snapshot.notices = vec![rate_limit_notice(retry, true)];
                snapshot.refreshed_at = now;
                return Ok(snapshot);
            }
            warnings.push(format!(
                "Claude live usage is rate limited; retrying in about {}.",
                retry_minutes(retry)
            ));
            return Ok(ProviderSnapshot {
                provider_id: self.provider_id().into(),
                plan: plan_name(credential),
                quotas: Vec::new(),
                value_metrics: Vec::new(),
                status_metrics: Vec::new(),
                notices: vec![rate_limit_notice(retry, false)],
                usage,
                warnings,
                refreshed_at: now,
            });
        }
        let mut mapped = map_usage(status, &body, &credential.oauth)?;
        mapped.value_metrics.extend(
            self.reset_grants(token, config, &user_agent, now)
                .map(|grants| grants.metric(now)),
        );
        Ok(self.build_snapshot(mapped, usage, warnings, now))
    }

    /// The account's reset grants, read at most once per [`RESET_GRANTS_INTERVAL`]. A failed read
    /// keeps the last answer and never fails the refresh.
    fn reset_grants(
        &self,
        token: &str,
        config: &auth::ClaudeOAuthConfig,
        user_agent: &str,
        now: chrono::DateTime<Utc>,
    ) -> Option<ResetGrantStatus> {
        {
            let cache = self.reset_grants.lock().ok()?;
            if cache
                .asked_at
                .is_some_and(|asked_at| now < asked_at + RESET_GRANTS_INTERVAL)
            {
                return cache.status.clone();
            }
        }
        let answer = self.client.fetch_reset_grants(token, config, user_agent);
        let mut cache = self.reset_grants.lock().ok()?;
        match answer {
            Ok((status, body)) if status.is_success() => {
                cache.status = ResetGrantStatus::parse(body.get("cedar_ember"));
                cache.asked_at = Some(now);
            }
            Ok((status, _)) => {
                crate::app_warn!(
                    "provider:claude",
                    "reset grants request returned HTTP {}; retrying in an hour",
                    status.as_u16()
                );
                cache.asked_at = Some(now);
            }
            // Before the first answer, a read that cannot connect stays due for the next refresh.
            Err(_) if cache.status.is_none() => {}
            Err(_) => cache.asked_at = Some(now),
        }
        cache.status.clone()
    }

    fn build_snapshot(
        &self,
        mapped: mapper::ClaudeMappedUsage,
        usage: crate::models::UsageHistory,
        warnings: Vec<String>,
        now: chrono::DateTime<Utc>,
    ) -> ProviderSnapshot {
        let snapshot = ProviderSnapshot {
            provider_id: self.provider_id().into(),
            plan: mapped.plan,
            quotas: mapped.quotas,
            value_metrics: mapped.value_metrics,
            status_metrics: Vec::new(),
            notices: Vec::new(),
            usage,
            warnings,
            refreshed_at: now,
        };
        if let Ok(mut last) = self.last_good.lock() {
            *last = Some(snapshot.clone());
        }
        if let Ok(mut until) = self.rate_limited_until.lock() {
            *until = None;
        }
        snapshot
    }

    fn claim_reset(
        &self,
        config: &auth::ClaudeOAuthConfig,
        grant_id: Option<&str>,
        request_id: &str,
    ) -> ResetClaimOutcome {
        let Some(grant_id) = grant_id else {
            crate::app_warn!("provider:claude", "reset claim names no grant");
            return ResetClaimOutcome::Failed;
        };
        if !resets::is_valid_request_id(request_id)
            || self.ensure_account_identity_current().is_err()
        {
            return ResetClaimOutcome::Failed;
        }
        let now = Utc::now();
        let user_agent =
            client::user_agent(accounts::installed_cli_version(&self.credential_scope).as_deref());
        let candidates = load_candidates(&self.credential_scope);
        for credential in candidates
            .iter()
            .filter(|credential| credential.has_profile_scope())
        {
            let Some(token) = credential.access_token() else {
                continue;
            };
            self.activate_live_usage_cache(credential.fingerprint());
            let Some(grants) = self.reset_grants(token, config, &user_agent, now) else {
                crate::app_warn!("provider:claude", "reset claim has no reset grants answer");
                return ResetClaimOutcome::Failed;
            };
            let Some(grant) = grants.grant_for_id(grant_id, now) else {
                self.forget_cached_reset_grants(now);
                return ResetClaimOutcome::NoCredit;
            };
            if !resets::is_valid_grant_id(&grant.id) {
                crate::app_error!(
                    "provider:claude",
                    "reset claim refused a malformed grant id"
                );
                return ResetClaimOutcome::Failed;
            }
            let profile = match self.client.fetch_profile(token, config, &user_agent) {
                Ok((StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN, _)) => continue,
                Ok((status, body)) if status.is_success() => body,
                Ok((status, _)) => {
                    crate::app_warn!(
                        "provider:claude",
                        "reset claim profile request returned HTTP {}",
                        status.as_u16()
                    );
                    return ResetClaimOutcome::Failed;
                }
                Err(_) => return ResetClaimOutcome::Failed,
            };
            let Some(organization) = resets::organization_uuid(&profile) else {
                crate::app_warn!("provider:claude", "reset claim profile has no organization");
                return ResetClaimOutcome::Failed;
            };
            let (status, body) = match self.client.claim_reset(
                token,
                config,
                &user_agent,
                organization,
                &grant.id,
                request_id,
            ) {
                Ok((StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN, _)) => continue,
                Ok(answer) => answer,
                Err(_) => return ResetClaimOutcome::Failed,
            };
            let outcome = resets::outcome_from_claim(status, &body);
            if outcome == ResetClaimOutcome::Failed {
                crate::app_warn!(
                    "provider:claude",
                    "reset claim was not applied (HTTP {}, result {})",
                    status.as_u16(),
                    body.get("result")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("none")
                );
            } else {
                crate::app_info!("provider:claude", "reset claim answered {outcome:?}");
            }
            match outcome {
                ResetClaimOutcome::Success => {
                    if let Some(status) = self
                        .reset_grants
                        .lock()
                        .ok()
                        .as_mut()
                        .and_then(|cache| cache.status.as_mut())
                    {
                        status.record_claim(&grant.id, resets::claimed_resets_left(&body));
                    }
                }
                ResetClaimOutcome::NoCredit | ResetClaimOutcome::NotNextGrant => {
                    self.forget_cached_reset_grants(now)
                }
                // Whether the reset was spent is unknown, so the refresh behind the claim reads
                // the grants again even though they were read for this claim.
                ResetClaimOutcome::ResetUnconfirmed | ResetClaimOutcome::StampIndeterminate => {
                    if let Ok(mut cache) = self.reset_grants.lock() {
                        cache.asked_at = None;
                    }
                }
                ResetClaimOutcome::NothingToReset
                | ResetClaimOutcome::Cooldown
                | ResetClaimOutcome::Paused
                | ResetClaimOutcome::Failed => {}
            }
            return outcome;
        }
        crate::app_warn!("provider:claude", "reset claim has no usable credentials");
        ResetClaimOutcome::Failed
    }

    /// Makes the next refresh read the reset grants again when the list a claim relied on came from
    /// an earlier read. A list read for this claim is as fresh as another read would be.
    fn forget_cached_reset_grants(&self, now: chrono::DateTime<Utc>) {
        if let Ok(mut cache) = self.reset_grants.lock() {
            if cache.asked_at.is_some_and(|asked_at| asked_at < now) {
                cache.asked_at = None;
            }
        }
    }

    fn activate_live_usage_cache(&self, fingerprint: [u8; 32]) {
        let changed = self
            .cached_credential_fingerprint
            .lock()
            .map(|mut active| {
                if active.as_ref() == Some(&fingerprint) {
                    false
                } else {
                    *active = Some(fingerprint);
                    true
                }
            })
            .unwrap_or(true);
        if !changed {
            return;
        }
        if let Ok(mut last) = self.last_good.lock() {
            *last = None;
        }
        if let Ok(mut until) = self.rate_limited_until.lock() {
            *until = None;
        }
        if let Ok(mut grants) = self.reset_grants.lock() {
            *grants = ResetGrantsCache::default();
        }
    }
}

fn rate_limit_notice(retry_seconds: u64, showing_stale_limits: bool) -> ProviderNotice {
    let retry = if retry_seconds == 0 {
        "Ready to retry".to_owned()
    } else {
        format!("Retrying in about {}", retry_minutes(retry_seconds))
    };
    ProviderNotice {
        id: "rateLimited".into(),
        title: "Live usage paused".into(),
        message: if showing_stale_limits {
            format!("Showing the last successful limits · {retry}")
        } else {
            retry
        },
        tone: ProviderNoticeTone::Warning,
    }
}

fn retry_minutes(retry_seconds: u64) -> String {
    let minutes = retry_seconds.div_ceil(60);
    format!(
        "{minutes} {}",
        if minutes == 1 { "minute" } else { "minutes" }
    )
}

fn plan_name(credential: &ClaudeCredential) -> Option<String> {
    credential.oauth.subscription_type.as_ref().map(|value| {
        let mut chars = value.chars();
        chars
            .next()
            .map(|first| first.to_uppercase().collect::<String>() + chars.as_str())
            .unwrap_or_default()
    })
}

impl crate::providers::UsageProvider for ClaudeProvider {
    fn definition(&self) -> ProviderDefinition {
        self.definition.clone()
    }

    fn has_local_credentials(&self) -> bool {
        auth::has_local_credentials(&self.credential_scope)
    }

    fn cache_identity(&self) -> crate::providers::CacheIdentity<'_> {
        self.account_identity
            .as_deref()
            .map(crate::providers::CacheIdentity::Resolved)
            .unwrap_or(crate::providers::CacheIdentity::Unresolved)
    }

    fn supports_account_names(&self) -> bool {
        true
    }

    fn account_identity(&self) -> Option<&str> {
        self.account_identity.as_deref()
    }

    fn claim_reset_credit(
        &self,
        _expires_at: chrono::DateTime<Utc>,
        grant_id: Option<&str>,
        redeem_request_id: &str,
    ) -> Option<ResetClaimOutcome> {
        let outcome = match oauth_config() {
            Ok(config) => {
                self.claim_reset(&config, grant_id.map(str::trim), redeem_request_id.trim())
            }
            Err(_) => ResetClaimOutcome::Failed,
        };
        Some(outcome)
    }

    fn refresh(&self) -> Result<ProviderSnapshot, crate::providers::ProviderError> {
        self.refresh_inner().map_err(|error| {
            use crate::models::ProviderErrorKind as Kind;

            let kind = match error {
                ClaudeError::NotLoggedIn
                | ClaudeError::DesktopAppOnly
                | ClaudeError::TokenExpired
                | ClaudeError::CredentialsChanged
                | ClaudeError::AccountChanged => Kind::Authentication,
                ClaudeError::InvalidOAuthUrl | ClaudeError::InvalidResponse => {
                    Kind::InvalidResponse
                }
                ClaudeError::RequestFailed(429) => Kind::RateLimited,
                ClaudeError::RequestFailed(_) | ClaudeError::ConnectionFailed => Kind::Network,
                ClaudeError::LocalUsage => Kind::LocalData,
                ClaudeError::AccountStore(_) => Kind::Internal,
            };
            crate::providers::ProviderError::from_display(kind, error)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        io::{Read, Write},
        net::TcpListener,
        sync::{mpsc, Arc},
        thread,
        time::Duration as StdDuration,
    };

    use chrono::{Duration, Utc};
    use tempfile::tempdir;

    use crate::{
        models::{ProviderNoticeTone, ProviderSnapshot, UsageHistory},
        pricing::PricingStore,
        storage::Storage,
    };

    use super::{
        accounts::{self, ClaudeAccount, ClaudeAccountDiscovery},
        auth::load_candidates,
        auth::{ClaudeCredentialScope, ClaudeOAuthConfig},
        client::ClaudeClient,
        definition, definition_for, rate_limit_notice, runtime_configs, ClaudeError,
        ClaudeProvider, ClaudeRuntimeConfig, ResetClaimOutcome, ResetGrantStatus, ResetGrantsCache,
    };

    fn credential_json(access: &str, refresh: &str, plan: &str) -> String {
        format!(
            r#"{{"claudeAiOauth":{{"accessToken":"{access}","refreshToken":"{refresh}","expiresAt":4102444800000,"subscriptionType":"{plan}","scopes":["user:profile"]}}}}"#
        )
    }

    fn write_http_response(stream: &mut impl Write, utilization: u8) {
        let body = format!(
            r#"{{"five_hour":{{"utilization":{utilization},"resets_at":"2099-01-01T00:00:00Z"}}}}"#
        );
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    }

    #[test]
    fn account_definition_has_isolated_provider_and_metric_ids() {
        let definition = definition_for("claude@1234abcd", "Claude — Work", false);

        assert_eq!(definition.id, "claude@1234abcd");
        assert_eq!(definition.display_name, "Claude — Work");
        assert!(!definition.fallback_enabled);
        assert!(definition
            .metrics
            .iter()
            .all(|metric| metric.id.starts_with("claude@1234abcd.")));
        assert!(definition
            .metrics
            .iter()
            .all(|metric| !metric.default_pinned));
    }

    #[test]
    fn bare_account_in_a_config_dir_replaces_the_empty_default_placeholder() {
        let configs = runtime_configs(ClaudeAccountDiscovery {
            default_account: None,
            accounts: vec![ClaudeAccount {
                id: "claude".into(),
                display_name: "Claude".into(),
                label: Some("Personal".into()),
                identity: "identity-a".into(),
                credential_scope: ClaudeCredentialScope::ConfigDir {
                    path: "account-a".into(),
                    keychain_literal: "account-a".into(),
                },
                log_roots: vec!["account-a".into()],
            }],
        });

        assert_eq!(configs.len(), 1);
        assert_eq!(configs[0].definition.id, "claude");
        assert!(matches!(
            &configs[0].credential_scope,
            ClaudeCredentialScope::ConfigDir { .. }
        ));
        assert!(!configs[0].include_standard_logs);
        assert!(!configs[0].include_pi);
    }

    #[test]
    fn swapped_accounts_keep_their_ids_while_sources_change() {
        let configs = runtime_configs(ClaudeAccountDiscovery {
            default_account: Some(ClaudeAccount {
                id: "claude@1234abcd".into(),
                display_name: "Claude — Work".into(),
                label: Some("Work".into()),
                identity: "identity-b".into(),
                credential_scope: ClaudeCredentialScope::Standard,
                log_roots: Vec::new(),
            }),
            accounts: vec![ClaudeAccount {
                id: "claude".into(),
                display_name: "Claude".into(),
                label: Some("Personal".into()),
                identity: "identity-a".into(),
                credential_scope: ClaudeCredentialScope::ConfigDir {
                    path: "account-a".into(),
                    keychain_literal: "account-a".into(),
                },
                log_roots: vec!["account-a".into()],
            }],
        });

        assert_eq!(
            configs
                .iter()
                .map(|config| config.definition.id.as_str())
                .collect::<Vec<_>>(),
            ["claude@1234abcd", "claude"]
        );
        assert!(matches!(
            &configs[0].credential_scope,
            ClaudeCredentialScope::Standard
        ));
        assert!(matches!(
            &configs[1].credential_scope,
            ClaudeCredentialScope::ConfigDir { .. }
        ));
    }

    #[test]
    fn rate_limit_notice_distinguishes_empty_and_stale_live_usage() {
        let empty = rate_limit_notice(301, false);
        assert_eq!(empty.title, "Live usage paused");
        assert_eq!(empty.message, "Retrying in about 6 minutes");
        assert_eq!(empty.tone, ProviderNoticeTone::Warning);

        let stale = rate_limit_notice(60, true);
        assert_eq!(
            stale.message,
            "Showing the last successful limits · Retrying in about 1 minute"
        );
    }

    #[test]
    fn account_change_clears_live_usage_and_rate_limit_cache() {
        let directory = tempdir().unwrap();
        let storage = Arc::new(Storage::open(&directory.path().join("openquota.db")).unwrap());
        let pricing = Arc::new(
            PricingStore::new_without_refresh_for_test(directory.path().join("pricing")).unwrap(),
        );
        let provider = ClaudeProvider::new(storage, pricing).unwrap();
        let snapshot = ProviderSnapshot {
            provider_id: "claude".into(),
            plan: None,
            quotas: Vec::new(),
            value_metrics: Vec::new(),
            status_metrics: Vec::new(),
            notices: Vec::new(),
            usage: UsageHistory::default(),
            warnings: Vec::new(),
            refreshed_at: Utc::now(),
        };

        provider.activate_live_usage_cache([1; 32]);
        *provider.last_good.lock().unwrap() = Some(snapshot);
        *provider.rate_limited_until.lock().unwrap() = Some(Utc::now() + Duration::minutes(5));
        provider.activate_live_usage_cache([1; 32]);
        assert!(provider.last_good.lock().unwrap().is_some());
        assert!(provider.rate_limited_until.lock().unwrap().is_some());

        provider.activate_live_usage_cache([2; 32]);
        assert!(provider.last_good.lock().unwrap().is_none());
        assert!(provider.rate_limited_until.lock().unwrap().is_none());
    }

    #[test]
    fn login_changed_during_usage_request_is_not_published_under_the_old_card() {
        check_cli_login_during_refresh(CliLogin::SwitchedAccount);
    }

    #[test]
    fn rejected_token_retries_with_renewed_credentials_for_the_same_account() {
        check_cli_login_during_refresh(CliLogin::Renewed);
    }

    #[test]
    fn rejected_token_without_cli_renewal_reports_expired_login() {
        check_cli_login_during_refresh(CliLogin::Unchanged);
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CliLogin {
        Unchanged,
        Renewed,
        SwitchedAccount,
    }

    fn check_cli_login_during_refresh(login: CliLogin) {
        let directory = tempdir().unwrap();
        let account_root = directory.path().join("account");
        fs::create_dir_all(&account_root).unwrap();
        let credential_path = account_root.join(".credentials.json");
        let identity_path = account_root.join(".claude.json");
        let original = credential_json("old-token", "refresh-a", "pro");
        fs::write(&credential_path, &original).unwrap();
        fs::write(
            &identity_path,
            r#"{"oauthAccount":{"accountUuid":"account-a"}}"#,
        )
        .unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (first_request_tx, first_request_rx) = mpsc::sync_channel(0);
        let (first_response_tx, first_response_rx) = mpsc::sync_channel(0);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut bytes = [0_u8; 4096];
            let length = stream.read(&mut bytes).unwrap();
            let request = String::from_utf8_lossy(&bytes[..length]);
            let authorization = request
                .lines()
                .find(|line| line.to_ascii_lowercase().starts_with("authorization:"))
                .and_then(|line| line.split_once(':'))
                .map(|(_, value)| value.trim().to_owned())
                .unwrap();
            first_request_tx.send(()).unwrap();
            first_response_rx.recv().unwrap();
            if login == CliLogin::SwitchedAccount {
                write_http_response(&mut stream, 25);
            } else {
                write!(
                    stream,
                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            }
            if login == CliLogin::Renewed {
                drop(stream);
                let (mut stream, _) = listener.accept().unwrap();
                let length = stream.read(&mut bytes).unwrap();
                let request = String::from_utf8_lossy(&bytes[..length]).to_ascii_lowercase();
                assert!(request.starts_with("get /api/oauth/usage "));
                assert!(request.contains("authorization: bearer new-token\r\n"));
                write_http_response(&mut stream, 42);
            }
            authorization
        });

        let storage = Arc::new(Storage::open(&directory.path().join("openquota.db")).unwrap());
        let pricing = Arc::new(
            PricingStore::new_without_refresh_for_test(directory.path().join("pricing")).unwrap(),
        );
        let credential_scope = ClaudeCredentialScope::ConfigDir {
            path: account_root.clone(),
            keychain_literal: account_root.to_string_lossy().into_owned(),
        };
        let provider = Arc::new(ClaudeProvider::new_scoped(
            ClaudeRuntimeConfig {
                definition: definition(),
                account_identity: accounts::identity_for_scope(&credential_scope),
                credential_scope,
                log_roots: vec![account_root],
                include_standard_logs: false,
                include_pi: false,
            },
            storage,
            pricing,
            ClaudeClient::new().unwrap(),
        ));
        let config = ClaudeOAuthConfig::new(&base);
        let refresh = thread::spawn(move || provider.refresh_inner_with_config(&config));

        first_request_rx
            .recv_timeout(StdDuration::from_secs(2))
            .unwrap();
        let expected_credentials = if login == CliLogin::Unchanged {
            original
        } else {
            let replacement = credential_json("new-token", "refresh-b", "max");
            fs::write(&credential_path, &replacement).unwrap();
            replacement
        };
        if login == CliLogin::SwitchedAccount {
            fs::write(
                &identity_path,
                r#"{"oauthAccount":{"accountUuid":"account-b"}}"#,
            )
            .unwrap();
        }
        first_response_tx.send(()).unwrap();

        let result = refresh.join().unwrap();
        match login {
            CliLogin::Unchanged => assert!(matches!(result, Err(ClaudeError::TokenExpired))),
            CliLogin::Renewed => assert_eq!(result.unwrap().quotas[0].used_percent, 42.0),
            CliLogin::SwitchedAccount => {
                assert!(matches!(result, Err(ClaudeError::AccountChanged)))
            }
        }
        assert_eq!(server.join().unwrap(), "Bearer old-token");
        assert_eq!(
            fs::read_to_string(credential_path).unwrap(),
            expected_credentials
        );
    }

    /// Serves one canned JSON body per connection, in order, and returns each request's head.
    fn serve_json(bodies: Vec<String>) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            bodies
                .into_iter()
                .map(|body| {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut bytes = [0_u8; 4096];
                    let length = stream.read(&mut bytes).unwrap();
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                    String::from_utf8_lossy(&bytes[..length]).to_ascii_lowercase()
                })
                .collect()
        });
        (base, server)
    }

    fn scoped_provider(directory: &std::path::Path) -> ClaudeProvider {
        let account_root = directory.join("account");
        fs::create_dir_all(&account_root).unwrap();
        fs::write(
            account_root.join(".credentials.json"),
            credential_json("token", "refresh", "pro"),
        )
        .unwrap();
        fs::write(
            account_root.join(".claude.json"),
            r#"{"oauthAccount":{"accountUuid":"account-a","organizationUuid":"org-a"},"lastReleaseNotesSeen":"9.9.9"}"#,
        )
        .unwrap();
        let credential_scope = ClaudeCredentialScope::ConfigDir {
            path: account_root.clone(),
            keychain_literal: account_root.to_string_lossy().into_owned(),
        };
        ClaudeProvider::new_scoped(
            ClaudeRuntimeConfig {
                definition: definition(),
                account_identity: accounts::identity_for_scope(&credential_scope),
                credential_scope,
                log_roots: vec![account_root],
                include_standard_logs: false,
                include_pi: false,
            },
            Arc::new(Storage::open(&directory.join("openquota.db")).unwrap()),
            Arc::new(
                PricingStore::new_without_refresh_for_test(directory.join("pricing")).unwrap(),
            ),
            ClaudeClient::new().unwrap(),
        )
    }

    #[test]
    fn reset_grants_are_read_with_the_cli_agent_at_most_once_an_hour() {
        let directory = tempdir().unwrap();
        let provider = scoped_provider(directory.path());
        let usage = r#"{"five_hour":{"utilization":5,"resets_at":"2099-01-01T00:00:00Z"}}"#;
        let grants = r#"{"cedar_ember":{"eligible":true,"grants":[{"id":"full-reset","resets_left":1,"ends_at":"2099-02-01T00:00:00Z"}]}}"#;
        let (base, server) = serve_json(vec![usage.into(), grants.into(), usage.into()]);
        let config = ClaudeOAuthConfig::new(&base);

        let first = provider.refresh_inner_with_config(&config).unwrap();
        let second = provider.refresh_inner_with_config(&config).unwrap();

        for snapshot in [&first, &second] {
            let resets = snapshot
                .value_metrics
                .iter()
                .find(|metric| metric.id == "rateLimitResets")
                .unwrap();
            assert_eq!(resets.values[0].number, 1.0);
            assert_eq!(
                resets.expiries_at[0].to_rfc3339(),
                "2099-02-01T00:00:00+00:00"
            );
        }
        let requests = server.join().unwrap();
        let targets = requests
            .iter()
            .map(|request| request.split_whitespace().nth(1).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            targets,
            [
                "/api/oauth/usage",
                "/api/oauth/usage?cedar_ember=1&skip_spend=1",
                "/api/oauth/usage"
            ]
        );
        assert!(requests
            .iter()
            .all(|request| request.contains("user-agent: claude-cli/9.9.9 (external, cli)\r\n")));
    }
    #[test]
    fn a_claim_spends_the_listed_grant_for_the_profile_organization() {
        let directory = tempdir().unwrap();
        let provider = scoped_provider(directory.path());
        let grants = r#"{"cedar_ember":{"eligible":true,"grants":[{"id":"full-reset-2611","resets_left":1,"ends_at":"2099-02-01T00:00:00Z"}]}}"#;
        let profile = r#"{"account":{"uuid":"a"},"organization":{"uuid":"0a1b2c3d-4e5f-6071-8293-a4b5c6d7e8f9"}}"#;
        let claimed = r#"{"result":"reset","resets_left":0}"#;
        let (base, server) = serve_json(vec![grants.into(), profile.into(), claimed.into()]);
        let outcome = provider.claim_reset(
            &ClaudeOAuthConfig::new(&base),
            Some("full-reset-2611"),
            "request-1",
        );

        assert_eq!(outcome, ResetClaimOutcome::Success);
        let requests = server.join().unwrap();
        assert!(requests[0].starts_with("get /api/oauth/usage?cedar_ember=1&skip_spend=1 "));
        assert!(requests[1].starts_with("get /api/oauth/profile "));
        assert!(requests[2].starts_with(
            "post /api/organizations/0a1b2c3d-4e5f-6071-8293-a4b5c6d7e8f9/reset_rate_limits "
        ));
        assert!(requests[2].ends_with(
            r#"{"grant_id":"full-reset-2611","program":"cedar_ember","request_id":"request-1"}"#
        ));
        let cache = provider.reset_grants.lock().unwrap();
        assert_eq!(cache.status.as_ref().unwrap().grants[0].resets_left, 0);
    }

    #[test]
    fn a_claim_spends_the_chosen_grant_when_two_share_an_expiry() {
        let directory = tempdir().unwrap();
        let provider = scoped_provider(directory.path());
        let grants = r#"{"cedar_ember":{"eligible":true,"grants":[{"id":"first","resets_left":1,"ends_at":"2099-02-01T00:00:00Z"},{"id":"second","resets_left":1,"ends_at":"2099-02-01T00:00:00Z"}]}}"#;
        let profile = r#"{"organization":{"uuid":"0a1b2c3d-4e5f-6071-8293-a4b5c6d7e8f9"}}"#;
        let claimed = r#"{"result":"reset","resets_left":0}"#;
        let (base, server) = serve_json(vec![grants.into(), profile.into(), claimed.into()]);

        let outcome =
            provider.claim_reset(&ClaudeOAuthConfig::new(&base), Some("second"), "request-1");

        assert_eq!(outcome, ResetClaimOutcome::Success);
        let requests = server.join().unwrap();
        assert!(requests[2].ends_with(
            r#"{"grant_id":"second","program":"cedar_ember","request_id":"request-1"}"#
        ));
        let cache = provider.reset_grants.lock().unwrap();
        let status = cache.status.as_ref().unwrap();
        assert_eq!(status.grants[0].resets_left, 1);
        assert_eq!(status.grants[1].resets_left, 0);
    }

    #[test]
    fn an_unconfirmed_claim_reads_the_grants_again_before_a_retry() {
        let directory = tempdir().unwrap();
        let provider = scoped_provider(directory.path());
        let grants = r#"{"cedar_ember":{"eligible":true,"grants":[{"id":"full-reset","resets_left":1,"ends_at":"2099-02-01T00:00:00Z"}]}}"#;
        let profile = r#"{"organization":{"uuid":"0a1b2c3d-4e5f-6071-8293-a4b5c6d7e8f9"}}"#;
        let unconfirmed = r#"{"result":"reset_unconfirmed"}"#;
        let (base, server) = serve_json(vec![grants.into(), profile.into(), unconfirmed.into()]);

        let outcome = provider.claim_reset(
            &ClaudeOAuthConfig::new(&base),
            Some("full-reset"),
            "request-1",
        );

        assert_eq!(outcome, ResetClaimOutcome::ResetUnconfirmed);
        assert_eq!(server.join().unwrap().len(), 3);
        let cache = provider.reset_grants.lock().unwrap();
        // The refresh behind the claim reads the grants again, and the listed reset stays.
        assert_eq!(cache.asked_at, None);
        assert_eq!(cache.status.as_ref().unwrap().grants[0].resets_left, 1);
    }

    #[test]
    fn a_claim_without_a_grant_id_spends_nothing() {
        let directory = tempdir().unwrap();
        let provider = scoped_provider(directory.path());

        // No request is made: the address refuses connections.
        let outcome = provider.claim_reset(
            &ClaudeOAuthConfig::new("http://127.0.0.1:9"),
            None,
            "request-1",
        );

        assert_eq!(outcome, ResetClaimOutcome::Failed);
    }

    #[test]
    fn a_claim_for_an_unlisted_grant_spends_nothing() {
        let directory = tempdir().unwrap();
        let provider = scoped_provider(directory.path());
        let grants = r#"{"cedar_ember":{"eligible":true,"grants":[]}}"#;
        let (base, server) = serve_json(vec![grants.into()]);

        let outcome = provider.claim_reset(
            &ClaudeOAuthConfig::new(&base),
            Some("full-reset"),
            "request-1",
        );

        assert_eq!(outcome, ResetClaimOutcome::NoCredit);
        assert_eq!(server.join().unwrap().len(), 1);
        // The list was read for this claim, so the refresh behind it does not read it again.
        assert!(provider.reset_grants.lock().unwrap().asked_at.is_some());
    }

    #[test]
    fn a_claim_against_an_earlier_grant_list_reads_it_again_on_the_next_refresh() {
        let directory = tempdir().unwrap();
        let provider = scoped_provider(directory.path());
        let credential = load_candidates(&provider.credential_scope).remove(0);
        provider.activate_live_usage_cache(credential.fingerprint());
        *provider.reset_grants.lock().unwrap() = ResetGrantsCache {
            asked_at: Some(Utc::now() - Duration::minutes(10)),
            status: Some(ResetGrantStatus {
                eligible: true,
                grants: Vec::new(),
                next_grant_id: None,
            }),
        };

        // No request is made: the address refuses connections.
        let outcome = provider.claim_reset(
            &ClaudeOAuthConfig::new("http://127.0.0.1:9"),
            Some("full-reset"),
            "request-1",
        );

        assert_eq!(outcome, ResetClaimOutcome::NoCredit);
        assert_eq!(provider.reset_grants.lock().unwrap().asked_at, None);
    }
}
