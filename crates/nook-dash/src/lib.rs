//! The dashboard `nookctl dashboard` and a host's console both draw: load and
//! memory on top, the network under them, then pools.
//!
//! Its symbols are all in the Linux console's built-in font.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nook_api::v1alpha1::{
    Bay, Disk, Importable, Pool, SystemResponse, Vdev, VersionResponse, Workload,
};
use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, Cell, LineGauge, List, ListItem, Paragraph, Row, Sparkline, Table, TableState,
};

mod layout;

pub use layout::usage;

const LOG_LINES: usize = 200;
const HISTORY: usize = 240;

/// Everything one poll of the host returns.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    pub host: VersionResponse,
    /// `None` from a host too old to report it.
    pub system: Option<SystemResponse>,
    pub pools: Vec<Pool>,
    pub importable: Vec<Importable>,
    pub disks: Vec<Disk>,
    pub empty_bays: Vec<Bay>,
    pub workloads: Vec<Workload>,
}

pub use nook_api::events::bytes;

fn rate(per_sec: f64) -> String {
    format!("{}/s", bytes(per_sec as u64))
}

pub fn duration(secs: u64) -> String {
    let (d, h, m) = (secs / 86400, secs / 3600 % 24, secs / 60 % 60);
    match (d, h) {
        (0, 0) => format!("{m}m"),
        (0, _) => format!("{h}h {m}m"),
        _ => format!("{d}d {h}h"),
    }
}

/// The host as of the last poll, what changed between polls, and rates worked
/// out from the last two.
#[derive(Default)]
pub struct Dashboard {
    snap: Option<Snapshot>,
    updated: Option<SystemTime>,
    error: Option<String>,
    log: VecDeque<(String, String)>,
    /// The host sends its own events, so polls aren't compared for changes.
    server_events: bool,
    selected: usize,
    /// Show how the disks are laid out instead of the tables.
    layout: bool,
    cpu: Option<f64>,
    net: BTreeMap<String, (f64, f64)>,
    cpu_history: VecDeque<u64>,
    net_history: VecDeque<u64>,
}

fn push(h: &mut VecDeque<u64>, v: u64) {
    h.push_back(v);
    if h.len() > HISTORY {
        h.pop_front();
    }
}

impl Dashboard {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> Option<&Snapshot> {
        self.snap.as_ref()
    }

    /// An event from the host's event stream.
    pub fn event(&mut self, e: &nook_api::v1alpha1::Event) {
        self.server_events = true;
        self.note(UNIX_EPOCH + Duration::from_secs(e.time), e.message.clone());
    }

    fn note(&mut self, at: SystemTime, msg: String) {
        self.log.push_front((clock(at), msg));
        self.log.truncate(LOG_LINES);
    }

    fn rates(&mut self, old: &SystemResponse, new: &SystemResponse, secs: f64) {
        let busy = new.cpu_busy_ticks.saturating_sub(old.cpu_busy_ticks) as f64;
        let total = new.cpu_total_ticks.saturating_sub(old.cpu_total_ticks) as f64;
        if total > 0.0 {
            let pct = (busy / total * 100.0).clamp(0.0, 100.0);
            self.cpu = Some(pct);
            push(&mut self.cpu_history, pct.round() as u64);
        }
        if secs <= 0.0 {
            return;
        }
        self.net.clear();
        let mut all = 0.0;
        for i in &new.interfaces {
            if let Some(o) = old.interfaces.iter().find(|o| o.name == i.name) {
                let rx = i.rx_bytes.saturating_sub(o.rx_bytes) as f64 / secs;
                let tx = i.tx_bytes.saturating_sub(o.tx_bytes) as f64 / secs;
                all += rx + tx;
                self.net.insert(i.name.clone(), (rx, tx));
            }
        }
        push(&mut self.net_history, all as u64);
    }

