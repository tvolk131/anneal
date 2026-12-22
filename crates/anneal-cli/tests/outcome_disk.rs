//! CLI contract for pressure-aware retention and storage accounting.
//!
//! Every store lives in a temporary workspace (`ANNEAL_STORE_DIR=local`) and
//! personal settings come from a temporary `XDG_CONFIG_HOME`, so these tests
//! never read or evict the developer's real caches. Pressure is simulated by
//! choosing a floor just above the disk's current free space: nothing is
//! written to fill the disk.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use serde_json::Value;

const GIB: u64 = 1 << 30;

struct Ws {
    tmp: tempfile::TempDir,
}

impl Ws {
    fn new() -> Ws {
        let tmp = tempfile::tempdir().unwrap();
        let pkg = tmp.path().join("ws/pkg");
        std::fs::create_dir_all(&pkg).unwrap();
        std::fs::create_dir_all(tmp.path().join("xdg")).unwrap();
        let mut build = String::new();
        for name in ["a", "b", "c"] {
            std::fs::write(pkg.join(format!("{name}.txt")), name.repeat(4096)).unwrap();
            build.push_str(&format!(
                "genrule(name = \"{name}\", srcs = [\"{name}.txt\"], outs = [\"{name}.out\"], \
                 cmd = \"cat $(SRCS) $(SRCS) > $(OUTS)\", deterministic = True)\n"
            ));
        }
        std::fs::write(pkg.join("BUILD"), build).unwrap();
        Ws { tmp }
    }

    fn root(&self) -> PathBuf {
        self.tmp.path().join("ws")
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_anneal"));
        cmd.env("ANNEAL_STORE_DIR", "local")
            .env("XDG_CONFIG_HOME", self.tmp.path().join("xdg"))
            .env_remove("ANNEAL_AUTO_GC_MIN_FREE")
            .env_remove("ANNEAL_AUTO_GC_MAX_BYTES")
            .env_remove("ANNEAL_AUTO_GC_MAX_AGE_DAYS")
            .env_remove("ANNEAL_AUTO_GC_WARM_MAX_AGE_DAYS")
            .env_remove("ANNEAL_AUTO_GC_TEST_MAX_BYTES")
            .args(args)
            .arg("--workspace-root")
            .arg(self.root());
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().expect("run anneal")
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "{args:?} failed:\n{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let text = self.ok(args);
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text}"))
    }

    fn build(&self, targets: &[&str]) {
        for t in targets {
            self.ok(&["build", t]);
        }
    }

    fn store(&self) -> PathBuf {
        self.root().join(".anneal/store")
    }

    /// Backdate every cache entry and blob, as if built days ago.
    fn age_cache(&self, age: Duration) {
        fn walk(dir: &Path, when: SystemTime) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let t = e.file_type().unwrap();
                if t.is_dir() && e.file_name() != "locks" {
                    walk(&e.path(), when);
                } else if t.is_file() {
                    let f = std::fs::File::options().write(true).open(e.path()).unwrap();
                    f.set_modified(when).unwrap();
                }
            }
        }
        for kind in ["actions", "objects"] {
            walk(&self.store().join(kind), SystemTime::now() - age);
        }
    }

    fn listing(&self) -> Vec<(PathBuf, u64)> {
        fn walk(dir: &Path, out: &mut Vec<(PathBuf, u64)>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let m = std::fs::symlink_metadata(e.path()).unwrap();
                if m.is_dir() {
                    walk(&e.path(), out);
                } else if e.file_name() != "lock" {
                    out.push((e.path(), m.len()));
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.root().join(".anneal"), &mut out);
        out.sort();
        out
    }

    /// A floor just above current free space, or None if that would exceed
    /// the 50% cap on this machine's disk.
    fn floor_above_free(&self, margin: u64) -> Option<u64> {
        let stats = self.json(&["cache", "stats", "--json"]);
        let fs = &stats["filesystem"]["store"];
        let free = fs["available_bytes"].as_u64().unwrap();
        let total = fs["total_bytes"].as_u64().unwrap();
        let floor = free + margin;
        (floor <= total / 2).then_some(floor)
    }
}

