use std::{
    borrow::Cow,
    collections::HashMap,
    ffi::OsString,
    path::{Path, PathBuf},
};

use crate::{backend::node::Node, blob::tree::comp_to_osstr};

/// The files the caller expects in the snapshot, each by its path in the tree and its size.
///
/// They are ticked off as nodes enter the tree, so the snapshot can carry the result: once it
/// is written nothing can be added, and reading the trees back first would put store reads
/// with all their retries between a finished backup and its snapshot. A tree's id is the hash
/// of its content, so whoever reads the snapshot's trees later finds the same answer.
///
/// Path and size are all the caller knows of a file, and all that is compared. Whether it is
/// the right file is for whoever made it to say: a file left from yesterday looks the same.
#[derive(Debug, Default)]
pub(crate) struct ExpectedFiles {
    /// The files not seen yet, by name, each with the names of its directories. Two files can
    /// share a name, and one path can be expected with two sizes, of which one stays missing.
    open: HashMap<OsString, Vec<(Vec<OsString>, u64)>>,
    count: u64,
    missing: u64,
}

/// The names `path` has in the tree, or `None` if it has a component no tree holds.
fn names(path: &Path) -> Option<Vec<OsString>> {
    path.components()
        .filter_map(|component| comp_to_osstr(component).transpose())
        .map(|name| name.map(Cow::into_owned))
        .collect::<Result<_, _>>()
        .ok()
}

impl ExpectedFiles {
    pub(crate) fn new(files: &[(PathBuf, u64)]) -> Self {
        let mut expected = Self::default();
        for (path, size) in files {
            expected.count += 1;
            expected.missing += 1;
            if let Some(mut directory) = names(path)
                && let Some(name) = directory.pop()
            {
                expected
                    .open
                    .entry(name)
                    .or_default()
                    .push((directory, *size));
            }
        }
        expected
    }

    /// `node` enters the tree under `directory`, with its final size.
    pub(crate) fn saw(&mut self, directory: &Path, node: &Node) {
        if self.open.is_empty() || !node.is_file() {
            return;
        }
        if let Some(open) = self.open.get_mut(&*node.name())
            && let Some(directory) = names(directory)
        {
            open.retain(|(expected, size)| {
                let found = *expected == directory && *size == node.meta.size;
                self.missing -= u64::from(found);
                !found
            });
        }
    }

    /// How many files were expected.
    pub(crate) const fn count(&self) -> u64 {
        self.count
    }

    /// How many of them are not in the tree as a regular file of the expected size.
    pub(crate) const fn missing(&self) -> u64 {
        self.missing
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;
    use crate::backend::node::{Metadata, NodeType};

    #[test]
    fn every_expected_file_counts_until_the_tree_holds_it() {
        let node = |name: &str, node_type, size| {
            let meta = Metadata {
                size,
                ..Metadata::default()
            };
            Node::new_node(OsStr::new(name), node_type, meta)
        };
        let missing = |files: &[(&str, u64)]| {
            let files: Vec<_> = files.iter().map(|(p, s)| (PathBuf::from(p), *s)).collect();
            let mut expected = ExpectedFiles::new(&files);
            expected.saw(Path::new("/a/x"), &node("db.bak", NodeType::File, 200));
            expected.saw(Path::new("/b"), &node("db.bak", NodeType::File, 7));
            expected.saw(Path::new("/b"), &node("dir", NodeType::Dir, 0));
            assert_eq!(expected.count(), files.len() as u64);
            expected.missing()
        };
        assert_eq!(missing(&[]), 0);
        assert_eq!(missing(&[("a/x/db.bak", 200), ("/b/db.bak", 7)]), 0);
        assert_eq!(missing(&[("a/x/db.bak", 200), ("a/x/db.bak", 200)]), 0);
        // One path with two sizes: the other one is missing, in either order.
        assert_eq!(missing(&[("a/x/db.bak", 100), ("a/x/db.bak", 200)]), 1);
        assert_eq!(missing(&[("a/x/db.bak", 200), ("a/x/db.bak", 100)]), 1);
        for absent in [
            ("a/db.bak", 200),
            ("x/db.bak", 200),
            ("b/db.bak", 200),
            ("b/dir", 0),
            ("b/../b/db.bak", 7),
            ("b", 0),
            ("", 0),
        ] {
            assert_eq!(missing(&[absent]), 1, "{absent:?}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_drive_is_its_letter_in_the_tree() {
        let mut expected = ExpectedFiles::new(&[(PathBuf::from("C/stage/db.bak"), 0)]);
        let node = Node::new_node(OsStr::new("db.bak"), NodeType::File, Metadata::default());
        expected.saw(Path::new(r"C:\stage"), &node);
        assert_eq!(expected.missing(), 0);
    }
}