    pub fn update(&mut self, result: Result<Snapshot, String>, at: SystemTime) {
        match result {
            Ok(snap) => {
                if self.error.take().is_some() {
                    self.note(at, "reconnected".into());
                }
                if let Some(old) = self.snap.take() {
                    if !self.server_events {
                        for c in changes(&old, &snap) {
                            self.note(at, c);
                        }
                    }
                    if let (Some(o), Some(n), Some(t)) = (&old.system, &snap.system, self.updated) {
                        let secs = at.duration_since(t).unwrap_or_default().as_secs_f64();
                        self.rates(o, n, secs);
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

    pub fn toggle_layout(&mut self) {
        self.layout = !self.layout;
    }

    pub fn select(&mut self, delta: isize) {
        let n = self.snap.as_ref().map_or(0, |s| s.pools.len());
        if n > 0 {
            self.selected = self.selected.saturating_add_signed(delta).min(n - 1);
        }
    }
}

const LABEL: Style = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);

fn label(s: &str) -> Span<'static> {
    Span::styled(s.to_string(), LABEL)
}

fn titled(title: &str) -> Block<'static> {
    Block::bordered().title(Span::styled(format!(" {title} "), LABEL))
}

/// "nas  Nook 0.1.1  nookd 0.1.1  up 3h 12m  8 x Ryzen 7  31.2 GiB": who the host is.
fn identity(snap: &Snapshot) -> Line<'static> {
    let mut spans = vec![
        Span::from(" nook ").bold().reversed(),
        Span::raw(" "),
        Span::from(snap.host.hostname.clone()).bold(),
    ];
    let mut field = |name: &str, value: String| {
        spans.push(Span::raw("  "));
        spans.push(label(name));
        spans.push(Span::raw(format!(" {value}")));
    };
    if !snap.host.image_version.is_empty() {
        field("OS", snap.host.image_version.clone());
    }
    field("NOOKD", snap.host.version.clone());
    if let Some(s) = &snap.system {
        field("UP", duration(s.uptime_secs));
        let model = if s.cpu_model.is_empty() {
            String::new()
        } else {
            format!(" x {}", s.cpu_model)
        };
        field("CPU", format!("{}{model}", s.cpus));
        field("RAM", bytes(s.memory_total));
    }
    Line::from(spans)
}

fn health(problems: &[String]) -> Line<'static> {
    match problems.len() {
        0 => Line::from(vec![label("STATUS "), Span::from("healthy").green().bold()]),
        _ => Line::from(vec![
            label("STATUS "),
            Span::from("NOT HEALTHY").red().bold(),
            Span::raw(format!(": {}", problems.join("; "))),
        ]),
    }
}

/// "WORKLOADS 3 running  web retrying": how many run, and each that doesn't.
fn workloads(all: &[Workload]) -> Line<'static> {
    let running = all.iter().filter(|w| w.state == "running").count();
    let mut spans = vec![label("WORKLOADS "), Span::raw(format!("{running} running"))];
    for w in all.iter().filter(|w| w.state != "running") {
        spans.push(Span::raw(format!("  {} ", w.name)));
        let state = Span::raw(w.state.clone());
        spans.push(match w.state.as_str() {
            "failed" | "retrying" => state.red().bold(),
            "stopped" => state.dim(),
            _ => state.yellow(),
        });
    }
    Line::from(spans)
}

fn gauge(name: &str, ratio: Option<f64>, text: String, color: Color) -> LineGauge<'static> {
    let ratio = ratio.unwrap_or(0.0).clamp(0.0, 1.0);
    let style = if ratio >= 0.9 {
        Color::Red
    } else if ratio >= 0.75 {
        Color::Yellow
    } else {
        color
    };
    LineGauge::default()
        .ratio(ratio)
        .label(Line::from(vec![
            label(&format!("{name:4}")),
            Span::raw(format!("{text:>18} ")),
        ]))
        .filled_symbol(symbols::block::FULL)
        .unfilled_symbol(symbols::shade::LIGHT)
        .filled_style(Style::new().fg(style))
        .unfilled_style(Style::new().fg(Color::DarkGray))
}

