//! A shared lock in the repository, by restic's rules, so that restic's `check`, `forget`
//! and `prune` do not run while a backup does.

use std::{collections::HashSet, thread, time::Duration};

use crate::{
    backend::{
        BackendFile, FileType, ReadBackend, WriteBackend,
        decrypt::{DecryptBackend, DecryptReadBackend},
    },
    crypto::aespoly1305::Key,
    error::{ErrorKind, RusticError, RusticResult},
    id::Id,
    repofile::{LockFile, LockId, snapshotfile::now_utc},
};

/// Who a lock says holds it.
#[derive(Debug, Clone)]
pub struct LockOwner {
    /// The real name of this machine. See [`LockFile::hostname`].
    pub hostname: String,
    /// See [`LockFile::username`].
    pub username: String,
    /// A process that lives as long as the lock is needed.
    pub pid: u32,
}

/// The pauses between the requests of a [`RepositoryLock`].
#[derive(Debug, Clone, Copy)]
pub struct LockWaits {
    /// Between writing a lock and looking for others, for a store whose listings lag.
    pub settle: Duration,
    /// Before the second try of a step. Doubles for each further one.
    pub retry: Duration,
}

impl Default for LockWaits {
    /// Restic also waits 200 ms.
    fn default() -> Self {
        Self {
            settle: Duration::from_millis(200),
            retry: Duration::from_secs(1),
        }
    }
}

/// How often a step is tried. The backend itself does not retry.
const TRIES: u32 = 4;

/// Why there is no lock, or no proof of one.
#[derive(Debug)]
pub enum LockError {
    /// Another process holds this exclusive lock, or left it behind.
    Exclusive(LockId, Box<LockFile>),
    /// The lock is gone from the repository. Whatever its holder read there before may since
    /// have been deleted.
    Lost,
    /// A request failed, which says nothing about the lock.
    Failed(Box<RusticError>),
}

impl From<Box<RusticError>> for LockError {
    fn from(err: Box<RusticError>) -> Self {
        Self::Failed(err)
    }
}

/// A lock file this process has sent.
#[derive(Debug, Clone, Copy)]
struct Sent {
    id: LockId,
    /// It was in the repository at some time, so its upload is over. Without that, an upload
    /// whose reply was lost could still put it there.
    seen: bool,
}

/// A shared lock this process holds.
///
/// Restic judges a lock by its age, so it has to be replaced by a newer one from time to time
/// ([`Self::refresh`]). At any moment one of the files, the anchor, stands for the lock. Another
/// takes its place only once both were in one listing. So the repository was locked without a
/// gap from [`Repository::lock`](crate::Repository::lock) up to any moment at which the anchor
/// is listed ([`Self::confirm`]), however long the process slept in between.
///
/// That needs a removed anchor not to come back. Its name is the hash of its content, and each
/// content is encrypted afresh and sent once: the backend does not retry, and a file whose
/// upload was not seen to succeed never becomes the anchor.
///
/// Only [`Self::release`] ends the lock. Dropping it leaves the files in the repository, which
/// is what a caller that cannot rule out further writes wants.
#[derive(Debug)]
pub struct RepositoryLock {
    be: DecryptBackend<Key>,
    owner: LockOwner,
    waits: LockWaits,
    anchor: LockId,
    /// Everything sent and not known to be gone, the anchor included.
    sent: Vec<Sent>,
    /// The confirmation could not reach the repository, so the release does not insist.
    unreachable: bool,
}

impl RepositoryLock {
    /// See [`Repository::lock`](crate::Repository::lock).
    pub(crate) fn take(
        be: DecryptBackend<Key>,
        owner: LockOwner,
        waits: LockWaits,
    ) -> Result<(Self, Vec<(LockId, LockFile)>), LockError> {
        let mut lock = Self {
            be,
            owner,
            waits,
            anchor: LockId::default(),
            sent: Vec::new(),
            unreachable: false,
        };
        // Leaves a repository that is locked exclusively alone. A failure is no verdict: a
        // REST server answers 404 if there is no directory for locks, which the upload creates.
        if let Ok(listed) = lock.list() {
            _ = lock.others(&listed).map_or(Ok(Vec::new()), shared_only)?;
        }
        match lock.take_checked() {
            Ok(others) => Ok((lock, others)),
            Err(err) => {
                for problem in lock.release() {
                    log::debug!("giving up the repository lock: {problem}");
                }
                Err(err)
            }
        }
    }

