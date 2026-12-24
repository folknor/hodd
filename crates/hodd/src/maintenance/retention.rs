//! Which snapshots retention deletes.
//!
//! Restic applies the policy and hodd takes back some of its removals, since restic does
//! not know the counts that show a snapshot to be partial. Hodd only ever shortens restic's
//! list, so nothing restic would keep is deleted.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, bail, ensure};
use hodd_repo::SnapshotListing;
use hodd_repo::repofile::SnapshotFile;
use serde::Deserialize;

use crate::protocol::tags::{ARTIFACT_CHECKS_TAG, HODD_TAG, MANIFEST_FAILURE_TAG, run_id_of};

/// A calendar period that the policy can keep a number of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Period {
    Day,
    Week,
    Month,
    Year,
}

impl Period {
    /// The reason restic gives for the newest snapshot of a period that it selected. The
    /// extra snapshot kept while a count is not used up has another one ("oldest ...") and
    /// lies in a period that is selected already.
    const fn reason(self) -> &'static str {
        match self {
            Self::Day => "daily snapshot",
            Self::Week => "weekly snapshot",
            Self::Month => "monthly snapshot",
            Self::Year => "yearly snapshot",
        }
    }

    /// The period `snapshot` is in, by the UTC offset stored in its time, as in restic.
    fn of(self, snapshot: &SnapshotFile) -> (i16, i16) {
        let date = snapshot.time.date();
        match self {
            Self::Day => (date.year(), date.day_of_year()),
            Self::Week => {
                let week = date.iso_week_date();
                (week.year(), week.week().into())
            }
            Self::Month => (date.year(), date.month().into()),
            Self::Year => (date.year(), 0),
        }
    }
}

/// What a snapshot itself shows about its backup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Evidence {
    Complete,
    Partial,
    /// Restic wrote or rewrote it, which drops hodd's counts, or the backup had artifact
    /// checks, whose result only the backup host has.
    Unknown,
}

impl Evidence {
    fn of(s: &SnapshotFile) -> Self {
        let counted = s
            .summary
            .as_ref()
            .is_some_and(|sum| sum.error_count > 0 || sum.unrepaired_trees > 0);
        if counted
            || s.tags.contains(MANIFEST_FAILURE_TAG)
            || s.tags.contains(hodd_repo::UNREPAIRED_TREES_TAG)
        {
            Self::Partial
        } else if s.summary.is_some()
            && s.original.is_none()
            && s.tags.iter().any(|tag| run_id_of(tag).is_some())
            && !s.tags.contains(ARTIFACT_CHECKS_TAG)
        {
            Self::Complete
        } else {
            Self::Unknown
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Complete => "complete",
            Self::Partial => "partial",
            Self::Unknown => "completeness unknown",
        }
    }
}

/// Restic's `forget --json`, the parts used here. It writes empty lists as `null`.
#[derive(Deserialize)]
struct Group {
    keep: Option<Vec<Listed>>,
    remove: Option<Vec<Listed>>,
    reasons: Option<Vec<Reason>>,
}

#[derive(Deserialize)]
struct Listed {
    id: String,
}

#[derive(Deserialize)]
struct Reason {
    snapshot: Listed,
    matches: Option<Vec<String>>,
}

/// What happens to the snapshots of one host and path group, oldest first.
pub(super) struct GroupPlan<'a> {
    pub(super) decisions: Vec<Decision<'a>>,
}

pub(super) struct Decision<'a> {
    pub(super) snapshot: &'a SnapshotFile,
    /// Why it is kept. Empty if it is to be deleted.
    pub(super) reasons: Vec<String>,
}

impl Decision<'_> {
    pub(super) fn id(&self) -> String {
        id_of(self.snapshot)
    }

    pub(super) fn quality(&self) -> &'static str {
        Evidence::of(self.snapshot).label()
    }
}

fn id_of(snapshot: &SnapshotFile) -> String {
    snapshot.id.to_hex().as_str().to_owned()
}

