//! `fillStyle`, `strokeStyle`, `shadowColor`, `CanvasGradient` and `CanvasPattern` bindings.
#![forbid(unsafe_code)]
use super::*;
use crate::canvas2d::{to_oklab,Bases,CanvasGradientData,PaintKind,PaintStyle,Pattern,Pixels};
use makepad_web_css::LineHeight;
use makepad_web_types::Color;
use std::cell::RefCell;
use std::rc::Rc;

/// Whether the context value `t` draws for an `OffscreenCanvas`, which has no element style.
pub(super) fn is_offscreen(cx:&JsContext,t:JsValue)->bool {internal(cx.vm,t,0).is_object()}

/// The computed style of element `n`, up to date; `None` when it is in no document.
fn connected_style(h:&mut WebHost,n:NodeId)->Option<makepad_web_css::ComputedStyle> {
    if !h.page.dom.is_connected(h.owner_document(n),n) {return None}
    h.update_animated_styles();
    crate::cssom_js::element_style(h,n)
}
/// What the relative units of `ctx.font` on canvas `n` resolve against.
pub(super) fn font_bases(h:&mut WebHost,n:NodeId,offscreen:bool)->Bases {
    let sizes=|style:Option<makepad_web_css::ComputedStyle>,size:f32|{
        let size=style.as_ref().map_or(size,|s|s.inherited.font_size);
        let line=match style.map(|s|s.inherited.line_height) {
            Some(LineHeight::Number(factor))=>factor*size,
            Some(LineHeight::Px(px))=>px,
            Some(LineHeight::Normal)|None=>1.2*size,
        };
        (size,line)
    };
    let (em,lh)=sizes((!offscreen).then(||connected_style(h,n)).flatten(),10.);
    let doc=h.owner_document(n);
    let root=h.page.dom.children(doc).find(|&c|h.page.dom.element_data(c).is_some());
    let (rem,rlh)=sizes(root.and_then(|root|connected_style(h,root)),16.);
    Bases{em,lh,rem,rlh}
}

