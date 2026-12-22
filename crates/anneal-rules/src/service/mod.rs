//! First-party `service(...)` rule and in-sandbox runtime service graph wiring.
//!
//! A `service` target declares a runtime daemon (such as a Cargo binary
//! `//pkg:ws[bin:api]`, a custom command, or a pinned `postgres`/`redis` preset)
//! along with its arguments, environment, readiness probe, transitive upstream
//! `services`, and isolation transport (`unix` sockets portable across macOS and
//! Linux, or Linux `bwrap --unshare-net` private `loopback`).
//!
//! `service` targets emit no build actions of their own; instead they expose a
//! typed [`ServiceInfo`] provider (plus their executable/data files so
//! `anneal build` builds their prerequisites). Test rules (`command_test`,
//! `python_workspace`) consume `services = [...]` and execute the resolved
//! service graph inside a single sealed sandbox invocation via an isolated
//! Python supervisor (`supervisor.py`), ensuring:
//!
//! - topological startup and readiness gating (including nested service graphs);
//! - per-test private state and socket directories;
//! - continuous liveness monitoring and bounded service log capture on failure;
//! - reverse-order teardown on exit, timeout, or cancellation;
//! - uncached execution (`CachePolicy::NonCacheable`) and fail-closed isolation
//!   (no host network fallback).

mod browser;

pub use browser::BrowserTest;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use anneal_action::{ActionBuilder, ArtifactKind, CachePolicy, LocalIpc, Toolchain};
use anneal_core::Label;
use serde::Serialize;

use crate::attrs::{AttrError, AttrValue, Attrs};
use crate::context::RuleContext;
use crate::providers::{resolve_routed_deps, Artifact, ArtifactSource, FileSet, ProviderSet};
use crate::rule::{Analysis, Rule, RuleError};
use crate::rules::validate_user_env;
use crate::schema::{AttrSchema, AttrType};
use crate::toolchain::{resolve_base_runtime, resolve_executable, resolve_named_toolchain};

const SUPERVISOR_PY: &str = include_str!("supervisor.py");
const MANIFEST_REL_PATH: &str = ".anneal-services/manifest.json";

const DEFAULT_STARTUP_TIMEOUT_MS: u64 = 15_000;
const MAX_STARTUP_TIMEOUT_MS: u64 = 300_000;
const DEFAULT_READINESS_INTERVAL_MS: u64 = 50;
const DEFAULT_SOCKET_PROBE_TIMEOUT_MS: u64 = 1_000;
const DEFAULT_CMD_PROBE_TIMEOUT_MS: u64 = 2_000;
const DEFAULT_SHUTDOWN_TIMEOUT_MS: u64 = 3_000;
const DEFAULT_HEALTH_INTERVAL_MS: u64 = 250;

pub const SERVICE_SCHEMA: &[AttrSchema] = &[
    AttrSchema::optional("executable", AttrType::Label),
    AttrSchema::optional("cmd", AttrType::String),
    AttrSchema::optional("args", AttrType::StringList),
    AttrSchema::optional("srcs", AttrType::StringList),
    AttrSchema::optional("deps", AttrType::LabelOrMap),
    AttrSchema::optional("services", AttrType::LabelList),
    AttrSchema::optional("toolchains", AttrType::StringList),
    AttrSchema::optional("env", AttrType::Dict),
    AttrSchema::optional("export_env", AttrType::Dict),
    AttrSchema::optional("readiness", AttrType::Dict),
    AttrSchema::optional("network", AttrType::String),
    AttrSchema::optional("workdir", AttrType::String),
    AttrSchema::optional("startup_timeout_ms", AttrType::Int),
    AttrSchema::optional("shutdown_timeout_ms", AttrType::Int),
    AttrSchema::optional("health_interval_ms", AttrType::Int),
    AttrSchema::optional("preset", AttrType::String),
    AttrSchema::optional("init_sql", AttrType::StringList),
    AttrSchema::optional("init_cmd", AttrType::String),
];

/// Transport isolation mode for a [`Service`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceNetwork {
    /// Sandbox-private Unix domain sockets only (portable across macOS and Linux).
    Unix,
    /// Isolated private loopback (`127.0.0.1` / `localhost`) inside a Linux
    /// `bwrap --unshare-net` network namespace. Fails closed on platforms without
    /// private network namespaces (e.g. macOS).
    Loopback,
}

impl ServiceNetwork {
    fn as_str(self) -> &'static str {
        match self {
            ServiceNetwork::Unix => "unix",
            ServiceNetwork::Loopback => "loopback",
        }
    }
}

/// Built-in pinned service presets (`postgres`, `redis`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServicePreset {
    Postgres,
    Redis,
}

/// How a service process is launched inside the sealed sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceLaunch {
    /// Execute a single binary/script artifact with explicit argv arguments.
    Executable {
        artifact: Artifact,
        args: Vec<String>,
    },
    /// Execute a POSIX shell command using declared toolchains/inputs.
    Command { cmd: String },
    /// Execute a built-in pinned preset (`postgres` or `redis`) from a declared toolchain.
    Preset {
        kind: ServicePreset,
        args: Vec<String>,
        port: Option<u16>,
    },
}

/// Resolved toolchain and its declared environment attached to a service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceToolchain {
    pub toolchain: Toolchain,
    pub env: BTreeMap<String, String>,
}

/// Validated readiness probe specification for a service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceReadiness {
    None,
    UnixSocket {
        socket: Option<String>,
    },
    Tcp {
        host: String,
        port: u16,
    },
    HttpUnix {
        socket: Option<String>,
        path: String,
        method: String,
        status: Option<u16>,
        expect_body: Option<String>,
        headers: BTreeMap<String, String>,
    },
    HttpTcp {
        host: String,
        port: u16,
        path: String,
        method: String,
        status: Option<u16>,
        expect_body: Option<String>,
        headers: BTreeMap<String, String>,
    },
    RedisPingUnix {
        socket: Option<String>,
    },
    RedisPingTcp {
        host: String,
        port: u16,
    },
    Command {
        argv: Vec<String>,
        shell: bool,
    },
    File {
        path: String,
        contains: Option<String>,
    },
}

