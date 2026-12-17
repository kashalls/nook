//! The toolbox: a shell that is root on the host, for the admin who signed for
//! it. Unlike a workload it's kept from nothing. All that this has to get right
//! is who it listens to, and that it ends.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, chown};
use std::os::unix::net::UnixListener;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, bail};
use nix::fcntl::OFlag;
use nix::unistd::{Group, chroot};
use nook_config::{TOOLBOX_SESSION, TOOLBOX_SOCKET, ToolboxSession, WantedImage};
use nook_toolbox::{Acceptor, Frame, MAX, Size, Start};
use rustix::pty::{OpenptFlags, grantpt, openpt, ptsname, unlockpt};
use rustix::termios::{Winsize, tcsetwinsize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, split};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

use crate::image::{Packed, packed, read};
use crate::linux::Paths;
use crate::mounts::{self, command};

/// How long the admin has to join once it's open.
const JOIN: Duration = Duration::from_secs(60);
/// How long a terminal's output may keep coming after its command is done:
/// something else could hold on to it.
const LINGER: Duration = Duration::from_secs(5);
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// The group that nookd, which passes the connection on, is in.
const GROUP: &str = "nook";

pub fn run(paths: &Paths) -> anyhow::Result<()> {
    let session: ToolboxSession = read(Path::new(TOOLBOX_SESSION))?;
    // Opening another takes another approval.
    fs::remove_file(TOOLBOX_SESSION)?;
    let client = (0..session.client.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(session.client.get(i..i + 2)?, 16).ok())
        .collect::<Option<Vec<_>>>()
        .context("the client certificate isn't hex")?;
    let acceptor = Acceptor::new(client)?;

    let wanted: WantedImage = read(&paths.wanted)?;
    let image = packed(&paths.packed, &wanted).context("its image isn't packed")?;
    let mut env: BTreeMap<String, String> = image
        .config
        .env
        .iter()
        .filter_map(|e| e.split_once('='))
        .map(|(k, v)| (k.into(), v.into()))
        .collect();
    env.entry("PATH".into()).or_insert_with(|| PATH.into());
    // The image is read-only.
    env.insert("HOME".into(), "/tmp".into());

    let group = Group::from_name(GROUP)?.with_context(|| format!("there is no group {GROUP}"))?;
    let listener = UnixListener::bind(TOOLBOX_SOCKET).context(TOOLBOX_SOCKET)?;
    fs::set_permissions(TOOLBOX_SOCKET, Permissions::from_mode(0o660))?;
    chown(TOOLBOX_SOCKET, None, Some(group.gid.as_raw()))?;
    listener.set_nonblocking(true)?;

    chroot(&mount(paths, &image)?)?;
    std::env::set_current_dir("/")?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(async {
        let listener = tokio::net::UnixListener::from_std(listener)?;
        let joined = timeout(JOIN, async {
            loop {
                let (conn, _) = listener.accept().await?;
                match acceptor.accept(conn).await {
                    Ok(tls) => return io::Result::Ok(tls),
                    Err(e) => eprintln!("refused someone: {e}"),
                }
            }
        });
        let Ok(tls) = joined.await else {
            println!("closing: nobody joined");
            return Ok(());
        };
        drop(listener);
        serve(tls?, &env, Duration::from_secs(session.seconds)).await
    });
    // A read of the terminal could still be going on.
    runtime.shutdown_background();
    result
}

/// Put the image together with the host's files, seen only by this service.
fn mount(paths: &Paths, image: &Packed) -> anyhow::Result<PathBuf> {
    mounts::release(paths)?;
    let root = mounts::image(paths, image)?;
    let at = |p: &str| root.join(p).display().to_string();
    for (from, to) in [
        ("/dev", "dev"),
        ("/proc", "proc"),
        ("/sys", "sys"),
        ("/", "host"),
    ] {
        command("mount", &["--rbind", from, &at(to)])?;
    }
    command(
        "mount",
        &["-t", "tmpfs", "-o", "mode=1777", "tmpfs", &at("tmp")],
    )?;
    Ok(root)
}

type Output = Box<dyn AsyncRead + Send + Unpin>;
type Input = Box<dyn AsyncWrite + Send + Unpin>;

struct Running {
    child: Child,
    input: Input,
    /// Each with whether it's for errors.
    outputs: Vec<(Output, bool)>,
    terminal: Option<File>,
}

fn size(s: Size) -> Winsize {
    Winsize {
        ws_row: s.rows,
        ws_col: s.columns,
        ws_xpixel: 0,
        ws_ypixel: 0,
    }
}

