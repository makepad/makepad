#![forbid(unsafe_code)]
//! HTMLCanvasElement, CanvasRenderingContext2D and ImageData bindings.
use super::*;
use crate::canvas2d::{self as bitmap, ColorSpace,CompositeOp,FilterValue,CanvasSurface,ContextAttributes,Pixels,
    Direction,FillRule,LineCap,LineJoin,PaintStyle,SmoothingQuality,Spacing,TextAlign,TextBaseline};
use crate::fetch_js::Capability;
use crate::js_host::{host_parts, internal,WrapperKind};
use crate::structured_wire::{image_class,image_parts,image_wrapper};
use makepad_js::NativeCallback;
use makepad_js::object::TypedArrayKind;
use makepad_js::ObjId;
use makepad_web_types::CanvasHandle;

#[path="canvas2d_js.rs"]
mod paint_js;
pub(crate) use paint_js::image_source;
use paint_js::image_pixels;

pub(super) fn canvas_attr_changed(h:&mut WebHost,n:NodeId,key:&str) {
    if !matches!(key,"width"|"height") {return}
    // Only the `OffscreenCanvas` sizes its placeholder's bitmap.
    if h.page.pictures.placeholder_sizes.contains_key(&n) && h.sub.codecs.offscreen_call.is_none() {return}
    if let Some(data)=h.page.dom.element_data(n).filter(|e|e.is_html("canvas")) {
        // Reset the bitmap even for width = width. The DOM snapshot already
        // tracks any change to the canvas's intrinsic dimensions.
        let (w,hgt)=crate::offscreen_js::backing_dimensions(&h.page.pictures,n,data);
        if let Some(s)=h.canvases.get_mut(&n) {
            h.canvas_bytes -= s.byte_len();
            let bytes=w as usize * hgt as usize * s.attributes.bytes_per_pixel();
            if bytes <= h.config.max_canvas_bytes - h.canvas_bytes {
                s.resize(w,hgt);
                h.canvas_bytes += s.byte_len();
            } else {
                s.resize(0,0);
                h.console(2,"Canvas2D resize exceeds the page bitmap budget".into());
            }
        } else {crate::gpu_bridge::resize(h,n,w,hgt);}
    }
}
pub(crate) fn upload_canvases(h:&mut WebHost,events:&mut crate::session::Events) {
    // A canvas of an active frame's document draws as well as one of the page's.
    // Open layers hold their drawing back until `endLayer()`.
    let live:Vec<NodeId>=h.canvases.iter().filter(|(_,s)|(s.damage.pending() || s.gpu_failed()) && !s.has_open_layers()).map(|(&n,_)|n)
        .filter(|&n|h.gpu3d.offscreen.has_worker(n) || h.is_in_active_doc(n)).collect();
    for node in live {
        let Some(resource)=crate::gpu_bridge::canvas_commit(h,node) else {continue};
        h.gpu3d.offscreen.submit(node,resource,events);
        if let Some(s)=h.canvases.get_mut(&node) {s.damage=Default::default();}
    }
    h.flush_placeholders(events);
}
fn canvas_side(cx:&mut JsContext,t:JsValue,key:&str,value:Option<JsValue>)->JsResult<JsValue> {
    let v=value.map(|v|cx.to_uint32(v)).transpose()?;
    let result=with_host(cx,|vm,h|{
        let n=h.node(vm,t,HostClass::Node)?;
        let data=h.page.dom.element_data(n).filter(|e|e.is_html("canvas")).ok_or_else(||vm.type_error("Expected canvas"))?;
        if let Some(v)=v {
            if crate::offscreen_js::placeholder_locked(h,n) {
                return Err(h.dom_exception(vm,"InvalidStateError","The canvas transferred its control to an OffscreenCanvas"));
            }
            let v=crate::html_controls::unsigned_or(v,if key=="width" {300} else {150});
            h.change_plain_attr(n,key,Some(&v.to_string()));Ok(JsValue::UNDEFINED)
        } else {
            let (w,height)=bitmap::canvas_attribute_dimensions(data);
            Ok(JsValue::number(f64::from(if key=="width" {w} else {height})))
        }
    })?;
    if v.is_some() {mutated(cx,result)} else {Ok(result)}
}
/// The context object of canvas `n`. One made through an `OffscreenCanvas` reports that as
/// its `canvas` and has the offscreen interface.
fn context_object(vm:&mut Vm,h:&mut WebHost,n:NodeId)->JsValue {
    if let Some(obj)=h.wrapper(n,WrapperKind::CanvasContext) {return JsValue::from_obj(obj)}
    let bitmaps=h.canvases.get(&n).is_some_and(|s|s.bitmap_renderer);
    let offscreen=h.sub.codecs.offscreen_call;
    let name=match (bitmaps,offscreen) {
        (true,_)=>"ImageBitmapRenderingContext",
        (false,Some(_))=>"OffscreenCanvasRenderingContext2D",
        (false,None)=>return h.wrap_owner(vm,n,HostClass::CanvasContext2d,"CanvasRenderingContext2D"),
    };
    let proto=h.proto(vm,name);
    let ctx=h.alloc_with_proto(vm,HostClass::CanvasContext2d,proto,u64::from(n.0.get()),vec![offscreen.unwrap_or(JsValue::UNDEFINED)]);
    if let Some(obj)=ctx.as_obj() {h.cache_wrapper(n,WrapperKind::CanvasContext,obj);}
    ctx
}
fn context_canvas(cx:&mut JsContext,t:JsValue)->JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let n=h.node(vm,t,HostClass::CanvasContext2d)?;
    let offscreen=internal(vm,t,0);
    Ok(if offscreen.is_object() {offscreen} else {h.wrap_node(vm,n)})
}
/// `WebGLContextAttributes`, in the order the dictionary is converted.
const WEBGL_OPTIONS:[&str;10]=["alpha","antialias","depth","desynchronized","failIfMajorPerformanceCaveat",
    "powerPreference","premultipliedAlpha","preserveDrawingBuffer","stencil","xrCompatible"];
