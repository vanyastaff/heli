# Changelog

## Unreleased

Fixes from a review of 0.0.7–0.0.11. After upgrading, run
`cargo heli restart`. Shared-crate and shared-script entries written by
0.0.11 are no longer used (their schema changed); they age out.

### Fixed

- **A new worktree's home listed every archive of every home.** Each new
  isolated Cargo home walked the registry cache of all the others to share
  their archives: about 42k file names on a host of 67 homes. A home whose
  archives are all shared already is now walked again only once its
  registry changes.
- **Shared crates could link another build's artifact.** A published
  entry was replaced in place while a lockless hit read it. Entries are
  now immutable variants of their key, and a hit is replayed only under
  the key's lock.
- **Shared keys missed inputs.** Build scripts are now keyed on what
  `DEP_*` directories and files hold; workspace build scripts record the
  files they watch; shared crates are keyed on their static native
  libraries and every spelling (JSON, make) of the build and workspace
  paths; workspace entries are published only from committed, unchanged
  sources, and a crate that compiles its worktree's path in is not shared.
- **Execute bit lost on Linux reflinks.** The hand-written reflink is gone:
  `std::fs::copy` already clones where it can and keeps permissions.
- **`.crates` leaks.** Staging directories of killed compilations,
  `.stale-*` entries and old locks are swept hourly and counted.
- **Incremental session trimming deleted the session rustc reuses** and
  kept a crashed `-working` one. The rung is removed; rustc collects its
  own sessions.
- **Disk accounting overcounted** hard-linked incremental sessions and
  `.crate` archives shared between Cargo homes, overstating use and freed
  bytes. Harvest now shares only archives a home has unpacked.
- **The free floor had no hysteresis**, so placement flapped between
  stores; eviction now frees a margin past it.
