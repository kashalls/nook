use std::collections::BTreeMap;

use crate::{Importable, PoolStatus, Scan, Vdev};

const GROUPS: &[&str] = &["spares", "logs", "cache", "special", "dedup"];

fn err(detail: impl Into<String>) -> String {
    detail.into()
}

/// Parse `zpool status -P -p <pool>` for one pool.
pub fn parse_status(out: &str) -> Result<PoolStatus, String> {
    let mut state = None;
    let mut scan = None;
    let mut expand = None;
    let mut errors = None;
    let mut lines = out.lines().peekable();
    let mut table = Vec::new();

    while let Some(line) = lines.next() {
        let t = line.trim_start();
        if let Some(v) = t.strip_prefix("state:") {
            state = Some(v.trim().to_string());
        } else if let Some((slot, v)) = [("scan:", &mut scan), ("expand:", &mut expand)]
            .into_iter()
            .find_map(|(k, slot)| t.strip_prefix(k).map(|v| (slot, v)))
        {
            // These can wrap onto indented continuation lines.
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
            *slot = Some(s);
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

    // The first top-level row is always the pool itself, whatever it is named;
    // any later ones are auxiliary group headers.
    if rows[0].0 != 0 {
        return Err(err(format!(
            "unexpected indentation at {:?}",
            rows[0].1.name
        )));
    }
    let (vdevs, mut i) = build(&rows, 1, 1)?;
    let mut groups = BTreeMap::new();
    while i < rows.len() {
        let (depth, ref node) = rows[i];
        if depth != 0 || !GROUPS.contains(&node.name.as_str()) {
            return Err(err(format!("unexpected top-level row {:?}", node.name)));
        }
        let (children, next) = build(&rows, i + 1, 1)?;
        groups.insert(node.name.clone(), children);
        i = next;
    }

    Ok(PoolStatus {
        state,
        scan,
        expand,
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

/// Parse `zpool import` (no arguments): the pools available to import and the
/// device names listed in each pool's config.
pub fn parse_importable(out: &str) -> Result<Vec<Importable>, String> {
    #[derive(Default)]
    struct Partial {
        name: String,
        guid: Option<u64>,
        state: Option<String>,
        status: Option<String>,
        in_status: bool,
        devices: Vec<String>,
        in_config: bool,
    }
    fn finish(p: Option<Partial>, pools: &mut Vec<Importable>) {
        if let Some(Partial {
            name,
            guid: Some(guid),
            state: Some(state),
            status,
            devices,
            ..
        }) = p
        {
            pools.push(Importable {
                name,
                guid,
                state,
                status,
                devices,
            });
        }
    }

    let mut pools = Vec::new();
    let mut cur: Option<Partial> = None;
    for line in out.lines() {
        let t = line.trim();
        if let Some(v) = t.strip_prefix("pool:") {
            finish(cur.take(), &mut pools);
            cur = Some(Partial {
                name: v.trim().to_string(),
                ..Partial::default()
            });
        } else if let Some(c) = cur.as_mut() {
            if let Some(v) = t.strip_prefix("id:") {
                c.guid = Some(
                    v.trim()
                        .parse()
                        .map_err(|_| err(format!("bad pool id {v:?}")))?,
                );
            } else if let Some(v) = t.strip_prefix("state:") {
                c.state = Some(v.trim().to_string());
            } else if let Some(v) = t.strip_prefix("status:") {
                c.status = Some(v.trim().to_string());
                c.in_status = true;
            } else if ["action:", "see:", "config:"]
                .iter()
                .any(|k| t.starts_with(k))
            {
                c.in_status = false;
                c.in_config = t == "config:";
            } else if c.in_status
                && !t.is_empty()
                && let Some(status) = &mut c.status
            {
                *status += " ";
                *status += t;
            } else if c.in_config
                && line.starts_with('\t')
                && let Some(dev) = t.split_whitespace().next()
            {
                c.devices.push(dev.to_string());
            }
        }
    }
    finish(cur, &mut pools);
    Ok(pools)
}

/// Parse `zpool status -j --json-int <pool>` for that pool's latest scan.
pub fn parse_scan(out: &str, pool: &str) -> Result<Option<Scan>, String> {
    let v: serde_json::Value = serde_json::from_str(out).map_err(|e| err(e.to_string()))?;
    let p = v
        .get("pools")
        .and_then(|p| p.get(pool))
        .ok_or_else(|| err(format!("no pool {pool} in the output")))?;
    let Some(scan) = p.get("scan_stats") else {
        return Ok(None);
    };
    let text = |k: &str| {
        scan.get(k)
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| err(format!("scan_stats.{k} is missing")))
    };
    let num = |k: &str| {
        scan.get(k)
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| err(format!("scan_stats.{k} is missing or not a number")))
    };
    let function = text("function")?;
    if function == "NONE" {
        return Ok(None);
    }
    Ok(Some(Scan {
        function,
        state: text("state")?,
        start_time: num("start_time")?,
        end_time: num("end_time")?,
        to_examine: num("to_examine")?,
        issued: num("issued")?,
        errors: num("errors")?,
    }))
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
    fn pool_named_like_a_group_header() {
        let out = "  pool: logs
 state: ONLINE
config:

\tNAME          STATE     READ WRITE CKSUM
\tlogs          ONLINE       0     0     0
\t  /dev/sdb1   ONLINE       0     0     0
\t  /dev/sdc1   ONLINE       0     0     0
\tlogs
\t  /dev/nvme0n1p1  ONLINE   0     0     0

errors: No known data errors
";
        let s = parse_status(out).unwrap();
        assert_eq!(s.vdevs.len(), 2);
        assert_eq!(s.groups["logs"][0].name, "/dev/nvme0n1p1");
        assert_eq!(s.device_paths().len(), 3);
    }

    #[test]
    fn parses_draid_special_dedup_and_replacing() {
        let out = "  pool: big
 state: ONLINE
  scan: resilver in progress since Sat Dec 12 10:00:00 2026
config:

\tNAME                     STATE     READ WRITE CKSUM
\tbig                      ONLINE       0     0     0
\t  draid2:4d:6c:1s-0      ONLINE       0     0     0
\t    /dev/sda1            ONLINE       0     0     0
\t    replacing-1          ONLINE       0     0     0
\t      /dev/sdb1          ONLINE       0     0     0
\t      /dev/sdh1          ONLINE       0     0     0  (resilvering)
\t    /dev/sdc1            ONLINE       0     0     0
\tspecial
\t  mirror-1               ONLINE       0     0     0
\t    /dev/nvme0n1p2       ONLINE       0     0     0
\t    /dev/nvme1n1p2       ONLINE       0     0     0
\tdedup
\t  /dev/nvme2n1           ONLINE       0     0     0
\tspares
\t  draid2-0-0             AVAIL

errors: No known data errors
";
        let s = parse_status(out).unwrap();
        assert_eq!(s.vdevs[0].name, "draid2:4d:6c:1s-0");
        let replacing = &s.vdevs[0].children[1];
        assert_eq!(replacing.children[1].note.as_deref(), Some("(resilvering)"));
        assert_eq!(s.groups["special"][0].children.len(), 2);
        assert_eq!(s.groups["dedup"][0].name, "/dev/nvme2n1");
        assert_eq!(s.spares()[0].state, "AVAIL");
        assert_eq!(s.device_paths().len(), 8);
        assert!(s.resilvering());
        assert!(
            !parse_status(RAIDZ2_WITH_SPARE_IN_USE)
                .unwrap()
                .resilvering(),
            "a finished resilver"
        );
        let started = out.replace("resilver in progress", "scrub in progress");
        assert!(parse_status(&started).unwrap().resilvering());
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
status: The pool uses the following feature(s) not supported on this system:
\tcom.example:new (Something new)
action: The pool cannot be imported.
";
        let p = parse_importable(out).unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0].name, "tank");
        assert_eq!(p[0].guid, 1234567890123456789);
        assert_eq!(p[0].status, None);
        assert_eq!(p[1].state, "UNAVAIL");
        assert_eq!(
            p[1].status.as_deref(),
            Some(
                "The pool uses the following feature(s) not supported on this system: com.example:new (Something new)"
            )
        );
        assert_eq!(p[0].devices, ["tank", "mirror-0", "sdb", "sdc"]);
        assert!(p[1].devices.is_empty());
        assert!(
            parse_importable("no pools available to import\n")
                .unwrap()
                .is_empty()
        );
    }

    const SCRUBBED: &str = r#"{"output_version":{"command":"zpool status","vers_major":0,"vers_minor":1},
      "pools":{"tank":{"name":"tank","state":"ONLINE","scan_stats":{"function":"SCRUB","state":"FINISHED",
      "start_time":1765536000,"end_time":1765539723,"to_examine":2147483648,"examined":2147483648,
      "skipped":0,"processed":0,"errors":0,"bytes_per_scan":0,"pass_start":1765536000,"scrub_pause":0,
      "scrub_spent_paused":0,"issued_bytes_per_scan":0,"issued":2147483648}}}}"#;

    #[test]
    fn scan_stats_come_from_the_named_pool() {
        let scan = super::parse_scan(SCRUBBED, "tank").unwrap().unwrap();
        assert_eq!(scan.function, "SCRUB");
        assert_eq!(scan.state, "FINISHED");
        assert_eq!(scan.end_time, 1_765_539_723);
        assert_eq!(scan.issued, 2_147_483_648);
        assert!(super::parse_scan(SCRUBBED, "other").is_err());
    }

    #[test]
    fn a_pool_never_scanned_has_no_scan() {
        let none = r#"{"pools":{"tank":{"name":"tank"}}}"#;
        assert_eq!(super::parse_scan(none, "tank").unwrap(), None);
        let func_none = r#"{"pools":{"tank":{"scan_stats":{"function":"NONE","state":"NONE"}}}}"#;
        assert_eq!(super::parse_scan(func_none, "tank").unwrap(), None);
    }

    #[test]
    fn scan_numbers_must_be_numbers() {
        let strings = SCRUBBED.replace(
            "\"end_time\":1765539723",
            "\"end_time\":\"Sat Dec 12 11:02:03 2026\"",
        );
        assert!(super::parse_scan(&strings, "tank").is_err());
    }

    #[test]
    fn a_raidz_expansion_is_read_apart_from_the_scan() {
        let with = |expand: &str| {
            format!(
                "  pool: tank\n state: ONLINE\n  scan: scrub repaired 0B in 00:00:01 with 0 errors on Sat Dec 12 10:00:00 2026\n\
                 expand: {expand}\nconfig:\n\n\tNAME STATE READ WRITE CKSUM\n\ttank ONLINE 0 0 0\n\t  /d/a ONLINE 0 0 0\n\n\
                 errors: No known data errors\n"
            )
        };
        let now = with(
            "expansion of raidz1-0 in progress since Sat Dec 12 10:00:00 2026\n\t1.2G / 3G copied at 100M/s, 40.00% done, 00:00:18 to go",
        );
        let now = parse_status(&now).unwrap();
        assert!(now.expanding() && !now.resilvering());
        assert!(now.expand.unwrap().ends_with("00:00:18 to go"));
        assert!(now.scan.unwrap().ends_with("2026"));
        let done = "expanded raidz1-0 copied 1.34G in 00:00:05, on Sat Dec 12 10:00:00 2026";
        assert!(!parse_status(&with(done)).unwrap().expanding());
    }
}
