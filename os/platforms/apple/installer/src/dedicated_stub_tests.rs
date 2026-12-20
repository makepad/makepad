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
        store: None,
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
fn step2_script_runs_kmutil_before_the_bputil_fallback_and_verifies_sha256() {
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
        "[ \"$(info \"$SYS_MOUNT\" Internal)\" = true ]",
        "shasum -a 256",
        "bless --getBoot",
        "bputil -d -v",
        "OS Pairing Status",
        "Unrecognized LocalPolicy security mode",
        "Enter your Mac username and password when asked, then y to confirm.",
        "if ! configure \"$@\"; then",
        "[ \"$FULL\" = 1 ] || fail",
        "bputil -n -v",
        "bputil -g -v",
        "configure \"$@\" || fail",
        "bputil -d -v",
        "Permissive",
        "fuOS Image4 Hash",
        "[[:xdigit:]]{96}",
    ] {
        tail = tail.split_once(check).unwrap_or_else(|| panic!("missing or out-of-order {check}")).1;
    }
    assert_eq!(step.matches("kmutil configure-boot -v \"$SYS_MOUNT\" -c \"$IMG\" \"$@\"").count(), 1);
    for path in ["go.sh", "MakepadOS/step2.sh"] {
        let mut child = Command::new("/bin/sh").arg("-n").stdin(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(&files[path]).unwrap();
        assert!(child.wait().unwrap().success(), "{path}");
    }
}

#[test]
fn step2_defaults_to_raw_entry_2048_and_reboots_after_one_ready_line() {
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
    let tail = step.split_once("fuOS Image4 Hash").expect("policy verified before the reboot").1;
    let tail = tail.split_once("Rerun go.sh.'\n").expect("verification failure message").1;
    assert_eq!(
        tail,
        "say \"$C_GRN\" 'MakepadOS is ready. Rebooting in 3s... (Hold Power at startup to boot macOS.)'\nsleep 3\nreboot\n",
        "one ready line, then an unconditional reboot"
    );
    let says = step.lines().filter(|l| l.starts_with("say ") || l.starts_with("echo ")).count();
    assert_eq!(says, 3, "a happy run prints the title, the prompt hint and the ready line");
}

#[test]
#[cfg(unix)]
fn step2_1tr_guard_fails_in_one_actionable_line_outside_paired_recovery() {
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

    let helper = |name: &str| step.lines().find(|l| l.starts_with(name)).unwrap_or_else(|| panic!("{name} helper"));
    let after_policy = step.split_once("POLICY=$(bputil -d -v \"$STUB_VG_UUID\" || true)\n").expect("POLICY capture").1;
    let guard = after_policy.split_once("FULL=0\n").expect("1TR guard before the security mode").0;
    let run_guard = |policy: &str| {
        let snippet = format!("#!/bin/sh\nset -eu\n{}\n{}\n{guard}", helper("fail()"), helper("has_in()"));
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

    for refused in [
        "\tOS Type:\t\tFallback RecoveryOS\n\tOS Pairing Status:\tPaired\n",
        "OS Type: macOS\nOS Pairing Status: Unpaired\n",
        "OS Type: One True RecoveryOS\nOS Pairing Status: Unpaired\n",
        "",
    ] {
        let out = run_guard(refused);
        assert_eq!(out.status.code(), Some(1), "{refused:?}");
        assert!(out.stdout.is_empty());
        assert_eq!(
            String::from_utf8_lossy(&out.stderr),
            "Not in paired Recovery. Shut down (not Restart), hold Power for Options, and rerun go.sh.\n"
        );
    }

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
    let transfer_store = src.0.join(STORE_IMAGE_RAW);
    fs::write(&transfer_store, b"reviewed Store").unwrap();
    let with_store = digest(None).unwrap();
    fs::write(&transfer_store, b"modified Store").unwrap();
    assert_ne!(digest(None).unwrap(), with_store);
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
    let update = DedicatedStage1UpdateRequest {
        stub_name: req.stub_name, raw: req.raw, macho: req.macho, kernel: req.kernel, store: req.store, refresh_firmware: false,
    };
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
    assert!(info.is_startup_disk && !plan.set_startup && !plan.needs_owner_password(), "the stub already starts by default");
    let result = disk.update_stage1(&plan, &CancelFlag::default(), |_| {}).unwrap();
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
        assert!(matches!(disk.update_stage1(&changed, &CancelFlag::default(), |_| {}), Err(InstallerError::ElevatedRejected(_))));
    }
    disk.blessed_coih = false;
    assert!(disk.update_stage1(&plan, &CancelFlag::default(), |_| {}).is_err());
    assert_eq!(disk.staged, before.staged);
    assert_eq!(disk.operations, before.operations);
}

