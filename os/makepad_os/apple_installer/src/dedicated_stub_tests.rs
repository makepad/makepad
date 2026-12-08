use super::*;
use crate::{sim::DedicatedDisk, *};

pub(crate) fn request(disk: &DedicatedDisk, store_gib: u64) -> DedicatedStubRequest {
    let p = sim::payloads();
    DedicatedStubRequest {
        stub_name: DEFAULT_STUB_NAME.into(),
        stub_gib: DEFAULT_STUB_CONTAINER_GIB,
        store_gib,
        firmware_source: local_firmware_source(&disk.host).unwrap(),
        admin_user: "owner".into(),
        raw: p.raw.unwrap(),
        macho: p.macho,
        kernel: p.kernel,
    }
}

#[test]
fn discovers_new_container_dynamically_with_disk0s3_system_recovery_present() {
    let disk = DedicatedDisk::new().unwrap();
    let plan = plan_dedicated_stub(&disk.host, &disk.limits().unwrap(), &request(&disk, 64)).unwrap();
    let mut after = disk.clone();
    after.resize(&plan).unwrap();
    let list = parse_diskutil_list(&sim::diskutil_list_plist(&after.partitions)).unwrap();
    let found = |h: &HostInfo| {
        let (c, s) = discover_new(&disk.host, &disk.partitions, h, &list, &plan)?;
        Ok::<_, InstallerError>((c.reference.clone(), c.store.clone(), s.unwrap().device.clone()))
    };
    assert_eq!(found(&after.host).unwrap(), ("disk4".into(), "disk0s4".into(), "disk0s5".into()));
    let new = after.host.containers.last_mut().unwrap();
    new.reference = "disk17".into();
    new.volumes[0].device = "disk17s1".into();
    assert_eq!(found(&after.host).unwrap().0, "disk17");
    let dupe = after.host.containers.last().unwrap().clone();
    after.host.containers.push(dupe);
    assert!(found(&after.host).is_err());
    let before = list.iter().find(|p| p.device == "disk0s3").unwrap();
    assert_eq!(before.content, "Apple_APFS_Recovery");
    #[cfg(feature = "ipsw-fetch")]
    {
        let mut h = disk.host.clone();
        h.containers[0].volumes.retain(|v| v.roles != ["Recovery"]);
        assert!(local_firmware_source(&h).is_err());
        let mut ipsw = request(&disk, 0);
        ipsw.firmware_source = StubFirmwareSource::IpswRange {
            url: "https://updates.cdn-apple.com/test.ipsw".into(),
            board_config: h.target.clone(),
        };
        assert_eq!(host_active_nsih(&h).unwrap(), sim::active_nsih());
        plan_dedicated_stub(&h, &disk.limits().unwrap(), &ipsw).unwrap();
    }
}

