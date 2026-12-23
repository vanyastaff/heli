//! An eviction pass (docs/build-store.md#eviction): the store as it is now,
//! what the ladder (`super::ladder`) would evict, and, unless the pass is a dry
//! run, the evictions themselves. `cargo heli gc` makes one pass; the daemon
//! makes one whenever the store is over its budget or a volume under its floor
//! (`crate::daemon::accounts`).
//!
//! **An eviction** never waits. Under cargo's locks, which heli tries and
//! does not wait for, it renames the victim into the trash (`super::trash`)
//! and lets go:
//!
//! - every one of cargo's lock files ([`super::LOCKS`]) in the directory's
//!   profile directories and anywhere inside the victim must be free;
//!   one that is not makes the directory busy, and the victim is skipped;
//! - heli holds them while it renames, but on Windows not those inside the
//!   victim: Windows refuses to rename a directory with a file open inside,
//!   so it lets go of those first, and the rename itself then fails if a
//!   cargo opened one meanwhile;
//! - the victim, and every directory between it and its root, must be a
//!   directory of its own, not a link;
//! - a directory of an unknown lock layout must not have changed within the
//!   hour, an orphan must still be one, with the same owner, and superseded
//!   intermediates must still be untouched since their `target/` directory
//!   was seen apart from its build directory.
//!
//! What is in the trash is deleted afterwards, by whoever made the pass
//! (`super::trash::empty`).
//!
//! Only one pass at a time evicts: `evict.lock` in the state directory.

use std::fs::File;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::kind::{Kept, LockScope};
use super::ladder::{self, Goals, Policy, Surveyed, Tier, Victim};
use super::registry::Registry;
use super::{Dir, Kind, Lock, State, orphan, trash};
use crate::config::StoreConfig;

/// The file whose lock a pass that evicts holds, in the state directory.
pub fn lock_file(state_dir: &Path) -> PathBuf {
    state_dir.join("evict.lock")
}

/// A volume that holds a store or a registered `target/` directory.
#[derive(Debug, Clone, Serialize)]
pub struct Volume {
    pub root: PathBuf,
    /// Its free bytes, if they can be read.
    pub free: Option<u64>,
    /// The bytes still in its trash, which count as free.
    pub pending: u64,
}

/// What a pass reclaims.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// What the ladder chooses over the budget or under the floor.
    Ladder,
    /// Every superseded directory, whatever the budget and the floor
    /// (`gc --superseded`).
    Superseded,
    /// Every orphan build directory and Cargo home, whole, whatever the
    /// budget, the floor and `orphan_hours` (`gc --orphans`, #144).
    Orphans,
}

/// What a pass found and did.
#[derive(Debug)]
pub struct Pass {
    /// Some directories were left alone: a run is in flight in their
    /// workspace (`super::lease`).
    pub runtime_busy: bool,
    pub policy: Policy,
    pub dirs: Vec<Surveyed>,
    /// What every directory takes together.
    pub used: u64,
    /// The busy directories (a cargo builds in them), and what they take:
    /// the ladder cannot touch them.
    pub busy_dirs: usize,
    pub busy_bytes: u64,
    pub volumes: Vec<Volume>,
    /// What the pass had to free.
    pub goals: Goals,
    /// What its victims do not free: the goals left unmet by the plan.
    pub left: Goals,
    /// The victims: planned in a dry run, else evicted, in order.
    pub victims: Vec<Victim>,
    /// Victims that could not be evicted, and why.
    pub skipped: Vec<(Victim, String)>,
}

