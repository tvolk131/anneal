"""Reduce rendered Kubernetes manifests to the deployment-facing contract.

Usage: summarize.py RENDERED.yaml OUT.json

Every document is parsed with PyYAML (safe loader). Only fields the app
contract depends on are kept, so unrelated chart edits produce identical
bytes and downstream checks are cut off.
"""

import json
import os
import sys

RELEASE_ROOT = "/release/"


def import_yaml():
    for root, dirs, files in os.walk("."):
        if os.path.basename(root) == "lib" and os.path.isfile(os.path.join(root, "yaml", "__init__.py")):
            sys.path.insert(0, os.path.abspath(root))
            import yaml  # noqa: PLC0415

            return yaml
        dirs[:] = [d for d in dirs if not d.startswith(".")]
    raise SystemExit("pinned PyYAML lib/yaml not staged")


def release_refs(args):
    refs = set()
    flags = {}
    for arg in args:
        if arg.startswith("--") and "=" in arg:
            key, value = arg[2:].split("=", 1)
            flags[key] = value
            if value.startswith(RELEASE_ROOT):
                refs.add(value[len(RELEASE_ROOT):].rstrip("/") + ("/" if key.endswith("-path") else ""))
    # podinfo reads --config from --config-path.
    if "config" in flags and flags.get("config-path", "").startswith(RELEASE_ROOT):
        base = flags["config-path"][len(RELEASE_ROOT):].strip("/")
        refs.discard(base + "/")
        refs.add(f"{base}/{flags['config']}".lstrip("/"))
    return sorted(refs), flags


def main(rendered, out):
    yaml = import_yaml()
    with open(rendered, encoding="utf-8") as fh:
        docs = [d for d in yaml.safe_load_all(fh) if d]
    deployments = []
    services = []
    for doc in docs:
        kind = doc.get("kind")
        meta = doc.get("metadata", {})
        if kind == "Deployment":
            containers = []
            for c in doc["spec"]["template"]["spec"].get("containers", []):
                args = [str(a) for a in c.get("command", []) + c.get("args", [])]
                refs, flags = release_refs(args)
                containers.append({
                    "name": c["name"],
                    "env": sorted(e["name"] for e in c.get("env") or []),
                    "ports": sorted(
                        ({"name": p.get("name", ""), "containerPort": int(p["containerPort"])} for p in c.get("ports") or []),
                        key=lambda p: (p["containerPort"], p["name"]),
                    ),
                    "listen_flag": int(flags["port"]) if "port" in flags else None,
                    "release_refs": refs,
                })
            deployments.append({"name": meta["name"], "containers": sorted(containers, key=lambda c: c["name"])})
        elif kind == "Service":
            services.append({
                "name": meta["name"],
                "ports": sorted(
                    ({"name": p.get("name", ""), "port": int(p["port"]), "targetPort": p.get("targetPort", p["port"])} for p in doc["spec"].get("ports", [])),
                    key=lambda p: (p["port"], str(p["targetPort"])),
                ),
            })
    summary = {
        "deployments": sorted(deployments, key=lambda d: d["name"]),
        "services": sorted(services, key=lambda s: s["name"]),
    }
    with open(out, "w", encoding="utf-8") as fh:
        json.dump(summary, fh, indent=2, sort_keys=True)
        fh.write("\n")


if __name__ == "__main__":
    main(*sys.argv[1:])
