"""Cross-version Protobuf wire compatibility checks.

Each producer and consumer runs in its own interpreter with only one schema's
generated module on its path, as a deployed service would.
"""
import argparse
import json
import os
import subprocess
import sys

CANONICAL = {"id": "ord-42", "amount_cents": 1999, "skus": ["sku-a", "sku-b"], "status": 2}

# Protobuf scalar types whose encodings can be exchanged without changing
# meaning for the canonical values (protobuf language guide, "Updating").
WIRE_CLASSES = [
    {"int32", "int64", "uint32", "uint64", "bool", "enum"},
    {"sint32", "sint64"},
    {"fixed32", "sfixed32"},
    {"fixed64", "sfixed64"},
    {"string", "bytes"},
    {"float"},
    {"double"},
    {"message"},
    {"group"},
]


def setup(pylib, gen):
    os.environ["PROTOCOL_BUFFERS_PYTHON_IMPLEMENTATION"] = "python"
    sys.path[:0] = [os.path.abspath(gen), os.path.abspath(pylib)]
    import orders_pb2

    return orders_pb2


def find(root, kind, suffix):
    for dirpath, dirnames, filenames in os.walk(root):
        if kind == "dir" and os.path.basename(dirpath) == suffix:
            return dirpath
        for f in filenames:
            if kind == "file" and f == suffix:
                return os.path.join(dirpath, f)
    raise SystemExit(f"missing {suffix} under {root}")


def produce(pylib, gen):
    pb = setup(pylib, gen)
    from google.protobuf.descriptor import FieldDescriptor as F

    msg = pb.Order()
    for field in msg.DESCRIPTOR.fields:
        value = CANONICAL.get(field.name)
        if value is None:
            value = {F.TYPE_STRING: "extra", F.TYPE_BOOL: True, F.TYPE_ENUM: 1}.get(field.type, 7)
            if field.message_type is not None:
                continue
        if field.type == F.TYPE_STRING and not isinstance(value, (str, list)):
            value = str(value)
        if field.type == F.TYPE_STRING and isinstance(value, list):
            pass
        if field.is_repeated:
            getattr(msg, field.name).extend(value if isinstance(value, list) else [value])
        elif isinstance(value, list):
            setattr(msg, field.name, value[0])
        else:
            setattr(msg, field.name, value)
    return msg.SerializeToString(deterministic=True)


def consume(pylib, gen, data):
    pb = setup(pylib, gen)
    msg = pb.Order()
    try:
        msg.ParseFromString(data)
    except Exception as err:  # noqa: BLE001 - report decode failures as data
        return {"ok": False, "error": f"decode: {type(err).__name__}: {err}"}
    mismatches = []
    for name, want in CANONICAL.items():
        if name not in msg.DESCRIPTOR.fields_by_name:
            mismatches.append(f"{name}: field missing")
            continue
        got = getattr(msg, name)
        got = list(got) if isinstance(want, list) else got
        if msg.DESCRIPTOR.fields_by_name[name].type == 9 and not isinstance(want, (str, list)):
            want = str(want)  # same coercion the producer applies to string fields
        if got != want:
            mismatches.append(f"{name}: got {got!r}, want {want!r}")
    forwarded = len(msg.SerializeToString()) == len(data)
    return {"ok": not mismatches, "mismatches": mismatches, "forwards_unknown": forwarded}


def run_self(args, stdin=None):
    out = subprocess.run(
        [sys.executable, "-I", os.path.abspath(__file__), *args],
        input=stdin, capture_output=True, check=True,
    )
    return out.stdout


def type_name(field):
    from google.protobuf.descriptor_pb2 import FieldDescriptorProto as P

    name = P.Type.Name(field.type)[len("TYPE_"):].lower()
    return name


def wire_class(field):
    t = type_name(field)
    for i, cls in enumerate(WIRE_CLASSES):
        if t in cls:
            return i
    return t


def reserved(numbers, ranges, n):
    return any(r.start <= n < r.end for r in ranges)


