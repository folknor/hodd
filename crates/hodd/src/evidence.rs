//! What a snapshot itself shows about its backup, without the journal or the status of the
//! host that made it. Reconciliation and retention both judge snapshots by this alone.

use hodd_repo::repofile::SnapshotFile;

use crate::protocol::tags::{ARTIFACT_CHECKS_TAG, MANIFEST_FAILURE_TAG, run_id_of};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Evidence {
    Complete,
    Partial,
    /// Restic wrote or rewrote it, which drops hodd's counts, or its run had artifacts to
    /// check and an older hodd that did not record the result in the snapshot.
    Unknown,
}

impl Evidence {
    /// A count or tag that shows something missing always counts. Everything else, a restic
    /// rewrite included, can only take away the proof that a backup is complete.
    ///
    /// The run's own check of its artifacts also follows the index and the trees to them,
    /// possibly in the host's cached copies. If only that fails, the host judges the run
    /// partial and the snapshot does not show it. This is intended. A store that did not
    /// answer this host leaves the snapshot's condition open. Before maintenance forgets
    /// anything, `restic check` on the NAS reads every indexed pack without a cache, which
    /// finds missing and damaged ones. A look-up that finds a file absent against the counts
    /// means a bug in hodd, and does not tell which of the two is wrong. The host also has no
    /// way to say it here: the snapshot is already stored, an append-only server does not let
    /// it be replaced, and a second one would leave the first as it is.
    pub(crate) fn of(s: &SnapshotFile) -> Self {
        let summary = s.summary.as_ref();
        if summary.is_some_and(|sum| {
            sum.error_count > 0 || sum.unrepaired_trees > 0 || sum.expected_files_missing > 0
        }) || s.tags.contains(MANIFEST_FAILURE_TAG)
            || s.tags.contains(hodd_repo::UNREPAIRED_TREES_TAG)
        {
            Self::Partial
        } else if s.original.is_none()
            && s.tags.iter().any(|tag| run_id_of(tag).is_some())
            && summary
                .is_some_and(|sum| sum.expected_files > 0 || !s.tags.contains(ARTIFACT_CHECKS_TAG))
        {
            Self::Complete
        } else {
            Self::Unknown
        }
    }
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, Result};

    use super::*;
    use crate::protocol::tags::{HODD_TAG, run_tag};

    #[test]
    fn evidence_comes_from_the_snapshot_itself() -> Result<()> {
        use Evidence::{Complete, Partial, Unknown};

        // Tag, expected files, those missing: as written, and after a rewrite that kept them.
        for (tag, expected, missing, written, rewritten) in [
            (None, 0, 0, Complete, Unknown),
            (Some(MANIFEST_FAILURE_TAG), 0, 0, Partial, Partial),
            (
                Some(hodd_repo::UNREPAIRED_TREES_TAG),
                0,
                0,
                Partial,
                Partial,
            ),
            (Some(ARTIFACT_CHECKS_TAG), 2, 0, Complete, Unknown),
            (Some(ARTIFACT_CHECKS_TAG), 2, 1, Partial, Partial),
            // The tag was removed.
            (None, 2, 1, Partial, Partial),
            // From a hodd that did not record the result.
            (Some(ARTIFACT_CHECKS_TAG), 0, 0, Unknown, Unknown),
        ] {
            let mut s = hodd_repo::SnapshotOptions::default()
                .add_tags(HODD_TAG)?
                .add_tags(&run_tag("run"))?;
            if let Some(tag) = tag {
                s = s.add_tags(tag)?;
            }
            let mut s = s.to_snapshot()?;
            let summary = s.summary.as_mut().context("summary")?;
            summary.expected_files = expected;
            summary.expected_files_missing = missing;
            assert_eq!(Evidence::of(&s), written, "{tag:?} {expected} {missing}");
            s.original = Some("f".repeat(64).parse()?);
            assert_eq!(Evidence::of(&s), rewritten, "{tag:?} {expected} {missing}");
        }

        let mut s = hodd_repo::SnapshotOptions::default()
            .add_tags(&run_tag("run"))?
            .to_snapshot()?;
        for count in [
            |s: &mut hodd_repo::repofile::SnapshotSummary| s.error_count = 1,
            |s: &mut hodd_repo::repofile::SnapshotSummary| s.unrepaired_trees = 1,
        ] {
            let mut s = s.clone();
            count(s.summary.as_mut().context("summary")?);
            assert_eq!(Evidence::of(&s), Partial);
        }
        let mut manual = s.clone();
        manual.tags = HODD_TAG.parse()?;
        assert_eq!(Evidence::of(&manual), Unknown);
        s.summary = None;
        assert_eq!(Evidence::of(&s), Unknown);
        Ok(())
    }
}
