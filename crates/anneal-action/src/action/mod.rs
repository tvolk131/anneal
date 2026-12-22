//! The action specification (§19.1) and its construction.
//!
//! An [`Action`] is a pure description of work: a command, its declared inputs and
//! outputs, its environment, and the configuration it runs under. It is built only
//! through [`Action::builder`] so the defaults (sealed, deterministic, host config)
//! are applied consistently. Fields are `pub(crate)` — readable by the cache,
//! materializer, and sandbox modules, but constructible from outside only via the
//! builder.
//!
//! The rule-author-facing sealed execution contract is documented in
//! `docs/sandbox-contract.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use anneal_core::{Axis, Configuration, Digest, Sha512Digest};

mod builder;
mod validate;

pub use builder::ActionBuilder;
use validate::{
    validate_action_name, validate_executable_path, validate_host_path, validate_logical_name,
    validate_path_env, validate_relative_path,
};

/// Specification for a built-in, deterministic pure-Rust `.zip` extractor
/// executed directly in-process over a declared CAS archive blob input,
/// emitting one canonical `ArtifactKind::Tree` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ZipExtractSpec {
    /// Logical name of the declared input holding the `.zip` archive blob.
    pub input_name: String,
    /// Optional top-level directory prefix to strip from extracted entry paths.
    pub strip_prefix: Option<String>,
}

/// Specification for a built-in, daemonless, deterministic OCI image packager
/// executed directly in-process over declared CAS inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OciImageSpec {
    /// Target OS for the OCI config (e.g. `"linux"`).
    pub os: String,
    /// Target CPU architecture for the OCI config (e.g. `"amd64"`, `"arm64"`).
    pub arch: String,
    /// Optional image reference tag written to OCI `index.json` and Docker `manifest.json`.
    pub tag: Option<String>,
    /// Optional logical input name of a base OCI image tarball (`oci_image` or `http_file`).
    pub base_input: Option<String>,
    /// Container `config.Entrypoint`.
    pub entrypoint: Vec<String>,
    /// Container `config.Cmd`.
    pub cmd: Vec<String>,
    /// Container `config.Env` (key → value, emitted sorted as `KEY=VALUE`).
    pub env: BTreeMap<String, String>,
    /// Container `config.WorkingDir`.
    pub workdir: Option<String>,
    /// Container `config.User`.
    pub user: Option<String>,
    /// Container `config.Labels`.
    pub labels: BTreeMap<String, String>,
    /// Container `config.ExposedPorts` (e.g. `["8080/tcp"]`).
    pub exposed_ports: Vec<String>,
}

/// Whether an input or output artifact is a single regular file, a read-only
/// executable file (`0555` when staged), or a canonical content-addressed
/// directory tree (stored in the CAS as an `anneal-tree-v1` manifest).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ArtifactKind {
    #[default]
    File,
    Executable,
    Tree,
}

impl ArtifactKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ArtifactKind::File => "file",
            ArtifactKind::Executable => "executable",
            ArtifactKind::Tree => "tree",
        }
    }
}

/// Content-hash pin for a fixed-output fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpectedHash {
    /// SHA-256 digest (e.g., `Cargo.lock` crate checksums); matches the CAS key directly.
    Sha256(Digest),
    /// SHA-512 SRI digest (e.g., `pnpm-lock.yaml` tarball integrity); verified against
    /// SHA-512 on download and stored in the CAS under its SHA-256 digest.
    Sha512(Sha512Digest),
}

impl ExpectedHash {
    pub fn to_hex(&self) -> String {
        match self {
            ExpectedHash::Sha256(d) => d.to_hex(),
            ExpectedHash::Sha512(d) => d.to_hex(),
        }
    }
}

/// How an action accesses a persistent native-tool state tree.
///
/// Decoupled from [`CachePolicy`] so an action can attach multiple states
/// and choose cacheability independently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StateAccess {
    /// Sole producer of a phase-separated state tree: populates `paths` and saves the
    /// snapshot to the CAS for downstream `Read` consumers.
    Produce,
    /// Read-only consumer of a phase-separated state tree: restores the producer's
    /// snapshot into `paths` before running, never saves it. Its key enters action
    /// identity because the restored tree is a semantic input.
    Read,
    /// Read-write mutator of an interleaved state tree (e.g. Cargo's `target/`): runs
    /// against a private local warm working tree, forbidden under `ExecMode::Hermetic`,
    /// and capped at `CacheTier::Local`. An empty path list keeps only the
    /// verified staged inputs. No tool-created files survive between commands.
    Mutate,
}

impl StateAccess {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            StateAccess::Produce => "produce",
            StateAccess::Read => "read",
            StateAccess::Mutate => "mutate",
        }
    }
}

/// A persistent state tree attached to an [`Action`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateAttachment {
    pub key: Digest,
    pub paths: Vec<PathBuf>,
    pub access: StateAccess,
}

