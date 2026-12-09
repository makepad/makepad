#![forbid(unsafe_code)]

use std::any::{Any, TypeId};
use std::sync::Arc;

use makepad_js::{GcTracer, HostClassId, HostTraceHook, JsContext, JsRuntime, JsValue};
use makepad_web_types::{GpuBackend, GpuCommand, GpuRenderTarget, MockGpuBackend};
use makepad_web_webgpu::{create_canvas_context, install_webgpu, poll_devices, WebGpuHostState};

struct TestHost {
    webgpu: WebGpuHostState,
}

impl TestHost {
    fn new(backend: Arc<MockGpuBackend>) -> Self {
        Self {
            webgpu: WebGpuHostState::new(backend, "https://threejs.org".to_string(), true),
        }
    }
}

impl HostTraceHook for TestHost {
    fn mark_host_roots(&mut self, tracer: &mut GcTracer<'_>) {
        self.webgpu.mark_roots(tracer);
    }

    fn trace_host_object(&mut self, class_id: HostClassId, data_id: u64, tracer: &mut GcTracer<'_>) {
        self.webgpu.trace_object(class_id, data_id, tracer);
    }

    fn finalize_host_object(&mut self, class_id: HostClassId, data_id: u64) {
        self.webgpu.finalize_object(class_id, data_id);
    }

    fn host_extension_mut(&mut self, type_id: TypeId) -> Option<&mut dyn Any> {
        if type_id == TypeId::of::<WebGpuHostState>() {
            Some(&mut self.webgpu)
        } else {
            None
        }
    }
}

fn setup_realm(backend: Arc<MockGpuBackend>, stress_gc: bool) -> (JsRuntime, TestHost) {
    let mut rt = JsRuntime::new();
    let mut host = TestHost::new(backend);
    rt.with_context(None, |cx| {
        install_webgpu(cx, &mut host.webgpu)?;
        let fn_obj = cx.vm.new_native_fn(
            "__makeCanvasContext",
            3,
            |cx: &mut JsContext<'_>, _, args| {
                let canvas = args.first().copied().unwrap_or(JsValue::UNDEFINED);
                let w = cx.to_uint32(args.get(1).copied().unwrap_or(JsValue::from_i32(300)))?;
                let h = cx.to_uint32(args.get(2).copied().unwrap_or(JsValue::from_i32(150)))?;
                let (_, ctx_val) = create_canvas_context(cx, canvas, w, h)?;
                Ok(ctx_val)
            },
            false,
        );
        let k = cx.vm.atoms.intern("__makeCanvasContext");
        cx.vm.define_value(cx.vm.global, k, JsValue::from_obj(fn_obj), makepad_js::PropFlags::DEFAULT);
        Ok(())
    })
    .expect("install_webgpu");

    rt.eval_with_host(
        "globalThis.createCanvas = function(w, h) {
            const c = { width: w, height: h, _ctx: null };
            c.getContext = function(kind) {
                if (kind !== 'webgpu') return null;
                if (!this._ctx) this._ctx = __makeCanvasContext(this, this.width, this.height);
                return this._ctx;
            };
            return c;
        };",
        "canvas_helper.js",
        &mut host,
    )
    .expect("install canvas helper");

    rt.set_stress_gc(stress_gc);
    (rt, host)
}

fn run_async(rt: &mut JsRuntime, host: &mut TestHost, code: &str) -> String {
    let wrapped = format!(
        "globalThis.__testDone = false; globalThis.__testErr = null; globalThis.__testResult = null;
         (async () => {{
             try {{
                 globalThis.__testResult = await (async () => {{ {code} }})();
             }} catch (e) {{
                 globalThis.__testErr = String(e && (e.name ? e.name + ': ' + e.message : e));
             }} finally {{
                 globalThis.__testDone = true;
             }}
         }})();"
    );
    if let Err(e) = rt.eval_with_host(&wrapped, "test.js", host) {
        panic!("JS eval error: {}", rt.describe_exception(&e));
    }
    for _ in 0..10 {
        rt.run_microtasks(Some(host)).expect("run_microtasks");
        rt.with_context(Some(host), |cx| poll_devices(cx)).expect("poll_devices");
        if rt.get_global("__testDone").as_bool() == Some(true) {
            break;
        }
    }
    assert_eq!(rt.get_global("__testDone").as_bool(), Some(true), "async test did not settle");
    let err = rt.get_global("__testErr");
    if !err.is_null() && !err.is_undefined() {
        let msg = rt.to_rust_string(err).unwrap_or_default();
        panic!("Async JS test failed: {msg}");
    }
    let res = rt.get_global("__testResult");
    rt.to_rust_string(res).unwrap_or_default()
}

