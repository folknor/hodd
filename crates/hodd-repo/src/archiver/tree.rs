use std::{
    ffi::OsString,
    path::{Component, PathBuf},
};

use crate::{
    backend::node::{Metadata, Node, NodeType},
    blob::tree::comp_to_osstr,
};

fn ancestor_metadata() -> Metadata {
    #[cfg(unix)]
    let (uid, gid) = effective_owner();
    Metadata {
        // Synthetic directories must be traversable. On Unix their owner is the
        // backup process, as with a directory it creates. Without explicit IDs,
        // restic restores them as UID and GID 0, which may be unmapped.
        mode: Some(0o755),
        #[cfg(unix)]
        uid: Some(uid),
        #[cfg(unix)]
        gid: Some(gid),
        ..Metadata::default()
    }
}

#[cfg(unix)]
#[allow(unsafe_code)]
fn effective_owner() -> (u32, u32) {
    // SAFETY: These functions have no arguments or caller preconditions.
    unsafe { (libc::geteuid(), libc::getegid()) }
}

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
    ancestor_metadata: Metadata,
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
            ancestor_metadata: ancestor_metadata(),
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
                                let node = Node::new_node(
                                    &p,
                                    NodeType::Dir,
                                    self.ancestor_metadata.clone(),
                                );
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

    fn test_tree_iter(paths: &[&str], expected: &[Option<(&str, &str)>]) {
        let paths = paths.iter().map(|path| {
            let path = Path::new(path);
            let node = Node::new_node(
                path.file_name().unwrap(),
                NodeType::Dir,
                Metadata::default(),
            );
            (path.to_path_buf(), node, ())
        });
        let result: Vec<_> = TreeIterator::new(paths).collect();
        let events: Vec<_> = result
            .iter()
            .map(|item| match item {
                TreeType::NewTree((path, node, name)) => {
                    assert_eq!(&*node.name(), name.as_os_str());
                    Some((path.to_str().unwrap(), name.to_str().unwrap()))
                }
                TreeType::EndTree => None,
                TreeType::Other(item) => panic!("unexpected file event: {item:?}"),
            })
            .collect();
        assert_eq!(events, expected);
    }

    #[cfg(not(windows))]
    #[test]
    fn tree_iter_enters_and_leaves_ancestors() {
        for prefix in ["", "/", "./"] {
            let pa = format!("{prefix}a");
            let pb = format!("{prefix}a/b");
            let pc = format!("{prefix}a/b/c");
            let pd = format!("{prefix}a/b/d");
            let pf = format!("{prefix}f");
            test_tree_iter(
                &[&pa, &pb, &pc],
                &[
                    Some((&pa, "a")),
                    Some((&pb, "b")),
                    Some((&pc, "c")),
                    None,
                    None,
                    None,
                ],
            );
            test_tree_iter(
                &[&pb, &pc, &pd, &pf],
                &[
                    Some((&pa, "a")),
                    Some((&pb, "b")),
                    Some((&pc, "c")),
                    None,
                    Some((&pd, "d")),
                    None,
                    None,
                    None,
                    Some((&pf, "f")),
                    None,
                ],
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn tree_iter_enters_and_leaves_windows_drive_roots() {
        test_tree_iter(
            &[r"C:\a", r"C:\a\b", r"D:\a"],
            &[
                Some(("C:", "C")),
                Some((r"C:\a", "a")),
                Some((r"C:\a\b", "b")),
                None,
                None,
                None,
                Some(("D:", "D")),
                Some((r"D:\a", "a")),
                None,
                None,
            ],
        );
    }
}
