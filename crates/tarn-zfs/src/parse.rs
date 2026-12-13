use std::collections::BTreeMap;

use crate::{Importable, PoolStatus, Vdev};

const GROUPS: &[&str] = &["spares", "logs", "cache", "special", "dedup"];

fn err(detail: impl Into<String>) -> String {
    detail.into()
}

/// Parse `zpool status -P -p <pool>` for one pool.
pub fn parse_status(out: &str) -> Result<PoolStatus, String> {
    let mut state = None;
    let mut scan = None;
    let mut errors = None;
    let mut lines = out.lines().peekable();
    let mut table = Vec::new();

    while let Some(line) = lines.next() {
        let t = line.trim_start();
        if let Some(v) = t.strip_prefix("state:") {
            state = Some(v.trim().to_string());
        } else if let Some(v) = t.strip_prefix("scan:") {
            // The scan line can wrap onto indented continuation lines.
            let mut s = v.trim().to_string();
            while let Some(next) = lines.peek() {
                if next.starts_with('\t') || next.starts_with("        ") {
                    s.push(' ');
                    s.push_str(next.trim());
                    lines.next();
                } else {
                    break;
                }
            }
            scan = Some(s);
        } else if let Some(v) = t.strip_prefix("errors:") {
            errors = Some(v.trim().to_string());
        } else if t.starts_with("NAME") && t.contains("STATE") {
            for row in lines.by_ref() {
                if row.trim().is_empty() {
                    break;
                }
                table.push(row);
            }
        }
    }

    let state = state.ok_or_else(|| err("no state: line"))?;
    if table.is_empty() {
        return Err(err("no config table"));
    }

    // Each row is a tab, then two spaces per tree level, then the columns.
    let mut rows = Vec::new();
    for row in table {
        let body = row.strip_prefix('\t').unwrap_or(row);
        let indent = body.len() - body.trim_start_matches(' ').len();
        rows.push((indent / 2, parse_row(body.trim())?));
    }

    let mut vdevs = Vec::new();
    let mut groups = BTreeMap::new();
    let mut i = 0;
    while i < rows.len() {
        let (depth, ref node) = rows[i];
        if depth != 0 {
            return Err(err(format!("unexpected indentation at {:?}", node.name)));
        }
        let (children, next) = build(&rows, i + 1, 1)?;
        if GROUPS.contains(&node.name.as_str()) {
            groups.insert(node.name.clone(), children);
        } else if vdevs.is_empty() {
            vdevs = children;
        } else {
            return Err(err(format!("unexpected top-level row {:?}", node.name)));
        }
        i = next;
    }

    Ok(PoolStatus {
        state,
        scan,
        errors,
        vdevs,
        groups,
    })
}

/// Build the subtree of rows at `depth` starting at `start`; returns the nodes and the next index.
fn build(rows: &[(usize, Vdev)], start: usize, depth: usize) -> Result<(Vec<Vdev>, usize), String> {
    let mut out = Vec::new();
    let mut i = start;
    while i < rows.len() && rows[i].0 >= depth {
        if rows[i].0 > depth {
            return Err(err(format!("indentation jump at {:?}", rows[i].1.name)));
        }
        let mut node = rows[i].1.clone();
        let (children, next) = build(rows, i + 1, depth + 1)?;
        node.children = children;
        out.push(node);
        i = next;
    }
    Ok((out, i))
}

fn parse_row(s: &str) -> Result<Vdev, String> {
    let mut parts = s.split_whitespace();
    let name = parts.next().ok_or_else(|| err("empty row"))?.to_string();
    let state = parts.next().unwrap_or("").to_string();
    let rest: Vec<&str> = parts.collect();
    let counters: Vec<u64> = rest.iter().take(3).map_while(|c| c.parse().ok()).collect();
    let (read, write, cksum, note_from) = match counters[..] {
        [r, w, c] => (r, w, c, 3),
        _ => (0, 0, 0, 0),
    };
    let note = rest[note_from..].join(" ");
    Ok(Vdev {
        name,
        state,
        read_errors: read,
        write_errors: write,
        checksum_errors: cksum,
        note: (!note.is_empty()).then_some(note),
        children: Vec::new(),
    })
}

