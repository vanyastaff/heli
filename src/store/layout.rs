//! cargo's layout of a build directory, in the two forms heli meets
//! (docs/build-store.md#accounting). `<profile>` is `debug`, `release` or
//! a custom profile's directory, in the build directory itself or in a
//! target triple's directory there.
//!
//! - **Through cargo 1.99**, a profile directory keeps one directory per
//!   kind of file: `deps/` holds what rustc wrote for every unit,
//!   `.fingerprint/<package>-<hash>/` cargo's freshness records, and
//!   `build/<package>-<hash>/` a build script's program, or its run.
//! - **From cargo 1.100**, it keeps one directory per unit,
//!   `build/<package>/<hash>/`: `fingerprint/` is the unit's freshness
//!   records, `out/` what rustc wrote for it (for a build script's run, the
//!   script's `OUT_DIR`), and `run/` what a build script printed.
//!
//! `incremental/` and cargo's lock files are in the profile directory in
//! both. A build directory that outlives a toolchain update holds both
//! forms side by side, so heli reads whichever is there, never one by the
//! compiler's version.

use std::path::{Path, PathBuf};

/// Where cargo kept every unit's freshness records, through 1.99.
pub const FINGERPRINTS: &str = ".fingerprint";

/// Where cargo keeps the units of a profile from 1.100, and kept the build
/// scripts before.
pub const UNITS: &str = "build";

/// A unit's freshness records, from cargo 1.100.
pub const UNIT_FINGERPRINT: &str = "fingerprint";

/// What rustc wrote for a unit, from cargo 1.100.
pub const UNIT_OUT: &str = "out";

/// What a build script printed, from cargo 1.100.
pub const UNIT_RUN: &str = "run";

/// Whether `dir` is a profile directory cargo built in: it holds
/// `.fingerprint/` (through 1.99) or `build/` (from 1.100, where every
/// unit is). A directory of heli's or cargo's own (`.heli/`) is none.
pub fn is_profile(dir: &Path) -> bool {
    let hidden = dir
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with('.'));
    !hidden && (super::is_real_dir(&dir.join(FINGERPRINTS)) || super::is_real_dir(&dir.join(UNITS)))
}

/// The profile directories of `build_dir`: `<dir>/<profile>`, and
/// `<dir>/<target triple>/<profile>`. Never through a link.
pub fn profiles(build_dir: &Path) -> Vec<PathBuf> {
    let mut profiles = Vec::new();
    for dir in super::subdirs(build_dir) {
        if is_profile(&dir) {
            profiles.push(dir);
        } else {
            profiles.extend(
                super::subdirs(&dir)
                    .into_iter()
                    .filter(|dir| is_profile(dir)),
            );
        }
    }
    profiles.sort();
    profiles
}

/// The directories of the units in `profile` that have one of their own
/// (cargo 1.100): each `build/<package>/<hash>/` holding `fingerprint/`.
/// A build script's directory of cargo 1.99, `build/<package>-<hash>/`,
/// is not one, whatever the script wrote in its `out/`.
pub fn units(profile: &Path) -> Vec<PathBuf> {
    let mut units: Vec<PathBuf> = super::subdirs(&profile.join(UNITS))
        .iter()
        .flat_map(|package| super::subdirs(package))
        .filter(|unit| {
            unit.file_name()
                .is_some_and(|name| is_unit_hash(&name.to_string_lossy()))
                && super::is_real_dir(&unit.join(UNIT_FINGERPRINT))
        })
        .collect();
    units.sort();
    units
}

/// Whether `name` is how cargo names a unit's directory from 1.100: its
/// hash, sixteen hex digits.
pub fn is_unit_hash(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dirs(root: &Path, paths: &[&str]) {
        for path in paths {
            std::fs::create_dir_all(root.join(path)).expect("create a directory");
        }
    }

    #[test]
    fn profiles_are_found_in_both_layouts_and_under_a_triple() {
        let dir = tempfile::tempdir().expect("dir");
        let build = dir.path();
        dirs(
            build,
            &[
                // Through 1.99.
                "debug/.fingerprint/app-0123456789abcdef",
                "debug/deps",
                "aarch64-apple-ios/release/.fingerprint",
                // From 1.100.
                "release/build/app/0123456789abcdef/fingerprint",
                "x86_64-unknown-test/debug/build",
                // Neither: heli's own, cargo's scratch, an empty triple.
                ".heli/build",
                "tmp",
                "wasm32-unknown-unknown",
            ],
        );
        assert_eq!(
            profiles(build),
            [
                build.join("aarch64-apple-ios").join("release"),
                build.join("debug"),
                build.join("release"),
                build.join("x86_64-unknown-test").join("debug"),
            ]
        );
    }

    #[test]
    fn a_unit_has_a_fingerprint_directory_of_its_own() {
        let dir = tempfile::tempdir().expect("dir");
        let profile = dir.path().join("debug");
        dirs(
            &profile,
            &[
                "build/app/0123456789abcdef/fingerprint",
                "build/app/0123456789abcdef/out",
                "build/app/fedcba9876543210/fingerprint",
                "build/cc/00112233445566ff/fingerprint",
                // A build script of cargo 1.99, whatever is in its `out/`.
                "build/app-0123456789abcdef/out/fingerprint",
            ],
        );
        let units_dir = profile.join("build");
        assert_eq!(
            units(&profile),
            [
                units_dir.join("app").join("0123456789abcdef"),
                units_dir.join("app").join("fedcba9876543210"),
                units_dir.join("cc").join("00112233445566ff"),
            ]
        );
        assert!(is_unit_hash("0123456789abcdef"));
        assert!(!is_unit_hash("out"));
        assert!(!is_unit_hash("0123456789abcde"));
    }
}
