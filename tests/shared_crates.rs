//! Shared crates (docs/build-store.md#shared-crates, #139): with `[store]
//! shared_crates = true`, a dependency that is not a local package is
//! compiled once per store, and every build directory links the same files.
//!
//! The dependency is vendored (a Cargo directory source), so that the tests
//! build offline; cargo treats it as it treats a registry crate. It has a
//! build script that generates code into `OUT_DIR` and sets a variable for
//! the compiler, the inputs that differ between build directories.

mod support;

use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};
use support::{Fixture, assert_success};

fn write(path: &Path, bytes: impl AsRef<[u8]>) {
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("create a directory");
    std::fs::write(path, bytes).expect("write a file");
}

fn quoted(path: &Path) -> String {
    serde_json::to_string(&path.to_string_lossy()).expect("a JSON string")
}

/// The vendored packages, as a Cargo directory source in `<fixture>/vendor`:
/// `heli-shared-dep`, with a build script, and `cc`, which that build script
/// uses, as the build scripts of real crates do.
fn vendor(fixture: &Fixture) -> PathBuf {
    let root = fixture.path("vendor");
    vendored(
        &root.join("cc"),
        &[
            (
                "Cargo.toml",
                "[package]\nname='cc'\nversion='1.0.0'\nedition='2021'\n",
            ),
            ("src/lib.rs", "pub fn generated() -> u32 { 5 }\n"),
        ],
    );
    vendored(
        &root.join("heli-shared-dep"),
        &[
            (
                "Cargo.toml",
                "[package]\nname='heli-shared-dep'\nversion='1.0.0'\nedition='2021'\nbuild='build.rs'\n\
                 [build-dependencies]\ncc='=1.0.0'\n",
            ),
            (
                "build.rs",
                "fn main() {\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    \
                 let generated = format!(\"pub const GENERATED: u32 = {};\", cc::generated());\n    \
                 std::fs::write(format!(\"{out}/generated.rs\"), generated).unwrap();\n    \
                 println!(\"cargo::rustc-env=HELI_SHARED_DEP=7\");\n}\n",
            ),
            (
                "src/lib.rs",
                "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\n\
                 pub fn value() -> u32 { GENERATED + env!(\"HELI_SHARED_DEP\").parse::<u32>().unwrap() }\n",
            ),
        ],
    );
    vendored(
        &root.join("heli-script-dep"),
        &[
            (
                "Cargo.toml",
                "[package]\nname='heli-script-dep'\nversion='1.0.0'\nedition='2021'\nbuild='build.rs'\n\
                 [build-dependencies]\ncc='=1.0.0'\n",
            ),
            ("build.rs", SCRIPT),
            (
                "src/lib.rs",
                "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\n\
                 pub fn value() -> u32 { GENERATED + env!(\"HELI_SCRIPT_DEP\").parse::<u32>().unwrap() }\n",
            ),
        ],
    );
    vendored(
        &root.join("heli-links-sys"),
        &[
            (
                "Cargo.toml",
                "[package]\nname='heli-links-sys'\nversion='1.0.0'\nedition='2021'\n\
                 links='heli_links'\nbuild='build.rs'\n",
            ),
            (
                "build.rs",
                "fn main() {\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    \
                 let flavor = std::env::var(\"HELI_TEST_FLAVOR\").unwrap_or_default();\n    \
                 std::fs::create_dir_all(format!(\"{out}/include\")).unwrap();\n    \
                 std::fs::write(format!(\"{out}/include/flavor.h\"), flavor).unwrap();\n    \
                 println!(\"cargo::rerun-if-env-changed=HELI_TEST_FLAVOR\");\n    \
                 println!(\"cargo:include={out}/include\");\n}\n",
            ),
            ("src/lib.rs", ""),
        ],
    );
    vendored(
        &root.join("heli-links-user"),
        &[
            (
                "Cargo.toml",
                "[package]\nname='heli-links-user'\nversion='1.0.0'\nedition='2021'\n\
                 build='build.rs'\n[dependencies]\nheli-links-sys='=1.0.0'\n",
            ),
            (
                "build.rs",
                "use std::io::Write;\n\
                 fn main() {\n    let out = std::env::var(\"OUT_DIR\").unwrap();\n    \
                 if let Ok(runs) = std::env::var(\"HELI_TEST_SCRIPT_RUNS\") {\n        \
                 let mut runs = std::fs::OpenOptions::new().create(true).append(true)\
                 .open(runs).unwrap();\n        runs.write_all(b\"run\\n\").unwrap();\n    }\n    \
                 let include = std::env::var(\"DEP_HELI_LINKS_INCLUDE\").unwrap();\n    \
                 let flavor = std::fs::read_to_string(format!(\"{include}/flavor.h\")).unwrap();\n    \
                 std::fs::write(format!(\"{out}/seen.txt\"), flavor).unwrap();\n    \
                 println!(\"cargo::rerun-if-changed=build.rs\");\n}\n",
            ),
            ("src/lib.rs", "pub fn value() -> u32 { 12 }\n"),
        ],
    );
    root
}

/// The build script of `heli-script-dep`: it adds a line to the file
/// `HELI_TEST_SCRIPT_RUNS` names each time it runs, watches
/// `HELI_TEST_FLAVOR`, and writes into `OUT_DIR` generated code, a text
/// file that names `OUT_DIR`, and a file that is not text.
const SCRIPT: &str = r#"use std::io::Write;

fn main() {
    let out = std::env::var("OUT_DIR").unwrap();
    if let Ok(runs) = std::env::var("HELI_TEST_SCRIPT_RUNS") {
        let mut runs = std::fs::OpenOptions::new().create(true).append(true).open(runs).unwrap();
        runs.write_all(b"run\n").unwrap();
    }
    let flavor = std::env::var("HELI_TEST_FLAVOR").unwrap_or_default();
    let generated = format!("pub const GENERATED: u32 = {};", cc::generated());
    std::fs::write(format!("{out}/generated.rs"), generated).unwrap();
    std::fs::write(format!("{out}/where.txt"), &out).unwrap();
    std::fs::create_dir_all(format!("{out}/nested/empty")).unwrap();
    std::fs::write(format!("{out}/nested/data.bin"), [0xffu8, 0x00, 0x01]).unwrap();
    std::fs::write(format!("{out}/flavor.txt"), &flavor).unwrap();
    println!("cargo::rerun-if-env-changed=HELI_TEST_FLAVOR");
    println!("cargo::rustc-env=HELI_SCRIPT_DEP=7");
    println!("cargo::rustc-link-search=native={out}");
    eprintln!("the script of heli-script-dep ran in {out}");
}
"#;

