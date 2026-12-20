//! Match the passive ADT description to the verified t8132 profile (§2.2).
//! The per-SID traffic roles, stream ownership and boot TCR values remain unknown.

use apple_dart::{DartGen, DART_PAGE_SIZE};
use makepad_os_apple_core::apple_adt::{AdtAne, AdtAneDart, AdtView};
use crate::AneError;

pub const VM_BASE: u64 = 1 << 40;
pub const VM_SIZE: u64 = 3 << 40;
pub const TRANSLATING_SIDS: [u8; 3] = [0, 11, 15];
const BOOT_SID: u8 = 10;
const TRAD_BASES: [u64; 3] = [0x5_0180_0000, 0x5_0182_0000, 0x5_0184_0000];

/// Profile metadata only. The existing PMP service owns all votes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PmpIdentity {
    pub name: [u8; 4],
    pub id: u8,
    pub ps_bit: u8,
    pub dvfs_slot: u8,
    pub flags: u8,
}

#[derive(Debug)]
pub struct AneTopology(AdtAne);

impl AneTopology {
    pub fn from_adt(view: &AdtView<'_>) -> Result<Self, AneError> {
        let ane = view.ane().map_err(AneError::Adt)?.ok_or(AneError::MissingDevice)?;
        Self::validate(ane)
    }

    fn validate(ane: AdtAne) -> Result<Self, AneError> {
        let d = &ane.dart;
        if ane.chip_id != 0x8132 || d.dart_id != 0x1c {
            return Err(AneError::InvalidTopology("t8132 dart-ane identity"));
        }
        // TRAD and FPAD sizes are provisional. Require the used registers to
        // fit and the windows to remain inside the non-shared ANE aperture.
        let end = ane.regs[1].base + ane.regs[1].size;
        let ttbr_end = u64::from(DartGen::T8110.ttbr(15)) + 4;
        if d.trads.map(|r| r.base) != TRAD_BASES
            || d.trads.iter().any(|r| r.size < ttbr_end || r.base + r.size > end)
            || d.fpad_reg.base != 0x5_0181_0000 || d.fpad_reg.base + d.fpad_reg.size > end {
            return Err(AneError::InvalidTopology("TRAD or FPAD window"));
        }
        if d.fpag_reg.base != 0x3_8079_c000 || d.fpag_reg.size != 0x4000 || d.fpag_slices != [37, 36, 35] {
            return Err(AneError::InvalidTopology("FPAG bank or slices"));
        }
        if d.page_size != DART_PAGE_SIZE || d.vm_base != VM_BASE || d.vm_size != VM_SIZE {
            return Err(AneError::InvalidTopology("DART page or IOVA geometry"));
        }
        if !d.sids.contains(&BOOT_SID) || d.bypass_mask != 1 << BOOT_SID
            || !TRANSLATING_SIDS.iter().all(|sid| d.sids.contains(sid)) {
            return Err(AneError::InvalidTopology("DART streams or boot bypass"));
        }
        Ok(Self(ane))
    }

    pub fn description(&self) -> &AdtAne { &self.0 }
    pub fn dart(&self) -> &AdtAneDart { &self.0.dart }

    /// The card identifies soc-device[13] for this chip. It does not specify
    /// the binary soc-device record layout, so do not infer a wire format.
    pub fn pmp(&self) -> PmpIdentity {
        PmpIdentity { name: *b"ANE0", id: 6, ps_bit: 13, dvfs_slot: 3, flags: 3 }
    }
}

#[cfg(test)]
pub(crate) fn test_topology() -> AneTopology {
    use alloc::vec::Vec;
    fn node(tree: &mut Vec<u8>, name: &str, children: u32, props: &[(&str, &[u8])]) {
        tree.extend((props.len() as u32 + 1).to_le_bytes());
        tree.extend(children.to_le_bytes());
        for (key, val) in core::iter::once(("name", name.as_bytes())).chain(props.iter().copied()) {
            let mut k = [0; 32];
            k[..key.len()].copy_from_slice(key.as_bytes());
            tree.extend(k);
            tree.extend((val.len() as u32).to_le_bytes());
            tree.extend_from_slice(val);
            tree.resize(tree.len().next_multiple_of(4), 0);
        }
    }

    let mut tree = Vec::new();
    node(&mut tree, "device-tree", 1, &[]);
    node(&mut tree, "arm-io", 2, &[("compatible", b"arm-io,t8132\0"), ("ranges", &[])]);
    node(&mut tree, "ane", 0, &[("reg", &[0x5_0000_0000u64, 0x200_0000].map(u64::to_le_bytes).concat())]);
    let regs = [
        0x5_0180_0000u64, 0xc000, 0x5_0182_0000, 0xc000, 0x5_0184_0000, 0xc000,
        0x5_0181_0000, 0x4000, 0x3_8079_c000, 0x4000,
    ].map(u64::to_le_bytes).concat();
    let instances = [
        *b"TRAD\0\0\0\0DARTLLT\0", *b"TRAD\x01\0\0\0DARTBRD\0", *b"TRAD\x02\0\0\0DARTBWR\0",
        *b"FPAD\0\0\0\0DAPFLLT\0", *b"FPAG\0\0\0\0PS_PROT\0",
    ].concat();
    let update = [0x200u32, 4, 1, 0, 1, 0].map(u32::to_le_bytes).concat();
    let mut dapf = [0; 52];
    dapf[9] = 0x40;
    node(&mut tree, "dart-ane", 0, &[
        ("reg", &regs), ("instance", &instances), ("dart-id", &0x1cu32.to_le_bytes()),
        ("clock-protection-slice-index", &[37u32, 36, 35].map(u32::to_le_bytes).concat()),
        ("dapf-instance-0", &dapf.repeat(5)), ("sid", &[0u32, 10, 11, 15].map(u32::to_le_bytes).concat()),
        ("page-size", &0x4000u32.to_le_bytes()), ("bypass-10", &[]),
        ("vm-base", &VM_BASE.to_le_bytes()), ("vm-size", &VM_SIZE.to_le_bytes()),
        ("dart-tunables-instance-0", &update.repeat(6)), ("dart-tunables-instance-1", &update.repeat(22)),
        ("dart-tunables-instance-2", &update.repeat(22)),
    ]);
    AneTopology::from_adt(&AdtView::parse(&tree).unwrap()).unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_pmp_identity_and_retains_boot_sid() {
        let topology = test_topology();
        let pmp = topology.pmp();
        assert_eq!((pmp.name, pmp.id, pmp.flags), (*b"ANE0", 6, 3));
        assert_eq!((1u32 << pmp.ps_bit, pmp.dvfs_slot), (0x2000, 3));
        assert_eq!(topology.dart().sids, [0, 10, 11, 15]);
        assert!(!TRANSLATING_SIDS.contains(&10));
    }

    #[test]
    fn rejects_other_profiles_before_group_binding() {
        let valid = test_topology().0;
        let mutations: &[fn(&mut AdtAneDart)] = &[
            |d| d.dart_id = 1, |d| d.trads.swap(1, 2), |d| d.trads[2].size = 0x1000,
            |d| d.fpad_reg.base += 4, |d| d.fpag_reg.base += 4, |d| d.fpag_slices.reverse(),
            |d| d.page_size = 4096, |d| d.vm_size >>= 1, |d| d.vm_base += 0x4000,
            |d| d.sids[3] = 12, |d| d.bypass_mask = 0,
        ];
        for mutate in mutations {
            let mut ane = valid.clone();
            mutate(&mut ane.dart);
            assert!(matches!(AneTopology::validate(ane), Err(AneError::InvalidTopology(_))));
        }
    }
}
