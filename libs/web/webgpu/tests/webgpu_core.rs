#![forbid(unsafe_code)]

use std::any::{Any, TypeId};
use std::sync::Arc;

use makepad_js::{GcTracer, HostClassId, HostTraceHook, JsContext, JsRuntime, JsValue};
use makepad_web_types::{
    GpuBindGroupLayoutEntry, GpuBindingType, GpuCommand, GpuComputePassCmd, GpuIndexFormat,
    GpuLimits, GpuRenderPassCmd, GpuResourceBinding, GpuShaderStage, GpuTextureSampleType,
    GpuTextureViewDimension, MockGpuBackend, WgslEntryPointInfo, WgslModuleReflection,
};
use makepad_web_webgpu::{
    create_canvas_context, install_webgpu, poll_devices, ExternalImageData, ExternalImageProvider,
    WebGpuHostState,
};

struct TestImageProvider {
    origin_clean: bool,
}

impl ExternalImageProvider for TestImageProvider {
    fn resolve_external_image(&mut self, _vm: &makepad_js::vm::Vm, _source: JsValue) -> Option<ExternalImageData> {
        Some(ExternalImageData {
            width: 2,
            height: 2,
            rgba8: vec![255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255],
            origin_clean: self.origin_clean,
        })
    }
}

struct TestHost {
    webgpu: WebGpuHostState,
}

