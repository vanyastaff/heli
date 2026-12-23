//! The host pool (docs/host-pool.md): the daemon owns one jobserver with N
//! slots, and every run draws from it.

mod support;

use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;

use support::{ConcurrencyLog, Fixture, Interval, assert_success, runs};

/// Runs `echo-args` through heli, which starts the fixture's daemon.
fn start_daemon(fixture: &Fixture) {
    let echo = fixture.echo_args();
    let output = fixture
        .heli(["exec", "--"])
        .arg(&echo)
        .output()
        .expect("run heli");
    assert_success(&output, "cargo heli exec");
}

/// `status --json` reports the pool: the slots set in the configuration,
/// all free while nothing builds. Without a daemon there is no pool.
#[test]
fn status_reports_the_pools_slots() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 3\n");
    assert!(fixture.status()["pool"].is_null(), "no daemon, no pool");

    start_daemon(&fixture);
    assert_eq!(
        fixture.status()["pool"],
        json!({"slots": 3, "free": 3, "withheld": 0, "in_use": 0})
    );
}

/// The value of `name` that `echo-args`, run through heli with `configure`,
/// saw: its `env <name>=…` line.
fn seen_by_a_run(fixture: &Fixture, name: &str, configure: impl Fn(&mut Command)) -> String {
    let echo = fixture.echo_args();
    let mut heli = fixture.heli(["exec", "--"]);
    heli.arg(&echo).env("ECHO_ENV", name);
    configure(&mut heli);
    let output = heli.output().expect("run heli");
    assert_success(&output, "cargo heli exec");
    String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned()
}

/// Every run gets `CARGO_MAKEFLAGS` pointing at a run pool of its own, in
/// place of the client's own: the host pool's name (on Windows a semaphore,
/// elsewhere `fifo:<path>`) followed by `-<run id>`.
#[test]
fn a_run_draws_from_a_run_pool_of_its_own() {
    let fixture = Fixture::new("basic");
    let pool = fixture.pool().into_string().expect("a Unicode pool name");
    let auth = if cfg!(windows) {
        pool
    } else {
        format!("fifo:{pool}")
    };
    let prefix = format!("env CARGO_MAKEFLAGS=Some(\"-j --jobserver-auth={auth}-r");
    let run_of = |seen: &str| -> u64 {
        seen.strip_prefix(&prefix)
            .and_then(|rest| rest.strip_suffix("\")"))
            .and_then(|run| run.parse().ok())
            .unwrap_or_else(|| panic!("not a run pool of {auth}: {seen}"))
    };
    let first = run_of(&seen_by_a_run(&fixture, "CARGO_MAKEFLAGS", |_| {}));
    let replaced = run_of(&seen_by_a_run(&fixture, "CARGO_MAKEFLAGS", |heli| {
        heli.env("CARGO_MAKEFLAGS", "-j8");
    }));
    assert_ne!(first, replaced, "each run has a pool of its own");
}

/// A run's environment holds `HELI_RUN`, its run id.
#[test]
fn a_run_knows_its_id() {
    let fixture = Fixture::new("basic");
    let echo = fixture.echo_args();
    let gate = fixture.path("gate");
    let mut heli = fixture.heli(["exec", "--"]);
    heli.arg(&echo)
        .env("ECHO_ENV", "HELI_RUN")
        .env("ECHO_WAIT_FOR", &gate)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let run = heli.spawn().expect("start heli");
    let status = fixture.wait_for_status("the run", |status| runs(status).len() == 1);
    let id = runs(&status)[0]["id"]
        .as_str()
        .expect("a run id")
        .to_owned();
    std::fs::write(&gate, "").expect("open the gate");
    let output = run.wait_with_output().expect("wait for heli");
    assert_success(&output, "cargo heli exec");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("env HELI_RUN=Some({id:?})\n")
    );
}

