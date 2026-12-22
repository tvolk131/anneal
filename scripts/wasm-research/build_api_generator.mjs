#!/usr/bin/env node
/**
 * Reproducibly compiles the restricted pure-Wasm API Service Contract & Route Compiler
 * (`examples/wasm-generator/generators/api_contract_codegen.wasm`).
 *
 * Properties of the emitted Wasm binary:
 * - Zero host imports (no WASI, no ambient clocks/RNG/filesystem/network/env).
 * - Strict integer-only (`i32` / `i64`) instruction subset (no floats, no SIMD, no atomics).
 * - Fixed 16-page (1 MiB) non-shared linear memory, no `memory.grow`, no `start` section.
 * - Implements the Anneal restricted generator byte-buffer ABI v1.
 * - Real-world compiler pipeline in pure Wasm:
 *   1. Parses canonical `ANNEAL_WASM_IN\0\x01` multi-file byte frames of `.api` contracts.
 *   2. Lexes & validates services, enums, types, fields, and HTTP routes.
 *   3. Computes FIPS 180-4 SHA-256 over the canonical input frame and each service block.
 *   4. Performs O(N log N) deterministic heapsort on services, symbols, variants, fields,
 *      and routes (making output invariant to declaration order across files).
 *   5. Resolves local and cross-service type references via O(log N) binary search.
 *   6. Detects duplicate symbols and structural route collisions (treating `:param` slots
 *      as `:*` so `/users/:id` and `/users/:user_id` collide deterministically).
 *   7. Emits a deterministic, executable ES module (`generated_api_contract.mjs`) with
 *      frozen contract tables plus `matchRoute(method, pathname)` and `validateValue(...)`.
 */

import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

import {
  BLOCKTYPE,
  EXPORT_KIND,
  OP,
  VALTYPE,
  WasmModuleBuilder,
  encodeS32,
  encodeS64,
  encodeU32,
} from "./wasm_codec.mjs";
import { sha256Hex } from "./runner.mjs";

// Fixed 16-page (1 MiB = 0x100000) linear memory layout.
const MEMORY_PAGES = 16;

// Static data & scratch region: 0x00000 .. 0x04000 (16 KiB)
const SHA_K_ADDR = 0x2000; // 64 * 4 = 256 bytes (0x2000..0x20ff)
const SHA_H0_ADDR = 0x2100; // 8 * 4  = 32 bytes  (0x2100..0x211f)
const SHA_H_ADDR = 0x2120; // 8 * 4  = 32 bytes  (0x2120..0x213f)
const SHA_W_ADDR = 0x2140; // 64 * 4 = 256 bytes (0x2140..0x223f)
const SHA_BLK_ADDR = 0x2240; // 64 bytes          (0x2240..0x227f)
const INPUT_SHA_HEX = 0x2280; // 64 bytes         (0x2280..0x22bf)
const TOKENS_ADDR = 0x2300; // 24 * 8 = 192 bytes (ptr, len) pairs
const SCRATCH_RES_ADDR = 0x2400; // 16 bytes (kind, qptr, qlen, extra)
const SCRATCH_QNAME = 0x2420; // 256 bytes temp qualified name buffer
const SCRATCH_PARAMS = 0x2520; // 32 * 8 = 256 bytes path param (ptr, len) pairs
const SCRATCH_TMP_A = 0x2640; // 512 bytes
const SCRATCH_TMP_B = 0x2840; // 512 bytes

// Input frame buffer: 0x04000 .. 0x2C000 (160 KiB)
const INPUT_PTR = 0x04000;
const INPUT_CAP = 0x28000; // 163,840 bytes

// String arena: 0x2C000 .. 0x4C000 (128 KiB)
const ARENA_BASE = 0x2c000;
const ARENA_END = 0x4c000;

// Fixed-size AST & symbol tables: 0x4C000 .. 0x80000 (208 KiB)
const MAX_SERVICES = 128;
const SVC_STRIDE = 40; // 10 * i32
const SVC_BASE = 0x4c000; // 5,120 bytes (..0x4d400)
// Service offsets:
const SVC_NAME_PTR = 0;
const SVC_NAME_LEN = 4;
const SVC_VERSION = 8;
const SVC_PREFIX_PTR = 12;
const SVC_PREFIX_LEN = 16;
const SVC_SRC_PTR = 20;
const SVC_SRC_LEN = 24;
const SVC_BLK_PTR = 28;
const SVC_BLK_LEN = 32;
const SVC_DIGEST_PTR = 36;

const MAX_SYMBOLS = 768;
const SYM_STRIDE = 36; // 9 * i32
const SYM_BASE = 0x4e000; // 27,648 bytes (..0x54c00)
// Symbol offsets:
const SYM_KIND = 0; // 1 = enum, 2 = type
const SYM_SVC_IDX = 4;
const SYM_NAME_PTR = 8;
const SYM_NAME_LEN = 12;
const SYM_QNAME_PTR = 16;
const SYM_QNAME_LEN = 20;
const SYM_CHILD_START = 24;
const SYM_CHILD_COUNT = 28;

const MAX_VARIANTS = 2048;
const VAR_STRIDE = 8; // 2 * i32 (ptr, len)
const VAR_BASE = 0x55000; // 16,384 bytes (..0x59000)

const MAX_FIELDS = 3072;
const FLD_STRIDE = 32; // 8 * i32
const FLD_BASE = 0x59000; // 98,304 bytes (..0x71000)
// Field offsets:
const FLD_NAME_PTR = 0;
const FLD_NAME_LEN = 4;
const FLD_RAW_PTR = 8;
const FLD_RAW_LEN = 12;
const FLD_KIND = 16; // 0 = primitive, 1 = enum, 2 = type
const FLD_QNAME_PTR = 20;
const FLD_QNAME_LEN = 24;
const FLD_REQUIRED = 28; // 1 = required, 0 = optional

const MAX_ROUTES = 768;
const RTE_STRIDE = 64; // 16 * i32
const RTE_BASE = 0x71000; // 49,152 bytes (..0x7d000)
// Route offsets:
const RTE_METHOD_PTR = 0;
const RTE_METHOD_LEN = 4;
const RTE_FULL_PTR = 8;
const RTE_FULL_LEN = 12;
const RTE_NORM_PTR = 16;
const RTE_NORM_LEN = 20;
const RTE_SVC_IDX = 24;
const RTE_HANDLER_PTR = 28;
const RTE_HANDLER_LEN = 32;
const RTE_REQ_PTR = 36;
const RTE_REQ_LEN = 40;
const RTE_RESP_PTR = 44;
const RTE_RESP_LEN = 48;
const RTE_AUTH_PTR = 52;
const RTE_AUTH_LEN = 56;
const RTE_RATE = 60;

// Sort index buffers (i32 arrays): 0x7D000 .. 0x80000
const SORT_SVC_IDX = 0x7d000; // 128 * 4 = 512 bytes
const SORT_SYM_IDX = 0x7d400; // 768 * 4 = 3,072 bytes
const SORT_RTE_IDX = 0x7e000; // 768 * 4 = 3,072 bytes
const SORT_RTE_NORM = 0x7ec00; // 768 * 4 = 3,072 bytes
const SORT_CHILD_IDX = 0x7f800; // 512 * 4 = 2,048 bytes (per-type fields / per-enum variants)

// Output buffer: 0x80000 .. 0x100000 (512 KiB)
const OUTPUT_PTR = 0x80000;
const OUTPUT_CAP = 0x80000; // 524,288 bytes

// Error codes (< 0), shared identically with C99 native reference:
const ERR_BAD_MAGIC = -1;
const ERR_BAD_FRAME = -2;
const ERR_BAD_DIRECTIVE = -3;
const ERR_BAD_TOKEN = -4;
const ERR_OUT_OF_CONTEXT = -5;
const ERR_CAPACITY = -6;
const ERR_DUPLICATE = -7;
const ERR_BAD_PATH = -8;
const ERR_UNRESOLVED_TYPE = -9;
const ERR_ROUTE_COLLISION = -10;

// Sort comparator modes
const CMP_SVC = 0;
const CMP_SYM = 1;
const CMP_RTE_FULL = 2;
const CMP_RTE_NORM = 3;
const CMP_FLD = 4;
const CMP_VAR = 5;
const CMP_RTE_HANDLER = 6;

