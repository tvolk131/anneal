import type {
  AppConfig,
  CatalogItem,
  HealthResponse,
} from "./generated/api-types.ts";
import {
  API_SCHEMA_VERSION,
  REQUIRED_CONFIG_KEYS,
} from "./generated/api-types.ts";

export type { AppConfig, CatalogItem, HealthResponse };
export { API_SCHEMA_VERSION, REQUIRED_CONFIG_KEYS };

export function validateConfig(raw: unknown): AppConfig {
  if (typeof raw !== "object" || raw === null) {
    throw new Error("config must be a JSON object");
  }
  const obj = raw as Record<string, unknown>;
  for (const key of REQUIRED_CONFIG_KEYS) {
    if (!(key in obj)) {
      throw new Error(`missing required config key: ${key}`);
    }
  }
  return raw as AppConfig;
}

export function createHealthResponse(config: AppConfig): HealthResponse {
  return {
    status: "ok",
    service_name: config.service_name,
    api_version: config.api_version,
    schema_version: API_SCHEMA_VERSION,
  };
}

export function buildCatalog(config: AppConfig): CatalogItem[] {
  return [
    { id: "search", title: "Full-Text Search", enabled: config.features.search },
    { id: "audit", title: "Audit Log", enabled: config.features.audit_log },
  ];
}
