//! Whether this boot of a host is healthy, for systemd's boot assessment.

use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

use nook_host::Host;

use crate::store::Store;

/// Pools in `config_yaml` (the last applied config, if any) that aren't among
/// `imported`.
pub fn missing_pools(config_yaml: Option<&str>, imported: &[&str]) -> Result<Vec<String>, String> {
    let Some(yaml) = config_yaml else {
        return Ok(Vec::new());
    };
    let cfg = nook_config::Config::from_yaml(yaml)
        .map_err(|e| format!("the last applied config doesn't parse: {e}"))?;
    Ok(cfg
        .storage
        .pools
        .into_iter()
        .map(|p| p.name)
        .filter(|n| !imported.contains(&n.as_str()))
        .collect())
}

/// Everything wrong with this boot right now; empty when it is healthy.
pub fn problems(
    sys_root: &Path,
    api: SocketAddr,
    store: &Store,
    host: &dyn Host,
    maintenance: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    if TcpStream::connect_timeout(&api, Duration::from_secs(2)).is_err() {
        out.push(format!("nookd isn't listening on {api}"));
    }
    out.extend(host_problems(sys_root, store, host, maintenance));
    out
}

/// Everything [`problems`] checks but whether nookd answers. In `maintenance`
/// mode no pool has to be imported.
pub fn host_problems(
    sys_root: &Path,
    store: &Store,
    host: &dyn Host,
    maintenance: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    if !sys_root.join("module/zfs").exists() {
        out.push("the zfs module isn't loaded".to_string());
    }
    let latest = match store.latest() {
        Ok(l) => l,
        Err(e) => {
            out.push(format!("can't read the applied config: {e}"));
            return out;
        }
    };
    let pools = match host.pools() {
        Ok(p) => p.pools,
        Err(e) => {
            out.push(format!("can't list pools: {}", e.message));
            return out;
        }
    };
    if maintenance {
        return out;
    }
    let imported: Vec<&str> = pools.iter().map(|p| p.name.as_str()).collect();
    match missing_pools(latest.as_ref().map(|(_, y)| y.as_str()), &imported) {
        Ok(missing) => out.extend(
            missing
                .into_iter()
                .map(|p| format!("pool {p} isn't imported")),
        ),
        Err(e) => out.push(e),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "version: v1alpha1
storage:
  pools:
    - { name: tank, mode: create, layout: mirror, disks: [ { serial: A }, { serial: B } ] }
    - { name: backup, mode: import, guid: '42' }
";

    #[test]
    fn every_pool_of_the_applied_config_must_be_imported() {
        assert!(missing_pools(None, &[]).unwrap().is_empty());
        assert!(
            missing_pools(Some(CONFIG), &["tank", "backup", "other"])
                .unwrap()
                .is_empty()
        );
        assert_eq!(missing_pools(Some(CONFIG), &["tank"]).unwrap(), ["backup"]);
        assert!(
            missing_pools(Some("nonsense: ["), &[])
                .unwrap_err()
                .contains("doesn't parse")
        );
    }
}
