use relax_api::relax_api;
use crate::heap::*;
use crate::mod_pod::*;
use crate::pod::*;
use crate::trap::*;
use crate::value::*;
use crate::*;
use makepad_live_id::*;
use std::fmt::Write;

/// pod_view's mode.
pub const POD_VIEW_DATA: u32 = 0;
pub const POD_VIEW_TYPE: u32 = 1;
/// pod_edit's mode.
pub const POD_EDIT_NEW: u32 = 0;
pub const POD_EDIT_DATA_MUT: u32 = 1;
pub const POD_EDIT_NAME_SET: u32 = 2;

/// What pod_view answers: the type and the data words (borrowed from the heap).
#[relax_api(plain, run)]
#[repr(C)]
pub struct PodView<'a> {
    /// the pod's type (POD_VIEW_DATA), or the type asked for
    pub id: ScriptPodType,
    pub ty: &'a ScriptPodTypeData,
    pub ptr: *const u32,
    pub len: usize,
}

/// What pod_edit answers (by its mode).
#[relax_api(plain, run)]
#[repr(C)]
pub struct PodEdit {
    pub pod: ScriptPod,
    pub ptr: *mut u32,
    pub len: usize,
}

// A vec4f occupies 16 bytes at alignment 8, and a vec3f needs tail padding.
fn array_stride(ty: &ScriptPodTy) -> Option<usize> {
    ty.size_of().checked_next_multiple_of(ty.align_of()).filter(|&n| n != 0)
}

pub(crate) fn fixed_array_type(elem: ScriptPodTypeInline, len: usize) -> Option<ScriptPodTy> {
    let align_of = elem.data.ty.align_of();
    let size_of = array_stride(&elem.data.ty)?.checked_mul(len)?;
    Some(ScriptPodTy::FixedArray { align_of, size_of, len, ty: Box::new(elem) })
}

#[relax_api(marked, run)]
impl ScriptHeap {
    // POD TYPES

    #[inline]
    pub fn pod_method(&self, ptr: ScriptPod, key: ScriptValue, trap: ScriptTrap) -> ScriptValue {
        let pod = &self.pods[ptr];
        let pod_ty = &self.pod_types[pod.ty.index as usize];
        self.value(pod_ty.object, key, trap)
    }

    pub fn new_pod_type(
        &mut self,
        object: ScriptObject,
        name: Option<LiveId>,
        ty: ScriptPodTy,
        default: ScriptValue,
    ) -> ScriptPodType {
        if let Some(ptr) = self.pod_types_free.pop() {
            self.shader_types[ptr.index as usize].take();
            let pod_type = &mut self.pod_types[ptr.index as usize];
            pod_type.object = object;
            pod_type.name = name;
            pod_type.ty = ty;
            pod_type.default = default;
            ptr
        } else {
            let ptr = ScriptPodType {
                index: self.pod_types.len() as u32,
            };
            reserve_free_list(&mut self.pod_types_free, self.pod_types.len() + 1);
            self.shader_types.push(Default::default());
            self.pod_types.push(ScriptPodTypeData {
                name,
                object,
                ty,
                default,
            });
            ptr
        }
    }

    pub fn new_pod_array_type(&mut self, ty: ScriptPodTy, default: ScriptValue) -> ScriptPodType {
        for (i, pod_type) in self.pod_types.iter().enumerate() {
            if pod_type.ty == ty {
                return ScriptPodType { index: i as u32 };
            }
        }

        let dummy_obj = self.new_object();
        self.new_pod_type(dummy_obj, None, ty, default)
    }

    #[inline]
    pub fn pod_type(&self, ty: ScriptValue) -> Option<ScriptPodType> {
        let obj = ty.as_object()?;
        self.obj_info(obj).tag.as_pod_type()
    }

    #[inline]
    pub fn pod_type_ref(&self, ty: ScriptPodType) -> &ScriptPodTypeData {
        self.pod_view(POD_VIEW_TYPE, ScriptPod::default(), ty).ty
    }

    /// Get pod data for a ScriptPod value.
    /// Returns the pod type and data slice for extracting values.
    #[inline]
    pub fn pod_data(&self, pod: ScriptPod) -> (&ScriptPodTypeData, &[u32]) {
        let v = self.pod_view(POD_VIEW_DATA, pod, ScriptPodType::default());
        // SAFETY: the words are the pod's data, borrowed from `self`
        (v.ty, unsafe { std::slice::from_raw_parts(v.ptr, v.len) })
    }

