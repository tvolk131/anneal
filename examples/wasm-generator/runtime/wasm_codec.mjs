/**
 * Zero-dependency WebAssembly 1.0 binary codec & deterministic module builder.
 *
 * Used by:
 * - `validator.mjs` for strict, fail-closed binary decoding and fuel/call-depth rewriting.
 * - `build_schema_generator.mjs` for reproducibly emitting the pure-Wasm schema generator.
 * - `test_wasm_research.mjs` for synthesizing adversarial negative-test Wasm modules.
 */

export const WASM_MAGIC = [0x00, 0x61, 0x73, 0x6d];
export const WASM_VERSION = [0x01, 0x00, 0x00, 0x00];

export const SECTION_ID = Object.freeze({
  CUSTOM: 0,
  TYPE: 1,
  IMPORT: 2,
  FUNCTION: 3,
  TABLE: 4,
  MEMORY: 5,
  GLOBAL: 6,
  EXPORT: 7,
  START: 8,
  ELEMENT: 9,
  CODE: 10,
  DATA: 11,
  DATA_COUNT: 12,
});

export const VALTYPE = Object.freeze({
  I32: 0x7f,
  I64: 0x7e,
  F32: 0x7d,
  F64: 0x7c,
  V128: 0x7b,
  FUNCREF: 0x70,
  EXTERNREF: 0x6f,
});

export const BLOCKTYPE = Object.freeze({
  EMPTY: 0x40,
  I32: 0x7f,
  I64: 0x7e,
});

export const EXPORT_KIND = Object.freeze({
  FUNC: 0x00,
  TABLE: 0x01,
  MEMORY: 0x02,
  GLOBAL: 0x03,
});

export const IMPORT_KIND = Object.freeze({
  FUNC: 0x00,
  TABLE: 0x01,
  MEMORY: 0x02,
  GLOBAL: 0x03,
});