#[test]
fn webgpu_canvas_context_lifecycle_and_device_lost() {
    let backend = Arc::new(MockGpuBackend::new());
    let (mut rt, mut host) = setup_realm(Arc::clone(&backend), false);

    // Phase 1: configure -> getCurrentTexture().createView() -> render pass -> submit -> present
    let phase1 = run_async(
        &mut rt,
        &mut host,
        r#"
        const canvas = createCanvas(640, 480);
        const ctx = canvas.getContext("webgpu");
        if (!ctx || ctx.canvas !== canvas) throw new Error("canvas context mismatch");

        // getCurrentTexture before configure() must throw InvalidStateError
        let threwBeforeConfig = false;
        try { ctx.getCurrentTexture(); } catch (e) { threwBeforeConfig = (e.name === "InvalidStateError"); }
        if (!threwBeforeConfig) throw new Error("expected InvalidStateError before configure()");

        const adapter = await navigator.gpu.requestAdapter();
        const device = await adapter.requestDevice();
        globalThis.__dev1 = device;
        globalThis.__ctx1 = ctx;

        const format = navigator.gpu.getPreferredCanvasFormat();
        ctx.configure({
            device,
            format,
            usage: GPUTextureUsage.RENDER_ATTACHMENT,
            alphaMode: "premultiplied",
            colorSpace: "srgb",
        });
        const cfg = ctx.getConfiguration();
        if (!cfg || cfg.format !== "bgra8unorm" || cfg.alphaMode !== "premultiplied") {
            throw new Error("getConfiguration mismatch");
        }

        const tex = ctx.getCurrentTexture();
        if (tex.width !== 640 || tex.height !== 480 || tex.format !== "bgra8unorm") {
            throw new Error("swapchain texture mismatch: " + tex.width + "x" + tex.height);
        }
        if (ctx.getCurrentTexture() !== tex) throw new Error("getCurrentTexture should cache per frame");

        const enc = device.createCommandEncoder();
        const pass = enc.beginRenderPass({
            colorAttachments: [{
                view: tex.createView(),
                loadOp: "clear",
                clearValue: { r: 0.2, g: 0.4, b: 0.6, a: 1.0 },
                storeOp: "store",
            }],
        });
        pass.end();
        device.queue.submit([enc.finish()]);
        return "frame-ready";
        "#,
    );
    assert_eq!(phase1, "frame-ready");

    // Present dirty canvas frame and verify GpuCanvasSurface + RenderTarget::Canvas
    let presented = host.webgpu.present_dirty_canvases();
    assert_eq!(presented.len(), 1);
    assert_eq!((presented[0].surface.width, presented[0].surface.height), (640, 480));
    assert!(host.webgpu.present_dirty_canvases().is_empty(), "dirty flag should clear after present");

    let rec = backend.snapshot_record();
    let has_canvas_pass = rec.submitted_commands.iter().any(|cmd| {
        matches!(
            cmd,
            GpuCommand::RenderPass { color_attachments, .. }
                if matches!(color_attachments.first().map(|a| a.target), Some(GpuRenderTarget::Canvas(_)))
        )
    });
    assert!(has_canvas_pass, "expected RenderPass targeting GpuRenderTarget::Canvas");

    // Phase 2: device.destroy() resolves device.lost with { reason: "destroyed" }
    let phase2 = run_async(
        &mut rt,
        &mut host,
        r#"
        const lostPromise = globalThis.__dev1.lost;
        globalThis.__dev1.destroy();
        const info = await lostPromise;
        if (info.reason !== "destroyed") throw new Error("expected reason destroyed, got: " + info.reason);
        globalThis.__ctx1.unconfigure();
        if (globalThis.__ctx1.getConfiguration() !== null) throw new Error("expected null config after unconfigure");
        return info.reason;
        "#,
    );
    assert_eq!(phase2, "destroyed");

    // Phase 3: External origin permission revocation resolves device.lost via poll_devices
    let phase3_setup = run_async(
        &mut rt,
        &mut host,
        r#"
        const adapter = await navigator.gpu.requestAdapter();
        const dev2 = await adapter.requestDevice();
        globalThis.__dev2LostReason = null;
        dev2.lost.then((info) => { globalThis.__dev2LostReason = info.reason + ":" + info.message; });
        return "dev2-ready";
        "#,
    );
    assert_eq!(phase3_setup, "dev2-ready");
    backend.destroy_origin("https://threejs.org");
    rt.with_context(Some(&mut host), |cx| poll_devices(cx)).expect("poll_devices");
    rt.run_microtasks(Some(&mut host)).expect("run_microtasks");
    let lost_val = rt.get_global("__dev2LostReason");
    let lost_str = rt.to_rust_string(lost_val).expect("reason string");
    assert!(lost_str.starts_with("unknown:"), "expected unknown lost reason on revocation, got {lost_str}");
}

