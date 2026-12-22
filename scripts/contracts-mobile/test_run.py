"""Offline tests for scripts/contracts-mobile/run.py and recorded evidence.

No Anneal binary, Nix shell, Cargo build, or Swift/Kotlin toolchain required:
  python3 -m unittest discover -s scripts/contracts-mobile -p 'test_*.py'
"""
from __future__ import annotations

import copy
import importlib.util
import json
from pathlib import Path
import unittest

HERE = Path(__file__).resolve().parent


def load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


run = load_module("contracts_mobile_run", HERE / "run.py")
EXAMPLE = run.EXAMPLE_DIR
EVIDENCE = run.ROOT / "docs/benchmarks/contracts-mobile.jsonl"
ABI_MOD = load_module("contracts_mobile_abi", EXAMPLE / "abi/check_abi.py")
IOS_MOD = load_module("contracts_mobile_ios", EXAMPLE / "ios/check_swift_consumer.py")
ANDROID_MOD = load_module("contracts_mobile_android", EXAMPLE / "android/check_kotlin_consumer.py")


def load_records() -> list[dict]:
    return [json.loads(line) for line in EVIDENCE.read_text().splitlines() if line.strip()]


def find_phase(phase: str) -> dict:
    return copy.deepcopy(next(r for r in load_records() if r["phase"] == phase))


class WorkspaceContractTests(unittest.TestCase):
    def test_every_edit_applies_uniquely_to_core_lib(self):
        src = (EXAMPLE / "core/src/lib.rs").read_text()
        for phase, edit in run.EDITS.items():
            with self.subTest(phase=phase):
                updated = run.apply_edit(src, edit)
                self.assertNotEqual(updated, src)

    def test_ambiguous_edit_is_rejected(self):
        with self.assertRaises(ValueError):
            run.apply_edit("dup dup", ("f", "dup", "x"))

    def test_workspace_targets_and_anneal_toml_match(self):
        toml = (EXAMPLE / "anneal.toml").read_text()
        self.assertIn('target = "//ios:ios"', toml)
        self.assertIn('target = "//android:android"', toml)
        self.assertIn('target = "//abi:abi"', toml)
        self.assertIn('when = ["//core:core"]', toml)
        ignore = (EXAMPLE / ".gitignore").read_text()
        for entry in ("/.anneal/", "/ios/generated/", "/android/generated/", "/packaging/core_lib/"):
            self.assertIn(entry, ignore)

        for label in (
            "//core:core",
            "//bindgen:bindgen",
            "//bindings:swift",
            "//bindings:kotlin",
            "//abi:abi",
            "//ios:ios",
            "//android:android",
            "//packaging:ios_bindings_bundle",
            "//packaging:android_bindings_bundle",
            "//packaging:host_xcframework_staging",
        ):
            pkg, target = label[2:].split(":")
            build = (EXAMPLE / pkg / "BUILD.anneal").read_text()
            self.assertIn(f'name = "{target}"', build, label)

    def test_cargo_locks_pin_uniffi_0_32_1_and_rpath_build_script(self):
        for pkg in ("core", "bindgen"):
            lock = (EXAMPLE / pkg / "Cargo.lock").read_text()
            self.assertIn('name = "uniffi"\nversion = "0.32.1"', lock)
        build_rs = (EXAMPLE / "core/build.rs").read_text()
        self.assertIn("@rpath/libwallet_core.dylib", build_rs)

    def test_sanitize_text_redacts_local_paths(self):
        raw = "/Users/alice/repo/target/contracts/mobile/tmp123 /nix/store/abcd1234-clang/bin/cc /home/bob/x"
        cleaned = run.sanitize_text(raw)
        for forbidden in ("/Users/", "/home/", "/nix/store/", "alice", "bob", "tmp123"):
            self.assertNotIn(forbidden, cleaned)


