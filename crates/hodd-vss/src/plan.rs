//! Volume planning over a [`Topology`]. Each source root supplies a scope on its
//! volume. Expansion visits mount folders strictly below that scope using exact
//! components. A supported, crossable child adds its entire volume as a scope, so
//! nested mounts are found by walking the child's own topology.

use std::collections::HashMap;

use crate::path::ParsedPath;
#[cfg(any(windows, test))]
use crate::types::DriveWarning;

/// A parsed source root and its handle-derived location on the live volume.
#[derive(Debug, Clone)]
pub(crate) struct SourceRoot {
    pub original: ParsedPath,
    /// `\\?\Volume{g}\`, as [`Topology::canonical_volume`] gives it.
    pub volume: Vec<u16>,
    /// Volume-relative components.
    pub rel: Vec<Vec<u16>>,
    /// File ID from the same handle that supplied the volume-relative path.
    #[cfg(windows)]
    pub file_id: [u8; 16],
}

/// The drive roots that two discoveries, one before and one after that of the source roots,
/// found to be the same directory, and a warning for each drive where they did not. A letter
/// moved in between would put another volume's directories above a root.
/// Test the two observations with a scripted topology. Reassigning a real
/// drive on a timer cannot target that interval, or supply a second GUID for
/// a volume on demand. Verification against the shadow still follows.
#[cfg(any(windows, test))]
pub(crate) fn stable_drives<E: std::fmt::Display>(
    before: Vec<(ParsedPath, Result<SourceRoot, E>)>,
    mut again: impl FnMut(&ParsedPath) -> Result<SourceRoot, E>,
) -> (Vec<SourceRoot>, Vec<DriveWarning>) {
    let mut drives = Vec::new();
    let mut warnings = Vec::new();
    for (path, found) in before {
        let why = match (found, again(&path)) {
            (Ok(a), Ok(b)) if a.same_place(&b) => {
                drives.push(b);
                continue;
            }
            (Ok(_), Ok(_)) => "it changed while the backup roots were looked up".to_owned(),
            (Err(e), _) | (_, Err(e)) => e.to_string(),
        };
        warnings.push(drive_warning(&path, why));
    }
    (drives, warnings)
}

#[cfg(any(windows, test))]
pub(crate) fn drive_warning(path: &ParsedPath, why: String) -> DriveWarning {
    DriveWarning {
        drive: String::from_utf16_lossy(&path.drive_root()),
        why,
    }
}

#[cfg(any(windows, test))]
impl SourceRoot {
    fn same_place(&self, other: &Self) -> bool {
        #[cfg(windows)]
        if self.file_id != other.file_id {
            return false;
        }
        crate::path::wide_eq_ascii_ci(&self.volume, &other.volume) && self.rel == other.rel
    }
}

/// The mount folders of one volume, as enumerated.
pub(crate) struct MountFolders<E> {
    pub located: Vec<MountFolder<E>>,
    pub unlocated: Vec<Unlocated<E>>,
}

/// A mount folder with its on-disk name. Name and target come from one handle, so a change
/// above the folder cannot pair it with the target of another. Two folders of one volume may
/// therefore overlap or repeat when the topology changes under enumeration: each names a
/// volume of its own, and none may be dropped for its path.
pub(crate) struct MountFolder<E> {
    /// Normalized volume-relative components.
    pub path: Vec<Vec<u16>>,
    /// The volume name (`\\?\Volume{g}\`) the mount stores, not made canonical. A failure
    /// to read it matters only if the folder is in a scope.
    pub target: Result<Vec<u16>, E>,
}

/// An enumerated mount folder whose on-disk name could not be read. Its enumerated
/// spelling is no evidence of where it is: it may differ from the on-disk names in case or
/// be an 8.3 alias.
pub(crate) struct Unlocated<E> {
    /// Number of components of the folder, the same in every spelling.
    pub depth: usize,
    /// Normalized components of the deepest directory above it that could be located,
    /// each step an ordinary directory. Empty for the volume root.
    pub ancestor: Vec<Vec<u16>>,
    pub error: E,
}

impl<E> Unlocated<E> {
    /// Whether the folder could lie strictly below `rel`. `false` only when it provably does
    /// not, given that its ancestors did not move during planning.
    fn may_be_below(&self, rel: &[Vec<u16>]) -> bool {
        self.depth > rel.len() && self.ancestor.iter().zip(rel).all(|(a, r)| a == r)
    }
}

