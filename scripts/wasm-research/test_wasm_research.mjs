#!/usr/bin/env node
/**
 * Comprehensive offline unit and adversarial negative test suite for the
 * restricted deterministic WebAssembly generator prototype.
 *
 * Uses only Node.js built-in modules (`node:test`, `node:assert/strict`, `node:fs`).
 * Zero network access, zero external packages, zero root manifest changes.
 */

import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath, pathToFileURL } from "node:url";

import { buildApiGeneratorWasm } from "./build_api_generator.mjs";
import { buildSchemaGeneratorWasm } from "./build_schema_generator.mjs";
import { generateSyntheticApiCorpus } from "./compare_controlled_execution.mjs";
import {
  WasmExecutionError,
  encodeInputFrame,
  executePreparedWasmGenerator,
  prepareRestrictedWasmGenerator,
  runRestrictedWasmGenerator,
  sha256Hex,
} from "./runner.mjs";
import { WasmPolicyError, validateAndInstrumentWasm } from "./validator.mjs";
import {
  BLOCKTYPE,
  EXPORT_KIND,
  IMPORT_KIND,
  OP,
  SECTION_ID,
  VALTYPE,
  WASM_MAGIC,
  WASM_VERSION,
  WasmModuleBuilder,
  concatBytes,
  encodeF32,
  encodeF64,
  encodeS32,
  encodeSection,
  encodeU32,
} from "./wasm_codec.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(__dirname, "../..");
const EXAMPLE_DIR = path.join(REPO_ROOT, "examples/wasm-generator");
const CHECKED_IN_WASM = path.join(EXAMPLE_DIR, "generators/schema_codegen.wasm");
const CHECKED_IN_API_WASM = path.join(EXAMPLE_DIR, "generators/api_contract_codegen.wasm");
const NATIVE_API_C = path.join(EXAMPLE_DIR, "native/api_contract_codegen.c");

/**
 * Helper: build a minimal valid ABI-compliant generator skeleton whose `anneal_generate`
 * body is supplied by the caller.
 */
function makeAbiSkeleton({
  minPages = 1,
  maxPages = 1,
  shared = false,
  abiVersion = 1,
  inputPtr = 0,
  inputCap = 4096,
  outputPtr = 4096,
  generateLocals = [],
  generateBody = [OP.I32_CONST, ...encodeS32(0)],
  customize = null,
} = {}) {
  const b = new WasmModuleBuilder();
  if (minPages !== null) {
    b.addMemory(minPages, maxPages, shared);
  }
  const tVoidI32 = b.addType([], [VALTYPE.I32]);
  const tI32I32 = b.addType([VALTYPE.I32], [VALTYPE.I32]);

  if (customize) {
    customize(b, { tVoidI32, tI32I32 });
  }

  const fVer = b.addFunction(tVoidI32, [], [OP.I32_CONST, ...encodeS32(abiVersion)]);
  const fInPtr = b.addFunction(tVoidI32, [], [OP.I32_CONST, ...encodeS32(inputPtr)]);
  const fInCap = b.addFunction(tVoidI32, [], [OP.I32_CONST, ...encodeS32(inputCap)]);
  const fOutPtr = b.addFunction(tVoidI32, [], [OP.I32_CONST, ...encodeS32(outputPtr)]);
  const fGen = b.addFunction(tI32I32, generateLocals, generateBody);

  if (minPages !== null) {
    b.addExport("memory", EXPORT_KIND.MEMORY, 0);
  }
  b.addExport("anneal_abi_version", EXPORT_KIND.FUNC, fVer);
  b.addExport("anneal_input_ptr", EXPORT_KIND.FUNC, fInPtr);
  b.addExport("anneal_input_cap", EXPORT_KIND.FUNC, fInCap);
  b.addExport("anneal_output_ptr", EXPORT_KIND.FUNC, fOutPtr);
  b.addExport("anneal_generate", EXPORT_KIND.FUNC, fGen);
  return b.toBytes();
}

function referenceFnv1a64Hex(bytes) {
  let hash = 0xcbf29ce484222325n;
  const prime = 0x100000001b3n;
  const mask = 0xffffffffffffffffn;
  for (const byte of bytes) {
    hash ^= BigInt(byte);
    hash = (hash * prime) & mask;
  }
  return hash.toString(16).padStart(16, "0");
}

// ===========================================================================
// 1. Positive tests: concrete pure-Wasm schema generator & canonical framing
// ===========================================================================

test("checked-in schema_codegen.wasm matches build_schema_generator.mjs byte-for-byte", () => {
  const built = buildSchemaGeneratorWasm();
  const onDisk = fs.readFileSync(CHECKED_IN_WASM);
  assert.equal(sha256Hex(onDisk), sha256Hex(built));
  assert.equal(onDisk.length, built.length);
});

test("schema_codegen.wasm generates deterministic ES module matching reference FNV-1a64", () => {
  const wasmBytes = fs.readFileSync(CHECKED_IN_WASM);
  const usersBytes = fs.readFileSync(path.join(EXAMPLE_DIR, "schemas/users.schema"));
  const ordersBytes = fs.readFileSync(path.join(EXAMPLE_DIR, "schemas/orders.schema"));

  // Supply inputs in opposite orders; canonical input frame must sort identically.
  const frameA = encodeInputFrame([
    { path: "schemas/users.schema", bytes: usersBytes },
    { path: "schemas/orders.schema", bytes: ordersBytes },
  ]);
  const frameB = encodeInputFrame([
    { path: "schemas/orders.schema", bytes: ordersBytes },
    { path: "schemas/users.schema", bytes: usersBytes },
  ]);
  assert.deepEqual(frameA, frameB);

  const runA = runRestrictedWasmGenerator({ wasmBytes, inputBytes: frameA });
  const runB = runRestrictedWasmGenerator({ wasmBytes, inputBytes: frameB });

  assert.deepEqual(runA.outputBytes, runB.outputBytes);
  assert.deepEqual(runA.receipt, runB.receipt);

  const outputText = new TextDecoder().decode(runA.outputBytes);
  const expectedFnv = referenceFnv1a64Hex(frameA);
  assert.match(outputText, new RegExp(`export const INPUT_FNV1A64 = "${expectedFnv}";`));
  assert.match(outputText, /export const SOURCE_FILE_COUNT = 2;/);
  assert.match(outputText, /export const SCHEMA_COUNT = 3;/);
  assert.match(outputText, /export const FIELD_COUNT = 12;/);
  assert.equal(runA.receipt.imports_allowed, 0);
  assert.equal(runA.receipt.float_allowed, false);
  assert.equal(runA.receipt.simd_allowed, false);
  assert.equal(runA.receipt.threads_allowed, false);
  assert.equal(runA.receipt.memory_grow_allowed, false);
  assert.ok(BigInt(runA.receipt.fuel_used) > 0n);
  assert.equal(runA.receipt.peak_call_depth, 3);
});

