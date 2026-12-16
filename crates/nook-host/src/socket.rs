//! The helper protocol: one JSON request per connection, answered with one
//! JSON `Result`, each on a single line.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nook_config::Config;
use nook_pki::approval::Approval;
use nook_plan::Plan;
use nook_zfs::Snapshot;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::snapshots::Report;
use crate::{
    Action, Applied, BayInfo, DiskInfo, ErrorKind, Host, HostError, LogLine, PasswordList,
    PoolsInfo, Updates, WorkloadList,
};

/// Longest request the helper reads. Configs are small; this bounds what a
/// misbehaving client can make the helper buffer.
pub const MAX_REQUEST: u64 = 1 << 20;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
enum Request {
    Disks {},
    EmptyBays {},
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
}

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

fn dispatch(line: &str, host: &dyn Host) -> String {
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
        Request::Reboot { approval, caller } => reply(host.reboot(approval.as_ref(), &caller)),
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
    }
}

fn handle(conn: UnixStream, host: &dyn Host) -> io::Result<()> {
    // A client that never finishes its request mustn't hold a thread forever.
    conn.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut line = String::new();
    BufReader::new((&conn).take(MAX_REQUEST)).read_line(&mut line)?;
    let mut out = if line.ends_with('\n') {
        dispatch(&line, host)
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

    fn call<T: DeserializeOwned>(&self, req: &Request) -> Result<T, HostError> {
        let unavailable = |e: io::Error| {
            HostError::new(
                ErrorKind::Unavailable,
                format!("helper at {}: {e}", self.path.display()),
            )
        };
        let mut conn = UnixStream::connect(&self.path).map_err(unavailable)?;
        let mut line =
            serde_json::to_string(req).map_err(|e| HostError::new(ErrorKind::Internal, e))?;
        line.push('\n');
        conn.write_all(line.as_bytes()).map_err(unavailable)?;
        conn.shutdown(Shutdown::Write).map_err(unavailable)?;
        let mut answer = String::new();
        conn.read_to_string(&mut answer).map_err(unavailable)?;
        serde_json::from_str::<Result<T, HostError>>(&answer).map_err(|e| {
            HostError::new(ErrorKind::Internal, format!("bad answer from helper: {e}"))
        })?
    }
}

impl Host for Remote {
    fn disks(&self) -> Result<Vec<DiskInfo>, HostError> {
        self.call(&Request::Disks {})
    }

    fn empty_bays(&self) -> Result<Vec<BayInfo>, HostError> {
        self.call(&Request::EmptyBays {})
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

    fn reboot(&self, approval: Option<&Approval>, caller: &str) -> Result<(), HostError> {
        self.call(&Request::Reboot {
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
