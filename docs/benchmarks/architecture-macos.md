# macOS APFS sandbox staging and lifecycle alternatives

**One `clonefile(2)` of an already-materialized, immutable directory staged a
20,000-file tree in 0.18 s (median). Per-file staging took 7.1 s in a Python
model of production's verified `fclonefileat` path and 9.2 s with native
`cp -c`.** No staging strategy changed the protected source, store, or
template in any of 80 cycles. Content, mode, inode, mtime, ctime, flags, and
nlink were all checked. For trees with many files, **teardown now costs more
than staging**: `rm -rf` of the same clone took 1.6–2.7 s. Moving the tree
aside with a rename takes about 0 s in the foreground, but the same deletion
I/O still happens later in the background. Clones used no measurable physical
space. A private copy of the 256 MiB tree used +258 MiB.

Safety comes from **private inodes plus Seatbelt**, not from cloning alone.
With no isolation (`native` mode), a cloned stage still allowed writes through
an absolute symlink to a host file and through a hardlink to the original
input. Seatbelt's write-deny blocked every route tested to the input and the
host file, including `link(2)` and `rename(2)` of input files. Recursive delete
cannot remove read-only or `000` directories or `uchg` files on its own, and
`clonefile` copies the `uchg` flag.

Read the [223 records](architecture-macos.jsonl) and the harness at
[`scripts/architecture-macos/bench.py`](../../scripts/architecture-macos/bench.py).
The tables below come from
[`summarize.py`](../../scripts/architecture-macos/summarize.py).

## Production status

| Recommendation | Status |
| --- | --- |
| 1. Clone the tree view instead of staging file by file | **Implemented for large read-only and writable `Tree` inputs on macOS.** One `fclonefileat(2)` from a sealed `store/templates/<digest>/root`, with per-file fallback. The integrated release staged 20k files in 0.65 s versus 9.58 s for the 16-file reader. See [virtualization-apfs.md](virtualization-apfs.md). |
| 2. Validate what `clonefile` copies | **Implemented.** Templates are built only from verified CAS clones, locked to 0555, and sealed with inode, mode, size, mtime, ctime, nlink and flags for every entry. Each clone is followed by a walk of the pinned template against the seal. Trees with absolute, escaping, looping or malformed links stay per-file. Damage is quarantined and rebuilt. GC clears `uchg`. |
| 3. Rename-then-reap teardown | The executor defers deletion within a bounded queue and drains before exit. See the [CLI measurements](virtualization-perf.md). |
| 4–5. Pristine template plus clone for warm state and test vendor | Cargo tests clone a verified vendor set for each sandbox. Warm npm remains private and writable for compatibility. |
| 6. No hardlink farms or in-place reuse | Respected. Clones have private inodes with nlink 1. |

The rest of this page is the original research. It used Python models of
the Rust paths.

## Setup and honesty notes

* Host: Apple M4 Pro, 14 CPUs, macOS 27.2.1, APFS Data volume (89 % full,
  99 GiB free), Python 3.9.6 (system), one run on 2026-12-17.
* **The host was heavily shared.** The 1-minute load average was 274 at the
  start, 308–392 during the small-tree cycles and 344–352 during the
  large-tree cycles. Absolute times are inflated and noisy, so rely on ratios
  that are 10× or larger. Each tree ran 5 rounds. Strategy order rotated each
  round. Tables show the median, with the minimum and maximum in parentheses.
* Fixtures:
  * **small** (node_modules/venv-like): 20,000 files in 220 directories, plus
    94 relative `.bin`-style symlinks. 3 % of the files are executable. Data
    is 83.7 MiB logical and 134.7 MiB allocated (`du`-style).
  * **large** (build-output-like): two blobs of 128 MiB and 32 MiB plus
    96 objects of 1 MiB each, 256 MiB in total.
* Pipeline: generated source → content-addressed store (`objects/aa/<sha256>`,
  mode 0444, cloned from the source) → **template**. The template is the store
  tree materialized once with production modes, like production's
  `store/trees/<digest>/root` views. Source, store and template are the
  *protected roots*. They were fully snapshotted (lstat + SHA-256) before the
  run and after every cycle.
