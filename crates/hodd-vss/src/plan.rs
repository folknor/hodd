//! Volume planning over a [`Topology`]. Each source root supplies a scope on its
//! volume. Expansion visits mount folders strictly below that scope using exact
//! components. A supported, crossable child adds its entire volume as a scope, so
//! nested mounts are found by walking the child's own topology.

use crate::path::{BACKSLASH, ParsedPath};

/// A parsed source root and its handle-derived location on the live volume.
#[derive(Debug, Clone)]
pub(crate) struct SourceRoot {
    pub original: ParsedPath,
    /// `\\?\Volume{g}\`.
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
#[cfg(any(windows, test))]
pub(crate) fn stable_drives<E: std::fmt::Display>(
    before: Vec<(ParsedPath, Result<SourceRoot, E>)>,
    mut again: impl FnMut(&ParsedPath) -> Result<SourceRoot, E>,
) -> (Vec<SourceRoot>, Vec<String>) {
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
        warnings.push(drive_warning(&path, &why));
    }
    (drives, warnings)
}

/// The status warning for a drive whose directories above the roots will not be read.
#[cfg(any(windows, test))]
pub(crate) fn drive_warning(path: &ParsedPath, why: &str) -> String {
    format!(
        "directories above the backup roots on {} are recorded without their metadata: {why}",
        String::from_utf16_lossy(&path.drive_root())
    )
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
    /// Normalized volume-relative components.
    pub located: Vec<Vec<Vec<u16>>>,
    pub unlocated: Vec<Unlocated<E>>,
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

/// Live mount topology and VSS support probe.
pub(crate) trait Topology {
    type Error;
    /// Mount folders on `volume`. A folder that cannot be located is part of the answer:
    /// only the planner knows whether it matters.
    fn mount_folders(&mut self, volume: &[u16]) -> Result<MountFolders<Self::Error>, Self::Error>;
    /// Volume name (`\\?\Volume{g}\`) mounted at `volume` + `folder`.
    fn mount_target(&mut self, volume: &[u16], folder: &[u16]) -> Result<Vec<u16>, Self::Error>;
    /// `IVssBackupComponents::IsVolumeSupported`.
    fn is_supported(&mut self, volume: &[u16]) -> Result<bool, Self::Error>;
}

#[derive(Debug)]
pub(crate) enum PlanError<E> {
    Topology(E),
    Unsupported {
        volume: Vec<u16>,
    },
    MountCycle {
        volume: Vec<u16>,
    },
    /// Two normalized mount folders on one volume where one is an ancestor of the other.
    OverlappingMounts {
        volume: Vec<u16>,
        outer: Vec<Vec<u16>>,
        inner: Vec<Vec<u16>>,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct PlannedVolume {
    pub name: Vec<u16>,
    probed: bool,
    folders: Option<Vec<Vec<Vec<u16>>>>,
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
    /// The index of the planned volume `name`, if it is part of the plan.
    pub(crate) fn captured(&self, name: &[u16]) -> Option<usize> {
        self.volumes
            .iter()
            .position(|v| crate::path::wide_eq_ascii_ci(&v.name, name))
    }

    fn volume_index(&mut self, name: &[u16]) -> usize {
        if let Some(i) = self.captured(name) {
            return i;
        }
        self.volumes.push(PlannedVolume {
            name: name.to_vec(),
            probed: false,
            folders: None,
            whole_expanded: false,
        });
        self.volumes.len() - 1
    }
}

struct Planner<'a, T: Topology> {
    topo: &'a mut T,
    plan: Plan,
    /// Folders that could not be located, by volume index. Each scope judges them anew: one
    /// outside a directory scope is inside a later scope of the whole volume.
    unlocated: Vec<(usize, Unlocated<T::Error>)>,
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

    fn folders(&mut self, vol: usize) -> Result<Vec<Vec<Vec<u16>>>, PlanError<T::Error>> {
        if let Some(f) = &self.plan.volumes[vol].folders {
            return Ok(f.clone());
        }
        let name = self.plan.volumes[vol].name.clone();
        let found = self
            .topo
            .mount_folders(&name)
            .map_err(PlanError::Topology)?;
        self.unlocated
            .extend(found.unlocated.into_iter().map(|u| (vol, u)));
        let mut f = found.located;
        // The folders of one volume must be prefix-free. A stable NTFS topology cannot break
        // this: a mount reparse point needs an empty directory, and a folder below a mount
        // belongs to the child volume (normalization would fail). The likely cause is a
        // topology changing under enumeration. `mount_target` follows the folders above the
        // one it asks about, so the inner query could then answer for a mount on another
        // volume, and the volume mounted here would be left out of the snapshot set.
        // Components compare exactly, so case-sensitive siblings stay distinct. A repeated
        // folder is the same directory enumerated twice and is coalesced.
        // Sorted by components, a folder's descendants directly follow it.
        f.sort();
        f.dedup();
        if let Some(pair) = f.windows(2).find(|p| p[1].starts_with(&p[0])) {
            return Err(PlanError::OverlappingMounts {
                volume: name,
                outer: pair[0].clone(),
                inner: pair[1].clone(),
            });
        }
        self.plan.volumes[vol].folders = Some(f.clone());
        Ok(f)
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
        let folders = self.folders(vol)?;
        if let Some(i) = self
            .unlocated
            .iter()
            .position(|(v, u)| *v == vol && u.may_be_below(rel))
        {
            // Planning without it could leave a mounted volume out of the backup.
            let (_, folder) = self.unlocated.swap_remove(i);
            return Err(PlanError::Topology(folder.error));
        }
        for folder in folders {
            if folder.len() <= rel.len() || !folder.starts_with(rel) {
                continue;
            }
            let parent_name = self.plan.volumes[vol].name.clone();
            let mut folder_text = Vec::new();
            for c in &folder {
                folder_text.extend_from_slice(c);
                folder_text.push(BACKSLASH);
            }
            let child_name = self
                .topo
                .mount_target(&parent_name, &folder_text)
                .map_err(PlanError::Topology)?;
            let child = self.plan.volume_index(&child_name);
            // A back edge indicates an inconsistent topology. Failing the plan makes
            // the risk of omitting data visible to the caller.
            if ancestry.contains(&child) {
                return Err(PlanError::MountCycle { volume: child_name });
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
        unlocated: Vec::new(),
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
    use crate::path::{parse, split_components};

    fn w(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[derive(Default)]
    pub(crate) struct FakeTopo {
        mounts: Vec<(Vec<u16>, Vec<u16>, Vec<u16>)>,
        unsupported: Vec<Vec<u16>>,
        /// (parent, depth, located ancestor).
        unlocated: Vec<(Vec<u16>, usize, Vec<u16>)>,
        pub probes: Vec<Vec<u16>>,
    }

    impl FakeTopo {
        fn unlocated(&mut self, parent: &str, depth: usize, ancestor: &str) {
            self.unlocated.push((w(parent), depth, w(ancestor)));
        }
        pub fn mount(&mut self, parent: &str, folder: &str, child: &str) {
            self.mounts.push((w(parent), w(folder), w(child)));
        }
        pub fn unsupported(&mut self, v: &str) {
            self.unsupported.push(w(v));
        }
    }

    impl Topology for FakeTopo {
        type Error = String;
        fn mount_folders(&mut self, volume: &[u16]) -> Result<MountFolders<String>, String> {
            Ok(MountFolders {
                located: self
                    .mounts
                    .iter()
                    .filter(|m| m.0 == volume)
                    .map(|m| split_components(&m.1))
                    .collect(),
                unlocated: self
                    .unlocated
                    .iter()
                    .filter(|u| u.0 == volume)
                    .map(|u| Unlocated {
                        depth: u.1,
                        ancestor: split_components(&u.2),
                        error: "not located".to_string(),
                    })
                    .collect(),
            })
        }
        fn mount_target(&mut self, volume: &[u16], folder: &[u16]) -> Result<Vec<u16>, String> {
            self.mounts
                .iter()
                .find(|m| m.0 == volume && m.1 == folder)
                .map(|m| m.2.clone())
                .ok_or_else(|| "no such mount".to_string())
        }
        fn is_supported(&mut self, volume: &[u16]) -> Result<bool, String> {
            self.probes.push(volume.to_vec());
            Ok(!self.unsupported.iter().any(|u| u == volume))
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
                warning.contains(drive) && warning.contains(why),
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

    #[test]
    fn overlapping_folders_fail_and_duplicates_coalesce() {
        let mut t = FakeTopo::default();
        t.mount(V1, r"M\", V2);
        t.mount(V1, r"M\J\", V3);
        let e = plan_for(&mut t, &[(r"C:\", V1, "")]).expect_err("planning fails");
        assert!(matches!(
            e,
            PlanError::OverlappingMounts { volume, outer, inner }
                if volume == w(V1) && outer == vec![w("M")] && inner == vec![w("M"), w("J")]
        ));
        // A sibling sharing a string prefix, or differing only in case, is not an overlap;
        // the same folder enumerated twice is one folder.
        let mut t2 = FakeTopo::default();
        t2.mount(V1, r"M\", V2);
        t2.mount(V1, r"M\", V2);
        t2.mount(V1, r"MJ\", V3);
        t2.mount(V1, r"m\", V3);
        let p = plan_for(&mut t2, &[(r"C:\", V1, "")]).expect("planning succeeds");
        assert_eq!(p.volumes[0].folders.as_ref().map(Vec::len), Some(3));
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