/// Looks at the store at `now`, and plans what `scope` would evict
/// ([`Pass::victims`]); [`execute`] evicts it. A `dry_run` changes nothing
/// at all; otherwise the orphans' notes are brought up to date first
/// (`super::orphan`).
pub fn plan(
    config: &StoreConfig,
    registry: &Registry,
    state_dir: &Path,
    now: u64,
    dry_run: bool,
    scope: Scope,
) -> Pass {
    let policy = Policy::of(config);
    let mut dirs: Vec<Surveyed> = Vec::new();
    for dir in super::survey(config, registry, state_dir) {
        // A target directory that is a store's build directory is that.
        if dirs
            .iter()
            .any(|known| super::same_path(&known.dir.path, &dir.path))
        {
            continue;
        }
        dirs.push(Surveyed::of(dir, now, |dir| {
            if dry_run {
                orphan::since(dir)
            } else {
                // A note that cannot be written leaves the orphan unclaimed
                // since now: it waits.
                orphan::note(dir, State::Orphan, now).ok().flatten()
            }
        }));
    }
    if !dry_run {
        for surveyed in &dirs {
            if matches!(surveyed.dir.kind, Kind::Build | Kind::Home)
                && surveyed.state == State::Live
            {
                let _ = orphan::note(&surveyed.dir, State::Live, now);
            }
        }
    }
    let runtime_busy = dirs.iter().any(|surveyed| super::in_use(&surveyed.dir));
    // A shared `target/` directory is not heli's to manage (`super::kind`).
    let managed = || dirs.iter().filter(|surveyed| surveyed.dir.kind.managed());
    let used = managed().map(|surveyed| surveyed.measure.bytes).sum();
    let busy: Vec<&Surveyed> = managed()
        .filter(|surveyed| surveyed.state == State::Busy)
        .collect();
    let busy_bytes = busy.iter().map(|surveyed| surveyed.measure.bytes).sum();
    let volumes = volumes(config, registry, state_dir, &dirs);
    let goals = goals(&policy, used, busy_bytes, &volumes);
    let mut pass = Pass {
        runtime_busy,
        policy,
        busy_dirs: busy.len(),
        busy_bytes,
        dirs,
        used,
        volumes,
        goals: goals.clone(),
        left: Goals::default(),
        victims: Vec::new(),
        skipped: Vec::new(),
    };
    if scope == Scope::Ladder && !goals.any() {
        return pass;
    }
    let mut candidates = if scope == Scope::Orphans {
        ladder::orphans(&pass.dirs, now)
    } else {
        let tool_caches = config.tool_cache_patterns();
        let mut candidates = ladder::candidates(&pass.dirs, &policy, &tool_caches, now);
        // Under the floor, the ages do not hold on that volume: what the
        // ladder allows there whatever the age follows, for the floor only.
        candidates.extend(ladder::urgent(
            &pass.dirs,
            &policy,
            &tool_caches,
            now,
            &goals.floors,
        ));
        candidates
    };
    // What changed since the oldest run in flight started may be in use
    // (`super::changed_in_flight`): left out before the ladder chooses, so
    // that it chooses something else.
    if super::lease::in_flight_since().is_some() {
        let (left, kept): (Vec<Victim>, Vec<Victim>) = candidates
            .into_iter()
            .partition(|victim| super::changed_in_flight(newest(&pass.dirs[victim.dir], victim)));
        candidates = kept;
        pass.runtime_busy |= !left.is_empty();
        pass.skipped.extend(
            left.into_iter()
                .map(|victim| (victim, IN_FLIGHT.to_owned())),
        );
    }
    let mut left = goals;
    pass.victims = match scope {
        Scope::Ladder => ladder::plan(candidates, &pass.dirs, &mut left),
        Scope::Superseded => {
            left = Goals::default();
            candidates
                .into_iter()
                .filter(|victim| victim.tier == Tier::Superseded)
                .collect()
        }
        Scope::Orphans => {
            left = Goals::default();
            candidates
        }
    };
    pass.left = left;
    pass
}

/// Why the directory `index` of `pass` is not deleted whole at `now`, when
/// it is not: busy, kept by a rule of its kind (`super::kind::kept`), or
/// kept whole over a budget the pass cannot meet. `None` for one the pass
/// planned, or evicted, whole, and for one nothing keeps.
pub fn kept(pass: &Pass, index: usize, now: u64) -> Option<Kept> {
    let surveyed = &pass.dirs[index];
    if pass
        .victims
        .iter()
        .any(|victim| victim.dir == index && victim.path == surveyed.dir.path)
    {
        return None;
    }
    let idle = now.saturating_sub(surveyed.last_use);
    if let Some(kept) = super::kind::kept(surveyed, &pass.policy, now, idle) {
        return Some(kept);
    }
    (pass.goals.budget_unmet && surveyed.dir.kind == Kind::Build && surveyed.state == State::Live)
        .then(|| Kept {
            group: "live, kept whole: the budget cannot be met",
            why: "live, kept whole: the budget cannot be met (#122)".to_owned(),
        })
}