    fn take_checked(&mut self) -> Result<Vec<(LockId, LockFile)>, LockError> {
        self.anchor = self.patiently(Self::send)?;
        thread::sleep(self.waits.settle);
        let others = self.patiently(|lock| {
            let listed = lock.list()?;
            if !has(&listed, lock.anchor) {
                return Err(RusticError::new(
                    ErrorKind::Backend,
                    "The repository lock {id} was written but is not listed.",
                )
                .attach_context("id", lock.anchor.to_hex().to_string()));
            }
            // A lock that vanishes before it is read may have been replaced by a newer one.
            // The next try then lists that.
            lock.others(&listed)
        })?;
        shared_only(others)
    }

    /// Runs `step` until it succeeds, up to [`TRIES`] times.
    fn patiently<T>(
        &mut self,
        mut step: impl FnMut(&mut Self) -> RusticResult<T>,
    ) -> RusticResult<T> {
        let mut wait = self.waits.retry;
        for _ in 1..TRIES {
            match step(self) {
                Ok(value) => return Ok(value),
                Err(err) => log::debug!("repository lock: {}", err.display_log()),
            }
            thread::sleep(wait);
            wait *= 2;
        }
        step(self)
    }

    /// Uploads a new lock file, once.
    fn send(&mut self) -> RusticResult<LockId> {
        let file = LockFile {
            time: now_utc(),
            exclusive: false,
            hostname: self.owner.hostname.clone(),
            username: self.owner.username.clone(),
            pid: self.owner.pid.into(),
            uid: 0,
            gid: 0,
        };
        let data = serde_json::to_vec(&file).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Failed to serialize a lock to JSON.",
                err,
            )
        })?;
        let (id, stored) = self.be.prepare_file(FileType::Lock, &data)?;
        let id = LockId::from(id);
        self.sent.push(Sent { id, seen: false });
        self.be.write_bytes(BackendFile::Lock, &id, stored.into())?;
        self.mark_seen(|sent| sent == id);
        Ok(id)
    }

    fn mark_seen(&mut self, seen: impl Fn(LockId) -> bool) {
        for sent in &mut self.sent {
            sent.seen |= seen(sent.id);
        }
    }

    fn list(&mut self) -> RusticResult<Vec<(Id, u32)>> {
        let listed = self.be.list_with_size(FileType::Lock)?;
        let ids: HashSet<Id> = listed.iter().map(|(id, _)| *id).collect();
        self.mark_seen(|sent| ids.contains(&*sent));
        Ok(listed)
    }

    /// Reads the listed locks of other processes. Restic ignores empty files, which an
    /// interrupted upload can leave, and refuses to go on beside one it cannot read.
    fn others(&self, listed: &[(Id, u32)]) -> RusticResult<Vec<(LockId, LockFile)>> {
        listed
            .iter()
            .filter(|(id, size)| *size != 0 && self.sent.iter().all(|sent| *sent.id != *id))
            .map(|(id, size)| {
                let id = LockId::from(*id);
                let file = self
                    .be
                    .get_file_at_most::<LockFile>(&id, *size)
                    .map_err(|err| {
                        err.prepend_guidance_line("The repository lock {lock} cannot be read.")
                            .attach_context("lock", id.to_hex().to_string())
                    })?;
                Ok((id, file))
            })
            .collect()
    }

    /// Replaces the lock file by a new one.
    ///
    /// # Errors
    ///
    /// * [`LockError::Lost`] if the lock was removed. It cannot be taken again.
    /// * [`LockError::Failed`] if it may still be there. Try again later.
    pub fn refresh(&mut self) -> Result<(), LockError> {
        // First, so that no new file appears for a lock that is lost.
        let listed = self.list()?;
        if !has(&listed, self.anchor) {
            return Err(LockError::Lost);
        }
        let id = self.send()?;
        thread::sleep(self.waits.settle);
        let listed = self.list()?;
        if !has(&listed, self.anchor) {
            return Err(LockError::Lost);
        }
        if !has(&listed, id) {
            return Err(LockError::Failed(
                RusticError::new(
                    ErrorKind::Backend,
                    "The repository lock {id} was written but is not listed.",
                )
                .attach_context("id", id.to_hex().to_string()),
            ));
        }
        // Before the old file is deleted: if the reply to that is lost, the file can vanish
        // at any time.
        self.anchor = id;
        for problem in self.sweep(Some(&listed)) {
            log::debug!("replacing the repository lock: {problem}");
        }
        Ok(())
    }

    /// Confirms that the repository was locked without a gap until now.
    ///
    /// # Errors
    ///
    /// * [`LockError::Lost`] if it was not.
    /// * [`LockError::Failed`] if that could not be found out.
    pub fn confirm(&mut self) -> Result<(), LockError> {
        let listed = self.patiently(Self::list);
        self.unreachable = listed.is_err();
        let listed = listed?;
        if has(&listed, self.anchor) {
            Ok(())
        } else {
            Err(LockError::Lost)
        }
    }

    /// Deletes every file this lock may still have in the repository. The holder must not
    /// write to the repository afterwards.
    ///
    /// Returns what stands in the way of restic: files that are, or may be, still there.
    #[must_use]
    pub fn release(mut self) -> Vec<String> {
        // No file stands for the lock from here on.
        self.anchor = LockId::default();
        if self.sent.is_empty() {
            return Vec::new();
        }
        let mut problems = Vec::new();
        let mut wait = self.waits.retry;
        let tries = if self.unreachable { 1 } else { TRIES };
        for attempt in 1..=tries {
            let listed = self.list();
            problems = self.sweep(listed.as_deref().ok());
            if self.sent.iter().all(|sent| !sent.seen) || attempt == tries {
                break;
            }
            thread::sleep(wait);
            wait *= 2;
        }
        problems.extend(self.sent.iter().filter(|sent| !sent.seen).map(|sent| {
            format!(
                "the upload of lock {} got no answer; it may still appear in the repository",
                sent.id.to_hex().as_str()
            )
        }));
        problems
    }

    /// Deletes the files that are not the anchor, and forgets those that are gone. Without a
    /// listing it tries to delete each. Returns the failures.
    fn sweep(&mut self, listed: Option<&[(Id, u32)]>) -> Vec<String> {
        let mut problems = Vec::new();
        let mut kept = Vec::new();
        for sent in std::mem::take(&mut self.sent) {
            if sent.id == self.anchor {
                kept.push(sent);
                continue;
            }
            if listed.is_some_and(|listed| !has(listed, sent.id)) {
                // An upload without an answer may still arrive.
                if !sent.seen {
                    kept.push(sent);
                }
                continue;
            }
            match self.be.remove(FileType::Lock, &sent.id) {
                // rest-server also answers 200 if there is no such file.
                Ok(()) if sent.seen => {}
                Ok(()) => kept.push(sent),
                Err(err) => {
                    if sent.seen {
                        problems.push(format!(
                            "lock {} could not be deleted: {}",
                            sent.id.to_hex().as_str(),
                            err.display_log()
                        ));
                    }
                    kept.push(sent);
                }
            }
        }
        self.sent = kept;
        problems
    }
}

