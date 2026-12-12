load("//:macros.bzl", "json_check_test")

nickel_eval(
    name = "app_config",
    src = "app.ncl",
    srcs = ["schema.ncl"],
    out = "app.json",
    format = "json",
)

json_check_test(
    name = "config_check",
    dep = "//config:app_config",
    file = "app.json",
    required_strings = [
        "\"service_name\"",
        "\"api_version\"",
        "\"port\"",
    ],
)