/// Writes the vendored package in `package`: `files`, and their checksums.
fn vendored(package: &Path, files: &[(&str, &str)]) {
    let mut checksums = serde_json::Map::new();
    for (name, text) in files {
        write(&package.join(name), text);
        checksums.insert(
            (*name).to_owned(),
            format!("{:x}", Sha256::digest(text.as_bytes())).into(),
        );
    }
    write(
        &package.join(".cargo-checksum.json"),
        serde_json::json!({
            "files": checksums,
            "package": "1234567890abcdef1234567890abcdef1234567890abcdef1234567890abcdef"
        })
        .to_string(),
    );
}

/// A project `name` that depends on the vendored package
/// `heli-shared-dep`, with its own repository, building into the store.
fn project(fixture: &Fixture, name: &str, vendor: &Path) -> PathBuf {
    project_on(fixture, name, vendor, "heli-shared-dep")
}

/// A project `name` that depends on the vendored package `dependency`,
/// with its own repository, building into the store.
fn project_on(fixture: &Fixture, name: &str, vendor: &Path, dependency: &str) -> PathBuf {
    let root = fixture.path(name);
    write(
        &root.join("Cargo.toml"),
        format!(
            "[workspace]\n[package]\nname='consumer'\nversion='0.1.0'\nedition='2021'\n\
             [dependencies]\n{dependency}='=1.0.0'\n"
        ),
    );
    write(
        &root.join("src/lib.rs"),
        format!(
            "pub fn value() -> u32 {{ {}::value() }}\n\
             #[test] fn reads_the_dependency() {{ assert_eq!(value(), 12); }}\n",
            dependency.replace('-', "_")
        ),
    );
    let build_dir = fixture.path("store").join("{workspace-path-hash}");
    write(
        &root.join(".cargo/config.toml"),
        format!(
            "[source.crates-io]\nreplace-with='vendored'\n[source.vendored]\ndirectory={}\n\
             [build]\nbuild-dir={}\n",
            quoted(vendor),
            quoted(&build_dir)
        ),
    );
    // As a project has it: what cargo builds is not part of its sources.
    write(&root.join(".gitignore"), "target/\n");
    let git = std::process::Command::new("git")
        .args(["init", "--quiet"])
        .current_dir(&root)
        .output()
        .expect("run git init");
    assert_success(&git, "git init");
    root
}

/// Runs `cargo heli <args>` in `dir`, as a run of its own: two projects
/// here have the same sources, and heli would answer for the second with
/// the first one's saved verdict (docs/result-store.md).
fn heli_in(fixture: &Fixture, dir: &Path, args: &[&str]) {
    let output = fixture
        .heli(["--cache", "off"].into_iter().chain(args.iter().copied()))
        .current_dir(dir)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .expect("run heli");
    assert_success(&output, &format!("cargo heli {}", args.join(" ")));
}

/// Commits everything in `root`, as a worktree an agent has just made holds
/// the sources of a commit.
fn commit(root: &Path) {
    for args in [
        &["add", "-A"][..],
        &[
            "-c",
            "user.name=heli",
            "-c",
            "user.email=heli@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "--message",
            "sources",
        ],
    ] {
        let git = std::process::Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .expect("run git");
        assert_success(&git, "git commit");
    }
}

/// The entries of the store's shared crates, each with its record.
fn entries(store: &Path) -> Vec<(PathBuf, Value)> {
    let mut entries = Vec::new();
    let Ok(outer) = std::fs::read_dir(store.join(".crates")) else {
        return entries;
    };
    for outer in outer.filter_map(Result::ok) {
        let Ok(inner) = std::fs::read_dir(outer.path()) else {
            continue;
        };
        for entry in inner.filter_map(Result::ok) {
            if let Ok(bytes) = std::fs::read(entry.path().join("meta.json")) {
                entries.push((
                    entry.path(),
                    serde_json::from_slice(&bytes).expect("a record"),
                ));
            }
        }
    }
    entries
}

/// The libraries in the build directories of `store` named `name`, a prefix.
fn built(store: &Path, prefix: &str) -> Vec<PathBuf> {
    artifacts(store, prefix, ".rlib")
}

