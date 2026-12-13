use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::Signature;

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
/// ZFS keeps two 256 KiB labels at the start and two at the end of every vdev.
const ZFS_LABEL: u64 = 256 * KIB;
const UBERBLOCK_MAGIC: u64 = 0x00ba_b10c;
const MD_MAGIC: u32 = 0xa92b_4efc;
/// Area examined and zeroed at each end of the whole device: covers MBR, both GPT
/// headers and tables, whole-device ZFS labels and the superblocks [`probe`] knows.
const SPAN: u64 = MIB;
const MAX_PARTITIONS: u32 = 128;

fn read_at<R: Read + Seek>(r: &mut R, offset: u64, len: u64) -> io::Result<Vec<u8>> {
    r.seek(SeekFrom::Start(offset))?;
    let mut buf = Vec::with_capacity(len as usize);
    r.take(len).read_to_end(&mut buf)?;
    Ok(buf)
}

fn at(buf: &[u8], off: usize, magic: &[u8]) -> bool {
    buf.get(off..off + magic.len()) == Some(magic)
}

fn u32_at(buf: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(off..off + 4)?.try_into().ok()?))
}

fn u64_at(buf: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(buf.get(off..off + 8)?.try_into().ok()?))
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

/// The byte ranges where ZFS would put its four labels on a vdev at `start..end`.
/// ZFS rounds the vdev size down to a multiple of the label size.
fn zfs_label_ranges(start: u64, end: u64) -> Vec<(u64, u64)> {
    let len = end.saturating_sub(start);
    let aligned = len - len % ZFS_LABEL;
    if aligned < 4 * ZFS_LABEL {
        return vec![(start, end)];
    }
    vec![
        (start, start + 2 * ZFS_LABEL),
        (start + aligned - 2 * ZFS_LABEL, start + aligned),
    ]
}

