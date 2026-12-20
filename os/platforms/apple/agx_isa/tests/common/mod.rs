// SPDX-License-Identifier: MIT OR Apache-2.0
#![forbid(unsafe_code)]

use apple_agx::apple9::compute_isa::{validate_apple9_compute_stage, ComputeInstruction};
use apple_agx::apple9::isa::apple9_stage_stats;
use makepad_os_gpu_exec::{KernelMeta, NativeKernel};

/// Check the complete stage, then independently recover and round-trip each
/// instruction. The public decoder takes exactly one canonical instruction.
pub fn decode(kernel: &NativeKernel) -> Vec<ComputeInstruction> {
    let KernelMeta::AgxLaunch { resource_count, .. } = kernel.meta else {
        panic!("expected an Apple9 launch");
    };
    validate_apple9_compute_stage(&kernel.code, usize::from(resource_count)).unwrap();
    let stats = apple9_stage_stats(&kernel.code).unwrap();
    let body = &kernel.code[..stats.body_bytes];
    let mut ops = Vec::with_capacity(stats.instructions);
    let mut encoded = Vec::with_capacity(body.len());
    while encoded.len() < body.len() {
        let rest = &body[encoded.len()..];
        let op = (2..=14).step_by(2)
            .find_map(|n| ComputeInstruction::decode(rest.get(..n)?).ok())
            .unwrap_or_else(|| panic!("undecodable Apple9 instruction at byte {}", encoded.len()));
        op.push(&mut encoded).unwrap();
        ops.push(op);
    }
    assert_eq!(encoded, body);
    assert_eq!(ops.len(), stats.instructions);
    assert_eq!(ops.last(), Some(&ComputeInstruction::Stop));
    ops
}
