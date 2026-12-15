//! How the host's disks are laid out: what is in no pool, then each pool with
//! its redundancy groups, a box for every disk.

use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use tarn_api::v1alpha1::{Bay, Disk, DiskUse, Pool, SmartHealth, Vdev};

use crate::{Snapshot, bytes, health_style, label};

const BAD: Style = Style::new().fg(Color::Red).add_modifier(Modifier::BOLD);
const WARN: Style = Style::new().fg(Color::Yellow);
const FREE: Style = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);

/// Every line of the diagram, and the one each pool starts on.
pub(crate) struct Diagram {
    pub lines: Vec<Line<'static>>,
    pub pools: Vec<usize>,
}

struct Names<'a> {
    /// Only said where the host has more than one enclosure.
    enclosures: Vec<&'a str>,
}

impl<'a> Names<'a> {
    fn new(snap: &'a Snapshot) -> Self {
        let mut enclosures: Vec<_> = snap
            .disks
            .iter()
            .filter_map(|d| d.bay.as_ref())
            .chain(&snap.empty_bays)
            .map(|b| &b.enclosure[..])
            .filter(|e| !e.is_empty())
            .collect();
        enclosures.sort_unstable();
        enclosures.dedup();
        Self { enclosures }
    }

    fn bay(&self, b: &Bay) -> String {
        match self.enclosures.iter().position(|e| *e == b.enclosure) {
            Some(n) if self.enclosures.len() > 1 => format!("bay {}:{}", n + 1, b.slot),
            _ => format!("bay {}", b.slot),
        }
    }

    /// "bay 3 sdc 4.0 TiB": a disk without its condition.
    fn disk(&self, d: &Disk) -> String {
        let bay = d.bay.as_ref().filter(|b| !b.slot.is_empty());
        let bay = bay.map(|b| self.bay(b) + " ").unwrap_or_default();
        format!("{bay}{} {}", d.name, bytes(d.size_bytes))
    }
}

fn smart_style(h: Option<&SmartHealth>) -> Style {
    match h {
        Some(h) if h.passed == Some(false) => BAD,
        Some(h)
            if h.nvme_critical_warning != 0
                || h.unreadable_sectors != 0
                || h.temperature_celsius
                    .is_some_and(|t| t >= tarn_api::events::hot(h)) =>
        {
            WARN
        }
        _ => Style::new(),
    }
}

/// A disk by itself, with its SMART health.
fn loose(names: &Names, d: &Disk, plain: Style) -> Span<'static> {
    let health = match tarn_api::events::health(d.smart.as_ref()) {
        h if h == "-" => String::new(),
        h => format!(" {h}"),
    };
    let style = match smart_style(d.smart.as_ref()) {
        s if s == Style::new() => plain,
        s => s,
    };
    Span::styled(format!("[{}{health}]", names.disk(d)), style)
}

/// A disk as part of a pool, where the pool's view of it comes first.
fn member(names: &Names, snap: &Snapshot, v: &Vdev) -> Span<'static> {
    let fine = ["ONLINE", "AVAIL", "INUSE"].contains(&&v.state[..]);
    let errors = v.read_errors + v.write_errors + v.checksum_errors;
    let found = snap
        .disks
        .iter()
        .find(|d| d.member_devices.contains(&v.name) || d.name == v.name);
    let Some(d) = found else {
        let name = v.name.rsplit('/').next().unwrap_or(&v.name);
        let style = if fine { Style::new() } else { BAD };
        return Span::styled(format!("[{name} {}]", v.state), style);
    };
    if fine && errors == 0 {
        return loose(names, d, Style::new().fg(Color::Green));
    }
    let what = if fine {
        format!("{errors} errors")
    } else {
        v.state.clone()
    };
    let style = if fine { WARN } else { health_style(&v.state) };
    Span::styled(format!("[{} {what}]", names.disk(d)), style)
}

/// `boxes` after `name`, on as many lines as they take within `width`.
fn rows(
    name: Span<'static>,
    indent: usize,
    boxes: Vec<Span<'static>>,
    width: usize,
) -> Vec<Line<'static>> {
    let pad = |used: usize| Span::raw(" ".repeat(indent.saturating_sub(used)));
    let first = pad(name.width());
    let (mut lines, mut line, mut used) = (Vec::new(), vec![name, first], indent);
    for b in boxes {
        if used > indent && used + 1 + b.width() > width {
            lines.push(Line::from(std::mem::replace(&mut line, vec![pad(0)])));
            used = indent;
        }
        line.push(Span::raw(" "));
        used += 1 + b.width();
        line.push(b);
    }
    lines.push(Line::from(line));
    lines
}

fn leaves<'a>(v: &'a Vdev, out: &mut Vec<&'a Vdev>) {
    if v.children.is_empty() {
        out.push(v);
    }
    for c in &v.children {
        leaves(c, out);
    }
}

