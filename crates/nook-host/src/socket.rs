//! The helper protocol: one JSON request per connection, answered with one
//! JSON `Result`, each on a single line.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nook_config::{Config, Pull};
use nook_pki::approval::{Approval, Change};
use nook_plan::Plan;
use nook_zfs::Snapshot;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::snapshots::Report;
use crate::{
    Action, Applied, BayInfo, Copy, DiskInfo, ErrorKind, Host, HostError, IscsiShares, LogLine,
    NvmeShares, Offer, Part, PasswordList, PoolsInfo, Provisioning, Updates, WorkloadList,
};

/// Longest request the helper reads. Configs are small; this bounds what a
/// misbehaving client can make the helper buffer.
pub const MAX_REQUEST: u64 = 1 << 20;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
enum Request {
    Disks {},
    EmptyBays {},
    Devices {},
    Locate {
        disk: String,
        on: bool,
    },
    Pools {},
    Snapshots {
        dataset: Option<String>,
    },
    SnapshotReport {},
    Plan {
        config: Config,
    },
    Apply {
        config: Config,
        approval: Option<Approval>,
        caller: String,
    },
    Metrics {},
    Updates {
        check: bool,
    },
    Upgrade {
        version: String,
        approval: Option<Approval>,
        caller: String,
    },
    Reboot {
        maintenance: bool,
        approval: Option<Approval>,
        caller: String,
    },
    Toolbox {},
    OpenToolbox {
        image: String,
        seconds: u64,
        approval: Option<Approval>,
        caller: String,
    },
    Workloads {},
    ActOnWorkload {
        name: String,
        action: Action,
        approval: Option<Approval>,
        caller: String,
    },
    PlanRollback {
        name: String,
    },
    RollBack {
        name: String,
        approval: Option<Approval>,
        caller: String,
    },
    Passwords {},
    SetPassword {
        name: String,
        nt_hash: String,
        approval: Option<Approval>,
        caller: String,
    },
    Provisioned {
        who: String,
        name: Option<String>,
    },
    ChangeProvisioned {
        change: Change,
        approval: Option<Approval>,
        caller: String,
    },
    NvmeShares {},
    SetNvmeKey {
        name: String,
        key: String,
        approval: Option<Approval>,
        caller: String,
    },
    IscsiShares {},
    SetIscsiSecret {
        name: String,
        secret: String,
        approval: Option<Approval>,
        caller: String,
    },
    Unlock {
        dataset: String,
        /// In hex, since JSON has no bytes.
        key: String,
        approval: Option<Approval>,
        caller: String,
    },
    WorkloadLogs {
        name: String,
        after: Option<String>,
        lines: u32,
    },
    Offers {
        reader: String,
    },
    /// Answered with the stream in blocks, each after its length, and then the
    /// `Result`.
    SendSnapshot {
        reader: String,
        dataset: String,
        part: Part,
    },
    Pulls {},
    Copies {},
    /// Followed by the stream.
    ReceiveSnapshot {
        pull: String,
        dataset: String,
        snapshot: String,
    },
    AbandonCopy {
        pull: String,
        dataset: String,
    },
}

/// Puts each block's length before it. An empty one is the end.
struct Blocks<W: Write>(W);

