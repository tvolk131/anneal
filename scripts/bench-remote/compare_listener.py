"""Compare authenticated loopback request latency with one fresh connection per request."""

from __future__ import annotations

import argparse
import hashlib
import http.client
import json
import platform
import statistics
import tempfile
import time
from pathlib import Path

from bench_remote import Bench


def measure(binary: Path, count: int) -> dict:
    payload = b"anneal-remote-hit" * 256
    path = "/blobs/" + hashlib.sha256(payload).hexdigest()
    samples = {"GET": [], "HEAD": []}
    with tempfile.TemporaryDirectory(prefix="anneal-listener-") as temp:
        bench = Bench(binary, Path(temp), "smoke", False)
        try:
            bench.start_server()
            address = bench.url.removeprefix("http://")
            headers = {"Authorization": f"Bearer {bench.token}"}
            for method in ["PUT"] + ["GET", "HEAD"] * count:
                start = time.perf_counter_ns()
                connection = http.client.HTTPConnection(address, timeout=5)
                try:
                    connection.request(method, path, payload if method == "PUT" else None, headers)
                    response = connection.getresponse()
                    body = response.read()
                    if not 200 <= response.status < 300:
                        raise RuntimeError(f"{method} failed with HTTP {response.status}")
                    if method == "GET" and body != payload:
                        raise RuntimeError("GET returned incorrect bytes")
                    if method == "HEAD" and (body or response.getheader("Content-Length") != str(len(payload))):
                        raise RuntimeError("HEAD returned incorrect size or body")
                finally:
                    connection.close()
                if method in samples:
                    samples[method].append(round((time.perf_counter_ns() - start) / 1e6, 4))
        finally:
            bench.stop_server()
    return {
        "sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        "samples_ms": samples,
        "median_ms": {k: round(statistics.median(v), 4) for k, v in samples.items()},
    }


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--before", required=True, type=Path)
    parser.add_argument("--after", required=True, type=Path)
    parser.add_argument("--count", default=40, type=int)
    parser.add_argument("--json-out", type=Path)
    args = parser.parse_args()
    if not 1 <= args.count <= 1000:
        parser.error("--count must be between 1 and 1000")
    result = {"platform": platform.system(), "arch": platform.machine(), "transport": "loopback",
              "before": measure(args.before.resolve(), args.count),
              "after": measure(args.after.resolve(), args.count)}
    if args.json_out:
        args.json_out.write_text(json.dumps(result, indent=2) + "\n")
    for label in ("before", "after"):
        print(label, result[label]["median_ms"])


if __name__ == "__main__":
    main()
