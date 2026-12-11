//! restic-format Windows nodes (fixture hand-built from restic's own test data:
//! security descriptors from `internal/fs/sd_windows_test_helpers.go`, layout per
//! `internal/data/node.go`) decode into rustic_core nodes and re-encode byte for byte,
//! and hodd's codec reads and writes their generic attributes exactly.

use hodd_source::winattrs::WindowsAttributes;
use rustic_core::repofile::Node;
use serde::Deserialize;
use serde_json::value::RawValue;

const TREE: &str = include_str!("fixtures/restic_windows_tree.json");

#[derive(Deserialize)]
struct Tree<'a> {
    #[serde(borrow)]
    nodes: Vec<&'a RawValue>,
}

/// Replaces the value of each time field in `json` by the one in `from`: rustic writes
/// times in the local zone, so only their instant is compared (separately).
fn with_times_of(json: &str, from: &str) -> String {
    let mut out = json.to_owned();
    for key in ["\"mtime\":\"", "\"atime\":\"", "\"ctime\":\""] {
        let value = |s: &str| {
            let start = s.find(key).map(|i| i + key.len())?;
            let end = start + s[start..].find('"')?;
            Some((start, end))
        };
        let (Some((s, e)), Some((fs, fe))) = (value(&out), value(from)) else {
            continue;
        };
        out.replace_range(s..e, &from[fs..fe]);
    }
    out
}

#[test]
fn restic_windows_nodes_round_trip() {
    let tree: Tree<'_> = serde_json::from_str(TREE).unwrap();
    assert_eq!(tree.nodes.len(), 3);
    for raw in tree.nodes {
        let raw = raw.get();
        let node: Node = serde_json::from_str(raw).unwrap();
        assert!(!node.generic_attributes.is_empty(), "{raw}");

        // rustic_core keeps restic's field order and raw values: byte-identical.
        let out = serde_json::to_string(&node).unwrap();
        assert_eq!(with_times_of(&out, raw), raw);
        let again: Node = serde_json::from_str(&out).unwrap();
        assert_eq!(again, node);

        // hodd's codec: decodes every key, and re-encodes each value byte for byte.
        let (attrs, unknown) = WindowsAttributes::from_generic(&node.generic_attributes).unwrap();
        assert!(unknown.is_empty(), "{unknown:?}");
        let ours = attrs.to_generic();
        let texts = |m: &std::collections::BTreeMap<String, Box<RawValue>>| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.get().to_owned()))
                .collect::<Vec<_>>()
        };
        assert_eq!(texts(&ours), texts(&node.generic_attributes));
    }
}

#[test]
fn restic_windows_node_values() {
    let tree: Tree<'_> = serde_json::from_str(TREE).unwrap();
    let dir: Node = serde_json::from_str(tree.nodes[0].get()).unwrap();
    let (a, _) = WindowsAttributes::from_generic(&dir.generic_attributes).unwrap();
    assert_eq!(a.creation_time, Some(0x0123_4567_89ab_cdef));
    assert_eq!(a.file_attributes, Some(0x10));
    let sd = a.security_descriptor.unwrap();
    // Self-relative SD: revision 1, SE_SELF_RELATIVE (0x8000) set in the control word.
    assert_eq!(sd[0], 1);
    assert_ne!(u16::from_le_bytes([sd[2], sd[3]]) & 0x8000, 0);

    let plain: Node = serde_json::from_str(tree.nodes[2].get()).unwrap();
    let (a, _) = WindowsAttributes::from_generic(&plain.generic_attributes).unwrap();
    assert_eq!(a.creation_time, Some(0));
    assert_eq!(a.file_attributes, Some(1));
    assert_eq!(a.security_descriptor, None);
}
