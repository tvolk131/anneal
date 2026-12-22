// Observe ordinary Node filesystem and child process calls before loading the
// target. Each process keeps its own APIs. Data never widens sandbox inputs.
const fs = require('node:fs');
const path = require('node:path');
const cp = require('node:child_process');
const mod = require('node:module');
const root = process.cwd();
const seen = new Set();
const write = fs.writeSync;
function emit(kind, value) {
  if (typeof value !== 'string' || seen.size > 2048) return;
  if (kind === 'read' || kind === 'write') {
    value = path.relative(root, path.resolve(value));
    if (value === '..' || value.startsWith('../')) return;
  }
  if (!value || value.length > 256 || seen.has(kind + ':' + value)) return;
  if (seen.size === 2048) [kind, value] = ['truncated', 'yes'];
  seen.add(kind + ':' + value);
  write(2, '\nANNEAL_OBSERVE ' + JSON.stringify([kind, value]) + '\n');
}
function observe(obj, name, callback) {
  const original = obj[name];
  if (!original) return;
  obj[name] = new Proxy(original, { apply(fn, receiver, args) {
    callback(...args);
    return Reflect.apply(fn, receiver, args);
  }});
}
for (const names of [['readFile','exists','stat','access','createReadStream'], ['writeFile','appendFile','unlink','mkdir','createWriteStream']]) {
  const kind = names[0] === 'readFile' ? 'read' : 'write';
  for (const name of names) {
    for (const [obj, key] of [[fs, name], [fs, name+'Sync'], [fs.promises, name]]) {
      observe(obj, key, f => emit(kind, f));
    }
  }
}
for (const name of ['spawn','spawnSync','execFile','execFileSync']) {
  observe(cp, name, tool => typeof tool === 'string' && emit('tool', path.basename(tool)));
}
for (const name of ['exec','execSync']) observe(cp, name, () => emit('tool','sh'));
process.env = new Proxy(process.env, { get(env, key) {
  emit('env', key);
  return env[key];
}});
mod.syncBuiltinESMExports();
emit('started','node');
process.argv[1] = path.resolve(process.argv[1]);
emit('read',process.argv[1]);
mod.runMain();
