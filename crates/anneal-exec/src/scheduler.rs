//! Concurrent DAG scheduler for action graphs: derives data and state-producer
//! edges, resolves outputs into downstream inputs, prioritizes critical-path
//! and high-fan-out actions across a bounded worker pool, stops promptly on
//! cancellation, and cascades skips on failures while letting independent
//! subgraphs complete.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;

use anneal_action::{Action, InputSource, StateAccess};
use anneal_core::Digest;

use crate::error::ExecError;
use crate::executor::{ActionResult, Executor, ProgressFn};
use crate::process::is_cancelled;

/// The dependency DAG of an action graph, as forward and reverse adjacency by index.
struct Edges<'a> {
    /// `deps[i]` = indices `i` depends on (its dependencies must finish before it runs).
    deps: Vec<Vec<usize>>,
    /// `dependents[i]` = indices that depend on `i` (unblocked when `i` finishes).
    dependents: Vec<Vec<usize>>,
    /// Action name → slice index, for zero-allocation output resolution.
    by_name: HashMap<&'a str, usize>,
}

/// Priority tuple for ready actions: longest downstream chain first, then direct
/// fan-out, then a per-run tie-breaker (FIFO input order when `seed == 0`, or a
/// per-invocation permutation when `seed != 0` so concurrent worktrees sharing a
/// store spread across equal-priority cold actions instead of convoying in lockstep).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ReadyEntry {
    critical_depth: usize,
    fan_out: usize,
    tie_break: u64,
    order: Reverse<usize>,
}

impl ReadyEntry {
    fn new(critical_depth: usize, fan_out: usize, idx: usize, tie_break_seed: u64) -> Self {
        let tie_break = if tie_break_seed == 0 {
            0
        } else {
            splitmix64(tie_break_seed ^ (idx as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15))
        };
        Self {
            critical_depth,
            fan_out,
            tie_break,
            order: Reverse(idx),
        }
    }

    fn index(self) -> usize {
        self.order.0
    }
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn default_tie_break_seed() -> u64 {
    static NEXT_RUN: AtomicU64 = AtomicU64::new(1);
    let run = NEXT_RUN.fetch_add(1, Ordering::Relaxed);
    let pid = u64::from(std::process::id());
    let mixed = splitmix64((pid << 32) ^ run.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    if mixed == 0 {
        1
    } else {
        mixed
    }
}

/// The machine's available parallelism, or 1 if it cannot be determined.
pub(crate) fn default_parallelism() -> usize {
    std::thread::available_parallelism()
        .map(NonZeroUsize::get)
        .unwrap_or(1)
}

/// Upper bound on how many peer-claimed ready actions a worker will probe past
/// under the scheduler lock to find an unclaimed ready action.
const MAX_CLAIM_DEFER_PROBES: usize = 32;

/// Execute `actions` concurrently using `executor`, up to `parallelism` workers,
/// invoking `observer` off-lock as each action finishes.
///
/// When `in_flight` is supplied, workers with additional ready work defer
/// actions that another producer is already executing so concurrent worktrees
/// spread across unclaimed actions instead of blocking on one claim.
pub(crate) fn run_graph<E: Executor + Sync>(
    executor: &E,
    parallelism: usize,
    actions: &[Action],
    observer: Option<&ProgressFn<'_>>,
    in_flight: Option<&(dyn Fn(&Action) -> bool + Sync)>,
) -> Result<Vec<ActionResult>, ExecError> {
    let seed = if actions.len() > 1 {
        default_tie_break_seed()
    } else {
        0
    };
    run_graph_with_seed(executor, parallelism, actions, observer, in_flight, seed)
}

fn run_graph_with_seed<E: Executor + Sync>(
    executor: &E,
    parallelism: usize,
    actions: &[Action],
    observer: Option<&ProgressFn<'_>>,
    in_flight: Option<&(dyn Fn(&Action) -> bool + Sync)>,
    tie_break_seed: u64,
) -> Result<Vec<ActionResult>, ExecError> {
    if actions.is_empty() {
        return Ok(Vec::new());
    }
    for action in actions {
        action.validate().map_err(ExecError::InvalidAction)?;
    }
    let edges = build_edges(actions)?;
    let critical_depth = compute_critical_depths(actions.len(), &edges);
    let workers = parallelism.min(actions.len()).max(1);

    let state = Mutex::new(SchedState::new(
        actions.len(),
        &edges,
        critical_depth,
        tie_break_seed,
    ));
    let progress = Condvar::new();

    thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                while let Some((idx, resolved)) =
                    next_task(&state, &progress, &edges, actions, in_flight)
                {
                    let outcome = executor.execute(&resolved);
                    let finished = complete(&state, &progress, &edges, actions, idx, outcome);
                    // Report off-lock: snapshot the just-finalized results
                    // (the executed action plus any skips it cascaded) under
                    // a brief lock, then invoke the observer without holding
                    // it. Cloning is gated behind an actual observer, so the
                    // unobserved path (tests, bench) pays nothing.
                    if let Some(observe) = observer {
                        let snapshots: Vec<(usize, ActionResult)> = {
                            let st = state.lock().unwrap();
                            finished
                                .iter()
                                .map(|&i| (i, st.results[i].clone().expect("finalized")))
                                .collect()
                        };
                        for (i, result) in snapshots {
                            observe(&actions[i], &result);
                        }
                    }
                }
            });
        }
    });

    let mut state = state.into_inner().unwrap();
    if let Some(err) = state.failed.take() {
        return Err(err);
    }
    // Every action finished — ran, failed, or was skipped → every slot is
    // filled. Failure is per-action data, not an `Err`.
    Ok(state.results.into_iter().map(Option::unwrap).collect())
}

