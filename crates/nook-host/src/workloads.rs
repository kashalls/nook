//! What workloads are doing, and starting and stopping them. Everything that
//! knows systemd runs them is behind [`Workloads`].

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use nook_config::NEXT;
use nook_zfs::{Runner, SystemRunner};
use serde::{Deserialize, Serialize};

const TIMEOUT: Duration = Duration::from_secs(120);
const BOOT_ID: &str = "/proc/sys/kernel/random/boot_id";
/// The most log lines one request returns.
pub const MAX_LINES: u32 = 1000;
/// Longest log message passed on.
const MAX_MESSAGE: usize = 16 << 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Downloading,
    Packing,
    Mounting,
    /// Being given its network.
    Connecting,
    Running,
    /// Stopped by itself or failed to start, and is about to be tried again.
    Retrying,
    Stopping,
    Stopped,
    /// Not running, and one of its devices isn't attached.
    NoDevice,
    Failed,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            Self::Downloading => "downloading",
            Self::Packing => "packing",
            Self::Mounting => "mounting",
            Self::Connecting => "connecting",
            Self::Running => "running",
            Self::Retrying => "retrying",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
            Self::NoDevice => "no device",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub state: State,
    /// When it last started running, in Unix seconds; unset if it isn't.
    pub since: Option<u64>,
    /// How often it has been started again since it was last started on purpose.
    pub restarts: u32,
    /// Bytes in use, its page cache included; unset if it isn't running.
    pub memory: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadInfo {
    pub name: String,
    pub image: String,
    pub digest: String,
    pub status: Status,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadList {
    /// The running boot, which approvals to act on a workload name.
    pub boot_id: String,
    pub workloads: Vec<WorkloadInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Start,
    /// Until the next start, apply that changes it, or boot.
    Stop,
    Restart,
}

impl Action {
    pub fn verb(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Restart => "restart",
        }
    }
}

/// Whose passwords are set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PasswordList {
    /// The running boot, which approvals to set a password name.
    pub boot_id: String,
    /// When each was set, in Unix seconds, by user name.
    pub set: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogLine {
    /// Ask for what comes after this line with it.
    pub cursor: String,
    /// Unix microseconds.
    pub time: u64,
    pub message: String,
}

pub trait Workloads: Send + Sync {
    fn boot_id(&self) -> Result<String, String>;
    fn status(&self, name: &str) -> Result<Status, String>;
    /// Returns once asked for, not once done.
    fn act(&self, name: &str, action: Action) -> Result<(), String>;
    /// Have a running workload see a change of its users' passwords.
    fn reload_passwords(&self, name: &str) -> Result<(), String>;
    /// The last `lines` lines, or the first that many after `after`.
    fn logs(&self, name: &str, after: Option<&str>, lines: u32) -> Result<Vec<LogLine>, String>;
}

/// The steps before `run`, in order, each a unit called `nook-STEP@NAME`.
const STEPS: [&str; 5] = ["fetch", "pack", "mount", "network", "workload"];

pub struct Systemd(Box<dyn Runner>);

impl Default for Systemd {
    fn default() -> Self {
        Self(Box::new(SystemRunner))
    }
}

fn unit(step: &str, name: &str) -> String {
    format!("nook-{step}@{name}.service")
}

impl Systemd {
    fn run(&self, program: &str, args: Vec<String>) -> Result<String, String> {
        let out = self
            .0
            .run(program, &args, TIMEOUT)
            .map_err(|e| format!("{program}: {e}"))?;
        if out.code != Some(0) {
            return Err(format!("{program}: {}", out.stderr.trim()));
        }
        Ok(out.stdout)
    }
}