#[test]
fn outcome_disk_stats_json_reports_logical_dedup_filesystem_and_physical() {
    let ws = Ws::new();
    ws.build(&["//pkg:a", "//pkg:b"]);
    let s = ws.json(&["cache", "stats", "--json"]);
    assert_eq!(s["version"], 1);
    assert_eq!(s["ok"], true);
    assert!(
        s["logical"]["actions"]["count"].as_u64().unwrap() >= 2,
        "{s}"
    );
    assert!(s["logical"]["blobs"]["bytes"].as_u64().unwrap() >= 2 * 8192);
    let dedup = &s["dedup"];
    assert!(dedup["roots"].as_u64().unwrap() >= 2);
    assert_eq!(
        dedup["saved_bytes"].as_u64().unwrap(),
        dedup["referenced_bytes"].as_u64().unwrap() - dedup["unique_bytes"].as_u64().unwrap()
    );
    assert!(
        s["filesystem"]["store"]["available_bytes"]
            .as_u64()
            .unwrap()
            > 0
    );
    assert_eq!(s["filesystem"]["same_filesystem"], true);
    assert_eq!(s["retention"]["configured"], false);
    assert!(matches!(
        s["retention"]["pressure"].as_str().unwrap(),
        "unconfigured" | "advisory"
    ));
    assert!(s["physical"].is_null());

    let p = ws.json(&["cache", "stats", "--json", "--physical"]);
    let phys = &p["physical"];
    assert_eq!(phys["hard_links_counted_once"], true);
    assert!(phys["store_allocated_bytes"].as_u64().unwrap() > 0, "{p}");
    if cfg!(target_os = "macos") && phys["complete"] == true {
        assert!(phys["estimated_physical_bytes"].is_u64(), "{p}");
        assert!(phys["warm_private_bytes"].is_u64(), "{p}");
    }
    // The human report keeps its existing lines and adds dedup and free space.
    let text = ws.ok(&["cache", "stats"]);
    for needle in [
        "blobs",
        "actions",
        "warm trees",
        "total",
        "dedup",
        "free disk",
    ] {
        assert!(text.contains(needle), "{needle}: {text}");
    }
}

#[test]
fn outcome_disk_checkout_and_workspace_cannot_set_host_eviction() {
    let ws = Ws::new();
    for (file, text) in [
        (".anneal/config.toml", "[cache]\nmin_free = \"10%\"\n"),
        ("anneal.toml", "[cache]\nmin_free = \"10%\"\n"),
    ] {
        let path = ws.root().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        let out = ws.run(&["config", "show"]);
        assert!(!out.status.success(), "{file} must not enable eviction");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains("only allowed in user settings"), "{err}");
        std::fs::remove_file(&path).unwrap();
    }
    // Personal settings can opt in, and report where the value came from.
    let user = ws.tmp.path().join("xdg/anneal/config.toml");
    std::fs::create_dir_all(user.parent().unwrap()).unwrap();
    std::fs::write(&user, "[cache]\nmin_free = \"10%\"\n").unwrap();
    let shown = ws.json(&["config", "show", "--json", "--explain"]);
    let row = &shown["settings"]["cache.min_free"];
    assert_eq!(row["value"], "10%");
    assert!(row["source"]
        .as_str()
        .unwrap()
        .ends_with("anneal/config.toml"));
    // Invalid personal floors are reported, not silently ignored.
    std::fs::write(&user, "[cache]\nmin_free = \"90%\"\n").unwrap();
    let out = ws.run(&["config", "show"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("ANNEAL_AUTO_GC_MIN_FREE"));
}

#[test]
fn outcome_disk_gc_min_free_rejects_unsafe_or_conflicting_requests() {
    let ws = Ws::new();
    ws.ok(&["build", "//pkg:a"]);
    let before = ws.listing();
    for args in [
        &["cache", "gc", "--min-free", "60%"][..],
        &["cache", "gc", "--min-free", "0"],
        &["cache", "gc", "--min-free", "10%", "--max-bytes", "1G"],
        &["cache", "gc", "--min-free", "10%", "--prune-warm"],
        // A byte floor above half the disk would mean "delete everything".
        &["cache", "gc", "--min-free", "1000000T"],
    ] {
        let out = ws.run(args);
        assert!(!out.status.success(), "{args:?}");
    }
    assert_eq!(ws.listing(), before);
}

