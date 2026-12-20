use super::*;

fn entry(stage: IrStage) -> (IrModule, FuncId) {
    let mut m = IrModule::new();
    m.workgroup = [8,4,1];
    let mut f = IrFunction::new("main".into(), TY_VOID);
    let mut outputs = Vec::new();
    if stage != IrStage::Compute {
        let ty = m.vec_ty(4,IrScalar::F32);
        outputs.push(IrEntryIo { name: "color".into(), ty, binding: if stage == IrStage::Vertex {
            IrIoBinding::Builtin(IrBuiltinIo::Position)
        } else { IrIoBinding::Location(0) } });
        let lit = f.expr(ExprKind::Lit(IrLit::F32(1.0)), TY_F32);
        let v = f.expr(ExprKind::Construct(vec![lit]), ty);
        let dst = f.expr(ExprKind::EntryOut(0), ty);
        f.body.push(Stmt::Assign(dst,v));
    }
    f.entry = Some(IrEntry {stage, inputs: vec![], outputs});
    f.body.push(Stmt::Return(NO_EXPR));
    m.functions.push(f);
    (m,0)
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at+4].try_into().unwrap())
}

#[test]
fn sm5_container_directory_and_instruction_lengths() {
    for (stage, model) in [(IrStage::Compute, 0x50050), (IrStage::Vertex, 0x10050), (IrStage::Fragment,0x50)] {
        let (m,id) = entry(stage);
        let bytes = ir_to_dxbc(&m,id,&DxbcLayout::default()).unwrap();
        assert_eq!(&bytes[..4],b"DXBC");
        assert_eq!(&bytes[4..20],container::checksum(&bytes[20..]));
        assert_eq!(word(&bytes,20),1);
        assert_eq!(word(&bytes,24) as usize,bytes.len());
        assert_eq!(word(&bytes,28),3);
        let mut offset = 44;
        for (i, tag) in [b"ISGN",b"OSGN",b"SHEX"].iter().enumerate() {
            assert_eq!(word(&bytes,32+i*4) as usize,offset);
            assert_eq!(&bytes[offset..offset+4], *tag);
            let len = word(&bytes,offset+4) as usize;
            if i == 2 {
                assert_eq!(word(&bytes,offset+8),model);
                assert_eq!(word(&bytes,offset+12) as usize * 4,len);
                let mut pc = offset+16;
                while pc < bytes.len() {
                    let count = word(&bytes,pc) >> 24 & 127;
                    assert!(count > 0);
                    pc += count as usize * 4;
                }
                assert_eq!(pc,bytes.len());
                assert_eq!(word(&bytes,pc-4),0x0100003e);
            }
            offset += 8 + len;
        }
        assert_eq!(offset,bytes.len());
    }
}

#[test]
fn retail_digest_at_both_padding_boundaries() {
    // Independent MD5 compression of the retail final block(s), using incrementing input bytes.
    for (n, expected) in [(0,"140d60f6b775e2ba4e4abed401b2e9a1"),(55,"842e55534ba93daa93e94bd5af9b0c03"),
        (56,"00f9cc964ff2ec81959d4a3f092ce63f"),(63,"4400d428a41d0e75dc98b936693f7bfb"),
        (64,"f42eb06ca921c878e435e3b8d4f92b13"),(120,"882fce4f4c95194392e7adefd53fe343")] {
        let digest = container::checksum(&(0..n).collect::<Vec<u8>>());
        assert_eq!(digest.iter().map(|b| format!("{b:02x}")).collect::<String>(),expected);
    }
}

fn instructions(bytes: &[u8]) -> Vec<Vec<u32>> {
    let code = word(bytes,40) as usize;
    let mut pc = code + 16;
    let mut result = Vec::new();
    while pc < bytes.len() {
        let n = (word(bytes,pc) >> 24 & 127) as usize;
        assert!(n > 0);
        result.push((0..n).map(|k| word(bytes,pc+4*k)).collect());
        pc += n*4;
    }
    result
}

