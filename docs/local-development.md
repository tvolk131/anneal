# Local development

## Recheck a target on edits

```sh
anneal watch //app:tests
anneal watch --full --interval-ms 1500 --json
```

Watch runs verification immediately, then repeats it on changes to the Git-visible
content snapshot. A fixed scope includes reversions to the original bytes and
does not shrink when the Git diff becomes empty. Edits during verification can
trigger another run. A change and its complete reversal between scans may be
invisible. A failed run leaves the watcher active. Each run uses ordinary
verification history, settings, cache policy and locking. Locks are released
between runs.

The default is one scan per second. Watch reads and hashes files, so increase
the interval on larger repositories. It requires a readable Git workspace
within the freshness limits of 25,000 files and 256 MiB. Ignored files are
outside the snapshot. Use `--max-runs N` to return the last exit status after N
runs. With `--json`, stdout contains one JSON object per run, including errors.
Use Ctrl-C to stop an interactive session.

## Probe a service or run a client

```sh
anneal dev //:db
anneal dev //:db --toolchain python --src check.py --cmd 'python3 -I check.py'
```

The first command waits for the declared service and its dependencies to become
ready, then shuts them down. The second runs a shell command in the same
sandbox once the graph is ready. Use repeated `--src` for workspace-relative
files and `--toolchain` for extra tools. The session timeout includes startup
and defaults to 120 seconds. Override it with `--timeout-ms`.

These disposable sessions use the [service supervisor](services.md) and the
same private sockets or Linux network namespace as a test. Clients run inside
that boundary. There is no host port or background service to manage. A session
does not write a verification verdict. The [browser example](../examples/browser/README.md)
shows how to test a UI with a real Chromium client.

## Investigate a missing input

```sh
anneal sense //:check --json
```

For a sealed `command_test` whose command is a direct Python or Node script,
`sense` instruments one run. For example, `python3 -I check.py` and
`node tests/check.cjs` work. Python also accepts separate `-B`, `-S` and `-u`
flags. Shell operators, quoting, services and other launchers are unsupported.
The probe keeps the declared inputs and isolation, runs uncached and leaves
ordinary test verdicts alone. It can use cached prerequisites.

Review `undeclared_reads` for attempted opens or probes of paths outside
declared inputs. A failed probe can still give useful hints and exits 1.
Check whether a missing file is optional, misspelled or generated before
changing a declaration. `unobserved_inputs` means only that this run saw no
read. Keep inputs needed by other cases, subprocesses or native code.

Python audit hooks and Node API wrappers report a subset of relative paths,
tool basenames and environment **keys**. They omit environment values, command
arguments and raw test logs from the report. The action still captures ordinary
test output locally. Paths and names can contain sensitive data. Review before
sharing. Events come from the script process and can be spoofed or suppressed.
The hooks can affect execution, miss reads and include runtime-internal probes.
The report marks truncation when the event limit is reached. This is advisory
evidence only. Anneal never grants access or changes the build graph based on it.
