//! restic-format Windows nodes (fixture hand-built from restic's own test data:
//! security descriptors from `internal/fs/sd_windows_test_helpers.go`, layout per
//! `internal/data/node.go`) decode into hodd-repo nodes and re-encode byte for byte,
//! and hodd's encoder reproduces their generic attributes exactly.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use hodd_repo::repofile::Node;
use hodd_source::winattrs::WindowsAttributes;
use serde::Deserialize;
use serde_json::value::RawValue;

const TREE: &str = include_str!("fixtures/restic_windows_tree.json");

#[derive(Deserialize)]
struct Tree<'a> {
    #[serde(borrow)]
    nodes: Vec<&'a RawValue>,
}

/// Replaces the value of each time field in `json` by the one in `from`: hodd-repo writes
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
    let fields = [
        (0x0123_4567_89ab_cdef, 0x10),
        ((31_086_462u64 << 32) | 3_567_587_328, 0x21),
        (0, 1),
    ];
    for (raw, (creation_time, file_attributes)) in tree.nodes.into_iter().zip(fields) {
        let raw = raw.get();
        let node: Node = serde_json::from_str(raw).unwrap();
        assert!(!node.generic_attributes.is_empty(), "{raw}");

        // hodd-repo keeps restic's field order and raw values: byte-identical.
        let out = serde_json::to_string(&node).unwrap();
        assert_eq!(with_times_of(&out, raw), raw);
        let again: Node = serde_json::from_str(&out).unwrap();
        assert_eq!(again, node);

        let security_descriptor = node
            .generic_attributes
            .get("windows.security_descriptor")
            .map(|raw| {
                let encoded: String = serde_json::from_str(raw.get()).unwrap();
                STANDARD.decode(encoded).unwrap()
            });
        let attrs = WindowsAttributes {
            creation_time: Some(creation_time),
            file_attributes: Some(file_attributes),
            security_descriptor,
        };
        let ours = attrs.to_generic();
        let texts = |m: &std::collections::BTreeMap<String, Box<RawValue>>| {
            m.iter()
                .map(|(k, v)| (k.clone(), v.get().to_owned()))
                .collect::<Vec<_>>()
        };
        assert_eq!(texts(&ours), texts(&node.generic_attributes));
    }
}
