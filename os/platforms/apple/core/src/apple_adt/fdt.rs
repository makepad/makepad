//! The flattened device tree the kernel boots with, synthesized from the ADT: memory and its
//! reservations, CPUs (with their implementation-register block), the framebuffer, AIC, UARTs,
//! the watchdog, the DFU USB-C port and the host ports, SMC, the PCIe root complex and ANS2 NVMe.
//! Big-endian FDT v17 cells throughout; every node is written only from validated ADT values.
#![forbid(unsafe_code)]

use super::hw::cpu_impl_reg;
use super::*;
use crate::apple_silicon::soc_for_chip;
use core::fmt::{self, Write};

const STRINGS: &[u8] = b"compatible\0#address-cells\0#size-cells\0device_type\0reg\0ranges\0no-map\0model\0format\0width\0height\0stride\0reg-names\0apple,die-count\0apple,cluster-type\0interrupt-controller\0#interrupt-cells\0apple,dart-sid\0apple,dart-sid-mask\0apple,dart-vm-base\0apple,pmgr-ps-reg\0apple,sart-version\0apple,sart-exclusive-bounds\0apple,asc-v6\0apple,nvme-tl-wa\0apple,msi-range\0apple,port-macs\0apple,cpu-impl-reg\0apple,pmgr-cpu-start\0apple,dart-vm-size\0apple,pt-region\0apple,ufp\0apple,pmgr-ps-chain\0apple,port-perst-gpio\0apple,dart-tunables\0apple,lane-cfg\0apple,port-timing\0apple,apcie-common-tunables\0apple,apcie-phy-tunables\0apple,apcie-phy-ip-pll-tunables\0apple,apcie-phy-ip-auspma-tunables\0apple,apcie-axi2af-tunables\0apple,apcie-cio3pllcore-tunables\0apple,apcie-pcieclkgen-tunables\0apple,apcie-config-tunables\0apple,pcie-rc-tunables\0apple,pcie-rc-gen3-shadow-tunables\0apple,pcie-rc-gen4-shadow-tunables\0apple,clkreq-wait-time\0apple,bt-mac\0apple,bt-board\0apple,bt-reg-on\0makepad,stage1-secondary-entry-pa\0makepad,stage1-secondary-park-pa\0makepad,usb-hotload\0";

/// Optional Stage-1 v16+ locked-`RVBAR` secondary-CPU EL2 trampoline physical addresses emitted
/// under `/chosen` so Stage-2 (`apple_hv` or MakepadOS) can wake and re-park all secondary cores.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stage1SmpHandoff {
    /// Physical address of writable `u64` `STAGE1_SECONDARY_ENTRY_PA` cell in Stage-1 `__DATA`.
    pub secondary_entry_pa: u64,
    /// Physical address of resident `stage1_secondary_park` loop in Stage-1 `__TEXT_BOOT_EXEC`.
    pub secondary_park_pa: u64,
}

/// What Stage-1 records under `/chosen` for the kernel it hands off to.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stage1Chosen {
    /// Secondary-CPU trampolines, when Stage-1 parks the cores itself.
    pub smp: Option<Stage1SmpHandoff>,
    /// The kernel was uploaded over USB-C (`makepad,usb-hotload`). The developer chose
    /// it, so it boots in place of the store's A/B slot kernel.
    pub usb_hotload: bool,
}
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
    fn u64s(&mut self, key: &str, values: &[u64]) -> Result<()> {
        self.value(key, |w| values.iter().try_for_each(|v| w.put(&v.to_be_bytes())))
    }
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
    synthesize_apple_fdt_for_stage1(adt, fb, phys_base, mem_size, extra_reserved, Stage1Chosen::default(), out)
}

