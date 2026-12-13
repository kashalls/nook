//! `tarnctl dashboard`: a live view of one host, refreshed by polling the API.
//!
//! Until the host has an event stream, the change log is what this client
//! notices between two polls, so anything that comes and goes within one
//! interval is missed.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Cell, List, ListItem, Paragraph, Row, Table, TableState};
use tarn_api::TarnClient;
use tarn_api::v1alpha1::{
    Disk, DisksRequest, Importable, Pool, PoolsRequest, Vdev, VersionRequest, VersionResponse,
};
use tokio::sync::mpsc;
use tonic::transport::Channel;

use crate::output::bytes;

const LOG_LINES: usize = 200;

/// Everything one poll of the host returns.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    pub host: VersionResponse,
    pub pools: Vec<Pool>,
    pub importable: Vec<Importable>,
    pub disks: Vec<Disk>,
}

async fn fetch(c: &mut TarnClient<Channel>) -> Result<Snapshot, String> {
    let msg = |s: tonic::Status| s.message().to_string();
    let host = c
        .version(VersionRequest {})
        .await
        .map_err(msg)?
        .into_inner();
    let pools = c.pools(PoolsRequest {}).await.map_err(msg)?.into_inner();
    let disks = c.disks(DisksRequest {}).await.map_err(msg)?.into_inner();
    Ok(Snapshot {
        host,
        pools: pools.pools,
        importable: pools.importable,
        disks: disks.disks,
    })
}

/// A scan line reduced to what changes rarely: "scrub in progress", "scrub
/// finished", and so on, without the progress figures that change every poll.
fn scan_phase(scan: &str) -> String {
    let kind = scan.split_whitespace().next().unwrap_or_default();
    let kind = if kind == "resilvered" {
        "resilver"
    } else {
        kind
    };
    if scan.contains("in progress") {
        format!("{kind} in progress")
    } else if scan.contains("canceled") {
        format!("{kind} canceled")
    } else if scan.starts_with("scrub repaired") || scan.starts_with("resilvered") {
        format!("{kind} finished")
    } else {
        kind.to_string()
    }
}

#[derive(Debug, PartialEq)]
struct VdevState {
    state: String,
    errors: [u64; 3],
}

/// Every vdev of every pool, keyed by its path from the pool down.
fn vdevs(pools: &[Pool]) -> BTreeMap<String, VdevState> {
    fn walk(prefix: &str, v: &Vdev, out: &mut BTreeMap<String, VdevState>) {
        let path = format!("{prefix}/{}", v.name);
        for c in &v.children {
            walk(&path, c, out);
        }
        out.insert(
            path,
            VdevState {
                state: v.state.clone(),
                errors: [v.read_errors, v.write_errors, v.checksum_errors],
            },
        );
    }
    let mut out = BTreeMap::new();
    for p in pools {
        for v in &p.vdevs {
            walk(&p.name, v, &mut out);
        }
        for g in &p.groups {
            for v in &g.vdevs {
                walk(&format!("{}/{}", p.name, g.name), v, &mut out);
            }
        }
    }
    out
}

/// What changed between two polls, in words.
pub fn changes(old: &Snapshot, new: &Snapshot) -> Vec<String> {
    let mut out = Vec::new();

    let old_pools: BTreeMap<&str, &Pool> = old.pools.iter().map(|p| (p.name.as_str(), p)).collect();
    let new_pools: BTreeMap<&str, &Pool> = new.pools.iter().map(|p| (p.name.as_str(), p)).collect();
    for (name, p) in &new_pools {
        match old_pools.get(name) {
            None => out.push(format!("pool {name} imported ({})", p.health)),
            Some(o) => {
                if o.health != p.health {
                    out.push(format!("pool {name}: {} -> {}", o.health, p.health));
                }
                let (was, now) = (scan_phase(&o.scan), scan_phase(&p.scan));
                if was != now && !now.is_empty() {
                    out.push(format!("pool {name}: {now}"));
                }
                if o.errors != p.errors && !p.errors.is_empty() {
                    out.push(format!("pool {name}: {}", p.errors));
                }
            }
        }
    }
    for name in old_pools.keys().filter(|n| !new_pools.contains_key(*n)) {
        out.push(format!("pool {name} is no longer imported"));
    }

    let (old_v, new_v) = (vdevs(&old.pools), vdevs(&new.pools));
    for (path, v) in &new_v {
        let Some(o) = old_v.get(path) else { continue };
        if o.state != v.state {
            out.push(format!("{path}: {} -> {}", o.state, v.state));
        }
        for (i, kind) in ["read", "write", "checksum"].iter().enumerate() {
            if v.errors[i] > o.errors[i] {
                out.push(format!(
                    "{path}: +{} {kind} errors",
                    v.errors[i] - o.errors[i]
                ));
            }
        }
    }

    let old_d: BTreeMap<&str, &Disk> = old.disks.iter().map(|d| (d.name.as_str(), d)).collect();
    let new_d: BTreeMap<&str, &Disk> = new.disks.iter().map(|d| (d.name.as_str(), d)).collect();
    for (name, d) in &new_d {
        match old_d.get(name) {
            None => out.push(format!(
                "disk {name} attached ({}, {})",
                bytes(d.size_bytes),
                if d.model.is_empty() {
                    "unknown model"
                } else {
                    &d.model
                }
            )),
            Some(o) if o.member_of != d.member_of => {
                out.push(match (o.member_of.as_str(), d.member_of.as_str()) {
                    ("", now) => format!("disk {name} joined pool {now}"),
                    (was, "") => format!("disk {name} left pool {was}"),
                    (was, now) => format!("disk {name} moved from pool {was} to {now}"),
                })
            }
            Some(_) => {}
        }
    }
    for name in old_d.keys().filter(|n| !new_d.contains_key(*n)) {
        out.push(format!("disk {name} removed"));
    }
    out
}

