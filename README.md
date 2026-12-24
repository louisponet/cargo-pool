<img src="assets/icon.svg" width="64" height="64" alt="">

# cargo-pool

Share warm cargo `target/` directories between git worktrees, so a fresh worktree
(e.g. one an agent just created) doesn't build the whole dependency graph from scratch.

## How it works

- Every repository (keyed by its git common dir) gets a pool of **slots** in
  `<pool-directory>/<repo>-<hash>/slots/<n>/target`. The default pool directory is
  `~/.cache/cargo-pool`.
- cargo-pool attaches the cargo workspace at the worktree's top level. A repository with no
  `Cargo.toml` at its top level is treated as a monorepo: every directory one level down
  that holds a `Cargo.toml` is a workspace with its own `target` and its own pool
  (`<repo>-<dir>-<hash>`), because slots of different workspaces build different crates.
  `attach`, `detach`, `status`, `stats` and `gc` act on the workspace you run them in, or on
  every workspace when you run them at the top level. The first cargo command of a deferred
  worktree leases a slot for the workspace it runs in, so run cargo inside the workspace
  directory, not with `--manifest-path` from the top level.
- `cargo-pool attach` replaces a worktree's `target` with a symlink to a slot. Each slot
  is leased to one worktree at a time, so parallel agents never block on each other's
  cargo build lock. The main checkout uses the same rules. Existing build artifacts are
  moved into a new slot, with a copy across filesystems only if it fits below the disk
  limit. Explicit `attach` refuses while a build is running. A deferred worktree's first
  cargo command waits for it. Detach to make the slot available for reuse.
- Worktrees created through the hook take a slot only on their first cargo command, so
  worktrees that never build hold none. Cargo asks the compiler for its version
  (`rustc -vV`, through the rustc wrapper) before it touches the target dir, and the slot is
  leased and linked then. Without the rustc wrapper installed, the hook attaches right away.
- A free slot is picked across all configured pool directories by the commit it was
  last built at: the closest to the new worktree's `HEAD` wins. Directories at or above
  `maxDiskPercent` are excluded from reuse. New slots use the directory with the most
  available bytes. Existing attachments stay in their current directory.
- If no slot is free, a new, empty one is created. It's **seeded** on the worktree's first
  cargo command, by copying the closest existing target dir (another slot or the main
  checkout's `target/`); that first command waits for the copy. The copy holds the source's
  build lock, so it never copies a half-written build. The `incremental/` caches are left
  out: they're often most of the bytes, and only speed up the first rebuild of a crate
  edited after seeding. On non-CoW filesystems (such as ext4), seeding copies only the
  active cargo profile (e.g. `debug`), and additional profiles (such as `--release` or a
  custom `--profile`) are seeded or hydrated on demand when first used. Without the rustc
  wrapper installed, new slots stay empty. There is no limit on the number of slots: disk
  usage is the only limit.
- **Pruning by Cargo.lock**: cargo never deletes artifacts of dependency versions it no longer
  uses, so slots only grow. cargo-pool drops every build unit that the slot's worktree can't
  use at its current `Cargo.lock` and toolchain: units built from a crate version or git
  revision the lock doesn't contain, units built by another toolchain, unfinished units, and
  everything depending on them. It handles both cargo's classic target layout and the new
  build-dir layout. A seed copies only the units the new worktree can use. A slot is pruned in
  place when a worktree takes it over, and after each build once its worktree's `Cargo.lock` or
  toolchain has changed. It never runs during a build. If a deleted unit was needed after all,
  cargo rebuilds it.
- **Global shared dependency cache**: after each build that compiled external crates (and when
  adopting an existing `target/`), cargo-pool harvests finished external registry and git
  dependency units into `<pool-directory>/shared/` (excluding any unit whose inputs reference
  the checkout or its `.git/` metadata, tracking compiled `.rmeta`/`.rlib` SVH hashes so units
  with worktree-dependent `OUT_DIR` SVHs never mix incompatible dependency ABIs, leaving 1% disk
  headroom below `maxDiskPercent`, and avoiding cross-disk duplicates on non-CoW filesystems). Any new worktree, monorepo
  workspace, or separate repository whose `Cargo.lock` and toolchain match hydrates missing
  dependency units from `shared/` in parallel using copy-on-write reflinks when available
  (`FICLONE` on btrfs/XFS, falling back to `copy_file_range` on ext4, where hydration is
  scoped to the active cargo profile on demand). This also warms new worktrees when all of a
  repo's slots are busy building, and propagates newly built profiles (including `--release`
  and custom `[profile.<name>]` profiles) or upgraded dependencies to other idle worktrees on
  their next cargo command.
