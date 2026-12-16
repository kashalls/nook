//! What a send stream says about itself, read before ZFS gets to see it.

use std::io::{self, Read};

/// A stream starts with one `dmu_replay_record_t`, always this long.
pub const HEADER_LEN: usize = 312;
const MAGIC: u64 = 0x2_F5BA_CBAC;
const NAME_AT: usize = 56;
/// `DMU_SUBSTREAM`: one snapshot of one dataset. The other kind is a package
/// that can hold several, their properties and which of them to destroy.
const SINGLE: u64 = 1;
/// `dmu_objset_type_t`.
const FILESYSTEM: u32 = 2;
const VOLUME: u32 = 3;

/// The start of a stream with one snapshot in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// What the snapshot was called where it was sent.
    pub name: String,
    pub guid: u64,
    /// The GUID of the snapshot that the stream builds on, or 0.
    pub from_guid: u64,
    /// Whether it is of a volume instead of a filesystem.
    pub volume: bool,
}

impl Header {
    /// Read a stream's header, and return it with its bytes, which the receiver
    /// still needs.
    pub fn read(r: &mut dyn Read) -> io::Result<(Self, [u8; HEADER_LEN])> {
        let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_string());
        let mut b = [0; HEADER_LEN];
        r.read_exact(&mut b).map_err(|e| match e.kind() {
            io::ErrorKind::UnexpectedEof => bad("the stream ended before it began"),
            _ => e,
        })?;
        let num = |at: usize| u64::from_le_bytes(b[at..at + 8].try_into().expect("8 bytes"));
        if b[..4] != [0; 4] || num(8) != MAGIC {
            return Err(bad("not a ZFS stream"));
        }
        if num(16) & 3 != SINGLE {
            return Err(bad("a stream with more in it than one snapshot"));
        }
        let name = &b[NAME_AT..];
        let end = name.iter().position(|c| *c == 0).unwrap_or(name.len());
        let name = std::str::from_utf8(&name[..end]).map_err(|_| bad("the name isn't text"))?;
        let header = Self {
            name: name.into(),
            guid: num(40),
            from_guid: num(48),
            volume: match u32::from_le_bytes(b[32..36].try_into().expect("4 bytes")) {
                FILESYSTEM => false,
                VOLUME => true,
                _ => return Err(bad("neither a filesystem nor a volume")),
            },
        };
        Ok((header, b))
    }

    /// The bytes [`Header::read`] reads.
    pub fn to_bytes(&self) -> [u8; HEADER_LEN] {
        let mut b = [0; HEADER_LEN];
        for (at, v) in [
            (8, MAGIC),
            (16, SINGLE),
            (40, self.guid),
            (48, self.from_guid),
        ] {
            b[at..at + 8].copy_from_slice(&v.to_le_bytes());
        }
        let kind = if self.volume { VOLUME } else { FILESYSTEM };
        b[32..36].copy_from_slice(&kind.to_le_bytes());
        b[NAME_AT..NAME_AT + self.name.len()].copy_from_slice(self.name.as_bytes());
        b
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_streams_of_one_snapshot_have_a_header() {
        let h = Header {
            name: "tank/a@nook-daily-1".into(),
            guid: 7,
            from_guid: 6,
            volume: true,
        };
        let bytes = h.to_bytes();
        let mut rest: &[u8] = &[&bytes[..], b"data"].concat();
        let (read, raw) = Header::read(&mut rest).unwrap();
        assert_eq!((read, raw), (h, bytes));
        assert_eq!(rest, b"data");

        let mut package = bytes;
        package[16] = 2;
        let mut other = bytes;
        other[8] = 0;
        for (b, why) in [
            (&package[..], "more in it"),
            (&other[..], "not a ZFS stream"),
            (&bytes[..100], "ended before"),
        ] {
            let e = Header::read(&mut &*b).unwrap_err().to_string();
            assert!(e.contains(why), "{e}");
        }
    }
}