/// Polling/timeout parameters for a service readiness check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadinessTiming {
    pub timeout_ms: u64,
    pub interval_ms: u64,
    pub probe_timeout_ms: u64,
    pub active_health_check: bool,
}

/// One analyzed service node in a runtime service graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceNode {
    pub label: Label,
    pub name: String,
    pub slug: String,
    pub launch: ServiceLaunch,
    pub inputs: Vec<Artifact>,
    pub toolchains: Vec<ServiceToolchain>,
    pub env: BTreeMap<String, String>,
    pub export_env: BTreeMap<String, String>,
    pub readiness: ServiceReadiness,
    pub readiness_timing: ReadinessTiming,
    pub workdir: Option<PathBuf>,
    pub shutdown_timeout_ms: u64,
    pub health_interval_ms: u64,
    pub network: ServiceNetwork,
    pub needs_shell: bool,
    pub init_sql: Vec<PathBuf>,
    pub init_cmd: Option<String>,
}

/// Typed provider exposed by `service(...)` targets and forwarded through `alias(...)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceInfo {
    /// This service's own analyzed specification.
    pub node: ServiceNode,
    /// Transitive upstream services required before `node`, in topological startup order.
    pub upstream: Vec<ServiceNode>,
}

/// Flattened, deduplicated, topologically-ordered service graph for a test action.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedServiceGraph {
    nodes: Vec<ServiceNode>,
    required_ipc: LocalIpc,
}

impl ResolvedServiceGraph {
    pub(crate) fn required_ipc(&self) -> LocalIpc {
        self.required_ipc
    }

    #[allow(dead_code)]
    pub(crate) fn nodes(&self) -> &[ServiceNode] {
        &self.nodes
    }
}

/// `service(name, executable?, cmd?, preset?, args?, srcs?, deps?, services?, toolchains?, env?, export_env?, readiness?, network?, workdir?, ...)`
/// — declares a runtime service for integration tests (`command_test`, `python_workspace`).
pub struct Service;

