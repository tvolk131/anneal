# Hash-pinned published releases. Every digest was checked against the bytes
# served at the URL; PyPI digests equal the sha256 PyPI publishes.

# protoc 34.1 (GitHub release asset digest). macOS arm64 pin;
# scripts/outcome-compatibility/run.py swaps in the published digest for other hosts.
http_archive(
    name = "protoc",
    url = "https://github.com/protocolbuffers/protobuf/releases/download/v34.1/protoc-34.1-osx-aarch_64.zip",
    sha256 = "2c7e92b8b578916937df132b3032e2e8e6c170862ecf7a8333094a6f3d03650c",
    out_dir = "protoc",
)

# Python protobuf runtimes: 3.20.3 (the last 3.x line, 2022) and 7.34.1.
http_archive(
    name = "protobuf_3_20_3",
    url = "https://files.pythonhosted.org/packages/8d/14/619e24a4c70df2901e1f4dbc50a6291eb63a759172558df326347dce1f0d/protobuf-3.20.3-py2.py3-none-any.whl",
    sha256 = "a7ca6d488aa8ff7f329d4c545b2dbad8ac31464f1d8b1c87ad1346717731e4db",
    archive_type = "zip",
    out_dir = "protobuf_3_20_3",
)

http_archive(
    name = "protobuf_7_34_1",
    url = "https://files.pythonhosted.org/packages/88/95/608f665226bca68b736b79e457fded9a2a38c4f4379a4a7614303d9db3bc/protobuf-7.34.1-py3-none-any.whl",
    sha256 = "bb3812cd53aefea2b028ef42bd780f5b96407247f20c6ef7c679807e9d188f11",
    archive_type = "zip",
    out_dir = "protobuf_7_34_1",
)

# Generated SDK: googleapis-common-protos (protoc-generated google.rpc, google.type, ...).
http_archive(
    name = "googleapis_1_56_4",
    url = "https://files.pythonhosted.org/packages/e2/fd/d9efa2085bd762fba3a637eb3e36d76d72eb6e083d170aeaca65a75f1f9c/googleapis_common_protos-1.56.4-py2.py3-none-any.whl",
    sha256 = "8eb2cbc91b69feaf23e32452a7ae60e791e09967d81d4fcc7fc388182d1bd394",
    archive_type = "zip",
    out_dir = "googleapis_1_56_4",
)

http_archive(
    name = "googleapis_1_76_0",
    url = "https://files.pythonhosted.org/packages/05/6d/78dc67a9e779e594b49bf62604034d3a6aa428a55afc729cafda4b7333e1/googleapis_common_protos-1.76.0-py3-none-any.whl",
    sha256 = "59e13344a9f3651aa201a03e2bee815a3bf43a4baf1f9ff8a9b62a840ce25fac",
    archive_type = "zip",
    out_dir = "googleapis_1_76_0",
)

# Native ABI: zlib source releases. 1.2.11 is served from zlib.net/fossils
# (the GitHub release has no tarball asset); 1.3.1 is the GitHub release asset.
http_archive(
    name = "zlib_1_2_11",
    url = "https://zlib.net/fossils/zlib-1.2.11.tar.gz",
    sha256 = "c3e5e9fdd5004dcb542feda5ee4f0ff0744628baf8ed2dd5d66f8ca1197cb1a1",
    strip_prefix = "zlib-1.2.11",
    out_dir = "zlib_1_2_11",
)

http_archive(
    name = "zlib_1_3_1",
    url = "https://github.com/madler/zlib/releases/download/v1.3.1/zlib-1.3.1.tar.gz",
    sha256 = "9a93b2b7dfdac77ceba5a558a580e74667dd6fede4585b91eefb60f03b72df23",
    strip_prefix = "zlib-1.3.1",
    out_dir = "zlib_1_3_1",
)

# Configuration format: postgresql.conf.sample shipped by PostgreSQL 12.22
# (tag REL_12_22). The current release is the pinned postgres toolchain.
http_file(
    name = "pg12_conf_sample",
    url = "https://raw.githubusercontent.com/postgres/postgres/498f30a8b7025a2a7bd3715acc1d1692122ba542/src/backend/utils/misc/postgresql.conf.sample",
    sha256 = "ce0cfae58dd8d21a535ff0cad895337ba0ac708837bf4f27688fe1cceb0d86e5",
    out = "postgresql.conf.sample",
)
