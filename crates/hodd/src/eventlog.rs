//! Windows Application log output. With event logging enabled, an admitted run sends its
//! status JSON, shortened when needed, after attempting the status write. A refusal after
//! configuration loads and before status publication sends its exit code and reason instead.
//! A configuration load failure precedes the event-log setting and is reported on stderr.
//! The source ([`SOURCE`]) is registered by `ps/register-task.ps1` (`EventLog.CreateEventSource`,
//! which registers the .NET runtime's event message file, whose messages are `%1` for every id).

use std::path::Path;

#[cfg(any(windows, test))]
use serde_json::{Value, json};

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

/// The Windows log [`SOURCE`] belongs to: hodd writes through the source, which
/// `ps/register-task.ps1` registers under this log. `check-config --json` reports it.
pub const LOG: &str = "Application";

/// UTF-16 budget for one insertion string, with room for its terminating NUL.
#[cfg(any(windows, test))]
const MAX_MESSAGE: usize = 31_000;

/// The supervisor-owned entries at the end of the status diagnostics, which shortening
/// keeps: `errors` and `warnings` count the trailing counter lines the supervisor
/// appended after the samples, and `status_failed` says the status write failed and its
/// error follows those counters as the last error. Passed as facts, never recognised by
/// wording.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tail {
    pub errors: usize,
    pub warnings: usize,
    pub status_failed: bool,
}

#[cfg(any(windows, test))]
fn message(text: &str, status_path: &Path, tail: Tail) -> serde_json::Result<String> {
    // The supervisor passes the pretty status. If that fits it is sent as it is, since
    // people read it in the event viewer. Otherwise whitespace goes first, and samples only
    // if the compact form is too long as well.
    if text.encode_utf16().count() <= MAX_MESSAGE {
        return Ok(text.to_owned());
    }

    let mut status: Value = serde_json::from_str(text)?;
    let compact = serde_json::to_string(&status)?;
    let compact_units = compact.encode_utf16().count();
    if compact_units <= MAX_MESSAGE {
        return Ok(compact);
    }

    // An older status file may still exist, so checking the path would not tell us
    // whether this run published its report; the supervisor says so instead.
    let status_failed = tail.status_failed;

    // Reserve space for both counts using their maximum possible values. `units` is thus an
    // upper bound, a few digits above the result at most.
    let mut omitted = json!({
        "errors": status["errors"].as_array().map_or(0, Vec::len),
        "warnings": status["warnings"].as_array().map_or(0, Vec::len),
    });
    let mut units =
        compact_units + r#","event_log_omitted":"#.len() + serde_json::to_string(&omitted)?.len();

    // Keep the earliest samples and the supervisor's summaries. Remove warning
    // samples before error samples so errors have more room.
    for field in ["warnings", "errors"] {
        let mut count = 0;
        if let Some(entries) = status.get_mut(field).and_then(Value::as_array_mut) {
            let kept = if field == "errors" {
                tail.errors + usize::from(status_failed)
            } else {
                tail.warnings
            };
            for index in (0..entries.len().saturating_sub(kept)).rev() {
                if units <= MAX_MESSAGE {
                    break;
                }
                let entry = entries.remove(index);
                units -= serde_json::to_string(&entry)?.encode_utf16().count();
                units -= usize::from(!entries.is_empty());
                count += 1;
            }
        }
        omitted[field] = json!(count);
    }
    if units <= MAX_MESSAGE {
        status["event_log_omitted"] = omitted;
        return serde_json::to_string(&status);
    }

    // Other fields can exhaust the budget even after every sample is removed.
    let mut notice = json!({
        "message": if status_failed {
            "Event status exceeds the size limit; writing the status file failed"
        } else {
            "Event status exceeds the size limit; see status_file"
        },
        "host": status["host"].take(),
        "run_id": status["run_id"].take(),
        "log": status["log"].take(),
        "exit_code": status["exit_code"].take(),
        "errors": status["errors"].take(),
        "warnings": status["warnings"].take(),
        "event_log_omitted": omitted,
    });
    if !status_failed {
        notice["status_file"] = json!(status_path.display().to_string());
    }
    let text = serde_json::to_string(&notice)?;
    if text.encode_utf16().count() <= MAX_MESSAGE {
        return Ok(text);
    }

    // A configured host, path, or write error can itself exhaust the budget.
    shorten_notice_field(&mut notice["host"]);
    shorten_notice_field(&mut notice["log"]);
    if status_failed
        && let Some(error) = notice["errors"]
            .as_array_mut()
            .and_then(|errors| errors.last_mut())
    {
        shorten_notice_field(error);
    }
    let text = serde_json::to_string(&notice)?;
    if text.encode_utf16().count() <= MAX_MESSAGE {
        return Ok(text);
    }

    if let Some(path) = notice.get_mut("status_file") {
        shorten_notice_field(path);
        notice["message"] = json!("Event status exceeds the size limit; status_file is truncated");
    }
    serde_json::to_string(&notice)
}