/// Evicts the victims `pass` planned, at `now`, in order: those that could
/// not be evicted move to [`Pass::skipped`]. The caller holds the lock of
/// [`lock_file`], and empties the trash afterwards.
pub fn execute(pass: &mut Pass, now: u64) {
    let planned = std::mem::take(&mut pass.victims);
    for victim in planned {
        match evict(&pass.dirs[victim.dir], &victim, now) {
            Ok(()) => pass.victims.push(victim),
            Err(why) => {
                pass.runtime_busy |= why.contains("run in flight");
                pass.skipped.push((victim, why));
            }
        }
    }
}

/// The fields of the event log's `evict` event for `victim`: its `tier`,
/// `path`, `bytes`, `reason`, and whether it was chosen under the floor
/// (`floor`).
pub fn event(victim: &Victim) -> serde_json::Value {
    serde_json::json!({
        "tier": victim.tier,
        "path": victim.path.to_string_lossy(),
        "bytes": victim.bytes,
        "reason": victim.reason,
        "floor": victim.floor,
    })
}

/// The volumes of `dirs`, with their free space and what their trash holds.
fn volumes(
    config: &StoreConfig,
    registry: &Registry,
    state_dir: &Path,
    dirs: &[Surveyed],
) -> Vec<Volume> {
    let mut volumes: Vec<Volume> = Vec::new();
    for root in dirs.iter().filter_map(|surveyed| surveyed.volume.as_ref()) {
        if volumes.iter().any(|known| known.root == *root) {
            continue;
        }
        volumes.push(Volume {
            root: root.clone(),
            free: super::volume::free(root),
            pending: 0,
        });
    }
    for trash in trash::all(config, registry, state_dir) {
        let pending = trash::pending(&trash);
        if pending == 0 {
            continue;
        }
        let root = super::volume::root(&trash);
        if let Some(volume) = volumes
            .iter_mut()
            .find(|volume| Some(&volume.root) == root.as_ref())
        {
            volume.pending += pending;
        }
    }
    volumes
}

/// What `policy` asks to free when the directories take `used`, the busy
/// ones among them `busy`, and the volumes are as `volumes` say. The
/// budget cannot be met when the busy directories alone hold more than
/// its target.
pub(crate) fn goals(policy: &Policy, used: u64, busy: u64, volumes: &[Volume]) -> Goals {
    let (budget, budget_unmet) = match policy.budget {
        Some(budget) if used > budget => {
            (used - Policy::target(budget), busy > Policy::target(budget))
        }
        _ => (0, false),
    };
    let floors = match policy.floor {
        None => Vec::new(),
        Some(floor) => volumes
            .iter()
            .filter_map(|volume| {
                let free = volume.free?.saturating_add(volume.pending);
                (free < floor).then(|| (volume.root.clone(), floor - free))
            })
            .collect(),
    };
    Goals {
        budget,
        budget_unmet,
        floors,
        margin: policy.floor.map_or(0, Policy::margin),
    }
}

impl Pass {
    /// What the pass could not free ([`Pass::left`]), for people: `budget
    /// still 469.2 GiB over its target; D:\ still 49.9 GiB under its
    /// floor`. `None` when its victims free all it had to.
    pub fn left_text(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.left.budget > 0 {
            parts.push(format!(
                "budget still {} over its target",
                super::sizes::human(self.left.budget)
            ));
        }
        for (root, need) in &self.left.floors {
            if *need > 0 {
                parts.push(format!(
                    "{} still {} under its floor",
                    root.display(),
                    super::sizes::human(*need)
                ));
            }
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }

    /// The budget the pass could not meet, when the busy directories alone
    /// hold more than its target ([`Goals::budget_unmet`]).
    pub fn unmet_budget(&self) -> Option<UnmetBudget> {
        self.goals.budget_unmet.then(|| UnmetBudget {
            budget: self.policy.budget.unwrap_or(0),
            used: self.used,
            busy_dirs: self.busy_dirs,
            busy_bytes: self.busy_bytes,
        })
    }
}

/// A budget a pass could not meet: what the busy directories hold is more
/// than the budget's target, so only victims of a free tier served it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnmetBudget {
    pub budget: u64,
    pub used: u64,
    pub busy_dirs: usize,
    pub busy_bytes: u64,
}

