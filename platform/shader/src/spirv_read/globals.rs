#![forbid(unsafe_code)]
use super::*;
use crate::shader_ir_compute::{kernel_spirv_binding, StorageTextureFormat, MAX_PUSH_PARAMS};

impl<'a> Reader<'a> {
    fn global(&mut self, kind: IrGlobalKind, ty: TyId, binding: Option<u32>) -> GlobalId {
        let g = self.m.globals.len() as GlobalId;
        self.m.globals.push(IrGlobal { kind, name: name(&format!("g{g}")), ty, binding });
        g
    }

    fn descriptor(&mut self, id: u32, sc: u32, kind: IrGlobalKind, ty: TyId, combined: bool, integer_texels: bool) -> GlobalId {
        let place = [DECO_DESCRIPTOR_SET, DECO_BINDING].map(|kind| self.decoration(id, None, kind));
        if place.contains(&None) { self.reflection.unbound.push(id); }
        let [set, binding] = place.map(|v| v.unwrap_or(0));
        let global = self.global(kind, ty, Some(binding));
        let writable = matches!(kind, IrGlobalKind::Io(IrIo::Storage(true)) | IrGlobalKind::StorageTexture(_))
            && self.decoration(id, None, DECO_NON_WRITABLE).is_none();
        self.reflection.resources.push(SpirvResource {
            global, set, binding, storage_class: sc, combined, writable, integer_texels,
        });
        global
    }

    fn image_resource(&mut self, i: Inst<'a>, base: u32, sampler: &mut u32) -> Read<()> {
        use StorageTextureFormat::*;
        let id = i.at(1)?;
        let ty = self.ty(i, base)?;
        let d = self.def(i, base)?;
        let combined = d.op == OP_TYPE_SAMPLED_IMAGE;
        let mut texture = None;
        if let IrTy::Texture(tt) = *self.m.get(ty) {
            let image = if combined { self.def(i, d.at(1)?)? } else { d };
            let kind = if image.at(6)? == 2 {
                let format = image.at(7)?;
                let fmt = [Rgba32f, Rgba16f, R32f, Rgba8unorm, R16f, Rg32f, R8unorm,
                    Rgba32sint, R32sint, Rgba32uint, R32uint].into_iter()
                    .find(|f| f.spirv_format() == format).ok_or(i.unsupported("storage image format"))?;
                if !matches!(tt, TextureType::Texture2d | TextureType::Texture2dArray | TextureType::Texture3d)
                    || fmt.scalar().ty_id() != self.ty(i, image.at(1)?)? {
                    return Err(i.unsupported("storage image type"))
                }
                IrGlobalKind::StorageTexture(fmt)
            } else { IrGlobalKind::Io(IrIo::Texture(tt)) };
            let scalar = self.ty(i, image.at(1)?)?;
            let integer = scalar != TY_F32;
            let g = self.descriptor(id, SC_UNIFORM_CONSTANT, kind, ty, combined, integer);
            if integer && matches!(kind, IrGlobalKind::Io(IrIo::Texture(_))) {
                self.m.integer_textures.insert(g, if scalar == TY_I32 { IrScalar::I32 } else { IrScalar::U32 });
            }
            texture = Some(g);
            self.roots.insert((id, None), Root::Global(g));
        } else if d.op != OP_TYPE_SAMPLER { return Err(i.unsupported("descriptor type or array")) }
        if combined || d.op == OP_TYPE_SAMPLER {
            let ty = self.m.ty(IrTy::Sampler(false));
            let g = self.descriptor(id, SC_UNIFORM_CONSTANT, IrGlobalKind::Sampler(*sampler), ty, combined, false);
            self.samplers.insert(g, (*sampler, g));
            if let Some(t) = texture { self.samplers.insert(t, (*sampler, g)); }
            else { self.roots.insert((id, None), Root::Global(g)); }
            self.m.dynamic_samplers = true;
            *sampler += 1;
        }
        Ok(())
    }

