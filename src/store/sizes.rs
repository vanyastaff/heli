//! The bytes a directory takes, by category: what it is worth to keep.
//!
//! A file's category follows from its path below the directory, in a
//! profile directory (`<profile>/`, or `<target triple>/<profile>/` when a
//! triple, which always holds a `-`, comes first):
//!
//! - `incremental/`: incremental compilation caches;
//! - `deps/`: compiled units;
//! - `build/`: build scripts and their output;
//! - `.fingerprint/`: cargo's freshness records;
//! - from cargo 1.100, which keeps a directory per unit
//!   (`build/<package>/<hash>/`, `super::layout`): its `fingerprint/` is
//!   freshness records; its `out/` is compiled units, except a build
//!   script's program (`build_script_*`) and the `out/` of a build
//!   script's run (the one beside `run/`), which are build scripts like
//!   `run/` itself;
//! - tool caches: in a `target/` directory only, the paths the
//!   configuration's patterns name (`[store] tool_caches`) and nothing else;
//!   a pattern's components match the path's first ones, `*` and `?`
//!   within a component;
//! - other: the rest (final artifacts, `doc/`, cargo's bookkeeping).
//!
//! Sizes are file lengths. Links are never followed, so a symlink or
//! junction counts nothing; a hard link counts wherever it is, so a final
//! artifact cargo hardlinked out of the build directory counts in both. A
//! `target/` directory's trash (`.heli-trash/`, `super::trash`) counts
//! nothing: it is on its way out.

use std::ops::AddAssign;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::layout;

/// Bytes, by category.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sizes {
    pub incremental: u64,
    pub deps: u64,
    pub build_scripts: u64,
    pub fingerprints: u64,
    pub tool_caches: u64,
    pub other: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Category {
    Incremental,
    Deps,
    BuildScripts,
    Fingerprints,
    ToolCaches,
    Other,
    /// What rustc wrote for a unit, from cargo 1.100 (`out/`): a build
    /// script's program is a build script, the rest compiled units.
    Outputs,
}

impl Sizes {
    pub fn total(&self) -> u64 {
        self.incremental
            + self.deps
            + self.build_scripts
            + self.fingerprints
            + self.tool_caches
            + self.other
    }

    fn add(&mut self, category: Category, bytes: u64) {
        let slot = match category {
            Category::Incremental => &mut self.incremental,
            Category::Deps | Category::Outputs => &mut self.deps,
            Category::BuildScripts => &mut self.build_scripts,
            Category::Fingerprints => &mut self.fingerprints,
            Category::ToolCaches => &mut self.tool_caches,
            Category::Other => &mut self.other,
        };
        *slot += bytes;
    }
}

impl AddAssign for Sizes {
    fn add_assign(&mut self, other: Self) {
        self.incremental += other.incremental;
        self.deps += other.deps;
        self.build_scripts += other.build_scripts;
        self.fingerprints += other.fingerprints;
        self.tool_caches += other.tool_caches;
        self.other += other.other;
    }
}

/// `bytes` for people: `512 B`, `1.5 KiB`, `12.0 MiB`, `148.3 GiB`.
pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// The sizes of the files under `root`, by category; `tool_caches` are the
/// patterns that name its tool caches (none for a build directory).
pub fn scan(root: &Path, tool_caches: &[String]) -> Sizes {
    let patterns: Vec<Vec<&str>> = tool_caches
        .iter()
        .map(|pattern| pattern.split('/').filter(|part| !part.is_empty()).collect())
        .collect();
    // Below this depth, a path's category no longer changes: a unit's
    // directories are `<triple>/<profile>/build/<package>/<hash>/<kind>`.
    let deciding = patterns.iter().map(Vec::len).max().unwrap_or(0).max(6);
    let mut sizes = Sizes::default();
    // Each directory to read, with its path below `root` while that may
    // still decide its category, else the category it has.
    let mut pending: Vec<(PathBuf, Result<Vec<String>, Category>)> =
        vec![(root.to_path_buf(), Ok(Vec::new()))];
    while let Some((dir, place)) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            // A `target/` directory's trash is on its way out.
            if dir == root && entry.file_name() == super::trash::TARGET_TRASH {
                continue;
            }
            let place = match &place {
                Err(category) => Err(*category),
                Ok(above) => {
                    let mut components = above.clone();
                    components.push(entry.file_name().to_string_lossy().into_owned());
                    match category(&components, &patterns) {
                        // The `OUT_DIR` of a build script's run.
                        Some(Category::Outputs)
                            if super::is_real_dir(&dir.join(layout::UNIT_RUN)) =>
                        {
                            Err(Category::BuildScripts)
                        }
                        Some(category) => Err(category),
                        None if components.len() >= deciding => Err(Category::Other),
                        None => Ok(components),
                    }
                }
            };
            if kind.is_dir() {
                pending.push((entry.path(), place));
            } else if kind.is_file() {
                let bytes = if super::home::shared_archive(&entry.path()) {
                    0
                } else {
                    entry.metadata().map_or(0, |metadata| metadata.len())
                };
                let category = match place.err().unwrap_or(Category::Other) {
                    Category::Outputs if is_script_program(&entry.file_name()) => {
                        Category::BuildScripts
                    }
                    Category::Outputs => Category::Deps,
                    category => category,
                };
                sizes.add(category, bytes);
            }
        }
    }
    sizes
}