fn start(s: &Start, env: &BTreeMap<String, String>) -> anyhow::Result<Running> {
    let shell = ["sh".to_string(), "-l".to_string()];
    let words = if s.command.is_empty() {
        &shell[..]
    } else {
        &s.command
    };
    let spawn = |c: &mut Command| {
        c.env_clear().envs(env).env("TERM", &s.term);
        c.kill_on_drop(true)
            .spawn()
            .with_context(|| format!("run {}", words[0]))
    };
    let Some(wanted) = s.terminal else {
        let mut child = spawn(
            Command::new(&words[0])
                .args(&words[1..])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        )?;
        let piped = "it was asked for";
        return Ok(Running {
            input: Box::new(child.stdin.take().expect(piped)),
            outputs: vec![
                (Box::new(child.stdout.take().expect(piped)), false),
                (Box::new(child.stderr.take().expect(piped)), true),
            ],
            terminal: None,
            child,
        });
    };
    let master = openpt(OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC)?;
    grantpt(&master)?;
    unlockpt(&master)?;
    tcsetwinsize(&master, size(wanted))?;
    let slave = ptsname(&master, Vec::new())?;
    let slave = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(OFlag::O_NOCTTY.bits())
        .open(slave.to_str()?)?;
    let master = File::from(master);
    // setsid makes it the command's controlling terminal.
    let child = spawn(
        Command::new("setsid")
            .arg("-c")
            .args(words)
            .stdin(slave.try_clone()?)
            .stdout(slave.try_clone()?)
            .stderr(slave),
    )?;
    Ok(Running {
        child,
        input: Box::new(tokio::fs::File::from_std(master.try_clone()?)),
        outputs: vec![(
            Box::new(tokio::fs::File::from_std(master.try_clone()?)),
            false,
        )],
        terminal: Some(master),
    })
}

async fn forward(mut from: Output, errors: bool, to: mpsc::Sender<Frame>) {
    let mut buffer = vec![0; MAX];
    // Reading a terminal fails once nothing has it open any more.
    while let Ok(n @ 1..) = from.read(&mut buffer).await {
        let data = buffer[..n].to_vec();
        let frame = if errors {
            Frame::Error(data)
        } else {
            Frame::Output(data)
        };
        if to.send(frame).await.is_err() {
            return;
        }
    }
}

