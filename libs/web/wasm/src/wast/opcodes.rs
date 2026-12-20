//! Instruction mnemonics, their binary opcodes and the immediates they take.

use std::collections::HashMap;
use std::sync::OnceLock;

/// The immediate operands an instruction reads after its mnemonic.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Imm {
    None, Block, Else, End, Label, BrTable, Func, CallIndirect, Local, Global, Tag,
    /// Optional table index (default 0).
    Table, TableCopy, TableInit, Elem,
    /// Optional memory index (default 0).
    Mem, MemCopy, MemInit, Data,
    /// Optional memory index and a memarg with this natural alignment (log2).
    MemArg(u32),
    /// A memarg followed by a lane index.
    MemArgLane(u32),
    I32, I64, F32, F64, V128, Shuffle, Lane, Select, RefNull, Type,
    Field, ArrayFixed, ArrayData, ArrayElem, ArrayCopy, Cast, BrCast,
}

/// Opcode prefix: none, 0xfb (GC), 0xfc (misc) or 0xfd (vector).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Op { pub prefix: u8, pub code: u32, pub imm: Imm, pub feature: Option<&'static str> }

impl Op {
    pub fn encode(&self, out: &mut Vec<u8>) {
        if self.prefix == 0 { out.push(self.code as u8); }
        else { out.push(self.prefix); super::num::uleb(out, u64::from(self.code)); }
    }
}

use Imm::*;

const BASE: &[(&str, u8, Imm)] = &[
    ("unreachable", 0x00, None), ("nop", 0x01, None), ("block", 0x02, Block), ("loop", 0x03, Block),
    ("if", 0x04, Block), ("else", 0x05, Else), ("end", 0x0b, End), ("br", 0x0c, Label),
    ("br_if", 0x0d, Label), ("br_table", 0x0e, BrTable), ("return", 0x0f, None), ("call", 0x10, Func),
    ("call_indirect", 0x11, CallIndirect), ("drop", 0x1a, None), ("select", 0x1b, Select),
    ("local.get", 0x20, Local), ("local.set", 0x21, Local), ("local.tee", 0x22, Local),
    ("global.get", 0x23, Global), ("global.set", 0x24, Global), ("table.get", 0x25, Table),
    ("table.set", 0x26, Table),
    ("memory.size", 0x3f, Mem),
    ("memory.grow", 0x40, Mem), ("i32.const", 0x41, I32), ("i64.const", 0x42, I64),
    ("f32.const", 0x43, F32), ("f64.const", 0x44, F64),
    ("ref.null", 0xd0, RefNull), ("ref.is_null", 0xd1, None), ("ref.func", 0xd2, Func),
];

/// Instructions from post-2.0 proposals the encoder supports: (name, opcode, imm, feature).
const EXTRA: &[(&str, u8, Imm, &str)] = &[
    ("throw", 0x08, Tag, "exceptions"), ("throw_ref", 0x0a, None, "exceptions"), ("try_table", 0x1f, Block, "exceptions"),
    ("return_call", 0x12, Func, "tail-call"), ("return_call_indirect", 0x13, CallIndirect, "tail-call"),
    ("call_ref", 0x14, Type, "function-references"), ("return_call_ref", 0x15, Type, "tail-call"),
    ("ref.eq", 0xd3, None, "gc"), ("ref.as_non_null", 0xd4, None, "function-references"),
    ("br_on_null", 0xd5, Label, "function-references"), ("br_on_non_null", 0xd6, Label, "function-references"),
];

/// Opcodes 0x28..=0x3e in order. The validator supplies the natural alignments.
const MEMORY: &[&str] = &[
    "i32.load", "i64.load", "f32.load", "f64.load",
    "i32.load8_s", "i32.load8_u", "i32.load16_s", "i32.load16_u",
    "i64.load8_s", "i64.load8_u", "i64.load16_s", "i64.load16_u", "i64.load32_s", "i64.load32_u",
    "i32.store", "i64.store", "f32.store", "f64.store",
    "i32.store8", "i32.store16", "i64.store8", "i64.store16", "i64.store32",
];