fn has_zfs_labels<R: Read + Seek>(r: &mut R, start: u64, end: u64) -> io::Result<bool> {
    for (from, to) in zfs_label_ranges(start, end) {
        let buf = read_at(r, from, to - from)?;
        if zfs_label_at(&buf, 0) || zfs_label_at(&buf, ZFS_LABEL as usize) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Byte ranges of the partitions in a GPT, if the primary header is readable.
fn gpt_partitions<R: Read + Seek>(r: &mut R, size: u64) -> io::Result<Vec<(u64, u64)>> {
    for lbs in [512u64, 4096] {
        let hdr = read_at(r, lbs, 512)?;
        if !at(&hdr, 0, b"EFI PART") {
            continue;
        }
        let (Some(lba), Some(count), Some(entry)) =
            (u64_at(&hdr, 72), u32_at(&hdr, 80), u32_at(&hdr, 84))
        else {
            return Ok(Vec::new());
        };
        if !(128..=4096).contains(&entry) {
            return Ok(Vec::new());
        }
        let count = count.min(MAX_PARTITIONS);
        let table = read_at(
            r,
            lba.saturating_mul(lbs),
            u64::from(count) * u64::from(entry),
        )?;
        let mut parts = Vec::new();
        for e in table.chunks_exact(entry as usize) {
            if e[..16].iter().all(|&b| b == 0) {
                continue;
            }
            let (Some(first), Some(last)) = (u64_at(e, 32), u64_at(e, 40)) else {
                continue;
            };
            let start = first.saturating_mul(lbs);
            let end = last.saturating_add(1).saturating_mul(lbs).min(size);
            if start < end {
                parts.push((start, end));
            }
        }
        return Ok(parts);
    }
    Ok(Vec::new())
}

fn push(found: &mut Vec<Signature>, s: Signature) {
    if !found.contains(&s) {
        found.push(s);
    }
}

/// Look for anything on a device of `size` bytes that suggests it holds data:
/// known signatures at either end, ZFS labels inside GPT partitions, and any
/// other non-zero bytes at either end, reported as [`Signature::Other`].
pub fn probe<R: Read + Seek>(r: &mut R, size: u64) -> io::Result<Vec<Signature>> {
    let head = read_at(r, 0, SPAN.min(size))?;
    let tail_start = size.saturating_sub(SPAN);
    let tail = read_at(r, tail_start, size - tail_start)?;
    let tail_len = tail.len();

    let mut found = Vec::new();

    let gpt = b"EFI PART";
    if at(&head, 512, gpt)
        || at(&head, 4096, gpt)
        || (tail_len >= 512 && at(&tail, tail_len - 512, gpt))
        || (tail_len >= 4096 && at(&tail, tail_len - 4096, gpt))
    {
        push(&mut found, Signature::Gpt);
    } else if at(&head, 510, &[0x55, 0xaa]) && !at(&head, 3, b"NTFS    ") {
        push(&mut found, Signature::Mbr);
    }
    if has_zfs_labels(r, 0, size)? {
        push(&mut found, Signature::Zfs);
    }
    for (start, end) in gpt_partitions(r, size)? {
        if has_zfs_labels(r, start, end)? {
            push(&mut found, Signature::Zfs);
        }
    }
    if at(&head, 1024 + 56, &[0x53, 0xef]) {
        push(&mut found, Signature::Ext);
    }
    if at(&head, 0, b"XFSB") {
        push(&mut found, Signature::Xfs);
    }
    if at(&head, 64 * KIB as usize + 64, b"_BHRfS_M") {
        push(&mut found, Signature::Btrfs);
    }
    if at(&head, 0, b"LUKS\xba\xbe") {
        push(&mut found, Signature::Luks);
    }
    if at(&head, 3, b"NTFS    ") {
        push(&mut found, Signature::Ntfs);
    }
    if at(&head, 4096 - 10, b"SWAPSPACE2") || at(&head, 4096 - 10, b"SWAP-SPACE") {
        push(&mut found, Signature::Swap);
    }
    if (0..4).any(|s| at(&head, s * 512, b"LABELONE")) {
        push(&mut found, Signature::Lvm);
    }
    let md = MD_MAGIC.to_le_bytes();
    if at(&head, 0, &md)
        || at(&head, 4096, &md)
        || (tail_len >= 8192 && at(&tail, (tail_len - 8192) & !4095, &md))
    {
        push(&mut found, Signature::Md);
    }
    if found.is_empty() && (head.iter().any(|&b| b != 0) || tail.iter().any(|&b| b != 0)) {
        push(&mut found, Signature::Other);
    }
    found.sort();
    Ok(found)
}

fn zero(f: &mut File, from: u64, to: u64) -> io::Result<()> {
    const CHUNK: u64 = MIB;
    let zeros = vec![0u8; CHUNK as usize];
    let mut pos = from;
    f.seek(SeekFrom::Start(pos))?;
    while pos < to {
        let n = CHUNK.min(to - pos);
        f.write_all(&zeros[..n as usize])?;
        pos += n;
    }
    Ok(())
}

/// Zero everything [`probe`] looks at on an open device: the ZFS label areas of
/// every GPT partition, then both ends of the device.
pub fn wipe_file(f: &mut File, size: u64) -> io::Result<()> {
    let parts = gpt_partitions(f, size)?;
    for (start, end) in parts {
        for (from, to) in zfs_label_ranges(start, end) {
            zero(f, from, to)?;
        }
    }
    let span = SPAN.min(size);
    zero(f, 0, span)?;
    zero(f, size - span, size)?;
    f.sync_all()
}

/// Open `path` for writing and [`wipe_file`] it.
///
/// On Linux the open is exclusive (`O_EXCL`), so the kernel refuses with `EBUSY`
/// if the device, or any partition on it, is mounted, used as swap, or held by
/// ZFS, md or device-mapper.
pub fn wipe(path: &Path, size: u64) -> io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_EXCL);
    }
    let mut f = opts.open(path).map_err(|e| {
        if e.raw_os_error() == Some(16) {
            io::Error::new(e.kind(), format!("{} is in use: {e}", path.display()))
        } else {
            e
        }
    })?;
    wipe_file(&mut f, size)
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

    /// A GPT with one partition from 1 MiB to 7 MiB, like `zpool create` on a whole disk.
    fn gpt_disk() -> Vec<u8> {
        let mut d = disk();
        put(&mut d, 510, &[0x55, 0xaa]);
        put(&mut d, 512, b"EFI PART");
        put(&mut d, 512 + 72, &2u64.to_le_bytes());
        put(&mut d, 512 + 80, &128u32.to_le_bytes());
        put(&mut d, 512 + 84, &128u32.to_le_bytes());
        let entry = 1024;
        put(&mut d, entry, &[0x6a; 16]);
        put(&mut d, entry + 32, &(MIB / 512).to_le_bytes());
        put(&mut d, entry + 40, &(7 * MIB / 512 - 1).to_le_bytes());
        put(&mut d, SIZE - 512, b"EFI PART");
        d
    }

    #[test]
    fn blank_disk_has_nothing() {
        assert!(sigs(disk()).is_empty());
    }

    #[test]
    fn finds_each_signature() {
        let le = UBERBLOCK_MAGIC.to_le_bytes();
        let be = UBERBLOCK_MAGIC.to_be_bytes();
        let md = MD_MAGIC.to_le_bytes();
        let cases: Vec<(Signature, u64, &[u8])> = vec![
            (Signature::Gpt, 512, b"EFI PART"),
            (Signature::Gpt, SIZE - 512, b"EFI PART"),
            (Signature::Mbr, 510, &[0x55, 0xaa]),
            (Signature::Ext, 1080, &[0x53, 0xef]),
            (Signature::Xfs, 0, b"XFSB"),
            (Signature::Btrfs, 65600, b"_BHRfS_M"),
            (Signature::Luks, 0, b"LUKS\xba\xbe"),
            (Signature::Swap, 4086, b"SWAPSPACE2"),
            (Signature::Lvm, 512, b"LABELONE"),
            (Signature::Md, 4096, &md),
            (Signature::Md, SIZE - 8192, &md),
            (Signature::Zfs, 128 * KIB + 5 * KIB, &le),
            (Signature::Zfs, 256 * KIB + 128 * KIB, &be),
            (
                Signature::Zfs,
                SIZE - 256 * KIB + 128 * KIB + 127 * KIB,
                &le,
            ),
            (Signature::Other, 3 * MIB, b"x"),
            (Signature::Other, 300 * KIB, b"x"),
        ];
        for (want, off, magic) in cases {
            let mut d = disk();
            put(&mut d, off, magic);
            if want == Signature::Other && off == 3 * MIB {
                // The middle of the disk is not examined.
                assert!(sigs(d).is_empty());
                continue;
            }
            assert_eq!(sigs(d), vec![want], "{want} at {off}");
        }
    }

    #[test]
    fn finds_zfs_labels_inside_partitions() {
        let mut d = gpt_disk();
        // Label 0 of a vdev in partition 1, which starts at 1 MiB.
        put(&mut d, MIB + 128 * KIB, &UBERBLOCK_MAGIC.to_le_bytes());
        assert_eq!(sigs(d), vec![Signature::Gpt, Signature::Zfs]);

        let mut d = gpt_disk();
        // Label 3, at the end of the 6 MiB partition.
        put(
            &mut d,
            7 * MIB - 256 * KIB + 128 * KIB,
            &UBERBLOCK_MAGIC.to_le_bytes(),
        );
        assert_eq!(sigs(d), vec![Signature::Gpt, Signature::Zfs]);
    }

    #[test]
    fn tail_labels_follow_zfs_alignment() {
        // A device 100 KiB past a 256 KiB boundary keeps its last labels below the boundary.
        let size = SIZE + 100 * KIB;
        let mut d = vec![0u8; size as usize];
        put(
            &mut d,
            SIZE - 256 * KIB + 128 * KIB,
            &UBERBLOCK_MAGIC.to_le_bytes(),
        );
        assert_eq!(
            probe(&mut Cursor::new(d), size).unwrap(),
            vec![Signature::Zfs]
        );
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
        assert_eq!(
            probe(&mut Cursor::new(vec![1u8; 100]), 100).unwrap(),
            vec![Signature::Other]
        );
    }

    fn wiped(d: Vec<u8>) -> Vec<u8> {
        let f = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(f.path(), &d).unwrap();
        wipe(f.path(), d.len() as u64).unwrap();
        std::fs::read(f.path()).unwrap()
    }

    #[test]
    fn wipe_clears_both_ends() {
        let mut d = disk();
        put(&mut d, 512, b"EFI PART");
        put(&mut d, SIZE - 512, b"EFI PART");
        put(&mut d, 128 * KIB, &UBERBLOCK_MAGIC.to_le_bytes());
        put(&mut d, SIZE - 128 * KIB, &UBERBLOCK_MAGIC.to_le_bytes());
        put(&mut d, 4 * MIB, b"user data in the middle");

        let after = wiped(d);
        assert_eq!(after.len() as u64, SIZE);
        assert!(sigs(after.clone()).is_empty());
        assert_eq!(&after[4 * MIB as usize..4 * MIB as usize + 4], b"user");
    }

    #[test]
    fn wipe_clears_labels_inside_partitions() {
        let mut d = gpt_disk();
        let label0 = MIB + 128 * KIB;
        put(&mut d, label0, &UBERBLOCK_MAGIC.to_le_bytes());
        put(&mut d, 4 * MIB, b"user");

        let after = wiped(d);
        assert!(sigs(after.clone()).is_empty());
        assert!(
            after[label0 as usize..label0 as usize + 8]
                .iter()
                .all(|&b| b == 0)
        );
        assert_eq!(&after[4 * MIB as usize..4 * MIB as usize + 4], b"user");
    }
}
