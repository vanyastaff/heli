//! The memory governor and the bounded top-up (docs/host-pool.md): the daemon
//! withholds slots from the host pool while memory is low, returns them once
//! it has recovered, and gives the pool back the slots killed processes
//! lost, never more.
//!
//! Memory figures and the governor's clock come from the test seam
//! (`support::Seam`): a sample is taken when the clock has moved on by a
//! second.

mod support;

use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use support::{ConcurrencyLog, Fixture, Memory, assert_success, jobserver};

/// A megabyte, as the configuration and the seam count them.
const MB: u64 = 1 << 20;

/// The default watermarks of a 64 GB machine ([`Memory::available`]) are
/// 10 % of RAM, 6553.6 MB, and that plus 4 GB, 10649.6 MB: the megabytes
/// just below and above each.
const BELOW_LOW: u64 = 6553;
const ABOVE_LOW: u64 = 6554;
const BELOW_HIGH: u64 = 10_649;
const ABOVE_HIGH: u64 = 10_650;

/// Without injected figures, `status` shows the machine's memory: some
/// available, no more than its RAM, available commit on Windows only, and
/// the default watermarks: the low one at least 6 GB or a quarter of RAM,
/// the high one 4 GB or an eighth of RAM above it.
#[test]
fn status_shows_the_machines_memory() {
    let fixture = Fixture::new("basic");
    fixture.use_real_memory();
    fixture.start_daemon();
    let status = fixture.wait_for_status("a sample", |status| !status["memory"].is_null());
    let memory = &status["memory"];
    let figure = |name: &str| {
        memory[name]
            .as_u64()
            .unwrap_or_else(|| panic!("{name}: {memory}"))
    };
    let (total, available) = (figure("total"), figure("available"));
    assert!(total >= 1 << 30, "{memory}");
    assert!(0 < available && available <= total, "{memory}");
    assert_eq!(
        memory["commit_available"].is_u64(),
        cfg!(windows),
        "{memory}"
    );
    let (low, high) = (figure("low_watermark"), figure("high_watermark"));
    assert!(low >= (6 << 30).min(total / 4), "{memory}");
    assert_eq!(high - low, (4 << 30).min(total / 8), "{memory}");
}

/// `cargo heli status` prints the memory on a line of its own.
#[test]
fn status_prints_the_memory_for_people() {
    let fixture = Fixture::new("basic");
    fixture.inject_memory(Memory {
        total_mb: 65_536,
        available_mb: 50_000,
        commit_available_mb: Some(40_000),
    });
    fixture.start_daemon();
    wait_for_sample(&fixture, 50_000);
    let output = fixture.heli(["status"]).output().expect("run heli status");
    assert_success(&output, "cargo heli status");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.lines().any(|line| line
            == "memory  48.8 GB of 64.0 GB available, commit 39.1 GB available; \
                slots withheld below 6.4 GB, returned above 10.4 GB"),
        "{text}"
    );
}

/// Moves the clock on by a second with `available_mb` injected (and as much
/// commit), and waits until `status` shows the sample: the governor has
/// acted on it. Successive calls must inject different figures, to tell the
/// samples apart.
fn sample(fixture: &Fixture, available_mb: u64) -> Value {
    sample_memory(fixture, Memory::available(available_mb))
}

/// [`sample`], with `memory` injected.
fn sample_memory(fixture: &Fixture, memory: Memory) -> Value {
    fixture.inject_memory(memory);
    fixture.advance_clock(1000);
    wait_for_sample(fixture, memory.available_mb)
}

/// A machine of 64 GB with `available_mb` available, and no commit figure
/// (as on Linux and macOS).
fn physical(available_mb: u64) -> Memory {
    Memory {
        total_mb: 65_536,
        available_mb,
        commit_available_mb: None,
    }
}

/// The status once the daemon shows a sample of `available_mb`.
fn wait_for_sample(fixture: &Fixture, available_mb: u64) -> Value {
    fixture.wait_for_status(&format!("a sample of {available_mb} MB"), |status| {
        status["memory"]["available"] == available_mb * MB
    })
}

/// A heli run in flight, waiting for its gate, until dropped. Its slots are
/// lent to it, so a top-up never gives them back. Idle, it holds its command
/// slot and one free token in its run pool (docs/host-pool.md, "Run pools"),
/// which the host pool counts in use.
struct InFlight {
    run: Option<Child>,
    gate: std::path::PathBuf,
}

impl InFlight {
    fn start(fixture: &Fixture) -> Self {
        let echo = fixture.echo_args();
        let gate = fixture.path("in-flight.gate");
        let run = fixture
            .heli(["exec", "--"])
            .arg(&echo)
            .env("ECHO_WAIT_FOR", &gate)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start heli");
        fixture.wait_for_status("the command slot and its spare token", |status| {
            !support::runs(status).is_empty() && status["pool"]["in_use"] == 2
        });
        Self {
            run: Some(run),
            gate,
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.gate, "");
        if let Some(run) = self.run.take() {
            let _ = run.wait_with_output();
        }
    }
}

/// The pool `status --json` reports.
fn pool(slots: u32, free: u32, withheld: u32, in_use: u32) -> Value {
    json!({"slots": slots, "free": free, "withheld": withheld, "in_use": in_use})
}

/// Gives the daemon time for a few looks; nothing it does is awaited.
fn settle() {
    std::thread::sleep(Duration::from_millis(500));
}

