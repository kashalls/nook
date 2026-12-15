//! Exercises the plan engine, CLI backend and signature probe against real
//! OpenZFS using file-backed vdevs. Needs root and the zfs tools, so it only runs
//! with TARN_REAL_ZFS=1 (CI does this on a throwaway runner).

use std::path::{Path, PathBuf};
use std::process::Command;

use tarn_config::Config;
use tarn_disks::fake::FakeInventory;
use tarn_disks::{Disk, Signature};
use tarn_plan::{FakeSystem, Plan, Step, apply, observe, plan};
use tarn_zfs::{CliZfs, Zfs};

const VDEV_SIZE: u64 = 128 << 20;

fn enabled() -> bool {
    if std::env::var("TARN_REAL_ZFS").as_deref() == Ok("1") {
        return true;
    }
    eprintln!("skipping: set TARN_REAL_ZFS=1 to run against real ZFS (needs root)");
    false
}

/// Destroys the pool when the test ends, pass or fail.
struct PoolGuard(String);

impl Drop for PoolGuard {
    fn drop(&mut self) {
        let _ = Command::new("zpool")
            .args(["destroy", "-f", &self.0])
            .status();
    }
}

fn zpool(args: &[&str]) {
    let st = Command::new("zpool").args(args).status().unwrap();
    assert!(st.success(), "zpool {args:?} failed");
}

fn file_disk(dir: &Path, i: usize) -> Disk {
    let path = dir.join(format!("vdev{i}"));
    let f = std::fs::File::create(&path).unwrap();
    f.set_len(VDEV_SIZE).unwrap();
    Disk {
        name: format!("vdev{i}"),
        path,
        by_id: None,
        wwn: None,
        serial: Some(format!("FILE{i}")),
        model: None,
        size_bytes: VDEV_SIZE,
        rotational: None,
        removable: false,
    }
}

struct Host {
    inv: FakeInventory,
    zfs: CliZfs,
    sys: FakeSystem,
    dir: tempfile::TempDir,
}

impl Host {
    fn plan(&self, yaml: &str) -> Plan {
        let cfg = Config::from_yaml(yaml).unwrap();
        let obs = observe(&cfg, &self.inv, &self.zfs, &self.sys).unwrap();
        plan(&cfg, &obs)
    }

    fn apply(&self, yaml: &str) -> Plan {
        let p = self.plan(yaml);
        assert!(p.blockers.is_empty(), "{:?}", p.blockers);
        apply(&p, Some(&p.hash), &self.inv, &self.zfs, &self.sys).unwrap();
        p
    }

    fn vdev(&self, i: usize) -> PathBuf {
        self.dir.path().join(format!("vdev{i}"))
    }
}

fn host() -> Host {
    let dir = tempfile::Builder::new()
        .prefix("tarn-zfs")
        .tempdir_in("/var/tmp")
        .unwrap();
    let disks = (0..3).map(|i| (file_disk(dir.path(), i), vec![])).collect();
    Host {
        inv: FakeInventory::new(disks),
        zfs: CliZfs::system().with_search_dirs(vec![dir.path().to_path_buf()]),
        sys: FakeSystem::new("tarn"),
        dir,
    }
}