test("schema_codegen.wasm rejects malformed input frames and injection payloads cleanly", () => {
  const wasmBytes = fs.readFileSync(CHECKED_IN_WASM);

  // -1: bad magic header
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes, inputBytes: new TextEncoder().encode("NOT_A_VALID_FRAME_AT_ALL") }),
    (err) => err instanceof WasmExecutionError && err.code === "GUEST_ERROR" && err.details.guestCode === -1,
  );

  // -2: truncated frame
  const validFrame = encodeInputFrame([{ path: "a.schema", bytes: new TextEncoder().encode("schema A\n") }]);
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes, inputBytes: validFrame.subarray(0, validFrame.length - 3) }),
    (err) => err instanceof WasmExecutionError && err.code === "GUEST_ERROR" && err.details.guestCode === -2,
  );

  // -3: unknown directive
  assert.throws(
    () =>
      runRestrictedWasmGenerator({
        wasmBytes,
        inputBytes: encodeInputFrame([
          { path: "bad.schema", bytes: new TextEncoder().encode("import fs from 'node:fs'\n") },
        ]),
      }),
    (err) => err instanceof WasmExecutionError && err.code === "GUEST_ERROR" && err.details.guestCode === -3,
  );

  // -4: invalid identifier / code injection attempt
  assert.throws(
    () =>
      runRestrictedWasmGenerator({
        wasmBytes,
        inputBytes: encodeInputFrame([
          { path: "inject.schema", bytes: new TextEncoder().encode('schema Bad";process.exit(1)//\n') },
        ]),
      }),
    (err) => err instanceof WasmExecutionError && err.code === "GUEST_ERROR" && err.details.guestCode === -4,
  );

  // -5: field before schema
  assert.throws(
    () =>
      runRestrictedWasmGenerator({
        wasmBytes,
        inputBytes: encodeInputFrame([
          { path: "orphan.schema", bytes: new TextEncoder().encode("field id u64\n") },
        ]),
      }),
    (err) => err instanceof WasmExecutionError && err.code === "GUEST_ERROR" && err.details.guestCode === -5,
  );
});

test("encodeInputFrame rejects path traversal, absolute paths, and duplicate paths", () => {
  assert.throws(
    () => encodeInputFrame([{ path: "../escape.schema", bytes: new Uint8Array(0) }]),
    (err) => err instanceof WasmExecutionError && err.code === "INVALID_INPUT_PATH",
  );
  assert.throws(
    () => encodeInputFrame([{ path: "/etc/passwd", bytes: new Uint8Array(0) }]),
    (err) => err instanceof WasmExecutionError && err.code === "INVALID_INPUT_PATH",
  );
  assert.throws(
    () =>
      encodeInputFrame([
        { path: "a.schema", bytes: new Uint8Array(0) },
        { path: "a.schema", bytes: new Uint8Array(0) },
      ]),
    (err) => err instanceof WasmExecutionError && err.code === "DUPLICATE_INPUT_PATH",
  );
});

// ===========================================================================
// 2. Adversarial negative tests: disallowed ambient-authority imports
// ===========================================================================

const DISALLOWED_FUNC_IMPORTS = [
  ["ambient time (WASI clock_time_get)", "wasi_snapshot_preview1", "clock_time_get"],
  ["ambient time (WASI clock_res_get)", "wasi_snapshot_preview1", "clock_res_get"],
  ["ambient time (JS host Date.now)", "env", "date_now"],
  ["ambient RNG (WASI random_get)", "wasi_snapshot_preview1", "random_get"],
  ["ambient RNG (JS host Math.random)", "env", "math_random"],
  ["ambient filesystem (WASI path_open)", "wasi_snapshot_preview1", "path_open"],
  ["ambient filesystem (WASI fd_readdir)", "wasi_snapshot_preview1", "fd_readdir"],
  ["ambient network (WASI sock_recv)", "wasi_snapshot_preview1", "sock_recv"],
  ["ambient network (JS host fetch)", "env", "fetch"],
  ["ambient process/env (WASI environ_get)", "wasi_snapshot_preview1", "environ_get"],
  ["ambient process/env (WASI proc_exit)", "wasi_snapshot_preview1", "proc_exit"],
];

for (const [label, modName, fieldName] of DISALLOWED_FUNC_IMPORTS) {
  test(`rejects disallowed function import: ${label}`, () => {
    const wasm = makeAbiSkeleton({
      customize(b, { tVoidI32 }) {
        b.addImport(modName, fieldName, IMPORT_KIND.FUNC, encodeU32(tVoidI32));
      },
    });
    assert.throws(
      () => runRestrictedWasmGenerator({ wasmBytes: wasm }),
      (err) =>
        err instanceof WasmPolicyError &&
        err.code === "DISALLOWED_IMPORT" &&
        err.details.module === modName &&
        err.details.name === fieldName,
    );
  });
}