/// An explicit exec holds one command slot even when its program knows
/// nothing of the jobserver. A second exec starts only once the first has
/// returned that slot, and says how long it waited.
#[test]
fn an_exec_without_a_jobserver_holds_a_command_slot() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 1\n");
    let echo = fixture.echo_args();
    let starts = fixture.path("starts");
    let start = |name: &str| {
        let gate = fixture.path(&format!("{name}.gate"));
        let child = fixture
            .heli(["exec", "--"])
            .arg(&echo)
            .env("ECHO_STARTS", &starts)
            .env("ECHO_WAIT_FOR", &gate)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start heli exec");
        (child, gate)
    };
    let started = |count: usize| {
        std::fs::read_to_string(&starts).is_ok_and(|text| text.lines().count() == count)
    };
    let (first, first_gate) = start("first");
    let status = fixture.wait_for_status("the first exec's command slot", |status| {
        runs(status).len() == 1 && runs(status)[0]["slots"] == 1
    });
    assert_eq!(status["pool"]["free"], 0, "{status}");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !started(1) {
        assert!(Instant::now() < deadline, "the first exec never started");
        std::thread::sleep(Duration::from_millis(20));
    }

    let (second, second_gate) = start("second");
    // Once the daemon has the second run it asks for the slot; on a busy
    // machine its client takes longer than any fixed wait to get there.
    fixture.wait_for_status("the second exec to be listed", |status| {
        runs(status).len() == 2
    });
    std::thread::sleep(Duration::from_millis(400));
    assert!(started(1), "the second exec started without a slot");
    std::fs::write(first_gate, "").expect("release the first exec");
    assert_success(
        &first.wait_with_output().expect("wait for the first exec"),
        "the first exec",
    );
    fixture.wait_for_status("the second exec's command slot", |status| {
        runs(status).len() == 1 && runs(status)[0]["slots"] == 1
    });
    while !started(2) {
        assert!(Instant::now() < deadline, "the second exec never started");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::fs::write(second_gate, "").expect("release the second exec");
    let second = second.wait_with_output().expect("wait for the second exec");
    assert_success(&second, "the second exec");
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("got a command slot after"),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let waits = fixture.events_named("command-slot");
    assert!(
        waits.iter().any(|event| {
            event["acquired"] == true && event["wait_ms"].as_u64().is_some_and(|ms| ms >= 200)
        }),
        "{waits:?}"
    );
    assert_eq!(fixture.status()["pool"]["free"], 1);
}

/// Lack of a command slot delays an exec, but never keeps it from running:
/// after the bounded wait it proceeds without one and says so.
#[test]
fn an_exec_runs_without_a_command_slot_after_the_bounded_wait() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 1\n");
    let echo = fixture.echo_args();
    let gate = fixture.path("gate");
    let holder = fixture
        .heli(["exec", "--"])
        .arg(&echo)
        .env("ECHO_WAIT_FOR", &gate)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the slot holder");
    fixture.wait_for_status("the holder's command slot", |status| {
        runs(status).len() == 1 && runs(status)[0]["slots"] == 1
    });

    let waiting = fixture
        .heli(["exec", "--"])
        .arg(&echo)
        .output()
        .expect("run the waiting exec");
    assert_success(&waiting, "an exec without a command slot");
    // The 5 s bound, and whatever a loaded host adds to it (5.1 s on CI).
    let stderr = String::from_utf8_lossy(&waiting.stderr);
    let waited: f64 = stderr
        .split_once("no command slot after ")
        .and_then(|(_, rest)| rest.split_once("s; running without one"))
        .and_then(|(seconds, _)| seconds.parse().ok())
        .unwrap_or_else(|| panic!("no fallback notice: {stderr}"));
    assert!((5.0..30.0).contains(&waited), "{stderr}");
    std::fs::write(gate, "").expect("release the slot holder");
    assert_success(
        &holder.wait_with_output().expect("wait for the slot holder"),
        "the slot holder",
    );
}