impl UnmetBudget {
    /// `budget 100.0 GiB cannot be met: 18 busy directories hold 200.0 GiB,
    /// more than 85 % of it`.
    pub fn describe(&self) -> String {
        format!(
            "budget {} cannot be met: {}",
            super::sizes::human(self.budget),
            self.holders()
        )
    }

    /// What holds the budget: `18 busy directories hold 200.0 GiB, more
    /// than 85 % of it`.
    pub fn holders(&self) -> String {
        format!(
            "{} busy director{} hold {}, more than 85 % of it",
            self.busy_dirs,
            if self.busy_dirs == 1 { "y" } else { "ies" },
            super::sizes::human(self.busy_bytes)
        )
    }
}

/// Evicts `victim` from `surveyed`: renames it into the trash under cargo's
/// locks (see the module docs). The error says why it was skipped.
fn evict(surveyed: &Surveyed, victim: &Victim, now: u64) -> Result<(), String> {
    let root = &surveyed.dir.path;
    if !reached_without_links(root, &victim.path) {
        return Err("gone, or reached through a link".to_owned());
    }
    let Some(trash) = surveyed.dir.trash() else {
        return Err("no trash".to_owned());
    };
    let home = surveyed.dir.kind.lock_scope() == LockScope::PackageCache;
    // A home has no profile directories: cargo's locks there are at its
    // root (`super::home::LOCKS`), and its files, a million, hold no nested
    // cargo cache worth a walk.
    let profiles = if home {
        Vec::new()
    } else {
        super::lock_dirs(root)
    };
    let mut outer = Vec::new();
    let mut inner = Vec::new();
    for profile in &profiles {
        for name in super::LOCKS {
            let lock = profile.join(name);
            if lock.starts_with(&victim.path) {
                inner.push(lock);
            } else {
                outer.push(lock);
            }
        }
    }
    if home {
        inner.extend(super::home::locks(root));
    } else {
        // A whole directory may contain a build-script's nested Cargo cache.
        // Recheck these locks after planning, including on Unix where rename
        // does not fail just because an active descendant has an open file.
        inner.extend(
            super::locks_inside(&victim.path)
                .map_err(|error| format!("cannot inspect nested Cargo locks: {error}"))?,
        );
    }
    inner.sort();
    inner.dedup();
    let _outer = hold(&outer)?;
    let held = hold(&inner)?;
    if victim.tier == Tier::Crate && crate::crates::linked(&victim.path) {
        return Err("a build directory links it now".to_owned());
    }
    if victim.tier == Tier::Unknown && !super::managed::unknown_is_reclaimable(&surveyed.dir) {
        return Err("unknown directory is not of cargo's layout".to_owned());
    }
    if super::unknown_layout(&profiles) && super::recently_changed(root, now) {
        return Err("busy: changed within the hour".to_owned());
    }
    if victim.tier == Tier::Orphan && !still_orphan(&surveyed.dir, surveyed.state) {
        return Err("no longer an orphan".to_owned());
    }
    if victim.tier == Tier::Superseded
        && !surveyed
            .dir
            .separation
            .as_ref()
            .is_some_and(|separation| super::superseded::still(&victim.path, separation.since))
    {
        return Err("written since the build directory moved".to_owned());
    }
    // Inspecting a large victim above may be slow. Only the final rename
    // needs the runtime leases of its workspace: a new managed command there
    // takes its shared lease before Cargo starts, so its arrival makes this
    // try-lock skip. Keep scans and Cargo-lock discovery outside this
    // critical section.
    // Measured now, not as the survey found it: on a large store the plan
    // is minutes old, and a run's nested cargo may have written here since.
    let newest = newest(surveyed, victim);
    if !super::lease::available() {
        return Err("busy: the runtime activity namespace does not resolve".to_owned());
    }
    let _runtime = match surveyed.dir.workspace.as_deref() {
        Some(workspace) => super::lease::exclusive_for(workspace)?,
        None => Vec::new(),
    };
    if super::changed_in_flight(newest) {
        return Err(IN_FLIGHT.to_owned());
    }
    // Windows does not rename a directory with a file open inside.
    let held = (!cfg!(windows)).then_some(held);
    let moved = trash::put(&victim.path, &trash).map(drop);
    dispose(&victim.path, moved, &inner, held, &mut |_| {})
}

