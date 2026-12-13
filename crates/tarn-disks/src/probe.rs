use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::Signature;

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
/// ZFS keeps two 256 KiB labels at the start and two at the end of every vdev.
const ZFS_LABEL: u64 = 256 * KIB;
const UBERBLOCK_MAGIC: u64 = 0x00ba_b10c;
/// Area zeroed at each end by [`wipe`]: covers MBR, both GPT headers and tables,
/// all four ZFS labels and the superblocks of the filesystems [`probe`] knows.
const WIPE_SPAN: u64 = MIB;

fn read_at<R: Read + Seek>(r: &mut R, offset: u64, len: u64) -> io::Result<Vec<u8>> {
    r.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::with_capacity(len as usize);
    r.take(len).read_to_end(&mut buf)?;
    Ok(buf)
}

fn at(buf: &[u8], off: usize, magic: &[u8]) -> bool {
    buf.get(off..off + magic.len()) == Some(magic)
}

/// Whether a ZFS label starting at `label` in `buf` holds an uberblock.
fn zfs_label_at(buf: &[u8], label: usize) -> bool {
    let le = UBERBLOCK_MAGIC.to_le_bytes();
    let be = UBERBLOCK_MAGIC.to_be_bytes();
    // The uberblock ring fills the second half of the label; slots are at least 1 KiB.
    (0..128)
        .map(|i| label + 128 * KIB as usize + i * KIB as usize)
        .any(|o| at(buf, o, &le) || at(buf, o, &be))
}

/// Look for anything at either end of a device of `size` bytes that suggests it holds data.
pub fn probe<R: Read + Seek>(r: &mut R, size: u64) -> io::Result<Vec<Signature>> {
    let head = read_at(r, 0, WIPE_SPAN.min(size))?;
    let tail_start = size.saturating_sub(2 * ZFS_LABEL);
    let tail = read_at(r, tail_start, size - tail_start)?;
    let tail_len = tail.len();

    let mut found = Vec::new();
    let mut add = |s| {
        if !found.contains(&s) {
            found.push(s)
        }
    };

    let gpt = b"EFI PART";
    if at(&head, 512, gpt)
        || at(&head, 4096, gpt)
        || (tail_len >= 512 && at(&tail, tail_len - 512, gpt))
        || (tail_len >= 4096 && at(&tail, tail_len - 4096, gpt))
    {
        add(Signature::Gpt);
    } else if at(&head, 510, &[0x55, 0xaa]) && !at(&head, 3, b"NTFS    ") {
        add(Signature::Mbr);
    }
    if zfs_label_at(&head, 0)
        || zfs_label_at(&head, ZFS_LABEL as usize)
        || (tail_len as u64 == 2 * ZFS_LABEL
            && (zfs_label_at(&tail, 0) || zfs_label_at(&tail, ZFS_LABEL as usize)))
    {
        add(Signature::Zfs);
    }
    if at(&head, 1024 + 56, &[0x53, 0xef]) {
        add(Signature::Ext);
    }
    if at(&head, 0, b"XFSB") {
        add(Signature::Xfs);
    }
    if at(&head, 64 * KIB as usize + 64, b"_BHRfS_M") {
        add(Signature::Btrfs);
    }
    if at(&head, 0, b"LUKS\xba\xbe") {
        add(Signature::Luks);
    }
    if at(&head, 3, b"NTFS    ") {
        add(Signature::Ntfs);
    }
    if at(&head, 4096 - 10, b"SWAPSPACE2") || at(&head, 4096 - 10, b"SWAP-SPACE") {
        add(Signature::Swap);
    }
    found.sort();
    Ok(found)
}

/// Zero both ends of a device so that [`probe`] finds nothing.
pub fn wipe(path: &Path, size: u64) -> io::Result<()> {
    let mut f = OpenOptions::new().write(true).open(path)?;
    let span = WIPE_SPAN.min(size);
    let zeros = vec![0u8; span as usize];
    f.seek(SeekFrom::Start(0))?;
    f.write_all(&zeros)?;
    f.seek(SeekFrom::Start(size - span))?;
    f.write_all(&zeros)?;
    f.sync_all()
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    const SIZE: u64 = 8 * MIB;

    fn disk() -> Vec<u8> {
        vec![0u8; SIZE as usize]
    }

    fn put(d: &mut [u8], off: u64, bytes: &[u8]) {
        d[off as usize..off as usize + bytes.len()].copy_from_slice(bytes);
    }

    fn sigs(d: Vec<u8>) -> Vec<Signature> {
        probe(&mut Cursor::new(d), SIZE).unwrap()
    }

    #[test]
    fn blank_disk_has_nothing() {
        assert!(sigs(disk()).is_empty());
    }

    #[test]
    fn finds_each_signature() {
        let le = UBERBLOCK_MAGIC.to_le_bytes();
        let be = UBERBLOCK_MAGIC.to_be_bytes();
        let cases: Vec<(Signature, u64, &[u8])> = vec![
            (Signature::Gpt, 512, b"EFI PART"),
            (Signature::Gpt, SIZE - 512, b"EFI PART"),
            (Signature::Mbr, 510, &[0x55, 0xaa]),
            (Signature::Ext, 1080, &[0x53, 0xef]),
            (Signature::Xfs, 0, b"XFSB"),
            (Signature::Btrfs, 65600, b"_BHRfS_M"),
            (Signature::Luks, 0, b"LUKS\xba\xbe"),
            (Signature::Swap, 4086, b"SWAPSPACE2"),
            (Signature::Zfs, 128 * KIB + 5 * KIB, &le),
            (Signature::Zfs, 256 * KIB + 128 * KIB, &be),
            (
                Signature::Zfs,
                SIZE - 256 * KIB + 128 * KIB + 127 * KIB,
                &le,
            ),
        ];
        for (want, off, magic) in cases {
            let mut d = disk();
            put(&mut d, off, magic);
            assert_eq!(sigs(d), vec![want], "{want} at {off}");
        }
    }

    #[test]
    fn ntfs_boot_sector_is_not_mbr() {
        let mut d = disk();
        put(&mut d, 3, b"NTFS    ");
        put(&mut d, 510, &[0x55, 0xaa]);
        assert_eq!(sigs(d), vec![Signature::Ntfs]);
    }

    #[test]
    fn tiny_device_does_not_panic() {
        assert!(
            probe(&mut Cursor::new(vec![0u8; 100]), 100)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn wipe_clears_both_ends() {
        let mut d = disk();
        put(&mut d, 512, b"EFI PART");
        put(&mut d, SIZE - 512, b"EFI PART");
        put(&mut d, 128 * KIB, &UBERBLOCK_MAGIC.to_le_bytes());
        put(&mut d, SIZE - 128 * KIB, &UBERBLOCK_MAGIC.to_le_bytes());
        put(&mut d, 4 * MIB, b"user data in the middle");
        let f = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(f.path(), &d).unwrap();

        wipe(f.path(), SIZE).unwrap();

        let after = std::fs::read(f.path()).unwrap();
        assert_eq!(after.len() as u64, SIZE);
        assert!(sigs(after.clone()).is_empty());
        assert_eq!(&after[4 * MIB as usize..4 * MIB as usize + 4], b"user");
    }
}