/// Decides where the folder enumerated as `components` is. `opened` is what the handle opened
/// by that whole path said. The open follows links above the folder, so if a directory there was
/// replaced by a junction, the handle can be on another directory. Its name then differs from
/// the enumerated path, but so does the folder's own name if it was enumerated in another
/// spelling. A folder whose name differs counts as located only if every directory above it is
/// proven ([`proven_ancestors`]) and it lies in the last of them. The directories above are not
/// opened otherwise, since one of them may refuse that where the folder itself opens.
///
/// A rename that is undone while this looks goes unseen, like one after planning: the walk
/// warns of a mount whose volume was not captured.
pub(crate) fn locate<E>(
    components: &[Vec<u16>],
    opened: Result<MountFolder<E>, E>,
    ancestors: impl FnOnce() -> Result<Vec<Vec<u16>>, E>,
    unproven: impl FnOnce() -> E,
) -> Result<Result<MountFolder<E>, Unlocated<E>>, E> {
    let folder = match opened {
        Ok(folder) if folder.path == components => return Ok(Ok(folder)),
        opened => opened,
    };
    let mut ancestor = ancestors()?;
    let error = match folder {
        Err(e) => e,
        Ok(folder) => {
            if ancestor.len() + 1 == components.len() {
                if is_child(&ancestor, &folder.path) {
                    return Ok(Ok(folder));
                }
                // Every directory above was found, but the handle was somewhere else.
                ancestor.clear();
            }
            unproven()
        }
    };
    Ok(Err(Unlocated {
        depth: components.len(),
        ancestor,
        error,
    }))
}

/// Normalized components of the deepest directory above the folder `components` that can be
/// located, going down from the volume root. `probe` gives the normalized name of the directory
/// at a prefix of `components`, or `None` where the search must stop. Each name must lie
/// directly in the one before. One that does not contradicts what was found so far, which then
/// proves nothing.
pub(crate) fn proven_ancestors<E>(
    components: &[Vec<u16>],
    mut probe: impl FnMut(&[Vec<u16>]) -> Result<Option<Vec<Vec<u16>>>, E>,
) -> Result<Vec<Vec<u16>>, E> {
    let mut proven = Vec::new();
    for n in 1..components.len() {
        match probe(&components[..n])? {
            Some(name) if is_child(&proven, &name) => proven = name,
            Some(_) => return Ok(Vec::new()),
            None => break,
        }
    }
    Ok(proven)
}

fn is_child(parent: &[Vec<u16>], name: &[Vec<u16>]) -> bool {
    name.split_last().is_some_and(|(_, above)| above == parent)
}

/// Live mount topology and VSS support probe.
pub(crate) trait Topology {
    type Error;
    /// Mount folders on `volume`. A folder that cannot be located is part of the answer:
    /// only the planner knows whether it matters.
    fn mount_folders(&mut self, volume: &[u16]) -> Result<MountFolders<Self::Error>, Self::Error>;
    /// The one of a volume's names (`\\?\Volume{g}\`) that stands for it. Windows can give a
    /// volume several, and a mount keeps the one it was made with.
    fn canonical_volume(&mut self, name: &[u16]) -> Result<Vec<u16>, Self::Error>;
    /// `IVssBackupComponents::IsVolumeSupported`.
    fn is_supported(&mut self, volume: &[u16]) -> Result<bool, Self::Error>;
}

#[derive(Debug)]
pub(crate) enum PlanError<E> {
    Topology(E),
    Unsupported { volume: Vec<u16> },
    MountCycle { volume: Vec<u16> },
}

