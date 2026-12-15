//! Successful builds publish small descriptors under the workspace lock. Only
//! inspection reads artifact bodies. The records are hints, never GC roots.
use anneal_action::{Action, ArtifactKind};
use anneal_analysis::ActionGraph;
use anneal_core::{Digest, Label};
use anneal_exec::ActionResult;
use anneal_rules::{Artifact, ArtifactSource};
use anneal_snapshot::tree::{TreeEntry, TreeEntryKind};
use anneal_store::Store;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Item {
    path: String,
    kind: String,
    digest: String,
    // Tree manifest length is not the size of its files.
    bytes: Option<u64>,
}
type Outputs = Vec<Item>;

#[derive(Serialize, Deserialize)]
struct Record {
    target: String,
    current: Outputs,
    previous: Option<Outputs>,
}
fn path(local: &Path, target: &str) -> PathBuf {
    local
        .join("outputs-v1")
        .join(format!("{}.json", Digest::of(target.as_bytes()).to_hex()))
}

#[derive(Default)]
pub struct Products(BTreeMap<String, Vec<Artifact>>);
impl Products {
    pub fn add(&mut self, graph: &ActionGraph, label: &Label, requested: String) {
        // Record dependency defaults only when every output was actually
        // produced. Analysis can include targets that demand pruning skips.
        for dependency in graph.order() {
            if dependency != &label.base() && !self.0.contains_key(&dependency.to_string()) {
                self.select(graph, dependency, dependency.to_string());
            }
        }
        self.select(graph, label, requested);
    }

    fn select(&mut self, graph: &ActionGraph, label: &Label, requested: String) {
        let mut files = graph
            .providers_for(label)
            .and_then(|p| p.files)
            .unwrap_or_default()
            .files;
        files.retain(|a| matches!(a.source, ArtifactSource::Output { .. }));
        files.sort_by(|a, b| a.path.cmp(&b.path));
        self.0.insert(requested, files);
    }

    pub fn record(self, store: &Store, actions: &[Action], results: &[ActionResult]) -> Vec<Value> {
        let by_name = actions
            .iter()
            .zip(results)
            .filter(|(_, r)| r.success())
            .map(|(a, r)| (a.name(), r))
            .collect::<BTreeMap<_, _>>();
        let mut warnings = vec![];
        for (target, files) in self.0 {
            let p = path(store.local_root(), &target);
            if files.is_empty() && !p.is_file() {
                continue;
            }
            let Some(current) = files
                .iter()
                .map(|a| {
                    let ArtifactSource::Output { action, name } = &a.source else {
                        return None;
                    };
                    let digest = by_name.get(action.as_str())?.outputs.get(name)?;
                    let kind = match a.kind {
                        ArtifactKind::File => "file",
                        ArtifactKind::Executable => "executable",
                        ArtifactKind::Tree => "tree",
                    };
                    let bytes = if a.kind == ArtifactKind::Tree {
                        None
                    } else {
                        store
                            .cas()
                            .open_blob(digest)
                            .ok()
                            .flatten()?
                            .metadata()
                            .ok()
                            .map(|m| m.len())
                    };
                    Some(Item {
                        path: a.path.to_str()?.into(),
                        kind: kind.into(),
                        digest: digest.to_hex(),
                        bytes,
                    })
                })
                .collect::<Option<Outputs>>()
            else {
                continue;
            };
            let raw = fs::read(&p).ok();
            let previous = raw
                .as_deref()
                .and_then(|r| serde_json::from_slice::<Record>(r).ok())
                .filter(|r| r.target == target)
                .map(|r| r.current);
            if let Some(old) = &previous {
                for lost in old
                    .iter()
                    .filter(|o| !current.iter().any(|c| c.path == o.path))
                {
                    warnings.push(json!({"code":"output_removed","target":target,"path":lost.path,"message":format!("{target} no longer exports {}",lost.path)}));
                }
            }
            if let Err(e) = crate::history::save(
                &p,
                raw.as_deref(),
                &Record {
                    target: target.clone(),
                    current,
                    previous,
                },
            ) {
                eprintln!("warning: recording outputs for {target}: {e}");
            }
        }
        warnings
    }
}

fn blob(store: &Store, hex: &str) -> Result<fs::File, String> {
    let digest = Digest::from_hex(hex).map_err(|e| e.to_string())?;
    store.cas().open_blob(&digest).map_err(|e|e.to_string())?.ok_or_else(||format!("artifact {hex} missing from the selected store (possibly collected). Rebuild the revision you want to inspect"))
}

