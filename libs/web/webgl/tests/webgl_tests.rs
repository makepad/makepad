//! Integration tests executing real JS in `makepad_js::JsRuntime` against `MockGpuBackend`.

#![forbid(unsafe_code)]

use std::any::{Any, TypeId};
use std::sync::Arc;

use makepad_js::vm::Vm;
use makepad_js::{GcTracer, HostClassId, HostTraceHook, JsException, JsRuntime, JsValue, PropFlags};
use makepad_web_types::{
    GpuCommand, GpuError, GpuRenderPassCmd, GpuShaderVarType, MockGpuBackend, WebGlActiveAttrib,
    WebGlActiveUniform, WebGlActiveUniformBlock, WebGlProgramReflection, WebGlShaderVersion,
};
use makepad_web_webgl::{
    create_webgl_context, install_webgl, parse_context_options, ExternalImageData,
    ExternalImageProvider, WebGlContextEventNotice, WebGlContextId, WebGlContextOptions,
    WebGlHostState, WebGlPowerPreference,
};

struct TestHost {
    webgl: WebGlHostState,
}

impl HostTraceHook for TestHost {
    fn mark_host_roots(&mut self, tracer: &mut GcTracer<'_>) {
        self.webgl.mark_roots(tracer);
    }

    fn trace_host_object(&mut self, class_id: HostClassId, data_id: u64, tracer: &mut GcTracer<'_>) {
        self.webgl.trace_object(class_id, data_id, tracer);
    }

    fn finalize_host_object(&mut self, class_id: HostClassId, data_id: u64) {
        self.webgl.finalize_object(class_id, data_id);
    }

    fn host_extension_mut(&mut self, type_id: TypeId) -> Option<&mut dyn Any> {
        if type_id == TypeId::of::<WebGlHostState>() {
            Some(&mut self.webgl)
        } else {
            None
        }
    }
}

struct TestHarness {
    js: JsRuntime,
    host: TestHost,
    backend: Arc<MockGpuBackend>,
    ctx_id: WebGlContextId,
}

impl TestHarness {
    fn new(is_webgl2: bool) -> Self {
        Self::with_options(is_webgl2, 320, 240, WebGlContextOptions::default())
    }

    fn with_options(is_webgl2: bool, width: u32, height: u32, opts: WebGlContextOptions) -> Self {
        let backend = Arc::new(MockGpuBackend::new());
        let mut host = TestHost {
            webgl: WebGlHostState::new(Arc::clone(&backend) as Arc<dyn makepad_web_types::GpuBackend>, "https://threejs.test".to_string()),
        };
        let mut js = JsRuntime::new();
        let ctx_id = js
            .with_context(None, |cx| {
                install_webgl(cx, &mut host.webgl)?;
                let canvas = cx.vm.new_object();
                let k_w = cx.vm.atoms.intern("width");
                let k_h = cx.vm.atoms.intern("height");
                cx.vm.define_value(canvas, k_w, JsValue::from_i32(width as i32), PropFlags::DEFAULT);
                cx.vm.define_value(canvas, k_h, JsValue::from_i32(height as i32), PropFlags::DEFAULT);
                let (id, gl_val) = create_webgl_context(cx.vm, &mut host.webgl, JsValue::from_obj(canvas), width, height, is_webgl2, opts)?;
                let k_canvas = cx.vm.atoms.intern("canvas");
                let k_gl = cx.vm.atoms.intern("gl");
                cx.vm.define_value(cx.vm.global, k_canvas, JsValue::from_obj(canvas), PropFlags::DEFAULT);
                cx.vm.define_value(cx.vm.global, k_gl, gl_val, PropFlags::DEFAULT);
                Ok(id)
            })
            .expect("setup WebGL test harness");
        Self { js, host, backend, ctx_id }
    }

    fn eval_ok(&mut self, src: &str) -> JsValue {
        match self.js.eval_with_host(src, "test.js", &mut self.host) {
            Ok(v) => v,
            Err(e) => {
                let msg = self.js.describe_exception(&e);
                panic!("JS threw unexpected exception: {msg}");
            }
        }
    }
}

fn sample_threejs_reflection() -> WebGlProgramReflection {
    WebGlProgramReflection {
        version: WebGlShaderVersion::Es300,
        attributes: vec![
            WebGlActiveAttrib { name: "position".into(), location: 0, var_type: GpuShaderVarType::Vec3, size: 1 },
            WebGlActiveAttrib { name: "normal".into(), location: 1, var_type: GpuShaderVarType::Vec3, size: 1 },
            WebGlActiveAttrib { name: "uv".into(), location: 2, var_type: GpuShaderVarType::Vec2, size: 1 },
        ],
        uniforms: vec![
            WebGlActiveUniform {
                name: "modelViewMatrix".into(), location: 0, var_type: GpuShaderVarType::Mat4, size: 1,
                byte_offset: 0, array_stride: 64, matrix_stride: 16, block_index: -1, sampler_slot: None,
            },
            WebGlActiveUniform {
                name: "uColor".into(), location: 1, var_type: GpuShaderVarType::Vec3, size: 1,
                byte_offset: 64, array_stride: 16, matrix_stride: 0, block_index: -1, sampler_slot: None,
            },
            WebGlActiveUniform {
                name: "uMap".into(), location: 2, var_type: GpuShaderVarType::Sampler2d, size: 1,
                byte_offset: 0, array_stride: 0, matrix_stride: 0, block_index: -1, sampler_slot: Some(0),
            },
            WebGlActiveUniform {
                name: "uWeights[0]".into(), location: 3, var_type: GpuShaderVarType::Float, size: 4,
                byte_offset: 80, array_stride: 16, matrix_stride: 0, block_index: -1, sampler_slot: None,
            },
        ],
        uniform_blocks: vec![WebGlActiveUniformBlock {
            name: "SceneUniforms".into(),
            index: 0,
            byte_size: 128,
            ubo_slot: 1,
            active_uniform_indices: vec![],
            referenced_by_vertex: true,
            referenced_by_fragment: true,
        }],
        frag_outputs: Vec::new(),
        frag_output_mask: 0b0001,
        frag_output_kinds: 0,
        vs_outputs: Vec::new(),
        has_flat_varyings: false,
        default_uniform_block_bytes: 192,
        rt_uniform_offset: Some(160),
        frag_y_uniform_offset: Some(176),
        raster_uniform_offset: None,
        info_log: String::new(),
    }
}

