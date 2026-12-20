//! Deterministic fixtures shared by the GUI, CLI and integration tests.
use crate::{apfs::*, host::*, InstallerError, Result};
use makepad_os_core::{ arm64::branch_to, ota::Sha256};
use makepad_os_apple_core::apple_macho::STAGE1_VMA_BASE;

pub(crate) const HOST_GROUP: &str = "10000000-0000-4000-8000-000000000001";
pub(crate) const TARGET_GROUP: &str = "20000000-0000-4000-8000-000000000008";
pub const SIM_PING_DETAIL: u32 = (0x8132 << 16)
    | crate::usb_companion::PING_CAP_REPORTED
    | crate::usb_companion::PING_CAP_HOTLOAD_OK
    | crate::usb_companion::PING_CAP_AP_WDT_OK
    | 2;
pub const USB_PATH: &str = "sim://MAKEPAD1";
pub(crate) fn inventory_plist() -> String {
    let volumes = [
        (1, "Macintosh HD", "System", HOST_GROUP, "/", true),
        (2, "Preboot", "Preboot", "", "/System/Volumes/Preboot", false),
        (3, "Recovery", "Recovery", "", "", false),
        (4, "VM", "VM", "", "/System/Volumes/VM", false),
        (5, "Macintosh HD - Data", "Data", HOST_GROUP, "/System/Volumes/Data", false),
        (6, "Update", "Update", "", "/System/Volumes/Update", false),
        (7, DEFAULT_VOLUME, "System", TARGET_GROUP, "/Volumes/MakepadOS-Boot", true),
        (8, "MakepadOS-Boot - Data", "Data", TARGET_GROUP, "/Volumes/MakepadOS-Boot - Data", false),
    ];
    let mut xml = String::from(
        r#"<plist version="1.0"><dict><key>Containers</key><array><dict>
<key>ContainerReference</key><string>disk3</string><key>DesignatedPhysicalStore</key><string>disk0s2</string>
<key>CapacityCeiling</key><integer>494384795648</integer><key>CapacityFree</key><integer>195743386009</integer>
<key>Volumes</key><array>"#,
    );
    for (n, name, role, group, mount, sealed) in volumes {
        let uuid = if role == "Data" { group.into() } else { format!("30000000-0000-4000-8000-{n:012X}") };
        let flag = if sealed { "true" } else { "false" };
        xml+=&format!("<dict><key>Name</key><string>{name}</string><key>DeviceIdentifier</key><string>disk3s{n}</string>
<key>APFSVolumeUUID</key><string>{uuid}</string><key>APFSVolumeGroupID</key><string>{group}</string>
<key>Roles</key><array><string>{role}</string></array><key>CapacityInUse</key><integer>{}</integer>
<key>MountPoint</key><string>{mount}</string><key>Sealed</key><{flag}/><key>ReadOnlyVolume</key><{flag}/><key>FileVault</key><false/></dict>",[0u64,10000000000,4000000000,2000000000,500000000,249000000000,100000000,12000000000,300000000][n]);
    }
    xml + "</array></dict></array></dict></plist>"
}

pub fn host() -> Result<HostInfo> {
    let containers = parse_apfs_list(&inventory_plist())?;
    let b = VolumeInfo {
        device: "disk3s1s1".into(),
        name: "Macintosh HD".into(),
        container: "disk3".into(),
        group: HOST_GROUP.into(),
        uuid: containers[0].volumes[0].uuid.clone(),
        mount_point: "/".into(),
        internal: true,
        sealed: true,
        read_only: true,
        encrypted: false,
    };
    let c = &containers[0];
    let candidates =
        vec![resolve_with(c, &b, DEFAULT_VOLUME, |id| LocalPolicyReadiness::Ready { preboot_uuid: id.into() })?];
    Ok(HostInfo {
        model: "Mac16,10".into(),
        target: "J773gAP".into(),
        cpu_brand: "Apple M4".into(),
        macos_version: "26.1".into(),
        macos_build: "25B78".into(),
        soc_summary: "Apple M4 · apple,t8132 · 16 KiB".into(),
        supported_apple_silicon: true,
        default_boot_device: Some("/dev/disk3s1".into()),
        container_fingerprint: container_fingerprint(c, &b),
        containers,
        boot_volume: b,
        candidates,
        simulated: true,
    })
}

/// A packed stage-1 pair: six 16 KiB SPTM segments (`__TEXT`, `__TEXT_EXEC`, `__TEXT_BOOT_EXEC`
/// with `_start` at 0x8000, `__PRELINK_INFO`, `__DATA`, `__LINKEDIT`), equal from 0x1000 on.
/// The raw image branches to `_start` from both 0x000 and 0x800.
pub fn stage1_pair() -> (Vec<u8>, Vec<u8>) {
    const BOOT: usize = 0x8000;
    let put = |b: &mut [u8], at: usize, v: u64, n: usize| b[at..at + n].copy_from_slice(&v.to_le_bytes()[..n]);
    let mut raw = vec![0; 0x18000];
    put(&mut raw, 0, branch_to(BOOT as i64).into(), 4);
    put(&mut raw, BOOT, 0xd503201f, 4);
    let mut macho = raw.clone();
    put(&mut raw, 0x800, branch_to((BOOT - 0x800) as i64).into(), 4);
    for (at, word) in [(0, 0xfeedfacf), (4, 0x0100000c), (12, 2), (16, 7), (20, 720), (24, 1), (464, 5), (468, 288), (472, 6), (476, 68)] {
        put(&mut macho, at, word, 4);
    }
    put(&mut macho, 736, STAGE1_VMA_BASE + BOOT as u64, 8);
    let segments = [("__TEXT", 1), ("__TEXT_EXEC", 5), ("__TEXT_BOOT_EXEC", 5), ("__PRELINK_INFO", 3), ("__DATA", 3), ("__LINKEDIT", 1)];
    for (i, (name, prot)) in segments.into_iter().enumerate() {
        let (at, off) = (32 + 72 * i, 0x4000 * i as u64);
        macho[at + 8..at + 8 + name.len()].copy_from_slice(name.as_bytes());
        for (field, v, n) in [(0, 0x19, 4), (4, 72, 4), (24, STAGE1_VMA_BASE + off, 8), (32, 0x4000, 8), (40, off, 8), (48, 0x4000, 8), (56, prot, 4), (60, prot, 4)] {
            put(&mut macho, at + field, v, n);
        }
    }
    (raw, macho)
}

pub fn kernel_image() -> Vec<u8> {
    use makepad_os_core::arm64::ImageHeader;
    let mut bytes =
        ImageHeader { code0: branch_to(64), text_offset: 0, image_size: 0x4000, flags: 0xc }.encode().to_vec();
    bytes.resize(0x4000, 0);
    bytes
}
// A standalone LZ4 frame with one stored block containing a real, mountable Store.
fn store_frame() -> Vec<u8> {
    let raw = crate::host_assets::format_empty_store_image(32);
    let mut frame = vec![4, 0x22, 0x4d, 0x18, 0x60, 0x50, 0xfb];
    frame.extend_from_slice(&(0x8000_0000 | raw.len() as u32).to_le_bytes());
    frame.extend_from_slice(&raw);
    frame.extend_from_slice(&0u32.to_le_bytes());
    frame
}

pub(crate) fn payload_bytes(p: &VerifiedPayload) -> Result<Vec<u8>> {
    let bytes = match p.path.to_str() {
        Some("sim://stage1.bin") => stage1_pair().0,
        Some("sim://stage1.macho") => stage1_pair().1,
        Some("sim://Image") => kernel_image(),
        Some("sim://store.img.lz4") => store_frame(),
        _ => return Err(InstallerError::InvalidPayload("unknown simulation fixture".into())),
    };
    Ok(bytes)
}

pub fn payloads() -> DiscoveredPayloads {
    let (raw, macho) = stage1_pair();
    let mk = |path: &str, kind, bytes: Vec<u8>| {
        Some(VerifiedPayload { path: path.into(), kind, len: bytes.len(), sha256: Sha256::digest(&bytes) })
    };
    DiscoveredPayloads {
        raw: mk("sim://stage1.bin", PayloadKind::Stage1Raw, raw),
        macho: mk("sim://stage1.macho", PayloadKind::Stage1Macho, macho),
        kernel: mk("sim://Image", PayloadKind::KernelImage16k, kernel_image()),
        store: mk("sim://store.img.lz4", PayloadKind::StoreImage, store_frame()),
        notes: vec![],
    }
}

pub fn adt() -> Vec<u8> {
    fn node(name: &[u8], props: &[(&str, &[u8])], children: &[Vec<u8>]) -> Vec<u8> {
        let mut out = ((props.len() + 1) as u32).to_le_bytes().to_vec();
        out.extend((children.len() as u32).to_le_bytes());
        for (key, value) in std::iter::once(("name", name)).chain(props.iter().copied()) {
            let mut field = [0; 32];
            field[..key.len()].copy_from_slice(key.as_bytes());
            out.extend(field);
            out.extend((value.len() as u32).to_le_bytes());
            out.extend(value);
            out.resize(out.len().next_multiple_of(4), 0);
        }
        for child in children {
            out.extend(child)
        }
        out
    }
    let chosen = node(
        b"chosen\0",
        &[
            ("chip-id", &0x8132u32.to_le_bytes()),
            ("board-id", &0x24u32.to_le_bytes()),
            ("dram-base", &0x8_0000_0000u64.to_le_bytes()),
            ("dram-size", &0x4_0000_0000u64.to_le_bytes()),
        ],
        &[],
    );
    let cells = |v: &[u64]| v.iter().flat_map(|x| x.to_le_bytes()).collect::<Vec<u8>>();
    let device = |name: &[u8], offset| node(name, &[("reg", &cells(&[offset, 0x4000]))], &[]);
    let aic = node(
        b"aic\0",
        &[
            ("die-count", &1u32.to_le_bytes()),
            ("compatible", b"apple,t8132-aic3\0"),
            ("reg", &cells(&[0x1000000, 0x4000, 0x1040000, 0x4000])),
        ],
        &[],
    );
    let usb = node(
        b"usb-drd0\0",
        &[
            ("reg", &cells(&[0x82280000, 0x10000])),
            ("iommus", &[77, 0, 0, 0, 5, 0, 0, 0]),
            ("pmgr-dev-id", &42u32.to_le_bytes()),
        ],
        &[],
    );
    let dart =
        node(b"dart-usb0\0", &[("reg", &cells(&[0x82f00000, 0x4000])), ("AAPL,phandle", &77u32.to_le_bytes())], &[]);
    let io = node(
        b"arm-io\0",
        &[("compatible", b"arm-io,t8132\0"), ("ranges", &cells(&[0, 0x3_8000_0000, 0x1_0000_0000]))],
        &[
            aic,
            device(b"wdt\0", 0x82b0000),
            device(b"wdt-sec\0", 0x82c0000),
            device(b"uart0\0", 0x2d200000),
            device(b"dockchannel-uart\0", 0x2d300000),
            device(b"pmgr\0", 0x400000),
            device(b"atc-phy0\0", 0x82a90000),
            usb,
            dart,
        ],
    );
    node(b"device-tree\0", &[("target-type", b"J773gAP\0"), ("model", b"Mac16,10\0")], &[chosen, io])
}
/// Simulated CDC peer. Decode the same header and payload as the stage-1 gadget.
pub struct SimPort {
    input: Vec<u8>,
    output: std::collections::VecDeque<u8>,
    epoch: u32,
}

impl Default for SimPort {
    fn default() -> Self {
        Self { input: vec![], output: b"MakepadOS stage-1 T8132 EL2\n".iter().copied().collect(), epoch: 1 }
    }
}

impl std::io::Read for SimPort {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let n = out.len().min(self.output.len());
        for (dst, byte) in out[..n].iter_mut().zip(self.output.drain(..n)) {
            *dst = byte
        }
        Ok(n)
    }
}