/// The files in the build directories of `store` whose names start with
/// `prefix` and end with `suffix`.
fn artifacts(store: &Path, prefix: &str, suffix: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![store.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == ".crates" || name == ".trash" {
                continue;
            }
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                pending.push(path);
            } else if name.starts_with(prefix) && name.ends_with(suffix) {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

/// Two projects build the same vendored crate: it is compiled once, and
/// both build directories link the entry's files; their tests pass; a
/// build again recompiles nothing; `gc` lists the entry, linked.
#[test]
fn a_dependency_is_compiled_once_and_linked_into_every_build_directory() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!(
        "[store]\npaths = ['{}']\nshared_crates = true\n",
        store.display()
    ));
    let vendor = vendor(&fixture);
    let first = project(&fixture, "first", &vendor);
    let second = project(&fixture, "second", &vendor);

    heli_in(&fixture, &first, &["build", "--quiet"]);
    heli_in(&fixture, &second, &["build", "--quiet"]);

    let shared: Vec<(PathBuf, Value)> = entries(&store)
        .into_iter()
        .filter(|(_, meta)| meta["crate_name"] == "heli_shared_dep")
        .collect();
    assert_eq!(shared.len(), 1, "one entry for the library: {shared:?}");
    let rlibs = built(&store, "libheli_shared_dep-");
    assert_eq!(rlibs.len(), 2, "{rlibs:?}");
    assert_eq!(
        std::fs::read(&rlibs[0]).expect("read"),
        std::fs::read(&rlibs[1]).expect("read")
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let first = std::fs::metadata(&rlibs[0]).expect("metadata");
        let second = std::fs::metadata(&rlibs[1]).expect("metadata");
        assert_eq!(first.ino(), second.ino(), "one file, linked twice");
        assert_eq!(first.nlink(), 3, "the entry's and two build directories'");
    }
    // What the wrapper did with each is on record.
    let log = std::fs::read_to_string(store.join(".crates").join("log")).expect("the log");
    let logged = |what: &str| {
        log.lines()
            .filter(|line| {
                line.split_whitespace()
                    .skip(1)
                    .take(2)
                    .eq([what, "heli_shared_dep"])
            })
            .count()
    };
    assert_eq!((logged("miss"), logged("hit")), (1, 1), "{log}");
    // The consumers' crates are their own.
    assert_eq!(built(&store, "libconsumer-").len(), 2);

    heli_in(&fixture, &first, &["test", "--quiet"]);
    heli_in(&fixture, &second, &["test", "--quiet"]);

    // Built again, nothing is compiled: the linked files keep their times,
    // and cargo finds each unit fresh.
    let consumers = built(&store, "libconsumer-");
    let times: Vec<_> = consumers
        .iter()
        .map(|path| {
            std::fs::metadata(path)
                .and_then(|meta| meta.modified())
                .expect("a time")
        })
        .collect();
    heli_in(&fixture, &first, &["build", "--quiet"]);
    heli_in(&fixture, &second, &["build", "--quiet"]);
    let again: Vec<_> = consumers
        .iter()
        .map(|path| {
            std::fs::metadata(path)
                .and_then(|meta| meta.modified())
                .expect("a time")
        })
        .collect();
    assert_eq!(times, again, "a build again recompiled the consumers");

    let output = fixture
        .heli(["gc", "--dry-run", "--json"])
        .output()
        .expect("run heli gc");
    assert_success(&output, "cargo heli gc --dry-run");
    let listing: Value = serde_json::from_slice(&output.stdout).expect("JSON");
    let entry = spelled(&shared[0].0);
    let listed = listing["dirs"]
        .as_array()
        .expect("dirs")
        .iter()
        .find(|dir| spelled(Path::new(dir["path"].as_str().expect("a path"))) == entry)
        .unwrap_or_else(|| panic!("the entry is not listed: {listing}"))
        .clone();
    assert_eq!(listed["kind"], "crate", "{listing}");
    assert_eq!(listed["state"], "live", "{listing}");
}

/// The directories named `.crates` below the build directories of `store`:
/// entries a build directory keeps to itself, which no other can link.
fn private_entries(store: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending: Vec<PathBuf> = std::fs::read_dir(store)
        .expect("read the store")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.file_name().is_some_and(|name| name != ".crates"))
        .collect();
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.filter_map(Result::ok) {
            if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            if entry.file_name() == ".crates" {
                found.push(entry.path());
            } else {
                pending.push(entry.path());
            }
        }
    }
    found.sort();
    found
}

/// cargo 1.100 keeps each unit in a directory named for its package, and
/// names a build script's files without a hash. A package named with two
/// hex digits (`cc`) and a build script are compiled once all the same, and
/// the build script each build directory links runs there.
#[test]
fn a_build_script_and_a_two_hex_digit_package_are_compiled_once() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!(
        "[store]\npaths = ['{}']\nshared_crates = true\n",
        store.display()
    ));
    let vendor = vendor(&fixture);
    let first = project(&fixture, "first", &vendor);
    let second = project(&fixture, "second", &vendor);

    heli_in(&fixture, &first, &["build", "--quiet"]);
    heli_in(&fixture, &second, &["build", "--quiet"]);

    let entries = entries(&store);
    let named = |name: &str| {
        entries
            .iter()
            .filter(|(_, meta)| meta["crate_name"] == name)
            .count()
    };
    assert_eq!(named("cc"), 1, "{entries:?}");
    assert_eq!(named("build_script_build"), 1, "{entries:?}");
    assert_eq!(private_entries(&store), Vec::<PathBuf>::new());

    heli_in(&fixture, &first, &["test", "--quiet"]);
    heli_in(&fixture, &second, &["test", "--quiet"]);
}

/// cargo sets the time of what a check wrote once the compiler exits. A
/// check in one build directory must leave the others as they were: a
/// check there again compiles nothing.
#[test]
fn a_check_in_one_build_directory_leaves_the_others_fresh() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!(
        "[store]\npaths = ['{}']\nshared_crates = true\n",
        store.display()
    ));
    let vendor = vendor(&fixture);
    let first = project(&fixture, "first", &vendor);
    let second = project(&fixture, "second", &vendor);
    let times = |store: &Path| -> Vec<std::time::SystemTime> {
        let consumers = artifacts(store, "libconsumer-", ".rmeta");
        assert_eq!(consumers.len(), 2, "{consumers:?}");
        consumers
            .iter()
            .map(|path| {
                std::fs::metadata(path)
                    .and_then(|meta| meta.modified())
                    .expect("a time")
            })
            .collect()
    };

    heli_in(&fixture, &first, &["check", "--quiet"]);
    heli_in(&fixture, &second, &["check", "--quiet"]);
    let shared = entries(&store)
        .iter()
        .filter(|(_, meta)| meta["crate_name"] == "heli_shared_dep")
        .count();
    assert_eq!(shared, 1, "the dependency is checked once");
    let checked = times(&store);

    heli_in(&fixture, &first, &["check", "--quiet"]);
    heli_in(&fixture, &second, &["check", "--quiet"]);
    assert_eq!(
        checked,
        times(&store),
        "a check again checked the consumers"
    );
}

