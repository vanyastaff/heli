//! What sharing did (docs/build-store.md#shared-crates), where people and
//! agents look: the line before a run's footer ([`Tally`]), and the hit
//! ratio of `status` and `doctor` ([`Recent`]).
//!
//! A run's counts come from a file of its own that each wrapper and
//! build-script stand-in process appends one line to, and the daemon reads
//! when the run ends: no lock shared by every compilation. `status` reads
//! the store's log (`.crates/log`), which has the times.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::StoreConfig;
use crate::store::registry::Registry;

/// The file a run's wrapper and stand-in processes append their decisions
/// to. The daemon sets it for a run that shares crates.
pub const TALLY_VAR: &str = "HELI_SHARED_TALLY";

/// How far back `status` and `doctor` look.
pub const WINDOW_S: u64 = 3600;

/// How much of a log's end is read first.
const TAIL: u64 = 64 << 10;

/// What was done with one compilation or build-script run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision<'a> {
    /// A crate was linked from an entry.
    Linked,
    /// A crate was compiled, to be shared.
    Compiled,
    /// A crate is not one that can be shared, and why.
    Refused(&'a str),
    /// A build script's kept run was replayed.
    Replayed,
    /// A build script ran.
    Ran,
}

/// Records `decision` in the run's tally, when it keeps one. A line that
/// cannot be written is lost.
pub fn record(decision: Decision<'_>) {
    if let Some(file) = std::env::var_os(TALLY_VAR).filter(|file| !file.is_empty()) {
        append(Path::new(&file), decision);
    }
}

fn append(file: &Path, decision: Decision<'_>) {
    let line = match decision {
        Decision::Linked => "linked\n".to_owned(),
        Decision::Compiled => "compiled\n".to_owned(),
        Decision::Refused(why) => format!("refused {why}\n"),
        Decision::Replayed => "replayed\n".to_owned(),
        Decision::Ran => "ran\n".to_owned(),
    };
    // One write of a line, appended: lines of concurrent processes do not
    // mix.
    let _ = File::options()
        .create(true)
        .append(true)
        .open(file)
        .and_then(|mut file| file.write_all(line.as_bytes()));
}

/// The counts of one run.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Tally {
    linked: u64,
    compiled: u64,
    refused: BTreeMap<String, u64>,
    replayed: u64,
    ran: u64,
}

impl Tally {
    /// Reads the tally in `file` and removes it; empty without one.
    pub fn take(file: &Path) -> Self {
        let tally = Self::parse(&fs::read_to_string(file).unwrap_or_default());
        let _ = fs::remove_file(file);
        tally
    }

    fn parse(text: &str) -> Self {
        let mut tally = Self::default();
        for line in text.lines() {
            match line.split_once(' ').unwrap_or((line, "")) {
                ("linked", _) => tally.linked += 1,
                ("compiled", _) => tally.compiled += 1,
                ("refused", why) => *tally.refused.entry(why.to_owned()).or_default() += 1,
                ("replayed", _) => tally.replayed += 1,
                ("ran", _) => tally.ran += 1,
                _ => {}
            }
        }
        tally
    }

    /// The run's line, when the wrapper or the stand-in did anything:
    /// `shared crates: 790 linked, 12 compiled, 21 not shareable (…)`.
    pub fn summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        let refused: u64 = self.refused.values().sum();
        if self.linked + self.compiled + refused > 0 {
            let mut crates = format!(
                "shared crates: {} linked, {} compiled, {refused} not shareable",
                self.linked, self.compiled
            );
            if refused > 0 {
                let why: Vec<String> = most_first(&self.refused)
                    .map(|(why, count)| format!("{why} {count}"))
                    .collect();
                crates.push_str(&format!(" ({})", why.join(", ")));
            }
            parts.push(crates);
        }
        if self.replayed + self.ran > 0 {
            parts.push(format!(
                "shared build scripts: {} replayed, {} run",
                self.replayed, self.ran
            ));
        }
        (!parts.is_empty()).then(|| parts.join("; "))
    }
}

/// The reasons of `counts`, the most frequent first, by name among equals.
fn most_first(counts: &BTreeMap<String, u64>) -> impl Iterator<Item = (&str, u64)> {
    let mut sorted: Vec<(&str, u64)> = counts
        .iter()
        .map(|(why, count)| (why.as_str(), *count))
        .collect();
    sorted.sort_by_key(|&(_, count)| std::cmp::Reverse(count));
    sorted.into_iter()
}

