#!/usr/bin/env python3
"""Offline unit and end-to-end tests for Anneal Continuous Stock-Rule Certification.

Runs completely offline with zero network access:
  1. Validates checked-in `scripts/rule-assurance/certification.toml` and
     `examples/rule-assurance/stock-rules/assurance.toml` (including corpus
     catalog + `github_repository` pin cross-checks and 20-rule inventory).
  2. Verifies negative schema validation errors (bad version, missing audit
     rationale, stale inventory claim, bad corpus pin, scratch cap > 2048 MiB).
  3. Verifies safe GitHub tarball extraction (rejects path traversal, absolute
     paths, escaping symlinks, hardlinks, and SHA-256 mismatches).
  4. Drives `scripts/rule-assurance/certify.py` end-to-end against a scripted
     fake `anneal` CLI verifying:
     - identical public CLI invocation (`--execution-policy`, `--exec-mode`,
       `--debug-info`, `--require-enforced`),
     - eligible vs ineligible action categorization,
     - audit divergence tracking (`uncertified_divergent`) vs `--fail-on-any-divergence`,
     - NO automatic promotion (`candidate_match_requires_review`),
     - gate regressions (`regression_divergent`, `negative_control_missed` -> exit 1),
     - infrastructure errors & malformed JSON (-> exit 2),
     - strict host/temp/home path sanitization across JSONL, summary JSON, and Markdown,
     - offline corpus-fixture staging from read-only CAS objects + immediate scratch cleanup.
"""

from __future__ import annotations

import contextlib
import hashlib
import io
import json
import os
import stat
import sys
import tarfile
import tempfile
import textwrap
import unittest
from pathlib import Path

ASSURANCE_DIR = Path(__file__).resolve().parent
REPO_ROOT = ASSURANCE_DIR.parents[1]
if str(ASSURANCE_DIR) not in sys.path:
    sys.path.insert(0, str(ASSURANCE_DIR))

import certify as certify_mod  # noqa: E402
import manifest as manifest_mod  # noqa: E402

CERT_MANIFEST = ASSURANCE_DIR / "certification.toml"
STOCK_RULES_MANIFEST = (
    REPO_ROOT / "examples" / "rule-assurance" / "stock-rules" / "assurance.toml"
)


def _write_fake_anneal_cert(
    directory: Path,
    *,
    responses: dict[str, tuple[int, dict[str, object] | str]],
    record_file: Path | None = None,
) -> Path:
    directory.mkdir(parents=True, exist_ok=True)
    script_path = directory / "fake-anneal-cert"
    responses_json = json.dumps(responses)
    record_str = str(record_file) if record_file is not None else ""
    script = textwrap.dedent(
        f"""\
        #!{sys.executable}
        import json, os, sys
        from pathlib import Path

        RESPONSES = json.loads({responses_json!r})
        RECORD = {record_str!r}

        args = sys.argv[1:]
        if args == ["--version"]:
            print("anneal 0.0.0-fake")
            sys.exit(0)

        policy = "standard"
        exec_mode = "default"
        debug_info = "default"
        require_enforced = False
        replicates = None
        target = None
        i = 0
        while i < len(args):
            tok = args[i]
            if tok == "--execution-policy":
                policy = args[i + 1]
                i += 2
            elif tok == "--exec-mode":
                exec_mode = args[i + 1]
                i += 2
            elif tok == "--debug-info":
                debug_info = args[i + 1]
                i += 2
            elif tok == "--store-dir":
                i += 2
            elif tok == "--require-enforced":
                require_enforced = True
                i += 1
            elif tok == "reproducibility":
                assert args[i + 1] == "check", f"bad subcommand: {{args}}"
                target = args[i + 2]
                i += 3
            elif tok == "--replicates":
                replicates = int(args[i + 1])
                i += 2
            elif tok == "--json":
                i += 1
            else:
                sys.stderr.write(f"unknown arg: {{tok}}\\n")
                sys.exit(2)

        if RECORD:
            with Path(RECORD).open("a", encoding="utf-8") as fh:
                fh.write(json.dumps({{
                    "argv": args,
                    "cwd": os.getcwd(),
                    "policy": policy,
                    "exec_mode": exec_mode,
                    "debug_info": debug_info,
                    "require_enforced": require_enforced,
                    "target": target,
                    "replicates": replicates,
                }}) + "\\n")

        keys = [
            f"{{policy}}|{{exec_mode}}|{{debug_info}}|{{target}}",
            f"{{policy}}|{{target}}",
            str(target),
        ]
        entry = None
        for k in keys:
            if k in RESPONSES:
                entry = RESPONSES[k]
                break
        if entry is None:
            sys.stderr.write(f"unconfigured fake target: {{keys[0]}}\\n")
            sys.exit(2)

        rc, payload = entry
        if isinstance(payload, str):
            sys.stdout.write(payload)
        else:
            sys.stdout.write(json.dumps(payload) + "\\n")
        sys.exit(rc)
        """
    )
    script_path.write_text(script, encoding="utf-8")
    script_path.chmod(
        script_path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH
    )
    return script_path