/// Turns restic's plan into hodd's. `periods` are those the policy keeps a number of.
///
/// A complete snapshot must not go because a partial one took its place: not the last
/// complete one of the group, and not the last complete one of a period that restic
/// selected. A snapshot of unknown completeness cannot stand in for a complete one, and may
/// be the only good one, so the newest of those is spared too if it is newer. Sparing every
/// unknown one would be the only full guarantee, but on a host whose backups all have
/// artifact checks that keeps everything forever.
///
/// Fails if the plan and the listing do not hold the same snapshots, or if restic's reasons
/// are not the known ones, since the protection would then silently be missing.
pub(super) fn plan<'a>(
    restic: &[u8],
    listing: &'a SnapshotListing,
    periods: &[Period],
) -> Result<Vec<GroupPlan<'a>>> {
    ensure!(
        listing.is_complete(),
        "some snapshot files could not be read"
    );
    let mut unplanned: BTreeMap<String, &SnapshotFile> = listing
        .snapshots
        .iter()
        .filter(|s| s.tags.contains(HODD_TAG))
        .map(|s| (id_of(s), s))
        .collect();
    // Without a single group restic writes nothing.
    let groups: Vec<Group> = if restic.trim_ascii().is_empty() {
        Vec::new()
    } else {
        serde_json::from_slice(restic).context("read restic's retention plan")?
    };
    let mut plans = Vec::with_capacity(groups.len());
    for group in groups {
        let mut take = |listed: Option<Vec<Listed>>| -> Result<Vec<&'a SnapshotFile>> {
            listed
                .unwrap_or_default()
                .into_iter()
                .map(|Listed { id }| {
                    unplanned.remove(&id).with_context(|| {
                        format!("restic's plan names snapshot {id} twice, or hodd did not find it")
                    })
                })
                .collect()
        };
        let keep = take(group.keep)?;
        let remove = take(group.remove)?;
        let mut reasons: BTreeMap<String, Vec<String>> = group
            .reasons
            .unwrap_or_default()
            .into_iter()
            .map(|reason| (reason.snapshot.id, reason.matches.unwrap_or_default()))
            .collect();

        let all: Vec<&SnapshotFile> = keep.iter().chain(&remove).copied().collect();
        let mut spared: BTreeMap<String, String> = BTreeMap::new();
        for &period in periods {
            // By key, not by position: with changing UTC offsets a period can come back.
            let selected: BTreeSet<_> = keep
                .iter()
                .filter(|s| {
                    reasons
                        .get(&id_of(s))
                        .is_some_and(|matches| matches.iter().any(|m| m == period.reason()))
                })
                .map(|s| period.of(s))
                .collect();
            // The newest snapshot of a group always is the newest of its period.
            if selected.is_empty() {
                bail!(
                    "restic gave no snapshot the reason {:?}; is this restic version supported?",
                    period.reason()
                );
            }
            for key in selected {
                let mut within = all.clone();
                within.retain(|s| period.of(s) == key);
                spare(&within, period.reason(), &mut spared);
            }
        }
        spare(&all, "snapshot", &mut spared);

        let mut decisions: Vec<Decision<'a>> = Vec::with_capacity(all.len());
        for snapshot in keep {
            let id = id_of(snapshot);
            let reasons = reasons
                .remove(&id)
                .filter(|matches| !matches.is_empty())
                .with_context(|| format!("restic keeps snapshot {id} without a reason"))?;
            decisions.push(Decision { snapshot, reasons });
        }
        for snapshot in remove {
            let reasons = spared.remove(&id_of(snapshot)).into_iter().collect();
            decisions.push(Decision { snapshot, reasons });
        }
        decisions.sort_by_key(|d| (d.snapshot.time.timestamp(), d.snapshot.id));
        plans.push(GroupPlan { decisions });
    }
    if let Some(id) = unplanned.keys().next() {
        bail!("restic's plan does not name snapshot {id}");
    }
    Ok(plans)
}

