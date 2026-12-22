# Test a web app in a private Linux network

The [service](BUILD.anneal) serves a small page at `127.0.0.1:8123` inside the
test sandbox. A [Node test](basket.cjs) launches the pinned Chromium through
Playwright, clicks twice and checks the visible basket count after each click.
The browser shell supplies the browser and driver without a package install.

From the repository root on Linux with bubblewrap and user namespaces enabled,
run the following commands.

```sh
nix develop .#browser --command cargo build --locked -p anneal-cli -p anneal-rustc-wrapper
nix develop .#browser --command python3 scripts/check-browser.py target/debug/anneal
```

The check runs a private copy, changes a click to increment twice, requires
exactly one failing test, restores the original page and verifies it again.
All three runs must execute the browser test. For a single run, use
`target/debug/anneal --workspace-root examples/browser --require-enforced verify --full`
inside the browser shell.

On a Mac with Docker, or a Linux host without user namespaces, the repository's
privileged Linux test container can run this check. Use a trusted checkout.
The first run downloads the Linux toolchain and browser closure.

```sh
ANNEAL_LINUX_NIX=1 ANNEAL_LINUX_SHELL=browser \
ANNEAL_LINUX_SANDBOX_COMMAND='cargo build --locked -p anneal-cli -p anneal-rustc-wrapper && python3 scripts/check-browser.py /target/debug/anneal' \
./scripts/test-linux-sandbox-docker.sh
```

The test requires Anneal's Linux network namespace. It never opens a port on
the host. The macOS sandbox rejects this loopback mode.
