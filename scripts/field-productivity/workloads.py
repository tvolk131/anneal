"""Realistic multi-agent polyglot development workload definitions and workspace mutators."""

from __future__ import annotations

import shutil
from dataclasses import dataclass
from pathlib import Path
from typing import Literal

EditKind = Literal[
    "baseline",
    "rust_server_early_cutoff",
    "web_only",
    "config_and_tests",
    "contract_schema",
    "fail_config_drift",
    "fail_rust_compile",
]


@dataclass(frozen=True)
class AgentTaskSpec:
    """Concrete workspace edit and end-to-end oracle expectation for one agent in one phase."""

    phase: str
    agent_id: int
    edit_kind: EditKind
    should_pass: bool
    api_version: int = 1
    schema_version: int = 1
    audit_log: bool = True
    server_banner_tag: str | None = None
    web_tag: str | None = None
    expected_failure_markers: tuple[str, ...] = ()
    forbidden_sibling_markers: tuple[str, ...] = ()
    expect_zero_exec_private: bool = False
    expect_zero_exec_shared: bool = False
    expect_cross_workspace_reuse_shared: bool = False
    expect_web_early_cutoff: bool = False
    reuse_source_agent: int | None = None


def copy_polyglot_workspace(example_dir: Path, dst: Path) -> None:
    """Create a clean copy of examples/polyglot without build caches or generated files."""
    shutil.copytree(
        example_dir,
        dst,
        ignore=shutil.ignore_patterns(
            ".anneal",
            "target",
            "node_modules",
            "dist",
            "generated",
            ".pnpm-store",
        ),
    )


def _write_if_changed(path: Path, content: str) -> bool:
    if path.exists() and path.read_text(encoding="utf-8") == content:
        return False
    path.write_text(content, encoding="utf-8")
    return True


def snapshot_baseline_sources(example_dir: Path) -> dict[str, str]:
    """Read the mutable source files from the clean examples/polyglot template."""
    rel_paths = [
        "config/app.ncl",
        "api/crates/core/src/lib.rs",
        "api/crates/server/src/main.rs",
        "api/crates/server/tests/cli_smoke.rs",
        "web/packages/app/src/build.ts",
        "web/packages/app/src/app.test.ts",
    ]
    return {
        rel: (example_dir / rel).read_text(encoding="utf-8")
        for rel in rel_paths
    }


def render_sources_for_task(
    baseline: dict[str, str],
    spec: AgentTaskSpec,
) -> dict[str, str]:
    """Render deterministic file contents for a task specification from clean baseline."""
    files = dict(baseline)

    # 1. config/app.ncl
    app_ncl = baseline["config/app.ncl"]
    app_ncl = app_ncl.replace("api_version = 1,", f"api_version = {spec.api_version},")
    if not spec.audit_log:
        app_ncl = app_ncl.replace("audit_log = true,", "audit_log = false,")
    files["config/app.ncl"] = app_ncl

    # 2. api/crates/core/src/lib.rs
    core_lib = baseline["api/crates/core/src/lib.rs"]
    if spec.schema_version != 1:
        core_lib = core_lib.replace(
            "pub const API_SCHEMA_VERSION: u32 = 1;",
            f"pub const API_SCHEMA_VERSION: u32 = {spec.schema_version};",
        )
        core_lib = core_lib.replace(
            'assert!(ts.contains("export const API_SCHEMA_VERSION = 1;"));',
            f'assert!(ts.contains("export const API_SCHEMA_VERSION = {spec.schema_version};"));',
        )
    if spec.edit_kind != "fail_config_drift" and spec.api_version != 1:
        core_lib = core_lib.replace(
            "assert_eq!(config_api_version(), 1);",
            f"assert_eq!(config_api_version(), {spec.api_version});",
        )
    if spec.edit_kind == "fail_rust_compile":
        marker = f"undefined_agent_symbol_{spec.agent_id}"
        core_lib = core_lib.replace(
            "pub const API_SCHEMA_VERSION: u32 = 1;",
            f"pub const API_SCHEMA_VERSION: u32 = {marker};",
        )
    files["api/crates/core/src/lib.rs"] = core_lib

    # 3. api/crates/server/src/main.rs
    server_main = baseline["api/crates/server/src/main.rs"]
    if spec.server_banner_tag:
        server_main = server_main.replace(
            '"{} v{} ready (pass --health for JSON payload)"',
            f'"{{}} v{{}} ready [{spec.server_banner_tag}] (pass --health for JSON payload)"',
        )
    files["api/crates/server/src/main.rs"] = server_main

    # 4. api/crates/server/tests/cli_smoke.rs
    cli_smoke = baseline["api/crates/server/tests/cli_smoke.rs"]
    if spec.schema_version != 1:
        cli_smoke = cli_smoke.replace(
            'assert!(stdout.contains("\\"schema_version\\":1"), "stdout: {stdout}");',
            f'assert!(stdout.contains("\\"schema_version\\":{spec.schema_version}"), "stdout: {{stdout}}");',
        )
    files["api/crates/server/tests/cli_smoke.rs"] = cli_smoke

    # 5. web/packages/app/src/build.ts
    web_build = baseline["web/packages/app/src/build.ts"]
    if spec.web_tag:
        web_build = web_build.replace(
            "      catalog,\n",
            f'      catalog,\n      webTag: "{spec.web_tag}",\n',
        )
        web_build = web_build.replace(
            "</body></html>\\n`,",
            f"<!-- {spec.web_tag} --></body></html>\\n`,",
        )
    files["web/packages/app/src/build.ts"] = web_build

    # 6. web/packages/app/src/app.test.ts
    web_test = baseline["web/packages/app/src/app.test.ts"]
    if spec.edit_kind != "fail_config_drift":
        if spec.api_version != 1:
            web_test = web_test.replace(
                "assert.equal(cfg.api_version, 1);",
                f"assert.equal(cfg.api_version, {spec.api_version});",
            )
            web_test = web_test.replace(
                "    api_version: 1,",
                f"    api_version: {spec.api_version},",
            )
        if not spec.audit_log:
            web_test = web_test.replace(
                "  assert.equal(items[1].enabled, true);",
                "  assert.equal(items[1].enabled, false);",
            )
    if spec.web_tag:
        web_test += (
            f'\ntest("records web build marker {spec.web_tag}", () => {{\n'
            f'  assert.equal("{spec.web_tag}".startsWith("web-"), true);\n'
            f"}});\n"
        )
    files["web/packages/app/src/app.test.ts"] = web_test

    return files


