use nook_config::Config;
use nook_disks::Signature;
use nook_disks::fake::FakeInventory;
use nook_zfs::Zfs;
use nook_zfs::fake::FakeZfs;

use crate::{ApplyError, FakeSystem, Plan, Step, System, apply, observe, plan, plan_rollback};

const GIB: u64 = 1 << 30;

struct Host {
    inv: FakeInventory,
    zfs: FakeZfs,
    sys: FakeSystem,
}

impl Host {
    /// Six blank disks sda..sdf with serials A..F and WWNs 0x...a..0x...f.
    fn new() -> Self {
        let disks = ["a", "b", "c", "d", "e", "f"]
            .iter()
            .map(|n| {
                (
                    FakeInventory::disk(
                        &format!("sd{n}"),
                        &format!("0x500000000000000{n}"),
                        &n.to_uppercase(),
                        10 * GIB,
                    ),
                    vec![],
                )
            })
            .collect();
        Self {
            inv: FakeInventory::new(disks),
            zfs: FakeZfs::new(),
            sys: FakeSystem::new("nook"),
        }
    }

    fn plan(&self, yaml: &str) -> Plan {
        let cfg = Config::from_yaml(yaml).unwrap();
        let obs = observe(&cfg, &self.inv, &self.zfs, &self.sys).unwrap();
        plan(&cfg, &obs)
    }

    fn apply(&self, yaml: &str, approval: Option<&str>) -> Result<usize, ApplyError> {
        let p = self.plan(yaml);
        apply(&p, approval, &self.inv, &self.zfs, &self.sys)
    }

    fn apply_approved(&self, yaml: &str) -> usize {
        let p = self.plan(yaml);
        assert!(p.blockers.is_empty(), "{:?}", p.blockers);
        apply(&p, Some(&p.hash), &self.inv, &self.zfs, &self.sys).unwrap()
    }
}

const CREATE: &str = r#"
version: v1alpha1
storage:
  pools:
    - name: tank
      mode: create
      layout: raidz1
      disks: [ { wwn: "0x500000000000000a" }, { serial: B }, { wwn: "naa.500000000000000C" } ]
      properties: { ashift: "12" }
  datasets:
    - name: tank/media
      properties: { recordsize: 1M }
    - name: tank/apps
"#;

fn has(list: &[String], needle: &str) -> bool {
    list.iter().any(|m| m.contains(needle))
}

#[test]
fn create_on_blank_disks_needs_approval_then_converges() {
    let h = Host::new();
    let p = h.plan(CREATE);
    assert!(p.blockers.is_empty(), "{:?}", p.blockers);
    assert_eq!(p.steps.len(), 3);
    let Step::CreatePool {
        vdev_type, devices, ..
    } = &p.steps[0]
    else {
        panic!("first step should create the pool: {:?}", p.steps)
    };
    assert_eq!(vdev_type.as_deref(), Some("raidz1"));
    assert_eq!(
        devices[0].to_str().unwrap(),
        "/dev/disk/by-id/wwn-0x500000000000000a"
    );
    assert!(matches!(&p.steps[1], Step::CreateDataset { dataset, .. } if dataset == "tank/apps"));
    assert!(p.needs_approval());

    let err = h.apply(CREATE, None).unwrap_err();
    assert!(matches!(err, ApplyError::NeedsApproval { ref hash } if *hash == p.hash));
    assert!(h.zfs.calls().is_empty(), "nothing runs without approval");

    assert_eq!(h.apply_approved(CREATE), 3);
    let again = h.plan(CREATE);
    assert!(again.is_noop(), "{:?}", again.steps);
    assert!(
        has(&again.warnings, "set mode: import"),
        "{:?}",
        again.warnings
    );
}

#[test]
fn existing_data_blocks_until_wipe_is_named() {
    let h = Host::new();
    h.inv
        .set_signatures("sdb", vec![Signature::Gpt, Signature::Zfs]);
    let p = h.plan(CREATE);
    assert!(
        has(&p.blockers, "add `{ serial: B }` to storage.wipe"),
        "{:?}",
        p.blockers
    );
    assert!(matches!(
        h.apply(CREATE, Some(&p.hash)),
        Err(ApplyError::Blocked(_))
    ));

    let with_wipe = format!("{CREATE}  wipe: [ {{ serial: B }} ]\n");
    let p = h.plan(&with_wipe);
    assert!(p.blockers.is_empty(), "{:?}", p.blockers);
    assert!(
        matches!(&p.steps[0], Step::WipeDisk { disk, signatures, .. } if disk == "sdb" && signatures.len() == 2)
    );
    h.apply_approved(&with_wipe);
    assert_eq!(h.inv.wiped(), ["sdb"]);
}

#[test]
fn wipe_never_applies_to_unclaimed_disks() {
    let h = Host::new();
    h.inv.set_signatures("sdd", vec![Signature::Ext]);
    let cfg = format!("{CREATE}  wipe: [ {{ serial: D }} ]\n");
    let p = h.plan(&cfg);
    assert!(!p.steps.iter().any(|s| matches!(s, Step::WipeDisk { .. })));
    assert!(
        has(&p.warnings, "serial D is not needed"),
        "{:?}",
        p.warnings
    );
    h.apply_approved(&cfg);
    assert!(h.inv.wiped().is_empty());
}

#[test]
fn missing_and_ambiguous_disks_block() {
    let h = Host::new();
    h.inv.remove("sdc");
    let p = h.plan(CREATE);
    assert!(
        has(&p.blockers, "no disk with wwn naa.500000000000000C"),
        "{:?}",
        p.blockers
    );
    assert!(!p.steps.iter().any(|s| matches!(s, Step::CreatePool { .. })));

    let dup = Host {
        inv: FakeInventory::new(vec![
            (FakeInventory::disk("sda", "0x1", "SAME", GIB), vec![]),
            (FakeInventory::disk("sdb", "0x2", "SAME", GIB), vec![]),
        ]),
        zfs: FakeZfs::new(),
        sys: FakeSystem::new("nook"),
    };
    let p = dup.plan(
        "version: v1alpha1\nstorage: { pools: [ { name: t, mode: create, layout: stripe, disks: [ { serial: SAME } ] } ] }",
    );
    assert!(
        has(&p.blockers, "matches more than one disk (sda, sdb)"),
        "{:?}",
        p.blockers
    );
}

#[test]
fn disks_in_other_pools_are_never_claimed() {
    let h = Host::new();
    h.zfs.add_exported_pool("old", 9, vec!["/dev/sdb1".into()]);
    h.zfs.import(9, false).unwrap();
    let p = h.plan(CREATE);
    assert!(
        has(&p.blockers, "(sdb) is already part of pool old"),
        "{:?}",
        p.blockers
    );
}

#[test]
fn create_refuses_to_shadow_an_exported_pool() {
    let h = Host::new();
    h.zfs
        .add_exported_pool("tank", 77, vec!["/dev/sdd1".into()]);
    let p = h.plan(CREATE);
    assert!(
        has(&p.blockers, "set mode: import and guid: \"77\""),
        "{:?}",
        p.blockers
    );
}

const IMPORT: &str = r#"
version: v1alpha1
storage:
  pools:
    - name: tank
      mode: import
      guid: "77"
      disks: [ { serial: A } ]
  datasets:
    - name: tank/media
      properties: { recordsize: 1M, atime: "off" }
"#;

#[test]
fn import_is_not_destructive_and_datasets_follow() {
    let h = Host::new();
    h.zfs
        .add_exported_pool("tank", 77, vec!["/dev/sda1".into()]);
    let p = h.plan(IMPORT);
    assert_eq!(
        p.steps,
        [Step::ImportPool {
            pool: "tank".into(),
            guid: 77,
            read_only: false
        }]
    );
    assert!(!p.needs_approval());
    assert!(
        has(&p.warnings, "apply again afterwards"),
        "{:?}",
        p.warnings
    );
    assert_eq!(h.apply(IMPORT, None).unwrap(), 1);

    let p = h.plan(IMPORT);
    assert!(
        matches!(&p.steps[..], [Step::CreateDataset { dataset, .. }] if dataset == "tank/media")
    );
    assert!(p.warnings.is_empty(), "{:?}", p.warnings);
    h.apply(IMPORT, None).unwrap();
    assert!(h.plan(IMPORT).is_noop());
}

