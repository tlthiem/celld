// Apache-2.0 license. Added by the firecell fork of celld.

// This module runs once at process start, outside the execution boundary: it
// reads the kernel's lock table, which no injected filesystem models.
#![allow(clippy::disallowed_methods)]

//! Proof that the previous process on this data directory has exited.
//!
//! A restarted node normally waits for its predecessor's lease to expire
//! before it recovers the predecessor's node log, because a lease that is
//! still live says the predecessor can still be serving. After a crash that
//! wait is the whole outage: the supervisor has the new process up within a
//! second, and the fleet then waits most of a lease lifetime for nothing.
//!
//! The wait is only needed when the predecessor might be alive. A process
//! holds an exclusive advisory lock on `session.lock` in its data directory
//! from start to exit, and writes its session next to the kernel identity of
//! that lock. The kernel drops the lock when the process dies, however it
//! dies. A later process that acquires the lock therefore knows that the
//! session named in the file is gone, provided the file is the same file on
//! the same running kernel:
//!
//! - the device and inode in the record must be the file's own, so a copied
//!   data directory (a new file, with no lock on it) proves nothing;
//! - the boot identity in the record must be this kernel's, so a directory
//!   that moved to another machine, or a network filesystem that grants the
//!   lock on two machines at once, proves nothing.
//!
//! Anything else is "unknown", and the caller waits for the lease exactly as
//! before. The proof never shortens the wait for another node's session.

use std::io::{Read, Seek, Write};
use std::path::Path;

const LOCK_FILE: &str = "session.lock";

/// The session that held the lock, and the identity of the lock it held.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct Holder {
    session: String,
    boot: String,
    device: u64,
    inode: u64,
}

/// What acquiring the lock says about the process that ran here before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Predecessor {
    /// The lock was free, and its record names the session that last held
    /// this exact file under this boot of this kernel. That process is gone.
    Exited(String),
    /// The lock was free, and nothing proves who held it.
    Unknown(&'static str),
    /// Another process holds the lock on this data directory now.
    Running,
}

impl Predecessor {
    /// Why no exit is proven, for the log.
    pub fn reason(&self) -> &'static str {
        match self {
            Self::Exited(_) => "proven",
            Self::Unknown(reason) => reason,
            Self::Running => "another process holds the data directory lock",
        }
    }
}

/// The held lock. Dropping it releases the lock, so a process keeps it for
/// its whole life.
pub struct SessionLock {
    _file: std::fs::File,
}

/// Take the data directory's session lock for `session` and report what it
/// proves about the predecessor.
///
/// When another process holds the lock, the returned guard is `None` and a
/// background thread waits for the lock, so this session is still recorded
/// for its own successor once the other process exits.
pub fn acquire(
    data_dir: &Path,
    session: &str,
) -> std::io::Result<(Option<SessionLock>, Predecessor)> {
    std::fs::create_dir_all(data_dir)?;
    let path = data_dir.join(LOCK_FILE);
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)?;
    if !try_lock(&file)? {
        let session = session.to_string();
        std::thread::Builder::new()
            .name("celld-session-lock".into())
            .spawn(move || {
                if lock_blocking(&file).is_ok() && record(&mut file, &session).is_ok() {
                    // Held until the process exits.
                    std::mem::forget(file);
                }
            })?;
        return Ok((None, Predecessor::Running));
    }
    let predecessor = judge(&mut file);
    record(&mut file, session)?;
    Ok((Some(SessionLock { _file: file }), predecessor))
}

fn judge(file: &mut std::fs::File) -> Predecessor {
    let mut text = String::new();
    if file.rewind().is_err() || file.read_to_string(&mut text).is_err() {
        return Predecessor::Unknown("the lock record is unreadable");
    }
    if text.trim().is_empty() {
        return Predecessor::Unknown("no earlier process recorded a session here");
    }
    let Ok(holder) = serde_json::from_str::<Holder>(&text) else {
        return Predecessor::Unknown("the lock record is malformed");
    };
    let Some(boot) = boot_identity() else {
        return Predecessor::Unknown("this platform reports no boot identity");
    };
    if holder.boot != boot {
        return Predecessor::Unknown("the lock record is from another boot or machine");
    }
    match identity(file) {
        Some((device, inode)) if device == holder.device && inode == holder.inode => {
            Predecessor::Exited(holder.session)
        }
        Some(_) => Predecessor::Unknown("the lock record belongs to another file"),
        None => Predecessor::Unknown("the lock file has no stable identity"),
    }
}

