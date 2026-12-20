#![forbid(unsafe_code)]

//! WebGL 2 draw bindings and image-source uploads against `MockGpuBackend`: the texture a
//! sampler's reflected type selects on a unit holding several targets, the size of the buffer
//! range bound for an active uniform block, and explicit-size uploads from image sources.

use std::any::{Any, TypeId};
use std::sync::Arc;

use makepad_js::{GcTracer, HostClassId, HostTraceHook, JsRuntime, JsValue, PropFlags};
use makepad_web_types::{
    GpuCommand, GpuError, GpuRenderPassCmd, GpuResourceBinding, GpuShaderVarType, GpuTextureFormat, GpuTextureViewDimension,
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

    fn last_bindings(&self) -> Vec<GpuResourceBinding> {
        let rec = self.backend.snapshot_record();
        let last = rec.submitted_commands.iter().rev().find_map(|c| match c {
            GpuCommand::RenderPass { commands, .. } => commands.iter().rev().find_map(|cmd| match cmd {
                GpuRenderPassCmd::SetBindings(b) => Some(b.clone()),
                _ => None,
            }),
            _ => None,
        });
        last.expect("a submitted SetBindings")
    }

    fn last_texture_dims(&self) -> Vec<GpuTextureViewDimension> {
        self.last_bindings()
            .iter()
            .filter_map(|b| match b {
                GpuResourceBinding::Texture { dimension, .. } => Some(*dimension),
                _ => None,
            })
            .collect()
    }
}

fn reflection(uniforms: Vec<WebGlActiveUniform>, uniform_blocks: Vec<WebGlActiveUniformBlock>) -> WebGlProgramReflection {
    WebGlProgramReflection {
        version: WebGlShaderVersion::Es300,
        uniforms,
        uniform_blocks,
        frag_output_mask: 0b0001,
        ..Default::default()
    }
}