/// Derive the dependency edges of an action graph from two sources:
/// **data edges** (`InputSource::Output`) and **state-producer edges** (every `Read`
/// state depends on the `Produce` action for that state key).
fn build_edges<'a>(actions: &'a [Action]) -> Result<Edges<'a>, ExecError> {
    // action name -> index, for resolving data edges.
    let mut by_name: HashMap<&'a str, usize> = HashMap::with_capacity(actions.len());
    for (i, a) in actions.iter().enumerate() {
        by_name.insert(a.name(), i);
    }
    // phase-separated state key -> index of its `Produce` action.
    let mut producer_of: HashMap<Digest, usize> = HashMap::new();
    for (i, a) in actions.iter().enumerate() {
        for state in a.states() {
            if state.access == StateAccess::Produce {
                producer_of.insert(state.key, i);
            }
        }
    }

    let mut deps: Vec<Vec<usize>> = vec![Vec::new(); actions.len()];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); actions.len()];
    let add_edge =
        |from: usize, to: usize, deps: &mut Vec<Vec<usize>>, dependents: &mut Vec<Vec<usize>>| {
            // `from` depends on `to`; dedup so a multi-output producer is listed once.
            if from != to && !deps[from].contains(&to) {
                deps[from].push(to);
                dependents[to].push(from);
            }
        };

    for (i, a) in actions.iter().enumerate() {
        // Data edges.
        for input in a.inputs().values() {
            if let InputSource::Output {
                action: producer,
                name,
            } = &input.source
            {
                let &p =
                    by_name
                        .get(producer.as_str())
                        .ok_or_else(|| ExecError::UnresolvedInput {
                            action: producer.clone(),
                            output: name.clone(),
                        })?;
                add_edge(i, p, &mut deps, &mut dependents);
            }
        }
        // State-producer edges: every `Read` state waits for its `Produce` action.
        for state in a.read_states() {
            if let Some(&producer) = producer_of.get(&state.key) {
                add_edge(i, producer, &mut deps, &mut dependents);
            }
        }
    }

    Ok(Edges {
        deps,
        dependents,
        by_name,
    })
}

/// Compute the longest downstream chain length for every node in O(V + E).
/// Nodes inside a dependency cycle remain at 0 so cycle detection in
/// [`next_task`] handles them uniformly.
fn compute_critical_depths(n: usize, edges: &Edges<'_>) -> Vec<usize> {
    let mut out_degree: Vec<usize> = edges.dependents.iter().map(Vec::len).collect();
    let mut depth = vec![0usize; n];
    let mut queue: VecDeque<usize> = (0..n).filter(|&i| out_degree[i] == 0).collect();

    while let Some(node) = queue.pop_front() {
        let candidate = depth[node] + 1;
        for &parent in &edges.deps[node] {
            if candidate > depth[parent] {
                depth[parent] = candidate;
            }
            out_degree[parent] -= 1;
            if out_degree[parent] == 0 {
                queue.push_back(parent);
            }
        }
    }
    depth
}