/// "HH:MM:SSZ" for a moment, in UTC.
fn clock(t: SystemTime) -> String {
    let s = t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() % 86_400;
    format!("{:02}:{:02}:{:02}Z", s / 3600, s / 60 % 60, s % 60)
}

pub struct State {
    endpoint: String,
    interval: Duration,
    snap: Option<Snapshot>,
    updated: Option<SystemTime>,
    error: Option<String>,
    log: VecDeque<(String, String)>,
    selected: usize,
}

impl State {
    pub fn new(endpoint: impl Into<String>, interval: Duration) -> Self {
        Self {
            endpoint: endpoint.into(),
            interval,
            snap: None,
            updated: None,
            error: None,
            log: VecDeque::new(),
            selected: 0,
        }
    }

    fn note(&mut self, at: SystemTime, msg: String) {
        self.log.push_front((clock(at), msg));
        self.log.truncate(LOG_LINES);
    }

    pub fn update(&mut self, result: Result<Snapshot, String>, at: SystemTime) {
        match result {
            Ok(snap) => {
                if self.error.take().is_some() {
                    self.note(at, "reconnected".into());
                }
                if let Some(old) = &self.snap {
                    for c in changes(old, &snap) {
                        self.note(at, c);
                    }
                }
                self.selected = self.selected.min(snap.pools.len().saturating_sub(1));
                self.snap = Some(snap);
                self.updated = Some(at);
            }
            Err(e) => {
                if self.error.is_none() {
                    self.note(at, format!("lost contact: {e}"));
                }
                self.error = Some(e);
            }
        }
    }

    fn select(&mut self, delta: isize) {
        let n = self.snap.as_ref().map_or(0, |s| s.pools.len());
        if n > 0 {
            self.selected = self.selected.saturating_add_signed(delta).min(n - 1);
        }
    }
}

fn health_style(health: &str) -> Style {
    match health {
        "ONLINE" => Style::new().fg(Color::Green),
        "DEGRADED" => Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD),
        "FAULTED" | "UNAVAIL" | "REMOVED" | "SUSPENDED" | "OFFLINE" => {
            Style::new().fg(Color::Red).add_modifier(Modifier::BOLD)
        }
        _ => Style::new(),
    }
}

fn header(state: &State) -> Paragraph<'static> {
    let mut spans = vec![Span::from(" tarn ").bold().reversed(), Span::raw(" ")];
    match &state.snap {
        Some(s) => spans.extend([
            Span::from(s.host.hostname.clone()).bold(),
            Span::raw(format!("  {}  version {}", state.endpoint, s.host.version)),
        ]),
        None => spans.push(Span::raw(state.endpoint.clone())),
    }
    let status = match (&state.error, state.updated) {
        (Some(e), Some(t)) => Span::from(format!("disconnected since {}: {e}", clock(t)))
            .red()
            .bold(),
        (Some(e), None) => Span::from(format!("can't reach the host: {e}"))
            .red()
            .bold(),
        (None, Some(t)) => Span::raw(format!(
            "updated {}, every {}s",
            clock(t),
            state.interval.as_secs()
        )),
        (None, None) => Span::raw("connecting..."),
    };
    Paragraph::new(vec![Line::from(spans), Line::from(status)])
}