    /// Reads a pod by `mode`: POD_VIEW_DATA the pod's type and data words; POD_VIEW_TYPE the type
    /// `ty` (no words).
    #[relax_api(run)]
    pub fn pod_view(&self, mode: u32, pod: ScriptPod, ty: ScriptPodType) -> PodView<'_> {
        match mode {
            POD_VIEW_DATA => {
                let pod_data = &self.pods[pod];
                let pod_type = &self.pod_types[pod_data.ty.index as usize];
                PodView { id: pod_data.ty, ty: pod_type, ptr: pod_data.data.as_ptr(), len: pod_data.data.len() }
            }
            _ => PodView { id: ty, ty: &self.pod_types[ty.index as usize], ptr: std::ptr::NonNull::dangling().as_ptr(), len: 0 },
        }
    }

    /// The data words of a pod value, writable in place: a host that keeps a
    /// pod in an object it owns (a tween pushing a vec4 every frame) rewrites
    /// it here instead of allocating a new pod per frame.
    #[inline]
    pub fn pod_data_mut(&mut self, pod: ScriptPod) -> &mut [u32] {
        let e = self.pod_edit(POD_EDIT_DATA_MUT, pod, ScriptPodType::default(), LiveId(0));
        // SAFETY: the words are the pod's data, borrowed from `self`
        unsafe { std::slice::from_raw_parts_mut(e.ptr, e.len) }
    }

    /// Changes pods by `mode`: POD_EDIT_NEW a new pod of type `ty` (`pod`); POD_EDIT_DATA_MUT
    /// the words of `pod` (`ptr`/`len`); POD_EDIT_NAME_SET names type `ty` `name`.
    #[relax_api(run)]
    pub fn pod_edit(&mut self, mode: u32, pod: ScriptPod, ty: ScriptPodType, name: LiveId) -> PodEdit {
        match mode {
            POD_EDIT_NEW => PodEdit { pod: self.new_pod_impl(ty), ptr: std::ptr::NonNull::dangling().as_ptr(), len: 0 },
            POD_EDIT_DATA_MUT => {
                let data = &mut self.pods[pod].data;
                PodEdit { pod, ptr: data.as_mut_ptr(), len: data.len() }
            }
            _ => {
                self.shader_types[ty.index as usize].take();
                self.pod_types[ty.index as usize].name = Some(name);
                PodEdit { pod, ptr: std::ptr::NonNull::dangling().as_ptr(), len: 0 }
            }
        }
    }

    #[inline]
    pub fn pod_type_name(&self, ty: ScriptPodType) -> Option<LiveId> {
        let ty = &self.pod_types[ty.index as usize];
        ty.name
    }

    #[inline]
    pub fn pod_type_name_set(&mut self, ty: ScriptPodType, name: LiveId) {
        self.pod_edit(POD_EDIT_NAME_SET, ScriptPod::default(), ty, name);
    }

    #[inline]
    pub fn pod_type_name_if_not_set(&mut self, ty: ScriptPodType, name: LiveId) {
        let index = ty.index as usize;
        let ty = &mut self.pod_types[index];
        if ty.name.is_none() {
            self.shader_types[index].take();
            ty.name = Some(name);
        }
    }

    /// Maps a Rust TypeId to its corresponding ScriptPodType.
    /// This handles primitive types (f32, u32, i32, bool, f64),
    /// vector types (Vec2f, Vec3f, Vec4f), matrix types (Mat4f),
    /// and looks up registered struct types that have pod representations.
    pub fn type_id_to_pod_type(
        &self,
        type_id: crate::traits::ScriptTypeId,
        builtins: &ScriptPodBuiltins,
    ) -> Option<ScriptPodType> {
        use makepad_math::{
            F16x2, F16x4, I16x2, Mat4f, SNorm16x2, SNorm8x4, U16x2, UNorm16x2, UNorm8x4,
            Vec2f, Vec3f, Vec4f,
        };

        // Check primitive types
        if type_id == <f32 as ScriptNew>::script_type_id_static() {
            return Some(builtins.pod_f32);
        }
        if type_id == <f64 as ScriptNew>::script_type_id_static() {
            return Some(builtins.pod_f32); // f64 maps to f32 in pod
        }
        if type_id == <u32 as ScriptNew>::script_type_id_static() {
            return Some(builtins.pod_u32);
        }
        if type_id == ({ const ID: ScriptTypeId = ScriptTypeId::of_path("makepad_script::prim::i32"); ID }) {
            return Some(builtins.pod_i32);
        }
        if type_id == <bool as ScriptNew>::script_type_id_static() {
            return Some(builtins.pod_bool);
        }

        // Check vector types (f32)
        if type_id == <Vec2f as ScriptNew>::script_type_id_static() {
            return Some(builtins.pod_vec2f);
        }
        if type_id == <Vec3f as ScriptNew>::script_type_id_static() {
            return Some(builtins.pod_vec3f);
        }
        if type_id == <Vec4f as ScriptNew>::script_type_id_static() {
            return Some(builtins.pod_vec4f);
        }

        // Check matrix types (f32)
        if type_id == <Mat4f as ScriptNew>::script_type_id_static() {
            return Some(builtins.pod_mat4x4f);
        }

        // Quat has same layout as Vec4f (x, y, z, w)
        if type_id == ({ const ID: ScriptTypeId = ScriptTypeId::of_path("makepad_script::prim::Quat"); ID }) {
            return Some(builtins.pod_vec4f);
        }

        if type_id == <F16x2 as ScriptNew>::script_type_id_static() {
            return Some(builtins.pod_f16x2);
        }
        if type_id == <F16x4 as ScriptNew>::script_type_id_static() {
            return Some(builtins.pod_f16x4);
        }
        if type_id == <U16x2 as ScriptNew>::script_type_id_static() {
            return Some(builtins.pod_u16x2);
        }
        if type_id == <I16x2 as ScriptNew>::script_type_id_static() {
            return Some(builtins.pod_i16x2);
        }
        if type_id == <UNorm16x2 as ScriptNew>::script_type_id_static() {
            return Some(builtins.pod_unorm16x2);
        }
        if type_id == <SNorm16x2 as ScriptNew>::script_type_id_static() {
            return Some(builtins.pod_snorm16x2);
        }
        if type_id == <UNorm8x4 as ScriptNew>::script_type_id_static() {
            return Some(builtins.pod_unorm8x4);
        }
        if type_id == <SNorm8x4 as ScriptNew>::script_type_id_static() {
            return Some(builtins.pod_snorm8x4);
        }

        // Check if this type has a registered ScriptTypeCheck with a pod type
        if let Some(type_index) = self.type_index.get(&type_id) {
            let type_check = &self.type_check[type_index.0 as usize];

            // Check if this is a repr(u32) enum - treat as u32 in shaders
            if type_check.is_repr_u32_enum {
                return Some(builtins.pod_u32);
            }

            if let Some(ref object) = type_check.object {
                // Check if the proto object has a pod type
                if let Some(proto_obj) = object.proto.as_object() {
                    let obj_data = &self.objects[proto_obj];
                    if let Some(pod_type) = obj_data.tag.as_pod_type() {
                        return Some(pod_type);
                    }
                }
            }
        }

        None
    }

    fn pod_type_inline(
        &self,
        val: ScriptValue,
        builtins: &ScriptPodBuiltins,
    ) -> Option<ScriptPodTypeInline> {
        if let Some(obj) = val.as_object() {
            let object = &self.objects[obj];
            if let Some(pt) = object.tag.as_pod_type() {
                return Some(ScriptPodTypeInline {
                    self_ref: pt,
                    data: self.pod_types[pt.index as usize].clone(),
                });
            }
        }
        if let Some(pod_ptr) = val.as_pod() {
            let pod = &self.pods[pod_ptr];
            let pod_type_obj = self.pod_types[pod.ty.index as usize].object;
            let object = &self.objects[pod_type_obj];
            if let Some(pt) = object.tag.as_pod_type() {
                return Some(ScriptPodTypeInline {
                    self_ref: pt,
                    data: self.pod_types[pt.index as usize].clone(),
                });
            }
        }
        if let Some(_f) = val.as_f64() {
            let pod_type = &self.pod_types[builtins.pod_f32.index as usize];
            return Some(ScriptPodTypeInline {
                self_ref: builtins.pod_f32,
                data: pod_type.clone(),
            });
        }
        if val.is_f32() {
            let pod_type = &self.pod_types[builtins.pod_f32.index as usize];
            return Some(ScriptPodTypeInline {
                self_ref: builtins.pod_f32,
                data: pod_type.clone(),
            });
        }
        if val.is_u32() {
            let pod_type = &self.pod_types[builtins.pod_u32.index as usize];
            return Some(ScriptPodTypeInline {
                self_ref: builtins.pod_u32,
                data: pod_type.clone(),
            });
        }
        if val.is_i32() {
            let pod_type = &self.pod_types[builtins.pod_i32.index as usize];
            return Some(ScriptPodTypeInline {
                self_ref: builtins.pod_i32,
                data: pod_type.clone(),
            });
        }
        if val.is_f16() {
            let pod_type = &self.pod_types[builtins.pod_f16.index as usize];
            return Some(ScriptPodTypeInline {
                self_ref: builtins.pod_f16,
                data: pod_type.clone(),
            });
        }
        if val.is_bool() {
            let pod_type = &self.pod_types[builtins.pod_bool.index as usize];
            return Some(ScriptPodTypeInline {
                self_ref: builtins.pod_bool,
                data: pod_type.clone(),
            });
        }
        None
    }
    pub fn finalize_maybe_pod_type(
        &mut self,
        ptr: ScriptObject,
        builtins: &ScriptPodBuiltins,
        trap: ScriptTrap,
    ) {
        let object = &self.objects[ptr];
        if object.tag.is_pod_type() {
            let mut kvs = Vec::new();
            let mut pod_type = id!(pod_unknown);
            let mut walk = ptr;
            loop {
                let object = &self.objects[walk];
                if object.tag.is_vec2() {
                    for kv in object.vec.iter().rev() {
                        kvs.push(kv);
                    }
                }
                if let Some(next_ptr) = object.proto.as_object() {
                    walk = next_ptr
                } else {
                    pod_type = object.proto.as_id().unwrap_or(pod_type);
                    break;
                }
            }
            // alright we have our properties
            // now lets build a pod_type from it
            match pod_type {
                id!(pod_array) => {
                    if kvs.len() == 1 {
                        if let Some(ty) = self.pod_type_inline(kvs[0].value, builtins) {
                            let pt = self.new_pod_type(
                                ptr,
                                None,
                                ScriptPodTy::VariableArray {
                                    align_of: ty.data.ty.align_of(),
                                    ty: Box::new(ty),
                                },
                                NIL,
                            );
                            self.set_object_pod_type(ptr, pt);
                            self.set_notproto(ptr);
                            self.freeze(ptr);
                            return;
                        }
                    } else if kvs.len() == 2 {
                        if let Some(ty) = self.pod_type_inline(kvs[1].value, builtins) {
                            if let Some(len) = kvs[0].value.as_number() {
                                let len = len as usize;
                                let Some(array) = fixed_array_type(ty, len) else {
                                    script_err_pod!(trap, "invalid pod array layout for {} elements", len);
                                    return;
                                };

                                let pt = self.new_pod_type(ptr, None, array, NIL);
                                self.set_object_pod_type(ptr, pt);
                                self.set_notproto(ptr);
                                self.freeze(ptr);
                                return;
                            }
                        }
                    }
                    script_err_pod!(trap, "pod array definition requires [element_type] or [length, element_type], got {} elements", kvs.len());
                    return;
                }
                id!(pod_struct) => {
                    // alright lets build a struct
                    let mut fields = Vec::new();
                    let mut methods = Vec::new();
                    for kv in kvs.iter().rev() {
                        if let Some(ty) = self.pod_type_inline(kv.value, builtins) {
                            if let Some(name) = kv.key.as_id() {
                                fields.push(ScriptPodField {
                                    name,
                                    ty,
                                    default: kv.value,
                                });
                                continue;
                            }
                        }
                        if let Some(obj) = kv.value.as_object() {
                            if self.is_fn(obj) {
                                // functions are methods
                                methods.push(obj);
                                continue;
                            }
                        }

                        script_err_pod!(trap, "pod struct field {:?} is not a pod type", kv.key);
                    }

                    // Use centralized layout calculation
                    let pt = self.new_pod_type(ptr, None, ScriptPodTy::new_struct(fields), NIL);
                    self.set_object_pod_type(ptr, pt);
                    self.set_notproto(ptr);
                    self.freeze(ptr);
                }
                _x => {
                    script_err_pod!(trap, "pod type {:?} cannot be extended (only pod_array and pod_struct are extendable)", pod_type);
                    return;
                }
            }
        }
    }

    pub fn pod_def_atom(
        &mut self,
        pod_module: ScriptObject,
        name: LiveId,
        alias: Option<LiveId>,
        ty: ScriptPodTy,
        helper_name: LiveId,
        default: ScriptValue,
    ) -> ScriptPodType {
        let pod_obj = self.new_with_proto(helper_name.into());
        if ty != ScriptPodTy::UndefinedStruct && ty != ScriptPodTy::ArrayBuilder {
            self.set_notproto(pod_obj);
        }
        let pt = self.new_pod_type(pod_obj, Some(name), ty, default);
        self.set_object_storage_vec2(pod_obj);
        self.set_object_pod_type(pod_obj, pt);
        self.set_value_def(pod_module, name.into(), pod_obj.into());
        if let Some(alias) = alias {
            self.set_value_def(pod_module, alias.into(), pod_obj.into());
        }
        pt
    }

    pub fn pod_def_vec(
        &mut self,
        pod_module: ScriptObject,
        name: LiveId,
        alias: Option<LiveId>,
        builtin: ScriptPodVec,
    ) -> ScriptPodType {
        let pod_obj = self.new_with_proto(name.into());
        let vec_ty = self.new_pod_type(pod_obj, Some(name), ScriptPodTy::Vec(builtin), NIL);
        self.set_object_pod_type(pod_obj, vec_ty);
        self.set_notproto(pod_obj);
        self.freeze(pod_obj);
        self.set_value_def(pod_module, name.into(), pod_obj.into());
        if let Some(alias) = alias {
            self.set_value_def(pod_module, alias.into(), pod_obj.into());
        }
        return vec_ty;
    }

    pub fn pod_def_mat(
        &mut self,
        pod_module: ScriptObject,
        name: LiveId,
        builtin: ScriptPodMat,
    ) -> ScriptPodType {
        let pod_obj = self.new_with_proto(name.into());
        let mat_ty = self.new_pod_type(pod_obj, Some(name), ScriptPodTy::Mat(builtin), NIL);
        self.set_object_pod_type(pod_obj, mat_ty);
        self.set_notproto(pod_obj);
        self.freeze(pod_obj);
        self.set_value_def(pod_module, name.into(), pod_obj.into());
        return mat_ty;
    }

    // PODS

    #[inline]
    fn scalar_value_bits(&self, value: ScriptValue, dest: ScriptPodType) -> Option<u64> {
        let ty = &self.pod_types[dest.index as usize].ty;
        if let Some(p) = value.as_pod() {
            let pod = self.pods.get_checked(p)?;
            if pod.ty == dest {
                return Some(read_scalar_bits(&pod.data, 0, ty.size_of_impl()));
            }
        }
        let x = value.as_number().or_else(|| self.pod_scalar_number(value))?;
        Some(match ty {
            ScriptPodTy::BF16 => crate::shader_ir::bf16_bits(x as f32) as u64,
            ScriptPodTy::I8 => x as i8 as u64,
            ScriptPodTy::U8 => x as u8 as u64,
            ScriptPodTy::I16 => x as i16 as u64,
            ScriptPodTy::U16 => x as u16 as u64,
            ScriptPodTy::I64 => x as i64 as u64,
            ScriptPodTy::U64 => x as u64,
            _ => return None,
        })
    }

    pub fn new_pod(&mut self, ty: ScriptPodType) -> ScriptPod {
        self.pod_edit(POD_EDIT_NEW, ScriptPod::default(), ty, LiveId(0)).pod
    }

    fn new_pod_impl(&mut self, ty: ScriptPodType) -> ScriptPod {
        // Pods carry no refusal sentinel, so a refused charge still allocates
        // this one value; the recorded limit error bails the VM before the
        // next opcode, which bounds the overshoot to a single pod.
        let data_bytes = self.pod_types[ty.index as usize]
            .ty
            .size_of_impl()
            .next_multiple_of(4);
        let _ = self.charge_allocation(
            std::mem::size_of::<ScriptPodData>().saturating_add(data_bytes),
            "creating a pod value",
        );
        let pod_ty = &self.pod_types[ty.index as usize];
        if let Some(ptr) = self.pods_free.pop() {
            let pod = &mut self.pods[ptr];
            pod.ty = ty;
            pod.tag.set_alloced();
            pod.data
                .resize(pod_ty.ty.size_of_impl().next_multiple_of(4) >> 2, 0);
            // Reused slots keep existing words when size stays equal.
            // Always zero so old pod contents cannot leak into a fresh allocation.
            pod.data.fill(0);
            ptr
        } else {
            reserve_free_list(&mut self.pods_free, self.pods.len() + 1);
            let (index, generation) = self.pods.push(ScriptPodData {
                ty,
                ..Default::default()
            });
            let ptr = ScriptPod::new(index, generation);
            let pod = &mut self.pods[ptr];
            pod.tag.set_alloced();
            pod.data
                .resize(pod_ty.ty.size_of_impl().next_multiple_of(4) >> 2, 0);
            ptr
        }
    }

    // POD writing

    pub fn set_pod_field(
        &self,
        pod: ScriptPod,
        field: ScriptValue,
        _value: ScriptValue,
        _trap: ScriptTrap,
    ) -> ScriptValue {
        let _pod = &self.pods[pod];
        println!(
            "pod_heap::set_pod_field - Want to set pod field {}, but not impplemented",
            field
        );
        NIL
    }

    pub fn pod_pop_to_me(
        &mut self,
        pod_ptr: ScriptPod,
        offset: &mut ScriptPodOffset,
        _field: ScriptValue,
        value: ScriptValue,
        builtins: &ScriptPodBuiltins,
        trap: ScriptTrap,
    ) {
        let pod_ty_index = self.pods[pod_ptr].ty.index as usize;

        // if we are constructing an array, set the type here
        if let ScriptPodTy::ArrayBuilder = &self.pod_types[pod_ty_index].ty {
            let ty = if let Some(ty) = self.pod_type_inline(value, builtins) {
                ty
            } else {
                script_err_pod!(
                    trap,
                    "pod type mismatch: value {:?} is not a valid pod element",
                    value.value_type()
                );
                return;
            };
            if let Some(last_ty) = self.pods[pod_ptr].tag.as_array_builder() {
                if last_ty != ty.self_ref {
                    script_err_pod!(trap, "pod array element type mismatch: array expects element type index {}, got {}", last_ty.index, ty.self_ref.index);
                    return;
                }
            } else {
                self.pods[pod_ptr].tag.set_array_builder(ty.self_ref);
            }
        }

        let pod = &mut self.pods[pod_ptr];
        let mut out_data = Vec::new();
        std::mem::swap(&mut out_data, &mut pod.data);
        let pod_ty = pod.ty;
        let pod_type = &self.pod_types[pod_ty.index as usize];
        // alright lets write 'value' into our current offset slot
        // our current offset slot is
        match &pod_type.ty {
            ScriptPodTy::Struct {
                fields, ..
            } => {
                // struct. ok so we are at field
                if let Some(field) = fields.get(offset.field_index) {
                    // align the field offset
                    let align_bytes = field.ty.data.ty.align_of();
                    let rem = offset.offset_of % align_bytes;
                    if rem != 0 {
                        offset.offset_of += align_bytes - rem
                    }

                    self.pod_write_field(&field.ty, offset.offset_of, &mut out_data, value, trap);
                    // alright lets do the align and all that
                    offset.field_index += 1;
                    offset.offset_of += field.ty.data.ty.size_of();
                } else {
                    script_err_pod!(
                        trap,
                        "pod struct has too many fields: field index {} >= field count {}",
                        offset.field_index,
                        fields.len()
                    );
                }
            }
            ScriptPodTy::ArrayBuilder => {
                if let Some(ty) = pod.tag.as_array_builder() {
                    let pod_type = &self.pod_types[ty.index as usize];
                    let Some(end) = array_stride(&pod_type.ty).and_then(|stride| offset.offset_of.checked_add(stride)) else {
                        pod.data = out_data;
                        script_err_pod!(trap, "invalid pod array element layout");
                        return;
                    };
                    let no_u32 = end >> 2;
                    if end & 3 > 0 {
                        out_data.resize(no_u32 + 1, 0);
                    } else {
                        out_data.resize(no_u32, 0);
                    }
                    let element_ty = ScriptPodTypeInline {
                        self_ref: ty,
                        data: pod_type.clone(),
                    };
                    self.pod_write_field(&element_ty, offset.offset_of, &mut out_data, value, trap);
                    offset.offset_of = end;
                }
            }
            ScriptPodTy::FixedArray {
                align_of: _,
                size_of: _,
                len: _,
                ty: _,
            } => {}
            ScriptPodTy::VariableArray { align_of: _, ty: _ } => {}
            ScriptPodTy::Vec(ot) => {
                offset.offset_of +=
                    self.pod_write_vec(ot, offset.offset_of, &mut out_data, value, trap);
            }
            ScriptPodTy::Mat(mt) => {
                if let Some(value) = value.as_number() {
                    if offset.offset_of >= mt.elem_size() * mt.dim() {
                        script_err_pod!(
                            trap,
                            "pod matrix has too many elements: offset {} >= size {}",
                            offset.offset_of,
                            mt.elem_size() * mt.dim()
                        );
                    } else {
                        out_data[offset.offset_of >> 2] = (value as f32).to_bits();
                        offset.offset_of += mt.elem_size()
                    }
                } else if let Some(_in_pod) = value.as_pod() {
                    script_err_pod!(trap, "pod matrix expects scalar values, got pod");
                } else {
                    script_err_pod!(
                        trap,
                        "pod matrix expects number, got {:?}",
                        value.value_type()
                    );
                }
            }
            ScriptPodTy::BF16 | ScriptPodTy::I8 | ScriptPodTy::U8 | ScriptPodTy::I16
            | ScriptPodTy::U16 | ScriptPodTy::I64 | ScriptPodTy::U64 => {
                if offset.field_index != 0 {
                    script_err_pod!(trap, "scalar constructor takes one argument");
                } else if let Some(bits) = self.scalar_value_bits(value, pod_ty) {
                    let size = pod_type.ty.size_of_impl();
                    write_scalar_bits(&mut out_data, 0, size, bits);
                    offset.field_index = 1;
                    offset.offset_of = size;
                } else {
                    script_err_pod!(trap, "expected a number for {:?}", pod_type.ty);
                }
            }
            ScriptPodTy::F32 => {
                if offset.field_index > 0 {
                    script_err_pod!(trap, "f32 constructor takes exactly 1 arg, got more");
                } else if let Some(v) = value.as_number() {
                    out_data.resize(1, 0);
                    out_data[0] = (v as f32).to_bits();
                    offset.field_index = 1;
                    offset.offset_of = 4;
                } else {
                    script_err_pod!(
                        trap,
                        "f32 constructor expects number, got {:?}",
                        value.value_type()
                    );
                }
            }
            ScriptPodTy::F16 => {
                if offset.field_index > 0 {
                    script_err_pod!(trap, "f16 constructor takes exactly 1 arg, got more");
                } else if let Some(v) = value.as_number() {
                    out_data.resize(1, 0);
                    out_data[0] = f32_to_f16(v as f32) as u32;
                    offset.field_index = 1;
                    offset.offset_of = 2;
                } else {
                    script_err_pod!(
                        trap,
                        "f16 constructor expects number, got {:?}",
                        value.value_type()
                    );
                }
            }
            ScriptPodTy::U32 => {
                if offset.field_index > 0 {
                    script_err_pod!(trap, "u32 constructor takes exactly 1 arg, got more");
                } else if let Some(v) = value.as_number() {
                    out_data.resize(1, 0);
                    out_data[0] = v as u32;
                    offset.field_index = 1;
                    offset.offset_of = 4;
                } else {
                    script_err_pod!(
                        trap,
                        "u32 constructor expects number, got {:?}",
                        value.value_type()
                    );
                }
            }
            ScriptPodTy::I32 => {
                if offset.field_index > 0 {
                    script_err_pod!(trap, "i32 constructor takes exactly 1 arg, got more");
                } else if let Some(v) = value.as_number() {
                    out_data.resize(1, 0);
                    out_data[0] = (v as i32) as u32;
                    offset.field_index = 1;
                    offset.offset_of = 4;
                } else {
                    script_err_pod!(
                        trap,
                        "i32 constructor expects number, got {:?}",
                        value.value_type()
                    );
                }
            }
            ScriptPodTy::Bool => {
                if offset.field_index > 0 {
                    script_err_pod!(trap, "bool constructor takes exactly 1 arg, got more");
                } else if let Some(v) = value.as_bool() {
                    out_data.resize(1, 0);
                    out_data[0] = if v { 1 } else { 0 };
                    offset.field_index = 1;
                    offset.offset_of = 4;
                } else {
                    script_err_pod!(
                        trap,
                        "bool constructor expects bool, got {:?}",
                        value.value_type()
                    );
                }
            }
            _ => {
                script_err_unexpected!(trap, "unexpected pod type {:?} in pop_to_me", pod_type.ty);
            }
        }
        std::mem::swap(&mut out_data, &mut self.pods[pod_ptr].data);
    }

    /// The number a scalar pod holds: what `int(x)`, `i32(x)`, `u32(x)`,
    /// `f32(x)` and `f16(x)` return in script code. They stay pods (a shader
    /// declaration such as `uniform(float(1.0))` takes its type from one),
    /// and read as that number wherever script code wants a number: an
    /// array index, arithmetic, a comparison. Any other value is `None`.
    #[relax_api(run)]
    pub fn pod_scalar_number(&self, value: ScriptValue) -> Option<f64> {
        let pod = value.as_pod()?;
        let pod = self.pods.get_checked(pod)?;
        let bits = *pod.data.first()?;
        match self.pod_types[pod.ty.index as usize].ty {
            ScriptPodTy::F32 => Some(f32::from_bits(bits) as f64),
            ScriptPodTy::F16 => Some(f16_to_f32(bits as u16) as f64),
            ScriptPodTy::U32 => Some(bits as f64),
            ScriptPodTy::I32 => Some(bits as i32 as f64),
            ScriptPodTy::BF16 => Some(f32::from_bits(bits << 16) as f64),
            ScriptPodTy::I8 => Some(bits as i8 as f64),
            ScriptPodTy::U8 => Some(bits as u8 as f64),
            ScriptPodTy::I16 => Some(bits as i16 as f64),
            ScriptPodTy::U16 => Some(bits as u16 as f64),
            ScriptPodTy::I64 => Some(read_scalar_bits(&pod.data, 0, 8) as i64 as f64),
            ScriptPodTy::U64 => Some(read_scalar_bits(&pod.data, 0, 8) as f64),
            _ => None,
        }
    }

    /// A scalar pod of type `ty` holding `bits` (little-endian, the type's
    /// size): what a `0xffu8` or `u64::MAX` literal evaluates to.
    #[relax_api(run)]
    pub fn new_scalar_pod(&mut self, ty: ScriptPodType, bits: u64) -> ScriptPod {
        let pod = self.new_pod(ty);
        let size = self.pod_types[ty.index as usize].ty.size_of_impl();
        write_scalar_bits(&mut self.pods[pod].data, 0, size, bits);
        pod
    }

    /// The exact value of a `u64` scalar pod (no f64 round trip).
    #[relax_api(run)]
    pub fn pod_scalar_u64(&self, value: ScriptValue) -> Option<u64> {
        let pod = self.pods.get_checked(value.as_pod()?)?;
        matches!(self.pod_types[pod.ty.index as usize].ty, ScriptPodTy::U64).then(|| read_scalar_bits(&pod.data, 0, 8))
    }

    /// The exact value of an `i64` scalar pod (no f64 round trip).
    #[relax_api(run)]
    pub fn pod_scalar_i64(&self, value: ScriptValue) -> Option<i64> {
        let pod = self.pods.get_checked(value.as_pod()?)?;
        matches!(self.pod_types[pod.ty.index as usize].ty, ScriptPodTy::I64).then(|| read_scalar_bits(&pod.data, 0, 8) as i64)
    }

    /// Whether `value` is a scalar number pod (`u8(1)`, `0xffu8`, `1u64`).
    pub fn is_scalar_pod(&self, value: ScriptValue) -> bool {
        self.pod_scalar_number(value).is_some()
    }

    pub fn pod_check_arg_total(
        &mut self,
        pod: ScriptPod,
        offset: ScriptPodOffset,
        trap: ScriptTrap,
    ) {
        let pod = &mut self.pods[pod];
        let pod_type = &self.pod_types[pod.ty.index as usize];
        let size_of = pod_type.ty.size_of();
        if offset.offset_of == 0 {
            // empty. lets do it zero'ed
            return;
        }
        // not enough

        if size_of != offset.offset_of {
            match &pod_type.ty {
                ScriptPodTy::ArrayBuilder => return,
                // The caller supplies every field. The struct's tail padding
                // remains zeroed, just as it does between fields.
                ScriptPodTy::Struct { fields, align_of, .. }
                    if offset.field_index == fields.len() &&
                        offset.offset_of.checked_next_multiple_of(*align_of) == Some(size_of) => return,
                ScriptPodTy::Vec(vt) => {
                    if offset.offset_of == vt.elem_size() {
                        if vt.elem_size() == 2 {
                            let fill = pod.data[0] & 0xffff;
                            for i in 0..pod_type.ty.size_of() >> 2 {
                                pod.data[i] = (fill) | (fill << 16)
                            }
                        } else {
                            let fill = pod.data[0];
                            for i in 1..pod_type.ty.size_of() >> 2 {
                                pod.data[i] = fill
                            }
                        }
                        return;
                    }
                }
                ScriptPodTy::Mat(mt) => {
                    if offset.offset_of == mt.elem_size() {
                        if mt.elem_size() == 2 {
                            let fill = pod.data[0] & 0xffff;
                            for i in 0..pod_type.ty.size_of() >> 2 {
                                pod.data[i] = (fill) | (fill << 16)
                            }
                        } else {
                            let fill = pod.data[0];
                            for i in 1..pod_type.ty.size_of() >> 2 {
                                pod.data[i] = fill
                            }
                        }
                        return;
                    }
                }
                _ => {}
            }
        } else {
            return;
        }
        script_err_pod!(
            trap,
            "pod constructor incomplete: provided {} bytes, expected {}",
            offset.offset_of,
            size_of
        );
    }

    fn pod_write_vec(
        &self,
        ot: &ScriptPodVec,
        offset_of: usize,
        out_data: &mut [u32],
        value: ScriptValue,
        trap: ScriptTrap,
    ) -> usize {
        // A scalar pod (`i32(x)`, `f32(x)`, ...) is one component, as in shader source:
        // `vec3i(i32(a), i32(b), i32(c))`.
        if let Some(scalar) = value.as_pod() {
            let pod = &self.pods[scalar];
            let word = pod.data.first().copied().unwrap_or(0);
            let plain = match self.pod_types[pod.ty.index as usize].ty {
                ScriptPodTy::F32 => Some(ScriptValue::from_f64(f32::from_bits(word) as f64)),
                ScriptPodTy::F16 => Some(ScriptValue::from_f64(f16_to_f32(word as u16) as f64)),
                ScriptPodTy::U32 => Some(ScriptValue::from_f64(word as f64)),
                ScriptPodTy::I32 => Some(ScriptValue::from_f64(word as i32 as f64)),
                ScriptPodTy::Bool => Some(ScriptValue::from_bool(word != 0)),
                _ => None,
            };
            if let Some(plain) = plain {
                return self.pod_write_vec(ot, offset_of, out_data, plain, trap);
            }
        }
        if let Some(value) = value.as_number() {
            if offset_of >= ot.elem_size() * ot.dims() {
                script_err_pod!(
                    trap,
                    "pod {} has too many components: offset {} >= size {}",
                    ot.name(),
                    offset_of,
                    ot.elem_size() * ot.dims()
                );
                return 0;
            } else {
                let o = offset_of;
                let o2 = o >> 2;
                match ot {
                    ScriptPodVec::Vec2f | ScriptPodVec::Vec3f | ScriptPodVec::Vec4f => {
                        out_data[o2] = (value as f32).to_bits();
                    }
                    ScriptPodVec::Vec2h | ScriptPodVec::Vec3h | ScriptPodVec::Vec4h => {
                        let u = f32_to_f16(value as f32);
                        if o & 3 >= 2 {
                            out_data[o >> 2] |= (u as u32) << 16;
                        } else {
                            out_data[o >> 2] = u as u32;
                        }
                    }
                    ScriptPodVec::Vec2u | ScriptPodVec::Vec3u | ScriptPodVec::Vec4u => {
                        out_data[o2] = value as u32;
                    }
                    ScriptPodVec::Vec2i | ScriptPodVec::Vec3i | ScriptPodVec::Vec4i => {
                        out_data[o2] = value as i32 as u32;
                    }
                    ScriptPodVec::Vec2b | ScriptPodVec::Vec3b | ScriptPodVec::Vec4b => {
                        out_data[o2] = value as i32 as u32;
                    }
                }
                return ot.elem_size();
            }
        } else if let Some(value) = value.as_bool() {
            if offset_of >= ot.elem_size() * ot.dims() {
                script_err_pod!(
                    trap,
                    "pod {} has too many components: offset {} >= size {}",
                    ot.name(),
                    offset_of,
                    ot.elem_size() * ot.dims()
                );
                return 0;
            } else {
                let o = offset_of;
                let o2 = o >> 2;
                match ot {
                    ScriptPodVec::Vec2b | ScriptPodVec::Vec3b | ScriptPodVec::Vec4b => {
                        out_data[o2] = if value { 1 } else { 0 }
                    }
                    _ => {
                        script_err_pod!(trap, "pod {} does not accept bool values", ot.name());
                    }
                }
                return ot.elem_size();
            }
        } else if let Some(in_pod) = value.as_pod() {
            let in_pod = &self.pods[in_pod];
            let in_pod_ty = &self.pod_types[in_pod.ty.index as usize];
            if let ScriptPodTy::Vec(it) = &in_pod_ty.ty {
                if offset_of + it.dims() * ot.elem_size() > ot.elem_size() * ot.dims() {
                    script_err_pod!(
                        trap,
                        "pod {} + {} exceeds {} capacity: {} + {} > {}",
                        ot.name(),
                        it.name(),
                        ot.name(),
                        offset_of,
                        it.dims() * ot.elem_size(),
                        ot.elem_size() * ot.dims()
                    );
                    return 0;
                } else {
                    // output type
                    let o = offset_of;
                    let o2 = o >> 2;
                    match ot {
                        ScriptPodVec::Vec2f | ScriptPodVec::Vec3f | ScriptPodVec::Vec4f => match it
                        {
                            ScriptPodVec::Vec2f | ScriptPodVec::Vec3f | ScriptPodVec::Vec4f => {
                                for i in 0..it.dims() {
                                    out_data[o2 + i] = in_pod.data[i];
                                }
                            }
                            ScriptPodVec::Vec2h | ScriptPodVec::Vec3h | ScriptPodVec::Vec4h => {
                                for i in 0..it.dims() {
                                    if i & 1 == 1 {
                                        out_data[o2 + i] =
                                            f16_to_f32((in_pod.data[i >> 1] >> 16) as u16)
                                                .to_bits();
                                    } else {
                                        out_data[o2 + i] =
                                            f16_to_f32(in_pod.data[i >> 1] as u16).to_bits()
                                    }
                                }
                            }
                            ScriptPodVec::Vec2u | ScriptPodVec::Vec3u | ScriptPodVec::Vec4u => {
                                for i in 0..it.dims() {
                                    out_data[o2 + i] = (in_pod.data[i] as f32).to_bits();
                                }
                            }
                            ScriptPodVec::Vec2b
                            | ScriptPodVec::Vec3b
                            | ScriptPodVec::Vec4b
                            | ScriptPodVec::Vec2i
                            | ScriptPodVec::Vec3i
                            | ScriptPodVec::Vec4i => {
                                for i in 0..it.dims() {
                                    out_data[o2 + i] = (in_pod.data[i] as i32 as f32).to_bits();
                                }
                            }
                        },
                        ScriptPodVec::Vec2h | ScriptPodVec::Vec3h | ScriptPodVec::Vec4h => match it
                        {
                            ScriptPodVec::Vec2f | ScriptPodVec::Vec3f | ScriptPodVec::Vec4f => {
                                for i in 0..it.dims() {
                                    let u = f32_to_f16(f32::from_bits(in_pod.data[i]));
                                    let op = o + (i << 1);
                                    if op & 3 >= 2 {
                                        out_data[op >> 2] |= (u as u32) << 16;
                                    } else {
                                        out_data[op >> 2] = u as u32;
                                    }
                                }
                            }
                            ScriptPodVec::Vec2h | ScriptPodVec::Vec3h | ScriptPodVec::Vec4h => {
                                for i in (0..it.dims()).step_by(2) {
                                    out_data[o + i >> 1] = in_pod.data[i >> 1];
                                }
                            }
                            ScriptPodVec::Vec2u | ScriptPodVec::Vec3u | ScriptPodVec::Vec4u => {
                                for i in 0..it.dims() {
                                    let u = f32_to_f16(in_pod.data[i] as f32);
                                    let op = o + (i << 1);
                                    if op & 3 >= 2 {
                                        out_data[op >> 2] |= (u as u32) << 16;
                                    } else {
                                        out_data[op >> 2] = u as u32;
                                    }
                                }
                            }
                            ScriptPodVec::Vec2b
                            | ScriptPodVec::Vec3b
                            | ScriptPodVec::Vec4b
                            | ScriptPodVec::Vec2i
                            | ScriptPodVec::Vec3i
                            | ScriptPodVec::Vec4i => {
                                for i in 0..it.dims() {
                                    let u = f32_to_f16(in_pod.data[i] as i32 as f32);
                                    let op = o + (i << 1);
                                    if op & 3 >= 2 {
                                        out_data[op >> 2] |= (u as u32) << 16;
                                    } else {
                                        out_data[op >> 2] = u as u32;
                                    }
                                }
                            }
                        },
                        ScriptPodVec::Vec2u | ScriptPodVec::Vec3u | ScriptPodVec::Vec4u => match it
                        {
                            ScriptPodVec::Vec2f | ScriptPodVec::Vec3f | ScriptPodVec::Vec4f => {
                                for i in 0..it.dims() {
                                    out_data[o2 + i] = f32::from_bits(in_pod.data[i]) as u32;
                                }
                            }
                            ScriptPodVec::Vec2h | ScriptPodVec::Vec3h | ScriptPodVec::Vec4h => {
                                for i in 0..it.dims() {
                                    if i & 1 == 1 {
                                        out_data[o2 + i] =
                                            f16_to_f32((in_pod.data[i >> 1] >> 16) as u16) as u32;
                                    } else {
                                        out_data[o2 + i] =
                                            f16_to_f32(in_pod.data[i >> 1] as u16) as u32;
                                    }
                                }
                            }
                            ScriptPodVec::Vec2u | ScriptPodVec::Vec3u | ScriptPodVec::Vec4u => {
                                for i in 0..it.dims() {
                                    out_data[o2 + i] = in_pod.data[i];
                                }
                            }
                            ScriptPodVec::Vec2b
                            | ScriptPodVec::Vec3b
                            | ScriptPodVec::Vec4b
                            | ScriptPodVec::Vec2i
                            | ScriptPodVec::Vec3i
                            | ScriptPodVec::Vec4i => {
                                for i in 0..it.dims() {
                                    out_data[o2 + i] = in_pod.data[i] as i32 as u32;
                                }
                            }
                        },
                        ScriptPodVec::Vec2i | ScriptPodVec::Vec3i | ScriptPodVec::Vec4i => match it
                        {
                            ScriptPodVec::Vec2f | ScriptPodVec::Vec3f | ScriptPodVec::Vec4f => {
                                for i in 0..it.dims() {
                                    out_data[o2 + i] = f32::from_bits(in_pod.data[i]) as i32 as u32;
                                }
                            }
                            ScriptPodVec::Vec2h | ScriptPodVec::Vec3h | ScriptPodVec::Vec4h => {
                                for i in 0..it.dims() {
                                    if i & 1 == 1 {
                                        out_data[o2 + i] =
                                            f16_to_f32((in_pod.data[i >> 1] >> 16) as u16) as i32
                                                as u32
                                    } else {
                                        out_data[o2 + i] =
                                            f16_to_f32(in_pod.data[i >> 1] as u16) as i32 as u32
                                    }
                                }
                            }
                            ScriptPodVec::Vec2u | ScriptPodVec::Vec3u | ScriptPodVec::Vec4u => {
                                for i in 0..it.dims() {
                                    out_data[o2 + i] = in_pod.data[i] as i32 as u32;
                                }
                            }
                            ScriptPodVec::Vec2b
                            | ScriptPodVec::Vec3b
                            | ScriptPodVec::Vec4b
                            | ScriptPodVec::Vec2i
                            | ScriptPodVec::Vec3i
                            | ScriptPodVec::Vec4i => {
                                for i in 0..it.dims() {
                                    out_data[o2 + i] = in_pod.data[i];
                                }
                            }
                        },
                        ScriptPodVec::Vec2b | ScriptPodVec::Vec3b | ScriptPodVec::Vec4b => match it
                        {
                            ScriptPodVec::Vec2f | ScriptPodVec::Vec3f | ScriptPodVec::Vec4f => {
                                for i in 0..it.dims() {
                                    out_data[o2 + i] = if f32::from_bits(in_pod.data[i]) as u32 != 0
                                    {
                                        1
                                    } else {
                                        0
                                    };
                                }
                            }
                            ScriptPodVec::Vec2h | ScriptPodVec::Vec3h | ScriptPodVec::Vec4h => {
                                for i in 0..it.dims() {
                                    if i & 1 == 1 {
                                        out_data[o2 + i] =
                                            if f16_to_f32((in_pod.data[i >> 1] >> 16) as u16) as i32
                                                as u32
                                                != 0
                                            {
                                                1
                                            } else {
                                                0
                                            }
                                    } else {
                                        out_data[o2 + i] =
                                            if f16_to_f32(in_pod.data[i >> 1] as u16) as i32 as u32
                                                != 0
                                            {
                                                1
                                            } else {
                                                0
                                            }
                                    }
                                }
                            }
                            ScriptPodVec::Vec2u | ScriptPodVec::Vec3u | ScriptPodVec::Vec4u => {
                                for i in 0..it.dims() {
                                    out_data[o2 + i] = if in_pod.data[i] as i32 as u32 != 0 {
                                        1
                                    } else {
                                        0
                                    };
                                }
                            }
                            ScriptPodVec::Vec2i | ScriptPodVec::Vec3i | ScriptPodVec::Vec4i => {
                                for i in 0..it.dims() {
                                    out_data[o2 + i] = if in_pod.data[i] != 0 { 1 } else { 0 };
                                }
                            }
                            ScriptPodVec::Vec2b | ScriptPodVec::Vec3b | ScriptPodVec::Vec4b => {
                                for i in 0..it.dims() {
                                    out_data[o2 + i] = in_pod.data[i];
                                }
                            }
                        },
                    }
                    return it.dims() * ot.elem_size();
                }
            } else {
                script_err_pod!(
                    trap,
                    "pod {} expects vector input, got {:?}",
                    ot.name(),
                    in_pod_ty.ty
                );
            }
        } else {
            script_err_pod!(
                trap,
                "pod {} expects number, bool or vector, got {:?}",
                ot.name(),
                value.value_type()
            );
        }
        0
    }

    fn pod_write_field(
        &self,
        field_ty: &ScriptPodTypeInline,
        offset_of: usize,
        out_data: &mut Vec<u32>,
        value: ScriptValue,
        trap: ScriptTrap,
    ) {
        match &field_ty.data.ty {
            ScriptPodTy::Void | ScriptPodTy::ArrayBuilder | ScriptPodTy::UndefinedStruct => {
                script_err_unexpected!(trap, "cannot write to pod type {:?}", field_ty.data.ty);
                return;
            }
            ScriptPodTy::BF16 | ScriptPodTy::I8 | ScriptPodTy::U8 | ScriptPodTy::I16
            | ScriptPodTy::U16 | ScriptPodTy::I64 | ScriptPodTy::U64 => {
                if let Some(bits) = self.scalar_value_bits(value, field_ty.self_ref) {
                    write_scalar_bits(out_data, offset_of, field_ty.data.ty.size_of_impl(), bits);
                } else {
                    script_err_pod!(trap, "expected a number for {:?}", field_ty.data.ty);
                }
            }
            ScriptPodTy::Bool => {
                if let Some(value) = value.as_bool() {
                    out_data[offset_of >> 2] = if value { 1 } else { 0 }
                } else {
                    script_err_pod!(
                        trap,
                        "pod bool field expects bool, got {:?}",
                        value.value_type()
                    );
                }
            }
            ScriptPodTy::U32 | ScriptPodTy::AtomicU32 => {
                if let Some(value) = value.as_number() {
                    out_data[offset_of >> 2] = value as u32;
                } else {
                    script_err_pod!(
                        trap,
                        "pod u32 field expects number, got {:?}",
                        value.value_type()
                    );
                }
            }
            ScriptPodTy::I32 | ScriptPodTy::AtomicI32 => {
                if let Some(value) = value.as_number() {
                    out_data[offset_of >> 2] = (value as i32) as u32;
                } else {
                    script_err_pod!(
                        trap,
                        "pod i32 field expects number, got {:?}",
                        value.value_type()
                    );
                }
            }
            ScriptPodTy::F32 => {
                if let Some(value) = value.as_number() {
                    out_data[offset_of >> 2] = (value as f32).to_bits();
                } else if let Some(other_pod) = value.as_pod() {
                    let other_pod = &self.pods[other_pod];
                    let _other_pod_ty = &self.pod_types[other_pod.ty.index as usize];
                    // we should only allow splatting vecs into vecs
                    // how do we figure out we are a vec
                } else {
                    script_err_pod!(
                        trap,
                        "pod f32 field expects number, got {:?}",
                        value.value_type()
                    );
                }
            }
            ScriptPodTy::Vec(_vt) => {
                if let Some(other_pod) = value.as_pod() {
                    let other_pod = &self.pods[other_pod];
                    if other_pod.ty == field_ty.self_ref {
                        let o = offset_of >> 2;
                        for i in 0..other_pod.data.len() {
                            out_data[o + i] = other_pod.data[i]
                        }
                        return;
                    }
                }
                script_err_pod!(
                    trap,
                    "pod vec field expects matching vec type (type index {}), got {:?}",
                    field_ty.self_ref.index,
                    value.value_type()
                );
            }
            ScriptPodTy::Mat(_mt) => {
                if let Some(other_pod) = value.as_pod() {
                    let other_pod = &self.pods[other_pod];
                    if other_pod.ty == field_ty.self_ref {
                        let o = offset_of >> 2;
                        for i in 0..other_pod.data.len() {
                            out_data[o + i] = other_pod.data[i]
                        }
                        return;
                    }
                }
                script_err_pod!(
                    trap,
                    "pod mat field expects matching mat type (type index {}), got {:?}",
                    field_ty.self_ref.index,
                    value.value_type()
                );
            }
            ScriptPodTy::F16 => {
                if let Some(value) = value.as_number() {
                    let u = f32_to_f16(value as f32);
                    if offset_of & 3 >= 2 {
                        out_data[offset_of >> 2] |= (u as u32) << 16;
                    } else {
                        out_data[offset_of >> 2] = u as u32;
                    }
                } else {
                    script_err_pod!(
                        trap,
                        "pod f16 field expects number, got {:?}",
                        value.value_type()
                    );
                }
            }
            ScriptPodTy::Struct { .. } => {
                if let Some(other_pod) = value.as_pod() {
                    let other_pod = &self.pods[other_pod];
                    if other_pod.ty == field_ty.self_ref {
                        let o = offset_of >> 2;
                        for i in 0..other_pod.data.len() {
                            out_data[o + i] = other_pod.data[i]
                        }
                    } else {
                        script_err_pod!(
                            trap,
                            "pod struct field expects type index {}, got type index {}",
                            field_ty.self_ref.index,
                            other_pod.ty.index
                        );
                    }
                } else {
                    script_err_pod!(
                        trap,
                        "pod struct field expects struct, got {:?}",
                        value.value_type()
                    );
                }
            }
            ScriptPodTy::Enum { .. } => {
                todo!()
            }
            ScriptPodTy::FixedArray {
                ty, len, size_of, ..
            } => {
                // alright we're writing to 'fixed array'.
                // lets accept an ArrayBuilder, check if the type fits and the length of the array
                // ifso write it in.
                if let Some(other_pod_ptr) = value.as_pod() {
                    let other_pod = &self.pods[other_pod_ptr];
                    let other_pod_ty = &self.pod_types[other_pod.ty.index as usize];

                    if let ScriptPodTy::ArrayBuilder = &other_pod_ty.ty {
                        // Check element type
                        if let Some(elem_ty) = other_pod.tag.as_array_builder() {
                            if elem_ty != ty.self_ref {
                                script_err_pod!(trap, "pod fixed array element type mismatch: expected type index {}, got {}", ty.self_ref.index, elem_ty.index);
                                return;
                            }
                        } else if *len > 0 {
                            script_err_pod!(
                                trap,
                                "pod fixed array expects ArrayBuilder with {} elements",
                                len
                            );
                            return;
                        }

                        // Check size match
                        // heuristic check based on ArrayBuilder implementation
                        if other_pod.data.len() * 4 < *size_of {
                            script_err_pod!(
                                trap,
                                "pod fixed array has not enough data: got {} bytes, need {}",
                                other_pod.data.len() * 4,
                                size_of
                            );
                            return;
                        }
                        let elem_align = ty.data.ty.align_of();
                        if other_pod.data.len() > *size_of + elem_align {
                            script_err_pod!(
                                trap,
                                "pod fixed array has too much data: got {} u32s, max {}",
                                other_pod.data.len(),
                                *size_of + elem_align
                            );
                            return;
                        }

                        // Copy data
                        let u32_count = *size_of >> 2;
                        let start = offset_of >> 2;
                        if start + u32_count > out_data.len() {
                            script_err_pod!(
                                trap,
                                "pod fixed array write would exceed buffer: {} + {} > {}",
                                start,
                                u32_count,
                                out_data.len()
                            );
                            return;
                        }
                        for i in 0..u32_count {
                            out_data[start + i] = other_pod.data[i];
                        }
                        return;
                    }
                }
                script_err_pod!(
                    trap,
                    "pod fixed array field expects ArrayBuilder, got {:?}",
                    value.value_type()
                );
            }
            ScriptPodTy::VariableArray { ty, .. } => {
                if let Some(other_pod_ptr) = value.as_pod() {
                    let other_pod = &self.pods[other_pod_ptr];
                    let other_pod_ty = &self.pod_types[other_pod.ty.index as usize];

                    if let ScriptPodTy::ArrayBuilder = &other_pod_ty.ty {
                        if let Some(elem_ty) = other_pod.tag.as_array_builder() {
                            if elem_ty != ty.self_ref {
                                script_err_pod!(trap, "pod variable array element type mismatch: expected type index {}, got {}", ty.self_ref.index, elem_ty.index);
                                return;
                            }
                        } else if other_pod.data.len() > 0 {
                            script_err_pod!(trap, "pod variable array expects ArrayBuilder with matching element type");
                            return;
                        }

                        let elem_count_u32 = other_pod.data.len();
                        let start_u32 = offset_of >> 2;

                        out_data.resize(start_u32 + elem_count_u32, 0);

                        for i in 0..elem_count_u32 {
                            out_data[start_u32 + i] = other_pod.data[i];
                        }
                        return;
                    }
                }
                script_err_pod!(
                    trap,
                    "pod variable array field expects ArrayBuilder, got {:?}",
                    value.value_type()
                );
            }
            ScriptPodTy::Packed(p) => {
                let words = (p.size_of() + 3) / 4;
                let start = offset_of >> 2;
                if let Some(other) = value.as_pod() {
                    let other_data = &self.pods[other].data;
                    for i in 0..words {
                        if start + i < out_data.len() && i < other_data.len() {
                            out_data[start + i] = other_data[i];
                        }
                    }
                }
            }
        }
    }

    // POD Reading

    pub fn pod_array_index(
        &mut self,
        pod_ptr: ScriptPod,
        index: usize,
        builtins: &ScriptPodBuiltins,
        trap: ScriptTrap,
    ) -> ScriptValue {
        let pod = &mut self.pods[pod_ptr];
        let pod_ty = pod.ty;
        let pod_type = &self.pod_types[pod_ty.index as usize];

        let elem_ty = match &pod_type.ty {
            ScriptPodTy::ArrayBuilder => pod.tag.as_array_builder(),
            ScriptPodTy::FixedArray { ty, .. } | ScriptPodTy::VariableArray { ty, .. } => Some(ty.self_ref),
            _ => {
                script_err_wrong_value!(
                    trap,
                    "cannot index into pod type {:?} (not an array)",
                    pod_type.ty
                );
                return NIL;
            }
        };

        if let Some(elem_ty) = elem_ty {
            let elem_pod_type = &self.pod_types[elem_ty.index as usize];
            let Some(stride) = array_stride(&elem_pod_type.ty) else {
                script_err_pod!(trap, "invalid pod array element layout");
                return NIL;
            };
            let pod = &self.pods[pod_ptr];
            let count = pod.data.len() * 4 / stride;
            if index >= count {
                script_err_out_of_bounds!(
                    trap,
                    "pod array index {} out of bounds (max index={})",
                    index,
                    count.saturating_sub(1)
                );
                return NIL;
            }

            let offset_of = index * stride;
            match &elem_pod_type.ty {
                ScriptPodTy::BF16 | ScriptPodTy::I8 | ScriptPodTy::U8 | ScriptPodTy::I16
                | ScriptPodTy::U16 | ScriptPodTy::I64 | ScriptPodTy::U64 => {
                    let size = elem_pod_type.ty.size_of_impl();
                    let bits = read_scalar_bits(&pod.data, offset_of, size);
                    let result = self.new_pod(elem_ty);
                    write_scalar_bits(&mut self.pods[result].data, 0, size, bits);
                    return result.into();
                }
                ScriptPodTy::Bool => {
                    if pod.data[offset_of >> 2] == 1 {
                        return TRUE;
                    } else {
                        return FALSE;
                    }
                }
                ScriptPodTy::U32 | ScriptPodTy::AtomicU32 => {
                    return ScriptValue::from_u32(pod.data[offset_of >> 2])
                }
                ScriptPodTy::I32 | ScriptPodTy::AtomicI32 => {
                    return ScriptValue::from_i32(pod.data[offset_of >> 2] as i32)
                }
                ScriptPodTy::F32 => {
                    return ScriptValue::from_f32(f32::from_bits(pod.data[offset_of >> 2]))
                }
                ScriptPodTy::F16 => {
                    if offset_of & 3 >= 2 {
                        return ScriptValue::from_f16(f16_to_f32(
                            (pod.data[offset_of >> 2] >> 16) as u16,
                        ));
                    } else {
                        return ScriptValue::from_f16(f16_to_f32(pod.data[offset_of >> 2] as u16));
                    }
                }
                ScriptPodTy::Vec(vt) => {
                    let range = (offset_of >> 2)..((offset_of + vt.size_of()).div_ceil(4));
                    let pod_type = vt.builtin(builtins);
                    let out_pod_ptr = self.new_pod(pod_type);
                    let mut out_data = Vec::new();
                    std::mem::swap(&mut self.pods[out_pod_ptr].data, &mut out_data);
                    out_data.clear();
                    out_data.extend(&self.pods[pod_ptr].data[range]);
                    std::mem::swap(&mut self.pods[out_pod_ptr].data, &mut out_data);
                    return out_pod_ptr.into();
                }
                ScriptPodTy::Mat(mt) => {
                    let range = (offset_of >> 2)..((offset_of + mt.size_of()) >> 2);
                    let pod_type = mt.builtin(builtins);
                    let out_pod_ptr = self.new_pod(pod_type);
                    let mut out_data = Vec::new();
                    std::mem::swap(&mut self.pods[out_pod_ptr].data, &mut out_data);
                    out_data.clear();
                    out_data.extend(&self.pods[pod_ptr].data[range]);
                    std::mem::swap(&mut self.pods[out_pod_ptr].data, &mut out_data);
                    return out_pod_ptr.into();
                }
                ScriptPodTy::FixedArray { size_of, .. } | ScriptPodTy::Struct { size_of, .. } => {
                    let range = (offset_of >> 2)..((offset_of + size_of) >> 2);
                    let pod_type = elem_ty;
                    let out_pod_ptr = self.new_pod(pod_type);
                    let mut out_data = Vec::new();
                    std::mem::swap(&mut self.pods[out_pod_ptr].data, &mut out_data);
                    out_data.clear();
                    out_data.extend(&self.pods[pod_ptr].data[range]);
                    std::mem::swap(&mut self.pods[out_pod_ptr].data, &mut out_data);
                    return out_pod_ptr.into();
                }
                _ => {}
            }
        }

        NIL
    }

    pub fn pod_field_type(
        &self,
        pod_ty: ScriptPodType,
        field_name: LiveId,
        builtins: &ScriptPodBuiltins,
    ) -> Option<ScriptPodType> {
        let pod_ty = &self.pod_types[pod_ty.index as usize];
        match &pod_ty.ty {
            ScriptPodTy::Struct { fields, .. } => {
                for field in fields {
                    if field.name == field_name {
                        return Some(field.ty.self_ref);
                    }
                }
                None
            }
            ScriptPodTy::Vec(vt) => {
                return makepad_script_derive::pod_swizzle_vec_type!();
            }
            _ => None,
        }
    }

    pub fn pod_read_field(
        &mut self,
        pod_ptr: ScriptPod,
        field: ScriptValue,
        builtins: &ScriptPodBuiltins,
        trap: ScriptTrap,
    ) -> ScriptValue {
        // alright lets get a field
        let field_name = if let Some(id) = field.as_id() {
            id
        } else {
            return script_err_pod!(
                trap,
                "pod field name must be identifier, got {:?}",
                field.value_type()
            );
        };
        let pod = &mut self.pods[pod_ptr];
        let pod_ty = pod.ty;
        let pod_type = &self.pod_types[pod_ty.index as usize];

        // alright lets write 'value' into our current offset slot
        // our current offset slot is
        match &pod_type.ty {
            ScriptPodTy::Struct {
                fields, ..
            } => {
                let mut offset_of = 0;
                // alright we have to return a field now
                // what do we do
                // do we 'new' pod types? or provide a 'window'
                for field in fields {
                    let align_bytes = field.ty.data.ty.align_of();
                    let rem = offset_of % align_bytes;
                    if rem != 0 {
                        offset_of += align_bytes - rem
                    }
                    if field.name == field_name {
                        match &field.ty.data.ty {
                            ScriptPodTy::Void
                            | ScriptPodTy::ArrayBuilder
                            | ScriptPodTy::UndefinedStruct => {
                                script_err_unexpected!(
                                    trap,
                                    "cannot read pod field {:?} with type {:?}",
                                    field_name,
                                    field.ty.data.ty
                                );
                                return NIL;
                            }
                            ScriptPodTy::BF16 | ScriptPodTy::I8 | ScriptPodTy::U8 | ScriptPodTy::I16
                            | ScriptPodTy::U16 | ScriptPodTy::I64 | ScriptPodTy::U64 => {
                                let size = field.ty.data.ty.size_of_impl();
                                let bits = read_scalar_bits(&pod.data, offset_of, size);
                                let result = self.new_pod(field.ty.self_ref);
                                write_scalar_bits(&mut self.pods[result].data, 0, size, bits);
                                return result.into();
                            }
                            ScriptPodTy::Bool => {
                                if pod.data[offset_of >> 2] == 1 {
                                    return TRUE;
                                } else {
                                    return FALSE;
                                }
                            }
                            ScriptPodTy::U32 | ScriptPodTy::AtomicU32 => {
                                return ScriptValue::from_u32(pod.data[offset_of >> 2])
                            }
                            ScriptPodTy::I32 | ScriptPodTy::AtomicI32 => {
                                return ScriptValue::from_i32(pod.data[offset_of >> 2] as i32)
                            }
                            ScriptPodTy::F32 => {
                                return ScriptValue::from_f32(f32::from_bits(
                                    pod.data[offset_of >> 2],
                                ))
                            }
                            ScriptPodTy::F16 => {
                                if offset_of & 3 >= 2 {
                                    return ScriptValue::from_f16(f16_to_f32(
                                        (pod.data[offset_of >> 2] >> 16) as u16,
                                    ));
                                } else {
                                    return ScriptValue::from_f16(f16_to_f32(
                                        pod.data[offset_of >> 2] as u16,
                                    ));
                                }
                            }
                            ScriptPodTy::Vec(vt) => {
                                let range = (offset_of >> 2)..((offset_of + vt.size_of()).div_ceil(4));
                                let pod_type = vt.builtin(builtins);
                                let out_pod_ptr = self.new_pod(pod_type);
                                let mut out_data = Vec::new();
                                std::mem::swap(&mut self.pods[out_pod_ptr].data, &mut out_data);
                                out_data.clear();
                                out_data.extend(&self.pods[pod_ptr].data[range]);
                                std::mem::swap(&mut self.pods[out_pod_ptr].data, &mut out_data);
                                return out_pod_ptr.into();
                            }
                            ScriptPodTy::Mat(mt) => {
                                let range = (offset_of >> 2)..((offset_of + mt.size_of()) >> 2);
                                let pod_type = mt.builtin(builtins);
                                let out_pod_ptr = self.new_pod(pod_type);
                                let mut out_data = Vec::new();
                                std::mem::swap(&mut self.pods[out_pod_ptr].data, &mut out_data);
                                out_data.clear();
                                out_data.extend(&self.pods[pod_ptr].data[range]);
                                std::mem::swap(&mut self.pods[out_pod_ptr].data, &mut out_data);
                                return out_pod_ptr.into();
                            }
                            ScriptPodTy::FixedArray { size_of, .. }
                            | ScriptPodTy::Struct { size_of, .. } => {
                                let range = (offset_of >> 2)..((offset_of + size_of) >> 2);
                                let pod_type = field.ty.self_ref;
                                let out_pod_ptr = self.new_pod(pod_type);
                                let mut out_data = Vec::new();
                                std::mem::swap(&mut self.pods[out_pod_ptr].data, &mut out_data);
                                out_data.clear();
                                out_data.extend(&self.pods[pod_ptr].data[range]);
                                std::mem::swap(&mut self.pods[out_pod_ptr].data, &mut out_data);
                                return out_pod_ptr.into();
                            }
                            ScriptPodTy::Enum { .. } => {
                                todo!()
                            }
                            ScriptPodTy::VariableArray { .. } => {
                                todo!()
                            }
                            ScriptPodTy::Packed(p) => {
                                let range = (offset_of >> 2)..((offset_of + p.size_of()) >> 2);
                                let pod_type = field.ty.self_ref;
                                let out_pod_ptr = self.new_pod(pod_type);
                                let mut out_data = Vec::new();
                                std::mem::swap(&mut self.pods[out_pod_ptr].data, &mut out_data);
                                out_data.clear();
                                out_data.extend(&self.pods[pod_ptr].data[range]);
                                std::mem::swap(&mut self.pods[out_pod_ptr].data, &mut out_data);
                                return out_pod_ptr.into();
                            }
                        }
                    }
                    offset_of += field.ty.data.ty.size_of();
                }
                return script_err_pod!(trap, "pod struct has no field {:?}", field_name);
            }
            ScriptPodTy::Vec(vt) => {
                // we support reading fields and swizzles
                let mut data = [0u32; 4];
                let data_in = &pod.data;
                for i in 0..data.len().min(data_in.len()) {
                    data[i] = data_in[i]
                }
                return makepad_script_derive::pod_swizzle_vec_match!();
            }
            ScriptPodTy::Mat(_mt) => {}
            _ => {}
        }
        NIL
    }

    // Swizzle reading

    pub fn pod_swizzle_vec1(
        &self,
        vec: ScriptPodVec,
        data: [u32; 4],
        x: usize,
        trap: ScriptTrap,
    ) -> ScriptValue {
        if x >= vec.dims() {
            return script_err_pod!(
                trap,
                "pod {} swizzle component {} out of range (max={})",
                vec.name(),
                x,
                vec.dims() - 1
            );
        }
        match vec {
            ScriptPodVec::Vec2f | ScriptPodVec::Vec3f | ScriptPodVec::Vec4f => {
                return ScriptValue::from_f32(f32::from_bits(data[x]))
            }
            ScriptPodVec::Vec2h | ScriptPodVec::Vec3h | ScriptPodVec::Vec4h => {
                if x & 1 == 1 {
                    return ScriptValue::from_f16(f16_to_f32((data[x >> 1] >> 16) as u16));
                } else {
                    return ScriptValue::from_f16(f16_to_f32(data[x >> 1] as u16));
                }
            }
            ScriptPodVec::Vec2u | ScriptPodVec::Vec3u | ScriptPodVec::Vec4u => {
                return ScriptValue::from_u32(data[x])
            }
            ScriptPodVec::Vec2i | ScriptPodVec::Vec3i | ScriptPodVec::Vec4i => {
                return ScriptValue::from_i32(data[x] as i32)
            }
            ScriptPodVec::Vec2b | ScriptPodVec::Vec3b | ScriptPodVec::Vec4b => {
                return ScriptValue::from_bool(data[x] as i32 != 0)
            }
        }
    }

    pub fn pod_swizzle_vec<const N: usize>(
        &mut self,
        vec: ScriptPodVec,
        data: [u32; 4],
        swiz: [usize; N],
        builtins: &ScriptPodBuiltins,
        _trap: ScriptTrap,
    ) -> ScriptValue {
        let pod_type = match N {
            2 => match vec {
                ScriptPodVec::Vec2f | ScriptPodVec::Vec3f | ScriptPodVec::Vec4f => {
                    builtins.pod_vec2f
                }
                ScriptPodVec::Vec2h | ScriptPodVec::Vec3h | ScriptPodVec::Vec4h => {
                    builtins.pod_vec2h
                }
                ScriptPodVec::Vec2u | ScriptPodVec::Vec3u | ScriptPodVec::Vec4u => {
                    builtins.pod_vec2u
                }
                ScriptPodVec::Vec2i | ScriptPodVec::Vec3i | ScriptPodVec::Vec4i => {
                    builtins.pod_vec2i
                }
                ScriptPodVec::Vec2b | ScriptPodVec::Vec3b | ScriptPodVec::Vec4b => {
                    builtins.pod_vec2b
                }
            },
            3 => match vec {
                ScriptPodVec::Vec2f | ScriptPodVec::Vec3f | ScriptPodVec::Vec4f => {
                    builtins.pod_vec3f
                }
                ScriptPodVec::Vec2h | ScriptPodVec::Vec3h | ScriptPodVec::Vec4h => {
                    builtins.pod_vec3h
                }
                ScriptPodVec::Vec2u | ScriptPodVec::Vec3u | ScriptPodVec::Vec4u => {
                    builtins.pod_vec3u
                }
                ScriptPodVec::Vec2i | ScriptPodVec::Vec3i | ScriptPodVec::Vec4i => {
                    builtins.pod_vec3i
                }
                ScriptPodVec::Vec2b | ScriptPodVec::Vec3b | ScriptPodVec::Vec4b => {
                    builtins.pod_vec3b
                }
            },
            4 => match vec {
                ScriptPodVec::Vec2f | ScriptPodVec::Vec3f | ScriptPodVec::Vec4f => {
                    builtins.pod_vec4f
                }
                ScriptPodVec::Vec2h | ScriptPodVec::Vec3h | ScriptPodVec::Vec4h => {
                    builtins.pod_vec4h
                }
                ScriptPodVec::Vec2u | ScriptPodVec::Vec3u | ScriptPodVec::Vec4u => {
                    builtins.pod_vec4u
                }
                ScriptPodVec::Vec2i | ScriptPodVec::Vec3i | ScriptPodVec::Vec4i => {
                    builtins.pod_vec4i
                }
                ScriptPodVec::Vec2b | ScriptPodVec::Vec3b | ScriptPodVec::Vec4b => {
                    builtins.pod_vec4b
                }
            },
            _ => panic!(),
        };
        // lets create a pod with type_name
        let pod_ptr = self.new_pod(pod_type);
        let pod = &mut self.pods[pod_ptr];
        let pod_data = &mut pod.data;

        match vec {
            ScriptPodVec::Vec2f
            | ScriptPodVec::Vec3f
            | ScriptPodVec::Vec4f
            | ScriptPodVec::Vec2u
            | ScriptPodVec::Vec3u
            | ScriptPodVec::Vec4u
            | ScriptPodVec::Vec2i
            | ScriptPodVec::Vec3i
            | ScriptPodVec::Vec4i
            | ScriptPodVec::Vec2b
            | ScriptPodVec::Vec3b
            | ScriptPodVec::Vec4b => {
                for (i, swiz) in swiz.iter().enumerate() {
                    pod_data[i] = data[*swiz];
                }
                pod_ptr.into()
            }
            ScriptPodVec::Vec2h | ScriptPodVec::Vec3h | ScriptPodVec::Vec4h => {
                // alright lets swizzle a half float into u32
                pod_ptr.into()
            }
        }
    }

    // Shader compiler use

    pub fn pod_check_abstract_constructor_arg(
        &self,
        pod_ty: ScriptPodType,
        offset: &mut ScriptPodOffset,
        trap: ScriptTrap,
    ) {
        let pod_ty_data = &self.pod_types[pod_ty.index as usize];
        match &pod_ty_data.ty {
            // cross casting numbers
            ty if ty.is_number() => {
                if offset.field_index > 0 {
                    script_err_pod!(trap, "scalar pod constructor takes exactly 1 arg, got more");
                    return;
                }
                offset.field_index += 1;
                return;
            }
            ScriptPodTy::Vec(v1) => {
                // what do we
                // check field counter
                if offset.field_index + 1 > v1.dims() {
                    script_err_pod!(
                        trap,
                        "pod {} constructor: arg {} exceeds {} components",
                        v1.name(),
                        offset.field_index + 1,
                        v1.dims()
                    );
                }
                offset.field_index += 1;
                return;
            }
            ScriptPodTy::Mat(m) => {
                // what do we
                // check field counter
                if offset.field_index + 1 > m.dim() {
                    script_err_pod!(
                        trap,
                        "pod {} constructor: arg {} exceeds {} elements",
                        m.name(),
                        offset.field_index + 1,
                        m.dim()
                    );
                }
                offset.field_index += 1;
                return;
            }
            ScriptPodTy::Struct { fields, .. } => {
                if offset.field_index >= fields.len() {
                    script_err_pod!(
                        trap,
                        "pod struct constructor: arg {} exceeds {} fields",
                        offset.field_index,
                        fields.len()
                    );
                    return;
                }
                if !fields[offset.field_index].ty.data.ty.is_number() {
                    script_err_type_mismatch!(
                        trap,
                        "pod struct field {:?} at index {} is not a number type",
                        fields[offset.field_index].name,
                        offset.field_index
                    );
                    return;
                }
                offset.field_index += 1;
            }
            ScriptPodTy::FixedArray { ty, len, .. } => {
                if offset.field_index >= *len {
                    script_err_pod!(
                        trap,
                        "pod fixed array constructor: arg {} exceeds length {}",
                        offset.field_index,
                        len
                    );
                    return;
                }
                if ty.data.ty.is_number() {
                    script_err_type_mismatch!(
                        trap,
                        "pod fixed array element is number type, use scalar constructor"
                    );
                    return;
                }
                offset.field_index += 1;
            }
            ScriptPodTy::VariableArray { ty, .. } => {
                if ty.data.ty.is_number() {
                    script_err_type_mismatch!(
                        trap,
                        "pod variable array element is number type, use scalar constructor"
                    );
                    return;
                }
                offset.field_index += 1;
            }
            _ => {
                script_err_type_mismatch!(
                    trap,
                    "pod type {:?} does not support abstract constructor args",
                    pod_ty_data.ty
                );
            }
        }
    }

    pub fn pod_check_constructor_arg_count(
        &self,
        pod_ty: ScriptPodType,
        offset: &ScriptPodOffset,
        trap: ScriptTrap,
    ) {
        let pod_ty_data = &self.pod_types[pod_ty.index as usize];
        match &pod_ty_data.ty {
            ty if ty.is_number() || matches!(ty, ScriptPodTy::Bool) => {
                if offset.field_index != 1 {
                    script_err_pod!(
                        trap,
                        "scalar pod constructor requires exactly 1 arg, got {}",
                        offset.field_index
                    );
                }
            }
            ScriptPodTy::Vec(v1) => {
                if offset.field_index != 1 && offset.field_index < v1.dims() {
                    script_err_pod!(
                        trap,
                        "pod {} constructor requires 1 or {} args, got {}",
                        v1.name(),
                        v1.dims(),
                        offset.field_index
                    );
                }
            }
            ScriptPodTy::Struct { fields, .. } => {
                if offset.field_index < fields.len() {
                    script_err_pod!(
                        trap,
                        "pod struct constructor requires {} args, got {}",
                        fields.len(),
                        offset.field_index
                    );
                }
            }
            ScriptPodTy::FixedArray { len, .. } => {
                if offset.field_index < *len {
                    script_err_pod!(
                        trap,
                        "pod fixed array constructor requires {} args, got {}",
                        len,
                        offset.field_index
                    );
                }
            }
            ScriptPodTy::Mat(m) => {
                if offset.field_index != 1 && offset.field_index < m.dim() {
                    script_err_pod!(
                        trap,
                        "pod {} constructor requires 1 or {} args, got {}",
                        m.name(),
                        m.dim(),
                        offset.field_index
                    );
                }
            }
            _ => (),
        }
    }

    pub fn pod_check_constructor_arg(
        &self,
        pod_ty: ScriptPodType,
        pod_ty_arg: ScriptPodType,
        offset: &mut ScriptPodOffset,
        trap: ScriptTrap,
    ) {
        let pod_ty_data = &self.pod_types[pod_ty.index as usize];
        let pod_ty_arg_data = &self.pod_types[pod_ty_arg.index as usize];
        match &pod_ty_data.ty {
            // cross casting numbers
            ty if ty.is_number() => {
                // were casting to f32
                if offset.field_index > 0 {
                    script_err_pod!(
                        trap,
                        "scalar pod constructor takes exactly 1 arg, already have {}",
                        offset.field_index
                    );
                    return;
                }
                offset.field_index += 1;
                match &pod_ty_arg_data.ty {
                    ty if ty.is_number() => {
                        return;
                    }
                    _ => {
                        script_err_type_mismatch!(
                            trap,
                            "scalar pod constructor expects number type, got {:?}",
                            pod_ty_arg_data.ty
                        );
                    }
                }
            }
            ScriptPodTy::Bool => {
                // were casting to f32
                if offset.field_index > 0 {
                    script_err_pod!(
                        trap,
                        "bool pod constructor takes exactly 1 arg, already have {}",
                        offset.field_index
                    );
                    return;
                }
                offset.field_index += 1;
                match &pod_ty_arg_data.ty {
                    ScriptPodTy::Bool => {
                        return;
                    }
                    _ => {
                        script_err_type_mismatch!(
                            trap,
                            "bool pod constructor expects bool, got {:?}",
                            pod_ty_arg_data.ty
                        );
                    }
                }
            }
            ScriptPodTy::AtomicU32 => {
                script_err_type_mismatch!(trap, "AtomicU32 cannot be constructed directly");
            }
            ScriptPodTy::AtomicI32 => {
                script_err_type_mismatch!(trap, "AtomicI32 cannot be constructed directly");
            }
            ScriptPodTy::Vec(v1) => {
                // what do we
                match pod_ty_arg_data.ty {
                    // single component
                    ScriptPodTy::F32
                    | ScriptPodTy::F16
                    | ScriptPodTy::U32
                    | ScriptPodTy::I32
                    | ScriptPodTy::Bool => {
                        if v1.elem_ty() != pod_ty_arg_data.ty {
                            script_err_type_mismatch!(
                                trap,
                                "pod {} constructor expects {:?} component, got {:?}",
                                v1.name(),
                                v1.elem_ty(),
                                pod_ty_arg_data.ty
                            );
                        }
                        // check field counter
                        if offset.field_index + 1 > v1.dims() {
                            script_err_pod!(
                                trap,
                                "pod {} constructor: component {} exceeds {} dimensions",
                                v1.name(),
                                offset.field_index + 1,
                                v1.dims()
                            );
                        }
                        offset.field_index += 1;
                        return;
                    }
                    // multi component
                    ScriptPodTy::Vec(v2) => {
                        if v1.elem_ty() != v2.elem_ty() {
                            script_err_type_mismatch!(trap, "pod {} constructor element type {:?} doesn't match {} element type {:?}", v1.name(), v1.elem_ty(), v2.name(), v2.elem_ty());
                        }
                        // check field counter
                        if offset.field_index + v2.dims() > v1.dims() {
                            script_err_pod!(
                                trap,
                                "pod {} + {} would exceed {} components: {} + {} > {}",
                                v1.name(),
                                v2.name(),
                                v1.name(),
                                offset.field_index,
                                v2.dims(),
                                v1.dims()
                            );
                            return;
                        }
                        offset.field_index += v2.dims();
                    }
                    _ => {
                        script_err_type_mismatch!(
                            trap,
                            "pod {} constructor expects scalar or vector, got {:?}",
                            v1.name(),
                            pod_ty_arg_data.ty
                        );
                        offset.field_index += 1;
                        return;
                    }
                }
            }
            ScriptPodTy::Mat(m) => {
                match pod_ty_arg_data.ty {
                    ScriptPodTy::F32 => {
                        if offset.field_index >= m.dim() {
                            // check field counter
                            script_err_pod!(
                                trap,
                                "pod {} constructor: element {} exceeds {} elements",
                                m.name(),
                                offset.field_index,
                                m.dim()
                            );
                            return;
                        }
                        offset.field_index += 1;
                    }
                    _ => {
                        script_err_type_mismatch!(
                            trap,
                            "pod {} constructor expects f32 elements, got {:?}",
                            m.name(),
                            pod_ty_arg_data.ty
                        );
                        return;
                    }
                }
            }
            ScriptPodTy::Struct { fields, .. } => {
                if offset.field_index >= fields.len() {
                    script_err_pod!(
                        trap,
                        "pod struct constructor: arg {} exceeds {} fields",
                        offset.field_index,
                        fields.len()
                    );
                    return;
                }
                if fields[offset.field_index].ty.data.ty != pod_ty_arg_data.ty {
                    script_err_type_mismatch!(
                        trap,
                        "pod struct field {:?} expects {:?}, got {:?}",
                        fields[offset.field_index].name,
                        fields[offset.field_index].ty.data.ty,
                        pod_ty_arg_data.ty
                    );
                    return;
                }
                offset.field_index += 1;
            }
            ScriptPodTy::FixedArray { ty, len, .. } => {
                if offset.field_index >= *len {
                    script_err_pod!(
                        trap,
                        "pod fixed array constructor: arg {} exceeds length {}",
                        offset.field_index,
                        len
                    );
                    return;
                }
                if ty.data.ty != pod_ty_arg_data.ty {
                    script_err_type_mismatch!(
                        trap,
                        "pod fixed array expects element type {:?}, got {:?}",
                        ty.data.ty,
                        pod_ty_arg_data.ty
                    );
                    return;
                }
                offset.field_index += 1;
            }
            ScriptPodTy::VariableArray { ty, .. } => {
                if ty.data.ty != pod_ty_arg_data.ty {
                    script_err_type_mismatch!(
                        trap,
                        "pod variable array expects element type {:?}, got {:?}",
                        ty.data.ty,
                        pod_ty_arg_data.ty
                    );
                    return;
                }
                offset.field_index += 1;
            }
            ScriptPodTy::Enum { .. } => todo!(),
            _ => {
                script_err_type_mismatch!(
                    trap,
                    "pod type {:?} does not support typed constructor args",
                    pod_ty_data.ty
                );
            }
        }
    }

    // Debug printing

    pub fn pod_debug(
        &self,
        out: &mut String,
        pod_type: &ScriptPodTypeData,
        offset_of: usize,
        data: &[u32],
    ) {
        // alright we have a range of data, and a podtype we should be able to print it
        match &pod_type.ty {
            ScriptPodTy::Void => {
                write!(out, "ScriptPodTy::Void").ok();
            }
            ScriptPodTy::ArrayBuilder => {
                write!(out, "ScriptPodTy::ArrayBuilder").ok();
            }
            ScriptPodTy::UndefinedStruct => {
                write!(out, "ScriptPodTy::UndefinedStruct").ok();
            }
            ScriptPodTy::Bool => {
                write!(
                    out,
                    "bool:{}",
                    if data[offset_of >> 2] != 0 {
                        true
                    } else {
                        false
                    }
                )
                .ok();
            }
            ScriptPodTy::U32 | ScriptPodTy::AtomicU32 => {
                write!(out, "u32:{}", data[offset_of >> 2]).ok();
            }
            ScriptPodTy::I32 | ScriptPodTy::AtomicI32 => {
                write!(out, "i32:{}", data[offset_of >> 2] as i32).ok();
            }
            ScriptPodTy::BF16 => {
                let bits = read_scalar_bits(data, offset_of, 2) as u32;
                write!(out, "bf16:{}", f32::from_bits(bits << 16)).ok();
            }
            ScriptPodTy::I8 | ScriptPodTy::I16 | ScriptPodTy::I64 => {
                let size = pod_type.ty.size_of_impl();
                let shift = 64 - size * 8;
                let bits = read_scalar_bits(data, offset_of, size);
                write!(out, "i{}:{}", size * 8, ((bits << shift) as i64) >> shift).ok();
            }
            ScriptPodTy::U8 | ScriptPodTy::U16 | ScriptPodTy::U64 => {
                let size = pod_type.ty.size_of_impl();
                write!(out, "u{}:{}", size * 8, read_scalar_bits(data, offset_of, size)).ok();
            }
            ScriptPodTy::F32 => {
                write!(out, "f32:{}", f32::from_bits(data[offset_of >> 2])).ok();
            }
            ScriptPodTy::F16 => {
                if offset_of & 3 >= 2 {
                    write!(
                        out,
                        "f16:{}",
                        f16_to_f32((data[offset_of >> 2] >> 16) as u16)
                    )
                    .ok();
                } else {
                    write!(out, "f16:{}", f16_to_f32(data[offset_of >> 2] as u16)).ok();
                }
            }
            ScriptPodTy::Vec(vt) => {
                write!(out, "{}(", vt.name()).ok();
                let mut offset_of = offset_of;
                for i in 0..vt.dims() {
                    if i > 0 {
                        write!(out, ", ").ok();
                    }
                    if vt.elem_size() == 2 {
                        if offset_of & 3 >= 2 {
                            write!(out, "{}", f16_to_f32((data[offset_of >> 2] >> 16) as u16)).ok();
                        } else {
                            write!(out, "{}", f16_to_f32(data[offset_of >> 2] as u16)).ok();
                        }
                    } else {
                        write!(out, "{}", f32::from_bits(data[offset_of >> 2])).ok();
                    }
                    offset_of += vt.elem_size();
                }
                write!(out, ")").ok();
            }
            ScriptPodTy::Mat(mt) => {
                write!(out, "{}(", mt.name()).ok();
                let (dim_x, dim_y) = mt.dims();
                let mut offset_of = offset_of;
                for y in 0..dim_y {
                    if y > 0 {
                        write!(out, ", ").ok();
                    }
                    write!(out, "[").ok();
                    for x in 0..dim_x {
                        if x > 0 {
                            write!(out, ", ").ok();
                        }
                        write!(out, "{}", f32::from_bits(data[offset_of >> 2])).ok();
                        offset_of += mt.elem_size();
                    }
                    write!(out, "]").ok();
                }
                write!(out, ")").ok();
            }
            ScriptPodTy::Struct { fields, .. } => {
                write!(out, "struct{{").ok();
                // keep a counter
                let mut offset_of = offset_of;
                let mut first = true;
                for field in fields {
                    if !first {
                        write!(out, ", ").ok();
                    }
                    first = false;
                    // align the field offset
                    let align_of = field.ty.data.ty.align_of();
                    let size_of = field.ty.data.ty.size_of();
                    let rem = offset_of % align_of;
                    if rem != 0 {
                        // align offset
                        offset_of += align_of - rem
                    }
                    write!(out, "{}:", field.name).ok();
                    self.pod_debug(out, &field.ty.data, offset_of, data);
                    offset_of += size_of;
                }
                write!(out, "}}").ok();
            }
            ScriptPodTy::Enum { .. } => {}
            ScriptPodTy::FixedArray { len, ty, .. } => {
                write!(out, "array(").ok();

                let mut offset_of = offset_of;
                let mut first = true;
                for i in 0..*len {
                    if !first {
                        write!(out, ", ").ok();
                    }
                    first = false;
                    // align the field offset
                    let align_of = ty.data.ty.align_of();
                    let size_of = ty.data.ty.size_of();
                    let rem = offset_of % align_of;
                    if rem != 0 {
                        // align offset
                        offset_of += align_of - rem
                    }
                    write!(out, "{}:", i).ok();
                    self.pod_debug(out, &ty.data, offset_of, data);
                    offset_of += size_of;
                }
                write!(out, ")").ok();
            }
            ScriptPodTy::VariableArray { ty, .. } => {
                write!(out, "var_array(").ok();

                let mut offset_of = offset_of;
                let mut first = true;
                let start = offset_of;
                for i in start..data.len() << 2 {
                    if !first {
                        write!(out, ", ").ok();
                    }
                    first = false;
                    // align the field offset
                    let align_of = ty.data.ty.align_of();
                    let size_of = ty.data.ty.size_of();
                    let rem = offset_of % align_of;
                    if rem != 0 {
                        // align offset
                        offset_of += align_of - rem
                    }
                    write!(out, "{}:", (i - start) / ty.data.ty.align_of()).ok();
                    self.pod_debug(out, &ty.data, i, data);
                    offset_of += size_of;
                }
                write!(out, ")").ok();
            }
            ScriptPodTy::Packed(p) => {
                write!(out, "{:?}@{offset_of}", p).ok();
            }
        }
    }
}

