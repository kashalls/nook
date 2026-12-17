//! Opening a toolbox, and what it is doing.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use nook_config::{TOOLBOX, TOOLBOX_SESSION, ToolboxSession, WantedImage};
use nook_zfs::{Runner, SystemRunner};
use serde::{Deserialize, Serialize};

const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Closed,
    Downloading,
    Packing,
    Starting,
    /// Waiting for the admin who opened it, or in use.
    Open,
    /// Why, as far as the log says.
    Failed(String),
}

pub trait Toolbox: Send + Sync {
    fn state(&self) -> Result<State, String>;
    /// Returns once asked for, not once open.
    fn open(&self, image: &WantedImage, session: &ToolboxSession) -> Result<(), String>;
}

pub struct Systemd {
    runner: Box<dyn Runner>,
    root: PathBuf,
}

impl Default for Systemd {
    fn default() -> Self {
        Self {
            runner: Box::new(SystemRunner),
            root: "/".into(),
        }
    }
}

/// What opens a toolbox, in order.
fn units() -> [String; 3] {
    [
        format!("nook-fetch@{TOOLBOX}.service"),
        format!("nook-pack@{TOOLBOX}.service"),
        "nook-toolbox.service".into(),
    ]
}

/// Read `systemctl show` for [`units`], separated by empty lines. Why it failed
/// isn't in there.
fn parse_state(show: &str) -> Option<State> {
    let found: Vec<_> = show.trim().split("\n\n").collect();
    let [fetch, pack, toolbox]: [&str; 3] = found.try_into().ok()?;
    let get = |unit: &str, key: &str| {
        unit.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .unwrap_or_default()
            .to_string()
    };
    let is = |unit: &str, state: &str| get(unit, "ActiveState") == state;
    Some(if is(toolbox, "active") {
        State::Open
    } else if is(fetch, "activating") {
        State::Downloading
    } else if is(pack, "activating") {
        State::Packing
    } else if is(toolbox, "activating") || !matches!(&get(toolbox, "Job")[..], "" | "0") {
        State::Starting
    } else if [fetch, pack, toolbox].iter().any(|u| is(u, "failed")) {
        State::Failed(String::new())
    } else {
        State::Closed
    })
}

/// The last error in what the units logged, in one line.
fn last_error(log: &str) -> String {
    let lines: Vec<_> = log.lines().map(str::trim).collect();
    let from = lines.iter().rposition(|l| l.starts_with("Error: "));
    let words: Vec<_> = lines[from.unwrap_or(lines.len())..]
        .iter()
        .filter(|l| !l.is_empty())
        .map(|l| l.trim_start_matches("Error: "))
        .collect();
    words.join(" ")
}

impl Systemd {
    fn run(&self, program: &str, args: &[&str]) -> Result<String, String> {
        let args: Vec<_> = args.iter().map(ToString::to_string).collect();
        let out = self
            .runner
            .run(program, &args, TIMEOUT)
            .map_err(|e| format!("{program}: {e}"))?;
        if out.code != Some(0) {
            return Err(format!("{program}: {}", out.stderr.trim()));
        }
        Ok(out.stdout)
    }

    fn write(&self, path: &Path, mode: u32, json: &str) -> io::Result<()> {
        let path = self.root.join(path.strip_prefix("/").unwrap_or(path));
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let new = path.with_extension("new");
        if new.exists() {
            fs::remove_file(&new)?;
        }
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut file = options.open(&new)?;
        file.write_all(json.as_bytes())?;
        #[cfg(unix)]
        file.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(mode))?;
        #[cfg(not(unix))]
        let _ = mode;
        fs::rename(new, path)
    }
}

impl Toolbox for Systemd {
    fn state(&self) -> Result<State, String> {
        let units = units();
        let mut args = vec!["show", "--property=ActiveState,Job"];
        args.extend(units.iter().map(String::as_str));
        let show = self.run("systemctl", &args)?;
        let state = parse_state(&show).ok_or_else(|| format!("systemctl show: {show:?}"))?;
        if state != State::Failed(String::new()) {
            return Ok(state);
        }
        let of: Vec<_> = units.iter().map(|u| format!("--unit={u}")).collect();
        let mut args = vec![
            "--output=cat",
            "--quiet",
            "--no-pager",
            "--boot",
            "--lines=20",
            "_COMM=nook-workload",
        ];
        args.extend(of.iter().map(String::as_str));
        Ok(State::Failed(last_error(&self.run("journalctl", &args)?)))
    }

