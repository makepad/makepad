//! The section-level tools of `cargo makepad wasm`: custom section
//! stripping, function splitting into a primary and a secondary module, and
//! data segment splitting. Modules are read with stitch's decoder (as the
//! optimiser reads them); sections and bodies that pass through unchanged
//! are copied byte for byte.

use crate::opt::encode;
use crate::opt::ir::*;
use crate::opt::remap::{Remap, GONE};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct WasmParseError;

/// The module decoded by stitch's decoder, with where its parts sit.
fn decode_module(buf: &[u8]) -> Result<(Module, Layout), WasmParseError> {
    Module::decode_with_layout(buf, Features::default()).map_err(|_| WasmParseError)
}

#[derive(Clone, Debug)]
pub struct WasmSection {
    pub type_id: u8,
    pub start: usize,
    pub end: usize,
    pub payload_start: usize,
    pub name: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WasmSectionSummary {
    pub total_bytes: usize,
    pub counts: BTreeMap<String, usize>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WasmSizeReport {
    pub original_bytes: usize,
    pub stripped_bytes: usize,
    pub optimized_bytes: usize,
    pub debug_sections: WasmSectionSummary,
    pub custom_sections: WasmSectionSummary,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WasmDataSplitResult {
    pub primary_wasm: Vec<u8>,
    pub split_data: Vec<u8>,
    pub segment_count: usize,
}

fn read_wasm_sections(buf: &[u8]) -> Result<Vec<WasmSection>, WasmParseError> {
    let (_, layout) = decode_module(buf)?;
    Ok(sections_of(&layout))
}

fn sections_of(layout: &Layout) -> Vec<WasmSection> {
    layout
        .sections
        .iter()
        .map(|section| WasmSection {
            type_id: section.id,
            start: section.bytes.start,
            end: section.bytes.end,
            payload_start: section.payload.start,
            name: section.name.clone(),
        })
        .collect()
}

fn is_debug_section(section: &WasmSection) -> bool {
    section.type_id == 0 && section.name.starts_with(".debug")
}

fn is_custom_section(section: &WasmSection) -> bool {
    section.type_id == 0
}

fn summarize_sections<F>(sections: &[WasmSection], filter: F) -> WasmSectionSummary
where
    F: Fn(&WasmSection) -> bool,
{
    let mut summary = WasmSectionSummary::default();
    for section in sections.iter().filter(|section| filter(section)) {
        summary.total_bytes += section.end - section.start;
        let key = if section.name.is_empty() {
            format!("section-{}", section.type_id)
        } else {
            section.name.clone()
        };
        *summary.counts.entry(key).or_insert(0) += 1;
    }
    summary
}

fn rewrite_wasm<F>(buf: &[u8], keep_section: F) -> Result<Vec<u8>, WasmParseError>
where
    F: Fn(&WasmSection) -> bool,
{
    let sections = read_wasm_sections(buf)?;
    let mut rewritten = Vec::with_capacity(buf.len());
    rewritten.extend_from_slice(&buf[..8]);
    for section in &sections {
        if keep_section(section) {
            rewritten.extend_from_slice(&buf[section.start..section.end]);
        }
    }
    Ok(rewritten)
}

fn rewrite_data_sections(
    buf: &[u8],
    layout: &Layout,
    count: u32,
    replacement_payload: &[u8],
) -> Vec<u8> {
    let mut rewritten = Vec::with_capacity(buf.len());
    rewritten.extend_from_slice(&buf[..8]);

    let data_count = encode_var_u32(count);
    for section in &layout.sections {
        if matches!(section.id, 11 | 12) {
            let payload = if section.id == 11 { replacement_payload } else { &data_count };
            rewritten.push(section.id);
            rewritten.extend_from_slice(&encode_var_u32(payload.len() as u32));
            rewritten.extend_from_slice(payload);
        } else {
            rewritten.extend_from_slice(&buf[section.bytes.clone()]);
        }
    }

    rewritten
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum WasmDataSegmentKind {
    Active { memory_index: u32, offset: u32 },
    Passive,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct WasmDataSegment {
    kind: WasmDataSegmentKind,
    bytes: Vec<u8>,
}

const SPLIT_DATA_VERSION_V2: u32 = 2;

fn encode_var_u32(mut value: u32) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut byte = (value & 0x7f) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if value == 0 {
            break;
        }
    }
    out
}

fn encode_var_i32(mut value: i32) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let byte = (value as u8) & 0x7f;
        value >>= 7;
        let done = (value == 0 && (byte & 0x40) == 0) || (value == -1 && (byte & 0x40) != 0);
        if done {
            out.push(byte);
            break;
        } else {
            out.push(byte | 0x80);
        }
    }
    out
}

fn encode_const_i32_expr(offset: u32) -> Vec<u8> {
    let mut out = vec![0x41];
    out.extend_from_slice(&encode_var_i32(offset as i32));
    out.push(0x0b);
    out
}

/// The data segments, every active one at a non-negative constant offset.
fn data_segments(module: &Module) -> Result<Vec<WasmDataSegment>, WasmParseError> {
    module
        .datas
        .iter()
        .map(|data| {
            let kind = match &data.mode {
                DataMode::Passive => WasmDataSegmentKind::Passive,
                DataMode::Active { memory, offset } => match offset.as_slice() {
                    [Instr::I32Const(at), Instr::End] if *at >= 0 => WasmDataSegmentKind::Active {
                        memory_index: *memory,
                        offset: *at as u32,
                    },
                    _ => return Err(WasmParseError),
                },
            };
            Ok(WasmDataSegment {
                kind,
                bytes: data.bytes.clone(),
            })
        })
        .collect()
}

fn encode_split_data(segments: &[WasmDataSegment]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"MPDS");
    out.extend_from_slice(&SPLIT_DATA_VERSION_V2.to_le_bytes());
    out.extend_from_slice(&(segments.len() as u32).to_le_bytes());
    for segment in segments {
        match segment.kind {
            WasmDataSegmentKind::Active {
                memory_index,
                offset,
            } => {
                out.push(0);
                out.extend_from_slice(&memory_index.to_le_bytes());
                out.extend_from_slice(&offset.to_le_bytes());
            }
            WasmDataSegmentKind::Passive => {
                out.push(1);
                out.extend_from_slice(&0u32.to_le_bytes());
                out.extend_from_slice(&0u32.to_le_bytes());
            }
        }
        out.extend_from_slice(&(segment.bytes.len() as u32).to_le_bytes());
        out.extend_from_slice(&segment.bytes);
    }
    out
}

fn encode_rewritten_data_section(segments: &[WasmDataSegment]) -> Result<Vec<u8>, WasmParseError> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&encode_var_u32(segments.len() as u32));

    for segment in segments {
        match segment.kind {
            WasmDataSegmentKind::Active {
                memory_index,
                offset,
            } => {
                if memory_index == 0 {
                    payload.push(0);
                } else {
                    payload.push(2);
                    payload.extend_from_slice(&encode_var_u32(memory_index));
                }
                payload.extend_from_slice(&encode_const_i32_expr(offset));
                payload.push(0);
            }
            WasmDataSegmentKind::Passive => {
                payload.push(1);
                payload.push(0);
            }
        }
    }

    Ok(payload)
}

pub fn wasm_size_report(buf: &[u8]) -> Result<WasmSizeReport, WasmParseError> {
    let sections = read_wasm_sections(buf)?;
    let stripped = rewrite_wasm(buf, |section| !is_debug_section(section))?;
    let optimized = rewrite_wasm(buf, |section| !is_custom_section(section))?;
    Ok(WasmSizeReport {
        original_bytes: buf.len(),
        stripped_bytes: stripped.len(),
        optimized_bytes: optimized.len(),
        debug_sections: summarize_sections(&sections, is_debug_section),
        custom_sections: summarize_sections(&sections, is_custom_section),
    })
}

pub fn wasm_strip_debug(buf: &[u8]) -> Result<Vec<u8>, WasmParseError> {
    rewrite_wasm(buf, |section| !is_debug_section(section))
}

pub fn wasm_strip_custom_sections(buf: &[u8]) -> Result<Vec<u8>, WasmParseError> {
    rewrite_wasm(buf, |section| !is_custom_section(section))
}

pub fn wasm_optimize_size(buf: &[u8]) -> Result<Vec<u8>, WasmParseError> {
    wasm_strip_custom_sections(buf)
}

// ---------------------------------------------------------------------------
// Function splitting: Binaryen-style module splitting
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct WasmLimits {
    has_max: bool,
    min: u32,
    max: u32,
}

impl WasmLimits {
    fn grow(&self, count: u32) -> Result<Self, WasmParseError> {
        let min = self.min.checked_add(count).ok_or(WasmParseError)?;
        Ok(Self {
            has_max: self.has_max,
            min,
            max: self.max.max(min),
        })
    }
}

#[derive(Clone, Debug)]
struct WasmImport {
    module: String,
    field: String,
    kind: u8,
    descriptor: Vec<u8>,
}

#[derive(Clone, Debug)]
struct WasmTableDef {
    reftype: u8,
    limits: WasmLimits,
}

#[derive(Clone, Debug)]
struct WasmMemoryDef {
    limits: WasmLimits,
}

#[derive(Clone, Debug)]
struct WasmGlobalDef {
    valtype: u8,
    mutable: u8,
}

#[derive(Clone, Debug)]
struct WasmExport {
    name: String,
    kind: u8,
    index: u32,
}

/// Byte range [start..end) in the original buffer for a function body entry
/// (includes the body_size prefix).
#[derive(Clone, Debug)]
struct WasmCodeBody {
    start: usize,
    end: usize,
}