/// Where an input's content comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputSource {
    /// A concrete CAS blob, known at analysis time (a source file, a `filegroup`).
    Blob(Digest),
    /// Another action's named output, resolved to a blob at execution time. The
    /// referenced action is identified by its (graph-unique) [`Action::name`].
    Output { action: String, name: String },
}

/// A declared input: content (a [`InputSource`]) to be materialized at `path`
/// (relative to the action's working directory) inside the sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Input {
    pub path: PathBuf,
    pub source: InputSource,
    /// Whether the action may mutate this materialized input as private scratch.
    ///
    /// The original digest still enters the action key; this only changes placement:
    /// the materializer uses a distinct writable copy rather than a CAS hardlink/clone,
    /// and the Linux sandbox does not overmount this path read-only.
    pub writable: bool,
    /// Whether this input is a **generated file the inner tool reads at a tree-shaped
    /// path** that `anneal materialize` should mirror into the developer's working tree
    /// (so native tools — `cargo run`, rust-analyzer — see what the sandbox sees). The
    /// analyzer derives a target's routed-data view from the inputs carrying this flag;
    /// there is no separate `Analysis.routed_data` field.
    ///
    /// **Derived, never hand-set.** A rule does not write this flag — it declares an
    /// input's *role* and the engine derives the affordance. [`ActionBuilder::data_input`]
    /// (the sole writer) sets it iff the data's source is a produced output: generated
    /// data the dev tools should also see is mirrored; a source blob is already in the
    /// tree, so it is not. The role-named doors enforce the one distinction the engine
    /// cannot infer structurally — contract-visible generated data vs sandbox plumbing
    /// (a fetched `.crate`, an internal test binary), which use
    /// [`ActionBuilder::dependency_input`] and never mirror.
    ///
    /// It is a **materialize affordance, not build identity**: deliberately EXCLUDED from
    /// the action cache key (`cache.rs::action_digest` writes inputs field-by-field and
    /// never folds this in — like `writable` is folded but this is not). Two actions
    /// differing only in `mirror_to_tree` MUST hash identically.
    pub mirror_to_tree: bool,
    /// Whether this input is a single file or a content-addressed directory tree.
    pub kind: ArtifactKind,
}

/// A host toolchain made visible to an action.
///
/// The sandbox backend owns enforcement (read-only mounts, PATH shaping, closure
/// visibility), but the action model owns identity: changing the resolved toolchain
/// must change the action key. First-party rules currently require these paths to
/// resolve into `/nix/store/...`; the core type intentionally only records the
/// resolved identity and mount hints. See `docs/sandbox-contract.md` for the
/// toolchain availability and identity contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toolchain {
    name: String,
    identity: String,
    bin_dirs: Vec<PathBuf>,
    read_only_roots: Vec<PathBuf>,
}

impl Toolchain {
    pub fn new(
        name: impl Into<String>,
        identity: impl Into<String>,
        bin_dirs: Vec<PathBuf>,
        read_only_roots: Vec<PathBuf>,
    ) -> Result<Self, ActionError> {
        let toolchain = Toolchain {
            name: name.into(),
            identity: identity.into(),
            bin_dirs,
            read_only_roots,
        };
        toolchain.validate()?;
        Ok(toolchain)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn identity(&self) -> &str {
        &self.identity
    }

    pub fn bin_dirs(&self) -> &[PathBuf] {
        &self.bin_dirs
    }

    pub fn read_only_roots(&self) -> &[PathBuf] {
        &self.read_only_roots
    }

    /// Whether this toolchain was discovered from the host environment
    /// (`--host-toolchains` / `provider = "host"`) rather than pinned via a Nix
    /// closure or hash-pinned archive. Host-probed toolchains are structurally
    /// capped at `CacheTier::Local` and rejected under `--require-enforced`.
    pub fn is_host_probed(&self) -> bool {
        self.identity.starts_with("host:")
    }

    fn validate(&self) -> Result<(), ActionError> {
        validate_logical_name("toolchain name", &self.name)?;
        if self.identity.is_empty() {
            return Err(ActionError::new(format!(
                "toolchain {:?} has an empty identity",
                self.name
            )));
        }
        for path in &self.bin_dirs {
            validate_host_path("toolchain bin dir", path)?;
        }
        for path in &self.read_only_roots {
            validate_host_path("toolchain read-only root", path)?;
        }
        Ok(())
    }
}

/// A malformed action contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionError {
    message: String,
}

impl ActionError {
    fn new(message: impl Into<String>) -> Self {
        ActionError {
            message: message.into(),
        }
    }
}

impl fmt::Display for ActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ActionError {}

