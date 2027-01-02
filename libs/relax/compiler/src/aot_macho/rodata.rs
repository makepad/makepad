//! Share anonymous constants while their pointers are still symbolic.
#![forbid(unsafe_code)]

use super::{aot_kernel::MaterializedData, icf::Code, Linker, Location, SymKind, Target, Unit};
use crate::syms::DataKind;
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Writable,
    Static,
    Constant,
    Literal,
}

pub(super) struct Object {
    id: u32,
    kind: Kind,
    align: usize,
    bytes: Vec<u8>,
    // All data fixups are 64-bit pointers. The bytes at these sites are zero.
    relocs: Vec<(u32, Target, i64)>,
}

impl Object {
    pub(super) fn targets(&self) -> impl Iterator<Item = Target> + '_ {
        self.relocs.iter().map(|&(_, target, _)| target)
    }
}

// A removed object names a surviving object plus a byte offset.
type Aliases = HashMap<u32, (u32, i64)>;

fn identical(objects: &mut [Object]) -> Aliases {
    let mut keys = HashMap::new();
    let mut duplicates = Vec::new();
    for (i, obj) in objects.iter().enumerate() {
        if matches!(obj.kind, Kind::Writable | Kind::Static) { continue; }
        let key = (obj.bytes.as_slice(), obj.relocs.as_slice());
        let first = *keys.entry(key).or_insert(i);
        if first != i { duplicates.push((i, first)); }
    }
    let mut aliases = Aliases::new();
    for (i, first) in duplicates {
        objects[first].align = objects[first].align.max(objects[i].align);
        if objects[i].kind != Kind::Literal { objects[first].kind = Kind::Constant; }
        aliases.insert(objects[i].id, (objects[first].id, 0));
    }
    aliases
}

fn suffixes(objects: &[Object]) -> Aliases {
    // Descending order by reversed bytes puts a string immediately after
    // its extensions. The last retained string covers the suffix chain.
    let mut strings: Vec<_> = objects.iter().filter(|o| o.kind == Kind::Literal && o.align == 1
        && o.relocs.is_empty() && !o.bytes.is_empty()).collect();
    strings.sort_unstable_by(|a, b| b.bytes.iter().rev().cmp(a.bytes.iter().rev()));
    let mut previous: Option<&Object> = None;
    let mut aliases = Aliases::new();
    for obj in strings {
        if let Some(parent) = previous.filter(|p| p.bytes.ends_with(&obj.bytes)) {
            aliases.insert(obj.id, (parent.id, (parent.bytes.len() - obj.bytes.len()) as i64));
        } else {
            previous = Some(obj);
        }
    }
    aliases
}

/// Resolve both code and initializer references before ICF. A child alias
/// may make two parent objects identical. Only share tails after merging
/// the alignment requirements of all exact copies.
pub(super) fn dedup(objects: &mut Vec<Object>, code: &mut [Code]) -> Result<(), String> {
    let mut tails = false;
    loop {
        let mut aliases = identical(objects);
        if aliases.is_empty() && !tails {
            aliases = suffixes(objects);
            tails = true;
        }
        if aliases.is_empty() { return Ok(()); }
        objects.retain(|obj| !aliases.contains_key(&obj.id));
        let pointers = objects.iter_mut().flat_map(|o| &mut o.relocs).map(|(_, t, a)| (t, a));
        let addresses = code.iter_mut().flat_map(|b| &mut b.fixes).map(|r| (&mut r.target, &mut r.addend));
        for (target, addend) in pointers.chain(addresses) {
            let Target::Data(id) = target else { continue };
            if let Some(&(parent, offset)) = aliases.get(id) {
                *id = parent;
                *addend = addend.checked_add(offset).ok_or("data relocation addend overflow")?;
            }
        }
    }
}

