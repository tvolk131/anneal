#!/usr/bin/env node
/**
 * Restricted deterministic WebAssembly generator runner.
 *
 * - Reads explicit declared inputs in canonical UTF-8 sorted path order.
 * - Validates and instruments the `.wasm` binary (zero imports, no FP/SIMD/threads/
 *   memory.grow/start, bounded memory, deterministic fuel & call-depth metering).
 * - Executes inside an isolated V8 VM context with a null-prototype empty import object
 *   and a defense-in-depth wall-clock execution timeout.
 * - Emits explicit deterministic output bytes (and optional deterministic JSON receipt).
 */

import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import vm from "node:vm";

import {
  DEFAULT_POLICY,
  TRAP_CODE,
  WasmPolicyError,
  validateAndInstrumentWasm,
} from "./validator.mjs";

export const INPUT_FRAME_MAGIC = new TextEncoder().encode("ANNEAL_WASM_IN\x00\x01");

export const DEFAULT_RUN_LIMITS = Object.freeze({
  timeoutMs: 2000,
  maxInputBytes: 256 * 1024, // 256 KiB
  maxOutputBytes: 256 * 1024, // 256 KiB
});

export class WasmExecutionError extends Error {
  constructor(code, message, details = {}) {
    super(message);
    this.name = "WasmExecutionError";
    this.code = code;
    this.details = details;
  }
}

export function sha256Hex(bytes) {
  return createHash("sha256").update(bytes).digest("hex");
}

function compareUtf8Bytes(a, b) {
  const len = Math.min(a.length, b.length);
  for (let i = 0; i < len; i++) {
    if (a[i] !== b[i]) return a[i] - b[i];
  }
  return a.length - b.length;
}

function normalizeLogicalPath(logicalPath) {
  const normalized = logicalPath.replace(/\\/g, "/");
  if (!normalized || normalized.startsWith("/")) {
    throw new WasmExecutionError(
      "INVALID_INPUT_PATH",
      `Input logical path must be relative and non-empty: "${logicalPath}"`,
    );
  }
  for (let i = 0; i < normalized.length; i++) {
    const ch = normalized.charCodeAt(i);
    if (ch < 0x20 || ch === 0x7f) {
      throw new WasmExecutionError(
        "INVALID_INPUT_PATH",
        `Input logical path contains control character 0x${ch.toString(16).padStart(2, "0")}: "${logicalPath}"`,
      );
    }
  }
  const parts = normalized.split("/");
  for (const part of parts) {
    if (!part || part === "." || part === "..") {
      throw new WasmExecutionError(
        "INVALID_INPUT_PATH",
        `Input logical path contains invalid segment: "${logicalPath}"`,
      );
    }
  }
  return normalized;
}

/**
 * Encode explicit `(path, bytes)` entries into a canonical, sorted byte frame.
 * File mtimes, inodes, permissions, directory traversal order, and host paths are excluded.
 *
 * Binary layout (little-endian):
 *   [16 bytes] "ANNEAL_WASM_IN\0\x01"
 *   [u32]      entry_count
 *   repeated entry_count times (sorted by UTF-8 path bytes):
 *     [u32]    path_len
 *     [bytes]  path_utf8
 *     [u32]    content_len
 *     [bytes]  content_bytes
 */
export function encodeInputFrame(entries) {
  const encoder = new TextEncoder();
  const prepared = entries.map((entry) => {
    const logicalPath = normalizeLogicalPath(entry.path);
    const pathBytes = encoder.encode(logicalPath);
    const contentBytes =
      entry.bytes instanceof Uint8Array ? entry.bytes : Uint8Array.from(entry.bytes);
    return { logicalPath, pathBytes, contentBytes };
  });

  prepared.sort((a, b) => compareUtf8Bytes(a.pathBytes, b.pathBytes));

  for (let i = 1; i < prepared.length; i++) {
    if (prepared[i].logicalPath === prepared[i - 1].logicalPath) {
      throw new WasmExecutionError(
        "DUPLICATE_INPUT_PATH",
        `Duplicate input logical path "${prepared[i].logicalPath}"`,
      );
    }
  }

  let totalBytes = INPUT_FRAME_MAGIC.length + 4;
  for (const item of prepared) {
    totalBytes += 4 + item.pathBytes.length + 4 + item.contentBytes.length;
  }

  const out = new Uint8Array(totalBytes);
  const view = new DataView(out.buffer);
  out.set(INPUT_FRAME_MAGIC, 0);
  let pos = INPUT_FRAME_MAGIC.length;
  view.setUint32(pos, prepared.length, true);
  pos += 4;

  for (const item of prepared) {
    view.setUint32(pos, item.pathBytes.length, true);
    pos += 4;
    out.set(item.pathBytes, pos);
    pos += item.pathBytes.length;
    view.setUint32(pos, item.contentBytes.length, true);
    pos += 4;
    out.set(item.contentBytes, pos);
    pos += item.contentBytes.length;
  }

  return out;
}

