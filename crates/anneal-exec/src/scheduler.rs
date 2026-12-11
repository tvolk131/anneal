//! Concurrent DAG scheduler for action graphs: derives data and state-producer
//! edges, resolves outputs into downstream inputs, runs ready actions across a
//! bounded worker pool, and cascades skips on failures while letting independent
//! subgraphs complete.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::{Condvar, Mutex};
use std::thread;

use anneal_action::{Action, InputSource, StateAccess};
use anneal_core::Digest;

use crate::error::ExecError;
use crate::executor::{ActionResult, Executor, ProgressFn};

/// The dependency DAG of an action graph, as forward and reverse adjacency by index.
struct Edges {
    /// `deps[i]` = indices `i` depends on (its dependencies must finish before it runs).
    deps: Vec<Vec<usize>>,
    /// `dependents[i]` = indices that depend on `i` (unblocked when `i` finishes).
    dependents: Vec<Vec<usize>>,
}

/// The machine's available parallelism, or 1 if it cannot be determined.
pub(crate) fn default_parallelism() -> usize {
    std::thread::available_parallelism()
        .map(NonZeroUsize::get)
        .unwrap_or(1)
}

/// Execute `actions` concurrently using `executor`, up to `parallelism` workers,
/// invoking `observer` off-lock as each action finishes.
pub(crate) fn run_graph<E: Executor + Sync>(
    executor: &E,
    parallelism: usize,
    actions: &[Action],
    observer: Option<&ProgressFn<'_>>,
) -> Result<Vec<ActionResult>, ExecError> {
    if actions.is_empty() {
        return Ok(Vec::new());
    }
    for action in actions {
        action.validate().map_err(ExecError::InvalidAction)?;
    }
    let edges = build_edges(actions)?;
    let workers = parallelism.min(actions.len()).max(1);

    let state = Mutex::new(SchedState::new(actions.len(), &edges));
    let progress = Condvar::new();

    thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                while let Some((idx, resolved)) = next_task(&state, &progress, actions) {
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
fn build_edges(actions: &[Action]) -> Result<Edges, ExecError> {
    // action name -> index, for resolving data edges.
    let mut by_name: HashMap<&str, usize> = HashMap::with_capacity(actions.len());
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

    Ok(Edges { deps, dependents })
}

/// Mutable scheduler state, guarded by one mutex; workers coordinate via a condvar.
struct SchedState {
    /// Remaining unfinished dependencies per action; an action is ready at 0.
    pending: Vec<usize>,
    /// Indices ready to dispatch (all dependencies finished).
    ready: Vec<usize>,
    /// Producer output → content digest, accumulated as actions complete.
    produced: HashMap<(String, String), Digest>,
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
    fn new(n: usize, edges: &Edges) -> Self {
        let pending: Vec<usize> = edges.deps.iter().map(Vec::len).collect();
        // Seed the ready set with every action that has no dependencies.
        let ready: Vec<usize> = (0..n).filter(|&i| pending[i] == 0).collect();
        SchedState {
            pending,
            ready,
            produced: HashMap::new(),
            results: (0..n).map(|_| None).collect(),
            remaining: n,
            running: 0,
            failed: None,
            doomed: vec![None; n],
        }
    }
}

/// Claim the next ready action under the lock, resolving its [`InputSource::Output`]
/// inputs against outputs produced so far.
fn next_task(
    state: &Mutex<SchedState>,
    progress: &Condvar,
    actions: &[Action],
) -> Option<(usize, Action)> {
    let mut st = state.lock().unwrap();
    loop {
        if st.failed.is_some() || st.remaining == 0 {
            return None;
        }
        if let Some(idx) = st.ready.pop() {
            match resolve_action(&actions[idx], &st.produced) {
                Ok(resolved) => {
                    st.running += 1;
                    return Some((idx, resolved));
                }
                Err(e) => {
                    st.failed.get_or_insert(e);
                    progress.notify_all();
                    return None;
                }
            }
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
    edges: &Edges,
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
    progress.notify_all();
    finished
}

/// Record a finished action — a real result or a synthesized skip — and settle
/// its dependents iteratively.
fn finish(
    st: &mut SchedState,
    edges: &Edges,
    actions: &[Action],
    idx: usize,
    result: ActionResult,
) -> Vec<usize> {
    let mut finished = Vec::new();
    let mut stack = vec![(idx, result)];
    while let Some((i, result)) = stack.pop() {
        for (output_name, digest) in &result.outputs {
            st.produced
                .insert((actions[i].name().to_owned(), output_name.clone()), *digest);
        }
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
                    None => st.ready.push(dep),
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
    produced: &HashMap<(String, String), Digest>,
) -> Result<Action, ExecError> {
    let mut resolved = action.clone();
    resolved
        .resolve_outputs_with(|producer, name| {
            produced
                .get(&(producer.to_owned(), name.to_owned()))
                .copied()
        })
        .map_err(ExecError::InvalidAction)?;
    Ok(resolved)
}
