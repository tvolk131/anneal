// Teammate test: the metrics feature flag reaches the web catalog.
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import test from "node:test";
import { buildCatalog, validateConfig } from "@polyglot/client";

const configPath = path.resolve("packages/app/generated/app-config.json");
const rawConfig = JSON.parse(fs.readFileSync(configPath, "utf8"));

test("catalog lists metrics after export", () => {
  const cfg = validateConfig(rawConfig);
  assert.equal(cfg.features.metrics, true);
  const ids = buildCatalog(cfg).map((item) => item.id);
  assert.deepEqual(ids.slice(-2), ["export", "metrics"]);
  const metrics = buildCatalog(cfg).at(-1);
  assert.deepEqual(metrics, { id: "metrics", title: "Metrics", enabled: true });
});