/// Below the low watermark the daemon withholds one free slot per sample,
/// and always leaves the pool one slot. Without a sample (the clock stands
/// still), nothing more is withheld.
#[test]
fn low_memory_withholds_a_slot_per_sample_and_leaves_one() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 3\n");
    fixture.set_clock(0);
    fixture.inject_memory(Memory::available(2000));
    fixture.start_daemon();
    let first = wait_for_sample(&fixture, 2000);
    assert_eq!(first["pool"], pool(3, 2, 1, 0), "the first sample");
    settle();
    assert_eq!(fixture.status()["pool"], pool(3, 2, 1, 0), "no sample");

    assert_eq!(sample(&fixture, 1999)["pool"], pool(3, 1, 2, 0));
    for available in [1998, 1997] {
        assert_eq!(
            sample(&fixture, available)["pool"],
            pool(3, 1, 2, 0),
            "one slot is left"
        );
    }
    let withheld: Vec<(Value, Value)> = fixture
        .events_named("withhold")
        .iter()
        .map(|event| (event["withheld"].clone(), event["available"].clone()))
        .collect();
    assert_eq!(
        withheld,
        [(json!(1), json!(2000 * MB)), (json!(2), json!(1999 * MB))]
    );
}

/// A small machine with half its memory available is not short: a 7 GB
/// macOS CI runner with 3.8 GB available counted as short against a fixed
/// 6 GB floor, so slots were withheld and runs held from the first sample.
#[test]
fn a_small_machine_with_memory_to_spare_is_not_short() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 3\n");
    fixture.set_clock(0);
    let memory = Memory {
        total_mb: 7_168,
        available_mb: 3_800,
        commit_available_mb: None,
    };
    fixture.inject_memory(memory);
    fixture.start_daemon();
    assert_eq!(wait_for_sample(&fixture, 3_800)["pool"], pool(3, 3, 0, 0));
    assert_eq!(sample_memory(&fixture, memory)["pool"], pool(3, 3, 0, 0));
    assert!(fixture.events_named("withhold").is_empty());
}

/// Above the high watermark the withheld slots come back. Between the
/// watermarks nothing changes, whichever way memory goes: no slot is
/// withheld on the way up, and none returned on the way down.
#[test]
fn slots_come_back_above_the_high_watermark_without_oscillation() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 4\n");
    fixture.set_clock(0);
    fixture.inject_memory(physical(BELOW_LOW - 100));
    let _run = InFlight::start(&fixture);
    wait_for_sample(&fixture, BELOW_LOW - 100);
    let status = sample_memory(&fixture, physical(BELOW_LOW - 101));
    assert_eq!(status["pool"], pool(4, 0, 2, 2));

    for available in [ABOVE_LOW, BELOW_HIGH, BELOW_HIGH - 1] {
        assert_eq!(
            sample_memory(&fixture, physical(available))["pool"],
            pool(4, 0, 2, 2),
            "{available} MB, on the way up"
        );
    }
    let status = sample_memory(&fixture, physical(ABOVE_HIGH));
    assert_eq!(status["pool"], pool(4, 2, 0, 2));
    for available in [BELOW_HIGH, ABOVE_LOW, ABOVE_LOW + 1] {
        assert_eq!(
            sample_memory(&fixture, physical(available))["pool"],
            pool(4, 2, 0, 2),
            "{available} MB, on the way down"
        );
    }
    let status = sample_memory(&fixture, physical(BELOW_LOW));
    assert_eq!(status["pool"], pool(4, 1, 1, 2));

    let returned = fixture.events_named("return");
    assert_eq!(returned.len(), 1, "{returned:?}");
    assert_eq!(returned[0]["slots"], 2);
    assert_eq!(returned[0]["available"], ABOVE_HIGH * MB);
}

