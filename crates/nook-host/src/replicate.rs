//! Copies of datasets between hosts. The one that keeps the copies asks, and
//! both sides go by their own config, whatever the other one or nookd says.
//!
//! Only snapshots that the source's policies took are sent.

use std::collections::BTreeSet;
use std::io::{Read, Write};

use nook_config::{Keep, Pull, Replication};
use nook_zfs::stream::Header;
use nook_zfs::{Error, Point, Zfs};
use serde::{Deserialize, Serialize};

use crate::{ErrorKind, HostError};

/// A dataset another host may fetch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    pub dataset: String,
    /// The snapshots it can have, and bookmarks of those it had, oldest first.
    pub points: Vec<Point>,
    /// Why there are none.
    pub error: Option<String>,
}

/// What to send of a dataset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Part {
    /// A snapshot: what changed since the one with the GUID `since`, or all of it.
    Snapshot { name: String, since: Option<u64> },
    /// The rest of an interrupted one.
    Resume { token: String },
}

/// The copy this host keeps, or is to keep, of another's dataset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Copy {
    /// The name of the config's entry.
    pub pull: String,
    /// On the other host.
    pub dataset: String,
    /// On this one.
    pub copy: String,
    pub exists: bool,
    /// The copy's snapshots, oldest first.
    pub snapshots: Vec<Point>,
    pub partial: Option<Partial>,
}

/// What an interrupted receive left.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Partial {
    pub token: String,
    /// The snapshot's name after `dataset@`.
    pub snapshot: String,
    pub guid: u64,
}

/// What to do next for a copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Next {
    /// The copy has everything it is to have.
    Nothing,
    /// The snapshot that was being received is gone from the source.
    Abandon,
    /// Fetch `part` and receive it as `snapshot`.
    Fetch { snapshot: String, part: Part },
}

/// Which policy took the snapshot called `name`, if one did.
fn kind_of(name: &str) -> Option<&'static str> {
    let (kind, stamp) = name.strip_prefix("nook-")?.split_once('-')?;
    let kinds = Keep::default().kinds();
    let (kind, _) = kinds.into_iter().find(|(k, _)| *k == kind)?;
    let ok = !stamp.is_empty() && stamp.chars().all(|c| c.is_ascii_alphanumeric());
    ok.then_some(kind)
}

/// Work out what to do next for `copy`, from what the other host offers.
pub fn next(offer: &Offer, copy: &Copy, keep: &Keep) -> Result<Next, String> {
    if let Some(e) = &offer.error {
        return Err(e.clone());
    }
    let offered: Vec<(&Point, &str)> = offer
        .points
        .iter()
        .filter_map(|p| Some((p, p.snapshot()?)))
        .collect();
    if let Some(partial) = &copy.partial {
        return Ok(if offered.iter().any(|(p, _)| p.guid == partial.guid) {
            Next::Fetch {
                snapshot: partial.snapshot.clone(),
                part: Part::Resume {
                    token: partial.token.clone(),
                },
            }
        } else {
            Next::Abandon
        });
    }
    let fetch = |name: &str, since| Next::Fetch {
        snapshot: name.into(),
        part: Part::Snapshot {
            name: name.into(),
            since,
        },
    };
    let of_kind = |kind: &'static str| {
        let name = move |(_, n): &&(&Point, &str)| kind_of(n) == Some(kind);
        offered.iter().filter(name)
    };
    let wanted = || keep.kinds().into_iter().filter(|(_, n)| *n > 0);

    let Some(have) = copy.snapshots.last() else {
        if copy.exists {
            return Err(format!(
                "{} exists and isn't a copy; fetch into another dataset",
                copy.copy
            ));
        }
        // The kind that lasts longest, so that the source still has it if a
        // long first copy is interrupted.
        return wanted()
            .rev()
            .find_map(|(kind, _)| of_kind(kind).next_back())
            .map(|(_, name)| fetch(name, None))
            .ok_or_else(|| {
                let kinds: Vec<_> = wanted().map(|(k, _)| k).collect();
                format!(
                    "{} has no {} snapshot to copy yet; it needs a snapshot policy",
                    offer.dataset,
                    kinds.join(" or ")
                )
            });
    };
    let Some(base) = offer.points.iter().find(|p| p.guid == have.guid) else {
        return Err(format!(
            "{} and {} no longer have a snapshot in common; to start over, fetch into another dataset",
            offer.dataset, copy.copy
        ));
    };
    Ok(wanted()
        .flat_map(|(kind, _)| of_kind(kind))
        .filter(|(p, _)| p.txg > base.txg)
        .min_by_key(|(p, _)| p.txg)
        .map_or(Next::Nothing, |(_, name)| fetch(name, Some(have.guid))))
}

