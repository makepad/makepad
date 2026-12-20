#![forbid(unsafe_code)]

//! WebGPU CTS Wave 3 behaviours: sampler descriptor validation and invalid samplers in bind
//! groups, the storage texture formats of auto layouts, eight colour attachments, and bind group
//! resources (textures as their default views, destroyed resources, external texture views), the
//! workgroup storage limit at compute pipeline creation, `enable f16` needing `shader-f16`,
//! transient attachments, occlusion queries, `[EnforceRange]` pass arguments, frozen compilation
//! messages, and canvas configurations.

mod cts_w2_harness;

use cts_w2_harness::{mock, run};
use makepad_web_types::{
    GpuBindGroupLayoutEntry, GpuBindingType, GpuCommand, GpuRenderPassCmd, GpuShaderStage, GpuTextureSampleType, GpuTextureViewDimension,
    WgslEntryPointInfo, WgslModuleReflection,
};

#[test]
fn bind_group_reuse_applies_sorted_dynamic_offsets_per_group() {
    use makepad_web_types::{GpuComputePassCmd, GpuResourceBinding};

    let (mut rt, mut host, backend) = mock();
    let result = run(&mut rt, &mut host, r#"
        const visibility = GPUShaderStage.COMPUTE;
        const layout = device.createBindGroupLayout({ entries: [
            { binding: 7, visibility, buffer: { hasDynamicOffset: true } },
            { binding: 4, visibility, sampler: {} },
            { binding: 1, visibility, buffer: { hasDynamicOffset: true } },
        ] });
        const buffer = device.createBuffer({ size: 1024, usage: GPUBufferUsage.UNIFORM });
        const group = device.createBindGroup({ layout, entries: [
            { binding: 7, resource: { buffer, size: 16 } },
            { binding: 4, resource: device.createSampler() },
            { binding: 1, resource: { buffer, size: 16 } },
        ] });
        const pipeline = device.createComputePipeline({
            layout: device.createPipelineLayout({ bindGroupLayouts: [layout, layout] }),
            compute: { module: device.createShaderModule({ code: "@compute @workgroup_size(1) fn main() {}" }) }
        });
        return await check(() => {
            const encoder = device.createCommandEncoder();
            const pass = encoder.beginComputePass();
            pass.setPipeline(pipeline);
            pass.setBindGroup(0, group, [0, 256]);
            pass.setBindGroup(1, group, [512, 768]);
            pass.dispatchWorkgroups(1);
            pass.end();
            device.queue.submit([encoder.finish()]);
        });
    "#);
    assert_eq!(result, "ok");
    let record = backend.snapshot_record();
    let GpuCommand::ComputePass { commands, .. } = &record.submitted_commands[0] else { panic!("compute pass") };
    let GpuComputePassCmd::SetBindings(bindings) = &commands[1] else { panic!("bindings") };
    assert_eq!(bindings.len(), 6);
    for (group, bindings) in bindings.chunks_exact(3).enumerate() {
        let group = group as u32;
        let base = u64::from(group) * 512;
        assert!(matches!(bindings[0], GpuResourceBinding::UniformBuffer { group: g, binding: 1, offset, .. } if g == group && offset == base));
        assert!(matches!(bindings[1], GpuResourceBinding::Sampler { group: g, binding: 4, .. } if g == group));
        assert!(matches!(bindings[2], GpuResourceBinding::UniformBuffer { group: g, binding: 7, offset, .. } if g == group && offset == base + 256));
    }
}

#[test]
fn descriptor_enums_preserve_getter_order_and_first_exception() {
    let (mut rt, mut host, _) = mock();
    let result = run(&mut rt, &mut host, r#"
        let trace = "";
        function failure(make) {
            try { make(); } catch (e) { return e.name + " " + e.message; }
            return "no error";
        }
        const sampler = failure(() => device.createSampler({
            get addressModeU() { trace += "U"; return undefined; },
            get addressModeV() { trace += "V"; return { toString() { trace += "v"; return "repeat"; } }; },
            get addressModeW() { trace += "W"; return null; },
            get magFilter() { throw new Error("read too far"); }
        }));
        const desc = {size: [1, 1], format: "rgba8unorm", usage: GPUTextureUsage.TEXTURE_BINDING};
        const invalid = failure(() => device.createTexture({
            ...desc, dimension: "bad", get format() { throw new Error("read too far"); }
        }));
        const texture = device.createTexture(desc);
        const view = failure(() => texture.createView({
            get format() { trace += "F"; return "bad"; },
            get swizzle() { trace += "S"; throw new Error("getter"); }
        }));
        return [trace, sampler, invalid, view].join("|");
    "#);
    assert_eq!(result, "UVvWFS|TypeError Invalid addressModeW|TypeError Invalid texture dimension: bad|Error getter");
}

#[test]
fn invalid_samplers_and_auto_layout_storage_formats_are_validation_errors() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const sampler = (desc) => check(() => device.createSampler(desc));
        const layout = device.createBindGroupLayout({ entries: [{ binding: 0, visibility: GPUShaderStage.FRAGMENT, sampler: {} }] });
        const bind = (resource) => check(() => device.createBindGroup({ layout, entries: [{ binding: 0, resource }] }));
        device.pushErrorScope("validation");
        const invalid = device.createSampler({ lodMinClamp: -1 });
        await device.popErrorScope();
        const compute = (format) => check(() => device.createComputePipeline({ layout: "auto", compute: { entryPoint: "main",
            module: device.createShaderModule({ code: `
                @group(0) @binding(0) var t: texture_storage_2d<${format}, write>;
                @compute @workgroup_size(1) fn main() { _ = t; }` }) } }));
        return [
            await sampler({ lodMinClamp: -1 }),
            await sampler({ lodMinClamp: 2, lodMaxClamp: 1 }),
            await sampler({ maxAnisotropy: 4, magFilter: "linear", minFilter: "linear" }),
            await sampler({ maxAnisotropy: 4, magFilter: "linear", minFilter: "linear", mipmapFilter: "linear" }),
            await sampler({ maxAnisotropy: 0 }),
            await sampler({ maxAnisotropy: 0.4 }),
            await sampler({ maxAnisotropy: 64, magFilter: "linear", minFilter: "linear", mipmapFilter: "linear" }),
            await bind(invalid),
            await bind(device.createSampler()),
            await compute("r8unorm"),
            await compute("r32float"),
            device.limits.maxColorAttachments,
        ].join(",");
    "#);
    assert_eq!(got, "error,error,error,ok,error,error,ok,error,ok,error,ok,8",
        "LOD clamps out of order, anisotropy without linear filtering or clamped below 1, an invalid \
         sampler bound, a storage format the device cannot store in an auto layout");
}

#[test]
fn bind_groups_take_textures_destroyed_resources_and_external_views() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const entry = (e) => device.createBindGroupLayout({ entries: [{ binding: 0, visibility: GPUShaderStage.FRAGMENT, ...e }] });
        const bind = (layout, resource) => check(() => device.createBindGroup({ layout, entries: [{ binding: 0, resource }] }));
        const tex = (format, mipLevelCount) => device.createTexture({ size: [4, 4], format, mipLevelCount, usage: GPUTextureUsage.TEXTURE_BINDING });
        const sampled = entry({ texture: {} });
        const external = entry({ externalTexture: {} });
        const buffer = device.createBuffer({ size: 4, usage: GPUBufferUsage.UNIFORM });
        buffer.destroy();
        const gone = tex("rgba8unorm", 1);
        gone.destroy();
        return [
            await bind(sampled, tex("rgba8unorm", 1)),
            await bind(sampled, gone),
            await bind(entry({ buffer: {} }), buffer),
            await bind(external, tex("rgba8unorm", 1).createView()),
            await bind(external, tex("rgba8unorm", 2).createView()),
            await bind(external, tex("r8unorm", 1).createView()),
        ].join(",");
    "#);
    assert_eq!(got, "ok,ok,ok,ok,error,error",
        "a texture binds as its default view, destroyed resources bind, an external texture view has \
         one mip level and an external format");
}