/// Units that need an element's style, which an `OffscreenCanvas` colour does not have.
fn needs_style(css:&str)->bool {
    use makepad_web_css::tokenizer::{tokenize,Token};
    tokenize(css).iter().any(|t|matches!(t,Token::Dimension{unit,..}
        if ["em","rem","ex","rex","ch","rch","ic","ric","lh","rlh","cap","rcap"].iter().any(|u|unit.eq_ignore_ascii_case(u))))
}
/// A colour assigned to canvas `n`, and its text where it does not read back as hex or
/// `rgba()`. `currentcolor` is the element's computed `color` as of this assignment.
pub(super) fn parse_canvas_color(h:&mut WebHost,n:NodeId,offscreen:bool,css:&str)->Option<(Color,Option<Rc<str>>)> {
    let lower=css.trim().to_ascii_lowercase();
    if lower.contains("random(") || (offscreen && needs_style(css)) {return None}
    let resolved;
    let mut source=css;
    if lower.contains("currentcolor") {
        let c=(!offscreen).then(||connected_style(h,n)).flatten().map_or(Color::BLACK,|s|s.inherited.color);
        resolved=lower.replace("currentcolor",&format!("rgb({} {} {} / {})",c.r,c.g,c.b,f32::from(c.a)/255.));
        source=&resolved;
    }
    let color=makepad_web_css::values::parse_color_str(source)?;
    // These functions keep their own notation; the value parsed, so it is one declaration.
    // Mixed and relative colours read back as their computed `color()`.
    let text=if lower.starts_with("color-mix(") || lower.contains("from ") {
        Some(computed_color(h,source)).filter(|s|!s.starts_with("rgb"))
    } else {
        ["color(","lab(","lch(","oklab(","oklch("].iter().any(|f|lower.starts_with(f))
            .then(||makepad_web_css::get_inline_property(&format!("color:{source}"),"color"))
    };
    Some((color,text.filter(|s|!s.is_empty()).map(Rc::from)))
}
fn computed_color(h:&WebHost,css:&str)->String {
    let decls=makepad_web_css::parse_inline_style(&format!("color:{css}"));
    let (style,_)=h.engine.compute_keyframe_style(&Default::default(),None,&decls,h.media_ctx());
    makepad_web_css::serialize_computed_property(&style,None,None,Default::default(),"color")
}
pub(super) fn serialize_color(c:Color)->String {
    if c.a==255 {return format!("#{:02x}{:02x}{:02x}",c.r,c.g,c.b)}
    // The shortest of two or three decimals that gives the same byte back (CSSOM §6.7.2).
    let a=f64::from(c.a)/255.;
    let two=(a*100.).round()/100.;
    let a=if (two*255.).round()==f64::from(c.a) {two} else {(a*1000.).round()/1000.};
    format!("rgba({}, {}, {}, {a})",c.r,c.g,c.b)
}
/// The text a colour attribute is given; a `{r, g, b, a?}` object (components in `0..1`)
/// becomes the `rgb()` it names.
pub(super) fn color_text(cx:&mut JsContext,v:JsValue)->JsResult<String> {
    let text=cx.to_string(v)?;
    if !v.is_object() {return Ok(text.to_string())}
    let class=if text.is_empty() {
        let constructor=cx.get_named(v,"constructor")?;
        if !constructor.is_object() {return Ok(String::new())}
        let name=cx.get_named(constructor,"name")?;
        cx.to_string(name)?.to_string()
    } else {String::new()};
    if let Some((function,keys))=typed_color(&class) {
        let mut channels=[String::new(),String::new(),String::new(),String::new()];
        for (slot,key) in channels.iter_mut().zip([keys[0],keys[1],keys[2],"alpha"]) {
            let value=cx.get_named(v,key)?;
            *slot=cx.to_string(value)?.to_string();
        }
        let [x,y,z,alpha]=channels;
        return Ok(format!("{function}({x} {y} {z} / {alpha})"))
    }
    if &*text!="[object Object]" {return Ok(text.to_string())}
    let mut channels=[0.,0.,0.,1.];
    for (slot,key) in channels.iter_mut().zip(["r","g","b","a"]) {
        let value=cx.get_named(v,key)?;
        if value.is_undefined() {
            if key!="a" {return Ok(text.to_string())}
            continue;
        }
        let value=cx.to_number(value)?;
        *slot=if value.is_nan() {0.} else {value.clamp(0.,1.)};
    }
    let [r,g,b,a]=channels;
    Ok(format!("rgba({}, {}, {}, {a})",(r*255.).round(),(g*255.).round(),(b*255.).round()))
}

/// The CSS function and channel names of a Typed OM colour class.
fn typed_color(class:&str)->Option<(&'static str,[&'static str;3])> {
    Some(match class {
        "CSSRGB"=>("rgb",["r","g","b"]),
        "CSSHSL"=>("hsl",["h","s","l"]),
        "CSSHWB"=>("hwb",["h","w","b"]),
        "CSSLab"=>("lab",["l","a","b"]),
        "CSSLCH"=>("lch",["l","c","h"]),
        "CSSOKLab"=>("oklab",["l","a","b"]),
        "CSSOKLCH"=>("oklch",["l","c","h"]),
        _=>return None,
    })
}

/// Whether a colour's syntax is one the legacy sRGB forms can't express.
fn is_modern_color(text:&str)->bool {
    let text=text.to_ascii_lowercase();
    ["color(","color-mix(","lab(","lch(","from "].iter().any(|s|text.contains(s))
}

