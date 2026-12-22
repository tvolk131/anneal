//! Fluent [`ActionBuilder`] for constructing validated [`Action`] specifications.

use std::path::PathBuf;

use anneal_core::{Axis, AxisValues, Configuration, Digest, Platform, Sha512Digest};

use super::{
    Action, ActionError, ArtifactKind, CachePolicy, ExecutionMode, ExpectedHash, Input,
    InputSource, LocalIpc, StateAccess, StateAttachment, Toolchain,
};

/// A placeholder host configuration used until analysis supplies a real one. The
/// triple is intentionally a stable string so default-config actions cache stably.
pub(super) fn default_host_config() -> Configuration {
    Configuration::new(Platform::new("host", "host"), AxisValues::default())
}

/// Fluent builder for [`Action`]. Each setter consumes and returns `self`.
#[derive(Debug, Clone)]
pub struct ActionBuilder {
    pub(super) action: Action,
    /// Toolchain names in the order they were added. `Action::toolchains` is a
    /// name-keyed `BTreeMap` (canonical for the cache key), which loses add order — but
    /// PATH composition is order-sensitive (precedence), so we track insertion order here
    /// to compose PATH deterministically at build (see `compose_path_from_toolchains`).
    pub(super) toolchain_order: Vec<String>,
}

impl ActionBuilder {
    /// Whether an owned persistent state (`Produce` or `Mutate`) is already attached.
    /// An action may own at most one persistent state while attaching any number of
    /// read-only (`Read`) phase-separated states.
    pub fn has_state_owner(&self) -> bool {
        self.action.state_owner().is_some()
    }

    // --- Inputs: a role-named vocabulary -------------------------------------------

    /// Declare a **source input**: a concrete CAS blob (a source file, a `filegroup`
    /// member) materialized at `path` (relative to the working directory) under the
    /// logical `name`. Already in the tree, so never mirrored.
    pub fn source_input(
        mut self,
        name: impl Into<String>,
        path: impl Into<PathBuf>,
        digest: Digest,
    ) -> Self {
        self.action.inputs.insert(
            name.into(),
            Input {
                path: path.into(),
                source: InputSource::Blob(digest),
                writable: false,
                mirror_to_tree: false,
                kind: ArtifactKind::File,
            },
        );
        self
    }

    /// A [`source_input`](Self::source_input) the action may mutate privately.
    pub fn writable_source_input(
        mut self,
        name: impl Into<String>,
        path: impl Into<PathBuf>,
        digest: Digest,
    ) -> Self {
        self.action.inputs.insert(
            name.into(),
            Input {
                path: path.into(),
                source: InputSource::Blob(digest),
                writable: true,
                mirror_to_tree: false,
                kind: ArtifactKind::File,
            },
        );
        self
    }

    /// Declare a **dependency input**: another action's named file output, resolved to a
    /// blob at execution time and materialized at `path`. Never mirrored to the dev tree.
    pub fn dependency_input(
        mut self,
        name: impl Into<String>,
        path: impl Into<PathBuf>,
        action_id: impl Into<String>,
        output_name: impl Into<String>,
    ) -> Self {
        self.action.inputs.insert(
            name.into(),
            Input {
                path: path.into(),
                source: InputSource::Output {
                    action: action_id.into(),
                    name: output_name.into(),
                },
                writable: false,
                mirror_to_tree: false,
                kind: ArtifactKind::File,
            },
        );
        self
    }

    /// Like [`dependency_input`](Self::dependency_input), for an executable file output
    /// (staged read-only with `+x` permissions so consumers can execute it directly).
    pub fn dependency_executable_input(
        mut self,
        name: impl Into<String>,
        path: impl Into<PathBuf>,
        action_id: impl Into<String>,
        output_name: impl Into<String>,
    ) -> Self {
        self.action.inputs.insert(
            name.into(),
            Input {
                path: path.into(),
                source: InputSource::Output {
                    action: action_id.into(),
                    name: output_name.into(),
                },
                writable: false,
                mirror_to_tree: false,
                kind: ArtifactKind::Executable,
            },
        );
        self
    }

    /// Like [`dependency_input`](Self::dependency_input), for a tree (directory) output.
    pub fn dependency_tree_input(
        self,
        name: impl Into<String>,
        path: impl Into<PathBuf>,
        action_id: impl Into<String>,
        output_name: impl Into<String>,
    ) -> Self {
        self.tree_dependency(name, path, action_id, output_name, false)
    }

