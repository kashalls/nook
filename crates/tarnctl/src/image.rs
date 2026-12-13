//! `tarnctl image prepare`: give a Tarn OS image the keys of the host it becomes.
//!
//! The keys go onto the image's EFI System Partition because it is the only
//! writable partition before first boot: the root partition is created then. A
//! unit in the image seals them into encrypted credentials and removes them.

use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{Context as _, bail};

/// Where the keys go on the ESP; the first-boot unit looks here.
pub const DIR: &str = "tarn/provision";

/// The files of a `tarnctl pki init` directory to copy, and the credential
/// names they get on the host.
const FILES: [(&str, &str); 3] = [
    ("ca.pem", "tarn.ca.pem"),
    ("server.pem", "tarn.server.pem"),
    ("server-key.pem", "tarn.server-key.pem"),
];

/// C12A7328-F81F-11D2-BA4B-00A0C93EC93B as stored in a GPT entry.
const ESP_TYPE: [u8; 16] = [
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
];

fn u32_at(b: &[u8], i: usize) -> u32 {
    u32::from_le_bytes(b[i..i + 4].try_into().unwrap())
}

fn u64_at(b: &[u8], i: usize) -> u64 {
    u64::from_le_bytes(b[i..i + 8].try_into().unwrap())
}

/// The byte offset and length of the first ESP in a GPT disk.
fn find_esp(disk: &mut (impl Read + Seek)) -> anyhow::Result<(u64, u64)> {
    for sector in [512u64, 4096] {
        let mut h = [0u8; 92];
        disk.seek(SeekFrom::Start(sector))?;
        if disk.read_exact(&mut h).is_err() || &h[..8] != b"EFI PART" {
            continue;
        }
        let (lba, count, size) = (u64_at(&h, 72), u32_at(&h, 80), u32_at(&h, 84));
        if !(128..=4096).contains(&size) || count > 1024 {
            bail!("the partition table header looks corrupt");
        }
        let mut entries = vec![0u8; count as usize * size as usize];
        disk.seek(SeekFrom::Start(lba * sector))?;
        disk.read_exact(&mut entries)?;
        for e in entries.chunks(size as usize) {
            if e[..16] == ESP_TYPE {
                let (first, last) = (u64_at(e, 32), u64_at(e, 40));
                if last < first {
                    bail!("the EFI System Partition's entry looks corrupt");
                }
                return Ok((first * sector, (last - first + 1) * sector));
            }
        }
        bail!("no EFI System Partition: is this a Tarn OS image?");
    }
    bail!("no GPT partition table: is this a Tarn OS image?")
}

/// One partition of a disk, as a disk of its own.
struct Slice<D> {
    disk: D,
    start: u64,
    len: u64,
    pos: u64,
}

impl<D: Seek> Slice<D> {
    fn new(mut disk: D, start: u64, len: u64) -> io::Result<Self> {
        disk.seek(SeekFrom::Start(start))?;
        Ok(Self {
            disk,
            start,
            len,
            pos: 0,
        })
    }

    fn room(&self, want: usize) -> usize {
        usize::try_from(self.len.saturating_sub(self.pos)).map_or(want, |left| want.min(left))
    }
}

impl<D: Read + Seek> Read for Slice<D> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.room(buf.len());
        let n = self.disk.read(&mut buf[..n])?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl<D: Write + Seek> Write for Slice<D> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.room(buf.len());
        if n == 0 && !buf.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "past the end of the partition",
            ));
        }
        let n = self.disk.write(&buf[..n])?;
        self.pos += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.disk.flush()
    }
}

impl<D: Seek> Seek for Slice<D> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let pos = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        }
        .filter(|p| *p <= self.len)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek outside the partition"))?;
        self.disk.seek(SeekFrom::Start(self.start + pos))?;
        self.pos = pos;
        Ok(pos)
    }
}