/// Isolation level for a running action (§7.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ExecutionMode {
    /// Hermetic execution boundary. The default and the only cacheable mode.
    ///
    /// Linux sealed actions provide strict filesystem visibility through
    /// `bubblewrap`; macOS sealed actions provide a Seatbelt filesystem/network
    /// policy, but not Linux-style namespace isolation. See
    /// `docs/sandbox-contract.md`.
    #[default]
    Sealed,
    /// Relaxed isolation for actions needing access beyond declared inputs.
    /// Not cacheable.
    Permeable,
    /// Direct execution with no isolation (used by `anneal exec`). Not cacheable.
    Native,
}

impl ExecutionMode {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            ExecutionMode::Sealed => "sealed",
            ExecutionMode::Permeable => "permeable",
            ExecutionMode::Native => "native",
        }
    }
}

/// How an action's result may be cached.
///
/// Orthogonal to persistent-state attachments ([`StateAttachment`]): an action's
/// cacheability and its state access (`Produce` / `Read` / `Mutate`) are independent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CachePolicy {
    /// Pure function of declared inputs (and any `Read` phase-separated states).
    #[default]
    Deterministic,
    /// Never cached.
    NonCacheable,
    /// **Fixed-output** (a Nix fixed-output derivation; Bazel `http_archive`):
    /// the action's single declared file output is pinned to `expected` *before* it runs.
    /// That a-priori knowledge is what licenses the network — the action is cached by
    /// its expected pin and verified byte-for-byte before CAS admission.
    FixedOutput { expected: ExpectedHash },
}

impl CachePolicy {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            CachePolicy::Deterministic => "deterministic",
            CachePolicy::NonCacheable => "non_cacheable",
            CachePolicy::FixedOutput { .. } => "fixed_output",
        }
    }
}

/// Scoped local inter-process communication permitted inside a sealed sandbox
/// without granting host network access (`network = false`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LocalIpc {
    /// No local IPC sockets or loopback networking (default for all sealed actions).
    #[default]
    None,
    /// Sandbox-private Unix domain sockets only (no IP/TCP/UDP, no host Unix sockets).
    /// Enforced via private mount+net namespaces on Linux (`bwrap --unshare-net`) and
    /// path-scoped Seatbelt `unix-socket` rules on macOS.
    UnixSockets,
    /// Isolated private loopback (`127.0.0.1` / `::1` / `localhost`) plus sandbox-private
    /// Unix domain sockets inside a private network namespace (`bwrap --unshare-net`).
    /// Fails closed on platforms without private network namespace isolation (e.g. macOS).
    PrivateLoopback,
    /// Loopback shared with the host, plus sandbox-private Unix domain sockets, for tests
    /// on macOS, which has no network namespaces. External network stays denied, but the
    /// test can reach other services on this machine, so only uncached tests may use it.
    /// Linux gives such an action [`LocalIpc::PrivateLoopback`]'s stronger isolation.
    HostLoopback,
}

impl LocalIpc {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            LocalIpc::None => "none",
            LocalIpc::UnixSockets => "unix_sockets",
            LocalIpc::PrivateLoopback => "private_loopback",
            LocalIpc::HostLoopback => "host_loopback",
        }
    }
}

