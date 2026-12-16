#![cfg(target_os = "linux")]
//! Needs root, `mkfs.erofs`, `veritysetup`, and a kernel with EROFS and
//! dm-verity. Run with `NOOK_REAL_EROFS=1`.

use std::fs::{self, File};
use std::os::unix::fs::{FileExt, FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use nook_oci::{Layer, Limits, pack};
use tar::{Builder, EntryType, Header};

const BIG: usize = 5_000_000;

fn run(program: &str, args: &[&str]) -> Result<String, String> {
    let out = Command::new(program).args(args).output().unwrap();
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into());
    }
    Ok(String::from_utf8(out.stdout).unwrap())
}

struct Entry<'a> {
    path: &'a str,
    kind: EntryType,
    mode: u32,
    owner: (u64, u64),
    link: &'a str,
    data: &'a [u8],
}

const DIR: Entry = Entry {
    path: "",
    kind: EntryType::Directory,
    mode: 0o755,
    owner: (0, 0),
    link: "",
    data: b"",
};
const FILE: Entry = Entry {
    kind: EntryType::Regular,
    mode: 0o644,
    ..DIR
};

fn add(t: &mut Builder<Vec<u8>>, e: Entry) {
    let mut h = Header::new_gnu();
    h.set_entry_type(e.kind);
    h.set_mode(e.mode);
    h.set_uid(e.owner.0);
    h.set_gid(e.owner.1);
    h.set_mtime(1_700_000_000);
    h.set_size(e.data.len() as u64);
    if e.link.is_empty() {
        t.append_data(&mut h, e.path, e.data).unwrap();
    } else {
        t.append_link(&mut h, e.path, e.link).unwrap();
    }
}

fn layer(dir: &Path, name: &str, fill: impl FnOnce(&mut Builder<Vec<u8>>)) -> Layer {
    let mut t = Builder::new(Vec::new());
    fill(&mut t);
    let path = dir.join(name);
    fs::write(&path, t.into_inner().unwrap()).unwrap();
    let sum = run("sha256sum", &[path.to_str().unwrap()]).unwrap();
    Layer {
        path,
        diff_id: format!("sha256:{}", &sum[..64]).parse().unwrap(),
    }
}

