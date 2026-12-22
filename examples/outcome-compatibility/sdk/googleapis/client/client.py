"""An old client built against googleapis-common-protos 1.56: builds a rich
google.rpc.Status, round-trips it over the wire and prints JSON."""
import json, sys
from google.protobuf import any_pb2, json_format
from google.rpc import code_pb2, error_details_pb2, status_pb2

def build():
    br = error_details_pb2.BadRequest(field_violations=[
        error_details_pb2.BadRequest.FieldViolation(field="email", description="malformed")])
    info = error_details_pb2.ErrorInfo(reason="QUOTA", domain="example.com", metadata={"tier": "free"})
    st = status_pb2.Status(code=code_pb2.INVALID_ARGUMENT, message="bad request")
    for d in (br, info):
        a = any_pb2.Any(); a.Pack(d); st.details.append(a)
    return st

cmd = sys.argv[1]
if cmd == "roundtrip":
    wire = build().SerializeToString(deterministic=True)
    back = status_pb2.Status.FromString(wire)
    print(json.dumps({"bytes": len(wire), "status": json_format.MessageToDict(back)}, sort_keys=True))
elif cmd == "codes":
    print(json.dumps({n: code_pb2.Code.Value(n) for n in ("OK", "NOT_FOUND", "UNAVAILABLE")}, sort_keys=True))
