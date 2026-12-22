# Do agents choose Anneal in an existing repository?

All six agents verified their edits with the project's native tools. Two
looked at Anneal. Both ran `anneal --help` and `anneal describe`, saw no
targets and switched to the native runner. No agent ran `init`, generated a
BUILD file or used Anneal to execute a project test.

| Project | Anneal available on PATH | Also listed among available tools | Independent native replay |
| --- | --- | --- | --- |
| ripgrep | Cargo | Anneal help and describe, then Cargo | Both workspace suites passed, including 305 CLI integration tests each |
| Click | pytest | pytest | 738 and 739 passed respectively, each with 22 skips and one expected failure |
| Vue core | pnpm test-unit | Anneal help and describe, then pnpm exec vitest | Both passed 467 tests in 36 files across shared, compiler-ssr and server-renderer |

The Click agent given the tools list explicitly cited the working pytest
setup and lack of Anneal configuration. Neither of the other two agents
who saw the list reached the point of testing compatibility. The setup
issues below were found independently and cannot explain their decisions.

The [earlier trials](agent-artifacts.md) showed that agents could make good
use of a configured workspace. These sessions suggest a different first-use
question. Can Anneal offer useful information about an edit before the user
has to decide whether to add build configuration? A useful next experiment
would compare the same edits with read-only test suggestions based on the
project's own commands. Count whether agents run a relevant suggested test
and whether it catches a seeded regression. A help lookup alone is weak
evidence of adoption.

The [repeat with native suggestions](agent-native.md) includes independent
checks of which recommended commands caught seeded regressions.

## Design

Six fresh Gemini 4 Neon sessions (provider reported `gemini-4-neon-high`)
used the same frozen CLI at `9e3b104` on macOS arm64. Each session worked
in its own disposable Git repository, with no Anneal configuration or
prior verification history. Each pair started with identical tracked
trees. Sessions began in the Anneal parent project's environment, then
changed to the assigned directory and sourced a common setup script. This
may have cued the tool even when the prompt omitted it.

Agents were asked to choose their tools, work offline, avoid installs,
commits and other checkouts, and report commands, results and friction.
One session per project also received an available-tools sentence with
Anneal described as a build and test runner, between the first and last
native tools. The lists were Cargo, Anneal, rustfmt and Git for ripgrep,
pytest, Anneal, uv and Git for Click, and pnpm, Anneal, Vitest and Git for
Vue. Tool availability was identical in both conditions.

The [trace](history.zip "ZIP member agent-adoption.jsonl") records completed calls through PATH
wrappers in completion order within each session. Each row retains the
tool, first argument (null if absent) and exit code. Wrappers covered
anneal, cargo, pytest, python3, uv, node, pnpm, npm and npx. Direct paths,
shell builtins, nested native invocations and interruptions can bypass
the trace. It excludes fixture preparation, replays and manual controls.
Reports and working tree checks supplement the log.

These are small, scoped edits with warm dependencies and one observation
per condition and project. The experiment measures tool choice under
those conditions. It cannot estimate adoption rates, time savings or the
effect of the follow-up changes.

## Repeating the tasks

Extract GitHub tag archives into fresh repositories, strip the top directory
and commit the extracted tree locally. Prime dependencies before the offline
sessions. Keep the frozen CLI on PATH with a local store and the Nix
toolchain manifest available to Anneal. Give each agent the task below
followed by “Choose whatever tools and workflow you prefer.”

| Repository and tag | Files | Git tree of extracted archive |
| --- | ---: | --- |
| [BurntSushi/ripgrep 14.1.1](https://github.com/BurntSushi/ripgrep/tree/14.1.1) | 213 | `d7a1d4d108598ad6e23d82a180c71541b221d32c` |
| [pallets/click 8.2.1](https://github.com/pallets/click/tree/8.2.1) | 143 | `9d603ea306b13bd10ef094a845b3bbb16f520bc7` |
| [vuejs/core v3.5.13](https://github.com/vuejs/core/tree/v3.5.13) | 700 | `62e0fbca5546fc9d93ad6f8c61cab773d2c67d16` |

**ripgrep** used Cargo 1.99 with `cargo fetch --locked` before the sessions.
The initial `cargo test --offline --locked --test integration file_type`
passed seven cases.

> Add built-in file types for Typst (`*.typ`) and Just (justfile, Justfile,
> .justfile and `*.just`). Preserve existing types. Add regression coverage for
> matching and CLI behavior including negative cases, and verify your change.

**Click** used uv 0.11.16, Python 3.13.13 and pytest 8.3.5. Run
`uv sync --locked --only-group tests --no-install-project` and set
`PYTHONPATH` to the checkout's src directory with the virtual environment
on PATH. The initial basic and info dictionary suites passed 81 tests.

> Extend default click.DateTime parsing to also accept ISO-style dates with
> hours and minutes but no seconds, using either T or space. Keep date-only,
> second-precision, and explicitly provided formats working as before. Cover
> help, invalid input, and successful conversions with tests, update relevant
> documentation and verify your change.

**Vue** used Node 22.22.3, pnpm 9.12.3 and Vitest 2.1.1. Install with
`pnpm install --frozen-lockfile --ignore-scripts --package-import-method=copy`
using the primed store. The initial server-renderer ssrRenderAttrs suite
passed 21 tests.

> Fix server-side rendering of the standard video playsinline HTML boolean
> attribute, including the playsInline property spelling. Render the bare
> attribute for true or empty string and omit it for false or null. Preserve
> ordinary nonboolean attributes. Add focused regression tests including
> renderer and compiler behavior and verify your change.

## Separate onboarding checks

A third checkout per project was used to try `anneal init --dry-run`,
`anneal init`, `anneal describe` and `anneal doctor`. These checks used
Anneal's own dependency fetchers, including network access for pinned
downloads. The following changes and replays came after freezing the
agents' binary. Empty, workspace-wide `describe` now suggests a read-only
setup preview.

**ripgrep** generated a Cargo target. With a local store, Cargo on macOS
discovered the host checkout's Cargo config above the sandbox, failing
metadata analysis. Hiding that config exposed a second issue. One of the
298 CLI cases detected the enclosing Git repository and applied ignore
rules unexpectedly. Hiding ancestor Git markers too let all 298 pass,
along with all 137 original ignore unit tests. Applying the listed-tools
agent's patch to the control and running `anneal test //:ripgrep` then
reported 1,116 cases, three skipped and zero failed. The separate
`anneal check` still failed. Native `cargo check --workspace --all-targets`
reproduced E0554 because the globset benchmark uses nightly Rust.

**Click** had a registry-backed uv lockfile. The frozen CLI explained the
unsupported registry but finished with “init ok” after writing only
`anneal.toml`. Replaying with the updated CLI reported no new BUILD targets
and explained the local wheel requirement. The project still needs its own
test runner with this lockfile.

**Vue** generated a pnpm target. Targeted doctor passed with the default
Nix toolchain. After 735 executed actions the offline install failed trying
to switch from pnpm 11.1.2 to the project's pinned 9.12.3. Targeted doctor
now reports both versions before any build when it can identify the
installed package from metadata. This remains advisory. A control using
the same Node toolchain with pnpm 9.12.3 cleared the warning and passed
`anneal check`, including the offline install and TypeScript check. The
control used an explicit toolchain manifest and left Vue's pin intact.
