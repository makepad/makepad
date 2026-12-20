#![forbid(unsafe_code)]

//! WebGPU CTS Wave 2 behaviours: requestDevice limit resolution, device-limit validation of
//! layouts, pipelines, bind groups and textures, deferred encoder errors, async pipeline
//! rejection, mapAsync early/deferred rejection, uncaptured error delivery, compilation message
//! positions, the format capability checks, layout/shader binding compatibility and the
//! one-device-per-adapter rule.

mod cts_w2_harness;

use cts_w2_harness::{mock, run};
use makepad_web_types::GpuError;

#[test]
fn feature_sets_use_the_captured_set_methods() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const sets = [navigator.gpu.wgslLanguageFeatures, adapter.features];
        const names = ["keys", "values", "entries", "has"];
        const methods = names.map(k => Set.prototype[k]);
        try {
            for (const k of names) Set.prototype[k] = () => { throw new Error(k); };
            return sets.map(s => {
                const keys = [...s.keys()];
                const values = [...s.values()];
                const entries = [...s.entries()];
                return keys.length === s.size && values.length === s.size && entries.length === s.size
                    && keys.every((k, i) => s.has(k) && values[i] === k && entries[i][0] === k && entries[i][1] === k);
            }).join(",");
        } finally {
            names.forEach((k, i) => Set.prototype[k] = methods[i]);
        }
    "#);
    assert_eq!(got, "true,true");
}

#[test]
fn invalid_descriptors_return_labeled_objects_and_keep_the_first_error() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        device.pushErrorScope("validation");
        const sampler = device.createSampler({ label: "first", maxAnisotropy: 0 });
        const encoder = device.createRenderBundleEncoder({ label: "second", colorFormats: [] });
        const error = await device.popErrorScope();
        return [sampler instanceof GPUSampler, sampler.label, encoder instanceof GPURenderBundleEncoder,
            encoder.label, error.message].join("|");
    "#);
    assert_eq!(got, "true|first|true|second|A sampler's maxAnisotropy is at least 1");
}

#[test]
fn object_labels_are_independent_and_check_their_own_receiver() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const sampler = device.createSampler({ label: "initial" });
        const labels = [sampler.label];
        const objects = [device, device.queue, sampler, device.createCommandEncoder()];
        objects.forEach((obj, i) => { obj.label = i; });
        for (const obj of objects) labels.push(obj.label);
        const { get, set } = Object.getOwnPropertyDescriptor(GPUQueue.prototype, "label");
        labels.push(await check(() => get.call(device)));
        labels.push(await check(() => set.call(device, {
            toString() { labels.push("coerced"); return "wrong"; }
        })));
        return [...labels, device.label, device.queue.label].join(",");
    "#);
    assert_eq!(got, "initial,0,1,2,3,throw:TypeError,coerced,throw:TypeError,0,1");
}

#[test]
fn read_only_properties_use_the_branded_object_and_keep_their_values() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const t = device.createTexture({
            size: [8, 4, 3], mipLevelCount: 2, format: "r8unorm", usage: GPUTextureUsage.COPY_SRC
        });
        const b = device.createBuffer({ size: 12, usage: GPUBufferUsage.COPY_DST });
        const { get, set } = Object.getOwnPropertyDescriptor(GPUTexture.prototype, "width");
        t.destroy();
        return [
            device.limits === L, get.call(t), t.height, t.depthOrArrayLayers, t.mipLevelCount,
            t.sampleCount, t.format, t.dimension, t.usage === GPUTextureUsage.COPY_SRC,
            b.size, b.mapState, set === undefined, await check(() => get.call(b)),
        ].join(",");
    "#);
    assert_eq!(got, "true,8,4,3,2,1,r8unorm,2d,true,12,unmapped,true,throw:TypeError");
}

#[test]
fn queue_source_bounds_throw_before_device_validation() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const buffer = device.createBuffer({ size: 8, usage: GPUBufferUsage.COPY_SRC });
        const texture = device.createTexture({
            size: [1, 1], format: "rgba8unorm", usage: GPUTextureUsage.COPY_SRC
        });
        const data = new Uint16Array(2);
        const queue = device.queue;
        return [
            await check(() => queue.writeBuffer(buffer, 0, data, 3)),
            await check(() => queue.writeBuffer(buffer, 0, data, 1, 2)),
            await check(() => queue.writeBuffer(buffer, 0, data, 0, 2)),
            await check(() => queue.writeTexture({ texture }, data, { offset: 5 }, [1, 1])),
            await check(() => queue.writeTexture({ texture }, data, {}, [1, 1])),
            await check(() => queue.writeTexture({ texture, aspect: "wrong" }, data, {}, [1, 1])),
        ].join(",");
    "#);
    assert_eq!(got, "throw:RangeError,throw:RangeError,error,throw:RangeError,error,throw:TypeError");
}

