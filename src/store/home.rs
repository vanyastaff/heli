//! Isolated Cargo homes (docs/build-store.md#worktree-cargo-homes) as
//! directories the store accounts for (#120): `<state>/h/<32 hex digits>`,
//! one per worktree, published by `crate::dependency_home` and never
//! rewritten. Each holds its worktree's registry index, `.crate` files,
//! extracted sources and git checkouts, gigabytes and a million files on a
//! host whose agents make and drop worktrees all day. A worktree removed
//! leaves its home behind, and nothing but the store ever removes one.
//!
//! **Whose it is.** A home's identity hashes its worktree's path, among
//! other things, but its marker does not spell the path out, so the client
//! that selects a home for a run records the worktree in the home's owner
//! manifest, `.heli/owner` ([`record_use`], `super::owner`), with the run's
//! time as its last run: the manifest a build directory has, so the home is
//! live or an orphan as one is ([`super::Kind::workspace_exists`]: a
//! worktree exists while its `.git` entry does, or, outside any repository,
//! its `Cargo.toml`). A home no run selected since that was recorded, one an
//! older heli published, has no manifest and is **unknown**: nothing heli
//! knows selects it.
//!
//! **Busy.** Cargo holds `.package-cache-mutate` in its home, shared, for
//! the whole of a build, and `.package-cache` exclusively while it
//! downloads (verified with cargo 1.99), so a home whose locks cannot be
//! taken is busy ([`LOCKS`], [`busy`]), as is one whose worktree a run is in
//! flight in (`super::lease`).
//!
//! **Rungs** (`super::kind`): tier 2 for the home of a removed worktree
//! unclaimed for `orphan_hours`, and for an unknown home idle that long;
//! tier 5 for the home of a live worktree idle for `dir_hours`. A home is
//! evicted whole, into [`trash`] beside it, on its volume; a worktree that
//! runs again gets a new one, and downloads again. A home counts toward the
//! budget like any directory, but for the archives it shares through
//! [`CRATE_CACHE`] ([`shared_archive`]), and `status` and `gc` list it as
//! `home`.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

pub use crate::dependency_home::MARKER;

/// The directory of the homes, in the state directory.
pub const BASE: &str = "h";

/// The shared `.crate` archive cache beside isolated homes (#131):
/// `<state>/h/.crate-cache/<original-home-hash>/<registry>/<crate>.crate`,
/// hard-linked into each new isolated home's `registry/cache/` before
/// publication so worktrees share downloaded archives without sharing locks
/// or extracted sources.
pub const CRATE_CACHE: &str = ".crate-cache";

/// In each original home's directory of [`CRATE_CACHE`], the homes whose
/// every archive is in it, and the state of their registry directories
/// then: those are not walked again until it changes.
pub const HARVESTED: &str = "harvested.json";

/// The lock files cargo holds in its home: `.package-cache-mutate`, shared,
/// for the whole of a build, and `.package-cache`, exclusively, while it
/// downloads (`src/cargo/util/cache_lock.rs`).
pub const LOCKS: [&str; 2] = [".package-cache-mutate", ".package-cache"];

/// The homes' trash, beside them.
pub const TRASH: &str = ".heli-trash";

/// Where the homes are, under `state_dir`.
pub fn base(state_dir: &Path) -> PathBuf {
    state_dir.join(BASE)
}

/// The trash of the homes under `state_dir`.
pub fn trash(state_dir: &Path) -> PathBuf {
    base(state_dir).join(TRASH)
}

/// The homes under `state_dir`, in order: the directories of [`base`]
/// named by 32 hex digits that hold a marker, never through a link.
/// Anything else there (the trash, a publication being staged) is not one.
pub fn find(state_dir: &Path) -> Vec<PathBuf> {
    find_in(&base(state_dir))
}

/// The homes in `base`, in order.
pub(crate) fn find_in(base: &Path) -> Vec<PathBuf> {
    let mut homes: Vec<PathBuf> = super::subdirs(base)
        .into_iter()
        .filter(|dir| {
            super::is_hex(dir, Some(32))
                && std::fs::symlink_metadata(dir.join(MARKER)).is_ok_and(|marker| marker.is_file())
        })
        .collect();
    homes.sort();
    homes
}

/// The shared `.crate` cache directory under `home_base` for homes derived
/// from `original_home`: `<home_base>/.crate-cache/<32 hex digits>`.
pub fn crate_cache(home_base: &Path, original_home: &Path) -> PathBuf {
    let digest = Sha256::digest(original_home.as_os_str().as_encoded_bytes());
    let key: String = digest
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    home_base.join(CRATE_CACHE).join(key)
}

