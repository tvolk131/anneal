//! `anneal cache stats` and `anneal cache gc`.

use std::path::Path;

use anneal_store::GcPolicy;

use crate::config::{open_workspace_store, ExecOptions};

pub fn stats(root: &Path, opts: &ExecOptions, physical: bool) -> Result<i32, String> {
    let store = open_workspace_store(root, opts.store_dir.as_deref())?;
    let stats = store
        .stats()
        .map_err(|e| format!("reading store stats: {e}"))?;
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
    if physical {
        let usage = cow_core::measure_disk_usage(
            &[store.local_root().join("warm")],
            Some(store.store_root()),
            None,
        );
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
        } else {
            println!("    physical    unknown (requires complete APFS allocation data)");
        }
    }
    Ok(0)
}

pub fn gc(
    root: &Path,
    opts: &ExecOptions,
    dry_run: bool,
    max_bytes: Option<&str>,
    max_age_days: Option<u64>,
    prune_warm: bool,
    warm_max_age_days: Option<u64>,
) -> Result<i32, String> {
    let max_bytes = max_bytes.map(parse_byte_size).transpose()?;
    let max_age =
        max_age_days.map(|days| std::time::Duration::from_secs(days.saturating_mul(86_400)));
    let warm_max_age =
        warm_max_age_days.map(|days| std::time::Duration::from_secs(days.saturating_mul(86_400)));
    let store = open_workspace_store(root, opts.store_dir.as_deref())?;
    let guard = store
        .lock_exclusive_store()
        .map_err(|e| format!("acquiring exclusive store lock: {e}"))?;
    let report = guard
        .gc(&GcPolicy {
            dry_run,
            max_age,
            max_bytes,
            prune_warm,
            warm_max_age,
        })
        .map_err(|e| format!("garbage collection failed: {e}"))?;
    let verb = if report.dry_run {
        "would remove"
    } else {
        "removed"
    };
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
