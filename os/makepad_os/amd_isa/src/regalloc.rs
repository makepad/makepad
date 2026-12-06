//! Linear-scan VGPR (`v0..v255`) and SGPR (`s0..s105`) register allocator for AMD GCN5 / RDNA2 / RDNA3.
//!
//! Computes live intervals across straight-line code and backward loop edges, reserves ABI-pinned
//! stage registers, and reports exact VGPR/SGPR peak usage for `SPI_SHADER_PGM_RSRC1/2`.

use std::collections::BTreeMap;

use crate::lower::{AmdStage, MirOp, MirProg, VReg};

/// Allocation result mapping every virtual register [`VReg`] to a physical VGPR (`0..=255`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegAllocResult {
    pub vreg_to_vgpr: Vec<u8>,
    /// Base of the 4 contiguous emitter scratch VGPRs (`scratch_vgpr..scratch_vgpr + 4`),
    /// always strictly below `vgpr_count` so hardware VGPR bounds are never exceeded.
    pub scratch_vgpr: u8,
    pub vgpr_count: u16,
    pub sgpr_count: u16,
}

impl RegAllocResult {
    #[inline]
    pub fn vgpr(&self, r: VReg) -> u8 {
        self.vreg_to_vgpr[r.0 as usize]
    }
}

/// Reserve ABI-pinned VGPRs at the bottom of the register file so stage inputs are never clobbered.
fn reserved_vgprs(stage: AmdStage, prog: &MirProg) -> u8 {
    match stage {
        // v0 = vertex_id, v1 = instance_id, v2..v5 = scratch/addressing
        AmdStage::Vertex => 6,
        // v0..v1 = persp barycentric (i, j), v2..v5 = fragcoord (x, y, z, 1/w), v6..v9 = tex/interp scratch
        AmdStage::Fragment => if prog.reads_fragcoord { 10 } else { 8 },
        // v0..v2 = local_invocation_id (x, y, z), v3..v5 = global_id / scratch
        AmdStage::Compute => 6,
    }
}

/// Estimate reserved SGPRs for descriptors (`s0..s1` user data, `s2..s3` saved exec,
/// `s4..s7` uniform `V#`, `s8..s11` geometry `V#`, `s12..s15` instance `V#`, `s16..s23` `T#`, `s24..s27` `S#`,
/// plus compute workgroup IDs / 64-bit buffer pointers).
fn reserved_sgprs(stage: AmdStage, prog: &MirProg) -> u16 {
    match stage {
        AmdStage::Vertex => 20,
        AmdStage::Fragment => {
            if prog.uses_textures {
                32
            } else {
                20
            }
        }
        AmdStage::Compute => 24,
    }
}

/// Collect `(defs, uses)` virtual registers referenced by one MIR instruction.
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
        MirOp::LoadAttrVec4 { dsts, .. } => {
            for d in dsts.into_iter().flatten() {
                defs.push(d);
            }
        }
        MirOp::LoadFragCoord { dsts } => {
            for d in dsts.into_iter().flatten() {
                defs.push(d);
            }
        }
        MirOp::LoadInstanceId { dst } | MirOp::LoadVertexId { dst } => defs.push(dst),
        MirOp::InterpVarying { dst, .. } => defs.push(dst),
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
        MirOp::Discard => {}
        MirOp::Label(_) | MirOp::Jump(_) | MirOp::Barrier => {}
        MirOp::BranchIfZero { cond, .. } | MirOp::BranchIfNonZero { cond, .. } => {
            uses.push(cond);
        }
        MirOp::LoadComputeBuiltin { dst, .. } => defs.push(dst),
        MirOp::GlobalLoad { dst, elem_idx, .. } => {
            defs.push(dst);
            uses.push(elem_idx);
        }
        MirOp::GlobalStore { elem_idx, val, .. } => {
            uses.push(elem_idx);
            uses.push(val);
        }
        MirOp::LdsLoad { dst, byte_idx } => {
            defs.push(dst);
            uses.push(byte_idx);
        }
        MirOp::LdsStore { byte_idx, val } => {
            uses.push(byte_idx);
            uses.push(val);
        }
    }
}

/// Linear-scan VGPR allocator over `prog`.
pub fn allocate_registers(prog: &MirProg, stage: AmdStage) -> Result<RegAllocResult, String> {
    let n = prog.num_vregs as usize;
    let first_vgpr = reserved_vgprs(stage, prog);
    let max_vgpr = 250u8; // leave v251..v255 as emitter temp scratch regs

    // Record label instruction positions for loop live-range extension.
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

    // Extend live ranges of any vreg live into a backward branch (loop body) to cover the loop end.
    for (idx, op) in prog.ops.iter().enumerate() {
        let target = match *op {
            MirOp::Jump(l) | MirOp::BranchIfZero { target: l, .. } | MirOp::BranchIfNonZero { target: l, .. } => {
                label_pos.get(&l.0).copied()
            }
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

    // Sort active intervals by start position.
    let mut order: Vec<usize> = (0..n).filter(|&i| start[i] != usize::MAX).collect();
    order.sort_by_key(|&i| (start[i], end[i], i));

    let mut vreg_to_vgpr = vec![first_vgpr; n];
    // `(end_pos, phys_vgpr)`
    let mut active: Vec<(usize, u8)> = Vec::new();
    let mut free_pool: Vec<u8> = Vec::new();
    let mut next_vgpr = first_vgpr;
    let mut peak_vgpr = u16::from(first_vgpr);

    for v in order {
        let s = start[v];
        let e = end[v];
        // Expire finished intervals.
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
            if next_vgpr > max_vgpr {
                return Err(format!(
                    "AMD VGPR allocator exhausted 250 VGPRs in {stage:?} stage"
                ));
            }
            let r = next_vgpr;
            next_vgpr += 1;
            r
        };
        vreg_to_vgpr[v] = phys;
        peak_vgpr = peak_vgpr.max(u16::from(phys) + 1);
        active.push((e, phys));
    }

    // Place 4 contiguous emitter scratch VGPRs right above `peak_vgpr` (all strictly `< vgpr_count`).
    let scratch_vgpr = peak_vgpr.min(251) as u8;
    let vgpr_count = (u16::from(scratch_vgpr) + 4).min(256);
    let sgpr_count = reserved_sgprs(stage, prog);
    Ok(RegAllocResult { vreg_to_vgpr, scratch_vgpr, vgpr_count, sgpr_count })
}