const VM_EXEC_SCRIPT = new vm.Script(
  `
  (function () {
    const mod = __compiledModule || new WebAssembly.Module(__wasmBytes);
    const imports = Object.create(null);
    const instance = new WebAssembly.Instance(mod, imports);
    const ex = instance.exports;
    __state.instanceExports = ex;

    const abiVersion = ex.anneal_abi_version();
    if (abiVersion !== 1) {
      __state.hostError = { code: "ABI_VIOLATION", message: "Unsupported anneal_abi_version: " + abiVersion };
      return null;
    }

    const mem = ex.memory;
    const memView = new Uint8Array(mem.buffer);
    const inputPtr = ex.anneal_input_ptr();
    const inputCap = ex.anneal_input_cap();

    if (inputPtr < 0 || inputCap < 0 || inputPtr + inputCap > memView.length) {
      __state.hostError = {
        code: "ABI_VIOLATION",
        message: "Guest input buffer [" + inputPtr + ".." + (inputPtr + inputCap) + ") out of linear memory (" + memView.length + " bytes)",
      };
      return null;
    }
    if (__inputBytes.length > inputCap) {
      __state.hostError = {
        code: "INPUT_LIMIT_EXCEEDED",
        message: "Input length " + __inputBytes.length + " exceeds guest anneal_input_cap " + inputCap,
      };
      return null;
    }

    memView.set(__inputBytes, inputPtr);

    const outLen = ex.anneal_generate(__inputBytes.length);
    if (outLen < 0) {
      __state.hostError = {
        code: "GUEST_ERROR",
        message: "Guest generator returned error code " + outLen,
        guestCode: outLen,
      };
      return null;
    }

    const outPtr = ex.anneal_output_ptr();
    const postMemView = new Uint8Array(mem.buffer);
    if (outLen > __maxOutputBytes) {
      __state.hostError = {
        code: "OUTPUT_BOUNDS_EXCEEDED",
        message: "Guest output length " + outLen + " exceeds maxOutputBytes " + __maxOutputBytes,
      };
      return null;
    }
    if (outPtr < 0 || outPtr + outLen > postMemView.length) {
      __state.hostError = {
        code: "OUTPUT_BOUNDS_EXCEEDED",
        message: "Guest output slice [" + outPtr + ".." + (outPtr + outLen) + ") out of linear memory (" + postMemView.length + " bytes)",
      };
      return null;
    }

    const copy = new Uint8Array(outLen);
    copy.set(postMemView.subarray(outPtr, outPtr + outLen));
    __state.memoryBytes = postMemView.length;
    return copy;
  })();
  `,
  { filename: "anneal-restricted-wasm-sandbox.js" },
);

function validateRunLimits({ timeoutMs, maxInputBytes, maxOutputBytes }) {
  if (!Number.isInteger(timeoutMs) || timeoutMs < 1 || timeoutMs > 600_000) {
    throw new WasmPolicyError(
      "INVALID_POLICY",
      `timeoutMs must be an integer in [1, 600000] (got ${timeoutMs})`,
    );
  }
  if (!Number.isInteger(maxInputBytes) || maxInputBytes < 0) {
    throw new WasmPolicyError(
      "INVALID_POLICY",
      `maxInputBytes must be a non-negative integer (got ${maxInputBytes})`,
    );
  }
  if (!Number.isInteger(maxOutputBytes) || maxOutputBytes < 0) {
    throw new WasmPolicyError(
      "INVALID_POLICY",
      `maxOutputBytes must be a non-negative integer (got ${maxOutputBytes})`,
    );
  }
}

/**
 * Validate, instrument, and pre-compile a restricted WebAssembly generator module
 * so multiple fresh isolated instances can be benchmarked or executed without
 * repeating static validation/compilation.
 */