fn members(store: &Store, item: &Item) -> Result<Vec<(TreeEntry, u64)>, String> {
    let name = item.path.to_ascii_lowercase();
    if item.kind == "tree" {
        let digest = Digest::from_hex(&item.digest).map_err(|e| e.to_string())?;
        return anneal_snapshot::tree::decode_manifest(store.cas(), &digest)
            .map_err(|e| format!("reading {} (rebuild if collected): {e}", item.path))?
            .into_iter()
            .map(|entry| {
                let bytes = match &entry.kind {
                    TreeEntryKind::File { digest, .. } => blob(store, &digest.to_hex())?
                        .metadata()
                        .map_err(|e| e.to_string())?
                        .len(),
                    _ => 0,
                };
                Ok((entry, bytes))
            })
            .collect();
    }
    if name.ends_with(".zip") || name.ends_with(".whl") {
        const LIMIT: u64 = 256 * 1024 * 1024;
        let mut data = vec![];
        blob(store, &item.digest)?
            .take(LIMIT + 1)
            .read_to_end(&mut data)
            .map_err(|e| e.to_string())?;
        if data.len() as u64 > LIMIT {
            return Err("ZIP exceeds inspection limit of 256 MiB".into());
        }
        anneal_exec::inspect_zip(&data)
    } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
        crate::tar_members::inspect(flate2::read::MultiGzDecoder::new(blob(
            store,
            &item.digest,
        )?))
    } else if name.ends_with(".tar") {
        crate::tar_members::inspect(blob(store, &item.digest)?)
    } else {
        Ok(vec![])
    }
}

#[derive(Clone, Copy)]
pub enum View<'a> {
    Outputs,
    Inspect {
        files: bool,
        text: bool,
        output: Option<&'a str>,
    },
    Diff,
}

type Entries = BTreeMap<(String, Option<String>), Value>;
fn expand(store: &Store, outputs: &Outputs) -> Result<Entries, String> {
    let mut all = Entries::new();
    for item in outputs {
        let mut bytes = 0u64;
        for (entry, len) in
            members(store, item).map_err(|e| format!("inspecting {}: {e}", item.path))?
        {
            let path = entry.path.to_str().ok_or("non-UTF-8 member path")?;
            let mut row = match entry.kind {
                TreeEntryKind::Dir => json!({"kind":"dir"}),
                TreeEntryKind::Symlink(target) => json!({"kind":"symlink","target":target}),
                TreeEntryKind::File { digest, executable } => {
                    json!({"kind":if executable{"executable"}else{"file"},"digest":digest.to_hex()})
                }
            };
            row["bytes"] = json!(len);
            bytes = bytes.checked_add(len).ok_or("artifact size overflow")?;
            if all
                .insert((item.path.clone(), Some(path.into())), row)
                .is_some()
            {
                return Err(format!("duplicate member {path:?}"));
            }
        }
        let mut row = json!(item);
        if item.kind == "tree" {
            row["bytes"] = json!(bytes)
        }
        all.insert((item.path.clone(), None), row);
    }
    Ok(all)
}

fn delta(before: &Entries, after: &Entries) -> Vec<Value> {
    let mut changes = Vec::new();
    for key in before.keys().chain(after.keys()).collect::<BTreeSet<_>>() {
        let old = before.get(key);
        let new = after.get(key);
        let change = match (old, new) {
            _ if old == new => continue,
            (None, _) => "added",
            (_, None) => "removed",
            _ => "changed",
        };
        let size = |r: Option<&Value>| r.and_then(|v| v["bytes"].as_u64()).unwrap_or(0) as i128;
        changes.push(json!({
            "output":key.0,"member":key.1,"change":change,
            "before":old,"after":new,"bytes_delta":size(new)-size(old),
        }));
    }
    changes
}

