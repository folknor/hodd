//! Volume planning over a [`Topology`]. Each source root supplies a scope on its
//! volume. Expansion visits mount folders strictly below that scope using exact
//! components. A supported, crossable child adds its entire volume as a scope, so
//! nested mounts are found by walking the child's own topology.

use crate::path::{BACKSLASH, BlockReason, EdgeState, ParsedPath};
use crate::{MountPolicy, UnsupportedVolume};

/// A parsed source root and its handle-derived location on the live volume.
#[derive(Debug, Clone)]
pub(crate) struct SourceRoot {
    pub original: ParsedPath,
    /// `\\?\Volume{g}\`.
    pub volume: Vec<u16>,
    /// Volume-relative components.
    pub rel: Vec<Vec<u16>>,
}

/// Live mount topology and VSS support probe.
pub(crate) trait Topology {
    type Error;
    /// Mount folders on `volume`, as normalized volume-relative components.
    fn mount_folders(&mut self, volume: &[u16]) -> Result<Vec<Vec<Vec<u16>>>, Self::Error>;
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
pub(crate) struct PlannedEdge {
    pub folder: Vec<Vec<u16>>,
    pub child: usize,
    pub state: EdgeState,
}

#[derive(Debug, Clone)]
pub(crate) struct PlannedVolume {
    pub name: Vec<u16>,
    /// Probed and supported, and reachable: goes into the snapshot set.
    pub snapshot: bool,
    /// Set when the volume was skipped.
    pub skip_reason: Option<BlockReason>,
    pub edges: Vec<PlannedEdge>,
    supported: Option<bool>,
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
    /// Indices of the volumes to add to the snapshot set.
    pub fn snapshot_volumes(&self) -> Vec<usize> {
        (0..self.volumes.len())
            .filter(|&i| self.volumes[i].snapshot)
            .collect()
    }

    /// Volumes that were probed and skipped.
    pub fn skipped(&self) -> Vec<(Vec<u16>, BlockReason)> {
        self.volumes
            .iter()
            .filter_map(|v| v.skip_reason.map(|r| (v.name.clone(), r)))
            .collect()
    }

    fn volume_index(&mut self, name: &[u16]) -> usize {
        if let Some(i) = self
            .volumes
            .iter()
            .position(|v| crate::path::wide_eq_ascii_ci(&v.name, name))
        {
            return i;
        }
        self.volumes.push(PlannedVolume {
            name: name.to_vec(),
            snapshot: false,
            skip_reason: None,
            edges: Vec::new(),
            supported: None,
            folders: None,
            whole_expanded: false,
        });
        self.volumes.len() - 1
    }
}

struct Planner<'a, T: Topology> {
    topo: &'a mut T,
    mounts: MountPolicy,
    unsupported: UnsupportedVolume,
    plan: Plan,
}

impl<T: Topology> Planner<'_, T> {
    /// Probes a volume once; returns whether it is (or would be) snapshotted.
    fn probe(&mut self, vol: usize, skip_reason: BlockReason) -> Result<bool, PlanError<T::Error>> {
        let supported = match self.plan.volumes[vol].supported {
            Some(s) => s,
            None => {
                let name = self.plan.volumes[vol].name.clone();
                let s = self.topo.is_supported(&name).map_err(PlanError::Topology)?;
                self.plan.volumes[vol].supported = Some(s);
                s
            }
        };
        if supported {
            self.plan.volumes[vol].snapshot = true;
            self.plan.volumes[vol].skip_reason = None;
            return Ok(true);
        }
        match self.unsupported {
            UnsupportedVolume::Fail => Err(PlanError::Unsupported {
                volume: self.plan.volumes[vol].name.clone(),
            }),
            UnsupportedVolume::Skip => {
                if self.plan.volumes[vol].skip_reason.is_none() {
                    self.plan.volumes[vol].skip_reason = Some(skip_reason);
                }
                Ok(false)
            }
        }
    }

    fn folders(&mut self, vol: usize) -> Result<Vec<Vec<Vec<u16>>>, PlanError<T::Error>> {
        if let Some(f) = &self.plan.volumes[vol].folders {
            return Ok(f.clone());
        }
        let name = self.plan.volumes[vol].name.clone();
        let mut f = self
            .topo
            .mount_folders(&name)
            .map_err(PlanError::Topology)?;
        // The folders of one volume must be prefix-free, so `ShadowMap::resolve` has at most
        // one candidate per hop and a fresh lookup picks the edge the walk crossed. A stable
        // NTFS topology cannot break this: a mount reparse point needs an empty directory, and
        // a folder below a mount belongs to the child volume (normalization would fail). The
        // likely cause is a topology changing under enumeration; no plan is trustworthy then.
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
        for folder in folders {
            if folder.len() <= rel.len() || !folder.starts_with(rel) {
                continue;
            }
            if self.plan.volumes[vol]
                .edges
                .iter()
                .any(|e| e.folder == folder)
            {
                continue; // already planned through another scope on this volume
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
            let state = match self.mounts {
                MountPolicy::Block => EdgeState::Blocked(BlockReason::MountPolicy),
                MountPolicy::Include => {
                    if self.probe(child, BlockReason::VolumeUnsupported)? {
                        EdgeState::Crossable
                    } else {
                        EdgeState::Blocked(BlockReason::VolumeUnsupported)
                    }
                }
            };
            self.plan.volumes[vol].edges.push(PlannedEdge {
                folder,
                child,
                state,
            });
            if state == EdgeState::Crossable {
                ancestry.push(child);
                let r = self.expand(child, &[], ancestry);
                ancestry.pop();
                r?;
            }
        }
        Ok(())
    }
}

