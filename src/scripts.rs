//! Shared build-script runs (docs/build-store.md#shared-build-scripts): the
//! build script of a registry dependency run once per store, however many
//! worktrees build it.
//!
//! cargo runs a build script itself, so no `RUSTC_WRAPPER` sees the run.
//! heli stands in for the script's program instead: where it shares the
//! program's compilation (`crate::crates`) and `[store] shared_scripts` is
//! on, it leaves the program beside the place cargo expects it
//! (`heli-build-script`) and puts itself there. cargo then runs heli, with
//! everything it gives a build script, and heli:
//!
//! - **keys** the run by a digest of the program, its arguments, and what
//!   cargo tells a build script (`TARGET`, `PROFILE`, `CARGO_FEATURE_*`,
//!   `CARGO_CFG_*`, `DEP_*`, …), with the build directory's path replaced
//!   by a placeholder;
//! - on a **miss** runs the program, passes on what it prints, and keeps
//!   the run: what it printed, a copy of its `OUT_DIR`, the value of each
//!   variable it named (`rerun-if-env-changed`), and the digest of each
//!   file it named (`rerun-if-changed`) outside its package. A text file
//!   that names `OUT_DIR` or the build directory is kept with a
//!   placeholder in its place;
//! - on a **hit** (a kept run whose variables and files are as recorded)
//!   copies that `OUT_DIR` into this one, with this build directory in
//!   place of the placeholder, and prints what the program printed.
//!
//! This reuses a run where cargo itself would have found it fresh had it
//! happened in this build directory: cargo reruns a script for the
//! variables and files it names, and for nothing else. What a script reads
//! without naming it (`PATH`, a compiler found there, a variable of the
//! workspace's own `[env]`) is not watched by cargo either; but cargo
//! runs the script once in every build directory, and heli once for all
//! of them, so such a script gets the first worktree's answer everywhere.
//! What a script writes outside `OUT_DIR` is not replayed.
//!
//! A run is not kept when the program fails, when it names a directory to
//! watch outside its package, when its `OUT_DIR` holds a link, or more
//! than [`LIMIT`] bytes. A file that is not text is restored as it is: an
//! object file's debug information may name the build directory it was
//! compiled in.
//!
//! A restored `OUT_DIR` is not one the program built: before the program
//! runs there again, heli empties it. Outside a run that set [`VAR`], the
//! stand-in only runs the program.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

use crate::crates;
use crate::sharing::{self, Decision};

/// Set, to `1`, in the environment of a run whose build scripts heli stands
/// in for (`[store] shared_scripts`).
pub const VAR: &str = "HELI_SHARED_SCRIPTS";

/// The build script's own program, beside the one cargo runs.
const PROGRAM: &str = "heli-build-script";

/// Marks, beside it, the program of a script of one of the workspace's own
/// packages.
const OWN: &str = "heli-build-script-own";

/// Marks an `OUT_DIR` heli restored, beside it.
const RESTORED: &str = ".heli-restored";

/// The placeholders for the spellings of a path a program may write: as
/// cargo gave it, with `\` between its components, with `/` between them,
/// and the first two with each `\` doubled (a string literal). No
/// placeholder holds another.
const SPELLINGS: [&str; 5] = ["", "-native", "-slashed", "-escaped", "-native-escaped"];

/// The directory, in the store's `.crates/`, of the lists of the kept runs
/// of each key.
pub const INDEX: &str = ".scripts";

/// The version of a kept run's layout and key. 2: the key is a BLAKE3
/// digest, and the record lists the run's files.
const SCHEMA: u32 = 2;

/// An `OUT_DIR` larger than this is not kept.
const LIMIT: u64 = 1 << 30;

/// A file larger than this is taken for one that is not text.
const TEXT_LIMIT: u64 = 16 << 20;

/// Whether the runs of this process's cargo are shared.
pub fn enabled() -> bool {
    std::env::var_os(VAR).is_some_and(|value| value == "1")
}

/// Where the build script's own program is, in the directory `dir` cargo
/// runs it from.
pub fn program(dir: &Path) -> PathBuf {
    dir.join(format!("{PROGRAM}{}", std::env::consts::EXE_SUFFIX))
}

/// Records beside the program in `dir` whether its package is one of the
/// workspace's own: cargo tells the script nothing of that, and heli stays
/// in its place after the setting that shares such packages is gone.
pub fn mark_own(dir: &Path, own: bool) -> std::io::Result<()> {
    let marker = dir.join(OWN);
    if own {
        File::create(marker).map(drop)
    } else if marker.is_file() {
        fs::remove_file(marker)
    } else {
        Ok(())
    }
}

/// The build script's own program, when this process stands in for one: it
/// is named as rustc and cargo name a build script's program
/// (`build_script_build`, `build-script-build`).
pub fn standing_in() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let stem = exe.file_stem()?.to_str()?;
    let named = stem.starts_with("build_script_") || stem.starts_with("build-script-");
    named.then_some(program(exe.parent()?))
}

/// What the kept run `entry` holds besides its record: the bytes deleting
/// it frees.
pub fn held(entry: &Path) -> u64 {
    let mut bytes: u64 = ["stdout", "stderr"]
        .iter()
        .map(|name| fs::metadata(entry.join(name)).map_or(0, |meta| meta.len()))
        .sum();
    let mut pending = vec![entry.join("out")];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => pending.push(entry.path()),
                Ok(kind) if kind.is_file() => {
                    bytes += entry.metadata().map_or(0, |meta| meta.len());
                }
                _ => {}
            }
        }
    }
    bytes
}

/// Runs the build script `program` this process stands in for, or replays
/// a kept run; exits with its status.
pub fn main(program: PathBuf) -> ! {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let code = match Run::here(&program) {
        Some(run) => run.run(&args),
        None => {
            // The program runs in an `OUT_DIR` of its own making.
            if let Some(out) = std::env::var_os("OUT_DIR") {
                forget_restored(Path::new(&out));
            }
            plain(&program, &args)
        }
    };
    std::process::exit(code)
}

