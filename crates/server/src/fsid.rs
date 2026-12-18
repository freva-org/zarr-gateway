//! Reading files as a user (root mode).
//!
//! A gateway in service mode started as root reads every file for a user
//! as that user: the calling thread switches its file-system identity
//! (fsuid, fsgid and supplementary groups) to the user's, runs the work,
//! and switches back. The kernel then checks every open, every path step
//! and every ACL exactly as for the user. Switching the fsuid away from 0
//! also clears the thread's file-system capabilities, so root's
//! CAP_DAC_READ_SEARCH does not apply while switched.
//!
//! Only the calling thread changes:
//! - `setfsuid` and `setfsgid` act on the calling thread;
//! - groups are set with the raw `setgroups` system call, since glibc's
//!   `setgroups` changes every thread of the process.
//!
//! Threads started while switched (a build reading files in parallel)
//! inherit the user's identity, which is what they should read with. New
//! threads of the runtime are put back to the process's identity by
//! [`reset_thread`] (tokio's `on_thread_start`), since a thread the runtime
//! starts from a switched thread would otherwise keep the user's identity
//! for later work.
//!
//! Switching back must not fail: if it does, the process aborts rather
//! than go on reading with the wrong identity.

use std::cell::Cell;
use std::io;
use std::sync::OnceLock;

use crate::access::Identity;

/// The process's own file-system identity, taken at start.
#[derive(Debug)]
struct Own {
    fsuid: u32,
    fsgid: u32,
    groups: Vec<libc::gid_t>,
}

static OWN: OnceLock<Own> = OnceLock::new();

thread_local! {
    /// The uid this thread acts as, while switched.
    static ACTING: Cell<Option<u32>> = const { Cell::new(None) };
}

/// Take the process's identity; call once at start, before any switch.
pub fn init() -> io::Result<()> {
    // SAFETY: no preconditions; -1 is never valid, so these only report.
    let fsuid = unsafe { libc::setfsuid(u32::MAX) } as u32;
    let fsgid = unsafe { libc::setfsgid(u32::MAX) } as u32;
    let groups = current_groups()?;
    let _ = OWN.set(Own {
        fsuid,
        fsgid,
        groups,
    });
    Ok(())
}

/// Whether [`init`] ran.
pub fn enabled() -> bool {
    OWN.get().is_some()
}

/// Put the calling thread back to the process's identity; for new threads.
/// Aborts if that fails.
pub fn reset_thread() {
    if let Some(own) = OWN.get() {
        restore(own);
        ACTING.with(|a| a.set(None));
    }
}

fn current_groups() -> io::Result<Vec<libc::gid_t>> {
    // SAFETY: size query, then a buffer of that size.
    let n = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut groups = vec![0; n as usize];
    let got = unsafe { libc::getgroups(n, groups.as_mut_ptr()) };
    if got < 0 {
        return Err(io::Error::last_os_error());
    }
    groups.truncate(got as usize);
    Ok(groups)
}

