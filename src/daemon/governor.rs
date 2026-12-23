//! The memory governor and the bounded top-up (docs/host-pool.md): one thread
//! of the daemon that watches the machine's memory and keeps the host pool at
//! its target of free slots (`crate::pool::target`).
//!
//! Every [`TICK`], it **drains** the free slots above the target: a surplus,
//! whoever gave it.
//!
//! Every [`SAMPLE`] of its clock, it samples memory (`crate::memory`):
//!
//! - **Withhold.** Below the low watermark (available physical memory or,
//!   on Windows, available commit), it takes one free slot out of the pool
//!   and holds it, leaving the pool at least one slot. With no slot free it
//!   waits for one in line with the pool's processes ([`Line`]), and the
//!   broker takes one back from a run for it. Running jobs are never
//!   interrupted.
//! - **Return.** Above the high watermark (both figures), it gives every
//!   withheld slot back. Between the two, nothing changes: the gap keeps it
//!   from swinging back and forth.
//! - **Top up.** Once the pool has been quiet for [`QUIET`] ([`Look::quiet`]), it
//!   raises the free slots to the target, giving back the slots that
//!   processes took with them when they died. While slots are missing and
//!   the pool is not quiet, `status` says what keeps it so.
//!
//! It also says whether memory is short now ([`Governor::pressed`]), has new
//! runs wait when it has not been for long ([`Governor::holds_runs`]), and keeps the least memory seen since a run started
//! ([`Watch`]), which tells a run that failed for want of it.
//!
//! Each of these goes to the event log (`super::events`). `status` shows a
//! sample once the governor has acted on it.
//!
//! Its clock is the time since the daemon started, or in debug builds the
//! test seam's, as are the memory figures (`crate::config::Seam`).

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::config::{Config, MemoryConfig, Seam};
use crate::pool::{Adjustment, Holders, Line, Pool};
use crate::{clock, config, memory, status};

use super::Log;
use super::events::Events;

/// How long, by its clock, memory must have been short for new runs to stop
/// waiting for it.
const HOLD_RUNS: u64 = 2 * 60 * 1000;

/// How often the governor looks.
const TICK: Duration = Duration::from_millis(100);

/// How often, by its clock, it samples memory: milliseconds.
const SAMPLE: u64 = 1000;

/// How long, by its clock, the pool must have been quiet for a top-up:
/// milliseconds.
const QUIET: u64 = 2000;

/// A megabyte, as the configuration counts.
const MB: u64 = 1 << 20;

/// The low watermark is never below this by default: 6 GB, or a quarter
/// of RAM on a machine with less than 24 GB, where 6 GB would be most of it
/// and memory would always count as short.
const LOW_FLOOR: u64 = 6 << 30;

/// The high watermark is the low one plus this by default: 4 GB, or an
/// eighth of RAM on a machine with less than 32 GB.
const BAND: u64 = 4 << 30;

pub struct Governor {
    config: MemoryConfig,
    /// The configuration file, which holds the test seam.
    config_file: PathBuf,
    /// The seam as the daemon started with it.
    seam: Seam,
    /// The last sample, with its watermarks, for `status`.
    memory: Mutex<Option<status::Memory>>,
    /// Why the pool is short of its target and cannot be topped up, for
    /// `status`.
    blocked: Mutex<Option<status::TopUpBlocked>>,
    /// Its clock at the first of the samples below the low watermark that
    /// the last one ends; `None` when the last one was not below it.
    low_since: Mutex<Option<u64>>,
    /// Its clock at its last look: milliseconds.
    clock: AtomicU64,
    /// The watches of the runs in flight.
    watches: Mutex<Vec<Weak<Mutex<Lows>>>>,
}

/// The least memory seen while a [`Watch`] was kept.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Lows {
    /// Available physical memory, in bytes; `None` without a sample.
    pub available: Option<u64>,
    /// Available commit, where the machine has a figure.
    pub commit_available: Option<u64>,
    /// Whether a sample was below the low watermark.
    pub pressed: bool,
}