export const OP = Object.freeze({
  // Control
  UNREACHABLE: 0x00,
  NOP: 0x01,
  BLOCK: 0x02,
  LOOP: 0x03,
  IF: 0x04,
  ELSE: 0x05,
  END: 0x0b,
  BR: 0x0c,
  BR_IF: 0x0d,
  BR_TABLE: 0x0e,
  RETURN: 0x0f,
  CALL: 0x10,
  CALL_INDIRECT: 0x11,
  // Tail-call & exception & ref opcodes (for negative tests only — rejected by strict validator)
  TRY: 0x06,
  THROW: 0x08,
  RETURN_CALL: 0x12,
  RETURN_CALL_INDIRECT: 0x13,
  REF_NULL: 0xd0,
  // Parametric
  DROP: 0x1a,
  SELECT: 0x1b,
  // Variable
  LOCAL_GET: 0x20,
  LOCAL_SET: 0x21,
  LOCAL_TEE: 0x22,
  GLOBAL_GET: 0x23,
  GLOBAL_SET: 0x24,
  // Memory (integer)
  I32_LOAD: 0x28,
  I64_LOAD: 0x29,
  F32_LOAD: 0x2a,
  F64_LOAD: 0x2b,
  I32_LOAD8_S: 0x2c,
  I32_LOAD8_U: 0x2d,
  I32_LOAD16_S: 0x2e,
  I32_LOAD16_U: 0x2f,
  I64_LOAD8_S: 0x30,
  I64_LOAD8_U: 0x31,
  I64_LOAD16_S: 0x32,
  I64_LOAD16_U: 0x33,
  I64_LOAD32_S: 0x34,
  I64_LOAD32_U: 0x35,
  I32_STORE: 0x36,
  I64_STORE: 0x37,
  F32_STORE: 0x38,
  F64_STORE: 0x39,
  I32_STORE8: 0x3a,
  I32_STORE16: 0x3b,
  I64_STORE8: 0x3c,
  I64_STORE16: 0x3d,
  I64_STORE32: 0x3e,
  MEMORY_SIZE: 0x3f,
  MEMORY_GROW: 0x40,
  // Constants
  I32_CONST: 0x41,
  I64_CONST: 0x42,
  F32_CONST: 0x43,
  F64_CONST: 0x44,
  // i32 comparisons
  I32_EQZ: 0x45,
  I32_EQ: 0x46,
  I32_NE: 0x47,
  I32_LT_S: 0x48,
  I32_LT_U: 0x49,
  I32_GT_S: 0x4a,
  I32_GT_U: 0x4b,
  I32_LE_S: 0x4c,
  I32_LE_U: 0x4d,
  I32_GE_S: 0x4e,
  I32_GE_U: 0x4f,
  // i64 comparisons
  I64_EQZ: 0x50,
  I64_EQ: 0x51,
  I64_NE: 0x52,
  I64_LT_S: 0x53,
  I64_LT_U: 0x54,
  I64_GT_S: 0x55,
  I64_GT_U: 0x56,
  I64_LE_S: 0x57,
  I64_LE_U: 0x58,
  I64_GE_S: 0x59,
  I64_GE_U: 0x5a,
  // i32 numeric
  I32_CLZ: 0x67,
  I32_CTZ: 0x68,
  I32_POPCNT: 0x69,
  I32_ADD: 0x6a,
  I32_SUB: 0x6b,
  I32_MUL: 0x6c,
  I32_DIV_S: 0x6d,
  I32_DIV_U: 0x6e,
  I32_REM_S: 0x6f,
  I32_REM_U: 0x70,
  I32_AND: 0x71,
  I32_OR: 0x72,
  I32_XOR: 0x73,
  I32_SHL: 0x74,
  I32_SHR_S: 0x75,
  I32_SHR_U: 0x76,
  I32_ROTL: 0x77,
  I32_ROTR: 0x78,
  // i64 numeric
  I64_CLZ: 0x79,
  I64_CTZ: 0x7a,
  I64_POPCNT: 0x7b,
  I64_ADD: 0x7c,
  I64_SUB: 0x7d,
  I64_MUL: 0x7e,
  I64_DIV_S: 0x7f,
  I64_DIV_U: 0x80,
  I64_REM_S: 0x81,
  I64_REM_U: 0x82,
  I64_AND: 0x83,
  I64_OR: 0x84,
  I64_XOR: 0x85,
  I64_SHL: 0x86,
  I64_SHR_S: 0x87,
  I64_SHR_U: 0x88,
  I64_ROTL: 0x89,
  I64_ROTR: 0x8a,
  // Float (for negative tests only — rejected by strict validator)
  F32_DIV: 0x95,
  F64_SUB: 0xa1,
  // Conversions
  I32_WRAP_I64: 0xa7,
  I64_EXTEND_I32_S: 0xac,
  I64_EXTEND_I32_U: 0xad,
  I32_REINTERPRET_F32: 0xbc,
  I64_REINTERPRET_F64: 0xbd,
  // Prefixes
  PREFIX_FC: 0xfc,
  PREFIX_FD: 0xfd,
  PREFIX_FE: 0xfe,
});

const textEncoder = new TextEncoder();
const textDecoder = new TextDecoder("utf-8", { fatal: true });

export function encodeU32(value) {
  if (!Number.isInteger(value) || value < 0 || value > 0xffffffff) {
    throw new RangeError(`encodeU32 out of range: ${value}`);
  }
  const out = [];
  let v = value >>> 0;
  do {
    let byte = v & 0x7f;
    v >>>= 7;
    if (v !== 0) byte |= 0x80;
    out.push(byte);
  } while (v !== 0);
  return out;
}

export function encodeS32(value) {
  if (!Number.isInteger(value) || value < -0x80000000 || value > 0x7fffffff) {
    throw new RangeError(`encodeS32 out of range: ${value}`);
  }
  const out = [];
  let v = value | 0;
  while (true) {
    let byte = v & 0x7f;
    v >>= 7;
    const done =
      (v === 0 && (byte & 0x40) === 0) || (v === -1 && (byte & 0x40) !== 0);
    if (!done) byte |= 0x80;
    out.push(byte);
    if (done) break;
  }
  return out;
}

export function encodeS64(value) {
  const big = typeof value === "bigint" ? value : BigInt(value);
  const min = -(1n << 63n);
  const max = (1n << 63n) - 1n;
  if (big < min || big > max) {
    throw new RangeError(`encodeS64 out of range: ${value}`);
  }
  const out = [];
  let v = big;
  while (true) {
    let byte = Number(v & 0x7fn);
    v >>= 7n;
    const done =
      (v === 0n && (byte & 0x40) === 0) || (v === -1n && (byte & 0x40) !== 0);
    if (!done) byte |= 0x80;
    out.push(byte);
    if (done) break;
  }
  return out;
}

