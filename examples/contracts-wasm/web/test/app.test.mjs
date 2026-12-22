import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { pathToFileURL } from "node:url";

const distDir = path.resolve("dist");
const bundlePath = path.join(distDir, "app.js");
const assetsDir = path.join(distDir, "assets");

const wasmFiles = fs.existsSync(assetsDir)
  ? fs.readdirSync(assetsDir).filter((name) => name.endsWith(".wasm"))
  : [];

assert.equal(
  wasmFiles.length,
  1,
  `expected Vite to emit exactly one .wasm asset in dist/assets, found: ${wasmFiles.join(", ")}`,
);

const wasmPath = path.join(assetsDir, wasmFiles[0]);
const wasmBytes = fs.readFileSync(wasmPath);
const app = await import(pathToFileURL(bundlePath).href);
app.initFromWasmBytes(wasmBytes);

test("Vite bundle references emitted Wasm asset and reports contract v1", () => {
  const bundleSource = fs.readFileSync(bundlePath, "utf8");
  assert.match(bundleSource, /invoice_wasm_bg/);
  assert.equal(app.getContractVersion(), 1);
});

test("quoteLineTotal applies basis-point discount with half-up rounding", () => {
  assert.equal(app.quoteLineTotal(1999, 3, 1000), 5397n);
  assert.equal(app.quoteLineTotal(500, 2, 0), 1000n);
});

test("calculateTax computes half-up tax and clamps excessive basis points", () => {
  assert.equal(app.calculateTax(5397n, 825), 445n);
  assert.equal(app.calculateTax(100n, 25000), 100n);
});

test("priceInvoice exercises InvoiceQuote struct across Wasm boundary", () => {
  const result = app.priceInvoice({
    sku: "WIDGET-A",
    unitCents: 2500,
    quantity: 4,
    discountBps: 500,
    taxBps: 800,
  });
  assert.deepEqual(result, {
    contractVersion: 1,
    subtotalCents: 9500n,
    taxCents: 760n,
    totalCents: 10260n,
    receiptLine: "WIDGET-A x4: $102.60 (sub=9500, tax=760)",
  });
});

test("renderReceipt formats zero-discount single-item order", () => {
  assert.equal(
    app.renderReceipt({
      sku: "BOLT-9",
      unitCents: 125,
      quantity: 2,
      discountBps: 0,
      taxBps: 400,
    }),
    "BOLT-9 x2: $2.60 (sub=250, tax=10)",
  );
});
