"""Catalog and static validator for Anneal's nondeterminism regression corpus."""

from __future__ import annotations

import ast
from dataclasses import dataclass
from pathlib import Path
from typing import Any


CATEGORIES: tuple[str, ...] = (
    "time",
    "rng",
    "fs",
    "process_env",
    "subprocess",
    "threads",
    "hardware",
    "control",
)


@dataclass(frozen=True)
class ProbeSpec:
    id: str
    category: str
    kind: str  # "probe" | "control"
    description: str
    arch_gate: str | None  # None | "x86_64" | "arm64"
    expected_standard: str
    expected_normalized: str
    expected_hermit: str

    @property
    def target(self) -> str:
        return f"//:{self.id}"

    @property
    def output_file(self) -> str:
        return f"{self.id}.json"


PROBE_SPECS: tuple[ProbeSpec, ...] = (
    # 1. Wall & monotonic time
    ProbeSpec(
        id="time_wall_clock",
        category="time",
        kind="probe",
        description="Raw wall-clock nanoseconds via time.time_ns() and CLOCK_REALTIME",
        arch_gate=None,
        expected_standard="diverged",
        expected_normalized="diverged",
        expected_hermit="converged (virtualized clock on x86_64 Linux)",
    ),
    ProbeSpec(
        id="time_monotonic",
        category="time",
        kind="probe",
        description="Monotonic, perf_counter, and process CPU clocks in nanoseconds",
        arch_gate=None,
        expected_standard="diverged",
        expected_normalized="diverged",
        expected_hermit="converged (virtualized clock on x86_64 Linux)",
    ),
    ProbeSpec(
        id="time_source_date_epoch",
        category="time",
        kind="probe",
        description="Timestamp respecting SOURCE_DATE_EPOCH + TZ/locale (falls back to wall clock when unset)",
        arch_gate=None,
        expected_standard="diverged (SOURCE_DATE_EPOCH unset)",
        expected_normalized="converged (fixed SOURCE_DATE_EPOCH + TZ/locale)",
        expected_hermit="converged",
    ),
    # 2. RNG via APIs and device
    ProbeSpec(
        id="rng_os_api",
        category="rng",
        kind="probe",
        description="OS CSPRNG via os.urandom, secrets.token_bytes, and getrandom/getentropy (SHA-256 hashed)",
        arch_gate=None,
        expected_standard="diverged",
        expected_normalized="diverged",
        expected_hermit="converged (deterministic entropy interception)",
    ),
    ProbeSpec(
        id="rng_dev_urandom",
        category="rng",
        kind="probe",
        description="Direct /dev/urandom device read (32 bytes, SHA-256 hashed)",
        arch_gate=None,
        expected_standard="diverged",
        expected_normalized="diverged",
        expected_hermit="converged (deterministic /dev/urandom interception)",
    ),
    ProbeSpec(
        id="rng_unseeded_prng",
        category="rng",
        kind="probe",
        description="Implicitly-seeded random.Random(), uuid.uuid4(), and randomized Python str hash (SHA-256 hashed)",
        arch_gate=None,
        expected_standard="diverged",
        expected_normalized="diverged",
        expected_hermit="converged",
    ),
    # 3. Filesystem metadata & directory order
    ProbeSpec(
        id="fs_inode_mtime",
        category="fs",
        kind="probe",
        description="Freshly created file/dir and staged input stat metadata (inode, dev, mtime_ns, ctime_ns)",
        arch_gate=None,
        expected_standard="diverged",
        expected_normalized="diverged",
        expected_hermit="converged or measured (depends on stat virtualization)",
    ),
    ProbeSpec(
        id="fs_readdir_order",
        category="fs",
        kind="probe",
        description="Unsorted os.listdir() order of staged inputs and scratch directory entries",
        arch_gate=None,
        expected_standard="measured (APFS often sorted; ext4/tmpfs may diverge)",
        expected_normalized="measured (filesystem dependent)",
        expected_hermit="measured",
    ),
    ProbeSpec(
        id="fs_sandbox_paths",
        category="fs",
        kind="probe",
        description="Observed cwd, realpath('.'), HOME, TMPDIR, and PWD inside the sealed sandbox",
        arch_gate=None,
        expected_standard="diverged on macOS Seatbelt; converged on Linux bwrap (/work)",
        expected_normalized="diverged on macOS Seatbelt; converged on Linux bwrap (/work)",
        expected_hermit="converged (/work, /home/anneal, /tmp)",
    ),
    # 4. PID / Host / Environment
    ProbeSpec(
        id="proc_pid",
        category="process_env",
        kind="probe",
        description="Process identity: getpid, getppid, getpgrp, and getsid",
        arch_gate=None,
        expected_standard="diverged on macOS; converged on Linux PID namespace",
        expected_normalized="diverged on macOS; converged on Linux PID namespace",
        expected_hermit="converged (PID namespace + deterministic replay)",
    ),
    ProbeSpec(
        id="proc_host_identity",
        category="process_env",
        kind="probe",
        description="Host/kernel identity: hostname, uname, uid/gid, and cpu_count",
        arch_gate=None,
        expected_standard="converged on same host; varies across hosts/kernels",
        expected_normalized="converged on same host",
        expected_hermit="converged",
    ),
    ProbeSpec(
        id="env_host_perturbation",
        category="process_env",
        kind="probe",
        description="Checks whether host env perturbations (TZ, LC_ALL, SOURCE_DATE_EPOCH, ANNEAL_DET_PERTURB) leak",
        arch_gate=None,
        expected_standard="converged (Sealed scrubs ambient host env)",
        expected_normalized="converged (Sealed scrubs host env + fixes SOURCE_DATE_EPOCH/TZ/locale)",
        expected_hermit="converged",
    ),
    # 5. Subprocesses
    ProbeSpec(
        id="subproc_fanout",
        category="subprocess",
        kind="probe",
        description="Concurrent child process fan-out PIDs and asynchronous waitpid completion order",
        arch_gate=None,
        expected_standard="diverged (measured; scheduling & PIDs)",
        expected_normalized="diverged (measured)",
        expected_hermit="converged (deterministic process scheduling)",
    ),
    ProbeSpec(
        id="subproc_pipe_interleave",
        category="subprocess",
        kind="probe",
        description="Concurrent multi-process writes interleaved onto a shared POSIX pipe",
        arch_gate=None,
        expected_standard="measured (often diverged under concurrent scheduling)",
        expected_normalized="measured (often diverged)",
        expected_hermit="converged (deterministic scheduling)",
    ),
    # 6. Threads & Scheduling
    ProbeSpec(
        id="threads_race_order",
        category="threads",
        kind="probe",
        description="Concurrent thread lock-acquisition order across 8 workers and 12 rounds",
        arch_gate=None,
        expected_standard="measured (often diverged)",
        expected_normalized="measured (often diverged)",
        expected_hermit="converged (deterministic thread scheduling)",
    ),
    ProbeSpec(
        id="threads_native_id",
        category="threads",
        kind="probe",
        description="Thread identifiers (threading.get_ident, get_native_id) and join order",
        arch_gate=None,
        expected_standard="diverged",
        expected_normalized="diverged",
        expected_hermit="converged",
    ),
    # 7. Hardware signals (architecture & CPU feature gated)
    ProbeSpec(
        id="hw_x86_rdtsc",
        category="hardware",
        kind="probe",
        description="x86_64 RDTSC hardware cycle counter (architecture-gated)",
        arch_gate="x86_64",
        expected_standard="diverged on x86_64; unsupported on non-x86_64",
        expected_normalized="diverged on x86_64; unsupported on non-x86_64",
        expected_hermit="converged on x86_64 Linux (RDTSC trapped)",
    ),
    ProbeSpec(
        id="hw_x86_rdrand",
        category="hardware",
        kind="probe",
        description="x86_64 RDRAND hardware RNG gated by CPUID ECX[30] (SHA-256 hashed)",
        arch_gate="x86_64",
        expected_standard="diverged on x86_64 with RDRAND; unsupported otherwise",
        expected_normalized="diverged on x86_64 with RDRAND; unsupported otherwise",
        expected_hermit="converged or unsupported (CPUID/RDRAND virtualized)",
    ),
    ProbeSpec(
        id="hw_arm64_cntvct",
        category="hardware",
        kind="probe",
        description="ARM64 CNTVCT_EL0 virtual counter register (architecture-gated)",
        arch_gate="arm64",
        expected_standard="diverged on arm64; unsupported on non-arm64",
        expected_normalized="diverged on arm64; unsupported on non-arm64",
        expected_hermit="unsupported (hermit is x86_64 Linux only)",
    ),
    ProbeSpec(
        id="hw_arm64_rndr",
        category="hardware",
        kind="probe",
        description="ARM64 ARMv8.5 RNDR hardware RNG gated by FEAT_RNG (SHA-256 hashed)",
        arch_gate="arm64",
        expected_standard="diverged on arm64 with FEAT_RNG; unsupported otherwise",
        expected_normalized="diverged on arm64 with FEAT_RNG; unsupported otherwise",
        expected_hermit="unsupported (hermit is x86_64 Linux only)",
    ),
    # 8. Stable controls
    ProbeSpec(
        id="control_pure_hash",
        category="control",
        kind="control",
        description="Pure sorted SHA-256 digest over declared inputs (must always converge)",
        arch_gate=None,
        expected_standard="converged",
        expected_normalized="converged",
        expected_hermit="converged",
    ),
    ProbeSpec(
        id="control_seeded_prng",
        category="control",
        kind="control",
        description="Explicitly seeded random.Random(0x5EED1234) SHA-256 digest (must always converge)",
        arch_gate=None,
        expected_standard="converged",
        expected_normalized="converged",
        expected_hermit="converged",
    ),
    ProbeSpec(
        id="control_canonical_tar",
        category="control",
        kind="control",
        description="Canonical USTAR archive (mtime=0, uid=0, sorted) SHA-256 digest (must always converge)",
        arch_gate=None,
        expected_standard="converged",
        expected_normalized="converged",
        expected_hermit="converged",
    ),
)

