//! The pages.

use std::collections::BTreeMap;

use maud::{DOCTYPE, Html, html};
use nook_api::events::{bytes, health, hot, utc};
use nook_api::v1alpha1::snapshot::MadeBy;
use nook_api::v1alpha1::{
    Disk, DiskUse, DisksResponse, Event, GetConfigResponse, LogLine, Pool, PoolsResponse, Severity,
    SmartHealth, Snapshot, Vdev, Workload,
};
use nook_config::{Access, Squash};
use nook_plan::Plan;

use crate::host::{Overview, Shares};

const PLACES: [(&str, &str); 7] = [
    ("/", "Overview"),
    ("/storage", "Storage"),
    ("/snapshots", "Snapshots"),
    ("/shares", "Shares"),
    ("/workloads", "Workloads"),
    ("/events", "Events"),
    ("/config", "Config"),
];
const RECENT: usize = 8;

/// How good or bad something is, as a class of the style sheet.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mood {
    Good,
    Dull,
    Warn,
    Bad,
}

impl Mood {
    fn class(self) -> &'static str {
        match self {
            Mood::Good => "good",
            Mood::Dull => "dull",
            Mood::Warn => "warn",
            Mood::Bad => "bad",
        }
    }
}

fn badge(mood: Mood, text: &str) -> Html {
    html! { span class={ "badge " (mood.class()) } { (text) } }
}

pub fn page(host: &str, place: &str, title: &str, body: Html) -> Html {
    // A form would lose what was typed into it.
    let live = place != "/config";
    html! {
        (DOCTYPE)
        html lang="en" {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                meta name="color-scheme" content="light dark";
                title { (title) " - " (host) }
                link rel="stylesheet" href="/style.css";
                script src="/app.js" defer {}
            }
            body {
                header {
                    strong { (host) }
                    nav {
                        @for (path, name) in PLACES {
                            a href=(path) aria-current=[(path == place).then_some("page")] { (name) }
                        }
                    }
                    span.offline role="status" { "No answer. Trying again." }
                }
                main data-live[live] {
                    h1 { (title) }
                    (body)
                }
            }
        }
    }
}

pub fn unreachable(why: &str) -> Html {
    html! {
        p.note.bad { "The host didn't answer: " (why) }
    }
}

pub fn missing(what: &str) -> Html {
    html! { p { (what) } }
}

fn none(what: &str) -> Html {
    html! { p.dull { (what) } }
}

fn duration(secs: u64) -> String {
    let (d, h, m) = (secs / 86400, secs / 3600 % 24, secs / 60 % 60);
    match (d, h) {
        (0, 0) => format!("{m}m"),
        (0, _) => format!("{h}h {m}m"),
        _ => format!("{d}d {h}h"),
    }
}

fn time(secs: u64) -> Html {
    html! { time { (utc(secs)) } }
}

/// How full something is, with the numbers next to the bar.
fn meter(used: u64, total: u64) -> Html {
    let percent = used.saturating_mul(100).checked_div(total).unwrap_or(0);
    html! {
        span.meter {
            progress max=(total) value=(used) class=[(percent >= 80).then_some("full")] {}
            " " (bytes(used)) " of " (bytes(total)) " (" (percent) "%)"
        }
    }
}

fn state_mood(state: &str) -> Mood {
    match state {
        "ONLINE" | "AVAIL" => Mood::Good,
        "DEGRADED" | "INUSE" | "OFFLINE" => Mood::Warn,
        _ => Mood::Bad,
    }
}

fn workload_mood(state: &str) -> Mood {
    match state {
        "running" => Mood::Good,
        "stopped" => Mood::Dull,
        "failed" => Mood::Bad,
        _ => Mood::Warn,
    }
}

fn smart_mood(h: Option<&SmartHealth>) -> Mood {
    match h {
        None => Mood::Dull,
        Some(h) if h.passed == Some(false) => Mood::Bad,
        Some(h)
            if h.nvme_critical_warning != 0
                || h.unreadable_sectors != 0
                || h.temperature_celsius.is_some_and(|t| t >= hot(h)) =>
        {
            Mood::Warn
        }
        Some(_) => Mood::Good,
    }
}