- **Disk limit**: if a disk holding a pool directory is above `maxDiskPercent` (default 90%),
  cargo-pool frees space on that filesystem, across all repos' pools and configured
  directories, until usage is back under the limit. This happens on every attach, on every pooled build (with the rustc wrapper
  installed, see below) and on `gc`, for the disks of all configured directories, not only the
  one being written to: new slots go to the disk with the most room, so a full disk might
  otherwise never see another build. Space is reclaimed in order: unheld (and expired idle-held)
  slots' `incremental/` caches, active held slots' inactive (older) `incremental/` caches, excess
  free or expired idle-held slots (keeping the newest warm reserve per pool), active held slots'
  active (newest) `incremental/` caches, least recently used entries from the global shared
  dependency cache, and finally remaining slots (whether or not a worktree holds them). A slot
  counts as used when something is compiled into it or it is released. A worktree whose slot is
  deleted or released for idleness loses its `target` link and gets a new slot on its next cargo
  command. Slots with a build running, seeding, or pending attach are never touched. Once
  attached, the main checkout's slot follows the same eviction rules.
  A new slot is only seeded if the copy fits under the limit (with reflinks counted as 0
  extra bytes on CoW filesystems). Making room for it deletes
  incremental caches, excess free slots, shared dependency units, and remaining unheld (or expired
  idle-held) slots; if that isn't enough,
  nothing is deleted and the slot falls back to hydrating from `shared/` (narrowing to the
  active profile if needed) or starts empty.
- Leases end on their own when the worktree is deleted (`git worktree remove`), explicitly with
  `cargo-pool detach`, or when idle past `cargo pool gc --detach-idle-days <D>` /
  `cargo-pool.idleLeaseDays`. An idle-released slot returns to the free pool with its warm
  artifacts intact, and its worktree's deferred attach marker is restored so the next cargo
  command re-attaches transparently. When `idleLeaseDays` is set and no free slot is available,
  `attach` reuses the least recently active expired idle slot instead of seeding a redundant one.
- `/target` is added to `.git/info/exclude`, because `target/` patterns in `.gitignore`
  don't match symlinks.

Cargo hashes path dependencies relative to the workspace root, so third-party crates are
reused as-is across worktrees at different paths (unless the repo's config depends on the
checkout path, see below).

### As if the changes were made in the old checkout

A fresh checkout gives every file a new mtime, which would make cargo rebuild every
workspace crate. To avoid that, cargo-pool snapshots each slot's worktree after every build
into it: size, mtime and content hash of every file, plus the mtime and entry list of every
directory (for `rerun-if-changed=<dir>`). The rustc wrapper starts a background process
that waits for cargo's build lock to be released, then takes the snapshot.

When the slot is attached to a new worktree, files and directories whose content matches
the snapshot get their recorded mtime back. Cargo then sees exactly what it saw after the
last build: only the files that actually differ count as changes. Copying exact
(content, mtime) pairs inherits cargo's own correctness, including edits made during a
build. Files that differ get the current time instead: a worktree that had a slot before can
hold files older than the slot's last build, which cargo would take for built. A snapshot is
only used if nothing has been compiled into the slot since it was taken; otherwise every file
gets the current time and you get the normal rebuild. Disable it with
`cargo-pool.backdate = false`.

On attach or on-demand profile seed, cargo-pool also deletes the binaries and libraries in the
profile dirs, such as `target/release/<bin>`. They are the previous worktree's, and running one
without a build would run its code. The next `cargo build` links them again from `deps/` without
compiling.

It also resets build units whose recorded inputs are another checkout's
git metadata, e.g. `git_version!()` tracking `.git/worktrees/<other>/HEAD`. Those would
otherwise stay fresh and keep embedding the other checkout's commit.

Measured on a 1,316-crate workspace: 150 s from scratch; a new worktree on a pooled slot
builds in under a second with no edits, or in about a second plus the edited crates.

## Install

```sh
curl -sSf https://raw.githubusercontent.com/louisponet/cargo-pool/main/install.sh | sh
```

That runs `cargo install --git https://github.com/louisponet/cargo-pool` followed by
`cargo pool install`, which sets up two things:

- **The worktree hook.** Git runs `post-checkout` on `git worktree add`, so every tool
  that creates worktrees (T3, Claude Code, plain git) gets a pooled target dir. If your git
  supports config-based hooks (2.54+), this is a single entry in `~/.gitconfig` that covers
  every repository, including ones cloned later, and runs alongside each repository's own
  `.git/hooks` (git-lfs and similar keep working):

  ```ini
  [hook "cargo-pool"]
  	event = post-checkout
  	command = "f=\"/home/you/.cargo/bin/cargo-pool\"; [ -x \"$f\" ] || exit 0; exec \"$f\" post-checkout"
  ```

  On older git it falls back to appending a guarded block to the current repository's
  `.git/hooks/post-checkout`; run `cargo pool install-hook` in each other repo too. The hook
  never fails the checkout and ignores repos without a `Cargo.toml` at the top level or one
  level down.
- **The rustc wrapper** (`build.rustc-wrapper` in `~/.cargo/config.toml`, via a small shim
  script), which checks
  disk usage on every pooled build. Cargo runs every compiler call through `cargo-pool`.
  Builds that don't write into a pooled target dir pass straight through to the compiler.
  For pooled builds, `cargo-pool` checks disk usage before handing off; if usage is over the
  limit, a single compiler process runs the cleanup, at most once a minute. The slot being
  built is never deleted, because cargo holds its build lock. Skip it with
  `| sh -s -- --no-wrapper`.

The wrapper also caps compilers machine-wide. Each cargo invocation runs up to one compiler
per CPU, so two concurrent builds oversubscribe the CPUs twice over. Every compile first
takes one of `cargo-pool.jobs` slots (default: the CPU count) and holds it until the compiler
exits, so concurrent builds share the CPUs instead. A killed build releases its slots, and a
daemon the compiler starts, such as an sccache server, doesn't keep one. A compile nested in
another, such as a proc macro building a crate, uses its parent's slot. The cap counts
compiler processes, not the codegen threads inside them or C compilers run by build scripts.
The slots are lock files in `~/.cache/cargo-pool-jobs`. After waiting 30 seconds, a compiler
says so on the terminal, and `lslocks` shows who holds them. Set `cargo-pool.jobs` to 0 to
turn the cap off.

A `RUSTC_WRAPPER` env var overrides the config entry. To keep using sccache, set
`CARGO_POOL_RUSTC_WRAPPER=sccache` instead and `cargo-pool` runs the compiler through it.

Worktrees that already exist aren't attached by the hook; run `cargo pool attach` inside
them, including the main checkout. Stray files such as logs and rust-analyzer output are
preserved when attaching and seeding. If a name conflicts, the old slot file is kept beside
it with a `.cargo-pool-saved-<timestamp>` suffix. Stray files stay in the ignored
`target.cargo-pool-files/` directory and the slot links to them, so open log
handles keep working. These retained files stay with their original worktree when a slot
is released or seeded. A failed deferred attach keeps its marker and stops the compiler
probe, so the next build can retry. An interrupted attach retains its lease while the
worktree exists. `detach` can cancel an unfinished copy while keeping its source target.
Once the copy is complete, rerun `attach` before detaching it. Linux only for now.

Cross-filesystem adoption keeps Cargo's lock inodes in the repository's Git metadata,
so commands already waiting for a build lock still use the same lock after adoption.
The Git metadata must share the original target's filesystem. Seeds get independent locks.
After moving the whole repository, run `cargo pool attach --force` to reset its pool
association and lock paths. The previous artifacts remain in the old pool.

To remove it, run `cargo pool uninstall`, then `cargo uninstall cargo-pool`. Skipping the
first step leaves nothing broken: cargo's config points at a small script
(`~/.cargo/cargo-pool-rustc-wrapper`) that runs the compiler directly once cargo-pool is
gone, and the git hook does nothing if the binary is missing. Only the two leftover config
entries remain.

## Path-dependent cargo config

Sharing a target dir only helps if cargo's fingerprints don't depend on where the
checkout lives. A relative linker, `[env]` entry with `relative = true`, or relative
`build.rustc` / `build.rustc-wrapper` in the repo's own config breaks that:

```toml
[target.x86_64-unknown-linux-gnu]
linker = "scripts/my-linker.sh"
```