#[derive(Debug, Clone)]
pub(crate) struct PlannedVolume {
    pub name: Vec<u16>,
    /// Other names of it that mounts store.
    pub aliases: Vec<Vec<u16>>,
    probed: bool,
    whole_expanded: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct PlannedRoot {
    pub original: ParsedPath,
    pub volume: usize,
    pub rel: Vec<Vec<u16>>,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Plan {
    pub volumes: Vec<PlannedVolume>,
    pub roots: Vec<PlannedRoot>,
}

impl Plan {
    /// The index of the planned volume `name`, by any name known for it.
    pub(crate) fn captured(&self, name: &[u16]) -> Option<usize> {
        self.volumes.iter().position(|v| {
            std::iter::once(&v.name)
                .chain(&v.aliases)
                .any(|n| crate::path::wide_eq_ascii_ci(n, name))
        })
    }

    fn volume_index(&mut self, name: &[u16]) -> usize {
        if let Some(i) = self.captured(name) {
            return i;
        }
        self.volumes.push(PlannedVolume {
            name: name.to_vec(),
            aliases: Vec::new(),
            probed: false,
            whole_expanded: false,
        });
        self.volumes.len() - 1
    }
}

struct Planner<'a, T: Topology> {
    topo: &'a mut T,
    plan: Plan,
    /// The mount folders not yet in any scope, by volume index. Each scope judges them anew:
    /// one outside a directory scope is inside a later scope of the whole volume.
    folders: HashMap<usize, MountFolders<T::Error>>,
}

impl<T: Topology> Planner<'_, T> {
    fn probe(&mut self, vol: usize) -> Result<(), PlanError<T::Error>> {
        let volume = &mut self.plan.volumes[vol];
        if !volume.probed {
            if !self
                .topo
                .is_supported(&volume.name)
                .map_err(PlanError::Topology)?
            {
                return Err(PlanError::Unsupported {
                    volume: volume.name.clone(),
                });
            }
            volume.probed = true;
        }
        Ok(())
    }

    /// The planned volume that a mount storing `target` leads to. Records `target` as a name of
    /// it, since that is what the walker will look up.
    fn mounted(&mut self, target: &[u16]) -> Result<usize, PlanError<T::Error>> {
        if let Some(i) = self.plan.captured(target) {
            return Ok(i);
        }
        let name = self
            .topo
            .canonical_volume(target)
            .map_err(PlanError::Topology)?;
        let i = self.plan.volume_index(&name);
        if self.plan.captured(target).is_none() {
            self.plan.volumes[i].aliases.push(target.to_vec());
        }
        Ok(i)
    }

    fn expand(
        &mut self,
        vol: usize,
        rel: &[Vec<u16>],
        ancestry: &mut Vec<usize>,
    ) -> Result<(), PlanError<T::Error>> {
        if self.plan.volumes[vol].whole_expanded {
            return Ok(());
        }
        if rel.is_empty() {
            self.plan.volumes[vol].whole_expanded = true;
        }
        let mut found = match self.folders.remove(&vol) {
            Some(found) => found,
            None => self
                .topo
                .mount_folders(&self.plan.volumes[vol].name)
                .map_err(PlanError::Topology)?,
        };
        if let Some(i) = found.unlocated.iter().position(|u| u.may_be_below(rel)) {
            // Planning without it could leave a mounted volume out of the backup.
            return Err(PlanError::Topology(found.unlocated.swap_remove(i).error));
        }
        let (inside, outside): (Vec<_>, Vec<_>) = found
            .located
            .into_iter()
            .partition(|f| f.path.len() > rel.len() && f.path.starts_with(rel));
        found.located = outside;
        self.folders.insert(vol, found);
        for folder in inside {
            let child = self.mounted(&folder.target.map_err(PlanError::Topology)?)?;
            // A back edge indicates an inconsistent topology. Failing the plan makes
            // the risk of omitting data visible to the caller.
            if ancestry.contains(&child) {
                return Err(PlanError::MountCycle {
                    volume: self.plan.volumes[child].name.clone(),
                });
            }
            self.probe(child)?;
            ancestry.push(child);
            self.expand(child, &[], ancestry)?;
            ancestry.pop();
        }
        Ok(())
    }
}

