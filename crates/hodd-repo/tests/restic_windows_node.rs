//! Node serde regression test using a fixture transcribed from restic's sources.
//! The security descriptors come from `internal/fs/sd_windows_test_helpers.go`,
//! and the node layout follows internal/data/node.go. `scripts/windows-vss.ps1`
//! captures a separate tree from stock restic on Windows.

use hodd_repo::repofile::Node;
use serde::Deserialize;
use serde_json::value::RawValue;

const TREE: &str = include_str!("fixtures/restic_windows_tree.json");

#[derive(Deserialize)]
struct Tree<'a> {
    #[serde(borrow)]
    nodes: Vec<&'a RawValue>,
}

const FIXTURE_TIME: &str = "2024-05-06T07:08:09.1234567+02:00";
const UTC_TIME: &str = "2024-05-06T05:08:09.1234567Z";

#[test]
fn transcribed_windows_nodes_round_trip() -> anyhow::Result<()> {
    let tree: Tree<'_> = serde_json::from_str(TREE)?;
    assert_eq!(tree.nodes.len(), 3);
    let mut names = Vec::new();
    for raw in tree.nodes {
        let raw = raw.get();
        let node: Node = serde_json::from_str(raw)?;
        assert!(!node.generic_attributes.is_empty(), "{raw}");

        let out = serde_json::to_string(&node)?;
        assert_eq!(out, raw.replace(FIXTURE_TIME, UTC_TIME));
        let again: Node = serde_json::from_str(&out)?;
        assert_eq!(again, node);
        names.push(node.name);
    }
    // Restic writes, and restores, only strictly increasing names.
    assert!(names.is_sorted_by(|a, b| a.as_bytes() < b.as_bytes()));
    Ok(())
}