#[test]
fn material_gradients_loop_dynamic_uniform_and_mrt() {
    use makepad_live_id::LiveId;
    let (mut m,_) = entry(IrStage::Fragment);
    let xy = m.vec_ty(2,IrScalar::F32);
    let rgba = m.vec_ty(4,IrScalar::F32);
    let palette = m.ty(IrTy::Array(rgba,4));
    let tex = m.ty(IrTy::Texture(TextureType::Texture2d));
    let t = m.global(IrGlobalKind::Io(IrIo::Texture(TextureType::Texture2d)),LiveId(1),tex);
    let b = m.global(IrGlobalKind::Io(IrIo::UniformBuffer),LiveId(2),palette);
    let f = &mut m.functions[0];
    f.body.clear();
    let e = f.entry.as_mut().unwrap();
    e.inputs.push(IrEntryIo {name:"uv".into(),ty:xy,binding:IrIoBinding::Location(0)});
    e.inputs.push(IrEntryIo {name:"front".into(),ty:TY_BOOL,binding:IrIoBinding::Builtin(IrBuiltinIo::FrontFacing)});
    e.outputs.push(IrEntryIo {name:"normal".into(),ty:rgba,binding:IrIoBinding::Location(3)});
    e.outputs.push(IrEntryIo {name:"depth".into(),ty:TY_F32,binding:IrIoBinding::Builtin(IrBuiltinIo::FragDepth)});
    let uv = f.expr(ExprKind::EntryIn(0),xy);
    let front = f.expr(ExprKind::EntryIn(1),TY_BOOL);
    let back = f.expr(ExprKind::Unary(UnOp::Not,front),TY_BOOL);
    f.body.push(Stmt::If(back,vec![Stmt::Discard],vec![]));
    let dx = f.expr(ExprKind::Builtin(Builtin::Dpdx,vec![uv]),xy);
    let dy = f.expr(ExprKind::Builtin(Builtin::Dpdy,vec![uv]),xy);
    let texture = f.expr(ExprKind::Global(t),tex);
    let block = f.expr(ExprKind::Global(b),palette);
    let i = f.local(LiveId(3),0,TY_U32,true,LocalKind::User);
    let idx = f.expr(ExprKind::Local(i),TY_U32);
    let a = f.local(LiveId(4),0,palette,true,LocalKind::User);
    let array = f.expr(ExprKind::Local(a),palette);
    f.body.push(Stmt::Local(a,block));
    let val = f.expr(ExprKind::Index(array,idx),rgba);
    let color = f.expr(ExprKind::Index(block,idx),rgba);
    let grad = f.expr(ExprKind::Sample(Box::new(IrSample {tex:texture,tex_type:TextureType::Texture2d,sampler:2,kind:SampleKind::Grad,
        method:LiveId(0),coord:uv,dx,dy,lod:NO_EXPR,reference:NO_EXPR})),rgba);
    let lod = f.expr(ExprKind::Lit(IrLit::F32(0.0)),TY_F32);
    let level = f.expr(ExprKind::Sample(Box::new(IrSample {tex:texture,tex_type:TextureType::Texture2d,sampler:2,kind:SampleKind::Lod,
        method:LiveId(0),coord:uv,dx:NO_EXPR,dy:NO_EXPR,lod,reference:NO_EXPR})),rgba);
    let g = f.expr(ExprKind::Binary(BinOp::Mul,grad,val),rgba);
    let p = f.expr(ExprKind::Binary(BinOp::Add,level,color),rgba);
    let o = f.expr(ExprKind::EntryOut(0),rgba);
    let n = f.expr(ExprKind::EntryOut(1),rgba);
    let start = f.expr(ExprKind::Lit(IrLit::U32(0)),TY_U32);
    let end = f.expr(ExprKind::Lit(IrLit::U32(4)),TY_U32);
    f.body.push(Stmt::For(i,start,end,vec![Stmt::Assign(o,g),Stmt::Assign(n,p)]));
    let mut layout = DxbcLayout::default();
    layout.globals.insert(t,DxbcBinding::Texture(5));
    layout.globals.insert(b,DxbcBinding::Constant{slot:3,lane:4});
    let bytes = ir_to_dxbc(&m,0,&layout).unwrap();
    let ops = instructions(&bytes);
    for code in [3,11,12,13,22,48,72,73,88,89,90,99,105] {
        assert!(ops.iter().any(|op| op[0] & 0x7ff == code),"missing opcode {code}");
    }
    let decl = |code| ops.iter().find(|op| op[0] & 0x7ff == code).unwrap();
    assert_eq!((decl(88)[2],decl(89)[2],decl(89)[3],decl(90)[2]),(5,3,5,2));
    assert_ne!(decl(89)[0] & 1<<11,0);
    let out = word(&bytes,36) as usize + 8;
    assert_eq!(word(&bytes,out),3);
    assert_eq!(word(&bytes,out+8+24+4),3);
    assert_eq!(word(&bytes,out+8+24+16),3);
    assert_eq!(word(&bytes,out+8+48+16),u32::MAX);
}

#[test]
fn unsupported_stage_returns_an_error_before_publishing_bytes() {
    let (mut m,_) = entry(IrStage::Vertex);
    let f = &mut m.functions[0];
    let x = f.expr(ExprKind::Lit(IrLit::F32(1.0)),TY_F32);
    let derivative = f.expr(ExprKind::Builtin(Builtin::Dpdx,vec![x]),TY_F32);
    f.body.insert(0,Stmt::Expr(derivative));
    assert!(ir_to_dxbc(&m,0,&DxbcLayout::default()).is_err());
}

