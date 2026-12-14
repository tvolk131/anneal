//! The correctness-neutral verification harness (§1.4, §22).
//!
//! The central invariant: **restoring a snapshot may make a build faster but must
//! never change its semantic output.** This harness is the release-blocker gate that
//! checks it. Given a snapshot-based action whose snapshot was populated by an
//! earlier build, it runs the action two ways and compares the declared outputs:
//!
//! 1. **cold** — a fresh sandbox with no owner state or compiler-cache access;
//! 2. **warm** — the same sandbox with the snapshot restored (an incremental build
//!    on top of the prior state).
//!
//! Both run at the **same** sandbox path, so any output difference is attributable to
//! the snapshot — exactly the thing the invariant forbids. Any divergence is a
//! release blocker, not a warning (§22).

use std::collections::BTreeMap;

use anneal_core::Digest;

use crate::error::ExecError;
use crate::executor::{warm_dir_key, ActionResult, LocalExecutor, Reuse};
use anneal_action::Action;

/// The shared sandbox the verifier (and snapshot priming) run in. Priming and both
/// verification runs use the **same** path so a snapshot's embedded paths match those
/// a fresh build at this path would produce — otherwise reused (unchanged) artifacts
/// would differ from cold ones for path reasons alone.
const VERIFY_SANDBOX: &str = "verify-neutral";

/// The outcome of a correctness-neutrality check: the cold and warm output digests.
#[derive(Debug, Clone)]
pub struct NeutralityReport {
    pub cold: BTreeMap<String, Digest>,
    pub warm: BTreeMap<String, Digest>,
}

impl NeutralityReport {
    /// True iff the snapshot-restored build produced byte-identical outputs to the
    /// cold build.
    pub fn is_neutral(&self) -> bool {
        self.cold == self.warm
    }

    /// Output names whose cold and warm digests differ (or that appear in only one).
    /// Empty iff [`is_neutral`](Self::is_neutral).
    pub fn divergences(&self) -> Vec<String> {
        let mut names: Vec<String> = self.cold.keys().chain(self.warm.keys()).cloned().collect();
        names.sort();
        names.dedup();
        names
            .into_iter()
            .filter(|name| self.cold.get(name) != self.warm.get(name))
            .collect()
    }
}

fn checked(action: &Action, phase: &str, result: ActionResult) -> Result<ActionResult, ExecError> {
    if !result.success() || result.test_exit_code.is_some_and(|code| code != 0) {
        return Err(ExecError::VerificationFailed {
            action: action.name().to_owned(),
            reason: format!(
                "{phase} exited with {}: {}",
                result.test_exit_code.unwrap_or(result.exit_code),
                result.failure_output.as_deref().unwrap_or_default()
            ),
        });
    }
    if result.outputs.is_empty() {
        return Err(ExecError::VerificationFailed {
            action: action.name().to_owned(),
            reason: format!("{phase} produced no outputs to compare"),
        });
    }
    Ok(result)
}

/// Run `action` cold and snapshot-warm in an identical sandbox and compare outputs.
///
/// Owned snapshots must already exist. Required read-only inputs are restored on
/// both runs. The cold run never uses the per-crate compiler cache.
/// Neither run reads or writes the action cache, and neither saves a new snapshot.
pub fn verify_correctness_neutral(
    exec: &LocalExecutor,
    action: &Action,
) -> Result<NeutralityReport, ExecError> {
    if action.state_owner().is_none() {
        return Err(ExecError::VerificationFailed {
            action: action.name().to_owned(),
            reason: "no owned snapshot to verify; compare read-only consumers against a fresh producer run".to_owned(),
        });
    }
    // Same sandbox path for both runs ⇒ embedded paths match ⇒ outputs comparable.
    let cold = exec.run_uncached(
        action,
        VERIFY_SANDBOX,
        /*restore*/ false,
        /*save*/ false,
    )?;
    let cold = checked(action, "cold build", cold)?;
    let warm = exec.run_uncached(
        action,
        VERIFY_SANDBOX,
        /*restore*/ true,
        /*save*/ false,
    )?;
    Ok(NeutralityReport {
        cold: cold.outputs,
        warm: checked(action, "snapshot build", warm)?.outputs,
    })
}

/// Build `action` and **save** its snapshot, in the verifier's sandbox. Call this on
/// an earlier source state to populate the snapshot that
/// [`verify_correctness_neutral`] will restore for the warm run.
pub fn prime_snapshot(exec: &LocalExecutor, action: &Action) -> Result<ActionResult, ExecError> {
    exec.run_uncached(
        action,
        VERIFY_SANDBOX,
        /*restore*/ false,
        /*save*/ true,
    )
}

/// Verify that **warm-sandbox reuse** is correctness-neutral (§5, §1.4) — distinct from
/// [`verify_correctness_neutral`], which checks the CAS-restore path. Here the warm path
/// (keep `target/` in place + in-place sync of only the changed inputs) is the mechanism
/// under test.
///
/// `baseline` and `edited` are the same action at two source states (so they share a
/// snapshot key — e.g. a cargo build action before/after an edit). The check:
///
/// 1. cold-populate the warm dir at `baseline`;
/// 2. **warm** — reuse it and sync `baseline → edited` in place (the incremental build);
/// 3. **cold** — wipe the same warm dir and clean-build `edited`.
///
/// Both (2) and (3) build `edited` at the *same* per-key warm path, so any output
/// difference is attributable to the sync — exactly the mtime-hazard backstop. Neither
/// touches the action cache. Any divergence is a release blocker (§22).
pub fn verify_warm_neutral(
    exec: &LocalExecutor,
    baseline: &Action,
    edited: &Action,
) -> Result<NeutralityReport, ExecError> {
    if baseline.state_owner().is_none()
        || edited.state_owner().is_none()
        || warm_dir_key(baseline) != warm_dir_key(edited)
    {
        return Err(ExecError::VerificationFailed {
            action: edited.name().to_owned(),
            reason: "baseline and edited actions must share a warm directory".to_owned(),
        });
    }
    let prime = exec.run_warm_for_verification(baseline, Reuse::CompilerOnly)?;
    checked(baseline, "baseline build", prime)?;
    let warm = exec.run_warm_for_verification(edited, Reuse::Required)?;
    let warm = checked(edited, "warm build", warm)?;
    let cold = exec.run_warm_uncached(edited, true)?;
    Ok(NeutralityReport {
        cold: checked(edited, "cold build", cold)?.outputs,
        warm: warm.outputs,
    })
}
