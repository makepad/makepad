use crate::heap::*;
use crate::makepad_live_id::live_id::*;
use crate::mod_pod::ScriptPodBuiltins;
use crate::native::*;
use crate::numeric::NumericValue;
use crate::suggest::format_pod_type_from_builtins;
use crate::trap::*;
use crate::value::*;
use crate::vm::*;
use crate::*;
use makepad_math::{Mat4f, Vec2f, Vec3f, Vec4f};

// Helper trait to add vm-based conversion methods for NumericValue
trait NumericValueVmExt {
    fn from_script_value_vm(vm: &mut ScriptVm, value: ScriptValue) -> NumericValue;
    fn to_script_value_vm(self, vm: &mut ScriptVm) -> ScriptValue;
}

impl NumericValueVmExt for NumericValue {
    fn from_script_value_vm(vm: &mut ScriptVm, value: ScriptValue) -> NumericValue {
        NumericValue::from_script_value_heap(&vm.bx.heap, value, vm.bx.threads.cur_ref().trap.ip)
    }

    fn to_script_value_vm(self, vm: &mut ScriptVm) -> ScriptValue {
        self.to_script_value_heap(&mut vm.bx.heap, &vm.bx.code)
    }
}

pub fn define_shader_builtins(
    heap: &mut ScriptHeap,
    math: ScriptObject,
    native: &mut ScriptNative,
) {
    // constants
    let consts = [
        (id_lut!(PI), 3.141592653589793),
        (id_lut!(TAU), 6.283185307179586),
        (id_lut!(E), 2.718281828459045),
        (id_lut!(LN2), 0.6931471805599453),
        (id_lut!(LN10), 2.302585092994046),
        (id_lut!(LOG2E), 1.4426950408889634),
        (id_lut!(LOG10E), 0.4342944819032518),
        (id_lut!(SQRT1_2), 0.70710678118654757),
        (id_lut!(TORAD), 0.017453292519943295),
        (id_lut!(GOLDEN), 1.618033988749895),
    ];
    for (id, val) in consts {
        heap.set_value_def(math, id.into(), (val).into());
    }
    // 1 argument functions - support f64, Vec2f, Vec3f, Vec4f, Color
    native.add_method(
        heap,
        math,
        id_lut!(abs),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(|v: f32| v.abs(), |v: f64| v.abs())
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(acos),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(
                    makepad_math::deterministic::acos,
                    makepad_math::deterministic_f64::acos,
                )
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(acosh),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(
                    makepad_math::deterministic::acosh,
                    makepad_math::deterministic_f64::acosh,
                )
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(asin),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(
                    makepad_math::deterministic::asin,
                    makepad_math::deterministic_f64::asin,
                )
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(asinh),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(
                    makepad_math::deterministic::asinh,
                    makepad_math::deterministic_f64::asinh,
                )
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(atan),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(
                    makepad_math::deterministic::atan,
                    makepad_math::deterministic_f64::atan,
                )
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(atan2),
        script_args!(y = 0.0, x = 0.0),
        |vm, args| {
            let y_val = vm
                .bx
                .heap
                .value(args, id!(y).into(), vm.bx.threads.cur_ref().trap.pass());
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            let y_nv = NumericValue::from_script_value_vm(vm, y_val);
            let x_nv = NumericValue::from_script_value_vm(vm, x_val);
            // atan2 computes atan(y/x) with correct quadrant
            y_nv.zip_num(
                x_nv,
                makepad_math::deterministic::atan2,
                makepad_math::deterministic_f64::atan2,
            ).to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(atanh),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(
                    makepad_math::deterministic::atanh,
                    makepad_math::deterministic_f64::atanh,
                )
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(ceil),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(|v: f32| v.ceil(), |v: f64| v.ceil())
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(cos),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(
                    makepad_math::deterministic::cos,
                    makepad_math::deterministic_f64::cos,
                )
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(cosh),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(
                    makepad_math::deterministic::cosh,
                    makepad_math::deterministic_f64::cosh,
                )
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(degrees),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(|v: f32| v.to_degrees(), |v: f64| v.to_degrees())
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(exp),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(
                    makepad_math::deterministic::exp,
                    makepad_math::deterministic_f64::exp,
                )
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(exp2),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(
                    makepad_math::deterministic::exp2,
                    makepad_math::deterministic_f64::exp2,
                )
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(floor),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(|v: f32| v.floor(), |v: f64| v.floor())
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(fract),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(|v: f32| v.fract(), |v: f64| v.fract())
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(inverseSqrt),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(|v: f32| makepad_math::deterministic::sqrt(v).recip(), |v: f64| v.sqrt().recip())
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(inverse),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            match NumericValue::from_script_value_vm(vm, x_val) {
                NumericValue::Mat4(m) => {
                    NumericValue::Mat4(Mat4f { v: m }.invert().v).to_script_value_vm(vm)
                }
                other => other.to_script_value_vm(vm),
            }
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(length),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            let nv = NumericValue::from_script_value_vm(vm, x_val);
            // length returns a scalar for vectors
            ScriptValue::from_f64(nv.length())
        },
    );
    // lerp(a, b, t) — the GDScript spelling; identical to mix. Works for
    // scalars and vectors (component-wise with scalar t).
    native.add_method(
        heap,
        math,
        id_lut!(lerp),
        script_args!(a = 0.0, b = 0.0, t = 0.0),
        |vm, args| {
            let trap = vm.bx.threads.cur_ref().trap.pass();
            let a_val = vm.bx.heap.value(args, id!(a).into(), trap);
            let b_val = vm.bx.heap.value(args, id!(b).into(), trap);
            let t_val = vm.bx.heap.value(args, id!(t).into(), trap);
            let ip = vm.bx.threads.cur_ref().trap.ip;
            let a_nv = NumericValue::from_script_value_heap(&vm.bx.heap, a_val, ip);
            let b_nv = NumericValue::from_script_value_heap(&vm.bx.heap, b_val, ip);
            let t = vm.bx.heap.cast_to_f64(t_val, ip);
            a_nv.mix_scalar(b_nv, t)
                .to_script_value_heap(&mut vm.bx.heap, &vm.bx.code)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(log),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(
                    makepad_math::deterministic::ln,
                    makepad_math::deterministic_f64::ln,
                )
                .to_script_value_vm(vm)
        },
    );
    // `ln`: the natural log by its other name (the same function).
    let ln = heap.value(math, id!(log).into(), NoTrap);
    heap.set_value_def(math, id_lut!(ln).into(), ln);
    native.add_method(
        heap,
        math,
        id_lut!(log2),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(
                    makepad_math::deterministic::log2,
                    makepad_math::deterministic_f64::log2,
                )
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(radians),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(|v: f32| v.to_radians(), |v: f64| v.to_radians())
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(round),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(|v: f32| v.round(), |v: f64| v.round())
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(sign),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(
                    |v: f32| if v > 0.0 { 1.0 } else if v < 0.0 { -1.0 } else { 0.0 },
                    |v: f64| if v > 0.0 { 1.0 } else if v < 0.0 { -1.0 } else { 0.0 },
                )
                .to_script_value_vm(vm)
        },
    );
    // sin is already in mod_math but we can overwrite or duplicate here, the user asked to add to math_module
    native.add_method(
        heap,
        math,
        id_lut!(sin),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(
                    makepad_math::deterministic::sin,
                    makepad_math::deterministic_f64::sin,
                )
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(sinh),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(
                    makepad_math::deterministic::sinh,
                    makepad_math::deterministic_f64::sinh,
                )
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(sqrt),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(makepad_math::deterministic::sqrt, |v: f64| v.sqrt())
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(tan),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(
                    makepad_math::deterministic::tan,
                    makepad_math::deterministic_f64::tan,
                )
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(tanh),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(
                    makepad_math::deterministic::tanh,
                    makepad_math::deterministic_f64::tanh,
                )
                .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(trunc),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            NumericValue::from_script_value_vm(vm, x_val)
                .map_num(|v: f32| v.trunc(), |v: f64| v.trunc())
                .to_script_value_vm(vm)
        },
    );

    // Derivative functions (shader-only, return 0.0 in script runtime)
    native.add_method(
        heap,
        math,
        id_lut!(dFdx),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            // Return zero with same type as input
            let nv = NumericValue::from_script_value_vm(vm, x_val);
            nv.zero_like().to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(dFdy),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            // Return zero with same type as input
            let nv = NumericValue::from_script_value_vm(vm, x_val);
            nv.zero_like().to_script_value_vm(vm)
        },
    );

    // Compute kernel builtins (shader-only; the script runtime gets zeros).
    for name in [id_lut!(coopmat_len), id_lut!(coopmat_row_sum)] {
        native.add_method(heap, math, name, script_args!(a = NIL), |_vm, _args| ScriptValue::NIL);
    }
    for name in [
        id_lut!(coopmat_fill), id_lut!(coopmat_convert), id_lut!(coopmat_scale), id_lut!(coopmat_get),
        id_lut!(coopmat_row_of), id_lut!(coopmat_col_of), id_lut!(coopmat_row_max),
        id_lut!(coopmat_row_scale), id_lut!(coopmat_repack_c_to_a),
    ] {
        native.add_method(heap, math, name, script_args!(a = NIL, b = NIL), |_vm, _args| ScriptValue::NIL);
    }
    for name in [id_lut!(coopmat_mul_add), id_lut!(coopmat_set)] {
        native.add_method(heap, math, name, script_args!(a = NIL, b = NIL, c = NIL), |_vm, _args| ScriptValue::NIL);
    }
    native.add_method(heap, math, id_lut!(coopmat_mul_add_scaled),
        script_args!(a = NIL, b = NIL, c = NIL, scale_a = NIL, scale_b = NIL, scale_fmt = NIL),
        |_vm, _args| ScriptValue::NIL);
    for name in [id_lut!(coopmat_load), id_lut!(coopmat_store)] {
        native.add_method(heap, math, name, script_args!(a = NIL, b = NIL, stride = NIL, layout = NIL), |_vm, _args| ScriptValue::NIL);
    }
    for name in [
        id_lut!(global_id), id_lut!(local_id), id_lut!(group_id), id_lut!(group_count),
    ] {
        native.add_method(heap, math, name, script_args!(), |_vm, _args| ScriptValue::NIL);
    }
    for name in [
        id_lut!(local_index), id_lut!(subgroup_size), id_lut!(subgroup_lane), id_lut!(subgroup_id),
    ] {
        native.add_method(heap, math, name, script_args!(), |_vm, _args| ScriptValue::from(0u32));
    }
    native.add_method(heap, math, id_lut!(barrier), script_args!(), |_vm, _args| ScriptValue::NIL);
    native.add_method(heap, math, id_lut!(workgroup_barrier), script_args!(), |_vm, _args| ScriptValue::NIL);
    for name in [
        id_lut!(subgroup_add), id_lut!(subgroup_min), id_lut!(subgroup_max), id_lut!(subgroup_first),
    ] {
        native.add_method(heap, math, name, script_args!(x = 0.0), |vm, args| {
            vm.bx.heap.value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass())
        });
    }
    for name in [id_lut!(subgroup_shuffle), id_lut!(subgroup_shuffle_xor), id_lut!(subgroup_shuffle_down), id_lut!(subgroup_shuffle_up)] {
        native.add_method(heap, math, name, script_args!(x = 0.0, lane = 0.0), |vm, args| {
            vm.bx.heap.value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass())
        });
    }
    native.add_method(heap, math, id_lut!(pack_half2), script_args!(v = NIL), |_vm, _args| ScriptValue::from(0u32));
    native.add_method(heap, math, id_lut!(unpack_half2), script_args!(u = 0.0), |_vm, _args| ScriptValue::NIL);
    native.add_method(heap, math, id_lut!(extract_bits), script_args!(x = 0.0, offset = 0.0, count = 0.0), |_vm, _args| ScriptValue::from(0u32));
    native.add_method(heap, math, id_lut!(dot4_u8), script_args!(a = 0.0, b = 0.0), |_vm, _args| ScriptValue::from(0u32));
    for name in [id_lut!(atomic_add), id_lut!(atomic_min), id_lut!(atomic_max), id_lut!(atomic_exch)] {
        native.add_method(heap, math, name, script_args!(x = 0.0, v = 0.0), |vm, args| {
            vm.bx.heap.value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass())
        });
    }

    for name in [
        id_lut!(subgroup_barrier), id_lut!(async_commit), id_lut!(async_wait_all),
    ] {
        native.add_method(heap, math, name, script_args!(), |_vm, _args| ScriptValue::NIL);
    }
    for name in [
        id_lut!(erf), id_lut!(isnan), id_lut!(isinf), id_lut!(popcount),
        id_lut!(clz), id_lut!(bitreverse), id_lut!(f32_to_bf16_rn), id_lut!(f32_to_bf16_trunc),
        id_lut!(pack_bf16x2), id_lut!(unpack_bf16x2), id_lut!(pack_f8e4m3x2), id_lut!(unpack_f8e4m3x2),
        id_lut!(pack_f4e2m1x2), id_lut!(unpack_f4e2m1x2), id_lut!(subgroup_ballot), id_lut!(subgroup_all),
        id_lut!(subgroup_any), id_lut!(async_wait),
    ] {
        native.add_method(heap, math, name, script_args!(x = NIL), |_vm, _args| ScriptValue::NIL);
    }
    for name in [
        id_lut!(mul_hi), id_lut!(dot4_i8), id_lut!(dot4_u8_i8),
    ] {
        native.add_method(heap, math, name, script_args!(a = NIL, b = NIL), |_vm, _args| ScriptValue::NIL);
    }
    native.add_method(heap, math, id_lut!(byte_perm), script_args!(a = NIL, b = NIL, selector = NIL), |_vm, _args| ScriptValue::NIL);
    native.add_method(heap, math, id_lut!(atomic_cas), script_args!(place = NIL, expected = NIL, desired = NIL), |_vm, _args| ScriptValue::NIL);
    for name in [
        id_lut!(async_copy_8), id_lut!(async_copy_16),
    ] {
        native.add_method(heap, math, name, script_args!(dst = NIL, src = NIL, bytes = NIL), |_vm, _args| ScriptValue::NIL);
    }

    // Draw-local retained-instance ordinal; no instance-buffer storage.
    native.add_method(
        heap,
        math,
        id_lut!(instance_index),
        script_args!(),
        |_vm, _args| ScriptValue::from(0u32),
    );

    // discard() - fragment shader only, discards the current fragment (shader-only, no-op in script runtime)
    native.add_method(
        heap,
        math,
        id_lut!(discard),
        script_args!(),
        |_vm, _args| ScriptValue::NIL,
    );

    // Bitcast helpers for shader code. These are primarily intended for shader use,
    // but we provide scalar runtime behavior so expressions can still evaluate.
    native.add_method(
        heap,
        math,
        id_lut!(asuint),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            if let Some(v) = x_val.as_u32() {
                return ScriptValue::from_u32(v);
            }
            if let Some(v) = x_val.as_i32() {
                return ScriptValue::from_u32(v as u32);
            }
            if let Some(v) = x_val.as_f32() {
                return ScriptValue::from_u32(v.to_bits());
            }
            if let Some(v) = x_val.as_f16() {
                return ScriptValue::from_u32(v.to_bits());
            }
            let f = vm
                .bx
                .heap
                .cast_to_f64(x_val, vm.bx.threads.cur_ref().trap.ip) as f32;
            ScriptValue::from_u32(f.to_bits())
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(asint),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            if let Some(v) = x_val.as_i32() {
                return ScriptValue::from_i32(v);
            }
            if let Some(v) = x_val.as_u32() {
                return ScriptValue::from_i32(v as i32);
            }
            if let Some(v) = x_val.as_f32() {
                return ScriptValue::from_i32(v.to_bits() as i32);
            }
            if let Some(v) = x_val.as_f16() {
                return ScriptValue::from_i32(v.to_bits() as i32);
            }
            let f = vm
                .bx
                .heap
                .cast_to_f64(x_val, vm.bx.threads.cur_ref().trap.ip) as f32;
            ScriptValue::from_i32(f.to_bits() as i32)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(asfloat),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            if let Some(v) = x_val.as_f32() {
                return ScriptValue::from_f32(v);
            }
            if let Some(v) = x_val.as_u32() {
                return ScriptValue::from_f32(f32::from_bits(v));
            }
            if let Some(v) = x_val.as_i32() {
                return ScriptValue::from_f32(f32::from_bits(v as u32));
            }
            let f = vm
                .bx
                .heap
                .cast_to_f64(x_val, vm.bx.threads.cur_ref().trap.ip) as f32;
            ScriptValue::from_f32(f)
        },
    );

    // 2 argument functions - support f64, Vec2f, Vec3f, Vec4f, Color
    native.add_method(
        heap,
        math,
        id_lut!(atan2),
        script_args!(y = 0.0, x = 0.0),
        |vm, args| {
            let y_val = vm
                .bx
                .heap
                .value(args, id!(y).into(), vm.bx.threads.cur_ref().trap.pass());
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            let y_nv = NumericValue::from_script_value_vm(vm, y_val);
            let x_nv = NumericValue::from_script_value_vm(vm, x_val);
            y_nv.zip_num(
                x_nv,
                makepad_math::deterministic::atan2,
                makepad_math::deterministic_f64::atan2,
            ).to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(distance),
        script_args!(x = 0.0, y = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            let y_val = vm
                .bx
                .heap
                .value(args, id!(y).into(), vm.bx.threads.cur_ref().trap.pass());
            let x_nv = NumericValue::from_script_value_vm(vm, x_val);
            let y_nv = NumericValue::from_script_value_vm(vm, y_val);
            // distance returns a scalar (length of difference)
            let diff = x_nv.zip_num(y_nv, |a: f32, b: f32| a - b, |a: f64, b: f64| a - b);
            ScriptValue::from_f64(diff.length())
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(dot),
        script_args!(x = 0.0, y = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            let y_val = vm
                .bx
                .heap
                .value(args, id!(y).into(), vm.bx.threads.cur_ref().trap.pass());
            let x_nv = NumericValue::from_script_value_vm(vm, x_val);
            let y_nv = NumericValue::from_script_value_vm(vm, y_val);
            // dot returns a scalar (sum of component-wise products)
            ScriptValue::from_f64(x_nv.dot(y_nv))
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(normalize),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            let nv = NumericValue::from_script_value_vm(vm, x_val);
            // normalize returns a unit vector in the same direction
            nv.normalize().to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(cross),
        script_args!(x = 0.0, y = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            let y_val = vm
                .bx
                .heap
                .value(args, id!(y).into(), vm.bx.threads.cur_ref().trap.pass());
            let x_nv = NumericValue::from_script_value_vm(vm, x_val);
            let y_nv = NumericValue::from_script_value_vm(vm, y_val);
            // cross product (only defined for vec3)
            x_nv.cross(y_nv).to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(max),
        script_args!(x = 0.0, y = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            let y_val = vm
                .bx
                .heap
                .value(args, id!(y).into(), vm.bx.threads.cur_ref().trap.pass());
            let x_nv = NumericValue::from_script_value_vm(vm, x_val);
            let y_nv = NumericValue::from_script_value_vm(vm, y_val);
            x_nv.zip_num(y_nv, |a: f32, b: f32| a.max(b), |a: f64, b: f64| a.max(b)).to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(min),
        script_args!(x = 0.0, y = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            let y_val = vm
                .bx
                .heap
                .value(args, id!(y).into(), vm.bx.threads.cur_ref().trap.pass());
            let x_nv = NumericValue::from_script_value_vm(vm, x_val);
            let y_nv = NumericValue::from_script_value_vm(vm, y_val);
            x_nv.zip_num(y_nv, |a: f32, b: f32| a.min(b), |a: f64, b: f64| a.min(b)).to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(pow),
        script_args!(x = 0.0, y = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            let y_val = vm
                .bx
                .heap
                .value(args, id!(y).into(), vm.bx.threads.cur_ref().trap.pass());
            let x_nv = NumericValue::from_script_value_vm(vm, x_val);
            let y_nv = NumericValue::from_script_value_vm(vm, y_val);
            x_nv.zip_num(
                y_nv,
                makepad_math::deterministic::pow,
                makepad_math::deterministic_f64::pow,
            ).to_script_value_vm(vm)
        },
    );
    // Packed-attribute unpackers: two f16s / four unorm8s bitcast into one
    // f32 slot. CPU impls mirror the GPU helpers bit-exactly for the
    // Rust shader runtime.
    native.add_method(
        heap,
        math,
        id_lut!(unpack2f16),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            let bits = (x_val.as_f64().unwrap_or(0.0) as f32).to_bits();
            let decode = |h: u32| -> f32 {
                let sign = ((h >> 15) & 1) << 31;
                let exp = (h >> 10) & 0x1f;
                let frac = h & 0x3ff;
                let bits32 = if exp == 0 {
                    if frac == 0 {
                        sign
                    } else {
                        let mut exp = 127 - 15 + 1;
                        let mut frac = frac;
                        while frac & 0x400 == 0 {
                            frac <<= 1;
                            exp -= 1;
                        }
                        sign | ((exp as u32) << 23) | ((frac & 0x3ff) << 13)
                    }
                } else if exp == 0x1f {
                    sign | 0x7f80_0000 | (frac << 13)
                } else {
                    sign | ((exp + 127 - 15) << 23) | (frac << 13)
                };
                f32::from_bits(bits32)
            };
            NumericValue::Vec2(Vec2f {
                x: decode(bits & 0xffff),
                y: decode(bits >> 16),
            })
            .to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(unpack4u8),
        script_args!(x = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            let bits = (x_val.as_f64().unwrap_or(0.0) as f32).to_bits();
            NumericValue::Vec4(Vec4f {
                x: (bits & 0xff) as f32 / 255.0,
                y: ((bits >> 8) & 0xff) as f32 / 255.0,
                z: ((bits >> 16) & 0xff) as f32 / 255.0,
                w: ((bits >> 24) & 0xff) as f32 / 255.0,
            })
            .to_script_value_vm(vm)
        },
    );
    // modf (fmod) - float modulo
    native.add_method(
        heap,
        math,
        id_lut!(modf),
        script_args!(x = 0.0, y = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            let y_val = vm
                .bx
                .heap
                .value(args, id!(y).into(), vm.bx.threads.cur_ref().trap.pass());
            let x_nv = NumericValue::from_script_value_vm(vm, x_val);
            let y_nv = NumericValue::from_script_value_vm(vm, y_val);
            x_nv.zip_num(y_nv, |a: f32, b: f32| a % b, |a: f64, b: f64| a % b).to_script_value_vm(vm)
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(step),
        script_args!(edge = 0.0, x = 0.0),
        |vm, args| {
            let edge_val =
                vm.bx
                    .heap
                    .value(args, id!(edge).into(), vm.bx.threads.cur_ref().trap.pass());
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            let x_nv = NumericValue::from_script_value_vm(vm, x_val);
            // step can have scalar edge or matching type edge
            if let Some(edge_f) = edge_val.as_f64() {
                NumericValue::step_scalar(edge_f, x_nv).to_script_value_vm(vm)
            } else {
                let edge_nv = NumericValue::from_script_value_vm(vm, edge_val);
                edge_nv
                    .zip_num(x_nv, |e: f32, x: f32| if x < e { 0.0 } else { 1.0 }, |e: f64, x: f64| if x < e { 0.0 } else { 1.0 })
                    .to_script_value_vm(vm)
            }
        },
    );

    // 3 argument functions - support f64, Vec2f, Vec3f, Vec4f, Color
    native.add_method(
        heap,
        math,
        id_lut!(clamp),
        script_args!(x = 0.0, min = 0.0, max = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            let min_val =
                vm.bx
                    .heap
                    .value(args, id!(min).into(), vm.bx.threads.cur_ref().trap.pass());
            let max_val =
                vm.bx
                    .heap
                    .value(args, id!(max).into(), vm.bx.threads.cur_ref().trap.pass());
            let x_nv = NumericValue::from_script_value_vm(vm, x_val);
            // clamp can have scalar min/max or matching type
            if let (Some(min_f), Some(max_f)) = (min_val.as_f64(), max_val.as_f64()) {
                x_nv.clamp_scalar(min_f, max_f).to_script_value_vm(vm)
            } else {
                let min_nv = NumericValue::from_script_value_vm(vm, min_val);
                let max_nv = NumericValue::from_script_value_vm(vm, max_val);
                x_nv.zip_num(min_nv, |x: f32, m: f32| x.max(m), |x: f64, m: f64| x.max(m))
                    .zip_num(max_nv, |x: f32, m: f32| x.min(m), |x: f64, m: f64| x.min(m))
                    .to_script_value_vm(vm)
            }
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(mix),
        script_args!(x = 0.0, y = 0.0, a = 0.0),
        |vm, args| {
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            let y_val = vm
                .bx
                .heap
                .value(args, id!(y).into(), vm.bx.threads.cur_ref().trap.pass());
            let a_val = vm
                .bx
                .heap
                .value(args, id!(a).into(), vm.bx.threads.cur_ref().trap.pass());
            let x_nv = NumericValue::from_script_value_vm(vm, x_val);
            let y_nv = NumericValue::from_script_value_vm(vm, y_val);
            // mix typically has scalar alpha, but can also have matching type alpha
            if let Some(a_f) = a_val.as_f64() {
                x_nv.mix_scalar(y_nv, a_f).to_script_value_vm(vm)
            } else {
                let a_nv = NumericValue::from_script_value_vm(vm, a_val);
                // Component-wise mix
                match (x_nv, y_nv, a_nv) {
                    (NumericValue::Vec2(x), NumericValue::Vec2(y), NumericValue::Vec2(a)) => {
                        NumericValue::Vec2(Vec2f {
                            x: x.x * (1.0 - a.x) + y.x * a.x,
                            y: x.y * (1.0 - a.y) + y.y * a.y,
                        })
                        .to_script_value_vm(vm)
                    }
                    (NumericValue::Vec3(x), NumericValue::Vec3(y), NumericValue::Vec3(a)) => {
                        NumericValue::Vec3(Vec3f {
                            x: x.x * (1.0 - a.x) + y.x * a.x,
                            y: x.y * (1.0 - a.y) + y.y * a.y,
                            z: x.z * (1.0 - a.z) + y.z * a.z,
                        })
                        .to_script_value_vm(vm)
                    }
                    (NumericValue::Vec4(x), NumericValue::Vec4(y), NumericValue::Vec4(a)) => {
                        NumericValue::Vec4(Vec4f {
                            x: x.x * (1.0 - a.x) + y.x * a.x,
                            y: x.y * (1.0 - a.y) + y.y * a.y,
                            z: x.z * (1.0 - a.z) + y.z * a.z,
                            w: x.w * (1.0 - a.w) + y.w * a.w,
                        })
                        .to_script_value_vm(vm)
                    }
                    (NumericValue::Color(x), NumericValue::Color(y), NumericValue::Color(a)) => {
                        NumericValue::Color(Vec4f {
                            x: x.x * (1.0 - a.x) + y.x * a.x,
                            y: x.y * (1.0 - a.y) + y.y * a.y,
                            z: x.z * (1.0 - a.z) + y.z * a.z,
                            w: x.w * (1.0 - a.w) + y.w * a.w,
                        })
                        .to_script_value_vm(vm)
                    }
                    _ => {
                        // Fallback: treat alpha as scalar
                        let a_f = match a_nv {
                            NumericValue::F64(v) => v,
                            _ => 0.5, // Default alpha
                        };
                        x_nv.mix_scalar(y_nv, a_f).to_script_value_vm(vm)
                    }
                }
            }
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(smoothstep),
        script_args!(e0 = 0.0, e1 = 0.0, x = 0.0),
        |vm, args| {
            let e0_val =
                vm.bx
                    .heap
                    .value(args, id!(e0).into(), vm.bx.threads.cur_ref().trap.pass());
            let e1_val =
                vm.bx
                    .heap
                    .value(args, id!(e1).into(), vm.bx.threads.cur_ref().trap.pass());
            let x_val = vm
                .bx
                .heap
                .value(args, id!(x).into(), vm.bx.threads.cur_ref().trap.pass());
            let x_nv = NumericValue::from_script_value_vm(vm, x_val);
            // smoothstep can have scalar edges or matching type edges
            if let (Some(e0_f), Some(e1_f)) = (e0_val.as_f64(), e1_val.as_f64()) {
                NumericValue::smoothstep_scalar(e0_f, e1_f, x_nv).to_script_value_vm(vm)
            } else {
                let e0_nv = NumericValue::from_script_value_vm(vm, e0_val);
                let e1_nv = NumericValue::from_script_value_vm(vm, e1_val);
                // Component-wise smoothstep
                match (e0_nv, e1_nv, x_nv) {
                    (NumericValue::Vec2(e0), NumericValue::Vec2(e1), NumericValue::Vec2(x)) => {
                        let smoothstep_f = |e0: f32, e1: f32, x: f32| {
                            let t = ((x - e0) / (e1 - e0)).max(0.0).min(1.0);
                            t * t * (3.0 - 2.0 * t)
                        };
                        NumericValue::Vec2(Vec2f {
                            x: smoothstep_f(e0.x, e1.x, x.x),
                            y: smoothstep_f(e0.y, e1.y, x.y),
                        })
                        .to_script_value_vm(vm)
                    }
                    (NumericValue::Vec3(e0), NumericValue::Vec3(e1), NumericValue::Vec3(x)) => {
                        let smoothstep_f = |e0: f32, e1: f32, x: f32| {
                            let t = ((x - e0) / (e1 - e0)).max(0.0).min(1.0);
                            t * t * (3.0 - 2.0 * t)
                        };
                        NumericValue::Vec3(Vec3f {
                            x: smoothstep_f(e0.x, e1.x, x.x),
                            y: smoothstep_f(e0.y, e1.y, x.y),
                            z: smoothstep_f(e0.z, e1.z, x.z),
                        })
                        .to_script_value_vm(vm)
                    }
                    (NumericValue::Vec4(e0), NumericValue::Vec4(e1), NumericValue::Vec4(x)) => {
                        let smoothstep_f = |e0: f32, e1: f32, x: f32| {
                            let t = ((x - e0) / (e1 - e0)).max(0.0).min(1.0);
                            t * t * (3.0 - 2.0 * t)
                        };
                        NumericValue::Vec4(Vec4f {
                            x: smoothstep_f(e0.x, e1.x, x.x),
                            y: smoothstep_f(e0.y, e1.y, x.y),
                            z: smoothstep_f(e0.z, e1.z, x.z),
                            w: smoothstep_f(e0.w, e1.w, x.w),
                        })
                        .to_script_value_vm(vm)
                    }
                    (NumericValue::Color(e0), NumericValue::Color(e1), NumericValue::Color(x)) => {
                        let smoothstep_f = |e0: f32, e1: f32, x: f32| {
                            let t = ((x - e0) / (e1 - e0)).max(0.0).min(1.0);
                            t * t * (3.0 - 2.0 * t)
                        };
                        NumericValue::Color(Vec4f {
                            x: smoothstep_f(e0.x, e1.x, x.x),
                            y: smoothstep_f(e0.y, e1.y, x.y),
                            z: smoothstep_f(e0.z, e1.z, x.z),
                            w: smoothstep_f(e0.w, e1.w, x.w),
                        })
                        .to_script_value_vm(vm)
                    }
                    _ => {
                        // Fallback: use scalar edges
                        let e0_f = match e0_nv {
                            NumericValue::F64(v) => v,
                            _ => 0.0,
                        };
                        let e1_f = match e1_nv {
                            NumericValue::F64(v) => v,
                            _ => 1.0,
                        };
                        NumericValue::smoothstep_scalar(e0_f, e1_f, x_nv).to_script_value_vm(vm)
                    }
                }
            }
        },
    );
    native.add_method(
        heap,
        math,
        id_lut!(fma),
        script_args!(a = 0.0, b = 0.0, c = 0.0),
        |vm, args| {
            let a_val = vm
                .bx
                .heap
                .value(args, id!(a).into(), vm.bx.threads.cur_ref().trap.pass());
            let b_val = vm
                .bx
                .heap
                .value(args, id!(b).into(), vm.bx.threads.cur_ref().trap.pass());
            let c_val = vm
                .bx
                .heap
                .value(args, id!(c).into(), vm.bx.threads.cur_ref().trap.pass());
            let a_nv = NumericValue::from_script_value_vm(vm, a_val);
            let b_nv = NumericValue::from_script_value_vm(vm, b_val);
            let c_nv = NumericValue::from_script_value_vm(vm, c_val);
            // fma: a * b + c, component-wise
            a_nv.zip_num(b_nv, |a: f32, b: f32| a * b, |a: f64, b: f64| a * b)
                .zip_num(c_nv, |ab: f32, c: f32| ab + c, |ab: f64, c: f64| ab + c)
                .to_script_value_vm(vm)
        },
    );
}

pub fn type_table_builtin(
    name: LiveId,
    args: &[ScriptPodType],
    builtins: &ScriptPodBuiltins,
    trap: ScriptTrap,
) -> ScriptPodType {
    // Helper to format type names for error messages
    let fmt_ty = |t: ScriptPodType| format_pod_type_from_builtins(t, builtins);

    let f32_t = builtins.pod_f32;
    let f16_t = builtins.pod_f16;
    let u32_t = builtins.pod_u32;
    let i32_t = builtins.pod_i32;

    let vec2f_t = builtins.pod_vec2f;
    let vec3f_t = builtins.pod_vec3f;
    let vec4f_t = builtins.pod_vec4f;

    let vec2h_t = builtins.pod_vec2h;
    let vec3h_t = builtins.pod_vec3h;
    let vec4h_t = builtins.pod_vec4h;

    let vec2u_t = builtins.pod_vec2u;
    let vec3u_t = builtins.pod_vec3u;
    let vec4u_t = builtins.pod_vec4u;

    let vec2i_t = builtins.pod_vec2i;
    let vec3i_t = builtins.pod_vec3i;
    let vec4i_t = builtins.pod_vec4i;

    // Helpers to check types
    let is_float = |t| t == f32_t || t == f16_t;
    let is_int = |t| t == u32_t || t == i32_t;
    let is_vec_float = |t| {
        t == vec2f_t || t == vec3f_t || t == vec4f_t || t == vec2h_t || t == vec3h_t || t == vec4h_t
    };
    let is_vec_int = |t| {
        t == vec2u_t || t == vec3u_t || t == vec4u_t || t == vec2i_t || t == vec3i_t || t == vec4i_t
    };

    let is_any_float = |t| is_float(t) || is_vec_float(t);
    let is_any_int = |t| is_int(t) || is_vec_int(t);

    let is_ordered_numeric = |t| {
        is_any_float(t) || is_any_int(t) || [builtins.pod_bf16, builtins.pod_i8,
            builtins.pod_u8, builtins.pod_i64, builtins.pod_u64].contains(&t)
    };

    let want = |n: usize| -> bool {
        if args.len() != n {
            script_err_invalid_args!(trap, "shader builtin {:?} takes {} argument{}, got {}", name, n, if n == 1 { "" } else { "s" }, args.len());
            return false;
        }
        true
    };
    let signature: Option<(&[ScriptPodType], ScriptPodType)> = match name {
        id!(pack_half2) | id!(pack_bf16x2) | id!(pack_f8e4m3x2) | id!(pack_f4e2m1x2) => Some((&[vec2f_t], u32_t)),
        id!(unpack_half2) | id!(unpack_bf16x2) | id!(unpack_f8e4m3x2) | id!(unpack_f4e2m1x2) => Some((&[u32_t], vec2f_t)),
        id!(popcount) | id!(clz) | id!(bitreverse) => Some((&[u32_t], u32_t)),
        id!(byte_perm) => Some((&[u32_t, u32_t, u32_t], u32_t)),
        id!(dot4_i8) | id!(dot4_u8_i8) => Some((&[u32_t, u32_t], i32_t)),
        id!(dot4_u8) => Some((&[u32_t, u32_t], u32_t)),
        id!(erf) => Some((&[f32_t], f32_t)),
        id!(f32_to_bf16_rn) | id!(f32_to_bf16_trunc) => Some((&[f32_t], builtins.pod_bf16)),
        id!(subgroup_ballot) => Some((&[builtins.pod_bool], u32_t)),
        id!(subgroup_any) | id!(subgroup_all) => Some((&[builtins.pod_bool], builtins.pod_bool)),
        id!(async_wait) => Some((&[u32_t], builtins.pod_void)),
        _ => None,
    };
    if let Some((params, ret)) = signature {
        if want(params.len()) && args != params {
            script_err_type_mismatch!(trap, "{name} expects ({})", params.iter().map(|t| fmt_ty(*t)).collect::<Vec<_>>().join(", "));
        }
        return ret;
    }
    match name {
        // ---- compute kernels ----
        id!(global_id) | id!(local_id) | id!(group_id) | id!(group_count) => {
            return if want(0) { vec3u_t } else { builtins.pod_void };
        }
        id!(local_index) | id!(subgroup_size) | id!(subgroup_lane) | id!(subgroup_id) => {
            return if want(0) { u32_t } else { builtins.pod_void };
        }
        id!(barrier) | id!(workgroup_barrier) | id!(subgroup_barrier) | id!(async_commit) | id!(async_wait_all) => {
            want(0);
            return builtins.pod_void;
        }
        id!(subgroup_add) | id!(subgroup_min) | id!(subgroup_max) | id!(subgroup_first) => {
            if !want(1) { return builtins.pod_void; }
            return args[0];
        }
        id!(subgroup_shuffle) | id!(subgroup_shuffle_xor) | id!(subgroup_shuffle_down) | id!(subgroup_shuffle_up) => {
            if !want(2) { return builtins.pod_void; }
            if args[1] != u32_t { script_err_type_mismatch!(trap, "{name} selector must be u32"); }
            return args[0];
        }
        id!(isnan) | id!(isinf) => {
            if !want(1) { return builtins.pod_void; }
            if ![f32_t, f16_t, builtins.pod_bf16].contains(&args[0]) {
                script_err_type_mismatch!(trap, "{name} takes a floating-point scalar");
            }
            return builtins.pod_bool;
        }
        id!(mul_hi) => {
            if !want(2) { return builtins.pod_void; }
            if !is_int(args[0]) || args[0] != args[1] {
                script_err_type_mismatch!(trap, "mul_hi takes two u32 or two i32 values");
            }
            return args[0];
        }
        id!(atomic_add) | id!(atomic_min) | id!(atomic_max) | id!(atomic_cas) | id!(atomic_exch) => {
            if !want(if name == id!(atomic_cas) { 3 } else { 2 }) { return builtins.pod_void; }
            if !(is_int(args[0]) || (name == id!(atomic_add) && args[0] == f32_t))
                || !args[1..].iter().all(|v| *v == args[0]) {
                script_err_type_mismatch!(trap, "{name} needs a supported scalar element and values of the same type");
            }
            return args[0];
        }
        id!(async_copy_16) | id!(async_copy_8) => {
            if want(3) && args[2] != u32_t { script_err_type_mismatch!(trap, "{name} byte count must be u32"); }
            return builtins.pod_void;
        }
        id!(extract_bits) => {
            if !want(3) { return builtins.pod_void; }
            if !is_int(args[0]) || args[1..] != [u32_t, u32_t] {
                script_err_type_mismatch!(trap, "extract_bits takes an i32 or u32 and two u32 control arguments");
            }
            return args[0];
        }
        id!(asuint) => {
            if args.len() != 1 {
                script_err_invalid_args!(
                    trap,
                    "shader builtin 'asuint' requires 1 arg, got {}",
                    args.len()
                );
                return builtins.pod_void;
            }
            return match args[0] {
                t if t == f32_t || t == f16_t || t == builtins.pod_bf16 || t == u32_t => u32_t,
                t => {
                    script_err_type_mismatch!(
                        trap,
                        "shader builtin 'asuint' requires scalar float arg, got {}",
                        fmt_ty(t)
                    );
                    builtins.pod_void
                }
            };
        }
        id!(asint) => {
            if args.len() != 1 {
                script_err_invalid_args!(
                    trap,
                    "shader builtin 'asint' requires 1 arg, got {}",
                    args.len()
                );
                return builtins.pod_void;
            }
            return match args[0] {
                t if t == f32_t || t == f16_t || t == i32_t => i32_t,
                t => {
                    script_err_type_mismatch!(
                        trap,
                        "shader builtin 'asint' requires scalar float arg, got {}",
                        fmt_ty(t)
                    );
                    builtins.pod_void
                }
            };
        }
        id!(asfloat) => {
            if args.len() != 1 {
                script_err_invalid_args!(
                    trap,
                    "shader builtin 'asfloat' requires 1 arg, got {}",
                    args.len()
                );
                return builtins.pod_void;
            }
            return match args[0] {
                t if t == u32_t || t == i32_t || t == f32_t => f32_t,
                t => {
                    script_err_type_mismatch!(
                        trap,
                        "shader builtin 'asfloat' requires scalar int arg, got {}",
                        fmt_ty(t)
                    );
                    builtins.pod_void
                }
            };
        }
        // Float only 1 argument
        id!(acos)
        | id!(acosh)
        | id!(asin)
        | id!(asinh)
        | id!(atan)
        | id!(atanh)
        | id!(ceil)
        | id!(cos)
        | id!(cosh)
        | id!(degrees)
        | id!(exp)
        | id!(exp2)
        | id!(floor)
        | id!(fract)
        | id!(inverse)
        | id!(inverseSqrt)
        | id!(log)
        | id!(log2)
        | id!(radians)
        | id!(round)
        | id!(sin)
        | id!(sinh)
        | id!(sqrt)
        | id!(tan)
        | id!(tanh)
        | id!(trunc)
        | id!(dFdx)
        | id!(dFdy) => {
            if args.len() != 1 {
                script_err_invalid_args!(
                    trap,
                    "shader builtin {:?} requires 1 arg, got {}",
                    name,
                    args.len()
                );
                return builtins.pod_void;
            }
            let t = args[0];
            if name == id!(inverse) {
                if t == builtins.pod_mat4x4f {
                    return t;
                }
                script_err_type_mismatch!(
                    trap,
                    "shader builtin {:?} requires mat4 arg, got {}",
                    name,
                    fmt_ty(t)
                );
                return builtins.pod_void;
            }
            if is_any_float(t) {
                return t;
            }
            script_err_type_mismatch!(
                trap,
                "shader builtin {:?} requires float/vec-float arg, got {}",
                name,
                fmt_ty(t)
            );
            return builtins.pod_void;
        }
        // discard() - takes 0 arguments, returns void
        id!(discard) => {
            if args.len() != 0 {
                script_err_invalid_args!(
                    trap,
                    "shader builtin 'discard' requires 0 args, got {}",
                    args.len()
                );
                return builtins.pod_void;
            }
            return builtins.pod_void;
        }
        id!(length) => {
            if args.len() != 1 {
                script_err_invalid_args!(
                    trap,
                    "shader builtin 'length' requires 1 arg, got {}",
                    args.len()
                );
                return builtins.pod_void;
            }
            let t = args[0];
            if is_any_float(t) {
                if t == vec2f_t || t == vec3f_t || t == vec4f_t {
                    return f32_t;
                }
                if t == vec2h_t || t == vec3h_t || t == vec4h_t {
                    return f16_t;
                }
                return t;
            }
            script_err_type_mismatch!(
                trap,
                "shader builtin 'length' requires float/vec-float arg, got {}",
                fmt_ty(t)
            );
            return builtins.pod_void;
        }
        // normalize: returns unit vector in same direction
        id!(normalize) => {
            if args.len() != 1 {
                script_err_invalid_args!(
                    trap,
                    "shader builtin 'normalize' requires 1 arg, got {}",
                    args.len()
                );
                return builtins.pod_void;
            }
            let t = args[0];
            if is_vec_float(t) {
                return t;
            }
            script_err_type_mismatch!(
                trap,
                "shader builtin 'normalize' requires vec-float arg, got {}",
                fmt_ty(t)
            );
            return builtins.pod_void;
        }
        // Float or Int 1 argument
        id!(abs) | id!(sign) => {
            if args.len() != 1 {
                script_err_invalid_args!(
                    trap,
                    "shader builtin {:?} requires 1 arg, got {}",
                    name,
                    args.len()
                );
                return builtins.pod_void;
            }
            let t = args[0];
            if is_ordered_numeric(t) {
                return t;
            }
            script_err_type_mismatch!(
                trap,
                "shader builtin {:?} requires float/int arg, got {}",
                name,
                fmt_ty(t)
            );
            return builtins.pod_void;
        }
        // Packed-attribute unpackers: one f32 slot carrying two f16s or
        // four unorm8s (packed map vertex format). Scalar float in.
        id!(unpack2f16) | id!(unpack4u8) => {
            if args.len() != 1 || !is_any_float(args[0]) {
                script_err_invalid_args!(trap, "shader builtin {:?} requires 1 float arg", name);
                return builtins.pod_void;
            }
            if name == id!(unpack2f16) {
                return builtins.pod_vec2f;
            }
            return builtins.pod_vec4f;
        }
        // Float 2 arguments
        id!(atan2) | id!(pow) => {
            if args.len() != 2 {
                script_err_invalid_args!(
                    trap,
                    "shader builtin {:?} requires 2 args, got {}",
                    name,
                    args.len()
                );
                return builtins.pod_void;
            }
            let (t1, t2) = (args[0], args[1]);
            if t1 == t2 && is_any_float(t1) {
                return t1;
            }
            script_err_type_mismatch!(
                trap,
                "shader builtin {:?} requires matching float types, got {} and {}",
                name,
                fmt_ty(t1),
                fmt_ty(t2)
            );
            return builtins.pod_void;
        }
        id!(step) => {
            if args.len() != 2 {
                script_err_invalid_args!(
                    trap,
                    "shader builtin 'step' requires 2 args, got {}",
                    args.len()
                );
                return builtins.pod_void;
            }
            let (t1, t2) = (args[0], args[1]);
            if t1 == t2 && is_any_float(t1) {
                return t1;
            }
            if is_vec_float(t2)
                && (t1 == f32_t && (t2 == vec2f_t || t2 == vec3f_t || t2 == vec4f_t)
                    || t1 == f16_t && (t2 == vec2h_t || t2 == vec3h_t || t2 == vec4h_t))
            {
                return t2;
            }
            script_err_type_mismatch!(
                trap,
                "shader builtin 'step' requires (float,float) or (scalar,vec-float), got {} and {}",
                fmt_ty(t1),
                fmt_ty(t2)
            );
            return builtins.pod_void;
        }
        id!(distance) | id!(dot) => {
            if args.len() != 2 {
                script_err_invalid_args!(
                    trap,
                    "shader builtin {:?} requires 2 args, got {}",
                    name,
                    args.len()
                );
                return builtins.pod_void;
            }
            let (t1, t2) = (args[0], args[1]);
            if t1 == t2 && is_any_float(t1) {
                if t1 == vec2f_t || t1 == vec3f_t || t1 == vec4f_t {
                    return f32_t;
                }
                if t1 == vec2h_t || t1 == vec3h_t || t1 == vec4h_t {
                    return f16_t;
                }
                return t1;
            }
            script_err_type_mismatch!(
                trap,
                "shader builtin {:?} requires matching float types, got {} and {}",
                name,
                fmt_ty(t1),
                fmt_ty(t2)
            );
            return builtins.pod_void;
        }
        // cross product: only works on vec3
        id!(cross) => {
            if args.len() != 2 {
                script_err_invalid_args!(
                    trap,
                    "shader builtin 'cross' requires 2 args, got {}",
                    args.len()
                );
                return builtins.pod_void;
            }
            let (t1, t2) = (args[0], args[1]);
            if t1 == t2 {
                if t1 == vec3f_t {
                    return vec3f_t;
                }
                if t1 == vec3h_t {
                    return vec3h_t;
                }
            }
            script_err_type_mismatch!(
                trap,
                "shader builtin 'cross' requires two vec3 args, got {} and {}",
                fmt_ty(t1),
                fmt_ty(t2)
            );
            return builtins.pod_void;
        }
        // Float or Int 2 arguments
        id!(max) | id!(min) => {
            if args.len() != 2 {
                script_err_invalid_args!(
                    trap,
                    "shader builtin {:?} requires 2 args, got {}",
                    name,
                    args.len()
                );
                return builtins.pod_void;
            }
            let (t1, t2) = (args[0], args[1]);
            if t1 == t2 && is_ordered_numeric(t1) {
                return t1;
            }
            script_err_type_mismatch!(
                trap,
                "shader builtin {:?} requires matching float/int types, got {} and {}",
                name,
                fmt_ty(t1),
                fmt_ty(t2)
            );
            return builtins.pod_void;
        }
        // Float 3 arguments
        id!(mix) => {
            if args.len() != 3 {
                script_err_invalid_args!(
                    trap,
                    "shader builtin 'mix' requires 3 args (x, y, alpha), got {}",
                    args.len()
                );
                return builtins.pod_void;
            }
            let (t1, t2, t3) = (args[0], args[1], args[2]);
            // mix(x, y, a)
            if t1 == t2 && is_any_float(t1) {
                if t3 == t1 {
                    return t1;
                }
                // vector with scalar alpha
                if (t1 == vec2f_t || t1 == vec3f_t || t1 == vec4f_t) && (is_float(t3) || is_int(t3))
                {
                    return t1;
                }
                if (t1 == vec2h_t || t1 == vec3h_t || t1 == vec4h_t) && t3 == f16_t {
                    return t1;
                }
            }
            script_err_type_mismatch!(trap, "shader builtin 'mix' requires matching float types for x,y and compatible alpha, got {}, {}, {}", fmt_ty(t1), fmt_ty(t2), fmt_ty(t3));
            return builtins.pod_void;
        }
        id!(smoothstep) | id!(fma) => {
            if args.len() != 3 {
                script_err_invalid_args!(
                    trap,
                    "shader builtin {:?} requires 3 args, got {}",
                    name,
                    args.len()
                );
                return builtins.pod_void;
            }
            let (t1, t2, t3) = (args[0], args[1], args[2]);
            if t1 == t2 && t2 == t3 && (is_any_float(t1) || (name == id!(fma) && t1 == builtins.pod_bf16)) {
                return t1;
            }
            script_err_type_mismatch!(
                trap,
                "shader builtin {:?} requires 3 matching float args, got {}, {}, {}",
                name,
                fmt_ty(t1),
                fmt_ty(t2),
                fmt_ty(t3)
            );
            return builtins.pod_void;
        }
        // Clamp: Float or Int 3 arguments
        id!(clamp) => {
            if args.len() != 3 {
                script_err_invalid_args!(
                    trap,
                    "shader builtin 'clamp' requires 3 args (value, min, max), got {}",
                    args.len()
                );
                return builtins.pod_void;
            }
            let (t1, t2, t3) = (args[0], args[1], args[2]);
            if t1 == t2 && t2 == t3 && is_ordered_numeric(t1) {
                return t1;
            }
            script_err_type_mismatch!(
                trap,
                "shader builtin 'clamp' requires 3 matching float/int args, got {}, {}, {}",
                fmt_ty(t1),
                fmt_ty(t2),
                fmt_ty(t3)
            );
            return builtins.pod_void;
        }
        id!(depth_clip) => {
            if args.len() != 3 {
                script_err_invalid_args!(
                    trap,
                    "shader builtin 'depth_clip' requires 3 args (world, color, clip), got {}",
                    args.len()
                );
                return builtins.pod_void;
            }
            let (t1, t2, t3) = (args[0], args[1], args[2]);
            if t1 == vec4f_t && t2 == vec4f_t && is_float(t3) {
                return vec4f_t;
            }
            script_err_type_mismatch!(
                trap,
                "shader builtin 'depth_clip' requires (vec4f, vec4f, float), got {}, {}, {}",
                fmt_ty(t1),
                fmt_ty(t2),
                fmt_ty(t3)
            );
            return builtins.pod_void;
        }
        _ => {
            script_err_wrong_value!(trap, "unknown shader builtin function {:?}", name);
            builtins.pod_void
        }
    }
}
