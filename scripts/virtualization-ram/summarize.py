"""Combine the Linux and macOS RAM-sandbox records and print Markdown tables.

Usage: python3 scripts/virtualization-ram/summarize.py [--write]
  --write  also writes docs/benchmarks/virtualization-ram.{jsonl,json}
Reads target/virtualization/{linux-ram,macos-ram}/*.jsonl.
"""
import json
import os
import statistics as st
import sys

REPO = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
T = os.path.join(REPO, "target/virtualization")
MIB = 1 << 20
SINGLE_KEYS = ["prepare", "read", "write_small", "copyup_blob", "tmp_churn", "compile_c", "compile_rust", "drop", "total"]


def load(path):
    with open(path) as f:
        return [json.loads(line) for line in f if line.strip()]


def med(vals):
    vals = [v for v in vals if v is not None]
    return st.median(vals) if vals else None


def fmt(v, nd=0):
    return "—" if v is None else f"{v:,.{nd}f}"


def strip(rec):
    """Drop per-worker detail for concurrent runs and anything host-specific."""
    rec = dict(rec)
    if rec.get("workers_detail") and rec.get("workers", 1) > 1:
        rec.pop("workers_detail")
    return rec


def single_rows(recs, plat):
    by = {}
    for r in recs:
        if r["kind"] == "single":
            by.setdefault(r["strategy"], []).append(r)
    rows = []
    for s, L in by.items():
        ws = [r["workers_detail"][0] for r in L]
        ok = [w for w in ws if w.get("ok")]
        row = {"platform": plat, "strategy": s, "ok": f"{len(ok)}/{len(ws)}"}
        for k in SINGLE_KEYS:
            row[k] = med([w["phases"].get(k) for w in ok])
        g = lambda w, k, kk: ((w.get("guest") or {}).get(k) or {}).get(kk)  # noqa: E731
        row["ram_after_prepare_mib"] = med([g(w, "cg_after_prepare", "shmem") for w in ok])
        row["ram_after_writes_mib"] = med([g(w, "cg_after_writes", "shmem") for w in ok])
        row["ram_after_exec_mib"] = med([g(w, "cg_after_exec", "shmem") for w in ok])
        row["ram_charged_at_exit_mib"] = med([w.get("cg_after_exit") for w in ok])
        row["disk_footprint_mib"] = med([w.get("host_footprint_bytes") for w in ok
                                         if not s.startswith(("overlay-ram-bounded",))])
        row["cgroup_peak_mib"] = med([r.get("memory_peak") for r in L])
        row["logical_written_mib"] = med([(w.get("guest") or {}).get("guest_logical_written") for w in ok])
        row["rust_target_mib"] = med([(w.get("guest") or {}).get("rust_target_bytes") for w in ok])
        for k in list(row):
            if k.endswith("_mib") and row[k] is not None:
                row[k] = round(row[k] / MIB, 1)
        rows.append(row)
    return rows


def conc_rows(recs, plat):
    by = {}
    for r in recs:
        if r["kind"] == "conc":
            by.setdefault((r["strategy"], r["workers"]), []).append(r)
    rows = []
    for (s, n), L in sorted(by.items(), key=lambda x: (x[0][1], x[0][0])):
        def ph(r, k):
            if n > 1:
                return (r.get("phase_stats") or {}).get(k, {}).get("median")
            w = (r.get("workers_detail") or [{}])[0]
            return (w.get("phases") or {}).get(k)
        row = {"platform": plat, "strategy": s, "workers": n, "runs": len(L),
               "ok": f"{sum(r['ok'] for r in L)}/{n * len(L)}",
               "wall_ms": med([r["wall_ms"] for r in L]),
               "prepare_ms": med([ph(r, "prepare") for r in L]),
               "compile_ms": med([ph(r, "compile_c") for r in L]),
               "drop_ms": med([ph(r, "drop") for r in L])}
        if plat == "linux":
            row.update({
                "cgroup_peak_mib": round(med([r["memory_peak"] for r in L]) / MIB),
                "ram_peak_mib": round(med([r["sampled_peak_shmem"] for r in L]) / MIB),
                "limit_hits": [r["max_events_delta"] for r in L],
                "oom_kills": sum(r["oom_kill_delta"] for r in L),
                "psi_some_ms": round(med([r["psi_some_us_delta"] for r in L]) / 1000, 1),
                "vm_available_min_gib": round(min(r["vm_mem_available_min"] for r in L) / (1 << 30), 2)})
        else:
            row["host_pressure_levels"] = sorted({r["host_before"]["pressure_level"] for r in L} |
                                                 {r["host_after"]["pressure_level"] for r in L})
        rows.append(row)
    return rows


