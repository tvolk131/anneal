# Pinned upstream Protobuf tooling, the same pins as examples/contracts-protobuf.
# protoc 34.1: the digest matches the asset digest GitHub publishes for the
# v34.1 release. This pin is for macOS arm64; scripts/next-compatibility/run.py
# swaps in the published digest for other hosts.
http_archive(
    name = "protoc",
    url = "https://github.com/protocolbuffers/protobuf/releases/download/v34.1/protoc-34.1-osx-aarch_64.zip",
    sha256 = "2c7e92b8b578916937df132b3032e2e8e6c170862ecf7a8333094a6f3d03650c",
    out_dir = "protoc",
)

# Pure-Python protobuf runtime 7.34.1 (PyPI sha256), paired with protoc 34.1.
http_archive(
    name = "pyprotobuf",
    url = "https://files.pythonhosted.org/packages/88/95/608f665226bca68b736b79e457fded9a2a38c4f4379a4a7614303d9db3bc/protobuf-7.34.1-py3-none-any.whl",
    sha256 = "bb3812cd53aefea2b028ef42bd780f5b96407247f20c6ef7c679807e9d188f11",
    archive_type = "zip",
    out_dir = "pylib",
)
