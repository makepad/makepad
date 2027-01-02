//! Fixed-size edits to a guest Apple Device Tree. Same wire format as
//! `os/platforms/apple/core/src/apple_adt`, but index writable ranges in the
//! original blob. Never rebuild a subtree or edit property headers or padding.
#![forbid(unsafe_code)]

use makepad_os_core::dtb::DtbMemRegion;
use makepad_os_core::hv::HV_MAX_VCPUS_PER_VM;
use std::collections::BTreeMap;
use std::ops::Range;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AdtError {
    Truncated,
    InvalidName,
    Duplicate,
    TrailingData,
    Missing,
    InvalidRange,
    InvalidString,
}

#[derive(Default)]
struct Node {
    props: BTreeMap<String, Range<usize>>,
    children: BTreeMap<String, usize>,
}

/// Paths start at `/`, omitting the root's own name.
pub struct Adt<'a> {
    bytes: &'a mut [u8],
    nodes: Vec<Node>,
}

fn name(field: &[u8]) -> Result<&str, AdtError> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    std::str::from_utf8(&field[..end]).map_err(|_| AdtError::InvalidName)
}

fn word(input: &mut &[u8]) -> Result<u32, AdtError> {
    let (bytes, rest) = input.split_first_chunk().ok_or(AdtError::Truncated)?;
    *input = rest;
    Ok(u32::from_le_bytes(*bytes))
}

impl<'a> Adt<'a> {
    pub fn parse(bytes: &'a mut [u8]) -> Result<Self, AdtError> {
        use AdtError::*;
        let mut input = &bytes[..];
        let mut nodes: Vec<Node> = Vec::new();
        // Preorder. Only actual nodes consume space, never a declared count.
        let mut parents: Vec<(usize, u32)> = Vec::new();
        loop {
            let count = word(&mut input)?;
            let children = word(&mut input)?;
            let mut node = Node::default();
            for _ in 0..count {
                let (key, rest) = input.split_at_checked(32).ok_or(Truncated)?;
                let key = name(key)?;
                if key.is_empty() { return Err(InvalidName); }
                input = rest;
                // The high bit marks a template property.
                let len = (word(&mut input)? & 0x7fff_ffff) as usize;
                let start = bytes.len() - input.len();
                input = input.get(len.next_multiple_of(4)..).ok_or(Truncated)?;
                if node.props.insert(key.into(), start..start + len).is_some() {
                    return Err(Duplicate);
                }
            }
            let id = nodes.len();
            let label = name(&bytes[node.props.get("name").ok_or(InvalidName)?.clone()])?;
            if let Some((parent, left)) = parents.last_mut() {
                if label.is_empty() || label.contains('/') { return Err(InvalidName); }
                if nodes[*parent].children.insert(label.into(), id).is_some() {
                    return Err(Duplicate);
                }
                *left -= 1;
                if *left == 0 { parents.pop(); }
            }
            nodes.push(node);
            if children != 0 { parents.push((id, children)); }
            if parents.is_empty() { break; }
        }
        // Firmware can round the tree up to a page.
        if input.iter().any(|&b| b != 0) { return Err(TrailingData); }
        Ok(Self { bytes, nodes })
    }

    pub fn bytes(&self) -> &[u8] {
        self.bytes
    }

    fn node(&self, path: &str) -> Option<&Node> {
        let mut node = &self.nodes[0];
        if path != "/" {
            for part in path.strip_prefix('/')?.split('/') {
                node = &self.nodes[*node.children.get(part)?];
            }
        }
        Some(node)
    }

    pub fn property(&self, path: &str, key: &str) -> Option<&[u8]> {
        Some(&self.bytes[self.node(path)?.props.get(key)?.clone()])
    }

    fn range(&self, path: &str, key: &str) -> Result<Range<usize>, AdtError> {
        self.node(path).and_then(|n| n.props.get(key)).cloned().ok_or(AdtError::Missing)
    }

