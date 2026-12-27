//! `nookctl nvme` and `nvme-key`: the volumes a host offers over NVMe/TCP, and
//! the keys that machines use them with.

use std::io::Write as _;

use anyhow::{Context as _, ensure};
use nook_api::pki::{self, approval};
use nook_api::v1alpha1::{
    NvmeProvisioner, NvmeShare, NvmeSharesRequest, SetNvmeKeyRequest, VersionRequest,
};

use crate::context::Context;
use crate::output::{deliver, table};
use crate::upgrade::signed;
use crate::{Conn, client, status};

pub fn set_when(unix: u64) -> String {
    match unix {
        0 => "none".into(),
        t => format!("set {}", nook_api::events::utc(t)),
    }
}

pub fn render(shares: &[NvmeShare]) -> String {
    if shares.is_empty() {
        return "no volumes shared over NVMe\n".into();
    }
    let mut rows = Vec::new();
    for s in shares {
        for (i, h) in s.hosts.iter().enumerate() {
            let offered = if s.offered { "yes" } else { "no" };
            let share = if i == 0 {
                [&s.volume, offered, &s.nqn]
            } else {
                [""; 3]
            };
            let key = set_when(h.key_set);
            rows.push(
                (share.map(String::from).into_iter())
                    .chain([h.name.clone(), key])
                    .collect(),
            );
        }
    }
    table(&["VOLUME", "OFFERED", "NQN", "HOST", "KEY"], &rows)
}

fn render_provisioners(all: &[NvmeProvisioner]) -> String {
    let rows: Vec<Vec<String>> = (all.iter())
        .flat_map(|p| p.hosts.iter().map(move |h| (p, h)))
        .map(|(p, h)| vec![p.name.clone(), h.name.clone(), set_when(h.key_set)])
        .collect();
    table(&["PROVISIONER", "HOST", "KEY"], &rows)
}

pub async fn list(conn: &Conn) -> anyhow::Result<()> {
    let mut c = client(conn).await?;
    let r = c.nvme_shares(NvmeSharesRequest {}).await;
    let r = r.map_err(status)?.into_inner();
    out!("{}", render(&r.shares));
    if !r.provisioners.is_empty() {
        out!("\n{}", render_provisioners(&r.provisioners));
    }
    Ok(())
}

pub async fn key(conn: &Conn, ctx: &Context, name: String, remove: bool) -> anyhow::Result<()> {
    let mut c = client(conn).await?;
    let host = (c.version(VersionRequest {}).await.map_err(status)?)
        .into_inner()
        .hostname;
    let known = (c.nvme_shares(NvmeSharesRequest {}).await)
        .map_err(status)?
        .into_inner();
    let key = if remove {
        String::new()
    } else {
        let found = (known.shares.iter())
            .flat_map(|s| &s.hosts)
            .chain(known.provisioners.iter().flat_map(|p| &p.hosts))
            .any(|h| h.name == name);
        ensure!(found, "{host}'s config shares no volume with {name}");
        nook_config::nvme_key(&pki::random()?)
    };
    let digest = approval::nvme_key_digest(&name, &key, &known.boot_id);
    c.set_nvme_key(SetNvmeKeyRequest {
        approval: Some(signed(ctx, &host, digest)?),
        host: name.clone(),
        key: key.clone(),
    })
    .await
    .map_err(status)?;
    if remove {
        outln!("Removed the key of {name} on {host}.");
    } else {
        deliver(format_args!("{key}\n")).with_context(|| {
            format!(
                "the key of {name} was changed on {host} but couldn't be written out; \
                 repeat your command, with the same options, for a new one"
            )
        })?;
        // Only a notice, so it comes second: stderr may be closed or full.
        let _ = writeln!(
            std::io::stderr(),
            "That is the new key of {name} on {host}. It is only shown now."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nook_api::v1alpha1::NvmeHost;

    #[test]
    fn shares_show_who_can_connect() {
        assert_eq!(render(&[]), "no volumes shared over NVMe\n");
        let host = |name: &str, key_set| NvmeHost {
            name: name.into(),
            key_set,
        };
        let out = render(&[NvmeShare {
            nqn: "nqn.x:tank:vm".into(),
            volume: "tank/vm".into(),
            offered: true,
            hosts: vec![host("nqn.one", 1_700_000_000), host("nqn.two", 0)],
        }]);
        let lines: Vec<_> = (out.lines())
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        assert_eq!(
            lines[1],
            "tank/vm yes nqn.x:tank:vm nqn.one set 2023-11-14 22:13:20Z"
        );
        assert_eq!(lines[2], "nqn.two none");
    }
}
