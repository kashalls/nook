//! One-shot jobs at boot: sealing the keys an image was prepared with, and
//! giving up on a trial boot that failed its health check.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail};
use nook_zfs::Runner;

const TIMEOUT: Duration = Duration::from_secs(120);
const BLESS_BOOT: &str = "/usr/lib/systemd/systemd-bless-boot";

/// Run a command that must succeed and return its output.
fn run(runner: &dyn Runner, program: &str, args: &[&str]) -> anyhow::Result<String> {
    let args: Vec<String> = args.iter().map(ToString::to_string).collect();
    let out = runner
        .run(program, &args, TIMEOUT)
        .with_context(|| format!("run {program}"))?;
    if out.code != Some(0) {
        bail!("{program} {} failed: {}", args.join(" "), out.stderr.trim());
    }
    Ok(out.stdout)
}

/// Load the drivers for the GPU at a PCI address.
pub fn load_gpu(runner: &dyn Runner, root: &Path, address: &str) -> anyhow::Result<()> {
    let drivers = nook_host::devices::gpu_drivers(root, address)
        .with_context(|| format!("no GPU at {address} that Nook has a driver for"))?;
    for driver in drivers {
        run(runner, "modprobe", &[driver])?;
    }
    Ok(())
}

/// Name the host `nook` until a config sets a name.
pub fn default_hostname(etc: &Path, kernel: &Path) -> io::Result<()> {
    if fs::metadata(etc).is_ok_and(|m| m.len() > 0) {
        return Ok(());
    }
    fs::write(etc, "nook\n")?;
    fs::write(kernel, "nook\n")
}

/// Where `nookctl image prepare` leaves the keys.
pub fn provision_dir(runner: &dyn Runner) -> anyhow::Result<PathBuf> {
    // systemd mounts the ESP on /boot or /efi, whichever the root has.
    let esp = run(runner, "bootctl", &["--print-esp-path"])?;
    Ok(Path::new(esp.trim()).join("nook/provision"))
}

/// Seal the keys in `src` into encrypted credentials in `store`, then destroy
/// the plain copies.
pub fn seal_keys(runner: &dyn Runner, src: &Path, store: &Path) -> anyhow::Result<()> {
    if !src.is_dir() {
        println!("nothing to seal: no {}", src.display());
        return Ok(());
    }
    let mut files: Vec<PathBuf> = fs::read_dir(src)?
        .map(|e| e.map(|e| e.path()))
        .collect::<io::Result<_>>()?;
    files.sort();

    // Both keys when there is a TPM: decrypting then needs this machine's TPM
    // and this installation's host key, so the disk alone is not enough.
    let tpm = runner
        .run(
            "systemd-analyze",
            &["--quiet".into(), "has-tpm2".into()],
            TIMEOUT,
        )
        .context("run systemd-analyze")?;
    let key = if tpm.code == Some(0) {
        "host+tpm2"
    } else {
        "host"
    };
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(store)
        .with_context(|| format!("create {}", store.display()))?;
    for f in &files {
        let Some(name) = f.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("nook.") || !f.is_file() {
            continue;
        }
        let sealed = store.join(name);
        let mut new = OsString::from(&sealed);
        new.push(".new");
        let new = PathBuf::from(new);
        run(
            runner,
            "systemd-creds",
            &[
                "encrypt",
                &format!("--with-key={key}"),
                &format!("--name={name}"),
                &f.to_string_lossy(),
                &new.to_string_lossy(),
            ],
        )?;
        fs::rename(&new, &sealed)?;
        println!("sealed {name} with {key}");
    }
    // The sealed copies, and the host key systemd-creds made for them, must be
    // on disk before the plain ones go, or a power cut now would leave neither.
    rustix::fs::sync();
    for f in &files {
        shred(f).with_context(|| format!("destroy {}", f.display()))?;
    }
    fs::remove_dir(src)?;
    if let Some(parent) = src.parent() {
        fs::remove_dir(parent)?;
    }
    // Until the removal is on disk, a power cut brings the files back, and the
    // next boot seals the zeros.
    rustix::fs::sync();
    Ok(())
}

/// Overwrite a file and remove it. FAT overwrites file data in place, so this
/// leaves no readable copy on the ESP.
fn shred(path: &Path) -> io::Result<()> {
    let mut f: File = OpenOptions::new().write(true).open(path)?;
    let len = usize::try_from(f.metadata()?.len()).map_err(io::Error::other)?;
    f.write_all(&vec![0; len])?;
    f.sync_all()?;
    fs::remove_file(path)
}

