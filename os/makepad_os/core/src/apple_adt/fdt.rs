//! The flattened device tree the kernel boots with, synthesized from the ADT: memory and its
//! reservations, CPUs (with their implementation-register block), the framebuffer, AIC, UARTs,
//! the watchdog, the DFU USB-C port and the host ports, SMC, the PCIe root complex and ANS2 NVMe.
//! Big-endian FDT v17 cells throughout; every node is written only from validated ADT values.
#![forbid(unsafe_code)]

use super::hw::cpu_impl_reg;
use super::*;
use core::fmt::{self, Write};

const STRINGS: &[u8] = b"compatible\0#address-cells\0#size-cells\0device_type\0reg\0ranges\0no-map\0model\0format\0width\0height\0stride\0reg-names\0apple,die-count\0apple,cluster-type\0interrupt-controller\0#interrupt-cells\0apple,dart-sid\0apple,dart-sid-mask\0apple,dart-vm-base\0apple,pmgr-ps-reg\0apple,sart-version\0apple,msi-range\0apple,port-macs\0apple,cpu-impl-reg\0";
struct FdtWriter<'a> {
    out: &'a mut [u8],
    pos: usize,
}
impl fmt::Write for FdtWriter<'_> {
    fn write_str(&mut self, s: &str) -> fmt::Result { self.put(s.as_bytes()).map_err(|_| fmt::Error) }
}
impl FdtWriter<'_> {
    fn put(&mut self, bytes: &[u8]) -> Result<()> {
        let end = self.pos.checked_add(bytes.len()).ok_or(AdtError::OutputFull)?;
        self.out.get_mut(self.pos..end).ok_or(AdtError::OutputFull)?.copy_from_slice(bytes);
        self.pos = end;
        Ok(())
    }
    fn align(&mut self) -> Result<()> { self.put(&[0; 3][..self.pos.wrapping_neg() & 3]) }
    fn tag(&mut self, n: u32) -> Result<()> { self.put(&n.to_be_bytes()) }
    fn node(&mut self, name: &str, address: Option<u64>) -> Result<()> {
        self.tag(1)?;
        self.put(name.as_bytes())?;
        if let Some(address) = address {
            write!(self, "@{address:x}").map_err(|_| AdtError::OutputFull)?;
        }
        self.put(&[0])?;
        self.align()
    }
    fn value(&mut self, key: &str, emit: impl FnOnce(&mut Self) -> Result<()>) -> Result<()> {
        let off = STRINGS
            .split_inclusive(|&b| b == 0)
            .scan(0, |off, s| {
                let at = *off;
                *off += s.len();
                Some((at, &s[..s.len() - 1]))
            })
            .find(|(_, s)| *s == key.as_bytes())
            .ok_or(AdtError::InvalidProperty)?
            .0;
        self.tag(3)?;
        let len_at = self.pos;
        self.tag(0)?;
        self.tag(off as u32)?;
        let start = self.pos;
        emit(self)?;
        self.out[len_at..len_at + 4].copy_from_slice(&((self.pos - start) as u32).to_be_bytes());
        self.align()
    }
    fn prop(&mut self, key: &str, v: &[u8]) -> Result<()> { self.value(key, |w| w.put(v)) }
    fn cells(&mut self, size: u32) -> Result<()> {
        self.prop("#address-cells", &2u32.to_be_bytes())?;
        self.prop("#size-cells", &size.to_be_bytes())
    }
    fn regs(&mut self, regs: impl IntoIterator<Item = Region>) -> Result<()> {
        self.value("reg", |w| {
            for r in regs {
                w.put(&r.base.to_be_bytes())?;
                w.put(&r.size.to_be_bytes())?;
            }
            Ok(())
        })
    }
}