#[test]
fn elevated_validate_accepts_both_stub_update_verbs_and_requires_digests() {
    let h = sim::host().unwrap();
    for op in ["UpdateDedicatedStubStage1", "RefreshDedicatedStubFirmware"] {
        let mut req = PrivilegedOpRequest::new(&h, op, DEFAULT_STUB_NAME, sim::TARGET_GROUP).unwrap();
        req.staging_digest = Some("a".repeat(64));
        req.review_digest = Some("b".repeat(64));
        elevated::validate(&req, &h).unwrap();
        for invalid in [PrivilegedOpRequest { staging_digest: None, ..req.clone() },
            PrivilegedOpRequest { review_digest: None, ..req.clone() },
            PrivilegedOpRequest { target_uuid_or_group: h.boot_volume.group.clone(), ..req }] {
            assert!(matches!(elevated::validate(&invalid, &h), Err(InstallerError::ElevatedRejected(_))), "{op}");
        }
    }
    let mut sync = PrivilegedOpRequest::new(&h, "SyncHostCompanionAssets", DEFAULT_STUB_NAME, sim::TARGET_GROUP).unwrap();
    sync.review_digest = Some("c".repeat(64));
    elevated::validate(&sync, &h).unwrap();
    for invalid in [
        PrivilegedOpRequest { review_digest: None, ..sync.clone() },
        PrivilegedOpRequest { staging_digest: Some("d".repeat(64)), ..sync.clone() },
        PrivilegedOpRequest { target_uuid_or_group: h.boot_volume.group.clone(), ..sync },
    ] {
        assert!(matches!(elevated::validate(&invalid, &h), Err(InstallerError::ElevatedRejected(_))));
    }
}

/// The physical disk outside the stub's volumes: the partition table (with the Store's
/// identity and size) and the whole macOS container.
fn outside_stub(disk: &DedicatedDisk) -> (Vec<PhysicalPartition>, ApfsContainer, [u8; 32]) {
    (disk.partitions.clone(), disk.host.containers[0].clone(), disk.host.container_fingerprint)
}

fn macos_as_startup(disk: &mut DedicatedDisk) -> String {
    let macos = format!("/dev/{}", booted_system(&disk.host).unwrap().device);
    disk.host.default_boot_device = Some(macos.clone());
    macos
}

#[test]
fn stale_firmware_shows_in_the_marker_build_and_in_the_system_version() {
    let (mut disk, _) = installed_update_disk();
    let stub = disk.inspect_blessed_stub().unwrap();
    assert_eq!((stub.macos_build.as_str(), stub.macos_version.as_deref()), (disk.host.macos_build.as_str(), None));
    assert!(!stub.firmware_stale(&disk.host), "set up from the running macOS");
    let mounted = ExistingBlessedStub { macos_version: Some(disk.host.macos_version.clone()), ..stub.clone() };
    assert!(!mounted.firmware_stale(&disk.host));
    disk.update_macos("26.2", "25C56");
    let stub = disk.inspect_blessed_stub().unwrap();
    assert_eq!(stub.macos_build, "25B78", "the marker keeps the build the firmware came from");
    assert!(stub.firmware_stale(&disk.host), "an unmounted System volume: the marker's build tells");
    assert!(mounted.firmware_stale(&disk.host), "a mounted one: its SystemVersion.plist tells too");
    let same_build = ExistingBlessedStub { macos_build: "25C56".into(), ..mounted };
    assert!(same_build.firmware_stale(&disk.host), "either difference is enough");
}

