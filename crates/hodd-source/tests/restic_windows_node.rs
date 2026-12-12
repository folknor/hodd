//! restic-format Windows nodes (fixture hand-built from restic's own test data:
//! security descriptors from `internal/fs/sd_windows_test_helpers.go`, layout per
//! `internal/data/node.go`) decode into hodd-repo nodes and re-encode byte for byte
//! after normalizing timestamps to UTC. Hodd's encoder reproduces the generic
//! attributes exactly. This checks the wire shape and does not exercise Windows restore.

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

/// The fixture's node time as restic wrote it (local offset) and as hodd-repo writes it:
/// the same instant in UTC, whatever the host's zone.
const RESTIC_TIME: &str = "2024-05-06T07:08:09.1234567+02:00";
const HODD_TIME: &str = "2024-05-06T05:08:09.1234567Z";

#[test]
fn restic_windows_nodes_round_trip() -> anyhow::Result<()> {
    let tree: Tree<'_> = serde_json::from_str(TREE)?;
    assert_eq!(tree.nodes.len(), 3);
    let fields = [
        (0x0123_4567_89ab_cdef, 0x10),
        ((31_086_462u64 << 32) | 3_567_587_328, 0x21),
        (0, 1),
    ];
    for (raw, (creation_time, file_attributes)) in tree.nodes.into_iter().zip(fields) {
        let raw = raw.get();
        let node: Node = serde_json::from_str(raw)?;
        assert!(!node.generic_attributes.is_empty(), "{raw}");

        // hodd-repo keeps restic's field order and raw values: byte-identical, apart from
        // times, which it writes in UTC.
        let out = serde_json::to_string(&node)?;
        assert_eq!(out, raw.replace(RESTIC_TIME, HODD_TIME));
        let again: Node = serde_json::from_str(&out)?;
        assert_eq!(again, node);

        let security_descriptor = node
            .generic_attributes
            .get("windows.security_descriptor")
            .map(|raw| -> anyhow::Result<Vec<u8>> {
                let encoded: String = serde_json::from_str(raw.get())?;
                Ok(STANDARD.decode(encoded)?)
            })
            .transpose()?;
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
    Ok(())
}
