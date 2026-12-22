#!/usr/bin/env python3
"""Aggregation and Markdown report rendering for determinism benchmarks.

Pure data module (no subprocesses): converts sanitized JSONL trial records into
a structured summary dict and a human-readable Markdown report. Strictly avoids
computing paired policy comparisons unless both strategies passed preflight and
actually executed.
"""

from __future__ import annotations

import json
import statistics
from pathlib import Path
from typing import Any


def _stats(values: list[float]) -> dict[str, Any] | None:
    if not values:
        return None
    return {
        "n": len(values),
        "median": round(statistics.median(values), 1),
        "min": round(min(values), 1),
        "max": round(max(values), 1),
    }


def _fmt_ms(stats: dict[str, Any] | None) -> str:
    if not stats:
        return "n/a"
    if stats["n"] == 1:
        return f"{stats['median']:.1f} ms"
    return f"{stats['median']:.1f} ms ({stats['min']:.1f}–{stats['max']:.1f})"


def _fmt_s(stats: dict[str, Any] | None) -> str:
    if not stats:
        return "n/a"
    if stats["n"] == 1:
        return f"{stats['median'] / 1000:.2f} s"
    return f"{stats['median'] / 1000:.2f} s ({stats['min'] / 1000:.2f}–{stats['max'] / 1000:.2f})"


def _fmt_delta(cand_ms: float | None, base_ms: float | None) -> str:
    if cand_ms is None or base_ms is None or base_ms <= 0:
        return "n/a"
    diff = cand_ms - base_ms
    pct = (diff / base_ms) * 100.0
    sign = "+" if diff >= 0 else ""
    return f"{sign}{diff:.1f} ms ({sign}{pct:.1f}%)"


def load_jsonl(path: Path) -> list[dict[str, Any]]:
    records: list[dict[str, Any]] = []
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if line:
            records.append(json.loads(line))
    return records


def _filter_build_digests(
    digests: dict[str, dict[str, str]],
) -> dict[str, dict[str, str]]:
    """Return output digests excluding ephemeral test log outputs (`results.txt`)."""
    out: dict[str, dict[str, str]] = {}
    for act, files in digests.items():
        kept = {k: v for k, v in files.items() if k != "results.txt"}
        if kept:
            out[act] = kept
    return out


def _filter_flat_build_digests(digests: dict[str, str]) -> dict[str, str]:
    """Return flat `action::path` output digests excluding `::results.txt`."""
    return {k: v for k, v in digests.items() if not k.endswith("::results.txt")}


def _diff_action_keys(
    left: dict[str, dict[str, str]], right: dict[str, dict[str, str]]
) -> list[str]:
    return sorted(k for k in (set(left) | set(right)) if left.get(k) != right.get(k))