/// Emit the boot subset in physical coordinates. The FDT is valid only on success.
/// A zero framebuffer base or None is a headless boot.
pub fn synthesize_apple_fdt(
    adt: &AdtView<'_>,
    fb: Option<AdtBootFb>,
    phys_base: u64,
    mem_size: u64,
    extra_reserved: &[Region],
    out: &mut [u8],
) -> Result<usize> {
    let hw = adt.hardware()?;
    let fb = fb.filter(|f| f.phys_base != 0);
    let fb_region = fb.map(|f| Region { base: f.phys_base, size: u64::from(f.stride) * u64::from(f.height) });
    if phys_base.checked_add(mem_size).is_none()
        || mem_size == 0
        || fb.is_some_and(|f| f.width == 0 || f.height == 0 || f.phys_base % 4 != 0 || f.stride % 4 != 0 || u64::from(f.width) * 4 > f.stride.into())
    {
        return Err(AdtError::InvalidRange);
    }
    let reserved = adt.reservations_for_ram(extra_reserved, fb_region, Some(Region { base: phys_base, size: mem_size }))?;
    let root = adt.find_path("/").ok_or(AdtError::InvalidProperty)?;
    let limit = out.len().min(MAX_FDT_SIZE);
    let mut w = FdtWriter { out: &mut out[..limit], pos: 0 };
    w.put(&[0; 56])?; // 40-byte v17 header plus the aligned reservation terminator
    w.node("", None)?;
    w.value("compatible", |w| {
        if let Some(board) = root.text("target-type").or_else(|| root.compats().next()) {
            let board = board.strip_prefix("apple,").unwrap_or(board);
            let board = board.strip_suffix("AP").unwrap_or(board);
            if !board.is_empty() && board.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                w.put(b"apple,")?;
                for b in board.bytes() {
                    w.put(&[b.to_ascii_lowercase()])?;
                }
                w.put(&[0])?;
            }
        }
        write!(w, "apple,t{:04x}\0", hw.chip_id).map_err(|_| AdtError::OutputFull)?;
        w.put(b"apple,arm-platform\0")
    })?;
    w.cells(2)?;
    if let Some(model) = root.text("model") {
        w.value("model", |w| {
            w.put(model.as_bytes())?;
            w.put(&[0])
        })?;
    }
    w.node("memory", Some(phys_base))?;
    w.prop("device_type", b"memory\0")?;
    w.regs([Region { base: phys_base, size: mem_size }])?;
    w.tag(2)?;
    w.node("reserved-memory", None)?;
    w.cells(2)?;
    w.prop("ranges", &[])?;
    for &r in reserved.as_slice() {
        w.node("region", Some(r.base))?;
        w.regs([r])?;
        w.prop("no-map", &[])?;
        w.tag(2)?;
    }
    w.tag(2)?;
    w.node("cpus", None)?;
    w.cells(0)?;
    let mut boot_cpu = 0;
    traverse(adt.bytes, |n, p| {
        if is_cpu(n, p) {
            let id = n.prop("reg").filter(|v| matches!(v.len(), 4 | 8)).and_then(number).ok_or(AdtError::InvalidRange)?;
            if n.text("state") == Some("running") {
                boot_cpu = u32::try_from(id).map_err(|_| AdtError::InvalidRange)?;
            }
            w.node("cpu", Some(id))?;
            w.prop("device_type", b"cpu\0")?;
            w.prop("reg", &id.to_be_bytes())?;
            if let Some(v) = n.prop("compatible") {
                w.value("compatible", |w| {
                    w.put(v)?;
                    if v.last() != Some(&0) { w.put(&[0])?; }
                    Ok(())
                })?;
            }
            if let Some(c @ ("E" | "M" | "P")) = n.text("cluster-type") { w.prop("apple,cluster-type", &[c.as_bytes()[0], 0])?; }
            if let Some(r) = cpu_impl_reg(n) {
                w.value("apple,cpu-impl-reg", |w| {
                    w.put(&r.base.to_be_bytes())?;
                    w.put(&r.size.to_be_bytes())
                })?;
            }
            w.tag(2)?;
        }
        Ok(false)
    })?;
    w.tag(2)?;
    // simple-framebuffer has no half-float format: a 64 bpp boot framebuffer is not handed on.
    let format = fb.and_then(|f| match f.format {
        FbFormat::X8R8G8B8 => Some("x8r8g8b8\0"),
        FbFormat::A8R8G8B8 => Some("a8r8g8b8\0"),
        FbFormat::X8B8G8R8 => Some("x8b8g8r8\0"),
        FbFormat::A8B8G8R8 => Some("a8b8g8r8\0"),
        FbFormat::X2R10G10B10 => Some("x2r10g10b10\0"),
        FbFormat::R5G6B5 => Some("r5g6b5\0"),
        FbFormat::Rgba16F => None,
    });
    if let (Some(f), Some(r), Some(format)) = (fb, fb_region, format) {
        w.node("chosen", None)?;
        w.cells(2)?;
        w.node("framebuffer", Some(r.base))?;
        w.prop("compatible", b"simple-framebuffer\0")?;
        w.regs([r])?;
        for (k, v) in [("width", f.width), ("height", f.height), ("stride", f.stride)] {
            w.prop(k, &v.to_be_bytes())?;
        }
        w.prop("format", format.as_bytes())?;
        w.tag(2)?;
        w.tag(2)?;
    }
    if let Some(a) = hw.aic {
        w.node("interrupt-controller", Some(a.registers.base))?;
        w.prop(
            "compatible",
            match a.gen {
                AicGen::V1 => b"apple,aic\0",
                AicGen::V2 => b"apple,aic2\0",
                AicGen::V3 => b"apple,aic3\0",
            },
        )?;
        w.regs(core::iter::once(a.registers).chain(a.event))?;
        w.prop("reg-names", if a.event.is_some() { b"core\0event\0" } else { b"core\0" })?;
        w.prop("interrupt-controller", &[])?;
        w.prop("#interrupt-cells", &(if a.die_count > 1 { 4u32 } else { 3 }).to_be_bytes())?;
        w.prop("apple,die-count", &a.die_count.to_be_bytes())?;
        w.tag(2)?;
    }
    for (name, compat, r) in
        [("serial", &b"apple,s5l-uart\0"[..], hw.s5l_uart), ("dockchannel-uart", b"apple,dockchannel-uart\0", hw.dockchannel_uart)]
    {
        if let Some(r) = r {
            w.node(name, Some(r.base))?;
            w.prop("compatible", compat)?;
            w.regs([r])?;
            w.tag(2)?;
        }
    }
    // The kernel's reboot path, USB-C console and SMC telemetry. A USB port is described only
    // with the DART stream it masters through.
    if let Some(r) = hw.wdt[0] {
        w.node("watchdog", Some(r.base))?;
        w.prop("compatible", b"apple,wdt\0")?;
        if let (Some(deadline), Some(config)) = (hw.wdt_ap_deadline, hw.wdt_ap_config) {
            w.regs([r, deadline, config])?;
            w.prop("reg-names", b"wdt\0ap-deadline\0ap-config\0")?;
        } else {
            w.regs([r])?;
        }
        w.tag(2)?;
    }
    if let Some((port, dart)) = hw.usb_dfu.and_then(|p| Some((p, p.dart?))) {
        usb_node(&mut w, b"makepad,apple-usb-drd\0", &port, dart, None)?;
    }
    for port in hw.usb_hosts.iter().flatten() {
        let Some(dart) = port.dart else { continue };
        let ps_reg = port.pmgr_dev_id.and_then(|id| adt.resolve_pmgr_ps_reg(id));
        usb_node(&mut w, b"makepad,apple-usb-host\0", port, dart, ps_reg)?;
    }
    if let Some(pcie) = adt.pcie()? { pcie_node(&mut w, &pcie, hw.chip_id)?; }
    if let Some(ans) = adt.ans_nvme()? {
        w.node("nvme", Some(ans.nvme.base))?;
        w.prop("compatible", b"apple,nvme-ans2\0")?;
        w.regs([ans.nvme, ans.asc].into_iter().chain(ans.sart))?;
        w.prop("reg-names", if ans.sart.is_some() { b"nvme\0asc\0sart\0" } else { b"nvme\0asc\0" })?;
        w.prop("apple,sart-version", &(if ans.sart_v3 { 3u32 } else { 2 }).to_be_bytes())?;
        if let Some(pa) = ans.pmgr_ps_reg { w.prop("apple,pmgr-ps-reg", &pa.to_be_bytes())?; }
        w.tag(2)?;
    }
    if let Some(asc) = hw.smc[0] {
        w.node("smc", Some(asc.base))?;
        w.prop("compatible", b"apple,smc\0")?;
        w.regs(hw.smc.iter().flatten().copied())?;
        w.tag(2)?;
    }
    w.tag(2)?;
    w.tag(9)?;
    let strings = w.pos;
    w.put(STRINGS)?;
    let fields = [0xd00dfeed, w.pos as u32, 56, strings as u32, 40, 17, 16, boot_cpu, STRINGS.len() as u32, (strings - 56) as u32];
    for (dst, v) in w.out[..40].chunks_exact_mut(4).zip(fields) {
        dst.copy_from_slice(&v.to_be_bytes());
    }
    Ok(w.pos)
}