pub fn overview(o: &Overview) -> Html {
    let s = &o.system;
    let used = s.memory_total.saturating_sub(s.memory_available);
    let sick = |d: &&Disk| matches!(smart_mood(d.smart.as_ref()), Mood::Warn | Mood::Bad);
    html! {
        @for p in &s.problems { p.note.warn { (p) } }
        dl.facts {
            div { dt { "Host" } dd { (o.version.hostname) } }
            div {
                dt { "Version" }
                dd {
                    @if o.updates.running.is_empty() { (o.version.version) }
                    @else { (o.updates.running) }
                }
            }
            div { dt { "Up for" } dd { (duration(s.uptime_secs)) } }
            div {
                dt { "Load" }
                dd { (format!("{:.2} {:.2} {:.2}", s.load1, s.load5, s.load15)) " on " (s.cpus) " CPUs" }
            }
            div { dt { "Memory" } dd { (meter(used, s.memory_total)) } }
        }
        h2 { "Pools" }
        (pool_table(&o.pools.pools))
        @let sick: Vec<_> = o.disks.disks.iter().filter(sick).collect();
        @if !sick.is_empty() {
            h2 { "Disks to look at" }
            (disk_table(&sick))
        }
        h2 { "Workloads" }
        (workloads(&o.workloads))
        h2 { "Network" }
        div.wide { table {
            thead { tr { th { "Interface" } th { "State" } th { "Speed" } th { "Addresses" } } }
            tbody { @for i in &s.interfaces { tr {
                td { (i.name) }
                td { (badge(if i.state == "up" { Mood::Good } else { Mood::Dull }, &i.state)) }
                td { @if i.speed_mbps > 0 { (i.speed_mbps) " Mb/s" } }
                td { (i.addresses.join(", ")) }
            } } }
        } }
        h2 { "Latest events" }
        (events(&o.events[..o.events.len().min(RECENT)]))
    }
}

fn pool_table(pools: &[Pool]) -> Html {
    if pools.is_empty() {
        return none("No pool is imported.");
    }
    html! {
        div.wide { table {
            thead { tr { th { "Pool" } th { "Health" } th { "Used" } th { "Scrub or resilver" } } }
            tbody { @for p in pools { tr {
                td { a href="/storage" { (p.name) } }
                td {
                    (badge(state_mood(&p.health), &p.health))
                    @if p.read_only { " " (badge(Mood::Warn, "read-only")) }
                }
                td { (meter(p.allocated, p.size)) }
                td { (p.scan) }
            } } }
        } }
    }
}

pub fn storage(pools: &PoolsResponse, disks: &DisksResponse) -> Html {
    // What a pool calls a disk's device, and the disk.
    let of_device: BTreeMap<&str, &Disk> = (disks.disks.iter())
        .flat_map(|d| d.member_devices.iter().map(move |m| (m.as_str(), d)))
        .collect();
    let all: Vec<_> = disks.disks.iter().collect();
    html! {
        @if pools.pools.is_empty() { (none("No pool is imported.")) }
        @for p in &pools.pools {
            section {
                h2 { (p.name) " " (badge(state_mood(&p.health), &p.health)) }
                p { (meter(p.allocated, p.size)) }
                @for line in [&p.scan, &p.expand] { @if !line.is_empty() { p { (line) } } }
                @if !p.errors.is_empty() && p.errors != "No known data errors" {
                    p.note.bad { (p.errors) }
                }
                div.wide { table {
                    thead { tr {
                        th { "Device" } th { "State" } th { "Disk" }
                        th.number { "Read" } th.number { "Write" } th.number { "Checksum" }
                    } }
                    tbody {
                        @for v in &p.vdevs { (vdev(v, 0, &of_device)) }
                        @for g in &p.groups {
                            tr { th colspan="6" { (g.name) } }
                            @for v in &g.vdevs { (vdev(v, 0, &of_device)) }
                        }
                    }
                } }
            }
        }
        @if !pools.importable.is_empty() {
            h2 { "Pools that can be imported" }
            ul { @for i in &pools.importable {
                li { (i.name) " " (badge(state_mood(&i.state), &i.state)) " guid " code { (i.guid) } }
            } }
        }
        h2 { "Disks" }
        (disk_table(&all))
        @if !disks.empty_bays.is_empty() {
            p.dull {
                "Empty bays: "
                (disks.empty_bays.iter().map(|b| b.slot.as_str()).collect::<Vec<_>>().join(", "))
            }
        }
    }
}

fn vdev(v: &Vdev, depth: usize, of_device: &BTreeMap<&str, &Disk>) -> Html {
    let count = |n: u64| html! { td.number.bad[n > 0] { (n) } };
    let disk = of_device.get(v.name.as_str());
    html! {
        tr {
            td class={ "depth" (depth.min(4)) } { (v.name) }
            td { (badge(state_mood(&v.state), &v.state)) }
            td { @if let Some(d) = disk { (d.name) " " span.dull { (d.serial) } } }
            (count(v.read_errors)) (count(v.write_errors)) (count(v.checksum_errors))
        }
        @for c in &v.children { (vdev(c, depth + 1, of_device)) }
    }
}