/// Polls `done` until it holds; panics after `seconds`, naming `what` it
/// waited for.
fn wait_until(what: &str, seconds: u64, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `cargo build --quiet` of the three `slow-*` crates, through heli or
/// (`bare`) as a bare cargo drawing from the fixture's pool, in a target
/// directory of its own, with its build scripts logging to `log` and
/// sleeping `sleep_ms`; started in the background.
fn start_slow_build(fixture: &Fixture, bare: bool, log: &ConcurrencyLog, sleep_ms: u64) -> Child {
    let args = [
        "build", "--quiet", "-p", "slow-a", "-p", "slow-b", "-p", "slow-c",
    ];
    let mut build = if bare {
        let mut cargo = fixture.cargo(args);
        cargo.env("CARGO_MAKEFLAGS", fixture.makeflags());
        // Its own process group, so that one signal kills it with its
        // build scripts ([`kill_mid_build`]).
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut cargo, 0);
        cargo
    } else {
        fixture.heli(args)
    };
    build
        .env("CARGO_TARGET_DIR", fixture.path("target-slow"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    log.attach(&mut build, sleep_ms);
    build.spawn().expect("start the build")
}

/// Kills a bare build from [`start_slow_build`] at once, so that its cargo
/// cannot give back the slots it holds: on Windows cargo alone (its job
/// object then kills its build scripts), elsewhere its process group.
fn kill_mid_build(build: Child) {
    if cfg!(windows) {
        support::kill_process(build.id());
    } else {
        support::kill_tree(build.id());
    }
    let _ = build.wait_with_output();
}

/// Jobs that run as memory runs low are not interrupted: with both slots of
/// the pool held by build scripts, the governor withholds slots only as they
/// come free, and the build completes.
#[test]
fn a_build_in_progress_during_withholding_completes() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 2\n");
    let log = fixture.concurrency_log();
    // Compiled beforehand: on a slow machine the three 3 s build scripts
    // could otherwise start too far apart ever to run at once.
    log.warm_slow_crates(&fixture, "target-slow");
    let build = start_slow_build(&fixture, false, &log, 3000);
    wait_until("three build scripts at once", 60, || log.running() == 3);
    assert_eq!(fixture.status()["pool"], pool(2, 0, 0, 2));

    fixture.inject_memory(Memory::available(1000));
    let output = build.wait_with_output().expect("wait for the build");
    assert_success(&output, "cargo heli build");
    let scripts = log.intervals();
    assert_eq!(scripts.len(), 3, "every script ran to its end: {scripts:?}");
    for rlib in ["slow_a", "slow_b", "slow_c"] {
        let path = fixture
            .path("target-slow")
            .join("debug")
            .join(format!("lib{rlib}.rlib"));
        assert!(path.is_file(), "{} was built", path.display());
    }
    let status =
        fixture.wait_for_status("a slot withheld", |status| status["pool"]["withheld"] == 1);
    assert_eq!(status["pool"], pool(2, 1, 1, 0));
}

/// Takes samples with `available_mb` injected and more each time, until
/// `done` holds of the status after one; panics after 20 samples. Returns
/// that status and the megabytes of the next sample.
fn sample_until(
    fixture: &Fixture,
    what: &str,
    mut available_mb: u64,
    done: impl Fn(&Value) -> bool,
) -> (Value, u64) {
    for _ in 0..20 {
        let status = sample(fixture, available_mb);
        available_mb += 1;
        if done(&status) {
            return (status, available_mb);
        }
    }
    panic!("no sample showed {what}: {}", fixture.status());
}

/// A slot that a process took and never gave back, because it died, comes
/// back once nothing holds the pool or compiles for 2 s: the top-up raises
/// the free slots to the target, N less the withheld slots, and never above
/// it.
#[test]
fn a_top_up_restores_lost_slots_up_to_the_target() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 3\n");
    fixture.set_clock(0);
    fixture.inject_memory(Memory::available(BELOW_LOW));
    fixture.start_daemon();
    assert_eq!(
        wait_for_sample(&fixture, BELOW_LOW)["pool"],
        pool(3, 2, 1, 0)
    );

    let client = jobserver::Client::open(&fixture.pool());
    client.take();
    drop(client);
    assert_eq!(fixture.status()["pool"], pool(3, 1, 1, 1), "a slot lost");
    let (status, next) = sample_until(&fixture, "the top-up", ABOVE_LOW, |status| {
        status["pool"]["in_use"] == 0
    });
    assert_eq!(status["pool"], pool(3, 2, 1, 0), "the target is 3 - 1");
    for available in next..next + 3 {
        assert_eq!(sample(&fixture, available)["pool"], pool(3, 2, 1, 0));
    }
    let top_ups = fixture.events_named("top-up");
    assert_eq!(top_ups.len(), 1, "{top_ups:?}");
    assert_eq!(
        (
            &top_ups[0]["slots"],
            &top_ups[0]["free"],
            &top_ups[0]["target"]
        ),
        (&json!(1), &json!(2), &json!(2))
    );
}

/// A bare cargo killed mid-build loses the slots it held; once nothing holds
/// the pool, `status` shows the full pool again, and the top-up that gave
/// them back is in the event log. The governor logs it once the slots are
/// back, so `status` can show them a moment before.
#[test]
fn slots_a_killed_build_held_come_back_once_nothing_holds_the_pool() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 2\n");
    fixture.start_daemon();
    let log = fixture.concurrency_log();
    let build = start_slow_build(&fixture, true, &log, 60_000);
    wait_until("three build scripts at once", 60, || log.running() == 3);
    assert_eq!(fixture.status()["pool"], pool(2, 0, 0, 2));

    kill_mid_build(build);
    let status = fixture.wait_for_status("the full pool", |status| status["pool"]["in_use"] == 0);
    assert_eq!(status["pool"], pool(2, 2, 0, 0));
    wait_until("the top-up's event", 10, || {
        !fixture.events_named("top-up").is_empty()
    });
    let top_ups = fixture.events_named("top-up");
    assert_eq!(top_ups.len(), 1, "{top_ups:?}");
    assert_eq!(
        (
            &top_ups[0]["slots"],
            &top_ups[0]["free"],
            &top_ups[0]["target"]
        ),
        (&json!(2), &json!(2), &json!(2))
    );
}

/// A daemon that adopts a pool from which processes took slots and died
/// gives the slots back once nothing else holds the pool.
#[test]
fn slots_lost_before_a_restart_come_back_to_the_adopted_pool() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 2\n");
    fixture.set_clock(0);
    fixture.start_daemon();
    // Keeps the pool alive while no daemon holds it.
    let holder = jobserver::Client::open(&fixture.pool());
    for _ in 0..2 {
        let client = jobserver::Client::open(&fixture.pool());
        client.take();
        drop(client);
    }
    let daemon = fixture.daemon_pid().expect("a daemon");
    support::kill_process(daemon);
    fixture.wait_for_status("the daemon to be gone", |status| status["daemon"].is_null());

    fixture.start_daemon();
    assert_eq!(
        fixture.status()["pool"],
        pool(2, 0, 0, 2),
        "adopted as it is"
    );
    drop(holder);
    let (status, _) = sample_until(&fixture, "the top-up", 49_000, |status| {
        status["pool"]["in_use"] == 0
    });
    assert_eq!(status["pool"], pool(2, 2, 0, 0));
    let log = fixture.daemon_log();
    let openings: Vec<&str> = log
        .lines()
        .filter_map(|line| line.split_once("] pool "))
        .map(|(_, rest)| rest)
        .collect();
    assert_eq!(openings.len(), 2, "{log}");
    assert!(openings[1].contains(": adopted, "), "{log}");
}

