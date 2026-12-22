//! Isolate independent executions from one another and from the caller's
//! result cache. Only evidence and conflicts cross the subprocess boundary.
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Read};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime};

use anneal_action::{
    action_digest, action_family_digest, ArtifactKind, CachePolicy, ExecutionMode,
};
use anneal_core::{Configuration, Digest};
use anneal_store::{detect_conflict, parse_entry, serialize_entry, ActionCache};
use serde::{Deserialize, Serialize};

use crate::config::{open_workspace_store, ExecOptions};
use crate::reproducibility::{self, Args, Observation};

#[derive(Serialize, Deserialize)]
struct Report {
    name: String,
    key: String,
    family: String,
    eligible: bool,
    result: String,
    previews: BTreeMap<String, String>,
}

pub fn run(
    args: Args,
    root: &Path,
    config: &Configuration,
    opts: &ExecOptions,
    index: Option<u32>,
) -> Result<i32, String> {
    if let Some(index) = index {
        let reports = observe(args.target(), root, config, opts, index, args.diagnose())?;
        println!(
            "{}",
            serde_json::to_string(&reports).map_err(|e| e.to_string())?
        );
        return Ok(0);
    }
    let store = open_workspace_store(root, opts.store_dir.as_deref())?;
    let guard = store.lock().map_err(|e| e.to_string())?;
    Ok(reproducibility::run(
        args,
        opts.json,
        |_, i| replay(i),
        |first, other, count| {
            record(
                guard.actions(),
                first,
                other,
                count,
                opts.admission.quarantine_family,
            )
            .map_err(|e| e.to_string())
        },
    ))
}

fn record(
    cache: &ActionCache,
    a: &Observation,
    b: &Observation,
    count: u32,
    families: bool,
) -> io::Result<()> {
    if a.key != b.key || a.family != b.family {
        return Err(io::Error::other("different execution identities"));
    }
    let quarantine = |x, y, reason| -> io::Result<()> {
        cache.quarantine(&a.key, x, y, reason)?;
        if families {
            cache.quarantine_family(&a.family, &a.key)?;
        }
        cache.record_regression(&a.family, &a.key)
    };
    if let Some(reason) = detect_conflict(&a.result, &b.result) {
        return quarantine(&a.result, &b.result, reason);
    }
    if !a.eligible || !b.eligible {
        return Ok(());
    }
    if families && cache.family_quarantined(&a.family)? {
        return Err(io::Error::other("action family quarantined"));
    }
    // The store compares the active mapping and prior evidence under
    // the same shard lock used by concurrent publishers.
    if let Err(e) = cache.record_validation(&a.key, &a.result, count) {
        if anneal_store::is_quarantine_error(&e) {
            if families {
                cache.quarantine_family(&a.family, &a.key)?;
            }
            cache.record_regression(&a.family, &a.key)?;
        }
        return Err(e);
    }
    cache.record_progress(&a.family, &a.key, count)
}

// Preserve every configuration axis and CLI flag. The child cannot publish to
// the invoking store. Vary the ambient environment only in the child process.
fn replay(index: u32) -> Result<Vec<Observation>, String> {
    if anneal_exec::is_cancelled() {
        return Err("cancelled".into());
    }
    let output = Command::new(std::env::current_exe().map_err(|e| e.to_string())?)
        .args(std::env::args_os().skip(1))
        .arg("--replay-index")
        .arg(index.to_string())
        .env(
            "TZ",
            if index.is_multiple_of(2) {
                "UTC"
            } else {
                "Pacific/Honolulu"
            },
        )
        .env("PYTHONHASHSEED", (u64::from(index) + 1).to_string())
        .env(
            "SOURCE_DATE_EPOCH",
            (946684800 + u64::from(index) * 86400).to_string(),
        )
        .env_remove("ANNEAL_REMOTE_CACHE")
        .env_remove("ANNEAL_REMOTE_CACHE_TOKEN")
        .env_remove("ANNEAL_REMOTE_VERIFY_KEY_FILE")
        .env_remove("ANNEAL_REMOTE_SIGNING_KEY_FILE")
        .env_remove("ANNEAL_REMOTE_TRUST_VALIDATION")
        .output()
        .map_err(|e| format!("starting independent build: {e}"))?;
    if !output.status.success() {
        let message = serde_json::from_slice::<serde_json::Value>(&output.stdout)
            .ok()
            .and_then(|v| v["error"]["message"].as_str().map(String::from))
            .unwrap_or_else(|| String::from_utf8_lossy(&output.stderr).trim().to_owned());
        return Err(format!(
            "independent build {} failed ({}): {message}",
            u64::from(index) + 1,
            output.status
        ));
    }
    let reports: Vec<Report> = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("invalid replay report: {e}"))?;
    reports
        .into_iter()
        .map(|r| {
            Ok(Observation {
                name: r.name,
                key: Digest::from_hex(&r.key).map_err(|e| e.to_string())?,
                family: Digest::from_hex(&r.family).map_err(|e| e.to_string())?,
                result: parse_entry(&r.result).map_err(|e| e.to_string())?,
                eligible: r.eligible,
                previews: r.previews,
            })
        })
        .collect()
}