impl std::io::Write for SimPort {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.input.extend(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        use makepad_os_core::ota::{verify_frame, OtaAck, OtaStatus, PushKind};
        let frame = std::mem::take(&mut self.input);
        let (header, bytes) = verify_frame(&frame).map_err(|e| std::io::Error::other(format!("{e:?}")))?;
        let mut reply = vec![];
        let detail = match header.push_kind() {
            Some(PushKind::Ping) => SIM_PING_DETAIL,
            Some(PushKind::ReadPstore) => {
                reply = adt();
                reply.len() as u32
            }
            Some(PushKind::KernelKexec) => {
                self.epoch += 1;
                bytes.len() as u32
            }
            Some(PushKind::Reboot) => {
                self.epoch += 1;
                0
            }
            _ => return Err(std::io::Error::other("unsupported simulation request")),
        };
        self.output.extend(OtaAck::new(OtaStatus::Ok, header.seq, self.epoch, detail).to_bytes());
        self.output.extend(reply);
        Ok(())
    }
}
pub(crate) fn create_target(host: &mut HostInfo, name: &str, group: bool) -> Result<String> {
    let c = &mut host.containers[0];
    let mut sys = c.volumes.iter().find(|v| v.name == DEFAULT_VOLUME).unwrap().clone();
    let mut data = c.volumes.iter().find(|v| v.roles == ["Data"] && v.group == TARGET_GROUP).unwrap().clone();
    sys.name = name.into();
    sys.mount_point = format!("/Volumes/{name}");
    sys.read_only = false;
    sys.sealed = false;
    sys.device = "disk3s9".into();
    sys.uuid = "40000000-0000-4000-8000-000000000009".into();
    sys.group.clear();
    sys.roles.clear();
    sys.used = 0;
    if group {
        data.device = "disk3s10".into();
        data.uuid = "40000000-0000-4000-8000-000000000010".into();
        data.group = data.uuid.clone();
        data.name = format!("{name} - Data");
        data.mount_point = format!("/Volumes/{}", data.name);
        sys.group = data.group.clone();
        sys.roles = vec!["System".into()];
        c.volumes.push(data)
    }
    let id = sys.uuid.clone();
    c.volumes.push(sys);
    host.container_fingerprint = container_fingerprint(c, &host.boot_volume);
    Ok(id)
}