    /// The guest profile uses 64-bit little-endian address/size pairs in the
    /// parent's bus address space. Reject other cell widths, even if an array
    /// of narrower tuples would have the same total length.
    pub fn set_window(&mut self, path: &str, index: usize, region: DtbMemRegion) -> Result<(), AdtError> {
        use AdtError::InvalidRange;
        if region.size == 0 || region.base.checked_add(region.size).is_none() {
            return Err(InvalidRange);
        }
        let reg = self.range(path, "reg")?;
        let (parent, _) = path.rsplit_once('/').ok_or(InvalidRange)?;
        let parent = if parent.is_empty() { "/" } else { parent };
        for key in ["#address-cells", "#size-cells"] {
            if self.property(parent, key).is_some_and(|v| v != 2u32.to_le_bytes()) {
                return Err(InvalidRange);
            }
        }
        if reg.len() % 16 != 0 || index >= reg.len() / 16 { return Err(InvalidRange); }
        let at = reg.start + 16 * index;
        self.bytes[at..at + 8].copy_from_slice(&region.base.to_le_bytes());
        self.bytes[at + 8..at + 16].copy_from_slice(&region.size.to_le_bytes());
        Ok(())
    }

    /// Update the single RAM bank and the NUL-terminated command line together.
    pub fn set_boot(&mut self, ram: DtbMemRegion, command_line: &str) -> Result<(), AdtError> {
        let args = self.range("/chosen", "boot-args")?;
        if command_line.contains('\0') || command_line.len() >= args.len() {
            return Err(AdtError::InvalidString);
        }
        if self.range("/memory", "reg")?.len() != 16 { return Err(AdtError::InvalidRange); }
        self.set_window("/memory", 0, ram)?;
        let slot = &mut self.bytes[args];
        slot.fill(0);
        slot[..command_line.len()].copy_from_slice(command_line.as_bytes());
        Ok(())
    }

