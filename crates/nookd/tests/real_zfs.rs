//! Exercises the plan engine, CLI backend and signature probe against real
//! OpenZFS using file-backed vdevs. Needs root and the zfs tools, so it only runs
//! with NOOK_REAL_ZFS=1 (CI does this on a throwaway runner).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use nook_api::pki::approval::{self, Approval, Change, Verifier};
use nook_config::{Config, Keep, Pull, Reader, Replication};
use nook_disks::fake::FakeInventory;
use nook_disks::{Disk, Signature};
use nook_host::replicate::next;
use nook_host::{Host as _, Local, Next, Part};
use nook_plan::{FakeSystem, Plan, Step, System as _, apply, observe, plan};
use nook_zfs::{CliZfs, Zfs};
use rustls_pki_types::CertificateDer;
use rustls_pki_types::pem::PemObject;

const VDEV_SIZE: u64 = 128 << 20;

fn enabled() -> bool {
    if std::env::var("NOOK_REAL_ZFS").as_deref() == Ok("1") {
        return true;
    }
    eprintln!("skipping: set NOOK_REAL_ZFS=1 to run against real ZFS (needs root)");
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
        .prefix("nook-zfs")
        .tempdir_in("/var/tmp")
        .unwrap();
    let disks = (0..6).map(|i| (file_disk(dir.path(), i), vec![])).collect();
    Host {
        inv: FakeInventory::new(disks),
        zfs: CliZfs::system().with_search_dirs(vec![dir.path().to_path_buf()]),
        sys: FakeSystem::new("nook"),
        dir,
    }
}

