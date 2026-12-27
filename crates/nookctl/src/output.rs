//! Human-readable rendering of API responses.

use std::fmt::{self, Write};
use std::io::{self, Write as _};
use std::sync::mpsc;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use nook_api::v1alpha1::snapshot::MadeBy;
use nook_api::v1alpha1::{self, Disk, Pool, PoolsResponse, Snapshot, Vdev};
use nook_plan::Plan;

fn put(text: fmt::Arguments) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_fmt(text).and_then(|()| stdout.flush())
}

/// Write a line to stdout that must arrive: any failure is the caller's. An
/// error means that it isn't going to arrive later either.
///
/// It gives up after ten seconds on a reader that takes nothing. The write
/// doesn't block, so there is none left to succeed afterwards. A line this short
/// goes into a pipe whole or not at all.
#[cfg(unix)]
pub fn deliver(line: String) -> io::Result<()> {
    use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
    use rustix::io::Errno;

    let stdout = io::stdout().lock();
    let flags = fcntl_getfl(&stdout)?;
    fcntl_setfl(&stdout, flags | OFlags::NONBLOCK)?;
    let line = format!("{line}\n");
    let mut rest = line.as_bytes();
    let deadline = Instant::now() + Duration::from_secs(10);
    let written = loop {
        if rest.is_empty() {
            break Ok(());
        }
        match rustix::io::write(&stdout, rest) {
            Ok(n) => rest = &rest[n..],
            Err(Errno::INTR) => {}
            Err(Errno::AGAIN) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(Errno::AGAIN) => {
                break Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "nothing took it in time",
                ));
            }
            Err(e) => break Err(e.into()),
        }
    };
    // The terminal or pipe may be shared with whatever started this command.
    let _ = fcntl_setfl(&stdout, flags);
    written
}

/// As above, but the write waits as long as it takes.
#[cfg(not(unix))]
pub fn deliver(line: String) -> io::Result<()> {
    put(format_args!("{line}\n"))
}

/// Write to stdout, for `out!` and `outln!`. False if the reader has gone;
/// any other failure ends the command, as output would be missing.
pub fn write(text: fmt::Arguments) -> bool {
    match put(text) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => false,
        Err(e) => {
            notice(format!("error: writing output: {e}"));
            std::process::exit(1);
        }
    }
}

/// Say something on stderr that the command can do without. A full pipe would
/// block it for good, so it gets a moment and is then left behind.
pub fn notice(text: String) {
    let (done, written) = mpsc::channel();
    let thread = std::thread::Builder::new().spawn(move || {
        let _ = writeln!(io::stderr(), "{text}");
        let _ = done.send(());
    });
    if thread.is_ok() {
        let _ = written.recv_timeout(Duration::from_secs(1));
    }
}

pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

/// Left-aligned columns separated by two spaces.
pub fn table(header: &[&str], rows: &[Vec<String>]) -> String {
    let mut widths: Vec<usize> = header.iter().map(|h| h.len()).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            widths[i] = widths[i].max(c.chars().count());
        }
    }
    let line = |cells: Vec<&str>| {
        let s: Vec<String> = cells
            .iter()
            .zip(&widths)
            .map(|(c, w)| format!("{c:<w$}"))
            .collect();
        s.join("  ").trim_end().to_string()
    };
    let mut out = line(header.to_vec());
    for r in rows {
        out.push('\n');
        out.push_str(&line(r.iter().map(String::as_str).collect()));
    }
    out.push('\n');
    out
}

pub fn dash(s: &str) -> String {
    if s.is_empty() { "-".into() } else { s.into() }
}

pub fn devices(found: &[v1alpha1::Device]) -> String {
    if found.is_empty() {
        return "no devices that a workload could use\n".into();
    }
    let rows: Vec<_> = found
        .iter()
        .map(|d| {
            vec![
                d.path.clone(),
                d.kind.clone(),
                dash(&d.driver),
                dash(&d.workloads.join(", ")),
            ]
        })
        .collect();
    table(&["DEVICE", "KIND", "DRIVER", "USED BY"], &rows)
}

