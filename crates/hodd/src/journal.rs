//! The run journal `runs.jsonl` (docs/design.md §6.2 steps 1-2): append-only, one JSON
//! line per state change; the last line for a run id wins. This, not `status.json`, is
//! the record of unresolved runs.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;

use anyhow::{Context, Result};
use hodd_repo::jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::lock::RunLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    /// Written before anything else; a hard kill leaves it.
    Started,
    /// A snapshot with this run's tag exists.
    Committed,
    /// Definitely no snapshot.
    Not,
    /// Could not tell (timeout, lost reply); resolved by a later run.
    Unknown,
}

impl std::fmt::Display for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Started => "started",
            Self::Committed => "committed",
            Self::Not => "not",
            Self::Unknown => "unknown",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Quality {
    Complete,
    Partial,
}

impl std::fmt::Display for Quality {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub run_id: String,
    pub state: State,
    pub time: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality: Option<Quality>,
    /// Set when the state was found by looking up the run tag after the fact.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reconciled: bool,
}

impl Entry {
    pub fn new(run_id: &str, state: State) -> Self {
        Self::at(run_id, state, Timestamp::now())
    }

    pub fn at(run_id: &str, state: State, time: Timestamp) -> Self {
        Self {
            run_id: run_id.to_string(),
            state,
            time: time.to_string(),
            snapshot_id: None,
            quality: None,
            reconciled: false,
        }
    }

    pub fn is_unresolved(&self) -> bool {
        matches!(self.state, State::Started | State::Unknown)
    }

    pub fn is_good(&self) -> bool {
        self.state == State::Committed && self.quality == Some(Quality::Complete)
    }
}

/// The exclusive borrow keeps the state directory locked and allows one journal
/// handle per lock. Appends need exclusive access to the handle for torn-line repair.
pub struct Journal<'a> {
    path: PathBuf,
    _lock: &'a mut RunLock,
}

#[derive(Default)]
pub struct JournalRead {
    pub entries: Vec<Entry>,
    pub warnings: Vec<String>,
}

impl<'a> Journal<'a> {
    pub fn new(lock: &'a mut RunLock) -> Self {
        Self {
            path: lock.state_dir().join("runs.jsonl"),
            _lock: lock,
        }
    }

    pub fn append(&mut self, e: &Entry) -> Result<()> {
        let mut line = serde_json::to_string(e).with_context(|| {
            format!(
                "serializing run {} for journal {}",
                e.run_id,
                self.path.display()
            )
        })?;
        line.push('\n');
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .open(&self.path)
            .with_context(|| format!("opening journal {}", self.path.display()))?;
        // After a torn write, start on a fresh line so only the torn entry is lost.
        let len = f
            .metadata()
            .with_context(|| format!("reading metadata for journal {}", self.path.display()))?
            .len();
        if len > 0 {
            use std::io::{Read, Seek, SeekFrom};
            let mut last = [0u8; 1];
            f.seek(SeekFrom::Start(len - 1))
                .and_then(|_| f.read_exact(&mut last))
                .with_context(|| {
                    format!("checking last byte of journal {}", self.path.display())
                })?;
            if last[0] != b'\n' {
                line.insert(0, '\n');
            }
        }
        f.write_all(line.as_bytes()).with_context(|| {
            format!(
                "appending run {} to journal {}",
                e.run_id,
                self.path.display()
            )
        })?;
        f.sync_data()
            .with_context(|| format!("syncing journal {}", self.path.display()))?;
        Ok(())
    }

    /// Latest entry per run id, in order of first appearance, and diagnostics for skipped
    /// lines. An I/O failure still fails the read.
    pub fn latest(&self) -> Result<JournalRead> {
        let f = match std::fs::File::open(&self.path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(JournalRead::default()),
            Err(e) => {
                return Err(e).with_context(|| format!("opening journal {}", self.path.display()));
            }
        };
        let mut order = Vec::new();
        let mut map: BTreeMap<String, Entry> = BTreeMap::new();
        let mut warnings = Vec::new();
        for (n, line) in BufReader::new(f).split(b'\n').enumerate() {
            let line = line.with_context(|| {
                format!("reading line {} of journal {}", n + 1, self.path.display())
            })?;
            let text = match std::str::from_utf8(&line) {
                Ok(text) => text,
                Err(err) => {
                    warnings.push(format!(
                        "journal line {} unreadable: {err} ({})",
                        n + 1,
                        self.path.display()
                    ));
                    continue;
                }
            };
            if text.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<Entry>(text) {
                Ok(e) => {
                    if !map.contains_key(&e.run_id) {
                        order.push(e.run_id.clone());
                    }
                    _ = map.insert(e.run_id.clone(), e);
                }
                Err(err) => warnings.push(format!(
                    "journal line {} unreadable: {err} ({})",
                    n + 1,
                    self.path.display()
                )),
            }
        }
        Ok(JournalRead {
            entries: order.into_iter().filter_map(|id| map.remove(&id)).collect(),
            warnings,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_line_wins_and_torn_lines_skipped() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("runs.jsonl");
        let mut lock = crate::lock::acquire(d.path()).unwrap().unwrap();
        let mut j = Journal::new(&mut lock);
        j.append(&Entry::new("a", State::Started)).unwrap();
        j.append(&Entry::new("b", State::Started)).unwrap();
        let mut done = Entry::new("a", State::Committed);
        done.quality = Some(Quality::Complete);
        done.snapshot_id = Some("s1".into());
        j.append(&done).unwrap();
        let mut f = OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(b"{\"run_id\":\"c\",\"sta").unwrap();
        j.append(&Entry::new("d", State::Not)).unwrap();
        let read = j.latest().unwrap();
        assert_eq!(read.warnings.len(), 1);
        assert!(read.warnings[0].starts_with("journal line 4 unreadable:"));
        let l = read.entries;
        assert_eq!(l.len(), 3);
        assert_eq!(l[2].run_id, "d");
        assert!(l[0].is_good());
        assert!(l[1].is_unresolved());
    }
}
