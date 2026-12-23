//! Private writable Cargo homes, optionally selecting immutable dependencies.
//!
//! The caller verifies that the selected Cargo supports config includes
//! (the supported profile is Cargo 1.99+). Includes keep the original home
//! configuration at home precedence and preserve its relative-path origin.
//! Generated homes are published once, never rewritten under another run.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::dependencies::Epoch;

/// The file that marks a private Cargo home as one, in it.
pub const MARKER: &str = ".heli-private-home.json";
const CREDENTIALS: [&str; 2] = ["credentials", "credentials.toml"];

pub struct Prepared {
    /// Keeps an optional source epoch leased until the run is handed off.
    pub epoch: Option<Epoch>,
    pub home: PathBuf,
    /// The caller preserves Cargo's external-tool search using this bin dir.
    pub original_home: PathBuf,
}

#[derive(Deserialize, Serialize)]
struct Marker {
    schema: u32,
    original_home: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    epoch_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    epoch_identity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    home_identity: Option<String>,
    config_digest: String,
}

/// Prepare with the invoking client's environment, before replacing Cargo
/// home. `home_base` belongs to heli's private state, outside epoch GC.
pub fn prepare(epoch_path: Option<&Path>, home_base: &Path) -> Result<Prepared, String> {
    let home_base = absolute(home_base)?;
    let cwd = std::env::current_dir().map_err(|error| format!("cannot read cwd: {error}"))?;
    let current = current_home(&cwd)?;
    let marker = read_marker(&current)?;
    if let Some(marker) = &marker {
        validate_home(&current, marker)?;
    }
    let selected = epoch_path.or_else(|| {
        marker
            .as_ref()
            .and_then(|marker| marker.epoch_path.as_deref())
    });
    let epoch = selected.map(Epoch::open).transpose()?;
    // Nested heli invocations retain their parent's exact home, even from
    // a generated workspace or after the original credentials are rotated.
    if let Some(marker) = &marker
        && marker.epoch_path.as_deref() == epoch.as_ref().map(Epoch::path)
        && marker.epoch_identity.as_deref() == epoch.as_ref().map(Epoch::identity)
    {
        return Ok(Prepared {
            original_home: marker.original_home.clone(),
            home: current,
            epoch,
        });
    }
    let original = marker.map_or(current, |marker| marker.original_home);
    let workspace = absolute(&crate::worktree::of(&cwd))?;
    let home = match &epoch {
        Some(epoch) => publish(
            &original,
            &workspace,
            epoch.path(),
            epoch.identity(),
            epoch.config(),
            &home_base,
        )?,
        None => publish_context(&original, &workspace, None, &home_base)?,
    };
    // Whose the home is, for the build store (`crate::store::home`): the
    // home of a removed worktree is retired. Not for an epoch's home, which
    // the epoch's own GC covers.
    if epoch.is_none()
        && let Err(error) = crate::store::home::record_use(&home, &workspace, crate::clock::now())
    {
        eprintln!(
            "cargo-heli: cannot record the worktree of Cargo home {}: {error}",
            home.display()
        );
    }
    Ok(Prepared {
        epoch,
        home,
        original_home: original,
    })
}

/// Detect a validated context inherited from a managed parent. Its exact home
/// takes precedence over changed defaults and a generated child's directory.
pub fn inherited() -> Result<bool, String> {
    if std::env::var_os("CARGO_HOME").is_none_or(|home| home.is_empty()) {
        return Ok(false);
    }
    let cwd = std::env::current_dir().map_err(|error| format!("cannot read cwd: {error}"))?;
    let current = current_home(&cwd)?;
    match read_marker(&current)? {
        Some(marker) => {
            validate_home(&current, &marker)?;
            Ok(true)
        }
        None => Ok(false),
    }
}

fn current_home(cwd: &Path) -> Result<PathBuf, String> {
    let home = std::env::var_os("CARGO_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
            std::env::var_os(name)
                .filter(|path| !path.is_empty())
                .map(|home| PathBuf::from(home).join(".cargo"))
        })
        .ok_or("cannot locate the original Cargo home; set CARGO_HOME")?;
    std::path::absolute(cwd.join(home))
        .map(|path| plain_path(&path))
        .map_err(|error| format!("cannot resolve Cargo home: {error}"))
}

fn absolute(path: &Path) -> Result<PathBuf, String> {
    let path = std::path::absolute(path)
        .map_err(|error| format!("cannot resolve {}: {error}", path.display()))?;
    Ok(crate::store::simplified(
        &fs::canonicalize(&path).unwrap_or(path),
    ))
}

fn read_marker(home: &Path) -> Result<Option<Marker>, String> {
    let path = home.join(MARKER);
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(format!(
                "cannot inspect private Cargo home metadata: {error}"
            ));
        }
        Ok(_) => {}
    }
    // Do not trust a forged marker in a shared/writable home to redirect
    // the original credential/config selection, even when switching epochs.
    check_private(home)?;
    check_private(&path)?;
    let bytes = fs::read(&path)
        .map_err(|error| format!("cannot read private Cargo home metadata: {error}"))?;
    let marker: Marker = serde_json::from_slice(&bytes)
        .map_err(|_| format!("invalid private Cargo home metadata in {}", home.display()))?;
    let compact_identity_valid = marker.home_identity.as_deref().is_some_and(|identity| {
        identity.len() == 64
            && identity
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            && home.file_name().and_then(|name| name.to_str()) == Some(&identity[..32])
    });
    if !matches!(marker.schema, 1..=3)
        || !marker.original_home.is_absolute()
        || marker.epoch_path.is_some() != marker.epoch_identity.is_some()
        || (marker.schema == 1 && marker.epoch_path.is_none())
        || (marker.schema == 3 && (marker.epoch_path.is_some() || !compact_identity_valid))
    {
        return Err(format!(
            "unsupported private Cargo home metadata in {}",
            home.display()
        ));
    }
    Ok(Some(marker))
}