/// A top-up waits until no other process has held the host pool for 2 s: a
/// holder may still give back a slot it took.
#[test]
fn a_top_up_waits_2_s_after_the_last_holder() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 3\n");
    fixture.set_clock(0);
    fixture.start_daemon();
    let holder = jobserver::Client::open(&fixture.pool());
    let lost = jobserver::Client::open(&fixture.pool());
    lost.take();
    drop(lost);
    for available in 40_000..40_004 {
        assert_eq!(
            sample(&fixture, available)["pool"],
            pool(3, 2, 0, 1),
            "while another process holds the pool"
        );
    }
    let blocked = fixture.status()["top_up_blocked"].clone();
    assert_eq!(
        (&blocked["slots"], &blocked["holders"], &blocked["excluded"]),
        (&json!(1), &json!(1), &json!(0)),
        "status says what the top-up waits for: {blocked}"
    );
    drop(holder);
    for (available, waited) in [(40_010, 0), (40_011, 1000)] {
        assert_eq!(
            sample(&fixture, available)["pool"],
            pool(3, 2, 0, 1),
            "quiet for {waited} ms"
        );
    }
    assert_eq!(
        sample(&fixture, 40_012)["pool"],
        pool(3, 3, 0, 0),
        "quiet for 2 s"
    );
}

/// Regression for #148 with an explicit exec in flight: its guardian holds
/// the host pool for a replacement daemon, but this daemon counts its command
/// slot already, so slots lost to a killed holder come back beside it.
#[test]
fn a_top_up_is_not_blocked_by_a_live_execs_guardian() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 3\n");
    fixture.set_clock(0);
    fixture.start_daemon();
    let _run = InFlight::start(&fixture);
    let lost = jobserver::Client::open(&fixture.pool());
    lost.take();
    drop(lost);
    assert_eq!(fixture.status()["pool"], pool(3, 0, 0, 3), "a slot lost");
    let (status, _) = sample_until(&fixture, "the top-up", 40_000, |status| {
        status["pool"]["free"] != 0
    });
    assert_eq!(
        status["pool"],
        pool(3, 1, 0, 2),
        "the exec's slots stay lent"
    );
}

/// A daemon that handed over serves its runs with their slots, and the new
/// daemon does not report those as external: the free slots in a retiring
/// run's pool are heli's own too.
#[test]
fn slots_of_a_retiring_daemon_are_not_external() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 3\n");
    fixture.start_daemon();
    let _run = InFlight::start(&fixture);
    let stopped = fixture.heli(["stop"]).output().expect("run heli stop");
    assert_success(&stopped, "cargo heli stop");
    fixture.wait_for_status("the daemon to hand over", |status| {
        status["daemon"].is_null()
    });
    fixture.start_daemon();
    let status = fixture.status();
    assert_eq!(
        status["retiring"].as_array().map(Vec::len),
        Some(1),
        "{status}"
    );
    assert_eq!(status["pool"], pool(3, 1, 0, 2), "{status}");
    assert!(status["external_slots"].is_null(), "{status}");
    // Nor are they missing: the governor shows its figures once it has
    // sampled.
    let status = fixture.wait_for_status("a sample", |status| !status["memory"].is_null());
    assert!(status["top_up_blocked"].is_null(), "{status}");

    // A slot a bare process holds is external.
    let bare = jobserver::Client::open(&fixture.pool());
    bare.take();
    assert_eq!(fixture.status()["external_slots"], 1);
    bare.give(1);
}

/// Free slots above the target (here, a slot given back that was never
/// taken, while one is withheld) are taken out of the pool at once: with
/// the clock standing still, and a process holding the pool.
#[test]
fn surplus_slots_are_drained_back_to_the_target() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 3\n");
    fixture.set_clock(0);
    fixture.inject_memory(Memory::available(BELOW_LOW));
    fixture.start_daemon();
    assert_eq!(
        wait_for_sample(&fixture, BELOW_LOW)["pool"],
        pool(3, 2, 1, 0)
    );

    let client = jobserver::Client::open(&fixture.pool());
    client.give(1);
    wait_until("the drain", 30, || {
        !fixture.events_named("drain").is_empty()
    });
    assert_eq!(fixture.status()["pool"], pool(3, 2, 1, 0));
    let drains = fixture.events_named("drain");
    assert_eq!(drains.len(), 1, "{drains:?}");
    assert_eq!(
        (
            &drains[0]["slots"],
            &drains[0]["free"],
            &drains[0]["target"]
        ),
        (&json!(1), &json!(2), &json!(2))
    );
}

/// On Unix, bytes written into the FIFO beyond its N slots (a FIFO has no
/// maximum count) are drained back to N.
#[cfg(unix)]
#[test]
fn surplus_bytes_in_the_fifo_are_drained() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 2\n");
    fixture.set_clock(0);
    fixture.start_daemon();
    let client = jobserver::Client::open(&fixture.pool());
    client.give(3);
    wait_until("the drain", 30, || {
        !fixture.events_named("drain").is_empty()
    });
    assert_eq!(fixture.status()["pool"], pool(2, 2, 0, 0));
    let drains = fixture.events_named("drain");
    assert_eq!(drains.len(), 1, "{drains:?}");
    assert_eq!(drains[0]["slots"], 3, "{drains:?}");
}