#[test]
fn create_reconcile_export_import() {
    if !enabled() {
        return;
    }
    let h = host();
    let pool = format!("nookci{}", std::process::id());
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
    let sigs = nook_disks::probe(&mut f, VDEV_SIZE).unwrap();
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
    let pool = format!("nookwipe{}", std::process::id());
    let _guard = PoolGuard(pool.clone());
    zpool(&["create", &pool, h.vdev(0).to_str().unwrap()]);
    zpool(&["export", &pool]);
    assert!(h.zfs.importable().unwrap().iter().any(|i| i.name == pool));

    // An exported pool's disk holds data; the planner must refuse it without a wipe.
    let cfg = format!(
        "version: v1alpha1\nstorage:\n  pools:\n    - {{ name: other{pool}, mode: create, layout: stripe, disks: [ {{ serial: FILE0 }} ] }}\n"
    );
    let mut f = std::fs::File::open(h.vdev(0)).unwrap();
    let sigs = nook_disks::probe(&mut f, VDEV_SIZE).unwrap();
    assert!(sigs.contains(&Signature::Zfs), "{sigs:?}");
    h.inv.set_signatures("vdev0", sigs);
    let p = h.plan(&cfg);
    assert!(
        p.blockers.iter().any(|b| b.contains("storage.wipe")),
        "{:?}",
        p.blockers
    );

    nook_disks::wipe(&h.vdev(0), VDEV_SIZE).unwrap();
    let mut f = std::fs::File::open(h.vdev(0)).unwrap();
    assert!(nook_disks::probe(&mut f, VDEV_SIZE).unwrap().is_empty());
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
        .prefix("nook-loop")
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
    let pool = format!("nookloop{}", std::process::id());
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
    let busy = nook_disks::wipe(Path::new(&dev), size).unwrap_err();
    assert!(busy.to_string().contains("in use"), "{busy}");

    zpool(&["export", &pool]);
    let mut f = std::fs::File::open(&dev).unwrap();
    let sigs = nook_disks::probe(&mut f, size).unwrap();
    assert_eq!(sigs, [Signature::Gpt, Signature::Zfs]);
    let zfs = CliZfs::system();
    assert!(zfs.importable().unwrap().iter().any(|i| i.name == pool));

    nook_disks::wipe(Path::new(&dev), size).unwrap();
    let mut f = std::fs::File::open(&dev).unwrap();
    assert!(nook_disks::probe(&mut f, size).unwrap().is_empty());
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
    let pool = format!("nookrepl{}", std::process::id());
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

#[test]
fn expands_a_mirror_and_a_raidz_pool() {
    if !enabled() {
        return;
    }
    for (layout, first, second) in [
        ("mirror", &[0, 1][..], &[2, 3][..]),
        ("raidz1", &[0, 1, 2], &[3, 4, 5]),
    ] {
        let h = host();
        let pool = format!("nookadd{layout}{}", std::process::id());
        let _guard = PoolGuard(pool.clone());
        let disks = |ids: &[usize]| {
            let refs: Vec<String> = ids
                .iter()
                .map(|i| format!("{{ serial: FILE{i} }}"))
                .collect();
            format!("disks: [ {} ]", refs.join(", "))
        };
        let head = "version: v1alpha1\nstorage:\n  pools:\n";
        h.apply(&format!(
            "{head}    - {{ name: {pool}, mode: create, layout: {layout}, {}, properties: {{ ashift: \"12\" }} }}\n",
            disks(first)
        ));
        let live = || {
            let pools = h.zfs.pools().unwrap();
            pools.into_iter().find(|x| x.name == pool).unwrap()
        };
        let import = |extra: &[usize]| {
            format!(
                "{head}    - {{ name: {pool}, mode: import, guid: \"{}\", {}, extraVdevs: [ {{ {} }} ] }}\n",
                live().guid,
                disks(first),
                disks(extra)
            )
        };

        let narrow = h.plan(&import(&second[1..]));
        assert!(
            narrow
                .blockers
                .iter()
                .any(|b| b.contains("the new one has")),
            "{:?}",
            narrow.blockers
        );
        let single = h.zfs.add_vdev(&pool, None, &[h.vdev(second[0])]);
        let refused = single.unwrap_err().to_string();
        assert!(
            refused.contains("mismatched replication level"),
            "{refused}"
        );

        let before = live().size;
        let cfg = import(second);
        let p = h.apply(&cfg);
        assert!(
            matches!(&p.steps[..], [Step::AddVdev { vdevs: 2, .. }]),
            "{:?}",
            p.steps
        );
        let after = live();
        assert_eq!(after.health, "ONLINE");
        assert!(after.size > before);
        let vdevs = &after.status.vdevs;
        assert_eq!(vdevs.len(), 2, "{vdevs:?}");
        for (vdev, disks) in vdevs.iter().zip([first, second]) {
            assert!(vdev.name.starts_with(&format!("{layout}-")), "{vdev:?}");
            let paths: Vec<&Path> = vdev.children.iter().map(|c| Path::new(&c.name)).collect();
            let want: Vec<PathBuf> = disks.iter().map(|i| h.vdev(*i)).collect();
            assert_eq!(paths, want);
        }
        let again = h.plan(&cfg);
        assert!(
            again.steps.is_empty() && again.blockers.is_empty(),
            "{again:?}"
        );

        zpool(&["export", &pool]);
        let p = h.apply(&cfg);
        assert!(matches!(&p.steps[..], [Step::ImportPool { .. }]));
        let again = h.plan(&cfg);
        assert!(again.steps.is_empty(), "{:?}", again.steps);
    }
}

#[test]
fn widens_a_mirror_and_a_raidz_vdev_by_a_disk() {
    if !enabled() {
        return;
    }
    for (layout, disks) in [("mirror", 2), ("raidz1", 3)] {
        let h = host();
        let pool = format!("nookwiden{layout}{}", std::process::id());
        let _guard = PoolGuard(pool.clone());
        let list = |n: usize| {
            let refs: Vec<String> = (0..n).map(|i| format!("{{ serial: FILE{i} }}")).collect();
            refs.join(", ")
        };
        let config = |mode: &str, n: usize| {
            format!(
                "version: v1alpha1\nstorage:\n  pools:\n    - {{ name: {pool}, {mode}, disks: [ {} ] }}\n",
                list(n)
            )
        };
        h.apply(&config(&format!("mode: create, layout: {layout}"), disks));
        let live = || {
            let pools = h.zfs.pools().unwrap();
            pools.into_iter().find(|x| x.name == pool).unwrap()
        };
        let file = format!("/{pool}/data");
        std::fs::write(&file, vec![7; 8 << 20]).unwrap();

        let cfg = config(
            &format!("mode: import, guid: \"{}\"", live().guid),
            disks + 1,
        );
        let p = h.apply(&cfg);
        assert!(
            matches!(&p.steps[..], [Step::AttachDisk { .. }]),
            "{:?}",
            p.steps
        );
        // The disk is the vdev's from the start, so nothing is planned meanwhile.
        assert!(h.plan(&cfg).steps.is_empty());
        let wait = if layout == "mirror" {
            "resilver"
        } else {
            "raidz_expand"
        };
        zpool(&["wait", "-t", wait, &pool]);

        let after = live();
        assert_eq!(after.health, "ONLINE");
        assert!(!after.status.expanding() && !after.status.resilvering());
        assert_eq!(after.status.expand.is_some(), layout == "raidz1");
        let [vdev] = &after.status.vdevs[..] else {
            panic!("{:?}", after.status.vdevs)
        };
        let paths: Vec<&Path> = vdev.children.iter().map(|c| Path::new(&c.name)).collect();
        let want: Vec<PathBuf> = (0..=disks).map(|i| h.vdev(i)).collect();
        assert_eq!(paths, want);
        assert!(std::fs::read(&file).unwrap().iter().all(|b| *b == 7));
        assert!(h.plan(&cfg).steps.is_empty());
    }
}

#[test]
fn lists_snapshots_with_their_sizes() {
    if !enabled() {
        return;
    }
    let h = host();
    let pool = format!("nooksnap{}", std::process::id());
    let _guard = PoolGuard(pool.clone());
    zpool(&["create", &pool, h.vdev(0).to_str().unwrap()]);
    let (a, b) = (format!("{pool}/a"), format!("{pool}/a/b"));
    h.zfs.create_dataset(&b, &Default::default()).unwrap();

    // 1 MiB that only the first snapshot of `a` holds, and names against their age.
    let mut data = vec![0; 1 << 20];
    let mut random = std::fs::File::open("/dev/urandom").unwrap();
    std::io::Read::read_exact(&mut random, &mut data).unwrap();
    let file = format!("/{a}/data");
    std::fs::write(&file, &data).unwrap();
    h.zfs.snapshot(&format!("{b}@x")).unwrap();
    h.zfs.snapshot(&format!("{a}@z")).unwrap();
    std::fs::remove_file(&file).unwrap();
    h.zfs.snapshot(&format!("{a}@y")).unwrap();

    let names = |all: &[nook_zfs::Snapshot]| -> Vec<String> {
        all.iter()
            .filter_map(|s| s.name.strip_prefix(&format!("{pool}/")))
            .map(String::from)
            .collect()
    };
    let own = h.zfs.snapshots(&a).unwrap();
    assert_eq!(names(&own), ["a@z", "a@y"]);
    assert!(own[0].used >= 1 << 20, "{own:?}");
    assert!(own[0].referenced >= own[0].used, "{own:?}");
    assert!(own[1].referenced < 1 << 20, "{own:?}");
    assert!(own[0].created > 1_700_000_000, "{own:?}");
    let all = h.zfs.all_snapshots().unwrap();
    assert_eq!(names(&all), ["a@z", "a@y", "a/b@x"]);

    let gone = h.zfs.snapshots(&format!("{pool}/gone")).unwrap_err();
    assert!(matches!(gone, nook_zfs::Error::NotFound(_)), "{gone}");
}

fn zfs(args: &[&str]) -> String {
    let out = Command::new("zfs").args(args).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "zfs {args:?}: {err}");
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn adopts_a_pool_from_another_system() {
    if !enabled() {
        return;
    }
    let h = host();
    let pool = format!("nookadopt{}", std::process::id());
    let _guard = PoolGuard(pool.clone());
    let ds = |name: &str| format!("{pool}/{name}");
    let dir = h.vdev(0).parent().unwrap().to_path_buf();
    let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
    let (d0, d1) = (h.vdev(0), h.vdev(1));
    let devices = [d0.to_str().unwrap(), d1.to_str().unwrap()];
    zpool(&[
        "create",
        "-R",
        &path("alt"),
        &pool,
        "mirror",
        devices[0],
        devices[1],
    ]);
    zfs(&["create", &ds("media")]);
    std::fs::write(format!("{}/{pool}/media/file", path("alt")), "theirs").unwrap();
    zfs(&["create", "-u", "-o", "mountpoint=/", &ds("root")]);
    let elsewhere = path("elsewhere");
    zfs(&[
        "create",
        "-u",
        "-o",
        &format!("mountpoint={elsewhere}"),
        &ds("vz"),
    ]);
    std::fs::write(path("key"), [7; 32]).unwrap();
    let key = format!("keylocation=file://{}", path("key"));
    let encrypt = ["-o", "encryption=on", "-o", "keyformat=raw", "-o", &key];
    zfs(&[&["create", "-u"][..], &encrypt, &[&ds("secret")]].concat());
    std::fs::write(path("words"), "correct horse").unwrap();
    let key = format!("keylocation=file://{}", path("words"));
    let encrypt = [
        "-o",
        "encryption=on",
        "-o",
        "keyformat=passphrase",
        "-o",
        &key,
    ];
    zfs(&[&["create", "-u"][..], &encrypt, &[&ds("diary")]].concat());
    for key in ["key", "words"] {
        std::fs::remove_file(path(key)).unwrap();
    }
    zfs(&["create", "-V", "16M", &ds("vm")]);
    zfs(&["snapshot", &ds("media@auto-2026-12-15")]);
    zpool(&["export", &pool]);

    let importable = h.zfs.importable().unwrap();
    let guid = importable.iter().find(|i| i.name == pool).unwrap().guid;
    let config = |datasets: &str| {
        format!(
            "version: v1alpha1\nstorage:\n  pools:\n    - {{ name: {pool}, mode: import, guid: \"{guid}\", disks: [ {{ serial: FILE0 }}, {{ serial: FILE1 }} ] }}\n  datasets: [ {datasets} ]\n"
        )
    };
    let p = h.apply(&config(""));
    assert!(
        matches!(&p.steps[..], [Step::ImportPool { .. }]),
        "{:?}",
        p.steps
    );
    assert_eq!(
        std::fs::read(format!("/{pool}/media/file")).unwrap(),
        b"theirs"
    );
    assert!(!Path::new(&elsewhere).exists());

    let p = h.plan(&config(""));
    assert!(p.steps.is_empty() && p.blockers.is_empty(), "{p:?}");
    let left = p
        .warnings
        .iter()
        .find(|w| w.contains("doesn't mount"))
        .unwrap();
    for why in [
        format!("{} (it mounts at /)", ds("root")),
        format!("{} (it mounts at {elsewhere})", ds("vz")),
        format!("{} (its key isn't loaded)", ds("secret")),
        format!("{} (its key isn't loaded)", ds("diary")),
    ] {
        assert!(left.contains(&why), "{why}: {left}");
    }
    assert!(left.contains("4 dataset(s)"), "{left}");

    let wrong = h.zfs.load_key(&ds("diary"), b"wrong horse").unwrap_err();
    assert!(wrong.to_string().contains("Incorrect key"), "{wrong}");
    h.zfs.load_key(&ds("diary"), b"correct horse\n").unwrap();
    h.zfs.load_key(&ds("secret"), &[7; 32]).unwrap();
    h.zfs.mount(&pool).unwrap();
    for name in ["diary", "secret"] {
        let p = h.zfs.properties(&ds(name), &["mounted".into()]).unwrap();
        assert_eq!(p["mounted"].value, "yes", "{name}");
    }

    let moved = format!(
        "{{ name: {0}, properties: {{ mountpoint: /{0} }} }}",
        ds("vz")
    );
    h.apply(&config(&moved));
    let mounted = h.zfs.properties(&ds("vz"), &["mounted".into()]).unwrap();
    assert_eq!(mounted["mounted"].value, "yes");
}

/// Makes ZFS take this host for another one, until dropped.
struct OtherHost;

const HOST_ID: &str = "/sys/module/spl/parameters/spl_hostid";

impl OtherHost {
    fn new() -> Self {
        std::fs::write(HOST_ID, "305419896").unwrap();
        Self
    }
}

impl Drop for OtherHost {
    fn drop(&mut self) {
        let _ = std::fs::write(HOST_ID, "0");
    }
}

#[test]
fn takes_over_a_pool_its_host_never_exported() {
    if !enabled() {
        return;
    }
    let h = host();
    let pool = format!("nookdead{}", std::process::id());
    let _guard = PoolGuard(pool.clone());
    let (device, kept) = (h.vdev(0), h.vdev(0).with_extension("kept"));
    {
        let _other = OtherHost::new();
        zpool(&["create", &pool, device.to_str().unwrap()]);
        zpool(&["sync", &pool]);
        // What the disk holds if that host dies now.
        std::fs::copy(&device, &kept).unwrap();
        zpool(&["destroy", &pool]);
    }
    std::fs::rename(&kept, &device).unwrap();

    let importable = h.zfs.importable().unwrap();
    let found = importable.iter().find(|i| i.name == pool).unwrap();
    let refused = h.zfs.import(found.guid, false).unwrap_err().to_string();
    assert!(
        refused.contains("previously in use from another system"),
        "{refused}"
    );
    let cfg = format!(
        "version: v1alpha1\nstorage:\n  pools: [ {{ name: {pool}, mode: import, guid: \"{}\" }} ]\n",
        found.guid
    );
    let p = h.apply(&cfg);
    assert!(
        matches!(&p.steps[..], [Step::TakeOverPool { .. }]) && p.needs_approval(),
        "{found:?}: {:?}",
        p.steps
    );
    assert!(h.plan(&cfg).steps.is_empty());

    // It belongs to this host now.
    zpool(&["export", &pool]);
    let p = h.apply(&cfg);
    assert!(
        matches!(&p.steps[..], [Step::ImportPool { .. }]),
        "{:?}",
        p.steps
    );
}

#[test]
fn volumes_grow_and_keep_their_reservation() {
    if !enabled() {
        return;
    }
    let h = host();
    let pool = format!("nookcivol{}", std::process::id());
    let _guard = PoolGuard(pool.clone());
    zpool(&["create", &pool, h.vdev(0).to_str().unwrap()]);
    let guid = h.zfs.pools().unwrap();
    let guid = guid.iter().find(|p| p.name == pool).unwrap().guid;
    let with = |a: &str, b: &str| {
        format!(
            r#"
version: v1alpha1
storage:
  pools: [ {{ name: {pool}, mode: import, guid: "{guid}" }} ]
  volumes:
    - {{ name: {pool}/vm/a, {a} }}
    - {{ name: {pool}/b, {b} }}
"#
        )
    };
    let prop = |name: &str, volume: &str| -> String {
        zfs(&[
            "get",
            "-Hp",
            "-o",
            "value",
            name,
            &format!("{pool}/{volume}"),
        ])
    };
    let first = with("size: 32M", "size: 1G, sparse: true, blockSize: 64K");
    assert_eq!(h.apply(&first).steps.len(), 2);
    assert!(h.plan(&first).is_noop(), "{:?}", h.plan(&first).steps);
    assert_eq!(prop("volblocksize", "vm/a"), "16384");
    assert_eq!(prop("volblocksize", "b"), "65536");
    assert_eq!(prop("volmode", "b"), "dev");
    assert!(prop("refreservation", "vm/a").parse::<u64>().unwrap() >= 32 << 20);
    assert_eq!(prop("refreservation", "b"), "0");

    let more = with("size: 48M", "size: 2G, sparse: true");
    assert_eq!(h.apply(&more).steps.len(), 2);
    assert!(h.plan(&more).is_noop(), "{:?}", h.plan(&more).steps);
    assert_eq!(prop("volsize", "vm/a"), (48 << 20).to_string());
    assert!(prop("refreservation", "vm/a").parse::<u64>().unwrap() >= 48 << 20);
    assert_eq!(prop("refreservation", "b"), "0");

    let swapped = with("size: 48M, sparse: true", "size: 2G, sparse: true");
    h.apply(&swapped);
    assert_eq!(prop("refreservation", "vm/a"), "0");
    h.apply(&more);
    assert!(h.plan(&more).is_noop(), "{:?}", h.plan(&more).steps);

    // What is sent of one says that it is a volume, so its copy gets no device.
    zfs(&["snapshot", &format!("{pool}/vm/a@x")]);
    let stream = Command::new("zfs")
        .args(["send", "--raw", &format!("{pool}/vm/a@x")])
        .output()
        .unwrap()
        .stdout;
    let (head, _) = nook_zfs::stream::Header::read(&mut &stream[..]).unwrap();
    assert!(head.volume);
    h.zfs
        .receive(&format!("{pool}/copy@x"), head.volume, &mut &stream[..])
        .unwrap();
    assert_eq!(prop("volmode", "copy"), "none");
    assert_eq!(prop("readonly", "copy"), "on");
}

/// Goes through the same calls as two hosts would, with a pool for each.
#[test]
fn replicates_an_encrypted_dataset_without_its_key() {
    if !enabled() {
        return;
    }
    let h = host();
    let (tank, vault) = (
        format!("nookcisrc{}", std::process::id()),
        format!("nookcidst{}", std::process::id()),
    );
    let _guards = [PoolGuard(tank.clone()), PoolGuard(vault.clone())];
    for (i, pool) in [&tank, &vault].into_iter().enumerate() {
        zpool(&["create", pool, h.vdev(i).to_str().unwrap()]);
    }
    let key = h.dir.path().join("key");
    std::fs::write(&key, "correct horse battery").unwrap();
    let (apps, secret) = (format!("{tank}/apps/db"), format!("{tank}/secret"));
    let location = format!("keylocation=file://{}", key.display());
    let encrypted = ["-o", "encryption=on", "-o", "keyformat=passphrase", "-o"];
    zfs(&[&["create", "-p"], &encrypted[..], &[&location, &apps]].concat());
    zfs(&["create", &secret]);
    zfs(&["create", &format!("{vault}/home")]);
    let write = |dataset: &str, name: &str| {
        let mut random = std::fs::File::open("/dev/urandom").unwrap().take(8 << 20);
        let mut f = std::fs::File::create(format!("/{dataset}/{name}")).unwrap();
        std::io::copy(&mut random, &mut f).unwrap();
        f.sync_all().unwrap();
    };
    write(&apps, "one");
    write(&secret, "x");
    zfs(&["snapshot", &format!("{apps}@nook-daily-1")]);
    zfs(&["snapshot", &format!("{secret}@nook-daily-1")]);

    let pki = nook_api::pki::generate(&["nas".into()], "admin", 1, 1).unwrap();
    let approvals = Verifier::new(pki.ca.cert.as_bytes(), "nas").unwrap();
    let sys = Arc::new(FakeSystem::new("nas"));
    sys.set_replication(&Replication {
        allow: vec![Reader {
            name: "backup".into(),
            datasets: vec![apps.clone()],
        }],
        pull: vec![Pull {
            name: "home".into(),
            from: "nas".into(),
            ca: String::new(),
            cert: String::new(),
            datasets: vec![apps.clone()],
            into: format!("{vault}/home"),
            keep: Keep {
                daily: 2,
                ..Keep::default()
            },
        }],
    })
    .unwrap();
    let inv = Arc::new(FakeInventory::new(vec![]));
    let local = Local::new(inv, Arc::new(CliZfs::system()), approvals).with_system(sys);

    let look = || {
        let offer = &local.offers("backup").unwrap()[0];
        let pulls = local.pulls().unwrap();
        next(offer, &local.copies().unwrap()[0], &pulls[0].keep)
    };
    let fetch = |cut: Option<usize>| {
        let Next::Fetch { snapshot, part } = look().unwrap() else {
            panic!("nothing to fetch: {:?}", look())
        };
        let mut stream = Vec::new();
        local
            .send_snapshot("backup", &apps, &part, &mut stream)
            .unwrap();
        let mut input = &stream[..cut.unwrap_or(stream.len())];
        let got = local.receive_snapshot("home", &apps, &snapshot, &mut input);
        (part, stream.len(), got)
    };

    // A first copy that breaks off goes on where it stopped.
    let (_, whole, got) = fetch(Some(5 << 20));
    let e = got.unwrap_err();
    assert!(whole > 8 << 20);
    let (part, rest, got) = fetch(None);
    assert!(matches!(part, Part::Resume { .. }), "{part:?} after {e}");
    assert!(rest < whole, "{rest} of {whole}");
    got.unwrap();
    assert_eq!(look().unwrap(), Next::Nothing);

    let copy = format!("{vault}/home/apps/db");
    let prop = |name: &str| zfs(&["get", "-H", "-o", "value", name, &copy]);
    assert_eq!(prop("keystatus"), "unavailable");
    assert_eq!(prop("readonly"), "on");
    assert_eq!(prop("canmount"), "noauto");
    assert_eq!(prop("mounted"), "no");

    // The bookmark is enough once the source deleted the snapshot.
    write(&apps, "two");
    for n in [2, 3] {
        zfs(&["snapshot", &format!("{apps}@nook-daily-{n}")]);
    }
    zfs(&["destroy", &format!("{apps}@nook-daily-1")]);
    for _ in 0..2 {
        let (part, len, got) = fetch(None);
        got.unwrap();
        assert!(matches!(part, Part::Snapshot { since: Some(_), .. }));
        assert!(len < whole + (1 << 20), "{len} isn't just the changes");
    }
    assert_eq!(look().unwrap(), Next::Nothing);
    let names: Vec<_> = local.copies().unwrap()[0]
        .snapshots
        .iter()
        .map(|p| p.snapshot().unwrap().to_string())
        .collect();
    assert_eq!(names, ["nook-daily-2", "nook-daily-3"]);

    // With the key the copy can be read, so it is the same data.
    zfs(&["load-key", "-L", &location["keylocation=".len()..], &copy]);
    zfs(&["mount", &copy]);
    let read = |dataset: &str| std::fs::read(format!("/{dataset}/two")).unwrap();
    assert!(read(&apps) == read(&copy));
    zfs(&["unmount", &copy]);

    // Another dataset's token doesn't get it sent, and a package of several
    // snapshots, which could bring properties, isn't received.
    let sent = Command::new("sh")
        .arg("-c")
        .arg(format!(
            "zfs send {secret}@nook-daily-1 | head -c 4000000 | zfs receive -s {vault}/x"
        ))
        .status()
        .unwrap();
    assert!(!sent.success());
    let token = zfs(&[
        "get",
        "-H",
        "-o",
        "value",
        "receive_resume_token",
        &format!("{vault}/x"),
    ]);
    let mut out = Vec::new();
    let e = local
        .send_snapshot("backup", &apps, &Part::Resume { token }, &mut out)
        .unwrap_err();
    assert!(e.message.contains(&secret) && out.is_empty(), "{e}");
    let package = Command::new("zfs")
        .args(["send", "--raw", "-R", &format!("{apps}@nook-daily-3")])
        .output()
        .unwrap()
        .stdout;
    let e = local
        .receive_snapshot("home", &apps, "nook-daily-3", &mut &package[..])
        .unwrap_err();
    assert!(e.message.contains("more in it"), "{e}");

    // A copy that was written to is left as it is.
    zfs(&["set", "readonly=off", &copy]);
    zfs(&["mount", &copy]);
    write(&copy, "mine");
    zfs(&["unmount", &copy]);
    zfs(&["snapshot", &format!("{apps}@nook-daily-4")]);
    let (_, _, got) = fetch(None);
    let e = got.unwrap_err();
    assert!(e.message.contains("modified"), "{e}");
}

#[test]
fn a_provisioner_makes_and_destroys_only_its_own_volumes() {
    if !enabled() {
        return;
    }
    let h = host();
    let pool = format!("nookciprov{}", std::process::id());
    let _guard = PoolGuard(pool.clone());
    zpool(&["create", &pool, h.vdev(0).to_str().unwrap()]);
    let parent = format!("{pool}/k8s");
    for ds in [parent.clone(), format!("{parent}/manual")] {
        zfs(&["create", &ds]);
    }

    let pki = nook_api::pki::generate(&["nas.lan".into()], "admin", 30, 30).unwrap();
    let cert = nook_api::pki::issue_client(&pki.ca.key, "k8s", nook_api::pki::Role::Provision, 30)
        .unwrap();
    let sys = Arc::new(FakeSystem::new("nook"));
    sys.set_provisioners(&[nook_config::Provisioner {
        name: "k8s".into(),
        parent: parent.clone(),
        hosts: vec![],
    }])
    .unwrap();
    sys.set_owner(&format!("/{parent}"), 2000, 3000, Some(0o2775))
        .unwrap();
    let approvals = Verifier::new(pki.ca.cert.as_bytes(), "nook").unwrap();
    let zfs_cli = CliZfs::system().with_search_dirs(vec![h.dir.path().to_path_buf()]);
    let local = Local::new(
        Arc::new(FakeInventory::new(vec![])),
        Arc::new(zfs_cli),
        approvals,
    )
    .with_system(sys.clone());
    let boot = local.provisioned("k8s", None).unwrap().boot_id;
    let change = |c: Change| {
        let not_after = approval::deadline(approval::LIFETIME);
        let digest = approval::change_digest(&c, &boot);
        let a = Approval {
            signature: approval::sign(&cert.key, &digest, "nook", not_after).unwrap(),
            digest,
            host: "nook".into(),
            not_after,
            cert: CertificateDer::from_pem_slice(cert.cert.as_bytes())
                .unwrap()
                .to_vec(),
        };
        local.change_provisioned(&c, Some(&a), "t")
    };
    let destroy = |name: &str| change(Change::Destroy { name: name.into() });
    let list = || local.provisioned("k8s", None).unwrap().volumes;

    let files = Change::CreateFiles {
        name: "files".into(),
        size: 16 << 20,
    };
    let block = Change::CreateBlock {
        name: "block".into(),
        size: 16 << 20,
        sparse: true,
    };
    for c in [&files, &files, &block, &block] {
        change(c.clone()).unwrap();
    }
    for name in ["files", "block"] {
        let size = 32 << 20;
        change(Change::Grow {
            name: name.into(),
            size,
        })
        .unwrap();
    }
    let made = list();
    let sizes: Vec<_> = made.iter().map(|v| (v.name.as_str(), v.size)).collect();
    assert_eq!(sizes, [("block", 32 << 20), ("files", 32 << 20)]);
    let path = made[1].path.clone().unwrap();
    assert_eq!(path, format!("/{parent}/files"));
    assert_eq!(sys.owner(&path).unwrap(), (2000, 3000, 0o775));

    assert!(destroy("manual").is_err());
    let snapshot = format!("{parent}/files@kept");
    zfs(&["snapshot", &snapshot]);
    assert!(destroy("files").is_err());
    zfs(&["destroy", &snapshot]);
    for name in ["files", "block", "block"] {
        destroy(name).unwrap();
    }
    assert!(list().is_empty());
    assert!(Path::new(&format!("/{parent}/manual")).is_dir());
}