fn monitor(f: &mut Frame, area: Rect, d: &Dashboard, s: Option<&SystemResponse>) {
    let block = titled("Monitor");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [left, right] = Layout::horizontal([Constraint::Fill(1), Constraint::Fill(1)])
        .spacing(2)
        .areas(inner);
    let [cpu, mem, load] = Layout::vertical([Constraint::Length(1); 3]).areas(left);
    let cpu_text = match d.cpu {
        Some(p) => format!("{p:.1}%"),
        None => "-".into(),
    };
    f.render_widget(
        gauge("CPU", d.cpu.map(|p| p / 100.0), cpu_text, Color::Green),
        cpu,
    );
    let (total, avail) = s.map_or((0, 0), |s| (s.memory_total, s.memory_available));
    let used = total.saturating_sub(avail);
    let mem_ratio = (total > 0).then_some(used as f64 / total as f64);
    f.render_widget(
        gauge(
            "MEM",
            mem_ratio,
            format!("{} / {}", bytes(used), bytes(total)),
            Color::Blue,
        ),
        mem,
    );
    if let Some(s) = s {
        f.render_widget(
            Line::from(vec![
                label("LOAD"),
                Span::raw(format!(" {:.2} {:.2} {:.2}   ", s.load1, s.load5, s.load15)),
                label("TASKS"),
                Span::raw(format!(" {}", s.tasks)),
            ]),
            load,
        );
    }

    let [cpu_h, net_h, net_l] = Layout::vertical([Constraint::Length(1); 3]).areas(right);
    let tail = |h: &VecDeque<u64>, w: u16| -> Vec<u64> {
        h.iter()
            .skip(h.len().saturating_sub(usize::from(w)))
            .copied()
            .collect()
    };
    let [cpu_l, cpu_s] =
        Layout::horizontal([Constraint::Length(5), Constraint::Fill(1)]).areas(cpu_h);
    f.render_widget(label("CPU"), cpu_l);
    f.render_widget(
        Sparkline::default()
            .data(tail(&d.cpu_history, cpu_s.width))
            .max(100)
            .bar_set(symbols::bar::THREE_LEVELS)
            .style(Style::new().fg(Color::Green)),
        cpu_s,
    );
    let [net_lab, net_s] =
        Layout::horizontal([Constraint::Length(5), Constraint::Fill(1)]).areas(net_h);
    f.render_widget(label("NET"), net_lab);
    f.render_widget(
        Sparkline::default()
            .data(tail(&d.net_history, net_s.width))
            .bar_set(symbols::bar::THREE_LEVELS)
            .style(Style::new().fg(Color::Magenta)),
        net_s,
    );
    let (rx, tx) = d
        .net
        .values()
        .fold((0.0, 0.0), |(r, t), (a, b)| (r + a, t + b));
    if !d.net.is_empty() {
        f.render_widget(
            Line::from(vec![
                Span::raw("     "),
                label("RX"),
                Span::raw(format!(" {}   ", rate(rx))),
                label("TX"),
                Span::raw(format!(" {}", rate(tx))),
            ]),
            net_l,
        );
    }
}

fn address_lines(i: &nook_api::v1alpha1::Interface) -> usize {
    i.addresses.len().max(1)
}

fn network_height(s: Option<&SystemResponse>) -> u16 {
    let n = s
        .map_or(0, |s| s.interfaces.iter().map(address_lines).sum())
        .max(1);
    u16::try_from(n).unwrap_or(u16::MAX).min(8) + 4
}

