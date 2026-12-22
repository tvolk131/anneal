import http.client
import os
import socket


class UnixHTTP(http.client.HTTPConnection):
    def __init__(self, path):
        super().__init__("localhost", timeout=2.0)
        self._path = path

    def connect(self):
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(self.timeout)
        sock.connect(self._path)
        self.sock = sock


conn = UnixHTTP(os.environ["KV_SOCKET"])
payload = b"hello-from-fixture"
conn.request(
    "POST",
    "/kv/welcome",
    body=payload,
    headers={"Content-Length": str(len(payload))},
)
resp = conn.getresponse()
assert resp.status == 200 and resp.read() == b"stored"
conn.close()