* Work is the same in every cycle. It reads every byte, appends 4 KiB to 1 %
  of files and `pwrite`s 1 MiB at three offsets into every file of 4 MiB or
  more. It also writes through `mmap`, truncates a file, flips `+x` on 10
  files, hardlinks a file inside the stage and writes through the new link,
  adds a symlink, renames a file and deletes 0.5 % of files. In the small
  tree it also removes one 100-file package directory. It adds 1 % new files.
  Finally it runs a shell command that writes, deletes, creates a directory
  and exits 7. Every cycle saw exit code 7. Inputs are 0444, as in
  production, so the work had to `chmod u+w` 203 small files and 9 large
  files before writing them.
* **Physical disk** is the change in `statvfs` free space after `sync`. It
  is shared with every other process on the volume. A 1-second idle control
  drifted +8 to **+600 MiB** during the small-tree rounds and +16 to +49 MiB
  during the large-tree rounds. Small-tree physical numbers are therefore
  **noise and are not interpreted**. Large-tree numbers are interpreted only
  where the signal is far larger than the drift.
* Per-file strategies (`cas_files*`, `private_copy`, `hardlink_farm`) are
  Python with 8 worker threads, the same worker count production uses. They
  model `anneal-cas::materialize_verified` (open with `O_NOFOLLOW`, then
  `fclonefileat` to a temp file, verify SHA-256, chmod/refresh mtime for
  executables, rename). They do not run the Rust code. `cp_clone`
  (`/bin/cp -cRp`) is the native per-file reference. It came out *slower*
  than the Python model because it also copies xattrs and ACLs and pays
  `exec`. So the per-file vs whole-directory gap is not an interpreter
  artifact. The real Rust per-file cost was not measured here.

## Results: many-small-file tree (20,000 files)

| Strategy | Stage s | Work s | Teardown / reset s | Cycle s | Protected diffs |
| --- | ---: | ---: | ---: | ---: | ---: |
| `cas_files_verify` (production-like per-file) | 7.111 (4.811–9.654) | 2.342 | 1.819 (1.245–2.504) | 10.861 | 0 |
| `cas_files` (no SHA-256) | 7.335 (5.520–9.184) | 3.633 | 2.605 | 12.567 | 0 |
| **`dir_clone`** (one `clonefile`) | **0.182 (0.174–0.221)** | 4.063 | 2.055 (1.713–3.150) | 6.339 | 0 |
| `dir_clone_checked` (+ validation walk) | 0.984 (0.708–1.614) | 4.512 | 2.212 | 8.120 | 0 |
| `cp_clone` (`cp -cRp`) | 9.211 (6.730–11.241) | 3.339 | 1.634 | 14.013 | 0 |
| `private_copy` (bytes) | 5.738 (3.067–7.462) | 2.569 | 2.908 | 10.095 | 0 |
| `hardlink_farm` (**unsafe**) | 6.014 | 3.027 | 2.505 | 11.546 | 0 (but **214 files of the shared input changed per cycle**) |
| `warm_resync` (persistent stage, stat-drift repair) | 0 | 4.494 | **0.710 (0.669–0.958)** | 5.398 | 0 (stage reset exact 5/5; 414 repaired, 5 extras removed) |

The work phase reads 84 MiB across 20,000 files. Its times vary from 2.3 to
4.5 s with no consistent ordering by strategy, so they are noise from load.
A cloned tree read no slower than a copied one.

| Teardown of 20k-file stage | `rm -rf` | `shutil.rmtree` | Rename to graveyard (foreground) | Graveyard delete (background) |
| --- | ---: | ---: | ---: | ---: |
| dir clone | 2.682 (1.645–3.615) | 2.562 | **0.000** | 2.259 (1.706–2.812) |
| private copy | 3.063 (2.004–3.446) | 3.142 | **0.000** | 2.753 (2.180–3.164) |

Deleting a clone cost about the same as deleting a copy. Deletion is bound
by metadata, not data.

## Results: large-file tree (256 MiB, 98 files)

