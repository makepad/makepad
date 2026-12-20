//! Shared across the shader, web, Splash and widget integration tests.
//! Inspect the emitted binary independently of the reader, including nested
//! buffer layouts. Neither result ids nor the order of declarations are ABI.
use super::makepad_shader::{
    shader_ir::{FuncId, IrModule, IrStage},
    shader_ir_spirv::{ir_to_spirv_with, reemit_spirv},
    shader_ir_wgsl::ir_to_wgsl,
    spirv::*,
    spirv_read::{ir_check, spirv_to_ir, SpirvModule},
};
use std::collections::{HashMap, HashSet};

pub fn instructions(words: &[u32]) -> impl Iterator<Item = (u32, &[u32])> {
    let mut body = &words[5..];
    std::iter::from_fn(move || {
        let header = *body.first()?;
        let count = (header >> 16) as usize;
        assert!(count != 0 && count <= body.len());
        let (inst, rest) = body.split_at(count);
        body = rest;
        Some((header & 0xffff, &inst[1..]))
    })
}

fn append_decorations(record: &mut Vec<u32>, decorations: &mut HashMap<u32, Vec<Vec<u32>>>, id: u32) {
    let mut list = decorations.remove(&id).unwrap_or_default();
    list.sort();
    record.push(list.len() as u32);
    for d in list {
        record.push(d.len() as u32);
        record.extend(d);
    }
}

pub fn interface(words: &[u32]) -> Vec<Vec<u32>> {
    let mut records = Vec::new();
    let mut listed = HashSet::new();
    let mut decorations = HashMap::<u32, Vec<Vec<u32>>>::new();
    let mut shapes = HashMap::<u32, Vec<u32>>::new();
    let mut constants = HashMap::new();
    for (op, args) in instructions(words) {
        match op {
            OP_ENTRY_POINT => {
                let name_len = args[2..].iter().position(|w| w.to_le_bytes().contains(&0)).unwrap() + 1;
                let (name, vars) = args[2..].split_at(name_len);
                records.push([&[op, args[0]][..], name].concat());
                listed.extend(vars.iter().copied());
            }
            OP_CAPABILITY | OP_EXTENSION | OP_EXECUTION_MODE | OP_MEMORY_MODEL => {
                let operands = if op == OP_EXECUTION_MODE { &args[1..] } else { args };
                records.push([&[op][..], operands].concat());
            }
            OP_DECORATE | OP_MEMBER_DECORATE => {
                decorations.entry(args[0]).or_default().push([&[op][..], &args[1..]].concat());
            }
            OP_CONSTANT => { constants.insert(args[1], args[2]); }
            OP_TYPE_BOOL..=OP_TYPE_STRUCT | OP_TYPE_POINTER | OP_TYPE_COOPERATIVE_MATRIX_KHR => {
                let id = args[0];
                let mut shape = vec![op];
                append_decorations(&mut shape, &mut decorations, id);
                // Split literal operands from references to earlier types.
                let refs = match op {
                    OP_TYPE_POINTER => {
                        shape.push(args[1]);
                        &args[2..]
                    }
                    OP_TYPE_ARRAY | OP_TYPE_COOPERATIVE_MATRIX_KHR => {
                        shape.extend(args[2..].iter().map(|id| constants[id]));
                        &args[1..2]
                    }
                    OP_TYPE_IMAGE | OP_TYPE_MATRIX | OP_TYPE_VECTOR => {
                        shape.extend_from_slice(&args[2..]);
                        &args[1..2]
                    }
                    OP_TYPE_STRUCT | OP_TYPE_RUNTIME_ARRAY | OP_TYPE_SAMPLED_IMAGE => &args[1..],
                    _ => {
                        shape.extend_from_slice(&args[1..]);
                        &[][..]
                    }
                };
                for child in refs {
                    let sub = &shapes[child];
                    shape.push(sub.len() as u32);
                    shape.extend_from_slice(sub);
                }
                shapes.insert(id, shape);
            }
            // Phi elimination and SSA temporaries can add function locals.
            OP_VARIABLE if args[2] != SC_FUNCTION => {
                let mut var = vec![op, args[2], u32::from(listed.remove(&args[1]))];
                append_decorations(&mut var, &mut decorations, args[1]);
                var.extend_from_slice(&shapes[&args[0]]);
                records.push(var);
            }
            _ => {}
        }
    }
    assert!(listed.is_empty(), "unresolved entry interface {listed:?}");
    records.sort();
    records
}

fn read(words: &[u32]) -> SpirvModule {
    let module = spirv_to_ir(words).unwrap();
    ir_check(&module.ir).unwrap();
    assert_eq!(module.entries.len(), 1);
    module
}

pub fn reemit(read: &SpirvModule, xr: bool, flags: u32) -> Vec<u32> {
    reemit_spirv(read, 0, xr, flags).unwrap()
}

pub fn verify_words(s1: &[u32], xr: bool, flags: u32) -> (SpirvModule, Vec<u32>) {
    let r2 = read(s1);
    let s2 = reemit(&r2, xr, flags);
    let r3 = read(&s2);
    let s3 = reemit(&r3, xr, flags);
    assert_eq!(s3, s2, "first differing SPIR-V word {:?}",
        s3.iter().zip(&s2).position(|(a, b)| a != b));
    assert_eq!(interface(s1), interface(&s2));
    if r2.entries[0].stage != IrStage::Compute {
        assert_eq!(
            ir_to_wgsl(&r2.ir, &[r2.entries[0].func], xr),
            ir_to_wgsl(&r3.ir, &[r3.entries[0].func], xr),
        );
    }
    (r2, s2)
}

pub fn roundtrip_words(words: &[u32], xr: bool, flags: u32) -> SpirvModule {
    verify_words(words, xr, flags).0
}

pub fn roundtrip(m: &IrModule, e: FuncId, xr: bool, flags: u32) -> SpirvModule {
    roundtrip_words(&ir_to_spirv_with(m, e, xr, flags).unwrap(), xr, flags)
}
