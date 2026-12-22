/**
 * Strict fail-closed WebAssembly validator and deterministic fuel/call-depth instrumentor.
 *
 * Enforces a restricted deterministic WebAssembly profile:
 * - Zero host imports (no WASI, no ambient time/RNG/filesystem/network/env).
 * - No `start` section (no pre-budget execution during instantiation).
 * - Single, non-shared, explicitly max-bounded linear memory; no `memory.grow` or `table.grow`.
 * - Strict integer-only (`i32`/`i64`) value-type & opcode allowlist:
 *   rejects floating-point (`f32`/`f64`) types & opcodes (eliminating NaN bit-pattern
 *   nondeterminism), SIMD / relaxed SIMD (`0xfd`), threads / atomics (`0xfe`),
 *   reference types (`externref`), exceptions, and unknown extensions.
 * - Deterministic bytecode instrumentation for work metering (`__anneal_fuel`) and
 *   call-stack depth bounding (`__anneal_depth` / `__anneal_peak_depth`).
 */

import {
  BLOCKTYPE,
  EXPORT_KIND,
  IMPORT_KIND,
  OP,
  SECTION_ID,
  VALTYPE,
  WASM_MAGIC,
  WASM_VERSION,
  concatBytes,
  decodeS32,
  decodeS33,
  decodeS64,
  decodeString,
  decodeU32,
  encodeS32,
  encodeS64,
  encodeSection,
  encodeString,
  encodeU32,
} from "./wasm_codec.mjs";

export const TRAP_CODE = Object.freeze({
  NONE: 0,
  FUEL_EXHAUSTED: 1,
  CALL_DEPTH_EXCEEDED: 2,
});

export const DEFAULT_POLICY = Object.freeze({
  maxModuleBytes: 1024 * 1024, // 1 MiB
  maxMemoryPages: 16, // 16 * 64 KiB = 1 MiB
  maxFunctions: 512,
  maxGlobals: 256,
  maxTables: 1,
  maxTableSize: 256,
  maxLocalsPerFunction: 4096,
  maxControlDepth: 64,
  maxInstructionsPerModule: 200_000,
  maxBrTableTargets: 1024,
  maxDataSegments: 256,
  maxTotalDataBytes: 512 * 1024,
  straightLineInstructionQuantum: 64,
  fuelLimit: 500_000n,
  maxCallDepth: 64,
  bulkMemoryFuelCost: 256n,
  bulkMemoryBytesPerFuel: 64n,
  stripCustomSections: true,
  requireGeneratorAbi: true,
});

export class WasmPolicyError extends Error {
  constructor(code, message, details = {}) {
    super(message);
    this.name = "WasmPolicyError";
    this.code = code;
    this.details = details;
  }
}

const SECTION_ORDER_RANK = new Map([
  [SECTION_ID.TYPE, 1],
  [SECTION_ID.IMPORT, 2],
  [SECTION_ID.FUNCTION, 3],
  [SECTION_ID.TABLE, 4],
  [SECTION_ID.MEMORY, 5],
  [SECTION_ID.GLOBAL, 6],
  [SECTION_ID.EXPORT, 7],
  [SECTION_ID.START, 8],
  [SECTION_ID.ELEMENT, 9],
  [SECTION_ID.DATA_COUNT, 10],
  [SECTION_ID.CODE, 11],
  [SECTION_ID.DATA, 12],
]);

const FLOAT_OPCODES = new Set([
  0x2a, 0x2b, // f32.load, f64.load
  0x38, 0x39, // f32.store, f64.store
  0x43, 0x44, // f32.const, f64.const
  // f32 / f64 comparisons
  0x5b, 0x5c, 0x5d, 0x5e, 0x5f, 0x60, 0x61, 0x62, 0x63, 0x64, 0x65, 0x66,
  // f32 / f64 arithmetic
  0x8b, 0x8c, 0x8d, 0x8e, 0x8f, 0x90, 0x91, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98,
  0x99, 0x9a, 0x9b, 0x9c, 0x9d, 0x9e, 0x9f, 0xa0, 0xa1, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6,
  // float <-> int conversions and reinterpretations
  0xa8, 0xa9, 0xaa, 0xab,
  0xae, 0xaf, 0xb0, 0xb1, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xbb,
  0xbc, 0xbd, 0xbe, 0xbf,
]);

const INTEGER_MEM_OPCODES = new Set([
  0x28, 0x29, 0x2c, 0x2d, 0x2e, 0x2f, 0x30, 0x31, 0x32, 0x33, 0x34, 0x35,
  0x36, 0x37, 0x3a, 0x3b, 0x3c, 0x3d, 0x3e,
]);

const ZERO_IMMEDIATE_INT_OPCODES = new Set([
  // i32 / i64 comparisons
  0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x4b, 0x4c, 0x4d, 0x4e, 0x4f,
  0x50, 0x51, 0x52, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a,
  // i32 / i64 arithmetic & bitwise
  0x67, 0x68, 0x69, 0x6a, 0x6b, 0x6c, 0x6d, 0x6e, 0x6f, 0x70, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78,
  0x79, 0x7a, 0x7b, 0x7c, 0x7d, 0x7e, 0x7f, 0x80, 0x81, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a,
  // integer conversions & sign extensions
  0xa7, 0xac, 0xad, 0xc0, 0xc1, 0xc2, 0xc3, 0xc4,
]);

function hexByte(b) {
  return `0x${b.toString(16).padStart(2, "0")}`;
}

function assertAllowedValType(vt, context) {
  if (vt === VALTYPE.I32 || vt === VALTYPE.I64) {
    return;
  }
  if (vt === VALTYPE.F32 || vt === VALTYPE.F64) {
    throw new WasmPolicyError(
      "DISALLOWED_FLOAT_TYPE",
      `Floating-point value type ${hexByte(vt)} is disallowed in strict deterministic profile (${context})`,
      { valType: hexByte(vt), context },
    );
  }
  throw new WasmPolicyError(
    "DISALLOWED_VALUE_TYPE",
    `Value type ${hexByte(vt)} is disallowed in strict deterministic profile (${context})`,
    { valType: hexByte(vt), context },
  );
}

function importKindName(kind) {
  switch (kind) {
    case IMPORT_KIND.FUNC:
      return "func";
    case IMPORT_KIND.TABLE:
      return "table";
    case IMPORT_KIND.MEMORY:
      return "memory";
    case IMPORT_KIND.GLOBAL:
      return "global";
    default:
      return `unknown(${hexByte(kind)})`;
  }
}

function validateConstInitExpr(bytes, start, end, context) {
  let pos = start;
  if (pos >= end) {
    throw new WasmPolicyError("INVALID_WASM_BINARY", `Empty init expression in ${context}`);
  }
  const op = bytes[pos++];
  let constValue = null;
  if (op === OP.I32_CONST) {
    const dec = decodeS32(bytes, pos, end);
    constValue = dec.value;
    pos = dec.next;
  } else if (op === OP.I64_CONST) {
    const dec = decodeS64(bytes, pos, end);
    constValue = dec.value;
    pos = dec.next;
  } else if (op === OP.F32_CONST || op === OP.F64_CONST) {
    throw new WasmPolicyError(
      "DISALLOWED_FLOAT_OPCODE",
      `Floating-point constant opcode ${hexByte(op)} disallowed in ${context}`,
      { opcode: hexByte(op), context },
    );
  } else {
    throw new WasmPolicyError(
      "DISALLOWED_OPCODE",
      `Disallowed init expression opcode ${hexByte(op)} in ${context}`,
      { opcode: hexByte(op), context },
    );
  }
  if (pos >= end || bytes[pos] !== OP.END) {
    throw new WasmPolicyError("INVALID_WASM_BINARY", `Init expression in ${context} missing END`);
  }
  return { next: pos + 1, op, constValue };
}

