use serde::Serialize;

/// The result of spending one of a provider's rate limit resets.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ResetClaimOutcome {
    Success,
    NothingToReset,
    NoCredit,
    Failed,
}