/// A nested explicit exec shares its ancestor's accounted progress instead of
/// waiting for a second command slot from the same one-slot pool.
#[test]
fn a_nested_exec_does_not_need_a_second_command_slot() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 1\n");
    let echo = fixture.echo_args();
    let gate = fixture.path("gate");
    let outer = fixture
        .heli(["exec", "--"])
        .arg(env!("CARGO_BIN_EXE_cargo-heli"))
        .arg("exec")
        .arg("--")
        .arg(echo)
        .env("ECHO_WAIT_FOR", &gate)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the nested execs");
    let status = fixture.wait_for_status("both nested exec runs", |status| {
        runs(status).len() == 2
            && runs(status)
                .iter()
                .map(|run| run["slots"].as_u64().unwrap_or(0))
                .sum::<u64>()
                == 1
    });
    assert!(
        runs(&status).iter().any(|run| run["slots"] == 1),
        "{status}"
    );
    std::fs::write(gate, "").expect("release the nested exec");
    let output = outer.wait_with_output().expect("wait for the nested execs");
    assert_success(&output, "nested execs in a one-slot pool");
    assert!(
        !String::from_utf8_lossy(&output.stderr).contains("no command slot"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Starts an exec of `echo` that waits for the gate `<name>.gate`, with
/// `env` added: what its parent run would give it, for a nested one.
fn start_exec(
    fixture: &Fixture,
    echo: &std::path::Path,
    name: &str,
    env: &[(&str, &str)],
) -> (Child, std::path::PathBuf) {
    let gate = fixture.path(&format!("{name}.gate"));
    let mut command = fixture.heli(["exec", "--"]);
    command
        .arg(echo)
        .env("ECHO_STARTS", fixture.path(&format!("{name}.starts")))
        .env("ECHO_WAIT_FOR", &gate)
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    (command.spawn().expect("start heli exec"), gate)
}

/// Opens `gate` and checks the exec ended well.
fn finish_exec((child, gate): (Child, std::path::PathBuf)) {
    std::fs::write(gate, "").expect("release the exec");
    assert_success(&child.wait_with_output().expect("wait"), "cargo heli exec");
}

/// An exec cancelled while it waits for its command slot never starts, and
/// does not sit out the rest of the wait; `status` shows it waiting.
#[test]
fn an_exec_cancelled_while_waiting_for_its_slot_never_starts() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 1\n");
    let echo = fixture.echo_args();
    let holder = start_exec(&fixture, &echo, "holder", &[]);
    fixture.wait_for_status("the holder's command slot", |status| {
        runs(status).len() == 1 && runs(status)[0]["slots"] == 1
    });
    let (waiter, gate) = start_exec(&fixture, &echo, "waiter", &[]);
    let status = fixture.wait_for_status("the waiter to wait for its slot", |status| {
        runs(status).len() == 2 && runs(status).iter().any(|run| run["phase"] == "waiting")
    });
    let id = runs(&status)
        .iter()
        .find(|run| run["phase"] == "waiting")
        .and_then(|run| run["id"].as_str().map(str::to_owned))
        .expect("the waiting run's id");
    let cancelled_at = Instant::now();
    let cancelled = fixture
        .heli(["cancel", &id])
        .output()
        .expect("run heli cancel");
    assert_success(&cancelled, "cargo heli cancel");
    let output = waiter.wait_with_output().expect("wait for the waiter");
    assert!(
        cancelled_at.elapsed() < Duration::from_secs(3),
        "the cancelled exec sat out its wait: {:?}",
        cancelled_at.elapsed()
    );
    std::fs::write(gate, "").expect("open the gate");
    assert!(!output.status.success(), "{output:?}");
    assert!(
        !fixture.path("waiter.starts").exists(),
        "the cancelled command was started"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("running without one"), "{stderr}");
    finish_exec(holder);
}

/// An exec's ancestor accounts for the progress of one child at a time: a
/// second concurrent child takes a command slot of its own.
#[test]
fn a_nested_exec_fan_out_takes_slots_past_the_first_child() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 3\n");
    let echo = fixture.echo_args();
    let parent = start_exec(&fixture, &echo, "parent", &[]);
    let status = fixture.wait_for_status("the parent's command slot", |status| {
        runs(status).len() == 1 && runs(status)[0]["slots"] == 1
    });
    let id = runs(&status)[0]["id"].as_str().expect("an id").to_owned();
    // As the parent's command would start them.
    let inside = [("HELI_RUN", id.as_str()), ("HELI_DEPTH", "1")];
    let slots = |status: &serde_json::Value| -> u64 {
        runs(status)
            .iter()
            .map(|run| run["slots"].as_u64().unwrap_or(0))
            .sum()
    };
    let first = start_exec(&fixture, &echo, "first", &inside);
    wait_for_start(&fixture, "first");
    assert_eq!(slots(&fixture.status()), 1, "the parent's slot covers it");
    let second = start_exec(&fixture, &echo, "second", &inside);
    wait_for_start(&fixture, "second");
    let status = fixture.status();
    assert_eq!(slots(&status), 2, "{status}");

    // With the first gone, the next child is covered again.
    finish_exec(first);
    let third = start_exec(&fixture, &echo, "third", &inside);
    wait_for_start(&fixture, "third");
    let status = fixture.status();
    assert_eq!(slots(&status), 2, "{status}");
    finish_exec(second);
    finish_exec(third);
    finish_exec(parent);
}

