#!/usr/bin/env python3
"""Unit and integration tests for Track E distribution packaging and installation."""

from __future__ import annotations

import gzip
import hashlib
import io
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path

DIST_DIR = Path(__file__).resolve().parent
REPO_ROOT = DIST_DIR.parents[1]
if str(DIST_DIR) not in sys.path:
    sys.path.insert(0, str(DIST_DIR))

import package as dist_package  # noqa: E402
import portability as dist_portability  # noqa: E402

SHELL = "/bin/sh" if Path("/bin/sh").exists() else shutil.which("sh")
INSTALL_SH = DIST_DIR / "install.sh"
SETUP_SH = REPO_ROOT / ".github" / "actions" / "setup-anneal" / "setup.sh"
ACTION_YML = REPO_ROOT / ".github" / "actions" / "setup-anneal" / "action.yml"
WORKFLOW_YML = REPO_ROOT / ".github" / "workflows" / "dist.yml"


def _make_stub_bins(bin_dir: Path, version_label: str) -> tuple[Path, Path]:
    bin_dir.mkdir(parents=True, exist_ok=True)
    anneal = bin_dir / "anneal"
    wrapper = bin_dir / "anneal-rustc-wrapper"
    anneal.write_text(
        f"#!{SHELL}\n"
        f"if [ \"${{1:-}}\" = \"--version\" ]; then\n"
        f"  echo \"anneal {version_label}\"\n"
        f"  exit 0\n"
        f"fi\n"
        f"echo \"stub-anneal {version_label} $*\"\n",
        encoding="utf-8",
    )
    wrapper.write_text(
        f"#!{SHELL}\n"
        f"echo \"stub-wrapper {version_label} $*\"\n",
        encoding="utf-8",
    )
    anneal.chmod(0o755)
    wrapper.chmod(0o755)
    return anneal, wrapper


def _make_skill_dir(root: Path, marker: str = "v1") -> Path:
    skill_dir = root / "anneal"
    (skill_dir / "agents").mkdir(parents=True, exist_ok=True)
    (skill_dir / "SKILL.md").write_text(
        f"---\nname: anneal\ndescription: test {marker}\n---\n# Anneal ({marker})\n",
        encoding="utf-8",
    )
    (skill_dir / "agents" / "openai.yaml").write_text(
        f'interface:\n  display_name: "Anneal"\n  short_description: "test {marker}"\n',
        encoding="utf-8",
    )
    return skill_dir


def _clean_env(home: Path, extra_path: str = "") -> dict[str, str]:
    base_path = "/usr/bin:/bin"
    full_path = f"{extra_path}:{base_path}" if extra_path else base_path
    return {
        "HOME": str(home),
        "PATH": full_path,
        "TMPDIR": str(home),
    }


def _run_install(args: list[str], home: Path) -> subprocess.CompletedProcess:
    return subprocess.run(
        [SHELL, str(INSTALL_SH), *args],
        env=_clean_env(home),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
        check=False,
    )