impl Lows {
    fn see(&mut self, available: u64, commit_available: Option<u64>, pressed: bool) {
        let least = |seen: Option<u64>, now: u64| Some(seen.map_or(now, |seen| seen.min(now)));
        self.available = least(self.available, available);
        if let Some(commit) = commit_available {
            self.commit_available = least(self.commit_available, commit);
        }
        self.pressed |= pressed;
    }
}

/// Watches memory for a run ([`Governor::watch`]), until dropped.
pub struct Watch(Arc<Mutex<Lows>>);

impl Watch {
    pub fn lows(&self) -> Lows {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Governor {
    /// A governor with the watermarks `config` sets, read from
    /// `config_file`; the error says why they cannot be used.
    pub fn new(config: &Config, config_file: PathBuf) -> Result<Self, String> {
        let seam = config.seam();
        // Without a reading, the default low watermark is its floor.
        let total = read(&seam).map_or(0, |sample| sample.total);
        Watermarks::new(&config.memory, total)?;
        Ok(Self {
            config: config.memory,
            config_file,
            seam,
            memory: Mutex::new(None),
            blocked: Mutex::new(None),
            low_since: Mutex::new(None),
            clock: AtomicU64::new(0),
            watches: Mutex::new(Vec::new()),
        })
    }

    /// The last sample and its watermarks; `None` before the first, or while
    /// memory cannot be read.
    pub fn memory(&self) -> Option<status::Memory> {
        self.memory
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether memory was below the low watermark at the last sample.
    pub fn pressed(&self) -> bool {
        self.low_since().is_some()
    }

    /// Whether a new run is to wait for memory: it is short, and has been for
    /// less than [`HOLD_RUNS`]. Short for longer, what holds it is not about
    /// to let go (it may be nothing of heli's), and no run waits for it.
    pub fn holds_runs(&self) -> bool {
        self.low_since().is_some_and(|since| {
            self.clock.load(Ordering::SeqCst).saturating_sub(since) < HOLD_RUNS
        })
    }

    fn low_since(&self) -> std::sync::MutexGuard<'_, Option<u64>> {
        self.low_since
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Watches memory from the last sample on.
    pub fn watch(&self) -> Watch {
        let mut lows = Lows::default();
        if let Some(memory) = self.memory() {
            lows.see(memory.available, memory.commit_available, self.pressed());
        }
        let lows = Arc::new(Mutex::new(lows));
        self.watches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::downgrade(&lows));
        Watch(lows)
    }

    /// Takes in `sample`: whether memory is short, and the watches.
    fn observe(&self, sample: Option<&memory::Sample>) {
        let pressed = sample.is_some_and(|sample| {
            Watermarks::new(&self.config, sample.total).is_ok_and(|marks| marks.pressed(sample))
        });
        let now = self.clock.load(Ordering::SeqCst);
        {
            let mut since = self.low_since();
            *since = pressed.then(|| since.unwrap_or(now));
        }
        let Some(sample) = sample else {
            return;
        };
        self.watches
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|watch| {
                let Some(lows) = watch.upgrade() else {
                    return false;
                };
                lows.lock().unwrap_or_else(PoisonError::into_inner).see(
                    sample.available,
                    sample.commit_available,
                    pressed,
                );
                true
            });
    }

    /// Why slots are missing from the pool that cannot be given back yet, as
    /// of the last sample; `None` when none are.
    pub fn blocked(&self) -> Option<status::TopUpBlocked> {
        *self.blocked.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Governs `pool` until the daemon exits or hands over (`handed_over`),
    /// recording what it does in `events`, and its errors in `log`. `lent`
    /// tells the slots lent to run pools (Σ lent), `direct_runs` whether
    /// any open run draws directly from the host pool, `known_holders` the
    /// processes that hold the pool for no slot of their own, and
    /// `held_elsewhere` the slots retiring daemons hold for their runs
    /// (`None` when one of them cannot tell), which `status` does not show
    /// as missing.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn run(
        &self,
        pool: &Arc<Pool>,
        events: &Events,
        log: &Log,
        lent: impl Fn() -> u32,
        direct_runs: impl Fn() -> bool,
        known_holders: impl Fn() -> Vec<u32>,
        held_elsewhere: impl Fn() -> Option<u32>,
        handed_over: &std::sync::atomic::AtomicBool,
    ) -> ! {
        let started = Instant::now();
        let mut seam = self.seam;
        let mut last_sample: Option<u64> = None;
        let mut quiet_since: Option<u64> = None;
        let mut unreadable = false;
        // Made the first time a slot is to be withheld and none is free.
        let mut line: Option<Arc<Line>> = None;
        // The figures and low watermark of the last pressed sample.
        let mut pressed_at = Value::Null;
        loop {
            // The pool is a new daemon's after a handover: it governs it.
            while handed_over.load(Ordering::SeqCst) {
                // The new daemon watches the memory: nothing here is held for
                // it, and the place in line, with its handle, is given up.
                *self.low_since() = None;
                if let Some(line) = line.take() {
                    line.stop();
                }
                std::thread::sleep(Duration::from_secs(3600));
            }
            if let Some(current) = config::current_seam(&self.config_file) {
                seam = current;
            }
            let now = seam.clock_ms.unwrap_or_else(|| {
                u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
            });
            self.clock.store(now, Ordering::SeqCst);
            match line.as_ref().map(|line| line.got()) {
                Some(Ok(Some(withheld))) => events.record(
                    "withhold",
                    with(pressed_at.clone(), json!({"withheld": withheld})),
                ),
                Some(Err(error)) => {
                    log.write(&format!("cannot wait for a slot to withhold: {error}"));
                    if let Some(line) = line.take() {
                        line.stop();
                    }
                }
                Some(Ok(None)) | None => {}
            }
            match pool.drain(&lent) {
                Ok(Some(drain)) => events.record("drain", adjustment(drain)),
                Ok(None) => {}
                Err(error) => log.write(&format!("cannot drain the pool: {error}")),
            }
            if last_sample.is_none_or(|last| now >= last.saturating_add(SAMPLE)) {
                last_sample = Some(now);
                let sample = read(&seam);
                self.observe(sample.as_ref().ok());
                match &sample {
                    Ok(sample) => {
                        self.govern(sample, pool, &mut line, &mut pressed_at, events, log);
                    }
                    // Nothing says memory is short still: stop waiting, or
                    // the broker lends none until it can be read again.
                    Err(_) => leave(line.as_deref()),
                }
                let now_held = look(pool, &direct_runs, &known_holders);
                quiet_since = now_held.quiet().then(|| quiet_since.unwrap_or(now));
                // Read for `status` only: a retiring daemon rewrites its
                // figure after its slots have moved, so the drain and the
                // top-up do not go by it.
                let elsewhere = held_elsewhere();
                let short =
                    pool.unaccounted(|| lent().saturating_add(elsewhere.unwrap_or_default()));
                self.note_blocked(
                    short,
                    Look {
                        direct_runs: now_held.direct_runs || elsewhere.is_none(),
                        ..now_held
                    },
                );
                if quiet_since.is_some_and(|since| now.saturating_sub(since) >= QUIET) {
                    // Quiet again once the free slots are counted: a cargo
                    // that started since the look above may have taken some.
                    match pool.top_up(&lent, || look(pool, &direct_runs, &known_holders).quiet()) {
                        Ok(Some(top_up)) => events.record("top-up", adjustment(top_up)),
                        Ok(None) => {}
                        Err(error) => log.write(&format!("cannot top the pool up: {error}")),
                    }
                }
                self.show(sample, &mut unreadable, log);
            }
            std::thread::sleep(TICK);
        }
    }

    /// Records for `status` why `short` slots cannot come back, keeping since
    /// when.
    fn note_blocked(&self, short: u32, look: Look) {
        let mut blocked = self.blocked.lock().unwrap_or_else(PoisonError::into_inner);
        *blocked = (short > 0 && !look.quiet()).then(|| status::TopUpBlocked {
            since: blocked.map_or_else(clock::now, |blocked| blocked.since),
            slots: short,
            holders: look.holders.map(|holders| holders.others),
            excluded: look.holders.map_or(0, |holders| holders.excluded),
            direct_runs: look.direct_runs,
        });
    }

    /// Withholds a slot, or returns them, as `sample` asks.
    fn govern(
        &self,
        sample: &memory::Sample,
        pool: &Arc<Pool>,
        line: &mut Option<Arc<Line>>,
        pressed_at: &mut Value,
        events: &Events,
        log: &Log,
    ) {
        // A total that changed (the seam's) can only make the watermarks
        // unusable; the governor then waits for usable ones.
        let Ok(marks) = Watermarks::new(&self.config, sample.total) else {
            leave(line.as_deref());
            return;
        };
        let figures = json!({
            "available": sample.available,
            "commit_available": sample.commit_available,
        });
        if marks.pressed(sample) {
            *pressed_at = with(figures.clone(), json!({"low_watermark": marks.low}));
            match pool.withhold() {
                Ok(Some(withheld)) => events.record(
                    "withhold",
                    with(
                        figures,
                        json!({"withheld": withheld, "low_watermark": marks.low}),
                    ),
                ),
                // No slot is free: wait for one.
                Ok(None) if pool.may_withhold() => {
                    if line.is_none() {
                        match Line::new(Arc::clone(pool)) {
                            Ok(made) => *line = Some(made),
                            Err(error) => {
                                log.write(&format!("cannot wait for a slot to withhold: {error}"));
                            }
                        }
                    }
                    if let Some(line) = line {
                        line.join();
                    }
                }
                // No more may be withheld: waiting would only keep the
                // broker from lending.
                Ok(None) => leave(line.as_deref()),
                Err(error) => log.write(&format!("cannot withhold a slot: {error}")),
            }
            return;
        }
        // Before the withheld slots come back: not to take one of them.
        leave(line.as_deref());
        if marks.relieved(sample) {
            match pool.return_withheld() {
                Ok(0) => {}
                Ok(returned) => events.record(
                    "return",
                    with(
                        figures,
                        json!({"slots": returned, "high_watermark": marks.high}),
                    ),
                ),
                Err(error) => log.write(&format!("cannot return the withheld slots: {error}")),
            }
        }
    }

    /// Makes `sample` what `status` shows. Memory that cannot be read shows
    /// as none, and is logged when it stops being readable (`unreadable`
    /// says whether it was already).
    fn show(&self, sample: std::io::Result<memory::Sample>, unreadable: &mut bool, log: &Log) {
        let shown = match sample {
            Ok(sample) => {
                *unreadable = false;
                Watermarks::new(&self.config, sample.total)
                    .ok()
                    .map(|marks| status::Memory {
                        total: sample.total,
                        available: sample.available,
                        commit_available: sample.commit_available,
                        low_watermark: marks.low,
                        high_watermark: marks.high,
                    })
            }
            Err(error) => {
                if !*unreadable {
                    log.write(&format!("cannot read the memory: {error}"));
                }
                *unreadable = true;
                None
            }
        };
        *self.memory.lock().unwrap_or_else(PoisonError::into_inner) = shown;
    }
}

/// Ends the wait of `line`, if there is one, for a slot.
fn leave(line: Option<&Line>) {
    if let Some(line) = line {
        line.leave();
    }
}

/// What may still give a slot back to the host pool.
#[derive(Debug, Clone, Copy)]
struct Look {
    /// A heli run draws directly from the host pool (runs with their own run
    /// pool draw only through the broker, whose loans `Σ lent` already leaves
    /// out of the target).
    direct_runs: bool,
    /// Who else holds the pool open; `None` when that cannot be known.
    holders: Option<Holders>,
}

impl Look {
    /// Whether nothing may give a slot back: the pool is quiet. Any live
    /// holder, not only a recognized cargo or compiler, may; where the
    /// holders cannot be known, one may. A command guardian holds the pool
    /// for an arbitrary exec whose daemon died, and counts unless this daemon
    /// knows it (its command slot is then in `Σ lent`).
    fn quiet(self) -> bool {
        !self.direct_runs && self.holders.is_some_and(|holders| holders.others == 0)
    }
}

/// Looks at who may give a slot back now.
fn look(
    pool: &Pool,
    direct_runs: &impl Fn() -> bool,
    known_holders: &impl Fn() -> Vec<u32>,
) -> Look {
    Look {
        direct_runs: direct_runs(),
        holders: pool.holders(known_holders).ok(),
    }
}

/// An adjustment of the pool, as the event log has it.
fn adjustment(adjustment: Adjustment) -> Value {
    json!({
        "slots": adjustment.slots,
        "free": adjustment.free,
        "target": adjustment.target,
    })
}

/// `fields` and `more`, two JSON objects, as one.
fn with(mut fields: Value, more: Value) -> Value {
    if let (Value::Object(fields), Value::Object(more)) = (&mut fields, more) {
        fields.extend(more);
    }
    fields
}

/// The memory: the seam's, else the machine's.
fn read(seam: &Seam) -> std::io::Result<memory::Sample> {
    match seam.memory {
        Some(injected) => Ok(memory::Sample {
            total: injected.total_mb.saturating_mul(MB),
            available: injected.available_mb.saturating_mul(MB),
            commit_available: injected.commit_available_mb.map(|mb| mb.saturating_mul(MB)),
        }),
        None => memory::sample(),
    }
}

/// The two watermarks, in bytes.
#[derive(Debug, Clone, Copy)]
struct Watermarks {
    low: u64,
    high: u64,
}

impl Watermarks {
    /// The watermarks `config` sets on a machine with `total` bytes of RAM.
    fn new(config: &MemoryConfig, total: u64) -> Result<Self, String> {
        let low = config
            .low_watermark_mb
            .map_or((total / 10).max(LOW_FLOOR.min(total / 4)), |mb| {
                mb.saturating_mul(MB)
            });
        let high = config
            .high_watermark_mb
            .map_or(low.saturating_add(BAND.min(total / 8)), |mb| {
                mb.saturating_mul(MB)
            });
        if high <= low {
            return Err(format!(
                "invalid configuration: [memory] high_watermark_mb ({} MB) must be above \
                 the low watermark ({} MB)",
                high / MB,
                low / MB
            ));
        }
        Ok(Self { low, high })
    }

