//! Shared crates (docs/build-store.md#shared-crates, #139): each registry
//! dependency compiled once per host, and kept once, however many worktrees
//! build it.
//!
//! cargo compiles a registry crate with the same arguments in every
//! worktree of a repository: its sources are immutable (cargo verified
//! their checksum), and its `-C metadata` hash does not depend on the
//! workspace's path. Only the build directory in the paths differs. The
//! same holds for vendored and git dependencies: cargo caps the lints of
//! every package that is not a local one (`--cap-lints allow`), and that
//! is how heli tells them. heli sets itself as the `RUSTC_WRAPPER` of the
//! runs it manages (`[store] shared_crates = true`), and for such a
//! compilation:
//!
//! - **the key** is a digest of `rustc -vV`, the arguments with the build
//!   directory's path replaced by a placeholder, the content of each crate
//!   it is compiled against (`--extern`), the package's own `CARGO_*`
//!   variables and `OUT_DIR`, what its build script generated in `OUT_DIR`,
//!   the static libraries it bundles (`-l static=`), and the variables the build script set for the compiler;
//! - **an entry** in `<store>/.crates/`, on the build directory's volume,
//!   never changed once published: a key has one for each set of values and
//!   files its compilations read, listed in `.crates/.variants/<key>`. It holds the files rustc wrote (`.rlib`, `.rmeta`, a proc-macro's
//!   library, a build script's program), its dep-info and its messages,
//!   with the build directory replaced by the placeholder, and what else the
//!   compilation read: the variables in its dep-info (`# env-dep:`) and the
//!   files outside the package's own directory, each with its digest;
//! - **a hit** (an entry of the key whose variables and files are as recorded) links
//!   the files into `--out-dir` with hard links, writes the dep-info and
//!   replays the messages with this build directory in them, and compiles
//!   nothing: one physical copy on the volume for every build directory.
//!   What a check wrote, and files older than what they depend on in this
//!   build directory, are copied instead;
//! - **a miss** compiles into a private staging directory, links each file
//!   into `--out-dir` as rustc announces it (cargo starts the dependents on
//!   the `.rmeta`), and publishes the staging directory as the entry by a
//!   rename. A lock per key makes a second compilation of the same crate
//!   wait for the first, and hit.
//!
//! Anything else is compiled as it would be without heli: workspace
//! members, path and git dependencies, incremental compilations, builds
//! outside a store heli manages, and every rustc call without a crate.
//! An existing file at a destination is removed before anything is
//! written there, so that no compilation ever writes through a link into an
//! entry. Any failure of the cache itself compiles as without it.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};

use crate::exhaustion::{RAN_OUT, Signs};
use serde::{Deserialize, Serialize};

use crate::sharing::{self, Decision};

/// Set, to `1`, in the environment of a run whose `RUSTC_WRAPPER` is heli:
/// the process cargo starts as the wrapper is this module's.
pub const VAR: &str = "HELI_SHARED_CRATES";

/// Maximum concurrent heavy linker invocations (`[pool] link_slots`).
pub const LINK_SLOTS_VAR: &str = "HELI_LINK_SLOTS";

/// Directory holding the per-slot lock files for [`LINK_SLOTS_VAR`].
pub const LINK_DIR_VAR: &str = "HELI_LINK_DIR";

/// The directory of the entries, in a store.
pub const DIR: &str = ".crates";

/// Set, to `1`, in the environment of a run that shares its workspace's
/// own crates (`[store] shared_members`).
pub const MEMBERS_VAR: &str = "HELI_SHARED_MEMBERS";

/// The workspace such a run builds: where cargo runs the compiler for its
/// members. The daemon sets it for the run's process.
pub const ROOT_VAR: &str = "HELI_SHARED_ROOT";

/// The state of the sources such a run builds: the same in two worktrees
/// whose files are the same (`daemon::key::Snapshot`). The daemon sets it.
pub const TREE_VAR: &str = "HELI_SHARED_TREE";

/// The [`Stamp`] of the sources such a run builds, where they are all
/// committed: its digest, and the directories it covers. The daemon sets
/// them.
pub const STAMP_VAR: &str = "HELI_SHARED_STAMP";
pub const STAMPED_VAR: &str = "HELI_SHARED_STAMPED";

/// The file, in [`DIR`], with a line for what the wrapper did with each
/// compilation it shares: `<unix seconds> <what> <crate> [why]`.
pub(crate) const LOG: &str = "log";

/// The size at which [`LOG`] is set aside as `log.1`, and begun again.
const LOG_LIMIT: u64 = 4 << 20;

/// The directory, in [`DIR`], where an entry is made before it is
/// published.
const STAGING: &str = ".staging";

/// What the name of a broken entry moved into [`STAGING`] starts with.
const DISCARDED: &str = "stale-";

/// What the placeholders for the workspace's directory, in what an entry of
/// one of its own crates records, have in common.
const WORKSPACE: &str = "\u{1}heli-workspace";

/// What a run that shares its workspace's own crates tells the compiler's
/// wrapper.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Members {
    /// The workspace's directory, as cargo spells it.
    pub root: OsString,
    /// The state of its sources.
    pub tree: String,
    /// What tells whether they are still in that state, and so whether
    /// what this run compiles may be published under it. `None`: they held
    /// uncommitted changes, and the run takes entries and makes none. A
    /// worktree being edited has sources of its own, which no other
    /// worktree comes to hold: each edit would leave an entry nothing
    /// takes.
    pub stamp: Option<Stamp>,
}

/// The files of the sources a run builds, as they were when it was keyed:
/// their paths, sizes and times, which are told again without reading them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stamp {
    /// The directories it covers, as `PATH` lists them.
    pub roots: OsString,
    pub digest: String,
}

/// Runs git with these arguments in a directory, and returns its stdout.
pub(crate) type Git<'a> = dyn Fn(&Path, &[&str]) -> Result<Vec<u8>, String> + 'a;

impl Stamp {
    /// The stamp of the worktrees `roots`; `None` where one holds a change
    /// that is not committed (`Cargo.lock` aside: cargo writes it), or
    /// cannot be told.
    pub(crate) fn of_committed(roots: &[PathBuf], git: &Git<'_>) -> Option<Self> {
        for root in roots {
            let changes = git(
                root,
                &[
                    "status",
                    "--porcelain",
                    "-z",
                    "--untracked-files=normal",
                    "--",
                    ".",
                    ":(exclude,glob)**/Cargo.lock",
                ],
            );
            if !changes.ok()?.is_empty() {
                return None;
            }
        }
        Some(Self {
            roots: std::env::join_paths(roots).ok()?,
            digest: stamp(roots, git)?,
        })
    }

    /// Whether the sources are as they were.
    fn holds(&self) -> bool {
        let roots: Vec<PathBuf> = std::env::split_paths(&self.roots).collect();
        let git = |root: &Path, args: &[&str]| {
            let output = Command::new("git")
                .args(args)
                .current_dir(root)
                .env("GIT_OPTIONAL_LOCKS", "0")
                .output()
                .map_err(|error| error.to_string())?;
            match output.status.success() {
                true => Ok(output.stdout),
                false => Err("git failed".to_owned()),
            }
        };
        stamp(&roots, &git).is_some_and(|now| now == self.digest)
    }
}

/// The digest of the path, size and time of every file of `roots` that git
/// does not ignore, submodules included; `Cargo.lock` aside, which cargo
/// writes while it builds, and whose choices are in each crate's key.
fn stamp(roots: &[PathBuf], git: &Git<'_>) -> Option<String> {
    let mut hasher = blake3::Hasher::new();
    let mut field = |value: &[u8]| {
        hasher.update(&(value.len() as u64).to_le_bytes());
        hasher.update(value);
    };
    let mut pending = roots.to_vec();
    while let Some(root) = pending.pop() {
        let listed = git(
            &root,
            &[
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ],
        )
        .ok()?;
        for path in listed
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
        {
            let file = root.join(crate::daemon::key::git_path(path).ok()?);
            if file.file_name() == Some(OsStr::new("Cargo.lock")) {
                continue;
            }
            field(path);
            match fs::symlink_metadata(&file) {
                Ok(meta) if meta.is_dir() => {
                    if file.join(".git").exists() {
                        pending.push(file);
                    }
                }
                Ok(meta) => {
                    let written = meta
                        .modified()
                        .ok()?
                        .duration_since(std::time::UNIX_EPOCH)
                        .ok()?;
                    field(&meta.len().to_le_bytes());
                    field(&written.as_nanos().to_le_bytes());
                }
                Err(_) => field(b"gone"),
            }
        }
    }
    Some(hasher.finalize().to_hex().to_string())
}

impl Members {
    /// Whether `request` asks to share its workspace's own crates.
    pub(crate) fn asked(request: &crate::protocol::RunRequest) -> bool {
        request.env.iter().any(|(name, value)| {
            crate::environment::same_name(&name.0, MEMBERS_VAR) && value.0 == "1"
        })
    }

    /// What the run of `request` tells the wrapper, its sources as
    /// `snapshot` has them: something only where the request asks for it
    /// and its workspace is found.
    pub fn of(
        request: &crate::protocol::RunRequest,
        snapshot: &crate::daemon::key::Snapshot,
    ) -> Option<Self> {
        if !Self::asked(request) {
            return None;
        }
        let workspace = crate::store::probe::Probe::request(request)
            .members()
            .ok()?;
        Some(Self {
            root: workspace.root.into_os_string(),
            tree: String::from_utf8(snapshot.identity().to_vec()).ok()?,
            stamp: snapshot.stamp().cloned(),
        })
    }

    /// The stamp this process was told.
    fn told_stamp() -> Option<Stamp> {
        Some(Stamp {
            roots: std::env::var_os(STAMPED_VAR)?,
            digest: std::env::var(STAMP_VAR).ok()?,
        })
    }

    /// Why what this run compiles of the workspace is not to be published
    /// under the state of its sources; `None` when it is. One of
    /// [`UNPUBLISHABLE`], which are what editing a worktree does, not
    /// something to fix.
    pub(crate) fn unpublishable(&self) -> Option<&'static str> {
        match &self.stamp {
            None => Some(UNPUBLISHABLE[0]),
            Some(stamp) if !stamp.holds() => Some(UNPUBLISHABLE[1]),
            Some(_) => None,
        }
    }

    /// What this process was told of the workspace the package in
    /// `package` is in: for the build script of one of the workspace's own
    /// packages, which cargo runs in the package's directory.
    pub(crate) fn of_package(package: &Path) -> Option<Self> {
        let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        if var(MEMBERS_VAR)? != "1" {
            return None;
        }
        let root = var(ROOT_VAR)?;
        package.starts_with(&root).then_some(Self {
            root,
            tree: var(TREE_VAR)?.into_string().ok()?,
            stamp: Self::told_stamp(),
        })
    }

    /// What this process was told, when it compiles in that workspace:
    /// cargo runs the compiler for a workspace's own crates in the
    /// workspace's directory. A nested cargo (a test that builds another
    /// project) compiles elsewhere, and its crates are not this run's.
    fn here() -> Option<Self> {
        let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        if var(MEMBERS_VAR)? != "1" {
            return None;
        }
        let root = var(ROOT_VAR)?;
        let cwd = std::env::current_dir().ok()?;
        let same = cwd == Path::new(&root)
            || fs::canonicalize(&cwd).ok()? == fs::canonicalize(&root).ok()?;
        same.then_some(Self {
            root: cwd.into_os_string(),
            tree: var(TREE_VAR)?.into_string().ok()?,
            stamp: Self::told_stamp(),
        })
    }
}

/// What the placeholders for the build directory, in what an entry records,
/// have in common.
const BUILD: &str = "\u{1}heli-build";

/// The spellings of a path in what a compiler writes, each with the suffix
/// of its placeholder: as it is; with each `\` doubled, in a JSON message
/// and the variables in dep-info; and with each space escaped, in a
/// dep-info rule. No placeholder holds another.
const SPELLINGS: [&str; 3] = ["\u{1}", "-escaped\u{1}", "-make\u{1}"];

/// `path` in each of the [`SPELLINGS`], in their order.
fn spellings(path: &str) -> [String; 3] {
    [
        path.to_owned(),
        json_escaped(path),
        path.replace(' ', "\\ "),
    ]
}

/// `text` with every spelling of the path `from` replaced by that spelling
/// of `to`.
fn rebased(text: &str, from: &str, to: &str) -> String {
    spellings(from)
        .iter()
        .zip(spellings(to))
        .fold(text.to_owned(), |text, (from, to)| text.replace(from, &to))
}

/// The version of an entry's layout and key. 2: an entry of a crate whose
/// name starts with `lib` has its dep-info (version 1 lost it, and cargo
/// never found such a crate fresh). 3: an entry is named for its record and
/// never replaced, several a key.
const SCHEMA: u32 = 3;

/// The directory, in [`DIR`], of the lists of the entries of each key of a
/// shared crate.
const VARIANTS: &str = ".variants";

/// Whether this process is heli as cargo's `RUSTC_WRAPPER`: [`VAR`] set and
/// a compiler to run (`rustc`, or `clippy-driver` as cargo's workspace
/// wrapper), not a command of heli's run in a run that has it set.
pub fn wrapping(args: &[OsString]) -> bool {
    let active = std::env::var_os(VAR).is_some_and(|value| value == "1")
        || std::env::var_os(LINK_SLOTS_VAR).is_some_and(|value| !value.is_empty());
    active
        && args.get(1).is_some_and(|program| {
            Path::new(program)
                .file_stem()
                .and_then(OsStr::to_str)
                .is_some_and(|stem| stem.starts_with("rustc") || stem == "clippy-driver")
        })
}