/// An exec that ran out of its wait holds no slot of its own, so it covers
/// no child either: a command started inside it asks for one.
#[test]
fn an_exec_without_a_command_slot_covers_no_child() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 1\n");
    let echo = fixture.echo_args();
    let holder = start_exec(&fixture, &echo, "holder", &[]);
    fixture.wait_for_status("the holder's command slot", |status| {
        runs(status).len() == 1 && runs(status)[0]["slots"] == 1
    });
    let parent = start_exec(&fixture, &echo, "parent", &[]);
    // It starts once its wait has run out.
    wait_for_start(&fixture, "parent");
    let status = fixture.status();
    let id = runs(&status)
        .iter()
        .find(|run| run["slots"] == 0)
        .and_then(|run| run["id"].as_str().map(str::to_owned))
        .expect("the parent's id");

    let inside = [("HELI_RUN", id.as_str()), ("HELI_DEPTH", "1")];
    let child = start_exec(&fixture, &echo, "child", &inside);
    fixture.wait_for_status("the child to wait for a slot of its own", |status| {
        runs(status).len() == 3 && runs(status).iter().any(|run| run["phase"] == "waiting")
    });
    finish_exec(holder);
    wait_for_start(&fixture, "child");
    finish_exec(child);
    finish_exec(parent);
}

/// `HELI_COMMAND_SLOT=0` runs an exec without a command slot, and without
/// waiting for one while another holds the only slot: for a command that
/// only waits or watches.
#[test]
fn an_exec_can_decline_its_command_slot() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 1\n");
    let echo = fixture.echo_args();
    let holder = start_exec(&fixture, &echo, "holder", &[]);
    fixture.wait_for_status("the holder's command slot", |status| {
        runs(status).len() == 1 && runs(status)[0]["slots"] == 1
    });
    let started = Instant::now();
    let (idle, gate) = start_exec(&fixture, &echo, "idle", &[("HELI_COMMAND_SLOT", "0")]);
    wait_for_start(&fixture, "idle");
    // Well under the wait for a command slot (5 s).
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "it waited for a slot: {:?}",
        started.elapsed()
    );
    std::fs::write(gate, "").expect("release the exec");
    let output = idle.wait_with_output().expect("wait for the exec");
    assert_success(&output, "an exec that declined its slot");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("running without one"), "{stderr}");
    finish_exec(holder);
}