#[test]
#[cfg(unix)]
fn local_host_allowlist_excludes_all_user_auth_and_filevault_files() {
    use std::{fs, os::unix::fs::symlink};
    let tmp = TestDir::new();
    let make = |n: &str| FirmwareRoots {
        system: tmp.0.join(format!("{n}-sys")),
        preboot: tmp.0.join(format!("{n}-pb")),
        recovery: tmp.0.join(format!("{n}-rec")),
    };
    let src = make("host");
    let dest = make("stub");
    let put = |path: &Path, body: &[u8]| {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    };
    let active = sim::active_nsih();
    let boot = src.preboot.join("boot").join(active);
    put(&src.preboot.join("boot/active"), active.as_bytes());
    put(&boot.join("System/Library/Caches/apticket.der"), b"abc");
    put(&boot.join("usr/standalone/firmware/iBoot.img4"), b"signed firmware");
    put(&src.recovery.join("arm64eBaseSystem.dmg"), b"recovery fixture");
    put(&src.preboot.join("restore/Firmware/allowed.img4"), b"firmware");
    put(&src.preboot.join("var/db/AdminUserRecoveryInfo.plist"), b"admin-map");
    put(&src.preboot.join("var/db/CryptoUserInfo.plist"), b"forbidden fixture");
    put(&src.preboot.join("var/db/secureaccesstoken.plist"), b"forbidden fixture");
    for name in [
        "AdminUserRecoveryInfo.old",
        "CryptoUserInfo.plist",
        "AllUsersInfo.backup",
        "secureaccesstoken.plist",
        "EncryptedRoot.plist.wipekey",
        "var/private",
        "Library/private",
        "PreLoginData/private",
        "etc/private",
        "apticket.board.1234.im4m",
    ] {
        for root in [&src.recovery, &src.preboot.join("restore"), &boot.join("usr")] {
            put(&root.join(name), b"forbidden fixture");
        }
    }
    let other = "B".repeat(96);
    put(&src.preboot.join("boot").join(other).join("other"), b"inactive");
    symlink(src.preboot.join("restore/var/private"), src.preboot.join("restore/escape")).unwrap();
    for name in ["SystemVersion", "RestoreVersion", "PlatformSupport"] {
        put(&src.system.join(format!("System/Library/CoreServices/{name}.plist")), b"plist");
    }
    put(&src.system.join("usr/standalone/bootcaches.plist"), b"caches");
    populate_from_local_host(&src, &dest, active, &CancelFlag::default()).unwrap();
    for (root, rel) in [
        (&dest.preboot, "restore/Firmware/allowed.img4"),
        (&dest.preboot, "var/db/AdminUserRecoveryInfo.plist"),
        (&dest.system, "System/Library/CoreServices/SystemVersion.plist"),
        (&dest.preboot, "boot/active"),
        (&dest.recovery, "arm64eBaseSystem.dmg"),
    ] {
        assert!(root.join(rel).is_file(), "{rel}");
    }
    assert_eq!(
        fs::read(dest.preboot.join("boot").join(active).join("System/Library/Caches/apticket.der")).unwrap(),
        b"abc"
    );
    fn inspect(p: &Path) {
        for entry in std::fs::read_dir(p).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                inspect(&entry.path());
            } else {
                let bytes = std::fs::read(entry.path()).unwrap();
                assert_ne!(bytes, b"forbidden fixture");
                assert_ne!(bytes, b"inactive");
            }
        }
    }
    for root in [&dest.system, &dest.preboot, &dest.recovery] {
        inspect(root);
    }
    put(&boot.join("System/Library/Caches/apticket.der"), b"replaced");
    assert!(populate_from_local_host(&src, &make("other"), active, &CancelFlag::default()).is_err());
}

