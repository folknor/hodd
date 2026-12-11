//! Windows event log output (docs/design.md §6.4): Application log, one
//! event per run with the status JSON as the message. The source ([`SOURCE`]) is
//! registered by `ps/register-task.ps1` (`New-EventLog`, message file
//! `EventLogMessages.dll`, whose messages are `%1` for every id).

use crate::exit::{Exit, Outcome};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Information,
    Warning,
    Error,
}

/// Event id and level per exit: 1000 ok, 1001 partial, 1003 timeout, 1002 everything else
/// (failed, interrupted).
pub fn event_for(exit: Exit) -> (u32, Level) {
    match exit.outcome() {
        Outcome::Complete => (1000, Level::Information),
        Outcome::Partial => (1001, Level::Warning),
        Outcome::Timeout => (1003, Level::Error),
        Outcome::Failed => (1002, Level::Error),
    }
}

/// The Application log event source. `ps/register-task.ps1` registers it under the name
/// `hodd check-config --event-source` prints.
pub const SOURCE: &str = "hodd";

/// UTF-16 budget for one insertion string, with room for its terminating NUL.
#[cfg(any(windows, test))]
const MAX_MESSAGE: usize = 31_000;

#[cfg(any(windows, test))]
fn message(json: &str) -> serde_json::Result<String> {
    let mut status: serde_json::Value = serde_json::from_str(json)?;
    if json.encode_utf16().count() <= MAX_MESSAGE {
        return Ok(json.to_owned());
    }

    let compact = serde_json::to_string(&status)?;
    let mut units = compact.encode_utf16().count();
    if units <= MAX_MESSAGE {
        return Ok(compact);
    }

    // Preserve the earliest diagnostics and give errors priority over warnings.
    for field in ["warnings", "errors"] {
        if let Some(entries) = status
            .get_mut(field)
            .and_then(serde_json::Value::as_array_mut)
        {
            while units > MAX_MESSAGE {
                let Some(entry) = entries.pop() else {
                    break;
                };
                units -= serde_json::to_string(&entry)?.encode_utf16().count();
                // Removing an entry also removes a comma if any entries remain.
                units -= usize::from(!entries.is_empty());
            }
        }
    }
    if units <= MAX_MESSAGE {
        return serde_json::to_string(&status);
    }

    // Other status fields can exhaust the budget on their own.
    Ok(r#"{"message":"Event status exceeds the size limit; see status.json"}"#.to_owned())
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
    let text: Vec<u16> = message(json)?
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let source: Vec<u16> = SOURCE.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: NUL-terminated source name; local computer.
    let h = unsafe { RegisterEventSourceW(std::ptr::null(), source.as_ptr()) };
    if h.is_null() {
        return Err(std::io::Error::last_os_error());
    }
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
    fn message_preserves_json_at_the_utf16_limit() {
        let remaining = MAX_MESSAGE - r#"{"errors":["a"]}"#.len();
        let json = format!(r#"{{"errors":["{}a"]}}"#, "\u{1F600}".repeat(remaining / 2));
        assert_eq!(json.encode_utf16().count(), MAX_MESSAGE);
        assert_eq!(message(&json).unwrap(), json);
    }

    #[test]
    fn message_trims_diagnostics_to_fit_in_utf16() {
        let json = serde_json::json!({
            "run_id": "run",
            "errors": ["first error", "\u{1F600}".repeat(MAX_MESSAGE / 2)],
            "warnings": ["first warning"],
        })
        .to_string();
        assert!(json.chars().count() < MAX_MESSAGE);

        let text = message(&json).unwrap();
        assert!(text.encode_utf16().count() <= MAX_MESSAGE);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            serde_json::json!({"run_id": "run", "errors": ["first error"], "warnings": []}),
        );
    }

    #[test]
    fn oversized_non_diagnostic_fields_get_a_json_notice() {
        let json = serde_json::json!({"host": "\u{1F600}".repeat(MAX_MESSAGE)}).to_string();
        let text = message(&json).unwrap();
        assert!(text.encode_utf16().count() <= MAX_MESSAGE);
        let notice: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert!(notice["message"].as_str().unwrap().contains("status.json"));
    }
}
