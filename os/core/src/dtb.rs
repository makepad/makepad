#![forbid(unsafe_code)]
//! Flattened device tree (FDT/DTB v17) parser: zero allocation, bounds-checked, big-endian.
//! Enough for boot discovery on QEMU `virt`, Raspberry Pi 5 (BCM2712) and Apple Silicon (m1n1):
//! memory, CPUs, the interrupt controller by `compatible`, and a `simple-framebuffer`.
//!
//! The Rockchip RK3399 boards (the Rigol DHO900 among them) add what their memory map and
//! drivers need: memory banks split around the TrustZone carve-out, `/reserved-memory` and
//! `/memreserve/` entries, the root `compatible` list, `/chosen` boot arguments and initrd,
//! `reg-names` lookups and interrupt specifiers decoded to GIC interrupt ids.

use crate::abi::PixelFormat;
use crate::hal::HalError;

const FDT_MAGIC: u32 = 0xD00D_FEED;
const FDT_BEGIN_NODE: u32 = 1;
const FDT_END_NODE: u32 = 2;
const FDT_PROP: u32 = 3;
const FDT_NOP: u32 = 4;
const FDT_END: u32 = 9;
const MAX_DEPTH: usize = 16;

#[derive(Clone, Copy)]
pub struct DtbView<'a> {
    bytes: &'a [u8],
    struct_off: usize,
    struct_end: usize,
    strings_off: usize,
    strings_end: usize,
}

#[derive(Clone, Copy)]
pub struct DtbNode<'a> {
    pub name: &'a str,
    pub unit_addr: &'a str,
    pub depth: usize,
    /// `#address-cells` / `#size-cells` of the parent: how this node's `reg` is laid out.
    pub addr_cells: u32,
    pub size_cells: u32,
    parent: &'a str,
    view: DtbView<'a>,
    props_off: usize,
    // Structure offsets are 32-bit in the FDT header. Keep the path, so
    // translating a register never needs another walk over the tree.
    ancestors: [u32; MAX_DEPTH],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DtbProp<'a> {
    pub name: &'a str,
    pub value: &'a [u8],
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DtbMemRegion {
    pub base: u64,
    pub size: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DtbFramebuffer {
    pub phys_base: u64,
    pub size: u64,
    pub width: u32,
    pub height: u32,
    pub stride_bytes: u32,
    pub format: PixelFormat,
    /// 16 denotes RGB565 (no PAL pixel-format code), 32 denotes the two
    /// byte orders in PixelFormat, and 0 denotes an unsupported format.
    pub bpp: u32,
}

/// At most this many ranges in a `DtbRegionList`: memory banks, or reserved carve-outs.
pub const DTB_MAX_REGIONS: usize = 32;

/// A fixed-capacity list of physical ranges, so the parser stays allocation-free. Ranges past
/// the capacity are counted in `dropped`, never silently lost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DtbRegionList {
    regions: [DtbMemRegion; DTB_MAX_REGIONS],
    len: usize,
    /// Ranges that did not fit.
    pub dropped: usize,
}

impl Default for DtbRegionList {
    fn default() -> Self {
        Self { regions: [DtbMemRegion::default(); DTB_MAX_REGIONS], len: 0, dropped: 0 }
    }
}

impl DtbRegionList {
    pub fn push(&mut self, region: DtbMemRegion) {
        if region.size == 0 {
            return;
        }
        if self.len < DTB_MAX_REGIONS {
            self.regions[self.len] = region;
            self.len += 1;
        } else {
            self.dropped += 1;
        }
    }
    pub fn as_slice(&self) -> &[DtbMemRegion] {
        &self.regions[..self.len]
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    /// Total bytes over every range.
    pub fn total_bytes(&self) -> u64 {
        self.as_slice().iter().map(|r| r.size).sum()
    }
}

/// One interrupt specifier of a node's `interrupts` property, as many cells as the interrupt
/// parent's `#interrupt-cells` says (up to four are kept).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DtbIrqSpec {
    pub cells: [u32; 4],
    pub count: u32,
}

/// GIC specifier type cell: shared peripheral interrupt.
pub const GIC_SPI: u32 = 0;
/// GIC specifier type cell: private peripheral interrupt.
pub const GIC_PPI: u32 = 1;

impl DtbIrqSpec {
    /// The GIC interrupt id of a 3- or 4-cell `arm,gic-v3` / `arm,gic-400` specifier
    /// (`<type number flags [ppi-partition]>`): SPI n is id 32 + n, PPI n is id 16 + n.
    pub fn gic_intid(&self) -> Option<u32> {
        if self.count < 3 {
            return None;
        }
        match self.cells[0] {
            GIC_SPI => self.cells[1].checked_add(32),
            GIC_PPI if self.cells[1] < 16 => Some(16 + self.cells[1]),
            _ => None,
        }
    }
    /// The trigger flags cell of a GIC specifier (1 = rising edge, 4 = level high, 8 = level low).
    pub fn gic_flags(&self) -> Option<u32> {
        (self.count >= 3).then_some(self.cells[2])
    }
}

/// The interrupt specifiers of one node, decoded `cells` at a time.
#[derive(Clone, Copy)]
pub struct DtbIrqIter<'a> {
    value: &'a [u8],
    cells: u32,
    off: usize,
}

impl Iterator for DtbIrqIter<'_> {
    type Item = DtbIrqSpec;
    fn next(&mut self) -> Option<DtbIrqSpec> {
        let step = self.cells as usize * 4;
        if step == 0 || self.off + step > self.value.len() {
            return None;
        }
        let mut spec = DtbIrqSpec { cells: [0; 4], count: self.cells };
        for i in 0..self.cells as usize {
            let v = be32(self.value, self.off + i * 4)?;
            if i < 4 {
                spec.cells[i] = v;
            }
        }
        spec.count = self.cells.min(4);
        self.off += step;
        Some(spec)
    }
}

/// The NUL-separated strings of a string-list property (`compatible`, `reg-names`, ...).
#[derive(Clone, Copy)]
pub struct DtbStrIter<'a> {
    rest: &'a [u8],
}

impl<'a> Iterator for DtbStrIter<'a> {
    type Item = &'a str;
    fn next(&mut self) -> Option<&'a str> {
        while !self.rest.is_empty() {
            let end = self.rest.iter().position(|&b| b == 0).unwrap_or(self.rest.len());
            let (s, rest) = self.rest.split_at(end);
            self.rest = rest.get(1..).unwrap_or(&[]);
            if s.is_empty() {
                continue;
            }
            if let Ok(s) = core::str::from_utf8(s) {
                return Some(s);
            }
        }
        None
    }
}

/// Removes `[cut.base, cut.base + cut.size)` from every range of `list`, splitting a range a
/// cut lands inside of.
fn subtract_range(list: &mut DtbRegionList, cut: DtbMemRegion) {
    let cut_end = cut.base.saturating_add(cut.size);
    if cut.size == 0 {
        return;
    }
    let mut out = DtbRegionList { dropped: list.dropped, ..DtbRegionList::default() };
    for r in list.as_slice() {
        let end = r.base.saturating_add(r.size);
        if cut_end <= r.base || cut.base >= end {
            out.push(*r);
            continue;
        }
        if cut.base > r.base {
            out.push(DtbMemRegion { base: r.base, size: cut.base - r.base });
        }
        if cut_end < end {
            out.push(DtbMemRegion { base: cut_end, size: end - cut_end });
        }
    }
    *list = out;
}

enum Token<'a> {
    Begin(&'a str),
    End,
    Prop(&'a str, &'a [u8]),
    Finish,
}