/// The category of the path whose components below the root are
/// `components`, if they decide it.
fn category(components: &[String], patterns: &[Vec<&str>]) -> Option<Category> {
    let tool_cache = patterns.iter().any(|pattern| {
        pattern.len() <= components.len()
            && pattern
                .iter()
                .zip(components)
                .all(|(pattern, component)| glob(pattern, component))
    });
    if tool_cache {
        return Some(Category::ToolCaches);
    }
    // A name with a `-` is a triple unless what it holds says it is a
    // profile (a custom profile's name may have one too).
    let below = components.get(1..)?;
    let profile = matches!(
        below.first()?.as_str(),
        "incremental" | "deps" | layout::FINGERPRINTS | layout::UNITS
    );
    let triple = components.first().is_some_and(|first| first.contains('-'));
    if profile || !triple {
        in_profile(below)
    } else {
        in_profile(below.get(1..)?)
    }
}

/// The category of the path whose components below a profile directory
/// are `below`, if they decide it.
fn in_profile(below: &[String]) -> Option<Category> {
    match below.first()?.as_str() {
        "incremental" => Some(Category::Incremental),
        "deps" => Some(Category::Deps),
        layout::FINGERPRINTS => Some(Category::Fingerprints),
        layout::UNITS => match below {
            // `build/<package>/<hash>/<kind>`, from cargo 1.100.
            [_, _, hash, kind, ..] if layout::is_unit_hash(hash) => Some(match kind.as_str() {
                layout::UNIT_FINGERPRINT => Category::Fingerprints,
                layout::UNIT_OUT => Category::Outputs,
                _ => Category::BuildScripts,
            }),
            // `build`, `build/<package>` and a unit's directory: what is in
            // them decides.
            [_] | [_, _] => None,
            [_, _, hash] if layout::is_unit_hash(hash) => None,
            // `build/<package>-<hash>/`, a build script through cargo 1.99.
            _ => Some(Category::BuildScripts),
        },
        _ => None,
    }
}

/// Whether `name` is a build script's program as rustc names it
/// (`build_script_build.exe`, `build_script_build-<hash>.d`).
fn is_script_program(name: &std::ffi::OsStr) -> bool {
    name.to_string_lossy().starts_with("build_script_")
}

