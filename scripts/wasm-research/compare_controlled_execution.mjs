#!/usr/bin/env node
/**
 * Reproducible correctness, performance, and cross-platform comparison harness
 * for Anneal's controlled-execution research track.
 *
 * Compares:
 * 1. Restricted pure-Wasm generator (`api_contract_codegen.wasm` under Node/V8
 *    validator + fuel/depth instrumentor + zero-import VM sandbox).
 * 2. Independent portable C99 native reference (`api_contract_codegen.c`).
 * 3. Anneal sealed builds under `standard`, `normalized`, and optional strict
 *    `hermit` (Linux x86_64 with pinned ANNEAL_HERMIT_BIN/SHA256; honest
 *    fail-closed `unsupported` status everywhere else).
 *
 * Also supports `--compare <reportA.json> <reportB.json>` to verify cross-platform
 * digest, fuel, and call-depth identity across hosts (e.g. darwin/arm64 vs
 * linux/x86_64 or linux/arm64).
 */

import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { performance } from "node:perf_hooks";
import { fileURLToPath } from "node:url";

import { buildApiGeneratorWasm } from "./build_api_generator.mjs";
import { buildSchemaGeneratorWasm } from "./build_schema_generator.mjs";
import {
  encodeInputFrame,
  executePreparedWasmGenerator,
  prepareRestrictedWasmGenerator,
  runRestrictedWasmGenerator,
  sha256Hex,
} from "./runner.mjs";
import { EXPORT_KIND, OP, VALTYPE, WasmModuleBuilder, encodeF32 } from "./wasm_codec.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "../..");
const EXAMPLE_DIR = path.join(REPO_ROOT, "examples/wasm-generator");
const DEFAULT_ANNEAL_BIN = path.join(REPO_ROOT, "target/assurance/anneal");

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
    // Tiny inter-replicate perturbation delay only (<= 60ms).
  }
}

function summarizeMs(values) {
  const sorted = [...values].sort((a, b) => a - b);
  const p95Idx = Math.min(sorted.length - 1, Math.floor(sorted.length * 0.95));
  return {
    iterations: sorted.length,
    min_ms: Number(sorted[0].toFixed(3)),
    median_ms: Number(sorted[Math.floor(sorted.length / 2)].toFixed(3)),
    p95_ms: Number(sorted[p95Idx].toFixed(3)),
    max_ms: Number(sorted[sorted.length - 1].toFixed(3)),
  };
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

/**
 * Deterministically generate a realistic multi-service API contract corpus of
 * configurable size (`serviceCount` services, `routesPerService` routes each).
 */
export function generateSyntheticApiCorpus(serviceCount, routesPerService) {
  const enc = new TextEncoder();
  const entries = [];
  const methods = ["GET", "POST", "PUT", "PATCH", "DELETE"];
  const auths = ["none", "bearer", "admin"];

  for (let s = 0; s < serviceCount; s++) {
    const svc = `svc_${String(s).padStart(2, "0")}`;
    const lines = [
      `# Synthetic service contract ${svc}`,
      `service ${svc} ${(s % 4) + 1} /api/v${(s % 3) + 1}/${svc}`,
      `enum State_${s} DRAFT ACTIVE PAUSED ARCHIVED`,
      `type Item_${s}`,
      `  field id u64 required`,
      `  field label string required`,
      `  field state State_${s} required`,
      `  field count u32 required`,
      `  field note string optional`,
      `type Envelope_${s}`,
      `  field primary Item_${s} required`,
      `  field ref_item ${s === 0 ? `Item_0` : `svc_00.Item_0`} required`,
      `  field checksum bytes optional`,
      `  field enabled bool required`,
      `  field delta i64 required`,
    ];
    for (let r = 0; r < routesPerService; r++) {
      const m = methods[r % methods.length];
      const sub = r % 2 === 0 ? `/items_${r}` : `/items_${r}/:item_id/part_${r % 3}`;
      const req = m === "GET" || m === "DELETE" ? "none" : `Item_${s}`;
      const resp = m === "DELETE" ? "none" : `Envelope_${s}`;
      const auth = auths[(s + r) % auths.length];
      const rate = 30 + ((s * 17 + r * 29) % 500);
      lines.push(`route ${m} ${sub} op_${r} ${req} ${resp} ${auth} ${rate}`);
    }
    entries.push({
      path: `contracts/${svc}.api`,
      bytes: enc.encode(lines.join("\n") + "\n"),
    });
  }
  return entries;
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

function runAnnealBuild({
  annealBin,
  workspaceDir,
  storeDir,
  policy,
  target,
  outFile,
  extraEnv,
  requireEnforced,
}) {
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
  ];
  if (requireEnforced) args.push("--require-enforced");
  args.push("build", target, "--out", outFile, "--json");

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
    annealJson: json,
  };
}

