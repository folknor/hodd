//! User and group names for the numeric owners of Unix entries.
//!
//! The names come from the system's account databases (NSS), so they are the ones the host
//! itself shows, domain accounts included. A node keeps its numeric ids whatever happens
//! here: stock restic uses a name only with `--ownership-by-name`, and falls back to the id.
//!
//! A directory service that is slow or down can leave different owners without a name in
//! each backup. That rewrites the trees that name them, but no file is read again. A missing
//! name is not filled in from the parent snapshot or an earlier run: an id can have been
//! given to another account since, and `--ownership-by-name` would then restore the file to
//! the previous holder, where a node without a name falls back to the id.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::CStr;
use std::io;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crate::attributes::MetadataNote;

const INITIAL_BUFFER_BYTES: usize = 1 << 10;
const MAX_BUFFER_BYTES: usize = 1 << 20;
/// Attempts at one lookup that signals keep interrupting.
const INTERRUPTED_ATTEMPTS: usize = 8;
/// How long one walk waits for the account databases, all its lookups together, apart from
/// [`FREE_WAIT`]. They can ask a directory service that hangs, and a file server can have
/// thousands of owners, so a limit per lookup would not bound the walk.
const WAIT_BUDGET: Duration = Duration::from_secs(60);
/// What each answered lookup may take without using up the budget, so that a service that
/// answers keeps its names however many owners there are. An answer that there is no such
/// account counts too: files of deleted accounts are common. A failed lookup is charged in
/// full, or a service that only fails could hold up the walk for hours.
const FREE_WAIT: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Owner {
    User(u32),
    Group(u32),
}

impl std::fmt::Display for Owner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::User(id) => write!(f, "user id {id}"),
            Self::Group(id) => write!(f, "group id {id}"),
        }
    }
}

type Answer = io::Result<Option<Vec<u8>>>;
type Lookup = fn(Owner) -> Answer;

fn system(owner: Owner) -> Answer {
    match owner {
        Owner::User(id) => user(id),
        Owner::Group(id) => group(id),
    }
}

/// One walk's lookups. Each id is asked for once, failures included, so an account service
/// that is down costs one attempt and one note per id, not one per entry.
#[derive(Debug)]
pub struct OwnerNames(RefCell<Lookups>);

#[derive(Debug)]
struct Lookups {
    names: HashMap<Owner, Option<String>>,
    service: Service,
    /// Problems the walk has not taken yet. Kept here and not on the entry that met them,
    /// which may be dropped while its cached result stays.
    unreported: Vec<MetadataNote>,
}

/// Where answers come from. The calls cannot be cancelled, so a thread of its own makes them
/// and the walk only waits for it.
#[derive(Debug)]
enum Service {
    Idle(Lookup, Duration),
    Running(Helper),
    /// Given up for the rest of the walk. A thread still in a call is left behind: it holds
    /// nothing of the walk's, and ends with the process.
    Stopped,
}

#[derive(Debug)]
struct Helper {
    questions: Sender<Owner>,
    answers: Receiver<Answer>,
    /// What is left of the walk's budget.
    left: Duration,
}

impl Helper {
    fn start(lookup: Lookup, left: Duration) -> io::Result<Self> {
        let (questions, asked) = mpsc::channel();
        let (answer, answers) = mpsc::channel();
        _ = thread::Builder::new()
            .name("owner-names".into())
            .spawn(move || {
                for owner in asked {
                    if answer.send(lookup(owner)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            questions,
            answers,
            left,
        })
    }

    /// `Err` is the reason to ask nothing more.
    fn ask(&mut self, owner: Owner) -> Result<Answer, &'static str> {
        const USED_UP: &str = "this backup's time for user and group name lookups is used up";
        // Checked here and not after the lookup that used it up, which may be the last one.
        if self.left.is_zero() {
            return Err(USED_UP);
        }
        let asked = Instant::now();
        // A failed send means the thread is gone, which the receive reports.
        _ = self.questions.send(owner);
        let answer = self
            .answers
            .recv_timeout(self.left.saturating_add(FREE_WAIT))
            .map_err(|e| match e {
                RecvTimeoutError::Timeout => USED_UP,
                RecvTimeoutError::Disconnected => "the lookup thread ended",
            })?;
        self.left = self.left.saturating_sub(charge(asked.elapsed(), &answer));
        Ok(answer)
    }
}

/// What a lookup that took `waited` costs the budget.
fn charge(waited: Duration, answer: &Answer) -> Duration {
    match answer {
        Ok(_) => waited.saturating_sub(FREE_WAIT),
        Err(_) => waited,
    }
}

impl Default for OwnerNames {
    fn default() -> Self {
        Self::new(system, WAIT_BUDGET)
    }
}

impl OwnerNames {
    fn new(lookup: Lookup, budget: Duration) -> Self {
        Self(RefCell::new(Lookups {
            names: HashMap::new(),
            service: Service::Idle(lookup, budget),
            unreported: Vec::new(),
        }))
    }