/// The variables that make heli the `RUSTC_WRAPPER` of a run in `cwd`, when
/// `[store] shared_crates` or `[pool] link_slots` is enabled and no other
/// wrapper is configured: a variable (`RUSTC_WRAPPER`,
/// `CARGO_BUILD_RUSTC_WRAPPER`, inherited from a parent run too) or
/// `build.rustc-wrapper` in a Cargo configuration that reaches `cwd`, the
/// user's own (sccache) wins.
pub fn environment(
    config: &crate::config::StoreConfig,
    pool: &crate::config::PoolConfig,
    state_dir: Option<&Path>,
    cwd: &Path,
) -> Vec<(&'static str, OsString)> {
    let link_slots = pool.link_slots.zip(state_dir);
    if !config.shared_crates && link_slots.is_none() {
        return Vec::new();
    }
    let set = |name: &str| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    // `[pool] link_slots` is applied by heli's wrapper: without it the cap
    // does not hold, which its user must be told. (A run nested in one of
    // heli's inherits the wrapper and the slots, and is capped.)
    let ignored = || {
        if link_slots.is_some() && !set(LINK_SLOTS_VAR) {
            eprintln!(
                "cargo-heli: [pool] link_slots is not applied: a rustc wrapper is configured, \
                 and heli's cannot take its place"
            );
        }
    };
    if set("RUSTC_WRAPPER") || set("CARGO_BUILD_RUSTC_WRAPPER") {
        ignored();
        return Vec::new();
    }
    let home = std::env::var_os("CARGO_HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|home| home.join(".cargo")));
    let configured = cwd
        .ancestors()
        .map(|dir| dir.join(".cargo"))
        .chain(home)
        .flat_map(|dir| [dir.join("config.toml"), dir.join("config")])
        .filter_map(|file| fs::read_to_string(file).ok())
        .filter_map(|text| text.parse::<toml::Table>().ok())
        .any(|table| {
            table
                .get("build")
                .and_then(toml::Value::as_table)
                .is_some_and(|build| build.contains_key("rustc-wrapper"))
        });
    if configured {
        ignored();
        return Vec::new();
    }
    let Ok(program) = std::env::current_exe() else {
        return Vec::new();
    };
    let mut variables = vec![("RUSTC_WRAPPER", program.into_os_string())];
    if config.shared_crates {
        variables.push((VAR, OsString::from("1")));
        if config.shared_scripts {
            variables.push((crate::scripts::VAR, OsString::from("1")));
        }
        if config.shared_members {
            variables.push((MEMBERS_VAR, OsString::from("1")));
        }
    }
    if let Some((slots, state)) = link_slots {
        variables.push((LINK_SLOTS_VAR, OsString::from(slots.get().to_string())));
        variables.push((LINK_DIR_VAR, state.join("link-slots").into_os_string()));
    }
    variables
}

/// The entries in `store`: `<store>/.crates/<2 hex>/<hex>`, each with its
/// record.
pub fn entries(store: &Path) -> Vec<PathBuf> {
    let hex = |name: &OsStr, short: bool| {
        name.to_str().is_some_and(|name| {
            (if short {
                name.len() == 2
            } else {
                name.len() > 2
            }) && name.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
    };
    let mut entries = Vec::new();
    let Ok(outer) = fs::read_dir(store.join(DIR)) else {
        return entries;
    };
    for outer in outer.filter_map(Result::ok) {
        if !hex(&outer.file_name(), true) || !outer.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(inner) = fs::read_dir(outer.path()) else {
            continue;
        };
        entries.extend(
            inner
                .filter_map(Result::ok)
                .filter(|entry| {
                    hex(&entry.file_name(), false)
                        && entry.file_type().is_ok_and(|kind| kind.is_dir())
                        && entry.path().join("meta.json").is_file()
                })
                .map(|entry| entry.path()),
        );
    }
    entries.sort();
    entries
}

/// Whether a build directory links a file of the entry `entry`: deleting
/// it would free nothing then.
pub fn linked(entry: &Path) -> bool {
    files_of(entry)
        .iter()
        .any(|(_, meta)| links(&meta.0).is_none_or(|links| links > 1))
}

/// What the entry `entry` holds that no build directory links (the bytes
/// deleting it frees), and when it was last used (its `used` file, which a
/// hit rewrites), in seconds since 1970.
pub fn unshared(entry: &Path) -> (u64, Option<u64>) {
    let mut bytes = 0;
    for (_, (path, len)) in files_of(entry) {
        if links(&path) == Some(1) {
            bytes += len;
        }
    }
    for name in ["meta.json", "used"] {
        bytes += fs::metadata(entry.join(name)).map_or(0, |meta| meta.len());
    }
    // A kept run of a build script (`crate::scripts`) is copied, never
    // linked.
    bytes += crate::scripts::held(entry);
    let used = modified(&entry.join("used")).map(crate::clock::unix_seconds);
    (bytes, used)
}

/// The files of `entry`, each with its path and length.
fn files_of(entry: &Path) -> Vec<(OsString, (PathBuf, u64))> {
    let Ok(files) = fs::read_dir(entry.join("files")) else {
        return Vec::new();
    };
    files
        .filter_map(Result::ok)
        .filter_map(|file| {
            let meta = file.metadata().ok()?;
            meta.is_file()
                .then(|| (file.file_name(), (file.path(), meta.len())))
        })
        .collect()
}

/// How many names the file at `path` has, if that can be told.
#[cfg(unix)]
fn links(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(path).ok().map(|meta| meta.nlink())
}

/// How many names the file at `path` has, if that can be told.
#[cfg(windows)]
fn links(path: &Path) -> Option<u64> {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let file = File::open(path).ok()?;
    // SAFETY: an all-zero BY_HANDLE_FILE_INFORMATION is valid; the handle is
    // open for as long as `file` lives.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    (ok != 0).then_some(u64::from(info.nNumberOfLinks))
}

/// Runs the compiler `args[1]` with `args[2..]`, from the shared crates
/// when it can and under `[pool] link_slots` for heavy links; exits with
/// its status.
pub fn main(args: Vec<OsString>) -> ! {
    let rustc = PathBuf::from(&args[1]);
    let rest: Vec<OsString> = args[2..].to_vec();
    let shared = std::env::var_os(VAR).is_some_and(|value| value == "1");
    let code = if shared {
        match Compilation::of(&rest) {
            Ok(compilation) => compilation.run(&rustc, &rest),
            Err(why) => {
                refused(&rest, why);
                plain(&rustc, &rest)
            }
        }
    } else {
        plain(&rustc, &rest)
    };
    std::process::exit(code)
}

/// Records that the compilation `args` ask for is not shared: in the run's
/// tally, and in the log of the store it builds into, if any. A call that
/// compiles no crate of a package is not one: `rustc -vV`, a `--print`
/// probe, and a source on stdin, which is how cargo's own probe and build
/// scripts' (autocfg) ask what the compiler can do.
fn refused(args: &[OsString], why: &str) {
    let value = |flag: &str| {
        args.iter()
            .position(|arg| arg == flag)
            .and_then(|at| args.get(at + 1))
    };
    let probe = args.iter().any(|arg| {
        let arg = arg.to_string_lossy();
        arg == "-" || arg == "--print" || arg.starts_with("--print=")
    });
    let Some(name) = value("--crate-name").filter(|_| !probe) else {
        return;
    };
    sharing::record(Decision::Refused(why));
    if let Some(build) = value("--out-dir").and_then(|dir| build_dir(Path::new(dir)))
        && let Some(store) = build.parent().and_then(Path::parent)
    {
        note(&store.join(DIR), "pass", &name.to_string_lossy(), why);
    }
}

/// Whether `args` invoke the system linker for a heavy artifact (an
/// executable, test harness, dylib, cdylib or proc-macro) rather than a
/// check or rlib-only compilation.
fn is_heavy_link(args: &[OsString]) -> bool {
    let text: Vec<&str> = args.iter().filter_map(|arg| arg.to_str()).collect();
    let emits_link = text
        .iter()
        .enumerate()
        .find_map(|(at, arg)| {
            arg.strip_prefix("--emit=").or_else(|| {
                (*arg == "--emit")
                    .then(|| text.get(at + 1).copied())
                    .flatten()
            })
        })
        .is_none_or(|kinds| {
            kinds
                .split(',')
                .any(|emitted| emitted.split('=').next() == Some("link"))
        });
    // A probe (cargo asks `--print=file-names` with every `--crate-type`)
    // writes nothing, whatever it names.
    let probe = text
        .iter()
        .any(|arg| *arg == "--print" || arg.starts_with("--print="));
    if !emits_link || probe {
        return false;
    }
    if text.contains(&"--test") {
        return true;
    }
    text.windows(2).any(|pair| {
        pair[0] == "--crate-type" && matches!(pair[1], "bin" | "dylib" | "cdylib" | "proc-macro")
    })
}

/// How long a wait for a link slot goes unsaid.
const PATIENCE: std::time::Duration = std::time::Duration::from_secs(5);

/// The link slot the compiler run with `args` holds while it runs: none
/// unless the run caps heavy links and `args` make one. It is taken around
/// the compiler alone, after any lock on a shared crate's key: a hit links
/// nothing, and a wait for another's compilation holds no slot.
fn link_slot(args: &[OsString]) -> Option<File> {
    if !is_heavy_link(args) {
        return None;
    }
    let slots: u32 = std::env::var(LINK_SLOTS_VAR).ok()?.parse().ok()?;
    if slots == 0 {
        return None;
    }
    let dir = PathBuf::from(std::env::var_os(LINK_DIR_VAR)?);
    let name = args
        .iter()
        .position(|arg| arg == "--crate-name")
        .and_then(|at| args.get(at + 1))
        .map_or_else(
            || "a crate".to_owned(),
            |name| name.to_string_lossy().into_owned(),
        );
    let holder = format!("{name} (pid {})", std::process::id());
    // Said on stderr, which cargo passes on.
    let waiting = |holders: &[String]| {
        eprintln!(
            "cargo-heli: {name} waits to link: all {slots} link slots ([pool] link_slots) are \
             held, by {}",
            holders.join(", ")
        );
    };
    match acquire_link_slot(&dir, slots, &holder, PATIENCE, waiting) {
        Ok(slot) => Some(slot),
        Err(error) => {
            eprintln!(
                "cargo-heli: [pool] link_slots is not applied to {name}: cannot lock a slot in \
                 {}: {error}",
                dir.display()
            );
            None
        }
    }
}

/// Acquires one of the `slots` OS file locks in `dir`, waiting until one is
/// free; the OS releases the lock automatically when this process exits or
/// is killed. `holder` is written beside the slot taken; after `patience`,
/// `waiting` is told once who holds them.
fn acquire_link_slot(
    dir: &Path,
    slots: u32,
    holder: &str,
    patience: std::time::Duration,
    mut waiting: impl FnMut(&[String]),
) -> std::io::Result<File> {
    fs::create_dir_all(dir)?;
    let start = std::process::id() % slots;
    let named = |slot: u32| dir.join(format!("slot-{slot}.holder"));
    let since = std::time::Instant::now();
    let mut said = false;
    loop {
        for offset in 0..slots {
            let slot = (start + offset) % slots;
            let file = File::options()
                .create(true)
                .truncate(false)
                .write(true)
                .open(dir.join(format!("slot-{slot}.lock")))?;
            match file.try_lock() {
                Ok(()) => {
                    // Only to be read by those who wait.
                    let _ = fs::write(named(slot), holder);
                    return Ok(file);
                }
                Err(fs::TryLockError::WouldBlock) => {}
                Err(fs::TryLockError::Error(error)) => return Err(error),
            }
        }
        if !said && since.elapsed() >= patience {
            said = true;
            let holders: Vec<String> = (0..slots)
                .map(|slot| {
                    fs::read_to_string(named(slot)).unwrap_or_else(|_| "unknown".to_owned())
                })
                .collect();
            waiting(&holders);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Runs the compiler as cargo asked; its exit code. Unlinks any existing
/// hard-linked outputs of this crate in `--out-dir` first so the compiler
/// never overwrites a shared entry in place while another worktree reads it
/// (#147).
fn plain(rustc: &Path, args: &[OsString]) -> i32 {
    unlink_shared_outputs(args);
    let _slot = link_slot(args);
    match passed_through(rustc, args) {
        Ok(status) => code(status),
        Err(error) => {
            eprintln!("cargo-heli: cannot run {}: {error}", rustc.display());
            1
        }
    }
}

/// Runs the compiler with its output where cargo reads it. Where it is
/// compiled against other crates, what it says on stderr goes through here,
/// to tell a damaged one of them (`report_damage`).
fn passed_through(rustc: &Path, args: &[OsString]) -> std::io::Result<ExitStatus> {
    let mut command = Command::new(rustc);
    command.args(args);
    if externs(args).is_empty() {
        return command.status();
    }
    let mut child = command.stderr(Stdio::piped()).spawn()?;
    let mut damaged = false;
    let mut signs = Signs::default();
    if let Some(stderr) = child.stderr.take() {
        let mut reader = BufReader::new(stderr);
        let mut out = std::io::stderr();
        let mut line = Vec::new();
        while reader
            .read_until(b'\n', &mut line)
            .is_ok_and(|read| read > 0)
        {
            damaged |= names_damage(&line);
            signs = signs.and(Signs::of(&line));
            let _ = out.write_all(&line);
            line.clear();
        }
    }
    let status = child.wait()?;
    if damaged && !status.success() {
        report_damage(args, signs);
    }
    Ok(status)
}

/// Whether the compiler's line says a crate file it was given is damaged:
/// E0786 (invalid metadata files), or a stub where metadata was expected
/// (#147).
fn names_damage(line: &[u8]) -> bool {
    holds(line, b"E0786") || holds(line, b"only metadata stub")
}

/// What is known of each crate file the compilation `args` was given, for
/// the report of a damaged one (#147): the next build may write them anew.
fn damage_report(args: &[OsString]) -> String {
    let wrapper = if std::env::var_os(VAR).is_some_and(|value| value == "1") {
        "shared_crates is on"
    } else {
        "shared_crates is off"
    };
    let mut report = format!(
        "cargo-heli: rustc found a damaged crate file (heli is its wrapper, {wrapper}). \
         Please report this with these lines in vanyastaff/heli:\n"
    );
    for path in externs(args) {
        let size = fs::metadata(&path).map_or_else(
            |error| error.to_string(),
            |meta| format!("{} bytes", meta.len()),
        );
        let links = links(&path).map_or_else(|| "?".to_owned(), |links| links.to_string());
        report.push_str(&format!(
            "cargo-heli:   {}: {size}, {links} link(s)\n",
            path.display()
        ));
    }
    report
}

/// Says what a compilation that named damaged crate files (see
/// [`names_damage`]) ran into: where its `signs` name Windows' commit limit,
/// the files are not damaged (#147). Without that name a file that could not
/// be mapped may be torn, so it is reported.
fn report_damage(args: &[OsString], signs: Signs) {
    let _ = std::io::stderr().write_all(failure_report(args, signs).as_bytes());
}

fn failure_report(args: &[OsString], signs: Signs) -> String {
    if signs.certain {
        format!(
            "cargo-heli: rustc could not map a crate file: {RAN_OUT}. This is not a source error \
             and the crate files are not damaged. Run it again.\n"
        )
    } else {
        damage_report(args)
    }
}

/// Removes any output of the crate named in `args` in `--out-dir` that has
/// more than one hard link (or whose link count cannot be read), so an
/// unwrapped compilation never overwrites a shared `.crates` entry in place.
fn unlink_shared_outputs(args: &[OsString]) {
    let Some(text) = args
        .iter()
        .map(|arg| arg.to_str())
        .collect::<Option<Vec<_>>>()
    else {
        return;
    };
    let value = |flag: &str| {
        text.iter()
            .position(|arg| *arg == flag)
            .and_then(|at| text.get(at + 1).copied())
    };
    let Some(out_dir) = value("--out-dir").map(Path::new) else {
        return;
    };
    let Some(crate_name) = value("--crate-name") else {
        return;
    };
    let extra = text
        .iter()
        .enumerate()
        .find_map(|(at, arg)| {
            let option = arg
                .strip_prefix("-C")
                .filter(|rest| !rest.is_empty())
                .or_else(|| (*arg == "-C").then(|| text.get(at + 1).copied()).flatten())?;
            option.strip_prefix("extra-filename=")
        })
        .unwrap_or_default();
    for name in matching_outputs(out_dir, crate_name, extra) {
        let path = out_dir.join(name);
        if links(&path) != Some(1) {
            remove(&path);
        }
    }
}

fn code(status: ExitStatus) -> i32 {
    status.code().unwrap_or(1)
}

/// A compilation heli shares, in a build directory of a store: of a crate
/// that is not a local package (a registry, git or vendored one, whose
/// sources never change), or of one of the workspace's own.
///
/// **A workspace's own crate** is shared between worktrees whose sources
/// are the same, all of them: the entry's key holds the state of the run's
/// sources ([`TREE_VAR`]). The compiler's dep-info names the files a crate
/// reads, and each is recorded with its digest; but a proc-macro reads
/// what it likes without telling anyone, in any directory of the
/// workspace, so nothing less than the same sources everywhere makes two
/// compilations the same. A crate that compiles its own directory in
/// (`env!("CARGO_MANIFEST_DIR")`, for the files its tests read, or a
/// literal a proc-macro wrote of it) is not shared: the path is another
/// worktree's. Its compiler is told to write the directory as `.` where it
/// records it of its own accord.
#[derive(Debug)]
struct Compilation {
    crate_name: String,
    extra: String,
    /// Whether it writes metadata and nothing to link, as `cargo check`
    /// asks. cargo sets the time of such a file once the compiler exits
    /// (since 1.90), so a hit copies it: the time of a linked one would
    /// change in every build directory, and each would find its dependents
    /// stale. Only the build directory that compiled the entry links it.
    check: bool,
    /// Whether it is a build script's program, which heli stands in for
    /// where the script's runs are shared (`crate::scripts`).
    script: bool,
    out_dir: PathBuf,
    /// The build directory: `<store>/<2 hex>/<hex>`.
    build: PathBuf,
    /// The store's `.crates/`.
    crates: PathBuf,
    /// The package's directory (`CARGO_MANIFEST_DIR`): immutable sources,
    /// unless the package is one of the workspace's own.
    sources: PathBuf,
    /// The workspace and the state of its sources, for one of its own
    /// crates.
    local: Option<Members>,
}

impl Compilation {
    /// The compilation `args` ask for, when it is one heli shares; else
    /// why it is not.
    fn of(args: &[OsString]) -> Result<Self, &'static str> {
        let sources =
            PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").ok_or("no package directory")?);
        Self::of_package(args, sources, Members::here())
    }

    /// The compilation `args` ask for of the package in `sources`, when it
    /// is one heli shares, else why it is not; `members` is what the run
    /// says of its workspace's own crates, if it shares them.
    fn of_package(
        args: &[OsString],
        sources: PathBuf,
        members: Option<Members>,
    ) -> Result<Self, &'static str> {
        let text: Vec<&str> = args
            .iter()
            .map(|arg| arg.to_str())
            .collect::<Option<_>>()
            .ok_or("an argument is not UTF-8")?;
        let value = |flag: &str| {
            text.iter()
                .position(|arg| *arg == flag)
                .and_then(|at| text.get(at + 1).copied())
        };
        let codegen = |name: &str| {
            let prefix = format!("{name}=");
            text.iter().enumerate().find_map(|(at, arg)| {
                let option = arg
                    .strip_prefix("-C")
                    .filter(|rest| !rest.is_empty())
                    .or_else(|| (*arg == "-C").then(|| text.get(at + 1).copied()).flatten())?;
                option.strip_prefix(prefix.as_str()).map(str::to_owned)
            })
        };
        // cargo caps the lints of every package that is not a local one,
        // and compiles only local ones incrementally.
        let local = if value("--cap-lints") == Some("allow") {
            if codegen("incremental").is_some() {
                return Err("incremental");
            }
            None
        } else {
            Some(members.ok_or("local crate")?)
        };
        let crate_name = value("--crate-name").ok_or("no crate name")?.to_owned();
        // cargo 1.100 names a build script's files for the crate alone: its
        // unit has a directory of its own.
        let extra = codegen("extra-filename").unwrap_or_default();
        let emit = text
            .iter()
            .find_map(|arg| arg.strip_prefix("--emit="))
            .or_else(|| value("--emit"));
        let check = emit.is_some_and(|kinds| {
            let emits = |kind: &str| {
                kinds
                    .split(',')
                    .any(|emitted| emitted.split('=').next() == Some(kind))
            };
            emits("metadata") && !emits("link")
        });
        let out_dir = PathBuf::from(value("--out-dir").ok_or("no --out-dir")?);
        let source = text
            .iter()
            .find(|arg| arg.ends_with(".rs") && !arg.starts_with('-'))
            .map(Path::new)
            .ok_or("no crate root")?;
        // The crate's root is in its package, and the package outside the
        // build directory.
        let build = build_dir(&out_dir).ok_or("not built in a store")?;
        if !sources.is_absolute() || sources.starts_with(&build) {
            return Err("its package is in the build directory");
        }
        if source.is_absolute() && !source.starts_with(&sources) {
            return Err("its root is outside its package");
        }
        let crates = build
            .parent()
            .and_then(Path::parent)
            .ok_or("not built in a store")?
            .join(DIR);
        let script =
            crate_name.starts_with("build_script_") && value("--crate-type") == Some("bin");
        Ok(Self {
            crate_name,
            extra,
            check,
            script,
            out_dir,
            build,
            crates,
            sources,
            local,
        })
    }

    /// Compiles, or links what an entry holds; the compiler's exit code.
    fn run(&self, rustc: &Path, args: &[OsString]) -> i32 {
        let Some(key) = self.key(rustc, args) else {
            self.note("unshared", "its key cannot be told");
            sharing::record(Decision::Refused("its key cannot be told"));
            return plain(rustc, args);
        };
        let index = self.crates.join(VARIANTS).join(&key);
        if let Ok(code) = self.any_hit(&index, args) {
            return code;
        }
        // One compilation of a key at a time: a second waits, then hits.
        let lock = lock_key(&self.crates, &key);
        let missed = match self.locked_hit(&lock, &index, args) {
            Ok(code) => return code,
            Err(why) => why,
        };
        self.note("miss", &missed);
        sharing::record(Decision::Compiled);
        self.miss(rustc, args, &key)
    }

    /// Links what one of the entries `index` lists holds, the newest that
    /// holds this compilation still; else why the newest of them does not.
    fn any_hit(&self, index: &Path, args: &[OsString]) -> Result<i32, String> {
        let mut why = None;
        for entry in variants(&self.crates, index).iter().rev() {
            match self.hit(entry, args) {
                Ok(code) => {
                    self.note("hit", "");
                    sharing::record(Decision::Linked);
                    return Ok(code);
                }
                Err(reason) => why = why.or(Some(reason)),
            }
        }
        Err(why.unwrap_or_else(|| "no entry".to_owned()))
    }

    /// [`Self::any_hit`] under the key's `lock`, and only with it: a hit
    /// places its files and says its messages as it goes.
    fn locked_hit(
        &self,
        lock: &std::io::Result<File>,
        index: &Path,
        args: &[OsString],
    ) -> Result<i32, String> {
        match lock {
            Ok(_) => self.any_hit(index, args),
            Err(error) => Err(format!("no lock for its key: {error}")),
        }
    }

    /// [`note`]s what was done with this crate, and why.
    fn note(&self, what: &str, why: &str) {
        note(&self.crates, what, &self.crate_name, why);
    }

    /// Puts `from` at `to`, noting where it could only be copied.
    fn place(&self, from: &Path, to: &Path) -> std::io::Result<()> {
        remove(to);
        if !link(from, to)? {
            self.note("copy", &format!("{} cannot be hard-linked", to.display()));
        }
        Ok(())
    }

    /// The key of the compilation `args` with `rustc`, when it can be told.
    fn key(&self, rustc: &Path, args: &[OsString]) -> Option<String> {
        let version = rustc_version(&self.crates, rustc)?;
        let mut hasher = blake3::Hasher::new();
        let mut field = |name: &str, value: &[u8]| {
            hasher.update(&(name.len() as u64).to_le_bytes());
            hasher.update(name.as_bytes());
            hasher.update(&(value.len() as u64).to_le_bytes());
            hasher.update(value);
        };
        field("schema", &SCHEMA.to_le_bytes());
        field("rustc", &version);
        if let Some(local) = &self.local {
            field("tree", local.tree.as_bytes());
        }
        for arg in args {
            field("arg", self.placeheld(arg.to_str()?).as_bytes());
        }
        // The crates it is compiled against, by content: a dependency
        // compiled here, rather than linked from an entry, is another
        // crate to the compiler.
        for path in externs(args) {
            field("extern", digest_of(&path)?.as_bytes());
        }
        // The static libraries bundled into what it writes, which rustc's
        // dep-info does not name.
        for (path, digest) in static_libraries(args)? {
            field("native", self.placeheld(&path).as_bytes());
            field("digest", digest.as_bytes());
        }
        let mut vars: Vec<(String, String)> = std::env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .filter(|(name, _)| {
                name.starts_with("CARGO_PKG_")
                    // A local package's directory is its worktree's: a
                    // crate that compiles it in says so in its dep-info.
                    || (name.starts_with("CARGO_MANIFEST_") && self.local.is_none())
                    || name == "CARGO_CRATE_NAME"
                    || name == "OUT_DIR"
            })
            .collect();
        // What the build script set for the compiler (`cargo::rustc-env`).
        if let Some(out) = std::env::var_os("OUT_DIR").map(PathBuf::from) {
            let output = script_output(&out);
            for name in output.map(|output| rustc_env(&output)).unwrap_or_default() {
                if let Ok(value) = std::env::var(&name) {
                    vars.push((name, value));
                }
            }
            for (path, digest) in tree(&out) {
                field("out", self.placeheld(&path).as_bytes());
                field("digest", digest.as_bytes());
            }
        }
        vars.sort();
        vars.dedup();
        for (name, value) in vars {
            field(&name, self.placeheld(&value).as_bytes());
        }
        Some(hasher.finalize().to_hex().to_string())
    }

    /// The paths that differ from one build directory to the next, each
    /// with what its placeholders have in common: the build directory and,
    /// for a workspace's own crate, the workspace's.
    fn moving(&self) -> impl Iterator<Item = (&str, &'static str)> {
        let workspace = self.local.as_ref().and_then(|local| local.root.to_str());
        [(self.build.to_str(), BUILD), (workspace, WORKSPACE)]
            .into_iter()
            .filter_map(|(path, name)| Some((path?, name)))
    }

    /// `text` with the build directory replaced by its placeholder, and
    /// for a workspace's own crate the workspace's directory by its, in
    /// every spelling.
    fn placeheld(&self, text: &str) -> String {
        self.moving().fold(text.to_owned(), |text, (path, name)| {
            spellings(path)
                .iter()
                .zip(SPELLINGS)
                .fold(text, |text, (path, suffix)| {
                    text.replace(path, &format!("{name}{suffix}"))
                })
        })
    }

    /// `text` with the placeholders replaced by the build directory and
    /// the workspace's.
    fn placed(&self, text: &str) -> String {
        self.moving().fold(text.to_owned(), |text, (path, name)| {
            spellings(path)
                .iter()
                .zip(SPELLINGS)
                .fold(text, |text, (path, suffix)| {
                    text.replace(&format!("{name}{suffix}"), path)
                })
        })
    }

    /// Links what `entry` holds into the output directory, when it holds
    /// this compilation still: its variables and files as recorded.
    ///
    /// cargo tells a stale unit by its files' times: a unit whose files are
    /// older than a dependency's is built again. A linked file keeps the
    /// entry's time, which every build directory shares, so it must not be
    /// older than what the compilation depends on here. The build script's
    /// `output`, which cargo writes in every build directory when it runs
    /// the script, gets the entry's time; a dependency (`--extern`) newer
    /// than the entry (built here after the entry was) makes the files
    /// copies of their own, dated now.
    fn hit(&self, entry: &Path, args: &[OsString]) -> Result<i32, String> {
        let meta: Meta = fs::read(entry.join("meta.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .filter(|meta: &Meta| meta.schema == SCHEMA)
            .ok_or("an entry has no record")?;
        if let Some(changed) = self.changed(&meta) {
            return Err(changed);
        }
        let files = entry.join("files");
        if !intact(&files, &meta) {
            return Err("an entry's files are not whole".to_owned());
        }
        let built = entry_time(&files, &meta.files).ok_or("an entry has no files")?;
        let failed = |error: std::io::Error| format!("cannot take an entry's files: {error}");
        let newer = externs(args)
            .iter()
            .filter_map(|path| modified(path))
            .any(|time| time > built);
        if let Some(output) = std::env::var_os("OUT_DIR")
            .map(PathBuf::from)
            .and_then(|out| script_output(&out))
            && modified(&output).is_some_and(|time| time > built)
        {
            File::options()
                .write(true)
                .open(&output)
                .and_then(|file| file.set_modified(built))
                .map_err(failed)?;
        }
        for name in &meta.files {
            let to = self.out_dir.join(name);
            if newer || self.check {
                let time = if newer {
                    std::time::SystemTime::now()
                } else {
                    built
                };
                copy_atomic(&files.join(name), &to, Some(time)).map_err(failed)?;
            } else {
                self.place(&files.join(name), &to).map_err(failed)?;
            }
        }
        if let Some((name, text)) = &meta.dep_info {
            let to = self.out_dir.join(name);
            write_atomic(&to, self.placed(text).as_bytes()).map_err(failed)?;
        }
        let mut stderr = std::io::stderr().lock();
        for line in &meta.messages {
            let _ = writeln!(stderr, "{}", self.placed(line));
        }
        // Its last use, for eviction.
        let _ = File::create(entry.join("used"));
        self.stand_in();
        Ok(0)
    }

    /// Where the runs of build scripts are shared, leaves a build script's
    /// program beside the place cargo runs it from and puts heli there
    /// (`crate::scripts`). The program stays where it is when that fails.
    ///
    /// heli stands there as a copy with the program's time, not as a link
    /// to one file for every build script: cargo compares that file's time
    /// with the script's dependencies (older, and the script is compiled
    /// again) and with the script's run (newer, and it runs again).
    fn stand_in(&self) {
        if !self.script || !crate::scripts::enabled() {
            return;
        }
        let suffix = std::env::consts::EXE_SUFFIX;
        let cargo_runs = self
            .out_dir
            .join(format!("{}{}{suffix}", self.crate_name, self.extra));
        let program = crate::scripts::program(&self.out_dir);
        let Some(written) = modified(&cargo_runs) else {
            return;
        };
        remove(&program);
        if crate::scripts::mark_own(&self.out_dir, self.local.is_some()).is_err()
            || fs::rename(&cargo_runs, &program).is_err()
        {
            return;
        }
        let stood_in = std::env::current_exe()
            .and_then(|heli| fs::copy(heli, &cargo_runs))
            .and_then(|_| File::options().write(true).open(&cargo_runs))
            .and_then(|file| file.set_modified(written));
        if let Err(error) = stood_in {
            self.note(
                "script-unshared",
                &format!("heli cannot stand in for it: {error}"),
            );
            remove(&cargo_runs);
            let _ = fs::rename(&program, &cargo_runs);
        }
    }

    /// The first variable or file `meta` recorded that is not as it was.
    fn changed(&self, meta: &Meta) -> Option<String> {
        let variable = meta.env.iter().find(|(name, value)| {
            std::env::var(name).ok() != value.as_deref().map(|value| self.placed(value))
        });
        if let Some((name, _)) = variable {
            return Some(format!("the variable {name} differs"));
        }
        meta.read.iter().find_map(|(path, digest)| {
            let path = self.placed(path);
            (digest_of(Path::new(&path)).as_deref() != Some(digest.as_str()))
                .then(|| format!("the file {path} differs"))
        })
    }

    /// Compiles into a staging directory, links its files into the output
    /// directory, and publishes it as `entry`; the compiler's exit code.
    fn miss(&self, rustc: &Path, args: &[OsString], key: &str) -> i32 {
        // Removed, unless published, when this is dropped; what a killed
        // compilation leaves, `sweep` takes.
        let Ok(held) = Staging::new(&self.crates) else {
            return plain(rustc, args);
        };
        let staging = held.dir.as_path();
        let files = staging.join("files");
        if fs::create_dir_all(&files).is_err() {
            return plain(rustc, args);
        }
        let mut staged: Vec<OsString> = args.to_vec();
        if let Some(at) = staged.iter().position(|arg| arg == "--out-dir") {
            staged[at + 1] = files.clone().into_os_string();
        }
        // What rustc records of the workspace's directory for a debugger
        // and `file!` is made relative: another worktree links it. (After
        // cargo's own arguments, and no part of the key: a flag of the
        // user's own for the same prefix gives way to it.)
        if let Some(local) = &self.local {
            let mut remap = OsString::from("--remap-path-prefix=");
            remap.push(&local.root);
            remap.push("=.");
            staged.push(remap);
        }
        for name in self.outputs(&self.out_dir) {
            remove(&self.out_dir.join(name));
        }
        let slot = link_slot(args);
        let child = Command::new(rustc)
            .args(&staged)
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(error) => {
                eprintln!("cargo-heli: cannot run {}: {error}", rustc.display());
                return 1;
            }
        };
        let files_text = files.to_string_lossy().into_owned();
        let out_text = self.out_dir.to_string_lossy().into_owned();
        let mut messages = Vec::new();
        let mut linked: Vec<OsString> = Vec::new();
        let mut damaged = false;
        let mut signs = Signs::default();
        if let Some(stderr) = child.stderr.take() {
            let mut out = std::io::stderr();
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { break };
                // Messages name files where cargo looks for them.
                let line = rebased(&line, &files_text, &out_text);
                if let Some(name) = artifact(&line)
                    && Path::new(&name).extension() != Some(OsStr::new("d"))
                {
                    // cargo starts the dependents on this: the file must be
                    // there first. Check outputs are copied so cargo's mtime
                    // touch after exit never mutates the shared entry.
                    let from = files.join(&name);
                    let to = self.out_dir.join(&name);
                    let placed = if self.check {
                        copy_atomic(&from, &to, None)
                    } else {
                        self.place(&from, &to)
                    };
                    if placed.is_ok() {
                        linked.push(name);
                    }
                }
                damaged |= names_damage(line.as_bytes());
                signs = signs.and(Signs::of(line.as_bytes()));
                let _ = writeln!(out, "{line}");
                messages.push(self.placeheld(&line));
            }
        }
        let Ok(status) = child.wait() else {
            return 1;
        };
        drop(slot);
        if !status.success() {
            if damaged {
                report_damage(args, signs);
            }
            return code(status);
        }
        let code = match self.publish(staging, &files, &linked, messages, key) {
            Ok(()) => 0,
            Err(error) => {
                self.note("unpublished", &error.to_string());
                eprintln!(
                    "cargo-heli: cannot keep {} shared: {error}",
                    self.crate_name
                );
                // What rustc wrote and is not in the output directory yet
                // is copied there: the compilation succeeded.
                for name in self.outputs(&files) {
                    let to = self.out_dir.join(&name);
                    if !to.exists() && copy_atomic(&files.join(&name), &to, None).is_err() {
                        return 1;
                    }
                }
                0
            }
        };
        self.stand_in();
        code
    }

    /// Links the staged files that are not yet into the output directory,
    /// writes the dep-info there, records the entry and publishes the
    /// staging directory as one of `key`'s.
    fn publish(
        &self,
        staging: &Path,
        files: &Path,
        linked: &[OsString],
        messages: Vec<String>,
        key: &str,
    ) -> std::io::Result<()> {
        let mut names = Vec::new();
        let mut sizes = Vec::new();
        let mut dep_info = None;
        for name in self.outputs(files) {
            let from = files.join(&name);
            let to = self.out_dir.join(&name);
            if Path::new(&name).extension() == Some(OsStr::new("d")) {
                let text = rebased(
                    &fs::read_to_string(&from)?,
                    &files.to_string_lossy(),
                    &self.out_dir.to_string_lossy(),
                );
                write_atomic(&to, text.as_bytes())?;
                fs::remove_file(&from)?;
                dep_info = Some((name.to_string_lossy().into_owned(), text));
                continue;
            }
            if !linked.contains(&name) {
                if self.check {
                    copy_atomic(&from, &to, None)?;
                } else {
                    self.place(&from, &to)?;
                }
            }
            sizes.push(fs::metadata(&from)?.len());
            names.push(name.to_string_lossy().into_owned());
        }
        let (env, read) = match &dep_info {
            Some((_, text)) => self.inputs(text),
            None => (Vec::new(), Vec::new()),
        };
        // A workspace's own crate that compiled a path of its worktree in,
        // or read a file that is gone, is this worktree's alone: its files
        // are in place, and no entry is made of them.
        let own = self.local.is_some()
            && (dep_info.is_none()
                || read.iter().any(|(_, digest)| digest.is_empty())
                || env.iter().any(|(_, value)| {
                    value
                        .as_deref()
                        .is_some_and(|value| value.contains(WORKSPACE))
                })
                || self.compiled_in(files, &names)?);
        let why = if own {
            Some("it holds its worktree's path, or what it read is gone")
        } else {
            // What it read without telling is as it was when it compiled:
            // the key says how it was when the run was keyed.
            self.local.as_ref().and_then(Members::unpublishable)
        };
        if let Some(why) = why {
            self.note("unshared", why);
            return fs::remove_dir_all(staging);
        }
        let meta = Meta {
            schema: SCHEMA,
            crate_name: self.crate_name.clone(),
            files: names,
            sizes,
            dep_info: dep_info.map(|(name, text)| (name, self.placeheld(&text))),
            messages,
            env,
            read,
        };
        let record = serde_json::to_vec(&meta).map_err(std::io::Error::other)?;
        fs::write(staging.join("meta.json"), &record)?;
        File::create(staging.join("used"))?;
        publish_variant(
            &self.crates,
            &self.crates.join(VARIANTS).join(key),
            key,
            &record,
            staging,
            |entry| intact(&entry.join("files"), &meta),
        )
    }

    /// Whether a file of `names` in `files`, of one of the workspace's own
    /// crates, holds the workspace's directory: a proc-macro that reads
    /// `CARGO_MANIFEST_DIR` as it runs and writes it as a literal leaves
    /// no `env-dep` line. The linker's by-products (`.pdb`, `.exp`) are not
    /// looked at: it records there where it ran, which no program reads.
    fn compiled_in(&self, files: &Path, names: &[String]) -> std::io::Result<bool> {
        let Some(root) = self.local.as_ref().and_then(|local| local.root.to_str()) else {
            return Ok(false);
        };
        let slashed = root.replace('\\', "/");
        let [plain, escaped, _] = spellings(root);
        for name in names {
            let extension = Path::new(name).extension();
            if extension.is_some_and(|extension| extension == "pdb" || extension == "exp") {
                continue;
            }
            let bytes = fs::read(files.join(name))?;
            if [&plain, &escaped, &slashed]
                .iter()
                .any(|path| holds(&bytes, path.as_bytes()))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The variables and files a compilation read, from its dep-info: each
    /// variable with its value (`None`: unset), and each file outside the
    /// registry's sources with its digest, its path placeheld.
    #[allow(clippy::type_complexity)]
    fn inputs(&self, dep_info: &str) -> (Vec<(String, Option<String>)>, Vec<(String, String)>) {
        let mut env = Vec::new();
        let mut read = Vec::new();
        for line in dep_info.lines() {
            if let Some(var) = line.strip_prefix("# env-dep:") {
                let (name, value) = match var.split_once('=') {
                    Some((name, value)) => (name, Some(self.placeheld(&unescape(value)))),
                    None => (var, None),
                };
                env.push((name.to_owned(), value));
                continue;
            }
            if line.starts_with('#') {
                continue;
            }
            let Some((_, deps)) = split_rule(line) else {
                continue;
            };
            for dep in deps {
                let path = PathBuf::from(&dep);
                // A package that is not local never changes; a local one
                // is read file by file, by paths from the workspace.
                let immutable = self.local.is_none() && path.starts_with(&self.sources);
                if immutable || path.starts_with(&self.out_dir) {
                    continue;
                }
                let text = self.placeheld(&dep);
                if read
                    .iter()
                    .any(|(known, _): &(String, String)| *known == text)
                {
                    continue;
                }
                match digest_of(&path) {
                    Some(digest) => read.push((text, digest)),
                    // A file it read and nobody can: not one to share.
                    None if self.local.is_some() => read.push((text, String::new())),
                    None => {}
                }
            }
        }
        env.sort();
        env.dedup();
        (env, read)
    }

    /// The files in `dir` this compilation writes: named for the crate and
    /// its extra filename (`libtokio-0123abcd.rlib`, `tokio-0123abcd.d`),
    /// or for the crate alone when cargo gave none (`build_script_build.exe`).
    fn outputs(&self, dir: &Path) -> Vec<OsString> {
        matching_outputs(dir, &self.crate_name, &self.extra)
    }
}

/// The files in `dir` named for `crate_name` and `extra`.
fn matching_outputs(dir: &Path, crate_name: &str, extra: &str) -> Vec<OsString> {
    let stem = format!("{crate_name}{extra}");
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<OsString> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.file_name())
        .filter(|name| {
            // A library has the prefix `lib`, the dep-info has not, and
            // a crate's own name may start with it (`libc-0123abcd.d`).
            let name = name.to_string_lossy();
            [Some(name.as_ref()), name.strip_prefix("lib")]
                .into_iter()
                .flatten()
                .any(|name| {
                    name.strip_prefix(stem.as_str())
                        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
                })
        })
        .collect();
    names.sort();
    names
}

/// What an entry records.
#[derive(Serialize, Deserialize)]
struct Meta {
    schema: u32,
    crate_name: String,
    /// The files in `files/`, by name.
    files: Vec<String>,
    /// The byte length of each file in `files`, in order. Empty in entries
    /// written before this field existed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sizes: Vec<u64>,
    /// The dep-info's name and text, placeheld.
    dep_info: Option<(String, String)>,
    /// What the compiler said, a line each, placeheld.
    messages: Vec<String>,
    /// The variables it read, with their values (`None`: unset).
    env: Vec<(String, Option<String>)>,
    /// The files it read outside the registry's sources, placeheld, each
    /// with its digest.
    read: Vec<(String, String)>,
}

/// A directory of [`STAGING`] in which an entry is made, its own while this
/// lives: a lock file beside it is held, which the OS lets go when the
/// process exits or is killed, and [`sweep`] takes what is left then.
pub(crate) struct Staging {
    pub(crate) dir: PathBuf,
    lock: PathBuf,
    _held: File,
}

impl Staging {
    pub(crate) fn new(crates: &Path) -> std::io::Result<Self> {
        let parent = crates.join(STAGING);
        fs::create_dir_all(&parent)?;
        // A process id is used again: the time tells its staging apart.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        let name = format!("{}-{now}", unique_suffix());
        let lock = parent.join(format!("{name}.lock"));
        let held = File::create_new(&lock)?;
        held.lock()?;
        // Made once the lock is held: a directory without its lock held is
        // no one's.
        let dir = parent.join(name);
        fs::create_dir(&dir)?;
        Ok(Self {
            dir,
            lock,
            _held: held,
        })
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        // Renamed away where it was published.
        let _ = fs::remove_dir_all(&self.dir);
        remove(&self.lock);
    }
}

/// How old what no lock speaks for must be before [`sweep`] takes it: a
/// staging directory of a heli that took no lock, or one that is being made
/// this moment.
const LEFTOVER: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Removes from the `.crates/` of `store` what no entry is made of and
/// nothing accounts for: what killed compilations and build-script runs
/// left in [`STAGING`], entries without a record, the lists of keys that
/// have no entry left, and old locks of keys without a list. `gc` and the daemon's eviction call it.
pub fn sweep(store: &Path) {
    let crates = store.join(DIR);
    let old = |path: &Path| {
        modified(path)
            .and_then(|time| time.elapsed().ok())
            .is_some_and(|age| age > LEFTOVER)
    };
    let listed = |dir: &Path| -> Vec<PathBuf> {
        fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path())
                    .collect()
            })
            .unwrap_or_default()
    };
    // Its lock, when no process holds it.
    let free = |lock: &Path| -> Option<File> {
        let file = File::options().write(true).open(lock).ok()?;
        file.try_lock().ok()?;
        Some(file)
    };
    for path in listed(&crates.join(STAGING)) {
        let lock = path.with_extension("lock");
        if path.is_dir() {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let held = lock.is_file().then(|| free(&lock));
            let abandoned = name.starts_with(DISCARDED)
                || match &held {
                    Some(free) => free.is_some(),
                    None => old(&path),
                };
            if abandoned && fs::remove_dir_all(&path).is_ok() {
                remove(&lock);
            }
        } else if !path.with_extension("").is_dir() && old(&path) && free(&path).is_some() {
            remove(&path);
        }
    }
    for outer in listed(&crates) {
        if outer.file_name().is_none_or(|name| name.len() != 2) {
            continue;
        }
        for entry in listed(&outer) {
            // Without its record an entry is never used, listed or evicted.
            // (A `.stale-` one is what an earlier heli moved aside.)
            if entry.is_dir() && !entry.join("meta.json").is_file() && old(&entry)
                || entry
                    .extension()
                    .is_some_and(|extension| extension.to_string_lossy().starts_with(DISCARDED))
            {
                let _ = fs::remove_dir_all(&entry);
            }
        }
    }
    for lists in [VARIANTS, crate::scripts::INDEX] {
        for index in listed(&crates.join(lists)) {
            let gone = || {
                !variants(&crates, &index)
                    .iter()
                    .any(|entry| entry.join("meta.json").is_file())
            };
            let Some(key) = index.file_name() else {
                continue;
            };
            // Under the key's lock: a compilation may be listing an entry.
            if gone() && free(&crates.join(".locks").join(key)).is_some_and(|_held| gone()) {
                remove(&index);
            }
        }
    }
    // The lock of a key that has had no entry for a while. (One who opened
    // it before it went locks a file of its own: two compile the key at
    // once, which publishing allows.)
    for path in listed(&crates.join(".locks")) {
        let listed = path.file_name().is_none_or(|key| {
            [VARIANTS, crate::scripts::INDEX]
                .iter()
                .any(|lists| crates.join(lists).join(key).is_file())
        });
        if !listed
            && old(&path)
            && let Some(_held) = free(&path)
        {
            remove(&path);
        }
    }
}

/// The entries `index` lists, newest last: each is an entry of the shared
/// crates, `<crates>/<2 hex>/<hex>`.
pub(crate) fn variants(crates: &Path, index: &Path) -> Vec<PathBuf> {
    fs::read_to_string(index)
        .unwrap_or_default()
        .lines()
        .filter(|line| line.len() > 2 && line.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(|line| crates.join(&line[..2]).join(&line[2..]))
        .collect()
}

/// Why workspace runs are not published while their worktree is being
/// edited ([`Members::unpublishable`]): expected, so `doctor` does not note
/// them.
pub(crate) const UNPUBLISHABLE: [&str; 2] = [
    "the worktree had uncommitted changes when the run was keyed",
    "the sources changed since the run was keyed",
];

/// Adds a line to the [`LOG`] in `crates`: what was done with the crate or
/// build script of the package `name`, and why. A line that cannot be
/// written is lost.
pub(crate) fn note(crates: &Path, what: &str, name: &str, why: &str) {
    let log = crates.join(LOG);
    let full = || fs::metadata(&log).is_ok_and(|meta| meta.len() >= LOG_LIMIT);
    // Under a lock, and looked at again: of the writers that find it full,
    // one sets it aside, or the next would put the log just begun over
    // `log.1`.
    if full()
        && let Ok(_lock) = lock_key(crates, LOG)
        && full()
    {
        let _ = fs::rename(&log, log.with_extension("1"));
    }
    let now = crate::clock::unix_seconds(std::time::SystemTime::now());
    let why = why.replace(['\n', '\r'], " ");
    let line = format!("{now} {what} {name} {why}\n");
    // One write of a line, appended: lines of concurrent compilers do not
    // mix.
    let _ = fs::create_dir_all(crates).and_then(|()| {
        File::options()
            .create(true)
            .append(true)
            .open(&log)?
            .write_all(line.as_bytes())
    });
}

/// The lock of `key`, held while the returned file is open: one
/// compilation, or one run of a build script, of a key at a time.
pub(crate) fn lock_key(crates: &Path, key: &str) -> std::io::Result<File> {
    let locks = crates.join(".locks");
    fs::create_dir_all(&locks)?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(locks.join(key))?;
    file.lock()?;
    Ok(file)
}

/// Publishes `staging` as the entry of `key` that records `record`, and
/// lists it in `index`.
///
/// A published entry never changes: a reader that has checked one links
/// what it checked, whatever is published meanwhile. So compilations of one
/// key that read different things, which have different records, are
/// entries side by side. Where the entry of this record is there already,
/// it stays, unless its record differs from `record` (its name is that of
/// `record`, so a damaged one, which no hit can read) or `sound` says its
/// files are not whole: that one is moved aside and this one takes its
/// place.
pub(crate) fn publish_variant(
    crates: &Path,
    index: &Path,
    key: &str,
    record: &[u8],
    staging: &Path,
    sound: impl Fn(&Path) -> bool,
) -> std::io::Result<()> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(key.as_bytes());
    hasher.update(record);
    let name = hasher.finalize().to_hex().to_string();
    let entry = crates.join(&name[..2]).join(&name[2..]);
    if let Some(parent) = entry.parent() {
        fs::create_dir_all(parent)?;
    }
    if fs::rename(staging, &entry).is_err() {
        let recorded = fs::read(entry.join("meta.json")).is_ok_and(|kept| kept == record);
        if recorded && sound(&entry) {
            fs::remove_dir_all(staging)?;
        } else {
            discard(crates, &entry)?;
            fs::rename(staging, &entry)?;
        }
    }
    // Listed with the entries still there: eviction takes them, and knows
    // nothing of this list.
    let mut listed: Vec<String> = variants(crates, index)
        .iter()
        .filter(|entry| entry.join("meta.json").is_file())
        .filter_map(|entry| {
            let outer = entry.parent()?.file_name()?.to_str()?;
            Some(format!("{outer}{}", entry.file_name()?.to_str()?))
        })
        .filter(|listed| *listed != name)
        .collect();
    listed.push(name);
    if let Some(parent) = index.parent() {
        fs::create_dir_all(parent)?;
    }
    write_atomic(index, (listed.join("\n") + "\n").as_bytes())
}

/// Moves the broken entry `entry` into the staging directory and deletes it
/// there; what cannot be deleted now [`sweep`] takes.
fn discard(crates: &Path, entry: &Path) -> std::io::Result<()> {
    let staging = crates.join(STAGING);
    fs::create_dir_all(&staging)?;
    let aside = staging.join(format!("{DISCARDED}{}", unique_suffix()));
    fs::rename(entry, &aside)?;
    if let Err(error) = fs::remove_dir_all(&aside) {
        eprintln!(
            "cargo-heli: cannot delete {} yet, `gc` will: {error}",
            aside.display()
        );
    }
    Ok(())
}

/// Whether every file `meta` names exists in `files` with its recorded
/// length: guards against truncated or missing artifacts before linking.
fn intact(files: &Path, meta: &Meta) -> bool {
    let check_sizes = meta.sizes.len() == meta.files.len();
    meta.files.iter().enumerate().all(|(index, name)| {
        fs::metadata(files.join(name))
            .is_ok_and(|stat| stat.is_file() && (!check_sizes || stat.len() == meta.sizes[index]))
    })
}

/// The build directory `out_dir` is in: its ancestor `<store>/<2 hex>/<hex>`.
///
/// cargo 1.100 keeps a unit in `<profile>/build/<package>/<hash>` below it,
/// which has that shape too when the package's name is two hex digits
/// (`cc`): such a directory is the build directory only when no ancestor of
/// it is one (a store may be named `build`).
pub(crate) fn build_dir(out_dir: &Path) -> Option<PathBuf> {
    let hex = |name: Option<&OsStr>, length: Option<usize>| {
        name.and_then(OsStr::to_str).is_some_and(|name| {
            length.is_none_or(|length| name.len() == length)
                && name.len() >= 2
                && name.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
    };
    let found = out_dir.ancestors().find(|dir| {
        hex(dir.file_name(), None)
            && dir.file_name().is_some_and(|name| name.len() > 2)
            && hex(dir.parent().and_then(Path::file_name), Some(2))
    })?;
    // A profile's `build` is never directly in the build directory.
    if let Some(units) = found.parent().and_then(Path::parent)
        && units.file_name() == Some(OsStr::new("build"))
        && let Some(outer) = build_dir(units)
        && units.parent() != Some(outer.as_path())
    {
        return Some(outer);
    }
    Some(found.to_path_buf())
}

/// The time of the entry whose files `names` are in `files`: its oldest
/// file's. cargo does not compare every file a compilation writes (a
/// proc-macro's debug information is written after its library), and the
/// oldest is no later than whichever it does.
fn entry_time(files: &Path, names: &[String]) -> Option<std::time::SystemTime> {
    names
        .iter()
        .filter_map(|name| modified(&files.join(name)))
        .min()
}

/// What a build script printed, as cargo keeps it beside the script's
/// `OUT_DIR` `out`: `output`, or `run/stdout` from cargo 1.100. cargo tells
/// by this file's time whether the script ran after its package was built.
fn script_output(out: &Path) -> Option<PathBuf> {
    let unit = out.parent()?;
    [unit.join("output"), unit.join("run").join("stdout")]
        .into_iter()
        .find(|output| output.is_file())
}

/// The variables a build script's `output` sets for the compiler.
fn rustc_env(output: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(output) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            line.strip_prefix("cargo::rustc-env=")
                .or_else(|| line.strip_prefix("cargo:rustc-env="))
        })
        .filter_map(|assignment| assignment.split_once('=').map(|(name, _)| name.to_owned()))
        .collect()
}

/// Every file under `dir`, by path, with its digest, sorted.
fn tree(dir: &Path) -> Vec<(String, String)> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file()
                && let Some(digest) = digest_of(&path)
            {
                files.push((path.to_string_lossy().into_owned(), digest));
            }
        }
    }
    files.sort();
    files
}

