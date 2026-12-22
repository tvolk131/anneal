# Runtime Services and Integration Tests (`service`, `browser_test`)

Anneal's `service(...)` rule lets `command_test`, `python_workspace`,
`cargo_workspace`, `npm_workspace`, `pnpm_workspace`, and `browser_test` run
against real runtime daemons — Cargo binaries (`//pkg:ws[bin:api]`), custom
servers, or pinned Postgres and Redis instances with declarative SQL/command
fixtures — inside the **same sealed sandbox**, with topological startup,
readiness checks, post-readiness database/fixture initialization, private
per-test state, automatic service log capture, and clean teardown even on
timeout or cancellation.

## Run the examples

1. **Pinned Postgres & Redis with declarative fixtures**
   ([examples/service-databases/BUILD.anneal](../examples/service-databases/BUILD.anneal)):
   starts PostgreSQL 16 (seeded via `init_sql = ["schema.sql", "seed.sql"]`) and
   Redis (seeded via `init_cmd` from `seed.redis`). Run it twice to verify that
   every test starts with clean seeded fixtures and zero cross-run state.

   ```sh
   nix develop --command cargo build --locked -p anneal-cli -p anneal-rustc-wrapper
   nix develop .#services --command target/debug/anneal --workspace-root examples/service-databases verify --full
   ```

   Run the PostgreSQL example as a regular user. PostgreSQL's `initdb` refuses
   to initialize a cluster as root. On Linux the sealed sandbox maps a
   non-root user and provides `/bin/sh` from the declared Nix POSIX runtime
   for PostgreSQL's `popen` check of the server binary. This does not mount
   the host's `/bin` directory.

2. **Polyglot Cargo + npm + pnpm tests against a Rust binary service**
   ([examples/service-polyglot/anneal.toml](../examples/service-polyglot/anneal.toml)):
   builds a Rust binary (`//server:ws[bin:kv-server]`), seeds it via `init_cmd`,
   and runs `cargo_workspace`, `npm_workspace`, and `pnpm_workspace` test suites
   directly against it over private Unix sockets (portable on macOS and Linux,
   using only the default `nix develop` toolchains):

   ```sh
   nix develop --command target/debug/anneal --workspace-root examples/service-polyglot verify --full
   ```

3. **Real browser testing (`browser_test`)**
   ([examples/service-browser/BUILD.anneal](../examples/service-browser/BUILD.anneal)):
   starts a loopback Node HTTP app and runs a pinned Playwright / headless
   Chromium test inside Linux `bwrap --unshare-net` private loopback (requires
   Linux and a pinned `playwright` toolchain in `ANNEAL_TOOLCHAIN_MANIFEST` or
   `[toolchains.playwright]` in `anneal.toml`).

4. **External GitHub workspace + Rust service**:
   the [search example](external-workspaces.md) builds a pinned GitHub library
   with a small Rust server and tests it over a private Unix socket.

## Isolation Contract (Fail-Closed, No Host Network or Host Browser Fallback)

Service-backed tests run with `Action::allows_network() == false` and never
fall back to the host network or ambient host browsers:

| Transport (`network = ...`) | Linux (`bwrap --unshare-net`) | macOS (`sandbox-exec`) | Host Network Access |
|---|---|---|---|
| `"unix"` (default) | Private mount + private network namespace; Unix sockets under private `/tmp/asvc` | Seatbelt allows `unix-socket` **only** under this action's private socket dir and private `TMPDIR`; all IP/TCP/UDP and all external Unix sockets stay denied | None |
| `"loopback"` (and all `browser_test` targets) | Private network namespace (`bwrap --unshare-net`) with isolated `127.0.0.1` / `::1` and synthetic `/etc/hosts` (`localhost`) | **Fails closed** (`IsolatedLoopbackUnavailable`) because macOS Seatbelt has no network namespace isolation | None |

Key guarantees:

