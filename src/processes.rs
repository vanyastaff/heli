//! Process enumeration needed to find holders of the host pool.
//!
//! Linux finds FIFO descriptors under `/proc`; macOS uses the process ids
//! below with `proc_pidinfo`. Windows counts semaphore handles directly and
//! needs no process enumeration here.

#[cfg(target_os = "macos")]
pub use platform::pids;

#[cfg(target_os = "macos")]
mod platform {
    use std::io;

    /// Every process, by id.
    pub fn pids() -> io::Result<Vec<libc::pid_t>> {
        // SAFETY: no buffer: asks for the number of processes.
        let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        // Room for processes started meanwhile.
        let mut pids: Vec<libc::pid_t> = vec![0; count as usize + 64];
        let bytes = i32::try_from(pids.len() * size_of::<libc::pid_t>()).unwrap_or(i32::MAX);
        // SAFETY: a buffer of the size given.
        let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        pids.truncate(count as usize);
        Ok(pids)
    }
}
