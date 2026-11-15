//! Content identity before Git's clean filters: what the compiler reads.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use sha2::{Digest, Sha256};

pub fn digest(path: &Path) -> io::Result<String> {
    digest_reader(&mut File::open(path)?)
}

pub fn digest_reader(reader: &mut impl Read) -> io::Result<String> {
    let mut hash = Sha256::new();
    let mut bytes = [0; 16 * 1024];
    loop {
        let count = reader.read(&mut bytes)?;
        if count == 0 {
            break;
        }
        hash.update(&bytes[..count]);
    }
    Ok(hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// The digests of `paths`, in their order, read on several threads.
///
/// The first read of a file just written (a worktree just made) waits for
/// whatever scans it: an antivirus takes milliseconds for each, one file at
/// a time for one reader, and the waits of several readers overlap. For a
/// workspace of five thousand files that is the difference between most of
/// a minute and a second or two.
pub fn digests(paths: &[std::path::PathBuf]) -> Vec<io::Result<String>> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Readers beyond this many no longer shorten the wait.
    const READERS: usize = 32;
    let readers = std::thread::available_parallelism()
        .map_or(4, std::num::NonZero::get)
        .clamp(1, READERS)
        .min(paths.len().max(1));
    let next = AtomicUsize::new(0);
    let mut digests: Vec<Option<io::Result<String>>> = paths.iter().map(|_| None).collect();
    std::thread::scope(|scope| {
        let readers: Vec<_> = (0..readers)
            .map(|_| {
                scope.spawn(|| {
                    let mut read = Vec::new();
                    while let Some((at, path)) = Some(next.fetch_add(1, Ordering::Relaxed))
                        .and_then(|at| Some((at, paths.get(at)?)))
                    {
                        read.push((at, digest(path)));
                    }
                    read
                })
            })
            .collect();
        for reader in readers {
            match reader.join() {
                Ok(read) => {
                    for (at, digest) in read {
                        digests[at] = Some(digest);
                    }
                }
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
    });
    digests
        .into_iter()
        .map(|digest| digest.unwrap_or_else(|| Err(io::Error::other("the file was not read"))))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digests_come_in_the_order_of_their_paths() {
        let dir = crate::test_tmp::tempdir();
        let mut paths = Vec::new();
        for name in 0..200 {
            let path = dir.path().join(format!("file-{name}"));
            std::fs::write(&path, format!("content {name}")).expect("write a file");
            paths.push(path);
        }
        paths.insert(100, dir.path().join("absent"));
        let digests = digests(&paths);
        assert_eq!(digests.len(), paths.len());
        for (path, read) in paths.iter().zip(&digests) {
            match digest(path) {
                Ok(expected) => {
                    assert_eq!(read.as_ref().ok(), Some(&expected), "{}", path.display())
                }
                Err(_) => assert!(read.is_err(), "{}", path.display()),
            }
        }
        assert!(digests[100].is_err());
        assert!(super::digests(&[]).is_empty());
    }
}