impl Rule for Service {
    fn kind(&self) -> &'static str {
        "service"
    }

    fn schema(&self) -> &'static [AttrSchema] {
        SERVICE_SCHEMA
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        let attrs = ctx.attrs();
        let executable_label = label_opt(attrs, "executable")?;
        let cmd = attrs.string_opt("cmd")?;
        let preset_raw = attrs.string_opt("preset")?;
        let args = attrs.string_list_opt("args")?;

        let launch_sources = usize::from(executable_label.is_some())
            + usize::from(cmd.is_some())
            + usize::from(preset_raw.is_some());
        if launch_sources == 0 {
            return Err(RuleError::Message(
                "service: must specify exactly one of `executable`, `cmd`, or `preset`".to_owned(),
            ));
        }
        if launch_sources > 1 {
            return Err(RuleError::Message(
                "service: `executable`, `cmd`, and `preset` are mutually exclusive".to_owned(),
            ));
        }
        if cmd.is_some() && !args.is_empty() {
            return Err(RuleError::Message(
                "service: `args` cannot be combined with `cmd`; include arguments in `cmd` or use `executable`"
                    .to_owned(),
            ));
        }
        if let Some(c) = cmd {
            if c.trim().is_empty() {
                return Err(RuleError::Message(
                    "service: `cmd` must not be empty".to_owned(),
                ));
            }
        }

        let preset = match preset_raw {
            None => None,
            Some("postgres") => Some(ServicePreset::Postgres),
            Some("redis") => Some(ServicePreset::Redis),
            Some(other) => {
                return Err(RuleError::Message(format!(
                    "service: unknown `preset` {other:?} (supported: \"postgres\", \"redis\")"
                )));
            }
        };

        let explicit_network = match attrs.string_opt("network")? {
            None => None,
            Some("unix") => Some(ServiceNetwork::Unix),
            Some("loopback") => Some(ServiceNetwork::Loopback),
            Some(other) => {
                return Err(RuleError::Message(format!(
                    "service: invalid `network` {other:?} (expected \"unix\" or \"loopback\")"
                )));
            }
        };

        let startup_timeout_override = int_opt_u64(
            attrs,
            "startup_timeout_ms",
            1,
            MAX_STARTUP_TIMEOUT_MS,
            "service",
        )?;
        let shutdown_timeout_ms = int_opt_u64(attrs, "shutdown_timeout_ms", 50, 60_000, "service")?
            .unwrap_or(DEFAULT_SHUTDOWN_TIMEOUT_MS);
        let health_interval_ms = int_opt_u64(attrs, "health_interval_ms", 20, 60_000, "service")?
            .unwrap_or(DEFAULT_HEALTH_INTERVAL_MS);

        let workdir = match attrs.string_opt("workdir")? {
            None => None,
            Some(raw) => Some(clean_relative_subdir(raw, "service", "workdir")?),
        };

        let env = attrs.string_map_opt("env")?;
        validate_user_env("service", &env)?;
        let export_env = attrs.string_map_opt("export_env")?;
        validate_user_env("service", &export_env)?;

        let (readiness, readiness_timing, network, preset_port) = parse_readiness_and_network(
            attrs.dict_opt("readiness")?,
            explicit_network,
            preset,
            startup_timeout_override,
        )?;

        // Resolve executable artifact if provided.
        let mut provided_files = Vec::new();
        let launch = if let Some(exe_label) = executable_label {
            let exe_art = resolve_executable_artifact(ctx, exe_label)?;
            provided_files.push(exe_art.clone());
            ServiceLaunch::Executable {
                artifact: exe_art,
                args: args.to_vec(),
            }
        } else if let Some(cmd_str) = cmd {
            ServiceLaunch::Command {
                cmd: cmd_str.to_owned(),
            }
        } else {
            let kind = preset.expect("checked launch_sources == 1");
            ServiceLaunch::Preset {
                kind,
                args: args.to_vec(),
                port: preset_port,
            }
        };

        // Resolve direct srcs and routed deps for this service.
        let mut inputs = Vec::new();
        for src in attrs.string_list_opt("srcs")? {
            inputs.push(ctx.source_artifact(Path::new(src))?);
        }
        if attrs.get("deps").is_some() {
            inputs.extend(resolve_routed_deps(ctx, "deps", "service")?);
        }

        // Check for path collisions inside this service's own staged tree.
        let mut seen_paths = BTreeSet::new();
        if let ServiceLaunch::Executable { artifact, .. } = &launch {
            seen_paths.insert(artifact.path.clone());
        }
        for art in &inputs {
            if !seen_paths.insert(art.path.clone()) {
                return Err(RuleError::Message(format!(
                    "service: duplicate input path `{}` (check `executable`, `srcs`, and `deps`)",
                    art.path.display()
                )));
            }
            provided_files.push(art.clone());
        }

        // Validate and stage declarative database/service initialization fixtures.
        let init_sql_raw = attrs.string_list_opt("init_sql")?;
        if !init_sql_raw.is_empty() && preset != Some(ServicePreset::Postgres) {
            return Err(RuleError::Message(
                "service: `init_sql` is only supported with `preset = \"postgres\"`; \
                 use `init_cmd` for custom service initialization"
                    .to_owned(),
            ));
        }
        let mut init_sql = Vec::with_capacity(init_sql_raw.len());
        for raw_sql in init_sql_raw {
            let norm = clean_relative_subdir(raw_sql, "service", "init_sql")?;
            let covered_by_existing = inputs.iter().any(|art| match art.kind {
                ArtifactKind::Tree => norm == art.path || norm.starts_with(&art.path),
                ArtifactKind::File | ArtifactKind::Executable => art.path == norm,
            });
            if !covered_by_existing {
                let art = ctx.source_artifact(&norm)?;
                if !seen_paths.insert(art.path.clone()) {
                    return Err(RuleError::Message(format!(
                        "service: `init_sql` path `{}` collides with another staged input",
                        art.path.display()
                    )));
                }
                provided_files.push(art.clone());
                inputs.push(art);
            }
            init_sql.push(norm);
        }

        let init_cmd = match attrs.string_opt("init_cmd")? {
            None => None,
            Some(c) if c.trim().is_empty() => {
                return Err(RuleError::Message(
                    "service: `init_cmd` must not be empty".to_owned(),
                ));
            }
            Some(c) => Some(c.to_owned()),
        };

        // Resolve toolchains (with default pinned toolchain name for presets).
        let declared_toolchains = attrs.string_list_opt("toolchains")?;
        let mut tc_names: Vec<String> = declared_toolchains.to_vec();
        if tc_names.is_empty() {
            if let Some(p) = preset {
                tc_names.push(match p {
                    ServicePreset::Postgres => "postgres".to_owned(),
                    ServicePreset::Redis => "redis".to_owned(),
                });
            }
        }

        let mut toolchains = Vec::new();
        let mut merged_tc_env: BTreeMap<String, String> = BTreeMap::new();
        for tc_name in &tc_names {
            let (tc, tc_env) = resolve_named_toolchain(ctx, tc_name)?;
            for (k, v) in &tc_env {
                if let Some(prev) = merged_tc_env.get(k) {
                    if prev != v {
                        return Err(RuleError::Message(format!(
                            "service: toolchain `{tc_name}` sets env `{k}` to {v:?}, \
                             conflicting with {prev:?} from an earlier toolchain"
                        )));
                    }
                } else {
                    merged_tc_env.insert(k.clone(), v.clone());
                }
            }
            toolchains.push(ServiceToolchain {
                toolchain: tc,
                env: tc_env,
            });
        }

        let needs_shell = matches!(
            &launch,
            ServiceLaunch::Command { .. }
                | ServiceLaunch::Preset {
                    kind: ServicePreset::Postgres,
                    ..
                }
        ) || matches!(&readiness, ServiceReadiness::Command { shell: true, .. })
            || init_cmd.is_some();

        if needs_shell {
            let base = resolve_base_runtime(ctx)?;
            if !toolchains.iter().any(|t| t.toolchain.name() == base.name()) {
                toolchains.push(ServiceToolchain {
                    toolchain: base,
                    env: BTreeMap::new(),
                });
            }
        }

        // Resolve transitive upstream `services`.
        let upstream_labels = label_list_opt(attrs, "services")?;
        let upstream = collect_service_nodes(ctx, &upstream_labels, "service")?;

        let label = ctx.label().clone();
        let name = label.target().to_owned();
        let slug = service_slug(&name);

        // Validate no slug collision with upstream services.
        for up in &upstream {
            if up.label != label && up.slug == slug {
                return Err(RuleError::Message(format!(
                    "service {label}: env slug `ANNEAL_SERVICE_{slug}_*` collides with upstream service {}",
                    up.label
                )));
            }
        }

        let node = ServiceNode {
            label,
            name,
            slug,
            launch,
            inputs,
            toolchains,
            env,
            export_env,
            readiness,
            readiness_timing,
            workdir,
            shutdown_timeout_ms,
            health_interval_ms,
            network,
            needs_shell,
            init_sql,
            init_cmd,
        };

        let files = (!provided_files.is_empty()).then_some(FileSet {
            files: provided_files,
        });

        Ok(Analysis {
            actions: Vec::new(),
            providers: ProviderSet {
                files,
                groups: BTreeMap::new(),
                service: Some(ServiceInfo { node, upstream }),
            },
        })
    }
}

/// Resolve a test rule's optional `services = [...]` attribute into a flattened,
/// deduplicated, topologically-ordered service graph. Returns `Ok(None)` when
/// `services` is absent or empty.
pub(crate) fn resolve_service_graph(
    ctx: &RuleContext,
    attr_name: &str,
    rule_name: &str,
) -> Result<Option<ResolvedServiceGraph>, RuleError> {
    let labels = label_list_opt(ctx.attrs(), attr_name)?;
    if labels.is_empty() {
        return Ok(None);
    }
    let nodes = collect_service_nodes(ctx, &labels, rule_name)?;
    let required_ipc = if nodes.iter().any(|n| n.network == ServiceNetwork::Loopback) {
        LocalIpc::PrivateLoopback
    } else {
        LocalIpc::UnixSockets
    };
    Ok(Some(ResolvedServiceGraph {
        nodes,
        required_ipc,
    }))
}

