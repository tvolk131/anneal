#!/usr/bin/env node
/**
 * Multi-replicate perturbation verification harness for `examples/wasm-generator`
 * using the frozen Anneal binary (`target/determinism/anneal`).
 *
 * Stages fresh independent workspace copies and fresh Anneal stores across
 * controlled host perturbations (directory path, copy order, file mtimes,
 * ambient host env vars, wall-clock delay), runs `standard` and `normalized`
 * execution policies, and verifies byte-identical outputs across all cold runs.
 */

import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { performance } from "node:perf_hooks";
import { fileURLToPath } from "node:url";

import { encodeInputFrame, runRestrictedWasmGenerator, sha256Hex } from "./runner.mjs";
import { EXPORT_KIND, OP, VALTYPE, WasmModuleBuilder, encodeF32 } from "./wasm_codec.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "../..");
const DEFAULT_EXAMPLE_DIR = path.join(REPO_ROOT, "examples/wasm-generator");
const DEFAULT_ANNEAL_BIN = path.join(REPO_ROOT, "target/determinism/anneal");

const REPLICATE_SPECS = [
  {
    tag: "rep0-alpha",
    copyOrder: "asc",
    mtimeOffsetSec: 0,
    delayMs: 0,
    env: {
      ANNEAL_DET_PERTURB: "alpha-0",
      TZ: "UTC",
      LANG: "C.UTF-8",
      LC_ALL: "C.UTF-8",
      SOURCE_DATE_EPOCH: "1700000000",
    },
  },
  {
    tag: "rep1-bravo",
    copyOrder: "desc",
    mtimeOffsetSec: 137,
    delayMs: 60,
    env: {
      ANNEAL_DET_PERTURB: "bravo-1",
      TZ: "America/Los_Angeles",
      LANG: "en_US.UTF-8",
      LC_ALL: "en_US.UTF-8",
      SOURCE_DATE_EPOCH: "1712345678",
    },
  },
  {
    tag: "rep2-charlie",
    copyOrder: "rotated",
    mtimeOffsetSec: 509,
    delayMs: 60,
    env: {
      ANNEAL_DET_PERTURB: "charlie-2",
      TZ: "Asia/Tokyo",
      LANG: "C",
      LC_ALL: "C",
      SOURCE_DATE_EPOCH: "1799999999",
    },
  },
];

function sleepMs(ms) {
  if (ms <= 0) return;
  const end = Date.now() + ms;
  while (Date.now() < end) {
    // Busy-wait only for tiny 60ms inter-replicate perturbation delay.
  }
}

function collectFiles(dir, rel = "") {
  const out = [];
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    if (entry.name === ".anneal" || entry.name === ".DS_Store") continue;
    const relPath = rel ? `${rel}/${entry.name}` : entry.name;
    const fullPath = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      out.push(...collectFiles(fullPath, relPath));
    } else if (entry.isFile()) {
      out.push(relPath);
    }
  }
  return out;
}

function stageWorkspace(srcDir, dstDir, copyOrder, mtimeOffsetSec) {
  const files = collectFiles(srcDir).sort();
  let ordered = [...files];
  if (copyOrder === "desc") {
    ordered.reverse();
  } else if (copyOrder === "rotated" && ordered.length > 1) {
    ordered = [...ordered.slice(2), ...ordered.slice(0, 2)];
  }
  const baseEpochSec = 1700000000 + mtimeOffsetSec;
  for (let i = 0; i < ordered.length; i++) {
    const rel = ordered[i];
    const src = path.join(srcDir, rel);
    const dst = path.join(dstDir, rel);
    fs.mkdirSync(path.dirname(dst), { recursive: true });
    fs.copyFileSync(src, dst);
    const t = baseEpochSec + i * 7;
    fs.utimesSync(dst, t, t);
  }
}