fn network(f: &mut Frame, area: Rect, d: &Dashboard, s: Option<&SystemResponse>) {
    let block = titled("Network");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let [summary, table] =
        Layout::vertical([Constraint::Length(1), Constraint::Fill(1)]).areas(inner);
    let Some(s) = s else {
        f.render_widget(Line::from("not reported by this host").dim(), summary);
        return;
    };
    let none = || "-".to_string();
    let list = |v: &[String]| if v.is_empty() { none() } else { v.join(", ") };
    f.render_widget(
        Line::from(vec![
            label("GW"),
            Span::raw(format!(" {}   ", list(&s.gateways))),
            label("DNS"),
            Span::raw(format!(" {}", list(&s.dns))),
        ]),
        summary,
    );
    let rows = s.interfaces.iter().map(|i| {
        let state = match i.state.as_str() {
            "up" => Span::from("up").green(),
            "down" | "lowerlayerdown" => Span::from(i.state.clone()).red(),
            other => Span::from(other.to_string()).yellow(),
        };
        let speed = if i.speed_mbps == 0 {
            none()
        } else if i.speed_mbps >= 1000 && i.speed_mbps % 1000 == 0 {
            format!("{}G", i.speed_mbps / 1000)
        } else {
            format!("{}M", i.speed_mbps)
        };
        let (rx, tx) = d
            .net
            .get(&i.name)
            .map_or((none(), none()), |(r, t)| (rate(*r), rate(*t)));
        Row::new(vec![
            Cell::from(i.name.clone()),
            Cell::from(state),
            Cell::from(speed),
            Cell::from(if i.addresses.is_empty() {
                none()
            } else {
                i.addresses.join("\n")
            }),
            Cell::from(rx),
            Cell::from(tx),
            Cell::from(i.mac.clone()),
        ])
        .height(u16::try_from(address_lines(i)).unwrap_or(1))
    });
    // The MAC column only where there is room for it beside full IPv6 addresses.
    let mac = if table.width >= 110 { 17 } else { 0 };
    f.render_widget(
        Table::new(
            rows,
            [
                Constraint::Length(10),
                Constraint::Length(6),
                Constraint::Length(5),
                Constraint::Fill(1),
                Constraint::Length(11),
                Constraint::Length(11),
                Constraint::Length(mac),
            ],
        )
        .header(Row::new(["NAME", "STATE", "SPEED", "ADDRESSES", "RX", "TX", "MAC"]).style(LABEL)),
        table,
    );
}

/// The top of both screens: identity, health, workloads if there are any,
/// monitor and network. Returns what is left below them.
fn top(f: &mut Frame, area: Rect, d: &Dashboard, status: Line<'static>) -> Rect {
    let snap = d.snap.as_ref();
    let s = snap.and_then(|s| s.system.as_ref());
    let all = snap.map_or(&[][..], |s| &s.workloads);
    let [head, health_a, workloads_a, status_a, mon, net, rest] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(u16::from(!all.is_empty())),
        Constraint::Length(1),
        Constraint::Length(5),
        Constraint::Length(network_height(s)),
        Constraint::Fill(1),
    ])
    .areas(area);
    match snap {
        Some(snap) => f.render_widget(identity(snap), head),
        None => f.render_widget(Line::from(Span::from(" nook ").bold().reversed()), head),
    }
    if let Some(s) = s {
        f.render_widget(Paragraph::new(health(&s.problems)), health_a);
    }
    if !all.is_empty() {
        f.render_widget(workloads(all), workloads_a);
    }
    f.render_widget(status, status_a);
    monitor(f, mon, d, s);
    network(f, net, d, s);
    rest
}