#[derive(Clone, Debug)]
struct WasmModuleInfo {
    types: Vec<FuncType>,
    imports: Vec<WasmImport>,
    num_func_imports: u32,
    num_table_imports: u32,
    num_memory_imports: u32,
    num_global_imports: u32,
    funcs: Vec<Func>,
    tables: Vec<WasmTableDef>,
    memories: Vec<WasmMemoryDef>,
    globals: Vec<WasmGlobalDef>,
    exports: Vec<WasmExport>,
    code_bodies: Vec<WasmCodeBody>,
    /// The functions each defined function calls or references directly.
    direct_refs: Vec<BTreeSet<u32>>,
    referenced_functions: BTreeSet<u32>,
    startup_table: Option<u32>,
    start_func_index: Option<u32>,
    sections: Vec<WasmSection>,
}

fn encode_limits(limits: &WasmLimits) -> Vec<u8> {
    let mut out = Vec::new();
    if limits.has_max {
        out.push(1);
        out.extend_from_slice(&encode_var_u32(limits.min));
        out.extend_from_slice(&encode_var_u32(limits.max));
    } else {
        out.push(0);
        out.extend_from_slice(&encode_var_u32(limits.min));
    }
    out
}

fn encode_string(s: &str) -> Vec<u8> {
    let mut out = encode_var_u32(s.len() as u32);
    out.extend_from_slice(s.as_bytes());
    out
}

fn limits_of(limits: &Limits) -> WasmLimits {
    WasmLimits {
        has_max: limits.max.is_some(),
        min: limits.min,
        max: limits.max.unwrap_or(0),
    }
}

fn parse_wasm_module_info(buf: &[u8]) -> Result<WasmModuleInfo, WasmParseError> {
    let (module, layout) = decode_module(buf)?;
    let kind_byte = |kind: ExternKind| match kind {
        ExternKind::Func => 0,
        ExternKind::Table => 1,
        ExternKind::Memory => 2,
        ExternKind::Global => 3,
    };
    let imports = module
        .imports
        .iter()
        .map(|import| {
            let mut desc = Vec::new();
            encode::import_desc(&mut desc, &import.desc);
            WasmImport {
                module: import.module.clone(),
                field: import.name.clone(),
                kind: kind_byte(import_kind(&import.desc)),
                descriptor: desc[1..].to_vec(),
            }
        })
        .collect();
    // Functions an active element segment puts in a table.
    let mut referenced_functions = BTreeSet::new();
    // Both passive and active segments refer to primary function indices.
    for instr in module.globals.iter().flat_map(|g| &g.init) {
        if let Instr::RefFunc(index) = instr { referenced_functions.insert(*index); }
    }
    // At startup a single static initializer can be partitioned between
    // instances. Keep segment indices and reference declarations intact
    // if anything in the module can observe them.
    let startup_table = match module.elems.as_slice() {
        [Elem { mode: ElemMode::Active { table: 0, offset }, items: ElemItems::Funcs(items) }]
            if referenced_functions.is_empty() && module.num_imported(ExternKind::Table) == 0
                && !module.funcs.iter().flat_map(|f| &f.body).any(|i| matches!(i,
                    Instr::TableInit { .. } | Instr::ElemDrop(_) | Instr::RefFunc(_))) =>
        {
            match offset.as_slice() {
                [Instr::I32Const(k), Instr::End] if module.tables.first().is_some_and(|t|
                    *k as u32 as u64 + items.len() as u64 <= t.limits.min as u64) => Some(*k as u32),
                _ => None,
            }
        }
        _ => None,
    };
    for elem in &module.elems {
        match &elem.items {
            ElemItems::Funcs(funcs) => referenced_functions.extend(funcs.iter().copied()),
            ElemItems::Exprs(_, exprs) => {
                for instr in exprs.iter().flatten() {
                    if let Instr::RefFunc(func) = instr {
                        referenced_functions.insert(*func);
                    }
                }
            }
        }
    }
    let direct_refs = module
        .funcs
        .iter()
        .map(|func| {
            func.body
                .iter()
                .filter_map(|instr| match instr {
                    Instr::Call(f) | Instr::ReturnCall(f) | Instr::RefFunc(f) => Some(*f),
                    _ => None,
                })
                .collect()
        })
        .collect();
    Ok(WasmModuleInfo {
        imports,
        num_func_imports: module.num_imported(ExternKind::Func),
        num_table_imports: module.num_imported(ExternKind::Table),
        num_memory_imports: module.num_imported(ExternKind::Memory),
        num_global_imports: module.num_imported(ExternKind::Global),
        types: module.types,
        funcs: module.funcs,
        tables: module
            .tables
            .iter()
            .map(|table| WasmTableDef {
                reftype: table.elem.to_byte(),
                limits: limits_of(&table.limits),
            })
            .collect(),
        memories: module
            .memories
            .iter()
            .map(|memory| WasmMemoryDef {
                limits: limits_of(&memory.limits),
            })
            .collect(),
        globals: module
            .globals
            .iter()
            .map(|global| WasmGlobalDef {
                valtype: global.ty.ty.to_byte(),
                mutable: global.ty.mutable as u8,
            })
            .collect(),
        exports: module
            .exports
            .iter()
            .map(|export| WasmExport {
                name: export.name.clone(),
                kind: kind_byte(export.kind),
                index: export.index,
            })
            .collect(),
        code_bodies: layout
            .funcs
            .iter()
            .map(|range| WasmCodeBody {
                start: range.start,
                end: range.end,
            })
            .collect(),
        direct_refs,
        referenced_functions,
        startup_table,
        start_func_index: module.start,
        sections: sections_of(&layout),
    })
}

fn exported_function_indices(info: &WasmModuleInfo) -> BTreeSet<u32> {
    info.exports
        .iter()
        .filter(|export| export.kind == 0x00)
        .map(|export| export.index)
        .collect()
}

fn primary_reachable(info: &WasmModuleInfo, split: &[bool], mut queue: Vec<u32>) -> BTreeSet<usize> {
    let mut hot = BTreeSet::new();

    if let Some(start_idx) = info.start_func_index {
        queue.push(start_idx);
    }
    queue.extend(exported_function_indices(info));
    queue.extend(info.referenced_functions.iter().copied());

    while let Some(abs_index) = queue.pop() {
        if abs_index < info.num_func_imports {
            continue;
        }
        let defined_index = (abs_index - info.num_func_imports) as usize;
        if defined_index >= info.code_bodies.len() || !hot.insert(defined_index)
            || split.get(defined_index) == Some(&true) {
            continue;
        }

        for callee in info.direct_refs[defined_index].iter().copied() {
            if callee >= info.num_func_imports {
                queue.push(callee);
            }
        }
    }

    hot
}

// Phase 2: Stub generation

/// Generate a forwarding stub body for a function with the given type.
/// The stub forwards all arguments through call_indirect to the given table slot.
fn generate_stub_body(type_idx: u32, param_count: u32, table_slot: u32) -> Vec<u8> {
    let mut body = Vec::new();
    body.push(0x00); // 0 local declaration groups
    for i in 0..param_count {
        body.push(0x20); // local.get
        body.extend_from_slice(&encode_var_u32(i));
    }
    body.push(0x41); // i32.const
    body.extend_from_slice(&encode_var_i32(table_slot as i32));
    body.push(0x11); // call_indirect
    body.extend_from_slice(&encode_var_u32(type_idx));
    body.push(0x00); // table index 0
    body.push(0x0b); // end
    body
}

// Phase 3: Primary module generation
fn encode_base62(mut num: u32) -> String {
    if num == 0 {
        return "0".to_string();
    }
    const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut out = String::new();
    while num > 0 {
        out.push(ALPHABET[(num % 62) as usize] as char);
        num /= 62;
    }
    out.chars().rev().collect()
}

// Only direct calls from a split body back into the primary need a
// function export and a matching $p import. Calls between split bodies
// stay local to the secondary, including recursion.
fn primary_callees(info: &WasmModuleInfo, split_indices: &[usize]) -> Result<Vec<u32>, WasmParseError> {
    let mut needed = vec![false; info.funcs.len()];
    for &i in split_indices {
        for &callee in &info.direct_refs[i] {
            if let Some(defined) = callee.checked_sub(info.num_func_imports) {
                *needed.get_mut(defined as usize).ok_or(WasmParseError)? = true;
            }
        }
    }
    for &i in split_indices {
        needed[i] = false;
    }
    Ok(needed.into_iter().enumerate().filter_map(|(i, used)| {
        used.then_some(info.num_func_imports + i as u32)
    }).collect())
}