    // Check the source types before a physical pointer field can be mistaken
    // for the u64 used to lay it out. Never expand arrays by element count.
    fn push_value(&self, i: Inst<'a>, t: u32) -> Read<()> {
        let mut pending = vec![t];
        let mut seen = HashSet::new();
        while let Some(t) = pending.pop() {
            if !seen.insert(t) { continue }
            let d = self.def(i, t)?;
            match d.op {
                OP_TYPE_STRUCT if d.args.len() > 1 => pending.extend_from_slice(d.rest(1)?),
                OP_TYPE_ARRAY => pending.push(d.at(1)?),
                OP_TYPE_MATRIX => {}
                OP_TYPE_RUNTIME_ARRAY => return Err(i.unsupported("runtime array in push constants")),
                OP_TYPE_POINTER => return Err(i.unsupported("pointer in aggregate push constants")),
                _ if matches!(self.m.get(self.ty(i, t)?), IrTy::Scalar(s) | IrTy::Vec(_, s)
                    if s.width() >= 4 && *s != IrScalar::Bool) => {}
                _ => return Err(i.unsupported("compute push constant type")),
            }
        }
        Ok(())
    }

    // Push members retain their original byte ranges, including gaps. Only
    // recognize a storage buffer as a parameter block at the writer's offsets.
    fn parameters(&mut self, i: Inst<'a>, st: Inst<'a>, compute: bool) -> Read<bool> {
        let mut slots = Vec::new();
        let mut params = false;
        let id = i.at(1)?;
        let push = i.at(2)? == SC_PUSH_CONSTANT;
        let base = st.at(0)?;
        let mut offset = 0u32;
        for (k, &t) in st.rest(1)?.iter().enumerate() {
            let d = self.def(i, t)?;
            let (kind, ty, size, a) = if d.op == OP_TYPE_POINTER && !params && d.at(1)? == SC_PHYSICAL_STORAGE_BUFFER {
                let wrapper = d.at(2)?;
                let w = self.def(i, wrapper)?;
                if w.op != OP_TYPE_STRUCT || w.args.len() != 2 || self.decoration(wrapper, None, DECO_BLOCK).is_none()
                    || self.decoration(wrapper, Some(0), DECO_OFFSET) != Some(0) {
                    return Err(i.unsupported("device buffer pointer"))
                }
                let writable = self.decoration(wrapper, Some(0), DECO_NON_WRITABLE).is_none();
                (IrIo::Storage(writable), self.ty(i, w.at(1)?)?, 8, 8)
            } else {
                if !compute || d.op == OP_TYPE_POINTER { return Ok(false) }
                let ty = self.ty(i, t)?;
                if !matches!(self.m.get(ty), IrTy::Scalar(s) | IrTy::Vec(_, s) if s.width() >= 4 && *s != IrScalar::Bool) {
                    if !push { return Ok(false) }
                    self.push_value(i, t)?;
                }
                params = true;
                let (size, a) = self.layout(i, ty)?;
                (IrIo::Uniform, ty, size, a)
            };
            let Some(vk_offset) = self.decoration(base, Some(k as u32), DECO_OFFSET) else { return Ok(false) };
            if !push && offset.checked_next_multiple_of(a) != Some(vk_offset) { return Ok(false) }
            offset = vk_offset.checked_add(size).ok_or(i.malformed("slot size"))?;
            slots.push((kind, ty, vk_offset, size));
        }
        if !push && offset <= MAX_PUSH_PARAMS { return Ok(false) }
        self.roots.insert((id, None), Root::Members);
        for (k, (kind, ty, vk_offset, size)) in slots.into_iter().enumerate() {
            let g = self.global(IrGlobalKind::Io(kind), ty, None);
            if push { self.reflection.push_members.push(PushMember { global: g, vk_offset, size }); }
            let root = if matches!(kind, IrIo::Storage(_)) { Root::Wrapper(g) } else { Root::Global(g) };
            self.roots.insert((id, Some(k as u32)), root);
        }
        Ok(true)
    }

