#![forbid(unsafe_code)]

//! `GPURenderBundleEncoder` and `GPURenderBundle`.

use makepad_js::error::JsResult;
use makepad_js::vm::Vm;
use makepad_js::{JsContext, JsValue, ObjId};
use makepad_web_types::{GpuError, GpuRenderPassCmd, GpuTextureFormat};

use crate::format_caps::{self, FormatFeatures};
use crate::helpers::{label_accessor, arg, collect_sequence, method, opt_bool, opt_label, opt_u32, prop, with_state};
use crate::limit_checks::check_color_targets;
use crate::parse::DescriptorEnum;
use crate::passes::{install_render_commands, AttachmentState, RenderCommands};
use crate::resources::check_format_feature;
use crate::{creation_result, HostClass, WebGpuHostState};

pub(crate) struct RenderBundleEncoderState {
    pub device_obj: ObjId,
    pub render: RenderCommands,
    /// Creation errors are reported immediately. At finish a recording error
    /// takes precedence over the invalid descriptor fallback.
    pub descriptor_valid: bool,
    pub draw_count: u32,
}

pub(crate) struct RenderBundleState {
    pub device_id: u64,
    pub attachments: AttachmentState,
    pub read_only: [bool; 2],
    pub commands: Vec<GpuRenderPassCmd>,
    pub draw_count: u32,
    pub valid: bool,
    pub label: String,
}

pub(crate) fn install(vm: &mut Vm, state: &mut WebGpuHostState) {
    let rbe = state.proto(HostClass::GpuRenderBundleEncoder);
    label_accessor!(vm, state, GpuRenderBundleEncoder, render_bundle_encoders.render.label);
    install_render_commands::<true>(vm, rbe);
    method(vm, rbe, "finish", 0, rbe_finish);

    label_accessor!(vm, state, GpuRenderBundle, render_bundles.label);
}

pub(crate) fn device_create_render_bundle_encoder(
    cx: &mut JsContext<'_>,
    this: JsValue,
    args: &[JsValue],
) -> JsResult<JsValue> {
    let (dev_id, desc) = HostClass::GpuDevice
        .required_descriptor(cx, this, args, "createRenderBundleEncoder requires a descriptor")?;
    let label = opt_label(cx, desc)?;
    let sample_count = opt_u32(cx, desc, "sampleCount", 1)?;
    let mut color_formats = Vec::new();
    let formats_v = prop(cx, desc, "colorFormats")?;
    for f in collect_sequence(cx, formats_v)? {
        if f.is_nullish() {
            color_formats.push(None);
            continue;
        }
        let name = cx.to_string(f)?;
        color_formats.push(Some(GpuTextureFormat::checked(cx, &name, "colorFormat")?));
    }
    let depth_stencil = GpuTextureFormat::member(cx, desc, "depthStencilFormat")?;
    for &format in color_formats.iter().chain([&depth_stencil]).flatten() { check_format_feature(cx, dev_id, format)?; }
    let read_only = [opt_bool(cx, desc, "depthReadOnly", false)?, opt_bool(cx, desc, "stencilReadOnly", false)?];
    let dev = with_state(cx, |_, s| Ok(s.devices.get(&dev_id).map(|d| (d.limits, FormatFeatures::of(&d.features)))))?;
    let error = dev.and_then(|(lim, feat)| {
        check_color_targets(&color_formats, &lim)
            .and_then(|()| match color_formats.iter().flatten().find(|f| !format_caps::color_renderable(**f, feat)) {
                Some(f) => Err(format!("colorFormat {f:?} is not renderable")),
                None => Ok(()),
            })
            .err()
    });
    let error = error.or_else(|| {
        if color_formats.iter().all(Option::is_none) && depth_stencil.is_none() {
            Some("A render bundle needs at least one attachment format".into())
        } else if depth_stencil.is_some_and(|f| !f.is_depth_stencil()) {
            Some("depthStencilFormat must be a depth or stencil format".into())
        } else if sample_count != 1 && sample_count != 4 {
            Some(format!("sampleCount {sample_count} is not 1 or 4"))
        } else {
            None
        }
    });
    let attachments = AttachmentState::new(color_formats, depth_stencil, sample_count);
    let dev_obj = this.as_obj().unwrap();
    HostClass::GpuRenderBundleEncoder.create_validated(cx, dev_id, vec![this], error, |s, id, valid| {
        s.render_bundle_encoders.insert(
            id,
            RenderBundleEncoderState {
                device_obj: dev_obj,
                render: RenderCommands {
                    device_id: dev_id,
                    attachments,
                    read_only,
                    label,
                    ..Default::default()
                },
                descriptor_valid: valid,
                draw_count: 0,
            },
        );
    })
}

fn rbe_finish(cx: &mut JsContext<'_>, this: JsValue, args: &[JsValue]) -> JsResult<JsValue> {
    let id = HostClass::GpuRenderBundleEncoder.receiver(cx, this)?;
    let label = opt_label(cx, arg(args, 0))?;
    let (dev_id, bundle, err) = with_state(cx, |vm, s| {
        let e = s
            .render_bundle_encoders
            .get_mut(&id)
            .ok_or_else(|| vm.type_error("Invalid GPURenderBundleEncoder"))?;
        let (dev_obj, draw_count, descriptor_valid) = (e.device_obj, e.draw_count, e.descriptor_valid);
        let e = &mut e.render;
        let dev_id = e.device_id;
        let err = if e.ended {
            Some("GPURenderBundleEncoder is already finished".to_string())
        } else {
            if !descriptor_valid { e.validation.defer("Invalid GPURenderBundleEncoder".into()); }
            e.validation.finish("finish")
        };
        e.ended = true;
        let valid = err.is_none();
        // bind groups set after the last draw still count as used: a submit checks they live
        e.flush(&s.bind_groups);
        let commands = if valid { std::mem::take(&mut e.commands) } else { Vec::new() };
        let (attachments, read_only) = (e.attachments.clone(), e.read_only);
        // The bundle keeps its encoder, and so every resource its commands name, alive.
        let (rb_id, obj) = s.fresh_host(vm, HostClass::GpuRenderBundle, vec![JsValue::from_obj(dev_obj), this]);
        s.render_bundles.insert(rb_id, RenderBundleState { device_id: dev_id, attachments, read_only, commands, draw_count, valid, label });
        Ok((dev_id, JsValue::from_obj(obj), err))
    })?;
    creation_result(cx, dev_id, bundle, err.map(GpuError::Validation))
}
