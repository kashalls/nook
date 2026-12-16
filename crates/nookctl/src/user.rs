//! `nookctl users` and `user`: who the config names, and the passwords they
//! log in to file shares with. Only a password's hash reaches the host.

use std::io::{IsTerminal, stdin};

use anyhow::{bail, ensure};
use md4::{Digest, Md4};
use nook_api::pki::approval;
use nook_api::v1alpha1::{SetPasswordRequest, User, UsersRequest, VersionRequest};

use crate::context::Context;
use crate::output::table;
use crate::upgrade::signed;
use crate::{Conn, client, status};

pub fn render(users: &[User]) -> String {
    if users.is_empty() {
        return "no users\n".into();
    }
    let rows: Vec<_> = users
        .iter()
        .map(|u| {
            vec![
                u.name.clone(),
                if u.uid == 0 {
                    "not in the config".into()
                } else {
                    u.uid.to_string()
                },
                match u.password_set {
                    0 => "none".into(),
                    t => format!("set {}", nook_api::events::utc(t)),
                },
            ]
        })
        .collect();
    table(&["NAME", "UID", "PASSWORD"], &rows)
}

pub async fn list(conn: &Conn) -> anyhow::Result<()> {
    let r = client(conn)
        .await?
        .users(UsersRequest {})
        .await
        .map_err(status)?
        .into_inner();
    print!("{}", render(&r.users));
    Ok(())
}

/// What SMB checks a password against: the MD4 of its UTF-16.
fn nt_hash(password: &str) -> String {
    let utf16: Vec<u8> = password.encode_utf16().flat_map(u16::to_le_bytes).collect();
    Md4::digest(&utf16)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn read_password(name: &str) -> anyhow::Result<String> {
    if !stdin().is_terminal() {
        let mut line = String::new();
        stdin().read_line(&mut line)?;
        return Ok(line.trim_end_matches(['\r', '\n']).into());
    }
    let password = rpassword::prompt_password(format!("New password for {name}: "))?;
    if rpassword::prompt_password("Again: ")? != password {
        bail!("the two passwords differ");
    }
    Ok(password)
}

pub async fn password(
    conn: &Conn,
    ctx: &Context,
    name: String,
    remove: bool,
) -> anyhow::Result<()> {
    let mut c = client(conn).await?;
    let host = c
        .version(VersionRequest {})
        .await
        .map_err(status)?
        .into_inner()
        .hostname;
    let known = c.users(UsersRequest {}).await.map_err(status)?.into_inner();
    let hash = if remove {
        String::new()
    } else {
        let found = known.users.iter().any(|u| u.name == name && u.uid != 0);
        ensure!(found, "{host}'s config has no user {name}");
        let password = read_password(&name)?;
        ensure!(!password.is_empty(), "the password is empty");
        nt_hash(&password)
    };
    let digest = approval::password_digest(&name, &hash, &known.boot_id);
    c.set_password(SetPasswordRequest {
        approval: Some(signed(ctx, &host, digest)?),
        name: name.clone(),
        nt_hash: hash,
    })
    .await
    .map_err(status)?;
    let done = if remove { "Removed" } else { "Set" };
    println!("{done} the password of {name} on {host}.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_are_the_ones_smb_uses() {
        // [MS-NLMP] 4.2.2.1.2, NTOWFv1().
        assert_eq!(nt_hash("Password"), "a4f49c406510bdcab6824ee7c30fd852");
    }

    #[test]
    fn users_show_whether_they_can_log_in() {
        assert_eq!(render(&[]), "no users\n");
        let user = |name: &str, uid, password_set| User {
            name: name.into(),
            uid,
            password_set,
        };
        assert_eq!(
            render(&[
                user("alice", 2001, 1_700_000_000),
                user("bob", 2002, 0),
                user("old", 0, 1)
            ]),
            "NAME   UID                PASSWORD\n\
             alice  2001               set 2023-11-14 22:13:20Z\n\
             bob    2002               none\n\
             old    not in the config  set 1970-01-01 00:00:01Z\n"
        );
    }
}