/// Runs the program as cargo asked; its exit code.
fn plain(program: &Path, args: &[OsString]) -> i32 {
    match Command::new(program).args(args).status() {
        Ok(status) => status.code().unwrap_or(1),
        Err(error) => {
            eprintln!("cargo-heli: cannot run {}: {error}", program.display());
            1
        }
    }
}

/// A run of a build script in a build directory of a store.
struct Run {
    program: PathBuf,
    /// The script's `OUT_DIR`.
    out: PathBuf,
    /// The build directory: `<store>/<2 hex>/<hex>`.
    build: PathBuf,
    /// The store's `.crates/`.
    crates: PathBuf,
    /// The script's package (`CARGO_MANIFEST_DIR`): immutable sources,
    /// unless the package is one of the workspace's own.
    package: PathBuf,
    /// The workspace and the state of its sources, for the script of one
    /// of the workspace's own packages: its runs are shared between
    /// worktrees whose sources are the same (`crates::Compilation`).
    local: Option<crates::Members>,
}

/// What a kept run records.
#[derive(Serialize, Deserialize)]
struct Meta {
    schema: u32,
    /// The package whose build script ran, for `gc`'s listing.
    crate_name: String,
    /// The variables the script named, with their values (`None`: unset).
    env: Vec<(String, Option<String>)>,
    /// The files it named outside its package, each with its digest, or
    /// `None` for one that was not there; paths in the build directory
    /// hold the placeholder.
    read: Vec<(String, Option<String>)>,
    /// The files in `out/` kept with the placeholder, `/` between the
    /// components of their paths.
    rewritten: Vec<String>,
    /// Every file of the entry but its record and `used`, `/` between the
    /// components of its path, with its length.
    files: Vec<(String, u64)>,
}

/// Whether every file `meta` lists is in `entry` with its recorded length:
/// half a kept run would be replayed as if it were all of it.
fn whole(entry: &Path, meta: &Meta) -> bool {
    meta.files.iter().all(|(name, length)| {
        fs::metadata(entry.join(name)).is_ok_and(|file| file.is_file() && file.len() == *length)
    })
}

impl Run {
    /// The run this process is asked for, when it is one heli shares.
    fn here(program: &Path) -> Option<Self> {
        if !enabled() || !program.is_file() {
            return None;
        }
        let out = PathBuf::from(std::env::var_os("OUT_DIR")?);
        let build = crates::build_dir(&out)?;
        let crates = build.parent()?.parent()?.join(crates::DIR);
        let package = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR")?);
        let local = crates::Members::of_package(&package);
        // One of the workspace's own, and nothing says what state its
        // sources are in: there is nothing to share its runs by.
        if local.is_none() && program.with_file_name(OWN).is_file() {
            return None;
        }
        Some(Self {
            program: program.to_path_buf(),
            out,
            build,
            crates,
            package,
            local,
        })
    }

    /// Replays a kept run, or runs the program and keeps the run; the exit
    /// code.
    fn run(&self, args: &[OsString]) -> i32 {
        let key = match self.key(args) {
            Ok(key) => key,
            Err(why) => {
                self.note("script-unshared", &why);
                sharing::record(Decision::Ran);
                forget_restored(&self.out);
                return plain(&self.program, args);
            }
        };
        if self.hit(&key).is_ok() {
            return 0;
        }
        // One run of a key at a time: a second waits, then replays it.
        let lock = crates::lock_key(&self.crates, &key);
        let missed = match &lock {
            Ok(_) => match self.hit(&key) {
                Ok(()) => return 0,
                Err(why) => why,
            },
            Err(error) => format!("no lock for its key: {error}"),
        };
        self.note("script-miss", &missed);
        sharing::record(Decision::Ran);
        self.miss(args, &key)
    }

    /// Notes in the store's log what was done with this script, and why.
    fn note(&self, what: &str, why: &str) {
        let name = std::env::var("CARGO_PKG_NAME").unwrap_or_default();
        crates::note(&self.crates, what, &name, why);
    }

    /// The key of this run: what decides it before the program says what
    /// else it read. Else why it cannot be told.
    fn key(&self, args: &[OsString]) -> Result<String, String> {
        let mut hasher = blake3::Hasher::new();
        let mut field = |name: &str, value: &[u8]| {
            hasher.update(&(name.len() as u64).to_le_bytes());
            hasher.update(name.as_bytes());
            hasher.update(&(value.len() as u64).to_le_bytes());
            hasher.update(value);
        };
        field("schema", &SCHEMA.to_le_bytes());
        let program = crates::digest_of(&self.program).ok_or("its program cannot be read")?;
        field("program", program.as_bytes());
        if let Some(local) = &self.local {
            field("tree", local.tree.as_bytes());
        }
        for arg in args {
            let arg = arg.to_str().ok_or("an argument is not UTF-8")?;
            field("arg", &self.placeheld(arg.as_bytes()).0);
        }
        let mut vars: Vec<(String, String)> = std::env::vars_os()
            .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
            .filter(|(name, _)| keyed(name))
            .collect();
        vars.sort();
        for (name, value) in vars {
            field(&name, &self.placeheld(value.as_bytes()).0);
            if name.starts_with("DEP_") {
                for (path, content) in self.generated(&name, &value)? {
                    field("dep", path.as_bytes());
                    field("content", content.as_bytes());
                }
            }
        }
        Ok(hasher.finalize().to_hex().to_string())
    }