fn be32(bytes: &[u8], off: usize) -> Option<u32> {
    let s = bytes.get(off..off.checked_add(4)?)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn cstr(bytes: &[u8], off: usize, end: usize) -> Option<(&str, usize)> {
    let s = bytes.get(off..end)?;
    let nul = s.iter().position(|&b| b == 0)?;
    Some((core::str::from_utf8(&s[..nul]).ok()?, off + nul + 1))
}

fn cells(value: &[u8], off: usize, n: u32) -> Option<u64> {
    let mut v = 0u64;
    if n > 2 { return None; }
    for i in 0..n as usize {
        v = v << 32 | u64::from(be32(value, off + i * 4)?);
    }
    Some(v)
}

impl<'a> DtbProp<'a> {
    pub fn as_u32(&self) -> Option<u32> {
        if self.value.len() == 4 {
            be32(self.value, 0)
        } else {
            None
        }
    }
    /// The first string of the value, without its NUL.
    pub fn as_str(&self) -> Option<&'a str> {
        cstr(self.value, 0, self.value.len()).map(|(s, _)| s)
    }
    /// Every string of a string-list value.
    pub fn strings(&self) -> DtbStrIter<'a> {
        DtbStrIter { rest: self.value }
    }
    /// A one- or two-cell number (`u32` or big-endian `u64`), as `/chosen/linux,initrd-*` are.
    pub fn as_u64(&self) -> Option<u64> {
        match self.value.len() {
            4 => be32(self.value, 0).map(u64::from),
            8 => cells(self.value, 0, 2),
            _ => None,
        }
    }
}

impl<'a> DtbNode<'a> {
    pub fn parent_name(&self) -> &'a str {
        self.parent
    }

    pub fn prop(&self, name: &str) -> Option<DtbProp<'a>> {
        self.prop_at(self.props_off, name)
    }

    fn prop_at(&self, mut off: usize, name: &str) -> Option<DtbProp<'a>> {
        // A node's properties come before its children.
        while let Ok(Token::Prop(n, value)) = self.view.token(&mut off) {
            if n == name {
                return Some(DtbProp { name: n, value });
            }
        }
        None
    }

    pub fn is_compatible(&self, compat: &str) -> bool {
        self.prop("compatible").is_some_and(|p| p.value.split(|&b| b == 0).any(|s| s == compat.as_bytes()))
    }

    /// The `index`-th `(address, size)` pair of `reg`.
    pub fn reg(&self, index: usize) -> Option<(u64, u64)> {
        let reg = self.prop("reg")?;
        if self.addr_cells > 2 || self.size_cells > 2 { return None; }
        let entry = (self.addr_cells + self.size_cells) as usize * 4;
        let off = index.checked_mul(entry)?;
        if entry == 0 || off.checked_add(entry)? > reg.value.len() {
            return None;
        }
        let addr = cells(reg.value, off, self.addr_cells)?;
        let size = cells(reg.value, off + self.addr_cells as usize * 4, self.size_cells)?;
        Some((addr, size))
    }

    /// Translate a one- or two-cell bus address to a CPU physical address.
    /// An empty ranges property is identity. Missing ranges is not a bus
    /// mapping, except for /chosen which contains firmware handoff data.
    /// Reject a window crossing, including overflow at the last byte.
    pub fn reg_translated(&self, index: usize) -> Option<(u64, u64)> {
        let (mut addr, size) = self.reg(index)?;
        let last = size.saturating_sub(1);
        let fits = |addr: u64, width: u32| match width {
            1 => addr.checked_add(last).is_some_and(|end| end <= u64::from(u32::MAX)),
            2 => addr.checked_add(last).is_some(),
            _ => false,
        };
        let mut child = self.addr_cells;
        let mut length = self.size_cells;
        if !fits(addr, child) { return None; }
        for depth in (1..self.depth).rev() {
            let property = |d: usize, name: &str| self.prop_at(self.ancestors[d] as usize, name).map(|p| p.value);
            let width = |name, default| match property(depth - 1, name) {
                None => Some(default),
                Some(v) if v.len() == 4 => be32(v, 0).filter(|n| *n <= 2),
                _ => None,
            };
            let parent = width("#address-cells", 2)?;
            let ranges = match property(depth, "ranges") {
                Some(v) => v,
                None if self.depth == 2 && self.parent == "chosen" => &[],
                None => return None,
            };
            if !ranges.is_empty() {
                let stride = (child + parent + length) as usize * 4;
                if length == 0 || ranges.len() % stride != 0 { return None; }
                addr = ranges.chunks_exact(stride).find_map(|r| {
                    let delta = addr.checked_sub(cells(r, 0, child)?)?;
                    let len = cells(r, (child + parent) as usize * 4, length)?;
                    if delta.checked_add(last)? >= len { return None; }
                    cells(r, child as usize * 4, parent)?.checked_add(delta)
                })?;
            }
            if !fits(addr, parent) { return None; }
            child = parent;
            length = width("#size-cells", 1)?;
        }
        Some((addr, size))
    }

    /// The `reg` entry `reg-names` calls `name`.
    pub fn reg_by_name(&self, name: &str) -> Option<(u64, u64)> {
        let index = self.prop("reg-names")?.strings().position(|n| n == name)?;
        self.reg(index)
    }

    /// The node's `phandle` (or legacy `linux,phandle`).
    pub fn phandle(&self) -> Option<u32> {
        self.prop("phandle").or_else(|| self.prop("linux,phandle")).and_then(|p| p.as_u32())
    }

    /// The node and its ancestors are available. An enabled peripheral
    /// behind a disabled bus must not be probed.
    pub fn is_enabled(&self) -> bool {
        let enabled = |off| self.prop_at(off, "status").is_none_or(|p| matches!(p.as_str(), Some("okay" | "ok")));
        enabled(self.props_off) && self.ancestors[..self.depth].iter().all(|off| enabled(*off as usize))
    }

    /// The specifiers of `interrupts`, `cells` cells each (the interrupt parent's
    /// `#interrupt-cells`; `DtbView::interrupt_cells` finds it).
    pub fn interrupts_with_cells(&self, cells: u32) -> DtbIrqIter<'a> {
        let value = self.prop("interrupts").map_or(&[][..], |p| p.value);
        DtbIrqIter { value, cells, off: 0 }
    }
}

impl<'a> DtbView<'a> {
    /// Checks the header (magic, version, block bounds) and walks the whole structure block
    /// once, so a truncated or unbalanced blob is refused here and not half-way through boot.
    pub fn parse(bytes: &'a [u8]) -> Result<Self, HalError> {
        if be32(bytes, 0) != Some(FDT_MAGIC) {
            return Err(HalError::InvalidArg);
        }
        let field = |i: usize| be32(bytes, i * 4).map(|v| v as usize).ok_or(HalError::InvalidArg);
        let total = field(1)?;
        let struct_off = field(2)?;
        let strings_off = field(3)?;
        let version = field(5)?;
        let last_compatible = field(6)?;
        let strings_size = field(8)?;
        let struct_size = field(9)?;
        if total > bytes.len() || !(16..=17).contains(&last_compatible) || version < 16 {
            return Err(HalError::InvalidArg);
        }
        let struct_end = struct_off.checked_add(struct_size).ok_or(HalError::InvalidArg)?;
        let strings_end = strings_off.checked_add(strings_size).ok_or(HalError::InvalidArg)?;
        if struct_off < 40 || struct_end > total || strings_end > total || struct_off % 4 != 0 {
            return Err(HalError::InvalidArg);
        }
        let view = Self { bytes: &bytes[..total], struct_off, struct_end, strings_off, strings_end };
        let mut off = struct_off;
        let mut depth = 0usize;
        loop {
            match view.token(&mut off)? {
                Token::Begin(_) => {
                    depth += 1;
                    if depth > MAX_DEPTH {
                        return Err(HalError::InvalidArg);
                    }
                }
                Token::End => depth = depth.checked_sub(1).ok_or(HalError::InvalidArg)?,
                Token::Prop(..) => {
                    if depth == 0 {
                        return Err(HalError::InvalidArg);
                    }
                }
                Token::Finish => break,
            }
        }
        if depth != 0 {
            return Err(HalError::InvalidArg);
        }
        Ok(view)
    }

