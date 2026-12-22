//! A disposable client of a declared service. Lower the command through the
//! same rule and supervisor as CI, without editing BUILD or test history.
use crate::{config::ExecOptions, pipeline};
use anneal_core::{Configuration, Label};
use anneal_rules::{
    AttrValue, Attrs, CommandTest, ResolvedDep, Rule, RuleContext, SourcePathRecorder,
    StateRegistry,
};
use std::collections::BTreeSet;
use std::path::Path;

#[derive(clap::Args)]
pub struct Args {
    /// Service or alias to start, including its upstream services.
    target: String,
    /// Run this shell command inside the sandbox after readiness. Without it, probe readiness and stop.
    #[arg(long)]
    cmd: Option<String>,
    /// Additional named toolchain for the client (repeatable).
    #[arg(long = "toolchain")]
    tools: Vec<String>,
    /// Client input file, relative to the workspace root (repeatable).
    #[arg(long = "src")]
    files: Vec<String>,
    /// Bound the complete service session, including startup.
    #[arg(long, default_value_t = 120000, value_parser = clap::value_parser!(i64).range(100..=3600000))]
    timeout_ms: i64,
}

pub fn run(
    root: &Path,
    config: &Configuration,
    opts: &ExecOptions,
    args: Args,
) -> Result<i32, String> {
    if args.cmd.as_ref().is_some_and(|s| s.trim().is_empty()) {
        return Err("expected a non-empty --cmd".into());
    }
    let pipe = pipeline::analyze_target(&args.target, config, root, opts)?;
    let providers = pipe
        .graph
        .providers_for(&pipe.label)
        .filter(|p| p.service.is_some())
        .ok_or_else(|| format!("{} must provide a service", pipe.label))?;
    let deps = [ResolvedDep {
        label: pipe.label.clone(),
        providers,
    }];
    let label = Label::parse("//:anneal-dev-session").map_err(|e| e.to_string())?;
    // Do not let a real target impersonate the client or collide with its action.
    if pipe.graph.target(&label).is_some() {
        return Err(
            "reserved dev client label //:anneal-dev-session is already in this graph".into(),
        );
    }
    let attrs = Attrs::builder()
        .value("services", AttrValue::LabelList(vec![pipe.label.clone()]))
        .string(
            "cmd",
            args.cmd
                .unwrap_or_else(|| r#"echo "ready: $ANNEAL_SERVICES""#.into()),
        )
        .strings("toolchains", args.tools)
        .strings("srcs", args.files)
        .value("timeout_ms", AttrValue::Int(args.timeout_ms))
        .build();
    let client = CommandTest
        .analyze(
            &RuleContext::new(
                label,
                &attrs,
                config,
                root,
                pipe.exec.cas(),
                &deps,
                &SourcePathRecorder::default(),
                "command_test",
                &StateRegistry::new(),
                &BTreeSet::new(),
            )
            .with_host_toolchains(opts.host_toolchains),
        )
        .map_err(|e| e.to_string())?;
    let [action] = client.actions.as_slice() else {
        return Err("expected one supervised dev client".into());
    };
    let terminal = anneal_exec::Terminal {
        action: action.name().to_owned(),
        output: anneal_exec::TEST_RESULT_OUTPUT.into(),
    };
    let mut actions = pipe.actions;
    actions.extend(client.actions);
    let demanded = anneal_exec::demanded(&actions, std::slice::from_ref(&terminal));
    let results = pipe
        .exec
        .execute_graph(&demanded)
        .map_err(|e| e.to_string())?;
    if anneal_exec::is_cancelled() {
        return Ok(130);
    }
    for (action, result) in demanded.iter().zip(&results) {
        if action.name() == terminal.action {
            if let Some((ok, text)) = pipeline::read_test_result(&pipe.exec, result) {
                print!("{text}");
                return Ok(if ok { 0 } else { 1 });
            }
        }
        if !result.success() {
            pipeline::print_action_status(action, result);
        }
    }
    Err("dev client did not complete. Check service prerequisites".into())
}
