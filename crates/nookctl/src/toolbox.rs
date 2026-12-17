//! `nookctl toolbox`: a shell that is root on the host.

use std::io::{IsTerminal, Read, Write, stderr, stdin, stdout};
use std::time::Duration;

use anyhow::{Context as _, bail, ensure};
use nook_api::pki::approval;
use nook_api::v1alpha1::{
    OpenToolbox, ToolboxImageRequest, ToolboxInput, ToolboxOutput, toolbox_input, toolbox_output,
};
use nook_config::{Reference, TOOLBOX_MAX};
use nook_toolbox::{Frame, MAX, Size, Start};
use ratatui::crossterm::terminal;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex, split};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Status, Streaming};

use crate::context::Context;
use crate::upgrade::{hostname_and_updates, signed};
use crate::{Conn, client, status};

/// How often to look whether the terminal has another size.
const RESIZE_CHECK: Duration = Duration::from_millis(250);

/// Parse a time such as `90m` or `2h`.
pub fn limit(s: &str) -> Result<u64, String> {
    let bad = || format!("{s:?} is not a time such as 30m or 2h");
    let (number, unit) = s
        .split_at_checked(s.len().saturating_sub(1))
        .ok_or_else(bad)?;
    let each = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        _ => return Err(bad()),
    };
    let seconds = number.parse::<u64>().ok().and_then(|n| n.checked_mul(each));
    match seconds.ok_or_else(bad)? {
        0 => Err(bad()),
        n if n > TOOLBOX_MAX.as_secs() => Err(format!(
            "a toolbox can be open for at most {}h",
            TOOLBOX_MAX.as_secs() / 3600
        )),
        n => Ok(n),
    }
}

/// Gives the terminal back as it was.
struct Raw;

impl Raw {
    fn new() -> anyhow::Result<Self> {
        terminal::enable_raw_mode().context("set up the terminal")?;
        Ok(Self)
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
    }
}

fn size() -> Option<Size> {
    let (columns, rows) = terminal::size().ok()?;
    Some(Size { columns, rows })
}