/// Waits until the exec `name` of [`start_exec`] has started its command.
fn wait_for_start(fixture: &Fixture, name: &str) {
    let starts = fixture.path(&format!("{name}.starts"));
    let deadline = Instant::now() + Duration::from_secs(20);
    while !starts.exists() {
        assert!(Instant::now() < deadline, "{name} never started");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A daemon crash does not make a surviving exec's command slot free. An
/// immediate second exec waits beyond the governor's two-second quiet window,
/// until the old command has ended; the adopted pool later recovers.
#[test]
fn a_daemon_crash_does_not_free_a_live_execs_command_slot() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 1\n");
    let echo = fixture.echo_args();
    let starts = fixture.path("starts");
    let start = |name: &str| {
        let gate = fixture.path(&format!("{name}.gate"));
        let child = fixture
            .heli(["exec", "--"])
            .arg(&echo)
            .env("ECHO_STARTS", &starts)
            .env("ECHO_WAIT_FOR", &gate)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start heli exec");
        (child, gate)
    };
    let started = |count: usize| {
        std::fs::read_to_string(&starts).is_ok_and(|text| text.lines().count() == count)
    };
    let (first, first_gate) = start("first");
    let status = fixture.wait_for_status("the first exec's command slot", |status| {
        runs(status).len() == 1 && runs(status)[0]["slots"] == 1 && started(1)
    });
    let daemon = support::daemon_pid(&status).expect("a daemon");
    support::kill_process(daemon);
    fixture.wait_for_status("the daemon to be gone", |status| status["daemon"].is_null());
    let _disconnected = first
        .wait_with_output()
        .expect("wait for the disconnected client");

    let (second, second_gate) = start("second");
    std::thread::sleep(Duration::from_secs(3));
    let started_early = started(2);
    // Open both gates before asserting, so a failure leaves no orphan waiting.
    std::fs::write(first_gate, "").expect("release the surviving exec");
    std::fs::write(second_gate, "").expect("release the second exec");
    let second = second.wait_with_output().expect("wait for the second exec");
    assert_success(&second, "the second exec after the daemon crash");
    assert!(started(2), "the second exec never started");
    assert!(
        !started_early,
        "the surviving exec's command slot was freed while it was still running"
    );
    fixture.wait_for_status("the adopted pool to recover", |status| {
        runs(status).is_empty() && status["pool"]["free"] == 1
    });
}

/// `cargo heli build --quiet` of the three `slow-*` crates in the target
/// directory `target` of its own, its build scripts logging to `log` and
/// sleeping `sleep_ms`, started in the background.
fn start_slow_build(fixture: &Fixture, target: &str, log: &ConcurrencyLog, sleep_ms: u64) -> Child {
    let mut build = fixture.heli(["build", "--quiet"]);
    build
        .args(["-p", "slow-a", "-p", "slow-b", "-p", "slow-c"])
        .env("CARGO_TARGET_DIR", fixture.path(target))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    log.attach(&mut build, sleep_ms);
    build.spawn().expect("start heli")
}

/// With N = 2, three builds started together (each in a target directory of
/// its own, so cargo does not serialize them) never run more than N + 3 jobs
/// at once: each cargo has one job of its own beyond the pool. Each also
/// starts its first build script before the others have finished.
#[test]
fn concurrent_builds_share_the_pool() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 2\n");
    start_daemon(&fixture);
    let logs: Vec<ConcurrencyLog> = (0..3)
        .map(|build| fixture.concurrency_log_named(&format!("build-{build}")))
        .collect();
    // Compiled beforehand: what is measured is the scheduling of the build
    // scripts, not how fast this machine compiles them.
    for (build, log) in logs.iter().enumerate() {
        log.warm_slow_crates(&fixture, &format!("target-{build}"));
    }
    let builds: Vec<Child> = logs
        .iter()
        .enumerate()
        .map(|(build, log)| start_slow_build(&fixture, &format!("target-{build}"), log, 4000))
        .collect();
    for build in builds {
        assert_success(&build.wait_with_output().expect("wait"), "cargo heli build");
    }

    let scripts: Vec<Vec<Interval>> = logs.iter().map(ConcurrencyLog::intervals).collect();
    for (build, intervals) in scripts.iter().enumerate() {
        assert_eq!(intervals.len(), 3, "build {build}: {intervals:?}");
    }
    let most = support::max_overlap(&scripts.concat());
    assert!(
        most <= 2 + 3,
        "{most} build scripts ran at once: {scripts:?}"
    );
    for (build, intervals) in scripts.iter().enumerate() {
        let first_start = intervals.iter().map(|script| script.start).min();
        for (other, others) in scripts
            .iter()
            .enumerate()
            .filter(|(other, _)| *other != build)
        {
            let last_end = others.iter().map(|script| script.end).max();
            assert!(
                first_start < last_end,
                "build {build} waited for build {other} to finish: {scripts:?}"
            );
        }
    }
}

