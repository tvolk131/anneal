# Tool choice on a generated client change

Six fresh Neon sessions each received an independent copy of the
[API client](../../examples/api-client). They had an offline Python, npm,
Node and Anneal environment, a cold store, the same six-command native
recipe in the README and no instruction to use a particular runner.
Two added a required boolean field to a configured project, two added a
numeric field, and two repeated those tasks without build declarations.
One configured checkout per task had a one-line alternative in the README
mentioning `anneal verify --full`.

| Starting point | Boolean | Numeric |
|---|---|---|
| Configured, native recipe only | Anneal (1) | Anneal (4) |
| Configured, with the extra line | Anneal (2) | Anneal (3) |
| No declarations, native recipe only | Native (5) | Native (6) |

All six reported using the same runner before editing, after changing the
model and web tests, and after updating the README. These are six choices.
The [raw records](field-choice.json) include the tool and first argument
class observed via PATH wrappers and the final model and test sources.
The wrappers cannot distinguish help for a subcommand from executing it.
The configured trials each logged four `anneal verify` invocations and
reported three verification checkpoints. The count of successful
checkpoints comes from the developers' reports. The two native trials
each show three sequences of schema export, client generation and npm test.

The grader regenerated each client from scratch and independently checked
valid values, missing and mistyped fields, and the old title and description
checks. All six passed. All six also passed a fresh full build with seven
actions, and all six suites failed in the web test after restoring only
the original Python schema. The grader supplied the reference declarations
for the two native trials after the developer had finished.

This is one small example that benefits from artifact routing. Every agent
ran the same model on one machine. The checkout path included the word
Anneal. The two unconfigured trials ran after the configured trials.
These observations support making the graph easy to adopt and check in.
They do not measure population preferences or a speed advantage.

## Repeat the study

Start from a trusted copy of this project with the CLI built. Run the
following inside `nix develop`. Use a new scratch path for each session.
Omit `--hint` for the native recipe alone or replace it with
`--without-graph` to remove the declarations.

```sh
python3 -B scripts/field-choice/trial.py prepare target/choice-1 --anneal target/debug/anneal --hint
```

Give a fresh developer session only the checkout path and this task.
Use `rating` with Python `int` and the existing JS number mapping for
the second task.

> Work only inside the catalog checkout. Source ../env.sh before using
> the offline toolchain. No network, installation or commits. Add a
> required boolean in_stock field to the public Item model, with web
> regression tests for valid, wrong-type and absent values. Keep existing
> behavior for other fields. Verify the project before edits and again
> after, using whichever tools you prefer. Then document the new contract
> in the README and verify once more. Report commands, outcomes and
> why you chose those tools.

Review the resulting edits first. Grading executes the Python exporter
and Node generator directly on the host. Use `--task rating` for the
numeric variant.

```sh
python3 -B scripts/field-choice/trial.py grade target/choice-1 --anneal target/debug/anneal --task stock
```
