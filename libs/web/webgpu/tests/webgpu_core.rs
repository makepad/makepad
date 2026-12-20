#![forbid(unsafe_code)]

use std::any::{Any, TypeId};
use std::sync::Arc;

use makepad_js::{GcTracer, HostClassId, HostTraceHook, JsContext, JsRuntime, JsValue};
use makepad_web_gpu_core::HalGpuBackend;
use makepad_web_types::{
    GpuBackend, GpuBindGroupLayoutEntry, GpuBindingType, GpuCommand, GpuComputePassCmd, GpuIndexFormat,
    GpuLimits, GpuRenderPassCmd, GpuResourceBinding, GpuShaderStage, GpuTextureSampleType,
    GpuTextureViewDimension, MockGpuBackend, WgslEntryPointInfo, WgslModuleReflection,
};
use makepad_web_webgpu::{
    create_canvas_context, install_webgpu, poll_devices, ExternalImageData, ExternalImageProvider,
    ImageBitmapProvider, WebGpuHostState,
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
    fn new(backend: Arc<dyn GpuBackend>, is_secure_context: bool) -> Self {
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

fn setup_realm(backend: Arc<dyn GpuBackend>, secure: bool) -> (JsRuntime, TestHost) {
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
    let (mut rt, mut host) = setup_realm(backend.clone(), true);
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
        const language = navigator.gpu.wgslLanguageFeatures;
        if (language !== navigator.gpu.wgslLanguageFeatures || !(language instanceof WGSLLanguageFeatures)
            || [...language].join() !== "readonly_and_readwrite_storage_textures,packed_4x8_integer_dot_product,"
                + "unrestricted_pointer_parameters,pointer_composite_access,uniform_buffer_standard_layout,texture_and_sampler_let,"
                + "swizzle_assignment,linear_indexing,fragment_depth,unrestricted_aliasing" || language.size !== 10) {
            throw new Error("WGSL feature set mismatch");
        }
        let wrongBrand = false;
        try { language.has.call(adapter.features, "fragment_depth"); }
        catch (e) { wrongBrand = e instanceof TypeError; }
        if (!wrongBrand) throw new Error("language and adapter feature sets must have different brands");
        for (const features of [language, adapter.features]) {
            let count = 0;
            features.forEach((v, k, obj) => {
                if (obj !== features || "add" in obj || k !== v || !obj.has(k)) throw new Error("bad feature callback");
                ++count;
            });
            if (count !== features.size) throw new Error("missing features");
        }
        if (adapter.info.isFallbackAdapter !== false) throw new Error("isFallbackAdapter must be false");
        for (const gone of ["isFallbackAdapter", "requestAdapterInfo"]) {
            if (gone in adapter) throw new Error(gone + " is not a GPUAdapter member");
        }

        // Privacy-sanitized GPUAdapterInfo
        const info = adapter.info;
        if (info.vendor !== "makepad" || info.architecture !== "" || info.device !== ""
            || info.description !== "Makepad 3D Engine") {
            throw new Error("unsanitized adapter info: " + JSON.stringify(info));
        }

        // Features: Set-like and NEVER timestamp-query
        if (adapter.features.has("timestamp-query")) throw new Error("timestamp-query must NEVER be exposed");
        if (!adapter.features.has("depth32float-stencil8")) throw new Error("missing depth32float-stencil8");
        if (!adapter.features.has("float32-filterable")) throw new Error("missing float32-filterable");
        if (!adapter.features.has("indirect-first-instance")) throw new Error("missing indirect-first-instance");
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
        if ([...device.features].join() !== "core-features-and-limits,depth32float-stencil8") {
            throw new Error("device.features mismatch");
        }
        // A required limit worse than the spec default leaves the default (WebGPU requestDevice).
        if (device.limits.maxTextureDimension2D !== 8192) throw new Error("required limit below default not clamped");
        if (device.limits.maxBufferSize !== 256 * 1024 * 1024) throw new Error("bucketed maxBufferSize mismatch");
        if (device.limits.maxColorAttachments !== 8) throw new Error("bucketed maxColorAttachments mismatch");
        if (device.limits.maxComputeWorkgroupSizeX !== 256) throw new Error("workgroup X mismatch");
        if (device.limits.maxComputeWorkgroupsPerDimension !== 65535) throw new Error("workgroups dim mismatch");

        // Enumerable limits check (Three.js iterates `for (const k in adapter.limits)`)
        let limitKeys = 0;
        for (const k in adapter.limits) { limitKeys++; }
        if (limitKeys < 30) throw new Error("expected >=30 enumerable limits, got " + limitKeys);

        // Occlusion query set succeeds; a timestamp query set without timestamp-query throws a
        // TypeError (WebGPU createQuerySet: a query type the device lacks the feature for).
        const oq = device.createQuerySet({ type: "occlusion", count: 8 });
        if (oq.type !== "occlusion" || oq.count !== 8) throw new Error("occlusion querySet mismatch");
        oq.destroy();

        let tsThrew = null;
        try { device.createQuerySet({ type: "timestamp", count: 2 }); } catch (e) { tsThrew = e.name; }
        if (tsThrew !== "TypeError") throw new Error("timestamp querySet must throw TypeError, got " + tsThrew);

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
    let (mut rt, mut host) = setup_realm(backend.clone(), true);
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

        function checkMapping(buffer) {
            for (const method of ["transfer", "transferToFixedLength"]) {
                let refused = false;
                try { buffer[method](); } catch (e) { refused = e instanceof TypeError; }
                if (!refused || buffer.byteLength !== 16) throw new Error("mapping transferable via " + method);
            }
        }
        checkMapping(ab);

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
        checkMapping(readAb);
        const out = new Float32Array(readAb);
        if (out[0] !== 1.5 || out[1] !== -2.25 || out[2] !== 3.75 || out[3] !== 42.0) {
            throw new Error("readback mismatch: " + Array.from(out).join(","));
        }
        readBuf.unmap();
        if (readAb.byteLength !== 0) throw new Error("read ArrayBuffer not detached on unmap");

        await readBuf.mapAsync(GPUMapMode.READ);
        const destroyed = new Uint8Array(readBuf.getMappedRange());
        readBuf.destroy();
        if (destroyed.byteLength !== 0) throw new Error("buffer destroy left view attached");
        await writeBuf.mapAsync(GPUMapMode.WRITE);
        const lost = writeBuf.getMappedRange();
        device.destroy();
        if (lost.byteLength !== 0) throw new Error("device destroy left range attached");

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
                workgroup_storage_size: 0,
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
                sampled_pairs: vec![],
            },
            WgslEntryPointInfo {
                name: "fs_main".into(),
                stage: GpuShaderStage::FRAGMENT,
                workgroup_size: [1, 1, 1],
                workgroup_storage_size: 0,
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
                sampled_pairs: vec![],
            },
        ],
        overrides: vec![],
        messages: vec![],
        enables_f16: false,
    }));

    let (mut rt, mut host) = setup_realm(backend.clone(), true);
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
    let (mut rt, mut host) = setup_realm(backend.clone(), true);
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
        bundleEnc.setBindGroup(0, rsBg, [0]);
        bundleEnc.setVertexBuffer(0, vbo, 0, 36);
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
            assert!(matches!(commands[10], GpuRenderPassCmd::SetVertexBuffer { slot: 0, offset: 0, size: Some(36), .. }));
            assert!(matches!(&commands[11], GpuRenderPassCmd::SetBindings(bs)
                if matches!(bs.as_slice(), [GpuResourceBinding::UniformBuffer { group: 0, binding: 0, offset: 0, .. }])));
            assert_eq!(
                commands[12],
                GpuRenderPassCmd::Draw { vertex_count: 3, instance_count: 1, first_vertex: 0, first_instance: 0 }
            );
        }
        other => panic!("expected RenderPass second, got {other:?}"),
    }
    assert!(matches!(rec.submitted_commands[2], GpuCommand::SignalFence(_)));
}