    pub fn total_size(&self) -> usize {
        self.bytes.len()
    }

    fn token(&self, off: &mut usize) -> Result<Token<'a>, HalError> {
        loop {
            if *off + 4 > self.struct_end {
                return Err(HalError::InvalidArg);
            }
            let tag = be32(self.bytes, *off).ok_or(HalError::InvalidArg)?;
            *off += 4;
            match tag {
                FDT_NOP => continue,
                FDT_BEGIN_NODE => {
                    let (name, next) = cstr(self.bytes, *off, self.struct_end).ok_or(HalError::InvalidArg)?;
                    *off = next.next_multiple_of(4);
                    return Ok(Token::Begin(name));
                }
                FDT_END_NODE => return Ok(Token::End),
                FDT_PROP => {
                    let len = be32(self.bytes, *off).ok_or(HalError::InvalidArg)? as usize;
                    let name_off = be32(self.bytes, *off + 4).ok_or(HalError::InvalidArg)? as usize;
                    let start = *off + 8;
                    let end = start.checked_add(len).ok_or(HalError::InvalidArg)?;
                    if end > self.struct_end {
                        return Err(HalError::InvalidArg);
                    }
                    let name_at = self.strings_off.checked_add(name_off).ok_or(HalError::InvalidArg)?;
                    let (name, _) = cstr(self.bytes, name_at, self.strings_end).ok_or(HalError::InvalidArg)?;
                    *off = end.next_multiple_of(4);
                    return Ok(Token::Prop(name, &self.bytes[start..end]));
                }
                FDT_END => return Ok(Token::Finish),
                _ => return Err(HalError::InvalidArg),
            }
        }
    }

    /// Visits every node in tree order; returns the first one `visit` accepts.
    pub fn find_node(&self, mut visit: impl FnMut(&DtbNode<'a>) -> bool) -> Option<DtbNode<'a>> {
        let mut child_cells = [(2u32, 1u32); MAX_DEPTH + 1];
        let mut names = [""; MAX_DEPTH + 1];
        let mut ancestors = [0; MAX_DEPTH];
        let mut off = self.struct_off;
        let mut depth = 0usize;
        loop {
            match self.token(&mut off).ok()? {
                Token::Begin(full) => {
                    let (name, unit_addr) = full.split_once('@').unwrap_or((full, ""));
                    let (addr_cells, size_cells) = if depth == 0 { (2, 1) } else { child_cells[depth - 1] };
                    let parent = if depth == 0 { "" } else { names[depth - 1] };
                    let node = DtbNode { name, unit_addr, depth, addr_cells, size_cells, parent, view: *self, props_off: off, ancestors };
                    ancestors[depth] = off as u32;
                    child_cells[depth] = (
                        node.prop("#address-cells").and_then(|p| p.as_u32()).unwrap_or(2),
                        node.prop("#size-cells").and_then(|p| p.as_u32()).unwrap_or(1),
                    );
                    names[depth] = name;
                    if visit(&node) {
                        return Some(node);
                    }
                    depth += 1;
                }
                Token::End => depth = depth.checked_sub(1)?,
                Token::Prop(..) => {}
                Token::Finish => return None,
            }
        }
    }

    pub fn find_by_compatible(&self, compat: &str) -> Option<DtbNode<'a>> {
        self.find_node(|n| n.is_compatible(compat))
    }

    /// Resolve an absolute path or a /aliases name, including unit addresses.
    pub fn find_by_path(&self, path: &str) -> Option<DtbNode<'a>> {
        let path = if path.starts_with('/') { path } else { self.top_level("aliases")?.prop(path)?.as_str()? };
        if path == "/" { return self.root(); }
        let parts = path.strip_prefix('/')?.split('/');
        let count = parts.clone().count();
        let mut matched = [false; MAX_DEPTH];
        matched[0] = true;
        self.find_node(|n| {
            if n.depth == 0 || n.depth > count { return false; }
            matched[n.depth] = matched[n.depth - 1] && parts.clone().nth(n.depth - 1)
                .is_some_and(|p| (n.name, n.unit_addr) == p.split_once('@').unwrap_or((p, "")));
            n.depth == count && matched[n.depth]
        })
    }

    /// Every `reg` range of every `device_type = "memory"` node. Returns how many were written.
    pub fn collect_memory_regions(&self, out: &mut [DtbMemRegion]) -> usize {
        let mut count = 0;
        self.find_node(|n| {
            if n.prop("device_type").and_then(|p| p.as_str()) == Some("memory") {
                let mut i = 0;
                while let Some((base, size)) = n.reg(i) {
                    if count < out.len() {
                        out[count] = DtbMemRegion { base, size };
                        count += 1;
                    }
                    i += 1;
                }
            }
            false
        });
        count
    }

    /// The MPIDR (`reg`) of every enabled `device_type = "cpu"` node under `/cpus`.
    pub fn collect_cpu_mpidrs(&self, out: &mut [u64]) -> usize {
        let mut count = 0;
        self.find_node(|n| {
            if n.parent_name() == "cpus" && n.is_enabled() && n.prop("device_type").and_then(|p| p.as_str()) == Some("cpu") {
                let reg = n.prop("reg").and_then(|p| cells(p.value, 0, n.addr_cells));
                if let (Some(mpidr), true) = (reg, count < out.len()) {
                    out[count] = mpidr;
                    count += 1;
                }
            }
            false
        });
        count
    }

    /// The root node.
    pub fn root(&self) -> Option<DtbNode<'a>> {
        self.find_node(|n| n.depth == 0)
    }

    /// The first node at `depth` 1 named `name` (unit address ignored), e.g. `chosen`.
    pub fn top_level(&self, name: &str) -> Option<DtbNode<'a>> {
        self.find_node(|n| n.depth == 1 && n.name == name)
    }

    pub fn find_by_phandle(&self, phandle: u32) -> Option<DtbNode<'a>> {
        self.find_node(|n| n.phandle() == Some(phandle))
    }

    /// Every `reg` range of every `device_type = "memory"` node, in tree order.
    pub fn memory_regions(&self) -> DtbRegionList {
        let mut list = DtbRegionList::default();
        self.find_node(|n| {
            if n.prop("device_type").and_then(|p| p.as_str()) == Some("memory") && n.is_enabled() {
                let mut i = 0;
                while let Some((base, size)) = n.reg(i) {
                    list.push(DtbMemRegion { base, size });
                    i += 1;
                }
            }
            false
        });
        list
    }

    /// The `/memreserve/` block of the header, then every `reg` of the children of
    /// `/reserved-memory` (`ramoops`, a TrustZone `no-map` carve-out, a boot logo, ...). Empty
    /// (zero-size) entries are skipped.
    pub fn reserved_regions(&self) -> DtbRegionList {
        let mut list = DtbRegionList::default();
        if let Some(mut off) = be32(self.bytes, 16).map(|v| v as usize) {
            // Entries of two big-endian u64s up to a (0, 0) terminator, before the structure block.
            while off + 16 <= self.struct_off {
                let (Some(base), Some(size)) = (cells(self.bytes, off, 2), cells(self.bytes, off + 8, 2)) else { break };
                if base == 0 && size == 0 {
                    break;
                }
                list.push(DtbMemRegion { base, size });
                off += 16;
            }
        }
        self.find_node(|n| {
            if n.depth == 2 && n.parent_name() == "reserved-memory" && n.is_enabled() {
                let mut i = 0;
                while let Some((base, size)) = n.reg(i) {
                    list.push(DtbMemRegion { base, size });
                    i += 1;
                }
            }
            false
        });
        list
    }

    /// Memory the kernel may hand out: `memory_regions` minus `reserved_regions` minus `extra`
    /// (the kernel image, the tree itself, an initrd, fixed firmware carve-outs).
    pub fn usable_memory(&self, extra: &[DtbMemRegion]) -> DtbRegionList {
        let mut list = self.memory_regions();
        for cut in self.reserved_regions().as_slice().iter().chain(extra) {
            subtract_range(&mut list, *cut);
        }
        list
    }

    /// The root `compatible` list, most specific board first (`"rigol,dho900", "rockchip,rk3399"`).
    pub fn all_compatibles(&self) -> DtbStrIter<'a> {
        let value = self.root().and_then(|r| r.prop("compatible")).map_or(&[][..], |p| p.value);
        DtbStrIter { rest: value }
    }

    /// The root `compatible` list holds `compat`.
    pub fn machine_is(&self, compat: &str) -> bool {
        self.all_compatibles().any(|c| c == compat)
    }

    /// `/chosen/bootargs`.
    pub fn chosen_bootargs(&self) -> Option<&'a str> {
        self.top_level("chosen")?.prop("bootargs")?.as_str()
    }

    /// `/chosen/stdout-path` up to its `:options`.
    pub fn chosen_stdout_path(&self) -> Option<&'a str> {
        let path = self.top_level("chosen")?.prop("stdout-path")?.as_str()?;
        Some(path.split_once(':').map_or(path, |(p, _)| p))
    }

    /// `/chosen/linux,initrd-start` .. `linux,initrd-end` as (start, end), when both are there
    /// and the range is not empty.
    pub fn chosen_initrd(&self) -> Option<(u64, u64)> {
        let chosen = self.top_level("chosen")?;
        let start = chosen.prop("linux,initrd-start")?.as_u64()?;
        let end = chosen.prop("linux,initrd-end")?.as_u64()?;
        (end > start).then_some((start, end))
    }

    /// `#interrupt-cells` of `node`'s interrupt parent: its own `interrupt-parent`, else the
    /// root's. 3 (the GIC's) when neither names a controller that says.
    pub fn interrupt_cells(&self, node: &DtbNode<'a>) -> u32 {
        let parent = node.prop("interrupt-parent").or_else(|| self.root().and_then(|r| r.prop("interrupt-parent")));
        parent
            .and_then(|p| p.as_u32())
            .and_then(|ph| self.find_by_phandle(ph))
            .and_then(|ic| ic.prop("#interrupt-cells"))
            .and_then(|p| p.as_u32())
            .filter(|&c| (1..=4).contains(&c))
            .unwrap_or(3)
    }

    /// The interrupt specifiers of `node`, decoded with its interrupt parent's cell count.
    pub fn interrupts(&self, node: &DtbNode<'a>) -> DtbIrqIter<'a> {
        node.interrupts_with_cells(self.interrupt_cells(node))
    }

    pub fn find_simple_framebuffer(&self) -> Option<DtbFramebuffer> {
        let node = self.find_node(|n| n.is_compatible("simple-framebuffer") && n.is_enabled())?;
        let (phys_base, reg_size) = node.reg_translated(0)?;
        let width = node.prop("width")?.as_u32()?;
        let height = node.prop("height")?.as_u32()?;
        let stride_bytes = node.prop("stride")?.as_u32()?;
        let (format, bpp) = match node.prop("format")?.as_str()? {
            "a8r8g8b8" | "x8r8g8b8" => (PixelFormat::Bgrx8888, 32),
            "a8b8g8r8" | "x8b8g8r8" => (PixelFormat::Rgbx8888, 32),
            "r5g6b5" => (PixelFormat::Unknown, 16),
            _ => (PixelFormat::Unknown, 0),
        };
        let size = if reg_size != 0 { reg_size } else { u64::from(stride_bytes) * u64::from(height) };
        Some(DtbFramebuffer { phys_base, size, width, height, stride_bytes, format, bpp })
    }
}