export function prepareRestrictedWasmGenerator(wasmBytes, policy = {}) {
  const rawWasm = wasmBytes instanceof Uint8Array ? wasmBytes : Uint8Array.from(wasmBytes);
  const fuelLimit = BigInt(policy.fuelLimit ?? DEFAULT_POLICY.fuelLimit);
  const maxCallDepth = policy.maxCallDepth ?? DEFAULT_POLICY.maxCallDepth;
  const maxMemoryPages = policy.maxMemoryPages ?? DEFAULT_POLICY.maxMemoryPages;

  const validated = validateAndInstrumentWasm(rawWasm, {
    ...policy,
    fuelLimit,
    maxCallDepth,
    maxMemoryPages,
    requireGeneratorAbi: true,
  });

  const compiledModule = new WebAssembly.Module(validated.instrumentedBytes);
  return {
    rawWasm,
    moduleSha256: sha256Hex(rawWasm),
    instrumentedSha256: sha256Hex(validated.instrumentedBytes),
    instrumentedBytes: validated.instrumentedBytes,
    compiledModule,
    stats: validated.stats,
    policy: validated.policy,
    fuelLimit,
    maxCallDepth,
    maxMemoryPages,
  };
}

/**
 * Execute a prepared restricted WebAssembly generator inside a brand-new isolated
 * V8 context and fresh WebAssembly.Instance (zero shared state across calls).
 */
export function executePreparedWasmGenerator(
  prepared,
  {
    inputBytes = new Uint8Array(0),
    timeoutMs = DEFAULT_RUN_LIMITS.timeoutMs,
    maxInputBytes = DEFAULT_RUN_LIMITS.maxInputBytes,
    maxOutputBytes = DEFAULT_RUN_LIMITS.maxOutputBytes,
    useCompiledModule = true,
  } = {},
) {
  validateRunLimits({ timeoutMs, maxInputBytes, maxOutputBytes });
  const rawInput = inputBytes instanceof Uint8Array ? inputBytes : Uint8Array.from(inputBytes);

  if (rawInput.length > maxInputBytes) {
    throw new WasmExecutionError(
      "INPUT_LIMIT_EXCEEDED",
      `Input byte length ${rawInput.length} exceeds runner maxInputBytes ${maxInputBytes}`,
      { inputBytes: rawInput.length, maxInputBytes },
    );
  }

  const { fuelLimit, maxCallDepth, maxMemoryPages } = prepared;
  const state = {
    instanceExports: null,
    hostError: null,
    memoryBytes: 0,
  };

  // Fresh V8 context with only explicit byte buffers passed in (no Node globals, no host imports).
  const sandbox = Object.assign(Object.create(null), {
    __compiledModule: useCompiledModule ? prepared.compiledModule : null,
    __wasmBytes: useCompiledModule ? null : new Uint8Array(prepared.instrumentedBytes),
    __inputBytes: new Uint8Array(rawInput),
    __maxOutputBytes: maxOutputBytes,
    __state: state,
  });
  const context = vm.createContext(sandbox, {
    name: "anneal-restricted-wasm",
    codeGeneration: { strings: false, wasm: true },
  });

  let rawOut;
  try {
    rawOut = VM_EXEC_SCRIPT.runInContext(context, {
      timeout: timeoutMs,
      breakOnSigint: false,
    });
  } catch (err) {
    if (err && err.code === "ERR_SCRIPT_EXECUTION_TIMEOUT") {
      throw new WasmExecutionError(
        "EXECUTION_TIMEOUT",
        `Wall-clock safety timeout (${timeoutMs} ms) interrupted Wasm execution (note: wall-clock timeout is a host DoS guard, not a deterministic boundary)`,
        { timeoutMs },
      );
    }

    const ex = state.instanceExports;
    const trapCode = ex && ex.__anneal_trap_code ? Number(ex.__anneal_trap_code.value) : 0;
    const fuelRemaining = ex && ex.__anneal_fuel ? BigInt(ex.__anneal_fuel.value) : 0n;
    const peakCallDepth = ex && ex.__anneal_peak_depth ? Number(ex.__anneal_peak_depth.value) : 0;

    if (trapCode === TRAP_CODE.FUEL_EXHAUSTED) {
      throw new WasmExecutionError(
        "FUEL_EXHAUSTED",
        `Deterministic fuel budget exhausted (limit=${fuelLimit}, remaining=0, peakCallDepth=${peakCallDepth})`,
        {
          fuelLimit: fuelLimit.toString(),
          fuelUsed: fuelLimit.toString(),
          fuelRemaining: "0",
          peakCallDepth,
        },
      );
    }
    if (trapCode === TRAP_CODE.CALL_DEPTH_EXCEEDED) {
      throw new WasmExecutionError(
        "CALL_DEPTH_EXCEEDED",
        `Deterministic call depth limit exceeded (maxCallDepth=${maxCallDepth})`,
        {
          maxCallDepth,
          fuelLimit: fuelLimit.toString(),
          fuelRemaining: fuelRemaining.toString(),
        },
      );
    }

    throw new WasmExecutionError(
      "GUEST_TRAP",
      `WebAssembly guest trapped during execution: ${err?.message ?? String(err)}`,
      {
        trapCode,
        fuelRemaining: fuelRemaining.toString(),
        peakCallDepth,
      },
    );
  }

  if (state.hostError) {
    throw new WasmExecutionError(state.hostError.code, state.hostError.message, state.hostError);
  }

  // Copy output bytes back into the host realm's Uint8Array.
  const outputBytes = Uint8Array.from(rawOut);
  const ex = state.instanceExports;
  const fuelRemaining = BigInt(ex.__anneal_fuel.value);
  const fuelUsed = fuelLimit - fuelRemaining;
  const peakCallDepth = Number(ex.__anneal_peak_depth.value);

  // Deterministic execution receipt (deliberately excludes wall-clock timestamps/durations/host paths).
  const receipt = {
    schema: "anneal.wasm_generator.receipt.v1",
    module_sha256: prepared.moduleSha256,
    instrumented_sha256: prepared.instrumentedSha256,
    input_sha256: sha256Hex(rawInput),
    input_bytes: rawInput.length,
    output_sha256: sha256Hex(outputBytes),
    output_bytes: outputBytes.length,
    fuel_limit: fuelLimit.toString(),
    fuel_used: fuelUsed.toString(),
    fuel_remaining: fuelRemaining.toString(),
    max_call_depth: maxCallDepth,
    peak_call_depth: peakCallDepth,
    memory_pages: state.memoryBytes / 65536,
    max_memory_pages: maxMemoryPages,
    instructions_validated: prepared.stats.instructionsValidated,
    loops_instrumented: prepared.stats.loopsInstrumented,
    bulk_mem_ops_instrumented: prepared.stats.bulkMemOpsInstrumented,
    straight_line_checkpoints: prepared.stats.straightLineCheckpoints,
    custom_sections_stripped: prepared.stats.customSectionsStripped,
    bulk_memory_bytes_per_fuel: prepared.policy.bulkMemoryBytesPerFuel,
    imports_allowed: 0,
    float_allowed: false,
    simd_allowed: false,
    threads_allowed: false,
    memory_grow_allowed: false,
  };

  return { outputBytes, receipt };
}