pub fn show(
    root: &Path,
    store_dir: Option<&Path>,
    target: &str,
    view: View<'_>,
    json: bool,
) -> Result<i32, String> {
    let target = Label::parse(target).map_err(|e| e.to_string())?.to_string();
    let p = path(&root.join(".anneal/local"), &target);
    let read = || -> Result<Record, String> {
        let data = fs::read(&p).map_err(|e| {
            format!("no recorded outputs for {target} ({e}). Run anneal build '{target}' first")
        })?;
        let record: Record =
            serde_json::from_slice(&data).map_err(|e| format!("invalid output history: {e}"))?;
        if record.target != target {
            return Err("output history target mismatch".into());
        }
        Ok(record)
    };
    if !p.exists() {
        return Err(format!(
            "no recorded outputs for {target}. Run anneal build '{target}' first"
        ));
    }
    let mut report = json!({"version":1,"ok":true,"target":target});
    let mut lines = vec![];
    if matches!(view, View::Outputs) {
        let record = read()?;
        for item in &record.current {
            lines.push(format!(
                "{}  {}  {}  {}",
                item.kind,
                item.path.escape_debug(),
                item.bytes
                    .map_or_else(|| "tree".into(), |n| format!("{n} B")),
                item.digest
            ));
        }
        report["outputs"] = json!(record.current);
    } else {
        let store = crate::config::open_workspace_store(root, store_dir)?;
        let _guard = store.lock().map_err(|e| e.to_string())?;
        let mut record = read()?;
        if let View::Inspect {
            files,
            text,
            output,
        } = view
        {
            if let Some(output) = output {
                record.current.retain(|f| f.path == output);
                if record.current.is_empty() {
                    return Err(format!(
                        "unknown output {output:?}. See anneal outputs {}",
                        crate::plan::shell_arg(&target)
                    ));
                }
            }
            if text {
                let [file] = record.current.as_slice() else {
                    return Err(
                        "--text requires a single output. Select a path from anneal outputs".into(),
                    );
                };
                if file.kind != "file" {
                    return Err("--text requires a regular file".into());
                }
                let mut data = Vec::new();
                const LIMIT: u64 = 1024 * 1024;
                blob(&store, &file.digest)?
                    .take(LIMIT + 1)
                    .read_to_end(&mut data)
                    .map_err(|e| e.to_string())?;
                if data.len() as u64 > LIMIT {
                    return Err("--text is limited to 1 MiB. Export with build --out FILE".into());
                }
                let content = std::str::from_utf8(&data).map_err(|_| "output is not UTF-8")?;
                if content
                    .chars()
                    .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
                {
                    return Err("output contains non-text control characters".into());
                }
                if json {
                    report["output"] = json!(file);
                    report["text"] = json!(content);
                    println!("{report}");
                } else {
                    print!("{content}")
                }
                return Ok(0);
            }
            let current = expand(&store, &record.current)?;
            let mut outputs = vec![];
            for item in &record.current {
                let mut row = current[&(item.path.clone(), None)].clone();
                let mut contents = vec![];
                lines.push(format!(
                    "{}  {}  {} B  {}",
                    item.kind,
                    item.path.escape_debug(),
                    row["bytes"],
                    item.digest
                ));
                for ((output, member), info) in &current {
                    if output != &item.path {
                        continue;
                    }
                    let Some(name) = member else { continue };
                    let mut file = info.clone();
                    file["path"] = json!(name);
                    if files || contents.len() < 20 {
                        lines.push(format!(
                            "  {}  {} B  {}",
                            info["kind"].as_str().unwrap(),
                            info["bytes"],
                            name.escape_debug()
                        ));
                    }
                    contents.push(file);
                }
                if !files && contents.len() > 20 {
                    lines.push(format!(
                        "  ... {} more. Use --files to show all.",
                        contents.len() - 20
                    ));
                }
                row["files"] = json!(contents);
                outputs.push(row);
            }
            report["outputs"] = json!(outputs);
        } else {
            let previous = record
                .previous
                .ok_or_else(|| format!("no previous successful build recorded for {target}"))?;
            let current = expand(&store, &record.current)?;
            let changes = delta(&expand(&store, &previous)?, &current);
            for row in &changes {
                let mut name = row["output"].as_str().unwrap().to_owned();
                if let Some(member) = row["member"].as_str() {
                    name.push_str(" / ");
                    name.push_str(member)
                }
                lines.push(format!(
                    "{}  {}  {:+} B",
                    row["change"].as_str().unwrap(),
                    name.escape_debug(),
                    row["bytes_delta"].as_i64().unwrap_or_default()
                ));
            }
            if changes.is_empty() {
                lines.push("No output changes.".into());
            }
            report["against"] = json!("previous");
            report["changes"] = json!(changes);
        }
    }
    if json {
        println!("{report}")
    } else {
        println!("Last successful build of {target}\n{}", lines.join("\n"))
    }
    Ok(0)
}