Cargo resolves the path inside each worktree and hashes the absolute path into every
crate's fingerprint, so every worktree recompiles everything (`Dirty …: the config settings
changed` in `cargo build -v`). `cargo-pool attach` warns about all of these. Build scripts that print
absolute `rerun-if-changed` paths outside their package have the same effect for everything
depending on them ("the rerun-if-changed instructions changed"); print paths relative to
the package instead. To fix a relative linker, give it a path that's identical in every
checkout, e.g. the main checkout's copy:

```sh
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=/path/to/main/checkout/scripts/my-linker.sh
```

## Metrics

Every pool keeps an append-only log, `<pool-directory>/<repo>-<hash>/events.jsonl`, with one
JSON line per attach, slot preparation (backdating), seed, shared dependency hydrate/harvest,
build, snapshot, prune, trimmed incremental cache and evicted slot, including how long it took.
A seed also counts the candidates it passed over and why. `cargo pool stats` sums it up:

```
cargo-pool-ac7e5f46c861e3b5 (/home/you/cargo-pool/.git): 4 slots, 2 in use, all time
  attached   42 worktrees: 35 to a warm slot, 7 to a new one; 3.1s
  seeded     6 of 7 new slots, 45.2G copied, 80.1G left out; 3m12s
  skipped    9 seed sources: 7 without room below the disk limit, 2 busy building, 0 failed to copy
  prepared   41 slots: 98112 of 99840 files backdated, 12 units reset; 8.4s
  shared     94 hydrated (200M in 2 passes; 21ms), 94 harvested (199M in 2 passes; 36ms)
  setup      3m24s in total (attach + seed + prepare)
  built      120 cargo commands, 3412 units compiled; 1h02m
  snapshots  118 in the background; 1m03s
  pruned     2870 units in 52 passes, 61.0G freed; 9.6s
  trimmed    14 incremental caches, 180.3G freed
  evicted    5 slots, 23.1G freed
```

Builds are recorded by the rustc wrapper: a build runs from its first compile into the slot
until cargo releases the build lock, and counts the compiler calls in between. Cargo commands
with nothing to compile don't show up, and without the wrapper no builds are recorded.

## Commands

| command | |
|---|---|
| `cargo pool attach [path] [--force] [--no-seed]` | attach the workspaces of a worktree at or below `path` and preserve their targets (idempotent); `--force` discards them |
| `cargo pool detach [path]` | release the slots and remove the symlinks, or cancel a deferred attach or unfinished copy |
| `cargo pool status [--size]` | show slots for this repo (all pools and shared dependency cache outside a repo) |
| `cargo pool stats [--days D]` | show recorded metrics for this repo (all pools outside a repo) |
| `cargo pool gc [--max-age-days D] [--detach-idle-days D] [--dry-run]` | reclaim stale leases and free disk space if over the limit (for this repo, or all pools outside a repo); optionally release idle held leases back to the free pool and delete free slots and shared dependency units older than D days |
| `cargo pool install [--no-wrapper]` / `uninstall` | set up / remove the hook and the rustc wrapper |
| `cargo pool install-hook [path] [--repo]` / `uninstall-hook [path]` | only the hook (global if supported, else per repo) |
| `cargo pool install-wrapper` / `uninstall-wrapper` | only the rustc wrapper |

## Settings

Each setting comes from an environment variable or git config, with the env var taking precedence:

| env | git config | default |
|---|---|---|
| `CARGO_POOL_DIRS` | global `cargo-pool.directory` entries | unset |
| `CARGO_POOL_DIR` | – | `$XDG_CACHE_HOME/cargo-pool` or `~/.cache/cargo-pool` |
| `CARGO_POOL_MAX_DISK_PERCENT` | `cargo-pool.maxDiskPercent` | 90 |
| `CARGO_POOL_IDLE_LEASE_DAYS` | `cargo-pool.idleLeaseDays` | unset (0 turns it off) |
| `CARGO_POOL_BACKDATE` | `cargo-pool.backdate` | true |
| `CARGO_POOL_JOBS` | global `cargo-pool.jobs` | number of CPUs (0 turns the cap off) |
| `CARGO_POOL_RUSTC_WRAPPER` | – | none (e.g. `sccache`) |

### Use multiple pool directories

Set a colon-separated list of absolute paths for a command:

```sh
CARGO_POOL_DIRS=/mnt/fast/cargo-pool:/mnt/large/cargo-pool cargo pool attach
```

To use the same directories for hooks and builds in every shell, save them in global git config:

```sh
git config --global --add cargo-pool.directory /mnt/fast/cargo-pool
git config --global --add cargo-pool.directory /mnt/large/cargo-pool
```

`CARGO_POOL_DIRS` overrides `CARGO_POOL_DIR`, which overrides the global directory list.
Without these settings, the existing default directory is used. Missing directories are
created when a repository is opened by cargo-pool. All configured paths must be writable.

Include the old pool directory in the list to keep reusing its slots. Existing slots are
not moved. `status` and `gc` cover every configured directory, and new slots can be seeded
from any of them. Cleanup affects only filesystems above the limit.

Seeding uses reflinks where supported on the same filesystem, such as btrfs or XFS.
Copies between filesystems, or on ext4, require a full copy.