/// A unit of executable work. See the module docs; build with [`Action::builder`].
#[derive(Debug, Clone)]
pub struct Action {
    pub(crate) name: String,
    /// argv; `command[0]` is the program.
    pub(crate) command: Vec<String>,
    /// Declared inputs keyed by logical name (sorted for deterministic keys).
    pub(crate) inputs: BTreeMap<String, Input>,
    /// Declared outputs: logical name → path relative to the working directory.
    pub(crate) outputs: BTreeMap<String, PathBuf>,
    /// Output kinds for non-default (`Tree`) outputs. Absent entries are [`ArtifactKind::File`].
    pub(crate) output_kinds: BTreeMap<String, ArtifactKind>,
    /// Additional environment variables (names AND values enter the cache key, §7.4).
    pub(crate) env: BTreeMap<String, String>,
    /// Toolchains whose resolved identity and read-only roots are part of the action
    /// contract. The Linux sandbox will mount these roots read-only.
    pub(crate) toolchains: BTreeMap<String, Toolchain>,
    /// Working directory relative to the sandbox root (default ".").
    pub(crate) working_directory: PathBuf,
    pub(crate) execution_mode: ExecutionMode,
    pub(crate) cache_policy: CachePolicy,
    /// The configuration this action runs under (§3.3).
    pub(crate) config: Configuration,
    /// Which axes this action's cache key depends on — drives trimming (§6.2).
    pub(crate) consumed_axes: BTreeSet<Axis>,
    pub(crate) timeout_ms: u64,
    /// Persistent native-tool state attachments (`Produce` / `Read` / `Mutate`).
    /// An action may attach at most one owner (`Produce` or `Mutate`) and any number of
    /// `Read` phase-separated states.
    pub(crate) states: Vec<StateAttachment>,
    /// Whether this action's output depends on the target platform. `true` for most
    /// actions (the platform is part of identity); `false` for platform-independent
    /// ones like `nickel_eval`, whose result is shared across all platforms (§6.3).
    pub(crate) platform_sensitive: bool,
    /// Whether the action is permitted network access. Default `false` — the sealed-build
    /// goal (§7) is no network. Set `true` only for fixed-output fetches (where the output
    /// hash fences the impurity) and the `exec` escape hatch. Kept orthogonal to
    /// [`CachePolicy`] so the capability is reusable; Linux sealed actions enforce the
    /// default with a private network namespace, and macOS sealed actions enforce it via
    /// `sandbox-exec`. (A **native** fetch — `fetch_url` set — does its I/O in the
    /// executor process, so no sandbox enforcement applies; the flag stays set as the
    /// honest capability declaration.)
    pub(crate) network: bool,
    /// Scoped local IPC capability for sandboxed service graphs (`None` by default).
    /// Orthogonal to `network`: never grants host network access.
    pub(crate) local_ipc: LocalIpc,
    /// For a **native fixed-output fetch** (§FOD): the URL the executor
    /// downloads in-process (pure-Rust TLS, Mozilla roots compiled in) instead
    /// of spawning a sandboxed command. Set via [`ActionBuilder::fetch`];
    /// always paired with [`CachePolicy::FixedOutput`] and an empty `command`
    /// — there is no inner tool. The pin carries the integrity guarantee, so
    /// the embedded root store is availability-only configuration.
    pub(crate) fetch_url: Option<String>,
    /// For a **built-in daemonless OCI image assembly**: pure in-process CAS-to-CAS
    /// deterministic OCI image layout + Docker `manifest.json` packager. Set via
    /// [`ActionBuilder::oci_image`]; paired with an empty `command` and single `.oci.tar`
    /// file output.
    pub(crate) oci_spec: Option<OciImageSpec>,
    /// Built-in deterministic pure-Rust `.zip` extraction spec, set via
    /// [`ActionBuilder::zip_extract`]; paired with an empty `command` and single
    /// `Tree` output.
    pub(crate) zip_extract_spec: Option<ZipExtractSpec>,
    /// Whether this action is a first-class test action. The executor runs its
    /// command directly, captures combined stdout+stderr into CAS under
    /// `TEST_RESULT_OUTPUT` (`"results.txt"`), records the inner process exit
    /// code on [`ActionResult::test_exit_code`], and reports action exit 0 so
    /// failing tests are recorded data rather than graph-aborting build errors.
    pub(crate) is_test: bool,
    pub(crate) result_scope: Option<Digest>,
    pub(crate) execution_profile: Option<Digest>,
    /// Local placement hint. Does not affect the command or action identity.
    pub(crate) local_extraction: bool,
}

impl Action {
    /// Start building an action. `command` must be non-empty (argv).
    pub fn builder(
        name: impl Into<String>,
        command: impl IntoIterator<Item = impl Into<String>>,
    ) -> ActionBuilder {
        ActionBuilder {
            action: Action {
                name: name.into(),
                command: command.into_iter().map(Into::into).collect(),
                inputs: BTreeMap::new(),
                outputs: BTreeMap::new(),
                output_kinds: BTreeMap::new(),
                env: BTreeMap::new(),
                toolchains: BTreeMap::new(),
                working_directory: PathBuf::from("."),
                execution_mode: ExecutionMode::default(),
                cache_policy: CachePolicy::default(),
                config: builder::default_host_config(),
                consumed_axes: BTreeSet::new(),
                timeout_ms: 600_000,
                states: Vec::new(),
                platform_sensitive: true,
                network: false,
                local_ipc: LocalIpc::None,
                fetch_url: None,
                oci_spec: None,
                zip_extract_spec: None,
                is_test: false,
                result_scope: None,
                execution_profile: None,
                local_extraction: false,
            },
            toolchain_order: Vec::new(),
        }
    }

    /// The action's name. Excluded from the cache key (§8.1), but it is the
    /// **graph-unique identity** other actions use to reference this action's
    /// outputs ([`InputSource::Output`]), so it must be unique within a graph.
    pub fn name(&self) -> &str {
        &self.name
    }

    // --- The declared read surface -------------------------------------------------
    //
    // Fields are `pub(crate)`: the identity fold (this crate) reads them
    // directly, and construction stays builder-only. Execution reads an Action
    // through these named accessors — the boundary this crate exists to draw.

    /// argv; `command[0]` is the program.
    pub fn command(&self) -> &[String] {
        &self.command
    }

    /// Optional executor profile used to partition auxiliary caches too.
    pub fn execution_profile(&self) -> Option<Digest> {
        self.execution_profile
    }

