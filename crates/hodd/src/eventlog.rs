//! Windows event log output: Application log, one
//! event per run with the status JSON as the message. The source ([`SOURCE`]) is
//! registered by `ps/register-task.ps1` (`EventLog.CreateEventSource`, which registers the
//! .NET runtime's event message file, whose messages are `%1` for every id). Publication follows
//! the status write. Runs that return before publishing status send no event.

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
        Outcome::Failed | Outcome::Interrupted => (1002, Level::Error),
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
    // The supervisor passes serialized status. Parse only if it needs shortening.
    if json.encode_utf16().count() <= MAX_MESSAGE {
        return Ok(json.to_owned());
    }

    let mut status: serde_json::Value = serde_json::from_str(json)?;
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
    Ok(r#"{"message":"Event status exceeds the size limit; see the status file"}"#.to_owned())
}

/// Writes one event. Errors are returned for the log, never fatal.
#[cfg(windows)]
pub fn write(exit: Exit, json: &str) -> std::io::Result<()> {
    let (id, level) = event_for(exit);
    crate::platform::write_event(SOURCE, id, level, &message(json)?)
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
    use anyhow::Context as _;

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
    fn message_preserves_json_at_the_utf16_limit() -> serde_json::Result<()> {
        let remaining = MAX_MESSAGE - r#"{"errors":["a"]}"#.len();
        let json = format!(r#"{{"errors":["{}a"]}}"#, "\u{1F600}".repeat(remaining / 2));
        assert_eq!(json.encode_utf16().count(), MAX_MESSAGE);
        assert_eq!(message(&json)?, json);
        Ok(())
    }

    #[test]
    fn message_trims_diagnostics_to_fit_in_utf16() -> serde_json::Result<()> {
        let json = serde_json::json!({
            "run_id": "run",
            "errors": ["first error", "\u{1F600}".repeat(MAX_MESSAGE / 2)],
            "warnings": ["first warning"],
        })
        .to_string();
        assert!(json.chars().count() < MAX_MESSAGE);

        let text = message(&json)?;
        assert!(text.encode_utf16().count() <= MAX_MESSAGE);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text)?,
            serde_json::json!({"run_id": "run", "errors": ["first error"], "warnings": []}),
        );
        Ok(())
    }

    #[test]
    fn oversized_non_diagnostic_fields_get_a_json_notice() -> anyhow::Result<()> {
        let json = serde_json::json!({"host": "\u{1F600}".repeat(MAX_MESSAGE)}).to_string();
        let text = message(&json)?;
        assert!(text.encode_utf16().count() <= MAX_MESSAGE);
        let notice: serde_json::Value = serde_json::from_str(&text)?;
        assert!(
            notice["message"]
                .as_str()
                .context("message is a string")?
                .contains("status file")
        );
        Ok(())
    }
}