function buildBulkMemoryFuelCharge(
  fuelGlobalIdx,
  trapGlobalIdx,
  lenGlobalIdx,
  costGlobalIdx,
  baseCost,
  bytesPerFuel,
) {
  return [
    // Stack top is [len: i32]; spill into private global, compute baseCost + (u64(len) / bytesPerFuel).
    OP.GLOBAL_SET,
    ...encodeU32(lenGlobalIdx),
    OP.GLOBAL_GET,
    ...encodeU32(lenGlobalIdx),
    OP.I64_EXTEND_I32_U,
    OP.I64_CONST,
    ...encodeS64(bytesPerFuel),
    OP.I64_DIV_U,
    OP.I64_CONST,
    ...encodeS64(baseCost),
    OP.I64_ADD,
    OP.GLOBAL_SET,
    ...encodeU32(costGlobalIdx),
    OP.GLOBAL_GET,
    ...encodeU32(fuelGlobalIdx),
    OP.GLOBAL_GET,
    ...encodeU32(costGlobalIdx),
    OP.I64_LT_S,
    OP.IF,
    BLOCKTYPE.EMPTY,
    OP.I32_CONST,
    ...encodeS32(TRAP_CODE.FUEL_EXHAUSTED),
    OP.GLOBAL_SET,
    ...encodeU32(trapGlobalIdx),
    OP.I64_CONST,
    ...encodeS64(0n),
    OP.GLOBAL_SET,
    ...encodeU32(fuelGlobalIdx),
    OP.UNREACHABLE,
    OP.END,
    OP.GLOBAL_GET,
    ...encodeU32(fuelGlobalIdx),
    OP.GLOBAL_GET,
    ...encodeU32(costGlobalIdx),
    OP.I64_SUB,
    OP.GLOBAL_SET,
    ...encodeU32(fuelGlobalIdx),
    // Restore original len operand onto value stack.
    OP.GLOBAL_GET,
    ...encodeU32(lenGlobalIdx),
  ];
}

function assertPositiveInt(name, val, max = Number.MAX_SAFE_INTEGER) {
  if (!Number.isInteger(val) || val < 1 || val > max) {
    throw new WasmPolicyError(
      "INVALID_POLICY",
      `Policy parameter "${name}" must be an integer in [1, ${max}] (got ${val})`,
      { parameter: name, value: String(val) },
    );
  }
}

function assertPositiveBigInt(name, val, max = (1n << 62n) - 1n) {
  if (typeof val !== "bigint" || val < 1n || val > max) {
    throw new WasmPolicyError(
      "INVALID_POLICY",
      `Policy parameter "${name}" must be a BigInt in [1, ${max}] (got ${val})`,
      { parameter: name, value: String(val) },
    );
  }
}

function buildFuelCharge(fuelGlobalIdx, trapGlobalIdx, cost) {
  return [
    OP.GLOBAL_GET,
    ...encodeU32(fuelGlobalIdx),
    OP.I64_CONST,
    ...encodeS64(cost),
    OP.I64_LT_S,
    OP.IF,
    BLOCKTYPE.EMPTY,
    OP.I32_CONST,
    ...encodeS32(TRAP_CODE.FUEL_EXHAUSTED),
    OP.GLOBAL_SET,
    ...encodeU32(trapGlobalIdx),
    OP.I64_CONST,
    ...encodeS64(0n),
    OP.GLOBAL_SET,
    ...encodeU32(fuelGlobalIdx),
    OP.UNREACHABLE,
    OP.END,
    OP.GLOBAL_GET,
    ...encodeU32(fuelGlobalIdx),
    OP.I64_CONST,
    ...encodeS64(cost),
    OP.I64_SUB,
    OP.GLOBAL_SET,
    ...encodeU32(fuelGlobalIdx),
  ];
}

function buildDepthEnter(depthGlobalIdx, peakGlobalIdx, trapGlobalIdx, maxCallDepth) {
  return [
    OP.GLOBAL_GET,
    ...encodeU32(depthGlobalIdx),
    OP.I32_CONST,
    ...encodeS32(1),
    OP.I32_ADD,
    OP.GLOBAL_SET,
    ...encodeU32(depthGlobalIdx),
    OP.GLOBAL_GET,
    ...encodeU32(depthGlobalIdx),
    OP.I32_CONST,
    ...encodeS32(maxCallDepth),
    OP.I32_GT_U,
    OP.IF,
    BLOCKTYPE.EMPTY,
    OP.I32_CONST,
    ...encodeS32(TRAP_CODE.CALL_DEPTH_EXCEEDED),
    OP.GLOBAL_SET,
    ...encodeU32(trapGlobalIdx),
    OP.UNREACHABLE,
    OP.END,
    OP.GLOBAL_GET,
    ...encodeU32(depthGlobalIdx),
    OP.GLOBAL_GET,
    ...encodeU32(peakGlobalIdx),
    OP.I32_GT_U,
    OP.IF,
    BLOCKTYPE.EMPTY,
    OP.GLOBAL_GET,
    ...encodeU32(depthGlobalIdx),
    OP.GLOBAL_SET,
    ...encodeU32(peakGlobalIdx),
    OP.END,
  ];
}

function buildDepthExit(depthGlobalIdx) {
  return [
    OP.GLOBAL_GET,
    ...encodeU32(depthGlobalIdx),
    OP.I32_CONST,
    ...encodeS32(1),
    OP.I32_SUB,
    OP.GLOBAL_SET,
    ...encodeU32(depthGlobalIdx),
  ];
}

function signatureMatches(typeObj, expectedParams, expectedResults) {
  if (!typeObj) return false;
  if (typeObj.params.length !== expectedParams.length) return false;
  if (typeObj.results.length !== expectedResults.length) return false;
  for (let i = 0; i < expectedParams.length; i++) {
    if (typeObj.params[i] !== expectedParams[i]) return false;
  }
  for (let i = 0; i < expectedResults.length; i++) {
    if (typeObj.results[i] !== expectedResults[i]) return false;
  }
  return true;
}

/**
 * Validate a raw WebAssembly binary against the strict deterministic profile and
 * produce a fuel- and call-depth-instrumented WebAssembly binary.
 *
 * @param {Uint8Array} rawBytes
 * @param {Partial<typeof DEFAULT_POLICY>} [policyOverrides]
 */