#[test]
fn compute_pipelines_keep_workgroup_storage_within_the_device_limit() {
    let (mut rt, mut host, backend) = mock();
    let entry = |name: &str, workgroup_storage_size| WgslEntryPointInfo {
        name: name.into(),
        stage: GpuShaderStage::COMPUTE,
        workgroup_size: [1, 1, 1],
        workgroup_storage_size,
        bind_groups: Vec::new(),
        vertex_locations: Vec::new(),
        color_outputs: Vec::new(),
        sampled_pairs: Vec::new(),
    };
    backend.set_next_wgsl_reflection(Ok(WgslModuleReflection {
        entry_points: vec![entry("fit", 16384), entry("over", 16400)],
        ..Default::default()
    }));
    let got = run(&mut rt, &mut host, r#"
        const module = device.createShaderModule({ code: "@compute @workgroup_size(1) fn fit() {} @compute @workgroup_size(1) fn over() {}" });
        const pipe = (entryPoint) => check(() => device.createComputePipeline({ layout: "auto", compute: { module, entryPoint } }));
        return [L.maxComputeWorkgroupStorageSize, await pipe("fit"), await pipe("over")].join(",");
    "#);
    assert_eq!(got, "16384,ok,error", "16400 bytes of workgroup storage exceed the default limit");
}

#[test]
fn explicit_layouts_pair_filtering_samplers_with_filterable_textures() {
    let (mut rt, mut host, backend) = mock();
    let bind = |binding, ty| GpuBindGroupLayoutEntry { binding, visibility: GpuShaderStage::COMPUTE, ty };
    let float = GpuBindingType::Texture { dimension: GpuTextureViewDimension::D2, sample_type: GpuTextureSampleType::Float, multisampled: false };
    let sampler = GpuBindingType::Sampler { comparison: false, non_filtering: false };
    backend.set_next_wgsl_reflection(Ok(WgslModuleReflection {
        entry_points: vec![WgslEntryPointInfo {
            name: "main".into(),
            stage: GpuShaderStage::COMPUTE,
            workgroup_size: [1, 1, 1],
            workgroup_storage_size: 0,
            bind_groups: vec![(0, vec![bind(0, float), bind(1, float)]), (1, vec![bind(0, sampler)])],
            vertex_locations: Vec::new(),
            color_outputs: Vec::new(),
            sampled_pairs: vec![((0, 0), (1, 0))],
        }],
        ..Default::default()
    }));
    let got = run(&mut rt, &mut host, r#"
        const C = GPUShaderStage.COMPUTE;
        const module = device.createShaderModule({ code: "@compute @workgroup_size(1) fn main() {}" });
        const make = (type, sampleType) => check(() => device.createComputePipeline({
            layout: device.createPipelineLayout({ bindGroupLayouts: [
                device.createBindGroupLayout({ entries: [sampleType, "unfilterable-float"].map((sampleType, binding) =>
                    ({ binding, visibility: C, texture: { sampleType } })) }),
                device.createBindGroupLayout({ entries: [{ binding: 0, visibility: C, sampler: { type } }] }),
            ] }), compute: { module } }));
        return [await make("filtering", "float"), await make("filtering", "unfilterable-float"),
            await make("non-filtering", "unfilterable-float")].join(",");
    "#);
    assert_eq!(got, "ok,error,ok", "the texture read with a filtering sampler of another group must be filterable; the other need not be");
}

#[test]
fn enable_f16_needs_the_shader_f16_feature() {
    let (mut rt, mut host, backend) = mock();
    let f16 = || Ok(WgslModuleReflection { enables_f16: true, ..Default::default() });
    backend.set_next_wgsl_reflection(f16());
    let without = run(&mut rt, &mut host, r#"
        return [adapter.features.has("shader-f16"), await check(() => device.createShaderModule({ code: "enable f16;" }))].join(",");
    "#);
    backend.set_next_wgsl_reflection(f16());
    let with = run(&mut rt, &mut host, r#"
        const dev = await (await navigator.gpu.requestAdapter()).requestDevice({ requiredFeatures: ["shader-f16"] });
        dev.pushErrorScope("validation");
        dev.createShaderModule({ code: "enable f16;" });
        return [dev.features.has("shader-f16"), (await dev.popErrorScope()) ? "error" : "ok"].join(",");
    "#);
    assert_eq!((without.as_str(), with.as_str()), ("true,error", "true,ok"),
        "a module enabling f16 is an error on a device without shader-f16");
}

#[test]
fn texture_dimensions_and_usages_apply_to_the_selected_format() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const U = GPUTextureUsage;
        const tex = (d) => device.createTexture({ size: [4, 1], format: "rgba8unorm", usage: U.TEXTURE_BINDING, ...d });
        const create = (d) => check(() => tex(d));
        const depth = tex({ format: "depth24plus-stencil8" });
        const transient = tex({ usage: U.TRANSIENT_ATTACHMENT | U.RENDER_ATTACHMENT });
        const srgb = "rgba8unorm-srgb";
        const color = tex({ usage: U.STORAGE_BINDING | U.TEXTURE_BINDING, viewFormats: [srgb] });
        return [
            await create({ usage: 2 ** 32 + U.TEXTURE_BINDING }),
            await create({ dimension: "1d", format: "stencil8" }),
            await create({ dimension: "3d", format: "depth32float" }),
            await create({ dimension: "1d", usage: U.RENDER_ATTACHMENT }),
            await create({ dimension: "1d" }),
            await create({ usage: U.TRANSIENT_ATTACHMENT | U.RENDER_ATTACHMENT, viewFormats: ["rgba8unorm"] }),
            await check(() => transient.createView({ usage: U.RENDER_ATTACHMENT })),
            await check(() => transient.createView({ usage: U.TRANSIENT_ATTACHMENT })),
            await check(() => transient.createView({ usage: 0 })),
            await check(() => depth.createView({ aspect: "depth-only", format: "depth24plus-stencil8" })),
            await check(() => depth.createView({ aspect: "depth-only", format: "depth24plus" })),
            await check(() => color.createView({ format: srgb })),
            await check(() => color.createView({ format: srgb, usage: U.STORAGE_BINDING })),
            await check(() => color.createView({ format: srgb, usage: U.TEXTURE_BINDING })),
        ].join(",");
    "#);
    assert_eq!(got, "throw:TypeError,error,error,error,ok,error,error,error,ok,error,ok,error,error,ok");
}

#[test]
fn transient_attachments_take_only_render_attachment_and_clear_and_discard() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const T = GPUTextureUsage.TRANSIENT_ATTACHMENT, R = GPUTextureUsage.RENDER_ATTACHMENT;
        const tex = (usage, format = "rgba8unorm") => device.createTexture({ size: [4, 4], format, usage });
        const pass = (desc) => check(() => { const e = device.createCommandEncoder(); e.beginRenderPass(desc).end(); e.finish(); });
        const color = (loadOp, storeOp) => pass({ colorAttachments: [{ view: tex(T | R).createView(), clearValue: [0, 0, 0, 0], loadOp, storeOp }] });
        const depth = (stencilLoadOp) => pass({ colorAttachments: [], depthStencilAttachment: {
            view: tex(T | R, "depth24plus-stencil8").createView(),
            depthLoadOp: "clear", depthClearValue: 1, depthStoreOp: "discard", stencilLoadOp, stencilStoreOp: "discard" } });
        return [
            T,
            await check(() => tex(T | R)),
            await check(() => tex(T | R | GPUTextureUsage.TEXTURE_BINDING)),
            await color("clear", "discard"),
            await color("load", "discard"),
            await color("clear", "store"),
            await depth("clear"),
            await depth("load"),
        ].join(",");
    "#);
    assert_eq!(got, "32,ok,error,ok,error,error,ok,error",
        "a transient texture is only a render attachment, and a pass clears and discards each of its aspects");
}

#[test]
fn occlusion_queries_open_one_at_a_time_and_resolve_from_the_set() {
    let (mut rt, mut host, backend) = mock();
    let got = run(&mut rt, &mut host, r#"
        const qs = device.createQuerySet({ type: "occlusion", count: 4 });
        const view = device.createTexture({ size: [4, 4], format: "rgba8unorm", usage: GPUTextureUsage.RENDER_ATTACHMENT }).createView();
        const desc = (set) => ({ ...(set ? { occlusionQuerySet: set } : {}), colorAttachments: [{ view, loadOp: "clear", storeOp: "store" }] });
        const pass = (f, set = qs) => check(() => { const e = device.createCommandEncoder(); const p = e.beginRenderPass(desc(set)); f(p); p.end(); e.finish(); });
        const out = [
            await pass((p) => { p.beginOcclusionQuery(0); p.endOcclusionQuery(); }, null),
            await pass((p) => { p.beginOcclusionQuery(0); p.beginOcclusionQuery(1); }),
            await pass((p) => { p.beginOcclusionQuery(4); p.endOcclusionQuery(); }),
            await pass((p) => { p.beginOcclusionQuery(1); p.endOcclusionQuery(); p.beginOcclusionQuery(1); p.endOcclusionQuery(); }),
            await pass((p) => p.endOcclusionQuery()),
            await pass((p) => p.beginOcclusionQuery(0)),
        ];
        const dst = device.createBuffer({ size: 256, usage: GPUBufferUsage.QUERY_RESOLVE | GPUBufferUsage.COPY_SRC });
        const e = device.createCommandEncoder();
        const p = e.beginRenderPass(desc(qs));
        for (const i of [3, 0, 1]) { p.beginOcclusionQuery(i); p.endOcclusionQuery(); }
        p.end();
        e.resolveQuerySet(qs, 0, 4, dst, 0);
        device.queue.submit([e.finish()]);
        return out.join(",");
    "#);
    assert_eq!(got, "error,error,error,error,error,error",
        "a query needs the pass's set, one open at a time, an index inside the set, written once a pass, and closed by end()");
    let cmds = backend.snapshot_record().submitted_commands;
    let clears: Vec<_> = cmds.iter().filter_map(|c| match c { GpuCommand::ClearBuffer { offset, size, .. } => Some((*offset, *size)), _ => None }).collect();
    assert_eq!(clears, [(0, 16), (24, 8)], "the queries a pass writes read zero until a draw counts: 0..2 and 3");
    let Some(GpuCommand::RenderPass { commands, .. }) = cmds.iter().find(|c| matches!(c, GpuCommand::RenderPass { .. })) else { panic!("{cmds:?}") };
    let begun: Vec<_> = commands.iter().filter_map(|c| match c { GpuRenderPassCmd::BeginOcclusionQuery { index, .. } => Some(*index), _ => None }).collect();
    assert_eq!(begun, [3, 0, 1]);
    assert!(cmds.iter().any(|c| matches!(c, GpuCommand::CopyBufferToBuffer { src_offset: 0, dst_offset: 0, size: 32, .. })), "resolve copies the set: {cmds:?}");
}

#[test]
fn pass_integers_enforce_range_messages_freeze_entry_points_reflect_and_canvases_check_storage() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const view = device.createTexture({ size: [4, 4], format: "rgba8unorm", usage: GPUTextureUsage.RENDER_ATTACHMENT }).createView();
        const render = (f) => check(() => { const e = device.createCommandEncoder();
            const p = e.beginRenderPass({ colorAttachments: [{ view, loadOp: "clear", storeOp: "store" }] }); f(p); p.end(); e.finish(); });
        const compute = (f) => check(() => { const e = device.createCommandEncoder(); const p = e.beginComputePass(); f(p); p.end(); e.finish(); });
        const bundle = (f) => check(() => f(device.createRenderBundleEncoder({ colorFormats: ["rgba8unorm"] })));
        const ctx = __makeCanvasContext({ width: 4, height: 4 });
        const canvas = (format, usage) => check(() => ctx.configure({ device, format, usage }));
        const storage = GPUTextureUsage.RENDER_ATTACHMENT | GPUTextureUsage.STORAGE_BINDING;
        const info = await device.createShaderModule({ code: "@compute @workgroup_size(1) fn main() {}" }).getCompilationInfo();
        return [
            await render((p) => p.draw(-1)),
            await render((p) => p.setScissorRect(0, 0, -1, 1)),
            await render((p) => p.setStencilReference(2 ** 32)),
            await render((p) => p.setStencilReference(1.5)),
            await compute((p) => p.dispatchWorkgroups(2 ** 32)),
            await compute((p) => p.dispatchWorkgroups(NaN)),
            await bundle((b) => b.draw(1, Infinity)),
            Object.isFrozen(info.messages) && Array.isArray(info.messages),
            await check(() => device.createComputePipeline({ layout: "auto", compute: { entryPoint: "réflexion",
                module: device.createShaderModule({ code: "@compute @workgroup_size(1) fn réflexion() {}" }) } })),
            await canvas("bgra8unorm", storage),
            await canvas("rgba8unorm", storage),
            await canvas("bgra8unorm", GPUTextureUsage.RENDER_ATTACHMENT),
        ].join(",");
    "#);
    assert_eq!(got, "throw:TypeError,throw:TypeError,throw:TypeError,ok,throw:TypeError,throw:TypeError,throw:TypeError,\
        true,ok,error,ok,ok",
        "integer pass arguments throw out of range, compilation messages are frozen, Unicode entry points \
         reflect whole, and a storage canvas needs a format the device can store");
}

#[test]
fn resolve_checks_the_selected_mip_and_maps_sparse_slots_to_dense_targets() {
    let (mut rt, mut host, backend) = mock();
    let got = run(&mut rt, &mut host, r#"
        const texture = (sampleCount, size = 4, format = "rgba8unorm", mipLevelCount = 1) =>
            device.createTexture({ format, sampleCount, mipLevelCount, size: [size, size], usage: GPUTextureUsage.RENDER_ATTACHMENT });
        const ms = texture(4), single = texture(1);
        const pass = (view, resolveTarget, submit = false) => check(() => {
            const e = device.createCommandEncoder();
            e.beginRenderPass({colorAttachments: [null, { view, resolveTarget, loadOp: "clear", storeOp: "discard" }]}).end();
            const cb = e.finish();
            if (submit) device.queue.submit([cb]);
        });
        return [
            await pass(ms, single),
            await pass(single, single),
            await pass(ms, ms),
            await pass(texture(4, 4, "r8uint"), texture(1, 4, "r8uint")),
            await pass(ms, texture(1, 4, "rgba8unorm-srgb")),
            await pass(ms, texture(1, 8)),
            await pass(ms.createView(), texture(1, 8, "rgba8unorm", 2).createView({ baseMipLevel: 1 }), true),
        ].join(",");
    "#);
    assert_eq!(got, "ok,error,error,error,error,error,ok");
    let cmds = backend.snapshot_record().submitted_commands;
    let [GpuCommand::RenderPass { color_attachments, .. }, GpuCommand::SignalFence(_)] = cmds.as_slice() else { panic!("{cmds:?}") };
    use makepad_web_types::GpuRenderTarget;
    assert_eq!(color_attachments.len(), 1);
    assert!(matches!(color_attachments[0].target, GpuRenderTarget::Texture { mip_level: 0, .. }));
    assert!(matches!(color_attachments[0].resolve_target, Some(GpuRenderTarget::Texture { mip_level: 1, .. })));
}

#[test]
fn render_pass_checks_slice_aliases_extents_and_writable_aspects() {
    let (mut rt, mut host, _) = mock();
    let got = run(&mut rt, &mut host, r#"
        const texture = (format, d = {}) => device.createTexture({
            size: [4, 4], format, usage: GPUTextureUsage.RENDER_ATTACHMENT, ...d
        });
        const volume = texture("rgba8unorm", {dimension: "3d", size: [8, 8, 4], mipLevelCount: 2});
        const mip = volume.createView({baseMipLevel: 1});
        const flat = texture("rgba8unorm"), depth = texture("depth24plus");
        const color = (view, depthSlice) => ({view, depthSlice, loadOp: "load", storeOp: "store"});
        const pass = (colorAttachments, depthStencilAttachment) => check(() => {
            const e = device.createCommandEncoder();
            e.beginRenderPass({colorAttachments, depthStencilAttachment}).end();
            e.finish();
        });
        const clear = depthClearValue => pass([], {view: depth, depthLoadOp: "clear", depthStoreOp: "store", depthClearValue});
        return [
            await pass([color(mip, 0), color(mip, 1), color(flat)]),
            await pass([color(mip, 1), color(mip, 1)]),
            await pass([color(mip, 2)]), await pass([color(mip)]), await pass([color(flat, 0)]),
            await pass([color(flat), color(texture("rgba8unorm", {size: [4, 2]}))]),
            await pass([], {view: flat, depthReadOnly: true}),
            await pass([], {view: depth, depthReadOnly: true, depthStoreOp: "store"}),
            await pass([], {view: depth, depthReadOnly: true}),
            await pass([], {view: depth.createView({aspect: "depth-only"}), depthReadOnly: true}),
            await pass([], {view: texture("depth24plus-stencil8").createView({aspect: "depth-only"}), depthReadOnly: true}),
            await clear(), await clear(-1), await clear(1.5), await clear(0),
        ].join(",");
    "#);
    assert_eq!(got, "ok,error,error,error,error,error,error,error,ok,ok,error,error,error,error,ok");
}