/// With `shared_scripts`, the build script of a dependency runs once for
/// every build directory: the others get a copy of its `OUT_DIR`, with
/// their own path where a text file named the first one's, and what the
/// script printed. A variable the script watches is part of what a run is
/// kept for.
#[test]
fn a_build_script_runs_once_for_every_build_directory() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!(
        "[store]\npaths = ['{}']\nshared_crates = true\nshared_scripts = true\n",
        store.display()
    ));
    let vendor = vendor(&fixture);
    let first = project_on(&fixture, "first", &vendor, "heli-script-dep");
    let second = project_on(&fixture, "second", &vendor, "heli-script-dep");
    let runs = fixture.path("script-runs");
    let heli = |dir: &Path, command: &str, flavor: Option<&str>| {
        let mut heli = fixture.heli(["--cache", "off", command, "--quiet"]);
        heli.current_dir(dir)
            .env_remove("CARGO_TARGET_DIR")
            .env("HELI_TEST_SCRIPT_RUNS", &runs);
        if let Some(flavor) = flavor {
            heli.env("HELI_TEST_FLAVOR", flavor);
        }
        let output = heli.output().expect("run heli");
        assert_success(&output, &format!("cargo heli {command}"));
    };
    let ran = || {
        std::fs::read_to_string(&runs)
            .unwrap_or_default()
            .lines()
            .count()
    };
    // The `OUT_DIR` of the script in each build directory, and its flavor.
    let out_dirs = || -> Vec<(PathBuf, String)> {
        artifacts(&store, "where", ".txt")
            .iter()
            .map(|named| {
                let out = named.parent().expect("an OUT_DIR").to_path_buf();
                let flavor = std::fs::read_to_string(out.join("flavor.txt")).expect("a flavor");
                (out, flavor)
            })
            .collect()
    };

    heli(&first, "build", None);
    assert_eq!(ran(), 1);
    heli(&second, "build", None);
    assert_eq!(ran(), 1, "the second build directory ran the script again");

    let outs = out_dirs();
    assert_eq!(outs.len(), 2, "{outs:?}");
    assert_ne!(outs[0].0, outs[1].0);
    for (out, flavor) in &outs {
        let named = std::fs::read_to_string(out.join("where.txt")).expect("where.txt");
        assert_eq!(Path::new(&named), out, "a text file names its own OUT_DIR");
        assert_eq!(
            std::fs::read_to_string(out.join("generated.rs")).expect("generated.rs"),
            "pub const GENERATED: u32 = 5;"
        );
        assert_eq!(
            std::fs::read(out.join("nested").join("data.bin")).expect("data.bin"),
            [0xff, 0x00, 0x01]
        );
        assert!(out.join("nested").join("empty").is_dir());
        assert_eq!(flavor, "");
    }

    // What the script printed reached cargo in both: the tests read the
    // variable it set, and nothing runs again.
    heli(&first, "test", None);
    heli(&second, "test", None);
    assert_eq!(ran(), 1);

    // Built again, nothing is compiled: heli in the script's place is as
    // old as the script's program, no older than what the script depends
    // on (`cc`) and no newer than its run.
    let consumers = built(&store, "libconsumer-");
    let times = |files: &[PathBuf]| -> Vec<std::time::SystemTime> {
        files
            .iter()
            .map(|path| {
                std::fs::metadata(path)
                    .and_then(|meta| meta.modified())
                    .expect("a time")
            })
            .collect()
    };
    let compiled = times(&consumers);
    assert_eq!(compiled.len(), 2, "{consumers:?}");
    heli(&first, "build", None);
    heli(&second, "build", None);
    assert_eq!(
        compiled,
        times(&consumers),
        "a build again compiled the consumers"
    );
    assert_eq!(ran(), 1);

    // The variable it watches changes: cargo runs it again, once for both.
    heli(&second, "build", Some("salty"));
    assert_eq!(ran(), 2);
    heli(&first, "build", Some("salty"));
    assert_eq!(ran(), 2);
    assert!(out_dirs().iter().all(|(_, flavor)| flavor == "salty"));

    // Both runs are kept: without the variable again, the first serves.
    heli(&second, "build", None);
    assert_eq!(ran(), 2);
    let flavors: Vec<String> = out_dirs().into_iter().map(|(_, flavor)| flavor).collect();
    assert_eq!(flavors.iter().filter(|flavor| flavor.is_empty()).count(), 1);

    // What was done with the script's runs is said in the store's log.
    let log = std::fs::read_to_string(store.join(".crates").join("log")).expect("the log");
    for what in [
        "script-miss heli-script-dep no kept run",
        "script-miss heli-script-dep the variable HELI_TEST_FLAVOR differs",
        "script-hit heli-script-dep",
    ] {
        assert!(log.contains(what), "no `{what}` in:\n{log}");
    }
}

/// A script that reads what its dependency generated (`DEP_*` names a
/// directory in the build directory) is run again where that differs: the
/// variable says only where to look.
#[test]
fn a_script_runs_again_when_what_its_dependency_generated_differs() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!(
        "[store]\npaths = ['{}']\nshared_crates = true\nshared_scripts = true\n",
        store.display()
    ));
    let vendor = vendor(&fixture);
    let runs = fixture.path("script-runs");
    let build = |name: &str, flavor: &str| {
        let project = project_on(&fixture, name, &vendor, "heli-links-user");
        let output = fixture
            .heli(["--cache", "off", "build", "--quiet"])
            .current_dir(&project)
            .env_remove("CARGO_TARGET_DIR")
            .env("HELI_TEST_SCRIPT_RUNS", &runs)
            .env("HELI_TEST_FLAVOR", flavor)
            .output()
            .expect("run heli");
        assert_success(&output, "cargo heli build");
    };
    let ran = || {
        std::fs::read_to_string(&runs)
            .unwrap_or_default()
            .lines()
            .count()
    };
    let seen = || -> Vec<String> {
        let mut seen: Vec<String> = artifacts(&store, "seen", ".txt")
            .iter()
            .map(|path| std::fs::read_to_string(path).expect("seen.txt"))
            .collect();
        seen.sort();
        seen
    };

    build("first", "plain");
    build("second", "salty");
    assert_eq!(seen(), ["plain", "salty"], "a stale OUT_DIR was replayed");
    assert_eq!(ran(), 2);

    // The same headers in a third build directory: the first run serves.
    build("third", "plain");
    assert_eq!(seen(), ["plain", "plain", "salty"]);
    assert_eq!(ran(), 2, "the same dependency output ran the script again");
}