function observeRawV8NanBits() {
  const b = new WasmModuleBuilder();
  const t = b.addType([], [VALTYPE.I32]);
  const f = b.addFunction(t, [], [
    OP.F32_CONST,
    ...encodeF32(0.0),
    OP.F32_CONST,
    ...encodeF32(0.0),
    OP.F32_DIV,
    OP.I32_REINTERPRET_F32,
  ]);
  b.addExport("nan_bits", EXPORT_KIND.FUNC, f);
  const inst = new WebAssembly.Instance(new WebAssembly.Module(b.toBytes()), {});
  const bits = inst.exports.nan_bits() >>> 0;
  return `0x${bits.toString(16).padStart(8, "0")}`;
}

function runAnnealBuild({ annealBin, workspaceDir, storeDir, policy, target, outFile, extraEnv }) {
  const env = { ...process.env, ...extraEnv };
  delete env.ANNEAL_REMOTE_CACHE;
  const args = [
    "--workspace-root",
    workspaceDir,
    "--store-dir",
    storeDir,
    "--exec-mode",
    "hermetic",
    "--execution-policy",
    policy,
    "build",
    target,
    "--out",
    outFile,
    "--json",
  ];
  const t0 = performance.now();
  const stdout = execFileSync(annealBin, args, {
    env,
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
  });
  const durationMs = Number((performance.now() - t0).toFixed(2));
  const json = JSON.parse(stdout);
  const outBytes = fs.readFileSync(outFile);
  return {
    durationMs,
    outputBytesLen: outBytes.length,
    outputSha256: sha256Hex(outBytes),
    outputText: outBytes.toString("utf8"),
    annealJson: json,
  };
}