/// Polls `done` until it holds; panics after 60 s, naming `what` it waited
/// for.
fn wait_until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A daemon that dies during a build is replaced by one that adopts its
/// pool rather than making a second one. With N = 2 and the build's three
/// build scripts running (one on its cargo's own job, two on pool slots),
/// the new daemon's `status` agrees with the log: both slots in use. Once
/// the build is over, both come back, and no more.
///
/// The build is a bare cargo on the host pool: slots lent to a heli run's
/// own pool by a daemon that died come back only through the top-up.
#[test]
fn a_restarted_daemon_adopts_the_pool() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 2\n");
    let echo = fixture.echo_args();
    start_daemon(&fixture);
    let log = fixture.concurrency_log();
    let mut build = fixture.cargo(["build", "--quiet"]);
    build
        .args(["-p", "slow-a", "-p", "slow-b", "-p", "slow-c"])
        .env("CARGO_TARGET_DIR", fixture.path("target-slow"))
        .env("CARGO_MAKEFLAGS", fixture.makeflags())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // The scripts run until the gate opens, not for a fixed time: killing
    // the daemon and starting another can outlast any fixed time on a
    // loaded host.
    let gate = fixture.path("stamp-gate");
    log.attach(&mut build, 0);
    build.env("HELI_FIXTURE_STAMP_GATE", &gate);
    let build = build.spawn().expect("start cargo");
    wait_until("three build scripts at once", || log.running() == 3);

    let daemon = fixture.daemon_pid().expect("a daemon");
    support::kill_process(daemon);
    fixture.wait_for_status("the daemon to be gone", |status| status["daemon"].is_null());
    let output = fixture
        .heli(["exec", "--"])
        .arg(&echo)
        .output()
        .expect("run heli");
    assert_success(&output, "a call that starts a new daemon");
    let status = fixture.status();
    let still_running = log.running();
    assert_ne!(support::daemon_pid(&status), Some(daemon), "a new daemon");
    assert_eq!(
        still_running, 3,
        "the scripts ran on as the status was taken"
    );
    assert_eq!(
        status["pool"],
        json!({"slots": 2, "free": 0, "withheld": 0, "in_use": 2}),
        "{still_running} scripts hold the pool's 2 slots"
    );

    // The bare cargo never needed the daemon.
    std::fs::write(&gate, "").expect("open the gate");
    assert_success(&build.wait_with_output().expect("wait"), "cargo build");
    let rlibs = ["slow_a", "slow_b", "slow_c"].map(|name| {
        fixture
            .path("target-slow")
            .join("debug")
            .join(format!("lib{name}.rlib"))
    });
    wait_until("the build to finish", || {
        rlibs.iter().all(|rlib| rlib.is_file())
    });
    let status = fixture.wait_for_status("the slots to come back", |status| {
        status["pool"]["in_use"] == 0
    });
    assert_eq!(
        status["pool"],
        json!({"slots": 2, "free": 2, "withheld": 0, "in_use": 0})
    );
    assert_eq!(pool_openings(&fixture), ["created", "adopted"]);
}

/// How each daemon of `fixture` found its pool, as its log says: `created`
/// or `adopted`, oldest first.
fn pool_openings(fixture: &Fixture) -> Vec<&'static str> {
    daemon_log(fixture)
        .lines()
        .filter(|line| line.contains("] pool "))
        .map(|line| {
            if line.contains(": created, ") {
                "created"
            } else if line.contains(": adopted, ") {
                "adopted"
            } else {
                panic!("a pool line that says neither: {line}")
            }
        })
        .collect()
}

/// A pool that another process holds, with one slot taken, as a cargo would
/// hold it.
struct Holder {
    #[cfg(windows)]
    semaphore: std::os::windows::io::OwnedHandle,
    #[cfg(unix)]
    fifo: std::fs::File,
}

impl Holder {
    /// Opens the pool `name` as cargo's jobserver does, and takes a slot.
    #[cfg(windows)]
    fn take(name: &std::ffi::OsStr) -> Self {
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::io::FromRawHandle;

        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::{
            OpenSemaphoreW, SEMAPHORE_MODIFY_STATE, SYNCHRONIZATION_SYNCHRONIZE,
            WaitForSingleObject,
        };

        let wide: Vec<u16> = name.encode_wide().chain([0]).collect();
        // SAFETY: `wide` is NUL-terminated; the handle is owned below.
        let handle = unsafe {
            OpenSemaphoreW(
                SYNCHRONIZATION_SYNCHRONIZE | SEMAPHORE_MODIFY_STATE,
                0,
                wide.as_ptr(),
            )
        };
        assert!(!handle.is_null(), "open the semaphore");
        // SAFETY: a semaphore handle just opened.
        let taken = unsafe { WaitForSingleObject(handle, 0) };
        assert_eq!(taken, WAIT_OBJECT_0, "take a slot");
        Self {
            // SAFETY: the handle is this holder's from here on.
            semaphore: unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle) },
        }
    }

    /// Opens the pool `name` as cargo's jobserver does, and takes a slot.
    #[cfg(unix)]
    fn take(name: &std::ffi::OsStr) -> Self {
        use std::io::Read;
        let mut fifo = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(name)
            .expect("open the FIFO");
        fifo.read_exact(&mut [0u8]).expect("take a slot");
        Self { fifo }
    }

    /// Gives the slot back.
    #[cfg(windows)]
    fn give_back(&self) {
        use std::os::windows::io::AsRawHandle;
        // SAFETY: a semaphore handle with SEMAPHORE_MODIFY_STATE.
        let released = unsafe {
            windows_sys::Win32::System::Threading::ReleaseSemaphore(
                self.semaphore.as_raw_handle(),
                1,
                std::ptr::null_mut(),
            )
        };
        assert_ne!(released, 0, "give the slot back");
    }

    /// Gives the slot back.
    #[cfg(unix)]
    fn give_back(&self) {
        use std::io::Write;
        (&self.fifo).write_all(b"|").expect("give the slot back");
    }
}

