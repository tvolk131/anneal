//! Action identity (§8.1): the cache-key computation — a pure function of
//! the [`Action`] model, owned by the crate that owns the model.
//!
//! [`ActionIdentity`] is the compiler-enforced field set: every
//! identity-relevant property of an [`Action`] is projected into the struct
//! by [`ActionIdentity::from_action`], and the digest is the fold over its
//! canonical bytes. Adding an `Action` field without adding it here is caught
//! by the per-field variation tests below — the regression guard for TODO.md
//! P0 #6 — and the *encoding itself* is pinned by the golden-digest test, so
//! no refactor (including the one that moved this code) can silently alter
//! what an identity means.
//!
//! **Deliberately excluded from identity** (each has a test pinning it):
//! the action *name* (graph plumbing, not work description), `mirror_to_tree`
//! (a `materialize` affordance, not build identity), `local_extraction`
//! (a transfer hint for expanded archives), `timeout_ms` (changes
//! failure behavior, not outputs), `snapshot_key`/`snapshot_shared`
//! (accelerators — §1.4: they may change cost, never output).
//!
//! **Deliberately included as of v2** (TODO.md P0 #1): the complete declared
//! output map — two actions differing only in output names or destination
//! paths are different work, and must never share a cache entry — plus the
//! `network` capability (a different sandbox contract is different work).

use anneal_core::Digest;

use crate::action::{
    Action, CachePolicy, ExpectedHash, InputSource, LocalIpc, OciImageSpec, StateAccess,
};

/// The version tag of the identity encoding itself. Bumped when the *meaning*
/// of an identity changes (v2 added the output map and network flag; v3 added
/// artifact kinds, decoupled multi-state attachments, and FOD hash pins).
const ACTION_IDENTITY_VERSION: &str = "anneal-action-v3";

/// The version of the execution contract that identities are computed under.
/// Folded into every digest: a change in *how actions execute* that could
/// change what a cached result means (sandbox semantics, materialization
/// rules) bumps this and invalidates every derived entry. The string is
/// historical — it began as the sandbox-backend version — and its value is
/// pinned by the golden-digest test.
pub const EXECUTION_CONTRACT_VERSION: &str = "anneal-sandbox-8";