#[test]
fn step2_script_runs_bputil_permissive_before_kmutil_and_verifies_sha256() {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let mut disk = DedicatedDisk::new().unwrap();
    let plan = plan_dedicated_stub(&disk.host, &disk.limits().unwrap(), &request(&disk, 0)).unwrap();
    let summary = disk.install(&plan, &CancelFlag::default(), |_| {}).unwrap();
    assert_eq!(summary.short_1tr_cmd_raw, "sh /Volumes/MakepadOS/go.sh");
    assert!(summary.qr_payload_macho.len() <= 213);
    let files = disk.staged.values().next().unwrap();
    let step = std::str::from_utf8(&files["MakepadOS/step2.sh"]).unwrap();
    let mut tail = step;
    for check in [
        "[ \"$STUB_VG_UUID\" != \"$HOST_VG_UUID\" ]",
        "shasum -a 256",
        "bless --getBoot",
        "bputil -d -v",
        "OS Pairing Status",
        "bputil -n -v",
        "bputil -g -v",
        "Mac administrator: type its user name, then its password",
        "kmutil configure-boot",
        "bputil -d -v",
        "fuOS Image4 Hash",
    ] {
        tail = tail.split_once(check).unwrap_or_else(|| panic!("missing or out-of-order {check}")).1;
    }
    for path in ["go.sh", "MakepadOS/step2.sh"] {
        let mut child = Command::new("/bin/sh").arg("-n").stdin(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(&files[path]).unwrap();
        assert!(child.wait().unwrap().success(), "{path}");
    }
}

#[test]
fn step2_defaults_to_raw_entry_2048_and_reboots_after_countdown() {
    let mut disk = DedicatedDisk::new().unwrap();
    let plan = plan_dedicated_stub(&disk.host, &disk.limits().unwrap(), &request(&disk, 0)).unwrap();
    let summary = disk.install(&plan, &CancelFlag::default(), |_| {}).unwrap();
    assert!(summary.kmutil_raw.ends_with("--raw --entry-point 2048 --lowest-virtual-address 0"), "{}", summary.kmutil_raw);
    let files = disk.staged.values().next().unwrap();
    let step = std::str::from_utf8(&files["MakepadOS/step2.sh"]).unwrap();
    assert!(step.contains("case \"${1:-raw}\" in"), "raw is the default payload");
    assert!(step.contains("raw) IMG=") && step.contains("set -- --raw --entry-point 2048 --lowest-virtual-address 0 ;;"), "raw entry 0x800");
    assert!(step.contains("macho) IMG="), "the Mach-O stays selectable with an explicit argument");
    assert!(!step.contains("--entry-point 0 "), "no entry at 0");
    assert!(!step.contains("read -r answer") && !step.contains("[y/N]"), "no prompt before the reboot");
    let mut tail = step.split_once("fuOS Image4 Hash").expect("policy verified before the countdown").1;
    for check in [
        "echo 'Hold Power at startup to choose macOS.'\n",
        "echo 'MakepadOS is ready! Rebooting into MakepadOS in 3...'; sleep 1\n",
        "echo '2...'; sleep 1\n",
        "echo '1...'; sleep 1\n",
    ] {
        tail = tail.split_once(check).unwrap_or_else(|| panic!("missing or out-of-order {check}")).1;
    }
    assert_eq!(tail, "reboot\n", "the countdown ends in an unconditional reboot");
}

#[test]
#[cfg(unix)]
fn step2_1tr_guard_reports_actual_policy_and_cold_shutdown_steps() {
    use std::{
        io::Write,
        process::{Command, Stdio},
    };
    let mut disk = DedicatedDisk::new().unwrap();
    let plan = plan_dedicated_stub(&disk.host, &disk.limits().unwrap(), &request(&disk, 0)).unwrap();
    disk.install(&plan, &CancelFlag::default(), |_| {}).unwrap();
    let step = std::str::from_utf8(&disk.staged.values().next().unwrap()["MakepadOS/step2.sh"]).unwrap();

    let mut syntax = Command::new("/bin/sh").arg("-n").stdin(Stdio::piped()).spawn().unwrap();
    syntax.stdin.take().unwrap().write_all(step.as_bytes()).unwrap();
    assert!(syntax.wait().unwrap().success(), "step2.sh must pass sh -n");

    let fail_line = step.lines().find(|l| l.starts_with("fail()")).expect("fail helper");
    let after_policy = step.split_once("POLICY=$(bputil -d -v \"$STUB_VG_UUID\")\n").expect("POLICY capture").1;
    let guard = after_policy.split_once("if has 'Security Mode:").expect("1TR guard before Security Mode").0;
    let run_guard = |policy: &str| {
        let snippet = format!("#!/bin/sh\nset -eu\n{fail_line}\n{guard}");
        let mut child = Command::new("/bin/sh")
            .env("POLICY", policy)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(snippet.as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    };

    let fallback = run_guard("\tOS Type:\t\tFallback RecoveryOS\n\tOS Pairing Status:\tPaired\n");
    assert_eq!(fallback.status.code(), Some(1));
    let err = String::from_utf8_lossy(&fallback.stderr);
    for expected in [
        "OS Pairing Status:\tPaired",
        "OS Type:\t\tFallback RecoveryOS",
        "paired One True Recovery (1TR)",
        "kmutil configure-boot",
        "warm Restart or post-panic boot enters Fallback RecoveryOS",
        "full Shut Down (NOT Restart)",
        "wait ~2 seconds",
        "Hold Power until \"Loading startup options...\"",
        "Options -> Utilities -> Terminal",
        "rerun this script",
    ] {
        assert!(err.contains(expected), "missing {expected:?} in:\n{err}");
    }

    let unpaired = run_guard("OS Type: macOS\nOS Pairing Status: Unpaired\n");
    assert_eq!(unpaired.status.code(), Some(1));
    let unpaired_err = String::from_utf8_lossy(&unpaired.stderr);
    assert!(unpaired_err.contains("OS Type: macOS"), "{unpaired_err}");
    assert!(unpaired_err.contains("OS Pairing Status: Unpaired"), "{unpaired_err}");

    let empty = run_guard("");
    assert_eq!(empty.status.code(), Some(1));
    let empty_err = String::from_utf8_lossy(&empty.stderr);
    assert!(empty_err.contains("OS Pairing Status: (not reported)"), "{empty_err}");
    assert!(empty_err.contains("OS Type: (not reported)"), "{empty_err}");
    assert!(empty_err.contains("Shut Down (NOT Restart)"), "{empty_err}");

    for valid_policy in [
        "\tOS Type:\t\tOne True RecoveryOS\n\tOS Pairing Status:\tPaired\n",
        "OS Type: 1TR\nOS Pairing Status: Paired\n",
    ] {
        let ok = run_guard(valid_policy);
        assert!(ok.status.success(), "expected pass for {valid_policy:?}, stderr: {}", String::from_utf8_lossy(&ok.stderr));
        assert!(ok.stderr.is_empty());
    }
}

#[test]
fn rejects_changed_resize_plan_before_simulating_any_partition_mutation() {
    let mut disk = DedicatedDisk::new().unwrap();
    let original = disk.clone();
    let reviewed = plan_dedicated_stub(&disk.host, &disk.limits().unwrap(), &request(&disk, 64)).unwrap();
    for field in 0..5 {
        let mut changed = reviewed.clone();
        match field {
            0 => changed.boot_store = disk.partitions[2].device.clone(),
            1 => changed.container_fingerprint[0] ^= 1,
            2 => changed.store_bytes += 1,
            3 => changed.stub_size_bytes += 1,
            _ => changed.new_boot_store_bytes += RESIZE_ALIGN_BYTES,
        }
        assert!(disk.install(&changed, &CancelFlag::default(), |_| {}).is_err());
        assert_eq!(disk.partitions, original.partitions);
        assert_eq!(disk.host, original.host);
        assert!(disk.operations.is_empty());
    }
}

#[test]
fn store_identity_is_bound_to_the_marked_stub_and_adjacent_partition_uuid() {
    let mut disk = DedicatedDisk::new().unwrap();
    let plan = plan_dedicated_stub(&disk.host, &disk.limits().unwrap(), &request(&disk, 64)).unwrap();
    disk.install(&plan, &CancelFlag::default(), |_| {}).unwrap();
    let c = disk.host.containers.last().unwrap();
    let stub = stub_info(c, &disk.host.boot_volume).unwrap();
    let marker = marker(&stub, &disk.partitions[2], Some(&disk.partitions[3]), &disk.host.macos_build);
    let mut parts = disk.partitions.clone();
    parts[3].uuid = "90000000-0000-4000-8000-000000000099".into();
    assert!(matches!(uninstall_inventory(&disk.host, c, &parts, &marker), Err(InstallerError::ElevatedRejected(_))));
    parts.swap(2, 3);
    assert!(uninstall_inventory(&disk.host, c, &parts, &marker).is_err());
    let synthetic = sim::diskutil_list_plist(&parts);
    let duplicate = synthetic.replace(&parts[3].uuid, &parts[2].uuid);
    assert!(parse_diskutil_list(&duplicate).is_err());
}

#[test]
fn cancelling_phase1_discards_both_new_partitions_and_clears_password() {
    let mut disk = DedicatedDisk::new().unwrap();
    let plan = plan_dedicated_stub(&disk.host, &disk.limits().unwrap(), &request(&disk, 64)).unwrap();
    for percent in [25, 50, 80, 95] {
        let original = disk.clone();
        let cancel = CancelFlag::default();
        let res = disk.install(&plan, &cancel, |event| {
            if event.percent == percent {
                cancel.cancel();
            }
        });
        assert!(matches!(res, Err(InstallerError::Cancelled)));
        assert_eq!(disk.partitions, original.partitions);
        assert_eq!(disk.host, original.host);
        assert!(disk.staged.is_empty());
    }
    let mut password = *b"fixture";
    let cancel = CancelFlag::default();
    cancel.cancel();
    assert!(execute_dedicated_phase1(&plan, Some(&mut password), &cancel, |_| {}).is_err());
    assert_eq!(password, [0; 7]);
    let mut events = Vec::new();
    disk.install(&plan, &CancelFlag::default(), |event| events.push(event.percent)).unwrap();
    assert_eq!(events.first(), Some(&0));
    assert_eq!(events.last(), Some(&100));
    assert!(events.windows(2).all(|p| p[0] < p[1]));
    assert_eq!(disk.partitions[3].size, 64 << 30);
    assert_eq!(disk.partitions[3].content, store_type_guid());
    assert_eq!(disk.staged.len(), 2);
}

#[test]
fn phase1_rollback_witness_accepts_each_partial_step_and_rejects_preexisting_or_mutated_targets() {
    for size in [0, 64] {
        let disk = DedicatedDisk::new().unwrap();
        let plan = plan_dedicated_stub(&disk.host, &disk.limits().unwrap(), &request(&disk, size)).unwrap();
        let mut new = disk.clone();
        new.resize(&plan).unwrap();
        let w = mint_rollback_witness(&disk.host, &disk.partitions, &new.host, &new.partitions, &plan).unwrap();
        let check = |w: &Phase1RollbackWitness, disk: &DedicatedDisk| {
            check_rollback_stub_container(w, &disk.host, &disk.partitions)
        };
        check(&w, &new).unwrap();
        new.create_roles(&w.stub_container_ref).unwrap();
        for n in 1..=4 {
            let mut partial = new.clone();
            let c = partial.host.containers.last_mut().unwrap();
            c.volumes.truncate(n);
            for v in &mut c.volumes {
                v.mount_point.clear();
                if !v.group.is_empty() {
                    v.group = w.stub_initial_sys_uuid.clone();
                }
            }
            check(&w, &partial).unwrap();
        }
        for field in 0..4 {
            let mut prior = w.clone();
            match field {
                0 => prior.before_container_refs.insert(w.stub_container_ref.clone()),
                1 => prior.before_store_devices.insert(w.stub_physical_store.clone()),
                2 => prior.before_partition_devices.insert(w.stub_physical_store.clone()),
                _ => prior.before_partition_uuids.insert(w.stub_partition_uuid.clone()),
            };
            assert!(check(&prior, &new).is_err(), "preexisting field {field}");
        }
        for field in 0..11 {
            let mut later = new.clone();
            let c = later.host.containers.last_mut().unwrap();
            match field {
                0 => later.partitions[2].uuid = disk.partitions[0].uuid.clone(),
                1 => later.partitions[2].content = "Apple_APFS_ISC".into(),
                2 => later.host.containers[0].ceiling += 1,
                3 => later.partitions.swap(1, 2),
                4 => c.volumes[0].uuid = disk.host.boot_volume.uuid.clone(),
                5 => c.volumes.push(c.volumes[0].clone()),
                6 => c.volumes[2].roles = vec!["VM".into()],
                7 => c.volumes[1].uuid = c.volumes[0].uuid.clone(),
                8 => c.volumes[3].device = c.volumes[2].device.clone(),
                9 => c.ceiling += 1,
                _ => later.partitions[2].size -= 1,
            }
            assert!(check(&w, &later).is_err(), "mutated field {field}");
        }
        if let Some(s) = &w.store_partition {
            for field in 0..6 {
                let mut later = new.clone();
                let mut prior = w.clone();
                match field {
                    0 => later.partitions[3].size += 1,
                    1 => later.partitions[3].content = "Apple_APFS".into(),
                    2 => later.partitions[3].uuid = disk.partitions[0].uuid.clone(),
                    3 => later.host.containers[1].store = s.device.clone(),
                    4 => {
                        prior.before_partition_devices.insert(s.device.clone());
                    }
                    _ => {
                        prior.before_partition_uuids.insert(s.partition_uuid.clone());
                    }
                }
                assert!(check(&prior, &later).is_err(), "mutated Store {field}");
            }
            let mut extra = new.partitions.clone();
            extra.insert(3, disk.partitions[0].clone());
            assert!(mint_rollback_witness(&disk.host, &disk.partitions, &new.host, &extra, &plan).is_err());
        }
    }
}

#[test]
fn sim_phase1_and_clean_reclaim_roundtrip_leaves_zero_os_mutations() {
    for size in [0, 64] {
        let original = DedicatedDisk::new().unwrap();
        let mut disk = original.clone();
        let plan = plan_dedicated_stub(&disk.host, &disk.limits().unwrap(), &request(&disk, size)).unwrap();
        disk.install(&plan, &CancelFlag::default(), |_| {}).unwrap();
        let uninstall = disk.plan_uninstall(&disk.host.containers.last().unwrap().reference).unwrap();
        assert_eq!(uninstall.store.is_some(), size != 0);
        let mut stale = uninstall.clone();
        stale.partition_uuid = original.partitions[0].uuid.clone();
        assert!(disk.uninstall(&stale).is_err());
        let start = disk.operations.len();
        disk.uninstall(&uninstall).unwrap();
        let mut order = vec!["restore macOS startup disk"];
        if size > 0 {
            order.push("eraseVolume free free");
        }
        order.extend(["deleteContainer", "resizeContainer 0"]);
        assert_eq!(&disk.operations[start..], order);
        assert_eq!(disk.partitions, original.partitions);
        assert_eq!(disk.host.containers, original.host.containers);
        assert_eq!(disk.host.default_boot_device, original.host.default_boot_device);
        assert_eq!(disk.host.container_fingerprint, original.host.container_fingerprint);
        assert!(disk.staged.is_empty());
        assert!(disk.uninstall(&uninstall).is_err());
    }
}

#[test]
#[cfg(target_os = "macos")]
fn phase1_transfer_pins_the_copied_tree_and_observes_cancellation() {
    use std::{
        fs,
        os::unix::fs::{symlink, MetadataExt},
    };
    let src = TestDir::new();
    let dst = TestDir::new();
    let owner = fs::metadata(&src.0).unwrap().uid();
    let file = src.0.join("recovery/BaseSystem.chunklist");
    fs::create_dir(src.0.join("recovery")).unwrap();
    fs::write(&file, b"checked artifact").unwrap();
    let digest = |dest| elevated::phase1_transfer_digest(&src.0, dest, owner);
    let authorized = digest(None).unwrap();
    assert_eq!(digest(Some(&dst.0)).unwrap(), authorized);
    fs::write(&file, b"changed after review").unwrap();
    assert_ne!(digest(None).unwrap(), authorized);
    assert_eq!(fs::read(dst.0.join("recovery/BaseSystem.chunklist")).unwrap(), b"checked artifact");
    symlink(&file, src.0.join(STAGE1_BIN)).unwrap();
    assert!(digest(None).is_err());

    let cancel = CancelFlag::default();
    let hold = cancel.hold_transfer(&src.0).unwrap();
    let child = CancelFlag::watch_transfer(&src.0).unwrap();
    child.check().unwrap();
    cancel.cancel();
    assert_eq!(child.check(), Err(InstallerError::Cancelled));
    drop(child);
    drop(hold);
    assert!(CancelFlag::watch_transfer(&src.0).is_err());
}


fn installed_update_disk() -> (DedicatedDisk, DedicatedStage1UpdateRequest) {
    let mut disk = DedicatedDisk::new().unwrap();
    let req = request(&disk, 16);
    let plan = plan_dedicated_stub(&disk.host, &disk.limits().unwrap(), &req).unwrap();
    disk.install(&plan, &CancelFlag::default(), |_| {}).unwrap();
    let update = DedicatedStage1UpdateRequest { stub_name: req.stub_name, raw: req.raw, macho: req.macho, kernel: req.kernel };
    assert!(disk.inspect_blessed_stub().is_none());
    disk.blessed_coih = true;
    (disk, update)
}

#[test]
fn blessed_dedicated_stub_updates_stage1_in_place_without_resize_or_rebless() {
    let (mut disk, mut req) = installed_update_disk();
    let dir = TestDir::new();
    let (mut raw, mut macho) = sim::stage1_pair();
    raw[0xc010] = 11;
    macho[0xc010] = 11;
    let payload = |name, bytes: &[u8], kind| {
        let path = dir.0.join(name);
        std::fs::write(&path, bytes).unwrap();
        verify_payload_file(&path, kind).unwrap()
    };
    req.raw = payload(STAGE1_BIN, &raw, PayloadKind::Stage1Raw);
    req.macho = Some(payload(STAGE1_MACHO, &macho, PayloadKind::Stage1Macho));
    let before = disk.clone();
    let info = disk.inspect_blessed_stub().unwrap();
    let plan = disk.plan_stage1_update(&req).unwrap();
    let result = disk.update_stage1(&plan).unwrap();
    assert_eq!(result.short_1tr_cmd_raw, format!("sh /Volumes/{}/go.sh", req.stub_name));
    assert_eq!(&disk.operations[before.operations.len()..], ["update stage1"]);
    assert_eq!(disk.host, before.host);
    assert_eq!(disk.partitions, before.partitions);
    for dev in [&info.system_device, &info.data_device] {
        let root = &disk.staged[dev];
        assert_eq!(root["MakepadOS/makepad-stage1.bin"], raw);
        assert_eq!(root["MakepadOS/makepad-stage1.macho"], macho);
        assert!(std::str::from_utf8(&root["MakepadOS/step2.sh"]).unwrap().contains(&hex(&req.raw.sha256)));
        assert_eq!(root["MakepadOS/.makepados-stub-container"], before.staged[dev]["MakepadOS/.makepados-stub-container"]);
    }
}

#[test]
fn blessed_stub_update_rejects_marker_mismatch_and_host_boot_group() {
    let (mut disk, req) = installed_update_disk();
    let before = disk.clone();
    let plan = disk.plan_stage1_update(&req).unwrap();
    for at in 0..3 {
        let mut changed = plan.clone();
        match at {
            0 => changed.container_fingerprint[0] ^= 1,
            1 => changed.marker_record.push(' '),
            _ => changed.stub.stub_vg_uuid = disk.host.boot_volume.group.clone(),
        }
        assert!(matches!(disk.update_stage1(&changed), Err(InstallerError::ElevatedRejected(_))));
    }
    disk.blessed_coih = false;
    assert!(disk.update_stage1(&plan).is_err());
    assert_eq!(disk.staged, before.staged);
    assert_eq!(disk.operations, before.operations);
}

#[test]
fn elevated_validate_accepts_update_dedicated_stub_stage1_and_requires_digests() {
    let h = sim::host().unwrap();
    let mut req = PrivilegedOpRequest::new(&h, "UpdateDedicatedStubStage1", DEFAULT_STUB_NAME, sim::TARGET_GROUP).unwrap();
    req.staging_digest = Some("a".repeat(64));
    req.review_digest = Some("b".repeat(64));
    elevated::validate(&req, &h).unwrap();
    for invalid in [PrivilegedOpRequest { staging_digest: None, ..req.clone() },
        PrivilegedOpRequest { review_digest: None, ..req.clone() },
        PrivilegedOpRequest { target_uuid_or_group: h.boot_volume.group.clone(), ..req }] {
        assert!(matches!(elevated::validate(&invalid, &h), Err(InstallerError::ElevatedRejected(_))));
    }
}
