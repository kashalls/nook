//! The merged file tree, kept in memory. Paths are only ever looked up here, so
//! no symlink in an image is ever followed.

use std::collections::{BTreeMap, HashMap};
use std::ops::Bound;

use crate::{Error, Result};

const MAX_PATH: usize = 4095;
const MAX_NAME: usize = 255;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Kind {
    Dir,
    /// A regular file: the `entry`th of layer `layer`.
    File {
        layer: usize,
        entry: usize,
        size: u64,
    },
    /// A regular file that Nook adds.
    Text(&'static str),
    Symlink(Vec<u8>),
    Fifo,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Inode {
    pub kind: Kind,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: u64,
    pub xattrs: Vec<(String, Vec<u8>)>,
}

impl Inode {
    fn own(kind: Kind, mode: u32) -> Self {
        Self {
            kind,
            mode,
            uid: 0,
            gid: 0,
            mtime: 0,
            xattrs: vec![],
        }
    }

    fn is_dir(&self) -> bool {
        self.kind == Kind::Dir
    }

    fn bytes(&self) -> usize {
        let target = match &self.kind {
            Kind::Symlink(t) => t.len(),
            _ => 0,
        };
        let xattrs: usize = self.xattrs.iter().map(|(k, v)| k.len() + v.len()).sum();
        size_of::<Self>() + target + xattrs
    }
}

/// What one entry of a layer does to the tree.
#[derive(Debug)]
pub(crate) enum Change {
    Add(Vec<u8>, Inode),
    /// Another name for what `.1` is.
    Link(Vec<u8>, Vec<u8>),
    /// Something the image can't have, which still replaces what was there.
    Remove(Vec<u8>),
    /// Hides a path of the layers below.
    Whiteout(Vec<u8>),
    /// Hides what the layers below have in a directory.
    Opaque(Vec<u8>),
}

impl Change {
    pub fn bytes(&self) -> usize {
        let held = match self {
            Self::Add(path, inode) => path.len() + inode.bytes(),
            Self::Link(path, target) => path.len() + target.len(),
            Self::Remove(p) | Self::Whiteout(p) | Self::Opaque(p) => p.len(),
        };
        size_of::<Self>() + held
    }
}

struct Node {
    layer: usize,
    inode: usize,
}

/// Paths are relative, without a leading or trailing slash; the root is empty.
/// Every path's parent is in the tree too, and is a directory.
pub(crate) struct Tree {
    nodes: BTreeMap<Vec<u8>, Node>,
    inodes: Vec<Inode>,
    bytes: usize,
    max_bytes: usize,
}

fn show(path: &[u8]) -> String {
    format!("/{}", path.escape_ascii())
}

/// `path` without empty and `.` components. `..` is refused.
pub(crate) fn clean(path: &[u8]) -> Result<Vec<u8>> {
    let refuse = |why| Error::Invalid(format!("{} {why}", show(path)));
    let mut out = Vec::new();
    for part in path.split(|b| *b == b'/') {
        match part {
            b"" | b"." => continue,
            b".." => return Err(refuse("has a .. in it")),
            _ if part.contains(&0) => return Err(refuse("has a zero byte in it")),
            _ if part.len() > MAX_NAME => return Err(refuse("has too long a name in it")),
            _ => {}
        }
        if !out.is_empty() {
            out.push(b'/');
        }
        out.extend_from_slice(part);
    }
    if out.len() > MAX_PATH {
        return Err(refuse("is too long"));
    }
    Ok(out)
}

fn parent(path: &[u8]) -> &[u8] {
    &path[..path.iter().rposition(|b| *b == b'/').unwrap_or(0)]
}

impl Tree {
    /// A tree that fails once it has taken about `max_bytes` of memory.
    pub fn new(max_bytes: usize) -> Self {
        let mut t = Self {
            nodes: BTreeMap::new(),
            inodes: vec![Inode::own(Kind::Dir, 0o755)],
            bytes: 0,
            max_bytes,
        };
        t.nodes.insert(vec![], Node { layer: 0, inode: 0 });
        t
    }

    fn get(&self, path: &[u8]) -> Option<(&Node, &Inode)> {
        let node = self.nodes.get(path)?;
        Some((node, &self.inodes[node.inode]))
    }

    fn spend(&mut self, bytes: usize) -> Result<()> {
        self.bytes += bytes;
        if self.bytes > self.max_bytes {
            return Err(Error::TooBig(
                "the image's list of files".into(),
                self.max_bytes as u64,
            ));
        }
        Ok(())
    }

    fn put(&mut self, path: Vec<u8>, node: Node) -> Result<()> {
        self.spend(path.len() + size_of::<(Vec<u8>, Node)>())?;
        self.nodes.insert(path, node);
        Ok(())
    }

    fn put_new(&mut self, path: Vec<u8>, layer: usize, inode: Inode) -> Result<()> {
        self.spend(inode.bytes())?;
        self.inodes.push(inode);
        let inode = self.inodes.len() - 1;
        self.put(path, Node { layer, inode })
    }

    fn remove_below(&mut self, dir: &[u8]) {
        let (from, to) = if dir.is_empty() {
            (Bound::Excluded(vec![]), Bound::Unbounded)
        } else {
            // '0' is the byte after '/'.
            (
                Bound::Included([dir, b"/"].concat()),
                Bound::Excluded([dir, b"0"].concat()),
            )
        };
        let gone: Vec<_> = self
            .nodes
            .range((from, to))
            .map(|(path, _)| path.clone())
            .collect();
        for path in gone {
            self.nodes.remove(&path);
        }
    }

    fn remove(&mut self, path: &[u8]) -> Result<()> {
        if path.is_empty() {
            return Err(Error::Invalid("a layer replaces the root directory".into()));
        }
        if self.nodes.remove(path).is_some() {
            self.remove_below(path);
        }
        Ok(())
    }

    /// Make `path` a directory, along with everything above it. Whatever a
    /// layer below had there gives way, as it does with overlayfs.
    fn make_dirs(&mut self, path: &[u8], layer: usize) -> Result<()> {
        let mut missing = Vec::new();
        let mut at = path;
        loop {
            match self.get(at) {
                Some((_, inode)) if inode.is_dir() => break,
                Some((node, _)) if node.layer == layer => {
                    return Err(Error::Invalid(format!(
                        "a layer has {} as a directory and as something else",
                        show(at)
                    )));
                }
                _ => missing.push(at.to_vec()),
            }
            at = parent(at);
        }
        for dir in missing.into_iter().rev() {
            self.put_new(dir, layer, Inode::own(Kind::Dir, 0o755))?;
        }
        Ok(())
    }

    /// Put layer number `layer` on top. Its whiteouts only hide layers below
    /// it, wherever in the layer they are.
    pub fn apply(&mut self, layer: usize, changes: Vec<Change>) -> Result<()> {
        for change in &changes {
            match change {
                Change::Whiteout(path) => self.remove(path)?,
                Change::Opaque(dir) => self.remove_below(dir),
                _ => {}
            }
        }
        for change in changes {
            match change {
                Change::Add(path, inode) => {
                    if !path.is_empty() {
                        self.make_dirs(parent(&path), layer)?;
                    }
                    let keep = inode.is_dir() && self.get(&path).is_some_and(|(_, i)| i.is_dir());
                    if !keep {
                        self.remove(&path)?;
                    }
                    self.put_new(path, layer, inode)?;
                }
                Change::Link(path, target) => {
                    let inode = match self.get(&target) {
                        Some((node, inode)) if !inode.is_dir() => node.inode,
                        _ => {
                            return Err(Error::Invalid(format!(
                                "{} is a hard link to {}, which isn't a file",
                                show(&path),
                                show(&target)
                            )));
                        }
                    };
                    if path == target {
                        continue;
                    }
                    self.remove(&path)?;
                    self.make_dirs(parent(&path), layer)?;
                    self.put(path, Node { layer, inode })?;
                }
                Change::Remove(path) => self.remove(&path)?,
                Change::Whiteout(_) | Change::Opaque(_) => {}
            }
        }
        Ok(())
    }

    /// Add an empty directory for something to be mounted on. `layer` is a
    /// number above the image's own.
    pub fn mount_point(&mut self, path: &str, layer: usize) -> Result<()> {
        self.directory(&clean(path.as_bytes())?, layer)
    }

    fn directory(&mut self, path: &[u8], layer: usize) -> Result<()> {
        let mut at = path;
        while !at.is_empty() {
            let what = match self.get(at).map(|(_, inode)| &inode.kind) {
                None | Some(Kind::Dir) => {
                    at = parent(at);
                    continue;
                }
                Some(Kind::Symlink(to)) => format!("a link to {}", to.escape_ascii()),
                Some(_) => "a file".into(),
            };
            return Err(Error::Invalid(format!(
                "can't mount at {}: {} is {what} in the image",
                show(path),
                show(at)
            )));
        }
        self.make_dirs(path, layer)
    }

    /// Replace whatever is at `path`, which must be in real directories, with a
    /// file holding `text`.
    pub fn text_file(&mut self, path: &str, text: &'static str, layer: usize) -> Result<()> {
        let path = clean(path.as_bytes())?;
        self.directory(parent(&path), layer)?;
        self.remove(&path)?;
        self.put_new(path, layer, Inode::own(Kind::Text(text), 0o644))
    }

    /// Add an empty file if there is nothing at `path`.
    pub fn file_mount_point(&mut self, path: &str, layer: usize) -> Result<()> {
        if self.get(&clean(path.as_bytes())?).is_some() {
            return Ok(());
        }
        self.text_file(path, "", layer)
    }

    /// Replace whatever is at `path` with an empty directory.
    pub fn empty_dir(&mut self, path: &str, layer: usize) -> Result<()> {
        self.remove(path.as_bytes())?;
        self.put_new(path.into(), layer, Inode::own(Kind::Dir, 0o755))
    }

    /// Every path once, parents first: those that define a file, and those that
    /// are further names for one.
    pub fn finish(self) -> Finished {
        let mut first: HashMap<usize, Vec<u8>> = HashMap::new();
        let mut inodes: Vec<Option<Inode>> = self.inodes.into_iter().map(Some).collect();
        let mut files = Vec::new();
        let mut links = Vec::new();
        for (path, node) in self.nodes {
            match inodes[node.inode].take() {
                Some(inode) => {
                    if !inode.is_dir() {
                        first.insert(node.inode, path.clone());
                    }
                    files.push((path, inode));
                }
                None => links.push((path, first[&node.inode].clone())),
            }
        }
        Finished { files, links }
    }
}

pub(crate) struct Finished {
    pub files: Vec<(Vec<u8>, Inode)>,
    /// A path, and the one in `files` it is the same as.
    pub links: Vec<(Vec<u8>, Vec<u8>)>,
}
