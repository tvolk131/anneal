"""Deterministic workload model, PRNG, and fault-injection planner for differential integrity tests."""

from __future__ import annotations

import hashlib
import json
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any

MASK64 = 0xFFFFFFFFFFFFFFFF

# Fixed historical timestamps for same-length / backdated mtime tricks.
BACKDATED_MTIME = 915_148_800  # 1999-01-01T00:00:00Z
BASELINE_MTIME = 1_700_000_100
TOUCHED_MTIME = 1_800_000_000

TREE_CONST_BYTES = b"tree-const=v1\n"

ALL_OP_KINDS: tuple[str, ...] = (
    "initial",
    "edit_same_len_backdated",
    "mtime_only_touch",
    "edit_tree_asset",
    "edit_app_only",
    "toggle_extra_file",
    "breaking_test_edit",
    "broken_build_edit",
    "revert_history",
    "corrupt_leaf_blob",
    "corrupt_upstream_blob_downstream_miss",
    "corrupt_tree_child_blob",
    "corrupt_tree_manifest_blob",
    "corrupt_source_blob_warm_digest_cache",
    "delete_cas_blob",
    "corrupt_action_entry",
    "corrupt_digest_cache_and_debris",
    "crash_inject_recover",
    "sigkill_midflight_recover",
    "concurrent_shared_wave",
    "misdeclared_determinism_check",
    "gc_sweep",
)

# Weights used during seeded random trace generation (after step 0 "initial").
DEFAULT_OP_WEIGHTS: tuple[tuple[str, int], ...] = (
    ("edit_same_len_backdated", 12),
    ("mtime_only_touch", 8),
    ("edit_tree_asset", 10),
    ("edit_app_only", 10),
    ("toggle_extra_file", 8),
    ("breaking_test_edit", 8),
    ("broken_build_edit", 5),
    ("revert_history", 10),
    ("corrupt_leaf_blob", 12),
    ("corrupt_upstream_blob_downstream_miss", 10),
    ("corrupt_tree_child_blob", 9),
    ("corrupt_tree_manifest_blob", 7),
    ("corrupt_source_blob_warm_digest_cache", 7),
    ("delete_cas_blob", 9),
    ("corrupt_action_entry", 9),
    ("corrupt_digest_cache_and_debris", 6),
    ("crash_inject_recover", 9),
    ("sigkill_midflight_recover", 5),
    ("concurrent_shared_wave", 7),
    ("misdeclared_determinism_check", 6),
    ("gc_sweep", 5),
)

# Core high-signal faults guaranteed to appear early in CI traces so bounded runs
# always exercise every critical integrity invariant.
CI_REQUIRED_OPS: tuple[str, ...] = (
    "edit_same_len_backdated",
    "mtime_only_touch",
    "corrupt_leaf_blob",
    "corrupt_upstream_blob_downstream_miss",
    "corrupt_tree_child_blob",
    "corrupt_source_blob_warm_digest_cache",
    "delete_cas_blob",
    "corrupt_action_entry",
    "crash_inject_recover",
    "concurrent_shared_wave",
    "misdeclared_determinism_check",
    "revert_history",
)


class SplitMix64:
    """Deterministic 64-bit PRNG (identical algorithm in Python and Rust)."""

    def __init__(self, seed: int) -> None:
        self.state = seed & MASK64

    def next_u64(self) -> int:
        self.state = (self.state + 0x9E3779B97F4A7C15) & MASK64
        z = self.state
        z = ((z ^ (z >> 30)) * 0xBF58476D1CE4E5B9) & MASK64
        z = ((z ^ (z >> 27)) * 0x94D049BB133111EB) & MASK64
        return (z ^ (z >> 31)) & MASK64

    def next_range(self, upper: int) -> int:
        if upper <= 0:
            raise ValueError(f"upper must be > 0, got {upper}")
        return self.next_u64() % upper

    def choice(self, items: tuple[Any, ...] | list[Any]) -> Any:
        if not items:
            raise ValueError("cannot choose from empty sequence")
        return items[self.next_range(len(items))]

    def weighted_choice(self, items: tuple[tuple[str, int], ...]) -> str:
        total = sum(weight for _, weight in items)
        if total <= 0:
            raise ValueError("total weight must be > 0")
        pick = self.next_range(total)
        acc = 0
        for name, weight in items:
            acc += weight
            if pick < acc:
                return name
        return items[-1][0]