#[test]
fn create_reconcile_export_import() {
    if !enabled() {
        return;
    }
    let h = host();
    let pool = format!("tarnci{}", std::process::id());
    let _guard = PoolGuard(pool.clone());

    let create = format!(
        r#"
version: v1alpha1
storage:
  pools:
    - name: {pool}
      mode: create
      layout: mirror
      disks: [ {{ serial: FILE0 }}, {{ serial: FILE1 }} ]
      spares: [ {{ serial: FILE2 }} ]
      properties: {{ ashift: "12" }}
  datasets:
    - name: {pool}/media
      properties: {{ recordsize: 1M, compression: zstd, atime: "off", quota: 50M }}
    - name: {pool}/apps/db
      properties: {{ recordsize: 16K }}
"#
    );
    let p = h.apply(&create);
    assert!(
        matches!(p.steps[0], Step::CreatePool { .. }),
        "{:?}",
        p.steps
    );

    let pools = h.zfs.pools().unwrap();
    let live = pools.iter().find(|x| x.name == pool).expect("pool exists");
    assert_eq!(live.health, "ONLINE");
    assert_eq!(live.status.vdevs.len(), 1);
    assert!(
        live.status.vdevs[0].name.starts_with("mirror-"),
        "{:?}",
        live.status
    );
    assert_eq!(live.status.vdevs[0].children.len(), 2);
    assert_eq!(live.status.spares().len(), 1);
    assert_eq!(live.status.spares()[0].state, "AVAIL");
    let paths = live.status.device_paths();
    assert!(paths.contains(&h.vdev(0).to_str().unwrap()), "{paths:?}");

    // Values written as 1M/16K/50M read back as bytes; the plan must see no drift.
    let again = h.plan(&create);
    assert!(again.steps.is_empty(), "{:?}", again.steps);
    assert!(again.blockers.is_empty(), "{:?}", again.blockers);

    let changed = create.replace("compression: zstd", "compression: lz4");
    let p = h.apply(&changed);
    assert_eq!(
        p.steps,
        [Step::SetProperty {
            dataset: format!("{pool}/media"),
            property: "compression".into(),
            from: Some("zstd".into()),
            to: "lz4".into(),
        }]
    );
    assert!(!p.needs_approval());
    assert!(h.plan(&changed).steps.is_empty());

    let mut f = std::fs::File::open(h.vdev(0)).unwrap();
    let sigs = tarn_disks::probe(&mut f, VDEV_SIZE).unwrap();
    assert!(
        sigs.contains(&Signature::Zfs),
        "real ZFS labels must be detected: {sigs:?}"
    );

    let guid = live.guid;
    zpool(&["export", &pool]);
    let importable = h.zfs.importable().unwrap();
    assert!(
        importable.iter().any(|i| i.guid == guid && i.name == pool),
        "{importable:?}"
    );

    let import = format!(
        "version: v1alpha1\nstorage:\n  pools:\n    - {{ name: {pool}, mode: import, guid: \"{guid}\", readOnly: true }}\n"
    );
    let p = h.apply(&import);
    assert_eq!(
        p.steps,
        [Step::ImportPool {
            pool: pool.clone(),
            guid,
            read_only: true
        }]
    );
    let pools = h.zfs.pools().unwrap();
    assert!(pools.iter().any(|x| x.name == pool && x.read_only));
    let root = h.zfs.properties(&pool, &["mounted".into()]).unwrap();
    assert_eq!(root["mounted"].value, "yes", "imported pools are mounted");
    assert!(h.plan(&import).steps.is_empty());
    assert!(
        h.plan(&import)
            .warnings
            .iter()
            .any(|w| w.contains("not in the config")),
        "datasets created earlier are reported as unmanaged"
    );
}

#[test]
fn wipe_clears_real_zfs_labels() {
    if !enabled() {
        return;
    }
    let h = host();
    let pool = format!("tarnwipe{}", std::process::id());
    let _guard = PoolGuard(pool.clone());
    zpool(&["create", &pool, h.vdev(0).to_str().unwrap()]);
    zpool(&["export", &pool]);
    assert!(h.zfs.importable().unwrap().iter().any(|i| i.name == pool));

    // An exported pool's disk holds data; the planner must refuse it without a wipe.
    let cfg = format!(
        "version: v1alpha1\nstorage:\n  pools:\n    - {{ name: other{pool}, mode: create, layout: stripe, disks: [ {{ serial: FILE0 }} ] }}\n"
    );
    let mut f = std::fs::File::open(h.vdev(0)).unwrap();
    let sigs = tarn_disks::probe(&mut f, VDEV_SIZE).unwrap();
    assert!(sigs.contains(&Signature::Zfs), "{sigs:?}");
    h.inv.set_signatures("vdev0", sigs);
    let p = h.plan(&cfg);
    assert!(
        p.blockers.iter().any(|b| b.contains("storage.wipe")),
        "{:?}",
        p.blockers
    );

    tarn_disks::wipe(&h.vdev(0), VDEV_SIZE).unwrap();
    let mut f = std::fs::File::open(h.vdev(0)).unwrap();
    assert!(tarn_disks::probe(&mut f, VDEV_SIZE).unwrap().is_empty());
    assert!(
        !h.zfs.importable().unwrap().iter().any(|i| i.name == pool),
        "wiped vdev must no longer show up as an importable pool"
    );
}