#[test]
fn outcome_disk_gc_min_free_dry_run_then_real_relief() {
    let ws = Ws::new();
    ws.build(&["//pkg:a", "//pkg:b", "//pkg:c"]);
    ws.age_cache(Duration::from_secs(3 * 86_400));
    // Plenty of free space: no pressure, nothing planned.
    let calm = ws.json(&["cache", "gc", "--dry-run", "--json", "--min-free", "1M"]);
    assert_eq!(calm["mode"], "pressure");
    assert_eq!(calm["pressure"]["deficit"]["store"], 0);
    assert_eq!(calm["removed"]["total_bytes"], 0);

    let Some(floor) = ws.floor_above_free(GIB) else {
        eprintln!("skipping: disk more than half free");
        return;
    };
    let floor = floor.to_string();
    let before = ws.listing();
    let dry = ws.json(&["cache", "gc", "--dry-run", "--json", "--min-free", &floor]);
    assert_eq!(ws.listing(), before, "dry run modified the store");
    let p = &dry["pressure"];
    assert_eq!(dry["dry_run"], true);
    assert!(p["deficit"]["store"].as_u64().unwrap() >= GIB);
    let tiers: Vec<_> = p["tiers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["tier"].as_str().unwrap(), t["ran"].as_bool().unwrap()))
        .collect();
    assert_eq!(tiers, [("garbage", true), ("warm", true), ("cache", true)]);
    // A tiny store cannot cover a gigabyte, and the plan says so.
    assert_eq!(p["relieved"], false);
    assert_eq!(dry["removed"]["actions"], 3, "{dry}");
    let text = ws.ok(&["cache", "gc", "--dry-run", "--min-free", &floor]);
    assert!(text.contains("would remove 3 action(s)"), "{text}");
    assert!(text.contains("cannot reach the target"), "{text}");

    let real = ws.json(&["cache", "gc", "--json", "--min-free", &floor]);
    assert_eq!(real["removed"]["actions"], 3, "{real}");
    assert!(real["pressure"]["after"]["store_available_bytes"].is_u64());
    let s = ws.json(&["cache", "stats", "--json"]);
    assert_eq!(s["logical"]["actions"]["count"], 0);
    // Evicted results rebuild normally.
    let rebuilt = ws.ok(&["build", "//pkg:a"]);
    assert!(!rebuilt.contains("CACHED"), "{rebuilt}");
}

#[test]
fn outcome_disk_automatic_relief_is_opt_in_rate_limited_and_spares_recent_entries() {
    let ws = Ws::new();
    ws.build(&["//pkg:a", "//pkg:b"]);
    ws.age_cache(Duration::from_secs(3 * 86_400));
    let Some(floor) = ws.floor_above_free(GIB) else {
        eprintln!("skipping: disk more than half free");
        return;
    };
    let stamp = ws.store().join(".last-pressure-gc");
    // Without opt-in, low space never deletes.
    ws.ok(&["build", "//pkg:c"]);
    assert!(!stamp.exists());
    assert_eq!(
        ws.json(&["cache", "stats", "--json"])["logical"]["actions"]["count"],
        3
    );

    // Opted in through the user's environment: one pass evicts the aged
    // entries but keeps today's //pkg:c result, then the cooldown applies.
    let floor = floor.to_string();
    let out = ws
        .cmd(&["build", "//pkg:c"])
        .env("ANNEAL_AUTO_GC_MIN_FREE", &floor)
        .output()
        .unwrap();
    assert!(out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("automatic relief removed"), "{err}");
    assert!(stamp.is_file());
    assert!(String::from_utf8_lossy(&out.stdout).contains("CACHED"));
    let s = ws.json(&["cache", "stats", "--json"]);
    assert_eq!(s["logical"]["actions"]["count"], 1, "{s}");
    let again = ws
        .cmd(&["build", "//pkg:c"])
        .env("ANNEAL_AUTO_GC_MIN_FREE", &floor)
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&again.stderr).contains("automatic relief"));
}