/// Runs `echo-args` with `arg` through heli.
fn run_echo(fixture: &Fixture, echo: &std::path::Path, arg: &str) {
    let output = fixture
        .heli(["exec", "--"])
        .arg(echo)
        .arg(arg)
        .output()
        .expect("run heli");
    assert_success(&output, "cargo heli exec");
}

/// The event log records each admission: the run, its worktree and its
/// command, with the time.
#[test]
fn the_event_log_records_admissions() {
    let fixture = Fixture::new("basic");
    let echo = fixture.echo_args();
    run_echo(&fixture, &echo, "first");
    run_echo(&fixture, &echo, "second");
    let admitted = fixture.events_named("admit");
    assert_eq!(admitted.len(), 2, "{admitted:?}");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("a clock after 1970")
        .as_secs();
    for (event, (run, arg)) in admitted.iter().zip([("r1", "first"), ("r2", "second")]) {
        assert_eq!(event["run"], run, "{event}");
        assert_eq!(
            event["argv"],
            json!([echo.to_str().expect("a UTF-8 path"), arg]),
            "{event}"
        );
        let worktree = event["worktree"].as_str().expect("a worktree");
        assert_eq!(
            std::fs::canonicalize(worktree).expect("the worktree exists"),
            std::fs::canonicalize(fixture.workspace()).expect("the workspace exists"),
        );
        let at = event["at"].as_u64().expect("seconds since 1970");
        assert!((now - 120..=now).contains(&at), "{event}");
    }
}

/// Past its size limit the event log rotates: it becomes `<name>.1`,
/// replacing the one before, and the next event starts a new one. So at
/// most two files of about the limit remain, with the latest events.
#[test]
fn the_event_log_rotates() {
    let fixture = Fixture::new("basic");
    fixture.configure("[event_log]\nmax_kb = 1\n");
    let echo = fixture.echo_args();
    for run in 1..=15 {
        run_echo(&fixture, &echo, &format!("run {run}"));
    }
    let files: Vec<(String, u64)> = std::fs::read_dir(fixture.state_dir())
        .expect("the state directory")
        .map(|entry| entry.expect("an entry"))
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("events"))
        .map(|entry| {
            let size = entry.metadata().expect("its size").len();
            (entry.file_name().to_string_lossy().into_owned(), size)
        })
        .collect();
    assert!(files.len() <= 2, "{files:?}");
    assert!(
        files.iter().any(|(name, _)| name.ends_with(".log.1")),
        "{files:?}"
    );
    for (name, size) in &files {
        assert!(*size <= 1024 + 512, "{name}: {size} bytes");
    }
    let runs: Vec<Value> = fixture
        .events_named("admit")
        .iter()
        .map(|event| event["run"].clone())
        .collect();
    assert_eq!(runs.last(), Some(&json!("r15")), "{runs:?}");
    assert!(
        !runs.contains(&json!("r1")),
        "the oldest are gone: {runs:?}"
    );
}

/// The configuration sets the watermarks: the low one alone (the high one
/// is then 4 GB above it), both, or the high one alone.
#[test]
fn the_watermarks_can_be_configured() {
    for (settings, below_low, between, above_high) in [
        ("low_watermark_mb = 20000", 19_999, 24_095, 24_097),
        (
            "low_watermark_mb = 20000\nhigh_watermark_mb = 22000",
            19_999,
            21_999,
            22_001,
        ),
        ("high_watermark_mb = 30000", BELOW_LOW, 29_999, 30_001),
    ] {
        let fixture = Fixture::new("basic");
        fixture.configure(&format!("[pool]\nslots = 2\n[memory]\n{settings}\n"));
        fixture.set_clock(0);
        fixture.inject_memory(Memory::available(below_low));
        fixture.start_daemon();
        let first = wait_for_sample(&fixture, below_low);
        assert_eq!(first["pool"], pool(2, 1, 1, 0), "{settings}");
        assert_eq!(
            sample(&fixture, between)["pool"],
            pool(2, 1, 1, 0),
            "{settings}"
        );
        assert_eq!(
            sample(&fixture, above_high)["pool"],
            pool(2, 2, 0, 0),
            "{settings}"
        );
    }
}

/// Watermarks the daemon cannot use keep it from starting: the command runs
/// directly after one warning, and the daemon's log says why.
#[test]
fn unusable_watermarks_are_refused() {
    for settings in [
        "low_watermark_mb = 9000\nhigh_watermark_mb = 9000",
        "high_watermark_mb = 6000",
        "low_watermark_mb = \"lots\"",
    ] {
        let fixture = Fixture::new("basic");
        fixture.configure(&format!("[memory]\n{settings}\n"));
        let echo = fixture.echo_args();
        let output = fixture
            .heli(["exec", "--"])
            .arg(&echo)
            .output()
            .expect("run heli");
        assert_success(&output, "cargo heli exec");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.starts_with("cargo-heli: warning: the heli daemon exited with code 1"),
            "{settings}: {stderr}"
        );
        let log = fixture.daemon_log();
        assert!(log.contains("watermark"), "{settings}: {log}");
    }
}

/// Available commit (a figure Windows has) counts too: below the low
/// watermark slots are withheld however much physical memory is available,
/// and they come back only once both are above the high one.
#[test]
fn low_commit_withholds_slots_too() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 3\n");
    fixture.set_clock(0);
    let memory = |available_mb, commit_mb| Memory {
        total_mb: 65_536,
        available_mb,
        commit_available_mb: Some(commit_mb),
    };
    fixture.inject_memory(memory(40_000, 1000));
    let _run = InFlight::start(&fixture);
    assert_eq!(wait_for_sample(&fixture, 40_000)["pool"], pool(3, 0, 1, 2));
    let status = sample_memory(&fixture, memory(40_001, BELOW_HIGH));
    assert_eq!(status["pool"], pool(3, 0, 1, 2));
    let status = sample_memory(&fixture, memory(40_002, ABOVE_HIGH));
    assert_eq!(status["pool"], pool(3, 1, 0, 2));
}