@dataclass(frozen=True)
class WorkspaceState:
    """Declarative snapshot of the multi-package synthetic Anneal workspace."""

    core_val: str  # fixed-width 4-char token, e.g. "0001" or "FAIL"
    extra_val: str | None  # optional lib/extra.txt token
    asset_val: str  # assets/asset.txt token
    app_val: str  # app/app.txt token
    readme_val: str  # app/README.txt token
    flaky_in: str  # app/flaky_in.txt token
    build_broken: bool = False
    mtimes: dict[str, int] = field(default_factory=dict)

    def render_files(self) -> dict[str, bytes]:
        """Materialize the declarative workspace into relative-path -> raw bytes."""
        files: dict[str, bytes] = {}

        if self.build_broken:
            lib_cmd = "echo deliberate-build-failure >&2; exit 1"
        elif self.extra_val is not None:
            lib_cmd = "cat core.txt extra.txt > $(OUTS)"
        else:
            lib_cmd = "cat core.txt > $(OUTS)"

        lib_srcs = '["core.txt", "extra.txt"]' if self.extra_val is not None else '["core.txt"]'
        files["lib/BUILD"] = (
            "genrule(\n"
            '    name = "core",\n'
            f"    srcs = {lib_srcs},\n"
            '    outs = ["core.out"],\n'
            f'    cmd = "{lib_cmd}",\n'
            "    deterministic = True,\n"
            ")\n"
        ).encode("utf-8")
        files["lib/core.txt"] = f"core={self.core_val}\n".encode("utf-8")
        if self.extra_val is not None:
            files["lib/extra.txt"] = f"extra={self.extra_val}\n".encode("utf-8")

        files["assets/BUILD"] = (
            "genrule(\n"
            '    name = "tree",\n'
            '    srcs = ["asset.txt"],\n'
            '    out_dirs = ["dist"],\n'
            '    cmd = "mkdir -p dist/sub && cp $(SRCS) dist/sub/a.txt && '
            'printf \'tree-const=v1\\n\' > dist/b.txt",\n'
            "    deterministic = True,\n"
            ")\n"
        ).encode("utf-8")
        files["assets/asset.txt"] = f"asset={self.asset_val}\n".encode("utf-8")

        files["app/BUILD"] = (
            "genrule(\n"
            '    name = "bundle",\n'
            '    srcs = ["app.txt"],\n'
            '    deps = ["//lib:core", "//assets:tree"],\n'
            '    outs = ["bundle.out"],\n'
            '    cmd = "cat app.txt core.out dist/sub/a.txt dist/b.txt > $(OUTS)",\n'
            "    deterministic = True,\n"
            ")\n"
            "tar_pkg(\n"
            '    name = "pkg",\n'
            '    srcs = ["README.txt"],\n'
            '    deps = ["//app:bundle"],\n'
            '    out = "pkg.tar",\n'
            '    compression = "none",\n'
            ")\n"
            "command_test(\n"
            '    name = "check",\n'
            '    deps = ["//app:bundle"],\n'
            '    cmd = "! grep -q FAIL_TOKEN $(SRCS)",\n'
            "    deterministic = True,\n"
            ")\n"
            "genrule(\n"
            '    name = "flaky",\n'
            '    srcs = ["flaky_in.txt"],\n'
            '    outs = ["flaky.out"],\n'
            '    cmd = "cat $(SRCS) > $(OUTS); dd if=/dev/urandom bs=16 count=1 2>/dev/null | od -An -tx1 >> $(OUTS)",\n'
            "    deterministic = True,\n"
            ")\n"
            "genrule(\n"
            '    name = "slow",\n'
            '    srcs = ["app.txt"],\n'
            '    outs = ["slow.out"],\n'
            '    cmd = "touch slow.ready && sleep 5 && cat $(SRCS) > $(OUTS)",\n'
            "    deterministic = True,\n"
            ")\n"
        ).encode("utf-8")
        files["app/app.txt"] = f"app={self.app_val}\n".encode("utf-8")
        files["app/README.txt"] = f"readme={self.readme_val}\n".encode("utf-8")
        files["app/flaky_in.txt"] = f"flaky-in={self.flaky_in}\n".encode("utf-8")
        return files

    def expected_core_bytes(self) -> bytes:
        base = f"core={self.core_val}\n".encode("utf-8")
        if self.extra_val is not None:
            return base + f"extra={self.extra_val}\n".encode("utf-8")
        return base

    def expected_bundle_bytes(self) -> bytes:
        return (
            f"app={self.app_val}\n".encode("utf-8")
            + self.expected_core_bytes()
            + f"asset={self.asset_val}\n".encode("utf-8")
            + TREE_CONST_BYTES
        )

    def expected_core_digest(self) -> str:
        return hashlib.sha256(self.expected_core_bytes()).hexdigest()

    def expected_bundle_digest(self) -> str:
        return hashlib.sha256(self.expected_bundle_bytes()).hexdigest()

    def expected_tree_const_digest(self) -> str:
        return hashlib.sha256(TREE_CONST_BYTES).hexdigest()

    def expected_source_core_digest(self) -> str:
        return hashlib.sha256(f"core={self.core_val}\n".encode("utf-8")).hexdigest()