    fn open(&self, image: &WantedImage, session: &ToolboxSession) -> Result<(), String> {
        let units = units();
        let mut stop = vec!["stop"];
        stop.extend(units.iter().map(String::as_str));
        self.run("systemctl", &stop)?;
        let json = |r: serde_json::Result<String>| r.map_err(|e| e.to_string());
        let wanted = PathBuf::from(format!("/etc/nook/workloads/{TOOLBOX}.image.json"));
        self.write(&wanted, 0o644, &json(serde_json::to_string(image))?)
            .map_err(|e| format!("{}: {e}", wanted.display()))?;
        self.write(
            Path::new(TOOLBOX_SESSION),
            0o600,
            &json(serde_json::to_string(session))?,
        )
        .map_err(|e| format!("{TOOLBOX_SESSION}: {e}"))?;
        self.run("systemctl", &["start", "--no-block", &units[2]])
            .map(drop)
    }
}

/// A toolbox that is open at once.
#[derive(Default)]
pub struct FakeToolbox(Mutex<Option<(WantedImage, ToolboxSession)>>);

impl FakeToolbox {
    /// What was opened last.
    pub fn opened(&self) -> Option<(WantedImage, ToolboxSession)> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Toolbox for FakeToolbox {
    fn state(&self) -> Result<State, String> {
        Ok(match self.opened() {
            Some(_) => State::Open,
            None => State::Closed,
        })
    }

    fn open(&self, image: &WantedImage, session: &ToolboxSession) -> Result<(), String> {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some((image.clone(), session.clone()));
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::Arc;

    use nook_zfs::Output;

    use super::*;

    #[test]
    fn the_first_unfinished_step_is_the_state() {
        let unit = |active: &str, job: u32| format!("Job={job}\nActiveState={active}\n");
        for (units, want) in [
            (["inactive", "inactive", "inactive"], State::Closed),
            (["activating", "inactive", "inactive"], State::Downloading),
            (["inactive", "activating", "inactive"], State::Packing),
            (["inactive", "inactive", "active"], State::Open),
            (
                ["failed", "inactive", "inactive"],
                State::Failed(String::new()),
            ),
        ] {
            let show = units.map(|u| unit(u, 0)).join("\n");
            assert_eq!(parse_state(&show), Some(want), "{show}");
        }
        // It waits for the others, and one of them failed the last time.
        let show = [unit("failed", 0), unit("inactive", 0), unit("inactive", 7)].join("\n");
        assert_eq!(parse_state(&show), Some(State::Starting));
        assert_eq!(parse_state(&unit("active", 0)), None);
    }

    #[test]
    fn the_reason_is_the_last_error() {
        let log = "Error: an old one\ndownloading x\nError: get x\n\nCaused by:\n    no route\n";
        assert_eq!(last_error(log), "get x Caused by: no route");
        assert_eq!(last_error("downloading x\n"), "");
    }

    struct Ran(Arc<Mutex<Vec<String>>>);

    impl Runner for Ran {
        fn run_with(
            &self,
            program: &str,
            args: &[String],
            _: &[u8],
            _: Duration,
        ) -> io::Result<Output> {
            let mut ran = self.0.lock().unwrap();
            ran.push(format!("{program} {}", args.join(" ")));
            Ok(Output {
                code: Some(0),
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn opening_one_replaces_the_last() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let ran = Arc::new(Mutex::new(Vec::new()));
        let toolbox = Systemd {
            runner: Box::new(Ran(ran.clone())),
            root: dir.path().into(),
        };
        let image =
            nook_config::toolbox_image(&format!("quay.io/a/b@sha256:{}", "b".repeat(64))).unwrap();
        for seconds in [60, 90] {
            let session = ToolboxSession {
                client: "00".into(),
                seconds,
            };
            toolbox.open(&image, &session).unwrap();
            let file = dir.path().join("run/nook/toolbox.json");
            let found = fs::read_to_string(&file).unwrap();
            assert_eq!(
                serde_json::from_str::<ToolboxSession>(&found).unwrap(),
                session
            );
            let mode = fs::metadata(&file).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let wanted = dir
            .path()
            .join("etc/nook/workloads/nook.toolbox.image.json");
        let mode = fs::metadata(&wanted).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
        let ran = ran.lock().unwrap();
        assert_eq!(
            ran[..2],
            [
                "systemctl stop nook-fetch@nook.toolbox.service nook-pack@nook.toolbox.service nook-toolbox.service",
                "systemctl start --no-block nook-toolbox.service"
            ]
        );
    }
}