#[test]
fn webgl_required_arguments_precede_conversion_and_state_changes() {
    for webgl2 in [false, true] {
        TestHarness::new(webgl2).eval_ok(r#"
            const proto = Object.getPrototypeOf(gl);
            for (const name of Object.keys(proto)) {
                const fn = Object.getOwnPropertyDescriptor(proto, name).value;
                if (typeof fn !== "function" || !fn.length) continue;
                try { fn.apply(gl, new Array(fn.length - 1)); }
                catch (e) { if (e instanceof TypeError) continue; throw e; }
                throw new Error("Missing required argument accepted by " + name);
            }
            let converted = false;
            try { gl.clearColor({valueOf() { converted = true; return 1; }}, 1, 1); }
            catch (e) { if (!(e instanceof TypeError)) throw e; }
            if (converted || gl.getParameter(gl.COLOR_CLEAR_VALUE)[0] !== 0 || gl.getError() !== gl.NO_ERROR)
                throw new Error("Short call converted arguments or changed GL state");
            gl.deleteBuffer(undefined);
            if (gl.getParameter(gl.VERSION, 1) !== gl.getParameter(gl.VERSION))
                throw new Error("Surplus arguments should be ignored");
        "#);
    }
}

#[test]
fn pipeline_and_pixel_state_keep_the_last_valid_values() {
    for webgl2 in [false, true] {
        TestHarness::new(webgl2).eval_ok(r#"
            function verify(pname, value, error = gl.NO_ERROR) {
                if (gl.getError() !== error || gl.getParameter(pname) !== value) {
                    throw new Error("Incorrect GL state " + pname);
                }
            }
            for (const func of [gl.NEVER, gl.LESS, gl.EQUAL, gl.LEQUAL,
                                gl.GREATER, gl.NOTEQUAL, gl.GEQUAL, gl.ALWAYS]) {
                gl.depthFunc(func);
                verify(gl.DEPTH_FUNC, func);
            }
            gl.depthFunc(gl.KEEP);
            verify(gl.DEPTH_FUNC, gl.ALWAYS, gl.INVALID_ENUM);
            gl.stencilOpSeparate(gl.BACK, gl.INVERT, gl.INCR_WRAP, gl.DECR_WRAP);
            gl.stencilOp(gl.ZERO, gl.LESS, gl.REPLACE);
            verify(gl.STENCIL_BACK_FAIL, gl.INVERT, gl.INVALID_ENUM);
            verify(gl.STENCIL_BACK_PASS_DEPTH_FAIL, gl.INCR_WRAP);
            verify(gl.STENCIL_BACK_PASS_DEPTH_PASS, gl.DECR_WRAP);
            verify(gl.STENCIL_FAIL, gl.KEEP);
            gl.pixelStorei(gl.UNPACK_ALIGNMENT, 8);
            gl.pixelStorei(gl.UNPACK_ALIGNMENT, 3);
            verify(gl.UNPACK_ALIGNMENT, 8, gl.INVALID_VALUE);
            gl.pixelStorei(gl.UNPACK_COLORSPACE_CONVERSION_WEBGL, -1);
            verify(gl.UNPACK_COLORSPACE_CONVERSION_WEBGL, gl.BROWSER_DEFAULT_WEBGL, gl.INVALID_ENUM);
            const gl2 = WebGL2RenderingContext;
            if (gl instanceof gl2) {
                gl.pixelStorei(gl.PACK_SKIP_ROWS, 7);
                gl.pixelStorei(gl.PACK_SKIP_ROWS, -1);
                verify(gl.PACK_SKIP_ROWS, 7, gl.INVALID_VALUE);
                gl.blendEquationSeparate(gl.MIN, gl.MAX);
            } else {
                gl.pixelStorei(gl2.PACK_SKIP_ROWS, -1);
                verify(gl.PACK_ALIGNMENT, 4, gl.INVALID_ENUM);
                gl.blendEquation(gl2.MIN);
                verify(gl.BLEND_EQUATION_RGB, gl.FUNC_ADD, gl.INVALID_ENUM);
                const ext = gl.getExtension("EXT_blend_minmax");
                gl.blendEquationSeparate(ext.MIN_EXT, ext.MAX_EXT);
            }
            verify(gl.BLEND_EQUATION_RGB, gl2.MIN);
            verify(gl.BLEND_EQUATION_ALPHA, gl2.MAX);
        "#);
    }
}

#[test]
fn draw_and_state_arguments_convert_left_to_right_before_validation() {
    for webgl2 in [false, true] {
        TestHarness::new(webgl2).eval_ok(r#"
            function check(receiver, name, count) {
                const marker = {};
                let next = 0;
                const args = Array.from({length: count}, (_, i) => ({
                    valueOf() {
                        if (next++ !== i) throw new Error("Conversion order in " + name);
                        if (i === count - 1) throw marker;
                        return 0;
                    }
                }));
                try { receiver[name](...args); }
                catch (e) {
                    if (e !== marker) throw e;
                    if (next === count && gl.getError() === gl.NO_ERROR) return;
                }
                throw new Error("Wrong conversion count or GL error in " + name);
            }
            check(gl, "drawArrays", 3);
            check(gl, "drawElements", 4);
            check(gl, "blendFuncSeparate", 4);
            check(gl, "stencilOpSeparate", 4);
            check(gl, "viewport", 4);
            check(gl, "renderbufferStorage", 4);
            if (gl instanceof WebGL2RenderingContext) {
                check(gl, "drawArraysInstanced", 4);
                check(gl, "drawElementsInstanced", 5);
                check(gl, "drawRangeElements", 6);
                check(gl, "renderbufferStorageMultisample", 5);
            } else {
                const angle = gl.getExtension("ANGLE_instanced_arrays");
                check(angle, "drawArraysInstancedANGLE", 4);
                check(angle, "drawElementsInstancedANGLE", 5);
            }
        "#);
    }
}

#[test]
fn webgl_reflection_getters_and_extensions_check_their_receivers() {
    TestHarness::new(false).eval_ok(r#"
        function rejects(fn) {
            try { fn(); } catch (e) { if (e instanceof TypeError) return; throw e; }
            throw new Error("Expected TypeError");
        }
        const format = gl.getShaderPrecisionFormat(gl.VERTEX_SHADER, gl.HIGH_INT);
        const proto = WebGLShaderPrecisionFormat.prototype;
        if (Object.getPrototypeOf(format) !== proto || Object.keys(format).length)
            throw new Error("Precision fields belong to the prototype");
        for (const [field, expected] of [["rangeMin", 31], ["rangeMax", 30], ["precision", 0]]) {
            const d = Object.getOwnPropertyDescriptor(proto, field);
            if (d.set || !d.enumerable || !d.configurable || d.get.call(format) !== expected)
                throw new Error(field);
            rejects(() => d.get.call(Object.create(proto)));
        }
        rejects(() => Object.getOwnPropertyDescriptor(WebGLActiveInfo.prototype, "size").get.call(format));
        const lose = gl.getExtension("WEBGL_lose_context");
        const vao = gl.getExtension("OES_vertex_array_object");
        rejects(() => lose.loseContext.call(vao));
        rejects(() => vao.createVertexArrayOES.call(lose));
        if (gl.isContextLost() || !vao.createVertexArrayOES()) throw new Error("Wrong receiver changed state");
    "#);
}

#[test]
fn clip_control_and_draw_extensions_follow_webgl_context_state() {
    for webgl2 in [false, true] {
        TestHarness::new(webgl2).eval_ok(r#"
            function eq(a, b) { if (a !== b) throw new Error(a + " !== " + b); }
            eq(gl.getParameter(gl.ALIASED_POINT_SIZE_RANGE).join(), "1,511");
            eq(gl.getParameter(0x935C), null);
            eq(gl.getError(), gl.INVALID_ENUM);
            const clip = gl.getExtension("EXT_clip_control");
            eq(gl.getParameter(clip.CLIP_ORIGIN_EXT), clip.LOWER_LEFT_EXT);
            eq(gl.getParameter(clip.CLIP_DEPTH_MODE_EXT), clip.NEGATIVE_ONE_TO_ONE_EXT);
            clip.clipControlEXT(clip.UPPER_LEFT_EXT, clip.ZERO_TO_ONE_EXT);
            clip.clipControlEXT(clip.LOWER_LEFT_EXT, 0);
            eq(gl.getError(), gl.INVALID_ENUM);
            eq(gl.getParameter(clip.CLIP_ORIGIN_EXT), 0x8CA2);
            eq(gl.getParameter(clip.CLIP_DEPTH_MODE_EXT), 0x935F);
            const isGL2 = gl instanceof WebGL2RenderingContext;
            eq(!!gl.getExtension("EXT_conservative_depth"), isGL2);
            if (!isGL2) {
                gl.getVertexAttrib(0, 0x88FE);
                eq(gl.getError(), gl.INVALID_ENUM);
            }
            const multi = gl.getExtension("WEBGL_multi_draw");
            eq(gl.getVertexAttrib(0, 0x88FE), 0);
            eq(gl.getError(), gl.NO_ERROR);
            multi.multiDrawArraysWEBGL(gl.POINTS, [0], 0, [0], 0, -1);
            eq(gl.getError(), gl.INVALID_VALUE);
            multi.multiDrawElementsWEBGL(gl.POINTS, [1], 0, gl.UNSIGNED_BYTE, [0], 4294967296, 1);
            eq(gl.getError(), gl.INVALID_OPERATION);
            multi.multiDrawArraysInstancedWEBGL(gl.POINTS, [0], 0, [1], 0, [], 0, 1);
            eq(gl.getError(), gl.INVALID_OPERATION);
            multi.multiDrawElementsInstancedWEBGL(gl.POINTS, [], 0, gl.UNSIGNED_BYTE, [], 0, [], 0, 0);
            eq(gl.getError(), gl.NO_ERROR);
        "#);
    }
}

#[test]
fn webgl_constants_and_state_roundtrip() {
    let mut h = TestHarness::new(true);
    let ok = h.eval_ok(r##"
        function assertEq(a, b, msg) {
            if (a !== b) throw new Error((msg || "assertEq") + ": expected " + b + ", got " + a);
        }
        // Constructor & prototype constants for WebGL1 & WebGL2
        assertEq(WebGLRenderingContext.TRIANGLES, 0x0004, "GL1 TRIANGLES");
        assertEq(WebGLRenderingContext.prototype.DEPTH_TEST, 0x0B71, "GL1 DEPTH_TEST");
        assertEq(WebGL2RenderingContext.UNIFORM_BUFFER, 0x8A11, "GL2 UNIFORM_BUFFER");
        assertEq(WebGL2RenderingContext.FLOAT_MAT2x3, 0x8B65, "GL2 FLOAT_MAT2x3");
        assertEq(gl.TEXTURE0 + 7, gl.TEXTURE7, "TEXTURE7");
        assertEq(gl instanceof WebGL2RenderingContext, true, "instanceof GL2");
        assertEq(gl.drawingBufferWidth, 320, "width");
        assertEq(gl.drawingBufferHeight, 240, "height");
        assertEq(gl.drawingBufferColorSpace, "srgb", "colorSpace");

        // Defaults
        assertEq(gl.isEnabled(gl.DITHER), true, "DITHER default");
        assertEq(gl.isEnabled(gl.DEPTH_TEST), false, "DEPTH_TEST default");
        assertEq(gl.isEnabled(gl.BLEND), false, "BLEND default");
        assertEq(gl.getParameter(gl.DEPTH_FUNC), gl.LESS, "DEPTH_FUNC default");
        assertEq(gl.getParameter(gl.FRONT_FACE), gl.CCW, "FRONT_FACE default");
        assertEq(gl.getParameter(gl.CULL_FACE_MODE), gl.BACK, "CULL_FACE_MODE default");
        assertEq(gl.getParameter(gl.BLEND_SRC_RGB), gl.ONE, "BLEND_SRC_RGB default");
        assertEq(gl.getParameter(gl.BLEND_DST_RGB), gl.ZERO, "BLEND_DST_RGB default");
        const cm = gl.getParameter(gl.COLOR_WRITEMASK);
        assertEq(cm[0] && cm[1] && cm[2] && cm[3], true, "COLOR_WRITEMASK default");

        // State mutations & roundtrip
        gl.enable(gl.BLEND);
        gl.enable(gl.DEPTH_TEST);
        gl.enable(gl.STENCIL_TEST);
        gl.enable(gl.POLYGON_OFFSET_FILL);
        gl.enable(gl.SCISSOR_TEST);
        assertEq(gl.isEnabled(gl.BLEND), true, "BLEND on");
        gl.disable(gl.DITHER);
        assertEq(gl.isEnabled(gl.DITHER), false, "DITHER off");

        gl.blendFuncSeparate(gl.SRC_ALPHA, gl.ONE_MINUS_SRC_ALPHA, gl.ONE, gl.ONE_MINUS_SRC_ALPHA);
        gl.blendEquationSeparate(gl.FUNC_ADD, gl.MAX);
        gl.blendColor(0.25, 0.5, 0.75, 1.0);
        assertEq(gl.getParameter(gl.BLEND_SRC_RGB), gl.SRC_ALPHA, "srcRgb");
        assertEq(gl.getParameter(gl.BLEND_DST_RGB), gl.ONE_MINUS_SRC_ALPHA, "dstRgb");
        assertEq(gl.getParameter(gl.BLEND_SRC_ALPHA), gl.ONE, "srcAlpha");
        assertEq(gl.getParameter(gl.BLEND_DST_ALPHA), gl.ONE_MINUS_SRC_ALPHA, "dstAlpha");
        assertEq(gl.getParameter(gl.BLEND_EQUATION_ALPHA), gl.MAX, "eqAlpha");
        const bc = gl.getParameter(gl.BLEND_COLOR);
        assertEq(bc[0], 0.25, "bc0");
        assertEq(bc[1], 0.5, "bc1");

        gl.stencilFuncSeparate(gl.FRONT, gl.EQUAL, 7, 0x0F);
        gl.stencilFuncSeparate(gl.BACK, gl.NOTEQUAL, 3, 0xFF);
        gl.stencilOpSeparate(gl.FRONT, gl.KEEP, gl.INCR, gl.REPLACE);
        gl.stencilMaskSeparate(gl.BACK, 0xAA);
        assertEq(gl.getParameter(gl.STENCIL_FUNC), gl.EQUAL, "stencil front func");
        assertEq(gl.getParameter(gl.STENCIL_REF), 7, "stencil front ref");
        assertEq(gl.getParameter(gl.STENCIL_VALUE_MASK), 0x0F, "stencil front mask");
        assertEq(gl.getParameter(gl.STENCIL_BACK_FUNC), gl.NOTEQUAL, "stencil back func");
        assertEq(gl.getParameter(gl.STENCIL_BACK_REF), 3, "stencil back ref");
        assertEq(gl.getParameter(gl.STENCIL_PASS_DEPTH_PASS), gl.REPLACE, "stencil zpass");
        assertEq(gl.getParameter(gl.STENCIL_BACK_WRITEMASK), 0xAA, "stencil back writemask");

        gl.polygonOffset(1.5, 2.0);
        assertEq(gl.getParameter(gl.POLYGON_OFFSET_FACTOR), 1.5, "poly factor");
        assertEq(gl.getParameter(gl.POLYGON_OFFSET_UNITS), 2.0, "poly units");

        gl.viewport(10, 20, 100, 80);
        gl.scissor(5, 6, 50, 40);
        const vp = gl.getParameter(gl.VIEWPORT);
        const sc = gl.getParameter(gl.SCISSOR_BOX);
        assertEq(vp[0], 10, "vp0"); assertEq(vp[3], 80, "vp3");
        assertEq(sc[0], 5, "sc0"); assertEq(sc[2], 50, "sc2");

        // Error ring: oldest first, then resets to NO_ERROR
        assertEq(gl.getError(), gl.NO_ERROR, "initial NO_ERROR");
        gl.enable(0xDEAD);              // INVALID_ENUM
        gl.viewport(0, 0, -5, 10);      // INVALID_VALUE
        assertEq(gl.getError(), gl.INVALID_ENUM, "oldest error INVALID_ENUM");
        assertEq(gl.getError(), gl.INVALID_VALUE, "second error INVALID_VALUE");
        assertEq(gl.getError(), gl.NO_ERROR, "reset to NO_ERROR");
        true;
    "##);
    assert_eq!(ok.as_bool(), Some(true));
}

#[test]
fn repeated_context_method_and_constant_lookups() {
    for webgl2 in [false, true] {
        let mut h = TestHarness::new(webgl2);
        h.eval_ok(r#"
            function update(ctx) {
                for (let i = 0; i < 8192; ++i) {
                    ctx.enable(ctx.SCISSOR_TEST);
                    ctx.scissor(i, 2, 16, 8);
                    ctx.disable(ctx.SCISSOR_TEST);
                }
                return ctx.getParameter(ctx.SCISSOR_BOX)[0];
            }
            update(gl);
        "#);
        let start = std::time::Instant::now();
        assert_eq!(h.eval_ok("update(gl)").as_number(), Some(8191.));
        println!("WebGL{} state calls: {:?} for 8192 iterations", if webgl2 { 2 } else { 1 }, start.elapsed());
        assert_eq!(h.eval_ok("!gl.isEnabled(gl.SCISSOR_TEST) && gl.getError() === gl.NO_ERROR").as_bool(), Some(true));
    }
}

#[test]
fn webgl_typed_array_zero_copy_uploads() {
    let mut h = TestHarness::new(true);
    h.backend.set_next_webgl_reflection(Ok(sample_threejs_reflection()));
    let ok = h.eval_ok(r##"
        function assertEq(a, b, msg) {
            if (a !== b) throw new Error((msg || "assertEq") + ": expected " + b + ", got " + a);
        }
        // 1. Float32Array subarray with non-zero byteOffset + WebGL2 srcOffset & length
        const ab = new ArrayBuffer(32);
        const fullF32 = new Float32Array(ab);
        fullF32[0] = 1.0; fullF32[1] = 2.0; fullF32[2] = 3.0; fullF32[3] = 4.0;
        fullF32[4] = 5.0; fullF32[5] = 6.0; fullF32[6] = 7.0; fullF32[7] = 8.0;
        const subF32 = new Float32Array(ab, 8, 5); // [3, 4, 5, 6, 7]
        const vbo = gl.createBuffer();
        gl.bindBuffer(gl.ARRAY_BUFFER, vbo);
        // srcOffset=1, length=3 -> [4.0, 5.0, 6.0] (12 bytes)
        gl.bufferData(gl.ARRAY_BUFFER, subF32, gl.STATIC_DRAW, 1, 3);
        assertEq(gl.getBufferParameter(gl.ARRAY_BUFFER, gl.BUFFER_SIZE), 12, "vbo size 12");

        // 2. Uint16Array with srcOffset/length via bufferSubData
        const ebo = gl.createBuffer();
        gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, ebo);
        gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, 16, gl.STATIC_DRAW);
        const u16 = new Uint16Array([10, 20, 30, 40, 50]);
        // dstByteOffset=4, srcOffset=2, length=2 -> [30, 40] (4 bytes)
        gl.bufferSubData(gl.ELEMENT_ARRAY_BUFFER, 4, u16, 2, 2);

        // 3. DataView with non-zero byteOffset
        const dvBuf = new ArrayBuffer(12);
        const dvBytes = new Uint8Array(dvBuf);
        for (let i = 0; i < 12; i++) dvBytes[i] = 100 + i;
        const dv = new DataView(dvBuf, 3, 6); // [103, 104, 105, 106, 107, 108]
        const dvGlBuf = gl.createBuffer();
        gl.bindBuffer(gl.ARRAY_BUFFER, dvGlBuf);
        gl.bufferData(gl.ARRAY_BUFFER, dv, gl.DYNAMIC_DRAW, 1, 4); // [104, 105, 106, 107]

        // 4. Float16Array upload to texImage2D with srcOffset
        const f16 = new Float16Array([0.0, 0.5, 1.0, 2.0, 4.0, 8.0]);
        const tex = gl.createTexture();
        gl.bindTexture(gl.TEXTURE_2D, tex);
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA16F, 1, 1, 0, gl.RGBA, gl.HALF_FLOAT, f16, 2); // last 4 f16s: [1.0, 2.0, 4.0, 8.0]

        // 5. JS Array & Float32Array uniform uploads (with WebGL2 srcOffset/srcLength)
        const vs = gl.createShader(gl.VERTEX_SHADER);
        gl.shaderSource(vs, "#version 300 es\nvoid main(){gl_Position=vec4(0.0);}");
        gl.compileShader(vs);
        const fs = gl.createShader(gl.FRAGMENT_SHADER);
        gl.shaderSource(fs, "#version 300 es\nprecision highp float; out vec4 c; void main(){c=vec4(1.0);}");
        gl.compileShader(fs);
        const prog = gl.createProgram();
        gl.attachShader(prog, vs); gl.attachShader(prog, fs);
        gl.linkProgram(prog);
        gl.useProgram(prog);
        const locColor = gl.getUniformLocation(prog, "uColor");
        gl.uniform3fv(locColor, [0.1, 0.2, 0.3, 0.4, 0.5], 1, 3); // [0.2, 0.3, 0.4]
        const gotColor = gl.getUniform(prog, locColor);
        assertEq(Math.abs(gotColor[0] - 0.2) < 1e-5, true, "uColor[0]");
        assertEq(Math.abs(gotColor[2] - 0.4) < 1e-5, true, "uColor[2]");

        const locW2 = gl.getUniformLocation(prog, "uWeights[2]");
        gl.uniform1f(locW2, 42.5);
        assertEq(gl.getUniform(prog, locW2), 42.5, "uWeights[2]");
        assertEq(gl.getError(), gl.NO_ERROR, "no errors");
        true;
    "##);
    assert_eq!(ok.as_bool(), Some(true));

    let rec = h.backend.snapshot_record();
    assert_eq!(rec.buffer_writes.len(), 3, "expected 3 buffer_writes");
    // Write 0: Float32Array [4.0, 5.0, 6.0] at offset 0
    let mut expected_f32 = Vec::new();
    for f in [4.0f32, 5.0, 6.0] {
        expected_f32.extend_from_slice(&f.to_le_bytes());
    }
    assert_eq!(rec.buffer_writes[0].1, 0);
    assert_eq!(rec.buffer_writes[0].2, expected_f32);

    // Write 1: Uint16Array [30, 40] at offset 4
    let mut expected_u16 = Vec::new();
    for u in [30u16, 40] {
        expected_u16.extend_from_slice(&u.to_le_bytes());
    }
    assert_eq!(rec.buffer_writes[1].1, 4);
    assert_eq!(rec.buffer_writes[1].2, expected_u16);

    // Write 2: DataView slice [104, 105, 106, 107] at offset 0
    assert_eq!(rec.buffer_writes[2].1, 0);
    assert_eq!(rec.buffer_writes[2].2, vec![104, 105, 106, 107]);

    // Texture write: Float16Array [1.0, 2.0, 4.0, 8.0] -> IEEE754 binary16 LE bytes
    assert_eq!(rec.texture_writes.len(), 1);
    let expected_f16: Vec<u8> = [0x3C00u16, 0x4000, 0x4400, 0x4800]
        .iter()
        .flat_map(|v| v.to_le_bytes())
        .collect();
    assert_eq!(rec.texture_writes[0].data, expected_f16);
}

#[test]
fn webgl_vao_fbo_mrt_ubo_state_validation() {
    let mut h = TestHarness::new(true);
    let mut mrt_refl = sample_threejs_reflection();
    mrt_refl.frag_output_mask = 0b0011;
    h.backend.set_next_webgl_reflection(Ok(mrt_refl));
    let ok = h.eval_ok(r##"
        function assertEq(a, b, msg) {
            if (a !== b) throw new Error((msg || "assertEq") + ": expected " + b + ", got " + a);
        }
        // 1. VAO isolation
        const vboA = gl.createBuffer();
        const eboA = gl.createBuffer();
        const vboB = gl.createBuffer();
        const eboB = gl.createBuffer();
        const vaoA = gl.createVertexArray();
        const vaoB = gl.createVertexArray();

        gl.bindVertexArray(vaoA);
        gl.bindBuffer(gl.ARRAY_BUFFER, vboA);
        gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([0,0,0, 1,0,0, 1,1,0, 0,1,0, 0.5,0.5,0]), gl.STATIC_DRAW);
        gl.enableVertexAttribArray(0);
        gl.vertexAttribPointer(0, 3, gl.FLOAT, false, 12, 0);
        gl.vertexAttribDivisor(0, 0);
        gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, eboA);
        gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, new Uint8Array([0, 1, 2, 3, 4]), gl.STATIC_DRAW);

        gl.bindVertexArray(vaoB);
        gl.bindBuffer(gl.ARRAY_BUFFER, vboB);
        gl.bufferData(gl.ARRAY_BUFFER, new Int32Array([1, 2, 3, 4]), gl.STATIC_DRAW);
        gl.enableVertexAttribArray(1);
        gl.vertexAttribIPointer(1, 2, gl.INT, 8, 0);
        gl.vertexAttribDivisor(1, 2);
        gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, eboB);
        gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, new Uint16Array([0, 1, 2]), gl.STATIC_DRAW);

        assertEq(gl.getParameter(gl.ELEMENT_ARRAY_BUFFER_BINDING), eboB, "vaoB EBO");
        assertEq(gl.getVertexAttrib(0, gl.VERTEX_ATTRIB_ARRAY_ENABLED), false, "vaoB attr0 disabled");
        assertEq(gl.getVertexAttrib(1, gl.VERTEX_ATTRIB_ARRAY_ENABLED), true, "vaoB attr1 enabled");
        assertEq(gl.getVertexAttrib(1, gl.VERTEX_ATTRIB_ARRAY_INTEGER), true, "vaoB attr1 integer");
        assertEq(gl.getVertexAttrib(1, gl.VERTEX_ATTRIB_ARRAY_DIVISOR), 2, "vaoB attr1 divisor");

        gl.bindVertexArray(vaoA);
        assertEq(gl.getParameter(gl.ELEMENT_ARRAY_BUFFER_BINDING), eboA, "vaoA EBO restored");
        assertEq(gl.getVertexAttrib(0, gl.VERTEX_ATTRIB_ARRAY_ENABLED), true, "vaoA attr0 enabled");
        assertEq(gl.getVertexAttrib(1, gl.VERTEX_ATTRIB_ARRAY_ENABLED), false, "vaoA attr1 disabled");

        // 2. FBO completeness & MRT drawBuffers
        const fbo = gl.createFramebuffer();
        gl.bindFramebuffer(gl.FRAMEBUFFER, fbo);
        assertEq(gl.checkFramebufferStatus(gl.FRAMEBUFFER), gl.FRAMEBUFFER_INCOMPLETE_MISSING_ATTACHMENT, "empty FBO");

        // Attach a depth texture to COLOR_ATTACHMENT0 -> incomplete attachment
        const depthTex = gl.createTexture();
        gl.bindTexture(gl.TEXTURE_2D, depthTex);
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.DEPTH_COMPONENT24, 64, 64, 0, gl.DEPTH_COMPONENT, gl.UNSIGNED_INT, null);
        gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, depthTex, 0);
        assertEq(gl.checkFramebufferStatus(gl.FRAMEBUFFER), gl.FRAMEBUFFER_INCOMPLETE_ATTACHMENT, "depth on color slot");

        // Now attach valid color0 + color1 + depth RBO -> COMPLETE!
        assertEq(!!gl.getExtension("EXT_color_buffer_half_float"), true, "half-float render target support");
        const c0 = gl.createTexture();
        gl.bindTexture(gl.TEXTURE_2D, c0);
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA8, 64, 64, 0, gl.RGBA, gl.UNSIGNED_BYTE, null);
        const c1 = gl.createTexture();
        gl.bindTexture(gl.TEXTURE_2D, c1);
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA16F, 64, 64, 0, gl.RGBA, gl.HALF_FLOAT, null);
        const rbo = gl.createRenderbuffer();
        gl.bindRenderbuffer(gl.RENDERBUFFER, rbo);
        const supported = gl.getInternalformatParameter(gl.RENDERBUFFER, gl.RGBA8, gl.SAMPLES);
        assertEq(supported.join(","), "4,2", "multisample counts");
        for (let n = 0; n <= 4; ++n) {
            gl.renderbufferStorageMultisample(gl.RENDERBUFFER, n, gl.RGBA8, 4, 4);
            assertEq(gl.getRenderbufferParameter(gl.RENDERBUFFER, gl.RENDERBUFFER_SAMPLES),
                [0, 2, 2, 4, 4][n], "round up to a supported sample count");
        }
        gl.renderbufferStorageMultisample(gl.RENDERBUFFER, 1, gl.RGBA8, 64, 64);
        gl.framebufferRenderbuffer(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.RENDERBUFFER, rbo);
        assertEq(gl.getParameter(gl.SAMPLES), 2, "the storage asked for one sample has the fewest there are");
        assertEq(gl.getParameter(gl.SAMPLE_BUFFERS), 1, "one sample buffer");
        gl.readPixels(0, 0, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, new Uint8Array(4));
        assertEq(gl.getError(), gl.INVALID_OPERATION, "resolve before reading a sample buffer");
        gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT1, gl.TEXTURE_2D, c1, 0);
        assertEq(gl.checkFramebufferStatus(gl.FRAMEBUFFER), gl.FRAMEBUFFER_INCOMPLETE_MULTISAMPLE, "sample buffer and ordinary texture");
        gl.renderbufferStorage(gl.RENDERBUFFER, gl.DEPTH24_STENCIL8, 64, 64);

        gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT0, gl.TEXTURE_2D, c0, 0);
        gl.framebufferTexture2D(gl.FRAMEBUFFER, gl.COLOR_ATTACHMENT1, gl.TEXTURE_2D, c1, 0);
        gl.framebufferRenderbuffer(gl.FRAMEBUFFER, gl.DEPTH_STENCIL_ATTACHMENT, gl.RENDERBUFFER, rbo);
        gl.bindTexture(gl.TEXTURE_2D, null); // unbind attached texture from unit 0 (no feedback loop)
        assertEq(gl.checkFramebufferStatus(gl.FRAMEBUFFER), gl.FRAMEBUFFER_COMPLETE, "MRT FBO complete");

        gl.drawBuffers([gl.COLOR_ATTACHMENT0, gl.COLOR_ATTACHMENT1]);
        assertEq(gl.getParameter(gl.DRAW_BUFFER0), gl.COLOR_ATTACHMENT0, "DRAW_BUFFER0");
        assertEq(gl.getParameter(gl.DRAW_BUFFER1), gl.COLOR_ATTACHMENT1, "DRAW_BUFFER1");
        assertEq(gl.getParameter(gl.DRAW_BUFFER2), gl.NONE, "DRAW_BUFFER2");

        // 3. UBO bindBufferRange offset alignment check
        const ubo = gl.createBuffer();
        gl.bindBuffer(gl.UNIFORM_BUFFER, ubo);
        gl.bufferData(gl.UNIFORM_BUFFER, 512, gl.DYNAMIC_DRAW);
        assertEq(gl.getError(), gl.NO_ERROR, "clear before UBO range");
        assertEq(gl.getParameter(gl.UNIFORM_BUFFER_OFFSET_ALIGNMENT), 16, "Chrome's alignment on macOS");
        gl.bindBufferRange(gl.UNIFORM_BUFFER, 0, ubo, 136, 64); // unaligned!
        assertEq(gl.getError(), gl.INVALID_VALUE, "unaligned UBO offset must fail with INVALID_VALUE");
        gl.bindBufferRange(gl.UNIFORM_BUFFER, 0, ubo, 144, 64);
        assertEq(gl.getError(), gl.NO_ERROR, "aligned UBO offset succeeds");
        assertEq(gl.getIndexedParameter(gl.UNIFORM_BUFFER_START, 0), 144, "UBO start");
        assertEq(gl.getIndexedParameter(gl.UNIFORM_BUFFER_SIZE, 0), 64, "UBO size");
        gl.bindBufferRange(gl.UNIFORM_BUFFER, 0, ubo, 256, 128); // the reflected block's 128 bytes

        // 4. LINE_LOOP & TRIANGLE_FAN emulated index draws + lazy render-pass batching + fenceSync
        const vs = gl.createShader(gl.VERTEX_SHADER);
        gl.shaderSource(vs, "#version 300 es\nvoid main(){gl_Position=vec4(0.0);}");
        gl.compileShader(vs);
        const fs = gl.createShader(gl.FRAGMENT_SHADER);
        gl.shaderSource(fs, "#version 300 es\nprecision highp float; layout(location=0) out vec4 c0; layout(location=1) out vec4 c1; void main(){c0=vec4(1.0);c1=vec4(1.0);}");
        gl.compileShader(fs);
        const prog = gl.createProgram();
        gl.attachShader(prog, vs); gl.attachShader(prog, fs);
        gl.linkProgram(prog);
        gl.useProgram(prog);
        gl.uniformBlockBinding(prog, gl.getUniformBlockIndex(prog, "SceneUniforms"), 0);

        gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT);
        gl.drawArrays(gl.LINE_LOOP, 0, 4);                        // 4 verts -> 8 LineList indices
        gl.drawElements(gl.TRIANGLE_FAN, 5, gl.UNSIGNED_BYTE, 0); // 5 verts -> 9 TriangleList indices
        globalThis.__sync = gl.fenceSync(gl.SYNC_GPU_COMMANDS_COMPLETE, 0);
        // Same JS turn must remain unsignaled per WebGL2 sync timing-attack mitigation.
        assertEq(gl.clientWaitSync(globalThis.__sync, gl.SYNC_FLUSH_COMMANDS_BIT, 0), gl.TIMEOUT_EXPIRED, "sync unsignaled same turn");
        assertEq(gl.getSyncParameter(globalThis.__sync, gl.SYNC_STATUS), gl.UNSIGNALED, "SYNC_STATUS UNSIGNALED same turn");
        true;
    "##);
    assert_eq!(ok.as_bool(), Some(true));
    let _ = h.host.webgl.poll_events();
    let ok2 = h.eval_ok(r##"
        function assertEq(a, b, msg) {
            if (a !== b) throw new Error((msg || "assertEq") + ": expected " + b + ", got " + a);
        }
        const sync = globalThis.__sync;
        const waitRes = gl.clientWaitSync(sync, gl.SYNC_FLUSH_COMMANDS_BIT, 0);
        assertEq(waitRes === gl.CONDITION_SATISFIED || waitRes === gl.ALREADY_SIGNALED, true, "sync signaled");
        assertEq(gl.getSyncParameter(sync, gl.SYNC_STATUS), gl.SIGNALED, "SYNC_STATUS SIGNALED");
        gl.deleteSync(sync);
        assertEq(gl.getError(), gl.NO_ERROR, "final NO_ERROR");
        true;
    "##);
    assert_eq!(ok2.as_bool(), Some(true));

    // Verify lazy pass batching collapsed both draws into ONE RenderPass with 2 color attachments
    // and exact emulated index counts (8 for 4-vert LINE_LOOP, 9 for 5-vert TRIANGLE_FAN).
    let rec = h.backend.snapshot_record();
    let render_passes: Vec<_> = rec
        .submitted_commands
        .iter()
        .filter_map(|c| match c {
            GpuCommand::RenderPass { color_attachments, commands, .. } => Some((color_attachments, commands)),
            _ => None,
        })
        .collect();
    assert_eq!(render_passes.len(), 1, "consecutive draws on same FBO must batch into 1 RenderPass");
    assert_eq!(render_passes[0].0.len(), 2, "MRT pass should have 2 color attachments");
    let indexed_counts: Vec<u32> = render_passes[0]
        .1
        .iter()
        .filter_map(|cmd| match cmd {
            GpuRenderPassCmd::DrawIndexed { index_count, .. } => Some(*index_count),
            _ => None,
        })
        .collect();
    assert_eq!(indexed_counts, vec![8, 9], "LINE_LOOP(4)->8 and TRIANGLE_FAN(5)->9");
    let ib_offsets: Vec<u64> = render_passes[0]
        .1
        .iter()
        .filter_map(|cmd| match cmd {
            GpuRenderPassCmd::SetIndexBuffer { offset, .. } => Some(*offset),
            _ => None,
        })
        .collect();
    assert_eq!(ib_offsets, vec![0, 32], "consecutive emulated index uploads must not overlap in same pass");
    let last_two = &rec.buffer_writes[rec.buffer_writes.len() - 2..];
    let expected_loop: Vec<u8> = [0u32, 1, 1, 2, 2, 3, 3, 0].iter().flat_map(|v| v.to_le_bytes()).collect();
    let expected_fan: Vec<u8> = [0u32, 1, 2, 0, 2, 3, 0, 3, 4].iter().flat_map(|v| v.to_le_bytes()).collect();
    assert_eq!(last_two[0].2, expected_loop, "exact LINE_LOOP indices");
    assert_eq!(last_two[1].2, expected_fan, "exact TRIANGLE_FAN indices");
}