@dataclass(frozen=True)
class PlannedStep:
    """One deterministic operation in a differential trace."""

    index: int
    op_kind: str
    state: WorkspaceState
    params: dict[str, Any] = field(default_factory=dict)

    def to_dict(self) -> dict[str, Any]:
        return {
            "index": self.index,
            "op_kind": self.op_kind,
            "state": asdict(self.state),
            "params": self.params,
        }

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> PlannedStep:
        state_d = dict(data["state"])
        state_d["mtimes"] = {str(k): int(v) for k, v in state_d.get("mtimes", {}).items()}
        return cls(
            index=int(data["index"]),
            op_kind=str(data["op_kind"]),
            state=WorkspaceState(**state_d),
            params=dict(data.get("params", {})),
        )


def _fmt4(n: int) -> str:
    return f"{n % 10000:04d}"


def plan_sequence(
    seed: int,
    steps: int,
    *,
    ensure_ci_coverage: bool = False,
    allowed_ops: set[str] | None = None,
) -> list[PlannedStep]:
    """Generate a reproducible sequence of edits and fault injections from `seed`."""
    if steps < 1:
        raise ValueError(f"steps must be >= 1, got {steps}")

    rng = SplitMix64(seed)
    counter = 1

    def next_tok() -> str:
        nonlocal counter
        counter += 1
        return _fmt4(counter + (rng.next_range(8000)))

    state = WorkspaceState(
        core_val="0001",
        extra_val="e001",
        asset_val="a001",
        app_val="p001",
        readme_val="r001",
        flaky_in="f001",
        build_broken=False,
        mtimes={"lib/core.txt": BASELINE_MTIME},
    )
    healthy_history: list[WorkspaceState] = [state]
    plan: list[PlannedStep] = [PlannedStep(index=0, op_kind="initial", state=state)]

    weighted = tuple(
        (name, w)
        for name, w in DEFAULT_OP_WEIGHTS
        if allowed_ops is None or name in allowed_ops
    )
    if not weighted:
        raise ValueError("allowed_ops excluded every operation")

    forced_queue: list[str] = []
    if ensure_ci_coverage:
        forced_queue = [
            op for op in CI_REQUIRED_OPS if allowed_ops is None or op in allowed_ops
        ]

    for idx in range(1, steps):
        if forced_queue:
            op = forced_queue.pop(0)
        else:
            op = rng.weighted_choice(weighted)

        # If previous step left build broken, recover to a valid state before
        # fault-injection operations that assume a populated valid cache.
        if state.build_broken and op not in ("revert_history", "edit_same_len_backdated"):
            prev = healthy_history[-1]
            state = WorkspaceState(
                core_val=prev.core_val,
                extra_val=prev.extra_val,
                asset_val=prev.asset_val,
                app_val=prev.app_val,
                readme_val=prev.readme_val,
                flaky_in=prev.flaky_in,
                build_broken=False,
                mtimes={},
            )

        params: dict[str, Any] = {}

        if op == "edit_same_len_backdated":
            new_core = next_tok()
            state = WorkspaceState(
                core_val=new_core,
                extra_val=state.extra_val,
                asset_val=state.asset_val,
                app_val=state.app_val,
                readme_val=state.readme_val,
                flaky_in=state.flaky_in,
                build_broken=False,
                mtimes={"lib/core.txt": BACKDATED_MTIME},
            )
            healthy_history.append(state)

        elif op == "mtime_only_touch":
            state = WorkspaceState(
                core_val=state.core_val,
                extra_val=state.extra_val,
                asset_val=state.asset_val,
                app_val=state.app_val,
                readme_val=state.readme_val,
                flaky_in=state.flaky_in,
                build_broken=False,
                mtimes={"lib/core.txt": TOUCHED_MTIME + idx},
            )

        elif op == "edit_tree_asset":
            state = WorkspaceState(
                core_val=state.core_val,
                extra_val=state.extra_val,
                asset_val=f"a{next_tok()}",
                app_val=state.app_val,
                readme_val=state.readme_val,
                flaky_in=state.flaky_in,
                build_broken=False,
                mtimes={"assets/asset.txt": BACKDATED_MTIME},
            )
            healthy_history.append(state)

        elif op == "edit_app_only":
            state = WorkspaceState(
                core_val=state.core_val,
                extra_val=state.extra_val,
                asset_val=state.asset_val,
                app_val=f"p{next_tok()}",
                readme_val=state.readme_val,
                flaky_in=state.flaky_in,
                build_broken=False,
                mtimes={"app/app.txt": BACKDATED_MTIME},
            )
            healthy_history.append(state)

        elif op == "toggle_extra_file":
            new_extra = None if state.extra_val is not None else f"e{next_tok()}"
            state = WorkspaceState(
                core_val=state.core_val,
                extra_val=new_extra,
                asset_val=state.asset_val,
                app_val=state.app_val,
                readme_val=state.readme_val,
                flaky_in=state.flaky_in,
                build_broken=False,
                mtimes={},
            )
            healthy_history.append(state)

        elif op == "breaking_test_edit":
            state = WorkspaceState(
                core_val="FAIL_TOKEN",
                extra_val=state.extra_val,
                asset_val=state.asset_val,
                app_val=state.app_val,
                readme_val=state.readme_val,
                flaky_in=state.flaky_in,
                build_broken=False,
                mtimes={"lib/core.txt": BACKDATED_MTIME},
            )
            params["expect_test_fail"] = True

        elif op == "broken_build_edit":
            state = WorkspaceState(
                core_val=state.core_val,
                extra_val=state.extra_val,
                asset_val=state.asset_val,
                app_val=state.app_val,
                readme_val=state.readme_val,
                flaky_in=state.flaky_in,
                build_broken=True,
                mtimes={},
            )
            params["expect_build_fail"] = True

        elif op == "revert_history":
            target = rng.choice(healthy_history)
            state = WorkspaceState(
                core_val=target.core_val,
                extra_val=target.extra_val,
                asset_val=target.asset_val,
                app_val=target.app_val,
                readme_val=target.readme_val,
                flaky_in=target.flaky_in,
                build_broken=False,
                mtimes={"lib/core.txt": BASELINE_MTIME + idx * 10},
            )

        elif op == "corrupt_leaf_blob":
            params["corruption_mode"] = rng.choice(["overwrite", "flip_byte", "truncate"])
            state = WorkspaceState(
                core_val=state.core_val,
                extra_val=state.extra_val,
                asset_val=state.asset_val,
                app_val=state.app_val,
                readme_val=state.readme_val,
                flaky_in=state.flaky_in,
                build_broken=False,
                mtimes={},
            )

        elif op == "corrupt_upstream_blob_downstream_miss":
            # Corrupt //lib:core's cached output blob, then edit app/app.txt so
            # //app:bundle misses and must verify //lib:core before consuming it.
            params["target_core_digest"] = state.expected_core_digest()
            state = WorkspaceState(
                core_val=state.core_val,
                extra_val=state.extra_val,
                asset_val=state.asset_val,
                app_val=f"p{next_tok()}",
                readme_val=state.readme_val,
                flaky_in=state.flaky_in,
                build_broken=False,
                mtimes={},
            )
            healthy_history.append(state)

        elif op == "corrupt_tree_child_blob":
            # Corrupt the fixed child blob inside //assets:tree, then edit app/app.txt
            # so //app:bundle misses and reads //assets:tree.
            params["target_child_digest"] = state.expected_tree_const_digest()
            state = WorkspaceState(
                core_val=state.core_val,
                extra_val=state.extra_val,
                asset_val=state.asset_val,
                app_val=f"p{next_tok()}",
                readme_val=state.readme_val,
                flaky_in=state.flaky_in,
                build_broken=False,
                mtimes={},
            )
            healthy_history.append(state)

        elif op == "corrupt_tree_manifest_blob":
            params["target_manifest_kind"] = "tree"
            state = WorkspaceState(
                core_val=state.core_val,
                extra_val=state.extra_val,
                asset_val=state.asset_val,
                app_val=f"p{next_tok()}",
                readme_val=state.readme_val,
                flaky_in=state.flaky_in,
                build_broken=False,
                mtimes={},
            )
            healthy_history.append(state)

        elif op == "corrupt_source_blob_warm_digest_cache":
            params["target_source_digest"] = state.expected_source_core_digest()
            state = WorkspaceState(
                core_val=state.core_val,
                extra_val=state.extra_val,
                asset_val=state.asset_val,
                app_val=state.app_val,
                readme_val=state.readme_val,
                flaky_in=state.flaky_in,
                build_broken=False,
                mtimes={},
            )

        elif op == "delete_cas_blob":
            params["target_which"] = rng.choice(["bundle", "core", "tree_child"])
            state = WorkspaceState(
                core_val=state.core_val,
                extra_val=state.extra_val,
                asset_val=state.asset_val,
                app_val=state.app_val,
                readme_val=state.readme_val,
                flaky_in=state.flaky_in,
                build_broken=False,
                mtimes={},
            )

        elif op == "corrupt_action_entry":
            params["entry_corruption"] = rng.choice(["non_utf8", "empty", "partial"])
            state = WorkspaceState(
                core_val=state.core_val,
                extra_val=state.extra_val,
                asset_val=state.asset_val,
                app_val=state.app_val,
                readme_val=state.readme_val,
                flaky_in=state.flaky_in,
                build_broken=False,
                mtimes={},
            )

        elif op == "corrupt_digest_cache_and_debris":
            params["debris_nonce"] = rng.next_range(100_000)
            state = WorkspaceState(
                core_val=state.core_val,
                extra_val=state.extra_val,
                asset_val=state.asset_val,
                app_val=state.app_val,
                readme_val=state.readme_val,
                flaky_in=state.flaky_in,
                build_broken=False,
                mtimes={},
            )

        elif op == "crash_inject_recover":
            params["crash_label"] = rng.choice(["blob-put", "action-insert"])
            state = WorkspaceState(
                core_val=next_tok(),
                extra_val=state.extra_val,
                asset_val=state.asset_val,
                app_val=state.app_val,
                readme_val=state.readme_val,
                flaky_in=state.flaky_in,
                build_broken=False,
                mtimes={},
            )
            healthy_history.append(state)

        elif op == "sigkill_midflight_recover":
            state = WorkspaceState(
                core_val=state.core_val,
                extra_val=state.extra_val,
                asset_val=state.asset_val,
                app_val=f"p{next_tok()}",
                readme_val=state.readme_val,
                flaky_in=state.flaky_in,
                build_broken=False,
                mtimes={},
            )
            healthy_history.append(state)

        elif op == "concurrent_shared_wave":
            params["workers"] = 2 + rng.next_range(3)  # 2..4 concurrent builds
            state = WorkspaceState(
                core_val=next_tok(),
                extra_val=state.extra_val,
                asset_val=state.asset_val,
                app_val=f"p{next_tok()}",
                readme_val=state.readme_val,
                flaky_in=state.flaky_in,
                build_broken=False,
                mtimes={},
            )
            healthy_history.append(state)

        elif op == "misdeclared_determinism_check":
            params["challenge_mode"] = rng.choice(["recheck", "sample100_family"])
            state = WorkspaceState(
                core_val=state.core_val,
                extra_val=state.extra_val,
                asset_val=state.asset_val,
                app_val=state.app_val,
                readme_val=state.readme_val,
                flaky_in=f"f{next_tok()}",
                build_broken=False,
                mtimes={},
            )

        elif op == "gc_sweep":
            params["dry_run"] = False
            state = WorkspaceState(
                core_val=state.core_val,
                extra_val=state.extra_val,
                asset_val=state.asset_val,
                app_val=state.app_val,
                readme_val=state.readme_val,
                flaky_in=state.flaky_in,
                build_broken=False,
                mtimes={},
            )

        else:
            raise ValueError(f"unknown op kind: {op}")

        plan.append(PlannedStep(index=idx, op_kind=op, state=state, params=params))

    return plan


@dataclass
class ReproBundle:
    """Self-contained JSON-serializable failure reproducer."""

    schema_version: int
    seed: int
    steps_planned: int
    failed_step: int
    op_kind: str
    regime: str
    failure_kind: str
    message: str
    replay_command: str
    steps: list[dict[str, Any]]
    expected: dict[str, Any]
    actual: dict[str, Any]
    ensure_ci_coverage: bool = False
    enable_remote: bool = False

    def write(self, path: Path) -> None:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(asdict(self), indent=2, sort_keys=True) + "\n", encoding="utf-8")

    @classmethod
    def load(cls, path: Path) -> ReproBundle:
        data = json.loads(path.read_text(encoding="utf-8"))
        return cls(**data)