/// Same as [`synthesize_apple_fdt`], additionally emitting what Stage-1 records under
/// `/chosen`: the v16+ secondary-CPU EL2 trampolines and the USB hotload marker.
pub fn synthesize_apple_fdt_for_stage1(
    adt: &AdtView<'_>,
    fb: Option<AdtBootFb>,
    phys_base: u64,
    mem_size: u64,
    extra_reserved: &[Region],
    stage1: Stage1Chosen,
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
    // Without this node property a CPU stays where firmware left it, so only a chip whose
    // secondary start is proven gets one.
    let cpu_start = u16::try_from(hw.chip_id).ok().and_then(soc_for_chip)
        .filter(|s| s.support.smp.allows_writes())
        .and_then(|s| s.cpu_start_offset)
        .and_then(|off| adt.pmgr_reg0().filter(|r| r.size >= off + 0x20).map(|r| r.base + off));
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
            // Verbatim: an unfamiliar class must reach the kernel as one, not as an absent property.
            if let Some(c) = n.text("cluster-type") {
                w.value("apple,cluster-type", |w| {
                    w.put(c.as_bytes())?;
                    w.put(&[0])
                })?;
            }
            if let (Some(base), Some(bit), Some(cluster)) = (cpu_start, hw::cpu_enable_core_bit(n), hw::cpu_cluster_id(n, id)) {
                let start = base + 8 + 4 * u64::from(cluster);
                w.value("apple,pmgr-cpu-start", |w| {
                    w.put(&start.to_be_bytes())?;
                    w.put(&bit.to_be_bytes())
                })?;
            }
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
    let has_fb = fb.is_some() && fb_region.is_some() && format.is_some();
    let has_smp = stage1.smp.is_some_and(|s| s.secondary_entry_pa != 0 || s.secondary_park_pa != 0);
    if has_fb || has_smp || stage1.usb_hotload {
        w.node("chosen", None)?;
        if stage1.usb_hotload {
            w.prop("makepad,usb-hotload", &[])?;
        }
        if let Some(smp) = stage1.smp {
            if smp.secondary_entry_pa != 0 {
                w.prop("makepad,stage1-secondary-entry-pa", &smp.secondary_entry_pa.to_be_bytes())?;
            }
            if smp.secondary_park_pa != 0 {
                w.prop("makepad,stage1-secondary-park-pa", &smp.secondary_park_pa.to_be_bytes())?;
            }
        }
        if let (Some(f), Some(r), Some(format)) = (fb, fb_region, format) {
            w.cells(2)?;
            w.node("framebuffer", Some(r.base))?;
            w.prop("compatible", b"simple-framebuffer\0")?;
            w.regs([r])?;
            for (k, v) in [("width", f.width), ("height", f.height), ("stride", f.stride)] {
                w.prop(k, &v.to_be_bytes())?;
            }
            w.prop("format", format.as_bytes())?;
            w.tag(2)?;
        }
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
    if let Some(pcie) = adt.pcie()? { pcie_node(&mut w, adt, &pcie, hw.chip_id)?; }
    if let Some(ans) = adt.ans_nvme()? {
        w.node("nvme", Some(ans.nvme.base))?;
        w.prop("compatible", if ans.is_ans3 { b"apple,nvme-ans3\0apple,nvme-ans2\0" } else { b"apple,nvme-ans2\0" })?;
        let mut regs = [Region::default(); 5];
        let mut rn = 0usize;
        let mut names = [0u8; 48];
        let mut nn = 0usize;
        let mut push_reg = |name: &[u8], r: Region| {
            regs[rn] = r;
            rn += 1;
            names[nn..nn + name.len()].copy_from_slice(name);
            nn += name.len();
        };
        push_reg(b"nvme\0", ans.nvme);
        push_reg(b"asc\0", ans.asc);
        if let Some(r) = ans.sart { push_reg(b"sart\0", r); }
        if let Some(r) = ans.queue_bar { push_reg(b"queue\0", r); }
        if let Some(r) = ans.sart_canary { push_reg(b"sart-canary\0", r); }
        w.regs(regs[..rn].iter().copied())?;
        w.prop("reg-names", &names[..nn])?;
        w.prop("apple,sart-version", &(if ans.sart_v3 { 3u32 } else { 2 }).to_be_bytes())?;
        if ans.sart_exclusive_bounds { w.prop("apple,sart-exclusive-bounds", &[])?; }
        if ans.asc_v6 { w.prop("apple,asc-v6", &[])?; }
        if ans.nvme_tl_wa { w.prop("apple,nvme-tl-wa", &[])?; }
        if ans.pmgr_chain_len > 0 {
            w.u64s("apple,pmgr-ps-reg", &ans.pmgr_chain[..usize::from(ans.pmgr_chain_len)])?;
        } else if let Some(pa) = ans.pmgr_ps_reg {
            w.prop("apple,pmgr-ps-reg", &pa.to_be_bytes())?;
        }
        w.tag(2)?;
    }
    if let Some(asc) = hw.smc[0] {
        w.node("smc", Some(asc.base))?;
        w.prop("compatible", if hw.smc_asc_v6 { b"iop,ascwrap-v6\0apple,smc\0" } else { b"apple,smc\0" })?;
        w.regs(hw.smc.iter().flatten().copied())?;
        w.tag(2)?;
    }
    let display = adt.display_graph();
    for pipe in display.pipes.iter().flatten() { display_pipe_node(&mut w, pipe)?; }
    if let Some(phy) = display.dptx {
        w.node("dptx-phy", Some(phy.regs[0].base))?;
        w.prop("compatible", b"makepad,apple-dptx-phy\0")?;
        w.regs(phy.regs)?;
        if phy.domains_complete && phy.domains_len > 0 {
            w.u64s("apple,pmgr-ps-reg", &phy.domains[..usize::from(phy.domains_len)])?;
        }
        w.tag(2)?;
    }
    if let Some(hpd) = display.hpd {
        w.node("hdmi-hpd", Some(hpd.pin_reg.base))?;
        w.prop("compatible", b"makepad,apple-hdmi-hpd\0")?;
        w.regs([hpd.pin_reg])?;
        w.tag(2)?;
    }
    if hw.chip_id == 0x8132 {
        if let Some((ecpu, pcpu)) = adt.t8132_cpu_dvfs_regs() {
            w.node("cpu-dvfs", Some(ecpu.base))?;
            w.prop("compatible", b"makepad,apple-t8132-cpu-dvfs\0")?;
            w.regs([ecpu, pcpu])?;
            w.prop("reg-names", b"ecpu0\0pcpu0\0")?;
            w.tag(2)?;
        }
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

fn display_pipe_node(w: &mut FdtWriter, pipe: &AdtDisplayPipe) -> Result<()> {
    let (fw, scan) = (&pipe.fw_dart, &pipe.scan_dart);
    w.node("display-pipe", Some(pipe.asc.base))?;
    w.prop("compatible", if pipe.asc_v6 { b"iop,ascwrap-v6\0makepad,apple-dcp\0" } else { b"makepad,apple-dcp\0" })?;
    let regs = [(b"asc\0".as_slice(), Some(pipe.asc)), (b"dart-dcp\0", Some(fw.regs)),
        (b"dart-dcp-blk\0", fw.regs_blk), (b"dart-disp\0", Some(scan.regs)), (b"dart-disp-blk\0", scan.regs_blk)];
    w.regs(regs.iter().filter_map(|&(_, r)| r))?;
    w.value("reg-names", |w| regs.iter().filter(|(_, r)| r.is_some()).try_for_each(|(name, _)| w.put(name)))?;
    for (key, a, b) in [("apple,dart-sid", u32::from(fw.sid), u32::from(scan.sid)), ("apple,dart-sid-mask", fw.sid_mask, scan.sid_mask)] {
        w.value(key, |w| { w.tag(a)?; w.tag(b) })?;
    }
    w.u64s("apple,dart-vm-base", &[fw.vm_base, scan.vm_base])?;
    w.u64s("apple,dart-vm-size", &[fw.vm_size, scan.vm_size])?;
    w.value("apple,pt-region", |w| {
        for dart in [fw, scan] {
            let triple = dart.pt.map_or([0; 3], |p| [p.region.base, p.region.base + p.region.size, p.l2_tt]);
            for v in triple { w.put(&v.to_be_bytes())?; }
        }
        Ok(())
    })?;
    if pipe.domains_complete && pipe.domains_len > 0 {
        w.u64s("apple,pmgr-ps-reg", &pipe.domains[..usize::from(pipe.domains_len)])?;
    }
    if let Some(ufp) = pipe.ufp { w.prop("apple,ufp", &u32::from(ufp).to_be_bytes())?; }
    w.tag(2)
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

/// `apple,pcie`: `reg` = ECAM, root-complex core, optional Gen4 common/GPIO blocks, one block per
/// port (plus optional `portN-phy` glue and `portN-intr2axi`), then each port's DART; standard 3-cell PCI `ranges`
/// (big-endian); `apple,msi-range = <die base count>`; `apple,port-macs` = one `<port, 0, mac[6]>`
/// record per port with a factory MAC; plus optional `apple,pmgr-ps-chain`, `apple,dart-vm-base`,
/// `apple,dart-vm-size`, `apple,port-perst-gpio`, and `apple,dart-tunables`.
fn pcie_node(w: &mut FdtWriter, adt: &AdtView<'_>, pcie: &AdtPcie, chip: u32) -> Result<()> {
    let ports = pcie.ports.iter().flatten();
    let extras = [
        (b"phy\0".as_slice(), pcie.phy),
        (b"phy-ip\0", pcie.phy_ip),
        (b"axi2af\0", pcie.axi2af),
        (b"clkgen\0", pcie.clkgen),
        (b"cio3pll\0", pcie.cio3pll),
        (b"gpio0\0", pcie.gpio0),
    ];
    w.node("pcie", Some(pcie.ecam.base))?;
    w.value("compatible", |w| {
        if pcie.is_t8132 {
            w.put(b"apple,pcie-gen4\0")?;
        }
        write!(w, "apple,t{chip:04x}-pcie\0").map_err(|_| AdtError::OutputFull)?;
        w.put(b"apple,pcie\0")
    })?;
    w.prop("device_type", b"pci\0")?;
    w.prop("#address-cells", &3u32.to_be_bytes())?;
    w.prop("#size-cells", &2u32.to_be_bytes())?;
    w.regs(
        [pcie.ecam, pcie.rc]
            .into_iter()
            .chain(extras.iter().filter_map(|&(_, r)| r))
            .chain(ports.clone().map(|p| p.regs))
            .chain(ports.clone().flat_map(|p| p.phy_glue.into_iter().chain(p.intr2axi)))
            .chain(ports.clone().filter_map(|p| p.dart)),
    )?;
    w.value("reg-names", |w| {
        w.put(b"ecam\0rc\0")?;
        for &(name, r) in &extras {
            if r.is_some() { w.put(name)?; }
        }
        for p in ports.clone() {
            write!(w, "port{}\0", p.index).map_err(|_| AdtError::OutputFull)?;
        }
        for p in ports.clone() {
            if p.phy_glue.is_some() {
                write!(w, "port{}-phy\0", p.index).map_err(|_| AdtError::OutputFull)?;
            }
            if p.intr2axi.is_some() {
                write!(w, "port{}-intr2axi\0", p.index).map_err(|_| AdtError::OutputFull)?;
            }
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
    if ports.clone().any(|p| p.dart_vm_base != 0) {
        w.value("apple,dart-vm-base", |w| {
            for p in ports.clone().filter(|p| p.dart_vm_base != 0) {
                w.put(&u32::from(p.index).to_be_bytes())?;
                w.put(&0u32.to_be_bytes())?;
                w.put(&p.dart_vm_base.to_be_bytes())?;
            }
            Ok(())
        })?;
    }
    if ports.clone().any(|p| p.dart_vm_size != 0) {
        w.value("apple,dart-vm-size", |w| {
            for p in ports.clone().filter(|p| p.dart_vm_size != 0) {
                w.put(&u32::from(p.index).to_be_bytes())?;
                w.put(&0u32.to_be_bytes())?;
                w.put(&p.dart_vm_size.to_be_bytes())?;
            }
            Ok(())
        })?;
    }
    if ports.clone().any(|p| p.perst_pin.is_some() || p.clkreq_pin.is_some() || p.has_bridge) {
        w.value("apple,port-perst-gpio", |w| {
            for p in ports.clone().filter(|p| p.perst_pin.is_some() || p.clkreq_pin.is_some() || p.has_bridge) {
                let flags = u32::from(p.manual_enable) | (u32::from(p.max_link_speed) << 4) | (u32::from(p.has_bridge) << 12)
                    | (u32::from(p.appclk_auto_dis) << 16) | (u32::from(p.perst_active_high) << 17)
                    | (u32::from(p.has_bt_pcie) << 18);
                w.put(&u32::from(p.index).to_be_bytes())?;
                w.put(&p.perst_pin.unwrap_or(u32::MAX).to_be_bytes())?;
                w.put(&p.clkreq_pin.unwrap_or(u32::MAX).to_be_bytes())?;
                w.put(&flags.to_be_bytes())?;
            }
            Ok(())
        })?;
    }
    if let Some(mac) = pcie.bt_mac {
        w.prop("apple,bt-mac", &mac)?;
    }
    if let Some(board) = pcie.bt_board() {
        w.value("apple,bt-board", |w| {
            w.put(board.as_bytes())?;
            w.put(&[0])
        })?;
    }
    if let Some(reg_on) = pcie.bt_reg_on {
        w.value("apple,bt-reg-on", |w| {
            w.put(&reg_on.key)?;
            w.put(&reg_on.base)?;
            w.tag(reg_on.delay_ms)
        })?;
    }
    if ports.clone().any(|p| p.dart_tunables_len > 0) {
        w.value("apple,dart-tunables", |w| {
            for p in ports.clone() {
                for t in &p.dart_tunables[..usize::from(p.dart_tunables_len)] {
                    w.put(&u32::from(p.index).to_be_bytes())?;
                    w.put(&t.offset.to_be_bytes())?;
                    w.put(&t.mask.to_be_bytes())?;
                    w.put(&t.value.to_be_bytes())?;
                }
            }
            Ok(())
        })?;
    }
    if pcie.is_t8132 {
        w.prop("apple,lane-cfg", &pcie.lane_cfg.to_be_bytes())?;
        let bridges = ports.clone().filter(|p| p.has_bridge);
        w.value("apple,port-timing", |w| {
            for p in bridges.clone() {
                w.tag(u32::from(p.index))?;
                w.tag(p.t_refclk_to_perst_us)?;
                w.tag(p.perst_to_config_ms)?;
            }
            Ok(())
        })?;
        if bridges.clone().any(|p| p.clkreq_wait_ms != 0) {
            w.value("apple,clkreq-wait-time", |w| {
                for p in bridges.filter(|p| p.clkreq_wait_ms != 0) {
                    w.tag(u32::from(p.index))?;
                    w.tag(p.clkreq_wait_ms)?;
                }
                Ok(())
            })?;
        }
        pcie_tunables(w, adt, pcie)?;
    }
    if pcie.is_t8132 && pcie.pmgr_chain_len > 0 {
        w.u64s("apple,pmgr-ps-chain", &pcie.pmgr_chain[..usize::from(pcie.pmgr_chain_len)])?;
    }
    if let Some(pa) = pcie.pmgr_ps_reg { w.prop("apple,pmgr-ps-reg", &pa.to_be_bytes())?; }
    w.tag(2)
}

/// Borrow just the property sources. Even large PHY tables stream straight into the FDT.
fn pcie_tunables(w: &mut FdtWriter, adt: &AdtView<'_>, pcie: &AdtPcie) -> Result<()> {
    let (host, _) = adt.apcie_node()?.ok_or(AdtError::InvalidProperty)?;
    let mut bridges = [None; MAX_PCIE_PORTS];
    adt.walk(|n, path| {
        if n.depth == 3 && under_arm_io(path) && path[2].is_some_and(|p| p.name == host.name) && n.enabled() {
            if let Some(i) = hw::bridge_port_index(n).filter(|&i| pcie.ports.get(i).and_then(Option::as_ref).is_some_and(|p| p.has_bridge)) {
                bridges[i] = Some(*n);
            }
        }
        false
    });
    for key in [
        "apple,apcie-common-tunables", "apple,apcie-phy-tunables", "apple,apcie-phy-ip-pll-tunables",
        "apple,apcie-phy-ip-auspma-tunables", "apple,apcie-axi2af-tunables",
        "apple,apcie-cio3pllcore-tunables", "apple,apcie-pcieclkgen-tunables",
    ] {
        write_pcie_table(w, key, [(None, host)].into_iter())?;
    }
    for key in [
        "apple,apcie-config-tunables", "apple,pcie-rc-tunables",
        "apple,pcie-rc-gen3-shadow-tunables", "apple,pcie-rc-gen4-shadow-tunables",
    ] {
        let sources = bridges.iter().enumerate().filter_map(|(i, n)| Some((Some(i as u32), (*n)?)));
        write_pcie_table(w, key, sources)?;
    }
    Ok(())
}

fn write_pcie_table<'a>(
    w: &mut FdtWriter, key: &str, sources: impl Iterator<Item = (Option<u32>, AdtNode<'a>)>,
) -> Result<()> {
    let adt_key = &key["apple,".len()..];
    let mut records = sources.flat_map(|(port, n)| n.tunables32(adt_key).map(move |t| (port, t))).peekable();
    if records.peek().is_none() { return Ok(()); }
    w.value(key, |w| {
        for (port, t) in records {
            if let Some(i) = port { w.tag(i)?; }
            w.tag(t.offset)?;
            w.tag(t.mask)?;
            w.tag(t.value)?;
        }
        Ok(())
    })
}
