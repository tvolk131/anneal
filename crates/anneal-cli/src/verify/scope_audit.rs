//! Compare scope against observations from full analysis and identities of
//! every demanded action, including transitive producers. Never narrow a plan.
use super::*;

#[derive(Serialize)]
pub(super) struct Outcome {
    pub checked_steps: usize,
    pub reason: Option<String>,
    missing_readers: BTreeSet<Step>,
    changed_outside_scope: BTreeSet<Step>,
    removed: BTreeSet<Step>,
}

pub(super) struct Observations {
    changes: Vec<PathBuf>,
    affected: BTreeSet<Label>,
    fallback: BTreeSet<PathBuf>,
}

impl Observations {
    pub fn new(changes: &[PathBuf]) -> Self {
        Self {
            changes: changes.to_vec(),
            affected: BTreeSet::new(),
            fallback: BTreeSet::new(),
        }
    }

    pub fn observe(&mut self, graph: &anneal_analysis::ActionGraph) {
        if self.changes.is_empty() {
            return;
        }
        let owners = graph.source_index().owners_of_changes(&self.changes);
        self.affected
            .extend(owners.affected.into_iter().map(|l| l.base()));
        self.fallback.extend(owners.fallback);
    }
}

impl Demand {
    pub(super) fn step_identities(&mut self, steps: &BTreeSet<Step>) -> BTreeMap<Step, String> {
        let mut ids: BTreeMap<_, _> = steps
            .iter()
            .map(|s| (s.clone(), DigestHasher::new()))
            .collect();
        for (name, action) in &self.actions {
            let digest = self
                .digests
                .entry(name.clone())
                .or_insert_with(|| action_digest(action));
            for step in &self.requested_by[name] {
                let h = ids
                    .get_mut(step)
                    .expect("action requested by a planned step");
                h.update(&(name.len() as u64).to_le_bytes());
                h.update(name.as_bytes());
                h.update(digest.as_bytes());
            }
        }
        ids.into_iter()
            .map(|(step, h)| (step, h.finalize().to_hex()))
            .collect()
    }
}

pub(super) fn compare(
    demand: &mut Demand,
    full: &Scope,
    scope: &Scope,
    baseline: Result<&[(Step, String)], &'static str>,
) -> Outcome {
    let observed = demand
        .observations
        .take()
        .expect("audit collects observations");
    let mut out = Outcome {
        checked_steps: full.steps.len(),
        reason: baseline.err().map(str::to_owned),
        missing_readers: BTreeSet::new(),
        changed_outside_scope: BTreeSet::new(),
        removed: BTreeSet::new(),
    };
    if let Some(path) = observed.fallback.first() {
        out.reason
            .get_or_insert_with(|| format!("cannot attribute {}", path.display()));
    }
    if !full.unsupported.is_empty() || !demand.empty.is_empty() {
        out.reason
            .get_or_insert_with(|| "full verification has coverage gaps".into());
    }
    for step in full.steps.difference(&scope.steps) {
        if Label::parse(&step.target).is_ok_and(|l| observed.affected.contains(&l.base())) {
            out.missing_readers.insert(step.clone());
        }
    }
    if let Ok(previous) = baseline {
        let current = demand.step_identities(&full.steps);
        let previous: BTreeMap<_, _> = previous.iter().cloned().collect();
        out.removed.extend(
            previous
                .keys()
                .filter(|s| !current.contains_key(*s))
                .cloned(),
        );
        for (step, digest) in current {
            if !scope.steps.contains(&step) && previous.get(&step) != Some(&digest) {
                out.changed_outside_scope.insert(step);
            }
        }
    }
    for (steps, message) in [
        (
            &out.missing_readers,
            "analyzed input reaches an unselected step",
        ),
        (
            &out.changed_outside_scope,
            "action changed outside selection",
        ),
        (&out.removed, "baseline step removed"),
    ] {
        if let Some(step) = steps.first() {
            out.reason
                .get_or_insert_with(|| format!("{message} ({})", step.target));
        }
    }
    out
}
