use std::fmt;

use serde::de::value::MapAccessDeserializer;
use serde::de::{Error, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

use super::PublicKey;

/// Who must have signed an image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum SignedBy {
    Key(PublicKey),
    Github(GithubWorkflow),
}

/// The workflows of a repository on GitHub, which sign as themselves, with no
/// key to keep.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GithubWorkflow {
    /// `OWNER/REPOSITORY`.
    pub github: String,
    /// The file in `.github/workflows` that signs. Any of them if not set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
}

impl GithubWorkflow {
    pub(crate) fn check(&self) -> Result<(), &'static str> {
        let name = |s: &str| {
            !matches!(s, "" | "." | "..")
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        };
        if !self
            .github
            .split_once('/')
            .is_some_and(|(owner, repo)| name(owner) && name(repo))
        {
            return Err("github must be OWNER/REPOSITORY");
        }
        if self
            .workflow
            .as_ref()
            .is_some_and(|w| !name(w) || !(w.ends_with(".yaml") || w.ends_with(".yml")))
        {
            return Err("workflow must be the name of a file in .github/workflows");
        }
        Ok(())
    }

    /// Whether `identity`, from a certificate for a workflow's run, is one of
    /// these. Runs for pull requests aren't: anyone's code may be in them.
    pub fn is(&self, identity: &str) -> bool {
        let Some((repo, run)) = identity
            .strip_prefix("https://github.com/")
            .and_then(|s| s.split_once("/.github/workflows/"))
        else {
            return false;
        };
        let Some((file, git_ref)) = run.split_once('@') else {
            return false;
        };
        // GitHub doesn't tell names apart by case, and gives them in the owner's.
        repo.eq_ignore_ascii_case(&self.github)
            && self.workflow.as_ref().is_none_or(|w| w == file)
            && (git_ref.starts_with("refs/heads/") || git_ref.starts_with("refs/tags/"))
    }
}

impl fmt::Display for SignedBy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Key(key) => write!(f, "the key {}", key.fingerprint()),
            Self::Github(GithubWorkflow { github, workflow }) => match workflow {
                Some(w) => write!(f, "{w} of {github} on GitHub"),
                None => write!(f, "a workflow of {github} on GitHub"),
            },
        }
    }
}

impl<'de> Deserialize<'de> for SignedBy {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Either;
        impl<'de> Visitor<'de> for Either {
            type Value = SignedBy;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "a public key in PEM or a repository on GitHub")
            }

            fn visit_str<E: Error>(self, s: &str) -> Result<SignedBy, E> {
                s.parse().map(SignedBy::Key).map_err(E::custom)
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<SignedBy, M::Error> {
                let w = GithubWorkflow::deserialize(MapAccessDeserializer::new(map))?;
                w.check().map_err(M::Error::custom)?;
                Ok(SignedBy::Github(w))
            }
        }
        d.deserialize_any(Either)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(yaml: &str) -> Result<SignedBy, String> {
        serde_yaml_ng::from_str(yaml).map_err(|e| e.to_string())
    }

    #[test]
    fn a_signer_is_a_key_or_a_repository() {
        for bad in [
            "nonsense",
            "{ github: kashalls }",
            "{ github: a/b/c }",
            "{ github: 'a/..' }",
            "{ github: 'https://github.com/a/b' }",
            "{ github: a/b, workflow: ../x.yaml }",
            "{ github: a/b, workflow: x }",
            "{ github: a/b, branch: main }",
            "{ workflow: x.yaml }",
        ] {
            assert!(read(bad).is_err(), "{bad}");
        }
        let one = read("{ github: a/b, workflow: x.yaml }").unwrap();
        let json = serde_yaml_ng::to_string(&one).unwrap();
        assert_eq!(read(&json).unwrap(), one);
        assert_eq!(one.to_string(), "x.yaml of a/b on GitHub");
    }

    #[test]
    fn only_the_repositorys_own_branches_and_tags_sign_for_it() {
        let Ok(SignedBy::Github(any)) = read("{ github: kashalls/nook }") else {
            panic!()
        };
        let one = GithubWorkflow {
            workflow: Some("samba.yaml".into()),
            ..any.clone()
        };
        let run =
            |repo: &str, rest: &str| format!("https://github.com/{repo}/.github/workflows/{rest}");
        for (identity, by_any, by_one) in [
            (
                run("kashalls/nook", "samba.yaml@refs/heads/main"),
                true,
                true,
            ),
            (run("Kashalls/Nook", "samba.yaml@refs/tags/v1"), true, true),
            (run("kashalls/nook", "ci.yaml@refs/heads/main"), true, false),
            (
                run("kashalls/nook", "samba.yaml@refs/pull/7/merge"),
                false,
                false,
            ),
            (run("kashalls/nook", "samba.yaml"), false, false),
            (
                run("kashalls/nook2", "samba.yaml@refs/heads/main"),
                false,
                false,
            ),
            (
                run("other/nook", "samba.yaml@refs/heads/main"),
                false,
                false,
            ),
            (
                run(
                    "other/x",
                    "samba.yaml@refs/heads/kashalls/nook/.github/workflows/samba.yaml",
                ),
                false,
                false,
            ),
            (
                "https://gitlab.com/kashalls/nook/.github/workflows/samba.yaml@refs/heads/main"
                    .into(),
                false,
                false,
            ),
            ("someone@example.com".into(), false, false),
        ] {
            assert_eq!(
                (any.is(&identity), one.is(&identity)),
                (by_any, by_one),
                "{identity}"
            );
        }
    }
}
