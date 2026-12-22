//! Opt-in, best-effort retention before a build takes the normal workspace lock.

use std::io;
use std::path::Path;
use std::time::Duration;

use anneal_store::{
    low_space_advisory, DiskProbe, DiskSpace, FreeSpaceFloor, MaintenancePolicy, Store,
    MAX_FLOOR_PERCENT,
};

use crate::cache::{format_bytes, parse_byte_size};

const TEST_MAX_BYTES: &str = "ANNEAL_AUTO_GC_TEST_MAX_BYTES";
const MAX_BYTES: &str = "ANNEAL_AUTO_GC_MAX_BYTES";
const MAX_AGE: &str = "ANNEAL_AUTO_GC_MAX_AGE_DAYS";
const WARM_AGE: &str = "ANNEAL_AUTO_GC_WARM_MAX_AGE_DAYS";
pub(crate) const MIN_FREE: &str = "ANNEAL_AUTO_GC_MIN_FREE";

/// `statvfs` plus APFS clone accounting for the warm trees a pressure pass
/// considers. Other filesystems report logical sizes.
pub struct HostProbe;

impl DiskProbe for HostProbe {
    fn space(&self, path: &Path) -> io::Result<DiskSpace> {
        anneal_store::statvfs(path)
    }

    fn private_bytes(&self, path: &Path) -> Option<u64> {
        let usage = cow_core::measure_disk_usage(&[path.to_owned()], None, None);
        usage
            .estimated_physical()
            .map(|_| usage.targets.private_single_link)
    }
}

pub fn maybe_maintain(store: &Store, policy: &Result<MaintenancePolicy, String>) {
    match policy {
        Err(err) => eprintln!("warning: skipping automatic cache maintenance: {err}"),
        Ok(policy) => {
            if policy.min_free.is_none() {
                advise(store, &HostProbe);
            }
            match store.try_maintain_with(policy, &HostProbe) {
                Err(err) => eprintln!("warning: automatic cache maintenance failed: {err}"),
                Ok(Some(outcome)) => {
                    if let Some(p) = outcome.pressure.filter(|p| p.under_pressure()) {
                        eprintln!("{}", pressure_line(&p));
                    }
                }
                Ok(None) => {}
            }
        }
    }
}

/// With no floor configured, a nearly full disk only produces a hint.
fn advise(store: &Store, probe: &dyn DiskProbe) {
    if let Some(line) = advisory(store, probe) {
        eprintln!("{line}");
    }
}

pub(crate) fn advisory(store: &Store, probe: &dyn DiskProbe) -> Option<String> {
    let space = probe.space(store.store_root()).ok()?;
    low_space_advisory(space).then(|| {
        format!(
            "warning: only {} free on the cache filesystem. Nothing is removed automatically; preview `anneal cache gc --dry-run --min-free 10%` or set cache.min_free in ~/.config/anneal/config.toml",
            format_bytes(space.available)
        )
    })
}

pub(crate) fn pressure_line(p: &anneal_store::PressureReport) -> String {
    let freed = [p.garbage, p.warm, p.cache]
        .iter()
        .filter_map(|t| t.freed_bytes)
        .sum::<u64>();
    format!(
        "note: disk below {} free; automatic relief removed {} warm tree(s) and {} cache entr(ies), freeing {}{}",
        format_bytes(p.floor_bytes),
        p.gc.warm_dirs_removed,
        p.gc.actions_removed + p.gc.snapshots_removed,
        format_bytes(freed),
        if p.relieved {
            String::new()
        } else {
            "; still short, see `anneal cache gc --dry-run --min-free`".into()
        }
    )
}

/// `10%` or a byte size such as `20GiB`.
pub fn parse_floor(value: &str) -> Result<FreeSpaceFloor, String> {
    let value = value.trim();
    if let Some(pct) = value.strip_suffix('%') {
        return pct
            .trim()
            .parse::<u8>()
            .ok()
            .filter(|p| (1..=MAX_FLOOR_PERCENT).contains(p))
            .map(FreeSpaceFloor::Percent)
            .ok_or_else(|| format!("percent must be 1% to {MAX_FLOOR_PERCENT}%"));
    }
    match parse_byte_size(value)? {
        0 => Err("must be positive".into()),
        bytes => Ok(FreeSpaceFloor::Bytes(bytes)),
    }
}