/// Resolve the isolated Python toolchain and command vector for the in-sandbox
/// service supervisor.
pub(crate) fn prepare_supervisor(ctx: &RuleContext) -> Result<(Toolchain, Vec<String>), RuleError> {
    let (python_tc, python_bin) = resolve_executable(ctx, "python", "python3")?;
    let command = vec![
        python_bin,
        "-I".to_owned(),
        "-S".to_owned(),
        "-B".to_owned(),
        "-c".to_owned(),
        SUPERVISOR_PY.to_owned(),
        MANIFEST_REL_PATH.to_owned(),
    ];
    Ok((python_tc, command))
}

/// Attach a resolved service graph to a test action builder:
/// - mounts the supervisor's Python toolchain and all service toolchains;
/// - stages every service's executable and data inputs under collision-free
///   `.anneal-services/<idx>-<name>/` directories (non-mirrored);
/// - writes `.anneal-services/manifest.json` into CAS;
/// - sets `LocalIpc` (never `network = true`) and `CachePolicy::NonCacheable`.
pub(crate) fn attach_services(
    ctx: &RuleContext,
    builder: ActionBuilder,
    supervisor_python: Toolchain,
    graph: &ResolvedServiceGraph,
    test_command: Vec<String>,
    test_env: &BTreeMap<String, String>,
    rule_name: &str,
) -> Result<ActionBuilder, RuleError> {
    attach_services_with_ipc(
        ctx,
        builder,
        supervisor_python,
        graph,
        LocalIpc::UnixSockets,
        test_command,
        test_env,
        rule_name,
    )
}

/// Whether `test_network = "loopback"` lets this target's tests use localhost.
pub(crate) fn test_loopback(ctx: &RuleContext, rule_name: &str) -> Result<bool, RuleError> {
    match ctx.attrs().get("test_network") {
        None => Ok(false),
        Some(AttrValue::String(s)) if s == "loopback" => Ok(true),
        Some(_) => Err(RuleError::Message(format!(
            "{rule_name}: `test_network` only supports \"loopback\""
        ))),
    }
}

/// Give a test localhost. Linux isolates it in the sandbox's own network
/// namespace. macOS shares the host's, so the verdict can depend on services
/// Anneal cannot see and must not be cached.
pub(crate) fn allow_loopback(builder: ActionBuilder) -> ActionBuilder {
    if cfg!(target_os = "macos") {
        builder
            .local_ipc(LocalIpc::HostLoopback)
            .cache_policy(CachePolicy::NonCacheable)
    } else {
        builder.local_ipc(LocalIpc::PrivateLoopback)
    }
}

/// Like [`attach_services`], while enforcing at least `min_ipc` (for example
/// [`LocalIpc::PrivateLoopback`] on `browser_test`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn attach_services_with_ipc(
    ctx: &RuleContext,
    mut builder: ActionBuilder,
    supervisor_python: Toolchain,
    graph: &ResolvedServiceGraph,
    min_ipc: LocalIpc,
    test_command: Vec<String>,
    test_env: &BTreeMap<String, String>,
    rule_name: &str,
) -> Result<ActionBuilder, RuleError> {
    builder = builder.toolchain(supervisor_python);

    let needs_shell = graph.nodes.iter().any(|n| n.needs_shell);
    let sh_bin = if needs_shell {
        let (base_tc, sh_path) = resolve_executable(ctx, "posix-runtime", "sh")?;
        builder = builder.toolchain(base_tc);
        Some(sh_path)
    } else {
        None
    };

    let mut manifest_services = Vec::with_capacity(graph.nodes.len());
    for (idx, node) in graph.nodes.iter().enumerate() {
        let stage_dir = format!(
            ".anneal-services/{idx:02}-{}",
            sanitize_dir_name(&node.name)
        );
        let stage_root = PathBuf::from(&stage_dir);

        let mut bin_dirs = Vec::new();
        let mut toolchain_env = BTreeMap::new();
        for stc in &node.toolchains {
            builder = builder.toolchain(stc.toolchain.clone());
            for dir in stc.toolchain.bin_dirs() {
                let s = dir.to_string_lossy().into_owned();
                if !bin_dirs.contains(&s) {
                    bin_dirs.push(s);
                }
            }
            for (k, v) in &stc.env {
                toolchain_env.insert(k.clone(), v.clone());
            }
        }

        let launch_json = match &node.launch {
            ServiceLaunch::Executable { artifact, args } => {
                let staged_rel = stage_root.join(&artifact.path);
                let input_key = format!("svc:{idx}:exec:{}", artifact.path.to_string_lossy());
                builder = add_service_artifact(
                    builder,
                    input_key,
                    staged_rel,
                    &artifact.source,
                    ArtifactKind::Executable,
                );
                ManifestLaunch::Executable {
                    rel_path: artifact.path.to_string_lossy().into_owned(),
                    args: args.clone(),
                }
            }
            ServiceLaunch::Command { cmd } => ManifestLaunch::Command { cmd: cmd.clone() },
            ServiceLaunch::Preset { kind, args, port } => match kind {
                ServicePreset::Postgres => ManifestLaunch::PresetPostgres {
                    args: args.clone(),
                    port: *port,
                },
                ServicePreset::Redis => ManifestLaunch::PresetRedis {
                    args: args.clone(),
                    port: *port,
                },
            },
        };

        for (art_idx, art) in node.inputs.iter().enumerate() {
            let staged_rel = stage_root.join(&art.path);
            let input_key = format!("svc:{idx}:in:{art_idx}:{}", art.path.to_string_lossy());
            builder = add_service_artifact(builder, input_key, staged_rel, &art.source, art.kind);
        }

        manifest_services.push(ManifestService {
            label: node.label.to_string(),
            name: node.name.clone(),
            slug: node.slug.clone(),
            stage_dir,
            workdir: node
                .workdir
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            network: node.network.as_str().to_owned(),
            launch: launch_json,
            bin_dirs,
            toolchain_env,
            env: node.env.clone(),
            export_env: node.export_env.clone(),
            readiness: ManifestReadiness::from(&node.readiness),
            readiness_timing: ManifestTiming {
                timeout_ms: node.readiness_timing.timeout_ms,
                interval_ms: node.readiness_timing.interval_ms,
                probe_timeout_ms: node.readiness_timing.probe_timeout_ms,
            },
            active_health_check: node.readiness_timing.active_health_check,
            shutdown_timeout_ms: node.shutdown_timeout_ms,
            health_interval_ms: node.health_interval_ms,
            init_sql: node
                .init_sql
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
            init_cmd: node.init_cmd.clone(),
        });
    }

    let manifest = SupervisorManifest {
        version: 1,
        sh_bin,
        services: manifest_services,
        test_command,
        test_env: test_env.clone(),
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| {
        RuleError::Message(format!("{rule_name}: serializing service manifest: {e}"))
    })?;
    let manifest_digest = ctx.put_bytes(&manifest_bytes)?;
    let effective_ipc = match (graph.required_ipc(), min_ipc) {
        (LocalIpc::PrivateLoopback, _) | (_, LocalIpc::PrivateLoopback) => {
            LocalIpc::PrivateLoopback
        }
        (LocalIpc::UnixSockets, _) | (_, LocalIpc::UnixSockets) => LocalIpc::UnixSockets,
        _ => LocalIpc::None,
    };
    builder = builder
        .source_input(MANIFEST_REL_PATH, MANIFEST_REL_PATH, manifest_digest)
        .local_ipc(effective_ipc)
        .cache_policy(CachePolicy::NonCacheable);

    Ok(builder)
}

