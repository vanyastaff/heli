# Observability

`cargo heli status`:

```
pool   32 slots: 21 compiling (4 runs), 6 testing (1 run), 0 withheld   memory 41.2/64 GB, commit 52 %
sharing on, 93 % of 812 shared crates linked over the last hour
runs   r17  agent-a64b...  nextest run -p my-crate     test     6 slots  4m12s
       r18  agent-f1c0...  clippy --all-targets        verify   9 slots  1m03s
       r19  agent-a10...   check -p other-crate        attached to r12 (same key)
       r20  agent-a64b...  fmt                         mutate   waiting for r17  12s
disk   D:\.heli\build  148/150 GB (incremental 61, deps 52, ...)  next: incremental >24h, ~40 GB
```

`cargo heli status --json` has a versioned schema (`schema`, now 1). Times
are whole seconds since 1970 (UTC); `status` never starts a daemon.

- `daemon`: `pid`, `protocol` and `started_at`, and where it runs, so that
  a user can see it runs in their interactive session ([daemon](daemon.md)): `session` (on
  Windows the logon session, elsewhere `getsid`), and on Windows
  `window_station` and `desktop` (`WinSta0` and `Default` for the user's
  desktop) and `interactive` (the window station `WinSta0` of a session
  other than 0; `null` elsewhere, where heli cannot tell). The text form
  says the same on the daemon's line:
  `daemon  pid 4242, protocol 1, session 1, WinSta0\Default (interactive), up 52s`.
  `null` when none answers;
- `pool`: `slots`, `free`, `withheld`, `in_use` (`slots − free − withheld`,
  never below 0), or `null` when no daemon answers;
- `external_slots`: the slots in use that the daemon did not lend and no
  run of a retiring daemon holds, absent when there are none; the text form
  ends the `pool` line with `(<N> external)`. Something outside the daemon
  holds them: a bare `cargo` or another jobserver client of the host pool, or
  a process that died without returning them, which the
  [top-up](host-pool.md) recovers once nothing else holds the pool. It is a
  hint, not a count of one kind: a run that draws from the host pool directly,
  having no run pool of its own, is counted there too;
- `saturation`: what the broker counts of the pool's [saturation](host-pool.md#saturation):
  `active_runs`, `waiting_runs` (0 while the pool is not saturated),
  `saturated_s` (how long it has been, `null` while it is not),
  `wait_p50_ms` and `wait_p90_ms` (the runs' waits for a lent slot over
  the last `window_s` seconds, `null` without any); `null` when no daemon
  answers;
- `memory`: the governor's last sample, in bytes: `total`, `available`,
  plus `commit_available` on Windows, and the `low_watermark` and
  `high_watermark`; `null` when no daemon answers or memory cannot be read;
