let schema = import "schema.ncl" in
{
  service_name = "anneal-polyglot-demo",
  api_version = 1,
  port = 8080,
  features = {
    search = true,
    audit_log = true,
  },
} | schema.AppConfig