/// Without `shared_scripts`, each build directory runs the script itself.
#[test]
fn without_the_setting_each_build_directory_runs_the_script() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!(
        "[store]\npaths = ['{}']\nshared_crates = true\n",
        store.display()
    ));
    let vendor = vendor(&fixture);
    let runs = fixture.path("script-runs");
    for name in ["first", "second"] {
        let project = project_on(&fixture, name, &vendor, "heli-script-dep");
        let output = fixture
            .heli(["build", "--quiet"])
            .current_dir(&project)
            .env_remove("CARGO_TARGET_DIR")
            .env("HELI_TEST_SCRIPT_RUNS", &runs)
            .output()
            .expect("run heli");
        assert_success(&output, "cargo heli build");
    }
    let ran = std::fs::read_to_string(&runs).expect("the runs");
    assert_eq!(ran.lines().count(), 2);
}

/// The entries of the store's shared crates that are of the crate `name`.
fn entries_of(store: &Path, name: &str) -> usize {
    entries(store)
        .iter()
        .filter(|(_, meta)| meta["crate_name"] == name)
        .count()
}

/// With `shared_members`, a workspace's own crate is compiled once for
/// two worktrees whose sources are the same, and both link it. Where a
/// source differs, the crate is compiled there, and the first one's entry
/// serves a third worktree like the first.
#[test]
fn a_workspace_crate_is_compiled_once_for_worktrees_with_the_same_sources() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!(
        "[store]\npaths = ['{}']\nshared_crates = true\nshared_members = true\n",
        store.display()
    ));
    let vendor = vendor(&fixture);
    let first = project(&fixture, "first", &vendor);
    let second = project(&fixture, "second", &vendor);
    let third = project(&fixture, "third", &vendor);
    let fourth = project(&fixture, "fourth", &vendor);
    commit(&first);
    commit(&second);
    commit(&third);

    heli_in(&fixture, &first, &["build", "--quiet"]);
    assert_eq!(entries_of(&store, "consumer"), 1);
    heli_in(&fixture, &second, &["build", "--quiet"]);
    assert_eq!(
        entries_of(&store, "consumer"),
        1,
        "the second worktree compiled the crate again"
    );
    let rlibs = built(&store, "libconsumer-");
    assert_eq!(rlibs.len(), 2, "{rlibs:?}");
    assert_eq!(
        std::fs::read(&rlibs[0]).expect("read"),
        std::fs::read(&rlibs[1]).expect("read")
    );

    // One source differs in the third, not committed: its crate is its
    // own, and an edit in progress makes no entry.
    let edited = "pub fn value() -> u32 { heli_shared_dep::value() + 0 }\n\
                  #[test] fn reads_the_dependency() { assert_eq!(value(), 12); }\n";
    write(&third.join("src/lib.rs"), edited);
    heli_in(&fixture, &third, &["build", "--quiet"]);
    assert_eq!(entries_of(&store, "consumer"), 1);
    // Committed, the sources of the fourth are shared again.
    write(&fourth.join("src/lib.rs"), edited);
    commit(&fourth);
    heli_in(&fixture, &fourth, &["build", "--quiet"]);
    assert_eq!(entries_of(&store, "consumer"), 2);
    let rlibs = built(&store, "libconsumer-");
    assert_eq!(rlibs.len(), 4, "{rlibs:?}");

    // What was linked is what each worktree's sources say.
    for project in [&first, &second, &third, &fourth] {
        heli_in(&fixture, project, &["test", "--quiet"]);
    }
}

/// With `shared_scripts` too, the build script of a workspace's own crate
/// runs once for worktrees with the same sources. One that writes
/// something else on every run, as a generator that walks a hash map
/// does, then gives every worktree the same `OUT_DIR`, and the crate that
/// includes it is compiled once.
#[test]
fn a_workspace_crates_build_script_runs_once_for_worktrees_with_the_same_sources() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!(
        "[store]\npaths = ['{}']\nshared_crates = true\nshared_scripts = true\n\
         shared_members = true\n",
        store.display()
    ));
    let vendor = vendor(&fixture);
    let runs = fixture.path("script-runs");
    let script = "use std::io::Write;\n\
        fn main() {\n    \
        let out = std::env::var(\"OUT_DIR\").unwrap();\n    \
        let runs = std::env::var(\"HELI_TEST_SCRIPT_RUNS\").unwrap();\n    \
        let mut runs = std::fs::OpenOptions::new().create(true).append(true).open(runs).unwrap();\n    \
        runs.write_all(b\"run\\n\").unwrap();\n    \
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();\n    \
        let own = format!(\"// {}\\npub const OWN: u32 = 0;\\n\", now.as_nanos());\n    \
        std::fs::write(format!(\"{out}/own.rs\"), own).unwrap();\n    \
        println!(\"cargo::rerun-if-changed=build.rs\");\n}\n";
    let source = "include!(concat!(env!(\"OUT_DIR\"), \"/own.rs\"));\n\
        pub fn value() -> u32 { heli_shared_dep::value() + OWN }\n\
        #[test] fn reads_the_dependency() { assert_eq!(value(), 12); }\n";
    let heli = |dir: &Path, command: &str| {
        let output = fixture
            .heli(["--cache", "off", command, "--quiet"])
            .current_dir(dir)
            .env_remove("CARGO_TARGET_DIR")
            .env("HELI_TEST_SCRIPT_RUNS", &runs)
            .output()
            .expect("run heli");
        assert_success(&output, &format!("cargo heli {command}"));
    };
    let projects: Vec<PathBuf> = ["first", "second"]
        .iter()
        .map(|name| {
            let project = project(&fixture, name, &vendor);
            write(&project.join("build.rs"), script);
            write(&project.join("src/lib.rs"), source);
            commit(&project);
            project
        })
        .collect();
    for project in &projects {
        heli(project, "build");
    }

    let ran = std::fs::read_to_string(&runs).expect("the runs");
    assert_eq!(ran.lines().count(), 1, "the script ran in both worktrees");
    let libraries = entries(&store)
        .iter()
        .filter(|(_, meta)| {
            meta["files"].as_array().is_some_and(|files| {
                files.iter().any(|file| {
                    file.as_str()
                        .is_some_and(|file| file.starts_with("libconsumer-"))
                })
            })
        })
        .count();
    assert_eq!(libraries, 1, "the crate was compiled in both worktrees");
    let generated = artifacts(&store, "own", ".rs");
    assert_eq!(generated.len(), 2, "{generated:?}");
    assert_eq!(
        std::fs::read(&generated[0]).expect("read"),
        std::fs::read(&generated[1]).expect("read")
    );
    for project in &projects {
        heli(project, "test");
    }
}

