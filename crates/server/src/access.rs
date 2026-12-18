//! What a named user may read, checked by the gateway.
//!
//! In service mode the gateway reads every file as its own account, so the
//! kernel cannot say whether the user a caller names could read it. This
//! module asks the same questions the kernel would, for that user:
//!
//! - who the user is: uid and groups from NSS (`getpwnam_r`,
//!   `getgrouplist`), the same FreeIPA/LDAP the file systems use, cached
//!   for a minute;
//! - for every directory above the file: may the user search it (`x`);
//! - for the file: may the user read it (`r`);
//! - by owner, group and other mode bits, or by the POSIX ACL where a file
//!   or directory has one.
//!
//! Paths must be canonical (no symlinks, no `..`): the gateway serves the
//! canonical file, so the user must be able to reach it along that path. A
//! symlink met on the way is refused, never followed.
//!
//! Not a kernel: the answer can be wrong if NSS on the gateway's host does
//! not list the groups the file system enforces, or if permissions change
//! after the check (the check runs when a link or aggregate is made; links
//! then work until they expire).

use std::collections::HashMap;
use std::ffi::CString;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// Users with a lower uid are refused unless configured otherwise: root
/// and the system accounts of most Linux distributions.
pub const DEFAULT_MIN_UID: u32 = 1000;

/// How long a looked-up user (or an unknown one) is remembered.
const USER_TTL: Duration = Duration::from_secs(60);
/// Users remembered at most; beyond that the cache starts over.
const MAX_USERS: usize = 10_000;

/// Read permission bit, in each of owner, group and other.
pub const READ: u32 = 4;
/// Search (execute) permission bit, for directories.
pub const SEARCH: u32 = 1;

/// A user as the file system sees them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub name: String,
    pub uid: u32,
    /// The primary group (for reading as the user, root mode).
    pub gid: u32,
    /// Primary and supplementary groups, sorted, without repeats.
    pub gids: Vec<u32>,
}

impl Identity {
    /// A user with these groups; the primary group is the first one.
    pub fn new(name: impl Into<String>, uid: u32, gids: Vec<u32>) -> Self {
        let gid = gids.first().copied().unwrap_or(65534);
        Self::with_gid(name, uid, gid, gids)
    }

    /// A user with primary group `gid` and these groups (it is added).
    pub fn with_gid(name: impl Into<String>, uid: u32, gid: u32, mut gids: Vec<u32>) -> Self {
        gids.push(gid);
        gids.sort_unstable();
        gids.dedup();
        Self {
            name: name.into(),
            uid,
            gid,
            gids,
        }
    }

    fn in_group(&self, gid: u32) -> bool {
        self.gids.binary_search(&gid).is_ok()
    }
}

/// Why a user cannot be used.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UserRefused {
    /// NSS does not know the name.
    Unknown,
    /// A uid below `min_uid`: system accounts and root.
    SystemAccount,
    /// The lookup failed (NSS down, for example).
    Lookup(String),
}

impl std::fmt::Display for UserRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown => f.write_str("unknown user"),
            Self::SystemAccount => f.write_str("system accounts are not served"),
            Self::Lookup(e) => write!(f, "looking up the user failed: {e}"),
        }
    }
}

/// A lookup's result and when it was made.
type Looked = (Instant, Result<Arc<Identity>, UserRefused>);

/// Looks up users, with a short cache.
pub struct Users {
    min_uid: u32,
    cache: Mutex<HashMap<String, Looked>>,
}