impl<W: Write> Write for Blocks<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let block = &buf[..buf.len().min(MAX_BLOCK)];
        if block.is_empty() {
            return Ok(0);
        }
        self.0.write_all(&(block.len() as u32).to_be_bytes())?;
        self.0.write_all(block)?;
        Ok(block.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Longest block of a stream the helper sends at once.
const MAX_BLOCK: usize = 1 << 20;

fn reply<T: Serialize>(r: Result<T, HostError>) -> String {
    serde_json::to_string(&r).unwrap_or_else(|e| {
        serde_json::to_string(&Err::<(), _>(HostError::new(ErrorKind::Internal, e)))
            .expect("an error always serializes")
    })
}

fn validated(cfg: Config) -> Result<Config, HostError> {
    cfg.validated()
        .map_err(|e| HostError::new(ErrorKind::Invalid, e))
}

/// Answer the request in `line`. `rest` is what the client sends after it.
fn dispatch(line: &str, host: &dyn Host, conn: &UnixStream, rest: &mut dyn Read) -> String {
    let req = match serde_json::from_str::<Request>(line) {
        Ok(r) => r,
        Err(e) => {
            return reply::<()>(Err(HostError::new(
                ErrorKind::Invalid,
                format!("bad request: {e}"),
            )));
        }
    };
    match req {
        Request::Disks {} => reply(host.disks()),
        Request::EmptyBays {} => reply(host.empty_bays()),
        Request::Devices {} => reply(host.devices()),
        Request::Locate { disk, on } => reply(host.locate(&disk, on)),
        Request::Pools {} => reply(host.pools()),
        Request::Snapshots { dataset } => reply(host.snapshots(dataset.as_deref())),
        Request::SnapshotReport {} => reply(host.snapshot_report()),
        Request::Plan { config } => reply(validated(config).and_then(|c| host.plan(&c))),
        Request::Apply {
            config,
            approval,
            caller,
        } => reply(validated(config).and_then(|c| host.apply(&c, approval.as_ref(), &caller))),
        Request::Metrics {} => reply(host.metrics()),
        Request::Updates { check } => reply(host.updates(check)),
        Request::Upgrade {
            version,
            approval,
            caller,
        } => reply(host.upgrade(&version, approval.as_ref(), &caller)),
        Request::Reboot {
            maintenance,
            approval,
            caller,
        } => reply(host.reboot(maintenance, approval.as_ref(), &caller)),
        Request::Toolbox {} => reply(host.toolbox()),
        Request::OpenToolbox {
            image,
            seconds,
            approval,
            caller,
        } => reply(host.open_toolbox(&image, seconds, approval.as_ref(), &caller)),
        Request::Workloads {} => reply(host.workloads()),
        Request::ActOnWorkload {
            name,
            action,
            approval,
            caller,
        } => reply(host.act_on_workload(&name, action, approval.as_ref(), &caller)),
        Request::PlanRollback { name } => reply(host.plan_rollback(&name)),
        Request::RollBack {
            name,
            approval,
            caller,
        } => reply(host.roll_back(&name, approval.as_ref(), &caller)),
        Request::Passwords {} => reply(host.passwords()),
        Request::SetPassword {
            name,
            nt_hash,
            approval,
            caller,
        } => reply(host.set_password(&name, &nt_hash, approval.as_ref(), &caller)),
        Request::Provisioned { who, name } => reply(host.provisioned(&who, name.as_deref())),
        Request::ChangeProvisioned {
            change,
            approval,
            caller,
        } => reply(host.change_provisioned(&change, approval.as_ref(), &caller)),
        Request::NvmeShares {} => reply(host.nvme_shares()),
        Request::SetNvmeKey {
            name,
            key,
            approval,
            caller,
        } => reply(host.set_nvme_key(&name, &key, approval.as_ref(), &caller)),
        Request::IscsiShares {} => reply(host.iscsi_shares()),
        Request::SetIscsiSecret {
            name,
            secret,
            approval,
            caller,
        } => reply(host.set_iscsi_secret(&name, &secret, approval.as_ref(), &caller)),
        Request::Unlock {
            dataset,
            key,
            approval,
            caller,
        } => reply(
            hex::decode(key)
                .map_err(|e| HostError::new(ErrorKind::Invalid, format!("key: {e}")))
                .and_then(|key| host.unlock(&dataset, &key, approval.as_ref(), &caller)),
        ),
        Request::WorkloadLogs { name, after, lines } => {
            reply(host.workload_logs(&name, after.as_deref(), lines))
        }
        Request::Offers { reader } => reply(host.offers(&reader)),
        Request::Pulls {} => reply(host.pulls()),
        Request::Copies {} => reply(host.copies()),
        Request::AbandonCopy { pull, dataset } => reply(host.abandon_copy(&pull, &dataset)),
        Request::SendSnapshot {
            reader,
            dataset,
            part,
        } => {
            let sent = host.send_snapshot(&reader, &dataset, &part, &mut Blocks(conn));
            // The end of the blocks. If the client is gone, so is the answer.
            let _ = (&mut &*conn).write_all(&0u32.to_be_bytes());
            reply(sent)
        }
        Request::ReceiveSnapshot {
            pull,
            dataset,
            snapshot,
        } => {
            // A slow sender is nookd's to give up on.
            let _ = conn.set_read_timeout(None);
            let received = host.receive_snapshot(&pull, &dataset, &snapshot, rest);
            // Stop a client that is still sending, so that it reads the answer.
            let _ = conn.shutdown(Shutdown::Read);
            reply(received)
        }
    }
}

fn handle(conn: UnixStream, host: &dyn Host) -> io::Result<()> {
    // A client that never finishes its request mustn't hold a thread forever.
    conn.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut line = String::new();
    let mut reader = BufReader::new((&conn).take(MAX_REQUEST));
    reader.read_line(&mut line)?;
    reader.get_mut().set_limit(u64::MAX);
    let mut out = if line.ends_with('\n') {
        dispatch(&line, host, &conn, &mut reader)
    } else {
        reply::<()>(Err(HostError::new(
            ErrorKind::Invalid,
            format!("request is not one line of at most {MAX_REQUEST} bytes"),
        )))
    };
    out.push('\n');
    (&conn).write_all(out.as_bytes())?;
    // Closing with unread input makes the kernel reset the connection, which
    // can discard the answer before the client reads it.
    conn.shutdown(Shutdown::Write)?;
    io::copy(&mut (&conn).take(MAX_REQUEST), &mut io::sink()).map(drop)
}

/// Answer requests on `listener` until it fails, one thread per connection.
pub fn serve(listener: UnixListener, host: Arc<dyn Host>) -> io::Result<()> {
    loop {
        let (conn, _) = listener.accept()?;
        let host = host.clone();
        std::thread::spawn(move || {
            if let Err(e) = handle(conn, host.as_ref()) {
                tracing::debug!(error = %e, "helper connection failed");
            }
        });
    }
}

/// A [`Host`] reached through the helper's socket.
pub struct Remote {
    path: PathBuf,
}

impl Remote {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    fn unavailable(&self, e: io::Error) -> HostError {
        HostError::new(
            ErrorKind::Unavailable,
            format!("helper at {}: {e}", self.path.display()),
        )
    }

    fn ask(&self, req: &Request) -> Result<UnixStream, HostError> {
        let mut line =
            serde_json::to_string(req).map_err(|e| HostError::new(ErrorKind::Internal, e))?;
        line.push('\n');
        UnixStream::connect(&self.path)
            .and_then(|mut conn| conn.write_all(line.as_bytes()).map(|()| conn))
            .map_err(|e| self.unavailable(e))
    }

    fn answer<T: DeserializeOwned>(&self, mut conn: UnixStream) -> Result<T, HostError> {
        let mut answer = String::new();
        conn.read_to_string(&mut answer)
            .map_err(|e| self.unavailable(e))?;
        serde_json::from_str::<Result<T, HostError>>(&answer).map_err(|e| {
            HostError::new(ErrorKind::Internal, format!("bad answer from helper: {e}"))
        })?
    }

    fn call<T: DeserializeOwned>(&self, req: &Request) -> Result<T, HostError> {
        let conn = self.ask(req)?;
        conn.shutdown(Shutdown::Write)
            .map_err(|e| self.unavailable(e))?;
        self.answer(conn)
    }
}

impl Host for Remote {
    fn disks(&self) -> Result<Vec<DiskInfo>, HostError> {
        self.call(&Request::Disks {})
    }

    fn empty_bays(&self) -> Result<Vec<BayInfo>, HostError> {
        self.call(&Request::EmptyBays {})
    }

    fn devices(&self) -> Result<Vec<crate::devices::DeviceInfo>, HostError> {
        self.call(&Request::Devices {})
    }

    fn locate(&self, disk: &str, on: bool) -> Result<(), HostError> {
        self.call(&Request::Locate {
            disk: disk.into(),
            on,
        })
    }

    fn pools(&self) -> Result<PoolsInfo, HostError> {
        self.call(&Request::Pools {})
    }

    fn snapshots(&self, dataset: Option<&str>) -> Result<Vec<Snapshot>, HostError> {
        self.call(&Request::Snapshots {
            dataset: dataset.map(Into::into),
        })
    }

    fn snapshot_report(&self) -> Result<Report, HostError> {
        self.call(&Request::SnapshotReport {})
    }

    fn plan(&self, cfg: &Config) -> Result<Plan, HostError> {
        self.call(&Request::Plan {
            config: cfg.clone(),
        })
    }

    fn apply(
        &self,
        cfg: &Config,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<Applied, HostError> {
        self.call(&Request::Apply {
            config: cfg.clone(),
            approval: approval.cloned(),
            caller: caller.into(),
        })
    }

    fn metrics(&self) -> Result<String, HostError> {
        self.call(&Request::Metrics {})
    }

    fn updates(&self, check: bool) -> Result<Updates, HostError> {
        self.call(&Request::Updates { check })
    }

    fn upgrade(
        &self,
        version: &str,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError> {
        self.call(&Request::Upgrade {
            version: version.into(),
            approval: approval.cloned(),
            caller: caller.into(),
        })
    }

    fn toolbox(&self) -> Result<crate::toolbox::State, HostError> {
        self.call(&Request::Toolbox {})
    }

    fn open_toolbox(
        &self,
        image: &str,
        seconds: u64,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError> {
        self.call(&Request::OpenToolbox {
            image: image.into(),
            seconds,
            approval: approval.cloned(),
            caller: caller.into(),
        })
    }

    fn reboot(
        &self,
        maintenance: bool,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError> {
        self.call(&Request::Reboot {
            maintenance,
            approval: approval.cloned(),
            caller: caller.into(),
        })
    }

    fn workloads(&self) -> Result<WorkloadList, HostError> {
        self.call(&Request::Workloads {})
    }

    fn act_on_workload(
        &self,
        name: &str,
        action: Action,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError> {
        self.call(&Request::ActOnWorkload {
            name: name.into(),
            action,
            approval: approval.cloned(),
            caller: caller.into(),
        })
    }

    fn plan_rollback(&self, name: &str) -> Result<Plan, HostError> {
        self.call(&Request::PlanRollback { name: name.into() })
    }

    fn roll_back(
        &self,
        name: &str,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<Applied, HostError> {
        self.call(&Request::RollBack {
            name: name.into(),
            approval: approval.cloned(),
            caller: caller.into(),
        })
    }

    fn passwords(&self) -> Result<PasswordList, HostError> {
        self.call(&Request::Passwords {})
    }

    fn set_password(
        &self,
        name: &str,
        nt_hash: &str,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError> {
        self.call(&Request::SetPassword {
            name: name.into(),
            nt_hash: nt_hash.into(),
            approval: approval.cloned(),
            caller: caller.into(),
        })
    }

    fn provisioned(&self, who: &str, name: Option<&str>) -> Result<Provisioning, HostError> {
        self.call(&Request::Provisioned {
            who: who.into(),
            name: name.map(Into::into),
        })
    }

    fn change_provisioned(
        &self,
        change: &Change,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError> {
        self.call(&Request::ChangeProvisioned {
            change: change.clone(),
            approval: approval.cloned(),
            caller: caller.into(),
        })
    }

    fn nvme_shares(&self) -> Result<NvmeShares, HostError> {
        self.call(&Request::NvmeShares {})
    }

    fn set_nvme_key(
        &self,
        name: &str,
        key: &str,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError> {
        self.call(&Request::SetNvmeKey {
            name: name.into(),
            key: key.into(),
            approval: approval.cloned(),
            caller: caller.into(),
        })
    }

    fn iscsi_shares(&self) -> Result<IscsiShares, HostError> {
        self.call(&Request::IscsiShares {})
    }

    fn set_iscsi_secret(
        &self,
        name: &str,
        secret: &str,
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError> {
        self.call(&Request::SetIscsiSecret {
            name: name.into(),
            secret: secret.into(),
            approval: approval.cloned(),
            caller: caller.into(),
        })
    }

    fn unlock(
        &self,
        dataset: &str,
        key: &[u8],
        approval: Option<&Approval>,
        caller: &str,
    ) -> Result<(), HostError> {
        self.call(&Request::Unlock {
            dataset: dataset.into(),
            key: hex::encode(key),
            approval: approval.cloned(),
            caller: caller.into(),
        })
    }

    fn workload_logs(
        &self,
        name: &str,
        after: Option<&str>,
        lines: u32,
    ) -> Result<Vec<LogLine>, HostError> {
        self.call(&Request::WorkloadLogs {
            name: name.into(),
            after: after.map(Into::into),
            lines,
        })
    }

    fn offers(&self, reader: &str) -> Result<Vec<Offer>, HostError> {
        self.call(&Request::Offers {
            reader: reader.into(),
        })
    }

    fn send_snapshot(
        &self,
        reader: &str,
        dataset: &str,
        part: &Part,
        out: &mut dyn Write,
    ) -> Result<(), HostError> {
        let mut conn = self.ask(&Request::SendSnapshot {
            reader: reader.into(),
            dataset: dataset.into(),
            part: part.clone(),
        })?;
        let mut block = Vec::new();
        loop {
            let mut len = [0; 4];
            conn.read_exact(&mut len).map_err(|e| self.unavailable(e))?;
            let len = u32::from_be_bytes(len) as usize;
            if len == 0 {
                break;
            }
            block.resize(len.min(MAX_BLOCK), 0);
            conn.read_exact(&mut block)
                .map_err(|e| self.unavailable(e))?;
            out.write_all(&block)
                .map_err(|e| HostError::new(ErrorKind::Aborted, e))?;
        }
        self.answer(conn)
    }

    fn pulls(&self) -> Result<Vec<Pull>, HostError> {
        self.call(&Request::Pulls {})
    }

    fn copies(&self) -> Result<Vec<Copy>, HostError> {
        self.call(&Request::Copies {})
    }

    fn receive_snapshot(
        &self,
        pull: &str,
        dataset: &str,
        snapshot: &str,
        input: &mut dyn Read,
    ) -> Result<(), HostError> {
        let mut conn = self.ask(&Request::ReceiveSnapshot {
            pull: pull.into(),
            dataset: dataset.into(),
            snapshot: snapshot.into(),
        })?;
        // Whichever side it broke off on, the helper knows what it has.
        let _ = io::copy(input, &mut conn);
        let _ = conn.shutdown(Shutdown::Write);
        self.answer(conn)
    }

    fn abandon_copy(&self, pull: &str, dataset: &str) -> Result<(), HostError> {
        self.call(&Request::AbandonCopy {
            pull: pull.into(),
            dataset: dataset.into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;
    use crate::tests::{MIRROR, approve, fake, pki};

    fn helper() -> (tempfile::TempDir, PathBuf, nook_pki::Bundle) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("helper.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let pki = pki();
        let host = Arc::new(fake(&pki));
        std::thread::spawn(move || serve(listener, host));
        (dir, path, pki)
    }

    fn raw(path: &PathBuf, body: &[u8]) -> String {
        let mut c = UnixStream::connect(path).unwrap();
        // The helper may answer and close before reading everything we send.
        let _ = c.write_all(body);
        let _ = c.shutdown(Shutdown::Write);
        let mut out = String::new();
        c.read_to_string(&mut out).unwrap();
        out
    }

    /// Sends and receives `LEN` bytes, and stops halfway if told to.
    struct Streams {
        inner: crate::Local,
        got: std::sync::Mutex<usize>,
    }

    const LEN: usize = 3 * MAX_BLOCK + 5;

    macro_rules! forward {
        ($($name:ident($($arg:ident: $t:ty),*) -> $r:ty;)*) => {
            $(fn $name(&self, $($arg: $t),*) -> Result<$r, HostError> {
                self.inner.$name($($arg),*)
            })*
        };
    }

    impl Host for Streams {
        forward! {
            disks() -> Vec<DiskInfo>;
            empty_bays() -> Vec<BayInfo>;
            devices() -> Vec<crate::devices::DeviceInfo>;
            locate(disk: &str, on: bool) -> ();
            pools() -> PoolsInfo;
            snapshots(dataset: Option<&str>) -> Vec<Snapshot>;
            snapshot_report() -> Report;
            plan(cfg: &Config) -> Plan;
            apply(cfg: &Config, a: Option<&Approval>, c: &str) -> Applied;
            metrics() -> String;
            updates(c: bool) -> Updates;
            upgrade(v: &str, a: Option<&Approval>, c: &str) -> ();
            reboot(m: bool, a: Option<&Approval>, c: &str) -> ();
            toolbox() -> crate::toolbox::State;
            open_toolbox(i: &str, s: u64, a: Option<&Approval>, c: &str) -> ();
            workloads() -> WorkloadList;
            act_on_workload(n: &str, x: Action, a: Option<&Approval>, c: &str) -> ();
            plan_rollback(n: &str) -> Plan;
            roll_back(n: &str, a: Option<&Approval>, c: &str) -> Applied;
            passwords() -> PasswordList;
            set_password(n: &str, h: &str, a: Option<&Approval>, c: &str) -> ();
            provisioned(w: &str, n: Option<&str>) -> Provisioning;
            change_provisioned(x: &Change, a: Option<&Approval>, c: &str) -> ();
            nvme_shares() -> NvmeShares;
            set_nvme_key(n: &str, k: &str, a: Option<&Approval>, c: &str) -> ();
            iscsi_shares() -> IscsiShares;
            set_iscsi_secret(n: &str, s: &str, a: Option<&Approval>, c: &str) -> ();
            unlock(d: &str, k: &[u8], a: Option<&Approval>, c: &str) -> ();
            workload_logs(n: &str, a: Option<&str>, l: u32) -> Vec<LogLine>;
            offers(r: &str) -> Vec<Offer>;
            pulls() -> Vec<Pull>;
            copies() -> Vec<Copy>;
            abandon_copy(p: &str, d: &str) -> ();
        }

        fn send_snapshot(
            &self,
            _: &str,
            dataset: &str,
            _: &Part,
            out: &mut dyn Write,
        ) -> Result<(), HostError> {
            let cut = if dataset == "cut" { LEN / 2 } else { LEN };
            out.write_all(&vec![7; cut])
                .map_err(|e| HostError::new(ErrorKind::Internal, e))?;
            if cut < LEN {
                return Err(HostError::new(ErrorKind::Unavailable, "broke off"));
            }
            Ok(())
        }

        fn receive_snapshot(
            &self,
            _: &str,
            dataset: &str,
            _: &str,
            input: &mut dyn Read,
        ) -> Result<(), HostError> {
            if dataset == "cut" {
                input.read_exact(&mut [0; 10]).unwrap();
                return Err(HostError::new(ErrorKind::Invalid, "not that"));
            }
            *self.got.lock().unwrap() = io::copy(input, &mut io::sink()).unwrap() as usize;
            Ok(())
        }
    }

    #[test]
    fn streams_go_both_ways_and_end_in_an_answer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("helper.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let host = Arc::new(Streams {
            inner: fake(&pki()),
            got: Default::default(),
        });
        let served = host.clone();
        std::thread::spawn(move || serve(listener, served));
        let remote = Remote::new(&path);
        let part = Part::Resume { token: "1".into() };

        let mut out = Vec::new();
        remote.send_snapshot("r", "a", &part, &mut out).unwrap();
        assert_eq!(out, vec![7; LEN]);
        out.clear();
        let e = remote
            .send_snapshot("r", "cut", &part, &mut out)
            .unwrap_err();
        assert_eq!((e.message.as_str(), out.len()), ("broke off", LEN / 2));

        let mut input = io::repeat(1).take(LEN as u64);
        remote.receive_snapshot("p", "a", "s", &mut input).unwrap();
        assert_eq!(*host.got.lock().unwrap(), LEN);
        // It never ends by itself.
        let e = remote
            .receive_snapshot("p", "cut", "s", &mut io::repeat(1))
            .unwrap_err();
        assert_eq!(e.message, "not that");
    }

    #[test]
    fn every_operation_round_trips() {
        let (_dir, path, pki) = helper();
        let remote = Remote::new(&path);
        let cfg = Config::from_yaml(MIRROR).unwrap();

        assert_eq!(remote.disks().unwrap().len(), 4);
        let err = remote.locate("FAKE0000", true).unwrap_err();
        assert!(err.message.contains("sda has no locate light"), "{err}");
        let err = remote.locate("sdz", true).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Invalid);
        assert!(remote.pools().unwrap().pools.is_empty());
        let plan = remote.plan(&cfg).unwrap();
        assert!(plan.needs_approval());

        let err = remote.apply(&cfg, None, "test").unwrap_err();
        assert_eq!(err.kind, ErrorKind::Precondition);
        assert!(err.message.contains(&plan.hash), "{err}");

        let done = remote
            .apply(&cfg, Some(&approve(&pki, &plan)), "test")
            .unwrap();
        assert_eq!((done.steps_run, &done.plan), (1, &plan));
        assert_eq!(remote.pools().unwrap().pools[0].name, "tank");
        assert!(remote.snapshots(None).unwrap().is_empty());
        assert!(remote.snapshots(Some("tank")).unwrap().is_empty());
        for bad in ["-r", "tank/gone", "tank@x", ""] {
            let err = remote.snapshots(Some(bad)).unwrap_err();
            assert_eq!(err.kind, ErrorKind::Invalid, "{bad}: {err}");
        }
        assert_eq!(remote.snapshot_report().unwrap(), Report::default());
        assert!(remote.metrics().unwrap().contains("nook_pool_info"));
    }

    #[test]
    fn the_helper_validates_configs_itself() {
        let (_dir, path, _) = helper();
        let mut cfg = Config::from_yaml(MIRROR).unwrap();
        cfg.storage.pools[0].disks.truncate(1);
        let err = Remote::new(&path).plan(&cfg).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Invalid);
        assert!(err.message.contains("at least 2"), "{err}");
    }

    #[test]
    fn unknown_ops_fields_and_oversized_requests_are_refused() {
        let (_dir, path, _) = helper();
        for body in [
            &b"{\"op\":\"wipe\",\"disk\":\"sda\"}\n"[..],
            b"{\"op\":\"disks\",\"extra\":1}\n",
            b"not json\n",
        ] {
            let out = raw(&path, body);
            assert!(out.starts_with("{\"Err\":{\"kind\":\"Invalid\""), "{out}");
        }
        let big = vec![b' '; MAX_REQUEST as usize + 10];
        let out = raw(&path, &big);
        assert!(out.contains("at most"), "{out}");
    }

    #[test]
    fn a_missing_helper_is_unavailable() {
        let err = Remote::new("/nonexistent/helper.sock").disks().unwrap_err();
        assert_eq!(err.kind, ErrorKind::Unavailable);
    }
}