class PortabilityParserTests(unittest.TestCase):
    def test_parse_and_classify_macos_otool(self) -> None:
        clean_out = (
            "target/release/anneal:\n"
            "\t/usr/lib/libiconv.2.dylib (compatibility version 7.0.0, current version 7.0.0)\n"
            "\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1345.100.2)\n"
        )
        deps = dist_portability.parse_otool_l(clean_out)
        self.assertEqual(deps, ["/usr/lib/libSystem.B.dylib", "/usr/lib/libiconv.2.dylib"])
        self.assertEqual(dist_portability.classify_macos_deps(deps), [])

        nix_out = (
            "target/next-final/anneal:\n"
            "\t/nix/store/wjb6smwmv8cynnr776j01kjjzdks1863-libiconv-113/lib/libiconv.2.dylib (compatibility version 7.0.0)\n"
            "\t/opt/homebrew/opt/openssl/lib/libcrypto.3.dylib (compatibility version 3.0.0)\n"
            "\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)\n"
        )
        nix_deps = dist_portability.parse_otool_l(nix_out)
        bad = dist_portability.classify_macos_deps(nix_deps)
        self.assertEqual(
            bad,
            [
                "/nix/store/wjb6smwmv8cynnr776j01kjjzdks1863-libiconv-113/lib/libiconv.2.dylib",
                "/opt/homebrew/opt/openssl/lib/libcrypto.3.dylib",
            ],
        )

    def test_parse_and_classify_linux_readelf_and_ldd(self) -> None:
        readelf_clean = (
            " 0x0000000000000001 (NEEDED)             Shared library: [libgcc_s.so.1]\n"
            " 0x0000000000000001 (NEEDED)             Shared library: [libm.so.6]\n"
            " 0x0000000000000001 (NEEDED)             Shared library: [libc.so.6]\n"
        )
        needed, rpaths = dist_portability.parse_readelf_dynamic(readelf_clean)
        self.assertEqual(needed, ["libc.so.6", "libgcc_s.so.1", "libm.so.6"])
        self.assertEqual(rpaths, [])
        self.assertEqual(
            dist_portability.classify_linux_deps(
                needed, rpaths=rpaths, interpreter="/lib64/ld-linux-x86-64.so.2"
            ),
            [],
        )

        readelf_nix = (
            " 0x0000000000000001 (NEEDED)             Shared library: [libc.so.6]\n"
            " 0x0000000000000001 (NEEDED)             Shared library: [libssl.so.3]\n"
            " 0x000000000000001d (RUNPATH)            Library runpath: [/nix/store/abc-glibc/lib]\n"
        )
        needed2, rpaths2 = dist_portability.parse_readelf_dynamic(readelf_nix)
        issues = dist_portability.classify_linux_deps(
            needed2,
            rpaths=rpaths2,
            interpreter="/nix/store/abc-glibc/lib/ld-linux-x86-64.so.2",
        )
        self.assertIn("needed:libssl.so.3", issues)
        self.assertIn("rpath:/nix/store/abc-glibc/lib", issues)
        self.assertIn("interp:/nix/store/abc-glibc/lib/ld-linux-x86-64.so.2", issues)

        ver_out = "  0x0020:   Name: GLIBC_2.34  Flags: none\n  0x0030:   Name: GLIBC_2.17  Flags: none\n"
        self.assertEqual(
            dist_portability.parse_readelf_glibc_versions(ver_out),
            ["GLIBC_2.17", "GLIBC_2.34"],
        )

        ldd_out = (
            "\tlinux-vdso.so.1 (0x00007fff)\n"
            "\tlibc.so.6 => /nix/store/xyz-glibc/lib/libc.so.6 (0x00007f)\n"
        )
        sonames, resolved = dist_portability.parse_ldd(ldd_out)
        ldd_issues = dist_portability.classify_linux_deps(sonames, resolved_paths=resolved)
        self.assertIn("resolved:/nix/store/xyz-glibc/lib/libc.so.6", ldd_issues)


