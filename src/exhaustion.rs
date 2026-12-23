//! The signs, in a compiler's output, that it could not get memory: on
//! Windows, that the host ran out of commit (docs/failure-modes.md). rustc
//! reports a crate file it cannot map as E0786 "found invalid metadata
//! files" or "only metadata stub found", and a failed allocation aborts the
//! process, so without a name for it the failure reads as damaged artifacts.

use crate::protocol::Channel;

/// What a line, or a run, shows of memory running out.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Signs {
    /// Says so by itself: Windows' commit limit (os error 1455,
    /// `STATUS_COMMITMENT_LIMIT`).
    pub certain: bool,
    /// Says so only when memory was short then: a crate file that could not
    /// be mapped (rustc drops the error, and a torn file may not map either),
    /// a failed allocation (any program's, of any size; damaged metadata can
    /// ask for an absurd one), a missing sysroot metadata, or an abort.
    pub possible: bool,
}

/// How a line says that memory ran out: Windows limits commit.
pub const RAN_OUT: &str = if cfg!(windows) {
    "the host ran out of commit"
} else {
    "the host ran out of memory"
};

/// `STATUS_COMMITMENT_LIMIT` and `STATUS_STACK_BUFFER_OVERRUN` (which
/// `abort` raises), as Windows exit codes.
const COMMITMENT_LIMIT: i32 = 0xC000_012D_u32 as i32;
const ABORT: i32 = 0xC000_0409_u32 as i32;

/// The longest sign, less one byte: what two chunks of output must share for
/// none to be missed between them.
const CARRIED: usize = 96;

impl Signs {
    /// The signs in `text`.
    pub fn of(text: &[u8]) -> Self {
        Self {
            certain: ["os error 1455", "paging file is too small", "0xc000012d"]
                .iter()
                .any(|sign| holds(text, sign.as_bytes())),
            possible: allocation_failed(text)
                || ["failed to mmap", "only metadata stub", "0xc0000409"]
                    .iter()
                    .any(|sign| holds(text, sign.as_bytes())),
        }
    }

    /// The signs in a process's exit code.
    pub fn of_exit(code: i32) -> Self {
        Self {
            certain: cfg!(windows) && code == COMMITMENT_LIMIT,
            possible: cfg!(windows) && code == ABORT,
        }
    }

    pub fn and(self, other: Self) -> Self {
        Self {
            certain: self.certain || other.certain,
            possible: self.possible || other.possible,
        }
    }
}

/// The signs in a run's stderr, taken as it comes. Its stdout is not looked
/// at: tests and programs write there, and may quote any sign.
#[derive(Debug, Default)]
pub struct Scan {
    signs: Signs,
    /// The end of the stderr so far.
    end: Vec<u8>,
}

impl Scan {
    /// Takes in what the run wrote to `channel`.
    pub fn output(&mut self, channel: Channel, bytes: &[u8]) {
        if !matches!(channel, Channel::Stderr) {
            return;
        }
        self.end.extend_from_slice(bytes);
        self.signs = self.signs.and(Signs::of(&self.end));
        self.end.drain(..self.end.len().saturating_sub(CARRIED));
    }

    pub fn signs(&self) -> Signs {
        self.signs
    }
}

/// Whether `text` holds Rust's report of a failed allocation: `memory
/// allocation of <n> bytes failed`.
fn allocation_failed(text: &[u8]) -> bool {
    let start = b"memory allocation of ";
    text.windows(start.len())
        .enumerate()
        .filter(|(_, window)| window == start)
        .any(|(at, _)| {
            let rest = &text[at + start.len()..];
            let digits = rest.iter().take_while(|byte| byte.is_ascii_digit()).count();
            digits > 0 && rest[digits..].starts_with(b" bytes failed")
        })
}

fn holds(text: &[u8], sign: &[u8]) -> bool {
    text.windows(sign.len()).any(|window| window == sign)
}

#[cfg(test)]
mod tests {
    use super::{Scan, Signs};
    use crate::protocol::Channel;

    #[test]
    fn a_sign_split_between_chunks_of_stderr_is_seen() {
        let mut scan = Scan::default();
        scan.output(Channel::Stderr, b"error: The paging file (os err");
        scan.output(Channel::Stdout, b"unrelated");
        assert_eq!(scan.signs(), Signs::default());
        scan.output(Channel::Stderr, b"or 1455)\n");
        assert!(scan.signs().certain);
    }

    /// Test output goes to stdout, and may quote any sign.
    #[test]
    fn stdout_shows_nothing() {
        let mut scan = Scan::default();
        scan.output(Channel::Stdout, b"assertion failed: (os error 1455)\n");
        assert_eq!(scan.signs(), Signs::default());
    }

    #[test]
    fn an_allocation_failure_needs_its_size() {
        assert!(Signs::of(b"memory allocation of 8192 bytes failed").possible);
        assert!(!Signs::of(b"memory allocation of N bytes failed").possible);
    }
}
