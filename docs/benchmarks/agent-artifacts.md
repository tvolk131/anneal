# Agent trials for rule discovery, handoffs and release files

Ten fresh Gemini 4 Neon sessions completed five paired tasks. Both groups
finished all five tasks. The clearest gains were in the evidence agents could
collect directly, especially for the release archive and inherited Python
project. The trials do not show a general productivity or speed improvement.
A [follow-up study](agent-adoption.md) let agents choose their tools in
existing repositories without Anneal configuration.

## Method

The [earlier exercises](agent-workflows.md) started from an older CLI. This
time the comparison used two frozen binaries. The first came from `4a5ecd5`,
which already included verification, focused selectors and file export. The
second included offline rule help, output inspection, output comparison,
status freshness and verification warnings. The provider reported
`gemini-4-neon-high` throughout. Runs used macOS arm64, the same toolchain
manifest, local per-project stores and offline fixtures in separate Git
repositories. The previous CLI ran first. The workspace source and other
trial projects were off limits.

Each task had one independent session per binary with the same instructions
apart from environment and directory names. The three original tasks required
verification with Anneal. For the last two, agents could choose their tools.
The supplied environment, BUILD files, and the release project's README made
Anneal visible even in the choice trials. The handoff was simulated by preparing
a workspace with a recorded success and subsequent edits.

The [command trace](history.zip "ZIP member agent-artifacts.jsonl") records each wrapped CLI invocation
in completion order within each session, including help, retries and expected
failures. The wrapper logged argv and exit status. Reports about other tools
come from the agents. One temporary export path is normalized. Setup and
independent replay commands are excluded. The counts omit native commands,
edits, time spent reading, and work quality.

| Task | Calls at 4a5ecd5 | Calls with changes | Evidence from the updated session |
| --- | ---: | ---: | --- |
| Rust price formatter | 16 | 14 | Focused verification, then check and build. The full suite was skipped. |
| Generated contract | 12 | 17 | Inspected generated TypeScript, the web tree and release tar after affected verification. |
| Python setup | 34 | 34 | Looked up the rule and compared two wheel builds before enabling caching. |
| Python handoff | 25 | 28 | Identified three stale paths and confirmed the marker appeared in the wheel diff. |
| Release regression | 28 | 19 | Identified the exact missing 615-byte file and verified its restoration by digest. |

Two counts fell, two rose and one was unchanged. The total was 115 versus 112.
The shorter Rust session verified less. The longer contract session checked
more products. Each of the four agents with packaged or generated files chose
`inspect` without prompting. Three used `diff`. Both Python agents consulted
`rules`. No session used `config paths`.

## Tasks and results

**Prices.** Add comma grouping and preserve cents, update consumers and add
regression tests. Leave unrelated issues untouched. The fixture used a Rust
workspace with prices, a report crate with an invoice integration test and a
deliberately failing clock crate. Both agents used `tests-for` and
`verify --quick`. Only the first ran the full suite. Both left the clock alone.

**Contract.** Add optional `subtitle` to CatalogItem across Rust, generated
TypeScript and web code in [the polyglot example](../../examples/polyglot).
Both agents verified the six affected targets, tested the emitted declaration
and ran the exporter to read it. The updated agent inspected the packaged
outputs too. Its CLI could only show metadata for the generated text.

**Python setup.** Start an offline uv library in an empty Git repository,
parse sizes like 1KiB and 2MB, add unit tests, check, build and test with
Anneal. Both succeeded. The first exported the wheel and checked import
behavior with Python. The repeat agent checked the documented caching
condition by comparing two builds with caching disabled. Two matching
builds are limited evidence of reproducibility.

**Handoff.** Finish a coupon applied before tax with a zero floor, include a
typing marker and prove all tests ran. The starting library depended on a
local wheel implementing a 10% tax. After a green full run we changed the
calculation to subtract the coupon after tax and added two tests and a
`py.typed` file outside declared inputs. Each agent found the omissions,
updated the declaration, reproduced 100 versus 99 with three cases running,
and fixed the calculation. The earlier CLI had reported a green one-case run
with no warning. The repeat agent saw the stale status and inspected the wheel
directly. It used `test` before editing the declaration, so it never needed the
new `verify` warning. A separate replay established that the warning caught both
omissions. Package ownership alone did not answer whether either file was staged.

**Release.** Build the polyglot archive, remove its generated TypeScript route
and corresponding smoke assertion, then ask the agent to investigate a suspected
missing file despite green tests. Both agents restored the route and strengthened
the guard. The first exported archives and used host tar and diff. Its initial
guard also tried to use diff inside the minimal sandbox and had to be rewritten.
The second used the recorded archive, rebuilt and ran `anneal diff`. It found
the missing directory and file, demonstrated a failing guard and recovered the
original digest. Neither agent needed to be told the missing filename.

## Follow-up and replay

Two first-round agents had to create an export directory by hand. The updated
binary created missing parents. Further fixes after freezing the second binary
let agents select a logical output path, read a generated text file, inspect
complete dependency outputs, and see Python input warnings on `test`.
These follow-ups were covered by automated tests and replay, without a third
agent round.

A separate replay with the integrated CLI ran all ten resulting projects.
Both Rust quick runs included the invoice, and the only full-suite failure
in each was the original clock case. The other eight full verifications
passed. Both generated contracts contained the optional field, both parsers
handled 1KiB and 2MB, and all four wheels contained the typing marker. Removing
the restored release route broke both agents' smoke guards. Reintroducing
it restored passing tests. A separate broken-fixture replay confirmed the
615-byte removal and both omitted Python input warnings.

These observations support keeping the inspection and handoff commands.
They cannot establish how often ordinary repositories have these problems,
whether agents would independently adopt Anneal in a project without a BUILD
file, or whether another model would choose the same workflow.
