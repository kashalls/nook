//! `nookctl updates`, `upgrade` and `reboot`: moving a host to another Nook OS
//! version. Each change is signed for the host's current boot.

use std::fs;
use std::time::{Duration, Instant};

use anyhow::{Context as _, bail};
use nook_api::pki::approval;
use nook_api::v1alpha1::{
    self, RebootRequest, UpdatesRequest, UpdatesResponse, UpgradeRequest, VersionRequest,
};

use crate::context::Context;
use crate::{Conn, client, status};

const INSTALL_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const REBOOT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const POLL: Duration = Duration::from_secs(3);

pub fn signed(ctx: &Context, host: &str, digest: String) -> anyhow::Result<v1alpha1::Approval> {
    let key =
        fs::read_to_string(&ctx.key).with_context(|| format!("read {}", ctx.key.display()))?;
    let not_after = approval::deadline(approval::LIFETIME);
    Ok(v1alpha1::Approval {
        signature: approval::sign(&key, &digest, host, not_after)?,
        digest,
        host: host.into(),
        not_after,
    })
}

/// The host's name and versions, and with `check`, what the update server offers.
pub async fn hostname_and_updates(
    conn: &Conn,
    check: bool,
) -> anyhow::Result<(String, UpdatesResponse)> {
    let mut c = client(conn).await?;
    let host = c
        .version(VersionRequest {})
        .await
        .map_err(status)?
        .into_inner()
        .hostname;
    let u = c
        .updates(UpdatesRequest { offline: !check })
        .await
        .map_err(status)?
        .into_inner();
    Ok((host, u))
}

pub fn render(u: &UpdatesResponse) -> String {
    let mut out = format!("running:   {}\n", u.running);
    let installed: Vec<&str> = u
        .installed
        .iter()
        .map(String::as_str)
        .filter(|v| *v != u.running)
        .collect();
    if !installed.is_empty() {
        out += &format!(
            "installed: {} (runs after a reboot)\n",
            installed.join(", ")
        );
    }
    out += &format!(
        "available: {}\n",
        if u.available.is_empty() {
            "none"
        } else {
            &u.available
        }
    );
    if !u.upgrade_version.is_empty() {
        out += &format!("upgrade:   {} {}\n", u.upgrade_version, u.upgrade_state);
    }
    out
}

pub async fn updates(conn: &Conn) -> anyhow::Result<()> {
    let (_, u) = hostname_and_updates(conn, true).await?;
    print!("{}", render(&u));
    Ok(())
}

pub async fn reboot(conn: &Conn, ctx: &Context, maintenance: bool) -> anyhow::Result<()> {
    let (host, u) = hostname_and_updates(conn, false).await?;
    request_reboot(conn, ctx, &host, &u.boot_id, maintenance).await?;
    if maintenance {
        println!("{host} is rebooting into maintenance mode. `nookctl reboot` ends it.");
    } else {
        println!("{host} is rebooting.");
    }
    Ok(())
}

async fn request_reboot(
    conn: &Conn,
    ctx: &Context,
    host: &str,
    boot_id: &str,
    maintenance: bool,
) -> anyhow::Result<()> {
    let approval = signed(ctx, host, approval::reboot_digest(maintenance, boot_id))?;
    client(conn)
        .await?
        .reboot(RebootRequest {
            approval: Some(approval),
            maintenance,
        })
        .await
        .map_err(status)?;
    Ok(())
}

/// Install `to`, or the newest version offered, and with `reboot` boot into it.
pub async fn upgrade(
    conn: &Conn,
    ctx: &Context,
    to: Option<String>,
    reboot: bool,
) -> anyhow::Result<()> {
    let (host, u) = hostname_and_updates(conn, to.is_none()).await?;
    let target = match to.or_else(|| Some(u.available.clone()).filter(|v| !v.is_empty())) {
        Some(t) => t,
        None => {
            println!("{host} runs {} and nothing newer is offered.", u.running);
            return Ok(());
        }
    };
    if target == u.running {
        println!("{host} already runs {target}.");
        return Ok(());
    }

    if u.installed.contains(&target) {
        println!("{target} is already installed.");
    } else {
        let approval = signed(ctx, &host, approval::upgrade_digest(&target, &u.boot_id))?;
        client(conn)
            .await?
            .upgrade(UpgradeRequest {
                version: target.clone(),
                approval: Some(approval),
            })
            .await
            .map_err(status)?;
        println!("Installing {target} on {host}...");
        let start = Instant::now();
        loop {
            tokio::time::sleep(POLL).await;
            let (_, now) = hostname_and_updates(conn, false).await?;
            if now.upgrade_version == target {
                match now.upgrade_state.as_str() {
                    "done" => break,
                    "failed" => bail!(
                        "installing {target} failed; nook-update@{target}.service on the host has the details"
                    ),
                    _ => {}
                }
            }
            if start.elapsed() > INSTALL_TIMEOUT {
                bail!(
                    "{target} still isn't installed after {} minutes",
                    INSTALL_TIMEOUT.as_secs() / 60
                );
            }
        }
        println!("Installed {target}.");
    }

    if !reboot {
        println!("It runs after a reboot: nookctl reboot, or nookctl upgrade --reboot.");
        return Ok(());
    }
    request_reboot(conn, ctx, &host, &u.boot_id, false).await?;
    println!("Rebooting {host} into {target}...");
    // Wait for the old boot to go away before taking an answer as the new one.
    let start = Instant::now();
    loop {
        tokio::time::sleep(POLL).await;
        if let Ok((_, now)) = hostname_and_updates(conn, false).await
            && now.boot_id != u.boot_id
        {
            if now.running == target {
                println!("{host} is running {target}.");
                return Ok(());
            }
            bail!(
                "{host} came back running {}: {target} failed its trial boot and was rolled back",
                now.running
            );
        }
        if start.elapsed() > REBOOT_TIMEOUT {
            bail!(
                "{host} didn't come back within {} minutes",
                REBOOT_TIMEOUT.as_secs() / 60
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn updates_read_plainly() {
        let u = UpdatesResponse {
            running: "0.1.0".into(),
            available: "0.3.0".into(),
            installed: vec!["0.2.0".into(), "0.1.0".into()],
            upgrade_version: "0.2.0".into(),
            upgrade_state: "done".into(),
            ..Default::default()
        };
        assert_eq!(
            render(&u),
            "running:   0.1.0\ninstalled: 0.2.0 (runs after a reboot)\navailable: 0.3.0\nupgrade:   0.2.0 done\n"
        );
        let idle = UpdatesResponse {
            running: "0.1.0".into(),
            installed: vec!["0.1.0".into()],
            ..Default::default()
        };
        assert_eq!(render(&idle), "running:   0.1.0\navailable: none\n");
    }
}
