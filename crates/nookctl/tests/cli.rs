//! Drives the real nookctl binary against an in-process nookd with fake disks and ZFS.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use nook_disks::fake::FakeInventory;
use nook_host::Local;
use nook_host::os::FakeOs;
use nook_host::toolbox::FakeToolbox;
use nook_host::workloads::FakeWorkloads;
use nook_pki::approval::Verifier;
use nook_plan::FakeSystem;
use nook_zfs::fake::FakeZfs;
use nookd::Service;
use nookd::replicate::Replicator;
use nookd::store::Store;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

struct Env {
    dir: tempfile::TempDir,
    endpoint: String,
}

impl Env {
    fn nookconfig(&self) -> PathBuf {
        self.dir.path().join("nookconfig.yaml")
    }

    fn pki(&self) -> PathBuf {
        self.dir.path().join("pki")
    }

    async fn nookctl(&self, args: &[&str]) -> Run {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nookctl"));
        cmd.arg("--nookconfig").arg(self.nookconfig());
        if !self.endpoint.is_empty() {
            cmd.args(["--endpoint", &self.endpoint]);
        }
        cmd.args(args)
            .env_remove("NOOK_ENDPOINT")
            .env_remove("NOOKCONFIG");
        let out = tokio::task::spawn_blocking(move || cmd.output().unwrap())
            .await
            .unwrap();
        Run {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }
    }

    fn write(&self, name: &str, contents: &str) -> String {
        let p = self.dir.path().join(name);
        std::fs::write(&p, contents).unwrap();
        p.to_str().unwrap().to_string()
    }
}

fn read(p: &Path) -> Vec<u8> {
    std::fs::read(p).unwrap()
}

