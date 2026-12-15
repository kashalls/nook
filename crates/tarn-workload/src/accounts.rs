//! The accounts of a container that acts as the host's users.

use std::collections::BTreeMap;

use tarn_config::{Account, Group, Passwords};

/// The users' groups, each once.
pub fn groups(users: &[Account]) -> Vec<&Group> {
    let by_gid: BTreeMap<u32, &Group> = users
        .iter()
        .flat_map(|u| &u.groups)
        .map(|g| (g.gid, g))
        .collect();
    by_gid.into_values().collect()
}

/// `ours`, then the lines of `image` with neither a name nor an ID of ours.
/// Both files have the ID in the third field.
fn merge(ours: Vec<(&str, u32, String)>, image: &str) -> String {
    let kept = image.lines().filter(|line| {
        let fields: Vec<_> = line.split(':').collect();
        let id = fields.get(2).and_then(|i| i.parse::<u32>().ok());
        !ours
            .iter()
            .any(|(name, ours, _)| fields[0] == *name || id == Some(*ours))
    });
    ours.iter()
        .map(|(_, _, line)| &line[..])
        .chain(kept)
        .flat_map(|line| [line, "\n"])
        .collect()
}

/// `/etc/passwd`, from the image's.
pub fn passwd(users: &[Account], image: &str) -> String {
    let ours = users.iter().map(|u| {
        let line = format!(
            "{}:x:{}:{}::/:/sbin/nologin",
            u.name, u.uid, u.groups[0].gid
        );
        (&u.name[..], u.uid, line)
    });
    merge(ours.collect(), image)
}

/// `/etc/group`, from the image's.
pub fn group(users: &[Account], image: &str) -> String {
    let ours = groups(users).into_iter().map(|g| {
        let members: Vec<_> = users
            .iter()
            .filter(|u| u.groups.contains(g))
            .map(|u| &u.name[..])
            .collect();
        (
            &g.name[..],
            g.gid,
            format!("{}:x:{}:{}", g.name, g.gid, members.join(",")),
        )
    });
    merge(ours.collect(), image)
}

/// Samba's `smbpasswd` file, with the users that have a password.
pub fn smbpasswd(users: &[Account], passwords: &Passwords) -> String {
    users
        .iter()
        .filter_map(|u| Some((u, passwords.get(&u.name)?)))
        .map(|(u, p)| {
            format!(
                "{}:{}:{}:{}:[U          ]:LCT-{:08X}:\n",
                u.name,
                u.uid,
                "X".repeat(32),
                p.nt_hash.to_uppercase(),
                p.set_at
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hosts_accounts_replace_the_images() {
        let group_of = |name: &str, gid| Group {
            name: name.into(),
            gid,
        };
        let (media, staff) = (group_of("media", 2000), group_of("staff", 2100));
        let account = |name: &str, uid, groups: &[&Group]| Account {
            name: name.into(),
            uid,
            groups: groups.iter().copied().cloned().collect(),
        };
        let users = [
            account("alice", 2001, &[&media, &staff]),
            account("bob", 2002, &[&staff]),
        ];
        let image = "root:x:0:0:root:/root:/bin/sh\nalice:x:5:5::/:\nold:x:2002:5::/:\n\nodd\napp:x:20:20::/:";
        assert_eq!(
            passwd(&users, image),
            "alice:x:2001:2000::/:/sbin/nologin\nbob:x:2002:2100::/:/sbin/nologin\n\
             root:x:0:0:root:/root:/bin/sh\n\nodd\napp:x:20:20::/:\n"
        );
        assert_eq!(
            group(&users, "root:x:0:\nstaff:x:50:app\nx:x:2000:app\n"),
            "media:x:2000:alice\nstaff:x:2100:alice,bob\nroot:x:0:\n"
        );
        let password = |hash: &str| tarn_config::Password {
            nt_hash: hash.repeat(16),
            set_at: 0x6553_f100,
        };
        let passwords = Passwords::from([
            ("alice".into(), password("ab")),
            ("carol".into(), password("cd")),
        ]);
        assert_eq!(
            smbpasswd(&users, &passwords),
            format!(
                "alice:2001:{}:{}:[U          ]:LCT-6553F100:\n",
                "X".repeat(32),
                "AB".repeat(16)
            )
        );
    }
}
