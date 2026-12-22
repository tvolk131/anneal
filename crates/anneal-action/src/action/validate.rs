//! Path, name, and environment validators for [`Action`] specifications.

use std::collections::BTreeMap;
use std::path::{Component, Path};

use super::{ActionError, Input, InputSource, Toolchain};

pub(super) fn validate_logical_name(kind: &str, name: &str) -> Result<(), ActionError> {
    if name.is_empty() || name.chars().any(char::is_whitespace) || name.contains('\0') {
        return Err(ActionError::new(format!("{kind} {name:?} is invalid")));
    }
    Ok(())
}

/// Workspace scans use a source's exact relative path as its map key.
/// A space in that path is data, not a separator. Keep symbolic names
/// (and references to produced outputs) on the usual stricter grammar.
pub(super) fn validate_input(name: &str, input: &Input) -> Result<(), ActionError> {
    if matches!(input.source, InputSource::Blob(_)) && input.path.to_str() == Some(name) {
        if name
            .chars()
            .any(|c| c == '\0' || (c != ' ' && c.is_whitespace()))
        {
            return Err(ActionError::new(format!("input name {name:?} is invalid")));
        }
    } else {
        validate_logical_name("input name", name)?;
    }
    validate_relative_path("input path", &input.path, false)
}

pub(super) fn validate_action_name(name: &str) -> Result<(), ActionError> {
    if name.is_empty() || name.contains('\0') {
        return Err(ActionError::new(format!("action name {name:?} is invalid")));
    }
    Ok(())
}