/// Whether `text` matches `pattern`: `*` matches any run of characters,
/// `?` any one.
pub fn glob(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    // The positions in `pattern` reachable after each character of `text`.
    let mut reachable = vec![false; pattern.len() + 1];
    reachable[0] = true;
    let close = |reachable: &mut Vec<bool>| {
        for at in 0..pattern.len() {
            if reachable[at] && pattern[at] == '*' {
                reachable[at + 1] = true;
            }
        }
    };
    close(&mut reachable);
    for character in text {
        let mut next = vec![false; pattern.len() + 1];
        for at in 0..pattern.len() {
            if !reachable[at] {
                continue;
            }
            match pattern[at] {
                '*' => next[at] = true,
                '?' => next[at + 1] = true,
                literal if literal == character => next[at + 1] = true,
                _ => {}
            }
        }
        close(&mut next);
        reachable = next;
    }
    reachable[pattern.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes `bytes` zero bytes to `path` below `root`.
    fn file(root: &Path, path: &str, bytes: usize) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("create a directory");
        std::fs::write(path, vec![0u8; bytes]).expect("write a file");
    }

    #[test]
    fn a_profile_through_cargo_1_99_is_sized_by_its_directories() {
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path();
        file(root, "debug/incremental/app-1/s-1/a.o", 1);
        file(root, "debug/deps/libapp-0123456789abcdef.rlib", 2);
        file(
            root,
            "debug/build/app-0123456789abcdef/build_script_build-0123456789abcdef.exe",
            4,
        );
        file(root, "debug/build/app-0123456789abcdef/out/generated.rs", 8);
        file(root, "debug/build/app-0123456789abcdef/output", 16);
        file(root, "debug/.fingerprint/app-0123456789abcdef/lib-app", 32);
        file(root, "debug/app.exe", 64);
        file(
            root,
            "aarch64-apple-ios/debug/deps/libapp-0123456789abcdef.rlib",
            128,
        );
        file(root, ".rustc_info.json", 256);
        assert_eq!(
            scan(root, &[]),
            Sizes {
                incremental: 1,
                deps: 2 + 128,
                build_scripts: 4 + 8 + 16,
                fingerprints: 32,
                tool_caches: 0,
                other: 64 + 256,
            }
        );
    }

    /// A build directory that outlived a toolchain update holds both forms
    /// in one profile, and a custom profile's name may hold a `-`.
    #[test]
    fn both_forms_in_one_profile_are_each_sized_by_their_own() {
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path();
        file(root, "debug/deps/libapp-0123456789abcdef.rlib", 1);
        file(root, "debug/.fingerprint/app-0123456789abcdef/lib-app", 2);
        file(root, "debug/build/app-0123456789abcdef/out/generated.rs", 4);
        file(
            root,
            "debug/build/app/0123456789abcdef/out/libapp-0123456789abcdef.rlib",
            8,
        );
        file(
            root,
            "debug/build/app/0123456789abcdef/fingerprint/lib-app",
            16,
        );
        // Packages named as cargo's own directories, in a dashed profile.
        file(
            root,
            "release-lto/build/deps/0123456789abcdef/fingerprint/lib-deps",
            32,
        );
        file(
            root,
            "release-lto/build/incremental/0123456789abcdef/run/stdout",
            64,
        );
        assert_eq!(
            scan(root, &[]),
            Sizes {
                incremental: 0,
                deps: 1 + 8,
                build_scripts: 4 + 64,
                fingerprints: 2 + 16 + 32,
                tool_caches: 0,
                other: 0,
            }
        );
    }

    #[test]
    fn a_profile_from_cargo_1_100_is_sized_by_what_each_unit_holds() {
        let dir = tempfile::tempdir().expect("dir");
        let root = dir.path();
        file(root, "debug/incremental/app-1/s-1/a.o", 1);
        // A library, a build script's program, and the script's run.
        file(
            root,
            "debug/build/app/0123456789abcdef/out/libapp-0123456789abcdef.rlib",
            2,
        );
        file(
            root,
            "debug/build/app/0123456789abcdef/fingerprint/lib-app",
            4,
        );
        file(
            root,
            "debug/build/app/1123456789abcdef/out/build_script_build.exe",
            8,
        );
        file(
            root,
            "debug/build/app/1123456789abcdef/fingerprint/build-script-build",
            16,
        );
        file(
            root,
            "debug/build/app/2123456789abcdef/out/generated/deep.rs",
            32,
        );
        file(root, "debug/build/app/2123456789abcdef/run/stdout", 64);
        file(
            root,
            "debug/build/app/2123456789abcdef/fingerprint/run-build-script",
            128,
        );
        // A package named with two hex digits, and a triple's profile.
        file(
            root,
            "debug/build/cc/3123456789abcdef/out/libcc-3123456789abcdef.rlib",
            256,
        );
        file(
            root,
            "aarch64-apple-ios/debug/build/app/4123456789abcdef/out/libapp-4123456789abcdef.rmeta",
            512,
        );
        file(root, "debug/.cargo-build-lock", 1024);
        assert_eq!(
            scan(root, &[]),
            Sizes {
                incremental: 1,
                deps: 2 + 256 + 512,
                build_scripts: 8 + 32 + 64,
                fingerprints: 4 + 16 + 128,
                tool_caches: 0,
                other: 1024,
            }
        );
    }
}