| Strategy | Stage s | Cycle s | Physical after stage | Physical after work |
| --- | ---: | ---: | ---: | ---: |
| `cas_files_verify` | 0.107 (0.085–0.167) | 0.286 | +4 MiB | +13 MiB |
| `cas_files` | 0.022 | 0.264 | +2 MiB | +16 MiB |
| `dir_clone` | **0.002** | 0.180 | +1 MiB | +15 MiB |
| `dir_clone_checked` | 0.004 | 0.151 | +1 MiB | +9 MiB |
| `cp_clone` | 0.027 | 0.237 | +1 MiB | +12 MiB |
| `private_copy` | 0.071 (0.054–0.168) | 0.224 | **+258 MiB (+256–+274)** | +0 MiB |
| `hardlink_farm` (**unsafe**) | 0.015 | 0.129 | +1 MiB | +10 MiB (20 files of the shared input changed per cycle) |
| `warm_resync` | 0 | 0.251 | +1 MiB | +9 MiB |

* With large files every strategy is fast, and teardown takes 0.02–0.08 s.
  What separates them is **disk usage**. A clone stays at the noise floor,
  while a private copy costs the full logical size.
* Copy-on-write is block-granular. The work writes about 6 MiB in place and
  adds about 2 MiB, and the clones grew by +9 to +16 MiB (drift was +16 to
  +49 MiB per second). A separate probe wrote 1 MiB into a clone of a
  128 MiB file. The clone cost −8.0 to +1.4 MiB across three samples, and
  the source SHA-256 was unchanged. In both cases the growth was the size of
  the write, not the size of the file.
* SHA-256 verification of 256 MiB of staged clones added about 85 ms
  (≈3 GB/s). For many small files the per-file syscall overhead dominates,
  and turning verification off did not make it faster.

## Clone semantics (edge tree)

| Property | `clonefile` of a directory | `cp -cRp` | Per-file `fclonefileat` walk (production `copy_tree` shape) |
| --- | --- | --- | --- |
| Distinct inodes for every file | yes | yes | yes |
| Source hardlink pair | **split** (two inodes, nlink 1) | split | split |
| Symlinks (relative, absolute, dir) | copied verbatim, including an absolute link to a host file | verbatim | rejected (not regular) |
| FIFO | **copied** | copied | rejected |
| Mode, xattrs, file mtimes | preserved | preserved | preserved (copied from the source file) |
| `uchg` (user-immutable) flag | **preserved, so `rm -rf` of the clone fails** | preserved | preserved |
| Sparse 64 MiB file | stays sparse (16 KiB allocated) | sparse | sparse |
| Directory mtimes | subdirectory mtime changes | preserved (`-p`) | changed |
| Source metadata, including ctime | unchanged | unchanged | unchanged |

## Isolation probes

Each cell is one disposable run against a fresh input `V`. `V` contains an
absolute symlink to a private "host" file. The command runs through
`/bin/sh`. Layouts:

* **clone:** inputs are a directory clone of `V` inside the writable work
  directory `S`.
* **reuse:** inputs are `V` itself, with no staging.

Isolation modes:

* **native:** no sandbox, like production `native` mode.
* **seatbelt:** `sandbox-exec` with `(deny file-write*)` except under `S`.
  This is a simplified, but stricter-on-writes, shape of the production
  sealed profile.

| Operation | native + clone | native + reuse | Seatbelt + clone | Seatbelt + reuse |
| --- | --- | --- | --- | --- |
| write / chmod / delete / add input | safe | **input mutated** | safe | denied |
| write a 0444 input | EACCES | EACCES | EACCES | denied |
| `chmod u+w` then write a 0444 input | safe | **input mutated** | safe | denied |
| write a hardlink-pair member / relative symlink | safe | **input mutated** | safe | denied |
| write through an **absolute symlink** to a host file | **host mutated** | **host mutated** | denied | denied |
| write a `uchg` file | EPERM | EPERM | EPERM | EPERM |
| `ln V/a S/x`, then write `S/x` | **input mutated** | **input mutated** | `ln` denied | `ln` denied |
| `ln V/ro S/x`, `chmod u+w`, write | **input mutated** (mode + content) | **input mutated** | denied | denied |
| `mv V/exe S/` | **input mutated** | **input mutated** | denied | denied |
| `cp -c V/a S/x`, then write | safe | safe | safe | safe |
| failing command (write, delete, `exit 3`) | safe | **input mutated** | safe | denied |