impl Linker {
    pub(super) fn object(&mut self, u: &Unit, id: u32, obj: MaterializedData, refs: Vec<u32>) -> Result<Object, String> {
        let align = obj.align as usize;
        if !align.is_power_of_two() || align > 16384 { return Err(format!("unsupported alignment {align}")); }
        let kind = if obj.writable {
            // Includes promoted mutable storage and interior mutability.
            Kind::Writable
        } else if matches!(u.syms.kind(id), Some(SymKind::Data(_))) {
            let addr = u.syms.addr(relax_backend::rir::Sym::new(id));
            if matches!(u.syms.kind_at(addr), DataKind::Bytes) { Kind::Literal } else { Kind::Constant }
        } else {
            Kind::Static
        };
        let mut relocs = Vec::new();
        for (reloc, child) in obj.relocs.iter().zip(refs) {
            relocs.push((reloc.offset, self.symbol(u, child)?, reloc.addend));
        }
        relocs.sort_unstable();
        Ok(Object { id, kind, align, bytes: obj.bytes, relocs })
    }

    pub(super) fn place_data(&mut self, objects: Vec<Object>) {
        for obj in objects {
            let (section, location): (_, fn(usize) -> Location) = if obj.kind == Kind::Writable {
                (&mut self.data, Location::Data)
            } else if obj.relocs.is_empty() && obj.align <= 16 {
                (&mut self.constants, Location::Constant)
            } else {
                (&mut self.data_const, Location::DataConst)
            };
            let at = section.len().next_multiple_of(obj.align);
            section.resize(at, 0);
            section.extend_from_slice(&obj.bytes);
            self.locations.insert(Target::Data(obj.id), location(at));
            for (off, target, addend) in obj.relocs {
                self.rebases.push((location(at + off as usize), target, addend));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn literal(id: u32, bytes: &[u8]) -> Object {
        Object { id, bytes: bytes.to_vec(), kind: Kind::Literal, align: 1, relocs: Vec::new() }
    }

    #[test]
    fn only_pure_byte_literals_share_tails() {
        let mut objects = vec![literal(1, b"r"), literal(2, b"bar"), literal(3, b"foobar"),
            literal(4, b"bar"), literal(5, b"ar"), literal(6, b"oobar")];
        objects[4].align = 2;
        objects[5].kind = Kind::Constant;
        let mut code = [Code { target: Target::Function(0), bytes: vec![0; 24], align: 4,
            fixes: (1..=6).map(|id| super::super::Fixup {
                at: (id as usize - 1) * 4, kind: relax_backend::rir::RelocKind::A64AddLo12,
                target: Target::Data(id), addend: 1,
            }).collect() }];
        dedup(&mut objects, &mut code).unwrap();
        let refs: Vec<_> = code[0].fixes.iter().map(|r| (r.target, r.addend)).collect();
        assert_eq!(refs, [(3, 6), (3, 4), (3, 1), (3, 4), (5, 1), (6, 1)].map(|(i, n)| (Target::Data(i), n)));
        assert_eq!(objects.len(), 3);
    }

    #[test]
    fn canonical_rebases_and_strongest_alignment_survive() {
        let pointer = |id, child, addend| Object {
            id, kind: Kind::Constant, align: 8, bytes: vec![0; 8],
            relocs: vec![(0, Target::Data(child), addend)],
        };
        let mut objects = vec![pointer(1, 5, 0), pointer(2, 6, 0), pointer(3, 5, 1),
            pointer(4, 7, 0), literal(5, b"abc"), literal(6, b"abc"), literal(7, b"xyz")];
        objects[5].align = 64;
        let mut linker = Linker::default();
        dedup(&mut objects, &mut []).unwrap();
        assert_eq!(objects.iter().map(|o| o.id).collect::<Vec<_>>(), [1, 3, 4, 5, 7]);
        linker.place_data(objects);
        assert_eq!(linker.rebases.len(), 3);
        assert_eq!(linker.locations[&Target::Data(5)], Location::DataConst(64));
    }

    #[test]
    fn distinct_statics_and_mutable_storage_keep_their_own_addresses() {
        let mut objects: Vec<_> = (0..5).map(|i| literal(i, &[0])).collect();
        objects[1].kind = Kind::Static;
        objects[2].kind = Kind::Static;
        objects[3].kind = Kind::Writable;
        objects[4].kind = Kind::Writable;
        let mut linker = Linker::default();
        dedup(&mut objects, &mut []).unwrap();
        linker.place_data(objects);
        assert_eq!(linker.data, [0; 2]);
        assert_eq!(linker.constants, [0; 3]);
    }
}
