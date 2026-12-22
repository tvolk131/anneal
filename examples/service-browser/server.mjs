import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';

const stateDir = process.env.ANNEAL_SERVICE_STATE_DIR;
if (!stateDir) {
  throw new Error('ANNEAL_SERVICE_STATE_DIR must be set');
}
const countFile = path.join(stateDir, 'count.txt');

function readCount() {
  if (!fs.existsSync(countFile)) return 0;
  return Number.parseInt(fs.readFileSync(countFile, 'utf8').trim(), 10) || 0;
}

function writeCount(n) {
  fs.writeFileSync(countFile, String(n), 'utf8');
}

const server = http.createServer((req, res) => {
  if (req.method === 'GET' && req.url === '/healthz') {
    res.writeHead(200, { 'Content-Type': 'text/plain' });
    res.end('ok');
    return;
  }
  if (req.method === 'GET' && req.url === '/') {
    const count = readCount();
    res.writeHead(200, { 'Content-Type': 'text/html; charset=utf-8' });
    res.end(`<!doctype html>
<html>
  <head><meta charset="utf-8"><title>Anneal Browser Example</title></head>
  <body>
    <h1>Counter</h1>
    <p id="count">${count}</p>
    <button id="inc" type="button">Increment</button>
    <script>
      document.getElementById('inc').addEventListener('click', async () => {
        const res = await fetch('/api/increment', { method: 'POST' });
        const data = await res.json();
        document.getElementById('count').textContent = String(data.count);
      });
    </script>
  </body>
</html>`);
    return;
  }
  if (req.method === 'POST' && req.url === '/api/increment') {
    const next = readCount() + 1;
    writeCount(next);
    res.writeHead(200, { 'Content-Type': 'application/json' });
    res.end(JSON.stringify({ count: next }));
    return;
  }
  res.writeHead(404);
  res.end('not found');
});

server.listen(18080, '127.0.0.1', () => {
  console.log('web listening on http://127.0.0.1:18080');
});