#[cfg(test)]
pub(crate) mod zip_fixture {
    use crate::{ipsw_range::RangeSource, Result};
    use std::io::Write;
    pub(crate) const LOCAL: u64 = 0x1_2000_0000;
    const END: u64 = 15 << 30;
    pub(crate) struct Sparse {
        pub(crate) parts: Vec<(u64, Vec<u8>)>,
    }
    impl RangeSource for Sparse {
        fn total_len(&self) -> u64 {
            END
        }
        fn read_range(&mut self, start: u64, end: u64, out: &mut dyn Write) -> Result<()> {
            assert!(start <= end && end < END && end - start <= 65558);
            let mut bytes = vec![0; (end - start + 1) as usize];
            for (at, data) in &self.parts {
                let lo = start.max(*at);
                let hi = (end + 1).min(*at + data.len() as u64);
                if lo < hi {
                    bytes[(lo - start) as usize..(hi - start) as usize]
                        .copy_from_slice(&data[(lo - at) as usize..(hi - at) as usize])
                }
            }
            out.write_all(&bytes)?;
            Ok(())
        }
    }
    fn put(out: &mut [u8], i: usize, v: &[u8]) {
        out[i..i + v.len()].copy_from_slice(v)
    }
    pub(crate) fn archive(name: &str, flags: u16) -> Sparse {
        let content = b"same-build Recovery fixture";
        members(&[(name, 0, content), ("BaseSystem.dmg", 8, content)], flags)
    }
    pub(crate) fn members(files: &[(&str, u16, &[u8])], flags: u16) -> Sparse {
        let mut locals = vec![];
        let mut cd = vec![];
        for &(name, method, plain) in files {
            let data = if method == 0 { plain.to_vec() } else { makepad_fast_inflate::deflate_compress(plain, 6) };
            let offset = LOCAL + locals.len() as u64;
            let crc = makepad_fast_inflate::crc32(plain);
            let len = (name.len() as u16).to_le_bytes();
            let mut l = vec![0; 30];
            put(&mut l, 0, b"PK\x03\x04");
            put(&mut l, 6, &flags.to_le_bytes());
            put(&mut l, 8, &method.to_le_bytes());
            put(&mut l, 14, &crc.to_le_bytes());
            put(&mut l, 18, &(data.len() as u32).to_le_bytes());
            put(&mut l, 22, &(plain.len() as u32).to_le_bytes());
            put(&mut l, 26, &len);
            locals.extend(l);
            locals.extend(name.bytes());
            locals.extend(&data);
            let mut c = vec![0; 46];
            put(&mut c, 0, b"PK\x01\x02");
            put(&mut c, 8, &flags.to_le_bytes());
            put(&mut c, 10, &method.to_le_bytes());
            put(&mut c, 16, &crc.to_le_bytes());
            put(&mut c, 20, &[255; 8]);
            put(&mut c, 28, &len);
            put(&mut c, 30, &28u16.to_le_bytes());
            put(&mut c, 42, &[255; 4]);
            cd.extend(c);
            cd.extend(name.bytes());
            cd.extend([1, 0, 24, 0]);
            cd.extend((plain.len() as u64).to_le_bytes());
            cd.extend((data.len() as u64).to_le_bytes());
            cd.extend(offset.to_le_bytes());
        }
        let cd_at = LOCAL + locals.len() as u64;
        let z_at = END - 98;
        let mut tail = vec![0; 98];
        put(&mut tail, 0, b"PK\x06\x06");
        put(&mut tail, 4, &44u64.to_le_bytes());
        put(&mut tail, 24, &(files.len() as u64).to_le_bytes());
        put(&mut tail, 32, &(files.len() as u64).to_le_bytes());
        put(&mut tail, 40, &(cd.len() as u64).to_le_bytes());
        put(&mut tail, 48, &cd_at.to_le_bytes());
        put(&mut tail, 56, b"PK\x06\x07");
        put(&mut tail, 64, &z_at.to_le_bytes());
        put(&mut tail, 72, &1u32.to_le_bytes());
        put(&mut tail, 76, b"PK\x05\x06");
        put(&mut tail, 84, &[255; 12]);
        Sparse { parts: vec![(LOCAL, locals), (cd_at, cd), (z_at, tail)] }
    }
}