/// Spares the newest complete snapshot of `candidates`, and the newest of unknown
/// completeness if that is newer.
fn spare(candidates: &[&SnapshotFile], what: &str, spared: &mut BTreeMap<String, String>) {
    let newest = |evidence| {
        candidates
            .iter()
            .copied()
            .filter(|s| Evidence::of(s) == evidence)
            .max_by_key(|s| (s.time.timestamp(), s.id))
    };
    let complete = newest(Evidence::Complete);
    let unknown = newest(Evidence::Unknown)
        .filter(|u| complete.is_none_or(|c| u.time.timestamp() > c.time.timestamp()));
    for (snapshot, label) in [
        (complete, "last complete"),
        (unknown, "last of unknown completeness,"),
    ] {
        if let Some(snapshot) = snapshot {
            spared
                .entry(id_of(snapshot))
                .or_insert_with(|| format!("{label} {what}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::protocol::tags::run_tag;

    const COMPLETE: Evidence = Evidence::Complete;
    const PARTIAL: Evidence = Evidence::Partial;
    const UNKNOWN: Evidence = Evidence::Unknown;

    fn snapshot(digit: char, time: &str, evidence: Evidence) -> Result<SnapshotFile> {
        let mut s = hodd_repo::SnapshotOptions::default()
            .add_tags(HODD_TAG)?
            .add_tags(&run_tag("run"))?
            .to_snapshot()?;
        s.id = digit.to_string().repeat(64).parse()?;
        s.time = time.parse()?;
        match evidence {
            Evidence::Complete => {}
            Evidence::Partial => s.summary.as_mut().context("summary")?.error_count = 1,
            Evidence::Unknown => s.original = Some("f".repeat(64).parse()?),
        }
        Ok(s)
    }

    fn listing(snapshots: Vec<SnapshotFile>) -> SnapshotListing {
        SnapshotListing {
            snapshots,
            ..SnapshotListing::default()
        }
    }

    fn listed(digit: char) -> Value {
        json!({ "id": digit.to_string().repeat(64) })
    }

    /// Restic's plan for one group: the kept ones with a reason each, and the removed ones.
    fn group(keep: &[(char, &str)], remove: &str) -> Result<Vec<u8>> {
        let kept: Vec<_> = keep.iter().map(|&(digit, _)| listed(digit)).collect();
        let reasons: Vec<_> = keep
            .iter()
            .map(|&(digit, reason)| json!({ "snapshot": listed(digit), "matches": [reason] }))
            .collect();
        let remove: Vec<_> = remove.chars().map(listed).collect();
        let remove = (!remove.is_empty()).then_some(remove);
        Ok(serde_json::to_vec(
            &json!([{ "host": "h", "keep": kept, "remove": remove, "reasons": reasons }]),
        )?)
    }

    /// The first digits of the snapshots to delete, oldest first.
    fn removed(restic: &[u8], listing: &SnapshotListing, periods: &[Period]) -> Result<String> {
        Ok(plan(restic, listing, periods)?
            .iter()
            .flat_map(|group| &group.decisions)
            .filter(|d| d.reasons.is_empty())
            .filter_map(|d| d.id().chars().next())
            .collect())
    }

    #[test]
    fn evidence_comes_from_the_snapshot_itself() -> Result<()> {
        let time = "2026-01-01T00:00:00+00:00[UTC]";
        for evidence in [COMPLETE, PARTIAL, UNKNOWN] {
            assert_eq!(Evidence::of(&snapshot('a', time, evidence)?), evidence);
        }
        // A rewrite can keep a tag that says partial.
        for (tag, original, expected) in [
            (MANIFEST_FAILURE_TAG, false, PARTIAL),
            (MANIFEST_FAILURE_TAG, true, PARTIAL),
            (hodd_repo::UNREPAIRED_TREES_TAG, true, PARTIAL),
            (ARTIFACT_CHECKS_TAG, false, UNKNOWN),
        ] {
            let mut s = snapshot('a', time, if original { UNKNOWN } else { COMPLETE })?;
            s.tags = format!("{HODD_TAG},{},{tag}", run_tag("run")).parse()?;
            assert_eq!(Evidence::of(&s), expected, "{tag} {original}");
        }
        let mut manual = snapshot('a', time, COMPLETE)?;
        manual.tags = HODD_TAG.parse()?;
        assert_eq!(Evidence::of(&manual), UNKNOWN);
        Ok(())
    }

    #[test]
    fn last_complete_snapshot_survives_later_partial_ones() -> Result<()> {
        let all = listing(vec![
            snapshot('1', "2025-01-01T00:00:00+00:00[UTC]", COMPLETE)?,
            snapshot('2', "2025-02-01T00:00:00+00:00[UTC]", COMPLETE)?,
            snapshot('3', "2025-03-01T00:00:00+00:00[UTC]", UNKNOWN)?,
            snapshot('4', "2025-04-01T00:00:00+00:00[UTC]", UNKNOWN)?,
            snapshot('5', "2025-05-01T00:00:00+00:00[UTC]", PARTIAL)?,
            snapshot('6', "2025-06-01T00:00:00+00:00[UTC]", PARTIAL)?,
        ]);
        let restic = group(&[('6', "last snapshot")], "54321")?;
        assert_eq!(removed(&restic, &all, &[])?, "135");
        Ok(())
    }

    #[test]
    fn a_period_that_ends_partial_keeps_its_last_complete_snapshot() -> Result<()> {
        let all = listing(vec![
            snapshot('1', "2024-12-30T01:00:00+00:00[UTC]", COMPLETE)?,
            snapshot('2', "2025-01-01T01:00:00+00:00[UTC]", COMPLETE)?,
            snapshot('3', "2025-01-01T02:00:00+00:00[UTC]", COMPLETE)?,
            snapshot('4', "2025-01-01T03:00:00+00:00[UTC]", PARTIAL)?,
            snapshot('5', "2025-02-01T01:00:00+00:00[UTC]", PARTIAL)?,
            snapshot('6', "2025-02-01T02:00:00+00:00[UTC]", COMPLETE)?,
        ]);
        for period in [Period::Day, Period::Week, Period::Month] {
            let reason = period.reason();
            let restic = group(&[('6', reason), ('4', reason)], "5321")?;
            assert_eq!(removed(&restic, &all, &[period])?, "125", "{period:?}");
        }
        let all = listing(vec![
            snapshot('1', "2024-02-01T00:00:00+00:00[UTC]", COMPLETE)?,
            snapshot('2', "2024-03-01T00:00:00+00:00[UTC]", COMPLETE)?,
            snapshot('3', "2024-04-01T00:00:00+00:00[UTC]", PARTIAL)?,
            snapshot('4', "2025-01-01T00:00:00+00:00[UTC]", COMPLETE)?,
        ]);
        let reason = Period::Year.reason();
        let restic = group(&[('4', reason), ('3', reason)], "21")?;
        assert_eq!(removed(&restic, &all, &[Period::Year])?, "1");
        Ok(())
    }

    /// As on a host whose backups all have artifact checks.
    #[test]
    fn without_a_complete_snapshot_the_last_unknown_ones_are_spared() -> Result<()> {
        let all = listing(vec![
            snapshot('1', "2025-01-01T01:00:00+00:00[UTC]", UNKNOWN)?,
            snapshot('2', "2025-01-01T02:00:00+00:00[UTC]", UNKNOWN)?,
            snapshot('3', "2025-01-01T03:00:00+00:00[UTC]", PARTIAL)?,
            snapshot('4', "2025-01-02T01:00:00+00:00[UTC]", UNKNOWN)?,
            snapshot('5', "2025-01-02T02:00:00+00:00[UTC]", PARTIAL)?,
        ]);
        let reason = Period::Day.reason();
        let restic = group(&[('5', reason), ('3', reason)], "421")?;
        assert_eq!(removed(&restic, &all, &[Period::Day])?, "1");
        let restic = group(&[('5', "last snapshot")], "4321")?;
        assert_eq!(removed(&restic, &all, &[])?, "123");
        Ok(())
    }

    #[test]
    fn a_week_spans_the_turn_of_the_year() -> Result<()> {
        let all = listing(vec![
            snapshot('1', "2024-12-30T01:00:00+00:00[UTC]", COMPLETE)?,
            snapshot('2', "2025-01-01T03:00:00+00:00[UTC]", PARTIAL)?,
            snapshot('3', "2025-02-01T02:00:00+00:00[UTC]", COMPLETE)?,
        ]);
        let reason = Period::Week.reason();
        let restic = group(&[('3', reason), ('2', reason)], "1")?;
        assert_eq!(removed(&restic, &all, &[Period::Week])?, "");
        Ok(())
    }

    /// In order of time these are in day A, day B and day A again, by their own offsets.
    #[test]
    fn a_day_that_comes_back_with_another_offset_is_searched_whole() -> Result<()> {
        let all = listing(vec![
            snapshot('1', "2025-01-02T00:00:00+01:00[+01:00]", COMPLETE)?,
            snapshot('2', "2025-01-01T23:15:00+00:00[UTC]", PARTIAL)?,
            snapshot('3', "2025-01-02T00:30:00+01:00[+01:00]", PARTIAL)?,
            snapshot('4', "2025-03-01T00:00:00+00:00[UTC]", COMPLETE)?,
        ]);
        let reason = Period::Day.reason();
        let restic = group(&[('4', reason), ('3', reason)], "21")?;
        assert_eq!(removed(&restic, &all, &[Period::Day])?, "2");
        Ok(())
    }

    #[test]
    fn a_plan_that_does_not_fit_the_listing_is_refused() -> Result<()> {
        let time = "2025-01-01T01:00:00+00:00[UTC]";
        let two = || -> Result<_> {
            Ok(vec![
                snapshot('1', time, COMPLETE)?,
                snapshot('2', time, COMPLETE)?,
            ])
        };
        let refused = |restic: &[u8], all: &SnapshotListing, periods: &[Period]| {
            plan(restic, all, periods)
                .err()
                .map(|e| format!("{e:#}"))
                .unwrap_or_default()
        };
        let good = group(&[('2', "daily snapshot")], "1")?;
        let all = listing(two()?);
        assert_eq!(refused(&good, &all, &[Period::Day]), "");
        assert!(refused(&good, &all, &[Period::Week]).contains("weekly snapshot"));
        for (restic, reason) in [
            (group(&[('2', "daily snapshot")], "")?, "does not name"),
            (group(&[('2', "daily snapshot")], "13")?, "did not find"),
            (group(&[('2', "daily snapshot")], "12")?, "twice"),
            (Vec::new(), "does not name"),
            (b"no JSON".to_vec(), "retention plan"),
        ] {
            let err = refused(&restic, &all, &[Period::Day]);
            assert!(err.contains(reason), "{reason}: {err}");
        }

        let mut foreign = two()?;
        for s in &mut foreign {
            s.tags = "manual".parse()?;
        }
        assert_eq!(refused(b"", &listing(foreign), &[Period::Day]), "");

        let unreadable = SnapshotListing {
            snapshots: two()?,
            omitted_unreadable: 1,
            ..SnapshotListing::default()
        };
        assert!(refused(&good, &unreadable, &[]).contains("could not be read"));
        Ok(())
    }
}
