//! Read a single boot partition, retaining the original file for VirtIO-blk.
//! Boot payload allocation is bounded by the requested guest memory.
#![forbid(unsafe_code)]

use crate::{devices, BootState, VmArch, VmRunConfig, ARM_RAM, FB_BYTES, FB_HEIGHT, FB_PHYS, FB_WIDTH, GICD, GICR};
use fs_common::{cache::{BlockCache, PartitionSlice}, BlockReader, FsError, FsKind, ReadOnlyFs};
use fs_exfat::ExFatFs;
use makepad_os_core::{
    abi::{VA_KERNEL_BASE, VIRTIO_MMIO_BLK_PHYS, VIRTIO_MMIO_SLOT_LEN},
    arm64::ImageHeader,
    elf::{ParsedElf64, EM_AARCH64},
    lz4_boot,
    mkpos_img::Slot,
};
use makepad_os_vmm::arm64::{fdt::{serial_path, Fdt, GIC_PHANDLE}, image::BootLayout};
use makepad_os_vmm::GuestMemory;
use makepad_toml_parser::{parse_toml, Toml};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::path::Path;

pub struct BootImage {
    pub kernel: Vec<u8>,
    pub slot: Slot,
    pub jit: Vec<u8>,
    pub disk: Option<File>,
    pub bootargs: String,
    pub app: Option<String>,
}

struct Sectors<'a>(&'a File, u64);

impl BlockReader for Sectors<'_> {
    fn sector_size(&self) -> u32 { 512 }
    fn sector_count(&self) -> u64 { self.1 }

    fn read_sectors(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        if buf.len() % 512 != 0 || lba > self.1 || buf.len() as u64 / 512 > self.1 - lba {
            return Err(FsError::InvalidArg);
        }
        self.0.read_exact_at(buf, lba * 512).map_err(|_| FsError::Io)
    }
}