/// Write the keys from `pki` into the image or disk at `image`. Returns the
/// names the host's certificate is valid for.
pub fn prepare(image: &Path, pki: &Path) -> anyhow::Result<Vec<String>> {
    let mut files = Vec::new();
    for (src, name) in FILES {
        let path = pki.join(src);
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        files.push((name, text));
    }
    let names = tarn_api::pki::check_server(&files[0].1, &files[1].1, &files[2].1)
        .map_err(anyhow::Error::msg)
        .with_context(|| format!("checking the keys in {}", pki.display()))?;

    let mut disk = OpenOptions::new()
        .read(true)
        .write(true)
        .open(image)
        .with_context(|| format!("opening {}", image.display()))?;
    let (start, len) = find_esp(&mut disk)?;
    let esp = fatfs::FileSystem::new(Slice::new(&mut disk, start, len)?, fatfs::FsOptions::new())
        .context("reading the EFI System Partition")?;
    {
        let mut dir = esp.root_dir();
        for part in DIR.split('/') {
            dir = dir.create_dir(part)?;
        }
        for (name, text) in &files {
            let mut f = dir.create_file(name)?;
            f.truncate()?;
            f.write_all(text.as_bytes())?;
            f.flush()?;
        }
    }
    esp.unmount()?;
    disk.sync_all()?;
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ESP_START: u64 = 1 << 20;
    const ESP_LEN: u64 = 64 << 20;

    /// A disk with a GPT holding one partition of type `kind`, FAT-formatted.
    fn disk(kind: [u8; 16]) -> tempfile::NamedTempFile {
        let f = tempfile::NamedTempFile::new().unwrap();
        f.as_file()
            .set_len(ESP_START + ESP_LEN + (1 << 20))
            .unwrap();
        let mut h = [0u8; 92];
        h[..8].copy_from_slice(b"EFI PART");
        h[72..80].copy_from_slice(&2u64.to_le_bytes());
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        let mut e = [0u8; 128];
        e[..16].copy_from_slice(&kind);
        e[32..40].copy_from_slice(&(ESP_START / 512).to_le_bytes());
        e[40..48].copy_from_slice(&((ESP_START + ESP_LEN) / 512 - 1).to_le_bytes());
        let mut w = f.as_file();
        w.seek(SeekFrom::Start(512)).unwrap();
        w.write_all(&h).unwrap();
        w.seek(SeekFrom::Start(1024)).unwrap();
        w.write_all(&e).unwrap();
        let part = Slice::new(f.reopen().unwrap(), ESP_START, ESP_LEN).unwrap();
        fatfs::format_volume(part, fatfs::FormatVolumeOptions::new()).unwrap();
        f
    }

    fn pki(dir: &Path, names: &[&str]) -> tarn_api::pki::Bundle {
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        let b = tarn_api::pki::generate(&names, "admin", 30, 30).unwrap();
        fs::write(dir.join("ca.pem"), &b.ca.cert).unwrap();
        fs::write(dir.join("ca-key.pem"), &b.ca.key).unwrap();
        fs::write(dir.join("server.pem"), &b.server.cert).unwrap();
        fs::write(dir.join("server-key.pem"), &b.server.key).unwrap();
        b
    }

    fn esp_files(image: &Path) -> Vec<(String, String)> {
        let part = Slice::new(fs::File::open(image).unwrap(), ESP_START, ESP_LEN).unwrap();
        let esp = fatfs::FileSystem::new(ReadOnly(part), fatfs::FsOptions::new()).unwrap();
        let dir = esp.root_dir().open_dir(DIR).unwrap();
        let mut out: Vec<(String, String)> = dir
            .iter()
            .map(Result::unwrap)
            .filter(|e| e.is_file())
            .map(|e| {
                let mut s = String::new();
                e.to_file().read_to_string(&mut s).unwrap();
                (e.file_name(), s)
            })
            .collect();
        out.sort();
        out
    }

    /// fatfs wants a writable disk even to read.
    struct ReadOnly<D>(D);
    impl<D: Read> Read for ReadOnly<D> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.0.read(buf)
        }
    }
    impl<D> Write for ReadOnly<D> {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("read-only"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl<D: Seek> Seek for ReadOnly<D> {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.0.seek(to)
        }
    }

    #[test]
    fn the_keys_land_on_the_esp_and_never_the_ca_key() {
        let image = disk(ESP_TYPE);
        let dir = tempfile::tempdir().unwrap();
        let b = pki(dir.path(), &["nas.lan", "10.0.10.40"]);
        assert_eq!(
            prepare(image.path(), dir.path()).unwrap(),
            ["nas.lan", "10.0.10.40"]
        );
        assert_eq!(
            esp_files(image.path()),
            [
                ("tarn.ca.pem".to_string(), b.ca.cert.clone()),
                ("tarn.server-key.pem".to_string(), b.server.key.clone()),
                ("tarn.server.pem".to_string(), b.server.cert.clone()),
            ]
        );

        // Preparing again replaces the keys, even with shorter files.
        let b2 = pki(dir.path(), &["n"]);
        prepare(image.path(), dir.path()).unwrap();
        let files = esp_files(image.path());
        assert_eq!(files.len(), 3);
        assert_eq!(files[1].1, b2.server.key);
        assert!(
            files
                .iter()
                .all(|(_, s)| !s.contains(&b.ca.key) && !s.contains(&b2.ca.key))
        );
    }

    #[test]
    fn mismatched_keys_are_refused_before_touching_the_image() {
        let image = disk(ESP_TYPE);
        let before = fs::read(image.path()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        pki(dir.path(), &["nas.lan"]);
        let other = tempfile::tempdir().unwrap();
        pki(other.path(), &["nas.lan"]);
        fs::copy(
            other.path().join("server-key.pem"),
            dir.path().join("server-key.pem"),
        )
        .unwrap();
        let err = format!("{:#}", prepare(image.path(), dir.path()).unwrap_err());
        assert!(err.contains("doesn't belong"), "{err}");
        assert_eq!(fs::read(image.path()).unwrap(), before);
    }

    #[test]
    fn images_without_an_esp_are_refused() {
        let image = disk([0x11; 16]);
        let dir = tempfile::tempdir().unwrap();
        pki(dir.path(), &["nas.lan"]);
        let err = prepare(image.path(), dir.path()).unwrap_err().to_string();
        assert!(err.contains("no EFI System Partition"), "{err}");

        let blank = tempfile::NamedTempFile::new().unwrap();
        blank.as_file().set_len(1 << 20).unwrap();
        let err = prepare(blank.path(), dir.path()).unwrap_err().to_string();
        assert!(err.contains("no GPT"), "{err}");
    }
}
