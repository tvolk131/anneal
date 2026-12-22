"""Hermetic iOS Swift consumer contract and SwiftPM staging checks.

Note: this runs inside Anneal's portable sandbox using only generated Swift bindings
and Swift consumer sources (no Xcode/iOS SDK required). Host-only `swiftc` linking and
execution are exercised separately when a macOS Swift toolchain is present; iOS device
and simulator execution require Xcode SDKs and are never claimed by this test.
"""
from pathlib import Path
import re
import unittest

GENERATED_SWIFT = Path("generated/wallet_core.swift")
GENERATED_HEADER = Path("generated/wallet_coreFFI.h")
GENERATED_MODULEMAP = Path("generated/wallet_coreFFI.modulemap")
CONSUMER_SWIFT = Path("Sources/WalletApp/main.swift")
PACKAGE_SWIFT = Path("Package.swift")


def parse_swift_func_signature(swift_text: str, name: str) -> tuple[list[tuple[str, str]], bool, str]:
    pattern = rf"public func {re.escape(name)}\(([^)]*)\)\s*(throws)?\s*->\s*([A-Za-z0-9_?.]+)"
    match = re.search(pattern, swift_text)
    if not match:
        raise AssertionError(f"public func {name} not found in {GENERATED_SWIFT}")
    raw_params = match.group(1).strip()
    params: list[tuple[str, str]] = []
    if raw_params:
        for item in raw_params.split(","):
            part = item.strip()
            pname, ptype = [x.strip() for x in part.split(":", 1)]
            # Strip default values if present (e.g., "String? = nil")
            ptype = ptype.split("=", 1)[0].strip()
            params.append((pname, ptype))
    throws = bool(match.group(2))
    ret = match.group(3).strip()
    return params, throws, ret


def parse_swift_struct_fields(swift_text: str, name: str) -> dict[str, str]:
    match = re.search(
        rf"public struct {re.escape(name)}\b[^{{]*\{{(.*?)\n\s*// Default memberwise",
        swift_text,
        re.DOTALL,
    )
    if not match:
        raise AssertionError(f"public struct {name} not found in {GENERATED_SWIFT}")
    return dict(re.findall(r"public var\s+([A-Za-z0-9_]+):\s*([A-Za-z0-9_?]+)", match.group(1)))


class SwiftConsumerContractTests(unittest.TestCase):
    def test_generated_swift_bundle_and_package_manifest_present(self):
        for path in (GENERATED_SWIFT, GENERATED_HEADER, GENERATED_MODULEMAP, PACKAGE_SWIFT, CONSUMER_SWIFT):
            self.assertTrue(path.is_file(), f"missing {path}")
        pkg = PACKAGE_SWIFT.read_text()
        self.assertIn('name: "wallet_coreFFI"', pkg)
        self.assertIn('sources: ["wallet_core.swift"]', pkg)

    def test_generated_records_and_errors_match_consumer_accesses(self):
        swift = GENERATED_SWIFT.read_text()
        consumer = CONSUMER_SWIFT.read_text()

        quote_fields = parse_swift_struct_fields(swift, "TransferQuote")
        self.assertEqual(
            {k: quote_fields.get(k) for k in ("amountCents", "feeCents", "totalCents", "currency", "status")},
            {
                "amountCents": "UInt64",
                "feeCents": "UInt64",
                "totalCents": "UInt64",
                "currency": "String",
                "status": "TransferStatus",
            },
        )
        receipt_fields = parse_swift_struct_fields(swift, "ReceiptSummary")
        self.assertEqual(
            {k: receipt_fields.get(k) for k in ("reference", "displayTotal", "settled")},
            {"reference": "String", "displayTotal": "String", "settled": "Bool"},
        )
        for case_decl in ("case InvalidAmount", "case UnsupportedCurrency(code: String", "case InsufficientBalance(requiredCents: UInt64, availableCents: UInt64"):
            self.assertIn(case_decl, swift)
        for ref in ("quote.amountCents", "quote.feeCents", "quote.totalCents", "quote.currency", "quote.status",
                    "receipt.reference", "receipt.displayTotal", "receipt.settled"):
            self.assertIn(ref, consumer)

    def test_consumer_function_calls_match_generated_swift_signatures(self):
        swift = GENERATED_SWIFT.read_text()
        consumer = CONSUMER_SWIFT.read_text()

        ver_params, ver_throws, ver_ret = parse_swift_func_signature(swift, "coreApiVersion")
        self.assertEqual((ver_params, ver_throws, ver_ret), ([], False, "UInt32"))
        self.assertIn("coreApiVersion()", consumer)

        qt_params, qt_throws, qt_ret = parse_swift_func_signature(swift, "quoteTransfer")
        self.assertEqual(
            qt_params,
            [("amountCents", "UInt64"), ("availableCents", "UInt64"), ("currency", "String")],
            f"quoteTransfer Swift signature changed incompatibly: {qt_params}",
        )
        self.assertTrue(qt_throws)
        self.assertEqual(qt_ret, "TransferQuote")

        fr_params, fr_throws, fr_ret = parse_swift_func_signature(swift, "formatReceipt")
        self.assertEqual(fr_params, [("quote", "TransferQuote"), ("reference", "String")])
        self.assertFalse(fr_throws)
        self.assertEqual(fr_ret, "ReceiptSummary")

        # Verify every quoteTransfer(...) call in WalletApp supplies the exact generated labels.
        calls = re.findall(r"quoteTransfer\(([^)]+)\)", consumer, re.DOTALL)
        self.assertGreaterEqual(len(calls), 4)
        expected_labels = [name for name, _ in qt_params]
        for call in calls:
            labels = re.findall(r"([A-Za-z0-9_]+)\s*:", call)
            self.assertEqual(labels, expected_labels, f"Swift call labels {labels} != generated {expected_labels}")

    def test_bindings_include_uniffi_initialization_guards(self):
        swift = GENERATED_SWIFT.read_text()
        self.assertIn("ffi_wallet_core_uniffi_contract_version()", swift)
        self.assertIn("public func uniffiEnsureWalletCoreInitialized()", swift)


if __name__ == "__main__":
    unittest.main()