fn disk_table(disks: &[&Disk]) -> Html {
    let used_for = |d: &Disk| match d.r#use() {
        _ if !d.member_of.is_empty() => format!("in {}", d.member_of),
        DiskUse::Host => "host".into(),
        DiskUse::Partitioned => "partitioned".into(),
        DiskUse::Unused => "unused".into(),
        DiskUse::Pool | DiskUse::Unspecified => "in no pool".into(),
    };
    html! {
        div.wide { table {
            thead { tr {
                th { "Disk" } th { "Bay" } th { "Size" } th { "Use" } th { "Health" }
                th { "Powered on" } th { "Model" } th { "Serial" }
            } }
            tbody { @for d in disks { tr {
                td { (d.name) }
                td { @if let Some(b) = &d.bay { (b.slot) } }
                td { (bytes(d.size_bytes)) }
                td { (used_for(d)) }
                td { @if d.smart.is_some() {
                    (badge(smart_mood(d.smart.as_ref()), &health(d.smart.as_ref())))
                } }
                td {
                    @if let Some(h) = d.smart.as_ref().and_then(|s| s.power_on_hours) {
                        (duration(h * 3600))
                    }
                }
                td { (d.model) }
                td { code { (d.serial) } }
            } } }
        } }
    }
}

pub fn snapshots(all: &[Snapshot]) -> Html {
    let mut of: BTreeMap<&str, Vec<&Snapshot>> = BTreeMap::new();
    for s in all {
        let dataset = s.name.split('@').next().unwrap_or_default();
        of.entry(dataset).or_default().push(s);
    }
    for list in of.values_mut() {
        list.sort_by_key(|s| std::cmp::Reverse(s.created));
    }
    if of.is_empty() {
        return none("There are no snapshots.");
    }
    html! {
        @for (dataset, list) in of {
            details {
                summary { (dataset) " " span.dull {
                    (list.len()) ", latest " (time(list[0].created))
                } }
                div.wide { table {
                    thead { tr {
                        th { "Snapshot" } th { "Taken" } th { "Made by" }
                        th.number { "Frees" } th.number { "Holds" }
                    } }
                    tbody { @for s in list { tr {
                        td { (s.name.split('@').nth(1).unwrap_or_default()) }
                        td { (time(s.created)) }
                        td { @match &s.made_by {
                            Some(MadeBy::Policy(p)) => { "policy " (p) }
                            Some(MadeBy::Update(w)) => { "update of " (w) }
                            None => {}
                        } }
                        td.number { (bytes(s.used)) }
                        td.number { (bytes(s.referenced)) }
                    } } }
                } }
            }
        }
    }
}

pub fn shares(s: &Shares) -> Html {
    let exports = s.config.as_ref().map(|c| &c.shares.nfs[..]);
    let set = |at: u64| match at {
        0 => badge(Mood::Warn, "none"),
        t => html! { "set " (time(t)) },
    };
    let offered = |yes: bool| match yes {
        true => badge(Mood::Good, "yes"),
        false => badge(Mood::Warn, "no"),
    };
    html! {
        h2 { "NFS" }
        @match exports {
            None => (none("The config can't be read by this version.")),
            Some([]) => (none("Nothing is exported.")),
            Some(exports) => div.wide { table {
                thead { tr { th { "Dataset" } th { "Clients" } th { "Access" } th { "Becomes nobody" } } }
                tbody { @for x in exports { @for c in &x.clients { tr {
                    td { (x.dataset) @if x.children { " and below" } }
                    td { (c.hosts) }
                    td { (match c.access { Access::Ro => "read", Access::Rw => "read and write" }) }
                    td { (match c.squash { Squash::None => "no one", Squash::Root => "root", Squash::All => "everyone" }) }
                } } } }
            } },
        }
        h2 { "NVMe over TCP" }
        @if s.nvme.shares.is_empty() { (none("No volume is offered.")) } @else {
            div.wide { table {
                thead { tr { th { "Volume" } th { "Offered" } th { "Machine" } th { "Key" } } }
                tbody { @for v in &s.nvme.shares { @for h in &v.hosts { tr {
                    td title=(v.nqn) { (v.volume) }
                    td { (offered(v.offered)) }
                    td { code { (h.name) } }
                    td { (set(h.key_set)) }
                } } } }
            } }
        }
        h2 { "iSCSI" }
        @if s.iscsi.shares.is_empty() { (none("No volume is offered.")) } @else {
            div.wide { table {
                thead { tr { th { "Volume" } th { "Offered" } th { "Machine" } th { "Secret" } } }
                tbody { @for v in &s.iscsi.shares { @for i in &v.initiators { tr {
                    td title=(v.iqn) { (v.volume) }
                    td { (offered(v.offered)) }
                    td { code { (i.name) } }
                    td { (set(i.secret_set)) }
                } } } }
            } }
        }
        h2 { "Copies of other hosts' datasets" }
        @if s.copies.is_empty() { (none("None are kept.")) } @else {
            div.wide { table {
                thead { tr {
                    th { "Dataset" } th { "Copy" } th { "Latest" } th.number { "Snapshots" } th { "State" }
                } }
                tbody { @for c in &s.copies { tr {
                    td { (c.pull) ": " (c.dataset) }
                    td { (c.copy) }
                    td { @if c.latest_time > 0 { (time(c.latest_time)) } }
                    td.number { (c.snapshots) }
                    td {
                        @if !c.error.is_empty() { (badge(Mood::Bad, &c.error)) }
                        @else if !c.fetching.is_empty() {
                            "fetching " (c.fetching) ", " (bytes(c.fetched_bytes))
                        }
                        @else { (badge(Mood::Good, "ok")) }
                    }
                } } }
            } }
        }
    }
}

