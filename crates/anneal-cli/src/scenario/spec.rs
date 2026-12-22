//! Declarative TOML schema for `anneal scenario <file.toml>`.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Top-level scenario manifest (`version = 1`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScenarioSpec {
    pub version: u32,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// Shorthand single pinned source (`[source]`). Mutually exclusive with `[sources.*]`.
    #[serde(default)]
    pub source: Option<SourceSpec>,
    /// Named pinned sources (`[sources.<id>]`) for multi-version / `swap_source` scenarios.
    #[serde(default)]
    pub sources: BTreeMap<String, SourceSpec>,
    /// Which key in `sources` initializes the workspace (defaults to `"default"` or the sole key).
    #[serde(default)]
    pub initial_source: Option<String>,
    /// Optional initial baseline mutations applied before the initial commit.
    #[serde(default)]
    pub setup: SetupSpec,
    /// Ordered acceptance steps executed against the retained private workspace.
    #[serde(default)]
    pub steps: Vec<StepKind>,
}

/// Pinned upstream source specification.
///
/// Exactly one of `target` (an approved Anneal source rule built via
/// `anneal build`) or `archive` (a local SHA-256 pinned tarball fixture) must
/// be specified. Arbitrary `git clone` URLs and unpinned archives are rejected.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceSpec {
    /// Approved Anneal target label (`http_archive`, `github_repository`, `http_file`, `tar_pkg`).
    #[serde(default)]
    pub target: Option<String>,
    /// Optional relative path within the host workspace containing `target`'s `BUILD` files.
    #[serde(default)]
    pub workspace: Option<String>,
    /// Relative path (within the host workspace) to a digest-pinned `.tar` / `.tar.gz` archive.
    #[serde(default)]
    pub archive: Option<String>,
    /// Required 64-hex SHA-256 digest for `archive` sources (optional extra check for file targets).
    #[serde(default)]
    pub sha256: Option<String>,
    /// Optional leading directory prefix stripped during extraction (e.g. `aho-corasick-1.1.3`).
    #[serde(default)]
    pub strip_prefix: Option<String>,
}

/// Baseline setup applied on top of `initial_source` before the initial Git commit.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupSpec {
    /// Relative paths to unified diff patches applied before the initial commit.
    #[serde(default)]
    pub patches: Vec<String>,
    /// Deterministic file writes/appends applied before the initial commit.
    #[serde(default)]
    pub edits: Vec<EditSpec>,
}

/// Deterministic file mutation inside the private workspace (no shell commands).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditSpec {
    pub path: String,
    #[serde(default)]
    pub replace: Option<String>,
    #[serde(default)]
    pub with: Option<String>,
    #[serde(default)]
    pub expected_matches: Option<usize>,
    #[serde(default)]
    pub append: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub delete: bool,
}

/// One step in a scenario replay.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepKind {
    /// Run `anneal verify` in the private workspace and assert exact outcomes.
    Verify(VerifyStep),
    /// Apply (or reverse-apply) a unified diff patch safely.
    ApplyPatch(ApplyPatchStep),
    /// Apply a deterministic targeted file edit without invoking any shell.
    Edit(EditStep),
    /// Revert working tree edits back to a clean Git state while retaining `.anneal/`.
    Revert(RevertStep),
    /// Commit current working tree changes in the isolated Git repository.
    Commit(CommitStep),
    /// Swap the workspace contents to another pinned source while retaining `.git/` and `.anneal/`.
    SwapSource(SwapSourceStep),
    /// Run `anneal verify` warm vs fresh clean copy and assert semantic parity.
    CompareCleanVsWarm(CompareCleanVsWarmStep),
}