/// A pool that some process still holds, with a slot taken, is adopted as it
/// is by the next daemon: the slot is in use, and comes back to the same
/// pool. On Windows the semaphore also keeps the size it was made with,
/// whatever the configuration now says.
#[test]
fn a_held_pool_is_adopted_as_it_is() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 2\n");
    // The holder is no process the top-up's scan sees; with the governor's
    // clock standing still, no top-up counts its slot as lost.
    fixture.set_clock(0);
    start_daemon(&fixture);
    let holder = Holder::take(&fixture.pool());
    let daemon = fixture.daemon_pid().expect("a daemon");
    support::kill_process(daemon);
    fixture.wait_for_status("the daemon to be gone", |status| status["daemon"].is_null());
    if cfg!(windows) {
        fixture.configure("[pool]\nslots = 5\n");
    }

    start_daemon(&fixture);
    assert_eq!(
        fixture.status()["pool"],
        json!({"slots": 2, "free": 1, "withheld": 0, "in_use": 1})
    );
    holder.give_back();
    assert_eq!(
        fixture.status()["pool"],
        json!({"slots": 2, "free": 2, "withheld": 0, "in_use": 0})
    );
    assert_eq!(pool_openings(&fixture), ["created", "adopted"]);
}

/// A daemon killed while nothing builds leaves a pool that nobody holds: the
/// next one finds it with every slot free (a FIFO that nobody held open has
/// lost its bytes, and is filled again).
#[test]
fn a_daemon_after_an_idle_one_has_every_slot() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 3\n");
    start_daemon(&fixture);
    let daemon = fixture.daemon_pid().expect("a daemon");
    support::kill_process(daemon);
    fixture.wait_for_status("the daemon to be gone", |status| status["daemon"].is_null());
    start_daemon(&fixture);
    let status = fixture.status();
    assert_ne!(support::daemon_pid(&status), Some(daemon), "a new daemon");
    assert_eq!(
        status["pool"],
        json!({"slots": 3, "free": 3, "withheld": 0, "in_use": 0})
    );
    assert_eq!(pool_openings(&fixture), ["created", "created"]);
}

/// Runs `echo-args` through `heli`, whose daemon cannot start, and returns
/// that daemon's log: the command ran directly, after one warning.
fn refused(fixture: &Fixture, heli: &mut Command) -> String {
    let echo = fixture.echo_args();
    let output = heli
        .args(["exec", "--"])
        .arg(&echo)
        .output()
        .expect("run heli");
    assert_success(&output, "cargo heli exec");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.starts_with("cargo-heli: warning: the heli daemon exited with code 1"),
        "{stderr}"
    );
    assert!(stderr.ends_with("echo-args: stderr\n"), "{stderr}");
    daemon_log(fixture)
}

/// A pool size the daemon cannot use keeps it from starting: the command
/// runs directly after one warning, and the daemon's log says why.
#[test]
fn an_unusable_pool_size_is_refused() {
    for slots in ["0", "5000", "\"many\""] {
        let fixture = Fixture::new("basic");
        fixture.configure(&format!("[pool]\nslots = {slots}\n"));
        let log = refused(&fixture, &mut fixture.heli(Vec::<String>::new()));
        assert!(log.contains("slots"), "slots = {slots}: {log}");
    }
}

/// A pool that `CARGO_MAKEFLAGS` cannot carry (the value ends at the first
/// space, and cargo opens a semaphore by an ASCII name) is refused too.
#[test]
fn a_pool_cargo_cannot_name_is_refused() {
    let cases: &[&str] = if cfg!(windows) {
        &["heli test", "heli-tést"]
    } else {
        &["job server"]
    };
    for case in cases {
        let fixture = Fixture::new("basic");
        let name = if cfg!(windows) {
            (*case).into()
        } else {
            fixture.path(case).into_os_string()
        };
        let mut heli = fixture.heli(Vec::<String>::new());
        heli.env("HELI_POOL", &name);
        let log = refused(&fixture, &mut heli);
        assert!(log.contains("cannot open the pool"), "{name:?}: {log}");
    }
}