/**
 * Validate, instrument, and execute a restricted WebAssembly generator module (cold path).
 */
export function runRestrictedWasmGenerator({
  wasmBytes,
  inputBytes = new Uint8Array(0),
  policy = {},
  timeoutMs = DEFAULT_RUN_LIMITS.timeoutMs,
  maxInputBytes = DEFAULT_RUN_LIMITS.maxInputBytes,
  maxOutputBytes = DEFAULT_RUN_LIMITS.maxOutputBytes,
}) {
  validateRunLimits({ timeoutMs, maxInputBytes, maxOutputBytes });
  const rawWasm = wasmBytes instanceof Uint8Array ? wasmBytes : Uint8Array.from(wasmBytes);
  const fuelLimit = BigInt(policy.fuelLimit ?? DEFAULT_POLICY.fuelLimit);
  const maxCallDepth = policy.maxCallDepth ?? DEFAULT_POLICY.maxCallDepth;
  const maxMemoryPages = policy.maxMemoryPages ?? DEFAULT_POLICY.maxMemoryPages;

  const validated = validateAndInstrumentWasm(rawWasm, {
    ...policy,
    fuelLimit,
    maxCallDepth,
    maxMemoryPages,
    requireGeneratorAbi: true,
  });

  const prepared = {
    rawWasm,
    moduleSha256: sha256Hex(rawWasm),
    instrumentedSha256: sha256Hex(validated.instrumentedBytes),
    instrumentedBytes: validated.instrumentedBytes,
    compiledModule: null,
    stats: validated.stats,
    policy: validated.policy,
    fuelLimit,
    maxCallDepth,
    maxMemoryPages,
  };

  return executePreparedWasmGenerator(prepared, {
    inputBytes,
    timeoutMs,
    maxInputBytes,
    maxOutputBytes,
    useCompiledModule: false,
  });
}

function parseStrictInt(flag, raw) {
  if (!/^[0-9]+$/.test(raw)) {
    throw new WasmPolicyError("INVALID_POLICY", `Flag ${flag} requires a non-negative integer (got "${raw}")`);
  }
  const val = Number(raw);
  if (!Number.isSafeInteger(val)) {
    throw new WasmPolicyError("INVALID_POLICY", `Flag ${flag} integer out of range: "${raw}"`);
  }
  return val;
}

