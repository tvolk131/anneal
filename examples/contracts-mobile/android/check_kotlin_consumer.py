"""Hermetic Android Kotlin consumer contract and Gradle/AAR staging checks.

Note: this runs inside Anneal's portable sandbox using only generated Kotlin bindings
and Kotlin consumer sources (no kotlinc/JDK/Android SDK required). JVM/Android
compilation and Android device/emulator execution are tracked separately and never
claimed by this test.
"""
from pathlib import Path
import re
import unittest

GENERATED_KOTLIN = Path("generated/uniffi/wallet_core/wallet_core.kt")
CONSUMER_KOTLIN = Path("src/main/kotlin/com/example/wallet/WalletClient.kt")
GRADLE_FILE = Path("build.gradle.kts")
MANIFEST_FILE = Path("AndroidManifest.xml")


def parse_kotlin_func_signature(kotlin_text: str, name: str) -> tuple[list[tuple[str, str]], str, bool]:
    pattern = rf"(@Throws\([^)]+\)\s*)?fun\s+`?{re.escape(name)}`?\(([^)]*)\):\s*([A-Za-z0-9_.?]+)"
    match = re.search(pattern, kotlin_text)
    if not match:
        raise AssertionError(f"fun {name} not found in {GENERATED_KOTLIN}")
    throws = bool(match.group(1))
    raw_params = match.group(2).strip()
    params: list[tuple[str, str]] = []
    if raw_params:
        for item in raw_params.split(","):
            part = item.strip()
            pname, ptype = [x.strip() for x in part.split(":", 1)]
            pname = pname.strip("`")
            ptype = ptype.split("=", 1)[0].strip()
            params.append((pname, ptype))
    ret = match.group(3).strip()
    return params, ret, throws


def parse_kotlin_data_class_fields(kotlin_text: str, name: str) -> dict[str, str]:
    match = re.search(rf"data class {re.escape(name)}\s*\((.*?)\)\s*(?::|\{{)", kotlin_text, re.DOTALL)
    if not match:
        raise AssertionError(f"data class {name} not found in {GENERATED_KOTLIN}")
    return {
        k.strip("`"): v.split("=", 1)[0].strip()
        for k, v in re.findall(r"(?:var|val)\s+(`?[A-Za-z0-9_]+`?):\s*([A-Za-z0-9_.?]+)", match.group(1))
    }


class KotlinConsumerContractTests(unittest.TestCase):
    def test_generated_kotlin_and_android_packaging_manifests_present(self):
        for path in (GENERATED_KOTLIN, CONSUMER_KOTLIN, GRADLE_FILE, MANIFEST_FILE):
            self.assertTrue(path.is_file(), f"missing {path}")
        gradle = GRADLE_FILE.read_text()
        self.assertIn('id("com.android.library")', gradle)
        self.assertIn('net.java.dev.jna:jna:', gradle)
        self.assertIn('srcDirs("src/main/kotlin", "generated")', gradle)
        self.assertIn('package="com.example.wallet"', MANIFEST_FILE.read_text())

    def test_generated_data_classes_and_exceptions_match_consumer(self):
        kt = GENERATED_KOTLIN.read_text()
        consumer = CONSUMER_KOTLIN.read_text()

        quote_fields = parse_kotlin_data_class_fields(kt, "TransferQuote")
        self.assertEqual(
            {k: quote_fields.get(k) for k in ("amountCents", "feeCents", "totalCents", "currency", "status")},
            {
                "amountCents": "kotlin.ULong",
                "feeCents": "kotlin.ULong",
                "totalCents": "kotlin.ULong",
                "currency": "kotlin.String",
                "status": "TransferStatus",
            },
        )
        receipt_fields = parse_kotlin_data_class_fields(kt, "ReceiptSummary")
        self.assertEqual(
            {k: receipt_fields.get(k) for k in ("reference", "displayTotal", "settled")},
            {"reference": "kotlin.String", "displayTotal": "kotlin.String", "settled": "kotlin.Boolean"},
        )
        for decl in ("sealed class WalletException", "class InvalidAmount", "class UnsupportedCurrency", "class InsufficientBalance"):
            self.assertIn(decl, kt)
        for ref in ("quote.amountCents", "quote.feeCents", "quote.totalCents", "quote.currency", "quote.status",
                    "WalletException.InvalidAmount", "WalletException.UnsupportedCurrency", "WalletException.InsufficientBalance"):
            self.assertIn(ref, consumer)

    def test_consumer_function_calls_match_generated_kotlin_signatures(self):
        kt = GENERATED_KOTLIN.read_text()
        consumer = CONSUMER_KOTLIN.read_text()

        ver_params, ver_ret, ver_throws = parse_kotlin_func_signature(kt, "coreApiVersion")
        self.assertEqual((ver_params, ver_ret, ver_throws), ([], "kotlin.UInt", False))
        self.assertIn("coreApiVersion()", consumer)

        qt_params, qt_ret, qt_throws = parse_kotlin_func_signature(kt, "quoteTransfer")
        self.assertEqual(
            qt_params,
            [("amountCents", "kotlin.ULong"), ("availableCents", "kotlin.ULong"), ("currency", "kotlin.String")],
            f"quoteTransfer Kotlin signature changed incompatibly: {qt_params}",
        )
        self.assertEqual(qt_ret, "TransferQuote")
        self.assertTrue(qt_throws)

        fr_params, fr_ret, fr_throws = parse_kotlin_func_signature(kt, "formatReceipt")
        self.assertEqual(fr_params, [("quote", "TransferQuote"), ("reference", "kotlin.String")])
        self.assertEqual(fr_ret, "ReceiptSummary")
        self.assertFalse(fr_throws)

        match = re.search(r"quoteTransfer\(([^)]+)\)", consumer, re.DOTALL)
        self.assertIsNotNone(match, "quoteTransfer call missing in WalletClient.kt")
        named_args = re.findall(r"([A-Za-z0-9_]+)\s*=", match.group(1))
        self.assertEqual(
            named_args,
            [name for name, _ in qt_params],
            f"Kotlin named args {named_args} != generated {[name for name, _ in qt_params]}",
        )

    def test_bindings_include_uniffi_integrity_checks(self):
        kt = GENERATED_KOTLIN.read_text()
        self.assertIn("private fun uniffiCheckContractApiVersion", kt)
        self.assertIn("private fun uniffiCheckApiChecksums", kt)


if __name__ == "__main__":
    unittest.main()