/// Plans the snapshot set: probes the root volumes and every crossable mounted child.
pub(crate) fn plan<T: Topology>(
    roots: &[SourceRoot],
    mounts: MountPolicy,
    unsupported: UnsupportedVolume,
    topo: &mut T,
) -> Result<Plan, PlanError<T::Error>> {
    let mut p = Planner {
        topo,
        mounts,
        unsupported,
        plan: Plan::default(),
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
        if p.probe(vol, BlockReason::VolumeSkipped)? {
            let mut ancestry = vec![vol];
            p.expand(vol, &rel, &mut ancestry)?;
        }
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
        pub probes: Vec<Vec<u16>>,
    }

    impl FakeTopo {
        pub fn mount(&mut self, parent: &str, folder: &str, child: &str) {
            self.mounts.push((w(parent), w(folder), w(child)));
        }
        pub fn unsupported(&mut self, v: &str) {
            self.unsupported.push(w(v));
        }
    }

    impl Topology for FakeTopo {
        type Error = String;
        fn mount_folders(&mut self, volume: &[u16]) -> Result<Vec<Vec<Vec<u16>>>, String> {
            Ok(self
                .mounts
                .iter()
                .filter(|m| m.0 == volume)
                .map(|m| split_components(&m.1))
                .collect())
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

    fn source_root(original: &str, volume: &str, rel: &str) -> SourceRoot {
        SourceRoot {
            original: parse(&w(original)).expect("test root parses"),
            volume: w(volume),
            rel: split_components(&w(rel)),
        }
    }

    /// `roots`: (original, volume, rel).
    pub(crate) fn plan_for(
        topo: &mut FakeTopo,
        roots: &[(&str, &str, &str)],
        mounts: MountPolicy,
        unsupported: UnsupportedVolume,
    ) -> Result<Plan, PlanError<String>> {
        let roots: Vec<SourceRoot> = roots.iter().map(|(o, v, r)| source_root(o, v, r)).collect();
        plan(&roots, mounts, unsupported, topo)
    }

    const V1: &str = r"\\?\Volume{1}\";
    const V2: &str = r"\\?\Volume{2}\";
    const V3: &str = r"\\?\Volume{3}\";

    #[test]
    fn dedup_and_scope_filter() {
        let mut t = FakeTopo::default();
        t.mount(V1, r"Other\m\", V2);
        t.mount(V1, r"Data\m\", V3);
        let p = plan_for(
            &mut t,
            &[(r"C:\Data", V1, "Data"), (r"C:\Data\x", V1, r"Data\x")],
            MountPolicy::Include,
            UnsupportedVolume::Fail,
        )
        .expect("planning succeeds");
        // V2 is outside every scope: never probed, never snapshotted.
        assert_eq!(t.probes, vec![w(V1), w(V3)]);
        assert_eq!(p.snapshot_volumes().len(), 2);
        assert_eq!(p.volumes[0].edges.len(), 1);
    }

    #[test]
    fn two_hop_through_child_scope() {
        let mut t = FakeTopo::default();
        t.mount(V1, r"Data\m\", V2);
        t.mount(V2, r"n\", V3);
        let p = plan_for(
            &mut t,
            &[(r"C:\Data", V1, "Data")],
            MountPolicy::Include,
            UnsupportedVolume::Fail,
        )
        .expect("planning succeeds");
        assert_eq!(p.snapshot_volumes(), vec![0, 1, 2]);
    }

    #[test]
    fn block_policy_does_not_probe() {
        let mut t = FakeTopo::default();
        t.mount(V1, r"Data\m\", V2);
        t.mount(V2, r"n\", V3);
        let p = plan_for(
            &mut t,
            &[(r"C:\Data", V1, "Data")],
            MountPolicy::Block,
            UnsupportedVolume::Fail,
        )
        .expect("planning succeeds");
        assert_eq!(t.probes, vec![w(V1)]);
        assert_eq!(p.snapshot_volumes(), vec![0]);
        assert_eq!(
            p.volumes[0].edges[0].state,
            EdgeState::Blocked(BlockReason::MountPolicy)
        );
    }

    #[test]
    fn unsupported_fail_and_skip() {
        let mut t = FakeTopo::default();
        t.mount(V1, r"m\", V2);
        t.mount(V2, r"n\", V3);
        t.unsupported(V2);
        let e = plan_for(
            &mut t,
            &[(r"C:\", V1, "")],
            MountPolicy::Include,
            UnsupportedVolume::Fail,
        )
        .expect_err("planning fails");
        assert!(matches!(e, PlanError::Unsupported { volume } if volume == w(V2)));
        let mut t2 = FakeTopo::default();
        t2.mount(V1, r"m\", V2);
        t2.mount(V2, r"n\", V3);
        t2.unsupported(V2);
        let p = plan_for(
            &mut t2,
            &[(r"C:\", V1, "")],
            MountPolicy::Include,
            UnsupportedVolume::Skip,
        )
        .expect("planning succeeds");
        // V3 is reachable only through the skipped edge: never added.
        assert_eq!(p.snapshot_volumes(), vec![0]);
        assert!(!t2.probes.contains(&w(V3)));
        assert_eq!(p.skipped(), vec![(w(V2), BlockReason::VolumeUnsupported)]);
    }

    #[test]
    fn skipped_root_volume() {
        let mut t = FakeTopo::default();
        t.unsupported(V1);
        let p = plan_for(
            &mut t,
            &[(r"C:\", V1, "")],
            MountPolicy::Include,
            UnsupportedVolume::Skip,
        )
        .expect("planning succeeds");
        assert!(p.snapshot_volumes().is_empty());
        assert_eq!(p.skipped(), vec![(w(V1), BlockReason::VolumeSkipped)]);
    }

    #[test]
    fn cycle_is_an_error() {
        let mut t = FakeTopo::default();
        t.mount(V1, r"m\", V2);
        t.mount(V2, r"back\", V1);
        let e = plan_for(
            &mut t,
            &[(r"C:\", V1, "")],
            MountPolicy::Include,
            UnsupportedVolume::Fail,
        )
        .expect_err("planning fails");
        assert!(matches!(e, PlanError::MountCycle { volume } if volume == w(V1)));
    }

    #[test]
    fn overlapping_folders_fail_and_duplicates_coalesce() {
        let mut t = FakeTopo::default();
        t.mount(V1, r"M\", V2);
        t.mount(V1, r"M\J\", V3);
        let e = plan_for(
            &mut t,
            &[(r"C:\", V1, "")],
            MountPolicy::Include,
            UnsupportedVolume::Fail,
        )
        .expect_err("planning fails");
        assert!(matches!(
            e,
            PlanError::OverlappingMounts { volume, outer, inner }
                if volume == w(V1) && outer == vec![w("M")] && inner == vec![w("M"), w("J")]
        ));
        // A sibling sharing a string prefix, or differing only in case, is not an overlap;
        // the same folder enumerated twice is one edge.
        let mut t2 = FakeTopo::default();
        t2.mount(V1, r"M\", V2);
        t2.mount(V1, r"M\", V2);
        t2.mount(V1, r"MJ\", V3);
        t2.mount(V1, r"m\", V3);
        let p = plan_for(
            &mut t2,
            &[(r"C:\", V1, "")],
            MountPolicy::Include,
            UnsupportedVolume::Fail,
        )
        .expect("planning succeeds");
        assert_eq!(p.volumes[0].edges.len(), 3);
    }

    #[test]
    fn diamond_is_not_a_cycle() {
        let mut t = FakeTopo::default();
        t.mount(V1, r"a\", V2);
        t.mount(V1, r"b\", V3);
        t.mount(V3, r"c\", V2);
        let p = plan_for(
            &mut t,
            &[(r"C:\", V1, "")],
            MountPolicy::Include,
            UnsupportedVolume::Fail,
        )
        .expect("planning succeeds");
        assert_eq!(p.snapshot_volumes().len(), 3);
    }
}
