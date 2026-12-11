//! Windows event log output (docs/design.md §6.4): source `hodd`, Application log, one
//! event per run with the status JSON as the message. The source is registered by
//! `ps/register-task.ps1` (`New-EventLog`, message file `EventLogMessages.dll`, whose
//! messages are `%1` for every id).

use crate::exit::Exit;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Information,
    Warning,
    Error,
}

/// Event id and level per exit: 1000 ok, 1001 partial, 1003 timeout, 1002 everything else
/// (failed, interrupted).
pub fn event_for(exit: Exit) -> (u32, Level) {
    match exit {
        Exit::Ok => (1000, Level::Information),
        Exit::Partial => (1001, Level::Warning),
        Exit::Timeout => (1003, Level::Error),
        _ => (1002, Level::Error),
    }
}

/// `ReportEventW` limits one insertion string to 31,839 characters.
#[cfg_attr(not(windows), allow(dead_code))]
pub const MAX_MESSAGE: usize = 31_000;

/// The message, cut at a char boundary if too long.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn message(json: &str) -> String {
    if json.chars().count() <= MAX_MESSAGE {
        return json.to_string();
    }
    let mut s: String = json.chars().take(MAX_MESSAGE).collect();
    s.push_str(" ...(truncated; see status.json)");
    s
}

/// Writes one event. Errors are returned for the log, never fatal.
#[cfg(windows)]
pub fn write(exit: Exit, json: &str) -> std::io::Result<()> {
    use windows_sys::Win32::System::EventLog::{
        DeregisterEventSource, EVENTLOG_ERROR_TYPE, EVENTLOG_INFORMATION_TYPE,
        EVENTLOG_WARNING_TYPE, RegisterEventSourceW, ReportEventW,
    };

    let (id, level) = event_for(exit);
    let kind = match level {
        Level::Information => EVENTLOG_INFORMATION_TYPE,
        Level::Warning => EVENTLOG_WARNING_TYPE,
        Level::Error => EVENTLOG_ERROR_TYPE,
    };
    let source: Vec<u16> = "hodd\0".encode_utf16().collect();
    // SAFETY: NUL-terminated source name; local computer.
    let h = unsafe { RegisterEventSourceW(std::ptr::null(), source.as_ptr()) };
    if h.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let text: Vec<u16> = message(json)
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let strings = [text.as_ptr()];
    // SAFETY: one NUL-terminated insertion string, no raw data, no user SID.
    let ok = unsafe {
        ReportEventW(
            h,
            kind,
            0,
            id,
            std::ptr::null_mut(),
            1,
            0,
            strings.as_ptr(),
            std::ptr::null(),
        )
    };
    let err = (ok == 0).then(std::io::Error::last_os_error);
    // SAFETY: handle from RegisterEventSourceW, released once.
    unsafe { DeregisterEventSource(h) };
    err.map_or(Ok(()), Err)
}

#[cfg(not(windows))]
pub fn write(exit: Exit, _json: &str) -> std::io::Result<()> {
    log::debug!(
        "event log (Windows only): event {} not written",
        event_for(exit).0
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        assert_eq!(event_for(Exit::Ok), (1000, Level::Information));
        assert_eq!(event_for(Exit::Partial), (1001, Level::Warning));
        assert_eq!(event_for(Exit::Fatal).0, 1002);
        assert_eq!(event_for(Exit::VssFailed).0, 1002);
        assert_eq!(event_for(Exit::Interrupted).0, 1002);
        assert_eq!(event_for(Exit::Timeout), (1003, Level::Error));
    }

    #[test]
    fn long_messages_are_cut() {
        assert_eq!(message("{}"), "{}");
        let long = "ä".repeat(MAX_MESSAGE + 10);
        let m = message(&long);
        assert!(m.starts_with(&"ä".repeat(MAX_MESSAGE)));
        assert!(m.ends_with("see status.json)"));
    }
}