/// `nookctl dashboard`: one host over the API.
pub fn draw_remote(f: &mut Frame, d: &Dashboard, endpoint: &str, interval: Duration) {
    let [main, foot] =
        Layout::vertical([Constraint::Fill(1), Constraint::Length(1)]).areas(f.area());
    let status = match (&d.error, d.updated) {
        (Some(e), Some(t)) => Line::from(
            Span::from(format!("{endpoint}: disconnected since {}: {e}", clock(t)))
                .red()
                .bold(),
        ),
        (Some(e), None) => Line::from(
            Span::from(format!("can't reach {endpoint}: {e}"))
                .red()
                .bold(),
        ),
        (None, Some(t)) => Line::from(
            Span::raw(format!(
                "{endpoint}: updated {}, every {}s",
                clock(t),
                interval.as_secs()
            ))
            .dim(),
        ),
        (None, None) => Line::from(format!("{endpoint}: connecting...")),
    };
    let body = top(f, main, d, status);
    f.render_widget(
        Line::from(" q quit   up/down select pool   l layout   r refresh now").dim(),
        foot,
    );

    if let (true, Some(snap)) = (d.layout, &d.snap) {
        return disk_layout(f, body, snap, d.selected);
    }
    let [left, right] =
        Layout::horizontal([Constraint::Percentage(55), Constraint::Percentage(45)]).areas(body);
    let [pools_area, vdevs_area] =
        Layout::vertical([Constraint::Length(pools_height(d)), Constraint::Fill(1)]).areas(left);
    let [disks_area, log_area] =
        Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(right);

    let Some(snap) = &d.snap else {
        f.render_widget(titled("Pools"), pools_area);
        f.render_widget(log_list(d), log_area);
        return;
    };
    let mut ts = TableState::default().with_selected(Some(d.selected));
    f.render_stateful_widget(pools_table(snap), pools_area, &mut ts);
    f.render_widget(vdev_table(snap.pools.get(d.selected)), vdevs_area);
    f.render_widget(disks_table(snap), disks_area);
    f.render_widget(log_list(d), log_area);
}

fn disk_layout(f: &mut Frame, area: Rect, snap: &Snapshot, selected: usize) {
    let block = titled("Layout");
    let inner = block.inner(area);
    let diagram = layout::diagram(snap, selected, inner.width);
    // From the top for the first pool, so that what is in none shows too.
    let start = match selected {
        0 => 0,
        n => diagram.pools.get(n).copied().unwrap_or(0),
    };
    let last = diagram.lines.len().saturating_sub(inner.height.into());
    let from = u16::try_from(start.min(last)).unwrap_or(u16::MAX);
    f.render_widget(
        Paragraph::new(diagram.lines).scroll((from, 0)).block(block),
        area,
    );
}

/// What only the console shows: how to reach the host and check it is the
/// one you mean to.
pub struct Console {
    pub api_port: u16,
    /// The server certificate's SHA-256 fingerprint, `AB:CD:...`.
    pub fingerprint: Result<String, String>,
}

fn endpoint(addr: &str, port: u16) -> String {
    let ip = addr.split('/').next().unwrap_or(addr);
    if ip.contains(':') {
        format!("[{ip}]:{port}")
    } else {
        format!("{ip}:{port}")
    }
}

/// The host's own console.
pub fn draw_console(f: &mut Frame, d: &Dashboard, c: &Console) {
    let s = d.snap.as_ref().and_then(|s| s.system.as_ref());
    let connect = s
        .and_then(|s| s.interfaces.iter().flat_map(|i| &i.addresses).next())
        .map(|a| format!("nookctl -e {}", endpoint(a, c.api_port)))
        .unwrap_or_else(|| "no address yet".into());
    let status = Line::from(vec![label("CONNECT "), Span::from(connect).bold()]);
    let body = top(f, f.area(), d, status);

    let server = match &c.fingerprint {
        // 32 bytes as AB:CD:...: two lines of 16 fit an 80-column console.
        Ok(fp) if fp.len() == 95 => vec![
            Line::from(vec![label("SHA-256 "), Span::raw(fp[..47].to_string())]),
            Line::from(format!("        {}", &fp[48..])),
        ],
        Ok(fp) => vec![Line::from(vec![label("SHA-256 "), Span::raw(fp.clone())])],
        Err(e) => vec![Line::from(format!("no certificate: {e}")).red()],
    };
    let [pools_area, disks_area, cert_area] = Layout::vertical([
        Constraint::Length(pools_height(d)),
        Constraint::Length(1),
        Constraint::Length(u16::try_from(server.len()).unwrap_or(2) + 2),
    ])
    .areas(body);
    match &d.snap {
        Some(snap) if snap.pools.is_empty() => f.render_widget(
            Paragraph::new("none yet: apply a config with nookctl").block(titled("Pools")),
            pools_area,
        ),
        Some(snap) => f.render_widget(pools_table(snap), pools_area),
        None => f.render_widget(titled("Pools"), pools_area),
    }
    if let Some(snap) = d.snap.as_ref().filter(|s| !s.disks.is_empty()) {
        let text = layout::summary(&snap.disks);
        f.render_widget(
            Line::from(vec![label("DISKS "), Span::raw(text)]),
            disks_area,
        );
    }
    f.render_widget(
        Paragraph::new(server).block(titled("Server certificate")),
        cert_area,
    );
}