fn add_service_artifact(
    builder: ActionBuilder,
    input_key: String,
    dest: PathBuf,
    source: &ArtifactSource,
    kind: ArtifactKind,
) -> ActionBuilder {
    match (source, kind) {
        (ArtifactSource::Source(digest), ArtifactKind::File) => {
            builder.source_input(input_key, dest, *digest)
        }
        (ArtifactSource::Source(digest), ArtifactKind::Executable) => {
            // `data_executable_input` with `InputSource::Blob` never mirrors to tree.
            builder.data_executable_input(
                input_key,
                dest,
                anneal_action::InputSource::Blob(*digest),
            )
        }
        (ArtifactSource::Source(digest), ArtifactKind::Tree) => {
            builder.data_tree_input(input_key, dest, anneal_action::InputSource::Blob(*digest))
        }
        (ArtifactSource::Output { action, name }, ArtifactKind::File) => {
            builder.dependency_input(input_key, dest, action, name)
        }
        (ArtifactSource::Output { action, name }, ArtifactKind::Executable) => {
            builder.dependency_executable_input(input_key, dest, action, name)
        }
        (ArtifactSource::Output { action, name }, ArtifactKind::Tree) => {
            builder.dependency_tree_input(input_key, dest, action, name)
        }
    }
}

fn collect_service_nodes(
    ctx: &RuleContext,
    labels: &[Label],
    rule_name: &str,
) -> Result<Vec<ServiceNode>, RuleError> {
    let mut out: Vec<ServiceNode> = Vec::new();
    let mut seen_labels: BTreeSet<Label> = BTreeSet::new();
    let mut seen_slugs: BTreeMap<String, Label> = BTreeMap::new();

    for dep_label in labels {
        let dep = ctx
            .deps()
            .iter()
            .find(|d| &d.label == dep_label)
            .ok_or_else(|| {
                RuleError::Message(format!(
                    "{rule_name}: `services` dependency {dep_label} was not resolved"
                ))
            })?;
        let info = dep.providers.service.as_ref().ok_or_else(|| {
            RuleError::Message(format!(
                "{rule_name}: `services` dependency {dep_label} is not a `service` target"
            ))
        })?;

        for node in info.upstream.iter().chain(std::iter::once(&info.node)) {
            if seen_labels.insert(node.label.clone()) {
                if let Some(existing) = seen_slugs.insert(node.slug.clone(), node.label.clone()) {
                    return Err(RuleError::Message(format!(
                        "{rule_name}: services {existing} and {} collide on env slug `ANNEAL_SERVICE_{}_*`; \
                         give each service in a test graph a distinct target name",
                        node.label, node.slug
                    )));
                }
                out.push(node.clone());
            }
        }
    }
    Ok(out)
}

fn resolve_executable_artifact(
    ctx: &RuleContext,
    exe_label: &Label,
) -> Result<Artifact, RuleError> {
    let dep = ctx
        .deps()
        .iter()
        .find(|d| &d.label == exe_label)
        .ok_or_else(|| {
            RuleError::Message(format!(
                "service: `executable` dependency {exe_label} was not resolved"
            ))
        })?;
    let files = dep
        .providers
        .files
        .as_ref()
        .map(|fs| fs.files.as_slice())
        .unwrap_or(&[]);
    match files {
        [art] if art.kind != ArtifactKind::Tree => Ok(Artifact {
            path: art.path.clone(),
            source: art.source.clone(),
            kind: ArtifactKind::Executable,
        }),
        [art] => Err(RuleError::Message(format!(
            "service: `executable` dependency {exe_label} resolved to a directory tree (`{}`), \
             expected a single executable file (e.g. `//pkg:ws[bin:my-server]`)",
            art.path.display()
        ))),
        [] => Err(RuleError::Message(format!(
            "service: `executable` dependency {exe_label} exposes no files"
        ))),
        many => Err(RuleError::Message(format!(
            "service: `executable` dependency {exe_label} exposes {} files; \
             select a single executable subtarget (e.g. `//pkg:ws[bin:<name>]`)",
            many.len()
        ))),
    }
}

fn parse_readiness_and_network(
    dict: Option<&BTreeMap<String, AttrValue>>,
    explicit_network: Option<ServiceNetwork>,
    preset: Option<ServicePreset>,
    startup_timeout_override: Option<u64>,
) -> Result<
    (
        ServiceReadiness,
        ReadinessTiming,
        ServiceNetwork,
        Option<u16>,
    ),
    RuleError,