fn invalid(e: impl std::fmt::Display) -> HostError {
    HostError::new(ErrorKind::Invalid, e)
}

fn denied(e: impl std::fmt::Display) -> HostError {
    HostError::new(ErrorKind::Denied, e)
}

fn failed(e: Error) -> HostError {
    let kind = match e {
        Error::NotFound(_) => ErrorKind::Precondition,
        _ => ErrorKind::Unavailable,
    };
    // zfs can follow its error with its whole usage.
    let e = match e {
        Error::Command { stderr, .. } => stderr.lines().take(3).collect::<Vec<_>>().join("; "),
        e => e.to_string(),
    };
    HostError::new(kind, e)
}

/// The bookmarks that `reader` needs are called this and the snapshot's name.
/// A reader's name can't have the colon.
fn mark(reader: &str) -> String {
    format!("nook-for:{reader}:")
}

/// What `reader` can have of `dataset`: the policies' snapshots and its own
/// bookmarks.
fn points_for(zfs: &dyn Zfs, reader: &str, dataset: &str) -> Result<Vec<Point>, Error> {
    let mark = mark(reader);
    let mut points = zfs.points(dataset)?;
    points.retain(|p| {
        p.snapshot().is_some_and(|n| kind_of(n).is_some())
            || p.bookmark().is_some_and(|n| n.starts_with(&mark))
    });
    Ok(points)
}

pub(crate) fn offers(zfs: &dyn Zfs, cfg: &Replication, reader: &str) -> Vec<Offer> {
    let datasets: BTreeSet<&String> = cfg
        .allow
        .iter()
        .filter(|a| a.name == reader)
        .flat_map(|a| &a.datasets)
        .collect();
    datasets
        .into_iter()
        .map(|dataset| {
            let (points, error) = match points_for(zfs, reader, dataset) {
                Ok(points) => (points, None),
                Err(e) => (Vec::new(), Some(failed(e).message)),
            };
            Offer {
                dataset: dataset.clone(),
                points,
                error,
            }
        })
        .collect()
}

/// Send `reader` a part of `dataset`, if the config allows it.
pub(crate) fn send(
    zfs: &dyn Zfs,
    cfg: &Replication,
    reader: &str,
    dataset: &str,
    part: &Part,
    out: &mut dyn Write,
) -> Result<(), HostError> {
    let allowed = cfg
        .allow
        .iter()
        .any(|a| a.name == reader && a.datasets.iter().any(|d| d == dataset));
    if !allowed {
        return Err(denied(format!("{reader} isn't allowed to fetch {dataset}")));
    }
    let points = points_for(zfs, reader, dataset).map_err(failed)?;
    let gone = |what: &str| HostError::new(ErrorKind::Precondition, format!("{what} is gone"));
    let snapshot = |name: &str| {
        points
            .iter()
            .find(|p| p.snapshot() == Some(name))
            .ok_or_else(|| gone(&format!("{dataset}@{name}")))
    };
    match part {
        Part::Snapshot { name, since } => {
            let to = snapshot(name)?;
            let base = match since {
                None => None,
                Some(guid) => Some(
                    points
                        .iter()
                        .find(|p| p.guid == *guid && p.txg < to.txg)
                        .ok_or_else(|| gone("the snapshot to send the changes since"))?,
                ),
            };
            let mark = mark(reader);
            if let Some(base) = base {
                let old = |p: &&Point| p.bookmark().is_some() && p.txg < base.txg;
                for p in points.iter().filter(old) {
                    if let Err(e) = zfs.destroy_bookmark(&p.name) {
                        tracing::warn!("replication: {e}");
                    }
                }
            }
            let mark = format!("{mark}{name}");
            if !points.iter().any(|p| p.bookmark() == Some(&mark)) {
                // Without it the next increment needs this snapshot itself.
                if let Err(e) = zfs.bookmark(&to.name, &format!("{dataset}#{mark}")) {
                    tracing::warn!("replication: {e}");
                }
            }
            tracing::info!(%reader, snapshot = %to.name, base = base.map(|b| b.name.as_str()), "sending");
            zfs.send(&to.name, base.map(|b| b.name.as_str()), out)
        }
        Part::Resume { token } => {
            let t = zfs.read_token(token).map_err(invalid)?;
            let name = t
                .snapshot
                .strip_prefix(dataset)
                .and_then(|n| n.strip_prefix('@'))
                .ok_or_else(|| denied(format!("the token is for {}", t.snapshot)))?;
            if snapshot(name)?.guid != t.guid {
                return Err(gone(&t.snapshot));
            }
            if t.from_guid != 0 && !points.iter().any(|p| p.guid == t.from_guid) {
                return Err(gone("the snapshot to send the changes since"));
            }
            tracing::info!(%reader, snapshot = %t.snapshot, "resuming");
            zfs.resume_send(token, out)
        }
    }
    .map_err(failed)
}