class PackagingDeterminismTests(unittest.TestCase):
    def test_deterministic_archive_layout_and_checksums(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            bin_a = root / "bins-a"
            bin_b = root / "bins-b"
            _make_stub_bins(bin_a, "1.2.3")
            _make_stub_bins(bin_b, "1.2.3")
            # Different mtimes on inputs must NOT affect output archive bytes
            os.utime(bin_a / "anneal", (1_700_000_000, 1_700_000_000))
            os.utime(bin_b / "anneal", (1_710_000_000, 1_710_000_000))

            skill = _make_skill_dir(root / "skills")
            out_a = root / "out-a"
            out_b = root / "out-b"

            res_a = dist_package.package_release(
                anneal_bin=bin_a / "anneal",
                wrapper_bin=bin_a / "anneal-rustc-wrapper",
                skill_dir=skill,
                version="1.2.3",
                target_platform="linux-x86_64",
                out_dir=out_a,
                source_date_epoch=0,
                portability_check="off",
            )
            res_b = dist_package.package_release(
                anneal_bin=bin_b / "anneal",
                wrapper_bin=bin_b / "anneal-rustc-wrapper",
                skill_dir=skill,
                version="1.2.3",
                target_platform="linux-x86_64",
                out_dir=out_b,
                source_date_epoch=0,
                portability_check="off",
            )

            self.assertEqual(res_a["sha256"], res_b["sha256"])
            self.assertEqual(
                Path(res_a["archive"]).read_bytes(),
                Path(res_b["archive"]).read_bytes(),
            )

            # Inspect normalized tar headers & structure
            with tarfile.open(res_a["archive"], "r:gz") as tf:
                members = tf.getmembers()
                names = [m.name for m in members]
                self.assertIn("anneal-1.2.3-linux-x86_64/bin/anneal", names)
                self.assertIn("anneal-1.2.3-linux-x86_64/bin/anneal-rustc-wrapper", names)
                self.assertIn("anneal-1.2.3-linux-x86_64/share/anneal/skills/anneal/SKILL.md", names)
                self.assertIn(
                    "anneal-1.2.3-linux-x86_64/share/anneal/skills/anneal/agents/openai.yaml", names
                )
                self.assertIn("anneal-1.2.3-linux-x86_64/manifest.json", names)
                self.assertIn("anneal-1.2.3-linux-x86_64/MANIFEST.sha256", names)

                for m in members:
                    self.assertEqual(m.uid, 0)
                    self.assertEqual(m.gid, 0)
                    self.assertEqual(m.uname, "")
                    self.assertEqual(m.gname, "")
                    self.assertEqual(m.mtime, 0)
                    if m.isdir() or m.name.endswith(("/bin/anneal", "/bin/anneal-rustc-wrapper")):
                        self.assertEqual(m.mode, 0o755)
                    else:
                        self.assertEqual(m.mode, 0o644)

                manifest = json.loads(
                    tf.extractfile("anneal-1.2.3-linux-x86_64/manifest.json").read().decode("utf-8")
                )
                self.assertEqual(manifest["schema_version"], 1)
                self.assertEqual(manifest["version"], "1.2.3")
                self.assertEqual(manifest["platform"], "linux-x86_64")
                self.assertEqual(manifest["rust_target"], "x86_64-unknown-linux-gnu")

    def test_rejects_missing_wrapper_invalid_version_and_symlink_skill(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            bins = root / "bins"
            _make_stub_bins(bins, "1.0.0")
            (bins / "anneal-rustc-wrapper").unlink()
            skill = _make_skill_dir(root / "skills")

            with self.assertRaises(FileNotFoundError):
                dist_package.package_release(
                    anneal_bin=bins / "anneal",
                    wrapper_bin=bins / "anneal-rustc-wrapper",
                    skill_dir=skill,
                    version="1.0.0",
                    target_platform="linux-x86_64",
                    out_dir=root / "out",
                    portability_check="off",
                )

            _make_stub_bins(bins, "1.0.0")
            with self.assertRaises(ValueError):
                dist_package.package_release(
                    anneal_bin=bins / "anneal",
                    wrapper_bin=bins / "anneal-rustc-wrapper",
                    skill_dir=skill,
                    version="../escape",
                    target_platform="linux-x86_64",
                    out_dir=root / "out",
                    portability_check="off",
                )

            os.symlink(root / "outside", skill / "link.txt")
            with self.assertRaises(ValueError):
                dist_package.collect_skill_files(skill)

    def test_merge_checksums_across_platform_dirs(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            bins = root / "bins"
            _make_stub_bins(bins, "0.5.0")
            skill = _make_skill_dir(root / "skills")
            d1 = root / "linux"
            d2 = root / "macos"

            r1 = dist_package.package_release(
                anneal_bin=bins / "anneal",
                wrapper_bin=bins / "anneal-rustc-wrapper",
                skill_dir=skill,
                version="0.5.0",
                target_platform="linux-x86_64",
                out_dir=d1,
                portability_check="off",
            )
            r2 = dist_package.package_release(
                anneal_bin=bins / "anneal",
                wrapper_bin=bins / "anneal-rustc-wrapper",
                skill_dir=skill,
                version="0.5.0",
                target_platform="macos-aarch64",
                out_dir=d2,
                portability_check="off",
            )

            merged = dist_package.merge_checksums([d1, d2], root / "combined" / "SHA256SUMS")
            self.assertEqual(merged["count"], 2)
            text = (root / "combined" / "SHA256SUMS").read_text(encoding="utf-8")
            self.assertEqual(
                text,
                f"{r1['sha256']}  {r1['archive_name']}\n{r2['sha256']}  {r2['archive_name']}\n",
            )


class InstallerAndUpgradeTests(unittest.TestCase):
    def setUp(self) -> None:
        self.platform = dist_portability.detect_host_platform()

    def _package_stub(self, root: Path, version: str, skill_marker: str = "v1") -> dict:
        bins = root / f"bins-{version}"
        _make_stub_bins(bins, version)
        skill = _make_skill_dir(root / f"skills-{version}", marker=skill_marker)
        out = root / f"dist-{version}"
        return dist_package.package_release(
            anneal_bin=bins / "anneal",
            wrapper_bin=bins / "anneal-rustc-wrapper",
            skill_dir=skill,
            version=version,
            target_platform=self.platform,
            out_dir=out,
            portability_check="off",
        )

    def test_clean_install_upgrade_keep_old_and_skill_preservation(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            home = root / "home"
            home.mkdir()
            prefix = root / "prefix"
            user_skills = root / "user-skills"

            v1 = self._package_stub(root, "0.1.0", skill_marker="v1")
            v2 = self._package_stub(root, "0.2.0", skill_marker="v2")

            # Clean install from-dir with auto SHA256SUMS + external --skill-dir
            proc1 = _run_install(
                [
                    "--from-dir", str(Path(v1["archive"]).parent),
                    "--version", "0.1.0",
                    "--platform", self.platform,
                    "--prefix", str(prefix),
                    "--skill-dir", str(user_skills),
                    "--json",
                ],
                home,
            )
            self.assertEqual(proc1.returncode, 0, proc1.stderr)
            info1 = json.loads(proc1.stdout)
            self.assertTrue(info1["ok"])
            self.assertEqual(info1["version"], "0.1.0")
            self.assertEqual(info1["cli_version"], "anneal 0.1.0")

            # Run installed binaries in clean non-Nix PATH
            out_a = subprocess.run(
                ["anneal", "--version"],
                env=_clean_env(home, str(prefix / "bin")),
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(out_a.stdout.strip(), "anneal 0.1.0")
            out_w = subprocess.run(
                ["anneal-rustc-wrapper", "probe"],
                env=_clean_env(home, str(prefix / "bin")),
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(out_w.stdout.strip(), "stub-wrapper 0.1.0 probe")
            self.assertIn("v1", (user_skills / "anneal" / "SKILL.md").read_text(encoding="utf-8"))

            # Upgrading with --skill-dir MUST refuse overwriting differing skill without --force-skill,
            # and must leave active binary version at 0.1.0 untouched!
            proc_refuse = _run_install(
                [
                    "--archive", v2["archive"],
                    "--prefix", str(prefix),
                    "--skill-dir", str(user_skills),
                ],
                home,
            )
            self.assertNotEqual(proc_refuse.returncode, 0)
            self.assertIn("refusing to overwrite existing skill file", proc_refuse.stderr)
            still_v1 = subprocess.run(
                ["anneal", "--version"],
                env=_clean_env(home, str(prefix / "bin")),
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(still_v1.stdout.strip(), "anneal 0.1.0")

            # Upgrading with --force-skill succeeds atomically and prunes old release by default
            proc2 = _run_install(
                [
                    "--archive", v2["archive"],
                    "--prefix", str(prefix),
                    "--skill-dir", str(user_skills),
                    "--force-skill",
                    "--json",
                ],
                home,
            )
            self.assertEqual(proc2.returncode, 0, proc2.stderr)
            info2 = json.loads(proc2.stdout)
            self.assertEqual(info2["version"], "0.2.0")
            self.assertEqual(info2["cli_version"], "anneal 0.2.0")

            # Both binaries now report 0.2.0 and resolve to the exact same release dir
            out_a2 = subprocess.run(
                ["anneal", "--version"],
                env=_clean_env(home, str(prefix / "bin")),
                capture_output=True,
                text=True,
                check=True,
            )
            out_w2 = subprocess.run(
                ["anneal-rustc-wrapper", "probe"],
                env=_clean_env(home, str(prefix / "bin")),
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(out_a2.stdout.strip(), "anneal 0.2.0")
            self.assertEqual(out_w2.stdout.strip(), "stub-wrapper 0.2.0 probe")
            self.assertEqual(
                (prefix / "bin" / "anneal").resolve().parent,
                (prefix / "bin" / "anneal-rustc-wrapper").resolve().parent,
            )
            self.assertIn("v2", (user_skills / "anneal" / "SKILL.md").read_text(encoding="utf-8"))
            releases = list((prefix / "lib" / "anneal" / "releases").iterdir())
            self.assertEqual(len(releases), 1)

            # Upgrading with --keep-old retains the previous release alongside the new one
            v3 = self._package_stub(root, "0.3.0", skill_marker="v2")
            proc3 = _run_install(
                [
                    "--archive", v3["archive"],
                    "--prefix", str(prefix),
                    "--keep-old",
                    "--json",
                ],
                home,
            )
            self.assertEqual(proc3.returncode, 0, proc3.stderr)
            releases_after_keep = list((prefix / "lib" / "anneal" / "releases").iterdir())
            self.assertEqual(len(releases_after_keep), 2)

    def test_tamper_missing_checksum_traversal_and_manifest_mismatch_rejected(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            home = root / "home"
            home.mkdir()
            prefix = root / "prefix"

            v1 = self._package_stub(root, "0.1.0")
            # Install valid v1 first so we can prove failed tamper attempts never corrupt it
            ok = _run_install(["--archive", v1["archive"], "--prefix", str(prefix)], home)
            self.assertEqual(ok.returncode, 0, ok.stderr)

            # 1. Missing checksum source fails closed
            isolated = root / "no-sums"
            isolated.mkdir()
            lone_arc = isolated / Path(v1["archive"]).name
            shutil.copy2(v1["archive"], lone_arc)
            r_nosum = _run_install(["--archive", str(lone_arc), "--prefix", str(prefix)], home)
            self.assertNotEqual(r_nosum.returncode, 0)
            self.assertIn("refusing unverified archive", r_nosum.stderr)

            # 2. Tampered archive byte fails SHA-256 verification before extraction
            tamper_dir = root / "tamper"
            tamper_dir.mkdir()
            bad_arc = tamper_dir / Path(v1["archive"]).name
            shutil.copy2(v1["archive"], bad_arc)
            shutil.copy2(v1["sidecar"], tamper_dir / Path(v1["sidecar"]).name)
            with bad_arc.open("ab") as f:
                f.write(b"TAMPERED")
            r_tamper = _run_install(["--archive", str(bad_arc), "--prefix", str(prefix)], home)
            self.assertNotEqual(r_tamper.returncode, 0)
            self.assertIn("SHA-256 verification failed", r_tamper.stderr)

            # 3. Crafted archive with path traversal (even with matching outer SHA-256) rejected
            evil_arc = root / "evil-traversal.tar.gz"
            with gzip.GzipFile(evil_arc, "wb", mtime=0) as gz:
                with tarfile.open(fileobj=gz, mode="w", format=tarfile.USTAR_FORMAT) as tf:
                    ti = tarfile.TarInfo("anneal-9.9.9/../../escape.txt")
                    data = b"pwn"
                    ti.size = len(data)
                    tf.addfile(ti, io.BytesIO(data))
            evil_sha = dist_package.sha256_file(evil_arc)
            r_trav = _run_install(
                ["--archive", str(evil_arc), "--sha256", evil_sha, "--prefix", str(prefix)], home
            )
            self.assertNotEqual(r_trav.returncode, 0)
            self.assertIn("path traversal", r_trav.stderr)

            # 4. Crafted archive with symlink entry rejected
            sym_arc = root / "evil-symlink.tar.gz"
            with gzip.GzipFile(sym_arc, "wb", mtime=0) as gz:
                with tarfile.open(fileobj=gz, mode="w", format=tarfile.USTAR_FORMAT) as tf:
                    ti = tarfile.TarInfo("anneal-9.9.9/bin/anneal")
                    ti.type = tarfile.SYMTYPE
                    ti.linkname = "/bin/sh"
                    tf.addfile(ti)
            sym_sha = dist_package.sha256_file(sym_arc)
            r_sym = _run_install(
                ["--archive", str(sym_arc), "--sha256", sym_sha, "--prefix", str(prefix)], home
            )
            self.assertNotEqual(r_sym.returncode, 0)
            self.assertIn("unsafe archive entry type", r_sym.stderr)

            # 5. Crafted archive where outer SHA-256 matches, but MANIFEST.sha256 disagrees with wrapper
            bad_manifest_arc = root / "bad-manifest.tar.gz"
            with gzip.GzipFile(bad_manifest_arc, "wb", mtime=0) as gz:
                with tarfile.open(fileobj=gz, mode="w", format=tarfile.USTAR_FORMAT) as tf:
                    entries = {
                        "anneal-9.9.9/bin/anneal": b"#!/bin/sh\necho anneal 9.9.9\n",
                        "anneal-9.9.9/bin/anneal-rustc-wrapper": b"#!/bin/sh\necho tampered\n",
                        "anneal-9.9.9/share/anneal/skills/anneal/SKILL.md": b"# skill\n",
                        "anneal-9.9.9/share/anneal/skills/anneal/agents/openai.yaml": b"interface:\n",
                    }
                    manifest_lines = []
                    for name, data in entries.items():
                        rel = name.split("/", 1)[1]
                        digest = hashlib.sha256(data).hexdigest()
                        if rel == "bin/anneal-rustc-wrapper":
                            digest = "0" * 64
                        manifest_lines.append(f"{digest}  {rel}\n")
                        ti = tarfile.TarInfo(name)
                        ti.size = len(data)
                        ti.mode = 0o755 if rel.startswith("bin/") else 0o644
                        tf.addfile(ti, io.BytesIO(data))
                    mbytes = "".join(manifest_lines).encode("utf-8")
                    mti = tarfile.TarInfo("anneal-9.9.9/MANIFEST.sha256")
                    mti.size = len(mbytes)
                    mti.mode = 0o644
                    tf.addfile(mti, io.BytesIO(mbytes))
            bm_sha = dist_package.sha256_file(bad_manifest_arc)
            r_bm = _run_install(
                ["--archive", str(bad_manifest_arc), "--sha256", bm_sha, "--prefix", str(prefix)],
                home,
            )
            self.assertNotEqual(r_bm.returncode, 0)
            self.assertIn("internal file checksum mismatch", r_bm.stderr)

            # Original valid v1 install must remain completely intact!
            still_ok = subprocess.run(
                ["anneal", "--version"],
                env=_clean_env(home, str(prefix / "bin")),
                capture_output=True,
                text=True,
                check=True,
            )
            self.assertEqual(still_ok.stdout.strip(), "anneal 0.1.0")

    def test_composite_action_setup_script_outputs_and_github_path(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = Path(td)
            home = root / "home"
            home.mkdir()
            v1 = self._package_stub(root, "0.3.0")
            gh_output = root / "github_output.txt"
            gh_path = root / "github_path.txt"
            gh_output.write_text("", encoding="utf-8")
            gh_path.write_text("", encoding="utf-8")

            env = _clean_env(home)
            env.update(
                {
                    "GITHUB_OUTPUT": str(gh_output),
                    "GITHUB_PATH": str(gh_path),
                    "RUNNER_TEMP_DIR": str(root / "runner-temp"),
                    "INPUT_FROM_DIR": str(Path(v1["archive"]).parent),
                    "INPUT_VERSION": "0.3.0",
                    "INPUT_PLATFORM": self.platform,
                    "INPUT_SHA256": v1["sha256"],
                    "INPUT_ADD_TO_PATH": "true",
                    "INPUT_VERIFY": "true",
                }
            )
            proc = subprocess.run(
                [SHELL, str(SETUP_SH)],
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)

            outputs = dict(
                line.split("=", 1)
                for line in gh_output.read_text(encoding="utf-8").splitlines()
                if "=" in line
            )
            self.assertEqual(outputs["version"], "0.3.0")
            self.assertEqual(outputs["platform"], self.platform)
            self.assertEqual(outputs["sha256"], v1["sha256"])
            self.assertTrue(Path(outputs["anneal-path"]).is_file())
            self.assertTrue(Path(outputs["wrapper-path"]).is_file())
            self.assertTrue((Path(outputs["skill-dir"]) / "SKILL.md").is_file())
            self.assertEqual(gh_path.read_text(encoding="utf-8").strip(), outputs["bin-dir"])


class WorkflowAndActionPolicyTests(unittest.TestCase):
    def test_action_and_workflow_security_invariants(self) -> None:
        action_text = ACTION_YML.read_text(encoding="utf-8")
        workflow_text = WORKFLOW_YML.read_text(encoding="utf-8")

        # Composite action must not interpolate ${{ inputs.* }} inside run: lines
        for line in action_text.splitlines():
            if line.strip().startswith("run:"):
                self.assertNotIn("${{ inputs.", line)
        self.assertIn("using: composite", action_text)

        # Manual dist workflow must be workflow_dispatch-only, read-only, no secrets/publishing
        non_comment = "\n".join(
            line for line in workflow_text.splitlines() if not line.lstrip().startswith("#")
        )
        self.assertIn("workflow_dispatch:", non_comment)
        self.assertNotIn("\n  push:", non_comment)
        self.assertNotIn("\n  pull_request:", non_comment)
        self.assertNotIn("\n  release:", non_comment)
        self.assertIn("contents: read", non_comment)
        self.assertNotIn("contents: write", non_comment)
        self.assertIsNone(re.search(r"\bsecrets\.[A-Za-z_]", non_comment))
        self.assertNotIn("gh release", non_comment)
        self.assertNotIn("nix develop", non_comment)


if __name__ == "__main__":
    unittest.main()
