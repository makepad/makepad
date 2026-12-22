// SPDX-License-Identifier: MIT OR Apache-2.0
//! Legacy VT-d hardware units and endpoint scopes. See the Intel section of
//! docs/hw-specs/x86-pci-assignment.md. The caller verifies the ACPI envelope.
#![forbid(unsafe_code)]

use super::iommu::firmware::{record, Refusal};
use makepad_os_core::pci::PciDeviceDesc;

pub const GSTS: u32 = 0x1c;
pub const TRANSLATION_ENABLED: u32 = 1 << 31;

fn base(drhd: &[u8]) -> Result<u64, Refusal> {
    let bytes = drhd.get(8..16).ok_or(Refusal::Malformed)?;
    let address = u64::from_le_bytes(bytes.try_into().unwrap());
    if address == 0 || address % 4096 != 0 { return Err(Refusal::Malformed); }
    Ok(address)
}

/// Require a readable, inactive status for every DRHD, including units with
/// device-specific scopes. A malformed tail invalidates the entire result.
pub fn identity_dma(table: &[u8], mut status: impl FnMut(u64, u32) -> Option<u32>) -> bool {
    let Some(mut records) = table.get(48..) else { return false };
    let mut found = false;
    while !records.is_empty() {
        let Ok(item) = record(&mut records) else { return false };
        if item[..2] == [0, 0] {
            let Ok(address) = base(item) else { return false };
            if !status(address, GSTS).is_some_and(|s| s & TRANSLATION_ENABLED == 0) {
                return false;
            }
            found = true;
        }
    }
    found
}

// Match pairs against the actual upstream chain, including scopes that start
// on an intermediate bus. The PCI layer checks secondary-bus routing and ACS.
fn matches_scope(scope: &[u8], path: &[PciDeviceDesc], device: &PciDeviceDesc) -> Result<bool, Refusal> {
    if scope.len() < 8 || scope.len() % 2 != 0 { return Err(Refusal::Malformed); }
    let kind = scope[0];
    if !matches!(kind, 1 | 2) { return Err(Refusal::Unknown("unresolved DMAR source")); }
    if scope[2..5] != [0, 0, 0] { return Err(Refusal::Unknown("nonstandard DMAR scope")); }
    let pairs = scope[6..].chunks_exact(2);
    if pairs.clone().any(|pair| pair[0] >= 32 || pair[1] >= 8) { return Err(Refusal::Malformed); }
    let mut route = path.iter().chain(core::iter::once(device)).skip_while(|d| d.addr.bus != scope[5]);
    let mut last = None;
    for pair in pairs {
        if let Some(node) = route.next() {
            if pair[0] != node.addr.dev || pair[1] != node.addr.func { return Ok(false); }
            last = Some(node.addr);
        } else if last.is_none() {
            return Ok(false);
        } else {
            return Err(Refusal::Malformed);
        }
    }
    match (kind, last == Some(device.addr)) {
        (1, true) => Ok(true),
        (2, false) => Err(Refusal::Unknown("bridge-wide DMAR ownership")),
        _ => Err(Refusal::Malformed),
    }
}

/// A dedicated explicit endpoint may precede the segment catch-all. Never
/// switch a catch-all unit, a subtree, or a unit that covers a second source.
pub(super) fn dedicated(mut records: &[u8], path: &[PciDeviceDesc], device: &PciDeviceDesc) -> Result<u64, Refusal> {
    let mut selected = None;
    let mut include_all = false;
    let start = records;
    while !records.is_empty() {
        let drhd = record(&mut records)?;
        if drhd[..2] != [0, 0] {
            return Err(Refusal::Unknown("DMAR reservation or unverified routing structure"));
        }
        let address = base(drhd)?;
        if drhd[4] & !1 != 0 || drhd[5] != 0 {
            return Err(Refusal::Unknown("non-legacy DRHD"));
        }
        if u16::from_le_bytes([drhd[6], drhd[7]]) != device.addr.segment {
            continue;
        }
        if include_all { return Err(Refusal::Malformed); }
        include_all = drhd[4] & 1 != 0;
        let mut scopes = &drhd[16..];
        if scopes.is_empty() && !include_all { return Err(Refusal::Malformed); }
        while !scopes.is_empty() {
            let len = usize::from(*scopes.get(1).ok_or(Refusal::Malformed)?);
            let scope = scopes.get(..len).ok_or(Refusal::Malformed)?;
            if matches_scope(scope, path, device)? {
                if include_all || len != drhd.len() - 16 || selected.replace(address).is_some() {
                    return Err(Refusal::Unknown("shared or ambiguous DMAR unit"));
                }
            }
            scopes = &scopes[len..];
        }
    }
    let selected = selected.ok_or(Refusal::Unknown("no dedicated DMAR endpoint"))?;
    // Even a unit described for a different segment must not alias our MMIO.
    let mut records = start;
    let mut seen = false;
    while !records.is_empty() {
        if base(record(&mut records)?)? == selected {
            if seen { return Err(Refusal::Unknown("aliased DRHD register window")); }
            seen = true;
        }
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dmar_requires_all_units_off() {
        let mut table = [0; 80];
        for (off, base) in [(48, 0x1000u64), (64, 0x1_0000_2000)] {
            table[off + 2] = 16;
            table[off + 8..off + 16].copy_from_slice(&base.to_le_bytes());
        }
        assert!(identity_dma(&table, |_, reg| (reg == 0x1c).then_some(0)));
        assert!(!identity_dma(&table, |base, _| Some(if base > u32::MAX as u64 { 1 << 31 } else { 0 })));
        assert!(!identity_dma(&table, |_, _| None));
        assert!(!identity_dma(&table[..79], |_, _| Some(0)));
        table[66] = 0;
        assert!(!identity_dma(&table, |_, _| Some(0)));
    }
}