/// Opcodes 0x45..=0xc4 in order.
const NUMERIC: &[&str] = &[
    "i32.eqz", "i32.eq", "i32.ne", "i32.lt_s", "i32.lt_u", "i32.gt_s", "i32.gt_u", "i32.le_s", "i32.le_u",
    "i32.ge_s", "i32.ge_u", "i64.eqz", "i64.eq", "i64.ne", "i64.lt_s", "i64.lt_u", "i64.gt_s", "i64.gt_u",
    "i64.le_s", "i64.le_u", "i64.ge_s", "i64.ge_u", "f32.eq", "f32.ne", "f32.lt", "f32.gt", "f32.le",
    "f32.ge", "f64.eq", "f64.ne", "f64.lt", "f64.gt", "f64.le", "f64.ge", "i32.clz", "i32.ctz",
    "i32.popcnt", "i32.add", "i32.sub", "i32.mul", "i32.div_s", "i32.div_u", "i32.rem_s", "i32.rem_u",
    "i32.and", "i32.or", "i32.xor", "i32.shl", "i32.shr_s", "i32.shr_u", "i32.rotl", "i32.rotr",
    "i64.clz", "i64.ctz", "i64.popcnt", "i64.add", "i64.sub", "i64.mul", "i64.div_s", "i64.div_u",
    "i64.rem_s", "i64.rem_u", "i64.and", "i64.or", "i64.xor", "i64.shl", "i64.shr_s", "i64.shr_u",
    "i64.rotl", "i64.rotr", "f32.abs", "f32.neg", "f32.ceil", "f32.floor", "f32.trunc", "f32.nearest",
    "f32.sqrt", "f32.add", "f32.sub", "f32.mul", "f32.div", "f32.min", "f32.max", "f32.copysign",
    "f64.abs", "f64.neg", "f64.ceil", "f64.floor", "f64.trunc", "f64.nearest", "f64.sqrt", "f64.add",
    "f64.sub", "f64.mul", "f64.div", "f64.min", "f64.max", "f64.copysign", "i32.wrap_i64",
    "i32.trunc_f32_s", "i32.trunc_f32_u", "i32.trunc_f64_s", "i32.trunc_f64_u", "i64.extend_i32_s",
    "i64.extend_i32_u", "i64.trunc_f32_s", "i64.trunc_f32_u", "i64.trunc_f64_s", "i64.trunc_f64_u",
    "f32.convert_i32_s", "f32.convert_i32_u", "f32.convert_i64_s", "f32.convert_i64_u", "f32.demote_f64",
    "f64.convert_i32_s", "f64.convert_i32_u", "f64.convert_i64_s", "f64.convert_i64_u", "f64.promote_f32",
    "i32.reinterpret_f32", "i64.reinterpret_f64", "f32.reinterpret_i32", "f64.reinterpret_i64",
    "i32.extend8_s", "i32.extend16_s", "i64.extend8_s", "i64.extend16_s", "i64.extend32_s",
];

/// 0xfb-prefixed instructions. Nullable tests and casts use the next opcode.
const GC: &[(&str, u32, Imm)] = &[
    ("struct.new", 0, Type), ("struct.new_default", 1, Type), ("struct.get", 2, Field),
    ("struct.get_s", 3, Field), ("struct.get_u", 4, Field), ("struct.set", 5, Field),
    ("array.new", 6, Type), ("array.new_default", 7, Type), ("array.new_fixed", 8, ArrayFixed),
    ("array.new_data", 9, ArrayData), ("array.new_elem", 10, ArrayElem), ("array.get", 11, Type),
    ("array.get_s", 12, Type), ("array.get_u", 13, Type), ("array.set", 14, Type),
    ("array.len", 15, None), ("array.fill", 16, Type), ("array.copy", 17, ArrayCopy),
    ("array.init_data", 18, ArrayData), ("array.init_elem", 19, ArrayElem),
    ("ref.test", 20, Cast), ("ref.cast", 22, Cast), ("br_on_cast", 24, BrCast),
    ("br_on_cast_fail", 25, BrCast), ("any.convert_extern", 26, None), ("extern.convert_any", 27, None),
    ("ref.i31", 28, None), ("i31.get_s", 29, None), ("i31.get_u", 30, None),
];

/// 0xfc-prefixed instructions in opcode order.
const MISC: &[(&str, Imm)] = &[
    ("i32.trunc_sat_f32_s", None), ("i32.trunc_sat_f32_u", None), ("i32.trunc_sat_f64_s", None),
    ("i32.trunc_sat_f64_u", None), ("i64.trunc_sat_f32_s", None), ("i64.trunc_sat_f32_u", None),
    ("i64.trunc_sat_f64_s", None), ("i64.trunc_sat_f64_u", None), ("memory.init", MemInit),
    ("data.drop", Data), ("memory.copy", MemCopy), ("memory.fill", Mem), ("table.init", TableInit),
    ("elem.drop", Elem), ("table.copy", TableCopy), ("table.grow", Table), ("table.size", Table),
    ("table.fill", Table),
];