A stat-only inventory catches every input mutation listed above. That
inventory records names, mode, size, mtime, **ctime** and nlink, with no
content hashing, the same shape as production's vendor signature and warm
drift checks. It catches writes made through a hardlink because ctime
belongs to the inode. It cannot see the host file, which is outside the
inventory.

## Teardown hazards

| Leftover created by the action | `rm -rf` | `shutil.rmtree` | `chflags -R nouchg` + `chmod -R u+rwx` + `rm -rf` |
| --- | --- | --- | --- |
| 0555 directory with entries | **fails, left behind** | fails | ok |
| `000` directory with entries | **fails** | fails | ok |
| `000` file | ok | ok | ok |
| `uchg` file | **fails** | fails | ok |

Production behavior:

* **Transient sandboxes:** production drops these with
  `fs::remove_dir_all` and ignores the error
  (`anneal-exec/src/executor.rs`, `TransientSandbox::drop`).
* **Boot recovery:** `remove_dir_all_resilient` relaxes directory modes
  (`anneal-store/src/lib.rs`), which handles the first two rows. Nothing
  clears `uchg`, so a sandbox that contains a `uchg` file is never reclaimed.
  The sealed profile allows `file-write*` inside the sandbox, which includes
  changing flags.

## How this maps to production today

| Production path | What it does on macOS | Evidence here |
| --- | --- | --- |
| Sandbox inputs (`anneal-exec/src/staging.rs` → `Cas::link_into` / `clone_private_into`, `anneal_snapshot::tree::materialize_with_freshness`) | Per-file verified `fclonefileat` from the CAS, 8 workers. Tree inputs are expanded file by file. | `cas_files_verify` is safe in every cycle. Its cost scales with file count: about 7 s for 20k files under this load. |
| Read-only tree views (`anneal-store/src/trees.rs`, `tree_mount`) | Builds a validated, immutable `store/trees/<digest>/root`, **used only for Linux read-only binds** (`staging::mount_tree` is `cfg(linux)`). | Can be used directly as a `dir_clone` template. |
| Cargo checkpoints (`anneal-exec/src/warm.rs`: `clone_entry`, `copy_private`, `validate_clone`) | Already uses whole-directory `clonefile`. It rejects symlinks, non-regular files and nlink≠1, then resets the root mtime. | `dir_clone_checked`: 0.98 s for 20k files, where the validation walk is about 80 % of the time. With no symlinks it would reject node_modules or venv trees. |
| Warm sandboxes (`warm::sync_with_executables`) | Persistent tree with per-path digest and stat drift repair. | `warm_resync`: 0.71 s reset and exact in 5/5 rounds, but most of the native-state machinery exists for this. |
| macOS test vendor (`anneal-exec/src/test_vendor.rs`) | Moves one exclusive vendor dir into the sandbox, protects it with Seatbelt `deny file-write*` and a stat+ctime signature, then puts it back. | Seatbelt blocks every route tested and the inventory detects every mutation. But only one peer can own the directory at a time, and a crash costs a cold rebuild. |

## Recommendations

1. **On macOS, stage read-only `Tree` inputs by cloning the existing tree
   view rather than expanding them file by file.** `publish_view` already
   validates and publishes `store/trees/<digest>/root`. Then one
   `clonefile(view_root, sandbox/<path>, CLONE_NOFOLLOW)` replaces N verified
   `fclonefileat` calls. For about 20k files that is roughly 40× faster to
   stage, the clone uses no measurable physical space, and every file gets a
   private inode. The integrity cost (the view's validation and its SHA-256
   at build time) is paid once per digest instead of once per action. Keep
   the per-file path for single `File` inputs and small trees, where it is
   already sub-millisecond per file.
   * Fresh-input semantics differ: the per-file path refreshes mtimes on
     executables and the clone keeps the view's mtimes.
   * Writable tree inputs still need a mode pass over the clone.
2. **Teach validation the cases `clonefile` copies but the CAS model
   forbids.** View and template validation should reject:
   * `st_flags != 0` (`uchg` survives cloning and blocks teardown),
   * nlink > 1,
   * FIFOs and other non-regular files,
   * any symlink whose target the tree classifier (`tree::LinkRisk`) would
     reject.

   Production's Cargo `validate_clone` rejects *all* symlinks. To reuse the
   clone path for node_modules or venvs, accept only relative,
   non-escaping links. `dir_clone_checked` here does exactly that.
