"""Independent end-to-end correctness oracles for the polyglot development benchmark."""

from __future__ import annotations

import hashlib
import json
import subprocess
import tarfile
import tempfile
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from workloads import AgentTaskSpec


@dataclass(frozen=True)
class OracleVerdict:
    ok: bool
    archive_sha256: str | None
    errors: tuple[str, ...]
    contamination_detected: bool = False


def verify_release_bundle(archive: Path, spec: AgentTaskSpec) -> OracleVerdict:
    """Independently unpack and verify a produced polyglot release tarball against `spec`."""
    errors: list[str] = []
    if not archive.is_file():
        return OracleVerdict(
            ok=False,
            archive_sha256=None,
            errors=(f"missing release archive: {archive}",),
        )

    archive_bytes = archive.read_bytes()
    digest = hashlib.sha256(archive_bytes).hexdigest()

    try:
        with tarfile.open(archive, "r:gz") as tar:
            names = tar.getnames()
            for leaked in (".rlib", "ts-export"):
                if any(leaked in name for name in names):
                    errors.append(f"unexpected artifact `{leaked}` leaked into release bundle")

            def read_member(rel: str) -> bytes | None:
                full = f"polyglot-release/{rel}"
                try:
                    f = tar.extractfile(full)
                except KeyError:
                    errors.append(f"missing tar member {full}")
                    return None
                if f is None:
                    errors.append(f"tar member {full} is not a regular file")
                    return None
                return f.read()

            app_json_raw = read_member("etc/app.json")
            manifest_raw = read_member("share/web/manifest.json")
            html_raw = read_member("share/web/index.html")
            ts_raw = read_member("types/api-types.ts")
            server_raw = read_member("bin/api-server")

            if any(x is None for x in (app_json_raw, manifest_raw, html_raw, ts_raw, server_raw)):
                return OracleVerdict(ok=False, archive_sha256=digest, errors=tuple(errors))

            app_cfg = json.loads(app_json_raw.decode("utf-8"))
            manifest = json.loads(manifest_raw.decode("utf-8"))
            html = html_raw.decode("utf-8")
            ts_text = ts_raw.decode("utf-8")

            # Verify Nickel-evaluated config
            if app_cfg.get("service_name") != "anneal-polyglot-demo":
                errors.append(f"unexpected service_name in app.json: {app_cfg}")
            if app_cfg.get("api_version") != spec.api_version:
                errors.append(
                    f"app.json api_version={app_cfg.get('api_version')} != expected {spec.api_version}"
                )
            if app_cfg.get("features", {}).get("audit_log") != spec.audit_log:
                errors.append(
                    f"app.json audit_log={app_cfg.get('features', {}).get('audit_log')} != expected {spec.audit_log}"
                )

            # Verify generated TypeScript contract
            for needle in (
                "export interface HealthResponse",
                "export interface AppConfig",
                "export interface CatalogItem",
                f"export const API_SCHEMA_VERSION = {spec.schema_version};",
            ):
                if needle not in ts_text:
                    errors.append(f"api-types.ts missing `{needle}`")

            # Verify web build outputs
            if f"(v{spec.api_version})" not in html:
                errors.append(f"index.html missing `(v{spec.api_version})`")
            if spec.web_tag:
                if f"<!-- {spec.web_tag} -->" not in html:
                    errors.append(f"index.html missing web marker `{spec.web_tag}`")
                if manifest.get("webTag") != spec.web_tag:
                    errors.append(
                        f"manifest.json webTag={manifest.get('webTag')} != expected {spec.web_tag}"
                    )
            else:
                if "webTag" in manifest:
                    errors.append(f"unexpected webTag in manifest.json: {manifest.get('webTag')}")

            if manifest.get("schemaVersion") != spec.schema_version:
                errors.append(
                    f"manifest.json schemaVersion={manifest.get('schemaVersion')} != {spec.schema_version}"
                )

            catalog = manifest.get("catalog", [])
            audit_items = [item for item in catalog if item.get("id") == "audit"]
            if len(audit_items) != 1 or audit_items[0].get("enabled") != spec.audit_log:
                errors.append(f"manifest.json audit catalog mismatch: {catalog}")

            # Execute the compiled Rust binary in an isolated temp file
            with tempfile.TemporaryDirectory(prefix="anneal-oracle-bin-") as td:
                server_bin = Path(td) / "api-server"
                server_bin.write_bytes(server_raw)
                server_bin.chmod(0o700)

                health_proc = subprocess.run(
                    [str(server_bin), "--health"],
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                if health_proc.returncode != 0:
                    errors.append(f"api-server --health exited {health_proc.returncode}")
                else:
                    health = json.loads(health_proc.stdout)
                    expected_health = {
                        "status": "ok",
                        "service_name": "anneal-polyglot-demo",
                        "api_version": spec.api_version,
                        "schema_version": spec.schema_version,
                    }
                    if health != expected_health:
                        errors.append(f"health mismatch: got {health}, expected {expected_health}")
                    if manifest.get("health") != health:
                        errors.append(
                            f"web manifest health {manifest.get('health')} != runtime health {health}"
                        )

                banner_proc = subprocess.run(
                    [str(server_bin)],
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                if banner_proc.returncode != 0:
                    errors.append(f"api-server banner exited {banner_proc.returncode}")
                else:
                    banner = banner_proc.stdout
                    if spec.server_banner_tag:
                        if f"[{spec.server_banner_tag}]" not in banner:
                            errors.append(
                                f"api-server banner missing `[{spec.server_banner_tag}]`: {banner!r}"
                            )
                    else:
                        if "[server-tag-" in banner:
                            errors.append(f"unexpected server tag leaked into banner: {banner!r}")
    except Exception as exc:
        errors.append(f"oracle exception: {exc}")

    return OracleVerdict(
        ok=len(errors) == 0,
        archive_sha256=digest,
        errors=tuple(errors),
    )


def verify_expected_failure(
    exit_code: int,
    combined_output: str,
    spec: AgentTaskSpec,
) -> OracleVerdict:
    """Verify that a broken workspace failed cleanly with uncontaminated diagnostics."""
    errors: list[str] = []
    contamination = False

    if exit_code == 0:
        errors.append("expected non-zero exit code for broken workspace, got 0")

    for marker in spec.expected_failure_markers:
        if marker not in combined_output:
            errors.append(f"diagnostic output missing expected marker `{marker}`")

    for forbidden in spec.forbidden_sibling_markers:
        if forbidden in combined_output:
            contamination = True
            errors.append(f"cross-workspace contamination: saw sibling marker `{forbidden}`")

    return OracleVerdict(
        ok=len(errors) == 0,
        archive_sha256=None,
        errors=tuple(errors),
        contamination_detected=contamination,
    )


def verify_anneal_action_invariants(
    arm: str,
    spec: AgentTaskSpec,
    report: dict[str, Any],
) -> list[str]:
    """Check Anneal-specific cache reuse & early-cutoff invariants on a passing JSON report."""
    errors: list[str] = []
    summary = report.get("summary", {})
    executed = int(summary.get("executed", 0))
    skipped = int(summary.get("skipped", 0))
    remote_hits = int(summary.get("remote_hits", 0))

    if not report.get("ok"):
        errors.append(f"expected ok=true in report summary={summary}")
    if skipped != 0:
        errors.append(f"unexpected skipped={skipped} on passing build")
    if remote_hits != 0:
        errors.append(f"unexpected remote_hits={remote_hits} in offline run")

    is_shared = arm.startswith("shared")
    if is_shared and spec.expect_zero_exec_shared and executed != 0:
        errors.append(f"expected 0 executed actions in {arm} on {spec.phase}, got {executed}")
    if (not is_shared) and spec.expect_zero_exec_private and executed != 0:
        errors.append(f"expected 0 executed actions in {arm} on {spec.phase}, got {executed}")

    if is_shared and spec.expect_cross_workspace_reuse_shared:
        # In examples/polyglot, pnpm_workspace shards its node_modules state key
        # by workspace_root, so pnpm build/test re-run once per checkout while
        # all 14 other actions (Nickel, Rust build/tests, ts-export, tar_pkg,
        # oci_image, smoke) must hit the shared store across workspaces.
        allowed_workspace_sharded = {
            "pnpm_workspace build //web:web build",
            "pnpm_workspace test //web:web test",
        }
        unexpected_exec = [
            a.get("action")
            for a in report.get("actions", [])
            if a.get("cache") != "local" and a.get("action") not in allowed_workspace_sharded
        ]
        if unexpected_exec:
            errors.append(
                f"expected cross-workspace cache hits in {arm} on {spec.phase}, missed: {unexpected_exec}"
            )

    if spec.expect_web_early_cutoff:
        actions_by_name = {a.get("action"): a for a in report.get("actions", [])}
        for web_action in (
            "pnpm_workspace build //web:web build",
            "pnpm_workspace test //web:web test",
        ):
            rec = actions_by_name.get(web_action)
            if rec is None:
                errors.append(f"missing action `{web_action}` in report")
            elif rec.get("cache") != "local":
                errors.append(
                    f"expected early-cutoff local hit for `{web_action}`, got cache={rec.get('cache')}"
                )

    return errors