test("rejects imported memory, imported global, and imported table", () => {
  const wasmMemImport = makeAbiSkeleton({
    minPages: null,
    customize(b) {
      b.addImport("env", "mem", IMPORT_KIND.MEMORY, [0x01, ...encodeU32(1), ...encodeU32(1)]);
    },
  });
  assert.throws(
    () => validateAndInstrumentWasm(wasmMemImport, { requireGeneratorAbi: false }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_IMPORT" && err.details.kind === "memory",
  );

  const wasmGlobalImport = makeAbiSkeleton({
    customize(b) {
      b.addImport("env", "host_clock", IMPORT_KIND.GLOBAL, [VALTYPE.I64, 0x00]);
    },
  });
  assert.throws(
    () => validateAndInstrumentWasm(wasmGlobalImport, { requireGeneratorAbi: false }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_IMPORT" && err.details.kind === "global",
  );

  const wasmTableImport = makeAbiSkeleton({
    customize(b) {
      b.addImport("env", "tbl", IMPORT_KIND.TABLE, [VALTYPE.FUNCREF, 0x01, ...encodeU32(1), ...encodeU32(1)]);
    },
  });
  assert.throws(
    () => validateAndInstrumentWasm(wasmTableImport, { requireGeneratorAbi: false }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_IMPORT" && err.details.kind === "table",
  );
});

// ===========================================================================
// 3. Adversarial negative tests: zero-import nondeterministic Wasm channels
// ===========================================================================

test("rejects floating-point NaN bit-pattern channel (f32.div 0/0 + i32.reinterpret_f32)", () => {
  const nanModule = makeAbiSkeleton({
    generateBody: [
      OP.F32_CONST,
      ...encodeF32(0.0),
      OP.F32_CONST,
      ...encodeF32(0.0),
      OP.F32_DIV,
      OP.I32_REINTERPRET_F32,
      OP.DROP,
      OP.I32_CONST,
      ...encodeS32(0),
    ],
  });

  // First confirm raw V8 DOES accept and execute this zero-import NaN-bit-inspection module
  // (producing architecture-dependent NaN bits: e.g. 0x7fc00000 on arm64 vs 0xffc00000 on x86_64).
  assert.equal(WebAssembly.validate(nanModule), true);
  const rawNanProbe = new WasmModuleBuilder();
  const t = rawNanProbe.addType([], [VALTYPE.I32]);
  const f = rawNanProbe.addFunction(t, [], [
    OP.F32_CONST,
    ...encodeF32(0.0),
    OP.F32_CONST,
    ...encodeF32(0.0),
    OP.F32_DIV,
    OP.I32_REINTERPRET_F32,
  ]);
  rawNanProbe.addExport("nan_bits", EXPORT_KIND.FUNC, f);
  const rawInst = new WebAssembly.Instance(new WebAssembly.Module(rawNanProbe.toBytes()), {});
  const observedBits = rawInst.exports.nan_bits() >>> 0;
  // IEEE-754 f32 NaN has exponent 0xff and non-zero mantissa; sign/payload bits vary by CPU!
  assert.equal((observedBits & 0x7f800000) >>> 0, 0x7f800000);
  assert.notEqual(observedBits & 0x007fffff, 0);

  // Now assert our strict restricted validator REJECTS it before compilation!
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: nanModule }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_FLOAT_OPCODE",
  );
});

test("rejects f64 memory store, float signatures, float locals, float globals, and float trunc_sat", () => {
  // f64.store into linear memory
  const f64Store = makeAbiSkeleton({
    generateBody: [
      OP.I32_CONST,
      ...encodeS32(4096),
      OP.F64_CONST,
      ...encodeF64(Number.POSITIVE_INFINITY),
      OP.F64_CONST,
      ...encodeF64(Number.POSITIVE_INFINITY),
      OP.F64_SUB,
      OP.F64_STORE,
      0x03,
      0x00,
      OP.I32_CONST,
      ...encodeS32(8),
    ],
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: f64Store }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_FLOAT_OPCODE",
  );

  // float in function type signature
  const f32Sig = makeAbiSkeleton({
    customize(b) {
      const t = b.addType([VALTYPE.F32], [VALTYPE.F32]);
      b.addFunction(t, [], [OP.LOCAL_GET, 0]);
    },
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: f32Sig }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_FLOAT_TYPE",
  );

  // float in local declarations
  const f64Local = makeAbiSkeleton({
    generateLocals: [VALTYPE.F64],
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: f64Local }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_FLOAT_TYPE",
  );

  // float global
  const f32Global = makeAbiSkeleton({
    customize(b) {
      b.addGlobal(VALTYPE.F32, false, [OP.F32_CONST, ...encodeF32(1.0)]);
    },
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: f32Global }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_FLOAT_TYPE",
  );

  // 0xfc 0x00 i32.trunc_sat_f32_s
  const truncSat = makeAbiSkeleton({
    generateBody: [OP.PREFIX_FC, 0x00, OP.I32_CONST, ...encodeS32(0)],
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: truncSat }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_FLOAT_OPCODE",
  );
});

test("rejects threads / shared memory and 0xfe atomic opcodes", () => {
  // Shared memory (flags = 0x03: has max + shared)
  const sharedMem = makeAbiSkeleton({ minPages: 1, maxPages: 2, shared: true });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: sharedMem }),
    (err) => err instanceof WasmPolicyError && err.code === "SHARED_MEMORY_DISALLOWED",
  );

  // 0xfe atomic load (i32.atomic.load)
  const atomicLoad = makeAbiSkeleton({
    generateBody: [OP.I32_CONST, 0, OP.PREFIX_FE, 0x10, 0x02, 0x00, OP.DROP, OP.I32_CONST, 0],
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: atomicLoad }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_ATOMIC_OPCODE",
  );

  // 0xfe memory.atomic.wait32
  const atomicWait = makeAbiSkeleton({
    generateBody: [
      OP.I32_CONST, 0,
      OP.I32_CONST, 0,
      OP.I64_CONST, 0,
      OP.PREFIX_FE, 0x01, 0x02, 0x00,
      OP.DROP,
      OP.I32_CONST, 0,
    ],
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: atomicWait }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_ATOMIC_OPCODE",
  );
});

test("rejects SIMD and relaxed-SIMD (0xfd / v128) channels", () => {
  // v128 local type
  const v128Local = makeAbiSkeleton({ generateLocals: [VALTYPE.V128] });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: v128Local }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_VALUE_TYPE",
  );

  // Relaxed SIMD opcode 0xfd 0x100 (i8x16.relaxed_swizzle — hardware-dependent behavior!)
  const relaxedSimd = makeAbiSkeleton({
    generateBody: [OP.PREFIX_FD, ...encodeU32(0x100), OP.I32_CONST, 0],
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: relaxedSimd }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_SIMD_OPCODE",
  );
});

test("rejects memory.grow and table.grow (host-OOM nondeterminism channels)", () => {
  const memGrow = makeAbiSkeleton({
    minPages: 1,
    maxPages: 4,
    generateBody: [OP.I32_CONST, 1, OP.MEMORY_GROW, 0x00, OP.DROP, OP.I32_CONST, 0],
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: memGrow }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_MEMORY_GROW",
  );

  const tableGrow = makeAbiSkeleton({
    customize(b) {
      b.addTable(VALTYPE.FUNCREF, 1, 4);
    },
    generateBody: [OP.PREFIX_FC, 0x0f, 0x00, OP.I32_CONST, 0],
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: tableGrow }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_TABLE_GROW",
  );
});

test("rejects start section, externref, unbounded/oversized/multi memory, and reserved exports", () => {
  // Start section containing infinite loop — caught statically before instantiation!
  const withStart = makeAbiSkeleton({
    customize(b) {
      const tVoid = b.addType([], []);
      const fSpin = b.addFunction(tVoid, [], [OP.LOOP, BLOCKTYPE.EMPTY, OP.BR, 0, OP.END]);
      b.setStart(fSpin);
    },
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: withStart }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_START_SECTION",
  );

  // externref
  const withExternref = makeAbiSkeleton({
    customize(b) {
      const t = b.addType([VALTYPE.EXTERNREF], []);
      b.addFunction(t, [], []);
    },
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: withExternref }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_VALUE_TYPE",
  );

  // Unbounded memory (maxPages = null)
  const unboundedMem = makeAbiSkeleton({ minPages: 1, maxPages: null });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: unboundedMem }),
    (err) => err instanceof WasmPolicyError && err.code === "MEMORY_MAX_REQUIRED",
  );

  // Oversized memory (maxPages = 32 > policy 16)
  const oversizedMem = makeAbiSkeleton({ minPages: 1, maxPages: 32 });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: oversizedMem, policy: { maxMemoryPages: 16 } }),
    (err) => err instanceof WasmPolicyError && err.code === "MEMORY_LIMIT_EXCEEDED",
  );

  // Multi-memory
  const multiMem = makeAbiSkeleton({
    customize(b) {
      b.addMemory(1, 1, false);
    },
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: multiMem }),
    (err) => err instanceof WasmPolicyError && err.code === "MULTIPLE_MEMORIES_DISALLOWED",
  );

  // Reserved __anneal_ export name collision
  const reservedExport = makeAbiSkeleton({
    customize(b) {
      const g = b.addGlobal(VALTYPE.I64, true, [OP.I64_CONST, 0]);
      b.addExport("__anneal_fuel", EXPORT_KIND.GLOBAL, g);
    },
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: reservedExport }),
    (err) => err instanceof WasmPolicyError && err.code === "RESERVED_EXPORT_NAME",
  );
});

// ===========================================================================
// 4. Adversarial negative tests: work (fuel), call-depth, wall-clock & I/O bounds
// ===========================================================================

