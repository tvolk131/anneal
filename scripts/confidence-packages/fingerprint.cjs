// Fingerprint the dependency graph a Node package resolves, independent of
// the on-disk layout (pnpm isolated or hoisted, npm flat or nested).
//
//   node fingerprint.cjs write [member ...]   write expected.json
//   node fingerprint.cjs check [member ...]   compare with expected.json
//   node fingerprint.cjs print [member ...]   print to stdout
//
// Each reachable package is keyed `name@version` and hashed over every file
// in its real directory except nested node_modules. Members are extra
// project directories (workspace packages) whose dependencies are followed.
'use strict';
const fs = require('fs');
const path = require('path');
const crypto = require('crypto');

const root = process.cwd();

function hashDir(dir) {
  const hash = crypto.createHash('sha256');
  const walk = (rel) => {
    const entries = fs.readdirSync(path.join(dir, rel), { withFileTypes: true })
      .map((e) => e.name)
      .sort();
    for (const name of entries) {
      if (name === 'node_modules') continue;
      const child = rel ? `${rel}/${name}` : name;
      const full = path.join(dir, child);
      const stat = fs.lstatSync(full);
      if (stat.isSymbolicLink()) {
        hash.update(`l ${child}\0${fs.readlinkSync(full)}\0`);
      } else if (stat.isDirectory()) {
        walk(child);
      } else {
        hash.update(`f ${child}\0`);
        hash.update(fs.readFileSync(full));
        hash.update('\0');
      }
    }
  };
  walk('');
  return hash.digest('hex').slice(0, 16);
}

// Node's directory lookup, bounded by the project root.
function resolve(from, name) {
  let dir = from;
  for (;;) {
    const candidate = path.join(dir, 'node_modules', name);
    if (fs.existsSync(path.join(candidate, 'package.json'))) return fs.realpathSync(candidate);
    if (path.relative(root, dir) === '' || dir === path.dirname(dir)) return null;
    dir = path.dirname(dir);
  }
}

function fingerprint(members) {
  const out = {};
  const seen = new Set();
  const follow = (dir, manifest, includeDev) => {
    const groups = ['dependencies', 'optionalDependencies', 'peerDependencies'];
    if (includeDev) groups.push('devDependencies');
    for (const group of groups) {
      for (const name of Object.keys(manifest[group] || {}).sort()) {
        const real = resolve(dir, name);
        if (real === null) {
          if (group === 'dependencies' || group === 'devDependencies') {
            out[`${name}@MISSING`] = 'missing';
          }
          continue;
        }
        if (seen.has(real)) continue;
        seen.add(real);
        const pkg = JSON.parse(fs.readFileSync(path.join(real, 'package.json'), 'utf8'));
        out[`${pkg.name}@${pkg.version}`] = hashDir(real);
        follow(real, pkg, false);
      }
    }
  };
  for (const member of ['.', ...members]) {
    const dir = path.resolve(root, member);
    follow(dir, JSON.parse(fs.readFileSync(path.join(dir, 'package.json'), 'utf8')), true);
  }
  return Object.fromEntries(Object.entries(out).sort(([a], [b]) => (a < b ? -1 : 1)));
}

const [mode, ...members] = process.argv.slice(2);
const actual = fingerprint(members);
if (mode === 'write') {
  fs.writeFileSync(path.join(root, 'expected.json'), `${JSON.stringify(actual, null, 1)}\n`);
} else if (mode === 'check') {
  const expected = JSON.parse(fs.readFileSync(path.join(root, 'expected.json'), 'utf8'));
  const keys = [...new Set([...Object.keys(expected), ...Object.keys(actual)])].sort();
  const diff = keys.filter((k) => expected[k] !== actual[k]);
  for (const k of diff) console.error(`fingerprint mismatch ${k}: native ${expected[k]} anneal ${actual[k]}`);
  if (diff.length) process.exit(1);
  console.log(`fingerprint ok: ${keys.length} packages`);
} else if (mode === 'print') {
  console.log(JSON.stringify(actual, null, 1));
} else {
  console.error('usage: node fingerprint.cjs write|check|print [member ...]');
  process.exit(2);
}
