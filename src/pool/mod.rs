//! The host pool (docs/host-pool.md): one jobserver with N slots, which every
//! run and every cargo, rustc and build script it starts draws from, through
//! `CARGO_MAKEFLAGS` ([`Pool::makeflags`]).
//!
//! - **Windows**: a named semaphore in the logon session's namespace, with
//!   maximum count N; its count is the free slots.
//! - **Unix**: a FIFO with mode 0600 in a directory of mode 0700, holding one
//!   byte per free slot.
//!
//! A slot is taken by a process the jobserver protocol starts for each job
//! beyond its first: each process has one implicit job outside the pool, so
//! no run ever waits for another to finish, and k processes run at most
//! N + k jobs.
//!
//! **Adoption.** The daemon keeps the pool open for its whole life. A
//! restarted daemon adopts the pool it finds still held by some process (a
//! cargo still building): that cargo gives its slots back to the same pool,
//! so a restart never doubles it. A semaphore lives while any handle to it
//! is open, and a FIFO keeps its bytes only while some process holds it
//! open; one that nobody held has none, and the daemon fills it again.
//!
//! **Lifetime.** A pool lives while some process holds it, and no longer:
//! once its daemon is gone and nobody holds it, a bare cargo pointed at it
//! cannot open it, warns, and builds with a pool of its own. A semaphore
//! goes with its last handle; a FIFO's path stays, so the daemon's warden
//! removes it (`remove_when_released`, Unix only).
//!
//! **Accounting.** The pool keeps the slots the memory governor withholds
//! ([`Pool::withhold`]), and adjusts its free slots to its [`target`]: a
//! top-up raises them to it once nobody can still give a slot back
//! ([`Pool::top_up`]), a drain lowers them to it at any time
//! ([`Pool::drain`]). Whether another process holds the pool open is
//! [`Pool::holders`].
//!
//! The counts are snapshots: other processes take and return slots at any
//! moment.
//!
//! **A place in line** ([`Line`]). The memory governor withholds a slot of
//! a pool with none free by waiting for one, as the processes on the pool
//! do: a take that never waits loses every released slot to those that wait.
//!
//! **Run pools** ([`RunPool`]). Each heli run draws from a jobserver of its
//! own, named after the host pool and the run (`<pool>-r17`), which starts
//! with no free slot. The [`broker`] lends it slots from the host pool and
//! takes them back.

pub mod broker;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
use unix as platform;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
use windows as platform;

use std::ffi::{OsStr, OsString};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

pub use platform::Waiter;

use crate::status;

/// The most slots a pool may have: a FIFO's whole capacity must fit them.
pub const MAX_SLOTS: u32 = 1024;

/// The default size: the number of logical CPUs heli may use, as for
/// cargo's own default `-j`.
pub fn default_slots() -> u32 {
    std::thread::available_parallelism()
        .map_or(1, |cpus| u32::try_from(cpus.get()).unwrap_or(MAX_SLOTS))
        .min(MAX_SLOTS)
}

/// The host pool, held open.
pub struct Pool {
    jobserver: platform::Jobserver,
    /// The slots the memory governor holds out of the pool. Its lock is the
    /// pool's: every change to the slots counted out of the pool (withheld,
    /// lent) happens under it, with the slot's move.
    withheld: Mutex<u32>,
    /// Whether the governor waits in line for a slot ([`Line`]).
    owed: AtomicBool,
    /// Whether a slot was taken back from a run for the wait in progress
    /// ([`Pool::mark_reclaimed`]).
    reclaimed: AtomicBool,
    /// Whether the pool was disowned: no slot is withheld from it again.
    /// Set under the `withheld` lock.
    retired: AtomicBool,
}

/// A non-owning attachment that keeps an existing host pool alive. A command
/// guardian holds one so a replacement daemon adopts, rather than recreates,
/// the pool while an accounted command survives its daemon.
pub struct Attachment {
    _jobserver: platform::Jobserver,
}

impl Attachment {
    /// Attaches to the existing pool `name`, without taking its ownership or
    /// changing any slot. It is an error if the pool no longer exists.
    pub fn attach(name: &OsStr) -> io::Result<Self> {
        Ok(Self {
            _jobserver: platform::Jobserver::attach(name)?,
        })
    }
}