fn observe(
    target: &str,
    root: &Path,
    config: &Configuration,
    opts: &ExecOptions,
    index: u32,
    diagnose: bool,
) -> Result<Vec<Report>, String> {
    let tmp = tempfile::Builder::new()
        .prefix("anneal-replay-")
        .tempdir()
        .map_err(|e| e.to_string())?;
    let tmp = tmp.path().canonicalize().map_err(|e| e.to_string())?;
    let root = root.canonicalize().map_err(|e| e.to_string())?;
    let mut opts = opts.clone();
    let store = opts
        .store_dir
        .clone()
        .or_else(|| std::env::var_os("ANNEAL_STORE_DIR").map(Into::into))
        .filter(|p| p != Path::new("local"))
        .and_then(|p| p.canonicalize().ok());
    if let Some(store) = store.as_ref().filter(|p| *p == &root) {
        return Err(format!(
            "store and workspace have the same path {}",
            store.display()
        ));
    }
    stage(&root, &tmp, &tmp, store.as_deref(), index)
        .map_err(|e| format!("staging fresh workspace: {e}"))?;
    opts.auto_maintenance = false;
    opts.remote_cache = None;
    opts.store_dir = Some("local".into());
    opts.recheck_cache = true;
    opts.json = true;
    opts.verbose = false;
    // Use the original checkout only to resolve the same Git-based execution
    // mode as a regular build. All sources, state, and CAS data are private.
    let p = crate::pipeline::analyze_single(target, config, &tmp, &opts, false, &root)?;
    let actions = anneal_analysis::demanded_actions(&p.graph, &p.label, false);
    if actions.is_empty() {
        return Err("target has no build actions to compare".into());
    }
    if actions
        .iter()
        .any(|a| a.execution_mode() != ExecutionMode::Sealed)
    {
        return Err("reproducibility checks require sealed actions".into());
    }
    let exec = p.exec.rustc_cache(false).warm_reuse(false);
    let results = exec.execute_graph(&actions).map_err(|e| e.to_string())?;
    let outputs: HashMap<_, _> = actions
        .iter()
        .zip(&results)
        .map(|(a, r)| (a.name(), &r.outputs))
        .collect();
    let mut reports = Vec::new();
    for (action, r) in actions.iter().zip(&results) {
        let name = crate::explain::identifier(action.name());
        // A failed producer has a real exit status to compare. Its skipped
        // dependents have neither a resolved key nor a result. Preserve other
        // observations so an independent conflict still gets quarantined.
        if r.skipped_dependency.is_some() {
            continue;
        }
        let mut resolved = action.clone();
        resolved
            .resolve_outputs_with(|producer, output| outputs.get(producer)?.get(output).copied())
            .map_err(|e| e.to_string())?;
        let a = exec
            .effective_action(&resolved)
            .map_err(|e| e.to_string())?;
        if (r.cache_hit || r.remote_cache_hit)
            && !matches!(a.cache_policy(), CachePolicy::FixedOutput { .. })
        {
            return Err(format!("unexpected reuse of {name} in fresh build"));
        }
        let mut previews = BTreeMap::new();
        if diagnose {
            for (output, digest) in r.outputs.iter().take(16) {
                if a.output_kind(output) == ArtifactKind::Tree {
                    continue;
                }
                if let Some(file) = exec.cas().open_blob(digest).map_err(|e| e.to_string())? {
                    let mut bytes = Vec::new();
                    file.take(4097)
                        .read_to_end(&mut bytes)
                        .map_err(|e| e.to_string())?;
                    if bytes.len() <= 4096 && !bytes.contains(&0) {
                        if let Ok(s) = String::from_utf8(bytes) {
                            previews.insert(output.clone(), s);
                        }
                    }
                }
            }
        }
        reports.push(Report {
            name,
            key: action_digest(&a).to_hex(),
            family: action_family_digest(&a).to_hex(),
            eligible: exec.deterministic_cache_eligible(&a)
                && !a.is_test()
                && a.state_owner().is_none()
                && !a.allows_network()
                && !r.outputs.is_empty(),
            result: serialize_entry(&r.stored()),
            previews,
        });
    }
    Ok(reports)
}

fn stage(src: &Path, dst: &Path, tmp: &Path, store: Option<&Path>, index: u32) -> io::Result<()> {
    let mut entries = fs::read_dir(src)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    if !index.is_multiple_of(2) {
        entries.reverse();
    }
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name();
        let ty = entry.file_type()?;
        if path == tmp
            || Some(path.as_path()) == store
            || matches!(name.to_str(), Some(".git" | ".hg" | ".svn" | ".anneal"))
            || (ty.is_dir() && matches!(name.to_str(), Some("target" | "node_modules")))
        {
            continue;
        }
        let dest = dst.join(&name);
        if ty.is_dir() {
            fs::create_dir(&dest)?;
            stage(&path, &dest, tmp, store, index)?;
        } else if ty.is_file() {
            fs::copy(&path, &dest)?;
            fs::File::open(&dest)?.set_modified(
                SystemTime::UNIX_EPOCH + Duration::from_secs(946684800 + index as u64 * 86400),
            )?;
        } else if ty.is_symlink() {
            // Never follow a symlink while staging. A relative link must stay
            // inside the copy even after resolving its parent components.
            let link = fs::read_link(&path)?;
            // Nix creates an absolute result link at the checkout root.
            // Only the pinned toolchain manifest may supply that closure.
            if dst == tmp && name == "result" && link.starts_with("/nix/store") {
                continue;
            }
            let mut depth = dst.strip_prefix(tmp).unwrap().components().count();
            for part in link.components() {
                match part {
                    std::path::Component::Normal(_) => depth += 1,
                    std::path::Component::CurDir => (),
                    std::path::Component::ParentDir if depth > 0 => depth -= 1,
                    _ => {
                        return Err(io::Error::other(format!(
                            "symlink leaves workspace: {}",
                            path.display()
                        )))
                    }
                }
            }
            std::os::unix::fs::symlink(link, dest)?;
        } else {
            return Err(io::Error::other(format!(
                "special file: {}",
                path.display()
            )));
        }
    }
    Ok(())
}