function runAnnealExplainTrust({ annealBin, workspaceDir, storeDir, target }) {
  const env = { ...process.env };
  delete env.ANNEAL_REMOTE_CACHE;
  const stdout = execFileSync(
    annealBin,
    [
      "--workspace-root",
      workspaceDir,
      "--store-dir",
      storeDir,
      "explain",
      target,
      "--trust",
      "--json",
    ],
    {
      env,
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    },
  );
  return JSON.parse(stdout);
}

function compareReports(reportPathA, reportPathB) {
  const a = JSON.parse(fs.readFileSync(reportPathA, "utf8"));
  const b = JSON.parse(fs.readFileSync(reportPathB, "utf8"));
  const mismatches = [];

  const checkEq = (field, va, vb) => {
    if (va !== vb) {
      mismatches.push({ field, a: va, b: vb });
    }
  };

  checkEq("reproducible_wasm.schema_codegen.sha256", a.reproducible_wasm.schema_codegen.sha256, b.reproducible_wasm.schema_codegen.sha256);
  checkEq("reproducible_wasm.api_contract_codegen.sha256", a.reproducible_wasm.api_contract_codegen.sha256, b.reproducible_wasm.api_contract_codegen.sha256);
  checkEq("reproducible_wasm.api_contract_codegen.instrumented_sha256", a.reproducible_wasm.api_contract_codegen.instrumented_sha256, b.reproducible_wasm.api_contract_codegen.instrumented_sha256);

  const scaleSummary = {};
  for (const scaleName of Object.keys(a.workload_benchmarks)) {
    const sa = a.workload_benchmarks[scaleName];
    const sb = b.workload_benchmarks[scaleName];
    if (!sb) {
      mismatches.push({ field: `workload_benchmarks.${scaleName}`, a: "present", b: "missing" });
      continue;
    }
    checkEq(`workload_benchmarks.${scaleName}.input_sha256`, sa.input_sha256, sb.input_sha256);
    checkEq(`workload_benchmarks.${scaleName}.output_sha256`, sa.output_sha256, sb.output_sha256);
    checkEq(`workload_benchmarks.${scaleName}.output_bytes`, sa.output_bytes, sb.output_bytes);
    checkEq(`workload_benchmarks.${scaleName}.wasm_fuel_used`, sa.wasm_fuel_used, sb.wasm_fuel_used);
    checkEq(`workload_benchmarks.${scaleName}.wasm_peak_call_depth`, sa.wasm_peak_call_depth, sb.wasm_peak_call_depth);
    scaleSummary[scaleName] = {
      output_sha256_match: sa.output_sha256 === sb.output_sha256,
      fuel_match: sa.wasm_fuel_used === sb.wasm_fuel_used,
      host_a_wasm_cold_ms: sa.wasm_cold.median_ms,
      host_b_wasm_cold_ms: sb.wasm_cold.median_ms,
      host_a_wasm_warm_ms: sa.wasm_warm.median_ms,
      host_b_wasm_warm_ms: sb.wasm_warm.median_ms,
      host_a_native_direct_ms: sa.native_direct.median_ms,
      host_b_native_direct_ms: sb.native_direct.median_ms,
    };
  }

  for (const policy of ["standard", "normalized"]) {
    for (const target of Object.keys(a.anneal_replay[policy])) {
      const ta = a.anneal_replay[policy][target];
      const tb = b.anneal_replay[policy]?.[target];
      if (!tb) {
        mismatches.push({ field: `anneal_replay.${policy}.${target}`, a: "present", b: "missing" });
        continue;
      }
      checkEq(`anneal_replay.${policy}.${target}.output_sha256`, ta.output_sha256, tb.output_sha256);
    }
  }

  // If either report exercised Hermit, confirm its output matched standard/normalized Wasm & Native!
  for (const [label, rep] of [["host_a", a], ["host_b", b]]) {
    if (rep.hermit_native?.status === "supported") {
      const hSha = rep.hermit_native.target_report.output_sha256;
      const wSha = a.anneal_replay.standard["//:generated_api_wasm"].output_sha256;
      checkEq(`${label}.hermit_vs_wasm_output_sha256`, hSha, wSha);
    }
  }

  const diffReport = {
    schema: "anneal.controlled_execution.cross_platform_diff.v1",
    host_a: a.host,
    host_b: b.host,
    all_deterministic_invariants_matched: mismatches.length === 0,
    mismatch_count: mismatches.length,
    mismatches,
    raw_v8_f32_nan_bits: {
      host_a: a.raw_v8_f32_nan_bits_observed,
      host_b: b.raw_v8_f32_nan_bits_observed,
      diverged_across_hosts: a.raw_v8_f32_nan_bits_observed !== b.raw_v8_f32_nan_bits_observed,
    },
    hermit_status: {
      host_a: a.hermit_native?.status ?? "unknown",
      host_b: b.hermit_native?.status ?? "unknown",
    },
    workload_comparison: scaleSummary,
  };

  process.stdout.write(JSON.stringify(diffReport, null, 2) + "\n");
  if (mismatches.length > 0) {
    process.exit(1);
  }
}

