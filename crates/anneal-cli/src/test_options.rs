//! Test selection is applied before execution, including on retries.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anneal_action::Action;
use anneal_exec::{ActionResult, LocalExecutor, PhaseTimings, Terminal, TEST_RESULT_OUTPUT};

use super::pipeline::{is_test_action, read_test_result};

#[derive(Clone, Default, clap::Args)]
pub struct TestOptions {
    /// Run an exact Rust libtest case within a single selected Cargo test binary.
    #[arg(long, requires = "target", conflicts_with = "shard")]
    pub case: Option<String>,
    /// Run shard I/N (one-based), including its build dependencies.
    #[arg(long, conflicts_with = "failed")]
    pub shard: Option<String>,
    /// Use historical test action durations in milliseconds (JSON).
    #[arg(long, requires = "shard")]
    pub timings: Option<PathBuf>,
    /// Create a new JSON file of executed test action durations (milliseconds).
    #[arg(long, conflicts_with = "case")]
    pub write_timings: Option<PathBuf>,
}

impl TestOptions {
    pub fn select(&self, actions: Vec<Action>) -> Result<Vec<Action>, String> {
        let Some(spec) = &self.shard else {
            return Ok(actions);
        };
        let names: Vec<_> = actions
            .iter()
            .filter(|a| is_test_action(a))
            .map(|a| a.name().to_owned())
            .collect();
        let selected = crate::shard::select(&names, spec, self.timings.as_deref())?;
        let terminal = |action| Terminal {
            action,
            output: TEST_RESULT_OUTPUT.to_owned(),
        };
        let mut terminals: Vec<_> = selected.into_iter().map(terminal).collect();
        // A pattern or affected selection can also include compile-only
        // roots. Keep those on shard one, including when there are no tests.
        if crate::shard::parse_spec(spec)?.0 == 1 {
            let all = names.into_iter().map(terminal).collect::<Vec<_>>();
            let covered: BTreeSet<_> = anneal_exec::demanded(&actions, &all)
                .into_iter()
                .map(|a| a.name().to_owned())
                .collect();
            terminals.extend(
                actions
                    .iter()
                    .filter(|a| !covered.contains(a.name()))
                    .map(|a| terminal(a.name().to_owned())),
            );
        }
        Ok(anneal_exec::demanded(&actions, &terminals))
    }

    pub fn write(&self, records: &[PhaseTimings], actions: &[Action]) -> Result<(), String> {
        let Some(path) = &self.write_timings else {
            return Ok(());
        };
        let names: BTreeSet<_> = actions
            .iter()
            .filter(|a| is_test_action(a))
            .map(Action::name)
            .collect();
        let timings: BTreeMap<_, _> = records
            .iter()
            .filter(|t| names.contains(t.action.as_str()))
            .map(|t| (t.action.as_str(), t.total.as_millis().max(1)))
            .collect();
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let tmp = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
        serde_json::to_writer_pretty(tmp.as_file(), &timings).map_err(|e| e.to_string())?;
        tmp.persist_noclobber(path)
            .map_err(|e| format!("creating timings file {}: {e}", path.display()))?;
        Ok(())
    }
}

pub fn apply_case(actions: &mut [Action], case: Option<&str>) -> Result<(), String> {
    let Some(case) = case else { return Ok(()) };
    if case.is_empty() || case.starts_with('-') || case.contains(char::is_control) {
        return Err("expected an exact Rust test name".into());
    }
    let mut tests = actions.iter_mut().filter(|a| is_test_action(a));
    let Some(action) = tests
        .next()
        .filter(|a| {
            a.is_test()
                && a.name().starts_with("cargo_workspace test ")
                && a.name().contains("[test:")
                && (a.command().starts_with(&["cargo".into(), "test".into()])
                    || a.local_ipc() != anneal_action::LocalIpc::None)
        })
        .filter(|_| tests.next().is_none())
    else {
        return Err(
            "--case requires one selected Cargo test binary, e.g. '//:ws[test:unit:app]'".into(),
        );
    };
    action.append_arguments(&["--", "--exact", "--format=pretty", case]);
    Ok(())
}

// libtest exits successfully for zero matches, ignored cases and some
// custom harnesses. Require positive evidence even on cache hits.
pub fn verify_case(
    exec: &LocalExecutor,
    actions: &[Action],
    results: &[ActionResult],
    case: Option<&str>,
) -> Result<(), String> {
    let Some(case) = case else { return Ok(()) };
    for (action, result) in actions.iter().zip(results) {
        if is_test_action(action) && result.test_exit_code == Some(0) {
            let ran = read_test_result(exec, result).is_some_and(|(_, text)| {
                let report = anneal_test::parse_libtest(&text);
                report.passed == 1
                    && report.cases.len() == 1
                    && report.cases[0].name == case
                    && report.cases[0].outcome == anneal_test::TestOutcome::Passed
            });
            if !ran {
                return Err(format!("could not confirm execution of exact libtest case {case:?} (missing, ignored or unsupported harness)"));
            }
        }
    }
    Ok(())
}