#[test]
fn compute_buffer_registers_and_signed_integer_division() {
    use makepad_live_id::LiveId;
    for structured in [false,true] {
        let (mut m,_) = entry(IrStage::Compute);
        let array = m.ty(IrTy::Array(TY_I32,0));
        let src = m.global(IrGlobalKind::Io(IrIo::Storage(false)),LiveId(1),array);
        let dst = m.global(IrGlobalKind::Io(IrIo::Storage(true)),LiveId(2),array);
        let f = &mut m.functions[0];
        let a = f.expr(ExprKind::Global(src),array);
        let b = f.expr(ExprKind::Global(dst),array);
        let id = f.expr(ExprKind::Builtin(Builtin::LocalIndex,vec![]),TY_U32);
        let load = f.expr(ExprKind::Index(a,id),TY_I32);
        let store = f.expr(ExprKind::Index(b,id),TY_I32);
        let divisor = f.expr(ExprKind::Lit(IrLit::I32(-3)),TY_I32);
        let quotient = f.expr(ExprKind::Binary(BinOp::Div,load,divisor),TY_I32);
        f.body.insert(0,Stmt::Assign(store,quotient));
        let mut layout = DxbcLayout::default();
        for (global,slot,writable) in [(src,4,false),(dst,2,true)] {
            layout.globals.insert(global, if structured { DxbcBinding::Structured{slot,stride:4,writable} }
                else { DxbcBinding::Raw{slot,stride:4,writable} });
        }
        let bytes = ir_to_dxbc(&m,0,&layout).unwrap();
        let ops = instructions(&bytes);
        let decl = |code| ops.iter().find(|op| op[0] & 0x7ff == code).unwrap();
        assert_eq!(&decl(155)[1..],[8,4,1]);
        assert_eq!(decl(if structured {162} else {161})[2],4);
        assert_eq!(decl(if structured {158} else {157})[2],2);
        for code in [78,if structured {167} else {165},if structured {168} else {166}] {
            assert!(ops.iter().any(|i| i[0]&0x7ff == code));
        }
    }
}

#[test]
fn match_on_one_local_lowers_to_switch_with_distinct_case_labels() {
    let (mut m,_) = entry(IrStage::Fragment);
    let f = &mut m.functions[0];
    let l = f.local(makepad_live_id::LiveId(1),0,TY_I32,true,LocalKind::User);
    let read = f.expr(ExprKind::Local(l),TY_I32);
    let one = f.expr(ExprKind::Lit(IrLit::I32(1)),TY_I32);
    let two = f.expr(ExprKind::Lit(IrLit::I32(2)),TY_I32);
    let a = f.expr(ExprKind::Binary(BinOp::Eq,read,one),TY_BOOL);
    let b = f.expr(ExprKind::Binary(BinOp::Eq,read,two),TY_BOOL);
    f.body.insert(0,Stmt::Local(l,one));
    f.body.insert(1,Stmt::If(a,vec![Stmt::Assign(read,two)],vec![Stmt::If(b,vec![],vec![Stmt::Assign(read,one)])]));
    let ops = instructions(&ir_to_dxbc(&m,0,&DxbcLayout::default()).unwrap());
    assert_eq!(ops.iter().filter(|i| i[0]&0x7ff == 6).map(|i| i[2]).collect::<Vec<_>>(),[1,2]);
    for code in [10,23,76] { assert!(ops.iter().any(|i| i[0]&0x7ff == code)); }
}

#[test]
fn matrix_vector_uses_successive_cbuffer_rows_and_the_matching_geometry_lane() {
    // The host stores each IR column in one row-major HLSL register.
    let (mut m,_) = entry(IrStage::Vertex);
    let vec4 = m.vec_ty(4,IrScalar::F32);
    let mat4 = m.ty(IrTy::Mat(4,4));
    let g = m.global(IrGlobalKind::Io(IrIo::UniformBuffer),makepad_live_id::LiveId(1),mat4);
    let f = &mut m.functions[0];
    f.entry.as_mut().unwrap().inputs.push(IrEntryIo {name:"geometry".into(),ty:vec4,binding:IrIoBinding::Location(0)});
    let matrix = f.expr(ExprKind::Global(g),mat4);
    let position = f.expr(ExprKind::EntryIn(0),vec4);
    let product = f.expr(ExprKind::Binary(BinOp::Mul,matrix,position),vec4);
    let out = f.expr(ExprKind::EntryOut(0),vec4);
    f.body = vec![Stmt::Assign(out,product),Stmt::Return(NO_EXPR)];
    let mut layout = DxbcLayout { vertex_semantics: vec!["GEOMB2".into()],..Default::default() };
    layout.globals.insert(g,DxbcBinding::Constant{slot:6,lane:4});
    let bytes = ir_to_dxbc(&m,0,&layout).unwrap();
    let sig = word(&bytes,32) as usize + 8;
    let name = sig + word(&bytes,sig+8) as usize;
    assert_eq!(&bytes[name..name+6],b"GEOMB\0");
    assert_eq!(word(&bytes,sig+12),2);
    let rows: Vec<_> = instructions(&bytes).into_iter().filter(|i| matches!(i[0]&0x7ff,50 | 56)).collect();
    assert_eq!(rows.len(),4);
    for (column,i) in rows.iter().enumerate() {
        assert_eq!(i[0]&0x7ff, if column == 0 {56} else {50});
        assert_eq!((i[3]>>12)&255,8); // cb6[1 + column].xyzw
        assert_eq!((i[4],i[5]),(6,1+column as u32));
        assert_eq!((i[6]>>12)&255,1); // v0's selected component
        assert_eq!((i[6]>>4)&3,column as u32);
    }
}