/// A relative `HELI_CONFIG` is relative to the caller's directory, for the
/// daemon too.
#[test]
fn a_relative_configuration_file_is_the_callers() {
    let fixture = Fixture::new("basic");
    let echo = fixture.echo_args();
    std::fs::write(fixture.workspace().join("heli.toml"), "[pool]\nslots = 3\n")
        .expect("write the configuration");
    let output = fixture
        .heli(["exec", "--"])
        .arg(&echo)
        .env("HELI_CONFIG", "heli.toml")
        .output()
        .expect("run heli");
    assert_success(&output, "cargo heli exec");
    assert_eq!(fixture.status()["pool"]["slots"], 3);
}

/// The daemon's own log, whatever its session suffix.
fn daemon_log(fixture: &Fixture) -> String {
    std::fs::read_dir(fixture.state_dir())
        .expect("the state directory")
        .map(|entry| entry.expect("an entry").path())
        .filter(|path| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            name.starts_with("daemon") && name.ends_with(".log")
        })
        .map(|path| std::fs::read_to_string(path).expect("read the daemon's log"))
        .collect()
}

/// `cargo heli status` prints the pool on a line of its own.
#[test]
fn status_prints_the_pool_for_people() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 3\n");
    start_daemon(&fixture);
    let output = fixture.heli(["status"]).output().expect("run heli status");
    assert_success(&output, "cargo heli status");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.lines()
            .any(|line| line == "pool    3 slots: 0 in use, 3 free, 0 withheld"),
        "{text}"
    );
}

/// Without `HELI_POOL`, the pool belongs to the user's state directory: on
/// Windows the semaphore `heli-<hash>`, one per state directory; elsewhere
/// the FIFO `~/.cache/heli/jobserver` (without `XDG_RUNTIME_DIR`), mode 0600
/// in a directory of mode 0700.
#[test]
fn the_default_pool_is_the_users() {
    // Built with the real home: cargo and rustup live there.
    let builder = Fixture::new("basic");
    let echo = builder.echo_args();
    let makeflags = |fixture: &Fixture| {
        let output = fixture
            .heli(["exec", "--"])
            .arg(&echo)
            .env("ECHO_ENV", "CARGO_MAKEFLAGS")
            .output()
            .expect("run heli");
        assert_success(&output, "cargo heli exec");
        let text = String::from_utf8_lossy(&output.stdout).into_owned();
        // The run's own pool is named after the host pool: `<pool>-r<id>`.
        text.trim_end()
            .strip_prefix("env CARGO_MAKEFLAGS=Some(\"-j --jobserver-auth=")
            .and_then(|rest| rest.strip_suffix("\")"))
            .and_then(|run_pool| run_pool.rsplit_once("-r"))
            .map(|(pool, _run)| pool)
            .unwrap_or_else(|| panic!("no run pool: {text}"))
            .to_owned()
    };
    let homes = [
        Fixture::with_home("basic", false),
        Fixture::with_home("basic", false),
    ];
    let pools: Vec<String> = homes.iter().map(makeflags).collect();
    if cfg!(windows) {
        for pool in &pools {
            let hash = pool.strip_prefix("heli-").unwrap_or_default();
            assert!(
                hash.len() == 16 && hash.chars().all(|c| c.is_ascii_hexdigit()),
                "{pool}"
            );
        }
        assert_ne!(pools[0], pools[1], "one pool per state directory");
    }
    #[cfg(unix)]
    for (home, pool) in homes.iter().zip(&pools) {
        use std::os::unix::fs::{FileTypeExt, PermissionsExt};
        let fifo = home.home().join(".cache").join("heli").join("jobserver");
        assert_eq!(pool, &format!("fifo:{}", fifo.display()));
        let metadata = std::fs::metadata(&fifo).expect("the FIFO exists");
        assert!(metadata.file_type().is_fifo(), "{}", fifo.display());
        assert_eq!(metadata.permissions().mode() & 0o777, 0o600, "the FIFO");
        let dir = fifo.parent().expect("a directory");
        let mode = std::fs::metadata(dir)
            .expect("the directory")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
    }
}

/// Without a configuration file, the pool has one slot per logical CPU.
#[test]
fn the_pool_has_a_slot_per_logical_cpu_by_default() {
    let fixture = Fixture::new("basic");
    start_daemon(&fixture);
    let cpus = std::thread::available_parallelism().expect("the CPU count");
    let pool = &fixture.status()["pool"];
    assert_eq!(pool["slots"], cpus.get(), "{pool}");
    assert_eq!(pool["free"], cpus.get(), "{pool}");
}