/// Finishes the eviction of `victim`, whose move into the trash ended with
/// `moved`. `held` are cargo's locks inside it, `locks`, where they were
/// kept through the move. `removing` is told of each file or directory about
/// to be deleted in place.
///
/// A full volume can refuse even a rename into the trash (NTFS needs room for
/// it): the victim is then deleted where it is (#108), under cargo's locks,
/// taken again where the move let them go, so that no cargo builds on what is
/// half deleted. Everything but the lock files goes first, fingerprints
/// before the rest, so that nothing left looks built.
fn dispose(
    victim: &Path,
    moved: std::io::Result<()>,
    locks: &[PathBuf],
    held: Option<Vec<File>>,
    removing: &mut dyn FnMut(&Path),
) -> Result<(), String> {
    let full = match moved {
        Ok(()) => return Ok(()),
        Err(error) if disk_full(&error) => error,
        Err(error) => return Err(format!("cannot move it into the trash: {error}")),
    };
    let held = match held {
        Some(held) => held,
        None => hold(locks)?,
    };
    let failed = |error| format!("cannot delete it on a full volume ({full}): {error}");
    if std::fs::symlink_metadata(victim).map_err(failed)?.is_dir() {
        for fingerprints in fingerprints_in(victim) {
            removing(&fingerprints);
            std::fs::remove_dir_all(&fingerprints).map_err(failed)?;
        }
        remove_but(victim, locks, removing).map_err(failed)?;
    }
    // Windows may not remove a directory while a lock file open in it is
    // still pending deletion: the locks go first there. Elsewhere a locked
    // file is unlinked like any other, and the locks are kept until all is
    // gone.
    let held = (!cfg!(windows)).then_some(held);
    removing(victim);
    let removed = remove(victim);
    drop(held);
    removed.map_err(failed)
}

/// The directories of cargo's fingerprints below `dir`, never through a
/// link: `.fingerprint/`, and `fingerprint/` in the units of the new layout.
fn fingerprints_in(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for child in super::subdirs(&dir) {
            let name = child.file_name();
            if name.is_some_and(|name| name == ".fingerprint" || name == "fingerprint") {
                found.push(child);
            } else {
                pending.push(child);
            }
        }
    }
    found
}

/// Deletes what is below `dir` but the files of `kept` and the directories
/// that hold them.
fn remove_but(
    dir: &Path,
    kept: &[PathBuf],
    removing: &mut dyn FnMut(&Path),
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if kept.contains(&path) {
            continue;
        }
        if kept.iter().any(|kept| kept.starts_with(&path)) {
            remove_but(&path, kept, removing)?;
        } else {
            removing(&path);
            remove(&path)?;
        }
    }
    Ok(())
}

/// When `victim`, in `surveyed`, last changed, measured now: the whole
/// directory as the survey measures it (without heli's own notes and its
/// trash, `ladder::Surveyed`), else the files under the victim.
fn newest(surveyed: &Surveyed, victim: &Victim) -> Option<u64> {
    if victim.path == surveyed.dir.path {
        ladder::measure_root(&surveyed.dir).newest
    } else {
        ladder::measure(&victim.path).newest
    }
}

/// Why a victim that changed since a run in flight started is left alone.
const IN_FLIGHT: &str = "busy: changed since a run in flight started";

/// Whether `error` says the volume is full.
fn disk_full(error: &std::io::Error) -> bool {
    // ERROR_DISK_FULL (112) and ERROR_HANDLE_DISK_FULL (39) on Windows,
    // ENOSPC elsewhere.
    error.kind() == std::io::ErrorKind::StorageFull
        || (cfg!(windows) && matches!(error.raw_os_error(), Some(39 | 112)))
}

