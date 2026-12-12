import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import {
  API_SCHEMA_VERSION,
  buildCatalog,
  createHealthResponse,
  validateConfig,
} from "@polyglot/client";

const configPath = path.resolve("packages/app/generated/app-config.json");
const rawConfig = JSON.parse(fs.readFileSync(configPath, "utf8"));

test("validates Nickel-generated app config against Rust-exported contract", () => {
  const cfg = validateConfig(rawConfig);
  assert.equal(cfg.service_name, "anneal-polyglot-demo");
  assert.equal(cfg.api_version, 1);
  assert.equal(cfg.port, 8080);
});

test("builds HealthResponse using Rust-exported API_SCHEMA_VERSION", () => {
  const cfg = validateConfig(rawConfig);
  const health = createHealthResponse(cfg);
  assert.deepEqual(health, {
    status: "ok",
    service_name: "anneal-polyglot-demo",
    api_version: 1,
    schema_version: API_SCHEMA_VERSION,
  });
});

test("derives catalog items from Nickel feature flags", () => {
  const cfg = validateConfig(rawConfig);
  const items = buildCatalog(cfg);
  assert.equal(items.length, 2);
  assert.equal(items[0].id, "search");
  assert.equal(items[0].enabled, true);
  assert.equal(items[1].id, "audit");
  assert.equal(items[1].enabled, true);
});