#[cfg(any(test, feature = "alloc", feature = "phys-mmio"))]
pub use patch::patch_chosen_bootargs;

#[cfg(any(test, feature = "alloc", feature = "phys-mmio"))]
mod patch {
    // The bare-metal kernel selects phys-mmio and supplies its own global allocator.
    extern crate alloc;
    use super::DtbView;
    use alloc::{string::String, vec::Vec};

    fn overlaps((base, end): (u64, u64), (lo, hi): (u64, u64)) -> bool {
        lo < hi && base < hi && lo < end
    }

    fn word(bytes: &[u8], at: usize) -> Option<usize> {
        Some(u32::from_be_bytes(bytes.get(at..at.checked_add(4)?)?.try_into().ok()?) as usize)
    }

    fn cstr(bytes: &[u8], at: usize) -> Option<&[u8]> {
        let tail = bytes.get(at..)?;
        tail.get(..tail.iter().position(|&b| b == 0)?)
    }

    struct Fdt<'a> {
        bytes: &'a [u8],
        reservations: &'a [u8],
        tree: &'a [u8],
        names: &'a [u8],
    }

    impl<'a> Fdt<'a> {
        fn read(bytes: &'a [u8]) -> Option<Self> {
            let bytes = bytes.get(..word(bytes, 4)?)?;
            let st = word(bytes, 8)?;
            let names = word(bytes, 12)?;
            let reserve = word(bytes, 16)?;
            let version = word(bytes, 20)?;
            let (header_len, tree_len) = match version {
                16 => (36, names.checked_sub(st)?),
                17 => (40, word(bytes, 36)?),
                _ => return None,
            };
            if word(bytes, 0)? != 0xd00dfeed
                || word(bytes, 24)? > version
                || st.min(names).min(reserve) < header_len
                || st % 4 != 0
                || reserve % 8 != 0
            {
                return None;
            }
            let st_end = st.checked_add(tree_len)?;
            let names_end = names.checked_add(word(bytes, 32)?)?;
            let mut r_end = reserve;
            loop {
                let pair = bytes.get(r_end..r_end.checked_add(16)?)?;
                r_end += 16;
                if pair == [0; 16] {
                    break;
                }
            }
            let r = (reserve as u64, r_end as u64);
            let t = (st as u64, st_end as u64);
            let n = (names as u64, names_end as u64);
            if overlaps(r, t) || overlaps(r, n) || overlaps(t, n) {
                return None;
            }
            Some(Self {
                bytes,
                reservations: &bytes[reserve..r_end],
                tree: bytes.get(st..st_end)?,
                names: bytes.get(names..names_end)?,
            })
        }

        fn output(&self, extra: usize) -> Option<Vec<u8>> {
            let mut out = Vec::new();
            let size = 40usize
                .checked_add(self.reservations.len())?
                .checked_add(self.tree.len())?
                .checked_add(self.names.len())?
                .checked_add(extra)?;
            out.try_reserve_exact(size).ok()?;
            out.extend_from_slice(&self.bytes[..36]);
            out.resize(40, 0);
            out.extend_from_slice(self.reservations);
            Some(out)
        }

        fn finish(&self, mut out: Vec<u8>, add_name: bool) -> Option<Vec<u8>> {
            let st = 40 + self.reservations.len();
            let names = out.len();
            out.extend_from_slice(self.names);
            if add_name {
                out.extend_from_slice(b"bootargs\0");
            }
            for (off, value) in [
                (4, out.len()),
                (8, st),
                (12, names),
                (16, 40),
                (20, 17),
                (24, 16),
                (32, out.len() - names),
                (36, names - st),
            ] {
                out[off..off + 4].copy_from_slice(&u32::try_from(value).ok()?.to_be_bytes());
            }
            Some(out)
        }
    }

    fn emit_word(out: &mut Vec<u8>, n: usize) -> Option<()> {
        out.extend_from_slice(&u32::try_from(n).ok()?.to_be_bytes());
        Some(())
    }

    fn emit_prop(out: &mut Vec<u8>, name: usize, data: &[u8]) -> Option<()> {
        emit_word(out, 3)?;
        emit_word(out, data.len() + 1)?;
        emit_word(out, name)?;
        out.extend_from_slice(data);
        out.push(0);
        out.resize(out.len().next_multiple_of(4), 0);
        Some(())
    }

    /// Rewrite the direct /chosen/bootargs property and optionally remove its initrd addresses.
    pub fn patch_chosen_bootargs(input: &[u8], strip_initrd: bool, rewrite: impl FnOnce(&str) -> Option<String>) -> Option<Vec<u8>> {
        let f = Fdt::read(input)?;
        // DtbView consumes a v17 header with the reservation map before the tree.
        let normalized;
        let bytes = if word(f.bytes, 20)? == 17 && word(f.bytes, 16)? < word(f.bytes, 8)? && word(f.bytes, 24)? >= 16 {
            f.bytes
        } else {
            let mut out = f.output(0)?;
            out.extend_from_slice(f.tree);
            normalized = f.finish(out, false)?;
            &normalized
        };
        let view = DtbView::parse(bytes).ok()?;
        let old = match view.top_level("chosen").and_then(|n| n.prop("bootargs")) {
            Some(p) => {
                let s = p.value.strip_suffix(&[0])?;
                if s.contains(&0) {
                    return None;
                }
                core::str::from_utf8(s).ok()?
            }
            None => "",
        };
        let args = rewrite(old)?;
        if args.as_bytes().contains(&0) { return None; }
        let name = f.names.windows(9).position(|w| w == b"bootargs\0");
        let off = name.unwrap_or(f.names.len());
        let mut out = f.output(args.len().checked_add(48)?)?;
        let (mut at, mut depth) = (0, 0usize);
        let (mut chosen, mut seen_chosen, mut closed_root) = (false, false, false);
        loop {
            let start = at;
            let tag = word(f.tree, at)?;
            at += 4;
            match tag {
                1 => {
                    let node = cstr(f.tree, at)?;
                    if depth == 0 && (closed_root || !node.is_empty()) {
                        return None;
                    }
                    at = (at + node.len() + 1).next_multiple_of(4);
                    out.extend_from_slice(f.tree.get(start..at)?);
                    if depth == 1 && node == b"chosen" {
                        if seen_chosen {
                            return None;
                        }
                        chosen = true;
                        seen_chosen = true;
                        emit_prop(&mut out, off, args.as_bytes())?;
                    }
                    depth += 1;
                }
                2 => {
                    depth = depth.checked_sub(1)?;
                    if depth == 1 {
                        chosen = false;
                    }
                    if depth == 0 {
                        if !seen_chosen {
                            emit_word(&mut out, 1)?;
                            out.extend_from_slice(b"chosen\0\0");
                            emit_prop(&mut out, off, args.as_bytes())?;
                            emit_word(&mut out, 2)?;
                        }
                        closed_root = true;
                    }
                    emit_word(&mut out, 2)?;
                }
                3 if depth > 0 => {
                    let len = word(f.tree, at)?;
                    let prop = cstr(f.names, word(f.tree, at + 4)?)?;
                    at = at.checked_add(8)?.checked_add(len)?.checked_next_multiple_of(4)?;
                    let raw = f.tree.get(start..at)?;
                    if !(chosen && depth == 2 && (prop == b"bootargs" || strip_initrd && matches!(prop, b"linux,initrd-start" | b"linux,initrd-end")))
                    {
                        out.extend_from_slice(raw);
                    }
                }
                4 => emit_word(&mut out, 4)?,
                9 if depth == 0 && closed_root => {
                    emit_word(&mut out, 9)?;
                    break;
                }
                _ => return None,
            }
        }
        let out = f.finish(out, name.is_none())?;
        let check = DtbView::parse(&out).ok()?;
        (check.chosen_bootargs() == Some(args.as_str()) && (!strip_initrd || check.chosen_initrd().is_none())).then_some(out)
    }

}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    #[derive(Default)]
    struct FdtBuilder {
        structs: Vec<u8>,
        strings: Vec<u8>,
        /// `/memreserve/` entries.
        rsv: Vec<(u64, u64)>,
    }

    impl FdtBuilder {
        fn pad(&mut self) {
            while self.structs.len() % 4 != 0 {
                self.structs.push(0);
            }
        }
        fn begin(&mut self, name: &str) -> &mut Self {
            self.structs.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
            self.structs.extend_from_slice(name.as_bytes());
            self.structs.push(0);
            self.pad();
            self
        }
        fn end(&mut self) -> &mut Self {
            self.structs.extend_from_slice(&FDT_END_NODE.to_be_bytes());
            self
        }
        fn prop(&mut self, name: &str, value: &[u8]) -> &mut Self {
            let name_off = self.strings.len() as u32;
            self.strings.extend_from_slice(name.as_bytes());
            self.strings.push(0);
            self.structs.extend_from_slice(&FDT_PROP.to_be_bytes());
            self.structs.extend_from_slice(&(value.len() as u32).to_be_bytes());
            self.structs.extend_from_slice(&name_off.to_be_bytes());
            self.structs.extend_from_slice(value);
            self.pad();
            self
        }
        fn cells(&mut self, name: &str, values: &[u32]) -> &mut Self {
            let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_be_bytes()).collect();
            self.prop(name, &bytes)
        }
        fn text(&mut self, name: &str, value: &str) -> &mut Self {
            let mut bytes = value.as_bytes().to_vec();
            bytes.push(0);
            self.prop(name, &bytes)
        }
        fn nop(&mut self) -> &mut Self {
            self.structs.extend_from_slice(&FDT_NOP.to_be_bytes());
            self
        }
        fn finish(&mut self) -> Vec<u8> {
            self.structs.extend_from_slice(&FDT_END.to_be_bytes());
            let rsv_len = (self.rsv.len() + 1) * 16;
            let struct_off = 40 + rsv_len; // header + the memory reservation block and its terminator
            let strings_off = struct_off + self.structs.len();
            let total = strings_off + self.strings.len();
            let header = [
                FDT_MAGIC,
                total as u32,
                struct_off as u32,
                strings_off as u32,
                40,
                17,
                16,
                0,
                self.strings.len() as u32,
                self.structs.len() as u32,
            ];
            let mut out: Vec<u8> = header.iter().flat_map(|v| v.to_be_bytes()).collect();
            for &(base, size) in &self.rsv {
                out.extend_from_slice(&base.to_be_bytes());
                out.extend_from_slice(&size.to_be_bytes());
            }
            out.extend_from_slice(&[0; 16]);
            out.extend_from_slice(&self.structs);
            out.extend_from_slice(&self.strings);
            out
        }
    }

    #[test]
    fn patch_chosen_preserves_reservations_and_rewrites_bootargs() {
        for version in [16u32, 17] {
            for (chosen, bootargs) in [(false, false), (true, false), (true, true)] {
                let mut b = FdtBuilder::default();
                b.rsv.push((0x2000, 0x3000));
                b.begin("");
                if chosen {
                    b.begin("chosen").cells("linux,initrd-start", &[0x4000]).cells("linux,initrd-end", &[0x5000]);
                    if bootargs { b.text("bootargs", "quiet"); }
                    b.end();
                }
                let mut blob = b.end().finish();
                blob[20..24].copy_from_slice(&version.to_be_bytes());
                for strip in [true, false] {
                    let out = patch_chosen_bootargs(&blob, strip, |old| {
                        assert_eq!(old, if bootargs { "quiet" } else { "" });
                        Some("mkp_chained=1".into())
                    }).unwrap();
                    let view = DtbView::parse(&out).unwrap();
                    assert_eq!(view.chosen_bootargs(), Some("mkp_chained=1"));
                    assert_eq!(view.chosen_initrd(), (chosen && !strip).then_some((0x4000, 0x5000)));
                    assert_eq!(&out[40..72], &blob[40..72], "reservation map");
                }
            }
        }
    }

    fn cpus(b: &mut FdtBuilder, addr_cells: u32, mpidrs: &[u64]) {
        b.begin("cpus").cells("#address-cells", &[addr_cells]).cells("#size-cells", &[0]);
        for &m in mpidrs {
            b.begin(&std::format!("cpu@{m:x}")).text("device_type", "cpu");
            if addr_cells == 2 {
                b.cells("reg", &[(m >> 32) as u32, m as u32]);
            } else {
                b.cells("reg", &[m as u32]);
            }
            b.end();
        }
        b.end();
    }

    fn qemu_virt() -> Vec<u8> {
        let mut b = FdtBuilder::default();
        b.begin("").cells("#address-cells", &[2]).cells("#size-cells", &[2]).text("compatible", "linux,dummy-virt");
        b.begin("memory@40000000").text("device_type", "memory").cells("reg", &[0, 0x4000_0000, 0, 0x2000_0000]).end();
        cpus(&mut b, 1, &[0, 1]);
        b.begin("intc@8000000").prop("compatible", b"arm,gic-v3\0").cells("reg", &[0, 0x0800_0000, 0, 0x1_0000]).end();
        b.end();
        b.finish()
    }

    fn pi5() -> Vec<u8> {
        let mut b = FdtBuilder::default();
        b.begin("").cells("#address-cells", &[2]).cells("#size-cells", &[1]).prop("compatible", b"raspberrypi,5-model-b\0brcm,bcm2712\0");
        b.begin("memory@0").text("device_type", "memory").cells("reg", &[0, 0, 0x3FC0_0000, 0, 0x4000_0000, 0xC000_0000]).end();
        cpus(&mut b, 1, &[0x000, 0x100, 0x200, 0x300]);
        b.begin("soc").cells("#address-cells", &[2]).cells("#size-cells", &[2]);
        b.nop();
        b.begin("interrupt-controller@107fff9000")
            .prop("compatible", b"arm,gic-400\0")
            .cells("reg", &[0x10, 0x7FFF_9000, 0, 0x1000, 0x10, 0x7FFF_A000, 0, 0x2000])
            .end();
        b.end();
        b.begin("chosen").cells("#address-cells", &[2]).cells("#size-cells", &[1]);
        b.begin("framebuffer@3e000000")
            .text("compatible", "simple-framebuffer")
            .cells("reg", &[0, 0x3E00_0000, 0x007E_9000])
            .cells("width", &[1920])
            .cells("height", &[1080])
            .cells("stride", &[7680])
            .text("format", "a8r8g8b8")
            .end();
        b.end();
        b.end();
        b.finish()
    }

    fn apple() -> Vec<u8> {
        let mut b = FdtBuilder::default();
        b.begin("").cells("#address-cells", &[2]).cells("#size-cells", &[2]).prop("compatible", b"apple,j413\0apple,t8112\0apple,arm-platform\0");
        b.begin("memory@800000000").text("device_type", "memory").cells("reg", &[8, 0, 2, 0]).end();
        cpus(&mut b, 2, &[0x0, 0x1, 0x10100, 0x10101]);
        b.begin("soc").cells("#address-cells", &[2]).cells("#size-cells", &[2]);
        b.begin("interrupt-controller@23b0c0000").prop("compatible", b"apple,t8112-aic\0apple,aic2\0").cells("reg", &[2, 0x3B0C_0000, 0, 0x8000]).end();
        b.end();
        b.end();
        b.finish()
    }

    #[test]
    fn hierarchical_ranges_and_high_memory() {
        let mut b = FdtBuilder::default();
        b.begin("").cells("#address-cells", &[2]).cells("#size-cells", &[2]);
        b.begin("memory@0").text("device_type", "memory").cells("reg", &[0, 0, 1, 0, 1, 0, 3, 0]).end();
        b.begin("aliases").text("serial10", "/axi/soc/serial@7d001000").end();
        b.begin("axi").cells("#address-cells", &[2]).cells("#size-cells", &[2])
            .cells("ranges", &[0, 0, 0x10, 0, 1, 0, 1, 0, 0x1f, 0, 0, 0x400000]);
        b.begin("rp1@100000000").cells("reg", &[1, 0, 0, 0x400000]).end();
        b.begin("mmc@fff000").cells("reg", &[0, 0xfff000, 0, 0x260]).end();
        b.begin("gpu@2000000").cells("reg", &[0, 0x2000000, 0, 0x4000]).end();
        b.begin("soc").cells("#address-cells", &[1]).cells("#size-cells", &[1])
            .cells("ranges", &[0x7d00_0000, 0, 0x7d00_0000, 0x2000]);
        b.begin("serial@7d001000").cells("reg", &[0x7d00_1000, 0x1000, 0x7d00_1fff, 2, 0x7d00_2000, 1]).end();
        b.end().end();
        b.begin("other").begin("serial@8").end().end();
        let blob = b.end().finish();
        let tree = DtbView::parse(&blob).unwrap();
        assert_eq!(tree.memory_regions().total_bytes(), 16 << 30);
        assert_eq!(tree.usable_memory(&[DtbMemRegion { base: 1 << 32, size: 4096 }]).as_slice()[1].base, (1 << 32) + 4096);
        let uart = tree.find_by_path("serial10").unwrap();
        assert_eq!(uart.reg(0), Some((0x7d00_1000, 4096)));
        assert_eq!(uart.reg_translated(0), Some((0x10_7d00_1000, 4096)));
        assert_eq!(uart.reg_translated(1), None);
        assert_eq!(uart.reg_translated(2), None);
        assert!(tree.find_by_path("/axi/serial@8").is_none());
        for (path, pa) in [("/axi/mmc@fff000", 0x10_00ff_f000), ("/axi/gpu@2000000", 0x10_0200_0000),
            ("/axi/rp1@100000000", 0x1f_0000_0000)] {
            assert_eq!(tree.find_by_path(path).unwrap().reg_translated(0).unwrap().0, pa);
        }
    }

    #[test]
    fn disabled_bus_and_cpu_are_not_probed() {
        let blob = FdtBuilder::default().begin("")
            .begin("soc").text("status", "disabled")
            .begin("serial").text("status", "okay").end().end()
            .begin("cpus").cells("#address-cells", &[1]).cells("#size-cells", &[0])
            .begin("cpu@100").text("device_type", "cpu").cells("reg", &[0x100]).text("status", "disabled").end()
            .begin("cpu@200").text("device_type", "cpu").cells("reg", &[0x200]).end()
            .end().end().finish();
        let tree = DtbView::parse(&blob).unwrap();
        assert!(!tree.find_by_path("/soc/serial").unwrap().is_enabled());
        let mut ids = [0; 4];
        assert_eq!(tree.collect_cpu_mpidrs(&mut ids), 1);
        assert_eq!(ids[0], 0x200);
    }

    #[test]
    fn range_identity_malformed_and_overflow() {
        for (ranges, expected) in [
            (&[][..], Some((0x100, 8))),
            (&[0, 1, 2][..], None),
            (&[0, u32::MAX, 0xffff_feff, 0x200][..], None),
            (&[0, 0, 0, 0x100][..], None),
        ] {
            let blob = FdtBuilder::default().begin("").begin("bus")
                .cells("#address-cells", &[1]).cells("ranges", ranges)
                .begin("dev").cells("reg", &[0x100, 8]).end().end().end().finish();
            let dev = DtbView::parse(&blob).unwrap().find_by_path("/bus/dev").unwrap();
            assert_eq!(dev.reg_translated(0), expected);
            assert_eq!(dev.reg(usize::MAX), None);
        }
    }

    #[test]
    fn firmware_framebuffer_depth_and_byte_order() {
        for (name, format, bpp) in [
            ("r5g6b5", PixelFormat::Unknown, 16), ("unsupported", PixelFormat::Unknown, 0),
            ("a8r8g8b8", PixelFormat::Bgrx8888, 32), ("x8r8g8b8", PixelFormat::Bgrx8888, 32),
            ("a8b8g8r8", PixelFormat::Rgbx8888, 32), ("x8b8g8r8", PixelFormat::Rgbx8888, 32),
        ] {
            let blob = FdtBuilder::default().begin("").begin("chosen")
                .begin("off").text("compatible", "simple-framebuffer").text("status", "disabled").end()
                .begin("framebuffer").text("compatible", "simple-framebuffer").text("format", name)
                .cells("reg", &[0, 0x3000_0000, 0]).cells("width", &[8]).cells("height", &[16])
                .cells("stride", &[32]).end().end().end().finish();
            let fb = DtbView::parse(&blob).unwrap().find_simple_framebuffer().unwrap();
            assert_eq!((fb.format, fb.bpp, fb.size), (format, bpp, 512));
        }
    }

    #[test]
    fn dtb_parses_qemu_virt_pi5_gic400_and_apple_aic() {
        // QEMU virt: one memory range, two CPUs, GICv3.
        let blob = qemu_virt();
        let dtb = DtbView::parse(&blob).ok().expect("qemu virt blob parses");
        assert_eq!(dtb.total_size(), blob.len());
        let mut mem = [DtbMemRegion::default(); 4];
        assert_eq!(dtb.collect_memory_regions(&mut mem), 1);
        assert_eq!(mem[0], DtbMemRegion { base: 0x4000_0000, size: 0x2000_0000 });
        let mut mpidrs = [0u64; 8];
        assert_eq!(dtb.collect_cpu_mpidrs(&mut mpidrs), 2);
        assert_eq!(&mpidrs[..2], &[0, 1]);
        let gic = dtb.find_by_compatible("arm,gic-v3").expect("GICv3 node");
        assert_eq!((gic.name, gic.unit_addr), ("intc", "8000000"));
        assert_eq!(gic.reg(0), Some((0x0800_0000, 0x1_0000)));
        assert!(dtb.find_by_compatible("arm,gic-400").is_none());
        assert!(dtb.find_simple_framebuffer().is_none());

        // Raspberry Pi 5: two memory ranges (2+1 cells), four A76 MPIDRs, GIC-400 below /soc
        // (2+2 cells there), simple-framebuffer below /chosen.
        let blob = pi5();
        let dtb = DtbView::parse(&blob).ok().expect("pi 5 blob parses");
        assert_eq!(dtb.collect_memory_regions(&mut mem), 2);
        assert_eq!(mem[0], DtbMemRegion { base: 0, size: 0x3FC0_0000 });
        assert_eq!(mem[1], DtbMemRegion { base: 0x4000_0000, size: 0xC000_0000 });
        assert_eq!(dtb.collect_cpu_mpidrs(&mut mpidrs), 4);
        assert_eq!(&mpidrs[..4], &[0x000, 0x100, 0x200, 0x300]);
        let gic = dtb.find_by_compatible("arm,gic-400").expect("GIC-400 node");
        assert_eq!(gic.parent_name(), "soc");
        assert_eq!(gic.reg(0), Some((0x10_7FFF_9000, 0x1000)), "distributor");
        assert_eq!(gic.reg(1), Some((0x10_7FFF_A000, 0x2000)), "CPU interface");
        assert_eq!(gic.reg(2), None);
        assert!(dtb.find_by_compatible("brcm,bcm2712").is_some(), "a later entry of a compatible list matches");
        assert_eq!(
            dtb.find_simple_framebuffer(),
            Some(DtbFramebuffer { phys_base: 0x3E00_0000, size: 0x007E_9000, width: 1920, height: 1080, stride_bytes: 7680, format: PixelFormat::Bgrx8888, bpp: 32 })
        );

        // Apple Silicon (m1n1): memory above 32 GiB, two-cell MPIDRs with cluster bits, AIC2.
        let blob = apple();
        let dtb = DtbView::parse(&blob).ok().expect("apple blob parses");
        assert_eq!(dtb.collect_memory_regions(&mut mem), 1);
        assert_eq!(mem[0], DtbMemRegion { base: 0x8_0000_0000, size: 0x2_0000_0000 });
        assert_eq!(dtb.collect_cpu_mpidrs(&mut mpidrs), 4);
        assert_eq!(&mpidrs[..4], &[0x0, 0x1, 0x10100, 0x10101]);
        let aic = dtb.find_by_compatible("apple,aic2").expect("AIC2 node");
        assert_eq!(aic.reg(0), Some((0x2_3B0C_0000, 0x8000)));
        assert!(dtb.find_by_compatible("apple,aic").is_none(), "compatible strings match whole, not by prefix");
        let mut two = [0u64; 2];
        assert_eq!(dtb.collect_cpu_mpidrs(&mut two), 2, "a short output slice is filled, not overrun");

        // Malformed blobs are refused: bad magic, every truncation, a block that never ends.
        let mut bad = blob.clone();
        bad[0] ^= 0xFF;
        assert!(DtbView::parse(&bad).is_err(), "bad magic");
        for cut in [0, 3, 39, 60, blob.len() / 2, blob.len() - 1] {
            assert!(DtbView::parse(&blob[..cut]).is_err(), "truncated to {cut} bytes");
        }
        let mut bad = blob.clone();
        let struct_size = u32::from_be_bytes([blob[36], blob[37], blob[38], blob[39]]);
        bad[36..40].copy_from_slice(&(struct_size - 8).to_be_bytes());
        assert!(DtbView::parse(&bad).is_err(), "a structure block cut before FDT_END");
    }

    /// The Rigol DHO900 (RK3399) as its loader hands it over: two banks around the TrustZone
    /// carve-out, `ramoops`, a zero-size boot-logo node, a `/memreserve/` entry, six CPUs in two
    /// clusters, GICv3 with phandle-resolved `#interrupt-cells`, `/chosen` with bootargs and an
    /// initrd, and `reg-names`.
    fn rk3399_dho900() -> Vec<u8> {
        let mut b = FdtBuilder { rsv: std::vec![(0x0400_0000, 0x1000)], ..FdtBuilder::default() };
        b.begin("")
            .cells("#address-cells", &[2])
            .cells("#size-cells", &[2])
            .prop("compatible", b"rigol,dho900\0rockchip,rk3399\0")
            .cells("interrupt-parent", &[1]);
        b.begin("chosen")
            .text("bootargs", "earlycon=uart8250,mmio32,0xff1a0000 console=ttyS2,115200n8")
            .text("stdout-path", "serial2:115200n8")
            .cells("linux,initrd-start", &[0x04BF_0000])
            .cells("linux,initrd-end", &[0, 0x04CF_0000])
            .end();
        b.begin("memory").text("device_type", "memory").cells("reg", &[0, 0x0020_0000, 0, 0x0820_0000, 0, 0x0A20_0000, 0, 0xEDE0_0000]).end();
        b.begin("reserved-memory").cells("#address-cells", &[2]).cells("#size-cells", &[2]).prop("ranges", &[]);
        b.begin("drm-logo@0").text("compatible", "rockchip,drm-logo").cells("reg", &[0, 0, 0, 0]).end();
        b.begin("ramoops@110000").text("compatible", "ramoops").cells("reg", &[0, 0x0011_0000, 0, 0x000E_0000]).end();
        b.begin("trust-os@8400000").cells("reg", &[0, 0x0840_0000, 0, 0x01E0_0000]).prop("no-map", &[]).end();
        b.end();
        cpus(&mut b, 2, &[0x000, 0x001, 0x002, 0x003, 0x100, 0x101]);
        b.begin("timer").text("compatible", "arm,armv8-timer").cells("interrupts", &[1, 13, 8, 0, 1, 14, 8, 0, 1, 11, 8, 0, 1, 10, 8, 0]).end();
        b.begin("pcie@f8000000")
            .text("compatible", "rockchip,rk3399-pcie")
            .cells("reg", &[0, 0xF800_0000, 0, 0x0200_0000, 0, 0xFD00_0000, 0, 0x0100_0000])
            .prop("reg-names", b"axi-base\0apb-base\0")
            .cells("interrupts", &[0, 49, 4, 0, 0, 50, 4, 0, 0, 51, 4, 0])
            .text("status", "okay")
            .end();
        b.begin("serial@ff1a0000")
            .prop("compatible", b"rockchip,rk3399-uart\0snps,dw-apb-uart\0")
            .cells("reg", &[0, 0xFF1A_0000, 0, 0x100])
            .cells("interrupts", &[0, 100, 4, 0])
            .cells("reg-shift", &[2])
            .end();
        b.begin("serial@ff190000").prop("compatible", b"rockchip,rk3399-uart\0snps,dw-apb-uart\0").cells("reg", &[0, 0xFF19_0000, 0, 0x100]).text("status", "disabled").end();
        b.begin("interrupt-controller@fee00000")
            .text("compatible", "arm,gic-v3")
            .cells("#interrupt-cells", &[4])
            .prop("interrupt-controller", &[])
            .cells("reg", &[0, 0xFEE0_0000, 0, 0x1_0000, 0, 0xFEF0_0000, 0, 0xC_0000, 0, 0xFFF0_0000, 0, 0x1_0000])
            .cells("interrupts", &[1, 9, 4, 0])
            .cells("phandle", &[1])
            .end();
        b.end();
        b.finish()
    }

    #[test]
    fn dtb_rk3399_dho900_memory_map_reserved_compatibles_chosen_and_interrupts() {
        let blob = rk3399_dho900();
        let dtb = DtbView::parse(&blob).ok().expect("DHO900 blob parses");

        // Two banks: the TrustZone hole 0x0840_0000..0x0a20_0000 sits between them.
        let mem = dtb.memory_regions();
        assert_eq!(mem.as_slice(), &[DtbMemRegion { base: 0x0020_0000, size: 0x0820_0000 }, DtbMemRegion { base: 0x0A20_0000, size: 0xEDE0_0000 }], "memory banks");
        assert_eq!(mem.as_slice()[0].base + mem.as_slice()[0].size, 0x0840_0000, "bank 0 ends where TrustZone starts");
        assert_eq!(mem.total_bytes(), 0x0820_0000 + 0xEDE0_0000, "memory total");

        // /memreserve/ first, then /reserved-memory in tree order; the zero-size logo is skipped.
        let rsv = dtb.reserved_regions();
        assert_eq!(
            rsv.as_slice(),
            &[
                DtbMemRegion { base: 0x0400_0000, size: 0x1000 },
                DtbMemRegion { base: 0x0011_0000, size: 0x000E_0000 },
                DtbMemRegion { base: 0x0840_0000, size: 0x01E0_0000 },
            ],
            "reserved regions"
        );

        // Usable: the banks minus the /memreserve/ page minus a kernel image at 0x0028_0000.
        let kernel = DtbMemRegion { base: 0x0028_0000, size: 0x0010_0000 };
        let usable = dtb.usable_memory(&[kernel]);
        assert_eq!(
            usable.as_slice(),
            &[
                DtbMemRegion { base: 0x0020_0000, size: 0x0008_0000 },
                DtbMemRegion { base: 0x0038_0000, size: 0x0400_0000 - 0x0038_0000 },
                DtbMemRegion { base: 0x0400_1000, size: 0x0840_0000 - 0x0400_1000 },
                DtbMemRegion { base: 0x0A20_0000, size: 0xEDE0_0000 },
            ],
            "usable memory splits around the kernel and the reserved page"
        );
        for r in usable.as_slice() {
            let end = r.base + r.size;
            assert!(end <= 0x0840_0000 || r.base >= 0x0A20_0000, "no usable range overlaps TrustZone: {r:?}");
            assert!(r.base >= 0x001F_0000, "no usable range overlaps ramoops: {r:?}");
        }

        // Root compatibles, most specific first.
        let compats: Vec<&str> = dtb.all_compatibles().collect();
        assert_eq!(compats, ["rigol,dho900", "rockchip,rk3399"], "root compatibles");
        assert!(dtb.machine_is("rockchip,rk3399") && !dtb.machine_is("rockchip,rk3588"), "machine_is matches whole strings");

        // /chosen.
        assert_eq!(dtb.chosen_bootargs(), Some("earlycon=uart8250,mmio32,0xff1a0000 console=ttyS2,115200n8"), "bootargs");
        assert_eq!(dtb.chosen_stdout_path(), Some("serial2"), "stdout-path without options");
        assert_eq!(dtb.chosen_initrd(), Some((0x04BF_0000, 0x04CF_0000)), "initrd from a 1-cell start and a 2-cell end");

        // CPUs: two clusters, the A72s at Aff1 = 1.
        let mut mpidrs = [0u64; 8];
        assert_eq!(dtb.collect_cpu_mpidrs(&mut mpidrs), 6, "six cores");
        assert_eq!(&mpidrs[..6], &[0x000, 0x001, 0x002, 0x003, 0x100, 0x101], "MPIDRs");

        // GICv3, and interrupts decoded with the 4 cells the GIC node declares.
        let gic = dtb.find_by_compatible("arm,gic-v3").expect("GICv3");
        assert_eq!(gic.reg(0), Some((0xFEE0_0000, 0x1_0000)), "GICD");
        assert_eq!(gic.reg(1), Some((0xFEF0_0000, 0xC_0000)), "GICR: six 128 KiB frames");
        assert_eq!(gic.phandle(), Some(1), "phandle");
        let uart = dtb.find_node(|n| n.name == "serial" && n.unit_addr == "ff1a0000").expect("uart2");
        assert_eq!(dtb.interrupt_cells(&uart), 4, "cells from the root's interrupt-parent");
        let irqs: Vec<DtbIrqSpec> = dtb.interrupts(&uart).collect();
        assert_eq!(irqs.len(), 1, "one uart interrupt");
        assert_eq!(irqs[0].gic_intid(), Some(132), "SPI 100 is GIC id 132");
        assert_eq!(irqs[0].gic_flags(), Some(4), "level high");
        let timer = dtb.find_by_compatible("arm,armv8-timer").expect("timer");
        let ids: Vec<u32> = dtb.interrupts(&timer).filter_map(|s| s.gic_intid()).collect();
        assert_eq!(ids, [29, 30, 27, 26], "secure, non-secure physical (30), virtual and hypervisor PPIs");
        assert_eq!(timer.interrupts_with_cells(3).count(), 5, "a wrong cell count gives different specifiers");
        assert!(uart.is_enabled(), "no status means enabled");
        let uart1 = dtb.find_node(|n| n.name == "serial" && n.unit_addr == "ff190000").expect("uart1");
        assert!(!uart1.is_enabled(), "status = disabled");
        assert_eq!(dtb.interrupts(&uart1).count(), 0, "no interrupts property: no specifiers");

        // reg-names.
        let pcie = dtb.find_by_compatible("rockchip,rk3399-pcie").expect("pcie");
        assert_eq!(pcie.reg_by_name("apb-base"), Some((0xFD00_0000, 0x0100_0000)), "apb-base");
        assert_eq!(pcie.reg_by_name("axi-base"), Some((0xF800_0000, 0x0200_0000)), "axi-base");
        assert_eq!(pcie.reg_by_name("missing"), None, "unknown reg name");
        let ids: Vec<u32> = dtb.interrupts(&pcie).filter_map(|s| s.gic_intid()).collect();
        assert_eq!(ids, [81, 82, 83], "pcie SPIs");

        // A region list that overflows says so.
        let mut list = DtbRegionList::default();
        for i in 0..DTB_MAX_REGIONS as u64 + 3 {
            list.push(DtbMemRegion { base: i << 20, size: 1 << 20 });
        }
        assert_eq!((list.len(), list.dropped), (DTB_MAX_REGIONS, 3), "overflow is counted");
    }
}