#[test]
fn render_commands_preserve_receiver_order_and_defer_draw_errors_until_finish() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const output = [];
        const count = { valueOf() { output.push("converted"); return 3; } };
        for (const proto of [GPURenderPassEncoder.prototype, GPURenderBundleEncoder.prototype]) {
            output.push(await check(() => proto.draw.call({}, count)));
        }
        const bundle = device.createRenderBundleEncoder({ colorFormats: ["rgba8unorm"] });
        const indirect = device.createBuffer({ size: 16, usage: GPUBufferUsage.INDIRECT });
        output.push(await check(() => bundle.drawIndirect(indirect, 0)));
        output.push(await check(() => bundle.finish()));
        output.push(await check(() => bundle.draw(3)));
        return output.join(",");
    "#);
    assert_eq!(got, "throw:TypeError,converted,throw:TypeError,ok,error,error");
}

#[test]
fn every_limit_round_trips_and_unknown_names_reject_before_conversion() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const a = await navigator.gpu.requestAdapter();
        let trace = "";
        const attempt = async (requiredLimits) => {
            try { await a.requestDevice({ requiredLimits }); return "ok"; }
            catch (e) { return e.name; }
        };
        const unknown = await attempt({
            get futureLimit() { trace += "G"; return { valueOf() { trace += "V"; return 1; } }; },
            get maxBindGroups() { trace += "B"; return 1; }
        });
        const alignment = await attempt({ minStorageBufferOffsetAlignment: 4294967296 });
        const names = Object.getOwnPropertyNames(Object.getPrototypeOf(a.limits))
            .filter(name => name.startsWith("max") || name.startsWith("min"));
        const requiredLimits = {};
        for (const name of names) requiredLimits[name] = a.limits[name];
        const d = await a.requestDevice({ requiredLimits });
        return [unknown, trace, alignment, names.length,
            names.every(name => d.limits[name] === requiredLimits[name])].join("|");
    "#);
    assert_eq!(got, "OperationError|G|OperationError|35|true");
}

#[test]
fn required_limits_resolve_against_spec_defaults_and_the_adapter() {
    let (mut rt, mut host, _) = mock();
    let inter_stage = run(&mut rt, &mut host, "return device.limits.maxInterStageShaderVariables.toString();");
    assert_eq!(inter_stage, makepad_web_gpu_core::bind_layout::MAX_INTER_STAGE_SHADER_VARIABLES.to_string());
    let got = run(&mut rt, &mut host, r#"
        // An adapter gives out one device, so each request takes a fresh adapter.
        const fresh = () => navigator.gpu.requestAdapter();
        const req = async (lim) => {
            try { await (await fresh()).requestDevice({ requiredLimits: lim }); return "ok"; } catch (e) { return e.name; }
        };
        const d = await (await fresh()).requestDevice({ requiredLimits: {
            maxTextureDimension2D: 2048, minUniformBufferOffsetAlignment: 512, maxBindGroups: 3 } });
        return [
            d.limits.maxTextureDimension2D, d.limits.minUniformBufferOffsetAlignment, d.limits.maxBindGroups,
            d.limits.maxStorageBuffersInFragmentStage === d.limits.maxStorageBuffersPerShaderStage,
            d.limits.maxStorageTexturesInVertexStage === d.limits.maxStorageTexturesPerShaderStage,
            await req({ maxTextureDimension2D: adapter.limits.maxTextureDimension2D + 1 }),
            await req({ minUniformBufferOffsetAlignment: 3 }),
            await req({ minUniformBufferOffsetAlignment: adapter.limits.minUniformBufferOffsetAlignment / 2 }),
            await req({ maxNotALimit: 1 }),
            await req({ maxBindGroups: adapter.limits.maxBindGroups }),
            "maxInterStageShaderComponents" in adapter.limits,
            await req({ maxInterStageShaderComponents: 1 }),
        ].join(",");
    "#);
    assert_eq!(got, "8192,256,4,true,true,OperationError,OperationError,OperationError,OperationError,ok,false,OperationError",
        "worse-than-default limits keep the default; better than the adapter, non-power-of-two or unknown reject");
}

#[test]
fn adapter_feature_level_and_adapter_info_identity() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const bad = await Promise.all(["cor", "Core", ""].map((featureLevel) => navigator.gpu.requestAdapter({ featureLevel })));
        const compat = await navigator.gpu.requestAdapter({ featureLevel: "compatibility" });
        return [
            bad.every((a) => a === null), compat !== null,
            adapter.info === adapter.info, device.adapterInfo === device.adapterInfo,
            device.adapterInfo !== adapter.info, device.adapterInfo instanceof GPUAdapterInfo,
            device.adapterInfo.vendor === adapter.info.vendor,
            compat.features.has("core-features-and-limits"),
            [...device.features].join("+"), [...(await compat.requestDevice()).features].join("+"),
        ].join(",");
    "#);
    assert_eq!(got, "true,true,true,true,true,true,true,true,core-features-and-limits,");
}

