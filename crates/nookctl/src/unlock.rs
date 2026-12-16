//! `nookctl unlock`: give the host the key of an encrypted dataset, which it
//! keeps only in memory.

use std::fs;
use std::io::{IsTerminal, Read, stdin};
use std::path::PathBuf;

use anyhow::Context as _;
use nook_api::pki::approval;
use nook_api::v1alpha1::UnlockRequest;

use crate::context::Context;
use crate::upgrade::{hostname_and_updates, signed};
use crate::{Conn, client, status};

pub async fn unlock(
    conn: &Conn,
    ctx: &Context,
    dataset: String,
    key_file: Option<PathBuf>,
) -> anyhow::Result<()> {
    let (host, u) = hostname_and_updates(conn, false).await?;
    let key = match key_file {
        Some(f) => fs::read(&f).with_context(|| format!("read {}", f.display()))?,
        None if stdin().is_terminal() => {
            rpassword::prompt_password(format!("Passphrase of {dataset}: "))?.into_bytes()
        }
        None => {
            let mut key = Vec::new();
            stdin().read_to_end(&mut key)?;
            key
        }
    };
    client(conn)
        .await?
        .unlock(UnlockRequest {
            approval: Some(signed(
                ctx,
                &host,
                approval::unlock_digest(&dataset, &u.boot_id),
            )?),
            dataset: dataset.clone(),
            key,
        })
        .await
        .map_err(status)?;
    println!("Unlocked {dataset} on {host}.");
    Ok(())
}