#[test]
fn draw_pipelines_overlap_until_an_observation_and_reuse_their_results() {
    let mut h = Gl2::new();
    h.backend.set_background_compiles();
    h.backend.set_next_webgl_reflection(Ok(reflection(vec![], vec![])));
    h.eval("link(); gl.drawArrays(gl.TRIANGLES, 0, 3);");
    h.backend.set_next_webgl_reflection(Ok(reflection(vec![], vec![])));
    h.eval(r#"
        link();
        function batch() {
            for (let i = 0; i < 128; ++i) {
                gl.drawArrays(gl.TRIANGLES, 0, 3);
                gl.drawArrays(gl.LINES, 0, 2);
            }
        }
        batch();
    "#);
    let pending = h.backend.snapshot_record();
    assert_eq!(pending.peak_pending_render_pipelines, 3);
    assert!(pending.render_pipelines.is_empty());
    assert!(pending.submitted_commands.is_empty());
    assert_eq!(h.eval("gl.getError()"), "0");
    assert_eq!(h.backend.snapshot_record().render_pipelines.len(), 3);
    h.eval("batch(); gl.flush()");
    let done = h.backend.snapshot_record();
    assert_eq!(done.render_pipelines.len(), 3);
    let [GpuCommand::RenderPass { commands, .. }] = done.submitted_commands.as_slice() else { panic!("one pass") };
    assert_eq!(commands.iter().filter(|c| matches!(c, GpuRenderPassCmd::Draw { .. })).count(), 513);
}

#[test]
fn pipeline_cache_tracks_effective_depth_stencil_and_strip_formats() {
    use makepad_web_types::{GpuCompareFunction, GpuIndexFormat};

    let mut h = Gl2::new();
    h.backend.set_next_webgl_reflection(Ok(reflection(vec![], vec![])));
    h.eval("link()");
    // Depth testing is off and the default framebuffer has no stencil buffer.
    let start = std::time::Instant::now();
    assert_eq!(h.eval(r#"
        for (let i = 0; i < 64; ++i) {
            gl.depthFunc(i & 1 ? gl.GREATER : gl.LESS);
            gl.depthMask(!!(i & 2));
            if (i & 4) gl.enable(gl.STENCIL_TEST); else gl.disable(gl.STENCIL_TEST);
            gl.stencilFunc(gl.NEVER, 0, i);
            gl.stencilMask(63 - i);
            gl.drawArrays(gl.TRIANGLES, 0, 3);
        }
        gl.getError()
    "#), "0");
    println!("64 draws with inactive state: {:?}", start.elapsed());
    let inactive = h.backend.snapshot_record();
    assert_eq!(inactive.render_pipelines.len(), 1);
    let depth = inactive.render_pipelines[0].depth_stencil.unwrap();
    assert_eq!(depth.depth_compare, GpuCompareFunction::Always);
    assert!(!depth.depth_write_enabled);

    assert_eq!(h.eval(r#"
        gl.enable(gl.DEPTH_TEST);
        gl.drawArrays(gl.TRIANGLES, 0, 3);
        gl.depthMask(false);
        gl.drawArrays(gl.TRIANGLES, 0, 3);
        gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, gl.createBuffer());
        gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, new Uint16Array([0, 1, 2]), gl.STATIC_DRAW);
        gl.drawArrays(gl.TRIANGLE_STRIP, 0, 3);
        gl.drawElements(gl.TRIANGLE_STRIP, 3, gl.UNSIGNED_SHORT, 0);
        gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, new Uint32Array([0, 1, 2]), gl.STATIC_DRAW);
        gl.drawElements(gl.TRIANGLE_STRIP, 3, gl.UNSIGNED_INT, 0);
        gl.getError()
    "#), "0");
    let all = h.backend.snapshot_record();
    let active = &all.render_pipelines[inactive.render_pipelines.len()..];
    let write = active[0].depth_stencil.unwrap();
    assert_eq!(write.depth_compare, GpuCompareFunction::Greater);
    assert!(write.depth_write_enabled);
    assert!(!active[1].depth_stencil.unwrap().depth_write_enabled);
    assert_eq!(active[2..].iter().map(|p| p.strip_index_format).collect::<Vec<_>>(),
        [None, Some(GpuIndexFormat::Uint16), Some(GpuIndexFormat::Uint32)]);
}

#[test]
fn pipeline_cache_keeps_effective_sparse_blends_and_stencil_masks() {
    use makepad_web_types::GpuBlendFactor::{DstAlpha, One, OneMinusDstAlpha, Zero};

    let mut h = Gl2::new();
    let mut program = reflection(vec![], vec![]);
    program.frag_output_mask = 2;
    h.backend.set_next_webgl_reflection(Ok(program));
    assert_eq!(h.eval(r#"
        link();
        const indexed = gl.getExtension("OES_draw_buffers_indexed");
        gl.bindFramebuffer(gl.FRAMEBUFFER, gl.createFramebuffer());
        function attach(slot, format) {
            const rb = gl.createRenderbuffer();
            gl.bindRenderbuffer(gl.RENDERBUFFER, rb);
            gl.renderbufferStorage(gl.RENDERBUFFER, format, 8, 8);
            gl.framebufferRenderbuffer(gl.FRAMEBUFFER, slot, gl.RENDERBUFFER, rb);
        }
        attach(gl.DEPTH_STENCIL_ATTACHMENT, gl.DEPTH24_STENCIL8);
        attach(gl.COLOR_ATTACHMENT1, gl.RGB8);
        gl.drawBuffers([gl.NONE, gl.COLOR_ATTACHMENT1]);
        gl.colorMask(true, true, true, false);
        gl.enable(gl.BLEND);
        gl.blendFuncSeparate(gl.DST_ALPHA, gl.ONE_MINUS_DST_ALPHA, gl.ONE, gl.ZERO);
        gl.drawArrays(gl.TRIANGLES, 0, 3);
        indexed.colorMaskiOES(0, false, false, false, false);
        gl.drawArrays(gl.TRIANGLES, 0, 3);
        attach(gl.COLOR_ATTACHMENT1, gl.RGBA8);
        gl.drawArrays(gl.TRIANGLES, 0, 3);
        gl.enable(gl.STENCIL_TEST);
        for (const [ref, mask] of [[1, 255], [3, 511], [-1, 255], [256, 255], [7, 15]]) {
            gl.stencilFunc(gl.EQUAL, ref, mask);
            gl.stencilMask(mask);
            gl.drawArrays(gl.TRIANGLES, 0, 3);
        }
        gl.disable(gl.STENCIL_TEST);
        gl.drawArrays(gl.TRIANGLES, 0, 3);
        gl.flush(); gl.getError()
    "#), "0");
    let record = h.backend.snapshot_record();
    let mut refs = Vec::new();
    for cmd in record.submitted_commands {
        if let GpuCommand::RenderPass { commands, .. } = cmd {
            for cmd in commands {
                if let GpuRenderPassCmd::SetStencilReference(value) = cmd { refs.push(value); }
            }
        }
    }
    assert_eq!(refs, [0, 0, 0, 1, 3, 0, 255, 7, 7]);
    let pipelines = record.render_pipelines;
    assert_eq!(pipelines.len(), 4);
    for (p, factors) in pipelines.iter().zip([(One, Zero), (DstAlpha, OneMinusDstAlpha)]) {
        let [None, Some(color)] = p.color_targets.as_slice() else { panic!("attachment 1") };
        assert_eq!(color.write_mask.0, 7);
        let b = color.blend.unwrap().color;
        assert_eq!((b.src_factor, b.dst_factor), factors);
    }
    for (p, mask) in pipelines[2..].iter().zip([255, 15]) {
        let d = p.depth_stencil.unwrap();
        assert_eq!((d.stencil_read_mask, d.stencil_write_mask), (mask, mask));
    }
}

#[test]
fn relink_and_delete_retire_only_the_replaced_pipelines_after_submission() {
    let mut h = Gl2::new();
    h.backend.set_background_compiles();
    h.backend.set_next_webgl_reflection(Ok(reflection(vec![], vec![])));
    h.eval("const p = link(); gl.drawArrays(gl.TRIANGLES, 0, 3);");
    h.backend.set_next_webgl_reflection(Ok(reflection(vec![], vec![])));
    assert_eq!(h.eval(r#"
        gl.linkProgram(p);
        gl.drawArrays(gl.TRIANGLES, 0, 3);
        gl.drawArrays(gl.LINES, 0, 2);
        gl.deleteProgram(p);
        gl.getError()
    "#), "0");
    let linked = h.backend.snapshot_record();
    assert_eq!(linked.destroyed_render_pipelines.len(), 1);
    assert_eq!(h.eval("gl.useProgram(null); gl.flush(); gl.getError()"), "0");
    let rec = h.backend.snapshot_record();
    let mut bound = Vec::new();
    for pass in &rec.submitted_commands {
        if let GpuCommand::RenderPass { commands, .. } = pass {
            for cmd in commands {
                if let GpuRenderPassCmd::SetPipeline(id) = cmd { bound.push(*id); }
            }
        }
    }
    assert_eq!(bound.len(), 3);
    assert_eq!(linked.destroyed_render_pipelines, [bound[0]]);
    assert_eq!(rec.destroyed_render_pipelines.len(), 3);
    assert!(bound.iter().all(|id| rec.destroyed_render_pipelines.contains(id)));
}

#[test]
fn failed_draw_pipeline_leaves_other_draws_and_preserves_error_semantics() {
    let mut h = Gl2::new();
    h.backend.set_background_compiles();
    h.backend.set_next_webgl_reflection(Ok(reflection(vec![], vec![])));
    h.eval("link(); gl.drawArrays(gl.LINES, 0, 2);");
    h.backend.fail_next_render_pipeline(GpuError::ShaderCompile("refused".into()));
    assert_eq!(h.eval(r#"
        gl.drawArrays(gl.TRIANGLES, 0, 3);
        gl.drawArrays(gl.TRIANGLES, 0, 3);
        gl.drawArrays(gl.LINES, 0, 4);
        gl.getError() === gl.INVALID_OPERATION && gl.getError() === gl.NO_ERROR
    "#), "true");
    assert_eq!(h.eval("draw() === gl.INVALID_OPERATION"), "true");
    h.eval("gl.flush()");
    let rec = h.backend.snapshot_record();
    assert_eq!(rec.render_pipelines.len(), 1);
    let [GpuCommand::RenderPass { commands, .. }] = rec.submitted_commands.as_slice() else { panic!("one pass") };
    let counts: Vec<_> = commands.iter().filter_map(|c| match c {
        GpuRenderPassCmd::Draw { vertex_count, .. } => Some(*vertex_count),
        _ => None,
    }).collect();
    assert_eq!(counts, [2, 4]);
    assert_eq!(commands.iter().filter(|c| matches!(c, GpuRenderPassCmd::SetPipeline(_))).count(), 2);
}

#[test]
fn clear_after_refused_draw_contributes_no_occlusion_samples() {
    let mut h = Gl2::new();
    h.backend.set_background_compiles();
    h.backend.set_next_webgl_reflection(Ok(reflection(vec![], vec![])));
    h.eval("link();");
    h.backend.fail_next_render_pipeline(GpuError::ShaderCompile("refused".into()));
    assert_eq!(h.eval(r#"
        gl.beginQuery(gl.ANY_SAMPLES_PASSED, gl.createQuery());
        gl.drawArrays(gl.TRIANGLES, 0, 3);
        gl.clear(gl.COLOR_BUFFER_BIT);
        gl.endQuery(gl.ANY_SAMPLES_PASSED);
        gl.flush();
        gl.getError() === gl.INVALID_OPERATION && gl.getError() === gl.NO_ERROR
    "#), "true");
    let rec = h.backend.snapshot_record();
    let [GpuCommand::RenderPass { commands, .. }] = rec.submitted_commands.as_slice() else { panic!("one pass") };
    let events: Vec<_> = commands.iter().filter_map(|cmd| match cmd {
        GpuRenderPassCmd::BeginOcclusionQuery { .. } => Some("begin"),
        GpuRenderPassCmd::EndOcclusionQuery => Some("end"),
        GpuRenderPassCmd::Draw { .. } => Some("draw"),
        _ => None,
    }).collect();
    assert_eq!(events, ["begin", "end", "draw"]);
}

#[test]
fn occlusion_buffer_rollover_starts_a_new_pass() {
    let mut h = Gl2::new();
    h.backend.set_background_compiles();
    h.backend.set_next_webgl_reflection(Ok(reflection(vec![], vec![])));
    assert_eq!(h.eval(r#"
        link();
        gl.beginQuery(gl.ANY_SAMPLES_PASSED, gl.createQuery());
        for (let i = 0; i < 513; ++i) {
            gl.drawArrays(gl.TRIANGLES, 0, 3);
            if (i < 512) gl.clear(gl.COLOR_BUFFER_BIT);
        }
        gl.endQuery(gl.ANY_SAMPLES_PASSED);
        gl.flush();
        gl.getError()
    "#), "0");
    let rec = h.backend.snapshot_record();
    let mut sets = Vec::new();
    let (mut samples, mut clears) = (0, 0);
    for pass in &rec.submitted_commands {
        let GpuCommand::RenderPass { commands, .. } = pass else { continue };
        let mut buffer = None;
        let mut active = false;
        for cmd in commands {
            match cmd {
                GpuRenderPassCmd::BeginOcclusionQuery { set, .. } => {
                    assert!(!active);
                    assert_eq!(*buffer.get_or_insert(*set), *set);
                    active = true;
                }
                GpuRenderPassCmd::EndOcclusionQuery => { assert!(active); active = false; }
                GpuRenderPassCmd::Draw { .. } if active => samples += 1,
                GpuRenderPassCmd::Draw { .. } => clears += 1,
                _ => {}
            }
        }
        assert!(!active);
        if let Some(set) = buffer { sets.push(set); }
    }
    assert_eq!((samples, clears), (513, 512));
    assert_eq!(sets.len(), 2);
    assert_ne!(sets[0], sets[1]);
}

#[test]
fn context_loss_while_finishing_a_pipeline_discards_the_pass() {
    let mut h = Gl2::new();
    h.backend.set_background_compiles();
    h.backend.set_next_webgl_reflection(Ok(reflection(vec![], vec![])));
    h.eval("link();");
    h.backend.fail_next_render_pipeline(GpuError::ContextLost("lost".into()));
    assert_eq!(h.eval(r#"
        gl.drawArrays(gl.TRIANGLES, 0, 3);
        gl.drawArrays(gl.LINES, 0, 2);
        gl.getError() === gl.CONTEXT_LOST_WEBGL && gl.getError() === gl.NO_ERROR
    "#), "true");
    let rec = h.backend.snapshot_record();
    assert_eq!(rec.peak_pending_render_pipelines, 2);
    assert!(rec.render_pipelines.is_empty());
    assert!(rec.submitted_commands.is_empty());
}

#[test]
fn transient_pipeline_errors_are_reported_once_and_retried() {
    for deferred in [false, true] {
        let mut h = Gl2::new();
        if deferred { h.backend.set_background_compiles(); }
        h.backend.set_next_webgl_reflection(Ok(reflection(vec![], vec![])));
        h.eval("link();");
        h.backend.fail_next_render_pipeline(GpuError::OutOfMemory("transient".into()));
        assert_eq!(h.eval(r#"
            gl.drawArrays(gl.TRIANGLES, 0, 3);
            gl.flush();
            gl.getError() === gl.OUT_OF_MEMORY && gl.getError() === gl.NO_ERROR
        "#), "true");
        assert_eq!(h.eval("draw()"), "0");
        assert_eq!(h.backend.snapshot_record().render_pipelines.len(), 1);
    }
}

#[test]
fn provoking_vertex_preserves_winding_and_restarts_each_strip() {
    let mut h = Gl2::new();
    h.backend.set_next_webgl_reflection(Ok(WebGlProgramReflection {
        has_flat_varyings: true, ..reflection(vec![], vec![])
    }));
    let result = h.eval(r#"
        link();
        const status = [gl.getParameter(0x8E4F) === null, gl.getError()];
        gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, gl.createBuffer());
        gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, new Uint16Array([9, 0,1,2,3, 65535, 4,5,6,7]), gl.STATIC_DRAW);
        gl.drawArrays(gl.TRIANGLES, 1, 4);
        const ext = gl.getExtension("WEBGL_provoking_vertex");
        status.push(gl.getParameter(ext.PROVOKING_VERTEX_WEBGL) === ext.LAST_VERTEX_CONVENTION_WEBGL);
        gl.drawArrays(gl.LINES, 4, 3);
        gl.drawArrays(gl.LINE_LOOP, 0, 3);
        gl.drawArrays(gl.TRIANGLE_FAN, 1, 4);
        gl.drawElements(gl.TRIANGLE_STRIP, 9, gl.UNSIGNED_SHORT, 2);
        ext.provokingVertexWEBGL(ext.FIRST_VERTEX_CONVENTION_WEBGL);
        ext.provokingVertexWEBGL(0);
        status.push(gl.getError(), gl.getParameter(ext.PROVOKING_VERTEX_WEBGL) === ext.FIRST_VERTEX_CONVENTION_WEBGL);
        gl.drawArrays(gl.TRIANGLES, 1, 3);
        gl.drawArrays(gl.TRIANGLE_FAN, 1, 4);
        gl.drawElements(gl.LINE_STRIP, 9, gl.UNSIGNED_SHORT, 2);
        gl.flush();
        status.push(gl.getError());
        status.join();
    "#);
    assert_eq!(result, "true,1280,true,1280,true,0");
    let rec = h.backend.snapshot_record();
    let uploads: Vec<Vec<u32>> = rec.buffer_writes.iter().skip(1).map(|(_, _, bytes)| {
        bytes.chunks_exact(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect()
    }).collect();
    assert_eq!(uploads, [
        vec![3,1,2], vec![5,4], vec![1,0, 2,1, 0,2], vec![3,1,2, 4,1,3],
        vec![2,0,1, 3,2,1, 6,4,5, 7,6,5],
        vec![2,3,1, 3,4,1], vec![0,1, 1,2, 2,3, 4,5, 5,6, 6,7],
    ]);
}

#[test]
fn clip_transform_and_draw_id_are_captured_for_each_draw() {
    let mut h = Gl2::new();
    h.backend.set_next_webgl_reflection(Ok(WebGlProgramReflection {
        default_uniform_block_bytes: 32, rt_uniform_offset: Some(0), frag_y_uniform_offset: Some(16),
        ..reflection(vec![], vec![])
    }));
    let errors = h.eval(r#"
        link();
        const c = gl.getExtension("EXT_clip_control");
        const m = gl.getExtension("WEBGL_multi_draw");
        const errors = [draw()];
        c.clipControlEXT(c.UPPER_LEFT_EXT, c.ZERO_TO_ONE_EXT);
        m.multiDrawArraysWEBGL(gl.TRIANGLES, [0, -1], 0, [3, 3], 0, 2);
        errors.push(gl.getError());
        const list = new Int32Array([0, 3, 6, 3, 0, 3]);
        m.multiDrawArraysInstancedWEBGL(gl.TRIANGLES, list, 0, list, 3, [1, 1, 2], 0, 3);
        errors.push(gl.getError());
        gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, gl.createBuffer());
        gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, new Uint16Array([0, 1, 2]), gl.STATIC_DRAW);
        m.multiDrawElementsWEBGL(gl.TRIANGLES, [3, 3], 0, gl.UNSIGNED_SHORT, [0, 2], 0, 2);
        errors.push(gl.getError());
        m.multiDrawElementsInstancedWEBGL(gl.TRIANGLES, [3, 3], 0, gl.UNSIGNED_SHORT, [0, 0], 0, [2, 1], 0, 2);
        errors.push(gl.getError(), draw());
        gl.flush();
        errors.join();
    "#);
    assert_eq!(errors, "0,1281,0,1282,0,0");
    let rec = h.backend.snapshot_record();
    let mut states = Vec::new();
    for cmd in &rec.submitted_commands {
        let GpuCommand::RenderPass { commands, .. } = cmd else { continue };
        for cmd in commands {
            let GpuRenderPassCmd::SetBindings(bindings) = cmd else { continue };
            for binding in bindings {
                let GpuResourceBinding::InlineUniforms { bytes, .. } = binding else { continue };
                let word = |i: usize| i32::from_le_bytes(bytes[i..i+4].try_into().unwrap());
                states.push((f32::from_bits(word(0) as u32), f32::from_bits(word(20) as u32), word(24), word(28)));
            }
        }
    }
    assert_eq!(states, [
        (1.0, -1.0, 0, 0), (-1.0, -1.0, 1, 0), (-1.0, -1.0, 1, 2),
        (-1.0, -1.0, 1, 0), (-1.0, -1.0, 1, 1), (-1.0, -1.0, 1, 0),
    ]);
    assert_eq!(rec.render_pipelines.len(), 2);
    assert_ne!(rec.render_pipelines[0].front_face, rec.render_pipelines[1].front_face);
}

#[test]
fn sample_coverage_and_clip_planes_reach_each_draw() {
    let mut h = Gl2::new();
    h.backend.set_next_webgl_reflection(Ok(WebGlProgramReflection {
        default_uniform_block_bytes: 16, raster_uniform_offset: Some(0), ..reflection(vec![], vec![])
    }));
    let draws = h.eval(r#"
        link();
        const errors = [], clip = gl.getExtension("WEBGL_clip_cull_distance");
        function target(samples) {
            const rb = gl.createRenderbuffer(), fb = gl.createFramebuffer();
            gl.bindRenderbuffer(gl.RENDERBUFFER, rb);
            gl.renderbufferStorageMultisample(gl.RENDERBUFFER, samples, gl.RGBA8, 8, 8);
            gl.bindFramebuffer(gl.FRAMEBUFFER, fb);
            gl.framebufferRenderbuffer(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.RENDERBUFFER, rb);
        }
        target(4); errors.push(draw());
        gl.enable(gl.SAMPLE_COVERAGE); gl.sampleCoverage(0.5, false); errors.push(draw());
        gl.sampleCoverage(0.25, true); gl.enable(clip.CLIP_DISTANCE0_WEBGL + 3); errors.push(draw());
        target(2); gl.disable(clip.CLIP_DISTANCE0_WEBGL + 3); gl.enable(clip.CLIP_DISTANCE7_WEBGL); errors.push(draw());
        target(0); errors.push(draw());
        gl.enable(clip.CLIP_DISTANCE7_WEBGL + 1); errors.push(gl.getError());
        gl.finish();
        errors.join();
    "#);
    assert_eq!(draws, "0,0,0,0,0,1280");
    let record = h.backend.snapshot_record();
    let rows: Vec<Vec<u32>> = record.submitted_commands.iter().filter_map(|c| match c {
        GpuCommand::RenderPass { commands, .. } => Some(commands),
        _ => None,
    }).flatten().filter_map(|c| match c {
        GpuRenderPassCmd::SetBindings(b) => b.iter().find_map(|b| match b {
            GpuResourceBinding::InlineUniforms { bytes, .. } => Some(bytes.chunks_exact(4).map(|w| u32::from_le_bytes(w.try_into().unwrap())).collect()),
            _ => None,
        }),
        _ => None,
    }).collect();
    let (four, two, one) = (0x7531_5173, 0x0026_0026, 0x0004_0004);
    assert_eq!(rows, [[!0, 4, four, 0], [0b0011, 4, four, 0], [0b1110, 4, four, 8], [0b10, 2, two, 128], [!0, 1, one, 128]]);
    let masks: Vec<u32> = record.render_pipelines.iter().map(|p| p.sample_mask).collect();
    assert_eq!(masks, [!0, 0b0011, 0b1110, 0b10, !0]);
}

fn sampler(var_type: GpuShaderVarType) -> WebGlActiveUniform {
    WebGlActiveUniform {
        name: "uTex".into(), location: 0, var_type, size: 1, byte_offset: 0, array_stride: 0,
        matrix_stride: 0, block_index: -1, sampler_slot: Some(0),
    }
}

/// A depth-stencil texture in stencil mode is an unsigned integer texture whose view reads the
/// stencil plane, and neither plane filters without a comparison.
#[test]
fn stencil_mode_selects_the_plane_a_sampler_reads() {
    let mut h = Gl2::new();
    h.eval(r#"
        const tex = gl.createTexture(), MODE = 0x90EA, errors = [];
        gl.bindTexture(gl.TEXTURE_2D, tex);
        gl.texStorage2D(gl.TEXTURE_2D, 1, gl.DEPTH24_STENCIL8, 4, 4);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
        gl.texParameteri(gl.TEXTURE_2D, MODE, gl.DEPTH_COMPONENT); errors.push(gl.getError());
        const ext = gl.getExtension("WEBGL_stencil_texturing");
        errors.push(gl.getTexParameter(gl.TEXTURE_2D, MODE));
        gl.texParameterf(gl.TEXTURE_2D, MODE, ext.STENCIL_INDEX_WEBGL); errors.push(gl.getError());
        errors.push(gl.getTexParameter(gl.TEXTURE_2D, MODE));
        gl.texParameteri(gl.TEXTURE_2D, MODE, gl.NEAREST); errors.push(gl.getError());
    "#);
    assert_eq!(h.eval("errors.join()"), "1280,6402,0,6401,1280");
    for (ty, mode, filter, want) in [
        (GpuShaderVarType::USampler2d, "STENCIL_INDEX", "NEAREST", "0"),
        (GpuShaderVarType::Sampler2d, "STENCIL_INDEX", "NEAREST", "1282"),
        (GpuShaderVarType::Sampler2d, "DEPTH_COMPONENT", "NEAREST", "0"),
        (GpuShaderVarType::USampler2d, "DEPTH_COMPONENT", "NEAREST", "1282"),
        (GpuShaderVarType::USampler2d, "STENCIL_INDEX", "LINEAR", "0"),
        (GpuShaderVarType::Sampler2d, "DEPTH_COMPONENT", "LINEAR", "0"),
    ] {
        h.backend.set_next_webgl_reflection(Ok(reflection(vec![sampler(ty)], vec![])));
        let error = h.eval(&format!(
            "link(); gl.texParameteri(gl.TEXTURE_2D, MODE, {}); gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.{filter}); draw()",
            if mode == "STENCIL_INDEX" { "ext.STENCIL_INDEX_WEBGL" } else { "gl.DEPTH_COMPONENT" },
        ));
        assert_eq!(error, want, "{ty:?} {mode} {filter}");
    }
    h.eval("gl.finish()");
    let record = h.backend.snapshot_record();
    let views: Vec<_> = record.submitted_commands.iter().filter_map(|c| match c {
        GpuCommand::RenderPass { commands, .. } => Some(commands),
        _ => None,
    }).flatten().filter_map(|c| match c {
        GpuRenderPassCmd::SetBindings(b) => b.iter().find_map(|b| match b {
            GpuResourceBinding::Texture { texture, sampled_format, .. } => Some((*texture, *sampled_format)),
            _ => None,
        }),
        _ => None,
    }).collect();
    // Only the sampler that reads depth as a colour needs the other components cleared.
    let slots: Vec<_> = record.render_pipelines.iter().map(|p| p.depth_slots).collect();
    assert_eq!(slots, [0, 1, 0, 0]);
    let [stencil, depth, incomplete @ ..] = &views[..] else { panic!("{views:?}") };
    assert_eq!((stencil.1, depth.1), (Some(GpuTextureFormat::Stencil8), None));
    assert_eq!(stencil.0, depth.0);
    assert!(incomplete.len() == 2 && incomplete.iter().all(|v| v.0 != depth.0 && v.1.is_none()), "{views:?}");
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
        (GpuShaderVarType::ISamplerCube, GpuTextureViewDimension::Cube),
        (GpuShaderVarType::USamplerCube, GpuTextureViewDimension::Cube),
        (GpuShaderVarType::Sampler2d, GpuTextureViewDimension::D2),
    ] {
        if matches!(ty, GpuShaderVarType::ISamplerCube | GpuShaderVarType::USamplerCube) {
            let (ifmt, typ, ctor) = if ty == GpuShaderVarType::ISamplerCube {
                ("RGBA8I", "BYTE", "Int8Array")
            } else {
                ("RGBA8UI", "UNSIGNED_BYTE", "Uint8Array")
            };
            h.eval(&format!(
                "gl.bindTexture(gl.TEXTURE_CUBE_MAP, gl.createTexture());
                 for (let f = 0; f < 6; f++) gl.texImage2D(gl.TEXTURE_CUBE_MAP_POSITIVE_X + f, 0, gl.{ifmt}, 1, 1, 0, gl.RGBA_INTEGER, gl.{typ}, new {ctor}(4));"
            ));
        }
        h.backend.set_next_webgl_reflection(Ok(reflection(vec![sampler(ty)], vec![])));
        assert_eq!(h.eval("link(); String((() => { const e = draw(); gl.flush(); return e; })())"), "0", "{ty:?} draw");
        assert_eq!(h.last_texture_dims(), vec![want], "a {ty:?} reads unit 0's {want:?} texture");
    }
}

#[test]
fn sampler_arrays_retain_their_type_and_update_units_atomically() {
    let mut h = Gl2::new();
    let array = WebGlActiveUniform {
        name: "uTex[0]".into(), size: 2, sampler_slot: Some(3),
        ..sampler(GpuShaderVarType::SamplerCube)
    };
    h.backend.set_next_webgl_reflection(Ok(reflection(vec![array], vec![])));
    let result = h.eval(r#"
        const program = link();
        const a = gl.getUniformLocation(program, "uTex[0]");
        const b = gl.getUniformLocation(program, "uTex[1]");
        gl.uniform1iv(a, [2, 4]);
        gl.uniform1iv(a, [1, -1]);
        const values = [gl.getError(), gl.getUniform(program, a), gl.getUniform(program, b), draw()];
        gl.flush();
        values.join(",");
    "#);
    assert_eq!(result, "1281,2,4,0");
    assert_eq!(h.eval(r#"
        gl.uniform1iv(a, new Int32Array([9, 5, 3]), 1);
        gl.uniform1iv(a, new Int32Array([8, 1, -1, 7]), 1, 2);
        [gl.getError(), gl.getUniform(program, a), gl.getUniform(program, b)].join()
    "#), "1281,5,3");
    assert_eq!(h.last_texture_dims(), [GpuTextureViewDimension::Cube; 2]);
}

#[test]
fn mirror_clamp_tracks_the_sampler_overriding_each_texture_axis() {
    let mut h = Gl2::new();
    h.backend.set_next_webgl_reflection(Ok(WebGlProgramReflection {
        default_uniform_block_bytes: 48, rt_uniform_offset: Some(0), frag_y_uniform_offset: Some(16),
        ..reflection(vec![sampler(GpuShaderVarType::Sampler3d)], vec![])
    }));
    let errors = h.eval(r#"
        link();
        const t = gl.TEXTURE_3D;
        gl.bindTexture(t, gl.createTexture());
        gl.texStorage3D(t, 1, gl.RGBA8, 2, 3, 4);
        gl.texParameteri(t, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
        gl.texParameteri(t, gl.TEXTURE_WRAP_S, 0x8743);
        const errors = [gl.getError()];
        const mode = gl.getExtension("EXT_texture_mirror_clamp_to_edge").MIRROR_CLAMP_TO_EDGE_EXT;
        gl.texParameteri(t, gl.TEXTURE_WRAP_S, mode);
        errors.push(draw());
        const sampler = gl.createSampler();
        gl.samplerParameteri(sampler, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
        gl.samplerParameteri(sampler, gl.TEXTURE_WRAP_T, mode);
        gl.samplerParameteri(sampler, gl.TEXTURE_WRAP_R, mode);
        gl.bindSampler(0, sampler);
        errors.push(draw());
        gl.flush();
        errors.join();
    "#);
    assert_eq!(errors, "1280,0,0");
    let mut views = Vec::new();
    for cmd in &h.backend.snapshot_record().submitted_commands {
        let GpuCommand::RenderPass { commands, .. } = cmd else { continue };
        for cmd in commands {
            let GpuRenderPassCmd::SetBindings(bindings) = cmd else { continue };
            for binding in bindings {
                let GpuResourceBinding::InlineUniforms { bytes, .. } = binding else { continue };
                views.push(bytes[32..48].chunks_exact(4).map(|w| i32::from_le_bytes(w.try_into().unwrap())).collect::<Vec<_>>());
            }
        }
    }
    assert_eq!(views, [[-2, 3, 4, 1], [2, -3, -4, 1]]);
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
    let resized = h.eval(r#"
        gl.bindBufferRange(gl.UNIFORM_BUFFER, 0, ubo, 256, 256);
        [
            (gl.bufferData(gl.UNIFORM_BUFFER, 320, gl.DYNAMIC_DRAW), draw()),
            gl.getIndexedParameter(gl.UNIFORM_BUFFER_SIZE, 0),
            (gl.bufferData(gl.UNIFORM_BUFFER, 384, gl.DYNAMIC_DRAW), draw()),
        ].join(",");
    "#);
    assert_eq!(resized, "1282,256,0", "the backing store must cover the block, while the indexed range is preserved");
    assert_eq!(h.eval(r#"
        gl.bindBufferBase(gl.UNIFORM_BUFFER, 0, ubo);
        gl.bufferData(gl.UNIFORM_BUFFER, 262144, gl.DYNAMIC_DRAW);
        const err = draw(); gl.flush(); String(err);
    "#), "0");
    assert!(h.last_bindings().iter().any(|b| matches!(b,
        GpuResourceBinding::UniformBuffer { size: Some(128), offset: 0, .. }
    )), "only the bytes consumed by the shader are bound");
}

/// The 9-argument `texImage2D` / `texSubImage2D` upload the explicit rect of an image source,
/// converted to tightly packed texels; a rect past the image uploads nothing. `texImage3D`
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
        vec![(1, 2, 1, Some(4), Some(2)), (1, 1, 1, Some(4), Some(1)), (2, 2, 1, Some(8), Some(2)), (2, 2, 2, Some(8), Some(2))],
        "each upload's rect, tightly packed row stride and rows per image"
    );
    let record = h.backend.snapshot_record();
    let data: Vec<&[u8]> = record.texture_writes.iter().take(2).map(|w| &w.data[..]).collect();
    assert_eq!(data, [&[1, 1, 1, 1, 3, 3, 3, 3][..], &[1, 1, 1, 1][..]], "a crop takes the first column of each image row");
}
