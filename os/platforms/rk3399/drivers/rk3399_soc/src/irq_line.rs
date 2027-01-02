//! Which shared peripheral interrupt of a device the device tree confirms.

use makepad_os_core::dtb::DtbView;

/// A device's interrupt as its driver knows it.
#[derive(Clone, Copy, Debug)]
pub struct IrqLine {
    /// The `unit-address` of the node with the interrupt; empty for a node without one.
    pub unit: &'static str,
    /// Tells the node from another of the same address, as a wrapper around the device is.
    pub compatible: Option<&'static str>,
    /// The GIC's number: 32 and the SPI.
    pub intid: u16,
}

impl IrqLine {
    /// Whether a node of the device's address has this interrupt, level high.
    pub fn named_in(&self, dtb: &DtbView) -> bool {
        const LEVEL_HIGH: u32 = 4;
        dtb.find_node(|n| {
            n.unit_addr == self.unit
                && self.compatible.is_none_or(|c| n.is_compatible(c))
                && n.prop("interrupts").is_some()
                && dtb.interrupts(n).any(|s| s.gic_intid() == Some(u32::from(self.intid)) && s.gic_flags() == Some(LEVEL_HIGH))
        })
        .is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A device tree of nested nodes: name, `compatible`, SPIs with their flags, children.
    struct Node(&'static str, &'static str, &'static [(u32, u32)], Vec<Node>);

    fn blob(root: &Node) -> Vec<u8> {
        const STRINGS: &[u8] = b"compatible\0interrupts\0";
        fn text(out: &mut Vec<u8>, s: &str) {
            out.extend(s.as_bytes());
            out.push(0);
            out.resize(out.len().next_multiple_of(4), 0);
        }
        fn prop(out: &mut Vec<u8>, name: u32, value: &[u8]) {
            for word in [3, value.len() as u32, name] { out.extend(word.to_be_bytes()); }
            out.extend(value);
            out.resize(out.len().next_multiple_of(4), 0);
        }
        fn node(out: &mut Vec<u8>, n: &Node) {
            out.extend(1u32.to_be_bytes());
            text(out, n.0);
            if !n.1.is_empty() { prop(out, 0, &[n.1.as_bytes(), &[0]].concat()); }
            let cells: Vec<u8> = n.2.iter().flat_map(|&(spi, flags)| [0, spi, flags]).flat_map(u32::to_be_bytes).collect();
            if !cells.is_empty() { prop(out, 11, &cells); }
            for child in &n.3 { node(out, child); }
            out.extend(2u32.to_be_bytes());
        }
        let mut structs = Vec::new();
        node(&mut structs, root);
        structs.extend(9u32.to_be_bytes());
        let strings = 56 + structs.len();
        let header = [0xd00d_feed, strings + STRINGS.len(), 56, strings, 40, 17, 16, 0, STRINGS.len(), structs.len(), 0, 0, 0, 0];
        header.iter().flat_map(|&w| (w as u32).to_be_bytes()).chain(structs).chain(STRINGS.iter().copied()).collect()
    }

    #[test]
    fn the_interrupt_is_the_devices_and_not_its_wrappers_or_neighbours() {
        let bytes = blob(&Node("", "", &[], vec![
            Node("usb@fe800000", "rockchip,rk3399-dwc3", &[], vec![Node("usb@fe800000", "snps,dwc3", &[(105, 4)], vec![])]),
            Node("usb2phy@e450", "", &[], vec![Node("otg-port", "", &[(103, 4), (104, 4), (106, 4)], vec![])]),
            Node("usb2phy@e460", "", &[], vec![Node("otg-port", "", &[(108, 4)], vec![])]),
            Node("serial@ff1a0000", "snps,dw-apb-uart", &[(100, 4)], vec![]),
            Node("gpio@ff790000", "", &[(18, 1)], vec![]),
        ]));
        let dtb = DtbView::parse(&bytes).unwrap();
        let named = |unit, compatible, spi: u16| IrqLine { unit, compatible, intid: 32 + spi }.named_in(&dtb);
        assert!(named("fe800000", Some("snps,dwc3"), 105));
        assert!(named("fe800000", None, 105), "a wrapper without interrupts is passed over");
        assert!(!named("fe800000", Some("rockchip,rk3399-dwc3"), 105));
        assert!(!named("fe900000", Some("snps,dwc3"), 105));
        assert!(named("", None, 103) && named("", None, 108), "nodes without an address");
        assert!(named("ff1a0000", None, 100) && !named("ff1a0000", None, 99));
        assert!(!named("ff790000", None, 18), "an edge is not a level");
    }
}