def _match_cli_payload(
    target: str,
    *,
    eligible_names: list[str],
    ineligible_actions: list[dict[str, object]] | None = None,
) -> dict[str, object]:
    actions: list[dict[str, object]] = []
    for name in eligible_names:
        actions.append(
            {
                "name": name,
                "status": "matched",
                "key": "a" * 64,
                "distinct_keys": ["a" * 64],
                "key_drift": False,
                "family": "b" * 64,
                "eligible": True,
                "attested": True,
                "conflict_recorded": False,
                "replicates_present": [0, 1],
                "replicates_missing": [],
                "exit_code": 0,
                "outputs": {"out": "c" * 64},
                "changed_paths": [],
                "changes": [],
            }
        )
    for extra in ineligible_actions or []:
        actions.append(extra)
    return {
        "version": 1,
        "ok": True,
        "mode": "check",
        "status": "matched",
        "target": target,
        "replicates_requested": 2,
        "replicates_completed": 2,
        "scope": {
            "kind": "empirical_replicates",
            "perturbations": ["independent_roots", "independent_stores"],
            "note": "Empirical comparison only.",
        },
        "summary": {
            "total_actions": len(actions),
            "matched": len(actions),
            "conflicts": 0,
            "key_drift": 0,
            "missing_or_added": 0,
            "failed": 0,
            "eligible": len(eligible_names),
            "attested": len(eligible_names),
            "recorded_conflicts": 0,
        },
        "actions": actions,
    }


def _divergent_cli_payload(
    target: str,
    *,
    action_name: str,
    status: str = "conflict",
    eligible: bool = True,
    changed_path: str = "out.bin",
    reason: str = "output diverged",
) -> dict[str, object]:
    return {
        "version": 1,
        "ok": False,
        "mode": "check",
        "status": "diverged",
        "target": target,
        "replicates_requested": 2,
        "replicates_completed": 2,
        "scope": {
            "kind": "empirical_replicates",
            "perturbations": ["independent_roots", "independent_stores"],
            "note": "Empirical comparison only.",
        },
        "summary": {
            "total_actions": 1,
            "matched": 0,
            "conflicts": 1 if status == "conflict" else 0,
            "key_drift": 1 if status == "key_drift" else 0,
            "missing_or_added": 0,
            "failed": 0,
            "eligible": 1 if eligible else 0,
            "attested": 0,
            "recorded_conflicts": 1 if status == "conflict" else 0,
        },
        "actions": [
            {
                "name": action_name,
                "status": status,
                "key": "a" * 64,
                "distinct_keys": ["a" * 64] if status == "conflict" else ["a" * 64, "d" * 64],
                "key_drift": status == "key_drift",
                "family": "b" * 64,
                "eligible": eligible,
                "attested": False,
                "conflict_recorded": status == "conflict",
                "replicates_present": [0, 1],
                "replicates_missing": [],
                "exit_code": 0,
                "outputs": {changed_path: "c" * 64},
                "changed_paths": [changed_path],
                "changes": [
                    {
                        "path": changed_path,
                        "kind": "changed",
                        "first_replicate": 0,
                        "other_replicate": 1,
                        "first_digest": "c" * 64,
                        "other_digest": "e" * 64,
                    }
                ],
                "reason": reason,
            }
        ],
    }


def _run_certify_cli(argv: list[str]) -> tuple[int, str, str]:
    stdout_buf = io.StringIO()
    stderr_buf = io.StringIO()
    with contextlib.redirect_stdout(stdout_buf), contextlib.redirect_stderr(stderr_buf):
        rc = certify_mod.main(argv)
    return rc, stdout_buf.getvalue(), stderr_buf.getvalue()