#[test]
fn encoder_finish_reports_the_first_recording_error_before_unclosed_groups() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        async function finish(encoder) {
            device.pushErrorScope("validation");
            encoder.finish();
            return (await device.popErrorScope()).message;
        }
        const buf = device.createBuffer({ size: 16, usage: GPUBufferUsage.COPY_DST });
        const copy = device.createCommandEncoder();
        copy.copyBufferToBuffer(buf, buf);
        copy.clearBuffer(buf, 3);
        copy.pushDebugGroup("open");
        const compute = device.createCommandEncoder();
        const pass = compute.beginComputePass();
        pass.popDebugGroup();
        pass.pushDebugGroup("open");
        pass.end();
        device.pushErrorScope("validation");
        const bundle = device.createRenderBundleEncoder({ colorFormats: [] });
        const reason = (await device.popErrorScope()).message;
        bundle.popDebugGroup();
        return [await finish(copy), await finish(compute), reason, await finish(bundle)].join("|");
    "#);
    assert_eq!(got, "copyBufferToBuffer cannot copy a buffer into itself|popDebugGroup with no open debug group|A render bundle needs at least one attachment format|popDebugGroup with no open debug group");
}

#[test]
fn encoder_errors_wait_for_finish_and_ended_objects_error_at_once() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const buf = device.createBuffer({ size: 16, usage: GPUBufferUsage.COPY_DST });
        const enc = device.createCommandEncoder();
        const pass = enc.beginComputePass();
        const out = [
            await check(() => pass.dispatchWorkgroups(L.maxComputeWorkgroupsPerDimension + 1)),
            await check(() => pass.end()),
            await check(() => enc.finish()),
        ];
        const enc2 = device.createCommandEncoder();
        const p2 = enc2.beginComputePass();
        p2.end();
        out.push(await check(() => p2.end()), await check(() => enc2.finish()), await check(() => enc2.finish()));
        const enc3 = device.createCommandEncoder();
        const p3 = enc3.beginComputePass();
        out.push(await check(() => enc3.clearBuffer(buf)));
        p3.end();
        out.push(await check(() => enc3.finish()));
        return out.join(",");
    "#);
    assert_eq!(got, "ok,ok,error,error,ok,error,ok,error",
        "invalid pass commands and a locked encoder surface at finish(); an ended pass or encoder errors at once");
}

#[test]
fn async_pipeline_failures_reject_without_touching_error_scopes() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const bgl = device.createBindGroupLayout({ entries: [] });
        const layoutErr = await check(() => device.createPipelineLayout({
            bindGroupLayouts: Array.from({ length: L.maxBindGroups + 1 }, () => bgl) }));
        device.pushErrorScope("validation");
        const badLayout = device.createPipelineLayout({ bindGroupLayouts: Array.from({ length: L.maxBindGroups + 1 }, () => bgl) });
        await device.popErrorScope();
        const module = device.createShaderModule({ code: "@compute @workgroup_size(1) fn main() {}" });
        device.pushErrorScope("validation");
        let rejected = "resolved";
        try {
            await device.createComputePipelineAsync({ layout: badLayout, compute: { module, entryPoint: "main" } });
        } catch (e) {
            rejected = (e instanceof GPUPipelineError) + ":" + e.reason;
        }
        const scope = await device.popErrorScope();
        const good = await device.createComputePipelineAsync({ layout: "auto", compute: { module, entryPoint: "main" } });
        return [layoutErr, rejected, scope === null, good instanceof GPUComputePipeline].join(",");
    "#);
    assert_eq!(got, "error,true:validation,true,true");
}

#[test]
fn async_pipeline_errors_preserve_conversion_and_backend_messages() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const module = device.createShaderModule({ code:
            "@vertex fn main() -> @builtin(position) vec4f { return vec4f(0); }" });
        const desc = { layout: "auto", vertex: { module }, multisample: { count: 3 } };
        device.pushErrorScope("validation");
        device.createRenderPipeline(desc);
        const synchronous = (await device.popErrorScope()).message;
        const rejected = await device.createRenderPipelineAsync(desc).then(() => "ok", e => e.message);
        const conversion = await device.createComputePipelineAsync({}).then(() => "ok", e => e.message);
        return [synchronous, rejected, conversion].join("|");
    "#);
    // Missing attachments take precedence over the invalid sample count.
    assert_eq!(got, concat!(
        "A render pipeline needs at least one attachment|",
        "GPU validation error: A render pipeline needs at least one attachment|",
        "GPUComputePipelineDescriptor.layout is required",
    ));
}