def main():
    lin = load(os.path.join(T, "linux-ram/results.jsonl"))
    mac = load(os.path.join(T, "macos-ram/results.jsonl"))
    host = load(os.path.join(T, "linux-ram/host-pressure.jsonl"))
    s_rows = single_rows(lin, "linux") + single_rows(mac, "macos")
    c_rows = conc_rows(lin, "linux") + conc_rows(mac, "macos")
    ex = [r for r in lin if r["kind"] == "exhaust"]
    fb = [r for r in lin if r["kind"] == "fallback"]

    print("## single\n")
    print("| Platform | Strategy | OK | Prepare | Read | Small writes | Blob copy-up | Temp churn | C build | Rust build | Drop | **Total** |")
    print("| --- | --- | :-: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |")
    for r in s_rows:
        print(f"| {r['platform']} | {r['strategy']} | {r['ok']} | " +
              " | ".join(fmt(r[k]) for k in SINGLE_KEYS[:-1]) + f" | **{fmt(r['total'])}** |")
    print("\n## single memory\n")
    print("| Strategy | RAM after prepare | after writes | after build | still charged at exit | disk footprint | cgroup peak |")
    print("| --- | ---: | ---: | ---: | ---: | ---: | ---: |")
    for r in s_rows:
        if r["platform"] == "linux":
            print(f"| {r['strategy']} | {fmt(r['ram_after_prepare_mib'], 1)} | {fmt(r['ram_after_writes_mib'], 1)} | "
                  f"{fmt(r['ram_after_exec_mib'], 1)} | {fmt(r['ram_charged_at_exit_mib'], 1)} | "
                  f"{fmt(r['disk_footprint_mib'], 1)} | {fmt(r['cgroup_peak_mib'])} |")
    print("\n## conc\n")
    print("| Platform | Workers | Strategy | OK | Wall | Prepare | Build | Drop | cgroup peak MiB | RAM (shmem) peak MiB | limit hits | OOM kills | PSI some ms |")
    print("| --- | ---: | --- | :-: | ---: | ---: | ---: | ---: | ---: | ---: | --- | ---: | ---: |")
    for r in c_rows:
        print(f"| {r['platform']} | {r['workers']} | {r['strategy']} | {r['ok']} | {fmt(r['wall_ms'])} | {fmt(r['prepare_ms'])} | "
              f"{fmt(r['compile_ms'])} | {fmt(r['drop_ms'])} | {r.get('cgroup_peak_mib', '—')} | {r.get('ram_peak_mib', '—')} | "
              f"{r.get('limit_hits', '—')} | {r.get('oom_kills', '—')} | {r.get('psi_some_ms', '—')} |")
    print("\n## exhaust\n")
    for r in ex:
        g = r.get("guest") or {}
        print(f"| {r['case']} | {r['requested_mib']} | {r['reached_mib']} | {r['exit']} | {g.get('error', '')} | "
              f"{r['oom_kill']} | {r['timed_out']} | {r['secs']} | {round((r['shmem_after_exit'] or 0) / MIB, 1)} |")
    print("\n## fallback\n")
    for r in fb:
        print(r["rep"], r["ram_exit"], (r["ram_result"] or {}).get("mib"), r["ram_attempt_secs"], r["disk_exit"], r["disk_secs"])
    levels = [h.get("pressure_level") for h in host]
    print("\nhost pressure levels during Linux run:", {lv: levels.count(lv) for lv in set(levels)},
          "swap first/last:", host[0].get("swap"), "|", host[-1].get("swap"))

    if "--write" in sys.argv:
        out = os.path.join(REPO, "docs/benchmarks/virtualization-ram")
        with open(out + ".jsonl", "w") as f:
            for plat, recs in (("linux", lin), ("macos", mac), ("host", host)):
                for r in recs:
                    r = strip(r)
                    r["platform"] = plat
                    f.write(json.dumps(r, sort_keys=True) + "\n")
        env = next(r for r in lin if r["kind"] == "env")
        summary = {
            "study": "virtualization-ram", "date": "2026-12-17",
            "linux_env": {k: env[k] for k in ("kernel", "machine", "cpus", "bwrap", "gcc", "rustc",
                                              "container_memory_max", "container_swap_max", "workers_memory_max")},
            "macos_probe": next(r for r in mac if r["kind"] == "probe"),
            "integrity": next(r for r in lin if r["kind"] == "integrity"),
            "end": next(r for r in lin if r["kind"] == "end"),
            "single": s_rows, "concurrency": c_rows, "exhaustion": ex, "fallback": fb,
            "host_pressure_levels_during_linux_run": {str(lv): levels.count(lv) for lv in set(levels)},
        }
        with open(out + ".json", "w") as f:
            json.dump(summary, f, indent=1, sort_keys=True)
            f.write("\n")


if __name__ == "__main__":
    main()