function parseStrictBigInt(flag, raw) {
  if (!/^[0-9]+$/.test(raw)) {
    throw new WasmPolicyError("INVALID_POLICY", `Flag ${flag} requires a non-negative integer (got "${raw}")`);
  }
  return BigInt(raw);
}

function parseCliArgs(argv) {
  const opts = {
    wasm: null,
    inputs: [],
    rawInput: null,
    out: null,
    receipt: null,
    maxMemoryPages: DEFAULT_POLICY.maxMemoryPages,
    fuelLimit: DEFAULT_POLICY.fuelLimit,
    maxCallDepth: DEFAULT_POLICY.maxCallDepth,
    timeoutMs: DEFAULT_RUN_LIMITS.timeoutMs,
    maxInputBytes: DEFAULT_RUN_LIMITS.maxInputBytes,
    maxOutputBytes: DEFAULT_RUN_LIMITS.maxOutputBytes,
  };

  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    const next = () => {
      if (i + 1 >= argv.length) {
        throw new Error(`Missing value for ${arg}`);
      }
      return argv[++i];
    };
    switch (arg) {
      case "--wasm":
        opts.wasm = next();
        break;
      case "--input":
        opts.inputs.push(next());
        break;
      case "--raw-input":
        opts.rawInput = next();
        break;
      case "--out":
        opts.out = next();
        break;
      case "--receipt":
        opts.receipt = next();
        break;
      case "--max-memory-pages":
        opts.maxMemoryPages = parseStrictInt(arg, next());
        break;
      case "--fuel-limit":
        opts.fuelLimit = parseStrictBigInt(arg, next());
        break;
      case "--max-call-depth":
        opts.maxCallDepth = parseStrictInt(arg, next());
        break;
      case "--timeout-ms":
        opts.timeoutMs = parseStrictInt(arg, next());
        break;
      case "--max-input-bytes":
        opts.maxInputBytes = parseStrictInt(arg, next());
        break;
      case "--max-output-bytes":
        opts.maxOutputBytes = parseStrictInt(arg, next());
        break;
      default:
        throw new Error(`Unknown argument: ${arg}`);
    }
  }
  return opts;
}

export function runCli(argv = process.argv.slice(2)) {
  const opts = parseCliArgs(argv);
  if (!opts.wasm || !opts.out) {
    throw new Error("Usage: runner.mjs --wasm <file.wasm> --out <output> [--input <path>...] [--receipt <json>]");
  }
  if (opts.rawInput && opts.inputs.length > 0) {
    throw new Error("Specify either --raw-input or --input, not both");
  }

  const wasmBytes = fs.readFileSync(opts.wasm);
  let inputBytes;
  if (opts.rawInput) {
    inputBytes = fs.readFileSync(opts.rawInput);
  } else {
    const entries = opts.inputs.map((spec) => {
      const eqIdx = spec.indexOf("=");
      if (eqIdx > 0) {
        const logicalPath = spec.slice(0, eqIdx);
        const diskPath = spec.slice(eqIdx + 1);
        return { path: logicalPath, bytes: fs.readFileSync(diskPath) };
      }
      return { path: spec, bytes: fs.readFileSync(spec) };
    });
    inputBytes = encodeInputFrame(entries);
  }

  const { outputBytes, receipt } = runRestrictedWasmGenerator({
    wasmBytes,
    inputBytes,
    policy: {
      maxMemoryPages: opts.maxMemoryPages,
      fuelLimit: opts.fuelLimit,
      maxCallDepth: opts.maxCallDepth,
    },
    timeoutMs: opts.timeoutMs,
    maxInputBytes: opts.maxInputBytes,
    maxOutputBytes: opts.maxOutputBytes,
  });

  fs.mkdirSync(path.dirname(path.resolve(opts.out)), { recursive: true });
  fs.writeFileSync(opts.out, outputBytes);

  if (opts.receipt) {
    fs.mkdirSync(path.dirname(path.resolve(opts.receipt)), { recursive: true });
    fs.writeFileSync(opts.receipt, JSON.stringify(receipt, null, 2) + "\n", "utf8");
  }

  return receipt;
}

const thisFile = fileURLToPath(import.meta.url);
if (process.argv[1] && path.resolve(process.argv[1]) === path.resolve(thisFile)) {
  try {
    runCli();
  } catch (err) {
    const code = err instanceof WasmPolicyError || err instanceof WasmExecutionError ? err.code : "CLI_ERROR";
    process.stderr.write(`[${code}] ${err.message}\n`);
    process.exit(1);
  }
}