/// The BLAKE3 digest of the file at `path`, in hex.
pub(crate) fn digest_of(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut hasher = blake3::Hasher::new();
    std::io::copy(&mut file, &mut hasher).ok()?;
    Some(hasher.finalize().to_hex().to_string())
}

/// `text` as it appears inside a JSON string.
fn json_escaped(text: &str) -> String {
    let quoted = serde_json::to_string(text).unwrap_or_default();
    quoted
        .strip_prefix('"')
        .and_then(|rest| rest.strip_suffix('"'))
        .unwrap_or_default()
        .to_owned()
}

/// The file name a rustc artifact notification announces
/// (`{"$message_type":"artifact","artifact":"<path>","emit":"metadata"}`).
fn artifact(line: &str) -> Option<OsString> {
    if !line.starts_with('{') || !line.contains("\"artifact\":") {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(line).ok()?;
    let path = value.get("artifact")?.as_str()?;
    Path::new(path).file_name().map(OsStr::to_os_string)
}

/// When the file at `path` was last written.
fn modified(path: &Path) -> Option<std::time::SystemTime> {
    fs::metadata(path).and_then(|meta| meta.modified()).ok()
}

/// The files of the crates `args` hand the compiler (`--extern
/// name=path`).
fn externs(args: &[OsString]) -> Vec<PathBuf> {
    args.windows(2)
        .filter(|pair| pair[0] == "--extern")
        .filter_map(|pair| {
            pair[1]
                .to_str()?
                .split_once('=')
                .map(|(_, path)| PathBuf::from(path))
        })
        .collect()
}

/// Whether `needle`, which is not empty, is in `bytes`.
fn holds(bytes: &[u8], needle: &[u8]) -> bool {
    needle.first().is_some_and(|first| {
        bytes
            .iter()
            .enumerate()
            .any(|(at, byte)| byte == first && bytes[at..].starts_with(needle))
    })
}

/// The files the `-l static=` libraries of `args` may be, in every `-L`
/// directory rustc searches for them, each with its digest. `None` when one
/// is in none of them: the compiler may find it where nothing here looks,
/// so the compilation is not one to share.
fn static_libraries(args: &[OsString]) -> Option<Vec<(String, String)>> {
    // `-l X` and `-lX`.
    let values = |flag: &'static str| {
        args.iter().enumerate().filter_map(move |(at, arg)| {
            let rest = arg.to_str()?.strip_prefix(flag)?;
            if rest.is_empty() {
                args.get(at + 1)?.to_str()
            } else {
                Some(rest)
            }
        })
    };
    let dirs: Vec<&Path> = values("-L")
        .filter_map(|search| match search.split_once('=') {
            Some(("native" | "all", dir)) => Some(dir),
            // Where rustc looks for crates and frameworks.
            Some(("dependency" | "crate" | "framework", _)) => None,
            _ => Some(search),
        })
        .map(Path::new)
        .collect();
    let mut found = Vec::new();
    // `[KIND[:MODIFIERS]=]NAME[:RENAME]`
    for library in values("-l") {
        let Some((kind, name)) = library.split_once('=') else {
            continue;
        };
        let (kind, modifiers) = kind.split_once(':').unwrap_or((kind, ""));
        if kind != "static" {
            continue;
        }
        let files = if modifiers.split(',').any(|one| one == "+verbatim") {
            vec![name.split(':').next()?.to_owned()]
        } else {
            let name = name.split(':').next()?;
            vec![
                format!("lib{name}.a"),
                format!("{name}.lib"),
                format!("lib{name}.lib"),
            ]
        };
        let before = found.len();
        for dir in &dirs {
            for file in &files {
                let path = dir.join(file);
                if path.is_file() {
                    found.push((path.to_string_lossy().into_owned(), digest_of(&path)?));
                }
            }
        }
        if found.len() == before {
            return None;
        }
    }
    Some(found)
}