/// A file git ignores is in no tree digest: a workspace package's script
/// that watches one is replayed only where it holds the same.
#[test]
fn a_workspace_script_runs_again_where_an_ignored_file_it_watches_differs() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!(
        "[store]\npaths = ['{}']\nshared_crates = true\nshared_scripts = true\n\
         shared_members = true\n",
        store.display()
    ));
    let vendor = vendor(&fixture);
    let script = "fn main() {\n    \
        let out = std::env::var(\"OUT_DIR\").unwrap();\n    \
        let text = std::fs::read_to_string(\".env\").unwrap();\n    \
        std::fs::write(format!(\"{out}/env.txt\"), text).unwrap();\n    \
        println!(\"cargo::rerun-if-changed=.env\");\n}\n";
    for (name, env) in [("first", "one"), ("second", "two")] {
        let project = project(&fixture, name, &vendor);
        write(&project.join(".gitignore"), "target/\n.env\n");
        write(&project.join(".env"), env);
        write(&project.join("build.rs"), script);
        commit(&project);
        heli_in(&fixture, &project, &["build", "--quiet"]);
    }
    let mut seen: Vec<String> = artifacts(&store, "env", ".txt")
        .iter()
        .map(|path| std::fs::read_to_string(path).expect("env.txt"))
        .collect();
    seen.sort();
    assert_eq!(seen, ["one", "two"]);

    // The setting goes, and heli stays in the script's place: the script is
    // still one of the workspace's, whose package is not immutable.
    fixture.configure(&format!(
        "[store]\npaths = ['{}']\nshared_crates = true\nshared_scripts = true\n",
        store.display()
    ));
    let first = fixture.path("first");
    for env in ["three", "four"] {
        write(&first.join(".env"), env);
        heli_in(&fixture, &first, &["build", "--quiet"]);
    }
    let seen: Vec<String> = artifacts(&store, "env", ".txt")
        .iter()
        .map(|path| std::fs::read_to_string(path).expect("env.txt"))
        .collect();
    assert!(seen.contains(&"four".to_owned()), "stale: {seen:?}");
}

/// What a crate reads without telling is as it is when it compiles, not as
/// it was when the run was keyed: where the sources changed meanwhile,
/// nothing is published under the key.
#[test]
fn a_crate_compiled_after_its_sources_changed_is_not_published() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!(
        "[store]\npaths = ['{}']\nshared_crates = true\nshared_members = true\n",
        store.display()
    ));
    let vendor = vendor(&fixture);
    let project = project(&fixture, "first", &vendor);
    // The script edits a source after the run is keyed and before the
    // crate compiles, as an agent does during a long build.
    write(
        &project.join("build.rs"),
        "fn main() {\n    \
         std::fs::write(\"template.txt\", \"edited\").unwrap();\n    \
         println!(\"cargo::rerun-if-changed=build.rs\");\n}\n",
    );
    write(&project.join("template.txt"), "as keyed");
    commit(&project);
    heli_in(&fixture, &project, &["build", "--quiet"]);

    assert_eq!(entries_of(&store, "consumer"), 0);
    let log = std::fs::read_to_string(store.join(".crates").join("log")).expect("the log");
    let why = "unshared consumer the sources changed since the run was keyed";
    assert!(log.contains(why), "no `{why}` in:\n{log}");
}

/// A workspace's own crate that compiles its directory in is another
/// crate in every worktree: it is never shared.
#[test]
fn a_workspace_crate_that_names_its_directory_is_compiled_in_every_worktree() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!(
        "[store]\npaths = ['{}']\nshared_crates = true\nshared_members = true\n",
        store.display()
    ));
    let vendor = vendor(&fixture);
    let source = "pub fn value() -> u32 { heli_shared_dep::value() }\n\
                  pub fn directory() -> &'static str { env!(\"CARGO_MANIFEST_DIR\") }\n\
                  #[test] fn names_its_own_directory() {\n    \
                  assert!(std::path::Path::new(directory()).join(\"Cargo.toml\").is_file());\n    \
                  assert_eq!(\n        \
                  std::fs::canonicalize(directory()).unwrap(),\n        \
                  std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap()\n    );\n}\n";
    for name in ["first", "second"] {
        let project = project(&fixture, name, &vendor);
        write(&project.join("src/lib.rs"), source);
        heli_in(&fixture, &project, &["build", "--quiet"]);
        // cargo runs a package's tests in the package's directory.
        heli_in(&fixture, &project, &["test", "--quiet"]);
    }
    assert_eq!(entries_of(&store, "consumer"), 0);
    assert_eq!(built(&store, "libconsumer-").len(), 2);
}

/// Without `shared_members`, a workspace's own crate is compiled in every
/// worktree.
#[test]
fn without_the_setting_a_workspace_crate_is_compiled_in_every_worktree() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!(
        "[store]\npaths = ['{}']\nshared_crates = true\n",
        store.display()
    ));
    let vendor = vendor(&fixture);
    for name in ["first", "second"] {
        let project = project(&fixture, name, &vendor);
        heli_in(&fixture, &project, &["build", "--quiet"]);
    }
    assert_eq!(entries_of(&store, "consumer"), 0);
    assert_eq!(built(&store, "libconsumer-").len(), 2);
}

/// Without the setting, nothing is shared.
#[test]
fn without_the_setting_nothing_is_shared() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!("[store]\npaths = ['{}']\n", store.display()));
    let vendor = vendor(&fixture);
    let first = project(&fixture, "first", &vendor);
    heli_in(&fixture, &first, &["build", "--quiet"]);
    assert_eq!(entries(&store).len(), 0);
    assert_eq!(built(&store, "libheli_shared_dep-").len(), 1);
}

