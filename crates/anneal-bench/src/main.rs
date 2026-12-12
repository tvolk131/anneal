//! A simple, local benchmark of `cargo_workspace` against native `cargo` (§20).
//!
//! It drives the **library** pipeline (`load_package → Analyzer → execute_graph`),
//! not the `anneal` CLI process, so it isolates build-system work from process
//! startup. The native baseline runs the *exact* cargo invocation the rule wraps
//! (`cargo build --offline --locked --workspace`, `CARGO_INCREMENTAL=0`), so the only
//! thing measured is Anneal's wrapping: sandboxing, content-addressing, and the
//! `target/` snapshot.
//!
//! Four measurements over a fixture of N dependency-free crates yield three gates:
//!   * **Cold build** — anneal-cold vs cargo-cold: the wrapping *overhead* (§20.3 must
//!     "match within margin").
//!   * **No-op rebuild** — anneal cache-hit vs cargo's fingerprint no-op.
//!   * **Fresh checkout, warm cache** — anneal cache-hit vs cargo-from-scratch: the
//!     locally-measurable form of the CI cold-start *beat* (§20.3). A populated
//!     `.anneal/` restores content-addressed outputs while cargo, with no `target/`,
//!     must rebuild. (Remote cache only adds *sharing* of `.anneal/` across machines;
//!     the restore-vs-rebuild win is visible with a local store.)
//!
//! Run with `cargo run -p anneal-bench --release [-- N]` (default N=8).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anneal_action::Action;
use anneal_analysis::Analyzer;
use anneal_core::{AxisValues, Configuration, ExecMode, Label, OptLevel, Platform};
use anneal_exec::{LocalExecutor, PhaseTimings};
use anneal_loader::{load_closure, load_package};
use anneal_rules::{builtin_rules, start_rule_timings, take_rule_timings, RuleTiming};

#[derive(Debug, Clone)]
struct FrontendTimings {
    registry: Duration,
    load_package: Duration,
    configure_target: Duration,
    analyze: Duration,
    select_action: Duration,
    execute_graph: Duration,
    total: Duration,
    rule_timings: Vec<RuleTiming>,
}

impl FrontendTimings {
    fn before_execute_graph(&self) -> Duration {
        self.registry
            + self.load_package
            + self.configure_target
            + self.analyze
            + self.select_action
    }
}

