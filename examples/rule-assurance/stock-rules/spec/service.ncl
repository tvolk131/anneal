let Schema = import "schema.ncl" in
{
  service = {
    name = "anneal-stock-demo",
    port = 8080,
    deterministic = true,
  },
  features = ["nickel", "patch-tree", "overlay-tree", "subtree", "tar-pkg", "oci-image"],
} | Schema.ServiceSpec