#[test]
fn import_guid_mismatches_block() {
    let h = Host::new();
    let p = h.plan(IMPORT);
    assert!(
        has(&p.blockers, "neither imported nor found"),
        "{:?}",
        p.blockers
    );

    h.zfs.add_exported_pool("tank", 5, vec![]);
    h.zfs.import(5, false).unwrap();
    let p = h.plan(IMPORT);
    assert!(
        has(&p.blockers, "a different pool named tank (guid 5)"),
        "{:?}",
        p.blockers
    );

    let renamed = Host::new();
    renamed.zfs.add_exported_pool("puddle", 77, vec![]);
    renamed.zfs.import(77, false).unwrap();
    let p = renamed.plan(IMPORT);
    assert!(has(&p.blockers, "imported as puddle"), "{:?}", p.blockers);
}

#[test]
fn a_pool_another_system_may_still_use_is_taken_over_only_with_approval() {
    let h = Host::new();
    h.zfs.add_exported_pool("tank", 77, vec![]);
    h.zfs
        .set_import_status("The pool was last accessed by another system.");
    let p = h.plan(IMPORT);
    assert!(
        matches!(p.steps[..], [Step::TakeOverPool { guid: 77, .. }]),
        "{:?}",
        p.steps
    );
    assert!(p.steps[0].to_string().contains("switch it off first"));
    assert!(p.needs_approval() && has(&p.warnings, "exporting it"));
    assert!(matches!(
        h.apply(IMPORT, None),
        Err(ApplyError::NeedsApproval { .. })
    ));
    assert!(h.zfs.calls().is_empty(), "{:?}", h.zfs.calls());
    h.apply(IMPORT, Some(&p.hash)).unwrap();
    assert_eq!(h.zfs.calls(), ["take over 77 readonly=false", "mount tank"]);
}

#[test]
fn datasets_that_arent_mounted_are_named() {
    let h = Host::new();
    h.zfs.add_exported_pool("tank", 77, vec![]);
    h.zfs.import(77, false).unwrap();
    h.zfs.leave_unmounted("tank/ROOT/pve-1", "it mounts at /");
    let p = h.plan(IMPORT);
    assert!(
        has(
            &p.warnings,
            "pool tank has 1 dataset(s) that Nook doesn't mount: tank/ROOT/pve-1 (it mounts at /)"
        ),
        "{:?}",
        p.warnings
    );
}

#[test]
fn a_locked_datasets_owner_waits_until_it_is_unlocked() {
    let h = Host::new();
    h.zfs.add_exported_pool("tank", 77, vec![]);
    h.zfs.import(77, false).unwrap();
    h.zfs
        .create_dataset(
            "tank/private",
            &std::collections::BTreeMap::from([("mounted".into(), "no".into())]),
        )
        .unwrap();
    h.zfs.leave_unmounted("tank/private", nook_zfs::LOCKED);
    let cfg = format!(
        "{}    - {{ name: tank/private, owner: {{ uid: 2000, gid: 2000 }} }}\n",
        IMPORT.split("    - name: tank/media").next().unwrap()
    );
    let p = h.plan(&cfg);
    assert!(p.is_noop(), "{:?}", p.steps);
    assert!(has(&p.warnings, "tank/private (its key isn't loaded)"));
    h.zfs.load_key("tank/private", b"right").unwrap();
    assert!(matches!(h.plan(&cfg).steps[..], [Step::SetOwner { .. }]));
}

#[test]
fn property_drift_is_reconciled_by_normalized_value() {
    let h = Host::new();
    h.zfs
        .add_exported_pool("tank", 77, vec!["/dev/sda1".into()]);
    h.zfs.import(77, false).unwrap();
    h.zfs
        .create_dataset(
            "tank/media",
            &[("recordsize".to_string(), "1048576".to_string())].into(),
        )
        .unwrap();
    let p = h.plan(IMPORT);
    assert_eq!(
        p.steps,
        [Step::SetProperty {
            dataset: "tank/media".into(),
            property: "atime".into(),
            from: Some("on".into()),
            to: "off".into()
        }]
    );
    assert!(!p.needs_approval());
}

#[test]
fn create_only_properties_block_instead_of_changing() {
    let h = Host::new();
    h.zfs.add_exported_pool("tank", 77, vec![]);
    h.zfs.import(77, false).unwrap();
    h.zfs
        .create_dataset(
            "tank/smb",
            &[("casesensitivity".to_string(), "sensitive".to_string())].into(),
        )
        .unwrap();
    let p = h.plan(
        r#"
version: v1alpha1
storage:
  pools: [ { name: tank, mode: import, guid: "77" } ]
  datasets: [ { name: tank/smb, properties: { casesensitivity: insensitive } } ]
"#,
    );
    assert!(
        has(&p.blockers, "can only be set when the dataset is created"),
        "{:?}",
        p.blockers
    );
}

#[test]
fn unmanaged_datasets_are_reported_not_touched() {
    let h = Host::new();
    h.zfs.add_exported_pool("tank", 77, vec![]);
    h.zfs.import(77, false).unwrap();
    for i in 0..12 {
        h.zfs
            .create_dataset(&format!("tank/x{i:02}"), &Default::default())
            .unwrap();
    }
    let p = h.plan(
        "version: v1alpha1\nstorage: { pools: [ { name: tank, mode: import, guid: \"77\" } ] }",
    );
    assert!(p.is_noop());
    assert!(
        has(&p.warnings, "12 dataset(s) not in the config"),
        "{:?}",
        p.warnings
    );
    assert!(has(&p.warnings, "tank/x09, ..."), "{:?}", p.warnings);
}

#[test]
fn spares_are_added_to_existing_pools_with_approval() {
    let h = Host::new();
    h.zfs
        .add_exported_pool("tank", 77, vec!["/dev/sda1".into()]);
    h.zfs.import(77, false).unwrap();
    let cfg = r#"
version: v1alpha1
storage:
  pools: [ { name: tank, mode: import, guid: "77", spares: [ { serial: D } ] } ]
"#;
    let p = h.plan(cfg);
    assert!(
        matches!(&p.steps[..], [Step::AddSpare { device, .. }] if device.to_str() == Some("/dev/disk/by-id/wwn-0x500000000000000d"))
    );
    assert!(p.needs_approval());
    h.apply_approved(cfg);
    assert!(h.plan(cfg).is_noop(), "spare is now a member");
}

#[test]
fn approval_goes_stale_when_the_host_changes() {
    let h = Host::new();
    let first = h.plan(CREATE);
    h.inv.set_signatures("sdb", vec![Signature::Mbr]);
    let cfg = format!("{CREATE}  wipe: [ {{ serial: B }} ]\n");
    match h.apply(&cfg, Some(&first.hash)) {
        Err(ApplyError::StaleApproval { given, current }) => {
            assert_eq!(given, first.hash);
            assert_ne!(current, first.hash);
        }
        other => panic!("expected stale approval, got {other:?}"),
    }
    assert!(h.inv.wiped().is_empty());
}

#[test]
fn wipe_rechecks_identity_before_writing() {
    let h = Host::new();
    h.inv.set_signatures("sdb", vec![Signature::Gpt]);
    let cfg = format!("{CREATE}  wipe: [ {{ serial: B }} ]\n");
    let p = h.plan(&cfg);
    // The disk disappears between plan and apply.
    h.inv.remove("sdb");
    let err = apply(&p, Some(&p.hash), &h.inv, &h.zfs, &h.sys).unwrap_err();
    assert!(
        matches!(&err, ApplyError::StepFailed { index: 0, error, .. } if error.contains("no longer has serial B")),
        "{err}"
    );
    assert!(h.zfs.calls().is_empty());
}

