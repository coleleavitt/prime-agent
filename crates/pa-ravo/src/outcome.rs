//! The structured line each refinement's final decision logs (TS
//! `logRefinementOutcome`), with the TS record's field names and shapes:
//! `refinement.committed` (`proposalId`, `addressed` as an array,
//! `deepScore`, `missed`, `reason`, `scope`), `refinement.applied_unmeasured`
//! (`proposalId`, `deepScore`, `reason`, `scope`), and `refinement.rejected`
//! (`proposalId`, `decision`, `deepScore`, `missed`, `claimed`, `reason`,
//! `scope`, and `cause` for a `reject_*` decision). The array rides a
//! `<key>.json` field (`pa-trace`'s JSON-valued field convention).

/// Where the outcome lines go (TS `REFINEMENT_LOG_COMPONENT`).
pub const REFINEMENT_LOG_TARGET: &str = "pa_ravo::refinement";

/// One refinement's final decision.
pub(crate) struct RefinementOutcome<'a> {
    pub proposal_id: &'a str,
    /// `commit`, `commit_unmeasured`, `partial`, `reject_*`.
    pub decision: &'a str,
    /// The fingerprints the commit is credited with addressing.
    pub addressed: &'a [String],
    pub deep_score: u64,
    pub missed: usize,
    pub claimed: usize,
    pub reason: &'a str,
    pub scope: &'a str,
    pub cause: Option<&'a str>,
}

/// Log `outcome` as TS did.
pub(crate) fn log_refinement_outcome(outcome: &RefinementOutcome<'_>) {
    let RefinementOutcome {
        proposal_id,
        decision,
        addressed,
        deep_score,
        missed,
        claimed,
        reason,
        scope,
        cause,
    } = *outcome;
    if decision == "commit" && !addressed.is_empty() {
        let addressed = serde_json::to_string(addressed).unwrap_or_else(|_| "[]".to_string());
        tracing::info!(
            target: REFINEMENT_LOG_TARGET,
            proposalId = proposal_id,
            addressed.json = addressed.as_str(),
            deepScore = deep_score,
            missed = missed,
            reason = reason,
            scope = scope,
            "refinement.committed"
        );
        return;
    }
    if matches!(decision, "commit" | "commit_unmeasured" | "rollback") {
        tracing::info!(
            target: REFINEMENT_LOG_TARGET,
            proposalId = proposal_id,
            deepScore = deep_score,
            reason = reason,
            scope = scope,
            "refinement.applied_unmeasured"
        );
        return;
    }
    let cause = cause.filter(|_| decision.starts_with("reject_"));
    tracing::info!(
        target: REFINEMENT_LOG_TARGET,
        proposalId = proposal_id,
        decision = decision,
        deepScore = deep_score,
        missed = missed,
        claimed = claimed,
        reason = reason,
        scope = scope,
        cause = cause,
        "refinement.rejected"
    );
}
