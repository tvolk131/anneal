"""Hermetic UniFFI ABI, C header, symbol table, and live checksum parity checks."""
import ctypes
from pathlib import Path
import re
import struct
import subprocess
import unittest

CORE_LIB_DIR = Path("core_lib")
SWIFT_DIR = Path("swift")
KOTLIN_FILE = Path("kotlin/uniffi/wallet_core/wallet_core.kt")


def find_cdylib() -> Path:
    for name in ("libwallet_core.dylib", "libwallet_core.so"):
        candidate = CORE_LIB_DIR / name
        if candidate.is_file():
            return candidate
    raise FileNotFoundError(f"missing libwallet_core cdylib in {CORE_LIB_DIR}")


def parse_header_symbols(header_text: str) -> set[str]:
    return set(re.findall(r"\b((?:uniffi|ffi)_wallet_core_[A-Za-z0-9_]+)\s*\(", header_text))


def parse_swift_checksums(swift_text: str) -> tuple[int, dict[str, int]]:
    ver = re.search(r"let bindings_contract_version\s*=\s*(\d+)", swift_text)
    if not ver:
        raise AssertionError("bindings_contract_version not found in wallet_core.swift")
    checksums = {
        name: int(val)
        for name, val in re.findall(
            r"if\s*\((uniffi_wallet_core_checksum_[A-Za-z0-9_]+)\(\)\s*!=\s*(\d+)\)",
            swift_text,
        )
    }
    return int(ver.group(1)), checksums


def parse_kotlin_checksums(kotlin_text: str) -> tuple[int, dict[str, int]]:
    ver = re.search(r"val bindings_contract_version\s*=\s*(\d+)", kotlin_text)
    if not ver:
        raise AssertionError("bindings_contract_version not found in wallet_core.kt")
    checksums = {
        name: int(val)
        for name, val in re.findall(
            r"if\s*\(\(lib\.(uniffi_wallet_core_checksum_[A-Za-z0-9_]+)\(\)\s*and\s*0xFFFF\)\s*!=\s*(\d+)\)",
            kotlin_text,
        )
    }
    return int(ver.group(1)), checksums


def parse_kotlin_jna_symbols(kotlin_text: str) -> set[str]:
    return set(re.findall(r"fun\s+((?:uniffi|ffi)_wallet_core_[A-Za-z0-9_]+)\s*\(", kotlin_text))


def exported_symbols(cdylib: Path) -> set[str]:
    # macOS Mach-O prefixes C symbols with '_', Linux ELF does not.
    cmd = ["nm", "-gU", str(cdylib)] if cdylib.suffix == ".dylib" else ["nm", "-D", "--defined-only", str(cdylib)]
    proc = subprocess.run(cmd, capture_output=True, text=True)
    if proc.returncode != 0:
        proc = subprocess.run(["nm", "-g", str(cdylib)], capture_output=True, text=True, check=True)
    syms: set[str] = set()
    for line in proc.stdout.splitlines():
        parts = line.split()
        if len(parts) >= 3 and parts[-2] in {"T", "t", "D", "S"}:
            syms.add(parts[-1].lstrip("_"))
        elif len(parts) >= 2 and parts[-1].lstrip("_").startswith(("uniffi_wallet_core_", "ffi_wallet_core_")):
            syms.add(parts[-1].lstrip("_"))
    return syms