/// Whether the listing holds this lock. An empty file is none, since restic ignores it.
fn has(listed: &[(Id, u32)], id: LockId) -> bool {
    listed
        .iter()
        .any(|(listed, size)| *listed == *id && *size != 0)
}

fn shared_only(others: Vec<(LockId, LockFile)>) -> Result<Vec<(LockId, LockFile)>, LockError> {
    match others.iter().find(|(_, file)| file.exclusive) {
        Some((id, file)) => Err(LockError::Exclusive(*id, Box::new(file.clone()))),
        None => Ok(others),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex, PoisonError};

    use bytes::Bytes;

    use super::*;
    use crate::{
        BytesList, ConfigOptions, KeyOptions, OpenStatus, Repository, RepositoryOptions,
        backends::LocalBackend, crypto::hasher::hash,
    };

    const NO_WAITS: LockWaits = LockWaits {
        settle: Duration::ZERO,
        retry: Duration::ZERO,
    };

    /// What becomes of a request.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Fate {
        /// It has its effect, and its reply arrives.
        Done,
        /// It has its effect, but its reply is lost.
        ReplyLost,
        /// It never arrives.
        Lost,
    }

    /// A local repository behind a connection whose uploads and deletions can fail.
    #[derive(Debug)]
    struct Shaky {
        store: LocalBackend,
        /// The fate of the next uploads and deletions. Those after it are done.
        fates: Mutex<Vec<Fate>>,
    }

    impl Shaky {
        fn next(&self, act: impl FnOnce() -> RusticResult<()>) -> RusticResult<()> {
            let mut fates = self.fates.lock().unwrap_or_else(PoisonError::into_inner);
            let fate = if fates.is_empty() {
                Fate::Done
            } else {
                fates.remove(0)
            };
            drop(fates);
            if fate != Fate::Lost {
                act()?;
            }
            if fate == Fate::Done {
                Ok(())
            } else {
                Err(RusticError::new(ErrorKind::Backend, "no reply"))
            }
        }

        fn fail_next(&self, fates: &[Fate]) {
            *self.fates.lock().unwrap_or_else(PoisonError::into_inner) = fates.to_vec();
        }

        fn locks(&self) -> Vec<Id> {
            self.store.list(FileType::Lock).unwrap()
        }
    }

    impl ReadBackend for Shaky {
        fn location(&self) -> String {
            self.store.location()
        }
        fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
            self.store.list_with_size(tpe)
        }
        fn read_partial(
            &self,
            tpe: FileType,
            id: &Id,
            offset: u32,
            length: u32,
        ) -> RusticResult<Bytes> {
            self.store.read_partial(tpe, id, offset, length)
        }
        fn read_full_at_most(&self, tpe: FileType, id: &Id, limit: u32) -> RusticResult<Bytes> {
            self.store.read_full_at_most(tpe, id, limit)
        }
    }

    impl WriteBackend for Shaky {
        fn create(&self) -> RusticResult<()> {
            self.store.create()
        }
        fn write_bytes(&self, file: BackendFile, id: &Id, content: BytesList) -> RusticResult<()> {
            self.next(|| self.store.write_bytes(file, id, content))
        }
        fn write_new(&self, tpe: FileType, id: &Id, content: Bytes) -> RusticResult<()> {
            self.store.write_new(tpe, id, content)
        }
        fn remove(&self, tpe: FileType, id: &Id) -> RusticResult<()> {
            self.next(|| self.store.remove(tpe, id))
        }
    }

    struct Fixture {
        _dir: hodd_test_fixture::TestDir,
        repo: Repository<OpenStatus>,
        be: Arc<Shaky>,
    }

    impl Fixture {
        fn new() -> anyhow::Result<Self> {
            let dir = hodd_test_fixture::TestDir::new()?;
            let store = LocalBackend::new(dir.path());
            let repo = Repository::new(&RepositoryOptions::default(), Arc::new(store.clone()))
                .init("test", &KeyOptions::cheap_kdf(), &ConfigOptions::default())?;
            let be = Arc::new(Shaky {
                store,
                fates: Mutex::default(),
            });
            Ok(Self {
                _dir: dir,
                repo,
                be,
            })
        }

        fn take(&self) -> Result<(RepositoryLock, Vec<(LockId, LockFile)>), LockError> {
            let owner = LockOwner {
                hostname: "host".into(),
                username: "run".into(),
                pid: 7,
            };
            self.repo.lock(self.be.clone(), owner, NO_WAITS)
        }

        fn write_lock(&self, exclusive: bool) -> anyhow::Result<Id> {
            let data = format!(
                r#"{{"time":"2026-01-02T03:04:05.123456789+01:00","exclusive":{exclusive},"hostname":"nas","username":"root","pid":12}}"#
            );
            let (id, stored) = self
                .repo
                .dbe()
                .prepare_file(FileType::Lock, data.as_bytes())?;
            self.be
                .store
                .write_bytes(BackendFile::Lock, &id, stored.into())?;
            Ok(id)
        }
    }

    #[test]
    fn a_lock_lies_beside_shared_ones_and_is_gone_after_its_release() -> anyhow::Result<()> {
        let f = Fixture::new()?;
        let other = f.write_lock(false)?;
        let (mut lock, others) = f.take().unwrap();
        assert_eq!(others.len(), 1);
        assert_eq!(*others[0].0, other);
        assert_eq!(others[0].1.hostname, "nas");
        assert_eq!(f.be.locks().len(), 2);

        let first = lock.anchor;
        lock.refresh().unwrap();
        assert_ne!(lock.anchor, first);
        assert_eq!(f.be.locks().len(), 2);
        lock.confirm().unwrap();
        assert_eq!(lock.release(), Vec::<String>::new());
        assert_eq!(f.be.locks(), [other]);
        Ok(())
    }

    #[test]
    fn an_exclusive_or_unreadable_lock_refuses() -> anyhow::Result<()> {
        let f = Fixture::new()?;
        let exclusive = f.write_lock(true)?;
        let Err(LockError::Exclusive(id, file)) = f.take() else {
            anyhow::bail!("locked beside an exclusive lock");
        };
        assert_eq!(*id, exclusive);
        assert_eq!(
            file.to_string(),
            "root (process 12 on nas), last refreshed 2026-01-02T02:04:05.123456789Z"
        );
        assert_eq!(f.be.locks(), [exclusive]);
        f.be.store.remove(FileType::Lock, &exclusive)?;

        let bad = b"not a lock";
        let id = hash(bad);
        f.be.store
            .write_bytes(BackendFile::Lock, &id, bad.to_vec().into())?;
        assert!(matches!(f.take(), Err(LockError::Failed(_))));
        assert_eq!(f.be.locks(), [id]);
        f.be.store.remove(FileType::Lock, &id)?;

        // Restic ignores an empty one too.
        let id = Id::random()?;
        f.be.store
            .write_bytes(BackendFile::Lock, &id, BytesList::default())?;
        let (_, others) = f.take().unwrap();
        assert_eq!(others.len(), 0);
        Ok(())
    }

    /// Whatever file is removed, or replaced by one of the same process, a lock that was gone
    /// for a moment is never confirmed.
    #[test]
    fn a_removed_lock_is_lost_for_good() -> anyhow::Result<()> {
        let f = Fixture::new()?;
        let (mut lock, _) = f.take().unwrap();
        lock.refresh().unwrap();
        f.be.store.remove(FileType::Lock, &lock.anchor)?;
        assert!(matches!(lock.refresh(), Err(LockError::Lost)));
        // No new file for a lost lock.
        assert_eq!(f.be.locks(), []);
        assert!(matches!(lock.confirm(), Err(LockError::Lost)));
        assert_eq!(lock.release(), Vec::<String>::new());

        // An empty file under its name keeps no restic away.
        let (mut lock, _) = f.take().unwrap();
        f.be.store.remove(FileType::Lock, &lock.anchor)?;
        f.be.store
            .write_bytes(BackendFile::Lock, &lock.anchor, BytesList::default())?;
        assert!(matches!(lock.confirm(), Err(LockError::Lost)));
        f.be.store.remove(FileType::Lock, &lock.anchor)?;

        // The upload of a refresh arrives but not its reply, and the old lock is removed. The
        // new file stays, and must not count as the lock.
        let (mut lock, _) = f.take().unwrap();
        f.be.fail_next(&[Fate::ReplyLost]);
        assert!(matches!(lock.refresh(), Err(LockError::Failed(_))));
        f.be.store.remove(FileType::Lock, &lock.anchor)?;
        assert_eq!(f.be.locks().len(), 1);
        assert!(matches!(lock.confirm(), Err(LockError::Lost)));
        assert!(matches!(lock.refresh(), Err(LockError::Lost)));
        assert_eq!(lock.release(), Vec::<String>::new());
        assert_eq!(f.be.locks(), []);
        Ok(())
    }

    #[test]
    fn lost_requests_neither_lose_the_lock_nor_leave_files() -> anyhow::Result<()> {
        use Fate::{Done, Lost, ReplyLost};

        let f = Fixture::new()?;
        for upload in [Done, ReplyLost, Lost] {
            for deletion in [Done, ReplyLost, Lost] {
                f.be.fail_next(&[upload]);
                let (mut lock, _) = f.take().unwrap();
                f.be.fail_next(&[upload, deletion]);
                for _ in 0..3 {
                    assert!(!matches!(lock.refresh(), Err(LockError::Lost)));
                    lock.confirm().unwrap();
                }
                assert!(f.be.locks().contains(&*lock.anchor));
                f.be.fail_next(&[deletion]);
                let problems = lock.release();
                assert_eq!(f.be.locks(), [], "{upload:?} {deletion:?}");
                // Only an upload that was never seen is reported: it may still arrive.
                assert!(
                    problems.iter().all(|p| p.contains("got no answer")),
                    "{upload:?} {deletion:?} {problems:?}"
                );
                if upload != Lost && deletion != Lost {
                    assert_eq!(problems, Vec::<String>::new());
                }
            }
        }
        Ok(())
    }
}