/// Parse `zpool import` (no arguments): the pools available to import.
pub fn parse_importable(out: &str) -> Result<Vec<Importable>, String> {
    let mut pools = Vec::new();
    let mut name: Option<String> = None;
    let mut guid: Option<u64> = None;
    for line in out.lines() {
        let t = line.trim();
        if let Some(v) = t.strip_prefix("pool:") {
            name = Some(v.trim().to_string());
            guid = None;
        } else if let Some(v) = t.strip_prefix("id:") {
            guid = Some(
                v.trim()
                    .parse()
                    .map_err(|_| err(format!("bad pool id {v:?}")))?,
            );
        } else if let Some(v) = t.strip_prefix("state:") {
            if let (Some(n), Some(g)) = (name.take(), guid.take()) {
                pools.push(Importable {
                    name: n,
                    guid: g,
                    state: v.trim().to_string(),
                });
            }
        }
    }
    Ok(pools)
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAIDZ2_WITH_SPARE_IN_USE: &str = "  pool: tank
 state: DEGRADED
status: One or more devices could not be used because the label is missing or
\tinvalid.  Sufficient replicas exist for the pool to continue
\tfunctioning in a degraded state.
action: Replace the device using 'zpool replace'.
  scan: resilvered 7.72T in 1 days 02:11:09 with 0 errors on Sat Dec  6 10:00:00 2026
config:

\tNAME                                            STATE     READ WRITE CKSUM
\ttank                                            DEGRADED     0     0     0
\t  raidz2-0                                      DEGRADED     0     0     0
\t    /dev/disk/by-id/wwn-0x5000c500a1b2c3d1-part1  ONLINE       0     0     0
\t    /dev/disk/by-id/wwn-0x5000c500a1b2c3d2-part1  ONLINE       0     0     2
\t    spare-2                                     DEGRADED     0     0     0
\t      6f3fb02f-b8d1-4510-aeaf-8a1c3cd2be2f      UNAVAIL      3   120     0  was /dev/sdd1
\t      /dev/sdg1                                 ONLINE       0     0     0
\t    /dev/disk/by-id/wwn-0x5000c500a1b2c3d4-part1  ONLINE       0     0     0
\tlogs
\t  /dev/nvme0n1p1                                ONLINE       0     0     0
\tspares
\t  /dev/sdg1                                     INUSE     currently in use

errors: No known data errors
";

    #[test]
    fn parses_degraded_raidz2() {
        let s = parse_status(RAIDZ2_WITH_SPARE_IN_USE).unwrap();
        assert_eq!(s.state, "DEGRADED");
        assert!(s.scan.as_deref().unwrap().starts_with("resilvered 7.72T"));
        assert_eq!(s.errors.as_deref(), Some("No known data errors"));
        assert_eq!(s.vdevs.len(), 1);
        let rz = &s.vdevs[0];
        assert_eq!(rz.name, "raidz2-0");
        assert_eq!(rz.children.len(), 4);
        assert_eq!(rz.children[1].checksum_errors, 2);
        let spare = &rz.children[2];
        assert_eq!(spare.children.len(), 2);
        assert_eq!(spare.children[0].state, "UNAVAIL");
        assert_eq!(spare.children[0].write_errors, 120);
        assert_eq!(spare.children[0].note.as_deref(), Some("was /dev/sdd1"));
        assert_eq!(s.spares().len(), 1);
        assert_eq!(s.spares()[0].state, "INUSE");
        assert_eq!(s.spares()[0].note.as_deref(), Some("currently in use"));
        assert_eq!(s.groups["logs"][0].name, "/dev/nvme0n1p1");
        assert_eq!(s.device_paths().len(), 7);
    }

    #[test]
    fn parses_scan_continuation_and_file_vdevs() {
        let out = "  pool: ci
 state: ONLINE
  scan: scrub in progress since Sat Dec 12 10:00:00 2026
\t1.00G scanned at 100M/s, 500M issued at 50M/s, 2.00G total
\t0B repaired, 25.00% done, 00:00:30 to go
config:

\tNAME              STATE     READ WRITE CKSUM
\tci                ONLINE       0     0     0
\t  mirror-0        ONLINE       0     0     0
\t    /tmp/v/d0     ONLINE       0     0     0
\t    /tmp/v/d1     ONLINE       0     0     0

errors: No known data errors
";
        let s = parse_status(out).unwrap();
        assert!(s.scan.as_deref().unwrap().ends_with("00:00:30 to go"));
        assert_eq!(s.device_paths(), ["/tmp/v/d0", "/tmp/v/d1"]);
        assert!(s.groups.is_empty());
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_status("hello").is_err());
        assert!(parse_status(" state: ONLINE\n").is_err());
    }

    #[test]
    fn parses_import_listing() {
        let out = "   pool: tank
     id: 1234567890123456789
  state: ONLINE
 action: The pool can be imported using its name or numeric identifier.
 config:

\ttank        ONLINE
\t  mirror-0  ONLINE
\t    sdb     ONLINE
\t    sdc     ONLINE

   pool: old
     id: 42
  state: UNAVAIL
status: One or more devices are missing from the system.
";
        let p = parse_importable(out).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].name, "tank");
        assert_eq!(p[0].guid, 1234567890123456789);
        assert_eq!(p[1].state, "UNAVAIL");
        assert!(
            parse_importable("no pools available to import\n")
                .unwrap()
                .is_empty()
        );
    }
}
