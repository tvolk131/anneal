//! First-party `browser_test(...)` rule for sealed headless browser tests
//! (such as pinned Playwright / Chromium) against runtime `service(...)` graphs.
//!
//! `browser_test` shares the `command_test` attribute model with three stricter
//! isolation invariants:
//!
//! 1. **Mandatory services:** `services` is required and non-empty so browser
//!    tests always target an isolated, sandbox-local application stack.
//! 2. **Private loopback only (Linux):** always requests
//!    [`LocalIpc::PrivateLoopback`] (`allows_network() == false`,
//!    `CachePolicy::NonCacheable`), running inside Linux `bwrap --unshare-net`
//!    private `127.0.0.1` / `localhost` and failing closed on macOS
//!    (`IsolatedLoopbackUnavailable`) rather than falling back to host networking.
//! 3. **Pinned browser toolchain only (no host browser):** resolves the browser
//!    toolchain (default `"playwright"`) strictly via pinned sources
//!    (`ANNEAL_TOOLCHAIN_MANIFEST` or `[toolchains.<name>]` in `anneal.toml`)
//!    with host PATH probing disabled, and blocks user `env` from overriding
//!    browser executable/download guard variables.

use std::collections::BTreeMap;
use std::path::Path;

use anneal_action::{Action, LocalIpc};

use crate::context::RuleContext;
use crate::providers::{resolve_routed_deps, route_data_inputs, Artifact, ProviderSet};
use crate::rule::{Analysis, Rule, RuleError};
use crate::rules::validate_user_env;
use crate::schema::{AttrSchema, AttrType};
use crate::toolchain::{resolve_base_runtime, resolve_named_toolchain, resolve_pinned_toolchain};

const DEFAULT_BROWSER_TOOLCHAIN: &str = "playwright";

const RESERVED_BROWSER_ENV_KEYS: &[&str] = &[
    "PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD",
    "PLAYWRIGHT_BROWSERS_PATH",
    "PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH",
    "PLAYWRIGHT_FIREFOX_EXECUTABLE_PATH",
    "PLAYWRIGHT_WEBKIT_EXECUTABLE_PATH",
    "PLAYWRIGHT_NODEJS_PATH",
    "ANNEAL_CHROMIUM",
    "ANNEAL_PLAYWRIGHT_CORE",
    "CHROME_BIN",
    "CHROMIUM_BIN",
    "CHROMIUM_EXECUTABLE_PATH",
];

pub const BROWSER_TEST_SCHEMA: &[AttrSchema] = &[
    AttrSchema::optional("srcs", AttrType::StringList),
    AttrSchema::optional("deps", AttrType::LabelOrMap),
    AttrSchema::required("services", AttrType::LabelList),
    AttrSchema::optional("toolchains", AttrType::StringList),
    AttrSchema::optional("env", AttrType::Dict),
    AttrSchema::required("cmd", AttrType::String),
    AttrSchema::optional("timeout_ms", AttrType::Int),
];

/// `browser_test(name, cmd, services, srcs?, deps?, toolchains?, env?, timeout_ms?)`
/// — sealed browser integration test running a pinned browser toolchain
/// (default `"playwright"`) against required runtime `services` inside Linux
/// private loopback (`LocalIpc::PrivateLoopback`, uncached, no host browser).
pub struct BrowserTest;

impl BrowserTest {
    /// Use the same browser-name convention during discovery and rule analysis.
    pub fn is_browser_toolchain(name: &str) -> bool {
        is_browser_toolchain_name(name)
    }
}