#[test]
fn bind_groups_take_bare_buffers_and_check_binding_sizes() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const bgl = device.createBindGroupLayout({ entries: [
            { binding: 0, visibility: GPUShaderStage.COMPUTE, buffer: { type: "uniform" } },
            { binding: 1, visibility: GPUShaderStage.COMPUTE, buffer: { type: "storage" } },
        ] });
        const ubo = device.createBuffer({ size: 256, usage: GPUBufferUsage.UNIFORM });
        const big = device.createBuffer({ size: L.maxUniformBufferBindingSize + 256, usage: GPUBufferUsage.UNIFORM });
        const ssbo = device.createBuffer({ size: 64, usage: GPUBufferUsage.STORAGE });
        const bg = (u, s) => check(() => device.createBindGroup({ layout: bgl, entries: [
            { binding: 0, resource: u }, { binding: 1, resource: s }] }));
        return [
            await bg(ubo, ssbo),
            await bg({ buffer: ubo }, { buffer: ssbo, offset: 0, size: 64 }),
            await bg(big, ssbo),
            await bg(ubo, { buffer: ssbo, size: 6 }),
        ].join(",");
    "#);
    assert_eq!(got, "ok,ok,error,error", "bare GPUBuffer resources bind whole; maxUniformBufferBindingSize; storage size % 4");
}

#[test]
fn layouts_and_render_pipelines_respect_device_limits() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const tex = (n) => Array.from({ length: n }, (_, i) => ({ binding: i, visibility: GPUShaderStage.FRAGMENT, texture: {} }));
        const dyn = (n) => Array.from({ length: n }, (_, i) => ({
            binding: i, visibility: GPUShaderStage.COMPUTE, buffer: { type: "uniform", hasDynamicOffset: true } }));
        const bgl = (entries) => check(() => device.createBindGroupLayout({ entries }));
        const module = device.createShaderModule({ code: `
            @vertex fn vs() -> @builtin(position) vec4<f32> { return vec4<f32>(0.0, 0.0, 0.0, 1.0); }
            @fragment fn fs() -> @location(0) vec4<f32> { return vec4<f32>(1.0, 1.0, 1.0, 1.0); }` });
        const rp = (buffers, targets) => check(() => device.createRenderPipeline({ layout: "auto",
            vertex: { module, entryPoint: "vs", buffers }, fragment: { module, entryPoint: "fs", targets } }));
        const vb = (n) => Array.from({ length: n }, () => ({ arrayStride: 4, attributes: [] }));
        const t = (format, n) => Array.from({ length: n }, () => ({ format }));
        return [
            await bgl(tex(L.maxSampledTexturesPerShaderStage)),
            await bgl(tex(L.maxSampledTexturesPerShaderStage + 1)),
            await bgl(dyn(L.maxDynamicUniformBuffersPerPipelineLayout + 1)),
            await bgl([{ binding: L.maxBindingsPerBindGroup, visibility: GPUShaderStage.COMPUTE, buffer: {} }]),
            await rp(vb(L.maxVertexBuffers), t("rgba8unorm", 1)),
            await rp(vb(L.maxVertexBuffers + 1), t("rgba8unorm", 1)),
            await rp([{ arrayStride: L.maxVertexBufferArrayStride + 4, attributes: [] }], t("rgba8unorm", 1)),
            await rp([], t("rgba8unorm", L.maxColorAttachments + 1)),
            await rp([], t("rgba32float", 4)),
            await rp([], t("r8snorm", 1)),
        ].join(",");
    "#);
    assert_eq!(got, "ok,error,error,error,ok,error,error,error,error,error",
        "per-stage and dynamic binding counts, binding numbers, vertex buffers and stride, color target count, \
         bytes per sample and renderability");
}

#[test]
fn omitted_pipeline_entry_points_must_be_unique_within_their_stage() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const module = device.createShaderModule({ code: `
            @vertex fn vs() -> @builtin(position) vec4f { return vec4f(0.0); }
            @fragment fn first() -> @location(0) vec4f { return vec4f(1.0); }
            @fragment fn second() -> @location(0) vec4f { return vec4f(0.0); }
            @compute @workgroup_size(1) fn main() {}
            @compute @workgroup_size(1) fn extra() {}` });
        const rp = entryPoint => check(() => device.createRenderPipeline({ layout: "auto",
            vertex: { module }, fragment: { module, entryPoint, targets: [{ format: "rgba8unorm" }] } }));
        const layout = device.createPipelineLayout({ bindGroupLayouts: [] });
        const cp = entryPoint => check(() => device.createComputePipeline({ layout, compute: { module, entryPoint } }));
        return [
            await rp("first"), await rp("second"), await rp(), await rp(""), await rp("vs"),
            await cp("main"), await cp("extra"), await cp(), await cp(""), await cp("first"),
        ].join(",");
    "#);
    assert_eq!(got, "ok,ok,error,error,error,ok,ok,error,error,error");
}