class ParserUnitTests(unittest.TestCase):
    def test_abi_and_consumer_parsers_handle_expected_uniffi_syntax(self):
        swift_sample = (
            "let bindings_contract_version = 30\n"
            "if (uniffi_wallet_core_checksum_func_quote_transfer() != 33006) {}\n"
            "public func quoteTransfer(amountCents: UInt64, availableCents: UInt64, currency: String)throws -> TransferQuote {\n"
        )
        ver, cks = ABI_MOD.parse_swift_checksums(swift_sample)
        self.assertEqual((ver, cks), (30, {"uniffi_wallet_core_checksum_func_quote_transfer": 33006}))
        params, throws, ret = IOS_MOD.parse_swift_func_signature(swift_sample, "quoteTransfer")
        self.assertEqual(params, [("amountCents", "UInt64"), ("availableCents", "UInt64"), ("currency", "String")])
        self.assertTrue(throws)
        self.assertEqual(ret, "TransferQuote")

        kt_sample = (
            "val bindings_contract_version = 30\n"
            "if ((lib.uniffi_wallet_core_checksum_func_quote_transfer() and 0xFFFF) != 33006) {}\n"
            "@Throws(WalletException::class) fun `quoteTransfer`(`amountCents`: kotlin.ULong, `availableCents`: kotlin.ULong, `currency`: kotlin.String): TransferQuote {\n"
        )
        kver, kcks = ABI_MOD.parse_kotlin_checksums(kt_sample)
        self.assertEqual((kver, kcks), (30, {"uniffi_wallet_core_checksum_func_quote_transfer": 33006}))
        kparams, kret, kthrows = ANDROID_MOD.parse_kotlin_func_signature(kt_sample, "quoteTransfer")
        self.assertEqual(
            kparams,
            [("amountCents", "kotlin.ULong"), ("availableCents", "kotlin.ULong"), ("currency", "kotlin.String")],
        )
        self.assertEqual((kret, kthrows), ("TransferQuote", True))


class EvidenceReplayTests(unittest.TestCase):
    def test_recorded_evidence_replays_cleanly(self):
        run.replay(EVIDENCE)

    def test_recorded_evidence_is_sanitized_and_separates_execution_boundaries(self):
        text = EVIDENCE.read_text()
        for forbidden in ("/Users/", "/home/", "/nix/store/", "/private/var/folders/", "Documents/GitHub", "@resolvr", "tommyvolk"):
            self.assertNotIn(forbidden, text)
        records = load_records()
        self.assertEqual([r["phase"] for r in records], run.PHASES)
        for rec in records:
            eb = rec["execution_boundary"]
            self.assertIn("//abi:abi", eb["managed_hermetic"])
            unexec = {item["target"] for item in eb["unexecuted_device_targets"]}
            self.assertEqual(
                unexec,
                {"ios-device-arm64", "ios-simulator-arm64", "kotlin-jvm-host", "android-device-arm64-v8a"},
            )

    def assert_rejected(self, record: dict, pattern: str):
        with self.assertRaisesRegex(AssertionError, pattern):
            run.check_phase(record)

    def test_rejects_cutoff_cache_miss_on_ios_consumer(self):
        rec = find_phase("cutoff")
        for action in rec["verify"]["actions"]:
            if action["action"] == "command_test //ios:ios":
                action["cache"] = "none"
        self.assert_rejected(rec, "ios_test did not hit early-cutoff cache")

    def test_rejects_cutoff_cache_miss_on_android_bundle(self):
        rec = find_phase("cutoff")
        for action in rec["verify"]["actions"]:
            if action["action"] == "tar_pkg //packaging:android_bindings_bundle":
                action["cache"] = "none"
        self.assert_rejected(rec, "android_pkg did not hit early-cutoff cache")

    def test_rejects_accepted_breaking_edit(self):
        rec = find_phase("breaking")
        rec["verify"]["ok"], rec["verify_exit"] = True, 0
        self.assert_rejected(rec, "breaking edit was not rejected")

    def test_rejects_upstream_abi_failure_on_breaking_edit(self):
        rec = find_phase("breaking")
        for action in rec["verify"]["actions"]:
            if action["action"] == "command_test //abi:abi":
                action["code"] = "test_failed"
        self.assert_rejected(rec, "expected only //ios:ios and //android:android to fail")

    def test_rejects_host_swift_accepting_breaking_edit(self):
        rec = find_phase("breaking")
        if rec.get("host_swift", {}).get("executed"):
            rec["host_swift"]["compile_exit"] = 0
            self.assert_rejected(rec, "host swiftc unexpectedly accepted breaking edit")

    def test_rejects_missing_drift_on_positive_edit(self):
        rec = find_phase("positive")
        rec["check_before"] = 0
        self.assert_rejected(rec, "STALE")

    def test_rejects_unrecovered_bindings(self):
        rec = find_phase("recovery")
        rec["binding_shas"]["kotlin"] = "0" * 64
        self.assert_rejected(rec, "differ from clean")

    def test_rejects_lost_abi_test_cases(self):
        rec = find_phase("clean")
        for action in rec["verify"]["actions"]:
            if action["action"] == "command_test //abi:abi":
                action["cases"]["total"] = 4
        self.assert_rejected(rec, "abi cases unexpected")


if __name__ == "__main__":
    unittest.main()