pub fn parse_policy(
    env: impl Fn(&str) -> Result<Option<String>, String>,
) -> Result<MaintenancePolicy, String> {
    let age = |name: &str| {
        env(name)?
            .map(|value| {
                value
                    .trim()
                    .parse::<u64>()
                    .ok()
                    .filter(|&days| days > 0)
                    .and_then(|days| days.checked_mul(86_400))
                    .map(Duration::from_secs)
                    .ok_or_else(|| format!("{name} must be a positive number of whole days"))
            })
            .transpose()
    };
    let size = |name| {
        env(name)?
            .map(|value| {
                let bytes = parse_byte_size(&value).map_err(|e| format!("{name}: {e}"))?;
                if bytes == 0 {
                    return Err(format!("{name} must be positive"));
                }
                Ok(bytes)
            })
            .transpose()
    };
    let min_free = env(MIN_FREE)?
        .map(|v| parse_floor(&v).map_err(|e| format!("{MIN_FREE}: {e}")))
        .transpose()?;
    Ok(MaintenancePolicy {
        max_bytes: size(MAX_BYTES)?,
        test_max_bytes: size(TEST_MAX_BYTES)?,
        max_age: age(MAX_AGE)?,
        warm_max_age: age(WARM_AGE)?,
        min_free,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retention_is_opt_in_and_limits_are_independent() {
        assert_eq!(
            parse_policy(|_| Ok(None)).unwrap(),
            MaintenancePolicy::default()
        );
        let policy = parse_policy(|name| {
            Ok(match name {
                MAX_BYTES => Some("2GiB".into()),
                WARM_AGE => Some("7".into()),
                _ => None,
            })
        })
        .unwrap();
        assert_eq!(policy.max_bytes, Some(2 << 30));
        assert_eq!(policy.max_age, None);
        assert_eq!(policy.warm_max_age, Some(Duration::from_secs(7 * 86_400)));
    }

    #[test]
    fn invalid_limit_disables_the_entire_pass() {
        for (name, invalid) in [
            (MAX_BYTES, "0"),
            (TEST_MAX_BYTES, "0"),
            (MAX_BYTES, "1GBB"),
            (MAX_AGE, "0"),
            (WARM_AGE, "-2"),
            (MAX_AGE, "18446744073709551615"),
            (WARM_AGE, ""),
            (MIN_FREE, "0"),
            (MIN_FREE, "0%"),
            (MIN_FREE, "51%"),
            (MIN_FREE, "ten%"),
            (MIN_FREE, "5 parsecs"),
        ] {
            let result =
                parse_policy(|key| Ok(Some(if key == name { invalid } else { "7" }.into())));
            assert!(result.unwrap_err().contains(name));
        }
    }

    #[test]
    fn outcome_disk_min_free_accepts_bytes_or_bounded_percent() {
        assert_eq!(parse_floor("10%"), Ok(FreeSpaceFloor::Percent(10)));
        assert_eq!(parse_floor(" 50% "), Ok(FreeSpaceFloor::Percent(50)));
        assert_eq!(parse_floor("20GiB"), Ok(FreeSpaceFloor::Bytes(20 << 30)));
        let policy = parse_policy(|name| Ok((name == MIN_FREE).then(|| "15%".into()))).unwrap();
        assert_eq!(policy.min_free, Some(FreeSpaceFloor::Percent(15)));
        assert_eq!(policy.max_bytes, None);
    }

    struct Fixed(DiskSpace);
    impl DiskProbe for Fixed {
        fn space(&self, _: &Path) -> io::Result<DiskSpace> {
            Ok(self.0)
        }
    }

    #[test]
    fn outcome_disk_advisory_only_when_nearly_full_and_never_deletes() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::open(tmp.path().join(".anneal")).unwrap();
        let orphan = store.cas().put(b"orphan").unwrap();
        let gib = 1u64 << 30;
        let full = Fixed(DiskSpace {
            available: gib,
            total: 500 * gib,
        });
        let line = advisory(&store, &full).unwrap();
        assert!(
            line.contains("1.00 GiB free") && line.contains("--min-free"),
            "{line}"
        );
        // Small disks with a larger share free, or plenty free, stay quiet.
        for (available, total) in [(gib, 10 * gib), (3 * gib, 500 * gib)] {
            assert!(advisory(&store, &Fixed(DiskSpace { available, total })).is_none());
        }
        // Unconfigured maintenance never deletes, stamps or locks.
        assert!(store
            .try_maintain_with(&MaintenancePolicy::default(), &full)
            .unwrap()
            .is_none());
        assert!(store.cas().has(&orphan));
        assert!(!store.store_root().join(".last-pressure-gc").exists());
    }
}
