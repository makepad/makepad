//! Allocation-free Apple Device Tree (ADT) patcher for EL2 hypervisor guests.
//!
//! Prunes a debug USB-C controller's subtree (`usb-drdN`, `dart-usbN`, `atc-phyN`, `acioN`,
//! `acio-cpuN`, `dart-acioN`, `atcN-*`, paired `hpmN`, and any root `/port-usb-c-*` referencing
//! them) and/or overrides properties (such as `/chosen/boot-args`) while preserving exact 4-byte
//! ADT property alignment and parent `child_count` invariants.
#![forbid(unsafe_code)]

use super::{property, string, take, word, AdtError, AdtNode, AdtView, ADT_MAX_DEPTH};

pub const MAX_PRUNED_PHANDLES: usize = 64;
pub const MAX_SHIELDED_PMGR_IDS: usize = 32;
pub const MAX_SHIELDED_IRQS: usize = 32;

/// Summary of what [`hide_usb_port`] pruned from an ADT so EL2 can shield the exact same
/// hardware MMIO, PMGR clocks, and AIC IRQs in Stage-2.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HiddenUsbSummary {
    pub bytes_written: usize,
    pub nodes_removed: usize,
    pub phandle_count: usize,
    pub pruned_phandles: [u32; MAX_PRUNED_PHANDLES],
    pub pmgr_id_count: usize,
    pub pmgr_dev_ids: [u32; MAX_SHIELDED_PMGR_IDS],
    pub irq_count: usize,
    pub shielded_irqs: [u32; MAX_SHIELDED_IRQS],
}

impl Default for HiddenUsbSummary {
    fn default() -> Self {
        Self {
            bytes_written: 0,
            nodes_removed: 0,
            phandle_count: 0,
            pruned_phandles: [0; MAX_PRUNED_PHANDLES],
            pmgr_id_count: 0,
            pmgr_dev_ids: [0; MAX_SHIELDED_PMGR_IDS],
            irq_count: 0,
            shielded_irqs: [0; MAX_SHIELDED_IRQS],
        }
    }
}

impl HiddenUsbSummary {
    fn add_phandle(&mut self, ph: u32) {
        if ph != 0
            && self.phandle_count < MAX_PRUNED_PHANDLES
            && !self.pruned_phandles[..self.phandle_count].contains(&ph)
        {
            self.pruned_phandles[self.phandle_count] = ph;
            self.phandle_count += 1;
        }
    }

    fn add_pmgr_id(&mut self, id: u32) {
        if id != 0
            && self.pmgr_id_count < MAX_SHIELDED_PMGR_IDS
            && !self.pmgr_dev_ids[..self.pmgr_id_count].contains(&id)
        {
            self.pmgr_dev_ids[self.pmgr_id_count] = id;
            self.pmgr_id_count += 1;
        }
    }

    fn add_irq(&mut self, irq: u32) {
        if self.irq_count < MAX_SHIELDED_IRQS && !self.shielded_irqs[..self.irq_count].contains(&irq) {
            self.shielded_irqs[self.irq_count] = irq;
            self.irq_count += 1;
        }
    }
}

/// Property override applied during [`rewrite_adt`].
#[derive(Clone, Copy, Debug)]
pub struct PropOverride<'a> {
    /// Absolute ADT path without leading `/device-tree`, e.g. `"/chosen"`.
    pub path: &'a str,
    pub key: &'a str,
    pub value: &'a [u8],
}

