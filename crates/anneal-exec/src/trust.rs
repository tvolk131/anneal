//! Trust computation (DESIGN.md §2.4, §2.8). The *stored* vocabulary —
//! [`EnforcementGrade`], [`CacheTier`], [`Provenance`] — lives in
//! `anneal-store` (it is what cache entries persist); this module computes a
//! tier from an [`Action`] and its delivered grade, and names the host.

pub use anneal_store::{CacheTier, EnforcementGrade};

use anneal_action::{Action, CachePolicy, ExecutionMode, StateAccess};

/// The executing host platform, for provenance.
pub(crate) fn host_platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

/// Compute the cache tier from an [`Action`] and its host enforcement grade:
///
/// ```text
/// mode != Sealed                            ⇒ None   (uncacheable by fiat)
/// NonCacheable                              ⇒ None   (ditto)
/// FixedOutput                               ⇒ Promotable (pin-verified)
/// incremental Cargo test                    ⇒ at most Local
/// owns state (Mutate or Produce)            ⇒ at most Local
/// network permitted (non-FOD)               ⇒ at most Local
/// Deterministic ∧ Sealed ∧ Enforced         ⇒ Promotable
/// Deterministic ∧ Sealed ∧ grade < Enforced ⇒ Local
/// ```
pub fn compute_tier(action: &Action, grade: EnforcementGrade) -> CacheTier {
    if !matches!(action.execution_mode(), ExecutionMode::Sealed) {
        return CacheTier::None;
    }
    match action.cache_policy() {
        CachePolicy::NonCacheable => CacheTier::None,
        CachePolicy::FixedOutput { .. } => CacheTier::Promotable,
        CachePolicy::Deterministic => {
            // Interleaved mutators (`Mutate`) and phase-separated producers (`Produce`)
            // currently cap at Local; pure `Read` consumers with `Deterministic` can
            // promote under Enforced because their read state keys enter action identity.
            let owns_state = action
                .states()
                .iter()
                .any(|s| matches!(s.access, StateAccess::Mutate | StateAccess::Produce));
            let host_probed = action.toolchains().values().any(|t| t.is_host_probed());
            if owns_state
                || action.allows_network()
                || host_probed
                || crate::test_compile::selected(action)
            {
                CacheTier::Local
            } else if grade == EnforcementGrade::Enforced {
                CacheTier::Promotable
            } else {
                CacheTier::Local
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anneal_core::Digest;

    fn base() -> Action {
        Action::builder("a", vec!["./tool".to_owned()]).build()
    }

    #[test]
    fn deterministic_sealed_promotes_only_under_enforcement() {
        let action = base();
        assert_eq!(
            compute_tier(&action, EnforcementGrade::Enforced),
            CacheTier::Promotable
        );
        assert_eq!(
            compute_tier(&action, EnforcementGrade::LoudBestEffort),
            CacheTier::Local
        );
        assert_eq!(
            compute_tier(&action, EnforcementGrade::Unenforced),
            CacheTier::Local
        );
    }

    #[test]
    fn snapshot_mutation_caps_at_local_even_enforced() {
        let action = Action::builder("a", vec!["./tool".to_owned()])
            .state_mutate(Digest::of(b"k"), vec!["target".into()])
            .build();
        assert_eq!(action.cache_policy(), CachePolicy::Deterministic);
        assert_eq!(
            compute_tier(&action, EnforcementGrade::Enforced),
            CacheTier::Local
        );
    }

    #[test]
    fn network_caps_at_local_but_fixed_output_promotes() {
        let networked = Action::builder("a", vec!["./tool".to_owned()])
            .network(true)
            .build();
        assert_eq!(
            compute_tier(&networked, EnforcementGrade::Enforced),
            CacheTier::Local
        );
        let fod = Action::builder("a", vec!["./tool".to_owned()])
            .output("out", "blob")
            .network(true)
            .fixed_output(Digest::of(b"pin"))
            .build();
        assert_eq!(
            compute_tier(&fod, EnforcementGrade::LoudBestEffort),
            CacheTier::Promotable
        );
    }

    #[test]
    fn uncacheable_shapes_are_tier_none() {
        let consuming = Action::builder("a", vec!["./tool".to_owned()])
            .state_read(Digest::of(b"k"), vec!["target".into()])
            .cache_policy(CachePolicy::NonCacheable)
            .build();
        assert_eq!(
            compute_tier(&consuming, EnforcementGrade::Enforced),
            CacheTier::None
        );
        let native = Action::builder("a", vec!["./tool".to_owned()])
            .state_read(Digest::of(b"k"), vec!["target".into()])
            .mode(ExecutionMode::Native)
            .build();
        assert_eq!(
            compute_tier(&native, EnforcementGrade::Enforced),
            CacheTier::None
        );
        let permeable = Action::builder("a", vec!["./tool".to_owned()])
            .mode(ExecutionMode::Permeable)
            .build();
        assert_eq!(
            compute_tier(&permeable, EnforcementGrade::Enforced),
            CacheTier::None
        );
    }

    #[test]
    fn host_probed_toolchain_caps_at_local_even_enforced() {
        let tc = anneal_action::Toolchain::new(
            "sh",
            "host:sh=/bin/sh",
            vec!["/bin".into()],
            vec!["/bin".into()],
        )
        .unwrap();
        let action = Action::builder("a", vec!["sh".to_owned()])
            .toolchain(tc)
            .build();
        assert_eq!(
            compute_tier(&action, EnforcementGrade::Enforced),
            CacheTier::Local
        );
    }

    #[test]
    fn grade_ordering_supports_floor_checks() {
        assert!(EnforcementGrade::Enforced > EnforcementGrade::LoudBestEffort);
        assert!(EnforcementGrade::LoudBestEffort > EnforcementGrade::Unenforced);
    }

    #[test]
    fn grade_and_tier_round_trip_their_wire_form() {
        for grade in [
            EnforcementGrade::Unenforced,
            EnforcementGrade::LoudBestEffort,
            EnforcementGrade::Enforced,
        ] {
            assert_eq!(EnforcementGrade::parse(grade.as_str()), Some(grade));
        }
        for tier in [CacheTier::None, CacheTier::Local, CacheTier::Promotable] {
            assert_eq!(CacheTier::parse(tier.as_str()), Some(tier));
        }
    }
}
