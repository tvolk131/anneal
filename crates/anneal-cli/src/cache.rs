//! Inspect, exchange evidence and manage the local cache.

use anneal_core::Digest;
use anneal_store::progress::{Progress, ProgressSummary, MAX_RECORD_BYTES};
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::path::Path;

use anneal_store::{
    low_space_advisory, pressure_target, DiskProbe, DiskSpace, FreeSpaceFloor, GcPolicy, GcReport,
    MaintenancePolicy, PressureOptions, PressureReport, TierOutcome,
};

use crate::maintenance::HostProbe;

use crate::config::{open_workspace_store, ExecOptions};

// Snapshot only. Exact action-key admission never consults family history.
#[derive(Serialize, Deserialize)]
pub(crate) struct FamilyEvidence {
    family: String,
    stage: String,
    distinct_keys: u64,
    validations: u64,
    replicates: u64,
    machines: u64,
    regressions: u64,
    first_seen: u64,
    last_seen: u64,
}

impl FamilyEvidence {
    pub(crate) fn new(family: Digest, p: Progress) -> Self {
        FamilyEvidence {
            family: family.to_hex(),
            stage: p.stage().into(),
            distinct_keys: p.distinct_keys,
            validations: p.validations,
            replicates: p.replicates,
            machines: p.machines,
            regressions: p.regressions,
            first_seen: p.first_seen,
            last_seen: p.last_seen,
        }
    }

    pub(crate) fn print(&self) {
        println!(
            "    family={} stage={} distinct_keys={} validations={} replicates={} machines={} regressions={}",
            self.family, self.stage, self.distinct_keys, self.validations,
            self.replicates, self.machines, self.regressions
        );
    }
}

pub fn evidence(
    root: &Path,
    opts: &ExecOptions,
    family: Option<&str>,
    export: Option<&Path>,
    import: Option<&Path>,
    json: bool,
) -> Result<i32, String> {
    let store = open_workspace_store(root, opts.store_dir.as_deref())?;
    let cache = store.actions();
    let rows = if let Some(path) = import {
        let mut text = String::new();
        let file = std::fs::File::open(path).map_err(|e| format!("opening summary: {e}"))?;
        file.take(MAX_RECORD_BYTES + 1)
            .read_to_string(&mut text)
            .map_err(|e| format!("reading summary: {e}"))?;
        let summary =
            ProgressSummary::decode(&text).map_err(|e| format!("invalid summary: {e}"))?;
        let guard = store.lock().map_err(|e| e.to_string())?;
        let progress = guard
            .actions()
            .import_progress(&summary)
            .map_err(|e| format!("merging summary: {e}"))?;
        vec![(summary.family(), progress)]
    } else if let Some(hex) = family {
        let id = Digest::from_hex(hex).map_err(|e| format!("invalid family: {e}"))?;
        if let Some(path) = export {
            let summary = cache
                .export_progress(&id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("no evidence recorded for family {id}"))?;
            std::fs::File::create_new(path)
                .and_then(|mut file| file.write_all(summary.encode().as_bytes()))
                .map_err(|e| format!("writing new summary: {e}"))?;
            vec![(id, summary.progress())]
        } else {
            vec![(id, cache.progress(&id).map_err(|e| e.to_string())?)]
        }
    } else {
        cache.list_progress().map_err(|e| e.to_string())?
    };
    let families: Vec<_> = rows
        .into_iter()
        .map(|(id, p)| FamilyEvidence::new(id, p))
        .collect();
    if json {
        println!(
            "{}",
            serde_json::json!({"version":1, "ok":true, "families":families})
        );
    } else {
        println!(
            "{} action families. These counts never grant cache admission.",
            families.len()
        );
        for row in families {
            row.print();
        }
    }
    Ok(0)
}