/// Plans the snapshot set: probes the root volumes and every crossable mounted child.
pub(crate) fn plan<T: Topology>(
    roots: &[SourceRoot],
    topo: &mut T,
) -> Result<Plan, PlanError<T::Error>> {
    let mut p = Planner {
        topo,
        plan: Plan::default(),
        folders: HashMap::new(),
    };
    for root in roots {
        let vol = p.plan.volume_index(&root.volume);
        p.plan.roots.push(PlannedRoot {
            original: root.original.clone(),
            volume: vol,
            rel: root.rel.clone(),
        });
    }
    for i in 0..p.plan.roots.len() {
        let vol = p.plan.roots[i].volume;
        let rel = p.plan.roots[i].rel.clone();
        p.probe(vol)?;
        p.expand(vol, &rel, &mut vec![vol])?;
    }
    Ok(p.plan)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::path::{parse, split_components, wide_eq_ascii_ci};

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[derive(Default)]
    pub(crate) struct FakeTopo {
        mounts: Vec<(Vec<u16>, Vec<u16>, Vec<u16>)>,
        unsupported: Vec<Vec<u16>>,
        /// (alias, canonical name).
        aliases: Vec<(Vec<u16>, Vec<u16>)>,
        /// (parent, folder) of mounts whose target cannot be read.
        unreadable: Vec<(Vec<u16>, Vec<u16>)>,
        /// (parent, depth, located ancestor).
        unlocated: Vec<(Vec<u16>, usize, Vec<u16>)>,
        pub probes: Vec<Vec<u16>>,
        /// Volumes whose mount folders were enumerated.
        enumerated: Vec<Vec<u16>>,
    }

    impl FakeTopo {
        fn unlocated(&mut self, parent: &str, depth: usize, ancestor: &str) {
            self.unlocated.push((w(parent), depth, w(ancestor)));
        }
        pub fn mount(&mut self, parent: &str, folder: &str, child: &str) {
            self.mounts.push((w(parent), w(folder), w(child)));
        }
        pub fn alias(&mut self, alias: &str, name: &str) {
            self.aliases.push((w(alias), w(name)));
        }
        pub fn unsupported(&mut self, v: &str) {
            self.unsupported.push(w(v));
        }
    }

    /// Like Windows, it finds a volume by its name in any case. Folders are given in their
    /// on-disk spelling, which the planner compares exactly.
    impl Topology for FakeTopo {
        type Error = String;
        fn mount_folders(&mut self, volume: &[u16]) -> Result<MountFolders<String>, String> {
            self.enumerated.push(volume.to_vec());
            Ok(MountFolders {
                located: self
                    .mounts
                    .iter()
                    .filter(|m| wide_eq_ascii_ci(&m.0, volume))
                    .map(|m| MountFolder {
                        path: split_components(&m.1),
                        target: Ok(m.2.clone()),
                    })
                    .chain(
                        self.unreadable
                            .iter()
                            .filter(|m| wide_eq_ascii_ci(&m.0, volume))
                            .map(|m| MountFolder {
                                path: split_components(&m.1),
                                target: Err("no target".to_string()),
                            }),
                    )
                    .collect(),
                unlocated: self
                    .unlocated
                    .iter()
                    .filter(|u| wide_eq_ascii_ci(&u.0, volume))
                    .map(|u| Unlocated {
                        depth: u.1,
                        ancestor: split_components(&u.2),
                        error: "not located".to_string(),
                    })
                    .collect(),
            })
        }
        fn canonical_volume(&mut self, name: &[u16]) -> Result<Vec<u16>, String> {
            Ok(self
                .aliases
                .iter()
                .find(|a| wide_eq_ascii_ci(&a.0, name))
                .map_or_else(|| name.to_vec(), |a| a.1.clone()))
        }
        fn is_supported(&mut self, volume: &[u16]) -> Result<bool, String> {
            self.probes.push(volume.to_vec());
            Ok(!self.unsupported.iter().any(|u| wide_eq_ascii_ci(u, volume)))
        }
    }

    pub(crate) fn source_root(original: &str, volume: &str, rel: &str) -> SourceRoot {
        SourceRoot {
            original: parse(&w(original)).expect("test root parses"),
            volume: w(volume),
            rel: split_components(&w(rel)),
            #[cfg(windows)]
            file_id: [0; 16],
        }
    }

    /// `roots`: (original, volume, rel).
    pub(crate) fn plan_for(
        topo: &mut FakeTopo,
        roots: &[(&str, &str, &str)],
    ) -> Result<Plan, PlanError<String>> {
        let roots: Vec<SourceRoot> = roots.iter().map(|(o, v, r)| source_root(o, v, r)).collect();
        plan(&roots, topo)
    }

    const V1: &str = r"\\?\Volume{1}\";
    const V2: &str = r"\\?\Volume{2}\";
    const V3: &str = r"\\?\Volume{3}\";

    /// Only a drive found twice in the same place is used. The others cost a warning each,
    /// never the backup.
    #[test]
    fn a_drive_that_moves_or_fails_during_discovery_is_dropped() {
        let drive = |letter: char| parse(&w(&format!(r"{letter}:\"))).expect("drive root");
        let at = |letter: char, volume: &str, rel: &str| -> Result<SourceRoot, String> {
            Ok(source_root(&format!(r"{letter}:\"), volume, rel))
        };
        let before = vec![
            (drive('C'), at('C', V1, "")),
            (drive('D'), at('D', V1, "")),
            (drive('E'), at('E', V1, "Sub")),
            (drive('F'), Err("gone before".to_owned())),
            (drive('G'), at('G', V1, "")),
        ];
        let (drives, warnings) = stable_drives(before, |path| {
            match u8::try_from(path.drive()).map(char::from) {
                Ok('C') => at('C', V1, ""),
                Ok('D') => at('D', V2, ""),
                Ok('E') => at('E', V1, "Other"),
                Ok('F') => at('F', V1, ""),
                _ => Err("gone after".to_owned()),
            }
        });
        let kept: Vec<_> = drives.iter().map(|d| d.original.drive()).collect();
        assert_eq!(kept, [u16::from(b'C')]);
        assert_eq!(warnings.len(), 4, "{warnings:?}");
        for (warning, (drive, why)) in warnings.iter().zip([
            (r"D:\", "it changed"),
            (r"E:\", "it changed"),
            (r"F:\", "gone before"),
            (r"G:\", "gone after"),
        ]) {
            assert!(
                warning.drive == drive && warning.why.contains(why),
                "{warning}"
            );
        }
    }

    #[test]
    fn dedup_and_scope_filter() {
        let mut t = FakeTopo::default();
        t.mount(V1, r"Other\m\", V2);
        t.mount(V1, r"Data\m\", V3);
        let p = plan_for(
            &mut t,
            &[(r"C:\Data", V1, "Data"), (r"C:\Data\x", V1, r"Data\x")],
        )
        .expect("planning succeeds");
        // V2 is outside every scope: never probed, never snapshotted.
        assert_eq!(t.probes, vec![w(V1), w(V3)]);
        assert_eq!(p.volumes.len(), 2);
    }

    #[test]
    fn unlocated_folder_fails_only_a_scope_it_may_be_in() {
        let data = (r"C:\Data\In", V1, r"Data\In");
        // (depth, located ancestor, whether it may lie below `Data\In`)
        for (depth, ancestor, may) in [
            (3, "Other", false),
            (4, r"Data\Out", false),
            // Exact names: a case-sensitive sibling is another directory.
            (4, r"Data\in", false),
            // Too shallow to be below the scope, wherever it is.
            (2, "", false),
            (3, "", true),
            (3, "Data", true),
            (3, r"Data\In", true),
            (4, r"Data\In\sub", true),
        ] {
            let mut t = FakeTopo::default();
            t.mount(V1, r"Data\In\m\", V2);
            t.unlocated(V1, depth, ancestor);
            match plan_for(&mut t, &[data]) {
                Ok(p) => {
                    assert!(!may, "{depth} {ancestor}");
                    assert_eq!(p.volumes.len(), 2);
                }
                Err(e) => {
                    assert!(may, "{depth} {ancestor}");
                    assert!(matches!(e, PlanError::Topology(e) if e == "not located"));
                }
            }
        }
        // A later scope of the whole volume does contain it.
        let mut t = FakeTopo::default();
        t.unlocated(V1, 3, "Other");
        let e = plan_for(&mut t, &[data, (r"C:\", V1, "")]).expect_err("planning fails");
        assert!(matches!(e, PlanError::Topology(_)));
    }

    #[test]
    fn two_hop_through_child_scope() {
        let mut t = FakeTopo::default();
        t.mount(V1, r"Data\m\", V2);
        t.mount(V2, r"n\", V3);
        let p = plan_for(&mut t, &[(r"C:\Data", V1, "Data")]).expect("planning succeeds");
        assert_eq!(p.volumes.len(), 3);
        assert_eq!(t.probes, vec![w(V1), w(V2), w(V3)]);
    }

    #[test]
    fn unsupported_child_fails_planning() {
        let mut t = FakeTopo::default();
        t.mount(V1, r"m\", V2);
        t.mount(V2, r"n\", V3);
        t.unsupported(V2);
        let e = plan_for(&mut t, &[(r"C:\", V1, "")]).expect_err("planning fails");
        assert!(matches!(e, PlanError::Unsupported { volume } if volume == w(V2)));
    }

    #[test]
    fn cycle_is_an_error() {
        let mut t = FakeTopo::default();
        t.mount(V1, r"m\", V2);
        t.mount(V2, r"back\", V1);
        let e = plan_for(&mut t, &[(r"C:\", V1, "")]).expect_err("planning fails");
        assert!(matches!(e, PlanError::MountCycle { volume } if volume == w(V1)));
    }

    /// Seen while the topology changes. Each entry names a volume read from its own folder.
    #[test]
    fn overlapping_and_repeated_folders_each_count() {
        for second in [r"M\", r"M\J\"] {
            let mut t = FakeTopo::default();
            t.mount(V1, r"M\", V2);
            t.mount(V1, second, V3);
            let p = plan_for(&mut t, &[(r"C:\", V1, "")]).expect("planning succeeds");
            assert_eq!(p.volumes.len(), 3, "{second}");
        }
    }

    #[test]
    fn a_volume_mounted_under_several_names_is_planned_once() {
        let mut t = FakeTopo::default();
        t.mount(V1, r"Data\a\", V3);
        t.mount(V1, r"Data\b\", V2);
        t.mount(V1, r"Data\c\", V3);
        t.alias(V3, V2);
        let p = plan_for(&mut t, &[(r"C:\Data", V1, "Data")]).expect("planning succeeds");
        assert_eq!(p.volumes.len(), 2);
        assert_eq!(p.volumes[1].name, w(V2));
        assert_eq!(p.volumes[1].aliases, [w(V3)]);
        assert_eq!(p.captured(&w(V3)), Some(1));

        // A cycle is one under any name.
        let mut t = FakeTopo::default();
        t.mount(V1, r"m\", V2);
        t.mount(V2, r"back\", V3);
        t.alias(V3, V1);
        let e = plan_for(&mut t, &[(r"C:\", V1, "")]).expect_err("planning fails");
        assert!(matches!(e, PlanError::MountCycle { volume } if volume == w(V1)));
    }

    /// A mount or a root can spell a volume name in another case than the volume's own mounts
    /// are listed under.
    #[test]
    fn volume_names_match_in_any_case() {
        let (v1, v2, v3) = (
            &V1.to_ascii_uppercase(),
            &V2.to_ascii_uppercase(),
            &V3.to_ascii_uppercase(),
        );
        let v4 = &V3.replace('3', "4");
        let whole = |t: &mut FakeTopo| plan_for(t, &[(r"C:\", v1, "")]);

        // Directly, and by another name of the volume.
        for target in [v2, v3] {
            let mut t = FakeTopo::default();
            t.mount(V1, r"a\", target);
            t.mount(V1, r"b\", V2);
            t.mount(V2, r"n\", v4);
            t.alias(V3, V2);
            let p = whole(&mut t).expect("planning succeeds");
            assert_eq!(p.volumes.len(), 3, "{target}");
            assert!(p.captured(&w(v4)).is_some(), "{target}");

            t.unsupported(V2);
            let e = whole(&mut t).expect_err("planning fails");
            assert!(matches!(e, PlanError::Unsupported { .. }), "{target}");
        }

        let mut t = FakeTopo::default();
        t.mount(V1, r"m\", V2);
        t.mount(V2, r"back\", v3);
        t.alias(V3, V1);
        let e = whole(&mut t).expect_err("planning fails");
        assert!(matches!(e, PlanError::MountCycle { .. }));

        let mut t = FakeTopo::default();
        t.unreadable.push((w(V1), w(r"m\")));
        assert!(whole(&mut t).is_err());
        let mut t = FakeTopo::default();
        t.unlocated(V1, 1, "");
        assert!(whole(&mut t).is_err());
    }

    /// Both sides are on-disk names, and a directory can be case-sensitive.
    #[test]
    fn folders_match_a_scope_in_their_exact_case() {
        let mut t = FakeTopo::default();
        t.mount(V1, r"Data\m\", V2);
        t.mount(V1, r"DATA\m\", V3);
        let p = plan_for(&mut t, &[(r"C:\Data", V1, "Data")]).expect("planning succeeds");
        assert!(p.captured(&w(V2)).is_some());
        assert!(p.captured(&w(V3)).is_none());
    }

    #[test]
    fn an_unreadable_target_fails_only_a_scope_it_is_in() {
        let mut t = FakeTopo::default();
        t.unreadable.push((w(V1), w(r"Other\m\")));
        assert!(plan_for(&mut t, &[(r"C:\Data", V1, "Data")]).is_ok());
        let roots = [(r"C:\Data", V1, "Data"), (r"C:\", V1, "")];
        let e = plan_for(&mut t, &roots).expect_err("planning fails");
        assert!(matches!(e, PlanError::Topology(e) if e == "no target"));
        // One enumeration for each plan: the second scope judged what the first one left.
        assert_eq!(t.enumerated, [w(V1), w(V1)]);
    }

    /// `V1` is first a directory scope, then whole through a mount on `V2`. Its folders outside
    /// the directory scope count then.
    #[test]
    fn a_mount_widens_the_scope_of_a_root_volume() {
        let v4 = &V3.replace('3', "4");
        for (target, cycle) in [(v4.as_str(), false), (V2, true)] {
            let mut t = FakeTopo::default();
            t.mount(V1, r"Data\m\", V3);
            t.mount(V1, r"Other\m\", target);
            t.mount(V2, r"n\", V1);
            let roots = [(r"C:\Data", V1, "Data"), (r"D:\", V2, "")];
            match plan_for(&mut t, &roots) {
                Ok(p) => assert!(!cycle && p.captured(&w(v4)).is_some()),
                Err(e) => assert!(
                    cycle && matches!(&e, PlanError::MountCycle { volume } if *volume == w(V2)),
                    "{e:?}"
                ),
            }
            assert_eq!(t.enumerated.iter().filter(|v| **v == w(V1)).count(), 1);
        }
    }

    /// `(enumerated, opened, ancestors)`; the located folder, or the ancestor kept.
    #[test]
    fn a_folder_is_located_by_its_own_name_or_its_proven_parent() {
        let find = |enumerated: &str, opened: Option<&str>, ancestors: Option<&str>| {
            let opened = opened.ok_or("no open").map(|name| MountFolder {
                path: split_components(&w(name)),
                target: Ok(w(V2)),
            });
            let found = locate(
                &split_components(&w(enumerated)),
                opened,
                || ancestors.map(|a| split_components(&w(a))).ok_or("timeout"),
                || "unproven",
            )?;
            Ok::<_, &str>(match found {
                Ok(folder) => Ok(folder.path),
                Err(u) => Err((u.ancestor, u.error)),
            })
        };
        let name = |s: &str| split_components(&w(s));
        // The enumerated name needs no look at the directories above.
        assert_eq!(find(r"A\m", Some(r"A\m"), None), Ok(Ok(name(r"A\m"))));
        // Another spelling, below a proven parent.
        let short = find(r"LONGNA~1\M", Some(r"LongName\m"), Some("LongName"));
        assert_eq!(short, Ok(Ok(name(r"LongName\m"))));
        assert_eq!(find("M", Some("m"), Some("")), Ok(Ok(name("m"))));
        // `A` is a junction to `X`, still there or gone again when looked at.
        let moved = Ok(Err((Vec::new(), "unproven")));
        assert_eq!(find(r"A\m", Some(r"X\m"), Some("")), moved);
        assert_eq!(find(r"A\m", Some(r"X\m"), Some("A")), moved);
        // `P\A` is one: `P` still holds.
        let below = Ok(Err((name("P"), "unproven")));
        assert_eq!(find(r"P\A\m", Some(r"X\m"), Some("P")), below);
        let closed = Ok(Err((name("A"), "no open")));
        assert_eq!(find(r"A\m", None, Some("A")), closed);
        assert_eq!(find(r"A\m", None, None), Err("timeout"));
    }

    #[test]
    fn ancestors_are_proven_step_by_step() {
        let folder = split_components(&w(r"a\b\c\m"));
        let prove = |names: [Option<&str>; 3]| {
            proven_ancestors(&folder, |prefix| {
                Ok::<_, String>(names[prefix.len() - 1].map(|n| split_components(&w(n))))
            })
        };
        let name = |s: &str| Ok(split_components(&w(s)));
        assert_eq!(
            prove([Some("A"), Some(r"A\b"), Some(r"A\b\C")]),
            name(r"A\b\C")
        );
        assert_eq!(prove([Some("A"), None, Some(r"A\b\C")]), name("A"));
        // `b` was found in another directory, so `A` is no evidence either.
        assert_eq!(prove([Some("A"), Some(r"X\b"), None]), name(""));
    }

    #[test]
    fn diamond_is_not_a_cycle() {
        let mut t = FakeTopo::default();
        t.mount(V1, r"a\", V2);
        t.mount(V1, r"b\", V3);
        t.mount(V3, r"c\", V2);
        let p = plan_for(&mut t, &[(r"C:\", V1, "")]).expect("planning succeeds");
        assert_eq!(p.volumes.len(), 3);
    }
}
