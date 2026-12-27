//! `nookctl iscsi` and `iscsi-secret`: the volumes a host offers over iSCSI, and
//! the secrets that machines use them with.

use std::io::Write as _;

use anyhow::{Context as _, ensure};
use nook_api::pki::{self, approval};
use nook_api::v1alpha1::{IscsiShare, IscsiSharesRequest, SetIscsiSecretRequest, VersionRequest};

use crate::context::Context;
use crate::nvme::set_when;
use crate::output::{deliver, table};
use crate::upgrade::signed;
use crate::{Conn, client, status};

fn render(shares: &[IscsiShare]) -> String {
    if shares.is_empty() {
        return "no volumes shared over iSCSI\n".into();
    }
    let mut rows = Vec::new();
    for s in shares {
        for (n, i) in s.initiators.iter().enumerate() {
            let offered = if s.offered { "yes" } else { "no" };
            let share = if n == 0 {
                [&s.volume, offered, &s.iqn]
            } else {
                [""; 3]
            };
            rows.push(
                (share.map(String::from).into_iter())
                    .chain([i.name.clone(), set_when(i.secret_set)])
                    .collect(),
            );
        }
    }
    table(&["VOLUME", "OFFERED", "IQN", "INITIATOR", "SECRET"], &rows)
}

pub async fn list(conn: &Conn) -> anyhow::Result<()> {
    let mut c = client(conn).await?;
    let r = c.iscsi_shares(IscsiSharesRequest {}).await;
    out!("{}", render(&r.map_err(status)?.into_inner().shares));
    Ok(())
}

fn new_secret() -> anyhow::Result<String> {
    loop {
        let bytes: [u8; 32] = pki::random()?;
        let (first, _) = bytes.split_first_chunk().expect("32 bytes");
        if let Some(secret) = nook_config::iscsi_secret(first) {
            return Ok(secret);
        }
    }
}

pub async fn secret(conn: &Conn, ctx: &Context, name: String, remove: bool) -> anyhow::Result<()> {
    let mut c = client(conn).await?;
    let host = (c.version(VersionRequest {}).await.map_err(status)?)
        .into_inner()
        .hostname;
    let known = (c.iscsi_shares(IscsiSharesRequest {}).await)
        .map_err(status)?
        .into_inner();
    let secret = if remove {
        String::new()
    } else {
        let found = (known.shares.iter())
            .flat_map(|s| &s.initiators)
            .any(|i| i.name == name);
        ensure!(found, "{host}'s config shares no volume with {name}");
        new_secret()?
    };
    let digest = approval::iscsi_secret_digest(&name, &secret, &known.boot_id);
    c.set_iscsi_secret(SetIscsiSecretRequest {
        approval: Some(signed(ctx, &host, digest)?),
        initiator: name.clone(),
        secret: secret.clone(),
    })
    .await
    .map_err(status)?;
    if remove {
        outln!("Removed the secret of {name} on {host}.");
    } else {
        deliver(format_args!("{secret}\n")).with_context(|| {
            format!(
                "the secret of {name} was changed on {host} but couldn't be written out; \
                 repeat your command, with the same options, for a new one"
            )
        })?;
        // Only a notice, so it comes second: stderr may be closed or full.
        let _ = writeln!(
            std::io::stderr(),
            "That is the new secret of {name} on {host}. It is only shown now."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nook_api::v1alpha1::IscsiInitiator;

    #[test]
    fn shares_show_who_can_connect() {
        assert_eq!(render(&[]), "no volumes shared over iSCSI\n");
        let initiator = |name: &str, secret_set| IscsiInitiator {
            name: name.into(),
            secret_set,
        };
        let out = render(&[IscsiShare {
            iqn: "iqn.x:tank:vm".into(),
            volume: "tank/vm".into(),
            offered: true,
            initiators: vec![initiator("iqn.one", 1_700_000_000), initiator("iqn.two", 0)],
        }]);
        let lines: Vec<_> = (out.lines())
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        assert_eq!(
            lines[1],
            "tank/vm yes iqn.x:tank:vm iqn.one set 2023-11-14 22:13:20Z"
        );
        assert_eq!(lines[2], "iqn.two none");
    }
}