impl Rule for BrowserTest {
    fn kind(&self) -> &'static str {
        "browser_test"
    }

    fn schema(&self) -> &'static [AttrSchema] {
        BROWSER_TEST_SCHEMA
    }

    fn analyze(&self, ctx: &RuleContext) -> Result<Analysis, RuleError> {
        let direct_srcs = ctx.attrs().string_list_opt("srcs")?;
        let cmd = ctx.attrs().string("cmd")?;
        if cmd.trim().is_empty() {
            return Err(RuleError::Message(
                "browser_test: `cmd` must not be empty".to_owned(),
            ));
        }

        let Some(service_graph) = super::resolve_service_graph(ctx, "services", "browser_test")?
        else {
            return Err(RuleError::Message(
                "browser_test: `services` must declare at least one `service` target".to_owned(),
            ));
        };

        let mut inputs: Vec<Artifact> = Vec::new();
        for src in direct_srcs {
            inputs.push(ctx.source_artifact(Path::new(src))?);
        }
        inputs.extend(resolve_routed_deps(ctx, "deps", "browser_test")?);

        if inputs
            .iter()
            .any(|a| a.path.starts_with(".anneal-services"))
        {
            return Err(RuleError::Message(
                "browser_test: inputs under reserved `.anneal-services` directory are not allowed"
                    .to_owned(),
            ));
        }

        let srcs_joined = inputs
            .iter()
            .map(|a| a.path.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        let expanded = cmd.replace("$(SRCS)", &srcs_joined);

        let timeout_ms =
            super::int_opt_u64(ctx.attrs(), "timeout_ms", 100, 3_600_000, "browser_test")?;

        let user_env = ctx.attrs().string_map_opt("env")?;
        validate_user_env("browser_test", &user_env)?;
        validate_browser_user_env(&user_env)?;

        let runtime = resolve_base_runtime(ctx)?;
        let declared_toolchains = ctx.attrs().string_list_opt("toolchains")?;
        let has_explicit_browser_tc = declared_toolchains
            .iter()
            .any(|name| is_browser_toolchain_name(name));

        let mut ordered_toolchains: Vec<(&str, bool)> = Vec::new();
        if !has_explicit_browser_tc {
            ordered_toolchains.push((DEFAULT_BROWSER_TOOLCHAIN, true));
        }
        for name in declared_toolchains {
            let is_browser = is_browser_toolchain_name(name);
            if !ordered_toolchains.iter().any(|(n, _)| *n == name.as_str()) {
                ordered_toolchains.push((name.as_str(), is_browser));
            }
        }

        let (sup_python, sup_cmd) = super::prepare_supervisor(ctx)?;
        let action_id = format!("browser_test {}", ctx.label());
        let inner_command = vec!["sh".to_owned(), "-c".to_owned(), expanded];

        let mut builder = Action::builder(action_id, sup_cmd)
            .toolchain(runtime)
            .test_action();

        let mut merged_env: BTreeMap<String, String> = BTreeMap::new();
        for (tc_name, must_be_pinned) in ordered_toolchains {
            let (tc, tc_env) = if must_be_pinned {
                let (tc, tc_env) = resolve_pinned_toolchain(ctx, tc_name).map_err(|err| {
                    RuleError::Message(format!(
                        "browser_test: pinned browser toolchain `{tc_name}` is required \
                         (host browser fallback is forbidden); declare `toolchains.{tc_name}` \
                         in `ANNEAL_TOOLCHAIN_MANIFEST` or `[toolchains.{tc_name}]` in \
                         `anneal.toml` ({err})"
                    ))
                })?;
                if tc.is_host_probed() {
                    return Err(RuleError::Message(format!(
                        "browser_test: refuses to use host-probed browser toolchain `{tc_name}`"
                    )));
                }
                (tc, tc_env)
            } else {
                resolve_named_toolchain(ctx, tc_name)?
            };
            builder = builder.toolchain(tc);
            for (k, v) in tc_env {
                if let Some(prev) = merged_env.get(&k) {
                    if prev != &v {
                        return Err(RuleError::Message(format!(
                            "browser_test: toolchain `{tc_name}` sets env `{k}` to {v:?}, \
                             conflicting with {prev:?} from an earlier toolchain"
                        )));
                    }
                } else {
                    merged_env.insert(k, v);
                }
            }
        }

        // Offline / unprivileged-sandbox browser defaults (never override values
        // explicitly supplied by the pinned browser toolchain).
        merged_env
            .entry("PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD".to_owned())
            .or_insert_with(|| "1".to_owned());
        merged_env
            .entry("PLAYWRIGHT_SKIP_VALIDATE_HOST_REQUIREMENTS".to_owned())
            .or_insert_with(|| "true".to_owned());
        merged_env
            .entry("ANNEAL_BROWSER_TEST".to_owned())
            .or_insert_with(|| "1".to_owned());
        merged_env
            .entry("ANNEAL_BROWSER_SANDBOX_ARGS".to_owned())
            .or_insert_with(|| "--no-sandbox --disable-dev-shm-usage".to_owned());

        for (k, v) in merged_env {
            builder = builder.env(k, v);
        }

        builder = route_data_inputs(builder, &inputs).configured(ctx.config().clone(), Vec::new());
        if let Some(ms) = timeout_ms {
            builder = builder.timeout_ms(ms);
        }

        let builder = super::attach_services_with_ipc(
            ctx,
            builder,
            sup_python,
            &service_graph,
            LocalIpc::PrivateLoopback,
            inner_command,
            &user_env,
            "browser_test",
        )?;

        Ok(Analysis {
            actions: vec![builder.try_build()?],
            providers: ProviderSet::default(),
        })
    }
}

fn is_browser_toolchain_name(name: &str) -> bool {
    matches!(
        name,
        "playwright" | "chromium" | "chrome" | "firefox" | "webkit" | "browser"
    ) || name.starts_with("playwright-")
        || name.starts_with("playwright_")
        || name.starts_with("browser-")
        || name.starts_with("browser_")
}

fn validate_browser_user_env(env: &BTreeMap<String, String>) -> Result<(), RuleError> {
    for key in env.keys() {
        if RESERVED_BROWSER_ENV_KEYS.contains(&key.as_str()) {
            return Err(RuleError::Message(format!(
                "browser_test: `env` cannot override pinned browser variable `{key}`; \
                 provide browser paths via the pinned browser toolchain manifest"
            )));
        }
    }
    Ok(())
}
