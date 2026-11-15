# heavy as a design comparison for heli

2026-11-04. Source review and a focused implementation, not a proposal to
replace heli's scheduler. heavy was inspected at commit
[`9a300a6067bae326ee3fa1009f82b88b2c6a5193`](https://github.com/mokevnin/heavy/tree/9a300a6067bae326ee3fa1009f82b88b2c6a5193),
version 0.1.2. heli's checked-out baseline was `c1aa5e0`; the command-slot
change described below is working-tree work on top of it.

## Executive conclusion

heavy and heli solve related but different resource-allocation problems:

- heavy admits a whole command to one of N process slots. A later command
  waits, possibly forever, for a free slot. Its queue is explicitly unfair
  ([README, behavior and queue semantics](https://github.com/mokevnin/heavy/blob/9a300a6067bae326ee3fa1009f82b88b2c6a5193/README.md#L44-L91)).
- heli distributes individual jobserver tokens among runs that are already
  making progress. Its weighted broker lends, returns and reclaims tokens;
  every Cargo process also has one implicit job outside the pool, so k Cargo
  processes can reach N + k jobs ([host-pool properties](https://github.com/vanyastaff/heli/blob/c1aa5e0/docs/host-pool.md#L244-L257),
  [broker implementation](https://github.com/vanyastaff/heli/blob/c1aa5e0/src/pool/broker.rs#L1-L63)).

Replacing heli's broker with heavy's queue would reintroduce head-of-line
blocking, discard priorities and remove fine-grained control of rustc, build
scripts and test threads. The useful direction is the opposite: supplement
the broker where a program cannot speak the jobserver protocol.

## What was genuinely wrong in heli

An explicit `cargo heli exec -- <command>` received a run pool and
`CARGO_MAKEFLAGS`, but an arbitrary program such as `pnpm exec tsc` never
acquires a jobserver token. The broker could leave one token free in that
run's pool while reporting the run as using zero slots. Multiple such heavy
commands therefore ran outside the accounting that the `exec` interface
suggested.

This was reproduced before the change on Windows with `[pool] slots = 1`:
`status` showed the host pool's one token unavailable, while the active
explicit exec had `slots: 0`. The new integration test
`an_exec_without_a_jobserver_holds_a_command_slot` failed at that point. The
old mechanism is visible in the baseline execution path, which only supplied
the jobserver environment and had no command-lifetime acquisition
([daemon execution](https://github.com/vanyastaff/heli/blob/c1aa5e0/src/daemon/mod.rs#L836-L860),
[execute::spawn](https://github.com/vanyastaff/heli/blob/c1aa5e0/src/daemon/execute.rs#L48-L98)).

## Ideas adopted

### 1. A command-lifetime slot for programs without jobserver support

heavy holds an exclusive file lock from before spawn until after child exit;
its `Guard` releases on drop and the operating system also releases it when
the holder dies ([Pool::acquire and Guard](https://github.com/mokevnin/heavy/blob/9a300a6067bae326ee3fa1009f82b88b2c6a5193/src/lib.rs#L104-L168),
[Guard::drop](https://github.com/mokevnin/heavy/blob/9a300a6067bae326ee3fa1009f82b88b2c6a5193/src/lib.rs#L203-L227),
[CLI spawn lifetime](https://github.com/mokevnin/heavy/blob/9a300a6067bae326ee3fa1009f82b88b2c6a5193/src/main.rs#L139-L188)).

heli now gives every top-level explicit exec one command slot through the
existing broker. The daemon, not the untrusted child, owns that accounting,
and `Broker::close` returns it with all other loans. A jobserver-aware exec
can still acquire additional worker tokens from its run pool; its base
process is no longer uncounted.

This adopts heavy's command-lifetime semantics without adding a second,
independent pool that could oversubscribe the host.

### 2. Bounded waiting instead of heavy's indefinite queue

heavy supports `--timeout` with either failure or an unslotted run
([timeout CLI](https://github.com/mokevnin/heavy/blob/9a300a6067bae326ee3fa1009f82b88b2c6a5193/src/main.rs#L32-L39),
[timeout behavior](https://github.com/mokevnin/heavy/blob/9a300a6067bae326ee3fa1009f82b88b2c6a5193/src/main.rs#L145-L170)).
heli already used a bounded five-second wait for test slots. Explicit execs
now use the same policy: acquire one slot if possible within five seconds,
then run anyway with an explicit warning. This preserves heli's G1 progress
property rather than importing heavy's head-of-line blocking.

The result is not a hard concurrency cap. A saturated pool can still admit
an unslotted exec after the bounded wait, just as Cargo's implicit jobs can
exceed N. Documentation and benchmarks must not describe either behavior as
a strict upper bound.

### 3. Deadlock-free nesting

heavy sets `HEAVY_HELD` and immediately runs a nested command in the same
pool without another acquisition ([nesting contract](https://github.com/mokevnin/heavy/blob/9a300a6067bae326ee3fa1009f82b88b2c6a5193/README.md#L78-L82),
[spawn environment](https://github.com/mokevnin/heavy/blob/9a300a6067bae326ee3fa1009f82b88b2c6a5193/src/main.rs#L205-L226)).
heli already tracked `HELI_DEPTH` for recursion protection and skipped
worktree-lock waits for nested runs. It now also skips the additional
command-slot request for a nested explicit exec: its ancestor already
accounts for independent progress. The integration test covers two nested
execs in a one-slot pool.

This is intentionally narrower than an unrestricted nested bypass: nested
jobserver work still draws from the run pool and remains bounded.

### 4. Actionable wait diagnostics and structured events

heavy prints holders and elapsed waiting time, and can append one JSON record
per queued run ([busy output](https://github.com/mokevnin/heavy/blob/9a300a6067bae326ee3fa1009f82b88b2c6a5193/src/main.rs#L191-L203),
[JSONL record](https://github.com/mokevnin/heavy/blob/9a300a6067bae326ee3fa1009f82b88b2c6a5193/src/main.rs#L229-L278)).
heli already had richer live state in `status` and aggregate saturation
metrics. The change adds concise acquisition/timeout diagnostics and a
`command-slot` event with `run`, `acquired` and `wait_ms` when the wait was
visible or timed out. `cargo heli status` remains the source for per-run
holder details, priorities and shares.

## heavy ideas deliberately rejected

| heavy behavior | Why it should not replace heli's behavior |
|---|---|
| One slot per Cargo command | Wastes Cargo's dependency-graph parallelism and cannot regulate rustc/build-script/test concurrency within a run. |
| Unbounded FIFO-less waiting | Violates heli's no-head-of-line-blocking goal; heavy itself documents an unfair queue. |
| Replace jobserver tokens with `flock` | Bare Cargo/rustc do not participate in heavy's lock protocol. heli would lose drop-in coverage and fine-grained accounting. |
| Skip all scheduling whenever `CI` is set | Shared CI runners and agent workloads are not necessarily exclusive machines. Keep an explicit deployment decision instead of a blanket bypass ([heavy's CI rule](https://github.com/mokevnin/heavy/blob/9a300a6067bae326ee3fa1009f82b88b2c6a5193/src/main.rs#L116-L120)). |
| Default to cores / 4 | Arbitrary for mixed compile/test workloads. heli already uses available logical CPUs plus memory pressure, run weights and test-thread shares. |
| Temporary-directory “machine-wide” pool as a universal model | Different users/sessions can have different temporary directories and permissions. heli's per-user/session scope is explicit; Windows cross-session scheduling remains a separate documented limitation. |

## Remaining weaknesses and next candidates

### Resolved on 2026-11-05: daemon-death command accounting

The follow-up acceptance test failed before the fix: after daemon `SIGKILL`,
an immediate second exec started while the surviving first exec still held
what should have been the only command slot. The guardian of an acquired
explicit exec now attaches to the host pool before spawning its command and
holds it until that command exits. A replacement daemon therefore adopts the
pool with its missing token instead of recreating a full one.

Top-up quiescence is now conservative: no active heli run and no other pool
holder. The former cargo/compiler-name scan was removed because any holder
may return a token. After the old guardian and all waiting runs finish, the
bounded top-up recovers the missing reservation. The acceptance test and the
quiescence and randomized killed-Cargo stress tests pass on Windows; the Unix
implementation follows the same ownership protocol but has not been run here.

Killing the guardian itself remains outside this guarantee, as does heavy's
documented wrapper-death hole: its child may continue after the wrapper and
its lock are gone ([README, release semantics](https://github.com/mokevnin/heavy/blob/9a300a6067bae326ee3fa1009f82b88b2c6a5193/README.md#L50-L53)).

### P1: direct fallback is intentionally unscheduled

heavy needs no daemon, so its normal path and lock lifecycle are simple.
heli's direct fallback prioritizes running the command when the daemon is
broken; it does not provide command-slot accounting. A second independent
file-lock pool beside the broker would create two budgets and is not an
acceptable quick fix. Any daemonless command-slot design must share one
ownership/accounting protocol with managed runs.

### P2: waiting output can name concrete holders

The new timeout points to `status`, but heavy's immediate holder list is more
actionable at the point of waiting. A later improvement can include the top
few run ids and commands in the exec wait diagnostic without dumping the full
status document. Avoid printing command environments or secrets.

### P2: validate mixed workloads, not only token counts

The new tests prove acquisition, handoff, timeout, nested behavior and event
logging with real processes. They do not establish an optimal default slot
count for mixed Cargo, TypeScript, Go and native test workloads. Benchmark
wall time, peak RSS/commit and interactive latency together; one command slot
is an accounting unit, not a CPU or memory cost estimate.

## Change and verification map

- `src/daemon/mod.rs`: bounded command-slot acquisition, nested exemption,
  stderr diagnostics and `command-slot` events.
- `src/pool/broker.rs`: command-slot acquisition through existing exact loan
  accounting and close-time return.
- `src/store/runner.rs` and `src/pool/{mod,windows,unix}.rs`: host-pool
  attachment held by the command guardian across daemon death.
- `src/daemon/governor.rs` and `src/processes.rs`: conservative quiescence
  through pool handles, replacing the incomplete process-name scan.
- `tests/pool.rs`: real non-jobserver process accounting, handoff, five-second
  fallback, nested exec, event coverage and daemon-`SIGKILL` acceptance.
- `tests/run_pools.rs`: existing broker expectations updated for the newly
  counted base process; weighted sharing and reclamation remain covered.
- `tests/quiescence.rs`, `tests/governor.rs` and `tests/top_up_stress.rs`:
  arbitrary pool holders and recovery under randomized process death.
- `docs/runs.md`, `docs/host-pool.md`, `docs/observability.md`, `README.md`
  and `CHANGELOG.md`: public contract and limitations.

Verification on Windows: formatting and `git diff --check` passed; all 116
binary unit tests and 95 integration/process tests passed: `pool` 17/17,
`run_pools` 9/9, `saturation` 1/1, `governor` 16/16, `quiescence` 1/1,
`top_up_stress` 1/1, `daemon` 31/31, `daemon_lost` 4/4, `detach` 9/9 and
`cancel` 6/6. The daemon-crash acceptance test failed before the fix and
passed after it, including a repeat after the final Windows attach change.
Clippy passed for all targets with warnings denied. In the earlier
`test_slots` run, ten tests passed and four could not run because
`cargo-nextest` is absent from the machine; those failures are the suite's
explicit prerequisite check. The complete suite was not rerun solely to
reproduce that known missing prerequisite. Unix was not executed here.