/// A plain copy of the members of `v` in `keys`, each read once.
fn copy_options(cx:&mut JsContext,v:JsValue,keys:&[&str])->JsResult<JsValue> {
    if !v.is_object() {return Ok(v)}
    let copy=cx.vm.new_object();
    cx.root(JsValue::from_obj(copy));
    for &key in keys {
        let value=cx.get_named(v,key)?;
        if !value.is_undefined() {field(&mut cx.vm,copy,key,value);}
    }
    Ok(JsValue::from_obj(copy))
}
fn get_context(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    if a.is_empty() {return Err(cx.vm.type_error("getContext requires a context type"))}
    let kind=cx.to_string(arg(a,0))?;
    let bitmaps=&*kind=="bitmaprenderer";
    // The options are converted before the context mode is read: their getters run script,
    // which can make a context here or on another canvas.
    let offscreen=with_host(cx,|_,h|Ok(h.sub.codecs.offscreen_call))?;
    let mut options=arg(a,1);
    let mut attributes=ContextAttributes::default();
    match &*kind {
        "2d"=>attributes=context_attributes(cx,options)?,
        "bitmaprenderer"=>if options.is_object() {
            let alpha=cx.get_named(options,"alpha")?;
            if !alpha.is_undefined() {attributes.alpha=cx.vm.truthy(alpha);}
        },
        "webgl"|"experimental-webgl"|"webgl2"=>options=copy_options(cx,options,&WEBGL_OPTIONS)?,
        _=>{}
    }
    with_host(cx,|vm,h|{
        h.sub.codecs.offscreen_call=offscreen;
        if offscreen.is_some_and(|o|crate::offscreen_js::detached(vm,h,o)) {
            return Err(h.dom_exception(vm,"InvalidStateError","The OffscreenCanvas was transferred"));
        }
        Ok(())
    })?;
    if &*kind!="2d" && !bitmaps {return crate::gpu_bridge::get_context(cx,t,&kind,options)}
    let create = |vm:&mut Vm,h:&mut WebHost| {
        let n=h.node(vm,t,HostClass::Node)?;
        let data=h.page.dom.element_data(n).filter(|e|e.is_html("canvas")).ok_or_else(||vm.type_error("Expected canvas"))?;
        if crate::offscreen_js::placeholder_locked(h,n) {
            return Err(h.dom_exception(vm,"InvalidStateError","The canvas transferred its control to an OffscreenCanvas"));
        }
        if h.canvases.get(&n).is_some_and(|s|s.bitmap_renderer!=bitmaps) {return Ok(Some(JsValue::NULL))}
        if h.gpu3d.has_context(n) {return Ok(Some(JsValue::NULL))}
        if !h.canvases.contains_key(&n) {
            let (w,height)=crate::offscreen_js::backing_dimensions(&h.page.pictures,n,data);
            let bytes=w as usize * height as usize * attributes.bytes_per_pixel();
            if bytes > h.config.max_canvas_bytes - h.canvas_bytes {return Ok(None)}
            h.canvas_bytes += bytes;
            let handle=CanvasHandle(u64::from(n.0.get()));
            let mut surface=CanvasSurface::new(handle,w,height);
            surface.set_attributes(attributes);
            surface.bitmap_renderer=bitmaps;
            h.canvases.insert(n,surface);
            h.page.pictures.canvases.insert(n,handle);
            crate::media_js::relayout_picture_box(h,n);
        }
        Ok(Some(context_object(vm,h,n)))
    };
    if let Some(ctx)=with_host(cx,create)? {return Ok(ctx)}
    cx.collect_garbage();
    let (vm, h) = host_parts(cx)?;
    h.last_noop_reap=None;
    h.reap_detached_dom_force();
    if let Some(ctx)=create(vm,h)? {return Ok(ctx)}
    h.console(2,"Canvas2D context exceeds the page bitmap budget".into());
    Ok(JsValue::NULL)
}
fn context_attributes(cx:&mut JsContext,v:JsValue)->JsResult<ContextAttributes> {
    let mut attributes=ContextAttributes::default();
    if !v.is_object() {return Ok(attributes)}
    let alpha=cx.get_named(v,"alpha")?;
    if !alpha.is_undefined() {attributes.alpha=cx.vm.truthy(alpha);}
    attributes.color_space=color_space(cx,v,ColorSpace::Srgb)?;
    let value=cx.get_named(v,"colorType")?;
    if !value.is_undefined() {
        attributes.float=match &*cx.to_string(value)? {
            "unorm8"=>false,"float16"=>true,
            _=>return Err(cx.vm.type_error("Unknown colorType")),
        };
    }
    let value=cx.get_named(v,"desynchronized")?;attributes.desynchronized=cx.vm.truthy(value);
    let value=cx.get_named(v,"toneMapping")?;
    if !value.is_undefined() && !value.is_null() {
        if !value.is_object() {return Err(cx.vm.type_error("Expected a toneMapping object"))}
        let mode=cx.get_named(value,"mode")?;
        if !mode.is_undefined() {
            attributes.extended_tone_mapping=match &*cx.to_string(mode)? {
                "standard"=>false,"extended"=>true,
                _=>return Err(cx.vm.type_error("Unknown toneMapping mode")),
            };
        }
    }
    let value=cx.get_named(v,"willReadFrequently")?;attributes.will_read_frequently=cx.vm.truthy(value);
    Ok(attributes)
}
/// `transferFromImageBitmap(bitmap)`: the canvas takes the bitmap's pixels and size and closes
/// it; `null` blanks the canvas at its own size.
fn transfer_from_bitmap(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    if a.is_empty() {return Err(cx.vm.type_error("transferFromImageBitmap requires a bitmap"))}
    let bitmap=a[0];
    let n=with_host(cx,|vm,h|{
        let n=h.node(vm,t,HostClass::CanvasContext2d)?;
        if h.canvases.get(&n).is_none_or(|s|!s.bitmap_renderer) {return Err(vm.type_error("Illegal invocation"))}
        if !bitmap.is_nullish() && crate::offscreen_js::bitmap_open(vm,h,bitmap).is_none()
            && crate::webcodecs_js::bitmap_rgba(vm,h,bitmap).is_none() {
            return Err(vm.type_error("Expected an ImageBitmap"))
        }
        Ok(n)
    })?;
    let source=if bitmap.is_nullish() {None} else {image_pixels(cx,bitmap,n)?};
    with_host(cx,|vm,h|{
        let own=h.page.dom.element_data(n).map_or((0,0),bitmap::canvas_dimensions);
        let (w,height)=source.as_ref().map_or(own,|s|s.size);
        let Some(s)=h.canvases.get_mut(&n) else {return Ok(())};
        // The canvas stores what the bitmap holds.
        let mut attributes=s.attributes;
        (attributes.color_space,attributes.float)=match source.as_ref().map(|s|&s.pixels) {
            Some(Pixels::Wide(image))=>(image.space,image.float),
            _=>(ColorSpace::Srgb,false),
        };
        h.canvas_bytes-=s.byte_len();
        if w as usize*height as usize*attributes.bytes_per_pixel()>h.config.max_canvas_bytes-h.canvas_bytes {
            h.canvas_bytes+=s.byte_len();
            return Err(h.dom_exception(vm,"InvalidStateError","The bitmap exceeds the page bitmap budget"))
        }
        s.resize(0,0);
        s.set_attributes(attributes);
        s.resize(w,height);
        h.canvas_bytes+=s.byte_len();
        match &source {
            Some(source)=>{
                match &source.pixels {
                    Pixels::Srgb8(rgba)=>s.put_image_data(0,0,w,height,rgba),
                    Pixels::Wide(image)=>s.put_image_floats(0,0,w,height,&image.rgba,image.space),
                }
                s.origin_clean=source.clean;
            }
            None=>{s.clear_bitmap();s.origin_clean=true;}
        }
        Ok(())
    })?;
    if !bitmap.is_nullish() {
        let close=cx.get_named(bitmap,"close")?;
        cx.call(close,bitmap,&[])?;
    }
    mutated(cx,JsValue::UNDEFINED)
}
/// The `colorSpace` member of a settings dictionary, `fallback` when it has none.
fn color_space(cx:&mut JsContext,settings:JsValue,fallback:ColorSpace)->JsResult<ColorSpace> {
    if settings.is_undefined() || settings.is_null() {return Ok(fallback)}
    if !settings.is_object() {return Err(cx.vm.type_error("Expected a settings object"))}
    let value=cx.get_named(settings,"colorSpace")?;
    if value.is_undefined() {return Ok(fallback)}
    let name=cx.to_string(value)?;
    ColorSpace::from_name(&name).ok_or_else(||cx.vm.type_error("Unknown colorSpace"))
}
fn context_space(cx:&mut JsContext,n:NodeId)->JsResult<ColorSpace> {
    with_host(cx,|_,h|Ok(h.canvases[&n].attributes.color_space))
}
/// Reading or replacing the bitmap while layers are open is an `InvalidStateError`.
fn not_in_layer(vm:&mut Vm,h:&mut WebHost,n:NodeId)->JsResult<()> {
    if h.canvases.get(&n).is_some_and(|s|s.has_open_layers()) {
        return Err(h.dom_exception(vm,"InvalidStateError","The canvas has open layers"))
    }
    Ok(())
}
/// A surface as a PNG that keeps what it holds: 16-bit samples for `float16`, and display-p3
/// declared as such. Linear spaces are written with the sRGB transfer function.
pub(crate) fn encode_surface_png(s:&CanvasSurface)->Vec<u8> {
    let attributes=s.attributes;
    if attributes.bytes_per_pixel()==4 {return crate::gpu_bridge::encode_png(s.width,s.height,&s.srgb8())}
    let (space,cicp)=if attributes.color_space.p3() {(ColorSpace::DisplayP3,Some([12,13,0,1]))} else {(ColorSpace::Srgb,None)};
    let floats=s.get_image_floats(0,0,s.width,s.height,space);
    let (depth,samples):(u8,Vec<u8>)=if attributes.float {
        (16,floats.iter().flat_map(|&v|((v.clamp(0.,1.)*65535.).round() as u16).to_be_bytes()).collect())
    } else {
        (8,floats.iter().map(|&v|(v.clamp(0.,1.)*255.).round() as u8).collect())
    };
    crate::gpu_bridge::encode_png_samples(s.width,s.height,depth,cicp,&samples)
}
/// `HTMLCanvasElement.toBlob(callback, type?, quality?)`: the pixels are encoded now, the
/// callback runs afterwards.
fn to_blob(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    let callback=arg(a,0);
    if !cx.vm.is_callable(callback) {return Err(cx.vm.type_error("toBlob requires a callback"))}
    let n=with_host(cx,|vm,h|{
        let n=h.node(vm,t,HostClass::Node)?;
        if h.page.dom.element_data(n).is_none_or(|e|!e.is_html("canvas")) {return Err(vm.type_error("Expected canvas"))}
        not_in_layer(vm,h,n)?;
        Ok(n)
    })?;
    let mime=if arg(a,1).is_undefined() {String::new()} else {cx.to_string(arg(a,1))?.to_ascii_lowercase()};
    let quality=arg(a,2).as_number();
    let done=Capability::new(cx)?;
    done.root(cx);
    let blob=with_host(cx,|vm,h|crate::offscreen_js::canvas_blob(vm,h,n,&mime,quality))?.unwrap_or(JsValue::NULL);
    cx.root(blob);
    let then=with_host(cx,|vm,h|Ok(h.realm_intrinsics(vm).promise_then))?;
    cx.call(JsValue::from_obj(then),done.value(),&[callback])?;
    done.settle(cx,Ok(blob))?;
    Ok(JsValue::UNDEFINED)
}
pub(crate) fn install_canvas(vm:&mut Vm,h:&mut WebHost) {
    let el=h.bootstrap_root_proto("HTMLCanvasElement");
    accessor(vm,el,"width",Some(|cx,t,_|canvas_side(cx,t,"width",None)),Some(|cx,t,a|canvas_side(cx,t,"width",Some(arg(a,0)))));
    accessor(vm,el,"height",Some(|cx,t,_|canvas_side(cx,t,"height",None)),Some(|cx,t,a|canvas_side(cx,t,"height",Some(arg(a,0)))));
    method(vm,el,"getContext",1,get_context);
    method(vm,el,"toBlob",1,to_blob);
    let bitmaps=crate::messaging_js::define_interface(vm,h,"ImageBitmapRenderingContext","",crate::messaging_js::illegal);
    accessor(vm,bitmaps,"canvas",Some(|cx,t,_|context_canvas(cx,t)),None);
    method(vm,bitmaps,"transferFromImageBitmap",1,transfer_from_bitmap);
    let ctx=h.bootstrap_root_proto("CanvasRenderingContext2D");
    accessor(vm,ctx,"canvas",Some(|cx,t,_|context_canvas(cx,t)),None);
    macro_rules! properties { ($($key:literal),+) => { $(accessor(vm,ctx,$key,Some(|cx,t,_|canvas_get(cx,t,$key)),
        Some(|cx,t,a|canvas_set(cx,t,$key,arg(a,0)))));+ }; }
    properties!("fillStyle","strokeStyle","globalAlpha","lineWidth","lineCap","lineJoin","miterLimit","lineDashOffset",
        "font","textAlign","textBaseline","shadowBlur","shadowColor","shadowOffsetX","shadowOffsetY","globalCompositeOperation",
        "imageSmoothingEnabled","imageSmoothingQuality","direction","filter","letterSpacing","wordSpacing",
        "fontKerning","fontStretch","fontVariantCaps","textRendering","lang");
    macro_rules! paths { ($($key:literal:$count:literal),+) => { $(method(vm,ctx,$key,$count,
        |cx,t,a|canvas_path(cx,t,a,$key,$count)));+ }; }
    paths!("reset":0,"save":0,"restore":0,"beginPath":0,"closePath":0,"resetTransform":0,"moveTo":2,"lineTo":2,
        "translate":2,"scale":2,"rotate":1,"transform":6,"clearRect":4,"fillRect":4,"strokeRect":4,
        "rect":4,"roundRect":4,"quadraticCurveTo":4,"bezierCurveTo":6,"arc":5,"arcTo":5,"ellipse":7,
        "fill":0,"stroke":0,"clip":0);
    method(vm,ctx,"setTransform",0,|cx,t,a|canvas_path(cx,t,a,"setTransform",6));
    method(vm,ctx,"isContextLost",0,|cx,t,_|with_host(cx,|vm,h| {
        let n=h.node(vm,t,HostClass::CanvasContext2d)?;
        let Some(surface)=h.canvases.get(&n).filter(|s|!s.bitmap_renderer) else {return Err(vm.type_error("Illegal invocation"))};
        Ok(JsValue::from_bool(surface.is_context_lost()))
    }));
    macro_rules! gradients { ($($key:literal:$count:literal),+) => { $(method(vm,ctx,$key,$count,
        |cx,t,a|paint_js::create_gradient(cx,t,a,$key,$count)));+ }; }
    gradients!("createLinearGradient":4,"createRadialGradient":6,"createConicGradient":3);
    method(vm,ctx,"drawFocusIfNeeded",1,draw_focus_if_needed);
    method(vm,ctx,"beginLayer",0,begin_layer);
    method(vm,ctx,"endLayer",0,|cx,t,_|with_host(cx,|vm,h| {
        let n=h.node(vm,t,HostClass::CanvasContext2d)?;
        if h.canvases.get_mut(&n).is_some_and(|s|!s.end_layer()) {
            return Err(h.dom_exception(vm,"InvalidStateError","No layer is open here"))
        }
        Ok(JsValue::UNDEFINED)
    }));
    method(vm,ctx,"getTransform",0,|cx,t,_| {
        let m=with_host(cx,|vm,h|{let n=h.node(vm,t,HostClass::CanvasContext2d)?;Ok(h.canvases[&n].state.transform)})?;
        crate::cssom_extra::geometry::call_hook(cx,"matrix2D",&m.map(|v|JsValue::number(v.into())))
    });
    method(vm,ctx,"getContextAttributes",0,|cx,t,_|with_host(cx,|vm,h| {
        let n=h.node(vm,t,HostClass::CanvasContext2d)?;
        let a=h.canvases[&n].attributes;
        let obj=vm.new_object();
        let space=vm.new_string(a.color_space.name());
        let kind=vm.new_string(if a.float {"float16"} else {"unorm8"});
        let tone=vm.new_object();
        let mode=vm.new_string(if a.extended_tone_mapping {"extended"} else {"standard"});
        field(vm,tone,"mode",mode);
        for (key,value) in [("alpha",JsValue::from_bool(a.alpha)),("colorSpace",space),("colorType",kind),
            ("toneMapping",JsValue::from_obj(tone)),
            ("desynchronized",JsValue::from_bool(a.desynchronized)),("willReadFrequently",JsValue::from_bool(a.will_read_frequently))] {
            field(vm,obj,key,value);
        }
        Ok(JsValue::from_obj(obj))
    }));
    method(vm,ctx,"isPointInPath",2,|cx,t,a|is_point_in(cx,t,a,false));
    method(vm,ctx,"isPointInStroke",2,|cx,t,a|is_point_in(cx,t,a,true));
    method(vm,ctx,"fillText",3,|cx,t,a|canvas_text(cx,t,a,"fill"));
    method(vm,ctx,"strokeText",3,|cx,t,a|canvas_text(cx,t,a,"stroke"));
    method(vm,ctx,"measureText",1,|cx,t,a|canvas_text(cx,t,a,"measure"));
    method(vm,ctx,"shapeText",1,|cx,t,a|canvas_text(cx,t,a,"shape"));
    crate::text_metrics_js::install(vm,h);
    method(vm,ctx,"setLineDash",1,set_dash);
    method(vm,ctx,"getLineDash",0,|cx,t,_|with_host(cx,|vm,h| {
        let n=h.node(vm,t,HostClass::CanvasContext2d)?;
        Ok(JsValue::from_obj(vm.new_array(h.canvases[&n].state.line_dash.iter().map(|v|JsValue::number(*v as f64)).collect())))
    }));
    paint_js::install(vm,h,ctx);
    method(vm,ctx,"getImageData",4,|cx,t,a|crate::js_host::in_receiver_realm(cx,t,|cx|get_image(cx,t,a)));
    method(vm,ctx,"putImageData",3,put_image);
    method(vm,ctx,"createImageData",1,|cx,t,a| crate::js_host::in_receiver_realm(cx,t,|cx| {
        let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
        if a.is_empty() {return Err(cx.vm.type_error("createImageData requires a size or an ImageData"))}
        let (w,h,space,float)=if a.len()==1 {
            let (w,h,data,space)=image_data(cx,a[0])?;
            let float=pixel_array(&cx.vm,data).is_some_and(|(float,_)|float);
            (w,h,space,float)
        } else {
            let (w,h)=(long(cx,a[0])?.unsigned_abs(),long(cx,a[1])?.unsigned_abs());
            let fallback=context_space(cx,n)?;
            (w,h,color_space(cx,arg(a,2),fallback)?,pixel_format(cx,arg(a,2))?.unwrap_or(false))
        };
        new_image(cx,w,h,None,space,float)
    }));
    let proto=crate::messaging_js::define_constructor(vm,h,"ImageData","",2,image_ctor);
    for (name,get) in IMAGE_SLOTS.into_iter().zip([
        (|cx,t,_|image_attribute(cx,t,0)) as NativeCallback,
        |cx,t,_|image_attribute(cx,t,1),
        |cx,t,_|image_attribute(cx,t,2),
        |cx,t,_|image_attribute(cx,t,3),
        |cx,t,_|image_attribute(cx,t,4),
    ]) {
        accessor(vm,proto,name,Some(get),None);
    }
}