/// The health check failed. In a trial boot of a new version, mark it bad now
/// rather than spending its remaining tries, and reboot into the previous
/// version. A version that is already trusted stays up, so a dead disk can't
/// cause a reboot loop.
pub fn give_up(runner: &dyn Runner) -> anyhow::Result<()> {
    let status = run(runner, BLESS_BOOT, &["status"]).unwrap_or_else(|_| "unknown".into());
    let status = status.trim();
    if status != "indeterminate" {
        println!("health check failed outside a trial boot (boot counting: {status}): staying up");
        return Ok(());
    }
    run(runner, BLESS_BOOT, &["bad"])?;
    println!("trial boot failed its health check: marked bad, rebooting into the previous version");
    run(runner, "systemctl", &["reboot"])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    use nook_zfs::Output;

    use super::*;

    /// Answers like the systemd tools, with or without a TPM, and records
    /// what it ran.
    #[derive(Default)]
    struct Fake {
        tpm: bool,
        fail_encrypt: bool,
        boot: &'static str,
        ran: Mutex<Vec<String>>,
    }

    impl Runner for Fake {
        fn run_with(
            &self,
            program: &str,
            args: &[String],
            _: &[u8],
            _: Duration,
        ) -> io::Result<Output> {
            self.ran
                .lock()
                .unwrap()
                .push(format!("{program} {}", args.join(" ")));
            let (code, stdout) = match (program, args[0].as_str()) {
                ("bootctl", _) => (0, "/efi\n"),
                ("systemd-analyze", _) => (i32::from(!self.tpm), ""),
                ("systemd-creds", _) if self.fail_encrypt => (1, ""),
                ("systemd-creds", _) => {
                    let plain = fs::read_to_string(&args[3])?;
                    fs::write(&args[4], format!("sealed {plain}"))?;
                    (0, "")
                }
                (BLESS_BOOT, "status") => (0, self.boot),
                _ => (0, ""),
            };
            Ok(Output {
                code: Some(code),
                stdout: stdout.into(),
                stderr: String::new(),
            })
        }
    }

    fn prepared() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("nook/provision");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("nook.ca.pem"), "ca").unwrap();
        fs::write(src.join("nook.server-key.pem"), "key").unwrap();
        fs::write(src.join("leftover"), "x").unwrap();
        let store = dir.path().join("etc/credstore.encrypted");
        (dir, src, store)
    }

    #[test]
    fn keys_are_sealed_and_the_plain_copies_destroyed() {
        let (dir, src, store) = prepared();
        let fake = Fake {
            tpm: true,
            ..Fake::default()
        };
        seal_keys(&fake, &src, &store).unwrap();
        assert_eq!(
            fs::read_to_string(store.join("nook.server-key.pem")).unwrap(),
            "sealed key"
        );
        assert_eq!(fs::read_dir(&store).unwrap().count(), 2);
        assert_eq!(
            fs::metadata(&store).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(!dir.path().join("nook").exists());
        let ran = fake.ran.lock().unwrap();
        assert!(
            ran.iter()
                .any(|r| r.contains("--with-key=host+tpm2 --name=nook.ca.pem ")),
            "{ran:?}"
        );
    }

    #[test]
    fn without_a_tpm_only_the_host_key_seals() {
        let (_dir, src, store) = prepared();
        let fake = Fake::default();
        seal_keys(&fake, &src, &store).unwrap();
        let ran = fake.ran.lock().unwrap();
        assert!(ran.iter().any(|r| r.contains("--with-key=host --name=")));
    }

    #[test]
    fn a_failed_seal_keeps_the_plain_keys() {
        let (_dir, src, store) = prepared();
        let fake = Fake {
            fail_encrypt: true,
            ..Fake::default()
        };
        seal_keys(&fake, &src, &store).unwrap_err();
        assert_eq!(
            fs::read_to_string(src.join("nook.server-key.pem")).unwrap(),
            "key"
        );
    }

    #[test]
    fn a_boot_with_nothing_to_seal_does_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let fake = Fake::default();
        seal_keys(&fake, &dir.path().join("none"), &dir.path().join("store")).unwrap();
        assert!(fake.ran.lock().unwrap().is_empty());
        assert!(!dir.path().join("store").exists());
        assert_eq!(
            provision_dir(&fake).unwrap(),
            Path::new("/efi/nook/provision")
        );
    }

    #[test]
    fn only_a_trial_boot_is_given_up() {
        let trial = Fake {
            boot: "indeterminate\n",
            ..Fake::default()
        };
        give_up(&trial).unwrap();
        assert_eq!(
            trial.ran.lock().unwrap()[1..],
            [format!("{BLESS_BOOT} bad"), "systemctl reboot".into()]
        );
        for boot in ["good\n", "clean\n", ""] {
            let trusted = Fake {
                boot,
                ..Fake::default()
            };
            give_up(&trusted).unwrap();
            assert_eq!(trusted.ran.lock().unwrap().len(), 1);
        }
    }

    #[test]
    fn the_default_name_doesnt_replace_a_set_one() {
        let dir = tempfile::tempdir().unwrap();
        let (etc, kernel) = (dir.path().join("hostname"), dir.path().join("kernel"));
        default_hostname(&etc, &kernel).unwrap();
        assert_eq!(fs::read_to_string(&kernel).unwrap(), "nook\n");
        fs::write(&etc, "nas\n").unwrap();
        fs::remove_file(&kernel).unwrap();
        default_hostname(&etc, &kernel).unwrap();
        assert_eq!(fs::read_to_string(&etc).unwrap(), "nas\n");
        assert!(!kernel.exists());
    }
}