> {
    if let Some(d) = dict {
        let allowed_keys = [
            "kind",
            "socket",
            "host",
            "port",
            "path",
            "method",
            "status",
            "expect_body",
            "headers",
            "cmd",
            "argv",
            "contains",
            "timeout_ms",
            "interval_ms",
            "probe_timeout_ms",
            "active_health_check",
        ];
        for key in d.keys() {
            if !allowed_keys.contains(&key.as_str()) {
                return Err(RuleError::Message(format!(
                    "service: unknown key {key:?} in `readiness` (supported: {})",
                    allowed_keys.join(", ")
                )));
            }
        }
    }

    let timeout_ms = match (
        dict.and_then(|d| d.get("timeout_ms")),
        startup_timeout_override,
    ) {
        (Some(v), _) => dict_u64("readiness.timeout_ms", v, 1, MAX_STARTUP_TIMEOUT_MS)?,
        (None, Some(v)) => v,
        (None, None) => DEFAULT_STARTUP_TIMEOUT_MS,
    };
    let interval_ms = match dict.and_then(|d| d.get("interval_ms")) {
        Some(v) => dict_u64("readiness.interval_ms", v, 5, 10_000)?,
        None => DEFAULT_READINESS_INTERVAL_MS,
    };
    let active_health_check = match dict.and_then(|d| d.get("active_health_check")) {
        Some(AttrValue::Bool(b)) => *b,
        Some(_) => {
            return Err(RuleError::Message(
                "service: `readiness.active_health_check` must be a bool".to_owned(),
            ));
        }
        None => false,
    };

    // Preset defaults when `readiness` is omitted.
    let Some(d) = dict else {
        let network = explicit_network.unwrap_or(ServiceNetwork::Unix);
        let (readiness, default_probe_ms, preset_port) = match preset {
            Some(ServicePreset::Postgres) => {
                let port = 5432u16;
                let cmd = match network {
                    ServiceNetwork::Unix => {
                        format!("pg_isready -h \"$ANNEAL_SERVICE_SOCK_DIR\" -p {port} -U postgres")
                    }
                    ServiceNetwork::Loopback => {
                        format!("pg_isready -h 127.0.0.1 -p {port} -U postgres")
                    }
                };
                (
                    ServiceReadiness::Command {
                        argv: vec![cmd],
                        shell: true,
                    },
                    DEFAULT_CMD_PROBE_TIMEOUT_MS,
                    Some(port),
                )
            }
            Some(ServicePreset::Redis) => match network {
                ServiceNetwork::Unix => (
                    ServiceReadiness::RedisPingUnix { socket: None },
                    DEFAULT_SOCKET_PROBE_TIMEOUT_MS,
                    None,
                ),
                ServiceNetwork::Loopback => (
                    ServiceReadiness::RedisPingTcp {
                        host: "127.0.0.1".to_owned(),
                        port: 6379,
                    },
                    DEFAULT_SOCKET_PROBE_TIMEOUT_MS,
                    Some(6379),
                ),
            },
            None => (
                ServiceReadiness::None,
                DEFAULT_SOCKET_PROBE_TIMEOUT_MS,
                None,
            ),
        };
        return Ok((
            readiness,
            ReadinessTiming {
                timeout_ms,
                interval_ms,
                probe_timeout_ms: default_probe_ms,
                active_health_check,
            },
            network,
            preset_port,
        ));
    };

    let kind = d.get("kind").and_then(AttrValue::as_str).ok_or_else(|| {
        RuleError::Message(
            "service: `readiness` dict requires string field `kind` \
                 (\"unix_socket\", \"tcp\", \"http\", \"command\", \"file\", or \"none\")"
                .to_owned(),
        )
    })?;

    let explicit_probe_ms = match d.get("probe_timeout_ms") {
        Some(v) => Some(dict_u64("readiness.probe_timeout_ms", v, 50, 60_000)?),
        None => None,
    };

    let (readiness, inferred_network, default_probe_ms, preset_port) = match kind {
        "none" => (
            ServiceReadiness::None,
            explicit_network.unwrap_or(ServiceNetwork::Unix),
            DEFAULT_SOCKET_PROBE_TIMEOUT_MS,
            None,
        ),
        "unix_socket" => {
            let socket = dict_str_opt(d, "socket", "readiness")?;
            (
                ServiceReadiness::UnixSocket { socket },
                explicit_network.unwrap_or(ServiceNetwork::Unix),
                DEFAULT_SOCKET_PROBE_TIMEOUT_MS,
                None,
            )
        }
        "tcp" => {
            if explicit_network == Some(ServiceNetwork::Unix) {
                return Err(RuleError::Message(
                    "service: `readiness.kind = \"tcp\"` requires `network = \"loopback\"`, \
                     which conflicts with `network = \"unix\"`"
                        .to_owned(),
                ));
            }
            let host = validate_loopback_host(
                dict_str_opt(d, "host", "readiness")?
                    .as_deref()
                    .unwrap_or("127.0.0.1"),
            )?;
            let port = dict_port(d, "port", "readiness")?;
            (
                ServiceReadiness::Tcp { host, port },
                ServiceNetwork::Loopback,
                DEFAULT_SOCKET_PROBE_TIMEOUT_MS,
                Some(port),
            )
        }
        "http" => {
            let path = dict_str_opt(d, "path", "readiness")?.unwrap_or_else(|| "/".to_owned());
            if !path.starts_with('/') {
                return Err(RuleError::Message(format!(
                    "service: `readiness.path` must start with `/`, got {path:?}"
                )));
            }
            let method =
                dict_str_opt(d, "method", "readiness")?.unwrap_or_else(|| "GET".to_owned());
            if method != "GET" && method != "HEAD" {
                return Err(RuleError::Message(format!(
                    "service: `readiness.method` must be \"GET\" or \"HEAD\", got {method:?}"
                )));
            }
            let status = match d.get("status") {
                Some(v) => Some(dict_u64("readiness.status", v, 100, 599)? as u16),
                None => None,
            };
            let expect_body = dict_str_opt(d, "expect_body", "readiness")?;
            let headers = match d.get("headers") {
                None => BTreeMap::new(),
                Some(AttrValue::Dict(h)) => {
                    let mut out = BTreeMap::new();
                    for (k, v) in h {
                        let s = v.as_str().ok_or_else(|| {
                            RuleError::Message(format!(
                                "service: `readiness.headers[{k:?}]` must be a string"
                            ))
                        })?;
                        out.insert(k.clone(), s.to_owned());
                    }
                    out
                }
                Some(_) => {
                    return Err(RuleError::Message(
                        "service: `readiness.headers` must be a dict of strings".to_owned(),
                    ));
                }
            };
            let has_port = d.contains_key("port");
            let has_socket = d.contains_key("socket");
            if has_port && has_socket {
                return Err(RuleError::Message(
                    "service: `readiness` for HTTP cannot specify both `port` and `socket`"
                        .to_owned(),
                ));
            }
            if has_port || explicit_network == Some(ServiceNetwork::Loopback) {
                if explicit_network == Some(ServiceNetwork::Unix) {
                    return Err(RuleError::Message(
                        "service: HTTP `readiness` with `port` conflicts with `network = \"unix\"`"
                            .to_owned(),
                    ));
                }
                let host = validate_loopback_host(
                    dict_str_opt(d, "host", "readiness")?
                        .as_deref()
                        .unwrap_or("127.0.0.1"),
                )?;
                let port = dict_port(d, "port", "readiness")?;
                (
                    ServiceReadiness::HttpTcp {
                        host,
                        port,
                        path,
                        method,
                        status,
                        expect_body,
                        headers,
                    },
                    ServiceNetwork::Loopback,
                    DEFAULT_SOCKET_PROBE_TIMEOUT_MS,
                    Some(port),
                )
            } else {
                let socket = dict_str_opt(d, "socket", "readiness")?;
                (
                    ServiceReadiness::HttpUnix {
                        socket,
                        path,
                        method,
                        status,
                        expect_body,
                        headers,
                    },
                    ServiceNetwork::Unix,
                    DEFAULT_SOCKET_PROBE_TIMEOUT_MS,
                    None,
                )
            }
        }
        "command" => {
            let cmd = dict_str_opt(d, "cmd", "readiness")?;
            let argv = match d.get("argv") {
                None => None,
                Some(AttrValue::StringList(v)) => Some(v.clone()),
                Some(_) => {
                    return Err(RuleError::Message(
                        "service: `readiness.argv` must be a list of strings".to_owned(),
                    ));
                }
            };
            let readiness = match (cmd, argv) {
                (Some(c), None) if !c.trim().is_empty() => ServiceReadiness::Command {
                    argv: vec![c],
                    shell: true,
                },
                (None, Some(v)) if !v.is_empty() && !v[0].is_empty() => ServiceReadiness::Command {
                    argv: v,
                    shell: false,
                },
                (Some(_), Some(_)) => {
                    return Err(RuleError::Message(
                        "service: `readiness` for command cannot specify both `cmd` and `argv`"
                            .to_owned(),
                    ));
                }
                _ => {
                    return Err(RuleError::Message(
                        "service: `readiness.kind = \"command\"` requires non-empty `cmd` or `argv`"
                            .to_owned(),
                    ));
                }
            };
            let port = if d.contains_key("port") {
                Some(dict_port(d, "port", "readiness")?)
            } else {
                None
            };
            (
                readiness,
                explicit_network.unwrap_or(ServiceNetwork::Unix),
                DEFAULT_CMD_PROBE_TIMEOUT_MS,
                port,
            )
        }
        "file" => {
            let path = dict_str_opt(d, "path", "readiness")?.ok_or_else(|| {
                RuleError::Message(
                    "service: `readiness.kind = \"file\"` requires string field `path`".to_owned(),
                )
            })?;
            if path.is_empty() {
                return Err(RuleError::Message(
                    "service: `readiness.path` must not be empty".to_owned(),
                ));
            }
            let contains = dict_str_opt(d, "contains", "readiness")?;
            (
                ServiceReadiness::File { path, contains },
                explicit_network.unwrap_or(ServiceNetwork::Unix),
                DEFAULT_SOCKET_PROBE_TIMEOUT_MS,
                None,
            )
        }
        other => {
            return Err(RuleError::Message(format!(
                "service: unsupported `readiness.kind` {other:?} \
                 (expected \"unix_socket\", \"tcp\", \"http\", \"command\", \"file\", or \"none\")"
            )));
        }
    };

    Ok((
        readiness,
        ReadinessTiming {
            timeout_ms,
            interval_ms,
            probe_timeout_ms: explicit_probe_ms.unwrap_or(default_probe_ms),
            active_health_check,
        },
        inferred_network,
        preset_port,
    ))
}