fn spelled(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// A crate that compiles in a variable the key does not hold
/// (`option_env!`) has an entry for each value: none replaces another, and
/// a value seen before is linked, not compiled again.
#[test]
fn builds_that_differ_in_a_variable_keep_their_own_entries() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!(
        "[store]\npaths = ['{}']\nshared_crates = true\n",
        store.display()
    ));
    let vendor = vendor(&fixture);
    vendored(
        &vendor.join("heli-env-dep"),
        &[
            (
                "Cargo.toml",
                "[package]\nname='heli-env-dep'\nversion='1.0.0'\nedition='2021'\n",
            ),
            (
                "src/lib.rs",
                "pub fn value() -> u32 { if option_env!(\"HELI_TEST_X\").is_some() { 12 } else { 0 } }\n",
            ),
        ],
    );
    let build = |name: &str, x: &str| {
        let project = project_on(&fixture, name, &vendor, "heli-env-dep");
        let output = fixture
            .heli(["--cache", "off", "build", "--quiet"])
            .current_dir(&project)
            .env_remove("CARGO_TARGET_DIR")
            .env("HELI_TEST_X", x)
            .output()
            .expect("run heli");
        assert_success(&output, "cargo heli build");
    };
    build("first", "1");
    let first = entries(&store);
    build("second", "2");
    build("third", "1");

    assert_eq!(entries_of(&store, "heli_env_dep"), 2);
    let log = std::fs::read_to_string(store.join(".crates").join("log")).expect("the log");
    let logged = |what: &str| {
        log.lines()
            .filter(|line| {
                let mut words = line.split_whitespace().skip(1);
                words.next() == Some(what) && words.next() == Some("heli_env_dep")
            })
            .count()
    };
    assert_eq!((logged("miss"), logged("hit")), (2, 1), "{log}");
    for (entry, record) in &first {
        assert_eq!(
            entries(&store)
                .iter()
                .find(|(path, _)| path == entry)
                .map(|(_, record)| record),
            Some(record),
            "a published entry changed: {}",
            entry.display()
        );
    }
}

/// The daemon removes what a killed compilation left without `gc`, and
/// with no budget or floor to be over.
#[test]
fn the_daemon_removes_what_a_killed_compilation_left() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!("[store]\npaths = ['{}']\n", store.display()));
    let dead = store.join(".crates").join(".staging").join("1-dead");
    write(&dead.join("files").join("lib.rlib"), "partial");
    write(&dead.with_extension("lock"), "");

    let output = fixture
        .heli(["--cache", "off", "build", "--quiet", "-p", "echo-args"])
        .output()
        .expect("run heli");
    assert_success(&output, "cargo heli build");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while dead.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the leftover stays:\n{}",
            fixture.daemon_log()
        );
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// What a killed compilation left in the store's staging directory is
/// removed by `gc`; what a live one holds stays.
#[test]
fn gc_removes_what_a_killed_compilation_left() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!("[store]\npaths = ['{}']\n", store.display()));
    let staging = store.join(".crates").join(".staging");
    for name in ["1-dead", "2-live"] {
        write(
            &staging.join(name).join("files").join("lib.rlib"),
            "partial",
        );
    }
    write(&staging.join("1-dead.lock"), "");
    let live = std::fs::File::create(staging.join("2-live.lock")).expect("a lock");
    live.lock().expect("hold the lock");
    // The locks of keys: one of a key long without an entry, one held.
    let locks = store.join(".crates").join(".locks");
    let day_old = std::time::SystemTime::now() - std::time::Duration::from_secs(48 * 60 * 60);
    let [unused, held] = ["0123abcd", "4567ef01"].map(|key| {
        write(&locks.join(key), "");
        let lock = std::fs::File::options()
            .write(true)
            .open(locks.join(key))
            .expect("a lock");
        lock.set_modified(day_old).expect("date the lock");
        lock
    });
    held.lock().expect("hold the lock");
    drop(unused);

    let output = fixture.heli(["gc"]).output().expect("run heli gc");
    assert_success(&output, "cargo heli gc");

    assert!(!staging.join("1-dead").exists(), "the dead staging stayed");
    assert!(!staging.join("1-dead.lock").exists());
    assert!(!locks.join("0123abcd").exists(), "an unused lock stayed");
    assert!(locks.join("4567ef01").exists(), "a held lock was removed");
    assert!(
        staging.join("2-live").is_dir(),
        "a live staging was removed"
    );
}

/// A link slot is for linking: a build that finds everything it would link
/// in the store needs none.
#[test]
fn a_cache_hit_takes_no_link_slot() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!(
        "[store]\npaths = ['{}']\nshared_crates = true\n[pool]\nlink_slots = 1\n",
        store.display()
    ));
    let vendor = vendor(&fixture);
    let first = project(&fixture, "first", &vendor);
    let second = project(&fixture, "second", &vendor);
    heli_in(&fixture, &first, &["build", "--quiet"]);

    // The only slot is another's.
    let slots = fixture.state_dir().join("link-slots");
    std::fs::create_dir_all(&slots).expect("create the slots");
    let held = std::fs::File::create(slots.join("slot-0.lock")).expect("a slot");
    held.lock().expect("hold the slot");

    let mut build = fixture
        .heli(["--cache", "off", "build", "--quiet"])
        .current_dir(&second)
        .env_remove("CARGO_TARGET_DIR")
        .spawn()
        .expect("run heli");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    let finished = loop {
        if let Some(status) = build.try_wait().expect("wait for heli") {
            break Some(status);
        }
        if std::time::Instant::now() > deadline {
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };
    drop(held);
    let status = build.wait().expect("wait for heli");
    assert!(finished.is_some(), "cache hits waited for a link slot");
    assert!(status.success(), "cargo heli build: {status}");
}