pub(crate) fn copies(zfs: &dyn Zfs, cfg: &Replication) -> Result<Vec<Copy>, HostError> {
    const TOKEN: &str = "receive_resume_token";
    let mut out = Vec::new();
    for pull in &cfg.pull {
        // Parents before their children.
        for dataset in pull.datasets.iter().collect::<BTreeSet<_>>() {
            let copy = pull.copy_of(dataset);
            let token = match zfs.properties(&copy, &[TOKEN.into()]) {
                Ok(p) => Some(p.get(TOKEN).map(|v| v.value.clone()).unwrap_or_default()),
                Err(e) if missing(&e) => None,
                Err(e) => return Err(failed(e)),
            };
            let mut snapshots = match token {
                Some(_) => zfs.points(&copy).map_err(failed)?,
                None => Vec::new(),
            };
            snapshots.retain(|p| p.snapshot().is_some());
            let partial = match token.as_deref() {
                None | Some("" | "-") => None,
                Some(token) => {
                    let t = zfs.read_token(token).map_err(failed)?;
                    Some(Partial {
                        snapshot: t
                            .snapshot
                            .split_once('@')
                            .map(|(_, n)| n.to_string())
                            .unwrap_or_default(),
                        guid: t.guid,
                        token: token.into(),
                    })
                }
            };
            out.push(Copy {
                pull: pull.name.clone(),
                dataset: dataset.clone(),
                copy,
                exists: token.is_some(),
                snapshots,
                partial,
            });
        }
    }
    Ok(out)
}

fn missing(e: &Error) -> bool {
    match e {
        Error::NotFound(_) => true,
        Error::Command { stderr, .. } => stderr.ends_with("dataset does not exist"),
        _ => false,
    }
}

/// The config's entry called `pull`, if it fetches `dataset`.
fn entry<'a>(cfg: &'a Replication, pull: &str, dataset: &str) -> Result<&'a Pull, HostError> {
    cfg.pull
        .iter()
        .find(|p| p.name == pull && p.datasets.iter().any(|d| d == dataset))
        .ok_or_else(|| denied(format!("the config has no {pull} that fetches {dataset}")))
}

/// Receive a stream into the copy of `dataset` and delete the snapshots past
/// the number to keep.
pub(crate) fn receive(
    zfs: &dyn Zfs,
    cfg: &Replication,
    pull: &str,
    dataset: &str,
    snapshot: &str,
    input: &mut dyn Read,
) -> Result<(), HostError> {
    let pull = entry(cfg, pull, dataset)?;
    if kind_of(snapshot).is_none() {
        return Err(invalid(format!("{snapshot} isn't a policy's snapshot")));
    }
    let copy = pull.copy_of(dataset);
    make_parents(zfs, &pull.into, &copy)?;
    let (header, bytes) = Header::read(input).map_err(invalid)?;
    if header.name.split_once('@').map(|(_, n)| n) != Some(snapshot) {
        return Err(invalid(format!(
            "asked for {dataset}@{snapshot} and got {}",
            header.name
        )));
    }
    zfs.receive(
        &format!("{copy}@{snapshot}"),
        header.volume,
        &mut Read::chain(&bytes[..], input),
    )
    .map_err(failed)?;
    tracing::info!(snapshot = %format!("{copy}@{snapshot}"), "received");
    prune(zfs, &copy, &pull.keep);
    Ok(())
}