/// Bytes that don't compress, so that damage to one shows up where expected.
fn noise(n: usize) -> Vec<u8> {
    let mut x = 1u64;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// An open verity device, mounted if `mount` worked.
struct Mounted {
    name: &'static str,
    at: PathBuf,
}

impl Mounted {
    fn open(name: &'static str, image: &Path, root_hash: &str, offset: u64, at: &Path) -> Self {
        let image = image.to_str().unwrap();
        let offset = format!("--hash-offset={offset}");
        run(
            "veritysetup",
            &["open", image, name, image, root_hash, &offset],
        )
        .unwrap();
        fs::create_dir_all(at).unwrap();
        Self {
            name,
            at: at.into(),
        }
    }

    fn mount(&self) -> Result<String, String> {
        let device = format!("/dev/mapper/{}", self.name);
        run(
            "mount",
            &[
                "-t",
                "erofs",
                "-o",
                "ro,nodev,nosuid",
                &device,
                self.at.to_str().unwrap(),
            ],
        )
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        let _ = run("umount", &[self.at.to_str().unwrap()]);
        let _ = run("veritysetup", &["close", self.name]);
    }
}

#[test]
fn the_kernel_mounts_and_verifies_a_packed_image() {
    if std::env::var_os("NOOK_REAL_EROFS").is_none() {
        eprintln!("skipped: NOOK_REAL_EROFS is not set");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let long = format!("usr/{}/{}", "d".repeat(150), "f".repeat(200));
    let big = noise(BIG);
    let layers = [
        layer(dir, "lower", |t| {
            add(
                t,
                Entry {
                    path: "usr/",
                    ..DIR
                },
            );
            add(
                t,
                Entry {
                    path: "gone",
                    data: b"x",
                    ..FILE
                },
            );
            add(
                t,
                Entry {
                    path: "usr/big",
                    data: &big,
                    owner: (65_534, 4_000_000),
                    ..FILE
                },
            );
            t.append_pax_extensions([(
                "SCHILY.xattr.security.capability",
                &b"\x01\0\0\x02\0\x04\0\0\0\0\0\0\0\0\0\0\0\0\0\0"[..],
            )])
            .unwrap();
            add(
                t,
                Entry {
                    path: "usr/ping",
                    mode: 0o4755,
                    data: b"ping",
                    ..FILE
                },
            );
            add(
                t,
                Entry {
                    path: "usr/pong",
                    kind: EntryType::Link,
                    link: "usr/ping",
                    ..DIR
                },
            );
            add(
                t,
                Entry {
                    path: "escape",
                    kind: EntryType::Symlink,
                    link: "/etc",
                    ..DIR
                },
            );
            add(
                t,
                Entry {
                    path: "null",
                    kind: EntryType::Char,
                    ..DIR
                },
            );
        }),
        layer(dir, "upper", |t| {
            add(
                t,
                Entry {
                    path: ".wh.gone",
                    ..FILE
                },
            );
            add(
                t,
                Entry {
                    path: &long,
                    data: b"long",
                    ..FILE
                },
            );
            add(
                t,
                Entry {
                    path: "tmp/",
                    mode: 0o1777,
                    ..DIR
                },
            );
        }),
    ];
    let image = dir.join("image");
    let packed = pack(&layers, &["/data/media"], &Limits::default(), &image).unwrap();

    let again = dir.join("again");
    assert_eq!(
        pack(&layers, &["/data/media"], &Limits::default(), &again).unwrap(),
        packed
    );
    assert!(fs::read(&image).unwrap() == fs::read(&again).unwrap());

    let root_hash = packed.root_hash.hex();
    let mounted = Mounted::open(
        "nook-pack",
        &image,
        &root_hash,
        packed.hash_offset,
        &dir.join("mnt"),
    );
    mounted.mount().unwrap();
    let at = |path: &str| mounted.at.join(path);
    assert!(fs::read(at("usr/big")).unwrap() == big);
    let meta = fs::metadata(at("usr/big")).unwrap();
    assert_eq!((meta.uid(), meta.gid()), (65_534, 4_000_000));
    assert_eq!(meta.mtime(), 1_700_000_000);
    assert_eq!(fs::read(at(&long)).unwrap(), b"long");
    let ping = fs::metadata(at("usr/ping")).unwrap();
    assert_eq!(ping.mode() & 0o7777, 0o4755);
    assert_eq!(ping.ino(), fs::metadata(at("usr/pong")).unwrap().ino());
    let caps = run("getcap", &[at("usr/ping").to_str().unwrap()]).unwrap();
    assert!(caps.contains("cap_net_bind_service=ep"), "{caps}");
    assert_eq!(fs::read_link(at("escape")).unwrap(), Path::new("/etc"));
    assert_eq!(fs::metadata(at("tmp")).unwrap().mode() & 0o7777, 0o1777);
    assert!(fs::metadata(at("data/media")).unwrap().is_dir());
    let mut names: Vec<_> = fs::read_dir(&mounted.at)
        .unwrap()
        .map(|e| e.unwrap())
        .inspect(|e| assert!(!e.file_type().unwrap().is_char_device()))
        .map(|e| e.file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        ["data", "dev", "escape", "etc", "proc", "sys", "tmp", "usr"]
    );
    drop(mounted);

    // One changed byte in the middle of `usr/big`.
    let file = File::options().read(true).write(true).open(&image).unwrap();
    let mut byte = [0];
    file.read_exact_at(&mut byte, BIG as u64 / 2).unwrap();
    file.write_all_at(&[byte[0] ^ 1], BIG as u64 / 2).unwrap();
    file.sync_all().unwrap();
    let damaged = Mounted::open(
        "nook-pack-damaged",
        &image,
        &root_hash,
        packed.hash_offset,
        &dir.join("damaged"),
    );
    damaged.mount().unwrap();
    fs::read(damaged.at.join("usr/big")).unwrap_err();
    assert_eq!(fs::read(damaged.at.join("usr/ping")).unwrap(), b"ping");
}

#[test]
fn a_bad_layer_leaves_nothing_behind() {
    if std::env::var_os("NOOK_REAL_EROFS").is_none() {
        eprintln!("skipped: NOOK_REAL_EROFS is not set");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut bad = layer(dir.path(), "layer", |t| add(t, Entry { path: "a", ..FILE }));
    bad.diff_id = format!("sha256:{}", "0".repeat(64)).parse().unwrap();
    let out = dir.path().join("image");
    let err = pack(&[bad], &[], &Limits::default(), &out).unwrap_err();
    assert!(err.to_string().contains("the contents of layer 1"), "{err}");
    assert!(!out.exists());
}