fn pools_table(snap: &Snapshot) -> Table<'static> {
    let rows = snap.pools.iter().map(|p| {
        let pct = (p.allocated * 100).checked_div(p.size).unwrap_or(0);
        let scan = scan_phase(&p.scan);
        Row::new(vec![
            Cell::from(p.name.clone()),
            Cell::from(p.health.clone()).style(health_style(&p.health)),
            Cell::from(format!(
                "{} / {} ({pct}%)",
                bytes(p.allocated),
                bytes(p.size)
            )),
            Cell::from(if scan.is_empty() { "-".into() } else { scan }),
        ])
    });
    let title = match snap.importable.len() {
        0 => " Pools ".to_string(),
        n => format!(" Pools ({n} more can be imported) "),
    };
    Table::new(
        rows,
        [
            Constraint::Length(14),
            Constraint::Length(10),
            Constraint::Length(28),
            Constraint::Fill(1),
        ],
    )
    .header(Row::new(["NAME", "HEALTH", "USED", "SCAN"]).bold())
    .row_highlight_style(Style::new().reversed())
    .block(Block::bordered().title(title))
}

fn vdev_table(pool: Option<&Pool>) -> Table<'static> {
    fn rows(v: &Vdev, depth: usize, out: &mut Vec<Row<'static>>) {
        let mut name = format!("{}{}", "  ".repeat(depth), v.name);
        if !v.note.is_empty() {
            name = format!("{name} ({})", v.note);
        }
        let errs = [v.read_errors, v.write_errors, v.checksum_errors];
        let err_style = if errs.iter().any(|e| *e > 0) {
            Style::new().fg(Color::Red)
        } else {
            Style::new()
        };
        out.push(Row::new(vec![
            Cell::from(name),
            Cell::from(v.state.clone()).style(health_style(&v.state)),
            Cell::from(errs.map(|e| e.to_string()).join(" / ")).style(err_style),
        ]));
        for c in &v.children {
            rows(c, depth + 1, out);
        }
    }
    let mut out = Vec::new();
    let mut title = " Vdevs ".to_string();
    if let Some(p) = pool {
        title = format!(" {} ", p.name);
        for v in &p.vdevs {
            rows(v, 0, &mut out);
        }
        for g in &p.groups {
            out.push(Row::new(vec![Cell::from(g.name.clone()).italic()]));
            for v in &g.vdevs {
                rows(v, 1, &mut out);
            }
        }
        if !p.scan.is_empty() {
            out.push(Row::new(vec![
                Cell::from(format!("scan: {}", p.scan)).dim(),
            ]));
        }
        if !p.errors.is_empty() {
            out.push(Row::new(vec![
                Cell::from(format!("errors: {}", p.errors)).dim(),
            ]));
        }
    }
    Table::new(
        out,
        [
            Constraint::Fill(1),
            Constraint::Length(10),
            Constraint::Length(18),
        ],
    )
    .header(Row::new(["VDEV", "STATE", "READ / WRITE / CKSUM"]).bold())
    .block(Block::bordered().title(title))
}

fn disks_table(snap: &Snapshot) -> Table<'static> {
    let rows = snap.disks.iter().map(|d| {
        let id = if d.serial.is_empty() {
            &d.wwn
        } else {
            &d.serial
        };
        Row::new(vec![
            d.name.clone(),
            bytes(d.size_bytes),
            d.model.clone(),
            id.clone(),
            if d.member_of.is_empty() {
                "-".into()
            } else {
                d.member_of.clone()
            },
        ])
    });
    Table::new(
        rows,
        [
            Constraint::Length(8),
            Constraint::Length(10),
            Constraint::Fill(2),
            Constraint::Fill(2),
            Constraint::Fill(1),
        ],
    )
    .header(Row::new(["DISK", "SIZE", "MODEL", "SERIAL", "POOL"]).bold())
    .block(Block::bordered().title(format!(" Disks ({}) ", snap.disks.len())))
}

fn log_list(state: &State) -> List<'static> {
    let items = state.log.iter().map(|(at, msg)| {
        let bad = [
            "DEGRADED",
            "FAULTED",
            "UNAVAIL",
            "REMOVED",
            "errors",
            "removed",
            "lost",
            "no longer",
        ]
        .iter()
        .any(|w| msg.contains(w));
        let line = Line::from(vec![
            Span::from(format!("{at} ")).dim(),
            Span::raw(msg.clone()),
        ]);
        ListItem::new(if bad { line.yellow() } else { line })
    });
    List::new(items).block(Block::bordered().title(" Changes seen "))
}

