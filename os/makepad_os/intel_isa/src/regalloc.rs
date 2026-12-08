//! Linear-scan GRF register allocator (`r0..r127` on Gen12/Xe-HPG, `r0..r255` on Xe2)
//! with backward-edge loop live-range extension and SWSB SBID token assignment.

use std::collections::BTreeMap;

use crate::isa::IntelArch;
use crate::lower::{IntelStage, MirOp, MirProg, VReg};

/// Allocation result mapping every virtual register [`VReg`] to a physical GRF index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegAllocResult {
    pub vreg_to_grf: Vec<u8>,
    /// Base of 6 contiguous emitter scratch/message-payload GRFs (`scratch_grf..scratch_grf + 6`),
    /// strictly `< grf_count` and `< arch.max_grfs()`.
    pub scratch_grf: u8,
    /// Total GRFs allocated for this shader thread (`<= 128` Gen12/Xe-HPG, `<= 256` Xe2).
    pub grf_count: u16,
    /// Dispatch GRF start register (above `r0` thread payload header).
    pub dispatch_grf_start: u8,
    /// Per-op assigned SWSB SBID token for out-of-order `send` / `math` operations.
    pub op_sbid: Vec<Option<u8>>,
}

impl RegAllocResult {
    #[inline]
    pub fn grf(&self, r: VReg) -> u8 {
        self.vreg_to_grf[r.0 as usize]
    }
}

/// ABI-pinned low GRFs reserved for hardware thread dispatch payload.
fn reserved_grfs(stage: IntelStage, prog: &MirProg) -> u8 {
    match stage {
        // r0 = thread header, r1 = vertex_id / instance_id, r2..r3 = URB handle / payload
        IntelStage::Vertex => 4,
        // r0 = thread header, r1 = barycentric (i, j), r2..r5 = fragcoord (x,y,z,w)
        IntelStage::Fragment => if prog.reads_fragcoord { 6 } else { 4 },
        // r0 = thread header, r1..r3 = local_id / group_id / param ptr base
        IntelStage::Compute => 4,
    }
}

fn op_vregs(op: &MirOp, defs: &mut Vec<VReg>, uses: &mut Vec<VReg>) {
    match *op {
        MirOp::Const { dst, .. } => defs.push(dst),
        MirOp::Mov { dst, src } => {
            defs.push(dst);
            uses.push(src);
        }
        MirOp::Unary { dst, src, .. } => {
            defs.push(dst);
            uses.push(src);
        }
        MirOp::Binary { dst, a, b, .. } => {
            defs.push(dst);
            uses.push(a);
            uses.push(b);
        }
        MirOp::Fma { dst, a, b, c } => {
            defs.push(dst);
            uses.push(a);
            uses.push(b);
            uses.push(c);
        }
        MirOp::Select { dst, cond, a, b } => {
            defs.push(dst);
            uses.push(cond);
            uses.push(a);
            uses.push(b);
        }
        MirOp::LoadUniform { dst, .. } | MirOp::LoadParam { dst, .. } => defs.push(dst),
        MirOp::LoadAttrVec4 { dsts, .. } | MirOp::LoadFragCoord { dsts } => {
            for d in dsts.into_iter().flatten() {
                defs.push(d);
            }
        }
        MirOp::LoadVertexId { dst }
        | MirOp::LoadInstanceId { dst }
        | MirOp::InterpVarying { dst, .. }
        | MirOp::LoadComputeBuiltin { dst, .. } => defs.push(dst),
        MirOp::TexSample { coord_x, coord_y, extra, dsts, .. } => {
            uses.push(coord_x);
            uses.push(coord_y);
            if let Some(e) = extra {
                uses.push(e);
            }
            for d in dsts.into_iter().flatten() {
                defs.push(d);
            }
        }
        MirOp::Deriv { dst, src, .. } => {
            defs.push(dst);
            uses.push(src);
        }
        MirOp::ExportPos { xyzw } | MirOp::ExportParam { xyzw, .. } | MirOp::ExportMrt { rgba: xyzw, .. } => {
            for s in xyzw.into_iter().flatten() {
                uses.push(s);
            }
        }
        MirOp::Discard | MirOp::Label(_) | MirOp::Jump(_) | MirOp::Barrier => {}
        MirOp::BranchIfZero { cond, .. } | MirOp::BranchIfNonZero { cond, .. } => uses.push(cond),
        MirOp::GlobalLoad { dst, elem_idx, .. } => {
            defs.push(dst);
            uses.push(elem_idx);
        }
        MirOp::GlobalStore { elem_idx, val, .. } => {
            uses.push(elem_idx);
            uses.push(val);
        }
        MirOp::SlmLoad { dst, byte_idx } => {
            defs.push(dst);
            uses.push(byte_idx);
        }
        MirOp::SlmStore { byte_idx, val } => {
            uses.push(byte_idx);
            uses.push(val);
        }
    }
}