test("infinite loop traps deterministically with FUEL_EXHAUSTED", () => {
  const infLoop = makeAbiSkeleton({
    generateBody: [OP.LOOP, BLOCKTYPE.EMPTY, OP.BR, 0, OP.END, OP.I32_CONST, 0],
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: infLoop, policy: { fuelLimit: 1000n } }),
    (err) =>
      err instanceof WasmExecutionError &&
      err.code === "FUEL_EXHAUSTED" &&
      err.details.fuelRemaining === "0" &&
      err.details.fuelUsed === "1000",
  );
});

test("exact deterministic fuel boundary on finite loop", () => {
  // Loop running 200 iterations:
  // local 1 = i = 0; loop { if i >= 200 break; i++; br 0 }
  const countedLoop = makeAbiSkeleton({
    generateLocals: [VALTYPE.I32],
    generateBody: [
      OP.I32_CONST, 0, OP.LOCAL_SET, 1,
      OP.BLOCK, BLOCKTYPE.EMPTY,
      OP.LOOP, BLOCKTYPE.EMPTY,
      OP.LOCAL_GET, 1, OP.I32_CONST, ...encodeS32(200), OP.I32_GE_U, OP.BR_IF, 1,
      OP.LOCAL_GET, 1, OP.I32_CONST, 1, OP.I32_ADD, OP.LOCAL_SET, 1,
      OP.BR, 0,
      OP.END,
      OP.END,
      OP.I32_CONST, 0,
    ],
  });

  // ABI helper calls (version, input_ptr, input_cap, output_ptr) = 4 fuel,
  // anneal_generate entry = 1 fuel, loop executes 201 headers (0..200) = 201 fuel -> total 206 fuel.
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: countedLoop, policy: { fuelLimit: 205n } }),
    (err) => err instanceof WasmExecutionError && err.code === "FUEL_EXHAUSTED",
  );

  const ok = runRestrictedWasmGenerator({ wasmBytes: countedLoop, policy: { fuelLimit: 206n } });
  assert.equal(ok.receipt.fuel_used, "206");
  assert.equal(ok.receipt.fuel_remaining, "0");
});

test("infinite direct & mutual recursion trap deterministically with CALL_DEPTH_EXCEEDED", () => {
  // Direct infinite recursion (high fuel so call depth triggers first!)
  const directRec = makeAbiSkeleton({
    customize(b) {
      const t = b.addType([VALTYPE.I32], [VALTYPE.I32]);
      // func 0 calls itself
      b.addFunction(t, [], [OP.LOCAL_GET, 0, OP.I32_CONST, 1, OP.I32_ADD, OP.CALL, 0]);
    },
    generateBody: [OP.I32_CONST, 0, OP.CALL, 0],
  });
  assert.throws(
    () =>
      runRestrictedWasmGenerator({
        wasmBytes: directRec,
        policy: { fuelLimit: 1_000_000n, maxCallDepth: 32 },
      }),
    (err) =>
      err instanceof WasmExecutionError &&
      err.code === "CALL_DEPTH_EXCEEDED" &&
      err.details.maxCallDepth === 32,
  );

  // Mutual recursion: func 0 -> func 1 -> func 0
  const mutualRec = makeAbiSkeleton({
    customize(b) {
      const t = b.addType([], [VALTYPE.I32]);
      b.addFunction(t, [], [OP.CALL, 1]);
      b.addFunction(t, [], [OP.CALL, 0]);
    },
    generateBody: [OP.CALL, 0],
  });
  assert.throws(
    () =>
      runRestrictedWasmGenerator({
        wasmBytes: mutualRec,
        policy: { fuelLimit: 1_000_000n, maxCallDepth: 16 },
      }),
    (err) => err instanceof WasmExecutionError && err.code === "CALL_DEPTH_EXCEEDED",
  );
});

test("early return properly decrements call depth across sequential calls", () => {
  // Helper func 0 uses explicit `return` immediately; called 20 times in a loop with maxCallDepth=4.
  const earlyReturnLoop = makeAbiSkeleton({
    customize(b) {
      const t = b.addType([VALTYPE.I32], [VALTYPE.I32]);
      b.addFunction(t, [], [OP.LOCAL_GET, 0, OP.RETURN]);
    },
    generateLocals: [VALTYPE.I32],
    generateBody: [
      OP.I32_CONST, 0, OP.LOCAL_SET, 1,
      OP.BLOCK, BLOCKTYPE.EMPTY,
      OP.LOOP, BLOCKTYPE.EMPTY,
      OP.LOCAL_GET, 1, OP.I32_CONST, 20, OP.I32_GE_U, OP.BR_IF, 1,
      OP.LOCAL_GET, 1, OP.CALL, 0, OP.DROP,
      OP.LOCAL_GET, 1, OP.I32_CONST, 1, OP.I32_ADD, OP.LOCAL_SET, 1,
      OP.BR, 0,
      OP.END,
      OP.END,
      OP.I32_CONST, 0,
    ],
  });

  const res = runRestrictedWasmGenerator({
    wasmBytes: earlyReturnLoop,
    policy: { fuelLimit: 10_000n, maxCallDepth: 4 },
  });
  assert.equal(res.receipt.peak_call_depth, 2);
});

test("bulk memory.fill loop is metered by bulkMemoryFuelCost", () => {
  const bulkFillLoop = makeAbiSkeleton({
    generateBody: [
      OP.LOOP, BLOCKTYPE.EMPTY,
      OP.I32_CONST, ...encodeS32(4096),
      OP.I32_CONST, ...encodeS32(0xaa),
      OP.I32_CONST, ...encodeS32(1024),
      OP.PREFIX_FC, 0x0b, 0x00, // memory.fill mem 0
      OP.BR, 0,
      OP.END,
      OP.I32_CONST, 0,
    ],
  });

  assert.throws(
    () =>
      runRestrictedWasmGenerator({
        wasmBytes: bulkFillLoop,
        policy: { fuelLimit: 1000n, bulkMemoryFuelCost: 256n },
      }),
    (err) => err instanceof WasmExecutionError && err.code === "FUEL_EXHAUSTED",
  );

  // Single finite memory.fill charges exact bulkMemoryFuelCost + ABI/entry overhead (256 + 5 = 261)
  const bulkFillOnce = makeAbiSkeleton({
    generateBody: [
      OP.I32_CONST, ...encodeS32(4096),
      OP.I32_CONST, ...encodeS32(0x42),
      OP.I32_CONST, ...encodeS32(16),
      OP.PREFIX_FC, 0x0b, 0x00,
      OP.I32_CONST, ...encodeS32(16),
    ],
  });
  const ok = runRestrictedWasmGenerator({
    wasmBytes: bulkFillOnce,
    policy: { fuelLimit: 1000n, bulkMemoryFuelCost: 256n },
  });
  assert.equal(ok.receipt.bulk_mem_ops_instrumented, 1);
  assert.equal(ok.receipt.fuel_used, "261");
  assert.deepEqual(Array.from(ok.outputBytes), Array(16).fill(0x42));
});