- **Uncached test execution, cached builds:** Service-backed test actions always
  use `CachePolicy::NonCacheable`:
  - `command_test`: setting `deterministic = True` alongside `services` is
    rejected at analysis time.
  - `python_workspace`: only `test` attaches services and `LocalIpc`; `env`,
    `check`, `build`, and `generate` remain cached and `LocalIpc::None`.
  - `cargo_workspace`: only test execution actions (`test-run`, `integration`,
    `doc`, and selected `[test:...]`) attach services and run uncached; `build`,
    `check`, `clippy`, `fmt`, and unit `test-compile` remain cached and
    `LocalIpc::None`.
  - `npm_workspace` / `pnpm_workspace`: only `kind = "test"` scripts with
    services enabled attach services and run uncached (`deterministic = True` is
    rejected on those scripts); `fetch`, `store-seed`, `install`, `kind = "build"`
    scripts, and `services = False` test scripts remain cached and
    `LocalIpc::None`.
  - `browser_test`: always uncached (`CachePolicy::NonCacheable`), always
    `LocalIpc::PrivateLoopback`, and always requires at least one `service`.
- **Private per-test state:** Every test invocation creates fresh temporary
  `ANNEAL_SERVICE_STATE_DIR` and `ANNEAL_SERVICE_SOCK_DIR` directories per
  service and deletes them on teardown. Runs never share database or socket
  state.
- **Fail closed outside sealed mode:** Actions requesting `LocalIpc` fail
  closed if executed in `Permeable` or `Native` mode.
- **Loopback-only TCP targets:** TCP and HTTP-over-TCP readiness probes reject
  any host other than `"127.0.0.1"`, `"localhost"`, or `"::1"` at analysis
  time.
- **No host browser fallback:** `browser_test` resolves its browser toolchain
  strictly from pinned manifests (`ANNEAL_TOOLCHAIN_MANIFEST` or
  `[toolchains.<name>]` in `anneal.toml`), even when `--host-toolchains` or
  `provider = "host"` is active, and rejects user `env` overrides of browser
  executable or download-guard variables.

## `service(...)` Rule Reference

```python
service(
    name = "api",
    executable = "//backend:ws[bin:api-server]",   # OR cmd = "..." OR preset = "postgres"|"redis"
    args = ["--unix-socket", "${ANNEAL_SERVICE_SOCK}"],
    srcs = ["config.toml"],                        # optional static files
    deps = ["//schemas:proto"],                    # optional LabelList or {label: dest}
    services = ["//db:postgres"],                  # optional transitive upstream services
    toolchains = ["python"],                       # optional pinned toolchains
    env = {
        "CONFIG_PATH": "config.toml",
        "DATABASE_URL": "${DATABASE_URL}",
    },
    export_env = {
        "API_SOCKET": "${ANNEAL_SERVICE_SOCK}",
    },
    readiness = {
        "kind": "http",
        "path": "/healthz",
        "status": 200,
        "expect_body": "ok",
        "timeout_ms": 15000,
        "interval_ms": 50,
    },
    init_sql = ["schema.sql", "seed.sql"],         # optional (preset = "postgres" only)
    init_cmd = "sh seed.sh",                       # optional post-readiness init/fixture command
    network = "unix",                              # "unix" (default) or "loopback"
    workdir = ".",                                 # optional clean relative subdir
    startup_timeout_ms = 15000,                    # default 15_000 (1..=300_000)
    shutdown_timeout_ms = 3000,                    # default 3_000 (50..=60_000)
    health_interval_ms = 250,                      # default 250 (20..=60_000)
)
```

### Launch Modes (Mutually Exclusive)

1. `executable = "<label>"` (+ optional `args = [...]`): Runs a single file or
   executable artifact exposed by `<label>` (for example a `cargo_workspace`
   binary subtarget `//pkg:ws[bin:api-server]`, a `genrule` output, or a
   `filegroup` script). Each argument supports `${VAR}` expansion.
2. `cmd = "<shell command>"`: Runs via `sh -c` with `posix-runtime` and any
   declared `toolchains` on `PATH`. Cannot be combined with `args`.
