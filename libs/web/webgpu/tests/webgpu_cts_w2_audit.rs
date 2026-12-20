#![forbid(unsafe_code)]

//! WebGPU CTS Wave 2 audit behaviours: bounded auto layouts and mappings, texture view ranges
//! and dimensions, the uniform buffer limit, device ownership of every object a command names,
//! what recorded commands and pending errors keep alive through a collection, shader/layout and
//! bind group compatibility, attachment state, ended and locked encoders, canvas configuration,
//! failure classes of device and async calls, event dispatch, and descriptor conversions.

mod cts_w2_harness;

use cts_w2_harness::{mock, run};
use makepad_web_types::GpuError;

#[test]
fn auto_layouts_stop_at_max_bind_groups() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const pipe = (group) => check(() => device.createComputePipeline({ layout: "auto", compute: {
            module: device.createShaderModule({ code: `@group(${group}) @binding(0) var<uniform> u: vec4f;
                @compute @workgroup_size(1) fn main() { let x = u; }` }), entryPoint: "main" } }));
        return [await pipe(L.maxBindGroups - 1), await pipe(L.maxBindGroups), await pipe(4294967295)].join(",");
    "#);
    assert_eq!(got, "ok,error,error", "a group at or past maxBindGroups fails before any group is made");
}

#[test]
fn texture_views_stay_inside_their_texture_and_fit_its_dimension() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const U = GPUTextureUsage;
        const tex = (d) => device.createTexture({ format: "rgba8unorm", usage: U.TEXTURE_BINDING, ...d });
        const arr = tex({ size: [4, 4, 6], mipLevelCount: 2 });
        const rect = tex({ size: [4, 2, 6] });
        const vol = tex({ size: [4, 4, 4], dimension: "3d" });
        const srgb = tex({ size: [4, 4], viewFormats: ["rgba8unorm-srgb"] });
        const depth = device.createTexture({ size: [4, 4], format: "depth32float", usage: U.TEXTURE_BINDING });
        const ms = device.createTexture({ size: [4, 4], format: "rgba8unorm", sampleCount: 4, usage: U.RENDER_ATTACHMENT | U.TEXTURE_BINDING });
        const v = (t, d) => check(() => t.createView(d));
        return [
            await v(arr, { baseMipLevel: 1 }), await v(arr, { baseMipLevel: 2 }), await v(arr, { baseMipLevel: 1, mipLevelCount: 2 }),
            await v(arr, { baseArrayLayer: 5, arrayLayerCount: 2 }), await v(arr, { dimension: "2d", baseArrayLayer: 5 }),
            await v(arr, { dimension: "cube" }), await v(arr, { dimension: "cube", baseArrayLayer: 1 }),
            await v(arr, { dimension: "cube-array", arrayLayerCount: 4 }), await v(rect, { dimension: "cube" }),
            await v(arr, { dimension: "3d" }), await v(vol, { dimension: "2d" }), await v(vol, {}),
            await v(depth, { aspect: "stencil-only" }), await v(depth, { aspect: "depth-only" }),
            await v(ms, {}), await v(ms, { dimension: "2d-array" }),
            await v(arr, { format: "rgba8unorm-srgb" }), await v(srgb, { format: "rgba8unorm-srgb" }),
            await check(() => tex({ size: [4, 4], viewFormats: ["bgra8unorm"] })),
            await check(() => device.createTexture({ size: [4, 4, 2], format: "rgba8unorm", sampleCount: 4, usage: U.RENDER_ATTACHMENT })),
        ].join(",");
    "#);
    assert_eq!(got, "ok,error,error,error,ok,ok,error,error,error,error,error,ok,error,ok,ok,error,error,ok,error,error",
        "mip and layer ranges, cube shapes, dimension per texture dimension, aspects, view formats, multisampled 2D");
}

#[test]
fn invalid_buffers_still_map_and_huge_mappings_throw() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        device.pushErrorScope("validation");
        const bad = device.createBuffer({ size: 16, usage: 0, mappedAtCreation: true });
        const err = await device.popErrorScope();
        const mapped = bad.getMappedRange().byteLength;
        bad.unmap();
        let huge = "ok";
        try { device.createBuffer({ size: 2 ** 40, usage: GPUBufferUsage.COPY_SRC, mappedAtCreation: true }); } catch (e) { huge = e.name; }
        return [err !== null, mapped, huge].join(",");
    "#);
    assert_eq!(got, "true,16,RangeError", "an invalid buffer maps at creation; a mapping past the heap budget throws");
}

