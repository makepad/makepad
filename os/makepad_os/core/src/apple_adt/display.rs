//! Firmware-owned display pipes and the HDMI hot-plug input.
#![forbid(unsafe_code)]

use super::*;
use hw::PMGR_CHAIN_DEPTH;

pub const MAX_DISPLAY_PIPES: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdtDartPt {
    pub sid: u8,
    pub region: Region,
    pub l2_tt: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdtDisplayDart {
    pub regs: Region,
    pub regs_blk: Option<Region>,
    pub sid: u8,
    pub sid_mask: u32,
    pub vm_base: u64,
    pub vm_size: u64,
    pub pt: Option<AdtDartPt>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayPipeId {
    Dcp,
    Ext(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdtDisplayPipe {
    pub id: DisplayPipeId,
    pub asc: Region,
    pub asc_v6: bool,
    pub ufp: Option<u8>,
    pub fw_dart: AdtDisplayDart,
    pub scan_dart: AdtDisplayDart,
    pub domains: [u64; PMGR_CHAIN_DEPTH],
    pub domains_len: u8,
    pub domains_complete: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdtDptxPhy {
    pub regs: [Region; 2],
    pub dfp: Option<u8>,
    pub domains: [u64; PMGR_CHAIN_DEPTH],
    pub domains_len: u8,
    pub domains_complete: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdtHdmiHpd {
    pub pin_reg: Region,
    pub pin: u16,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AdtDisplayGraph {
    pub pipes: [Option<AdtDisplayPipe>; MAX_DISPLAY_PIPES],
    pub dptx: Option<AdtDptxPhy>,
    pub hpd: Option<AdtHdmiHpd>,
}

const PAIRS: [(&str, &str, DisplayPipeId); MAX_DISPLAY_PIPES] = [
    ("dcp", "disp0", DisplayPipeId::Dcp),
    ("dcpext0", "dispext0", DisplayPipeId::Ext(0)),
    ("dcpext1", "dispext1", DisplayPipeId::Ext(1)),
];

fn handle(n: &AdtNode) -> Option<u32> { n.u32("AAPL,phandle").or_else(|| n.u32("phandle")) }

fn first_cell(bytes: &[u8]) -> Option<u32> {
    (bytes.len() % 4 == 0).then_some(())?;
    word(bytes.get(..4)?)
}

fn sid_prop<'a>(n: &AdtNode<'a>, prefix: &str, sid: u8) -> Option<&'a [u8]> {
    let mut key = [0; 24];
    let mut end = prefix.len();
    key[..end].copy_from_slice(prefix.as_bytes());
    for place in [100, 10, 1] {
        if sid >= place || place == 1 {
            key[end] = b'0' + sid / place % 10;
            end += 1;
        }
    }
    n.prop(core::str::from_utf8(&key[..end]).ok()?)
}

fn page_tables(dart: &AdtNode, sid: u8, os: Option<Region>) -> Option<AdtDartPt> {
    let pair = sid_prop(dart, "pt-region-", sid).filter(|v| v.len() == 16)?;
    let base = number(&pair[..8])?;
    let end = number(&pair[8..])?;
    let l2_tt = number(sid_prop(dart, "l2-tt-", sid)?.get(..8)?)?;
    let size = end.checked_sub(base)?;
    if (base | end | l2_tt) & 0x3fff != 0 || size > 1 << 20 || !(base..end).contains(&l2_tt)
        || os.is_some_and(|r| base < r.base + r.size && r.base < end)
    {
        return None;
    }
    Some(AdtDartPt { sid, region: Region { base, size }, l2_tt })
}

#[derive(Clone, Copy, Default)]
struct Side<'a> {
    master: Option<AdtNode<'a>>,
    dart: Option<AdtNode<'a>>,
    mapper: Option<AdtNode<'a>>,
}

impl Side<'_> {
    fn bind(&self, path: &Path, os: Option<Region>) -> Option<AdtDisplayDart> {
        let dart = self.dart?;
        let sid = match self.mapper {
            Some(m) => m.u32("reg")?,
            None if self.master?.prop("iommu-parent").is_none() => first_cell(dart.prop("sid")?)?,
            None => return None,
        };
        let sid = u8::try_from(sid).ok()?;
        let vm = |prefix, generic| sid_prop(&dart, prefix, sid).or_else(|| dart.prop(generic)).and_then(number).unwrap_or(0);
        // Apple ADT `instance` lists one 16-byte descriptor per `reg` entry whose first four bytes
        // are a LE tag: `b"TRAD"` (`DART`/`DARTASC`/`DARTLLT`/`DARTBLK`), `b"UMMS"` (`SMMU`), or
        // `b"FPAG"` (`GAPF`/`PS_PROT`). Only `b"TRAD"` entries are DART register blocks.
        let (regs, regs_blk) = if let Some(inst) = dart.prop("instance").filter(|v| !v.is_empty() && v.len() % 16 == 0) {
            if &inst[..4] != b"TRAD" { return None; }
            let primary = reg(&dart, path, 0).ok()?;
            let blk = inst.chunks_exact(16).enumerate().skip(1)
                .find(|(_, e)| &e[..4] == b"TRAD")
                .and_then(|(i, _)| reg(&dart, path, i).ok());
            (primary, blk)
        } else {
            (reg(&dart, path, 0).ok()?, reg(&dart, path, 1).ok().filter(|r| r.size >= 0x8000))
        };
        Some(AdtDisplayDart {
            regs, regs_blk,
            sid, sid_mask: dart_remap_mask(&dart, u32::from(sid)),
            vm_base: vm("vm-base-", "vm-base"), vm_size: vm("vm-size-", "vm-size"),
            pt: page_tables(&dart, sid, os),
        })
    }
}

// resolve_pmgr_chain returns a bounded prefix. Check its walk limits before advertising
// that prefix as a complete power sequence. Virtual parents count towards the walk but
// contribute no register (some live scanout gate lists consist entirely of virtual IDs).
struct GateRecords<'a> { rows: &'a [u8], short_ids: bool }

impl<'a> GateRecords<'a> {
    fn from_adt(adt: &AdtView<'a>) -> Option<Self> {
        let pmgr = adt.find_path("/arm-io/pmgr").filter(AdtNode::enabled)?;
        let rows = pmgr.prop("devices").filter(|v| v.len() >= 96 && v.len() % 48 == 0)?;
        Some(Self { rows, short_ids: rows[3] != rows[48 + 3] })
    }

    fn fits(&self, adt: &AdtView, id: u32, chain: &[u64]) -> bool {
        // The resolver visits at most 16 distinct PMGR records across both parent branches.
        let mut visited = [0; 16];
        let mut path = [0; PMGR_CHAIN_DEPTH];
        self.check(adt, id, chain, &mut visited, &mut path, 0)
    }

    fn check(&self, adt: &AdtView, id: u32, chain: &[u64], visited: &mut [u32],
        path: &mut [u32; PMGR_CHAIN_DEPTH], depth: usize) -> bool {
        if id == 0 || path[..depth].contains(&id) { return false; }
        if visited.contains(&id) { return true; }
        let Some(slot) = visited.iter_mut().find(|v| **v == 0) else { return false };
        if depth == path.len() { return false; }
        *slot = id;
        path[depth] = id;
        let field = |d: &[u8], off| u32::from(u16::from_le_bytes([d[off], d[off + 1]]));
        let mut matches = self.rows.chunks_exact(48).filter(|d| {
            (if self.short_ids { u32::from(d[3]) } else { field(d, 26) }) == id
        });
        let Some(d) = matches.next() else { return false };
        if matches.next().is_some() { return false; }
        if chain.len() == PMGR_CHAIN_DEPTH && d[0] & 0x10 == 0
            && adt.resolve_pmgr_ps_reg(id).is_some_and(|pa| !chain.contains(&pa)) { return false; }
        let parents = if self.short_ids { [u32::from(d[4]), u32::from(d[5])] } else { [field(d, 4), field(d, 6)] };
        parents.into_iter().filter(|&p| p != 0).all(|p| self.check(adt, p, chain, visited, path, depth + 1))
    }
}

impl AdtView<'_> {
    fn display_domains(&self, nodes: &[AdtNode], gates_db: Option<&GateRecords>) -> ([u64; PMGR_CHAIN_DEPTH], u8, bool) {
        let mut domains = [0; PMGR_CHAIN_DEPTH];
        let mut len = 0;
        let mut complete = true;
        for n in nodes {
            for gates in ["clock-gates", "power-gates"].iter().filter_map(|k| n.prop(k)) {
                let ids = gates.chunks_exact(4);
                complete &= ids.remainder().is_empty();
                for id in ids.filter_map(word) {
                    let mut chain = [0; PMGR_CHAIN_DEPTH];
                    let count = self.resolve_pmgr_chain(id, &mut chain);
                    complete &= gates_db.is_some_and(|db| db.fits(self, id, &chain[..count]));
                    for &pa in &chain[..count] {
                        if !domains[..len].contains(&pa) {
                            if len == domains.len() { complete = false; }
                            else { domains[len] = pa; len += 1; }
                        }
                    }
                }
            }
        }
        (domains, len as u8, complete && len != 0)
    }

    /// The three known pairings in firmware discovery order. Each optional binding is independent.
    pub fn display_graph(&self) -> AdtDisplayGraph {
        let mut graph = AdtDisplayGraph::default();
        let mut sides = [[Side::default(); 2]; MAX_DISPLAY_PIPES];
        let mut order = [None; MAX_DISPLAY_PIPES];
        let mut path = [None; ADT_MAX_DEPTH];
        let mut hpd = None;
        let mut dptx = None;
        self.walk(|n, p| {
            if n.depth != 2 || !under_arm_io(p) || !n.enabled() { return false; }
            for (i, &(fw, scan, _)) in PAIRS.iter().enumerate() {
                for (j, name) in [fw, scan].into_iter().enumerate() {
                    if n.name == name {
                        if j == 0 && sides[i][0].master.is_none() {
                            if let Some(slot) = order.iter_mut().find(|x| x.is_none()) { *slot = Some(i); }
                        }
                        sides[i][j].master = Some(*n);
                        path = *p;
                    } else if n.name.strip_prefix("dart-") == Some(name) {
                        sides[i][j].dart = Some(*n);
                    }
                }
            }
            if n.name == "dptx-phy" || n.text("device_type") == Some("AAPL,dptx-phy") {
                if let (Ok(a), Ok(b)) = (reg(n, p, 0), reg(n, p, 1)) {
                    dptx = Some((*n, [a, b]));
                }
            }
            if n.name == "dp2hdmi-gpio0" || n.text("device_type") == Some("dp2hdmi-gpio") {
                hpd = n.prop("function-hdmi_hpd").filter(|v| v.len() == 16 && word(&v[4..8]) == Some(0x4750_494f))
                    .and_then(|v| Some((word(&v[..4])?, u16::try_from(word(&v[8..12])?).ok()?)));
            }
            false
        });
        if hpd.is_none() && dptx.is_none() && order[0].is_none() { return graph; }
        let gates_db = GateRecords::from_adt(self);
        if let Some((n, regs)) = dptx {
            let (domains, domains_len, domains_complete) = self.display_domains(&[n], gates_db.as_ref());
            graph.dptx = Some(AdtDptxPhy {
                regs, dfp: n.u32("dp-switch-dfp-endpoint").and_then(|v| v.try_into().ok()),
                domains, domains_len, domains_complete,
            });
        }
        self.walk(|n, p| {
            if !under_arm_io(p) || !n.enabled() { return false; }
            if n.depth == 3 && n.name.starts_with("mapper-") {
                for side in sides.iter_mut().flatten() {
                    let (Some(master), Some(dart)) = (side.master, side.dart) else { continue };
                    if side.mapper.is_some() || !p[2].is_some_and(|m| core::ptr::eq(m.props, dart.props)) { continue; }
                    if master.prop("iommu-parent").is_none_or(|v| first_cell(v).is_some_and(|h| Some(h) == handle(n))) {
                        side.mapper = Some(*n);
                    }
                }
            } else if n.depth == 2 {
                if let Some((_, pin)) = hpd.filter(|&(h, _)| Some(h) == handle(n)) {
                    let fits = n.prop("#gpio-pins").is_none_or(|v| word(v).is_some_and(|count| u32::from(pin) < count));
                    let off = 4 * u64::from(pin);
                    if fits && n.compats().any(|c| c == "gpio,t8101") {
                        if let Ok(r) = reg(n, p, 0) {
                            if off + 4 <= r.size {
                                graph.hpd = Some(AdtHdmiHpd { pin_reg: Region { base: r.base + off, size: 4 }, pin });
                            }
                        }
                    }
                }
            }
            false
        });
        let os = self.os_dram_region();
        let pipes = order.into_iter().flatten().filter_map(|i| {
            let [fw, scan] = sides[i];
            let dcp = fw.master?;
            let asc = reg(&dcp, &path, 0).ok()?;
            let (fw_dart, scan_dart) = (fw.bind(&path, os)?, scan.bind(&path, os)?);
            let (domains, domains_len, domains_complete) = self.display_domains(&[dcp, scan.master?, fw.dart?, scan.dart?], gates_db.as_ref());
            Some(AdtDisplayPipe {
                id: PAIRS[i].2, asc, asc_v6: dcp.compats().any(|c| c == "iop,ascwrap-v6"),
                ufp: dcp.u32("dp-switch-ufp-endpoint").and_then(|v| v.try_into().ok()),
                fw_dart, scan_dart, domains, domains_len, domains_complete,
            })
        });
        for (slot, pipe) in graph.pipes.iter_mut().zip(pipes) { *slot = Some(pipe); }
        graph
    }
}
