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
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::StoreConfig;

/// The file a run's wrapper and stand-in processes append their decisions
/// to. The daemon sets it for a run that shares crates.
pub const TALLY_VAR: &str = "HELI_SHARED_TALLY";

/// How far back `status` and `doctor` look.
pub const WINDOW_S: u64 = 3600;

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

/// The stores whose logs to read: the configured ones, the one of `cwd`,
/// and `more`, each once.
pub fn stores(
    config: &StoreConfig,
    cwd: &Path,
    more: impl IntoIterator<Item = PathBuf>,
) -> Vec<PathBuf> {
    let mut stores: Vec<PathBuf> = Vec::new();
    for store in config
        .paths
        .iter()
        .cloned()
        .chain(crate::store::serving(config, cwd).ok())
        .chain(more)
    {
        if !stores
            .iter()
            .any(|known| crate::store::same_path(known, &store))
        {
            stores.push(store);
        }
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

/// What the stores' logs say of shared crates over the last [`WINDOW_S`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recent {
    /// Whether `[store] shared_crates` is on.
    pub enabled: bool,
    pub window_s: u64,
    /// Crates linked from an entry.
    pub hits: u64,
    /// Crates that could be shared and were compiled.
    pub misses: u64,
    /// The most frequent reason a crate was compiled or not shared, and how
    /// often.
    pub top_reason: Option<(String, u64)>,
}

impl Recent {
    /// The last [`WINDOW_S`] before `now` in the logs of `stores`, and
    /// whether `config` shares crates.
    pub fn gather(config: &StoreConfig, stores: &[PathBuf], now: u64) -> Self {
        let logs = stores.iter().flat_map(|store| {
            let log = store.join(crate::crates::DIR).join(crate::crates::LOG);
            [log.with_extension("1"), log]
        });
        let texts: Vec<String> = logs
            .filter_map(|log| fs::read(log).ok())
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .collect();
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
        for line in lines {
            let mut fields = line.splitn(4, ' ');
            let at = fields.next().and_then(|at| at.parse::<u64>().ok());
            if at.is_none_or(|at| at.saturating_add(WINDOW_S) < now) {
                continue;
            }
            let what = fields.next().unwrap_or_default();
            let why = fields.nth(1).unwrap_or_default();
            match what {
                "hit" => recent.hits += 1,
                "miss" => recent.misses += 1,
                "pass" | "unshared" | "unpublished" => {}
                _ => continue,
            }
            if what != "hit" && !why.is_empty() {
                *reasons.entry(why.to_owned()).or_insert(0) += 1;
            }
        }
        recent.top_reason = most_first(&reasons)
            .next()
            .map(|(why, count)| (why.to_owned(), count));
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
        match self.percent() {
            Some(percent) => format!(
                "sharing on, {percent} % of {} shared crates linked over the last hour\n",
                self.decisions()
            ),
            None => "sharing on, no shared crates built over the last hour\n".to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(recent.top_reason, Some(("no entry".to_owned(), 2)));
        assert_eq!(recent.percent(), Some(33));
        assert_eq!(Recent::of_lines("".lines(), 5004).percent(), None);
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
