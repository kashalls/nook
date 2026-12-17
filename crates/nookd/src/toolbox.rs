//! Passing on what an admin and the toolbox they opened say to each other.
//! It's encrypted, so nookd can't read it or add to it.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use nook_api::v1alpha1::{ToolboxInput, ToolboxOutput, toolbox_input, toolbox_output};
use nook_host::toolbox::State;
use nook_host::{Host, HostError};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::mpsc::Sender;
use tonic::{Status, Streaming};

/// How often to look whether it is open yet.
const CHECK: Duration = Duration::from_millis(500);

fn status(text: &str) -> ToolboxOutput {
    ToolboxOutput {
        part: Some(toolbox_output::Part::Status(text.into())),
    }
}

/// The connection to the toolbox, once it listens. Until then `to` hears what
/// it is doing. None if nobody is there to hear it any more.
async fn opened(
    host: Arc<dyn Host>,
    socket: &Path,
    to: &Sender<Result<ToolboxOutput, Status>>,
) -> Result<Option<UnixStream>, Status> {
    let mut said = "";
    loop {
        let h = host.clone();
        let state = tokio::task::spawn_blocking(move || h.toolbox())
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .map_err(|e: HostError| Status::unavailable(e.message))?;
        let now = match state {
            State::Closed => return Err(Status::aborted("the toolbox closed")),
            State::Failed(why) => {
                return Err(Status::failed_precondition(format!(
                    "the toolbox didn't open: {why}"
                )));
            }
            State::Downloading => "downloading its image",
            State::Packing => "packing its image",
            State::Starting => "starting it",
            State::Open => match UnixStream::connect(socket).await {
                Ok(c) => return Ok(Some(c)),
                // It isn't listening yet.
                Err(_) => "starting it",
            },
        };
        if now != said {
            said = now;
            if to.send(Ok(status(now))).await.is_err() {
                return Ok(None);
            }
        }
        tokio::select! {
            () = tokio::time::sleep(CHECK) => {}
            () = to.closed() => return Ok(None),
        }
    }
}

pub async fn relay(
    host: Arc<dyn Host>,
    socket: &Path,
    mut from: Streaming<ToolboxInput>,
    to: &Sender<Result<ToolboxOutput, Status>>,
) -> Result<(), Status> {
    let Some(conn) = opened(host, socket, to).await? else {
        return Ok(());
    };
    if to.send(Ok(status(""))).await.is_err() {
        return Ok(());
    }
    let (mut read, mut write) = conn.into_split();
    let input = async {
        while let Some(m) = from.message().await? {
            let Some(toolbox_input::Part::Data(data)) = m.part else {
                return Err(Status::invalid_argument("the toolbox is open already"));
            };
            if write.write_all(&data).await.is_err() {
                // It's gone; the rest of what it said comes first.
                std::future::pending::<()>().await;
            }
        }
        Ok(())
    };
    let output = async {
        let mut buffer = vec![0; 32 << 10];
        while let Ok(n @ 1..) = read.read(&mut buffer).await {
            let part = toolbox_output::Part::Data(buffer[..n].to_vec());
            if to
                .send(Ok(ToolboxOutput { part: Some(part) }))
                .await
                .is_err()
            {
                break;
            }
        }
    };
    tokio::select! {
        r = input => r,
        () = output => Ok(()),
    }
}