/// The raw system call: this thread only.
fn set_thread_groups(groups: &[libc::gid_t]) -> io::Result<()> {
    // SAFETY: groups holds groups.len() entries.
    let rc = unsafe {
        libc::syscall(
            libc::SYS_setgroups,
            groups.len() as libc::size_t,
            groups.as_ptr(),
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn fsuid() -> u32 {
    // SAFETY: -1 is never valid: reports the current fsuid.
    unsafe { libc::setfsuid(u32::MAX) as u32 }
}

fn fsgid() -> u32 {
    // SAFETY: as above.
    unsafe { libc::setfsgid(u32::MAX) as u32 }
}

/// Back to the process's identity, or abort.
fn restore(own: &Own) {
    // SAFETY: plain system calls on this thread.
    unsafe {
        libc::setfsuid(own.fsuid);
        libc::setfsgid(own.fsgid);
    }
    let groups_ok = set_thread_groups(&own.groups).is_ok();
    if fsuid() != own.fsuid || fsgid() != own.fsgid || !groups_ok {
        eprintln!("zarr-gateway: cannot switch a thread back to its own identity; aborting");
        std::process::abort();
    }
}

/// Switches the thread back when dropped, also on panic.
struct Switched(&'static Own);

impl Drop for Switched {
    fn drop(&mut self) {
        restore(self.0);
        ACTING.with(|a| a.set(None));
    }
}

/// Run `f` on this thread with `id`'s file-system identity. Nested calls
/// for the same user just run `f`; for another user they fail. Fails if
/// switching fails (the thread is then back to the process's identity).
pub fn as_user<T>(id: &Identity, f: impl FnOnce() -> T) -> io::Result<T> {
    let Some(own) = OWN.get() else {
        return Err(io::Error::other(
            "reading as users is not set up (root mode only)",
        ));
    };
    match ACTING.with(Cell::get) {
        Some(uid) if uid == id.uid => return Ok(f()),
        Some(uid) => {
            return Err(io::Error::other(format!(
                "already reading as uid {uid}, asked for {}",
                id.uid
            )));
        }
        None => {}
    }
    let guard = Switched(own);
    ACTING.with(|a| a.set(Some(id.uid)));
    let groups: Vec<libc::gid_t> = id.gids.clone();
    set_thread_groups(&groups)?;
    // SAFETY: plain system calls on this thread.
    unsafe {
        libc::setfsgid(id.gid);
        libc::setfsuid(id.uid);
    }
    if fsgid() != id.gid || fsuid() != id.uid {
        return Err(io::Error::other(format!(
            "cannot read as uid {} (gid {})",
            id.uid, id.gid
        )));
    }
    let out = f();
    drop(guard);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Only meaningful as root; skipped otherwise.
    fn root() -> bool {
        // SAFETY: no preconditions.
        unsafe { libc::geteuid() == 0 }
    }

    #[test]
    fn switching_reads_as_the_user_and_back() {
        if !root() {
            eprintln!("skipped: needs root");
            return;
        }
        init().unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let file = dir.path().join("secret");
        std::fs::write(&file, b"x").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let nobody = Identity::with_gid("nobody", 65534, 65534, vec![65534]);
        // Root (with its capabilities) reads it; as nobody the kernel says no.
        assert!(std::fs::read(&file).is_ok());
        let as_nobody = as_user(&nobody, || std::fs::read(&file)).unwrap();
        assert_eq!(
            as_nobody.unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        // Back to root afterwards, also after a panic inside.
        assert_eq!(fsuid(), 0);
        assert!(std::fs::read(&file).is_ok());
        let caught = std::panic::catch_unwind(|| {
            as_user(&nobody, || panic!("inside")).unwrap();
        });
        assert!(caught.is_err());
        assert_eq!((fsuid(), fsgid()), (0, 0));
        assert!(ACTING.with(Cell::get).is_none());
        // Other threads are untouched while one is switched.
        let other =
            std::thread::scope(|s| as_user(&nobody, || s.spawn(fsuid).join().unwrap()).unwrap());
        // A thread started while switched inherits the user's identity...
        assert_eq!(other, 65534);
        let (tx, rx) = std::sync::mpsc::channel();
        as_user(&nobody, || {
            std::thread::spawn(move || {
                let inherited = fsuid();
                reset_thread();
                tx.send((inherited, fsuid())).unwrap();
            });
        })
        .unwrap();
        // ...and reset_thread puts it back.
        assert_eq!(rx.recv().unwrap(), (65534, 0));
        // Nesting: same user runs, another user fails.
        let me = Identity::with_gid("other", 65533, 65533, vec![65533]);
        assert!(as_user(&nobody, || as_user(&nobody, || 1).unwrap()).is_ok());
        assert!(as_user(&nobody, || as_user(&me, || 1).is_err()).unwrap());
        // Groups count: a group-readable file for a member of that group.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o640)).unwrap();
        std::os::unix::fs::chown(&file, None, Some(4242)).unwrap();
        let member = Identity::with_gid("member", 65533, 65533, vec![65533, 4242]);
        let read = as_user(&member, || std::fs::read(&file)).unwrap();
        assert!(read.is_ok());
        assert_eq!(current_groups().unwrap(), OWN.get().unwrap().groups);
    }
}
