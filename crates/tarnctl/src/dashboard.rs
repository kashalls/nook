//! `tarnctl dashboard`: a live view of one host, refreshed by polling the API.
//!
//! Until the host has an event stream, the change log is what this client
//! notices between two polls, so anything that comes and goes within one
//! interval is missed.

use std::time::{Duration, SystemTime};

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind};
use tarn_api::TarnClient;
use tarn_api::v1alpha1::{DisksRequest, PoolsRequest, SystemRequest, VersionRequest};
use tarn_dash::{Dashboard, Snapshot, draw_remote};
use tokio::sync::mpsc;
use tonic::transport::Channel;

async fn fetch(c: &mut TarnClient<Channel>) -> Result<Snapshot, String> {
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
    Ok(Snapshot {
        host,
        system,
        pools: pools.pools,
        importable: pools.importable,
        disks: disks.disks,
    })
}

/// Run until the user quits.
pub async fn run(
    mut client: TarnClient<Channel>,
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
                Some(key) = keys.recv() => match key {
                    KeyCode::Char('q') | KeyCode::Esc => break,
                    KeyCode::Up | KeyCode::Char('k') => dash.select(-1),
                    KeyCode::Down | KeyCode::Char('j') => dash.select(1),
                    KeyCode::Char('r') => tick.reset_immediately(),
                    _ => {}
                },
            }
        }
        anyhow::Ok(())
    }
    .await;
    ratatui::restore();
    result
}