def diff_descriptors(pylib, old_path, new_path):
    sys.path.insert(0, os.path.abspath(pylib))
    os.environ["PROTOCOL_BUFFERS_PYTHON_IMPLEMENTATION"] = "python"
    from google.protobuf import descriptor_pb2

    def load(path):
        fds = descriptor_pb2.FileDescriptorSet()
        with open(path, "rb") as fh:
            fds.ParseFromString(fh.read())
        msgs, enums, rpcs = {}, {}, {}
        for f in fds.file:
            pkg = f.package
            for m in f.message_type:
                msgs[f"{pkg}.{m.name}"] = m
            for e in f.enum_type:
                enums[f"{pkg}.{e.name}"] = e
            for s in f.service:
                for r in s.method:
                    rpcs[f"{pkg}.{s.name}/{r.name}"] = r
        return msgs, enums, rpcs

    om, oe, orpc = load(old_path)
    nm, ne, nrpc = load(new_path)
    breaks = []
    for name, old in om.items():
        new = nm.get(name)
        if new is None:
            breaks.append(f"message {name} removed")
            continue
        new_by_num = {f.number: f for f in new.field}
        new_by_name = {f.name: f for f in new.field}
        for f in old.field:
            g = new_by_num.get(f.number)
            if g is None:
                if not reserved(None, new.reserved_range, f.number):
                    breaks.append(f"{name}.{f.name} (#{f.number}) deleted without reserving its number")
                moved = new_by_name.get(f.name)
                if moved is not None:
                    breaks.append(f"{name}.{f.name} renumbered #{f.number} -> #{moved.number}")
                continue
            if wire_class(f) != wire_class(g):
                breaks.append(f"{name} field #{f.number} type {type_name(f)} -> {type_name(g)} changes wire encoding")
            elif f.type_name != g.type_name and type_name(f) in ("message", "enum") and type_name(g) == type_name(f):
                breaks.append(f"{name} field #{f.number} type {f.type_name} -> {g.type_name}")
            if (f.label == 3) != (g.label == 3):
                breaks.append(f"{name} field #{f.number} cardinality changed")
    for name, old in oe.items():
        new = ne.get(name)
        if new is None:
            breaks.append(f"enum {name} removed")
            continue
        nums = {v.number for v in new.value}
        for v in old.value:
            if v.number not in nums and not reserved(None, [type("R", (), {"start": r.start, "end": r.end + 1})() for r in new.reserved_range], v.number):
                breaks.append(f"enum {name} value {v.name} (#{v.number}) deleted without reserving")
    for name, old in orpc.items():
        new = nrpc.get(name)
        if new is None:
            breaks.append(f"rpc {name} removed")
        elif (old.input_type, old.output_type) != (new.input_type, new.output_type):
            breaks.append(f"rpc {name} signature changed")
    added = sorted(set(nrpc) - set(orpc)) + sorted(
        f"{m}.{f.name}" for m, n in nm.items() for f in n.field
        if m in om and f.number not in {x.number for x in om[m].field}
    )
    return breaks, added


def check(pylib, root):
    cur_gen, rel_gen = find(root, "dir", "py_current"), find(root, "dir", "py_released")
    cur_desc, rel_desc = find(root, "file", "current.binpb"), find(root, "file", "released.binpb")
    breaks, added = diff_descriptors(pylib, rel_desc, cur_desc)
    new_bytes = run_self(["produce", "--pylib", pylib, "--gen", cur_gen, "--out", "-"])
    old_bytes = run_self(["produce", "--pylib", pylib, "--gen", rel_gen, "--out", "-"])
    matrix = {}
    for label, gen, data in [
        ("new_producer->old_consumer", rel_gen, new_bytes),
        ("old_producer->new_consumer", cur_gen, old_bytes),
        ("new_producer->new_consumer", cur_gen, new_bytes),
    ]:
        matrix[label] = json.loads(run_self(["consume", "--pylib", pylib, "--gen", gen], stdin=data))
    runtime_ok = matrix["new_producer->old_consumer"]["ok"] and matrix["old_producer->new_consumer"]["ok"]
    report = {
        "compatible": not breaks and runtime_ok,
        "descriptor_breaks": breaks,
        "additions": added,
        "runtime": matrix,
        "new_clients_agree": matrix["new_producer->new_consumer"]["ok"],
    }
    print(json.dumps(report, indent=2, sort_keys=True))
    return 0 if report["compatible"] else 1


def main():
    p = argparse.ArgumentParser()
    p.add_argument("mode", choices=["produce", "consume", "check"])
    p.add_argument("--pylib", required=True)
    p.add_argument("--gen")
    p.add_argument("--root")
    p.add_argument("--out")
    a = p.parse_args()
    if a.mode == "produce":
        data = produce(a.pylib, a.gen or find(a.root, "dir", "py_current"))
        if a.out == "-":
            sys.stdout.buffer.write(data)
        else:
            with open(a.out, "wb") as fh:
                fh.write(data)
        return 0
    if a.mode == "consume":
        print(json.dumps(consume(a.pylib, a.gen, sys.stdin.buffer.read())))
        return 0
    return check(a.pylib, a.root)


if __name__ == "__main__":
    sys.exit(main())