export function encodeF32(value) {
  const buf = new ArrayBuffer(4);
  new DataView(buf).setFloat32(0, value, true);
  return Array.from(new Uint8Array(buf));
}

export function encodeF64(value) {
  const buf = new ArrayBuffer(8);
  new DataView(buf).setFloat64(0, value, true);
  return Array.from(new Uint8Array(buf));
}

export function decodeU32(bytes, offset, end = bytes.length) {
  let result = 0;
  let shift = 0;
  let pos = offset;
  for (let i = 0; i < 5; i++) {
    if (pos >= end) {
      throw new Error(`Unexpected EOF decoding u32 LEB128 at offset ${pos}`);
    }
    const byte = bytes[pos++];
    if (i === 4 && (byte & 0xf0) !== 0) {
      throw new Error(`Invalid u32 LEB128 overflow at offset ${offset}`);
    }
    result |= (byte & 0x7f) << shift;
    if ((byte & 0x80) === 0) {
      return { value: result >>> 0, next: pos };
    }
    shift += 7;
  }
  throw new Error(`Unterminated u32 LEB128 at offset ${offset}`);
}

export function decodeS32(bytes, offset, end = bytes.length) {
  let result = 0;
  let shift = 0;
  let pos = offset;
  let byte = 0;
  for (let i = 0; i < 5; i++) {
    if (pos >= end) {
      throw new Error(`Unexpected EOF decoding s32 LEB128 at offset ${pos}`);
    }
    byte = bytes[pos++];
    if (i === 4) {
      const upper = byte & 0xf8;
      const signBit = byte & 0x08;
      if ((signBit === 0 && upper !== 0) || (signBit !== 0 && upper !== 0x78)) {
        throw new Error(`Invalid s32 LEB128 sign bits at offset ${offset}`);
      }
    }
    result |= (byte & 0x7f) << shift;
    shift += 7;
    if ((byte & 0x80) === 0) {
      if (shift < 32 && (byte & 0x40) !== 0) {
        result |= ~0 << shift;
      }
      return { value: result | 0, next: pos };
    }
  }
  throw new Error(`Unterminated s32 LEB128 at offset ${offset}`);
}

export function decodeS64(bytes, offset, end = bytes.length) {
  let result = 0n;
  let shift = 0n;
  let pos = offset;
  let byte = 0;
  for (let i = 0; i < 10; i++) {
    if (pos >= end) {
      throw new Error(`Unexpected EOF decoding s64 LEB128 at offset ${pos}`);
    }
    byte = bytes[pos++];
    if (i === 9) {
      const signBit = byte & 0x01;
      const upper = byte & 0xfe;
      if ((signBit === 0 && upper !== 0) || (signBit !== 0 && upper !== 0x7e)) {
        throw new Error(`Invalid s64 LEB128 sign bits at offset ${offset}`);
      }
    }
    result |= BigInt(byte & 0x7f) << shift;
    shift += 7n;
    if ((byte & 0x80) === 0) {
      if (shift < 64n && (byte & 0x40) !== 0) {
        result |= -1n << shift;
      }
      return { value: result, next: pos };
    }
  }
  throw new Error(`Unterminated s64 LEB128 at offset ${offset}`);
}

export function decodeS33(bytes, offset, end = bytes.length) {
  let result = 0n;
  let shift = 0n;
  let pos = offset;
  let byte = 0;
  for (let i = 0; i < 5; i++) {
    if (pos >= end) {
      throw new Error(`Unexpected EOF decoding s33 LEB128 at offset ${pos}`);
    }
    byte = bytes[pos++];
    if (i === 4) {
      const signBit = byte & 0x10;
      const upper = byte & 0xe0;
      if ((signBit === 0 && upper !== 0) || (signBit !== 0 && upper !== 0x60)) {
        throw new Error(`Invalid s33 LEB128 sign bits at offset ${offset}`);
      }
    }
    result |= BigInt(byte & 0x7f) << shift;
    shift += 7n;
    if ((byte & 0x80) === 0) {
      if (shift < 33n && (byte & 0x40) !== 0) {
        result |= -1n << shift;
      }
      return { value: Number(result), next: pos };
    }
  }
  throw new Error(`Unterminated s33 LEB128 at offset ${offset}`);
}