fn op_needs_sbid(op: &MirOp) -> bool {
    matches!(
        op,
        MirOp::LoadUniform { .. }
            | MirOp::LoadParam { .. }
            | MirOp::LoadAttrVec4 { .. }
            | MirOp::TexSample { .. }
            | MirOp::GlobalLoad { .. }
            | MirOp::GlobalStore { .. }
            | MirOp::SlmLoad { .. }
            | MirOp::SlmStore { .. }
            | MirOp::ExportPos { .. }
            | MirOp::ExportParam { .. }
            | MirOp::ExportMrt { .. }
            | MirOp::Barrier
    )
}

/// Linear-scan GRF + SWSB SBID allocator over `prog` for `arch`.
pub fn allocate_registers(
    arch: IntelArch,
    prog: &MirProg,
    stage: IntelStage,
) -> Result<RegAllocResult, String> {
    let n = prog.num_vregs as usize;
    let first_grf = reserved_grfs(stage, prog);
    let scratch_slots = 6u16;
    let max_alloc_grf = (arch.max_grfs() - scratch_slots - 1) as u8;

    let mut label_pos: BTreeMap<u32, usize> = BTreeMap::new();
    for (idx, op) in prog.ops.iter().enumerate() {
        if let MirOp::Label(lbl) = op {
            label_pos.insert(lbl.0, idx);
        }
    }

    let mut start = vec![usize::MAX; n];
    let mut end = vec![0usize; n];
    let mut defs = Vec::new();
    let mut uses = Vec::new();

    for (idx, op) in prog.ops.iter().enumerate() {
        defs.clear();
        uses.clear();
        op_vregs(op, &mut defs, &mut uses);
        for d in &defs {
            let i = d.0 as usize;
            start[i] = start[i].min(idx);
            end[i] = end[i].max(idx);
        }
        for u in &uses {
            let i = u.0 as usize;
            start[i] = start[i].min(idx);
            end[i] = end[i].max(idx);
        }
    }

    // Extend live ranges across backward branches (loops).
    for (idx, op) in prog.ops.iter().enumerate() {
        let target = match *op {
            MirOp::Jump(l)
            | MirOp::BranchIfZero { target: l, .. }
            | MirOp::BranchIfNonZero { target: l, .. } => label_pos.get(&l.0).copied(),
            _ => None,
        };
        if let Some(loop_hdr) = target {
            if loop_hdr < idx {
                for i in 0..n {
                    if start[i] <= loop_hdr && end[i] >= loop_hdr && end[i] < idx {
                        end[i] = idx;
                    }
                }
            }
        }
    }

    let mut order: Vec<usize> = (0..n).filter(|&i| start[i] != usize::MAX).collect();
    order.sort_by_key(|&i| (start[i], end[i], i));

    let mut vreg_to_grf = vec![first_grf; n];
    let mut active: Vec<(usize, u8)> = Vec::new();
    let mut free_pool: Vec<u8> = Vec::new();
    let mut next_grf = first_grf;
    let mut peak_grf = u16::from(first_grf);

    for v in order {
        let s = start[v];
        let e = end[v];
        let mut i = 0;
        while i < active.len() {
            if active[i].0 < s {
                let (_, reg) = active.swap_remove(i);
                free_pool.push(reg);
            } else {
                i += 1;
            }
        }
        free_pool.sort_unstable();
        let phys = if let Some(reused) = free_pool.first().copied() {
            free_pool.remove(0);
            reused
        } else {
            if next_grf > max_alloc_grf {
                return Err(format!(
                    "Intel GRF allocator exhausted {} GRFs in {stage:?} ({})",
                    arch.max_grfs(),
                    arch.name()
                ));
            }
            let r = next_grf;
            next_grf += 1;
            r
        };
        vreg_to_grf[v] = phys;
        peak_grf = peak_grf.max(u16::from(phys) + 1);
        active.push((e, phys));
    }

    // Round-robin SBID token assignment (`0..max_sbids`) for out-of-order `send` ops.
    let max_sbids = arch.max_sbids();
    let mut sbid_cursor = 0u8;
    let mut op_sbid = Vec::with_capacity(prog.ops.len());
    for op in &prog.ops {
        if op_needs_sbid(op) {
            op_sbid.push(Some(sbid_cursor));
            sbid_cursor = (sbid_cursor + 1) % max_sbids;
        } else {
            op_sbid.push(None);
        }
    }

    let scratch_grf = peak_grf.min(arch.max_grfs() - scratch_slots) as u8;
    let grf_count = (u16::from(scratch_grf) + scratch_slots).min(arch.max_grfs());
    Ok(RegAllocResult {
        vreg_to_grf,
        scratch_grf,
        grf_count,
        dispatch_grf_start: 2,
        op_sbid,
    })
}