fn usb_node(w: &mut FdtWriter, compat: &[u8], port: &AdtUsbPort, dart: Region, pmgr_ps_reg: Option<u64>) -> Result<()> {
    w.node("usb", Some(port.dwc3.base))?;
    w.prop("compatible", compat)?;
    w.regs([port.dwc3, dart].into_iter().chain(port.dart_blk))?;
    w.prop("reg-names", if port.dart_blk.is_some() { b"dwc3\0dart\0dart-blk\0" } else { b"dwc3\0dart\0" })?;
    w.prop("apple,dart-sid", &port.dart_sid.to_be_bytes())?;
    if port.dart_sid_mask != 0 && port.dart_sid_mask != 1u32.checked_shl(port.dart_sid).unwrap_or(0) {
        w.prop("apple,dart-sid-mask", &port.dart_sid_mask.to_be_bytes())?;
    }
    if port.dart_vm_base != 0 { w.prop("apple,dart-vm-base", &port.dart_vm_base.to_be_bytes())?; }
    if let Some(pa) = pmgr_ps_reg { w.prop("apple,pmgr-ps-reg", &pa.to_be_bytes())?; }
    w.tag(2)
}

/// `apple,pcie`: `reg` = ECAM, root-complex core, one block per port, then each port's DART;
/// standard 3-cell PCI `ranges` (big-endian); `apple,msi-range = <die base count>`;
/// `apple,port-macs` = one `<port, 0, mac[6]>` record per port with a factory MAC.
fn pcie_node(w: &mut FdtWriter, pcie: &AdtPcie, chip: u32) -> Result<()> {
    let ports = pcie.ports.iter().flatten();
    w.node("pcie", Some(pcie.ecam.base))?;
    w.value("compatible", |w| {
        write!(w, "apple,t{chip:04x}-pcie\0").map_err(|_| AdtError::OutputFull)?;
        w.put(b"apple,pcie\0")
    })?;
    w.prop("device_type", b"pci\0")?;
    w.prop("#address-cells", &3u32.to_be_bytes())?;
    w.prop("#size-cells", &2u32.to_be_bytes())?;
    w.regs([pcie.ecam, pcie.rc].into_iter().chain(ports.clone().map(|p| p.regs)).chain(ports.clone().filter_map(|p| p.dart)))?;
    w.value("reg-names", |w| {
        w.put(b"ecam\0rc\0")?;
        for p in ports.clone() {
            write!(w, "port{}\0", p.index).map_err(|_| AdtError::OutputFull)?;
        }
        for p in ports.clone().filter(|p| p.dart.is_some()) {
            write!(w, "dart{}\0", p.index).map_err(|_| AdtError::OutputFull)?;
        }
        Ok(())
    })?;
    w.value("ranges", |w| {
        for r in pcie.ranges.iter().flatten() {
            w.put(&r.pci_hi.to_be_bytes())?;
            for v in [r.pci_addr, r.cpu_addr, r.size] {
                w.put(&v.to_be_bytes())?;
            }
        }
        Ok(())
    })?;
    w.value("apple,msi-range", |w| {
        for v in [0, pcie.msi_aic_base, u32::from(pcie.msi_count)] {
            w.put(&v.to_be_bytes())?;
        }
        Ok(())
    })?;
    if ports.clone().any(|p| p.mac_addr.is_some()) {
        w.value("apple,port-macs", |w| {
            for p in ports.clone() {
                if let Some(mac) = p.mac_addr {
                    w.put(&[p.index, 0])?;
                    w.put(&mac)?;
                }
            }
            Ok(())
        })?;
    }
    if let Some(pa) = pcie.pmgr_ps_reg { w.prop("apple,pmgr-ps-reg", &pa.to_be_bytes())?; }
    w.tag(2)
}