/// Whether `path` is a `.crate` archive in a Cargo home's `registry/cache/`
/// that has other names too: the homes and the shared cache hard-link one
/// file, so deleting this name frees nothing, and it counts in no home's size
/// (#131).
pub(crate) fn shared_archive(path: &Path) -> bool {
    let named = |dir: Option<&Path>, name: &str| {
        dir.and_then(Path::file_name).is_some_and(|dir| dir == name)
    };
    let cache = path.parent().and_then(Path::parent);
    path.extension()
        .is_some_and(|extension| extension == "crate")
        && named(cache, "cache")
        && named(cache.and_then(Path::parent), "registry")
        && hard_link_count(path).is_some_and(|links| links > 1)
}

/// How long a note that a home links an archive stands before a pass writes
/// it again, in seconds.
const NOTED_FOR: u64 = 3600;

/// Writes down that a home links each archive of `<state>/h/.crate-cache/`
/// that one does (`nlink > 1`): the time of the empty `<name>.linked` beside
/// it, which [`prune_crate_cache`] counts its age from. A pass does this
/// before it evicts: a home it retires may be deleted from the trash at any
/// moment after, by the daemon's deleter or another pass's.
pub fn note_linked_archives(state_dir: &Path) {
    cached_archives(state_dir, |path| {
        let note = path.with_extension("linked");
        if hard_link_count(path).is_some_and(|links| links > 1)
            && age(&note, crate::clock::now()).is_none_or(|age| age >= NOTED_FOR)
        {
            // Truncating an empty file may leave its time: write it.
            if let Ok(file) = File::create(&note) {
                let _ = file.set_modified(std::time::SystemTime::now());
            }
        }
    });
}

/// Removes `.crate` files in `<state>/h/.crate-cache/` that no isolated home
/// links anymore (`nlink == 1`), none having linked them for `max_age_secs`
/// ([`note_linked_archives`]; an archive never noted counts from its
/// download), then removes any empty directories left behind. Where it
/// removes one, the [`HARVESTED`] note goes too: a home noted may have its
/// own copy of it, linked to none.
pub fn prune_crate_cache(state_dir: &Path, max_age_secs: u64) {
    let now = crate::clock::now();
    cached_archives(state_dir, |path| {
        if hard_link_count(path) != Some(1) {
            return;
        }
        let note = path.with_extension("linked");
        let unused = [age(path, now), age(&note, now)]
            .into_iter()
            .flatten()
            .min();
        if unused.unwrap_or(0) >= max_age_secs && fs::remove_file(path).is_ok() {
            let _ = fs::remove_file(&note);
            if let Some(cache) = path.parent().and_then(Path::parent) {
                let _ = fs::remove_file(cache.join(HARVESTED));
            }
        }
    });
}

/// How long before `now` the file `path` was written, in seconds.
fn age(path: &Path, now: u64) -> Option<u64> {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .map(|time| now.saturating_sub(crate::clock::unix_seconds(time)))
}

/// Calls `each` with every `.crate` file in `<state>/h/.crate-cache/`, and
/// removes the directories it finds or leaves empty.
fn cached_archives(state_dir: &Path, mut each: impl FnMut(&Path)) {
    let root = base(state_dir).join(CRATE_CACHE);
    let Ok(homes) = fs::read_dir(&root) else {
        return;
    };
    for home_entry in homes.filter_map(Result::ok) {
        if !home_entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(registries) = fs::read_dir(home_entry.path()) else {
            continue;
        };
        for registry in registries.filter_map(Result::ok) {
            if !registry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let Ok(files) = fs::read_dir(registry.path()) else {
                continue;
            };
            for file in files.filter_map(Result::ok) {
                if !file.file_type().is_ok_and(|kind| kind.is_file()) {
                    continue;
                }
                let path = file.path();
                if path.extension().and_then(|ext| ext.to_str()) == Some("crate") {
                    each(&path);
                }
            }
            let _ = fs::remove_dir(registry.path());
        }
        let _ = fs::remove_dir(home_entry.path());
    }
}

#[cfg(unix)]
fn hard_link_count(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).ok().map(|meta| meta.nlink())
}

#[cfg(windows)]
fn hard_link_count(path: &Path) -> Option<u64> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    // No access to the data: the count is in the file's attributes, and a
    // virus scanner looks into a file that is opened to be read.
    let file = fs::File::options().access_mode(0).open(path).ok()?;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    (ok != 0).then_some(u64::from(info.nNumberOfLinks))
}