#[test]
fn webgl_extensions_and_anti_fingerprinting() {
    // WebGL 1 extensions + anti-fingerprinting
    let mut h1 = TestHarness::new(false);
    let ok1 = h1.eval_ok(r##"
        function assertEq(a, b, msg) {
            if (a !== b) throw new Error((msg || "assertEq") + ": expected " + b + ", got " + a);
        }
        const requiredGl1 = [
            "OES_vertex_array_object", "ANGLE_instanced_arrays",
            "OES_texture_float", "OES_texture_float_linear",
            "OES_texture_half_float", "OES_texture_half_float_linear",
            "OES_standard_derivatives", "WEBGL_depth_texture",
            "OES_element_index_uint", "EXT_blend_minmax",
            "WEBGL_draw_buffers", "EXT_shader_texture_lod",
            "EXT_frag_depth", "EXT_sRGB",
            "EXT_color_buffer_half_float", "WEBGL_color_buffer_float",
            "EXT_texture_filter_anisotropic", "WEBGL_lose_context"
        ];
        const supported = gl.getSupportedExtensions();
        for (const name of requiredGl1) {
            if (!supported.includes(name)) throw new Error("missing supported ext: " + name);
            const ext = gl.getExtension(name);
            if (!ext) throw new Error("getExtension returned null for " + name);
            // Case-insensitive lookup returns exact same object
            assertEq(gl.getExtension(name.toLowerCase()), ext, "ext identity " + name);
        }
        // Timer query MUST be blocked
        assertEq(gl.getExtension("EXT_disjoint_timer_query"), null, "timer query blocked");
        assertEq(gl.getExtension("EXT_disjoint_timer_query_webgl2"), null, "timer query gl2 blocked");
        assertEq(supported.includes("EXT_disjoint_timer_query"), false, "not listed");
        // What enumeration shows is Chrome's: the listing order, the interfaces, the attributes.
        const named = (n) => n.replace("EXT_sRGB", "EXT_texture_sRGB").toLowerCase();
        assertEq(supported.map(named).join(), supported.map(named).sort().join(), "extensions in order");
        const aniso = gl.getExtension("EXT_texture_filter_anisotropic");
        assertEq(String(aniso), "[object EXTTextureFilterAnisotropic]", "extension interface");
        assertEq(Object.keys(aniso).length, 0, "constants are the prototype's");
        assertEq(aniso.MAX_TEXTURE_MAX_ANISOTROPY_EXT, 0x84FF, "inherited constant");
        assertEq(Object.keys(gl.getContextAttributes()).join(), "alpha,antialias,depth,desynchronized,failIfMajorPerformanceCaveat,"
            + "powerPreference,premultipliedAlpha,preserveDrawingBuffer,stencil,xrCompatible", "attribute order");

        // Chrome's strings on macOS (even via WEBGL_debug_renderer_info!)
        assertEq(gl.getParameter(gl.VENDOR), "WebKit", "VENDOR");
        assertEq(gl.getParameter(gl.RENDERER), "WebKit WebGL", "RENDERER");
        const dbg = gl.getExtension("WEBGL_debug_renderer_info");
        assertEq(gl.getParameter(dbg.UNMASKED_VENDOR_WEBGL), "Google Inc. (Apple)", "UNMASKED_VENDOR");
        assertEq(gl.getParameter(dbg.UNMASKED_RENDERER_WEBGL), "ANGLE (Apple, ANGLE Metal Renderer: Apple M1, Unspecified Version)", "UNMASKED_RENDERER");

        // Exercise OES_vertex_array_object & ANGLE_instanced_arrays extension methods
        const vaoExt = gl.getExtension("OES_vertex_array_object");
        const vao = vaoExt.createVertexArrayOES();
        vaoExt.bindVertexArrayOES(vao);
        assertEq(vaoExt.isVertexArrayOES(vao), true, "isVertexArrayOES");
        assertEq(gl.getParameter(vaoExt.VERTEX_ARRAY_BINDING_OES), vao, "VAO binding query");

        const ang = gl.getExtension("ANGLE_instanced_arrays");
        ang.vertexAttribDivisorANGLE(0, 4);
        assertEq(gl.getVertexAttrib(0, ang.VERTEX_ATTRIB_ARRAY_DIVISOR_ANGLE), 4, "divisorANGLE");
        assertEq(gl.getError(), gl.NO_ERROR, "GL1 ext NO_ERROR");
        vaoExt.deleteVertexArrayOES(vao);
        assertEq(gl.getParameter(vaoExt.VERTEX_ARRAY_BINDING_OES), null, "deleting a bound VAO");
        assertEq(vaoExt.isVertexArrayOES(vao), false, "deleted VAO");
        assertEq(gl.getError(), gl.NO_ERROR, "VAO deletion");
        vaoExt.bindVertexArrayOES(vao);
        assertEq(gl.getError(), gl.INVALID_OPERATION, "binding a deleted VAO");
        true;
    "##);
    assert_eq!(ok1.as_bool(), Some(true));

    // WebGL 2 anti-fingerprinting check
    let mut h2 = TestHarness::new(true);
    let ok2 = h2.eval_ok(r##"
        function assertEq(a, b, msg) {
            if (a !== b) throw new Error((msg || "assertEq") + ": expected " + b + ", got " + a);
        }
        assertEq(gl.getExtension("EXT_disjoint_timer_query_webgl2"), null, "GL2 timer query null");
        assertEq(gl.getParameter(gl.VENDOR), "WebKit", "GL2 VENDOR");
        assertEq(gl.getParameter(gl.RENDERER), "WebKit WebGL", "GL2 RENDERER");
        const dbg = gl.getExtension("WEBGL_debug_renderer_info");
        assertEq(gl.getParameter(dbg.UNMASKED_VENDOR_WEBGL), "Google Inc. (Apple)", "GL2 UNMASKED_VENDOR");
        assertEq(gl.getParameter(dbg.UNMASKED_RENDERER_WEBGL), "ANGLE (Apple, ANGLE Metal Renderer: Apple M1, Unspecified Version)", "GL2 UNMASKED_RENDERER");
        assertEq(gl.getExtension("EXT_color_buffer_float") !== null, true, "GL2 float FBO");
        true;
    "##);
    assert_eq!(ok2.as_bool(), Some(true));
}

struct MockCorsImageProvider;

#[test]
fn tex_image_2d_preserves_high_precision_dom_samples() {
    use makepad_web_webgl::{DecodedImage, ExternalPixels};
    struct Pixels(fn(u16) -> [u16; 4]);
    impl ExternalImageProvider for Pixels {
        fn resolve_decoded_image(&mut self, _: &mut Vm, _: JsValue) -> Result<Option<DecodedImage>, JsException> {
            let pixels = (0..8).flat_map(self.0).collect();
            Ok(Some(DecodedImage { width: 8, height: 1, pixels: ExternalPixels::Rgba16(pixels),
                origin_clean: true, bitmap: None }))
        }
    }
    let mut h = TestHarness::new(true);
    h.host.webgl.set_external_image_provider(Some(Box::new(Pixels(|i| [i * 64, 0, 0, u16::MAX]))));
    let result = h.eval_ok("gl.bindTexture(gl.TEXTURE_2D, gl.createTexture());
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGB10_A2, 8, 1, 0, gl.RGBA, gl.UNSIGNED_INT_2_10_10_10_REV, {});
        gl.getError() === gl.NO_ERROR");
    assert_eq!(result.as_bool(), Some(true));
    let expected: Vec<u8> = (0..8u32).flat_map(|r| (r | (3 << 30)).to_le_bytes()).collect();
    assert_eq!(h.backend.snapshot_record().texture_writes.last().unwrap().data, expected);

    // A display-p3 unpack moves the sRGB colours to those primaries.
    h.host.webgl.set_external_image_provider(Some(Box::new(Pixels(|_| [u16::MAX, 0, 0, u16::MAX]))));
    let space = h.eval_ok("gl.unpackColorSpace = 'display-p3'; gl.unpackColorSpace = 'rec2020';
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, {});
        gl.unpackColorSpace === 'display-p3' && gl.getError() === gl.NO_ERROR");
    assert_eq!(space.as_bool(), Some(true), "an unknown colour space changes nothing");
    assert_eq!(h.backend.snapshot_record().texture_writes.last().unwrap().data[..4], [234, 51, 35, 255]);
}

impl ExternalImageProvider for MockCorsImageProvider {
    fn resolve_image(&mut self, vm: &mut Vm, val: JsValue) -> Result<Option<ExternalImageData>, JsException> {
        let Some(obj) = val.as_obj() else { return Ok(None); };
        let k_tag = vm.atoms.intern("__mockImg");
        let Some((makepad_js::object::SlotValue::Data(tag_v), _)) = vm.get_own(obj, k_tag) else {
            return Ok(None);
        };
        if !vm.truthy(tag_v) {
            return Ok(None);
        }
        let k_clean = vm.atoms.intern("originClean");
        let clean = match vm.get_own(obj, k_clean) {
            Some((makepad_js::object::SlotValue::Data(v), _)) => vm.truthy(v),
            _ => true,
        };
        Ok(Some(ExternalImageData {
            width: 2,
            height: 2,
            rgba8: vec![255u8; 16],
            origin_clean: clean,
            bitmap: None,
        }))
    }
}

#[test]
fn webgl_cors_taint_security_error() {
    let mut h = TestHarness::new(true);
    h.host.webgl.set_external_image_provider(Some(Box::new(MockCorsImageProvider)));
    assert!(h.host.webgl.is_context_origin_clean(h.ctx_id));

    let ok = h.eval_ok(r##"
        function assertEq(a, b, msg) {
            if (a !== b) throw new Error((msg || "assertEq") + ": expected " + b + ", got " + a);
        }
        const tex = gl.createTexture();
        gl.bindTexture(gl.TEXTURE_2D, tex);

        // Same-origin clean image succeeds + readPixels succeeds
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, { __mockImg: true, originClean: true });
        const px = new Uint8Array(16);
        gl.readPixels(0, 0, 2, 2, gl.RGBA, gl.UNSIGNED_BYTE, px);
        assertEq(gl.getError(), gl.NO_ERROR, "clean upload + readPixels");

        // Cross-origin tainted image throws SecurityError on texImage2D!
        let texErrName = null;
        try {
            gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, { __mockImg: true, originClean: false });
        } catch (e) {
            texErrName = e.name;
        }
        assertEq(texErrName, "SecurityError", "texImage2D SecurityError");

        // The rejected data never reaches the context: it stays clean and readPixels works.
        gl.readPixels(0, 0, 2, 2, gl.RGBA, gl.UNSIGNED_BYTE, px);
        assertEq(gl.getError(), gl.NO_ERROR, "readPixels after the rejected upload");
        true;
    "##);
    assert_eq!(ok.as_bool(), Some(true));
    assert!(h.host.webgl.is_context_origin_clean(h.ctx_id), "a rejected cross-origin upload leaves the context clean");
}

#[test]
fn webgl_context_lost_and_restore() {
    let mut h = TestHarness::new(true);
    h.host.webgl.mark_context_tainted(h.ctx_id);
    let ok = h.eval_ok(r##"
        function assertEq(a, b, msg) {
            if (a !== b) throw new Error((msg || "assertEq") + ": expected " + b + ", got " + a);
        }
        const loseExt = gl.getExtension("WEBGL_lose_context");
        const oldBuffer = gl.createBuffer();
        gl.bindBuffer(gl.ARRAY_BUFFER, oldBuffer);
        gl.drawingBufferColorSpace = "display-p3";
        gl.unpackColorSpace = "display-p3";
        gl.viewport(1, 2, 3, 4);
        gl.enable(gl.DEPTH_TEST);
        assertEq(gl.isContextLost(), false, "initially alive");

        // Lose context
        loseExt.loseContext();
        assertEq(gl.isContextLost(), true, "lost after loseContext");
        assertEq(gl.getError(), gl.CONTEXT_LOST_WEBGL, "first error CONTEXT_LOST_WEBGL");
        assertEq(gl.getError(), gl.NO_ERROR, "subsequent error NO_ERROR");
        assertEq(gl.getContextAttributes(), null, "attrs null when lost");
        const inert = gl.createBuffer();
        assertEq(inert !== null, true, "lost context creates an inert buffer handle");
        assertEq(gl.isBuffer(inert), false, "inert buffer has no storage");
        assertEq(gl.isEnabled(gl.DEPTH_TEST), false, "isEnabled false when lost");
        assertEq(gl.drawingBufferWidth, 0, "width 0 when lost");
        // Draws/clears suppressed cleanly with no crash
        gl.clear(gl.COLOR_BUFFER_BIT);
        gl.drawArrays(gl.TRIANGLES, 0, 3);
        gl.flush();

        loseExt.restoreContext();
        assertEq(gl.getError(), gl.INVALID_OPERATION, "dispatch has not authorized restore");
        true;
    "##);
    assert_eq!(ok.as_bool(), Some(true));
    let lost = h.host.webgl.poll_events();
    assert!(matches!(lost.as_slice(), [WebGlContextEventNotice::ContextLost { .. }]));
    h.host.webgl.finish_context_lost_event(h.ctx_id, true);
    let ok = h.eval_ok(r##"
        loseExt.restoreContext();
        loseExt.restoreContext();
        assertEq(gl.isContextLost(), true, "defer restoration until the following turn");
        assertEq(gl.getError(), gl.NO_ERROR, "requesting restoration twice is allowed");
        true;
    "##);
    assert_eq!(ok.as_bool(), Some(true));
    let events = h.host.webgl.poll_events();
    assert!(matches!(events.as_slice(), [WebGlContextEventNotice::ContextRestored { .. }]));
    assert!(!h.host.webgl.is_context_origin_clean(h.ctx_id));
    let ok = h.eval_ok(r##"
        assertEq(gl.isContextLost(), false, "restored");
        assertEq(gl.getError(), gl.NO_ERROR, "restored NO_ERROR");
        assertEq(gl.drawingBufferWidth, 320, "width restored");
        assertEq(gl.isEnabled(gl.DEPTH_TEST), false, "state reset to defaults");
        assertEq(gl.getContextAttributes().alpha, true, "attrs restored");
        assertEq(gl.getExtension("WEBGL_lose_context"), loseExt, "loss extension survives");
        assertEq(gl.drawingBufferColorSpace, "display-p3", "canvas color space survives");
        assertEq(gl.unpackColorSpace, "srgb", "pixel store resets");
        assertEq(gl.getParameter(gl.VIEWPORT)[2], gl.drawingBufferWidth, "viewport resets");
        assertEq(gl.getParameter(gl.ARRAY_BUFFER_BINDING), null, "binding resets");
        const b = gl.createBuffer();
        gl.bindBuffer(gl.ARRAY_BUFFER, b);
        assertEq(gl.isBuffer(b), true, "new buffer works after restore");
        assertEq(gl.isBuffer(oldBuffer), false, "pre-loss object stays stale");
        assertEq(gl.isBuffer(inert), false, "inert object stays stale");
        true;
    "##);
    assert_eq!(ok.as_bool(), Some(true));

    h.eval_ok("loseExt.loseContext(); gl.getError()");
    assert!(matches!(h.host.webgl.poll_events().as_slice(), [WebGlContextEventNotice::ContextLost { .. }]));
    h.host.webgl.finish_context_lost_event(h.ctx_id, false);
    assert_eq!(h.eval_ok("loseExt.restoreContext(); gl.getError() === gl.INVALID_OPERATION").as_bool(), Some(true));
    assert!(h.host.webgl.poll_events().is_empty());
}

#[test]
fn webgl_threejs_init_probe_js() {
    let mut h = TestHarness::new(true);
    // Verify JS WebGLContextAttributes parsing roundtrip + GC stress safety.
    let parsed_opts = h
        .js
        .eval_with_host(
            "({ alpha: false, depth: true, stencil: true, antialias: false, preserveDrawingBuffer: true, powerPreference: 'high-performance' })",
            "opts.js",
            &mut h.host,
        )
        .expect("eval opts");
    let opts = h
        .js
        .with_context(Some(&mut h.host), |cx| parse_context_options(cx, parsed_opts))
        .expect("parse_context_options");
    assert!(!opts.alpha && opts.depth && opts.stencil && !opts.antialias && opts.preserve_drawing_buffer);
    assert_eq!(opts.power_preference, WebGlPowerPreference::HighPerformance);

    h.js.set_stress_gc(true);
    h.eval_ok(r##"
        function assert(cond, msg) { if (!cond) throw new Error(msg || "assertion failed"); }

        // --- 1. Three.js r160 WebGLExtensions probe ---
        const extCache = {};
        function getExt(name) {
            if (name in extCache) return extCache[name];
            const e = gl.getExtension(name);
            extCache[name] = e;
            return e;
        }
        const probeList = [
            "EXT_color_buffer_float", "EXT_color_buffer_half_float",
            "OES_texture_float_linear", "EXT_texture_filter_anisotropic",
            "MOZ_EXT_texture_filter_anisotropic", "WEBKIT_EXT_texture_filter_anisotropic",
            "WEBGL_compressed_texture_s3tc", "WEBGL_compressed_texture_astc",
            "EXT_disjoint_timer_query_webgl2", "WEBGL_lose_context", "WEBGL_debug_renderer_info"
        ];
        for (const n of probeList) getExt(n);
        assert(extCache["EXT_disjoint_timer_query_webgl2"] === null, "timer query must be null");
        assert(extCache["EXT_color_buffer_float"] !== null, "float FBO ext");

        // --- 2. Three.js r160 WebGLCapabilities probe ---
        const isWebGL2 = (typeof WebGL2RenderingContext !== "undefined" && gl instanceof WebGL2RenderingContext);
        assert(isWebGL2 === true, "WebGL2 detected");
        assert(gl.getParameter(gl.VERSION).indexOf("WebGL 2") !== -1, "VERSION string");
        assert(gl.getParameter(gl.SHADING_LANGUAGE_VERSION).indexOf("3.00") !== -1, "GLSL ES 3.00 string");

        const vHigh = gl.getShaderPrecisionFormat(gl.VERTEX_SHADER, gl.HIGH_FLOAT);
        const fHigh = gl.getShaderPrecisionFormat(gl.FRAGMENT_SHADER, gl.HIGH_FLOAT);
        const fMed = gl.getShaderPrecisionFormat(gl.FRAGMENT_SHADER, gl.MEDIUM_FLOAT);
        assert(vHigh.precision > 0 && fHigh.precision > 0 && fMed.precision > 0, "highp precision");

        const caps = {
            maxTextures: gl.getParameter(gl.MAX_TEXTURE_IMAGE_UNITS),
            maxVertexTextures: gl.getParameter(gl.MAX_VERTEX_TEXTURE_IMAGE_UNITS),
            maxTextureSize: gl.getParameter(gl.MAX_TEXTURE_SIZE),
            maxCubemapSize: gl.getParameter(gl.MAX_CUBE_MAP_TEXTURE_SIZE),
            max3DTextureSize: gl.getParameter(gl.MAX_3D_TEXTURE_SIZE),
            maxArrayTextureLayers: gl.getParameter(gl.MAX_ARRAY_TEXTURE_LAYERS),
            maxAttributes: gl.getParameter(gl.MAX_VERTEX_ATTRIBS),
            maxVertexUniforms: gl.getParameter(gl.MAX_VERTEX_UNIFORM_VECTORS),
            maxVaryings: gl.getParameter(gl.MAX_VARYING_VECTORS),
            maxFragmentUniforms: gl.getParameter(gl.MAX_FRAGMENT_UNIFORM_VECTORS),
            maxSamples: gl.getParameter(gl.MAX_SAMPLES),
            maxAnisotropy: gl.getParameter(extCache["EXT_texture_filter_anisotropic"].MAX_TEXTURE_MAX_ANISOTROPY_EXT),
            samplesList: gl.getInternalformatParameter(gl.RENDERBUFFER, gl.RGBA8, gl.SAMPLES),
        };
        assert(caps.maxTextures >= 16 && caps.maxTextureSize >= 4096, "caps thresholds");
        assert(caps.maxAnisotropy >= 4 && caps.samplesList.length > 0, "aniso & MSAA samples");

        // --- 3. Three.js r160 WebGLState init + empty fallback textures ---
        gl.clearColor(0, 0, 0, 1);
        gl.clearDepth(1);
        gl.clearStencil(0);
        gl.enable(gl.DEPTH_TEST);
        gl.depthFunc(gl.LEQUAL);
        gl.frontFace(gl.CCW);
        gl.cullFace(gl.BACK);
        gl.enable(gl.CULL_FACE);
        gl.enable(gl.BLEND);
        gl.blendEquation(gl.FUNC_ADD);
        gl.blendFunc(gl.SRC_ALPHA, gl.ONE_MINUS_SRC_ALPHA);
        gl.viewport(0, 0, canvas.width, canvas.height);
        gl.scissor(0, 0, canvas.width, canvas.height);

        const emptyData = new Uint8Array(4);
        const t2d = gl.createTexture();
        gl.bindTexture(gl.TEXTURE_2D, t2d);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.NEAREST);
        gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.NEAREST);
        gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, 1, 1, 0, gl.RGBA, gl.UNSIGNED_BYTE, emptyData);

        const tCube = gl.createTexture();
        gl.bindTexture(gl.TEXTURE_CUBE_MAP, tCube);
        for (let f = 0; f < 6; f++) {
            gl.texImage2D(gl.TEXTURE_CUBE_MAP_POSITIVE_X + f, 0, gl.RGBA, 1, 1, 0, gl.RGBA, gl.UNSIGNED_BYTE, emptyData);
        }

        const t3d = gl.createTexture();
        gl.bindTexture(gl.TEXTURE_3D, t3d);
        gl.texImage3D(gl.TEXTURE_3D, 0, gl.RGBA, 1, 1, 1, 0, gl.RGBA, gl.UNSIGNED_BYTE, emptyData);

    "##);
    h.backend.set_next_webgl_reflection(Ok(sample_threejs_reflection()));
    let ok = h.eval_ok(r##"
        // --- 4. Three.js r160 WebGLPrograms compile/link/reflect/draw ---
        const vs = gl.createShader(gl.VERTEX_SHADER);
        gl.shaderSource(vs, "#version 300 es\nin vec3 position; uniform mat4 modelViewMatrix; void main(){ gl_Position = modelViewMatrix * vec4(position, 1.0); }");
        gl.compileShader(vs);
        assert(gl.getShaderParameter(vs, gl.COMPILE_STATUS) === true, "vs compiled");

        const fs = gl.createShader(gl.FRAGMENT_SHADER);
        gl.shaderSource(fs, "#version 300 es\nprecision highp float; uniform vec3 uColor; uniform sampler2D uMap; out vec4 pc_fragColor; void main(){ pc_fragColor = vec4(uColor, 1.0); }");
        gl.compileShader(fs);
        assert(gl.getShaderParameter(fs, gl.COMPILE_STATUS) === true, "fs compiled");

        const program = gl.createProgram();
        gl.attachShader(program, vs);
        gl.attachShader(program, fs);
        gl.linkProgram(program);
        assert(gl.getProgramParameter(program, gl.LINK_STATUS) === true, "program linked");
        assert(gl.getProgramParameter(program, gl.ACTIVE_ATTRIBUTES) === 3, "active attribs");
        assert(gl.getProgramParameter(program, gl.ACTIVE_UNIFORMS) === 4, "active uniforms");
        assert(gl.getActiveAttrib(program, 0).name === "position", "attrib 0 name");
        assert(gl.getActiveUniform(program, 0).name === "modelViewMatrix", "uniform 0 name");
        const weights = gl.getActiveUniform(program, 3);
        assert(weights instanceof WebGLActiveInfo && !Object.keys(weights).length, "active info prototype");
        assert(weights.name === "uWeights[0]" && weights.size === 4 && weights.type === gl.FLOAT, "active info fields");
        assert(gl.getAttribLocation(program, "position") === 0, "position loc");

        gl.useProgram(program);
        const ubo = gl.createBuffer();
        gl.bindBufferBase(gl.UNIFORM_BUFFER, 0, ubo);
        gl.bufferData(gl.UNIFORM_BUFFER, 128, gl.DYNAMIC_DRAW);
        gl.uniformBlockBinding(program, gl.getUniformBlockIndex(program, "SceneUniforms"), 0);
        const mv = new Float32Array([1,0,0,0, 0,1,0,0, 0,0,1,0, 0,0,0,1]);
        gl.uniformMatrix4fv(gl.getUniformLocation(program, "modelViewMatrix"), false, mv);
        gl.uniform3fv(gl.getUniformLocation(program, "uColor"), [1.0, 0.5, 0.25]);
        gl.activeTexture(gl.TEXTURE0);
        gl.bindTexture(gl.TEXTURE_2D, t2d);
        gl.uniform1i(gl.getUniformLocation(program, "uMap"), 0);

        const vao = gl.createVertexArray();
        gl.bindVertexArray(vao);
        const vbo = gl.createBuffer();
        gl.bindBuffer(gl.ARRAY_BUFFER, vbo);
        gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([0,0.5,0, -0.5,-0.5,0, 0.5,-0.5,0]), gl.STATIC_DRAW);
        gl.enableVertexAttribArray(0);
        gl.vertexAttribPointer(0, 3, gl.FLOAT, false, 12, 0);

        gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT);
        gl.drawArrays(gl.TRIANGLES, 0, 3);
        gl.flush();

        gl.deleteShader(vs);
        gl.deleteShader(fs);
        assert(gl.getError() === gl.NO_ERROR, "zero GL errors after Three.js init probe");
        const maxCombined = gl.getParameter(gl.MAX_COMBINED_TEXTURE_IMAGE_UNITS);
        assert(maxCombined >= 32, "WebGL2 requires at least 32 combined texture units");
        for (let u = 0; u < maxCombined; u++) {
            gl.activeTexture(gl.TEXTURE0 + u);
        }
        assert(gl.getError() === gl.NO_ERROR, "zero GL errors across all combined texture units");
        gl.activeTexture(gl.TEXTURE0 + maxCombined);
        assert(gl.getError() === gl.INVALID_ENUM, "out-of-range texture unit records INVALID_ENUM");
        gl.activeTexture(gl.TEXTURE0);
        true;
    "##);
    assert_eq!(ok.as_bool(), Some(true));

    let presented = h.host.webgl.present_context(h.ctx_id).expect("present").expect("dirty canvas");
    assert_eq!((presented.width, presented.height), (320, 240));
    let rec = h.backend.snapshot_record();
    assert!(!rec.submitted_commands.is_empty(), "expected submitted GPU commands");
}

/// `texImage2D` with `ImageBitmap`s: through the embedder's bitmap hook (objects tagged
/// `__bitmap`; `__closed` ones are closed), and bitmap- or `ImageData`-shaped objects read
/// directly. Closed, empty or short sources record INVALID_OPERATION and upload nothing; a
/// tainted one throws SecurityError.
#[test]
fn webgl_tex_image_2d_reads_image_bitmaps() {
    let mut h = TestHarness::new(true);
    h.host.webgl.set_image_bitmap_provider(Some(Box::new(
        |vm: &mut Vm, val: JsValue| -> Result<Option<ExternalImageData>, JsException> {
            let Some(obj) = val.as_obj() else { return Ok(None) };
            let mut flag = |name: &str| {
                let k = vm.atoms.intern(name);
                matches!(vm.get_own(obj, k), Some((makepad_js::object::SlotValue::Data(v), _)) if vm.truthy(v))
            };
            if !flag("__bitmap") {
                return Ok(None);
            }
            let (width, height, rgba8) = if flag("__closed") { (0, 0, Vec::new()) }
                else if flag("__rows") { (1, 2, vec![24, 16, 8, 32, 90, 60, 30, 128]) }
                else { (1, 1, vec![9, 8, 7, 255]) };
            Ok(Some(ExternalImageData { width, height, rgba8, origin_clean: true, bitmap: Some(flag("__premultiplied")) }))
        },
    )));
    let got = h.eval_ok(r##"
        const tex = gl.createTexture();
        gl.bindTexture(gl.TEXTURE_2D, tex);
        const up = (src) => {
            try { gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, src); }
            catch (e) { return e.name; }
            return gl.getError();
        };
        [
            up({ __bitmap: true }),
            up({ width: 1, height: 1, data: new Uint8ClampedArray([1, 2, 3, 4]) }),
            up({ width: 1, height: 1, _mp_rgba: new Uint8Array([5, 6, 7, 8]), close() {} }),
            up({ width: 1, height: 1, rgba8: new Uint8Array([10, 11, 12, 13]) }),
            up({ __bitmap: true, __closed: true }),
            up({ width: 0, height: 0, close() {} }),
            up({ width: 2, height: 2, data: new Uint8Array(4) }),
            up({ width: 1, height: 1, data: new Uint8Array(4), originClean: false }),
        ].join(",");
    "##);
    let got = h.js.to_rust_string(got).unwrap_or_default();
    assert_eq!(got, "0,0,0,0,1282,1282,1282,SecurityError", "per source: getError() or the thrown name");
    let uploads: Vec<Vec<u8>> = h.backend.snapshot_record().texture_writes.into_iter().map(|w| w.data).collect();
    assert_eq!(uploads, vec![vec![9, 8, 7, 255], vec![1, 2, 3, 4], vec![5, 6, 7, 8], vec![10, 11, 12, 13]], "only usable sources upload");
    let result = h.eval_ok(r##"
        gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, true);
        gl.pixelStorei(gl.UNPACK_PREMULTIPLY_ALPHA_WEBGL, true);
        [up({__bitmap: true, __rows: true}), up({__bitmap: true, __rows: true, __premultiplied: true})].join(",");
    "##);
    assert_eq!(h.js.to_rust_string(result).unwrap(), "0,0", "both bitmap alpha modes upload");
    let writes = h.backend.snapshot_record().texture_writes;
    assert_eq!(writes.len(), 6);
    for write in &writes[4..] {
        assert_eq!(write.data, [24,16,8,32, 90,60,30,128], "bitmap rows and alpha are preserved");
        assert!(!write.layout.flip_y && !write.layout.premultiply_alpha, "GPU sees converted rows");
    }
}

#[test]
fn webgl_uploads_convert_client_rows_and_validate_pbo_sources() {
    let mut h = TestHarness::new(true);
    h.eval_ok(r##"
        function error(expected, what) {
            const actual = gl.getError();
            if (actual !== expected) throw new Error(what + ": " + actual);
        }
        const t = gl.TEXTURE_2D, p = gl.PIXEL_UNPACK_BUFFER, invalid = gl.INVALID_OPERATION;
        gl.bindTexture(t, gl.createTexture());
        const image = src => gl.texImage2D(t, 0, gl.RGB8, 1, 2, 0, gl.RGB, gl.UNSIGNED_BYTE, src);
        const sub = src => gl.texSubImage2D(t, 0, 0, 0, 1, 2, gl.RGB, gl.UNSIGNED_BYTE, src);
        const bytes = new Uint8Array([99,98, 1,2,3,0, 4,5,6]);
        image(bytes.subarray(2)); error(0, "view byte range");
        image(new DataView(bytes.buffer, 2)); error(invalid, "a DataView is no pixel view");
        image(bytes.subarray(3)); error(invalid, "short source");
        sub(2); error(invalid, "offset without buffer");
        gl.bindBuffer(p, gl.createBuffer());
        gl.bufferData(p, bytes, gl.STATIC_DRAW);
        sub(2); error(0, "row padding and PBO byte offset");
        sub(3); error(invalid, "short buffer");
        sub(-1); error(gl.INVALID_VALUE, "negative byte offset");
        sub(bytes); error(invalid, "view with buffer");
        sub({width: 1, height: 2, data: bytes}); error(invalid, "image with buffer");
        gl.texImage2D(t, 0, gl.R16F, 1, 1, 0, gl.RED, gl.HALF_FLOAT, 1); error(invalid, "unaligned offset");
        gl.bindBuffer(p, null);
        gl.texSubImage2D(t, 0, 0, 0, 1, 1, gl.RGBA, gl.UNSIGNED_BYTE, bytes);
        error(invalid, "RGB8 still defined after failed redefinition");
        gl.pixelStorei(gl.UNPACK_ROW_LENGTH, 2);
        gl.pixelStorei(gl.UNPACK_SKIP_PIXELS, 1);
        const depthStencil = new Uint32Array(bytes.buffer, 0, 2);
        gl.texImage2D(t, 0, gl.DEPTH24_STENCIL8, 1, 1, 0, gl.DEPTH_STENCIL, gl.UNSIGNED_INT_24_8, depthStencil);
        error(0, "raw depth/stencil with skip");
        gl.pixelStorei(gl.UNPACK_ROW_LENGTH, 0);
        gl.pixelStorei(gl.UNPACK_SKIP_PIXELS, 0);
        gl.bindTexture(gl.TEXTURE_3D, gl.createTexture());
        const volume = src => gl.texImage3D(gl.TEXTURE_3D, 0, gl.RGB8, 1, 1, 2, 0, gl.RGB, gl.UNSIGNED_BYTE, src);
        volume(bytes.subarray(2)); error(0, "two client slices");
        gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, true);
        volume(bytes); error(invalid, "flip on 3D view");
        gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, false);
        gl.pixelStorei(gl.UNPACK_PREMULTIPLY_ALPHA_WEBGL, true);
        gl.bindBuffer(p, gl.createBuffer());
        gl.bufferData(p, bytes, gl.STATIC_DRAW);
        volume(0); error(invalid, "premultiply on 3D buffer offset");
    "##);
    let writes = h.backend.snapshot_record().texture_writes;
    assert_eq!(writes.len(), 4, "failed uploads never write");
    for i in [0, 1, 3] {
        assert_eq!(writes[i].data, [1,2,3,255, 4,5,6,255], "write {i} expands both RGB pixels");
        assert_eq!(writes[i].layout.bytes_per_row, Some(4), "tight RGBA stride");
        assert_eq!(writes[i].layout.rows_per_image, Some(writes[i].layout.height), "tight slice stride");
    }
    assert_eq!(writes[2].layout.offset, 4, "raw upload skips one packed texel");
    assert_eq!(writes[2].layout.bytes_per_row, Some(8), "raw upload retains client stride");
    assert_eq!(&writes[2].data[4..8], &[3,0,4,5], "raw bytes reach the GPU intact");
}