#[test]
fn uniform_buffers_per_stage_and_required_limit_conversion() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const fresh = async (lim) => {
            try { await (await navigator.gpu.requestAdapter()).requestDevice({ requiredLimits: lim }); return "ok"; } catch (e) { return e.name; }
        };
        const ubo = (n) => check(() => device.createBindGroupLayout({ entries: Array.from({ length: n },
            (_, i) => ({ binding: i, visibility: GPUShaderStage.FRAGMENT, buffer: {} })) }));
        return [
            L.maxUniformBuffersPerShaderStage, adapter.limits.maxUniformBuffersPerShaderStage, await ubo(12), await ubo(13),
            await fresh({ maxUniformBuffersPerShaderStage: 13 }),
            await fresh({ minUniformBufferOffsetAlignment: 2 ** 31 }), await fresh({ minUniformBufferOffsetAlignment: 2 ** 32 }),
            await fresh(5), await fresh(Object.defineProperty({}, "maxBindGroups", { value: 1e9, enumerable: false })),
        ].join(",");
    "#);
    assert_eq!(got, "12,12,ok,error,OperationError,ok,OperationError,TypeError,ok",
        "twelve uniform buffers per stage; an alignment past 2^31, or a primitive requiredLimits, rejects; \
         non-enumerable keys are not read");
}

#[test]
fn commands_naming_another_devices_objects_are_validation_errors() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const other = await (await navigator.gpu.requestAdapter()).requestDevice();
        const B = GPUBufferUsage, T = GPUTextureUsage;
        const code = `@vertex fn vs() -> @builtin(position) vec4f { return vec4f(0.0); }
                      @fragment fn fs() -> @location(0) vec4f { return vec4f(1.0); }`;
        const rpipe = (d) => { const module = d.createShaderModule({ code }); return d.createRenderPipeline({ layout: "auto",
            vertex: { module, entryPoint: "vs" }, fragment: { module, entryPoint: "fs", targets: [{ format: "rgba8unorm" }] } }); };
        const bundle = (d) => d.createRenderBundleEncoder({ colorFormats: ["rgba8unorm"] }).finish();
        const target = device.createTexture({ size: [4, 4], format: "rgba8unorm", usage: T.RENDER_ATTACHMENT }).createView();
        const inPass = (f) => check(() => {
            const enc = device.createCommandEncoder();
            const pass = enc.beginRenderPass({ colorAttachments: [{ view: target, loadOp: "clear", storeOp: "store" }] });
            f(pass);
            pass.end();
            enc.finish();
        });
        const copy = (f) => check(() => { const enc = device.createCommandEncoder(); f(enc); enc.finish(); });
        const otherBgl = other.createBindGroupLayout({ entries: [] });
        const otherBg = other.createBindGroup({ layout: otherBgl, entries: [] });
        const src = device.createBuffer({ size: 16, usage: B.COPY_SRC | B.COPY_DST });
        const dst = device.createBuffer({ size: 16, usage: B.COPY_DST });
        const far = other.createBuffer({ size: 16, usage: B.COPY_DST });
        const tex = device.createTexture({ size: [4, 4, 2], mipLevelCount: 2, format: "rgba8unorm", usage: T.COPY_SRC | T.COPY_DST });
        const t2t = (a, b, size) => copy((e) => e.copyTextureToTexture(a, b, size));
        return [
            await check(() => device.createPipelineLayout({ bindGroupLayouts: [otherBgl] })),
            await copy((e) => e.copyBufferToBuffer(src, 0, dst, 0, 16)), await copy((e) => e.copyBufferToBuffer(src, 0, far, 0, 16)),
            await copy((e) => e.copyBufferToBuffer(src, 0, src, 8, 4)), await copy((e) => e.clearBuffer(far)),
            await t2t({ texture: tex }, { texture: tex, origin: [0, 0, 1] }, [4, 4, 1]),
            await t2t({ texture: tex }, { texture: tex, origin: [2, 0, 0] }, [2, 2, 1]),
            await t2t({ texture: tex }, { texture: tex, mipLevel: 1 }, [2, 2, 1]),
            await inPass((p) => p.setBindGroup(0, otherBg)), await inPass((p) => p.setPipeline(rpipe(other))),
            await inPass((p) => p.executeBundles([bundle(other)])), await inPass((p) => p.executeBundles([bundle(device)])),
            await check(() => { const e = device.createRenderBundleEncoder({ colorFormats: ["rgba8unorm"] }); e.setPipeline(rpipe(other)); e.finish(); }),
            await check(() => device.queue.submit([other.createCommandEncoder().finish()])),
        ].join(",");
    "#);
    assert_eq!(got, "error,ok,error,error,error,ok,error,ok,error,error,error,ok,error,error",
        "layouts, copies, clears, pass and bundle commands and submits take only their device's objects; \
         a copy within one texture must not overlap");
}