/// Returns true if `name` is one of the `/arm-io` or `/arm-io/nub-spmi*` nodes belonging to
/// USB-C / ATC port index `port` (e.g. `port = 0` -> `usb-drd0`, `dart-usb0`, `atc-phy0`,
/// `acio0`, `acio-cpu0`, `dart-acio0`, `atc0-dpxbar`, `atc0-dpphy`, `atc0-dpin0`, `atc0-dpin1`,
/// `hpm0`).
fn matches_usb_port_node(name: &str, parent_name: &str, port: u8) -> bool {
    let digit = match port {
        0..=9 => (b'0' + port) as char,
        _ => return false,
    };
    let eq_suffix = |prefix: &str| {
        name.strip_prefix(prefix)
            .is_some_and(|rest| rest.len() == 1 && rest.starts_with(digit))
    };
    let starts_port_dash = |prefix: &str| {
        name.strip_prefix(prefix)
            .and_then(|rest| rest.strip_prefix(digit))
            .is_some_and(|rest| rest.starts_with('-'))
    };
    if parent_name == "arm-io" {
        return eq_suffix("usb-drd")
            || eq_suffix("dart-usb")
            || eq_suffix("atc-phy")
            || eq_suffix("acio")
            || eq_suffix("acio-cpu")
            || eq_suffix("dart-acio")
            || eq_suffix("apciec")
            || eq_suffix("dart-apciec")
            || starts_port_dash("apciec")
            || starts_port_dash("atc");
    }
    if parent_name.starts_with("nub-spmi") || parent_name.starts_with("i2c") {
        return eq_suffix("hpm");
    }
    false
}

/// Collects every 32-bit device id embedded in `clock-gates` or `function-clock_gate` /
/// `pmgr-dev-id` properties on a pruned node.
fn collect_pmgr_ids(node: &AdtNode<'_>, summary: &mut HiddenUsbSummary) {
    if let Some(gates) = node.prop("clock-gates") {
        for chunk in gates.chunks_exact(4) {
            if let Some(id) = word(chunk) {
                summary.add_pmgr_id(id);
            }
        }
    }
    if let Some(pwrs) = node.prop("power-gates") {
        for chunk in pwrs.chunks_exact(4) {
            if let Some(id) = word(chunk) {
                summary.add_pmgr_id(id);
            }
        }
    }
}

/// Returns true if any 4-byte-aligned u32 property in `node` (excluding `AAPL,phandle` and `reg`)
/// references one of `phandles`. Used to locate `/port-usb-c-*` nodes linked to a pruned port.
fn references_any_phandle(node: &AdtNode<'_>, phandles: &[u32]) -> bool {
    if phandles.is_empty() {
        return false;
    }
    for (key, val) in node.properties() {
        if matches!(key, "AAPL,phandle" | "name" | "reg" | "compatible" | "status" | "interrupts") {
            continue;
        }
        // Only inspect properties that look like phandle references (`*-parent`, `*-device`,
        // `*-controller`, `*-phy`, `*-hpm`, `function-*`, `usb-*`, `atc-*`, `acio-*`, `cio-*`).
        let is_ref_prop = key.contains("parent")
            || key.contains("phy")
            || key.contains("hpm")
            || key.contains("usb")
            || key.contains("atc")
            || key.contains("acio")
            || key.contains("cio")
            || key.contains("device")
            || key.contains("controller")
            || key.starts_with("function-");
        if !is_ref_prop || val.len() < 4 || val.len() % 4 != 0 {
            continue;
        }
        for chunk in val.chunks_exact(4) {
            if let Some(v) = word(chunk) {
                if phandles.contains(&v) {
                    return true;
                }
            }
        }
    }
    false
}

struct AdtWriter<'a> {
    out: &'a mut [u8],
    pos: usize,
}

impl<'a> AdtWriter<'a> {
    fn new(out: &'a mut [u8]) -> Self {
        Self { out, pos: 0 }
    }
    fn put(&mut self, bytes: &[u8]) -> Result<(), AdtError> {
        let end = self.pos.checked_add(bytes.len()).ok_or(AdtError::OutputFull)?;
        self.out.get_mut(self.pos..end).ok_or(AdtError::OutputFull)?.copy_from_slice(bytes);
        self.pos = end;
        Ok(())
    }
    fn u32(&mut self, v: u32) -> Result<(), AdtError> {
        self.put(&v.to_le_bytes())
    }
    fn write_prop(&mut self, key: &str, val: &[u8]) -> Result<(), AdtError> {
        if key.is_empty() || key.len() >= 32 {
            return Err(AdtError::InvalidProperty);
        }
        let mut name = [0u8; 32];
        name[..key.len()].copy_from_slice(key.as_bytes());
        self.put(&name)?;
        self.u32(val.len() as u32)?;
        self.put(val)?;
        let pad = val.len().wrapping_neg() & 3;
        if pad != 0 {
            self.put(&[0u8; 3][..pad])?;
        }
        Ok(())
    }
}

