use std::fmt;
use std::str::FromStr;

use super::{Digest, ImageError as Error};

/// `REGISTRY/REPOSITORY[:TAG][@DIGEST]`, with at least one of tag and digest.
/// The registry is always spelled out, so nothing silently means Docker Hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reference {
    pub registry: String,
    pub repository: String,
    pub tag: Option<String>,
    pub digest: Option<Digest>,
}

fn name_part(s: &str) -> bool {
    let edge = |b: Option<u8>| b.is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    edge(s.bytes().next())
        && edge(s.bytes().last())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
}

fn registry_name(s: &str) -> bool {
    let (host, port) = s.split_once(':').map_or((s, None), |(h, p)| (h, Some(p)));
    (host.contains('.') || host == "localhost")
        && host
            .split('.')
            .all(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        && port.is_none_or(|p| p.parse::<u16>().is_ok_and(|n| n != 0))
}

fn tag_name(s: &str) -> bool {
    s.len() <= 128
        && s.bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

impl FromStr for Reference {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Error> {
        let bad = |why| Error::Reference(s.to_string(), why);
        let (name, digest) = match s.split_once('@') {
            Some((n, d)) => (n, Some(d.parse()?)),
            None => (s, None),
        };
        let (registry, rest) = name
            .split_once('/')
            .filter(|(r, _)| registry_name(r))
            .ok_or_else(|| bad("it needs a registry, such as docker.io/ or ghcr.io/"))?;
        let (repository, tag) = match rest.split_once(':') {
            Some((r, t)) => (r, Some(t)),
            None => (rest, None),
        };
        if repository.len() > 255 || !repository.split('/').all(name_part) {
            return Err(bad("the repository name isn't valid"));
        }
        if !tag.is_none_or(tag_name) {
            return Err(bad("the tag isn't valid"));
        }
        if tag.is_none() && digest.is_none() {
            return Err(bad("it needs a tag or a digest"));
        }
        // Docker Hub's own images live under library/.
        let repository = if registry == "docker.io" && !repository.contains('/') {
            format!("library/{repository}")
        } else {
            repository.to_string()
        };
        Ok(Self {
            registry: registry.to_string(),
            repository,
            tag: tag.map(String::from),
            digest,
        })
    }
}

impl fmt::Display for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.registry, self.repository)?;
        if let Some(t) = &self.tag {
            write!(f, ":{t}")?;
        }
        if let Some(d) = &self.digest {
            write!(f, "@{d}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_prints() {
        let d = Digest::of(b"x");
        for (s, want) in [
            ("docker.io/jellyfin/jellyfin:10.11", None),
            ("docker.io/alpine:3", Some("docker.io/library/alpine:3")),
            ("localhost:5000/a/b:c", None),
            (&format!("ghcr.io/a/b@{d}"), None),
            (&format!("ghcr.io/a/b:v1@{d}"), None),
        ] {
            let r: Reference = s.parse().unwrap();
            assert_eq!(r.to_string(), want.unwrap_or(s));
        }
    }

    #[test]
    fn refuses_anything_unclear() {
        for s in [
            "alpine:3",
            "library/alpine:3",
            "ghcr.io/a/b",
            "ghcr.io/a/../b:1",
            "ghcr.io//b:1",
            "ghcr.io/A/b:1",
            "ghcr.io/a/b:",
            "ghcr.io/a/b:1/2",
            "ghcr.io/a/b:1?x=y",
            "ghcr.io/a/b@sha256:00",
            "user@ghcr.io/a/b:1",
            "ghcr.io:0/a/b:1",
            "https://ghcr.io/a/b:1",
            "",
        ] {
            assert!(s.parse::<Reference>().is_err(), "{s}");
        }
    }
}
