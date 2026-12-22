"""Pure correctness gate for field-distributed cache evidence.

Evaluates a recorded evidence document (live run or replay from
docs/benchmarks/field-distributed.json) and returns failure strings. No
Docker, network or anneal binary is needed, so the same function gates the
live deployment, the offline replay and the unit tests.
"""

from __future__ import annotations

import functools
import hashlib
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "bench-remote"))
from bench_remote import PROFILES, expected_bytes, workspace_files  # noqa: E402


@functools.lru_cache(maxsize=None)
def _expected_sha(profile: str, edit: int) -> tuple:
    n, shared, unique = PROFILES[profile]
    exp = expected_bytes(workspace_files(n, shared, unique, edit), n)
    return tuple(sorted((k, hashlib.sha256(v).hexdigest()) for k, v in exp.items()))


def expected_sha(profile: str, edit: int) -> dict[str, str]:
    return dict(_expected_sha(profile, edit))


class Gate:
    def __init__(self, evidence: dict):
        self.ev = evidence
        self.profile = evidence["profile"]
        self.n = PROFILES[self.profile][0]
        self.total = self.n + 1
        self.failures: list[str] = []
        self.steps = {s["role"]: s for s in evidence.get("steps", [])}

    def check(self, label, actual, expected) -> None:
        if actual != expected:
            self.failures.append(f"{label}: expected {expected!r}, got {actual!r}")

    def step(self, role: str) -> dict:
        s = self.steps.get(role)
        if s is None:
            self.failures.append(f"missing step {role}")
            return {"summary": {}, "remote_stats": {}, "exit": None}
        return s

    def counts(self, role: str, executed=None, remote=None, local=None) -> dict:
        s = self.step(role)
        summ = s.get("summary") or {}
        self.check(f"{role} exit", s.get("exit"), 0)
        if executed is not None:
            self.check(f"{role} executed", summ.get("executed"), executed)
        if remote is not None:
            self.check(f"{role} remote_hits", summ.get("remote_hits"), remote)
        if local is not None:
            self.check(f"{role} local_hits", summ.get("local_hits"), local)
        return s

    def rs(self, role: str) -> dict:
        return self.step(role).get("remote_stats") or {}

    def oracle(self, role: str, edit: int) -> None:
        s = self.step(role)
        out = s.get("outputs")
        if not out:
            self.failures.append(f"{role}: no verified outputs")
            return
        for f in s.get("local_failures") or []:
            self.failures.append(f"{role} local: {f}")
        self.check(f"{role} bytes vs independent expectation", out.get("file_sha256"),
                   expected_sha(self.profile, edit))
        oracle = self.steps.get(f"oracle-v{edit}", {}).get("outputs") or {}
        self.check(f"{role} bytes vs clean oracle", out.get("file_sha256"), oracle.get("file_sha256"))
        self.check(f"{role} artifact digests vs clean oracle", out.get("artifact_digests"),
                   oracle.get("artifact_digests"))
        self.check(f"{role} tree artifacts", out.get("tree_count"), self.n)

    # -------------------------------------------------------------- topology

    def topology(self) -> None:
        ids = self.ev.get("identities") or {}
        if self.ev.get("deployment") == "multi-host":
            # Real machines: namespace inodes may collide across kernels and hosts
            # legitimately have default routes. Require distinct hosts instead.
            hosts = {v.get("hostname") for v in ids.values()}
            if len(hosts) < 3:
                self.failures.append(f"multi-host deployment needs >=3 distinct hosts, got {len(hosts)}")
            return
        if len(ids) < 6:
            self.failures.append(f"expected >=6 role containers, got {len(ids)}")
        for kind in ("net", "mnt", "pid", "uts"):
            vals = [v["namespaces"].get(kind) for v in ids.values()]
            self.check(f"distinct {kind} namespaces", len(set(vals)), len(vals))
        for role, v in ids.items():
            self.check(f"{role} has no default route (internal network)", v.get("default_route"), False)
        nets = self.ev.get("networks") or {}
        for name, net in nets.items():
            self.check(f"network {name} internal", net.get("internal"), True)
            self.check(f"network {name} driver", net.get("driver"), "bridge")
        for role, c in (self.ev.get("containers") or {}).items():
            self.check(f"{role} published ports", c.get("published_ports"), [])
            if role == "cache":
                self.check("cache server privileged", c.get("privileged"), False)
                self.check("cache server read-only rootfs", c.get("read_only_rootfs"), True)
        ifaces = (ids.get("oracle") or {}).get("interfaces") or []
        self.check("oracle has no ethernet interface", [i for i in ifaces if i.startswith(("eth", "veth"))], [])
        for role, v in ids.items():
            if role != "oracle" and "eth0" not in (v.get("interfaces") or []):
                self.failures.append(f"{role} has no eth0 on its bridge network")

    # ------------------------------------------------------------- scenarios

    def run(self) -> list[str]:
        t, n = self.total, self.n
        self.topology()
        self.counts("oracle-v0", t, 0, 0)
        self.counts("oracle-v1", t, 0, 0)
        self.oracle("oracle-v0", 0)
        self.oracle("oracle-v1", 1)

        self.counts("ci-producer", t, 0, 0)
        self.check("ci-producer uploads", self.rs("ci-producer").get("uploads"), t)
        self.counts("dev1-consumer", 0, t, 0)
        self.check("dev1-consumer uploads", self.rs("dev1-consumer").get("uploads"), 0)
        self.check("dev1-consumer bytes_uploaded", self.rs("dev1-consumer").get("bytes_uploaded"), 0)
        if not (self.rs("dev1-consumer").get("bytes_downloaded") or 0) > 0:
            self.failures.append("dev1-consumer downloaded no bytes")
        self.oracle("dev1-consumer", 0)
        ss = self.ev.get("server_stats") or {}
        self.check("read-only consumer left server objects unchanged",
                   (ss.get("after_ro_consumer") or {}).get("objects"),
                   (ss.get("before_ro_consumer") or {}).get("objects"))
        self.counts("dev1-local-rerun", 0, 0, t)

        fans = [r for r in self.steps if r.startswith("fanout-")]
        if len(fans) < 2:
            self.failures.append(f"expected >=2 concurrent fan-out consumers, got {len(fans)}")
        for r in fans:
            self.counts(r, 0, t, 0)
            self.check(f"{r} uploads", self.rs(r).get("uploads"), 0)
            self.oracle(r, 0)

        self.counts("dev1-edit-publish", 2, 0, t - 2)
        self.check("dev1-edit-publish uploads", self.rs("dev1-edit-publish").get("uploads"), 2)
        self.oracle("dev1-edit-publish", 1)
        self.counts("dev2-consumer", 0, t, 0)
        self.check("dev2-consumer uploads", self.rs("dev2-consumer").get("uploads"), 0)
        self.oracle("dev2-consumer", 1)

        for role in ("intruder-wrong-token", "dev2-empty-token", "offnet-unreachable"):
            self.counts(role, t, 0, 0)
            self.check(f"{role} lookup errors", self.rs(role).get("errors"), t)
            self.check(f"{role} bytes_downloaded", self.rs(role).get("bytes_downloaded"), 0)
            self.oracle(role, 0)
        self.counts("dev2-other-namespace", t, 0, 0)
        self.check("dev2-other-namespace misses", self.rs("dev2-other-namespace").get("misses"), t)
        self.check("dev2-other-namespace errors", self.rs("dev2-other-namespace").get("errors") or 0, 0)
        self.oracle("dev2-other-namespace", 0)

        self.validation()
        self.tamper()
        self.probes()
        budget = self.ev.get("budget") or {}
        if not budget.get("peak_bytes", 0) <= budget.get("limit_bytes", 0):
            self.failures.append(f"scratch budget exceeded: {budget}")
        return self.failures

    def validation(self) -> None:
        self.check("validation producer reproducibility exit", self.step("val-ci-reproducibility").get("exit"), 0)
        self.counts("val-ci-signed-publish", 1, 0, 0)
        self.check("signed publish evidence_uploads", self.rs("val-ci-signed-publish").get("evidence_uploads"), 1)
        for role, expect in (("val-positive-trusted-key", 1), ("val-negative-wrong-key", 0),
                             ("val-negative-import-disabled", 0), ("val-negative-unsigned", 0)):
            s = self.counts(role, remote=expect)
            self.check(f"{role} validations_imported", (s.get("remote_stats") or {}).get("validations_imported"),
                       expect)
            if not ((s.get("remote_stats") or {}).get("bytes_downloaded") or 0) > 0:
                self.failures.append(f"{role}: record not actually retrieved over the network")
            rerun = self.step(f"{role}-local-rerun")
            self.check(f"{role} local validated hits", (rerun.get("summary") or {}).get("local_hits"), expect)
        self.check("unsigned replay exit", self.step("val-rogue-reproducibility").get("exit"), 0)
        self.counts("val-rogue-unsigned-publish", 1, 0, 0)
        self.check("unsigned publish evidence_uploads",
                   self.rs("val-rogue-unsigned-publish").get("evidence_uploads"), 1)

    def tamper(self) -> None:
        tam = self.ev.get("tamper") or {}
        if not tam.get("tampered"):
            self.failures.append("tamper control corrupted no stored blob")
        s = self.counts("tamper-consumer")
        summ = s.get("summary") or {}
        if not (summ.get("executed") or 0) >= 1:
            self.failures.append("tamper-consumer accepted a corrupt blob as a hit (executed 0)")
        self.check("tamper-consumer remote+executed", (summ.get("remote_hits") or 0) + (summ.get("executed") or 0),
                   self.total)
        self.oracle("tamper-consumer", 0)

    def probes(self) -> None:
        probes = {p["target"]: p for p in self.ev.get("probes") or []}
        for label in ("bridge", "loopback"):
            p = probes.get(label)
            if not p:
                self.failures.append(f"missing {label} latency probe")
                continue
            self.check(f"{label} probe errors", p.get("errors"), [])
            for neg, v in (p.get("negatives") or {}).items():
                self.check(f"{label} {neg} status", v.get("status"), 401)
                if v.get("leaked_payload"):
                    self.failures.append(f"{label} {neg} leaked payload")


def evaluate(evidence: dict) -> list[str]:
    return Gate(evidence).run()