fn canvas_get(cx:&mut JsContext,t:JsValue,k:&str)->JsResult<JsValue> {
    let (vm, h) = host_parts(cx)?;
    let n=h.node(vm,t,HostClass::CanvasContext2d)?;
    let s=&h.canvases[&n].state;
    let number=|v:f32|JsValue::number(v as f64);
    Ok(match k {
        "fillStyle"|"strokeStyle"=>match if k=="fillStyle" {&s.fill_style} else {&s.stroke_style} {
            PaintStyle::Color(c,None)=>vm.new_string(&paint_js::serialize_color(*c)),
            PaintStyle::Color(_,Some(text))=>vm.new_string(text),
            PaintStyle::Object(id,_)=>JsValue::from_obj(h.gradients[id].0),
        },
        "lineCap"=>vm.new_string(match s.line_cap {LineCap::Butt=>"butt",LineCap::Round=>"round",LineCap::Square=>"square"}),
        "lineJoin"=>vm.new_string(match s.line_join {LineJoin::Bevel=>"bevel",LineJoin::Round=>"round",LineJoin::Miter=>"miter"}),
        "font"=>vm.new_string(&s.font.raw),
        "textAlign"=>vm.new_string(s.text_align.name()),
        "textBaseline"=>vm.new_string(s.text_baseline.name()),
        "shadowColor"=>vm.new_string(&s.shadow_text.as_deref().map_or_else(||paint_js::serialize_color(s.shadow_color),str::to_owned)),
        "fontKerning"=>vm.new_string(s.font_kerning),"fontStretch"=>vm.new_string(s.font_stretch),
        "fontVariantCaps"=>vm.new_string(s.font_variant_caps),"textRendering"=>vm.new_string(s.text_rendering),
        "lang"=>vm.new_string(&s.lang),
        "globalCompositeOperation"=>vm.new_string(s.composite.name()),
        "direction"=>vm.new_string(match s.direction {Direction::Ltr=>"ltr",Direction::Rtl=>"rtl",Direction::Inherit=>"inherit"}),
        "imageSmoothingQuality"=>vm.new_string(match s.smoothing_quality {
            SmoothingQuality::Low=>"low",SmoothingQuality::Medium=>"medium",SmoothingQuality::High=>"high"}),
        "filter"=>match &s.filter {
            FilterValue::Css(css)=>vm.new_string(css),
            FilterValue::Object(id)=>JsValue::from_obj(h.canvas_filters[id].0),
        },
        "letterSpacing"=>vm.new_string(&s.letter_spacing.raw),
        "wordSpacing"=>vm.new_string(&s.word_spacing.raw),
        "lineWidth"=>number(s.line_width),"miterLimit"=>number(s.miter_limit),"lineDashOffset"=>number(s.line_dash_offset),
        "shadowBlur"=>number(s.shadow_blur),"shadowOffsetX"=>number(s.shadow_offset_x),"shadowOffsetY"=>number(s.shadow_offset_y),
        "imageSmoothingEnabled"=>JsValue::from_bool(s.image_smoothing),
        _=>number(s.global_alpha)
    })
}
fn canvas_set(cx:&mut JsContext,t:JsValue,k:&str,v:JsValue)->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    if k=="imageSmoothingEnabled" {
        let on=cx.vm.truthy(v);
        return with_host(cx,|_,h|{h.canvases.get_mut(&n).unwrap().state.image_smoothing=on;Ok(JsValue::UNDEFINED)});
    }
    let numeric=matches!(k,"globalAlpha"|"lineWidth"|"miterLimit"|"lineDashOffset"|"shadowBlur"|"shadowOffsetX"|"shadowOffsetY");
    let num=if numeric {cx.to_number(v)? as f32} else {0.};
    if !num.is_finite() {return Ok(JsValue::UNDEFINED)}
    if matches!(k,"fillStyle"|"strokeStyle"|"shadowColor") {return paint_js::assign_style(cx,t,n,k,v)}
    if k=="filter" {return crate::canvas_filter_js::assign(cx,n,v).map(|()|JsValue::UNDEFINED)}
    let text=if !numeric {Some(cx.to_string(v)?)} else {None};
    let val=text.as_deref().unwrap_or("");
    let offscreen=paint_js::is_offscreen(cx,t);
    let (_, h) = host_parts(cx)?;
    let font=(k=="font").then(||{
        let bases=paint_js::font_bases(h,n,offscreen);
        bitmap::parse_font(val,bases)
    }).flatten();
    let s=&mut h.canvases.get_mut(&n).unwrap().state;
    let keyword=|all:&[&'static str],current:&'static str|all.iter().copied().find(|k|*k==val).unwrap_or(current);
    match k {
        "font"=>if let Some(f)=font {s.font=f;s.measure_filter();},
        "fontKerning"=>s.font_kerning=keyword(&["auto","normal","none"],s.font_kerning),
        "fontStretch"=>s.font_stretch=keyword(&["ultra-condensed","extra-condensed","condensed","semi-condensed","normal",
            "semi-expanded","expanded","extra-expanded","ultra-expanded"],s.font_stretch),
        "fontVariantCaps"=>s.font_variant_caps=keyword(&["normal","small-caps","all-small-caps","petite-caps",
            "all-petite-caps","unicase","titling-caps"],s.font_variant_caps),
        "textRendering"=>s.text_rendering=keyword(&["auto","optimizeSpeed","optimizeLegibility","geometricPrecision"],s.text_rendering),
        "lang"=>s.lang=val.into(),
        "globalCompositeOperation"=>if let Some(op)=CompositeOp::from_name(val) {s.composite=op;},
        "direction"=>s.direction=match val {"ltr"=>Direction::Ltr,"rtl"=>Direction::Rtl,"inherit"=>Direction::Inherit,_=>s.direction},
        "imageSmoothingQuality"=>s.smoothing_quality=match val {"low"=>SmoothingQuality::Low,
            "medium"=>SmoothingQuality::Medium,"high"=>SmoothingQuality::High,_=>s.smoothing_quality},
        "letterSpacing"=>if let Some(v)=Spacing::parse(val) {s.letter_spacing=v;},
        "wordSpacing"=>if let Some(v)=Spacing::parse(val) {s.word_spacing=v;},
        "lineCap"=>s.line_cap=match val {"butt"=>LineCap::Butt,"square"=>LineCap::Square,"round"=>LineCap::Round,_=>s.line_cap},
        "lineJoin"=>s.line_join=match val {"bevel"=>LineJoin::Bevel,"round"=>LineJoin::Round,"miter"=>LineJoin::Miter,_=>s.line_join},
        "textAlign"=>s.text_align=TextAlign::parse(val).unwrap_or(s.text_align),
        "textBaseline"=>s.text_baseline=TextBaseline::parse(val).unwrap_or(s.text_baseline),
        "globalAlpha" if (0.0..=1.0).contains(&num)=>s.global_alpha=num,"lineWidth" if num>0.=>s.line_width=num,
        "miterLimit" if num>0.=>s.miter_limit=num,"lineDashOffset"=>s.line_dash_offset=num,
        "shadowBlur" if num>=0.=>s.shadow_blur=num,
        "shadowOffsetX"=>s.shadow_offset_x=num,"shadowOffsetY"=>s.shadow_offset_y=num,_=>{}
    }
    Ok(JsValue::UNDEFINED)
}
/// `beginLayer(options?)`; `options.filter` applies to the layer as a whole.
fn begin_layer(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    let options=arg(a,0);
    let mut filters=Vec::new();
    if !options.is_undefined() && !options.is_null() {
        if !options.is_object() {return Err(cx.vm.type_error("Expected a layer options object"))}
        let filter=cx.get_named(options,"filter")?;
        filters=crate::canvas_filter_js::of_layer(cx,n,filter)?;
    }
    let (_, h) = host_parts(cx)?;
    if let Some(s)=h.canvases.get_mut(&n) {s.begin_layer(filters);}
    Ok(JsValue::UNDEFINED)
}
/// `isPointInPath(path?, x, y, rule?)` and `isPointInStroke(path?, x, y)`.
fn is_point_in(cx:&mut JsContext,t:JsValue,a:&[JsValue],stroke:bool)->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    let path=arg(a,0).as_obj().map(|_|a[0]);
    let at=usize::from(path.is_some());
    if a.len()<at+2 {return Err(cx.vm.type_error("Expected a point"))}
    let x=cx.to_number(a[at])? as f32;
    let y=cx.to_number(a[at+1])? as f32;
    let rule=if stroke || arg(a,at+2).is_undefined() {FillRule::NonZero} else {
        match &*cx.to_string(a[at+2])? {
            "nonzero"=>FillRule::NonZero,"evenodd"=>FillRule::EvenOdd,
            _=>return Err(cx.vm.type_error("Unknown fill rule")),
        }
    };
    let test=|cx:&mut JsContext|with_host(cx,|_,h|{
        let s=&h.canvases[&n];
        Ok(JsValue::from_bool(if stroke {s.is_point_in_stroke(x,y)} else {s.is_point_in_path(x,y,rule)}))
    });
    let Some(path)=path else {return test(cx)};
    let saved=with_host(cx,|_,h|Ok(h.canvases.get_mut(&n).map(|s|s.swap_path(Default::default()))))?;
    let replayed=crate::cssom_extra::geometry::call_hook(cx,"replayPath",&[t,path]);
    let inside=replayed.and_then(|_|test(cx));
    with_host(cx,|_,h|{
        if let (Some(s),Some(path))=(h.canvases.get_mut(&n),saved) {s.swap_path(path);}
        Ok(())
    })?;
    inside
}
fn set_dash(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    let input=arg(a,0);
    let Some(items)=cx.iterable_to_list(input)? else {return Err(cx.vm.type_error("setLineDash requires a sequence"))};
    let count=items.len();
    if count>bitmap::MAX_DASH_SEGMENTS || count%2==1 && count*2>bitmap::MAX_DASH_SEGMENTS {return Ok(JsValue::UNDEFINED)}
    let mut dash=Vec::with_capacity(count);
    for v in items {
        let v=cx.to_number(v)? as f32;
        if !v.is_finite() || v<0. {return Ok(JsValue::UNDEFINED)}
        dash.push(v);
    }
    if count%2==1 {dash.extend_from_within(..);}
    with_host(cx,|_,h|{h.canvases.get_mut(&n).unwrap().state.line_dash=dash;Ok(JsValue::UNDEFINED)})
}
/// One `roundRect` radius: a number, or a `DOMPointInit` giving an elliptical corner.
fn corner_radius(cx:&mut JsContext,v:JsValue)->JsResult<(f64,f64)> {
    if v.is_undefined() {return Ok((0.,0.))}
    if !v.is_object() {let r=cx.to_number(v)?;return Ok((r,r))}
    let mut point=[0.;2];
    for (slot,key) in point.iter_mut().zip(["x","y"]) {
        let value=cx.get_named(v,key)?;
        if !value.is_undefined() {*slot=cx.to_number(value)?;}
    }
    Ok((point[0],point[1]))
}
/// The corners' radii, top left first and clockwise; `None` when one is not finite, which
/// makes `roundRect` do nothing.
fn canvas_radii(cx:&mut JsContext,v:JsValue)->JsResult<Option<[(f32,f32);4]>> {
    let mut list=Vec::new();
    let length=if v.is_object() {cx.get_named(v,"length")?} else {JsValue::UNDEFINED};
    if length.as_number().is_some() {
        let count=cx.length_of(v)?;
        if !(1..=4).contains(&count) {return Err(cx.vm.range_error("Expected one to four radii"))}
        for i in 0..count {let item=cx.get_index(v,i)?;list.push(corner_radius(cx,item)?);}
    } else {list.push(corner_radius(cx,v)?);}
    for &(x,y) in &list {
        if !x.is_finite() || !y.is_finite() {return Ok(None)}
        if x<0. || y<0. {return Err(cx.vm.range_error("Negative corner radius"))}
    }
    let r:Vec<(f32,f32)>=list.into_iter().map(|(x,y)|(x as f32,y as f32)).collect();
    Ok(Some(match r[..] {[a]=>[a;4],[a,b]=>[a,b,a,b],[a,b,c]=>[a,b,c,b],_=>[r[0],r[1],r[2],r[3]]}))
}
/// `drawFocusIfNeeded(element)` and `drawFocusIfNeeded(path, element)`: the ring shows while
/// a descendant of the canvas has the focus.
fn draw_focus_if_needed(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    if a.is_empty() {return Err(cx.vm.type_error("drawFocusIfNeeded requires an element"))}
    let focused=with_host(cx,|vm,h|{
        let element=h.node(vm,a[a.len().min(2)-1],HostClass::Node)?;
        if h.page.dom.element_data(element).is_none() {return Err(vm.type_error("Expected an Element"))}
        Ok(h.input.focus==Some(element) && element!=n && h.page.dom.is_shadow_including_ancestor(n,element))
    })?;
    if !focused {return Ok(JsValue::UNDEFINED)}
    if a.len()>1 {return canvas_draw_path(cx,t,a,"ring",n)}
    let (_, h) = host_parts(cx)?;
    if let Some(s)=h.canvases.get_mut(&n) {s.focus_ring();}
    Ok(JsValue::UNDEFINED)
}
/// `fill(path, rule)`, `stroke(path)` and `clip(path, rule)`: the `Path2D` replayed in place
/// of the current default path, which comes back afterwards.
fn canvas_draw_path(cx:&mut JsContext,t:JsValue,a:&[JsValue],k:&str,n:NodeId)->JsResult<JsValue> {
    let rule=if matches!(k,"fill"|"clip") && &*cx.to_string(arg(a,1))?=="evenodd" {FillRule::EvenOdd} else {FillRule::NonZero};
    let saved=with_host(cx,|_,h|Ok(h.canvases.get_mut(&n).map(|s|s.swap_path(Default::default()))))?;
    let replayed=crate::cssom_extra::geometry::call_hook(cx,"replayPath",&[t,a[0]]);
    with_host(cx,|_,h|{
        let Some(s)=h.canvases.get_mut(&n) else {return Ok(())};
        if replayed.is_ok() {match k {"fill"=>s.fill(rule),"stroke"=>s.stroke(),"ring"=>s.focus_ring(),_=>s.clip(rule)}}
        if let Some(path)=saved {s.swap_path(path);}
        Ok(())
    })?;
    replayed.map(|_|JsValue::UNDEFINED)
}
fn canvas_path(cx:&mut JsContext,t:JsValue,a:&[JsValue],k:&str,count:usize)->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    if matches!(k,"fill"|"stroke"|"clip") && arg(a,0).as_obj().is_some() {return canvas_draw_path(cx,t,a,k,n)}
    // `setTransform()` takes no argument, a `DOMMatrix2DInit`, or six numbers.
    let matrix=k=="setTransform" && a.len()<=1;
    if a.len()<count && !matrix {return Err(cx.vm.type_error("Not enough arguments"))}
    let mut wide=[0.0f64;7];
    if matrix {
        let m=crate::cssom_extra::geometry::call_hook(cx,"fixup2D",&[arg(a,0)])?;
        for (i,v) in wide.iter_mut().take(count).enumerate() {let e=cx.get_index(m,i)?;*v=cx.to_number(e)?;}
    }
    else {for (i,v) in wide.iter_mut().take(count).enumerate() {*v=cx.to_number(arg(a,i))?;}}
    let radii=if k=="roundRect" {canvas_radii(cx,arg(a,4))?} else {None};
    if !wide.iter().all(|v|v.is_finite()) {return Ok(JsValue::UNDEFINED)}
    let [x,y,z,w,v,u,_]=wide.map(|v|v as f32);
    // Angles keep their precision: a huge sweep is still a full circle.
    let (from,to)=if k=="ellipse" {(wide[5],wide[6])} else {(wide[3],wide[4])};
    let ccw=cx.vm.truthy(arg(a,count));
    let rule=if matches!(k,"fill"|"clip") && !a.is_empty() && &*cx.to_string(a[0])?=="evenodd" {FillRule::EvenOdd} else {FillRule::NonZero};
    let (vm, h) = host_parts(cx)?;
    if (k=="arc" && z<0.)||(k=="arcTo" && v<0.)||(k=="ellipse" && (z<0. || w<0.)) {
        return Err(h.dom_exception(vm,"IndexSizeError","Negative radius"))
    }
    let s=h.canvases.get_mut(&n).unwrap();
    match k {
        "reset"=>s.reset(),"save"=>s.save(),"beginPath"=>s.begin_path(),"closePath"=>s.close_path(),
        "restore"=>if !s.restore() {return Err(h.dom_exception(vm,"InvalidStateError","restore() cannot close a layer"))},
        "resetTransform"=>s.reset_transform(),"moveTo"=>s.move_to(x,y),"lineTo"=>s.line_to(x,y),"translate"=>s.translate(x,y),
        "scale"=>s.scale(x,y),"rotate"=>s.rotate(x),"transform"=>s.transform([x,y,z,w,v,u]),
        "setTransform"=>s.set_transform([x,y,z,w,v,u]),"clearRect"=>s.clear_rect(x,y,z,w),"fillRect"=>s.fill_rect(x,y,z,w),
        "strokeRect"=>s.stroke_rect(x,y,z,w),"rect"=>s.rect(x,y,z,w),
        "roundRect"=>if let Some(radii)=radii {s.round_rect(x,y,z,w,radii)},
        "quadraticCurveTo"=>s.quadratic_curve_to(x,y,z,w),"bezierCurveTo"=>s.bezier_curve_to(x,y,z,w,v,u),
        "arc"=>s.arc(x,y,z,from,to,ccw),"arcTo"=>s.arc_to(x,y,z,w,v),"ellipse"=>s.ellipse(x,y,z,w,v,from,to,ccw),
        "fill"=>s.fill(rule),"stroke"=>s.stroke(),"clip"=>s.clip(rule),
        _=>unreachable!()
    }
    Ok(JsValue::UNDEFINED)
}
fn canvas_text(cx:&mut JsContext,t:JsValue,a:&[JsValue],op:&str)->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    let reads=matches!(op,"measure"|"shape");
    if a.len()<if reads {1} else {3} {return Err(cx.vm.type_error("Not enough arguments"))}
    let text=cx.to_string(arg(a,0))?;
    let (x,y)=if reads {(0.,0.)} else {(cx.to_number(arg(a,1))? as f32,cx.to_number(arg(a,2))? as f32)};
    let max=a.get(3).map(|&v|cx.to_number(v).map(|v|v as f32)).transpose()?;
    if !x.is_finite() || !y.is_finite() || max.is_some_and(|v|!v.is_finite()) {return Ok(JsValue::UNDEFINED)}
    let (vm, h) = host_parts(cx)?;
    let font=h.canvases[&n].state.font.clone();
    let (rtl,turkic,faces)=(inherited_rtl(h,n),inherited_turkic(h,n),h.canvas_text_faces(&font,&text));
    let s=h.canvases.get_mut(&n).unwrap();
    (s.inherited_rtl,s.inherited_turkic,s.faces)=(rtl,turkic,faces);
    let class=match op {
        "measure"=>HostClass::TextMetrics,"shape"=>HostClass::ShapedText,
        _=>{s.draw_text(&text,x,y,max,op=="stroke");return Ok(JsValue::UNDEFINED)}
    };
    let style=s.text_style();
    Ok(crate::text_metrics_js::measured(vm,h,style,&text,class))
}
/// The `dir` the canvas element inherits: its own or its nearest ancestor's.
fn inherited_rtl(h:&WebHost,n:NodeId)->bool {
    std::iter::successors(Some(n),|&n|h.page.dom.parent(n))
        .find_map(|n|h.page.dom.element_data(n)?.attr("dir"))
        .is_some_and(|v|v.eq_ignore_ascii_case("rtl"))
}
fn inherited_turkic(h:&WebHost,n:NodeId)->bool {
    std::iter::successors(Some(n),|&n|h.page.dom.parent(n))
        .find_map(|n|h.page.dom.element_data(n)?.attr("lang"))
        .is_some_and(bitmap::turkic)
}
fn image_len(cx:&mut JsContext,w:u32,h:u32)->JsResult<usize> {
    if w==0 || h==0 {return with_host(cx,|vm,h|Err(h.dom_exception(vm,"IndexSizeError","Empty image dimensions")))}
    let pixels=(w as usize).checked_mul(h as usize).filter(|v|*v<=bitmap::MAX_CANVAS_PIXELS)
        .ok_or_else(||cx.vm.range_error("ImageData exceeds canvas pixel limit"))?;
    Ok(pixels*4)
}
/// Whether `v` is the pixel array of an `rgba-unorm8` (`Some(false)`) or `rgba-float16`
/// (`Some(true)`) `ImageData`.
fn pixel_array(vm:&Vm,v:JsValue)->Option<(bool,usize)> {
    let info=vm.typed_array_info(v.as_obj()?)?;
    match info.kind {
        TypedArrayKind::Uint8Clamped=>Some((false,info.len)),
        TypedArrayKind::Float16=>Some((true,info.len)),
        _=>None,
    }
}
/// An `ImageData`'s internal slots, in the order its accessors name them.
const IMAGE_SLOTS:[&str;5]=["data","width","height","colorSpace","pixelFormat"];
fn image_attribute(cx:&mut JsContext,t:JsValue,slot:usize)->JsResult<JsValue> {
    if image_class(&cx.vm,t).is_none() {return Err(cx.vm.type_error("Illegal invocation"))}
    Ok(internal(&cx.vm,t,slot))
}
/// An `ImageData` argument's size, pixel array and colour space.
fn image_data(cx:&mut JsContext,v:JsValue)->JsResult<(u32,u32,JsValue,ColorSpace)> {
    match image_parts(&cx.vm,v) {
        Some((data,w,height,space))=>Ok((w,height,data,space)),
        None=>Err(cx.vm.type_error("Expected an ImageData")),
    }
}
/// WebIDL `[EnforceRange] long`.
fn long(cx:&mut JsContext,v:JsValue)->JsResult<i32> {
    let n=cx.to_number(v)?.trunc();
    if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&n) {return Err(cx.vm.type_error("Value is outside the long range"))}
    Ok(n as i32)
}
fn image_object(cx:&mut JsContext,w:u32,h:u32,data:JsValue,space:ColorSpace)->JsResult<JsValue> {
    let float=pixel_array(&cx.vm,data).is_some_and(|(float,_)|float);
    with_host(cx,|vm,host|Ok(image_wrapper(vm,host,w,h,data,space,float)))
}
/// A new `ImageData` over `data`, the bytes of its pixel format; `None` is transparent black.
fn new_image(cx:&mut JsContext,w:u32,h:u32,data:Option<Vec<u8>>,space:ColorSpace,float:bool)->JsResult<JsValue> {
    let len=image_len(cx,w,h)?;
    let bytes=if float {len*2} else {len};
    cx.vm.check_alloc(bytes)?;
    let buffer=cx.vm.new_array_buffer(data.unwrap_or_else(||vec![0;bytes]));
    let kind=if float {TypedArrayKind::Float16} else {TypedArrayKind::Uint8Clamped};
    let array=cx.vm.alloc_typed_array(kind, buffer, 0, len);
    image_object(cx,w,h,JsValue::from_obj(array),space)
}
/// The `pixelFormat` member of an `ImageDataSettings`, when it has one: whether it is float.
fn pixel_format(cx:&mut JsContext,settings:JsValue)->JsResult<Option<bool>> {
    if !settings.is_object() {return Ok(None)}
    let value=cx.get_named(settings,"pixelFormat")?;
    if value.is_undefined() {return Ok(None)}
    match &*cx.to_string(value)? {
        "rgba-unorm8"=>Ok(Some(false)),
        "rgba-float16"=>Ok(Some(true)),
        _=>Err(cx.vm.type_error("Unknown pixelFormat")),
    }
}
/// `new ImageData(sw, sh, settings?)` and `new ImageData(data, sw, sh?, settings?)`.
fn image_ctor(cx:&mut JsContext,_:JsValue,a:&[JsValue])->JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {return Err(cx.vm.type_error("ImageData requires new"))}
    if a.len()<2 {return Err(cx.vm.type_error("ImageData requires at least two arguments"))}
    if let Some((float,len))=pixel_array(&cx.vm,a[0]) {
        let w=cx.to_uint32(a[1])?;
        let h=if arg(a,2).is_undefined() {None} else {Some(cx.to_uint32(a[2])?)};
        let space=color_space(cx,arg(a,3),ColorSpace::Srgb)?;
        if pixel_format(cx,arg(a,3))?.unwrap_or(false)!=float {
            return with_host(cx,|vm,h|Err(h.dom_exception(vm,"InvalidStateError","Pixel storage does not match pixelFormat")))
        }
        if len==0 || len%4!=0 {
            return with_host(cx,|vm,h|Err(h.dom_exception(vm,"InvalidStateError","Pixel storage is not a whole number of pixels")))
        }
        let pixels=len/4;
        let fits=w!=0 && pixels%w as usize==0 && h.is_none_or(|h|h as usize==pixels/w as usize);
        if !fits {
            return with_host(cx,|vm,h|Err(h.dom_exception(vm,"IndexSizeError","Pixel storage does not match dimensions")))
        }
        return image_object(cx,w,(pixels/w as usize) as u32,a[0],space)
    }
    let w=cx.to_uint32(a[0])?;let h=cx.to_uint32(a[1])?;
    let space=color_space(cx,arg(a,2),ColorSpace::Srgb)?;
    let float=pixel_format(cx,arg(a,2))?.unwrap_or(false);
    new_image(cx,w,h,None,space,float)
}
fn get_image(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    if a.len()<4 {return Err(cx.vm.type_error("getImageData requires a rectangle"))}
    let x=long(cx,a[0])?;let y=long(cx,a[1])?;
    let sw=long(cx,a[2])?;let sh=long(cx,a[3])?;
    let (w,h)=(sw.unsigned_abs(),sh.unsigned_abs());
    let len=image_len(cx,w,h)?;cx.vm.check_alloc(len)?;
    let fallback=context_space(cx,n)?;
    let space=color_space(cx,arg(a,4),fallback)?;
    let float=pixel_format(cx,arg(a,4))?.unwrap_or(false);
    let data=with_host(cx,|vm,h|{
        not_in_layer(vm,h,n)?;
        let s=&h.canvases[&n];
        if !s.origin_clean {return Err(h.dom_exception(vm,"SecurityError","The canvas has been tainted by cross-origin data."))}
        let (x,y)=(x.saturating_add(sw.min(0)),y.saturating_add(sh.min(0)));
        let h=sh.unsigned_abs();
        // The bitmap's own bytes, where it stores what is asked for.
        let stored=space==ColorSpace::Srgb && !float && s.attributes.bytes_per_pixel()==4;
        Ok(if stored {s.get_image_data(x,y,w,h)} else {
            let floats=s.get_image_floats(x,y,w,h,space);
            if float {floats.iter().flat_map(|&v|bitmap::f32_to_half(v).to_le_bytes()).collect()}
            else {floats.iter().map(|&v|(v.clamp(0.,1.)*255.).round() as u8).collect()}
        })
    })?;
    new_image(cx,w,h,Some(data),space,float)
}
fn put_image(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    if a.len()<3 || (4..7).contains(&a.len()) {return Err(cx.vm.type_error("putImageData takes 3 or 7 arguments"))}
    let image=a[0];
    let (w,h,data,space)=image_data(cx,image)?;
    let dx=long(cx,a[1])?;let dy=long(cx,a[2])?;
    let mut dirty=[0,0,w as i32,h as i32];
    if a.len()>3 {for (i,v) in dirty.iter_mut().enumerate() {*v=long(cx,a[i+3])?;}}
    let len=image_len(cx,w,h)?;
    let (vm, host) = host_parts(cx)?;
    not_in_layer(vm,host,n)?;
    let float=pixel_array(vm,data).is_some_and(|(float,_)|float);
    let Some(data)=vm.as_bytes_view(data).filter(|b|b.len()==if float {len*2} else {len}) else {
        return Err(host.dom_exception(vm,"InvalidStateError","Invalid ImageData storage"))
    };
    let s=host.canvases.get_mut(&n).unwrap();
    // The rows of the dirty rectangle: all of it, or one call a row.
    let (x,y,width,height)=(dirty[0],dirty[1],dirty[2],dirty[3]);
    let (x0,x1)=(x.saturating_add(width.min(0)).max(0),x.saturating_add(width.max(0)).min(w as i32));
    let (y0,y1)=(y.saturating_add(height.min(0)).max(0),y.saturating_add(height.max(0)).min(h as i32));
    if x1<=x0 || y1<=y0 {return Ok(JsValue::UNDEFINED)}
    let whole=(x0,y0,x1,y1)==(0,0,w as i32,h as i32);
    let row_len=(x1-x0) as usize*4;
    let row_at=|row:i32|(row as usize*w as usize+x0 as usize)*4;
    let (left,across)=(dx.saturating_add(x0),(x1-x0) as u32);
    if float || space!=ColorSpace::Srgb {
        let floats:Vec<f32>=if float {
            data.chunks_exact(2).map(|b|bitmap::half_to_f32(u16::from_le_bytes([b[0],b[1]]))).collect()
        } else {
            data.iter().map(|&v|f32::from(v)/255.).collect()
        };
        if whole {s.put_image_floats(dx,dy,w,h,&floats,space);}
        else {for row in y0..y1 {
            let at=row_at(row);
            s.put_image_floats(left,dy.saturating_add(row),across,1,&floats[at..at+row_len],space);
        }}
    } else if whole {
        s.put_image_data(dx,dy,w,h,&data);
    } else {
        for row in y0..y1 {
            let at=row_at(row);
            s.put_image_data(left,dy.saturating_add(row),across,1,&data[at..at+row_len]);
        }
    }
    Ok(JsValue::UNDEFINED)
}