    /// Apply a versioned execution policy before computing result, compiler and
    /// state identities. Producers and readers must transform their keys alike.
    pub fn with_execution_profile(
        &self,
        profile: Digest,
        environment: BTreeMap<String, String>,
        wrapper: Option<(Toolchain, Vec<String>)>,
    ) -> Result<Self, ActionError> {
        if self.execution_profile.is_some() {
            return Err(ActionError::new("execution profile already applied"));
        }
        let mut action = self.clone();
        action.execution_profile = Some(profile);
        action.env = environment;
        for state in &mut action.states {
            let mut key = b"anneal-profile-state-v1".to_vec();
            key.extend_from_slice(profile.as_bytes());
            key.extend_from_slice(state.key.as_bytes());
            state.key = Digest::of(&key);
        }
        if let Some((tool, argv)) = wrapper {
            if action
                .toolchains
                .insert(tool.name().to_owned(), tool)
                .is_some()
            {
                return Err(ActionError::new(
                    "execution wrapper toolchain name collision",
                ));
            }
            action.command = argv;
            action.cache_policy = CachePolicy::NonCacheable;
        }
        action.validate()?;
        Ok(action)
    }

    /// Add literal argv entries before computing the action identity.
    pub fn append_arguments(&mut self, args: &[&str]) {
        self.command.extend(args.iter().map(|s| (*s).to_owned()));
    }

    /// Derive an uncached diagnostic probe. Keep the original action’s input,
    /// toolchain, sandbox and capability declarations unchanged.
    pub fn observation_probe(&self, command: Vec<String>) -> Self {
        let mut probe = self.clone();
        probe.command = command;
        probe.cache_policy = CachePolicy::NonCacheable;
        probe
    }

    /// Derive a compile-only command, dropping arguments for the child
    /// program (e.g. libtest filters) after the first literal separator.
    pub fn without_run_arguments(&self, flag: &str) -> Self {
        let mut action = self.clone();
        if let Some(index) = action.command.iter().position(|arg| arg == "--") {
            action.command.truncate(index);
        }
        action.command.push(flag.to_owned());
        action
    }

    pub fn execution_mode(&self) -> ExecutionMode {
        self.execution_mode
    }

    pub fn cache_policy(&self) -> CachePolicy {
        self.cache_policy
    }

    /// Whether this action is a first-class test action (executor captures
    /// combined stdout+stderr and inner exit code as recorded test data).
    pub fn is_test(&self) -> bool {
        self.is_test
    }

    /// The configuration this action runs under (§3.3).
    pub fn config(&self) -> &Configuration {
        &self.config
    }

    /// The axes this action's cache key depends on (drives trimming, §6.2).
    pub fn consumed_axes(&self) -> &BTreeSet<Axis> {
        &self.consumed_axes
    }

    /// Whether this action expands an archive into a local-only tree cache.
    pub fn is_local_extraction(&self) -> bool {
        self.local_extraction
    }

    pub fn timeout_ms(&self) -> u64 {
        self.timeout_ms
    }

    /// Persistent native-tool state attachments (`Produce`, `Read`, `Mutate`).
    pub fn states(&self) -> &[StateAttachment] {
        &self.states
    }

    /// The single owned state attachment (`Produce` or `Mutate`), if any.
    pub fn state_owner(&self) -> Option<&StateAttachment> {
        self.states
            .iter()
            .find(|s| matches!(s.access, StateAccess::Produce | StateAccess::Mutate))
    }

    /// All read-only phase-separated state attachments on this action.
    pub fn read_states(&self) -> impl Iterator<Item = &StateAttachment> {
        self.states.iter().filter(|s| s.access == StateAccess::Read)
    }

    /// Whether this action mutates interleaved state (`StateAccess::Mutate`).
    pub fn has_interleaved_mutation(&self) -> bool {
        self.states.iter().any(|s| s.access == StateAccess::Mutate)
    }

    /// Whether the output `name` is a single file or a directory tree.
    pub fn output_kind(&self, name: &str) -> ArtifactKind {
        self.output_kinds
            .get(name)
            .copied()
            .unwrap_or(ArtifactKind::File)
    }

    /// Whether the output depends on the target platform (part of identity
    /// when true; a shared marker when false, §6.3).
    pub fn platform_sensitive(&self) -> bool {
        self.platform_sensitive
    }

    /// Declared inputs, keyed by logical input name.
    pub fn inputs(&self) -> &BTreeMap<String, Input> {
        &self.inputs
    }

    /// Additional environment variables for this action (names and values both
    /// enter the cache key, §7.4).
    pub fn env(&self) -> &BTreeMap<String, String> {
        &self.env
    }

    /// Toolchains attached to this action, keyed by name. Their `read_only_roots`
    /// are mounted read-only in the sandbox and their identities enter the cache key.
    pub fn toolchains(&self) -> &BTreeMap<String, Toolchain> {
        &self.toolchains
    }

