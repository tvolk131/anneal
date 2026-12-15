//! Replace the second Cargo invocation with the launch Cargo itself chose.
//! The compile command still runs Cargo, with an Anneal runner in place of
//! the native test. Checkpointing runs between capture and sandboxed replay.
use std::io;
use std::path::Path;

use anneal_action::{Action, ArtifactKind, ExecutionMode, InputSource};
use anneal_cas::Cas;

pub(crate) struct Launch {
    pub compile: Vec<String>,
    pub run: Vec<String>,
}

impl Launch {
    pub fn plan(cas: &Cas, test: &Action, wrapper: &Path) -> Option<Self> {
        if test.execution_mode() != ExecutionMode::Sealed
            || test.env().keys().any(|k| {
                matches!(
                    k.as_str(),
                    "CARGO_HOME"
                        | "CARGO_BUILD_TARGET"
                        | "CARGO_TARGET_DIR"
                        | "CARGO_BUILD_TARGET_DIR"
                        | "CARGO_BUILD_BUILD_DIR"
                ) || (k.starts_with("CARGO_TARGET_") && k.ends_with("_RUNNER"))
            })
        {
            return None;
        }
        // Do not override project runners, config includes or cross builds.
        // Check declared bytes before running any guest. Ordinary [env]
        // entries are captured by the runner along with Cargo's own values.
        for input in test.inputs().values() {
            let path = input.path.to_str()?;
            if path
                .get(..5)
                .is_some_and(|p| p.eq_ignore_ascii_case(".home"))
                || path.eq_ignore_ascii_case(".cargo")
            {
                return None;
            }
            if path.eq_ignore_ascii_case(".cargo/config")
                || path.eq_ignore_ascii_case(".cargo/config.toml")
            {
                let InputSource::Blob(digest) = input.source else {
                    return None;
                };
                if input.kind == ArtifactKind::Tree {
                    return None;
                }
                let bytes = cas.get(&digest).ok()??;
                let config = std::str::from_utf8(&bytes)
                    .ok()?
                    .parse::<toml::Table>()
                    .ok()?;
                if config
                    .keys()
                    .any(|k| !matches!(k.as_str(), "source" | "registries" | "net" | "env"))
                    || config
                        .get("env")
                        .and_then(|e| e.as_table())
                        .is_some_and(|env| {
                            env.keys().any(|k| {
                                k.starts_with("ANNEAL_")
                                    || k.starts_with("CARGO_")
                                    || k.starts_with("RUSTC")
                            })
                        })
                {
                    return None;
                }
            }
        }
        let wrapper = crate::rustc_cache::wrapper_guest_path(wrapper);
        let wrapper = wrapper.to_str()?;
        let args = test.command();
        let split = args.iter().position(|s| s == "--").unwrap_or(args.len());
        let mut compile = args[..split].to_vec();
        if !compile.iter().any(|s| s == "--package")
            || !compile
                .iter()
                .any(|s| matches!(s.as_str(), "--lib" | "--bin" | "--test"))
        {
            return None;
        }
        let quoted = serde_json::to_string(wrapper).ok()?;
        compile.push("--config".into());
        compile.push(format!(
            "target.'cfg(all())'.runner=[{quoted}, '--anneal-capture-test']"
        ));
        let mut run = vec![wrapper.to_owned(), "--anneal-run-test".into()];
        run.extend_from_slice(args.get(split + 1..).unwrap_or_default());
        Some(Self { compile, run })
    }

    pub fn verify_capture(tmp: &Path) -> io::Result<()> {
        if tmp
            .join(".anneal-test-launch")
            .symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() > 0)
        {
            Ok(())
        } else {
            Err(io::Error::other(
                "Cargo did not capture the selected test launch",
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_launch_keeps_case_arguments_separate_and_respects_project_config() {
        let temp = tempfile::tempdir().unwrap();
        let store = anneal_store::Store::open(temp.path().join("store")).unwrap();
        let cas = store.cas();
        let plan = |config: &str, key: &str| {
            let rust = anneal_action::Toolchain::new(
                "rust",
                "pinned",
                vec!["/bin".into()],
                vec!["/bin".into()],
            )
            .unwrap();
            let test = Action::builder(
                "selected",
                [
                    "cargo",
                    "test",
                    "--package",
                    "app",
                    "--lib",
                    "--",
                    "--exact",
                    "a::case name",
                ],
            )
            .toolchain(rust)
            .source_input(
                "config",
                ".cargo/config.toml",
                cas.put(config.as_bytes()).unwrap(),
            )
            .env(key, "custom")
            .test_action()
            .build();
            Launch::plan(cas, &test, Path::new("/path with spaces/wrapper"))
        };
        let native = plan("[env]\nBUILD_TAG = 'test'", "OTHER").unwrap();
        assert_eq!(&native.run[2..], &["--exact", "a::case name"]);
        assert!(!native.compile.iter().any(|a| a == "--exact"));
        let config: toml::Table = native.compile.last().unwrap().parse().unwrap();
        assert_eq!(
            config["target"]["cfg(all())"]["runner"][0].as_str(),
            Some(native.run[0].as_str())
        );
        for config in [
            "include = ['other.toml']",
            "[target.'cfg(unix)']\nrunner = 'runner'",
            "[build]\ntarget = 'custom'",
            "[env]\nCARGO_HOME = 'other'",
            "[broken",
        ] {
            assert!(plan(config, "OTHER").is_none(), "{config}");
        }
        for key in [
            "CARGO_TARGET_DIR",
            "CARGO_HOME",
            "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER",
        ] {
            assert!(plan("", key).is_none(), "{key}");
        }
        assert!(Launch::verify_capture(temp.path()).is_err());
    }
}