#[test]
fn recorded_commands_and_pending_errors_survive_collection() {
    let (mut rt, mut host, _) = mock();
    rt.set_stress_gc(true);
    let got = run(&mut rt, &mut host, r#"
        const B = GPUBufferUsage;
        const dst = device.createBuffer({ size: 16, usage: B.MAP_READ | B.COPY_DST });
        // Only the command buffer keeps its source buffer, encoder and pass alive.
        const cb = (() => {
            const src = device.createBuffer({ size: 16, usage: B.COPY_SRC, mappedAtCreation: true });
            new Uint32Array(src.getMappedRange()).set([1, 2, 3, 4]);
            src.unmap();
            const enc = device.createCommandEncoder();
            enc.beginComputePass().end();
            enc.copyBufferToBuffer(src, 0, dst, 0, 16);
            return enc.finish();
        })();
        const seen = [];
        device.onuncapturederror = (e) => seen.push(e.error instanceof GPUValidationError && e.error.message.length > 0 ? "v" : "?");
        for (let i = 0; i < 3; i++) device.createBuffer({ size: 4, usage: 0xffff });
        // A device no script holds still delivers the errors it has pending.
        let orphan = "none";
        await (async () => {
            const d = await (await navigator.gpu.requestAdapter()).requestDevice();
            d.onuncapturederror = (e) => { orphan = e.error instanceof GPUValidationError; };
            d.createBuffer({ size: 4, usage: 0xffff });
        })();
        for (let i = 0; i < 4; i++) await null;
        device.pushErrorScope("validation");
        device.queue.submit([cb]);
        const submitErr = await device.popErrorScope();
        await dst.mapAsync(GPUMapMode.READ);
        const data = Array.from(new Uint32Array(dst.getMappedRange())).join("");
        return [data, submitErr === null, seen.join(""), orphan].join(",");
    "#);
    assert_eq!(got, "1234,true,vvv,true", "collections at every safepoint free nothing a command or pending error uses");
}

#[test]
fn explicit_layouts_match_texture_and_storage_texture_bindings() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const C = GPUShaderStage.COMPUTE;
        const module = device.createShaderModule({ code: `
            @group(0) @binding(0) var t: texture_2d<f32>;
            @group(0) @binding(1) var st: texture_storage_2d<r32float, write>;
            @group(0) @binding(2) var tm: texture_multisampled_2d<f32>;
            @compute @workgroup_size(1) fn main() {
                textureStore(st, vec2i(0), textureLoad(t, vec2i(0), 0) + textureLoad(tm, vec2i(0), 0));
            }` });
        const base = [
            { binding: 0, visibility: C, texture: {} },
            { binding: 1, visibility: C, storageTexture: { format: "r32float" } },
            { binding: 2, visibility: C, texture: { sampleType: "unfilterable-float", multisampled: true } },
        ];
        const make = (patch) => check(() => device.createComputePipeline({
            layout: device.createPipelineLayout({ bindGroupLayouts: [device.createBindGroupLayout({
                entries: base.map((e) => patch[e.binding] ? { ...e, ...patch[e.binding] } : e) })] }),
            compute: { module, entryPoint: "main" } }));
        return [
            await make({}), await make({ 0: { texture: { sampleType: "uint" } } }), await make({ 0: { texture: { viewDimension: "2d-array" } } }),
            await make({ 1: { storageTexture: { format: "rgba8unorm" } } }),
            await make({ 1: { storageTexture: { format: "r32float", access: "read-write" } } }),
            await make({ 1: { storageTexture: { format: "r32float", access: "read-only" } } }),
            await make({ 2: { texture: { sampleType: "unfilterable-float" } } }),
            await make({ 0: { texture: undefined, externalTexture: {} } }),
        ].join(",");
    "#);
    assert_eq!(got, "ok,error,error,error,ok,error,error,error",
        "sample type, view dimension, multisampling, storage format and access (read-write takes a write-only use), \
         and no external texture for a sampled one");
}