export function encodeString(str) {
  const encoded = textEncoder.encode(str);
  return [...encodeU32(encoded.length), ...encoded];
}

export function decodeString(bytes, offset, end = bytes.length) {
  const { value: len, next } = decodeU32(bytes, offset, end);
  if (next + len > end) {
    throw new Error(`String length ${len} exceeds section bounds at ${offset}`);
  }
  const value = textDecoder.decode(bytes.subarray(next, next + len));
  return { value, next: next + len };
}

export function encodeSection(id, payload) {
  return [id, ...encodeU32(payload.length), ...payload];
}

export function concatBytes(chunks) {
  let total = 0;
  for (const c of chunks) total += c.length;
  const out = new Uint8Array(total);
  let pos = 0;
  for (const c of chunks) {
    out.set(c, pos);
    pos += c.length;
  }
  return out;
}

/**
 * Deterministic WebAssembly binary builder for pure modules and adversarial test fixtures.
 */
export class WasmModuleBuilder {
  constructor() {
    this.types = [];
    this.imports = [];
    this.funcs = [];
    this.tables = [];
    this.memories = [];
    this.globals = [];
    this.exports = [];
    this.startFunc = null;
    this.elements = [];
    this.dataSegments = [];
    this.customSections = [];
  }

  addType(params = [], results = []) {
    const idx = this.types.length;
    this.types.push({ params: [...params], results: [...results] });
    return idx;
  }

  addImport(mod, name, kind, descBytes) {
    this.imports.push({ mod, name, kind, descBytes: [...descBytes] });
    return this.imports.length - 1;
  }

  addMemory(minPages, maxPages = null, shared = false) {
    const idx = this.memories.length;
    this.memories.push({ minPages, maxPages, shared });
    return idx;
  }

  addTable(elemType, min, max = null) {
    const idx = this.tables.length;
    this.tables.push({ elemType, min, max });
    return idx;
  }

  addGlobal(valType, mutable, initExprBytes) {
    const idx = this.globals.length;
    this.globals.push({ valType, mutable: Boolean(mutable), initExprBytes: [...initExprBytes] });
    return idx;
  }

  addFunction(typeIdx, locals = [], bodyBytes = []) {
    const importedFuncCount = this.imports.filter((im) => im.kind === IMPORT_KIND.FUNC).length;
    const funcIdx = importedFuncCount + this.funcs.length;
    this.funcs.push({ typeIdx, locals: [...locals], bodyBytes: [...bodyBytes] });
    return funcIdx;
  }

  addExport(name, kind, index) {
    this.exports.push({ name, kind, index });
  }

  setStart(funcIdx) {
    this.startFunc = funcIdx;
  }

  addActiveElement(offset, funcIndices) {
    this.elements.push({ offset, funcIndices: [...funcIndices] });
  }

  addActiveData(offset, dataBytes, memIdx = 0) {
    this.dataSegments.push({ memIdx, offset, dataBytes: Uint8Array.from(dataBytes) });
  }

  addCustomSection(name, payloadBytes) {
    this.customSections.push({ name, payloadBytes: Uint8Array.from(payloadBytes) });
  }

