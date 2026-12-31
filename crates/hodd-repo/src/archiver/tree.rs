use std::{
    borrow::Cow,
    ffi::{OsStr, OsString},
    iter::Fuse,
    path::PathBuf,
};

use crate::{
    backend::node::Node,
    blob::tree::stored_names,
    error::{ErrorKind, RusticError},
};

/// `TreeIterator` turns an iterator of items with paths and nodes into one that says where
/// each directory begins and ends.
///
/// It only opens and closes. The source gives every directory, those above its roots included,
/// because only the source can tell what they are. An item whose directory is not the open one
/// is [`Misplaced`]: storing it anyway would put it under another directory or lose it.
///
/// Paths are compared by the names their components are stored under. So `C:\` is the
/// directory `C`, and the Unix `/` stands for the snapshot's root tree and is no directory.
/// Opening a directory again after it was closed is not noticed here. It gives its parent two
/// nodes of one name, which the tree archiver refuses.
///
/// This is the only place that decides where a directory begins and ends. The parent match and
/// the tree archiver keep a stack each, but only of their own state for the directories open
/// here: they run at different points of the stream, with the file readers between them. The
/// stages between them pass every item on in order, and [`TreeType::Other`] carries a failed
/// file, so no stage can lose one marker of a pair.
///
/// # Type Parameters
///
/// * `I` - The type of the original Iterator.
pub(crate) struct TreeIterator<I: Iterator> {
    /// The original Iterator. Pulled only when an item is asked for.
    iter: Fuse<I>,
    /// The stored names of the open directories, outermost first.
    open: Vec<OsString>,
    /// An item waiting for the directories before it to be closed.
    held: Option<I::Item>,
}

impl<I: Iterator> TreeIterator<I> {
    pub(crate) fn new(iter: I) -> Self {
        Self {
            iter: iter.fuse(),
            open: Vec::new(),
            held: None,
        }
    }
}

/// `TreeType` is the type returned by the `TreeIterator`.
///
/// It either contains an entry that is not a directory, a new tree to be inserted
/// or a pseudo item which indicates that a tree is finished.
///
/// # Type Parameters
///
/// * `T` - What a stage has made of the entry, a failure to read it included.
/// * `U` - The type of the new tree.
#[derive(Debug, PartialEq, Eq)]
#[allow(
    clippy::large_enum_variant,
    reason = "nearly every item is an entry with a node"
)]
pub(crate) enum TreeType<T, U> {
    /// New tree to be inserted.
    NewTree((PathBuf, Node, U)),
    /// A pseudo item which indicates that a tree is finished.
    EndTree,
    /// An entry that is not a directory.
    Other(T),
}

/// The markers of a walk do not pair up. [`TreeIterator`] never gives such a walk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unbalanced {
    /// A directory was closed that was not open.
    NotOpened,
    /// The walk ended within a directory, whose tree would be missing from the snapshot.
    LeftOpen,
}

impl From<Unbalanced> for Box<RusticError> {
    fn from(unbalanced: Unbalanced) -> Self {
        let message = match unbalanced {
            Unbalanced::NotOpened => "The backup walk closed a directory it had not opened.",
            Unbalanced::LeftOpen => "The backup walk ended without closing a directory.",
        };
        RusticError::new(ErrorKind::Internal, message).ask_report()
    }
}

/// A directory, or the directory of another entry, that the source gave out of place: its
/// parent is not open, it has no name of its own, or its node has another name.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Misplaced(PathBuf);

impl From<Misplaced> for Box<RusticError> {
    fn from(misplaced: Misplaced) -> Self {
        RusticError::new(
            ErrorKind::Internal,
            "The backup source gave an entry at `{path}` without its directory.",
        )
        .attach_context("path", misplaced.0.display().to_string())
        .ask_report()
    }
}