#[test]
fn bind_group_resources_match_their_layout_entries() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const C = GPUShaderStage.COMPUTE, T = GPUTextureUsage;
        const view = (format, usage, mipLevelCount = 1) => device.createTexture({ size: [4, 4], format, usage, mipLevelCount }).createView();
        const bg = (entry, resource) => check(() => device.createBindGroup({
            layout: device.createBindGroupLayout({ entries: [{ binding: 0, visibility: C, ...entry }] }),
            entries: [{ binding: 0, resource }] }));
        const storageDev = await (await navigator.gpu.requestAdapter()).requestDevice({ requiredFeatures: ["bgra8unorm-storage"] });
        const bgra = async (access) => {
            storageDev.pushErrorScope("validation");
            storageDev.createBindGroupLayout({ entries: [{ binding: 0, visibility: C, storageTexture: { format: "bgra8unorm", access } }] });
            return (await storageDev.popErrorScope()) ? "error" : "ok";
        };
        return [
            await bg({ texture: { sampleType: "uint" } }, view("rgba8unorm", T.TEXTURE_BINDING)),
            await bg({ texture: {} }, view("r32float", T.TEXTURE_BINDING)),
            await bg({ texture: { sampleType: "unfilterable-float" } }, view("r32float", T.TEXTURE_BINDING)),
            await bg({ texture: { sampleType: "depth" } }, view("depth32float", T.TEXTURE_BINDING)),
            await bg({ storageTexture: { format: "rgba8unorm" } }, view("rgba8unorm", T.STORAGE_BINDING, 2)),
            await bg({ storageTexture: { format: "rgba8unorm" } }, view("rgba8unorm", T.STORAGE_BINDING)),
            await bgra("write-only"), await bgra("read-only"), await bgra("read-write"),
        ].join(",");
    "#);
    assert_eq!(got, "error,error,ok,ok,error,ok,ok,error,error",
        "a view binds as its format's sample types; a storage view has one mip; bgra8unorm storage is write-only");
}

#[test]
fn pipelines_and_bundles_run_only_in_passes_of_their_attachment_state() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const T = GPUTextureUsage;
        const shader = (location) => device.createShaderModule({ code: `
            @vertex fn vs() -> @builtin(position) vec4f { return vec4f(0.0); }
            @fragment fn fs() -> @location(${location}) vec4f { return vec4f(1.0); }` });
        const pipe = (location, targets, buffers = []) => {
            const module = shader(location);
            return device.createRenderPipeline({ layout: "auto",
                vertex: { module, entryPoint: "vs", buffers }, fragment: { module, entryPoint: "fs", targets } });
        };
        const view = (format) => device.createTexture({ size: [4, 4], format, usage: T.RENDER_ATTACHMENT }).createView();
        const color = (format) => ({ view: view(format), loadOp: "clear", storeOp: "store" });
        const pass = (colorAttachments, f, depthStencilAttachment, maxDrawCount) => check(() => {
            const enc = device.createCommandEncoder();
            const p = enc.beginRenderPass({ colorAttachments, depthStencilAttachment, maxDrawCount });
            f(p);
            p.end();
            enc.finish();
        });
        const sparse = pipe(1, [null, { format: "rgba8unorm" }]);
        const dense = pipe(0, [{ format: "rgba8unorm" }]);
        const bundle = (desc) => device.createRenderBundleEncoder({ colorFormats: ["rgba8unorm"], ...desc }).finish();
        const rw = { view: view("depth24plus"), depthLoadOp: "load", depthStoreOp: "store" };
        const ro = { view: view("depth24plus"), depthReadOnly: true };
        const exec = (desc, depth) => pass([color("rgba8unorm")], (p) => p.executeBundles([bundle(desc)]), depth);
        const vb = (buffers) => check(() => pipe(0, [{ format: "rgba8unorm" }], buffers));
        const draw = (e) => { e.setPipeline(dense); e.draw(3); };
        const drawn = device.createRenderBundleEncoder({ colorFormats: ["rgba8unorm"] });
        draw(drawn);
        const bundles = [drawn.finish()];
        const draws = (max) => pass([color("rgba8unorm")], (p) => { draw(p); p.executeBundles(bundles); }, undefined, max);
        const args = device.createBuffer({ size: 16, usage: GPUBufferUsage.INDIRECT });
        const mixed = (max) => pass([color("rgba8unorm")], (p) => {
            p.setPipeline(dense);
            p.drawIndirect(args, 0);
            p.executeBundles([bundles[0], bundles[0]]);
        }, undefined, max);
        const attr = (format, offset, shaderLocation = 0) => ({ format, offset, shaderLocation });
        return [
            await pass([null, color("rgba8unorm")], (p) => p.setPipeline(sparse)), await pass([color("rgba8unorm")], (p) => p.setPipeline(sparse)),
            await pass([color("rgba8unorm")], (p) => p.setPipeline(dense)), await pass([color("bgra8unorm")], (p) => p.setPipeline(dense)),
            await exec({}), await exec({ depthStencilFormat: "depth24plus" }), await exec({ depthStencilFormat: "depth24plus" }, rw),
            await exec({ depthStencilFormat: "depth24plus" }, ro), await exec({ depthStencilFormat: "depth24plus", depthReadOnly: true }, ro),
            await check(() => pipe(0, [{ format: "depth24plus" }])), await check(() => device.createRenderBundleEncoder({ colorFormats: [] })),
            await vb([{ arrayStride: 6, attributes: [] }]), await vb([{ arrayStride: 8, attributes: [attr("float32", 2)] }]),
            await vb([{ arrayStride: 16, attributes: [attr("float32x4", 8)] }]),
            await vb([{ arrayStride: 16, attributes: [attr("float32", 0), attr("float32", 4)] }]),
            await vb([{ arrayStride: 0, attributes: [attr("float32", L.maxVertexBufferArrayStride - 4)] }]),
            await vb([{ arrayStride: 16, attributes: [attr("unorm8x2", 2)] }]),
            await draws(undefined), await draws(2), await draws(1),
            await mixed(3), await mixed(2),
        ].join(",");
    "#);
    assert_eq!(got, "ok,error,ok,error,ok,error,ok,error,ok,error,error,error,error,error,error,ok,ok,ok,ok,error,ok,error",
        "sparse color slots, formats, depth and read-only state must match; color targets are color formats; \
         vertex strides, attribute alignment, extent and locations; maxDrawCount counts a bundle's draws");
}