    /// The names of a user and a group id. `None` where the id has no name, or none that
    /// could be recorded.
    pub fn of(&self, uid: u32, gid: u32) -> (Option<String>, Option<String>) {
        let lookups = &mut *self.0.borrow_mut();
        (
            lookups.name(Owner::User(uid)),
            lookups.name(Owner::Group(gid)),
        )
    }

    /// A lookup that failed for a user id.
    #[cfg(test)]
    pub fn fail(&self, uid: u32) {
        let answer = Err(io::Error::from_raw_os_error(libc::EIO));
        _ = self.0.borrow_mut().record(Owner::User(uid), answer);
    }

    /// The problems met since the last call.
    pub fn take_notes(&self) -> Vec<MetadataNote> {
        std::mem::take(&mut self.0.borrow_mut().unreported)
    }
}

impl Lookups {
    fn name(&mut self, owner: Owner) -> Option<String> {
        if let Some(name) = self.names.get(&owner) {
            return name.clone();
        }
        let answer = self.ask(owner)?;
        self.record(owner, answer)
    }

    /// `None` once the service has been given up.
    fn ask(&mut self, owner: Owner) -> Option<Answer> {
        if let Service::Idle(lookup, budget) = self.service {
            match Helper::start(lookup, budget) {
                Ok(helper) => self.service = Service::Running(helper),
                Err(e) => return self.stop(&format!("the lookup thread did not start: {e}")),
            }
        }
        let Service::Running(helper) = &mut self.service else {
            return None;
        };
        match helper.ask(owner) {
            Ok(answer) => Some(answer),
            Err(why) => self.stop(&format!("{why}, at {owner}")),
        }
    }

    fn stop(&mut self, why: &str) -> Option<Answer> {
        self.service = Service::Stopped;
        self.unreported
            .push(MetadataNote::OwnerNamesStopped(format!(
                "{why}. Owners not looked up before are recorded with the numeric id only"
            )));
        None
    }

    fn record(&mut self, owner: Owner, answer: Answer) -> Option<String> {
        // A name that is not UTF-8 is left out: the node's JSON could only hold another name.
        let name = answer.and_then(|name| {
            name.filter(|name| !name.is_empty())
                .map(|name| {
                    String::from_utf8(name).map_err(|e| {
                        io::Error::other(format!("`{}` is not UTF-8", e.as_bytes().escape_ascii()))
                    })
                })
                .transpose()
        });
        let name = name.unwrap_or_else(|e| {
            self.unreported
                .push(MetadataNote::OwnerName(format!("{owner}: {e}")));
            None
        });
        _ = self.names.insert(owner, name.clone());
        name
    }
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
        use std::sync::atomic::{AtomicUsize, Ordering};
        static CALLS: AtomicUsize = AtomicUsize::new(0);
        fn answer(owner: Owner) -> Answer {
            _ = CALLS.fetch_add(1, Ordering::Relaxed);
            match owner {
                Owner::User(1) => Ok(Some(b"alex".to_vec())),
                Owner::User(2) => Ok(None),
                Owner::User(3) => Ok(Some(Vec::new())),
                Owner::User(4) => Ok(Some(b"al\xffx".to_vec())),
                Owner::User(_) => Err(io::Error::from_raw_os_error(libc::EIO)),
                Owner::Group(_) => Ok(Some(b"staff".to_vec())),
            }
        }
        let names = OwnerNames::new(answer, WAIT_BUDGET);
        for (uid, name, notes) in [
            (1, Some("alex"), 0),
            (2, None, 0),
            (3, None, 0),
            (4, None, 1),
            (5, None, 1),
        ] {
            for notes in [notes, 0] {
                let (user, group) = names.of(uid, 1);
                assert_eq!((user.as_deref(), group.as_deref()), (name, Some("staff")));
                assert_eq!(names.take_notes().len(), notes, "{uid}");
            }
        }
        // Five users and one group.
        assert_eq!(CALLS.load(Ordering::Relaxed), 6);
    }