pub(super) fn validate_relative_path(
    kind: &str,
    path: &Path,
    allow_dot: bool,
) -> Result<(), ActionError> {
    if path.as_os_str().is_empty() {
        return Err(ActionError::new(format!("{kind} must not be empty")));
    }
    if path == Path::new(".") {
        return if allow_dot {
            Ok(())
        } else {
            Err(ActionError::new(format!("{kind} `.` is not allowed")))
        };
    }
    if path.is_absolute() {
        return Err(ActionError::new(format!(
            "{kind} `{}` must be relative",
            path.display()
        )));
    }
    for component in path.components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir => {
                return Err(ActionError::new(format!(
                    "{kind} `{}` must not contain `.` components",
                    path.display()
                )));
            }
            Component::ParentDir => {
                return Err(ActionError::new(format!(
                    "{kind} `{}` must not contain `..` components",
                    path.display()
                )));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(ActionError::new(format!(
                    "{kind} `{}` must not contain a root or drive prefix",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

pub(super) fn validate_executable_path(kind: &str, path: &Path) -> Result<(), ActionError> {
    if path.as_os_str().is_empty() {
        return Err(ActionError::new(format!("{kind} must not be empty")));
    }
    if path.is_absolute() {
        return Err(ActionError::new(format!(
            "{kind} `{}` must be relative or declared as a toolchain root",
            path.display()
        )));
    }
    for component in path.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir => {
                return Err(ActionError::new(format!(
                    "{kind} `{}` must not contain `..` components",
                    path.display()
                )));
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(ActionError::new(format!(
                    "{kind} `{}` must not contain a root or drive prefix",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

pub(super) fn validate_path_env(
    action_name: &str,
    path: &str,
    toolchains: &BTreeMap<String, Toolchain>,
) -> Result<(), ActionError> {
    if path.is_empty() {
        return Err(ActionError::new(format!(
            "sealed action {action_name:?} declares an empty PATH"
        )));
    }
    for entry in std::env::split_paths(path) {
        if entry.as_os_str().is_empty() {
            return Err(ActionError::new(format!(
                "sealed action {action_name:?} declares an empty PATH entry"
            )));
        }
        if entry.is_absolute() {
            if toolchains
                .values()
                .flat_map(Toolchain::read_only_roots)
                .any(|root| entry.starts_with(root))
            {
                continue;
            }
            return Err(ActionError::new(format!(
                "sealed action {action_name:?} PATH entry `{}` is outside declared toolchain roots",
                entry.display()
            )));
        }
        validate_executable_path("sealed action PATH entry", &entry)?;
    }
    Ok(())
}

pub(super) fn validate_host_path(kind: &str, path: &Path) -> Result<(), ActionError> {
    if path.as_os_str().is_empty() {
        return Err(ActionError::new(format!("{kind} must not be empty")));
    }
    if !path.is_absolute() {
        return Err(ActionError::new(format!(
            "{kind} `{}` must be absolute",
            path.display()
        )));
    }
    for component in path.components() {
        match component {
            Component::RootDir | Component::Normal(_) => {}
            Component::CurDir => {
                return Err(ActionError::new(format!(
                    "{kind} `{}` must not contain `.` components",
                    path.display()
                )));
            }
            Component::ParentDir => {
                return Err(ActionError::new(format!(
                    "{kind} `{}` must not contain `..` components",
                    path.display()
                )));
            }
            Component::Prefix(_) => {
                return Err(ActionError::new(format!(
                    "{kind} `{}` must not contain a drive prefix",
                    path.display()
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::super::*;

    fn runtime() -> Toolchain {
        Toolchain::new(
            "runtime",
            "runtime-id",
            vec![PathBuf::from("/nix/store/runtime/bin")],
            vec![PathBuf::from("/nix/store/runtime")],
        )
        .unwrap()
    }

    #[test]
    fn path_composes_from_toolchains_in_insertion_order_deduped() {
        // `b` shares a bin dir with `a`; PATH follows the order toolchains were *added*
        // (not the name-keyed map order), with duplicate dirs dropped. This is the byte-
        // for-byte composition rules used to hand-write, so the change is cache-neutral.
        let a = Toolchain::new(
            "a",
            "a-id",
            vec![PathBuf::from("/nix/store/a/bin")],
            vec![PathBuf::from("/nix/store/a")],
        )
        .unwrap();
        let b = Toolchain::new(
            "b",
            "b-id",
            vec![
                PathBuf::from("/nix/store/b/bin"),
                PathBuf::from("/nix/store/a/bin"),
            ],
            vec![PathBuf::from("/nix/store/b"), PathBuf::from("/nix/store/a")],
        )
        .unwrap();
        // Added b, then a — composition honors that order, not the b-tree (a < b) order.
        let action = Action::builder("t", ["./tool"])
            .toolchain(b)
            .toolchain(a)
            .build();
        assert_eq!(
            action.env().get("PATH").map(String::as_str),
            Some("/nix/store/b/bin:/nix/store/a/bin"),
        );
    }

    #[test]
    fn explicit_path_is_not_overridden_by_toolchain_composition() {
        // A rule (or test) that sets PATH explicitly — e.g. the host PATH for real system
        // commands — keeps it; toolchain composition only fills PATH when it is absent.
        let action = Action::builder("t", ["./tool"])
            .toolchain(runtime())
            .env("PATH", "/custom/bin")
            .build();
        assert_eq!(
            action.env().get("PATH").map(String::as_str),
            Some("/custom/bin"),
        );
    }

    #[test]
    fn no_toolchains_means_no_derived_path() {
        let action = Action::builder("t", ["./tool"]).build();
        assert!(action.env().get("PATH").is_none());
    }

    #[test]
    fn source_paths_allow_literal_spaces_without_relaxing_symbolic_names() {
        let make = |name: &str, path: &str| {
            Action::builder("a", ["./tool"])
                .source_input(name, path, Digest::of(b"asset"))
                .try_build()
        };
        for path in ["logo/Logo Black.ai", "assets/Assembly (ARM).sublime-syntax"] {
            let action = make(path, path).unwrap();
            assert_eq!(action.inputs()[path].path, Path::new(path));
        }
        for path in [
            "../Logo Black.ai",
            "/Logo Black.ai",
            "a\tb",
            "a\nb",
            "a\0b",
            "",
        ] {
            assert!(make(path, path).is_err());
        }
        assert!(make("asset name", "logo.png").is_err());
        assert!(Action::builder("a", ["./tool"])
            .output("bad name", "file")
            .try_build()
            .is_err());
    }

    #[test]
    fn rejects_paths_that_can_escape_the_sandbox() {
        let bad_abs = Action::builder("a", ["./tool"])
            .source_input("in", "/tmp/in", Digest::of(b"in"))
            .try_build()
            .unwrap_err();
        assert!(bad_abs.to_string().contains("must be relative"));

        let bad_parent = Action::builder("a", ["./tool"])
            .output("out", "../out")
            .try_build()
            .unwrap_err();
        assert!(bad_parent.to_string().contains("must not contain `..`"));
    }

    #[test]
    fn input_only_reuse_requires_a_single_mutator_at_the_root() {
        let action = || Action::builder("a", ["./tool"]);
        let key = Digest::of(b"inputs");
        assert!(action().state_mutate(key, vec![]).try_build().is_ok());
        for invalid in [
            action().state_read(key, vec![]),
            action().state_produce(key, vec![]),
            action()
                .working_directory("nested")
                .state_mutate(key, vec![]),
            action()
                .state_read(Digest::of(b"vendor"), vec!["vendor".into()])
                .state_mutate(key, vec![]),
        ] {
            assert!(invalid
                .try_build()
                .unwrap_err()
                .to_string()
                .contains("no paths"));
        }
    }

    #[test]
    fn hermetic_rejects_interleaved_mutation() {
        use anneal_core::{AxisValues, Configuration, ExecMode, Platform};
        let hermetic = Configuration::new(
            Platform::new("host", "host"),
            AxisValues {
                exec_mode: ExecMode::Hermetic,
                ..Default::default()
            },
        );

        // An interleaved mutator is rejected under Hermetic.
        let err = Action::builder("a", ["./tool"])
            .configured(hermetic.clone(), vec![])
            .state_mutate(Digest::of(b"k"), vec!["target".into()])
            .try_build()
            .unwrap_err();
        assert!(err.to_string().contains("Hermetic"));

        // Phase-separated producers and readers remain legal under Hermetic.
        assert!(Action::builder("a", ["./tool"])
            .configured(hermetic.clone(), vec![])
            .state_produce(Digest::of(b"k"), vec!["node_modules".into()])
            .try_build()
            .is_ok());
        assert!(Action::builder("a", ["./tool"])
            .configured(hermetic, vec![])
            .state_read(Digest::of(b"k"), vec!["node_modules".into()])
            .try_build()
            .is_ok());

        // Under Incremental, an action can combine a Read state with a Mutate state!
        assert!(Action::builder("a", ["./tool"])
            .state_read(Digest::of(b"vendor"), vec!["vendor".into()])
            .state_mutate(Digest::of(b"target"), vec!["target".into()])
            .try_build()
            .is_ok());

        // Two owners (Mutate + Produce) on one action are rejected.
        let dup_owner = Action::builder("a", ["./tool"])
            .state_produce(Digest::of(b"a"), vec!["vendor".into()])
            .state_mutate(Digest::of(b"b"), vec!["target".into()])
            .try_build()
            .unwrap_err();
        assert!(dup_owner.to_string().contains("more than one owned"));
    }

    #[test]
    fn rejects_input_output_path_collision() {
        let err = Action::builder("a", ["./tool"])
            .source_input("in", "same", Digest::of(b"in"))
            .output("out", "same")
            .try_build()
            .unwrap_err();
        assert!(err.to_string().contains("both input and output"));
    }

    #[test]
    fn validates_toolchain_paths() {
        Action::builder("a", ["/nix/store/runtime/bin/true"])
            .toolchain(runtime())
            .try_build()
            .unwrap();

        let err = Toolchain::new(
            "rust",
            "id",
            vec![PathBuf::from("relative/bin")],
            Vec::new(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("must be absolute"));
    }

    #[test]
    fn sealed_relative_executable_is_self_contained() {
        Action::builder("a", ["./tool"]).try_build().unwrap();
        Action::builder("a", ["bin/tool"]).try_build().unwrap();

        let err = Action::builder("a", ["../tool"]).try_build().unwrap_err();
        assert!(err.to_string().contains("must not contain `..`"));
    }

    #[test]
    fn sealed_bare_command_requires_a_toolchain_then_derives_path() {
        // A bare (PATH-resolved) command with no toolchain can't resolve — error.
        let no_toolchain = Action::builder("a", ["sh"]).try_build().unwrap_err();
        assert!(no_toolchain.to_string().contains("declares no toolchain"));

        // Declaring a toolchain now suffices: PATH is derived from its bin dirs, so the
        // rule needn't restate it (the boilerplate the derivation removes).
        let derived = Action::builder("a", ["sh"]).toolchain(runtime()).build();
        assert_eq!(
            derived.env().get("PATH").map(String::as_str),
            Some("/nix/store/runtime/bin"),
        );

        // An explicit PATH still works and is left untouched.
        Action::builder("a", ["sh"])
            .toolchain(runtime())
            .env("PATH", "/nix/store/runtime/bin")
            .try_build()
            .unwrap();
    }

    #[test]
    fn sealed_absolute_command_and_path_must_be_declared() {
        let host_command = Action::builder("a", ["/bin/sh"]).try_build().unwrap_err();
        assert!(host_command
            .to_string()
            .contains("outside declared toolchain roots"));

        let host_path = Action::builder("a", ["sh"])
            .toolchain(runtime())
            .env("PATH", "/bin")
            .try_build()
            .unwrap_err();
        assert!(host_path
            .to_string()
            .contains("outside declared toolchain roots"));
    }
}