test("defense-in-depth wall-clock timeout interrupts runaway execution when fuel is huge", () => {
  const infLoop = makeAbiSkeleton({
    generateBody: [OP.LOOP, BLOCKTYPE.EMPTY, OP.BR, 0, OP.END, OP.I32_CONST, 0],
  });
  const t0 = Date.now();
  assert.throws(
    () =>
      runRestrictedWasmGenerator({
        wasmBytes: infLoop,
        policy: { fuelLimit: 100_000_000_000n },
        timeoutMs: 60,
      }),
    (err) => err instanceof WasmExecutionError && err.code === "EXECUTION_TIMEOUT",
  );
  const elapsed = Date.now() - t0;
  assert.ok(elapsed >= 40 && elapsed < 2000, `Expected timeout near 60ms, got ${elapsed}ms`);
});

test("enforces input/output bounds, ABI version, module size, binary framing, and guest traps", () => {
  const tinyCap = makeAbiSkeleton({ inputCap: 8 });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: tinyCap, inputBytes: new Uint8Array(16) }),
    (err) => err instanceof WasmExecutionError && err.code === "INPUT_LIMIT_EXCEEDED",
  );

  // Output exceeding maxOutputBytes
  const bigOut = makeAbiSkeleton({
    outputPtr: 4096,
    generateBody: [OP.I32_CONST, ...encodeS32(1024)],
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: bigOut, maxOutputBytes: 512 }),
    (err) => err instanceof WasmExecutionError && err.code === "OUTPUT_BOUNDS_EXCEEDED",
  );

  // Output exceeding linear memory length (1 page = 65536 bytes)
  const oobOut = makeAbiSkeleton({
    outputPtr: 65000,
    generateBody: [OP.I32_CONST, ...encodeS32(1000)],
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: oobOut, maxOutputBytes: 65536 }),
    (err) => err instanceof WasmExecutionError && err.code === "OUTPUT_BOUNDS_EXCEEDED",
  );

  // Wrong ABI version
  const badVer = makeAbiSkeleton({ abiVersion: 2 });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: badVer }),
    (err) => err instanceof WasmExecutionError && err.code === "ABI_VIOLATION",
  );

  // Missing required ABI export
  const missingAbi = new WasmModuleBuilder();
  missingAbi.addMemory(1, 1, false);
  missingAbi.addExport("memory", EXPORT_KIND.MEMORY, 0);
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: missingAbi.toBytes() }),
    (err) => err instanceof WasmPolicyError && err.code === "ABI_VIOLATION",
  );

  // Oversized module bytes
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: tinyCap, policy: { maxModuleBytes: 16 } }),
    (err) => err instanceof WasmPolicyError && err.code === "MODULE_SIZE_EXCEEDED",
  );

  // Malformed binary
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: Uint8Array.from([0xde, 0xad, 0xbe, 0xef, 0, 0, 0, 0]) }),
    (err) => err instanceof WasmPolicyError && err.code === "INVALID_WASM_BINARY",
  );

  // Guest runtime trap (integer divide by zero) distinct from fuel/depth traps
  const divZero = makeAbiSkeleton({
    generateBody: [OP.I32_CONST, 1, OP.I32_CONST, 0, OP.I32_DIV_S],
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: divZero }),
    (err) => err instanceof WasmExecutionError && err.code === "GUEST_TRAP",
  );
});

// ===========================================================================
// 5. Strengthened validator/runtime determinism & boundary tests
// ===========================================================================

test("br, br_if, and br_table targeting function body properly decrement call depth", () => {
  // Three helper functions exiting directly to the function body label via br, br_if, br_table.
  // Without inner-block wrapping, each call would leak __anneal_depth and trip maxCallDepth=4!
  const branchExitLoop = makeAbiSkeleton({
    customize(b) {
      const t = b.addType([VALTYPE.I32], [VALTYPE.I32]);
      // func 0: br 0
      b.addFunction(t, [], [OP.LOCAL_GET, 0, OP.BR, 0]);
      // func 1: br_if 0 (always taken)
      b.addFunction(t, [], [OP.LOCAL_GET, 0, OP.I32_CONST, 1, OP.BR_IF, 0, OP.DROP, OP.I32_CONST, 99]);
      // func 2: br_table 0 0
      b.addFunction(t, [], [OP.LOCAL_GET, 0, OP.I32_CONST, 0, OP.BR_TABLE, 1, 0, 0]);
    },
    generateLocals: [VALTYPE.I32],
    generateBody: [
      OP.I32_CONST, 0, OP.LOCAL_SET, 1,
      OP.BLOCK, BLOCKTYPE.EMPTY,
      OP.LOOP, BLOCKTYPE.EMPTY,
      OP.LOCAL_GET, 1, OP.I32_CONST, 20, OP.I32_GE_U, OP.BR_IF, 1,
      OP.LOCAL_GET, 1, OP.CALL, 0, OP.CALL, 1, OP.CALL, 2, OP.DROP,
      OP.LOCAL_GET, 1, OP.I32_CONST, 1, OP.I32_ADD, OP.LOCAL_SET, 1,
      OP.BR, 0,
      OP.END,
      OP.END,
      OP.I32_CONST, 0,
    ],
  });

  const res = runRestrictedWasmGenerator({
    wasmBytes: branchExitLoop,
    policy: { fuelLimit: 10_000n, maxCallDepth: 4 },
  });
  assert.equal(res.receipt.peak_call_depth, 2);
});

test("bulk memory.fill and memory.copy charge fuel proportional to byte length", () => {
  // Fill 16,384 bytes: base 256 + (16384 / 64 = 256) = 512 bulk fuel + 5 ABI/entry = 517 fuel.
  const bigFill = makeAbiSkeleton({
    minPages: 1,
    maxPages: 1,
    generateBody: [
      OP.I32_CONST, ...encodeS32(4096),
      OP.I32_CONST, ...encodeS32(0x55),
      OP.I32_CONST, ...encodeS32(16384),
      OP.PREFIX_FC, 0x0b, 0x00,
      OP.I32_CONST, 0,
    ],
  });
  const okFill = runRestrictedWasmGenerator({
    wasmBytes: bigFill,
    policy: { fuelLimit: 1000n, bulkMemoryFuelCost: 256n, bulkMemoryBytesPerFuel: 64n },
  });
  assert.equal(okFill.receipt.fuel_used, "517");

  // Copy 32,768 bytes: base 256 + (32768 / 64 = 512) = 768 bulk fuel + 5 ABI/entry = 773 fuel.
  const bigCopy = makeAbiSkeleton({
    minPages: 1,
    maxPages: 1,
    generateBody: [
      OP.I32_CONST, ...encodeS32(32768),
      OP.I32_CONST, ...encodeS32(0),
      OP.I32_CONST, ...encodeS32(32768),
      OP.PREFIX_FC, 0x0a, 0x00, 0x00,
      OP.I32_CONST, 0,
    ],
  });
  assert.throws(
    () =>
      runRestrictedWasmGenerator({
        wasmBytes: bigCopy,
        policy: { fuelLimit: 772n, bulkMemoryFuelCost: 256n, bulkMemoryBytesPerFuel: 64n },
      }),
    (err) => err instanceof WasmExecutionError && err.code === "FUEL_EXHAUSTED",
  );
  const okCopy = runRestrictedWasmGenerator({
    wasmBytes: bigCopy,
    policy: { fuelLimit: 773n, bulkMemoryFuelCost: 256n, bulkMemoryBytesPerFuel: 64n },
  });
  assert.equal(okCopy.receipt.fuel_used, "773");

  // Unsigned len 0xFFFFFFFF (-1 as s32) traps deterministically on FUEL_EXHAUSTED before memory OOB.
  const negLenFill = makeAbiSkeleton({
    generateBody: [
      OP.I32_CONST, ...encodeS32(4096),
      OP.I32_CONST, ...encodeS32(0x11),
      OP.I32_CONST, ...encodeS32(-1),
      OP.PREFIX_FC, 0x0b, 0x00,
      OP.I32_CONST, 0,
    ],
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: negLenFill, policy: { fuelLimit: 10_000n } }),
    (err) => err instanceof WasmExecutionError && err.code === "FUEL_EXHAUSTED",
  );
});