fn optional(path: &Path) -> Result<Option<Vec<u8>>, String> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("cannot inspect {}: {error}", path.display())),
        Ok(_) => fs::read(path)
            .map(Some)
            .map_err(|error| format!("cannot read {}: {error}", path.display())),
    }
}

fn config(
    original: &Path,
    epoch_config: Option<&Path>,
) -> Result<(String, Option<Vec<u8>>), String> {
    // Cargo prefers legacy config over config.toml, but includes accept
    // only .toml. Copying/rebasing a legacy file would change path origins.
    match fs::symlink_metadata(original.join("config")) {
        Ok(_) => {
            return Err(format!(
                "isolated Cargo homes cannot preserve legacy Cargo home config {}; \
                 migrate it to config.toml (keeping its directory) before opting in",
                original.join("config").display()
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("cannot inspect Cargo home config: {error}")),
    }
    let original_config = original.join("config.toml");
    let original_bytes = optional(&original_config)?;
    let mut included = Vec::new();
    if original_bytes.is_some() {
        included.push(path_text(&original_config)?);
    }
    if let Some(epoch_config) = epoch_config {
        included.push(path_text(epoch_config)?);
    }
    let array = serde_json::to_string(&included).expect("paths serialize");
    Ok((format!("include = {array}\n"), original_bytes))
}

fn path_text(path: &Path) -> Result<String, String> {
    plain_path(path)
        .into_os_string()
        .into_string()
        .map_err(|_| "isolated Cargo home configuration paths must be valid Unicode".to_owned())
}

/// Strip only a verbatim prefix: canonicalizing a symlinked config file or
/// Cargo home would relocate its relative configuration. Cargo includes
/// treat the question mark in that Windows prefix as a glob.
fn plain_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        let mut components = path.components();
        if let Some(Component::Prefix(prefix)) = components.next() {
            let root = match prefix.kind() {
                Prefix::VerbatimDisk(drive) => {
                    Some(PathBuf::from(format!("{}:\\", char::from(drive))))
                }
                Prefix::VerbatimUNC(server, share) => server
                    .to_str()
                    .zip(share.to_str())
                    .map(|(server, share)| PathBuf::from(format!(r"\\{server}\{share}\"))),
                _ => None,
            };
            if let Some(root) = root {
                return components
                    .filter(|component| *component != Component::RootDir)
                    .fold(root, |path, component| path.join(component));
            }
        }
    }
    path.to_path_buf()
}

fn publish(
    original: &Path,
    workspace: &Path,
    epoch_path: &Path,
    epoch_identity: &str,
    epoch_config: &Path,
    home_base: &Path,
) -> Result<PathBuf, String> {
    publish_context(
        original,
        workspace,
        Some(EpochSource {
            path: epoch_path,
            identity: epoch_identity,
            config: epoch_config,
        }),
        home_base,
    )
}

struct EpochSource<'a> {
    path: &'a Path,
    identity: &'a str,
    config: &'a Path,
}

fn publish_context(
    original: &Path,
    workspace: &Path,
    epoch: Option<EpochSource<'_>>,
    home_base: &Path,
) -> Result<PathBuf, String> {
    let (generated, original_config) = config(original, epoch.as_ref().map(|epoch| epoch.config))?;
    let credentials = CREDENTIALS
        .iter()
        .map(|name| optional(&original.join(name)))
        .collect::<Result<Vec<_>, _>>()?;
    let epoch_bytes = epoch
        .as_ref()
        .map(|epoch| fs::read(epoch.config))
        .transpose()
        .map_err(|error| format!("cannot read dependency epoch configuration: {error}"))?
        .unwrap_or_default();
    let mut identity = Sha256::new();
    for bytes in [
        if epoch.is_some() {
            b"heli-private-cargo-home-v1".as_slice()
        } else {
            b"heli-private-native-cargo-home-v1".as_slice()
        },
        original.as_os_str().as_encoded_bytes(),
        workspace.as_os_str().as_encoded_bytes(),
        epoch.as_ref().map_or("", |epoch| epoch.identity).as_bytes(),
        generated.as_bytes(),
        &epoch_bytes,
    ] {
        field(&mut identity, bytes);
    }
    for bytes in std::iter::once(&original_config).chain(credentials.iter()) {
        field(&mut identity, &[u8::from(bytes.is_some())]);
        field(&mut identity, bytes.as_deref().unwrap_or_default());
    }
    let full_identity = hex(&identity.finalize());
    let name = if epoch.is_some() {
        full_identity.as_str()
    } else {
        &full_identity[..32]
    };
    private_dir(home_base)?;
    // The first invocation may resolve a not-yet-created base lexically
    // (for example /var on macOS); subsequent invocations canonicalize it.
    // Expose the same physical spelling from the first publication onward.
    // Original config paths above deliberately retain their lexical origin.
    let home_base = absolute(home_base)?;
    let home = home_base.join(name);
    let marker = Marker {
        schema: if epoch.is_some() { 2 } else { 3 },
        original_home: original.to_path_buf(),
        epoch_path: epoch.as_ref().map(|epoch| epoch.path.to_path_buf()),
        epoch_identity: epoch.as_ref().map(|epoch| epoch.identity.to_owned()),
        home_identity: epoch.is_none().then_some(full_identity),
        config_digest: digest(generated.as_bytes()),
    };
    if home.exists() {
        validate_home(&home, &marker)?;
        return Ok(home);
    }
    let stage = Stage::create(&home_base)?;
    private_file(&stage.0.join("config.toml"), generated.as_bytes())?;
    private_file(
        &stage.0.join(MARKER),
        &serde_json::to_vec(&marker).expect("private home metadata serializes"),
    )?;
    for (name, bytes) in CREDENTIALS.iter().zip(credentials) {
        if let Some(bytes) = bytes {
            private_file(&stage.0.join(name), &bytes)?;
        }
    }
    if epoch.is_none() {
        harvest_crate_cache(&home_base, original);
        seed_crate_cache(&home_base, original, &stage.0);
    }
    if let Err(error) = fs::rename(&stage.0, &home)
        && !home.exists()
    {
        return Err(format!("cannot publish private Cargo home: {error}"));
    }
    // A concurrent preparer may have won publication. It has the same
    // immutable inputs; validate it without rewriting any active files.
    validate_home(&home, &marker)?;
    Ok(home)
}

/// Hard-links downloaded `.crate` archives from existing non-busy isolated
/// homes of `original` into `<home_base>/.crate-cache/<hash>/` (#131).
/// Never modifies or removes anything in an existing home; best-effort.
///
/// Only an archive its home has unpacked is shared. cargo takes any
/// non-empty file for a finished download, so one cut short (a killed cargo,
/// a full disk) would fail every home seeded with it; unpacking it fails,
/// and so never leaves the `.cargo-ok` looked for here.
///
/// A home whose every archive is in the cache is noted in it
/// ([`crate::store::home::HARVESTED`]) with the state of its registry
/// directories, and is not walked again until they change: on a host of
/// many homes each new one walked them all.
fn harvest_crate_cache(home_base: &Path, original: &Path) {
    let cache = crate::store::home::crate_cache(home_base, original);
    let noted = cache.join(crate::store::home::HARVESTED);
    let before: BTreeMap<String, String> = fs::read(&noted)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let mut harvested = BTreeMap::new();
    let mut carried = HashSet::new();
    let mut walked = Vec::new();
    for other in crate::store::home::find_in(home_base) {
        let Ok(Some(marker)) = read_marker(&other) else {
            continue;
        };
        if marker.epoch_path.is_some() || marker.original_home != original {
            continue;
        }
        let name = other
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        let stamp = registry_stamp(&other);
        if let (Some(name), Some(stamp)) = (&name, &stamp)
            && before.get(name) == Some(stamp)
        {
            harvested.insert(name.clone(), stamp.clone());
            carried.insert(name.clone());
            continue;
        }
        if crate::store::home::busy(&other) {
            continue;
        }
        let relied = harvest_home(&other, &cache);
        if let (Some(name), Some(stamp), Some(relied)) = (name, stamp, relied) {
            walked.push((name, stamp, relied));
        }
    }
    // Whole only if what it relied on in the cache is there still: pruning
    // may have taken it meanwhile, and the home's own copy is to be shared.
    for (name, stamp, relied) in walked {
        if relied.iter().all(|archive| archive.is_file()) {
            harvested.insert(name, stamp);
        }
    }
    // Pruning drops the note: what was carried over from it may be stale.
    if !before.is_empty() && !noted.exists() {
        harvested.retain(|name, _| !carried.contains(name));
    }
    if harvested != before
        && (!harvested.is_empty() || noted.exists())
        && let Ok(json) = serde_json::to_vec(&harvested)
        && fs::create_dir_all(&cache).is_ok()
    {
        let _ = crate::atomic::write(&noted, &json);
    }
}

/// Links into `cache` the archives of `home` it has not, each one its home
/// unpacked; the cached archives the home's others are, when every one of
/// them is in it, and `None` when one is not (not unpacked, not linked, or
/// not read).
fn harvest_home(home: &Path, cache: &Path) -> Option<Vec<PathBuf>> {
    let mut whole = true;
    let mut relied = Vec::new();
    let registries = fs::read_dir(home.join("registry").join("cache")).ok()?;
    for registry in registries {
        let Ok(registry) = registry else {
            whole = false;
            continue;
        };
        match registry.file_type() {
            Ok(kind) if kind.is_dir() => {}
            Ok(_) => continue,
            Err(_) => {
                whole = false;
                continue;
            }
        }
        let Ok(files) = fs::read_dir(registry.path()) else {
            whole = false;
            continue;
        };
        let dst_dir = cache.join(registry.file_name());
        let unpacked = home.join("registry").join("src").join(registry.file_name());
        // Read once: on a host of many homes, most are cached already.
        let cached: HashSet<_> = fs::read_dir(&dst_dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name())
            .collect();
        for file in files {
            let Ok(file) = file else {
                whole = false;
                continue;
            };
            match file.file_type() {
                Ok(kind) if kind.is_file() => {}
                Ok(_) => continue,
                Err(_) => {
                    whole = false;
                    continue;
                }
            }
            let src = file.path();
            if src.extension().and_then(|ext| ext.to_str()) != Some("crate") {
                continue;
            }
            let dst = dst_dir.join(file.file_name());
            if cached.contains(&file.file_name()) {
                relied.push(dst);
                continue;
            }
            let complete = src.file_stem().is_some_and(|package| {
                fs::metadata(unpacked.join(package).join(".cargo-ok")).is_ok_and(|ok| ok.len() > 0)
            });
            if !complete
                || fs::create_dir_all(&dst_dir).is_err()
                || fs::hard_link(&src, &dst).is_err()
            {
                whole = false;
            }
        }
    }
    whole.then_some(relied)
}

/// How long a registry directory is left unchanged before its state is
/// noted: a change in the same tick of the file system's clock would not
/// show.
#[cfg(not(test))]
const SETTLE: std::time::Duration = std::time::Duration::from_secs(2);
#[cfg(test)]
const SETTLE: std::time::Duration = std::time::Duration::from_millis(50);

/// The state of `home`'s registry directories (`registry/cache/<registry>`,
/// where cargo downloads, and `registry/src/<registry>`, where it unpacks),
/// as their names and times of change; `None` while one of them changed in
/// the last [`SETTLE`], or cannot be read.
fn registry_stamp(home: &Path) -> Option<String> {
    let now = std::time::SystemTime::now();
    let mut parts = Vec::new();
    for side in ["cache", "src"] {
        let Ok(entries) = fs::read_dir(home.join("registry").join(side)) else {
            continue;
        };
        for entry in entries {
            let entry = entry.ok()?;
            // Of the directory itself: what Windows lists of it in its
            // parent is updated late.
            let changed = fs::metadata(entry.path()).ok()?.modified().ok()?;
            if now.duration_since(changed).map_or(true, |age| age < SETTLE) {
                return None;
            }
            let nanos = changed
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_nanos();
            parts.push(format!(
                "{side}/{}={nanos}",
                entry.file_name().to_string_lossy()
            ));
        }
    }
    parts.sort();
    Some(parts.join(";"))
}

/// Hard-links cached `.crate` archives for `original` into `stage`'s
/// `registry/cache/` before publication (#131). Best-effort: failures never
/// block home creation, and `registry/src` and package-cache locks remain
/// private to each worktree.
fn seed_crate_cache(home_base: &Path, original: &Path, stage: &Path) {
    let cache = crate::store::home::crate_cache(home_base, original);
    let Ok(registries) = fs::read_dir(&cache) else {
        return;
    };
    for registry in registries.filter_map(Result::ok) {
        if !registry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(files) = fs::read_dir(registry.path()) else {
            continue;
        };
        let dst_dir = stage
            .join("registry")
            .join("cache")
            .join(registry.file_name());
        for file in files.filter_map(Result::ok) {
            if !file.file_type().is_ok_and(|kind| kind.is_file()) {
                continue;
            }
            let src = file.path();
            if src.extension().and_then(|ext| ext.to_str()) != Some("crate") {
                continue;
            }
            if fs::create_dir_all(&dst_dir).is_ok() {
                let _ = fs::hard_link(&src, dst_dir.join(file.file_name()));
            }
        }
    }
}

fn field(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_le_bytes());
    hash.update(bytes);
}

fn digest(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn validate_home(home: &Path, expected: &Marker) -> Result<(), String> {
    let actual = read_marker(home)?.ok_or("private Cargo home has no publication metadata")?;
    if actual.original_home != expected.original_home
        || actual.epoch_path != expected.epoch_path
        || actual.epoch_identity != expected.epoch_identity
        || actual.config_digest != expected.config_digest
        || actual.home_identity != expected.home_identity
    {
        return Err("private Cargo home publication does not match its selected inputs".to_owned());
    }
    let bytes = optional(&home.join("config.toml"))?
        .ok_or("private Cargo home configuration is missing")?;
    if digest(&bytes) != expected.config_digest {
        return Err("private Cargo home configuration was changed after publication".to_owned());
    }
    check_private(home)?;
    for name in ["config.toml", MARKER, CREDENTIALS[0], CREDENTIALS[1]] {
        let path = home.join(name);
        if path.exists() {
            check_private(&path)?;
        }
    }
    Ok(())
}

fn private_dir(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create Cargo home parent directory: {error}"))?;
    }
    match private_new_dir(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(format!(
                "cannot create private Cargo home directory: {error}"
            ));
        }
    }
    check_private(path)
}