/// The paths of cargo's [`LOCKS`] in `home`, whether they exist.
pub fn locks(home: &Path) -> Vec<PathBuf> {
    LOCKS.iter().map(|name| home.join(name)).collect()
}

/// Whether a cargo holds one of the [`LOCKS`] in `home`: it cannot be
/// taken. heli only tries them, and lets go at once.
pub fn busy(home: &Path) -> bool {
    locks(home)
        .iter()
        .any(|lock| matches!(super::try_lock(lock), super::Lock::Held))
}

/// Records that a run in `worktree` that started `at` selected `home`: the
/// owner manifest is created, or its worktree and last run updated. A home
/// belongs to a worktree, not to a repository, so the manifest names none.
pub fn record_use(home: &Path, worktree: &Path, at: u64) -> io::Result<()> {
    super::owner::record_run(home, worktree, None, at)
}

/// Whether the worktree `worktree` still exists: its `.git` entry (a
/// directory in a main checkout, a file in a linked one), since a removed
/// worktree can leave files behind; outside any repository, where the
/// worktree is the directory the run started in, its `Cargo.toml`.
pub fn worktree_exists(worktree: &Path) -> bool {
    worktree.join(".git").exists() || worktree.join("Cargo.toml").is_file()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn homes_are_found_by_name_and_marker() {
        let dir = tempfile::tempdir().expect("dir");
        let home = "0123456789abcdef0123456789abcdef";
        let marked = ["fedcba9876543210fedcba9876543210", home];
        let unmarked = "00000000000000000000000000000000";
        let names = marked
            .iter()
            .chain([&unmarked, &".stage-1-2-3", &TRASH, &"0123456789abcdef"]);
        for name in names {
            std::fs::create_dir_all(dir.path().join(name)).expect("dir");
        }
        for name in marked.iter().chain([&".stage-1-2-3", &"0123456789abcdef"]) {
            std::fs::write(dir.path().join(name).join(MARKER), "{}").expect("marker");
        }
        std::fs::write(dir.path().join(unmarked).join("config.toml"), "").expect("file");
        let found: Vec<String> = find_in(dir.path())
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(found, [home, marked[0]]);
        assert_eq!(trash(dir.path()), dir.path().join(BASE).join(TRASH));
        assert_eq!(
            locks(Path::new("home")),
            [
                Path::new("home").join(".package-cache-mutate"),
                Path::new("home").join(".package-cache")
            ]
        );
    }

    /// The age that prunes an archive counts from when a home last linked it,
    /// not from its download.
    #[test]
    fn an_old_archive_outlives_the_home_that_last_linked_it() {
        let dir = tempfile::tempdir().expect("dir");
        let registry = base(dir.path()).join(CRATE_CACHE).join("key").join("index");
        std::fs::create_dir_all(&registry).expect("cache");
        let cached = registry.join("serde-1.0.0.crate");
        std::fs::write(&cached, "archive").expect("archive");
        std::fs::File::options()
            .write(true)
            .open(&cached)
            .expect("open")
            .set_modified(std::time::UNIX_EPOCH)
            .expect("downloaded long ago");
        let linked = dir.path().join("in-a-home.crate");
        std::fs::hard_link(&cached, &linked).expect("link");
        // A pass notes it, retires the home, and the trash is emptied before
        // the pass prunes.
        note_linked_archives(dir.path());
        std::fs::remove_file(&linked).expect("home retired");
        prune_crate_cache(dir.path(), 3600);
        assert!(cached.is_file(), "a home linked it a moment ago");
        prune_crate_cache(dir.path(), 0);
        assert!(!registry.exists(), "unlinked past its age, it goes whole");
    }

    #[test]
    fn a_worktree_exists_by_its_git_entry_or_manifest() {
        let dir = tempfile::tempdir().expect("dir");
        let linked = dir.path().join("linked");
        std::fs::create_dir_all(&linked).expect("dir");
        assert!(
            !worktree_exists(&linked),
            "files left behind are no worktree"
        );
        std::fs::write(linked.join(".git"), "gitdir: elsewhere").expect("git file");
        assert!(worktree_exists(&linked));
        let bare = dir.path().join("bare");
        std::fs::create_dir_all(&bare).expect("dir");
        std::fs::write(bare.join("Cargo.toml"), "").expect("manifest");
        assert!(
            worktree_exists(&bare),
            "outside a repository, the directory run in"
        );
        assert!(!worktree_exists(&dir.path().join("gone")));
    }
}