/// Mutable scheduler state, guarded by one mutex; workers coordinate via a condvar.
struct SchedState {
    /// Remaining unfinished dependencies per action; an action is ready at 0.
    pending: Vec<usize>,
    /// Indices ready to dispatch, prioritized by critical path, fan-out, then the run tie-breaker.
    ready: BinaryHeap<ReadyEntry>,
    /// Precomputed longest downstream chain per action.
    critical_depth: Vec<usize>,
    /// Per-run tie-break seed (`0` = deterministic FIFO input order).
    tie_break_seed: u64,
    /// Per-index results, filled on completion; `None` until then.
    results: Vec<Option<ActionResult>>,
    /// Actions still to complete (success path). Reaches 0 iff the whole graph ran.
    remaining: usize,
    /// Actions currently executing.
    running: usize,
    /// First execution error; once set, no new work is dispatched.
    failed: Option<ExecError>,
    /// Per-action doom marker: the *root* failed action whose failure makes
    /// this action unrunnable (its inputs can never resolve). Set on the
    /// dependents of every failed or skipped action; when a doomed action's
    /// last dependency finishes it is completed as skipped instead of run.
    doomed: Vec<Option<String>>,
}

impl SchedState {
    fn new(n: usize, edges: &Edges<'_>, critical_depth: Vec<usize>, tie_break_seed: u64) -> Self {
        let pending: Vec<usize> = edges.deps.iter().map(Vec::len).collect();
        let mut ready = BinaryHeap::new();
        for i in 0..n {
            if pending[i] == 0 {
                ready.push(ReadyEntry::new(
                    critical_depth[i],
                    edges.dependents[i].len(),
                    i,
                    tie_break_seed,
                ));
            }
        }
        SchedState {
            pending,
            ready,
            critical_depth,
            tie_break_seed,
            results: (0..n).map(|_| None).collect(),
            remaining: n,
            running: 0,
            failed: None,
            doomed: vec![None; n],
        }
    }

    fn push_ready(&mut self, idx: usize, edges: &Edges<'_>) {
        self.ready.push(ReadyEntry::new(
            self.critical_depth[idx],
            edges.dependents[idx].len(),
            idx,
            self.tie_break_seed,
        ));
    }
}

/// Claim the next highest-priority ready action under the lock, resolving its
/// [`InputSource::Output`] inputs against outputs produced so far.
fn next_task(
    state: &Mutex<SchedState>,
    progress: &Condvar,
    edges: &Edges<'_>,
    actions: &[Action],
    in_flight: Option<&(dyn Fn(&Action) -> bool + Sync)>,
) -> Option<(usize, Action)> {
    let mut st = state.lock().unwrap();
    loop {
        if st.failed.is_some() || st.remaining == 0 {
            return None;
        }
        if is_cancelled() {
            st.failed.get_or_insert(ExecError::Cancelled);
            progress.notify_all();
            return None;
        }
        if let Some(first_entry) = st.ready.pop() {
            let first_idx = first_entry.index();
            let first_resolved =
                match resolve_action(&actions[first_idx], &edges.by_name, &st.results) {
                    Ok(resolved) => resolved,
                    Err(e) => {
                        st.failed.get_or_insert(e);
                        progress.notify_all();
                        return None;
                    }
                };
            if let Some(is_in_flight) = in_flight {
                if !st.ready.is_empty() && is_in_flight(&first_resolved) {
                    let mut deferred = Vec::with_capacity(MAX_CLAIM_DEFER_PROBES + 1);
                    deferred.push((first_entry, first_resolved));
                    let mut chosen: Option<(usize, Action)> = None;
                    for _ in 0..MAX_CLAIM_DEFER_PROBES {
                        let Some(next_entry) = st.ready.pop() else {
                            break;
                        };
                        let next_idx = next_entry.index();
                        let next_resolved =
                            match resolve_action(&actions[next_idx], &edges.by_name, &st.results) {
                                Ok(resolved) => resolved,
                                Err(e) => {
                                    st.failed.get_or_insert(e);
                                    progress.notify_all();
                                    return None;
                                }
                            };
                        if !is_in_flight(&next_resolved) {
                            chosen = Some((next_idx, next_resolved));
                            break;
                        }
                        deferred.push((next_entry, next_resolved));
                    }
                    if let Some((idx, resolved)) = chosen {
                        for (entry, _) in deferred {
                            st.ready.push(entry);
                        }
                        st.running += 1;
                        return Some((idx, resolved));
                    }
                    // Every probed ready action is already claimed by a peer:
                    // dispatch the highest-priority one so we coalesce cleanly.
                    let mut iter = deferred.into_iter();
                    let (head_entry, head_resolved) = iter.next().expect("deferred is non-empty");
                    for (entry, _) in iter {
                        st.ready.push(entry);
                    }
                    st.running += 1;
                    return Some((head_entry.index(), head_resolved));
                }
            }
            st.running += 1;
            return Some((first_idx, first_resolved));
        }
        if st.running == 0 {
            st.failed.get_or_insert(ExecError::DependencyCycle);
            progress.notify_all();
            return None;
        }
        st = progress.wait(st).unwrap();
    }
}

