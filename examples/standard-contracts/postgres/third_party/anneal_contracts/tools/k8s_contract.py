"""Project rendered Kubernetes manifests onto their deployment-facing contract.

Usage: k8s_contract.py --pyyaml DIR RENDERED.yaml OUT.json

Keeps, per workload: kind, name, replicas, and per container: image, ports,
environment variable names (values are deployment detail), probe paths and
ports, and mounted ConfigMap/Secret names. Services keep their ports and
selectors. Everything else in the chart is dropped, so unrelated chart edits
produce identical bytes. PyYAML is imported from a pinned source tree.
"""

import argparse
import json
import os
import sys

WORKLOADS = {"Deployment", "StatefulSet", "DaemonSet", "Job", "CronJob"}


def import_yaml(root):
    for candidate in (os.path.join(root, "lib"), os.path.join(root, "lib3"), root):
        if os.path.isdir(os.path.join(candidate, "yaml")):
            sys.path.insert(0, os.path.abspath(candidate))
            import yaml  # noqa: PLC0415
            return yaml
    raise SystemExit(f"k8s_contract: no yaml package under {root}")


def probe(p):
    if not p:
        return None
    http = p.get("httpGet") or {}
    tcp = p.get("tcpSocket") or {}
    return {k: v for k, v in {"path": http.get("path"), "port": http.get("port") or tcp.get("port"),
                              "exec": bool(p.get("exec")) or None}.items() if v is not None}


def pod_spec(doc):
    spec = doc.get("spec") or {}
    if doc["kind"] == "CronJob":
        spec = ((spec.get("jobTemplate") or {}).get("spec") or {})
    return ((spec.get("template") or {}).get("spec") or {})


def container(c):
    env = sorted({e["name"] for e in c.get("env") or [] if "name" in e})
    env_from = sorted({(s.get("configMapRef") or s.get("secretRef") or {}).get("name", "") for s in c.get("envFrom") or []} - {""})
    return {k: v for k, v in {
        "name": c.get("name"),
        "image": c.get("image"),
        "ports": sorted(({"port": p.get("containerPort"), "protocol": p.get("protocol", "TCP"), "name": p.get("name")}
                         for p in c.get("ports") or []), key=lambda p: (p["port"] or 0, p["name"] or "")),
        "env": env,
        "env_from": env_from,
        "liveness": probe(c.get("livenessProbe")),
        "readiness": probe(c.get("readinessProbe")),
    }.items() if v not in (None, [], {})}


def project(docs):
    out = {"workloads": {}, "services": {}}
    for doc in docs:
        if not isinstance(doc, dict) or "kind" not in doc:
            continue
        name = (doc.get("metadata") or {}).get("name", "")
        if doc["kind"] in WORKLOADS:
            spec = pod_spec(doc)
            volumes = sorted({(v.get("configMap") or v.get("secret") or {}).get("name") or (v.get("secret") or {}).get("secretName", "")
                              for v in spec.get("volumes") or []} - {""})
            out["workloads"][f"{doc['kind']}/{name}"] = {k: v for k, v in {
                "replicas": (doc.get("spec") or {}).get("replicas"),
                "containers": [container(c) for c in spec.get("containers") or []],
                "init_containers": [container(c) for c in spec.get("initContainers") or []],
                "volumes": volumes,
            }.items() if v not in (None, [], {})}
        elif doc["kind"] == "Service":
            spec = doc.get("spec") or {}
            out["services"][name] = {
                "type": spec.get("type", "ClusterIP"),
                "ports": sorted(({"port": p.get("port"), "target": p.get("targetPort"), "name": p.get("name")}
                                 for p in spec.get("ports") or []), key=lambda p: (p["port"] or 0, str(p["name"]))),
                "selector": spec.get("selector") or {},
            }
    return out


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--pyyaml", required=True)
    ap.add_argument("rendered")
    ap.add_argument("out")
    args = ap.parse_args(argv)
    yaml = import_yaml(args.pyyaml)
    with open(args.rendered, encoding="utf-8") as f:
        docs = list(yaml.safe_load_all(f))
    with open(args.out, "w", encoding="utf-8") as f:
        f.write(json.dumps(project(docs), sort_keys=True, indent=2) + "\n")


if __name__ == "__main__":
    sys.exit(main())