  toBytes() {
    const chunks = [Uint8Array.from([...WASM_MAGIC, ...WASM_VERSION])];

    if (this.types.length > 0) {
      const payload = [...encodeU32(this.types.length)];
      for (const t of this.types) {
        payload.push(
          0x60,
          ...encodeU32(t.params.length),
          ...t.params,
          ...encodeU32(t.results.length),
          ...t.results,
        );
      }
      chunks.push(Uint8Array.from(encodeSection(SECTION_ID.TYPE, payload)));
    }

    if (this.imports.length > 0) {
      const payload = [...encodeU32(this.imports.length)];
      for (const im of this.imports) {
        payload.push(
          ...encodeString(im.mod),
          ...encodeString(im.name),
          im.kind,
          ...im.descBytes,
        );
      }
      chunks.push(Uint8Array.from(encodeSection(SECTION_ID.IMPORT, payload)));
    }

    if (this.funcs.length > 0) {
      const payload = [...encodeU32(this.funcs.length)];
      for (const f of this.funcs) {
        payload.push(...encodeU32(f.typeIdx));
      }
      chunks.push(Uint8Array.from(encodeSection(SECTION_ID.FUNCTION, payload)));
    }

    if (this.tables.length > 0) {
      const payload = [...encodeU32(this.tables.length)];
      for (const t of this.tables) {
        payload.push(t.elemType);
        if (t.max !== null) {
          payload.push(0x01, ...encodeU32(t.min), ...encodeU32(t.max));
        } else {
          payload.push(0x00, ...encodeU32(t.min));
        }
      }
      chunks.push(Uint8Array.from(encodeSection(SECTION_ID.TABLE, payload)));
    }

    if (this.memories.length > 0) {
      const payload = [...encodeU32(this.memories.length)];
      for (const m of this.memories) {
        let flags = 0x00;
        if (m.maxPages !== null) flags |= 0x01;
        if (m.shared) flags |= 0x02;
        payload.push(flags, ...encodeU32(m.minPages));
        if (m.maxPages !== null) {
          payload.push(...encodeU32(m.maxPages));
        }
      }
      chunks.push(Uint8Array.from(encodeSection(SECTION_ID.MEMORY, payload)));
    }

    if (this.globals.length > 0) {
      const payload = [...encodeU32(this.globals.length)];
      for (const g of this.globals) {
        payload.push(g.valType, g.mutable ? 0x01 : 0x00, ...g.initExprBytes, OP.END);
      }
      chunks.push(Uint8Array.from(encodeSection(SECTION_ID.GLOBAL, payload)));
    }

    if (this.exports.length > 0) {
      const payload = [...encodeU32(this.exports.length)];
      for (const ex of this.exports) {
        payload.push(...encodeString(ex.name), ex.kind, ...encodeU32(ex.index));
      }
      chunks.push(Uint8Array.from(encodeSection(SECTION_ID.EXPORT, payload)));
    }

    if (this.startFunc !== null) {
      const payload = [...encodeU32(this.startFunc)];
      chunks.push(Uint8Array.from(encodeSection(SECTION_ID.START, payload)));
    }

    if (this.elements.length > 0) {
      const payload = [...encodeU32(this.elements.length)];
      for (const seg of this.elements) {
        payload.push(
          0x00,
          OP.I32_CONST,
          ...encodeS32(seg.offset),
          OP.END,
          ...encodeU32(seg.funcIndices.length),
        );
        for (const fnIdx of seg.funcIndices) {
          payload.push(...encodeU32(fnIdx));
        }
      }
      chunks.push(Uint8Array.from(encodeSection(SECTION_ID.ELEMENT, payload)));
    }

    if (this.funcs.length > 0) {
      const payload = [...encodeU32(this.funcs.length)];
      for (const f of this.funcs) {
        // Compress consecutive identical local types into Wasm local decl groups.
        const groups = [];
        for (const lt of f.locals) {
          if (groups.length > 0 && groups[groups.length - 1].type === lt) {
            groups[groups.length - 1].count++;
          } else {
            groups.push({ count: 1, type: lt });
          }
        }
        const body = [...encodeU32(groups.length)];
        for (const g of groups) {
          body.push(...encodeU32(g.count), g.type);
        }
        body.push(...f.bodyBytes, OP.END);
        payload.push(...encodeU32(body.length), ...body);
      }
      chunks.push(Uint8Array.from(encodeSection(SECTION_ID.CODE, payload)));
    }

    if (this.dataSegments.length > 0) {
      const payload = [...encodeU32(this.dataSegments.length)];
      for (const seg of this.dataSegments) {
        if (seg.memIdx === 0) {
          payload.push(
            0x00,
            OP.I32_CONST,
            ...encodeS32(seg.offset),
            OP.END,
            ...encodeU32(seg.dataBytes.length),
            ...seg.dataBytes,
          );
        } else {
          payload.push(
            0x02,
            ...encodeU32(seg.memIdx),
            OP.I32_CONST,
            ...encodeS32(seg.offset),
            OP.END,
            ...encodeU32(seg.dataBytes.length),
            ...seg.dataBytes,
          );
        }
      }
      chunks.push(Uint8Array.from(encodeSection(SECTION_ID.DATA, payload)));
    }

    for (const c of this.customSections) {
      const payload = [...encodeString(c.name), ...c.payloadBytes];
      chunks.push(Uint8Array.from(encodeSection(SECTION_ID.CUSTOM, payload)));
    }

    return concatBytes(chunks);
  }
}