/// Allocates the script object of a gradient or pattern.
fn new_paint(vm:&mut Vm,h:&mut WebHost,proto:&str,data:CanvasGradientData)->JsValue {
    let id=h.fresh_id();
    let proto=h.proto(vm,proto);
    let obj=h.alloc_with_proto(vm,HostClass::CanvasGradient,proto,id,vec![]);
    h.gradients.insert(id,(obj.as_obj().unwrap(),Rc::new(RefCell::new(data))));
    obj
}
/// `createLinearGradient`, `createRadialGradient` and `createConicGradient`.
pub(super) fn create_gradient(cx:&mut JsContext,t:JsValue,a:&[JsValue],key:&str,count:usize)->JsResult<JsValue> {
    with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    if a.len()<count {return Err(cx.vm.type_error("Not enough arguments"))}
    let mut v=[0.;6];
    for (slot,i) in v.iter_mut().zip(0..count) {
        let n=cx.to_number(a[i])?;
        *slot=n as f32;
        if !n.is_finite() {return Err(cx.vm.type_error("Gradient arguments must be finite"))}
    }
    let [a0,a1,a2,a3,a4,a5]=v;
    let (vm, h) = host_parts(cx)?;
    let kind=match key {
        "createLinearGradient"=>PaintKind::Linear{x0:a0,y0:a1,x1:a2,y1:a3},
        "createConicGradient"=>PaintKind::Conic{angle:a0,x:a1,y:a2},
        _=>{
            if a2<0. || a5<0. {return Err(h.dom_exception(vm,"IndexSizeError","Negative radius"))}
            PaintKind::Radial{x0:a0,y0:a1,r0:a2,x1:a3,y1:a4,r1:a5}
        }
    };
    Ok(new_paint(vm,h,"CanvasGradient",CanvasGradientData{kind,stops:vec![],oklab:vec![]}))
}
pub(super) fn add_stop(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    let id=with_host(cx,|vm,h|h.receiver_id(vm,t,HostClass::CanvasGradient))?;
    if a.len()<2 {return Err(cx.vm.type_error("addColorStop requires an offset and a color"))}
    let offset=cx.to_number(a[0])?;
    if !offset.is_finite() {return Err(cx.vm.type_error("Gradient stop offset must be finite"))}
    let text=cx.to_string(a[1])?;
    let (vm, h) = host_parts(cx)?;
    if h.gradients[&id].1.borrow().pattern().is_some() {return Err(vm.type_error("Expected a CanvasGradient"))}
    if !(0.0..=1.).contains(&offset) {return Err(h.dom_exception(vm,"IndexSizeError","Invalid gradient stop offset"))}
    let color=makepad_web_css::values::parse_color_str(&text).ok_or_else(||h.dom_exception(vm,"SyntaxError","Invalid stop color"))?;
    let mut g=h.gradients[&id].1.borrow_mut();
    let offset=offset as f32;
    if g.stops.len()<bitmap::MAX_GRADIENT_STOPS {
        let at=g.stops.partition_point(|(pos,_)|*pos<=offset);g.stops.insert(at,(offset,color));
        if !g.oklab.is_empty() {
            g.oklab.insert(at,to_oklab(color));
        } else if is_modern_color(&text) {
            g.oklab=g.stops.iter().map(|s|to_oklab(s.1)).collect();
        }
    }
    Ok(JsValue::UNDEFINED)
}

/// Physical pixels and the intrinsic coordinate system used by canvas operations.
pub(crate) struct Source {
    pub size:(u32,u32),
    pub intrinsic:(f32,f32),
    pub pixels:Pixels,
    pub clean:bool,
}
impl Source {
    fn new(w:u32,ht:u32,pixels:Pixels,clean:bool)->Self {
        Self {size:(w,ht),intrinsic:(w as f32,ht as f32),pixels,clean}
    }
}

