use std::path::PathBuf;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{Config, Error, Result, User};

/// Docker's default filter, unchanged: `seccomp/default.json` of
/// <https://github.com/moby/profiles>, tag `seccomp/v0.3.0`, Apache-2.0.
const SECCOMP: &str = include_str!("seccomp.json");

/// What a workload can be granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capability {
    NetBindService,
    /// Become any user of the container's.
    SetUid,
    SetGid,
    /// Open any file that a user of the container's owns.
    DacOverride,
}

impl Capability {
    fn name(self) -> &'static str {
        match self {
            Self::NetBindService => "CAP_NET_BIND_SERVICE",
            Self::SetUid => "CAP_SETUID",
            Self::SetGid => "CAP_SETGID",
            Self::DacOverride => "CAP_DAC_OVERRIDE",
        }
    }
}

/// Something of the host's to show in the container.
#[derive(Debug, Clone)]
pub struct Mount {
    pub source: PathBuf,
    pub target: String,
    pub read_only: bool,
}

/// A container to run from an image that is mounted at `rootfs` beside the
/// config, with IDs already mapped: `crun` is started in the container's user
/// namespace.
#[derive(Debug)]
pub struct Container<'a> {
    pub name: &'a str,
    pub image: &'a Config,
    pub user: &'a User,
    pub mounts: &'a [Mount],
    /// Device nodes, each shown at its target.
    pub devices: &'a [(PathBuf, String)],
    pub capabilities: &'a [Capability],
    /// As images name it: `amd64` or `arm64`.
    pub architecture: &'a str,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Condition {
    caps: Vec<String>,
    arches: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Rule {
    names: Value,
    action: Value,
    errno_ret: Option<Value>,
    #[serde(default)]
    args: Vec<Value>,
    #[serde(default)]
    includes: Condition,
    #[serde(default)]
    excludes: Condition,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Profile {
    default_action: Value,
    default_errno_ret: Value,
    syscalls: Vec<Rule>,
}

/// The filter for a container with `caps`. Only its own architecture's calls
/// work, not 32-bit ones.
fn seccomp(architecture: &str, caps: &[&str]) -> Result<Value> {
    let native = match architecture {
        "amd64" => "SCMP_ARCH_X86_64",
        "arm64" => "SCMP_ARCH_AARCH64",
        _ => {
            return Err(Error::Invalid(format!(
                "no system call filter for {architecture}"
            )));
        }
    };
    let profile: Profile = serde_json::from_str(SECCOMP).expect("the filter is valid");
    let arch = |list: &[String]| list.iter().any(|a| a == architecture);
    let cap = |list: &[String]| list.iter().any(|c| caps.contains(&&c[..]));
    let syscalls: Vec<_> = profile
        .syscalls
        .into_iter()
        .filter(|r| {
            (r.includes.arches.is_empty() || arch(&r.includes.arches))
                && r.includes.caps.iter().all(|c| caps.contains(&&c[..]))
                && !arch(&r.excludes.arches)
                && !cap(&r.excludes.caps)
        })
        .map(|r| {
            let mut out = json!({ "names": r.names, "action": r.action });
            if let Some(errno) = r.errno_ret {
                out["errnoRet"] = errno;
            }
            if !r.args.is_empty() {
                out["args"] = r.args.into();
            }
            out
        })
        .collect();
    Ok(json!({
        "defaultAction": profile.default_action,
        "defaultErrnoRet": profile.default_errno_ret,
        "architectures": [native],
        "syscalls": syscalls,
    }))
}

impl Container<'_> {
    /// The `config.json` for `crun`.
    pub fn spec(&self) -> Result<Value> {
        let args: Vec<_> = [&self.image.entrypoint, &self.image.cmd]
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        if args.is_empty() {
            return Err(Error::Invalid("the image doesn't say what to run".into()));
        }
        let cwd = match &self.image.working_dir[..] {
            "" => "/",
            dir if dir.starts_with('/') => dir,
            dir => {
                return Err(Error::Invalid(format!(
                    "the image's working directory is {dir:?}, which isn't absolute"
                )));
            }
        };
        let mut env = self.image.env.clone();
        if !env.iter().any(|e| e.starts_with("PATH=")) {
            env.push("PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into());
        }
        let caps: Vec<_> = self.capabilities.iter().map(|c| c.name()).collect();
        let mut mounts = vec![
            json!({ "destination": "/proc", "type": "proc", "source": "proc" }),
            json!({
                "destination": "/dev", "type": "tmpfs", "source": "tmpfs",
                "options": ["nosuid", "noexec", "mode=755", "size=64k"],
            }),
            json!({
                "destination": "/dev/pts", "type": "devpts", "source": "devpts",
                "options": ["nosuid", "noexec", "newinstance", "ptmxmode=0666", "mode=0620"],
            }),
            json!({
                "destination": "/dev/shm", "type": "tmpfs", "source": "tmpfs",
                "options": ["nosuid", "noexec", "nodev", "mode=1777", "size=64m"],
            }),
            json!({
                "destination": "/tmp", "type": "tmpfs", "source": "tmpfs",
                "options": ["nosuid", "nodev", "mode=1777", "size=64m"],
            }),
            json!({
                // Only the owner of the network namespace could mount a new one.
                "destination": "/sys", "type": "bind", "source": "/sys",
                "options": ["rbind", "nosuid", "noexec", "nodev", "rro"],
            }),
        ];
        mounts.extend(self.mounts.iter().map(|m| {
            json!({
                "destination": m.target, "source": m.source,
                "options": ["rbind", "nosuid", "nodev", if m.read_only { "ro" } else { "rw" }],
            })
        }));
        mounts.extend(self.devices.iter().map(|(source, target)| {
            json!({
                "destination": target, "source": source,
                "options": ["bind", "nosuid", "noexec", "rw"],
            })
        }));
        Ok(json!({
            "ociVersion": "1.0.2",
            "process": {
                "user": {
                    "uid": self.user.uid,
                    "gid": self.user.gid,
                    "additionalGids": self.user.groups,
                },
                "args": args,
                "env": env,
                "cwd": cwd,
                "noNewPrivileges": true,
                // All five, so that they also reach programs run by users other than root.
                "capabilities": {
                    "bounding": caps, "effective": caps, "permitted": caps,
                    "inheritable": caps, "ambient": caps,
                },
            },
            "root": { "path": "rootfs", "readonly": true },
            "hostname": self.name,
            "mounts": mounts,
            "linux": {
                "namespaces": [
                    { "type": "pid" }, { "type": "mount" }, { "type": "ipc" },
                    { "type": "uts" },
                ],
                "seccomp": seccomp(self.architecture, &caps)?,
                "maskedPaths": [
                    "/proc/acpi", "/proc/asound", "/proc/interrupts", "/proc/kcore",
                    "/proc/keys", "/proc/latency_stats", "/proc/sched_debug", "/proc/scsi",
                    "/proc/timer_list", "/proc/timer_stats", "/sys/firmware", "/sys/fs/cgroup",
                    "/sys/devices/virtual/powercap",
                ],
                "readonlyPaths": [
                    "/proc/bus", "/proc/fs", "/proc/irq", "/proc/sys", "/proc/sysrq-trigger",
                ],
            },
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: User = User {
        uid: 1000,
        gid: 1001,
        groups: vec![],
    };

    fn spec(image: &Config, capabilities: &[Capability]) -> Result<Value> {
        Container {
            name: "app",
            image,
            user: &APP,
            mounts: &[Mount {
                source: "/run/x".into(),
                target: "/data".into(),
                read_only: true,
            }],
            devices: &[("/run/y/0".into(), "/dev/ttyUSB0".into())],
            capabilities,
            architecture: "amd64",
        }
        .spec()
    }

    fn image() -> Config {
        Config {
            entrypoint: Some(vec!["/init".into()]),
            cmd: Some(vec!["--flag".into()]),
            ..Config::default()
        }
    }

    /// Whether some rule allows `call`, whatever its arguments.
    fn allows(filter: &Value, call: &str) -> bool {
        filter["syscalls"].as_array().unwrap().iter().any(|r| {
            r["action"] == "SCMP_ACT_ALLOW"
                && r["names"].as_array().unwrap().iter().any(|n| n == call)
        })
    }

    #[test]
    fn images_say_what_to_run() {
        let s = spec(&image(), &[]).unwrap();
        assert_eq!(s["process"]["args"], json!(["/init", "--flag"]));
        assert_eq!(s["process"]["cwd"], "/");
        assert!(
            s["process"]["env"][0]
                .as_str()
                .unwrap()
                .starts_with("PATH=")
        );
        assert_eq!(s["process"]["user"]["gid"], 1001);
        let [.., data, device] = &s["mounts"].as_array().unwrap()[..] else {
            panic!("{s}");
        };
        assert_eq!(data["destination"], "/data");
        assert!(data["options"].as_array().unwrap().contains(&json!("ro")));
        assert!(
            data["options"]
                .as_array()
                .unwrap()
                .contains(&json!("nodev"))
        );
        assert_eq!(device["destination"], "/dev/ttyUSB0");
        assert_eq!(device["options"], json!(["bind", "nosuid", "noexec", "rw"]));

        let own_path = Config {
            env: vec!["PATH=/x".into()],
            ..image()
        };
        assert_eq!(
            spec(&own_path, &[]).unwrap()["process"]["env"],
            json!(["PATH=/x"])
        );
        assert!(spec(&Config::default(), &[]).is_err());
        let relative = Config {
            working_dir: "app".into(),
            ..image()
        };
        assert!(spec(&relative, &[]).is_err());
    }

    #[test]
    fn nothing_is_granted_unless_asked_for() {
        let plain = spec(&image(), &[]).unwrap();
        let caps = plain["process"]["capabilities"].as_object().unwrap();
        assert_eq!(caps.len(), 5);
        assert!(caps.values().all(|c| c == &json!([])));
        assert_eq!(plain["process"]["noNewPrivileges"], true);
        let granted = spec(&image(), &[Capability::NetBindService]).unwrap();
        assert_eq!(
            granted["process"]["capabilities"]["ambient"],
            json!(["CAP_NET_BIND_SERVICE"])
        );
    }

    #[test]
    fn risky_system_calls_are_refused() {
        for arch in ["amd64", "arm64"] {
            let filter = seccomp(arch, &["CAP_NET_BIND_SERVICE"]).unwrap();
            assert_eq!(filter["defaultAction"], "SCMP_ACT_ERRNO");
            assert_eq!(filter["architectures"].as_array().unwrap().len(), 1);
            for call in [
                "bpf",
                "init_module",
                "kexec_load",
                "keyctl",
                "mount",
                "open_by_handle_at",
                "perf_event_open",
                "pivot_root",
                "setns",
                "unshare",
                "userfaultfd",
            ] {
                assert!(!allows(&filter, call), "{arch} allows {call}");
            }
            for call in ["clone", "execve", "futex", "openat", "socket"] {
                assert!(allows(&filter, call), "{arch} refuses {call}");
            }
        }
        let admin = seccomp("amd64", &["CAP_SYS_ADMIN"]).unwrap();
        assert!(allows(&admin, "mount"));
        assert!(seccomp("riscv64", &[]).is_err());
    }
}