fn build_primary_module(
    buf: &[u8],
    info: &WasmModuleInfo,
    split_indices: &[usize],
    table_base_slot: u32,
    callees: &[u32],
) -> Result<Vec<u8>, WasmParseError> {
    let mut out = Vec::with_capacity(buf.len());
    out.extend_from_slice(&buf[..8]); // magic + version

    let num_split = split_indices.len() as u32;

    // Both the stub table and its patch export are required, even when
    // the input's next standard section after functions is code.
    let mut sections: Vec<_> = info.sections.iter()
        .map(|s| (s.type_id, &buf[s.start..s.end]))
        .collect();
    for required in [4, 7] {
        if !sections.iter().any(|(id, _)| *id == required) {
            let at = sections.iter().position(|(id, _)| *id > required).ok_or(WasmParseError)?;
            sections.insert(at, (required, &[]));
        }
    }
    for (id, bytes) in sections {
        match id {
            4 => {
                // Rewrite table section: grow first table by num_split
                let mut payload = Vec::new();
                payload.extend_from_slice(&encode_var_u32(info.tables.len().max(1) as u32));
                if info.tables.is_empty() {
                    payload.push(0x70); // funcref
                    payload.extend_from_slice(&encode_limits(&WasmLimits {
                        has_max: true, min: num_split, max: num_split,
                    }));
                }
                for (i, table) in info.tables.iter().enumerate() {
                    payload.push(table.reftype);
                    if i == 0 {
                        payload.extend_from_slice(&encode_limits(&table.limits.grow(num_split)?));
                    } else {
                        payload.extend_from_slice(&encode_limits(&table.limits));
                    }
                }
                out.push(4);
                out.extend_from_slice(&encode_var_u32(payload.len() as u32));
                out.extend_from_slice(&payload);
            }
            7 => {
                // Rewrite export section: append exports for defined funcs, tables, memories, globals
                let mut payload = Vec::new();
                let num_existing = info.exports.len() as u32;
                let num_new_func = callees.len() as u32;
                let num_new_table = info.tables.len() as u32;
                let num_new_mem = info.memories.len() as u32;
                let num_new_global = info.globals.len() as u32;
                let num_split_table = 1u32;
                let total_exports = num_existing
                    + num_new_func
                    + num_new_table
                    + num_new_mem
                    + num_new_global
                    + num_split_table;
                payload.extend_from_slice(&encode_var_u32(total_exports));

                // Existing exports
                for ex in &info.exports {
                    payload.extend_from_slice(&encode_string(&ex.name));
                    payload.push(ex.kind);
                    payload.extend_from_slice(&encode_var_u32(ex.index));
                }

                for &abs_idx in callees {
                    let name = format!("$f{}", encode_base62(abs_idx));
                    payload.extend_from_slice(&encode_string(&name));
                    payload.push(0x00); // function
                    payload.extend_from_slice(&encode_var_u32(abs_idx));
                }

                // Export the table used by split stubs so the runtime can patch it later.
                payload.extend_from_slice(&encode_string("$s"));
                payload.push(0x01); // table
                payload.extend_from_slice(&encode_var_u32(0));

                // Export all defined tables as $t<abs_index>
                for i in 0..info.tables.len() {
                    let abs_idx = info.num_table_imports + i as u32;
                    let name = format!("$t{}", encode_base62(abs_idx));
                    payload.extend_from_slice(&encode_string(&name));
                    payload.push(0x01); // table
                    payload.extend_from_slice(&encode_var_u32(abs_idx));
                }

                // Export all defined memories as $m<abs_index>
                for i in 0..info.memories.len() {
                    let abs_idx = info.num_memory_imports + i as u32;
                    let name = format!("$m{}", encode_base62(abs_idx));
                    payload.extend_from_slice(&encode_string(&name));
                    payload.push(0x02); // memory
                    payload.extend_from_slice(&encode_var_u32(abs_idx));
                }

                // Export all defined globals as $g<abs_index>
                for i in 0..info.globals.len() {
                    let abs_idx = info.num_global_imports + i as u32;
                    let name = format!("$g{}", encode_base62(abs_idx));
                    payload.extend_from_slice(&encode_string(&name));
                    payload.push(0x03); // global
                    payload.extend_from_slice(&encode_var_u32(abs_idx));
                }

                out.push(7);
                out.extend_from_slice(&encode_var_u32(payload.len() as u32));
                out.extend_from_slice(&payload);
            }
            10 => {
                // Rewrite code section: replace split function bodies with stubs
                let mut payload = Vec::new();
                payload.extend_from_slice(&encode_var_u32(info.code_bodies.len() as u32));

                // Every selection is sorted in definition order.
                let mut split_order = 0;
                for (i, body) in info.code_bodies.iter().enumerate() {
                    if split_indices.get(split_order) == Some(&i) {
                        let type_idx = info.funcs[i].ty;
                        let param_count = info.types[type_idx as usize].params.len() as u32;
                        let slot = table_base_slot + split_order as u32;
                        split_order += 1;
                        let stub = generate_stub_body(type_idx, param_count, slot);
                        payload.extend_from_slice(&encode_var_u32(stub.len() as u32));
                        payload.extend_from_slice(&stub);
                    } else {
                        // Copy original body verbatim
                        payload.extend_from_slice(&buf[body.start..body.end]);
                    }
                }

                out.push(10);
                out.extend_from_slice(&encode_var_u32(payload.len() as u32));
                out.extend_from_slice(&payload);
            }
            _ => out.extend_from_slice(bytes),
        }
    }

    Ok(out)
}

// Phase 4: Secondary module generation

fn build_secondary_module(
    buf: &[u8],
    info: &WasmModuleInfo,
    split_indices: &[usize],
    table_base_slot: u32,
    callees: &[u32],
    patch_count: u32,
    install_on_startup: bool,
) -> Result<Vec<u8>, WasmParseError> {
    let num_split = split_indices.len() as u32;
    let imported_funcs = info.num_func_imports + callees.len() as u32;
    let mut funcs: Vec<u32> = (0..info.num_func_imports).collect();
    funcs.resize(funcs.len() + info.funcs.len(), GONE);
    for (i, &callee) in callees.iter().enumerate() {
        funcs[callee as usize] = info.num_func_imports + i as u32;
    }
    for (i, &defined) in split_indices.iter().enumerate() {
        funcs[info.num_func_imports as usize + defined] = imported_funcs + i as u32;
    }
    let remap = Remap { funcs: Some(funcs), ..Remap::default() };

    let mut out = Vec::new();
    // Magic + version
    out.extend_from_slice(&[0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00]);

    // 1. Type section: copy verbatim from original
    if let Some(section) = info.sections.iter().find(|s| s.type_id == 1) {
        out.extend_from_slice(&buf[section.start..section.end]);
    }

    // 2. Original imports, calls back into the primary, and shared state.
    {
        let mut payload = Vec::new();

        // Count total imports
        let num_table_imports_secondary = info.num_table_imports + info.tables.len() as u32;
        let num_memory_imports_secondary = info.num_memory_imports + info.memories.len() as u32;
        let num_global_imports_secondary = info.num_global_imports + info.globals.len() as u32;
        let total_imports = imported_funcs
            + num_table_imports_secondary
            + num_memory_imports_secondary
            + num_global_imports_secondary;
        payload.extend_from_slice(&encode_var_u32(total_imports));

        // Original function imports (preserve func indices 0..num_func_imports-1)
        for imp in &info.imports {
            if imp.kind == 0 {
                payload.extend_from_slice(&encode_string(&imp.module));
                payload.extend_from_slice(&encode_string(&imp.field));
                payload.push(0x00);
                payload.extend_from_slice(&imp.descriptor);
            }
        }

        for &abs_idx in callees {
            let i = (abs_idx - info.num_func_imports) as usize;
            let name = format!("$f{}", encode_base62(abs_idx));
            payload.extend_from_slice(&encode_string("$p"));
            payload.extend_from_slice(&encode_string(&name));
            payload.push(0x00); // function
            payload.extend_from_slice(&encode_var_u32(info.funcs[i].ty));
        }

        // Original table imports
        for imp in &info.imports {
            if imp.kind == 1 {
                payload.extend_from_slice(&encode_string(&imp.module));
                payload.extend_from_slice(&encode_string(&imp.field));
                payload.push(0x01);
                payload.extend_from_slice(&imp.descriptor);
            }
        }

        // Primary defined tables
        for i in 0..info.tables.len() {
            let abs_idx = info.num_table_imports + i as u32;
            let name = format!("$t{}", encode_base62(abs_idx));
            let table = &info.tables[i];
            payload.extend_from_slice(&encode_string("$p"));
            payload.extend_from_slice(&encode_string(&name));
            payload.push(0x01); // table
            payload.push(table.reftype);
            // Import with the grown limits (primary grew the table)
            let grown_limits = if i == 0 {
                table.limits.grow(patch_count)?
            } else {
                table.limits.clone()
            };
            payload.extend_from_slice(&encode_limits(&grown_limits));
        }

        // Original memory imports
        for imp in &info.imports {
            if imp.kind == 2 {
                payload.extend_from_slice(&encode_string(&imp.module));
                payload.extend_from_slice(&encode_string(&imp.field));
                payload.push(0x02);
                payload.extend_from_slice(&imp.descriptor);
            }
        }

        // Primary defined memories
        for i in 0..info.memories.len() {
            let abs_idx = info.num_memory_imports + i as u32;
            let name = format!("$m{}", encode_base62(abs_idx));
            payload.extend_from_slice(&encode_string("$p"));
            payload.extend_from_slice(&encode_string(&name));
            payload.push(0x02); // memory
            payload.extend_from_slice(&encode_limits(&info.memories[i].limits));
        }

        // Original global imports
        for imp in &info.imports {
            if imp.kind == 3 {
                payload.extend_from_slice(&encode_string(&imp.module));
                payload.extend_from_slice(&encode_string(&imp.field));
                payload.push(0x03);
                payload.extend_from_slice(&imp.descriptor);
            }
        }

        // Primary defined globals
        for i in 0..info.globals.len() {
            let abs_idx = info.num_global_imports + i as u32;
            let name = format!("$g{}", encode_base62(abs_idx));
            let global = &info.globals[i];
            payload.extend_from_slice(&encode_string("$p"));
            payload.extend_from_slice(&encode_string(&name));
            payload.push(0x03); // global
            payload.push(global.valtype);
            payload.push(global.mutable);
        }

        out.push(2); // import section
        out.extend_from_slice(&encode_var_u32(payload.len() as u32));
        out.extend_from_slice(&payload);
    }

    // 3. Function section: K entries
    {
        let mut payload = Vec::new();
        payload.extend_from_slice(&encode_var_u32(num_split));
        for &def_idx in split_indices {
            payload.extend_from_slice(&encode_var_u32(info.funcs[def_idx].ty));
        }
        out.push(3);
        out.extend_from_slice(&encode_var_u32(payload.len() as u32));
        out.extend_from_slice(&payload);
    }

    // At startup the loader awaits instantiation before calling any exports.
    // An active element segment installs the whole contiguous patch range in
    // the imported primary table. One slot is cheaper as a single export.
    // Deferred loads keep the explicit JS handoff, as do synthesized tables
    // that the original module did not import into the secondary.
    if install_on_startup && patch_count > 1 && !info.tables.is_empty() {
        let mut payload = vec![1, 0]; // one active segment in table zero
        payload.extend(encode_const_i32_expr(table_base_slot));
        payload.extend(encode_var_u32(patch_count));
        for i in 0..patch_count {
            payload.extend(encode_var_u32(imported_funcs + i));
        }
        out.push(9);
        out.extend(encode_var_u32(payload.len() as u32));
        out.extend(payload);
    } else {
        let mut payload = Vec::new();
        payload.extend_from_slice(&encode_var_u32(patch_count));

        for i in 0..patch_count {
            let slot = table_base_slot + i;
            let name = format!("$s{}", slot);
            payload.extend_from_slice(&encode_string(&name));
            payload.push(0x00); // function
            payload.extend_from_slice(&encode_var_u32(imported_funcs + i));
        }

        out.push(7); // export section
        out.extend_from_slice(&encode_var_u32(payload.len() as u32));
        out.extend_from_slice(&payload);
    }

    // 10. Rewrite only bodies that can refer to renumbered functions.
    {
        let mut payload = Vec::new();
        let mut encoded = Vec::new();
        payload.extend_from_slice(&encode_var_u32(num_split));
        for &def_idx in split_indices {
            if info.direct_refs[def_idx].is_empty() {
                let body = &info.code_bodies[def_idx];
                payload.extend_from_slice(&buf[body.start..body.end]);
            } else {
                let mut func = info.funcs[def_idx].clone();
                remap.expr(&mut func.body);
                encoded.clear();
                encode::func_body(&mut encoded, &func);
                payload.extend_from_slice(&encode_var_u32(encoded.len() as u32));
                payload.extend_from_slice(&encoded);
            }
        }
        out.push(10); // code section
        out.extend_from_slice(&encode_var_u32(payload.len() as u32));
        out.extend_from_slice(&payload);
    }

    Ok(out)
}