#[test]
fn render_pipeline_depth_and_primitive_state() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const module = device.createShaderModule({ code:
            "@vertex fn vs() -> @builtin(position) vec4f { return vec4f(0.0); }" });
        const rp = (depthStencil, primitive) => check(() => device.createRenderPipeline({
            layout: "auto", vertex: { module, entryPoint: "vs" }, depthStencil, primitive }));
        const depth = { format: "depth24plus", depthWriteEnabled: false };
        const both = { format: "depth24plus-stencil8", depthWriteEnabled: false, stencilBack: { depthFailOp: "replace" } };
        return [
            await rp(), await rp(depth), await rp({ format: "depth24plus" }),
            await rp({ ...depth, depthWriteEnabled: true }), await rp({ ...depth, stencilFront: { compare: "never" } }),
            await rp(both), await rp({ ...both, depthCompare: "less" }),
            await rp({ format: "stencil8" }), await rp({ format: "stencil8", depthCompare: "equal" }),
            await rp({ ...depth, depthBias: 1 }, { topology: "line-list" }),
            await rp(depth, { stripIndexFormat: "uint32" }), await rp(depth, { topology: "line-strip", stripIndexFormat: "uint16" }),
            await rp(depth, { unclippedDepth: true }),
        ].join(",");
    "#);
    assert_eq!(got, "error,ok,error,error,error,error,ok,ok,error,error,error,ok,error");
}

#[test]
fn render_pipeline_color_and_multisample_state() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const module = device.createShaderModule({ code: `
            @vertex fn vs() -> @builtin(position) vec4f { return vec4f(0.0); }
            @fragment fn fs() -> @location(0) vec4f { return vec4f(1.0); }` });
        const desc = (targets, count, alphaToCoverageEnabled) => ({
            layout: "auto", vertex: { module, entryPoint: "vs" }, fragment: { module, entryPoint: "fs", targets },
            multisample: { count, alphaToCoverageEnabled } });
        const rp = (...args) => check(() => device.createRenderPipeline(desc(...args)));
        const color = { format: "rgba8unorm" };
        const blend = { color: {}, alpha: { operation: "max", dstFactor: "one" } };
        const invalid = [{ ...color, writeMask: 0x80000001 }];
        const vb = attributes => check(() => device.createRenderPipeline({
            ...desc([color]), vertex: { module, buffers: [{ arrayStride: 4, attributes }] } }));
        return [
            await rp([null]), await rp(invalid),
            await rp([{ ...color, blend }]), await rp([{ ...color, blend: { color: { operation: "min" }, alpha: {} } }]),
            await rp([{ format: "r32float", blend }]), await navigator.gpu.requestAdapter()
                .then(a => a.requestDevice({ requiredFeatures: ["float32-blendable"] })).then(async d => {
                    d.pushErrorScope("validation");
                    const module = d.createShaderModule({ code: `@vertex fn vs() -> @builtin(position) vec4f { return vec4f(0.0); }
                        @fragment fn fs() -> @location(0) vec4f { return vec4f(1.0); }` });
                    d.createRenderPipeline({ layout: "auto", vertex: { module },
                        fragment: { module, targets: [{ format: "rgba32float", blend }] } });
                    return await d.popErrorScope() === null;
                }),
            await rp([color], 2), await rp([color], 1, true), await rp([color], 4, true),
            await rp([null, color], 4, true), await rp([{ format: "rg8unorm" }], 4, true),
            await device.createRenderPipelineAsync(desc(invalid)).then(() => "ok", e => e.reason),
            await rp(), await vb(), await vb([{ format: "float32", offset: 0 }]),
        ].join(",");
    "#);
    assert_eq!(got, "error,error,ok,error,error,true,error,error,ok,error,error,validation,throw:TypeError,throw:TypeError,throw:TypeError");
}

