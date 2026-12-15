//! Cheap host checks. An optional label also exercises real analysis and tool resolution.
use crate::config::{open_workspace_store, ExecOptions};
use anneal_core::Configuration;
use serde_json::json;
use std::path::Path;

pub fn run(
    target: Option<&str>,
    root: &Path,
    config: &Configuration,
    opts: &ExecOptions,
) -> Result<i32, String> {
    if !root.is_dir() {
        return Err(format!("missing workspace directory {}", root.display()));
    }
    let store = open_workspace_store(root, opts.store_dir.as_deref())?;
    let mut issues = Vec::new();
    let sandbox = match anneal_exec::probe_sandbox() {
        Ok(grade) => {
            if opts.require_enforced && grade != anneal_exec::EnforcementGrade::Enforced {
                issues.push("This host cannot satisfy --require-enforced. Use a Linux runner with Bubblewrap.".to_string());
            }
            grade.to_string()
        }
        Err(err) => {
            issues.push(err);
            "unavailable".into()
        }
    };
    let warm = store.local_root().join("warm");
    let filesystem = match cow_core::probe_cow_support(store.store_root(), &warm) {
        Ok(cow_core::CloneKind::Cloned) => "copy-on-write",
        Ok(cow_core::CloneKind::Copied) => "copy fallback",
        Err(e) => {
            issues.push(format!("Store to warm-tree transfer failed: {e}"));
            "unavailable"
        }
    };
    let wrapper = anneal_exec::resolve_wrapper_binary();
    let targets = match target {
        Some(label) => {
            let mut quiet = opts.clone();
            quiet.json = true;
            quiet.auto_maintenance = false;
            match crate::pipeline::analyze_target(label, config, root, &quiet) {
                Ok(p) => {
                    if opts.machine_jobs.is_some()
                        && wrapper.is_none()
                        && p.actions.iter().any(anneal_exec::uses_rustc_wrapper)
                    {
                        issues.push("Install anneal-rustc-wrapper beside anneal to use --machine-jobs with Cargo.".into());
                    }
                    if opts.require_enforced
                        && p.actions
                            .iter()
                            .any(|a| a.toolchains().values().any(|t| t.is_host_probed()))
                    {
                        issues.push("Host toolchains cannot satisfy --require-enforced. Pin your toolchains.".into());
                    }
                    Some(1)
                }
                Err(e) => {
                    issues.push(e);
                    None
                }
            }
        }
        None => match anneal_loader::load_workspace(root, &anneal_rules::builtin_rules()) {
            Ok(graph) if !graph.is_empty() => Some(graph.len()),
            Ok(_) => {
                issues.push("No targets found. Try anneal init --dry-run.".into());
                Some(0)
            }
            Err(e) => {
                issues.push(e.to_string());
                None
            }
        },
    };
    let ok = issues.is_empty();
    if opts.json {
        println!(
            "{}",
            json!({"version":1,"ok":ok, "targets":targets,"sandbox":sandbox,"store":store.store_root(),
            "filesystem":filesystem,"rustc_wrapper":wrapper,"machine_jobs":opts.machine_jobs,"issues":issues})
        );
    } else {
        println!(
            "sandbox  {sandbox}\nstore    {} ({filesystem})",
            store.store_root().display()
        );
        println!(
            "wrapper  {}",
            wrapper.map_or_else(
                || "missing, Rust compiler reuse disabled".to_owned(),
                |p| p.display().to_string()
            )
        );
        if let Some(limit) = opts.machine_jobs {
            println!("shared budget  {limit} actions and {limit} rustc jobs");
        }
        if let Some(n) = targets {
            println!("targets  {n}");
        }
        for issue in issues {
            eprintln!("error: {issue}");
        }
    }
    Ok(i32::from(!ok))
}