pub fn draw(f: &mut Frame, state: &State) {
    let [head, body, foot] = Layout::vertical([
        Constraint::Length(2),
        Constraint::Fill(1),
        Constraint::Length(1),
    ])
    .areas(f.area());
    f.render_widget(header(state), head);
    f.render_widget(
        Line::from(" q quit   up/down select pool   r refresh now").dim(),
        foot,
    );

    let [left, right] =
        Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)]).areas(body);
    let [pools_area, vdevs_area] =
        Layout::vertical([Constraint::Length(pools_height(state)), Constraint::Fill(1)])
            .areas(left);
    let [disks_area, log_area] =
        Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(right);

    let Some(snap) = &state.snap else {
        f.render_widget(Block::bordered().title(" Pools "), pools_area);
        f.render_widget(log_list(state), log_area);
        return;
    };
    let mut ts = TableState::default().with_selected(Some(state.selected));
    f.render_stateful_widget(pools_table(snap), pools_area, &mut ts);
    f.render_widget(vdev_table(snap.pools.get(state.selected)), vdevs_area);
    f.render_widget(disks_table(snap), disks_area);
    f.render_widget(log_list(state), log_area);
}

fn pools_height(state: &State) -> u16 {
    let n = state.snap.as_ref().map_or(0, |s| s.pools.len()).max(1);
    u16::try_from(n + 3).unwrap_or(u16::MAX).min(12)
}

/// Run until the user quits.
pub async fn run(
    mut client: TarnClient<Channel>,
    endpoint: String,
    interval: Duration,
) -> anyhow::Result<()> {
    let (keys_tx, mut keys) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        while let Ok(ev) = event::read() {
            let code = match ev {
                Event::Key(k) if k.kind == KeyEventKind::Press => k.code,
                Event::Resize(..) => KeyCode::Null,
                _ => continue,
            };
            if keys_tx.send(code).is_err() {
                break;
            }
        }
    });

    let mut terminal = ratatui::init();
    let result = async {
        let mut state = State::new(endpoint, interval);
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let limit = interval.max(Duration::from_secs(5));
        loop {
            terminal.draw(|f| draw(f, &state))?;
            tokio::select! {
                _ = tick.tick() => {
                    let r = match tokio::time::timeout(limit, fetch(&mut client)).await {
                        Ok(r) => r,
                        Err(_) => Err(format!("no answer within {}s", limit.as_secs())),
                    };
                    state.update(r, SystemTime::now());
                }
                Some(key) = keys.recv() => match key {
                    KeyCode::Char('q') | KeyCode::Esc => break,
                    KeyCode::Up | KeyCode::Char('k') => state.select(-1),
                    KeyCode::Down | KeyCode::Char('j') => state.select(1),
                    KeyCode::Char('r') => tick.reset_immediately(),
                    _ => {}
                },
            }
        }
        anyhow::Ok(())
    }
    .await;
    ratatui::restore();
    result
}

#[cfg(test)]
mod tests {
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use tarn_api::v1alpha1::VdevGroup;

    use super::*;

    fn disk(name: &str, pool: &str) -> Disk {
        Disk {
            name: name.into(),
            serial: format!("SER-{name}"),
            model: "ST12000VN0007".into(),
            size_bytes: 12 << 40,
            member_of: pool.into(),
            ..Default::default()
        }
    }

    fn leaf(name: &str, state: &str, cksum: u64) -> Vdev {
        Vdev {
            name: name.into(),
            state: state.into(),
            checksum_errors: cksum,
            ..Default::default()
        }
    }

    fn snapshot(sdb_state: &str, health: &str, cksum: u64, scan: &str) -> Snapshot {
        Snapshot {
            host: VersionResponse {
                version: "0.1.0".into(),
                hostname: "nas".into(),
                ..Default::default()
            },
            pools: vec![Pool {
                name: "tank".into(),
                health: health.into(),
                size: 24 << 40,
                allocated: 6 << 40,
                scan: scan.into(),
                vdevs: vec![Vdev {
                    name: "mirror-0".into(),
                    state: health.into(),
                    children: vec![leaf("sda", "ONLINE", 0), leaf("sdb", sdb_state, cksum)],
                    ..Default::default()
                }],
                groups: vec![VdevGroup {
                    name: "spares".into(),
                    vdevs: vec![leaf("sdc", "AVAIL", 0)],
                }],
                ..Default::default()
            }],
            disks: vec![disk("sda", "tank"), disk("sdb", "tank"), disk("sdc", "")],
            ..Default::default()
        }
    }