impl StepKind {
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Verify(s) => s.name.as_deref(),
            Self::ApplyPatch(s) => s.name.as_deref(),
            Self::Edit(s) => s.name.as_deref(),
            Self::Revert(s) => s.name.as_deref(),
            Self::Commit(s) => s.name.as_deref(),
            Self::SwapSource(s) => s.name.as_deref(),
            Self::CompareCleanVsWarm(s) => s.name.as_deref(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyMode {
    Full,
    Affected,
    Target,
}

impl VerifyMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Affected => "affected",
            Self::Target => "target",
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyStep {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default = "default_verify_mode")]
    pub mode: VerifyMode,
    /// Target label or pattern when `mode = "target"`.
    #[serde(default)]
    pub target: Option<String>,
    /// Optional `--base <ref>` when `mode = "affected"`.
    #[serde(default)]
    pub base: Option<String>,
    /// Optional `--since <ref>` when `mode = "affected"`.
    #[serde(default)]
    pub since: Option<String>,
    /// Pass `--strict` to `anneal verify`.
    #[serde(default)]
    pub strict: bool,
    /// Required declarative assertions on the `anneal verify --json` result.
    pub expect: VerifyExpect,
}

fn default_verify_mode() -> VerifyMode {
    VerifyMode::Affected
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VerifyExpect {
    /// Exact expected `ok` boolean (also checks exit code 0 vs 1).
    pub ok: bool,
    /// Exact expected `complete` boolean (defaults to `Some(true)`).
    #[serde(default = "default_some_true")]
    pub complete: Option<bool>,
    /// Exact expected `mode` string (defaults to the requested step mode).
    #[serde(default)]
    pub mode: Option<String>,
    /// Fail on any unexpected/unrelated failure code, action, or case (default `true`).
    #[serde(default = "default_true")]
    pub disallow_unrelated_failures: bool,
    /// Allowed action failure codes when `ok = false` (defaults to `["test_failed"]`).
    #[serde(default)]
    pub failure_codes: Option<Vec<String>>,
    /// Exact set of action names with `code != "ok"`.
    #[serde(default)]
    pub failed_actions: Option<Vec<String>>,
    /// Subset of action names that must have `code != "ok"`.
    #[serde(default)]
    pub failed_actions_contain: Option<Vec<String>>,
    /// Exact set of failing test case names across all actions.
    #[serde(default)]
    pub failed_cases: Option<Vec<String>>,
    /// Subset of failing test case names that must appear.
    #[serde(default)]
    pub failed_cases_contain: Option<Vec<String>>,
    /// Exact set of `scope.targets`.
    #[serde(default)]
    pub targets: Option<Vec<String>>,
    /// Subset of `scope.targets` that must be selected.
    #[serde(default)]
    pub targets_contain: Option<Vec<String>>,
    /// Exact sum of `cases.total` across all test actions.
    #[serde(default)]
    pub total_cases: Option<u64>,
    /// Minimum sum of `cases.total` across all test actions.
    #[serde(default)]
    pub min_total_cases: Option<u64>,
    /// Exact sum of `cases.failed` across all test actions.
    #[serde(default)]
    pub failed_cases_count: Option<u64>,
    /// Minimum sum of `cases.failed` across all test actions.
    #[serde(default)]
    pub min_failed_cases: Option<u64>,
    /// Exact sum of `cases.skipped` across all test actions.
    #[serde(default)]
    pub skipped_cases: Option<u64>,
    /// Allow `zero_case_actions` to be non-empty (default `false`).
    #[serde(default)]
    pub allow_zero_case_actions: bool,
    /// Upper bound on `summary.executed`.
    #[serde(default)]
    pub max_executed: Option<u64>,
    /// Lower bound on `summary.local_hits`.
    #[serde(default)]
    pub min_local_hits: Option<u64>,
    /// Per-action assertions.
    #[serde(default)]
    pub actions: Vec<ActionExpect>,
}

fn default_true() -> bool {
    true
}

fn default_some_true() -> Option<bool> {
    Some(true)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionExpect {
    /// Exact action name (mutually exclusive with `action_suffix`).
    #[serde(default)]
    pub action: Option<String>,
    /// Match all actions whose name ends with this suffix.
    #[serde(default)]
    pub action_suffix: Option<String>,
    /// Expected number of actions matched (optional; for exact `action` always 1).
    #[serde(default)]
    pub match_count: Option<usize>,
    /// Expected action `code` (e.g. `"ok"`, `"test_failed"`).
    #[serde(default)]
    pub code: Option<String>,
    /// Exact `cases.total`.
    #[serde(default)]
    pub cases_total: Option<u64>,
    /// Minimum `cases.total`.
    #[serde(default)]
    pub min_cases_total: Option<u64>,
    /// Exact `cases.failed`.
    #[serde(default)]
    pub cases_failed: Option<u64>,
    /// Minimum `cases.failed`.
    #[serde(default)]
    pub min_cases_failed: Option<u64>,
    /// Exact `cases.skipped`.
    #[serde(default)]
    pub cases_skipped: Option<u64>,
    /// Exact sorted set of `failed_cases[*].name` for this action.
    #[serde(default)]
    pub failed_cases: Option<Vec<String>>,
    /// Subset of `failed_cases[*].name` that must appear for this action.
    #[serde(default)]
    pub failed_cases_contain: Option<Vec<String>>,
    /// Expected cache status (`"local"`, `"none"`, `"remote"`).
    #[serde(default)]
    pub cache: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplyPatchStep {
    #[serde(default)]
    pub name: Option<String>,
    /// Relative path (within the host workspace) to a unified diff file.
    #[serde(default)]
    pub patch: Option<String>,
    /// Inline unified diff text.
    #[serde(default)]
    pub inline: Option<String>,
    /// Reverse-apply (`git apply -R`).
    #[serde(default)]
    pub reverse: bool,
    /// Stage and commit after applying.
    #[serde(default)]
    pub commit: bool,
    /// Commit message when `commit = true`.
    #[serde(default)]
    pub commit_message: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EditStep {
    #[serde(default)]
    pub name: Option<String>,
    pub path: String,
    #[serde(default)]
    pub replace: Option<String>,
    #[serde(default)]
    pub with: Option<String>,
    #[serde(default)]
    pub expected_matches: Option<usize>,
    #[serde(default)]
    pub append: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub delete: bool,
    /// Stage and commit after editing.
    #[serde(default)]
    pub commit: bool,
    /// Commit message when `commit = true`.
    #[serde(default)]
    pub commit_message: Option<String>,
}

impl EditStep {
    pub fn as_edit(&self) -> EditSpec {
        EditSpec {
            path: self.path.clone(),
            replace: self.replace.clone(),
            with: self.with.clone(),
            expected_matches: self.expected_matches,
            append: self.append.clone(),
            content: self.content.clone(),
            delete: self.delete,
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RevertStep {
    #[serde(default)]
    pub name: Option<String>,
    /// Optional list of relative paths to revert; if empty, reverts the whole working tree.
    #[serde(default)]
    pub paths: Vec<String>,
    /// Optional Git ref to reset/checkout from (defaults to `"HEAD"`).
    #[serde(default)]
    pub to_ref: Option<String>,
    /// Optional patch file to reverse-apply instead of git reset/checkout.
    #[serde(default)]
    pub patch: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitStep {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwapSourceStep {
    #[serde(default)]
    pub name: Option<String>,
    /// Named source from `[sources.<name>]`.
    pub source: String,
    /// Optional workspace-relative paths preserved across the swap (e.g. `BUILD.anneal`, `anneal.toml`).
    #[serde(default)]
    pub preserve_paths: Vec<String>,
    /// Optional patches applied on top of the swapped source.
    #[serde(default)]
    pub patches: Vec<String>,
    /// Optional edits applied on top of the swapped source.
    #[serde(default)]
    pub edits: Vec<EditSpec>,
    /// Stage and commit after swapping (default `false` so `affected` verify sees the version diff).
    #[serde(default)]
    pub commit: bool,
    /// Commit message when `commit = true`.
    #[serde(default)]
    pub commit_message: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompareCleanVsWarmStep {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default = "default_full_mode")]
    pub mode: VerifyMode,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub since: Option<String>,
    #[serde(default)]
    pub strict: bool,
    /// Optional assertions applied to BOTH the clean and warm runs.
    #[serde(default)]
    pub expect: Option<VerifyExpect>,
    /// Exact action names whose file and tree outputs must be byte-identical.
    #[serde(default)]
    pub compare_outputs: std::collections::BTreeSet<String>,
    /// Require the warm run to observe at least one local cache hit (`warm.local_hits > 0`).
    #[serde(default)]
    pub require_warm_hits: bool,
    /// Require `warm.summary.local_hits >= min_warm_local_hits`.
    #[serde(default)]
    pub min_warm_local_hits: Option<u64>,
    /// Require `warm.summary.executed <= max_warm_executed`.
    #[serde(default)]
    pub max_warm_executed: Option<u64>,
    /// Require `warm.summary.executed <= clean.summary.executed` (default `true`).
    #[serde(default = "default_true")]
    pub require_warm_no_more_executed: bool,
}

fn default_full_mode() -> VerifyMode {
    VerifyMode::Full
}

impl ScenarioSpec {
    /// Read, parse, and validate a scenario TOML manifest.
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("reading scenario {}: {e}", path.display()))?;
        let spec: Self = toml::from_str(&raw)
            .map_err(|e| format!("parsing scenario {}: {e}", path.display()))?;
        spec.validate()?;
        Ok(spec)
    }

    /// Return the normalized map of named sources and the initial source name.
    pub fn resolved_sources(&self) -> Result<(BTreeMap<String, SourceSpec>, String), String> {
        if let Some(single) = &self.source {
            if !self.sources.is_empty() {
                return Err("scenario cannot specify both `[source]` and `[sources.*]`".into());
            }
            let key = self
                .initial_source
                .clone()
                .unwrap_or_else(|| "default".to_owned());
            let mut map = BTreeMap::new();
            map.insert(key.clone(), single.clone());
            return Ok((map, key));
        }
        if self.sources.is_empty() {
            return Err(
                "scenario must define `[source]` or at least one `[sources.<name>]`".into(),
            );
        }
        let initial = match &self.initial_source {
            Some(name) => {
                if !self.sources.contains_key(name) {
                    return Err(format!(
                        "initial_source {name:?} is not defined in `[sources.*]`"
                    ));
                }
                name.clone()
            }
            None => {
                if self.sources.len() == 1 {
                    self.sources.keys().next().unwrap().clone()
                } else if self.sources.contains_key("default") {
                    "default".to_owned()
                } else {
                    return Err(
                        "multiple `[sources.*]` entries require `initial_source = \"<name>\"`"
                            .into(),
                    );
                }
            }
        };
        Ok((self.sources.clone(), initial))
    }

    fn validate(&self) -> Result<(), String> {
        if self.version != 1 {
            return Err(format!(
                "unsupported scenario version {} (expected 1)",
                self.version
            ));
        }
        if self.name.trim().is_empty() {
            return Err("scenario `name` must not be empty".into());
        }
        let (sources, _) = self.resolved_sources()?;
        for (id, src) in &sources {
            src.validate(id)?;
        }
        for (i, edit) in self.setup.edits.iter().enumerate() {
            edit.validate(&format!("setup.edits[{i}]"))?;
        }
        if self.steps.is_empty() {
            return Err("scenario must define at least one `[[steps]]` entry".into());
        }
        for (i, step) in self.steps.iter().enumerate() {
            let label = step
                .name()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("step-{}", i + 1));
            match step {
                StepKind::Verify(v) => {
                    validate_verify_args(
                        &label,
                        v.mode,
                        v.target.as_deref(),
                        v.base.as_deref(),
                        v.since.as_deref(),
                    )?;
                    v.expect.validate(&label)?;
                }
                StepKind::ApplyPatch(p) => match (&p.patch, &p.inline) {
                    (Some(_), Some(_)) => {
                        return Err(format!(
                            "step {label}: specify either `patch` or `inline`, not both"
                        ));
                    }
                    (None, None) => {
                        return Err(format!(
                            "step {label}: `apply_patch` requires `patch` or `inline`"
                        ));
                    }
                    _ => {}
                },
                StepKind::Edit(e) => e.as_edit().validate(&format!("step {label}"))?,
                StepKind::Revert(r) => {
                    if r.patch.is_some() && (!r.paths.is_empty() || r.to_ref.is_some()) {
                        return Err(format!(
                            "step {label}: `revert` with `patch` cannot combine with `paths` or `to_ref`"
                        ));
                    }
                }
                StepKind::Commit(_) => {}
                StepKind::SwapSource(s) => {
                    if !sources.contains_key(&s.source) {
                        return Err(format!(
                            "step {label}: unknown source {:?} in `swap_source`",
                            s.source
                        ));
                    }
                    for (j, edit) in s.edits.iter().enumerate() {
                        edit.validate(&format!("step {label} edits[{j}]"))?;
                    }
                }
                StepKind::CompareCleanVsWarm(c) => {
                    validate_verify_args(
                        &label,
                        c.mode,
                        c.target.as_deref(),
                        c.base.as_deref(),
                        c.since.as_deref(),
                    )?;
                    if let Some(expect) = &c.expect {
                        expect.validate(&label)?;
                    }
                }
            }
        }
        Ok(())
    }
}

fn validate_verify_args(
    label: &str,
    mode: VerifyMode,
    target: Option<&str>,
    base: Option<&str>,
    since: Option<&str>,
) -> Result<(), String> {
    if base.is_some() && since.is_some() {
        return Err(format!(
            "step {label}: specify either `base` or `since`, not both"
        ));
    }
    match mode {
        VerifyMode::Target => {
            if target.is_none() {
                return Err(format!(
                    "step {label}: `mode = \"target\"` requires `target = \"//...\"`"
                ));
            }
            if base.is_some() || since.is_some() {
                return Err(format!(
                    "step {label}: `mode = \"target\"` cannot combine with `base` or `since`"
                ));
            }
        }
        VerifyMode::Full => {
            if target.is_some() || base.is_some() || since.is_some() {
                return Err(format!(
                    "step {label}: `mode = \"full\"` cannot combine with `target`, `base`, or `since`"
                ));
            }
        }
        VerifyMode::Affected => {
            if target.is_some() {
                return Err(format!(
                    "step {label}: `mode = \"affected\"` cannot specify `target`"
                ));
            }
        }
    }
    Ok(())
}

impl SourceSpec {
    fn validate(&self, id: &str) -> Result<(), String> {
        match (&self.target, &self.archive) {
            (Some(_), Some(_)) => {
                return Err(format!(
                    "source {id:?}: specify either `target` or `archive`, not both"
                ));
            }
            (None, None) => {
                return Err(format!(
                    "source {id:?}: must specify either `target` or `archive`"
                ));
            }
            (None, Some(_)) => {
                if self.workspace.is_some() {
                    return Err(format!(
                        "source {id:?}: `workspace` is only valid with `target`"
                    ));
                }
                let Some(hex) = self.sha256.as_deref() else {
                    return Err(format!(
                        "source {id:?}: `archive` requires a pinned `sha256` digest"
                    ));
                };
                anneal_core::Digest::from_hex(hex)
                    .map_err(|e| format!("source {id:?}: invalid `sha256` digest {hex:?}: {e}"))?;
            }
            (Some(label), None) => {
                anneal_core::Label::parse(label)
                    .map_err(|e| format!("source {id:?}: invalid target label {label:?}: {e}"))?;
                if let Some(hex) = self.sha256.as_deref() {
                    anneal_core::Digest::from_hex(hex).map_err(|e| {
                        format!("source {id:?}: invalid `sha256` digest {hex:?}: {e}")
                    })?;
                }
            }
        }
        Ok(())
    }
}

impl EditSpec {
    fn validate(&self, ctx: &str) -> Result<(), String> {
        let mut ops = 0u8;
        if self.replace.is_some() || self.with.is_some() {
            if self.replace.is_none() || self.with.is_none() {
                return Err(format!(
                    "{ctx}: `replace` and `with` must be specified together"
                ));
            }
            ops += 1;
        }
        if self.append.is_some() {
            ops += 1;
        }
        if self.content.is_some() {
            ops += 1;
        }
        if self.delete {
            ops += 1;
        }
        if ops != 1 {
            return Err(format!(
                "{ctx}: edit must specify exactly one of (`replace`+`with`), `append`, `content`, or `delete = true`"
            ));
        }
        Ok(())
    }
}

impl VerifyExpect {
    fn validate(&self, label: &str) -> Result<(), String> {
        for (i, act) in self.actions.iter().enumerate() {
            match (&act.action, &act.action_suffix) {
                (Some(_), Some(_)) => {
                    return Err(format!(
                        "step {label}: expect.actions[{i}] cannot set both `action` and `action_suffix`"
                    ));
                }
                (None, None) => {
                    return Err(format!(
                        "step {label}: expect.actions[{i}] must set `action` or `action_suffix`"
                    ));
                }
                _ => {}
            }
        }
        Ok(())
    }
}