/// How [`Pool::open`] found the pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opened {
    /// It made a new pool, with every slot free.
    Created,
    /// A process still held the pool, which it now holds too, as it was.
    Adopted,
}

impl Pool {
    /// Adopts the pool `name` (a semaphore name on Windows, a FIFO path
    /// elsewhere) if some process still holds it, else creates it with
    /// `slots` free slots.
    pub fn open(name: &OsStr, slots: u32) -> io::Result<(Self, Opened)> {
        if !(1..=MAX_SLOTS).contains(&slots) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("a pool has 1 to {MAX_SLOTS} slots, not {slots}"),
            ));
        }
        let (jobserver, opened) = platform::Jobserver::open(name, slots)?;
        let pool = Self {
            jobserver,
            withheld: Mutex::new(0),
            owed: AtomicBool::new(false),
            reclaimed: AtomicBool::new(false),
            retired: AtomicBool::new(false),
        };
        Ok((pool, opened))
    }

    /// The host pool's name, which a command guardian attaches to.
    pub fn name(&self) -> &OsStr {
        self.jobserver.name()
    }

    /// The value of `CARGO_MAKEFLAGS` that points a cargo at this pool.
    pub fn makeflags(&self) -> OsString {
        makeflags_for(self.jobserver.auth()).into()
    }

    /// N.
    pub fn slots(&self) -> u32 {
        self.jobserver.slots()
    }

    /// The free slots, as counted now.
    pub fn free(&self) -> io::Result<u32> {
        self.jobserver.free()
    }

    /// Takes a free slot out of the pool for a loan to a run pool, if there
    /// is one, and counts it in `lent`, as one step for [`Pool::drain`] and
    /// [`Pool::top_up`].
    pub fn lend(&self, lent: &AtomicU32) -> io::Result<bool> {
        let _accounts = self.withheld();
        let taken = self.jobserver.take(1)? == 1;
        if taken {
            lent.fetch_add(1, Ordering::SeqCst);
        }
        Ok(taken)
    }

    /// Stops counting a loan in `lent` and gives its slot back, as one step
    /// for [`Pool::drain`] and [`Pool::top_up`]. `false` when the pool is
    /// already full (on Windows, at its maximum count), and the slot is
    /// dropped.
    pub fn repay(&self, lent: &AtomicU32) -> io::Result<bool> {
        let _accounts = self.withheld();
        // Every change to `lent` happens under this lock.
        let loans = lent.load(Ordering::SeqCst);
        lent.store(loans.saturating_sub(1), Ordering::SeqCst);
        Ok(self.jobserver.give(1)? == 1)
    }

    /// Creates the run pool of run `run`: `<this pool's name>-<run>`, with
    /// no free slot and room for all of this pool's.
    pub fn run_pool(&self, run: &str) -> io::Result<RunPool> {
        let mut name = self.jobserver.name().to_owned();
        name.push(format!("-{run}"));
        let jobserver = platform::Jobserver::create_empty(&name, self.slots())?;
        Ok(RunPool { jobserver })
    }

    /// The slots, as counted now.
    pub fn status(&self) -> status::Pool {
        let withheld = *self.withheld();
        let slots = self.jobserver.slots();
        // A count that cannot be read shows as no free slot.
        let free = self.jobserver.free().unwrap_or(0);
        status::Pool {
            slots,
            free,
            withheld,
            in_use: slots.saturating_sub(free).saturating_sub(withheld),
        }
    }

    /// Takes one free slot out of the pool and withholds it, unless that
    /// would leave the pool fewer than one slot. Returns the slots withheld
    /// after it, or `None` when it took none (no slot was free, or the pool
    /// is disowned).
    pub fn withhold(&self) -> io::Result<Option<u32>> {
        let mut withheld = self.withheld();
        if !self.room_to_withhold(*withheld) || self.jobserver.take(1)? == 0 {
            return Ok(None);
        }
        *withheld += 1;
        Ok(Some(*withheld))
    }

    /// Whether one more slot may be withheld: the pool keeps at least one,
    /// and a disowned pool is not this daemon's to withhold from.
    pub fn may_withhold(&self) -> bool {
        self.room_to_withhold(*self.withheld())
    }

    fn room_to_withhold(&self, withheld: u32) -> bool {
        !self.retired.load(Ordering::SeqCst) && withheld + 1 < self.jobserver.slots()
    }

    /// Whether the memory governor waits for a slot: it is the next one
    /// released that it should get, so none is lent meanwhile.
    pub fn owed(&self) -> bool {
        !self.retired.load(Ordering::SeqCst) && self.owed.load(Ordering::SeqCst)
    }

    /// Whether a slot was already taken back from a run for the governor's
    /// wait. Where another reader of the pool wins it (on Unix), no more are
    /// taken back for the same wait.
    fn reclaimed(&self) -> bool {
        self.reclaimed.load(Ordering::SeqCst)
    }

    /// Counts a slot taken back from a run for the wait in progress.
    fn mark_reclaimed(&self) {
        self.reclaimed.store(true, Ordering::SeqCst);
    }

    /// Withholds a slot already taken out of the pool, or gives it back when
    /// no more may be withheld; the slots withheld after it, if it was kept.
    fn keep(&self) -> io::Result<Option<u32>> {
        let mut withheld = self.withheld();
        if !self.room_to_withhold(*withheld) {
            self.jobserver.give(1)?;
            return Ok(None);
        }
        *withheld += 1;
        Ok(Some(*withheld))
    }

    /// Gives every withheld slot back to the pool, and returns how many
    /// there were. A slot the pool has no room for (it holds a surplus
    /// already) is not given.
    pub fn return_withheld(&self) -> io::Result<u32> {
        let mut withheld = self.withheld();
        let returned = *withheld;
        self.jobserver.give(returned)?;
        *withheld = 0;
        Ok(returned)
    }

    /// The free slots missing from the [`target`], `lent` telling the slots
    /// heli has taken for its runs: those something else holds, or lost. Read
    /// with the loans under the pool's lock, so a slot on its way is neither
    /// counted twice nor missed.
    pub fn unaccounted(&self, lent: impl Fn() -> u32) -> u32 {
        let withheld = self.withheld();
        let target = target(self.jobserver.slots(), *withheld, lent());
        // A count that cannot be read shows nothing missing.
        target.saturating_sub(self.jobserver.free().unwrap_or(target))
    }

    /// Raises the free slots to the [`target`], `lent` telling the slots
    /// lent to run pools; `None` when they are not below it, or when the
    /// pool is not `quiet` once they are counted. Only safe when no process
    /// holds a slot it will give back (the governor's quiescence), so
    /// `quiet` confirms it after the count: a process that takes a slot
    /// after the count is alive then, and the top-up waits for it; one that
    /// takes a slot later takes one the count had as free, which the top-up
    /// does not replace.
    pub fn top_up(
        &self,
        lent: impl Fn() -> u32,
        quiet: impl FnOnce() -> bool,
    ) -> io::Result<Option<Adjustment>> {
        let withheld = self.withheld();
        let target = target(self.jobserver.slots(), *withheld, lent());
        let free = self.jobserver.free()?;
        if free >= target || !quiet() {
            return Ok(None);
        }
        let given = self.jobserver.give(target - free)?;
        Ok((given > 0).then_some(Adjustment {
            slots: given,
            free: free + given,
            target,
        }))
    }

    /// Takes the free slots above the [`target`] out of the pool, `lent`
    /// telling the slots lent to run pools; `None` when there are none. Safe
    /// at any time: such a slot is a surplus, whoever gave it.
    pub fn drain(&self, lent: impl Fn() -> u32) -> io::Result<Option<Adjustment>> {
        let withheld = self.withheld();
        let target = target(self.jobserver.slots(), *withheld, lent());
        let free = self.jobserver.free()?;
        if free <= target {
            return Ok(None);
        }
        let taken = self.jobserver.take(free - target)?;
        Ok((taken > 0).then_some(Adjustment {
            slots: taken,
            free: free - taken,
            target,
        }))
    }

    /// Gives up owning the pool, for a daemon that hands over
    /// (`crate::daemon::retiring`): a new daemon adopts it, and this one
    /// still lends its slots to its own runs. On Unix it releases the
    /// pool's lock; a semaphore has none.
    pub fn disown(&self) -> io::Result<()> {
        // Before the withheld slots come back (`Daemon::hand_over`): the
        // governor's place in line, woken by them, must not keep one.
        {
            let _accounts = self.withheld();
            self.retired.store(true, Ordering::SeqCst);
        }
        self.jobserver.disown()
    }

    /// Who besides this process holds the pool open, and so may hold slots
    /// it will give back; `known` tells the PIDs of the processes heli knows
    /// to hold it for no slot of their own ([`Holders::excluded`]).
    pub fn holders(&self, known: impl Fn() -> Vec<u32>) -> io::Result<Holders> {
        self.jobserver.holders(&known)
    }

    /// Whether `makeflags`, a `CARGO_MAKEFLAGS` value, points at this pool.
    /// Cargo rewrites the value it was given for the programs it runs (it
    /// adds `--jobserver-fds=` beside `--jobserver-auth=`), so the pool it
    /// names is compared, not the text.
    pub fn is_named_by(&self, makeflags: &OsStr) -> bool {
        makeflags.to_str().is_some_and(|flags| {
            flags
                .split_ascii_whitespace()
                .filter_map(|flag| flag.strip_prefix("--jobserver-auth="))
                .next_back()
                == Some(self.jobserver.auth())
        })
    }

    fn withheld(&self) -> MutexGuard<'_, u32> {
        self.withheld.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The memory governor's place in line for a slot of a pool with none free,
