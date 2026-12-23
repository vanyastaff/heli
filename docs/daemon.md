# The daemon

The daemon runs commands as its own user, in the client's working directory
and with the client's environment. Its IPC endpoint (a named pipe with an
owner-only ACL, or a socket with mode 0600) accepts only that user.

The daemon must run in the user's interactive session, never as a service:
runs inherit its session, and tests that drive real windows (flui's live
Win32 tests) need the user's desktop. It is started on demand by a client, or
by the logon registration `cargo heli setup --autostart` makes: a task that
runs only while the user is logged on, or its systemd and launchd
counterparts ([host pool](host-pool.md), "Autostart"). Once that registration exists, clients start
the daemon through it too (below).

**One daemon per user**, and on Windows per logon session: a lock in the
per-user state directory (`%LOCALAPPDATA%\heli`, `$XDG_STATE_HOME/heli` or
`~/.local/state/heli`) admits one. Named pipes are visible machine-wide,
unlike semaphores, so the Windows endpoint carries the session:
`\\.\pipe\heli-<hash of the state directory>-<session id>`. `HELI_STATE_DIR`
and `HELI_ENDPOINT` override both, and `HELI_POOL` and `HELI_CONFIG` the host
pool ([host pool](host-pool.md)) and the configuration file ([runs](runs.md)), which is how tests isolate their
daemons. A client resolves them, relative paths against its own working
directory, and passes them to the daemon it starts. `HELI_SCHTASKS`,
`HELI_SYSTEMCTL` and `HELI_LAUNCHCTL` name the programs heli runs as
`schtasks`, `systemctl` and `launchctl` ([host pool](host-pool.md), "Autostart"); tests point them
at a fake, so that none registers anything with the real ones.