    /// What the value of the `DEP_*` variable `name` names in the build
    /// directory, each path (placeheld) with its content's digest: a
    /// dependency's script generates there what this one reads (headers,
    /// libraries), and the value is the same whatever it wrote. An error
    /// where the value names the build directory in a way no path of it is
    /// found, or what is there cannot be digested: the run is not shared.
    fn generated(&self, name: &str, value: &str) -> Result<Vec<(String, String)>, String> {
        // One path, or a list of them.
        let listed = std::env::split_paths(value).chain(value.split(';').map(PathBuf::from));
        let mut paths: Vec<PathBuf> = std::iter::once(PathBuf::from(value))
            .chain(listed)
            .map(|path| resolved(&path))
            .filter(|path| path.starts_with(&self.build))
            .collect();
        paths.sort();
        paths.dedup();
        if paths.is_empty() && self.placeheld(value.as_bytes()).1 {
            return Err(format!(
                "{name} names the build directory in a form heli cannot follow"
            ));
        }
        paths
            .into_iter()
            .map(|path| {
                let spelled = self.placeheld_text(&path.to_string_lossy());
                let content = self
                    .content(&path)
                    .map_err(|error| format!("cannot digest what {name} names: {error}"))?;
                Ok((spelled, content.unwrap_or_default()))
            })
            .collect()
    }

