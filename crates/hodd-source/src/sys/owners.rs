//! User and group names for the numeric owners of Unix entries.
//!
//! The names come from the system's account databases (NSS), so they are the ones the host
//! itself shows, domain accounts included. A node keeps its numeric ids whatever happens
//! here: stock restic uses a name only with `--ownership-by-name`, and falls back to the id.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::CStr;
use std::io;

use crate::attributes::MetadataNote;

const INITIAL_BUFFER_BYTES: usize = 1 << 10;
const MAX_BUFFER_BYTES: usize = 1 << 20;
/// Attempts at one lookup that signals keep interrupting.
const INTERRUPTED_ATTEMPTS: usize = 8;

/// One walk's lookups. Each id is asked for once, failures included, so an account service
/// that is down costs one attempt and one note per id, not one per entry.
#[derive(Debug, Default)]
pub struct OwnerNames(RefCell<Lookups>);

#[derive(Debug, Default)]
struct Lookups {
    users: HashMap<u32, Option<String>>,
    groups: HashMap<u32, Option<String>>,
    /// Problems the walk has not taken yet. Kept here and not on the entry that met them,
    /// which may be dropped while its cached result stays.
    unreported: Vec<MetadataNote>,
}

impl OwnerNames {
    /// The names of a user and a group id. `None` where the id has no name, or none that
    /// could be recorded.
    pub fn of(&self, uid: u32, gid: u32) -> (Option<String>, Option<String>) {
        let lookups = &mut *self.0.borrow_mut();
        (
            resolve(
                &mut lookups.users,
                &mut lookups.unreported,
                "user",
                uid,
                user,
            ),
            resolve(
                &mut lookups.groups,
                &mut lookups.unreported,
                "group",
                gid,
                group,
            ),
        )
    }

    /// A lookup that failed for a user id.
    #[cfg(test)]
    pub fn fail(&self, uid: u32) {
        let lookups = &mut *self.0.borrow_mut();
        _ = resolve(
            &mut lookups.users,
            &mut lookups.unreported,
            "user",
            uid,
            |_| Err(io::Error::from_raw_os_error(libc::EIO)),
        );
    }

    /// The problems met since the last call.
    pub fn take_notes(&self) -> Vec<MetadataNote> {
        std::mem::take(&mut self.0.borrow_mut().unreported)
    }
}

fn resolve(
    cache: &mut HashMap<u32, Option<String>>,
    unreported: &mut Vec<MetadataNote>,
    what: &str,
    id: u32,
    lookup: impl FnOnce(u32) -> io::Result<Option<Vec<u8>>>,
) -> Option<String> {
    if let Some(name) = cache.get(&id) {
        return name.clone();
    }
    // A name that is not UTF-8 is left out: the node's JSON could only hold another name.
    let name = lookup(id).and_then(|name| {
        name.filter(|name| !name.is_empty())
            .map(|name| {
                String::from_utf8(name).map_err(|e| {
                    io::Error::other(format!("`{}` is not UTF-8", e.as_bytes().escape_ascii()))
                })
            })
            .transpose()
    });
    let name = name.unwrap_or_else(|e| {
        unreported.push(MetadataNote::OwnerName(format!("{what} id {id}: {e}")));
        None
    });
    _ = cache.insert(id, name.clone());
    name
}

fn user(uid: u32) -> io::Result<Option<Vec<u8>>> {
    read(|buf| {
        let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
        let mut found = std::ptr::null_mut();
        // SAFETY: every pointer is to a live local, and `buf` is writable for its length.
        let code = unsafe {
            libc::getpwuid_r(
                uid,
                entry.as_mut_ptr(),
                buf.as_mut_ptr(),
                buf.len(),
                &raw mut found,
            )
        };
        // SAFETY: on success `found` is null or points to the filled `entry`, whose name is
        // a NUL-terminated string in `buf`. Both are alive here.
        let name = (code == 0 && !found.is_null()).then(|| unsafe { copy((*found).pw_name) });
        (code, name)
    })
}