/// Removes the file at `path`, if there is one: what is written there next
/// never goes through a link into an entry.
fn remove(path: &Path) {
    let _ = fs::remove_file(path);
}

/// Links `to` to the file `from` (a hard link: one copy on the volume), or
/// copies it atomically where the volume has no hard links (or the entry is
/// on another one): sharing saves the space only with links, and works
/// without. Whether it linked.
fn link(from: &Path, to: &Path) -> std::io::Result<bool> {
    if fs::hard_link(from, to).is_ok() {
        return Ok(true);
    }
    copy_atomic(from, to, None).map(|()| false)
}

/// Copies `from` into `to` via a sibling temporary file and rename so a
/// concurrent reader never sees a partially written file, optionally setting
/// its modified time before moving it into place. The copy keeps the source's
/// permissions (a build script's program must stay one that runs), and the
/// standard library makes it a copy-on-write clone where the filesystem can
/// (`copy_file_range`, `fclonefileat`).
fn copy_atomic(from: &Path, to: &Path, time: Option<std::time::SystemTime>) -> std::io::Result<()> {
    let tmp = temp_beside(to);
    let result = fs::copy(from, &tmp).and_then(|_| {
        if let Some(time) = time {
            File::options()
                .write(true)
                .open(&tmp)
                .and_then(|file| file.set_modified(time))?;
        }
        remove(to);
        fs::rename(&tmp, to)
    });
    if result.is_err() {
        remove(&tmp);
    }
    result
}