    /// A service that hangs costs the walk its budget once, whatever number of ids follows.
    #[test]
    fn a_hanging_service_is_given_up_once() {
        fn hang(owner: Owner) -> Answer {
            match owner {
                Owner::User(1) => Ok(Some(b"known".to_vec())),
                Owner::Group(1) => Ok(None),
                _ => loop {
                    thread::park();
                },
            }
        }
        let names = OwnerNames::new(hang, Duration::from_millis(200));
        assert_eq!(names.of(1, 1).0.as_deref(), Some("known"));
        assert_eq!(names.take_notes(), []);
        let started = Instant::now();
        for id in 2..1000 {
            assert_eq!(names.of(id, id), (None, None));
        }
        assert!(started.elapsed() < Duration::from_secs(30));
        assert_eq!(names.of(1, 1).0.as_deref(), Some("known"));
        assert!(matches!(
            names.take_notes().as_slice(),
            [MetadataNote::OwnerNamesStopped(why)] if why.contains("user id 2")
        ));
    }

    #[test]
    fn only_an_answered_lookup_has_free_time() {
        let failed = || Err(io::Error::from_raw_os_error(libc::EIO));
        let ms = Duration::from_millis;
        for (waited, answer, cost) in [
            (FREE_WAIT, Ok(Some(b"alex".to_vec())), ms(0)),
            (FREE_WAIT, Ok(None), ms(0)),
            (FREE_WAIT + ms(5), Ok(None), ms(5)),
            (ms(5), failed(), ms(5)),
            (FREE_WAIT + ms(5), failed(), FREE_WAIT + ms(5)),
        ] {
            assert_eq!(charge(waited, &answer), cost, "{waited:?} {answer:?}");
        }
    }

    /// Together the answers take longer than the budget, and still every owner has its name.
    #[test]
    fn answers_within_the_free_time_never_use_up_the_budget() {
        fn slow(_: Owner) -> Answer {
            thread::sleep(Duration::from_millis(2));
            Ok(Some(b"name".to_vec()))
        }
        let names = OwnerNames::new(slow, Duration::from_millis(150));
        for id in 0..50 {
            assert_eq!(names.of(id, id).0.as_deref(), Some("name"), "{id}");
        }
        assert_eq!(names.take_notes(), []);
    }

    /// The lookup that uses up the budget is still recorded. Only an owner that then goes
    /// without a name is worth a note.
    #[test]
    fn a_spent_budget_is_reported_by_the_next_new_owner() {
        fn failing(owner: Owner) -> Answer {
            match owner {
                Owner::User(1) => {
                    thread::sleep(Duration::from_millis(5));
                    Err(io::Error::from_raw_os_error(libc::EIO))
                }
                _ => Ok(Some(b"staff".to_vec())),
            }
        }
        let names = OwnerNames::new(failing, Duration::from_millis(1));
        assert_eq!(names.of(1, 1), (None, None));
        assert!(matches!(
            names.take_notes().as_slice(),
            [MetadataNote::OwnerName(_), MetadataNote::OwnerNamesStopped(why)]
                if why.contains("group id 1")
        ));
        assert_eq!(names.of(2, 2), (None, None));
        assert_eq!(names.take_notes(), []);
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
