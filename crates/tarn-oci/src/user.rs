use serde::{Deserialize, Serialize};

use crate::{Error, Result};

/// Who a container's first process runs as.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct User {
    pub uid: u32,
    pub gid: u32,
    /// Further groups, without `gid`.
    pub groups: Vec<u32>,
}

/// An image's own `/etc/passwd` and `/etc/group`, empty if it has none.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Accounts {
    pub(crate) passwd: Vec<u8>,
    pub(crate) group: Vec<u8>,
}

/// The fields of each line that has at least `N`.
fn lines<const N: usize>(file: &[u8]) -> impl Iterator<Item = [&str; N]> {
    file.split(|b| *b == b'\n').filter_map(|line| {
        let mut fields = std::str::from_utf8(line).ok()?.trim_end().split(':');
        let mut out = [""; N];
        for f in &mut out {
            *f = fields.next()?;
        }
        Some(out)
    })
}

impl Accounts {
    /// Look up `user`, `uid`, `user:group` and so on, as `USER` in a Dockerfile
    /// gives them; names are the image's own. Nothing means root.
    pub fn user(&self, spec: &str) -> Result<User> {
        let unknown = |what: &str, name: &str| {
            Error::Invalid(format!("the image has no {what} called {name:?}"))
        };
        let (user, group) = match spec.split_once(':') {
            Some((user, group)) => (user, Some(group).filter(|g| !g.is_empty())),
            None => (spec, None),
        };
        let user = if user.is_empty() { "0" } else { user };
        let number = user.parse().ok();
        let entry = lines(&self.passwd).find_map(|[name, _, uid, gid]| {
            let uid: u32 = uid.parse().ok()?;
            let found = number.map_or(name == user, |n| n == uid);
            found.then_some((name, uid, gid.parse().ok()?))
        });
        let (name, uid, gid) = match (entry, number) {
            (Some((name, uid, gid)), _) => (Some(name), uid, gid),
            (None, Some(uid)) => (None, uid, 0),
            (None, None) => return Err(unknown("user", user)),
        };
        if let Some(group) = group {
            let gid = match group.parse() {
                Ok(gid) => gid,
                Err(_) => lines(&self.group)
                    .find_map(|[name, _, gid]| (name == group).then(|| gid.parse().ok())?)
                    .ok_or_else(|| unknown("group", group))?,
            };
            return Ok(User {
                uid,
                gid,
                groups: vec![],
            });
        }
        let mut groups: Vec<u32> = lines(&self.group)
            .filter(|[_, _, _, members]| name.is_some_and(|n| members.split(',').any(|m| m == n)))
            .filter_map(|[_, _, gid, _]| gid.parse().ok())
            .filter(|g| *g != gid)
            .collect();
        groups.sort_unstable();
        groups.dedup();
        Ok(User { uid, gid, groups })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn users_are_looked_up_in_the_image() {
        let accounts = Accounts {
            passwd: b"root:x:0:0:root:/root:/bin/sh\n# comment\nbad:x:y:z\n\
                app:x:1000:1001::/app:\nnobody:x:65534:65533:nobody:/:/bin/false"
                .to_vec(),
            group: b"root:x:0:\napp:x:1001:app\nvideo:x:44:other,app\nrender:x:107:app\n\
                nogroup:x:65533:\napps:x:9:apple"
                .to_vec(),
        };
        for (spec, uid, gid, groups) in [
            ("", 0, 0, &[][..]),
            ("app", 1000, 1001, &[44, 107]),
            ("1000", 1000, 1001, &[44, 107]),
            ("app:", 1000, 1001, &[44, 107]),
            ("app:video", 1000, 44, &[]),
            ("app:5", 1000, 5, &[]),
            ("nobody:nogroup", 65534, 65533, &[]),
            ("77", 77, 0, &[]),
            ("77:78", 77, 78, &[]),
            (":video", 0, 44, &[]),
        ] {
            let groups = groups.to_vec();
            let want = User { uid, gid, groups };
            assert_eq!(accounts.user(spec).unwrap(), want, "{spec:?}");
        }
        for (spec, why) in [
            ("missing", "no user called \"missing\""),
            ("bad", "no user called \"bad\""),
            ("-1", "no user called \"-1\""),
            ("app:missing", "no group called \"missing\""),
            ("app:4294967296", "no group called"),
        ] {
            let err = accounts.user(spec).unwrap_err().to_string();
            assert!(err.contains(why), "{spec:?}: {err}");
        }
        let none = Accounts::default();
        assert_eq!(none.user("5").unwrap().uid, 5);
        assert!(none.user("app").is_err());
    }
}