fn private_new_dir(path: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        windows::create_dir(path)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(any(windows, unix)))]
    {
        fs::create_dir(path)
    }
}

fn private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    #[cfg(windows)]
    let opened = windows::create_file(path);
    #[cfg(unix)]
    let opened = {
        use std::os::unix::fs::OpenOptionsExt;
        File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    };
    #[cfg(not(any(windows, unix)))]
    let opened = File::options().write(true).create_new(true).open(path);
    opened
        .and_then(|mut file| file.write_all(bytes))
        .map_err(|error| format!("cannot publish private Cargo home file: {error}"))
}

fn check_private(path: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot inspect private Cargo home: {error}"))?;
    if metadata.file_type().is_symlink() {
        return Err("private Cargo home entries cannot be symbolic links".to_owned());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err("private Cargo home entries cannot be reparse points".to_owned());
        }
        windows::check(path, metadata.is_dir()).map_err(|error| error.to_string())?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.permissions().mode() & 0o077 != 0
        {
            return Err(
                "private Cargo home entries must be accessible only to their owner".to_owned(),
            );
        }
    }
    Ok(())
}

/// Only unpublished files created here are removed. A published home is
/// immutable and may belong to another live command; it is never cleaned here.
struct Stage(PathBuf);

impl Stage {
    fn create(base: &Path) -> Result<Self, String> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let time = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        for _ in 0..32 {
            let path = base.join(format!(
                ".stage-{}-{time}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match private_new_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(format!("cannot stage private Cargo home: {error}")),
            }
        }
        Err("cannot allocate a private Cargo home staging directory".to_owned())
    }
}

