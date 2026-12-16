//! ZFS property names and value normalization, so configured values can be
//! compared with what `zfs get -p` reports.

/// Properties whose value is a byte count; `zfs get -p` reports them as integers.
const SIZE_PROPS: &[&str] = &[
    "quota",
    "refquota",
    "reservation",
    "refreservation",
    "recordsize",
    "volsize",
    "volblocksize",
    "special_small_blocks",
];

/// Properties that can only be set when a dataset is created.
pub const CREATE_ONLY: &[&str] = &[
    "casesensitivity",
    "normalization",
    "utf8only",
    "volblocksize",
];

const READ_ONLY: &[&str] = &[
    "available",
    "avail",
    "compressratio",
    "createtxg",
    "creation",
    "clones",
    "defer_destroy",
    "encryptionroot",
    "filesystem_count",
    "guid",
    "keystatus",
    "logicalreferenced",
    "logicalused",
    "mounted",
    "objsetid",
    "origin",
    "receive_resume_token",
    "redact_snaps",
    "refcompressratio",
    "referenced",
    "snapshot_count",
    "type",
    "used",
    "usedbychildren",
    "usedbydataset",
    "usedbyrefreservation",
    "usedbysnapshots",
    "userrefs",
    "written",
];

/// Encryption is out of scope until key management exists.
const ENCRYPTION: &[&str] = &["encryption", "keyformat", "keylocation", "pbkdf2iters"];

/// What `storage.volumes` has fields for or sets itself.
const VOLUME: &[&str] = &["volsize", "volblocksize", "volmode", "refreservation"];

/// The other properties of a volume that can be set.
const OF_VOLUMES: &[&str] = &[
    "checksum",
    "compression",
    "copies",
    "dedup",
    "logbias",
    "primarycache",
    "readonly",
    "redundant_metadata",
    "reservation",
    "secondarycache",
    "snapshot_limit",
    "sync",
];

/// Values that ZFS reports under a different name than the one it accepts.
const ALIASES: &[(&str, &str, &str)] = &[
    ("acltype", "posixacl", "posix"),
    ("acltype", "noacl", "off"),
];

pub fn valid_key(k: &str) -> bool {
    !k.is_empty()
        && k.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b':' | b'.' | b'-')
        })
}

/// Why a property can't be managed through config, if it can't.
pub fn unmanaged_reason(k: &str) -> Option<String> {
    if READ_ONLY.contains(&k) {
        Some(format!("{k} is read-only"))
    } else if ENCRYPTION.contains(&k) {
        Some(format!("{k} is not supported yet (no key management)"))
    } else if VOLUME[..3].contains(&k) {
        Some(format!("{k} is for volumes, which go in storage.volumes"))
    } else {
        None
    }
}

/// Why a property can't be set on a volume through config, if it can't.
pub fn unmanaged_on_volume(k: &str) -> Option<String> {
    if VOLUME.contains(&k) {
        Some(format!(
            "{k} follows from size, blockSize and sparse, or is set by Nook"
        ))
    } else if k.contains(':') || OF_VOLUMES.contains(&k) {
        None
    } else {
        Some(unmanaged_reason(k).unwrap_or_else(|| format!("{k} isn't a property of volumes")))
    }
}

/// Normalize a property value to the form `zfs get -H -p` prints.
pub fn normalize(key: &str, value: &str) -> Result<String, String> {
    let v = value.trim();
    if v.is_empty() {
        return Err("value is empty".into());
    }
    if key.contains(':') {
        return Ok(v.to_string());
    }
    if SIZE_PROPS.contains(&key) {
        if v.eq_ignore_ascii_case("none") {
            return Ok("0".into());
        }
        return parse_size(v).map(|n| n.to_string());
    }
    if v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true") {
        return Ok("on".into());
    }
    if v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("false") {
        return Ok("off".into());
    }
    if let Some((_, _, to)) = ALIASES
        .iter()
        .find(|(k, from, _)| *k == key && v.eq_ignore_ascii_case(from))
    {
        return Ok((*to).to_string());
    }
    Ok(v.to_string())
}

/// Parse a ZFS-style size such as `512`, `16K`, `1M`, `1.5T`, `20TiB` into bytes.
pub fn parse_size(s: &str) -> Result<u64, String> {
    let bad = || format!("{s:?} is not a size (examples: 512, 16K, 1M, 20T)");
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    if num.is_empty() {
        return Err(bad());
    }
    let unit = unit.to_ascii_uppercase();
    let unit = unit
        .strip_suffix("IB")
        .or_else(|| unit.strip_suffix('B').filter(|u| !u.is_empty()))
        .unwrap_or(&unit);
    let shift = match unit {
        "" | "B" => 0,
        "K" => 10,
        "M" => 20,
        "G" => 30,
        "T" => 40,
        "P" => 50,
        "E" => 60,
        _ => return Err(bad()),
    };
    let mult = 1u128 << shift;
    let bytes = match num.split_once('.') {
        None => num.parse::<u128>().map_err(|_| bad())? * mult,
        Some((int, frac)) => {
            if frac.is_empty() || frac.contains('.') {
                return Err(bad());
            }
            let int: u128 = if int.is_empty() {
                0
            } else {
                int.parse().map_err(|_| bad())?
            };
            let scale = 10u128.checked_pow(frac.len() as u32).ok_or_else(bad)?;
            let frac: u128 = frac.parse().map_err(|_| bad())?;
            int * mult + frac * mult / scale
        }
    };
    u64::try_from(bytes).map_err(|_| format!("{s:?} is too large"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("512"), Ok(512));
        assert_eq!(parse_size("16K"), Ok(16384));
        assert_eq!(parse_size("1m"), Ok(1 << 20));
        assert_eq!(parse_size("1MB"), Ok(1 << 20));
        assert_eq!(parse_size("20TiB"), Ok(20 << 40));
        assert_eq!(parse_size("1.5T"), Ok(3 << 39));
        assert_eq!(parse_size("0.5K"), Ok(512));
        for bad in ["", "K", "1X", "1..5K", "1.K", "99999E", "-1"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn normalizes_like_zfs_get_p() {
        assert_eq!(normalize("quota", "none").unwrap(), "0");
        assert_eq!(normalize("recordsize", "1M").unwrap(), "1048576");
        assert_eq!(normalize("atime", "OFF").unwrap(), "off");
        assert_eq!(normalize("readonly", "true").unwrap(), "on");
        assert_eq!(normalize("readonly", "False").unwrap(), "off");
        assert_eq!(normalize("acltype", "posixacl").unwrap(), "posix");
        assert_eq!(normalize("acltype", "posix").unwrap(), "posix");
        assert_eq!(normalize("compression", "zstd").unwrap(), "zstd");
        assert_eq!(
            normalize("org.example:Note", " Keep Case ").unwrap(),
            "Keep Case"
        );
        assert!(normalize("quota", "lots").is_err());
        assert!(normalize("compression", "  ").is_err());
    }

    #[test]
    fn keys() {
        assert!(valid_key("recordsize"));
        assert!(valid_key("com.example:owner"));
        assert!(!valid_key("Bad Key"));
        assert!(unmanaged_reason("used").is_some());
        assert!(unmanaged_reason("encryption").is_some());
        assert!(
            unmanaged_reason("volsize")
                .unwrap()
                .contains("storage.volumes")
        );
        assert!(unmanaged_reason("refreservation").is_none());
        assert!(unmanaged_reason("compression").is_none());
    }
}
