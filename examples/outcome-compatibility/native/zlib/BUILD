# REAL RELEASES: zlib 1.2.11 (2017) and 1.3.1 (2024), built from the pinned
# release tarballs with the pinned C toolchain under the shared loader name
# libz.so.1, the way a distribution swaps the installed library.
load("//compat:compat.bzl", "abi_compat_test", "c_shared_library")

ZLIB_SRCS = ["adler32.c", "compress.c", "crc32.c", "deflate.c", "gzclose.c", "gzlib.c", "gzread.c",
             "gzwrite.c", "infback.c", "inffast.c", "inflate.c", "inftrees.c", "trees.c", "uncompr.c", "zutil.c"]

# -Dfdopen=fdopen: zlib 1.2.11's zutil.h defines fdopen away on macOS, which
# breaks current SDK headers (fixed upstream in 1.2.12). Harmless elsewhere.
ZLIB_CFLAGS = ["-DHAVE_UNISTD_H", "-DHAVE_STDARG_H", "-Dfdopen=fdopen"]

c_shared_library(
    name = "libz_1_2_11",
    tree = "//tools:zlib_1_2_11",
    srcs = ZLIB_SRCS,
    soname = "libz.so.1",
    cflags = ZLIB_CFLAGS,
)

c_shared_library(
    name = "libz_1_3_1",
    tree = "//tools:zlib_1_3_1",
    srcs = ZLIB_SRCS,
    soname = "libz.so.1",
    cflags = ZLIB_CFLAGS,
)

# Upgrade: a client built against 1.2.11 keeps working with 1.3.1 (exports,
# z_stream / gz_header layout, constants, source compatibility and 5 runtime
# cases including checksums, gzip streams and compressBound).
abi_compat_test(
    name = "upgrade_1_2_11_to_1_3_1",
    previous = "//native/zlib:libz_1_2_11",
    current = "//native/zlib:libz_1_3_1",
    previous_headers = "//tools:zlib_1_2_11",
    current_headers = "//tools:zlib_1_3_1",
    client = "//native/zlib:client",
    spec = "//native/zlib:spec",
)

# Known boundary: a client built against 1.3.1 that uses crc32_combine_gen
# (added in 1.2.12) cannot run where 1.2.11 is installed. The loader rejects it.
abi_compat_test(
    name = "rollback_1_3_1_to_1_2_11",
    previous = "//native/zlib:libz_1_3_1",
    current = "//native/zlib:libz_1_2_11",
    previous_headers = "//tools:zlib_1_3_1",
    current_headers = "//tools:zlib_1_2_11",
    client = "//native/zlib:rollback",
    spec = "//native/zlib:rollback_spec",
    expect_break = [
        "abi.symbol_removed@crc32_combine_gen",
        "abi.symbol_removed@crc32_combine_op",
        "abi.source_incompatible@client.c",
        "abi.runtime.load_failed@combine",
    ],
)

filegroup(name = "client", srcs = ["client/client.c"])
filegroup(name = "rollback", srcs = ["rollback/client.c"])
filegroup(name = "spec", srcs = ["spec.json"])
filegroup(name = "rollback_spec", srcs = ["rollback.json"])