#[test]
fn create_rechecks_device_links_before_writing() {
    let h = Host::new();
    let p = h.plan(CREATE);
    // The by-id link for sdc goes away (or is retargeted) between plan and apply.
    h.inv.remove("sdc");
    let err = apply(&p, Some(&p.hash), &h.inv, &h.zfs, &h.sys).unwrap_err();
    assert!(
        matches!(&err, ApplyError::StepFailed { index: 0, error, .. } if error.contains("no longer resolves")),
        "{err}"
    );
    assert!(h.zfs.calls().is_empty());
}

#[test]
fn the_same_disk_cannot_be_claimed_twice() {
    let h = Host::new();
    // One disk named by WWN and by serial.
    let cfg = r#"
version: v1alpha1
storage:
  pools:
    - name: tank
      mode: create
      layout: mirror
      disks: [ { wwn: "0x500000000000000a" }, { serial: A } ]
"#;
    let p = h.plan(cfg);
    assert!(
        has(&p.blockers, "are the same disk (sda)"),
        "{:?}",
        p.blockers
    );
    assert!(p.steps.is_empty());
}

#[test]
fn disks_of_a_pool_being_imported_are_never_claimed() {
    let h = Host::new();
    h.zfs
        .add_exported_pool("old", 77, vec!["/dev/sda1".into(), "/dev/sdb1".into()]);
    h.inv
        .set_signatures("sdb", vec![Signature::Gpt, Signature::Zfs]);
    let cfg = r#"
version: v1alpha1
storage:
  pools:
    - name: old
      mode: import
      guid: "77"
      disks: [ { serial: A } ]
    - name: tank
      mode: create
      layout: stripe
      disks: [ { serial: B } ]
  wipe: [ { serial: B } ]
"#;
    let p = h.plan(cfg);
    assert!(
        has(
            &p.blockers,
            "belongs to exported pool old (guid 77), which this config imports"
        ),
        "{:?}",
        p.blockers
    );
    assert!(!p.steps.iter().any(|s| matches!(s, Step::WipeDisk { .. })));
}

#[test]
fn root_dataset_properties_are_set_at_pool_creation() {
    let h = Host::new();
    let cfg = format!(
        "{CREATE}    - name: tank\n      properties: {{ compression: zstd, atime: false }}\n"
    );
    let p = h.plan(&cfg);
    let Step::CreatePool {
        root_properties, ..
    } = &p.steps[0]
    else {
        panic!("{:?}", p.steps);
    };
    assert_eq!(root_properties["compression"], "zstd");
    assert_eq!(root_properties["atime"], "off");
    assert!(
        !p.steps
            .iter()
            .any(|s| matches!(s, Step::CreateDataset { dataset, .. } if dataset == "tank"))
    );
    h.apply_approved(&cfg);
    assert!(h.plan(&cfg).is_noop(), "{:?}", h.plan(&cfg).steps);
}

#[test]
fn apply_stops_at_the_first_failure() {
    let h = Host::new();
    h.zfs.fail_next("create_dataset tank/apps");
    let p = h.plan(CREATE);
    let err = apply(&p, Some(&p.hash), &h.inv, &h.zfs, &h.sys).unwrap_err();
    assert!(
        matches!(err, ApplyError::StepFailed { index: 1, .. }),
        "{err}"
    );
    assert_eq!(h.zfs.calls(), ["create_pool tank"]);
}

#[test]
fn hash_is_stable_and_specific() {
    let h = Host::new();
    assert_eq!(h.plan(CREATE).hash, h.plan(CREATE).hash);
    let other = CREATE.replace("recordsize: 1M", "recordsize: 512K");
    assert_ne!(h.plan(CREATE).hash, h.plan(&other).hash);
    assert_eq!(h.plan(CREATE).hash.len(), 16);
}