    fn buffer(&mut self, i: Inst<'a>, base: u32, compute: bool) -> Read<()> {
        let (id, sc) = (i.at(1)?, i.at(2)?);
        let st = self.def(i, base)?;
        if st.op != OP_TYPE_STRUCT { return Err(i.bad(base, "expected block struct")) }
        let block = self.ty(i, base)?;
        if sc == SC_PUSH_CONSTANT && (self.reflection.push_constant.is_some() || !self.reflection.push_members.is_empty()) {
            return Err(i.unsupported("multiple push blocks"))
        }
        let readonly = self.decoration(id, None, DECO_NON_WRITABLE).is_some();
        let has_pointer = st.rest(1)?.iter().any(|t| self.defs.get(t).is_some_and(|d| d.op == OP_TYPE_POINTER));
        // The writer spills large parameter blocks after its image bindings
        // in set zero. A large read-only descriptor elsewhere is still storage.
        let spill = sc == SC_STORAGE_BUFFER && readonly && compute && self.layout(i, block)?.0 > MAX_PUSH_PARAMS
            && self.decoration(id, None, DECO_DESCRIPTOR_SET) == Some(0)
            && self.decoration(id, None, DECO_BINDING) == Some(kernel_spirv_binding(&self.m, None));
        if sc == SC_PUSH_CONSTANT || spill || (sc == SC_STORAGE_BUFFER && readonly && compute && has_pointer) {
            if self.parameters(i, st, compute)? { return Ok(()) }
            if has_pointer { return Err(i.unsupported("noncanonical physical pointer block")) }
        }
        if sc == SC_PUSH_CONSTANT {
            if compute { return Err(i.unsupported("compute push constants require explicit member offsets")) }
            let g = self.global(IrGlobalKind::Io(IrIo::UniformBuffer), block, None);
            let bytes = self.layout(i, block)?.0;
            self.reflection.push_constant = Some((g, bytes));
            self.roots.insert((id, None), Root::Global(g));
            return Ok(())
        }
        let uniform = sc == SC_UNIFORM && self.decoration(base, None, DECO_BUFFER_BLOCK).is_none();
        // Keep a compute block's type even when it contains a single scalar.
        // Storage arrays have a direct array ABI with no field projection.
        let wrapped = st.args.len() == 2 && self.decoration(base, Some(0), DECO_OFFSET) == Some(0)
            && (!compute || (!uniform && matches!(self.m.get(self.ty(i, st.at(1)?)?), IrTy::Array(..))));
        let ty = if wrapped { self.ty(i, st.at(1)?)? } else { block };
        let kind = if uniform {
            IrGlobalKind::Io(IrIo::UniformBuffer)
        } else if readonly && !compute && wrapped && *self.m.get(ty) == IrTy::Array(TY_U32, 0) {
            IrGlobalKind::InstanceBuffer
        } else {
            let ro = readonly || st.rest(1)?.iter().enumerate().all(|(k, _)|
                self.decoration(base, Some(k as u32), DECO_NON_WRITABLE).is_some());
            IrGlobalKind::Io(IrIo::Storage(!ro))
        };
        let g = self.descriptor(id, sc, kind, ty, false, false);
        self.roots.insert((id, None), if wrapped { Root::Wrapper(g) } else { Root::Global(g) });
        Ok(())
    }