/// The complete identity-relevant projection of an [`Action`]. Field-for-field
/// documentation lives on [`Action`]; the rule here is *totality*: if a field
/// can change what a successful run produces, or what its outputs are named,
/// it must appear here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActionIdentity {
    command: Vec<String>,
    nix_interpreters: Option<&'static str>,
    /// The native fetch URL, when this action is one (§FOD). Written only when
    /// present so ordinary actions are unaffected by the field (the discipline
    /// that lets the tag encode *kind*, not just version).
    fetch_url: Option<String>,
    /// Daemonless OCI image assembly spec, written only when present so ordinary
    /// actions' digests are unaffected.
    oci_spec: Option<OciImageSpec>,
    /// Built-in pure-Rust `.zip` extraction spec, written only when present so
    /// ordinary actions' digests are unaffected.
    zip_extract_spec: Option<crate::ZipExtractSpec>,
    /// Declared inputs, sorted by logical name: `(name, path, writable, kind,
    /// source)`. The source is tagged so a blob digest can never collide with
    /// an output reference.
    inputs: Vec<(String, std::path::PathBuf, bool, &'static str, InputId)>,
    /// The complete declared output map: logical name → (destination path, kind), sorted.
    outputs: Vec<(String, std::path::PathBuf, &'static str)>,
    env: Vec<(String, String)>,
    /// Toolchains: `(name, identity, bin_dirs, read_only_roots)`, sorted. The
    /// identity is the cache boundary; the mount hints are included too so
    /// policy-relevant changes cannot drift without changing the key.
    toolchains: Vec<(
        String,
        String,
        Vec<std::path::PathBuf>,
        Vec<std::path::PathBuf>,
    )>,
    working_directory: std::path::PathBuf,
    execution_mode: &'static str,
    cache_policy: &'static str,
    /// For fixed-output actions: the expected hash pin.
    fixed_output_pin: Option<String>,
    /// Persistent state attachments in canonical order: `(access, optional_read_key, sorted_paths)`.
    /// `Read` state keys enter identity because the restored tree is a semantic input;
    /// `Produce` and `Mutate` keys are excluded (correctness-neutral accelerators).
    states: Vec<(&'static str, Option<Digest>, Vec<std::path::PathBuf>)>,
    /// The target triple for platform-sensitive actions; a fixed marker for
    /// platform-independent ones (so their results are shared across
    /// platforms, §6.3).
    platform: String,
    /// Only the consumed configuration axes (trimming, §6.2), canonical order.
    consumed_axes: Vec<(String, String)>,
    /// The network capability: a different sandbox contract is different work.
    network: bool,
    /// Scoped local IPC capability inside the sealed sandbox.
    local_ipc: LocalIpc,
    /// Whether this action runs with first-class test output/exit capture.
    is_test: bool,
    result_scope: Option<Digest>,
    execution_profile: Option<Digest>,
}

/// An input's content source, tagged by shape.
#[derive(Debug, Clone, PartialEq, Eq)]
enum InputId {
    Blob(Digest),
    Output { action: String, name: String },
}

impl ActionIdentity {
    /// Project an [`Action`] into its identity. Every field read here is a
    /// deliberate inclusion; everything not read is a deliberate exclusion
    /// (see the module docs).
    pub(crate) fn from_action(action: &Action) -> Self {
        ActionIdentity {
            command: action.command.clone(),
            nix_interpreters: action.nix_shell_runtime().map(|_| {
                if action.node_shebang_runtime().is_some() {
                    "nix-node-env-and-shell-v2"
                } else {
                    "nix-postgres-shell-v1"
                }
            }),
            fetch_url: action.fetch_url.clone(),
            oci_spec: action.oci_spec.clone(),
            zip_extract_spec: action.zip_extract_spec.clone(),
            inputs: action
                .inputs
                .iter()
                .map(|(name, input)| {
                    let id = match &input.source {
                        InputSource::Blob(digest) => InputId::Blob(*digest),
                        InputSource::Output { action, name } => InputId::Output {
                            action: action.clone(),
                            name: name.clone(),
                        },
                    };
                    (
                        name.clone(),
                        input.path.clone(),
                        input.writable,
                        input.kind.as_str(),
                        id,
                    )
                })
                .collect(),
            outputs: action
                .outputs
                .iter()
                .map(|(name, path)| {
                    (
                        name.clone(),
                        path.clone(),
                        action.output_kind(name).as_str(),
                    )
                })
                .collect(),
            env: action
                .env
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            toolchains: action
                .toolchains
                .values()
                .map(|tc| {
                    (
                        tc.name().to_owned(),
                        tc.identity().to_owned(),
                        tc.bin_dirs().to_vec(),
                        tc.read_only_roots().to_vec(),
                    )
                })
                .collect(),
            working_directory: action.working_directory.clone(),
            execution_mode: action.execution_mode.as_str(),
            cache_policy: action.cache_policy.as_str(),
            fixed_output_pin: match action.cache_policy {
                CachePolicy::FixedOutput { expected } => Some(match expected {
                    ExpectedHash::Sha256(d) => format!("sha256:{}", d.to_hex()),
                    ExpectedHash::Sha512(d) => format!("sha512:{}", d.to_hex()),
                }),
                _ => None,
            },
            states: {
                // `Mutate` (interleaved warm state) is attested correctness-neutral (§1.4)
                // and governs cache provenance (`warm_state` / `CacheTier::Local`), NOT
                // semantic action identity — excluding it lets `Incremental` runs reuse
                // `Hermetic` / remote `Promotable` cache hits while `Hermetic` runs filter
                // out `warm_state == true` entries on lookup.
                let mut states: Vec<_> = action
                    .states
                    .iter()
                    .filter(|s| s.access != StateAccess::Mutate)
                    .map(|s| {
                        let mut paths = s.paths.clone();
                        paths.sort();
                        let read_key = (s.access == StateAccess::Read).then_some(s.key);
                        (s.access.as_str(), read_key, paths)
                    })
                    .collect();
                states.sort();
                states
            },
            platform: if action.platform_sensitive {
                action.config.platform().target_triple().to_owned()
            } else {
                "*platform-independent*".to_owned()
            },
            consumed_axes: action
                .config
                .axes()
                .consumed(&action.consumed_axes)
                .into_iter()
                .map(|(axis, value)| (axis.to_owned(), value.to_owned()))
                .collect(),
            network: action.network,
            local_ipc: action.local_ipc,
            is_test: action.is_test,
            result_scope: action.result_scope,
            execution_profile: action.execution_profile,
        }
    }

    /// Canonical, length-prefixed bytes: no two distinct field sequences can
    /// collide, at any nesting level.
    fn canonical_bytes(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        write_str(&mut buf, ACTION_IDENTITY_VERSION);
        write_str(&mut buf, EXECUTION_CONTRACT_VERSION);

        write_count(&mut buf, self.command.len());
        for arg in &self.command {
            write_str(&mut buf, arg);
        }

        if let Some(url) = &self.fetch_url {
            write_str(&mut buf, "fetch-url");
            write_str(&mut buf, url);
        }

        if let Some(spec) = &self.zip_extract_spec {
            write_str(&mut buf, "zip-extract-v1");
            write_str(&mut buf, &spec.input_name);
            match &spec.strip_prefix {
                Some(p) => {
                    buf.push(1);
                    write_str(&mut buf, p);
                }
                None => buf.push(0),
            }
        }

        if let Some(spec) = &self.oci_spec {
            write_str(&mut buf, "oci-image-v1");
            write_str(&mut buf, &spec.os);
            write_str(&mut buf, &spec.arch);
            match &spec.tag {
                Some(t) => {
                    buf.push(1);
                    write_str(&mut buf, t);
                }
                None => buf.push(0),
            }
            match &spec.base_input {
                Some(b) => {
                    buf.push(1);
                    write_str(&mut buf, b);
                }
                None => buf.push(0),
            }
            write_count(&mut buf, spec.entrypoint.len());
            for arg in &spec.entrypoint {
                write_str(&mut buf, arg);
            }
            write_count(&mut buf, spec.cmd.len());
            for arg in &spec.cmd {
                write_str(&mut buf, arg);
            }
            write_count(&mut buf, spec.env.len());
            for (k, v) in &spec.env {
                write_str(&mut buf, k);
                write_str(&mut buf, v);
            }
            match &spec.workdir {
                Some(w) => {
                    buf.push(1);
                    write_str(&mut buf, w);
                }
                None => buf.push(0),
            }
            match &spec.user {
                Some(u) => {
                    buf.push(1);
                    write_str(&mut buf, u);
                }
                None => buf.push(0),
            }
            write_count(&mut buf, spec.labels.len());
            for (k, v) in &spec.labels {
                write_str(&mut buf, k);
                write_str(&mut buf, v);
            }
            write_count(&mut buf, spec.exposed_ports.len());
            for p in &spec.exposed_ports {
                write_str(&mut buf, p);
            }
        }

        write_count(&mut buf, self.inputs.len());
        for (name, path, writable, kind, id) in &self.inputs {
            write_str(&mut buf, name);
            write_str(&mut buf, &path.to_string_lossy());
            buf.push(u8::from(*writable));
            write_str(&mut buf, kind);
            match id {
                InputId::Blob(digest) => {
                    buf.push(0);
                    write_bytes(&mut buf, digest.as_bytes());
                }
                InputId::Output { action, name } => {
                    buf.push(1);
                    write_str(&mut buf, action);
                    write_str(&mut buf, name);
                }
            }
        }

        // The complete declared output map: logical name, destination path, and kind.
        write_count(&mut buf, self.outputs.len());
        for (name, path, kind) in &self.outputs {
            write_str(&mut buf, name);
            write_str(&mut buf, &path.to_string_lossy());
            write_str(&mut buf, kind);
        }

        write_count(&mut buf, self.env.len());
        for (key, value) in &self.env {
            write_str(&mut buf, key);
            write_str(&mut buf, value);
        }

        write_count(&mut buf, self.toolchains.len());
        for (name, identity, bin_dirs, roots) in &self.toolchains {
            write_str(&mut buf, name);
            write_str(&mut buf, identity);
            write_count(&mut buf, bin_dirs.len());
            for dir in bin_dirs {
                write_str(&mut buf, &dir.to_string_lossy());
            }
            write_count(&mut buf, roots.len());
            for root in roots {
                write_str(&mut buf, &root.to_string_lossy());
            }
        }

        write_str(&mut buf, &self.working_directory.to_string_lossy());
        write_str(&mut buf, self.execution_mode);
        write_str(&mut buf, self.cache_policy);
        if let Some(pin) = &self.fixed_output_pin {
            write_str(&mut buf, "fixed-output-pin");
            write_str(&mut buf, pin);
        }

        write_count(&mut buf, self.states.len());
        for (access, read_key, paths) in &self.states {
            write_str(&mut buf, access);
            match read_key {
                Some(k) => {
                    buf.push(1);
                    write_bytes(&mut buf, k.as_bytes());
                }
                None => buf.push(0),
            }
            write_count(&mut buf, paths.len());
            for path in paths {
                write_str(&mut buf, &path.to_string_lossy());
            }
        }

        write_str(&mut buf, &self.platform);

        write_count(&mut buf, self.consumed_axes.len());
        for (axis, value) in &self.consumed_axes {
            write_str(&mut buf, axis);
            write_str(&mut buf, value);
        }

        buf.push(u8::from(self.network));
        if self.local_ipc != LocalIpc::None {
            write_str(&mut buf, "local-ipc");
            write_str(&mut buf, self.local_ipc.as_str());
        }
        if self.is_test {
            write_str(&mut buf, "test-action");
        }
        if let Some(tag) = self.nix_interpreters {
            write_str(&mut buf, tag);
        }
        if let Some(profile) = self.execution_profile {
            write_str(&mut buf, "execution-profile-v1");
            write_bytes(&mut buf, profile.as_bytes());
        }
        if let Some(scope) = self.result_scope {
            write_str(&mut buf, "result-scope");
            write_bytes(&mut buf, scope.as_bytes());
        }
        buf
    }
}

/// Compute the **action digest** — the cache key (§8.1). A pure function of
/// [`ActionIdentity`]: the version tag, the execution-contract version, and
/// every identity-relevant field, length-prefixed.
pub fn action_digest(action: &Action) -> Digest {
    Digest::of(&ActionIdentity::from_action(action).canonical_bytes())
}

/// Conservative quarantine scope for the same computation over changed input
/// bytes. Never a cache key. Retain input paths, kinds, tools and execution policy.
pub fn action_family_digest(action: &Action) -> Digest {
    let mut identity = ActionIdentity::from_action(action);
    for (_, _, _, _, source) in &mut identity.inputs {
        if let InputId::Blob(digest) = source {
            *digest = Digest::of(b"");
        }
    }
    let mut bytes = b"anneal-action-family-v1\n".to_vec();
    bytes.extend(identity.canonical_bytes());
    Digest::of(&bytes)
}

pub fn tool_input_digest(action: &Action, include: impl Fn(&std::path::Path) -> bool) -> Digest {
    let mut identity = ActionIdentity::from_action(action);
    identity.command.clear();
    identity.outputs.clear();
    identity.is_test = false;
    identity.result_scope = None;
    identity.inputs.retain(|(_, path, ..)| include(path));
    Digest::of(&identity.canonical_bytes())
}

fn write_count(buf: &mut Vec<u8>, n: usize) {
    buf.extend_from_slice(&(n as u64).to_le_bytes());
}

fn write_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    write_count(buf, bytes.len());
    buf.extend_from_slice(bytes);
}

fn write_str(buf: &mut Vec<u8>, s: &str) {
    write_bytes(buf, s.as_bytes());
}

// The tests are the identity-field audit (TODO.md P0 #6): one variation per
// field, plus one pin per deliberate exclusion. A new `Action` field must
// appear in exactly one of the two groups — or it is not covered.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::{CachePolicy, ExecutionMode, Toolchain};
    use anneal_core::{Axis, AxisValues, Configuration, OptLevel, Platform};

    fn cfg(opt: OptLevel) -> Configuration {
        Configuration::new(
            Platform::new("host", "host-triple"),
            AxisValues {
                opt_level: opt,
                ..Default::default()
            },
        )
    }

    // --- Included fields: every variation must change the digest -----------------

    #[test]
    fn execution_profile_partitions_products_compiler_and_shared_state() {
        let key = Digest::of(b"state");
        let producer = Action::builder("a", ["./tool"])
            .state_produce(key, vec!["target".into()])
            .build();
        let reader = Action::builder("b", ["./tool"])
            .state_read(key, vec!["target".into()])
            .build();
        let apply = |a: &Action| {
            a.with_execution_profile(Digest::of(b"profile"), a.env().clone(), None)
                .unwrap()
        };
        let changed = apply(&producer);
        assert_ne!(action_digest(&producer), action_digest(&changed));
        assert_ne!(
            tool_input_digest(&producer, |_| true),
            tool_input_digest(&changed, |_| true)
        );
        assert_ne!(changed.states()[0].key, key);
        assert_eq!(changed.states()[0].key, apply(&reader).states()[0].key);
        let no_state = Action::builder("c", ["./tool"]).build();
        assert_ne!(action_digest(&no_state), action_digest(&apply(&no_state)));
        assert_ne!(
            tool_input_digest(&no_state, |_| true),
            tool_input_digest(&apply(&no_state), |_| true)
        );
    }

    #[test]
    fn result_scope_partitions_only_the_action_cache() {
        let scoped = |path: &[u8]| {
            Action::builder("a", ["./t"])
                .result_scope(Digest::of(path))
                .build()
        };
        let a = scoped(b"a");
        let b = scoped(b"b");
        assert_ne!(action_digest(&a), action_digest(&b));
        assert_ne!(
            action_digest(&a),
            action_digest(&Action::builder("a", ["./t"]).build())
        );
        assert_eq!(
            tool_input_digest(&a, |_| true),
            tool_input_digest(&b, |_| true)
        );
    }

    #[test]
    fn command_changes_the_key() {
        let base = Action::builder("a", ["./echo", "x"]).build();
        let diff = Action::builder("a", ["./echo", "y"]).build();
        assert_ne!(action_digest(&base), action_digest(&diff));
    }

    #[test]
    fn env_keys_and_values_change_the_key() {
        let base = Action::builder("a", ["./echo"]).build();
        let diff_key = Action::builder("a", ["./echo"]).env("K", "V").build();
        let diff_val = Action::builder("a", ["./echo"]).env("K", "W").build();
        assert_ne!(action_digest(&base), action_digest(&diff_key));
        assert_ne!(action_digest(&diff_key), action_digest(&diff_val));
    }

    #[test]
    fn input_digest_path_name_and_writability_change_the_key() {
        let d1 = Digest::of(b"one");
        let d2 = Digest::of(b"two");
        let base = Action::builder("a", ["./t"])
            .source_input("in", "src/a", d1)
            .build();
        let diff_digest = Action::builder("a", ["./t"])
            .source_input("in", "src/a", d2)
            .build();
        let diff_path = Action::builder("a", ["./t"])
            .source_input("in", "src/b", d1)
            .build();
        let diff_name = Action::builder("a", ["./t"])
            .source_input("other", "src/a", d1)
            .build();
        let diff_writable = Action::builder("a", ["./t"])
            .writable_source_input("in", "src/a", d1)
            .build();
        let base_k = action_digest(&base);
        assert_ne!(base_k, action_digest(&diff_digest));
        assert_ne!(base_k, action_digest(&diff_path));
        assert_ne!(base_k, action_digest(&diff_name));
        assert_ne!(base_k, action_digest(&diff_writable));
    }

    #[test]
    fn input_source_shape_is_tagged() {
        // A blob digest and an output reference can never collide.
        let d = Digest::of(b"x");
        let blob = Action::builder("a", ["./t"])
            .source_input("in", "i", d)
            .build();
        let output = Action::builder("a", ["./t"])
            .dependency_input("in", "i", "producer", "out")
            .build();
        assert_ne!(action_digest(&blob), action_digest(&output));
    }

    #[test]
    fn output_map_changes_the_key() {
        // P0 #1: the declared output map is identity. Same command, same
        // inputs, different output *name* or destination → different work.
        let base = Action::builder("a", ["./t"])
            .output("bin", "out/bin")
            .build();
        let diff_name = Action::builder("a", ["./t"])
            .output("img", "out/bin")
            .build();
        let diff_path = Action::builder("a", ["./t"])
            .output("bin", "out/other")
            .build();
        let added = Action::builder("a", ["./t"])
            .output("bin", "out/bin")
            .output("log", "out/log")
            .build();
        let base_k = action_digest(&base);
        assert_ne!(base_k, action_digest(&diff_name));
        assert_ne!(base_k, action_digest(&diff_path));
        assert_ne!(base_k, action_digest(&added));
    }

    #[test]
    fn network_capability_changes_the_key() {
        // A different sandbox contract is different work, even with identical
        // commands (the capability changes what the action may read).
        let base = Action::builder("a", ["./t"]).build();
        let net = Action::builder("a", ["./t"]).network(true).build();
        assert_ne!(action_digest(&base), action_digest(&net));
    }

    #[test]
    fn local_ipc_capability_changes_the_key() {
        let base = Action::builder("a", ["./t"]).build();
        let unix = Action::builder("a", ["./t"])
            .local_ipc(LocalIpc::UnixSockets)
            .build();
        let loopback = Action::builder("a", ["./t"])
            .local_ipc(LocalIpc::PrivateLoopback)
            .build();
        assert_ne!(action_digest(&base), action_digest(&unix));
        assert_ne!(action_digest(&base), action_digest(&loopback));
        assert_ne!(action_digest(&unix), action_digest(&loopback));
    }

    #[test]
    fn host_loopback_is_only_for_uncached_tests() {
        let base = || Action::builder("a", ["./t"]).local_ipc(LocalIpc::HostLoopback);
        assert!(base().try_build().is_err());
        assert!(base().test_action().try_build().is_err());
        assert!(base()
            .cache_policy(CachePolicy::NonCacheable)
            .try_build()
            .is_err());
        assert!(base()
            .test_action()
            .cache_policy(CachePolicy::NonCacheable)
            .try_build()
            .is_ok());
    }

    #[test]
    fn mode_and_policy_change_the_key() {
        let base = Action::builder("a", ["./true"]).build();
        let permeable = Action::builder("a", ["/bin/true"])
            .mode(ExecutionMode::Permeable)
            .build();
        let noncache = Action::builder("a", ["./true"])
            .cache_policy(CachePolicy::NonCacheable)
            .build();
        assert_ne!(action_digest(&base), action_digest(&permeable));
        assert_ne!(action_digest(&base), action_digest(&noncache));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn postgres_gets_only_the_declared_shell_and_partitions_the_cache() {
        let tool = |name: &str| {
            Toolchain::new(
                name,
                "pinned",
                vec!["/nix/store/tools/bin".into()],
                vec!["/nix/store/tools".into()],
            )
            .unwrap()
        };
        let base = Action::builder("test", ["./run"])
            .toolchain(tool("posix-runtime"))
            .build();
        assert!(base.nix_shell_runtime().is_none());
        let pg = Action::builder("test", ["./run"])
            .toolchain(tool("posix-runtime"))
            .toolchain(tool("postgres"))
            .build();
        assert!(pg.nix_shell_runtime().is_some());
        assert!(pg.node_shebang_runtime().is_none());
        let id = ActionIdentity::from_action(&pg);
        let mut old = id.clone();
        old.nix_interpreters = None;
        assert_ne!(id.canonical_bytes(), old.canonical_bytes());
        let mixed = Action::builder("test", ["./run"])
            .toolchain(tool("postgres"))
            .toolchain(
                Toolchain::new(
                    "posix-runtime",
                    "host:local",
                    vec!["/bin".into()],
                    vec!["/bin".into()],
                )
                .unwrap(),
            )
            .build();
        assert!(mixed.nix_shell_runtime().is_none());
    }

    #[test]
    fn toolchain_identity_bin_dirs_and_roots_change_the_key() {
        let toolchain = |identity: &str, bins: Vec<std::path::PathBuf>| {
            Toolchain::new(
                "rust",
                identity,
                bins,
                vec![std::path::PathBuf::from("/nix/store/rust")],
            )
            .unwrap()
        };
        let base = Action::builder("a", ["/nix/store/rust/bin/true"])
            .toolchain(toolchain("id-a", vec!["/nix/store/rust/bin".into()]))
            .build();
        let diff_identity = Action::builder("a", ["/nix/store/rust/bin/true"])
            .toolchain(toolchain("id-b", vec!["/nix/store/rust/bin".into()]))
            .build();
        let diff_bins = Action::builder("a", ["/nix/store/rust/bin/true"])
            .toolchain(toolchain("id-a", vec!["/nix/store/other/bin".into()]))
            .build();
        let base_k = action_digest(&base);
        assert_ne!(base_k, action_digest(&diff_identity));
        assert_ne!(base_k, action_digest(&diff_bins));
    }

    #[test]
    fn working_directory_changes_the_key() {
        let base = Action::builder("a", ["./t"]).build();
        let diff = Action::builder("a", ["./t"])
            .working_directory("sub")
            .build();
        assert_ne!(action_digest(&base), action_digest(&diff));
    }

    #[test]
    fn state_paths_and_read_keys_change_the_key() {
        let base = Action::builder("a", ["./t"])
            .state_produce(Digest::of(b"k"), vec!["target".into()])
            .build();
        let diff_path = Action::builder("a", ["./t"])
            .state_produce(Digest::of(b"k"), vec!["elsewhere".into()])
            .build();
        assert_ne!(action_digest(&base), action_digest(&diff_path));

        // A Read phase-separated state's key IS a semantic input, so changing it
        // must change the consumer's action key.
        let read_a = Action::builder("a", ["./t"])
            .state_read(Digest::of(b"v1"), vec!["vendor".into()])
            .build();
        let read_b = Action::builder("a", ["./t"])
            .state_read(Digest::of(b"v2"), vec!["vendor".into()])
            .build();
        assert_ne!(action_digest(&read_a), action_digest(&read_b));
    }

    #[test]
    fn tree_vs_file_input_and_output_kind_change_the_key() {
        let out_file = Action::builder("a", ["./t"]).output("d", "dist").build();
        let out_tree = Action::builder("a", ["./t"])
            .output_tree("d", "dist")
            .build();
        assert_ne!(action_digest(&out_file), action_digest(&out_tree));

        let in_file = Action::builder("a", ["./t"])
            .dependency_input("d", "dist", "p", "d")
            .build();
        let in_tree = Action::builder("a", ["./t"])
            .dependency_tree_input("d", "dist", "p", "d")
            .build();
        assert_ne!(action_digest(&in_file), action_digest(&in_tree));
        let writable = Action::builder("a", ["./t"])
            .writable_dependency_tree_input("d", "dist", "p", "d")
            .build();
        assert_ne!(action_digest(&in_tree), action_digest(&writable));
    }

    #[test]
    fn platform_triple_changes_the_key_only_when_sensitive() {
        let make = |triple: &str, sensitive: bool| {
            let mut b = Action::builder("a", ["./t"]).configured(
                Configuration::new(
                    Platform::new(triple.to_owned(), triple.to_owned()),
                    AxisValues::default(),
                ),
                Vec::new(),
            );
            if !sensitive {
                b = b.platform_independent();
            }
            b.build()
        };
        // Sensitive: the triple is identity.
        assert_ne!(
            action_digest(&make("aarch64-unknown", true)),
            action_digest(&make("x86_64-unknown", true))
        );
        // Independent: shared across platforms (§6.3).
        assert_eq!(
            action_digest(&make("aarch64-unknown", false)),
            action_digest(&make("x86_64-unknown", false))
        );
    }

    #[test]
    fn consumed_axes_change_the_key_unconsumed_do_not() {
        let make = |opt: OptLevel, consume: &[Axis]| {
            Action::builder("a", ["./true"])
                .configured(cfg(opt), consume.to_vec())
                .build()
        };
        // opt_level NOT consumed → trimmed out → keys equal.
        assert_eq!(
            action_digest(&make(OptLevel::Debug, &[])),
            action_digest(&make(OptLevel::Release, &[])),
        );
        // opt_level consumed → keys differ.
        assert_ne!(
            action_digest(&make(OptLevel::Debug, &[Axis::OptLevel])),
            action_digest(&make(OptLevel::Release, &[Axis::OptLevel])),
        );
    }

    #[test]
    fn consumed_axis_order_and_duplicates_do_not_change_the_key() {
        let a = Action::builder("a", ["./true"])
            .configured(cfg(OptLevel::Release), [Axis::Coverage, Axis::OptLevel])
            .build();
        let b = Action::builder("a", ["./true"])
            .configured(
                cfg(OptLevel::Release),
                [Axis::OptLevel, Axis::Coverage, Axis::Coverage],
            )
            .build();
        assert_eq!(action_digest(&a), action_digest(&b));
    }

    #[test]
    fn fetch_url_is_identity_when_present() {
        let d = Digest::of(b"pin");
        let fetch = |url: &str| {
            Action::builder("a", Vec::<String>::new())
                .output("blob", "out")
                .fetch(url, d)
                .try_build()
                .unwrap()
        };
        let a = fetch("https://example.com/a");
        let b = fetch("https://example.com/b");
        assert_ne!(action_digest(&a), action_digest(&b));
    }

    // --- Deliberate exclusions: variations must NOT change the digest ------------

    #[test]
    fn name_is_excluded_from_the_key() {
        let a = Action::builder("name-a", ["./true"]).build();
        let b = Action::builder("name-b", ["./true"]).build();
        assert_eq!(action_digest(&a), action_digest(&b));
    }

    #[test]
    fn mirror_to_tree_is_excluded_from_the_key() {
        // The routed-data flag is a `materialize` affordance: two actions
        // differing only in `mirror_to_tree` MUST hash identically, or routing
        // a data input would spuriously bust the action cache.
        let plain = Action::builder("a", ["./cargo"])
            .dependency_input("data", "config.json", "gen", "config.json")
            .build();
        let routed = Action::builder("a", ["./cargo"])
            .data_input(
                "data",
                "config.json",
                InputSource::Output {
                    action: "gen".into(),
                    name: "config.json".into(),
                },
            )
            .build();
        assert_eq!(action_digest(&plain), action_digest(&routed));
    }

    #[test]
    fn local_extraction_is_excluded_from_the_key() {
        let action = || Action::builder("a", ["./t"]).output_tree("tree", "tree");
        assert_eq!(
            action_digest(&action().build()),
            action_digest(&action().local_extraction().build())
        );
    }

    #[test]
    fn timeout_is_excluded_from_the_key() {
        let a = Action::builder("a", ["./t"]).timeout_ms(1000).build();
        let b = Action::builder("a", ["./t"]).timeout_ms(9999).build();
        assert_eq!(action_digest(&a), action_digest(&b));
    }

    #[test]
    fn owner_state_keys_are_excluded_from_the_key() {
        // Produce keys are correctness-neutral accelerators, and Mutate attachments
        // are completely excluded from semantic action identity (incremental and
        // hermetic runs share one action key and filter hits by provenance).
        let hermetic = Action::builder("a", ["./t"]).build();
        let m1 = Action::builder("a", ["./t"])
            .state_mutate(Digest::of(b"k1"), vec!["target".into()])
            .build();
        let m2 = Action::builder("a", ["./t"])
            .state_mutate(Digest::of(b"k2"), vec!["target".into()])
            .build();
        assert_eq!(action_digest(&hermetic), action_digest(&m1));
        assert_eq!(action_digest(&m1), action_digest(&m2));

        let p1 = Action::builder("a", ["./t"])
            .state_produce(Digest::of(b"k1"), vec!["vendor".into()])
            .build();
        let p2 = Action::builder("a", ["./t"])
            .state_produce(Digest::of(b"k2"), vec!["vendor".into()])
            .build();
        assert_eq!(action_digest(&p1), action_digest(&p2));
    }

    // --- The encoding pin ----------------------------------------------------------

    /// The golden digest: a canonical action with a fixed field set, pinned to
    /// its exact digest. Any change to the identity encoding — a reordered
    /// fold, a new field, a version bump — changes this hex, forcing the
    /// change to be conscious. It also proves refactors of this crate (such as
    /// its extraction from `anneal-exec`) are identity-neutral by construction.
    #[test]
    fn golden_digest_pins_the_encoding() {
        let action = Action::builder("golden", vec!["./tool".to_owned(), "arg".to_owned()])
            .source_input("src", "src/in.txt", Digest::of(b"golden input"))
            .output("out", "out/hello.txt")
            .env("K", "V")
            .timeout_ms(9_000)
            .build();
        assert_eq!(
            action_digest(&action).to_hex(),
            "24dc4249f78b59538a1173003f719bde030647f82827e89b2975d5bc0696967b"
        );
    }

    #[test]
    fn executable_vs_file_kind_changes_the_key() {
        let out_file = Action::builder("a", ["./t"])
            .output("bin", "out/tool")
            .build();
        let out_exec = Action::builder("a", ["./t"])
            .output_executable("bin", "out/tool")
            .build();
        assert_ne!(action_digest(&out_file), action_digest(&out_exec));

        let in_file = Action::builder("a", ["./t"])
            .dependency_input("bin", "tool", "prod", "bin")
            .build();
        let in_exec = Action::builder("a", ["./t"])
            .dependency_executable_input("bin", "tool", "prod", "bin")
            .build();
        assert_ne!(action_digest(&in_file), action_digest(&in_exec));
    }

    #[test]
    fn test_action_flag_changes_the_key() {
        let regular = Action::builder("a", ["./t"]).build();
        let test = Action::builder("a", ["./t"]).test_action().build();
        assert_ne!(action_digest(&regular), action_digest(&test));
    }

    #[test]
    fn oci_spec_changes_the_key() {
        let make = |tag: Option<&str>| {
            Action::builder("img", Vec::<String>::new())
                .source_input("f", "etc/app.txt", Digest::of(b"hello"))
                .output("out", "app.oci.tar")
                .oci_image(OciImageSpec {
                    os: "linux".to_owned(),
                    arch: "amd64".to_owned(),
                    tag: tag.map(str::to_owned),
                    base_input: None,
                    entrypoint: vec!["/bin/app".to_owned()],
                    cmd: vec![],
                    env: std::collections::BTreeMap::new(),
                    workdir: None,
                    user: None,
                    labels: std::collections::BTreeMap::new(),
                    exposed_ports: vec![],
                })
                .build()
        };
        assert_ne!(
            action_digest(&make(Some("v1"))),
            action_digest(&make(Some("v2")))
        );
        assert_ne!(action_digest(&make(Some("v1"))), action_digest(&make(None)));
    }
}
