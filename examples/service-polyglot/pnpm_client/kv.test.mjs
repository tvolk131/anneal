import assert from 'node:assert/strict';
import http from 'node:http';
import test from 'node:test';

function request(socketPath, method, path, body = null) {
  return new Promise((resolve, reject) => {
    const headers = body ? { 'Content-Length': Buffer.byteLength(body) } : {};
    const req = http.request({ socketPath, method, path, headers }, (res) => {
      let data = '';
      res.setEncoding('utf8');
      res.on('data', (chunk) => {
        data += chunk;
      });
      res.on('end', () => resolve({ status: res.statusCode, body: data }));
    });
    req.on('error', reject);
    if (body) req.write(body);
    req.end();
  });
}

test('pnpm_workspace test talks to seeded Rust service with fresh state', async () => {
  const sock = process.env.KV_SOCKET;
  assert.ok(sock, 'KV_SOCKET must be set by //server:kv');

  const seeded = await request(sock, 'GET', '/kv/welcome');
  assert.equal(seeded.status, 200);
  assert.equal(seeded.body, 'hello-from-fixture');

  const missing = await request(sock, 'GET', '/kv/pnpm-ephemeral');
  assert.equal(missing.status, 404);

  const stored = await request(sock, 'POST', '/kv/pnpm-ephemeral', 'pnpm-value');
  assert.equal(stored.status, 200);
  assert.equal(stored.body, 'stored');

  const fetched = await request(sock, 'GET', '/kv/pnpm-ephemeral');
  assert.equal(fetched.status, 200);
  assert.equal(fetched.body, 'pnpm-value');
});