3. `preset = "postgres"` or `preset = "redis"` (+ optional `args = [...]`):
   Built-in pinned database/cache launcher (see [Pinned Postgres and Redis](#pinned-postgres-and-redis)).

### Readiness Probes (`readiness = { ... }`)

| `kind` | Fields | Default `network` | Description |
|---|---|---|---|
| `"unix_socket"` | `socket` (optional, default `${ANNEAL_SERVICE_SOCK}`) | `"unix"` | Succeeds once `AF_UNIX` `connect()` succeeds |
| `"tcp"` | `port` (required `1..=65535`), `host` (optional, default `"127.0.0.1"`) | `"loopback"` | Succeeds once TCP `connect()` succeeds inside isolated loopback |
| `"http"` | Over Unix socket: `socket` (optional), `path` (default `"/"`). Over TCP loopback: `port` (required), `host` (default `"127.0.0.1"`), `path`. Optional: `method` (`"GET"` or `"HEAD"`), `status` (`100..=599`, default any `2xx`), `expect_body`, `headers` (dict) | `"unix"` (no `port`) or `"loopback"` (`port` set) | HTTP/1.1 health probe over Unix socket or isolated loopback |
| `"command"` | `cmd` (shell string) **or** `argv` (string list), optional `port` | `"unix"` | Succeeds when command exits `0` |
| `"file"` | `path` (required, supports `${VAR}`), `contains` (optional substring) | `"unix"` | Succeeds once the file exists (and contains `contains` if set) |
| `"none"` | — | `"unix"` | Ready immediately after spawn if process is alive |

Common optional fields inside `readiness`:

- `timeout_ms`: startup readiness deadline (overrides `startup_timeout_ms`; default `15000`).
- `interval_ms`: polling interval (default `50`, range `5..=10000`).
- `probe_timeout_ms`: per-probe timeout (default `1000` for socket/HTTP, `2000` for `command`).
- `active_health_check`: `bool` (default `False`). Process liveness is **always**
  monitored while the test runs; set `True` to additionally re-run the readiness
  probe every `health_interval_ms`.

### Database Initialization and Service Fixtures (`init_sql`, `init_cmd`)

After a service passes its readiness probe — and **before** any downstream
service or test starts — the supervisor runs declarative initialization steps
against the live service inside the same private per-test sandbox:

1. **`init_sql = ["schema.sql", "fixtures/seed.sql"]`** (`preset = "postgres"` only):
   - Executes each SQL file in declared order via
     `psql -X -v ON_ERROR_STOP=1 -f <file>` with `PGHOST`, `PGPORT`, `PGUSER`,
     and `PGDATABASE` automatically pointing at this service's private cluster.
   - Entries may be local source files (auto-staged even if omitted from `srcs`),
     files listed in `srcs`, or files/trees supplied via `deps` (for example a
     reusable `filegroup` of fixture SQL or a `genrule` generating schema SQL).
   - Rejected at analysis time on non-Postgres services (use `init_cmd` instead)
     or if any path escapes the package directory.
2. **`init_cmd = "..."`** (any `service(...)` target):
   - Runs via `sh -ec <init_cmd>` in the service working directory after
     readiness (and after `init_sql`, if both are set).
   - Receives `posix-runtime`, the service's declared `toolchains`, upstream
     service exports, this service's own `ANNEAL_SERVICE_<SLUG>_*` and
     `export_env` variables, plus `PGHOST`/`PGPORT`/`PGUSER`/`PGDATABASE`
     defaults for `preset = "postgres"`.
   - Ideal for Redis fixture loading (`redis-cli`), custom Rust/Python/Node
     migration binaries routed via `deps`, or HTTP seeding scripts.

If any `init_sql` file or `init_cmd` exits non-zero, times out (bounded by the
service's `startup_timeout_ms` / `readiness.timeout_ms`), or if the service (or
any upstream service) crashes during initialization, the supervisor aborts
immediately before the test runs, surfaces both the init output and service logs
in `results.txt`, and tears down all started services.

## Environment Variables and `${VAR}` Expansion

Each service starts inside its own collision-free staged directory
(`.anneal-services/<idx>-<name>/`) with these environment variables set:

- `ANNEAL_SERVICE_NAME` — target name (e.g. `api`)
- `ANNEAL_SERVICE_LABEL` — full target label (e.g. `//backend:api`)
- `ANNEAL_SERVICE_STATE_DIR` — private writable per-test state directory
- `ANNEAL_SERVICE_SOCK_DIR` — private short writable socket directory (kept well
  under macOS's 104-byte `sun_path` limit)
- `ANNEAL_SERVICE_SOCK` — default socket path (`$ANNEAL_SERVICE_SOCK_DIR/s.sock`)
- `ANNEAL_SERVICE_LOG` — path to this service's combined stdout+stderr log file
- `ANNEAL_SERVICE_DIR` — staged root directory for this service's `executable`, `srcs`, and `deps`

Once a service passes readiness and finishes `init_sql` / `init_cmd`, the
supervisor exports variables for every downstream service and the test process
(where `<SLUG>` is the uppercased, `[A-Z0-9_]`-sanitized target name):

- `ANNEAL_SERVICE_<SLUG>_SOCK`
- `ANNEAL_SERVICE_<SLUG>_SOCK_DIR`
- `ANNEAL_SERVICE_<SLUG>_STATE_DIR`
- `ANNEAL_SERVICE_<SLUG>_LOG`
- `ANNEAL_SERVICE_<SLUG>_PID`
- For `network = "loopback"` services with a port:
  `ANNEAL_SERVICE_<SLUG>_HOST`, `ANNEAL_SERVICE_<SLUG>_PORT`,
  `ANNEAL_SERVICE_<SLUG>_ADDR` (and `ANNEAL_SERVICE_<SLUG>_URL` for HTTP)
- Any entries declared in `export_env = { ... }` (expanded against the
  service's own runtime environment and exported vars)

The test process also receives:

- `ANNEAL_SERVICES` — comma-separated list of started service names in startup order
- `ANNEAL_SERVICE_LOGS_DIR` — directory containing all service log files
- `${VAR}` expansion inside `env = {...}` on `command_test`, `browser_test`,
  `python_workspace`, `cargo_workspace`, `npm_workspace`, and `pnpm_workspace`

Distinct service targets in the same test graph must not collide on `<SLUG>`;
diamond dependencies (e.g. both `api` and `worker` depending on `db`) are
automatically deduplicated and started once in topological order. `alias(...)`
forwards `ServiceInfo` transparently.

## Using Services in Tests

### `command_test` with Cargo Binary + Nested Service Graph

```python
cargo_workspace(name = "ws")

service(
    name = "db",
    preset = "postgres",
    init_sql = ["schema.sql", "seed.sql"],
    export_env = {
        "DATABASE_URL": "${ANNEAL_SERVICE_DB_URL}",
    },
)

service(
    name = "api",
    executable = ":ws[bin:api-server]",
    args = ["--unix-socket", "${ANNEAL_SERVICE_SOCK}"],
    services = [":db"],
    readiness = {
        "kind": "http",
        "path": "/healthz",
        "status": 200,
    },
)

command_test(
    name = "e2e",
    srcs = ["e2e.sh"],
    cmd = "sh e2e.sh",
    services = [":api"],
    timeout_ms = 60000,
)
```

### `cargo_workspace` Integration and Unit Tests

```python
cargo_workspace(
    name = "client",
    services = ["//db:db", "//backend:api"],
    env = {
        "API_SOCKET": "${ANNEAL_SERVICE_API_SOCK}",
    },
)
```

- `build`, `check`, `clippy`, `fmt`, and unit `test-compile` do **not** attach
  services and remain cached with `LocalIpc::None`.
- Unit test runs (`test-run`), integration tests (`tests/*.rs`), doctests, and
  selected subtargets (`//pkg:client[test:integration:crate:name]`) run inside
  the service supervisor uncached with fresh per-test service state.

### `npm_workspace` and `pnpm_workspace` Tests

```python
npm_workspace(
    name = "web",
    services = ["//backend:api"],
    env = {
        "API_SOCKET": "${ANNEAL_SERVICE_API_SOCK}",
    },
    scripts = {
        "build": {"kind": "build", "outputs": ["dist/bundle.js"], "deterministic": True},
        "unit": {"kind": "test", "services": False, "deterministic": True},
        "e2e": {
            "kind": "test",
            "env": {"TEST_MODE": "e2e"},
            "timeout_ms": 60000,
        },
    },
)
```

- Works identically on both `npm_workspace` and `pnpm_workspace`.
- `fetch`, `store-seed`, `install` (`node_modules`), and `kind = "build"`
  scripts never attach services and remain cached and `LocalIpc::None`.
- By default, all `kind = "test"` scripts on a workspace with `services` attach
  the declared services and run uncached (`deterministic = True` is rejected).
- Individual `kind = "test"` scripts can opt out with `"services": False` (for
  example fast pure unit tests alongside service-backed E2E scripts), or set
  per-script `"env"` and `"timeout_ms"`.
- Target-level `services` requires at least one `kind = "test"` script with
  services enabled.

### `python_workspace` Integration Tests

```python
python_workspace(
    name = "api_tests",
    srcs = ["tests/test_api.py"],
    test = ["-m", "pytest", "-q"],
    services = ["//backend:api"],
    env = {
        "API_SOCKET": "${ANNEAL_SERVICE_API_SOCK}",
    },
)
```

`services` on `python_workspace` requires `test`. The `.venv` build and `check`
actions do not depend on services and remain cached.

## Browser Testing (`browser_test`)

`browser_test` provides sealed, uncached real browser testing (such as pinned
Playwright / headless Chromium) against one or more runtime `service(...)`
targets inside Linux private loopback (`bwrap --unshare-net`).

### `browser_test(...)` Rule Reference

```python
service(
    name = "web",
    srcs = ["server.mjs"],
    toolchains = ["node"],
    cmd = "node server.mjs",
    readiness = {
        "kind": "http",
        "port": 18080,
        "path": "/healthz",
        "status": 200,
        "expect_body": "ok",
    },
    export_env = {
        "APP_URL": "${ANNEAL_SERVICE_WEB_URL}",
    },
)

browser_test(
    name = "ui_e2e",
    srcs = ["e2e.mjs"],
    deps = {"//web:deps[env]": "node_modules"},   # optional (e.g. locked playwright-core)
    services = [":web"],                          # REQUIRED, non-empty
    toolchains = ["node"],                        # pinned "playwright" is mounted automatically
    env = {
        "BASE_URL": "${APP_URL}",
    },
    cmd = "node e2e.mjs",
    timeout_ms = 60000,
)
```

Attributes (shared with `command_test`, minus `deterministic` and with required
`services`):

- `services` (required `list[label]`): one or more `service(...)` targets
  started before `cmd` runs. Cannot be empty.
- `cmd` (required `string`): shell command run via `sh -c` (supports `$(SRCS)`).
- `srcs` (optional `list[string]`): local test files staged into the sandbox.
- `deps` (optional `list[label]` or `dict[label, string]`): routed inputs, such
  as a locked `npm_workspace[env]` (`node_modules` containing `playwright-core`)
  or `python_workspace[env]` venv.
- `toolchains` (optional `list[string]`): runtime toolchains (e.g. `["node"]` or
  `["python"]`). Unless `toolchains` already names a browser toolchain
  (`"playwright"`, `"chromium"`, `"chrome"`, `"firefox"`, `"webkit"`,
  `"browser"`, or a `"playwright-*"` / `"browser-*"` prefix), Anneal
  automatically mounts the pinned `"playwright"` toolchain.
- `env` (optional `dict[string, string]`): expanded against started services'
  exports. Cannot override pinned browser variables
  (`PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD`, `PLAYWRIGHT_BROWSERS_PATH`,
  `PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH`, `PLAYWRIGHT_FIREFOX_EXECUTABLE_PATH`,
  `PLAYWRIGHT_WEBKIT_EXECUTABLE_PATH`, `PLAYWRIGHT_NODEJS_PATH`, `CHROME_BIN`,
  `CHROMIUM_BIN`, `CHROMIUM_EXECUTABLE_PATH`).
- `timeout_ms` (optional `int`, `100..=3_600_000`).

### Browser Isolation and Environment Defaults

- **Linux private loopback only:** `browser_test` always requests
  `LocalIpc::PrivateLoopback` with `allows_network() == false` and
  `CachePolicy::NonCacheable`. On Linux, the browser and web services talk over
  an isolated `bwrap --unshare-net` loopback (`127.0.0.1` / `localhost`) with
  zero access to host loopback or external networks. On macOS, execution fails
  closed with `IsolatedLoopbackUnavailable`.
- **No host browser fallback:** Browser toolchains are resolved strictly via
  pinned sources (`ANNEAL_TOOLCHAIN_MANIFEST` or `[toolchains.<name>]` in
  `anneal.toml`) with host `PATH` probing disabled, even when
  `--host-toolchains` or `provider = "host"` is enabled.
- **Automatic offline/sandbox defaults:** Unless already set by the pinned
  browser toolchain manifest, `browser_test` exports:
  - `PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1`
  - `PLAYWRIGHT_SKIP_VALIDATE_HOST_REQUIREMENTS=true`
  - `ANNEAL_BROWSER_TEST=1`
  - `ANNEAL_BROWSER_SANDBOX_ARGS="--no-sandbox --disable-dev-shm-usage"`
    (because Anneal's outer `bwrap --unshare-net --unshare-pid --unshare-ipc --unshare-user --cap-drop ALL`
    is the sandbox boundary and Chromium's inner userns sandbox cannot nest inside it).

### Required Browser Toolchain Inputs (Nix / `anneal.toml`)

Provide a pinned `playwright` toolchain in `ANNEAL_TOOLCHAIN_MANIFEST` (for
example in an optional Nix devShell alongside `.#services`):

```nix
playwrightBrowsers = pkgs.playwright-driver.browsers;
playwrightClosure = pkgs.closureInfo {
  rootPaths = [
    pkgs.playwright-driver
    playwrightBrowsers
    pkgs.fontconfig
    pkgs.dejavu_fonts
  ];
};
```

Expose it in `ANNEAL_TOOLCHAIN_MANIFEST` as:

```json
"playwright": {
  "tools": {
    "playwright-driver": "/nix/store/...-playwright-driver/bin/playwright"
  },
  "read_only_roots": ["... closure store paths ..."],
  "env": {
    "PLAYWRIGHT_BROWSERS_PATH": "/nix/store/...-playwright-browsers",
    "PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD": "1",
    "PLAYWRIGHT_SKIP_VALIDATE_HOST_REQUIREMENTS": "true"
  }
}
```

Or declare a hash-pinned `[toolchains.playwright]` entry in `anneal.toml`
supplying `read_only_roots`, `tools`, and `env.PLAYWRIGHT_BROWSERS_PATH` (or
`env.PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH`). For JS Playwright tests, pair this
with a locked `npm_workspace` / `pnpm_workspace` providing `playwright-core`
via `deps = {"//web:deps[env]": "node_modules"}` (matching the browser revision
pinned in `playwright-driver.browsers`).

## Pinned Postgres and Redis

Anneal never executes ambient host `postgres` or `redis-server` binaries unless
the workspace explicitly pins them via `ANNEAL_TOOLCHAIN_MANIFEST` (Nix) or
`anneal.toml` (hash-pinned archives).

### Built-in Presets

```python
service(
    name = "db",
    preset = "postgres",           # defaults toolchains = ["postgres"], network = "unix"
    init_sql = ["schema.sql", "seed.sql"],
    export_env = {
        "DATABASE_URL": "${ANNEAL_SERVICE_DB_URL}",
    },
)

service(
    name = "cache",
    preset = "redis",              # defaults toolchains = ["redis"], network = "unix"
    srcs = ["seed.redis"],
    init_cmd = 'redis-cli -s "$ANNEAL_SERVICE_SOCK" SET ready 1 >/dev/null',
    export_env = {
        "REDIS_URL": "${ANNEAL_SERVICE_CACHE_URL}",
    },
)
```

- **`preset = "postgres"`** initializes a fresh `initdb` cluster inside
  `$ANNEAL_SERVICE_STATE_DIR/pgdata` with `--auth=trust --no-sync --username=postgres`,
  starts `postgres` in the foreground with `-k "$ANNEAL_SERVICE_SOCK_DIR"` (and
  `-h ""` for `network = "unix"`, or `-h 127.0.0.1 -p <port>` for
  `network = "loopback"`), waits for `pg_isready`, runs any declared `init_sql`
  files and `init_cmd`, and exports `ANNEAL_SERVICE_<SLUG>_PGHOST`, `PGPORT`,
  `PGUSER`, `PGDATABASE`, and `URL`.
- **`preset = "redis"`** runs `redis-server --daemonize no --save "" --appendonly no --dir "$ANNEAL_SERVICE_STATE_DIR"` over `--unixsocket "$ANNEAL_SERVICE_SOCK"` (or
  `--bind 127.0.0.1 --port <port>` in `loopback` mode), checks readiness with a
  built-in RESP `PING`/`+PONG` probe, runs any declared `init_cmd`, and exports
  `ANNEAL_SERVICE_<SLUG>_URL`.

### Pinning Postgres / Redis in `flake.nix`

Add `postgres` and/or `redis` entries to your Nix `ANNEAL_TOOLCHAIN_MANIFEST`
alongside the standard toolchains:

```nix
postgresClosure = pkgs.closureInfo { rootPaths = [ pkgs.postgresql_16 ]; };
redisClosure = pkgs.closureInfo { rootPaths = [ pkgs.redis ]; };
```

Expose them under `toolchains.postgres` (tools: `initdb`, `postgres`,
`pg_isready`, `psql`) and `toolchains.redis` (tools: `redis-server`,
`redis-cli`) in the generated manifest JSON, or declare custom toolchain names
and pass `toolchains = ["postgresql_16"]` on the `service(...)` target.

## Logs, Health Monitoring, Timeouts, and Cleanup

- **Log capture:** Each service's combined stdout and stderr is redirected to
  `$ANNEAL_SERVICE_LOG`. On passing tests with healthy services, output stays
  quiet. On startup crash, readiness timeout, `init_sql`/`init_cmd` failure,
  mid-test service crash, or non-zero test exit, the supervisor appends bounded
  tails (up to 120 lines / 16 KiB per service) to `results.txt`.
- **Fail fast on crashes:** If a service exits during startup or initialization,
  readiness/init aborts immediately instead of waiting for `startup_timeout_ms`.
  If any service exits unexpectedly while the test runs, the test is marked
  failed even if the test command exited `0`.
- **Reverse-order teardown & cancellation:** On completion, failure, or
  `SIGTERM`/`SIGINT`, the supervisor stops the test process (or active init
  process) and then shuts down all started services in reverse topological order
  (`SIGTERM`, wait up to `shutdown_timeout_ms`, then `SIGKILL`). On action
  timeout or host `Ctrl-C`, `anneal-exec` sends `SIGTERM` to the sandboxed
  process group with a 200ms grace window before `SIGKILL`, and Linux
  `bwrap --unshare-pid --die-with-parent` destroys the entire PID namespace
  automatically.

## Current Limitations

- **TCP loopback and `browser_test` on macOS:** Isolated TCP loopback
  (`network = "loopback"` and all `browser_test` targets) requires Linux network
  namespaces (`bwrap --unshare-net`) and intentionally fails closed on macOS.
  Prefer `network = "unix"` for portable macOS + Linux integration tests, and
  run loopback / `browser_test` suites in Linux CI or
  `ANNEAL_LINUX_NIX=1 scripts/test-linux-sandbox-docker.sh`.
- **Supervisor runtime dependency:** Service-backed test actions require the
  pinned `python` toolchain (`python3`) to run the isolated in-sandbox
  supervisor (`python3 -I -S -B`).
- **Single-sandbox lifecycle:** Services are started fresh per test action and
  are not shared across separate test targets (by design, to guarantee private
  per-test state and zero cross-test pollution).
- **Single-case Cargo filtering (`--case`):** Whole-workspace tests and explicit
  Cargo test subtargets (`//pkg:ws[test:integration:crate:name]`) work directly
  with `services`; `--case` currently expects a bare `cargo test` action command
  rather than the supervisor wrapper.

## Local checks

Use `anneal dev //:db` to probe readiness or pass a client command as
described in [local development](local-development.md). A selected Rust
binary can also run an exact case against its declared service graph.
In `examples/service-polyglot`, run the following command.

```sh
anneal test '//rust_client:client[test:unit:kv-client]' --case tests::unit_reads_seeded_fixture
```

On Linux, the optional Nix browser shell provides Chromium and Playwright.
The [basket example](../examples/browser/README.md) checks a deliberate
regression and recovery. The [Node service](../examples/service-browser/BUILD.anneal)
example checks that a click survives a page reload.
