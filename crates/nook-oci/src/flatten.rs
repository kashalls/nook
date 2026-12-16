use std::cell::Cell;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::net::Ipv4Addr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use flate2::bufread::MultiGzDecoder;
use ruzstd::decoding::errors::{FrameDecoderError, ReadFrameHeaderError};
use ruzstd::decoding::{BlockDecodingStrategy, FrameDecoder};
use tar::{Archive, Builder, Entry, EntryType, Header};

use crate::digest::Hashing;
use crate::tree::{Change, Finished, Inode, Kind, Tree, clean};
use crate::{Accounts, Digest, Error, Result};

/// The tar crate reads names and extended attributes into memory whole, with no
/// limit of its own. This is how much it may read to get to the next entry.
const MAX_HEADERS: u64 = 1 << 20;
/// How much of an image's `/etc/passwd` and `/etc/group` is read.
const MAX_ACCOUNTS: u64 = 1 << 20;
/// The kernel's own filesystems, mounted over whatever the image has here.
const KERNEL_DIRS: [&str; 3] = ["dev", "proc", "sys"];
/// The host's address on every container's network, where its resolver answers.
pub const GATEWAY: Ipv4Addr = Ipv4Addr::new(198, 18, 255, 254);
/// What programs need to look names up.
const FILES: [(&str, &str); 2] = [
    ("/etc/resolv.conf", "nameserver 198.18.255.254\n"),
    ("/etc/hosts", "127.0.0.1 localhost\n::1 localhost\n"),
];

/// A downloaded layer, and the digest of its contents once decompressed.
pub struct Layer {
    pub path: PathBuf,
    pub diff_id: Digest,
}

pub struct Limits {
    /// Bytes in all layers together, decompressed.
    pub bytes: u64,
    /// Roughly how much memory the list of files may take.
    pub memory: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            bytes: 64 << 30,
            memory: 512 << 20,
        }
    }
}

/// A zstd stream of any number of frames, some of which hold no data.
struct Zstd<R> {
    source: R,
    frame: FrameDecoder,
    in_frame: bool,
}

impl<R: BufRead> Read for Zstd<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.in_frame {
                while self.frame.can_collect() == 0 && !self.frame.is_finished() {
                    self.frame
                        .decode_blocks(&mut self.source, BlockDecodingStrategy::UptoBlocks(1))
                        .map_err(io::Error::other)?;
                }
                let n = self.frame.read(buf)?;
                if n > 0 {
                    return Ok(n);
                }
                self.in_frame = false;
            }
            if self.source.fill_buf()?.is_empty() {
                return Ok(0);
            }
            match self.frame.init(&mut self.source) {
                Ok(()) => self.in_frame = true,
                Err(FrameDecoderError::ReadFrameHeaderError(ReadFrameHeaderError::SkipFrame {
                    length,
                    ..
                })) => {
                    let length = u64::from(length);
                    if io::copy(&mut (&mut self.source).take(length), &mut io::sink())? != length {
                        return Err(io::ErrorKind::UnexpectedEof.into());
                    }
                }
                Err(e) => return Err(io::Error::other(e)),
            }
        }
    }
}

/// Goes by the first bytes, since registries get media types wrong.
fn decompress(file: File) -> io::Result<Box<dyn Read>> {
    let mut file = BufReader::with_capacity(128 << 10, file);
    Ok(match file.fill_buf()? {
        [0x1f, 0x8b, ..] => Box::new(MultiGzDecoder::new(file)),
        [0x28, 0xb5, 0x2f, 0xfd, ..] | [0x50..=0x5f, 0x2a, 0x4d, 0x18, ..] => Box::new(Zstd {
            source: file,
            frame: FrameDecoder::new(),
            in_frame: false,
        }),
        _ => Box::new(file),
    })
}

/// Fails once `left` has run out.
struct Budget<R> {
    inner: R,
    left: Rc<Cell<u64>>,
}

impl<R: Read> Read for Budget<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        let left = self.left.get().checked_sub(n as u64);
        self.left
            .set(left.ok_or_else(|| io::Error::other("an entry's headers are too big"))?);
        Ok(n)
    }
}

type Source = Budget<Hashing<Box<dyn Read>>>;