#[test]
fn webgpu_threejs_webgpurenderer_probe_js() {
    let backend = Arc::new(MockGpuBackend::new());
    let (mut rt, mut host) = setup_realm(Arc::clone(&backend), false);

    // Executes Three.js r160+ WebGPURenderer / WebGPUBackend initialization, TSL->WGSL shader
    // module creation, layout:"auto" async render + compute pipelines, dynamic uniform + texture +
    // sampler bind groups, mappedAtCreation geometry upload, RenderBundle, and first-frame submit.
    let result = run_async(
        &mut rt,
        &mut host,
        r#"
        class ThreeWebGPURendererProbe {
            constructor(canvas) {
                this.canvas = canvas;
                this.context = canvas.getContext("webgpu");
                this.device = null;
                this.adapter = null;
            }
            async init() {
                if (!navigator.gpu) throw new Error("WebGPU unavailable");
                this.adapter = await navigator.gpu.requestAdapter({
                    powerPreference: "high-performance",
                    forceFallbackAdapter: false,
                });
                if (!this.adapter) throw new Error("Unable to create WebGPU adapter");

                // Three.js WebGPUBackend capability & limit probing
                const wantedFeatures = [
                    "depth-clip-control",
                    "depth32float-stencil8",
                    "float32-filterable",
                    "rg11b10ufloat-renderable",
                    "bgra8unorm-storage",
                    "texture-compression-bc",
                    "timestamp-query",
                ];
                const requiredFeatures = wantedFeatures.filter((f) => this.adapter.features.has(f));
                if (requiredFeatures.includes("timestamp-query")) {
                    throw new Error("timestamp-query leaked into Three.js probe!");
                }

                const requiredLimits = {};
                const probeKeys = [
                    "maxTextureDimension2D",
                    "maxTextureArrayLayers",
                    "maxBindGroups",
                    "maxBindingsPerBindGroup",
                    "maxDynamicUniformBuffersPerPipelineLayout",
                    "maxSampledTexturesPerShaderStage",
                    "maxSamplersPerShaderStage",
                    "maxStorageBuffersPerShaderStage",
                    "maxUniformBuffersPerShaderStage",
                    "maxUniformBufferBindingSize",
                    "maxStorageBufferBindingSize",
                    "minUniformBufferOffsetAlignment",
                    "minStorageBufferOffsetAlignment",
                    "maxVertexBuffers",
                    "maxBufferSize",
                    "maxVertexAttributes",
                    "maxVertexBufferArrayStride",
                    "maxInterStageShaderVariables",
                    "maxColorAttachments",
                    "maxComputeWorkgroupStorageSize",
                    "maxComputeInvocationsPerWorkgroup",
                    "maxComputeWorkgroupSizeX",
                    "maxComputeWorkgroupSizeY",
                    "maxComputeWorkgroupSizeZ",
                    "maxComputeWorkgroupsPerDimension",
                ];
                for (const k of probeKeys) {
                    const v = this.adapter.limits[k];
                    if (typeof v !== "number" || v <= 0) throw new Error("invalid limit " + k + "=" + v);
                    requiredLimits[k] = v;
                }

                this.device = await this.adapter.requestDevice({ requiredFeatures, requiredLimits });
                this.device.addEventListener("uncapturederror", (e) => {
                    throw new Error("Uncaptured WebGPU error: " + e.error.message);
                });
                this.device.lost.then(() => {});

                this.preferredFormat = navigator.gpu.getPreferredCanvasFormat();
                this.context.configure({
                    device: this.device,
                    format: this.preferredFormat,
                    usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.COPY_SRC,
                    alphaMode: "premultiplied",
                });

                // Depth buffer (depth24plus) + PBR albedo texture + linear sampler
                this.depthTex = this.device.createTexture({
                    size: [this.canvas.width, this.canvas.height, 1],
                    format: "depth24plus",
                    usage: GPUTextureUsage.RENDER_ATTACHMENT,
                });
                this.albedoTex = this.device.createTexture({
                    size: { width: 4, height: 4, depthOrArrayLayers: 1 },
                    format: "rgba8unorm",
                    usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST,
                });
                this.device.queue.writeTexture(
                    { texture: this.albedoTex },
                    new Uint8Array(4 * 4 * 4).fill(200),
                    { bytesPerRow: 16, rowsPerImage: 4 },
                    { width: 4, height: 4, depthOrArrayLayers: 1 },
                );
                this.sampler = this.device.createSampler({
                    addressModeU: "repeat",
                    addressModeV: "repeat",
                    magFilter: "linear",
                    minFilter: "linear",
                    mipmapFilter: "linear",
                    maxAnisotropy: 4,
                });

                // Geometry vertex/index buffers uploaded via mappedAtCreation + queue.writeBuffer
                this.vertexBuffer = this.device.createBuffer({
                    size: 3 * 5 * 4,
                    usage: GPUBufferUsage.VERTEX | GPUBufferUsage.COPY_DST,
                    mappedAtCreation: true,
                });
                new Float32Array(this.vertexBuffer.getMappedRange()).set([
                    -0.5, -0.5, 0.0, 0.0, 1.0,
                     0.5, -0.5, 0.0, 1.0, 1.0,
                     0.0,  0.5, 0.0, 0.5, 0.0,
                ]);
                this.vertexBuffer.unmap();

                this.indexBuffer = this.device.createBuffer({
                    size: 8,
                    usage: GPUBufferUsage.INDEX | GPUBufferUsage.COPY_DST,
                });
                this.device.queue.writeBuffer(this.indexBuffer, 0, new Uint16Array([0, 1, 2, 0]));

                this.uniformBuffer = this.device.createBuffer({
                    size: 256,
                    usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST,
                });
                this.device.queue.writeBuffer(this.uniformBuffer, 0, new Float32Array(16));

                this.particleBuffer = this.device.createBuffer({
                    size: 64 * 16,
                    usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST,
                });

                // Separate TSL vertex & fragment WGSL modules + compute module
                const vsMod = this.device.createShaderModule({
                    label: "TSL_PBR_VS",
                    code: `
                        struct NodeUniforms { mvp: mat4x4f };
                        @group(0) @binding(0) var<uniform> nodeUniforms: NodeUniforms;
                        struct Varyings { @builtin(position) pos: vec4f, @location(0) uv: vec2f };
                        @vertex fn main(@location(0) position: vec3f, @location(1) uv: vec2f) -> Varyings {
                            var out: Varyings;
                            out.pos = nodeUniforms.mvp * vec4f(position, 1.0);
                            out.uv = uv;
                            return out;
                        }
                    `,
                });
                const fsMod = this.device.createShaderModule({
                    label: "TSL_PBR_FS",
                    code: `
                        struct NodeUniforms { mvp: mat4x4f };
                        @group(0) @binding(0) var<uniform> nodeUniforms: NodeUniforms;
                        @group(0) @binding(1) var albedoMap: texture_2d<f32>;
                        @group(0) @binding(2) var albedoSampler: sampler;
                        @fragment fn main(@location(0) uv: vec2f) -> @location(0) vec4f {
                            return textureSample(albedoMap, albedoSampler, uv) + nodeUniforms.mvp[0] * 0.0;
                        }
                    `,
                });
                const csMod = this.device.createShaderModule({
                    label: "TSL_Compute_Particles",
                    code: `
                        @group(0) @binding(0) var<storage, read_write> particles: array<vec4f>;
                        @compute @workgroup_size(64) fn main(@builtin(global_invocation_id) id: vec3u) {
                            particles[id.x] = particles[id.x] + vec4f(0.0, 0.01, 0.0, 0.0);
                        }
                    `,
                });

                this.renderPipeline = await this.device.createRenderPipelineAsync({
                    layout: "auto",
                    vertex: {
                        module: vsMod,
                        entryPoint: "main",
                        buffers: [{
                            arrayStride: 20,
                            stepMode: "vertex",
                            attributes: [
                                { format: "float32x3", offset: 0, shaderLocation: 0 },
                                { format: "float32x2", offset: 12, shaderLocation: 1 },
                            ],
                        }],
                    },
                    fragment: {
                        module: fsMod,
                        entryPoint: "main",
                        targets: [{
                            format: this.preferredFormat,
                            blend: {
                                color: { srcFactor: "src-alpha", dstFactor: "one-minus-src-alpha", operation: "add" },
                                alpha: { srcFactor: "one", dstFactor: "one-minus-src-alpha", operation: "add" },
                            },
                            writeMask: GPUColorWrite.ALL,
                        }],
                    },
                    primitive: { topology: "triangle-list", cullMode: "back", frontFace: "ccw" },
                    depthStencil: { format: "depth24plus", depthWriteEnabled: true, depthCompare: "less-equal" },
                    multisample: { count: 1 },
                });

                this.computePipeline = await this.device.createComputePipelineAsync({
                    layout: "auto",
                    compute: { module: csMod, entryPoint: "main" },
                });

                this.renderBindGroup = this.device.createBindGroup({
                    layout: this.renderPipeline.getBindGroupLayout(0),
                    entries: [
                        { binding: 0, resource: { buffer: this.uniformBuffer } },
                        { binding: 1, resource: this.albedoTex.createView() },
                        { binding: 2, resource: this.sampler },
                    ],
                });
                this.computeBindGroup = this.device.createBindGroup({
                    layout: this.computePipeline.getBindGroupLayout(0),
                    entries: [{ binding: 0, resource: { buffer: this.particleBuffer } }],
                });
            }

            async renderFrame() {
                this.device.pushErrorScope("validation");
                const enc = this.device.createCommandEncoder();

                const cpass = enc.beginComputePass();
                cpass.setPipeline(this.computePipeline);
                cpass.setBindGroup(0, this.computeBindGroup);
                cpass.dispatchWorkgroups(1, 1, 1);
                cpass.end();

                const rpass = enc.beginRenderPass({
                    colorAttachments: [{
                        view: this.context.getCurrentTexture().createView(),
                        loadOp: "clear",
                        clearValue: { r: 0.05, g: 0.05, b: 0.08, a: 1.0 },
                        storeOp: "store",
                    }],
                    depthStencilAttachment: {
                        view: this.depthTex.createView(),
                        depthLoadOp: "clear",
                        depthClearValue: 1.0,
                        depthStoreOp: "store",
                    },
                });
                rpass.setViewport(0, 0, this.canvas.width, this.canvas.height, 0, 1);
                rpass.setScissorRect(0, 0, this.canvas.width, this.canvas.height);
                rpass.setPipeline(this.renderPipeline);
                rpass.setBindGroup(0, this.renderBindGroup);
                rpass.setVertexBuffer(0, this.vertexBuffer);
                rpass.setIndexBuffer(this.indexBuffer, "uint16");
                rpass.drawIndexed(3, 1, 0, 0, 0);
                rpass.end();

                this.device.queue.submit([enc.finish()]);
                await this.device.queue.onSubmittedWorkDone();

                const valErr = await this.device.popErrorScope();
                if (valErr !== null) throw new Error("Validation error during Three.js frame: " + valErr.message);
            }
        }

        const renderer = new ThreeWebGPURendererProbe(createCanvas(800, 600));
        await renderer.init();
        await renderer.renderFrame();
        return "threejs-webgpu-probe-ok:" + renderer.preferredFormat;
        "#,
    );
    assert_eq!(result, "threejs-webgpu-probe-ok:bgra8unorm");

    let presented = host.webgpu.present_dirty_canvases();
    assert_eq!(presented.len(), 1);
    assert_eq!((presented[0].surface.width, presented[0].surface.height), (800, 600));

    let rec = backend.snapshot_record();
    assert_eq!(rec.wgsl_modules.len(), 3);
    assert_eq!(rec.render_pipelines.len(), 1);
    assert_eq!(rec.compute_pipelines.len(), 1);
    assert_eq!(rec.submitted_commands.len(), 3); // ComputePass + RenderPass + SignalFence
}