#[test]
fn textures_respect_size_limits_and_format_capabilities() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const U = GPUTextureUsage;
        const tx = (d) => check(() => device.createTexture(d));
        const st = (format, access) => check(() => device.createBindGroupLayout({ entries: [
            { binding: 0, visibility: GPUShaderStage.COMPUTE, storageTexture: { format, access } }] }));
        const view = device.createTexture({ size: [4, 4], format: "rgba8unorm", usage: U.TEXTURE_BINDING });
        return [
            await tx({ size: [L.maxTextureDimension2D, 1], format: "rgba8unorm", usage: U.TEXTURE_BINDING }),
            await tx({ size: [L.maxTextureDimension2D + 1, 1], format: "rgba8unorm", usage: U.TEXTURE_BINDING }),
            await tx({ size: [4, 2], dimension: "1d", format: "rgba8unorm", usage: U.TEXTURE_BINDING }),
            await tx({ size: [4, 4, L.maxTextureArrayLayers + 1], format: "rgba8unorm", usage: U.TEXTURE_BINDING }),
            await tx({ size: [4, 4], format: "r8snorm", usage: U.RENDER_ATTACHMENT }),
            await tx({ size: [4, 4], format: "r8unorm", usage: U.STORAGE_BINDING }),
            await tx({ size: [4, 4], format: "rgba8unorm", usage: U.STORAGE_BINDING }),
            await tx({ size: [4, 4], format: "r32uint", sampleCount: 4, usage: U.RENDER_ATTACHMENT }),
            await tx({ size: [4, 4], format: "rgba8unorm", sampleCount: 4, usage: U.TEXTURE_BINDING }),
            await tx({ size: [4, 4], format: "rgba8unorm", sampleCount: 4, usage: U.RENDER_ATTACHMENT }),
            await st("r32float", "read-write"), await st("rgba8unorm", "read-write"),
            await st("r8unorm", "write-only"), await st("rgba8unorm", "write-only"),
            await check(() => view.createView({ swizzle: "rgba" })),
            await check(() => view.createView({ swizzle: "bgra" })),
            await check(() => view.createView({ swizzle: "rgbx" })),
            await check(() => device.createQuerySet({ type: "timestamp", count: 2 })),
        ].join(",");
    "#);
    assert_eq!(got, "ok,error,error,error,error,error,ok,error,error,ok,ok,error,error,ok,ok,error,throw:TypeError,throw:TypeError");
}

#[test]
fn canvas_sizes_past_max_texture_dimension_2d_are_validation_errors() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const over = __makeCanvasContext({ width: L.maxTextureDimension2D + 1, height: 1 });
        const cfg = await check(() => over.configure({ device, format: "bgra8unorm" }));
        const canvas = { width: 4, height: 4 };
        const ctx = __makeCanvasContext(canvas);
        const ok = await check(() => ctx.configure({ device, format: "bgra8unorm" }));
        canvas.height = L.maxTextureDimension2D + 1;
        let tex = null;
        const cur = await check(() => { tex = ctx.getCurrentTexture(); });
        return [cfg, ok, cur, tex instanceof GPUTexture].join(",");
    "#);
    assert_eq!(got, "error,ok,error,true", "configure and getCurrentTexture validate the canvas size");
}

#[test]
fn mapped_at_creation_that_cannot_map_throws_range_error() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const make = (size) => {
            try { device.createBuffer({ size, usage: GPUBufferUsage.COPY_SRC, mappedAtCreation: true }); return "ok"; }
            catch (e) { return e.name; }
        };
        return [make(6), make(2 ** 53 - 8), make(8)].join(",");
    "#);
    assert_eq!(got, "RangeError,RangeError,ok", "a misaligned or unallocatable mapping throws before validation");
}

#[test]
fn map_async_rejects_at_once_only_for_mapped_or_pending_buffers() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        // "early" when the promise was already rejected as the call returned (its catch reaction
        // runs before a microtask queued right after), "deferred" otherwise.
        const probe = async (p) => {
            let caught = false, early = false;
            p.catch(() => { caught = true; });
            Promise.resolve().then(() => { early = caught; });
            try { await p; return "resolved"; } catch (e) { return (early ? "early:" : "deferred:") + e.name; }
        };
        const rb = device.createBuffer({ size: 16, usage: GPUBufferUsage.MAP_READ });
        device.pushErrorScope("validation");
        const p1 = rb.mapAsync(GPUMapMode.WRITE);
        const pending = rb.mapState;
        const r1 = await probe(p1);
        const e1 = await device.popErrorScope();
        await rb.mapAsync(GPUMapMode.READ);
        device.pushErrorScope("validation");
        const r2 = await probe(rb.mapAsync(GPUMapMode.READ));
        const e2 = await device.popErrorScope();
        rb.unmap();
        device.pushErrorScope("validation");
        const bad = device.createBuffer({ size: 16, usage: GPUBufferUsage.MAP_READ | GPUBufferUsage.MAP_WRITE });
        await device.popErrorScope();
        device.pushErrorScope("validation");
        const r3 = await probe(bad.mapAsync(GPUMapMode.READ));
        const e3 = await device.popErrorScope();
        device.pushErrorScope("validation");
        device.createBuffer({ size: 4, usage: 0xffff });
        device.destroy();
        const r4 = await probe(rb.mapAsync(GPUMapMode.READ));
        const e4 = await device.popErrorScope();
        return [pending, r1, e1 !== null, r2, e2 !== null, r3, e3 !== null, r4, e4].join(",");
    "#);
    assert_eq!(got,
        "pending,deferred:OperationError,true,early:OperationError,true,deferred:OperationError,true,deferred:AbortError,",
        "usage and invalid-buffer refusals reject when the mapping would complete; a lost device aborts and reports no error");
}