/// Detaches the loop device when the test ends.
struct LoopGuard(String);

impl Drop for LoopGuard {
    fn drop(&mut self) {
        let _ = Command::new("losetup").args(["-d", &self.0]).status();
    }
}

#[test]
fn whole_disk_member_is_detected_refused_while_busy_and_wiped() {
    if !enabled() {
        return;
    }
    let dir = tempfile::Builder::new()
        .prefix("tarn-loop")
        .tempdir_in("/var/tmp")
        .unwrap();
    let size = 2 * VDEV_SIZE;
    let file = dir.path().join("disk");
    std::fs::File::create(&file).unwrap().set_len(size).unwrap();
    let out = Command::new("losetup")
        .args(["-f", "-P", "--show", file.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let dev = String::from_utf8(out.stdout).unwrap().trim().to_string();
    let _loop = LoopGuard(dev.clone());
    let pool = format!("tarnloop{}", std::process::id());
    let _guard = PoolGuard(pool.clone());

    // Lay the disk out the way `zpool create` does on a whole physical disk: a GPT
    // with the vdev in partition 1, starting at 1 MiB. (ZFS does not partition
    // loop devices itself.)
    let sectors = (size - 9 * 1024 * 1024) / 512;
    let mut sfdisk = Command::new("sfdisk")
        .arg(&dev)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    std::io::Write::write_all(
        sfdisk.stdin.as_mut().unwrap(),
        format!("label: gpt\nstart=2048, size={sectors}\n").as_bytes(),
    )
    .unwrap();
    assert!(sfdisk.wait().unwrap().success());
    let _ = Command::new("udevadm").arg("settle").status();
    let part = format!("{dev}p1");
    zpool(&["create", &pool, &part]);
    let busy = tarn_disks::wipe(Path::new(&dev), size).unwrap_err();
    assert!(busy.to_string().contains("in use"), "{busy}");

    zpool(&["export", &pool]);
    let mut f = std::fs::File::open(&dev).unwrap();
    let sigs = tarn_disks::probe(&mut f, size).unwrap();
    assert_eq!(sigs, [Signature::Gpt, Signature::Zfs]);
    let zfs = CliZfs::system();
    assert!(zfs.importable().unwrap().iter().any(|i| i.name == pool));

    tarn_disks::wipe(Path::new(&dev), size).unwrap();
    let mut f = std::fs::File::open(&dev).unwrap();
    assert!(tarn_disks::probe(&mut f, size).unwrap().is_empty());
    assert!(
        !zfs.importable().unwrap().iter().any(|i| i.name == pool),
        "wiped disk must no longer show up as an importable pool"
    );
}

#[test]
fn replaces_a_failed_disk() {
    if !enabled() {
        return;
    }
    let h = host();
    let pool = format!("tarnrepl{}", std::process::id());
    let _guard = PoolGuard(pool.clone());
    let create = format!(
        "version: v1alpha1\nstorage:\n  pools:\n    - {{ name: {pool}, mode: create, layout: mirror, disks: [ {{ serial: FILE0 }}, {{ serial: FILE1 }} ] }}\n"
    );
    h.apply(&create);
    zpool(&["offline", &pool, h.vdev(1).to_str().unwrap()]);

    let swapped = create.replace("FILE1", "FILE2");
    let p = h.apply(&swapped);
    assert!(
        matches!(&p.steps[..], [Step::ReplaceDisk { old_disk: Some(d), .. }] if d == "vdev1"),
        "{:?}",
        p.steps
    );
    zpool(&["wait", "-t", "replace", &pool]);

    let pools = h.zfs.pools().unwrap();
    let live = pools.iter().find(|x| x.name == pool).unwrap();
    assert_eq!(live.health, "ONLINE");
    let mut paths = live.status.device_paths();
    paths.sort_unstable();
    assert_eq!(
        paths,
        [h.vdev(0).to_str().unwrap(), h.vdev(2).to_str().unwrap()]
    );
    assert!(h.plan(&swapped).steps.is_empty());
}