#[test]
fn webgpu_stress_gc_rooting_safety() {
    let backend = Arc::new(MockGpuBackend::new());
    let (mut rt, mut host) = setup_realm(Arc::clone(&backend), true);
    let res = run_async(
        &mut rt,
        &mut host,
        r#"
        const adapter = await navigator.gpu.requestAdapter();
        const device = await adapter.requestDevice();
        const writeBuf = device.createBuffer({
            size: 32,
            usage: GPUBufferUsage.MAP_WRITE | GPUBufferUsage.COPY_SRC,
            mappedAtCreation: true,
        });
        const r0 = writeBuf.getMappedRange(0, 16);
        const r1 = writeBuf.getMappedRange(16, 16);
        new Uint32Array(r0).set([1, 2, 3, 4]);
        new Uint32Array(r1).set([5, 6, 7, 8]);
        writeBuf.unmap();
        if (r0.byteLength !== 0 || r1.byteLength !== 0) throw new Error("disjoint ranges not detached");

        const readBuf = device.createBuffer({
            size: 32,
            usage: GPUBufferUsage.MAP_READ | GPUBufferUsage.COPY_DST,
        });
        const sm = device.createShaderModule({
            code: "@group(0) @binding(0) var<storage, read_write> b: array<u32>; @compute @workgroup_size(1) fn main() { b[0] = 1u; }",
        });
        const cp = await device.createComputePipelineAsync({ layout: "auto", compute: { module: sm } });
        const ssbo = device.createBuffer({ size: 16, usage: GPUBufferUsage.STORAGE });
        const bg = device.createBindGroup({
            layout: cp.getBindGroupLayout(0),
            entries: [{ binding: 0, resource: { buffer: ssbo } }],
        });
        const ctx = createCanvas(128, 128).getContext("webgpu");
        ctx.configure({ device, format: "bgra8unorm" });
        const enc = device.createCommandEncoder();
        enc.copyBufferToBuffer(writeBuf, 0, readBuf, 0, 32);
        const cpass = enc.beginComputePass();
        cpass.setPipeline(cp);
        cpass.setBindGroup(0, bg);
        cpass.dispatchWorkgroups(1);
        cpass.end();
        const p = enc.beginRenderPass({
            colorAttachments: [{ view: ctx.getCurrentTexture().createView(), loadOp: "clear", storeOp: "store" }],
        });
        p.end();
        device.queue.submit([enc.finish()]);
        await device.queue.onSubmittedWorkDone();

        await readBuf.mapAsync(GPUMapMode.READ);
        const out = new Uint32Array(readBuf.getMappedRange());
        if (out[0] !== 1 || out[7] !== 8) throw new Error("stress GC readback mismatch");
        readBuf.unmap();

        device.destroy();
        const info = await device.lost;
        return info.reason;
        "#,
    );
    assert_eq!(res, "destroyed");
}
