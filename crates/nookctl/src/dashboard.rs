//! `nookctl dashboard`: a live view of one host, refreshed by polling the API.
//!
//! The change log comes from the host's event stream. A host too old to have
//! one gets what this client notices between two polls instead, which misses
//! anything that comes and goes within one interval.

use std::time::{Duration, SystemTime};

use nook_api::NookClient;
use nook_api::v1alpha1::{
    DisksRequest, Event as HostEvent, EventsRequest, PoolsRequest, SystemRequest, VersionRequest,
    WorkloadsRequest,
};
use nook_dash::{Dashboard, Snapshot, draw_remote};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind};
use tokio::sync::mpsc;
use tonic::transport::Channel;

async fn fetch(c: &mut NookClient<Channel>) -> Result<Snapshot, String> {
    let msg = |s: tonic::Status| s.message().to_string();
    let host = c
        .version(VersionRequest {})
        .await
        .map_err(msg)?
        .into_inner();
    let system = match c.system(SystemRequest {}).await {
        Ok(r) => Some(r.into_inner()),
        Err(s) if s.code() == tonic::Code::Unimplemented => None,
        Err(s) => return Err(msg(s)),
    };
    let pools = c.pools(PoolsRequest {}).await.map_err(msg)?.into_inner();
    let disks = c.disks(DisksRequest {}).await.map_err(msg)?.into_inner();
    let workloads = match c.workloads(WorkloadsRequest {}).await {
        Ok(r) => r.into_inner().workloads,
        Err(s) if s.code() == tonic::Code::Unimplemented => Vec::new(),
        Err(s) => return Err(msg(s)),
    };
    Ok(Snapshot {
        host,
        system,
        pools: pools.pools,
        importable: pools.importable,
        disks: disks.disks,
        empty_bays: disks.empty_bays,
        workloads,
    })
}

/// Send the host's events to `tx`, reconnecting after `retry` whenever the
/// stream ends. Returns at once if the host has no event stream.
async fn follow(mut c: NookClient<Channel>, tx: mpsc::UnboundedSender<HostEvent>, retry: Duration) {
    let mut after = 0;
    loop {
        match c
            .events(EventsRequest {
                after,
                follow: true,
            })
            .await
        {
            Ok(r) => {
                let mut stream = r.into_inner();
                while let Ok(Some(e)) = stream.message().await {
                    after = e.seq;
                    if tx.send(e).is_err() {
                        return;
                    }
                }
            }
            Err(s) if s.code() == tonic::Code::Unimplemented => return,
            Err(_) => {}
        }
        tokio::time::sleep(retry).await;
    }
}

/// Run until the user quits.
pub async fn run(
    mut client: NookClient<Channel>,
    endpoint: String,
    interval: Duration,
) -> anyhow::Result<()> {
    let (keys_tx, mut keys) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        while let Ok(ev) = event::read() {
            let code = match ev {
                Event::Key(k) if k.kind == KeyEventKind::Press => k.code,
                Event::Resize(..) => KeyCode::Null,
                _ => continue,
            };
            if keys_tx.send(code).is_err() {
                break;
            }
        }
    });

    let (events_tx, mut events) = mpsc::unbounded_channel();
    let follower = tokio::spawn(follow(client.clone(), events_tx, interval));

    let mut terminal = ratatui::init();
    let result = async {
        let mut dash = Dashboard::new();
        let mut tick = tokio::time::interval(interval);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let limit = interval.max(Duration::from_secs(5));
        loop {
            terminal.draw(|f| draw_remote(f, &dash, &endpoint, interval))?;
            tokio::select! {
                _ = tick.tick() => {
                    let r = match tokio::time::timeout(limit, fetch(&mut client)).await {
                        Ok(r) => r,
                        Err(_) => Err(format!("no answer within {}s", limit.as_secs())),
                    };
                    dash.update(r, SystemTime::now());
                }
                Some(e) = events.recv() => dash.event(&e),
                Some(key) = keys.recv() => match key {
                    KeyCode::Char('q') | KeyCode::Esc => break,
                    KeyCode::Up | KeyCode::Char('k') => dash.select(-1),
                    KeyCode::Down | KeyCode::Char('j') => dash.select(1),
                    KeyCode::Char('l') => dash.toggle_layout(),
                    KeyCode::Char('r') => tick.reset_immediately(),
                    _ => {}
                },
            }
        }
        anyhow::Ok(())
    }
    .await;
    ratatui::restore();
    follower.abort();
    result
}