    /// The digest of what is at `path`: a file's content, or for a
    /// directory the names and contents of everything in it; `None` where
    /// there is nothing. A text file, `path` itself or one in it, that
    /// names `OUT_DIR` or the build directory is digested with the
    /// placeholder, as it is kept, so that the same output of two build
    /// directories has one digest. An error for a link, or more than
    /// [`LIMIT`] bytes.
    fn content(&self, path: &Path) -> std::io::Result<Option<String>> {
        let kind = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if kind.is_symlink() {
            return Err(std::io::Error::other(format!(
                "{} is a link",
                path.display()
            )));
        }
        let mut hasher = blake3::Hasher::new();
        let mut total = 0;
        let mut add = |bytes: &[u8]| {
            hasher.update(&(bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
        };
        let (prefix, files) = if kind.is_dir() {
            let files = files_in(path)?
                .into_iter()
                .map(|(below, name)| (path.join(below), name))
                .collect();
            ("dir:", files)
        } else {
            // Its name is in the variable's value, which the key holds.
            ("", vec![(path.to_path_buf(), String::new())])
        };
        for (file, name) in files {
            let length = fs::metadata(&file)?.len();
            total += length;
            if total > LIMIT {
                return Err(std::io::Error::other("there is too much in it"));
            }
            add(name.as_bytes());
            if length <= TEXT_LIMIT {
                let bytes = fs::read(&file)?;
                if std::str::from_utf8(&bytes).is_ok() {
                    add(&self.placeheld(&bytes).0);
                } else {
                    add(&bytes);
                }
            } else {
                let digest = crates::digest_of(&file)
                    .ok_or_else(|| std::io::Error::other("a file cannot be read"))?;
                add(digest.as_bytes());
            }
        }
        Ok(Some(format!("{prefix}{}", hasher.finalize().to_hex())))
    }

    /// The paths that differ from one build directory to the next, in
    /// every spelling a program may write, each with the placeholder that
    /// stands for it: `OUT_DIR` first, then the build directory it is in,
    /// the longest spelling first, so that none is replaced as part of
    /// another. `OUT_DIR` has a placeholder of its own because its path
    /// below the build directory differs too, with the target and the
    /// profile cargo builds for.
    fn spellings(&self) -> Vec<(String, String)> {
        let mut spellings = Vec::new();
        let workspace = self.local.as_ref().map(|local| PathBuf::from(&local.root));
        let paths = [
            (Some(&self.out), "out"),
            (Some(&self.build), "build"),
            (workspace.as_ref(), "workspace"),
        ];
        for (path, name) in paths {
            let Some(path) = path else {
                continue;
            };
            let given = path.to_string_lossy().into_owned();
            let native = given.replace('/', "\\");
            let each = if cfg!(windows) {
                vec![
                    given.clone(),
                    native.clone(),
                    given.replace('\\', "/"),
                    given.replace('\\', "\\\\"),
                    native.replace('\\', "\\\\"),
                ]
            } else {
                // A `\` is part of a name: the path has one spelling.
                vec![given]
            };
            for (spelling, suffix) in each.into_iter().zip(SPELLINGS) {
                if !spellings.iter().any(|(known, _)| *known == spelling) {
                    spellings.push((spelling, format!("\u{1}heli-{name}{suffix}\u{1}")));
                }
            }
        }
        // Stable: of two spellings as long, `OUT_DIR`'s comes first.
        spellings.sort_by_key(|(spelling, _)| std::cmp::Reverse(spelling.len()));
        spellings
    }

    /// `bytes` with the build directory replaced by the placeholder, and
    /// whether it was there.
    fn placeheld(&self, bytes: &[u8]) -> (Vec<u8>, bool) {
        let mut bytes = bytes.to_vec();
        let mut found = false;
        for (path, placeholder) in self.spellings() {
            if let Some(replaced) = replaced(&bytes, path.as_bytes(), placeholder.as_bytes()) {
                bytes = replaced;
                found = true;
            }
        }
        (bytes, found)
    }

    /// `bytes` with the placeholder replaced by the build directory.
    fn placed(&self, bytes: &[u8]) -> Vec<u8> {
        let mut bytes = bytes.to_vec();
        for (path, placeholder) in self.spellings() {
            if let Some(replaced) = replaced(&bytes, placeholder.as_bytes(), path.as_bytes()) {
                bytes = replaced;
            }
        }
        bytes
    }

    fn placeheld_text(&self, text: &str) -> String {
        String::from_utf8_lossy(&self.placeheld(text.as_bytes()).0).into_owned()
    }

    fn placed_text(&self, text: &str) -> String {
        String::from_utf8_lossy(&self.placed(text.as_bytes())).into_owned()
    }

    /// The kept runs of `key`, newest last (`crates::variants`).
    fn kept(&self, key: &str) -> Vec<PathBuf> {
        crates::variants(&self.crates, &self.index(key))
    }

    /// The file that lists the kept runs of `key`.
    fn index(&self, key: &str) -> PathBuf {
        self.crates.join(INDEX).join(key)
    }

    /// Replays a kept run of `key` whose variables and files are as it
    /// recorded them; else why the newest of them does not serve.
    fn hit(&self, key: &str) -> Result<(), String> {
        let mut newest = None;
        for entry in self.kept(key).into_iter().rev() {
            let meta: Option<Meta> = fs::read(entry.join("meta.json"))
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok());
            let Some(meta) = meta.filter(|meta| meta.schema == SCHEMA) else {
                newest.get_or_insert_with(|| "a kept run has no record".to_owned());
                continue;
            };
            if let Some(changed) = self.changed(&meta) {
                newest.get_or_insert(changed);
                continue;
            }
            if !whole(&entry, &meta) {
                newest.get_or_insert_with(|| "a kept run's files are not whole".to_owned());
                continue;
            }
            let (Ok(stdout), Ok(stderr)) = (
                fs::read(entry.join("stdout")),
                fs::read(entry.join("stderr")),
            ) else {
                newest.get_or_insert_with(|| "a kept run cannot be read".to_owned());
                continue;
            };
            if let Err(error) = self.restore(&entry, &meta) {
                // Half an `OUT_DIR` is none: the program builds it.
                let _ = empty(&self.out);
                newest.get_or_insert_with(|| format!("cannot restore a kept run: {error}"));
                continue;
            }
            let _ = std::io::stderr().write_all(&self.placed(&stderr));
            let _ = std::io::stdout().write_all(&self.placed(&stdout));
            // Its last use, for eviction.
            let _ = File::create(entry.join("used"));
            self.note("script-hit", "");
            sharing::record(Decision::Replayed);
            return Ok(());
        }
        Err(newest.unwrap_or_else(|| "no kept run".to_owned()))
    }

    /// The first variable or file `meta` recorded that is not as it was.
    fn changed(&self, meta: &Meta) -> Option<String> {
        let variable = meta.env.iter().find(|(name, value)| {
            std::env::var(name)
                .ok()
                .map(|now| self.placeheld_text(&now))
                != *value
        });
        if let Some((name, _)) = variable {
            return Some(format!("the variable {name} differs"));
        }
        meta.read.iter().find_map(|(path, digest)| {
            let path = self.placed_text(path);
            (self.content(Path::new(&path)).ok().as_ref() != Some(digest))
                .then(|| format!("the file {path} differs"))
        })
    }

    /// Makes `OUT_DIR` a copy of what `entry` holds, with this build
    /// directory in the files kept with the placeholder.
    fn restore(&self, entry: &Path, meta: &Meta) -> std::io::Result<()> {
        // Marked first: half a copy is not what the program built either.
        File::create(marker(&self.out))?;
        empty(&self.out)?;
        let from = entry.join("out");
        for (path, name) in files_in(&from)? {
            let to = self.out.join(&path);
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)?;
            }
            if meta.rewritten.contains(&name) {
                let kept = from.join(&path);
                fs::write(&to, self.placed(&fs::read(&kept)?))?;
                // A script the program wrote stays one that can be run.
                fs::set_permissions(&to, fs::metadata(&kept)?.permissions())?;
            } else {
                fs::copy(from.join(&path), &to)?;
            }
        }
        for dir in dirs_in(&from)? {
            fs::create_dir_all(self.out.join(dir))?;
        }
        Ok(())
    }

    /// Runs the program, passing on what it prints, and keeps the run when
    /// it can be; the exit code.
    fn miss(&self, args: &[OsString], key: &str) -> i32 {
        forget_restored(&self.out);
        let child = Command::new(&self.program)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(error) => {
                eprintln!("cargo-heli: cannot run {}: {error}", self.program.display());
                return 1;
            }
        };
        let errors = child
            .stderr
            .take()
            .map(|pipe| std::thread::spawn(move || passed_on(pipe, std::io::stderr())));
        let stdout = child
            .stdout
            .take()
            .map(|pipe| passed_on(pipe, std::io::stdout()))
            .unwrap_or_default();
        let stderr = errors
            .and_then(|thread| thread.join().ok())
            .unwrap_or_default();
        let Ok(status) = child.wait() else {
            return 1;
        };
        if !status.success() {
            return status.code().unwrap_or(1);
        }
        // A run that cannot be kept is still a run that succeeded. cargo
        // shows no stderr of a script that did: the log says why.
        if let Err(error) = self.keep(key, &stdout, &stderr) {
            self.note("script-unkept", &error.to_string());
        }
        0
    }

    /// Keeps the run that printed `stdout` and `stderr` and left `OUT_DIR`
    /// as it is, among those of `key`.
    fn keep(&self, key: &str, stdout: &[u8], stderr: &[u8]) -> std::io::Result<()> {
        if let Some(why) = self.local.as_ref().and_then(crates::Members::unpublishable) {
            return Err(std::io::Error::other(why));
        }
        let text = String::from_utf8_lossy(stdout);
        let env = self.named_variables(&text);
        let read = self.named_files(&text)?;
        let staging = crates::Staging::new(&self.crates)?;
        self.stage(&staging.dir, stdout, stderr, env, read, key)
    }

    /// Writes the run into `staging`, publishes it as an entry and lists
    /// it among the kept runs of `key`.
    fn stage(
        &self,
        staging: &Path,
        stdout: &[u8],
        stderr: &[u8],
        env: Vec<(String, Option<String>)>,
        read: Vec<(String, Option<String>)>,
        key: &str,
    ) -> std::io::Result<()> {
        let out = staging.join("out");
        fs::create_dir_all(&out)?;
        let mut rewritten = Vec::new();
        let mut total = 0;
        for (path, name) in files_in(&self.out)? {
            let from = self.out.join(&path);
            let to = out.join(&path);
            if let Some(parent) = to.parent() {
                fs::create_dir_all(parent)?;
            }
            let length = fs::metadata(&from)?.len();
            total += length;
            if total > LIMIT {
                return Err(std::io::Error::other("the OUT_DIR is too large to keep"));
            }
            let text = (length <= TEXT_LIMIT)
                .then(|| fs::read(&from))
                .transpose()?
                .filter(|bytes| std::str::from_utf8(bytes).is_ok())
                .map(|bytes| self.placeheld(&bytes))
                .filter(|(_, found)| *found);
            match text {
                Some((bytes, _)) => {
                    fs::write(&to, bytes)?;
                    fs::set_permissions(&to, fs::metadata(&from)?.permissions())?;
                    rewritten.push(name);
                }
                None => {
                    fs::copy(&from, &to)?;
                }
            }
        }
        for dir in dirs_in(&self.out)? {
            fs::create_dir_all(out.join(dir))?;
        }
        fs::write(staging.join("stdout"), self.placeheld(stdout).0)?;
        fs::write(staging.join("stderr"), self.placeheld(stderr).0)?;
        let files = files_in(staging)?
            .into_iter()
            .map(|(path, name)| Ok((name, fs::metadata(staging.join(path))?.len())))
            .collect::<std::io::Result<_>>()?;
        let meta = Meta {
            schema: SCHEMA,
            crate_name: std::env::var("CARGO_PKG_NAME").unwrap_or_default(),
            env,
            read,
            rewritten,
            files,
        };
        let record = serde_json::to_vec(&meta).map_err(std::io::Error::other)?;
        fs::write(staging.join("meta.json"), &record)?;
        File::create(staging.join("used"))?;
        // The variables and files the run named tell it from the others
        // of its key.
        crates::publish_variant(
            &self.crates,
            &self.index(key),
            key,
            &record,
            staging,
            |entry| whole(entry, &meta),
        )
    }

    /// The variables `stdout` names (`rerun-if-env-changed`), each with
    /// its value, the build directory replaced by the placeholder.
    fn named_variables(&self, stdout: &str) -> Vec<(String, Option<String>)> {
        let mut named: Vec<(String, Option<String>)> = directives(stdout, "rerun-if-env-changed")
            .map(|name| {
                let value = std::env::var(name).ok();
                (
                    name.to_owned(),
                    value.map(|value| self.placeheld_text(&value)),
                )
            })
            .collect();
        named.sort();
        named.dedup();
        named
    }

    /// The files `stdout` names (`rerun-if-changed`), each with its digest,
    /// but for those of its own `OUT_DIR`, which are kept with the run, and
    /// those of an immutable package.
    ///
    /// A package of the workspace's own is not immutable, and the tree in
    /// the run's key holds neither what git ignores nor git's own files: so
    /// everything it names in the workspace is recorded, a directory by all
    /// it holds. An error for what cannot be recorded: git's own files (two
    /// checkouts with the same files may be at other commits), a directory
    /// that holds them, a file outside the workspace, a directory outside a
    /// registry package.
    fn named_files(&self, stdout: &str) -> std::io::Result<Vec<(String, Option<String>)>> {
        let refused = |why: &str| Err(std::io::Error::other(why.to_owned()));
        let out = resolved(&self.out);
        let root = self
            .local
            .as_ref()
            .map(|local| resolved(Path::new(&local.root)));
        let mut named = Vec::new();
        for path in directives(stdout, "rerun-if-changed") {
            // cargo runs a build script in its package's directory.
            let path = resolved(&self.package.join(path));
            if path.starts_with(&out) {
                continue;
            }
            match &root {
                None if path.starts_with(&self.package) => continue,
                None => {
                    if path.is_dir() {
                        return refused("the build script watches a directory outside its package");
                    }
                }
                Some(root) => {
                    let inside = path.starts_with(root);
                    if !inside && !path.starts_with(&self.build) {
                        return refused(
                            "the build script of a workspace's package watches a file outside the workspace",
                        );
                    }
                    if path.components().any(|part| part.as_os_str() == ".git")
                        || path.join(".git").exists()
                    {
                        return refused("the build script watches git's own files");
                    }
                    if !inside && path.is_dir() {
                        return refused(
                            "the build script watches a directory outside the workspace",
                        );
                    }
                }
            }
            let spelled = self.placeheld_text(&path.to_string_lossy());
            named.push((spelled, self.content(&path)?));
        }
        named.sort();
        named.dedup();
        Ok(named)
    }
}

