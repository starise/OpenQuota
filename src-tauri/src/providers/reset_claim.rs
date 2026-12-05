use serde::Serialize;

/// The result of spending one of a provider's rate limit resets.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum ResetClaimOutcome {
    Success,
    NothingToReset,
    NoCredit,
    /// The provider wants another reset used first; nothing was spent.
    NotNextGrant,
    /// Resets are cooling down after a recent one; nothing was spent.
    Cooldown,
    /// The reset is paused for now; nothing was spent.
    Paused,
    /// The provider took the claim but has not confirmed the reset yet.
    ResetUnconfirmed,
    /// The provider could not tell whether the claim was recorded.
    StampIndeterminate,
    Failed,
}