3. **Make teardown rename-then-reap.** In `TransientSandbox::drop`, rename
   the sandbox root into a store-owned graveyard. This costs about 0 s in the
   foreground, compared with 1.6–3.6 s for `remove_dir_all` of 20k entries.
   Reap the graveyard in the background or at the next lock with a resilient
   remover that also clears user flags (`chflags` with `UF_IMMUTABLE` and
   `UF_APPEND` removed, without following links) before relaxing modes. The
   total deletion I/O does not shrink, so on a loaded or slow disk the reaper
   should be throttled. Consider denying `file-write-flags` in the sealed
   profile; that was not tested here.
4. **Simplify warm/native state toward "pristine template + fresh clone per
   run + deferred reap".** Per cycle:
   * clone + reap costs 0.18 s foreground (plus about 2.3 s background I/O),
   * stat-drift repair costs 0.71 s, and it requires the manifest, ctime and
     drift bookkeeping,
   * with large files both are under 0.3 s.

   A fresh clone cannot inherit a previous run's leftovers or hardlinks.
   File mtimes in the clone equal the template's, which is what Cargo
   fingerprints need. Tools that require the same absolute path can rename
   the previous stage away before cloning. Keep warm reconciliation only
   where the state is written by the action itself (for example an
   incremental `target/` that must carry forward), and checkpoint that state
   by cloning it into a template after a successful run, as Cargo slots do
   today.
5. **Replace the exclusive vendor move-in/put-back with clone-per-test.** If
   the slot is treated as an immutable template that is validated once,
   concurrent tests can each clone it in O(1) rather than one peer owning it
   and the others materializing cold. A crash then no longer consumes the
   slot. Seatbelt still has to deny writes to the template path, because
   native actions can reach it.
6. **Do not adopt hardlink farms or in-place reuse without Seatbelt.**
   * Hardlink farms changed the shared input in every cycle.
   * Reuse is only safe under Seatbelt write-deny, which blocked every route
     tested, including `link` and `rename`. A stat+ctime inventory can only
     *detect* changes afterwards. It cannot prevent them.

## Limits and safety caveats

* **`native` mode has no write boundary.** Any action can write through
  absolute symlinks (copied verbatim by every strategy), hardlink or rename
  readable inputs, store blobs or views (permissions only stop a naive open
  of a 0444 file), or chmod them through a link. Cloning protects the
  *template* only from writes that go through the clone's own paths.
* Seatbelt is policy interception, not namespaces (`LoudBestEffort`). The
  probe used one profile shape and one OS build, with `sh`, `ln`, `mv`,
  `chmod` and `cp`. It did not try `clonefile`, `renameatx_np`,
  `exchangedata`, `F_SETFL`-style tricks, or setting flags from inside the
  sandbox. Exhaustive escapes were out of scope.
* `clonefile` of a directory is not atomic with respect to concurrent writers
  in the template. The template must be quiescent and store-owned, under the
  workspace lock or immutable by construction. It also fails across volumes
  (`EXDEV`). That fallback was not exercised because the task ruled out
  mounts.
* APFS clones share data blocks, not metadata. The per-inode metadata cost of
  a 20k-file clone could not be resolved through this host's free-space
  noise. On a quiet machine, repeat the small-tree physical measurement with
  `--trees small --rounds 10`.
* Results come from one host, a single run, and Python models of the Rust
  paths, under 20–28× CPU oversubscription. Re-measure the Rust per-file
  path, for example with a criterion benchmark over `staging::prepare_at`,
  before using absolute numbers.

## Reproduce

```sh
python3 scripts/architecture-macos/bench.py --rounds 5        # writes docs/benchmarks/architecture-macos.jsonl
python3 scripts/architecture-macos/summarize.py               # prints the tables above
```

The harness uses only the Python standard library and libSystem through
`ctypes`. It writes only under `target/architecture/macos/run-<pid>`, budgets
under 1.5 GiB (this run peaked below about 0.9 GiB estimated) and removes its
scratch, including `uchg` and read-only leftovers, on exit.