/// Make the datasets between `into` and `copy`, which hold nothing themselves.
fn make_parents(zfs: &dyn Zfs, into: &str, copy: &str) -> Result<(), HostError> {
    let exists = |ds: &str| match zfs.properties(ds, &["type".into()]) {
        Ok(_) => Ok(true),
        Err(e) if missing(&e) => Ok(false),
        Err(e) => Err(failed(e)),
    };
    if !exists(into)? {
        return Err(HostError::new(
            ErrorKind::Precondition,
            format!("{into} doesn't exist; add it to storage.datasets"),
        ));
    }
    let names = copy.strip_prefix(into).unwrap_or_default();
    let mut parent = into.to_string();
    let names: Vec<&str> = names.split('/').filter(|n| !n.is_empty()).collect();
    for name in names.iter().take(names.len().saturating_sub(1)) {
        parent = format!("{parent}/{name}");
        if !exists(&parent)? {
            zfs.create_dataset(&parent, &[("canmount".into(), "off".into())].into())
                .map_err(failed)?;
        }
    }
    Ok(())
}

/// Delete each kind's oldest snapshots past the number to keep, but never the
/// latest of all, which the next increment builds on.
fn prune(zfs: &dyn Zfs, copy: &str, keep: &Keep) {
    let points = match zfs.points(copy) {
        Ok(p) => p,
        Err(e) => return tracing::warn!("replication: {copy}: {e}"),
    };
    let snapshots: Vec<&Point> = points.iter().filter(|p| p.snapshot().is_some()).collect();
    let latest = snapshots.last().map(|p| p.guid);
    for (kind, count) in keep.kinds().into_iter().filter(|(_, n)| *n > 0) {
        let ours: Vec<&&Point> = snapshots
            .iter()
            .filter(|p| p.snapshot().and_then(kind_of) == Some(kind))
            .collect();
        let excess = ours.len().saturating_sub(count as usize);
        for p in ours.iter().take(excess).filter(|p| Some(p.guid) != latest) {
            match zfs.destroy_snapshot(&p.name) {
                Ok(()) => tracing::info!("replication: destroyed {}", p.name),
                Err(e) => tracing::warn!("replication: {e}"),
            }
        }
    }
}

