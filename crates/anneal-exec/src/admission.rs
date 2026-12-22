//! Cache assurance is an additional filter. It never grants a capability,
//! enables a non-cacheable action, or replaces sandbox and provenance checks.
use crate::LocalExecutor;
use anneal_action::{action_family_digest, Action, ArtifactKind, CachePolicy, ExecutionMode};
use anneal_core::Digest;
use anneal_store::{
    assurance::{Assurance, Minimum},
    StoredResult,
};
use std::collections::{BTreeMap, HashSet};
use std::io;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Admission {
    pub local: Minimum,
    pub remote: Minimum,
    pub sample_percent: u8,
    pub quarantine_family: bool,
}

impl Default for Admission {
    fn default() -> Self {
        Self {
            local: Minimum::Declared,
            remote: Minimum::Declared,
            sample_percent: 0,
            quarantine_family: false,
        }
    }
}

impl std::fmt::Display for Admission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "local={},remote={},sample={},family={}",
            self.local.as_str(),
            self.remote.as_str(),
            self.sample_percent,
            self.quarantine_family
        )
    }
}
impl Admission {
    /// Keep existing default verification baselines valid.
    pub fn fingerprint(&self) -> String {
        if *self == Self::default() {
            String::new()
        } else {
            format!("/admission-v1/{self}")
        }
    }
}
impl LocalExecutor {
    /// Called on the effective, resolved action. A rule's name alone conveys
    /// no trust. Only executor-owned transforms get the controlled grade.
    pub fn assurance(
        &self,
        action: &Action,
        key: &Digest,
        result: &StoredResult,
    ) -> io::Result<Assurance> {
        use Assurance::*;
        if !matches!(action.execution_mode(), ExecutionMode::Sealed)
            || action.cache_policy() == CachePolicy::NonCacheable
        {
            return Ok(Unclassified);
        }
        if matches!(action.cache_policy(), CachePolicy::FixedOutput { .. }) {
            return Ok(Pinned);
        }
        if !self.deterministic_cache_eligible(action) {
            return Ok(Unclassified);
        }
        if self.blocked(action, key)? {
            return Ok(Quarantined);
        }
        if action.oci_spec().is_some() || action.zip_extract_spec().is_some() {
            return Ok(Controlled);
        }
        if self.store().actions().is_validated(key, result)? {
            Ok(Validated)
        } else {
            Ok(Declared)
        }
    }

    pub(crate) fn blocked(&self, action: &Action, key: &Digest) -> io::Result<bool> {
        let cache = self.store().actions();
        Ok(cache.is_quarantined(key)?
            || (self.admission_policy().quarantine_family
                && cache.family_quarantined(&action_family_digest(action))?))
    }

    /// Evidence binds the expected digest map. Verify the actual bytes
    /// independently, including files referenced by a tree manifest.
    pub(crate) fn verify_artifact(&self, digest: &Digest, kind: ArtifactKind) -> io::Result<()> {
        if kind != ArtifactKind::Tree {
            return self.cas().verify_blob(digest);
        }
        anneal_snapshot::tree::verify_all_blobs(self.cas(), digest)
    }

    // Hash each candidate before declaring a hit. A damaged object stays
    // unreachable until a verified put atomically replaces it. Retain the
    // old action record to detect genuine divergence on recomputation.
    pub(crate) fn outputs_present(
        &self,
        action: &Action,
        outputs: &BTreeMap<String, Digest>,
    ) -> io::Result<bool> {
        for (kind, digest) in distinct_outputs(action, outputs) {
            let valid = match kind {
                ArtifactKind::Tree => anneal_snapshot::tree::has_all_blobs(self.cas(), digest)?,
                ArtifactKind::File | ArtifactKind::Executable => self.cas().has_verified(digest)?,
            };
            if !valid {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(crate) fn verify_outputs(
        &self,
        action: &Action,
        outputs: &BTreeMap<String, Digest>,
    ) -> io::Result<()> {
        for (kind, digest) in distinct_outputs(action, outputs) {
            self.verify_artifact(digest, kind)?;
        }
        Ok(())
    }

    pub(crate) fn admits(
        &self,
        action: &Action,
        key: &Digest,
        result: &StoredResult,
        remote: bool,
    ) -> io::Result<bool> {
        let admission = self.admission_policy();
        if admission.local == Minimum::Declared
            && (!remote || admission.remote == Minimum::Declared)
        {
            return Ok(true);
        }
        let level = self.assurance(action, key, result)?;
        Ok(admission.local.allows(level) && (!remote || admission.remote.allows(level)))
    }
}

// Deduplicate only within one check. Identical file and executable outputs
// share one blob. A tree using the same digest must also verify its children.
fn distinct_outputs<'a>(
    action: &'a Action,
    outputs: &'a BTreeMap<String, Digest>,
) -> impl Iterator<Item = (ArtifactKind, &'a Digest)> {
    let mut seen = HashSet::new();
    outputs.iter().filter_map(move |(name, digest)| {
        let kind = action.output_kind(name);
        (outputs.len() == 1 || seen.insert((kind == ArtifactKind::Tree, digest)))
            .then_some((kind, digest))
    })
}