fn main() {
    // Four workloads:
    //  * `--polyglot` — copies `examples/polyglot/` and measures the full
    //    Nickel → Cargo → rust_ts_types → pnpm → tar_pkg + oci_image pipeline
    //    (cold, no-op, clean-checkout warm CAS, Rust→TS early cutoff, warm edit).
    //  * `--repo <ws> --edit <rel-src>` — a pre-vendored *real* repo (clone + `cargo vendor`
    //    + a BUILD file done by the caller); pkg = the dir's basename.
    //  * `heavy` — a synthetic workspace with a heavy real dep (`syn`, vendored here).
    //  * default `[N]` — N trivial dependency-free crates.
    let args: Vec<String> = std::env::args().collect();

    if args.iter().any(|a| a == "--polyglot") {
        run_polyglot_bench();
        return;
    }

    let _tmp; // holds the synthetic-mode tempdir alive (None in --repo mode)
    let ws: PathBuf;
    let root: PathBuf;
    let pkg: String;
    let edit_rel: String;
    let workload: String;

    if let Some(repo) = arg_value(&args, "--repo") {
        _tmp = None::<tempfile::TempDir>;
        ws = PathBuf::from(&repo);
        root = ws
            .parent()
            .expect("--repo path needs a parent dir")
            .to_path_buf();
        pkg = ws.file_name().unwrap().to_string_lossy().into_owned();
        edit_rel =
            arg_value(&args, "--edit").expect("--repo requires --edit <relative-source-file>");
        workload = format!("real repo: {pkg} (vendored)");
    } else {
        let heavy = args.iter().any(|a| a == "heavy");
        let n: usize = args
            .iter()
            .skip(1)
            .find_map(|s| s.parse().ok())
            .unwrap_or(8);
        let tmp = tempfile::tempdir().expect("tempdir");
        ws = tmp.path().join("ws");
        root = tmp.path().to_path_buf();
        pkg = "ws".to_string();
        edit_rel = if heavy {
            "app/src/lib.rs"
        } else {
            "crate0/src/lib.rs"
        }
        .to_string();
        if heavy {
            make_heavy_fixture(&ws);
        } else {
            make_fixture(&ws, n);
        }
        workload = if heavy {
            "1 crate + heavy real dep (syn, full), vendored".to_string()
        } else {
            format!("{n} dependency-free crates")
        };
        _tmp = Some(tmp);
    }
    let root = root.as_path();
    let edit_rel = edit_rel.as_str();

    // --- native cargo baseline (same invocation the rule wraps) ---
    clean_target(&ws);
    let cargo_cold = timed(1, || {
        assert!(cargo_build(&ws).success(), "cargo cold build failed")
    });
    let cargo_noop = timed(3, || {
        assert!(cargo_build(&ws).success(), "cargo no-op build failed")
    });

    // --- anneal (library pipeline; the build action only, to mirror `cargo build`) ---
    // Warm reuse is on by default now; this exec is the fresh-per-build contrast for the
    // cold / no-op / non-warm-change rows.
    let exec = LocalExecutor::new(root.join(".anneal"))
        .expect("open .anneal")
        .warm_reuse(false);
    let anneal_cold = timed(1, || run_anneal_build(&exec, root, &pkg));
    let anneal_warm = timed(3, || run_anneal_build(&exec, root, &pkg));

    // --- single-package change (the canonical incremental case, §20.3 "must beat") ---
    // Both caches are now warm. Edit one crate and rebuild: native cargo recompiles
    // just that crate; Anneal restores the full target/ snapshot, recompiles
    // incrementally, then re-saves the full snapshot. Distinct edits each round so
    // neither side serves a stale cache; take the fastest.
    let mut cargo_change = Duration::MAX;
    let mut anneal_change = Duration::MAX;
    for i in 0..3 {
        edit_source(&ws, edit_rel, i);
        cargo_change = cargo_change.min(timed(1, || {
            assert!(cargo_build(&ws).success(), "cargo incremental failed")
        }));
        anneal_change = anneal_change.min(timed(1, || run_anneal_build(&exec, root, &pkg)));
    }

    // --- single-package change WITH warm-sandbox reuse (the optimization under test) ---
    // A separate, warm-reuse-enabled store, primed cold once, then the same edit/rebuild
    // loop: the snapshot owner keeps target/ in place and syncs only the changed source,
    // so restore + teardown drop off the critical path.
    let warm_exec = LocalExecutor::new(root.join(".anneal-warm")).expect("open warm store"); // warm by default
    run_anneal_build(&warm_exec, root, &pkg); // cold-populate the warm tree
    let mut anneal_change_warm = Duration::MAX;
    for i in 100..103 {
        edit_source(&ws, edit_rel, i);
        anneal_change_warm =
            anneal_change_warm.min(timed(1, || run_anneal_build(&warm_exec, root, &pkg)));
    }

    report(
        &workload,
        cargo_cold,
        cargo_noop,
        anneal_cold,
        anneal_warm,
        cargo_change,
        anneal_change,
        anneal_change_warm,
    );

    // --- phase breakdowns: a cold build, then an incremental rebuild, on a fresh,
    // timing-enabled store (isolated from the comparison runs above). ---
    let profile = LocalExecutor::new(root.join(".anneal-profile"))
        .expect("open profile store")
        .warm_reuse(false) // the breakdown contrasts the fresh-per-build path
        .record_timings();
    let cold_frontend = run_anneal_build_timed(&profile, root, &pkg); // cold (from scratch)
    let cold_phases = profile.take_timings();
    let noop_frontend = run_anneal_build_timed(&profile, root, &pkg); // cache hit
    let _noop_phases = profile.take_timings();
    edit_source(&ws, edit_rel, 99); // warm snapshot now exists; this rebuild is incremental
    let incremental_frontend = run_anneal_build_timed(&profile, root, &pkg);
    let incremental_phases = profile.take_timings();
    report_frontend("Cold build", cold_frontend);
    report_phases("Cold build", &cold_phases);
    report_frontend("No-op cache hit", noop_frontend);
    report_frontend("Single-package change (incremental)", incremental_frontend);
    report_phases("Single-package change (incremental)", &incremental_phases);
}