    pub(super) fn globals(&mut self, vars: &[Inst<'a>], entries: &[Inst<'a>], modes: &[Inst<'a>], stream: &[Inst<'a>]) -> Read<()> {
        let compute = entries.iter().all(|i| i.args.first() == Some(&EXEC_MODEL_GL_COMPUTE));
        let mut used = HashSet::new();
        for &i in stream {
            if matches!(i.op, OP_ACCESS_CHAIN | OP_IN_BOUNDS_ACCESS_CHAIN) {
                let var = i.at(2)?;
                if let Ok(k) = self.constant(i, i.at(3)?) { used.insert((var, k)); }
            }
        }
        let mut depth = HashMap::new();
        for &i in modes {
            let id = i.at(0)?;
            if !self.functions.contains_key(&id) { return Err(i.bad(id, "execution mode target")) }
            match i.at(1)? {
                EXEC_MODE_DEPTH_GREATER => { depth.insert(id, IrBuiltinIo::FragDepthGreater); }
                EXEC_MODE_DEPTH_LESS => { depth.insert(id, IrBuiltinIo::FragDepthLess); }
                EXEC_MODE_ORIGIN_UPPER_LEFT | EXEC_MODE_DEPTH_REPLACING => {}
                EXEC_MODE_LOCAL_SIZE | EXEC_MODE_LOCAL_SIZE_ID => {
                    i.exact(5)?;
                    for k in 0..3 {
                        let n = i.at(2+k)?;
                        self.m.workgroup[k] = if i.op == OP_EXECUTION_MODE_ID { self.constant(i, n)? } else { n };
                    }
                }
                mode => return Err(i.unsupported(format!("execution mode {mode}"))),
            }
        }
        for (&(id, member, kind), &v) in &self.deco {
            if member.is_none() && kind == DECO_BUILT_IN && v == BUILTIN_WORKGROUP_SIZE {
                let d = self.defs.get(&id).copied().ok_or(SpirvReadError::Header("workgroup constant"))?;
                d.exact(5)?;
                for k in 0..3 { self.m.workgroup[k] = self.constant(d, d.at(k+2)?)?; }
            }
        }
        if self.m.workgroup.contains(&0) || self.m.workgroup.into_iter().try_fold(1u32, u32::checked_mul).is_none() {
            return Err(SpirvReadError::Header("invalid workgroup size"))
        }
        let mut sampler = 0;
        let mut sorted = vars.to_vec();
        sorted.sort_by_key(|i| {
            let id = i.args.get(1).copied().unwrap_or(0);
            (i.args.get(2).copied(), self.decoration(id, None, DECO_DESCRIPTOR_SET), self.decoration(id, None, DECO_BINDING))
        });
        for i in sorted {
            let pointer = i.at(0)?;
            if self.def(i, pointer)?.word >= i.word { return Err(i.bad(pointer, "forward pointer type")) }
            let (sc, base) = self.pointer(i, pointer)?;
            let id = i.at(1)?;
            if i.at(2)? != sc { return Err(i.bad(id, "variable storage class")) }
            let ty = self.ty(i, base)?;
            let mut initial = None;
            if let Some(&init) = i.args.get(3) {
                i.exact(4)?;
                let d = self.def(i, init)?;
                if d.word >= i.word { return Err(i.bad(init, "forward initializer")) }
                if d.at(0)? != base { return Err(i.bad(init, "global initializer type")) }
                if d.op != OP_CONSTANT_NULL {
                    if !compute || sc != SC_PRIVATE || ty != TY_U32 { return Err(i.unsupported("global initializer")) }
                    initial = Some(self.constant(i, init)?);
                }
            }
            match sc {
                SC_INPUT | SC_OUTPUT => {}
                SC_UNIFORM_CONSTANT => self.image_resource(i, base, &mut sampler)?,
                SC_PUSH_CONSTANT | SC_UNIFORM | SC_STORAGE_BUFFER => self.buffer(i, base, compute)?,
                SC_WORKGROUP | SC_PRIVATE => {
                    let kind = if sc == SC_WORKGROUP { IrGlobalKind::Io(IrIo::Workgroup) }
                    else if compute && ty == TY_U32 && self.iter_counter == Some(id) { IrGlobalKind::IterCounter }
                    else { IrGlobalKind::Io(IrIo::Varying) };
                    let g = self.global(kind, ty, None);
                    if let Some(value) = initial { self.private_initializers.push((g, value)); }
                    self.roots.insert((id, None), Root::Global(g));
                }
                _ => return Err(i.unsupported(format!("storage class {sc}"))),
            }
        }
        // The text backends have one binding space. A split sampler and
        // resources in different Vulkan sets can share a binding number.
        // Leave the first user in place and use free slots for the rest.
        let mut reserved: HashSet<_> = self.reflection.resources.iter().map(|r| r.binding).collect();
        let mut assigned = HashSet::new();
        let mut free = 0u32;
        for r in &self.reflection.resources {
            if assigned.insert(r.binding) { continue }
            while reserved.contains(&free) {
                free = free.checked_add(1).ok_or(SpirvReadError::Header("descriptor slots"))?;
            }
            reserved.insert(free);
            self.m.globals.get_mut(r.global as usize).ok_or(SpirvReadError::Header("descriptor global"))?
                .binding = Some(free);
        }
        for &i in entries {
            let stage = match i.at(0)? {
                EXEC_MODEL_VERTEX => IrStage::Vertex,
                EXEC_MODEL_FRAGMENT => IrStage::Fragment,
                EXEC_MODEL_GL_COMPUTE => IrStage::Compute,
                model => return Err(i.unsupported(format!("execution model {model}"))),
            };
            let id = i.at(1)?;
            let func = *self.functions.get(&id).ok_or(i.bad(id, "entry function"))?;
            let (name, interface) = i.string(2)?;
            let mut entry = IrEntry { stage, inputs: Vec::new(), outputs: Vec::new() };
            let mut listed = HashSet::new();
            for &var in interface {
                if !listed.insert(var) { return Err(i.bad(var, "duplicate interface variable")) }
                let d = self.def(i, var)?;
                if d.op != OP_VARIABLE || d.at(2)? == SC_FUNCTION { return Err(i.bad(var, "interface variable")) }
                let sc = d.at(2)?;
                if !matches!(sc, SC_INPUT | SC_OUTPUT) { continue }
                let base = self.pointer(i, d.at(0)?)?.1;
                let st = self.def(i, base)?;
                let depth = depth.get(&id).copied().unwrap_or(IrBuiltinIo::FragDepth);
                if st.op == OP_TYPE_STRUCT {
                    self.entry_io.insert((func, var, None), Root::Members);
                    for (k, &member_ty) in st.rest(1)?.iter().enumerate() {
                        let k = k as u32;
                        if !used.contains(&(var, k)) { continue }
                        let ty = self.ty(i, member_ty)?;
                        let root = self.io(d, &mut entry, base, Some(k), ty, depth)?;
                        self.entry_io.insert((func, var, Some(k)), root);
                    }
                } else {
                    let root = self.io(d, &mut entry, var, None, self.ty(i, base)?, depth)?;
                    if matches!(root, Root::Compute(..)) { self.roots.insert((var, None), root); }
                    else { self.entry_io.insert((func, var, None), root); }
                }
            }
            let f = self.m.functions.get_mut(func as usize).ok_or(i.bad(id, "function"))?;
            if f.entry.replace(entry).is_some() { return Err(i.unsupported("multiple entries for one function")) }
            self.entries.push(SpirvEntry { stage, func, name });
        }
        Ok(())
    }