pub fn workloads(all: &[Workload]) -> Html {
    if all.is_empty() {
        return none("There are none.");
    }
    html! {
        div.wide { table {
            thead { tr {
                th { "Name" } th { "State" } th { "Since" } th.number { "Restarts" } th { "Image" }
            } }
            tbody { @for w in all { tr {
                td { a href={ "/workloads/" (w.name) } { (w.name) } }
                td { (badge(workload_mood(&w.state), &w.state)) }
                td { @if w.since > 0 { (time(w.since)) } }
                td.number { (w.restarts) }
                td { code { (w.image) } }
            } } }
        } }
    }
}

pub fn logs(lines: &[LogLine]) -> Html {
    if lines.is_empty() {
        return none("It hasn't said anything.");
    }
    html! {
        pre { @for l in lines { span.dull { (utc(l.time / 1_000_000)) } " " (l.message) "\n" } }
    }
}

pub fn events(all: &[Event]) -> Html {
    if all.is_empty() {
        return none("Nothing has happened since the host's API started.");
    }
    html! {
        div.wide { table {
            thead { tr { th { "Time" } th { "Severity" } th { "Event" } } }
            tbody { @for e in all { tr {
                td { (time(e.time)) }
                td { @match e.severity() {
                    Severity::Critical => (badge(Mood::Bad, "critical")),
                    Severity::Warning => (badge(Mood::Warn, "warning")),
                    Severity::Info | Severity::Unspecified => (badge(Mood::Dull, "info")),
                } }
                td { (e.message) }
            } } }
        } }
    }
}

pub fn config(now: &GetConfigResponse, plan: Option<&Result<Plan, String>>) -> Html {
    html! {
        @match plan {
            None => p {
                @if now.generation == 0 { "No config is applied yet." }
                @else { "This is generation " (now.generation) ", the one applied." }
                " Change it here to see what that would do. Nothing is changed from this page."
            },
            Some(Err(why)) => pre.note.bad { (why) },
            Some(Ok(p)) => (planned(p)),
        }
        form method="post" action="/config" {
            label for="config" { "Config" }
            textarea #config name="config" rows="30" spellcheck="false" autocomplete="off" {
                // A browser drops the first newline after the tag.
                "\n" (now.config_yaml)
            }
            button { "Plan" }
        }
    }
}

fn planned(p: &Plan) -> Html {
    html! {
        section.plan {
            @for b in &p.blockers { p.note.bad { "Blocked: " (b) } }
            @for w in &p.warnings { p.note.warn { (w) } }
            @if p.steps.is_empty() {
                p { "No changes." }
            } @else {
                ol { @for s in &p.steps {
                    li.bad[s.destructive()] {
                        (s) @if s.destructive() { " " (badge(Mood::Bad, "can't be undone")) }
                    }
                } }
                @if p.blockers.is_empty() {
                    p { "To apply it, save the config to a file and sign the plan with your key:" }
                    pre {
                        "nookctl apply -f nook.yaml"
                        @if p.needs_approval() { " --approve " (p.hash) }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_times_are_microseconds() {
        let page = logs(&[LogLine {
            time: 1_797_139_815_000_000,
            message: "up".into(),
        }]);
        assert!(page.into_string().contains("2026-12-13 05:30:15Z"));
    }

    #[test]
    fn the_approval_command_has_the_whole_hash() {
        let step = nook_plan::Step::WipeDisk {
            disk: "sda".into(),
            serial: "A".into(),
            device: "/dev/sda".into(),
            signatures: vec![],
        };
        let p = Plan::new(vec![step], vec![], vec![]);
        let page = planned(&p).into_string();
        assert!(page.contains(&format!("--approve {}<", p.hash)), "{page}");
    }
}