#[test]
fn plan_serializes_for_the_api() {
    let h = Host::new();
    let p = h.plan(CREATE);
    let json = serde_json::to_string(&p).unwrap();
    assert!(json.contains(r#""action":"createPool""#), "{json}");
    let back: Plan = serde_json::from_str(&json).unwrap();
    assert_eq!(back, p);
}

#[test]
fn hostname_is_set_only_when_it_differs() {
    let h = Host::new();
    assert!(h.plan("version: v1alpha1").is_noop());
    assert!(
        h.plan("version: v1alpha1\nhost: { hostname: nook }")
            .is_noop()
    );
    let p = h.plan("version: v1alpha1\nhost: { hostname: nas1 }");
    assert_eq!(
        p.steps,
        [Step::SetHostname {
            from: Some("nook".into()),
            to: "nas1".into()
        }]
    );
    assert!(!p.needs_approval());
    assert_eq!(p.steps[0].to_string(), "set hostname: nook -> nas1");
    h.apply_approved("version: v1alpha1\nhost: { hostname: nas1 }");
    assert!(
        h.plan("version: v1alpha1\nhost: { hostname: nas1 }")
            .is_noop()
    );
}

#[test]
fn network_files_follow_the_config() {
    let h = Host::new();
    let two = r#"
version: v1alpha1
host:
  network:
    interfaces:
      - { name: enp1s0, addresses: [10.0.10.5/24], gateways: [10.0.10.1] }
      - { name: enp2s0 }
"#;
    let p = h.plan(two);
    let shown: Vec<String> = p.steps.iter().map(ToString::to_string).collect();
    assert_eq!(
        shown,
        [
            "configure enp1s0: 10.0.10.5/24 via 10.0.10.1 (10-nook-00.network)",
            "configure enp2s0: dhcp (10-nook-01.network)",
            "restart systemd-networkd to use the new settings",
        ]
    );
    h.apply_approved(two);
    assert_eq!(h.sys.restarts(), 1);
    assert!(h.plan(two).is_noop());

    let one = "version: v1alpha1\nhost: { network: { interfaces: [ { name: enp1s0 } ] } }";
    let shown: Vec<String> = h.plan(one).steps.iter().map(ToString::to_string).collect();
    assert_eq!(
        shown,
        [
            "configure enp1s0: dhcp (10-nook-00.network)",
            "remove network file 10-nook-01.network",
            "restart systemd-networkd to use the new settings",
        ]
    );
    h.apply_approved("version: v1alpha1");
    assert_eq!(h.sys.restarts(), 2);
    assert!(h.plan("version: v1alpha1").is_noop());
}

#[test]
fn volumes_are_offered_over_iscsi() {
    let h = Host::new();
    h.apply_approved(CREATE);
    let with = |shares: &str| {
        format!(
            "{CREATE}  volumes: [ {{ name: tank/vm, size: 1G }} ]\nhost: {{ hostname: nas }}\nshares: {{ iscsi: [ {shares} ] }}\n"
        )
    };
    let two = with("{ volume: tank/vm, initiators: [\"iqn.x:one\", \"iqn.x:two\"] }");
    let p = h.plan(&two);
    let iqn = "iqn.2026-12.io.github.kashalls:nook:nas:tank:vm";
    assert_eq!(
        p.steps.last().unwrap().to_string(),
        format!("iscsi: offer tank/vm to iqn.x:one, iqn.x:two as {iqn}")
    );
    h.apply(&two, None).unwrap();
    assert!(h.plan(&two).is_noop());
    let guid = &h.zfs.properties("tank/vm", &["guid".into()]).unwrap()["guid"];
    let devices = h.sys.iscsi_devices().unwrap();
    assert_eq!(devices[0].guid.to_string(), guid.value);

    // Who is no longer let in needs a new secret to come back.
    let secrets = ["iqn.x:one", "iqn.x:two"].map(|i| {
        let secret = nook_config::IscsiSecret {
            secret: "x".into(),
            set_at: 1,
        };
        (i.to_string(), secret)
    });
    h.sys.set_iscsi_secrets(&secrets.into()).unwrap();
    let one = with("{ volume: tank/vm, initiators: [\"iqn.x:one\"] }");
    h.apply(&one, None).unwrap();
    let left = h.sys.iscsi_secrets().unwrap();
    assert_eq!(left.keys().collect::<Vec<_>>(), ["iqn.x:one"]);
    let p = h.plan(&with(""));
    assert_eq!(
        p.steps[0].to_string(),
        format!("iscsi: stop offering {iqn}")
    );
}

#[test]
fn volumes_are_offered_over_nvme_and_tell_when_they_grow() {
    let h = Host::new();
    h.apply_approved(CREATE);
    let with = |size: &str, shares: &str| {
        format!(
            "{CREATE}  volumes: [ {{ name: tank/vm, size: {size} }} ]\nhost: {{ hostname: nas }}\nshares: {{ nvme: [ {shares} ] }}\n"
        )
    };
    let two = "{ volume: tank/vm, hosts: [nqn.one, nqn.two] }";
    let p = h.plan(&with("1G", two));
    let steps: Vec<_> = p.steps.iter().map(ToString::to_string).collect();
    let nqn = "nqn.2026-12.io.github.kashalls:nook:nas:tank:vm";
    assert_eq!(
        steps.last().unwrap(),
        &format!("nvme: offer tank/vm to nqn.one, nqn.two as {nqn}")
    );
    h.apply(&with("1G", two), None).unwrap();
    assert!(h.plan(&with("1G", two)).is_noop());
    let devices = h.sys.nvme_devices().unwrap();
    let guid = &h.zfs.properties("tank/vm", &["guid".into()]).unwrap()["guid"];
    assert_eq!(devices[0].guid.to_string(), guid.value);

    assert_eq!(h.sys.nvme_refreshed(), 0);
    h.apply(&with("2G", two), None).unwrap();
    assert_eq!(h.sys.nvme_refreshed(), 1);

    // Who is no longer let in needs a new key to come back.
    let key = |k: &str| nook_config::NvmeKey {
        key: k.into(),
        set_at: 1,
    };
    let keys = [("nqn.one", "1"), ("nqn.two", "2")].map(|(h, k)| (h.to_string(), key(k)));
    h.sys.set_nvme_keys(&keys.into()).unwrap();
    let one = "{ volume: tank/vm, hosts: [nqn.one] }";
    h.apply(&with("2G", one), None).unwrap();
    let left = h.sys.nvme_keys().unwrap();
    assert_eq!(left.keys().collect::<Vec<_>>(), ["nqn.one"]);

    let p = h.plan(&with("2G", ""));
    assert_eq!(p.steps[0].to_string(), format!("nvme: stop offering {nqn}"));
    assert!(!p.needs_approval());
}

#[test]
fn volumes_are_made_grow_and_never_shrink() {
    let h = Host::new();
    let with = |fields: &str| format!("{CREATE}  volumes: [ {{ name: tank/vm, {fields} }} ]\n");
    let steps = |yaml: &str| -> Vec<String> {
        h.plan(yaml).steps.iter().map(ToString::to_string).collect()
    };
    h.apply_approved(CREATE);
    let made = with("size: 10G");
    assert_eq!(
        steps(&made),
        ["create volume tank/vm of 10G (volblocksize=16384, volmode=dev)"]
    );
    h.apply(&made, None).unwrap();
    assert!(h.plan(&made).is_noop());
    assert!(!has(&h.plan(&made).warnings, "tank/vm"));

    let grown = with("size: 12G, properties: { compression: zstd }");
    assert_eq!(
        steps(&grown),
        [
            "grow volume tank/vm: 10G -> 12G",
            "set compression on tank/vm: on -> zstd"
        ]
    );
    // Someone else grew it further after the plan was made.
    let stale = h.plan(&grown);
    let larger = (20u64 << 30).to_string();
    h.zfs.set_property("tank/vm", "volsize", &larger).unwrap();
    let e = apply(&stale, Some(&stale.hash), &h.inv, &h.zfs, &h.sys).unwrap_err();
    assert!(e.to_string().contains("plan again"), "{e}");
    let now = h.zfs.properties("tank/vm", &["volsize".into()]).unwrap();
    assert_eq!(now["volsize"].value, larger);
    let size = (10u64 << 30).to_string();
    h.zfs.set_property("tank/vm", "volsize", &size).unwrap();
    assert_eq!(
        steps(&with("size: 10G, sparse: true")),
        ["set refreservation on tank/vm: 10737418240 -> none"]
    );
    for (fields, needle) in [
        ("size: 8G", "shrinking it from 10G to 8G"),
        ("size: 10G, blockSize: 8K", "blockSize can only be set"),
    ] {
        let p = h.plan(&with(fields));
        assert!(has(&p.blockers, needle), "{:?}", p.blockers);
    }

    h.zfs
        .create_dataset("tank/files", &Default::default())
        .unwrap();
    let p = h.plan(&with("size: 10G").replace("tank/vm", "tank/files"));
    assert!(has(&p.blockers, "that isn't a volume"), "{:?}", p.blockers);
}

#[test]
fn replication_follows_the_config_and_keeping_fewer_copies_needs_approval() {
    let h = Host::new();
    h.apply_approved(CREATE);
    let with = |keep: &str| {
        format!(
            r#"{CREATE}  replication:
    allow: [ {{ name: backup, datasets: [tank/apps] }} ]
    pull:
      - name: home
        from: nas
        ca: "-----BEGIN CERTIFICATE-----"
        cert: "-----BEGIN CERTIFICATE-----"
        datasets: [ssd/a]
        into: tank/home
        keep: {keep}
"#
        )
    };
    let p = h.plan(&with("{ daily: 7 }"));
    assert_eq!(
        p.steps.iter().map(ToString::to_string).collect::<Vec<_>>(),
        [
            "replication: backup may fetch tank/apps; home fetches ssd/a from nas into tank/home, keeping 7 daily"
        ]
    );
    assert!(!p.needs_approval());
    h.apply(&with("{ daily: 7 }"), None).unwrap();
    assert!(h.plan(&with("{ daily: 7 }")).is_noop());
    assert!(!h.plan(&with("{ daily: 9 }")).needs_approval());
    assert!(h.plan(&with("{ daily: 6 }")).needs_approval());

    let stop = h.plan(CREATE);
    assert_eq!(
        stop.steps[0].to_string(),
        "replication: backup may fetch nothing anymore; home stops; its copies in tank/home stay"
    );
    assert!(!stop.needs_approval());
}

#[test]
fn snapshot_policies_follow_the_config_and_fewer_kept_needs_approval() {
    let h = Host::new();
    h.apply_approved(CREATE);
    let with = |keep: &str| {
        format!(
            "{CREATE}  snapshotPolicies:\n    - {{ name: apps, datasets: [tank/apps], keep: {keep} }}\n"
        )
    };
    let p = h.plan(&with("{ hourly: 48, daily: 14 }"));
    assert_eq!(p.steps.len(), 1);
    assert_eq!(
        p.steps[0].to_string(),
        "snapshots: tank/apps keeps 48 hourly, 14 daily"
    );
    assert!(!p.needs_approval());
    h.apply(&with("{ hourly: 48, daily: 14 }"), None).unwrap();
    assert!(h.plan(&with("{ hourly: 48, daily: 14 }")).is_noop());

    let more = h.plan(&with("{ hourly: 72, daily: 14, weekly: 4 }"));
    assert!(!more.needs_approval(), "keeping more destroys nothing");
    let fewer = h.plan(&with("{ hourly: 24, daily: 14 }"));
    assert!(fewer.needs_approval(), "keeping fewer destroys the oldest");
    assert_eq!(
        fewer.steps[0].to_string(),
        "snapshots: tank/apps keeps 24 hourly, 14 daily (was 48 hourly, 14 daily)"
    );
    let dropped = h.plan(&with("{ daily: 14 }"));
    assert!(
        !dropped.needs_approval(),
        "a kind no longer kept is left alone"
    );

    let none = h.plan(CREATE);
    assert!(!none.needs_approval());
    assert_eq!(
        none.steps[0].to_string(),
        "snapshots: tank/apps is no longer snapshotted; its snapshots stay"
    );
}

#[test]
fn log_destinations_follow_the_config() {
    let h = Host::new();
    let one = r#"
version: v1alpha1
host:
  logging:
    destinations:
      - { endpoint: "tcp://10.0.10.5:5170", format: json_lines }
"#;
    let p = h.plan(one);
    assert_eq!(
        p.steps.iter().map(ToString::to_string).collect::<Vec<_>>(),
        ["logs: send to tcp://10.0.10.5:5170 as json_lines"]
    );
    assert!(!p.needs_approval());
    h.apply(one, None).unwrap();
    assert!(h.plan(one).is_noop());
    assert_eq!(
        h.plan("version: v1alpha1").steps[0].to_string(),
        "logs: stop sending to tcp://10.0.10.5:5170"
    );
}

#[test]
fn nfs_exports_follow_the_config() {
    let h = Host::new();
    h.apply_approved(CREATE);
    let shared = format!(
        "{CREATE}shares:\n  nfs:\n    - {{ dataset: tank/media, clients: [ {{ hosts: 10.0.10.0/24, access: rw }}, {{ hosts: \"*\" }} ] }}\n"
    );
    let p = h.plan(&shared);
    assert_eq!(
        p.steps.iter().map(ToString::to_string).collect::<Vec<_>>(),
        ["nfs: export tank/media to 10.0.10.0/24 rw, * ro"]
    );
    assert!(!p.needs_approval());
    h.apply(&shared, None).unwrap();
    assert!(h.plan(&shared).is_noop());
    assert_eq!(
        h.plan(CREATE).steps[0].to_string(),
        "nfs: stop exporting tank/media"
    );
}

#[test]
fn dataset_owner_is_set_on_create_and_kept() {
    let h = Host::new();
    let owned = CREATE.replace(
        "    - name: tank/apps\n",
        "    - name: tank/apps\n      owner: { uid: 2000, gid: 2000, mode: \"0775\" }\n",
    );
    let p = h.plan(&owned);
    let shown: Vec<String> = p.steps.iter().map(ToString::to_string).collect();
    assert!(
        shown.contains(&"set owner of tank/apps: 2000:2000 0775".to_string()),
        "{shown:?}"
    );
    h.apply_approved(&owned);
    assert_eq!(h.sys.owner("/tank/apps").unwrap(), (2000, 2000, 0o775));
    assert!(h.plan(&owned).is_noop());

    let changed = owned.replace("uid: 2000", "uid: 2001");
    let p = h.plan(&changed);
    assert_eq!(
        p.steps.iter().map(ToString::to_string).collect::<Vec<_>>(),
        ["set owner of tank/apps: 2000:2000 0775 -> 2001:2000 0775"]
    );
    assert!(!p.needs_approval());
}

#[test]
fn a_disk_swapped_in_the_config_is_replaced() {
    let h = Host::new();
    h.apply_approved(CREATE);
    let swapped = CREATE.replace("serial: B", "serial: D");

    let p = h.plan(&swapped);
    assert!(p.blockers.is_empty(), "{:?}", p.blockers);
    let old = "/dev/disk/by-id/wwn-0x500000000000000b";
    let new = "/dev/disk/by-id/wwn-0x500000000000000d";
    assert_eq!(
        p.steps,
        [Step::ReplaceDisk {
            pool: "tank".into(),
            old: old.into(),
            old_disk: Some("sdb".into()),
            device: new.into(),
            disk: "sdd".into(),
        }]
    );
    assert!(matches!(
        h.apply(&swapped, None),
        Err(ApplyError::NeedsApproval { .. })
    ));

    h.inv.remove("sdb");
    let p = h.plan(&swapped);
    assert!(
        matches!(&p.steps[..], [Step::ReplaceDisk { old_disk: None, .. }]),
        "{:?}",
        p.steps
    );
    h.apply_approved(&swapped);
    assert!(h.zfs.calls().contains(&format!("replace tank {old} {new}")));
    assert!(h.plan(&swapped).is_noop());
}

#[test]
fn a_replacement_with_data_needs_a_wipe() {
    let h = Host::new();
    h.apply_approved(CREATE);
    h.inv.set_signatures("sdd", vec![Signature::Ext]);
    let swapped = CREATE.replace("serial: B", "serial: D");
    assert!(has(&h.plan(&swapped).blockers, "to storage.wipe"));
    let p = h.plan(&format!("{swapped}  wipe: [ {{ serial: D }} ]\n"));
    assert!(
        matches!(
            &p.steps[..],
            [Step::WipeDisk { .. }, Step::ReplaceDisk { .. }]
        ),
        "{:?}",
        p.steps
    );
}

#[test]
fn unclear_replacements_are_only_warned_about() {
    let h = Host::new();
    h.apply_approved(CREATE);
    // One more disk than the pool has, then one fewer than it should.
    for (from, to) in [
        ("{ serial: B }", "{ serial: B }, { serial: D }"),
        (
            "{ wwn: \"0x500000000000000a\" }, { serial: B }",
            "{ serial: D }",
        ),
    ] {
        let p = h.plan(&CREATE.replace(from, to).replace("raidz1", "stripe"));
        assert!(p.is_noop(), "{:?}", p.steps);
        assert!(has(&p.warnings, "serial D (sdd) is not part of the pool"));
        assert_eq!(
            has(&p.warnings, "list its disks in extraVdevs"),
            from == "{ serial: B }"
        );
    }
    // The failed disk is still in the config beside the new one.
    h.inv.remove("sdb");
    let p = h.plan(&CREATE.replace("{ serial: B }", "{ serial: B }, { serial: D }"));
    assert!(p.is_noop(), "{:?}", p.steps);
    assert!(has(&p.warnings, "not named there now"), "{:?}", p.warnings);
}

/// `layout` pool tank on `disks`, with `extra` as its extraVdevs.
fn pool(layout: &str, disks: &str, extra: &[&str]) -> String {
    let list = |names: &str| -> String {
        let refs: Vec<String> = names
            .split(' ')
            .map(|n| format!("{{ serial: {n} }}"))
            .collect();
        format!("disks: [ {} ]", refs.join(", "))
    };
    let extra: Vec<String> = extra.iter().map(|v| format!("{{ {} }}", list(v))).collect();
    format!(
        "version: v1alpha1\nstorage:\n  pools:\n    - {{ name: tank, mode: create, layout: {layout}, {}, extraVdevs: [ {} ] }}\n",
        list(disks),
        extra.join(", ")
    )
}

/// The same pool once it exists.
fn imported(h: &Host, yaml: &str) -> String {
    let guid = h.zfs.pools().unwrap()[0].guid;
    let layout = yaml.split("layout: ").nth(1).unwrap();
    let layout = layout.split(',').next().unwrap();
    yaml.replace(
        &format!("mode: create, layout: {layout}"),
        &format!("mode: import, guid: \"{guid}\""),
    )
}

#[test]
fn an_extra_vdev_is_added_once_with_approval() {
    let h = Host::new();
    h.apply_approved(&pool("raidz1", "A B C", &[]));
    let cfg = imported(&h, &pool("raidz1", "A B C", &["D E F"]));
    let p = h.plan(&cfg);
    assert!(p.blockers.is_empty(), "{:?}", p.blockers);
    assert_eq!(
        p.steps.iter().map(ToString::to_string).collect::<Vec<_>>(),
        [
            "add a raidz1 vdev to pool tank on /dev/disk/by-id/wwn-0x500000000000000d (sdd), \
          /dev/disk/by-id/wwn-0x500000000000000e (sde), /dev/disk/by-id/wwn-0x500000000000000f (sdf); \
          the pool then has 2 raidz1 vdevs of 3 disks each; this can't be undone"
        ]
    );
    assert!(matches!(
        h.apply(&cfg, None),
        Err(ApplyError::NeedsApproval { .. })
    ));
    h.apply_approved(&cfg);
    let vdevs = h.zfs.pools().unwrap()[0].status.vdevs.clone();
    assert_eq!(vdevs.len(), 2);
    assert_eq!(vdevs[1].children.len(), 3);

    let again = h.plan(&cfg);
    assert!(again.is_noop() && again.blockers.is_empty(), "{again:?}");
    assert!(again.warnings.is_empty(), "{:?}", again.warnings);
    let flat = h.plan(&imported(&h, &pool("raidz1", "A B C D E F", &[])));
    assert!(flat.is_noop() && flat.warnings.is_empty(), "{flat:?}");
}

#[test]
fn a_pool_can_be_created_with_extra_vdevs() {
    for (layout, disks, extra, vdevs) in [
        ("mirror", "A B", &["C D", "E F"][..], 3),
        ("stripe", "A B", &["C"], 3),
    ] {
        let h = Host::new();
        let cfg = pool(layout, disks, extra);
        let p = h.plan(&cfg);
        assert!(matches!(p.steps[0], Step::CreatePool { .. }));
        assert_eq!(p.steps.len(), 1 + extra.len());
        assert!(
            matches!(p.steps.last(), Some(Step::AddVdev { vdevs: n, .. }) if *n == vdevs),
            "{:?}",
            p.steps
        );
        h.apply_approved(&cfg);
        assert_eq!(h.zfs.pools().unwrap()[0].status.vdevs.len(), vdevs);
        assert!(h.plan(&cfg).is_noop());
    }

    let h = Host::new();
    let cfg = pool("mirror", "A B", &["C D"]);
    h.zfs.fail_next("add_vdev");
    let p = h.plan(&cfg);
    apply(&p, Some(&p.hash), &h.inv, &h.zfs, &h.sys).unwrap_err();
    assert!(matches!(h.plan(&cfg).steps[..], [Step::AddVdev { .. }]));
}

#[test]
fn a_changed_disk_list_never_adds_a_vdev() {
    let h = Host::new();
    h.apply_approved(&pool("mirror", "A B", &["C D"]));
    let plan = |disks, extra: &[&str]| h.plan(&imported(&h, &pool("mirror", disks, extra)));

    let p = plan("A B", &["C E"]);
    assert!(
        matches!(&p.steps[..], [Step::ReplaceDisk { old_disk: Some(old), disk, .. }] if old == "sdd" && disk == "sde"),
        "{:?}",
        p.steps
    );
    let p = plan("E F", &["C D"]);
    assert!(matches!(
        p.steps[..],
        [Step::ReplaceDisk { .. }, Step::ReplaceDisk { .. }]
    ));
    for extra in [&[][..], &["C D"]] {
        let p = plan("A B E F", extra);
        assert!(
            !p.steps.iter().any(|s| matches!(s, Step::AddVdev { .. })),
            "{:?}",
            p.steps
        );
    }
    // Either a swap of both, or one to add beside a vdev the config forgot.
    let p = plan("A B", &["E F"]);
    assert!(p.is_noop(), "{:?}", p.steps);
    assert!(
        has(
            &p.blockers,
            "doesn't name /dev/disk/by-id/wwn-0x500000000000000c"
        ),
        "{:?}",
        p.blockers
    );
}

#[test]
fn vdevs_are_only_added_when_the_config_is_right_about_the_pool() {
    let h = Host::new();
    h.apply_approved(&pool("mirror", "A B", &[]));
    for (disks, extra, why) in [
        (
            "A C",
            &["D E"][..],
            "doesn't name /dev/disk/by-id/wwn-0x500000000000000b",
        ),
        (
            "A B",
            &["D"],
            "its mirror vdevs have 2 disk(s) each, and the new one has 1",
        ),
        ("A B", &["D E F"], "and the new one has 3"),
        ("A B", &["D GONE"], "no disk with serial GONE is attached"),
        (
            "A B C",
            &["D E"],
            "names other disks that aren't in the pool",
        ),
        (
            "A B GONE",
            &["D E"],
            "names other disks that aren't in the pool",
        ),
    ] {
        let cfg = imported(&h, &pool("mirror", disks, extra));
        let p = h.plan(&cfg);
        assert!(has(&p.blockers, why), "{why}: {:?}", p.blockers);
        assert!(!p.steps.iter().any(|s| matches!(s, Step::AddVdev { .. })));
    }

    // ZFS itself would accept any vdev next to ones that already differ.
    h.zfs.add_vdev("tank", None, &["/dev/sdc".into()]).unwrap();
    let cfg = imported(&h, &pool("mirror", "A B C", &["D E"]));
    assert!(has(&h.plan(&cfg).blockers, "differ in layout"));
}

#[test]
fn one_more_disk_widens_the_vdev_it_is_listed_with() {
    for layout in ["mirror", "raidz1"] {
        let h = Host::new();
        h.apply_approved(&pool(layout, "A B", &["C D"]));
        let cfg = imported(&h, &pool(layout, "A B", &["C D E"]));
        let p = h.plan(&cfg);
        assert!(p.blockers.is_empty(), "{:?}", p.blockers);
        assert_eq!(
            p.steps.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [format!(
                "add /dev/disk/by-id/wwn-0x500000000000000e (sde) to {layout}-1 of pool tank, \
                 which then has 3 disks; this can't be undone"
            )]
        );
        assert!(matches!(
            h.apply(&cfg, None),
            Err(ApplyError::NeedsApproval { .. })
        ));
        h.apply_approved(&cfg);
        let widths: Vec<_> = h.zfs.pools().unwrap()[0]
            .status
            .vdevs
            .iter()
            .map(|v| v.children.len())
            .collect();
        assert_eq!(widths, [2, 3]);
        let again = h.plan(&cfg);
        assert!(again.is_noop() && again.warnings.is_empty(), "{again:?}");

        // The other can follow, but no vdev is added until they match again.
        let uneven = imported(&h, &pool(layout, "A B", &["C D E", "F G H"]));
        assert!(has(&h.plan(&uneven).blockers, "differ in layout"));
        h.apply_approved(&imported(&h, &pool(layout, "A B F", &["C D E"])));
    }
}

#[test]
fn a_disk_is_only_attached_where_it_clearly_belongs() {
    let h = Host::new();
    h.apply_approved(&pool("mirror", "A B", &["C D"]));
    for (disks, extra) in [
        ("A B E F", &["C D"][..]),
        ("A B E", &["C D F"]),
        ("A B C D E", &[]),
        ("A C E", &["B D"]),
        ("A B E", &[]),
        ("A B GONE E", &["C D"]),
    ] {
        let p = h.plan(&imported(&h, &pool("mirror", disks, extra)));
        assert!(
            !p.steps.iter().any(|s| matches!(s, Step::AttachDisk { .. })),
            "{disks} {extra:?}: {:?}",
            p.steps
        );
    }
    let cfg = imported(&h, &pool("mirror", "A B E", &["C D"]));
    h.zfs.set_health("tank", "DEGRADED");
    let p = h.plan(&cfg);
    assert!(p.is_noop() && has(&p.blockers, "can't add a disk: it is DEGRADED"));
}

#[test]
fn only_a_healthy_writable_pool_gets_a_vdev() {
    let h = Host::new();
    h.apply_approved(&pool("mirror", "A B", &[]));
    let cfg = imported(&h, &pool("mirror", "A B", &["C D"]));
    h.zfs.set_health("tank", "DEGRADED");
    assert_eq!(
        h.plan(&cfg).blockers,
        ["pool tank: can't add a vdev: it is DEGRADED"]
    );
    h.zfs.set_health("tank", "ONLINE");
    let scan = |function: &str| nook_zfs::Scan {
        function: function.into(),
        state: "SCANNING".into(),
        start_time: 1,
        end_time: 0,
        to_examine: 2,
        issued: 1,
        errors: 0,
    };
    h.zfs.set_scan("tank", Some(scan("RESILVER")));
    assert!(has(&h.plan(&cfg).blockers, "it is resilvering"));
    h.zfs.set_scan("tank", Some(scan("SCRUB")));
    assert!(h.plan(&cfg).blockers.is_empty());
    let read_only = cfg.replace("mode: import", "readOnly: true, mode: import");
    assert!(has(&h.plan(&read_only).blockers, "it is read-only"));

    // Once the vdev is there, the pool's state is no reason to block a plan.
    h.apply_approved(&cfg);
    h.zfs.set_health("tank", "DEGRADED");
    assert!(h.plan(&cfg).blockers.is_empty());
    h.inv.remove("sdc");
    h.inv.remove("sdd");
    let p = h.plan(&cfg);
    assert!(p.is_noop() && p.blockers.is_empty(), "{p:?}");
    assert!(has(&p.warnings, "serial D is not attached"));
}

#[test]
fn an_exported_pool_is_imported_before_it_is_expanded() {
    let h = Host::new();
    h.zfs
        .add_exported_pool("tank", 77, vec!["/dev/sda1".into(), "/dev/sdb1".into()]);
    let cfg = pool("stripe", "A B", &["C"])
        .replace("mode: create, layout: stripe", "mode: import, guid: \"77\"");
    let p = h.plan(&cfg);
    assert!(matches!(p.steps[..], [Step::ImportPool { .. }]));
    assert!(has(&p.warnings, "extra vdevs, spares and datasets"));
    h.apply_approved(&cfg);
    let p = h.plan(&cfg);
    assert_eq!(
        p.steps[0].to_string(),
        "add a single-disk vdev to pool tank on /dev/disk/by-id/wwn-0x500000000000000c (sdc); \
         the pool then has 3 single-disk vdevs; this can't be undone"
    );
    h.apply_approved(&cfg);
    assert!(h.plan(&cfg).is_noop());

    let swapped = cfg.replace("serial: C", "serial: D");
    assert!(has(
        &h.plan(&swapped).blockers,
        "list the new ones in disks"
    ));
    let swapped = cfg
        .replace("{ serial: B }", "{ serial: B }, { serial: D }")
        .replace("{ disks: [ { serial: C } ] }", "");
    assert!(
        matches!(h.plan(&swapped).steps[..], [Step::ReplaceDisk { .. }]),
        "{swapped}"
    );
}

#[test]
fn disks_of_an_extra_vdev_are_claimed_like_any_other() {
    let h = Host::new();
    h.apply_approved(&pool("mirror", "A B", &[]));
    let cfg = imported(&h, &pool("mirror", "A B", &["C D"]));
    h.inv.set_signatures("sdd", vec![Signature::Zfs]);
    assert!(has(&h.plan(&cfg).blockers, "to storage.wipe"));
    let wiped = format!("{cfg}  wipe: [ {{ serial: D }} ]\n");
    let p = h.plan(&wiped);
    assert!(
        matches!(p.steps[..], [Step::WipeDisk { .. }, Step::AddVdev { .. }]),
        "{:?}",
        p.steps
    );

    h.inv.remove("sdc");
    let e = apply(&p, Some(&p.hash), &h.inv, &h.zfs, &h.sys).unwrap_err();
    assert!(e.to_string().contains("no longer resolves"), "{e}");
    assert_eq!(h.zfs.pools().unwrap()[0].status.vdevs.len(), 1);

    h.zfs.add_spare("tank", "/dev/sde".as_ref()).unwrap();
    let cfg = imported(&h, &pool("mirror", "A B", &["E F"]));
    assert!(has(&h.plan(&cfg).blockers, "already part of pool tank"));
}

#[test]
fn the_plan_names_what_is_shared() {
    let h = Host::new();
    h.apply_approved(CREATE);
    let digest = format!("sha256:{:064}", 1);
    let p = h.plan(&format!(
        "{CREATE}identity:
  groups: [ {{ name: media, gid: 2000 }} ]
  users: [ {{ name: media, uid: 2000, groups: [media] }} ]
workloads:
  - name: files
    image: ghcr.io/a/b@{digest}
    users: [media]
    network: host
    command: [/usr/sbin/smbd, --foreground]
    args: [--password=secret]
    capabilities: [smb_passwords]
    bind: [ {{ dataset: tank/media, path: /media }} ]
    shares: [ {{ name: Films, path: /media/films }} ]
"
    ));
    assert_eq!(p.steps.len(), 1);
    assert!(
        p.steps[0].to_string().ends_with(
            "; running /usr/sbin/smbd; with arguments from the config; may act as media; tank/media at /media ro; on the host's network, with any port it \
             opens; /media/films shared over SMB as \"Films\"; \
             may read their SMB password hashes"
        ),
        "{}",
        p.steps[0]
    );
}

#[test]
fn workloads_run_by_digest_and_keep_their_ids() {
    let h = Host::new();
    let (one, two) = (format!("sha256:{:064}", 1), format!("sha256:{:064}", 2));
    let identity = "identity:\n  groups: [ { name: media, gid: 2000 } ]\n  users: [ { name: media, uid: 2000, groups: [media] } ]\n";
    let with = |workloads: &str| format!("{CREATE}{identity}workloads:\n{workloads}");
    let app = |image: &str| {
        format!(
            "  - {{ name: app, image: \"ghcr.io/a/b:1{image}\", user: media, bind: [ {{ dataset: tank/media, path: /media }} ] }}\n"
        )
    };
    let web = format!(
        "  - {{ name: web, image: \"ghcr.io/a/web@{one}\", users: [media], memory: 2G }}\n"
    );
    h.apply_approved(CREATE);

    let p = h.plan(&with(&app("")));
    assert!(has(&p.blockers, "no digest to run"), "{:?}", p.blockers);

    let first = with(&[app(&format!("@{one}")), web.clone()].concat());
    let p = h.plan(&first);
    assert_eq!(
        p.steps.iter().map(ToString::to_string).collect::<Vec<_>>(),
        [
            format!("run workload app from ghcr.io/a/b:1 ({one}); tank/media at /media ro"),
            format!(
                "run workload web from ghcr.io/a/web@{one} ({one}); may act as media; at most 2G of memory"
            ),
        ]
    );
    assert!(!p.needs_approval());
    h.apply_approved(&first);
    assert!(h.plan(&first).steps.is_empty());
    let ids = |h: &Host| -> Vec<_> {
        let all = h.sys.workloads().unwrap();
        all.iter()
            .map(|d| (d.workload.name.clone(), d.id_base - nook_config::ID_BASE))
            .collect()
    };
    assert_eq!(ids(&h), [("app".into(), 0), ("web".into(), 65536)]);

    // A registry that can't be reached doesn't take down what runs.
    let offline = with(&[app(""), web.clone()].concat());
    let p = h.plan(&offline);
    assert!(p.steps.is_empty() && p.blockers.is_empty(), "{p:?}");
    assert!(
        has(&p.warnings, "keeps the image it has"),
        "{:?}",
        p.warnings
    );

    let moved = with(&[app(&format!("@{two}")), web.clone()].concat());
    let p = h.plan(&moved);
    assert_eq!(p.steps.len(), 1);
    assert!(
        p.steps[0]
            .to_string()
            .contains(&format!("({two}, was {one})"))
    );
    h.apply_approved(&moved);

    // The second keeps its IDs when the first goes, and a new one gets others.
    let third = with(
        &[
            web,
            format!("  - {{ name: new, image: \"ghcr.io/a/b@{one}\" }}\n"),
        ]
        .concat(),
    );
    let p = h.plan(&third);
    assert_eq!(
        p.steps[0].to_string(),
        "stop and remove workload app; its datasets stay"
    );
    h.apply_approved(&third);
    assert_eq!(ids(&h), [("web".into(), 65536), ("new".into(), 131072)]);
    h.apply_approved(CREATE);
    assert!(h.sys.workloads().unwrap().is_empty());
}

#[test]
fn workloads_only_get_datasets_that_exist() {
    let h = Host::new();
    let d = format!("sha256:{:064}", 1);
    let p = h.plan(&format!(
        "{CREATE}identity:\n  groups: [ {{ name: media, gid: 2000 }} ]\n  users: [ {{ name: media, uid: 2000, groups: [media] }} ]\nworkloads:\n  - name: app\n    image: ghcr.io/a/b@{d}\n    user: media\n    bind: [ {{ dataset: tank/media, path: /a }}, {{ dataset: tank/typo, path: /b }} ]\n"
    ));
    assert_eq!(
        p.blockers,
        ["workload app: dataset tank/typo doesn't exist; add it to storage.datasets to create it"]
    );
}

#[test]
fn an_update_is_preceded_by_snapshots_of_a_stopped_workload() {
    let h = Host::new();
    let with = |image: u8, memory: &str, flagged: &str| {
        format!(
            "{CREATE}identity:\n  groups: [ {{ name: media, gid: 2000 }} ]\n  users: [ {{ name: media, uid: 2000, groups: [media] }} ]\nworkloads:\n  - name: app\n    image: ghcr.io/a/b@sha256:{image:064}\n    user: media\n    memory: {memory}\n    bind: [ {{ dataset: tank/media, path: /a, access: rw }}, {{ dataset: {flagged}, path: /b, access: rw, snapshotBeforeUpdate: true }} ]\n"
        )
    };
    let ours = || -> Vec<String> {
        let all = h.zfs.snapshots("tank/apps").unwrap();
        all.into_iter().map(|s| s.name).collect()
    };
    h.apply_approved(&with(1, "1G", "tank/apps"));
    h.apply_approved(&with(1, "2G", "tank/apps"));
    assert!(ours().is_empty(), "the image is the same");

    for (i, name) in ["a", "b", "c"].iter().enumerate() {
        h.zfs
            .add_snapshot(&format!("tank/apps@nook-update-app-{name}"), i as u64);
    }
    for other in ["nook-update-app-2-a", "nook-daily-a", "mine"] {
        h.zfs.add_snapshot(&format!("tank/apps@{other}"), 0);
    }
    let update = with(2, "2G", "tank/apps");
    let step = h.plan(&update).steps[0].to_string();
    assert!(step.contains("; snapshot tank/apps first"), "{step}");
    assert!(!step.contains("snapshot tank/media"), "{step}");
    h.apply_approved(&update);
    assert!(h.sys.runs("app"));
    assert!(h.zfs.snapshots("tank/media").unwrap().is_empty());
    let left = ours();
    assert_eq!(left.len(), 6, "{left:?}");
    assert!(!has(&left, "nook-update-app-a"), "{left:?}");
    assert!(has(&left, "nook-update-app-2-a"), "{left:?}");

    h.sys.miss_image(&format!("sha256:{:064}", 4));
    let p = h.plan(&with(4, "2G", "tank/apps"));
    assert!(p.steps[0].downloads_first());
    let e = apply(&p, Some(&p.hash), &h.inv, &h.zfs, &h.sys).unwrap_err();
    assert!(e.to_string().contains("app is as it was"), "{e}");
    assert!(h.sys.runs("app"));
    assert_eq!(ours().len(), 6, "no snapshot without an update");
    assert!(!h.plan(&with(2, "3G", "tank/apps")).steps[0].downloads_first());

    h.zfs.fail_next("snapshot");
    let p = h.plan(&with(3, "2G", "tank/apps"));
    let e = apply(&p, Some(&p.hash), &h.inv, &h.zfs, &h.sys).unwrap_err();
    assert!(e.to_string().contains("app runs as before"), "{e}");
    assert!(h.sys.runs("app"));
    assert_eq!(h.plan(&update).steps.len(), 0, "still the old image");
}

#[test]
fn an_update_can_be_undone_with_its_data() {
    let h = Host::new();
    let with = |image: u8, memory: &str| {
        format!(
            "{CREATE}identity:\n  groups: [ {{ name: media, gid: 2000 }} ]\n  users: [ {{ name: media, uid: 2000, groups: [media] }} ]\nworkloads:\n  - name: app\n    image: ghcr.io/a/b:{image}@sha256:{image:064}\n    user: media\n    memory: {memory}\n    bind: [ {{ dataset: tank/media, path: /a, access: rw, snapshotBeforeUpdate: true }}, {{ dataset: tank/apps, path: /b, access: rw, snapshotBeforeUpdate: true }} ]\n"
        )
    };
    let undo = || plan_rollback("app", &h.zfs, &h.sys).unwrap();
    let run = |p: &Plan| apply(p, Some(&p.hash), &h.inv, &h.zfs, &h.sys);
    let image = || h.sys.workloads().unwrap()[0].digest.to_string();
    let taken = |ds: &str| -> Vec<String> {
        let all = h.zfs.snapshots(ds).unwrap();
        all.into_iter().map(|s| s.name).collect()
    };
    assert!(plan_rollback("other", &h.zfs, &h.sys).is_err());
    h.apply_approved(&with(1, "1G"));
    assert!(has(&undo().blockers, "has no update to go back from"));
    h.apply_approved(&with(2, "1G"));
    h.apply_approved(&with(2, "2G"));

    let before = taken("tank/apps")[0].clone();
    h.zfs.add_snapshot("tank/apps@nook-hourly-x", u64::MAX);
    let p = undo();
    assert!(p.needs_approval());
    let shown = p.steps[0].to_string();
    for part in [
        "put workload app back to ghcr.io/a/b:1",
        &format!(
            "restore {before}, destroying everything written to tank/apps since and the later tank/apps@nook-hourly-x"
        ),
    ] {
        assert!(shown.contains(part), "{shown}");
    }

    // One taken after the plan was approved isn't in it, so it is kept.
    h.zfs.add_snapshot("tank/media@mine", u64::MAX);
    let e = run(&p).unwrap_err().to_string();
    assert!(e.contains("app runs as before"), "{e}");
    assert!(h.sys.runs("app") && taken("tank/media").len() == 2);
    h.zfs.destroy_snapshot("tank/media@mine").unwrap();

    h.sys.miss_image(&format!("sha256:{:064}", 1));
    let e = run(&undo()).unwrap_err().to_string();
    assert!(e.contains("app is as it was"), "{e}");
    assert_eq!(taken("tank/apps").len(), 2, "nothing is destroyed for it");
    h.sys.find_image(&format!("sha256:{:064}", 1));

    // What would stop the second dataset is found before the first is changed.
    let refused = |p: &Plan, why: &str| {
        let calls = h.zfs.calls().len();
        let e = run(p).unwrap_err().to_string();
        assert!(e.contains(why) && e.contains("app runs as before"), "{e}");
        let made = h.zfs.calls().split_off(calls);
        let changed = |c: &String| c.starts_with("destroy ") || c.starts_with("rollback ");
        assert!(!made.iter().any(changed), "{made:?}");
    };
    h.zfs.hold("tank/apps@nook-hourly-x");
    refused(&undo(), "is held");
    h.zfs.release("tank/apps@nook-hourly-x");
    // Another snapshot under an approved name isn't the approved one.
    let approved = undo();
    h.zfs.destroy_snapshot("tank/apps@nook-hourly-x").unwrap();
    h.zfs.add_snapshot("tank/apps@nook-hourly-x", u64::MAX);
    refused(&approved, "changed since the plan");
    h.zfs.add_snapshot("tank/apps@later", u64::MAX);
    h.zfs
        .bookmark("tank/apps@later", "tank/apps#later")
        .unwrap();
    h.zfs.destroy_snapshot("tank/apps@later").unwrap();
    refused(&undo(), "tank/apps#later is later");
    h.zfs.destroy_bookmark("tank/apps#later").unwrap();

    h.zfs.fail_next("rollback tank/apps");
    let e = run(&undo()).unwrap_err().to_string();
    assert!(e.contains("app is stopped"), "{e}");
    assert!(!h.sys.runs("app"));

    run(&undo()).unwrap();
    assert!(h.sys.runs("app"));
    assert_eq!(image(), format!("sha256:{:064}", 1));
    assert_eq!(taken("tank/apps"), [before], "the snapshot itself stays");
    let memory = h.sys.workloads().unwrap()[0].workload.memory.clone();
    assert_eq!(memory.as_deref(), Some("2G"), "only the image goes back");
    assert!(has(&undo().blockers, "has no update to go back from"));
    let again = h.plan(&with(2, "2G"));
    assert!(again.steps[0].downloads_first(), "the config still has it");

    h.apply_approved(&with(3, "2G"));
    let gone = taken("tank/media").pop().unwrap();
    h.zfs.destroy_snapshot(&gone).unwrap();
    assert!(has(&undo().blockers, "doesn't exist any more"));
}