#[test]
fn firmware_refresh_rebuilds_the_stub_in_place_and_selects_it_without_touching_store_or_macos() {
    let (mut disk, mut req) = installed_update_disk();
    let old = disk.inspect_blessed_stub().unwrap();
    assert_eq!(old.store_bytes, 16 << 30);
    disk.update_macos("26.2", "25C56");
    let macos = macos_as_startup(&mut disk);
    let before = disk.clone();
    req.refresh_firmware = true;
    let plan = disk.plan_stage1_update(&req).unwrap();
    assert!(plan.set_startup && plan.needs_owner_password());
    let refresh = plan.refresh.as_ref().unwrap();
    assert_eq!((refresh.macos_version.as_str(), refresh.macos_build.as_str()), ("26.2", "25C56"));
    assert_eq!(refresh.source, local_firmware_source(&disk.host).unwrap());
    let mut events = Vec::new();
    let summary = disk.update_stage1(&plan, &CancelFlag::default(), |e| events.push((e.percent, e.phase))).unwrap();
    assert_eq!(summary.short_1tr_cmd_raw, format!("sh /Volumes/{}/go.sh", req.stub_name));
    assert!(events.windows(2).all(|p| p[0].0 < p[1].0) && events.last().unwrap().0 == 100);
    assert!(events.iter().any(|(_, phase)| phase == "Refreshing macOS 26.2 firmware"));
    assert_eq!(
        &disk.operations[before.operations.len()..],
        ["restore macOS startup disk", "recreate stub volumes", "create role volumes", "populate stub", "bless --setBoot"]
    );
    assert_eq!(outside_stub(&disk), outside_stub(&before), "Store, partition table and Macintosh HD are untouched");
    assert_eq!(disk.host.containers.len(), before.host.containers.len());
    let c = disk.host.containers.iter().find(|c| c.reference == old.container_ref).unwrap();
    assert_eq!((c.store.as_str(), c.ceiling), (before.partitions[2].device.as_str(), before.partitions[2].size));
    let stub = stub_info(c, &disk.host.boot_volume).unwrap();
    assert_ne!(stub.stub_vg_uuid, old.stub_vg_uuid, "a new volume group has no LocalPolicy of an older macOS");
    assert_eq!(disk.host.default_boot_device, Some(format!("/dev/{}", stub.system_device)));
    assert_ne!(disk.host.default_boot_device.as_deref(), Some(macos.as_str()));
    assert!(disk.inspect_blessed_stub().is_none(), "the new group still needs its Recovery step");
    disk.blessed_coih = true;
    let now = disk.inspect_blessed_stub().unwrap();
    assert_eq!((now.macos_build.as_str(), now.stub_bytes, now.store_bytes), ("25C56", old.stub_bytes, old.store_bytes));
    assert!(now.is_startup_disk && !now.firmware_stale(&disk.host));
    for dev in [&stub.system_device, &stub.data_device] {
        let root = &disk.staged[dev];
        let step = std::str::from_utf8(&root["MakepadOS/step2.sh"]).unwrap();
        assert!(step.contains(&stub.stub_vg_uuid.to_uppercase()) && !step.contains(&old.stub_vg_uuid.to_uppercase()));
        assert!(step.contains("command -v sha256 ") && step.contains("sha256sum"));
        let record = std::str::from_utf8(&root["MakepadOS/.makepados-stub-container"]).unwrap();
        assert!(record.contains("25C56") && record.contains(&before.partitions[3].uuid), "{record}");
    }
    assert_eq!(disk.staged.len(), 2, "nothing of the old group is left staged");
    disk.plan_uninstall(&old.container_ref).unwrap();
}