/// Record an action's outcome under the lock and settle its dependents.
fn complete(
    state: &Mutex<SchedState>,
    progress: &Condvar,
    edges: &Edges<'_>,
    actions: &[Action],
    idx: usize,
    outcome: Result<ActionResult, ExecError>,
) -> Vec<usize> {
    let mut st = state.lock().unwrap();
    st.running -= 1;
    let finished = match outcome {
        Err(e) => {
            st.failed.get_or_insert(e);
            Vec::new()
        }
        Ok(result) => finish(&mut st, edges, actions, idx, result),
    };
    if st.failed.is_some() || st.remaining == 0 || st.running == 0 || is_cancelled() {
        progress.notify_all();
    } else if st.ready.len() == 1 {
        progress.notify_one();
    } else if st.ready.len() > 1 {
        progress.notify_all();
    }
    finished
}

/// Record a finished action — a real result or a synthesized skip — and settle
/// its dependents iteratively.
fn finish(
    st: &mut SchedState,
    edges: &Edges<'_>,
    actions: &[Action],
    idx: usize,
    result: ActionResult,
) -> Vec<usize> {
    let mut finished = Vec::new();
    let mut stack = vec![(idx, result)];
    while let Some((i, result)) = stack.pop() {
        let doom = if result.success() {
            None
        } else {
            Some(
                result
                    .skipped_dependency
                    .clone()
                    .unwrap_or_else(|| actions[i].name().to_owned()),
            )
        };
        st.results[i] = Some(result);
        st.remaining -= 1;
        finished.push(i);
        for &dep in &edges.dependents[i] {
            if let Some(root) = &doom {
                st.doomed[dep].get_or_insert_with(|| root.clone());
            }
            st.pending[dep] -= 1;
            if st.pending[dep] == 0 {
                match st.doomed[dep].clone() {
                    Some(root) => stack.push((dep, ActionResult::skipped(root))),
                    None => st.push_ready(dep, edges),
                }
            }
        }
    }
    finished
}