/// held by a thread of its own that waits as the pool's processes do.
pub struct Line {
    pool: Arc<Pool>,
    waiter: Waiter,
    state: Mutex<Place>,
    changed: Condvar,
}

#[derive(Default)]
struct Place {
    wanted: bool,
    /// The slots withheld after the one it last got, until asked.
    got: Option<u32>,
    /// Why it stopped, until asked.
    failed: Option<io::Error>,
    /// Whether its thread is to end ([`Line::stop`]).
    stopped: bool,
    /// Whether its thread has ended, or is about to: nobody waits for it.
    ended: bool,
}

impl Line {
    /// A place in line on `pool`, not waiting yet.
    pub fn new(pool: Arc<Pool>) -> io::Result<Arc<Self>> {
        let waiter = pool.jobserver.waiter()?;
        let line = Arc::new(Self {
            pool,
            waiter,
            state: Mutex::default(),
            changed: Condvar::new(),
        });
        let worker = Arc::clone(&line);
        // Not `thread::spawn`, which panics where the thread is refused, as
        // it may be while memory is short.
        std::thread::Builder::new()
            .name("heli-line".to_owned())
            .spawn(move || worker.work())?;
        Ok(line)
    }

    /// Waits for one slot, to withhold it, if it does not already. A line
    /// whose thread has ended waits no more, and the pool is owed nothing.
    pub fn join(&self) {
        let mut place = self.lock();
        if place.ended {
            return;
        }
        if !place.wanted {
            self.pool.reclaimed.store(false, Ordering::SeqCst);
        }
        place.wanted = true;
        self.pool.owed.store(true, Ordering::SeqCst);
        self.changed.notify_all();
    }