// Phase 5: Public API

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WasmFunctionSplitResult {
    pub primary_wasm: Vec<u8>,
    pub secondary_wasm: Vec<u8>,
    pub split_count: usize,
    pub total_functions: usize,
}

fn empty_function_split_result(buf: &[u8], total_functions: usize) -> WasmFunctionSplitResult {
    WasmFunctionSplitResult {
        primary_wasm: buf.to_vec(),
        secondary_wasm: Vec::new(),
        split_count: 0,
        total_functions,
    }
}

fn selectable_function_indices(info: &WasmModuleInfo) -> Vec<usize> {
    let mut split_indices = Vec::new();
    // Stubs use table zero. Only a defined funcref table (or a new one)
    // can reserve the extra slots without changing the host's imports.
    if info.num_table_imports != 0 || info.tables.first().is_some_and(|table| table.reftype != 0x70) {
        return split_indices;
    }
    for i in 0..info.code_bodies.len() {
        if let Some(start_idx) = info.start_func_index {
            if start_idx == info.num_func_imports + i as u32 {
                continue;
            }
        }
        // Segment indices and ref.func declarations belong to the primary.
        // Keep their users there, preserving function reference identity.
        if info.funcs[i].body.iter().any(|op| matches!(op,
            Instr::MemoryInit { .. } | Instr::DataDrop(_) | Instr::TableInit { .. }
            | Instr::ElemDrop(_) | Instr::RefFunc(_)
        )) {
            continue;
        }
        split_indices.push(i);
    }
    split_indices
}

fn build_function_split_result(
    buf: &[u8],
    info: &WasmModuleInfo,
    split_indices: &[usize],
) -> Result<WasmFunctionSplitResult, WasmParseError> {
    let num_defined = info.funcs.len();
    if split_indices.is_empty() {
        return Ok(empty_function_split_result(buf, num_defined));
    }

    let callees = primary_callees(info, split_indices)?;
    let table_base_slot = if let Some(table) = info.tables.first() {
        table.limits.min
    } else {
        0
    };

    let primary_wasm = build_primary_module(buf, info, split_indices, table_base_slot, &callees)?;
    let secondary_wasm = build_secondary_module(buf, info, split_indices, table_base_slot, &callees, split_indices.len() as u32, false)?;

    Ok(WasmFunctionSplitResult {
        primary_wasm,
        secondary_wasm,
        split_count: split_indices.len(),
        total_functions: num_defined,
    })
}

/// On the startup path the secondary is installed before the host calls
/// any exports. Move helpers called only from split bodies with their
/// callers. They need no forwarding stub, patch slot or cross-module import.
pub fn wasm_split_functions_for_startup(buf: &[u8], threshold: usize) -> Result<WasmFunctionSplitResult, WasmParseError> {
    let mut info = parse_wasm_module_info(buf)?;
    let n = info.funcs.len();
    // The start function (a threaded build's `__wasm_init_memory`) runs before the secondary
    // is installed: it and every function it calls stay in the primary. A call through the
    // table there could reach a slot not filled yet: then nothing moves.
    let mut start_closure = vec![false; n];
    let mut queue: Vec<u32> = info.start_func_index.into_iter().collect();
    while let Some(f) = queue.pop() {
        let Some(i) = f.checked_sub(info.num_func_imports).map(|i| i as usize).filter(|&i| i < n) else { continue };
        if std::mem::replace(&mut start_closure[i], true) { continue; }
        if info.funcs[i].body.iter().any(|op| matches!(op, Instr::CallIndirect { .. } | Instr::ReturnCallIndirect { .. })) {
            return Ok(empty_function_split_result(buf, n));
        }
        queue.extend(info.direct_refs[i].iter().copied());
    }
    let mut movable = vec![false; n];
    let mut split = vec![false; n];
    for i in selectable_function_indices(&info).into_iter().filter(|&i| !start_closure[i]) {
        movable[i] = true;
        split[i] = info.code_bodies[i].end - info.code_bodies[i].start >= threshold;
    }
    if !split.contains(&true) { return Ok(empty_function_split_result(buf, n)); }
    // Nothing calls into this table until the secondary has been installed.
    // A table-only callback and its private callees need no primary stub.
    if info.startup_table.is_some() { info.referenced_functions.clear(); }
    let pinned = (0..n).filter(|&i| !movable[i]).map(|i| info.num_func_imports + i as u32).collect();
    let primary = primary_reachable(&info, &split, pinned);
    let mut moved: Vec<_> = primary.iter().copied().filter(|&i| split[i]).collect();
    if moved.is_empty() && info.startup_table.is_none() { return Ok(empty_function_split_result(buf, n)); }
    let patches = moved.len();
    moved.extend((0..n).filter(|i| !primary.contains(i)));
    let callees = primary_callees(&info, &moved)?;
    let base = info.tables.first().map_or(0, |t| t.limits.min);
    let bytes = build_primary_module(buf, &info, &moved[..patches], base, &callees)?;
    let mut first = Module::decode(&bytes).map_err(|_| WasmParseError)?;
    let secondary = build_secondary_module(buf, &info, &moved, base, &callees, patches as u32, true)?;
    let mut second = Module::decode(&secondary).map_err(|_| WasmParseError)?;
    if let Some(mut slot) = info.startup_table {
        let Some(Elem { items: ElemItems::Funcs(items), .. }) = first.elems.pop() else { return Err(WasmParseError) };
        // Imports, exports and every target used in the primary keep their
        // function identity. Install each run without shifting any slots.
        let mut private = vec![None; info.num_func_imports as usize + n];
        let imports = second.num_imported_funcs();
        for (i, &f) in moved.iter().enumerate().skip(patches) {
            private[info.num_func_imports as usize + f] = Some(imports + i as u32);
        }
        let entries: Vec<_> = items.iter().map(|&f| match private.get(f as usize).copied().flatten() {
            Some(id) => (true, id),
            None => (false, f),
        }).collect();
        for run in entries.chunk_by(|a, b| a.0 == b.0) {
            let mode = ElemMode::Active { table: 0, offset: vec![Instr::I32Const(slot as i32), Instr::End] };
            let items = ElemItems::Funcs(run.iter().map(|&(_, f)| f).collect());
            let module = if run[0].0 { &mut second } else { &mut first };
            module.elems.push(Elem { mode, items });
            slot += run.len() as u32;
        }
    }
    Ok(WasmFunctionSplitResult {
        primary_wasm: crate::opt::finish_split(first)?,
        secondary_wasm: crate::opt::finish_split(second)?,
        split_count: moved.len(),
        total_functions: n,
    })
}

pub fn wasm_split_functions(
    buf: &[u8],
    threshold: usize,
) -> Result<WasmFunctionSplitResult, WasmParseError> {
    let info = parse_wasm_module_info(buf)?;
    let num_defined = info.funcs.len();

    // Select functions to split based on body size threshold
    let mut split_indices = Vec::new();
    for i in selectable_function_indices(&info) {
        let body = &info.code_bodies[i];
        let body_size = body.end - body.start;
        if body_size >= threshold {
            split_indices.push(i);
        }
    }

    if split_indices.is_empty() {
        return Ok(empty_function_split_result(buf, num_defined));
    }

    build_function_split_result(buf, &info, &split_indices)
}

