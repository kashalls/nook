use std::time::Duration;

use aws_lc_rs::{constant_time, digest};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use tokio::sync::Mutex;

const SHORTEST: usize = 12;
/// How long a wrong password holds up the next wrong one.
const PAUSE: Duration = Duration::from_millis(500);

pub struct Password {
    hash: digest::Digest,
    wrong: Mutex<()>,
}

fn hash(password: &[u8]) -> digest::Digest {
    digest::digest(&digest::SHA256, password)
}

impl Password {
    /// `None` if it is too short to be safe.
    pub fn new(password: &str) -> Option<Self> {
        (password.chars().count() >= SHORTEST).then(|| Self {
            hash: hash(password.as_bytes()),
            wrong: Mutex::new(()),
        })
    }

    /// Whether the `Authorization` header `given` has it. Wrong ones wait for
    /// each other, so that nobody can try many.
    pub async fn matches(&self, given: Option<&[u8]>) -> bool {
        // A browser's first request has none, and isn't a try.
        let Some(given) = given.and_then(|g| g.strip_prefix(b"Basic ")) else {
            return false;
        };
        let pair = BASE64_STANDARD.decode(given).unwrap_or_default();
        let password = pair
            .iter()
            .position(|b| *b == b':')
            .map_or(&[][..], |i| &pair[i + 1..]);
        let same =
            constant_time::verify_slices_are_equal(hash(password).as_ref(), self.hash.as_ref());
        if same.is_ok() {
            return true;
        }
        let _turn = self.wrong.lock().await;
        tokio::time::sleep(PAUSE).await;
        tracing::warn!("a wrong password was given");
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn takes_only_the_password_under_any_name() {
        assert!(Password::new("too short").is_none());
        let p = Password::new("correct horse:battery").unwrap();
        let basic = |s: &str| format!("Basic {}", BASE64_STANDARD.encode(s)).into_bytes();
        for (given, right) in [
            (Some(basic("me:correct horse:battery")), true),
            (Some(basic(":correct horse:battery")), true),
            (Some(basic("correct horse:battery")), false),
            (Some(basic("me:")), false),
            (Some(b"Bearer x".to_vec()), false),
            (None, false),
        ] {
            assert_eq!(p.matches(given.as_deref()).await, right, "{given:?}");
        }
    }
}