    fn io(&mut self, i: Inst<'a>, e: &mut IrEntry, id: u32, member: Option<u32>, ty: TyId, depth: IrBuiltinIo) -> Read<Root> {
        use IrBuiltinIo::*;
        let input = i.at(2)? == SC_INPUT;
        let (binding, name) = if let Some(b) = self.decoration(id, member, DECO_BUILT_IN) {
            let bi = match b {
                BUILTIN_POSITION => (Position, "position"),
                BUILTIN_FRAG_COORD => (Position, "position"),
                BUILTIN_VERTEX_INDEX => (VertexIndex, "vertex_index"),
                BUILTIN_INSTANCE_INDEX => (InstanceIndex, "instance_index"),
                BUILTIN_VIEW_INDEX => (ViewIndex, "view_index"),
                BUILTIN_POINT_SIZE => (PointSize, "point_size"),
                BUILTIN_POINT_COORD => (PointCoord, "point_coord"),
                BUILTIN_FRONT_FACING => (FrontFacing, "front_facing"),
                BUILTIN_FRAG_DEPTH => (depth, "frag_depth"),
                _ => {
                    let op = match b {
                        BUILTIN_GLOBAL_INVOCATION_ID => Builtin::GlobalId,
                        BUILTIN_LOCAL_INVOCATION_ID => Builtin::LocalId,
                        BUILTIN_WORKGROUP_ID => Builtin::GroupId,
                        BUILTIN_NUM_WORKGROUPS => Builtin::GroupCount,
                        BUILTIN_LOCAL_INVOCATION_INDEX => Builtin::LocalIndex,
                        BUILTIN_SUBGROUP_SIZE => Builtin::SubgroupSize,
                        BUILTIN_SUBGROUP_LOCAL_INVOCATION_ID => Builtin::SubgroupLane,
                        BUILTIN_SUBGROUP_ID => Builtin::SubgroupId,
                        _ => return Err(i.unsupported(format!("BuiltIn {b}"))),
                    };
                    return Ok(Root::Compute(op, ty))
                }
            };
            (IrIoBinding::Builtin(bi.0), bi.1.to_string())
        } else {
            let loc = self.decoration(id, member, DECO_LOCATION).ok_or(i.unsupported("IO without location"))?;
            if !matches!(self.m.get(ty), IrTy::Vec(..) | IrTy::Scalar(_)) { return Err(i.unsupported("composite varying")) }
            if self.decoration(id, member, DECO_FLAT).is_some() { self.m.set_location_interp(loc, IrInterp::Flat); }
            if self.decoration(id, member, DECO_NOPERSPECTIVE).is_some() { self.m.set_location_interp(loc, IrInterp::Linear); }
            (IrIoBinding::Location(loc), format!("{}{loc}", if input { "in" } else { "out" }))
        };
        let io = IrEntryIo { name, binding, ty };
        let list = if input { &mut e.inputs } else { &mut e.outputs };
        let index = list.len() as u32;
        list.push(io);
        Ok(if input { Root::Input(index, ty) } else { Root::Output(index, ty) })
    }
}