pub fn wasm_split_functions_to_target_primary_size(
    buf: &[u8],
    target_primary_bytes: usize,
) -> Result<WasmFunctionSplitResult, WasmParseError> {
    let info = parse_wasm_module_info(buf)?;
    let num_defined = info.funcs.len();

    if buf.len() <= target_primary_bytes {
        return Ok(empty_function_split_result(buf, num_defined));
    }

    let mut ranked = selectable_function_indices(&info);
    if ranked.is_empty() {
        return Ok(empty_function_split_result(buf, num_defined));
    }
    ranked.sort_unstable_by(|&a, &b| {
        let size_a = info.code_bodies[a].end - info.code_bodies[a].start;
        let size_b = info.code_bodies[b].end - info.code_bodies[b].start;
        size_b.cmp(&size_a).then_with(|| a.cmp(&b))
    });

    let table_base_slot = info
        .tables
        .first()
        .map(|table| table.limits.min)
        .unwrap_or(0);
    let primary_len_for_count = |count: usize| -> Result<usize, WasmParseError> {
        let mut split_indices = ranked[..count].to_vec();
        split_indices.sort_unstable();
        let primary = build_primary_module(
            buf,
            &info,
            &split_indices,
            table_base_slot,
            &primary_callees(&info, &split_indices)?,
        )?;
        Ok(primary.len())
    };

    let chosen_count = if primary_len_for_count(ranked.len())? > target_primary_bytes {
        ranked.len()
    } else {
        let mut low = 1usize;
        let mut high = ranked.len();
        let mut best = ranked.len();
        while low <= high {
            let mid = low + (high - low) / 2;
            if primary_len_for_count(mid)? <= target_primary_bytes {
                best = mid;
                if mid == 1 {
                    break;
                }
                high = mid - 1;
            } else {
                low = mid + 1;
            }
        }
        best
    };

    let mut split_indices = ranked[..chosen_count].to_vec();
    split_indices.sort_unstable();
    build_function_split_result(buf, &info, &split_indices)
}

pub fn wasm_split_functions_to_target_primary_size_cold(
    buf: &[u8],
    target_primary_bytes: usize,
) -> Result<WasmFunctionSplitResult, WasmParseError> {
    let info = parse_wasm_module_info(buf)?;
    let num_defined = info.funcs.len();

    if buf.len() <= target_primary_bytes {
        return Ok(empty_function_split_result(buf, num_defined));
    }

    let startup_hot = primary_reachable(&info, &[], Vec::new());
    let mut ranked = selectable_function_indices(&info)
        .into_iter()
        .filter(|index| !startup_hot.contains(index))
        .collect::<Vec<_>>();
    if ranked.is_empty() {
        return Ok(empty_function_split_result(buf, num_defined));
    }

    ranked.sort_unstable_by(|&a, &b| {
        let size_a = info.code_bodies[a].end - info.code_bodies[a].start;
        let size_b = info.code_bodies[b].end - info.code_bodies[b].start;
        size_b.cmp(&size_a).then_with(|| a.cmp(&b))
    });

    let table_base_slot = info
        .tables
        .first()
        .map(|table| table.limits.min)
        .unwrap_or(0);
    let primary_len_for_count = |count: usize| -> Result<usize, WasmParseError> {
        let mut split_indices = ranked[..count].to_vec();
        split_indices.sort_unstable();
        let primary = build_primary_module(
            buf,
            &info,
            &split_indices,
            table_base_slot,
            &primary_callees(&info, &split_indices)?,
        )?;
        Ok(primary.len())
    };

    let mut chosen_count = ranked.len();
    if primary_len_for_count(ranked.len())? <= target_primary_bytes {
        let mut low = 1usize;
        let mut high = ranked.len();
        while low <= high {
            let mid = low + (high - low) / 2;
            if primary_len_for_count(mid)? <= target_primary_bytes {
                chosen_count = mid;
                if mid == 1 {
                    break;
                }
                high = mid - 1;
            } else {
                low = mid + 1;
            }
        }
    }

    let mut split_indices = ranked[..chosen_count].to_vec();
    split_indices.sort_unstable();
    build_function_split_result(buf, &info, &split_indices)
}

pub fn wasm_split_functions_cold(buf: &[u8]) -> Result<WasmFunctionSplitResult, WasmParseError> {
    let info = parse_wasm_module_info(buf)?;
    let num_defined = info.funcs.len();

    let startup_hot = primary_reachable(&info, &[], Vec::new());
    let mut split_indices = selectable_function_indices(&info)
        .into_iter()
        .filter(|index| !startup_hot.contains(index))
        .collect::<Vec<_>>();

    if split_indices.is_empty() {
        return Ok(empty_function_split_result(buf, num_defined));
    }

    split_indices.sort_unstable();
    build_function_split_result(buf, &info, &split_indices)
}

// ---------------------------------------------------------------------------

/// A split segment has a 13-byte MPDS header as well as a placeholder
/// in the module. Fill shorter gaps only in fresh, non-overlaid memory
/// and only if no instruction or passive segment depends on data indices.
fn join_split_data(module: &Module, segments: &mut Vec<WasmDataSegment>) {
    if module.num_imported(ExternKind::Memory) != 0 || module.names.is_some() { return; }
    let mut end = 0u64;
    for segment in segments.iter() {
        let WasmDataSegmentKind::Active { memory_index: 0, offset } = segment.kind else { return };
        if u64::from(offset) < end { return; }
        end = u64::from(offset) + segment.bytes.len() as u64;
    }
    if module.funcs.iter().flat_map(|f| &f.body).any(|op| matches!(op, Instr::MemoryInit { .. } | Instr::DataDrop(_))) {
        return;
    }
    segments.dedup_by(|next, prev| {
        let (WasmDataSegmentKind::Active { offset: a, .. }, WasmDataSegmentKind::Active { offset: b, .. })
            = (&prev.kind, &next.kind) else { return false };
        let start = (b - a) as usize;
        if start - prev.bytes.len() >= 13 { return false; }
        prev.bytes.resize(start, 0);
        prev.bytes.extend_from_slice(&next.bytes);
        true
    });
}

