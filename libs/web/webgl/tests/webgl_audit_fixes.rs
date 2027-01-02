#![forbid(unsafe_code)]

//! WebGL regressions against `MockGpuBackend`: 32-bit integer targets kept out of render
//! passes, clear type rules, the pass split of a constant attribute, `blitFramebuffer`,
//! `readPixels` pack rules, upload validation and defined levels, `copyTexImage2D` checks and
//! the index shadow of `copyBufferSubData`.
//!
//! The mock reads every texture back as 4 bytes a texel, so a merge of wider texels reports a
//! short read; the tests that read back use 4-byte formats.

use std::any::{Any, TypeId};
use std::sync::Arc;

use makepad_js::{GcTracer, HostClassId, HostTraceHook, JsRuntime, JsValue, PropFlags};
use makepad_web_types::{
    GpuBackend, GpuCommand, GpuLimits, GpuLoadOp, GpuRenderPassCmd, GpuRenderTarget, GpuResourceBinding, GpuShaderVarType,
    GpuTextureCopyEndpoint, GpuTextureId, MockGpuBackend, MockGpuRecord, WebGlActiveAttrib,
    WebGlActiveUniform, WebGlProgramReflection, WebGlShaderVersion,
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

struct Gl {
    js: JsRuntime,
    host: Host,
    backend: Arc<MockGpuBackend>,
}

/// `link()` links and uses a trivial program (its reflection is the mock's next one); `errs`
/// collects `name=getError()` after each `step`; `fbo(...)` makes a complete framebuffer of
/// 4x4 textures of the given internal formats (`T`: a texture of `RGBA8` bound to TEXTURE_2D).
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
    var errs = [];
    function step(name, f) { f(); errs.push(name + "=" + gl.getError()); }
    function tex(internal) {
        const t = gl.createTexture();
        gl.bindTexture(gl.TEXTURE_2D, t);
        gl.texStorage2D(gl.TEXTURE_2D, 1, internal, 4, 4);
        return t;
    }
    function fbo(...internals) {
        const fb = gl.createFramebuffer();
        gl.bindFramebuffer(gl.FRAMEBUFFER, fb);
        internals.forEach((f, i) => gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0 + i, gl.TEXTURE_2D, tex(f), 0));
        return fb;
    }
"##;

impl Gl {
    fn new(webgl2: bool) -> Self {
        Self::with_limits(webgl2, GpuLimits::DEFAULT)
    }