#[test]
fn dispatch_checks_nonempty_groups_after_rebinding_or_switching_pipelines() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const module = device.createShaderModule({ code: `
            @group(1) @binding(0) var<uniform> u: vec4f;
            @compute @workgroup_size(1) fn main() { let x = u; }` });
        const make = layout => device.createComputePipeline({ layout, compute: { module, entryPoint: "main" } });
        const bgl = visibility => device.createBindGroupLayout({ entries: [{ binding: 0, visibility, buffer: {} }] });
        const C = GPUShaderStage.COMPUTE;
        const explicit = make(device.createPipelineLayout({ bindGroupLayouts: [null, bgl(C)] }));
        const auto = make("auto"), other = make("auto");
        const buffer = device.createBuffer({ size: 256, usage: GPUBufferUsage.UNIFORM | GPUBufferUsage.INDIRECT });
        const group = layout => device.createBindGroup({ layout, entries: [{ binding: 0, resource: { buffer } }] });
        const good = group(bgl(C)), mismatch = group(bgl(C | GPUShaderStage.FRAGMENT));
        const automatic = auto.getBindGroupLayout(1);
        const run = async (pipeline, bg, command) => {
            const e = device.createCommandEncoder();
            const p = e.beginComputePass();
            p.setBindGroup(1, bg);
            p.setPipeline(pipeline);
            command(p);
            p.end();
            return await check(() => e.finish());
        };
        const dispatch = p => p.dispatchWorkgroups(0);
        return [
            await run(explicit, mismatch, () => {}), await run(explicit, good, dispatch),
            await run(explicit, null, dispatch), await run(explicit, mismatch, p => p.dispatchWorkgroupsIndirect(buffer, 0)),
            await run(explicit, good, p => { dispatch(p); p.setBindGroup(1, null); dispatch(p); }),
            await run(explicit, mismatch, p => { p.setBindGroup(1, good); dispatch(p); }),
            await run(auto, group(automatic), dispatch),
            await run(auto, group(automatic), p => { dispatch(p); p.setPipeline(other); dispatch(p); }),
            await check(() => device.createPipelineLayout({ bindGroupLayouts: [automatic] })),
        ].join(",");
    "#);
    assert_eq!(got, "ok,ok,error,error,error,ok,ok,error,error");
}