pub fn wasm_split_data_segments(buf: &[u8]) -> Result<WasmDataSplitResult, WasmParseError> {
    let (module, layout) = decode_module(buf)?;
    if !layout.sections.iter().any(|section| section.id == 11) {
        return Ok(WasmDataSplitResult {
            primary_wasm: buf.to_vec(),
            split_data: Vec::new(),
            segment_count: 0,
        });
    }
    let mut segments = data_segments(&module)?;
    join_split_data(&module, &mut segments);
    let rewritten_payload = encode_rewritten_data_section(&segments)?;
    let primary_wasm = rewrite_data_sections(buf, &layout, segments.len() as u32, &rewritten_payload);
    let split_data = encode_split_data(&segments);

    Ok(WasmDataSplitResult {
        primary_wasm,
        split_data,
        segment_count: segments.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn custom_section(name: &str, payload: &[u8]) -> Vec<u8> {
        let mut data = encode_var_u32(name.len() as u32);
        data.extend_from_slice(name.as_bytes());
        data.extend_from_slice(payload);

        let mut out = vec![0];
        out.extend_from_slice(&encode_var_u32(data.len() as u32));
        out.extend_from_slice(&data);
        out
    }

    fn standard_type_section() -> Vec<u8> {
        vec![1, 4, 1, 0x60, 0, 0]
    }

    fn memory_section() -> Vec<u8> {
        vec![5, 3, 1, 0, 1]
    }

    fn data_section(offset: u8, bytes: &[u8]) -> Vec<u8> {
        let mut payload = encode_var_u32(1);
        payload.extend_from_slice(&active_data_segment(offset, bytes));
        let mut section = vec![11];
        section.extend_from_slice(&encode_var_u32(payload.len() as u32));
        section.extend_from_slice(&payload);
        section
    }

    fn active_data_segment(offset: u8, bytes: &[u8]) -> Vec<u8> {
        let mut out = vec![0, 0x41, offset, 0x0b];
        out.extend_from_slice(&encode_var_u32(bytes.len() as u32));
        out.extend_from_slice(bytes);
        out
    }

    fn active_data_segment_with_memory(offset: u8, bytes: &[u8]) -> Vec<u8> {
        let mut out = vec![2, 0, 0x41, offset, 0x0b];
        out.extend_from_slice(&encode_var_u32(bytes.len() as u32));
        out.extend_from_slice(bytes);
        out
    }

    fn data_count_section(count: u8) -> Vec<u8> {
        vec![12, 1, count]
    }

    fn passive_data_segment(bytes: &[u8]) -> Vec<u8> {
        let mut out = vec![1];
        out.extend_from_slice(&encode_var_u32(bytes.len() as u32));
        out.extend_from_slice(bytes);
        out
    }

    fn raw_data_section(segments: &[Vec<u8>]) -> Vec<u8> {
        let mut payload = encode_var_u32(segments.len() as u32);
        for segment in segments {
            payload.extend_from_slice(segment);
        }
        let mut section = vec![11];
        section.extend_from_slice(&encode_var_u32(payload.len() as u32));
        section.extend_from_slice(&payload);
        section
    }

    fn wasm_with_sections(sections: &[Vec<u8>]) -> Vec<u8> {
        let mut wasm = vec![0, 97, 115, 109, 1, 0, 0, 0];
        for section in sections {
            wasm.extend_from_slice(section);
        }
        wasm
    }

    fn decode_split_data(bytes: &[u8]) -> Vec<WasmDataSegment> {
        assert_eq!(&bytes[..4], b"MPDS");
        let version = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        assert_eq!(version, SPLIT_DATA_VERSION_V2);
        let count = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
        let mut i = 12;
        let mut out = Vec::new();
        for _ in 0..count {
            let kind = bytes[i];
            i += 1;
            let memory_index = u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
            i += 4;
            let offset = u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap());
            i += 4;
            let len = u32::from_le_bytes(bytes[i..i + 4].try_into().unwrap()) as usize;
            i += 4;
            let kind = match kind {
                0 => WasmDataSegmentKind::Active {
                    memory_index,
                    offset,
                },
                1 => WasmDataSegmentKind::Passive,
                _ => panic!("unexpected split segment kind"),
            };
            out.push(WasmDataSegment {
                kind,
                bytes: bytes[i..i + len].to_vec(),
            });
            i += len;
        }
        out
    }

    #[test]
    fn strip_debug_removes_only_debug_custom_sections() {
        let debug = custom_section(".debug_info", &[0xaa, 0xbb]);
        let other = custom_section("producers", &[0x01]);
        let ty = standard_type_section();
        let wasm = wasm_with_sections(&[debug, other.clone(), ty.clone()]);

        let stripped = wasm_strip_debug(&wasm).unwrap();
        assert_eq!(stripped, wasm_with_sections(&[other, ty]));
    }

    #[test]
    fn optimize_size_removes_all_custom_sections() {
        let debug = custom_section(".debug_info", &[0xaa, 0xbb]);
        let other = custom_section("name", &[0x01, 0x02]);
        let ty = standard_type_section();
        let wasm = wasm_with_sections(&[debug, ty.clone(), other]);

        let optimized = wasm_optimize_size(&wasm).unwrap();
        assert_eq!(optimized, wasm_with_sections(&[ty]));
    }

    #[test]
    fn optimize_size_preserves_standard_sections_byte_for_byte() {
        let ty = standard_type_section();
        let wasm = wasm_with_sections(std::slice::from_ref(&ty));

        let optimized = wasm_optimize_size(&wasm).unwrap();
        assert_eq!(optimized, wasm);
    }

    #[test]
    fn strip_custom_sections_removes_all_custom_sections() {
        let debug = custom_section(".debug_info", &[0xaa, 0xbb]);
        let other = custom_section("producers", &[0x01]);
        let ty = standard_type_section();
        let wasm = wasm_with_sections(&[debug, other, ty.clone()]);

        let stripped = wasm_strip_custom_sections(&wasm).unwrap();
        assert_eq!(stripped, wasm_with_sections(&[ty]));
    }

    #[test]
    fn optimize_size_rejects_malformed_wasm() {
        let malformed = vec![0, 97, 115, 109, 1, 0, 0, 0, 1, 5, 1];
        assert_eq!(wasm_optimize_size(&malformed), Err(WasmParseError));
    }

    #[test]
    fn size_report_tracks_stripped_and_optimized_sizes() {
        let debug = custom_section(".debug_info", &[0xaa, 0xbb]);
        let other = custom_section("producers", &[0x01]);
        let ty = standard_type_section();
        let wasm = wasm_with_sections(&[debug.clone(), other.clone(), ty]);

        let report = wasm_size_report(&wasm).unwrap();
        assert_eq!(report.original_bytes, wasm.len());
        assert_eq!(report.stripped_bytes, wasm.len() - (debug.len()));
        assert_eq!(
            report.optimized_bytes,
            wasm.len() - (debug.len() + other.len())
        );
        assert_eq!(report.debug_sections.total_bytes, debug.len());
        assert_eq!(
            report.custom_sections.total_bytes,
            debug.len() + other.len()
        );
    }

    #[test]
    fn split_data_segments_extracts_data_section() {
        let ty = standard_type_section();
        let mem = memory_section();
        let data = data_section(7, &[1, 2, 3, 4]);
        let wasm = wasm_with_sections(&[ty.clone(), mem.clone(), data]);

        let split = wasm_split_data_segments(&wasm).unwrap();
        assert_eq!(split.segment_count, 1);
        assert_eq!(
            decode_split_data(&split.split_data),
            vec![WasmDataSegment {
                kind: WasmDataSegmentKind::Active {
                    memory_index: 0,
                    offset: 7,
                },
                bytes: vec![1, 2, 3, 4],
            }]
        );
        assert_eq!(
            split.primary_wasm,
            wasm_with_sections(&[ty, mem, data_section(7, &[])])
        );
    }

    #[test]
    fn adjacent_split_segments_share_a_header_only_on_fresh_memory() {
        let input = |offset| wasm_with_sections(&[
            memory_section(), data_count_section(2),
            raw_data_section(&[active_data_segment(7, &[2, 3]), active_data_segment(offset, &[5])]),
        ]);
        let split = wasm_split_data_segments(&input(11)).unwrap();
        assert_eq!(split.segment_count, 1);
        assert_eq!(decode_split_data(&split.split_data)[0].bytes, [2, 3, 0, 0, 5]);
        let primary = decode(&split.primary_wasm).unwrap();
        assert_eq!(primary.data_count, Some(1));
        validate_module(&primary).unwrap();
        let overlay = wasm_split_data_segments(&input(8)).unwrap();
        assert_eq!(overlay.segment_count, 2);
        assert_eq!(decode_split_data(&overlay.split_data)[1].bytes, [5]);
    }

    #[test]
    fn split_data_segments_preserves_passive_segments_and_data_count() {
        let ty = standard_type_section();
        let mem = memory_section();
        let data_count = data_count_section(3);
        let data = raw_data_section(&[
            passive_data_segment(&[9, 9]),
            active_data_segment_with_memory(7, &[1, 2, 3, 4]),
            passive_data_segment(&[5]),
        ]);
        let wasm = wasm_with_sections(&[ty.clone(), mem.clone(), data_count.clone(), data]);

        let split = wasm_split_data_segments(&wasm).unwrap();
        assert_eq!(split.segment_count, 3);
        assert_eq!(
            decode_split_data(&split.split_data),
            vec![
                WasmDataSegment {
                    kind: WasmDataSegmentKind::Passive,
                    bytes: vec![9, 9],
                },
                WasmDataSegment {
                    kind: WasmDataSegmentKind::Active {
                        memory_index: 0,
                        offset: 7,
                    },
                    bytes: vec![1, 2, 3, 4],
                },
                WasmDataSegment {
                    kind: WasmDataSegmentKind::Passive,
                    bytes: vec![5],
                },
            ]
        );
        assert_eq!(
            split.primary_wasm,
            wasm_with_sections(&[
                ty,
                mem,
                data_count,
                raw_data_section(&[
                    passive_data_segment(&[]),
                    active_data_segment(7, &[]),
                    passive_data_segment(&[]),
                ]),
            ])
        );
    }

    // --- Function splitting tests ---

    /// Build a type section with given function types.
    /// Each entry is (param_count, result_count) with all types being i32.
    fn type_section(types: &[(u32, u32)]) -> Vec<u8> {
        let mut payload = encode_var_u32(types.len() as u32);
        for &(params, results) in types {
            payload.push(0x60);
            payload.extend_from_slice(&encode_var_u32(params));
            for _ in 0..params {
                payload.push(0x7f); // i32
            }
            payload.extend_from_slice(&encode_var_u32(results));
            for _ in 0..results {
                payload.push(0x7f); // i32
            }
        }
        let mut section = vec![1]; // type section id
        section.extend_from_slice(&encode_var_u32(payload.len() as u32));
        section.extend_from_slice(&payload);
        section
    }

    /// Build a function section mapping defined functions to type indices.
    fn function_section(type_indices: &[u32]) -> Vec<u8> {
        let mut payload = encode_var_u32(type_indices.len() as u32);
        for &idx in type_indices {
            payload.extend_from_slice(&encode_var_u32(idx));
        }
        let mut section = vec![3]; // function section id
        section.extend_from_slice(&encode_var_u32(payload.len() as u32));
        section.extend_from_slice(&payload);
        section
    }

    /// Build a table section with one funcref table.
    fn table_section(initial: u32, max: Option<u32>) -> Vec<u8> {
        let mut payload = encode_var_u32(1); // 1 table
        payload.push(0x70); // funcref
        if let Some(max) = max {
            payload.push(0x01); // has max
            payload.extend_from_slice(&encode_var_u32(initial));
            payload.extend_from_slice(&encode_var_u32(max));
        } else {
            payload.push(0x00); // no max
            payload.extend_from_slice(&encode_var_u32(initial));
        }
        let mut section = vec![4]; // table section id
        section.extend_from_slice(&encode_var_u32(payload.len() as u32));
        section.extend_from_slice(&payload);
        section
    }

    /// Build an export section exporting a function.
    fn export_section(exports: &[(&str, u8, u32)]) -> Vec<u8> {
        let mut payload = encode_var_u32(exports.len() as u32);
        for &(name, kind, index) in exports {
            payload.extend_from_slice(&encode_var_u32(name.len() as u32));
            payload.extend_from_slice(name.as_bytes());
            payload.push(kind);
            payload.extend_from_slice(&encode_var_u32(index));
        }
        let mut section = vec![7]; // export section id
        section.extend_from_slice(&encode_var_u32(payload.len() as u32));
        section.extend_from_slice(&payload);
        section
    }

    /// Build a code section with given function bodies (raw bytes, without size prefix).
    fn code_section(bodies: &[&[u8]]) -> Vec<u8> {
        let mut payload = encode_var_u32(bodies.len() as u32);
        for body in bodies {
            payload.extend_from_slice(&encode_var_u32(body.len() as u32));
            payload.extend_from_slice(body);
        }
        let mut section = vec![10]; // code section id
        section.extend_from_slice(&encode_var_u32(payload.len() as u32));
        section.extend_from_slice(&payload);
        section
    }

    fn active_element_section(function_indices: &[u32]) -> Vec<u8> {
        let mut payload = encode_var_u32(1);
        payload.extend_from_slice(&encode_var_u32(0));
        payload.push(0x41);
        payload.push(0x00);
        payload.push(0x0b);
        payload.extend_from_slice(&encode_var_u32(function_indices.len() as u32));
        for &index in function_indices {
            payload.extend_from_slice(&encode_var_u32(index));
        }
        let mut section = vec![9];
        section.extend_from_slice(&encode_var_u32(payload.len() as u32));
        section.extend_from_slice(&payload);
        section
    }

    #[test]
    fn split_functions_no_functions_above_threshold() {
        // A module with one small function — nothing should be split
        let small_body = &[0x00, 0x0b]; // 0 locals, end
        let wasm = wasm_with_sections(&[
            type_section(&[(0, 0)]),
            function_section(&[0]),
            code_section(&[small_body]),
        ]);

        let result = wasm_split_functions(&wasm, 100).unwrap();
        assert_eq!(result.split_count, 0);
        assert_eq!(result.total_functions, 1);
        assert!(result.secondary_wasm.is_empty());
        assert_eq!(result.primary_wasm, wasm);
    }

    #[test]
    fn split_functions_splits_large_function() {
        // Create a module with:
        // - Type 0: () -> ()  (no params, no results)
        // - Type 1: (i32) -> (i32)
        // - Function 0: type 0, small body
        // - Function 1: type 1, large body (should be split)
        let small_body = &[0x00, 0x0b]; // 0 locals, end
        let mut large_body = vec![0x00]; // 0 locals
        for _ in 0..250 {
            large_body.push(0x01); // nop
        }
        large_body.push(0x20); // local.get
        large_body.push(0x00); // index 0
        large_body.push(0x0b); // end

        let wasm = wasm_with_sections(&[
            type_section(&[(0, 0), (1, 1)]),
            function_section(&[0, 1]),
            table_section(0, Some(0)),
            export_section(&[("main", 0x00, 0)]),
            code_section(&[small_body, &large_body]),
        ]);

        let result = wasm_split_functions(&wasm, 10).unwrap();
        assert_eq!(result.split_count, 1);
        assert_eq!(result.total_functions, 2);
        assert!(!result.secondary_wasm.is_empty());
        assert!(result.primary_wasm.len() < wasm.len());

        // Validate primary is valid WASM
        assert_eq!(&result.primary_wasm[..4], b"\0asm");
        // Validate secondary is valid WASM
        assert_eq!(&result.secondary_wasm[..4], b"\0asm");
    }

    #[test]
    fn startup_split_moves_private_callees_without_patches() {
        let wasm = wasm_with_sections(&[
            type_section(&[(0, 0)]),
            function_section(&[0, 0, 0]),
            table_section(0, Some(0)),
            export_section(&[("start", 0, 0), ("shared", 0, 2)]),
            code_section(&[&[0, 0x10, 1, 0x10, 2, 0x0b], &[0, 0x41, 0, 0x11, 0, 0, 0x0b], &[0, 0x0b]]),
        ]);
        let result = wasm_split_functions_for_startup(&wasm, 5).unwrap();
        let a = decode(&result.primary_wasm).unwrap();
        let b = decode(&result.secondary_wasm).unwrap();
        validate_module(&a).unwrap();
        validate_module(&b).unwrap();
        assert_eq!(result.split_count, 2);
        assert_eq!(a.funcs.len(), 2);
        assert_eq!(a.tables[0].limits.min, 1);
        assert_eq!(b.exports.len(), 1);
        assert_eq!(b.funcs.len(), 2);
        assert_eq!(b.num_imported_funcs(), 1);
        assert_eq!(b.funcs[0].body, [Instr::Call(2), Instr::Call(0), Instr::End]);
        assert_eq!(b.table_types(), a.tables);
    }

    /// A threaded build's start function (`__wasm_init_memory`) runs before the secondary is
    /// installed: it and its callees stay in the primary, the rest still moves.
    #[test]
    fn startup_split_keeps_the_start_function_and_its_callees() {
        let nops: Vec<u8> = [vec![0], vec![0x01; 8], vec![0x0b]].concat();
        let wasm = wasm_with_sections(&[
            type_section(&[(0, 0)]),
            function_section(&[0, 0, 0]),
            table_section(0, Some(0)),
            export_section(&[("main", 0, 2)]),
            vec![8, 1, 0],
            code_section(&[&[0, 0x10, 1, 0x0b], &nops, &nops]),
        ]);
        let result = wasm_split_functions_for_startup(&wasm, 5).unwrap();
        assert_eq!(result.split_count, 1);
        let a = decode(&result.primary_wasm).unwrap();
        let b = decode(&result.secondary_wasm).unwrap();
        validate_module(&a).unwrap();
        validate_module(&b).unwrap();
        assert!(b.start.is_none());
        let start = a.funcs[a.start.expect("the start function") as usize - a.num_imported_funcs() as usize].body.clone();
        let [Instr::Call(callee), Instr::End] = start.as_slice() else { panic!("{start:?}") };
        assert_eq!(a.funcs[*callee as usize].body[0], Instr::Nop, "the callee's own body");
        // a start function that calls through the table: nothing moves
        let wasm = wasm_with_sections(&[
            type_section(&[(0, 0)]),
            function_section(&[0, 0]),
            table_section(1, Some(1)),
            export_section(&[("main", 0, 1)]),
            vec![8, 1, 0],
            code_section(&[&[0, 0x41, 0, 0x11, 0, 0, 0x0b], &nops]),
        ]);
        let result = wasm_split_functions_for_startup(&wasm, 5).unwrap();
        assert_eq!(result.split_count, 0);
        assert_eq!(result.primary_wasm, wasm);
    }

    #[test]
    fn startup_installs_table_only_callbacks_in_their_original_slots() {
        let wasm = wasm_with_sections(&[
            type_section(&[(0, 1)]),
            function_section(&[0, 0]),
            table_section(3, Some(3)),
            export_section(&[("a", 0, 0)]),
            active_element_section(&[1, 0, 1]),
            code_section(&[&[0, 0x41, 12, 0x0b], &[0, 0x41, 7, 0x0b]]),
        ]);
        let split = wasm_split_functions_for_startup(&wasm, 1).unwrap();
        let a = decode(&split.primary_wasm).unwrap();
        let b = decode(&split.secondary_wasm).unwrap();
        validate_module(&a).unwrap();
        validate_module(&b).unwrap();
        assert_eq!(a.tables[0].limits.min, 4);
        assert_eq!(a.funcs.len(), 1);
        assert_eq!(a.elems.len(), 1);
        assert_eq!(a.elems[0].items, ElemItems::Funcs(vec![0]));
        assert_eq!(a.elems[0].mode, ElemMode::Active { table: 0, offset: vec![Instr::I32Const(1), Instr::End] });
        assert_eq!(b.elems.len(), 2);
        for (elem, slot) in b.elems.iter().zip([0, 2]) {
            assert_eq!(elem.mode, ElemMode::Active { table: 0, offset: vec![Instr::I32Const(slot), Instr::End] });
            let ElemItems::Funcs(ids) = &elem.items else { panic!("expected function indices") };
            assert_eq!(b.funcs[ids[0] as usize].body, [Instr::I32Const(7), Instr::End]);
        }
    }

    #[test]
    fn startup_installs_patch_range_after_original_table_slots() {
        let wasm = wasm_with_sections(&[
            type_section(&[(0, 1)]),
            function_section(&[0, 0]),
            table_section(127, Some(127)),
            export_section(&[("a", 0, 0), ("b", 0, 1)]),
            code_section(&[&[0, 0x41, 12, 0x0b], &[0, 0x41, 7, 0x0b]]),
        ]);
        let split = wasm_split_functions_for_startup(&wasm, 1).unwrap();
        let primary = decode(&split.primary_wasm).unwrap();
        let secondary = decode(&split.secondary_wasm).unwrap();
        validate_module(&primary).unwrap();
        validate_module(&secondary).unwrap();
        assert_eq!(primary.tables[0].limits.min, 129);
        assert_eq!(secondary.table_types(), primary.tables);
        assert!(secondary.exports.is_empty());
        let [elem] = secondary.elems.as_slice() else { panic!("expected a patch range") };
        assert_eq!(elem.mode, ElemMode::Active { table: 0, offset: vec![Instr::I32Const(127), Instr::End] });
        let ElemItems::Funcs(slots) = &elem.items else { panic!("expected function indices") };
        assert_eq!(slots.len(), 2);
        for (&slot, value) in slots.iter().zip([12, 7]) {
            assert_eq!(secondary.funcs[slot as usize].body, [Instr::I32Const(value), Instr::End]);
        }
    }

    #[test]
    fn split_links_only_direct_primary_callees_and_renumbers_local_calls() {
        let empty = &[0, 0x0b];
        let first = &[0, 0x10, 0, 0x10, 2, 0x10, 4, 0x0b];
        let second = &[0, 0x10, 3, 0x10, 4, 0x0b];
        let wasm = wasm_with_sections(&[
            type_section(&[(0, 0)]),
            // A host function followed by two primary and two split definitions.
            vec![2, 12, 1, 3, b'e', b'n', b'v', 4, b'j', b's', b'_', b'a', 0, 0],
            function_section(&[0, 0, 0, 0]),
            table_section(3, Some(3)),
            export_section(&[("f", 0, 3)]),
            code_section(&[empty, empty, first, second]),
        ]);
        let split = wasm_split_functions(&wasm, 5).unwrap();
        assert_eq!(split.split_count, 2);
        let primary = decode(&split.primary_wasm).unwrap();
        let secondary = decode(&split.secondary_wasm).unwrap();
        validate_module(&primary).unwrap();
        validate_module(&secondary).unwrap();
        let links: Vec<_> = primary.exports.iter()
            .filter(|ex| ex.name.starts_with("$f"))
            .map(|ex| (ex.name.as_str(), ex.index))
            .collect();
        assert_eq!(links, [("$f2", 2)]);
        assert_eq!(secondary.num_imported_funcs(), 2);
        assert_eq!(secondary.imports[1].name, "$f2");
        assert_eq!(secondary.funcs[0].body, [Instr::Call(0), Instr::Call(1), Instr::Call(3), Instr::End]);
        assert_eq!(secondary.funcs[1].body, [Instr::Call(2), Instr::Call(3), Instr::End]);
        assert_eq!(primary.tables[0].limits.min, 5);
        assert_eq!(secondary.table_types(), primary.tables);
    }

    #[test]
    fn segment_users_stay_with_their_passive_data() {
        let wasm = wasm_with_sections(&[
            type_section(&[(0, 0)]),
            function_section(&[0, 0]),
            table_section(0, None),
            memory_section(),
            export_section(&[("f", 0, 0)]),
            data_count_section(1),
            code_section(&[&[0, 0xfc, 9, 0, 0x0b], &[0, 0x0b]]),
            raw_data_section(&[passive_data_segment(b"abc")]),
        ]);
        let split = wasm_split_functions(&wasm, 0).unwrap();
        assert_eq!(split.split_count, 1);
        let primary = decode(&split.primary_wasm).unwrap();
        assert_eq!(primary.funcs[0].body, [Instr::DataDrop(0), Instr::End]);
        validate_module(&primary).unwrap();
        crate::wasm_validate(&split.secondary_wasm).unwrap();
    }

    #[test]
    fn split_creates_patch_table_and_exports_before_code() {
        let wasm = wasm_with_sections(&[
            type_section(&[(0, 0)]),
            function_section(&[0]),
            code_section(&[&[0, 0x0b]]),
        ]);
        let split = wasm_split_functions(&wasm, 0).unwrap();
        let primary = decode(&split.primary_wasm).unwrap();
        validate_module(&primary).unwrap();
        assert_eq!(primary.tables[0].limits.min, 1);
        assert!(primary.exports.iter().any(|e| e.name == "$s" && e.kind == ExternKind::Table));
        crate::wasm_validate(&split.secondary_wasm).unwrap();
    }

    #[test]
    fn split_functions_auto_target_primary_size() {
        let small_body = &[0x00, 0x0b];
        let mut large_body = vec![0x00];
        for _ in 0..250 {
            large_body.push(0x01);
        }
        large_body.push(0x20);
        large_body.push(0x00);
        large_body.push(0x0b);

        let wasm = wasm_with_sections(&[
            type_section(&[(0, 0), (1, 1)]),
            function_section(&[0, 1]),
            table_section(0, Some(0)),
            export_section(&[("main", 0x00, 0)]),
            code_section(&[small_body, &large_body]),
        ]);

        let result = wasm_split_functions_to_target_primary_size(&wasm, wasm.len() - 20).unwrap();
        assert_eq!(result.split_count, 1);
        assert_eq!(result.total_functions, 2);
        assert!(result.primary_wasm.len() < wasm.len());
        assert!(!result.secondary_wasm.is_empty());
    }

    #[test]
    fn split_functions_primary_exports_split_table() {
        let small_body = &[0x00, 0x0b];
        let mut large_body = vec![0x00];
        for _ in 0..250 {
            large_body.push(0x01);
        }
        large_body.push(0x20);
        large_body.push(0x00);
        large_body.push(0x0b);

        let wasm = wasm_with_sections(&[
            type_section(&[(0, 0), (1, 1)]),
            function_section(&[0, 1]),
            table_section(0, Some(0)),
            export_section(&[("main", 0x00, 0)]),
            code_section(&[small_body, &large_body]),
        ]);

        let result = wasm_split_functions(&wasm, 10).unwrap();
        let exports = parse_wasm_module_info(&result.primary_wasm).unwrap().exports;
        assert!(exports
            .iter()
            .any(|export| export.name == "$s" && export.kind == 0x01));
    }

    #[test]
    fn split_functions_secondary_exports_patch_slots_without_element_section() {
        let small_body = &[0x00, 0x0b];
        let mut large_body = vec![0x00];
        for _ in 0..250 {
            large_body.push(0x01);
        }
        large_body.push(0x20);
        large_body.push(0x00);
        large_body.push(0x0b);

        let wasm = wasm_with_sections(&[
            type_section(&[(0, 0), (1, 1)]),
            function_section(&[0, 1]),
            table_section(0, Some(0)),
            export_section(&[("main", 0x00, 0)]),
            code_section(&[small_body, &large_body]),
        ]);

        let result = wasm_split_functions(&wasm, 10).unwrap();
        let sections = read_wasm_sections(&result.secondary_wasm).unwrap();
        assert!(!sections.iter().any(|section| section.type_id == 9));

        let exports = parse_wasm_module_info(&result.secondary_wasm).unwrap().exports;
        assert!(exports
            .iter()
            .any(|export| export.name == "$s0" && export.kind == 0x00));
    }

    #[test]
    fn split_functions_auto_target_primary_size_cold_preserves_export_reachable_functions() {
        let main_body = &[0x00, 0x10, 0x01, 0x0b];

        let mut hot_large_body = vec![0x00];
        for _ in 0..240 {
            hot_large_body.push(0x01);
        }
        hot_large_body.push(0x0b);

        let mut cold_large_body = vec![0x00];
        for _ in 0..260 {
            cold_large_body.push(0x01);
        }
        cold_large_body.push(0x0b);

        let wasm = wasm_with_sections(&[
            type_section(&[(0, 0)]),
            function_section(&[0, 0, 0]),
            table_section(0, Some(0)),
            export_section(&[("main", 0x00, 0)]),
            code_section(&[main_body, &hot_large_body, &cold_large_body]),
        ]);

        let result =
            wasm_split_functions_to_target_primary_size_cold(&wasm, wasm.len() - 40).unwrap();
        assert_eq!(result.split_count, 1);

        let primary_info = parse_wasm_module_info(&result.primary_wasm).unwrap();
        let hot_primary_len = primary_info.code_bodies[1].end - primary_info.code_bodies[1].start;
        let cold_primary_len = primary_info.code_bodies[2].end - primary_info.code_bodies[2].start;

        assert_eq!(hot_primary_len, 244);
        assert!(cold_primary_len < 20);
    }

    #[test]
    fn split_functions_auto_target_primary_size_cold_skips_when_only_hot_functions_remain() {
        let mut main_body = vec![0x00];
        for _ in 0..260 {
            main_body.push(0x01);
        }
        main_body.push(0x0b);

        let wasm = wasm_with_sections(&[
            type_section(&[(0, 0)]),
            function_section(&[0]),
            table_section(0, Some(0)),
            export_section(&[("main", 0x00, 0)]),
            code_section(&[&main_body]),
        ]);

        let result =
            wasm_split_functions_to_target_primary_size_cold(&wasm, wasm.len() - 40).unwrap();
        assert_eq!(result.split_count, 0);
        assert!(result.secondary_wasm.is_empty());
        assert_eq!(result.primary_wasm, wasm);
    }

    #[test]
    fn split_functions_auto_target_primary_size_cold_keeps_active_element_functions_in_primary() {
        let small_body = &[0x00, 0x0b];

        let mut table_hot_large_body = vec![0x00];
        for _ in 0..240 {
            table_hot_large_body.push(0x01);
        }
        table_hot_large_body.push(0x0b);

        let mut cold_large_body = vec![0x00];
        for _ in 0..260 {
            cold_large_body.push(0x01);
        }
        cold_large_body.push(0x0b);

        let wasm = wasm_with_sections(&[
            type_section(&[(0, 0)]),
            function_section(&[0, 0, 0]),
            table_section(1, Some(1)),
            active_element_section(&[1]),
            code_section(&[small_body, &table_hot_large_body, &cold_large_body]),
        ]);

        let result =
            wasm_split_functions_to_target_primary_size_cold(&wasm, wasm.len() - 40).unwrap();
        assert_eq!(result.split_count, 1);

        let primary_info = parse_wasm_module_info(&result.primary_wasm).unwrap();
        let table_hot_primary_len =
            primary_info.code_bodies[1].end - primary_info.code_bodies[1].start;
        let cold_primary_len = primary_info.code_bodies[2].end - primary_info.code_bodies[2].start;

        assert_eq!(table_hot_primary_len, 244);
        assert!(cold_primary_len < 20);
    }

    #[test]
    fn split_functions_stub_body_structure() {
        // Test stub generation for a (i32, i32) -> i32 function
        let stub = generate_stub_body(0, 2, 5);
        // Expected: 0x00 (0 locals), 0x20 0x00 (local.get 0), 0x20 0x01 (local.get 1),
        //           0x41 0x05 (i32.const 5), 0x11 0x00 0x00 (call_indirect type=0 table=0), 0x0b (end)
        assert_eq!(stub[0], 0x00); // 0 local groups
        assert_eq!(stub[1], 0x20); // local.get
        assert_eq!(stub[2], 0x00); // param 0
        assert_eq!(stub[3], 0x20); // local.get
        assert_eq!(stub[4], 0x01); // param 1
        assert_eq!(stub[5], 0x41); // i32.const
        assert_eq!(stub[6], 0x05); // table slot 5
        assert_eq!(stub[7], 0x11); // call_indirect
        assert_eq!(stub[8], 0x00); // type index 0
        assert_eq!(stub[9], 0x00); // table index 0
        assert_eq!(stub[10], 0x0b); // end
    }

    #[test]
    fn split_functions_no_params_stub() {
        // A () -> () function stub
        let stub = generate_stub_body(2, 0, 0);
        // Expected: 0x00, 0x41 0x00, 0x11 0x02 0x00, 0x0b
        assert_eq!(stub[0], 0x00); // 0 local groups
        assert_eq!(stub[1], 0x41); // i32.const
        assert_eq!(stub[2], 0x00); // table slot 0
        assert_eq!(stub[3], 0x11); // call_indirect
        assert_eq!(stub[4], 0x02); // type index 2
        assert_eq!(stub[5], 0x00); // table index 0
        assert_eq!(stub[6], 0x0b); // end
    }

    #[test]
    fn split_functions_parse_module_info() {
        let wasm = wasm_with_sections(&[
            type_section(&[(0, 0), (1, 1)]),
            function_section(&[0, 1]),
            table_section(10, Some(20)),
            export_section(&[("f", 0x00, 0)]),
            code_section(&[&[0x00, 0x0b], &[0x00, 0x0b]]),
        ]);

        let info = parse_wasm_module_info(&wasm).unwrap();
        assert_eq!(info.types.len(), 2);
        assert_eq!(info.types[0].params.len(), 0);
        assert_eq!(info.types[0].results.len(), 0);
        assert_eq!(info.types[1].params.len(), 1);
        assert_eq!(info.types[1].results.len(), 1);
        assert_eq!(info.funcs.len(), 2);
        assert_eq!(info.tables.len(), 1);
        assert_eq!(info.exports.len(), 1);
        assert_eq!(info.exports[0].name, "f");
        assert_eq!(info.code_bodies.len(), 2);
    }
}