test("unrolled straight-line instruction bomb cannot bypass deterministic fuel metering", () => {
  const nops = Array(2000).fill(OP.NOP);
  const straightBomb = makeAbiSkeleton({
    generateBody: [...nops, OP.I32_CONST, 0],
  });

  // 2000 instructions with quantum=64 inserts 31 fuel checkpoints (+5 ABI/entry = 36 fuel).
  assert.throws(
    () =>
      runRestrictedWasmGenerator({
        wasmBytes: straightBomb,
        policy: { fuelLimit: 20n, straightLineInstructionQuantum: 64 },
      }),
    (err) => err instanceof WasmExecutionError && err.code === "FUEL_EXHAUSTED",
  );

  const ok = runRestrictedWasmGenerator({
    wasmBytes: straightBomb,
    policy: { fuelLimit: 100n, straightLineInstructionQuantum: 64 },
  });
  assert.ok(ok.receipt.straight_line_checkpoints >= 30);
  assert.ok(BigInt(ok.receipt.fuel_used) >= 35n);
});

test("custom section stripping canonicalizes instrumented_sha256 across debug/host metadata", () => {
  const clean = makeAbiSkeleton();
  const withCustom = makeAbiSkeleton({
    customize(b) {
      b.addCustomSection("producers", new TextEncoder().encode("/Users/alice/build/timestamp=12345"));
    },
  });

  const runClean = runRestrictedWasmGenerator({ wasmBytes: clean });
  const runCustom = runRestrictedWasmGenerator({ wasmBytes: withCustom });

  assert.notEqual(runClean.receipt.module_sha256, runCustom.receipt.module_sha256);
  assert.equal(runClean.receipt.instrumented_sha256, runCustom.receipt.instrumented_sha256);
  assert.equal(runClean.receipt.custom_sections_stripped, 0);
  assert.equal(runCustom.receipt.custom_sections_stripped, 1);
});

test("call_indirect enforces fuel/depth metering and deterministic trap boundaries", () => {
  // Table of 2 funcrefs: slot 0 = helper returning input + 1, slot 1 = recursive helper.
  const indirectMod = makeAbiSkeleton({
    customize(b) {
      const t = b.addType([VALTYPE.I32], [VALTYPE.I32]);
      // func 0: non-recursive helper
      b.addFunction(t, [], [OP.LOCAL_GET, 0, OP.I32_CONST, 1, OP.I32_ADD]);
      // func 1: indirect self-recursion via table slot 1
      b.addFunction(t, [], [OP.LOCAL_GET, 0, OP.I32_CONST, 1, OP.CALL_INDIRECT, ...encodeU32(t), 0]);
      b.addTable(VALTYPE.FUNCREF, 3, 3); // slot 2 intentionally null
      b.addActiveElement(0, [0, 1]);
    },
    // First input byte selects table index to invoke via call_indirect.
    generateBody: [
      OP.I32_CONST, 0, OP.I32_LOAD8_U, 0x00, 0x00, // slot idx
      OP.I32_CONST, 41, // arg
      OP.I32_CONST, 0, OP.I32_LOAD8_U, 0x00, 0x00, // slot idx (top of stack)
      OP.CALL_INDIRECT, 2, 0, // type 2 = (i32)->i32
      OP.DROP,
      OP.DROP,
      OP.I32_CONST, 0,
    ],
  });

  // Slot 0 succeeds with peak_call_depth = 2
  const ok = runRestrictedWasmGenerator({ wasmBytes: indirectMod, inputBytes: Uint8Array.from([0]) });
  assert.equal(ok.receipt.peak_call_depth, 2);

  // Slot 1 recurses indirectly -> CALL_DEPTH_EXCEEDED
  assert.throws(
    () =>
      runRestrictedWasmGenerator({
        wasmBytes: indirectMod,
        inputBytes: Uint8Array.from([1]),
        policy: { maxCallDepth: 12, fuelLimit: 1_000_000n },
      }),
    (err) => err instanceof WasmExecutionError && err.code === "CALL_DEPTH_EXCEEDED",
  );

  // Slot 2 is null funcref -> GUEST_TRAP
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: indirectMod, inputBytes: Uint8Array.from([2]) }),
    (err) => err instanceof WasmExecutionError && err.code === "GUEST_TRAP",
  );

  // Slot 9 is out-of-bounds table index -> GUEST_TRAP
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: indirectMod, inputBytes: Uint8Array.from([9]) }),
    (err) => err instanceof WasmExecutionError && err.code === "GUEST_TRAP",
  );
});

