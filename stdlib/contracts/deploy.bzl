"""Deployment contracts: offline `helm template` and a Kubernetes contract projection.

    load("//third_party/anneal_contracts:deploy.bzl", "helm_template", "k8s_contract")

    helm_template(name = "rendered", chart = "//:upstream", chart_path = "charts/podinfo",
                  values = ["deploy/values.yaml"], release = "orders", namespace = "orders")
    k8s_contract(name = "deploy_contract", rendered = "//:rendered", pyyaml = "//:pyyaml")

The contract keeps only what applications and release tooling depend on
(workload kinds and names, images, ports, environment variable names,
probes, mounted config), so chart changes elsewhere stop at the projection.
"""

load(":core.bzl", "check", "generator", "quote", "shell", "tool_path")

def helm_template(name, chart, release, values = None, namespace = "default", chart_path = None, set = None, out = None, deterministic = True):
    """Producer: offline `helm template` output (no repositories, cluster or credentials)."""
    out = out or name + ".yaml"
    chart_dir = "_chart/" + chart_path if chart_path else "_chart"
    flags = ["--namespace", quote(namespace)]
    for v in values or []:
        flags += ["-f", quote(v)]
    for k in sorted((set or {}).keys()):
        flags += ["--set", quote("{}={}".format(k, set[k]))]
    generator(
        name = name,
        srcs = values,
        deps = {chart: "_chart"},
        toolchains = ["helm"],
        outs = [out],
        cmd = shell(
            'export HELM_CACHE_HOME="$PWD/.helm/cache" HELM_CONFIG_HOME="$PWD/.helm/config" HELM_DATA_HOME="$PWD/.helm/data"',
            'chart={}'.format(quote(chart_dir)),
            'if [ ! -f "$chart/Chart.yaml" ]; then',
            '    found=$(find "$chart" -name Chart.yaml -maxdepth 5 | sort)',
            '    if [ "$(printf "%s\\n" "$found" | grep -c .)" != 1 ]; then echo "set chart_path; Chart.yaml candidates: $found" >&2; exit 1; fi',
            '    chart=$(dirname "$found")',
            'fi',
            " ".join(["helm template", quote(release), '"$chart"'] + flags) + ' > "{}"'.format(out),
        ),
        deterministic = deterministic,
    )

def k8s_contract(name, rendered, pyyaml, out = None, deterministic = True):
    """Producer: canonical JSON of the deployment-facing contract in rendered manifests.

    `pyyaml` is a pinned PyYAML source archive (its `lib/yaml` or `yaml/`
    package is put on `sys.path`; nothing is installed).
    """
    out = out or name + ".json"
    generator(
        name = name,
        deps = {rendered: "_rendered.yaml", pyyaml: "_pyyaml"},
        tools = ["k8s_contract"],
        toolchains = ["python"],
        outs = [out],
        cmd = shell("python3 -I {} --pyyaml _pyyaml _rendered.yaml {}".format(tool_path("k8s_contract"), quote(out))),
        deterministic = deterministic,
    )