fn group(gid: u32) -> io::Result<Option<Vec<u8>>> {
    read(|buf| {
        let mut entry = std::mem::MaybeUninit::<libc::group>::uninit();
        let mut found = std::ptr::null_mut();
        // SAFETY: every pointer is to a live local, and `buf` is writable for its length.
        let code = unsafe {
            libc::getgrgid_r(
                gid,
                entry.as_mut_ptr(),
                buf.as_mut_ptr(),
                buf.len(),
                &raw mut found,
            )
        };
        // SAFETY: as in `user`.
        let name = (code == 0 && !found.is_null()).then(|| unsafe { copy((*found).gr_name) });
        (code, name)
    })
}

/// # Safety
///
/// `name` is null or points to a NUL-terminated string.
unsafe fn copy(name: *const libc::c_char) -> Vec<u8> {
    if name.is_null() {
        return Vec::new();
    }
    // SAFETY: not null, and the caller's promise.
    unsafe { CStr::from_ptr(name) }.to_bytes().to_vec()
}

/// Runs a lookup that returns its error code, with a larger buffer while it asks for one.
fn read(
    mut call: impl FnMut(&mut [libc::c_char]) -> (libc::c_int, Option<Vec<u8>>),
) -> io::Result<Option<Vec<u8>>> {
    let mut buf = vec![0; INITIAL_BUFFER_BYTES];
    let mut interrupted = 0;
    loop {
        match call(&mut buf) {
            (0, name) => return Ok(name),
            // No such entry, or no such database: a minimal container has no names to
            // record. The other codes some systems use for a missing entry can also mean a
            // failed lookup, so those are reported.
            (libc::ENOENT | libc::ESRCH, _) => return Ok(None),
            (libc::ERANGE, _) if buf.len() < MAX_BUFFER_BYTES => buf.resize(buf.len() * 2, 0),
            (libc::EINTR, _) if interrupted + 1 < INTERRUPTED_ATTEMPTS => interrupted += 1,
            (code, _) => return Err(io::Error::from_raw_os_error(code)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_system_names_the_superuser() {
        let names = OwnerNames::default();
        assert_eq!(names.of(0, 0).0.as_deref(), Some("root"));
        assert!(names.of(0, 0).1.is_some());
        assert_eq!(names.take_notes(), []);
    }

    #[test]
    fn each_id_is_looked_up_and_reported_once() {
        type Case = (
            fn() -> io::Result<Option<Vec<u8>>>,
            Option<&'static str>,
            usize,
        );
        let cases: [Case; 5] = [
            (|| Ok(Some(b"alex".to_vec())), Some("alex"), 0),
            (|| Ok(None), None, 0),
            (|| Ok(Some(Vec::new())), None, 0),
            (|| Ok(Some(b"al\xffx".to_vec())), None, 1),
            (|| Err(io::Error::from_raw_os_error(libc::EIO)), None, 1),
        ];
        for (answer, name, notes) in cases {
            let (mut cache, mut unreported) = (HashMap::new(), Vec::new());
            let calls = std::cell::Cell::new(0);
            for _ in 0..2 {
                let found = resolve(&mut cache, &mut unreported, "user", 7, |_| {
                    calls.set(calls.get() + 1);
                    answer()
                });
                assert_eq!(found.as_deref(), name);
            }
            assert_eq!(
                (calls.get(), unreported.len()),
                (1, notes),
                "{unreported:?}"
            );
        }
    }

    #[test]
    fn retries_are_bounded_and_only_a_missing_entry_is_silent() {
        // (code, calls, error)
        for (code, calls, fails) in [
            (0, 1, false),
            (libc::ENOENT, 1, false),
            (libc::ESRCH, 1, false),
            (libc::EPERM, 1, true),
            (libc::EBADF, 1, true),
            (libc::EINTR, INTERRUPTED_ATTEMPTS, true),
            // 1 KiB doubled up to 1 MiB.
            (libc::ERANGE, 11, true),
        ] {
            let mut made = 0;
            let result = read(|_| {
                made += 1;
                (code, None)
            });
            assert_eq!((made, result.is_err()), (calls, fails), "{code}");
        }
        let grown = read(|buf| {
            if buf.len() < 4096 {
                (libc::ERANGE, None)
            } else {
                (0, Some(b"big".to_vec()))
            }
        });
        assert_eq!(grown.ok().flatten().as_deref(), Some(&b"big"[..]));
    }
}