impl Users {
    pub fn new(min_uid: u32) -> Self {
        Self {
            min_uid,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// The user called `name`. Blocking (NSS may ask LDAP).
    pub fn get(&self, name: &str) -> Result<Arc<Identity>, UserRefused> {
        if let Some((at, found)) = self.cache.lock().get(name)
            && at.elapsed() < USER_TTL
        {
            return found.clone();
        }
        let found = match lookup(name) {
            Ok(Some(id)) if id.uid < self.min_uid => Err(UserRefused::SystemAccount),
            Ok(Some(id)) => Ok(Arc::new(id)),
            Ok(None) => Err(UserRefused::Unknown),
            Err(e) => Err(UserRefused::Lookup(e.to_string())),
        };
        // Failed lookups are not remembered: NSS may be back in a moment.
        if !matches!(found, Err(UserRefused::Lookup(_))) {
            let mut cache = self.cache.lock();
            if cache.len() >= MAX_USERS {
                cache.clear();
            }
            cache.insert(name.to_string(), (Instant::now(), found.clone()));
        }
        found
    }
}

/// uid and groups of `name` from NSS; `None` if there is no such user.
pub fn lookup(name: &str) -> std::io::Result<Option<Identity>> {
    let Ok(c_name) = CString::new(name) else {
        return Ok(None);
    };
    // getpwnam_r with a buffer that grows on ERANGE.
    let mut buf = vec![0u8; 4096];
    let (uid, gid) = loop {
        // SAFETY: zeroed passwd is a valid out-parameter; buf outlives the call.
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwnam_r(
                c_name.as_ptr(),
                &mut pwd,
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE && buf.len() < 1 << 20 {
            buf.resize(buf.len() * 4, 0);
            continue;
        }
        if rc != 0 {
            // ENOENT, ESRCH and the like mean "no such user" on some systems.
            if matches!(rc, libc::ENOENT | libc::ESRCH | libc::EBADF | libc::EPERM) {
                return Ok(None);
            }
            return Err(std::io::Error::from_raw_os_error(rc));
        }
        if result.is_null() {
            return Ok(None);
        }
        // SAFETY: result points at pwd, filled by getpwnam_r.
        let found = unsafe { &*result };
        break (found.pw_uid, found.pw_gid);
    };
    // getgrouplist with a list that grows when too short.
    let mut groups: Vec<libc::gid_t> = vec![0; 64];
    loop {
        let mut count = groups.len() as libc::c_int;
        // SAFETY: groups holds `count` entries; c_name is a valid C string.
        let rc =
            unsafe { libc::getgrouplist(c_name.as_ptr(), gid, groups.as_mut_ptr(), &mut count) };
        if rc >= 0 {
            groups.truncate(count.max(0) as usize);
            break;
        }
        // On failure `count` holds the number needed.
        let needed = (count.max(0) as usize).max(groups.len() * 2);
        if needed > 65_536 {
            return Err(std::io::Error::other("too many groups"));
        }
        groups.resize(needed, 0);
    }
    Ok(Some(Identity::with_gid(name, uid, gid, groups)))
}

/// What the file system says about one file or directory.
#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    /// Its access ACL, if it has one; `Err` if it has one that could not be
    /// read or understood.
    pub acl: Option<Result<Acl, String>>,
}

/// Whether `id` gets `want` (`READ` or `SEARCH`) on `node`, as the kernel
/// decides: by its ACL if it has one, else by its mode bits (owner bits
/// for the owner, group bits for members of the file's group, other bits
/// for everyone else; no falling through: an owner without `r` is refused
/// even if others have it). An ACL that could not be read refuses.
pub fn permits(id: &Identity, node: &Node, want: u32) -> bool {
    match &node.acl {
        Some(Ok(acl)) => return acl.permits(id, node.uid, node.gid, want),
        Some(Err(_)) => return false,
        None => {}
    }
    let bits = if id.uid == node.uid {
        node.mode >> 6
    } else if id.in_group(node.gid) {
        node.mode >> 3
    } else {
        node.mode
    } & 7;
    bits & want == want
}

/// The node at `path` without following a symlink; `None` for a symlink.
fn node(path: &Path) -> std::io::Result<Option<Node>> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Ok(None);
    }
    let acl = access_acl(path)?.map(|raw| Acl::parse(&raw));
    Ok(Some(Node {
        uid: meta.uid(),
        gid: meta.gid(),
        mode: meta.mode(),
        acl,
    }))
}