def apply_task_to_workspace(
    ws_dir: Path,
    baseline: dict[str, str],
    spec: AgentTaskSpec,
) -> list[str]:
    """Write only changed files for `spec` into `ws_dir`; returns list of modified relpaths."""
    rendered = render_sources_for_task(baseline, spec)
    changed: list[str] = []
    for rel, content in rendered.items():
        if _write_if_changed(ws_dir / rel, content):
            changed.append(rel)
    return changed


def build_polyglot_dev_plan(workers: int) -> list[tuple[str, list[AgentTaskSpec]]]:
    """Build the 7-phase realistic multi-agent parallel development schedule."""
    if workers < 2:
        raise ValueError("workers must be >= 2")

    # Phase 1: Simultaneous cold onboarding on baseline v1
    p1 = [
        AgentTaskSpec(
            phase="cold_onboard",
            agent_id=i,
            edit_kind="baseline",
            should_pass=True,
        )
        for i in range(workers)
    ]

    # Phase 2: Unchanged pre-PR re-verification
    p2 = [
        AgentTaskSpec(
            phase="noop_reverify",
            agent_id=i,
            edit_kind="baseline",
            should_pass=True,
            expect_zero_exec_private=True,
            expect_zero_exec_shared=True,
        )
        for i in range(workers)
    ]

    # Phase 3: Simultaneous heterogeneous feature edits across all monorepo layers
    p3: list[AgentTaskSpec] = []
    for i in range(workers):
        bucket = i % 4
        if bucket == 0:
            p3.append(
                AgentTaskSpec(
                    phase="mixed_edits",
                    agent_id=i,
                    edit_kind="rust_server_early_cutoff",
                    should_pass=True,
                    server_banner_tag=f"server-tag-a{i}",
                    expect_web_early_cutoff=True,
                )
            )
        elif bucket == 1:
            p3.append(
                AgentTaskSpec(
                    phase="mixed_edits",
                    agent_id=i,
                    edit_kind="web_only",
                    should_pass=True,
                    web_tag=f"web-tag-a{i}",
                )
            )
        elif bucket == 2:
            p3.append(
                AgentTaskSpec(
                    phase="mixed_edits",
                    agent_id=i,
                    edit_kind="config_and_tests",
                    should_pass=True,
                    api_version=100 + i,
                    audit_log=False,
                )
            )
        else:
            p3.append(
                AgentTaskSpec(
                    phase="mixed_edits",
                    agent_id=i,
                    edit_kind="contract_schema",
                    should_pass=True,
                    schema_version=200 + i,
                )
            )

    # Phase 4: Cross-agent reuse (PR review / rebase / handoff):
    # Agent i adopts peer (i + 1) % workers' exact Phase 3 workspace state.
    p4: list[AgentTaskSpec] = []
    for i in range(workers):
        peer = p3[(i + 1) % workers]
        p4.append(
            AgentTaskSpec(
                phase="peer_reuse_handoff",
                agent_id=i,
                edit_kind=peer.edit_kind,
                should_pass=True,
                api_version=peer.api_version,
                schema_version=peer.schema_version,
                audit_log=peer.audit_log,
                server_banner_tag=peer.server_banner_tag,
                web_tag=peer.web_tag,
                expect_zero_exec_private=False,
                expect_zero_exec_shared=False,
                expect_cross_workspace_reuse_shared=True,
                reuse_source_agent=peer.agent_id,
            )
        )

    # Phase 5: Simultaneous mixed passing & failing edits
    # Odd agents inject unique defects; even agents make fresh valid edits.
    fail_markers_by_agent: dict[int, str] = {}
    for i in range(workers):
        if i % 2 == 1:
            if i % 4 == 1:
                fail_markers_by_agent[i] = str(500 + i)
            else:
                fail_markers_by_agent[i] = f"undefined_agent_symbol_{i}"

    p5: list[AgentTaskSpec] = []
    for i in range(workers):
        if i % 2 == 0:
            # Even agents stay valid with a fresh unique edit
            p5.append(
                AgentTaskSpec(
                    phase="failure_injection",
                    agent_id=i,
                    edit_kind="config_and_tests",
                    should_pass=True,
                    api_version=300 + i,
                    audit_log=True,
                )
            )
        else:
            siblings = tuple(
                m for other_id, m in fail_markers_by_agent.items() if other_id != i
            )
            if i % 4 == 1:
                p5.append(
                    AgentTaskSpec(
                        phase="failure_injection",
                        agent_id=i,
                        edit_kind="fail_config_drift",
                        should_pass=False,
                        api_version=500 + i,
                        expected_failure_markers=(str(500 + i),),
                        forbidden_sibling_markers=siblings,
                    )
                )
            else:
                p5.append(
                    AgentTaskSpec(
                        phase="failure_injection",
                        agent_id=i,
                        edit_kind="fail_rust_compile",
                        should_pass=False,
                        expected_failure_markers=(f"undefined_agent_symbol_{i}",),
                        forbidden_sibling_markers=siblings,
                    )
                )

    # Phase 6: Fix & recover (odd agents fix forward OR adopt valid peer state; even agents do a web tweak)
    p6: list[AgentTaskSpec] = []
    for i in range(workers):
        if i % 2 == 0:
            p6.append(
                AgentTaskSpec(
                    phase="fix_and_recover",
                    agent_id=i,
                    edit_kind="web_only",
                    should_pass=True,
                    api_version=300 + i,
                    web_tag=f"web-fixphase-a{i}",
                )
            )
        elif i % 4 == 1:
            # Fix forward: keep api_version = 500 + i and update Rust + Web tests to match
            p6.append(
                AgentTaskSpec(
                    phase="fix_and_recover",
                    agent_id=i,
                    edit_kind="config_and_tests",
                    should_pass=True,
                    api_version=500 + i,
                    audit_log=True,
                )
            )
        else:
            # Fix by rebasing onto valid sibling (i - 1)'s Phase 5 state -> tests shared reuse on recovery
            peer = p5[i - 1]
            p6.append(
                AgentTaskSpec(
                    phase="fix_and_recover",
                    agent_id=i,
                    edit_kind=peer.edit_kind,
                    should_pass=True,
                    api_version=peer.api_version,
                    audit_log=peer.audit_log,
                    expect_zero_exec_shared=False,
                    expect_cross_workspace_reuse_shared=True,
                    reuse_source_agent=peer.agent_id,
                )
            )

    # Phase 7: Revert / switch back to baseline v1
    p7 = [
        AgentTaskSpec(
            phase="restore_baseline",
            agent_id=i,
            edit_kind="baseline",
            should_pass=True,
            expect_zero_exec_private=True,
            expect_zero_exec_shared=True,
        )
        for i in range(workers)
    ]

    return [
        ("cold_onboard", p1),
        ("noop_reverify", p2),
        ("mixed_edits", p3),
        ("peer_reuse_handoff", p4),
        ("failure_injection", p5),
        ("fix_and_recover", p6),
        ("restore_baseline", p7),
    ]