    /// Linux Nix closures have no FHS interpreter paths. A Node script
    /// action can use the env and sh binaries already in its declared
    /// POSIX runtime. Never alias an ambient host executable.
    pub fn node_shebang_runtime(&self) -> Option<&Toolchain> {
        self.toolchains.get("node")?;
        self.nix_shell_runtime()
    }

    /// Both Node and PostgreSQL initdb (via libc popen) require /bin/sh.
    /// Only expose a shell from the declared POSIX closure on Linux.
    pub fn nix_shell_runtime(&self) -> Option<&Toolchain> {
        if !cfg!(target_os = "linux")
            || !(self.toolchains.contains_key("node") || self.toolchains.contains_key("postgres"))
            || !self.toolchains.values().all(|tool| {
                !tool.is_host_probed()
                    && tool
                        .read_only_roots()
                        .iter()
                        .all(|r| r.starts_with("/nix/store"))
            })
        {
            return None;
        }
        self.toolchains.get("posix-runtime")
    }

    /// Declared outputs, keyed by logical output name.
    pub fn outputs(&self) -> &BTreeMap<String, PathBuf> {
        &self.outputs
    }

    /// The action working directory relative to the sandbox root.
    pub fn working_directory(&self) -> &Path {
        &self.working_directory
    }

    /// Whether the action is permitted network access (see the `network` field). The
    /// sandbox/executor consults this; enforcement of the `false` default is later
    /// hardening.
    pub fn allows_network(&self) -> bool {
        self.network
    }

    /// Scoped local IPC capability inside the sealed sandbox (`LocalIpc::None` by default).
    pub fn local_ipc(&self) -> LocalIpc {
        self.local_ipc
    }

    /// The URL of a native fixed-output fetch, if this action is one.
    pub fn fetch_url(&self) -> Option<&str> {
        self.fetch_url.as_deref()
    }

    /// The daemonless OCI image assembly specification, if this action is one.
    pub fn oci_spec(&self) -> Option<&OciImageSpec> {
        self.oci_spec.as_ref()
    }

    /// The built-in pure-Rust `.zip` extraction specification, if this action is one.
    pub fn zip_extract_spec(&self) -> Option<&ZipExtractSpec> {
        self.zip_extract_spec.as_ref()
    }

    /// Replace every [`InputSource::Output`] reference with the concrete blob
    /// its producer emitted, via `resolve` (which the engine backs with the
    /// outputs produced earlier in the run). Fails when a reference names an
    /// unproduced output. The engine drives resolution; the model owns the
    /// mutation — inputs are its representation.
    pub fn resolve_outputs_with(
        &mut self,
        mut resolve: impl FnMut(&str, &str) -> Option<Digest>,
    ) -> Result<(), ActionError> {
        for input in self.inputs.values_mut() {
            if let InputSource::Output { action, name } = &input.source {
                let digest = resolve(action, name).ok_or_else(|| {
                    ActionError::new(format!(
                        "input references unproduced output {name:?} of action {action:?}"
                    ))
                })?;
                input.source = InputSource::Blob(digest);
            }
        }
        Ok(())
    }

    /// Whether every input is a concrete blob (no unresolved output refs).
    pub fn is_resolved(&self) -> bool {
        self.inputs
            .values()
            .all(|input| matches!(input.source, InputSource::Blob(_)))
    }