    /// Stops waiting. On Unix, where a blocked read cannot be cancelled, the
    /// thread takes its slot when one comes and gives it straight back.
    pub fn leave(&self) {
        let mut place = self.lock();
        if std::mem::take(&mut place.wanted) {
            self.pool.owed.store(false, Ordering::SeqCst);
            self.waiter.cancel();
        }
    }

    /// Stops waiting for good: its thread ends, and lets go of its handle to
    /// the pool once the governor lets go of the line. On Unix it ends with
    /// the wait it is in ([`Line::leave`]).
    pub fn stop(&self) {
        self.leave();
        self.lock().stopped = true;
        self.changed.notify_all();
    }

    /// The slots withheld after the one it got, once for each, or why it
    /// cannot wait. Once it has said why, its thread has ended.
    pub fn got(&self) -> io::Result<Option<u32>> {
        let mut place = self.lock();
        match place.failed.take() {
            Some(error) => Err(error),
            None => Ok(place.got.take()),
        }
    }

    fn work(&self) {
        let mut place = self.lock();
        loop {
            while !place.wanted && !place.stopped {
                place = self
                    .changed
                    .wait(place)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if place.stopped {
                place.ended = true;
                return;
            }
            // Armed under the lock, so a cancel is never lost.
            self.waiter.arm();
            drop(place);
            let taken = self.waiter.take();
            place = self.lock();
            let done = taken.and_then(|taken| match (taken, place.wanted) {
                (false, _) => Ok(()),
                (true, false) => self.pool.jobserver.give(1).map(drop),
                (true, true) => {
                    place.got = self.pool.keep()?;
                    place.wanted = false;
                    self.pool.owed.store(false, Ordering::SeqCst);
                    Ok(())
                }
            });
            if let Err(error) = done {
                place.failed = Some(error);
                place.ended = true;
                place.wanted = false;
                self.pool.owed.store(false, Ordering::SeqCst);
                return;
            }
        }
    }

    fn lock(&self) -> MutexGuard<'_, Place> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The host pool's target of free slots (docs/host-pool.md, "Bounded top-up"):
/// its `slots` (N), less the slots the memory governor has `withheld`, less
/// the slots `lent` to run pools (Σ lent). A top-up raises the free slots to
/// it, never above.
///
/// A broker that lends slots counts a loan as it takes the slot from the
/// pool, and stops counting it as it gives the slot back, each as one step
/// under the pool's lock ([`Pool::lend`], [`Pool::repay`]); the top-up and
/// the drain read the loans under it too. So they never see a slot both
/// back and still counted, which would look like a surplus, nor both gone
/// and not counted.
pub fn target(slots: u32, withheld: u32, lent: u32) -> u32 {
    slots.saturating_sub(withheld).saturating_sub(lent)
}

/// The processes besides the daemon that hold the pool open
/// ([`Pool::holders`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Holders {
    /// Those that may hold a slot they will give back.
    pub others: u32,
    /// Those heli knows to hold the pool for no slot of their own: the outer
    /// `cargo.exe` of a `cargo heli` client, and on every platform the
    /// guardians of execs whose command slot the daemon counts itself.
    pub excluded: u32,
}

/// Slots given to the pool or taken out of it, to meet its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Adjustment {
    /// How many.
    pub slots: u32,
    /// The free slots after it.
    pub free: u32,
    pub target: u32,
}

