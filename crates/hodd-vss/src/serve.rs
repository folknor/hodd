//! What the worker does with a set it has created, up to the end of the set. Portable, so that
//! every way the handle can go away is tested on Linux.

use std::sync::mpsc::Receiver;
use std::time::Instant;

use crate::error::CleanupIssue;
use crate::reply::{LogUnread, Reply};
use crate::types::Completion;

/// A command from the handle, with the channel its outcome goes back on.
pub(crate) enum Command {
    Complete {
        deadline: Instant,
        reply: Reply<Completion>,
    },
    Abort {
        reply: Reply<Vec<CleanupIssue>>,
    },
}

/// A created set, ended by one of these. Both log what they could not clean up.
pub(crate) trait LiveSet {
    /// The caller's deadline alone sets the budget of the finish, never the create options: the
    /// create's time-left cap says nothing about how long the finish may take.
    fn complete(self, deadline: Instant) -> Completion;
    fn teardown(self) -> Vec<CleanupIssue>;
}

/// Hands `created` over and carries out the one command that ends `set`. The handle can go
/// away before the handoff, with the value still unread, or after taking it. Each of them ends
/// in a teardown here.
pub(crate) fn serve<T: LogUnread>(
    set: impl LiveSet,
    created: T,
    ready: Reply<T>,
    commands: &Receiver<Command>,
) {
    if let Err(unread) = ready.send(created) {
        // Tear down first: nothing else is left to do for the caller.
        set.teardown();
        drop(unread);
        return;
    }
    match commands.recv() {
        Ok(Command::Complete { deadline, reply }) => drop(reply.send(set.complete(deadline))),
        Ok(Command::Abort { reply }) => drop(reply.send(set.teardown())),
        // Handle dropped: nobody is left to receive the issues.
        Err(_) => {
            set.teardown();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{self, Sender};
    use std::sync::{Arc, Mutex, PoisonError};

    use super::*;
    use crate::error::{CleanupStep, HResult};
    use crate::reply::Unread;
    use crate::types::{Guid, StatusReport};

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Event {
        Complete(Instant),
        Teardown,
        Unread,
    }

    const ISSUE: CleanupIssue = CleanupIssue {
        set_id: Guid::NIL,
        step: CleanupStep::Abort,
        hr: HResult(-1),
    };

    #[derive(Clone, Default)]
    struct Events(Arc<Mutex<Vec<Event>>>);

    impl Events {
        fn push(&self, event: Event) {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(event);
        }
        fn seen(&self) -> Vec<Event> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone()
        }
    }

    /// Records only the explicit calls. The real session also cleans up when dropped, which
    /// would hide a missing one.
    struct FakeSet(Events);

    impl LiveSet for FakeSet {
        fn complete(self, deadline: Instant) -> Completion {
            self.0.push(Event::Complete(deadline));
            Completion {
                set_id: Guid::NIL,
                notify: Ok(()),
                writers: StatusReport::NotCollected,
                deleted: 7,
                cleanup: Vec::new(),
            }
        }
        fn teardown(self) -> Vec<CleanupIssue> {
            self.0.push(Event::Teardown);
            vec![ISSUE]
        }
    }

    struct Value(Events);

    impl LogUnread for Value {
        fn log_unread(&self) {
            self.0.push(Event::Unread);
        }
    }

    fn complete(deadline: Instant) -> (Command, Receiver<Unread<Completion>>) {
        let (reply, outcome) = Reply::channel(None);
        (Command::Complete { deadline, reply }, outcome)
    }

    #[test]
    fn a_handle_gone_before_the_handoff_tears_the_set_down() {
        let events = Events::default();
        let (ready, receiver) = Reply::channel(None);
        drop(receiver);
        let (sender, commands) = mpsc::channel();
        // Must not be read. If it were, this would show it instead of hanging.
        let (command, _outcome) = complete(Instant::now());
        assert!(sender.send(command).is_ok());
        serve(
            FakeSet(events.clone()),
            Value(events.clone()),
            ready,
            &commands,
        );
        assert_eq!(events.seen(), [Event::Teardown, Event::Unread]);
        assert!(commands.try_recv().is_ok(), "the command was read");
    }

    /// The value is sent, and the handle goes away without reading it.
    #[test]
    fn a_handle_gone_with_the_value_queued_tears_the_set_down() {
        type Handle = (Receiver<Unread<Value>>, Sender<Command>);
        let events = Events::default();
        let (sender, commands) = mpsc::channel();
        let handle: Arc<Mutex<Option<Handle>>> = Arc::default();
        // The notification comes after the value is in the channel.
        let drop_handle = {
            let handle = Arc::clone(&handle);
            move || drop(handle.lock().unwrap_or_else(PoisonError::into_inner).take())
        };
        let (ready, receiver) = Reply::channel(Some(Arc::new(drop_handle)));
        *handle.lock().unwrap_or_else(PoisonError::into_inner) = Some((receiver, sender));
        serve(
            FakeSet(events.clone()),
            Value(events.clone()),
            ready,
            &commands,
        );
        assert_eq!(events.seen(), [Event::Unread, Event::Teardown]);
    }

    #[test]
    fn a_set_taken_ends_by_its_command_or_with_its_handle() {
        // Without a command the handle is dropped.
        let run = |command: Option<Command>| {
            let events = Events::default();
            let (ready, receiver) = Reply::channel(None);
            let (sender, commands) = mpsc::channel();
            if let Some(command) = command {
                assert!(sender.send(command).is_ok());
            }
            drop(sender);
            serve(
                FakeSet(events.clone()),
                Value(events.clone()),
                ready,
                &commands,
            );
            assert!(receiver.try_recv().ok().and_then(Unread::take).is_some());
            events.seen()
        };
        assert_eq!(run(None), [Event::Teardown]);

        let deadline = Instant::now() + std::time::Duration::from_secs(60);
        let (command, outcome) = complete(deadline);
        assert_eq!(run(Some(command)), [Event::Complete(deadline)]);
        let done = outcome.try_recv().ok().and_then(Unread::take);
        assert_eq!(done.map(|done| done.deleted), Some(7));

        let (reply, outcome) = Reply::channel(None);
        assert_eq!(run(Some(Command::Abort { reply })), [Event::Teardown]);
        let issues = outcome.try_recv().ok().and_then(Unread::take);
        assert_eq!(issues, Some(vec![ISSUE]));
    }
}