/// Look up `--flag <value>` in argv.
fn arg_value(args: &[String], flag: &str) -> Option<String> {
    args.iter()
        .position(|a| a == flag)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

/// Append a unique function to one source file — a content change that busts the action
/// cache and triggers an incremental recompile of just that crate.
fn edit_source(ws: &Path, rel: &str, marker: usize) {
    let path = ws.join(rel);
    let mut src = std::fs::read_to_string(&path).unwrap();
    // A trailing comment changes the content (so cargo recompiles and our action cache
    // misses) while being lint-safe in any crate — real repos often deny missing_docs /
    // dead_code, which a stray `pub fn` would trip.
    src.push_str(&format!("\n// anneal-bench touch {marker}\n"));
    std::fs::write(&path, src).unwrap();
}

/// A workspace whose single member depends on a **heavy real external crate** (`syn`,
/// vendored offline), so the build is dominated by genuine compilation rather than the
/// trivial-crate fixed costs. Requires network at setup (lockfile + `cargo vendor`); the
/// build itself is then fully offline. Keeps package name "ws" so the scenarios are
/// identical to the synthetic fixture.
fn make_heavy_fixture(ws: &Path) {
    let app = ws.join("app/src");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nmembers = [\"app\"]\nresolver = \"2\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join("app/Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nsyn = { version = \"2\", features = [\"full\", \"extra-traits\"] }\nquote = \"1\"\n",
    )
    .unwrap();
    std::fs::write(
        app.join("lib.rs"),
        "use syn::Expr;\npub fn parse(s: &str) -> bool { syn::parse_str::<Expr>(s).is_ok() }\n",
    )
    .unwrap();
    std::fs::write(ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();

    run(
        Command::new("cargo")
            .arg("generate-lockfile")
            .current_dir(ws),
        "generate-lockfile",
    );
    std::fs::create_dir_all(ws.join(".cargo")).unwrap();
    let vendored = Command::new("cargo")
        .args(["vendor", "vendor"])
        .current_dir(ws)
        .stderr(Stdio::null())
        .output()
        .expect("run cargo vendor");
    assert!(vendored.status.success(), "cargo vendor failed");
    std::fs::write(ws.join(".cargo/config.toml"), vendored.stdout).unwrap();
}

fn run(cmd: &mut Command, what: &str) {
    let ok = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("spawn")
        .success();
    assert!(ok, "{what} failed");
}

/// Run the full Anneal build pipeline for `//pkg:pkg`, executing just the coarse
/// `cargo_workspace build` action so the comparison mirrors `cargo build`.
fn run_anneal_build(exec: &LocalExecutor, root: &Path, pkg: &str) {
    let _ = run_anneal_build_timed(exec, root, pkg);
}

/// Same as [`run_anneal_build`], with front-end timing for the work before and around
/// the executor. `execute_graph` includes cache lookup and any action execution; the
/// other rows are the front-end work required to construct the action.
fn run_anneal_build_timed(exec: &LocalExecutor, root: &Path, pkg: &str) -> FrontendTimings {
    let total_start = Instant::now();

    let start = Instant::now();
    let registry = builtin_rules();
    let registry_time = start.elapsed();

    let start = Instant::now();
    let graph = load_package(root, pkg, &registry).expect("load_package");
    let load_package_time = start.elapsed();

    let start = Instant::now();
    let cfg = Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            opt_level: OptLevel::Debug,
            ..Default::default()
        },
    );
    let label = Label::parse(&format!("//{pkg}:{pkg}")).expect("label");
    let configure_target_time = start.elapsed();

    let start = Instant::now();
    start_rule_timings();
    let analyzed = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .analyze(&label)
        .expect("analyze");
    let rule_timings = take_rule_timings();
    let analyze_time = start.elapsed();

    let start = Instant::now();
    let build: Vec<Action> = analyzed
        .actions()
        .filter(|a| a.name().starts_with("cargo_workspace build"))
        .cloned()
        .collect();
    assert_eq!(build.len(), 1, "expected exactly one build action");
    let select_action_time = start.elapsed();

    let start = Instant::now();
    let results = exec.execute_graph(&build).expect("execute_graph");
    let execute_graph_time = start.elapsed();
    assert!(
        results.iter().all(|r| r.success()),
        "anneal build action failed"
    );

    FrontendTimings {
        registry: registry_time,
        load_package: load_package_time,
        configure_target: configure_target_time,
        analyze: analyze_time,
        select_action: select_action_time,
        execute_graph: execute_graph_time,
        total: total_start.elapsed(),
        rule_timings,
    }
}

/// `cargo build` with the rule's flags/env, output suppressed.
fn cargo_build(ws: &Path) -> std::process::ExitStatus {
    Command::new("cargo")
        .args(["build", "--offline", "--locked", "--workspace"])
        .env("CARGO_INCREMENTAL", "0")
        .env("CARGO_TERM_COLOR", "never")
        .current_dir(ws)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("run cargo")
}

fn clean_target(ws: &Path) {
    let _ = std::fs::remove_dir_all(ws.join("target"));
}

/// Run `f` `reps` times, returning the fastest (least-noisy) wall-clock time.
fn timed(reps: usize, mut f: impl FnMut()) -> Duration {
    let mut best = Duration::MAX;
    for _ in 0..reps {
        let start = Instant::now();
        f();
        best = best.min(start.elapsed());
    }
    best
}

/// A workspace of `n` dependency-free crates, plus a `BUILD` and a generated lockfile.
fn make_fixture(ws: &Path, n: usize) {
    let members = (0..n)
        .map(|i| format!("\"crate{i}\""))
        .collect::<Vec<_>>()
        .join(", ");
    std::fs::create_dir_all(ws).unwrap();
    std::fs::write(
        ws.join("Cargo.toml"),
        format!("[workspace]\nmembers = [{members}]\nresolver = \"2\"\n"),
    )
    .unwrap();
    for i in 0..n {
        let src = ws.join(format!("crate{i}")).join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(
            ws.join(format!("crate{i}/Cargo.toml")),
            format!("[package]\nname = \"crate{i}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        )
        .unwrap();
        std::fs::write(
            src.join("lib.rs"),
            format!(
                "pub const ID: usize = {i};\n\
                 pub fn add(a: i64, b: i64) -> i64 {{ a + b }}\n\
                 pub fn mul(a: i64, b: i64) -> i64 {{ a * b }}\n\
                 pub fn describe() -> String {{ format!(\"crate {{}}\", ID) }}\n"
            ),
        )
        .unwrap();
    }
    std::fs::write(ws.join("BUILD"), "cargo_workspace(name = \"ws\")\n").unwrap();
    let ok = Command::new("cargo")
        .arg("generate-lockfile")
        .current_dir(ws)
        .status()
        .expect("cargo available")
        .success();
    assert!(ok, "cargo generate-lockfile failed");
}

#[allow(clippy::too_many_arguments)]
fn report(
    workload: &str,
    cargo_cold: Duration,
    cargo_noop: Duration,
    anneal_cold: Duration,
    anneal_warm: Duration,
    cargo_change: Duration,
    anneal_change: Duration,
    anneal_change_warm: Duration,
) {
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let pct = |a: Duration, base: Duration| {
        (a.as_secs_f64() - base.as_secs_f64()) / base.as_secs_f64() * 100.0
    };
    let times = |slow: Duration, fast: Duration| slow.as_secs_f64() / fast.as_secs_f64();

    println!("# Anneal vs native cargo — {workload}, debug profile\n");
    println!("| Scenario | Anneal | Native cargo | Result |");
    println!("|---|---:|---:|---|");
    println!(
        "| Cold build | {:.0} ms | {:.0} ms | {:+.0}% vs native |",
        ms(anneal_cold),
        ms(cargo_cold),
        pct(anneal_cold, cargo_cold),
    );
    println!(
        "| Single-package change | {:.1} ms | {:.1} ms | {:+.0}% vs native |",
        ms(anneal_change),
        ms(cargo_change),
        pct(anneal_change, cargo_change),
    );
    println!(
        "| Single-package change (warm reuse) | {:.1} ms | {:.1} ms | {:+.0}% vs native |",
        ms(anneal_change_warm),
        ms(cargo_change),
        pct(anneal_change_warm, cargo_change),
    );
    println!(
        "| No-op rebuild | {:.1} ms | {:.1} ms | {:.1}× faster |",
        ms(anneal_warm),
        ms(cargo_noop),
        times(cargo_noop, anneal_warm),
    );
    println!(
        "| Fresh checkout, warm cache | {:.1} ms | {:.0} ms | {:.1}× faster |",
        ms(anneal_warm),
        ms(cargo_cold),
        times(cargo_cold, anneal_warm),
    );
    println!(
        "\n_Cold & single-change = overhead gates. No-op & fresh-checkout = the cache \
         wins. Warm reuse is the §5 optimization. Library pipeline; excludes CLI startup._"
    );
}

/// Print where a build's wall-clock goes, phase by phase. `run` is the inner cargo
/// invocation (≈ the native baseline); everything else is Anneal's wrapping.
fn report_phases(title: &str, timings: &[PhaseTimings]) {
    let Some(t) = timings
        .iter()
        .find(|t| t.action.starts_with("cargo_workspace build"))
    else {
        return;
    };
    let ms = |d: std::time::Duration| d.as_secs_f64() * 1000.0;
    let pct = |d: std::time::Duration| d.as_secs_f64() / t.total.as_secs_f64() * 100.0;
    let wrap = t.total.saturating_sub(t.run);

    println!("\n## {title} — phase breakdown (single run)\n");
    println!("| Phase | Time | % of total |");
    println!("|---|---:|---:|");
    for (name, d) in [
        ("materialize inputs", t.materialize),
        ("restore snapshot", t.restore),
        ("run (cargo itself)", t.run),
        ("capture outputs", t.capture),
        ("save target/ snapshot", t.save),
        ("teardown sandbox", t.teardown),
    ] {
        println!("| {name} | {:.1} ms | {:.0}% |", ms(d), pct(d));
    }
    println!("| **total** | **{:.1} ms** | 100% |", ms(t.total));
    println!(
        "\n_Wrapping overhead (total − run) = {:.1} ms ({:.0}% of total). \
         The hypothesis: `save target/ snapshot` dominates it._",
        ms(wrap),
        pct(wrap),
    );
}

/// Print the library front-end cost needed to construct and submit the build action.
/// This is the missing context for cache hits, where executor phase timings are empty.
fn report_frontend(title: &str, timings: FrontendTimings) {
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let pct = |d: Duration| d.as_secs_f64() / timings.total.as_secs_f64() * 100.0;
    let frontend = timings.before_execute_graph();

    println!("\n## {title} — front-end breakdown (single run)\n");
    println!("| Phase | Time | % of total |");
    println!("|---|---:|---:|");
    for (name, d) in [
        ("build rule registry", timings.registry),
        ("load package", timings.load_package),
        ("configure target", timings.configure_target),
        ("analyze target", timings.analyze),
        ("select build action", timings.select_action),
        ("execute_graph", timings.execute_graph),
    ] {
        println!("| {name} | {:.1} ms | {:.0}% |", ms(d), pct(d));
    }
    println!("| **total** | **{:.1} ms** | 100% |", ms(timings.total));
    println!(
        "\n_Front-end before `execute_graph` = {:.1} ms ({:.0}% of total)._",
        ms(frontend),
        pct(frontend),
    );
    report_rule_timings(title, timings.analyze, &timings.rule_timings);
}

fn report_rule_timings(title: &str, analyze_total: Duration, timings: &[RuleTiming]) {
    if timings.is_empty() {
        return;
    }

    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    let pct = |d: Duration| d.as_secs_f64() / analyze_total.as_secs_f64() * 100.0;
    let mut by_label: BTreeMap<&'static str, Duration> = BTreeMap::new();
    for timing in timings {
        *by_label.entry(timing.label).or_default() += timing.duration;
    }
    let measured: Duration = by_label.values().copied().sum();

    println!("\n### {title} — analysis subspans\n");
    println!("| Span | Time | % of analyze |");
    println!("|---|---:|---:|");
    for (label, duration) in by_label {
        println!(
            "| `{label}` | {:.1} ms | {:.0}% |",
            ms(duration),
            pct(duration)
        );
    }
    println!(
        "| **measured subspans** | **{:.1} ms** | {:.0}% |",
        ms(measured),
        pct(measured),
    );
}

// ---------------------------------------------------------------------------
// Polyglot benchmark (`--polyglot`): examples/polyglot/ end-to-end
// ---------------------------------------------------------------------------

fn copy_dir_skip_build(src: &Path, dst: &Path) {
    std::fs::create_dir_all(dst).unwrap();
    for entry in std::fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name();
        if matches!(
            name.to_str(),
            Some(".anneal" | "target" | "node_modules" | ".pnpm-store" | ".git")
        ) {
            continue;
        }
        let from = entry.path();
        let to = dst.join(&name);
        if entry.file_type().unwrap().is_dir() {
            copy_dir_skip_build(&from, &to);
        } else {
            std::fs::copy(&from, &to).unwrap();
        }
    }
}

fn run_polyglot_target(
    exec: &LocalExecutor,
    root: &Path,
    label: &Label,
    exec_mode: ExecMode,
) -> (Duration, usize, usize, Vec<String>) {
    let start = Instant::now();
    let registry = builtin_rules();
    let graph = load_closure(root, label, &registry).expect("load_closure");
    let cfg = Configuration::new(
        Platform::new("host", "host"),
        AxisValues {
            opt_level: OptLevel::Debug,
            exec_mode,
            ..Default::default()
        },
    );
    let host_fallback = std::env::var_os("ANNEAL_TOOLCHAIN_MANIFEST").is_none();
    let analyzed = Analyzer::new(&graph, &registry, &cfg, root, exec.cas())
        .with_executor(exec)
        .with_host_toolchains(host_fallback)
        .analyze(label)
        .expect("analyze polyglot");
    let actions = anneal_analysis::demanded_actions(&analyzed, label, false);
    let results = exec.execute_graph(&actions).expect("execute polyglot");
    assert!(
        results.iter().all(|r| r.success()),
        "polyglot action failed: {:?}",
        results
            .iter()
            .zip(&actions)
            .filter(|(r, _)| !r.success())
            .map(|(r, a)| (a.name().to_owned(), r.failure_output.clone()))
            .collect::<Vec<_>>()
    );
    let cached = results.iter().filter(|r| r.cache_hit).count();
    let executed_names: Vec<String> = results
        .iter()
        .zip(&actions)
        .filter(|(r, _)| !r.cache_hit)
        .map(|(_, a)| a.name().to_owned())
        .collect();
    (start.elapsed(), actions.len(), cached, executed_names)
}

fn run_polyglot_bench() {
    let showcase = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../examples/polyglot")
        .canonicalize()
        .expect("examples/polyglot exists");
    let tmp = tempfile::tempdir().expect("tempdir");
    let ws = tmp.path().join("polyglot");
    copy_dir_skip_build(&showcase, &ws);

    let bundle = Label::parse("//release:bundle").unwrap();
    let image = Label::parse("//release:image").unwrap();
    let exec = LocalExecutor::new(ws.join(".anneal")).expect("open .anneal");

    // 1. Cold full polyglot build (Nickel → Cargo → rust_ts_types → pnpm → tar_pkg).
    let (cold_dur, cold_total, cold_cached, _) =
        run_polyglot_target(&exec, &ws, &bundle, ExecMode::Incremental);
    let (oci_dur, _, _, _) = run_polyglot_target(&exec, &ws, &image, ExecMode::Incremental);

    // 2. Exact no-op rebuild (best of 3).
    let mut noop_dur = Duration::MAX;
    let mut noop_cached = 0;
    for _ in 0..3 {
        let (d, _, c, _) = run_polyglot_target(&exec, &ws, &bundle, ExecMode::Incremental);
        if d < noop_dur {
            noop_dur = d;
            noop_cached = c;
        }
    }

    // 3. Cross-language early cutoff: comment edit in Rust core that leaves
    //    `api-types.ts` unchanged → Rust rebuilds, `ts_types` reruns & cuts off,
    //    `pnpm_workspace` stays cached!
    let core_lib = ws.join("api/crates/core/src/lib.rs");
    let orig_core = std::fs::read_to_string(&core_lib).unwrap();
    std::fs::write(
        &core_lib,
        format!("{orig_core}\n// early-cutoff benchmark comment\n"),
    )
    .unwrap();
    let (cutoff_dur, cutoff_total, cutoff_cached, cutoff_executed) =
        run_polyglot_target(&exec, &ws, &bundle, ExecMode::Incremental);
    let pnpm_skipped = !cutoff_executed
        .iter()
        .any(|name| name.starts_with("pnpm_workspace"));

    // 4. Hermetic cold rebuild of the same edited state (separate fresh store).
    let tmp_herm = tempfile::tempdir().expect("tempdir");
    let ws_herm = tmp_herm.path().join("polyglot");
    copy_dir_skip_build(&ws, &ws_herm);
    let herm_exec = LocalExecutor::new(ws_herm.join(".anneal")).expect("open hermetic .anneal");
    let (herm_dur, _, _, _) =
        run_polyglot_target(&herm_exec, &ws_herm, &bundle, ExecMode::Hermetic);

    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    println!("# Anneal polyglot benchmark — examples/polyglot/ (Nickel → Rust → TS → pnpm → tar_pkg + oci_image)\n");
    println!("| Scenario | Wall-clock | Actions (cached/total) | Notes |");
    println!("|---|---:|---:|---|");
    println!(
        "| Cold polyglot build (`//release:bundle`) | {:.1} ms | {cold_cached}/{cold_total} | Full pipeline cold |",
        ms(cold_dur)
    );
    println!(
        "| Daemonless OCI image (`//release:image`, warm deps) | {:.1} ms | — | Pure-Rust CAS→OCI assembly |",
        ms(oci_dur)
    );
    println!(
        "| Exact no-op rebuild (`//release:bundle`) | {:.1} ms | {noop_cached}/{cold_total} | {:.1}× faster than cold |",
        ms(noop_dur),
        cold_dur.as_secs_f64() / noop_dur.as_secs_f64()
    );
    println!(
        "| Rust comment edit (warm + early cutoff) | {:.1} ms | {cutoff_cached}/{cutoff_total} | pnpm skipped = {pnpm_skipped} ({:.1}× faster than cold hermetic) |",
        ms(cutoff_dur),
        herm_dur.as_secs_f64() / cutoff_dur.as_secs_f64()
    );
    println!(
        "| Clean hermetic cold rebuild | {:.1} ms | 0/{cold_total} | Fresh store, `ExecMode::Hermetic` |",
        ms(herm_dur)
    );
}