// A pod stores little-endian lanes in words. Subword updates preserve
// neighboring fields, including other array elements sharing the same word.
fn read_scalar_bits(data: &[u32], offset: usize, size: usize) -> u64 {
    let mut bits = 0u64;
    for i in 0..size {
        let byte = offset + i;
        bits |= (((data[byte / 4] >> (8 * (byte % 4))) & 255) as u64) << (8 * i);
    }
    bits
}

fn write_scalar_bits(data: &mut [u32], offset: usize, size: usize, bits: u64) {
    for i in 0..size {
        let byte = offset + i;
        let shift = 8 * (byte % 4);
        let word = &mut data[byte / 4];
        *word = (*word & !(255 << shift)) | ((((bits >> (8 * i)) as u32) & 255) << shift);
    }
}

// AI generated f16/f32 conversions. They look correct at first glance/test

pub fn f16_to_f32(h: u16) -> f32 {
    // Extract sign, exponent, and mantissa
    let sign = (h as u32) >> 15;
    let exponent = (h >> 10) & 0x1F;
    let mantissa = (h & 0x03FF) as u32;

    let bits = if exponent == 0x1F {
        // Infinity or NaN
        let new_mantissa = if mantissa != 0 { 0x400000 } else { 0 }; // Preserve NaN
        (sign << 31) | 0x7F800000 | new_mantissa
    } else if exponent == 0 {
        // Zero or Subnormal
        if mantissa == 0 {
            // Zero
            sign << 31
        } else {
            // Subnormal number
            // Count leading zeros in the 10-bit mantissa
            // We use `(mantissa as u16).leading_zeros() - 6` because we're interested
            // in the position within the 10 bits, not the full 16 bits of the u16.
            let shift = (mantissa as u16).leading_zeros() as u32 - 6;

            // Re-bias exponent and shift mantissa; the mask drops the leading
            // (now implicit) bit, which would otherwise land in the exponent
            let new_exponent = 127 - 15 - shift;
            let new_mantissa = (mantissa << (shift + 1)) & 0x3FF;

            (sign << 31) | (new_exponent << 23) | (new_mantissa << 13)
        }
    } else {
        // Normal number
        // Re-bias exponent from 15 to 127 (added first: exponents below 15
        // must not underflow)
        let new_exponent = exponent as u32 + (127 - 15);
        // Scale the mantissa
        let new_mantissa = mantissa << 13;
        (sign << 31) | (new_exponent << 23) | new_mantissa
    };

    f32::from_bits(bits)
}

