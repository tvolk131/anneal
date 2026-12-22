#!/usr/bin/env node
/**
 * Downstream consumer verifying the ES module emitted by the restricted Wasm generator.
 */

import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

const [generatedPath, outPath] = process.argv.slice(2);
if (!generatedPath || !outPath) {
  process.stderr.write("Usage: verify_generated.mjs <generated_schema.mjs> <summary.json>\n");
  process.exit(2);
}

const mod = await import(pathToFileURL(path.resolve(generatedPath)).href);

assert.equal(mod.GENERATOR_ABI_VERSION, 1);
assert.match(mod.INPUT_FNV1A64, /^[0-9a-f]{16}$/);
assert.equal(mod.SOURCE_FILE_COUNT, 2);
assert.equal(mod.SCHEMA_COUNT, 3);
assert.equal(mod.FIELD_COUNT, 12);
assert.deepEqual(Object.keys(mod.SCHEMAS), ["Order", "OrderItem", "User"]);
assert.equal(mod.SCHEMAS.Order.source, "schemas/orders.schema");
assert.equal(mod.SCHEMAS.Order.fields.total_cents, "i64");
assert.equal(mod.SCHEMAS.OrderItem.fields.sku, "string");
assert.equal(mod.SCHEMAS.User.source, "schemas/users.schema");
assert.equal(mod.SCHEMAS.User.fields.email, "string");

const summary = {
  verified: true,
  abi_version: mod.GENERATOR_ABI_VERSION,
  input_fnv1a64: mod.INPUT_FNV1A64,
  source_file_count: mod.SOURCE_FILE_COUNT,
  schema_count: mod.SCHEMA_COUNT,
  field_count: mod.FIELD_COUNT,
  schemas: Object.keys(mod.SCHEMAS),
};

fs.mkdirSync(path.dirname(path.resolve(outPath)), { recursive: true });
fs.writeFileSync(outPath, JSON.stringify(summary, null, 2) + "\n", "utf8");