/// Once the daemon that owned the pool `name` is gone, removes the pool as
/// soon as no process holds it, unless a daemon owns it again by then: the
/// work of the pool's warden (`crate::daemon::warden`). Only a FIFO needs
/// it; a semaphore goes with its last handle.
#[cfg(unix)]
pub fn remove_when_released(name: &OsStr) {
    platform::remove_when_released(std::path::Path::new(name));
}

/// The value of `CARGO_MAKEFLAGS` that points a cargo at the pool `name`
/// (as [`Pool::open`] takes it), whether or not the pool exists now; the
/// error says why no cargo could find a pool of that name.
pub fn makeflags(name: &OsStr) -> io::Result<String> {
    Ok(makeflags_for(&platform::auth(name)?))
}

/// `CARGO_MAKEFLAGS` for the jobserver that `--jobserver-auth=` names `auth`.
fn makeflags_for(auth: &str) -> String {
    format!("-j --jobserver-auth={auth}")
}

/// A run's own jobserver, which only the [`broker`] fills. Dropping it
/// removes its name (on Unix, its path); processes that still hold it keep
/// it.
pub struct RunPool {
    jobserver: platform::Jobserver,
}

impl RunPool {
    /// The value of `CARGO_MAKEFLAGS` that points the run's processes here.
    pub fn makeflags(&self) -> OsString {
        makeflags_for(self.jobserver.auth()).into()
    }

    /// The free slots, as counted now.
    pub fn free(&self) -> io::Result<u32> {
        self.jobserver.free()
    }

    /// Takes a free slot if there is one, without waiting.
    pub fn try_take(&self) -> io::Result<bool> {
        Ok(self.jobserver.take(1)? == 1)
    }