/// The GL error code alone hides why the device refused work: the reason reaches the page once
/// per distinct message, as a diagnostic the runtime prints to the console. A pipeline state the
/// device refused is not asked for again on the next draw.
#[test]
fn gpu_refusals_carry_their_reason_once() {
    let mut h = TestHarness::new(true);
    let too_big = 512 * 1024 * 1024;
    let err = h.eval_ok(&format!(
        "const b = gl.createBuffer(); gl.bindBuffer(gl.ARRAY_BUFFER, b);
         gl.bufferData(gl.ARRAY_BUFFER, {too_big}, gl.STATIC_DRAW);
         gl.bufferData(gl.ARRAY_BUFFER, {too_big}, gl.STATIC_DRAW); gl.getError()"
    ));
    assert_eq!(err.as_number(), Some(f64::from(makepad_web_webgl::constants::OUT_OF_MEMORY)));
    let notes = h.host.webgl.poll_events();
    let [WebGlContextEventNotice::Diagnostic { ctx_id, message }] = notes.as_slice() else { panic!("one diagnostic: {notes:?}") };
    assert_eq!(*ctx_id, h.ctx_id);
    assert!(message.contains("max_buffer_size"), "{message}");
    assert!(h.host.webgl.poll_events().is_empty(), "a reason is told once");

    let mut refl = sample_threejs_reflection();
    (refl.uniforms, refl.uniform_blocks, refl.rt_uniform_offset, refl.frag_y_uniform_offset) = (Vec::new(), Vec::new(), None, None);
    refl.attributes.truncate(1);
    refl.default_uniform_block_bytes = 0;
    h.backend.set_next_webgl_reflection(Ok(refl));
    h.backend.fail_next_render_pipeline(GpuError::ShaderCompile("payload refused".into()));
    let errs = h.eval_ok(r##"
        const sh = (t, src) => { const s = gl.createShader(t); gl.shaderSource(s, src); gl.compileShader(s); return s; };
        const p = gl.createProgram();
        gl.attachShader(p, sh(gl.VERTEX_SHADER, "#version 300 es\nin vec3 position; void main(){ gl_Position = vec4(position, 1.0); }"));
        gl.attachShader(p, sh(gl.FRAGMENT_SHADER, "#version 300 es\nprecision highp float; out vec4 c; void main(){ c = vec4(1.0); }"));
        gl.linkProgram(p); gl.useProgram(p);
        gl.bindBuffer(gl.ARRAY_BUFFER, gl.createBuffer());
        gl.bufferData(gl.ARRAY_BUFFER, new Float32Array(9), gl.STATIC_DRAW);
        gl.enableVertexAttribArray(0); gl.vertexAttribPointer(0, 3, gl.FLOAT, false, 0, 0);
        const errs = [];
        for (let i = 0; i < 2; i++) { gl.drawArrays(gl.TRIANGLES, 0, 3); errs.push(gl.getError()); }
        errs.join() === [gl.INVALID_OPERATION, gl.INVALID_OPERATION].join()"##);
    assert_eq!(errs.as_bool(), Some(true), "both draws in the refused state fail");
    assert!(h.backend.snapshot_record().render_pipelines.is_empty(), "the refused state is not asked for again");
    let notes = h.host.webgl.poll_events();
    assert!(matches!(notes.as_slice(), [WebGlContextEventNotice::Diagnostic { message, .. }] if message.contains("payload refused")), "{notes:?}");
}
