//! Node serde regression test with two independent fixtures.
//! The transcribed fixture's security descriptors come from `internal/fs/sd_windows_test_helpers.go`,
//! and the node layout follows internal/data/node.go. `scripts/windows-vss.ps1`
//! captured `restic_windows_capture.json` in run 52997991110 on Server 2022,
//! using restic 0.20.0 compiled with go1.27.4 on windows/amd64.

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
    assert_round_trip(TREE, |raw| raw.replace(FIXTURE_TIME, UTC_TIME))
}

#[test]
fn captured_windows_nodes_round_trip() -> anyhow::Result<()> {
    assert_round_trip(
        include_str!("fixtures/restic_windows_capture.json"),
        str::to_owned,
    )
}

fn assert_round_trip(tree: &str, expected: impl Fn(&str) -> String) -> anyhow::Result<()> {
    let tree: Tree<'_> = serde_json::from_str(tree)?;
    assert_eq!(tree.nodes.len(), 3);
    let mut names = Vec::new();
    for raw in tree.nodes {
        let raw = raw.get();
        let node: Node = serde_json::from_str(raw)?;
        assert!(!node.generic_attributes.is_empty(), "{raw}");

        let out = serde_json::to_string(&node)?;
        assert_eq!(out, expected(raw));
        let again: Node = serde_json::from_str(&out)?;
        assert_eq!(again, node);
        names.push(node.name);
    }
    // Restic writes, and restores, only strictly increasing names.
    assert!(names.is_sorted_by(|a, b| a.as_bytes() < b.as_bytes()));
    Ok(())
}