/// The call's two streams as one connection.
fn connection(
    to: mpsc::Sender<ToolboxInput>,
    mut from: Streaming<ToolboxOutput>,
) -> (DuplexStream, tokio::task::JoinHandle<Option<Status>>) {
    let (ours, theirs) = duplex(MAX);
    let (mut read, mut write) = split(theirs);
    tokio::spawn(async move {
        let mut buffer = vec![0; MAX];
        while let Ok(n @ 1..) = read.read(&mut buffer).await {
            let part = toolbox_input::Part::Data(buffer[..n].to_vec());
            if to.send(ToolboxInput { part: Some(part) }).await.is_err() {
                return;
            }
        }
    });
    // Why the call ended, if that was an error.
    let ended = tokio::spawn(async move {
        loop {
            match from.message().await {
                Ok(Some(ToolboxOutput {
                    part: Some(toolbox_output::Part::Data(data)),
                })) => {
                    if write.write_all(&data).await.is_err() {
                        return None;
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => {
                    let _ = write.shutdown().await;
                    return None;
                }
                Err(e) => {
                    let _ = write.shutdown().await;
                    return Some(e);
                }
            }
        }
    });
    (ours, ended)
}

/// Run `command`, or a shell, in a toolbox that is open for `seconds`. Returns
/// what it exited with.
pub async fn toolbox(
    conn: &Conn,
    ctx: &Context,
    image: Option<String>,
    seconds: u64,
    command: Vec<String>,
) -> anyhow::Result<u8> {
    if let Some(i) = &image {
        // The host says which digest a tag has, and its own image is signed.
        // For any other, only the person asking can know.
        let name: Reference = i.parse().with_context(|| format!("image {i}"))?;
        ensure!(
            name.digest.is_some(),
            "name the image with its digest, as {i}@sha256:..."
        );
    }
    let (host, u) = hostname_and_updates(conn, false).await?;
    let mut c = client(conn).await?;
    let image = c
        .toolbox_image(ToolboxImageRequest {
            image: image.unwrap_or_default(),
        })
        .await
        .map_err(status)?
        .into_inner()
        .image;

    let (to, input) = mpsc::channel(16);
    to.send(ToolboxInput {
        part: Some(toolbox_input::Part::Open(OpenToolbox {
            approval: Some(signed(
                ctx,
                &host,
                approval::toolbox_digest(&image, seconds, &u.boot_id),
            )?),
            image,
            seconds,
        })),
    })
    .await?;
    let mut output = c
        .toolbox(ReceiverStream::new(input))
        .await
        .map_err(status)?
        .into_inner();
    // It says what it's doing until it's open, and then nothing until we do.
    loop {
        match output.message().await.map_err(status)? {
            Some(ToolboxOutput {
                part: Some(toolbox_output::Part::Status(s)),
            }) if !s.is_empty() => eprintln!("{host}'s toolbox: {s}"),
            Some(ToolboxOutput {
                part: Some(toolbox_output::Part::Status(_)),
            }) => break,
            _ => bail!("the toolbox closed"),
        }
    }

    let (stream, ended) = connection(to, output);
    let read =
        |p: &std::path::Path| std::fs::read(p).with_context(|| format!("read {}", p.display()));
    let tls = nook_toolbox::connect(stream, &read(&ctx.cert)?, &read(&ctx.key)?)
        .await
        .context("connect to the toolbox")?;
    let (mut from, mut to) = split(tls);
    let interactive = stdin().is_terminal() && stdout().is_terminal();
    let mut last = interactive.then(|| {
        size().unwrap_or(Size {
            columns: 80,
            rows: 24,
        })
    });
    Frame::Start(Start {
        command,
        terminal: last,
        term: std::env::var("TERM").unwrap_or_else(|_| "xterm-256color".into()),
    })
    .send(&mut to)
    .await?;
    let raw = interactive.then(Raw::new).transpose()?;

    let (typed, mut frames) = mpsc::channel(4);
    // Nothing can stop a read of the terminal, so it must not be waited for.
    std::thread::spawn(move || {
        let mut buffer = vec![0; MAX];
        loop {
            let frame = match stdin().read(&mut buffer) {
                Ok(n @ 1..) => Frame::Input(buffer[..n].to_vec()),
                _ => Frame::End,
            };
            if typed.blocking_send(frame.clone()).is_err() || frame == Frame::End {
                return;
            }
        }
    });
    let send = async {
        let mut check = tokio::time::interval(RESIZE_CHECK);
        loop {
            let frame = tokio::select! {
                Some(f) = frames.recv() => f,
                _ = check.tick() => match size() {
                    Some(now) if interactive && last != Some(now) => {
                        last = Some(now);
                        Frame::Resize(now)
                    }
                    _ => continue,
                },
            };
            if frame.send(&mut to).await.is_err() {
                // Why comes from the other direction.
                std::future::pending::<()>().await;
            }
        }
    };
    let show = async {
        loop {
            match Frame::receive(&mut from).await? {
                Some(Frame::Output(d)) => {
                    stdout().write_all(&d)?;
                    stdout().flush()?;
                }
                Some(Frame::Error(d)) => stderr().write_all(&d)?,
                Some(Frame::Exit(code)) => return anyhow::Ok(Some(code)),
                _ => return Ok(None),
            }
        }
    };
    let shown = tokio::select! {
        shown = show => shown,
        () = send => unreachable!("it only ends with the other"),
    };
    drop(raw);
    match shown {
        Ok(Some(code)) => Ok(code),
        other => {
            drop((from, to));
            if let Ok(Some(e)) = ended.await {
                return Err(status(e));
            }
            other?;
            bail!("lost the connection to the toolbox")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_have_a_unit_and_an_end() {
        assert_eq!(limit("90m"), Ok(5400));
        assert_eq!(limit("12h"), Ok(43200));
        assert_eq!(limit("30s"), Ok(30));
        for bad in ["", "h", "0m", "13h", "90", "1d", "-1h", "1é"] {
            assert!(limit(bad).is_err(), "{bad}");
        }
    }
}