/// One line: when, how serious, what.
pub fn event(e: &v1alpha1::Event) -> String {
    let severity = match e.severity() {
        v1alpha1::Severity::Critical => "CRITICAL",
        v1alpha1::Severity::Warning => "WARNING",
        _ => "INFO",
    };
    format!(
        "{}  {severity:<8}  {}",
        nook_api::events::utc(e.time),
        e.message
    )
}

pub fn disks(disks: &[Disk]) -> String {
    let enclosures: std::collections::BTreeSet<&str> = disks
        .iter()
        .filter_map(|d| Some(d.bay.as_ref()?.enclosure.as_str()))
        .collect();
    let bay = |d: &Disk| match &d.bay {
        Some(b) if enclosures.len() > 1 && !b.enclosure.is_empty() => {
            format!("{}/{}", b.enclosure, b.slot)
        }
        Some(b) => b.slot.clone(),
        None => String::new(),
    };
    let rows: Vec<Vec<String>> = disks
        .iter()
        .map(|d| {
            vec![
                d.name.clone(),
                bytes(d.size_bytes),
                dash(&d.wwn),
                dash(&d.serial),
                dash(&d.model),
                dash(&d.member_of),
                dash(&bay(d)),
                nook_api::events::health(d.smart.as_ref()),
            ]
        })
        .collect();
    table(
        &[
            "NAME", "SIZE", "WWN", "SERIAL", "MODEL", "POOL", "BAY", "HEALTH",
        ],
        &rows,
    )
}

fn vdev_rows(v: &Vdev, depth: usize, rows: &mut Vec<Vec<String>>) {
    let mut name = format!("{}{}", "  ".repeat(depth), v.name);
    if !v.note.is_empty() {
        name = format!("{name} ({})", v.note);
    }
    rows.push(vec![
        name,
        v.state.clone(),
        v.read_errors.to_string(),
        v.write_errors.to_string(),
        v.checksum_errors.to_string(),
    ]);
    for c in &v.children {
        vdev_rows(c, depth + 1, rows);
    }
}

fn pool(p: &Pool) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "pool:   {} (guid {})", p.name, p.guid);
    let _ = writeln!(
        out,
        "health: {}{}",
        p.health,
        if p.read_only { ", read-only" } else { "" }
    );
    let _ = writeln!(
        out,
        "space:  {} used of {} ({} free)",
        bytes(p.allocated),
        bytes(p.size),
        bytes(p.free)
    );
    if !p.scan.is_empty() {
        let _ = writeln!(out, "scan:   {}", p.scan);
    }
    if !p.expand.is_empty() {
        let _ = writeln!(out, "expand: {}", p.expand);
    }
    if !p.errors.is_empty() {
        let _ = writeln!(out, "errors: {}", p.errors);
    }
    let mut rows = Vec::new();
    for v in &p.vdevs {
        vdev_rows(v, 1, &mut rows);
    }
    for g in &p.groups {
        rows.push(vec![
            format!("  {}", g.name),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ]);
        for v in &g.vdevs {
            vdev_rows(v, 2, &mut rows);
        }
    }
    out.push('\n');
    out.push_str(&table(
        &["DEVICE", "STATE", "READ", "WRITE", "CKSUM"],
        &rows,
    ));
    out
}

pub fn pools(r: &PoolsResponse) -> String {
    let mut parts: Vec<String> = r.pools.iter().map(pool).collect();
    if r.pools.is_empty() {
        parts.push("no pools imported\n".into());
    }
    if !r.importable.is_empty() {
        let rows: Vec<Vec<String>> = r
            .importable
            .iter()
            .map(|i| vec![i.name.clone(), i.guid.to_string(), i.state.clone()])
            .collect();
        parts.push(format!(
            "importable pools (not imported):\n{}",
            table(&["NAME", "GUID", "STATE"], &rows)
        ));
    }
    parts.join("\n")
}