/// The stores `status` and `doctor` look at: those heli manages
/// ([`crate::store::stores`]) and the one of `cwd`, each once.
pub fn stores(config: &StoreConfig, registry: &Registry, cwd: &Path) -> Vec<PathBuf> {
    let mut stores = crate::store::stores(config, registry);
    if let Ok(serving) = crate::store::serving(config, cwd)
        && !stores
            .iter()
            .any(|known| crate::store::same_path(known, &serving))
    {
        stores.push(serving);
    }
    stores
}

/// The repository with the most worktrees building in `stores`, and how
/// many, when one has several: its worktrees compile the same dependencies.
/// A removed worktree is not counted.
pub fn many_worktrees(stores: &[PathBuf]) -> Option<(PathBuf, usize)> {
    let mut repositories: BTreeMap<PathBuf, BTreeSet<PathBuf>> = BTreeMap::new();
    for owner in stores
        .iter()
        .flat_map(|store| crate::store::build_dirs(store))
        .filter_map(|build| crate::store::owner::read(&build))
    {
        if let Some(repository) = owner.repository
            && owner.workspace.join("Cargo.toml").is_file()
        {
            repositories
                .entry(repository)
                .or_default()
                .insert(crate::worktree::of(&owner.workspace));
        }
    }
    repositories
        .into_iter()
        .map(|(repository, worktrees)| (repository, worktrees.len()))
        .filter(|&(_, worktrees)| worktrees > 1)
        .max_by_key(|&(_, worktrees)| worktrees)
}

/// A reason, and how often it was given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopReason {
    pub reason: String,
    pub count: u64,
}

/// What the stores' logs say of shared crates over the last [`WINDOW_S`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recent {
    /// Whether `[store] shared_crates` is on.
    pub enabled: bool,
    /// How far back the counts go, in seconds.
    pub window_s: u64,
    /// Crates linked from an entry.
    pub hits: u64,
    /// Crates that could be shared and were compiled.
    pub misses: u64,
    /// The most frequent reason of the `misses`. Why a crate is not one
    /// that can be shared is not among them.
    pub top_reason: Option<TopReason>,
    /// Shared build scripts ([`crate::scripts`]).
    #[serde(default)]
    pub scripts: Scripts,
}

/// What the stores' logs say of shared build-script runs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scripts {
    /// Runs replayed from an entry.
    pub replayed: u64,
    /// Runs that could be shared and ran.
    pub run: u64,
    /// Runs that ran and were not kept for others (a watched directory, an
    /// input that cannot be digested, a full disk).
    pub not_kept: u64,
    /// Runs that are not ones heli shares, and workspace runs of a worktree
    /// being edited, which are not shared until committed.
    pub not_shared: u64,
    /// The most frequent reason a run was not kept or not shared.
    pub top_reason: Option<TopReason>,
}

impl Recent {
    /// The last [`WINDOW_S`] before `now` in the logs of `stores`, and
    /// whether `config` shares crates.
    pub fn gather(config: &StoreConfig, stores: &[PathBuf], now: u64) -> Self {
        let since = now.saturating_sub(WINDOW_S);
        let mut texts = Vec::new();
        for store in stores {
            let log = store.join(crate::crates::DIR).join(crate::crates::LOG);
            let newest = tail(&log, since);
            // `log.1` ends where `log` begins: nothing of it is in the
            // window when `log` reaches back beyond it.
            let beyond = newest.as_ref().is_some_and(|&(_, beyond)| beyond);
            texts.extend(newest.map(|(text, _)| text));
            if !beyond {
                texts.extend(tail(&log.with_extension("1"), since).map(|(text, _)| text));
            }
        }
        Self {
            enabled: config.shared_crates,
            ..Self::of_lines(texts.iter().flat_map(|text| text.lines()), now)
        }
    }

