use super::*;
use container::Parameter;

pub(super) struct Interface {
    pub params: Vec<Parameter>,
    pub regs: Vec<Operand>,
}

impl Interface {
    pub fn new(m: &IrModule, entry: &IrEntry, output: bool, names: &[String], decl: &mut Vec<u32>) -> Result<Self> {
        let ios = if output { &entry.outputs } else { &entry.inputs };
        let mut params = Vec::new();
        let mut regs = Vec::new();
        let fragment = entry.stage == IrStage::Fragment;
        if entry.stage == IrStage::Compute && !ios.is_empty() { return Err(DxbcError::Unsupported("compute interface")); }
        let interstage = fragment != output;
        let last_varying = ios.iter().filter_map(|io| match io.binding {
            IrIoBinding::Location(l) => Some(l), _ => None,
        }).max().unwrap_or(0);
        for (i, io) in ios.iter().enumerate() {
            let (n, scalar) = shape(m, io.ty)?;
            let mask = (1 << n) - 1;
            let mut component = match scalar { IrScalar::U32 | IrScalar::Bool => 1, IrScalar::I32 => 2, _ => 3 };
            let semantic = crate::shader_ir_hlsl::semantic(io.binding, fragment && output);
            let semantic = if !fragment && !output && matches!(io.binding, IrIoBinding::Location(_)) {
                names.get(i).unwrap_or(&semantic)
            } else { &semantic };
            let name = semantic.trim_end_matches(|c: char| c.is_ascii_digit());
            let suffix = &semantic[name.len()..];
            let index = if suffix.is_empty() { 0 } else { suffix.parse().map_err(|_| DxbcError::Unsupported("semantic index"))? };
            let mut reg = i as u32;
            let mut kind = if output { 2 } else { 1 };
            use IrBuiltinIo::*;
            let system = match io.binding {
                IrIoBinding::Location(l) if output && fragment => {
                    if l >= 8 { return Err(DxbcError::Unsupported("MRT index")); }
                    reg = l;
                    0
                }
                IrIoBinding::Location(l) => {
                    if interstage { reg = l.checked_add(1).ok_or(DxbcError::Unsupported("varying index"))?; }
                    0
                }
                IrIoBinding::Builtin(Position) if interstage && n == 4 && component == 3 => { reg = 0; 1 }
                IrIoBinding::Builtin(VertexIndex | InstanceIndex) if !fragment && !output && n == 1 && scalar.is_int() => {
                    component = 1;
                    if io.binding == IrIoBinding::Builtin(VertexIndex) { 6 } else { 8 }
                }
                IrIoBinding::Builtin(FrontFacing) if fragment && !output && n == 1 && scalar == IrScalar::Bool => {
                    reg = last_varying.checked_add(2).ok_or(DxbcError::Unsupported("front face register"))?;
                    9
                }
                IrIoBinding::Builtin(b @ (FragDepth | FragDepthGreater | FragDepthLess)) if fragment && output && n == 1 && scalar == IrScalar::F32 => {
                    kind = match b { FragDepth => 12, FragDepthGreater => 38, _ => 39 };
                    reg = u32::MAX;
                    0
                }
                _ => return Err(DxbcError::Unsupported("system-value interface")),
            };
            if reg != u32::MAX && reg >= 32 { return Err(DxbcError::Unsupported("SM5 interface register limit")); }
            if params.iter().any(|p: &Parameter| p.reg == reg || p.name.eq_ignore_ascii_case(name) && p.index == index) {
                return Err(DxbcError::Unsupported("duplicate signature parameter"));
            }
            let operand = if reg == u32::MAX { Operand::special(kind, 1) } else { Operand::reg(kind, reg).mask(mask) };
            let op = if output {
                if system == 1 { op::DCL_OUTPUT_SIV } else { op::DCL_OUTPUT }
            } else if fragment {
                let mode = if system == 1 { 4 } else if component != 3 || m.io_interp(io) == IrInterp::Flat { 1 }
                    else if m.io_interp(io) == IrInterp::Linear { 4 } else { 2 };
                if system == 9 { op::DCL_INPUT_PS_SGV } else { (if system == 0 { op::DCL_INPUT_PS } else { op::DCL_INPUT_PS_SIV }) | mode << 11 }
            } else if system != 0 { op::DCL_INPUT_SGV } else { op::DCL_INPUT };
            let sys = [system];
            instruction(decl, op, &[operand], if system == 0 { &[] } else { &sys });
            regs.push(operand);
            params.push(Parameter { name: name.into(), index, system, component, reg, mask });
        }
        params.sort_by_key(|p| p.reg);
        Ok(Self { params, regs })
    }
}