SPECS_BY_ID: dict[str, ProbeSpec] = {spec.id: spec for spec in PROBE_SPECS}


def parse_build_rules(
    build_path: Path,
) -> tuple[dict[str, dict[str, Any]], dict[str, dict[str, Any]]]:
    """Parse top-level `genrule(...)` and `filegroup(...)` calls in BUILD.anneal."""
    tree = ast.parse(build_path.read_text(encoding="utf-8"), filename=str(build_path))
    genrules: dict[str, dict[str, Any]] = {}
    filegroups: dict[str, dict[str, Any]] = {}

    for stmt in tree.body:
        if not isinstance(stmt, ast.Expr) or not isinstance(stmt.value, ast.Call):
            continue
        call = stmt.value
        if not isinstance(call.func, ast.Name):
            continue
        rule_name = call.func.id
        if rule_name not in ("genrule", "filegroup"):
            continue
        attrs: dict[str, Any] = {}
        for kw in call.keywords:
            if kw.arg is None:
                continue
            attrs[kw.arg] = ast.literal_eval(kw.value)
        name = attrs.get("name")
        if not isinstance(name, str) or not name:
            raise ValueError(f"{rule_name} missing string 'name' in {build_path}")
        if rule_name == "genrule":
            if name in genrules:
                raise ValueError(f"duplicate genrule {name!r} in {build_path}")
            genrules[name] = attrs
        else:
            if name in filegroups:
                raise ValueError(f"duplicate filegroup {name!r} in {build_path}")
            filegroups[name] = attrs

    return genrules, filegroups