#[cfg(any(windows, test))]
fn shorten_notice_field(field: &mut Value) {
    // Each shortened field costs at most 6 UTF-16 units per character after JSON
    // escaping, leaving room for the generated run ID, exit code and counters.
    if let Some(text) = field.as_str()
        && let Some((end, _)) = text.char_indices().nth(1024)
    {
        *field = json!(format!("{}...", &text[..end]));
    }
}

#[cfg(any(windows, test))]
fn refusal_message(exit: Exit, run_id: Option<&str>, reason: &str) -> serde_json::Result<String> {
    let mut notice = json!({
        "run_id": run_id,
        "exit_code": exit.code(),
        "message": reason,
    });
    let text = serde_json::to_string(&notice)?;
    if text.encode_utf16().count() <= MAX_MESSAGE {
        return Ok(text);
    }
    shorten_notice_field(&mut notice["message"]);
    serde_json::to_string(&notice)
}

/// Writes one status event. Errors are returned for the log, never fatal.
#[cfg(windows)]
pub fn write(exit: Exit, json: &str, status_path: &Path, tail: Tail) -> std::io::Result<()> {
    write_message(exit, &message(json, status_path, tail)?)
}

#[cfg(not(windows))]
pub fn write(exit: Exit, _json: &str, _status_path: &Path, _tail: Tail) -> std::io::Result<()> {
    skip_event(exit);
    Ok(())
}

/// Writes a refusal event for an attempt that never reached status publication.
#[cfg(windows)]
pub fn write_refusal(exit: Exit, run_id: Option<&str>, reason: &str) -> std::io::Result<()> {
    write_message(exit, &refusal_message(exit, run_id, reason)?)
}

#[cfg(not(windows))]
pub fn write_refusal(exit: Exit, _run_id: Option<&str>, _reason: &str) -> std::io::Result<()> {
    skip_event(exit);
    Ok(())
}

#[cfg(windows)]
fn write_message(exit: Exit, text: &str) -> std::io::Result<()> {
    let (id, level) = event_for(exit);
    crate::platform::write_event(SOURCE, id, level, text)
}