- `sharing`: what is shared of [shared crates](build-store.md#shared-crates):
  `enabled` (`[store] shared_crates`), `window_s` (3600), and over that
  window `hits` (crates linked), `misses` (crates compiled to be shared) and
  `top_reason`, `{"reason": "no entry", "count": 2}`: the most frequent
  reason of the `misses`, `null` without any. The client fills it in from its
  configuration and the logs of the stores heli manages and of the one that
  serves the working directory, with or without a daemon; absent
  when the configuration cannot be read. The text form is the `sharing`
  line: `sharing off`, or `sharing on, …`;
- `runs`: one entry per run, with `id`, `worktree` (the nearest directory
  holding `.git`, else the working directory), `argv`, `class`, `priority`
  (`interactive`, `normal` or `background`, [host pool](host-pool.md); the text form shows it when
  not `normal`; `background` also for a run demoted for having no client,
  [runs](runs.md) "Detach"), `phase`
  (running for a run of one phase; waiting, an explicit exec waiting for its
  command slot ([runs](runs.md)), its command not started; memory, a run
  waiting for memory to recover ([host pool](host-pool.md)), its command not
  started; building, testing,
  done; `unknown` for
  a newer daemon's phase the client does not know), `slots` (the
  host pool's slots it uses: lent to its run pool and not free there, plus
  its command and test slots), `share` (its share of the capacity, [host pool](host-pool.md), a number that
  need not be whole), `waiting_since` (`null` unless the run waits),
  `waiting_for`
  (the ids of the runs it waits for at the worktree lock),
  `attached_clients` (the clients following it now), `detached_since`
  (since when no client follows a run in flight; `null` while one does;
  the text form says `no client for 72s` in place of `0 attached`,
  [runs](runs.md) "Detach"), `rerun_of` (the run a
  rerun reruns, [runs](runs.md) "Reruns"; `null` for any other run, and the text form
  adds `rerun of r17` to the run's state), `started_at`, and
  once it has ended `ended_at` and `exit` (`code`, `signal` on Unix,
  `cancelled`, and `detached` when the daemon cancelled it for having no
  client, which the text form shows as `cancelled (no client)`), else
  `null`. The runs in flight are listed, and the last
  32 runs that ended while no client followed them, as done: nobody else
  was told how they ended. A run whose clients heard its end leaves the
  list; a done run holds no worktree lock and counts as no run in flight
  (for the top-up's quiescence, [host pool](host-pool.md));
- `disk`: `stores`, one entry per store, with `path`, `budget` (B, which
  every store and registered `target/` directory share, in bytes; `null`
  without one), `used` and `by_category` (`incremental`, `deps`,
  `build_scripts`, `fingerprints`, `tool_caches`, `other`, in bytes); and
  `targets`, one entry per registered `target/` directory, with `path`,
  `used` and `by_category`; `scratch`, one entry per scratch copy a cargo
  tool left behind, and `homes`, one entry per isolated Cargo home of a
  worktree ([build store](build-store.md#accounting)), each with the same
  fields; and `crates`, one entry per store's shared crates ([shared
  crates](build-store.md#shared-crates)), with `path` and `used`, what no
  build directory links. `null` when no daemon answers;
- `top_up_blocked`: while slots are missing from the host pool and it is not
  quiet enough to give them back ([host pool](host-pool.md), "Bounded
  top-up"): `since` (seconds since 1970), `slots` missing, `holders` (other
  processes holding the pool; `null` when that cannot be known), `excluded`
  (those heli knows hold no slot) and `direct_runs`. Slots a running bare
  cargo holds show here too; those a retiring daemon holds for its runs do
  not (`direct_runs` is `true` when one cannot tell how many it holds).
  Absent while none are missing. The text form adds a line under `pool`;
- `external_slots`: the host-pool slots in use that no heli daemon took (bare
  cargos, other jobserver clients, lost slots), shown on the `pool` line as
  `(2 external)`. Absent when there are none, or when they cannot be told
  from heli's own (a run draws from the pool directly, or a retiring daemon
  does not say what it holds);
- `retiring`: the daemons that handed over to this one and still serve
  their runs ([handover](daemon.md#handover)), each with `pid`, `version`,
  `since`, `runs` (as in `runs`, as the retiring daemon last wrote
  them) and `held_slots` (the host-pool slots it has taken for them; `null`
  when it cannot count them); with no daemon answering, the client reads them itself. The
  text form has a line for each, `retiring daemon 4242 (0.0.5), handed
  over 120s ago: 2 runs in flight`, then its runs;
- `last_gc`: the daemon's last eviction pass that evicted anything ([eviction](build-store.md#eviction)):
  `at`, and `evicted`, one entry per victim with its `path`, `tier` and
  `bytes`; `null` before the first, and when no daemon answers;
- `unmet_budget`: the budget the daemon's passes cannot meet, while the
  busy directories alone hold more than its target ([eviction](build-store.md#eviction)):
  `budget`, `used`, `busy_dirs`, `busy_bytes` (bytes) and `since`;
  `null` while the budget can be met, and when no daemon answers. The
  text form says it on a `budget` line:
  `budget  100.0 GiB cannot be met for 3600s: 18 busy directories hold 200.0 GiB, more than 85 % of it; live directories are kept whole`.

There is also a rotating log of admissions, loans, saturation, withholdings, top-ups,
drains and evictions, and `cargo heli gc --dry-run`.

**The event log** is `events.log` in the state directory
(`events-<session>.log` on Windows), one JSON object per line, each with `at`
(seconds since 1970, UTC) and `event`:

- `admit`: `run`, `worktree`, `argv`, `class` and `profile` (where the class
  came from: `cargo`, `built-in`, `user`, `repository`, `unknown` or `exec`;
  [runs](runs.md), "Tool profiles");
- `direct`, written by the client for a run it makes itself in the pool:
  `worktree`, `argv` and `profile`;
- `withhold`: `withheld` (after it), `available`, `commit_available` and
  `low_watermark`;
- `return`: `slots`, `available`, `commit_available` and `high_watermark`;
- `top-up` and `drain`: `slots`, `free` (after it) and `target`;
- `out-of-commit`, when a run failed for want of memory
  ([failure modes](failure-modes.md)): `run`, and the least `available` and
  `commit_available` (bytes, `null` without a figure) sampled while it ran;
- `command-slot`, when an explicit exec waited in line at least 100 ms for
  its one command slot (none was free when it asked), or ran without one
  after 5 s: `run`, `acquired` and `wait_ms`;
- `loans`, when a run ends: `run`, `loans` (slots lent to its run pool),
  `taken_back` (slots the broker took back while it had work pending),
  `most` (the most slots it was seen using), `wait_median_ms` and
  `wait_longest_ms` (how long it waited for a lent slot, at most; `null`
  without loans);
- `saturated`, when a spell of [saturation](host-pool.md#saturation) of 5 s or
  more ends: `since` (seconds since 1970), `seconds`, `slots`,
  `most_active` and `most_waiting`;
- `timeouts`, when a nextest run that failed while the pool was saturated
  had tests its slow-timeout killed: `run` and `tests` (`<binary> <test>`);
- `recycle`, when a worktree got an orphan's build directory ([recycling](build-store.md#recycling)):
  `trigger` (`run`, `hook` or `look`), `workspace` and `to` (the new
  workspace, and the build directory's path now), `donor` and `from` (the
  removed workspace, and the path the directory had), `invalidated`
  (the units whose fingerprints the path scan deleted), `mode` (`precise`
  or `conservative`) and `restored` (for precise recycling, the files that
  got their recorded times, else `null`). The hook writes it itself, to the
  log of its logon session's daemon;
- `evict`, for each victim an eviction pass of the daemon's or of `gc`
  renamed into the trash ([eviction](build-store.md#eviction)): `tier`, `path`, `bytes`, `reason`,
  and `floor` (chosen for a volume under its floor, its age waived).

Past `[event_log] max_kb` (default 1024) it becomes `<name>.1`, replacing
the one before, and the next event starts a new file.