#[test]
fn uncaptured_errors_reach_listeners_and_the_handler_in_registration_order() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const order = [];
        const a = (e) => { order.push("a"); e.preventDefault(); };
        const b = () => order.push("b");
        const h = (n) => (e) => order.push(e.error instanceof GPUValidationError ? n : n + "?");
        device.addEventListener("uncapturederror", a);
        device.onuncapturederror = h("c");
        device.addEventListener("uncapturederror", b);
        device.addEventListener("uncapturederror", () => order.push("once"), { once: true });
        const raise = async () => { device.createBuffer({ size: 4, usage: 0xffff }); await null; await null; order.push("|"); };
        await raise();
        device.onuncapturederror = h("d");
        await raise();
        device.onuncapturederror = null;
        device.onuncapturederror = h("e");
        await raise();
        const ev = new GPUUncapturedErrorEvent("uncapturederror", { error: new GPUValidationError("m"), cancelable: true });
        const notCanceled = device.dispatchEvent(ev);
        const plain = new GPUUncapturedErrorEvent("uncapturederror", { error: new GPUValidationError("m") });
        const plainNotCanceled = device.dispatchEvent(plain);
        let ctorThrew = false;
        try { new GPUUncapturedErrorEvent("uncapturederror", {}); } catch (e) { ctorThrew = e instanceof TypeError; }
        return [order.join(""), notCanceled, ev.defaultPrevented, plainNotCanceled, plain.defaultPrevented, ctorThrew].join(",");
    "#);
    assert_eq!(got, "acbonce|adb|abe|abeabe,false,true,true,false,true",
        "the handler keeps its slot while set, moves to the end when re-set after null; once listeners run once; \
         a constructed event is cancelable only when its init says so");
}

#[test]
fn compilation_messages_count_utf16_positions_or_report_unknown() {
    let (mut rt, mut host, backend) = mock();
    let messages = r#"
        device.pushErrorScope("validation");
        const m = device.createShaderModule({ code: "/*\u{1F408}\u{1F408}\u{1F408}\u{1F408}\u{1F408}\u{1F408}\u{1F408}*/?\n// tail" });
        const err = await device.popErrorScope();
        const msg = (await m.getCompilationInfo()).messages[0];
        return [err !== null, msg.type, msg.lineNum, msg.linePos, msg.offset, msg.length].join(",");
    "#;
    backend.set_next_wgsl_reflection(Err(GpuError::ShaderCompile("WGSL line 1:33: unexpected character '?'".into())));
    assert_eq!(run(&mut rt, &mut host, messages), "true,error,1,19,18,1", "byte column 33 after seven 4-byte emoji is UTF-16 position 19");
    backend.set_next_wgsl_reflection(Err(GpuError::ShaderCompile("unknown function 'unknown'".into())));
    assert_eq!(run(&mut rt, &mut host, messages), "true,error,0,0,0,0", "an error without a position reports 0:0");
}

#[test]
fn adapter_features_keep_request_order_and_record_getters_can_hide_later_keys() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const a = await navigator.gpu.requestAdapter({featureLevel: "compatibility"});
        const first = "float32-filterable";
        const second = "indirect-first-instance";
        let trace = "";
        const d = await a.requestDevice({
            get label() { trace += "D"; return "device"; },
            defaultQueue: { get label() { trace += "Q"; return "queue"; } },
            requiredFeatures: [{toString() { trace += "F"; return first; }}, second, first],
            requiredLimits: {
                get maxBindGroups() { trace += "L"; delete this.removed; return undefined; },
                get removed() { throw new Error("deleted entry"); },
                get [Symbol("skip")]() { throw new Error("symbol entry"); }
            }
        });
        return [trace, d.label, d.queue.label, ...d.features].join("|");
    "#);
    assert_eq!(got, "DQFL|device|queue|float32-filterable|indirect-first-instance");
}

#[test]
fn request_device_rejects_bad_descriptors_and_a_consumed_adapter() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const a = await navigator.gpu.requestAdapter();
        const settle = async (p) => { try { await p; return "ok"; } catch (e) { return e.name; } };
        let sync = "none";
        try { a.requestDevice({ requiredLimits: { maxBindGroups: -1 } }).catch(() => {}); } catch (e) { sync = e.name; }
        return [
            sync,
            await settle(a.requestDevice({ requiredLimits: { maxBindGroups: -1 } })),
            await settle(a.requestDevice({ requiredFeatures: ["not-a-feature"] })),
            await settle(a.requestDevice()),
            await settle(a.requestDevice()),
            await settle(adapter.requestDevice()),
        ].join(",");
    "#);
    assert_eq!(got, "none,TypeError,TypeError,ok,OperationError,OperationError",
        "descriptor conversion errors reject; rejections leave the adapter usable; a second device is refused");
}