#[cfg(not(windows))]
fn skip_event(exit: Exit) {
    log::debug!(
        "event log (Windows only): event {} not written",
        event_for(exit).0
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS_PATH: &str = r"D:\reports\backup.json";
    const ERROR_SUMMARY: &str = "2 more file errors not shown. See the run log for details.";
    const WARNING_SUMMARY: &str = "3 more warnings not shown. See the run log for details.";
    const RETRY_SUMMARY: &str =
        "Repository REST retries scheduled: 4. See the run log for details.";

    #[test]
    fn refusals_report_the_exit_and_reason_without_a_status_file() -> serde_json::Result<()> {
        let text = refusal_message(Exit::Locked, None, "run lock held")?;
        assert_eq!(
            serde_json::from_str::<Value>(&text)?,
            json!({"exit_code": 11, "run_id": null, "message": "run lock held"})
        );

        let reason = format!("maintenance window {}", "\u{1F600}".repeat(MAX_MESSAGE));
        let text = refusal_message(Exit::MaintenanceWindow, Some("run"), &reason)?;
        assert!(text.encode_utf16().count() <= MAX_MESSAGE);
        let notice: Value = serde_json::from_str(&text)?;
        assert_eq!(notice["exit_code"], 23);
        assert_eq!(notice["run_id"], "run");
        assert!(notice["message"].as_str().is_some_and(|message| {
            message.starts_with("maintenance window ") && message.ends_with("...")
        }));
        Ok(())
    }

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
        assert_eq!(
            message(&json, Path::new(STATUS_PATH), Tail::default())?,
            json
        );
        Ok(())
    }

    /// Whitespace is given up before any diagnostic is.
    #[test]
    fn message_stays_pretty_until_only_the_compact_form_fits() -> serde_json::Result<()> {
        let status = |len: usize| json!({"errors": ["a".repeat(len)], "warnings": []});
        let overhead = serde_json::to_string_pretty(&status(0))?.len();
        let send = |text: &str| message(text, Path::new(STATUS_PATH), Tail::default());

        for len in [1, MAX_MESSAGE - overhead] {
            let fits = serde_json::to_string_pretty(&status(len))?;
            assert_eq!(fits.len(), overhead + len);
            assert_eq!(send(&fits)?, fits);
        }

        let status = status(MAX_MESSAGE - overhead + 1);
        let too_long = serde_json::to_string_pretty(&status)?;
        let compact = serde_json::to_string(&status)?;
        assert!(too_long.len() > MAX_MESSAGE && compact.len() <= MAX_MESSAGE);
        assert_eq!(send(&too_long)?, compact);
        Ok(())
    }

    #[test]
    fn message_trims_diagnostics_to_fit_in_utf16() -> serde_json::Result<()> {
        let json = json!({
            "run_id": "run",
            "errors": [
                "first error",
                "\u{1F600}".repeat(MAX_MESSAGE / 2),
                ERROR_SUMMARY,
                "writing status: access denied",
            ],
            "warnings": ["first warning", WARNING_SUMMARY, RETRY_SUMMARY],
        })
        .to_string();
        assert!(json.chars().count() < MAX_MESSAGE);

        let tail = Tail {
            errors: 1,
            warnings: 2,
            status_failed: true,
        };
        let text = message(&json, Path::new(STATUS_PATH), tail)?;
        assert!(text.encode_utf16().count() <= MAX_MESSAGE);
        assert_eq!(
            serde_json::from_str::<Value>(&text)?,
            json!({
                "run_id": "run",
                "errors": ["first error", ERROR_SUMMARY, "writing status: access denied"],
                "warnings": [WARNING_SUMMARY, RETRY_SUMMARY],
                "event_log_omitted": {"errors": 1, "warnings": 1},
            }),
        );
        Ok(())
    }

    #[test]
    fn oversized_non_diagnostic_fields_get_a_json_notice() -> serde_json::Result<()> {
        let json = json!({
            "host": "backup-host",
            "run_id": "run",
            "exit_code": 3,
            "log": "runs/run/hodd.log",
            "artifacts": ["\u{1F600}".repeat(MAX_MESSAGE)],
            "errors": [ERROR_SUMMARY],
            "warnings": [],
        })
        .to_string();
        let tail = Tail {
            errors: 1,
            ..Tail::default()
        };
        let text = message(&json, Path::new(STATUS_PATH), tail)?;
        assert!(text.encode_utf16().count() <= MAX_MESSAGE);
        let notice: Value = serde_json::from_str(&text)?;
        assert_eq!(notice["status_file"], STATUS_PATH);
        assert_eq!(notice["log"], "runs/run/hodd.log");
        assert_eq!(notice["host"], "backup-host");
        assert_eq!(notice["run_id"], "run");
        assert_eq!(notice["exit_code"], 3);
        assert_eq!(notice["errors"], json!([ERROR_SUMMARY]));
        Ok(())
    }

    #[test]
    fn overflow_after_status_write_failure_keeps_bounded_failure() -> serde_json::Result<()> {
        let failure = format!("writing status: {}", "\u{1F600}".repeat(MAX_MESSAGE));
        let json = json!({
            "host": "backup-host",
            "run_id": "run",
            "exit_code": 1,
            "errors": [ERROR_SUMMARY, failure],
            "warnings": [WARNING_SUMMARY],
        })
        .to_string();
        let tail = Tail {
            errors: 1,
            warnings: 1,
            status_failed: true,
        };
        let text = message(&json, Path::new(STATUS_PATH), tail)?;
        assert!(text.encode_utf16().count() <= MAX_MESSAGE);
        let notice: Value = serde_json::from_str(&text)?;
        assert!(notice.get("status_file").is_none());
        assert_eq!(notice["exit_code"], 1);
        assert_eq!(notice["errors"][0], ERROR_SUMMARY);
        assert!(
            notice["errors"][1].as_str().is_some_and(|line| {
                line.starts_with("writing status: ") && line.ends_with("...")
            })
        );
        assert_eq!(notice["warnings"], json!([WARNING_SUMMARY]));
        Ok(())
    }
}
