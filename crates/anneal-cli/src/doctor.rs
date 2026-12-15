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
    let mut warnings = Vec::new();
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
                    for target in p.graph.order() {
                        let Some(install) = p
                            .graph
                            .target_actions(target)
                            .unwrap_or_default()
                            .iter()
                            .find(|a| a.name().starts_with("pnpm_workspace install "))
                        else {
                            continue;
                        };
                        if let Some(warning) = install.toolchains().get("node").and_then(|tc| {
                            pnpm_warning(&root.join(target.package()), tc.bin_dirs())
                        }) {
                            warnings.push(format!("{target} {warning}"));
                        }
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
                issues.push("No targets found. Review detection with `anneal init --dry-run` or use `anneal rules` to define targets in BUILD or BUILD.anneal.".into());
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
            "filesystem":filesystem,"rustc_wrapper":wrapper,"machine_jobs":opts.machine_jobs,"issues":issues,"warnings":warnings})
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
        for warning in warnings {
            eprintln!("warning: {warning}");
        }
        for issue in issues {
            eprintln!("error: {issue}");
        }
    }
    Ok(i32::from(!ok))
}

// Read metadata for a standard pnpm installation without executing an arbitrary
// launcher (which could itself try to download the project's package manager).
// Corepack, standalone binaries and unknown layouts are inconclusive.
fn pnpm_warning(package: &Path, bins: &[std::path::PathBuf]) -> Option<String> {
    fn manifest(dir: &Path) -> Option<serde_json::Value> {
        let path = dir.join("package.json");
        let meta = path.symlink_metadata().ok()?;
        if !meta.is_file() || meta.len() > 1024 * 1024 {
            return None;
        }
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    let project = manifest(package)?;
    let pin = project["packageManager"].as_str()?.strip_prefix("pnpm@")?;
    let wanted = crate::init::parse_exact_semver(pin.split('+').next()?)?;
    let exe = bins
        .iter()
        .map(|b| b.join("pnpm"))
        .find(|p| p.is_file())?
        .canonicalize()
        .ok()?;
    let bin = exe.parent()?;
    if !bin.ends_with("bin") {
        return None;
    }
    let installed = manifest(bin.parent()?)?;
    if installed["name"] != "pnpm" {
        return None;
    }
    let actual = crate::init::parse_exact_semver(installed["version"].as_str()?)?;
    (wanted != actual).then(|| format!(
        "package.json requests pnpm@{wanted} but the resolved toolchain supplies pnpm@{actual}. Automatic version switching can fail offline. Select a Node toolchain with pnpm@{wanted} before building."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn pnpm_advice_requires_an_exact_pin_and_identifiable_toolchain() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let bin = root.join("installed/bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("pnpm"), "never run me").unwrap();
        let project = root.join("package.json");
        let installed = root.join("installed/package.json");
        let warning = || pnpm_warning(root, std::slice::from_ref(&bin));
        fs::write(&project, r#"{"packageManager":"pnpm@9.12.3+sha512.abc"}"#).unwrap();
        assert!(warning().is_none());
        fs::write(&installed, r#"{"name":"corepack","version":"1.0.0"}"#).unwrap();
        assert!(warning().is_none());
        fs::write(&installed, r#"{"name":"pnpm","version":"9.12.3"}"#).unwrap();
        assert!(warning().is_none());
        fs::write(&installed, r#"{"name":"pnpm","version":"11.1.2"}"#).unwrap();
        let message = warning().unwrap();
        assert!(message.contains("pnpm@9.12.3") && message.contains("pnpm@11.1.2"));
        fs::write(&project, r#"{"packageManager":"pnpm@^9"}"#).unwrap();
        assert!(warning().is_none());
    }
}