fn validate_loopback_host(host: &str) -> Result<String, RuleError> {
    match host {
        "127.0.0.1" | "localhost" | "::1" => Ok(host.to_owned()),
        other => Err(RuleError::Message(format!(
            "service: TCP readiness `host` must be loopback (\"127.0.0.1\", \"localhost\", or \"::1\"), \
             got {other:?}; non-loopback network targets are forbidden in sealed services"
        ))),
    }
}

fn dict_str_opt(
    d: &BTreeMap<String, AttrValue>,
    key: &str,
    prefix: &str,
) -> Result<Option<String>, RuleError> {
    match d.get(key) {
        None => Ok(None),
        Some(AttrValue::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(RuleError::Message(format!(
            "service: `{prefix}.{key}` must be a string"
        ))),
    }
}

fn dict_u64(field: &str, val: &AttrValue, min: u64, max: u64) -> Result<u64, RuleError> {
    let AttrValue::Int(n) = val else {
        return Err(RuleError::Message(format!(
            "service: `{field}` must be an integer"
        )));
    };
    if *n < min as i64 || *n > max as i64 {
        return Err(RuleError::Message(format!(
            "service: `{field}` must be between {min} and {max}, got {n}"
        )));
    }
    Ok(*n as u64)
}

fn dict_port(d: &BTreeMap<String, AttrValue>, key: &str, prefix: &str) -> Result<u16, RuleError> {
    let Some(val) = d.get(key) else {
        return Err(RuleError::Message(format!(
            "service: `{prefix}` requires integer `{key}` (1..=65535)"
        )));
    };
    Ok(dict_u64(&format!("{prefix}.{key}"), val, 1, 65535)? as u16)
}

fn label_opt<'a>(attrs: &'a Attrs, name: &str) -> Result<Option<&'a Label>, RuleError> {
    match attrs.get(name) {
        None => Ok(None),
        Some(AttrValue::Label(l)) => Ok(Some(l)),
        Some(_) => Err(RuleError::Attr(AttrError::WrongType {
            name: name.to_owned(),
            expected: "label",
        })),
    }
}