/// Drop what an interrupted receive left of `dataset`.
pub(crate) fn abandon(
    zfs: &dyn Zfs,
    cfg: &Replication,
    pull: &str,
    dataset: &str,
) -> Result<(), HostError> {
    let copy = entry(cfg, pull, dataset)?.copy_of(dataset);
    tracing::info!("replication: dropping what was received of {copy}'s next snapshot");
    zfs.abandon_receive(&copy).map_err(failed)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use nook_zfs::CreatePool;
    use nook_zfs::fake::FakeZfs;

    use super::*;

    /// One fake with the source's pool `tank` and the copies' pool `vault`.
    fn zfs() -> FakeZfs {
        let z = FakeZfs::new();
        for pool in ["tank", "vault"] {
            z.create_pool(&CreatePool {
                name: pool.into(),
                vdev_type: None,
                devices: vec![format!("/dev/{pool}").into()],
                spares: vec![],
                properties: BTreeMap::new(),
                root_properties: BTreeMap::new(),
            })
            .unwrap();
        }
        for ds in ["tank/apps/db", "tank/secret", "vault/home"] {
            z.create_dataset(ds, &BTreeMap::new()).unwrap();
        }
        z
    }

    fn cfg(keep: &str) -> Replication {
        serde_json::from_str(&format!(
            r#"{{
              "allow": [{{ "name": "backup", "datasets": ["tank/apps/db"] }}],
              "pull": [{{
                "name": "home", "from": "nas", "ca": "", "cert": "",
                "datasets": ["tank/apps/db"], "into": "vault/home", "keep": {keep}
              }}]
            }}"#
        ))
        .unwrap()
    }

    const DB: &str = "tank/apps/db";

    fn look(z: &FakeZfs, cfg: &Replication) -> Result<Next, String> {
        let offer = &offers(z, cfg, "backup")[0];
        next(offer, &copies(z, cfg).unwrap()[0], &cfg.pull[0].keep)
    }

    /// Fetch until there is nothing left to, and return what was.
    fn run(z: &FakeZfs, cfg: &Replication) -> Vec<String> {
        let mut got = Vec::new();
        loop {
            match look(z, cfg).unwrap() {
                Next::Nothing => return got,
                Next::Abandon => abandon(z, cfg, "home", DB).unwrap(),
                Next::Fetch { snapshot, part } => {
                    let mut stream = Vec::new();
                    send(z, cfg, "backup", DB, &part, &mut stream).unwrap();
                    receive(z, cfg, "home", DB, &snapshot, &mut &stream[..]).unwrap();
                    got.push(snapshot);
                }
            }
        }
    }

    #[test]
    fn copies_what_is_kept_and_goes_on_from_a_bookmark() {
        let (z, cfg) = (zfs(), cfg(r#"{ "daily": 2 }"#));
        let none = look(&z, &cfg).unwrap_err();
        assert!(none.contains("no daily snapshot"), "{none}");
        for (i, name) in ["nook-daily-1", "nook-daily-2", "nook-hourly-3", "mine"]
            .iter()
            .enumerate()
        {
            z.add_snapshot(&format!("{DB}@{name}"), i as u64);
        }
        // The first copy is of the latest; what came before isn't sent.
        assert_eq!(run(&z, &cfg), ["nook-daily-2"]);
        z.add_snapshot(&format!("{DB}@nook-daily-4"), 4);
        z.add_snapshot(&format!("{DB}@nook-daily-5"), 5);
        z.destroy_snapshot(&format!("{DB}@nook-daily-2")).unwrap();
        assert_eq!(run(&z, &cfg), ["nook-daily-4", "nook-daily-5"]);
        assert!(z.calls().contains(&format!(
            "send {DB}@nook-daily-4 since {DB}#nook-for:backup:nook-daily-2"
        )));
        assert_eq!(run(&z, &cfg), [""; 0]);

        let copy = &copies(&z, &cfg).unwrap()[0];
        let kept: Vec<_> = copy.snapshots.iter().filter_map(Point::snapshot).collect();
        assert_eq!(kept, ["nook-daily-4", "nook-daily-5"]);
        let marks: Vec<String> = z
            .points(DB)
            .unwrap()
            .iter()
            .filter_map(|p| Some(p.bookmark()?.to_string()))
            .collect();
        assert_eq!(
            marks,
            [
                "nook-for:backup:nook-daily-4",
                "nook-for:backup:nook-daily-5"
            ]
        );
    }

    #[test]
    fn resumes_and_starts_over_once_the_source_deleted_it() {
        let (z, cfg) = (zfs(), cfg(r#"{ "daily": 2, "monthly": 1 }"#));
        z.add_snapshot(&format!("{DB}@nook-monthly-1"), 1);
        z.add_snapshot(&format!("{DB}@nook-daily-2"), 2);
        let Next::Fetch { snapshot, part } = look(&z, &cfg).unwrap() else {
            panic!("nothing to fetch")
        };
        assert_eq!(snapshot, "nook-monthly-1", "the one that lasts longest");
        let mut stream = Vec::new();
        send(&z, &cfg, "backup", DB, &part, &mut stream).unwrap();
        let cut = &mut &stream[..5000];
        assert!(receive(&z, &cfg, "home", DB, &snapshot, cut).is_err());
        assert!(matches!(
            look(&z, &cfg).unwrap(),
            Next::Fetch {
                part: Part::Resume { .. },
                ..
            }
        ));
        z.destroy_snapshot(&format!("{DB}@nook-monthly-1")).unwrap();
        assert_eq!(look(&z, &cfg).unwrap(), Next::Abandon);
        assert_eq!(run(&z, &cfg), ["nook-daily-2"]);
    }

    #[test]
    fn never_replaces_what_is_there() {
        let (z, cfg) = (zfs(), cfg(r#"{ "daily": 2 }"#));
        z.add_snapshot(&format!("{DB}@nook-daily-1"), 1);
        z.create_dataset("vault/home/apps/db", &BTreeMap::new())
            .unwrap();
        let e = look(&z, &cfg).unwrap_err();
        assert!(e.contains("exists and isn't a copy"), "{e}");
        z.add_snapshot("vault/home/apps/db@nook-daily-0", 0);
        let e = look(&z, &cfg).unwrap_err();
        assert!(e.contains("no longer have a snapshot in common"), "{e}");
    }

    #[test]
    fn the_source_sends_only_what_its_config_allows() {
        let (z, cfg) = (zfs(), cfg(r#"{ "daily": 2 }"#));
        for ds in [DB, "tank/secret"] {
            z.add_snapshot(&format!("{ds}@nook-daily-1"), 1);
            z.add_snapshot(&format!("{ds}@mine"), 2);
        }
        let offer = offers(&z, &cfg, "backup");
        assert_eq!(offer.len(), 1);
        assert_eq!(offer[0].points.len(), 1, "only the policy's");
        assert!(offers(&z, &cfg, "other").is_empty());

        let whole = |name: &str| Part::Snapshot {
            name: name.into(),
            since: None,
        };
        let mut secret = Vec::new();
        z.send("tank/secret@nook-daily-1", None, &mut secret)
            .unwrap();
        assert!(z.receive("vault/x@y", false, &mut &secret[..1000]).is_err());
        let token = z
            .properties("vault/x", &["receive_resume_token".into()])
            .unwrap()["receive_resume_token"]
            .value
            .clone();
        let calls = z.calls().len();
        for (reader, dataset, part) in [
            ("other", DB, whole("nook-daily-1")),
            ("backup", "tank/secret", whole("nook-daily-1")),
            ("backup", DB, whole("mine")),
            ("backup", DB, Part::Resume { token }),
        ] {
            let mut out = Vec::new();
            let e = send(&z, &cfg, reader, dataset, &part, &mut out).unwrap_err();
            assert!(out.is_empty());
            assert!(
                matches!(e.kind, ErrorKind::Denied | ErrorKind::Precondition),
                "{e}"
            );
        }
        assert_eq!(z.calls().len(), calls, "nothing was sent or marked");
    }

    #[test]
    fn the_copy_takes_only_what_it_asked_for_where_the_config_says() {
        let (z, cfg) = (zfs(), cfg(r#"{ "daily": 2 }"#));
        z.add_snapshot(&format!("{DB}@nook-daily-1"), 1);
        let mut stream = Vec::new();
        z.send(&format!("{DB}@nook-daily-1"), None, &mut stream)
            .unwrap();
        let mut package = stream.clone();
        package[16] = 2;
        for (pull, dataset, snapshot, stream) in [
            ("other", DB, "nook-daily-1", &stream),
            ("home", "tank/secret", "nook-daily-1", &stream),
            ("home", DB, "x", &stream),
            ("home", DB, "nook-daily-2", &stream),
            ("home", DB, "nook-daily-1", &package),
        ] {
            let got = receive(&z, &cfg, pull, dataset, snapshot, &mut &stream[..]);
            assert!(got.is_err(), "{pull} {dataset} {snapshot}");
        }
        assert!(!z.calls().iter().any(|c| c.starts_with("receive")));
    }

    #[test]
    fn only_the_policies_names_count() {
        assert_eq!(kind_of("nook-daily-20261213T050000Z"), Some("daily"));
        for other in [
            "mine",
            "nook-daily-",
            "nook-yearly-1",
            "nook-daily-1,2",
            "nook-update-x-1",
        ] {
            assert_eq!(kind_of(other), None, "{other}");
        }
    }
}