#[test]
fn payload_update_selects_makepados_when_macos_was_the_startup_disk() {
    let (mut disk, req) = installed_update_disk();
    macos_as_startup(&mut disk);
    let before = disk.clone();
    let stub = disk.inspect_blessed_stub().unwrap();
    assert!(!stub.is_startup_disk && !stub.firmware_stale(&disk.host));
    let plan = disk.plan_stage1_update(&req).unwrap();
    assert!(plan.refresh.is_none() && plan.set_startup && plan.needs_owner_password());
    disk.update_stage1(&plan, &CancelFlag::default(), |_| {}).unwrap();
    assert_eq!(&disk.operations[before.operations.len()..], ["bless --setBoot", "update stage1"]);
    assert_eq!(disk.host.default_boot_device, Some(format!("/dev/{}", stub.system_device)), "Recovery is the stub's own");
    assert_eq!(outside_stub(&disk), outside_stub(&before));
    assert_eq!(disk.host.containers, before.host.containers, "no volume changed");
    assert!(disk.inspect_blessed_stub().is_some_and(|s| s.is_startup_disk && s.stub_vg_uuid == stub.stub_vg_uuid));
    for dev in [&stub.system_device, &stub.data_device] {
        let step = std::str::from_utf8(&disk.staged[dev]["MakepadOS/step2.sh"]).unwrap();
        assert!(step.contains("command -v sha256 ") && step.contains("verify_sha256 \"$IMG\" \"$SHA\""));
        assert!(std::str::from_utf8(&disk.staged[dev]["go.sh"]).unwrap().contains("MakepadOS/step2.sh"));
    }
    assert!(disk.update_stage1(&plan, &CancelFlag::default(), |_| {}).is_err(), "a second run needs its own review");
    assert!(!disk.plan_stage1_update(&req).unwrap().set_startup);
}

#[test]
fn cancelled_or_refused_update_changes_nothing_on_the_disk() {
    for refresh_firmware in [false, true] {
        let (mut disk, mut req) = installed_update_disk();
        disk.update_macos("26.2", "25C56");
        macos_as_startup(&mut disk);
        req.refresh_firmware = refresh_firmware;
        let plan = disk.plan_stage1_update(&req).unwrap();
        let original = disk.clone();
        let unchanged = |disk: &DedicatedDisk| {
            assert_eq!((&disk.host, &disk.partitions), (&original.host, &original.partitions));
            assert_eq!((&disk.staged, &disk.operations, disk.blessed_coih), (&original.staged, &original.operations, true));
        };
        let mut steps = Vec::new();
        disk.clone().update_stage1(&plan, &CancelFlag::default(), |e| steps.push(e.percent)).unwrap();
        assert!(steps.len() >= 4, "{steps:?}");
        for percent in &steps[..steps.len() - 1] {
            let cancel = CancelFlag::default();
            let result = disk.update_stage1(&plan, &cancel, |e| {
                if e.percent == *percent {
                    cancel.cancel();
                }
            });
            assert_eq!(result, Err(InstallerError::Cancelled), "cancelled at {percent}%");
            unchanged(&disk);
        }
        let mut other_macos = plan.clone();
        match &mut other_macos.refresh {
            Some(r) => r.macos_build = "25B78".into(),
            None => other_macos.set_startup = false,
        }
        let mut moved_store = plan.clone();
        moved_store.store_bytes += 1;
        for changed in [other_macos, moved_store] {
            assert!(matches!(disk.update_stage1(&changed, &CancelFlag::default(), |_| {}), Err(InstallerError::ElevatedRejected(_))));
            unchanged(&disk);
        }
        // A payload that changed since review stops the update before anything is published.
        let dir = TestDir::new();
        let path = dir.0.join(STAGE1_BIN);
        std::fs::write(&path, sim::stage1_pair().0).unwrap();
        let mut from_file = req.clone();
        from_file.raw = verify_payload_file(&path, PayloadKind::Stage1Raw).unwrap();
        let reviewed = disk.plan_stage1_update(&from_file).unwrap();
        std::fs::write(&path, sim::kernel_image()).unwrap();
        assert!(disk.update_stage1(&reviewed, &CancelFlag::default(), |_| {}).is_err());
        unchanged(&disk);
    }
}