impl TestHost {
    fn new(backend: Arc<MockGpuBackend>, is_secure_context: bool) -> Self {
        Self {
            webgpu: WebGpuHostState::new(backend, "https://threejs.org".to_string(), is_secure_context),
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

fn setup_realm(backend: Arc<MockGpuBackend>, secure: bool) -> (JsRuntime, TestHost) {
    let mut rt = JsRuntime::new();
    let mut host = TestHost::new(backend, secure);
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
    for _ in 0..8 {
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
fn webgpu_adapter_device_privacy_and_limits() {
    // 1. Insecure context must NOT expose navigator.gpu
    let backend_insecure = Arc::new(MockGpuBackend::new());
    let (mut rt_insec, mut host_insec) = setup_realm(backend_insecure, false);
    let insec_res = run_async(
        &mut rt_insec,
        &mut host_insec,
        "return typeof navigator === 'undefined' || navigator.gpu === undefined;",
    );
    assert_eq!(insec_res, "true");

    // 2. Secure context exposes sanitized adapter, bucketed limits, and forbids timestamp-query
    let backend = Arc::new(MockGpuBackend::new());
    let (mut rt, mut host) = setup_realm(Arc::clone(&backend), true);
    let result = run_async(
        &mut rt,
        &mut host,
        r#"
        if (!navigator.gpu) throw new Error("missing navigator.gpu");
        if (navigator.gpu.getPreferredCanvasFormat() !== "bgra8unorm") {
            throw new Error("bad preferred format: " + navigator.gpu.getPreferredCanvasFormat());
        }
        const adapter = await navigator.gpu.requestAdapter({ powerPreference: "high-performance" });
        if (!adapter) throw new Error("adapter is null");
        if (adapter.isFallbackAdapter !== false) throw new Error("isFallbackAdapter must be false");

        // Privacy-sanitized GPUAdapterInfo
        const info = adapter.info;
        if (info.vendor !== "makepad" || info.architecture !== "" || info.device !== ""
            || info.description !== "Makepad 3D Engine") {
            throw new Error("unsanitized adapter info: " + JSON.stringify(info));
        }
        const infoAsync = await adapter.requestAdapterInfo();
        if (infoAsync.vendor !== "makepad") throw new Error("requestAdapterInfo mismatch");

        // Features: Set-like and NEVER timestamp-query
        if (adapter.features.has("timestamp-query")) throw new Error("timestamp-query must NEVER be exposed");
        if (!adapter.features.has("depth32float-stencil8")) throw new Error("missing depth32float-stencil8");
        if (!adapter.features.has("float32-filterable")) throw new Error("missing float32-filterable");
        const featArr = [...adapter.features];
        if (featArr.length !== adapter.features.size || featArr.includes("timestamp-query")) {
            throw new Error("features iteration mismatch");
        }
        if ("add" in adapter.features) throw new Error("GPUSupportedFeatures must be read-only");

        // Reject unsupported timestamp-query feature
        let rejectedTimestamp = false;
        try {
            await adapter.requestDevice({ requiredFeatures: ["timestamp-query"] });
        } catch (e) {
            rejectedTimestamp = true;
        }
        if (!rejectedTimestamp) throw new Error("requestDevice accepted timestamp-query!");

        // Reject excessive requiredLimits
        let rejectedLimit = false;
        try {
            await adapter.requestDevice({ requiredLimits: { maxBufferSize: 1024 * 1024 * 1024 * 8 } });
        } catch (e) {
            rejectedLimit = true;
        }
        if (!rejectedLimit) throw new Error("requestDevice accepted excessive maxBufferSize!");

        // Valid device creation with bucketed limits & requested feature
        const device = await adapter.requestDevice({
            label: "main-device",
            requiredFeatures: ["depth32float-stencil8"],
            requiredLimits: { maxTextureDimension2D: 2048 },
        });
        if (device.label !== "main-device") throw new Error("label mismatch");
        if (!device.features.has("depth32float-stencil8") || device.features.size !== 1) {
            throw new Error("device.features mismatch");
        }
        if (device.limits.maxTextureDimension2D !== 2048) throw new Error("required limit not applied");
        if (device.limits.maxBufferSize !== 128 * 1024 * 1024) throw new Error("bucketed maxBufferSize mismatch");
        if (device.limits.maxColorAttachments !== 4) throw new Error("bucketed maxColorAttachments mismatch");
        if (device.limits.maxComputeWorkgroupSizeX !== 256) throw new Error("workgroup X mismatch");
        if (device.limits.maxComputeWorkgroupsPerDimension !== 65535) throw new Error("workgroups dim mismatch");

        // Enumerable limits check (Three.js iterates `for (const k in adapter.limits)`)
        let limitKeys = 0;
        for (const k in adapter.limits) { limitKeys++; }
        if (limitKeys < 30) throw new Error("expected >=30 enumerable limits, got " + limitKeys);

        // Occlusion query set succeeds; timestamp query set records validation error
        const oq = device.createQuerySet({ type: "occlusion", count: 8 });
        if (oq.type !== "occlusion" || oq.count !== 8) throw new Error("occlusion querySet mismatch");
        oq.destroy();

        device.pushErrorScope("validation");
        device.createQuerySet({ type: "timestamp", count: 2 });
        const tsErr = await device.popErrorScope();
        if (!(tsErr instanceof GPUValidationError)) throw new Error("expected GPUValidationError for timestamp querySet");

        return "ok:" + adapter.limits.maxTextureDimension2D + ":" + device.limits.maxBufferSize;
        "#,
    );
    assert_eq!(
        result,
        format!("ok:{}:{}", GpuLimits::DEFAULT.max_texture_dim_2d, GpuLimits::DEFAULT.max_buffer_size)
    );
}

#[test]
fn webgpu_buffer_map_async_and_detach_on_unmap() {
    let backend = Arc::new(MockGpuBackend::new());
    let (mut rt, mut host) = setup_realm(Arc::clone(&backend), true);
    let result = run_async(
        &mut rt,
        &mut host,
        r#"
        const adapter = await navigator.gpu.requestAdapter();
        const device = await adapter.requestDevice();

        // 1. mappedAtCreation MAP_WRITE | COPY_SRC
        const writeBuf = device.createBuffer({
            size: 16,
            usage: GPUBufferUsage.MAP_WRITE | GPUBufferUsage.COPY_SRC,
            mappedAtCreation: true,
            label: "staging-write",
        });
        if (writeBuf.size !== 16 || writeBuf.mapState !== "mapped" || !writeBuf.mappedAtCreation) {
            throw new Error("unexpected initial buffer state");
        }
        const ab = writeBuf.getMappedRange(0, 16);
        if (ab.byteLength !== 16) throw new Error("expected 16-byte ArrayBuffer");

        // Overlapping getMappedRange must throw OperationError
        let overlapThrew = false;
        try { writeBuf.getMappedRange(8, 8); } catch (e) { overlapThrew = (e.name === "OperationError"); }
        if (!overlapThrew) throw new Error("overlapping getMappedRange should throw OperationError");

        const f32 = new Float32Array(ab);
        f32[0] = 1.5;
        f32[1] = -2.25;
        f32[2] = 3.75;
        f32[3] = 42.0;

        writeBuf.unmap();
        if (writeBuf.mapState !== "unmapped") throw new Error("mapState not unmapped");
        // Spec contract: ArrayBuffer MUST be detached on unmap()!
        if (ab.byteLength !== 0) throw new Error("ArrayBuffer was NOT detached on unmap: " + ab.byteLength);

        // 2. Copy to MAP_READ | COPY_DST buffer and mapAsync(GPUMapMode.READ)
        const readBuf = device.createBuffer({
            size: 16,
            usage: GPUBufferUsage.MAP_READ | GPUBufferUsage.COPY_DST,
        });
        const enc = device.createCommandEncoder();
        enc.copyBufferToBuffer(writeBuf, 0, readBuf, 0, 16);
        device.queue.submit([enc.finish()]);

        const mapPromise = readBuf.mapAsync(GPUMapMode.READ, 0, 16);
        if (readBuf.mapState !== "pending") throw new Error("expected pending mapState before await");
        await mapPromise;
        if (readBuf.mapState !== "mapped") throw new Error("expected mapped mapState after await");

        const readAb = readBuf.getMappedRange();
        const out = new Float32Array(readAb);
        if (out[0] !== 1.5 || out[1] !== -2.25 || out[2] !== 3.75 || out[3] !== 42.0) {
            throw new Error("readback mismatch: " + Array.from(out).join(","));
        }
        readBuf.unmap();
        if (readAb.byteLength !== 0) throw new Error("read ArrayBuffer not detached on unmap");

        return "detached-ok";
        "#,
    );
    assert_eq!(result, "detached-ok");

    let rec = backend.snapshot_record();
    let expected: Vec<u8> = [1.5f32, -2.25f32, 3.75f32, 42.0f32]
        .iter()
        .flat_map(|f| f.to_le_bytes())
        .collect();
    assert!(
        rec.buffer_writes.iter().any(|(_, off, data)| *off == 0 && data == &expected),
        "MockGpuBackend::write_buffer did not receive exact Float32 bytes: {:?}",
        rec.buffer_writes
    );
}

#[test]
fn webgpu_auto_layout_and_bind_groups() {
    let backend = Arc::new(MockGpuBackend::new());
    // Supply explicit WgslModuleReflection on first compile (render shader) and let compute shader test fallback scanner!
    backend.set_next_wgsl_reflection(Ok(WgslModuleReflection {
        entry_points: vec![
            WgslEntryPointInfo {
                name: "vs_main".into(),
                stage: GpuShaderStage::VERTEX,
                workgroup_size: [1, 1, 1],
                bind_groups: vec![(
                    0,
                    vec![GpuBindGroupLayoutEntry {
                        binding: 0,
                        visibility: GpuShaderStage::VERTEX,
                        ty: GpuBindingType::UniformBuffer { has_dynamic_offset: false, min_binding_size: 16 },
                    }],
                )],
                vertex_locations: vec![0],
                color_outputs: vec![],
            },
            WgslEntryPointInfo {
                name: "fs_main".into(),
                stage: GpuShaderStage::FRAGMENT,
                workgroup_size: [1, 1, 1],
                bind_groups: vec![(
                    0,
                    vec![
                        GpuBindGroupLayoutEntry {
                            binding: 0,
                            visibility: GpuShaderStage::FRAGMENT,
                            ty: GpuBindingType::UniformBuffer { has_dynamic_offset: false, min_binding_size: 16 },
                        },
                        GpuBindGroupLayoutEntry {
                            binding: 1,
                            visibility: GpuShaderStage::FRAGMENT,
                            ty: GpuBindingType::StorageBuffer {
                                read_only: true,
                                has_dynamic_offset: false,
                                min_binding_size: 0,
                            },
                        },
                        GpuBindGroupLayoutEntry {
                            binding: 2,
                            visibility: GpuShaderStage::FRAGMENT,
                            ty: GpuBindingType::Texture {
                                dimension: GpuTextureViewDimension::D2,
                                sample_type: GpuTextureSampleType::Float,
                                multisampled: false,
                            },
                        },
                        GpuBindGroupLayoutEntry {
                            binding: 3,
                            visibility: GpuShaderStage::FRAGMENT,
                            ty: GpuBindingType::Sampler { comparison: false, non_filtering: false },
                        },
                    ],
                )],
                vertex_locations: vec![],
                color_outputs: vec![0],
            },
        ],
        overrides: vec![],
        messages: vec![],
    }));

    let (mut rt, mut host) = setup_realm(Arc::clone(&backend), true);
    let result = run_async(
        &mut rt,
        &mut host,
        r#"
        const adapter = await navigator.gpu.requestAdapter();
        const device = await adapter.requestDevice();

        let uncapturedMsg = null;
        device.onuncapturederror = (ev) => { uncapturedMsg = ev.error.message; };

        const renderMod = device.createShaderModule({
            code: `
                @group(0) @binding(0) var<uniform> u: vec4f;
                @group(0) @binding(1) var<storage, read> s: array<f32>;
                @group(0) @binding(2) var t: texture_2d<f32>;
                @group(0) @binding(3) var samp: sampler;
                @vertex fn vs_main() -> @builtin(position) vec4f { return u; }
                @fragment fn fs_main() -> @location(0) vec4f { return textureSample(t, samp, vec2f(0.5)) + vec4f(s[0]); }
            `,
        });
        const compInfo = await renderMod.getCompilationInfo();
        if (!Array.isArray(compInfo.messages)) throw new Error("missing compilation messages");

        const renderPipeline = device.createRenderPipeline({
            layout: "auto",
            vertex: { module: renderMod, entryPoint: "vs_main" },
            fragment: { module: renderMod, entryPoint: "fs_main", targets: [{ format: "bgra8unorm" }] },
        });
        const autoBgl = renderPipeline.getBindGroupLayout(0);

        const ubo = device.createBuffer({ size: 64, usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST });
        const ssbo = device.createBuffer({ size: 64, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST });
        const tex = device.createTexture({
            size: [4, 4, 1],
            format: "rgba8unorm",
            usage: GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.COPY_DST,
        });
        const view = tex.createView();
        const sampler = device.createSampler({ magFilter: "linear", minFilter: "linear" });

        // 1. Valid bind group matches auto layout cleanly
        device.pushErrorScope("validation");
        const validBg = device.createBindGroup({
            layout: autoBgl,
            entries: [
                { binding: 0, resource: { buffer: ubo } },
                { binding: 1, resource: { buffer: ssbo } },
                { binding: 2, resource: view },
                { binding: 3, resource: sampler },
            ],
        });
        const okErr = await device.popErrorScope();
        if (okErr !== null) throw new Error("unexpected validation error on valid bind group: " + okErr.message);

        // 2. Mismatched binding type (sampler given for uniform buffer slot 0) -> GPUValidationError!
        device.pushErrorScope("validation");
        device.createBindGroup({
            layout: autoBgl,
            entries: [
                { binding: 0, resource: sampler },
                { binding: 1, resource: { buffer: ssbo } },
                { binding: 2, resource: view },
                { binding: 3, resource: sampler },
            ],
        });
        const badTypeErr = await device.popErrorScope();
        if (!(badTypeErr instanceof GPUValidationError) || !(badTypeErr instanceof GPUError)) {
            throw new Error("expected GPUValidationError for mismatched binding type");
        }

        // 3. Wrong buffer usage (UBO given for STORAGE slot 1) -> GPUValidationError!
        device.pushErrorScope("validation");
        device.createBindGroup({
            layout: autoBgl,
            entries: [
                { binding: 0, resource: { buffer: ubo } },
                { binding: 1, resource: { buffer: ubo } },
                { binding: 2, resource: view },
                { binding: 3, resource: sampler },
            ],
        });
        const badUsageErr = await device.popErrorScope();
        if (!(badUsageErr instanceof GPUValidationError)) {
            throw new Error("expected GPUValidationError for wrong buffer usage");
        }

        // 4. Compute pipeline with layout: "auto" (uses fallback WGSL scanner against default MockGpuBackend)
        const computeMod = device.createShaderModule({
            code: `
                @group(0) @binding(0) var<storage, read_write> outBuf: array<f32>;
                @compute @workgroup_size(64) fn cs_main() { outBuf[0] = 1.0; }
            `,
        });
        const computePipeline = await device.createComputePipelineAsync({
            layout: "auto",
            compute: { module: computeMod, entryPoint: "cs_main" },
        });
        const compBgl = computePipeline.getBindGroupLayout(0);
        device.pushErrorScope("validation");
        device.createBindGroup({ layout: compBgl, entries: [{ binding: 0, resource: { buffer: ssbo } }] });
        if ((await device.popErrorScope()) !== null) throw new Error("valid compute bind group failed");

        // Mismatch on compute auto layout -> uncaptured error fires onuncapturederror!
        device.createBindGroup({ layout: compBgl, entries: [{ binding: 0, resource: sampler }] });
        await Promise.resolve();
        await Promise.resolve();
        if (!uncapturedMsg) throw new Error("onuncapturederror did not fire");

        return "auto-layout-ok";
        "#,
    );
    assert_eq!(result, "auto-layout-ok");
}

#[test]
fn webgpu_render_and_compute_encoder_recording() {
    let backend = Arc::new(MockGpuBackend::new());
    let (mut rt, mut host) = setup_realm(Arc::clone(&backend), true);
    host.webgpu.set_external_image_provider(Some(Box::new(TestImageProvider { origin_clean: false })));

    // Verify CORS SecurityError on tainted external image first, then clean copy
    let cors_res = run_async(
        &mut rt,
        &mut host,
        r#"
        const adapter = await navigator.gpu.requestAdapter();
        const device = await adapter.requestDevice();
        const tex = device.createTexture({
            size: [2, 2, 1],
            format: "rgba8unorm",
            usage: GPUTextureUsage.COPY_DST | GPUTextureUsage.TEXTURE_BINDING | GPUTextureUsage.RENDER_ATTACHMENT,
        });
        let gotSecurityErr = false;
        try {
            device.queue.copyExternalImageToTexture({ source: {} }, { texture: tex }, [2, 2]);
        } catch (e) {
            gotSecurityErr = (e.name === "SecurityError");
        }
        if (!gotSecurityErr) throw new Error("expected SecurityError on tainted cross-origin image");
        return "cors-blocked";
        "#,
    );
    assert_eq!(cors_res, "cors-blocked");

    // Now test clean copyExternalImageToTexture + full compute & render encoder recording
    host.webgpu.set_external_image_provider(Some(Box::new(TestImageProvider { origin_clean: true })));
    backend.clear_record();
    let result = run_async(
        &mut rt,
        &mut host,
        r#"
        const adapter = await navigator.gpu.requestAdapter();
        const device = await adapter.requestDevice();

        const csMod = device.createShaderModule({
            code: `@group(0) @binding(0) var<storage, read_write> data: array<f32>;
                   @compute @workgroup_size(64) fn main() { data[0] = 1.0; }`,
        });
        const csPipe = device.createComputePipeline({ layout: "auto", compute: { module: csMod } });
        const ssbo = device.createBuffer({ size: 256, usage: GPUBufferUsage.STORAGE | GPUBufferUsage.COPY_DST });
        const csBg = device.createBindGroup({
            layout: csPipe.getBindGroupLayout(0),
            entries: [{ binding: 0, resource: { buffer: ssbo } }],
        });

        const rsMod = device.createShaderModule({
            code: `@vertex fn vs() -> @builtin(position) vec4f { return vec4f(0.0); }
                   @fragment fn fs() -> @location(0) vec4f { return vec4f(1.0); }`,
        });
        const dynBgl = device.createBindGroupLayout({
            entries: [{
                binding: 0,
                visibility: GPUShaderStage.VERTEX | GPUShaderStage.FRAGMENT,
                buffer: { type: "uniform", hasDynamicOffset: true },
            }],
        });
        const pl = device.createPipelineLayout({ bindGroupLayouts: [dynBgl] });
        const rsPipe = device.createRenderPipeline({
            layout: pl,
            vertex: {
                module: rsMod,
                entryPoint: "vs",
                buffers: [{
                    arrayStride: 12,
                    attributes: [{ format: "float32x3", offset: 0, shaderLocation: 0 }],
                }],
            },
            fragment: { module: rsMod, entryPoint: "fs", targets: [{ format: "rgba8unorm" }] },
            primitive: { topology: "triangle-list", cullMode: "back", frontFace: "ccw" },
        });

        const ubo = device.createBuffer({ size: 512, usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.COPY_DST });
        const vbo = device.createBuffer({ size: 64, usage: GPUBufferUsage.VERTEX | GPUBufferUsage.COPY_DST });
        const ibo = device.createBuffer({ size: 32, usage: GPUBufferUsage.INDEX | GPUBufferUsage.COPY_DST });
        const rtTex = device.createTexture({
            size: [64, 64, 1],
            format: "rgba8unorm",
            usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.COPY_DST,
        });

        // Zero-copy writeBuffer (TypedArray element offset + size) & copyExternalImageToTexture
        const verts = new Float32Array([99, 0, 0, 1, 1, 0, 0]);
        device.queue.writeBuffer(vbo, 0, verts, 1, 6);
        device.queue.writeBuffer(ibo, 0, new Uint16Array([0, 1, 2, 0]));
        device.queue.copyExternalImageToTexture(
            { source: {}, flipY: true },
            { texture: rtTex, premultipliedAlpha: true },
            [2, 2],
        );

        const rsBg = device.createBindGroup({
            layout: dynBgl,
            entries: [{ binding: 0, resource: { buffer: ubo, offset: 0, size: 256 } }],
        });

        // Record a RenderBundle too
        const bundleEnc = device.createRenderBundleEncoder({ colorFormats: ["rgba8unorm"] });
        bundleEnc.setPipeline(rsPipe);
        bundleEnc.draw(3, 1, 0, 0);
        const bundle = bundleEnc.finish({ label: "static-bundle" });

        // Record ComputePass + RenderPass in one CommandEncoder
        const enc = device.createCommandEncoder({ label: "frame-enc" });
        const cpass = enc.beginComputePass({ label: "particles" });
        cpass.setPipeline(csPipe);
        cpass.setBindGroup(0, csBg);
        cpass.dispatchWorkgroups(8, 2, 1);
        cpass.end();

        const rpass = enc.beginRenderPass({
            label: "main-render",
            colorAttachments: [{
                view: rtTex.createView(),
                loadOp: "clear",
                clearValue: { r: 0.1, g: 0.2, b: 0.3, a: 1.0 },
                storeOp: "store",
            }],
        });
        rpass.setViewport(0, 0, 64, 64, 0, 1);
        rpass.setScissorRect(2, 4, 60, 56);
        rpass.setBlendConstant([0.25, 0.5, 0.75, 1.0]);
        rpass.setStencilReference(7);
        rpass.setPipeline(rsPipe);
        rpass.setBindGroup(0, rsBg, [256]);
        rpass.setVertexBuffer(0, vbo, 0, 24);
        rpass.setIndexBuffer(ibo, "uint16", 0, 8);
        rpass.drawIndexed(3, 2, 0, 0, 0);
        rpass.executeBundles([bundle]);
        rpass.end();

        device.queue.submit([enc.finish()]);
        await device.queue.onSubmittedWorkDone();
        return "recorded-ok";
        "#,
    );
    assert_eq!(result, "recorded-ok");

    let rec = backend.snapshot_record();
    // Verify zero-copy writeBuffer sliced 6 floats starting at element index 1 -> 24 bytes
    let vbo_write = &rec.buffer_writes[0];
    assert_eq!(vbo_write.2.len(), 24);
    assert_eq!(f32::from_le_bytes(vbo_write.2[0..4].try_into().unwrap()), 0.0);
    assert_eq!(f32::from_le_bytes(vbo_write.2[8..12].try_into().unwrap()), 1.0);

    // Verify clean copyExternalImageToTexture forwarded flip_y & premultiply_alpha
    assert_eq!(rec.texture_writes.len(), 1);
    assert!(rec.texture_writes[0].layout.flip_y);
    assert!(rec.texture_writes[0].layout.premultiply_alpha);

    // Verify exact ordered GpuCommand stream: ComputePass -> RenderPass -> SignalFence
    assert_eq!(rec.submitted_commands.len(), 3, "commands: {:?}", rec.submitted_commands);
    match &rec.submitted_commands[0] {
        GpuCommand::ComputePass { commands, label } => {
            assert_eq!(label.as_deref(), Some("particles"));
            assert!(matches!(commands[0], GpuComputePassCmd::SetPipeline(_)));
            assert!(matches!(commands[1], GpuComputePassCmd::SetBindings(_)));
            assert_eq!(commands[2], GpuComputePassCmd::DispatchWorkgroups { x: 8, y: 2, z: 1 });
        }
        other => panic!("expected ComputePass first, got {other:?}"),
    }
    match &rec.submitted_commands[1] {
        GpuCommand::RenderPass { commands, label, .. } => {
            assert_eq!(label.as_deref(), Some("main-render"));
            assert_eq!(
                commands[0],
                GpuRenderPassCmd::SetViewport { x: 0.0, y: 0.0, width: 64.0, height: 64.0, min_depth: 0.0, max_depth: 1.0 }
            );
            assert_eq!(commands[1], GpuRenderPassCmd::SetScissorRect { x: 2, y: 4, width: 60, height: 56 });
            assert_eq!(commands[2], GpuRenderPassCmd::SetBlendConstant([0.25, 0.5, 0.75, 1.0]));
            assert_eq!(commands[3], GpuRenderPassCmd::SetStencilReference(7));
            assert!(matches!(commands[4], GpuRenderPassCmd::SetPipeline(_)));
            assert!(matches!(commands[5], GpuRenderPassCmd::SetVertexBuffer { slot: 0, offset: 0, size: Some(24), .. }));
            assert!(matches!(commands[6], GpuRenderPassCmd::SetIndexBuffer { format: GpuIndexFormat::Uint16, offset: 0, size: Some(8), .. }));
            match &commands[7] {
                GpuRenderPassCmd::SetBindings(bs) => {
                    assert_eq!(bs.len(), 1);
                    assert!(matches!(bs[0], GpuResourceBinding::UniformBuffer { group: 0, binding: 0, offset: 256, .. }));
                }
                other => panic!("expected SetBindings with dynamic offset 256, got {other:?}"),
            }
            assert_eq!(
                commands[8],
                GpuRenderPassCmd::DrawIndexed { index_count: 3, instance_count: 2, first_index: 0, base_vertex: 0, first_instance: 0 }
            );
            // Replayed bundle commands
            assert!(matches!(commands[9], GpuRenderPassCmd::SetPipeline(_)));
            assert_eq!(
                commands[10],
                GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 }
            );
        }
        other => panic!("expected RenderPass second, got {other:?}"),
    }
    assert!(matches!(rec.submitted_commands[2], GpuCommand::SignalFence(_)));
}
