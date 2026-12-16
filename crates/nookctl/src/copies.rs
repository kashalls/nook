//! `nookctl copies`: what the host keeps of other hosts' datasets.

use nook_api::v1alpha1::{CopiesRequest, Copy};

use crate::output::{bytes, dash, table};
use crate::{Conn, client, status};

fn state(c: &Copy) -> String {
    match (&c.fetching[..], &c.error[..]) {
        ("", "") => "up to date".into(),
        ("", e) => e.into(),
        (name, _) => format!("fetching {name}, {} so far", bytes(c.fetched_bytes)),
    }
}

pub fn render(copies: &[Copy]) -> String {
    if copies.is_empty() {
        return "no copies\n".into();
    }
    let rows: Vec<_> = copies
        .iter()
        .map(|c| {
            let latest = match c.latest_time {
                0 => String::new(),
                t => nook_api::events::utc(t),
            };
            vec![
                c.pull.clone(),
                c.dataset.clone(),
                c.copy.clone(),
                c.snapshots.to_string(),
                dash(&latest),
                state(c),
            ]
        })
        .collect();
    table(
        &["PULL", "DATASET", "COPY", "SNAPSHOTS", "LATEST", "STATE"],
        &rows,
    )
}

pub async fn list(conn: &Conn) -> anyhow::Result<()> {
    let r = client(conn)
        .await?
        .copies(CopiesRequest {})
        .await
        .map_err(status)?
        .into_inner();
    print!("{}", render(&r.copies));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_how_each_copy_is_doing() {
        let copy = |f: fn(&mut Copy)| {
            let mut c = Copy {
                pull: "home".into(),
                dataset: "tank/a".into(),
                copy: "vault/home/a".into(),
                ..Default::default()
            };
            f(&mut c);
            c
        };
        let out = render(&[
            copy(|c| {
                c.snapshots = 3;
                c.latest_time = 1_797_000_000;
            }),
            copy(|c| {
                c.error = "no route".into();
                c.fetching = "nook-daily-1".into();
                c.fetched_bytes = 3 << 30;
            }),
            copy(|c| c.error = "no route".into()),
        ]);
        let lines: Vec<_> = out.lines().collect();
        assert!(lines[1].contains("3          2026-12-11"), "{out}");
        assert!(lines[1].ends_with("up to date"), "{out}");
        assert!(
            lines[2].ends_with("-                     fetching nook-daily-1, 3.0 GiB so far"),
            "{out}"
        );
        assert!(lines[3].ends_with("no route"), "{out}");
        assert_eq!(render(&[]), "no copies\n");
    }
}