fn label_list_opt(attrs: &Attrs, name: &str) -> Result<Vec<Label>, RuleError> {
    match attrs.get(name) {
        None => Ok(Vec::new()),
        Some(AttrValue::LabelList(v)) => Ok(v.clone()),
        Some(_) => Err(RuleError::Attr(AttrError::WrongType {
            name: name.to_owned(),
            expected: "label list",
        })),
    }
}

pub(crate) fn int_opt_u64(
    attrs: &Attrs,
    name: &str,
    min: u64,
    max: u64,
    rule_name: &str,
) -> Result<Option<u64>, RuleError> {
    match attrs.get(name) {
        None => Ok(None),
        Some(AttrValue::Int(n)) => {
            if *n < min as i64 || *n > max as i64 {
                return Err(RuleError::Message(format!(
                    "{rule_name}: `{name}` must be between {min} and {max}, got {n}"
                )));
            }
            Ok(Some(*n as u64))
        }
        Some(_) => Err(RuleError::Attr(AttrError::WrongType {
            name: name.to_owned(),
            expected: "int",
        })),
    }
}

fn clean_relative_subdir(raw: &str, rule: &str, attr: &str) -> Result<PathBuf, RuleError> {
    let mut normalized = PathBuf::new();
    for comp in Path::new(raw).components() {
        match comp {
            Component::Normal(seg) => normalized.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(RuleError::Message(format!(
                    "{rule}: `{attr}` {raw:?} must be a clean relative path"
                )));
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(RuleError::Message(format!(
            "{rule}: `{attr}` must not be empty"
        )));
    }
    Ok(normalized)
}

fn service_slug(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_uppercase());
        } else {
            out.push('_');
        }
    }
    if out.is_empty() || out.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        out.insert(0, '_');
    }
    out
}

fn sanitize_dir_name(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "svc".to_owned()
    } else {
        out
    }
}

// --- Serialized runtime manifest consumed by `supervisor.py` -----------------

#[derive(Serialize)]
struct SupervisorManifest {
    version: u32,
    sh_bin: Option<String>,
    services: Vec<ManifestService>,
    test_command: Vec<String>,
    test_env: BTreeMap<String, String>,
}

#[derive(Serialize)]
struct ManifestService {
    label: String,
    name: String,
    slug: String,
    stage_dir: String,
    workdir: Option<String>,
    network: String,
    launch: ManifestLaunch,
    bin_dirs: Vec<String>,
    toolchain_env: BTreeMap<String, String>,
    env: BTreeMap<String, String>,
    export_env: BTreeMap<String, String>,
    readiness: ManifestReadiness,
    readiness_timing: ManifestTiming,
    active_health_check: bool,
    shutdown_timeout_ms: u64,
    health_interval_ms: u64,
    init_sql: Vec<String>,
    init_cmd: Option<String>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ManifestLaunch {
    Executable {
        rel_path: String,
        args: Vec<String>,
    },
    Command {
        cmd: String,
    },
    PresetPostgres {
        args: Vec<String>,
        port: Option<u16>,
    },
    PresetRedis {
        args: Vec<String>,
        port: Option<u16>,
    },
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum ManifestReadiness {
    None,
    UnixSocket {
        socket: Option<String>,
    },
    Tcp {
        host: String,
        port: u16,
    },
    HttpUnix {
        socket: Option<String>,
        path: String,
        method: String,
        status: Option<u16>,
        expect_body: Option<String>,
        headers: BTreeMap<String, String>,
    },
    HttpTcp {
        host: String,
        port: u16,
        path: String,
        method: String,
        status: Option<u16>,
        expect_body: Option<String>,
        headers: BTreeMap<String, String>,
    },
    RedisPingUnix {
        socket: Option<String>,
    },
    RedisPingTcp {
        host: String,
        port: u16,
    },
    Command {
        argv: Vec<String>,
        shell: bool,
    },
    File {
        path: String,
        contains: Option<String>,
    },
}

impl From<&ServiceReadiness> for ManifestReadiness {
    fn from(r: &ServiceReadiness) -> Self {
        match r {
            ServiceReadiness::None => ManifestReadiness::None,
            ServiceReadiness::UnixSocket { socket } => ManifestReadiness::UnixSocket {
                socket: socket.clone(),
            },
            ServiceReadiness::Tcp { host, port } => ManifestReadiness::Tcp {
                host: host.clone(),
                port: *port,
            },
            ServiceReadiness::HttpUnix {
                socket,
                path,
                method,
                status,
                expect_body,
                headers,
            } => ManifestReadiness::HttpUnix {
                socket: socket.clone(),
                path: path.clone(),
                method: method.clone(),
                status: *status,
                expect_body: expect_body.clone(),
                headers: headers.clone(),
            },
            ServiceReadiness::HttpTcp {
                host,
                port,
                path,
                method,
                status,
                expect_body,
                headers,
            } => ManifestReadiness::HttpTcp {
                host: host.clone(),
                port: *port,
                path: path.clone(),
                method: method.clone(),
                status: *status,
                expect_body: expect_body.clone(),
                headers: headers.clone(),
            },
            ServiceReadiness::RedisPingUnix { socket } => ManifestReadiness::RedisPingUnix {
                socket: socket.clone(),
            },
            ServiceReadiness::RedisPingTcp { host, port } => ManifestReadiness::RedisPingTcp {
                host: host.clone(),
                port: *port,
            },
            ServiceReadiness::Command { argv, shell } => ManifestReadiness::Command {
                argv: argv.clone(),
                shell: *shell,
            },
            ServiceReadiness::File { path, contains } => ManifestReadiness::File {
                path: path.clone(),
                contains: contains.clone(),
            },
        }
    }
}

#[derive(Serialize)]
struct ManifestTiming {
    timeout_ms: u64,
    interval_ms: u64,
    probe_timeout_ms: u64,
}