    /// Counts the lines `<unix seconds> <what> <crate> [why]` of the window.
    fn of_lines<'a>(lines: impl Iterator<Item = &'a str>, now: u64) -> Self {
        let mut recent = Self {
            window_s: WINDOW_S,
            ..Self::default()
        };
        let mut reasons = BTreeMap::new();
        let mut script_reasons = BTreeMap::new();
        for line in lines {
            if written_at(line).is_none_or(|at| at.saturating_add(WINDOW_S) < now) {
                continue;
            }
            let mut fields = line.splitn(4, ' ').skip(1);
            let what = fields.next().unwrap_or_default();
            let why = fields.nth(1).unwrap_or_default();
            match what {
                "hit" => recent.hits += 1,
                "miss" => {
                    recent.misses += 1;
                    if !why.is_empty() {
                        *reasons.entry(why.to_owned()).or_insert(0) += 1;
                    }
                }
                "script-hit" => recent.scripts.replayed += 1,
                "script-miss" => recent.scripts.run += 1,
                "script-unkept" | "script-unshared" => {
                    // A workspace run of a worktree being edited is not one
                    // to share yet: expected, so not counted as not kept.
                    let expected = crate::crates::UNPUBLISHABLE.contains(&why);
                    if what == "script-unkept" && !expected {
                        recent.scripts.not_kept += 1;
                    } else {
                        recent.scripts.not_shared += 1;
                    }
                    if !why.is_empty() && !expected {
                        *script_reasons.entry(why.to_owned()).or_insert(0) += 1;
                    }
                }
                _ => {}
            }
        }
        let top = |reasons: &BTreeMap<String, u64>| {
            most_first(reasons).next().map(|(why, count)| TopReason {
                reason: why.to_owned(),
                count,
            })
        };
        recent.top_reason = top(&reasons);
        recent.scripts.top_reason = top(&script_reasons);
        recent
    }

    /// How many compilations could be shared.
    pub fn decisions(&self) -> u64 {
        self.hits + self.misses
    }

    /// The percentage of them that was linked; `None` without any.
    pub fn percent(&self) -> Option<u64> {
        (self.hits * 100).checked_div(self.decisions())
    }

    /// `status`'s line.
    pub fn text(&self) -> String {
        if !self.enabled {
            return "sharing off\n".to_owned();
        }
        let crates = match self.percent() {
            Some(percent) => format!(
                "sharing on, {percent} % of {} shared crates linked over the last hour",
                self.decisions()
            ),
            None => "sharing on, no shared crates built over the last hour".to_owned(),
        };
        let scripts = &self.scripts;
        if scripts.replayed + scripts.run + scripts.not_kept + scripts.not_shared == 0 {
            return crates + "\n";
        }
        let reason = scripts
            .top_reason
            .as_ref()
            .map(|top| format!(" (most: {})", top.reason))
            .unwrap_or_default();
        format!(
            "{crates}; build scripts: {} replayed, {} run, {} not kept, {} not shareable{reason}\n",
            scripts.replayed, scripts.run, scripts.not_kept, scripts.not_shared
        )
    }
}

/// When the line of a log was written.
fn written_at(line: &str) -> Option<u64> {
    line.split(' ').next()?.parse().ok()
}