const MSAA_SETUP: &str = r#"
    const adapter = await navigator.gpu.requestAdapter();
    const device = await adapter.requestDevice();
    const module = device.createShaderModule({ code: `
        @vertex fn vs(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4f {
            return vec4f(f32(i32(vi & 1u) * 4 - 1), f32(i32(vi >> 1u) * 4 - 1), 0.0, 1.0);
        }
        @fragment fn fs() -> @location(0) vec4f { return vec4f(1.0, 0.0, 0.0, 1.0); }` });
    const pipeline = device.createRenderPipeline({
        layout: "auto",
        vertex: { module, entryPoint: "vs" },
        fragment: { module, entryPoint: "fs", targets: [{ format: "rgba8unorm" }] },
        multisample: { count: 4 },
    });
    const tex = (format, sampleCount) => device.createTexture({
        size: [8, 8], format, sampleCount,
        usage: GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.TEXTURE_BINDING,
    });
    const msaa = tex("rgba8unorm", 4);
    const resolve = tex("rgba8unorm", 1);
    const pass = async (view, resolveTarget, storeOp, draw) => {
        device.pushErrorScope("validation");
        const enc = device.createCommandEncoder();
        const p = enc.beginRenderPass({ colorAttachments: [{
            view, resolveTarget, loadOp: "clear", clearValue: [0, 0, 0, 1], storeOp,
        }] });
        if (draw) { p.setPipeline(pipeline); p.draw(3); }
        p.end();
        device.queue.submit([enc.finish()]);
        const err = await device.popErrorScope();
        return err === null ? "ok" : err.message;
    };
