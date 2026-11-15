//! Conservative quiescence of the bounded top-up (docs/host-pool.md): while
//! any other process holds the host pool open, it may still return a slot.
//! The top-up does not guess from process names which holders matter.

mod support;

use serde_json::{Value, json};

use support::{Fixture, Memory, jobserver};

/// The pool `status --json` reports.
fn pool(slots: u32, free: u32, withheld: u32, in_use: u32) -> Value {
    json!({"slots": slots, "free": free, "withheld": withheld, "in_use": in_use})
}

/// Moves the governor's clock on by a second with `available_mb` injected,
/// and returns the status once the daemon shows that sample.
fn sample(fixture: &Fixture, available_mb: u64) -> Value {
    fixture.inject_memory(Memory::available(available_mb));
    fixture.advance_clock(1000);
    fixture.wait_for_status("a sample", |status| {
        status["memory"]["available"] == available_mb << 20
    })
}

/// A slot lost by a process that died stays lost while any other process
/// holds the pool, even when no cargo or compiler runs: an arbitrary holder
/// may still return a token. Once it lets go, the lost slot comes back.
#[test]
fn a_top_up_waits_for_every_pool_holder() {
    let fixture = Fixture::new("basic");
    fixture.configure("[pool]\nslots = 2\n");
    fixture.set_clock(0);
    fixture.start_daemon();
    let holder = jobserver::Client::open(&fixture.pool());
    let lost = jobserver::Client::open(&fixture.pool());
    lost.take();
    drop(lost);
    assert_eq!(fixture.status()["pool"], pool(2, 1, 0, 1));

    for available in 40_000..40_004 {
        assert_eq!(
            sample(&fixture, available)["pool"],
            pool(2, 1, 0, 1),
            "while another process holds the pool"
        );
    }

    drop(holder);
    for available in 40_010..40_030 {
        if sample(&fixture, available)["pool"] == pool(2, 2, 0, 0) {
            return;
        }
    }
    panic!("the lost slot never came back: {}", fixture.status());
}
