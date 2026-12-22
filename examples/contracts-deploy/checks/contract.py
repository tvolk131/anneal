"""Compare app requirements and release contents with the deployment contract.

Usage: contract.py {env|port|asset} requirements.json deploy-contract.json release.tar
Prints TAP; exits non-zero on any mismatch.
"""

import json
import sys
import tarfile


def container(contract, name):
    for dep in contract["deployments"]:
        for c in dep["containers"]:
            if c["name"] == name:
                return c
    raise SystemExit(f"not ok 1 - no rendered container named {name!r}")


def check_env(req, c, _contract, _tar):
    missing = sorted(set(req["required_env"]) - set(c["env"]))
    return [f"required env {name} is not set on container {c['name']}" for name in missing]


def check_port(req, c, contract, _tar):
    want = req["listen_port"]
    errors = []
    ports = {p["containerPort"]: p["name"] for p in c["ports"]}
    names = {p["name"]: p["containerPort"] for p in c["ports"]}
    if want not in ports:
        errors.append(f"app listens on {want} but containerPorts are {sorted(ports)}")
    if c["listen_flag"] is not None and c["listen_flag"] != want:
        errors.append(f"container --port={c['listen_flag']} but app requires {want}")
    for svc in contract["services"]:
        for p in svc["ports"]:
            if p["name"] != "http":
                continue
            target = p["targetPort"]
            resolved = names.get(target) if isinstance(target, str) else int(target)
            if resolved != want:
                errors.append(f"service {svc['name']} port {p['port']} targets {target!r} -> {resolved}, not {want}")
    if not any(p["name"] == "http" for svc in contract["services"] for p in svc["ports"]):
        errors.append("no rendered Service exposes an http port")
    return errors


def release_entries(path):
    with tarfile.open(path) as tar:
        names = set()
        for member in tar.getmembers():
            name = member.name.lstrip("./")
            if name.startswith("release/"):
                name = name[len("release/"):]
            if member.isfile():
                names.add(name)
    return names


def check_asset(req, c, _contract, tar):
    files = release_entries(tar)
    errors = [f"app requires release asset {a} but release.tar omits it" for a in req["release_assets"] if a not in files]
    for ref in c["release_refs"]:
        present = any(f.startswith(ref) for f in files) if ref.endswith("/") else ref in files
        if not present:
            errors.append(f"deployment references /release/{ref} but release.tar omits it")
    return errors


CHECKS = {"env": check_env, "port": check_port, "asset": check_asset}


def main(kind, req_path, contract_path, tar_path):
    with open(req_path, encoding="utf-8") as fh:
        req = json.load(fh)
    with open(contract_path, encoding="utf-8") as fh:
        contract = json.load(fh)
    c = container(contract, req["container"])
    errors = CHECKS[kind](req, c, contract, tar_path)
    print("1..1")
    if errors:
        for e in errors:
            print(f"# {e}")
        print(f"not ok 1 - {kind} contract")
        return 1
    print(f"ok 1 - {kind} contract")
    return 0


if __name__ == "__main__":
    sys.exit(main(*sys.argv[1:]))