pub(crate) fn active_nsih() -> &'static str {
    // SHA-384 of the fixture ticket "abc".
    "CB00753F45A35E8BB5A03D699AC65007272C32AB0EDED1631A8B605A43FF5BED8086072BA1E7CC2358BAECA134C825A7"
}

pub fn resize_limits_plist(c: &ApfsContainer) -> String {
    let used = c.ceiling - c.free;
    format!("<plist><dict><key>CurrentSize</key><integer>{}</integer><key>MinimumSizeNoGuard</key><integer>{used}</integer><key>MinimumSizePreferred</key><integer>{}</integer><key>MaximumSize</key><integer>{}</integer></dict></plist>",
        c.ceiling, used + (1 << 30), c.ceiling)
}

pub fn diskutil_list_plist(parts: &[PhysicalPartition]) -> String {
    let mut xml = String::from("<plist><dict><key>AllDisksAndPartitions</key><array><dict><key>DeviceIdentifier</key><string>disk0</string><key>Content</key><string>GUID_partition_scheme</string><key>Partitions</key><array>");
    for p in parts {
        xml += &format!("<dict><key>Content</key><string>{}</string><key>DeviceIdentifier</key><string>{}</string><key>DiskUUID</key><string>{}</string><key>VolumeName</key><string>{}</string><key>Size</key><integer>{}</integer></dict>",
            p.content, p.device, p.uuid, p.name, p.size);
    }
    xml + "</array></dict></array></dict></plist>"
}