/// `status` shows the memory the governor saw last and its watermarks: by
/// default, slots are withheld below the larger of 10 % of RAM and 6 GB, and
/// returned above that plus 4 GB; on a small machine 6 GB is at most a
/// quarter of RAM, and 4 GB at most an eighth (a 7 GB CI runner with 3.8 GB
/// available counted as always short).
#[test]
fn status_shows_memory_and_the_watermarks() {
    for (total_mb, low_mb, band_mb) in [
        (100_000, 10_000, 4096),
        (40_000, 6144, 4096),
        (16_000, 4000, 2000),
        (7_168, 1792, 896),
    ] {
        // Plenty available, so that no slot is withheld meanwhile.
        let (available_mb, commit_mb) = (total_mb * 3 / 4, total_mb / 2);
        let fixture = Fixture::new("basic");
        fixture.inject_memory(Memory {
            total_mb,
            available_mb,
            commit_available_mb: Some(commit_mb),
        });
        fixture.start_daemon();
        assert_eq!(
            fixture.status()["memory"],
            json!({
                "total": total_mb * MB,
                "available": available_mb * MB,
                "commit_available": commit_mb * MB,
                "low_watermark": low_mb * MB,
                "high_watermark": (low_mb + band_mb) * MB,
            }),
            "{total_mb} MB of RAM"
        );
    }
}

/// Regression for #148: slots lost to a killed external holder of the host
/// pool come back after 2 s of host-pool quiescence even while managed heli
/// runs with their own run pools are in flight.
#[test]
fn a_top_up_restores_host_slots_while_run_pool_runs_are_in_flight() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 3\n");
    fixture.set_clock(0);
    fixture.start_daemon();
    let gate = fixture.path("gate");
    let run = fixture
        .heli(["build", "-p", "gated"])
        .env("HELI_FIXTURE_GATE", &gate)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start heli build");
    fixture.wait_for_status("the gated build to start", |status| {
        !support::runs(status).is_empty() && status["pool"]["in_use"].as_u64().unwrap_or(0) >= 1
    });
    // Leak every remaining free slot from the host pool, as a killed bare
    // cargo process does.
    let free = fixture.status()["pool"]["free"].as_u64().unwrap_or(0);
    assert!(free >= 1, "expected at least one free host slot to leak");
    let lost = jobserver::Client::open(&fixture.pool());
    for _ in 0..free {
        lost.take();
    }
    drop(lost);
    assert_eq!(fixture.status()["pool"]["free"], 0);

    // While the run-pool build is still blocked at its gate, no external
    // process holds the host pool, so after 2 s the top-up restores the
    // leaked slots.
    let mut restored = false;
    for available in 40_000..40_010 {
        let status = sample(&fixture, available);
        if !fixture.events_named("top-up").is_empty() && status["pool"]["free"].as_u64() != Some(0)
        {
            restored = true;
            break;
        }
    }
    std::fs::write(&gate, "").expect("open the gate");
    assert_success(&run.wait_with_output().expect("wait"), "cargo heli build");
    assert!(
        restored,
        "lost host-pool slots did not recover while a run-pool build was in flight: {}",
        fixture.status()
    );
}

/// Regression for #148 through real cargo (Windows): the outer `cargo.exe`
/// of `cargo heli` opens the host pool named in its `CARGO_MAKEFLAGS` and
/// holds it while it waits, which must not keep lost slots from coming back.
/// Any other holder still does.
#[cfg(windows)]
#[test]
fn a_top_up_ignores_the_cargo_that_runs_cargo_heli() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 3\n");
    fixture.set_clock(0);
    fixture.start_daemon();
    let gate = fixture.path("gate");
    let mut paths = vec![
        support::heli_binary()
            .parent()
            .expect("the binary's directory")
            .to_path_buf(),
    ];
    paths.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    let run = fixture
        .cargo(["heli", "build", "-p", "gated"])
        .env("PATH", std::env::join_paths(paths).expect("a PATH"))
        .env("CARGO_MAKEFLAGS", fixture.makeflags())
        .env("HELI_FIXTURE_GATE", &gate)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start cargo heli build");
    fixture.wait_for_status("the gated build to hold a slot", |status| {
        !support::runs(status).is_empty() && status["pool"]["in_use"].as_u64().unwrap_or(0) >= 1
    });
    let holder = jobserver::Client::open(&fixture.pool());
    let free = fixture.status()["pool"]["free"].as_u64().unwrap_or(0);
    assert!(free >= 1, "no free slot to lose: {}", fixture.status());
    let lost = jobserver::Client::open(&fixture.pool());
    for _ in 0..free {
        lost.take();
    }
    drop(lost);
    for available in 40_000..40_004 {
        assert_eq!(
            sample(&fixture, available)["pool"]["free"],
            0,
            "another process holds the pool"
        );
    }
    drop(holder);
    let (status, _) = sample_until(&fixture, "the top-up", 40_010, |status| {
        status["pool"]["free"] != 0
    });
    assert!(!support::runs(&status).is_empty(), "the build is in flight");
    std::fs::write(&gate, "").expect("open the gate");
    assert_success(&run.wait_with_output().expect("wait"), "cargo heli build");
}