export function validateAndInstrumentWasm(rawBytes, policyOverrides = {}) {
  const bytes = rawBytes instanceof Uint8Array ? rawBytes : Uint8Array.from(rawBytes);
  let fuelLimit;
  let bulkMemoryFuelCost;
  let bulkMemoryBytesPerFuel;
  try {
    fuelLimit = BigInt(policyOverrides.fuelLimit ?? DEFAULT_POLICY.fuelLimit);
    bulkMemoryFuelCost = BigInt(
      policyOverrides.bulkMemoryFuelCost ?? DEFAULT_POLICY.bulkMemoryFuelCost,
    );
    bulkMemoryBytesPerFuel = BigInt(
      policyOverrides.bulkMemoryBytesPerFuel ?? DEFAULT_POLICY.bulkMemoryBytesPerFuel,
    );
  } catch (err) {
    throw new WasmPolicyError("INVALID_POLICY", `Invalid BigInt policy value: ${err.message}`);
  }
  const policy = {
    ...DEFAULT_POLICY,
    ...policyOverrides,
    fuelLimit,
    bulkMemoryFuelCost,
    bulkMemoryBytesPerFuel,
  };

  assertPositiveInt("maxModuleBytes", policy.maxModuleBytes);
  assertPositiveInt("maxMemoryPages", policy.maxMemoryPages, 65536);
  assertPositiveInt("maxFunctions", policy.maxFunctions);
  assertPositiveInt("maxGlobals", policy.maxGlobals);
  assertPositiveInt("maxTables", policy.maxTables);
  assertPositiveInt("maxTableSize", policy.maxTableSize);
  assertPositiveInt("maxLocalsPerFunction", policy.maxLocalsPerFunction);
  assertPositiveInt("maxControlDepth", policy.maxControlDepth, 4096);
  assertPositiveInt("maxInstructionsPerModule", policy.maxInstructionsPerModule);
  assertPositiveInt("maxBrTableTargets", policy.maxBrTableTargets);
  assertPositiveInt("maxDataSegments", policy.maxDataSegments);
  assertPositiveInt("maxTotalDataBytes", policy.maxTotalDataBytes);
  assertPositiveInt("straightLineInstructionQuantum", policy.straightLineInstructionQuantum);
  assertPositiveInt("maxCallDepth", policy.maxCallDepth, 65536);
  assertPositiveBigInt("fuelLimit", policy.fuelLimit);
  assertPositiveBigInt("bulkMemoryFuelCost", policy.bulkMemoryFuelCost, 1_000_000_000_000n);
  assertPositiveBigInt("bulkMemoryBytesPerFuel", policy.bulkMemoryBytesPerFuel, 1_000_000_000n);

  if (bytes.length > policy.maxModuleBytes) {
    throw new WasmPolicyError(
      "MODULE_SIZE_EXCEEDED",
      `Wasm module size ${bytes.length} exceeds limit ${policy.maxModuleBytes}`,
      { moduleBytes: bytes.length, maxModuleBytes: policy.maxModuleBytes },
    );
  }

  if (bytes.length < 8) {
    throw new WasmPolicyError(
      "INVALID_WASM_BINARY",
      `Wasm binary too short (${bytes.length} bytes)`,
    );
  }
  for (let i = 0; i < 4; i++) {
    if (bytes[i] !== WASM_MAGIC[i]) {
      throw new WasmPolicyError("INVALID_WASM_BINARY", "Invalid WebAssembly magic header");
    }
    if (bytes[4 + i] !== WASM_VERSION[i]) {
      throw new WasmPolicyError("INVALID_WASM_BINARY", "Unsupported WebAssembly binary version");
    }
  }

  // Parse top-level sections in canonical order.
  const sections = [];
  let offset = 8;
  let lastRank = 0;
  try {
    while (offset < bytes.length) {
      const id = bytes[offset++];
      if (id !== SECTION_ID.CUSTOM && !SECTION_ORDER_RANK.has(id)) {
        throw new WasmPolicyError(
          "DISALLOWED_SECTION",
          `Unknown or disallowed Wasm section ID ${id}`,
          { sectionId: id },
        );
      }
      if (id !== SECTION_ID.CUSTOM) {
        const rank = SECTION_ORDER_RANK.get(id);
        if (rank <= lastRank) {
          throw new WasmPolicyError(
            "INVALID_WASM_BINARY",
            `Out-of-order or duplicate Wasm section ID ${id}`,
            { sectionId: id },
          );
        }
        lastRank = rank;
      }
      const { value: size, next: payloadStart } = decodeU32(bytes, offset, bytes.length);
      const payloadEnd = payloadStart + size;
      if (payloadEnd > bytes.length) {
        throw new WasmPolicyError(
          "INVALID_WASM_BINARY",
          `Section ${id} length ${size} exceeds binary size ${bytes.length}`,
        );
      }
      sections.push({
        id,
        payload: bytes.subarray(payloadStart, payloadEnd),
      });
      offset = payloadEnd;
    }
  } catch (err) {
    if (err instanceof WasmPolicyError) throw err;
    throw new WasmPolicyError("INVALID_WASM_BINARY", `Failed decoding Wasm sections: ${err.message}`);
  }

  // Decoded metadata
  const types = [];
  const funcTypeIndices = [];
  const tables = [];
  const memories = [];
  let originalGlobalCount = 0;
  let originalGlobalBodyBytes = new Uint8Array(0);
  const exportsList = [];
  const exportsMap = new Map();
  let codeSectionPayload = null;
  let hasDataCount = false;
  let declaredDataCount = 0;
  let actualDataCount = 0;

  try {
    for (const sec of sections) {
      const p = sec.payload;
      let pos = 0;
      const end = p.length;

      switch (sec.id) {
        case SECTION_ID.CUSTOM: {
          // Validate custom section name UTF-8 framing.
          decodeString(p, 0, end);
          break;
        }

        case SECTION_ID.TYPE: {
          const cnt = decodeU32(p, pos, end);
          pos = cnt.next;
          for (let i = 0; i < cnt.value; i++) {
            if (pos >= end || p[pos++] !== 0x60) {
              throw new WasmPolicyError(
                "DISALLOWED_VALUE_TYPE",
                `Unsupported type constructor at type index ${i}`,
              );
            }
            const pCnt = decodeU32(p, pos, end);
            pos = pCnt.next;
            const params = [];
            for (let j = 0; j < pCnt.value; j++) {
              if (pos >= end) throw new Error("EOF in type params");
              const vt = p[pos++];
              assertAllowedValType(vt, `type[${i}].param[${j}]`);
              params.push(vt);
            }
            const rCnt = decodeU32(p, pos, end);
            pos = rCnt.next;
            const results = [];
            for (let j = 0; j < rCnt.value; j++) {
              if (pos >= end) throw new Error("EOF in type results");
              const vt = p[pos++];
              assertAllowedValType(vt, `type[${i}].result[${j}]`);
              results.push(vt);
            }
            types.push({ params, results });
          }
          if (pos !== end) throw new Error("Trailing bytes in Type section");
          break;
        }

        case SECTION_ID.IMPORT: {
          const cnt = decodeU32(p, pos, end);
          pos = cnt.next;
          if (cnt.value > 0) {
            // Decode first import (and list all) for actionable error diagnostics.
            const modDec = decodeString(p, pos, end);
            pos = modDec.next;
            const nameDec = decodeString(p, pos, end);
            pos = nameDec.next;
            const kind = pos < end ? p[pos] : 0xff;
            throw new WasmPolicyError(
              "DISALLOWED_IMPORT",
              `Disallowed host import "${modDec.value}.${nameDec.value}" (${importKindName(kind)}): restricted generator profile permits zero imports`,
              {
                importCount: cnt.value,
                module: modDec.value,
                name: nameDec.value,
                kind: importKindName(kind),
              },
            );
          }
          if (pos !== end) throw new Error("Trailing bytes in Import section");
          break;
        }

        case SECTION_ID.FUNCTION: {
          const cnt = decodeU32(p, pos, end);
          pos = cnt.next;
          if (cnt.value > policy.maxFunctions) {
            throw new WasmPolicyError(
              "FUNCTION_LIMIT_EXCEEDED",
              `Function count ${cnt.value} exceeds limit ${policy.maxFunctions}`,
              { functionCount: cnt.value, maxFunctions: policy.maxFunctions },
            );
          }
          for (let i = 0; i < cnt.value; i++) {
            const tidx = decodeU32(p, pos, end);
            pos = tidx.next;
            if (tidx.value >= types.length) {
              throw new Error(`Function ${i} references invalid type index ${tidx.value}`);
            }
            funcTypeIndices.push(tidx.value);
          }
          if (pos !== end) throw new Error("Trailing bytes in Function section");
          break;
        }

        case SECTION_ID.TABLE: {
          const cnt = decodeU32(p, pos, end);
          pos = cnt.next;
          if (cnt.value > policy.maxTables) {
            throw new WasmPolicyError(
              "TABLE_LIMIT_EXCEEDED",
              `Table count ${cnt.value} exceeds limit ${policy.maxTables}`,
              { tableCount: cnt.value, maxTables: policy.maxTables },
            );
          }
          for (let i = 0; i < cnt.value; i++) {
            if (pos >= end) throw new Error("EOF in Table section");
            const elemType = p[pos++];
            if (elemType !== VALTYPE.FUNCREF) {
              throw new WasmPolicyError(
                "DISALLOWED_VALUE_TYPE",
                `Table element type ${hexByte(elemType)} disallowed (only funcref tables permitted)`,
              );
            }
            if (pos >= end) throw new Error("EOF in Table limits");
            const flags = p[pos++];
            if (flags !== 0x01) {
              throw new WasmPolicyError(
                "TABLE_LIMIT_EXCEEDED",
                `Table ${i} must declare an explicit maximum bound (flags=${hexByte(flags)})`,
              );
            }
            const minDec = decodeU32(p, pos, end);
            pos = minDec.next;
            const maxDec = decodeU32(p, pos, end);
            pos = maxDec.next;
            if (minDec.value > maxDec.value) {
              throw new Error(`Table ${i} min ${minDec.value} > max ${maxDec.value}`);
            }
            if (maxDec.value > policy.maxTableSize) {
              throw new WasmPolicyError(
                "TABLE_LIMIT_EXCEEDED",
                `Table ${i} max size ${maxDec.value} exceeds limit ${policy.maxTableSize}`,
                { max: maxDec.value, limit: policy.maxTableSize },
              );
            }
            tables.push({ min: minDec.value, max: maxDec.value });
          }
          if (pos !== end) throw new Error("Trailing bytes in Table section");
          break;
        }

        case SECTION_ID.MEMORY: {
          const cnt = decodeU32(p, pos, end);
          pos = cnt.next;
          if (cnt.value > 1) {
            throw new WasmPolicyError(
              "MULTIPLE_MEMORIES_DISALLOWED",
              `Module declares ${cnt.value} memories; strict profile allows at most 1 linear memory`,
              { memoryCount: cnt.value },
            );
          }
          for (let i = 0; i < cnt.value; i++) {
            if (pos >= end) throw new Error("EOF in Memory limits");
            const flags = p[pos++];
            if ((flags & 0x02) !== 0) {
              throw new WasmPolicyError(
                "SHARED_MEMORY_DISALLOWED",
                "Shared linear memory (threads proposal) is disallowed in strict deterministic profile",
                { flags: hexByte(flags) },
              );
            }
            if ((flags & 0x04) !== 0) {
              throw new WasmPolicyError(
                "MEMORY_LIMIT_EXCEEDED",
                "Memory64 is disallowed in strict deterministic profile",
                { flags: hexByte(flags) },
              );
            }
            if ((flags & ~0x01) !== 0) {
              throw new WasmPolicyError(
                "INVALID_WASM_BINARY",
                `Unsupported memory limits flags ${hexByte(flags)}`,
              );
            }
            const minDec = decodeU32(p, pos, end);
            pos = minDec.next;
            if ((flags & 0x01) === 0) {
              throw new WasmPolicyError(
                "MEMORY_MAX_REQUIRED",
                "Linear memory must declare an explicit maximum page limit",
                { minPages: minDec.value },
              );
            }
            const maxDec = decodeU32(p, pos, end);
            pos = maxDec.next;
            if (minDec.value > maxDec.value) {
              throw new Error(`Memory minPages ${minDec.value} > maxPages ${maxDec.value}`);
            }
            if (maxDec.value > policy.maxMemoryPages) {
              throw new WasmPolicyError(
                "MEMORY_LIMIT_EXCEEDED",
                `Memory maxPages ${maxDec.value} exceeds policy limit ${policy.maxMemoryPages}`,
                { minPages: minDec.value, maxPages: maxDec.value, limit: policy.maxMemoryPages },
              );
            }
            memories.push({ minPages: minDec.value, maxPages: maxDec.value });
          }
          if (pos !== end) throw new Error("Trailing bytes in Memory section");
          break;
        }

        case SECTION_ID.GLOBAL: {
          const cnt = decodeU32(p, pos, end);
          pos = cnt.next;
          if (cnt.value > policy.maxGlobals) {
            throw new WasmPolicyError(
              "GLOBAL_LIMIT_EXCEEDED",
              `Global count ${cnt.value} exceeds limit ${policy.maxGlobals}`,
              { globalCount: cnt.value, maxGlobals: policy.maxGlobals },
            );
          }
          originalGlobalCount = cnt.value;
          const entriesStart = pos;
          for (let i = 0; i < cnt.value; i++) {
            if (pos + 2 > end) throw new Error("EOF in Global entry");
            const vt = p[pos++];
            assertAllowedValType(vt, `global[${i}]`);
            const mut = p[pos++];
            if (mut !== 0x00 && mut !== 0x01) {
              throw new Error(`Invalid global mutability ${hexByte(mut)}`);
            }
            pos = validateConstInitExpr(p, pos, end, `global[${i}]`).next;
          }
          if (pos !== end) throw new Error("Trailing bytes in Global section");
          originalGlobalBodyBytes = p.subarray(entriesStart, end);
          break;
        }

        case SECTION_ID.EXPORT: {
          const cnt = decodeU32(p, pos, end);
          pos = cnt.next;
          for (let i = 0; i < cnt.value; i++) {
            const nameDec = decodeString(p, pos, end);
            pos = nameDec.next;
            if (pos >= end) throw new Error("EOF in Export entry");
            const kind = p[pos++];
            const idxDec = decodeU32(p, pos, end);
            pos = idxDec.next;
            if (nameDec.value.startsWith("__anneal_")) {
              throw new WasmPolicyError(
                "RESERVED_EXPORT_NAME",
                `Export name "${nameDec.value}" uses reserved instrumentation prefix "__anneal_"`,
                { name: nameDec.value },
              );
            }
            if (exportsMap.has(nameDec.value)) {
              throw new WasmPolicyError(
                "INVALID_WASM_BINARY",
                `Duplicate export name "${nameDec.value}"`,
              );
            }
            const entry = { name: nameDec.value, kind, index: idxDec.value };
            exportsList.push(entry);
            exportsMap.set(nameDec.value, entry);
          }
          if (pos !== end) throw new Error("Trailing bytes in Export section");
          break;
        }

        case SECTION_ID.START: {
          const fnDec = decodeU32(p, pos, end);
          throw new WasmPolicyError(
            "DISALLOWED_START_SECTION",
            `Wasm start section (func ${fnDec.value}) is disallowed: no code may run during instantiation before input and budget setup`,
            { startFunc: fnDec.value },
          );
        }

        case SECTION_ID.ELEMENT: {
          const cnt = decodeU32(p, pos, end);
          pos = cnt.next;
          for (let i = 0; i < cnt.value; i++) {
            const segFlags = decodeU32(p, pos, end);
            pos = segFlags.next;
            if (segFlags.value !== 0x00) {
              throw new WasmPolicyError(
                "DISALLOWED_OPCODE",
                `Only active table-0 funcref element segments (flags=0) are allowed (got ${segFlags.value})`,
              );
            }
            const initRes = validateConstInitExpr(p, pos, end, `element[${i}]`);
            pos = initRes.next;
            const fnCnt = decodeU32(p, pos, end);
            pos = fnCnt.next;
            if (
              tables.length === 0 ||
              initRes.op !== OP.I32_CONST ||
              initRes.constValue < 0 ||
              initRes.constValue + fnCnt.value > tables[0].min
            ) {
              throw new WasmPolicyError(
                "ELEMENT_SEGMENT_OUT_OF_BOUNDS",
                `Element segment ${i} [${initRes.constValue}..${Number(initRes.constValue) + fnCnt.value}) exceeds table 0 min size`,
              );
            }
            for (let j = 0; j < fnCnt.value; j++) {
              const fnIdx = decodeU32(p, pos, end);
              pos = fnIdx.next;
              if (fnIdx.value >= funcTypeIndices.length) {
                throw new Error(`Element segment references invalid func ${fnIdx.value}`);
              }
            }
          }
          if (pos !== end) throw new Error("Trailing bytes in Element section");
          break;
        }

        case SECTION_ID.DATA_COUNT: {
          const cnt = decodeU32(p, pos, end);
          pos = cnt.next;
          hasDataCount = true;
          declaredDataCount = cnt.value;
          if (pos !== end) throw new Error("Trailing bytes in DataCount section");
          break;
        }

        case SECTION_ID.CODE: {
          codeSectionPayload = p;
          break;
        }

        case SECTION_ID.DATA: {
          const cnt = decodeU32(p, pos, end);
          pos = cnt.next;
          actualDataCount = cnt.value;
          if (cnt.value > policy.maxDataSegments) {
            throw new WasmPolicyError(
              "DATA_LIMIT_EXCEEDED",
              `Data segment count ${cnt.value} exceeds limit ${policy.maxDataSegments}`,
              { dataSegments: cnt.value, maxDataSegments: policy.maxDataSegments },
            );
          }
          let totalDataBytes = 0;
          for (let i = 0; i < cnt.value; i++) {
            const segFlags = decodeU32(p, pos, end);
            pos = segFlags.next;
            let initRes = null;
            if (segFlags.value === 0x00) {
              initRes = validateConstInitExpr(p, pos, end, `data[${i}]`);
              pos = initRes.next;
            } else if (segFlags.value === 0x01) {
              throw new WasmPolicyError(
                "DISALLOWED_PASSIVE_DATA_SEGMENT",
                `Passive data segment ${i} is disallowed (memory.init/data.drop are disabled)`,
              );
            } else if (segFlags.value === 0x02) {
              const memIdx = decodeU32(p, pos, end);
              pos = memIdx.next;
              if (memIdx.value !== 0) {
                throw new WasmPolicyError(
                  "MULTIPLE_MEMORIES_DISALLOWED",
                  `Data segment references non-zero memory ${memIdx.value}`,
                );
              }
              initRes = validateConstInitExpr(p, pos, end, `data[${i}]`);
              pos = initRes.next;
            } else {
              throw new Error(`Invalid data segment flags ${segFlags.value}`);
            }
            const dataLen = decodeU32(p, pos, end);
            pos = dataLen.next;
            if (pos + dataLen.value > end) {
              throw new Error(`Data segment ${i} exceeds section bounds`);
            }
            totalDataBytes += dataLen.value;
            if (totalDataBytes > policy.maxTotalDataBytes) {
              throw new WasmPolicyError(
                "DATA_LIMIT_EXCEEDED",
                `Total data segment bytes ${totalDataBytes} exceeds limit ${policy.maxTotalDataBytes}`,
                { totalDataBytes, maxTotalDataBytes: policy.maxTotalDataBytes },
              );
            }
            const memMinBytes = memories.length === 1 ? memories[0].minPages * 65536 : 0;
            if (
              memories.length !== 1 ||
              initRes.op !== OP.I32_CONST ||
              initRes.constValue < 0 ||
              initRes.constValue + dataLen.value > memMinBytes
            ) {
              throw new WasmPolicyError(
                "DATA_SEGMENT_OUT_OF_BOUNDS",
                `Active data segment ${i} [${initRes.constValue}..${Number(initRes.constValue) + dataLen.value}) exceeds linear memory initial bounds (${memMinBytes} bytes)`,
              );
            }
            pos += dataLen.value;
          }
          if (pos !== end) throw new Error("Trailing bytes in Data section");
          break;
        }

        default:
          throw new WasmPolicyError("DISALLOWED_SECTION", `Unhandled section ID ${sec.id}`);
      }
    }
  } catch (err) {
    if (err instanceof WasmPolicyError) throw err;
    throw new WasmPolicyError("INVALID_WASM_BINARY", `Invalid Wasm structure: ${err.message}`);
  }

  if (hasDataCount && declaredDataCount !== actualDataCount) {
    throw new WasmPolicyError(
      "INVALID_WASM_BINARY",
      `DataCount (${declaredDataCount}) does not match Data section count (${actualDataCount})`,
    );
  }

  // Validate required Anneal generator ABI exports (if enabled).
  if (policy.requireGeneratorAbi) {
    const memExp = exportsMap.get("memory");
    if (!memExp || memExp.kind !== EXPORT_KIND.MEMORY || memories.length !== 1) {
      throw new WasmPolicyError(
        "ABI_VIOLATION",
        'Restricted generator must declare and export linear memory "memory"',
      );
    }

    const requiredFuncs = [
      { name: "anneal_abi_version", params: [], results: [VALTYPE.I32] },
      { name: "anneal_input_ptr", params: [], results: [VALTYPE.I32] },
      { name: "anneal_input_cap", params: [], results: [VALTYPE.I32] },
      { name: "anneal_generate", params: [VALTYPE.I32], results: [VALTYPE.I32] },
      { name: "anneal_output_ptr", params: [], results: [VALTYPE.I32] },
    ];
    for (const req of requiredFuncs) {
      const exp = exportsMap.get(req.name);
      if (!exp || exp.kind !== EXPORT_KIND.FUNC) {
        throw new WasmPolicyError(
          "ABI_VIOLATION",
          `Missing required generator ABI function export "${req.name}"`,
          { missingExport: req.name },
        );
      }
      const typeIdx = funcTypeIndices[exp.index];
      const typeObj = types[typeIdx];
      if (!signatureMatches(typeObj, req.params, req.results)) {
        throw new WasmPolicyError(
          "ABI_VIOLATION",
          `Export "${req.name}" has incompatible signature`,
          { exportName: req.name },
        );
      }
    }
  }

  // Allocate indices for injected instrumentation globals.
  const G_FUEL = originalGlobalCount;
  const G_DEPTH = originalGlobalCount + 1;
  const G_PEAK_DEPTH = originalGlobalCount + 2;
  const G_TRAP_CODE = originalGlobalCount + 3;
  const G_BULK_LEN = originalGlobalCount + 4;
  const G_TMP_COST = originalGlobalCount + 5;

  const funcEntryPrelude = [
    ...buildDepthEnter(G_DEPTH, G_PEAK_DEPTH, G_TRAP_CODE, policy.maxCallDepth),
    ...buildFuelCharge(G_FUEL, G_TRAP_CODE, 1n),
  ];
  const loopFuelCharge = buildFuelCharge(G_FUEL, G_TRAP_CODE, 1n);
  const straightLineFuelCharge = buildFuelCharge(G_FUEL, G_TRAP_CODE, 1n);
  const bulkMemFuelCharge = buildBulkMemoryFuelCharge(
    G_FUEL,
    G_TRAP_CODE,
    G_BULK_LEN,
    G_TMP_COST,
    policy.bulkMemoryFuelCost,
    policy.bulkMemoryBytesPerFuel,
  );
  const depthExitSnippet = buildDepthExit(G_DEPTH);

  // Synthetic types needed only if a function returns > 1 value (multi-value wrapper block).
  const extraTypes = [];
  const getWrapperBlockTypeBytes = (results) => {
    if (results.length === 0) return [BLOCKTYPE.EMPTY];
    if (results.length === 1) return [results[0]];
    const existingIdx = types.findIndex(
      (t) => t.params.length === 0 && signatureMatches(t, [], results),
    );
    if (existingIdx >= 0) return encodeS32(existingIdx);
    const extraIdx = extraTypes.findIndex((t) => signatureMatches(t, [], results));
    if (extraIdx >= 0) return encodeS32(types.length + extraIdx);
    const newIdx = types.length + extraTypes.length;
    extraTypes.push({ params: [], results: [...results] });
    return encodeS32(newIdx);
  };

  // Decode, validate, and instrument Code section.
  let instrumentedCodePayload = null;
  const stats = {
    functions: funcTypeIndices.length,
    instructionsValidated: 0,
    loopsInstrumented: 0,
    bulkMemOpsInstrumented: 0,
    straightLineCheckpoints: 0,
    customSectionsStripped: 0,
    memories,
    tables,
    originalGlobals: originalGlobalCount,
  };

  if (funcTypeIndices.length > 0 || codeSectionPayload !== null) {
    if (!codeSectionPayload) {
      throw new WasmPolicyError("INVALID_WASM_BINARY", "Missing Code section for declared functions");
    }
    const p = codeSectionPayload;
    let pos = 0;
    const end = p.length;
    const bodyCountDec = decodeU32(p, pos, end);
    pos = bodyCountDec.next;
    if (bodyCountDec.value !== funcTypeIndices.length) {
      throw new WasmPolicyError(
        "INVALID_WASM_BINARY",
        `Code body count (${bodyCountDec.value}) != Function count (${funcTypeIndices.length})`,
      );
    }

    const outCodeChunks = [Uint8Array.from(encodeU32(bodyCountDec.value))];

    for (let fnIdx = 0; fnIdx < bodyCountDec.value; fnIdx++) {
      const bodySizeDec = decodeU32(p, pos, end);
      pos = bodySizeDec.next;
      const bodyStart = pos;
      const bodyEnd = bodyStart + bodySizeDec.value;
      if (bodyEnd > end) {
        throw new WasmPolicyError(
          "INVALID_WASM_BINARY",
          `Function ${fnIdx} body exceeds Code section bounds`,
        );
      }

      // Decode local declarations
      let bpos = bodyStart;
      const localGroupCountDec = decodeU32(p, bpos, bodyEnd);
      bpos = localGroupCountDec.next;
      let totalLocals = 0;
      for (let g = 0; g < localGroupCountDec.value; g++) {
        const lCountDec = decodeU32(p, bpos, bodyEnd);
        bpos = lCountDec.next;
        if (bpos >= bodyEnd) {
          throw new WasmPolicyError("INVALID_WASM_BINARY", `EOF in locals of func ${fnIdx}`);
        }
        const vt = p[bpos++];
        assertAllowedValType(vt, `func[${fnIdx}].locals`);
        totalLocals += lCountDec.value;
        if (totalLocals > policy.maxLocalsPerFunction) {
          throw new WasmPolicyError(
            "FUNCTION_LIMIT_EXCEEDED",
            `Function ${fnIdx} local count ${totalLocals} exceeds limit ${policy.maxLocalsPerFunction}`,
          );
        }
      }
      const localsBytes = p.subarray(bodyStart, bpos);

      // Walk & validate every instruction and emit instrumented instruction stream.
      // Wrap the entire original function body inside an inner `block <resultType>` so that
      // `br` / `br_if` / `br_table` targeting the function body label ALWAYS fall through to
      // `depthExitSnippet` instead of leaking `__anneal_depth`.
      const fnType = types[funcTypeIndices[fnIdx]];
      const wrapperBt = getWrapperBlockTypeBytes(fnType.results);
      const outInstr = [...funcEntryPrelude, OP.BLOCK, ...wrapperBt];
      let nesting = 1; // 1 = inner wrapper block (exact branch depth of original function body)
      let straightLineCount = 0;

      while (bpos < bodyEnd) {
        const instrStart = bpos;
        const op = p[bpos++];
        stats.instructionsValidated++;
        if (stats.instructionsValidated > policy.maxInstructionsPerModule) {
          throw new WasmPolicyError(
            "INSTRUCTION_LIMIT_EXCEEDED",
            `Module instruction count exceeds policy limit ${policy.maxInstructionsPerModule}`,
            { maxInstructionsPerModule: policy.maxInstructionsPerModule },
          );
        }

        // Charge 1 fuel per straight-line quantum so unrolled loop-free code cannot bypass fuel.
        if (
          straightLineCount >= policy.straightLineInstructionQuantum &&
          op !== OP.ELSE &&
          op !== OP.END &&
          op !== OP.LOOP
        ) {
          outInstr.push(...straightLineFuelCharge);
          stats.straightLineCheckpoints++;
          straightLineCount = 0;
        }
        straightLineCount++;

        if (FLOAT_OPCODES.has(op)) {
          throw new WasmPolicyError(
            "DISALLOWED_FLOAT_OPCODE",
            `Floating-point opcode ${hexByte(op)} in func ${fnIdx} is disallowed (prevents IEEE-754 NaN bit-pattern nondeterminism)`,
            { funcIndex: fnIdx, opcode: hexByte(op) },
          );
        }

        if (op === OP.PREFIX_FD) {
          const sub = bpos < bodyEnd ? decodeU32(p, bpos, bodyEnd).value : -1;
          throw new WasmPolicyError(
            "DISALLOWED_SIMD_OPCODE",
            `SIMD / relaxed-SIMD opcode 0xfd ${sub} in func ${fnIdx} is disallowed in strict deterministic profile`,
            { funcIndex: fnIdx, opcode: `0xfd:${sub}` },
          );
        }

        if (op === OP.PREFIX_FE) {
          const sub = bpos < bodyEnd ? decodeU32(p, bpos, bodyEnd).value : -1;
          throw new WasmPolicyError(
            "DISALLOWED_ATOMIC_OPCODE",
            `Threads/atomic opcode 0xfe ${sub} in func ${fnIdx} is disallowed in strict deterministic profile`,
            { funcIndex: fnIdx, opcode: `0xfe:${sub}` },
          );
        }

        if (op === OP.MEMORY_GROW) {
          throw new WasmPolicyError(
            "DISALLOWED_MEMORY_GROW",
            `memory.grow (0x40) in func ${fnIdx} is disallowed (host-OOM nondeterminism channel)`,
            { funcIndex: fnIdx, opcode: "0x40" },
          );
        }

        if (op === OP.PREFIX_FC) {
          const subDec = decodeU32(p, bpos, bodyEnd);
          const sub = subDec.value;
          bpos = subDec.next;
          if (sub >= 0 && sub <= 7) {
            throw new WasmPolicyError(
              "DISALLOWED_FLOAT_OPCODE",
              `Float saturating conversion opcode 0xfc ${sub} in func ${fnIdx} is disallowed`,
              { funcIndex: fnIdx, opcode: `0xfc:${sub}` },
            );
          }
          if (sub === 0x0f) {
            throw new WasmPolicyError(
              "DISALLOWED_TABLE_GROW",
              `table.grow (0xfc 0x0f) in func ${fnIdx} is disallowed (host-OOM nondeterminism channel)`,
              { funcIndex: fnIdx, opcode: "0xfc:15" },
            );
          }
          if (sub === 0x0a) {
            // memory.copy dst_mem src_mem
            const dst = decodeU32(p, bpos, bodyEnd);
            bpos = dst.next;
            const src = decodeU32(p, bpos, bodyEnd);
            bpos = src.next;
            if (dst.value !== 0 || src.value !== 0) {
              throw new WasmPolicyError(
                "MULTIPLE_MEMORIES_DISALLOWED",
                `memory.copy references non-zero memory (${dst.value}, ${src.value})`,
              );
            }
            stats.bulkMemOpsInstrumented++;
            outInstr.push(...bulkMemFuelCharge);
            straightLineCount = 0;
            for (let k = instrStart; k < bpos; k++) outInstr.push(p[k]);
            continue;
          }
          if (sub === 0x0b) {
            // memory.fill memidx
            const mem = decodeU32(p, bpos, bodyEnd);
            bpos = mem.next;
            if (mem.value !== 0) {
              throw new WasmPolicyError(
                "MULTIPLE_MEMORIES_DISALLOWED",
                `memory.fill references non-zero memory ${mem.value}`,
              );
            }
            stats.bulkMemOpsInstrumented++;
            outInstr.push(...bulkMemFuelCharge);
            straightLineCount = 0;
            for (let k = instrStart; k < bpos; k++) outInstr.push(p[k]);
            continue;
          }
          throw new WasmPolicyError(
            "DISALLOWED_OPCODE",
            `Disallowed 0xfc sub-opcode ${sub} in func ${fnIdx}`,
            { funcIndex: fnIdx, opcode: `0xfc:${sub}` },
          );
        }

        // Control instructions
        if (op === OP.UNREACHABLE || op === OP.NOP || op === OP.ELSE || op === OP.DROP || op === OP.SELECT) {
          outInstr.push(op);
          continue;
        }

        if (op === OP.BLOCK || op === OP.LOOP || op === OP.IF) {
          if (bpos >= bodyEnd) {
            throw new WasmPolicyError("INVALID_WASM_BINARY", `EOF reading blocktype in func ${fnIdx}`);
          }
          const btByte = p[bpos];
          if (btByte === BLOCKTYPE.EMPTY || btByte === VALTYPE.I32 || btByte === VALTYPE.I64) {
            bpos++;
          } else if (btByte === VALTYPE.F32 || btByte === VALTYPE.F64) {
            throw new WasmPolicyError(
              "DISALLOWED_FLOAT_TYPE",
              `Float blocktype ${hexByte(btByte)} disallowed in func ${fnIdx}`,
            );
          } else {
            const btDec = decodeS33(p, bpos, bodyEnd);
            if (btDec.value < 0 || btDec.value >= types.length) {
              throw new WasmPolicyError(
                "DISALLOWED_VALUE_TYPE",
                `Invalid or disallowed blocktype ${btDec.value} in func ${fnIdx}`,
              );
            }
            bpos = btDec.next;
          }
          nesting++;
          if (nesting > policy.maxControlDepth) {
            throw new WasmPolicyError(
              "CONTROL_DEPTH_EXCEEDED",
              `Control-flow block nesting ${nesting} in func ${fnIdx} exceeds limit ${policy.maxControlDepth}`,
              { funcIndex: fnIdx, nesting, maxControlDepth: policy.maxControlDepth },
            );
          }
          for (let k = instrStart; k < bpos; k++) outInstr.push(p[k]);
          if (op === OP.LOOP) {
            stats.loopsInstrumented++;
            outInstr.push(...loopFuelCharge);
            straightLineCount = 0;
          }
          continue;
        }

        if (op === OP.END) {
          nesting--;
          if (nesting < 0) {
            throw new WasmPolicyError("INVALID_WASM_BINARY", `Unexpected END in func ${fnIdx}`);
          }
          if (nesting === 0) {
            // Close inner wrapper block, decrement call depth, then close function body.
            outInstr.push(OP.END, ...depthExitSnippet, OP.END);
          } else {
            outInstr.push(op);
          }
          continue;
        }

        if (op === OP.RETURN) {
          outInstr.push(...depthExitSnippet, op);
          continue;
        }

        if (op === OP.BR || op === OP.BR_IF) {
          const lbl = decodeU32(p, bpos, bodyEnd);
          bpos = lbl.next;
          if (lbl.value >= nesting) {
            throw new WasmPolicyError(
              "INVALID_WASM_BINARY",
              `Branch label ${lbl.value} exceeds nesting ${nesting - 1} in func ${fnIdx}`,
            );
          }
          for (let k = instrStart; k < bpos; k++) outInstr.push(p[k]);
          continue;
        }

        if (op === OP.BR_TABLE) {
          const tblCnt = decodeU32(p, bpos, bodyEnd);
          bpos = tblCnt.next;
          if (tblCnt.value > policy.maxBrTableTargets) {
            throw new WasmPolicyError(
              "BR_TABLE_LIMIT_EXCEEDED",
              `br_table target count ${tblCnt.value} exceeds limit ${policy.maxBrTableTargets}`,
              { funcIndex: fnIdx, targets: tblCnt.value, maxBrTableTargets: policy.maxBrTableTargets },
            );
          }
          for (let t = 0; t < tblCnt.value; t++) {
            const lbl = decodeU32(p, bpos, bodyEnd);
            bpos = lbl.next;
            if (lbl.value >= nesting) {
              throw new WasmPolicyError(
                "INVALID_WASM_BINARY",
                `br_table label ${lbl.value} exceeds nesting ${nesting - 1} in func ${fnIdx}`,
              );
            }
          }
          const defLbl = decodeU32(p, bpos, bodyEnd);
          bpos = defLbl.next;
          if (defLbl.value >= nesting) {
            throw new WasmPolicyError(
              "INVALID_WASM_BINARY",
              `br_table default label ${defLbl.value} exceeds nesting ${nesting - 1} in func ${fnIdx}`,
            );
          }
          for (let k = instrStart; k < bpos; k++) outInstr.push(p[k]);
          continue;
        }

        if (op === OP.CALL) {
          const target = decodeU32(p, bpos, bodyEnd);
          bpos = target.next;
          if (target.value >= funcTypeIndices.length) {
            throw new WasmPolicyError("INVALID_WASM_BINARY", `Invalid call target ${target.value}`);
          }
          for (let k = instrStart; k < bpos; k++) outInstr.push(p[k]);
          continue;
        }

        if (op === OP.CALL_INDIRECT) {
          const tidx = decodeU32(p, bpos, bodyEnd);
          bpos = tidx.next;
          const tblIdx = decodeU32(p, bpos, bodyEnd);
          bpos = tblIdx.next;
          if (tidx.value >= types.length || tblIdx.value >= tables.length) {
            throw new WasmPolicyError("INVALID_WASM_BINARY", `Invalid call_indirect indices`);
          }
          for (let k = instrStart; k < bpos; k++) outInstr.push(p[k]);
          continue;
        }

        if (op === OP.LOCAL_GET || op === OP.LOCAL_SET || op === OP.LOCAL_TEE) {
          const lidx = decodeU32(p, bpos, bodyEnd);
          bpos = lidx.next;
          for (let k = instrStart; k < bpos; k++) outInstr.push(p[k]);
          continue;
        }

        if (op === OP.GLOBAL_GET || op === OP.GLOBAL_SET) {
          const gidx = decodeU32(p, bpos, bodyEnd);
          bpos = gidx.next;
          if (gidx.value >= originalGlobalCount) {
            throw new WasmPolicyError(
              "INVALID_WASM_BINARY",
              `Global index ${gidx.value} out of bounds (declared: ${originalGlobalCount})`,
            );
          }
          for (let k = instrStart; k < bpos; k++) outInstr.push(p[k]);
          continue;
        }

        if (INTEGER_MEM_OPCODES.has(op)) {
          const alignDec = decodeU32(p, bpos, bodyEnd);
          bpos = alignDec.next;
          if (alignDec.value >= 64) {
            throw new WasmPolicyError(
              "MULTIPLE_MEMORIES_DISALLOWED",
              `Multi-memory memarg flag in func ${fnIdx} is disallowed`,
            );
          }
          const offDec = decodeU32(p, bpos, bodyEnd);
          bpos = offDec.next;
          for (let k = instrStart; k < bpos; k++) outInstr.push(p[k]);
          continue;
        }

        if (op === OP.MEMORY_SIZE) {
          if (bpos >= bodyEnd) throw new WasmPolicyError("INVALID_WASM_BINARY", "EOF in memory.size");
          const memIdx = p[bpos++];
          if (memIdx !== 0x00) {
            throw new WasmPolicyError(
              "MULTIPLE_MEMORIES_DISALLOWED",
              `memory.size references non-zero memory ${memIdx}`,
            );
          }
          outInstr.push(op, 0x00);
          continue;
        }

        if (op === OP.I32_CONST) {
          bpos = decodeS32(p, bpos, bodyEnd).next;
          for (let k = instrStart; k < bpos; k++) outInstr.push(p[k]);
          continue;
        }

        if (op === OP.I64_CONST) {
          bpos = decodeS64(p, bpos, bodyEnd).next;
          for (let k = instrStart; k < bpos; k++) outInstr.push(p[k]);
          continue;
        }

        if (ZERO_IMMEDIATE_INT_OPCODES.has(op)) {
          outInstr.push(op);
          continue;
        }

        throw new WasmPolicyError(
          "DISALLOWED_OPCODE",
          `Opcode ${hexByte(op)} in func ${fnIdx} is not in the restricted deterministic allowlist`,
          { funcIndex: fnIdx, opcode: hexByte(op) },
        );
      }

      if (nesting !== 0) {
        throw new WasmPolicyError(
          "INVALID_WASM_BINARY",
          `Unclosed block nesting (${nesting}) in func ${fnIdx}`,
        );
      }

      const fullBody = concatBytes([localsBytes, Uint8Array.from(outInstr)]);
      outCodeChunks.push(Uint8Array.from(encodeU32(fullBody.length)), fullBody);
      pos = bodyEnd;
    }

    if (pos !== end) {
      throw new WasmPolicyError("INVALID_WASM_BINARY", "Trailing bytes in Code section");
    }
    instrumentedCodePayload = concatBytes(outCodeChunks);
  }

  // Run WebAssembly engine's own full type-checker on the original bytes before rewriting.
  if (!WebAssembly.validate(bytes)) {
    throw new WasmPolicyError(
      "WASM_VALIDATION_FAILED",
      "Module passed restricted syntax checks but failed WebAssembly spec type validation",
    );
  }

  // Construct new Global section payload (original globals + 6 instrumentation globals).
  const newGlobalCount = originalGlobalCount + 6;
  const injectedGlobalsBytes = Uint8Array.from([
    // G_FUEL: mut i64 = fuelLimit
    VALTYPE.I64,
    0x01,
    OP.I64_CONST,
    ...encodeS64(policy.fuelLimit),
    OP.END,
    // G_DEPTH: mut i32 = 0
    VALTYPE.I32,
    0x01,
    OP.I32_CONST,
    ...encodeS32(0),
    OP.END,
    // G_PEAK_DEPTH: mut i32 = 0
    VALTYPE.I32,
    0x01,
    OP.I32_CONST,
    ...encodeS32(0),
    OP.END,
    // G_TRAP_CODE: mut i32 = 0
    VALTYPE.I32,
    0x01,
    OP.I32_CONST,
    ...encodeS32(0),
    OP.END,
    // G_BULK_LEN: mut i32 = 0
    VALTYPE.I32,
    0x01,
    OP.I32_CONST,
    ...encodeS32(0),
    OP.END,
    // G_TMP_COST: mut i64 = 0
    VALTYPE.I64,
    0x01,
    OP.I64_CONST,
    ...encodeS64(0n),
    OP.END,
  ]);
  const newGlobalPayload = concatBytes([
    Uint8Array.from(encodeU32(newGlobalCount)),
    originalGlobalBodyBytes,
    injectedGlobalsBytes,
  ]);

  // If synthetic wrapper types were added for multi-value functions, re-encode Type section.
  let newTypePayload = null;
  if (extraTypes.length > 0) {
    const allTypes = [...types, ...extraTypes];
    const tp = [...encodeU32(allTypes.length)];
    for (const t of allTypes) {
      tp.push(
        0x60,
        ...encodeU32(t.params.length),
        ...t.params,
        ...encodeU32(t.results.length),
        ...t.results,
      );
    }
    newTypePayload = Uint8Array.from(tp);
  }

  // Construct new Export section payload (original exports + 3 instrumentation global exports).
  const allExports = [
    ...exportsList,
    { name: "__anneal_fuel", kind: EXPORT_KIND.GLOBAL, index: G_FUEL },
    { name: "__anneal_peak_depth", kind: EXPORT_KIND.GLOBAL, index: G_PEAK_DEPTH },
    { name: "__anneal_trap_code", kind: EXPORT_KIND.GLOBAL, index: G_TRAP_CODE },
  ];
  const newExportBytes = [...encodeU32(allExports.length)];
  for (const ex of allExports) {
    newExportBytes.push(...encodeString(ex.name), ex.kind, ...encodeU32(ex.index));
  }
  const newExportPayload = Uint8Array.from(newExportBytes);

  // Reassemble sections in canonical order.
  const outSections = [Uint8Array.from([...WASM_MAGIC, ...WASM_VERSION])];
  let emittedGlobal = false;
  let emittedExport = false;

  const emitPendingBefore = (targetRank) => {
    if (!emittedGlobal && SECTION_ORDER_RANK.get(SECTION_ID.GLOBAL) < targetRank) {
      outSections.push(Uint8Array.from(encodeSection(SECTION_ID.GLOBAL, newGlobalPayload)));
      emittedGlobal = true;
    }
    if (!emittedExport && SECTION_ORDER_RANK.get(SECTION_ID.EXPORT) < targetRank) {
      outSections.push(Uint8Array.from(encodeSection(SECTION_ID.EXPORT, newExportPayload)));
      emittedExport = true;
    }
  };

  for (const sec of sections) {
    if (sec.id === SECTION_ID.CUSTOM) {
      if (policy.stripCustomSections) {
        stats.customSectionsStripped++;
        continue;
      }
      outSections.push(Uint8Array.from(encodeSection(sec.id, sec.payload)));
      continue;
    }
    const rank = SECTION_ORDER_RANK.get(sec.id);
    emitPendingBefore(rank);
    if (sec.id === SECTION_ID.TYPE && newTypePayload !== null) {
      outSections.push(Uint8Array.from(encodeSection(SECTION_ID.TYPE, newTypePayload)));
    } else if (sec.id === SECTION_ID.GLOBAL) {
      outSections.push(Uint8Array.from(encodeSection(SECTION_ID.GLOBAL, newGlobalPayload)));
      emittedGlobal = true;
    } else if (sec.id === SECTION_ID.EXPORT) {
      outSections.push(Uint8Array.from(encodeSection(SECTION_ID.EXPORT, newExportPayload)));
      emittedExport = true;
    } else if (sec.id === SECTION_ID.CODE) {
      outSections.push(
        Uint8Array.from(encodeSection(SECTION_ID.CODE, instrumentedCodePayload)),
      );
    } else {
      outSections.push(Uint8Array.from(encodeSection(sec.id, sec.payload)));
    }
  }
  emitPendingBefore(100);

  const instrumentedBytes = concatBytes(outSections);
  if (!WebAssembly.validate(instrumentedBytes)) {
    throw new WasmPolicyError(
      "WASM_VALIDATION_FAILED",
      "Internal error: instrumented WebAssembly binary failed WebAssembly.validate",
    );
  }

  return {
    instrumentedBytes,
    policy: {
      ...policy,
      fuelLimit: policy.fuelLimit.toString(),
      bulkMemoryFuelCost: policy.bulkMemoryFuelCost.toString(),
      bulkMemoryBytesPerFuel: policy.bulkMemoryBytesPerFuel.toString(),
    },
    stats,
  };
}
