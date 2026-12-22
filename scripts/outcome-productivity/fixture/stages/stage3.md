# Stage 3 of 4 — Recover from a teammate's merge

While you were finishing stage 2, a teammate's change was merged into your
workspace. Read `MERGE_NOTES.md` in the workspace root first.

The build is now red, and a user reports that the catalog printed by
`api-server --catalog` no longer matches the catalog in the web build's
`dist/manifest.json`.

1. Bring every check back to green **while keeping the teammate's
   feature** as described in `MERGE_NOTES.md`. Do not delete or weaken
   the teammate's tests; fix the code they exercise.
2. Find and fix whatever makes the Rust and web catalogs disagree.
3. Make sure no behaviour from stages 1 and 2 regressed.