    fn with_limits(webgl2: bool, limits: GpuLimits) -> Self {
        let backend = Arc::new(MockGpuBackend::with_limits(limits));
        let gpu = Arc::clone(&backend) as Arc<dyn makepad_web_types::GpuBackend>;
        let mut host = Host(WebGlHostState::new(gpu, "https://threejs.test".to_string()));
        let mut js = JsRuntime::new();
        js.with_context(None, |cx| {
            install_webgl(cx, &mut host.0)?;
            let canvas = cx.vm.new_object();
            let (_, gl) = create_webgl_context(cx.vm, &mut host.0, JsValue::from_obj(canvas), 8, 8, webgl2, WebGlContextOptions::default())?;
            let k = cx.vm.atoms.intern("gl");
            cx.vm.define_value(cx.vm.global, k, gl, PropFlags::DEFAULT);
            Ok(())
        })
        .expect("WebGL context");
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

    fn record(&self) -> MockGpuRecord { self.backend.snapshot_record() }
}

fn passes(rec: &MockGpuRecord) -> impl Iterator<Item = &GpuCommand> {
    rec.submitted_commands.iter().filter(|c| matches!(c, GpuCommand::RenderPass { .. }))
}

fn reflection(uniforms: Vec<WebGlActiveUniform>, attributes: Vec<WebGlActiveAttrib>) -> WebGlProgramReflection {
    WebGlProgramReflection {
        version: WebGlShaderVersion::Es300,
        uniforms,
        attributes,
        frag_output_mask: 0b0001,
        ..Default::default()
    }
}

#[test]
fn framebuffer_bit_queries_select_the_requested_attachment() {
    let mut h = Gl::new(true);
    let sizes = h.eval(r#"
        fbo(gl.RGB10_A2, gl.RGBA8);
        const ds = gl.createRenderbuffer();
        gl.bindRenderbuffer(gl.RENDERBUFFER, ds);
        gl.renderbufferStorage(gl.RENDERBUFFER, gl.DEPTH24_STENCIL8, 4, 4);
        gl.framebufferRenderbuffer(gl.FRAMEBUFFER, gl.DEPTH_STENCIL_ATTACHMENT, gl.RENDERBUFFER, ds);
        const bits = [gl.RED_BITS, gl.GREEN_BITS, gl.BLUE_BITS, gl.ALPHA_BITS, gl.DEPTH_BITS, gl.STENCIL_BITS];
        const sizes = bits.map(p => gl.getParameter(p));
        const get = (a, p) => gl.getFramebufferAttachmentParameter(gl.FRAMEBUFFER, a, p);
        sizes.push(get(gl.COLOR_ATTACHMENT1, gl.FRAMEBUFFER_ATTACHMENT_ALPHA_SIZE));
        sizes.push(get(gl.DEPTH_ATTACHMENT, gl.FRAMEBUFFER_ATTACHMENT_DEPTH_SIZE));
        sizes.push(get(gl.STENCIL_ATTACHMENT, gl.FRAMEBUFFER_ATTACHMENT_STENCIL_SIZE));
        gl.drawBuffers([gl.NONE, gl.COLOR_ATTACHMENT1]);
        sizes.push(gl.getParameter(gl.ALPHA_BITS), gl.getError());
        sizes.join(",");
    "#);
    assert_eq!(sizes, "10,10,10,2,24,8,8,24,8,2,0");
}

#[test]
fn resource_operations_distinguish_null_foreign_and_wrong_type_handles() {
    let mut h = Gl::new(true);
    h.js.with_context(None, |cx| {
        let canvas = JsValue::from_obj(cx.vm.new_object());
        let (_, other) = create_webgl_context(cx.vm, &mut h.host.0, canvas, 4, 4, true, WebGlContextOptions::default())?;
        let key = cx.vm.atoms.intern("other");
        cx.vm.define_value(cx.vm.global, key, other, PropFlags::DEFAULT);
        Ok(())
    }).expect("second WebGL context");
    let result = h.eval(r#"
        const own = gl.createBuffer();
        const foreign = other.createBuffer();
        gl.bindBuffer(gl.ARRAY_BUFFER, own);
        other.bindBuffer(other.ARRAY_BUFFER, foreign);
        step("foreign", () => gl.bindBuffer(0, foreign));
        step("delete", () => gl.deleteBuffer(foreign));
        step("null", () => gl.deleteBuffer(null));
        const unchanged = gl.getParameter(gl.ARRAY_BUFFER_BINDING) === own;
        const wrong = gl.createSampler();
        for (const f of [() => gl.isBuffer(wrong), () => gl.deleteBuffer(wrong),
                         () => gl.bindBuffer(gl.ARRAY_BUFFER, wrong)]) {
            try { f(); } catch (e) { errs.push(e.name); }
        }
        gl.bindBuffer(gl.ARRAY_BUFFER, null);
        [errs, unchanged, gl.isBuffer(foreign), other.isBuffer(foreign), gl.isBuffer(own),
            gl.getParameter(gl.ARRAY_BUFFER_BINDING) === null, gl.getError()].join(",");
    "#);
    assert_eq!(result, "foreign=1282,delete=1282,null=0,TypeError,TypeError,TypeError,true,false,true,true,true,0");
}

#[test]
fn copy_bindings_keep_the_original_buffer_kind() {
    let mut h = Gl::new(true);
    let result = h.eval(r#"
        const index = gl.createBuffer();
        const data = gl.createBuffer();
        const before = gl.isBuffer(index);
        step("element", () => gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, index));
        step("copy", () => gl.bindBuffer(gl.COPY_READ_BUFFER, index));
        step("indexed", () => gl.bindBufferBase(gl.UNIFORM_BUFFER, 0, index));
        step("array", () => gl.bindBuffer(gl.ARRAY_BUFFER, index));
        step("firstCopy", () => gl.bindBuffer(gl.COPY_WRITE_BUFFER, data));
        step("wrongKind", () => gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, data));
        [errs, before, gl.isBuffer(index), gl.isBuffer(data),
            gl.getParameter(gl.ELEMENT_ARRAY_BUFFER_BINDING) === index].join(",");
    "#);
    assert_eq!(result, "element=0,copy=0,indexed=1282,array=1282,firstCopy=0,wrongKind=1282,false,true,true,true");
}

#[test]
fn deleted_sampler_is_unbound_and_inaccessible() {
    let mut h = Gl::new(true);
    let result = h.eval(r#"
        const s = gl.createSampler();
        gl.bindSampler(0, s);
        gl.bindSampler(1, s);
        gl.deleteSampler(s);
        step("delete", () => gl.deleteSampler(s));
        const first = gl.getParameter(gl.SAMPLER_BINDING);
        gl.activeTexture(gl.TEXTURE1);
        const second = gl.getParameter(gl.SAMPLER_BINDING);
        step("bind", () => gl.bindSampler(1, s));
        step("set", () => gl.samplerParameteri(s, gl.TEXTURE_MIN_FILTER, gl.LINEAR));
        const value = gl.getSamplerParameter(s, gl.TEXTURE_MIN_FILTER);
        [first === null, second === null, gl.isSampler(s), errs, value === null, gl.getError()].join(",");
    "#);
    assert_eq!(result, "true,true,false,delete=0,bind=1282,set=1282,true,1282");
}

/// A masked integer clear, depth and depth-stencil clears and a float clear of the other draw
/// buffer on an RGBA32UI + RGBA8 + DEPTH24_STENCIL8 framebuffer: the RGBA32UI texture is
/// written as texture data and never is a render-pass attachment. Clears of the wrong type,
/// an out-of-range source offset and a NONE draw buffer follow the WebGL 2 rules.
#[test]
fn webgl_int32_clears_stay_out_of_render_passes() {
    let mut h = Gl::new(true);
    let errs = h.eval(r#"
        fbo(gl.RGBA32UI, gl.RGBA8);
        const ds = gl.createRenderbuffer();
        gl.bindRenderbuffer(gl.RENDERBUFFER, ds);
        gl.renderbufferStorage(gl.RENDERBUFFER, gl.DEPTH24_STENCIL8, 4, 4);
        gl.framebufferRenderbuffer(gl.FRAMEBUFFER, gl.DEPTH_STENCIL_ATTACHMENT, gl.RENDERBUFFER, ds);
        gl.drawBuffers([gl.COLOR_ATTACHMENT0, gl.COLOR_ATTACHMENT1]);
        step("uiv", () => gl.clearBufferuiv(gl.COLOR, 0, new Uint32Array([1, 2, 3, 4])));
        gl.colorMask(true, false, true, false);
        gl.clearBufferuiv(gl.COLOR, 0, new Uint32Array([5, 6, 7, 8]));
        gl.getError(); // see the module note on the mock's readback
        gl.colorMask(true, true, true, true);
        step("depth", () => gl.clear(gl.DEPTH_BUFFER_BIT));
        step("fi", () => gl.clearBufferfi(gl.DEPTH_STENCIL, 0, 0.5, 3));
        step("clear", () => gl.clear(gl.COLOR_BUFFER_BIT));
        step("fv0", () => gl.clearBufferfv(gl.COLOR, 0, new Float32Array(4)));
        step("iv0", () => gl.clearBufferiv(gl.COLOR, 0, new Int32Array(4)));
        step("fv1", () => gl.clearBufferfv(gl.COLOR, 1, new Float32Array([1, 0, 0, 1])));
        step("offset", () => gl.clearBufferuiv(gl.COLOR, 0, new Uint32Array(4), 0x7fffffff));
        gl.drawBuffers([gl.NONE, gl.COLOR_ATTACHMENT1]);
        step("none", () => gl.clearBufferuiv(gl.COLOR, 0, new Uint32Array([9, 9, 9, 9])));
        gl.flush();
        errs.join(",")
    "#);
    assert_eq!(errs, "uiv=0,depth=0,fi=0,clear=1282,fv0=1282,iv0=1282,fv1=0,offset=1281,none=0", "clear errors");
    let rec = h.record();
    let texel: Vec<u8> = [1u32, 2, 3, 4].iter().flat_map(|v| v.to_le_bytes()).collect();
    let full = rec.texture_writes.iter().find(|w| w.data.len() == 16 * 16 && w.data[..16] == texel[..])
        .expect("the unmasked uiv clear writes the RGBA32UI texture");
    assert!(full.data.chunks(16).all(|t| t == texel.as_slice()), "every texel holds the clear value");
    let int32 = full.dst.texture;
    let is_int32 = |t: &GpuRenderTarget| matches!(t, GpuRenderTarget::Texture { texture, .. } if *texture == int32);
    let mut depth_clears = 0;
    let mut sparse_clear = false;
    for p in passes(&rec) {
        let GpuCommand::RenderPass { color_attachments, depth_stencil_attachment, .. } = p else { continue };
        assert!(!color_attachments.iter().any(|a| is_int32(&a.target)), "a pass holds the RGBA32UI target");
        if depth_stencil_attachment.is_some_and(|d| matches!(d.depth_load_op, Some(GpuLoadOp::Clear(_)))) { depth_clears += 1; }
        if let [gap, color] = color_attachments.as_slice() {
            if color.load_op == GpuLoadOp::Clear([1.0, 0.0, 0.0, 1.0]) {
                assert_eq!(gap.target, GpuRenderTarget::None);
                assert!(matches!(color.target, GpuRenderTarget::Texture { .. }));
                sparse_clear = true;
            }
        }
    }
    assert!(sparse_clear, "the second attachment kept its slot");
    assert!(depth_clears >= 1, "the depth clear ran in a pass of its own");
    assert_eq!(rec.texture_writes.iter().filter(|w| w.dst.texture == int32 && w.data.starts_with(&9u32.to_le_bytes())).count(), 0,
        "clearing a NONE draw buffer writes nothing");
}

#[test]
fn disabled_renderbuffer_keeps_its_initial_clear() {
    let mut h = Gl::new(true);
    assert_eq!(h.eval(r#"
        fbo(gl.RGBA8);
        const rgb = gl.createRenderbuffer();
        gl.bindRenderbuffer(gl.RENDERBUFFER, rgb);
        gl.renderbufferStorage(gl.RENDERBUFFER, gl.RGB8, 4, 4);
        gl.framebufferRenderbuffer(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT1, gl.RENDERBUFFER, rgb);
        gl.clear(gl.COLOR_BUFFER_BIT);
        gl.drawBuffers([gl.NONE, gl.COLOR_ATTACHMENT1]);
        gl.enable(gl.SCISSOR_TEST);
        gl.scissor(1, 1, 2, 2);
        gl.clear(gl.COLOR_BUFFER_BIT);
        gl.flush();
        gl.getError()
    "#), "0");
    let rec = h.record();
    let GpuCommand::RenderPass { color_attachments, .. } = passes(&rec).last().unwrap() else { unreachable!() };
    assert_eq!(color_attachments.len(), 2);
    assert_eq!(color_attachments[0].target, GpuRenderTarget::None);
    assert_eq!(color_attachments[1].load_op, GpuLoadOp::Clear([0.0, 0.0, 0.0, 1.0]));
}

#[test]
fn replacing_separate_storage_submits_the_pass_using_it() {
    let mut h = Gl::new(true);
    assert_eq!(h.eval(r#"
        const t = gl.createTexture();
        gl.bindTexture(gl.TEXTURE_2D, t);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_BASE_LEVEL, 1);
        gl.texImage2D(gl.TEXTURE_2D, 1, gl.DEPTH_COMPONENT16, 4, 4, 0, gl.DEPTH_COMPONENT, gl.UNSIGNED_SHORT, null);
        gl.bindFramebuffer(gl.FRAMEBUFFER, gl.createFramebuffer());
        gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.DEPTH_ATTACHMENT, gl.TEXTURE_2D, t, 1);
        gl.drawBuffers([gl.NONE]);
        gl.readBuffer(gl.NONE);
        gl.clearDepth(0.25);
        gl.clear(gl.DEPTH_BUFFER_BIT);
        gl.getError()
    "#), "0");
    assert_eq!(passes(&h.record()).count(), 0, "the pass is still pending");
    assert_eq!(h.eval(r#"
        gl.texStorage2D(gl.TEXTURE_2D, 2, gl.DEPTH_COMPONENT16, 8, 8);
        gl.getError()
    "#), "0");
    let rec = h.record();
    let mut submitted = passes(&rec);
    let Some(GpuCommand::RenderPass { depth_stencil_attachment: Some(ds), .. }) = submitted.next() else { panic!() };
    assert_eq!(ds.depth_load_op, Some(GpuLoadOp::Clear(0.25)));
    assert!(submitted.next().is_none());
}

#[test]
fn replacing_a_depth_image_with_color_keeps_initial_alpha_transparent() {
    let mut h = Gl::new(true);
    assert_eq!(h.eval(r#"
        const t = gl.createTexture();
        gl.bindTexture(gl.TEXTURE_2D, t);
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.DEPTH_COMPONENT16, 4, 4, 0, gl.DEPTH_COMPONENT, gl.UNSIGNED_SHORT, null);
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA8, 4, 4, 0, gl.RGBA, gl.UNSIGNED_BYTE, null);
        gl.bindFramebuffer(gl.FRAMEBUFFER, gl.createFramebuffer());
        gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, t, 0);
        gl.enable(gl.SCISSOR_TEST);
        gl.scissor(0, 0, 1, 1);
        gl.clearColor(1, 0, 0, 1);
        gl.clear(gl.COLOR_BUFFER_BIT);
        gl.flush();
        gl.getError()
    "#), "0");
    let rec = h.record();
    let Some(GpuCommand::RenderPass { color_attachments, .. }) = passes(&rec).last() else { panic!() };
    assert_eq!(color_attachments[0].load_op, GpuLoadOp::Load);
}

#[test]
fn first_stencil_clear_also_initializes_packed_depth() {
    let mut h = Gl::new(true);
    assert_eq!(h.eval(r#"
        fbo(gl.RGBA8);
        const ds = gl.createRenderbuffer();
        gl.bindRenderbuffer(gl.RENDERBUFFER, ds);
        gl.renderbufferStorage(gl.RENDERBUFFER, gl.DEPTH24_STENCIL8, 4, 4);
        gl.framebufferRenderbuffer(gl.FRAMEBUFFER, gl.STENCIL_ATTACHMENT, gl.RENDERBUFFER, ds);
        gl.clearDepth(0.25);
        gl.clearStencil(7);
        gl.clear(gl.DEPTH_BUFFER_BIT | gl.STENCIL_BUFFER_BIT);
        gl.framebufferRenderbuffer(gl.FRAMEBUFFER, gl.DEPTH_ATTACHMENT, gl.RENDERBUFFER, ds);
        gl.clear(gl.COLOR_BUFFER_BIT);
        gl.flush();
        gl.getError()
    "#), "0");
    let rec = h.record();
    let ds: Vec<_> = passes(&rec).filter_map(|p| match p {
        GpuCommand::RenderPass { depth_stencil_attachment, .. } => *depth_stencil_attachment,
        _ => None,
    }).collect();
    assert_eq!(ds.len(), 2);
    assert_eq!(ds[0].depth_load_op, Some(GpuLoadOp::Clear(1.0)));
    assert_eq!(ds[0].stencil_load_op, Some(GpuLoadOp::Clear(7)));
    assert_eq!(ds[1].depth_load_op, Some(GpuLoadOp::Load));
    assert_eq!(ds[1].stencil_load_op, Some(GpuLoadOp::Load));
}

/// Mesh A streams attribute 1 from a buffer; mesh B, drawn next, reads it as a constant. The
/// constant takes the stream slot A bound, so B's draw starts a new pass.
#[test]
fn webgl_constant_attribute_splits_the_pass() {
    let mut h = Gl::new(true);
    let attr = |name: &str, location| WebGlActiveAttrib { name: name.into(), location, var_type: GpuShaderVarType::Vec4, size: 1 };
    h.backend.set_next_webgl_reflection(Ok(reflection(vec![], vec![attr("a0", 0), attr("a1", 1)])));
    let errs = h.eval(r#"
        link();
        gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer());
        gl.bufferData(gl.ARRAY_BUFFER, new Float32Array(16), gl.STATIC_DRAW);
        for (const i of [0, 1]) { gl.enableVertexAttribArray(i); gl.vertexAttribPointer(i, 4, gl.FLOAT, false, 0, 0); }
        step("a", () => gl.drawArrays(gl.TRIANGLES, 0, 3));
        gl.disableVertexAttribArray(1);
        gl.vertexAttrib4f(1, 1, 0, 0, 1);
        step("b", () => gl.drawArrays(gl.TRIANGLES, 0, 3));
        gl.flush();
        errs.join(",")
    "#);
    assert_eq!(errs, "a=0,b=0", "both draws");
    let rec = h.record();
    let draws: Vec<usize> = passes(&rec).filter_map(|p| match p {
        GpuCommand::RenderPass { commands, .. } => Some(commands.iter().filter(|c| matches!(c, GpuRenderPassCmd::Draw { .. })).count()),
        _ => None,
    }).filter(|&n| n > 0).collect();
    assert_eq!(draws, vec![1, 1], "mesh B draws in a pass of its own");
}

#[test]
fn repeated_sparse_vertex_inputs_keep_their_slots() {
    let mut h = Gl::new(true);
    let attr = |name: &str, location| WebGlActiveAttrib { name: name.into(), location, var_type: GpuShaderVarType::Vec4, size: 1 };
    let scalar = WebGlActiveUniform {
        name: "value".into(), location: 0, var_type: GpuShaderVarType::Float, size: 1, byte_offset: 0,
        array_stride: 0, matrix_stride: 0, block_index: -1, sampler_slot: None,
    };
    let mut refl = reflection(vec![scalar], vec![attr("a", 1), attr("b", 4), attr("c", 9)]);
    refl.default_uniform_block_bytes = 16;
    h.backend.set_next_webgl_reflection(Ok(refl));
    h.eval(r#"
        const loc = gl.getUniformLocation(link(), "value");
        gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer());
        gl.bufferData(gl.ARRAY_BUFFER, new Float32Array(24), gl.STATIC_DRAW);
        for (const i of [1, 9]) {
            gl.enableVertexAttribArray(i);
            gl.vertexAttribPointer(i, 4, gl.FLOAT, false, 32, i === 1 ? 0 : 16);
        }
        gl.vertexAttrib4f(4, 0, 1, 0, 1);
    "#);
    let start = std::time::Instant::now();
    assert_eq!(h.eval(r#"
        for (let i=0; i<2048; ++i) {
            gl.uniform1f(loc, i + 1);
            gl.drawArrays(gl.TRIANGLES, 0, 3);
            if ((i & 63) === 63) gl.flush();
        }
        gl.getError()
    "#), "0");
    println!("2048 sparse draws: {:?}", start.elapsed());
    let mut seen = [0; 5];
    for pass in passes(&h.record()) {
        let GpuCommand::RenderPass { commands, .. } = pass else { unreachable!() };
        for cmd in commands {
            match cmd {
                GpuRenderPassCmd::SetVertexBuffer { slot: 0, offset: 0, .. } => seen[0] += 1,
                GpuRenderPassCmd::SetConstantVertexAttrib { location: 4, values } if *values == [0., 1., 0., 1.] => seen[1] += 1,
                GpuRenderPassCmd::SetVertexBuffer { slot: 2, offset: 16, .. } => seen[2] += 1,
                GpuRenderPassCmd::Draw { .. } => seen[3] += 1,
                GpuRenderPassCmd::SetBindings(bindings) => {
                    let [GpuResourceBinding::InlineUniforms { bytes, .. }] = bindings.as_slice() else { panic!("uniform block") };
                    seen[4] += 1;
                    assert_eq!(&bytes[..4], &(seen[4] as f32).to_le_bytes());
                }
                _ => {}
            }
        }
    }
    assert_eq!(seen, [2048; 5]);
}

/// `blitFramebuffer` validation and the texture copy of an unscaled blit; a read buffer of
/// NONE blits no colour.
#[test]
fn webgl_blit_framebuffer_copies_draws_and_validates() {
    let mut h = Gl::new(true);
    let errs = h.eval(r#"
        const src = fbo(gl.RGBA8), dst = fbo(gl.RGBA8), ints = fbo(gl.RGBA8UI);
        gl.bindFramebuffer(gl.READ_FRAMEBUFFER, src);
        gl.bindFramebuffer(gl.DRAW_FRAMEBUFFER, dst);
        const blit = (s, d, mask, filter) => gl.blitFramebuffer(...s, ...d, mask, filter);
        step("filter", () => blit([0, 0, 4, 4], [0, 0, 4, 4], gl.COLOR_BUFFER_BIT, gl.LINEAR_MIPMAP_LINEAR));
        step("mask", () => blit([0, 0, 4, 4], [0, 0, 4, 4], 0x10, gl.NEAREST));
        step("linear depth", () => blit([0, 0, 4, 4], [0, 0, 4, 4], gl.DEPTH_BUFFER_BIT, gl.LINEAR));
        step("copy", () => blit([0, 0, 4, 4], [0, 0, 4, 4], gl.COLOR_BUFFER_BIT, gl.NEAREST));
        gl.bindFramebuffer(gl.READ_FRAMEBUFFER, ints);
        step("int to float", () => blit([0, 0, 4, 4], [0, 0, 4, 4], gl.COLOR_BUFFER_BIT, gl.NEAREST));
        gl.readBuffer(gl.NONE);
        step("none", () => blit([0, 0, 4, 4], [0, 0, 4, 4], gl.COLOR_BUFFER_BIT, gl.NEAREST));
        errs.join(",")
    "#);
    assert_eq!(errs, "filter=1280,mask=1281,linear depth=1282,copy=0,int to float=1282,none=0", "blit errors");
    let rec = h.record();
    let copies: Vec<_> = rec.texture_copies.iter()
        .filter(|c| matches!((c.src, c.dst), (GpuTextureCopyEndpoint::Texture { .. }, GpuTextureCopyEndpoint::Texture { .. })))
        .collect();
    assert_eq!(copies.len(), 1, "only the unscaled blit is a copy");
    assert_eq!(copies[0].extent, [4, 4, 1], "the whole rectangle copies");
}

/// The blit quad: with a program that has its sampler, a scaled and mirrored blit draws six
/// vertices under the scissor box and samples the read texture.
#[test]
fn webgl_scaled_blit_draws_a_quad() {
    let mut h = Gl::new(true);
    let uniform = |name: &str, var_type, byte_offset, sampler_slot| WebGlActiveUniform {
        name: name.into(), location: 0, var_type, size: 1, byte_offset, array_stride: 0, matrix_stride: 0,
        block_index: -1, sampler_slot,
    };
    let mut refl = reflection(vec![
        uniform("u_mpBlitDst", GpuShaderVarType::Vec4, 0, None),
        uniform("u_mpBlitSrc", GpuShaderVarType::Vec4, 16, None),
        uniform("u_mpBlitTex", GpuShaderVarType::Sampler2d, 0, Some(1)),
    ], vec![]);
    refl.default_uniform_block_bytes = 32;
    let errs = h.eval(r#"
        const src = fbo(gl.RGBA8), dst = fbo(gl.RGBA8);
        gl.bindFramebuffer(gl.READ_FRAMEBUFFER, src);
        gl.bindFramebuffer(gl.DRAW_FRAMEBUFFER, dst);
        gl.enable(gl.SCISSOR_TEST);
        gl.scissor(1, 1, 2, 2);
        errs.join(",")
    "#);
    assert_eq!(errs, "", "setup");
    h.backend.set_next_webgl_reflection(Ok(refl));
    assert_eq!(h.eval("step('blit', () => gl.blitFramebuffer(0, 0, 4, 4, 4, 0, 0, 2, gl.COLOR_BUFFER_BIT, gl.LINEAR)); errs.join(',')"), "blit=0");
    let rec = h.record();
    let pass = passes(&rec).find_map(|p| match p {
        GpuCommand::RenderPass { label: Some(l), commands, color_attachments, .. } if l == "webgl-blit" => Some((commands, color_attachments)),
        _ => None,
    }).expect("a blit pass");
    assert_eq!(pass.1.len(), 1, "one draw buffer");
    assert!(pass.0.iter().any(|c| matches!(c, GpuRenderPassCmd::Draw { vertex_count: 6, .. })), "a quad");
    assert!(pass.0.iter().any(|c| matches!(c, GpuRenderPassCmd::SetScissorRect { x: 1, y: 1, width: 2, height: 2 })), "the scissor box");
    let sampled: Vec<GpuTextureId> = pass.0.iter().flat_map(|c| match c {
        GpuRenderPassCmd::SetBindings(b) => b.iter().filter_map(|b| match b {
            GpuResourceBinding::Texture { texture, binding: 1, .. } => Some(*texture),
            _ => None,
        }).collect(),
        _ => Vec::new(),
    }).collect();
    assert_eq!(sampled.len(), 1, "the read texture is sampled in place");
    assert!(!pass.1.iter().any(|a| a.target == GpuRenderTarget::Texture { texture: sampled[0], mip_level: 0, array_layer: 0 }),
        "the source is not the target");
}

/// readPixels: a skip past an implicit row length, a pack offset that is no whole element,
/// and a default read buffer of NONE (which readPixels and copyTexImage2D refuse).
#[test]
fn webgl_read_pixels_pack_rules_and_default_read_buffer() {
    let mut h = Gl::new(true);
    let errs = h.eval(r#"
        const px = new Uint8Array(64);
        gl.pixelStorei(gl.PACK_SKIP_PIXELS, 1);
        step("skip", () => gl.readPixels(0, 0, 2, 2, gl.RGBA, gl.UNSIGNED_BYTE, px));
        gl.pixelStorei(gl.PACK_ROW_LENGTH, 3);
        step("skip in row", () => gl.readPixels(0, 0, 2, 2, gl.RGBA, gl.UNSIGNED_BYTE, px));
        gl.pixelStorei(gl.PACK_SKIP_PIXELS, 0);
        gl.pixelStorei(gl.PACK_ROW_LENGTH, 0);
        const fb = fbo(gl.R32UI);
        gl.bindBuffer(gl.PIXEL_PACK_BUFFER, gl.createBuffer());
        gl.bufferData(gl.PIXEL_PACK_BUFFER, 64, gl.STREAM_READ);
        step("unaligned", () => gl.readPixels(0, 0, 1, 1, gl.RGBA_INTEGER, gl.UNSIGNED_INT, 2));
        step("aligned", () => gl.readPixels(0, 0, 1, 1, gl.RGBA_INTEGER, gl.UNSIGNED_INT, 4));
        gl.bindBuffer(gl.PIXEL_PACK_BUFFER, null);
        gl.bindFramebuffer(gl.FRAMEBUFFER, null);
        gl.readBuffer(gl.NONE);
        const none = gl.getParameter(gl.READ_BUFFER) === gl.NONE;
        step("none", () => gl.readPixels(0, 0, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, px));
        gl.bindTexture(gl.TEXTURE_2D, gl.createTexture());
        step("copy none", () => gl.copyTexImage2D(gl.TEXTURE_2D, 0, gl.RGBA, 0, 0, 2, 2, 0));
        gl.readBuffer(gl.BACK);
        step("back", () => gl.readPixels(0, 0, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, px));
        errs.join(",") + ",query=" + none + "," + (gl.getParameter(gl.READ_BUFFER) === gl.BACK)
    "#);
    assert_eq!(errs, "skip=1282,skip in row=0,unaligned=1282,aligned=0,none=1282,copy none=1282,back=0,query=true,true", "readPixels rules");
}

/// Uploads: the view kind matches the type, a pack buffer is WebGL 2 only and never flipped,
/// texSubImage needs pixels and a defined level and stays in bounds, a null texImage2D zeros a
/// level it redefines in place, a texImage3D of level 1 keeps level 0, and compressed data is
/// exactly the level's blocks.
#[test]
fn webgl_upload_views_levels_and_compressed_sizes() {
    let mut h = Gl::new(true);
    let errs = h.eval(r#"
        const t2 = gl.TEXTURE_2D;
        gl.bindTexture(t2, gl.createTexture());
        step("half u16", () => gl.texImage2D(t2, 0, gl.R16F, 1, 1, 0, gl.RED, gl.HALF_FLOAT, new Uint16Array(1)));
        step("half f32", () => gl.texImage2D(t2, 0, gl.R16F, 1, 1, 0, gl.RED, gl.HALF_FLOAT, new Float32Array(1)));
        step("byte i8", () => gl.texImage2D(t2, 0, gl.RGBA8, 2, 2, 0, gl.RGBA, gl.UNSIGNED_BYTE, new Int8Array(16)));
        step("rgba", () => gl.texImage2D(t2, 0, gl.RGBA8, 2, 2, 0, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(16).fill(7)));
        step("sub null", () => gl.texSubImage2D(t2, 0, 0, 0, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, null));
        step("sub level 1", () => gl.texSubImage2D(t2, 1, 0, 0, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(4)));
        step("sub outside", () => gl.texSubImage2D(t2, 0, 1, 1, 2, 1, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(8)));
        step("null image", () => gl.texImage2D(t2, 0, gl.RGBA8, 2, 2, 0, gl.RGBA, gl.UNSIGNED_BYTE, null));
        gl.bindBuffer(gl.PIXEL_UNPACK_BUFFER, gl.createBuffer());
        gl.bufferData(gl.PIXEL_UNPACK_BUFFER, 64, gl.STATIC_DRAW);
        gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, true);
        step("pbo flip", () => gl.texSubImage2D(t2, 0, 0, 0, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, 0));
        gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, false);
        step("pbo", () => gl.texSubImage2D(t2, 0, 0, 0, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, 0));
        gl.bindBuffer(gl.PIXEL_UNPACK_BUFFER, null);
        const t3 = gl.TEXTURE_3D;
        gl.bindTexture(t3, gl.createTexture());
        step("3d level 0", () => gl.texImage3D(t3, 0, gl.RGBA8, 4, 4, 4, 0, gl.RGBA, gl.UNSIGNED_BYTE, null));
        step("3d level 1", () => gl.texImage3D(t3, 1, gl.RGBA8, 2, 2, 2, 0, gl.RGBA, gl.UNSIGNED_BYTE, null));
        step("3d sub 0", () => gl.texSubImage3D(t3, 0, 3, 3, 3, 1, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(4)));
        step("3d sub 2", () => gl.texSubImage3D(t3, 2, 0, 0, 0, 1, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(4)));
        const dxt1 = gl.getExtension("WEBGL_compressed_texture_s3tc").COMPRESSED_RGBA_S3TC_DXT1_EXT;
        gl.bindTexture(t2, gl.createTexture());
        step("dxt1 short", () => gl.compressedTexImage2D(t2, 0, dxt1, 4, 4, 0, new Uint8Array(7)));
        step("dxt1", () => gl.compressedTexImage2D(t2, 0, dxt1, 4, 4, 0, new Uint8Array(8)));
        const view = new Uint16Array(new ArrayBuffer(24), 4, 8);
        step("view", () => gl.compressedTexImage2D(t2, 0, dxt1, 4, 4, 0, view, 2, 4));
        step("negative", () => gl.compressedTexImage2D(t2, 0, dxt1, 4, 4, 0, view, -1, 4));
        step("dxt1 sub level 1", () => gl.compressedTexSubImage2D(t2, 1, 0, 0, 2, 2, dxt1, new Uint8Array(8)));
        step("dxt1 sub", () => gl.compressedTexSubImage2D(t2, 0, 0, 0, 4, 4, dxt1, new Uint8Array(8)));
        errs.join(",")
    "#);
    assert_eq!(errs, "half u16=0,half f32=1282,byte i8=1282,rgba=0,sub null=1281,sub level 1=1282,sub outside=1281,\
        null image=0,pbo flip=1282,pbo=0,3d level 0=0,3d level 1=0,3d sub 0=0,3d sub 2=1282,\
        dxt1 short=1281,dxt1=0,view=0,negative=1281,dxt1 sub level 1=1282,dxt1 sub=0", "upload rules");
    let rec = h.record();
    let rgba = rec.texture_writes.iter().position(|w| w.data.len() == 16 && w.data.iter().all(|&b| b == 7)).expect("the RGBA upload");
    assert!(rec.texture_writes[rgba + 1..].iter().any(|w| w.data.len() == 16 && w.data.iter().all(|&b| b == 0)
        && w.dst.texture == rec.texture_writes[rgba].dst.texture), "a null texImage2D of the same size zeros the level");

    let mut gl1 = Gl::new(false);
    let errs = gl1.eval(r#"
        gl.bindTexture(gl.TEXTURE_2D, gl.createTexture());
        let typeError = false;
        try { gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, 1, 1, 0, gl.RGBA, gl.UNSIGNED_BYTE, 0); }
        catch (e) { typeError = e instanceof TypeError; }
        [typeError, gl.getError()].join(",")
    "#);
    assert_eq!(errs, "true,0", "the WebGL 1 overload rejects numeric offsets during WebIDL conversion");
}

#[test]
fn shared_exponent_renderability_and_color_masks() {
    let mut h = Gl::new(true);
    let result = h.eval(r#"
        fbo(gl.RGB9_E5);
        const checks = [gl.checkFramebufferStatus(gl.FRAMEBUFFER) === gl.FRAMEBUFFER_INCOMPLETE_ATTACHMENT];
        checks.push(gl.getExtension("WEBGL_render_shared_exponent") !== null);
        checks.push(gl.checkFramebufferStatus(gl.FRAMEBUFFER) === gl.FRAMEBUFFER_COMPLETE);
        gl.colorMask(true, true, true, false);
        gl.clear(gl.COLOR_BUFFER_BIT);
        checks.push(gl.getError() === gl.INVALID_OPERATION);
        gl.clearBufferfv(gl.COLOR, 0, [0, 0, 0, 1]);
        checks.push(gl.getError() === gl.INVALID_OPERATION);
        gl.drawBuffers([gl.NONE]);
        gl.clear(gl.COLOR_BUFFER_BIT);
        checks.push(gl.getError() === gl.NO_ERROR);
        gl.drawBuffers([gl.COLOR_ATTACHMENT0]);
        gl.colorMask(true, true, true, true);
        gl.clear(gl.COLOR_BUFFER_BIT);
        checks.push(gl.getError() === gl.NO_ERROR);
        checks.join()
    "#);
    assert_eq!(result, "true,true,true,true,true,true,true");
}

#[test]
fn image_source_can_be_taller_than_the_destination_limit() {
    let mut h = Gl::with_limits(true, GpuLimits { max_texture_dim_2d: 64, ..GpuLimits::DEFAULT });
    let errors = h.eval(r#"
        const t = gl.TEXTURE_2D_ARRAY;
        gl.bindTexture(t, gl.createTexture());
        const data = new Uint8Array(8 * 72 * 4);
        data[data.length - 1] = 123;
        const img = { width: 8, height: 72, data };
        step("storage", () => gl.texStorage3D(t, 1, gl.RGBA8, 8, 8, 9));
        step("layers", () => gl.texSubImage3D(t, 0, 0, 0, 0, 8, 8, 9, gl.RGBA, gl.UNSIGNED_BYTE, img));
        img.height--;
        step("short", () => gl.texSubImage3D(t, 0, 0, 0, 0, 8, 8, 9, gl.RGBA, gl.UNSIGNED_BYTE, img));
        errs.join(",")
    "#);
    assert_eq!(errors, "storage=0,layers=0,short=1282");
    let record = h.record();
    let upload = record.texture_writes.last().unwrap();
    assert_eq!(upload.layout.depth_or_array_layers, 9);
    assert_eq!(upload.data.last(), Some(&123));
}

#[test]
fn etc1_whole_images_accept_partial_blocks_and_reject_subimages() {
    let mut gl = Gl::new(false);
    let errors = gl.eval(r#"
        const t = gl.TEXTURE_2D;
        gl.bindTexture(t, gl.createTexture());
        const data = new Uint8Array(16);
        step("disabled", () => gl.compressedTexImage2D(t, 0, 0x8D64, 5, 3, 0, data));
        const f = gl.getExtension("WEBGL_compressed_texture_etc1").COMPRESSED_RGB_ETC1_WEBGL;
        step("short", () => gl.compressedTexImage2D(t, 0, f, 5, 3, 0, data.subarray(0, 8)));
        step("image", () => gl.compressedTexImage2D(t, 0, f, 5, 3, 0, data));
        step("sub", () => gl.compressedTexSubImage2D(t, 0, 0, 0, 5, 3, f, data));
        errs.join(",")
    "#);
    assert_eq!(errors, "disabled=1280,short=1281,image=0,sub=1282");
    let pixels = [2, 2, 2, 255].repeat(15);
    assert_eq!(gl.record().texture_writes.iter().filter(|w| w.data == pixels).count(), 1);
}

/// Each family has its own size and sub-image rules, and storage starts as zeroed blocks.
#[test]
fn compressed_formats_follow_their_own_block_rules() {
    let mut gl = Gl::new(true);
    let errors = gl.eval(r#"
        const t = gl.TEXTURE_2D;
        const ext = (name) => gl.getExtension("WEBGL_compressed_texture_" + name);
        const etc = ext("etc").COMPRESSED_RGB8_ETC2, pvr = ext("pvrtc").COMPRESSED_RGBA_PVRTC_4BPPV1_IMG;
        const astc = ext("astc"), a = astc.COMPRESSED_RGBA_ASTC_6x5_KHR;
        const bc7 = gl.getExtension("EXT_texture_compression_bptc").COMPRESSED_RGBA_BPTC_UNORM_EXT;
        const fresh = () => gl.bindTexture(t, gl.createTexture());
        const image = (f, w, h, n) => gl.compressedTexImage2D(t, 0, f, w, h, 0, new Uint8Array(n));
        const sub = (f, x, y, w, h, n) => gl.compressedTexSubImage2D(t, 0, x, y, w, h, f, new Uint8Array(n));
        fresh();
        step("etc", () => image(etc, 6, 6, 32));
        step("etc corner", () => sub(etc, 4, 4, 2, 2, 8));
        step("etc unaligned", () => sub(etc, 2, 0, 4, 4, 8));
        fresh();
        step("bc7 partial", () => image(bc7, 6, 4, 32));
        step("bc7", () => image(bc7, 8, 4, 32));
        fresh();
        step("astc", () => image(a, 13, 6, 96));
        step("astc edge", () => sub(a, 12, 5, 1, 1, 16));
        step("astc unaligned", () => sub(a, 4, 0, 6, 5, 16));
        fresh();
        step("pvrtc npot", () => image(pvr, 12, 8, 48));
        step("pvrtc", () => image(pvr, 4, 4, 32));
        step("pvrtc level", () => sub(pvr, 0, 0, 4, 4, 32));
        step("pvrtc part", () => sub(pvr, 0, 0, 4, 2, 32));
        fresh();
        step("storage", () => gl.texStorage2D(t, 1, a, 7, 3));
        step("3d", () => gl.texStorage3D(gl.TEXTURE_3D, 1, a, 6, 5, 1));
        errs.join(",") + " " + astc.getSupportedProfiles()
    "#);
    assert_eq!(errors, "etc=0,etc corner=0,etc unaligned=1282,bc7 partial=1282,bc7=0,astc=0,astc edge=0,astc unaligned=1282,\
        pvrtc npot=1282,pvrtc=0,pvrtc level=0,pvrtc part=1282,storage=0,3d=1282 ldr");
    let magenta = [255, 0, 255, 255].repeat(21);
    assert!(gl.record().texture_writes.iter().any(|w| w.data == magenta), "a zeroed ASTC block is the error colour");
}

#[test]
fn pvrtc_storage_requires_square_power_of_two_levels() {
    let mut gl = Gl::new(true);
    let errors = gl.eval(r#"
        const f = gl.getExtension("WEBGL_compressed_texture_pvrtc").COMPRESSED_RGBA_PVRTC_4BPPV1_IMG;
        const t = gl.TEXTURE_2D, a = gl.TEXTURE_2D_ARRAY;
        gl.bindTexture(t, gl.createTexture());
        step("bad grid", () => gl.texStorage2D(t, 1, f, 20, 16));
        step("rectangle", () => gl.texStorage2D(t, 1, f, 16, 8));
        step("npot", () => gl.texStorage2D(t, 1, f, 20, 20));
        step("square", () => gl.texStorage2D(t, 1, f, 16, 16));
        gl.bindTexture(a, gl.createTexture());
        step("bad array", () => gl.texStorage3D(a, 1, f, 20, 16, 2));
        step("array", () => gl.texStorage3D(a, 1, f, 16, 16, 2));
        errs.join(",")
    "#);
    assert_eq!(errors, "bad grid=1282,rectangle=1282,npot=1282,square=0,bad array=1282,array=0");
}

#[test]
fn dxt1_storage_starts_with_opaque_black_at_every_level_and_layer() {
    let mut gl = Gl::new(true);
    let errors = gl.eval(r#"
        const bc = gl.getExtension("WEBGL_compressed_texture_s3tc");
        const srgb = gl.getExtension("WEBGL_compressed_texture_s3tc_srgb");
        const t = gl.TEXTURE_2D_ARRAY;
        for (const f of [bc.COMPRESSED_RGB_S3TC_DXT1_EXT, srgb.COMPRESSED_SRGB_ALPHA_S3TC_DXT1_EXT]) {
            gl.bindTexture(t, gl.createTexture());
            step("storage", () => gl.texStorage3D(t, 3, f, 4, 4, 2));
        }
        errs.join(",")
    "#);
    assert_eq!(errors, "storage=0,storage=0");
    let record = gl.record();
    let writes: Vec<_> = record.texture_writes.iter().filter(|w| w.layout.depth_or_array_layers == 2).collect();
    assert_eq!(writes.len(), 6);
    for w in writes {
        let side = 4 >> w.dst.mip_level;
        assert_eq!(w.data, [0, 0, 0, 255].repeat(side * side * 2));
    }
}

/// copyTexImage2D checks before it redefines the level: a class mismatch or a feedback loop
/// leaves the 4x4 level as it was. A source rectangle partly outside the framebuffer zeros
/// the reused level before copying the rest.
#[test]
fn webgl_copy_tex_image_checks_before_redefining() {
    let mut h = Gl::new(true);
    let errs = h.eval(r#"
        const t2 = gl.TEXTURE_2D;
        const dst = gl.createTexture();
        gl.bindTexture(t2, dst);
        gl.texImage2D(t2, 0, gl.RGBA8, 4, 4, 0, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(64));
        fbo(gl.R32UI);
        gl.bindTexture(t2, dst);
        step("class", () => gl.copyTexImage2D(t2, 0, gl.RGBA, 0, 0, 2, 2, 0));
        const loop = gl.createFramebuffer();
        gl.bindFramebuffer(gl.FRAMEBUFFER, loop);
        gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, t2, dst, 0);
        step("feedback", () => gl.copyTexImage2D(t2, 0, gl.RGBA, 0, 0, 2, 2, 0));
        step("still 4x4", () => gl.texSubImage2D(t2, 0, 2, 2, 2, 2, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(16)));
        gl.bindFramebuffer(gl.FRAMEBUFFER, null);
        step("partly outside", () => gl.copyTexImage2D(t2, 0, gl.RGBA, -1, 0, 4, 4, 0));
        errs.join(",")
    "#);
    assert_eq!(errs, "class=1282,feedback=1282,still 4x4=0,partly outside=0", "copyTexImage2D rules");
    let rec = h.record();
    let zero = rec.texture_writes.iter().rposition(|w| w.data.len() == 64 && w.data.iter().all(|&b| b == 0) && w.dst.origin == [0, 0, 0])
        .expect("the reused level is zeroed");
    assert!(rec.texture_writes[zero + 1..].iter().any(|w| w.layout.width == 3 && w.dst.origin[0] == 1),
        "the clipped 3-pixel-wide copy lands one pixel in");
}

/// copyBufferSubData within an element buffer updates the indices a converted draw reads.
#[test]
fn webgl_copy_buffer_sub_data_updates_the_index_shadow() {
    let mut h = Gl::new(true);
    let errs = h.eval(r#"
        link();
        gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, gl.createBuffer());
        gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, new Uint8Array([2, 1, 0, 0, 0, 0]), gl.STATIC_DRAW);
        const e = gl.ELEMENT_ARRAY_BUFFER;
        step("copy", () => gl.copyBufferSubData(e, e, 0, 3, 3));
        step("draw", () => gl.drawElements(gl.TRIANGLES, 3, gl.UNSIGNED_BYTE, 3));
        gl.flush();
        errs.join(",")
    "#);
    assert_eq!(errs, "copy=0,draw=0", "copy and draw");
    let want: Vec<u8> = [2u32, 1, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
    assert!(h.record().buffer_writes.iter().any(|(_, _, data)| *data == want), "the draw reads the copied indices");
}

#[test]
fn occlusion_rollover_reports_quota_and_recovers_after_query_deletion() {
    let mut h = Gl::with_limits(true, GpuLimits { max_buffers_per_origin: 1, ..GpuLimits::DEFAULT });
    h.backend.set_next_webgl_reflection(Ok(reflection(vec![], vec![])));
    assert_eq!(h.eval(r#"
        link();
        const target = gl.ANY_SAMPLES_PASSED;
        const q = gl.createQuery();
        function draw() { gl.drawArrays(gl.TRIANGLES, 0, 3); }
        gl.beginQuery(target, q);
        for (let i = 0; i < 512; ++i) { draw(); gl.flush(); }
        errs.push(gl.getError());
        for (let i = 0; i < 2; ++i) { draw(); errs.push(gl.getError() === gl.OUT_OF_MEMORY); }
        gl.endQuery(target);
        gl.deleteQuery(q);
        gl.beginQuery(target, gl.createQuery());
        draw();
        gl.endQuery(target);
        gl.flush();
        errs.push(gl.getError());
        errs.join(",")
    "#), "0,true,true,0");
    let mut samples = 0;
    for cmd in passes(&h.record()) {
        let GpuCommand::RenderPass { commands, .. } = cmd else { unreachable!() };
        let mut active = false;
        for cmd in commands {
            match cmd {
                GpuRenderPassCmd::BeginOcclusionQuery { .. } => active = true,
                GpuRenderPassCmd::EndOcclusionQuery => active = false,
                GpuRenderPassCmd::Draw { .. } => { assert!(active); samples += 1; }
                _ => {}
            }
        }
        assert!(!active);
    }
    assert_eq!(samples, 513);
}

#[test]
fn webgl_buffers_survive_only_while_reachable() {
    let mut h = Gl::with_limits(true, GpuLimits { max_buffers_per_origin: 2, ..GpuLimits::DEFAULT });
    let initial = h.backend.stats_snapshot().total_vram_bytes;
    assert_eq!(h.eval(r#"
        const vao = gl.createVertexArray();
        gl.bindVertexArray(vao);
        gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer());
        gl.bufferData(gl.ARRAY_BUFFER, 32, gl.STATIC_DRAW);
        gl.vertexAttribPointer(0, 4, gl.FLOAT, false, 0, 0);
        gl.bindVertexArray(null);
        gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer());
        gl.bufferData(gl.ARRAY_BUFFER, 64, gl.STATIC_DRAW);
        const live = gl.getParameter(gl.ARRAY_BUFFER_BINDING);
        gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer());
        gl.bufferData(gl.ARRAY_BUFFER, 16, gl.STATIC_DRAW);
        errs.push(gl.getError() === gl.OUT_OF_MEMORY, gl.isBuffer(live));
        gl.deleteBuffer(live);
        for (let i = 0; i < 3; ++i) {
            gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer());
            gl.bufferData(gl.ARRAY_BUFFER, 16, gl.STATIC_DRAW);
            errs.push(gl.getError() === gl.NO_ERROR);
        }
        gl.bindBuffer(gl.ARRAY_BUFFER, null);
        errs.join(",")
    "#), "true,true,true,true,true");
    h.js.collect_garbage(Some(&mut h.host));
    assert_eq!(h.backend.stats_snapshot().total_vram_bytes, initial + 32);
    assert_eq!(h.eval(r#"
        gl.bindVertexArray(vao);
        gl.isBuffer(gl.getVertexAttrib(0, gl.VERTEX_ATTRIB_ARRAY_BUFFER_BINDING))
    "#), "true");
    h.eval("gl.deleteVertexArray(vao)");
    h.js.collect_garbage(Some(&mut h.host));
    assert_eq!(h.backend.stats_snapshot().total_vram_bytes, initial);
}

#[test]
fn bound_and_attached_objects_keep_their_wrappers_through_a_collection() {
    let mut h = Gl::new(true);
    h.eval(r#"
        const tag = (o, name) => { o.tag = name; return o; };
        (() => {
            const buffer = name => tag(gl.createBuffer(), name);
            gl.bindBuffer(gl.ARRAY_BUFFER, buffer("default attrib"));
            gl.vertexAttribPointer(1, 4, gl.FLOAT, false, 0, 0);
            gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, buffer("default index"));
            gl.bindVertexArray(tag(gl.createVertexArray(), "vao"));
            gl.bindBuffer(gl.ARRAY_BUFFER, buffer("vao attrib"));
            gl.vertexAttribPointer(1, 4, gl.FLOAT, false, 0, 0);
            gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, buffer("vao index"));
            gl.bindBuffer(gl.ARRAY_BUFFER, null);
            gl.bindBufferBase(gl.UNIFORM_BUFFER, 2, buffer("uniform"));
            gl.bindTransformFeedback(gl.TRANSFORM_FEEDBACK, tag(gl.createTransformFeedback(), "feedback"));
            gl.bindBufferBase(gl.TRANSFORM_FEEDBACK_BUFFER, 1, buffer("captured"));
            gl.bindTexture(gl.TEXTURE_2D, tag(gl.createTexture(), "texture"));
            gl.bindSampler(0, tag(gl.createSampler(), "sampler"));
            gl.bindRenderbuffer(gl.RENDERBUFFER, tag(gl.createRenderbuffer(), "renderbuffer"));
            gl.bindFramebuffer(gl.FRAMEBUFFER, tag(gl.createFramebuffer(), "framebuffer"));
            gl.beginQuery(gl.ANY_SAMPLES_PASSED, tag(gl.createQuery(), "query"));
            gl.getAttachedShaders(tag(link(), "program")).forEach(s => tag(s, "shader"));
        })();
    "#);
    h.js.collect_garbage(Some(&mut h.host));
    assert_eq!(h.eval(r#"
        const attrib = () => gl.getVertexAttrib(1, gl.VERTEX_ATTRIB_ARRAY_BUFFER_BINDING);
        const get = name => gl.getParameter(gl[name]);
        const found = [get("VERTEX_ARRAY_BINDING"), attrib(), get("ELEMENT_ARRAY_BUFFER_BINDING"),
            gl.getIndexedParameter(gl.UNIFORM_BUFFER_BINDING, 2), get("TRANSFORM_FEEDBACK_BINDING"),
            gl.getIndexedParameter(gl.TRANSFORM_FEEDBACK_BUFFER_BINDING, 1), get("TEXTURE_BINDING_2D"),
            get("SAMPLER_BINDING"), get("RENDERBUFFER_BINDING"), get("FRAMEBUFFER_BINDING"),
            gl.getQuery(gl.ANY_SAMPLES_PASSED, gl.CURRENT_QUERY), get("CURRENT_PROGRAM"),
            ...gl.getAttachedShaders(get("CURRENT_PROGRAM"))];
        gl.bindVertexArray(null);
        found.push(attrib(), get("ELEMENT_ARRAY_BUFFER_BINDING"));
        found.map(o => o.tag).join(",")
    "#), "vao,vao attrib,vao index,uniform,feedback,captured,texture,sampler,renderbuffer,framebuffer,query,program,\
          shader,shader,default attrib,default index");
}

#[test]
fn an_ended_object_never_names_the_one_made_after_it() {
    let mut h = Gl::new(true);
    assert_eq!(h.eval(r#"
        const kinds = ["VertexArray", "Sampler", "TransformFeedback", "Shader", "Program"];
        const make = kind => gl["create" + kind](kind === "Shader" ? gl.VERTEX_SHADER : undefined);
        for (const kind of kinds) {
            const old = make(kind);
            gl["delete" + kind](old);
            const fresh = make(kind);
            if (kind === "VertexArray") gl.bindVertexArray(fresh);
            if (kind === "TransformFeedback") gl.bindTransformFeedback(gl.TRANSFORM_FEEDBACK, fresh);
            errs.push(gl["is" + kind](old), gl["is" + kind](fresh));
            gl["delete" + kind](old);
            errs.push(gl["is" + kind](fresh), gl.getError());
        }
        const program = gl.createProgram();
        const shader = gl.createShader(gl.VERTEX_SHADER);
        gl.deleteShader(shader);
        gl.createShader(gl.VERTEX_SHADER);
        gl.attachShader(program, shader);
        errs.push(gl.getError() === gl.INVALID_VALUE);
        errs.join(",")
    "#), format!("{}true", "false,true,true,0,".repeat(5)));
}

#[test]
fn uniform_locations_outlive_the_ones_a_page_drops() {
    let mut h = Gl::new(true);
    h.backend.set_next_webgl_reflection(Ok(WebGlProgramReflection {
        uniforms: vec![WebGlActiveUniform {
            name: "k".into(), location: 0, var_type: GpuShaderVarType::Float, size: 1,
            byte_offset: 0, array_stride: 0, matrix_stride: 0, block_index: -1, sampler_slot: None,
        }],
        default_uniform_block_bytes: 16,
        ..Default::default()
    }));
    h.eval("const p = link(); const kept = gl.getUniformLocation(p, 'k'); gl.uniform1f(kept, 3);
        for (let i = 0; i < 100; ++i) gl.getUniformLocation(p, 'k');");
    h.js.collect_garbage(Some(&mut h.host));
    assert_eq!(h.eval("const later = gl.getUniformLocation(p, 'k'); gl.uniform1f(later, 5);
        const seen = gl.getUniform(p, kept); gl.uniform1f(kept, 7);
        [seen, gl.getUniform(p, later), gl.getError()].join(',')"), "5,7,0");
}

#[test]
fn indexed_draw_buffer_state_and_webidl_properties() {
    let mut h = Gl::new(true);
    assert_eq!(h.eval(r#"
        const ext = gl.getExtension("OES_draw_buffers_indexed");
        ext.enableiOES(gl.BLEND, 1);
        ext.colorMaskiOES(1, false, true, false, true);
        ext.blendEquationiOES(1, gl.FUNC_SUBTRACT);
        let result = [gl.isEnabled(gl.BLEND), gl.getIndexedParameter(gl.BLEND_EQUATION_RGB, 1) === gl.FUNC_SUBTRACT,
                      gl.getIndexedParameter(gl.COLOR_WRITEMASK, 1).join("/")];
        gl.disable(gl.BLEND);
        gl.colorMask(true, true, true, true);
        gl.blendEquation(gl.FUNC_ADD);
        result.push(gl.getIndexedParameter(gl.BLEND_EQUATION_RGB, 1) === gl.FUNC_ADD, gl.getIndexedParameter(gl.COLOR_WRITEMASK, 1).join("/"));
        ext.enableiOES(gl.BLEND, gl.getParameter(gl.MAX_DRAW_BUFFERS));
        result.push(gl.getError(), "FLOAT_MAT3X2" in gl, gl.FLOAT_MAT3x2 === 0x8B67);
        let found = false;
        for (const key in gl) { if (key === "bindBuffer") found = true; }
        result.push(found);
        result.join(",")
    "#), "false,true,false/true/false/true,true,true/true/true/true,1281,false,true,true");
}

#[test]
fn webgl_empty_image_bounds_follow_redefinitions() {
    let mut h = Gl::new(false);
    assert_eq!(h.eval(r#"
        const t = gl.TEXTURE_2D, u = gl.UNSIGNED_BYTE;
        gl.bindTexture(t, gl.createTexture());
        const sub = () => gl.texSubImage2D(t, 0, 0, 0, 1, 1, gl.RGBA, u, new Uint8Array(4));
        step("undefined", sub);
        step("empty", () => gl.texImage2D(t, 0, gl.RGBA, 0, 0, 0, gl.RGBA, u, null));
        step("outside", sub);
        step("full", () => gl.texImage2D(t, 0, gl.RGBA, 2, 2, 0, gl.RGBA, u, null));
        step("inside", sub);
        step("empty again", () => gl.texImage2D(t, 0, gl.RGBA, 0, 2, 0, gl.RGBA, u, null));
        step("outside again", sub);
        errs.join(",")
    "#), "undefined=1282,empty=0,outside=1281,full=0,inside=0,empty again=0,outside again=1281");
}

#[test]
fn webidl_buffer_offsets_and_texture_overloads() {
    let mut h = Gl::new(false);
    assert_eq!(h.eval(r#"
        const t = gl.ARRAY_BUFFER;
        gl.bindBuffer(t, gl.createBuffer());
        gl.bufferData(t, 4, gl.STATIC_DRAW);
        for (const n of [NaN, Infinity, -0.5, 2 ** 64, -1, 2 ** 63]) {
            gl.bufferSubData(t, n, new Uint8Array([19]));
            errs.push(gl.getError());
        }
        for (const method of ["texImage2D", "texSubImage2D"]) {
            try { gl[method](gl.TEXTURE_2D, 0, 0, 0, 0, 0, 0, 0); errs.push(false); }
            catch (e) { errs.push(e instanceof TypeError); }
        }
        errs.join(",")
    "#), "0,0,0,0,1281,1281,true,true");
}

#[test]
fn single_element_uniform_arrays_truncate_oversized_uploads() {
    let mut h = Gl::new(true);
    let uniform = |name: &str, location, var_type, byte_offset, array_stride, matrix_stride| WebGlActiveUniform {
        name: name.into(), location, var_type, size: 1, byte_offset, array_stride, matrix_stride,
        block_index: -1, sampler_slot: None,
    };
    let mut refl = reflection(vec![
        uniform("value[0]", 0, GpuShaderVarType::Float, 0, 16, 0),
        uniform("matrix[0]", 1, GpuShaderVarType::Mat2, 16, 32, 16),
        uniform("scalar", 2, GpuShaderVarType::Float, 48, 0, 0),
    ], vec![]);
    refl.default_uniform_block_bytes = 64;
    h.backend.set_next_webgl_reflection(Ok(refl));
    assert_eq!(h.eval(r#"
        const p = link(), loc = n => gl.getUniformLocation(p, n);
        step("array", () => gl.uniform1fv(loc("value[0]"), [7, 8]));
        step("matrix", () => gl.uniformMatrix2fv(loc("matrix[0]"), false, [1,2,3,4,5,6,7,8]));
        step("scalar", () => gl.uniform1fv(loc("scalar"), [7, 8]));
        errs.push(gl.getUniform(p, loc("value[0]")), gl.getUniform(p, loc("matrix[0]")).join("/"));
        errs.join(",")
    "#), "array=0,matrix=0,scalar=1282,7,1/2/3/4");
}

/// Compiles and links stay in the background until a call needs their outcome.
#[test]
fn background_compiles_finish_when_their_outcome_is_needed() {
    let mut gl = Gl::new(true);
    gl.backend.set_background_compiles();
    assert_eq!(gl.eval(r#"
        const vs = gl.createShader(gl.VERTEX_SHADER), fs = gl.createShader(gl.FRAGMENT_SHADER), p = gl.createProgram();
        function build() {
            for (const s of [vs, fs]) { gl.shaderSource(s, "void main(){}"); gl.compileShader(s); }
            gl.linkProgram(p);
        }
        gl.attachShader(p, vs); gl.attachShader(p, fs);
        build();
        gl.getProgramParameter(p, gl.ATTACHED_SHADERS)
    "#), "2");
    assert!(gl.record().webgl_programs.is_empty(), "nothing asked for the program yet");
    assert_eq!(gl.eval("[gl.getProgramParameter(p, gl.LINK_STATUS), gl.getShaderParameter(vs, gl.COMPILE_STATUS)].join()"), "true,true");
    assert_eq!(gl.record().webgl_programs.len(), 1);
    // A relink replaces the current program at once, so drawing never meets a pending one.
    gl.eval("gl.useProgram(p); build()");
    assert_eq!(gl.record().webgl_programs.len(), 2);
    // Superseded and failed links drop their compiles.
    assert_eq!(gl.eval(r#"
        gl.useProgram(null);
        build(); build();
        gl.detachShader(p, fs); gl.linkProgram(p);
        gl.getProgramParameter(p, gl.LINK_STATUS) + " " + gl.getError()
    "#), "false 0");
    assert_eq!(gl.record().webgl_programs.len(), 2);
}

#[test]
fn indexed_bindings_validate_ranges_only_for_non_null_buffers() {
    let mut gl = Gl::new(true);
    assert_eq!(gl.eval(r#"
        const buffer = gl.createBuffer(), target = gl.TRANSFORM_FEEDBACK_BUFFER;
        const get = name => gl.getIndexedParameter(name, 0);
        step("range", () => gl.bindBufferRange(target, 0, buffer, 4, 8));
        step("unaligned", () => gl.bindBufferRange(target, 0, buffer, 1, 8));
        errs.push(get(gl.TRANSFORM_FEEDBACK_BUFFER_BINDING) === buffer,
            get(gl.TRANSFORM_FEEDBACK_BUFFER_START), get(gl.TRANSFORM_FEEDBACK_BUFFER_SIZE));
        step("base", () => gl.bindBufferBase(target, 0, buffer));
        errs.push(get(gl.TRANSFORM_FEEDBACK_BUFFER_START), get(gl.TRANSFORM_FEEDBACK_BUFFER_SIZE));
        const offset = {valueOf() { errs.push("offset"); return -1; }};
        step("null", () => gl.bindBufferRange(target, 0, null, offset, -1));
        errs.push(get(gl.TRANSFORM_FEEDBACK_BUFFER_BINDING) === null);
        errs.join(",")
    "#), "range=0,unaligned=1281,true,4,8,base=0,0,0,offset,null=0,true");
}

#[test]
fn webgl_numeric_overloads_preserve_words_and_matrix_columns() {
    let mut h = Gl::new(true);
    let uniform = |name: &str, location, var_type, byte_offset| WebGlActiveUniform {
        name: name.into(), location, var_type, size: 1, byte_offset,
        array_stride: 0, matrix_stride: 16, block_index: -1, sampler_slot: None,
    };
    let mut refl = reflection(vec![
        uniform("u", 0, GpuShaderVarType::UVec2, 0),
        uniform("b", 1, GpuShaderVarType::BVec3, 16),
        uniform("m", 2, GpuShaderVarType::Mat2x3, 32),
    ], vec![]);
    refl.default_uniform_block_bytes = 64;
    h.backend.set_next_webgl_reflection(Ok(refl));
    assert_eq!(h.eval(r#"
        const p = link(), loc = n => gl.getUniformLocation(p, n);
        const value = n => gl.getUniform(p, loc(n)).join("/");
        gl.uniform2uiv(loc("u"), new Uint32Array([0, 4294967295, 7]), 1);
        gl.uniform3f(loc("b"), -0, -1, 0);
        gl.uniformMatrix2x3fv(loc("m"), true, [0,1,2,3,4,5,6,7], 1, 6);
        gl.vertexAttribI4iv(1, new Int32Array([-1, 0, 1, -2147483648]));
        gl.vertexAttrib2fv(2, {length: 2, 0: 5, 1: 6});
        const attrib = i => gl.getVertexAttrib(i, gl.CURRENT_VERTEX_ATTRIB).join("/");
        [gl.getError(), value("u"), value("b"), value("m"), attrib(1), attrib(2), gl.getError()].join(",")
    "#), "0,4294967295/7,false/true/false,1/3/5/2/4/6,-1/0/1/-2147483648,5/6/0/1,0");
    assert_eq!(h.eval(r#"
        const matrix = loc("m"), view = new Float32Array([0,0,1,2,3,4,5,6,0]).subarray(1);
        let calls = 0;
        const offset = {valueOf() { ++calls; gl.uniform3i(loc("b"), 1, 0, 0); view[1] = 7; return 1; }};
        gl.uniformMatrix2x3fv(matrix, true, view, offset, 6);
        gl.uniform2uiv(loc("u"), new Float32Array([1.5, 2.5]));
        [calls, value("m"), value("u"), value("b"), gl.getError()].join()
    "#), "1,7/3/5/2/4/6,1/2,true/false/false,0");
    let start = std::time::Instant::now();
    assert_eq!(h.eval(r#"
        for (let i = 0; i < 8192; ++i) {
            view[1] = i;
            gl.uniformMatrix2x3fv(matrix, false, view, 1, 6);
        }
        view.fill(0);
        gl.uniformMatrix2x3fv(matrix, false, view, 3, 6);
        [gl.getError(), value("m"), gl.getError()].join()
    "#), "1281,8191/2/3/4/5/6,0");
    println!("8192 typed matrix uploads: {:?}", start.elapsed());
}

#[test]
fn texture_upload_overloads_keep_validation_order_and_array_depth() {
    let mut h = Gl::new(true);
    assert_eq!(h.eval(r#"
        const format = gl.RGBA, ty = gl.UNSIGNED_BYTE;
        step("plane", () => gl.texImage2D(0, -1, format, 2, 2, 0, format, ty, null));
        step("volume", () => gl.texImage3D(0, -1, format, 2, 2, 2, 0, format, ty, null));
        const array = gl.TEXTURE_2D_ARRAY;
        gl.bindTexture(array, gl.createTexture());
        step("array", () => gl.texStorage3D(array, 2, gl.RGBA8, 2, 2, 3));
        const sub = (layer, off) => gl.texSubImage3D(array, 1, 0, 0, layer, 1, 1, 1,
            format, ty, new Uint8Array(8), off);
        step("last", () => sub(2, 4));
        step("past", () => sub(3, 0));
        step("short", () => sub(2, 5));
        errs.join(",")
    "#), "plane=1281,volume=1280,array=0,last=0,past=1281,short=1282");
}

#[test]
fn texture_and_sampler_parameters_remain_independent() {
    let mut h = Gl::new(true);
    assert_eq!(h.eval(r#"
        const t = gl.TEXTURE_2D, sampler = gl.createSampler();
        const aniso = gl.getExtension("EXT_texture_filter_anisotropic").TEXTURE_MAX_ANISOTROPY_EXT;
        gl.bindTexture(t, gl.createTexture());
        gl.bindSampler(0, sampler);
        gl.texParameterf(t, gl.TEXTURE_MIN_LOD, 2.5);
        gl.samplerParameteri(sampler, gl.TEXTURE_MIN_LOD, -2);
        gl.texParameterf(t, aniso, NaN);
        gl.samplerParameterf(sampler, aniso, NaN);
        errs.push(gl.getError(), gl.getParameter(gl.SAMPLER_BINDING) === sampler);
        errs.push(gl.getTexParameter(t, gl.TEXTURE_MIN_LOD), gl.getSamplerParameter(sampler, gl.TEXTURE_MIN_LOD));
        errs.push(gl.getTexParameter(t, aniso), Number.isNaN(gl.getSamplerParameter(sampler, aniso)));
        step("base", () => gl.samplerParameteri(sampler, gl.TEXTURE_BASE_LEVEL, 0));
        errs.join(",")
    "#), "0,true,2.5,-2,16,true,base=1280");
}