#[test]
fn explicit_layouts_must_match_the_shader_bindings() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const C = GPUShaderStage.COMPUTE;
        const module = device.createShaderModule({ code: `
            @group(0) @binding(0) var<uniform> u: vec4<f32>;
            @group(0) @binding(1) var s: sampler_comparison;
            fn take(x: sampler_comparison) {}
            @compute @workgroup_size(1) fn main() { let v = u; take(s); }` });
        const layout = (entries) => device.createPipelineLayout({ bindGroupLayouts: [device.createBindGroupLayout({ entries })] });
        const make = (entries) => device.createComputePipeline({ layout: layout(entries), compute: { module, entryPoint: "main" } });
        const cmp = { binding: 1, visibility: C, sampler: { type: "comparison" } };
        let reason = "resolved";
        try {
            await device.createComputePipelineAsync({ layout: layout([{ binding: 0, visibility: C, buffer: { type: "read-only-storage" } }, cmp]),
                compute: { module, entryPoint: "main" } });
        } catch (e) { reason = e.reason; }
        return [
            await check(() => make([{ binding: 0, visibility: C, buffer: {} }, cmp])),
            await check(() => make([{ binding: 0, visibility: C, buffer: { type: "storage" } }, cmp])),
            await check(() => make([{ binding: 0, visibility: GPUShaderStage.FRAGMENT, buffer: {} }, cmp])),
            await check(() => make([cmp])),
            await check(() => make([{ binding: 0, visibility: C, buffer: {} }, { binding: 1, visibility: C, sampler: {} }])),
            reason,
        ].join(",");
    "#);
    assert_eq!(got, "ok,error,error,error,error,validation",
        "binding type, stage visibility, presence and sampler comparison mode; async creation rejects");
}

#[test]
fn layout_entries_follow_the_stage_and_multisample_rules_and_samplers_their_filtering() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const S = GPUShaderStage;
        const bgl = (entry) => check(() => device.createBindGroupLayout({ entries: [{ binding: 0, ...entry }] }));
        const nonFiltering = device.createBindGroupLayout({ entries: [{ binding: 0, visibility: S.FRAGMENT, sampler: { type: "non-filtering" } }] });
        const bind = (desc) => check(() => device.createBindGroup({ layout: nonFiltering, entries: [{ binding: 0, resource: device.createSampler(desc) }] }));
        return [
            await bgl({ visibility: 0, buffer: {} }),
            await bgl({ visibility: S.VERTEX, buffer: { type: "storage" } }),
            await bgl({ visibility: S.VERTEX, buffer: { type: "read-only-storage" } }),
            await bgl({ visibility: S.VERTEX, storageTexture: { format: "r32float" } }),
            await bgl({ visibility: S.VERTEX, storageTexture: { format: "r32float", access: "read-only" } }),
            await bgl({ visibility: S.COMPUTE, storageTexture: { format: "r32float", viewDimension: "cube" } }),
            await bgl({ visibility: S.FRAGMENT, texture: { multisampled: true } }),
            await bgl({ visibility: S.FRAGMENT, texture: { multisampled: true, sampleType: "unfilterable-float" } }),
            await bgl({ visibility: S.FRAGMENT, texture: { multisampled: true, sampleType: "uint", viewDimension: "2d-array" } }),
            await bind({}),
            await bind({ magFilter: "linear" }),
        ].join(",");
    "#);
    assert_eq!(got, "ok,error,ok,error,ok,error,error,ok,error,ok,error");
}

#[test]
fn short_copy_buffer_to_buffer_and_feature_gated_formats() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const U = GPUBufferUsage;
        const src = device.createBuffer({ size: 16, usage: U.COPY_SRC });
        const dst = device.createBuffer({ size: 16, usage: U.COPY_DST });
        const small = device.createBuffer({ size: 8, usage: U.COPY_DST });
        const copy = (...args) => check(() => { const e = device.createCommandEncoder(); e.copyBufferToBuffer(...args); e.finish(); });
        const tex = device.createTexture({ size: [4, 4], format: "rgba8unorm", usage: GPUTextureUsage.TEXTURE_BINDING });
        const T = GPUTextureUsage.TEXTURE_BINDING;
        return [
            await copy(src, dst), await copy(src, dst, 8), await copy(src, small), await copy(src, 4, dst, 0),
            await check(() => device.createTexture({ size: [4, 4], format: "bc1-rgba-unorm", usage: T })),
            await check(() => device.createTexture({ size: [4, 4], format: "rgba8unorm", usage: T, viewFormats: ["astc-4x4-unorm"] })),
            await check(() => tex.createView({ format: "depth32float-stencil8" })),
            await check(() => device.createRenderBundleEncoder({ colorFormats: [], depthStencilFormat: "depth32float-stencil8" })),
        ].join(",");
    "#);
    assert_eq!(got, "ok,ok,error,ok,throw:TypeError,throw:TypeError,throw:TypeError,throw:TypeError",
        "copyBufferToBuffer(src, dst, size?) copies from offset 0; formats behind an unrequested feature throw");
}