/// Whether cargo sets the variable `name` to tell a build script what to
/// build: part of a run's key. cargo's own bookkeeping (`OUT_DIR`, the
/// jobserver, `NUM_JOBS`) and the user's configuration are not.
fn keyed(name: &str) -> bool {
    const NAMES: [&str; 11] = [
        "TARGET",
        "HOST",
        "PROFILE",
        "OPT_LEVEL",
        "DEBUG",
        "RUSTC",
        "RUSTDOC",
        "RUSTC_LINKER",
        "RUSTC_WORKSPACE_WRAPPER",
        "CARGO",
        "CARGO_ENCODED_RUSTFLAGS",
    ];
    const PREFIXES: [&str; 5] = [
        "CARGO_FEATURE_",
        "CARGO_CFG_",
        "CARGO_PKG_",
        "CARGO_MANIFEST_",
        "DEP_",
    ];
    NAMES.contains(&name) || PREFIXES.iter().any(|prefix| name.starts_with(prefix))
}

/// The values of the directive `name` in what a build script printed:
/// `cargo::<name>=<value>` and the older `cargo:<name>=<value>`.
fn directives<'a>(stdout: &'a str, name: &'a str) -> impl Iterator<Item = &'a str> {
    stdout.lines().filter_map(move |line| {
        let line = line.trim();
        let directive = line
            .strip_prefix("cargo::")
            .or_else(|| line.strip_prefix("cargo:"))?;
        directive.strip_prefix(name)?.strip_prefix('=')
    })
}

/// `path` without its `.` and `..` components, by its spelling alone: a
/// path a script names with `..` may leave the package it starts in.
fn resolved(path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            other => resolved.push(other),
        }
    }
    resolved
}