pub fn f32_to_f16(f: f32) -> u16 {
    let bits: u32 = f.to_bits();
    // Extract the sign, exponent, and mantissa from the f32
    let sign = (bits >> 31) & 0x1;
    let exponent = (bits >> 23) & 0xff;
    let mantissa = bits & 0x7fffff;

    // Handle special cases: NaN and Infinity
    if exponent == 0xff {
        // NaN or Infinity
        let new_mantissa = if mantissa != 0 { 0x200 } else { 0 }; // Preserve NaN-ness
        return ((sign as u16) << 15) | 0x7c00 | new_mantissa;
    }

    // Re-bias the exponent from f32's bias (127) to f16's bias (15)
    let new_exponent = exponent as i32 - 127 + 15;

    if new_exponent >= 31 {
        // Overflow to infinity
        return ((sign as u16) << 15) | 0x7c00;
    }

    if new_exponent <= 0 {
        if new_exponent < -10 {
            // Underflow to zero
            return (sign as u16) << 15;
        }
        // Handle subnormal numbers
        let new_mantissa = (mantissa | 0x800000) >> (1 - new_exponent);
        return ((sign as u16) << 15) | (new_mantissa >> 13) as u16;
    }

    // Normal number
    let new_mantissa = mantissa >> 13;
    ((sign as u16) << 15) | ((new_exponent as u16) << 10) | (new_mantissa as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The half's value worked out in f64 straight from its fields.
    fn half_value(h: u16) -> f64 {
        let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
        let (e, m) = (((h >> 10) & 0x1F) as i32, (h & 0x3FF) as f64);
        match e {
            0 => sign * m * 2f64.powi(-24),
            0x1F if m == 0.0 => sign * f64::INFINITY,
            0x1F => f64::NAN,
            _ => sign * (1.0 + m / 1024.0) * 2f64.powi(e - 15),
        }
    }

    #[test]
    fn every_half_decodes_to_its_exact_value() {
        for h in 0..=u16::MAX {
            let (got, want) = (f16_to_f32(h), half_value(h));
            if want.is_nan() {
                assert!(got.is_nan(), "{h:#06x}: {got} is not NaN");
            } else {
                assert_eq!(got as f64, want, "{h:#06x}");
                assert_eq!(got.is_sign_negative(), h & 0x8000 != 0, "{h:#06x}: sign");
            }
        }
    }

    #[test]
    fn every_finite_half_survives_a_round_trip() {
        for h in 0..=u16::MAX {
            if (h >> 10) & 0x1F != 0x1F {
                assert_eq!(f32_to_f16(f16_to_f32(h)), h, "{h:#06x}");
            }
        }
    }
}