#[test]
fn render_passes_and_bundles_compare_group_layouts_by_binding_number() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const module = device.createShaderModule({ code: `
            @vertex fn vs() -> @builtin(position) vec4f { return vec4f(0.0); }
            @fragment fn fs() -> @location(0) vec4f { return vec4f(1.0); }` });
        const layout = slots => device.createBindGroupLayout({ entries: slots.map(binding =>
            ({ binding, visibility: GPUShaderStage.FRAGMENT, sampler: {} })) });
        const pipeline = device.createRenderPipeline({
            layout: device.createPipelineLayout({ bindGroupLayouts: [layout([2, 0])] }),
            vertex: { module, entryPoint: "vs" }, fragment: { module, entryPoint: "fs", targets: [{ format: "rgba8unorm" }] },
        });
        const sampler = device.createSampler();
        const group = slots => device.createBindGroup({ layout: layout(slots), entries: slots.map(binding => ({ binding, resource: sampler })) });
        const view = device.createTexture({ size: [2, 2], format: "rgba8unorm", usage: GPUTextureUsage.RENDER_ATTACHMENT }).createView();
        const out = [];
        for (const bundle of [false, true]) {
            for (const bg of [group([0, 2]), group([0, 1]), null]) {
                const e = bundle ? device.createRenderBundleEncoder({ colorFormats: ["rgba8unorm"] }) : device.createCommandEncoder();
                const p = bundle ? e : e.beginRenderPass({ colorAttachments: [{ view, loadOp: "load", storeOp: "store" }] });
                p.setPipeline(pipeline);
                p.setBindGroup(0, bg);
                p.draw(0);
                if (!bundle) p.end();
                out.push(await check(() => e.finish()));
            }
        }
        return out.join(",");
    "#);
    assert_eq!(got, "ok,error,error,ok,error,error");
}

#[test]
fn debug_groups_balance_per_encoder_and_report_at_finish() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const view = device.createTexture({ size: [2, 2], format: "rgba8unorm", usage: GPUTextureUsage.RENDER_ATTACHMENT }).createView();
        const result = [];
        for (const kind of ["command", "compute", "render", "bundle"]) {
            for (const mode of ["balanced", "underflow", "open"]) {
                const e = kind === "bundle" ? device.createRenderBundleEncoder({ colorFormats: ["rgba8unorm"] }) : device.createCommandEncoder();
                const p = kind === "compute" ? e.beginComputePass() :
                    kind === "render" ? e.beginRenderPass({ colorAttachments: [{ view, loadOp: "load", storeOp: "store" }] }) : e;
                const record = await check(() => {
                    if (mode === "underflow") p.popDebugGroup();
                    p.pushDebugGroup("");
                    p.pushDebugGroup("a\0b");
                    p.insertDebugMarker("marker");
                    p.popDebugGroup();
                    if (mode !== "open") p.popDebugGroup();
                    if (p !== e) p.end();
                });
                result.push(record + "/" + await check(() => e.finish()));
            }
        }
        const enc = device.createCommandEncoder();
        enc.pushDebugGroup("outer");
        const pass = enc.beginComputePass();
        pass.popDebugGroup();
        pass.end();
        result.push(await check(() => enc.finish()), await check(() => pass.insertDebugMarker("ended")));
        const locked = device.createCommandEncoder();
        const cp = locked.beginComputePass();
        locked.insertDebugMarker("locked");
        cp.end();
        result.push(await check(() => locked.finish()), await check(() => locked.pushDebugGroup("finished")));
        return result.join(",");
    "#);
    assert_eq!(got, format!("{}error,error,error,error", "ok/ok,ok/error,ok/error,".repeat(4)));
}

#[test]
fn viewport_uses_device_bounds_and_scissor_uses_attachment_mip_size() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const view = device.createTexture({ size: [8, 4], mipLevelCount: 2, format: "rgba8unorm",
            usage: GPUTextureUsage.RENDER_ATTACHMENT }).createView({ baseMipLevel: 1 });
        const test = async (record) => {
            const e = device.createCommandEncoder();
            const p = e.beginRenderPass({ colorAttachments: [{ view, loadOp: "load", storeOp: "store" }] });
            const call = await check(() => record(p));
            p.end();
            return call + "/" + await check(() => e.finish());
        };
        const m = L.maxTextureDimension2D;
        const viewport = (...args) => test(p => p.setViewport(...args));
        const scissor = (...args) => test(p => p.setScissorRect(...args));
        return [
            await viewport(-2*m, m-1, m, m, 0.5, 0.5), await viewport(0, 0, 0, 0, 0, 1),
            await viewport(0, 0, -1, 0, 0, 1), await viewport(0, 0, 0, m+1, 0, 1),
            await viewport(-2*m-1, 0, 1, 1, 0, 1), await viewport(0, m, m, m, 0, 1),
            await viewport(0, 0, 1, 1, 0.6, 0.5), await viewport(0, 0, 1, 1, 0, 2),
            await viewport(NaN, 0, 1, 1, 0, 1), await viewport(0, 0, 1e100, 1, 0, 1),
            await scissor(0, 0, 4, 2), await scissor(4, 2, 0, 0),
            await scissor(1, 0, 4, 2), await scissor(0, 0, 4, 3),
            await scissor(4294967295, 0, 2, 1), await scissor(0, -1, 1, 1),
        ].join(",");
    "#);
    assert_eq!(got, "ok/ok,ok/ok,ok/error,ok/error,ok/error,ok/error,ok/error,ok/error,throw:TypeError/ok,throw:TypeError/ok,\
        ok/ok,ok/ok,ok/error,ok/error,ok/error,throw:TypeError/ok");
}