/// `bytes` with each `from` replaced by `to`; `None` when there is none.
fn replaced(bytes: &[u8], from: &[u8], to: &[u8]) -> Option<Vec<u8>> {
    if from.is_empty() || bytes.len() < from.len() {
        return None;
    }
    let mut replaced = Vec::new();
    let mut found = false;
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at..].starts_with(from) {
            replaced.extend_from_slice(to);
            at += from.len();
            found = true;
        } else {
            replaced.push(bytes[at]);
            at += 1;
        }
    }
    found.then_some(replaced)
}

/// Copies what `from` gives to `to` as it comes, and returns it all.
fn passed_on(mut from: impl Read, mut to: impl Write) -> Vec<u8> {
    let mut all = Vec::new();
    let mut buffer = [0u8; 8192];
    while let Ok(count) = from.read(&mut buffer) {
        if count == 0 {
            break;
        }
        let _ = to.write_all(&buffer[..count]);
        let _ = to.flush();
        all.extend_from_slice(&buffer[..count]);
    }
    all
}

/// The marker of a restored `OUT_DIR` `out`: beside it, where the program
/// never writes.
fn marker(out: &Path) -> PathBuf {
    out.with_file_name(RESTORED)
}

/// Empties an `OUT_DIR` heli restored, before the program runs in it.
fn forget_restored(out: &Path) {
    let marker = marker(out);
    if marker.is_file() {
        let _ = empty(out);
        let _ = fs::remove_file(marker);
    }
}

/// Deletes everything in `dir`, and makes it if it is not there.
fn empty(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    Ok(())
}

/// The files under `dir`: each with its path below it, and that path with
/// `/` between its components. An error for anything that is neither a
/// file nor a directory (a link).
fn files_in(dir: &Path) -> std::io::Result<Vec<(PathBuf, String)>> {
    let mut files = Vec::new();
    walk(dir, Path::new(""), &mut |path, is_dir| {
        if !is_dir {
            let name: Vec<String> = path
                .iter()
                .map(|part| part.to_string_lossy().into_owned())
                .collect();
            files.push((path.to_path_buf(), name.join("/")));
        }
    })?;
    files.sort();
    Ok(files)
}

/// The directories under `dir`, by their paths below it.
fn dirs_in(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut dirs = Vec::new();
    walk(dir, Path::new(""), &mut |path, is_dir| {
        if is_dir {
            dirs.push(path.to_path_buf());
        }
    })?;
    Ok(dirs)
}