/// 0xfd-prefixed instructions: (opcode, name). Immediates follow from the opcode.
const VECTOR: &[(u16, &str)] = &[
    (0, "v128.load"), (1, "v128.load8x8_s"), (2, "v128.load8x8_u"), (3, "v128.load16x4_s"),
    (4, "v128.load16x4_u"), (5, "v128.load32x2_s"), (6, "v128.load32x2_u"), (7, "v128.load8_splat"),
    (8, "v128.load16_splat"), (9, "v128.load32_splat"), (10, "v128.load64_splat"), (11, "v128.store"),
    (12, "v128.const"), (13, "i8x16.shuffle"), (14, "i8x16.swizzle"), (15, "i8x16.splat"),
    (16, "i16x8.splat"), (17, "i32x4.splat"), (18, "i64x2.splat"), (19, "f32x4.splat"), (20, "f64x2.splat"),
    (21, "i8x16.extract_lane_s"), (22, "i8x16.extract_lane_u"), (23, "i8x16.replace_lane"),
    (24, "i16x8.extract_lane_s"), (25, "i16x8.extract_lane_u"), (26, "i16x8.replace_lane"),
    (27, "i32x4.extract_lane"), (28, "i32x4.replace_lane"), (29, "i64x2.extract_lane"),
    (30, "i64x2.replace_lane"), (31, "f32x4.extract_lane"), (32, "f32x4.replace_lane"),
    (33, "f64x2.extract_lane"), (34, "f64x2.replace_lane"),
    (35, "i8x16.eq"), (36, "i8x16.ne"), (37, "i8x16.lt_s"), (38, "i8x16.lt_u"), (39, "i8x16.gt_s"),
    (40, "i8x16.gt_u"), (41, "i8x16.le_s"), (42, "i8x16.le_u"), (43, "i8x16.ge_s"), (44, "i8x16.ge_u"),
    (45, "i16x8.eq"), (46, "i16x8.ne"), (47, "i16x8.lt_s"), (48, "i16x8.lt_u"), (49, "i16x8.gt_s"),
    (50, "i16x8.gt_u"), (51, "i16x8.le_s"), (52, "i16x8.le_u"), (53, "i16x8.ge_s"), (54, "i16x8.ge_u"),
    (55, "i32x4.eq"), (56, "i32x4.ne"), (57, "i32x4.lt_s"), (58, "i32x4.lt_u"), (59, "i32x4.gt_s"),
    (60, "i32x4.gt_u"), (61, "i32x4.le_s"), (62, "i32x4.le_u"), (63, "i32x4.ge_s"), (64, "i32x4.ge_u"),
    (65, "f32x4.eq"), (66, "f32x4.ne"), (67, "f32x4.lt"), (68, "f32x4.gt"), (69, "f32x4.le"), (70, "f32x4.ge"),
    (71, "f64x2.eq"), (72, "f64x2.ne"), (73, "f64x2.lt"), (74, "f64x2.gt"), (75, "f64x2.le"), (76, "f64x2.ge"),
    (77, "v128.not"), (78, "v128.and"), (79, "v128.andnot"), (80, "v128.or"), (81, "v128.xor"),
    (82, "v128.bitselect"), (83, "v128.any_true"), (84, "v128.load8_lane"), (85, "v128.load16_lane"),
    (86, "v128.load32_lane"), (87, "v128.load64_lane"), (88, "v128.store8_lane"), (89, "v128.store16_lane"),
    (90, "v128.store32_lane"), (91, "v128.store64_lane"), (92, "v128.load32_zero"), (93, "v128.load64_zero"),
    (94, "f32x4.demote_f64x2_zero"), (95, "f64x2.promote_low_f32x4"), (96, "i8x16.abs"), (97, "i8x16.neg"),
    (98, "i8x16.popcnt"), (99, "i8x16.all_true"), (100, "i8x16.bitmask"), (101, "i8x16.narrow_i16x8_s"),
    (102, "i8x16.narrow_i16x8_u"), (103, "f32x4.ceil"), (104, "f32x4.floor"), (105, "f32x4.trunc"),
    (106, "f32x4.nearest"), (107, "i8x16.shl"), (108, "i8x16.shr_s"), (109, "i8x16.shr_u"),
    (110, "i8x16.add"), (111, "i8x16.add_sat_s"), (112, "i8x16.add_sat_u"), (113, "i8x16.sub"),
    (114, "i8x16.sub_sat_s"), (115, "i8x16.sub_sat_u"), (116, "f64x2.ceil"), (117, "f64x2.floor"),
    (118, "i8x16.min_s"), (119, "i8x16.min_u"), (120, "i8x16.max_s"), (121, "i8x16.max_u"),
    (122, "f64x2.trunc"), (123, "i8x16.avgr_u"), (124, "i16x8.extadd_pairwise_i8x16_s"),
    (125, "i16x8.extadd_pairwise_i8x16_u"), (126, "i32x4.extadd_pairwise_i16x8_s"),
    (127, "i32x4.extadd_pairwise_i16x8_u"), (128, "i16x8.abs"), (129, "i16x8.neg"),
    (130, "i16x8.q15mulr_sat_s"), (131, "i16x8.all_true"), (132, "i16x8.bitmask"),
    (133, "i16x8.narrow_i32x4_s"), (134, "i16x8.narrow_i32x4_u"), (135, "i16x8.extend_low_i8x16_s"),
    (136, "i16x8.extend_high_i8x16_s"), (137, "i16x8.extend_low_i8x16_u"), (138, "i16x8.extend_high_i8x16_u"),
    (139, "i16x8.shl"), (140, "i16x8.shr_s"), (141, "i16x8.shr_u"), (142, "i16x8.add"),
    (143, "i16x8.add_sat_s"), (144, "i16x8.add_sat_u"), (145, "i16x8.sub"), (146, "i16x8.sub_sat_s"),
    (147, "i16x8.sub_sat_u"), (148, "f64x2.nearest"), (149, "i16x8.mul"), (150, "i16x8.min_s"),
    (151, "i16x8.min_u"), (152, "i16x8.max_s"), (153, "i16x8.max_u"), (155, "i16x8.avgr_u"),
    (156, "i16x8.extmul_low_i8x16_s"), (157, "i16x8.extmul_high_i8x16_s"), (158, "i16x8.extmul_low_i8x16_u"),
    (159, "i16x8.extmul_high_i8x16_u"), (160, "i32x4.abs"), (161, "i32x4.neg"), (163, "i32x4.all_true"),
    (164, "i32x4.bitmask"), (167, "i32x4.extend_low_i16x8_s"), (168, "i32x4.extend_high_i16x8_s"),
    (169, "i32x4.extend_low_i16x8_u"), (170, "i32x4.extend_high_i16x8_u"), (171, "i32x4.shl"),
    (172, "i32x4.shr_s"), (173, "i32x4.shr_u"), (174, "i32x4.add"), (177, "i32x4.sub"), (181, "i32x4.mul"),
    (182, "i32x4.min_s"), (183, "i32x4.min_u"), (184, "i32x4.max_s"), (185, "i32x4.max_u"),
    (186, "i32x4.dot_i16x8_s"), (188, "i32x4.extmul_low_i16x8_s"), (189, "i32x4.extmul_high_i16x8_s"),
    (190, "i32x4.extmul_low_i16x8_u"), (191, "i32x4.extmul_high_i16x8_u"), (192, "i64x2.abs"),
    (193, "i64x2.neg"), (195, "i64x2.all_true"), (196, "i64x2.bitmask"), (199, "i64x2.extend_low_i32x4_s"),
    (200, "i64x2.extend_high_i32x4_s"), (201, "i64x2.extend_low_i32x4_u"), (202, "i64x2.extend_high_i32x4_u"),
    (203, "i64x2.shl"), (204, "i64x2.shr_s"), (205, "i64x2.shr_u"), (206, "i64x2.add"), (209, "i64x2.sub"),
    (213, "i64x2.mul"), (214, "i64x2.eq"), (215, "i64x2.ne"), (216, "i64x2.lt_s"), (217, "i64x2.gt_s"),
    (218, "i64x2.le_s"), (219, "i64x2.ge_s"), (220, "i64x2.extmul_low_i32x4_s"),
    (221, "i64x2.extmul_high_i32x4_s"), (222, "i64x2.extmul_low_i32x4_u"), (223, "i64x2.extmul_high_i32x4_u"),
    (224, "f32x4.abs"), (225, "f32x4.neg"), (227, "f32x4.sqrt"), (228, "f32x4.add"), (229, "f32x4.sub"),
    (230, "f32x4.mul"), (231, "f32x4.div"), (232, "f32x4.min"), (233, "f32x4.max"), (234, "f32x4.pmin"),
    (235, "f32x4.pmax"), (236, "f64x2.abs"), (237, "f64x2.neg"), (239, "f64x2.sqrt"), (240, "f64x2.add"),
    (241, "f64x2.sub"), (242, "f64x2.mul"), (243, "f64x2.div"), (244, "f64x2.min"), (245, "f64x2.max"),
    (246, "f64x2.pmin"), (247, "f64x2.pmax"), (248, "i32x4.trunc_sat_f32x4_s"), (249, "i32x4.trunc_sat_f32x4_u"),
    (250, "f32x4.convert_i32x4_s"), (251, "f32x4.convert_i32x4_u"), (252, "i32x4.trunc_sat_f64x2_s_zero"),
    (253, "i32x4.trunc_sat_f64x2_u_zero"), (254, "f64x2.convert_low_i32x4_s"), (255, "f64x2.convert_low_i32x4_u"),
    // Relaxed SIMD.
    (0x100, "i8x16.relaxed_swizzle"), (0x101, "i32x4.relaxed_trunc_f32x4_s"),
    (0x102, "i32x4.relaxed_trunc_f32x4_u"), (0x103, "i32x4.relaxed_trunc_f64x2_s_zero"),
    (0x104, "i32x4.relaxed_trunc_f64x2_u_zero"), (0x105, "f32x4.relaxed_madd"), (0x106, "f32x4.relaxed_nmadd"),
    (0x107, "f64x2.relaxed_madd"), (0x108, "f64x2.relaxed_nmadd"), (0x109, "i8x16.relaxed_laneselect"),
    (0x10a, "i16x8.relaxed_laneselect"), (0x10b, "i32x4.relaxed_laneselect"), (0x10c, "i64x2.relaxed_laneselect"),
    (0x10d, "f32x4.relaxed_min"), (0x10e, "f32x4.relaxed_max"), (0x10f, "f64x2.relaxed_min"),
    (0x110, "f64x2.relaxed_max"), (0x111, "i16x8.relaxed_q15mulr_s"), (0x112, "i16x8.relaxed_dot_i8x16_i7x16_s"),
    (0x113, "i32x4.relaxed_dot_i8x16_i7x16_add_s"),
];