fn part(n: usize, content: &str, name: &str, size: u64) -> PhysicalPartition {
    PhysicalPartition {
        whole_disk: "disk0".into(),
        device: format!("disk0s{n}"),
        name: name.into(),
        uuid: format!("80000000-0000-4000-8000-{n:012X}"),
        content: content.into(),
        size,
    }
}

/// A simulation belongs to the calling installer session. Tests may keep it across
/// review, installation, cancellation, and uninstall without sharing process-global state.
#[derive(Clone, Debug)]
pub struct DedicatedDisk {
    pub blessed_coih: bool,
    pub host: HostInfo,
    pub partitions: Vec<PhysicalPartition>,
    pub operations: Vec<String>,
    pub store_image: Option<std::sync::Arc<Vec<u8>>>,
    trailing_free: u64,
    /// Counts volume groups built in the stub container: each has new volume identities.
    volume_epoch: u32,
    pub staged: std::collections::BTreeMap<String, std::sync::Arc<std::collections::BTreeMap<String, Vec<u8>>>>,
}

impl DedicatedDisk {
    pub fn new() -> Result<Self> {
        let mut h = host()?;
        let original_boot = h.containers[0].clone();
        let partitions = vec![
            part(1, "Apple_APFS_ISC", "iSC", 524288000),
            part(2, "Apple_APFS", "", original_boot.ceiling),
            part(3, "Apple_APFS_Recovery", "", 5368709120),
        ];
        for (reference, p) in [("disk1", &partitions[0]), ("disk2", &partitions[2])] {
            h.containers.push(ApfsContainer {
                reference: reference.into(),
                store: p.device.clone(),
                ceiling: p.size,
                free: 0,
                volumes: Vec::new(),
            });
        }
        let partitions = parse_diskutil_list(&diskutil_list_plist(&partitions))?;
        Ok(Self { store_image: None, blessed_coih: false, host: h, partitions, trailing_free: 0, volume_epoch: 0, operations: Vec::new(), staged: Default::default() })
    }
    /// The simulated Mac installed a macOS update: its version, build and firmware moved on.
    pub fn update_macos(&mut self, version: &str, build: &str) {
        self.host.macos_version = version.into();
        self.host.macos_build = build.into();
    }
    fn volume_uuid(&self, n: usize) -> String {
        format!("5{:07X}-0000-4000-8000-{n:012X}", self.volume_epoch)
    }
    pub fn limits(&self) -> Result<ResizeLimits> {
        parse_resize_limits(&resize_limits_plist(crate::stub::container(&self.host)?))
    }
    pub(crate) fn resize(&mut self, plan: &crate::DedicatedStubPlan) -> Result<()> {
        plan.recheck(&self.host, &self.limits()?)?;
        let c = &mut self.host.containers[0];
        let released = c.ceiling - plan.new_boot_store_bytes;
        self.trailing_free += released - plan.stub_size_bytes - plan.store_bytes;
        c.free -= released;
        c.ceiling = plan.new_boot_store_bytes;
        self.partitions[1].size = c.ceiling;
        self.host.container_fingerprint = container_fingerprint(c, &self.host.boot_volume);
        let stub = part(4, "Apple_APFS", "", plan.stub_size_bytes);
        let reference = "disk4";
        let system = ApfsVolume {
            device: format!("{reference}s1"),
            name: plan.stub_name.clone(),
            uuid: self.volume_uuid(1),
            group: String::new(),
            roles: vec![],
            used: 0,
            mount_point: format!("/Volumes/{}", plan.stub_name),
            read_only: false,
            sealed: false,
            encrypted: false,
        };
        self.host.containers.push(ApfsContainer {
            reference: reference.into(),
            store: stub.device.clone(),
            ceiling: stub.size,
            free: stub.size,
            volumes: vec![system],
        });
        self.partitions.insert(2, stub);
        if plan.store_bytes > 0 {
            self.partitions.insert(3, part(5, &store_type_guid(), STORE_NAME, plan.store_bytes));
        }
        self.operations.push("resizeContainer".into());
        Ok(())
    }
    pub(crate) fn create_roles(&mut self, reference: &str) -> Result<StubContainerInfo> {
        let ids: Vec<_> = (0..=4).map(|n| self.volume_uuid(n)).collect();
        let c = self
            .host
            .containers
            .iter_mut()
            .find(|c| c.reference == reference)
            .ok_or_else(|| crate::dedicated_stub::refused("missing simulation stub"))?;
        c.volumes[0].roles.push("System".into());
        c.volumes[0].group.clone_from(&ids[2]);
        let sys = c.volumes[0].clone();
        for (n, role, name) in [
            (2, "Data", format!("{}-Data", sys.name)),
            (3, "Preboot", "Preboot".into()),
            (4, "Recovery", "Recovery".into()),
        ] {
            let mut v = sys.clone();
            v.device = format!("{reference}s{n}");
            v.uuid.clone_from(&ids[n]);
            v.roles = vec![role.into()];
            v.name = name;
            v.mount_point = if role == "Data" {
                format!("/Volumes/{}", v.name)
            } else {
                v.group.clear();
                String::new()
            };
            c.volumes.push(v);
        }
        self.operations.push("create role volumes".into());
        crate::dedicated_stub::stub_info(c, &self.host.boot_volume)
    }
}

