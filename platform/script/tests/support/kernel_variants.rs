//! Pipeline specializations shared by target emission and binary round trips.

use makepad_script::*;

pub const ATOMICS: &str = r#"{
        workgroup_size: 32
        dst: shader.buffer_rw(f32)
        tmp: shader.workgroup(f32, 1)
        main: fn() {
            atomic_add(self.tmp[0], 1.0)
            subgroup_barrier()
            atomic_add(self.dst[0], self.tmp[0])
        }
    }"#;

pub const WG: &str = "workgroup_size";
// Every kernel the hosts dispatch, with the pipeline constants they specialize.
pub const CASES: &[(&str, &[(&str, u32)])] = &[
    ("norm", &[]), ("layer_norm", &[]), ("rms_norm_mul_4d", &[]), ("softmax_mask", &[]), ("rope_multi", &[]),
    ("unary", &[]), ("unary_mul_strided", &[]), ("glu", &[]), ("binary_4d", &[]), ("ssm_conv", &[]),
    ("gated_delta_net", &[]), ("gated_delta_net_checkpoints", &[]), ("gated_delta_net_v4", &[]),
    ("gated_delta_net_v4_checkpoints", &[]), ("gdn_legacy", &[]),
    ("norm_v4", &[]), ("norm_v4", &[(WG, 32), ("simd32", 1)]), ("norm_v4", &[(WG, 256), ("simd32", 1), ("l2_const", 1)]),
    ("norm_v4", &[(WG, 1024), ("simd32", 1)]),
    ("layer_norm_v4", &[]), ("layer_norm_v4", &[(WG, 32), ("simd32", 1)]), ("layer_norm_v4", &[(WG, 1024), ("simd32", 1)]),
    ("rms_norm_mul_4d_v4", &[]), ("rms_norm_mul_4d_v4", &[(WG, 1024), ("simd32", 1), ("has_add_const", 1)]),
    ("rms_norm_mul_4d_v4", &[(WG, 32), ("simd32", 1), ("has_add_const", 1), ("mul_row_bc", 1), ("add_row_bc", 1)]),
    ("softmax_mask_v4", &[]), ("softmax_mask_v4", &[(WG, 32), ("simd32", 1)]),
    ("softmax_mask_v4", &[(WG, 256), ("simd32", 1), ("has_mask_const", 0)]),
    ("glu_v4", &[("op", 0)]), ("glu_v4", &[("op", 1)]), ("glu_v4", &[("op", 2)]), ("glu_v4", &[("op", 4)]),
    ("glu_v4", &[("op", 5)]), ("unary_v4", &[("op", 10)]), ("unary_v4", &[("op", 16)]), ("unary_v4", &[("op", 15)]),
    ("binary_v4", &[("op", 0)]), ("binary_v4", &[("op", 1)]), ("binary_v4", &[("op", 2)]),
    ("binary_v4", &[("op", 3), (WG, 32), ("b_col_bc", 1)]),
    ("ssm_conv_batched", &[("silu", 0)]), ("ssm_conv_batched", &[("silu", 1)]), ("ssm_conv_batched", &[("conv4", 0)]),
    ("gated_delta_net", &[("simd32", 1)]), ("gated_delta_net_v4", &[("simd32", 1), ("gate_mode", 1)]),
    ("gated_delta_net_v4_checkpoints", &[("simd32", 1), ("gate_mode", 2)]),
    ("gated_delta_net_v4_vecg", &[("simd32", 1)]), ("gated_delta_net_v4_vecg_checkpoints", &[("simd32", 1)]),
    ("gated_delta_net_v4_vecg", &[]),
];

pub fn specialize(vm: &mut ScriptVm, root: ScriptObject, name: &str, consts: &[(&str, u32)]) -> ScriptObject {
    let base = vm.heap().value(root, LiveId::from_str(name).into(), NoTrap).as_object()
        .unwrap_or_else(|| panic!("no kernel {name}"));
    if consts.is_empty() { base } else {
        let obj = vm.heap_mut().new_with_proto(base.into());
        for &(field, value) in consts {
            vm.heap_mut().set_value(obj, LiveId::from_str(field).into(), (value as f64).into(), NoTrap);
        }
        obj
    }
}
