//! `tarnconfig`: named connection contexts, like a kubeconfig.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, anyhow, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TarnConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(default)]
    pub contexts: BTreeMap<String, Context>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Context {
    pub endpoint: String,
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
}

/// Connection settings from flags; any that are set override the context.
#[derive(Debug, Default)]
pub struct Overrides {
    pub context: Option<String>,
    pub endpoint: Option<String>,
    pub ca: Option<PathBuf>,
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
}

pub fn default_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("tarn")
        .join("tarnconfig.yaml")
}

impl TarnConfig {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        match fs::read_to_string(path) {
            Ok(s) => {
                serde_yaml_ng::from_str(&s).with_context(|| format!("parse {}", path.display()))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        fs::write(path, serde_yaml_ng::to_string(self)?)
            .with_context(|| format!("write {}", path.display()))
    }

    /// Merge flags over the selected context.
    pub fn resolve(&self, o: &Overrides) -> anyhow::Result<Context> {
        let name = o.context.as_ref().or(self.context.as_ref());
        let base = match name {
            Some(n) => Some(
                self.contexts
                    .get(n)
                    .ok_or_else(|| anyhow!("context {n:?} is not in the tarnconfig"))?,
            ),
            None => None,
        };
        let pick =
            |flag: &Option<String>, ctx: Option<&String>, what: &str| -> anyhow::Result<String> {
                flag.clone().or_else(|| ctx.cloned()).ok_or_else(|| {
                    anyhow!("no {what}: pass --{what} or create a context with `tarnctl pki init`")
                })
            };
        let pick_path = |flag: &Option<PathBuf>,
                         ctx: Option<&PathBuf>,
                         what: &str|
         -> anyhow::Result<PathBuf> {
            flag.clone().or_else(|| ctx.cloned()).ok_or_else(|| {
                anyhow!("no {what}: pass --{what} or create a context with `tarnctl pki init`")
            })
        };
        let c = Context {
            endpoint: pick(&o.endpoint, base.map(|b| &b.endpoint), "endpoint")?,
            ca: pick_path(&o.ca, base.map(|b| &b.ca), "ca")?,
            cert: pick_path(&o.cert, base.map(|b| &b.cert), "cert")?,
            key: pick_path(&o.key, base.map(|b| &b.key), "key")?,
        };
        if c.endpoint.is_empty() {
            bail!("the context has no endpoint");
        }
        Ok(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> TarnConfig {
        TarnConfig {
            context: Some("home".into()),
            contexts: [(
                "home".to_string(),
                Context {
                    endpoint: "nas:51000".into(),
                    ca: "ca.pem".into(),
                    cert: "c.pem".into(),
                    key: "k.pem".into(),
                },
            )]
            .into(),
        }
    }

    #[test]
    fn flags_override_context() {
        let c = cfg()
            .resolve(&Overrides {
                endpoint: Some("other:1".into()),
                ..Overrides::default()
            })
            .unwrap();
        assert_eq!(c.endpoint, "other:1");
        assert_eq!(c.ca, PathBuf::from("ca.pem"));
    }

    #[test]
    fn missing_pieces_are_reported() {
        let err = TarnConfig::default()
            .resolve(&Overrides::default())
            .unwrap_err();
        assert!(err.to_string().contains("no endpoint"), "{err}");
        let err = cfg()
            .resolve(&Overrides {
                context: Some("nope".into()),
                ..Overrides::default()
            })
            .unwrap_err();
        assert!(err.to_string().contains("\"nope\""), "{err}");
    }

    #[test]
    fn round_trips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub/tarnconfig.yaml");
        assert_eq!(TarnConfig::load(&p).unwrap(), TarnConfig::default());
        cfg().save(&p).unwrap();
        assert_eq!(TarnConfig::load(&p).unwrap(), cfg());
    }
}