#[test]
fn full_install_and_update_replace_only_the_owned_store() {
    let mut disk = DedicatedDisk::new().unwrap();
    let mut req = request(&disk, 16);
    req.store = sim::payloads().store;
    let plan = plan_dedicated_stub(&disk.host, &disk.limits().unwrap(), &req).unwrap();
    disk.install(&plan, &CancelFlag::default(), |_| {}).unwrap();
    let read = |disk: &DedicatedDisk, key: &str| {
        host_assets::read_kv_from_raw_store_image((**disk.store_image.as_ref().unwrap()).clone(), key).unwrap()
    };
    assert_eq!(read(&disk, "/boot/active_slot"), b"A");
    assert_eq!(read(&disk, "/boot/slot_a/Image"), sim::kernel_image());
    assert_eq!(read(&disk, "/etc/boot-app"), b"wm");
    let conf = String::from_utf8(read(&disk, "/etc/desk-link.conf")).unwrap();
    assert!(conf.starts_with("enabled = on\n"));
    assert!(conf.lines().any(|line| line == "codec = h265"));
    let parts = disk.partitions.clone();
    disk.blessed_coih = true;
    let mut update = DedicatedStage1UpdateRequest { stub_name: req.stub_name, raw: req.raw, macho: req.macho,
        kernel: None, store: req.store, refresh_firmware: false };
    let dir = TestDir::new();
    let path = dir.0.join(STORE_IMAGE_RAW);
    std::fs::write(&path, host_assets::format_empty_store_image(32)).unwrap();
    host_assets::put_kv_into_store_file(&path, &[("/sys/build", b"updated")]).unwrap();
    update.store = Some(verify_payload_file(&path, PayloadKind::StoreImage).unwrap());
    let reviewed = disk.plan_stage1_update(&update).unwrap();
    let digest = crate::dedicated_update::review(&reviewed);
    for change in 0..3 {
        let mut other = reviewed.clone();
        match change {
            0 => other.store.as_mut().unwrap().sha256[0] ^= 1,
            1 => other.store.as_mut().unwrap().len -= 1,
            _ => other.store = None,
        }
        assert_ne!(digest, crate::dedicated_update::review(&other));
    }
    let old = disk.store_image.clone();
    std::fs::write(&path, host_assets::format_empty_store_image(32)).unwrap();
    assert!(disk.update_stage1(&reviewed, &CancelFlag::default(), |_| {}).is_err());
    assert_eq!(old, disk.store_image);
    host_assets::put_kv_into_store_file(&path, &[("/sys/build", b"updated")]).unwrap();
    disk.update_stage1(&reviewed, &CancelFlag::default(), |_| {}).unwrap();
    assert_eq!(read(&disk, "/sys/build"), b"updated");
    assert_eq!(disk.partitions, parts);
}

#[test]
fn store_flash_requires_the_owned_internal_partition_type_and_capacity() {
    let (disk, _) = installed_update_disk();
    let owned = disk.plan_uninstall(&disk.inspect_blessed_stub().unwrap().container_ref).unwrap();
    let p = owned.store.unwrap().partition;
    let guid = store_type_guid();
    let props = vec![
        ("Content", Plist::Str(guid.clone())), ("PartitionType", Plist::Str(guid.to_ascii_lowercase())),
        ("ParentWholeDisk", Plist::Str(p.whole_disk.clone())), ("DeviceIdentifier", Plist::Str(p.device.clone())),
        ("DiskUUID", Plist::Str(p.uuid.clone())), ("TotalSize", Plist::Int(p.size.into())),
        ("Internal", Plist::Bool(true)), ("WholeDisk", Plist::Bool(false)),
    ];
    let check = |props: Vec<(&str, Plist)>, n| crate::store_image::check_slice(&p, &disk.host,
        &Plist::Dict(props.into_iter().map(|(k, v)| (k.into(), v)).collect()), n);
    check(props.clone(), p.size).unwrap();
    assert!(check(props.clone(), p.size + 1).is_err());
    let mut missing_type = props.clone();
    missing_type.retain(|(key, _)| *key != "PartitionType");
    check(missing_type, 4096).unwrap();
    for (field, bad) in [("Content", Plist::Str("Apple_APFS".into())), ("PartitionType", Plist::Str("Apple_Boot".into())),
        ("Internal", Plist::Bool(false)), ("DiskUUID", Plist::Str(owned.partition_uuid.clone())),
        ("DeviceIdentifier", Plist::Str(owned.boot_store.clone()))] {
        let mut changed = props.clone();
        changed.iter_mut().find(|(k, _)| *k == field).unwrap().1 = bad;
        assert!(check(changed, 4096).is_err());
    }
}