/// The source of the `drawImage` onto canvas `into` about to run, pinned at the call: a GPU
/// canvas `into` can sample in place comes with no pixels (`into` holds it as its
/// `gpu_image`), and `into` gets its GPU surface ahead of a draw worth running there.
pub(crate) fn image_source(cx:&mut JsContext,v:JsValue,into:NodeId)->JsResult<Option<Source>> {
    let source=source_of(cx,v,into,true)?;
    if let Some(s)=source.as_ref().filter(|s|!matches!(&s.pixels,Pixels::Srgb8(rgba) if rgba.is_empty())) {
        let pixels=s.size.0 as f32*s.size.1 as f32;
        with_host(cx,|_,h|{crate::gpu_bridge::prepare_gpu_image(h,into,pixels);Ok(())})?;
    }
    Ok(source)
}
/// The pixels of any `CanvasImageSource`, for a picture kept past the call. `Ok(None)` for
/// one that has none yet; a broken or closed one, or a canvas without a bitmap, is an
/// `InvalidStateError`. `into` is the canvas drawn on, whose `image-orientation` an `<img>`
/// honours.
pub(crate) fn image_pixels(cx:&mut JsContext,v:JsValue,into:NodeId)->JsResult<Option<Source>> {source_of(cx,v,into,false)}
fn source_of(cx:&mut JsContext,v:JsValue,into:NodeId,pin:bool)->JsResult<Option<Source>> {
    let (vm, h) = host_parts(cx)?;
    if let Some(s)=h.canvases.get_mut(&into) {s.gpu_image=None;}
    if let Some((w,ht,mut rgba,clean))=crate::webcodecs_js::bitmap_rgba(vm,h,v) {
        if let Some(image)=crate::webcodecs_js::bitmap_wide(vm,h,v) {return Ok(Some(Source::new(w,ht,Pixels::Wide(image),clean)))}
        // A premultiplied bitmap draws the colors it was made from.
        if crate::webcodecs_js::bitmap_premultiplied(vm,h,v)==Some(true) {unpremultiply(&mut rgba);}
        return Ok(Some(Source::new(w,ht,Pixels::Srgb8(rgba),clean)))
    }
    if crate::offscreen_js::bitmap_open(vm,h,v)==Some(false) || crate::webcodecs_js::is_closed_frame(vm,h,v) {
        return Err(h.dom_exception(vm,"InvalidStateError","The image source is closed"))
    }
    if crate::offscreen_js::detached(vm,h,v) {
        return Err(h.dom_exception(vm,"InvalidStateError","The OffscreenCanvas was transferred"))
    }
    let v=crate::offscreen_js::surface(vm,h,v).unwrap_or(v);
    let Some(id)=h.try_id(vm,v,HostClass::Node) else {return Err(vm.type_error("Unsupported image source"))};
    let Some(n)=std::num::NonZeroU32::new(id as u32).map(makepad_web_dom::NodeId) else {return Err(vm.type_error("Unsupported image source"))};
    let Some(data)=h.page.dom.element_data(n) else {return Err(vm.type_error("Unsupported image source"))};
    if data.is_html("canvas") {
        let (w,ht)=crate::offscreen_js::backing_dimensions(&h.page.pictures,n,data);
        if w==0 || ht==0 {return Err(h.dom_exception(vm,"InvalidStateError","The source canvas is empty"))}
        if h.canvases.get(&n).is_some_and(|s|s.has_open_layers()) {
            return Err(h.dom_exception(vm,"InvalidStateError","The source canvas has open layers"))
        }
        let clean=crate::gpu_bridge::canvas_origin_clean(h,n);
        if pin && crate::gpu_bridge::pin_gpu_canvas(h,n,into,clean) {
            let s=&h.canvases[&n];
            return Ok(Some(Source::new(s.width,s.height,Pixels::Srgb8(Vec::new()),clean)))
        }
        if let Some(s)=h.canvases.get(&n) {return Ok(Some(Source::new(s.width,s.height,s.source_pixels(),clean)))}
        let (w,ht,rgba)=crate::gpu_bridge::readback(h,n).unwrap_or_else(||(w,ht,vec![0;w as usize*ht as usize*4]));
        return Ok(Some(Source::new(w,ht,Pixels::Srgb8(rgba),clean)))
    }
    if data.is_html("video") {
        let clean=crate::gpu_bridge::video_clean(h,n);
        let Some(frame)=h.media_playback.video_frame(n) else {return Ok(None)};
        let (w,ht)=frame.display_size();
        if pin && w>0 && ht>0 && frame.orientation==Default::default()
            && matches!(frame.layout,makepad_web_types::media::VideoPixelLayout::GpuBiplanarNv12|makepad_web_types::media::VideoPixelLayout::CpuNv12) {
            crate::gpu_bridge::prepare_gpu_image(h,into,w as f32*ht as f32);
            if let Some(dst)=h.canvases.get_mut(&into).filter(|dst|dst.takes_gpu_image() && dst.wants_gpu_image(w as f32*ht as f32)) {
                dst.gpu_image=Some(crate::canvas2d::GpuImage::Video{frame,clean});
                return Ok(Some(Source::new(w,ht,Pixels::Srgb8(Vec::new()),clean)))
            }
        }
        return Ok(makepad_web_paint::software::video_frame_to_display_rgba8(&frame)
            .map(|(w,ht,rgba)|Source::new(w,ht,Pixels::Srgb8(rgba),clean)))
    }
    let svg_image=data.tag=="image" && !data.is_html("image");
    // One that names nothing, or is not connected, has no pixels to draw.
    if !data.is_html("img") && !svg_image {return Err(vm.type_error("Unsupported image source"))}
    let Some(idx)=crate::webcodecs_js::picture_index(h,n) else {return Ok(None)};
    let stored=h.page.pictures.exif.contains_key(&idx) && {
        h.update_animated_styles();
        crate::cssom_js::element_style(h,into).is_some_and(|s|
            s.inherited.image_orientation()==makepad_web_css::ImageOrientation::None)
    };
    let picture=crate::webcodecs_js::picture_pixels(vm,h,n,stored,None)?;
    let wide=h.canvases.get(&into).is_some_and(|s|s.attributes.bytes_per_pixel()>4);
    Ok(picture.map(|(w,ht,rgba,clean)|{
        let pixels=match wide.then(||crate::webcodecs_js::wide_picture(h,n,w,ht,&rgba,stored)).flatten() {
            Some(image)=>Pixels::Wide(std::sync::Arc::new(image)),
            None=>Pixels::Srgb8(rgba),
        };
        let mut source=Source::new(w,ht,pixels,clean);
        let pictures=&h.page.pictures;
        if let Some(crate::tree_build::ImageState::Raster{size,..})=pictures.states.get(idx) {
            let size=pictures.density_scaled(n,*size);
            source.intrinsic=if stored && matches!(pictures.exif.get(&idx),Some(5..=8)) {
                (size.height,size.width)
            } else {(size.width,size.height)};
        }
        source
    }))
}
fn unpremultiply(rgba:&mut [u8]) {
    for pixel in rgba.chunks_exact_mut(4) {
        let alpha=u16::from(pixel[3]);
        for color in &mut pixel[..3] {
            *color=(u16::from(*color)*255+alpha/2).checked_div(alpha).unwrap_or(0).min(255) as u8;
        }
    }
}
pub(super) fn create_pattern(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    if a.len()<2 {return Err(cx.vm.type_error("createPattern requires an image and a repetition"))}
    let repetition=if a[1].is_null() {String::new()} else {cx.to_string(a[1])?.to_string()};
    with_host(cx,|vm,h|not_in_layer(vm,h,n))?;
    let source=image_pixels(cx,a[0],n)?;
    let (vm, h) = host_parts(cx)?;
    let (repeat_x,repeat_y)=match repetition.as_str() {
        ""|"repeat"=>(true,true),"repeat-x"=>(true,false),"repeat-y"=>(false,true),"no-repeat"=>(false,false),
        _=>return Err(h.dom_exception(vm,"SyntaxError","Unknown pattern repetition")),
    };
    let Some(Source{size:(width,height),intrinsic,pixels,clean:origin_clean})=source else {return Ok(JsValue::NULL)};
    let (rgba,wide)=match pixels {
        Pixels::Srgb8(rgba)=>(rgba,None),
        Pixels::Wide(image)=>(image.srgb8(),Some(image)),
    };
    if width==0 || height==0 || rgba.len()<width as usize*height as usize*4 {return Ok(JsValue::NULL)}
    let bytes=rgba.len()+wide.as_ref().map_or(0,|image|image.rgba.len()*4);
    vm.check_alloc(bytes)?;
    vm.heap.note_alloc(bytes);
    let scale=(width as f32/intrinsic.0,height as f32/intrinsic.1);
    let pattern=Pattern{width,height,scale,rgba:Rc::new(rgba),wide,repeat_x,repeat_y,transform:[1.,0.,0.,1.,0.,0.],origin_clean};
    Ok(new_paint(vm,h,"CanvasPattern",CanvasGradientData{kind:PaintKind::Pattern(pattern),stops:vec![],oklab:vec![]}))
}
/// `CanvasPattern.setTransform(DOMMatrix2DInit)`; a non-finite entry leaves it as it is.
fn pattern_transform(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    let id=with_host(cx,|vm,h|{
        let id=h.receiver_id(vm,t,HostClass::CanvasGradient)?;
        if h.gradients[&id].1.borrow().pattern().is_none() {return Err(vm.type_error("Expected a CanvasPattern"))}
        Ok(id)
    })?;
    let entries=crate::cssom_extra::geometry::call_hook(cx,"fixup2D",&[arg(a,0)])?;
    let mut m=[0.;6];
    for (i,v) in m.iter_mut().enumerate() {let e=cx.get_index(entries,i)?;*v=cx.to_number(e)? as f32;}
    if !m.iter().all(|v|v.is_finite()) {return Ok(JsValue::UNDEFINED)}
    let (_, h) = host_parts(cx)?;
    if let PaintKind::Pattern(p)=&mut h.gradients[&id].1.borrow_mut().kind {p.transform=m;}
    Ok(JsValue::UNDEFINED)
}
pub(super) fn assign_style(cx:&mut JsContext,t:JsValue,n:NodeId,key:&str,v:JsValue)->JsResult<JsValue> {
    let shared=with_host(cx,|vm,h|Ok(h.try_id(vm,v,HostClass::CanvasGradient)))?;
    let text=if shared.is_none() {color_text(cx,v)?} else {String::new()};
    let offscreen=is_offscreen(cx,t);
    let (_, h) = host_parts(cx)?;
    let style=match shared {
        Some(id)=>Some(PaintStyle::Object(id,h.gradients[&id].1.clone())),
        None=>parse_canvas_color(h,n,offscreen,&text).map(|(c,text)|PaintStyle::Color(c,text)),
    };
    let Some(s)=h.canvases.get_mut(&n).map(|s|&mut s.state) else {return Ok(JsValue::UNDEFINED)};
    match (key,style) {
        ("fillStyle",Some(style))=>s.fill_style=style,
        ("strokeStyle",Some(style))=>s.stroke_style=style,
        ("shadowColor",Some(PaintStyle::Color(c,text)))=>(s.shadow_color,s.shadow_text)=(c,text),
        _=>{}
    }
    Ok(JsValue::UNDEFINED)
}
pub(super) fn install(vm:&mut Vm,h:&mut WebHost,context:ObjId) {
    method(vm,h.bootstrap_root_proto("CanvasGradient"),"addColorStop",2,add_stop);
    let pattern=crate::messaging_js::define_interface(vm,h,"CanvasPattern","",crate::messaging_js::illegal);
    method(vm,pattern,"setTransform",0,pattern_transform);
    method(vm,context,"createPattern",2,create_pattern);
}