impl DedicatedDisk {
    pub fn install(
        &mut self,
        plan: &crate::DedicatedStubPlan,
        cancel: &crate::CancelFlag,
        mut on_progress: impl FnMut(crate::ProgressEvent),
    ) -> Result<crate::ActivationSummary> {
        let mut emit = |percent, phase: &str| {
            on_progress(crate::ProgressEvent { percent, phase: phase.into(), detail: phase.into(), simulated: true });
            cancel.check()
        };
        emit(0, "Review")?;
        // Simulate the transaction on a private copy. No failed step can publish a partial disk.
        let mut next = self.clone();
        next.resize(plan)?;
        emit(25, "Resize")?;
        let witness =
            crate::dedicated_stub::mint_rollback_witness(&self.host, &self.partitions, &next.host, &next.partitions, plan)?;
        let summary = next.finish(&witness, plan, cancel, &mut emit)?;
        *self = next;
        on_progress(crate::ProgressEvent {
            percent: 100,
            phase: "Ready".into(),
            detail: "Simulated startup device verified".into(),
            simulated: true,
        });
        Ok(summary)
    }

    /// Role volumes, payloads and startup selection on a witnessed container with one volume.
    fn finish(
        &mut self,
        witness: &crate::dedicated_stub::Phase1RollbackWitness,
        plan: &crate::DedicatedStubPlan,
        cancel: &crate::CancelFlag,
        emit: &mut dyn FnMut(u8, &str) -> Result<()>,
    ) -> Result<crate::ActivationSummary> {
        let physical = self.partitions.iter().find(|p| p.device == witness.stub_physical_store).unwrap().clone();
        let store = witness
            .store_partition
            .as_ref()
            .and_then(|s| self.partitions.iter().find(|p| p.uuid == s.partition_uuid))
            .cloned();
        let stub = self.create_roles(&witness.stub_container_ref)?;
        crate::dedicated_stub::check_rollback_stub_container(witness, &self.host, &self.partitions)?;
        emit(50, "Create role volumes")?;
        let record = crate::dedicated_stub::marker(&stub, &physical, store.as_ref(), &self.host.macos_build);
        let files = crate::staging::prepare_dedicated_files(plan, &self.host, &stub, &record, cancel)?;
        let copy = std::sync::Arc::new(files.root);
        self.staged.insert(stub.system_device.clone(), copy.clone());
        self.staged.insert(stub.data_device.clone(), copy);
        self.operations.push("populate stub".into());
        emit(80, "Populate firmware and payloads")?;
        if plan.store.is_some() {
            self.write_store(plan, &stub)?;
            emit(86, "Writing MakepadOS-Store")?;
        }
        self.host.default_boot_device = Some(format!("/dev/{}", stub.system_device));
        self.operations.push("bless --setBoot".into());
        emit(95, "Select startup disk")?;
        Ok(files.summary)
    }