/// The raw POSIX access ACL of `path` (`system.posix_acl_access`), if it
/// has one. File systems without ACL support have none.
pub fn access_acl(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::other("path with a NUL byte"))?;
    let name = c"system.posix_acl_access";
    let missing = |err: &std::io::Error| {
        matches!(
            err.raw_os_error(),
            Some(libc::ENODATA) | Some(libc::ENOTSUP)
        )
    };
    // Size first; the ACL may change in between, so retry on ERANGE.
    for _ in 0..4 {
        // SAFETY: size query with a null buffer; c_path is a valid C string.
        let size =
            unsafe { libc::lgetxattr(c_path.as_ptr(), name.as_ptr(), std::ptr::null_mut(), 0) };
        if size < 0 {
            let err = std::io::Error::last_os_error();
            return if missing(&err) { Ok(None) } else { Err(err) };
        }
        let mut buf = vec![0u8; size as usize];
        // SAFETY: buf has `size` bytes.
        let got = unsafe {
            libc::lgetxattr(
                c_path.as_ptr(),
                name.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        if got >= 0 {
            buf.truncate(got as usize);
            return Ok(Some(buf));
        }
        let err = std::io::Error::last_os_error();
        if missing(&err) {
            return Ok(None);
        }
        if err.raw_os_error() != Some(libc::ERANGE) {
            return Err(err);
        }
    }
    Err(std::io::Error::other(
        "the ACL kept changing while being read",
    ))
}

/// A POSIX access ACL, as Linux stores it in `system.posix_acl_access`:
/// a little-endian `u32` version (2), then entries of tag (`u16`),
/// permissions (`u16`) and id (`u32`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Acl {
    entries: Vec<AclEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AclEntry {
    tag: u16,
    perm: u32,
    id: u32,
}

const ACL_VERSION: u32 = 2;
const ACL_USER_OBJ: u16 = 0x01;
const ACL_USER: u16 = 0x02;
const ACL_GROUP_OBJ: u16 = 0x04;
const ACL_GROUP: u16 = 0x08;
const ACL_MASK: u16 = 0x10;
const ACL_OTHER: u16 = 0x20;

impl Acl {
    /// Parse the stored form. Anything unexpected is an error, and an ACL
    /// that is an error refuses access.
    pub fn parse(raw: &[u8]) -> Result<Self, String> {
        if raw.len() < 4 || !(raw.len() - 4).is_multiple_of(8) {
            return Err(format!("ACL of {} bytes", raw.len()));
        }
        let version = u32::from_le_bytes(raw[..4].try_into().expect("4 bytes"));
        if version != ACL_VERSION {
            return Err(format!("ACL version {version}"));
        }
        let entries: Vec<AclEntry> = raw[4..]
            .chunks_exact(8)
            .map(|e| AclEntry {
                tag: u16::from_le_bytes([e[0], e[1]]),
                perm: u32::from(u16::from_le_bytes([e[2], e[3]])),
                id: u32::from_le_bytes([e[4], e[5], e[6], e[7]]),
            })
            .collect();
        let count = |tag| entries.iter().filter(|e| e.tag == tag).count();
        if entries.iter().any(|e| {
            ![
                ACL_USER_OBJ,
                ACL_USER,
                ACL_GROUP_OBJ,
                ACL_GROUP,
                ACL_MASK,
                ACL_OTHER,
            ]
            .contains(&e.tag)
        }) {
            return Err("ACL with an unknown entry".into());
        }
        if count(ACL_USER_OBJ) != 1 || count(ACL_GROUP_OBJ) != 1 || count(ACL_OTHER) != 1 {
            return Err("ACL without exactly one owner, group and other entry".into());
        }
        let named = count(ACL_USER) + count(ACL_GROUP);
        if count(ACL_MASK) > 1 || (named > 0 && count(ACL_MASK) != 1) {
            return Err("ACL with named entries needs exactly one mask".into());
        }
        Ok(Self { entries })
    }

    fn perm(&self, tag: u16) -> u32 {
        self.entries
            .iter()
            .find(|e| e.tag == tag)
            .map_or(0, |e| e.perm)
    }

    /// The access check of POSIX.1e as Linux does it (acl(5)):
    /// 1. the owner gets the owner entry;
    /// 2. a user with a named user entry gets it, limited by the mask;
    /// 3. a user in the owning group or a named group gets access if any
    ///    of those entries, limited by the mask, grants it, and is refused
    ///    otherwise (even if `other` would grant it);
    /// 4. everyone else gets the other entry.
    pub fn permits(&self, id: &Identity, owner: u32, group: u32, want: u32) -> bool {
        let mask = self
            .entries
            .iter()
            .find(|e| e.tag == ACL_MASK)
            .map_or(7, |e| e.perm);
        let grants = |perm: u32| perm & want == want;
        if id.uid == owner {
            return grants(self.perm(ACL_USER_OBJ));
        }
        if let Some(e) = self
            .entries
            .iter()
            .find(|e| e.tag == ACL_USER && e.id == id.uid)
        {
            return grants(e.perm & mask);
        }
        let mut in_a_group = false;
        for e in &self.entries {
            let matches = match e.tag {
                ACL_GROUP_OBJ => id.in_group(group),
                ACL_GROUP => id.in_group(e.id),
                _ => false,
            };
            if matches {
                if grants(e.perm & mask) {
                    return true;
                }
                in_a_group = true;
            }
        }
        if in_a_group {
            return false;
        }
        grants(self.perm(ACL_OTHER))
    }
}

/// Answers "may this user read this file" for many files, remembering
/// directories already checked (the files of a request mostly share them).
///
/// Two ways: by asking what the kernel would (above), for a gateway that
/// reads as its own account; or, for a gateway started as root, by having
/// the kernel answer: opening the file with the user's identity (see
/// [`crate::fsid`]).
pub struct Checker {
    id: Arc<Identity>,
    dirs: HashMap<PathBuf, bool>,
    kernel: bool,
}

impl Checker {
    /// A checker that works out permissions itself.
    pub fn new(id: Arc<Identity>) -> Self {
        Self {
            id,
            dirs: HashMap::new(),
            kernel: false,
        }
    }

    /// A checker that lets the kernel decide (root mode).
    pub fn kernel(id: Arc<Identity>) -> Self {
        Self {
            kernel: true,
            ..Self::new(id)
        }
    }

    pub fn user(&self) -> &Identity {
        &self.id
    }

    /// The identity to read files with, in root mode.
    pub fn reader(&self) -> Option<Arc<Identity>> {
        self.kernel.then(|| self.id.clone())
    }

    /// Run `f` reading as the user in root mode; as the gateway otherwise.
    pub fn run<T>(&self, f: impl FnOnce() -> T) -> std::io::Result<T> {
        if self.kernel {
            crate::fsid::as_user(&self.id, f)
        } else {
            Ok(f())
        }
    }

    /// Whether the user may read the file at canonical `path`: search on
    /// every directory above it, read on the file. Errors (a file gone in
    /// the meantime, a symlink) count as no. Blocking.
    pub fn may_read(&mut self, path: &Path) -> bool {
        if !path.is_absolute() {
            return false;
        }
        if self.kernel {
            let opened = crate::fsid::as_user(&self.id, || {
                std::fs::File::open(path).and_then(|f| f.metadata())
            });
            return matches!(opened, Ok(Ok(meta)) if meta.is_file());
        }
        let Some(parent) = path.parent() else {
            return false;
        };
        if !self.may_search(parent) {
            return false;
        }
        matches!(node(path), Ok(Some(n)) if permits(&self.id, &n, READ))
    }

    /// Search permission on `dir` and every directory above it.
    fn may_search(&mut self, dir: &Path) -> bool {
        if let Some(&known) = self.dirs.get(dir) {
            return known;
        }
        let above = match dir.parent() {
            Some(parent) => self.may_search(parent),
            None => true,
        };
        let ok = above && matches!(node(dir), Ok(Some(n)) if permits(&self.id, &n, SEARCH));
        self.dirs.insert(dir.to_path_buf(), ok);
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CStr;
    use std::os::unix::fs::PermissionsExt;

    fn node(uid: u32, gid: u32, mode: u32) -> Node {
        Node {
            uid,
            gid,
            mode,
            acl: None,
        }
    }

    /// The stored form of an ACL from (tag, perm, id) entries.
    fn raw(entries: &[(u16, u16, u32)]) -> Vec<u8> {
        let mut out = ACL_VERSION.to_le_bytes().to_vec();
        for &(tag, perm, id) in entries {
            out.extend(tag.to_le_bytes());
            out.extend(perm.to_le_bytes());
            out.extend(id.to_le_bytes());
        }
        out
    }

    const NONE: u32 = u32::MAX;

    #[test]
    fn acl_parsing() {
        // Taken from `setfacl -m u:nobody:r,g:nogroup:rw,m:r` on ext4.
        let real = "0200000001000600ffffffff02000400feff000004000400ffffffff\
                    08000600feff000010000400ffffffff20000400ffffffff";
        let bytes: Vec<u8> = (0..real.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&real[i..i + 2], 16).unwrap())
            .collect();
        let acl = Acl::parse(&bytes).unwrap();
        assert_eq!(acl.entries.len(), 6);
        assert_eq!(acl.perm(ACL_MASK), 4);

        assert!(Acl::parse(&[]).is_err());
        assert!(Acl::parse(&bytes[..bytes.len() - 1]).is_err());
        let mut v3 = bytes.clone();
        v3[0] = 3;
        assert!(Acl::parse(&v3).unwrap_err().contains("version"));
        // Named entries without a mask, two owners, unknown tags.
        assert!(
            Acl::parse(&raw(&[
                (1, 6, NONE),
                (2, 4, 7),
                (4, 4, NONE),
                (0x20, 0, NONE)
            ]))
            .is_err()
        );
        assert!(
            Acl::parse(&raw(&[
                (1, 6, NONE),
                (1, 6, NONE),
                (4, 4, NONE),
                (0x20, 0, NONE)
            ]))
            .is_err()
        );
        assert!(
            Acl::parse(&raw(&[
                (1, 6, NONE),
                (4, 4, NONE),
                (0x20, 0, NONE),
                (0x40, 7, 0)
            ]))
            .is_err()
        );
        // The minimal form (what mode bits say) is fine.
        assert!(Acl::parse(&raw(&[(1, 6, NONE), (4, 4, NONE), (0x20, 0, NONE)])).is_ok());
    }

    #[test]
    fn acl_decisions() {
        let owner = 1000;
        let group = 100;
        // owner rw, user 2000 r, user 2001 none, owning group none,
        // group 300 r, group 301 rw but masked to r, mask r, other none.
        let acl = Acl::parse(&raw(&[
            (ACL_USER_OBJ, 6, NONE),
            (ACL_USER, 4, 2000),
            (ACL_USER, 0, 2001),
            (ACL_GROUP_OBJ, 0, NONE),
            (ACL_GROUP, 4, 300),
            (ACL_GROUP, 2, 301),
            (ACL_MASK, 4, NONE),
            (ACL_OTHER, 0, NONE),
        ]))
        .unwrap();
        let may = |uid, gids: &[u32]| {
            acl.permits(&Identity::new("u", uid, gids.to_vec()), owner, group, READ)
        };
        assert!(may(owner, &[]));
        // Named user, also when in no group at all.
        assert!(may(2000, &[]));
        // Named user without r: refused even if a group of theirs has it.
        assert!(!may(2001, &[300]));
        // Owning group: none.
        assert!(!may(3000, &[group]));
        // A named group grants it; one of several matching is enough.
        assert!(may(3000, &[300]));
        assert!(may(3000, &[group, 300]));
        // Group 301 has w only (and the mask has no w anyway).
        assert!(!may(3000, &[301]));
        // Everyone else: other, nothing.
        assert!(!may(3000, &[999]));

        // The mask limits named users and groups, not the owner or other.
        let masked = Acl::parse(&raw(&[
            (ACL_USER_OBJ, 4, NONE),
            (ACL_USER, 7, 2000),
            (ACL_GROUP_OBJ, 5, NONE),
            (ACL_MASK, 0, NONE),
            (ACL_OTHER, 4, NONE),
        ]))
        .unwrap();
        let may = |uid, gids: &[u32], want| {
            masked.permits(&Identity::new("u", uid, gids.to_vec()), owner, group, want)
        };
        assert!(may(owner, &[], READ));
        assert!(!may(2000, &[], READ));
        // In the owning group, masked to nothing: refused, though other
        // would grant it (no falling through from a matching group).
        assert!(!may(3000, &[group], READ));
        assert!(may(3000, &[], READ));
        assert!(!may(3000, &[], SEARCH));

        // Through `permits`: an ACL replaces the mode bits; one that could
        // not be read refuses.
        let mut n = node(owner, group, 0o777);
        n.acl = Some(Ok(acl.clone()));
        assert!(!permits(&Identity::new("u", 3000, vec![999]), &n, READ));
        n.acl = Some(Err("broken".into()));
        assert!(!permits(&Identity::new("u", owner, vec![]), &n, READ));
    }

    #[test]
    fn mode_bits_like_the_kernel() {
        let jane = Identity::new("jane", 1000, vec![100, 200]);
        // Owner, group (primary and supplementary), other.
        assert!(permits(&jane, &node(1000, 1, 0o400), READ));
        assert!(permits(&jane, &node(2000, 100, 0o040), READ));
        assert!(permits(&jane, &node(2000, 200, 0o040), READ));
        assert!(permits(&jane, &node(2000, 300, 0o004), READ));
        assert!(!permits(&jane, &node(2000, 300, 0o440), READ));
        // No falling through: the owner class decides for the owner, the
        // group class for members.
        assert!(!permits(&jane, &node(1000, 100, 0o044), READ));
        assert!(!permits(&jane, &node(2000, 200, 0o404), READ));
        // Search is the x bit.
        assert!(permits(&jane, &node(2000, 300, 0o001), SEARCH));
        assert!(!permits(&jane, &node(2000, 300, 0o004), SEARCH));
    }

    /// The current user, from the real NSS.
    fn me() -> Arc<Identity> {
        // SAFETY: no preconditions.
        let uid = unsafe { libc::geteuid() };
        let pwd = unsafe { libc::getpwuid(uid) };
        assert!(!pwd.is_null(), "the test user must be known to NSS");
        let name = unsafe { CStr::from_ptr((*pwd).pw_name) }
            .to_string_lossy()
            .into_owned();
        Arc::new(lookup(&name).unwrap().unwrap())
    }

    #[test]
    fn nss_lookups() {
        let me = me();
        // SAFETY: no preconditions.
        assert_eq!(me.uid, unsafe { libc::geteuid() });
        assert!(me.in_group(unsafe { libc::getegid() }));
        assert_eq!(lookup("no-such-user-zg").unwrap(), None);
        assert_eq!(lookup("nul\0byte").unwrap(), None);

        let users = Users::new(0);
        assert_eq!(*users.get(&me.name).unwrap(), *me);
        assert_eq!(users.get("no-such-user-zg"), Err(UserRefused::Unknown));
        // Cached, also when unknown.
        assert!(users.cache.lock().contains_key("no-such-user-zg"));
        // root, uid 0, is below any min_uid above 0.
        assert_eq!(Users::new(1).get("root"), Err(UserRefused::SystemAccount));
    }

    fn chmod(path: &Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn parents_and_symlinks() {
        let me = me();
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let dir = base.join("dir");
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("tas.nc");
        std::fs::write(&file, b"x").unwrap();
        chmod(&base, 0o755);
        chmod(&dir, 0o755);
        chmod(&file, 0o644);
        // Someone else, in none of the file's groups.
        let other = Arc::new(Identity::new("other", me.uid + 12345, vec![me.uid + 12345]));
        // A member of the file's group, not its owner.
        let member = Arc::new(Identity::new("member", me.uid + 12346, vec![me.gids[0]]));
        let gid = std::fs::metadata(&file).unwrap().gid();
        let member = if member.in_group(gid) {
            member
        } else {
            Arc::new(Identity::new("member", me.uid + 12346, vec![gid]))
        };

        let may = |id: &Arc<Identity>, p: &Path| Checker::new(id.clone()).may_read(p);
        assert!(may(&me, &file) && may(&other, &file) && may(&member, &file));

        // Only the owner and group may read the file.
        chmod(&file, 0o640);
        assert!(may(&me, &file) && may(&member, &file) && !may(&other, &file));
        chmod(&file, 0o600);
        assert!(may(&me, &file) && !may(&member, &file));
        chmod(&file, 0o644);

        // A directory above without search for others: the file is out of
        // reach though readable itself; readable without x does not help.
        chmod(&dir, 0o754);
        assert!(may(&me, &file) && may(&member, &file) && !may(&other, &file));
        chmod(&base, 0o700);
        assert!(may(&me, &file) && !may(&member, &file));
        chmod(&base, 0o755);
        chmod(&dir, 0o755);

        // Symlinks are never followed; the canonical path decides.
        let link = base.join("link.nc");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(!may(&me, &link));
        assert!(may(&me, &link.canonicalize().unwrap()));
        let link_dir = base.join("linkdir");
        std::os::unix::fs::symlink(&dir, &link_dir).unwrap();
        assert!(!may(&me, &link_dir.join("tas.nc")));

        // Gone or relative: no.
        assert!(!may(&me, &dir.join("missing.nc")));
        assert!(!may(&me, Path::new("tas.nc")));

        // One checker remembers directories across files.
        let mut checker = Checker::new(other.clone());
        assert!(checker.may_read(&file));
        assert!(checker.dirs.contains_key(&dir) && checker.dirs.contains_key(&base));

        // A real ACL, where the file system supports them: a file nobody
        // but its owner may read by mode, opened to `other` by name.
        chmod(&file, 0o600);
        assert!(!may(&other, &file));
        let acl = raw(&[
            (ACL_USER_OBJ, 6, NONE),
            (ACL_USER, 4, other.uid),
            (ACL_GROUP_OBJ, 0, NONE),
            (ACL_MASK, 4, NONE),
            (ACL_OTHER, 0, NONE),
        ]);
        if set_acl(&file, &acl) {
            assert_eq!(access_acl(&file).unwrap().as_deref(), Some(&acl[..]));
            assert!(may(&other, &file) && !may(&member, &file));
        }
    }

    /// Set `system.posix_acl_access`; false where the file system has no
    /// ACLs (then the test above checks mode bits only).
    fn set_acl(path: &Path, raw: &[u8]) -> bool {
        use std::os::unix::ffi::OsStrExt;
        let c_path = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: valid C strings and a buffer of raw.len() bytes.
        let rc = unsafe {
            libc::setxattr(
                c_path.as_ptr(),
                c"system.posix_acl_access".as_ptr(),
                raw.as_ptr().cast(),
                raw.len(),
                0,
            )
        };
        if rc == 0 {
            return true;
        }
        let err = std::io::Error::last_os_error();
        assert!(
            matches!(err.raw_os_error(), Some(libc::ENOTSUP)),
            "setting an ACL failed: {err}"
        );
        false
    }
}