/// A restrictive descriptor is supplied at creation, not applied after
/// credentials have briefly inherited a custom state's Users-readable ACL.
#[cfg(windows)]
mod windows {
    use super::*;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{
        ERROR_SUCCESS, GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW,
        SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
        GetSecurityDescriptorControl, GetSecurityDescriptorOwner, OWNER_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_NORMAL,
    };

    struct Descriptor(PSECURITY_DESCRIPTOR);

    impl Descriptor {
        fn new(sddl: &str) -> io::Result<Self> {
            let sddl = wide(Path::new(sddl));
            let mut descriptor = null_mut();
            // SAFETY: a terminated SDDL string and a descriptor out-pointer.
            if unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut descriptor,
                    null_mut(),
                )
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(descriptor))
        }

        fn owner_only() -> io::Result<Self> {
            let sid = crate::ipc::user_sid()?;
            Self::new(&format!("O:{sid}D:P(A;OICI;FA;;;{sid})"))
        }

        fn attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.0,
                bInheritHandle: 0,
            }
        }
    }

    impl Drop for Descriptor {
        fn drop(&mut self) {
            // SAFETY: allocated by an Advapi32 security-information API.
            unsafe { LocalFree(self.0) };
        }
    }

    fn wide(path: &Path) -> Vec<u16> {
        path.as_os_str().encode_wide().chain([0]).collect()
    }

    pub(super) fn create_dir(path: &Path) -> io::Result<()> {
        let security = Descriptor::owner_only()?;
        let name = wide(path);
        // SAFETY: the name and non-inheritable security attributes are valid.
        if unsafe { CreateDirectoryW(name.as_ptr(), &security.attributes()) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn create_file(path: &Path) -> io::Result<File> {
        let security = Descriptor::owner_only()?;
        let name = wide(path);
        // SAFETY: CREATE_NEW never opens/replaces another run's file. Owner
        // and protected DACL apply before any secret bytes can be written.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_WRITE,
                0,
                &security.attributes(),
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new file handle, owned from here on.
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    pub(super) fn check(path: &Path, directory: bool) -> io::Result<()> {
        let name = wide(path);
        let mut owner = null_mut();
        let mut dacl = null_mut();
        let mut descriptor = null_mut();
        // SAFETY: the returned pointers live in descriptor, freed below.
        let status = unsafe {
            GetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                null_mut(),
                &mut dacl,
                null_mut(),
                &mut descriptor,
            )
        };
        if status != ERROR_SUCCESS {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let descriptor = Descriptor(descriptor);
        let user = Descriptor::owner_only()?;
        let mut expected_owner = null_mut();
        let mut defaulted = 0;
        let mut control = 0;
        let mut revision = 0;
        // SAFETY: both descriptors are valid; all SID/ACL pointers remain live.
        let safe = unsafe {
            GetSecurityDescriptorOwner(user.0, &mut expected_owner, &mut defaulted) != 0
                && !owner.is_null()
                && EqualSid(owner, expected_owner) != 0
                && !dacl.is_null()
                && GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) != 0
                && (!directory || control & SE_DACL_PROTECTED != 0)
        };
        if !safe {
            return Err(denied());
        }
        // Accept only standard allow ACEs for this user, never NULL DACLs,
        // Everyone/Users, unknown conditional ACEs, or group ownership.
        let count = unsafe { (*dacl).AceCount };
        if count == 0 {
            return Err(denied());
        }
        for index in 0..u32::from(count) {
            let mut entry = null_mut();
            // SAFETY: GetAce validates the index and gives an ACE in dacl.
            unsafe {
                if GetAce(dacl, index, &mut entry) == 0 {
                    return Err(io::Error::last_os_error());
                }
                let header = &*entry.cast::<ACE_HEADER>();
                if header.AceType != 0 {
                    return Err(denied());
                }
                let sid = (&raw const (*entry.cast::<ACCESS_ALLOWED_ACE>()).SidStart)
                    .cast_mut()
                    .cast();
                if EqualSid(sid, expected_owner) == 0 {
                    return Err(denied());
                }
                if directory && header.AceFlags & 3 != 3 {
                    return Err(denied());
                }
            }
        }
        Ok(())
    }

    fn denied() -> io::Error {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "private Cargo home requires its user's owner-only directory/file ACL",
        )
    }

    #[cfg(test)]
    pub(super) fn readable_by_users(path: &Path, create: bool) {
        use windows_sys::Win32::Security::{PROTECTED_DACL_SECURITY_INFORMATION, SetFileSecurityW};
        let sid = crate::ipc::user_sid().unwrap();
        let descriptor =
            Descriptor::new(&format!("O:{sid}D:P(A;OICI;FA;;;{sid})(A;OICI;GRGX;;;BU)")).unwrap();
        let name = wide(path);
        // SAFETY: test-owned path only, with deliberately readable security.
        let ok = unsafe {
            if create {
                CreateDirectoryW(name.as_ptr(), &descriptor.attributes())
            } else {
                SetFileSecurityW(
                    name.as_ptr(),
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    descriptor.0,
                )
            }
        };
        assert_ne!(ok, 0, "{}", io::Error::last_os_error());
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf, PathBuf) {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("original");
        let epoch = temp.path().join("epoch");
        fs::create_dir_all(&original).unwrap();
        fs::create_dir_all(&epoch).unwrap();
        fs::write(
            epoch.join("config.toml"),
            "[source.crates-io]\nreplace-with='frozen'\n",
        )
        .unwrap();
        fs::write(
            original.join("config.toml"),
            "[build]\ntarget-dir='relative-target'\n",
        )
        .unwrap();
        fs::write(
            original.join("credentials"),
            "[registry]\ntoken='legacy-secret'\n",
        )
        .unwrap();
        fs::write(
            original.join("credentials.toml"),
            "[registry]\ntoken='current-secret'\n",
        )
        .unwrap();
        let homes = temp.path().join("homes");
        (temp, original, epoch, homes)
    }

    fn select(original: &Path, epoch: &Path, homes: &Path, workspace: &Path) -> PathBuf {
        publish(
            original,
            workspace,
            epoch,
            "epoch-id",
            &epoch.join("config.toml"),
            homes,
        )
        .unwrap()
    }

    #[test]
    fn stable_homes_keep_credentials_private_and_never_overwrite_an_active_home() {
        let (temp, original, epoch, homes) = setup();
        let home = select(&original, &epoch, &homes, temp.path());
        let generated = fs::read_to_string(home.join("config.toml")).unwrap();
        let included: toml::Table = toml::from_str(&generated).unwrap();
        let paths = included["include"].as_array().unwrap();
        assert_eq!(
            Path::new(paths[0].as_str().unwrap()),
            original.join("config.toml")
        );
        assert_eq!(
            Path::new(paths[1].as_str().unwrap()),
            epoch.join("config.toml")
        );
        for name in CREDENTIALS {
            assert_eq!(
                fs::read(home.join(name)).unwrap(),
                fs::read(original.join(name)).unwrap()
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::metadata(home.join(name)).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }
        // Model cargo login rotating this private home's credential. A
        // concurrent preparer must not replace it with the original token.
        fs::write(home.join("credentials.toml"), "private rotation").unwrap();
        assert_eq!(select(&original, &epoch, &homes, temp.path()), home);
        assert_eq!(
            fs::read_to_string(home.join("credentials.toml")).unwrap(),
            "private rotation"
        );
        fs::write(original.join("credentials.toml"), "new original credential").unwrap();
        let refreshed = select(&original, &epoch, &homes, temp.path());
        assert_ne!(refreshed, home);
        assert_eq!(
            fs::read_to_string(refreshed.join("credentials.toml")).unwrap(),
            "new original credential"
        );
        assert_eq!(
            fs::read_to_string(home.join("credentials.toml")).unwrap(),
            "private rotation"
        );
    }

    #[test]
    fn independent_worktrees_have_independent_package_cache_homes() {
        let (temp, original, epoch, homes) = setup();
        let first = select(&original, &epoch, &homes, &temp.path().join("first"));
        let second = select(&original, &epoch, &homes, &temp.path().join("second"));
        assert_ne!(first, second);
    }

    #[cfg(unix)]
    #[test]
    fn first_publication_and_reuse_expose_the_same_home_through_a_parent_alias() {
        let (temp, original, _, _) = setup();
        let real = temp.path().join("real-state");
        fs::create_dir(&real).unwrap();
        let alias = temp.path().join("state-alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        let base = alias.join("dependency-homes");
        assert!(!base.exists());
        let first =
            publish_context(&original, temp.path(), None, &absolute(&base).unwrap()).unwrap();
        let reused =
            publish_context(&original, temp.path(), None, &absolute(&base).unwrap()).unwrap();
        assert_eq!(first, reused);
        assert_eq!(
            first,
            crate::store::simplified(&fs::canonicalize(&first).unwrap())
        );
        let config: toml::Table =
            toml::from_str(&fs::read_to_string(first.join("config.toml")).unwrap()).unwrap();
        assert_eq!(
            Path::new(config["include"][0].as_str().unwrap()),
            original.join("config.toml")
        );
    }

    #[test]
    fn native_homes_reuse_private_writable_cache_without_touching_original() {
        let (temp, original, _, homes) = setup();
        let home = publish_context(&original, temp.path(), None, &homes).unwrap();
        let cache = home.join("registry/cache/local-cache-entry");
        fs::create_dir_all(cache.parent().unwrap()).unwrap();
        fs::write(&cache, "private cached bytes").unwrap();
        let reused = publish_context(&original, temp.path(), None, &homes).unwrap();
        assert_eq!(home, reused);
        assert_eq!(fs::read_to_string(cache).unwrap(), "private cached bytes");
        assert!(!original.join("registry").exists());
        assert!(!original.join(".package-cache").exists());
        let marker = read_marker(&home).unwrap().unwrap();
        assert!(marker.epoch_path.is_none());
        assert!(marker.epoch_identity.is_none());
        assert_eq!(marker.schema, 3);
        assert_eq!(marker.home_identity.as_ref().unwrap().len(), 64);
        assert_eq!(home.file_name().unwrap().len(), 32);
        let config: toml::Table =
            toml::from_str(&fs::read_to_string(home.join("config.toml")).unwrap()).unwrap();
        assert_eq!(config["include"].as_array().unwrap().len(), 1);
        assert_eq!(
            Path::new(config["include"][0].as_str().unwrap()),
            original.join("config.toml")
        );
        for name in CREDENTIALS {
            check_private(&home.join(name)).unwrap();
            assert_eq!(
                fs::read(home.join(name)).unwrap(),
                fs::read(original.join(name)).unwrap()
            );
        }
        let other =
            publish_context(&original, &temp.path().join("other-worktree"), None, &homes).unwrap();
        assert_ne!(home, other);
        assert!(!other.join("registry").exists());
    }

    #[test]
    fn native_credential_rotation_publishes_without_overwriting_live_home() {
        let (temp, original, _, homes) = setup();
        let previous = publish_context(&original, temp.path(), None, &homes).unwrap();
        let before = fs::read(previous.join("credentials.toml")).unwrap();
        fs::write(
            original.join("credentials.toml"),
            "[registry]\ntoken='rotated'\n",
        )
        .unwrap();
        let next = publish_context(&original, temp.path(), None, &homes).unwrap();
        assert_ne!(previous, next);
        assert_eq!(fs::read(previous.join("credentials.toml")).unwrap(), before);
        assert_eq!(
            fs::read(next.join("credentials.toml")).unwrap(),
            fs::read(original.join("credentials.toml")).unwrap()
        );
        validate_home(&previous, &read_marker(&previous).unwrap().unwrap()).unwrap();
    }

    #[test]
    fn version_one_epoch_homes_remain_readable_and_reusable() {
        let (temp, original, epoch, homes) = setup();
        let home = select(&original, &epoch, &homes, temp.path());
        let path = home.join(MARKER);
        let mut marker: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        marker["schema"] = 1.into();
        fs::write(path, marker.to_string()).unwrap();
        assert_eq!(read_marker(&home).unwrap().unwrap().schema, 1);
        assert_eq!(select(&original, &epoch, &homes, temp.path()), home);
    }

    #[test]
    fn compact_home_prefix_collisions_refuse_reuse_without_overwriting() {
        let (temp, original, _, homes) = setup();
        let home = publish_context(&original, temp.path(), None, &homes).unwrap();
        let path = home.join(MARKER);
        let mut marker = read_marker(&home).unwrap().unwrap();
        let identity = marker.home_identity.as_mut().unwrap();
        let last = if identity.ends_with('0') { "1" } else { "0" };
        identity.replace_range(63..64, last);
        let changed = serde_json::to_vec(&marker).unwrap();
        fs::write(&path, &changed).unwrap();
        // Valid compact spelling, but another complete identity: the
        // preparer must compare all 256 bits before trusting cached files.
        assert!(read_marker(&home).is_ok());
        let error = publish_context(&original, temp.path(), None, &homes).unwrap_err();
        assert!(error.contains("does not match"), "{error}");
        assert_eq!(fs::read(path).unwrap(), changed);
    }

    #[test]
    fn compact_homes_require_a_complete_identity_and_matching_prefix() {
        let (temp, original, _, homes) = setup();
        let home = publish_context(&original, temp.path(), None, &homes).unwrap();
        let path = home.join(MARKER);
        let marker = read_marker(&home).unwrap().unwrap();
        let valid = marker.home_identity.unwrap();
        for invalid in [
            None,
            Some("a".repeat(63)),
            Some("G".repeat(64)),
            Some(format!(
                "{}{}",
                if valid.starts_with('0') { "1" } else { "0" },
                &valid[1..]
            )),
        ] {
            let mut marker: Marker = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            marker.home_identity = invalid;
            fs::write(&path, serde_json::to_vec(&marker).unwrap()).unwrap();
            assert!(read_marker(&home).is_err());
        }
    }

    #[test]
    fn version_two_native_homes_remain_valid_at_their_original_path() {
        let (temp, original, _, homes) = setup();
        let compact = publish_context(&original, temp.path(), None, &homes).unwrap();
        let mut marker = read_marker(&compact).unwrap().unwrap();
        let legacy = homes.join(marker.home_identity.take().unwrap());
        marker.schema = 2;
        fs::write(compact.join(MARKER), serde_json::to_vec(&marker).unwrap()).unwrap();
        fs::rename(compact, &legacy).unwrap();
        let inherited = read_marker(&legacy).unwrap().unwrap();
        validate_home(&legacy, &inherited).unwrap();
        assert_eq!(inherited.schema, 2);
        assert!(inherited.home_identity.is_none());
        assert!(legacy.exists());
    }

    #[cfg(windows)]
    #[test]
    fn include_paths_use_plain_absolute_names_instead_of_verbatim_globs() {
        let (temp, original, epoch, homes) = setup();
        let epoch = fs::canonicalize(epoch).unwrap();
        let original = fs::canonicalize(original).unwrap();
        let home = select(&original, &epoch, &homes, temp.path());
        let config: toml::Table =
            toml::from_str(&fs::read_to_string(home.join("config.toml")).unwrap()).unwrap();
        for value in config["include"].as_array().unwrap() {
            let text = value.as_str().unwrap();
            assert!(
                !text.contains('?'),
                "Cargo would treat this include as a glob: {text}"
            );
            assert!(Path::new(text).is_absolute());
            assert!(Path::new(text).is_file());
        }
    }

    #[test]
    fn legacy_home_config_is_refused_instead_of_changing_relative_paths() {
        let (temp, original, epoch, homes) = setup();
        fs::write(original.join("config"), "[build]\ntarget-dir='legacy'\n").unwrap();
        let error = publish(
            &original,
            temp.path(),
            &epoch,
            "epoch-id",
            &epoch.join("config.toml"),
            &homes,
        )
        .unwrap_err();
        assert!(error.contains("legacy Cargo home config"), "{error}");
        assert!(!homes.exists());
    }

    #[test]
    fn concurrent_preparers_publish_one_complete_home() {
        let (temp, original, epoch, homes) = setup();
        let selected = std::thread::scope(|scope| {
            let mut workers = Vec::new();
            for _ in 0..8 {
                workers.push(scope.spawn(|| select(&original, &epoch, &homes, temp.path())));
            }
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert!(selected.iter().all(|home| *home == selected[0]));
        assert_eq!(fs::read_dir(&homes).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn readable_state_parent_cannot_expose_credentials_and_unsafe_homes_are_refused() {
        let (temp, original, epoch, _) = setup();
        let shared = temp.path().join("users-readable-state");
        windows::readable_by_users(&shared, true);
        assert!(check_private(&shared).is_err());
        let homes = shared.join("homes");
        let home = select(&original, &epoch, &homes, temp.path());
        // The protected directory boundary and each credential's own ACL
        // are independently validated, despite the weak parent ACL.
        check_private(&homes).unwrap();
        check_private(&home).unwrap();
        for name in CREDENTIALS {
            check_private(&home.join(name)).unwrap();
            assert_eq!(
                fs::read(home.join(name)).unwrap(),
                fs::read(original.join(name)).unwrap()
            );
        }
        windows::readable_by_users(&home, false);
        let result = publish(
            &original,
            temp.path(),
            &epoch,
            "epoch-id",
            &epoch.join("config.toml"),
            &homes,
        );
        assert!(
            result.is_err(),
            "a previously exposed home must not be reused"
        );
        assert_eq!(
            fs::read(home.join("credentials")).unwrap(),
            fs::read(original.join("credentials")).unwrap()
        );
    }

    /// A home harvested whole is not walked again for the next new home
    /// until its registry changes (#131: 67 homes, some 42k archives, were
    /// walked for each new worktree).
    #[test]
    fn a_harvested_home_is_walked_again_only_once_it_changes() {
        let temp = crate::test_tmp::tempdir();
        let state_dir = temp.path().join("state");
        let homes = state_dir.join(crate::store::home::BASE);
        let original = temp.path().join("orig-cargo");
        fs::create_dir_all(&original).unwrap();
        let worktree = |name: &str| {
            let path = temp.path().join(name);
            fs::create_dir_all(&path).unwrap();
            path
        };
        let registry = "index.crates.io-1949cf8c6b5b557f";
        let home_a = publish_context(&original, &worktree("wt-a"), None, &homes).unwrap();
        let download = |package: &str| {
            let cache = home_a.join("registry").join("cache").join(registry);
            fs::create_dir_all(&cache).unwrap();
            fs::write(cache.join(format!("{package}.crate")), package).unwrap();
            let unpacked = home_a
                .join("registry")
                .join("src")
                .join(registry)
                .join(package);
            fs::create_dir_all(&unpacked).unwrap();
            fs::write(unpacked.join(".cargo-ok"), b"{\"v\":1}").unwrap();
        };
        download("serde-1.0.210");
        std::thread::sleep(SETTLE * 2);
        let cache = crate::store::home::crate_cache(&homes, &original).join(registry);
        publish_context(&original, &worktree("wt-b"), None, &homes).unwrap();
        assert!(cache.join("serde-1.0.210.crate").is_file());

        // Taken from the cache: home a, unchanged, is not looked at again.
        fs::remove_file(cache.join("serde-1.0.210.crate")).unwrap();
        publish_context(&original, &worktree("wt-c"), None, &homes).unwrap();
        assert!(
            !cache.join("serde-1.0.210.crate").exists(),
            "an unchanged home harvested whole is not walked"
        );

        // A new download in it changes its registry: it is walked again.
        std::thread::sleep(SETTLE * 2);
        download("toml-0.8.0");
        publish_context(&original, &worktree("wt-d"), None, &homes).unwrap();
        assert!(cache.join("toml-0.8.0.crate").is_file());
        assert!(cache.join("serde-1.0.210.crate").is_file());
    }

    #[test]
    fn isolated_homes_share_crate_cache_via_hard_links() {
        let temp = crate::test_tmp::tempdir();
        let state_dir = temp.path().join("state");
        let homes = state_dir.join(crate::store::home::BASE);
        let original = temp.path().join("orig-cargo");
        let wt_a = temp.path().join("wt-a");
        let wt_b = temp.path().join("wt-b");
        fs::create_dir_all(&original).unwrap();
        fs::create_dir_all(&wt_a).unwrap();
        fs::create_dir_all(&wt_b).unwrap();

        let home_a = publish_context(&original, &wt_a, None, &homes).unwrap();
        let reg_dir = home_a
            .join("registry")
            .join("cache")
            .join("index.crates.io-1949cf8c6b5b557f");
        fs::create_dir_all(&reg_dir).unwrap();
        let crate_a = reg_dir.join("serde-1.0.210.crate");
        fs::write(&crate_a, b"fake-crate-archive-bytes").unwrap();
        // cargo writes this once it has unpacked the whole archive.
        let unpacked = home_a
            .join("registry")
            .join("src")
            .join("index.crates.io-1949cf8c6b5b557f")
            .join("serde-1.0.210");
        fs::create_dir_all(&unpacked).unwrap();
        fs::write(unpacked.join(".cargo-ok"), b"{\"v\":1}").unwrap();
        // A download cut short is never unpacked.
        fs::write(reg_dir.join("half-1.0.0.crate"), b"trunc").unwrap();

        let home_b = publish_context(&original, &wt_b, None, &homes).unwrap();
        let crate_b = home_b
            .join("registry")
            .join("cache")
            .join("index.crates.io-1949cf8c6b5b557f")
            .join("serde-1.0.210.crate");
        assert!(
            crate_b.is_file(),
            "second home should be seeded with .crate"
        );
        assert_eq!(fs::read(&crate_b).unwrap(), b"fake-crate-archive-bytes");

        assert!(
            !crate_b.with_file_name("half-1.0.0.crate").exists(),
            "an archive no cargo unpacked is not shared"
        );

        let cached = crate::store::home::crate_cache(&homes, &original)
            .join("index.crates.io-1949cf8c6b5b557f")
            .join("serde-1.0.210.crate");
        assert!(cached.is_file(), "shared .crate-cache should hold the file");

        // Removing both homes leaves the cached file with 1 link, which
        // pruning reclaims once its age threshold passes.
        fs::remove_dir_all(&home_a).unwrap();
        fs::remove_dir_all(&home_b).unwrap();
        crate::store::home::prune_crate_cache(&state_dir, 0);
        assert!(
            !cached.exists(),
            "unreferenced .crate file should be pruned"
        );
    }
}