/// Deletes the file or directory `path`; a link goes, not what it names.
fn remove(path: &Path) -> std::io::Result<()> {
    let kind = std::fs::symlink_metadata(path)?.file_type();
    // Windows removes a link to a directory (a symlink or a junction) as a
    // directory.
    #[cfg(windows)]
    if std::os::windows::fs::FileTypeExt::is_symlink_dir(&kind) {
        return std::fs::remove_dir(path);
    }
    if kind.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

/// Takes every lock in `locks` that exists, without waiting; the error says
/// which one is held.
pub(super) fn hold(locks: &[PathBuf]) -> Result<Vec<File>, String> {
    let mut held = Vec::new();
    for lock in locks {
        match super::try_lock(lock) {
            Lock::Absent => {}
            Lock::Taken(file) => held.push(file),
            Lock::Held => return Err(format!("busy: {} is held", lock.display())),
        }
    }
    Ok(held)
}

/// Whether `victim`, at or below the directory `root`, exists, is no link,
/// and is reached from `root` through directories of their own.
fn reached_without_links(root: &Path, victim: &Path) -> bool {
    let Ok(below) = victim.strip_prefix(root) else {
        return false;
    };
    if !super::is_real_dir(root) {
        return false;
    }
    let mut path = root.to_path_buf();
    let mut components = below.components().peekable();
    while let Some(component) = components.next() {
        path.push(component);
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            return false;
        };
        let last = components.peek().is_none();
        if !(metadata.is_dir() || (last && metadata.is_file())) {
            return false;
        }
    }
    true
}

