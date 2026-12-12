import fs from "node:fs";
import path from "node:path";
import {
  API_SCHEMA_VERSION,
  buildCatalog,
  createHealthResponse,
  validateConfig,
} from "@polyglot/client";

const configPath = path.resolve("packages/app/generated/app-config.json");
const rawConfig = JSON.parse(fs.readFileSync(configPath, "utf8"));
const config = validateConfig(rawConfig);
const health = createHealthResponse(config);
const catalog = buildCatalog(config);

fs.mkdirSync("dist", { recursive: true });
fs.writeFileSync(
  "dist/manifest.json",
  JSON.stringify(
    {
      service: config.service_name,
      schemaVersion: API_SCHEMA_VERSION,
      health,
      catalog,
    },
    null,
    2,
  ) + "\n",
);
fs.writeFileSync(
  "dist/index.html",
  `<!doctype html>\n<html><head><title>${config.service_name}</title></head>` +
    `<body><h1>${config.service_name} (v${config.api_version})</h1></body></html>\n`,
);