"#;

#[test]
fn webgpu_msaa_resolve_target_wired_through_render_pass() {
    let backend = Arc::new(HalGpuBackend::new_headless());
    let (mut rt, mut host) = setup_realm(backend.clone(), true);
    for (store_op, copies) in [("discard", 0), ("store", 1)] {
        let body = format!(r#"{MSAA_SETUP} return await pass(msaa.createView(), resolve.createView(), "{store_op}", true);"#);
        assert_eq!(run_async(&mut rt, &mut host, &body), "ok", "storeOp {store_op}");
        let probe = backend.last_render_pass().expect("render pass probe");
        assert_eq!(probe.samples, 4, "the pass renders 4x multisampled");
        assert_eq!(probe.resolved, vec![true], "colour attachment 0 resolves into its resolveTarget");
        assert_eq!(probe.draws, 1);
        assert_eq!(probe.msaa_store_copies, copies, "storeOp {store_op} keeps the multisampled image");
    }
    let errors = run_async(&mut rt, &mut host, &format!(r#"{MSAA_SETUP}
        return [
            await pass(resolve.createView(), tex("rgba8unorm", 1).createView(), "store", false),
            await pass(msaa.createView(), tex("bgra8unorm", 1).createView(), "store", false),
            await pass(msaa.createView(), tex("rgba8unorm", 4).createView(), "store", false),
        ].join("|");"#));
    let errors: Vec<&str> = errors.split('|').collect();
    assert!(errors[0].contains("multisampled"), "single-sampled view with a resolveTarget: {}", errors[0]);
    assert!(errors[1].contains("format"), "resolveTarget of another format: {}", errors[1]);
    assert!(errors[2].contains("single-sampled"), "multisampled resolveTarget: {}", errors[2]);
}

struct FixedBitmap(ExternalImageData);

impl ImageBitmapProvider for FixedBitmap {
    fn resolve_image_bitmap(&mut self, _vm: &makepad_js::vm::Vm, source: JsValue) -> Option<ExternalImageData> {
        source.is_object().then(|| self.0.clone())
    }
}

const COPY_SETUP: &str = r#"
    const adapter = await navigator.gpu.requestAdapter();
    const device = await adapter.requestDevice();
    const texture = device.createTexture({
        size: [2, 2, 1], format: "rgba8unorm",
        usage: GPUTextureUsage.COPY_DST | GPUTextureUsage.TEXTURE_BINDING,
    });
    const copy = (source) => {
        try { device.queue.copyExternalImageToTexture({ source }, { texture }, [1, 1]); return "ok"; }
        catch (e) { return e.name; }
    };
"#;

#[test]
fn webgpu_copy_external_image_reads_image_bitmaps() {
    let backend = Arc::new(MockGpuBackend::new());
    let (mut rt, mut host) = setup_realm(backend.clone(), true);
    let bitmap = |w: u32, h: u32, rgba8: Vec<u8>, origin_clean: bool| ExternalImageData { width: w, height: h, rgba8, origin_clean };
    for (img, want) in [
        (bitmap(1, 1, vec![9, 8, 7, 255], true), "ok"),
        (bitmap(0, 0, Vec::new(), true), "InvalidStateError"),
        (bitmap(1, 1, vec![9, 8, 7, 255], false), "SecurityError"),
    ] {
        host.webgpu.set_image_bitmap_provider(Some(Box::new(FixedBitmap(img))));
        assert_eq!(run_async(&mut rt, &mut host, &format!("{COPY_SETUP} return copy({{}});")), want, "provider bitmap");
    }
    host.webgpu.set_image_bitmap_provider(None);
    let got = run_async(&mut rt, &mut host, &format!(r#"{COPY_SETUP}
        return [
            copy({{ width: 1, height: 1, data: new Uint8ClampedArray([1, 2, 3, 4]) }}),
            copy({{ width: 1, height: 1, _mp_rgba: new Uint8Array([5, 6, 7, 8]), close() {{}} }}),
            copy({{ width: 1, height: 1, rgba8: new Uint8Array([10, 11, 12, 13]) }}),
            copy({{ width: 0, height: 0, close() {{}} }}),
            copy({{ width: 2, height: 2, data: new Uint8Array(4) }}),
            copy({{ width: 1, height: 1, data: new Uint8Array(4), originClean: false }}),
            copy({{ foo: 1 }}),
        ].join(",");"#));
    assert_eq!(got, "ok,ok,ok,InvalidStateError,OperationError,SecurityError,TypeError");
    let uploads: Vec<Vec<u8>> = backend.snapshot_record().texture_writes.into_iter().map(|w| w.data).collect();
    assert_eq!(uploads, vec![vec![9, 8, 7, 255], vec![1, 2, 3, 4], vec![5, 6, 7, 8], vec![10, 11, 12, 13]], "only usable sources upload");
}

/// A `bgra8unorm` destination takes the RGBA8 source with red and blue swapped; a zero-sized
/// copy is a valid no-op; a copy deeper than one layer is a validation error.
#[test]
fn webgpu_copy_external_image_bgra_zero_size_and_depth() {
    let backend = Arc::new(MockGpuBackend::new());
    let (mut rt, mut host) = setup_realm(backend.clone(), true);
    let got = run_async(&mut rt, &mut host, r#"
        const adapter = await navigator.gpu.requestAdapter();
        const device = await adapter.requestDevice();
        const usage = GPUTextureUsage.COPY_DST | GPUTextureUsage.TEXTURE_BINDING;
        const tex = (format) => device.createTexture({ size: [2, 2, 1], format, usage });
        const source = { width: 1, height: 1, data: new Uint8Array([200, 100, 50, 255]) };
        const copy = async (texture, size) => {
            device.pushErrorScope("validation");
            device.queue.copyExternalImageToTexture({ source }, { texture }, size);
            const err = await device.popErrorScope();
            return err === null ? "ok" : "validation";
        };
        return [
            await copy(tex("bgra8unorm"), [1, 1]),
            await copy(tex("rgba8unorm"), [1, 1]),
            await copy(tex("rgba8unorm"), [0, 1]),
            await copy(tex("rgba8unorm"), [1, 1, 0]),
            await copy(tex("rgba8unorm"), [1, 1, 2]),
        ].join(",");
    "#);
    assert_eq!(got, "ok,ok,ok,ok,validation", "bgra, rgba, zero width, zero depth, depth 2");
    let uploads: Vec<Vec<u8>> = backend.snapshot_record().texture_writes.into_iter().map(|w| w.data).collect();
    assert_eq!(uploads, vec![vec![50, 100, 200, 255], vec![200, 100, 50, 255]], "BGRA swizzle; zero-sized copies write nothing");
}

/// `setBindGroup` checks each dynamic offset's alignment and that the binding's resolved
/// range, moved by it, stays in its buffer (an omitted size resolves at creation, so any
/// offset moves it past the end). `beginRenderPass` takes only single-mip, single-layer views
/// of this device's RENDER_ATTACHMENT textures.
#[test]
fn webgpu_dynamic_offsets_and_attachment_views_validated() {
    let backend = Arc::new(MockGpuBackend::new());
    let (mut rt, mut host) = setup_realm(backend, true);
    let got = run_async(&mut rt, &mut host, r#"
        const adapter = await navigator.gpu.requestAdapter();
        const device = await adapter.requestDevice();
        const buf = device.createBuffer({ size: 1024, usage: GPUBufferUsage.UNIFORM });
        const layout = device.createBindGroupLayout({ entries: [{
            binding: 0, visibility: GPUShaderStage.COMPUTE, buffer: { type: "uniform", hasDynamicOffset: true },
        }] });
        const sized = device.createBindGroup({ layout, entries: [{ binding: 0, resource: { buffer: buf, size: 256 } }] });
        const whole = device.createBindGroup({ layout, entries: [{ binding: 0, resource: { buffer: buf } }] });
        const scoped = async (f) => {
            device.pushErrorScope("validation");
            f();
            const err = await device.popErrorScope();
            return err === null ? "ok" : err.message;
        };
        // A failing pass command invalidates the encoder; its error is generated at finish().
        const set = (bg, offsets) => scoped(() => {
            const enc = device.createCommandEncoder();
            const pass = enc.beginComputePass();
            pass.setBindGroup(0, bg, offsets);
            pass.end();
            enc.finish();
        });
        const attach = (view) => scoped(() => {
            const enc = device.createCommandEncoder();
            const pass = enc.beginRenderPass({
                colorAttachments: [{ view, loadOp: "clear", storeOp: "store" }],
            });
            pass.end();
            enc.finish();
        });
        const mipped = device.createTexture({
            size: [4, 4], format: "rgba8unorm", mipLevelCount: 2, usage: GPUTextureUsage.RENDER_ATTACHMENT,
        });
        const sampledOnly = device.createTexture({ size: [4, 4], format: "rgba8unorm", usage: GPUTextureUsage.TEXTURE_BINDING });
        return [
            await set(sized, [256]),
            await set(sized, [768]),
            await set(sized, [128]),
            await set(sized, [1024]),
            await set(whole, [0]),
            await set(whole, [256]),
            await set(sized, []),
            await attach(mipped.createView({ baseMipLevel: 1, mipLevelCount: 1 })),
            await attach(mipped.createView()),
            await attach(sampledOnly.createView()),
        ].join("|");
    "#);
    let got: Vec<&str> = got.split('|').collect();
    assert_eq!(&got[..2], ["ok", "ok"], "aligned offsets keeping the 256-byte range in the buffer");
    assert!(got[2].contains("multiple of 256"), "misaligned dynamic offset: {}", got[2]);
    assert!(got[3].contains("past the buffer"), "offset moving the range past the end: {}", got[3]);
    assert_eq!(got[4], "ok", "whole-buffer binding at offset 0");
    assert!(got[5].contains("past the buffer"), "an omitted size is resolved, not shrunk by the offset: {}", got[5]);
    assert!(got[6].contains("dynamic offsets"), "missing dynamic offset: {}", got[6]);
    assert_eq!(got[7], "ok", "a one-mip view of a RENDER_ATTACHMENT texture");
    assert!(got[8].contains("1 mip level"), "a two-mip attachment view: {}", got[8]);
    assert!(got[9].contains("RENDER_ATTACHMENT"), "a view of a texture without RENDER_ATTACHMENT: {}", got[9]);
}

#[test]
fn webgpu_draws_stay_inside_their_index_and_vertex_buffers() {
    let backend = Arc::new(MockGpuBackend::new());
    let (mut rt, mut host) = setup_realm(backend, true);
    let got = run_async(&mut rt, &mut host, r#"
        const adapter = await navigator.gpu.requestAdapter();
        const device = await adapter.requestDevice();
        const module = device.createShaderModule({ code: `
            @vertex fn vs(@location(0) a: vec2f, @location(1) b: f32) -> @builtin(position) vec4f { return vec4f(a, b, 1.0); }
            @fragment fn fs() -> @location(0) vec4f { return vec4f(1.0); }` });
        const pipeline = device.createRenderPipeline({
            layout: "auto",
            vertex: { module, buffers: [
                { arrayStride: 16, attributes: [{ format: "float32x2", offset: 4, shaderLocation: 0 }] },
                { arrayStride: 4, stepMode: "instance", attributes: [{ format: "float32", offset: 0, shaderLocation: 1 }] },
            ] },
            fragment: { module, targets: [{ format: "rgba8unorm" }] },
            primitive: { topology: "triangle-strip", stripIndexFormat: "uint16" },
        });
        const buffer = (size, usage) => device.createBuffer({ size, usage });
        const vertices = buffer(44, GPUBufferUsage.VERTEX), instances = buffer(8, GPUBufferUsage.VERTEX);
        const indices = buffer(8, GPUBufferUsage.INDEX);
        const target = device.createTexture({ size: [4, 4], format: "rgba8unorm", usage: GPUTextureUsage.RENDER_ATTACHMENT });
        // The same draw in a pass and in a bundle gets the same verdict.
        const draw = async (f) => {
            const verdicts = [];
            for (const bundled of [false, true]) {
                device.pushErrorScope("validation");
                const enc = device.createCommandEncoder();
                const pass = enc.beginRenderPass({ colorAttachments: [{ view: target.createView(), loadOp: "clear", storeOp: "store" }] });
                const to = bundled ? device.createRenderBundleEncoder({ colorFormats: ["rgba8unorm"] }) : pass;
                to.setPipeline(pipeline);
                to.setVertexBuffer(0, vertices);
                to.setVertexBuffer(1, instances);
                f(to);
                if (bundled) to.finish();
                pass.end();
                enc.finish();
                const err = await device.popErrorScope();
                verdicts.push(err === null ? "ok" : err.message);
            }
            return verdicts.join("&");
        };
        return [
            await draw((p) => p.draw(3, 2)),
            await draw((p) => p.draw(3, 2, 1)),
            await draw((p) => p.draw(3, 2, 0, 1)),
            await draw((p) => { p.setVertexBuffer(1, null); p.draw(3); }),
            await draw((p) => p.drawIndexed(3)),
            await draw((p) => { p.setIndexBuffer(indices, "uint16"); p.drawIndexed(4); }),
            await draw((p) => { p.setIndexBuffer(indices, "uint16"); p.drawIndexed(4, 1, 1); }),
            await draw((p) => { p.setIndexBuffer(indices, "uint32"); p.drawIndexed(2); }),
            await draw((p) => p.setVertexBuffer(0xffffffff, null)),
            await draw((p) => p.setVertexBuffer(1, null, 4)),
            await draw((p) => p.setVertexBuffer(0, vertices, 2)),
            await draw((p) => p.setIndexBuffer(indices, "uint32", 2)),
            await draw((p) => p.setVertexBuffer(0, vertices, 40, 8)),
        ].join("|");
    "#);
    let got: Vec<&str> = got.split('|').collect();
    let want = ["ok", "vertex buffer 0", "vertex buffer 1", "not set", "needs an index buffer", "ok", "reads 5 indices", "stripIndexFormat",
        "maxVertexBuffers", "no range", "multiple of 4", "multiple of the index size", "or range"];
    assert_eq!(got.len(), want.len());
    for (got, want) in got.iter().zip(want) {
        let verdicts: Vec<_> = got.split('&').collect();
        assert!(verdicts.len() == 2 && verdicts.iter().all(|v| if want == "ok" { *v == want } else { v.contains(want) }), "{want}: {verdicts:?}");
    }
}