/// Read `systemctl show` for the units of [`STEPS`], separated by empty lines.
fn parse_status(show: &str) -> Option<Status> {
    let units: Vec<_> = show.trim().split("\n\n").collect();
    let units: [&str; 5] = units.try_into().ok()?;
    let get = |unit: &str, key: &str| {
        unit.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .unwrap_or_default()
            .to_string()
    };
    let [steps @ .., workload] = units;
    let restarts = get(workload, "NRestarts").parse().unwrap_or(0);
    let memory = get(workload, "MemoryCurrent").parse().ok();
    let status = |state, since| Status {
        state,
        since,
        restarts,
        memory,
    };
    for (unit, state) in units.iter().zip([
        State::Downloading,
        State::Packing,
        State::Mounting,
        State::Connecting,
    ]) {
        if get(unit, "SubState").starts_with("auto-restart") {
            return Some(status(State::Retrying, None));
        }
        if get(unit, "ActiveState") == "activating" {
            return Some(status(state, None));
        }
    }
    let step_failed = steps.iter().any(|u| get(u, "ActiveState") == "failed");
    Some(match &get(workload, "ActiveState")[..] {
        "active" => {
            let since = get(workload, "ActiveEnterTimestamp");
            status(State::Running, since.trim_start_matches('@').parse().ok())
        }
        "activating" if get(workload, "SubState").starts_with("auto-restart") => {
            status(State::Retrying, None)
        }
        "activating" => status(State::Connecting, None),
        "deactivating" => status(State::Stopping, None),
        "failed" => status(State::Failed, None),
        // systemd doesn't call a unit failed for what it was waiting for.
        _ if step_failed => status(State::Failed, None),
        _ => status(State::Stopped, None),
    })
}

/// One line of `journalctl --output=json`.
fn parse_log(line: &str) -> Option<LogLine> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let message = match &v["MESSAGE"] {
        serde_json::Value::String(s) => s.clone(),
        // The journal gives anything that isn't plain text as bytes.
        serde_json::Value::Array(b) => {
            let b: Vec<u8> = b
                .iter()
                .filter_map(|b| u8::try_from(b.as_u64()?).ok())
                .collect();
            String::from_utf8_lossy(&b).into_owned()
        }
        _ => String::new(),
    };
    Some(LogLine {
        cursor: v["__CURSOR"].as_str()?.into(),
        time: v["__REALTIME_TIMESTAMP"].as_str()?.parse().ok()?,
        message: message.chars().take(MAX_MESSAGE).collect(),
    })
}

impl Workloads for Systemd {
    fn boot_id(&self) -> Result<String, String> {
        std::fs::read_to_string(BOOT_ID)
            .map(|s| s.trim().to_string())
            .map_err(|e| format!("{BOOT_ID}: {e}"))
    }

    fn status(&self, name: &str) -> Result<Status, String> {
        let mut args: Vec<String> = [
            "show",
            "--timestamp=unix",
            "--property=ActiveState,SubState,NRestarts,ActiveEnterTimestamp,MemoryCurrent",
        ]
        .map(String::from)
        .into();
        args.extend(STEPS.map(|s| unit(s, name)));
        let show = self.run("systemctl", args)?;
        parse_status(&show).ok_or_else(|| format!("systemctl show: {show:?}"))
    }

    fn act(&self, name: &str, action: Action) -> Result<(), String> {
        let mut args = vec![action.verb().to_string(), "--no-block".into()];
        match action {
            // Stopping the download stops whatever waits for it too.
            Action::Stop => args.extend(STEPS.map(|s| unit(s, name))),
            Action::Start | Action::Restart => args.push(unit("workload", name)),
        }
        self.run("systemctl", args).map(drop)
    }

    fn reload_passwords(&self, name: &str) -> Result<(), String> {
        // Does nothing unless the unit is active.
        let args = vec!["try-reload-or-restart".into(), unit("mount", name)];
        self.run("systemctl", args).map(drop)
    }

    fn logs(&self, name: &str, after: Option<&str>, lines: u32) -> Result<Vec<LogLine>, String> {
        let lines = lines.min(MAX_LINES);
        let mut args: Vec<String> = ["--output=json", "--quiet", "--no-pager"]
            .map(String::from)
            .into();
        args.push("--output-fields=MESSAGE".into());
        args.extend(STEPS.map(|s| format!("--unit={}", unit(s, name))));
        let next = format!("{name}{NEXT}");
        args.extend(["fetch", "pack"].map(|s| format!("--unit={}", unit(s, &next))));
        match after {
            Some(c) => args.extend([format!("--after-cursor={c}"), format!("--lines=+{lines}")]),
            None => args.push(format!("--lines={lines}")),
        }
        let out = self.run("journalctl", args)?;
        Ok(out.lines().filter_map(parse_log).collect())
    }
}

/// Workloads that do at once what they are told.
#[derive(Default)]
pub struct FakeWorkloads(Mutex<BTreeMap<String, (State, u32)>>);