impl<I, O> Iterator for TreeIterator<I>
where
    I: Iterator<Item = (PathBuf, Node, O)>,
{
    type Item = Result<TreeType<(PathBuf, Node, O), OsString>, Misplaced>;

    fn next(&mut self) -> Option<Self::Item> {
        let Some((path, node, open)) = self.held.take().or_else(|| self.iter.next()) else {
            return self.open.pop().map(|_| Ok(TreeType::EndTree));
        };
        let mut names: Vec<Cow<'_, OsStr>> = stored_names(&path).collect();
        // A directory's own name. What is left are the directories the item belongs under.
        let name = if node.is_dir() { names.pop() } else { None };
        let inside = self.open.len() <= names.len()
            && self
                .open
                .iter()
                .zip(&names)
                .all(|(open, name)| **open == **name);
        if !inside {
            _ = self.open.pop();
            self.held = Some((path, node, open));
            return Some(Ok(TreeType::EndTree));
        }
        let placed = self.open.len() == names.len()
            && (!node.is_dir() || name.as_deref() == Some(&*node.name()));
        let name = name.map(Cow::into_owned);
        if !placed {
            return Some(Err(Misplaced(path)));
        }
        Some(Ok(match name {
            Some(name) => {
                self.open.push(name.clone());
                TreeType::NewTree((path, node, name))
            }
            None => TreeType::Other((path, node, open)),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::node::{Metadata, NodeType};
    use std::path::Path;

    fn dir(path: &str) -> (PathBuf, Node, ()) {
        let name = stored_names(Path::new(path)).last().unwrap_or_default();
        let node = Node::new_node(&name, NodeType::Dir, Metadata::default());
        (PathBuf::from(path), node, ())
    }

    /// A file item, which carries the path of its directory.
    fn file(directory: &str) -> (PathBuf, Node, ()) {
        let node = Node::new_node("file".as_ref(), NodeType::File, Metadata::default());
        (PathBuf::from(directory), node, ())
    }

    /// `+name` for each directory entered, `-` for each left, `.` for a file and `!path` for
    /// a misplaced item.
    fn events(items: Vec<(PathBuf, Node, ())>) -> String {
        TreeIterator::new(items.into_iter())
            .map(|item| match item {
                Ok(TreeType::NewTree((_, _, name))) => format!("+{}", name.display()),
                Ok(TreeType::EndTree) => "-".to_owned(),
                Ok(TreeType::Other(_)) => ".".to_owned(),
                Err(Misplaced(path)) => format!("!{}", path.display()),
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn directories_are_entered_and_left() {
        for prefix in ["", "/", "./"] {
            let dir = |path: &str| dir(&format!("{prefix}{path}"));
            let file = |path: &str| file(&format!("{prefix}{path}"));
            assert_eq!(
                events(vec![dir("a"), dir("a/b"), file("a/b"), dir("a/b/c")]),
                "+a +b . +c - - -"
            );
            assert_eq!(
                events(vec![
                    dir("a"),
                    dir("a/b"),
                    dir("a/b/c"),
                    dir("a/b/d"),
                    file("a"),
                    dir("f")
                ]),
                "+a +b +c - +d - - . - +f -"
            );
        }
        // Files may lie directly in the root tree.
        assert_eq!(events(vec![file("/"), dir("/a")]), ". +a -");
    }

    #[test]
    fn an_item_without_its_open_directory_is_misplaced() {
        assert_eq!(events(vec![dir("/a/b")]), "!/a/b");
        assert_eq!(events(vec![file("/a")]), "!/a");
        assert_eq!(events(vec![dir("/a"), dir("/a/b/c")]), "+a !/a/b/c -");
        assert_eq!(
            events(vec![dir("/a"), dir("/b"), file("/a")]),
            "+a - +b - !/a"
        );
        // The root tree is not a directory, and must not become an extra level.
        assert_eq!(events(vec![dir("/"), dir("/a")]), "!/ +a -");
        let mut renamed = dir("/a");
        renamed.1.name = "b".into();
        assert_eq!(events(vec![renamed]), "!/a");
    }

    /// Each item is given out before the next one is asked for, however long that takes.
    #[test]
    fn an_item_does_not_wait_for_the_next() {
        let pulled = std::cell::Cell::new(0);
        let items = [dir("/a"), file("/a"), dir("/b")];
        let mut walk =
            TreeIterator::new(items.into_iter().inspect(|_| pulled.set(pulled.get() + 1)));
        let mut pulls = Vec::new();
        while walk.next().is_some() {
            pulls.push(pulled.get());
        }
        // `/b` is pulled for the marker that closes `/a`, and the end for the last marker.
        assert_eq!(pulls, [1, 2, 3, 3, 3]);
    }

    #[cfg(windows)]
    #[test]
    fn a_drive_root_is_the_directory_of_its_letter() {
        assert_eq!(
            events(vec![
                dir(r"C:\"),
                file(r"C:\"),
                dir(r"C:\a"),
                dir(r"C:\a\b"),
                dir(r"D:\"),
                dir(r"D:\a"),
            ]),
            "+C . +a +b - - - +D +a - -"
        );
        assert_eq!(events(vec![dir(r"C:\"), dir(r"D:\a")]), r"+C - !D:\a");
    }
}