def summarize_records(records: list[dict[str, Any]]) -> dict[str, Any]:
    metadata: dict[str, Any] = {}
    preflight: dict[str, Any] = {}
    upstream_trials: list[dict[str, Any]] = []
    offline_trials: list[dict[str, Any]] = []
    repro_probes: list[dict[str, Any]] = []

    for rec in records:
        rt = rec.get("record_type")
        if rt == "benchmark_metadata":
            metadata = rec
        elif rt == "preflight":
            preflight = rec
        elif rt == "upstream_trial":
            upstream_trials.append(rec)
        elif rt == "offline_trial":
            offline_trials.append(rec)
        elif rt == "repro_probe":
            repro_probes.append(rec)

    preflight_strats = preflight.get("strategies") or {}

    # --- Upstream aggregation ---
    upstream_projects = list(dict.fromkeys(t["project"] for t in upstream_trials))
    upstream_strategies = list(dict.fromkeys(t["strategy"] for t in upstream_trials))
    upstream_summary: dict[str, Any] = {}

    for proj in upstream_projects:
        p_trials = [t for t in upstream_trials if t["project"] == proj]
        by_strat: dict[str, Any] = {}
        for strat in upstream_strategies:
            s_trials = [t for t in p_trials if t["strategy"] == strat]
            if not s_trials:
                continue
            ok_trials = [t for t in s_trials if t.get("ok")]
            clean_digest_sets = [
                json.dumps(t.get("clean_output_digests") or {}, sort_keys=True)
                for t in ok_trials
                if t.get("clean_output_digests")
            ]
            clean_build_digest_sets = [
                json.dumps(_filter_build_digests(t.get("clean_output_digests") or {}), sort_keys=True)
                for t in ok_trials
                if _filter_build_digests(t.get("clean_output_digests") or {})
            ]
            clean_warm_equal = all(
                (t.get("clean_output_digests") or {}) == (t.get("warm_output_digests") or {})
                for t in ok_trials
            )
            clean_warm_build_equal = all(
                _filter_build_digests(t.get("clean_output_digests") or {})
                == _filter_build_digests(t.get("warm_output_digests") or {})
                for t in ok_trials
            )
            clean_warm_diff_actions = sorted(
                {
                    act
                    for t in ok_trials
                    for act in _diff_action_keys(
                        t.get("clean_output_digests") or {},
                        t.get("warm_output_digests") or {},
                    )
                }
            )
            clean_warm_build_diff_actions = sorted(
                {
                    act
                    for t in ok_trials
                    for act in _diff_action_keys(
                        _filter_build_digests(t.get("clean_output_digests") or {}),
                        _filter_build_digests(t.get("warm_output_digests") or {}),
                    )
                }
            )
            by_strat[strat] = {
                "rounds": len(s_trials),
                "pass_count": len(ok_trials),
                "all_ok": len(ok_trials) == len(s_trials) and len(s_trials) > 0,
                "wall_ms": _stats([float(t["wall_ms"]) for t in ok_trials if t.get("wall_ms") is not None]),
                "outer_wall_ms": _stats([float(t["outer_wall_ms"]) for t in ok_trials if t.get("outer_wall_ms") is not None]),
                "baseline_wall_ms": _stats([float(t["baseline_wall_ms"]) for t in ok_trials if t.get("baseline_wall_ms") is not None]),
                "fault_wall_ms": _stats([float(t["fault_wall_ms"]) for t in ok_trials if t.get("fault_wall_ms") is not None]),
                "warm_wall_ms": _stats([float(t["warm_wall_ms"]) for t in ok_trials if t.get("warm_wall_ms") is not None]),
                "clean_wall_ms": _stats([float(t["clean_wall_ms"]) for t in ok_trials if t.get("clean_wall_ms") is not None]),
                "baseline_cases": ok_trials[0]["baseline_cases"] if ok_trials else 0,
                "warm_local_hits": ok_trials[0]["warm_local_hits"] if ok_trials else 0,
                "clean_executed": ok_trials[0]["clean_executed"] if ok_trials else 0,
                "max_peak_scratch_mib": round(
                    max((t.get("peak_scratch_bytes") or 0) for t in s_trials) / (1024 * 1024),
                    1,
                ),
                "clean_warm_digests_equal": clean_warm_equal if ok_trials else None,
                "clean_warm_build_digests_equal": clean_warm_build_equal if ok_trials else None,
                "clean_warm_diff_actions": clean_warm_diff_actions,
                "clean_warm_build_diff_actions": clean_warm_build_diff_actions,
                "repeat_clean_digests_identical": (
                    len(set(clean_digest_sets)) <= 1 if clean_digest_sets else None
                ),
                "repeat_clean_build_digests_identical": (
                    len(set(clean_build_digest_sets)) <= 1 if clean_build_digest_sets else None
                ),
                "sample_clean_digests": (
                    ok_trials[0].get("clean_output_digests") or {} if ok_trials else {}
                ),
            }

        paired_norm_vs_std: dict[str, Any] | None = None
        if (
            "anneal-standard" in by_strat
            and "anneal-normalized" in by_strat
            and (preflight_strats.get("anneal-standard") or {}).get("status") == "supported"
            and (preflight_strats.get("anneal-normalized") or {}).get("status") == "supported"
            and by_strat["anneal-standard"]["all_ok"]
            and by_strat["anneal-normalized"]["all_ok"]
        ):
            std_s = by_strat["anneal-standard"]
            norm_s = by_strat["anneal-normalized"]
            std_d = std_s.get("sample_clean_digests") or {}
            norm_d = norm_s.get("sample_clean_digests") or {}
            std_bd = _filter_build_digests(std_d)
            norm_bd = _filter_build_digests(norm_d)
            paired_norm_vs_std = {
                "total_wall_delta_ms": round(
                    norm_s["wall_ms"]["median"] - std_s["wall_ms"]["median"], 1
                ),
                "total_wall_delta_pct": round(
                    ((norm_s["wall_ms"]["median"] - std_s["wall_ms"]["median"]) / std_s["wall_ms"]["median"]) * 100.0,
                    2,
                )
                if std_s["wall_ms"]["median"] > 0
                else None,
                "clean_wall_delta_ms": round(
                    norm_s["clean_wall_ms"]["median"] - std_s["clean_wall_ms"]["median"], 1
                )
                if (norm_s["clean_wall_ms"] and std_s["clean_wall_ms"])
                else None,
                "warm_wall_delta_ms": round(
                    norm_s["warm_wall_ms"]["median"] - std_s["warm_wall_ms"]["median"], 1
                )
                if (norm_s["warm_wall_ms"] and std_s["warm_wall_ms"])
                else None,
                "clean_digests_identical": (std_d == norm_d) if (std_d or norm_d) else None,
                "clean_build_digests_identical": (std_bd == norm_bd) if (std_bd or norm_bd) else None,
                "clean_build_diff_actions": _diff_action_keys(std_bd, norm_bd),
            }

        upstream_summary[proj] = {
            "upstream": p_trials[0]["upstream"],
            "ref": p_trials[0]["ref"],
            "languages": p_trials[0]["languages"],
            "rules": p_trials[0]["rules"],
            "scenario": p_trials[0]["scenario"],
            "strategies": by_strat,
            "paired_normalized_vs_standard": paired_norm_vs_std,
        }

    # --- Offline aggregation ---
    offline_workflows = list(dict.fromkeys(t["workflow"] for t in offline_trials))
    offline_strategies = list(dict.fromkeys(t["strategy"] for t in offline_trials))
    offline_summary: dict[str, Any] = {}

    for wf in offline_workflows:
        wf_trials = [t for t in offline_trials if t["workflow"] == wf and not t.get("is_warmup")]
        phases: dict[str, dict[str, Any]] = {}
        for phase in ("cold", "warm_noop"):
            ph_trials = [t for t in wf_trials if t["phase"] == phase]
            by_strat: dict[str, Any] = {}
            for strat in offline_strategies:
                s_trials = [t for t in ph_trials if t["strategy"] == strat]
                if not s_trials:
                    continue
                ok_trials = [t for t in s_trials if t.get("ok")]
                dig_sets = [
                    json.dumps(t.get("output_digests") or {}, sort_keys=True)
                    for t in ok_trials
                    if t.get("output_digests")
                ]
                build_dig_sets = [
                    json.dumps(_filter_flat_build_digests(t.get("output_digests") or {}), sort_keys=True)
                    for t in ok_trials
                    if _filter_flat_build_digests(t.get("output_digests") or {})
                ]
                by_strat[strat] = {
                    "n": len(s_trials),
                    "pass_count": len(ok_trials),
                    "all_ok": len(ok_trials) == len(s_trials) and len(s_trials) > 0,
                    "wall_ms": _stats([float(t["wall_ms"]) for t in ok_trials]),
                    "outer_wall_ms": _stats([float(t["outer_wall_ms"]) for t in ok_trials]),
                    "median_executed": (
                        round(statistics.median([t.get("executed", 0) for t in ok_trials]), 1)
                        if ok_trials
                        else None
                    ),
                    "median_local_hits": (
                        round(statistics.median([t.get("local_hits", 0) for t in ok_trials]), 1)
                        if ok_trials
                        else None
                    ),
                    "digests_stable_across_rounds": (
                        len(set(dig_sets)) <= 1 if dig_sets else None
                    ),
                    "build_digests_stable_across_rounds": (
                        len(set(build_dig_sets)) <= 1 if build_dig_sets else None
                    ),
                }
            phases[phase] = by_strat
        offline_summary[wf] = phases

    # --- Repro probe aggregation ---
    repro_summary = {p["strategy"]: p for p in repro_probes}

    paired_policies_executed = (
        (preflight_strats.get("anneal-standard") or {}).get("status") == "supported"
        and (preflight_strats.get("anneal-normalized") or {}).get("status") == "supported"
        and "anneal-standard" in set(upstream_strategies + offline_strategies)
        and "anneal-normalized" in set(upstream_strategies + offline_strategies)
    )

    return {
        "version": 1,
        "paired_policies_executed": paired_policies_executed,
        "metadata": metadata,
        "preflight": preflight,
        "upstream": upstream_summary,
        "offline": offline_summary,
        "repro_probe": repro_summary,
    }