#[test]
fn ended_and_finished_encoders_and_passes_without_pipelines() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const B = GPUBufferUsage;
        const buf = device.createBuffer({ size: 16, usage: B.COPY_DST });
        const qs = device.createQuerySet({ type: "occlusion", count: 2 });
        const qbuf = device.createBuffer({ size: 256, usage: B.QUERY_RESOLVE });
        const module = device.createShaderModule({ code: "@compute @workgroup_size(1) fn main() {}" });
        const cpipe = device.createComputePipeline({ layout: "auto", compute: { module, entryPoint: "main" } });
        const e1 = device.createCommandEncoder();
        const p1 = e1.beginComputePass();
        p1.end();
        const out = [await check(() => p1.setPipeline(cpipe)), await check(() => e1.clearBuffer(buf)), await check(() => e1.finish())];
        const e2 = device.createCommandEncoder();
        const p2 = e2.beginComputePass();
        out.push(await check(() => p2.dispatchWorkgroups(1)), await check(() => { p2.end(); e2.finish(); }));
        const e3 = device.createCommandEncoder();
        e3.finish();
        let p3;
        out.push(await check(() => { p3 = e3.beginComputePass(); }), await check(() => p3.end()));
        const e4 = device.createCommandEncoder();
        const p4 = e4.beginComputePass();
        out.push(await check(() => e4.resolveQuerySet(qs, 0, 2, qbuf, 0)));
        p4.end();
        out.push(await check(() => e4.finish()), await check(() => e4.resolveQuerySet(qs, 0, 2, qbuf, 0)));
        return out.join(",");
    "#);
    assert_eq!(got, "error,ok,ok,ok,error,error,error,ok,error,error",
        "an ended pass errors at once and unlocks its encoder; a dispatch needs a pipeline; a pass of a finished \
         encoder is born ended; resolveQuerySet waits on a locked encoder and errors at once on a finished one");
}

#[test]
fn canvas_configuration_errors_keep_the_configuration_and_recover() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const canvas = { width: 0, height: 4 };
        const ctx = __makeCanvasContext(canvas);
        const zero = await check(() => ctx.configure({ device, format: "rgba8unorm", viewFormats: ["rgba8unorm-srgb"] }));
        const conf = ctx.getConfiguration();
        let tex;
        const zeroTex = await check(() => { tex = ctx.getCurrentTexture(); });
        const zeroWidth = tex.width;
        const zeroView = await check(() => tex.createView());
        canvas.width = 4;
        const fixed = await check(() => { ctx.getCurrentTexture().createView({ format: "rgba8unorm-srgb" }); });
        const mismatched = await check(() => ctx.configure({ device, format: "rgba8unorm", viewFormats: ["bgra8unorm"] }));
        const mismatchedTex = await check(() => ctx.getCurrentTexture());
        let format = "none";
        try { ctx.configure({ device, format: "r8unorm" }); } catch (e) { format = e.name; }
        return [zero, conf.viewFormats.join("+"), conf.toneMapping.mode, zeroTex, zeroWidth, zeroView, fixed,
            mismatched, mismatchedTex, format, ctx.getConfiguration().viewFormats.join("+")].join(",");
    "#);
    assert_eq!(got, "error,rgba8unorm-srgb,standard,error,0,error,ok,error,error,TypeError,bgra8unorm",
        "a zero-size or view-format error reports at configure and getCurrentTexture yet keeps the configuration; \
         a fixed size recovers; only canvas formats configure");
}

#[test]
fn async_calls_reject_bad_arguments_and_lost_devices_still_make_pipelines() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const module = device.createShaderModule({ code: "@compute @workgroup_size(1) fn main() {}" });
        const buf = device.createBuffer({ size: 16, usage: GPUBufferUsage.MAP_READ });
        const settle = async (p) => { try { await p; return "ok"; } catch (e) { return e.name; } };
        let sync = "none", badMode, badReceiver;
        try { badMode = buf.mapAsync("x"); badReceiver = GPUBuffer.prototype.mapAsync.call({}, 1); } catch (e) { sync = e.name; }
        const modeErr = await settle(badMode), receiverErr = await settle(badReceiver);
        device.destroy();
        await device.lost;
        const lost = await device.createComputePipelineAsync({ layout: "auto", compute: { module, entryPoint: "main" } });
        return [sync, modeErr, receiverErr, lost instanceof GPUComputePipeline].join(",");
    "#);
    assert_eq!(got, "none,TypeError,TypeError,true",
        "mapAsync conversion and receiver errors reject; a lost device resolves async pipelines");
}