class UniFfiAbiParityTests(unittest.TestCase):
    def test_c_ffi_header_compiles_cleanly_under_c11(self):
        header = SWIFT_DIR / "wallet_coreFFI.h"
        self.assertTrue(header.is_file(), "wallet_coreFFI.h missing")
        proc = subprocess.run(
            [
                "cc",
                "-x",
                "c",
                "-std=c11",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-Wno-unused-command-line-argument",
                "-I",
                str(SWIFT_DIR),
                "-fsyntax-only",
                "-",
            ],
            input='#include "wallet_coreFFI.h"\n',
            capture_output=True,
            text=True,
        )
        self.assertEqual(proc.returncode, 0, f"C11 header check failed:\n{proc.stderr}")

    def test_swift_modulemap_references_generated_header(self):
        modulemap = SWIFT_DIR / "wallet_coreFFI.modulemap"
        self.assertTrue(modulemap.is_file(), "wallet_coreFFI.modulemap missing")
        text = modulemap.read_text()
        self.assertIn("module wallet_coreFFI", text)
        self.assertIn('header "wallet_coreFFI.h"', text)
        self.assertIn("export *", text)

    def test_cdylib_exports_all_swift_and_kotlin_ffi_symbols(self):
        cdylib = find_cdylib()
        header_syms = parse_header_symbols((SWIFT_DIR / "wallet_coreFFI.h").read_text())
        kotlin_syms = parse_kotlin_jna_symbols(KOTLIN_FILE.read_text())
        dylib_syms = exported_symbols(cdylib)

        self.assertGreaterEqual(len(header_syms), 6, "expected UniFFI C header symbols")
        self.assertEqual(
            header_syms,
            kotlin_syms,
            f"Swift C header and Kotlin JNA symbol sets diverged: "
            f"swift_only={sorted(header_syms - kotlin_syms)} kotlin_only={sorted(kotlin_syms - header_syms)}",
        )
        missing = sorted(header_syms - dylib_syms)
        self.assertEqual(missing, [], f"cdylib missing exported UniFFI symbols: {missing}")

    def test_live_cdylib_contract_version_and_checksums_match_swift_and_kotlin(self):
        cdylib = find_cdylib()
        swift_ver, swift_checksums = parse_swift_checksums((SWIFT_DIR / "wallet_core.swift").read_text())
        kotlin_ver, kotlin_checksums = parse_kotlin_checksums(KOTLIN_FILE.read_text())

        self.assertEqual(swift_ver, kotlin_ver, "Swift and Kotlin UniFFI contract versions differ")
        self.assertEqual(swift_checksums, kotlin_checksums, "Swift and Kotlin UniFFI checksums differ")
        self.assertGreaterEqual(len(swift_checksums), 3, "expected at least 3 exported function checksums")

        lib = ctypes.CDLL(str(cdylib.resolve()))
        ver_fn = getattr(lib, "ffi_wallet_core_uniffi_contract_version")
        ver_fn.restype = ctypes.c_uint32
        self.assertEqual(ver_fn(), swift_ver, "live cdylib contract version mismatch")

        for sym, expected in sorted(swift_checksums.items()):
            fn = getattr(lib, sym)
            fn.restype = ctypes.c_uint16
            actual = fn()
            self.assertEqual(actual, expected, f"live cdylib checksum mismatch for {sym}")

    def test_cdylib_install_name_is_relocatable_without_sandbox_paths(self):
        cdylib = find_cdylib()
        if cdylib.suffix != ".dylib":
            # On Linux ELF, verify no Anneal sandbox path leaked into dynamic section.
            data = cdylib.read_bytes()
            self.assertNotIn(b".anneal/local/sandboxes", data)
            return
        data = cdylib.read_bytes()
        magic = struct.unpack_from("<I", data, 0)[0]
        self.assertEqual(magic, 0xFEEDFACF, "expected 64-bit little-endian Mach-O dylib")
        _, _, _, _, ncmds, _, _, _ = struct.unpack_from("<8I", data, 0)
        offset = 32
        install_name = None
        for _ in range(ncmds):
            cmd, cmdsize = struct.unpack_from("<II", data, offset)
            if cmd == 0xD:  # LC_ID_DYLIB
                name_off = struct.unpack_from("<I", data, offset + 8)[0]
                raw = data[offset + name_off : offset + cmdsize]
                install_name = raw.split(b"\x00", 1)[0].decode("utf-8")
                break
            offset += cmdsize
        self.assertEqual(
            install_name,
            "@rpath/libwallet_core.dylib",
            f"Mach-O LC_ID_DYLIB must be relocatable @rpath, got {install_name!r}",
        )


if __name__ == "__main__":
    unittest.main()