/// Run what the admin asks for, until it's done, they are gone or `limit` is
/// up.
async fn serve<S>(stream: S, env: &BTreeMap<String, String>, limit: Duration) -> anyhow::Result<()>
where
    S: AsyncRead + AsyncWrite + Send + 'static,
{
    let (mut from, mut to) = split(stream);
    let Some(Frame::Start(wanted)) = Frame::receive(&mut from).await? else {
        bail!("they didn't say what to run");
    };
    if wanted.command.is_empty() {
        println!("opened for {} s, with a shell", limit.as_secs());
    } else {
        println!(
            "opened for {} s, to run {:?}",
            limit.as_secs(),
            wanted.command
        );
    }
    let Running {
        mut child,
        input,
        outputs,
        terminal,
    } = match start(&wanted, env) {
        Ok(r) => r,
        Err(e) => {
            Frame::Error(format!("{e:#}\n").into())
                .send(&mut to)
                .await?;
            Frame::Exit(127).send(&mut to).await?;
            return Ok(to.shutdown().await?);
        }
    };

    let (frames, mut queue) = mpsc::channel(4);
    let mut writer = tokio::spawn(async move {
        while let Some(f) = queue.recv().await {
            Frame::send(&f, &mut to).await?;
        }
        to.shutdown().await
    });
    let has_terminal = terminal.is_some();
    let mut reader = tokio::spawn(async move {
        let mut input = Some(input);
        while let Ok(Some(frame)) = Frame::receive(&mut from).await {
            match frame {
                Frame::Input(data) => {
                    if let Some(i) = &mut input
                        && (i.write_all(&data).await.is_err() || i.flush().await.is_err())
                    {
                        input = None;
                    }
                }
                Frame::End => input = None,
                Frame::Resize(s) => {
                    if let Some(t) = &terminal {
                        let _ = tcsetwinsize(t, size(s));
                    }
                }
                _ => return,
            }
        }
    });
    let mut forwards = tokio::task::JoinSet::new();
    for (output, errors) in outputs {
        forwards.spawn(forward(output, errors, frames.clone()));
    }

    let finished = async {
        let status = child.wait().await?;
        let rest = async { while forwards.join_next().await.is_some() {} };
        if has_terminal {
            let _ = timeout(LINGER, rest).await;
        } else {
            rest.await;
        }
        io::Result::Ok(status)
    };
    let last = tokio::select! {
        status = finished => {
            let status = status?;
            let code = status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
            println!("closing: {status}");
            vec![Frame::Exit(code as u8)]
        }
        _ = &mut reader => {
            println!("closing: they left");
            return Ok(());
        }
        () = sleep(limit) => {
            println!("closing: its time is up");
            vec![
                Frame::Error(b"\r\nThe toolbox's time is up.\r\n".to_vec()),
                Frame::Exit(124),
            ]
        }
    };
    forwards.abort_all();
    for frame in last {
        let _ = timeout(LINGER, frames.send(frame)).await;
    }
    drop((frames, forwards));
    let _ = timeout(LINGER, &mut writer).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> BTreeMap<String, String> {
        [("PATH".to_string(), PATH.to_string())].into()
    }

    /// What `words` writes, the errors too, and what it exits with.
    async fn ran(
        words: &[&str],
        terminal: Option<Size>,
        input: &[Frame],
        limit: Duration,
    ) -> (String, String, u8) {
        let (ours, theirs) = tokio::io::duplex(1 << 10);
        let env = env();
        let talk = async {
            let (mut from, mut to) = split(ours);
            Frame::Start(Start {
                command: words.iter().map(ToString::to_string).collect(),
                terminal,
                term: "vt100".into(),
            })
            .send(&mut to)
            .await
            .unwrap();
            for f in input {
                f.send(&mut to).await.unwrap();
            }
            let (mut out, mut errors) = (Vec::new(), Vec::new());
            loop {
                match Frame::receive(&mut from).await.unwrap() {
                    Some(Frame::Output(d)) => out.extend(d),
                    Some(Frame::Error(d)) => errors.extend(d),
                    Some(Frame::Exit(code)) => {
                        let text = |b| String::from_utf8(b).unwrap();
                        return (text(out), text(errors), code);
                    }
                    f => panic!("{f:?}"),
                }
            }
        };
        let (served, found) = tokio::join!(serve(theirs, &env, limit), talk);
        served.unwrap();
        found
    }

    const LONG: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn a_command_gets_its_input_and_says_how_it_went() {
        let input = [Frame::Input(b"one\ntwo\n".to_vec()), Frame::End];
        let script = ["sh", "-c", "cat; echo oops >&2; exit 3"];
        assert_eq!(
            ran(&script, None, &input, LONG).await,
            ("one\ntwo\n".into(), "oops\n".into(), 3)
        );
        // More than any buffer on the way holds.
        let (out, ..) = ran(&["seq", "100000"], None, &[], LONG).await;
        assert_eq!(out.lines().count(), 100_000);
        let (_, why, code) = ran(&["no-such-program"], None, &[], LONG).await;
        assert!(why.contains("run no-such-program"), "{why}");
        assert_eq!(code, 127);
    }

    #[tokio::test]
    async fn a_terminal_has_the_callers_size() {
        let narrow = Size {
            columns: 91,
            rows: 17,
        };
        let script = [
            "sh",
            "-c",
            "stty size; echo $TERM; read -r x; echo \"<$x>\" >/dev/tty",
        ];
        let input = [Frame::Input(b"hello\n".to_vec())];
        let (out, _, code) = ran(&script, Some(narrow), &input, LONG).await;
        for part in ["17 91", "vt100", "<hello>"] {
            assert!(out.contains(part), "{out:?}");
        }
        assert_eq!(code, 0);
    }

    #[tokio::test]
    async fn it_closes_when_its_time_is_up() {
        let (_, why, code) = ran(&["sleep", "60"], None, &[], Duration::from_millis(200)).await;
        assert!(why.contains("time is up"), "{why}");
        assert_eq!(code, 124);
    }

    #[tokio::test]
    async fn it_closes_when_the_admin_is_gone() {
        let (mut ours, theirs) = tokio::io::duplex(1 << 10);
        let env = env();
        let leave = async {
            Frame::Start(Start {
                command: vec!["sleep".into(), "60".into()],
                terminal: None,
                term: String::new(),
            })
            .send(&mut ours)
            .await
            .unwrap();
            drop(ours);
        };
        let (served, ()) = timeout(LONG / 2, async {
            tokio::join!(serve(theirs, &env, LONG), leave)
        })
        .await
        .unwrap();
        served.unwrap();
    }
}
