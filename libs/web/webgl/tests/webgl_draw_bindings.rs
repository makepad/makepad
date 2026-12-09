#![forbid(unsafe_code)]

//! WebGL 2 draw bindings and image-source uploads against `MockGpuBackend`: the texture a
//! sampler's reflected type selects on a unit holding several targets, the size of the buffer
//! range bound for an active uniform block, and explicit-size uploads from image sources.

use std::any::{Any, TypeId};
use std::sync::Arc;

use makepad_js::{GcTracer, HostClassId, HostTraceHook, JsRuntime, JsValue, PropFlags};
use makepad_web_types::{
    GpuCommand, GpuRenderPassCmd, GpuResourceBinding, GpuShaderVarType, GpuTextureViewDimension,
    MockGpuBackend, WebGlActiveUniform, WebGlActiveUniformBlock, WebGlProgramReflection,
    WebGlShaderVersion,
};
use makepad_web_webgl::{create_webgl_context, install_webgl, WebGlContextOptions, WebGlHostState};

struct Host(WebGlHostState);

impl HostTraceHook for Host {
    fn mark_host_roots(&mut self, tracer: &mut GcTracer<'_>) {
        self.0.mark_roots(tracer);
    }
    fn trace_host_object(&mut self, class_id: HostClassId, data_id: u64, tracer: &mut GcTracer<'_>) {
        self.0.trace_object(class_id, data_id, tracer);
    }
    fn finalize_host_object(&mut self, class_id: HostClassId, data_id: u64) {
        self.0.finalize_object(class_id, data_id);
    }
    fn host_extension_mut(&mut self, type_id: TypeId) -> Option<&mut dyn Any> {
        (type_id == TypeId::of::<WebGlHostState>()).then_some(&mut self.0 as &mut dyn Any)
    }
}

struct Gl2 {
    js: JsRuntime,
    host: Host,
    backend: Arc<MockGpuBackend>,
}

/// `link()` compiles and links a trivial program (its reflection is the mock's next one) and
/// uses it; `draw()` draws a triangle and returns `getError()`.
const PRELUDE: &str = r##"
    function link() {
        const vs = gl.createShader(gl.VERTEX_SHADER);
        gl.shaderSource(vs, "#version 300 es\nvoid main(){gl_Position=vec4(0.0);}");
        gl.compileShader(vs);
        const fs = gl.createShader(gl.FRAGMENT_SHADER);
        gl.shaderSource(fs, "#version 300 es\nprecision highp float; out vec4 c; void main(){c=vec4(1.0);}");
        gl.compileShader(fs);
        const p = gl.createProgram();
        gl.attachShader(p, vs); gl.attachShader(p, fs);
        gl.linkProgram(p); gl.useProgram(p);
        return p;
    }
    function draw() { gl.drawArrays(gl.TRIANGLES, 0, 3); return gl.getError(); }
"##;

impl Gl2 {
    fn new() -> Self {
        let backend = Arc::new(MockGpuBackend::new());
        let gpu = Arc::clone(&backend) as Arc<dyn makepad_web_types::GpuBackend>;
        let mut host = Host(WebGlHostState::new(gpu, "https://threejs.test".to_string()));
        let mut js = JsRuntime::new();
        js.with_context(None, |cx| {
            install_webgl(cx, &mut host.0)?;
            let canvas = cx.vm.new_object();
            let (_, gl) = create_webgl_context(cx.vm, &mut host.0, JsValue::from_obj(canvas), 64, 64, true, WebGlContextOptions::default())?;
            let k = cx.vm.atoms.intern("gl");
            cx.vm.define_value(cx.vm.global, k, gl, PropFlags::DEFAULT);
            Ok(())
        })
        .expect("WebGL 2 context");
        let mut h = Self { js, host, backend };
        h.eval(PRELUDE);
        h
    }

    fn eval(&mut self, src: &str) -> String {
        match self.js.eval_with_host(src, "test.js", &mut self.host) {
            Ok(v) => self.js.to_rust_string(v).unwrap_or_default(),
            Err(e) => panic!("JS threw: {}", self.js.describe_exception(&e)),
        }
    }

    /// The texture bindings of the last `SetBindings` submitted.
    fn last_texture_dims(&self) -> Vec<GpuTextureViewDimension> {
        let rec = self.backend.snapshot_record();
        let last = rec.submitted_commands.iter().rev().find_map(|c| match c {
            GpuCommand::RenderPass { commands, .. } => commands.iter().rev().find_map(|cmd| match cmd {
                GpuRenderPassCmd::SetBindings(b) => Some(b.clone()),
                _ => None,
            }),
            _ => None,
        });
        let bindings = last.expect("a submitted SetBindings");
        bindings
            .iter()
            .filter_map(|b| match b {
                GpuResourceBinding::Texture { dimension, .. } => Some(*dimension),
                _ => None,
            })
            .collect()
    }
}

fn reflection(uniforms: Vec<WebGlActiveUniform>, uniform_blocks: Vec<WebGlActiveUniformBlock>) -> WebGlProgramReflection {
    WebGlProgramReflection { version: WebGlShaderVersion::Es300, uniforms, uniform_blocks, ..Default::default() }
}

fn sampler(var_type: GpuShaderVarType) -> WebGlActiveUniform {
    WebGlActiveUniform {
        name: "uTex".into(), location: 0, var_type, size: 1, byte_offset: 0, array_stride: 0,
        matrix_stride: 0, block_index: -1, sampler_slot: Some(0),
    }
}

