---
name: anneal
description: Adopt or work with Anneal in repositories using BUILD, BUILD.anneal or anneal.toml. Use when selecting tests, verifying edits, routing generated files, configuring rules, or diagnosing an Anneal build.
---

# Anneal

Run `anneal describe` and `anneal plan --json` from the workspace root. Without declared targets these can suggest native commands. Inspect them before running anything on the host. Use `anneal rules KIND --examples` for the installed rule schema.

- **Adopting a repository.** Preview `anneal init --json --only DIR` and `anneal toolchain status`. Review inferred generator routes before applying changes. Compare proposed targets with the actual CI suites. Use `anneal audit` to find likely gaps and confirm them against project scripts. Preserve behavioral tests, including those outside the edited package.
- **Generation.** Commit authoritative inputs, lockfiles and generators. Never commit reproducible generated outputs. Wire producers to consumers through `deps` or `data`, omit generated paths from `srcs`, and use `anneal setup` for ignored editor copies. Preserve local edits. Plan migrations of existing tracked copies explicitly.
- **Verification.** Use `anneal verify --quick` during edits and `anneal verify --json` before handoff. Use `--base REF` for a branch or `--full` for a clean checkout. Check scope, `ok`, `complete`, missing cases and advisory suites. For suspicious passes, inspect `anneal coverage --gaps` and `anneal why-not //pkg:suite`. Confirm behavior with a failing test before the fix. Report what ran and what remains. A successful retry covers only the retried steps.
- **Trust.** Never use `verify --with-native` or `setup --install` on untrusted code. They execute outside the sandbox with the caller's permissions. A required pending host check prevents a complete pass. Prefer graph actions and `[[verify.required]]` for managed suites.

Use `anneal guide TOPIC` to read only the relevant workflow. Topics include `adoption`, `development`, `verification`, `generated-files`, `language-recipes`, `worktrees`, `performance`, `troubleshooting` and `anti-patterns`. Search with `anneal guide --search QUERY`.