fn pool(
    names: &Names,
    snap: &Snapshot,
    p: &Pool,
    selected: bool,
    width: usize,
) -> Vec<Line<'static>> {
    let mut groups: Vec<(Span, Vec<&Vdev>)> = Vec::new();
    let sets = [(None, &p.vdevs)]
        .into_iter()
        .chain(p.groups.iter().map(|g| (Some(&g.name[..]), &g.vdevs)));
    for (group, vdevs) in sets {
        let (single, nested): (Vec<_>, Vec<_>) = vdevs.iter().partition(|v| v.children.is_empty());
        for v in nested {
            let name = group.map_or(v.name.clone(), |g| format!("{g} {}", v.name));
            let mut disks = Vec::new();
            leaves(v, &mut disks);
            groups.push((Span::styled(name, health_style(&v.state)), disks));
        }
        if !single.is_empty() {
            groups.push((Span::raw(group.unwrap_or("single").to_string()), single));
        }
    }

    let inner = width.saturating_sub(4);
    let indent = groups.iter().map(|(n, _)| n.width()).max().unwrap_or(0);
    let pct = (p.allocated * 100).checked_div(p.size).unwrap_or(0);
    let name = Span::from(format!(" {} ", p.name)).bold();
    let title = vec![
        Span::raw("┌"),
        if selected { name.reversed() } else { name },
        Span::styled(format!(" {} ", p.health), health_style(&p.health)),
        Span::raw(format!(" {pct}% of {} used ", bytes(p.size))),
    ];
    let used: usize = title.iter().map(Span::width).sum();
    let rule = |n: usize, end: &str| Span::raw(format!("{}{end}", "─".repeat(n)));
    let mut lines = vec![Line::from(
        title
            .into_iter()
            .chain([rule(width.saturating_sub(used + 1), "┐")])
            .collect::<Vec<_>>(),
    )];
    for (name, disks) in groups {
        let boxes = disks.iter().map(|v| member(names, snap, v)).collect();
        for l in rows(name, indent, boxes, inner) {
            let fill = " ".repeat(inner.saturating_sub(l.width()));
            let mut spans = vec![Span::raw("│ ")];
            spans.extend(l.spans);
            spans.push(Span::raw(format!("{fill} │")));
            lines.push(Line::from(spans));
        }
    }
    lines.push(Line::from(vec![
        Span::raw("└"),
        rule(width.saturating_sub(2), "┘"),
    ]));
    lines
}

pub(crate) fn diagram(snap: &Snapshot, selected: usize, width: u16) -> Diagram {
    let width = usize::from(width);
    let names = Names::new(snap);
    let mut lines = Vec::new();
    for (name, of, style) in [
        ("Unused", DiskUse::Unused, FREE),
        ("Has partitions", DiskUse::Partitioned, Style::new()),
        ("Host", DiskUse::Host, Style::new()),
        ("In no pool", DiskUse::Unspecified, Style::new()),
    ] {
        let boxes: Vec<_> = snap
            .disks
            .iter()
            .filter(|d| d.member_of.is_empty() && d.r#use() == of)
            .map(|d| loose(&names, d, style))
            .collect();
        if !boxes.is_empty() {
            lines.extend(rows(label(name), 14, boxes, width));
        }
    }
    if !snap.empty_bays.is_empty() {
        let boxes = snap
            .empty_bays
            .iter()
            .map(|b| Span::from(format!("[{}]", names.bay(b))).dim())
            .collect();
        lines.extend(rows(label("Empty"), 14, boxes, width));
    }
    let mut pools = Vec::new();
    for (i, p) in snap.pools.iter().enumerate() {
        pools.push(lines.len());
        lines.extend(pool(&names, snap, p, i == selected, width));
    }
    Diagram { lines, pools }
}

/// "7 disks: 5 in tank, 1 unused, 1 host".
pub(crate) fn summary(disks: &[Disk]) -> String {
    let mut counts: Vec<(String, usize)> = Vec::new();
    let mut add = |what: String| match counts.iter_mut().find(|(w, _)| *w == what) {
        Some((_, n)) => *n += 1,
        None => counts.push((what, 1)),
    };
    let mut sorted: Vec<_> = disks.iter().collect();
    sorted.sort_by_key(|d| (d.member_of.is_empty(), &d.member_of, -d.r#use));
    for d in sorted {
        add(usage(d).unwrap_or_else(|| format!("in {}", d.member_of)));
    }
    let parts: Vec<_> = counts.iter().map(|(w, n)| format!("{n} {w}")).collect();
    let s = if disks.len() == 1 { "" } else { "s" };
    format!("{} disk{s}: {}", disks.len(), parts.join(", "))
}

/// What a disk in no pool is used for, in a word or two.
pub fn usage(d: &Disk) -> Option<String> {
    let what = match d.r#use() {
        _ if !d.member_of.is_empty() => return None,
        DiskUse::Host => "host",
        DiskUse::Partitioned => "partitioned",
        DiskUse::Unused => "unused",
        DiskUse::Pool | DiskUse::Unspecified => "in no pool",
    };
    Some(what.into())
}