/// A unit holding both a 2D and a cube texture gives a `samplerCube` the cube and a
/// `sampler2D` the 2D texture.
#[test]
fn webgl_sampler_type_selects_the_unit_texture() {
    let mut h = Gl2::new();
    h.eval(r#"
        const t2d = gl.createTexture();
        gl.bindTexture(gl.TEXTURE_2D, t2d);
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, 1, 1, 0, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(4));
        const tcube = gl.createTexture();
        gl.bindTexture(gl.TEXTURE_CUBE_MAP, tcube);
        for (let f = 0; f < 6; f++) {
            gl.texImage2D(gl.TEXTURE_CUBE_MAP_POSITIVE_X + f, 0, gl.RGBA, 1, 1, 0, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(4));
        }
    "#);
    for (ty, want) in [
        (GpuShaderVarType::SamplerCube, GpuTextureViewDimension::Cube),
        (GpuShaderVarType::Sampler2d, GpuTextureViewDimension::D2),
    ] {
        h.backend.set_next_webgl_reflection(Ok(reflection(vec![sampler(ty)], vec![])));
        assert_eq!(h.eval("link(); String((() => { const e = draw(); gl.flush(); return e; })())"), "0", "{ty:?} draw");
        assert_eq!(h.last_texture_dims(), vec![want], "a {ty:?} reads unit 0's {want:?} texture");
    }
}

/// A buffer range bound for an active uniform block must hold the block's data size.
#[test]
fn webgl_undersized_uniform_block_range_fails_the_draw() {
    let mut h = Gl2::new();
    let block = WebGlActiveUniformBlock {
        name: "Blk".into(), index: 0, byte_size: 128, ubo_slot: 1, active_uniform_indices: vec![],
        referenced_by_vertex: true, referenced_by_fragment: true,
    };
    h.backend.set_next_webgl_reflection(Ok(reflection(vec![], vec![block])));
    let got = h.eval(r#"
        link();
        const ubo = gl.createBuffer();
        gl.bindBuffer(gl.UNIFORM_BUFFER, ubo);
        gl.bufferData(gl.UNIFORM_BUFFER, 512, gl.DYNAMIC_DRAW);
        const small = gl.createBuffer();
        gl.bindBuffer(gl.UNIFORM_BUFFER, small);
        gl.bufferData(gl.UNIFORM_BUFFER, 64, gl.DYNAMIC_DRAW);
        [
            (gl.bindBufferRange(gl.UNIFORM_BUFFER, 0, ubo, 256, 64), draw()),
            (gl.bindBufferRange(gl.UNIFORM_BUFFER, 0, ubo, 256, 128), draw()),
            (gl.bindBufferBase(gl.UNIFORM_BUFFER, 0, ubo), draw()),
            (gl.bindBufferBase(gl.UNIFORM_BUFFER, 0, small), draw()),
        ].join(",");
    "#);
    assert_eq!(got, "1282,0,0,1282", "64-byte range, 128-byte range, whole 512-byte buffer, whole 64-byte buffer");
}

/// The 9-argument `texImage2D` / `texSubImage2D` upload the explicit rect of an image source
/// (rows `image width * 4` bytes apart); a rect past the image uploads nothing. `texImage3D`
/// reads `depth` slices of `height` rows.
#[test]
fn webgl_explicit_size_image_uploads() {
    let mut h = Gl2::new();
    let got = h.eval(r#"
        const t = gl.createTexture();
        gl.bindTexture(gl.TEXTURE_2D, t);
        const img = { width: 2, height: 2, data: new Uint8Array([1,1,1,1, 2,2,2,2, 3,3,3,3, 4,4,4,4]) };
        const errs = [];
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, 1, 2, 0, gl.RGBA, gl.UNSIGNED_BYTE, img); errs.push(gl.getError());
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, 3, 1, 0, gl.RGBA, gl.UNSIGNED_BYTE, img); errs.push(gl.getError());
        gl.texSubImage2D(gl.TEXTURE_2D, 0, 0, 1, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, img); errs.push(gl.getError());
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, img); errs.push(gl.getError());
        const t3 = gl.createTexture();
        gl.bindTexture(gl.TEXTURE_3D, t3);
        const tall = { width: 2, height: 4, data: new Uint8Array(32) };
        gl.texImage3D(gl.TEXTURE_3D, 0, gl.RGBA, 2, 2, 2, 0, gl.RGBA, gl.UNSIGNED_BYTE, tall); errs.push(gl.getError());
        gl.texImage3D(gl.TEXTURE_3D, 0, gl.RGBA, 2, 2, 3, 0, gl.RGBA, gl.UNSIGNED_BYTE, tall); errs.push(gl.getError());
        errs.join(",");
    "#);
    assert_eq!(got, "0,1282,0,0,0,1282", "1x2, 3x1 (too wide), sub 1x1, 6-arg 2x2, 3D 2 slices, 3D 3 slices (too tall)");
    let writes: Vec<(u32, u32, u32, Option<u32>, Option<u32>)> = h
        .backend
        .snapshot_record()
        .texture_writes
        .iter()
        .map(|w| (w.layout.width, w.layout.height, w.layout.depth_or_array_layers, w.layout.bytes_per_row, w.layout.rows_per_image))
        .collect();
    assert_eq!(
        writes,
        vec![(1, 2, 1, Some(8), Some(2)), (1, 1, 1, Some(8), Some(1)), (2, 2, 1, Some(8), Some(2)), (2, 2, 2, Some(8), Some(2))],
        "each upload's rect, row stride and rows per image"
    );
}
