"""FIXTURE: an old service built against billing SDK 1.0. It writes invoices,
reads stored wire bytes and prints JSON for the recorded cases."""
import base64
import json
import sys

from billing.v1 import billing_pb2

# An invoice as a 1.0 writer stored it (wire bytes, base64).
STORED = "CghpbnYtMTAwMRIEYWNtZRoNCgZ3aWRnZXQQAxjiCRoMCgVnaXptbxABGOcHIAEqA0VVUg=="


def make():
    inv = billing_pb2.Invoice(id="inv", customer="acme", status=billing_pb2.STATUS_PAID, currency="EUR")
    inv.items.add(sku="widget", quantity=2, unit_cents=500)
    return inv


def total(inv):
    return sum(i.quantity * i.unit_cents for i in inv.items)


cmd = sys.argv[1]
if cmd == "write":
    print(base64.b64encode(make().SerializeToString(deterministic=True)).decode())
elif cmd == "read":
    inv = billing_pb2.Invoice.FromString(base64.b64decode(STORED))
    print(json.dumps({"id": inv.id, "customer": inv.customer, "total": total(inv),
                      "status": billing_pb2.Status.Name(inv.status), "currency": inv.currency}, sort_keys=True))
elif cmd == "statuses":
    print(json.dumps({n: billing_pb2.Status.Value(n) for n in ("STATUS_OPEN", "STATUS_PAID")}, sort_keys=True))
else:
    sys.exit("unknown command " + cmd)
