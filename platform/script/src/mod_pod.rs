#![allow(unused)]
use relax_api::relax_api;
use crate::heap::*;
use crate::native::*;
use crate::numeric::NumericValue;
use crate::pod::*;
use crate::value::*;
use crate::*;
use makepad_live_id::*;

#[macro_export]
macro_rules! script_pod_def {
    ($heap:expr, $pod: expr, $ty: ident, $id:ident, $pod_ty:expr, $pod_def:expr ) => {{
        let pod_obj = $heap.new_with_proto(id_lut!($ty).into());
        let pt = $heap.new_pod_type($pod_ty, $pod_def);
        $heap.set_object_storage_vec2(pod_obj);
        $heap.set_object_pod_type(pod_obj, pt);
        $heap.set_value_def($pod, id!($id).into(), pod_obj.into());
        pt
    }};
}

#[relax_api(plain, run)]
#[derive(Default, Clone)]
#[repr(C)]
pub struct ScriptPodBuiltins {
    pub pod_void: ScriptPodType,
    pub pod_struct: ScriptPodType,
    pub pod_array: ScriptPodType,
    pub pod_bool: ScriptPodType,
    pub pod_f32: ScriptPodType,
    pub pod_f16: ScriptPodType,
    pub pod_u32: ScriptPodType,
    pub pod_i32: ScriptPodType,
    pub pod_atomic_u32: ScriptPodType,
    pub pod_atomic_i32: ScriptPodType,
    pub pod_vec2f: ScriptPodType,
    pub pod_vec3f: ScriptPodType,
    pub pod_vec4f: ScriptPodType,
    pub pod_vec2h: ScriptPodType,
    pub pod_vec3h: ScriptPodType,
    pub pod_vec4h: ScriptPodType,
    pub pod_vec2u: ScriptPodType,
    pub pod_vec3u: ScriptPodType,
    pub pod_vec4u: ScriptPodType,
    pub pod_vec2i: ScriptPodType,
    pub pod_vec3i: ScriptPodType,
    pub pod_vec4i: ScriptPodType,
    pub pod_vec2b: ScriptPodType,
    pub pod_vec3b: ScriptPodType,
    pub pod_vec4b: ScriptPodType,
    pub pod_mat2x2f: ScriptPodType,
    pub pod_mat2x3f: ScriptPodType,
    pub pod_mat2x4f: ScriptPodType,
    pub pod_mat3x2f: ScriptPodType,
    pub pod_mat3x3f: ScriptPodType,
    pub pod_mat3x4f: ScriptPodType,
    pub pod_mat4x2f: ScriptPodType,
    pub pod_mat4x3f: ScriptPodType,
    pub pod_mat4x4f: ScriptPodType,
    pub pod_f16x2: ScriptPodType,
    pub pod_f16x4: ScriptPodType,
    pub pod_u16x2: ScriptPodType,
    pub pod_i16x2: ScriptPodType,
    pub pod_unorm16x2: ScriptPodType,
    pub pod_snorm16x2: ScriptPodType,
    pub pod_unorm8x4: ScriptPodType,
    pub pod_snorm8x4: ScriptPodType,
    pub pod_bf16: ScriptPodType,
    pub pod_i8: ScriptPodType,
    pub pod_u8: ScriptPodType,
    pub pod_i16: ScriptPodType,
    pub pod_u16: ScriptPodType,
    pub pod_i64: ScriptPodType,
    pub pod_u64: ScriptPodType,
}

impl ScriptPodBuiltins {
    pub fn value_to_exact_type(&self, val: ScriptValue) -> Option<ScriptPodType> {
        if val.is_f64() {
            return Some(self.pod_f32);
        }
        if val.is_f32() {
            return Some(self.pod_f32);
        }
        if val.is_u40() {
            return Some(self.pod_u32);
        }
        if val.is_u32() {
            return Some(self.pod_u32);
        }
        if val.is_i32() {
            return Some(self.pod_i32);
        }
        if val.is_f16() {
            return Some(self.pod_f16);
        }
        if val.is_bool() {
            return Some(self.pod_bool);
        }
        None
    }
}