- **Host-pool top-up (#148).** It never took effect through `cargo heli`
  (cargo rewrites `CARGO_MAKEFLAGS` for subcommands), and any running
  `exec` blocked it. Known holders are now excluded by the pool they name;
  `status` says why a top-up is blocked; `external_slots` no longer counts
  heli's own or a retiring daemon's slots.
- **Exec command slots.** An exec cancelled while waiting for its slot is
  never started; command slots are accounted apart from test slots; each
  concurrent nested exec past the first takes a slot; `HELI_COMMAND_SLOT=0`
  declines the slot; `status` shows the `waiting` phase.
- **A run with no client was cancelled on a momentary empty run pool.** It
  is now cancelled only after the pool has been saturated for a spell, and
  demotion no longer overwrites the priority an attaching client restored.
- **Retire by handover.** The new daemon now honours the retiring daemon's
  worktree locks, keeps its in-flight run records from retention, and
  `cancel`, `stop` and `stop --now` reach its runs.
- **`TRY n TMT`** and the other short statuses of nextest's retried tries
  are parsed, so timed-out retried tests are rerun.
- `rustc -vV` is not cached under a rustup proxy; `link_slots` takes its
  slot around the compiler only and says when it cannot work.

- **Host commit exhaustion (#147).** The E0786 "invalid metadata files" and
  "only metadata stub found" errors of #147 were rustc failing to map
  intact files when Windows ran out of commit, not damaged artifacts. The
  memory governor now withholds slots on a saturated pool too (it waits in
  line with cargo, and takes one back from the run holding the most); a new
  run waits up to 2 minutes while memory is short and another run is in
  flight (`status` phase `memory`); a run that fails of it ends with a line
  saying so, and the shared-crate wrapper no longer asks for a bug report
  about a "damaged" crate file. The in-place delete on a full volume keeps
  cargo's locks until the directory is gone, and recycling on Unix holds the
  donor's locks through the rename.
- **A daemon slow to start was given up on after 5 s**, and the command ran
  outside the pool (and `self-upgrade` failed) on loaded hosts. A start now
  waits up to 30 s while the daemon it launched still runs.
- **A daemon slow to take a run was given up on after 5 s.** On a loaded
  host a call failed with "the heli daemon did not take the run: IPC
  deadline expired" and ran its command itself, beside the daemon's runs.
  The daemon now acknowledges a run as soon as it has read it, before it
  admits it; a daemon that says nothing still gets 5 s.
- **"got a command slot after 0.1s" with every slot free.** On a loaded
  host an exec whose slot was free still took 0.1 s or more to be handed
  it, and said so as if it had waited in line. The line, and the
  `command-slot` event, now come only after a wait in line.
- **A damaged record kept its shared entry out for good.** A shared-crate
  or build-script entry whose `meta.json` was damaged but whose files were
  whole was never replaced: no hit could read it, and the next compilation
  of its key discarded its own good copy. It is now replaced.
- **Builds moved between stores at the floor.** A run moved off a volume
  under its floor came back as soon as the volume was just above it, took
  it under again, and the next run moved again, cold each time. A run that
  builds in another store already, and ran there last, now stays there
  until its own volume is above the floor by the eviction margin (15 % of
  it).
- **Memory counted as always short on small machines.** The default low
  watermark was at least 6 GB whatever the RAM, so on 8 or 16 GB (and a
  7 GB CI runner) slots were withheld and runs held from the first sample.
  The 6 GB floor is now at most a quarter of RAM and the 4 GB band at most
  an eighth; machines of 32 GB and more keep the old values.

### Added

- `.crates/log`: one line per shared-crate and shared-script decision (hit,
  miss, refusal and its reason). Each run that used them says, before its
  footer, how many crates were linked, compiled or not shareable and why;
  `status` shows whether sharing is on and its hit ratio over the last
  hour, and `doctor` notes sharing that is off on a host with several
  worktrees of a repository, or on and linking almost nothing.
- `status` also counts shared build-script runs (replayed, run, not kept,
  not shareable, with the most common reason), in its text and in
  `sharing.scripts` of `--json`, and `doctor` notes runs that were not
  kept (`scripts-not-kept`).
- CI runs the build-store tests on the minimum supported cargo (1.99,
  the old build-directory layout), and releases wait for CI.

## 0.0.11

After upgrading, run `cargo heli restart` (or `cargo heli self-upgrade`,
which replaces the daemon itself).

### Added

- **Concurrent heavy-link limiter (`[pool] link_slots = N`).** Caps the
  number of simultaneous heavy linker invocations (`bin`, `--test`,
  `dylib`, `cdylib`, `proc-macro`) across all runs on the host using
  OS-released lock files in `<state>/link-slots/`, preventing commit-limit
  OOM spikes when many test binaries link at once. Off by default.
- **`cargo heli doctor` checks for `wild` linker and Windows NTFS build
  stores.** `doctor` now warns about `wild` alongside `mold` and `lld`
  (recommending `[pool] link_slots`), and on Windows reports when a build
  store sits on NTFS with guidance on Windows Defender exclusions or Dev
  Drive (ReFS).

### Changed

- **BLAKE3 for source and shared-crate hashing.** Replaced SHA-256 with
  SIMD-accelerated `blake3` in source-tree keying (`src/source.rs`) and
  shared-crate artifact/key digests (`src/crates.rs`), speeding up hashing
  of large `.rlib` files and multi-thousand-file worktrees.

## 0.0.10

After upgrading, run `cargo heli restart` (or `cargo heli self-upgrade`,
which replaces the daemon itself).

### Added

- **Cached `rustc -vV` in shared crates** (`[store] shared_crates = true`).
  The compiler wrapper now caches `rustc -vV` stdout under
  `<store>/.crates/.rustc-vV/` keyed by the compiler binary's canonical
  path, size and modified time, avoiding a full `rustc` process spawn per
  crate (~50 ms per crate on Windows, saving ~40 s on an 800-crate
  workspace).
- **Copy-on-write reflinks for cloned shared-crate artifacts.** On macOS
  (APFS, `clonefile`) and Linux (Btrfs/XFS, `FICLONE`), copied check and
  newer-dependency artifacts are cloned zero-copy with independent inodes
  and mtimes, falling back to atomic copy on other filesystems.
- **Stale incremental session trimming in GC.** Inside active
  `incremental/<unit>/` directories that are younger than `unit_hours`,
  older `s-*` session directories left behind by interrupted builds are now
  reclaimed as tier 1 victims while keeping the newest session intact.
- **External slot visibility in `cargo heli status`.** When host-pool slots
  are held outside the daemon's broker (by bare `cargo`, an external
  jobserver client, or leaked by a killed process), `status` now reports
  `external_slots` in JSON and `(<N> external)` on the `pool` line.

## 0.0.9

After upgrading, run `cargo heli restart` (or `cargo heli self-upgrade`,
which replaces the daemon itself): the host-pool wrapper-handle accounting
fix is the daemon's.

### Fixed

- **Windows: `cargo heli …` wrapper processes no longer block host-pool
  top-up** (#148). On Windows, invoking `cargo heli …` keeps the outer
  `cargo.exe` alive until `cargo-heli.exe` exits, and that `cargo.exe`
  holds one idle handle to the host pool semaphore from `CARGO_MAKEFLAGS`
  without ever taking a slot. That handle kept `NtQueryObject`'s handle
  count above 1 while any `cargo heli …` command was running, preventing
  the bounded top-up from recovering slots lost to killed external
  processes. The daemon now tracks live `cargo.exe` parent PIDs of active
  `cargo heli` clients and excludes their idle handles from the host-pool
  holder count (docs/host-pool.md).

## 0.0.8

After upgrading, run `cargo heli restart` (or `cargo heli self-upgrade`,
which replaces the daemon itself): the host-pool top-up fix is the
daemon's.

### Added

- **Shared `.crate` cache across isolated Cargo homes** (`[cargo] home =
  "isolated"`, #131). Downloaded `.crate` archives are harvested from
  existing non-busy isolated homes of the same original Cargo home into
  `<state>/h/.crate-cache/` and hard-linked into each new isolated home's
  `registry/cache/` before publication. Worktrees share downloaded archives
  without sharing package-cache locks or extracted `registry/src` trees;
  `gc` prunes unreferenced cached `.crate` files after `crate_hours` (24 h)
  (docs/build-store.md#worktree-cargo-homes).
- **Shared workspace crates** (`[store] shared_members = true`, with
  `shared_crates`; off by default). A workspace's own crates are compiled
  once for every worktree whose sources are the same, all of them, and
  linked into the others: a worktree just made from a branch another
  worktree built compiles nothing of the workspace. With `shared_scripts`
  the workspace's build scripts are shared the same way. A crate that
  compiles its own directory in (`env!("CARGO_MANIFEST_DIR")`) is
  compiled in every worktree. Where an antivirus checks every new file
  and process, a hit costs about what the compile did: no time was gained
  on Windows with Defender (docs/build-store.md#shared-workspace-crates).
- **Shared build scripts** (`[store] shared_scripts = true`, with
  `shared_crates`; off by default). The build script of a registry
  dependency runs once per store: heli stands in for the script's program,
  keeps what a run printed and a copy of its `OUT_DIR`, and replays it in
  every other build directory, with that directory's path where a text
  file named the first one's. A run is reused where cargo itself would
  have found it fresh: for the same program, the same target, profile,
  features and `DEP_*` values, and the same values of the variables and
  files the script names. A script that reads something it does not name
  gets the first worktree's answer in all of them
  (docs/build-store.md#shared-build-scripts, with the other limits).

### Fixed

- **Host-pool slots lost to killed external processes recover while managed
  runs are in flight** (#148). The bounded top-up waited for `registry` to
  be empty, so on a busy host where managed runs (each using its own run
  pool) kept arriving, slots leaked by a killed bare `cargo` or subagent
  never came back and the pool stayed saturated at `0 free` while every
  active run held `0 slots`. Quiescence now checks only that no run draws
  directly from the host pool and no other process holds the host pool
  open; slots lent to run pools are already accounted for in `Σ lent`
  (docs/host-pool.md).
- **Shared crates no longer corrupt hard-linked artifacts under concurrent
  runs on Windows** (`[store] shared_crates = true`, #147). Unwrapped
  fallback compilations now unlink hard-linked crate outputs in `--out-dir`
  before invoking `rustc` so the compiler cannot overwrite a shared entry in
  place while another worktree reads it; check outputs on a miss are copied
  atomically instead of hard-linked so Cargo's mtime update never mutates
  the shared entry; hits verify recorded file lengths before linking; and
  stale or truncated entries are replaced under the per-key lock.
- **The build store works with cargo 1.100's build-directory layout.**
  cargo 1.100 keeps a directory per unit (`<profile>/build/<package>/<hash>/`
  with `fingerprint/`, `out/` and `run/`) where it kept `deps/` and
  `.fingerprint/`. With it:
  - a build directory heli did not start a run in (bare cargo, nested cargo
    in tests) stayed `unknown`: heli found no profile directory to read its
    workspace from;
  - recycling a removed worktree's build directory invalidated nothing: the
    path scan found no dep-info, so units kept the donor's `OUT_DIR` and
    `CARGO_MANIFEST_DIR`;
  - `status` and `gc` counted everything a build wrote as build scripts.
  Both layouts are read, also side by side in one build directory.
- **A check in one build directory no longer makes the others compile
  again** (`[store] shared_crates = true`). cargo sets the time of what
  `cargo check` and clippy wrote once the compiler exits (since 1.90). The
  file was one hard link shared by every build directory, so each check
  changed it for all of them, and their next check compiled every
  dependent crate again. What a check wrote is now copied into the build
  directory; libraries a build links stay hard links.
- **A shared crate whose name starts with `lib`** (`libc`, `libm`,
  `libloading`) was compiled again on every build, with everything that
  depends on it: its dep-info file was not kept with the entry, so cargo
  never found the crate fresh.
- **Shared crates work with cargo 1.100's build-directory layout**
  (`[store] shared_crates = true`). cargo 1.100 builds each unit in
  `<profile>/build/<package>/<hash>`, names a build script's files without a
  hash, and keeps what a build script printed in `run/stdout`. Three things
  went wrong with it:
  - after a shared crate with a build script was linked into a second build
    directory, the next build there compiled that crate and everything
    depending on it again, every time;
  - the build scripts of registry crates were never shared;
  - a package named with two hex digits (`cc`) was kept in a `.crates`
    directory inside each build directory, so no other build directory
    linked it. Those directories (`<build directory>/<profile>/build/.crates`)
    are no longer written; delete them, or let eviction take the build
    directory.

## 0.0.7

After a manual upgrade, run `cargo heli restart`; `cargo heli self-upgrade`
replaces the daemon itself. The command-slot guardian and crash-accounting
fixes require the new daemon.

### Fixed

- **Explicit exec commands now hold a command slot.** A program that does not
  understand Cargo's jobserver (`pnpm`, `tsc`, a language linter or test
  runner) no longer appears as `0 slots` and runs outside the pool's
  accounting. `cargo heli exec` waits up to 5 s for one slot, then still runs
  without it to preserve independent progress; nested execs ask for no second
  slot. Visible waits are explained on stderr and recorded as `command-slot`
  events, an idea adopted from heavy's per-command semaphore without its
  unbounded head-of-line queue. Its runtime guardian also keeps the host pool
  alive across a daemon crash, so a replacement daemon cannot recreate or top
  up the surviving command's slot as free; quiescence now waits for every
  pool holder, not only recognized compiler processes.

## 0.0.6

After upgrading, run `cargo heli self-upgrade` from now on; this once,
upgrade by hand as before (0.0.5 has no `self-upgrade`), then run `cargo
heli restart`: most changes below are the daemon's. A retiring daemon now
hands over at once, so the restart no longer waits for its runs.

### Added

- **`cargo heli self-upgrade`** installs a newer cargo-heli beside the
  running one (`<state directory>/upgrade`), swaps it in by renaming, and
  replaces the daemon as `restart` does (`--now`, `--yes`; `--to VERSION`,
  `--path DIR`). `cargo install` alone cannot replace the program while the
  daemon and the waiting clients run it: on Windows it fails and leaves
  `cargo-heli <version> = []` in `.crates.toml`. `doctor` now says when the
  daemon is older than the client, when `.crates.toml` records such a
  failed install, and when an old program put aside is still there (#125).
- **Shared crates** (`[store] shared_crates = true`, off by default). heli
  becomes cargo's `rustc-wrapper` and compiles each registry crate once per
  store into `<store>/.crates`, keyed by the compiler and its arguments,
  then hard-links it into every build directory that asks for the same
  compilation: tokio built in one worktree is not built again in the next,
  nor in another project that builds it alike. A shared crate no build
  directory links goes after `crate_hours` (24) as tier 8
  (docs/build-store.md#shared-crates, #139).
- **Isolated Cargo homes are accounted for** (`[cargo] home =
  "isolated"`). Each worktree's home is in `status` (`disk.homes`), `gc`
  and the budget; the home of a removed worktree is an orphan and goes after
  `orphan_hours`, and a live one after `dir_hours` idle (#120).
- **The pool says when it is saturated.** `status` has a `saturation`
  object (active and waiting runs, how long it has been saturated), a run
  of `--workspace` that waits for slots says so on stderr, and `doctor`
  reports a pool saturated for long and nested cargo that timed out
  waiting (#127).
- **A run without a client** (its terminal or agent gone) is weighed as a
  background run after 2 minutes, and cancelled after 10 when other runs
  wait for slots (#121).
- **`gc` says when the budget cannot be met**: when busy directories alone
  hold more than the budget's target, `gc`, `status` and `doctor` report
  `budget_unmet`, the pass keeps the live directories whole instead of
  deleting what the next build rebuilds, and the daemon logs one line an
  hour instead of the same pass every minute (#122).
- **`cargo heli gc --orphans`** reclaims every build directory and isolated
  Cargo home whose worktree is gone, whatever the budget and
  `orphan_hours`: after `git worktree remove`, one command frees its disk.
  `gc` ends with a hint while orphans are left (#144).

### Changed

- **Retire by handover.** `restart` and `self-upgrade` no longer wait for
  the old daemon's runs: it stops listening and finishes them, while a new
  daemon takes new runs at once, and on Windows joins the same pipe (#126).

### Fixed

- **Build directories of no known workspace are reclaimed**: those cargo
  made for nested and temporary workspaces (trybuild, generated projects)
  go whole after `unknown_hours` (1) as tier 7, and under the floor the
  ages are waived, what no live workspace misses going first. `gc` says
  what it keeps and why (`kept:`) (#132, #133, #134).
- **A store volume under its floor** sends new build directories to the
  next configured store with room, instead of filling the volume (#135).
- **`gc` lists a directory attributed without a run** as `last run: none`
  (#119), and `cargo heli log` of a clean
  compact run ends with what cargo's messages said (#123).
- **`--changed` and `--affected` take nextest's `-E`.** A filterset selects
  among the tests of the packages cargo builds, so beside the selection it
  filters within it, as it does beside `-p`; heli refused it as a package
  chooser (`--affected chooses the packages itself; it cannot be combined
  with -E`). `cargo heli --affected nextest run -E 'not test(slow)'` now
  runs the tests of the changed members and their dependents that the
  filterset keeps.

## 0.0.5

After upgrading, run `cargo heli restart` so that the daemon is the new one:
the eviction, recycling and trash fixes below are the daemon's.

### Fixed

- **Tools that rewrite the sources through another tool** take the worktree
  lock exclusively, as `cargo clippy --fix` and `cargo insta accept` do.
  `cargo hack clippy --fix`, `cargo hack fix`, `cargo ndk … clippy --fix`,
  `cargo ndk … fix` and `cargo insta test --accept` (also `--accept-unseen`
  and `--force-update-snapshots`) ran as verify or exec runs, under the
  shared side of the lock, beside builds in the same worktree.
  `cargo insta test --review` runs directly, as `insta review` does. And
  `cargo heli +nightly heli …` is refused as `cargo heli heli …` is, instead
  of running heli again down to the nesting limit (#115).
- **`setup` and `autostart` replace the user's files whole.** Shell
  profiles, editor settings, service definitions and the daemon's record
  were written in place: a crash, a kill or a full volume in the middle left
  the file truncated, and a profile kept as a link into a dotfiles
  repository was replaced by a copy. The content now goes to a temporary
  file beside the target and is renamed over it, keeping the target's
  permissions and following a link (#115).
- **Eviction measures a whole-directory victim again** just before moving
  it. The in-flight check used the survey's measure, taken when the pass
  was planned, minutes earlier on a large store, so what a run's nested
  cargo wrote there since went unseen (#115).
- **Recycling checks that a donor is still an orphan** just before claiming
  it. The orphans were decided when the store was scanned, and a worktree
  made back at a donor's place meanwhile would have had its build directory
  renamed away (#115).
- **Windows: the rename into the trash is tried again** when a handle is
  open inside the victim (a search indexer's, an antivirus scan of a fresh
  file, a `status` passing through), up to ten times 50 ms apart. One such
  handle made `gc` skip the victim and exit 0 (#110).

### Changed

- **Release binaries** are built with link-time optimization in one codegen
  unit. Symbols stay, so a panic's backtrace in a bug report names its
  functions (#115).
- **Documentation.** `DESIGN.md`, the brief heli was built from, is gone.
  Its contracts are now in `docs/`, one document per part, starting at
  [docs/architecture.md](docs/architecture.md); its dated measurements and
  acceptance runs are in
  [docs/research/acceptance-2026-10.md](docs/research/acceptance-2026-10.md)
  (#116).

## 0.0.4

After upgrading, run `cargo heli restart` so that the daemon is the new one:
runs of an older heli hold the host-wide runtime guard this version no
longer reads (#108).

### Added

- **Superseded intermediates.** A `target/` directory built before
  `build-dir` moved its workspace's intermediates into the build store keeps
  the old `deps/`, `incremental/`, `build/` and `.fingerprint/`, which cargo
  no longer reads. `status` and `gc` report them per target as
  `superseded`, with a hint; they are the ladder's new first rung (tier 6),
  and `cargo heli gc --superseded` reclaims them now, whatever the budget.
  Final artifacts stay, and a directory cargo still writes to is not
  superseded (#92).
- **Priorities.** `--priority interactive|normal|background` (or
  `HELI_PRIORITY`) weighs a run's share of the pool 4 / 1 / ¼: an interactive
  run beside two background ones gets 4/4.5 of the slots. Runs default to
  interactive on a terminal without `CLAUDECODE` or `CI`, else normal;
  cargo-mutants runs in the background. A run alone still gets the whole
  pool. `status` shows each run's priority (#93).
- **`cargo heli rerun [<run>] [--failed [--then-all]]`** runs a recorded run
  again, from its directory with the current environment; without a run,
  the latest test run with failed tests in this worktree. `--failed` reruns
  only the tests that failed, for nextest with an exact filterset and for
  libtest with the failed targets and `-- --exact` their names, and says
  when it has to run more; `--then-all` then runs the whole run once they
  pass. Each record now starts with the run's command line as typed (never
  its environment), and `status` and `log` show `rerun of r17` (#91).
- **`--changed[=REF]` and `--affected[=REF]`** run a cargo subcommand on
  the workspace members changed since the merge base with `REF` (default:
  the upstream, else `origin/HEAD`), as a sorted `-p` list; `--affected`
  adds the members depending on them. A root manifest, `Cargo.lock`,
  `.cargo/` or `rust-toolchain*` change selects `--workspace`; an unchanged
  tree runs nothing. `cargo heli changed [--affected] [--base REF] [--json]`
  prints the selection and why (#90).

### Fixed

- **Eviction on a busy host.** One host-wide runtime guard deferred all
  eviction while any run was in flight, which on a host of busy agents is
  always: the build store filled its volume. Runs now hold a lease of their
  worktree. Eviction leaves alone the directories of workspaces with a run
  in flight, and anything that changed since the oldest run in flight
  started (what a test's nested cargo built). It evicts older, idle
  directories meanwhile. A volume too full for a rename into the trash gets
  its victims deleted in place, and `doctor` warns about a store under its
  floor (#108).
- **`cargo heli test` through a target's `runner`** (`wasm-bindgen-test-runner`
  for wasm) and for `harness = false` tests: heli passes the test threads in
  `RUST_TEST_THREADS` instead of adding `--test-threads` after `--`, and the
  test phase no longer passes on compact output's `--quiet`; such runners
  refused both (#98).
- **heli's tests no longer build into the user's build store.** Their
  workspaces were in the system's temporary directory, under the user's
  home on Windows, so the user's `~/.cargo/config.toml` (and the Cargo home
  `CARGO_HOME` names) applied to every cargo they ran: a user-wide
  `build-dir` gave each one a directory in the real store. They now get an
  empty Cargo home and a directory with no Cargo configuration or git
  repository above it (`HELI_TEST_TMP` overrides it), and fail naming the
  file when there is none (#109).

## 0.0.3

### Added

- **`cargo heli stop` and `cargo heli restart`.** `stop` has the daemon take
  no new runs and exit once its runs end (`--now` cancels them, after a
  confirmation); `restart` then starts the current binary's daemon.
  `status` shows the daemon's version and program, and says when it is older
  than the client (#87).
- **The Windows user environment.** `setup --autostart` registers the
  daemon for `HELI_STATE_DIR` and `HELI_CONFIG` set there (with `setx`, as
  `doctor` advises for packaged apps); one set for a process only is still
  refused, and the message says so. `setup` offers to set `CARGO_MAKEFLAGS`
  there (#82).
- **`cargo heli doctor`** warns about a `CARGO_MAKEFLAGS` that names another
  jobserver than heli's pool, such as one written before the state
  directory moved, and gives the value to set (#86).

### Fixed

- **Build directories only bare or nested cargo built in** are attributed to
  their workspace from what cargo compiled, checked against cargo's
  `{workspace-path-hash}`. `status` and `gc` show the workspace, and one
  whose workspace is gone and has no repository (a test's temporary
  workspace) is evicted on the next pass over the budget, without waiting.
  `setup` explains what a user-wide `build-dir` does to nested cargo (#88).
- **Isolated Cargo homes:** `cargo install --list` lists the caller's
  installed tools, not the empty private home's, and `--help` or a lone
  `--version` of a refused command is no longer refused (#80).
- **`cargo heli doctor`** no longer lists as unknown a tool that has a
  profile now, and its `build-dir` hint is the line `setup --print` shows
  (#81).

## 0.0.2

### Changed

- **`cargo heli log`** prints a run as a person would have seen it. Cargo's
  JSON messages, which heli asks for in compact and quiet mode, become the
  diagnostics they carry, and `--tail` and `--grep` work on those lines.
  The new `--raw` prints the record byte for byte (#69).
- **Isolated Cargo homes** refuse `binstall`, `install-update` and
  `quickinstall`, which would install into the private home, as they refuse
  `cargo install`. `install --list` is allowed (#67).

### Fixed

- **Runs with an isolated Cargo home are keyed again** on workspaces with
  optional or other-platform dependencies, so the result cache and live
  sharing work with the configuration the README recommends. When a full
  offline resolution needs packages the home lacks, the manifests are the
  inventory (#66).
- **A `target/` directory several workspaces share** (a global
  `CARGO_TARGET_DIR`) is left alone by the build store: no eviction, and
  not counted toward the budget (#65).
- **`cargo heli doctor`** reports what heli does with nextest, llvm-cov and
  mutants, leaves out cargo-ndk's helper binaries, follows the configured
  Cargo home, and reports an unused build store and a fixed
  `RUST_TEST_THREADS` (#68).

### Added

- **Windows packaged apps.** `doctor` and `ensure` report when package
  virtualization (the Claude desktop app, packaged terminals) redirects
  heli's state and configuration, and how to fix it (#70).
- **Profiles for cross builds:** `cargo ndk` and `cargo zigbuild`, keyed by
  the NDK and zig versions (#63).
- **The compatibility matrix** checks that the pool bounds a real tool, and
  `insta review` on a real terminal (#64).

## 0.0.1

The first release. heli schedules cargo on a machine shared by many agents,
each in its own Git worktree. The contracts are in [the architecture docs](docs/architecture.md).

- **One host pool.** A per-user daemon owns a jobserver that every run draws
  from, so N agents never run N × cores jobs. Each run has its own run pool,
  and test runs get test slots. A memory governor withholds slots as memory
  runs low. `cargo heli setup` offers `CARGO_MAKEFLAGS` so that a bare cargo
  draws from the same pool, and `--autostart` registers the daemon at logon.
- **Run classes and the worktree lock.** Compile, verify, test, mutate and
  exec runs. Tools that rewrite sources take the worktree lock exclusively.
- **Result store and live sharing.** A verification or test that already
  passed on the same sources, toolchain, configuration and environment is
  not run again. Identical runs in flight are attached to, not repeated.
- **Build store.** Intermediates live in a store per volume (`build-dir`),
  with accounting, a budget and floor, an eviction ladder (`cargo heli gc`),
  and recycling of a removed worktree's build directory for a new one.
- **Cargo homes.** An optional private Cargo home per worktree, and opt-in
  immutable dependency epochs.
- **Output for agents.** Full, compact and quiet modes, run logs
  (`cargo heli log`), `status` and `cancel`.
- **Tool profiles.** Built-in profiles for popular cargo tools, with user
  profiles and a repository's `.config/heli.toml`. Interactive tools run
  directly in the pool, an sccache server outlives the run that started it,
  and `audit`/`deny` are cached against the advisory database heli fetches
  first. Scratch copies left by cargo-mutants are evicted first. cargo-sweep
  and cargo-clean-all never delete alongside heli's eviction.
- **`cargo heli doctor`** explains installed tools and Cargo configuration,
  and lists the tools without a profile that you run most.
- CI on Linux, macOS and Windows, a minimum supported Rust of 1.99, and a
  weekly compatibility matrix of popular cargo tools run through heli.