/// The slots `status` says are withheld.
fn withheld(fixture: &Fixture) -> u64 {
    fixture.status()["pool"]["withheld"]
        .as_u64()
        .expect("a withheld count")
}

/// On a saturated pool with processes waiting, the governor waits in line
/// with them for the slot it withholds, instead of losing every released one
/// to them (#147).
#[test]
fn governor_withholds_from_a_saturated_pool() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 2\n");
    fixture.set_clock(0);
    fixture.start_daemon();
    let client = jobserver::Client::open(&fixture.pool());
    client.take();
    client.take();
    sample(&fixture, 2000);
    assert_eq!(withheld(&fixture), 0, "no slot is free");
    settle();

    // A cargo that waits after the governor queued.
    let pool = fixture.pool();
    let waiting = std::thread::spawn(move || jobserver::Client::open(&pool).wait_and_take());
    settle();
    // Only a Windows semaphore serves its waiters in turn: a FIFO may wake
    // either, so there both slots are released at once.
    if cfg!(windows) {
        client.give(1);
        wait_until("the slot is withheld", 10, || withheld(&fixture) == 1);
        assert!(!waiting.is_finished(), "the governor was first in line");
        client.give(1);
    } else {
        client.give(1);
        client.give(1);
        wait_until("the slot is withheld", 10, || withheld(&fixture) == 1);
    }
    waiting
        .join()
        .expect("the waiting cargo gets the next slot");
    // The governor logs it at its next look.
    wait_until("the event", 10, || {
        !fixture.events_named("withhold").is_empty()
    });
    let events = fixture.events_named("withhold");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["withheld"], 1);
}

/// Relief ends the governor's wait: the next slot released is not withheld.
#[test]
fn relief_ends_the_governors_wait_for_a_slot() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 2\n");
    fixture.set_clock(0);
    fixture.start_daemon();
    let client = jobserver::Client::open(&fixture.pool());
    client.take();
    client.take();
    sample(&fixture, 2000);
    settle();
    sample(&fixture, ABOVE_HIGH);
    client.give(1);
    settle();
    assert_eq!(fixture.status()["pool"], pool(2, 1, 0, 1));
}

/// A sample the governor cannot act on ends its wait too: it must not keep
/// the broker from lending until memory can be read again.
#[test]
fn unusable_figures_end_the_governors_wait_for_a_slot() {
    let fixture = Fixture::new("basic");
    // The low watermark defaults to a tenth of the RAM: on a machine of 100
    // GB it is above this high one, so the watermarks cannot be used.
    fixture.configure("[pool]\nslots = 2\n[memory]\nhigh_watermark_mb = 8000\n");
    fixture.set_clock(0);
    fixture.start_daemon();
    let client = jobserver::Client::open(&fixture.pool());
    client.take();
    client.take();
    sample(&fixture, 2000);
    settle();
    fixture.inject_memory(Memory {
        total_mb: 102_400,
        ..Memory::available(1999)
    });
    fixture.advance_clock(1000);
    fixture.wait_for_status("unusable figures", |status| status["memory"].is_null());
    client.give(1);
    settle();
    assert_eq!(withheld(&fixture), 0, "the governor still waits");
}

/// The slots of a run's pool never come back to the host pool while its
/// cargo has work: the governor's wait has the broker take one back.
#[test]
fn governor_withholds_a_slot_a_run_holds() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 4\n");
    fixture.set_clock(0);
    fixture.start_daemon();
    let _run = InFlight::start(&fixture);
    let id = fixture.runs()[0]["id"].as_str().expect("an id").to_owned();
    let mut name = fixture.pool();
    name.push(format!("-{id}"));
    // A cargo of the run takes what it is lent until the host has no more:
    // the three slots besides the exec's command slot.
    let cargo = jobserver::Client::open(&name);
    for _ in 0..3 {
        cargo.wait_and_take();
    }
    fixture.wait_for_status("a saturated host pool", |status| {
        status["pool"]["free"] == 0
    });
    sample(&fixture, 2000);
    settle();
    cargo.give(1);
    wait_until("the slot is withheld", 10, || withheld(&fixture) == 1);
}

/// A run `cargo heli exec`s `echo-args`, which appends a line to `starts`
/// when it starts.
fn start_marked(fixture: &Fixture, echo: &std::path::Path, starts: &std::path::Path) -> Child {
    fixture
        .heli(["exec", "--"])
        .arg(echo)
        .env("ECHO_STARTS", starts)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start heli")
}

/// While memory is below the low watermark and another run is in flight, a
/// new run's command waits (#147).
#[test]
fn run_waits_for_commit_while_another_is_in_flight() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 4\n");
    fixture.set_clock(0);
    fixture.start_daemon();
    let echo = fixture.echo_args();
    let first = InFlight::start(&fixture);
    sample(&fixture, 2000);
    let starts = fixture.path("second.starts");
    let second = start_marked(&fixture, &echo, &starts);
    fixture.wait_for_status("the second run waits for memory", |status| {
        support::runs(status)
            .iter()
            .any(|run| run["phase"] == "memory")
    });
    settle();
    assert!(!starts.exists(), "the command started under pressure");

    sample(&fixture, ABOVE_HIGH);
    let output = second.wait_with_output().expect("the second run");
    assert_success(&output, "the second run");
    assert!(starts.exists());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("waiting for memory"), "{stderr}");
    drop(first);
}