/// The stdout of `rustc -vV`, cached under `<crates>/.rustc-vV/` by the
/// compiler binary's path, size and modified time so each crate compilation
/// does not pay a full `rustc` process spawn (~50 ms on Windows).
fn rustc_version(crates: &Path, rustc: &Path) -> Option<Vec<u8>> {
    let cache_path = rustc_version_cache_path(crates, rustc);
    if let Some(path) = &cache_path
        && let Ok(cached) = fs::read(path)
        && !cached.is_empty()
    {
        return Some(cached);
    }
    let output = Command::new(rustc).arg("-vV").output().ok()?;
    if !output.status.success() || output.stdout.is_empty() {
        return None;
    }
    if let Some(path) = &cache_path
        && let Some(parent) = path.parent()
        && fs::create_dir_all(parent).is_ok()
    {
        let _ = write_atomic(path, &output.stdout);
    }
    Some(output.stdout)
}

fn rustc_version_cache_path(crates: &Path, rustc: &Path) -> Option<PathBuf> {
    let canonical = fs::canonicalize(rustc).unwrap_or_else(|_| rustc.to_path_buf());
    // rustup's proxy is one file for every toolchain (a link to rustup, on
    // Windows a copy of it): `RUSTUP_TOOLCHAIN` and the directory's
    // override choose, which its path, size and time do not tell. A
    // toolchain's own `bin` holds no rustup.
    let proxy = format!("rustup{}", std::env::consts::EXE_SUFFIX);
    if canonical.with_file_name(proxy).exists() {
        return None;
    }
    let meta = fs::metadata(&canonical).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let mut hasher = blake3::Hasher::new();
    hasher.update(canonical.as_os_str().as_encoded_bytes());
    hasher.update(&meta.len().to_le_bytes());
    hasher.update(&mtime.to_le_bytes());
    Some(
        crates
            .join(".rustc-vV")
            .join(hasher.finalize().to_hex().as_str()),
    )
}