def render_markdown_report(
    summary: dict[str, Any],
    *,
    jsonl_rel: str = "determinism.jsonl",
    summary_rel: str = "determinism-summary.json",
) -> str:
    meta = summary.get("metadata") or {}
    pre = summary.get("preflight") or {}
    host = pre.get("host") or {}
    binary = pre.get("binary") or {}
    strats_pre = pre.get("strategies") or {}
    upstream = summary.get("upstream") or {}
    offline = summary.get("offline") or {}
    repro = summary.get("repro_probe") or {}
    paired_ok = summary.get("paired_policies_executed") is True

    lines: list[str] = []
    lines.append("# Execution strategy & determinism benchmarks")
    lines.append("")

    if paired_ok:
        lines.append(
            f"> **Status:** Paired execution-strategy measurements on `{host.get('platform', 'unknown')}` "
            f"using `{binary.get('binary_rel', 'unknown')}` (`--execution-policy` verified by preflight). "
            f"Raw sanitized records: [{jsonl_rel}]({jsonl_rel}); aggregated summary: [{summary_rel}]({summary_rel})."
        )
    else:
        lines.append(
            f"> **Status:** Baseline & independent-strategy measurements on `{host.get('platform', 'unknown')}` "
            f"using `{binary.get('binary_rel', 'unknown')}`. "
            "**`--execution-policy` (`standard` / `normalized` / `hermit`) was not supported by this binary at run time** "
            "(explicitly refused by preflight; no synthetic or fallback policy comparison was fabricated). "
            f"Raw sanitized records: [{jsonl_rel}]({jsonl_rel}); aggregated summary: [{summary_rel}]({summary_rel})."
        )
    lines.append("")
    lines.append(
        "Harness: [scripts/bench-determinism/run.py](../../scripts/bench-determinism/run.py) "
        "(offline tests: [scripts/bench-determinism/test_bench_determinism.py](../../scripts/bench-determinism/test_bench_determinism.py))."
    )
    lines.append("")

    # --- Environment & binary metadata ---
    lines.append("## Environment and measured binaries")
    lines.append("")
    lines.append("| Component | Observed value |")
    lines.append("| --- | --- |")
    lines.append(f"| Host | `{host.get('platform', 'unknown')}` (`{host.get('machine', '?')}`, {host.get('cpu_count', '?')} CPUs) |")
    if host.get("loadavg"):
        la = host["loadavg"]
        lines.append(f"| Host load average (at preflight) | `{la[0]} / {la[1]} / {la[2]}` |")
    lines.append(f"| Anneal binary | `{binary.get('binary_rel', 'unknown')}` (`{binary.get('version') or 'unknown'}`) |")
    if binary.get("sha256"):
        lines.append(f"| Anneal binary SHA-256 | `{binary['sha256']}` |")
    if binary.get("wrapper_sha256"):
        lines.append(f"| `anneal-rustc-wrapper` SHA-256 | `{binary['wrapper_sha256']}` |")
    if binary.get("toolchain_manifest_name"):
        lines.append(
            f"| Nix toolchain manifest | `{binary['toolchain_manifest_name']}` (SHA-256 `{(binary.get('toolchain_manifest_sha256') or '')[:16]}…`) |"
        )
    native_tools = (pre.get("native_tools") or {}).get("tools") or {}
    if native_tools:
        tool_bits = [
            f"{k}: `{v.get('version') or ('ok' if v.get('available') else 'missing')}`"
            for k, v in native_tools.items()
        ]
        lines.append(f"| Native tools | {'; '.join(tool_bits)} |")
    lines.append(f"| Temp disk cap per trial | `{meta.get('max_temp_mib', 1024)} MiB` (serial execution, immediate purge) |")
    lines.append("")

    # --- Preflight matrix ---
    lines.append("## Preflight capability matrix")
    lines.append("")
    lines.append(
        "Every strategy is empirically probed before benchmarking. Unsupported policies are "
        "recorded explicitly and never silently compared through ignored environment variables."
    )
    lines.append("")
    lines.append("| Strategy | Status | Direct probe | Scenario forwarding | Preflight finding |")
    lines.append("| --- | --- | --- | --- | --- |")
    for sname in (
        "native",
        "native-normalized",
        "anneal-baseline",
        "anneal-standard",
        "anneal-normalized",
        "anneal-hermit",
    ):
        info = strats_pre.get(sname)
        if not info:
            continue
        st = "SUPPORTED" if info.get("status") == "supported" else "UNSUPPORTED"
        d_ok = "pass" if info.get("direct_supported") else "no"
        sc = info.get("scenario_supported")
        s_ok = "pass" if sc is True else ("n/a" if sc is None or info.get("kind") == "independent_native" else "no")
        reason = str(info.get("reason") or "").replace("|", "\\|")
        lines.append(f"| `{sname}` | **{st}** | {d_ok} | {s_ok} | {reason} |")
    lines.append("")

    # --- Upstream scenario workflows ---
    lines.append("## Upstream workflows (`anneal scenario`)")
    lines.append("")
    if upstream:
        lines.append(
            "Selected pinned upstream scenarios from `scripts/fixtures/corpus/scenarios/*.toml` "
            "run serially (one project at a time) with per-trial isolated `TMPDIR` purged "
            "immediately after each trial and interleaved strategy ordering across rounds."
        )
        lines.append("")
        lines.append(
            "| Project | Strategy | Rounds (Pass) | Total scenario | Baseline | Fault | Warm parity | Clean parity | Warm hits | Build digests (clean=warm) | Peak tmp |"
        )
        lines.append(
            "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | ---: |"
        )
        for proj, pdata in upstream.items():
            for strat, sdata in (pdata.get("strategies") or {}).items():
                cw_b = sdata.get("clean_warm_build_digests_equal")
                diff_b = sdata.get("clean_warm_build_diff_actions") or []
                if cw_b is True:
                    cw_str = "all match"
                elif cw_b is False:
                    cw_str = f"diff ({', '.join(diff_b)})"
                else:
                    cw_str = "n/a"
                lines.append(
                    f"| `{proj}` (`{pdata['upstream']}` {pdata['ref']}) | `{strat}` | "
                    f"{sdata['pass_count']}/{sdata['rounds']} | "
                    f"{_fmt_s(sdata.get('wall_ms'))} | "
                    f"{_fmt_s(sdata.get('baseline_wall_ms'))} | "
                    f"{_fmt_s(sdata.get('fault_wall_ms'))} | "
                    f"{_fmt_s(sdata.get('warm_wall_ms'))} | "
                    f"{_fmt_s(sdata.get('clean_wall_ms'))} | "
                    f"{sdata.get('warm_local_hits', 0)} | "
                    f"{cw_str} | "
                    f"{sdata.get('max_peak_scratch_mib', 0):.1f} MiB |"
                )
        lines.append("")
        lines.append(
            "_Note on build digests:_ excludes ephemeral test log outputs (`results.txt`, which include "
            "per-test wall-clock durations from `node --test` and `pytest`). Any remaining build-action "
            "digest differences between clean and warm runs are listed explicitly in the table above."
        )
        lines.append("")

        paired_rows = [
            (proj, pdata["paired_normalized_vs_standard"])
            for proj, pdata in upstream.items()
            if pdata.get("paired_normalized_vs_standard")
        ]
        if paired_rows:
            lines.append("### Paired overhead: `anneal-normalized` vs `anneal-standard`")
            lines.append("")
            lines.append(
                "| Project | Total scenario delta | Clean verify delta | Warm verify delta | Clean build digests (`normalized` vs `standard`) |"
            )
            lines.append("| --- | ---: | ---: | ---: | --- |")
            for proj, pair in paired_rows:
                std_s = upstream[proj]["strategies"]["anneal-standard"]
                norm_s = upstream[proj]["strategies"]["anneal-normalized"]
                tot_d = _fmt_delta(
                    (norm_s.get("wall_ms") or {}).get("median"),
                    (std_s.get("wall_ms") or {}).get("median"),
                )
                cln_d = _fmt_delta(
                    (norm_s.get("clean_wall_ms") or {}).get("median"),
                    (std_s.get("clean_wall_ms") or {}).get("median"),
                )
                wrm_d = _fmt_delta(
                    (norm_s.get("warm_wall_ms") or {}).get("median"),
                    (std_s.get("warm_wall_ms") or {}).get("median"),
                )
                eq_b = pair.get("clean_build_digests_identical")
                bdiffs = pair.get("clean_build_diff_actions") or []
                if eq_b is True:
                    eq_str = "identical"
                elif eq_b is False:
                    eq_str = f"differ ({', '.join(bdiffs)})"
                else:
                    eq_str = "n/a"
                lines.append(f"| `{proj}` | {tot_d} | {cln_d} | {wrm_d} | {eq_str} |")
            lines.append("")
        else:
            lines.append(
                "_No paired `anneal-normalized` vs `anneal-standard` delta table is shown because "
                "both policies were not simultaneously preflight-supported and executed in this run._"
            )
            lines.append("")
    else:
        lines.append("_No upstream scenario trials were executed in this run._")
        lines.append("")

    # --- Offline repeated workflows ---
    lines.append("## Comparable repeated offline workflows")
    lines.append("")
    if offline:
        lines.append(
            "Measured offline with zero network access using the exact same Nix toolchains "
            "(1 discarded warmup + repeated interleaved paired rounds per workflow). "
            "Native strategies have no build cache and re-execute all steps on `warm_noop`."
        )
        lines.append("")
        for wf, phases in offline.items():
            lines.append(f"### Offline workflow: `{wf}`")
            lines.append("")
            lines.append(
                "| Phase | Strategy | Measured rounds (Pass) | Median wall (min–max) | Executed / Local hits | Build digests stable |"
            )
            lines.append("| --- | --- | ---: | ---: | ---: | --- |")
            for phase in ("cold", "warm_noop"):
                by_strat = phases.get(phase) or {}
                for strat, sdata in by_strat.items():
                    stab = sdata.get("build_digests_stable_across_rounds")
                    stab_str = "yes" if stab is True else ("no" if stab is False else "n/a")
                    lines.append(
                        f"| `{phase}` | `{strat}` | {sdata['pass_count']}/{sdata['n']} | "
                        f"{_fmt_ms(sdata.get('wall_ms'))} | "
                        f"{sdata.get('median_executed', 0)} / {sdata.get('median_local_hits', 0)} | "
                        f"{stab_str} |"
                    )
            lines.append("")

            # Compute paired deltas when applicable
            delta_notes: list[str] = []
            cold_map = phases.get("cold") or {}
            if "native" in cold_map and "native-normalized" in cold_map:
                d_nat = _fmt_delta(
                    (cold_map["native-normalized"].get("wall_ms") or {}).get("median"),
                    (cold_map["native"].get("wall_ms") or {}).get("median"),
                )
                delta_notes.append(f"- `native-normalized` vs `native` (cold): {d_nat}")
            if (
                "anneal-standard" in cold_map
                and "anneal-normalized" in cold_map
                and (strats_pre.get("anneal-standard") or {}).get("status") == "supported"
                and (strats_pre.get("anneal-normalized") or {}).get("status") == "supported"
            ):
                d_an = _fmt_delta(
                    (cold_map["anneal-normalized"].get("wall_ms") or {}).get("median"),
                    (cold_map["anneal-standard"].get("wall_ms") or {}).get("median"),
                )
                delta_notes.append(f"- `anneal-normalized` vs `anneal-standard` (cold): {d_an}")
            if delta_notes:
                lines.extend(delta_notes)
                lines.append("")
    else:
        lines.append("_No offline workflows were executed in this run._")
        lines.append("")

    # --- Cross-environment reproducibility probe ---
    lines.append("## Cross-environment reproducibility probe (`c-repro`)")
    lines.append("")
    if repro:
        lines.append(
            "Two independent cold builds separated by >1.1 s across distinct ambient host "
            "environments (`TZ=America/Chicago LC_ALL=en_US.UTF-8` vs `TZ=Asia/Tokyo LC_ALL=C`). "
            "`libmath.o` (`__DATE__`/`__TIME__`), `libmath.a` (`ar rcs`), `repro_cli`, and "
            "`build_meta.json` test cooperative environment normalization; `clock_raw.txt` "
            "(`time.time_ns()`, ignoring `SOURCE_DATE_EPOCH`) explicitly demonstrates the "
            "uncooperative-syscall boundary that cooperative normalization does **not** claim to solve."
        )
        lines.append("")
        lines.append(
            "| Strategy | `libmath.o` | `libmath.a` | `repro_cli` | `build_meta.json` | Cooperative 4/4 | Uncooperative `clock_raw.txt` |"
        )
        lines.append("| --- | --- | --- | --- | --- | --- | --- |")
        for strat, rec in repro.items():
            m = rec.get("matches") or {}

            def _cell(val: bool | None) -> str:
                if val is True:
                    return "MATCH"
                if val is False:
                    return "DIVERGED"
                return "n/a"

            coop = "**MATCH**" if rec.get("cooperative_all_match") else "DIVERGED"
            lines.append(
                f"| `{strat}` | {_cell(m.get('libmath.o'))} | {_cell(m.get('libmath.a'))} | "
                f"{_cell(m.get('repro_cli'))} | {_cell(m.get('build_meta.json'))} | "
                f"{coop} | {_cell(m.get('clock_raw.txt'))} |"
            )
        lines.append("")
    else:
        lines.append("_No cross-environment reproducibility probe records present._")
        lines.append("")

    # --- Limitations ---
    lines.append("## Limitations and scope")
    lines.append("")
    lines.append(
        "- **Platform and Hermit availability:** Hermit requires Linux `x86_64` and is "
        "unavailable on macOS `arm64`. This report makes no empirical claims about Hermit "
        "overhead or behavior unless a Linux `x86_64` preflight probe explicitly succeeded."
    )
    lines.append(
        "- **Sandbox grade on macOS:** Anneal runs under macOS Seatbelt (`LoudBestEffort`), "
        "not Linux namespace enforcement."
    )
    lines.append(
        "- **Cooperative normalization boundary:** `--execution-policy normalized` sets "
        "cooperative deterministic defaults (`SOURCE_DATE_EPOCH=946684800`, `TZ=UTC`, "
        "`LC_ALL=C.UTF-8`, `LANG=C.UTF-8`, `ZERO_AR_DATE=1`). As the `clock_raw.txt` probe shows, "
        "uncooperative wall-clock calls (`time.time_ns()`), PIDs, ASLR, or thread races "
        "still vary without syscall-level interception."
    )
    lines.append(
        "- **Shared host variance & build profile:** Measurements on a shared workstation "
        "reflect host contention (load averages are recorded in the raw JSONL). "
        "Development-profile binaries carry higher CLI/orchestration overhead than release builds."
    )
    lines.append(
        "- **Temporary disk discipline:** Upstream scenarios run serially (one project at a "
        "time) with per-trial isolated `TMPDIR` purged immediately after each trial and a live "
        f"{meta.get('max_temp_mib', 1024)} MiB temporary scratch cap."
    )
    lines.append("")

    # --- Reproduce ---
    lines.append("## Reproduce")
    lines.append("")
    lines.append("Run from the Anneal repository root inside `nix develop`:")
    lines.append("")
    lines.append("```sh")
    lines.append("# Offline unit & schema tests (no network, no builds)")
    lines.append(
        "nix develop --command python3 -B -m unittest discover -s scripts/bench-determinism -p 'test_*.py'"
    )
    lines.append("")
    lines.append("# Preflight check on candidate binary")
    lines.append(
        "nix develop --command python3 -B scripts/bench-determinism/run.py --anneal target/determinism/anneal --preflight-only"
    )
    lines.append("")
    lines.append("# One-shot paired benchmark on candidate binary (standard vs normalized + native baselines; Hermit preflighted)")
    lines.append(
        "nix develop --command python3 -B scripts/bench-determinism/run.py "
        "--anneal target/determinism/anneal --require-paired-policies "
        "--projects unified,lz4,click --upstream-rounds 2 --offline-rounds 5 "
        "--jsonl docs/benchmarks/determinism.jsonl "
        "--summary-json docs/benchmarks/determinism-summary.json "
        "--report-md docs/benchmarks/determinism.md"
    )
    lines.append("```")
    lines.append("")
    return "\n".join(lines)