/// Call `visit` for each entry, in order, with its number. Returns the digest
/// and size of the whole decompressed layer.
fn walk(
    layer: &Layer,
    limit: u64,
    mut visit: impl FnMut(usize, &mut Entry<'_, Source>) -> Result<()>,
) -> Result<(Digest, u64)> {
    let err = |e| Error::Io(format!("layer {}", layer.diff_id), e);
    let left = Rc::new(Cell::new(MAX_HEADERS));
    let mut archive = Archive::new(Budget {
        inner: Hashing::new(
            File::open(&layer.path).and_then(decompress).map_err(err)?,
            limit,
        ),
        left: left.clone(),
    });
    for (n, entry) in archive.entries().map_err(err)?.enumerate() {
        let mut entry = entry.map_err(err)?;
        left.set(u64::MAX);
        visit(n, &mut entry)?;
        // Read the rest here, so that it doesn't count towards the next headers.
        io::copy(&mut entry, &mut io::sink()).map_err(err)?;
        left.set(MAX_HEADERS);
    }
    left.set(u64::MAX);
    let mut rest = archive.into_inner();
    io::copy(&mut rest, &mut io::sink()).map_err(err)?;
    Ok(rest.inner.finish())
}

fn whiteout(path: &[u8]) -> Result<Option<Change>> {
    let at = path.iter().rposition(|b| *b == b'/').map_or(0, |i| i + 1);
    let (dir, name) = path.split_at(at);
    let Some(hidden) = name.strip_prefix(b".wh.") else {
        return Ok(None);
    };
    if hidden == b".wh..opq" {
        return Ok(Some(Change::Opaque(clean(dir)?)));
    }
    if matches!(hidden, b"" | b"." | b"..") {
        return Err(Error::Invalid(format!(
            "{} hides nothing",
            path.escape_ascii()
        )));
    }
    Ok(Some(Change::Whiteout([dir, hidden].concat())))
}

/// What `entry` does to the tree, or nothing if it isn't about a file.
fn change(layer: usize, n: usize, entry: &mut Entry<'_, Source>) -> Result<Option<Change>> {
    if entry.header().entry_type() == EntryType::XGlobalHeader {
        return Ok(None);
    }
    let path = clean(&entry.path_bytes())?;
    if let Some(w) = whiteout(&path)? {
        return Ok(Some(w));
    }
    let invalid = |why: String| Error::Invalid(format!("/{}: {why}", path.escape_ascii()));
    let io = |e: io::Error| invalid(e.to_string());

    let mut xattrs = Vec::new();
    if let Some(pax) = entry.pax_extensions().map_err(io)? {
        for item in pax {
            let item = item.map_err(io)?;
            let Ok(key) = item.key() else { continue };
            if key.starts_with("GNU.sparse.") {
                return Err(invalid("is a sparse file of a kind Nook can't read".into()));
            }
            // Others are the business of the host the image was built on.
            if let Some(name) = key.strip_prefix("SCHILY.xattr.")
                && (name == "security.capability" || name.starts_with("user."))
            {
                xattrs.push((key.to_string(), item.value_bytes().to_vec()));
            }
        }
    }

    let header = entry.header();
    let target = || {
        entry
            .link_name_bytes()
            .filter(|t| !t.is_empty() && !t.contains(&0))
            .ok_or_else(|| invalid("is a link to nothing".into()))
    };
    let kind = match header.entry_type() {
        EntryType::Link => return Ok(Some(Change::Link(path.clone(), clean(&target()?)?))),
        // The runtime provides /dev; an image has no say in which devices exist.
        EntryType::Char | EntryType::Block => return Ok(Some(Change::Remove(path))),
        EntryType::Directory => Kind::Dir,
        EntryType::Symlink => {
            let target = target()?.into_owned();
            if target.len() > 4095 {
                return Err(invalid("is a link to too long a path".into()));
            }
            Kind::Symlink(target)
        }
        EntryType::Fifo => Kind::Fifo,
        EntryType::Regular | EntryType::Continuous | EntryType::GNUSparse => Kind::File {
            layer,
            entry: n,
            size: entry.size(),
        },
        t => return Err(invalid(format!("is of unknown type {:?}", t.as_byte()))),
    };
    let id = |what: &str, id: io::Result<u64>| {
        u32::try_from(id.map_err(io)?).map_err(|_| invalid(format!("has too large a {what}")))
    };
    Ok(Some(Change::Add(
        path.clone(),
        Inode {
            kind,
            mode: header.mode().map_err(io)? & 0o7777,
            uid: id("uid", header.uid())?,
            gid: id("gid", header.gid())?,
            mtime: header.mtime().map_err(io)?,
            xattrs,
        },
    )))
}

fn merge(layers: &[Layer], mounts: &[&str], limits: &Limits) -> Result<Finished> {
    let mut tree = Tree::new(limits.memory);
    let mut left = limits.bytes;
    for (i, layer) in layers.iter().enumerate() {
        let mut changes = Vec::new();
        let mut memory = 0;
        let (digest, size) = walk(layer, left, |n, entry| {
            if let Some(c) = change(i, n, entry)? {
                memory += c.bytes();
                if memory > limits.memory {
                    return Err(Error::TooBig(
                        "a layer's list of files".into(),
                        limits.memory as u64,
                    ));
                }
                changes.push(c);
            }
            let size = entry.size();
            let read = io::copy(entry, &mut io::sink())
                .map_err(|e| Error::Io(format!("layer {}", layer.diff_id), e))?;
            if read != size {
                return Err(Error::Invalid(format!(
                    "layer {} is cut short",
                    layer.diff_id
                )));
            }
            Ok(())
        })?;
        if digest != layer.diff_id {
            return Err(Error::Mismatch {
                what: format!("the contents of layer {}", i + 1),
                want: layer.diff_id.to_string(),
                got: digest.to_string(),
            });
        }
        left -= size;
        tree.apply(i, changes)?;
    }
    for dir in KERNEL_DIRS {
        tree.empty_dir(dir, layers.len())?;
    }
    for (path, text) in FILES {
        tree.text_file(path, text, layers.len())?;
    }
    for path in ["/etc/passwd", "/etc/group"] {
        tree.file_mount_point(path, layers.len())?;
    }
    for path in mounts.iter().chain(&["/tmp"]) {
        tree.mount_point(path, layers.len())?;
    }
    Ok(tree.finish())
}

struct Output<W: Write>(Builder<W>);

impl<W: Write> Output<W> {
    fn add(&mut self, path: &[u8], inode: &Inode, data: impl Read) -> io::Result<()> {
        if !inode.xattrs.is_empty() {
            self.0
                .append_pax_extensions(inode.xattrs.iter().map(|(k, v)| (k.as_str(), &v[..])))?;
        }
        let mut h = Header::new_gnu();
        h.set_mode(inode.mode);
        h.set_uid(inode.uid.into());
        h.set_gid(inode.gid.into());
        h.set_mtime(inode.mtime);
        h.set_size(0);
        let path = if path.is_empty() { b"./" } else { path };
        let path = Path::new(OsStr::from_bytes(path));
        match &inode.kind {
            Kind::Symlink(target) => {
                h.set_entry_type(EntryType::Symlink);
                return self
                    .0
                    .append_link(&mut h, path, Path::new(OsStr::from_bytes(target)));
            }
            Kind::Dir => h.set_entry_type(EntryType::Directory),
            Kind::Fifo => h.set_entry_type(EntryType::Fifo),
            Kind::File { size, .. } => {
                h.set_entry_type(EntryType::Regular);
                h.set_size(*size);
            }
            Kind::Text(text) => {
                h.set_entry_type(EntryType::Regular);
                h.set_size(text.len() as u64);
            }
        }
        self.0.append_data(&mut h, path, data)
    }
}

/// Merge `layers`, lowest first, into one tar archive without whiteouts, with a
/// directory at `/tmp` and each of `mounts`, [`FILES`], and an `/etc/passwd` and
/// `/etc/group`, empty if it has none. The same input always gives the same bytes.
/// Nothing is written to `out` until every layer has been read once and matches
/// its digest.
pub fn flatten(
    layers: &[Layer],
    mounts: &[&str],
    limits: &Limits,
    out: impl Write,
) -> Result<Accounts> {
    let Finished { files, links } = merge(layers, mounts, limits)?;
    let mut accounts = Accounts::default();
    let stored_as = |path: &[u8]| {
        let link = links.iter().find(|(name, _)| name == path);
        link.map_or(path, |(_, target)| target).to_vec()
    };
    let (passwd, group) = (stored_as(b"etc/passwd"), stored_as(b"etc/group"));
    let err = |e| Error::Io("writing the merged image".into(), e);
    let mut out = Output(Builder::new(BufWriter::with_capacity(128 << 10, out)));
    let mut data = HashMap::new();
    for (path, inode) in files {
        match inode.kind {
            Kind::File { layer, entry, .. } => {
                data.insert((layer, entry), (path, inode));
            }
            Kind::Text(text) => out.add(&path, &inode, text.as_bytes()).map_err(err)?,
            _ => out.add(&path, &inode, io::empty()).map_err(err)?,
        }
    }
    for (i, layer) in layers.iter().enumerate() {
        walk(layer, limits.bytes, |n, entry| match data.remove(&(i, n)) {
            Some((path, inode)) => {
                let mut start = Vec::new();
                if path == passwd || path == group {
                    (&mut *entry)
                        .take(MAX_ACCOUNTS)
                        .read_to_end(&mut start)
                        .map_err(err)?;
                }
                out.add(&path, &inode, (&start[..]).chain(entry))
                    .map_err(err)?;
                if path == passwd {
                    accounts.passwd.clone_from(&start);
                }
                if path == group {
                    accounts.group = start;
                }
                Ok(())
            }
            None => Ok(()),
        })?;
    }
    for (path, target) in links {
        let mut h = Header::new_gnu();
        h.set_entry_type(EntryType::Link);
        h.set_mode(0o644);
        h.set_uid(0);
        h.set_gid(0);
        h.set_mtime(0);
        h.set_size(0);
        let [path, target] = [&path, &target].map(|p| Path::new(OsStr::from_bytes(p)));
        out.0.append_link(&mut h, path, target).map_err(err)?;
    }
    out.0
        .into_inner()
        .and_then(|mut w| w.flush())
        .map_err(err)?;
    Ok(accounts)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    type Tar = Builder<Vec<u8>>;

    fn header(kind: EntryType, size: usize) -> Header {
        let mut h = Header::new_gnu();
        h.set_entry_type(kind);
        h.set_mode(0o644);
        h.set_uid(0);
        h.set_gid(0);
        h.set_mtime(0);
        h.set_size(size as u64);
        h
    }

    /// Entries named as given: the tar crate won't write `..` or absolute paths.
    fn raw(t: &mut Tar, kind: EntryType, name: &str, link: &str, data: &[u8]) {
        let mut h = header(kind, data.len());
        let old = h.as_old_mut();
        old.name[..name.len()].copy_from_slice(name.as_bytes());
        old.linkname[..link.len()].copy_from_slice(link.as_bytes());
        h.set_cksum();
        t.append(&h, data).unwrap();
    }

    fn file(t: &mut Tar, name: &str, data: &str) {
        raw(t, EntryType::Regular, name, "", data.as_bytes());
    }

    fn dir(t: &mut Tar, name: &str) {
        raw(t, EntryType::Directory, name, "", b"");
    }

    fn tar(fill: impl FnOnce(&mut Tar)) -> Vec<u8> {
        let mut t = Builder::new(Vec::new());
        fill(&mut t);
        t.into_inner().unwrap()
    }

    fn flatten_stored(layers: &[(Vec<u8>, Digest)], limits: &Limits) -> Result<Vec<u8>> {
        let dir = tempfile::tempdir().unwrap();
        let layers: Vec<_> = layers
            .iter()
            .enumerate()
            .map(|(i, (data, diff_id))| {
                let path = dir.path().join(i.to_string());
                fs::write(&path, data).unwrap();
                Layer {
                    path,
                    diff_id: diff_id.clone(),
                }
            })
            .collect();
        let mut out = Vec::new();
        flatten(&layers, &[], limits, &mut out).inspect_err(|_| assert!(out.is_empty()))?;
        Ok(out)
    }

    fn flat(layers: &[Vec<u8>]) -> Result<Vec<u8>> {
        let layers: Vec<_> = layers.iter().map(|l| (l.clone(), Digest::of(l))).collect();
        flatten_stored(&layers, &Limits::default())
    }

    /// Each path with what it is: a directory, a file's contents or a link.
    fn list(tar: &[u8]) -> Vec<String> {
        Archive::new(tar)
            .entries()
            .unwrap()
            .map(|e| {
                let mut e = e.unwrap();
                let path = String::from_utf8(e.path_bytes().into_owned()).unwrap();
                let link = e
                    .link_name_bytes()
                    .map(|l| String::from_utf8(l.into_owned()).unwrap())
                    .unwrap_or_default();
                match e.header().entry_type() {
                    EntryType::Directory => format!("{}/", path.trim_end_matches('/')),
                    EntryType::Symlink => format!("{path} -> {link}"),
                    EntryType::Link => format!("{path} = {link}"),
                    _ => {
                        let mut data = String::new();
                        e.read_to_string(&mut data).unwrap();
                        format!("{path}: {data}")
                    }
                }
            })
            .collect()
    }

    /// Without what every image gets.
    fn own(tar: &[u8]) -> Vec<String> {
        let mut all = list(tar);
        all.retain(|e| {
            !["dev/", "proc/", "sys/", "tmp/"].contains(&&e[..])
                && !e.starts_with("etc/hosts: 127.")
                && !e.starts_with("etc/resolv.conf: ")
                && !["etc/group: ", "etc/passwd: "].contains(&&e[..])
        });
        if !all.iter().any(|e| e.starts_with("etc/") && e.len() > 4) {
            all.retain(|e| e != "etc/");
        }
        all
    }

    fn merged(layers: &[Vec<u8>]) -> Vec<String> {
        own(&flat(layers).unwrap())
    }

    fn with_mounts(layer: &[u8], mounts: &[&str]) -> Result<(Vec<String>, Accounts)> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layer");
        fs::write(&path, layer).unwrap();
        let diff_id = Digest::of(layer);
        let mut out = Vec::new();
        let layers = [Layer { path, diff_id }];
        let accounts = flatten(&layers, mounts, &Limits::default(), &mut out)?;
        Ok((list(&out), accounts))
    }

    fn refused(layers: &[Vec<u8>], why: &str) {
        let err = flat(layers).unwrap_err().to_string();
        assert!(err.contains(why), "{err:?} doesn't say {why:?}");
    }

    #[test]
    fn upper_layers_win() {
        let lower = tar(|t| {
            dir(t, "etc/");
            file(t, "etc/a", "lower");
            file(t, "etc/b", "kept");
            file(t, "was-file", "x");
            file(t, "was-dir/x", "x");
        });
        let upper = tar(|t| {
            file(t, "./etc/a", "upper");
            file(t, "was-file/y", "y");
            file(t, "was-dir", "z");
        });
        assert_eq!(
            merged(&[lower, upper]),
            [
                "./",
                "etc/",
                "was-file/",
                "etc/b: kept",
                "etc/a: upper",
                "was-file/y: y",
                "was-dir: z"
            ]
        );
    }

    #[test]
    fn whiteouts_hide_only_lower_layers() {
        let lower = tar(|t| {
            file(t, "a/one", "1");
            file(t, "a/two", "2");
            file(t, "b/one", "1");
            file(t, "b/sub/two", "2");
            file(t, "b-side", "kept");
        });
        let upper = tar(|t| {
            file(t, "b/new", "n");
            file(t, "b/.wh..wh..opq", "");
            file(t, "a/.wh.one", "");
            file(t, "a/.wh.missing", "");
        });
        assert_eq!(
            merged(&[lower.clone(), upper]),
            ["./", "a/", "b/", "a/two: 2", "b-side: kept", "b/new: n"]
        );
        let hide = tar(|t| file(t, ".wh.b", ""));
        assert_eq!(
            merged(&[lower, hide]),
            ["./", "a/", "a/one: 1", "a/two: 2", "b-side: kept"]
        );
        for name in [".wh.", ".wh..", "a/.wh..."] {
            refused(&[tar(|t| file(t, name, ""))], "hides nothing");
        }
    }

    #[test]
    fn hard_links_keep_the_contents_they_were_made_with() {
        let lower = tar(|t| {
            file(t, "z", "old");
            raw(t, EntryType::Link, "a", "z", b"");
            raw(t, EntryType::Link, "b", "/z", b"");
        });
        let upper = tar(|t| file(t, "z", "new"));
        assert_eq!(merged(&[lower, upper]), ["./", "a: old", "z: new", "b = a"]);
        for target in ["missing", "dir", "../../etc/shadow"] {
            let t = tar(|t| {
                dir(t, "dir/");
                raw(t, EntryType::Link, "l", target, b"");
            });
            assert!(flat(&[t]).is_err(), "{target}");
        }
    }

    #[test]
    fn symlinks_are_never_followed() {
        let link = |t: &mut Tar| raw(t, EntryType::Symlink, "d", "/etc", b"");
        let same_layer = tar(|t| {
            link(t);
            file(t, "d/passwd", "evil");
        });
        refused(&[same_layer], "as a directory and as something else");
        let upper = tar(|t| file(t, "d/passwd", "evil"));
        assert_eq!(merged(&[tar(link), upper]), ["./", "d/", "d/passwd: evil"]);
        assert_eq!(merged(&[tar(link)]), ["./", "d -> /etc"]);
    }

    #[test]
    fn paths_stay_inside_the_image() {
        for name in ["../x", "a/../../x", "a/.."] {
            refused(&[tar(|t| file(t, name, "x"))], "..");
        }
        assert_eq!(
            merged(&[tar(|t| file(t, "//etc/./x", "x"))]),
            ["./", "etc/", "etc/x: x"]
        );
        refused(&[tar(|t| file(t, "/", "x"))], "replaces the root");
    }

    #[test]
    fn devices_are_left_out_but_still_replace() {
        let lower = tar(|t| file(t, "dev/null", "x"));
        let upper = tar(|t| raw(t, EntryType::Char, "dev/null", "", b""));
        assert_eq!(merged(&[lower, upper]), ["./"]);
    }

    #[test]
    fn mount_points_are_added_but_never_through_links() {
        let layer = tar(|t| {
            file(t, "srv/kept", "x");
            raw(t, EntryType::Symlink, "run", "/host", b"");
            raw(t, EntryType::Symlink, "dev", "/host", b"");
            file(t, "proc/fake", "x");
        });
        let (files, _) = with_mounts(&layer, &["/srv", "/config/a", "/config"]).unwrap();
        assert_eq!(
            files,
            [
                "./",
                "config/",
                "config/a/",
                "dev/",
                "etc/",
                "etc/group: ",
                "etc/hosts: 127.0.0.1 localhost\n::1 localhost\n",
                "etc/passwd: ",
                "etc/resolv.conf: nameserver 198.18.255.254\n",
                "proc/",
                "run -> /host",
                "srv/",
                "sys/",
                "tmp/",
                "srv/kept: x"
            ]
        );
        for (mount, why) in [
            ("/run/x", "can't mount at /run/x: /run is a link to /host"),
            ("/run", "/run is a link"),
            ("/srv/kept", "/srv/kept is a file"),
            ("/srv/kept/x", "/srv/kept is a file"),
            ("/srv/../x", ".."),
        ] {
            let err = with_mounts(&layer, &[mount]).unwrap_err().to_string();
            assert!(err.contains(why), "{err}");
        }
    }

    #[test]
    fn name_lookups_are_the_hosts_business() {
        let resolv = format!("etc/resolv.conf: nameserver {GATEWAY}\n");
        let theirs = tar(|t| {
            raw(t, EntryType::Symlink, "etc/resolv.conf", "/host", b"");
            file(t, "etc/kept", "x");
            raw(t, EntryType::Link, "etc/hosts", "etc/kept", b"");
        });
        let (files, _) = with_mounts(&theirs, &[]).unwrap();
        assert!(files.contains(&resolv), "{files:?}");
        assert!(files.contains(&"etc/kept: x".into()), "{files:?}");
        let linked = tar(|t| raw(t, EntryType::Symlink, "etc", "/host", b""));
        let err = with_mounts(&linked, &[]).unwrap_err().to_string();
        assert!(err.contains("/etc is a link to /host"), "{err}");
    }

    #[test]
    fn accounts_come_from_the_image() {
        let passwd = "app:x:1000:1000::/:/bin/sh\n";
        let layer = tar(|t| {
            file(t, "etc/group", "app:x:1000:\n");
            file(t, "etc/passwd", passwd);
            raw(t, EntryType::Link, "a", "etc/passwd", b"");
        });
        let (files, accounts) = with_mounts(&layer, &[]).unwrap();
        assert!(files.contains(&format!("a: {passwd}")), "{files:?}");
        assert_eq!(accounts.user("app:app").unwrap().uid, 1000);
        let elsewhere = tar(|t| raw(t, EntryType::Symlink, "etc/passwd", "/host", b""));
        let (_, accounts) = with_mounts(&elsewhere, &[]).unwrap();
        assert!(accounts.user("root").is_err());
    }

    #[test]
    fn metadata_survives() {
        let long = "d/".repeat(90) + &"n".repeat(200);
        let layer = tar(|t| {
            t.append_pax_extensions([
                ("SCHILY.xattr.security.capability", &b"\x01\x00"[..]),
                ("SCHILY.xattr.trusted.overlay.opaque", b"y"),
            ])
            .unwrap();
            let mut h = header(EntryType::Regular, 1);
            h.set_mode(0o104755);
            h.set_uid(3_000_000);
            h.set_gid(7);
            h.set_mtime(1234);
            t.append_data(&mut h, "ping", &b"p"[..]).unwrap();
            t.append_data(&mut header(EntryType::Regular, 0), &long, io::empty())
                .unwrap();
        });
        let out = flat(&[layer]).unwrap();
        let mut archive = Archive::new(&out[..]);
        let mut paths = Vec::new();
        for e in archive.entries().unwrap() {
            let mut e = e.unwrap();
            paths.push(String::from_utf8(e.path_bytes().into_owned()).unwrap());
            if e.path_bytes()[..] != *b"ping" {
                continue;
            }
            let h = e.header();
            assert_eq!(h.mode().unwrap(), 0o4755);
            assert_eq!((h.uid().unwrap(), h.gid().unwrap()), (3_000_000, 7));
            assert_eq!(h.mtime().unwrap(), 1234);
            let xattrs: Vec<_> = e
                .pax_extensions()
                .unwrap()
                .unwrap()
                .map(|x| x.map(|x| (x.key().unwrap().to_string(), x.value_bytes().to_vec())))
                .collect::<io::Result<_>>()
                .unwrap();
            assert_eq!(
                xattrs,
                [(
                    "SCHILY.xattr.security.capability".to_string(),
                    b"\x01\x00".to_vec()
                )]
            );
        }
        assert!(paths.contains(&long));
    }

    #[test]
    fn reads_gzip_and_zstd_in_several_pieces() {
        let plain = tar(|t| file(t, "a", "data"));
        let (one, two) = plain.split_at(700);
        let gzip = |d: &[u8]| {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            e.write_all(d).unwrap();
            e.finish().unwrap()
        };
        let zstd = |d: &[u8]| {
            let level = ruzstd::encoding::CompressionLevel::Fastest;
            ruzstd::encoding::compress_to_vec(d, level)
        };
        // A frame for other programs, as zstd:chunked images end with.
        let skip = [&[0x50, 0x2a, 0x4d, 0x18, 3, 0, 0, 0][..], b"abc"].concat();
        for packed in [
            plain.clone(),
            [gzip(one), gzip(two)].concat(),
            [skip.clone(), zstd(one), zstd(two), skip].concat(),
        ] {
            let out = flatten_stored(&[(packed, Digest::of(&plain))], &Limits::default());
            assert_eq!(own(&out.unwrap()), ["./", "a: data"]);
        }
    }

    #[test]
    fn a_changed_or_truncated_layer_writes_nothing() {
        let layer = tar(|t| file(t, "a", "data"));
        let digest = Digest::of(&layer);
        let mut trailing = layer.clone();
        trailing.push(0);
        for data in [
            trailing,
            layer[..514].to_vec(),
            tar(|t| file(t, "a", "evil")),
        ] {
            let out = flatten_stored(&[(data, digest.clone())], &Limits::default());
            assert!(out.is_err());
        }
    }

    #[test]
    fn limits_stop_bombs() {
        let limited = |layer: Vec<u8>, limits: Limits| {
            let digest = Digest::of(&layer);
            flatten_stored(&[(layer, digest)], &limits)
                .unwrap_err()
                .to_string()
        };
        let zeros = tar(|t| file(t, "a", &"0".repeat(100_000)));
        let small = Limits {
            bytes: 50_000,
            ..Limits::default()
        };
        assert!(limited(zeros, small).contains("more than 50000 bytes"));

        let name = vec![b'n'; 2 * MAX_HEADERS as usize];
        let long_name = tar(|t| raw(t, EntryType::GNULongName, "x", "", &name));
        assert!(limited(long_name, Limits::default()).contains("headers are too big"));

        // Few entries, but each implies a thousand directories.
        let deep = tar(|t| {
            for i in 0..10 {
                let path = format!("{i}/{}x", "d/".repeat(1000));
                t.append_data(&mut header(EntryType::Regular, 0), path, io::empty())
                    .unwrap();
            }
        });
        let little = Limits {
            memory: 1 << 20,
            ..Limits::default()
        };
        assert!(limited(deep, little).contains("the image's list of files"));
    }
}