/// The end of `log`, from a line written before `since` or else from its
/// start, and whether there is such a line: a log is appended to, so what is
/// before it is older still.
fn tail(log: &Path, since: u64) -> Option<(String, bool)> {
    let mut file = File::open(log).ok()?;
    let length = file.metadata().ok()?.len();
    let mut span = TAIL;
    loop {
        let start = length.saturating_sub(span);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut bytes = Vec::new();
        (&mut file)
            .take(length - start)
            .read_to_end(&mut bytes)
            .ok()?;
        if start > 0 {
            // The first line is cut.
            let cut = bytes.iter().position(|&byte| byte == b'\n');
            bytes.drain(..cut.map_or(bytes.len(), |at| at + 1));
        }
        let text = String::from_utf8(bytes)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
        let beyond = text
            .lines()
            .next()
            .and_then(written_at)
            .is_some_and(|at| at < since);
        if beyond || start == 0 {
            return Some((text, beyond));
        }
        span = span.saturating_mul(4);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn top(reason: &str, count: u64) -> TopReason {
        TopReason {
            reason: reason.to_owned(),
            count,
        }
    }

    /// Only the end of a log is read, back to the window's start, and
    /// `log.1` only when the window reaches into it.
    #[test]
    fn a_log_is_read_back_to_the_start_of_the_window() {
        let dir = crate::test_tmp::tempdir();
        let store = dir.path().join("store");
        let log = store.join(crate::crates::DIR).join(crate::crates::LOG);
        fs::create_dir_all(log.parent().expect("a parent")).expect("a directory");
        let lines = |at: u64, count: usize| format!("{at} hit a \n").repeat(count);
        let now = 100_000;
        let hits =
            || Recent::gather(&StoreConfig::default(), std::slice::from_ref(&store), now).hits;
        fs::write(log.with_extension("1"), lines(now - 2, 3)).expect("log.1");
        // More of the window than is read at first.
        fs::write(&log, lines(now - 1, 20_000)).expect("log");
        assert_eq!(hits(), 20_003);
        // `log` begins before the window: `log.1` is older still.
        fs::write(&log, lines(1, 20_000) + &lines(now, 2)).expect("log");
        assert_eq!(hits(), 2);
        fs::remove_file(&log).expect("remove");
        assert_eq!(hits(), 3);
    }

    #[test]
    fn a_runs_tally_is_summed_and_removed() {
        let dir = crate::test_tmp::tempdir();
        let file = dir.path().join("r1.tally");
        assert_eq!(Tally::take(&file).summary(), None);
        for decision in [
            Decision::Linked,
            Decision::Refused("local crate"),
            Decision::Compiled,
            Decision::Linked,
            Decision::Refused("incremental"),
            Decision::Refused("incremental"),
        ] {
            append(&file, decision);
        }
        assert_eq!(
            Tally::take(&file).summary().as_deref(),
            Some(
                "shared crates: 2 linked, 1 compiled, 3 not shareable (incremental 2, local crate 1)"
            )
        );
        assert!(!file.exists());

        append(&file, Decision::Ran);
        append(&file, Decision::Replayed);
        assert_eq!(
            Tally::take(&file).summary().as_deref(),
            Some("shared build scripts: 1 replayed, 1 run")
        );
    }

    #[test]
    fn only_the_windows_decisions_are_counted() {
        let log = "\
100 hit old
5000 hit a
5000 miss b no entry
5001 miss c no entry
5002 pass d local crate
5003 copy e cannot be hard-linked
5004 script-miss f no kept run
garbage
";
        let recent = Recent::of_lines(log.lines(), 5004);
        assert_eq!((recent.hits, recent.misses), (1, 2));
        assert_eq!(recent.top_reason, Some(top("no entry", 2)));
        assert_eq!(recent.percent(), Some(33));
        assert_eq!(Recent::of_lines("".lines(), 5004).percent(), None);
    }

    /// Each compilation of a workspace's crate is a `pass`: those are not
    /// why crates that could be shared were not linked.
    #[test]
    fn only_a_misses_reason_is_a_top_reason() {
        let log = "\
5000 miss a no entry
5000 unpublished a disk full
5000 pass b local crate
5000 pass c local crate
5000 pass d local crate
5000 unshared e its key cannot be told
5000 unshared f its key cannot be told
";
        let recent = Recent::of_lines(log.lines(), 5004);
        assert_eq!(recent.top_reason, Some(top("no entry", 1)));
    }

    /// Shared build scripts are counted apart from crates, and why a run
    /// was not kept or not shared is told, not only in the store's log.
    #[test]
    fn build_scripts_are_counted_with_why_they_were_not_kept() {
        let log = "\
5000 script-hit a 
5000 script-miss b no entry
5000 script-miss c no entry
5000 script-unkept d it watches a directory
5000 script-unkept e it watches a directory
5000 script-unshared f no Cargo.lock
5000 script-unkept h the worktree had uncommitted changes when the run was keyed
5000 hit g 
";
        let recent = Recent::of_lines(log.lines(), 5004);
        assert_eq!((recent.hits, recent.misses), (1, 0), "crates apart");
        assert_eq!(
            recent.scripts,
            Scripts {
                replayed: 1,
                run: 2,
                not_kept: 2,
                not_shared: 2,
                top_reason: Some(top("it watches a directory", 2)),
            }
        );
        assert!(
            Recent {
                enabled: true,
                ..recent
            }
            .text()
            .contains("build scripts: 1 replayed, 2 run, 2 not kept, 2 not shareable (most: it watches a directory)"),
        );
    }

    #[test]
    fn a_repository_with_several_worktrees_in_the_stores_is_found() {
        let dir = crate::test_tmp::tempdir();
        let store = dir.path().join("store");
        let repository = dir.path().join("repo/.git");
        let build = |hash: &str, worktree: &str| {
            let workspace = dir.path().join(worktree);
            fs::create_dir_all(workspace.join(".git")).expect("a worktree");
            fs::write(workspace.join("Cargo.toml"), "").expect("a manifest");
            let build = store.join("aa").join(hash);
            crate::store::owner::record_run(&build, &workspace, Some(&repository), 1)
                .expect("an owner");
        };
        let stores = [store.clone()];
        build("01", "one");
        assert_eq!(many_worktrees(&stores), None);
        build("02", "two");
        assert_eq!(many_worktrees(&stores), Some((repository.clone(), 2)));
        // A removed worktree is not one.
        fs::remove_dir_all(dir.path().join("two")).expect("remove");
        assert_eq!(many_worktrees(&stores), None);
    }

    #[test]
    fn status_says_whether_sharing_is_on() {
        let mut recent = Recent::default();
        assert_eq!(recent.text(), "sharing off\n");
        recent.enabled = true;
        assert_eq!(
            recent.text(),
            "sharing on, no shared crates built over the last hour\n"
        );
    }
}