/// Whether `dir`, surveyed in `state`, is still the orphan it was: its
/// owner manifest names the same workspace, which is still gone; or, for a
/// home of no known worktree (`super::home`), no run recorded one since.
fn still_orphan(dir: &Dir, state: State) -> bool {
    match super::owner::read(&dir.path) {
        Some(owner) => {
            dir.owner.as_ref() == Some(&owner) && !dir.kind.workspace_exists(&owner.workspace)
        }
        None => dir.kind == Kind::Home && state == State::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::StoreConfig;
    use crate::store::Dir;

    /// On a full volume the victim is deleted where it is with cargo's lock
    /// held, fingerprints first, and the lock file goes last (#147).
    #[test]
    fn a_delete_in_place_keeps_cargos_lock_until_the_rest_is_gone() {
        let root = crate::test_tmp::tempdir();
        let victim = root.path().join("build");
        let profile = victim.join("debug");
        for dir in [".fingerprint/a", "deps", "build/pkg/0f/fingerprint"] {
            std::fs::create_dir_all(profile.join(dir)).unwrap();
        }
        std::fs::write(profile.join("deps/liba.rlib"), "a").unwrap();
        std::fs::write(profile.join(".fingerprint/a/lib"), "a").unwrap();
        let lock = profile.join(".cargo-lock");
        std::fs::write(&lock, "").unwrap();

        let mut removed = Vec::new();
        let full = std::io::Error::from(std::io::ErrorKind::StorageFull);
        dispose(
            &victim,
            Err(full),
            std::slice::from_ref(&lock),
            None,
            &mut |path| {
                // Windows lets the locks go before the victim itself.
                if !(cfg!(windows) && path == victim) {
                    assert!(
                        matches!(crate::store::try_lock(&lock), Lock::Held),
                        "cargo could lock while {} goes",
                        path.display()
                    );
                }
                removed.push(path.file_name().unwrap().to_owned());
            },
        )
        .unwrap();

        assert!(!victim.exists());
        let mut first: Vec<_> = removed[..2].to_vec();
        first.sort();
        assert_eq!(first, [".fingerprint", "fingerprint"]);
        assert_eq!(removed.last().unwrap(), "build");
    }

    /// A link to a directory inside the victim goes as a link: what it names
    /// stays.
    #[test]
    fn a_delete_in_place_removes_a_directory_link_as_a_link() {
        let root = crate::test_tmp::tempdir();
        let victim = root.path().join("build");
        let outside = root.path().join("outside");
        std::fs::create_dir_all(&victim).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep"), "keep").unwrap();
        let link = victim.join("link");
        #[cfg(windows)]
        {
            // A junction needs no privilege.
            let made = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link)
                .arg(&outside)
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        let full = std::io::Error::from(std::io::ErrorKind::StorageFull);
        dispose(&victim, Err(full), &[], None, &mut |_| {}).unwrap();

        assert!(!victim.exists());
        assert!(outside.join("keep").exists());
    }

    /// A cargo that locked the victim after the rename failed keeps it.
    #[test]
    fn a_locked_victim_is_not_deleted_in_place() {
        let root = crate::test_tmp::tempdir();
        let lock = root.path().join(".cargo-lock");
        std::fs::write(&lock, "").unwrap();
        let _cargo = hold(std::slice::from_ref(&lock)).unwrap();
        let full = std::io::Error::from(std::io::ErrorKind::StorageFull);
        let outcome = dispose(
            root.path(),
            Err(full),
            std::slice::from_ref(&lock),
            None,
            &mut |_| panic!("deleted"),
        );
        assert!(outcome.unwrap_err().starts_with("busy"));
    }

    /// Eviction that stops at the floor leaves the volume where the next
    /// build takes it under again, and placement moves it away again.
    #[test]
    fn under_the_floor_eviction_frees_past_it() {
        let policy = Policy::of(&StoreConfig {
            floor_mb: Some(100),
            ..StoreConfig::default()
        });
        let volume = |free_mb: u64| {
            [Volume {
                root: PathBuf::from("d"),
                free: Some(free_mb << 20),
                pending: 0,
            }]
        };
        let under = goals(&policy, 0, 0, &volume(90));
        assert_eq!(under.floors, [(PathBuf::from("d"), 10 << 20)]);
        assert_eq!(under.margin, 15 << 20);
        // It starts only under the floor itself.
        assert!(goals(&policy, 0, 0, &volume(100)).floors.is_empty());
    }

    /// What a pass under a floor of 100 MiB takes of `victims` (tier and
    /// MiB, in order) with 90 MiB free, and what it leaves unmet.
    fn under_the_floor(victims: &[(Tier, u64)]) -> (Vec<u64>, Goals) {
        let policy = Policy::of(&StoreConfig {
            floor_mb: Some(100),
            ..StoreConfig::default()
        });
        let volumes = [Volume {
            root: PathBuf::from("d"),
            free: Some(90 << 20),
            pending: 0,
        }];
        let dirs = [Surveyed {
            dir: Dir {
                kind: Kind::Build,
                path: PathBuf::from("d/build"),
                store: None,
                workspace: None,
                owner: None,
                separation: None,
            },
            state: State::Live,
            measure: ladder::Measure::default(),
            last_use: 0,
            orphaned_since: None,
            volume: Some(PathBuf::from("d")),
        }];
        let candidates = victims
            .iter()
            .enumerate()
            .map(|(index, &(tier, mb))| Victim {
                tier,
                path: PathBuf::from(format!("d/build/{index}")),
                dir: 0,
                bytes: mb << 20,
                age: 0,
                reason: String::new(),
                floor: false,
            })
            .collect();
        let mut left = goals(&policy, 0, 0, &volumes);
        let taken = ladder::plan(candidates, &dirs, &mut left);
        (
            taken.iter().map(|victim| victim.bytes >> 20).collect(),
            left,
        )
    }

    /// The floor is met at the floor: what is short of the margin only is
    /// not left unmet.
    #[test]
    fn a_volume_back_at_its_floor_is_not_left_under_it() {
        let (taken, left) = under_the_floor(&[(Tier::Unit, 12)]);
        assert_eq!(taken, [12]);
        assert!(left.floors.iter().all(|(_, need)| *need == 0), "{left:?}");
    }

    /// The margin is worth old units, not a live workspace's directory.
    #[test]
    fn the_margin_takes_no_live_directory_whole() {
        let (taken, _) =
            under_the_floor(&[(Tier::Unit, 8), (Tier::BuildDir, 5), (Tier::BuildDir, 6)]);
        assert_eq!(taken, [8, 5]);
        // What else there is still builds the margin, once the floor is met.
        let (taken, _) = under_the_floor(&[(Tier::Unit, 11), (Tier::Unit, 3), (Tier::Unit, 7)]);
        assert_eq!(taken, [11, 3, 7]);
        let (taken, _) = under_the_floor(&[(Tier::Unit, 25), (Tier::Unit, 3)]);
        assert_eq!(taken, [25]);
    }
}