/// The wait for memory is bounded: once memory has been short for two minutes
/// of the governor's clock, the run starts whatever the other one does, and so
/// does every later run while it stays short.
#[test]
fn memory_short_for_two_minutes_holds_no_run() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 4\n");
    fixture.set_clock(0);
    fixture.start_daemon();
    let echo = fixture.echo_args();
    let mut first = InFlight::start(&fixture);
    sample(&fixture, 2000);
    let starts = fixture.path("second.starts");
    let second = start_marked(&fixture, &echo, &starts);
    fixture.wait_for_status("the second run waits for memory", |status| {
        support::runs(status)
            .iter()
            .any(|run| run["phase"] == "memory")
    });
    fixture.advance_clock(2 * 60 * 1000);
    let output = second.wait_with_output().expect("the second run");
    assert_success(&output, "the second run");
    assert!(starts.exists());

    let later = start_marked(&fixture, &echo, &fixture.path("later.starts"))
        .wait_with_output()
        .expect("a later run");
    assert_success(&later, "a later run");
    let stderr = String::from_utf8_lossy(&later.stderr);
    assert!(!stderr.contains("waiting for memory"), "{stderr}");
    // Else both started because nothing else was in flight.
    let first = first.run.as_mut().expect("the first run");
    assert!(first.try_wait().expect("poll").is_none(), "it ended");
}

/// With no other run in flight a run starts whatever the memory: what holds
/// it may be nothing of heli's.
#[test]
fn a_lone_run_starts_despite_pressure() {
    let fixture = Fixture::new("basic");
    fixture.set_clock(0);
    fixture.inject_memory(Memory::available(2000));
    fixture.start_daemon();
    let echo = fixture.echo_args();
    let starts = fixture.path("lone.starts");
    let output = start_marked(&fixture, &echo, &starts)
        .wait_with_output()
        .expect("the run");
    assert_success(&output, "the lone run");
    assert!(starts.exists());
}

/// Runs a command that writes `stderr` and fails, and returns what `cargo
/// heli` printed on its stderr.
fn failing_run(fixture: &Fixture, echo: &std::path::Path, stderr: &str) -> String {
    let script = fixture.path("writes");
    let writes: String = stderr
        .lines()
        .map(|line| format!("err {line}\\n\n"))
        .collect();
    std::fs::write(&script, writes).expect("write the script");
    let output = fixture
        .heli(["exec", "--"])
        .arg(echo)
        .env("ECHO_WRITES", &script)
        .env("ECHO_EXIT", "101")
        .output()
        .expect("run heli");
    assert_eq!(output.status.code(), Some(101));
    String::from_utf8_lossy(&output.stderr).into_owned()
}

const OUT_OF_COMMIT: &str = if cfg!(windows) {
    "cargo-heli: the host ran out of commit during this run"
} else {
    "cargo-heli: the host ran out of memory during this run"
};

/// A compiler that could not map an intact crate file, as rustc says it: the
/// operating system's error is dropped.
const MMAP_FAILED: &str = "error[E0786]: found invalid metadata files for crate \
    `flui_interaction`\n  = note: failed to mmap rmeta metadata: 'libflui_interaction-1.rmeta'";

/// A failed run whose output shows the compiler could not get memory is
/// named for what it is, and recorded (#147).
#[test]
fn failed_run_with_mmap_failure_is_named_out_of_commit() {
    let fixture = Fixture::new("basic");
    fixture.start_daemon();
    let echo = fixture.echo_args();

    let plain = failing_run(&fixture, &echo, "error[E0308]: mismatched types");
    assert!(!plain.contains(OUT_OF_COMMIT), "{plain}");
    // A program's own absurd allocation is its own error while memory is
    // plentiful.
    let huge = failing_run(
        &fixture,
        &echo,
        "memory allocation of 300647710720 bytes failed",
    );
    assert!(!huge.contains(OUT_OF_COMMIT), "{huge}");
    assert_eq!(fixture.events_named("out-of-commit").len(), 0);
    // A mapping can fail for a damaged file too.
    let mmap = failing_run(&fixture, &echo, MMAP_FAILED);
    assert!(!mmap.contains(OUT_OF_COMMIT), "{mmap}");
    assert_eq!(fixture.events_named("out-of-commit").len(), 0);

    let paging = failing_run(
        &fixture,
        &echo,
        "error[E0786]: found invalid metadata files\n  = note: failed to map file: The paging \
         file is too small for this operation to complete. (os error 1455)",
    );
    assert!(paging.contains(OUT_OF_COMMIT), "{paging}");
    let events = fixture.events_named("out-of-commit");
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0]["commit_available"], 49_152 * MB, "{events:?}");
}

/// The signatures that any process may show count once memory was short
/// during the run.
#[test]
fn a_stub_error_is_named_out_of_commit_only_when_memory_was_short() {
    let fixture = Fixture::new("basic");
    fixture.set_clock(0);
    fixture.inject_memory(Memory::available(2000));
    fixture.start_daemon();
    wait_for_sample(&fixture, 2000);
    let echo = fixture.echo_args();
    let stderr = failing_run(
        &fixture,
        &echo,
        "error: only metadata stub found for `rlib` dependency `test`",
    );
    let hedged = |stderr: &str| {
        stderr.contains("cargo-heli: memory was short during this run")
            && !stderr.contains("not damaged")
            && !stderr.contains("not a source error")
    };
    assert!(hedged(&stderr), "{stderr}");
    let mmap = failing_run(&fixture, &echo, MMAP_FAILED);
    assert!(hedged(&mmap), "{mmap}");
    assert_eq!(fixture.events_named("out-of-commit").len(), 2);
}
