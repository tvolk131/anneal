# Sandbox failure diagnostics

> **Status:** Current behavior, December 17, 2026. Advisory only. The boundary
> itself is defined by the [sealed sandbox contract](sandbox-contract.md).

When a sealed or permeable action fails, Anneal reads the bounded output the
tool already printed and asks one question: does the output point at the
sandbox boundary? If it does, the failure report names the likely cause, quotes
the line that shows it, and suggests a change to the target's declaration. If it
does not, the failure is an ordinary tool error and no sandbox hint is added.

Anneal never widens a sandbox in response. Every suggestion is an edit the
author makes in a `BUILD` file or toolchain declaration.

## Where findings appear

| Surface | Form |
|---|---|
| `anneal build` text (non-test actions) | A `hint: sealed action failed under ...` block after the failure output, one line per finding with its `evidence:` |
| `anneal verify` text | `hint:` lines under the failed action, including test actions |
| `--json` action rows | Entries in `diagnostics` with `code`, `kind`, `confidence`, `subject`, `message`, `evidence`, and `workspace_file`/`file` when the path maps into the workspace |
| `anneal sense --json` | `failure_findings` with the same shape, plus `input_writes` |

Native actions get no findings: nothing isolates them.

## Categories

| `code` | Meaning | Typical evidence |
|---|---|---|
| `possible_undeclared_input` | A relative path in the action tree that is neither a declared input nor an output | `cat: data/x: No such file or directory`, `ENOENT: ..., open 'data/x'`, `FileNotFoundError: ... '/work/data/x'` |
| `sandbox_inaccessible_input` | A host path, a sibling-package path, or a refused open with no path | `cat: /etc/hosts: ...`, `PermissionError: [Errno 1] Operation not permitted: '/Users/...'` |
| `sandbox_missing_executable` | A program is not on the sandbox `PATH`, is outside the sandbox, or is present but not runnable (exit 126) | `sh: 1: protoc: not found`, `bash: jq: command not found`, `env: 'node': ...`, `spawn tsc ENOENT`, ``linker `cc` not found``, ``could not execute process `...` `` |
| `sandbox_missing_library` | The dynamic loader could not open a shared library | `error while loading shared libraries: libssl.so.3: cannot open shared object file`, `dyld[..]: Library not loaded: ...` with its `Reason:` line |
| `sandbox_network_denied` | Name resolution or a connection failed while network was denied | `Could not resolve host`, `Temporary failure in name resolution`, `nodename nor servname provided`, `getaddrinfo ENOTFOUND/EAI_AGAIN`, `Network is unreachable` |
| `sandbox_read_only_write` | A write to a declared input, a toolchain root, or a path outside `$HOME`/`$TMPDIR` and the action tree | `cannot create config.json: Read-only file system`, `EACCES: permission denied, open 'config.json'` on a declared input |

The suggestion always names the target label (for example `//app:check`) and,
when the path maps into the checkout, its workspace path (`app/data/x`).

## Confidence

Findings say `likely` or `possible`, never certain. The classifier sees text,
not the kernel's decision, and the same errno string can come from a typo, a
missing host file, or the sandbox.

- A relative path that is not declared is `possible` (a typo prints the same
  error). It becomes `likely` when the file exists in the checkout, or when
  `anneal sense` observed the script reading it.
- A host path is `likely` on Linux only if it exists on the host (bubblewrap
  does not mount it), and `likely` on macOS when Seatbelt refused it with
  `Operation not permitted`. A host path that does not exist anywhere stays
  `possible`, and the message says so.
- A missing program is `likely` unless a declared toolchain's bin directory
  contains it; then the program's interpreter (`#!` line or ELF loader) is the
  more probable gap and the finding is `possible`.
- Network findings appear only for sealed actions without the network
  capability. With network allowed, a lookup failure is the network's problem.
- A permission marker with no path is `possible` and is dropped when another
  finding names a path.

## Platform differences

| Mistake | Linux (bubblewrap) | macOS (Seatbelt) |
|---|---|---|
| Undeclared file in the package | `ENOENT`, path under `/work` or relative | `ENOENT`, path under the store's `sandboxes/<name>/` or relative |
| Host file | `ENOENT` (not mounted) | `EPERM` (`Operation not permitted`) |
| Write to a declared input | `EROFS` (read-only bind) | `EACCES` (read-only file mode on the clone) |
| Write outside the sandbox | `EROFS` or `ENOENT` | `EPERM` |
| Network | `Temporary failure in name resolution`, `Network is unreachable` | `nodename nor servname provided`, bare `EPERM` on `bind`, `listen` or `connect` |
| Host library | `cannot open shared object file` | `dyld ... (file system sandbox blocked open())` |

Paths are mapped back to the workspace: `/work` on Linux, the prepared sandbox
root on macOS (or, when the root is gone, the `sandboxes/<name>/` segment of the
store layout). Private `HOME`/`TMPDIR` paths are never reported as inputs.

Darwin's `xcrun` shims print `couldn't create cache file ... xcrun_db ...
(errno=Operation not permitted)` on every launch under Seatbelt. That line is
ignored: it is a denied write, but it is not why the tool failed.

## Integration with `anneal sense`

For a direct Python or Node script test, a missing-input message ends with
``anneal sense //pkg:target` lists the files the script reads.`` When the
observed script fails, `sense` classifies the same output, upgrades a missing
input it saw being read to `likely` (adding an `observed:` evidence line), and
lists `input_writes`: observed writes to read-only declared inputs. Observation
lines are removed before classification.

## What is deliberately not collected

- No host system logs. macOS records Seatbelt denials in the unified log and
  Linux may record AppArmor or seccomp events, but Anneal does not read either.
- No tracing (`strace`, `dtruss`, `fs_usage`) and no file contents. `anneal
  sense` is the explicit, opt-in observation path.
- Evidence is a few bounded lines of the tool's own output, with
  `scheme://user:token@` credentials replaced by `***`. Environment values are
  never included.
- The only host probe is a metadata lookup of an absolute path the tool itself
  printed, used to tell "not mounted" from "does not exist".

Sandbox setup failures (a missing or unusable `bwrap`, user namespaces disabled)
are reported before the action runs by `BubblewrapNotFound` /
`BubblewrapProbeFailed` and `anneal doctor`, not by this classifier.

## Implementation

The classifier is `anneal_exec::failure_diagnosis`
(`crates/anneal-exec/src/process/diagnosis.rs`), used by the executor for
`failure_output` text and by `crates/anneal-cli/src/diagnostics/sandbox.rs` for
JSON rows. Fixtures in `process/diagnosis/tests.rs` are real macOS Seatbelt
output, standard Linux tool output, and recorded benchmark failures;
`crates/anneal-cli/tests/confidence_diagnostics.rs` exercises the real sandbox
on the host platform.