/// Return a copy of `action` with every [`InputSource::Output`] resolved to
/// the concrete blob produced earlier in the run.
fn resolve_action(
    action: &Action,
    by_name: &HashMap<&str, usize>,
    results: &[Option<ActionResult>],
) -> Result<Action, ExecError> {
    let mut resolved = action.clone();
    resolved
        .resolve_outputs_with(|producer, name| {
            let &p = by_name.get(producer)?;
            results[p].as_ref()?.outputs.get(name).copied()
        })
        .map_err(ExecError::InvalidAction)?;
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anneal_action::ExecutionMode;
    use std::collections::BTreeMap;

    struct RecordingExec {
        order: Mutex<Vec<String>>,
    }

    impl Executor for RecordingExec {
        fn execute(&self, action: &Action) -> Result<ActionResult, ExecError> {
            self.order.lock().unwrap().push(action.name().to_owned());
            let mut outputs = BTreeMap::new();
            for name in action.outputs().keys() {
                outputs.insert(name.clone(), Digest::of(action.name().as_bytes()));
            }
            Ok(ActionResult {
                exit_code: 0,
                test_exit_code: None,
                outputs,
                cache_hit: false,
                remote_cache_hit: false,
                provenance: None,
                skipped_dependency: None,
                failure_output: None,
            })
        }
    }

    fn dummy(name: &str) -> anneal_action::ActionBuilder {
        Action::builder(name, ["/bin/true".to_owned()]).mode(ExecutionMode::Permeable)
    }

    #[test]
    fn prioritizes_critical_path_then_fan_out_then_fifo() {
        // Independent leaves listed first, followed by a 3-node chain and a 2-fanout producer.
        let leaf0 = dummy("leaf0").build();
        let leaf1 = dummy("leaf1").build();
        let fan_root = dummy("fan_root").output("o", "o").build();
        let fan_a = dummy("fan_a")
            .dependency_input("i", "i", "fan_root", "o")
            .build();
        let fan_b = dummy("fan_b")
            .dependency_input("i", "i", "fan_root", "o")
            .build();
        let chain_root = dummy("chain_root").output("o", "o").build();
        let chain_mid = dummy("chain_mid")
            .dependency_input("i", "i", "chain_root", "o")
            .output("o", "o")
            .build();
        let chain_leaf = dummy("chain_leaf")
            .dependency_input("i", "i", "chain_mid", "o")
            .build();

        let actions = vec![
            leaf0, leaf1, fan_root, fan_a, fan_b, chain_root, chain_mid, chain_leaf,
        ];
        let exec = RecordingExec {
            order: Mutex::new(Vec::new()),
        };
        let results = run_graph_with_seed(&exec, 1, &actions, None, None, 0).unwrap();
        assert_eq!(results.len(), actions.len());
        let order = exec.order.into_inner().unwrap();
        // chain_root (depth 2) runs first, then chain_mid (depth 1, fanout 1)
        // vs fan_root (depth 1, fanout 2) -> fan_root wins on fanout!
        assert_eq!(order[0], "chain_root", "{order:?}");
        assert_eq!(order[1], "fan_root", "{order:?}");
        assert_eq!(order[2], "chain_mid", "{order:?}");
        // Among the remaining 0-depth leaves, FIFO input order holds when seed == 0: leaf0 before leaf1.
        let pos = |name: &str| order.iter().position(|n| n == name).unwrap();
        assert!(pos("leaf0") < pos("leaf1"), "{order:?}");
    }

    #[test]
    fn default_run_graph_spreads_equal_priority_actions_while_preserving_critical_path() {
        // 8 independent equal-priority roots plus one 2-step chain.
        let mut actions: Vec<Action> = (0..8).map(|i| dummy(&format!("m{i}")).build()).collect();
        actions.push(dummy("chain_root").output("o", "o").build());
        actions.push(
            dummy("chain_leaf")
                .dependency_input("i", "i", "chain_root", "o")
                .build(),
        );

        let mut first_leaves = std::collections::BTreeSet::new();
        for _ in 0..8 {
            let exec = RecordingExec {
                order: Mutex::new(Vec::new()),
            };
            let results = run_graph(&exec, 1, &actions, None, None).unwrap();
            assert_eq!(results.len(), actions.len());
            let order = exec.order.into_inner().unwrap();
            // Critical path always beats equal-priority leaves regardless of tie-break seed.
            assert_eq!(order[0], "chain_root", "{order:?}");
            first_leaves.insert(order[1].clone());
        }
        assert!(
            first_leaves.len() > 1,
            "expected equal-priority tie-breaking to vary across runs, got {first_leaves:?}"
        );
    }

    #[test]
    fn in_flight_probe_defers_claimed_work_and_falls_back_to_highest_priority() {
        let chain_root = dummy("chain_root").output("o", "o").build();
        let chain_leaf = dummy("chain_leaf")
            .dependency_input("i", "i", "chain_root", "o")
            .build();
        let leaf = dummy("leaf").build();
        let actions = vec![chain_root, chain_leaf, leaf];

        // When chain_root is claimed by a peer, the worker runs the unclaimed
        // leaf first instead of idling, then returns to chain_root -> chain_leaf.
        let exec = RecordingExec {
            order: Mutex::new(Vec::new()),
        };
        let results = run_graph_with_seed(
            &exec,
            1,
            &actions,
            None,
            Some(&|a: &Action| a.name() == "chain_root"),
            0,
        )
        .unwrap();
        assert_eq!(results.len(), actions.len());
        assert_eq!(
            exec.order.into_inner().unwrap(),
            vec!["leaf", "chain_root", "chain_leaf"]
        );

        // When every ready action is claimed, the scheduler falls back to the
        // highest-priority action (chain_root) instead of starving or inverting.
        let exec_all = RecordingExec {
            order: Mutex::new(Vec::new()),
        };
        let results_all =
            run_graph_with_seed(&exec_all, 1, &actions, None, Some(&|_| true), 0).unwrap();
        assert_eq!(results_all.len(), actions.len());
        let order_all = exec_all.order.into_inner().unwrap();
        assert_eq!(order_all[0], "chain_root", "{order_all:?}");
    }

    #[test]
    fn critical_depth_handles_cycles_without_panicking() {
        let a = dummy("a")
            .dependency_input("x", "x", "b", "o")
            .output("o", "o")
            .build();
        let b = dummy("b")
            .dependency_input("x", "x", "a", "o")
            .output("o", "o")
            .build();
        let exec = RecordingExec {
            order: Mutex::new(Vec::new()),
        };
        let err = run_graph(&exec, 2, &[a, b], None, None).unwrap_err();
        assert!(matches!(err, ExecError::DependencyCycle));
    }
}