const SHA256_K = [
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

const SHA256_H0 = [
  0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const RUNTIME_FOOTER_JS = `
export function matchRoute(method, pathname) {
  const pathSegs = pathname === "/" ? [] : pathname.slice(1).split("/");
  for (const route of ROUTES) {
    if (route.method !== method) continue;
    const routeSegs = route.path === "/" ? [] : route.path.slice(1).split("/");
    if (routeSegs.length !== pathSegs.length) continue;
    const params = Object.create(null);
    let ok = true;
    for (let i = 0; i < routeSegs.length; i++) {
      if (routeSegs[i].startsWith(":")) {
        if (pathSegs[i].length === 0) {
          ok = false;
          break;
        }
        params[routeSegs[i].slice(1)] = pathSegs[i];
      } else if (routeSegs[i] !== pathSegs[i]) {
        ok = false;
        break;
      }
    }
    if (ok) return { route, params };
  }
  return null;
}

export function validateValue(typeName, value) {
  if (ENUMS[typeName]) {
    return typeof value === "string" && ENUMS[typeName].includes(value);
  }
  const spec = TYPES[typeName];
  if (!spec || typeof value !== "object" || value === null || Array.isArray(value)) {
    return false;
  }
  for (const [fname, fspec] of Object.entries(spec.fields)) {
    if (!(fname in value) || value[fname] === undefined) {
      if (fspec.required) return false;
      continue;
    }
    const v = value[fname];
    if (fspec.kind === "primitive") {
      if (fspec.type === "string" || fspec.type === "bytes") {
        if (typeof v !== "string") return false;
      } else if (fspec.type === "bool") {
        if (typeof v !== "boolean") return false;
      } else if (fspec.type === "u32" || fspec.type === "u64") {
        if (!Number.isInteger(v) || v < 0) return false;
      } else if (fspec.type === "i32" || fspec.type === "i64") {
        if (!Number.isInteger(v)) return false;
      } else {
        return false;
      }
    } else if (!validateValue(fspec.type, v)) {
      return false;
    }
  }
  return true;
}
`;

class FuncAsm {
  constructor(params = [], results = []) {
    this.params = params;
    this.results = results;
    this.locals = [];
    this.bytes = [];
  }
  addLocal(type = VALTYPE.I32) {
    const idx = this.params.length + this.locals.length;
    this.locals.push(type);
    return idx;
  }
  op(o) {
    this.bytes.push(o);
    return this;
  }
  i32(v) {
    this.bytes.push(OP.I32_CONST, ...encodeS32(v | 0));
    return this;
  }
  i64(v) {
    this.bytes.push(OP.I64_CONST, ...encodeS64(v));
    return this;
  }
  get(idx) {
    this.bytes.push(OP.LOCAL_GET, ...encodeU32(idx));
    return this;
  }
  set(idx) {
    this.bytes.push(OP.LOCAL_SET, ...encodeU32(idx));
    return this;
  }
  tee(idx) {
    this.bytes.push(OP.LOCAL_TEE, ...encodeU32(idx));
    return this;
  }
  gget(idx) {
    this.bytes.push(OP.GLOBAL_GET, ...encodeU32(idx));
    return this;
  }
  gset(idx) {
    this.bytes.push(OP.GLOBAL_SET, ...encodeU32(idx));
    return this;
  }
  call(fnIdx) {
    this.bytes.push(OP.CALL, ...encodeU32(fnIdx));
    return this;
  }
  load8u(offset = 0) {
    this.bytes.push(OP.I32_LOAD8_U, 0x00, ...encodeU32(offset));
    return this;
  }
  load32(offset = 0) {
    this.bytes.push(OP.I32_LOAD, 0x00, ...encodeU32(offset));
    return this;
  }
  store8(offset = 0) {
    this.bytes.push(OP.I32_STORE8, 0x00, ...encodeU32(offset));
    return this;
  }
  store32(offset = 0) {
    this.bytes.push(OP.I32_STORE, 0x00, ...encodeU32(offset));
    return this;
  }
  block(bt = BLOCKTYPE.EMPTY) {
    this.bytes.push(OP.BLOCK, bt);
    return this;
  }
  loop(bt = BLOCKTYPE.EMPTY) {
    this.bytes.push(OP.LOOP, bt);
    return this;
  }
  if_(bt = BLOCKTYPE.EMPTY) {
    this.bytes.push(OP.IF, bt);
    return this;
  }
  else_() {
    this.bytes.push(OP.ELSE);
    return this;
  }
  end() {
    this.bytes.push(OP.END);
    return this;
  }
  br(depth) {
    this.bytes.push(OP.BR, ...encodeU32(depth));
    return this;
  }
  brIf(depth) {
    this.bytes.push(OP.BR_IF, ...encodeU32(depth));
    return this;
  }
  ret() {
    this.bytes.push(OP.RETURN);
    return this;
  }
  drop() {
    this.bytes.push(OP.DROP);
    return this;
  }
}

export function buildApiGeneratorWasm() {
  const mod = new WasmModuleBuilder();
  mod.addMemory(MEMORY_PAGES, MEMORY_PAGES, false);

  // Lay out static string literals in linear memory starting at 0x0000.
  const encoder = new TextEncoder();
  const staticChunks = [];
  const S = {};
  let staticCursor = 0;

  function addStatic(key, text) {
    const bytes = encoder.encode(text);
    const ptr = staticCursor;
    staticChunks.push(bytes);
    staticCursor += bytes.length;
    S[key] = { ptr, len: bytes.length };
  }

  addStatic("magic", "ANNEAL_WASM_IN\x00\x01");
  addStatic("hex", "0123456789abcdef");
  // Keywords & enums
  addStatic("kw_service", "service");
  addStatic("kw_enum", "enum");
  addStatic("kw_type", "type");
  addStatic("kw_field", "field");
  addStatic("kw_route", "route");
  addStatic("kw_required", "required");
  addStatic("kw_optional", "optional");
  addStatic("kw_none", "none");
  addStatic("kw_bearer", "bearer");
  addStatic("kw_admin", "admin");
  // HTTP methods
  addStatic("m_get", "GET");
  addStatic("m_post", "POST");
  addStatic("m_put", "PUT");
  addStatic("m_patch", "PATCH");
  addStatic("m_delete", "DELETE");
  // Primitive types
  addStatic("p_u32", "u32");
  addStatic("p_u64", "u64");
  addStatic("p_i32", "i32");
  addStatic("p_i64", "i64");
  addStatic("p_bool", "bool");
  addStatic("p_string", "string");
  addStatic("p_bytes", "bytes");
  // Kind labels
  addStatic("k_prim", "primitive");
  addStatic("k_enum", "enum");
  addStatic("k_type", "type");
  // Output fragments
  addStatic(
    "hdr_1",
    "// Generated by Anneal restricted API contract compiler (api_contract_codegen v1)\n" +
      "// Deterministically compiled from canonical input frame bytes.\n" +
      "export const CONTRACT_ABI_VERSION = 1;\n" +
      'export const INPUT_SHA256 = "',
  );
  addStatic("hdr_2", '";\nexport const STATS = Object.freeze({\n  files: ');
  addStatic("hdr_svc", ",\n  services: ");
  addStatic("hdr_enum", ",\n  enums: ");
  addStatic("hdr_type", ",\n  types: ");
  addStatic("hdr_fld", ",\n  fields: ");
  addStatic("hdr_rte", ",\n  routes: ");
  addStatic("hdr_end", ",\n});\n\nexport const SERVICES = Object.freeze({\n");
  addStatic("svc_mid1", '": Object.freeze({ version: ');
  addStatic("svc_mid2", ', prefix: "');
  addStatic("svc_mid3", '", source: "');
  addStatic("svc_mid4", '", digest: "');
  addStatic("svc_end", '" }),\n');
  addStatic("enums_hdr", "});\n\nexport const ENUMS = Object.freeze({\n");
  addStatic("enum_mid", '": Object.freeze([');
  addStatic("enum_end", "]),\n");
  addStatic("types_hdr", "});\n\nexport const TYPES = Object.freeze({\n");
  addStatic("type_mid1", '": Object.freeze({\n    service: "');
  addStatic("type_mid2", '",\n    name: "');
  addStatic("type_mid3", '",\n    fields: Object.freeze({\n');
  addStatic("fld_mid1", '": Object.freeze({ type: "');
  addStatic("fld_mid2", '", kind: "');
  addStatic("fld_mid3", '", required: ');
  addStatic("fld_true", "true }),\n");
  addStatic("fld_false", "false }),\n");
  addStatic("type_end", "    }),\n  }),\n");
  addStatic("routes_hdr", "});\n\nexport const ROUTES = Object.freeze([\n");
  addStatic("rte_1", '  Object.freeze({\n    method: "');
  addStatic("rte_2", '",\n    path: "');
  addStatic("rte_3", '",\n    pattern: "');
  addStatic("rte_4", '",\n    params: Object.freeze([');
  addStatic("rte_5", ']),\n    service: "');
  addStatic("rte_6", '",\n    handler: "');
  addStatic("rte_7", '",\n    request: ');
  addStatic("rte_8", ",\n    response: ");
  addStatic("rte_9", ',\n    auth: "');
  addStatic("rte_10", '",\n    rateRpm: ');
  addStatic("rte_end", ",\n  }),\n");
  addStatic("routes_end", "]);\n");
  addStatic("lit_null", "null");
  addStatic("lit_indent2", '  "');
  addStatic("lit_indent6", '      "');
  addStatic("lit_comma_sp", ", ");
  addStatic("footer", RUNTIME_FOOTER_JS);

  if (staticCursor > SHA_K_ADDR) {
    throw new Error(`Static data (${staticCursor}) overflowed SHA_K_ADDR (${SHA_K_ADDR})`);
  }

  // Pack SHA256_K and SHA256_H0 as little-endian u32 arrays
  const shaKBytes = new Uint8Array(64 * 4);
  const shaKView = new DataView(shaKBytes.buffer);
  for (let i = 0; i < 64; i++) shaKView.setUint32(i * 4, SHA256_K[i] >>> 0, true);
  const shaH0Bytes = new Uint8Array(8 * 4);
  const shaH0View = new DataView(shaH0Bytes.buffer);
  for (let i = 0; i < 8; i++) shaH0View.setUint32(i * 4, SHA256_H0[i] >>> 0, true);

  // Merge static chunks into one active data segment at 0x0000
  const staticData = new Uint8Array(staticCursor);
  let pOff = 0;
  for (const c of staticChunks) {
    staticData.set(c, pOff);
    pOff += c.length;
  }
  mod.addActiveData(0, staticData);
  mod.addActiveData(SHA_K_ADDR, shaKBytes);
  mod.addActiveData(SHA_H0_ADDR, shaH0Bytes);

  // Mutable globals for allocator, output cursor, and AST counts
  const G_OUT_POS = mod.addGlobal(VALTYPE.I32, true, [OP.I32_CONST, ...encodeS32(OUTPUT_PTR)]);
  const G_OUT_OVF = mod.addGlobal(VALTYPE.I32, true, [OP.I32_CONST, ...encodeS32(0)]);
  const G_ARENA_POS = mod.addGlobal(VALTYPE.I32, true, [OP.I32_CONST, ...encodeS32(ARENA_BASE)]);
  const G_FILE_CNT = mod.addGlobal(VALTYPE.I32, true, [OP.I32_CONST, ...encodeS32(0)]);
  const G_SVC_CNT = mod.addGlobal(VALTYPE.I32, true, [OP.I32_CONST, ...encodeS32(0)]);
  const G_SYM_CNT = mod.addGlobal(VALTYPE.I32, true, [OP.I32_CONST, ...encodeS32(0)]);
  const G_ENUM_CNT = mod.addGlobal(VALTYPE.I32, true, [OP.I32_CONST, ...encodeS32(0)]);
  const G_TYPE_CNT = mod.addGlobal(VALTYPE.I32, true, [OP.I32_CONST, ...encodeS32(0)]);
  const G_VAR_CNT = mod.addGlobal(VALTYPE.I32, true, [OP.I32_CONST, ...encodeS32(0)]);
  const G_FLD_CNT = mod.addGlobal(VALTYPE.I32, true, [OP.I32_CONST, ...encodeS32(0)]);
  const G_RTE_CNT = mod.addGlobal(VALTYPE.I32, true, [OP.I32_CONST, ...encodeS32(0)]);

  // Type cache
  const typeCache = new Map();
  function getType(params, results) {
    const key = `${params.join(",")}=>${results.join(",")}`;
    if (!typeCache.has(key)) {
      typeCache.set(key, mod.addType(params, results));
    }
    return typeCache.get(key);
  }

  // Forward-declare function indices so helpers can call one another cleanly
  const fnNames = [
    "anneal_abi_version",
    "anneal_input_ptr",
    "anneal_input_cap",
    "anneal_output_ptr",
    "out_byte",
    "out_bytes",
    "out_u32",
    "arena_alloc",
    "cmp_bytes",
    "eq_bytes",
    "is_ident",
    "parse_u32",
    "sha256_compress",
    "sha256_hex",
    "tokenize_line",
    "validate_prefix",
    "build_route_paths",
    "cmp_entries",
    "heapsort",
    "find_symbol",
    "resolve_type_ref",
    "parse_file",
    "emit_output",
    "anneal_generate",
  ];
  const FN = {};
  fnNames.forEach((name, idx) => {
    FN[name] = idx;
  });

  const bodies = new Map();
  function defineFn(name, params, results, build) {
    const a = new FuncAsm(params, results);
    build(a);
    bodies.set(name, { typeIdx: getType(params, results), locals: a.locals, body: a.bytes });
  }

  // Helper: emit static literal S[key]
  function emitStatic(a, key) {
    a.i32(S[key].ptr).i32(S[key].len).call(FN.out_bytes);
  }

  // Helper: check eq_bytes(ptr, len, S[key])
  function eqStatic(a, ptrLocal, lenLocal, key) {
    a.get(ptrLocal).get(lenLocal).i32(S[key].ptr).i32(S[key].len).call(FN.eq_bytes);
  }

  // -------------------------------------------------------------------------
  // ABI exports (0..3)
  // -------------------------------------------------------------------------
  defineFn("anneal_abi_version", [], [VALTYPE.I32], (a) => a.i32(1));
  defineFn("anneal_input_ptr", [], [VALTYPE.I32], (a) => a.i32(INPUT_PTR));
  defineFn("anneal_input_cap", [], [VALTYPE.I32], (a) => a.i32(INPUT_CAP));
  defineFn("anneal_output_ptr", [], [VALTYPE.I32], (a) => a.i32(OUTPUT_PTR));

  // -------------------------------------------------------------------------
  // Output & Arena helpers (4..7)
  // -------------------------------------------------------------------------
  defineFn("out_byte", [VALTYPE.I32], [], (a) => {
    a.gget(G_OUT_POS)
      .i32(OUTPUT_PTR + OUTPUT_CAP)
      .op(OP.I32_GE_U)
      .if_()
      .i32(1)
      .gset(G_OUT_OVF)
      .ret()
      .end();
    a.gget(G_OUT_POS).get(0).store8(0);
    a.gget(G_OUT_POS).i32(1).op(OP.I32_ADD).gset(G_OUT_POS);
  });

  defineFn("out_bytes", [VALTYPE.I32, VALTYPE.I32], [], (a) => {
    const i = a.addLocal();
    a.gget(G_OUT_POS)
      .get(1)
      .op(OP.I32_ADD)
      .i32(OUTPUT_PTR + OUTPUT_CAP)
      .op(OP.I32_GT_U)
      .if_()
      .i32(1)
      .gset(G_OUT_OVF)
      .ret()
      .end();
    a.i32(0).set(i);
    a.block()
      .loop()
      .get(i)
      .get(1)
      .op(OP.I32_GE_U)
      .brIf(1)
      .gget(G_OUT_POS)
      .get(i)
      .op(OP.I32_ADD)
      .get(0)
      .get(i)
      .op(OP.I32_ADD)
      .load8u(0)
      .store8(0)
      .get(i)
      .i32(1)
      .op(OP.I32_ADD)
      .set(i)
      .br(0)
      .end()
      .end();
    a.gget(G_OUT_POS).get(1).op(OP.I32_ADD).gset(G_OUT_POS);
  });

  defineFn("out_u32", [VALTYPE.I32], [], (a) => {
    // Format unsigned i32 decimal into SCRATCH_TMP_A reversed, then emit.
    const v = 0;
    const n = a.addLocal();
    a.get(v)
      .op(OP.I32_EQZ)
      .if_()
      .i32(48)
      .call(FN.out_byte)
      .ret()
      .end();
    a.i32(0).set(n);
    a.block()
      .loop()
      .get(v)
      .op(OP.I32_EQZ)
      .brIf(1)
      .i32(SCRATCH_TMP_A)
      .get(n)
      .op(OP.I32_ADD)
      .get(v)
      .i32(10)
      .op(OP.I32_REM_U)
      .i32(48)
      .op(OP.I32_ADD)
      .store8(0)
      .get(v)
      .i32(10)
      .op(OP.I32_DIV_U)
      .set(v)
      .get(n)
      .i32(1)
      .op(OP.I32_ADD)
      .set(n)
      .br(0)
      .end()
      .end();
    a.block()
      .loop()
      .get(n)
      .op(OP.I32_EQZ)
      .brIf(1)
      .get(n)
      .i32(1)
      .op(OP.I32_SUB)
      .tee(n)
      .i32(SCRATCH_TMP_A)
      .op(OP.I32_ADD)
      .load8u(0)
      .call(FN.out_byte)
      .br(0)
      .end()
      .end();
  });

  // arena_alloc(len) -> ptr or -1 on overflow
  defineFn("arena_alloc", [VALTYPE.I32], [VALTYPE.I32], (a) => {
    const ptr = a.addLocal();
    a.gget(G_ARENA_POS).set(ptr);
    a.get(ptr)
      .get(0)
      .op(OP.I32_ADD)
      .i32(ARENA_END)
      .op(OP.I32_GT_U)
      .if_()
      .i32(-1)
      .ret()
      .end();
    a.get(ptr).get(0).op(OP.I32_ADD).gset(G_ARENA_POS);
    a.get(ptr);
  });

  // -------------------------------------------------------------------------
  // Byte comparison & validation helpers (8..11)
  // -------------------------------------------------------------------------
  // cmp_bytes(p1, l1, p2, l2) -> <0, 0, >0 (unsigned byte lexicographic)
  defineFn("cmp_bytes", [VALTYPE.I32, VALTYPE.I32, VALTYPE.I32, VALTYPE.I32], [VALTYPE.I32], (a) => {
    const minLen = a.addLocal();
    const i = a.addLocal();
    const b1 = a.addLocal();
    const b2 = a.addLocal();
    a.get(1)
      .get(3)
      .op(OP.I32_LT_U)
      .if_(BLOCKTYPE.I32)
      .get(1)
      .else_()
      .get(3)
      .end()
      .set(minLen);
    a.i32(0).set(i);
    a.block()
      .loop()
      .get(i)
      .get(minLen)
      .op(OP.I32_GE_U)
      .brIf(1)
      .get(0)
      .get(i)
      .op(OP.I32_ADD)
      .load8u(0)
      .set(b1)
      .get(2)
      .get(i)
      .op(OP.I32_ADD)
      .load8u(0)
      .set(b2)
      .get(b1)
      .get(b2)
      .op(OP.I32_NE)
      .if_()
      .get(b1)
      .get(b2)
      .op(OP.I32_SUB)
      .ret()
      .end()
      .get(i)
      .i32(1)
      .op(OP.I32_ADD)
      .set(i)
      .br(0)
      .end()
      .end();
    a.get(1).get(3).op(OP.I32_SUB);
  });

  defineFn("eq_bytes", [VALTYPE.I32, VALTYPE.I32, VALTYPE.I32, VALTYPE.I32], [VALTYPE.I32], (a) => {
    a.get(1)
      .get(3)
      .op(OP.I32_NE)
      .if_()
      .i32(0)
      .ret()
      .end();
    a.get(0).get(1).get(2).get(3).call(FN.cmp_bytes).op(OP.I32_EQZ);
  });

  // is_ident(ptr, len) -> 1 if [A-Za-z_][A-Za-z0-9_]* and 1 <= len <= 48, else 0
  defineFn("is_ident", [VALTYPE.I32, VALTYPE.I32], [VALTYPE.I32], (a) => {
    const i = a.addLocal();
    const c = a.addLocal();
    a.get(1)
      .op(OP.I32_EQZ)
      .get(1)
      .i32(48)
      .op(OP.I32_GT_U)
      .op(OP.I32_OR)
      .if_()
      .i32(0)
      .ret()
      .end();
    // First char: [A-Za-z_]
    a.get(0).load8u(0).set(c);
    a.get(c)
      .i32(65)
      .op(OP.I32_GE_U)
      .get(c)
      .i32(90)
      .op(OP.I32_LE_U)
      .op(OP.I32_AND)
      .get(c)
      .i32(97)
      .op(OP.I32_GE_U)
      .get(c)
      .i32(122)
      .op(OP.I32_LE_U)
      .op(OP.I32_AND)
      .op(OP.I32_OR)
      .get(c)
      .i32(95)
      .op(OP.I32_EQ)
      .op(OP.I32_OR)
      .op(OP.I32_EQZ)
      .if_()
      .i32(0)
      .ret()
      .end();
    // Rest: [A-Za-z0-9_]
    a.i32(1).set(i);
    a.block()
      .loop()
      .get(i)
      .get(1)
      .op(OP.I32_GE_U)
      .brIf(1)
      .get(0)
      .get(i)
      .op(OP.I32_ADD)
      .load8u(0)
      .set(c)
      .get(c)
      .i32(65)
      .op(OP.I32_GE_U)
      .get(c)
      .i32(90)
      .op(OP.I32_LE_U)
      .op(OP.I32_AND)
      .get(c)
      .i32(97)
      .op(OP.I32_GE_U)
      .get(c)
      .i32(122)
      .op(OP.I32_LE_U)
      .op(OP.I32_AND)
      .op(OP.I32_OR)
      .get(c)
      .i32(48)
      .op(OP.I32_GE_U)
      .get(c)
      .i32(57)
      .op(OP.I32_LE_U)
      .op(OP.I32_AND)
      .op(OP.I32_OR)
      .get(c)
      .i32(95)
      .op(OP.I32_EQ)
      .op(OP.I32_OR)
      .op(OP.I32_EQZ)
      .if_()
      .i32(0)
      .ret()
      .end()
      .get(i)
      .i32(1)
      .op(OP.I32_ADD)
      .set(i)
      .br(0)
      .end()
      .end();
    a.i32(1);
  });

  // parse_u32(ptr, len) -> positive int in [1, 1000000] or -1
  defineFn("parse_u32", [VALTYPE.I32, VALTYPE.I32], [VALTYPE.I32], (a) => {
    const i = a.addLocal();
    const acc = a.addLocal();
    const d = a.addLocal();
    a.get(1)
      .op(OP.I32_EQZ)
      .get(1)
      .i32(7)
      .op(OP.I32_GT_U)
      .op(OP.I32_OR)
      .if_()
      .i32(-1)
      .ret()
      .end();
    a.i32(0).set(acc).i32(0).set(i);
    a.block()
      .loop()
      .get(i)
      .get(1)
      .op(OP.I32_GE_U)
      .brIf(1)
      .get(0)
      .get(i)
      .op(OP.I32_ADD)
      .load8u(0)
      .i32(48)
      .op(OP.I32_SUB)
      .tee(d)
      .i32(9)
      .op(OP.I32_GT_U)
      .if_()
      .i32(-1)
      .ret()
      .end()
      .get(acc)
      .i32(10)
      .op(OP.I32_MUL)
      .get(d)
      .op(OP.I32_ADD)
      .set(acc)
      .get(i)
      .i32(1)
      .op(OP.I32_ADD)
      .set(i)
      .br(0)
      .end()
      .end();
    a.get(acc)
      .i32(1)
      .op(OP.I32_LT_S)
      .get(acc)
      .i32(1000000)
      .op(OP.I32_GT_S)
      .op(OP.I32_OR)
      .if_()
      .i32(-1)
      .ret()
      .end();
    a.get(acc);
  });

  // -------------------------------------------------------------------------
  // Pure Integer FIPS 180-4 SHA-256 (12..13)
  // -------------------------------------------------------------------------
  // sha256_compress(blk_ptr) -> updates SHA_H_ADDR[0..7] using SHA_W_ADDR[0..63]
  defineFn("sha256_compress", [VALTYPE.I32], [], (a) => {
    const blk = 0;
    const i = a.addLocal();
    const w = a.addLocal();
    const s0 = a.addLocal();
    const s1 = a.addLocal();
    const va = a.addLocal();
    const vb = a.addLocal();
    const vc = a.addLocal();
    const vd = a.addLocal();
    const ve = a.addLocal();
    const vf = a.addLocal();
    const vg = a.addLocal();
    const vh = a.addLocal();
    const t1 = a.addLocal();
    const t2 = a.addLocal();

    // Load 16 big-endian u32 words into SHA_W_ADDR[0..15]
    a.i32(0).set(i);
    a.block()
      .loop()
      .get(i)
      .i32(16)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(SHA_W_ADDR)
      .get(i)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      // big-endian read at blk + i*4
      .get(blk)
      .get(i)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .tee(w)
      .load8u(0)
      .i32(24)
      .op(OP.I32_SHL)
      .get(w)
      .load8u(1)
      .i32(16)
      .op(OP.I32_SHL)
      .op(OP.I32_OR)
      .get(w)
      .load8u(2)
      .i32(8)
      .op(OP.I32_SHL)
      .op(OP.I32_OR)
      .get(w)
      .load8u(3)
      .op(OP.I32_OR)
      .store32(0)
      .get(i)
      .i32(1)
      .op(OP.I32_ADD)
      .set(i)
      .br(0)
      .end()
      .end();

    // Extend W[16..63]
    a.i32(16).set(i);
    a.block()
      .loop()
      .get(i)
      .i32(64)
      .op(OP.I32_GE_U)
      .brIf(1)
      // w = W[i-15]
      .i32(SHA_W_ADDR)
      .get(i)
      .i32(15)
      .op(OP.I32_SUB)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .tee(w)
      .i32(7)
      .op(OP.I32_ROTR)
      .get(w)
      .i32(18)
      .op(OP.I32_ROTR)
      .op(OP.I32_XOR)
      .get(w)
      .i32(3)
      .op(OP.I32_SHR_U)
      .op(OP.I32_XOR)
      .set(s0)
      // w = W[i-2]
      .i32(SHA_W_ADDR)
      .get(i)
      .i32(2)
      .op(OP.I32_SUB)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .tee(w)
      .i32(17)
      .op(OP.I32_ROTR)
      .get(w)
      .i32(19)
      .op(OP.I32_ROTR)
      .op(OP.I32_XOR)
      .get(w)
      .i32(10)
      .op(OP.I32_SHR_U)
      .op(OP.I32_XOR)
      .set(s1)
      // W[i] = W[i-16] + s0 + W[i-7] + s1
      .i32(SHA_W_ADDR)
      .get(i)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .i32(SHA_W_ADDR)
      .get(i)
      .i32(16)
      .op(OP.I32_SUB)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .get(s0)
      .op(OP.I32_ADD)
      .i32(SHA_W_ADDR)
      .get(i)
      .i32(7)
      .op(OP.I32_SUB)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .op(OP.I32_ADD)
      .get(s1)
      .op(OP.I32_ADD)
      .store32(0)
      .get(i)
      .i32(1)
      .op(OP.I32_ADD)
      .set(i)
      .br(0)
      .end()
      .end();

    // Load working vars a..h
    const vars = [va, vb, vc, vd, ve, vf, vg, vh];
    for (let k = 0; k < 8; k++) {
      a.i32(SHA_H_ADDR + k * 4).load32(0).set(vars[k]);
    }

    // 64 compression rounds
    a.i32(0).set(i);
    a.block()
      .loop()
      .get(i)
      .i32(64)
      .op(OP.I32_GE_U)
      .brIf(1)
      // S1 = rotr(e,6) ^ rotr(e,11) ^ rotr(e,25)
      .get(ve)
      .i32(6)
      .op(OP.I32_ROTR)
      .get(ve)
      .i32(11)
      .op(OP.I32_ROTR)
      .op(OP.I32_XOR)
      .get(ve)
      .i32(25)
      .op(OP.I32_ROTR)
      .op(OP.I32_XOR)
      .set(s1)
      // t1 = h + S1 + ((e & f) ^ ((~e) & g)) + K[i] + W[i]
      .get(vh)
      .get(s1)
      .op(OP.I32_ADD)
      .get(ve)
      .get(vf)
      .op(OP.I32_AND)
      .get(ve)
      .i32(-1)
      .op(OP.I32_XOR)
      .get(vg)
      .op(OP.I32_AND)
      .op(OP.I32_XOR)
      .op(OP.I32_ADD)
      .i32(SHA_K_ADDR)
      .get(i)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .op(OP.I32_ADD)
      .i32(SHA_W_ADDR)
      .get(i)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .op(OP.I32_ADD)
      .set(t1)
      // S0 = rotr(a,2) ^ rotr(a,13) ^ rotr(a,22)
      .get(va)
      .i32(2)
      .op(OP.I32_ROTR)
      .get(va)
      .i32(13)
      .op(OP.I32_ROTR)
      .op(OP.I32_XOR)
      .get(va)
      .i32(22)
      .op(OP.I32_ROTR)
      .op(OP.I32_XOR)
      .set(s0)
      // t2 = S0 + ((a & b) ^ (a & c) ^ (b & c))
      .get(s0)
      .get(va)
      .get(vb)
      .op(OP.I32_AND)
      .get(va)
      .get(vc)
      .op(OP.I32_AND)
      .op(OP.I32_XOR)
      .get(vb)
      .get(vc)
      .op(OP.I32_AND)
      .op(OP.I32_XOR)
      .op(OP.I32_ADD)
      .set(t2)
      // shift registers
      .get(vg)
      .set(vh)
      .get(vf)
      .set(vg)
      .get(ve)
      .set(vf)
      .get(vd)
      .get(t1)
      .op(OP.I32_ADD)
      .set(ve)
      .get(vc)
      .set(vd)
      .get(vb)
      .set(vc)
      .get(va)
      .set(vb)
      .get(t1)
      .get(t2)
      .op(OP.I32_ADD)
      .set(va)
      .get(i)
      .i32(1)
      .op(OP.I32_ADD)
      .set(i)
      .br(0)
      .end()
      .end();

    // H[k] += vars[k]
    for (let k = 0; k < 8; k++) {
      a.i32(SHA_H_ADDR + k * 4)
        .i32(SHA_H_ADDR + k * 4)
        .load32(0)
        .get(vars[k])
        .op(OP.I32_ADD)
        .store32(0);
    }
  });

  // sha256_hex(ptr, len, out_hex_ptr) -> writes 64 lowercase hex chars
  defineFn("sha256_hex", [VALTYPE.I32, VALTYPE.I32, VALTYPE.I32], [], (a) => {
    const ptr = 0;
    const len = 1;
    const outHex = 2;
    const pos = a.addLocal();
    const rem = a.addLocal();
    const i = a.addLocal();
    const word = a.addLocal();
    const bitLen = a.addLocal(VALTYPE.I64);

    // Init H from H0
    for (let k = 0; k < 8; k++) {
      a.i32(SHA_H_ADDR + k * 4)
        .i32(SHA_H0_ADDR + k * 4)
        .load32(0)
        .store32(0);
    }

    // Full 64-byte blocks
    a.i32(0).set(pos);
    a.block()
      .loop()
      .get(len)
      .get(pos)
      .op(OP.I32_SUB)
      .i32(64)
      .op(OP.I32_LT_U)
      .brIf(1)
      .get(ptr)
      .get(pos)
      .op(OP.I32_ADD)
      .call(FN.sha256_compress)
      .get(pos)
      .i32(64)
      .op(OP.I32_ADD)
      .set(pos)
      .br(0)
      .end()
      .end();

    // Tail block: zero SHA_BLK_ADDR[0..63], copy rem bytes, append 0x80
    a.i32(0).set(i);
    a.block()
      .loop()
      .get(i)
      .i32(64)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(SHA_BLK_ADDR)
      .get(i)
      .op(OP.I32_ADD)
      .i32(0)
      .store8(0)
      .get(i)
      .i32(1)
      .op(OP.I32_ADD)
      .set(i)
      .br(0)
      .end()
      .end();

    a.get(len).get(pos).op(OP.I32_SUB).set(rem);
    a.i32(0).set(i);
    a.block()
      .loop()
      .get(i)
      .get(rem)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(SHA_BLK_ADDR)
      .get(i)
      .op(OP.I32_ADD)
      .get(ptr)
      .get(pos)
      .op(OP.I32_ADD)
      .get(i)
      .op(OP.I32_ADD)
      .load8u(0)
      .store8(0)
      .get(i)
      .i32(1)
      .op(OP.I32_ADD)
      .set(i)
      .br(0)
      .end()
      .end();

    a.i32(SHA_BLK_ADDR).get(rem).op(OP.I32_ADD).i32(0x80).store8(0);

    // If rem >= 56, compress now and zero block again
    a.get(rem)
      .i32(56)
      .op(OP.I32_GE_U)
      .if_()
      .i32(SHA_BLK_ADDR)
      .call(FN.sha256_compress)
      .i32(0)
      .set(i)
      .block()
      .loop()
      .get(i)
      .i32(64)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(SHA_BLK_ADDR)
      .get(i)
      .op(OP.I32_ADD)
      .i32(0)
      .store8(0)
      .get(i)
      .i32(1)
      .op(OP.I32_ADD)
      .set(i)
      .br(0)
      .end()
      .end()
      .end();

    // Append 64-bit big-endian bit length at SHA_BLK_ADDR + 56..63
    a.get(len).op(OP.I64_EXTEND_I32_U).i64(3n).op(OP.I64_SHL).set(bitLen);
    for (let b = 0; b < 8; b++) {
      a.i32(SHA_BLK_ADDR + 56 + b)
        .get(bitLen)
        .i64(BigInt((7 - b) * 8))
        .op(OP.I64_SHR_U)
        .op(OP.I32_WRAP_I64)
        .i32(0xff)
        .op(OP.I32_AND)
        .store8(0);
    }
    a.i32(SHA_BLK_ADDR).call(FN.sha256_compress);

    // Emit 64 hex chars into outHex
    a.i32(0).set(i);
    a.block()
      .loop()
      .get(i)
      .i32(8)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(SHA_H_ADDR)
      .get(i)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .set(word);
    for (let nib = 0; nib < 8; nib++) {
      a.get(outHex)
        .get(i)
        .i32(3)
        .op(OP.I32_SHL)
        .op(OP.I32_ADD)
        .i32(S.hex.ptr)
        .get(word)
        .i32((7 - nib) * 4)
        .op(OP.I32_SHR_U)
        .i32(0x0f)
        .op(OP.I32_AND)
        .op(OP.I32_ADD)
        .load8u(0)
        .store8(nib);
    }
    a.get(i).i32(1).op(OP.I32_ADD).set(i).br(0).end().end();
  });

  // -------------------------------------------------------------------------
  // Line tokenizer & URL path validator/normalizer (14..16)
  // -------------------------------------------------------------------------
  // tokenize_line(ptr, len) -> token count (up to 24), writes (ptr, len) to TOKENS_ADDR
  // Returns -1 if > 24 tokens
  defineFn("tokenize_line", [VALTYPE.I32, VALTYPE.I32], [VALTYPE.I32], (a) => {
    const ptr = 0;
    const len = 1;
    const pos = a.addLocal();
    const start = a.addLocal();
    const count = a.addLocal();
    const c = a.addLocal();
    a.i32(0).set(pos).i32(0).set(count);
    a.block()
      .loop()
      // Skip spaces/tabs
      .block()
      .loop()
      .get(pos)
      .get(len)
      .op(OP.I32_GE_U)
      .brIf(1)
      .get(ptr)
      .get(pos)
      .op(OP.I32_ADD)
      .load8u(0)
      .tee(c)
      .i32(32)
      .op(OP.I32_NE)
      .get(c)
      .i32(9)
      .op(OP.I32_NE)
      .op(OP.I32_AND)
      .brIf(1)
      .get(pos)
      .i32(1)
      .op(OP.I32_ADD)
      .set(pos)
      .br(0)
      .end()
      .end()
      // Done?
      .get(pos)
      .get(len)
      .op(OP.I32_GE_U)
      .brIf(1)
      // If first token starts with '#', whole line is a comment -> count = 0, break
      .get(count)
      .op(OP.I32_EQZ)
      .get(ptr)
      .get(pos)
      .op(OP.I32_ADD)
      .load8u(0)
      .i32(35)
      .op(OP.I32_EQ)
      .op(OP.I32_AND)
      .brIf(1)
      .get(count)
      .i32(24)
      .op(OP.I32_GE_U)
      .if_()
      .i32(-1)
      .ret()
      .end()
      .get(pos)
      .set(start)
      // Scan token until space/tab/end
      .block()
      .loop()
      .get(pos)
      .get(len)
      .op(OP.I32_GE_U)
      .brIf(1)
      .get(ptr)
      .get(pos)
      .op(OP.I32_ADD)
      .load8u(0)
      .tee(c)
      .i32(32)
      .op(OP.I32_EQ)
      .get(c)
      .i32(9)
      .op(OP.I32_EQ)
      .op(OP.I32_OR)
      .brIf(1)
      .get(pos)
      .i32(1)
      .op(OP.I32_ADD)
      .set(pos)
      .br(0)
      .end()
      .end()
      // Store TOKENS_ADDR[count] = (ptr + start, pos - start)
      .i32(TOKENS_ADDR)
      .get(count)
      .i32(3)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .get(ptr)
      .get(start)
      .op(OP.I32_ADD)
      .store32(0)
      .i32(TOKENS_ADDR)
      .get(count)
      .i32(3)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .get(pos)
      .get(start)
      .op(OP.I32_SUB)
      .store32(4)
      .get(count)
      .i32(1)
      .op(OP.I32_ADD)
      .set(count)
      .br(0)
      .end()
      .end();
    a.get(count);
  });

  // validate_prefix(ptr, len) -> 1 if valid URL prefix, 0 otherwise
  defineFn("validate_prefix", [VALTYPE.I32, VALTYPE.I32], [VALTYPE.I32], (a) => {
    const ptr = 0;
    const len = 1;
    const i = a.addLocal();
    const c = a.addLocal();
    const prevSlash = a.addLocal();
    // Must be 1..96 bytes and start with '/'
    a.get(len)
      .op(OP.I32_EQZ)
      .get(len)
      .i32(96)
      .op(OP.I32_GT_U)
      .op(OP.I32_OR)
      .if_()
      .i32(0)
      .ret()
      .end();
    a.get(ptr).load8u(0).i32(47).op(OP.I32_NE).if_().i32(0).ret().end();
    // If len == 1 ("/"), valid
    a.get(len).i32(1).op(OP.I32_EQ).if_().i32(1).ret().end();
    // Cannot end with '/'
    a.get(ptr).get(len).op(OP.I32_ADD).i32(1).op(OP.I32_SUB).load8u(0).i32(47).op(OP.I32_EQ).if_().i32(0).ret().end();
    a.i32(1).set(prevSlash).i32(1).set(i);
    a.block()
      .loop()
      .get(i)
      .get(len)
      .op(OP.I32_GE_U)
      .brIf(1)
      .get(ptr)
      .get(i)
      .op(OP.I32_ADD)
      .load8u(0)
      .set(c)
      .get(c)
      .i32(47)
      .op(OP.I32_EQ)
      .if_()
      .get(prevSlash)
      .if_()
      .i32(0)
      .ret()
      .end()
      .i32(1)
      .set(prevSlash)
      .else_()
      // Must be [A-Za-z0-9_-]
      .get(c)
      .i32(65)
      .op(OP.I32_GE_U)
      .get(c)
      .i32(90)
      .op(OP.I32_LE_U)
      .op(OP.I32_AND)
      .get(c)
      .i32(97)
      .op(OP.I32_GE_U)
      .get(c)
      .i32(122)
      .op(OP.I32_LE_U)
      .op(OP.I32_AND)
      .op(OP.I32_OR)
      .get(c)
      .i32(48)
      .op(OP.I32_GE_U)
      .get(c)
      .i32(57)
      .op(OP.I32_LE_U)
      .op(OP.I32_AND)
      .op(OP.I32_OR)
      .get(c)
      .i32(95)
      .op(OP.I32_EQ)
      .op(OP.I32_OR)
      .get(c)
      .i32(45)
      .op(OP.I32_EQ)
      .op(OP.I32_OR)
      .op(OP.I32_EQZ)
      .if_()
      .i32(0)
      .ret()
      .end()
      .i32(0)
      .set(prevSlash)
      .end()
      .get(i)
      .i32(1)
      .op(OP.I32_ADD)
      .set(i)
      .br(0)
      .end()
      .end();
    a.i32(1);
  });

  // build_route_paths(prefix_ptr, prefix_len, sub_ptr, sub_len) -> 0 ok, ERR_BAD_PATH, ERR_DUPLICATE, ERR_CAPACITY
  // Writes (full_ptr, full_len, norm_ptr, norm_len) into SCRATCH_RES_ADDR[0..15]
  defineFn(
    "build_route_paths",
    [VALTYPE.I32, VALTYPE.I32, VALTYPE.I32, VALTYPE.I32],
    [VALTYPE.I32],
    (a) => {
      const pPtr = 0;
      const pLen = 1;
      const sPtr = 2;
      const sLen = 3;
      const fLen = a.addLocal();
      const nLen = a.addLocal();
      const i = a.addLocal();
      const segStart = a.addLocal();
      const segLen = a.addLocal();
      const paramCnt = a.addLocal();
      const k = a.addLocal();
      const c = a.addLocal();
      const fullDst = a.addLocal();
      const normDst = a.addLocal();

      // Validate subpath starts with '/', 1..128 bytes, no trailing '/' unless len==1
      a.get(sLen)
        .op(OP.I32_EQZ)
        .get(sLen)
        .i32(128)
        .op(OP.I32_GT_U)
        .op(OP.I32_OR)
        .if_()
        .i32(ERR_BAD_PATH)
        .ret()
        .end();
      a.get(sPtr).load8u(0).i32(47).op(OP.I32_NE).if_().i32(ERR_BAD_PATH).ret().end();
      a.get(sLen)
        .i32(1)
        .op(OP.I32_GT_U)
        .if_()
        .get(sPtr)
        .get(sLen)
        .op(OP.I32_ADD)
        .i32(1)
        .op(OP.I32_SUB)
        .load8u(0)
        .i32(47)
        .op(OP.I32_EQ)
        .if_()
        .i32(ERR_BAD_PATH)
        .ret()
        .end()
        .end();

      // Build full_path into SCRATCH_TMP_A and norm_path into SCRATCH_TMP_B.
      // First copy prefix (unless prefix == "/" and sub != "/").
      a.i32(0).set(fLen).i32(0).set(nLen).i32(0).set(paramCnt);
      a.get(pLen)
        .i32(1)
        .op(OP.I32_GT_U)
        .if_()
        .i32(0)
        .set(i)
        .block()
        .loop()
        .get(i)
        .get(pLen)
        .op(OP.I32_GE_U)
        .brIf(1)
        .get(pPtr)
        .get(i)
        .op(OP.I32_ADD)
        .load8u(0)
        .set(c)
        .i32(SCRATCH_TMP_A)
        .get(fLen)
        .op(OP.I32_ADD)
        .get(c)
        .store8(0)
        .i32(SCRATCH_TMP_B)
        .get(nLen)
        .op(OP.I32_ADD)
        .get(c)
        .store8(0)
        .get(fLen)
        .i32(1)
        .op(OP.I32_ADD)
        .set(fLen)
        .get(nLen)
        .i32(1)
        .op(OP.I32_ADD)
        .set(nLen)
        .get(i)
        .i32(1)
        .op(OP.I32_ADD)
        .set(i)
        .br(0)
        .end()
        .end()
        .end();

      // If sLen == 1 ("/"): if fLen == 0, emit "/" to both
      a.get(sLen)
        .i32(1)
        .op(OP.I32_EQ)
        .if_()
        .get(fLen)
        .op(OP.I32_EQZ)
        .if_()
        .i32(SCRATCH_TMP_A)
        .i32(47)
        .store8(0)
        .i32(SCRATCH_TMP_B)
        .i32(47)
        .store8(0)
        .i32(1)
        .set(fLen)
        .i32(1)
        .set(nLen)
        .end()
        .else_()
        // Walk segments of subpath starting at i = 1
        .i32(1)
        .set(i)
        .block()
        .loop()
        .get(i)
        .get(sLen)
        .op(OP.I32_GE_U)
        .brIf(1)
        .get(i)
        .set(segStart)
        .block()
        .loop()
        .get(i)
        .get(sLen)
        .op(OP.I32_GE_U)
        .brIf(1)
        .get(sPtr)
        .get(i)
        .op(OP.I32_ADD)
        .load8u(0)
        .i32(47)
        .op(OP.I32_EQ)
        .brIf(1)
        .get(i)
        .i32(1)
        .op(OP.I32_ADD)
        .set(i)
        .br(0)
        .end()
        .end()
        .get(i)
        .get(segStart)
        .op(OP.I32_SUB)
        .set(segLen)
        // Empty segment "//" -> ERR_BAD_PATH
        .get(segLen)
        .op(OP.I32_EQZ)
        .if_()
        .i32(ERR_BAD_PATH)
        .ret()
        .end()
        // Append '/' to full & norm
        .i32(SCRATCH_TMP_A)
        .get(fLen)
        .op(OP.I32_ADD)
        .i32(47)
        .store8(0)
        .get(fLen)
        .i32(1)
        .op(OP.I32_ADD)
        .set(fLen)
        .i32(SCRATCH_TMP_B)
        .get(nLen)
        .op(OP.I32_ADD)
        .i32(47)
        .store8(0)
        .get(nLen)
        .i32(1)
        .op(OP.I32_ADD)
        .set(nLen)
        // Check if param segment (starts with ':')
        .get(sPtr)
        .get(segStart)
        .op(OP.I32_ADD)
        .load8u(0)
        .i32(58)
        .op(OP.I32_EQ)
        .if_()
        // Must have valid ident after ':'
        .get(sPtr)
        .get(segStart)
        .op(OP.I32_ADD)
        .i32(1)
        .op(OP.I32_ADD)
        .get(segLen)
        .i32(1)
        .op(OP.I32_SUB)
        .call(FN.is_ident)
        .op(OP.I32_EQZ)
        .if_()
        .i32(ERR_BAD_PATH)
        .ret()
        .end()
        // Check duplicate param name in route
        .i32(0)
        .set(k)
        .block()
        .loop()
        .get(k)
        .get(paramCnt)
        .op(OP.I32_GE_U)
        .brIf(1)
        .i32(SCRATCH_PARAMS)
        .get(k)
        .i32(3)
        .op(OP.I32_SHL)
        .op(OP.I32_ADD)
        .load32(0)
        .i32(SCRATCH_PARAMS)
        .get(k)
        .i32(3)
        .op(OP.I32_SHL)
        .op(OP.I32_ADD)
        .load32(4)
        .get(sPtr)
        .get(segStart)
        .op(OP.I32_ADD)
        .i32(1)
        .op(OP.I32_ADD)
        .get(segLen)
        .i32(1)
        .op(OP.I32_SUB)
        .call(FN.eq_bytes)
        .if_()
        .i32(ERR_DUPLICATE)
        .ret()
        .end()
        .get(k)
        .i32(1)
        .op(OP.I32_ADD)
        .set(k)
        .br(0)
        .end()
        .end()
        .get(paramCnt)
        .i32(32)
        .op(OP.I32_GE_U)
        .if_()
        .i32(ERR_CAPACITY)
        .ret()
        .end()
        .i32(SCRATCH_PARAMS)
        .get(paramCnt)
        .i32(3)
        .op(OP.I32_SHL)
        .op(OP.I32_ADD)
        .get(sPtr)
        .get(segStart)
        .op(OP.I32_ADD)
        .i32(1)
        .op(OP.I32_ADD)
        .store32(0)
        .i32(SCRATCH_PARAMS)
        .get(paramCnt)
        .i32(3)
        .op(OP.I32_SHL)
        .op(OP.I32_ADD)
        .get(segLen)
        .i32(1)
        .op(OP.I32_SUB)
        .store32(4)
        .get(paramCnt)
        .i32(1)
        .op(OP.I32_ADD)
        .set(paramCnt)
        // Copy raw ":param" into full, and ":*" into norm
        .i32(0)
        .set(k)
        .block()
        .loop()
        .get(k)
        .get(segLen)
        .op(OP.I32_GE_U)
        .brIf(1)
        .i32(SCRATCH_TMP_A)
        .get(fLen)
        .op(OP.I32_ADD)
        .get(sPtr)
        .get(segStart)
        .op(OP.I32_ADD)
        .get(k)
        .op(OP.I32_ADD)
        .load8u(0)
        .store8(0)
        .get(fLen)
        .i32(1)
        .op(OP.I32_ADD)
        .set(fLen)
        .get(k)
        .i32(1)
        .op(OP.I32_ADD)
        .set(k)
        .br(0)
        .end()
        .end()
        .i32(SCRATCH_TMP_B)
        .get(nLen)
        .op(OP.I32_ADD)
        .i32(58) // ':'
        .store8(0)
        .i32(SCRATCH_TMP_B)
        .get(nLen)
        .op(OP.I32_ADD)
        .i32(1)
        .op(OP.I32_ADD)
        .i32(42) // '*'
        .store8(0)
        .get(nLen)
        .i32(2)
        .op(OP.I32_ADD)
        .set(nLen)
        .else_()
        // Static segment: [A-Za-z0-9_-]+
        .i32(0)
        .set(k)
        .block()
        .loop()
        .get(k)
        .get(segLen)
        .op(OP.I32_GE_U)
        .brIf(1)
        .get(sPtr)
        .get(segStart)
        .op(OP.I32_ADD)
        .get(k)
        .op(OP.I32_ADD)
        .load8u(0)
        .set(c)
        .get(c)
        .i32(65)
        .op(OP.I32_GE_U)
        .get(c)
        .i32(90)
        .op(OP.I32_LE_U)
        .op(OP.I32_AND)
        .get(c)
        .i32(97)
        .op(OP.I32_GE_U)
        .get(c)
        .i32(122)
        .op(OP.I32_LE_U)
        .op(OP.I32_AND)
        .op(OP.I32_OR)
        .get(c)
        .i32(48)
        .op(OP.I32_GE_U)
        .get(c)
        .i32(57)
        .op(OP.I32_LE_U)
        .op(OP.I32_AND)
        .op(OP.I32_OR)
        .get(c)
        .i32(95)
        .op(OP.I32_EQ)
        .op(OP.I32_OR)
        .get(c)
        .i32(45)
        .op(OP.I32_EQ)
        .op(OP.I32_OR)
        .op(OP.I32_EQZ)
        .if_()
        .i32(ERR_BAD_PATH)
        .ret()
        .end()
        .i32(SCRATCH_TMP_A)
        .get(fLen)
        .op(OP.I32_ADD)
        .get(c)
        .store8(0)
        .i32(SCRATCH_TMP_B)
        .get(nLen)
        .op(OP.I32_ADD)
        .get(c)
        .store8(0)
        .get(fLen)
        .i32(1)
        .op(OP.I32_ADD)
        .set(fLen)
        .get(nLen)
        .i32(1)
        .op(OP.I32_ADD)
        .set(nLen)
        .get(k)
        .i32(1)
        .op(OP.I32_ADD)
        .set(k)
        .br(0)
        .end()
        .end()
        .end()
        // Advance past '/'
        .get(i)
        .i32(1)
        .op(OP.I32_ADD)
        .set(i)
        .br(0)
        .end()
        .end()
        .end();

      // Allocate full & norm in string arena and copy
      a.get(fLen).call(FN.arena_alloc).tee(fullDst).i32(0).op(OP.I32_LT_S).if_().i32(ERR_CAPACITY).ret().end();
      a.get(nLen).call(FN.arena_alloc).tee(normDst).i32(0).op(OP.I32_LT_S).if_().i32(ERR_CAPACITY).ret().end();
      a.i32(0).set(i);
      a.block()
        .loop()
        .get(i)
        .get(fLen)
        .op(OP.I32_GE_U)
        .brIf(1)
        .get(fullDst)
        .get(i)
        .op(OP.I32_ADD)
        .i32(SCRATCH_TMP_A)
        .get(i)
        .op(OP.I32_ADD)
        .load8u(0)
        .store8(0)
        .get(i)
        .i32(1)
        .op(OP.I32_ADD)
        .set(i)
        .br(0)
        .end()
        .end();
      a.i32(0).set(i);
      a.block()
        .loop()
        .get(i)
        .get(nLen)
        .op(OP.I32_GE_U)
        .brIf(1)
        .get(normDst)
        .get(i)
        .op(OP.I32_ADD)
        .i32(SCRATCH_TMP_B)
        .get(i)
        .op(OP.I32_ADD)
        .load8u(0)
        .store8(0)
        .get(i)
        .i32(1)
        .op(OP.I32_ADD)
        .set(i)
        .br(0)
        .end()
        .end();
      a.i32(SCRATCH_RES_ADDR).get(fullDst).store32(0);
      a.i32(SCRATCH_RES_ADDR).get(fLen).store32(4);
      a.i32(SCRATCH_RES_ADDR).get(normDst).store32(8);
      a.i32(SCRATCH_RES_ADDR).get(nLen).store32(12);
      a.i32(0);
    },
  );

  // -------------------------------------------------------------------------
  // Generic Comparator & O(N log N) Heapsort (17..18)
  // -------------------------------------------------------------------------
  // cmp_entries(mode, idxA, idxB) -> <0, 0, >0
  defineFn("cmp_entries", [VALTYPE.I32, VALTYPE.I32, VALTYPE.I32], [VALTYPE.I32], (a) => {
    const mode = 0;
    const ia = 1;
    const ib = 2;
    const pa = a.addLocal();
    const pb = a.addLocal();
    const r = a.addLocal();

    // CMP_SVC: service name
    a.get(mode)
      .i32(CMP_SVC)
      .op(OP.I32_EQ)
      .if_()
      .i32(SVC_BASE)
      .get(ia)
      .i32(SVC_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(pa)
      .i32(SVC_BASE)
      .get(ib)
      .i32(SVC_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(pb)
      .get(pa)
      .load32(SVC_NAME_PTR)
      .get(pa)
      .load32(SVC_NAME_LEN)
      .get(pb)
      .load32(SVC_NAME_PTR)
      .get(pb)
      .load32(SVC_NAME_LEN)
      .call(FN.cmp_bytes)
      .ret()
      .end();

    // CMP_SYM: qualified name ("svc.Name")
    a.get(mode)
      .i32(CMP_SYM)
      .op(OP.I32_EQ)
      .if_()
      .i32(SYM_BASE)
      .get(ia)
      .i32(SYM_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(pa)
      .i32(SYM_BASE)
      .get(ib)
      .i32(SYM_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(pb)
      .get(pa)
      .load32(SYM_QNAME_PTR)
      .get(pa)
      .load32(SYM_QNAME_LEN)
      .get(pb)
      .load32(SYM_QNAME_PTR)
      .get(pb)
      .load32(SYM_QNAME_LEN)
      .call(FN.cmp_bytes)
      .ret()
      .end();

    // CMP_RTE_FULL: (full_path, method)
    a.get(mode)
      .i32(CMP_RTE_FULL)
      .op(OP.I32_EQ)
      .if_()
      .i32(RTE_BASE)
      .get(ia)
      .i32(RTE_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(pa)
      .i32(RTE_BASE)
      .get(ib)
      .i32(RTE_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(pb)
      .get(pa)
      .load32(RTE_FULL_PTR)
      .get(pa)
      .load32(RTE_FULL_LEN)
      .get(pb)
      .load32(RTE_FULL_PTR)
      .get(pb)
      .load32(RTE_FULL_LEN)
      .call(FN.cmp_bytes)
      .tee(r)
      .if_()
      .get(r)
      .ret()
      .end()
      .get(pa)
      .load32(RTE_METHOD_PTR)
      .get(pa)
      .load32(RTE_METHOD_LEN)
      .get(pb)
      .load32(RTE_METHOD_PTR)
      .get(pb)
      .load32(RTE_METHOD_LEN)
      .call(FN.cmp_bytes)
      .ret()
      .end();

    // CMP_RTE_NORM: (norm_path, method)
    a.get(mode)
      .i32(CMP_RTE_NORM)
      .op(OP.I32_EQ)
      .if_()
      .i32(RTE_BASE)
      .get(ia)
      .i32(RTE_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(pa)
      .i32(RTE_BASE)
      .get(ib)
      .i32(RTE_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(pb)
      .get(pa)
      .load32(RTE_NORM_PTR)
      .get(pa)
      .load32(RTE_NORM_LEN)
      .get(pb)
      .load32(RTE_NORM_PTR)
      .get(pb)
      .load32(RTE_NORM_LEN)
      .call(FN.cmp_bytes)
      .tee(r)
      .if_()
      .get(r)
      .ret()
      .end()
      .get(pa)
      .load32(RTE_METHOD_PTR)
      .get(pa)
      .load32(RTE_METHOD_LEN)
      .get(pb)
      .load32(RTE_METHOD_PTR)
      .get(pb)
      .load32(RTE_METHOD_LEN)
      .call(FN.cmp_bytes)
      .ret()
      .end();

    // CMP_FLD: field name
    a.get(mode)
      .i32(CMP_FLD)
      .op(OP.I32_EQ)
      .if_()
      .i32(FLD_BASE)
      .get(ia)
      .i32(FLD_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(pa)
      .i32(FLD_BASE)
      .get(ib)
      .i32(FLD_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(pb)
      .get(pa)
      .load32(FLD_NAME_PTR)
      .get(pa)
      .load32(FLD_NAME_LEN)
      .get(pb)
      .load32(FLD_NAME_PTR)
      .get(pb)
      .load32(FLD_NAME_LEN)
      .call(FN.cmp_bytes)
      .ret()
      .end();

    // CMP_VAR: enum variant name
    a.get(mode)
      .i32(CMP_VAR)
      .op(OP.I32_EQ)
      .if_()
      .i32(VAR_BASE)
      .get(ia)
      .i32(VAR_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(pa)
      .i32(VAR_BASE)
      .get(ib)
      .i32(VAR_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(pb)
      .get(pa)
      .load32(0)
      .get(pa)
      .load32(4)
      .get(pb)
      .load32(0)
      .get(pb)
      .load32(4)
      .call(FN.cmp_bytes)
      .ret()
      .end();

    // CMP_RTE_HANDLER: (svc_idx, handler_name)
    a.i32(RTE_BASE).get(ia).i32(RTE_STRIDE).op(OP.I32_MUL).op(OP.I32_ADD).set(pa);
    a.i32(RTE_BASE).get(ib).i32(RTE_STRIDE).op(OP.I32_MUL).op(OP.I32_ADD).set(pb);
    a.get(pa)
      .load32(RTE_SVC_IDX)
      .get(pb)
      .load32(RTE_SVC_IDX)
      .op(OP.I32_SUB)
      .tee(r)
      .if_()
      .get(r)
      .ret()
      .end();
    a.get(pa)
      .load32(RTE_HANDLER_PTR)
      .get(pa)
      .load32(RTE_HANDLER_LEN)
      .get(pb)
      .load32(RTE_HANDLER_PTR)
      .get(pb)
      .load32(RTE_HANDLER_LEN)
      .call(FN.cmp_bytes);
  });

  // heapsort(arr_ptr, count, cmp_mode) — in-place O(N log N) deterministic sort on i32 index array
  defineFn("heapsort", [VALTYPE.I32, VALTYPE.I32, VALTYPE.I32], [], (a) => {
    const arr = 0;
    const count = 1;
    const mode = 2;
    const start = a.addLocal();
    const end = a.addLocal();
    const root = a.addLocal();
    const child = a.addLocal();
    const swapIdx = a.addLocal();
    const tmp = a.addLocal();

    a.get(count).i32(2).op(OP.I32_LT_S).if_().ret().end();

    const emitSiftDown = (endLocal) => {
      // Sifts down from `root` while `root*2 + 1 < endLocal`
      a.block()
        .loop()
        .get(root)
        .i32(1)
        .op(OP.I32_SHL)
        .i32(1)
        .op(OP.I32_ADD)
        .tee(child)
        .get(endLocal)
        .op(OP.I32_GE_S)
        .brIf(1)
        .get(root)
        .set(swapIdx)
        // if arr[swapIdx] < arr[child] => swapIdx = child
        .get(mode)
        .get(arr)
        .get(swapIdx)
        .i32(2)
        .op(OP.I32_SHL)
        .op(OP.I32_ADD)
        .load32(0)
        .get(arr)
        .get(child)
        .i32(2)
        .op(OP.I32_SHL)
        .op(OP.I32_ADD)
        .load32(0)
        .call(FN.cmp_entries)
        .i32(0)
        .op(OP.I32_LT_S)
        .if_()
        .get(child)
        .set(swapIdx)
        .end()
        // if child + 1 < endLocal && arr[swapIdx] < arr[child + 1] => swapIdx = child + 1
        .get(child)
        .i32(1)
        .op(OP.I32_ADD)
        .get(endLocal)
        .op(OP.I32_LT_S)
        .if_()
        .get(mode)
        .get(arr)
        .get(swapIdx)
        .i32(2)
        .op(OP.I32_SHL)
        .op(OP.I32_ADD)
        .load32(0)
        .get(arr)
        .get(child)
        .i32(1)
        .op(OP.I32_ADD)
        .i32(2)
        .op(OP.I32_SHL)
        .op(OP.I32_ADD)
        .load32(0)
        .call(FN.cmp_entries)
        .i32(0)
        .op(OP.I32_LT_S)
        .if_()
        .get(child)
        .i32(1)
        .op(OP.I32_ADD)
        .set(swapIdx)
        .end()
        .end()
        .get(swapIdx)
        .get(root)
        .op(OP.I32_EQ)
        .brIf(1)
        // swap arr[root] and arr[swapIdx]
        .get(arr)
        .get(root)
        .i32(2)
        .op(OP.I32_SHL)
        .op(OP.I32_ADD)
        .load32(0)
        .set(tmp)
        .get(arr)
        .get(root)
        .i32(2)
        .op(OP.I32_SHL)
        .op(OP.I32_ADD)
        .get(arr)
        .get(swapIdx)
        .i32(2)
        .op(OP.I32_SHL)
        .op(OP.I32_ADD)
        .load32(0)
        .store32(0)
        .get(arr)
        .get(swapIdx)
        .i32(2)
        .op(OP.I32_SHL)
        .op(OP.I32_ADD)
        .get(tmp)
        .store32(0)
        .get(swapIdx)
        .set(root)
        .br(0)
        .end()
        .end();
    };

    // Build max heap: start = (count - 2) / 2 down to 0
    a.get(count).i32(2).op(OP.I32_SUB).i32(1).op(OP.I32_SHR_S).set(start);
    a.block()
      .loop()
      .get(start)
      .i32(0)
      .op(OP.I32_LT_S)
      .brIf(1)
      .get(start)
      .set(root);
    emitSiftDown(count);
    a.get(start).i32(1).op(OP.I32_SUB).set(start).br(0).end().end();

    // Extract elements: end = count - 1 down to 1
    a.get(count).i32(1).op(OP.I32_SUB).set(end);
    a.block()
      .loop()
      .get(end)
      .i32(0)
      .op(OP.I32_LE_S)
      .brIf(1)
      // swap arr[0] and arr[end]
      .get(arr)
      .load32(0)
      .set(tmp)
      .get(arr)
      .get(arr)
      .get(end)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .store32(0)
      .get(arr)
      .get(end)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .get(tmp)
      .store32(0)
      .i32(0)
      .set(root);
    emitSiftDown(end);
    a.get(end).i32(1).op(OP.I32_SUB).set(end).br(0).end().end();
  });

  // -------------------------------------------------------------------------
  // Binary Search Symbol Lookup & Type Resolver (19..20)
  // -------------------------------------------------------------------------
  // find_symbol(qptr, qlen) -> symbol index in SYM_BASE, or -1 if not found (uses sorted SORT_SYM_IDX)
  defineFn("find_symbol", [VALTYPE.I32, VALTYPE.I32], [VALTYPE.I32], (a) => {
    const qptr = 0;
    const qlen = 1;
    const lo = a.addLocal();
    const hi = a.addLocal();
    const mid = a.addLocal();
    const symIdx = a.addLocal();
    const sp = a.addLocal();
    const c = a.addLocal();
    a.i32(0).set(lo).gget(G_SYM_CNT).set(hi);
    a.block()
      .loop()
      .get(lo)
      .get(hi)
      .op(OP.I32_GE_S)
      .brIf(1)
      .get(lo)
      .get(hi)
      .get(lo)
      .op(OP.I32_SUB)
      .i32(1)
      .op(OP.I32_SHR_S)
      .op(OP.I32_ADD)
      .set(mid)
      .i32(SORT_SYM_IDX)
      .get(mid)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .set(symIdx)
      .i32(SYM_BASE)
      .get(symIdx)
      .i32(SYM_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(sp)
      .get(sp)
      .load32(SYM_QNAME_PTR)
      .get(sp)
      .load32(SYM_QNAME_LEN)
      .get(qptr)
      .get(qlen)
      .call(FN.cmp_bytes)
      .tee(c)
      .op(OP.I32_EQZ)
      .if_()
      .get(symIdx)
      .ret()
      .end()
      .get(c)
      .i32(0)
      .op(OP.I32_LT_S)
      .if_()
      .get(mid)
      .i32(1)
      .op(OP.I32_ADD)
      .set(lo)
      .else_()
      .get(mid)
      .set(hi)
      .end()
      .br(0)
      .end()
      .end();
    a.i32(-1);
  });

  // resolve_type_ref(svcIdx, rawPtr, rawLen, allowPrim) -> 0 ok (writes SCRATCH_RES_ADDR: kind, qptr, qlen), else ERR_UNRESOLVED_TYPE
  defineFn(
    "resolve_type_ref",
    [VALTYPE.I32, VALTYPE.I32, VALTYPE.I32, VALTYPE.I32],
    [VALTYPE.I32],
    (a) => {
      const svcIdx = 0;
      const rPtr = 1;
      const rLen = 2;
      const allowPrim = 3;
      const i = a.addLocal();
      const hasDot = a.addLocal();
      const svcPtr = a.addLocal();
      const sNamePtr = a.addLocal();
      const sNameLen = a.addLocal();
      const symIdx = a.addLocal();
      const sp = a.addLocal();

      // Check primitives if allowPrim != 0
      a.get(allowPrim).if_();
      for (const pk of ["p_u32", "p_u64", "p_i32", "p_i64", "p_bool", "p_string", "p_bytes"]) {
        eqStatic(a, rPtr, rLen, pk);
        a.if_()
          .i32(SCRATCH_RES_ADDR)
          .i32(0)
          .store32(0)
          .i32(SCRATCH_RES_ADDR)
          .get(rPtr)
          .store32(4)
          .i32(SCRATCH_RES_ADDR)
          .get(rLen)
          .store32(8)
          .i32(0)
          .ret()
          .end();
      }
      a.end();

      // Check if raw contains '.'
      a.i32(0).set(hasDot).i32(0).set(i);
      a.block()
        .loop()
        .get(i)
        .get(rLen)
        .op(OP.I32_GE_U)
        .brIf(1)
        .get(rPtr)
        .get(i)
        .op(OP.I32_ADD)
        .load8u(0)
        .i32(46) // '.'
        .op(OP.I32_EQ)
        .if_()
        .i32(1)
        .set(hasDot)
        .br(2)
        .end()
        .get(i)
        .i32(1)
        .op(OP.I32_ADD)
        .set(i)
        .br(0)
        .end()
        .end();

      a.get(hasDot)
        .if_()
        .get(rPtr)
        .get(rLen)
        .call(FN.find_symbol)
        .set(symIdx)
        .else_()
        // Build "<service>.<raw>" in SCRATCH_QNAME
        .i32(SVC_BASE)
        .get(svcIdx)
        .i32(SVC_STRIDE)
        .op(OP.I32_MUL)
        .op(OP.I32_ADD)
        .set(svcPtr)
        .get(svcPtr)
        .load32(SVC_NAME_PTR)
        .set(sNamePtr)
        .get(svcPtr)
        .load32(SVC_NAME_LEN)
        .set(sNameLen)
        .get(sNameLen)
        .get(rLen)
        .op(OP.I32_ADD)
        .i32(1)
        .op(OP.I32_ADD)
        .i32(250)
        .op(OP.I32_GT_U)
        .if_()
        .i32(ERR_UNRESOLVED_TYPE)
        .ret()
        .end()
        .i32(0)
        .set(i)
        .block()
        .loop()
        .get(i)
        .get(sNameLen)
        .op(OP.I32_GE_U)
        .brIf(1)
        .i32(SCRATCH_QNAME)
        .get(i)
        .op(OP.I32_ADD)
        .get(sNamePtr)
        .get(i)
        .op(OP.I32_ADD)
        .load8u(0)
        .store8(0)
        .get(i)
        .i32(1)
        .op(OP.I32_ADD)
        .set(i)
        .br(0)
        .end()
        .end()
        .i32(SCRATCH_QNAME)
        .get(sNameLen)
        .op(OP.I32_ADD)
        .i32(46)
        .store8(0)
        .i32(0)
        .set(i)
        .block()
        .loop()
        .get(i)
        .get(rLen)
        .op(OP.I32_GE_U)
        .brIf(1)
        .i32(SCRATCH_QNAME)
        .get(sNameLen)
        .op(OP.I32_ADD)
        .i32(1)
        .op(OP.I32_ADD)
        .get(i)
        .op(OP.I32_ADD)
        .get(rPtr)
        .get(i)
        .op(OP.I32_ADD)
        .load8u(0)
        .store8(0)
        .get(i)
        .i32(1)
        .op(OP.I32_ADD)
        .set(i)
        .br(0)
        .end()
        .end()
        .i32(SCRATCH_QNAME)
        .get(sNameLen)
        .get(rLen)
        .op(OP.I32_ADD)
        .i32(1)
        .op(OP.I32_ADD)
        .call(FN.find_symbol)
        .set(symIdx)
        .end();

      a.get(symIdx).i32(0).op(OP.I32_LT_S).if_().i32(ERR_UNRESOLVED_TYPE).ret().end();
      a.i32(SYM_BASE).get(symIdx).i32(SYM_STRIDE).op(OP.I32_MUL).op(OP.I32_ADD).set(sp);
      a.i32(SCRATCH_RES_ADDR).get(sp).load32(SYM_KIND).store32(0);
      a.i32(SCRATCH_RES_ADDR).get(sp).load32(SYM_QNAME_PTR).store32(4);
      a.i32(SCRATCH_RES_ADDR).get(sp).load32(SYM_QNAME_LEN).store32(8);
      a.i32(0);
    },
  );

  // -------------------------------------------------------------------------
  // File Parser (21)
  // -------------------------------------------------------------------------
  // parse_file(srcPathPtr, srcPathLen, contentPtr, contentLen) -> 0 ok or negative error code
  defineFn(
    "parse_file",
    [VALTYPE.I32, VALTYPE.I32, VALTYPE.I32, VALTYPE.I32],
    [VALTYPE.I32],
    (a) => {
      const srcPtr = 0;
      const srcLen = 1;
      const cPtr = 2;
      const cLen = 3;
      const pos = a.addLocal();
      const lineStart = a.addLocal();
      const lineLen = a.addLocal();
      const tokCnt = a.addLocal();
      const curSvc = a.addLocal();
      const curTypeSym = a.addLocal();
      const t0Ptr = a.addLocal();
      const t0Len = a.addLocal();
      const t1Ptr = a.addLocal();
      const t1Len = a.addLocal();
      const t2Ptr = a.addLocal();
      const t2Len = a.addLocal();
      const t3Ptr = a.addLocal();
      const t3Len = a.addLocal();
      const recPtr = a.addLocal();
      const tmp = a.addLocal();
      const qPtr = a.addLocal();
      const sNamePtr = a.addLocal();
      const sNameLen = a.addLocal();
      const k = a.addLocal();
      const vPtr = a.addLocal();
      const vLen = a.addLocal();

      const loadTok = (idx, pLoc, lLoc) => {
        a.i32(TOKENS_ADDR + idx * 8).load32(0).set(pLoc);
        a.i32(TOKENS_ADDR + idx * 8).load32(4).set(lLoc);
      };

      // Helper to close active service block length up to `endPtr`
      const closeActiveSvc = (endExpr) => {
        a.get(curSvc)
          .i32(0)
          .op(OP.I32_GE_S)
          .if_()
          .i32(SVC_BASE)
          .get(curSvc)
          .i32(SVC_STRIDE)
          .op(OP.I32_MUL)
          .op(OP.I32_ADD)
          .set(recPtr);
        endExpr();
        a.get(recPtr)
          .load32(SVC_BLK_PTR)
          .op(OP.I32_SUB)
          .set(tmp)
          .get(recPtr)
          .get(tmp)
          .store32(SVC_BLK_LEN)
          .end();
      };

      a.i32(-1).set(curSvc).i32(-1).set(curTypeSym).i32(0).set(pos);

      a.block()
        .loop()
        .get(pos)
        .get(cLen)
        .op(OP.I32_GE_U)
        .brIf(1)
        .get(pos)
        .set(lineStart)
        // Scan to '\n' or EOF
        .block()
        .loop()
        .get(pos)
        .get(cLen)
        .op(OP.I32_GE_U)
        .brIf(1)
        .get(cPtr)
        .get(pos)
        .op(OP.I32_ADD)
        .load8u(0)
        .i32(10)
        .op(OP.I32_EQ)
        .brIf(1)
        .get(pos)
        .i32(1)
        .op(OP.I32_ADD)
        .set(pos)
        .br(0)
        .end()
        .end()
        .get(pos)
        .get(lineStart)
        .op(OP.I32_SUB)
        .set(lineLen)
        // Advance past '\n' if present
        .get(pos)
        .get(cLen)
        .op(OP.I32_LT_U)
        .if_()
        .get(pos)
        .i32(1)
        .op(OP.I32_ADD)
        .set(pos)
        .end()
        // Strip trailing '\r'
        .get(lineLen)
        .i32(0)
        .op(OP.I32_GT_U)
        .if_()
        .get(cPtr)
        .get(lineStart)
        .op(OP.I32_ADD)
        .get(lineLen)
        .op(OP.I32_ADD)
        .i32(1)
        .op(OP.I32_SUB)
        .load8u(0)
        .i32(13)
        .op(OP.I32_EQ)
        .if_()
        .get(lineLen)
        .i32(1)
        .op(OP.I32_SUB)
        .set(lineLen)
        .end()
        .end()
        // Tokenize line
        .get(cPtr)
        .get(lineStart)
        .op(OP.I32_ADD)
        .get(lineLen)
        .call(FN.tokenize_line)
        .tee(tokCnt)
        .i32(0)
        .op(OP.I32_LT_S)
        .if_()
        .i32(ERR_BAD_DIRECTIVE)
        .ret()
        .end()
        .get(tokCnt)
        .op(OP.I32_EQZ)
        .brIf(0); // skip empty / comment line

      loadTok(0, t0Ptr, t0Len);

      // --- Directive 1: service <name> <version> <prefix> ---
      eqStatic(a, t0Ptr, t0Len, "kw_service");
      a.if_();
      a.get(tokCnt).i32(4).op(OP.I32_NE).if_().i32(ERR_BAD_DIRECTIVE).ret().end();
      loadTok(1, t1Ptr, t1Len);
      loadTok(2, t2Ptr, t2Len);
      loadTok(3, t3Ptr, t3Len);
      a.get(t1Ptr).get(t1Len).call(FN.is_ident).op(OP.I32_EQZ).if_().i32(ERR_BAD_TOKEN).ret().end();
      a.get(t2Ptr).get(t2Len).call(FN.parse_u32).tee(tmp).i32(0).op(OP.I32_LT_S).if_().i32(ERR_BAD_TOKEN).ret().end();
      a.get(t3Ptr).get(t3Len).call(FN.validate_prefix).op(OP.I32_EQZ).if_().i32(ERR_BAD_PATH).ret().end();
      a.gget(G_SVC_CNT).i32(MAX_SERVICES).op(OP.I32_GE_U).if_().i32(ERR_CAPACITY).ret().end();
      // Close prior service block
      closeActiveSvc(() => a.get(cPtr).get(lineStart).op(OP.I32_ADD));
      // Append new service
      a.gget(G_SVC_CNT).set(curSvc);
      a.gget(G_SVC_CNT).i32(1).op(OP.I32_ADD).gset(G_SVC_CNT);
      a.i32(-1).set(curTypeSym);
      a.i32(SVC_BASE).get(curSvc).i32(SVC_STRIDE).op(OP.I32_MUL).op(OP.I32_ADD).set(recPtr);
      a.get(recPtr).get(t1Ptr).store32(SVC_NAME_PTR);
      a.get(recPtr).get(t1Len).store32(SVC_NAME_LEN);
      a.get(recPtr).get(tmp).store32(SVC_VERSION);
      a.get(recPtr).get(t3Ptr).store32(SVC_PREFIX_PTR);
      a.get(recPtr).get(t3Len).store32(SVC_PREFIX_LEN);
      a.get(recPtr).get(srcPtr).store32(SVC_SRC_PTR);
      a.get(recPtr).get(srcLen).store32(SVC_SRC_LEN);
      a.get(recPtr).get(cPtr).get(lineStart).op(OP.I32_ADD).store32(SVC_BLK_PTR);
      a.get(recPtr).i32(0).store32(SVC_BLK_LEN);
      a.br(1); // continue outer line loop
      a.end();

      // --- Directive 2: enum <Name> <V1> [V2...] ---
      eqStatic(a, t0Ptr, t0Len, "kw_enum");
      a.if_();
      a.get(curSvc).i32(0).op(OP.I32_LT_S).if_().i32(ERR_OUT_OF_CONTEXT).ret().end();
      a.get(tokCnt).i32(3).op(OP.I32_LT_S).get(tokCnt).i32(18).op(OP.I32_GT_S).op(OP.I32_OR).if_().i32(ERR_BAD_DIRECTIVE).ret().end();
      loadTok(1, t1Ptr, t1Len);
      a.get(t1Ptr).get(t1Len).call(FN.is_ident).op(OP.I32_EQZ).if_().i32(ERR_BAD_TOKEN).ret().end();
      a.gget(G_SYM_CNT).i32(MAX_SYMBOLS).op(OP.I32_GE_U).if_().i32(ERR_CAPACITY).ret().end();
      a.gget(G_VAR_CNT).get(tokCnt).i32(2).op(OP.I32_SUB).op(OP.I32_ADD).i32(MAX_VARIANTS).op(OP.I32_GT_U).if_().i32(ERR_CAPACITY).ret().end();
      a.i32(-1).set(curTypeSym);
      // Allocate qname = "<svc>.<Name>"
      a.i32(SVC_BASE).get(curSvc).i32(SVC_STRIDE).op(OP.I32_MUL).op(OP.I32_ADD).set(recPtr);
      a.get(recPtr).load32(SVC_NAME_PTR).set(sNamePtr);
      a.get(recPtr).load32(SVC_NAME_LEN).set(sNameLen);
      a.get(sNameLen).get(t1Len).op(OP.I32_ADD).i32(1).op(OP.I32_ADD).call(FN.arena_alloc).tee(qPtr).i32(0).op(OP.I32_LT_S).if_().i32(ERR_CAPACITY).ret().end();
      a.i32(0).set(k);
      a.block().loop().get(k).get(sNameLen).op(OP.I32_GE_U).brIf(1)
        .get(qPtr).get(k).op(OP.I32_ADD).get(sNamePtr).get(k).op(OP.I32_ADD).load8u(0).store8(0)
        .get(k).i32(1).op(OP.I32_ADD).set(k).br(0).end().end();
      a.get(qPtr).get(sNameLen).op(OP.I32_ADD).i32(46).store8(0);
      a.i32(0).set(k);
      a.block().loop().get(k).get(t1Len).op(OP.I32_GE_U).brIf(1)
        .get(qPtr).get(sNameLen).op(OP.I32_ADD).i32(1).op(OP.I32_ADD).get(k).op(OP.I32_ADD)
        .get(t1Ptr).get(k).op(OP.I32_ADD).load8u(0).store8(0)
        .get(k).i32(1).op(OP.I32_ADD).set(k).br(0).end().end();
      // Store symbol record
      a.i32(SYM_BASE).gget(G_SYM_CNT).i32(SYM_STRIDE).op(OP.I32_MUL).op(OP.I32_ADD).set(recPtr);
      a.get(recPtr).i32(1).store32(SYM_KIND);
      a.get(recPtr).get(curSvc).store32(SYM_SVC_IDX);
      a.get(recPtr).get(t1Ptr).store32(SYM_NAME_PTR);
      a.get(recPtr).get(t1Len).store32(SYM_NAME_LEN);
      a.get(recPtr).get(qPtr).store32(SYM_QNAME_PTR);
      a.get(recPtr).get(sNameLen).get(t1Len).op(OP.I32_ADD).i32(1).op(OP.I32_ADD).store32(SYM_QNAME_LEN);
      a.get(recPtr).gget(G_VAR_CNT).store32(SYM_CHILD_START);
      a.get(recPtr).get(tokCnt).i32(2).op(OP.I32_SUB).store32(SYM_CHILD_COUNT);
      a.gget(G_SYM_CNT).i32(1).op(OP.I32_ADD).gset(G_SYM_CNT);
      a.gget(G_ENUM_CNT).i32(1).op(OP.I32_ADD).gset(G_ENUM_CNT);
      // Store each variant token 2..tokCnt-1
      a.i32(2).set(k);
      a.block()
        .loop()
        .get(k)
        .get(tokCnt)
        .op(OP.I32_GE_S)
        .brIf(1)
        .i32(TOKENS_ADDR)
        .get(k)
        .i32(3)
        .op(OP.I32_SHL)
        .op(OP.I32_ADD)
        .load32(0)
        .set(vPtr)
        .i32(TOKENS_ADDR)
        .get(k)
        .i32(3)
        .op(OP.I32_SHL)
        .op(OP.I32_ADD)
        .load32(4)
        .set(vLen)
        .get(vPtr)
        .get(vLen)
        .call(FN.is_ident)
        .op(OP.I32_EQZ)
        .if_()
        .i32(ERR_BAD_TOKEN)
        .ret()
        .end()
        .i32(VAR_BASE)
        .gget(G_VAR_CNT)
        .i32(VAR_STRIDE)
        .op(OP.I32_MUL)
        .op(OP.I32_ADD)
        .get(vPtr)
        .store32(0)
        .i32(VAR_BASE)
        .gget(G_VAR_CNT)
        .i32(VAR_STRIDE)
        .op(OP.I32_MUL)
        .op(OP.I32_ADD)
        .get(vLen)
        .store32(4)
        .gget(G_VAR_CNT)
        .i32(1)
        .op(OP.I32_ADD)
        .gset(G_VAR_CNT)
        .get(k)
        .i32(1)
        .op(OP.I32_ADD)
        .set(k)
        .br(0)
        .end()
        .end();
      a.br(1);
      a.end();

      // --- Directive 3: type <Name> ---
      eqStatic(a, t0Ptr, t0Len, "kw_type");
      a.if_();
      a.get(curSvc).i32(0).op(OP.I32_LT_S).if_().i32(ERR_OUT_OF_CONTEXT).ret().end();
      a.get(tokCnt).i32(2).op(OP.I32_NE).if_().i32(ERR_BAD_DIRECTIVE).ret().end();
      loadTok(1, t1Ptr, t1Len);
      a.get(t1Ptr).get(t1Len).call(FN.is_ident).op(OP.I32_EQZ).if_().i32(ERR_BAD_TOKEN).ret().end();
      a.gget(G_SYM_CNT).i32(MAX_SYMBOLS).op(OP.I32_GE_U).if_().i32(ERR_CAPACITY).ret().end();
      a.i32(SVC_BASE).get(curSvc).i32(SVC_STRIDE).op(OP.I32_MUL).op(OP.I32_ADD).set(recPtr);
      a.get(recPtr).load32(SVC_NAME_PTR).set(sNamePtr);
      a.get(recPtr).load32(SVC_NAME_LEN).set(sNameLen);
      a.get(sNameLen).get(t1Len).op(OP.I32_ADD).i32(1).op(OP.I32_ADD).call(FN.arena_alloc).tee(qPtr).i32(0).op(OP.I32_LT_S).if_().i32(ERR_CAPACITY).ret().end();
      a.i32(0).set(k);
      a.block().loop().get(k).get(sNameLen).op(OP.I32_GE_U).brIf(1)
        .get(qPtr).get(k).op(OP.I32_ADD).get(sNamePtr).get(k).op(OP.I32_ADD).load8u(0).store8(0)
        .get(k).i32(1).op(OP.I32_ADD).set(k).br(0).end().end();
      a.get(qPtr).get(sNameLen).op(OP.I32_ADD).i32(46).store8(0);
      a.i32(0).set(k);
      a.block().loop().get(k).get(t1Len).op(OP.I32_GE_U).brIf(1)
        .get(qPtr).get(sNameLen).op(OP.I32_ADD).i32(1).op(OP.I32_ADD).get(k).op(OP.I32_ADD)
        .get(t1Ptr).get(k).op(OP.I32_ADD).load8u(0).store8(0)
        .get(k).i32(1).op(OP.I32_ADD).set(k).br(0).end().end();
      a.gget(G_SYM_CNT).set(curTypeSym);
      a.i32(SYM_BASE).get(curTypeSym).i32(SYM_STRIDE).op(OP.I32_MUL).op(OP.I32_ADD).set(recPtr);
      a.get(recPtr).i32(2).store32(SYM_KIND);
      a.get(recPtr).get(curSvc).store32(SYM_SVC_IDX);
      a.get(recPtr).get(t1Ptr).store32(SYM_NAME_PTR);
      a.get(recPtr).get(t1Len).store32(SYM_NAME_LEN);
      a.get(recPtr).get(qPtr).store32(SYM_QNAME_PTR);
      a.get(recPtr).get(sNameLen).get(t1Len).op(OP.I32_ADD).i32(1).op(OP.I32_ADD).store32(SYM_QNAME_LEN);
      a.get(recPtr).gget(G_FLD_CNT).store32(SYM_CHILD_START);
      a.get(recPtr).i32(0).store32(SYM_CHILD_COUNT);
      a.gget(G_SYM_CNT).i32(1).op(OP.I32_ADD).gset(G_SYM_CNT);
      a.gget(G_TYPE_CNT).i32(1).op(OP.I32_ADD).gset(G_TYPE_CNT);
      a.br(1);
      a.end();

      // --- Directive 4: field <name> <type_ref> <required|optional> ---
      eqStatic(a, t0Ptr, t0Len, "kw_field");
      a.if_();
      a.get(curTypeSym).i32(0).op(OP.I32_LT_S).if_().i32(ERR_OUT_OF_CONTEXT).ret().end();
      a.get(tokCnt).i32(4).op(OP.I32_NE).if_().i32(ERR_BAD_DIRECTIVE).ret().end();
      loadTok(1, t1Ptr, t1Len);
      loadTok(2, t2Ptr, t2Len);
      loadTok(3, t3Ptr, t3Len);
      a.get(t1Ptr).get(t1Len).call(FN.is_ident).op(OP.I32_EQZ).if_().i32(ERR_BAD_TOKEN).ret().end();
      eqStatic(a, t3Ptr, t3Len, "kw_required");
      a.if_().i32(1).set(tmp).else_();
      eqStatic(a, t3Ptr, t3Len, "kw_optional");
      a.if_().i32(0).set(tmp).else_().i32(ERR_BAD_TOKEN).ret().end().end();
      a.gget(G_FLD_CNT).i32(MAX_FIELDS).op(OP.I32_GE_U).if_().i32(ERR_CAPACITY).ret().end();
      a.i32(FLD_BASE).gget(G_FLD_CNT).i32(FLD_STRIDE).op(OP.I32_MUL).op(OP.I32_ADD).set(recPtr);
      a.get(recPtr).get(t1Ptr).store32(FLD_NAME_PTR);
      a.get(recPtr).get(t1Len).store32(FLD_NAME_LEN);
      a.get(recPtr).get(t2Ptr).store32(FLD_RAW_PTR);
      a.get(recPtr).get(t2Len).store32(FLD_RAW_LEN);
      a.get(recPtr).get(tmp).store32(FLD_REQUIRED);
      a.gget(G_FLD_CNT).i32(1).op(OP.I32_ADD).gset(G_FLD_CNT);
      // Increment parent type's child_count
      a.i32(SYM_BASE).get(curTypeSym).i32(SYM_STRIDE).op(OP.I32_MUL).op(OP.I32_ADD).set(recPtr);
      a.get(recPtr).get(recPtr).load32(SYM_CHILD_COUNT).i32(1).op(OP.I32_ADD).store32(SYM_CHILD_COUNT);
      a.br(1);
      a.end();

      // --- Directive 5: route <METHOD> <subpath> <handler> <req> <resp> <auth> <rate_rpm> ---
      eqStatic(a, t0Ptr, t0Len, "kw_route");
      a.if_();
      a.get(curSvc).i32(0).op(OP.I32_LT_S).if_().i32(ERR_OUT_OF_CONTEXT).ret().end();
      a.get(tokCnt).i32(8).op(OP.I32_NE).if_().i32(ERR_BAD_DIRECTIVE).ret().end();
      a.i32(-1).set(curTypeSym);
      a.gget(G_RTE_CNT).i32(MAX_ROUTES).op(OP.I32_GE_U).if_().i32(ERR_CAPACITY).ret().end();
      // Validate HTTP method (tok 1)
      loadTok(1, t1Ptr, t1Len);
      eqStatic(a, t1Ptr, t1Len, "m_get");
      eqStatic(a, t1Ptr, t1Len, "m_post");
      a.op(OP.I32_OR);
      eqStatic(a, t1Ptr, t1Len, "m_put");
      a.op(OP.I32_OR);
      eqStatic(a, t1Ptr, t1Len, "m_patch");
      a.op(OP.I32_OR);
      eqStatic(a, t1Ptr, t1Len, "m_delete");
      a.op(OP.I32_OR).op(OP.I32_EQZ).if_().i32(ERR_BAD_TOKEN).ret().end();
      // Validate handler (tok 3)
      loadTok(3, t3Ptr, t3Len);
      a.get(t3Ptr).get(t3Len).call(FN.is_ident).op(OP.I32_EQZ).if_().i32(ERR_BAD_TOKEN).ret().end();
      // Validate auth (tok 6)
      loadTok(6, vPtr, vLen);
      eqStatic(a, vPtr, vLen, "kw_none");
      eqStatic(a, vPtr, vLen, "kw_bearer");
      a.op(OP.I32_OR);
      eqStatic(a, vPtr, vLen, "kw_admin");
      a.op(OP.I32_OR).op(OP.I32_EQZ).if_().i32(ERR_BAD_TOKEN).ret().end();
      // Validate rate_rpm (tok 7)
      loadTok(7, t2Ptr, t2Len);
      a.get(t2Ptr).get(t2Len).call(FN.parse_u32).tee(tmp).i32(0).op(OP.I32_LT_S).if_().i32(ERR_BAD_TOKEN).ret().end();
      // Validate & materialize full/normalized path using service prefix + tok 2
      a.i32(SVC_BASE).get(curSvc).i32(SVC_STRIDE).op(OP.I32_MUL).op(OP.I32_ADD).set(recPtr);
      loadTok(2, t2Ptr, t2Len);
      a.get(recPtr)
        .load32(SVC_PREFIX_PTR)
        .get(recPtr)
        .load32(SVC_PREFIX_LEN)
        .get(t2Ptr)
        .get(t2Len)
        .call(FN.build_route_paths)
        .tee(k)
        .i32(0)
        .op(OP.I32_LT_S)
        .if_()
        .get(k)
        .ret()
        .end();
      // Store route record
      a.i32(RTE_BASE).gget(G_RTE_CNT).i32(RTE_STRIDE).op(OP.I32_MUL).op(OP.I32_ADD).set(recPtr);
      a.get(recPtr).get(t1Ptr).store32(RTE_METHOD_PTR);
      a.get(recPtr).get(t1Len).store32(RTE_METHOD_LEN);
      a.get(recPtr).i32(SCRATCH_RES_ADDR).load32(0).store32(RTE_FULL_PTR);
      a.get(recPtr).i32(SCRATCH_RES_ADDR).load32(4).store32(RTE_FULL_LEN);
      a.get(recPtr).i32(SCRATCH_RES_ADDR).load32(8).store32(RTE_NORM_PTR);
      a.get(recPtr).i32(SCRATCH_RES_ADDR).load32(12).store32(RTE_NORM_LEN);
      a.get(recPtr).get(curSvc).store32(RTE_SVC_IDX);
      a.get(recPtr).get(t3Ptr).store32(RTE_HANDLER_PTR);
      a.get(recPtr).get(t3Len).store32(RTE_HANDLER_LEN);
      // req (tok 4) & resp (tok 5) stored raw first, resolved after all symbols parsed
      a.get(recPtr).i32(TOKENS_ADDR + 4 * 8).load32(0).store32(RTE_REQ_PTR);
      a.get(recPtr).i32(TOKENS_ADDR + 4 * 8).load32(4).store32(RTE_REQ_LEN);
      a.get(recPtr).i32(TOKENS_ADDR + 5 * 8).load32(0).store32(RTE_RESP_PTR);
      a.get(recPtr).i32(TOKENS_ADDR + 5 * 8).load32(4).store32(RTE_RESP_LEN);
      a.get(recPtr).get(vPtr).store32(RTE_AUTH_PTR);
      a.get(recPtr).get(vLen).store32(RTE_AUTH_LEN);
      a.get(recPtr).get(tmp).store32(RTE_RATE);
      a.gget(G_RTE_CNT).i32(1).op(OP.I32_ADD).gset(G_RTE_CNT);
      a.br(1);
      a.end();

      // Unknown directive
      a.i32(ERR_BAD_DIRECTIVE).ret();
      a.end().end(); // end line loop/block

      // Close last active service block up to end of file
      closeActiveSvc(() => a.get(cPtr).get(cLen).op(OP.I32_ADD));
      a.i32(0);
    },
  );

  // -------------------------------------------------------------------------
  // Deterministic Output Emitter (22)
  // -------------------------------------------------------------------------
  defineFn("emit_output", [], [], (a) => {
    const i = a.addLocal();
    const j = a.addLocal();
    const idx = a.addLocal();
    const rec = a.addLocal();
    const childStart = a.addLocal();
    const childCnt = a.addLocal();
    const childRec = a.addLocal();
    const pPtr = a.addLocal();
    const pLen = a.addLocal();
    const k = a.addLocal();
    const segStart = a.addLocal();
    const segLen = a.addLocal();
    const pCount = a.addLocal();
    const svcRec = a.addLocal();

    // Header + INPUT_SHA256 + STATS
    emitStatic(a, "hdr_1");
    a.i32(INPUT_SHA_HEX).i32(64).call(FN.out_bytes);
    emitStatic(a, "hdr_2");
    a.gget(G_FILE_CNT).call(FN.out_u32);
    emitStatic(a, "hdr_svc");
    a.gget(G_SVC_CNT).call(FN.out_u32);
    emitStatic(a, "hdr_enum");
    a.gget(G_ENUM_CNT).call(FN.out_u32);
    emitStatic(a, "hdr_type");
    a.gget(G_TYPE_CNT).call(FN.out_u32);
    emitStatic(a, "hdr_fld");
    a.gget(G_FLD_CNT).call(FN.out_u32);
    emitStatic(a, "hdr_rte");
    a.gget(G_RTE_CNT).call(FN.out_u32);
    emitStatic(a, "hdr_end");

    // SERVICES (sorted by SORT_SVC_IDX)
    a.i32(0).set(i);
    a.block()
      .loop()
      .get(i)
      .gget(G_SVC_CNT)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(SORT_SVC_IDX)
      .get(i)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .set(idx)
      .i32(SVC_BASE)
      .get(idx)
      .i32(SVC_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(rec);
    emitStatic(a, "lit_indent2");
    a.get(rec).load32(SVC_NAME_PTR).get(rec).load32(SVC_NAME_LEN).call(FN.out_bytes);
    emitStatic(a, "svc_mid1");
    a.get(rec).load32(SVC_VERSION).call(FN.out_u32);
    emitStatic(a, "svc_mid2");
    a.get(rec).load32(SVC_PREFIX_PTR).get(rec).load32(SVC_PREFIX_LEN).call(FN.out_bytes);
    emitStatic(a, "svc_mid3");
    a.get(rec).load32(SVC_SRC_PTR).get(rec).load32(SVC_SRC_LEN).call(FN.out_bytes);
    emitStatic(a, "svc_mid4");
    a.get(rec).load32(SVC_DIGEST_PTR).i32(64).call(FN.out_bytes);
    emitStatic(a, "svc_end");
    a.get(i).i32(1).op(OP.I32_ADD).set(i).br(0).end().end();

    // ENUMS (walk SORT_SYM_IDX where kind == 1)
    emitStatic(a, "enums_hdr");
    a.i32(0).set(i);
    a.block()
      .loop()
      .get(i)
      .gget(G_SYM_CNT)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(SORT_SYM_IDX)
      .get(i)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .set(idx)
      .i32(SYM_BASE)
      .get(idx)
      .i32(SYM_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(rec)
      .get(rec)
      .load32(SYM_KIND)
      .i32(1)
      .op(OP.I32_EQ)
      .if_();
    emitStatic(a, "lit_indent2");
    a.get(rec).load32(SYM_QNAME_PTR).get(rec).load32(SYM_QNAME_LEN).call(FN.out_bytes);
    emitStatic(a, "enum_mid");
    a.get(rec).load32(SYM_CHILD_START).set(childStart);
    a.get(rec).load32(SYM_CHILD_COUNT).set(childCnt);
    // Sort variant indices in SORT_CHILD_IDX
    a.i32(0).set(j);
    a.block().loop().get(j).get(childCnt).op(OP.I32_GE_U).brIf(1)
      .i32(SORT_CHILD_IDX).get(j).i32(2).op(OP.I32_SHL).op(OP.I32_ADD)
      .get(childStart).get(j).op(OP.I32_ADD).store32(0)
      .get(j).i32(1).op(OP.I32_ADD).set(j).br(0).end().end();
    a.i32(SORT_CHILD_IDX).get(childCnt).i32(CMP_VAR).call(FN.heapsort);
    a.i32(0).set(j);
    a.block()
      .loop()
      .get(j)
      .get(childCnt)
      .op(OP.I32_GE_U)
      .brIf(1)
      .get(j)
      .if_();
    emitStatic(a, "lit_comma_sp");
    a.end()
      .i32(34)
      .call(FN.out_byte)
      .i32(VAR_BASE)
      .i32(SORT_CHILD_IDX)
      .get(j)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .i32(VAR_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .tee(childRec)
      .load32(0)
      .get(childRec)
      .load32(4)
      .call(FN.out_bytes)
      .i32(34)
      .call(FN.out_byte)
      .get(j)
      .i32(1)
      .op(OP.I32_ADD)
      .set(j)
      .br(0)
      .end()
      .end();
    emitStatic(a, "enum_end");
    a.end().get(i).i32(1).op(OP.I32_ADD).set(i).br(0).end().end();

    // TYPES (walk SORT_SYM_IDX where kind == 2)
    emitStatic(a, "types_hdr");
    a.i32(0).set(i);
    a.block()
      .loop()
      .get(i)
      .gget(G_SYM_CNT)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(SORT_SYM_IDX)
      .get(i)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .set(idx)
      .i32(SYM_BASE)
      .get(idx)
      .i32(SYM_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(rec)
      .get(rec)
      .load32(SYM_KIND)
      .i32(2)
      .op(OP.I32_EQ)
      .if_();
    emitStatic(a, "lit_indent2");
    a.get(rec).load32(SYM_QNAME_PTR).get(rec).load32(SYM_QNAME_LEN).call(FN.out_bytes);
    emitStatic(a, "type_mid1");
    a.i32(SVC_BASE).get(rec).load32(SYM_SVC_IDX).i32(SVC_STRIDE).op(OP.I32_MUL).op(OP.I32_ADD).set(svcRec);
    a.get(svcRec).load32(SVC_NAME_PTR).get(svcRec).load32(SVC_NAME_LEN).call(FN.out_bytes);
    emitStatic(a, "type_mid2");
    a.get(rec).load32(SYM_NAME_PTR).get(rec).load32(SYM_NAME_LEN).call(FN.out_bytes);
    emitStatic(a, "type_mid3");
    // Sort fields by name in SORT_CHILD_IDX
    a.get(rec).load32(SYM_CHILD_START).set(childStart);
    a.get(rec).load32(SYM_CHILD_COUNT).set(childCnt);
    a.i32(0).set(j);
    a.block().loop().get(j).get(childCnt).op(OP.I32_GE_U).brIf(1)
      .i32(SORT_CHILD_IDX).get(j).i32(2).op(OP.I32_SHL).op(OP.I32_ADD)
      .get(childStart).get(j).op(OP.I32_ADD).store32(0)
      .get(j).i32(1).op(OP.I32_ADD).set(j).br(0).end().end();
    a.i32(SORT_CHILD_IDX).get(childCnt).i32(CMP_FLD).call(FN.heapsort);
    a.i32(0).set(j);
    a.block()
      .loop()
      .get(j)
      .get(childCnt)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(FLD_BASE)
      .i32(SORT_CHILD_IDX)
      .get(j)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .i32(FLD_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(childRec);
    emitStatic(a, "lit_indent6");
    a.get(childRec).load32(FLD_NAME_PTR).get(childRec).load32(FLD_NAME_LEN).call(FN.out_bytes);
    emitStatic(a, "fld_mid1");
    a.get(childRec).load32(FLD_QNAME_PTR).get(childRec).load32(FLD_QNAME_LEN).call(FN.out_bytes);
    emitStatic(a, "fld_mid2");
    a.get(childRec)
      .load32(FLD_KIND)
      .op(OP.I32_EQZ)
      .if_();
    emitStatic(a, "k_prim");
    a.else_()
      .get(childRec)
      .load32(FLD_KIND)
      .i32(1)
      .op(OP.I32_EQ)
      .if_();
    emitStatic(a, "k_enum");
    a.else_();
    emitStatic(a, "k_type");
    a.end().end();
    emitStatic(a, "fld_mid3");
    a.get(childRec).load32(FLD_REQUIRED).if_();
    emitStatic(a, "fld_true");
    a.else_();
    emitStatic(a, "fld_false");
    a.end();
    a.get(j).i32(1).op(OP.I32_ADD).set(j).br(0).end().end();
    emitStatic(a, "type_end");
    a.end().get(i).i32(1).op(OP.I32_ADD).set(i).br(0).end().end();

    // ROUTES (sorted by SORT_RTE_IDX: (full_path, method))
    emitStatic(a, "routes_hdr");
    a.i32(0).set(i);
    a.block()
      .loop()
      .get(i)
      .gget(G_RTE_CNT)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(SORT_RTE_IDX)
      .get(i)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .set(idx)
      .i32(RTE_BASE)
      .get(idx)
      .i32(RTE_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(rec);
    emitStatic(a, "rte_1");
    a.get(rec).load32(RTE_METHOD_PTR).get(rec).load32(RTE_METHOD_LEN).call(FN.out_bytes);
    emitStatic(a, "rte_2");
    a.get(rec).load32(RTE_FULL_PTR).tee(pPtr).get(rec).load32(RTE_FULL_LEN).tee(pLen).call(FN.out_bytes);
    emitStatic(a, "rte_3");
    a.get(rec).load32(RTE_NORM_PTR).get(rec).load32(RTE_NORM_LEN).call(FN.out_bytes);
    emitStatic(a, "rte_4");
    // Extract :param names from full_path in order
    a.i32(1).set(k).i32(0).set(pCount);
    a.block()
      .loop()
      .get(k)
      .get(pLen)
      .op(OP.I32_GE_U)
      .brIf(1)
      .get(k)
      .set(segStart)
      .block()
      .loop()
      .get(k)
      .get(pLen)
      .op(OP.I32_GE_U)
      .brIf(1)
      .get(pPtr)
      .get(k)
      .op(OP.I32_ADD)
      .load8u(0)
      .i32(47)
      .op(OP.I32_EQ)
      .brIf(1)
      .get(k)
      .i32(1)
      .op(OP.I32_ADD)
      .set(k)
      .br(0)
      .end()
      .end()
      .get(k)
      .get(segStart)
      .op(OP.I32_SUB)
      .set(segLen)
      .get(segLen)
      .i32(1)
      .op(OP.I32_GT_U)
      .if_()
      .get(pPtr)
      .get(segStart)
      .op(OP.I32_ADD)
      .load8u(0)
      .i32(58)
      .op(OP.I32_EQ)
      .if_()
      .get(pCount)
      .if_();
    emitStatic(a, "lit_comma_sp");
    a.end()
      .i32(34)
      .call(FN.out_byte)
      .get(pPtr)
      .get(segStart)
      .op(OP.I32_ADD)
      .i32(1)
      .op(OP.I32_ADD)
      .get(segLen)
      .i32(1)
      .op(OP.I32_SUB)
      .call(FN.out_bytes)
      .i32(34)
      .call(FN.out_byte)
      .get(pCount)
      .i32(1)
      .op(OP.I32_ADD)
      .set(pCount)
      .end()
      .end()
      .get(k)
      .i32(1)
      .op(OP.I32_ADD)
      .set(k)
      .br(0)
      .end()
      .end();
    emitStatic(a, "rte_5");
    a.i32(SVC_BASE).get(rec).load32(RTE_SVC_IDX).i32(SVC_STRIDE).op(OP.I32_MUL).op(OP.I32_ADD).set(svcRec);
    a.get(svcRec).load32(SVC_NAME_PTR).get(svcRec).load32(SVC_NAME_LEN).call(FN.out_bytes);
    emitStatic(a, "rte_6");
    a.get(rec).load32(RTE_HANDLER_PTR).get(rec).load32(RTE_HANDLER_LEN).call(FN.out_bytes);
    emitStatic(a, "rte_7");
    a.get(rec).load32(RTE_REQ_LEN).op(OP.I32_EQZ).if_();
    emitStatic(a, "lit_null");
    a.else_()
      .i32(34)
      .call(FN.out_byte)
      .get(rec)
      .load32(RTE_REQ_PTR)
      .get(rec)
      .load32(RTE_REQ_LEN)
      .call(FN.out_bytes)
      .i32(34)
      .call(FN.out_byte)
      .end();
    emitStatic(a, "rte_8");
    a.get(rec).load32(RTE_RESP_LEN).op(OP.I32_EQZ).if_();
    emitStatic(a, "lit_null");
    a.else_()
      .i32(34)
      .call(FN.out_byte)
      .get(rec)
      .load32(RTE_RESP_PTR)
      .get(rec)
      .load32(RTE_RESP_LEN)
      .call(FN.out_bytes)
      .i32(34)
      .call(FN.out_byte)
      .end();
    emitStatic(a, "rte_9");
    a.get(rec).load32(RTE_AUTH_PTR).get(rec).load32(RTE_AUTH_LEN).call(FN.out_bytes);
    emitStatic(a, "rte_10");
    a.get(rec).load32(RTE_RATE).call(FN.out_u32);
    emitStatic(a, "rte_end");
    a.get(i).i32(1).op(OP.I32_ADD).set(i).br(0).end().end();

    emitStatic(a, "routes_end");
    emitStatic(a, "footer");
  });

  // -------------------------------------------------------------------------
  // Main Entrypoint: anneal_generate(input_len) -> output_len or negative error
  // -------------------------------------------------------------------------
  defineFn("anneal_generate", [VALTYPE.I32], [VALTYPE.I32], (a) => {
    const inLen = 0;
    const pos = a.addLocal();
    const entryCnt = a.addLocal();
    const i = a.addLocal();
    const j = a.addLocal();
    const pathPtr = a.addLocal();
    const pathLen = a.addLocal();
    const contentPtr = a.addLocal();
    const contentLen = a.addLocal();
    const rc = a.addLocal();
    const rec = a.addLocal();
    const childStart = a.addLocal();
    const childCnt = a.addLocal();
    const svcIdx = a.addLocal();
    const dPtr = a.addLocal();
    const rPtr = a.addLocal();
    const rLen = a.addLocal();

    // Reset state
    a.i32(OUTPUT_PTR).gset(G_OUT_POS);
    a.i32(0).gset(G_OUT_OVF);
    a.i32(ARENA_BASE).gset(G_ARENA_POS);
    a.i32(0).gset(G_FILE_CNT);
    a.i32(0).gset(G_SVC_CNT);
    a.i32(0).gset(G_SYM_CNT);
    a.i32(0).gset(G_ENUM_CNT);
    a.i32(0).gset(G_TYPE_CNT);
    a.i32(0).gset(G_VAR_CNT);
    a.i32(0).gset(G_FLD_CNT);
    a.i32(0).gset(G_RTE_CNT);

    // 1. Validate frame header
    a.get(inLen).i32(20).op(OP.I32_LT_U).if_().i32(ERR_BAD_MAGIC).ret().end();
    a.i32(INPUT_PTR).i32(16).i32(S.magic.ptr).i32(16).call(FN.eq_bytes).op(OP.I32_EQZ).if_().i32(ERR_BAD_MAGIC).ret().end();

    // 2. Compute FIPS 180-4 SHA-256 over full canonical input frame
    a.i32(INPUT_PTR).get(inLen).i32(INPUT_SHA_HEX).call(FN.sha256_hex);

    // 3. Parse all entries
    a.i32(INPUT_PTR + 16).load32(0).set(entryCnt);
    a.get(entryCnt).gset(G_FILE_CNT);
    a.i32(20).set(pos).i32(0).set(i);
    a.block()
      .loop()
      .get(i)
      .get(entryCnt)
      .op(OP.I32_GE_U)
      .brIf(1)
      .get(pos)
      .i32(4)
      .op(OP.I32_ADD)
      .get(inLen)
      .op(OP.I32_GT_U)
      .if_()
      .i32(ERR_BAD_FRAME)
      .ret()
      .end()
      .i32(INPUT_PTR)
      .get(pos)
      .op(OP.I32_ADD)
      .load32(0)
      .set(pathLen)
      .get(pos)
      .i32(4)
      .op(OP.I32_ADD)
      .set(pos)
      .get(pos)
      .get(pathLen)
      .op(OP.I32_ADD)
      .i32(4)
      .op(OP.I32_ADD)
      .get(inLen)
      .op(OP.I32_GT_U)
      .if_()
      .i32(ERR_BAD_FRAME)
      .ret()
      .end()
      .i32(INPUT_PTR)
      .get(pos)
      .op(OP.I32_ADD)
      .set(pathPtr)
      .get(pos)
      .get(pathLen)
      .op(OP.I32_ADD)
      .set(pos)
      .i32(INPUT_PTR)
      .get(pos)
      .op(OP.I32_ADD)
      .load32(0)
      .set(contentLen)
      .get(pos)
      .i32(4)
      .op(OP.I32_ADD)
      .set(pos)
      .get(pos)
      .get(contentLen)
      .op(OP.I32_ADD)
      .get(inLen)
      .op(OP.I32_GT_U)
      .if_()
      .i32(ERR_BAD_FRAME)
      .ret()
      .end()
      .i32(INPUT_PTR)
      .get(pos)
      .op(OP.I32_ADD)
      .set(contentPtr)
      .get(pos)
      .get(contentLen)
      .op(OP.I32_ADD)
      .set(pos)
      .get(pathPtr)
      .get(pathLen)
      .get(contentPtr)
      .get(contentLen)
      .call(FN.parse_file)
      .tee(rc)
      .i32(0)
      .op(OP.I32_LT_S)
      .if_()
      .get(rc)
      .ret()
      .end()
      .get(i)
      .i32(1)
      .op(OP.I32_ADD)
      .set(i)
      .br(0)
      .end()
      .end();
    // No trailing bytes allowed
    a.get(pos).get(inLen).op(OP.I32_NE).if_().i32(ERR_BAD_FRAME).ret().end();

    // 4. Compute per-service SHA-256 digests and sort services; reject duplicate service names
    a.i32(0).set(i);
    a.block()
      .loop()
      .get(i)
      .gget(G_SVC_CNT)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(SORT_SVC_IDX)
      .get(i)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .get(i)
      .store32(0)
      .i32(64)
      .call(FN.arena_alloc)
      .tee(dPtr)
      .i32(0)
      .op(OP.I32_LT_S)
      .if_()
      .i32(ERR_CAPACITY)
      .ret()
      .end()
      .i32(SVC_BASE)
      .get(i)
      .i32(SVC_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(rec)
      .get(rec)
      .load32(SVC_BLK_PTR)
      .get(rec)
      .load32(SVC_BLK_LEN)
      .get(dPtr)
      .call(FN.sha256_hex)
      .get(rec)
      .get(dPtr)
      .store32(SVC_DIGEST_PTR)
      .get(i)
      .i32(1)
      .op(OP.I32_ADD)
      .set(i)
      .br(0)
      .end()
      .end();
    a.i32(SORT_SVC_IDX).gget(G_SVC_CNT).i32(CMP_SVC).call(FN.heapsort);
    a.i32(1).set(i);
    a.block()
      .loop()
      .get(i)
      .gget(G_SVC_CNT)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(CMP_SVC)
      .i32(SORT_SVC_IDX)
      .get(i)
      .i32(1)
      .op(OP.I32_SUB)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .i32(SORT_SVC_IDX)
      .get(i)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .call(FN.cmp_entries)
      .op(OP.I32_EQZ)
      .if_()
      .i32(ERR_DUPLICATE)
      .ret()
      .end()
      .get(i)
      .i32(1)
      .op(OP.I32_ADD)
      .set(i)
      .br(0)
      .end()
      .end();

    // 5. Sort symbols (enums + types) by qualified name; reject duplicates
    a.i32(0).set(i);
    a.block().loop().get(i).gget(G_SYM_CNT).op(OP.I32_GE_U).brIf(1)
      .i32(SORT_SYM_IDX).get(i).i32(2).op(OP.I32_SHL).op(OP.I32_ADD).get(i).store32(0)
      .get(i).i32(1).op(OP.I32_ADD).set(i).br(0).end().end();
    a.i32(SORT_SYM_IDX).gget(G_SYM_CNT).i32(CMP_SYM).call(FN.heapsort);
    a.i32(1).set(i);
    a.block()
      .loop()
      .get(i)
      .gget(G_SYM_CNT)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(CMP_SYM)
      .i32(SORT_SYM_IDX)
      .get(i)
      .i32(1)
      .op(OP.I32_SUB)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .i32(SORT_SYM_IDX)
      .get(i)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .call(FN.cmp_entries)
      .op(OP.I32_EQZ)
      .if_()
      .i32(ERR_DUPLICATE)
      .ret()
      .end()
      .get(i)
      .i32(1)
      .op(OP.I32_ADD)
      .set(i)
      .br(0)
      .end()
      .end();

    // 6. Check duplicate enum variants, duplicate fields per type, and resolve all field types
    a.i32(0).set(i);
    a.block()
      .loop()
      .get(i)
      .gget(G_SYM_CNT)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(SYM_BASE)
      .get(i)
      .i32(SYM_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(rec)
      .get(rec)
      .load32(SYM_CHILD_START)
      .set(childStart)
      .get(rec)
      .load32(SYM_CHILD_COUNT)
      .set(childCnt)
      .get(rec)
      .load32(SYM_SVC_IDX)
      .set(svcIdx)
      .get(childCnt)
      .i32(512)
      .op(OP.I32_GT_U)
      .if_()
      .i32(ERR_CAPACITY)
      .ret()
      .end()
      // Fill SORT_CHILD_IDX
      .i32(0)
      .set(j)
      .block()
      .loop()
      .get(j)
      .get(childCnt)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(SORT_CHILD_IDX)
      .get(j)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .get(childStart)
      .get(j)
      .op(OP.I32_ADD)
      .store32(0)
      .get(j)
      .i32(1)
      .op(OP.I32_ADD)
      .set(j)
      .br(0)
      .end()
      .end()
      .get(rec)
      .load32(SYM_KIND)
      .i32(1)
      .op(OP.I32_EQ)
      .if_()
      // Enum: sort variants & reject duplicates
      .i32(SORT_CHILD_IDX)
      .get(childCnt)
      .i32(CMP_VAR)
      .call(FN.heapsort)
      .i32(1)
      .set(j)
      .block()
      .loop()
      .get(j)
      .get(childCnt)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(CMP_VAR)
      .i32(SORT_CHILD_IDX)
      .get(j)
      .i32(1)
      .op(OP.I32_SUB)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .i32(SORT_CHILD_IDX)
      .get(j)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .call(FN.cmp_entries)
      .op(OP.I32_EQZ)
      .if_()
      .i32(ERR_DUPLICATE)
      .ret()
      .end()
      .get(j)
      .i32(1)
      .op(OP.I32_ADD)
      .set(j)
      .br(0)
      .end()
      .end()
      .else_()
      // Type: sort fields, reject duplicate field names, resolve field types
      .i32(SORT_CHILD_IDX)
      .get(childCnt)
      .i32(CMP_FLD)
      .call(FN.heapsort)
      .i32(1)
      .set(j)
      .block()
      .loop()
      .get(j)
      .get(childCnt)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(CMP_FLD)
      .i32(SORT_CHILD_IDX)
      .get(j)
      .i32(1)
      .op(OP.I32_SUB)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .i32(SORT_CHILD_IDX)
      .get(j)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .call(FN.cmp_entries)
      .op(OP.I32_EQZ)
      .if_()
      .i32(ERR_DUPLICATE)
      .ret()
      .end()
      .get(j)
      .i32(1)
      .op(OP.I32_ADD)
      .set(j)
      .br(0)
      .end()
      .end()
      // Resolve every field type
      .i32(0)
      .set(j)
      .block()
      .loop()
      .get(j)
      .get(childCnt)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(FLD_BASE)
      .get(childStart)
      .get(j)
      .op(OP.I32_ADD)
      .i32(FLD_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(dPtr)
      .get(svcIdx)
      .get(dPtr)
      .load32(FLD_RAW_PTR)
      .get(dPtr)
      .load32(FLD_RAW_LEN)
      .i32(1)
      .call(FN.resolve_type_ref)
      .tee(rc)
      .i32(0)
      .op(OP.I32_LT_S)
      .if_()
      .get(rc)
      .ret()
      .end()
      .get(dPtr)
      .i32(SCRATCH_RES_ADDR)
      .load32(0)
      .store32(FLD_KIND)
      .get(dPtr)
      .i32(SCRATCH_RES_ADDR)
      .load32(4)
      .store32(FLD_QNAME_PTR)
      .get(dPtr)
      .i32(SCRATCH_RES_ADDR)
      .load32(8)
      .store32(FLD_QNAME_LEN)
      .get(j)
      .i32(1)
      .op(OP.I32_ADD)
      .set(j)
      .br(0)
      .end()
      .end()
      .end()
      .get(i)
      .i32(1)
      .op(OP.I32_ADD)
      .set(i)
      .br(0)
      .end()
      .end();

    // 7. Resolve route request/response types, detect duplicate handlers & structural route collisions, sort routes
    a.i32(0).set(i);
    a.block()
      .loop()
      .get(i)
      .gget(G_RTE_CNT)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(SORT_RTE_IDX)
      .get(i)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .get(i)
      .store32(0)
      .i32(SORT_RTE_NORM)
      .get(i)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .get(i)
      .store32(0)
      .i32(RTE_BASE)
      .get(i)
      .i32(RTE_STRIDE)
      .op(OP.I32_MUL)
      .op(OP.I32_ADD)
      .set(rec)
      .get(rec)
      .load32(RTE_SVC_IDX)
      .set(svcIdx)
      // Request type: "none" => len 0, else resolve (allowPrim=0)
      .get(rec)
      .load32(RTE_REQ_PTR)
      .set(rPtr)
      .get(rec)
      .load32(RTE_REQ_LEN)
      .set(rLen);
    eqStatic(a, rPtr, rLen, "kw_none");
    a.if_()
      .get(rec)
      .i32(0)
      .store32(RTE_REQ_LEN)
      .else_()
      .get(svcIdx)
      .get(rPtr)
      .get(rLen)
      .i32(0)
      .call(FN.resolve_type_ref)
      .tee(rc)
      .i32(0)
      .op(OP.I32_LT_S)
      .if_()
      .get(rc)
      .ret()
      .end()
      .get(rec)
      .i32(SCRATCH_RES_ADDR)
      .load32(4)
      .store32(RTE_REQ_PTR)
      .get(rec)
      .i32(SCRATCH_RES_ADDR)
      .load32(8)
      .store32(RTE_REQ_LEN)
      .end();
    // Response type: "none" => len 0, else resolve (allowPrim=0)
    a.get(rec).load32(RTE_RESP_PTR).set(rPtr).get(rec).load32(RTE_RESP_LEN).set(rLen);
    eqStatic(a, rPtr, rLen, "kw_none");
    a.if_()
      .get(rec)
      .i32(0)
      .store32(RTE_RESP_LEN)
      .else_()
      .get(svcIdx)
      .get(rPtr)
      .get(rLen)
      .i32(0)
      .call(FN.resolve_type_ref)
      .tee(rc)
      .i32(0)
      .op(OP.I32_LT_S)
      .if_()
      .get(rc)
      .ret()
      .end()
      .get(rec)
      .i32(SCRATCH_RES_ADDR)
      .load32(4)
      .store32(RTE_RESP_PTR)
      .get(rec)
      .i32(SCRATCH_RES_ADDR)
      .load32(8)
      .store32(RTE_RESP_LEN)
      .end();
    a.get(i).i32(1).op(OP.I32_ADD).set(i).br(0).end().end();

    // Check duplicate (svc_idx, handler) using SORT_RTE_NORM temporarily
    a.i32(SORT_RTE_NORM).gget(G_RTE_CNT).i32(CMP_RTE_HANDLER).call(FN.heapsort);
    a.i32(1).set(i);
    a.block()
      .loop()
      .get(i)
      .gget(G_RTE_CNT)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(CMP_RTE_HANDLER)
      .i32(SORT_RTE_NORM)
      .get(i)
      .i32(1)
      .op(OP.I32_SUB)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .i32(SORT_RTE_NORM)
      .get(i)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .call(FN.cmp_entries)
      .op(OP.I32_EQZ)
      .if_()
      .i32(ERR_DUPLICATE)
      .ret()
      .end()
      .get(i)
      .i32(1)
      .op(OP.I32_ADD)
      .set(i)
      .br(0)
      .end()
      .end();

    // Check structural route collision (norm_path, method) using SORT_RTE_NORM
    a.i32(SORT_RTE_NORM).gget(G_RTE_CNT).i32(CMP_RTE_NORM).call(FN.heapsort);
    a.i32(1).set(i);
    a.block()
      .loop()
      .get(i)
      .gget(G_RTE_CNT)
      .op(OP.I32_GE_U)
      .brIf(1)
      .i32(CMP_RTE_NORM)
      .i32(SORT_RTE_NORM)
      .get(i)
      .i32(1)
      .op(OP.I32_SUB)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .i32(SORT_RTE_NORM)
      .get(i)
      .i32(2)
      .op(OP.I32_SHL)
      .op(OP.I32_ADD)
      .load32(0)
      .call(FN.cmp_entries)
      .op(OP.I32_EQZ)
      .if_()
      .i32(ERR_ROUTE_COLLISION)
      .ret()
      .end()
      .get(i)
      .i32(1)
      .op(OP.I32_ADD)
      .set(i)
      .br(0)
      .end()
      .end();

    // Sort routes canonically by (full_path, method)
    a.i32(SORT_RTE_IDX).gget(G_RTE_CNT).i32(CMP_RTE_FULL).call(FN.heapsort);

    // 8. Emit deterministic ES module
    a.call(FN.emit_output);
    a.gget(G_OUT_OVF).if_().i32(ERR_CAPACITY).ret().end();
    a.gget(G_OUT_POS).i32(OUTPUT_PTR).op(OP.I32_SUB);
  });

  // Register all functions in exact declared order
  for (const name of fnNames) {
    const def = bodies.get(name);
    if (!def) throw new Error(`Missing function definition: ${name}`);
    const idx = mod.addFunction(def.typeIdx, def.locals, def.body);
    if (idx !== FN[name]) {
      throw new Error(`Function index mismatch for ${name}: got ${idx}, expected ${FN[name]}`);
    }
  }

  // Export ABI surface
  mod.addExport("memory", EXPORT_KIND.MEMORY, 0);
  mod.addExport("anneal_abi_version", EXPORT_KIND.FUNC, FN.anneal_abi_version);
  mod.addExport("anneal_input_ptr", EXPORT_KIND.FUNC, FN.anneal_input_ptr);
  mod.addExport("anneal_input_cap", EXPORT_KIND.FUNC, FN.anneal_input_cap);
  mod.addExport("anneal_output_ptr", EXPORT_KIND.FUNC, FN.anneal_output_ptr);
  mod.addExport("anneal_generate", EXPORT_KIND.FUNC, FN.anneal_generate);

  return mod.toBytes();
}

const thisFile = fileURLToPath(import.meta.url);
if (process.argv[1] && path.resolve(process.argv[1]) === path.resolve(thisFile)) {
  const repoRoot = path.resolve(path.dirname(thisFile), "../..");
  const defaultOut = path.join(repoRoot, "examples/wasm-generator/generators/api_contract_codegen.wasm");
  const checkOnly = process.argv.includes("--check");
  const outIdx = process.argv.indexOf("--out");
  const outPath = outIdx >= 0 && process.argv[outIdx + 1] ? path.resolve(process.argv[outIdx + 1]) : defaultOut;

  const wasmBytes = buildApiGeneratorWasm();
  if (!WebAssembly.validate(wasmBytes)) {
    process.stderr.write("ERROR: built api_contract_codegen.wasm failed WebAssembly.validate\n");
    process.exit(1);
  }

  const builtSha = sha256Hex(wasmBytes);
  if (checkOnly) {
    if (!fs.existsSync(outPath)) {
      process.stderr.write(`ERROR: checked-in Wasm missing: ${outPath}\n`);
      process.exit(1);
    }
    const existing = fs.readFileSync(outPath);
    const existingSha = sha256Hex(existing);
    if (existingSha !== builtSha) {
      process.stderr.write(
        `ERROR: ${outPath} mismatch!\n  existing: ${existingSha}\n  rebuilt:  ${builtSha}\n`,
      );
      process.exit(1);
    }
    process.stdout.write(`OK ${outPath} (${wasmBytes.length} bytes, sha256=${builtSha})\n`);
  } else {
    fs.mkdirSync(path.dirname(outPath), { recursive: true });
    fs.writeFileSync(outPath, wasmBytes);
    process.stdout.write(`Wrote ${outPath} (${wasmBytes.length} bytes, sha256=${builtSha})\n`);
  }
}