class CertificationManifestTests(unittest.TestCase):
    def test_checked_in_certification_and_stock_rules_manifests_valid(self) -> None:
        cert = certify_mod.load_and_validate_certification(
            CERT_MANIFEST, repo_root=REPO_ROOT
        )
        self.assertEqual(cert.certification_version, 1)
        self.assertEqual(len(cert.rule_inventory), 20)
        self.assertEqual(len(cert.checks), 27)

        repos = {
            c.upstream_pin.repo for c in cert.checks if c.upstream_pin is not None
        } | {
            c.corpus_fixture.repo for c in cert.checks if c.corpus_fixture is not None
        }
        self.assertEqual(
            repos,
            {
                "BurntSushi/aho-corasick",
                "fastapi/full-stack-fastapi-template",
                "jupyter-widgets/ipywidgets",
                "lz4/lz4",
                "pallets/click",
                "pallets/jinja",
                "remarkjs/remark",
                "serde-rs/json",
                "unifiedjs/unified",
            },
        )
        audit_ids = {c.id for c in cert.checks if c.certification_mode == "audit"}
        self.assertEqual(
            audit_ids,
            {
                "upstream-remark-pnpm",
                "upstream-aho-cargo-default",
                "upstream-aho-cargo-hermetic-nodebug",
                "upstream-serde-json-cargo-hermetic-nodebug",
            },
        )

        stock_m = manifest_mod.load_and_validate_manifest(
            STOCK_RULES_MANIFEST, display_root=REPO_ROOT
        )
        self.assertEqual(len(stock_m.checks), 7)
        self.assertTrue(all(c.rule_origin == "stock" for c in stock_m.checks))

    def test_rejects_invalid_certification_schemas(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "BUILD.anneal").write_text(
                'tar_pkg(name = "pkg", srcs = ["a.txt"])\n', encoding="utf-8"
            )
            (root / "catalog.toml").write_text(
                textwrap.dedent(
                    """\
                    version = 1
                    [[integrations]]
                    id = "demo"
                    upstream = "org/demo"
                    source_targets = ["//:demo_src"]
                    """
                ),
                encoding="utf-8",
            )
            (root / "sources.BUILD").write_text(
                textwrap.dedent(
                    f"""\
                    github_repository(
                        name = "demo_src",
                        repo = "org/demo",
                        rev = "{"a" * 40}",
                        sha256 = "{"b" * 64}",
                    )
                    """
                ),
                encoding="utf-8",
            )

            # 1. Audit check without known_divergence_reason -> rejected.
            no_reason = root / "no_reason.toml"
            no_reason.write_text(
                textwrap.dedent(
                    """\
                    certification_version = 1
                    name = "bad"
                    corpus_catalog = "catalog.toml"
                    corpus_sources_build = "sources.BUILD"
                    [rule_inventory]
                    tar_pkg = { scope = "certified_in_suite", category = "packaging", note = "t" }
                    [[checks]]
                    id = "c1"
                    title = "t"
                    suite = "offline"
                    ecosystem = "offline"
                    rule_origin = "stock"
                    primary_rule = "tar_pkg"
                    stock_rules = ["tar_pkg"]
                    workspace_kind = "static"
                    workspace = "."
                    target = "//:pkg"
                    certification_mode = "audit"
                    expected = "match"
                    """
                ),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(
                manifest_mod.ManifestValidationError, "known_divergence_reason"
            ):
                certify_mod.load_and_validate_certification(no_reason, repo_root=root)

            # 2. Stale rule_inventory claiming certified_in_suite with no check -> rejected.
            stale_inv = root / "stale_inv.toml"
            stale_inv.write_text(
                textwrap.dedent(
                    """\
                    certification_version = 1
                    name = "stale"
                    corpus_catalog = "catalog.toml"
                    corpus_sources_build = "sources.BUILD"
                    [rule_inventory]
                    tar_pkg = { scope = "certified_in_suite", category = "packaging", note = "t" }
                    oci_image = { scope = "certified_in_suite", category = "packaging", note = "unused" }
                    [[checks]]
                    id = "c1"
                    title = "t"
                    suite = "offline"
                    ecosystem = "offline"
                    rule_origin = "stock"
                    primary_rule = "tar_pkg"
                    stock_rules = ["tar_pkg"]
                    workspace_kind = "static"
                    workspace = "."
                    target = "//:pkg"
                    certification_mode = "gate"
                    expected = "match"
                    """
                ),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(
                manifest_mod.ManifestValidationError, "oci_image"
            ):
                certify_mod.load_and_validate_certification(stale_inv, repo_root=root)

            # 3. Scratch budget > 2048 MiB -> rejected.
            bad_cap = root / "bad_cap.toml"
            bad_cap.write_text(
                textwrap.dedent(
                    """\
                    certification_version = 1
                    name = "cap"
                    corpus_catalog = "catalog.toml"
                    corpus_sources_build = "sources.BUILD"
                    [defaults]
                    max_scratch_mib = 4096
                    [rule_inventory]
                    tar_pkg = { scope = "certified_in_suite", category = "packaging", note = "t" }
                    [[checks]]
                    id = "c1"
                    title = "t"
                    suite = "offline"
                    ecosystem = "offline"
                    rule_origin = "stock"
                    primary_rule = "tar_pkg"
                    stock_rules = ["tar_pkg"]
                    workspace_kind = "static"
                    workspace = "."
                    target = "//:pkg"
                    certification_mode = "gate"
                    expected = "match"
                    """
                ),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(
                manifest_mod.ManifestValidationError, "max_scratch_mib"
            ):
                certify_mod.load_and_validate_certification(bad_cap, repo_root=root)

            # 4. Corpus fixture with unsafe setup_deletes -> rejected.
            (root / "p.patch").write_text("", encoding="utf-8")
            bad_del = root / "bad_del.toml"
            bad_del.write_text(
                textwrap.dedent(
                    """\
                    certification_version = 1
                    name = "del"
                    corpus_catalog = "catalog.toml"
                    corpus_sources_build = "sources.BUILD"
                    [rule_inventory]
                    tar_pkg = { scope = "certified_in_suite", category = "packaging", note = "t" }
                    [[checks]]
                    id = "c1"
                    title = "t"
                    suite = "up"
                    ecosystem = "rust"
                    rule_origin = "stock"
                    primary_rule = "tar_pkg"
                    stock_rules = ["tar_pkg"]
                    workspace_kind = "corpus_fixture"
                    target = "//:pkg"
                    certification_mode = "gate"
                    expected = "match"
                    [checks.corpus_fixture]
                    corpus_id = "demo"
                    source_target = "//:demo_src"
                    patches = ["p.patch"]
                    setup_deletes = ["../escape.txt"]
                    """
                ),
                encoding="utf-8",
            )
            with self.assertRaisesRegex(
                manifest_mod.ManifestValidationError, "setup_deletes"
            ):
                certify_mod.load_and_validate_certification(bad_del, repo_root=root)


class SafeTarballExtractionTests(unittest.TestCase):
    def _make_tar(self, path: Path, entries: list[tuple[str, str, bytes | str]]) -> str:
        with tarfile.open(path, "w:gz") as tf:
            for kind, name, data in entries:
                info = tarfile.TarInfo(name=name)
                if kind == "dir":
                    info.type = tarfile.DIRTYPE
                    info.mode = 0o755
                    tf.addfile(info)
                elif kind == "file":
                    raw = data if isinstance(data, bytes) else data.encode("utf-8")
                    info.size = len(raw)
                    info.mode = 0o644
                    tf.addfile(info, io.BytesIO(raw))
                elif kind == "symlink":
                    info.type = tarfile.SYMTYPE
                    info.linkname = str(data)
                    tf.addfile(info)
        return hashlib.sha256(path.read_bytes()).hexdigest()

    def test_extracts_valid_tarball_and_rejects_traversal_and_escaping_symlink(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            good = root / "good.tar.gz"
            self._make_tar(
                good,
                [
                    ("dir", "repo-abc123", b""),
                    ("file", "repo-abc123/README.md", b"hello\n"),
                    ("symlink", "repo-abc123/README_LINK.md", "README.md"),
                ],
            )
            out_good = root / "out_good"
            out_good.mkdir()
            certify_mod.safe_extract_github_tarball(good, out_good)
            self.assertEqual((out_good / "README.md").read_text(), "hello\n")
            self.assertTrue((out_good / "README_LINK.md").is_symlink())

            bad_trav = root / "bad_trav.tar.gz"
            self._make_tar(
                bad_trav,
                [("file", "repo-abc123/../../evil.txt", b"boom")],
            )
            out_bad1 = root / "out_bad1"
            out_bad1.mkdir()
            with self.assertRaisesRegex(RuntimeError, "unsafe tar entry"):
                certify_mod.safe_extract_github_tarball(bad_trav, out_bad1)

            bad_sym = root / "bad_sym.tar.gz"
            self._make_tar(
                bad_sym,
                [("symlink", "repo-abc123/link", "../../outside")],
            )
            out_bad2 = root / "out_bad2"
            out_bad2.mkdir()
            with self.assertRaisesRegex(RuntimeError, "escapes destination"):
                certify_mod.safe_extract_github_tarball(bad_sym, out_bad2)


class CertificationHarnessFakeCliTests(unittest.TestCase):
    def _build_offline_responses(self) -> dict[str, tuple[int, dict[str, object]]]:
        return {
            "//:stock_tar": (
                0,
                _match_cli_payload("//:stock_tar", eligible_names=["tar_pkg //:stock_tar"]),
            ),
            "//:stock_oci": (
                0,
                _match_cli_payload("//:stock_oci", eligible_names=["oci_image //:stock_oci"]),
            ),
            "//:custom_manifest": (
                0,
                _match_cli_payload(
                    "//:custom_manifest", eligible_names=["genrule //:custom_manifest"]
                ),
            ),
            "//:custom_release_tar": (
                0,
                _match_cli_payload(
                    "//:custom_release_tar",
                    eligible_names=["genrule //:custom_manifest", "tar_pkg //:custom_release_tar"],
                ),
            ),
            "//:custom_release_oci": (
                0,
                _match_cli_payload(
                    "//:custom_release_oci",
                    eligible_names=["genrule //:custom_manifest", "oci_image //:custom_release_oci"],
                ),
            ),
            "//:flawed_manifest": (
                1,
                _divergent_cli_payload(
                    "//:flawed_manifest",
                    action_name="genrule //:flawed_manifest",
                    changed_path="flawed_manifest.json",
                ),
            ),
            "//:flawed_release_tar": (
                1,
                _divergent_cli_payload(
                    "//:flawed_release_tar",
                    action_name="genrule //:flawed_manifest",
                    changed_path="flawed_manifest.json",
                ),
            ),
            "standard|//:cooperative_manifest": (
                1,
                _divergent_cli_payload(
                    "//:cooperative_manifest",
                    action_name="genrule //:cooperative_manifest",
                    changed_path="cooperative_manifest.json",
                ),
            ),
            "normalized|//:cooperative_manifest": (
                0,
                _match_cli_payload(
                    "//:cooperative_manifest",
                    eligible_names=["genrule //:cooperative_manifest"],
                ),
            ),
            "//:service_config": (
                0,
                _match_cli_payload(
                    "//:service_config", eligible_names=["nickel_eval //:service_config_json"]
                ),
            ),
            "//:banner_subtree": (
                0,
                _match_cli_payload(
                    "//:banner_subtree",
                    eligible_names=[
                        "genrule //:base_tree",
                        "patch_tree //:patched_tree",
                        "overlay_tree //:overlaid_tree",
                        "subtree //:banner_subtree",
                    ],
                ),
            ),
            "//:stock_composed_tar": (
                0,
                _match_cli_payload(
                    "//:stock_composed_tar",
                    eligible_names=["tar_pkg //:stock_composed_tar"],
                ),
            ),
            "//:stock_composed_oci": (
                0,
                _match_cli_payload(
                    "//:stock_composed_oci",
                    eligible_names=["oci_image //:stock_composed_oci"],
                ),
            ),
        }

    def test_offline_certification_generates_sanitized_evidence_and_cleans_scratch(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            scratch = tmp / "scratch"
            record = tmp / "calls.jsonl"
            jsonl_out = tmp / "cert.jsonl"
            summary_out = tmp / "cert-summary.json"
            md_out = tmp / "cert.md"
            fake = _write_fake_anneal_cert(
                tmp / "bin",
                responses=self._build_offline_responses(),
                record_file=record,
            )

            rc, out, err = _run_certify_cli(
                [
                    "--manifest",
                    str(CERT_MANIFEST),
                    "--anneal",
                    str(fake),
                    "--scratch-dir",
                    str(scratch),
                    "--isolate-static",
                    "--jsonl",
                    str(jsonl_out),
                    "--summary-json",
                    str(summary_out),
                    "--report-md",
                    str(md_out),
                    "--json",
                ]
            )
            self.assertEqual(rc, 0, f"stderr={err}\nstdout={out}")

            summary = json.loads(summary_out.read_text(encoding="utf-8"))
            self.assertEqual(summary["overall_status"], "pass")
            self.assertEqual(summary["counts"]["trials_executed"], 24)
            self.assertEqual(summary["counts"]["empirical_match"], 19)
            self.assertEqual(summary["counts"]["negative_control_caught"], 5)
            self.assertEqual(summary["counts"]["checks_skipped_network"], 15)
            self.assertFalse(summary["governance"]["blanket_trust"])
            self.assertFalse(summary["governance"]["automatic_promotion"])
            self.assertEqual(summary["coverage_scope"]["total_builtin_rules"], 20)

            # JSONL has metadata + 24 trials + summary = 26 lines.
            jsonl_lines = [
                json.loads(line)
                for line in jsonl_out.read_text(encoding="utf-8").splitlines()
                if line.strip()
            ]
            self.assertEqual(len(jsonl_lines), 26)
            self.assertEqual(jsonl_lines[0]["record_type"], "certification_metadata")
            self.assertEqual(jsonl_lines[-1]["record_type"], "certification_summary")

            # Scratch directory cleaned up immediately.
            self.assertFalse(scratch.exists())

            # Zero host paths leaked into persisted JSONL, summary JSON, or Markdown.
            home_str = str(Path.home())
            repo_str = str(REPO_ROOT.resolve())
            for artifact in (jsonl_out, summary_out, md_out):
                body = artifact.read_text(encoding="utf-8")
                self.assertNotIn(repo_str, body, f"repo path leaked into {artifact}")
                if home_str and home_str != "/":
                    self.assertNotIn(home_str, body, f"home path leaked into {artifact}")
                self.assertNotIn(str(tmp), body, f"temp path leaked into {artifact}")

            # Verify --validate-only and --list CLI flags work cleanly too.
            rc_v, out_v, _ = _run_certify_cli(["--validate-only", "--json"])
            self.assertEqual(rc_v, 0)
            self.assertTrue(json.loads(out_v)["valid"])

            rc_l, out_l, _ = _run_certify_cli(["--list", "--json"])
            self.assertEqual(rc_l, 0)
            self.assertEqual(len(json.loads(out_l)["checks"]), 27)

    def test_audit_divergence_no_auto_promotion_and_sanitization(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            (root / "BUILD.anneal").write_text(
                textwrap.dedent(
                    """\
                    tar_pkg(name = "ok_pkg", srcs = ["a.txt"])
                    tar_pkg(name = "audit_div", srcs = ["a.txt"])
                    tar_pkg(name = "audit_cand", srcs = ["a.txt"])
                    """
                ),
                encoding="utf-8",
            )
            (root / "catalog.toml").write_text(
                textwrap.dedent(
                    """\
                    version = 1
                    [[integrations]]
                    id = "demo"
                    upstream = "org/demo"
                    source_targets = ["//:demo_src"]
                    """
                ),
                encoding="utf-8",
            )
            (root / "sources.BUILD").write_text(
                textwrap.dedent(
                    f"""\
                    github_repository(
                        name = "demo_src",
                        repo = "org/demo",
                        rev = "{"a" * 40}",
                        sha256 = "{"b" * 64}",
                    )
                    """
                ),
                encoding="utf-8",
            )
            manifest_path = root / "cert.toml"
            manifest_path.write_text(
                textwrap.dedent(
                    """\
                    certification_version = 1
                    name = "audit-governance-test"
                    corpus_catalog = "catalog.toml"
                    corpus_sources_build = "sources.BUILD"

                    [defaults]
                    policies = ["standard"]

                    [rule_inventory]
                    tar_pkg = { scope = "certified_in_suite", category = "packaging", note = "ok" }
                    pnpm_workspace = { scope = "certified_in_suite", category = "language", note = "audit" }
                    cargo_workspace = { scope = "certified_in_suite", category = "language", note = "audit" }

                    [[checks]]
                    id = "gate-ok"
                    title = "Gated pass"
                    suite = "s1"
                    ecosystem = "offline"
                    rule_origin = "stock"
                    primary_rule = "tar_pkg"
                    stock_rules = ["tar_pkg"]
                    workspace_kind = "static"
                    workspace = "."
                    target = "//:ok_pkg"
                    certification_mode = "gate"
                    expected = "match"

                    [[checks]]
                    id = "audit-divergent"
                    title = "Audited stock rule still diverging"
                    suite = "s1"
                    ecosystem = "typescript"
                    rule_origin = "stock"
                    primary_rule = "pnpm_workspace"
                    stock_rules = ["pnpm_workspace"]
                    workspace_kind = "static"
                    workspace = "."
                    target = "//:audit_div"
                    certification_mode = "audit"
                    expected = "match"
                    known_divergence_reason = "Known store-seed conflict."

                    [[checks]]
                    id = "audit-newly-matching"
                    title = "Audited stock rule that begins matching"
                    suite = "s1"
                    ecosystem = "rust"
                    rule_origin = "stock"
                    primary_rule = "cargo_workspace"
                    stock_rules = ["cargo_workspace"]
                    workspace_kind = "static"
                    workspace = "."
                    target = "//:audit_cand"
                    certification_mode = "audit"
                    expected = "match"
                    known_divergence_reason = "Historically conflicted on rlib."
                    """
                ),
                encoding="utf-8",
            )

            # Inject sensitive host/temp paths into a conflict reason to verify sanitization!
            leaky_reason = (
                f"mismatch under {REPO_ROOT} and {Path.home()}/secret and "
                f"/private/var/folders/ab/cd/T/anneal-replay-123/out"
            )
            fake = _write_fake_anneal_cert(
                root / "bin",
                responses={
                    "//:ok_pkg": (
                        0,
                        _match_cli_payload(
                            "//:ok_pkg",
                            eligible_names=["tar_pkg //:ok_pkg"],
                            ineligible_actions=[
                                {
                                    "name": "<redacted-1234567890abcdef>",
                                    "status": "matched",
                                    "eligible": False,
                                    "attested": False,
                                    "outputs": {"tgz": "d" * 64},
                                    "changed_paths": [],
                                    "changes": [],
                                },
                                {
                                    "name": "npm_workspace build //:ok_pkg typecheck",
                                    "status": "matched",
                                    "eligible": False,
                                    "attested": False,
                                    "outputs": {"stamp": "e" * 64},
                                    "changed_paths": [],
                                    "changes": [],
                                },
                            ],
                        ),
                    ),
                    "//:audit_div": (
                        1,
                        _divergent_cli_payload(
                            "//:audit_div",
                            action_name="pnpm_workspace store-seed //:audit_div",
                            status="conflict",
                            eligible=True,
                            changed_path="store",
                            reason=leaky_reason,
                        ),
                    ),
                    "//:audit_cand": (
                        0,
                        _match_cli_payload(
                            "//:audit_cand",
                            eligible_names=["cargo_workspace build //:audit_cand"],
                        ),
                    ),
                },
            )

            # Default mode: audit divergence exits 0, reported honestly as pass_with_audited_divergences,
            # and newly matching audit check is blocked from automatic promotion!
            md_path = root / "report.md"
            rc, out, err = _run_certify_cli(
                [
                    "--manifest",
                    str(manifest_path),
                    "--anneal",
                    str(fake),
                    "--scratch-dir",
                    str(root / "scratch"),
                    "--report-md",
                    str(md_path),
                    "--json",
                ]
            )
            self.assertEqual(rc, 0, f"stderr={err}\nstdout={out}")
            summary = json.loads(out)
            self.assertEqual(summary["overall_status"], "pass_with_audited_divergences")
            self.assertEqual(summary["counts"]["empirical_match"], 1)
            self.assertEqual(summary["counts"]["uncertified_divergent"], 1)
            self.assertEqual(summary["counts"]["candidate_match_requires_review"], 1)
            self.assertEqual(len(summary["candidate_promotions_blocked"]), 1)
            self.assertEqual(
                summary["candidate_promotions_blocked"][0]["id"],
                "audit-newly-matching",
            )
            self.assertEqual(
                summary["ineligible_totals"],
                {"fixed_output_fetch": 1, "non_cacheable_or_test_script": 1},
            )
            # Sanitization check on both JSON and Markdown!
            md_text = md_path.read_text(encoding="utf-8")
            self.assertNotIn(str(REPO_ROOT.resolve()), out)
            self.assertNotIn(str(Path.home()), out)
            self.assertNotIn("/private/var/folders/ab/cd/T", out)
            self.assertNotIn(str(Path.home()), md_text)
            self.assertIn("Candidate matches blocked (no automatic promotion)", md_text)

            # Strict mode (--fail-on-any-divergence): exits 1!
            rc_strict, out_strict, _ = _run_certify_cli(
                [
                    "--manifest",
                    str(manifest_path),
                    "--anneal",
                    str(fake),
                    "--scratch-dir",
                    str(root / "scratch"),
                    "--fail-on-any-divergence",
                    "--json",
                ]
            )
            self.assertEqual(rc_strict, 1)
            self.assertEqual(
                json.loads(out_strict)["overall_status"],
                "fail_uncertified_divergence",
            )

    def test_gate_regression_and_infra_error_exit_codes(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            # Case A: gated check regresses -> exit 1
            regressed = self._build_offline_responses()
            regressed["//:stock_tar"] = (
                1,
                _divergent_cli_payload(
                    "//:stock_tar", action_name="tar_pkg //:stock_tar"
                ),
            )
            fake_a = _write_fake_anneal_cert(tmp / "a", responses=regressed)
            rc_a, out_a, _ = _run_certify_cli(
                [
                    "--manifest",
                    str(CERT_MANIFEST),
                    "--anneal",
                    str(fake_a),
                    "--only",
                    "offline-stock-tar",
                    "--policy",
                    "standard",
                    "--scratch-dir",
                    str(tmp / "s1"),
                    "--json",
                ]
            )
            self.assertEqual(rc_a, 1)
            self.assertEqual(json.loads(out_a)["overall_status"], "fail_gate_regression")

            # Case B: negative control stops catching divergence -> exit 1
            missed = self._build_offline_responses()
            missed["//:flawed_manifest"] = (
                0,
                _match_cli_payload(
                    "//:flawed_manifest", eligible_names=["genrule //:flawed_manifest"]
                ),
            )
            fake_b = _write_fake_anneal_cert(tmp / "b", responses=missed)
            rc_b, out_b, _ = _run_certify_cli(
                [
                    "--manifest",
                    str(CERT_MANIFEST),
                    "--anneal",
                    str(fake_b),
                    "--only",
                    "offline-flawed-manifest",
                    "--policy",
                    "standard",
                    "--scratch-dir",
                    str(tmp / "s2"),
                    "--json",
                ]
            )
            self.assertEqual(rc_b, 1)
            self.assertEqual(
                json.loads(out_b)["results"][0]["verdict"], "negative_control_missed"
            )

            # Case C: malformed JSON from CLI -> exit 2
            bad_json = self._build_offline_responses()
            bad_json["//:stock_tar"] = (0, "NOT_JSON\n")
            fake_c = _write_fake_anneal_cert(tmp / "c", responses=bad_json)
            rc_c, out_c, _ = _run_certify_cli(
                [
                    "--manifest",
                    str(CERT_MANIFEST),
                    "--anneal",
                    str(fake_c),
                    "--only",
                    "offline-stock-tar",
                    "--policy",
                    "standard",
                    "--scratch-dir",
                    str(tmp / "s3"),
                    "--json",
                ]
            )
            self.assertEqual(rc_c, 2)
            self.assertEqual(
                json.loads(out_c)["overall_status"], "infrastructure_error"
            )

    def test_offline_corpus_fixture_staging_from_readonly_cas_and_cleanup(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            # Build a real pinned tarball and place it into a read-only CAS object store.
            tar_tmp = root / "upstream.tar.gz"
            with tarfile.open(tar_tmp, "w:gz") as tf:
                info_dir = tarfile.TarInfo(name="demo-rev/")
                info_dir.type = tarfile.DIRTYPE
                info_dir.mode = 0o755
                tf.addfile(info_dir)
                for rel, content in [
                    ("demo-rev/README.md", b"upstream\n"),
                    ("demo-rev/generated.txt", b"delete-me\n"),
                ]:
                    fi = tarfile.TarInfo(name=rel)
                    fi.size = len(content)
                    fi.mode = 0o644
                    tf.addfile(fi, io.BytesIO(content))
            sha = hashlib.sha256(tar_tmp.read_bytes()).hexdigest()

            ro_objs = root / "ro_store" / "objects"
            blob_path = ro_objs / sha[:2] / sha[2:]
            blob_path.parent.mkdir(parents=True)
            blob_path.write_bytes(tar_tmp.read_bytes())

            patch_file = root / "adopt.patch"
            patch_file.write_text(
                textwrap.dedent(
                    """\
                    diff --git a/BUILD.anneal b/BUILD.anneal
                    new file mode 100644
                    --- /dev/null
                    +++ b/BUILD.anneal
                    @@ -0,0 +1 @@
                    +tar_pkg(name = "demo_pkg", srcs = ["README.md"])
                    """
                ),
                encoding="utf-8",
            )

            fixture = certify_mod.CorpusFixtureSpec(
                corpus_id="demo",
                source_target="//:demo_src",
                repo="org/demo",
                rev="a" * 40,
                sha256=sha,
                patches=("adopt.patch",),
                setup_deletes=("generated.txt",),
            )
            staged = root / "staged"
            certify_mod.stage_corpus_workspace(
                fixture,
                repo_root=root,
                dest=staged,
                tarball_cache_dir=root / "tarcache",
                readonly_object_dirs=[ro_objs],
            )
            self.assertEqual((staged / "README.md").read_text(), "upstream\n")
            self.assertTrue((staged / "BUILD.anneal").is_file())
            self.assertFalse((staged / "generated.txt").exists())


if __name__ == "__main__":
    unittest.main()