pub fn snapshots(all: &[Snapshot]) -> String {
    if all.is_empty() {
        return "no snapshots\n".into();
    }
    let rows: Vec<Vec<String>> = all
        .iter()
        .map(|s| {
            vec![
                s.name.clone(),
                nook_api::events::utc(s.created),
                bytes(s.used),
                bytes(s.referenced),
                match &s.made_by {
                    Some(MadeBy::Policy(kind)) => format!("{kind} policy"),
                    Some(MadeBy::Update(workload)) => format!("update of {workload}"),
                    None => "-".into(),
                },
            ]
        })
        .collect();
    table(&["NAME", "CREATED", "USED", "REFERENCED", "MADE BY"], &rows)
}

pub fn plan(p: &Plan) -> String {
    let mut out = String::new();
    if p.steps.is_empty() {
        out.push_str("No changes: the host matches the config.\n");
    } else {
        let _ = writeln!(out, "Plan {}:", p.hash);
        for (i, s) in p.steps.iter().enumerate() {
            let mark = if s.destructive() { "!" } else { " " };
            let _ = writeln!(out, " {mark} {:>2}. {s}", i + 1);
        }
        if p.needs_approval() {
            out.push_str("\nSteps marked ! destroy data or can't be undone.\n");
        }
    }
    if !p.warnings.is_empty() {
        out.push_str("\nWarnings:\n");
        for w in &p.warnings {
            let _ = writeln!(out, "  - {w}");
        }
    }
    if !p.blockers.is_empty() {
        out.push_str("\nBlocked, nothing will be applied:\n");
        for b in &p.blockers {
            let _ = writeln!(out, "  - {b}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn humanizes_bytes() {
        assert_eq!(bytes(512), "512 B");
        assert_eq!(bytes(1536), "1.5 KiB");
        assert_eq!(bytes(12 << 40), "12.0 TiB");
    }

    #[test]
    fn aligns_tables() {
        let t = table(&["A", "LONGER"], &[vec!["xyz".into(), "1".into()]]);
        assert_eq!(t, "A    LONGER\nxyz  1\n");
    }

    #[test]
    fn snapshots_show_what_made_them() {
        assert_eq!(snapshots(&[]), "no snapshots\n");
        let snapshot = |name: &str, made_by| Snapshot {
            name: name.into(),
            created: 1_797_139_815,
            used: 0,
            referenced: 3 << 30,
            made_by,
        };
        assert_eq!(
            snapshots(&[
                snapshot("t/a@nook-daily-1", Some(MadeBy::Policy("daily".into()))),
                snapshot("t/a@nook-update-web-1", Some(MadeBy::Update("web".into()))),
                snapshot("t/a@mine", None),
            ]),
            "NAME                   CREATED               USED  REFERENCED  MADE BY\n\
             t/a@nook-daily-1       2026-12-13 05:30:15Z  0 B   3.0 GiB     daily policy\n\
             t/a@nook-update-web-1  2026-12-13 05:30:15Z  0 B   3.0 GiB     update of web\n\
             t/a@mine               2026-12-13 05:30:15Z  0 B   3.0 GiB     -\n"
        );
    }

    #[test]
    fn renders_plans() {
        let p = Plan::new(
            vec![nook_plan::Step::ImportPool {
                pool: "tank".into(),
                guid: 1,
                read_only: true,
            }],
            vec!["nope".into()],
            vec!["careful".into()],
        );
        let s = plan(&p);
        assert!(s.contains("import pool tank (guid 1) read-only"), "{s}");
        assert!(s.contains("Warnings:\n  - careful"), "{s}");
        assert!(s.contains("Blocked"), "{s}");
        assert!(!s.contains("Steps marked !"), "{s}");
    }
}
