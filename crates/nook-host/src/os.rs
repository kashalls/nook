//! The OS image itself: which versions are installed or offered, installing
//! one, and rebooting. On a Nook host this is systemd-sysupdate and systemctl.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use nook_zfs::{Runner, SystemRunner};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Updates {
    /// The version running now, from os-release.
    pub running: String,
    /// This boot's ID: approvals of upgrades and reboots name it.
    pub boot_id: String,
    /// The newest version offered that isn't installed, if any.
    pub available: Option<String>,
    /// Versions installed in a slot, the running one included.
    pub installed: Vec<String>,
    /// The last upgrade started during this boot.
    pub upgrade: Option<Upgrade>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Upgrade {
    pub version: String,
    pub state: UpgradeState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpgradeState {
    Running,
    Done,
    Failed,
}

/// What systemd starts in maintenance mode: the API, and nothing that needs a
/// pool. The kernel command line of the image's second boot entry asks for it.
const MAINTENANCE_TARGET: &str = "systemd.unit=nook-maintenance.target";

pub const IN_MAINTENANCE: &str = "the host is in maintenance mode: no pool is imported, and shares and workloads are off. `nookctl reboot` ends it";

/// Whether a host with this kernel command line is in maintenance mode.
pub fn is_maintenance(cmdline: &str) -> bool {
    cmdline.split_whitespace().any(|w| w == MAINTENANCE_TARGET)
}

/// Whether this host is in maintenance mode.
pub fn in_maintenance() -> bool {
    std::fs::read_to_string("/proc/cmdline").is_ok_and(|c| is_maintenance(&c))
}

pub trait Os: Send + Sync {
    /// What is installed, and with `check`, what the update server offers.
    fn updates(&self, check: bool) -> Result<Updates, String>;
    /// Start installing `version` into the inactive slot; returns once started.
    fn start_upgrade(&self, version: &str) -> Result<(), String>;
    fn reboot(&self) -> Result<(), String>;
    /// Reboot into maintenance mode of the running version, once.
    fn reboot_to_maintenance(&self) -> Result<(), String>;
    /// Mark an installed version's UKI bad, as a failed trial boot would, so
    /// systemd-boot passes over it.
    fn mark_bad(&self, version: &str) -> Result<(), String>;
}

/// Order versions part by part, numerically where both parts are numbers, as
/// systemd-boot and sysupdate do for these simple versions.
pub fn compare_versions(a: &str, b: &str) -> std::cmp::Ordering {
    let parts = |v: &str| -> Vec<String> {
        v.split(|c: char| !c.is_ascii_alphanumeric())
            .map(str::to_string)
            .collect()
    };
    let (a, b) = (parts(a), parts(b));
    for (x, y) in a.iter().zip(&b) {
        let o = match (x.parse::<u64>(), y.parse::<u64>()) {
            (Ok(x), Ok(y)) => x.cmp(&y),
            _ => x.cmp(y),
        };
        if o.is_ne() {
            return o;
        }
    }
    a.len().cmp(&b.len())
}

/// The new name for a UKI of `version` marking it bad, if `file` is one:
/// `nook_V.efi`, `nook_V+LEFT.efi` or `nook_V+LEFT-DONE.efi` become `nook_V+0-DONE.efi`.
pub fn bad_uki_name(file: &str, version: &str) -> Option<String> {
    let prefix = format!("nook_{version}");
    let rest = file.strip_prefix(&prefix)?.strip_suffix(".efi")?;
    let done = match rest {
        "" => "0",
        r => {
            let counters = r.strip_prefix('+')?;
            match counters.split_once('-') {
                Some((left, done))
                    if left.parse::<u32>().is_ok() && done.parse::<u32>().is_ok() =>
                {
                    done
                }
                None if counters.parse::<u32>().is_ok() => "0",
                _ => return None,
            }
        }
    };
    Some(format!("{prefix}+0-{done}.efi"))
}

/// Versions become systemd unit instance names, so keep them to characters
/// those allow unescaped.
pub fn valid_version(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 64
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// `IMAGE_VERSION` from an os-release file.
pub fn image_version(os_release: &str) -> Option<String> {
    os_release.lines().find_map(|l| {
        let v = l.strip_prefix("IMAGE_VERSION=")?;
        Some(v.trim_matches(|c| c == '"' || c == '\'').to_string())
    })
}

const SYSUPDATE: &str = "/usr/lib/systemd/systemd-sysupdate";
const QUERY: Duration = Duration::from_secs(120);

pub struct Systemd {
    runner: Box<dyn Runner>,
    /// Where each sysupdate run leaves its output for us to read.
    run_dir: PathBuf,
    runs: AtomicU64,
    os_release: Vec<String>,
    boot_id: String,
    started: Mutex<Option<String>>,
    /// Installed and offered versions as last seen, shown while an upgrade runs.
    last: Mutex<(Vec<String>, Option<String>)>,
}

impl Default for Systemd {
    fn default() -> Self {
        Self::new(
            Box::new(SystemRunner),
            vec!["/etc/os-release".into(), "/usr/lib/os-release".into()],
            "/proc/sys/kernel/random/boot_id",
        )
    }
}

impl Systemd {
    pub fn new(runner: Box<dyn Runner>, os_release: Vec<String>, boot_id_path: &str) -> Self {
        Self {
            runner,
            run_dir: "/run/nook".into(),
            runs: AtomicU64::new(0),
            os_release,
            boot_id: std::fs::read_to_string(boot_id_path)
                .map(|s| s.trim().to_string())
                .unwrap_or_default(),
            started: Mutex::new(None),
            last: Mutex::new((Vec::new(), None)),
        }
    }

    fn run(&self, program: &str, args: &[&str]) -> Result<String, String> {
        let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let out = self
            .runner
            .run(program, &args, QUERY)
            .map_err(|e| format!("{program}: {e}"))?;
        if out.code != Some(0) {
            return Err(format!(
                "{program} {}: {}",
                args.join(" "),
                out.stderr.trim()
            ));
        }
        Ok(out.stdout)
    }

    pub fn with_run_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.run_dir = dir.into();
        self
    }

    /// sysupdate downloads, and the helper's sandbox has no network, so it runs
    /// as a transient unit of its own. As a oneshot, starting it returns once it
    /// has finished. systemd-run's --wait and --pipe would need a D-Bus broker,
    /// which the image doesn't have, so its output goes through files.
    fn sysupdate(&self, args: &[&str]) -> Result<serde_json::Value, String> {
        let n = self.runs.fetch_add(1, Ordering::Relaxed);
        let out = self
            .run_dir
            .join(format!("sysupdate-{}-{n}.json", std::process::id()));
        let err = out.with_extension("err");
        let mut a = vec![
            "--quiet".to_string(),
            "--collect".to_string(),
            "--service-type=oneshot".to_string(),
            format!("--property=StandardOutput=truncate:{}", out.display()),
            format!("--property=StandardError=truncate:{}", err.display()),
        ];
        // systemd 262's check-new exits 1 when nothing newer is offered, after
        // printing {"available":null}.
        if args.first() == Some(&"check-new") {
            a.push("--property=SuccessExitStatus=1".to_string());
        }
        a.extend([
            "--".to_string(),
            SYSUPDATE.to_string(),
            "--json=short".to_string(),
        ]);
        a.extend(args.iter().map(|s| s.to_string()));
        let a: Vec<&str> = a.iter().map(String::as_str).collect();
        let ran = self.run("systemd-run", &a);
        let stdout = std::fs::read_to_string(&out);
        let stderr = std::fs::read_to_string(&err).unwrap_or_default();
        let _ = std::fs::remove_file(&out);
        let _ = std::fs::remove_file(&err);
        if let Err(e) = ran {
            return Err(match stderr.trim() {
                "" => e,
                why => format!("systemd-sysupdate {}: {why}", args.join(" ")),
            });
        }
        let stdout = stdout.map_err(|e| format!("read {}: {e}", out.display()))?;
        serde_json::from_str(&stdout).map_err(|e| match stderr.trim() {
            "" => format!("systemd-sysupdate printed something unexpected: {e}"),
            why => format!("systemd-sysupdate {}: {why}", args.join(" ")),
        })
    }

    fn running(&self) -> Result<String, String> {
        self.os_release
            .iter()
            .find_map(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| image_version(&s))
            .ok_or_else(|| "this host doesn't run a Nook OS image".into())
    }

    fn unit(version: &str) -> String {
        format!("nook-update@{version}.service")
    }
}

impl Os for Systemd {
    fn updates(&self, check: bool) -> Result<Updates, String> {
        let running = self.running()?;
        let started = self
            .started
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let show = match &started {
            Some(version) => Some(self.run(
                "systemctl",
                &[
                    "show",
                    "--property=ActiveState",
                    "--property=Result",
                    &Self::unit(version),
                ],
            )?),
            None => None,
        };
        let upgrading = show
            .as_deref()
            .is_some_and(|s| upgrade_state(s, false) == UpgradeState::Running);
        // Leave the slots to the upgrade while it writes them.
        let (installed, available) = if upgrading {
            self.last.lock().unwrap_or_else(|e| e.into_inner()).clone()
        } else {
            let installed: Vec<String> = self.sysupdate(&["--offline", "list"])?["all"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect();
            let available = if check {
                (self.sysupdate(&["check-new"])?["available"].as_str()).map(str::to_string)
            } else {
                None
            };
            *self.last.lock().unwrap_or_else(|e| e.into_inner()) =
                (installed.clone(), available.clone());
            (installed, available)
        };
        let upgrade = started.zip(show).map(|(version, show)| Upgrade {
            state: upgrade_state(&show, installed.contains(&version)),
            version,
        });
        Ok(Updates {
            running,
            boot_id: self.boot_id.clone(),
            available,
            installed,
            upgrade,
        })
    }

    fn start_upgrade(&self, version: &str) -> Result<(), String> {
        let unit = Self::unit(version);
        // A failed earlier attempt leaves the unit failed; clear it to try again.
        let _ = self.run("systemctl", &["reset-failed", &unit]);
        self.run("systemctl", &["start", "--no-block", &unit])?;
        *self.started.lock().unwrap_or_else(|e| e.into_inner()) = Some(version.to_string());
        Ok(())
    }

    fn reboot(&self) -> Result<(), String> {
        self.run("systemctl", &["reboot", "--no-block"]).map(|_| ())
    }

    /// `systemctl reboot --boot-loader-entry=` would ask logind over D-Bus. The
    /// helper lacks the capability to replace an EFI variable, so this runs as a
    /// unit of its own too.
    fn reboot_to_maintenance(&self) -> Result<(), String> {
        let entry = format!("nook_{}.efi@maintenance", self.running()?);
        self.run(
            "systemd-run",
            &[
                "--quiet",
                "--collect",
                "--service-type=oneshot",
                "--",
                "bootctl",
                "set-oneshot",
                &entry,
            ],
        )?;
        self.reboot()
    }

    fn mark_bad(&self, version: &str) -> Result<(), String> {
        let esp = self.run("bootctl", &["--print-esp-path"])?;
        let dir = std::path::Path::new(esp.trim()).join("EFI/Linux");
        let entries = std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let mut marked = false;
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some(bad) = bad_uki_name(&name, version) {
                if bad != name {
                    std::fs::rename(e.path(), dir.join(&bad))
                        .map_err(|err| format!("rename {name} to {bad}: {err}"))?;
                }
                marked = true;
            }
        }
        if marked {
            Ok(())
        } else {
            Err(format!("no UKI for {version} in {}", dir.display()))
        }
    }
}

/// The state of an upgrade unit from `systemctl show` output.
fn upgrade_state(show: &str, installed: bool) -> UpgradeState {
    let prop = |name: &str| {
        show.lines()
            .find_map(|l| l.strip_prefix(name)?.strip_prefix('='))
            .unwrap_or_default()
    };
    match (prop("ActiveState"), prop("Result")) {
        ("activating" | "active" | "reloading" | "deactivating", _) => UpgradeState::Running,
        (_, r) if r != "success" => UpgradeState::Failed,
        _ if installed => UpgradeState::Done,
        _ => UpgradeState::Failed,
    }
}

/// An image that offers `available` and installs it on request.
pub struct FakeOs {
    state: Mutex<(Updates, u32)>,
    bad: Mutex<Vec<String>>,
}

impl FakeOs {
    pub fn new(running: &str, available: Option<&str>) -> Self {
        Self {
            state: Mutex::new((
                Updates {
                    running: running.into(),
                    boot_id: "fake-boot-0".into(),
                    available: available.map(str::to_string),
                    installed: vec![running.into()],
                    upgrade: None,
                },
                0,
            )),
            bad: Mutex::new(Vec::new()),
        }
    }
}

impl Os for FakeOs {
    fn updates(&self, check: bool) -> Result<Updates, String> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut u = state.0.clone();
        u.available.take_if(|_| !check);
        Ok(u)
    }

    fn start_upgrade(&self, version: &str) -> Result<(), String> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let u = &mut s.0;
        if u.available.as_deref() != Some(version) {
            return Err(format!("version {version} isn't offered"));
        }
        u.available = None;
        u.installed.push(version.into());
        u.upgrade = Some(Upgrade {
            version: version.into(),
            state: UpgradeState::Done,
        });
        Ok(())
    }

    /// Boots the newest installed version not marked bad, with a new boot ID.
    fn reboot(&self) -> Result<(), String> {
        let bad = self.bad.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.1 += 1;
        let boots = s.1;
        let u = &mut s.0;
        if let Some(newest) = u.installed.iter().rev().find(|v| !bad.contains(v)) {
            u.running = newest.clone();
        }
        u.boot_id = format!("fake-boot-{boots}");
        u.upgrade = None;
        Ok(())
    }

    fn reboot_to_maintenance(&self) -> Result<(), String> {
        self.reboot()
    }

    fn mark_bad(&self, version: &str) -> Result<(), String> {
        self.bad
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(version.to_string());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_order_numerically() {
        use std::cmp::Ordering::*;
        assert_eq!(compare_versions("0.10.0", "0.9.0"), Greater);
        assert_eq!(compare_versions("0.2.0", "0.2.0"), Equal);
        assert_eq!(compare_versions("0.2", "0.2.1"), Less);
    }

    #[test]
    fn maintenance_mode_is_on_the_command_line() {
        assert!(is_maintenance(
            "rw systemd.unit=nook-maintenance.target usrhash=1\n"
        ));
        assert!(!is_maintenance("rw usrhash=1 systemd.unit=rescue.target"));
    }

    #[test]
    fn bad_uki_names() {
        assert_eq!(
            bad_uki_name("nook_0.3.0+3-0.efi", "0.3.0").as_deref(),
            Some("nook_0.3.0+0-0.efi")
        );
        assert_eq!(
            bad_uki_name("nook_0.3.0+2-1.efi", "0.3.0").as_deref(),
            Some("nook_0.3.0+0-1.efi")
        );
        assert_eq!(
            bad_uki_name("nook_0.3.0+3.efi", "0.3.0").as_deref(),
            Some("nook_0.3.0+0-0.efi")
        );
        assert_eq!(
            bad_uki_name("nook_0.3.0.efi", "0.3.0").as_deref(),
            Some("nook_0.3.0+0-0.efi")
        );
        assert_eq!(bad_uki_name("nook_0.3.0.1.efi", "0.3.0"), None);
        assert_eq!(bad_uki_name("nook_0.3.0+x.efi", "0.3.0"), None);
        assert_eq!(bad_uki_name("nook_0.2.0.efi", "0.3.0"), None);
    }
    use nook_zfs::Output;
    use std::io;
    use std::sync::Arc;

    #[derive(Default)]
    struct Script {
        calls: Mutex<Vec<String>>,
        replies: Mutex<Vec<(&'static str, String)>>,
        failures: Mutex<Vec<&'static str>>,
    }

    struct Shared(Arc<Script>);

    impl Runner for Shared {
        fn run_with(
            &self,
            program: &str,
            args: &[String],
            _: &[u8],
            _: Duration,
        ) -> io::Result<Output> {
            let line = format!("{program} {}", args.join(" "));
            self.0.calls.lock().unwrap().push(line.clone());
            let mut stdout = self
                .0
                .replies
                .lock()
                .unwrap()
                .iter()
                .find(|(needle, _)| line.contains(needle))
                .map(|(_, out)| out.clone())
                .unwrap_or_default();
            if let Some(path) = args
                .iter()
                .find_map(|a| a.strip_prefix("--property=StandardOutput=truncate:"))
            {
                std::fs::write(path, std::mem::take(&mut stdout))?;
            }
            let failed = self
                .0
                .failures
                .lock()
                .unwrap()
                .iter()
                .any(|n| line.contains(n));
            let succeeded = line.contains("--property=SuccessExitStatus=1");
            Ok(Output {
                code: Some(if failed && !succeeded { 1 } else { 0 }),
                stdout,
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn image_version_comes_from_os_release() {
        let os = "ID=nook\nIMAGE_ID=\"nook\"\nIMAGE_VERSION=\"0.2.0\"\n";
        assert_eq!(image_version(os).as_deref(), Some("0.2.0"));
        assert_eq!(image_version("IMAGE_VERSION=1\n").as_deref(), Some("1"));
        assert_eq!(image_version("ID=nook\n"), None);
    }

    #[test]
    fn versions_must_be_plain() {
        assert!(valid_version("0.2.0"));
        assert!(valid_version("1.0-rc1.git_3"));
        for bad in [
            "",
            "0.2.0 --reboot",
            "../x",
            "a/b",
            "v@1",
            "1+2",
            "1~rc",
            &"9".repeat(65),
        ] {
            assert!(!valid_version(bad), "{bad:?}");
        }
    }

    #[test]
    fn updates_come_from_sysupdate_and_systemctl() {
        let dir = tempfile::tempdir().unwrap();
        let os_release = dir.path().join("os-release");
        std::fs::write(&os_release, "ID=nook\nIMAGE_VERSION=\"0.1.0\"\n").unwrap();
        let boot_id = dir.path().join("boot_id");
        std::fs::write(&boot_id, "abc\n").unwrap();
        let script = Arc::new(Script::default());
        script.replies.lock().unwrap().extend([
            (
                "--offline list",
                r#"{"current":"0.1.0","all":["0.2.0","0.1.0"]}"#.to_string(),
            ),
            ("check-new", r#"{"available":"0.3.0"}"#.to_string()),
            (
                "systemctl show",
                "ActiveState=inactive\nResult=success\n".to_string(),
            ),
        ]);
        let os = Systemd::new(
            Box::new(Shared(script.clone())),
            vec![os_release.to_str().unwrap().into()],
            boot_id.to_str().unwrap(),
        )
        .with_run_dir(dir.path());
        let u = os.updates(true).unwrap();
        assert_eq!(u.running, "0.1.0");
        assert_eq!(u.boot_id, "abc");
        assert_eq!(u.available.as_deref(), Some("0.3.0"));
        assert_eq!(u.installed, ["0.2.0", "0.1.0"]);
        assert_eq!(u.upgrade, None);

        os.start_upgrade("0.2.0").unwrap();
        let u = os.updates(true).unwrap();
        assert_eq!(
            u.upgrade,
            Some(Upgrade {
                version: "0.2.0".into(),
                state: UpgradeState::Done
            })
        );
        let calls = script.calls.lock().unwrap().join("\n");
        assert!(
            calls.contains("systemctl start --no-block nook-update@0.2.0.service"),
            "{calls}"
        );
        assert!(
            calls.contains("systemd-run --quiet --collect --service-type=oneshot"),
            "{calls}"
        );
        assert!(
            calls.contains("-- /usr/lib/systemd/systemd-sysupdate --json=short check-new"),
            "{calls}"
        );
        os.reboot_to_maintenance().unwrap();
        let calls = script.calls.lock().unwrap().clone();
        assert!(
            calls[calls.len() - 2].ends_with(" -- bootctl set-oneshot nook_0.1.0.efi@maintenance"),
            "{calls:?}"
        );
        assert_eq!(calls[calls.len() - 1], "systemctl reboot --no-block");
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            2,
            "sysupdate's output files are removed"
        );
    }

    #[test]
    fn nothing_newer_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let os_release = dir.path().join("os-release");
        std::fs::write(&os_release, "IMAGE_VERSION=\"0.2.0\"\n").unwrap();
        let script = Arc::new(Script::default());
        script.replies.lock().unwrap().extend([
            (
                "--offline list",
                r#"{"current":"0.2.0","all":["0.2.0"]}"#.to_string(),
            ),
            ("check-new", r#"{"available":null}"#.to_string()),
        ]);
        script.failures.lock().unwrap().push("check-new");
        let os = Systemd::new(
            Box::new(Shared(script.clone())),
            vec![os_release.to_str().unwrap().into()],
            dir.path().join("boot_id").to_str().unwrap(),
        )
        .with_run_dir(dir.path());
        assert_eq!(os.updates(true).unwrap().available, None);
        for call in script.calls.lock().unwrap().iter() {
            assert_eq!(
                call.contains("SuccessExitStatus=1"),
                call.ends_with(" check-new"),
                "{call}"
            );
        }

        script
            .replies
            .lock()
            .unwrap()
            .retain(|(n, _)| *n != "check-new");
        let os = Systemd::new(
            Box::new(Shared(script)),
            vec![os_release.to_str().unwrap().into()],
            dir.path().join("boot_id").to_str().unwrap(),
        )
        .with_run_dir(dir.path());
        assert!(os.updates(true).is_err());
        let offline = os.updates(false).unwrap();
        assert_eq!(offline.installed, ["0.2.0"]);
        assert_eq!(offline.available, None);
    }

    #[test]
    fn upgrade_state_follows_the_unit() {
        let show = |a: &str, r: &str| format!("ActiveState={a}\nResult={r}\n");
        assert_eq!(
            upgrade_state(&show("activating", "success"), false),
            UpgradeState::Running
        );
        assert_eq!(
            upgrade_state(&show("failed", "exit-code"), false),
            UpgradeState::Failed
        );
        assert_eq!(
            upgrade_state(&show("inactive", "success"), true),
            UpgradeState::Done
        );
        assert_eq!(
            upgrade_state(&show("inactive", "success"), false),
            UpgradeState::Failed
        );
    }
}