    /// Stage a private writable copy of a dependency tree. Each execution
    /// starts from the declared digest, including in a warm sandbox.
    pub fn writable_dependency_tree_input(
        self,
        name: impl Into<String>,
        path: impl Into<PathBuf>,
        action_id: impl Into<String>,
        output_name: impl Into<String>,
    ) -> Self {
        self.tree_dependency(name, path, action_id, output_name, true)
    }

    fn tree_dependency(
        mut self,
        name: impl Into<String>,
        path: impl Into<PathBuf>,
        action_id: impl Into<String>,
        output_name: impl Into<String>,
        writable: bool,
    ) -> Self {
        self.action.inputs.insert(
            name.into(),
            Input {
                path: path.into(),
                source: InputSource::Output {
                    action: action_id.into(),
                    name: output_name.into(),
                },
                writable,
                mirror_to_tree: false,
                kind: ArtifactKind::Tree,
            },
        );
        self
    }

    /// Declare a **data input**: content a rule routes for the inner tool to read at a
    /// tree-shaped `path`. `mirror_to_tree` is derived from `source`.
    pub fn data_input(
        mut self,
        name: impl Into<String>,
        path: impl Into<PathBuf>,
        source: InputSource,
    ) -> Self {
        let mirror_to_tree = matches!(source, InputSource::Output { .. });
        self.action.inputs.insert(
            name.into(),
            Input {
                path: path.into(),
                source,
                writable: false,
                mirror_to_tree,
                kind: ArtifactKind::File,
            },
        );
        self
    }

    /// Like [`data_input`](Self::data_input), for an executable file artifact
    /// (staged read-only with `+x` permissions).
    pub fn data_executable_input(
        mut self,
        name: impl Into<String>,
        path: impl Into<PathBuf>,
        source: InputSource,
    ) -> Self {
        let mirror_to_tree = matches!(source, InputSource::Output { .. });
        self.action.inputs.insert(
            name.into(),
            Input {
                path: path.into(),
                source,
                writable: false,
                mirror_to_tree,
                kind: ArtifactKind::Executable,
            },
        );
        self
    }

    /// Like [`data_input`](Self::data_input), for a tree (directory) artifact.
    pub fn data_tree_input(
        mut self,
        name: impl Into<String>,
        path: impl Into<PathBuf>,
        source: InputSource,
    ) -> Self {
        let mirror_to_tree = matches!(source, InputSource::Output { .. });
        self.action.inputs.insert(
            name.into(),
            Input {
                path: path.into(),
                source,
                writable: false,
                mirror_to_tree,
                kind: ArtifactKind::Tree,
            },
        );
        self
    }

    /// Declare an expected regular-file output at `path` (relative to the working directory).
    pub fn output(mut self, name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        let name = name.into();
        self.action.outputs.insert(name.clone(), path.into());
        self.action.output_kinds.remove(&name);
        self
    }

    /// Declare an expected executable file output at `path` (relative to the working directory).
    /// Downstream consumers receive it staged read-only with `+x` permissions (`0555`).
    pub fn output_executable(mut self, name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        let name = name.into();
        self.action.outputs.insert(name.clone(), path.into());
        self.action
            .output_kinds
            .insert(name, ArtifactKind::Executable);
        self
    }

    /// Declare an expected directory (tree) output at `path` (relative to the working directory).
    pub fn output_tree(mut self, name: impl Into<String>, path: impl Into<PathBuf>) -> Self {
        let name = name.into();
        self.action.outputs.insert(name.clone(), path.into());
        self.action.output_kinds.insert(name, ArtifactKind::Tree);
        self
    }