fn record(file: &mut std::fs::File, session: &str) -> std::io::Result<()> {
    let (device, inode) = identity(file).unwrap_or_default();
    let holder = Holder {
        session: session.to_string(),
        // An empty boot identity never matches, so a platform without one
        // records a holder that proves nothing.
        boot: boot_identity().unwrap_or_default(),
        device,
        inode,
    };
    let body = serde_json::to_vec(&holder).map_err(std::io::Error::other)?;
    file.set_len(0)?;
    file.rewind()?;
    file.write_all(&body)?;
    file.sync_all()
}

#[cfg(unix)]
fn identity(file: &std::fs::File) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata().ok()?;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn identity(_file: &std::fs::File) -> Option<(u64, u64)> {
    None
}

#[cfg(unix)]
fn flock(file: &std::fs::File, operation: libc::c_int) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    loop {
        // SAFETY: the descriptor is open for the lifetime of `file`.
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(unix)]
fn try_lock(file: &std::fs::File) -> std::io::Result<bool> {
    match flock(file, libc::LOCK_EX | libc::LOCK_NB) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn lock_blocking(file: &std::fs::File) -> std::io::Result<()> {
    flock(file, libc::LOCK_EX)
}

#[cfg(not(unix))]
fn try_lock(_file: &std::fs::File) -> std::io::Result<bool> {
    Err(std::io::Error::other(
        "no advisory file lock on this platform",
    ))
}

#[cfg(not(unix))]
fn lock_blocking(_file: &std::fs::File) -> std::io::Result<()> {
    Err(std::io::Error::other(
        "no advisory file lock on this platform",
    ))
}

/// A value that differs between two boots and between two machines.
#[cfg(target_os = "linux")]
fn boot_identity() -> Option<String> {
    let id = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let id = id.trim();
    (!id.is_empty()).then(|| id.to_string())
}

#[cfg(target_os = "macos")]
fn boot_identity() -> Option<String> {
    let mut boot = libc::timeval {
        tv_sec: 0,
        tv_usec: 0,
    };
    let mut size = std::mem::size_of::<libc::timeval>();
    // SAFETY: the name is NUL-terminated and `boot` is `size` bytes.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.boottime".as_ptr(),
            (&raw mut boot).cast(),
            &raw mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    (status == 0 && boot.tv_sec != 0).then(|| format!("{}.{}", boot.tv_sec, boot.tv_usec))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn boot_identity() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "celld-session-lock-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_first_process_proves_nothing_and_records_itself() {
        let dir = scratch("first");
        let (lock, predecessor) = acquire(&dir, "node-a/g1").unwrap();
        assert!(lock.is_some());
        assert!(matches!(predecessor, Predecessor::Unknown(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_released_lock_names_the_session_that_held_it() {
        if boot_identity().is_none() {
            return;
        }
        let dir = scratch("released");
        let (lock, _) = acquire(&dir, "node-a/g1").unwrap();
        // Dropping the guard is what the kernel does when the holder dies.
        drop(lock);
        let (lock, predecessor) = acquire(&dir, "node-a/g2").unwrap();
        assert_eq!(predecessor, Predecessor::Exited("node-a/g1".into()));
        drop(lock);
        let (_lock, predecessor) = acquire(&dir, "node-a/g3").unwrap();
        assert_eq!(predecessor, Predecessor::Exited("node-a/g2".into()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_held_lock_proves_nothing() {
        let dir = scratch("held");
        let (held, _) = acquire(&dir, "node-a/g1").unwrap();
        let (lock, predecessor) = acquire(&dir, "node-a/g2").unwrap();
        assert!(lock.is_none());
        assert_eq!(predecessor, Predecessor::Running);
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_copied_data_directory_proves_nothing() {
        if boot_identity().is_none() {
            return;
        }
        let dir = scratch("copied");
        let copy = scratch("copy");
        let (held, _) = acquire(&dir, "node-a/g1").unwrap();
        std::fs::create_dir_all(&copy).unwrap();
        std::fs::copy(dir.join(LOCK_FILE), copy.join(LOCK_FILE)).unwrap();
        // The original holder is still alive, and the copy carries no lock.
        let (_lock, predecessor) = acquire(&copy, "node-a/g2").unwrap();
        assert_eq!(
            predecessor,
            Predecessor::Unknown("the lock record belongs to another file")
        );
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&copy);
    }

    #[test]
    fn a_record_from_another_boot_proves_nothing() {
        let dir = scratch("boot");
        let (lock, _) = acquire(&dir, "node-a/g1").unwrap();
        drop(lock);
        let path = dir.join(LOCK_FILE);
        let mut holder: Holder = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        holder.boot = "another-boot".into();
        std::fs::write(&path, serde_json::to_vec(&holder).unwrap()).unwrap();
        let (_lock, predecessor) = acquire(&dir, "node-a/g2").unwrap();
        assert!(matches!(predecessor, Predecessor::Unknown(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