/// A path of its worktree that a proc-macro compiles into a workspace's
/// own crate leaves no `env-dep` line: the crate is still not shared, so
/// that every worktree names its own directory.
#[test]
fn a_workspace_crate_a_proc_macro_compiled_a_path_into_is_not_shared() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!(
        "[store]\npaths = ['{}']\nshared_crates = true\nshared_members = true\n",
        store.display()
    ));
    let vendor = vendor(&fixture);
    for name in ["first", "second"] {
        let project = project(&fixture, name, &vendor);
        write(
            &project.join("Cargo.toml"),
            "[workspace]\n[package]\nname='consumer'\nversion='0.1.0'\nedition='2021'\n\
             [dependencies]\nheli-shared-dep='=1.0.0'\nhere={path='here'}\n",
        );
        write(
            &project.join("here/Cargo.toml"),
            "[package]\nname='here'\nversion='0.1.0'\nedition='2021'\n[lib]\nproc-macro=true\n",
        );
        write(
            &project.join("here/src/lib.rs"),
            "extern crate proc_macro;\n\
             #[proc_macro]\n\
             pub fn here(_: proc_macro::TokenStream) -> proc_macro::TokenStream {\n    \
             format!(\"{:?}\", std::env::var(\"CARGO_MANIFEST_DIR\").unwrap()).parse().unwrap()\n}\n",
        );
        write(
            &project.join("src/lib.rs"),
            "pub fn value() -> u32 { heli_shared_dep::value() }\n\
             pub fn directory() -> &'static str { here::here!() }\n\
             #[test] fn names_its_own_directory() {\n    \
             assert_eq!(\n        \
             std::fs::canonicalize(directory()).unwrap(),\n        \
             std::fs::canonicalize(std::env::current_dir().unwrap()).unwrap()\n    );\n}\n",
        );
        commit(&project);
        heli_in(&fixture, &project, &["build", "--quiet"]);
        heli_in(&fixture, &project, &["test", "--quiet"]);
    }
    assert_eq!(entries_of(&store, "consumer"), 0);
    // What compiles no path of its worktree in is still shared.
    assert_eq!(entries_of(&store, "here"), 1);
}

/// What sharing did for a run is said before its footer, kept in the run's
/// record, and summed up by `status`: a first build compiles each
/// dependency, a second worktree links them, and the consumer's own crate
/// is not shared.
#[test]
fn a_run_and_status_say_what_was_shared() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!(
        "[store]\npaths = ['{}']\nshared_crates = true\n",
        store.display()
    ));
    let vendor = vendor(&fixture);
    let first = project(&fixture, "first", &vendor);
    let second = project(&fixture, "second", &vendor);
    let build = |dir: &Path| -> String {
        let output = fixture
            .heli(["--cache", "off", "build"])
            .current_dir(dir)
            .env_remove("CARGO_TARGET_DIR")
            .output()
            .expect("run heli");
        assert_success(&output, "cargo heli build");
        String::from_utf8_lossy(&output.stderr).into_owned()
    };

    let compiled = build(&first);
    assert!(
        compiled.contains(
            "shared crates: 0 linked, 3 compiled, 1 not shareable (local crate 1)\ncargo-heli: r"
        ),
        "{compiled}"
    );
    let linked = build(&second);
    assert!(
        linked.contains("shared crates: 3 linked, 0 compiled, 1 not shareable (local crate 1)"),
        "{linked}"
    );

    let run = linked
        .rsplit("cargo heli log ")
        .next()
        .and_then(|rest| rest.split(')').next())
        .expect("the footer names the run");
    let log = fixture.heli(["log", run]).output().expect("run heli log");
    assert_success(&log, "cargo heli log");
    let log = String::from_utf8_lossy(&log.stderr);
    assert!(log.contains("shared crates: 3 linked"), "{log}");

    let status = fixture.status();
    assert_eq!(status["sharing"]["enabled"], true, "{status}");
    assert_eq!(status["sharing"]["hits"], 3, "{status}");
    assert_eq!(status["sharing"]["misses"], 3, "{status}");
    let text = fixture.heli(["status"]).output().expect("run heli status");
    assert_success(&text, "cargo heli status");
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(
        text.contains("sharing on, 50 % of 6 shared crates linked over the last hour"),
        "{text}"
    );
}

/// A test run builds and then tests: one line, with the build's counts.
#[test]
fn a_nextest_run_says_once_what_its_build_shared() {
    support::require_nextest();
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!(
        "[store]\npaths = ['{}']\nshared_crates = true\n",
        store.display()
    ));
    let vendor = vendor(&fixture);
    let first = project(&fixture, "first", &vendor);
    let second = project(&fixture, "second", &vendor);
    heli_in(&fixture, &first, &["build"]);

    let output = fixture
        .heli(["--cache", "off", "nextest", "run"])
        .current_dir(&second)
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .expect("run heli");
    assert_success(&output, "cargo heli nextest run");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr.matches("shared crates:").count(), 1, "{stderr}");
    // The consumer twice: its library and its test harness.
    assert!(
        stderr.contains("shared crates: 3 linked, 0 compiled, 2 not shareable (local crate 2)"),
        "{stderr}"
    );
}

/// `doctor` reads the stores and their owners: with sharing off, two
/// worktrees of one repository that build in a store are reported.
#[test]
fn doctor_reports_sharing_off_where_two_worktrees_build() {
    let fixture = Fixture::new("basic");
    let store = fixture.path("store");
    fixture.configure(&format!("[store]\npaths = ['{}']\n", store.display()));
    let vendor = vendor(&fixture);
    let first = project(&fixture, "first", &vendor);
    commit(&first);
    let second = fixture.path("second");
    let git = std::process::Command::new("git")
        .args(["worktree", "add", "--quiet"])
        .arg(&second)
        .current_dir(&first)
        .output()
        .expect("run git worktree add");
    assert_success(&git, "git worktree add");
    heli_in(&fixture, &first, &["build"]);
    heli_in(&fixture, &second, &["build"]);

    let output = fixture
        .heli(["doctor", "--json"])
        .current_dir(&first)
        .output()
        .expect("run heli doctor");
    assert_success(&output, "cargo heli doctor --json");
    let report: Value = serde_json::from_slice(&output.stdout).expect("a JSON report");
    let off = report["findings"]
        .as_array()
        .expect("findings")
        .iter()
        .find(|finding| finding["id"] == "sharing-off")
        .unwrap_or_else(|| panic!("no sharing-off in {report}"));
    let message = off["message"].as_str().expect("a message");
    assert!(message.contains("2 worktrees"), "{message}");
}