/// Calls `visit` for everything under `dir`, with its path below `dir`
/// (`below` so far) and whether it is a directory.
fn walk(dir: &Path, below: &Path, visit: &mut impl FnMut(&Path, bool)) -> std::io::Result<()> {
    for entry in fs::read_dir(dir.join(below))? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let path = below.join(entry.file_name());
        if kind.is_dir() {
            visit(&path, true);
            walk(dir, &path, visit)?;
        } else if kind.is_file() {
            visit(&path, false);
        } else {
            return Err(std::io::Error::other(format!(
                "{} is neither a file nor a directory",
                entry.path().display()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_in(build: &Path) -> Run {
        Run {
            program: build.join("program"),
            out: build
                .join("debug")
                .join("build")
                .join("pkg")
                .join("0123456789abcdef")
                .join("out"),
            build: build.to_path_buf(),
            crates: build.join(".crates"),
            package: build.join("registry").join("pkg-1.0.0"),
            local: None,
        }
    }

    #[test]
    fn only_what_cargo_tells_a_build_script_is_keyed() {
        for name in [
            "TARGET",
            "PROFILE",
            "CARGO_FEATURE_STD",
            "CARGO_CFG_TARGET_OS",
            "CARGO_MANIFEST_DIR",
            "DEP_Z_INCLUDE",
            "CARGO_ENCODED_RUSTFLAGS",
        ] {
            assert!(keyed(name), "{name}");
        }
        for name in [
            "OUT_DIR",
            "NUM_JOBS",
            "CARGO_MAKEFLAGS",
            "CARGO_TARGET_DIR",
            "CARGO_HOME",
            "CARGO_TRIM_PATHS_REMAP",
            "PATH",
            "RUSTC_WRAPPER",
        ] {
            assert!(!keyed(name), "{name}");
        }
    }

    /// A `DEP_*` value may name one file: its text is digested as that of
    /// a file in a named directory is, the same in every build directory.
    #[test]
    fn a_file_a_dependency_names_is_digested_with_placeholders() {
        let dir = crate::test_tmp::tempdir();
        let content = |name: &str| {
            let build = dir.path().join(name);
            let out = build.join("out");
            fs::create_dir_all(&out).unwrap();
            let file = out.join("foo.pc");
            fs::write(&file, format!("prefix={}\n", out.display())).unwrap();
            run_in(&build).content(&file).expect("a digest")
        };
        assert_eq!(content("first"), content("second"));

        #[cfg(unix)]
        {
            let build = dir.path().join("first");
            let link = build.join("out").join("link.pc");
            std::os::unix::fs::symlink("foo.pc", &link).unwrap();
            assert!(run_in(&build).content(&link).is_err());
        }
    }

    #[test]
    fn directives_are_read_in_both_spellings() {
        // cargo reads a line without the space around it.
        let stdout = "cargo:rerun-if-env-changed=CC\n\
                      \x20 cargo::rerun-if-env-changed=CFLAGS \n\
                      cargo:rerun-if-changed=build.rs\n\
                      cargo::rustc-env=A=1\n\
                      rerun-if-env-changed=NOT_ONE\n\
                      cargo:rerun-if-env-changed-not=X\n";
        assert_eq!(
            directives(stdout, "rerun-if-env-changed").collect::<Vec<_>>(),
            ["CC", "CFLAGS"]
        );
        assert_eq!(
            directives(stdout, "rerun-if-changed").collect::<Vec<_>>(),
            ["build.rs"]
        );
    }

    #[test]
    fn every_spelling_of_the_build_directory_is_put_back_as_it_was() {
        let build = Path::new(if cfg!(windows) {
            r"D:\heli-cache\c2\bc1f29c69ee791"
        } else {
            "/heli-cache/c2/bc1f29c69ee791"
        });
        let run = run_in(build);
        let native = build.to_string_lossy();
        let text = format!(
            "lib={native}{sep}out\nurl={forward}/out\nc=\"{escaped}{sep}{sep}out\"\nother=/elsewhere\n",
            sep = std::path::MAIN_SEPARATOR,
            forward = native.replace('\\', "/"),
            escaped = native.replace('\\', "\\\\"),
        );
        let (held, found) = run.placeheld(text.as_bytes());
        assert!(found);
        let held_text = String::from_utf8(held.clone()).unwrap();
        assert!(!held_text.contains("heli-cache"), "{held_text}");
        assert_eq!(String::from_utf8(run.placed(&held)).unwrap(), text);

        // In another build directory the same text names that one.
        let other = Path::new(if cfg!(windows) {
            r"D:\heli-cache\0a\72fa72bb4531d5"
        } else {
            "/heli-cache/0a/72fa72bb4531d5"
        });
        let placed = String::from_utf8(run_in(other).placed(&held)).unwrap();
        assert_eq!(
            placed,
            text.replace("c2", "0a")
                .replace("bc1f29c69ee791", "72fa72bb4531d5")
        );
        assert_eq!(
            run.placeheld(b"nothing here"),
            (b"nothing here".to_vec(), false)
        );
    }

    /// `OUT_DIR` is not at the same place below every build directory:
    /// cargo puts it under the target's directory when one is asked for,
    /// and names it by a hash of the profile. What a run printed names the
    /// `OUT_DIR` of the build directory it is replayed in.
    #[test]
    fn out_dir_is_put_back_wherever_it_is_below_the_build_directory() {
        let store = Path::new(if cfg!(windows) {
            r"D:\heli-cache"
        } else {
            "/heli-cache"
        });
        let first_build = store.join("c2").join("bc1f29c69ee791");
        let second_build = store.join("0a").join("72fa72bb4531d5");
        let first = Run {
            // As cargo 1.100 spells it: a `/` before the unit's hash.
            out: PathBuf::from(format!(
                "{}/aaaaaaaaaaaaaaaa{}out",
                first_build
                    .join("debug")
                    .join("build")
                    .join("pkg")
                    .display(),
                std::path::MAIN_SEPARATOR
            )),
            ..run_in(&first_build)
        };
        let second = Run {
            out: PathBuf::from(format!(
                "{}/bbbbbbbbbbbbbbbb{}out",
                second_build
                    .join("x86_64-pc-windows-msvc")
                    .join("release")
                    .join("build")
                    .join("pkg")
                    .display(),
                std::path::MAIN_SEPARATOR
            )),
            ..run_in(&second_build)
        };
        let printed = |run: &Run| {
            let out = run.out.to_string_lossy().into_owned();
            format!(
                "cargo::rustc-link-search=native={out}\ncargo:root={}\ncargo:include={}/include\n\
                 cargo:other={}\n",
                out.replace('/', std::path::MAIN_SEPARATOR_STR),
                out.replace('\\', "/"),
                run.build.join("debug").join("build").join("z").display(),
            )
        };
        let (held, found) = first.placeheld(printed(&first).as_bytes());
        assert!(found);
        let replayed = String::from_utf8(second.placed(&held)).unwrap();
        assert_eq!(replayed, printed(&second));
        assert!(!replayed.contains("aaaaaaaaaaaaaaaa"), "{replayed}");
    }

    #[test]
    fn a_named_path_is_resolved_before_its_package_is_recognised() {
        let package = Path::new(if cfg!(windows) {
            r"C:\reg\pkg-1.0.0"
        } else {
            "/reg/pkg-1.0.0"
        });
        assert_eq!(
            resolved(&package.join("src").join("..").join("build.rs")),
            package.join("build.rs")
        );
        let outside = resolved(&package.join("..").join("other").join("x.h"));
        assert!(!outside.starts_with(package), "{}", outside.display());
        assert_eq!(resolved(&package.join(".").join("a")), package.join("a"));
    }

    #[test]
    fn replacing_bytes_finds_every_occurrence_or_none() {
        assert_eq!(replaced(b"a-b-c", b"-", b"++"), Some(b"a++b++c".to_vec()));
        assert_eq!(replaced(b"abc", b"x", b"y"), None);
        assert_eq!(replaced(b"abc", b"", b"y"), None);
        assert_eq!(
            replaced(b"\xff\xfeab", b"ab", b"c"),
            Some(b"\xff\xfec".to_vec())
        );
    }

    /// A kept `OUT_DIR` comes back as it was, in another build directory:
    /// text that named the build directory names the new one, and what is
    /// not text is as it was.
    #[test]
    fn a_kept_out_dir_is_restored_in_another_build_directory() {
        let dir = crate::test_tmp::tempdir();
        let first = run_in(&dir.path().join("store").join("c2").join("bc1f29c69ee791"));
        let second = Run {
            crates: first.crates.clone(),
            ..run_in(&dir.path().join("store").join("0a").join("72fa72bb4531d5"))
        };
        let named = |run: &Run| format!("include={}", run.out.join("include").display());
        fs::create_dir_all(first.out.join("include").join("empty")).unwrap();
        fs::write(first.out.join("paths.txt"), named(&first)).unwrap();
        fs::write(first.out.join("include").join("a.h"), "#define A 1\n").unwrap();
        let mut object = b"\xff\x00obj ".to_vec();
        object.extend_from_slice(first.build.to_string_lossy().as_bytes());
        fs::write(first.out.join("a.o"), &object).unwrap();

        first
            .keep("0123abcd", named(&first).as_bytes(), b"")
            .expect("kept");
        let kept = first.kept("0123abcd");
        assert_eq!(kept.len(), 1, "{kept:?}");
        let meta: Meta =
            serde_json::from_slice(&fs::read(kept[0].join("meta.json")).unwrap()).unwrap();
        assert_eq!(meta.rewritten, ["paths.txt"]);
        assert!(held(&kept[0]) > object.len() as u64);

        // Something of an earlier run is in the way.
        fs::create_dir_all(&second.out).unwrap();
        fs::write(second.out.join("stale.txt"), "old").unwrap();
        second.restore(&kept[0], &meta).expect("restored");
        assert!(!second.out.join("stale.txt").exists());
        assert_eq!(
            fs::read_to_string(second.out.join("paths.txt")).unwrap(),
            named(&second)
        );
        assert_eq!(
            fs::read_to_string(second.out.join("include").join("a.h")).unwrap(),
            "#define A 1\n"
        );
        assert!(second.out.join("include").join("empty").is_dir());
        assert_eq!(fs::read(second.out.join("a.o")).unwrap(), object);
        assert!(marker(&second.out).is_file());

        // The program is about to run there again: it starts from nothing.
        forget_restored(&second.out);
        assert_eq!(fs::read_dir(&second.out).unwrap().count(), 0);
        assert!(!marker(&second.out).exists());
    }

    /// A kept run that lost a file is not replayed, and the next run of its
    /// key takes its place.
    #[test]
    fn a_kept_run_that_lost_a_file_is_not_replayed_and_is_replaced() {
        let dir = crate::test_tmp::tempdir();
        let run = run_in(&dir.path().join("store").join("c2").join("bc1f29c69ee791"));
        fs::create_dir_all(&run.out).unwrap();
        fs::write(run.out.join("a.h"), "#define A 1\n").unwrap();
        run.keep("0123abcd", b"", b"").expect("kept");
        let entry = run.kept("0123abcd").pop().expect("an entry");
        fs::remove_file(entry.join("out").join("a.h")).unwrap();

        assert!(run.hit("0123abcd").is_err(), "half a run was replayed");

        run.keep("0123abcd", b"", b"").expect("kept again");
        assert_eq!(run.hit("0123abcd"), Ok(()));
        assert!(entry.join("out").join("a.h").is_file());
    }

    /// What a script watches in its own `OUT_DIR` is kept with it, and is
    /// not there before the run is replayed: it is not one to check.
    #[test]
    fn a_watched_file_of_its_own_out_dir_is_not_checked() {
        let dir = crate::test_tmp::tempdir();
        let run = run_in(&dir.path().join("store").join("c2").join("bc1f29c69ee791"));
        fs::create_dir_all(&run.out).unwrap();
        fs::write(run.out.join("made.txt"), "x").unwrap();
        let printed = format!(
            "cargo:rerun-if-changed={}\n",
            run.out.join("made.txt").display()
        );
        assert_eq!(run.named_files(&printed).expect("named"), []);
    }

    /// A workspace package's script: the tree in its key holds no ignored
    /// file and nothing of git's, so what it watches is recorded and
    /// checked, and git's own files are not kept.
    #[test]
    fn what_a_workspace_script_watches_is_recorded_and_checked() {
        let dir = crate::test_tmp::tempdir();
        let root = dir.path().join("workspace");
        let mut run = run_in(&dir.path().join("store").join("c2").join("bc1f29c69ee791"));
        run.package = root.join("member");
        run.local = Some(crates::Members {
            root: root.clone().into_os_string(),
            tree: "tree".to_owned(),
            stamp: None,
        });
        fs::create_dir_all(run.package.join("proto")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::write(root.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(run.package.join(".env"), "A=1").unwrap();
        fs::write(run.package.join("proto").join("a.proto"), "a").unwrap();
        let watching = |path: &str| format!("cargo:rerun-if-changed={path}\n");
        let record = |run: &Run, path: &str| Meta {
            schema: SCHEMA,
            crate_name: String::new(),
            env: Vec::new(),
            read: run.named_files(&watching(path)).expect("named"),
            rewritten: Vec::new(),
            files: Vec::new(),
        };

        for (path, changed) in [(".env", ".env"), ("proto", "proto/b.proto")] {
            let meta = record(&run, path);
            assert_eq!(meta.read.len(), 1, "{path}: {:?}", meta.read);
            assert_eq!(run.changed(&meta), None, "{path}");
            fs::write(run.package.join(changed), "other").unwrap();
            assert!(run.changed(&meta).is_some(), "{path} changed unseen");
        }
        for path in ["../.git/HEAD", "..", "../.git"] {
            assert!(run.named_files(&watching(path)).is_err(), "{path} was kept");
        }
    }

    #[test]
    fn a_watched_directory_outside_the_package_is_not_kept() {
        let dir = crate::test_tmp::tempdir();
        let run = run_in(&dir.path().join("store").join("c2").join("bc1f29c69ee791"));
        fs::create_dir_all(&run.out).unwrap();
        fs::create_dir_all(&run.package).unwrap();
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("config.h"), "x").unwrap();
        let watching = |path: &Path| format!("cargo:rerun-if-changed={}\n", path.display());
        assert!(run.named_files(&watching(&outside)).is_err());
        // A file there is recorded by its digest; one in the package is
        // immutable, and one that is not there is recorded as absent.
        let named = run
            .named_files(&format!(
                "{}{}cargo:rerun-if-changed=build.rs\n",
                watching(&outside.join("config.h")),
                watching(&outside.join("absent.h")),
            ))
            .expect("named");
        assert_eq!(named.len(), 2, "{named:?}");
        assert!(
            named
                .iter()
                .any(|(path, digest)| path.ends_with("config.h") && digest.is_some())
        );
        assert!(
            named
                .iter()
                .any(|(path, digest)| path.ends_with("absent.h") && digest.is_none())
        );
    }
}
