use makepad_draw::ScriptVm;
use makepad_shader::{
    ir_to_dxbc, DxbcLayout,
    shader_ir::*, shader_ir_hlsl::hlsl_draw_source,
    shader_output::ShaderOutput,
};
use makepad_windows_sys::{
    core::{GUID, HRESULT, PCSTR},
    Win32::{Graphics::{Direct3D::{Fxc::D3DCompile, ID3DBlob, D3D_DRIVER_TYPE, D3D_FEATURE_LEVEL_11_0},
        Direct3D11::*, Dxgi::Common::DXGI_FORMAT_R32G32_FLOAT}, System::Com::{IUnknown, IUnknown_Vtbl}},
};
use std::ffi::c_void;
use std::time::Instant;

#[link(name = "d3dcompiler_47", kind = "raw-dylib")]
extern "system" {
    fn D3DDisassemble(bytes: *const u8, size: usize, flags: u32, comments: *const u8, text: *mut Option<ID3DBlob>) -> HRESULT;
}

#[repr(C)]
struct InfoQueueMethods {
    unknown: IUnknown_Vtbl,
    set_limit: usize,
    clear: unsafe extern "system" fn(*mut c_void),
    get_message: usize,
    allowed: usize,
    denied: usize,
    count: unsafe extern "system" fn(*mut c_void) -> u64,
}

pub struct Validator {
    device: ID3D11Device,
    queue: IUnknown,
}

impl Validator {
    pub fn new() -> Self {
        // SAFETY: all out-pointers are live. QueryInterface supplies a reference to
        // ID3D11InfoQueue; IUnknown owns that reference and releases it on drop.
        unsafe {
            let mut device = None;
            D3D11CreateDevice(None,D3D_DRIVER_TYPE(5),None,D3D11_CREATE_DEVICE_FLAG(2),
                Some(&[D3D_FEATURE_LEVEL_11_0]),D3D11_SDK_VERSION,Some(&mut device),None,None)
                .expect("WARP with the D3D11 debug layer");
            let device = device.unwrap();
            let iid = GUID { data1: 0x6543dbb6, data2: 0x1b48, data3: 0x42f5, data4: [0xab,0x82,0xe9,0x7e,0xc7,0x43,0x26,0xf6] };
            let raw = makepad_windows_sys::core::query(device.as_raw(),&iid).unwrap();
            let queue = IUnknown::from_raw(raw).unwrap();
            let test = Self { device,queue };
            (test.methods().clear)(raw);
            test
        }
    }
    fn methods(&self) -> &InfoQueueMethods {
        // SAFETY: the retained pointer is the exact ID3D11InfoQueue from QueryInterface.
        unsafe { &**self.queue.as_raw().cast::<*const InfoQueueMethods>() }
    }
    fn check(&self) {
        // SAFETY: count is GetNumStoredMessages on this live info queue.
        assert_eq!(unsafe { (self.methods().count)(self.queue.as_raw()) },0,"D3D11 debug messages");
    }
    fn disassemble(bytes: &[u8], model: &str) {
        let mut text = None;
        // SAFETY: input and output storage remain live through the synchronous disassembler.
        unsafe {
            D3DDisassemble(bytes.as_ptr(),bytes.len(),0,std::ptr::null(),&mut text).ok().unwrap();
            assert!(blob_text(&text.unwrap()).lines().any(|line| line.trim() == model));
        }
    }
    pub fn draw(&self, vs: &[u8], ps: &[u8]) {
        Self::disassemble(vs,"vs_5_0");
        Self::disassemble(ps,"ps_5_0");
        let element = D3D11_INPUT_ELEMENT_DESC {
            SemanticName: PCSTR(b"GEOMA\0".as_ptr()), SemanticIndex: 0, Format: DXGI_FORMAT_R32G32_FLOAT, InputSlot: 0,
            AlignedByteOffset: 0, InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA, InstanceDataStepRate: 0,
        };
        // SAFETY: all descriptors, names, bytecode and COM out-parameters are live.
        unsafe {
            let (mut vertex,mut pixel,mut layout) = (None,None,None);
            self.device.CreateVertexShader(vs,None,Some(&mut vertex)).unwrap();
            self.device.CreatePixelShader(ps,None,Some(&mut pixel)).unwrap();
            self.device.CreateInputLayout(&[element],vs,Some(&mut layout)).unwrap();
        }
        self.check();
    }
    pub fn compute(&self) {
        let mut m = IrModule::new();
        m.workgroup = [8,4,1];
        let mut f = IrFunction::new("kernel_main".into(),TY_VOID);
        f.entry = Some(IrEntry {stage:IrStage::Compute,inputs:vec![],outputs:vec![]});
        let array = m.ty(IrTy::Array(TY_U32,0));
        let g = m.global(IrGlobalKind::Io(IrIo::Storage(true)),makepad_shader::makepad_live_id::LiveId(1),array);
        let buffer = f.expr(ExprKind::Global(g),array);
        let id = f.expr(ExprKind::Builtin(Builtin::LocalIndex,vec![]),TY_U32);
        let target = f.expr(ExprKind::Index(buffer,id),TY_U32);
        f.body.push(Stmt::Assign(target,id));
        m.functions.push(f);
        let mut layout = DxbcLayout::default();
        layout.globals.insert(g,makepad_shader::shader_ir_dxbc::DxbcBinding::Raw{slot:0,stride:4,writable:true});
        let cs = ir_to_dxbc(&m,0,&layout).unwrap();
        Self::disassemble(&cs,"cs_5_0");
        // SAFETY: cs and the shader out-parameter are live until shader creation returns.
        unsafe { self.device.CreateComputeShader(&cs,None,Some(&mut None)).unwrap(); }
        self.check();
    }
}

fn blob_text(blob: &ID3DBlob) -> String {
    // SAFETY: GetBufferPointer spans GetBufferSize bytes for the lifetime of the COM blob.
    let bytes = unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(),blob.GetBufferSize()) };
    String::from_utf8_lossy(bytes).into_owned()
}

pub fn cold_fxc(output: &ShaderOutput, vm: &ScriptVm, direct: std::time::Duration) {
    let source = hlsl_draw_source(output,vm);
    let direct_ms = direct.as_secs_f64()*1000.0;
    let (mut code,mut diagnostics) = (None,None);
    let t = Instant::now();
    // SAFETY: FXC gets the full source slice and live out-parameters. Flags match the HAL.
    let compiled = unsafe { D3DCompile(source.as_ptr().cast(),source.len(),None,None,None,Some(PCSTR(b"pixel_main\0".as_ptr())),
        PCSTR(b"ps_5_0\0".as_ptr()),(1<<2) | (1<<12),0,&mut code,Some(&mut diagnostics)) };
    let fxc_ms = t.elapsed().as_secs_f64()*1000.0;
    assert!(compiled.is_ok(),"FXC: {:?}",diagnostics.as_ref().map(blob_text));
    assert!(code.is_some());
    println!("uncached GGX pixel stage: IR -> DXBC {direct_ms:.6} ms, D3DCompile {fxc_ms:.6} ms, {:.3}x, {:.6} ms saved",
        fxc_ms/direct_ms,fxc_ms-direct_ms);
}