/// Writes `bytes` to `to` via a sibling temporary file and rename.
fn write_atomic(to: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = temp_beside(to);
    let result = fs::write(&tmp, bytes).and_then(|()| {
        remove(to);
        fs::rename(&tmp, to)
    });
    if result.is_err() {
        remove(&tmp);
    }
    result
}

/// A unique temporary file path in `to`'s directory.
fn temp_beside(to: &Path) -> PathBuf {
    let name = to
        .file_name()
        .map_or_else(|| "file".to_owned(), |n| n.to_string_lossy().into_owned());
    to.with_file_name(format!(".heli-tmp-{}-{name}", unique_suffix()))
}

fn unique_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// A make rule's targets and prerequisites, unescaped (`\ ` is a space).
fn split_rule(line: &str) -> Option<(String, Vec<String>)> {
    // A Windows path has a `:` after its drive letter: the rule's `:` is
    // the first one followed by a space or the end.
    let bytes = line.as_bytes();
    let colon = (0..bytes.len())
        .find(|&at| bytes[at] == b':' && (at + 1 == bytes.len() || bytes[at + 1] == b' '))?;
    let (targets, rest) = line.split_at(colon);
    let mut deps = Vec::new();
    let mut current = String::new();
    let mut chars = rest[1..].chars().peekable();
    while let Some(char) = chars.next() {
        match char {
            '\\' if chars.peek() == Some(&' ') => {
                current.push(' ');
                chars.next();
            }
            ' ' => {
                if !current.is_empty() {
                    deps.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(char),
        }
    }
    if !current.is_empty() {
        deps.push(current);
    }
    Some((targets.to_owned(), deps))
}

/// A dep-info value as rustc escapes it (`\n`, `\r`, `\\`).
fn unescape(value: &str) -> String {
    let mut text = String::new();
    let mut chars = value.chars();
    while let Some(char) = chars.next() {
        if char != '\\' {
            text.push(char);
            continue;
        }
        match chars.next() {
            Some('n') => text.push('\n'),
            Some('r') => text.push('\r'),
            Some(other) => text.push(other),
            None => text.push('\\'),
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A kept entry whose record (meta.json) is damaged is replaced by the
    /// next compilation of its key, even with its files whole: a hit cannot
    /// read it, and kept, it would make the key miss until evicted.
    #[test]
    fn an_entry_with_a_damaged_record_is_replaced() {
        let dir = crate::test_tmp::tempdir();
        let crates = dir.path().join(DIR);
        let index = crates.join(VARIANTS).join("key");
        let record = br#"{"files":{}}"#;
        let stage = |name: &str| {
            let staging = dir.path().join(name);
            fs::create_dir_all(&staging).unwrap();
            fs::write(staging.join("meta.json"), record).unwrap();
            staging
        };
        publish_variant(&crates, &index, "key", record, &stage("first"), |_| true).unwrap();
        let [entry] = variants(&crates, &index).try_into().expect("one entry");
        fs::write(entry.join("meta.json"), b"{trunc").unwrap();
        publish_variant(&crates, &index, "key", record, &stage("second"), |_| true).unwrap();
        assert_eq!(fs::read(entry.join("meta.json")).unwrap(), record);
    }

    fn args(text: &[&str]) -> Vec<OsString> {
        text.iter().map(OsString::from).collect()
    }

    #[test]
    fn only_a_capped_crate_in_a_store_is_shared() {
        let registry = if cfg!(windows) {
            r"C:\home\.cargo\registry\src\index.crates.io-1949cf8c6b5b557f"
        } else {
            "/home/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f"
        };
        let package = Path::new(registry).join("memchr-2.8.3");
        let of = |args: &[OsString]| Compilation::of_package(args, package.clone(), None);
        let build = Path::new(if cfg!(windows) {
            r"D:\heli-cache"
        } else {
            "/heli-cache"
        })
        .join("c2")
        .join("bc1f29c69ee791");
        let source = format!("{registry}/memchr-2.8.3/src/lib.rs");
        let out = build.join("debug").join("deps");
        let out = out.to_str().unwrap();
        let shared = args(&[
            "--crate-name",
            "memchr",
            "--edition=2021",
            &source,
            "--crate-type",
            "lib",
            "-C",
            "metadata=71c5b31944af59c8",
            "-C",
            "extra-filename=-2974315c36bbf455",
            "--out-dir",
            out,
            "--cap-lints",
            "allow",
        ]);
        let compilation = of(&shared).expect("shared");
        assert_eq!(compilation.extra, "-2974315c36bbf455");
        assert!(!compilation.check);
        // What `cargo check` asks for: metadata, and nothing to link.
        let mut check = shared.clone();
        check.push(OsString::from("--emit=dep-info,metadata"));
        assert!(of(&check).expect("shared").check);
        for linking in [
            &["--emit=dep-info,metadata,link"][..],
            &["--emit", "dep-info,link"],
            &["--emit=dep-info,metadata,link=/x/libmemchr.rlib"],
        ] {
            let mut args = shared.clone();
            args.extend(linking.iter().map(OsString::from));
            assert!(!of(&args).expect("shared").check, "{linking:?}");
        }
        for checking in [
            &["--emit", "dep-info,metadata"][..],
            &["--emit=dep-info,metadata=/x/libmemchr.rmeta"],
        ] {
            let mut args = shared.clone();
            args.extend(checking.iter().map(OsString::from));
            assert!(of(&args).expect("shared").check, "{checking:?}");
        }
        assert_eq!(compilation.build, build);
        assert_eq!(
            compilation.crates,
            build.parent().unwrap().parent().unwrap().join(DIR)
        );
        assert_eq!(compilation.sources, package);
        // A workspace member: lints not capped. It is shared only in a run
        // that says which workspace and which sources it builds, and then
        // also when compiled incrementally, and so is its build script.
        let mut member = shared.clone();
        member.truncate(member.len() - 2);
        assert!(of(&member).is_err());
        member.extend(args(&["-C", "incremental=/x"]));
        let members = Members {
            root: OsString::from("/work/tree"),
            tree: "0123abcd".to_owned(),
            stamp: None,
        };
        let own = Compilation::of_package(&member, package.clone(), Some(members.clone()))
            .expect("shared");
        assert_eq!(own.local, Some(members.clone()));
        assert_eq!(
            own.placed(&own.placeheld("/work/tree/crates/a/src/lib.rs")),
            "/work/tree/crates/a/src/lib.rs"
        );
        assert!(!own.placeheld("/work/tree/crates/a").contains("/work/tree"));
        // A crate that is not local is none of the run's own.
        let capped = Compilation::of_package(&shared, package.clone(), Some(members.clone()));
        assert_eq!(capped.expect("shared").local, None);
        let mut script = member.clone();
        script[1] = OsString::from("build_script_build");
        let kind = script.iter().position(|arg| arg == "--crate-type").unwrap();
        script[kind + 1] = OsString::from("bin");
        let script =
            Compilation::of_package(&script, package.clone(), Some(members)).expect("shared");
        assert!(script.script && script.local.is_some());
        // Incremental.
        let mut incremental = shared.clone();
        incremental.extend(args(&["-C", "incremental=/x"]));
        assert!(of(&incremental).is_err());
        // A build directory outside a store.
        let mut outside = shared.clone();
        let at = outside.iter().position(|arg| arg == "--out-dir").unwrap();
        outside[at + 1] = OsString::from("/work/target/debug/deps");
        assert!(of(&outside).is_err());
        // A crate root outside its package.
        assert!(Compilation::of_package(&shared, build.join("elsewhere"), None).is_err());
    }

    /// What cargo and build scripts ask rustc about, rather than compile, is
    /// neither counted nor logged; a workspace's own crate is.
    #[test]
    fn a_probe_is_not_a_compilation_that_was_refused() {
        let dir = crate::test_tmp::tempdir();
        let store = dir.path().join("store");
        let out = store
            .join("c2/bc1f29c69ee791/debug/build/num-traits-0123456789abcdef/out")
            .into_os_string();
        let out = out.to_str().expect("UTF-8");
        let log = store.join(DIR).join(LOG);
        for probe in [
            &["-vV"][..],
            &[
                "-",
                "--crate-name",
                "___",
                "--print=file-names",
                "--out-dir",
                out,
            ],
            &["--crate-name", "___", "--print", "cfg", "--out-dir", out],
            // autocfg's, from a build script, with the source on stdin.
            &[
                "--crate-name",
                "autocfg_1f4e_0",
                "--crate-type=lib",
                "--out-dir",
                out,
                "--emit=llvm-ir",
                "-",
            ],
        ] {
            refused(&args(probe), "local crate");
            assert!(!log.exists(), "{probe:?}");
        }
        let member = ["--crate-name", "app", "src/lib.rs", "--out-dir", out];
        refused(&args(&member), "local crate");
        let logged = fs::read_to_string(&log).expect("a log");
        assert!(logged.ends_with(" pass app local crate\n"), "{logged}");
    }

    /// Wrappers that find the log full at once set it aside once: the second
    /// does not replace `log.1` with the log the first began.
    #[test]
    fn a_full_log_is_set_aside_once() {
        let dir = crate::test_tmp::tempdir();
        let crates = dir.path().join(DIR);
        fs::create_dir_all(&crates).expect("a directory");
        let log = crates.join(LOG);
        for round in 0..200 {
            File::create(&log)
                .and_then(|file| file.set_len(LOG_LIMIT))
                .expect("a full log");
            let start = std::sync::Barrier::new(32);
            std::thread::scope(|scope| {
                for _ in 0..32 {
                    scope.spawn(|| {
                        start.wait();
                        note(&crates, "hit", "a", "");
                    });
                }
            });
            let set_aside = fs::metadata(log.with_extension("1")).expect("log.1").len();
            assert!(set_aside >= LOG_LIMIT, "round {round}: {set_aside}");
        }
    }

    /// The store's build directory `D:\heli-cache\c2\bc1f29c69ee791`, or its
    /// Unix spelling.
    fn store_build_dir() -> PathBuf {
        Path::new(if cfg!(windows) {
            r"D:\heli-cache"
        } else {
            "/heli-cache"
        })
        .join("c2")
        .join("bc1f29c69ee791")
    }

    /// cargo 1.100 keeps each unit in `<profile>/build/<package>/<hash>/out`:
    /// the directory of a package named with two hex digits (`cc`) has the
    /// shape of a build directory, and is not one.
    #[test]
    fn a_unit_directory_of_a_two_hex_digit_package_is_not_the_build_directory() {
        let build = store_build_dir();
        let unit = build.join("debug").join("build");
        for package in ["cc", "memchr"] {
            let out = unit.join(package).join("a65c9359e7f3216b").join("out");
            assert_eq!(build_dir(&out), Some(build.clone()), "{package}");
        }
        // A run of the package's build script, and a cross build.
        let run = unit.join("cc").join("db11ca2a35429a5a").join("out");
        assert_eq!(build_dir(&run), Some(build.clone()));
        let cross = build
            .join("aarch64-apple-ios")
            .join("debug")
            .join("build")
            .join("cc")
            .join("a65c9359e7f3216b")
            .join("out");
        assert_eq!(build_dir(&cross), Some(build.clone()));
        // A store may itself be named `build`.
        let named = Path::new(if cfg!(windows) { r"D:\build" } else { "/build" })
            .join("c2")
            .join("bc1f29c69ee791");
        assert_eq!(
            build_dir(&named.join("debug").join("deps")),
            Some(named.clone())
        );
        assert_eq!(
            build_dir(
                &named
                    .join("debug")
                    .join("build")
                    .join("cc")
                    .join("a65c9359e7f3216b")
                    .join("out")
            ),
            Some(named)
        );
        // Nor is a store named `build` a profile's `build`, whatever is
        // above it.
        let nested = Path::new(if cfg!(windows) { r"D:\ab" } else { "/ab" })
            .join("cdef")
            .join("build")
            .join("c2")
            .join("bc1f29c69ee791");
        assert_eq!(
            build_dir(&nested.join("debug").join("deps")),
            Some(nested.clone())
        );
        // Outside a store there is none, whatever the package.
        let outside = Path::new(if cfg!(windows) {
            r"D:\work\target"
        } else {
            "/work/target"
        })
        .join("debug")
        .join("build");
        assert_eq!(
            build_dir(&outside.join("memchr").join("a65c9359e7f3216b").join("out")),
            None
        );
    }

    /// A `-l static=` library is bundled into the rlib, and rustc's
    /// dep-info does not name it: its content is part of the key, and a
    /// compilation whose library is not found is not shared.
    #[test]
    fn a_static_native_library_is_part_of_the_key() {
        let dir = crate::test_tmp::tempdir();
        let libs = dir.path().join("libs");
        fs::create_dir_all(&libs).unwrap();
        let sources = dir.path().join("pkg");
        let compilation = Compilation {
            crate_name: "pkg".to_owned(),
            extra: String::new(),
            check: false,
            script: false,
            out_dir: dir.path().join("out"),
            build: dir.path().join("c2").join("bc1f29c69ee791"),
            crates: dir.path().join(".crates"),
            sources,
            local: None,
        };
        let search = format!("native={}", libs.display());
        for (link, file) in [
            ("static=foo", "libfoo.a"),
            ("static:+whole-archive=foo", "foo.lib"),
            ("static:+verbatim=odd.name", "odd.name"),
        ] {
            let args = args(&["-L", &search, "-l", link]);
            let rustc = Path::new("rustc");
            assert_eq!(compilation.key(rustc, &args), None, "{link}: no library");
            fs::write(libs.join(file), "one").unwrap();
            let first = compilation.key(rustc, &args).expect("a key");
            assert_eq!(compilation.key(rustc, &args), Some(first.clone()));
            fs::write(libs.join(file), "two").unwrap();
            assert_ne!(compilation.key(rustc, &args), Some(first), "{link}");
            fs::remove_file(libs.join(file)).unwrap();
        }
        // A library linked dynamically is not part of what is written.
        let dynamic = args(&["-l", "dylib=absent"]);
        assert!(compilation.key(Path::new("rustc"), &dynamic).is_some());
    }

    /// rustc's JSON messages double a path's `\`, and its dep-info writes a
    /// space in one as `\ `: what an entry records names no build directory
    /// or workspace in either spelling, and a hit names its own.
    #[test]
    fn escaped_paths_are_placeheld_too() {
        let root = |name: &str| {
            PathBuf::from(if cfg!(windows) {
                format!(r"D:\a store\{name}")
            } else {
                format!("/a store/{name}")
            })
        };
        let compilation = |name: &str| Compilation {
            crate_name: "pkg".to_owned(),
            extra: String::new(),
            check: false,
            script: false,
            out_dir: root(name).join("out"),
            build: root(name).join("build"),
            crates: root(name).join(".crates"),
            sources: root(name).join("pkg"),
            local: Some(Members {
                root: root(name).join("tree").into_os_string(),
                tree: String::new(),
                stamp: None,
            }),
        };
        let printed = |name: &str| {
            [root(name).join("build"), root(name).join("tree")]
                .map(|path| {
                    let path = path.join("x.rs").display().to_string();
                    format!(
                        "{path}\n{{\"file\":{}}}\n{}:\n",
                        serde_json::to_string(&path).unwrap(),
                        path.replace(' ', "\\ "),
                    )
                })
                .concat()
        };
        let held = compilation("first").placeheld(&printed("first"));
        assert!(!held.contains("first"), "{held}");
        assert_eq!(compilation("second").placed(&held), printed("second"));
    }

    /// cargo 1.100 names a build script's files for the crate alone
    /// (`build_script_build.exe`): it passes no `-C extra-filename`.
    #[test]
    fn a_build_script_without_an_extra_filename_is_shared() {
        let registry = if cfg!(windows) {
            r"C:\home\.cargo\registry\src\index.crates.io-1949cf8c6b5b557f"
        } else {
            "/home/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f"
        };
        let package = Path::new(registry).join("httparse-1.10.1");
        let build = store_build_dir();
        let out = build
            .join("debug")
            .join("build")
            .join("httparse")
            .join("88f2dad56c823bd1")
            .join("out");
        let script = args(&[
            "--crate-name",
            "build_script_build",
            "--edition=2018",
            package.join("build.rs").to_str().unwrap(),
            "--crate-type",
            "bin",
            "-C",
            "metadata=4413da8846140038",
            "--out-dir",
            out.to_str().unwrap(),
            "--cap-lints",
            "allow",
        ]);
        let compilation = Compilation::of_package(&script, package, None).expect("shared");
        assert_eq!(compilation.crate_name, "build_script_build");
        assert_eq!(compilation.extra, "");
        assert_eq!(compilation.build, build);
        assert_eq!(compilation.out_dir, out);
    }

    #[test]
    fn dep_info_rules_split_on_the_rules_colon() {
        let (target, deps) =
            split_rule(r"C:\b\deps\x.d: C:\reg\x\src\lib.rs C:\b\out\gen\ file.rs").unwrap();
        assert_eq!(target, r"C:\b\deps\x.d");
        assert_eq!(deps, [r"C:\reg\x\src\lib.rs", r"C:\b\out\gen file.rs"]);
        assert_eq!(split_rule("/a/x.d:").unwrap().1, Vec::<String>::new());
    }

    #[test]
    fn outputs_are_named_for_the_crate_and_its_hash() {
        let dir = crate::test_tmp::tempdir();
        for name in [
            "libtokio-0123abcd.rlib",
            "libtokio-0123abcd.rmeta",
            "tokio-0123abcd.d",
            "libtokio-0123abcdef.rlib",
            "libtokio_util-0123abcd.rlib",
        ] {
            fs::write(dir.path().join(name), "").unwrap();
        }
        let compilation = Compilation {
            crate_name: "tokio".to_owned(),
            extra: "-0123abcd".to_owned(),
            check: false,
            script: false,
            out_dir: dir.path().to_path_buf(),
            build: dir.path().to_path_buf(),
            crates: dir.path().to_path_buf(),
            sources: dir.path().to_path_buf(),
            local: None,
        };
        assert_eq!(
            compilation.outputs(dir.path()),
            [
                OsString::from("libtokio-0123abcd.rlib"),
                OsString::from("libtokio-0123abcd.rmeta"),
                OsString::from("tokio-0123abcd.d"),
            ]
        );
    }

    /// A crate's own name may start with `lib` (`libc`): its dep-info is
    /// `libc-<hash>.d`, its library `liblibc-<hash>.rlib`.
    #[test]
    fn outputs_of_a_crate_named_lib_include_its_dep_info() {
        let dir = crate::test_tmp::tempdir();
        for name in [
            "libc-0123abcd.d",
            "liblibc-0123abcd.rlib",
            "liblibc-0123abcd.rmeta",
            "libc-89abcdef.d",
            "libcfg_if-0123abcd.rmeta",
        ] {
            fs::write(dir.path().join(name), "").unwrap();
        }
        let compilation = Compilation {
            crate_name: "libc".to_owned(),
            extra: "-0123abcd".to_owned(),
            check: false,
            script: false,
            out_dir: dir.path().to_path_buf(),
            build: dir.path().to_path_buf(),
            crates: dir.path().to_path_buf(),
            sources: dir.path().to_path_buf(),
            local: None,
        };
        assert_eq!(
            compilation.outputs(dir.path()),
            [
                OsString::from("libc-0123abcd.d"),
                OsString::from("liblibc-0123abcd.rlib"),
                OsString::from("liblibc-0123abcd.rmeta"),
            ]
        );
    }

    #[test]
    fn an_entrys_time_is_its_oldest_files() {
        let dir = crate::test_tmp::tempdir();
        let now = std::time::SystemTime::now();
        let earlier = now - std::time::Duration::from_secs(60);
        let names = [
            "rustversion-0123abcd.pdb".to_owned(),
            "rustversion-0123abcd.dll".to_owned(),
        ];
        for (name, time) in names.iter().zip([now, earlier]) {
            let path = dir.path().join(name);
            fs::write(&path, "").unwrap();
            File::options()
                .write(true)
                .open(&path)
                .and_then(|file| file.set_modified(time))
                .unwrap();
        }
        assert_eq!(
            entry_time(dir.path(), &names),
            modified(&dir.path().join(&names[1]))
        );
        assert_eq!(entry_time(dir.path(), &[]), None);
    }

    #[test]
    fn a_build_scripts_output_is_found_in_either_layout() {
        let dir = crate::test_tmp::tempdir();
        // Before cargo 1.100: `<package>-<hash>/{out,output}`.
        let old = dir.path().join("serde-0123abcd");
        fs::create_dir_all(old.join("out")).unwrap();
        assert_eq!(script_output(&old.join("out")), None);
        fs::write(old.join("output"), "cargo::rustc-env=A=1\n").unwrap();
        assert_eq!(script_output(&old.join("out")), Some(old.join("output")));
        // From cargo 1.100: `<package>/<hash>/{out,run/stdout}`.
        let new = dir.path().join("serde").join("0123abcd");
        fs::create_dir_all(new.join("out")).unwrap();
        fs::create_dir_all(new.join("run")).unwrap();
        assert_eq!(script_output(&new.join("out")), None);
        fs::write(new.join("run").join("stdout"), "cargo::rustc-env=B=2\n").unwrap();
        let found = script_output(&new.join("out")).expect("the output");
        assert_eq!(found, new.join("run").join("stdout"));
        assert_eq!(rustc_env(&found), ["B"]);
    }

    #[test]
    fn outputs_without_an_extra_filename_are_named_for_the_crate_alone() {
        let dir = crate::test_tmp::tempdir();
        for name in [
            "build_script_build.d",
            "build_script_build.exe",
            "build_script_build.pdb",
            "build_script_build",
            "build_script_build-0123abcd.exe",
            "build_script_builder.exe",
            "build-script-build.exe",
        ] {
            fs::write(dir.path().join(name), "").unwrap();
        }
        let compilation = Compilation {
            crate_name: "build_script_build".to_owned(),
            extra: String::new(),
            check: false,
            script: false,
            out_dir: dir.path().to_path_buf(),
            build: dir.path().to_path_buf(),
            crates: dir.path().to_path_buf(),
            sources: dir.path().to_path_buf(),
            local: None,
        };
        assert_eq!(
            compilation.outputs(dir.path()),
            [
                OsString::from("build_script_build"),
                OsString::from("build_script_build.d"),
                OsString::from("build_script_build.exe"),
                OsString::from("build_script_build.pdb"),
            ]
        );
    }

    #[test]
    fn unlink_shared_outputs_breaks_hard_links_before_plain_compile() {
        let dir = crate::test_tmp::tempdir();
        let entry = dir.path().join("entry");
        let out = dir.path().join("out");
        fs::create_dir_all(&entry).unwrap();
        fs::create_dir_all(&out).unwrap();
        let cached = entry.join("libfoo-1234.rlib");
        fs::write(&cached, b"original-bytes").unwrap();
        let linked = out.join("libfoo-1234.rlib");
        fs::hard_link(&cached, &linked).unwrap();
        let other = out.join("libbar-5678.rlib");
        fs::write(&other, b"untouched").unwrap();
        assert_eq!(links(&cached), Some(2));

        let args: Vec<OsString> = [
            "--crate-name",
            "foo",
            "-C",
            "extra-filename=-1234",
            "--out-dir",
            out.to_str().unwrap(),
        ]
        .into_iter()
        .map(OsString::from)
        .collect();
        unlink_shared_outputs(&args);

        assert!(!linked.exists(), "hard-linked output must be unlinked");
        assert_eq!(links(&cached), Some(1), "shared entry stays intact");
        assert_eq!(fs::read(&cached).unwrap(), b"original-bytes");
        assert!(other.exists(), "unrelated crate output stays");
    }

    /// Without its key's lock nothing is replayed: a hit that is then
    /// compiled over hands cargo every message twice.
    #[test]
    fn nothing_is_replayed_without_the_keys_lock() {
        let dir = crate::test_tmp::tempdir();
        let out_dir = dir.path().join("out");
        let crates = dir.path().join(".crates");
        let entry = crates.join("ab").join("cd");
        fs::create_dir_all(entry.join("files")).unwrap();
        fs::create_dir_all(&out_dir).unwrap();
        fs::write(entry.join("files").join("libpkg.rlib"), b"rlib").unwrap();
        let meta = Meta {
            schema: SCHEMA,
            crate_name: "pkg".to_owned(),
            files: vec!["libpkg.rlib".to_owned()],
            sizes: vec![4],
            dep_info: None,
            messages: Vec::new(),
            env: Vec::new(),
            read: Vec::new(),
        };
        fs::write(entry.join("meta.json"), serde_json::to_vec(&meta).unwrap()).unwrap();
        let index = crates.join(VARIANTS).join("key");
        fs::create_dir_all(index.parent().unwrap()).unwrap();
        fs::write(&index, "abcd\n").unwrap();
        let compilation = Compilation {
            crate_name: "pkg".to_owned(),
            extra: String::new(),
            check: false,
            script: false,
            out_dir: out_dir.clone(),
            build: dir.path().join("c2").join("bc1f29c69ee791"),
            crates: crates.clone(),
            sources: dir.path().join("pkg"),
            local: None,
        };
        // A file where the locks' directory belongs: no lock can be taken.
        fs::write(crates.join(".locks"), b"").unwrap();
        let lock = lock_key(&crates, "key");
        assert!(lock.is_err());

        let why = compilation
            .locked_hit(&lock, &index, &[])
            .expect_err("replayed without the lock");

        assert!(why.starts_with("no lock for its key: "), "{why}");
        assert!(!out_dir.join("libpkg.rlib").exists(), "outputs were placed");
        assert!(!entry.join("used").exists(), "the entry was used");
    }

    /// A build script's program that is copied, not linked, must still run.
    #[cfg(unix)]
    #[test]
    fn a_copy_of_a_program_can_still_be_run() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::test_tmp::tempdir();
        let program = dir.path().join("program");
        fs::write(&program, b"#!/bin/sh\n").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        for (name, time) in [
            ("copy", None),
            ("dated", Some(std::time::SystemTime::UNIX_EPOCH)),
        ] {
            let copy = dir.path().join(name);
            copy_atomic(&program, &copy, time).unwrap();
            let mode = fs::metadata(&copy).unwrap().permissions().mode();
            assert_eq!(mode & 0o111, 0o111, "{name}: {mode:o}");
        }
    }

    #[test]
    fn intact_rejects_truncated_entry_file() {
        let dir = crate::test_tmp::tempdir();
        let file = dir.path().join("libfoo.rlib");
        fs::write(&file, b"1234567890").unwrap();
        let mut meta = Meta {
            schema: SCHEMA,
            crate_name: "foo".to_owned(),
            files: vec!["libfoo.rlib".to_owned()],
            sizes: vec![10],
            dep_info: None,
            messages: Vec::new(),
            env: Vec::new(),
            read: Vec::new(),
        };
        assert!(intact(dir.path(), &meta));
        fs::write(&file, b"123").unwrap();
        assert!(!intact(dir.path(), &meta));
        // Legacy entries without recorded sizes remain accepted if present.
        meta.sizes.clear();
        assert!(intact(dir.path(), &meta));
    }

    #[test]
    fn rustc_version_is_cached_on_disk() {
        let dir = crate::test_tmp::tempdir();
        let crates = dir.path().join(".crates");
        // Resolve the real rustc binary path (cargo always passes an absolute path).
        let sysroot = Command::new("rustc")
            .args(["--print", "sysroot"])
            .output()
            .expect("rustc --print sysroot");
        let rustc = PathBuf::from(std::str::from_utf8(&sysroot.stdout).unwrap().trim())
            .join("bin")
            .join(format!("rustc{}", std::env::consts::EXE_SUFFIX));
        let first = rustc_version(&crates, &rustc).expect("first rustc -vV");
        assert!(
            std::str::from_utf8(&first)
                .unwrap_or("")
                .starts_with("rustc ")
        );
        let cache_file = rustc_version_cache_path(&crates, &rustc).expect("cache path");
        assert!(cache_file.is_file(), "version cache file should be written");
        // What the cache holds is what is answered: rustc is not asked.
        fs::write(&cache_file, "rustc cached").unwrap();
        let second = rustc_version(&crates, &rustc).expect("cached rustc -vV");
        assert_eq!(second, b"rustc cached");
    }

    /// The `rustc` beside `rustup` is rustup itself under another name:
    /// which toolchain it runs is not told by the file, so nothing is
    /// cached for it.
    #[test]
    fn a_rustup_proxy_is_not_cached() {
        let dir = crate::test_tmp::tempdir();
        let suffix = std::env::consts::EXE_SUFFIX;
        let rustc = dir.path().join(format!("rustc{suffix}"));
        fs::write(&rustc, "proxy").unwrap();
        let crates = dir.path().join(".crates");
        assert!(rustc_version_cache_path(&crates, &rustc).is_some());
        fs::write(dir.path().join(format!("rustup{suffix}")), "rustup").unwrap();
        assert_eq!(rustc_version_cache_path(&crates, &rustc), None);
    }

    #[test]
    fn a_link_slot_is_waited_for_and_its_holder_named() {
        let dir = crate::test_tmp::tempdir();
        let none = |_: &[String]| panic!("the slot is free");
        let held = acquire_link_slot(dir.path(), 1, "first (pid 1)", PATIENCE, none).unwrap();
        let (told, holders) = std::sync::mpsc::channel();
        let path = dir.path().to_path_buf();
        let second = std::thread::spawn(move || {
            let waiting = |holders: &[String]| told.send(holders.to_vec()).unwrap();
            acquire_link_slot(
                &path,
                1,
                "second (pid 2)",
                std::time::Duration::ZERO,
                waiting,
            )
            .map(drop)
        });
        let patience = std::time::Duration::from_secs(30);
        assert_eq!(holders.recv_timeout(patience).unwrap(), ["first (pid 1)"]);
        assert!(!second.is_finished(), "one slot was held twice");
        drop(held);
        second.join().unwrap().unwrap();
    }

    #[test]
    fn a_crate_file_that_could_not_be_mapped_is_not_reported_as_damaged() {
        let stderr = br#"{"code":{"code":"E0786"},"children":[{"message":"failed to mmap file: The paging file is too small for this operation to complete. (os error 1455)"}]}"#;
        assert!(names_damage(stderr));
        let report = failure_report(&args(&[]), Signs::of(stderr));
        assert!(report.contains("ran out of "), "{report}");
        assert!(!report.contains("report this"), "{report}");
        for torn in [
            &b"error[E0786]: invalid metadata"[..],
            // rustc drops the operating system's error: the file may be torn.
            b"error[E0786]: failed to mmap rmeta metadata: 'liba.rmeta'",
            b"error[E0786]: invalid metadata\nmemory allocation of 8192 bytes failed",
        ] {
            let torn = failure_report(&args(&[]), Signs::of(torn));
            assert!(torn.contains("report this"), "{torn}");
        }
    }

    #[test]
    fn a_damaged_crate_file_is_reported_with_its_size_and_links() {
        assert!(names_damage(br#"{"code":{"code":"E0786"}}"#));
        assert!(names_damage(
            b"error: only metadata stub found for `rlib` dependency"
        ));
        assert!(!names_damage(b"error[E0308]: mismatched types"));
        let dir = crate::test_tmp::tempdir();
        let rlib = dir.path().join("libfoo.rlib");
        fs::write(&rlib, "stub").unwrap();
        let extern_foo = format!("foo={}", rlib.display());
        let report = damage_report(&args(&["--extern", &extern_foo]));
        assert!(
            report.contains("libfoo.rlib: 4 bytes, 1 link(s)"),
            "{report}"
        );
    }

    #[test]
    fn is_heavy_link_distinguishes_binaries_and_tests_from_checks_and_rlibs() {
        let args = |items: &[&str]| items.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(is_heavy_link(&args(&[
            "--crate-type",
            "bin",
            "--emit=dep-info,link"
        ])));
        assert!(is_heavy_link(&args(&["--test", "--emit=dep-info,link"])));
        assert!(is_heavy_link(&args(&["--crate-type", "proc-macro"])));
        assert!(!is_heavy_link(&args(&[
            "-",
            "--crate-type",
            "bin",
            "--print=file-names"
        ])));
        assert!(!is_heavy_link(&args(&[
            "--crate-type",
            "lib",
            "--emit=dep-info,metadata,link"
        ])));
        assert!(!is_heavy_link(&args(&[
            "--crate-type",
            "bin",
            "--emit=dep-info,metadata"
        ])));
    }
}