/// Generate certificates with `nookctl pki init`, then start nookd with them.
async fn setup() -> Env {
    let mut env = Env {
        dir: tempfile::tempdir().unwrap(),
        endpoint: String::new(),
    };
    let pki = env.pki();
    let r = env
        .nookctl(&[
            "pki",
            "init",
            "-o",
            pki.to_str().unwrap(),
            "--san",
            "127.0.0.1",
            "--context-name",
            "test",
        ])
        .await;
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert!(r.stdout.contains("Context \"test\""), "{}", r.stdout);

    let inv = FakeInventory::new(
        ["a", "b", "c"]
            .iter()
            .map(|n| {
                (
                    FakeInventory::disk(
                        &format!("sd{n}"),
                        &format!("0x500000000000000{n}"),
                        &n.to_uppercase(),
                        2 << 40,
                    ),
                    vec![],
                )
            })
            .collect(),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    env.endpoint = listener.local_addr().unwrap().to_string();
    let state = env.dir.path().join("state");
    let host = Arc::new(
        Local::new(
            Arc::new(inv),
            Arc::new(FakeZfs::new()),
            Verifier::new(&read(&pki.join("ca.pem")), "cli-test").unwrap(),
        )
        .with_os(Arc::new(FakeOs::new("0.1.0", Some("0.2.0"))))
        .with_toolbox(Arc::new(FakeToolbox::default()))
        .with_system(Arc::new(FakeSystem::new("cli-test")))
        .with_workloads(Arc::new(FakeWorkloads::default()))
        .with_root(env.dir.path().join("root")),
    );
    let events = Arc::new(nookd::events::Hub::new());
    let svc = Service {
        replicator: Arc::new(Replicator::new(host.clone(), events.clone(), &state)),
        sends: Arc::new(Semaphore::new(1)),
        toolbox: env.dir.path().join("toolbox"),
        host,
        store: Arc::new(Store::open(&state).unwrap()),
        hostname: Some("cli-test".into()),
        events,
        log_request: "/nonexistent".into(),
    };
    let tls = nook_api::server_tls(
        &read(&pki.join("server.pem")),
        &read(&pki.join("server-key.pem")),
        &read(&pki.join("ca.pem")),
    );
    tokio::spawn(nookd::serve_api(listener, tls, svc, std::future::pending()));
    env
}

const CONFIG: &str = r#"
version: v1alpha1
storage:
  pools:
    - name: tank
      mode: create
      layout: mirror
      disks: [ { serial: A }, { serial: B } ]
  datasets:
    - name: tank/media
"#;

fn approval_hash(out: &str) -> String {
    out.split("--approve ")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .unwrap_or_else(|| panic!("no hash in {out}"))
        .to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn full_workflow() {
    let env = setup().await;

    let v = env.nookctl(&["version"]).await;
    assert_eq!(v.code, 0, "{}", v.stderr);
    assert!(v.stdout.contains("host:   cli-test"), "{}", v.stdout);

    let d = env.nookctl(&["disks"]).await;
    assert_eq!(d.code, 0, "{}", d.stderr);
    assert!(d.stdout.starts_with("NAME"), "{}", d.stdout);
    assert!(d.stdout.contains("0x500000000000000a"), "{}", d.stdout);

    let cfg = env.write("nook.yaml", CONFIG);
    let first = env.nookctl(&["apply", "-f", &cfg]).await;
    assert_eq!(
        first.code, 3,
        "destructive plan needs approval: {}{}",
        first.stdout, first.stderr
    );
    assert!(first.stdout.contains("! "), "{}", first.stdout);
    let hash = approval_hash(&first.stdout);

    let wrong = env
        .nookctl(&["apply", "-f", &cfg, "--approve", "deadbeefdeadbeef"])
        .await;
    assert_eq!(wrong.code, 1, "{}{}", wrong.stdout, wrong.stderr);
    assert!(wrong.stderr.contains("does not match"), "{}", wrong.stderr);

    let ok = env
        .nookctl(&["apply", "-f", &cfg, "--approve", &hash])
        .await;
    assert_eq!(ok.code, 0, "{}{}", ok.stdout, ok.stderr);
    assert!(
        ok.stdout
            .contains("Applied 2 step(s); config generation 1."),
        "{}",
        ok.stdout
    );

    let plan = env.nookctl(&["plan", "-f", &cfg]).await;
    assert_eq!(plan.code, 0);
    assert!(plan.stdout.contains("No changes"), "{}", plan.stdout);

    let again = env.nookctl(&["apply", "-f", &cfg]).await;
    assert_eq!(again.code, 0, "{}{}", again.stdout, again.stderr);
    assert!(
        again
            .stdout
            .contains("Applied 0 step(s); config generation 1."),
        "{}",
        again.stdout
    );

    let pools = env.nookctl(&["pools"]).await;
    assert!(pools.stdout.contains("mirror-0"), "{}", pools.stdout);

    let snapshots = env.nookctl(&["snapshots", "tank/media"]).await;
    assert_eq!(snapshots.code, 0, "{}", snapshots.stderr);
    assert_eq!(snapshots.stdout, "no snapshots\n");
    let option = env.nookctl(&["snapshots", "--", "-r"]).await;
    assert_eq!(option.code, 1, "{}", option.stdout);
    assert!(
        option.stderr.contains("must start with a letter"),
        "{}",
        option.stderr
    );

    let got = env.nookctl(&["config", "get"]).await;
    assert!(got.stdout.starts_with("# generation 1"), "{}", got.stdout);

    let json = env.nookctl(&["plan", "-f", &cfg, "--json"]).await;
    let parsed: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(parsed["steps"], serde_json::json!([]));
}

/// Be the toolbox for the client with the certificate `client`: say what it
/// would run, send back its input and exit with 7.
#[cfg(unix)]
async fn be_toolbox(socket: &Path, client: &Path) {
    use nook_toolbox::{Acceptor, Frame};
    use rustls_pki_types::pem::PemObject;

    let cert = rustls_pki_types::CertificateDer::from_pem_file(client).unwrap();
    let acceptor = Acceptor::new(cert.to_vec()).unwrap();
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    let mut tls = loop {
        let (conn, _) = listener.accept().await.unwrap();
        if let Ok(tls) = acceptor.accept(conn).await {
            break tls;
        }
    };
    let Some(Frame::Start(start)) = Frame::receive(&mut tls).await.unwrap() else {
        panic!("nothing to run");
    };
    assert_eq!(start.terminal, None);
    let words = start.command.join(" ");
    Frame::Output(format!("{words}\n").into())
        .send(&mut tls)
        .await
        .unwrap();
    while let Some(Frame::Input(data)) = Frame::receive(&mut tls).await.unwrap() {
        Frame::Error(data).send(&mut tls).await.unwrap();
    }
    Frame::Exit(7).send(&mut tls).await.unwrap();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_toolbox_is_only_for_who_opened_it() {
    let env = setup().await;
    let socket = env.dir.path().join("toolbox");
    let client = env.pki().join("client.pem");
    let image = format!("quay.io/a/shell@sha256:{}", "d".repeat(64));

    let r = env
        .nookctl(&["toolbox", "--image", "quay.io/a/shell:1", "--", "id"])
        .await;
    assert_eq!(r.code, 1);
    assert!(r.stderr.contains("with its digest"), "{}", r.stderr);

    let toolbox = tokio::spawn(async move { be_toolbox(&socket, &client).await });
    let r = env
        .nookctl(&["toolbox", "--image", &image, "--", "zpool", "status"])
        .await;
    assert_eq!(
        (r.code, &r.stdout[..]),
        (7, "zpool status\n"),
        "{}",
        r.stderr
    );
    toolbox.await.unwrap();

    // Its approval is good for one toolbox at a time.
    let r = env.nookctl(&["toolbox", "--image", &image]).await;
    assert_eq!(r.code, 1);
    assert!(r.stderr.contains("open already"), "{}", r.stderr);

    let events = env.nookctl(&["events"]).await.stdout;
    assert!(events.contains("opened a toolbox from"), "{events}");
    assert!(events.contains("closed"), "{events}");
}

#[tokio::test(flavor = "multi_thread")]
async fn blocked_plans_exit_2() {
    let env = setup().await;
    let cfg = env.write("bad.yaml", &CONFIG.replace("serial: B", "serial: NOPE"));
    for cmd in ["plan", "apply"] {
        let r = env.nookctl(&[cmd, "-f", &cfg]).await;
        assert_eq!(r.code, 2, "{cmd}: {}{}", r.stdout, r.stderr);
        assert!(
            r.stdout.contains("no disk with serial NOPE"),
            "{}",
            r.stdout
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn offline_validation_and_safety() {
    let env = Env {
        dir: tempfile::tempdir().unwrap(),
        endpoint: String::new(),
    };
    let good = env.write("good.yaml", CONFIG);
    let r = env.nookctl(&["validate", "-f", &good]).await;
    assert_eq!(r.code, 0, "{}", r.stderr);

    let bad = env.write(
        "bad.yaml",
        "version: v1alpha1\nstorage: { pools: [ { name: mirror, mode: import } ] }\n",
    );
    let r = env.nookctl(&["validate", "-f", &bad]).await;
    assert_eq!(r.code, 1);
    assert!(r.stderr.contains("reserved by ZFS"), "{}", r.stderr);
    assert!(r.stderr.contains("numeric GUID"), "{}", r.stderr);

    let r = env.nookctl(&["disks"]).await;
    assert_eq!(r.code, 1);
    assert!(r.stderr.contains("nookctl pki init"), "{}", r.stderr);

    let out = env.pki();
    let args = [
        "pki",
        "init",
        "-o",
        out.to_str().unwrap(),
        "--san",
        "nas.lan",
    ];
    assert_eq!(env.nookctl(&args).await.code, 0);
    let again = env.nookctl(&args).await;
    assert_eq!(
        again.code, 1,
        "must not overwrite certificates without --force"
    );
    assert!(again.stderr.contains("--force"), "{}", again.stderr);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(out.join("ca-key.pem"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let client_dir = env.dir.path().join("bob");
    let r = env
        .nookctl(&[
            "pki",
            "client",
            "--ca-key",
            out.join("ca-key.pem").to_str().unwrap(),
            "--name",
            "bob",
            "-o",
            client_dir.to_str().unwrap(),
        ])
        .await;
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(client_dir.join("bob-key.pem").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn issued_client_certs_are_accepted() {
    let env = setup().await;
    let bob = env.dir.path().join("bob");
    let r = env
        .nookctl(&[
            "pki",
            "client",
            "--ca-key",
            env.pki().join("ca-key.pem").to_str().unwrap(),
            "--name",
            "bob",
            "-o",
            bob.to_str().unwrap(),
        ])
        .await;
    assert_eq!(r.code, 0, "{}", r.stderr);
    let r = env
        .nookctl(&[
            "--cert",
            bob.join("bob.pem").to_str().unwrap(),
            "--key",
            bob.join("bob-key.pem").to_str().unwrap(),
            "version",
        ])
        .await;
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);

    let issue = |name: &'static str, force: bool| {
        let mut args = vec![
            "pki".to_string(),
            "client".into(),
            "--ca-key".into(),
            env.pki().join("ca-key.pem").to_str().unwrap().into(),
            "--name".into(),
            name.into(),
            "-o".into(),
            env.pki().to_str().unwrap().into(),
        ];
        if force {
            args.push("--force".into());
        }
        args
    };
    let args = issue("ca", true);
    let r = env
        .nookctl(&args.iter().map(String::as_str).collect::<Vec<_>>())
        .await;
    assert_eq!(r.code, 1, "{}{}", r.stdout, r.stderr);
    assert!(
        r.stderr.contains("would overwrite the ca certificate"),
        "{}",
        r.stderr
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let key = env.pki().join("client-key.pem");
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o644)).unwrap();
        let args = issue("client", true);
        let r = env
            .nookctl(&args.iter().map(String::as_str).collect::<Vec<_>>())
            .await;
        assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
        let mode = std::fs::metadata(&key).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "overwritten keys are private again");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn upgrades_install_reboot_and_wait_for_the_new_version() {
    let env = setup().await;
    let r = env.nookctl(&["updates"]).await;
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(r.stdout.contains("running:   0.1.0"), "{}", r.stdout);
    assert!(r.stdout.contains("available: 0.2.0"), "{}", r.stdout);

    let r = env.nookctl(&["upgrade", "--reboot"]).await;
    assert_eq!(r.code, 0, "{}{}", r.stdout, r.stderr);
    assert!(r.stdout.contains("Installed 0.2.0."), "{}", r.stdout);
    assert!(
        r.stdout.contains("cli-test is running 0.2.0."),
        "{}",
        r.stdout
    );

    let r = env.nookctl(&["upgrade"]).await;
    assert_eq!(r.code, 0, "{}", r.stderr);
    assert!(
        r.stdout.contains("runs 0.2.0 and nothing newer is offered"),
        "{}",
        r.stdout
    );
    let r = env.nookctl(&["upgrade", "--to", "0.9.0"]).await;
    assert_ne!(r.code, 0);
    assert!(r.stderr.contains("isn't offered"), "{}", r.stderr);
    let r = env.nookctl(&["reboot"]).await;
    assert_eq!(r.code, 0, "{}", r.stderr);
}

#[test]
fn output_that_nothing_reads_is_no_failure() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("nook.yaml");
    std::fs::write(&config, "version: v1alpha1\nhost:\n  hostname: tank-01\n").unwrap();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let out = Command::new(env!("CARGO_BIN_EXE_nookctl"))
        .args(["validate", "-f"])
        .arg(&config)
        .stdout(writer)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{stderr}");
    assert_eq!(stderr, "");
}

#[tokio::test(flavor = "multi_thread")]
async fn following_logs_ends_once_nothing_reads_them() {
    let env = setup().await;
    let config = format!(
        "version: v1alpha1\nworkloads: [ {{ name: web, image: \"ghcr.io/a/b:1@sha256:{:064}\" }} ]\n",
        1
    );
    let config = env.write("nook.yaml", &config);
    let applied = env.nookctl(&["apply", "-f", &config]).await;
    assert_eq!(applied.code, 0, "{}{}", applied.stdout, applied.stderr);

    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let mut logs = Command::new(env!("CARGO_BIN_EXE_nookctl"))
        .arg("--nookconfig")
        .arg(env.nookconfig())
        .args(["--endpoint", &env.endpoint])
        .args(["workload", "logs", "web", "--follow"])
        .stdout(writer)
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while logs.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            logs.kill().unwrap();
            panic!("still following");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(logs.wait().unwrap().success());
}

/// What becomes of a command's output.
#[derive(Debug, Clone, Copy)]
enum Sink {
    Read,
    Closed,
    /// Nothing reads it, and there is no room left.
    Full,
}

impl Sink {
    /// The command's end, and the other one if it has to stay open.
    fn open(self) -> (Stdio, Option<std::io::PipeReader>) {
        if let Sink::Read = self {
            return (Stdio::piped(), None);
        }
        let (reader, mut writer) = std::io::pipe().unwrap();
        let end = writer.try_clone().unwrap().into();
        if let Sink::Closed = self {
            return (end, None);
        }
        // Blocks once the pipe is full, until the reader is dropped.
        std::thread::spawn(move || writer.write_all(&vec![0; 1 << 22]));
        (end, Some(reader))
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_credential_that_nothing_reads_is_a_failure() {
    let env = setup().await;
    let config = env.write(
        "nook.yaml",
        r#"
version: v1alpha1
host:
  hostname: cli-test
storage:
  pools:
    - name: tank
      mode: create
      layout: mirror
      disks: [ { serial: A }, { serial: B } ]
  volumes:
    - { name: tank/vm, size: 1G }
    - { name: tank/games, size: 1G }
shares:
  nvme:
    - volume: tank/vm
      hosts: [ "nqn.2014-08.org.nvmexpress:uuid:one" ]
  iscsi:
    - volume: tank/games
      initiators: [ "iqn.1991-05.com.microsoft:desktop" ]
"#,
    );
    let planned = env.nookctl(&["apply", "-f", &config]).await;
    let hash = approval_hash(&format!("{}{}", planned.stdout, planned.stderr));
    let applied = env
        .nookctl(&["apply", "-f", &config, "--approve", &hash])
        .await;
    assert_eq!(applied.code, 0, "{}{}", applied.stdout, applied.stderr);

    for (command, name) in [
        ("nvme-key", "nqn.2014-08.org.nvmexpress:uuid:one"),
        ("iscsi-secret", "iqn.1991-05.com.microsoft:desktop"),
    ] {
        // Rust takes a write to a file opened for reading as done, so this has
        // to be refused before the host is asked for anything.
        if cfg!(unix) {
            let listing = command.split('-').next().unwrap();
            let before = env.nookctl(&[listing]).await;
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_nookctl"));
            cmd.arg("--nookconfig")
                .arg(env.nookconfig())
                .args(["--endpoint", &env.endpoint])
                .args([command, name])
                .stdout(std::fs::File::open(&config).unwrap());
            let out = tokio::task::spawn_blocking(move || cmd.output().unwrap())
                .await
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            assert!(!out.status.success(), "{command}: {stderr}");
            assert!(
                stderr.contains("nothing was changed"),
                "{command}: {stderr}"
            );
            let after = env.nookctl(&[listing]).await;
            assert!(before.stdout.contains("none"), "{}", before.stdout);
            assert_eq!(after.stdout, before.stdout, "{command}");
        }

        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nookctl"));
        cmd.arg("--nookconfig")
            .arg(env.nookconfig())
            .args(["--endpoint", &env.endpoint])
            .args([command, name])
            .stdout(writer);
        let out = tokio::task::spawn_blocking(move || cmd.output().unwrap())
            .await
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{command}: {stderr}");
        assert!(
            stderr.contains("with the same options"),
            "{command}: {stderr}"
        );

        // A notice that can't be written must not keep the credential back.
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_nookctl"));
        cmd.arg("--nookconfig")
            .arg(env.nookconfig())
            .args(["--endpoint", &env.endpoint])
            .args([command, name])
            .stderr(writer);
        let out = tokio::task::spawn_blocking(move || cmd.output().unwrap())
            .await
            .unwrap();
        assert!(out.status.success(), "{command}");
        assert!(!out.stdout.is_empty(), "{command}");

        // Nor may a full stderr, which blocks, keep the command from ending,
        // whether or not the credential got out.
        for (stdout, stderr) in [(Sink::Read, Sink::Full), (Sink::Closed, Sink::Full)] {
            let case = format!("{command} with {stdout:?} stdout and {stderr:?} stderr");
            let delivered = matches!(stdout, Sink::Read);
            let mut cmd = Command::new(env!("CARGO_BIN_EXE_nookctl"));
            cmd.arg("--nookconfig")
                .arg(env.nookconfig())
                .args(["--endpoint", &env.endpoint])
                .args([command, name]);
            let (out_pipe, out_unread) = stdout.open();
            let (err_pipe, err_unread) = stderr.open();
            cmd.stdout(out_pipe).stderr(err_pipe);
            tokio::time::sleep(Duration::from_millis(200)).await;
            let mut child = cmd.spawn().unwrap();
            // It holds on to the other ends of the pipes.
            drop(cmd);
            let deadline = Instant::now() + Duration::from_secs(30);
            while child.try_wait().unwrap().is_none() {
                if Instant::now() > deadline {
                    child.kill().unwrap();
                    panic!("still waiting: {case}");
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let out = child.wait_with_output().unwrap();
            drop((out_unread, err_unread));
            assert_eq!(out.status.success(), delivered, "{case}");
            assert_eq!(!out.stdout.is_empty(), delivered, "{case}");
        }
    }
}
