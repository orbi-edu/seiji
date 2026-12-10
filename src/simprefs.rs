//! The preferences table that every iOS simulator on the host shares.
//!
//! A simulator's `cfprefsd` writes, for each preferences domain, a change counter into the POSIX
//! shared memory object [`NAME`]; its apps read the counter and keep their cached values while it
//! has not moved. The runtime fixes the name (cut to 30 characters), so one object serves every
//! simulator of every account. When the first account that boots a simulator creates it, its mode
//! is `0644`: the `cfprefsd` of every other account cannot open it to write, falls back to a
//! private page, and its apps read counters that never match theirs. They then ask `cfprefsd` for
//! every value, and a key takes seconds to reach the app. `seiji serve` creates the table at
//! startup, before any simulator, with mode `0666`.

use std::ffi::CString;
use std::fmt;
use std::io;

use anyhow::{Context, Result, bail};

/// The name the simulator runtime's `cfprefsd` opens.
pub const NAME: &str = "apple.sim.cfprefs.user.daemonv";
/// The size `cfprefsd` gives the table.
const BYTES: libc::off_t = 16 * 1024;
/// Every account reads and writes it.
const SHARED_MODE: u32 = 0o666;

/// What [`share`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Table {
    /// It did not exist; Seiji created it with mode `0666`.
    Created,
    /// It exists with mode `0666`.
    Shared,
    /// It exists, and not every account can write it. `owner` is `None` when Seiji cannot even
    /// read it.
    Private { owner: Option<u32>, mode: Option<u32> },
}

impl Table {
    /// Whether the simulators of every account can write the table.
    pub fn is_shared(self) -> bool {
        matches!(self, Table::Created | Table::Shared)
    }

    /// Whether the simulators of the account `uid` can write the table.
    pub fn serves(self, uid: u32) -> bool {
        match self {
            Table::Created | Table::Shared => true,
            Table::Private { owner, mode } => owner == Some(uid) && mode.is_some_and(|m| m & 0o200 != 0),
        }
    }
}

impl fmt::Display for Table {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Table::Created => write!(f, "created, mode {SHARED_MODE:o}"),
            Table::Shared => write!(f, "shared, mode {SHARED_MODE:o}"),
            Table::Private { owner: Some(uid), mode: Some(mode) } => write!(f, "owned by uid {uid}, mode {mode:o}"),
            Table::Private { .. } => f.write_str("exists, and this account cannot read it"),
        }
    }
}

/// What an operator does when the table is [`Table::Private`].
pub const REMEDY: &str = "the simulators of other accounts keep no preference cache, and their apps handle keys seconds \
late. Reboot the host, or remove the table as root and restart seiji: see \"Keys are seconds late\" in \
docs/troubleshooting.md";

/// The umask is process-wide: two callers that clear and restore it at once could leave it cleared.
static UMASK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// `shm_open(name, O_RDWR | O_CREAT | O_EXCL, mode)` with the umask cleared, so the object gets
/// `mode` exactly.
fn create_exclusive(name: &CString, mode: u32) -> io::Result<libc::c_int> {
    let _umask = UMASK.lock().unwrap_or_else(|e| e.into_inner());
    // SAFETY: `name` is a valid C string; umask and shm_open keep no pointer.
    unsafe {
        let old = libc::umask(0);
        let fd = libc::shm_open(name.as_ptr(), libc::O_RDWR | libc::O_CREAT | libc::O_EXCL, mode as libc::c_uint);
        let error = io::Error::last_os_error();
        libc::umask(old);
        if fd < 0 { Err(error) } else { Ok(fd) }
    }
}

/// Creates the table `name` with mode `0666` if it does not exist, or reports who can write it.
///
/// It clears the process umask for the call, so call it before other threads create files.
pub fn share(name: &str) -> Result<Table> {
    let cname = CString::new(name)?;
    match create_exclusive(&cname, SHARED_MODE) {
        Ok(fd) => {
            // SAFETY: `fd` is the descriptor shm_open just returned.
            let sized = unsafe { libc::ftruncate(fd, BYTES) };
            let error = io::Error::last_os_error();
            unsafe { libc::close(fd) };
            if sized != 0 {
                // A table of size 0 would make cfprefsd's own ftruncate decide; leave none behind.
                unsafe { libc::shm_unlink(cname.as_ptr()) };
                return Err(error).with_context(|| format!("sizing the shared memory object {name}"));
            }
            return Ok(Table::Created);
        }
        Err(error) if error.raw_os_error() == Some(libc::EEXIST) => {}
        Err(error) => return Err(error).with_context(|| format!("creating the shared memory object {name}")),
    }
    // SAFETY: `cname` is a valid C string.
    let fd = unsafe { libc::shm_open(cname.as_ptr(), libc::O_RDONLY, 0 as libc::c_uint) };
    if fd < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::EACCES) {
            return Ok(Table::Private { owner: None, mode: None });
        }
        return Err(error).with_context(|| format!("opening the shared memory object {name}"));
    }
    // SAFETY: `st` is plain data that fstat fills; `fd` is open.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::fstat(fd, &mut st) };
    let error = io::Error::last_os_error();
    unsafe { libc::close(fd) };
    if rc != 0 {
        bail!("reading the mode of the shared memory object {name}: {error}");
    }
    let mode = u32::from(st.st_mode) & 0o777;
    Ok(if mode & SHARED_MODE == SHARED_MODE {
        Table::Shared
    } else {
        Table::Private { owner: Some(st.st_uid), mode: Some(mode) }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A name of its own for each test, short enough for macOS (31 bytes).
    fn name(test: &str) -> String {
        format!("seiji.t.{}.{test}", std::process::id())
    }

    fn unlink(name: &str) {
        let c = CString::new(name).unwrap();
        unsafe { libc::shm_unlink(c.as_ptr()) };
    }

    #[test]
    fn creates_a_table_every_account_can_write() {
        let n = name("new");
        unlink(&n);
        let first = share(&n);
        let second = share(&n);
        unlink(&n);
        assert_eq!(first.unwrap(), Table::Created);
        assert_eq!(second.unwrap(), Table::Shared);
        assert!(Table::Shared.serves(12345));
    }

    #[test]
    fn reports_a_table_that_other_accounts_cannot_write() {
        let n = name("old");
        unlink(&n);
        let c = CString::new(n.as_str()).unwrap();
        // What a simulator's cfprefsd leaves: mode 0644, owned by the account that booted first.
        let fd = create_exclusive(&c, 0o644);
        unsafe { libc::close(fd.unwrap()) };
        let found = share(&n);
        unlink(&n);
        let me = unsafe { libc::geteuid() };
        let found = found.unwrap();
        assert_eq!(found, Table::Private { owner: Some(me), mode: Some(0o644) });
        assert!(found.serves(me), "the owner's own simulators still write it");
        assert!(!found.serves(me + 1));
    }
}