On Windows, a process an MSIX-packaged app starts sees `%LOCALAPPDATA%`
and `%APPDATA%` through package virtualization: the default state
directory and configuration are then the app's own, under
`...\Packages\<family>\LocalCache\`. Such a child need not have the
package's identity (`GetCurrentPackageFullName` can say it has none). The
path the file system gives for the file is the test, which `doctor` and
`ensure` run: a canonical path in a package's `LocalCache` that the spelled
one is not. Both then say to set `HELI_STATE_DIR` and `HELI_CONFIG` outside
`AppData` for every process (#70).

**The endpoint.** On Windows, a pipe whose DACL allows the user's SID alone
(without one, Everyone may read), which rejects remote clients and is
created as the first instance, so the daemon never joins a pipe someone else
created. The daemon sets its owner to the user's SID, elevated or not (an
elevated process would otherwise give it to the Administrators group). A
client connects at identification level and talks only to a pipe owned by
its own user's SID, elevated or not: never to one owned by the
Administrators group, which any administrator's elevated process can
create. On Unix, a socket with mode 0600 in the 0700 state directory; a
client talks only to a socket owned by its uid.

**The protocol** starts with a handshake frozen across versions: `HELI` and
the protocol version, each way. On a mismatch the client runs the command
directly, with one warning line. A client newer than the daemon also asks it
to retire: the daemon takes no new runs and exits once its runs in flight
have finished, so the next call starts a current daemon. With runs in
flight it hands over at once ([below](#handover)). As it exits it
first stops listening and releases the state directory's lock: the process
itself may take a while to be gone (seen to take over 10 s on a loaded
Windows host), and until then it would hold its endpoint, where a client
would connect and get no answer, and the lock, which a new daemon needs.
An older client asks
nothing, so two installed versions never take turns retiring each other's
daemon. The current protocol is 2: a dependency-epoch request must never be
accepted by an old daemon that ignores its optional ownership field. A daemon
answers a request it does not know (one a newer client added, such as `log`)
with "unsupported", and the client treats that like a mismatch from an older
daemon. It asks the daemon to retire and does without it, after one warning
line: it runs the command, or reads the run log, itself. Fields added to a
message are optional, so both sides still read each other's: a run request
without a class ([runs](runs.md)) comes from a client older than run classes, its run
counts as exec, and the daemon does not send it the "waiting" message, which
it could not read. Values added to a set are read as unknown: a run's phase
or class in `status` that the client does not know shows as `unknown` and
as no class, and a reply it does not know is skipped while it follows a run
(elsewhere it is an answer it did not expect). A daemon still sends a new
reply only to a client whose request says it reads it.

The handshake has 5 s, and so has the first answer to the run. A daemon
acknowledges a run (`Preparing`) as soon as it has read it, before it
admits it: on a loaded host admission has taken longer than 5 s with 32
calls at once, and a call that gave up then ran its command itself, beside
the daemon's runs. A daemon that says nothing within 5 s of the request is
taken for a hung one, and the call runs directly. A refusal that hands over
([below](#handover)) has the client connect again for 5 s from that refusal.

**Upgrading.** `cargo heli self-upgrade [--now [--yes]] [--to <version> |
--path <dir>]` installs the new version into `<state directory>/upgrade`
(`cargo install cargo-heli --locked --force --root …`, with
`CARGO_MAKEFLAGS` unset so that the build does not wait on a saturated
pool), moves it into the running program's place, and runs `restart` with
the new program. `cargo install` alone cannot do the middle step while
anything runs the program: on Windows a mapped image can be neither
overwritten nor deleted, and the daemon and every client waiting on a run
are such images (the install then leaves `cargo-heli <version> = []` in the
Cargo home's `.crates.toml`, and no program). A mapped image can be
renamed, so the old program goes aside as `<name>.old-<version>` beside the
new one, and the next upgrade deletes it once nothing runs it. Elsewhere
the new file is renamed over the old one, and the processes running it keep
their inode. `doctor` says when the daemon is older than the client
(`status` does too), when `.crates.toml` records such a failed install, and
when an old program is still beside the new one. The Cargo home's own
records are cargo's: `cargo install --list` keeps naming the version cargo
installed there.

<a id="handover"></a>**Handover** (#126). A daemon asked to retire (`stop`,
`restart`, `self-upgrade`, a newer client) with runs in flight does not
make the host wait for them: under a saturated pool they took 25 to 64
minutes, and every new run meanwhile ran directly, with no record, run
pool, test slots, result cache, `status`, `log` or `cancel`. It hands
over instead, from its main thread:

1. it stops listening, writes its record in `retiring/` in the state
   directory (`retiring-<session>/` on Windows: `<pid>.json`, its version,
   since when, its runs in flight as `status` shows them, and the host-pool
   slots it has taken for them, rewritten as they change), releases the pool's lock on Unix (a semaphore has none) and
   the state directory's lock, so the next client starts a new daemon at
   once, which adopts the pool;
2. it stops governing the pool (it returns the slots it withheld; top-up
   and drain are the new daemon's, whose quiescence check waits while the old
   daemon or any command guardian still holds the pool open) and keeping the
   store, which the new daemon's accountant does;
3. it serves its runs to their end, lending them slots from the host pool
   as before, and exits once their clients have heard how they ended.

It holds `<pid>.lock` in `retiring/` for as long as it lives, so a record
whose daemon was killed is told apart and removed, whatever process has
its pid now. A client the retiring daemon refuses meanwhile (the moment
between the request to retire and the end of listening) is told so, and
connects again within 5 s, which reaches or starts the new daemon. The new
daemon's `status` lists the retiring daemons and their runs (`retiring`;
with no daemon at all, the client reads the records itself), `log` reads
their records from disk, and `cancel` of one of their runs leaves a
`<pid>.cancel-<run>` request that the retiring daemon acts on within
200 ms. With no new daemon, `cancel` leaves that request itself, and
`stop --now` cancels the retiring daemons' runs along with the daemon's,
naming them when it asks (`stop` without `--now` says whose runs go on). On Windows the retiring daemon's clients keep their instances of
the pipe, so the pipe stays, with every instance taken: a client that
finds it busy and a retiring daemon alive starts the new daemon as when
there is no pipe, and the new daemon creates its instances of that pipe
instead of a first one, only while a retiring daemon lives.

The worktree lock ([runs](runs.md), "Worktree lock") holds across the
two: the retiring record lists each run's worktree, class and, for a keyed
run, a digest of the source state it was admitted with, and a run of the
new daemon waits for those in its worktree that conflict with it, saying
so on stderr and in `status` (`waiting_for`). It looks again every 200 ms.
The new daemon's log retention skips the records of the runs that record
lists, and the retiring daemon prunes none.
A retiring daemon that cannot write its record holds nothing for the new
one, and says so in its log.

Each broker counts only its own runs, and sees the other's as bare cargo,
so shares are approximate until the old runs end. A client of the same
command as an old run in flight starts a run of its own on the new daemon,
rather than attach to the old one.

**Starting on demand.** When no daemon answers, the client starts one, and
any client falls back to running the command directly when the daemon does
not start, listen or answer within 5 s. A daemon it started that still runs
gets up to 30 s to listen: on a loaded host a debug or busy daemon can take
longer than 5 s, and giving up then would run the command outside the pool
when the host is busiest (and fail `self-upgrade`). Once the process it
watches has exited, or when the registration started the daemon and there
is nothing to watch, the 5 s hold.

- The client starts `cargo heli daemon --detach`, which starts the daemon and
  exits once it listens. The daemon's parent is then gone, so no tree walk
  from the client reaches it; the client goes on only once that stage has
  exited, within the same 5 s. Agent harnesses stop a command by killing its
  process tree found through parent processes: observed with Claude Code on
  Windows, where stopping a command killed the client, the daemon it had
  started directly, and that daemon's run.
- A daemon that finds the lock held exits at once (code 3). The holder may
  be starting, and will listen; or going away, killed or retired, and
  holding the lock until its process is gone, after its endpoint has gone.
  So while nothing listens, `daemon --detach` starts the daemon again, after
  a pause that grows from 50 ms to 400 ms, within the same 5 s. A daemon
  that finds its pipe already there on Windows (a predecessor's last
  connections, as its process goes) tries again to create it within 5 s too.
- An endpoint that is there but busy (on Windows every instance of the pipe
  taken: between two of the daemon's accepts, or on a host so loaded that
  the daemon has not run since) is a daemon, not an absent one: the client
  waits for a free instance and tries again, within the same 5 s as for an
  answer, and only then runs the command directly. The daemon creates the
  next instance before it serves the client it accepted, and creates its
  pipe only once it is ready to accept.
- It inherits no handle from the client (on Windows it is started with
  `CreateProcessW` and no inheritance, since the standard library lets a
  child inherit every inheritable handle). A daemon holding the client's
  stdout would keep an agent's tool call waiting until the daemon exits.
- It runs in the state directory, so it keeps no worktree busy, and leads a
  process group (Unix) or has a console of its own without a window
  (Windows), so the client's Ctrl-C does not reach it.
- On Windows it leaves the client's job object when the job allows breakaway.
  Claude Code's does not: its one job holds the whole app and every command
  it runs, with no kill-on-close limit, so a daemon started from an agent's
  command stays in that job and outlives the command. A harness that
  terminated that job as a whole would take the daemon and every run with
  it; only a daemon started outside the job, by the logon task, avoids that
  ([failure modes](failure-modes.md)). Hence the next point.
- **Through the registration.** When `setup --autostart` has registered the
  daemon for the client's own program and locations (its record in the state
  directory says which), the client does not start the daemon itself: it asks
  the service manager to (`schtasks /Run /TN <task>`,
  `systemctl --user start heli.service`,
  `launchctl kickstart gui/<uid>/<label>`), with no stdio, and waits for the
  daemon to listen within the same 5 s. That daemon belongs to the service
  manager, outside any agent's job, process tree or control group. A client
  that asked never also starts one: if none listens in time, it runs the
  command directly. When there is no such record (no registration, another
  program such as a second install, other locations), or the service manager
  refuses or does not answer within 5 s (the registration was removed behind
  heli's back), the client starts the daemon itself, as above.

**A run** is a child of the daemon, started in the client's working
directory with exactly the client's environment and no stdin, as the first
process of a process tree of its own ([runs](runs.md), lifecycle step 4). Its stdout and
stderr stream back to the client through the run's record, and the client
exits with the run's code (on Unix, of its signal). The run belongs to the
daemon: a client that goes away does not stop it. A run is over when its
process exits: output still arriving within 500 ms is forwarded, and
processes it left behind holding its pipes do not hold the client. The
daemon tells the client when it accepts the run, and again when the run's
command has started (its first process, after any wait for the worktree
lock or for recycling, [runs](runs.md)): a client that loses the daemon in between runs
the command itself, after one warning line, since the command never
started. Once the daemon has said the command started, the client never
runs it itself: if the daemon is lost then, it exits 1. A client asks for
the second message in its run request, and a
daemon older than it says in its first that none follows: with one, the
run counts as started once accepted, as before.