fn disk_file(path: &Path) -> Result<File, String> {
    OpenOptions::new().read(true).write(true).open(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn buffer(size: u64, limit: usize) -> Result<Vec<u8>, String> {
    if size == 0 || size > limit as u64 { return Err(format!("invalid boot payload length {size}, available {limit}")); }
    let mut data = Vec::new();
    data.try_reserve_exact(size as usize).map_err(|e| e.to_string())?;
    data.resize(size as usize, 0);
    Ok(data)
}

fn decode(data: &[u8], limit: usize) -> Result<Vec<u8>, String> {
    let header = lz4_boot::parse_header(data, limit as u64).map_err(|e| format!("MKPLZ401 header: {e:?}"))?;
    let mut out = buffer(header.uncompressed_len, limit)?;
    lz4_boot::decompress_image(data, &mut out, limit as u64).map_err(|e| format!("MKPLZ401 payload: {e:?}"))?;
    Ok(out)
}

fn read_boot<B: BlockReader>(fs: &mut ExFatFs<B>, dir: u64, name: &str, limit: usize) -> Result<Vec<u8>, String> {
    let failure = |e| format!("/boot/{name}: {e:?}");
    let file = fs.lookup(dir, name).map_err(failure)?;
    let mut data = buffer(file.size, limit)?;
    let handle = fs.open_file(file.ino).map_err(failure)?;
    let mut pos = 0;
    while pos < data.len() {
        let n = fs.read_file(handle, pos as u64, &mut data[pos..]).map_err(failure)?;
        if n == 0 { return Err(format!("truncated /boot/{name}")); }
        pos += n;
    }
    fs.close_file(handle);
    Ok(data)
}

impl BootImage {
    pub fn new(kernel: Vec<u8>) -> Self {
        Self { kernel, slot: Slot::A, jit: Vec::new(), disk: None, bootargs: String::new(), app: None }
    }

    pub fn open(path: &Path, arch: VmArch, ram_bytes: usize) -> Result<Self, String> {
        let disk = disk_file(path)?;
        let bytes = disk.metadata().map_err(|e| e.to_string())?.len();
        let mut reader = Sectors(&disk, bytes / 512);
        let probe = fs_part::scan_disk(&mut reader).map_err(|e| format!("disk probe: {e:?}"))?;
        if bytes % 512 != 0 || probe.table_kind != fs_part::PartitionTableKind::Gpt {
            return Err("expected a sector-aligned GPT disk image".into());
        }
        let partition = probe.partitions.iter().find(|p| p.index == 2 && p.fs_kind == FsKind::ExFat)
            .ok_or("missing exFAT partition 2")?;
        let mut fs = PartitionSlice::new(reader, partition.start_lba, partition.sector_count)
            .and_then(BlockCache::with_default_size).and_then(ExFatFs::mount)
            .map_err(|e| format!("mount partition 2: {e:?}"))?;
        let label = fs.statfs().map_err(|e| format!("exFAT label: {e:?}"))?.label;
        if label != "MAKEPADOS" && !(label.is_empty() && partition.name == "MAKEPADOS") {
            return Err("partition 2 is not labelled MAKEPADOS".into());
        }
        let boot = fs.lookup(fs.root_ino(), "boot").map_err(|e| format!("/boot: {e:?}"))?.ino;
        let manifest = read_boot(&mut fs, boot, "makepados.toml", ram_bytes)?;
        let text = std::str::from_utf8(&manifest).map_err(|e| format!("makepados.toml: {e}"))?;
        let doc = parse_toml(text).map_err(|e| format!("makepados.toml: {e:?}"))?;
        let get = |key| doc.get_path(&["boot", key]).or_else(|| doc.get_path(&[key])).and_then(Toml::as_str);
        let tag = match arch { VmArch::X86_64 => "x86_64", VmArch::Aarch64 => "aarch64" };
        if let Some(target) = get("arch") {
            if target != tag && target != "universal" {
                return Err(format!("image architecture {target} does not match {tag}"));
            }
        }
        let app = get("app").or_else(|| get("default_app")).map(str::to_owned);
        let bootargs = get("bootargs").unwrap_or_default().to_owned();
        let (slot, suffix) = match get("active_slot") {
            None | Some("A") => (Slot::A, ""),
            Some("B") => (Slot::B, ".prev"),
            Some(other) => return Err(format!("invalid active_slot {other}")),
        };
        let kernel = read_boot(&mut fs, boot, &format!("kernel-{tag}{suffix}"), ram_bytes)?;
        let packed = read_boot(&mut fs, boot, &format!("makepad-jit-{tag}.elf.lz4"), ram_bytes)?;
        let jit = decode(&packed, ram_bytes - kernel.len())?;
        Ok(Self { kernel, slot, jit, disk: Some(disk), bootargs, app })
    }

    pub fn direct(kernel: &Path, disk: Option<&Path>, jit: Option<&Path>, ram_bytes: usize) -> Result<Self, String> {
        fn read(path: &Path, limit: usize) -> Result<Vec<u8>, String> {
            let failure = |e| format!("{}: {e}", path.display());
            let file = File::open(path).map_err(failure)?;
            let mut out = buffer(file.metadata().map_err(failure)?.len(), limit)?;
            file.read_exact_at(&mut out, 0).map_err(failure)?;
            Ok(out)
        }
        let kernel = read(kernel, ram_bytes)?;
        let jit = if let Some(path) = jit {
            let limit = ram_bytes - kernel.len();
            let raw = read(path, ram_bytes)?;
            if lz4_boot::is_mkplz4(&raw) { decode(&raw, limit)? }
            else if raw.len() <= limit { raw }
            else { return Err("kernel and JIT exceed guest RAM".into()); }
        } else { Vec::new() };
        Ok(Self { jit, disk: disk.map(disk_file).transpose()?, ..Self::new(kernel) })
    }

    pub(crate) fn arm_boot(&self, mem: &mut GuestMemory, config: &VmRunConfig, len: usize) -> Result<BootState, String> {
        let put = |mem: &mut GuestMemory, addr, data: &[u8]| {
            mem.write_bytes(addr, data).map_err(|e| format!("arm64 loader: {e:?}"))
        };
        // The linked ELF and the flat Image have the same head and in-memory
        // offsets. Enter at the Image branch, never the high-half ELF address.
        let span = if self.kernel.starts_with(b"\x7fELF") {
            let parsed = ParsedElf64::parse(&self.kernel, EM_AARCH64).map_err(|e| format!("kernel ELF: {e:?}"))?;
            let mut end = 0;
            for seg in parsed.segments() {
                let offset = seg.vaddr - VA_KERNEL_BASE;
                end = end.max(offset + seg.memsz);
                if end > len as u64 { return Err("arm64 ELF exceeds RAM".into()); }
                let bytes = &self.kernel[seg.offset as usize..][..seg.filesz as usize];
                put(mem, ARM_RAM + offset, bytes)?;
            }
            end
        } else {
            if self.kernel.len() > len { return Err("arm64 Image exceeds RAM".into()); }
            put(mem, ARM_RAM, &self.kernel)?;
            self.kernel.len() as u64
        };
        let mut header = [0; 64];
        mem.read_bytes(ARM_RAM, &mut header).map_err(|e| format!("Image header: {e:?}"))?;
        let h = ImageHeader::parse(&header).map_err(|e| format!("arm64 Image: {e:?}"))?;
        if h.text_offset != 0 || !h.code0_is_branch() || !(64..span as i64).contains(&h.branch_target())
            || h.flags & 7 != 2 || h.image_size < span || h.image_size > len as u64
        {
            return Err("expected a little-endian 4 KiB board-virt Image including its BSS size".into());
        }
        let layout = BootLayout::new(&h, span, ARM_RAM).ok_or("arm64 Image exceeds the address space")?;
        let (dtb, jit) = (layout.dtb, layout.initrd);
        let tree = self.device_tree(config, len, jit)?;
        if tree.len() > 2 << 20 { return Err("DTB exceeds the kernel's early mapping".into()); }
        put(mem, dtb, &tree)?;
        if !self.jit.is_empty() {
            if jit + self.jit.len() as u64 > ARM_RAM + len as u64 { return Err("JIT exceeds arm64 RAM".into()); }
            put(mem, jit, &self.jit)?;
        }
        Ok(BootState { entry: ARM_RAM, arg: dtb, ..BootState::default() })
    }

    pub(crate) fn device_tree(&self, cfg: &VmRunConfig, len: usize, jit: u64) -> Result<Vec<u8>, String> {
        let mut args = self.bootargs.clone();
        if let Some(app) = cfg.app_override.as_ref().or(self.app.as_ref()) {
            if app.is_empty() || app.contains(char::is_whitespace) { return Err("invalid app name".into()); }
            args = args.split_whitespace().filter(|s| !s.starts_with("app=")).collect::<Vec<_>>().join(" ");
            if !args.is_empty() { args.push(' '); }
            args.push_str("app=");
            args.push_str(app);
        }
        if args.contains('\0') || args.len() > len { return Err("invalid bootargs".into()); }
        let mut f = Fdt::default();
        f.root("makepad,virt");
        let initrd = (!self.jit.is_empty()).then(|| (jit, jit + self.jit.len() as u64));
        if cfg.arch != VmArch::Aarch64 {
            f.chosen(&args, initrd, None);
            return Ok(f.finish());
        }
        f.cells("interrupt-parent", &[GIC_PHANDLE]);
        f.chosen(&args, initrd, Some(&serial_path(devices::UART_PHYS)));
        f.memory(ARM_RAM, len as u64);
        f.cpus(cfg.cpus);
        f.psci();
        f.gic_v3(GICD, GICR, cfg.cpus);
        f.timer();
        f.ns16550a(devices::UART_PHYS, 4096, devices::UART_IRQ);
        f.node(&format!("framebuffer@{FB_PHYS:x}"));
        f.string("compatible", "simple-framebuffer");
        f.string("format", "a8r8g8b8");
        f.reg(&[FB_PHYS, FB_BYTES as u64]);
        for (name, value) in [("width", FB_WIDTH), ("height", FB_HEIGHT), ("stride", FB_WIDTH * 4)] {
            f.cells(name, &[value]);
        }
        f.end();
        for index in 0..3 {
            if index == 0 && self.disk.is_none() { continue; }
            let addr = VIRTIO_MMIO_BLK_PHYS + index * VIRTIO_MMIO_SLOT_LEN;
            f.virtio_mmio(addr, VIRTIO_MMIO_SLOT_LEN, 32 + 5 + index as u32);
        }
        Ok(f.finish())
    }
}