    /// Validate the action contract before materialization or keying. This is the
    /// central path-safety check: action paths are relative to the action working
    /// directory and must not contain absolute roots or parent components.
    pub fn validate(&self) -> Result<(), ActionError> {
        validate_action_name(&self.name)?;
        if self.fetch_url.is_some() {
            return self.validate_fetch_contract();
        }
        if self.oci_spec.is_some() {
            return self.validate_oci_contract();
        }
        if self.zip_extract_spec.is_some() {
            return self.validate_zip_extract_contract();
        }
        if self.command.is_empty() {
            return Err(ActionError::new(format!(
                "action {:?} has an empty command",
                self.name
            )));
        }
        self.validate_command_contract()?;
        validate_relative_path("working directory", &self.working_directory, true)?;

        // Hermetic is enforced, not conventional: no interleaved state mutation
        // (`StateAccess::Mutate`) is legal under `ExecMode::Hermetic`. Phase-separated
        // producers (`Produce`) and consumers (`Read`) remain legal.
        if self.config.axes().exec_mode == anneal_core::ExecMode::Hermetic
            && self.has_interleaved_mutation()
        {
            return Err(ActionError::new(format!(
                "action {:?} mutates interleaved state under ExecMode::Hermetic — \
                 hermetic actions may not take mutate_state grants; \
                 emit the warm variant only under Incremental",
                self.name
            )));
        }

        if self.local_ipc == LocalIpc::HostLoopback
            && (!self.is_test || self.cache_policy != CachePolicy::NonCacheable)
        {
            return Err(ActionError::new(format!(
                "action {:?} shares the host loopback, so it must be an uncached test",
                self.name
            )));
        }

        if matches!(self.cache_policy, CachePolicy::FixedOutput { .. }) {
            if !self.states.is_empty() {
                return Err(ActionError::new(format!(
                    "fixed-output action {:?} may not attach persistent states",
                    self.name
                )));
            }
            if self
                .outputs
                .keys()
                .any(|name| self.output_kind(name) == ArtifactKind::Tree)
            {
                return Err(ActionError::new(format!(
                    "fixed-output action {:?} must declare a file output, not a tree",
                    self.name
                )));
            }
        }

        for (key, value) in &self.env {
            if key.is_empty() || key.contains('=') || key.contains('\0') {
                return Err(ActionError::new(format!(
                    "action {:?} has invalid environment variable name {:?}",
                    self.name, key
                )));
            }
            if value.contains('\0') {
                return Err(ActionError::new(format!(
                    "action {:?} environment variable {:?} contains a NUL byte",
                    self.name, key
                )));
            }
        }

        let mut input_paths = BTreeSet::new();
        for (name, input) in &self.inputs {
            validate::validate_input(name, input)?;
            if !input_paths.insert(input.path.clone()) {
                return Err(ActionError::new(format!(
                    "action {:?} declares duplicate input path `{}`",
                    self.name,
                    input.path.display()
                )));
            }
        }

        let mut output_paths = BTreeSet::new();
        for (name, path) in &self.outputs {
            validate_logical_name("output name", name)?;
            validate_relative_path("output path", path, false)?;
            if !output_paths.insert(path.clone()) {
                return Err(ActionError::new(format!(
                    "action {:?} declares duplicate output path `{}`",
                    self.name,
                    path.display()
                )));
            }
            if input_paths.contains(path) {
                return Err(ActionError::new(format!(
                    "action {:?} declares `{}` as both input and output",
                    self.name,
                    path.display()
                )));
            }
        }

        let mut owner_count = 0usize;
        let mut state_paths = BTreeSet::new();
        for state in &self.states {
            if matches!(state.access, StateAccess::Produce | StateAccess::Mutate) {
                owner_count += 1;
                if owner_count > 1 {
                    return Err(ActionError::new(format!(
                        "action {:?} attaches more than one owned persistent state (Produce/Mutate)",
                        self.name
                    )));
                }
            }
            // An input-only warm tree has no snapshot paths. Restrict this
            // mode to one root and no other snapshots so its whole contents
            // can be reconciled with the declared inputs before reuse.
            if state.paths.is_empty()
                && (state.access != StateAccess::Mutate
                    || self.states.len() != 1
                    || self.working_directory() != Path::new("."))
            {
                return Err(ActionError::new(format!(
                    "action {:?} attaches a persistent state with no paths",
                    self.name
                )));
            }
            for path in &state.paths {
                validate_relative_path("snapshot path", path, false)?;
                if state_paths.iter().any(|existing: &PathBuf| {
                    path == existing || path.starts_with(existing) || existing.starts_with(path)
                }) {
                    return Err(ActionError::new(format!(
                        "action {:?} declares duplicate or overlapping state path `{}`",
                        self.name,
                        path.display()
                    )));
                }
                state_paths.insert(path.clone());
            }
        }
        for input in &input_paths {
            if state_paths
                .iter()
                .any(|state| input == state || input.starts_with(state) || state.starts_with(input))
            {
                return Err(ActionError::new(format!(
                    "action {:?} declares input `{}` overlapping a persistent state path",
                    self.name,
                    input.display()
                )));
            }
        }

        for (name, toolchain) in &self.toolchains {
            if name != toolchain.name() {
                return Err(ActionError::new(format!(
                    "action {:?} stores toolchain {:?} under mismatched key {:?}",
                    self.name,
                    toolchain.name(),
                    name
                )));
            }
            toolchain.validate()?;
        }

        Ok(())
    }

    /// A native fetch runs no inner tool: nothing that only matters inside a
    /// sandbox may be declared, and the §FOD single-pin shape is enforced at
    /// build time rather than first execution.
    fn validate_fetch_contract(&self) -> Result<(), ActionError> {
        let problem = if !self.command.is_empty() {
            Some("declares a command (a native fetch runs no inner tool)")
        } else if !self.inputs.is_empty() {
            Some("declares inputs (a native fetch has none)")
        } else if !self.toolchains.is_empty() {
            Some("declares toolchains (a native fetch consults none)")
        } else if !self.states.is_empty() {
            Some("declares persistent states (a native fetch has no tool state)")
        } else if self.outputs.len() != 1 {
            Some("must declare exactly one output (the pin is a single digest)")
        } else if self
            .outputs
            .keys()
            .any(|name| self.output_kind(name) == ArtifactKind::Tree)
        {
            Some("must declare a file output, not a tree")
        } else if !matches!(self.cache_policy, CachePolicy::FixedOutput { .. }) {
            Some("must be FixedOutput (use ActionBuilder::fetch)")
        } else {
            None
        };
        match problem {
            Some(problem) => Err(ActionError::new(format!(
                "native fetch action {:?} {problem}",
                self.name
            ))),
            None => Ok(()),
        }
    }