    /// Declare an additional environment variable (enters the cache key).
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.action.env.insert(key.into(), value.into());
        self
    }

    /// Declare a toolchain dependency. Its identity enters the action key and its
    /// read-only roots are mount hints for sandbox backends.
    /// Declare a toolchain: its roots mount read-only, and its `bin_dirs` compose into
    /// the action's PATH automatically (see [`try_build`](Self::try_build)). A rule names
    /// the toolchains it needs; it never hand-writes PATH.
    pub fn toolchain(mut self, toolchain: Toolchain) -> Self {
        let name = toolchain.name().to_owned();
        if !self.toolchain_order.contains(&name) {
            self.toolchain_order.push(name.clone());
        }
        self.action.toolchains.insert(name, toolchain);
        self
    }

    /// Set the working directory (relative to the sandbox root).
    pub fn working_directory(mut self, dir: impl Into<PathBuf>) -> Self {
        self.action.working_directory = dir.into();
        self
    }

    pub fn mode(mut self, mode: ExecutionMode) -> Self {
        self.action.execution_mode = mode;
        self
    }

    /// Raw cache-policy escape hatch — **not for rules.** A rule never asserts a policy;
    /// it is *derived from the action's shape*: [`fetch`](Self::fetch) ⇒ `FixedOutput`,
    /// `produce_state` ⇒ `SnapshotBased`, `consume_state` ⇒ `SnapshotConsuming`, else the
    /// `Deterministic` default — so a rule cannot claim a policy its shape doesn't justify
    /// (no production rule calls this; the shape methods cover every real case). It stays
    /// `pub` only because executor tests construct actions with explicit policies directly,
    /// and Rust visibility can't admit those while excluding downstream rule crates.
    #[doc(hidden)]
    pub fn cache_policy(mut self, policy: CachePolicy) -> Self {
        self.action.cache_policy = policy;
        self
    }

    /// Set the configuration and the axes whose values this action consumes.
    pub fn configured(
        mut self,
        config: Configuration,
        consumed_axes: impl IntoIterator<Item = Axis>,
    ) -> Self {
        self.action.config = config;
        self.action.consumed_axes = consumed_axes.into_iter().collect();
        self
    }

    /// Mark this action as a first-class test action. The executor runs its
    /// command directly, captures combined stdout+stderr into CAS under
    /// `"results.txt"`, records the inner exit code on `ActionResult::test_exit_code`,
    /// and reports action exit 0 so failing tests are recorded data rather than
    /// graph-aborting build errors.
    pub fn test_action(mut self) -> Self {
        self.action.is_test = true;
        self
    }

    /// Restrict reuse of a path-sensitive result without changing the command
    /// or partitioning the cache of its portable compiler inputs.
    pub fn result_scope(mut self, scope: Digest) -> Self {
        self.action.result_scope = Some(scope);
        self
    }

    /// Cache the extracted tree locally. The compressed input can already
    /// travel via the remote cache, so avoid a transfer for each expanded file.
    pub fn local_extraction(mut self) -> Self {
        self.action.local_extraction = true;
        self
    }

    pub fn timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.action.timeout_ms = timeout_ms;
        self
    }

    /// Mark the action's output as independent of the target platform, so its cache
    /// key is shared across all platforms (§6.3). Combined with consuming no axes,
    /// this makes the action fully configuration-invariant.
    pub fn platform_independent(mut self) -> Self {
        self.action.platform_sensitive = false;
        self
    }

    /// Attach a **phase-separated producer** state (`StateAccess::Produce`): the action
    /// populates `paths` and saves the snapshot under `key` for downstream `Read` consumers.
    /// Does not override [`CachePolicy`].
    pub fn state_produce(mut self, key: Digest, paths: Vec<PathBuf>) -> Self {
        self.action.states.push(StateAttachment {
            key,
            paths,
            access: StateAccess::Produce,
        });
        self
    }

    /// Attach a **phase-separated reader** state (`StateAccess::Read`): the action restores
    /// `paths` from `key` before running and never saves them back. Does not override
    /// [`CachePolicy`]; callers that wrap opaque unverified commands should set
    /// `CachePolicy::NonCacheable` explicitly.
    pub fn state_read(mut self, key: Digest, paths: Vec<PathBuf>) -> Self {
        self.action.states.push(StateAttachment {
            key,
            paths,
            access: StateAccess::Read,
        });
        self
    }

    /// Attach an **interleaved mutator** state (`StateAccess::Mutate`, e.g., Cargo's
    /// `target/`): runs against a private warm working tree locally and is forbidden under
    /// `ExecMode::Hermetic`. Does not override [`CachePolicy`].
    /// An empty path list requests input-only reuse. The action must run at
    /// the sandbox root with no other state and retain no mutable outputs.
    pub fn state_mutate(mut self, key: Digest, paths: Vec<PathBuf>) -> Self {
        self.action.states.push(StateAttachment {
            key,
            paths,
            access: StateAccess::Mutate,
        });
        self
    }

    /// Permit (or forbid) network access for this action (default forbidden). Orthogonal
    /// to the cache policy — for the `exec` escape hatch and as the capability
    /// [`ActionBuilder::fixed_output`] turns on.
    pub fn network(mut self, enabled: bool) -> Self {
        self.action.network = enabled;
        self
    }

    /// Declare a scoped local IPC capability (`UnixSockets` or `PrivateLoopback`)
    /// inside a sealed sandbox without enabling host network access.
    pub fn local_ipc(mut self, ipc: LocalIpc) -> Self {
        self.action.local_ipc = ipc;
        self
    }

    /// Make this a **fixed-output** fetch pinned to a SHA-256 `Digest`.
    pub fn fixed_output(self, expected: Digest) -> Self {
        self.fixed_output_hash(ExpectedHash::Sha256(expected))
    }

    /// Make this a **fixed-output** fetch pinned to `expected` (SHA-256 or SHA-512 SRI).
    pub fn fixed_output_hash(mut self, expected: ExpectedHash) -> Self {
        self.action.cache_policy = CachePolicy::FixedOutput { expected };
        self.action.network = true;
        self
    }

    /// Declare a **native fixed-output fetch** pinned to a SHA-256 `Digest`.
    pub fn fetch(mut self, url: impl Into<String>, expected: Digest) -> Self {
        self.action.fetch_url = Some(url.into());
        self.action.cache_policy = CachePolicy::FixedOutput {
            expected: ExpectedHash::Sha256(expected),
        };
        self.action.network = true;
        self
    }

    /// Declare a **native fixed-output fetch** pinned to a SHA-512 SRI digest.
    pub fn fetch_sha512(mut self, url: impl Into<String>, expected: Sha512Digest) -> Self {
        self.action.fetch_url = Some(url.into());
        self.action.cache_policy = CachePolicy::FixedOutput {
            expected: ExpectedHash::Sha512(expected),
        };
        self.action.network = true;
        self
    }

    /// Declare a **built-in daemonless OCI image assembly** action.
    pub fn oci_image(mut self, spec: super::OciImageSpec) -> Self {
        self.action.command.clear();
        self.action.oci_spec = Some(spec);
        self.action.cache_policy = CachePolicy::Deterministic;
        self.action.platform_sensitive = false;
        self
    }

    /// Declare a **built-in pure-Rust `.zip` extraction** action.
    pub fn zip_extract(mut self, spec: super::ZipExtractSpec) -> Self {
        self.action.command.clear();
        self.action.zip_extract_spec = Some(spec);
        self.action.cache_policy = CachePolicy::Deterministic;
        self.action.platform_sensitive = false;
        self
    }

    pub fn try_build(mut self) -> Result<Action, ActionError> {
        self.compose_path_from_toolchains();
        self.action.validate()?;
        Ok(self.action)
    }

    /// Derive PATH from the declared toolchains' `bin_dirs` — in insertion order, with
    /// duplicate dirs dropped — unless the rule set PATH explicitly. PATH is a pure
    /// function of the toolchain set, so a rule declares its toolchains and the engine
    /// composes their PATH; it never restates it. An explicit `.env("PATH", …)` (e.g. a
    /// test running real system commands with the host PATH, or any custom need) is left
    /// untouched, and an action with no toolchains gets no PATH (unchanged).
    fn compose_path_from_toolchains(&mut self) {
        if self.action.env.contains_key("PATH") {
            return;
        }
        let mut dirs: Vec<PathBuf> = Vec::new();
        for name in &self.toolchain_order {
            if let Some(toolchain) = self.action.toolchains.get(name) {
                for dir in toolchain.bin_dirs() {
                    if !dirs.contains(dir) {
                        dirs.push(dir.clone());
                    }
                }
            }
        }
        if dirs.is_empty() {
            return;
        }
        let path = dirs
            .iter()
            .map(|d| d.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(":");
        self.action.env.insert("PATH".to_owned(), path);
    }

    pub fn build(self) -> Action {
        self.try_build().expect("invalid action")
    }
}