    fn write_store(&mut self, plan: &crate::DedicatedStubPlan, stub: &crate::StubContainerInfo) -> Result<()> {
        let Some(payload) = &plan.store else { return Ok(()) };
        let target = self.plan_uninstall(&stub.container_ref)?.store.ok_or_else(|| crate::dedicated_stub::refused("missing owned Store"))?;
        let source = crate::staging::checked_bytes(payload, PayloadKind::StoreImage, true)?;
        let mut raw = Vec::new();
        crate::store_image::unpack(&mut std::io::Cursor::new(&source), payload.len as u64, target.partition.size, &mut raw)?;
        let kernel = plan.kernel.as_ref().map(|p| crate::staging::checked_bytes(p, PayloadKind::KernelImage16k, true)).transpose()?;
        crate::store_image::check_raw_header(&mut raw.as_slice(), raw.len() as u64)?;
        crate::host_assets::patch_sim_store(&mut raw, &crate::store_image::boot_entries("makepados", "0", kernel.as_deref()))?;
        self.store_image = Some(std::sync::Arc::new(raw));
        self.operations.push("write MakepadOS-Store".into());
        Ok(())
    }

    fn owned_stub(&self) -> Result<crate::dedicated_update::OwnedStub> {
        if !self.blessed_coih { return Err(crate::dedicated_stub::refused("no simulated custom boot policy")); }
        crate::dedicated_update::inspect_owned(&self.host, &self.partitions, |c| {
            let stub = crate::dedicated_stub::stub_info(c, &self.host.boot_volume)?;
            let marker = |dev: &str| self.staged.get(dev)?.get("MakepadOS/.makepados-stub-container");
            let record = marker(&stub.system_device).and_then(|b| std::str::from_utf8(b).ok())
                .ok_or_else(|| crate::dedicated_stub::refused("missing ownership marker"))?;
            if marker(&stub.data_device).map(Vec::as_slice) != Some(record.as_bytes()) {
                return Err(crate::dedicated_stub::refused("Data ownership marker differs"));
            }
            Ok(record.to_owned())
        })
    }

    pub fn inspect_blessed_stub(&self) -> Option<crate::ExistingBlessedStub> {
        self.owned_stub().ok().map(|s| s.info())
    }

    pub fn startup_disks(&self) -> Result<crate::StartupDisks> {
        crate::StartupDisks::inspect(&self.host, self.inspect_blessed_stub().as_ref())
    }

    /// Runs the reviewed startup request against the simulated disk: only the
    /// recorded default device and the operation log change.
    pub fn set_startup(&mut self, choice: crate::StartupChoice, admin: &str) -> Result<String> {
        let disks = self.startup_disks()?;
        let req = disks.request(&self.host, choice)?;
        crate::elevated::validate(&req, &self.host)?;
        let summary = disks.summary(choice)?;
        let mut lines = disks.command_preview(choice, admin)?.lines().map(str::to_owned).collect::<Vec<_>>();
        if !choice.action.next_only() {
            self.host.default_boot_device = Some(format!("/dev/{}", disks.check(choice)?.device));
        }
        for line in &mut lines {
            *line = line.trim_start_matches("/usr/sbin/").trim_start_matches("/sbin/").into();
        }
        self.operations.extend(lines);
        Ok(format!("Simulation: {summary}"))
    }

    pub fn plan_stage1_update(&self, req: &crate::DedicatedStage1UpdateRequest) -> Result<crate::DedicatedStage1UpdatePlan> {
        self.owned_stub()?.plan(&self.host, req)
    }