    fn validate_oci_contract(&self) -> Result<(), ActionError> {
        let spec = self.oci_spec.as_ref().expect("checked");
        if !self.command.is_empty() {
            return Err(ActionError::new(format!(
                "oci_image action {:?} must not declare a shell command",
                self.name
            )));
        }
        if self.network {
            return Err(ActionError::new(format!(
                "oci_image action {:?} must not allow network access",
                self.name
            )));
        }
        if !self.states.is_empty() {
            return Err(ActionError::new(format!(
                "oci_image action {:?} must not attach persistent states",
                self.name
            )));
        }
        if self.outputs.len() != 1
            || self
                .outputs
                .keys()
                .any(|name| self.output_kind(name) != ArtifactKind::File)
        {
            return Err(ActionError::new(format!(
                "oci_image action {:?} must declare exactly one regular-file output",
                self.name
            )));
        }
        if spec.os.is_empty() || spec.arch.is_empty() {
            return Err(ActionError::new(format!(
                "oci_image action {:?} must declare non-empty os and arch",
                self.name
            )));
        }
        if let Some(base) = &spec.base_input {
            if !self.inputs.contains_key(base) {
                return Err(ActionError::new(format!(
                    "oci_image action {:?} references missing base input {base:?}",
                    self.name
                )));
            }
        }
        for (name, input) in &self.inputs {
            validate::validate_input(name, input)?;
        }
        for (name, path) in &self.outputs {
            validate_logical_name("output name", name)?;
            validate_relative_path("output path", path, false)?;
        }
        Ok(())
    }

    fn validate_zip_extract_contract(&self) -> Result<(), ActionError> {
        let spec = self.zip_extract_spec.as_ref().expect("checked");
        if !self.command.is_empty() {
            return Err(ActionError::new(format!(
                "zip_extract action {:?} must not declare a shell command",
                self.name
            )));
        }
        if self.network {
            return Err(ActionError::new(format!(
                "zip_extract action {:?} must not allow network access",
                self.name
            )));
        }
        if !self.states.is_empty() {
            return Err(ActionError::new(format!(
                "zip_extract action {:?} must not attach persistent states",
                self.name
            )));
        }
        if self.outputs.len() != 1
            || self
                .outputs
                .keys()
                .any(|name| self.output_kind(name) != ArtifactKind::Tree)
        {
            return Err(ActionError::new(format!(
                "zip_extract action {:?} must declare exactly one Tree output",
                self.name
            )));
        }
        if !self.inputs.contains_key(&spec.input_name) {
            return Err(ActionError::new(format!(
                "zip_extract action {:?} references missing archive input {:?}",
                self.name, spec.input_name
            )));
        }
        if let Some(prefix) = &spec.strip_prefix {
            validate_relative_path("zip_extract strip_prefix", Path::new(prefix), false)?;
        }
        for (name, input) in &self.inputs {
            validate::validate_input(name, input)?;
        }
        for (name, path) in &self.outputs {
            validate_logical_name("output name", name)?;
            validate_relative_path("output path", path, false)?;
        }
        Ok(())
    }

    fn validate_command_contract(&self) -> Result<(), ActionError> {
        if self.execution_mode != ExecutionMode::Sealed {
            return Ok(());
        }

        let program = Path::new(&self.command[0]);
        if program.is_absolute() {
            if self
                .toolchains
                .values()
                .flat_map(Toolchain::read_only_roots)
                .any(|root| program.starts_with(root))
            {
                return Ok(());
            }
            return Err(ActionError::new(format!(
                "sealed action {:?} command `{}` is an absolute host path outside declared toolchain roots",
                self.name,
                program.display()
            )));
        }

        if self.command[0].contains('/') {
            validate_executable_path("sealed action command", program)?;
            return Ok(());
        }

        if self.toolchains.is_empty() {
            return Err(ActionError::new(format!(
                "sealed action {:?} command {:?} is resolved from PATH but declares no toolchain/runtime",
                self.name, self.command[0]
            )));
        }
        let Some(path) = self.env.get("PATH") else {
            return Err(ActionError::new(format!(
                "sealed action {:?} command {:?} is resolved from PATH but the action does not declare PATH",
                self.name, self.command[0]
            )));
        };
        validate_path_env(&self.name, path, &self.toolchains)
    }
}