pub fn define_pod_module(heap: &mut ScriptHeap, native: &mut ScriptNative) -> ScriptPodBuiltins {
    let pod = heap.new_module(id!(pod));

    let pod_void = heap.pod_def_atom(
        pod,
        id_lut!(void),
        None,
        ScriptPodTy::Void,
        id_lut!(pod_void),
        ScriptValue::NIL,
    );
    assert!(pod_void == ScriptPodType::VOID);

    let pod_struct = heap.pod_def_atom(
        pod,
        id_lut!(struct),
        None,
        ScriptPodTy::UndefinedStruct,
        id_lut!(pod_struct),
        ScriptValue::NIL,
    );

    let pod_array = heap.pod_def_atom(
        pod,
        id_lut!(array),
        None,
        ScriptPodTy::ArrayBuilder,
        id_lut!(pod_array),
        ScriptValue::NIL,
    );

    let pod_bool = heap.pod_def_atom(
        pod,
        id_lut!(bool),
        None,
        ScriptPodTy::Bool,
        id_lut!(pod_bool),
        ScriptValue::from_bool(false),
    );

    let pod_f32 = heap.pod_def_atom(
        pod,
        id_lut!(f32),
        Some(id_lut!(float)),
        ScriptPodTy::F32,
        id_lut!(pod_f32),
        ScriptValue::from_f32(0.0),
    );

    let pod_f16 = heap.pod_def_atom(
        pod,
        id_lut!(f16),
        None,
        ScriptPodTy::F16,
        id_lut!(pod_f16),
        ScriptValue::from_f16(0.0),
    );

    let pod_u32 = heap.pod_def_atom(
        pod,
        id_lut!(u32),
        Some(id_lut!(uint)),
        ScriptPodTy::U32,
        id_lut!(pod_u32),
        ScriptValue::from_u32(0),
    );

    let pod_i32 = heap.pod_def_atom(
        pod,
        id_lut!(i32),
        Some(id_lut!(int)),
        ScriptPodTy::I32,
        id_lut!(pod_i32),
        ScriptValue::from_i32(0),
    );

    let pod_atomic_u32 = heap.pod_def_atom(
        pod,
        id_lut!(atomic_u32),
        None,
        ScriptPodTy::AtomicU32,
        id_lut!(pod_atomic_u32),
        ScriptValue::from_u32(0),
    );

    let pod_atomic_i32 = heap.pod_def_atom(
        pod,
        id_lut!(pod_atomic_i32),
        None,
        ScriptPodTy::AtomicI32,
        id_lut!(pod_atomic_i32),
        ScriptValue::from_i32(0),
    );

    let pod_vec2f = heap.pod_def_vec(
        pod,
        id_lut!(vec2f),
        Some(id_lut!(vec2)),
        ScriptPodVec::Vec2f,
    );
    let pod_vec3f = heap.pod_def_vec(
        pod,
        id_lut!(vec3f),
        Some(id_lut!(vec3)),
        ScriptPodVec::Vec3f,
    );
    let pod_vec4f = heap.pod_def_vec(
        pod,
        id_lut!(vec4f),
        Some(id_lut!(vec4)),
        ScriptPodVec::Vec4f,
    );
    let pod_vec2u = heap.pod_def_vec(pod, id_lut!(vec2u), None, ScriptPodVec::Vec2u);
    let pod_vec3u = heap.pod_def_vec(pod, id_lut!(vec3u), None, ScriptPodVec::Vec3u);
    let pod_vec4u = heap.pod_def_vec(pod, id_lut!(vec4u), None, ScriptPodVec::Vec4u);
    let pod_vec2i = heap.pod_def_vec(pod, id_lut!(vec2i), None, ScriptPodVec::Vec2i);
    let pod_vec3i = heap.pod_def_vec(pod, id_lut!(vec3i), None, ScriptPodVec::Vec3i);
    let pod_vec4i = heap.pod_def_vec(pod, id_lut!(vec4i), None, ScriptPodVec::Vec4i);
    let pod_vec2h = heap.pod_def_vec(pod, id_lut!(vec2h), None, ScriptPodVec::Vec2h);
    let pod_vec3h = heap.pod_def_vec(pod, id_lut!(vec3h), None, ScriptPodVec::Vec3h);
    let pod_vec4h = heap.pod_def_vec(pod, id_lut!(vec4h), None, ScriptPodVec::Vec4h);
    let pod_vec2b = heap.pod_def_vec(pod, id_lut!(vec2b), None, ScriptPodVec::Vec2b);
    let pod_vec3b = heap.pod_def_vec(pod, id_lut!(vec3b), None, ScriptPodVec::Vec3b);
    let pod_vec4b = heap.pod_def_vec(pod, id_lut!(vec4b), None, ScriptPodVec::Vec4b);

    let pod_mat2x2f = heap.pod_def_mat(pod, id_lut!(mat2x2f), ScriptPodMat::Mat2x2f);
    let pod_mat2x3f = heap.pod_def_mat(pod, id_lut!(mat2x3f), ScriptPodMat::Mat2x3f);
    let pod_mat2x4f = heap.pod_def_mat(pod, id_lut!(mat2x4f), ScriptPodMat::Mat2x4f);
    let pod_mat3x2f = heap.pod_def_mat(pod, id_lut!(mat3x2f), ScriptPodMat::Mat3x2f);
    let pod_mat3x3f = heap.pod_def_mat(pod, id_lut!(mat3x3f), ScriptPodMat::Mat3x3f);
    let pod_mat3x4f = heap.pod_def_mat(pod, id_lut!(mat3x4f), ScriptPodMat::Mat3x4f);
    let pod_mat4x2f = heap.pod_def_mat(pod, id_lut!(mat4x2f), ScriptPodMat::Mat4x2f);
    let pod_mat4x3f = heap.pod_def_mat(pod, id_lut!(mat4x3f), ScriptPodMat::Mat4x3f);
    let pod_mat4x4f = heap.pod_def_mat(pod, id_lut!(mat4x4f), ScriptPodMat::Mat4x4f);

    let pod_f16x2 = heap.pod_def_atom(
        pod,
        id_lut!(f16x2),
        None,
        ScriptPodTy::Packed(ScriptPodPacked::F16x2),
        id_lut!(pod_f16x2),
        ScriptValue::NIL,
    );
    let pod_f16x4 = heap.pod_def_atom(
        pod,
        id_lut!(f16x4),
        None,
        ScriptPodTy::Packed(ScriptPodPacked::F16x4),
        id_lut!(pod_f16x4),
        ScriptValue::NIL,
    );
    let pod_u16x2 = heap.pod_def_atom(
        pod,
        id_lut!(u16x2),
        None,
        ScriptPodTy::Packed(ScriptPodPacked::U16x2),
        id_lut!(pod_u16x2),
        ScriptValue::NIL,
    );
    let pod_i16x2 = heap.pod_def_atom(
        pod,
        id_lut!(i16x2),
        None,
        ScriptPodTy::Packed(ScriptPodPacked::I16x2),
        id_lut!(pod_i16x2),
        ScriptValue::NIL,
    );
    let pod_unorm16x2 = heap.pod_def_atom(
        pod,
        id_lut!(unorm16x2),
        None,
        ScriptPodTy::Packed(ScriptPodPacked::U16x2Norm),
        id_lut!(pod_unorm16x2),
        ScriptValue::NIL,
    );
    let pod_snorm16x2 = heap.pod_def_atom(
        pod,
        id_lut!(snorm16x2),
        None,
        ScriptPodTy::Packed(ScriptPodPacked::I16x2Norm),
        id_lut!(pod_snorm16x2),
        ScriptValue::NIL,
    );
    let pod_unorm8x4 = heap.pod_def_atom(
        pod,
        id_lut!(unorm8x4),
        None,
        ScriptPodTy::Packed(ScriptPodPacked::U8x4Norm),
        id_lut!(pod_unorm8x4),
        ScriptValue::NIL,
    );
    let pod_snorm8x4 = heap.pod_def_atom(
        pod,
        id_lut!(snorm8x4),
        None,
        ScriptPodTy::Packed(ScriptPodPacked::I8x4Norm),
        id_lut!(pod_snorm8x4),
        ScriptValue::NIL,
    );

    let pod_bf16 = heap.pod_def_atom(
        pod, id_lut!(bf16), None, ScriptPodTy::BF16, id_lut!(pod_bf16), ScriptValue::NIL,
    );
    let pod_i8 = heap.pod_def_atom(
        pod, id_lut!(i8), None, ScriptPodTy::I8, id_lut!(pod_i8), ScriptValue::NIL,
    );
    let pod_u8 = heap.pod_def_atom(
        pod, id_lut!(u8), None, ScriptPodTy::U8, id_lut!(pod_u8), ScriptValue::NIL,
    );
    let pod_i16 = heap.pod_def_atom(
        pod, id_lut!(i16), None, ScriptPodTy::I16, id_lut!(pod_i16), ScriptValue::NIL,
    );
    let pod_u16 = heap.pod_def_atom(
        pod, id_lut!(u16), None, ScriptPodTy::U16, id_lut!(pod_u16), ScriptValue::NIL,
    );
    let pod_i64 = heap.pod_def_atom(
        pod, id_lut!(i64), None, ScriptPodTy::I64, id_lut!(pod_i64), ScriptValue::NIL,
    );
    let pod_u64 = heap.pod_def_atom(
        pod, id_lut!(u64), None, ScriptPodTy::U64, id_lut!(pod_u64), ScriptValue::NIL,
    );

    // Add mix method for all pod types (f32, vec2f, vec3f, vec4f, etc.)
    // self.mix(other, alpha) -> mix(self, other, alpha)
    native.add_type_method_fn(
        heap,
        ScriptValueType::REDUX_POD,
        id!(mix),
        script_args!(other = 0.0, a = 0.0),
        |vm, args| {
            let sself =
                vm.bx
                    .heap
                    .value(args, id!(self).into(), vm.bx.threads.cur_ref().trap.pass());
            let other =
                vm.bx
                    .heap
                    .value(args, id!(other).into(), vm.bx.threads.cur_ref().trap.pass());
            let a_val = vm
                .bx
                .heap
                .value(args, id!(a).into(), vm.bx.threads.cur_ref().trap.pass());

            let self_nv = NumericValue::from_script_value_heap(
                &vm.bx.heap,
                sself,
                vm.bx.threads.cur_ref().trap.ip,
            );
            let other_nv = NumericValue::from_script_value_heap(
                &vm.bx.heap,
                other,
                vm.bx.threads.cur_ref().trap.ip,
            );

            // mix typically has scalar alpha, but can also have matching type alpha
            if let Some(a_f) = a_val.as_f64() {
                self_nv
                    .mix_scalar(other_nv, a_f)
                    .to_script_value_heap(&mut vm.bx.heap, &vm.bx.code)
            } else {
                let a_nv = NumericValue::from_script_value_heap(
                    &vm.bx.heap,
                    a_val,
                    vm.bx.threads.cur_ref().trap.ip,
                );
                self_nv
                    .mix_componentwise(other_nv, a_nv)
                    .to_script_value_heap(&mut vm.bx.heap, &vm.bx.code)
            }
        },
    );

    // Vector convenience methods, GDScript-style: v.length(), v.normalized(),
    // a.dot(b), a.cross(b). The DSL guides teach these idioms; without them
    // every steering AI has to hand-roll sqrt(dx*dx + ...). Registered under
    // BOTH pod reduxes: runtime vec values dispatch as REDUX_POD_TYPE (13),
    // heap pods as REDUX_POD (12).
    for redux in [ScriptValueType::REDUX_POD, ScriptValueType::REDUX_POD_TYPE] {
        native.add_type_method_fn(heap, redux, id!(length), script_args!(), |vm, args| {
            let trap = vm.bx.threads.cur_ref().trap.pass();
            let sself = vm.bx.heap.value(args, id!(self).into(), trap);
            let ip = vm.bx.threads.cur_ref().trap.ip;
            let nv = NumericValue::from_script_value_heap(&vm.bx.heap, sself, ip);
            ScriptValue::from_f64(nv.length())
        });
        for method in [id!(normalized), id!(normalize)] {
            native.add_type_method_fn(heap, redux, method, script_args!(), |vm, args| {
                let trap = vm.bx.threads.cur_ref().trap.pass();
                let sself = vm.bx.heap.value(args, id!(self).into(), trap);
                let ip = vm.bx.threads.cur_ref().trap.ip;
                let nv = NumericValue::from_script_value_heap(&vm.bx.heap, sself, ip);
                nv.normalize().to_script_value_heap(&mut vm.bx.heap, &vm.bx.code)
            });
        }
        native.add_type_method_fn(
            heap,
            redux,
            id!(dot),
            script_args!(other = 0.0),
            |vm, args| {
                let trap = vm.bx.threads.cur_ref().trap.pass();
                let sself = vm.bx.heap.value(args, id!(self).into(), trap);
                let other = vm.bx.heap.value(args, id!(other).into(), trap);
                let ip = vm.bx.threads.cur_ref().trap.ip;
                let a = NumericValue::from_script_value_heap(&vm.bx.heap, sself, ip);
                let b = NumericValue::from_script_value_heap(&vm.bx.heap, other, ip);
                ScriptValue::from_f64(a.dot(b))
            },
        );
        native.add_type_method_fn(
            heap,
            redux,
            id!(cross),
            script_args!(other = 0.0),
            |vm, args| {
                let trap = vm.bx.threads.cur_ref().trap.pass();
                let sself = vm.bx.heap.value(args, id!(self).into(), trap);
                let other = vm.bx.heap.value(args, id!(other).into(), trap);
                let ip = vm.bx.threads.cur_ref().trap.ip;
                let a = NumericValue::from_script_value_heap(&vm.bx.heap, sself, ip);
                let b = NumericValue::from_script_value_heap(&vm.bx.heap, other, ip);
                a.cross(b).to_script_value_heap(&mut vm.bx.heap, &vm.bx.code)
            },
        );
    }

    let ps = ScriptPodBuiltins {
        pod_void,
        pod_struct,
        pod_array,
        pod_bool,
        pod_f32,
        pod_f16,
        pod_u32,
        pod_i32,
        pod_atomic_u32,
        pod_atomic_i32,
        pod_vec2f,
        pod_vec3f,
        pod_vec4f,
        pod_vec2h,
        pod_vec3h,
        pod_vec4h,
        pod_vec2u,
        pod_vec3u,
        pod_vec4u,
        pod_vec2i,
        pod_vec3i,
        pod_vec4i,
        pod_vec2b,
        pod_vec3b,
        pod_vec4b,
        pod_mat2x2f,
        pod_mat2x3f,
        pod_mat2x4f,
        pod_mat3x2f,
        pod_mat3x3f,
        pod_mat3x4f,
        pod_mat4x2f,
        pod_mat4x3f,
        pod_mat4x4f,
        pod_f16x2,
        pod_f16x4,
        pod_u16x2,
        pod_i16x2,
        pod_unorm16x2,
        pod_snorm16x2,
        pod_unorm8x4,
        pod_snorm8x4,
        pod_bf16,
        pod_i8,
        pod_u8,
        pod_i16,
        pod_u16,
        pod_i64,
        pod_u64,
    };
    ps
}