    /// Applies a reviewed update to a private copy: a refused, failed or cancelled step
    /// publishes nothing. The partition table is never written.
    pub fn update_stage1(
        &mut self,
        plan: &crate::DedicatedStage1UpdatePlan,
        cancel: &crate::CancelFlag,
        mut on_progress: impl FnMut(crate::ProgressEvent),
    ) -> Result<crate::ActivationSummary> {
        if !plan.simulated || &self.plan_stage1_update(&plan.request())? != plan {
            return Err(crate::dedicated_stub::refused("simulated update differs from reviewed plan"));
        }
        let mut emit = |percent, phase: &str| {
            on_progress(crate::ProgressEvent { percent, phase: phase.into(), detail: phase.into(), simulated: true });
            cancel.check()
        };
        emit(0, "Review")?;
        let mut next = self.clone();
        let summary = match &plan.refresh {
            Some(refresh) => {
                // macOS is the startup disk while the stub's volumes are rebuilt as a new group.
                let macos = crate::dedicated_stub::booted_system(&next.host)?.device.clone();
                next.host.default_boot_device = Some(format!("/dev/{macos}"));
                next.operations.push("restore macOS startup disk".into());
                emit(20, &format!("Refreshing macOS {} firmware", refresh.macos_version))?;
                next.volume_epoch += 1;
                let mut volume = crate::dedicated_stub::unique(
                    next.host.containers.iter().flat_map(|c| &c.volumes).filter(|v| v.device == plan.stub.data_device),
                    "missing staged volume",
                )?
                .clone();
                volume.name.clone_from(&plan.stub.system_name);
                volume.device = format!("{}s1", plan.stub.container_ref);
                volume.uuid = next.volume_uuid(1);
                volume.mount_point = format!("/Volumes/{}", volume.name);
                (volume.group, volume.roles, volume.used) = (String::new(), vec![], 0);
                let c = next.host.containers.iter_mut().find(|c| c.reference == plan.stub.container_ref).unwrap();
                c.volumes = vec![volume];
                for device in [&plan.stub.system_device, &plan.stub.data_device] {
                    next.staged.remove(device);
                }
                next.blessed_coih = false;
                next.operations.push("recreate stub volumes".into());
                let stub_plan = plan.stub_plan("");
                let witness = crate::dedicated_stub::mint_resume_witness(&next.host, &next.partitions, &stub_plan)?;
                next.finish(&witness, &stub_plan, cancel, &mut emit)?
            }
            None => {
                if plan.set_startup {
                    next.host.default_boot_device = Some(format!("/dev/{}", plan.stub.system_device));
                    next.operations.push("bless --setBoot".into());
                    emit(40, "Select startup disk")?;
                }
                let files = plan.files(&next.host, cancel)?;
                for device in [&plan.stub.system_device, &plan.stub.data_device] {
                    let root = next.staged.get_mut(device).ok_or_else(|| crate::dedicated_stub::refused("missing staged volume"))?;
                    std::sync::Arc::make_mut(root).extend(files.root.clone());
                }
                next.operations.push("update stage1".into());
                emit(70, "Update Stage-1")?;
                if plan.store.is_some() {
                    next.write_store(&plan.stub_plan(""), &plan.stub)?;
                    emit(86, "Writing MakepadOS-Store")?;
                }
                files.summary
            }
        };
        *self = next;
        on_progress(crate::ProgressEvent { percent: 100, phase: "Ready".into(), detail: "Simulated update verified".into(), simulated: true });
        Ok(summary)
    }

    pub fn plan_uninstall(&self, reference: &str) -> Result<crate::UninstallStubPlan> {
        let c = crate::dedicated_stub::unique(
            self.host.containers.iter().filter(|c| c.reference == reference),
            "stub missing",
        )?;
        let stub = crate::dedicated_stub::stub_info(c, &self.host.boot_volume)?;
        let record = self
            .staged
            .get(&stub.system_device)
            .and_then(|s| s.get("MakepadOS/.makepados-stub-container"))
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
            .ok_or_else(|| crate::dedicated_stub::refused("missing ownership record"))?;
        crate::dedicated_stub::uninstall_inventory(&self.host, c, &self.partitions, record)
    }

    pub fn uninstall(&mut self, reviewed: &crate::UninstallStubPlan) -> Result<()> {
        let fresh = self.plan_uninstall(&reviewed.stub.container_ref)?;
        if fresh != *reviewed {
            return Err(crate::dedicated_stub::refused("reviewed uninstall changed"));
        }
        let c = crate::stub::container(&self.host)?;
        let boot_index = self.partitions.iter().position(|p| p.device == c.store).unwrap();
        let stub_index = boot_index + 1;
        let reclaimed = self.trailing_free
            + self.partitions[stub_index].size
            + fresh.store.as_ref().map_or(0, |s| s.partition.size);
        let ceiling =
            c.ceiling.checked_add(reclaimed).ok_or_else(|| crate::dedicated_stub::refused("invalid boot size"))?;
        if fresh.restore_macos_default_boot {
            self.host.default_boot_device =
                Some(format!("/dev/{}", crate::dedicated_stub::booted_system(&self.host)?.device));
            self.operations.push("restore macOS startup disk".into());
        }
        if fresh.store.is_some() {
            self.store_image = None;
            self.partitions.remove(stub_index + 1);
            self.operations.push("eraseVolume free free".into());
        }
        self.partitions.remove(stub_index);
        self.host.containers.retain(|c| c.reference != fresh.stub.container_ref);
        self.blessed_coih = false;
        self.staged.remove(&fresh.stub.system_device);
        self.staged.remove(&fresh.stub.data_device);
        self.operations.push("deleteContainer".into());
        self.trailing_free = 0;
        self.partitions[boot_index].size = ceiling;
        let boot = self.host.containers.iter_mut().find(|c| c.store == fresh.boot_store).unwrap();
        boot.ceiling = ceiling;
        boot.free += reclaimed;
        self.host.container_fingerprint = container_fingerprint(boot, &self.host.boot_volume);
        self.operations.push("resizeContainer 0".into());
        Ok(())
    }
}