test("rejects tail-calls, exceptions, ref opcodes, excessive nesting/instructions, passive/OOB segments, and invalid policies", () => {
  // Tail call (0x12 return_call) would bypass call-depth exit accounting if permitted!
  const tailCall = makeAbiSkeleton({
    generateBody: [OP.I32_CONST, 0, OP.RETURN_CALL, 0],
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: tailCall }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_OPCODE",
  );

  // Exception handling (0x08 throw) and reference opcode (0xd0 ref.null)
  const withThrow = makeAbiSkeleton({ generateBody: [OP.THROW, 0, OP.I32_CONST, 0] });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: withThrow }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_OPCODE",
  );
  const withRefNull = makeAbiSkeleton({ generateBody: [OP.REF_NULL, VALTYPE.FUNCREF, OP.DROP, OP.I32_CONST, 0] });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: withRefNull }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_OPCODE",
  );

  // Excessive control-flow block nesting
  const deepBlocks = [];
  for (let i = 0; i < 20; i++) deepBlocks.push(OP.BLOCK, BLOCKTYPE.EMPTY);
  for (let i = 0; i < 20; i++) deepBlocks.push(OP.END);
  deepBlocks.push(OP.I32_CONST, 0);
  const deepMod = makeAbiSkeleton({ generateBody: deepBlocks });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: deepMod, policy: { maxControlDepth: 10 } }),
    (err) => err instanceof WasmPolicyError && err.code === "CONTROL_DEPTH_EXCEEDED",
  );

  // Excessive instruction count
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: deepMod, policy: { maxInstructionsPerModule: 15 } }),
    (err) => err instanceof WasmPolicyError && err.code === "INSTRUCTION_LIMIT_EXCEEDED",
  );

  // Out-of-bounds active data segment (exceeds 1 page = 65536 bytes)
  const oobData = makeAbiSkeleton({
    minPages: 1,
    maxPages: 1,
    customize(b) {
      b.addActiveData(65530, new Uint8Array(16));
    },
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: oobData }),
    (err) => err instanceof WasmPolicyError && err.code === "DATA_SEGMENT_OUT_OF_BOUNDS",
  );

  // Out-of-bounds active element segment (exceeds table min=1)
  const oobElem = makeAbiSkeleton({
    customize(b) {
      b.addTable(VALTYPE.FUNCREF, 1, 2);
      b.addActiveElement(1, [0]);
    },
  });
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: oobElem }),
    (err) => err instanceof WasmPolicyError && err.code === "ELEMENT_SEGMENT_OUT_OF_BOUNDS",
  );

  // Passive data segment (flags = 0x01)
  const passiveDataPayload = Uint8Array.from([1, 0x01, 2, 0x41, 0x42]);
  const passiveMod = concatBytes([
    makeAbiSkeleton(),
    Uint8Array.from(encodeSection(SECTION_ID.DATA, passiveDataPayload)),
  ]);
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: passiveMod }),
    (err) => err instanceof WasmPolicyError && err.code === "DISALLOWED_PASSIVE_DATA_SEGMENT",
  );

  // Invalid policy values fail closed
  const okMod = makeAbiSkeleton();
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: okMod, policy: { fuelLimit: 0n } }),
    (err) => err instanceof WasmPolicyError && err.code === "INVALID_POLICY",
  );
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: okMod, policy: { maxMemoryPages: Number.NaN } }),
    (err) => err instanceof WasmPolicyError && err.code === "INVALID_POLICY",
  );
  assert.throws(
    () => runRestrictedWasmGenerator({ wasmBytes: okMod, timeoutMs: 0 }),
    (err) => err instanceof WasmPolicyError && err.code === "INVALID_POLICY",
  );
  assert.throws(
    () => encodeInputFrame([{ path: "bad\npath.api", bytes: new Uint8Array(0) }]),
    (err) => err instanceof WasmExecutionError && err.code === "INVALID_INPUT_PATH",
  );
  assert.throws(
    () => encodeInputFrame([{ path: "bad\x00path.api", bytes: new Uint8Array(0) }]),
    (err) => err instanceof WasmExecutionError && err.code === "INVALID_INPUT_PATH",
  );
});

test("prepared Wasm generator isolates memory and mutable globals across invocations", () => {
  // Increments mutable global 0 and writes its value to output byte 0; must always output [1]!
  const stateful = makeAbiSkeleton({
    customize(b) {
      b.addGlobal(VALTYPE.I32, true, [OP.I32_CONST, 0]);
    },
    generateBody: [
      OP.GLOBAL_GET, 0, OP.I32_CONST, 1, OP.I32_ADD, OP.GLOBAL_SET, 0,
      OP.I32_CONST, ...encodeS32(4096), OP.GLOBAL_GET, 0, OP.I32_STORE8, 0x00, 0x00,
      OP.I32_CONST, 1,
    ],
  });

  const prepared = prepareRestrictedWasmGenerator(stateful);
  const r1 = executePreparedWasmGenerator(prepared);
  const r2 = executePreparedWasmGenerator(prepared);
  const rCold = runRestrictedWasmGenerator({ wasmBytes: stateful });

  assert.deepEqual(Array.from(r1.outputBytes), [1]);
  assert.deepEqual(Array.from(r2.outputBytes), [1]);
  assert.deepEqual(r1.receipt, r2.receipt);
  assert.deepEqual(r1.receipt, rCold.receipt);
});

// ===========================================================================
// 6. Real-world API Contract Compiler: pure Wasm vs independent C99 native
// ===========================================================================

test("checked-in api_contract_codegen.wasm matches build_api_generator.mjs byte-for-byte", () => {
  const built = buildApiGeneratorWasm();
  const onDisk = fs.readFileSync(CHECKED_IN_API_WASM);
  assert.equal(sha256Hex(onDisk), sha256Hex(built));
  assert.equal(onDisk.length, built.length);
});

test("api_contract_codegen.wasm computes exact FIPS 180-4 SHA-256 across padding boundaries", () => {
  const wasmBytes = fs.readFileSync(CHECKED_IN_API_WASM);
  const enc = new TextEncoder();

  // Exercise exact SHA-256 tail padding lengths around 55, 56, 63, 64, 65, 128 bytes.
  for (const padLen of [1, 10, 27, 28, 35, 36, 37, 100]) {
    const body = `service s 1 /s\n# ${"x".repeat(padLen)}\n`;
    const frame = encodeInputFrame([{ path: "s.api", bytes: enc.encode(body) }]);
    const res = runRestrictedWasmGenerator({ wasmBytes, inputBytes: frame });
    const outText = new TextDecoder().decode(res.outputBytes);
    const expectedSha = sha256Hex(frame);
    assert.match(outText, new RegExp(`export const INPUT_SHA256 = "${expectedSha}";`));
  }
});