pub fn quarantine(root: &Path, opts: &ExecOptions, json: bool) -> Result<i32, String> {
    let store = open_workspace_store(root, opts.store_dir.as_deref())?;
    let records = store
        .actions()
        .list_quarantined()
        .map_err(|e| e.to_string())?;
    let families = store
        .actions()
        .list_quarantined_families()
        .map_err(|e| e.to_string())?;
    if json {
        let entries: Vec<_> = records
            .iter()
            .map(|record| {
                serde_json::json!({
                    "key": record.key.to_hex(),
                    "detected_at_unix_secs": record.detected_at_unix_secs,
                    "reason": record.reason,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::json!({"version": 1, "ok": true, "quarantined": entries,
                "families": families.iter().map(|(family,key)| serde_json::json!({"family":family.to_hex(),"key":key.to_hex()})).collect::<Vec<_>>()})
        );
    } else {
        println!("{} quarantined cache keys", records.len());
        for (family, key) in families {
            println!("family {} triggered by {}", family.to_hex(), key.to_hex());
        }
        for record in records {
            println!(
                "{}  {}",
                record.key.to_hex(),
                record.reason.escape_default()
            );
        }
    }
    Ok(0)
}

fn space_json(space: Option<DiskSpace>) -> serde_json::Value {
    space.map_or(
        serde_json::Value::Null,
        |s| serde_json::json!({"available_bytes": s.available, "total_bytes": s.total}),
    )
}

fn floor_json(floor: Option<FreeSpaceFloor>) -> serde_json::Value {
    match floor {
        Some(FreeSpaceFloor::Bytes(b)) => serde_json::json!({"bytes": b}),
        Some(FreeSpaceFloor::Percent(p)) => serde_json::json!({"percent": p}),
        None => serde_json::Value::Null,
    }
}

/// Retention settings in effect and how the store's filesystem compares to
/// the configured floor. Read-only.
fn retention_json(opts: &ExecOptions, store_space: Option<DiskSpace>) -> serde_json::Value {
    let days = |d: Option<std::time::Duration>| d.map(|d| d.as_secs() / 86_400);
    match &opts.maintenance {
        Err(err) => serde_json::json!({"configured": false, "error": err}),
        Ok(p) => {
            let floor = p
                .min_free
                .zip(store_space)
                .and_then(|(f, s)| f.resolve(s.total).ok());
            let state = match (p.min_free, floor, store_space) {
                (None, _, Some(s)) if low_space_advisory(s) => "advisory",
                (None, _, _) => "unconfigured",
                (Some(_), Some(f), Some(s)) if s.available < f => "below_floor",
                (Some(_), Some(_), Some(_)) => "ok",
                _ => "unknown",
            };
            serde_json::json!({
                "configured": *p != MaintenancePolicy::default(),
                "error": null,
                "max_bytes": p.max_bytes,
                "max_age_days": days(p.max_age),
                "warm_max_age_days": days(p.warm_max_age),
                "test_max_bytes": p.test_max_bytes,
                "min_free": floor_json(p.min_free),
                "floor_bytes": floor,
                "target_bytes": floor.map(pressure_target),
                "pressure": state,
            })
        }
    }
}

pub fn stats(root: &Path, opts: &ExecOptions, physical: bool, json: bool) -> Result<i32, String> {
    let store = open_workspace_store(root, opts.store_dir.as_deref())?;
    let accounting = store
        .accounting()
        .map_err(|e| format!("reading store stats: {e}"))?;
    let (stats, dedup) = (accounting.stats, accounting.dedup);
    let probe = HostProbe;
    let store_space = probe.space(store.store_root()).ok();
    let local_space = probe.space(store.local_root()).ok();
    let same_filesystem = probe
        .same_filesystem(store.store_root(), store.local_root())
        .ok();
    let usage = physical.then(|| {
        cow_core::measure_disk_usage(
            &[store.local_root().join("warm")],
            Some(store.store_root()),
            None,
        )
    });
    if json {
        let physical = usage.as_ref().map_or(serde_json::Value::Null, |u| {
            let known = u.estimated_physical().is_some();
            serde_json::json!({
                "complete": !u.incomplete,
                "allocated_bytes": (!u.incomplete).then(|| u.allocated()),
                "store_allocated_bytes": u.cache.allocated,
                "warm_allocated_bytes": u.targets.allocated,
                "estimated_physical_bytes": u.estimated_physical(),
                "clone_shared_bytes": known.then_some(u.duplicate_bytes),
                "store_warm_overlap_bytes": known.then_some(u.cache_overlap),
                "warm_private_bytes": known.then_some(u.targets.private_single_link),
                "hard_links_counted_once": true,
            })
        });
        let ratio = (dedup.unique_bytes > 0)
            .then(|| dedup.referenced_bytes as f64 / dedup.unique_bytes as f64);
        println!(
            "{}",
            serde_json::json!({
                "version": 1,
                "ok": true,
                "store": {
                    "root": store.store_root(),
                    "local": store.local_root(),
                    "shared": store.is_split(),
                },
                "logical": {
                    "blobs": {"count": stats.blobs_count, "bytes": stats.blobs_bytes},
                    "actions": {"count": stats.actions_count, "bytes": stats.actions_bytes},
                    "snapshots": {"count": stats.snapshots_count},
                    "warm_trees": {"count": stats.warm_dirs_count, "bytes": stats.warm_dirs_bytes},
                    "total_bytes": stats.total_bytes,
                },
                "dedup": {
                    "roots": dedup.roots,
                    "references": dedup.references,
                    "referenced_bytes": dedup.referenced_bytes,
                    "unique_bytes": dedup.unique_bytes,
                    "saved_bytes": dedup.saved_bytes(),
                    "ratio": ratio,
                    "missing_references": dedup.missing_references,
                    "unreferenced_blobs": dedup.unreferenced_blobs,
                    "unreferenced_bytes": dedup.unreferenced_bytes,
                    "unreadable_roots": dedup.unreadable_roots,
                },
                "filesystem": {
                    "store": space_json(store_space),
                    "local": space_json(local_space),
                    "same_filesystem": same_filesystem,
                },
                "retention": retention_json(opts, store_space),
                "physical": physical,
            })
        );
        return Ok(0);
    }
    if store.is_split() {
        println!("anneal store: {} (shared)", store.store_root().display());
        println!("anneal local: {}", store.local_root().display());
    } else {
        println!("anneal store: {}", root.join(".anneal").display());
    }
    println!(
        "  blobs      {:>8}  ({})",
        stats.blobs_count,
        format_bytes(stats.blobs_bytes)
    );
    println!(
        "  actions    {:>8}  ({})",
        stats.actions_count,
        format_bytes(stats.actions_bytes)
    );
    println!("  snapshots  {:>8}", stats.snapshots_count);
    println!(
        "  warm trees {:>8}  ({})",
        stats.warm_dirs_count,
        format_bytes(stats.warm_dirs_bytes)
    );
    println!("  total      {}", format_bytes(stats.total_bytes));
    println!(
        "  dedup      {} referenced as {} across {} root(s), saving {}; {} unreferenced",
        format_bytes(dedup.unique_bytes),
        format_bytes(dedup.referenced_bytes),
        dedup.roots,
        format_bytes(dedup.saved_bytes()),
        format_bytes(dedup.unreferenced_bytes),
    );
    if let Some(space) = store_space {
        println!(
            "  free disk  {} of {}",
            format_bytes(space.available),
            format_bytes(space.total)
        );
    }
    if let Some(usage) = usage {
        println!(
            "  disk scan (whole store + this workspace's warm trees, hard links counted once)"
        );
        if usage.incomplete {
            println!("    allocated   unknown (incomplete scan)");
        } else {
            println!(
                "    allocated   {} before clone sharing",
                format_bytes(usage.allocated())
            );
        }
        if let Some(bytes) = usage.estimated_physical() {
            println!("    physical    ~{} (APFS estimate)", format_bytes(bytes));
            println!(
                "    store/warm overlap  ~{}",
                format_bytes(usage.cache_overlap)
            );
            println!(
                "    warm private  ~{} (freed by removing every warm tree)",
                format_bytes(usage.targets.private_single_link)
            );
        } else {
            println!("    physical    unknown (requires complete APFS allocation data)");
        }
    }
    Ok(0)
}

fn tier_json(name: &str, t: &TierOutcome) -> serde_json::Value {
    serde_json::json!({
        "tier": name,
        "ran": t.ran,
        "items": t.items,
        "logical_bytes": t.logical_bytes,
        "freed_bytes": t.freed_bytes,
    })
}

pub(crate) fn pressure_json(p: &PressureReport) -> serde_json::Value {
    serde_json::json!({
        "dry_run": p.dry_run,
        "automatic": p.automatic,
        "floor_bytes": p.floor_bytes,
        "target_bytes": p.target_bytes,
        "same_filesystem": p.same_filesystem,
        "before": {"store": space_json(Some(p.store)), "local": space_json(Some(p.local))},
        "deficit": {"store": p.store_deficit, "local": p.local_deficit},
        "tiers": [
            tier_json("garbage", &p.garbage),
            tier_json("warm", &p.warm),
            tier_json("cache", &p.cache),
        ],
        "warm_decisions": p.decisions.iter().map(|d| serde_json::json!({
            "key": d.key,
            "age_secs": d.age_secs,
            "evict": d.evict,
            "reason": d.reason,
            "logical_bytes": d.logical_bytes,
            "physical_bytes": d.physical_bytes,
        })).collect::<Vec<_>>(),
        "after": {"store_available_bytes": p.store_after, "local_available_bytes": p.local_after},
        "relieved": p.relieved,
    })
}

fn report_json(report: &GcReport) -> serde_json::Value {
    serde_json::json!({
        "actions": report.actions_removed,
        "actions_bytes": report.actions_bytes_freed,
        "snapshots": report.snapshots_removed,
        "warm_trees": report.warm_dirs_removed,
        "warm_bytes": report.warm_bytes_freed,
        "blobs": report.blobs_removed,
        "blobs_bytes": report.blobs_bytes_freed,
        "staging_files": report.staging_files_removed,
        "staging_bytes": report.staging_bytes_freed,
        "total_bytes": report.total_bytes_freed(),
    })
}

fn print_pressure(p: &PressureReport) {
    let verb = if p.dry_run { "would remove" } else { "removed" };
    if !p.under_pressure() {
        println!(
            "cache gc: no pressure: {} free, floor {}",
            format_bytes(p.store.available.min(p.local.available)),
            format_bytes(p.floor_bytes)
        );
        return;
    }
    println!(
        "cache gc: {} free, floor {}, target {}; need {}",
        format_bytes(p.store.available.min(p.local.available)),
        format_bytes(p.floor_bytes),
        format_bytes(p.target_bytes),
        format_bytes(p.store_deficit.max(p.local_deficit)),
    );
    let freed = |t: &TierOutcome| match t.freed_bytes {
        Some(b) if p.dry_run => format!(", ~{} physical", format_bytes(b)),
        Some(b) => format!(", {} measured", format_bytes(b)),
        None => String::new(),
    };
    for (name, t) in [
        ("garbage", &p.garbage),
        ("warm", &p.warm),
        ("cache", &p.cache),
    ] {
        if t.ran {
            println!(
                "  {name:<8} {verb} {} item(s): {} logical{}",
                t.items,
                format_bytes(t.logical_bytes),
                freed(t)
            );
        }
    }
    for d in &p.decisions {
        if !d.evict && d.reason != "relieved" {
            println!(
                "  kept warm {} ({}, {})",
                d.key,
                d.reason,
                d.age_secs
                    .map_or("age unknown".into(), |s| format!("{}h old", s / 3600))
            );
        }
    }
    println!(
        "  result: {}",
        match (p.relieved, p.dry_run) {
            (true, true) => "the plan reaches the target",
            (true, false) => "target reached",
            (false, true) => "eligible data cannot reach the target",
            (false, false) => "still below target after removing eligible data",
        }
    );
}

#[allow(clippy::too_many_arguments)]
pub fn gc(
    root: &Path,
    opts: &ExecOptions,
    dry_run: bool,
    max_bytes: Option<&str>,
    max_age_days: Option<u64>,
    prune_warm: bool,
    warm_max_age_days: Option<u64>,
    min_free: Option<&str>,
    json: bool,
) -> Result<i32, String> {
    let floor = min_free
        .map(|v| crate::maintenance::parse_floor(v).map_err(|e| format!("--min-free: {e}")))
        .transpose()?;
    let max_bytes = max_bytes.map(parse_byte_size).transpose()?;
    let max_age =
        max_age_days.map(|days| std::time::Duration::from_secs(days.saturating_mul(86_400)));
    let warm_max_age =
        warm_max_age_days.map(|days| std::time::Duration::from_secs(days.saturating_mul(86_400)));
    let store = open_workspace_store(root, opts.store_dir.as_deref())?;
    let guard = store
        .lock_exclusive_store()
        .map_err(|e| format!("acquiring exclusive store lock: {e}"))?;
    let (report, pressure) = if let Some(floor) = floor {
        let p = guard
            .relieve_pressure(
                &PressureOptions {
                    floor,
                    dry_run,
                    automatic: false,
                    shared: true,
                    local: true,
                },
                &HostProbe,
            )
            .map_err(|e| format!("pressure relief failed: {e}"))?;
        (p.gc, Some(p))
    } else {
        let report = guard
            .gc(&GcPolicy {
                dry_run,
                max_age,
                max_bytes,
                prune_warm,
                warm_max_age,
            })
            .map_err(|e| format!("garbage collection failed: {e}"))?;
        (report, None)
    };
    if json {
        println!(
            "{}",
            serde_json::json!({
                "version": 1,
                "ok": true,
                "dry_run": report.dry_run,
                "mode": if pressure.is_some() { "pressure" } else { "policy" },
                "removed": report_json(&report),
                "pressure": pressure.as_ref().map(pressure_json),
            })
        );
        return Ok(0);
    }
    if let Some(p) = &pressure {
        print_pressure(p);
    }
    let verb = if report.dry_run {
        "would remove"
    } else {
        "removed"
    };
    if report.staging_files_removed != 0 {
        println!(
            "cache gc: {verb} {} abandoned staging file(s) ({}, included in total)",
            report.staging_files_removed,
            format_bytes(report.staging_bytes_freed)
        );
    }
    println!(
        "cache gc{}: {verb} {} action(s), {} snapshot(s), {} warm tree(s), {} blob(s) ({} {})",
        if report.dry_run { " (dry-run)" } else { "" },
        report.actions_removed,
        report.snapshots_removed,
        report.warm_dirs_removed,
        report.blobs_removed,
        format_bytes(report.total_bytes_freed()),
        if report.dry_run {
            "reclaimable"
        } else {
            "freed"
        },
    );
    Ok(0)
}

pub fn parse_byte_size(input: &str) -> Result<u64, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("empty byte size".to_owned());
    }
    let split = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(trimmed.len());
    let (num_str, unit) = trimmed.split_at(split);
    let value: u64 = num_str
        .parse()
        .map_err(|_| format!("invalid byte size {input:?}"))?;
    let mult: u64 = match unit.trim().to_ascii_uppercase().as_str() {
        "" | "B" => 1,
        "K" | "KB" | "KIB" => 1024,
        "M" | "MB" | "MIB" => 1024 * 1024,
        "G" | "GB" | "GIB" => 1024 * 1024 * 1024,
        "T" | "TB" | "TIB" => 1024 * 1024 * 1024 * 1024,
        other => return Err(format!("unknown byte size unit {other:?} in {input:?}")),
    };
    value
        .checked_mul(mult)
        .ok_or_else(|| format!("byte size overflow: {input:?}"))
}

pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.2} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}