#[test]
fn event_dispatch_follows_listener_changes_nesting_and_init() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const order = [];
        const ev = (type, init = {}) => new GPUUncapturedErrorEvent(type, { error: new GPUValidationError("m"), ...init });
        // A listener removed during a dispatch does not run; one added during it waits for the next.
        const b = () => order.push("b");
        let first = true;
        device.addEventListener("x", () => {
            order.push("a");
            if (first) { first = false; device.removeEventListener("x", b); device.addEventListener("x", b); }
        });
        device.addEventListener("x", b);
        const obj = { handleEvent(e) { order.push(this === obj && e.currentTarget === device ? "o" : "o?"); } };
        device.addEventListener("x", obj);
        device.addEventListener("x", obj, true);
        device.removeEventListener("x", obj, { capture: true });
        device.dispatchEvent(ev("x"));
        order.push("|");
        device.dispatchEvent(ev("x"));
        order.push("|");
        // A handler replaced before its turn runs its new callback.
        device.addEventListener("uncapturederror", () => { order.push("p"); device.onuncapturederror = () => order.push("h2"); }, { once: true });
        device.onuncapturederror = () => order.push("h1");
        device.dispatchEvent(ev("uncapturederror"));
        // A nested dispatch keeps the outer event's stop flag; an event in flight cannot be redispatched.
        const outer = ev("y"), inner = ev("y");
        let redispatch = "none";
        device.addEventListener("y", (e) => {
            if (e !== outer) { order.push("i1"); return; }
            order.push("o1");
            try { device.dispatchEvent(outer); } catch (x) { redispatch = x.name; }
            device.dispatchEvent(inner);
            e.stopImmediatePropagation();
        });
        device.addEventListener("y", (e) => order.push(e === outer ? "o2" : "i2"));
        device.dispatchEvent(outer);
        const plain = ev("z"), init = ev("z", { bubbles: true, cancelable: true });
        let notEvent = "none";
        try { device.dispatchEvent({ type: "z" }); } catch (e) { notEvent = e.name; }
        return [order.join(""), redispatch, plain.bubbles, plain.cancelable, init.bubbles, init.cancelable, plain.isTrusted, notEvent].join(",");
    "#);
    assert_eq!(got, "ao|aob|ph2o1i1i2,InvalidStateError,false,false,true,true,false,TypeError");
}

#[test]
fn descriptor_members_are_required_and_range_checked() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const t = (f) => { try { f(); return "ok"; } catch (e) { return e.name; } };
        const C = GPUShaderStage.COMPUTE;
        return [
            t(() => device.createBindGroupLayout({ entries: [{ visibility: C, buffer: {} }] })),
            t(() => device.createBindGroupLayout({ entries: [{ binding: 0, buffer: {} }] })),
            t(() => device.createQuerySet({ type: "occlusion" })),
            t(() => device.createBuffer({ size: 4, usage: -1 })), t(() => device.createBuffer({ size: 4, usage: 2 ** 32 })),
            t(() => device.createTexture({ size: [4, 4], format: "rgba8unorm", usage: GPUTextureUsage.TEXTURE_BINDING, mipLevelCount: 2 ** 32 })),
            device.createCommandEncoder().copyBufferToBuffer.length,
        ].join(",");
    "#);
    assert_eq!(got, "TypeError,TypeError,TypeError,TypeError,TypeError,TypeError,2");
}

#[test]
fn compilation_message_positions_stay_on_their_line() {
    let (mut rt, mut host, backend) = mock();
    let message = r#"
        device.pushErrorScope("validation");
        const m = device.createShaderModule({ code: "ab\r\ncd" });
        await device.popErrorScope();
        const msg = (await m.getCompilationInfo()).messages[0];
        return [msg.lineNum, msg.linePos, msg.offset, msg.length].join(",");
    "#;
    for (at, want) in [("1:40", "1,3,2,1"), ("2:1", "2,1,4,1"), ("3:1", "0,0,0,0"), ("1:18446744073709551615", "1,3,2,1")] {
        backend.set_next_wgsl_reflection(Err(GpuError::ShaderCompile(format!("WGSL line {at}: unexpected token"))));
        assert_eq!(run(&mut rt, &mut host, message), want, "a column past its line (before `\\r\\n`) clamps; a missing line is 0:0 ({at})");
    }
}
