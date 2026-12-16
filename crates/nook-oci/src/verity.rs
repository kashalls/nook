use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

use sha2::{Digest as _, Sha256};

use crate::Digest;

pub(crate) const BLOCK: usize = 4096;
/// Digests in one block of the hash tree.
const FANOUT: usize = BLOCK / 32;

/// Append the dm-verity superblock and hash tree of `file` to it, in the format
/// `veritysetup` reads: sha256, 4 KiB blocks and no salt, so that the same
/// contents always have the same root hash. Returns the root hash and where the
/// superblock starts.
pub(crate) fn append(file: &File) -> io::Result<(Digest, u64)> {
    let size = file.metadata()?.len();
    if size == 0 || !size.is_multiple_of(BLOCK as u64) {
        return Err(io::Error::other(format!(
            "{size} bytes is not a whole number of blocks"
        )));
    }
    let blocks = size / BLOCK as u64;

    // Levels from the leaves up, though the top one comes first in the file.
    let mut levels = Vec::new();
    let mut above = blocks;
    while above > 1 {
        above = above.div_ceil(FANOUT as u64);
        levels.push(above);
    }

    let mut at = size + BLOCK as u64 * (1 + levels.iter().sum::<u64>());
    let (mut source, mut left) = (0, blocks);
    let mut data = vec![0; FANOUT * BLOCK];
    for level in levels {
        at -= level * BLOCK as u64;
        let start = at;
        for n in 0..level {
            let data = &mut data[..left.min(FANOUT as u64) as usize * BLOCK];
            file.read_exact_at(data, source)?;
            let mut hashes = [0; BLOCK];
            for (block, hash) in data.chunks(BLOCK).zip(hashes.chunks_mut(32)) {
                hash.copy_from_slice(&Sha256::digest(block));
            }
            file.write_all_at(&hashes, start + n * BLOCK as u64)?;
            source += data.len() as u64;
            left -= (data.len() / BLOCK) as u64;
        }
        (source, left) = (start, level);
    }
    let mut top = [0; BLOCK];
    file.read_exact_at(&mut top, source)?;
    let root = Digest::of(&top);

    let mut sb = [0; BLOCK];
    sb[..6].copy_from_slice(b"verity");
    sb[8..12].copy_from_slice(&1u32.to_le_bytes()); // superblock version
    sb[12..16].copy_from_slice(&1u32.to_le_bytes()); // hash type
    sb[16..32].copy_from_slice(&root.bytes()[..16]); // UUID
    sb[32..38].copy_from_slice(b"sha256");
    sb[64..68].copy_from_slice(&(BLOCK as u32).to_le_bytes()); // data blocks
    sb[68..72].copy_from_slice(&(BLOCK as u32).to_le_bytes()); // hash blocks
    sb[72..80].copy_from_slice(&blocks.to_le_bytes());
    file.write_all_at(&sb, size)?;
    Ok((root, size))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(blocks: usize) -> (Vec<u8>, String) {
        let file = tempfile::tempfile().unwrap();
        let data: Vec<u8> = (0..blocks)
            .flat_map(|n| [(n % 251) as u8 + 1; BLOCK])
            .collect();
        file.write_all_at(&data, 0).unwrap();
        let (root, at) = append(&file).unwrap();
        assert_eq!(at, data.len() as u64);
        let mut tree = vec![0; file.metadata().unwrap().len() as usize - data.len()];
        file.read_exact_at(&mut tree, at).unwrap();
        (tree, root.hex())
    }

    /// Worked out with a separate implementation.
    #[test]
    fn root_hashes_are_as_expected() {
        for (blocks, hash_blocks, want) in [
            (
                1,
                0,
                "3431383721510cf1c211de027cf958c183e16db5fabb6b230eb284c85e196aa9",
            ),
            (
                2,
                1,
                "4501314fcf4d0da08fabfe7e5bb450f4c2a92862d818acfbe2955ed0d63ab242",
            ),
            (
                128,
                1,
                "f0f1cba70b691e3955e8da5a1d326f65275023dbfcbae08bae9ad990ae44d3ec",
            ),
            (
                129,
                3,
                "9bbc3c77f14e89d5a33c1c091dcc6c196304e191f4d7816a80911b1ff77afe07",
            ),
            (
                16385,
                132,
                "9dcf9ed03b8f9edf8cdd9c293e3e9dd5830b794af5d8100182cfa6a36f4938b2",
            ),
        ] {
            let (tree, root) = tree(blocks);
            assert_eq!(tree.len(), (1 + hash_blocks) * BLOCK, "{blocks} blocks");
            assert_eq!(root, want, "{blocks} blocks");
        }
    }

    #[test]
    fn partial_blocks_are_refused() {
        let file = tempfile::tempfile().unwrap();
        assert!(append(&file).is_err());
        file.write_all_at(&[1; 100], 0).unwrap();
        assert!(append(&file).is_err());
    }
}