fn vector_imm(code: u16) -> Imm {
    match (crate::simd::alignment(code), crate::simd::lane_count(code)) {
        (Some(align), Some(_)) => MemArgLane(align),
        (Some(align), _) => MemArg(align),
        (_, Some(_)) => Lane,
        _ if code == 12 => V128,
        _ if code == 13 => Shuffle,
        _ => None,
    }
}

fn table() -> &'static HashMap<&'static str, Op> {
    static TABLE: OnceLock<HashMap<&'static str, Op>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut t = HashMap::new();
        for &(name, code, imm) in BASE {
            t.insert(name, Op { prefix: 0, code: u32::from(code), imm, feature: Option::None });
        }
        for &(name, code, imm, feature) in EXTRA {
            t.insert(name, Op { prefix: 0, code: u32::from(code), imm, feature: Some(feature) });
        }
        for (code, &name) in (0x28..).zip(MEMORY) {
            let imm = MemArg(crate::validate::memory_type(code).1);
            t.insert(name, Op { prefix: 0, code: u32::from(code), imm, feature: Option::None });
        }
        for (i, &name) in NUMERIC.iter().enumerate() {
            t.insert(name, Op { prefix: 0, code: 0x45 + i as u32, imm: None, feature: Option::None });
        }
        for &(name, code, imm) in GC {
            t.insert(name, Op { prefix: 0xfb, code, imm, feature: Some("gc") });
        }
        for (i, &(name, imm)) in MISC.iter().enumerate() {
            t.insert(name, Op { prefix: 0xfc, code: i as u32, imm, feature: Option::None });
        }
        for &(code, name) in VECTOR {
            let feature = (code >= 0x100).then_some("relaxed-simd");
            t.insert(name, Op { prefix: 0xfd, code: u32::from(code), imm: vector_imm(code), feature });
        }
        t
    })
}

pub fn lookup(name: &str) -> Option<Op> { table().get(name).copied() }

/// Known instructions of proposals the encoder does not implement (legacy exceptions, threads,
/// stack switching). Their use is reported as unsupported, never as a malformed module.
pub fn unsupported_proposal(name: &str) -> Option<&'static str> {
    const EH: &[&str] = &["try", "rethrow", "delegate"];
    if EH.contains(&name) { return Some("exceptions"); }
    if name.contains(".atomic.") || name.starts_with("memory.atomic") || name == "atomic.fence" {
        return Some("threads");
    }
    if ["cont.new", "cont.bind", "suspend", "resume", "resume_throw", "switch"].contains(&name) {
        return Some("stack-switching");
    }
    Option::None
}