function main() {
  const argv = process.argv.slice(2);
  let annealBin = DEFAULT_ANNEAL_BIN;
  let replicates = 3;
  let benchIters = 15;
  let jsonOut = null;
  let requireEnforced = false;
  let includeHermit = true;
  let requireHermit = false;
  let comparePair = null;

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--anneal" && argv[i + 1]) {
      annealBin = path.resolve(argv[++i]);
    } else if (arg === "--replicates" && argv[i + 1]) {
      replicates = Number.parseInt(argv[++i], 10);
    } else if (arg === "--bench-iters" && argv[i + 1]) {
      benchIters = Number.parseInt(argv[++i], 10);
    } else if (arg === "--json-out" && argv[i + 1]) {
      jsonOut = path.resolve(argv[++i]);
    } else if (arg === "--require-enforced") {
      requireEnforced = true;
    } else if (arg === "--skip-hermit") {
      includeHermit = false;
    } else if (arg === "--require-hermit") {
      requireHermit = true;
      includeHermit = true;
    } else if (arg === "--compare" && argv[i + 1] && argv[i + 2]) {
      comparePair = [path.resolve(argv[++i]), path.resolve(argv[++i])];
    } else {
      throw new Error(`Unknown or incomplete argument: ${arg}`);
    }
  }

  if (comparePair) {
    compareReports(comparePair[0], comparePair[1]);
    return;
  }

  if (!Number.isInteger(replicates) || replicates < 1 || replicates > 10) {
    throw new Error(`--replicates must be in [1, 10] (got ${replicates})`);
  }
  if (!Number.isInteger(benchIters) || benchIters < 1 || benchIters > 100) {
    throw new Error(`--bench-iters must be in [1, 100] (got ${benchIters})`);
  }
  if (!fs.existsSync(annealBin)) {
    throw new Error(`Anneal binary not found: ${annealBin}`);
  }

  // 1. Verify reproducible Wasm builds match checked-in binaries byte-for-byte.
  const builtSchemaWasm = buildSchemaGeneratorWasm();
  const diskSchemaWasm = fs.readFileSync(path.join(EXAMPLE_DIR, "generators/schema_codegen.wasm"));
  assert.equal(sha256Hex(builtSchemaWasm), sha256Hex(diskSchemaWasm), "schema_codegen.wasm mismatch");

  const builtApiWasm = buildApiGeneratorWasm();
  const diskApiWasm = fs.readFileSync(path.join(EXAMPLE_DIR, "generators/api_contract_codegen.wasm"));
  assert.equal(sha256Hex(builtApiWasm), sha256Hex(diskApiWasm), "api_contract_codegen.wasm mismatch");

  const apiPolicy = {
    maxMemoryPages: 16,
    fuelLimit: 50_000_000n,
    maxCallDepth: 64,
  };
  const preparedApiWasm = prepareRestrictedWasmGenerator(diskApiWasm, apiPolicy);

  // Bounded temporary directory for compiled C99 binary, benchmark frames, and Anneal stores.
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), "anneal-ctrl-exec-"));
  try {
    // 2. Compile independent C99 native reference binary.
    const nativeSrc = path.join(EXAMPLE_DIR, "native/api_contract_codegen.c");
    const nativeBin = path.join(tmpRoot, "api_contract_codegen_native");
    const ccStart = performance.now();
    execFileSync("cc", ["-O2", "-std=c99", "-Wall", "-Wextra", "-Werror", nativeSrc, "-o", nativeBin], {
      stdio: ["ignore", "pipe", "pipe"],
    });
    const ccCompileMs = Number((performance.now() - ccStart).toFixed(2));
    const ccVersion = execFileSync("cc", ["--version"], { encoding: "utf8" }).split("\n")[0].trim();

    // 3. Multi-scale correctness & direct performance comparison (Wasm cold, Wasm warm, Native C99).
    const checkedInEntries = [
      "api/users.api",
      "api/orders.api",
      "api/catalog.api",
      "api/billing.api",
      "api/auth.api",
    ].map((rel) => ({
      path: rel,
      bytes: fs.readFileSync(path.join(EXAMPLE_DIR, rel)),
    }));

    const workloads = [
      { name: "small_checked_in", entries: checkedInEntries },
      { name: "medium_18svc_108rte", entries: generateSyntheticApiCorpus(18, 6) },
      { name: "large_48svc_384rte", entries: generateSyntheticApiCorpus(48, 8) },
    ];

    const workloadBenchmarks = {};
    for (const wl of workloads) {
      const frame = encodeInputFrame(wl.entries);
      // Also verify order invariance by encoding reversed entry order!
      const revFrame = encodeInputFrame([...wl.entries].reverse());
      assert.deepEqual(frame, revFrame, `Frame encoding not order-invariant for ${wl.name}`);

      const frameFile = path.join(tmpRoot, `${wl.name}.frame.bin`);
      const nativeOutFile = path.join(tmpRoot, `${wl.name}.native.mjs`);
      fs.writeFileSync(frameFile, frame);

      // Wasm cold benchmark (full validate + instrument + compile + isolated VM exec)
      const wasmColdTimes = [];
      let coldOutBytes = null;
      let coldReceipt = null;
      for (let i = 0; i < benchIters; i++) {
        const t0 = performance.now();
        const res = runRestrictedWasmGenerator({
          wasmBytes: diskApiWasm,
          inputBytes: frame,
          policy: apiPolicy,
          maxInputBytes: 200_000,
          maxOutputBytes: 524_288,
        });
        wasmColdTimes.push(performance.now() - t0);
        if (coldOutBytes === null) {
          coldOutBytes = res.outputBytes;
          coldReceipt = res.receipt;
        } else {
          assert.equal(res.receipt.output_sha256, coldReceipt.output_sha256);
          assert.equal(res.receipt.fuel_used, coldReceipt.fuel_used);
        }
      }

      // Wasm warm benchmark (pre-validated & pre-compiled module, fresh VM context & Instance each run)
      const wasmWarmTimes = [];
      for (let i = 0; i < benchIters; i++) {
        const t0 = performance.now();
        const res = executePreparedWasmGenerator(preparedApiWasm, {
          inputBytes: frame,
          maxInputBytes: 200_000,
          maxOutputBytes: 524_288,
        });
        wasmWarmTimes.push(performance.now() - t0);
        assert.equal(res.receipt.output_sha256, coldReceipt.output_sha256);
        assert.equal(res.receipt.fuel_used, coldReceipt.fuel_used);
      }

      // Native C99 direct subprocess execution benchmark
      const nativeTimes = [];
      let nativeSha = null;
      let nativeLen = 0;
      for (let i = 0; i < benchIters; i++) {
        const t0 = performance.now();
        execFileSync(nativeBin, ["--raw-input", frameFile, "--out", nativeOutFile], {
          stdio: ["ignore", "pipe", "pipe"],
        });
        nativeTimes.push(performance.now() - t0);
        const nb = fs.readFileSync(nativeOutFile);
        const sha = sha256Hex(nb);
        if (nativeSha === null) {
          nativeSha = sha;
          nativeLen = nb.length;
        } else {
          assert.equal(sha, nativeSha);
        }
      }

      assert.equal(
        coldReceipt.output_sha256,
        nativeSha,
        `Byte divergence between Wasm and C99 native on ${wl.name}: wasm=${coldReceipt.output_sha256} native=${nativeSha}`,
      );
      assert.equal(coldReceipt.output_bytes, nativeLen);

      const wasmColdStats = summarizeMs(wasmColdTimes);
      const wasmWarmStats = summarizeMs(wasmWarmTimes);
      const nativeStats = summarizeMs(nativeTimes);

      workloadBenchmarks[wl.name] = {
        file_count: wl.entries.length,
        input_bytes: frame.length,
        input_sha256: coldReceipt.input_sha256,
        output_bytes: coldReceipt.output_bytes,
        output_sha256: coldReceipt.output_sha256,
        wasm_native_byte_identical: true,
        wasm_fuel_used: coldReceipt.fuel_used,
        wasm_peak_call_depth: coldReceipt.peak_call_depth,
        wasm_cold: wasmColdStats,
        wasm_warm: wasmWarmStats,
        native_direct: nativeStats,
        ratio_wasm_cold_vs_native_direct: Number(
          (wasmColdStats.median_ms / Math.max(nativeStats.median_ms, 0.001)).toFixed(2),
        ),
        ratio_wasm_warm_vs_native_direct: Number(
          (wasmWarmStats.median_ms / Math.max(nativeStats.median_ms, 0.001)).toFixed(2),
        ),
      };
    }

    // 4. End-to-end Anneal cold perturbation replay across `standard` & `normalized`.
    const annealTargets = [
      { label: "//:generated_api_wasm", ext: "wasm.mjs" },
      { label: "//:generated_api_wasm_receipt", ext: "wasm.receipt.json" },
      { label: "//:generated_api_native", ext: "native.mjs" },
      { label: "//:verify_api_contract", ext: "verify.json" },
    ];

    const annealReplay = {};
    let assuranceObservation = null;

    for (const policy of ["standard", "normalized"]) {
      const targetReports = {};
      for (const target of annealTargets) {
        const runs = [];
        for (let r = 0; r < replicates; r++) {
          const spec = REPLICATE_SPECS[r % REPLICATE_SPECS.length];
          if (r > 0) sleepMs(spec.delayMs);
          const repRoot = path.join(
            tmpRoot,
            `anneal-${policy}-${target.label.replace(/[^a-z0-9]/gi, "_")}-${r}`,
          );
          const wsDir = path.join(repRoot, `ws-${spec.tag}`);
          const storeDir = path.join(repRoot, "store");
          const outFile = path.join(repRoot, `out.${target.ext}`);
          stageWorkspace(EXAMPLE_DIR, wsDir, spec.copyOrder, spec.mtimeOffsetSec);

          const res = runAnnealBuild({
            annealBin,
            workspaceDir: wsDir,
            storeDir,
            policy,
            target: target.label,
            outFile,
            extraEnv: spec.env,
            requireEnforced,
          });

          const executed = res.annealJson?.summary?.executed ?? null;
          const cached =
            (res.annealJson?.summary?.local_hits ?? 0) +
            (res.annealJson?.summary?.remote_hits ?? 0);
          assert.ok(executed === null || executed >= 1, `Expected cold execution for ${policy} ${target.label}`);
          assert.equal(cached, 0, `Expected 0 cache hits in fresh store`);

          // Capture honest cache-assurance status on verify_api_contract once (standard policy, rep 0).
          if (policy === "standard" && target.label === "//:verify_api_contract" && r === 0) {
            const explain = runAnnealExplainTrust({
              annealBin,
              workspaceDir: wsDir,
              storeDir,
              target: target.label,
            });
            const actionsTrust = (explain.actions || []).map((act) => {
              const assurance = act.trust?.assurance ?? "unknown";
              // Critical invariant: no external tool (Node/Wasm or native C99) may claim `controlled`!
              assert.notEqual(
                assurance,
                "controlled",
                `External tool action ${act.name} must NOT claim controlled assurance grade`,
              );
              return {
                name: act.name,
                policy: act.policy,
                assurance,
                execution_policy: act.trust?.execution_policy,
                isolation: act.trust?.isolation,
                sandbox_grade: act.trust?.provenance?.grade,
              };
            });
            assuranceObservation = {
              target: target.label,
              any_action_claimed_controlled: false,
              actions: actionsTrust,
            };
          }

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
          // Reclaim per-replicate temp storage immediately to stay bounded.
          fs.rmSync(repRoot, { recursive: true, force: true });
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
      annealReplay[policy] = targetReports;
    }

    // Assert cross-policy and Wasm-vs-Native equivalence in Anneal replay.
    const wasmStdSha = annealReplay.standard["//:generated_api_wasm"].output_sha256;
    const wasmNormSha = annealReplay.normalized["//:generated_api_wasm"].output_sha256;
    const natStdSha = annealReplay.standard["//:generated_api_native"].output_sha256;
    const natNormSha = annealReplay.normalized["//:generated_api_native"].output_sha256;
    assert.equal(wasmStdSha, wasmNormSha, "Wasm standard != normalized");
    assert.equal(natStdSha, natNormSha, "Native standard != normalized");
    assert.equal(wasmStdSha, natStdSha, "Anneal Wasm != Anneal Native");

    // 5. Optional strict Hermit replay for native `//:generated_api_native` with honest unsupported status.
    let hermitNative;
    const isLinuxX64 = process.platform === "linux" && process.arch === "x64";
    const hermitConfigured = Boolean(
      process.env.ANNEAL_HERMIT_BIN && process.env.ANNEAL_HERMIT_SHA256,
    );

    if (!includeHermit) {
      hermitNative = {
        status: "skipped",
        host: `${process.platform}/${process.arch}`,
        reason: "Skipped explicitly via --skip-hermit.",
      };
    } else if (!isLinuxX64 || !hermitConfigured) {
      const reason = !isLinuxX64
        ? `Strict Hermit requires native Linux x86_64 with pinned ANNEAL_HERMIT_BIN and ANNEAL_HERMIT_SHA256 (current host: ${process.platform}/${process.arch}); no emulation or silent fallback.`
        : "Host is Linux x86_64, but ANNEAL_HERMIT_BIN and ANNEAL_HERMIT_SHA256 are not set (see docs/hermit.md and scripts/hermit/install-nix.sh); no silent fallback.";

      // Empirically probe Anneal CLI fail-closed refusal for `--execution-policy hermit`.
      const probeRoot = path.join(tmpRoot, "hermit-probe");
      const probeWs = path.join(probeRoot, "ws");
      const probeStore = path.join(probeRoot, "store");
      const probeOut = path.join(probeRoot, "out.mjs");
      stageWorkspace(EXAMPLE_DIR, probeWs, "asc", 0);
      const probeEnv = { ...process.env };
      delete probeEnv.ANNEAL_REMOTE_CACHE;
      const probe = spawnSync(
        annealBin,
        [
          "--workspace-root",
          probeWs,
          "--store-dir",
          probeStore,
          "--exec-mode",
          "hermetic",
          "--execution-policy",
          "hermit",
          "build",
          "//:generated_api_native",
          "--out",
          probeOut,
        ],
        { env: probeEnv, encoding: "utf8" },
      );
      fs.rmSync(probeRoot, { recursive: true, force: true });

      assert.notEqual(
        probe.status,
        0,
        "Expected Anneal --execution-policy hermit to fail closed when unsupported/unconfigured",
      );
      const stderrExcerpt = (probe.stderr || probe.stdout || "")
        .trim()
        .split("\n")
        .slice(0, 4)
        .join(" | ");

      hermitNative = {
        status: "unsupported",
        supported_platform_required: "linux/x86_64",
        host: `${process.platform}/${process.arch}`,
        hermit_env_configured: hermitConfigured,
        reason,
        fail_closed_probe: {
          exited_nonzero: probe.status !== 0,
          exit_code: probe.status,
          stderr_excerpt: stderrExcerpt,
        },
      };
      if (requireHermit) {
        throw new Error(`--require-hermit set, but Hermit is unsupported: ${reason}`);
      }
    } else {
      // Supported Linux x86_64 host with pinned ANNEAL_HERMIT_BIN + ANNEAL_HERMIT_SHA256!
      const hermitRuns = [];
      let hermitExplain = null;
      for (let r = 0; r < replicates; r++) {
        const spec = REPLICATE_SPECS[r % REPLICATE_SPECS.length];
        if (r > 0) sleepMs(spec.delayMs);
        const repRoot = path.join(tmpRoot, `anneal-hermit-native-${r}`);
        const wsDir = path.join(repRoot, `ws-${spec.tag}`);
        const storeDir = path.join(repRoot, "store");
        const outFile = path.join(repRoot, "out.native.mjs");
        stageWorkspace(EXAMPLE_DIR, wsDir, spec.copyOrder, spec.mtimeOffsetSec);

        const res = runAnnealBuild({
          annealBin,
          workspaceDir: wsDir,
          storeDir,
          policy: "hermit",
          target: "//:generated_api_native",
          outFile,
          extraEnv: spec.env,
          requireEnforced,
        });

        const executed = res.annealJson?.summary?.executed ?? null;
        const cached =
          (res.annealJson?.summary?.local_hits ?? 0) +
          (res.annealJson?.summary?.remote_hits ?? 0);
        assert.ok(executed === null || executed >= 1);
        assert.equal(cached, 0, "Hermit runs must remain non-cacheable (0 cache hits)");

        if (r === 0) {
          const ex = runAnnealExplainTrust({
            annealBin,
            workspaceDir: wsDir,
            storeDir,
            target: "//:generated_api_native",
          });
          hermitExplain = (ex.actions || []).map((act) => {
            assert.notEqual(
              act.trust?.assurance,
              "controlled",
              `Hermit action ${act.name} must NOT claim controlled assurance grade`,
            );
            return {
              name: act.name,
              policy: act.policy,
              assurance: act.trust?.assurance,
              execution_policy: act.trust?.execution_policy,
              sandbox_grade: act.trust?.provenance?.grade,
            };
          });
        }

        hermitRuns.push({
          replicate: r,
          tag: spec.tag,
          duration_ms: res.durationMs,
          output_bytes: res.outputBytesLen,
          output_sha256: res.outputSha256,
          executed,
          cached,
        });
        fs.rmSync(repRoot, { recursive: true, force: true });
      }

      const uniqueHashes = [...new Set(hermitRuns.map((x) => x.output_sha256))];
      assert.equal(uniqueHashes.length, 1, `Hermit native runs diverged: ${uniqueHashes.join(", ")}`);
      assert.equal(uniqueHashes[0], wasmStdSha, "Hermit native output != Wasm output");
      const durations = hermitRuns.map((x) => x.duration_ms).sort((a, b) => a - b);
      const medianMs = durations[Math.floor(durations.length / 2)];
      const normNatMedian = annealReplay.normalized["//:generated_api_native"].median_ms;
      const normWasmMedian = annealReplay.normalized["//:generated_api_wasm"].median_ms;

      hermitNative = {
        status: "supported",
        host: `${process.platform}/${process.arch}`,
        hermit_bin_sha256: process.env.ANNEAL_HERMIT_SHA256,
        require_enforced: requireEnforced,
        matches_wasm_and_normalized_native: true,
        overhead_vs_normalized_native: Number((medianMs / Math.max(normNatMedian, 0.01)).toFixed(2)),
        overhead_vs_normalized_wasm: Number((medianMs / Math.max(normWasmMedian, 0.01)).toFixed(2)),
        assurance_actions: hermitExplain,
        target_report: {
          verdict: "converged",
          replicates: hermitRuns.length,
          unique_hash_count: uniqueHashes.length,
          output_sha256: uniqueHashes[0],
          output_bytes: hermitRuns[0].output_bytes,
          min_ms: durations[0],
          median_ms: medianMs,
          max_ms: durations[durations.length - 1],
          runs: hermitRuns,
        },
      };
    }

    const report = {
      schema: "anneal.controlled_execution.comparison.v1",
      host: {
        platform: process.platform,
        arch: process.arch,
        node_version: process.version,
        v8_version: process.versions.v8,
        cc_version: ccVersion,
        require_enforced: requireEnforced,
      },
      raw_v8_f32_nan_bits_observed: observeRawV8NanBits(),
      reproducible_wasm: {
        schema_codegen: {
          bytes: diskSchemaWasm.length,
          sha256: sha256Hex(diskSchemaWasm),
          matches_builder: true,
        },
        api_contract_codegen: {
          bytes: diskApiWasm.length,
          sha256: preparedApiWasm.moduleSha256,
          instrumented_sha256: preparedApiWasm.instrumentedSha256,
          instructions_validated: preparedApiWasm.stats.instructionsValidated,
          loops_instrumented: preparedApiWasm.stats.loopsInstrumented,
          straight_line_checkpoints: preparedApiWasm.stats.straightLineCheckpoints,
          matches_builder: true,
        },
      },
      native_reference_compile: {
        source: "examples/wasm-generator/native/api_contract_codegen.c",
        flags: "-O2 -std=c99 -Wall -Wextra -Werror",
        compile_ms: ccCompileMs,
      },
      workload_benchmarks: workloadBenchmarks,
      anneal_replay: annealReplay,
      cross_implementation_and_policy_match: {
        matched: true,
        output_sha256: wasmStdSha,
      },
      cache_assurance_observation: assuranceObservation,
      hermit_native: hermitNative,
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

const thisFile = fileURLToPath(import.meta.url);
if (process.argv[1] && path.resolve(process.argv[1]) === path.resolve(thisFile)) {
  main();
}
