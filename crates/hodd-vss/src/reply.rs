//! The worker's single replies. Portable, so that what happens to one nobody takes is tested
//! on Linux.

use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};

use crate::error::{CleanupIssue, CreateError};
use crate::types::{Completion, Created};

pub(crate) type Notify = Arc<dyn Fn() + Send + Sync>;

/// How an outcome is logged when no caller takes it. It can run on either side's thread, also
/// while a caller is giving up at a deadline, so it only logs.
pub trait LogUnread {
    fn log_unread(&self);
}

impl LogUnread for Result<Created, CreateError> {
    fn log_unread(&self) {
        match self {
            // The drive warnings are about a backup from the set, which there will not be.
            Ok(created) => {
                let label = created.label();
                for finding in &created.findings {
                    log::warn!("abandoned {label}: {finding}");
                }
                for line in created.history.details() {
                    log::warn!("abandoned {label}: {line}");
                }
            }
            Err(e) => {
                log::warn!("abandoned VSS create failed: {e}");
                for line in e.details() {
                    log::warn!("abandoned VSS create: {line}");
                }
            }
        }
    }
}

impl LogUnread for Completion {
    fn log_unread(&self) {
        let findings = self.findings().into_iter().map(|f| f.to_string());
        for line in findings.chain(self.problems()) {
            log::warn!(
                "{}: unread completion: {line}",
                crate::error::set_label(self.set_id)
            );
        }
    }
}

/// An abort's outcome. The session has logged each issue already.
impl LogUnread for Vec<CleanupIssue> {
    fn log_unread(&self) {}
}

/// A reply on its way. A buffered send can succeed just before the receiver is dropped, so
/// the fallback travels with the value: whoever drops it untaken logs it.
pub(crate) struct Unread<T: LogUnread>(Option<T>);

impl<T: LogUnread> Unread<T> {
    pub fn take(mut self) -> Option<T> {
        self.0.take()
    }
}

impl<T: LogUnread> Drop for Unread<T> {
    fn drop(&mut self) {
        if let Some(value) = &self.0 {
            value.log_unread();
        }
    }
}

/// The sending end of a single reply. Publishes its value or disconnects before waking the
/// receiver.
pub(crate) struct Reply<T: LogUnread> {
    sender: Sender<Unread<T>>,
    // Fields drop in declaration order. Disconnect before notifying on worker loss.
    _notify: NotifyOnDrop,
}

impl<T: LogUnread> Reply<T> {
    pub fn channel(notify: Option<Notify>) -> (Self, Receiver<Unread<T>>) {
        let (sender, receiver) = mpsc::channel();
        let reply = Self {
            sender,
            _notify: NotifyOnDrop(notify),
        };
        (reply, receiver)
    }

    /// Hands the value back if nobody can receive it. The caller decides when to drop, and
    /// so log, it.
    pub fn send(self, value: T) -> Result<(), Unread<T>> {
        self.sender.send(Unread(Some(value))).map_err(|e| e.0)
    }
}

struct NotifyOnDrop(Option<Notify>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        if let Some(notify) = &self.0 {
            notify();
        }
    }
}

/// The failure a create has already published, without waiting. A published set is dropped,
/// and so logs what it carried. So does an outcome published later.
pub(crate) fn published_failure(
    ready: &Receiver<Unread<Result<Created, CreateError>>>,
) -> Option<CreateError> {
    match ready.try_recv().ok()?.0.take()? {
        Err(e) => Some(e),
        Ok(created) => {
            drop(Unread(Some(Ok(created))));
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::mpsc::TryRecvError;

    use super::*;
    use crate::error::ErrorKind;
    use crate::path::ShadowMap;
    use crate::types::Guid;

    struct Probe(Arc<AtomicU32>);

    impl LogUnread for Probe {
        fn log_unread(&self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A value is logged exactly once if nobody takes it, whether the receiver went before
    /// the send or with the value queued, and never if somebody does.
    #[test]
    fn an_untaken_reply_is_logged() {
        let logged = Arc::new(AtomicU32::new(0));
        let probe = || Probe(Arc::clone(&logged));

        let (reply, receiver) = Reply::channel(None);
        assert!(reply.send(probe()).is_ok());
        assert_eq!(logged.load(Ordering::Relaxed), 0);
        drop(receiver);
        assert_eq!(logged.load(Ordering::Relaxed), 1);

        let (reply, receiver) = Reply::channel(None);
        drop(receiver);
        let unsent = reply.send(probe());
        assert_eq!(
            logged.load(Ordering::Relaxed),
            1,
            "the sender decides when an unsent value is logged"
        );
        drop(unsent);
        assert_eq!(logged.load(Ordering::Relaxed), 2);

        let (reply, receiver) = Reply::channel(None);
        assert!(reply.send(probe()).is_ok());
        let value = receiver.try_recv().ok().and_then(Unread::take);
        assert!(value.is_some());
        drop((receiver, value));
        assert_eq!(logged.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_cutoff_takes_a_failure_already_published() {
        let (reply, receiver) = Reply::channel(None);
        assert!(published_failure(&receiver).is_none(), "nothing published");
        assert!(reply.send(Err(ErrorKind::NoRoots.into())).is_ok());
        assert!(matches!(
            published_failure(&receiver).as_ref().map(CreateError::kind),
            Some(ErrorKind::NoRoots)
        ));

        let (reply, receiver) = Reply::channel(None);
        let created = Created {
            set_id: Guid::NIL,
            snapshots: Vec::new(),
            map: ShadowMap::default(),
            inventory: Vec::new(),
            writers: Vec::new(),
            findings: Vec::new(),
            drive_warnings: Vec::new(),
            history: crate::error::CreateHistory::default(),
        };
        assert!(reply.send(Ok(created)).is_ok());
        assert!(published_failure(&receiver).is_none(), "a set is no error");

        let (reply, receiver) = Reply::channel(None);
        drop(reply);
        assert!(published_failure(&receiver).is_none(), "the worker is gone");
    }

    #[test]
    fn reply_notifies_after_publication_or_disconnect() {
        let logged = Arc::new(AtomicU32::new(0));
        for publish in [true, false] {
            let (sender, receiver) = mpsc::channel();
            let receiver = Mutex::new(receiver);
            let (observed, result) = mpsc::channel();
            let reply = Reply {
                sender,
                _notify: NotifyOnDrop(Some(Arc::new(move || {
                    let receiver = receiver
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let seen = receiver.try_recv().map(|value| value.take().is_some());
                    assert!(observed.send(seen).is_ok());
                }))),
            };
            if publish {
                assert!(reply.send(Probe(Arc::clone(&logged))).is_ok());
            } else {
                drop(reply);
            }
            let expected = if publish {
                Ok(true)
            } else {
                Err(TryRecvError::Disconnected)
            };
            assert_eq!(result.try_recv(), Ok(expected));
        }
    }
}
