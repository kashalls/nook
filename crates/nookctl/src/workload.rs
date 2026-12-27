//! `nookctl workloads` and `workload`: what the host's containers are doing,
//! and starting, stopping and reading them. Each change is signed for the
//! host's current boot.

use nook_api::pki::approval;
use nook_api::v1alpha1::{
    ActOnWorkloadRequest, PlanRollbackRequest, RollBackRequest, VersionRequest, Workload,
    WorkloadAction, WorkloadLogsRequest, WorkloadsRequest,
};
use nook_plan::Step;

use crate::context::Context;
use crate::output::{dash, table};
use crate::upgrade::signed;
use crate::{Conn, client, read_plan, review, status};

pub fn render(workloads: &[Workload]) -> String {
    if workloads.is_empty() {
        return "no workloads\n".into();
    }
    let rows: Vec<_> = workloads
        .iter()
        .map(|w| {
            let since = if w.since == 0 {
                String::new()
            } else {
                nook_api::events::utc(w.since)
            };
            // Enough to tell images apart; the whole digest is in the config's plan.
            let digest = w.digest.trim_start_matches("sha256:").chars().take(12);
            vec![
                w.name.clone(),
                w.state.clone(),
                dash(&since),
                w.restarts.to_string(),
                w.image.clone(),
                digest.collect(),
            ]
        })
        .collect();
    table(
        &["NAME", "STATE", "SINCE", "RESTARTS", "IMAGE", "DIGEST"],
        &rows,
    )
}

pub async fn list(conn: &Conn) -> anyhow::Result<()> {
    let r = client(conn)
        .await?
        .workloads(WorkloadsRequest {})
        .await
        .map_err(status)?
        .into_inner();
    out!("{}", render(&r.workloads));
    Ok(())
}

pub async fn act(
    conn: &Conn,
    ctx: &Context,
    name: String,
    action: WorkloadAction,
) -> anyhow::Result<()> {
    let (verb, doing) = match action {
        WorkloadAction::Start => ("start", "Starting"),
        WorkloadAction::Stop => ("stop", "Stopping"),
        WorkloadAction::Restart => ("restart", "Restarting"),
        WorkloadAction::Unspecified => unreachable!("every command names an action"),
    };
    let mut c = client(conn).await?;
    let host = c
        .version(VersionRequest {})
        .await
        .map_err(status)?
        .into_inner()
        .hostname;
    let boot_id = c
        .workloads(WorkloadsRequest {})
        .await
        .map_err(status)?
        .into_inner()
        .boot_id;
    let approval = signed(ctx, &host, approval::workload_digest(verb, &name, &boot_id))?;
    c.act_on_workload(ActOnWorkloadRequest {
        name: name.clone(),
        action: action.into(),
        approval: Some(approval),
    })
    .await
    .map_err(status)?;
    outln!("{doing} {name} on {host}. nookctl workloads shows how it goes.");
    Ok(())
}

/// Undo the last update of `name`, or return what to exit with.
pub async fn roll_back(
    conn: &Conn,
    ctx: &Context,
    name: String,
    approve: Option<String>,
) -> anyhow::Result<Option<u8>> {
    let mut c = client(conn).await?;
    let host = c
        .version(VersionRequest {})
        .await
        .map_err(status)?
        .into_inner()
        .hostname;
    let r = c
        .plan_rollback(PlanRollbackRequest { name: name.clone() })
        .await
        .map_err(status)?
        .into_inner();
    let plan = read_plan(&r.plan_json)?;
    let command = format!("nookctl workload rollback {name}");
    if let Some(code) = review(&plan, approve, &command)? {
        return Ok(Some(code));
    }
    outln!("\nDownloading the earlier image; {name} runs until it is ready.");
    c.roll_back(RollBackRequest {
        name: name.clone(),
        approval: Some(signed(ctx, &host, plan.digest())?),
    })
    .await
    .map_err(status)?;
    outln!("Starting {name} as it was before its last update.");
    if let Some(Step::RollBackWorkload { to, .. }) = plan.steps.first() {
        outln!(
            "The config still has the newer image, so applying it updates {name} again. To stay, set:\n  image: {}",
            pinned(&to.workload.image, &to.digest.to_string())
        );
    }
    Ok(None)
}

/// `image` with `digest` in the place of any it has.
fn pinned(image: &str, digest: &str) -> String {
    format!("{}@{digest}", image.split('@').next().unwrap_or(image))
}

pub async fn logs(conn: &Conn, name: String, lines: u32, follow: bool) -> anyhow::Result<()> {
    let mut stream = client(conn)
        .await?
        .workload_logs(WorkloadLogsRequest {
            name,
            lines,
            follow,
        })
        .await
        .map_err(status)?
        .into_inner();
    while let Some(l) = stream.message().await.map_err(status)? {
        // Following has no end of its own.
        if !outln!(
            "{}  {}",
            nook_api::events::utc(l.time / 1_000_000),
            printable(&l.message)
        ) {
            break;
        }
    }
    Ok(())
}

/// Containers write their own logs, so nothing in them may control the terminal.
fn printable(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_control() && c != '\t' {
                '\u{fffd}'
            } else {
                c
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workloads_are_listed_with_their_state() {
        assert_eq!(render(&[]), "no workloads\n");
        let w = Workload {
            name: "web".into(),
            image: "ghcr.io/a/b:1".into(),
            digest: format!("sha256:{}", "ab".repeat(32)),
            state: "downloading".into(),
            since: 0,
            restarts: 2,
        };
        assert_eq!(
            render(&[w]),
            "NAME  STATE        SINCE  RESTARTS  IMAGE          DIGEST\n\
             web   downloading  -      2         ghcr.io/a/b:1  abababababab\n"
        );
    }

    #[test]
    fn logs_cant_control_the_terminal() {
        assert_eq!(printable("a\tb\x1b[2J\r"), "a\tb\u{fffd}[2J\u{fffd}");
    }
}