fn pools_height(d: &Dashboard) -> u16 {
    let n = d.snap.as_ref().map_or(0, |s| s.pools.len()).max(1);
    u16::try_from(n + 3).unwrap_or(u16::MAX).min(12)
}

/// A scan line reduced to what changes rarely: "scrub in progress", "scrub
/// finished", and so on, without the progress figures that change every poll.
/// What changed between two polls, in words.
pub fn changes(old: &Snapshot, new: &Snapshot) -> Vec<String> {
    nook_api::events::changes(&old.pools, &old.disks, &new.pools, &new.disks)
        .into_iter()
        .map(|e| e.message)
        .collect()
}

/// "HH:MM:SSZ" for a moment, in UTC.
fn clock(t: SystemTime) -> String {
    let s = t.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() % 86_400;
    format!("{:02}:{:02}:{:02}Z", s / 3600, s / 60 % 60, s % 60)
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

fn pools_table(snap: &Snapshot) -> Table<'static> {
    let rows = snap.pools.iter().map(|p| {
        let pct = (p.allocated * 100).checked_div(p.size).unwrap_or(0);
        let scan = nook_api::events::scan_phase(&p.scan);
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
        if !p.expand.is_empty() {
            out.push(Row::new(vec![
                Cell::from(format!("expand: {}", p.expand)).dim(),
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
            usage(d).unwrap_or_else(|| d.member_of.clone()),
            nook_api::events::health(d.smart.as_ref()),
        ])
    });
    Table::new(
        rows,
        [
            Constraint::Length(8),
            Constraint::Length(10),
            Constraint::Fill(1),
            Constraint::Fill(2),
            Constraint::Length(11),
            Constraint::Length(12),
        ],
    )
    .header(Row::new(["DISK", "SIZE", "MODEL", "SERIAL", "USE", "HEALTH"]).bold())
    .block(Block::bordered().title(format!(" Disks ({}) ", snap.disks.len())))
}

fn log_list(state: &Dashboard) -> List<'static> {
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
            "failed",
            "unreadable",
            "media errors",
            "critical warning",
            " is at ",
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

#[cfg(test)]
mod tests {
    use nook_api::v1alpha1::{DiskUse, Interface, SmartHealth, VdevGroup};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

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
            nook_api::events::scan_phase("resilvered 7.72T in 1 days 02:11:09 with 0 errors"),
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

    fn system(busy: u64, total: u64, rx: u64) -> SystemResponse {
        SystemResponse {
            uptime_secs: 3 * 3600 + 12 * 60,
            cpus: 8,
            cpu_model: "Ryzen 7".into(),
            cpu_busy_ticks: busy,
            cpu_total_ticks: total,
            memory_total: 32 << 30,
            memory_available: 24 << 30,
            load1: 0.52,
            load5: 0.61,
            load15: 0.7,
            tasks: 213,
            interfaces: vec![Interface {
                name: "enp1s0".into(),
                mac: "52:54:00:12:34:56".into(),
                state: "up".into(),
                speed_mbps: 1000,
                addresses: vec!["10.0.10.40/24".into(), "fd00::40/64".into()],
                rx_bytes: rx,
                tx_bytes: 0,
            }],
            gateways: vec!["10.0.10.1 (enp1s0)".into()],
            dns: vec!["10.0.10.1".into()],
            problems: vec![],
        }
    }

    fn with_system(mut s: Snapshot, sys: SystemResponse) -> Snapshot {
        s.host.image_version = "0.1.1".into();
        s.system = Some(sys);
        s
    }

    fn screen(w: u16, h: u16, draw: impl FnOnce(&mut Frame)) -> String {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(draw).unwrap();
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

    fn remote(d: &Dashboard) -> String {
        screen(140, 40, |f| {
            draw_remote(f, d, "nas.lan:51000", Duration::from_secs(2))
        })
    }

    fn has(s: &str, want: &[&str]) {
        for w in want {
            assert!(s.contains(w), "missing {w:?} in\n{s}");
        }
    }

    #[test]
    fn the_screen_shows_the_host_pools_vdevs_disks_and_changes() {
        let t0 = UNIX_EPOCH + Duration::from_secs(12 * 3600);
        let mut d = Dashboard::new();
        d.update(
            Ok(with_system(
                snapshot("ONLINE", "ONLINE", 0, ""),
                system(100, 1000, 0),
            )),
            t0,
        );
        d.update(
            Ok(with_system(
                snapshot("FAULTED", "DEGRADED", 3, SCRUBBING),
                system(350, 2000, 2 << 20),
            )),
            t0 + Duration::from_secs(2),
        );
        has(
            &remote(&d),
            &[
                "nas",
                "OS 0.1.1",
                "NOOKD 0.1.0",
                "UP 3h 12m",
                "CPU 8 x Ryzen 7",
                "RAM 32.0 GiB",
                "STATUS healthy",
                "nas.lan:51000: updated 12:00:02Z, every 2s",
                "25.0%",
                "8.0 GiB / 32.0 GiB",
                "LOAD 0.52 0.61 0.70",
                "TASKS 213",
                "RX 1.0 MiB/s",
                "GW 10.0.10.1 (enp1s0)",
                "DNS 10.0.10.1",
                "enp1s0",
                "1G",
                "10.0.10.40/24",
                "fd00::40/64",
                "52:54:00:12:34:56",
                "tank",
                "DEGRADED",
                "6.0 TiB / 24.0 TiB (25%)",
                "scrub in progress",
                "FAULTED",
                "0 / 0 / 3",
                "spares",
                "SER-sdc",
                "12:00:02Z pool tank: ONLINE -> DEGRADED",
            ],
        );

        d.update(
            Err("connection refused".into()),
            t0 + Duration::from_secs(4),
        );
        has(
            &remote(&d),
            &[
                "nas.lan:51000: disconnected since 12:00:02Z: connection refused",
                "lost contact: connection refused",
            ],
        );
        d.update(
            Ok(snapshot("FAULTED", "DEGRADED", 3, SCRUBBING)),
            t0 + Duration::from_secs(6),
        );
        has(&remote(&d), &["reconnected", "not reported by this host"]);
    }

    #[test]
    fn workloads_that_are_not_running_are_named() {
        let mut d = Dashboard::new();
        let mut snap = snapshot("ONLINE", "ONLINE", 0, "");
        d.update(Ok(snap.clone()), UNIX_EPOCH);
        assert!(!remote(&d).contains("WORKLOADS"));
        let workload = |name: &str, state: &str| Workload {
            name: name.into(),
            state: state.into(),
            ..Workload::default()
        };
        snap.workloads = vec![
            workload("web", "running"),
            workload("files", "retrying"),
            workload("db", "running"),
        ];
        d.update(Ok(snap), UNIX_EPOCH);
        has(
            &remote(&d),
            &["WORKLOADS 2 running  files retrying", "tank"],
        );
    }

    fn laid_out() -> Snapshot {
        let bay = |slot: &str| Bay {
            enclosure: "0x1".into(),
            slot: slot.into(),
        };
        let mut s = snapshot("FAULTED", "DEGRADED", 0, "");
        for (i, d) in s.disks.iter_mut().enumerate() {
            d.bay = Some(bay(&(i + 1).to_string()));
            d.member_of = "tank".into();
            d.set_use(DiskUse::Pool);
        }
        s.disks[0].member_devices = vec!["/dev/disk/by-id/wwn-0x1-part1".into()];
        s.disks[0].smart = Some(SmartHealth {
            passed: Some(true),
            temperature_celsius: Some(38),
            ..Default::default()
        });
        s.pools[0].vdevs[0].children[0].name = "/dev/disk/by-id/wwn-0x1-part1".into();
        for (name, of) in [
            ("sdd", DiskUse::Unused),
            ("sde", DiskUse::Partitioned),
            ("nvme0n1", DiskUse::Host),
        ] {
            let mut d = disk(name, "");
            d.set_use(of);
            s.disks.push(d);
        }
        s.empty_bays = vec![bay("7"), bay("8")];
        s
    }

    #[test]
    fn the_layout_shows_where_every_disk_is() {
        let mut d = Dashboard::new();
        d.update(Ok(laid_out()), UNIX_EPOCH);
        d.toggle_layout();
        let s = remote(&d);
        has(
            &s,
            &[
                "Unused         [sdd 12.0 TiB]",
                "Has partitions [sde 12.0 TiB]",
                "Host           [nvme0n1 12.0 TiB]",
                "Empty          [bay 7] [bay 8]",
                "tank  DEGRADED  25% of 24.0 TiB used",
                "mirror-0 [bay 1 sda 12.0 TiB ok 38°C] [bay 2 sdb 12.0 TiB FAULTED]",
                "spares   [bay 3 sdc 12.0 TiB]",
            ],
        );
        d.toggle_layout();
        has(&remote(&d), &["SERIAL", "partitioned"]);
    }

    #[test]
    fn the_layout_wraps_and_scrolls_to_the_selected_pool() {
        let mut snap = laid_out();
        for n in 0..9 {
            let mut p = snap.pools[0].clone();
            p.name = format!("pool{n}");
            snap.pools.push(p);
        }
        let mut d = Dashboard::new();
        d.update(Ok(snap), UNIX_EPOCH);
        d.toggle_layout();
        let draw = |d: &Dashboard| {
            screen(60, 40, |f| {
                draw_remote(f, d, "nas.lan:51000", Duration::from_secs(2))
            })
        };
        let s = draw(&d);
        has(&s, &["[sdd 12.0 TiB]", "[bay 2 sdb 12.0 TiB FAULTED]"]);
        assert!(!s.contains("pool8"), "{s}");
        d.select(9);
        has(&draw(&d), &["pool8"]);
    }

    #[test]
    fn the_first_poll_failing_says_so() {
        let mut d = Dashboard::new();
        d.update(Err("tls handshake failed".into()), UNIX_EPOCH);
        has(
            &remote(&d),
            &["can't reach nas.lan:51000: tls handshake failed"],
        );
    }

    #[test]
    fn the_console_fits_80_by_25() {
        let mut d = Dashboard::new();
        let mut sys = system(1, 2, 0);
        sys.problems = vec!["pool tank isn't imported".into()];
        let mut snap = snapshot("ONLINE", "ONLINE", 0, "");
        snap.disks[2].set_use(DiskUse::Unused);
        d.update(Ok(with_system(snap, sys)), UNIX_EPOCH);
        let ab = ["AB"; 16].join(":");
        let c = Console {
            api_port: 51000,
            fingerprint: Ok(["AB"; 32].join(":")),
        };
        let s = screen(80, 25, |f| draw_console(f, &d, &c));
        has(
            &s,
            &[
                "STATUS NOT HEALTHY: pool tank isn't imported",
                "CONNECT nookctl -e 10.0.10.40:51000",
                "GW 10.0.10.1 (enp1s0)",
                "tank",
                "ONLINE",
                "DISKS 3 disks: 2 in tank, 1 unused",
                &format!("SHA-256 {ab}"),
                &format!("        {ab}"),
            ],
        );
        assert_eq!(endpoint("fd00::40/64", 51000), "[fd00::40]:51000");
    }
}
