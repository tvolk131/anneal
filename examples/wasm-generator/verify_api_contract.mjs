#!/usr/bin/env node
/**
 * Downstream verifier for the API contract code generator.
 *
 * Imports the generated ES module, exercises `matchRoute` and `validateValue`
 * against positive and negative test cases, and verifies exact byte-for-byte
 * equivalence between the restricted Wasm output and the independent C99
 * native reference output.
 */

import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

const [wasmOutPath, nativeOutPath, summaryOutPath] = process.argv.slice(2);
if (!wasmOutPath || !nativeOutPath || !summaryOutPath) {
  process.stderr.write(
    "Usage: verify_api_contract.mjs <wasm_out.mjs> <native_out.mjs> <summary.json>\n",
  );
  process.exit(2);
}

const wasmBytes = fs.readFileSync(wasmOutPath);
const nativeBytes = fs.readFileSync(nativeOutPath);
const wasmSha = createHash("sha256").update(wasmBytes).digest("hex");
const nativeSha = createHash("sha256").update(nativeBytes).digest("hex");

assert.equal(
  wasmSha,
  nativeSha,
  `Wasm vs native output SHA-256 mismatch: wasm=${wasmSha} native=${nativeSha}`,
);
assert.equal(Buffer.compare(wasmBytes, nativeBytes), 0, "Wasm and native outputs must be byte-identical");

const mod = await import(pathToFileURL(path.resolve(wasmOutPath)).href);

assert.equal(mod.CONTRACT_ABI_VERSION, 1);
assert.match(mod.INPUT_SHA256, /^[0-9a-f]{64}$/);
assert.deepEqual(mod.STATS, {
  files: 5,
  services: 5,
  enums: 5,
  types: 8,
  fields: 33,
  routes: 19,
});

assert.deepEqual(Object.keys(mod.SERVICES), ["auth", "billing", "catalog", "orders", "users"]);
assert.equal(mod.SERVICES.orders.version, 2);
assert.equal(mod.SERVICES.orders.prefix, "/api/v2/orders");
assert.match(mod.SERVICES.orders.digest, /^[0-9a-f]{64}$/);

// Verify cross-service type resolution
assert.deepEqual(mod.TYPES["catalog.Product"].fields.price, {
  type: "billing.Money",
  kind: "type",
  required: true,
});
assert.deepEqual(mod.TYPES["orders.Order"].fields.status, {
  type: "orders.OrderStatus",
  kind: "enum",
  required: true,
});

// Exercise generated matchRoute()
const m1 = mod.matchRoute("GET", "/api/v2/orders/98765");
assert.ok(m1 !== null);
assert.equal(m1.route.service, "orders");
assert.equal(m1.route.handler, "get_order");
assert.equal(m1.route.pattern, "/api/v2/orders/:*");
assert.equal(m1.params.order_id, "98765");

const m2 = mod.matchRoute("POST", "/api/v1/auth/login");
assert.ok(m2 !== null);
assert.equal(m2.route.request, "auth.Credentials");
assert.equal(m2.route.response, "auth.SessionToken");
assert.equal(m2.route.auth, "none");

assert.equal(mod.matchRoute("DELETE", "/api/v2/orders/98765"), null);
assert.equal(mod.matchRoute("GET", "/api/v2/orders/98765/extra"), null);

// Exercise generated validateValue() including nested cross-service types & enums
assert.equal(
  mod.validateValue("orders.Order", {
    id: 101,
    user_id: 7,
    status: "PAID",
    total: { amount_cents: 4599, currency: "USD" },
    line: { sku: "WIDGET-1", quantity: 2, unit_price: { amount_cents: 2299, currency: "USD" } },
  }),
  true,
);
// Invalid enum value
assert.equal(
  mod.validateValue("orders.Order", {
    id: 101,
    user_id: 7,
    status: "UNKNOWN",
    total: { amount_cents: 4599, currency: "USD" },
    line: { sku: "WIDGET-1", quantity: 2, unit_price: { amount_cents: 2299, currency: "USD" } },
  }),
  false,
);
// Missing required nested field
assert.equal(
  mod.validateValue("billing.Money", { amount_cents: 100 }),
  false,
);
// Negative value for u64 field
assert.equal(
  mod.validateValue("users.User", { id: -1, email: "a@b.c", role: "MEMBER", active: true }),
  false,
);

const summary = {
  verified: true,
  contract_abi_version: mod.CONTRACT_ABI_VERSION,
  wasm_native_byte_identical: true,
  output_sha256: wasmSha,
  output_bytes: wasmBytes.length,
  input_sha256: mod.INPUT_SHA256,
  stats: mod.STATS,
  services: Object.keys(mod.SERVICES),
  route_count: mod.ROUTES.length,
};

fs.mkdirSync(path.dirname(path.resolve(summaryOutPath)), { recursive: true });
fs.writeFileSync(summaryOutPath, JSON.stringify(summary, null, 2) + "\n", "utf8");