def validate_corpus(workspace_dir: Path) -> list[str]:
    """Validate examples/determinism against PROBE_SPECS. Returns list of errors."""
    errors: list[str] = []
    anneal_toml = workspace_dir / "anneal.toml"
    build_file = workspace_dir / "BUILD.anneal"

    if not anneal_toml.is_file():
        errors.append(f"missing {anneal_toml}")
    if not build_file.is_file():
        errors.append(f"missing {build_file}")
        return errors

    # Catalog internal invariants
    seen_ids: set[str] = set()
    seen_categories: set[str] = set()
    control_count = 0
    for spec in PROBE_SPECS:
        if spec.id in seen_ids:
            errors.append(f"duplicate catalog id: {spec.id}")
        seen_ids.add(spec.id)
        if spec.category not in CATEGORIES:
            errors.append(f"unknown category {spec.category!r} for {spec.id}")
        seen_categories.add(spec.category)
        if spec.kind not in ("probe", "control"):
            errors.append(f"invalid kind {spec.kind!r} for {spec.id}")
        if spec.kind == "control":
            control_count += 1
        if spec.arch_gate not in (None, "x86_64", "arm64"):
            errors.append(f"invalid arch_gate {spec.arch_gate!r} for {spec.id}")

    missing_cats = set(CATEGORIES) - seen_categories
    if missing_cats:
        errors.append(f"missing required categories: {sorted(missing_cats)}")
    if control_count < 1:
        errors.append("corpus must define at least one stable control")

    try:
        genrules, filegroups = parse_build_rules(build_file)
    except Exception as exc:  # noqa: BLE001
        errors.append(f"failed to parse {build_file}: {exc}")
        return errors

    # Verify filegroup srcs exist
    for fg_name, attrs in filegroups.items():
        for rel in attrs.get("srcs", []):
            if not (workspace_dir / rel).is_file():
                errors.append(f"filegroup {fg_name} references missing src {rel!r}")

    catalog_ids = set(SPECS_BY_ID.keys())
    build_ids = set(genrules.keys())
    missing_in_build = sorted(catalog_ids - build_ids)
    extra_in_build = sorted(build_ids - catalog_ids)
    if missing_in_build:
        errors.append(f"catalog targets missing in BUILD.anneal: {missing_in_build}")
    if extra_in_build:
        errors.append(f"BUILD.anneal genrules missing from catalog: {extra_in_build}")

    for spec in PROBE_SPECS:
        rule = genrules.get(spec.id)
        if rule is None:
            continue
        if rule.get("outs") != [spec.output_file]:
            errors.append(
                f"target {spec.target}: expected outs={[spec.output_file]!r}, got {rule.get('outs')!r}"
            )
        if rule.get("deterministic") is not True:
            errors.append(
                f"target {spec.target}: expected deterministic=True, got {rule.get('deterministic')!r}"
            )
        if not isinstance(rule.get("cmd"), str) or not rule["cmd"].strip():
            errors.append(f"target {spec.target}: missing non-empty cmd")
        for rel in rule.get("srcs", []):
            if not (workspace_dir / rel).is_file():
                errors.append(f"target {spec.target}: missing src file {rel!r}")
        for dep in rule.get("deps", []):
            if dep.startswith("//:"):
                dep_name = dep[3:]
                if dep_name not in filegroups and dep_name not in genrules:
                    errors.append(f"target {spec.target}: unknown dep {dep!r}")

    return errors