impl Workloads for FakeWorkloads {
    fn boot_id(&self) -> Result<String, String> {
        Ok("fake-boot".into())
    }

    fn status(&self, name: &str) -> Result<Status, String> {
        let all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let (state, _) = all.get(name).copied().unwrap_or((State::Running, 0));
        Ok(Status {
            state,
            since: (state == State::Running).then_some(1_700_000_000),
            restarts: 0,
            memory: None,
        })
    }

    fn act(&self, name: &str, action: Action) -> Result<(), String> {
        let mut all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let entry = all.entry(name.into()).or_insert((State::Running, 0));
        entry.1 += 1;
        entry.0 = match action {
            Action::Stop => State::Stopped,
            Action::Start | Action::Restart => State::Running,
        };
        Ok(())
    }

    fn reload_passwords(&self, _: &str) -> Result<(), String> {
        Ok(())
    }

    /// One line for the start, then one for each action.
    fn logs(&self, name: &str, after: Option<&str>, lines: u32) -> Result<Vec<LogLine>, String> {
        let all = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let acts = all.get(name).map_or(0, |(_, n)| *n);
        let first = match after {
            Some(c) => c.parse::<u32>().map_err(|e| e.to_string())? + 1,
            None => (acts + 1).saturating_sub(lines),
        };
        Ok((first..=acts)
            .take(lines as usize)
            .map(|n| LogLine {
                cursor: n.to_string(),
                time: 1_700_000_000_000_000 + u64::from(n),
                message: format!("{name} line {n}"),
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_unfinished_step_is_the_state() {
        let unit = |active: &str, sub: &str, restarts: u32| {
            format!(
                "NRestarts={restarts}\nActiveEnterTimestamp=@1765800000\nActiveState={active}\nSubState={sub}\n"
            )
        };
        let idle = || unit("inactive", "dead", 0);
        let mounted = || unit("active", "exited", 0);
        for (units, state, since) in [
            (
                [
                    unit("activating", "start", 0),
                    idle(),
                    idle(),
                    idle(),
                    idle(),
                ],
                State::Downloading,
                None,
            ),
            (
                [
                    unit("activating", "auto-restart", 4),
                    idle(),
                    idle(),
                    idle(),
                    idle(),
                ],
                State::Retrying,
                None,
            ),
            (
                [
                    idle(),
                    unit("activating", "start", 0),
                    idle(),
                    idle(),
                    idle(),
                ],
                State::Packing,
                None,
            ),
            (
                [
                    idle(),
                    idle(),
                    mounted(),
                    mounted(),
                    unit("active", "running", 2) + "MemoryCurrent=4096\n",
                ],
                State::Running,
                Some(1765800000),
            ),
            (
                [
                    idle(),
                    idle(),
                    mounted(),
                    mounted(),
                    unit("activating", "auto-restart", 2),
                ],
                State::Retrying,
                None,
            ),
            (
                [
                    idle(),
                    idle(),
                    mounted(),
                    mounted(),
                    unit("activating", "start", 0),
                ],
                State::Connecting,
                None,
            ),
            (
                [idle(), unit("failed", "failed", 0), idle(), idle(), idle()],
                State::Failed,
                None,
            ),
            (
                [idle(), idle(), idle(), idle(), idle()],
                State::Stopped,
                None,
            ),
        ] {
            let got = parse_status(&units.join("\n")).unwrap();
            assert_eq!((got.state, got.since), (state, since), "{units:?}");
            assert_eq!(got.memory, since.map(|_| 4096), "{units:?}");
        }
        assert_eq!(parse_status(""), None);
    }

    #[test]
    fn log_lines_can_be_bytes() {
        let line = |message: &str| {
            parse_log(&format!(
                r#"{{"__CURSOR":"s=1","__REALTIME_TIMESTAMP":"1765800000000001","MESSAGE":{message}}}"#
            ))
            .unwrap()
        };
        assert_eq!(line(r#""hi""#).message, "hi");
        assert_eq!(line("[104,105,255]").message, "hi\u{fffd}");
        assert_eq!(line("null").message, "");
        assert_eq!(line(r#""hi""#).time, 1765800000000001);
        assert!(parse_log("-- No entries --").is_none());
    }
}
