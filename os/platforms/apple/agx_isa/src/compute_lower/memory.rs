// SPDX-License-Identifier: MIT OR Apache-2.0
use super::*;

pub(super) struct Address {
    binding: u8,
    index: Reg,
    shift: u8,
    offset: u32,
}

impl Address {
    fn device(&self) -> Result<DeviceAddress> {
        Ok(DeviceAddress {
            base: DeviceBase::Uniform(self.binding), index: self.index.id(), index_shift: self.shift,
            byte_offset: self.offset.try_into().map_err(|_| "Apple9 device offset exceeds 16 bits")?,
        })
    }
}

fn format(s: IrScalar, n: u32) -> Result<DeviceFormat> {
    DeviceFormat::new((8 * s.width()) as u8, n as u8)
        .map_err(|_| format!("unsupported Apple9 device transfer {s:?} x {n}").into())
}

impl Lower<'_> {
    pub(super) fn address(&mut self, e: ExprId, access: Access) -> Result<Address> {
        let g = capabilities::root(self.f, e).ok_or("expected Apple9 buffer address")?;
        let global = &self.m.globals[g as usize];
        if global.kind == IrGlobalKind::Io(IrIo::Workgroup) {
            let ty = self.f.ty_of(e);
            let fmt = format(self.scalar(ty)?, self.m.lanes(ty))?;
            Cap::Local(access, fmt).require()?;
            return Err("Apple9 threadgroup addressing unavailable".into())
        }
        let slot = self.layout.slots.iter().find(|s| s.global == g).ok_or("missing Apple9 binding")?;
        let (binding, offset) = match slot.kind {
            ComputeSlotKind::Buffer { writable } => {
                if access == Access::Store && !writable { return Err("store to read-only buffer".into()) }
                let b = self.layout.buffers.iter().find(|b| b.global == g).ok_or("missing buffer root")?;
                (b.index as u8 + APPLE9_COMPUTE_VISIBLE_ARGUMENT_BASE as u8, 0)
            }
            ComputeSlotKind::Param { .. } => {
                if access == Access::Store { return Err("store to uniform parameter".into()) }
                (self.layout.param_binding.ok_or("missing parameter root")? as u8, slot.offset)
            }
        };
        let mut addr = Address { binding, index: self.out.zero.clone(), shift: 0, offset };
        self.offset(e, &mut addr)?;
        Ok(addr)
    }

    fn offset(&mut self, e: ExprId, addr: &mut Address) -> Result<()> {
        match self.f.exprs[e as usize].kind {
            ExprKind::Global(_) => {}
            ExprKind::Field(base, k) => {
                self.offset(base, addr)?;
                let IrTy::Struct(s) = self.m.get(self.f.ty_of(base)) else { return Err("expected struct".into()) };
                let field = ir_struct_offsets(self.m, *s)[k as usize];
                addr.offset = addr.offset.checked_add(field).ok_or("Apple9 field offset overflow")?;
            }
            ExprKind::Swizzle(base, lanes, 1) => {
                self.offset(base, addr)?;
                let width = self.scalar(self.f.ty_of(e))?.width();
                addr.offset = addr.offset.checked_add(u32::from(lanes[0]) * width)
                    .ok_or("Apple9 component offset overflow")?;
            }
            ExprKind::Index(base, i) => {
                self.offset(base, addr)?;
                let stride = ir_array_stride(self.m, self.f.ty_of(e));
                let idx = self.one(i)?;
                if addr.index.id() == self.out.zero.id() && stride.is_power_of_two() && stride <= 16 {
                    addr.index = idx;
                    addr.shift = stride.trailing_zeros() as u8;
                } else {
                    // Non-power-of-two structs and multidimensional arrays
                    // use the caller's 32-bit byte index range.
                    if addr.shift != 0 { addr.index = self.out.shift(&addr.index, false, addr.shift)?; }
                    let scale = self.out.literal(stride)?;
                    addr.index = self.out.imad(&idx, &scale, &addr.index)?;
                    addr.shift = 0;
                }
            }
            _ => return Err("unsupported Apple9 address expression".into()),
        }
        Ok(())
    }

    pub(super) fn counts(&mut self, binding: u8, offset: u32, n: u8) -> Result<Value> {
        let addr = Address { binding, index: self.out.zero.clone(), shift: 0, offset };
        Ok(words(self.out.load(addr.device()?, format(IrScalar::U32, n.into())?)?))
    }

    pub(super) fn load(&mut self, addr: &Address, ty: TyId) -> Result<Vec<Reg>> {
        let s = self.scalar(ty)?;
        let fmt = format(s, self.m.lanes(ty))?;
        let data = self.out.load(addr.device()?, fmt)?;
        if fmt.bits() == 32 { return Ok(data) }
        let mut result = Vec::new();
        for i in 0..fmt.components() {
            let r = &data[usize::from(i / 2)];
            let value = if i % 2 == 0 { r.clone() } else { self.out.shift(r, true, 16)? };
            result.push(self.narrow(&value, s)?);
        }
        Ok(result)
    }

    pub(super) fn store(&mut self, addr: &Address, ty: TyId, lanes: &[Reg]) -> Result<()> {
        let s = self.scalar(ty)?;
        let fmt = format(s, self.m.lanes(ty))?;
        if usize::from(fmt.components()) != lanes.len() { return Err("Apple9 device store shape mismatch".into()) }
        if fmt.bits() == 16 && lanes.len() > 1 {
            let packed = lanes.chunks_exact(2).map(|p| self.pack(&p[0], &p[1])).collect::<Result<Vec<_>>>()?;
            self.out.store(addr.device()?, fmt, &packed)
        } else {
            self.out.store(addr.device()?, fmt, lanes)
        }
    }
}