    /// Puts a slot in; `false` when the pool is already full, and the slot
    /// was not put in.
    pub fn give(&self) -> io::Result<bool> {
        Ok(self.jobserver.give(1)? == 1)
    }

    /// A waiter that takes slots in line with the run's processes.
    pub fn waiter(&self) -> io::Result<Waiter> {
        self.jobserver.waiter()
    }
}

impl Drop for RunPool {
    fn drop(&mut self) {
        self.jobserver.remove();
    }
}

/// On Windows, returns the parent `cargo.exe` PID when `client_pid` was
/// invoked as `cargo heli …` (so that `cargo.exe` holds 1 idle handle to the
/// host pool semaphore while waiting on `cargo-heli.exe`).
#[cfg(windows)]
pub fn cargo_wrapper_pid(client_pid: u32) -> Option<u32> {
    platform::cargo_wrapper_pid(client_pid)
}

#[cfg(not(windows))]
pub fn cargo_wrapper_pid(_client_pid: u32) -> Option<u32> {
    None
}

/// Whether `name` can travel in `CARGO_MAKEFLAGS`: the jobserver protocol
/// ends the value at the first space, and cargo reads it as UTF-8.
fn check_name(name: &OsStr) -> io::Result<&str> {
    match name.to_str() {
        Some(text) if !text.is_empty() && !text.chars().any(char::is_whitespace) => Ok(text),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "{} cannot name a jobserver: it must be non-empty Unicode without spaces",
                name.display()
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use super::{Line, Pool};

    fn named(dir: &tempfile::TempDir, label: &str) -> OsString {
        if cfg!(windows) {
            OsString::from(format!("heli-{label}-test-{}", std::process::id()))
        } else {
            dir.path().join("pool").into_os_string()
        }
    }

    fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A place in line whose thread has ended cannot be joined: nothing
    /// would take the slot, and the pool would be owed one for good.
    #[test]
    fn a_place_in_line_that_ended_owes_no_slot() {
        let dir = crate::test_tmp::tempdir();
        let name = named(&dir, "ended");
        let pool = Arc::new(Pool::open(&name, 2).unwrap().0);
        let line = Line::new(Arc::clone(&pool)).unwrap();
        line.stop();
        until("the thread to end", || Arc::strong_count(&line) == 1);
        line.join();
        assert!(!pool.owed());
    }

    /// At handover the withheld slots go back for good: the old daemon's
    /// place in line, woken by them, keeps none.
    #[test]
    fn a_disowned_pool_keeps_no_slot_for_the_line() {
        let dir = crate::test_tmp::tempdir();
        let name = named(&dir, "disowned");
        let pool = Arc::new(Pool::open(&name, 3).unwrap().0);
        assert_eq!(pool.withhold().unwrap(), Some(1));
        assert_eq!(pool.jobserver.take(2).unwrap(), 2);
        let line = Line::new(Arc::clone(&pool)).unwrap();
        line.join();
        pool.disown().unwrap();
        assert!(!pool.owed());
        assert_eq!(pool.return_withheld().unwrap(), 1);
        // Time for the woken line to take the slot, and to give it back.
        std::thread::sleep(Duration::from_millis(500));
        let status = pool.status();
        assert_eq!((status.free, status.withheld), (1, 0));
        line.stop();
    }

    /// A stopped place in line ends its thread, which drops the line, and
    /// with it the handle that would count as another holder of the pool.
    #[test]
    fn a_stopped_place_in_line_lets_go_of_the_pool() {
        let dir = crate::test_tmp::tempdir();
        let name = if cfg!(windows) {
            OsString::from(format!("heli-line-test-{}", std::process::id()))
        } else {
            dir.path().join("pool").into_os_string()
        };
        let pool = Arc::new(Pool::open(&name, 1).unwrap().0);
        assert_eq!(pool.jobserver.take(1).unwrap(), 1);
        let line = Line::new(Arc::clone(&pool)).unwrap();
        line.join();
        line.stop();
        drop(line);
        // Where the wait cannot be cancelled, it ends with a slot.
        if cfg!(unix) {
            pool.jobserver.give(1).unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while Arc::strong_count(&pool) > 1 {
            assert!(Instant::now() < deadline, "the line was not let go");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