/// Checks if the current ADT ancestor stack (`depth >= 0`, `stack[0]` is root `"device-tree"`)
/// matches a slash-separated path like `"/chosen"` or `"/arm-io/usb-drd0"`.
fn path_matches(stack: &[&str], target: &str) -> bool {
    let Some(rel) = target.strip_prefix('/') else {
        return false;
    };
    if rel.is_empty() {
        return stack.len() == 1;
    }
    if stack.len() <= 1 {
        return false;
    }
    stack[1..].iter().copied().eq(rel.split('/'))
}

/// Recursive single-pass ADT copier/pruner/patcher (bounded by `ADT_MAX_DEPTH = 16`).
fn rewrite_node<'a>(
    input: &mut &'a [u8],
    out: &mut AdtWriter<'_>,
    stack: &mut [&'a str; ADT_MAX_DEPTH],
    depth: usize,
    prune: &mut impl FnMut(&[&str], &AdtNode<'a>) -> bool,
    overrides: &[PropOverride<'_>],
    removed: &mut usize,
) -> Result<bool, AdtError> {
    if depth >= ADT_MAX_DEPTH {
        return Err(AdtError::Depth);
    }
    let prop_count = word(take(input, 4)?).ok_or(AdtError::Truncated)?;
    let child_count = word(take(input, 4)?).ok_or(AdtError::Truncated)?;
    let props_start = *input;
    let mut node_name = None;
    for _ in 0..prop_count {
        let (k, v) = property(input)?;
        if k == "name" {
            node_name = string(v);
        }
    }
    let name = node_name.ok_or(AdtError::InvalidProperty)?;
    let props_slice = &props_start[..props_start.len() - input.len()];
    stack[depth] = name;
    let cur_stack = &stack[..=depth];
    let node = AdtNode { name, depth, addr_cells: 2, size_cells: 2, props: props_slice };

    if depth > 0 && prune(cur_stack, &node) {
        *removed += 1;
        skip_children(input, child_count, depth + 1)?;
        return Ok(false);
    }

    // Reserve header `[prop_count, child_count]`.
    let hdr_pos = out.pos;
    out.u32(0)?;
    out.u32(0)?;

    // Copy original properties, applying any matching override in place.
    let mut emitted_props = 0u32;
    let mut ov_written = [false; 16];
    let mut pcur = props_slice;
    for _ in 0..prop_count {
        let (k, v) = property(&mut pcur)?;
        let mut replaced = None;
        for (idx, ov) in overrides.iter().enumerate() {
            if idx < ov_written.len() && path_matches(cur_stack, ov.path) && ov.key == k {
                replaced = Some(ov.value);
                ov_written[idx] = true;
                break;
            }
        }
        out.write_prop(k, replaced.unwrap_or(v))?;
        emitted_props += 1;
    }
    // Append any overrides targeting this path whose key was not originally present.
    for (idx, ov) in overrides.iter().enumerate() {
        if idx < ov_written.len() && !ov_written[idx] && path_matches(cur_stack, ov.path) {
            out.write_prop(ov.key, ov.value)?;
            emitted_props += 1;
        }
    }

    let mut kept_children = 0u32;
    for _ in 0..child_count {
        if rewrite_node(input, out, stack, depth + 1, prune, overrides, removed)? {
            kept_children += 1;
        }
    }
    out.out[hdr_pos..hdr_pos + 4].copy_from_slice(&emitted_props.to_le_bytes());
    out.out[hdr_pos + 4..hdr_pos + 8].copy_from_slice(&kept_children.to_le_bytes());
    Ok(true)
}

fn skip_children(input: &mut &[u8], count: u32, depth: usize) -> Result<(), AdtError> {
    if depth >= ADT_MAX_DEPTH {
        return Err(AdtError::Depth);
    }
    for _ in 0..count {
        let props = word(take(input, 4)?).ok_or(AdtError::Truncated)?;
        let children = word(take(input, 4)?).ok_or(AdtError::Truncated)?;
        for _ in 0..props {
            let _ = property(input)?;
        }
        if children != 0 {
            skip_children(input, children, depth + 1)?;
        }
    }
    Ok(())
}

/// Copies an ADT into `out`, pruning any node for which `prune(path_stack, node)` returns true
/// and applying `overrides`. Returns `(bytes_written, nodes_removed)`.
pub fn rewrite_adt(
    src: &AdtView<'_>,
    out: &mut [u8],
    mut prune: impl FnMut(&[&str], &AdtNode<'_>) -> bool,
    overrides: &[PropOverride<'_>],
) -> Result<(usize, usize), AdtError> {
    let mut input = src.bytes;
    let mut w = AdtWriter::new(out);
    let mut stack = [""; ADT_MAX_DEPTH];
    let mut removed = 0usize;
    let kept = rewrite_node(&mut input, &mut w, &mut stack, 0, &mut prune, overrides, &mut removed)?;
    if !kept {
        return Err(AdtError::InvalidProperty);
    }
    if !input.iter().all(|&b| b == 0) {
        return Err(AdtError::TrailingData);
    }
    Ok((w.pos, removed))
}

/// Builds a guest-safe ADT hiding ONLY USB-C controller `port` (typically `0` for `MAKEPAD1`
/// `usb-drd0`) plus its paired `dart-usbN`, `atc-phyN`, `acioN`, `atcN-*`, `hpmN`, and any
/// `/port-usb-c-*` referencing or referenced as their dock port. Leaves all other USB-C ports,
/// PCIe/Ethernet, NVMe, GPU, DCP/HDMI, AVD, AVE, and ANE untouched.
pub fn hide_usb_port(
    src: &AdtView<'_>,
    port: u8,
    overrides: &[PropOverride<'_>],
    out: &mut [u8],
) -> Result<HiddenUsbSummary, AdtError> {
    hide_usb_port_and_paths(src, port, &[], overrides, out)
}

/// Like [`hide_usb_port`], additionally pruning every absolute path listed in `extra_pruned_paths`
/// (e.g. `"/arm-io/qspi"`, `"/arm-io/sep"`, and for Stage 0 `"/arm-io/ans"` / `"/arm-io/sart-ans"`).
pub fn hide_usb_port_and_paths(
    src: &AdtView<'_>,
    port: u8,
    extra_pruned_paths: &[&str],
    overrides: &[PropOverride<'_>],
    out: &mut [u8],
) -> Result<HiddenUsbSummary, AdtError> {
    let mut summary = HiddenUsbSummary::default();
    let mut dock_phandles = [0u32; 8];
    let mut dock_ph_len = 0usize;
    let mut dock_port_num: Option<u32> = None;

    // Pass 1: discover every phandle, dock target, AIC IRQ & PMGR device ID inside the target port's subtrees.
    src.walk(|node, ancestors| {
        let mut under_pruned = false;
        for d in 1..=node.depth {
            let cur = if d == node.depth { Some(*node) } else { ancestors[d] };
            let parent = ancestors[d - 1];
            if let (Some(c), Some(p)) = (cur, parent) {
                if matches_usb_port_node(c.name, p.name, port) {
                    under_pruned = true;
                    break;
                }
            }
        }
        if under_pruned {
            if let Some(ph) = node.u32("AAPL,phandle") {
                summary.add_phandle(ph);
            }
            // On M4 (t8132), usb-drdN / atc-phyN reference `/port-usb-c-*` via `function-dock_parent`
            // (first u32 is target phandle) and `hpmN` references it via `dock` (u32 phandle).
            for target_ph in [
                node.u32("dock"),
                node.prop("function-dock_parent").and_then(|v| v.get(..4)).and_then(word),
            ]
            .into_iter()
            .flatten()
            {
                if target_ph != 0
                    && dock_ph_len < dock_phandles.len()
                    && !dock_phandles[..dock_ph_len].contains(&target_ph)
                {
                    dock_phandles[dock_ph_len] = target_ph;
                    dock_ph_len += 1;
                }
            }
            if node.name.starts_with("usb-drd") || node.name.starts_with("atc-phy") {
                if let Some(pn) = node.u32("port-number") {
                    dock_port_num = Some(pn);
                }
            }
            if node.name.starts_with("usb-drd") || node.name.starts_with("dart-usb") {
                if let Some(irqs) = node.prop("interrupts") {
                    for chunk in irqs.chunks_exact(4) {
                        if let Some(irq) = word(chunk) {
                            summary.add_irq(irq);
                        }
                    }
                }
            }
            collect_pmgr_ids(node, &mut summary);
        }
        false
    });

    // Pass 2: rewrite the ADT, pruning both the matched controller subtrees and any root-level
    // `/port-usb-c-*` node matching the pruned port's dock phandle, port-number, or references.
    let phs = summary.pruned_phandles;
    let ph_len = summary.phandle_count;
    let (written, removed) = rewrite_adt(
        src,
        out,
        |stack, node| {
            let parent = if stack.len() >= 2 { stack[stack.len() - 2] } else { "" };
            if matches_usb_port_node(node.name, parent, port) {
                return true;
            }
            if extra_pruned_paths.iter().any(|p| path_matches(stack, p)) {
                return true;
            }
            if stack.len() == 2 && node.name.starts_with("port-usb-c-") {
                if node.u32("AAPL,phandle").is_some_and(|ph| dock_phandles[..dock_ph_len].contains(&ph))
                    || dock_port_num.is_some_and(|pn| node.u32("port-number") == Some(pn))
                    || references_any_phandle(node, &phs[..ph_len])
                {
                    return true;
                }
            }
            false
        },
        overrides,
    )?;

    summary.bytes_written = written;
    summary.nodes_removed = removed;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{vec, vec::Vec};

    fn mk_node(name: &str, properties: &[(&str, &[u8])], children: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = (1 + properties.len() as u32).to_le_bytes().to_vec();
        bytes.extend((children.len() as u32).to_le_bytes());
        let n = [name.as_bytes(), b"\0"].concat();
        for (k, v) in core::iter::once(("name", n.as_slice())).chain(properties.iter().copied()) {
            let mut key = [0u8; 32];
            key[..k.len()].copy_from_slice(k.as_bytes());
            bytes.extend(key);
            bytes.extend((v.len() as u32).to_le_bytes());
            bytes.extend(v);
            bytes.resize(bytes.len().next_multiple_of(4), 0);
        }
        for c in children {
            bytes.extend(c);
        }
        bytes
    }

    #[test]
    fn hides_only_port0_and_preserves_port1_and_applies_boot_args() {
        let ph_phy0 = 0x10bu32.to_le_bytes();
        let ph_drd0 = 0x10eu32.to_le_bytes();
        let ph_phy1 = 0x111u32.to_le_bytes();
        let ph_hpm0 = 0x12du32.to_le_bytes();
        let ph_hpm1 = 0x12eu32.to_le_bytes();
        let ph_port1 = 0x181u32.to_le_bytes();
        let ph_port2 = 0x182u32.to_le_bytes();
        let dock_fn0 = [0x81, 0x01, 0x00, 0x00, b'P', b'c', b'c', b'a'];
        let drd0_irqs = [0x4ffu32, 0x500].iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>();
        let cg0 = 0x44u32.to_le_bytes();

        let spmi = mk_node(
            "nub-spmi-a0",
            &[],
            &[
                mk_node("hpm0", &[("AAPL,phandle", &ph_hpm0), ("dock", &ph_port1)], &[]),
                mk_node("hpm1", &[("AAPL,phandle", &ph_hpm1), ("dock", &ph_port2)], &[]),
            ],
        );
        let arm_io = mk_node(
            "arm-io",
            &[],
            &[
                mk_node("atc-phy0", &[("AAPL,phandle", &ph_phy0), ("clock-gates", &cg0), ("function-dock_parent", &dock_fn0)], &[]),
                mk_node("dart-usb0", &[("interrupts", &0x503u32.to_le_bytes())], &[mk_node("mapper-usb0", &[], &[])]),
                mk_node("usb-drd0", &[("AAPL,phandle", &ph_drd0), ("interrupts", &drd0_irqs), ("port-number", &1u32.to_le_bytes())], &[mk_node("usb-drd0-port-hs", &[], &[])]),
                mk_node("acio0", &[], &[]),
                mk_node("atc0-dpxbar", &[], &[]),
                mk_node("atc-phy1", &[("AAPL,phandle", &ph_phy1)], &[]),
                mk_node("dart-usb1", &[], &[mk_node("mapper-usb1", &[], &[])]),
                mk_node("usb-drd1", &[("port-number", &2u32.to_le_bytes())], &[]),
                mk_node("sgx", &[], &[]),
                spmi,
            ],
        );
        let chosen = mk_node("chosen", &[("boot-args", b"old-args\0")], &[]);
        let port1 = mk_node("port-usb-c-1", &[("AAPL,phandle", &ph_port1), ("port-number", &1u32.to_le_bytes())], &[]);
        let port2 = mk_node("port-usb-c-2", &[("AAPL,phandle", &ph_port2), ("port-number", &2u32.to_le_bytes())], &[]);
        let raw = mk_node("device-tree", &[], &[chosen, arm_io, port1, port2]);

        let view = AdtView::parse(&raw).unwrap();
        let mut out = vec![0u8; raw.len() + 256];
        let overrides = [PropOverride { path: "/chosen", key: "boot-args", value: b"serial=3 debug=0x8\0" }];
        let summary = hide_usb_port(&view, 0, &overrides, &mut out).unwrap();
        assert_eq!(summary.nodes_removed, 7); // atc-phy0, dart-usb0, usb-drd0, acio0, atc0-dpxbar, hpm0, port-usb-c-1
        assert!(summary.pmgr_dev_ids[..summary.pmgr_id_count].contains(&0x44));
        assert_eq!(&summary.shielded_irqs[..summary.irq_count], &[0x503, 0x4ff, 0x500]);

        let patched = AdtView::parse(&out[..summary.bytes_written]).unwrap();
        assert!(patched.find_path("/arm-io/usb-drd0").is_none());
        assert!(patched.find_path("/arm-io/dart-usb0").is_none());
        assert!(patched.find_path("/arm-io/atc-phy0").is_none());
        assert!(patched.find_path("/arm-io/acio0").is_none());
        assert!(patched.find_path("/arm-io/atc0-dpxbar").is_none());
        assert!(patched.find_path("/arm-io/nub-spmi-a0/hpm0").is_none());
        assert!(patched.find_path("/port-usb-c-1").is_none());

        assert!(patched.find_path("/arm-io/usb-drd1").is_some());
        assert!(patched.find_path("/arm-io/dart-usb1").is_some());
        assert!(patched.find_path("/arm-io/atc-phy1").is_some());
        assert!(patched.find_path("/arm-io/nub-spmi-a0/hpm1").is_some());
        assert!(patched.find_path("/arm-io/sgx").is_some());
        assert!(patched.find_path("/port-usb-c-2").is_some());
        assert_eq!(
            patched.find_path("/chosen").unwrap().prop("boot-args"),
            Some(&b"serial=3 debug=0x8\0"[..])
        );
    }
}