test("api_contract_codegen Wasm and independent C99 native reference match byte-for-byte on positive & all negative error codes (-1..-10)", async () => {
  const wasmBytes = fs.readFileSync(CHECKED_IN_API_WASM);
  const enc = new TextEncoder();
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "anneal-api-diff-test-"));

  try {
    const nativeBin = path.join(tmpDir, "api_contract_codegen_native");
    execFileSync("cc", ["-O2", "-std=c99", "-Wall", "-Wextra", "-Werror", NATIVE_API_C, "-o", nativeBin]);

    const runBoth = (frameBytes) => {
      const framePath = path.join(tmpDir, "frame.bin");
      const outPath = path.join(tmpDir, "native.mjs");
      fs.writeFileSync(framePath, frameBytes);

      let wasmRes = null;
      let wasmErr = null;
      try {
        wasmRes = runRestrictedWasmGenerator({
          wasmBytes,
          inputBytes: frameBytes,
          policy: { maxMemoryPages: 16, fuelLimit: 20_000_000n, maxCallDepth: 64 },
          maxInputBytes: 200_000,
          maxOutputBytes: 524_288,
        });
      } catch (err) {
        wasmErr = err;
      }

      const nat = spawnSync(nativeBin, ["--raw-input", framePath, "--out", outPath], {
        encoding: "utf8",
      });
      const nativeBytes = nat.status === 0 ? fs.readFileSync(outPath) : null;
      return { wasmRes, wasmErr, nativeStatus: nat.status, nativeBytes, nativeStderr: nat.stderr };
    };

    // 1. Checked-in 5-service corpus (also verify reversed input order produces identical bytes)
    const checkedInFiles = ["api/users.api", "api/orders.api", "api/catalog.api", "api/billing.api", "api/auth.api"];
    const entriesA = checkedInFiles.map((rel) => ({
      path: rel,
      bytes: fs.readFileSync(path.join(EXAMPLE_DIR, rel)),
    }));
    const frameA = encodeInputFrame(entriesA);
    const frameB = encodeInputFrame([...entriesA].reverse());
    assert.deepEqual(frameA, frameB);

    const diffCheckedIn = runBoth(frameA);
    assert.equal(diffCheckedIn.wasmErr, null);
    assert.equal(diffCheckedIn.nativeStatus, 0);
    assert.equal(sha256Hex(diffCheckedIn.wasmRes.outputBytes), sha256Hex(diffCheckedIn.nativeBytes));
    assert.deepEqual(diffCheckedIn.wasmRes.outputBytes, Uint8Array.from(diffCheckedIn.nativeBytes));

    // Import and execute generated ES module directly
    const generatedModPath = path.join(tmpDir, "checked_in_out.mjs");
    fs.writeFileSync(generatedModPath, diffCheckedIn.wasmRes.outputBytes);
    const mod = await import(pathToFileURL(generatedModPath).href);
    assert.equal(mod.STATS.services, 5);
    assert.equal(mod.STATS.routes, 19);
    assert.equal(mod.matchRoute("POST", "/api/v2/orders/55/cancel")?.route.handler, "cancel_order");
    assert.equal(mod.validateValue("billing.Currency", "EUR"), true);
    assert.equal(mod.validateValue("billing.Currency", "XYZ"), false);

    // 2. Declaration-order & CRLF invariance (fields, variants, enums, types, routes reordered)
    const specOrder1 = [
      "service alpha 1 /a",
      "enum Color RED BLUE GREEN",
      "type Box",
      "  field z u32 required",
      "  field a string optional",
      "route GET /z get_z none Box none 10",
      "route POST /a post_a Box Box bearer 20",
    ].join("\n") + "\n";
    const specOrder2 = [
      "service alpha 1 /a",
      "type Box",
      "  field a string optional",
      "  field z u32 required",
      "enum Color GREEN RED BLUE",
      "route POST /a post_a Box Box bearer 20",
      "route GET /z get_z none Box none 10",
    ].join("\r\n") + "\r\n";
    const r1 = runBoth(encodeInputFrame([{ path: "a.api", bytes: enc.encode(specOrder1) }]));
    const r2 = runBoth(encodeInputFrame([{ path: "a.api", bytes: enc.encode(specOrder2) }]));
    assert.equal(r1.nativeStatus, 0);
    assert.equal(r2.nativeStatus, 0);
    assert.deepEqual(r1.wasmRes.outputBytes, Uint8Array.from(r1.nativeBytes));
    assert.deepEqual(r2.wasmRes.outputBytes, Uint8Array.from(r2.nativeBytes));
    // Verify ENUMS, TYPES, ROUTES sections are completely identical despite declaration reordering!
    const stripHeader = (buf) => {
      const txt = new TextDecoder().decode(buf);
      return txt.slice(txt.indexOf("export const ENUMS"));
    };
    assert.equal(stripHeader(r1.wasmRes.outputBytes), stripHeader(r2.wasmRes.outputBytes));

    // 3. Medium synthetic corpus (12 services, 72 routes)
    const medFrame = encodeInputFrame(generateSyntheticApiCorpus(12, 6));
    const diffMed = runBoth(medFrame);
    assert.equal(diffMed.wasmErr, null);
    assert.equal(diffMed.nativeStatus, 0);
    assert.equal(sha256Hex(diffMed.wasmRes.outputBytes), sha256Hex(diffMed.nativeBytes));

    // 4. Exhaustive negative error code parity (-1 .. -10)
    const validSmall = encodeInputFrame([{ path: "ok.api", bytes: enc.encode("service ok 1 /ok\n") }]);
    const tooManyServices = Array.from({ length: 130 }, (_, k) => `service s_${k} 1 /s${k}`).join("\n") + "\n";

    const negativeCases = [
      { label: "-1 bad magic", code: -1, frame: enc.encode("BAD_FRAME_HEADER_000000") },
      { label: "-2 truncated frame", code: -2, frame: validSmall.subarray(0, validSmall.length - 4) },
      {
        label: "-3 unknown directive / injection",
        code: -3,
        frame: encodeInputFrame([{ path: "x.api", bytes: enc.encode("service s 1 /s\nimport fs from 'node:fs'\n") }]),
      },
      {
        label: "-4 invalid identifier / method / auth",
        code: -4,
        frame: encodeInputFrame([
          { path: "x.api", bytes: enc.encode('service s 1 /s\nroute HACK /a h none none none 10\n') },
        ]),
      },
      {
        label: "-5 field before type / route before service",
        code: -5,
        frame: encodeInputFrame([{ path: "x.api", bytes: enc.encode("field orphan u32 required\n") }]),
      },
      {
        label: "-6 capacity exceeded (>128 services)",
        code: -6,
        frame: encodeInputFrame([{ path: "many.api", bytes: enc.encode(tooManyServices) }]),
      },
      {
        label: "-7 duplicate service name",
        code: -7,
        frame: encodeInputFrame([{ path: "d.api", bytes: enc.encode("service dup 1 /a\nservice dup 2 /b\n") }]),
      },
      {
        label: "-7 duplicate handler in service",
        code: -7,
        frame: encodeInputFrame([
          {
            path: "dh.api",
            bytes: enc.encode(
              "service s 1 /s\nroute GET /a same none none none 10\nroute GET /b same none none none 10\n",
            ),
          },
        ]),
      },
      {
        label: "-7 duplicate path param in route",
        code: -7,
        frame: encodeInputFrame([
          { path: "dp.api", bytes: enc.encode("service s 1 /s\nroute GET /:id/:id h none none none 10\n") },
        ]),
      },
      {
        label: "-8 invalid URL path (trailing slash / double slash)",
        code: -8,
        frame: encodeInputFrame([
          { path: "p.api", bytes: enc.encode("service s 1 /s\nroute GET /a//b h none none none 10\n") },
        ]),
      },
      {
        label: "-9 unresolved cross-service type ref",
        code: -9,
        frame: encodeInputFrame([
          { path: "u.api", bytes: enc.encode("service s 1 /s\ntype T\n  field x missing.Ghost required\n") },
        ]),
      },
      {
        label: "-10 structural route collision (:id vs :user_id)",
        code: -10,
        frame: encodeInputFrame([
          {
            path: "c.api",
            bytes: enc.encode(
              "service s 1 /users\n" +
                "route GET /:id get_a none none none 10\n" +
                "route GET /:user_id get_b none none none 10\n",
            ),
          },
        ]),
      },
    ];

    for (const nc of negativeCases) {
      const r = runBoth(nc.frame);
      assert.ok(
        r.wasmErr instanceof WasmExecutionError &&
          r.wasmErr.code === "GUEST_ERROR" &&
          r.wasmErr.details.guestCode === nc.code,
        `${nc.label}: expected Wasm GUEST_ERROR ${nc.code}, got ${r.wasmErr?.code} (${r.wasmErr?.details?.guestCode})`,
      );
      assert.equal(
        r.nativeStatus,
        100 + -nc.code,
        `${nc.label}: expected native exit ${100 + -nc.code}, got ${r.nativeStatus} (${r.nativeStderr})`,
      );
    }
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});
