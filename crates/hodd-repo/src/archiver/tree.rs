use std::{
    ffi::OsString,
    path::{Component, PathBuf},
};

use crate::{
    backend::node::{Metadata, Node, NodeType},
    blob::tree::comp_to_osstr,
};

/// `TreeIterator` turns an Iterator yielding items with paths and Nodes into an
/// Iterator which ensures that all subdirectories are visited and closed.
/// The resulting Iterator yields a `TreeType` which either contains the original
/// item, a new tree to be inserted or a pseudo item which indicates that a tree is finished.
///
/// # Type Parameters
///
/// * `T` - The type of the current item.
/// * `I` - The type of the original Iterator.
pub(crate) struct TreeIterator<T, I> {
    /// The original Iterator.
    iter: I,
    /// The current path.
    path: PathBuf,
    /// The current item.
    item: Option<T>,
}

impl<T, I> TreeIterator<T, I>
where
    I: Iterator<Item = T>,
{
    pub(crate) fn new(mut iter: I) -> Self {
        let item = iter.next();
        Self {
            iter,
            path: PathBuf::new(),
            item,
        }
    }

    // like self.path.pop(), but does also pop path prefixes (on windows; like "C:\")
    fn pop(&mut self) -> bool {
        let mut comps = self.path.components();
        loop {
            let comp = comps.next_back();
            match comp {
                Some(Component::Prefix(_) | Component::Normal(_)) => {
                    self.path = comps.collect();
                    return true;
                }
                Some(Component::RootDir | Component::ParentDir | Component::CurDir) => {}
                None => return false,
            }
        }
    }
}

/// `TreeType` is the type returned by the `TreeIterator`.
///
/// It either contains the original item, a new tree to be inserted
/// or a pseudo item which indicates that a tree is finished.
///
/// # Type Parameters
///
/// * `T` - The type of the original item.
/// * `U` - The type of the new tree.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TreeType<T, U> {
    /// New tree to be inserted.
    NewTree((PathBuf, Node, U)),
    /// A pseudo item which indicates that a tree is finished.
    EndTree,
    /// Original item.
    Other((PathBuf, Node, T)),
}

impl<I, O> Iterator for TreeIterator<(PathBuf, Node, O), I>
where
    I: Iterator<Item = (PathBuf, Node, O)>,
{
    type Item = TreeType<O, OsString>;
    fn next(&mut self) -> Option<Self::Item> {
        match &self.item {
            None => self.pop().then_some(TreeType::EndTree),
            Some((path, node, _)) => {
                match path.strip_prefix(&self.path) {
                    Err(_) => {
                        _ = self.pop();
                        Some(TreeType::EndTree)
                    }
                    Ok(missing_dirs) => {
                        for comp in missing_dirs.components() {
                            self.path.push(comp);
                            // process next normal path component - other components are simply ignored
                            if let Some(p) = comp_to_osstr(comp).ok().flatten() {
                                if node.is_dir() && path == &self.path {
                                    let (path, node, _) = self.item.take().unwrap();
                                    self.item = self.iter.next();
                                    let name = node.name().into_owned();
                                    return Some(TreeType::NewTree((path, node, name)));
                                }
                                // Use mode 755 for missing dirs, so they can be accessed
                                let meta = Metadata {
                                    mode: Some(0o755),
                                    ..Default::default()
                                };
                                let node = Node::new_node(&p, NodeType::Dir, meta);
                                return Some(TreeType::NewTree((
                                    self.path.clone(),
                                    node,
                                    p.into_owned(),
                                )));
                            }
                        }
                        // there wasn't any normal path component to process - return current item
                        let item = self.item.take().unwrap();
                        self.item = self.iter.next();
                        Some(TreeType::Other(item))
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn test_tree_iter(case: &str, paths: &[&str], expected: &str) -> anyhow::Result<()> {
        let paths = paths
            .iter()
            .map(|p| {
                let path = Path::new(p);
                let name = path
                    .file_name()
                    .ok_or_else(|| anyhow::anyhow!("{case}: missing file name for {p}"))?;
                Ok((
                    path.to_path_buf(),
                    Node::new_node(name, NodeType::Dir, Metadata::default()),
                    (),
                ))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        let result: Vec<_> = TreeIterator::new(paths.into_iter()).collect();
        assert_eq!(format!("{result:#?}"), expected.trim_end(), "{case}");
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn test_tree_iter_nix() -> anyhow::Result<()> {
        let cases: [(&str, &[&str], &str); 6] = [
            (
                "simple",
                &["a", "a/b", "a/b/c"],
                include_str!("snapshots/tree-simple.txt"),
            ),
            (
                "simple_root",
                &["/a", "/a/b", "/a/b/c"],
                include_str!("snapshots/tree-simple_root.txt"),
            ),
            (
                "simple_relative",
                &["./a", "./a/b", "./a/b/c"],
                include_str!("snapshots/tree-simple_relative.txt"),
            ),
            (
                "complex",
                &["a/b", "a/b/c", "a/b/d", "f"],
                include_str!("snapshots/tree-complex.txt"),
            ),
            (
                "complex_root",
                &["/a/b", "/a/b/c", "/a/b/d", "/f"],
                include_str!("snapshots/tree-complex_root.txt"),
            ),
            (
                "complex_relative",
                &["./a/b", "./a/b/c", "./a/b/d", "./f"],
                include_str!("snapshots/tree-complex_relative.txt"),
            ),
        ];
        for (case, paths, expected) in cases {
            test_tree_iter(case, paths, expected)?;
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn test_tree_iter_windows() -> anyhow::Result<()> {
        test_tree_iter(
            "windows",
            &[r"C:\a", r"C:\a\b", r"D:\a"],
            include_str!("snapshots/tree-windows.txt"),
        )
    }
}
