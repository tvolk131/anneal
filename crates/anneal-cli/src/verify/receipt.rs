//! Portable JSON verification receipts (`verify --receipt PATH`) and
//! fail-closed baseline receipt loading (`verify --baseline-receipt PATH`).
//!
//! Receipts carry structured verdicts, execution metadata, provenance
//! summaries, working-tree freshness, static audit/coverage gaps, and bounded
//! test case identities. They never include raw tool output, commands,
//! environment values, credentials, or local absolute paths.
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anneal_action::{Action, ExecutionMode};
use anneal_core::{Configuration, DigestHasher};
use anneal_exec::ActionResult;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::audit::{Blocker, GapSnapshot};
use crate::cases::{CaseIdentities, Counts};
use crate::config::ExecOptions;
use crate::journal::{action_signature, ActionEvidence, BaselineRef, Recorded};
use crate::pipeline::{is_test_action, RowCode};

use super::{Scope, Step};

pub(super) const RECEIPT_VERSION: u32 = 1;
pub(super) const RECEIPT_KIND: &str = "verification_receipt";
const GAP_KIND: &str = "declared_static_paths";
const MAX_RECEIPT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_RECEIPT_WARNINGS: usize = 64;

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Receipt {
    pub version: u32,
    pub kind: String,
    pub anneal_version: String,
    pub recorded_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<u64>,
    pub verdict: Verdict,
    pub execution: ExecutionMetadata,
    pub freshness: FreshnessInfo,
    pub scope: ReceiptScope,
    pub summary: ReceiptSummary,
    pub actions: Vec<ReceiptAction>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub native_checks: Vec<crate::native_checks::Outcome>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub generated_issues: Vec<crate::materialize::verification::Issue>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unverified_baseline_failures: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gaps: Option<ReceiptGaps>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_gaps: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub blockers: Vec<Blocker>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<ReceiptWarning>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Verdict {
    pub ok: bool,
    pub complete: bool,
    pub managed_ok: bool,
    pub policy: String,
    pub mode: String,
    pub selection: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compared_to: Option<ComparisonRef>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ComparisonRef {
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<u64>,
    pub inputs: String,
    pub recorded_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExecutionMetadata {
    pub configuration: String,
    #[serde(default = "standard_policy")]
    pub execution_policy: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_admission: Option<String>,
    pub inputs: String,
    pub platform: String,
    pub exec_mode: String,
    pub opt_level: String,
    pub lto: String,
    pub debug_info: String,
    pub sanitizer: String,
    pub coverage: String,
    pub host_toolchains: bool,
    pub require_enforced: bool,
    pub auto_cone: bool,
    pub verify_macro_inputs: bool,
    pub remote_cache_configured: bool,
    pub remote_cache_read_only: bool,
    pub trust_summary: TrustSummary,
}

fn standard_policy() -> String {
    "standard".to_owned()
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TrustSummary {
    pub enforcement_grades: Vec<String>,
    pub cache_tiers: Vec<String>,
    pub isolation_modes: Vec<String>,
    pub any_host_toolchain: bool,
    pub any_network: bool,
    pub any_warm_state: bool,
    pub native_checks_executed: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FreshnessInfo {
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_dirty: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReceiptScope {
    pub targets: Vec<String>,
    pub steps: Vec<Step>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub required: Vec<Step>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deferred: Vec<Step>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsupported: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub empty_steps: Vec<Step>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_groups: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unowned: Vec<String>,
    pub workspace_wide: bool,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub minimum_cases: BTreeMap<String, u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReceiptSummary {
    pub actions: usize,
    pub executed: usize,
    pub local_hits: usize,
    pub remote_hits: usize,
    pub skipped: usize,
    pub failed: usize,
    pub blocked: usize,
    pub zero_case_actions: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReceiptAction {
    pub action: String,
    pub code: String,
    pub cache: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_exit: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comparison: Option<String>,
    pub is_test: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cases: Option<Counts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identities: Option<CaseIdentities>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identities_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<ReceiptTrust>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReceiptTrust {
    pub exec_mode: String,
    pub isolation: String,
    pub host_toolchain: bool,
    pub network: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ReceiptProvenance>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReceiptProvenance {
    pub platform: String,
    pub grade: String,
    pub tier: String,
    pub warm_state: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReceiptGaps {
    pub kind: String,
    #[serde(flatten)]
    pub snapshot: GapSnapshot,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ReceiptWarning {
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cases: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

pub(super) fn validate_output_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("receipt path must not be empty".into());
    }
    let last = path.components().next_back();
    if !matches!(last, Some(Component::Normal(_))) || path.file_name().is_none() {
        return Err(format!(
            "receipt path must name a file, got {}",
            path.display()
        ));
    }
    match fs::symlink_metadata(path) {
        Ok(_) => {
            return Err(format!(
                "receipt path already exists (refusing to overwrite): {}",
                path.display()
            ));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(format!("checking receipt path {}: {e}", path.display()));
        }
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        match fs::metadata(parent) {
            Ok(meta) if !meta.is_dir() => {
                return Err(format!(
                    "receipt parent is not a directory: {}",
                    parent.display()
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!("checking receipt parent {}: {e}", parent.display()));
            }
        }
    }
    Ok(())
}

/// Write the receipt atomically to a new file without clobbering existing files
/// or following a symlink at the destination path.
pub(super) fn write(path: &Path, receipt: &Receipt) -> Result<(), String> {
    validate_output_path(path)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| format!("creating receipt directory {}: {e}", parent.display()))?;
    let mut bytes = serde_json::to_vec_pretty(receipt)
        .map_err(|e| format!("serializing verification receipt: {e}"))?;
    bytes.push(b'\n');
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .map_err(|e| format!("creating temporary receipt in {}: {e}", parent.display()))?;
    tmp.write_all(&bytes)
        .and_then(|()| tmp.flush())
        .map_err(|e| format!("writing verification receipt {}: {e}", path.display()))?;
    tmp.persist_noclobber(path).map_err(|e| {
        format!(
            "writing verification receipt {} (refusing to overwrite): {}",
            path.display(),
            e.error
        )
    })?;
    Ok(())
}

/// Load and strictly validate a portable baseline receipt. Fails closed on
/// missing, non-regular, oversized, malformed, partial, or mismatched receipts.
pub(super) fn load_baseline(
    path: &Path,
    expected_configuration: &str,
    require_gaps: bool,
) -> Result<BaselineRef, String> {
    let meta = fs::metadata(path)
        .map_err(|e| format!("reading baseline receipt {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "baseline receipt must be a regular file: {}",
            path.display()
        ));
    }
    if meta.len() > MAX_RECEIPT_BYTES {
        return Err(format!(
            "baseline receipt exceeds {MAX_RECEIPT_BYTES} byte limit: {}",
            path.display()
        ));
    }
    let file = fs::File::open(path)
        .map_err(|e| format!("opening baseline receipt {}: {e}", path.display()))?;
    let mut buf = Vec::new();
    file.take(MAX_RECEIPT_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("reading baseline receipt {}: {e}", path.display()))?;
    if buf.len() as u64 > MAX_RECEIPT_BYTES {
        return Err(format!(
            "baseline receipt exceeds {MAX_RECEIPT_BYTES} byte limit: {}",
            path.display()
        ));
    }
    let receipt: Receipt = serde_json::from_slice(&buf)
        .map_err(|e| format!("invalid baseline receipt {}: {e}", path.display()))?;
    if receipt.version != RECEIPT_VERSION {
        return Err(format!(
            "unsupported baseline receipt version {} (expected {RECEIPT_VERSION})",
            receipt.version
        ));
    }
    if receipt.kind != RECEIPT_KIND {
        return Err(format!(
            "unexpected baseline receipt kind {:?} (expected {RECEIPT_KIND:?})",
            receipt.kind
        ));
    }
    if !matches!(receipt.verdict.mode.as_str(), "full" | "baseline") {
        return Err(format!(
            "baseline receipt must come from a full or baseline verification, got mode {:?}",
            receipt.verdict.mode
        ));
    }
    if receipt.actions.is_empty() {
        return Err("baseline receipt contains no verification actions".into());
    }
    if receipt.summary.actions != receipt.actions.len() {
        return Err("baseline receipt action summary count does not match action list".into());
    }
    if receipt.execution.configuration != expected_configuration {
        return Err("verification settings differ from the baseline receipt".into());
    }
    let gaps = match receipt.gaps {
        Some(g) => {
            if g.kind != GAP_KIND {
                return Err(format!(
                    "unsupported baseline receipt gap kind {:?} (expected {GAP_KIND:?})",
                    g.kind
                ));
            }
            g.snapshot.validate()?;
            Some(g.snapshot)
        }
        None if require_gaps => {
            return Err("baseline receipt lacks gap evidence required for --no-new-gaps".into());
        }
        None => None,
    };
    let mut actions = BTreeMap::new();
    for row in receipt.actions {
        if row.action.is_empty() || row.action.chars().any(char::is_control) {
            return Err("baseline receipt contains an invalid action name".into());
        }
        if let Some(c) = &row.cases {
            if c.failed.saturating_add(c.skipped) > c.total {
                return Err(format!(
                    "baseline receipt has inconsistent counts for {}",
                    row.action
                ));
            }
        }
        if let Some(ids) = &row.identities {
            ids.validate(row.cases.as_ref())
                .map_err(|e| format!("baseline receipt action {}: {e}", row.action))?;
            if let Some(expected_digest) = &row.identities_digest {
                if ids.digest().as_deref() != Some(expected_digest.as_str()) {
                    return Err(format!(
                        "baseline receipt identities digest mismatch for {}",
                        row.action
                    ));
                }
            }
        } else if row.identities_digest.is_some() {
            return Err(format!(
                "baseline receipt carries an identities digest without identities for {}",
                row.action
            ));
        }
        let evidence = ActionEvidence {
            cases: row.cases.map(|c| c.total as u64),
            skipped: row.cases.map_or(0, |c| c.skipped as u64),
            code: row.code,
            signature: row.signature,
            identities: row.identities,
        };
        if actions.insert(row.action.clone(), evidence).is_some() {
            return Err(format!(
                "baseline receipt contains duplicate action entry {}",
                row.action
            ));
        }
    }
    Ok(BaselineRef {
        run_id: receipt.run_id,
        source: "baseline_receipt",
        inputs: receipt.execution.inputs,
        recorded_at: receipt.recorded_at,
        gaps,
        actions,
    })
}

pub(super) fn capture_freshness(
    root: &Path,
    snapshot: Option<&crate::freshness::Snapshot>,
) -> FreshnessInfo {
    let (compared, (git_head, git_dirty)) = std::thread::scope(|s| {
        let git_handle = s.spawn(|| git_head_and_dirty(root));
        let compared = crate::freshness::compare(root, snapshot);
        let git_info = git_handle.join().unwrap_or((None, None));
        (compared, git_info)
    });
    let state = compared["state"].as_str().unwrap_or("unknown").to_owned();
    let changed_count = compared["count"].as_u64().map(|n| n as usize);
    let changed_files = compared["changed_files"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(crate::explain::identifier)
        .collect();
    let (snapshot_digest, file_count) = match snapshot {
        Some(files) => {
            let mut hasher = DigestHasher::new();
            for (path, key) in files {
                hasher.update(path.as_bytes());
                hasher.update(b"\0");
                hasher.update(key.as_bytes());
                hasher.update(b"\n");
            }
            (Some(hasher.finalize().to_hex()), Some(files.len()))
        }
        None => (None, None),
    };
    FreshnessInfo {
        state,
        snapshot_digest,
        file_count,
        changed_count,
        changed_files,
        git_head,
        git_dirty,
    }
}

/// Capture both HEAD commit SHA and working-tree dirtiness (excluding `.anneal/`)
/// in a single `git status --porcelain=v2 --branch` subprocess.
fn git_head_and_dirty(root: &Path) -> (Option<String>, Option<bool>) {
    let Ok(out) = Command::new("git")
        .current_dir(root)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "status",
            "--porcelain=v2",
            "--branch",
            "--untracked-files=normal",
            "--",
            ".",
            ":(exclude).anneal/",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
    else {
        return (None, None);
    };
    if !out.status.success() {
        return (None, None);
    }
    let Ok(text) = std::str::from_utf8(&out.stdout) else {
        return (None, None);
    };
    let mut head = None;
    let mut dirty = false;
    for line in text.lines() {
        if let Some(oid) = line.strip_prefix("# branch.oid ") {
            let oid = oid.trim();
            if matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit()) {
                head = Some(oid.to_owned());
            }
        } else if !line.starts_with('#') && !line.is_empty() {
            dirty = true;
        }
    }
    (head, Some(dirty))
}

pub(super) struct BuildContext<'a> {
    pub config: &'a Configuration,
    pub opts: &'a ExecOptions,
    pub configuration: &'a str,
    pub decision: &'a super::report::Decision,
    pub inputs: &'a str,
    pub summary: crate::pipeline::Summary,
    pub zero_case_actions: usize,
    pub scope: &'a Scope,
    pub empty_steps: &'a [Step],
    pub actions: &'a [Action],
    pub results: &'a [ActionResult],
    pub rows: &'a [super::report::Row],
    pub warnings: &'a [Value],
    pub recorded: Option<&'a Recorded>,
    pub identities: &'a BTreeMap<String, CaseIdentities>,
    pub gaps: Option<&'a GapSnapshot>,
    pub baseline: Option<&'a BaselineRef>,
    pub freshness: FreshnessInfo,
}

pub(super) fn build(ctx: BuildContext<'_>) -> Receipt {
    let recorded_at = ctx.recorded.map_or_else(
        || {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
        },
        |r| r.timestamp,
    );
    let run_id = ctx.recorded.map(|r| r.id);
    let mut grades = BTreeSet::new();
    let mut tiers = BTreeSet::new();
    let mut isolations = BTreeSet::new();
    let mut any_host_toolchain = false;
    let mut any_network = false;
    let mut any_warm_state = false;
    let mut receipt_actions = Vec::with_capacity(ctx.actions.len());
    let mut failed_count = 0usize;
    let mut blocked_count = 0usize;

    for ((action, result), row) in ctx.actions.iter().zip(ctx.results).zip(ctx.rows) {
        let name = crate::explain::identifier(action.name());
        let code = row.base.code;
        if code == RowCode::DependencyFailed {
            blocked_count += 1;
        } else if code.failed() {
            failed_count += 1;
        }
        let signature = code.failed().then(|| action_signature(&row.base));
        let cases: Option<Counts> = row.base.cases;
        let ids = ctx.identities.get(&name).cloned();
        let identities_digest = ids.as_ref().and_then(CaseIdentities::digest);
        let isolation = match action.execution_mode() {
            ExecutionMode::Sealed => "sealed",
            ExecutionMode::Permeable => "permeable",
            ExecutionMode::Native => "native",
        };
        isolations.insert(isolation.to_owned());
        let host_toolchain = action.toolchains().values().any(|t| t.is_host_probed());
        any_host_toolchain |= host_toolchain;
        let network = action.allows_network();
        any_network |= network;
        let provenance = result.provenance.as_ref().map(|p| {
            let grade = p.grade.as_str().to_owned();
            let tier = p.tier.as_str().to_owned();
            grades.insert(grade.clone());
            tiers.insert(tier.clone());
            any_warm_state |= p.warm_state;
            ReceiptProvenance {
                platform: crate::explain::identifier(&p.platform),
                grade,
                tier,
                warm_state: p.warm_state,
            }
        });
        receipt_actions.push(ReceiptAction {
            action: name,
            code: code.as_str().to_owned(),
            cache: row.base.cache.to_owned(),
            exit: Some(row.base.exit),
            test_exit: row.base.test_exit,
            signature,
            comparison: row.comparison.map(str::to_owned),
            is_test: is_test_action(action),
            cases,
            identities: ids,
            identities_digest,
            trust: Some(ReceiptTrust {
                exec_mode: action.config().axes().exec_mode.as_str().to_owned(),
                isolation: isolation.to_owned(),
                host_toolchain,
                network,
                provenance,
            }),
        });
    }

    let decision = ctx.decision;
    let unverified_baseline_failures = ctx
        .recorded
        .and_then(|r| r.unverified_baseline_failures.clone())
        .unwrap_or_default();
    let warnings = ctx
        .warnings
        .iter()
        .take(MAX_RECEIPT_WARNINGS)
        .filter_map(to_receipt_warning)
        .collect();

    let axes = ctx.config.axes();
    Receipt {
        version: RECEIPT_VERSION,
        kind: RECEIPT_KIND.to_owned(),
        anneal_version: env!("CARGO_PKG_VERSION").to_owned(),
        recorded_at,
        run_id,
        verdict: Verdict {
            ok: decision.ok,
            complete: decision.complete,
            managed_ok: decision.managed_ok,
            policy: decision.gate.name().to_owned(),
            mode: ctx.scope.mode.to_owned(),
            selection: crate::explain::identifier(&ctx.scope.selection),
            compared_to: ctx.baseline.map(|b| ComparisonRef {
                source: b.source.to_owned(),
                run_id: b.run_id,
                inputs: b.inputs.clone(),
                recorded_at: b.recorded_at,
            }),
        },
        execution: ExecutionMetadata {
            configuration: ctx.configuration.to_owned(),
            execution_policy: ctx.opts.execution_policy.name().to_owned(),
            cache_admission: Some(ctx.opts.admission.to_string()),
            inputs: ctx.inputs.to_owned(),
            platform: crate::explain::identifier(ctx.config.platform().target_triple()),
            exec_mode: axes.exec_mode.as_str().to_owned(),
            opt_level: axes.opt_level.as_str().to_owned(),
            lto: axes.lto.as_str().to_owned(),
            debug_info: axes.debug_info.as_str().to_owned(),
            sanitizer: axes.sanitizer.as_str().to_owned(),
            coverage: axes.coverage.as_str().to_owned(),
            host_toolchains: ctx.opts.host_toolchains,
            require_enforced: ctx.opts.require_enforced,
            auto_cone: ctx.opts.auto_cone,
            verify_macro_inputs: ctx.opts.verify_macro_inputs,
            remote_cache_configured: ctx.opts.remote_cache.is_some(),
            remote_cache_read_only: ctx
                .opts
                .remote_cache
                .as_ref()
                .is_some_and(|remote| remote.read_only),
            trust_summary: TrustSummary {
                enforcement_grades: grades.into_iter().collect(),
                cache_tiers: tiers.into_iter().collect(),
                isolation_modes: isolations.into_iter().collect(),
                any_host_toolchain,
                any_network,
                any_warm_state,
                native_checks_executed: decision.native_executed,
            },
        },
        freshness: ctx.freshness,
        scope: ReceiptScope {
            targets: ctx.scope.targets.clone(),
            steps: ctx.scope.steps.iter().cloned().collect(),
            required: ctx.scope.required.iter().cloned().collect(),
            deferred: ctx.scope.deferred.clone(),
            unsupported: ctx.scope.unsupported.clone(),
            empty_steps: ctx.empty_steps.to_vec(),
            input_groups: ctx.scope.input_groups.clone(),
            unowned: ctx
                .scope
                .unowned
                .iter()
                .map(|p| crate::explain::identifier(&p.to_string_lossy()))
                .collect(),
            workspace_wide: ctx.scope.workspace_wide,
            minimum_cases: ctx.scope.minimum_cases.clone(),
        },
        summary: ReceiptSummary {
            actions: receipt_actions.len(),
            executed: ctx.summary.executed,
            local_hits: ctx.summary.local_hits,
            remote_hits: ctx.summary.remote_hits,
            skipped: ctx.summary.skipped,
            failed: failed_count,
            blocked: blocked_count,
            zero_case_actions: ctx.zero_case_actions,
        },
        actions: receipt_actions,
        native_checks: decision.native.clone(),
        generated_issues: decision.issues.clone(),
        unverified_baseline_failures,
        gaps: ctx.gaps.map(|snapshot| ReceiptGaps {
            kind: GAP_KIND.to_owned(),
            snapshot: snapshot.clone(),
        }),
        baseline_gaps: decision.gate.baseline_gaps(),
        blockers: decision.gate.blockers().to_vec(),
        warnings,
    }
}

fn to_receipt_warning(w: &Value) -> Option<ReceiptWarning> {
    let code = w["code"].as_str()?.to_owned();
    let message = w["message"].as_str()?.to_owned();
    let subject = w["action"]
        .as_str()
        .or_else(|| w["path"].as_str())
        .or_else(|| w["target"].as_str())
        .map(crate::explain::identifier);
    let cases = w["cases"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    Some(ReceiptWarning {
        code,
        subject,
        message,
        previous: w["previous"]
            .as_u64()
            .or_else(|| w["previous_count"].as_u64()),
        current: w["current"].as_u64(),
        cases,
        count: w["count"].as_u64().map(|n| n as usize),
        truncated: w["truncated"].as_bool().unwrap_or(false),
        reason: w["reason"].as_str().map(str::to_owned),
    })
}