    /// Match an existing CPU node to the PAL affinity. Only CPU 0 starts running.
    pub fn set_cpu(&mut self, child: &str, id: usize) -> Result<(), AdtError> {
        if id >= HV_MAX_VCPUS_PER_VM || child.contains('/') {
            return Err(AdtError::InvalidRange);
        }
        let path = format!("/cpus/{child}");
        let reg = self.range(&path, "reg")?;
        let state = self.range(&path, "state")?;
        let value: &[u8] = if id == 0 { b"running\0" } else { b"off\0" };
        if !matches!(reg.len(), 4 | 8) || state.len() < value.len() {
            return Err(AdtError::InvalidRange);
        }
        self.bytes[reg.clone()].copy_from_slice(&super::mpidr(id).to_le_bytes()[..reg.len()]);
        let slot = &mut self.bytes[state];
        slot.fill(0);
        slot[..value.len()].copy_from_slice(value);
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use AdtError::*;

    fn node(out: &mut Vec<u8>, label: &str, children: u32, props: &[(&str, &[u8])]) {
        out.extend_from_slice(&(1 + props.len() as u32).to_le_bytes());
        out.extend_from_slice(&children.to_le_bytes());
        for (key, value) in std::iter::once(("name", label.as_bytes())).chain(props.iter().copied()) {
            let mut field = [0; 32];
            field[..key.len()].copy_from_slice(key.as_bytes());
            out.extend_from_slice(&field);
            out.extend_from_slice(&(0x8000_0000 | value.len() as u32).to_le_bytes());
            out.extend_from_slice(value);
            out.resize(out.len().next_multiple_of(4), 0xaa);
        }
    }

    pub(in crate::arm64) fn tree() -> Vec<u8> {
        let mut b = Vec::new();
        node(&mut b, "device-tree", 4, &[]);
        node(&mut b, "memory", 0, &[("reg", &[0; 16])]);
        node(&mut b, "chosen", 0, &[("boot-args", &[0xff; 15])]);
        node(&mut b, "cpus", 2, &[]);
        node(&mut b, "cpu0", 0, &[("reg", &[1; 4]), ("state", &[0; 8])]);
        node(&mut b, "cpu1", 0, &[("reg", &[0; 8]), ("state", &[1; 8])]);
        node(&mut b, "arm-io", 2, &[]);
        node(&mut b, "virtio", 0, &[("reg", &[0; 16])]);
        node(&mut b, "pcie", 0, &[("reg", &[9; 32])]);
        b
    }

    #[test]
    fn in_place_edits_round_trip_without_changing_flags_padding_or_siblings() {
        let mut bytes = tree();
        bytes.extend_from_slice(&[0; 64]);
        let original = bytes.clone();
        let mut adt = Adt::parse(&mut bytes).unwrap();
        assert_eq!(adt.bytes(), original);
        let ram = DtbMemRegion { base: 1 << 35, size: 1 << 33 };
        let io = DtbMemRegion { base: 0xa00_0000, size: 0x4000 };
        adt.set_boot(ram, "-v").unwrap();
        adt.set_cpu("cpu0", 0).unwrap();
        adt.set_cpu("cpu1", 1).unwrap();
        adt.set_window("/arm-io/virtio", 0, io).unwrap();
        adt.set_window("/arm-io/pcie", 1, io).unwrap();
        let adt = Adt::parse(&mut bytes).unwrap();
        assert_eq!(adt.property("/", "name").unwrap(), b"device-tree");
        assert_eq!(adt.property("/memory", "reg").unwrap(), [ram.base.to_le_bytes(), ram.size.to_le_bytes()].concat());
        assert_eq!(adt.property("/cpus/cpu0", "reg").unwrap(), [0; 4]);
        assert_eq!(adt.property("/cpus/cpu0", "state").unwrap(), b"running\0");
        assert_eq!(adt.property("/cpus/cpu1", "reg").unwrap(), 1u64.to_le_bytes());
        assert_eq!(adt.property("/cpus/cpu1", "state").unwrap(), b"off\0\0\0\0\0");
        let pcie = adt.property("/arm-io/pcie", "reg").unwrap();
        assert_eq!(&pcie[..16], &[9; 16]);
        assert_eq!(&pcie[16..], adt.property("/arm-io/virtio", "reg").unwrap());
        assert_eq!(&pcie[16..], [io.base.to_le_bytes(), io.size.to_le_bytes()].concat());
        let args = adt.range("/chosen", "boot-args").unwrap();
        assert_eq!(adt.bytes()[args.start - 4..args.start], 0x8000_000fu32.to_le_bytes());
        assert_eq!(&adt.bytes()[args.start..args.start + 2], b"-v");
        assert_eq!(&adt.bytes()[args.start + 2..args.end], &[0; 13]);
        assert_eq!(adt.bytes()[args.end], 0xaa);
        assert_eq!(adt.bytes().len(), original.len());
    }

    #[test]
    fn malformed_counts_names_values_and_trailing_data() {
        let mut bytes = tree();
        for n in 0..bytes.len() {
            assert!(Adt::parse(&mut bytes[..n]).is_err(), "prefix {n}");
        }
        for at in [0, 4, 40] {
            let mut bad = bytes.clone();
            bad[at..at + 4].fill(0xff);
            assert!(Adt::parse(&mut bad).is_err());
        }
        bytes.push(1);
        assert_eq!(Adt::parse(&mut bytes).err(), Some(TrailingData));
        bytes[8] = 0xff;
        assert_eq!(Adt::parse(&mut bytes).err(), Some(InvalidName));
        let mut bad = Vec::new();
        node(&mut bad, "/", 0, &[("name", b"second")]);
        assert_eq!(Adt::parse(&mut bad).err(), Some(Duplicate));
        let mut bad = Vec::new();
        node(&mut bad, "/", 2, &[]);
        node(&mut bad, "child", 0, &[]);
        node(&mut bad, "child", 0, &[]);
        assert_eq!(Adt::parse(&mut bad).err(), Some(Duplicate));
    }

    #[test]
    fn invalid_edits_leave_the_blob_intact() {
        let mut bytes = tree();
        let original = bytes.clone();
        let mut adt = Adt::parse(&mut bytes).unwrap();
        let io = DtbMemRegion { base: 0, size: 16 };
        assert_eq!(adt.set_boot(io, "123456789012345"), Err(InvalidString));
        assert_eq!(adt.set_boot(io, "a\0b"), Err(InvalidString));
        assert_eq!(adt.set_boot(DtbMemRegion { base: u64::MAX, size: 1 }, ""), Err(InvalidRange));
        assert_eq!(adt.set_window("/arm-io/pcie", usize::MAX, io), Err(InvalidRange));
        assert_eq!(adt.set_window("/missing", 0, io), Err(Missing));
        assert_eq!(adt.set_cpu("cpu1", HV_MAX_VCPUS_PER_VM), Err(InvalidRange));
        assert_eq!(adt.set_cpu("cpu0/sub", 1), Err(InvalidRange));
        assert_eq!(adt.bytes(), original);
        let mut narrow = Vec::new();
        node(&mut narrow, "/", 1, &[("#address-cells", &1u32.to_le_bytes())]);
        node(&mut narrow, "io", 0, &[("reg", &[0; 16])]);
        assert_eq!(Adt::parse(&mut narrow).unwrap().set_window("/io", 0, io), Err(InvalidRange));
    }
}