function main() {
  const argv = process.argv.slice(2);
  let annealBin = DEFAULT_ANNEAL_BIN;
  let replicates = 3;
  let jsonOut = null;

  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--anneal" && argv[i + 1]) {
      annealBin = path.resolve(argv[++i]);
    } else if (argv[i] === "--replicates" && argv[i + 1]) {
      replicates = Number.parseInt(argv[++i], 10);
    } else if (argv[i] === "--json-out" && argv[i + 1]) {
      jsonOut = path.resolve(argv[++i]);
    }
  }

  if (!fs.existsSync(annealBin)) {
    throw new Error(`Anneal binary not found: ${annealBin}`);
  }

  const policies = ["standard", "normalized"];
  const targets = [
    { label: "//:generated_schema", ext: "mjs" },
    { label: "//:generated_schema_receipt", ext: "receipt.json" },
    { label: "//:verify_generated", ext: "verify.json" },
  ];

  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), "anneal-wasm-verify-"));
  try {
    const policyResults = {};

    for (const policy of policies) {
      const targetReports = {};
      for (const target of targets) {
        const runs = [];
        for (let r = 0; r < replicates; r++) {
          const spec = REPLICATE_SPECS[r % REPLICATE_SPECS.length];
          if (r > 0) sleepMs(spec.delayMs);
          const repRoot = path.join(
            tmpRoot,
            `${policy}-${target.label.replace(/[^a-z0-9]/gi, "_")}-${spec.tag}-${r}`,
          );
          const wsDir = path.join(repRoot, `ws-${spec.tag}`);
          const storeDir = path.join(repRoot, "store");
          const outFile = path.join(repRoot, `out.${target.ext}`);
          stageWorkspace(DEFAULT_EXAMPLE_DIR, wsDir, spec.copyOrder, spec.mtimeOffsetSec);

          const res = runAnnealBuild({
            annealBin,
            workspaceDir: wsDir,
            storeDir,
            policy,
            target: target.label,
            outFile,
            extraEnv: spec.env,
          });

          const executed = res.annealJson?.summary?.executed ?? res.annealJson?.executed ?? null;
          const cached =
            (res.annealJson?.summary?.local_hits ?? 0) +
            (res.annealJson?.summary?.remote_hits ?? 0);
          assert.ok(
            executed === null || executed >= 1,
            `Expected cold execution for ${policy} ${target.label}, got executed=${executed}`,
          );
          assert.equal(cached, 0, `Expected 0 cache hits for fresh store`);

          runs.push({
            replicate: r,
            tag: spec.tag,
            copy_order: spec.copyOrder,
            mtime_offset_sec: spec.mtimeOffsetSec,
            duration_ms: res.durationMs,
            output_bytes: res.outputBytesLen,
            output_sha256: res.outputSha256,
            executed,
            cached,
          });
        }

        const uniqueHashes = [...new Set(runs.map((x) => x.output_sha256))];
        assert.equal(
          uniqueHashes.length,
          1,
          `Divergence detected for ${policy} ${target.label}: ${uniqueHashes.join(", ")}`,
        );

        const durations = runs.map((x) => x.duration_ms).sort((a, b) => a - b);
        targetReports[target.label] = {
          verdict: "converged",
          replicates: runs.length,
          unique_hash_count: uniqueHashes.length,
          output_sha256: uniqueHashes[0],
          output_bytes: runs[0].output_bytes,
          min_ms: durations[0],
          median_ms: durations[Math.floor(durations.length / 2)],
          max_ms: durations[durations.length - 1],
          runs,
        };
      }
      policyResults[policy] = targetReports;
    }

    // Verify cross-policy equivalence (standard vs normalized outputs must also be identical!).
    const crossPolicyMatch = {};
    for (const target of targets) {
      const stdHash = policyResults.standard[target.label].output_sha256;
      const normHash = policyResults.normalized[target.label].output_sha256;
      assert.equal(
        stdHash,
        normHash,
        `Cross-policy hash mismatch on ${target.label}: standard=${stdHash} normalized=${normHash}`,
      );
      crossPolicyMatch[target.label] = { matched: true, output_sha256: stdHash };
    }

    // Standalone in-process Wasm microbenchmark (validate + instrument + execute, 20 iterations).
    const wasmBytes = fs.readFileSync(
      path.join(DEFAULT_EXAMPLE_DIR, "generators/schema_codegen.wasm"),
    );
    const inputBytes = encodeInputFrame([
      {
        path: "schemas/users.schema",
        bytes: fs.readFileSync(path.join(DEFAULT_EXAMPLE_DIR, "schemas/users.schema")),
      },
      {
        path: "schemas/orders.schema",
        bytes: fs.readFileSync(path.join(DEFAULT_EXAMPLE_DIR, "schemas/orders.schema")),
      },
    ]);
    const inProcTimes = [];
    let sampleReceipt = null;
    for (let i = 0; i < 20; i++) {
      const t0 = performance.now();
      const { receipt } = runRestrictedWasmGenerator({ wasmBytes, inputBytes });
      inProcTimes.push(Number((performance.now() - t0).toFixed(3)));
      sampleReceipt = receipt;
    }
    inProcTimes.sort((a, b) => a - b);

    const report = {
      schema: "anneal.wasm_research.verification.v1",
      host: {
        platform: process.platform,
        arch: process.arch,
        node_version: process.version,
        v8_version: process.versions.v8,
      },
      raw_v8_f32_nan_bits_observed: observeRawV8NanBits(),
      in_process_wasm_benchmark_ms: {
        iterations: inProcTimes.length,
        min_ms: inProcTimes[0],
        median_ms: inProcTimes[Math.floor(inProcTimes.length / 2)],
        max_ms: inProcTimes[inProcTimes.length - 1],
      },
      sample_receipt: sampleReceipt,
      anneal_policies: policyResults,
      cross_policy_match: crossPolicyMatch,
    };

    const rendered = JSON.stringify(report, null, 2) + "\n";
    if (jsonOut) {
      fs.mkdirSync(path.dirname(jsonOut), { recursive: true });
      fs.writeFileSync(jsonOut, rendered, "utf8");
    }
    process.stdout.write(rendered);
  } finally {
    fs.rmSync(tmpRoot, { recursive: true, force: true });
  }
}

main();
