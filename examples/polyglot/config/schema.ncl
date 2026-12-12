# Typed Nickel contract shared across Rust (`//api:api`) and TypeScript (`//web:web`).
{
  AppConfig = {
    service_name | String,
    api_version | Number,
    port | Number,
    features | {
      search | Bool,
      audit_log | Bool,
    },
  },
}