    const SCRUBBING: &str = "scrub in progress since Sat Dec 12 10:00:00 2026 1.00G scanned at 100M/s, 500M issued at 50M/s, 2.00G total";

    #[test]
    fn a_failing_disk_shows_up_as_changes() {
        let before = snapshot("ONLINE", "ONLINE", 0, "");
        let after = snapshot("FAULTED", "DEGRADED", 3, "");
        assert_eq!(
            changes(&before, &after),
            [
                "pool tank: ONLINE -> DEGRADED",
                "tank/mirror-0: ONLINE -> DEGRADED",
                "tank/mirror-0/sdb: ONLINE -> FAULTED",
                "tank/mirror-0/sdb: +3 checksum errors",
            ]
        );
        assert!(changes(&after, &after).is_empty());
    }

    #[test]
    fn scans_are_reported_by_phase_not_by_progress() {
        let idle = snapshot("ONLINE", "ONLINE", 0, "");
        let started = snapshot("ONLINE", "ONLINE", 0, SCRUBBING);
        let further = snapshot(
            "ONLINE",
            "ONLINE",
            0,
            &SCRUBBING.replace("1.00G scanned", "1.50G scanned"),
        );
        let done = snapshot(
            "ONLINE",
            "ONLINE",
            0,
            "scrub repaired 0B in 01:02:03 with 0 errors on Sat Dec 12 11:02:03 2026",
        );
        assert_eq!(changes(&idle, &started), ["pool tank: scrub in progress"]);
        assert!(changes(&started, &further).is_empty());
        assert_eq!(changes(&further, &done), ["pool tank: scrub finished"]);
        assert_eq!(
            scan_phase("resilvered 7.72T in 1 days 02:11:09 with 0 errors"),
            "resilver finished"
        );
    }

    #[test]
    fn disks_and_pools_coming_and_going_are_reported() {
        let before = snapshot("ONLINE", "ONLINE", 0, "");
        let mut after = before.clone();
        after.disks.retain(|d| d.name != "sdc");
        after.disks.push(disk("sdd", ""));
        after.disks[0].member_of.clear();
        after.pools.clear();
        assert_eq!(
            changes(&before, &after),
            [
                "pool tank is no longer imported",
                "disk sda left pool tank",
                "disk sdd attached (12.0 TiB, ST12000VN0007)",
                "disk sdc removed",
            ]
        );
    }

    fn screen(state: &State) -> String {
        let mut t = Terminal::new(TestBackend::new(140, 30)).unwrap();
        t.draw(|f| draw(f, state)).unwrap();
        let buf = t.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn the_screen_shows_pools_vdevs_disks_and_changes() {
        let t0 = UNIX_EPOCH + Duration::from_secs(12 * 3600);
        let mut state = State::new("nas.lan:51000", Duration::from_secs(2));
        state.update(Ok(snapshot("ONLINE", "ONLINE", 0, "")), t0);
        state.update(
            Ok(snapshot("FAULTED", "DEGRADED", 3, SCRUBBING)),
            t0 + Duration::from_secs(2),
        );
        let s = screen(&state);
        for want in [
            "nas",
            "version 0.1.0",
            "updated 12:00:02Z, every 2s",
            "tank",
            "DEGRADED",
            "6.0 TiB / 24.0 TiB (25%)",
            "scrub in progress",
            "sdb",
            "FAULTED",
            "0 / 0 / 3",
            "spares",
            "SER-sdc",
            "12:00:02Z pool tank: ONLINE -> DEGRADED",
        ] {
            assert!(s.contains(want), "missing {want:?} in\n{s}");
        }

        state.update(
            Err("connection refused".into()),
            t0 + Duration::from_secs(4),
        );
        let s = screen(&state);
        assert!(
            s.contains("disconnected since 12:00:02Z: connection refused"),
            "{s}"
        );
        assert!(s.contains("lost contact: connection refused"), "{s}");
        state.update(
            Ok(snapshot("FAULTED", "DEGRADED", 3, SCRUBBING)),
            t0 + Duration::from_secs(6),
        );
        assert!(screen(&state).contains("reconnected"));
    }

    #[test]
    fn the_first_poll_failing_says_so() {
        let mut state = State::new("nas.lan:51000", Duration::from_secs(2));
        state.update(Err("tls handshake failed".into()), UNIX_EPOCH);
        assert!(screen(&state).contains("can't reach the host: tls handshake failed"));
    }
}