    /// Whether memory is short: available physical memory or available
    /// commit below the low watermark.
    fn pressed(&self, sample: &memory::Sample) -> bool {
        sample.available < self.low
            || sample
                .commit_available
                .is_some_and(|commit| commit < self.low)
    }

    /// Whether memory has recovered: both above the high watermark.
    fn relieved(&self, sample: &memory::Sample) -> bool {
        sample.available > self.high
            && sample
                .commit_available
                .is_none_or(|commit| commit > self.high)
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::sync::Arc;

    use serde_json::Value;

    use super::{Governor, MB};
    use crate::config::Config;
    use crate::daemon::Log;
    use crate::daemon::events::Events;
    use crate::memory;
    use crate::pool::{Line, Pool};

    /// Once no more may be withheld, the governor leaves the line it is in:
    /// the broker would lend nothing for as long as it stayed.
    #[test]
    fn the_governor_leaves_the_line_once_no_more_may_be_withheld() {
        let dir = crate::test_tmp::tempdir();
        let name = if cfg!(windows) {
            OsString::from(format!("heli-leaves-test-{}", std::process::id()))
        } else {
            dir.path().join("pool").into_os_string()
        };
        let pool = Arc::new(Pool::open(&name, 2).unwrap().0);
        assert_eq!(pool.withhold().unwrap(), Some(1));
        // The last free slot goes out on loan: none is left to withhold.
        // (A second `Pool::open` of the same FIFO fails on Unix: one daemon
        // owns a pool.)
        assert!(pool.lend(&std::sync::atomic::AtomicU32::new(0)).unwrap());
        let mut line = Some(Line::new(Arc::clone(&pool)).unwrap());
        line.as_ref().unwrap().join();
        assert!(pool.owed());

        let config = Config::default();
        let governor = Governor::new(&config, dir.path().join("config.toml")).unwrap();
        let sample = memory::Sample {
            total: 65_536 * MB,
            available: MB,
            commit_available: None,
        };
        governor.govern(
            &sample,
            &pool,
            &mut line,
            &mut Value::Null,
            &Events::new(dir.path().join("events"), MB),
            &Log { file: None },
        );
        assert!(!pool.owed());
        line.unwrap().stop();
    }
}
