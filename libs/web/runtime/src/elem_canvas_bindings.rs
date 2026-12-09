#![forbid(unsafe_code)]
//! HTMLCanvasElement, CanvasRenderingContext2D and ImageData bindings.
use super::*;
use crate::canvas2d::{self as bitmap, CanvasFont,CanvasGradientData,CanvasSurface,FillRule,GradientKind,
    LineCap,LineJoin,PaintStyle,TextAlign,TextBaseline};
use makepad_js::object::TypedArrayKind;
use makepad_web_types::{CanvasHandle,Color};

pub(super) fn canvas_attr_changed(h:&mut WebHost,n:NodeId,key:&str) {
    if !matches!(key,"width"|"height") {return}
    if let Some(data)=h.page.dom.element_data(n).filter(|e|e.is_html("canvas")) {
        let (w,hgt)=bitmap::canvas_dimensions(data);
        if let Some(s)=h.canvases.get_mut(&n) {s.resize(w,hgt);} else {crate::gpu_bridge::resize(h,n,w,hgt);}
        h.dirty.layout=true;
    }
}
pub(crate) fn upload_canvases(h:&mut WebHost,events:&mut crate::session::Events) {
    // A canvas of an active frame's document draws as well as one of the page's.
    let live:Vec<NodeId>=h.canvases.iter().filter(|(_,s)|s.dirty).map(|(&n,_)|n).filter(|&n|h.is_in_active_doc(n)).collect();
    for node in live {
        let Some(s)=h.canvases.get_mut(&node) else {continue};
        let resource=if s.width==0 || s.height==0 {crate::ResourceOp::RemoveCanvas{handle:s.handle}}
            else {crate::ResourceOp::PutCanvasRgba{handle:s.handle,width:s.width,height:s.height,rgba:s.rgba.clone()}};
        events.push(crate::RuntimeEvent::Resource(resource));s.dirty=false;
    }
}
fn canvas_side(cx:&mut JsContext,t:JsValue,key:&str,value:Option<JsValue>)->JsResult<JsValue> {
    let v=value.map(|v|cx.to_uint32(v)).transpose()?;
    let result=with_host(cx,|vm,h|{
        let n=h.node(vm,t,HostClass::Node)?;
        let data=h.page.dom.element_data(n).filter(|e|e.is_html("canvas")).ok_or_else(||vm.type_error("Expected canvas"))?;
        if let Some(v)=v {
            h.page.dom.set_attr(n,key,&v.to_string());changed(h,n,key);Ok(JsValue::UNDEFINED)
        } else {
            let (w,height)=bitmap::canvas_dimensions(data);
            Ok(JsValue::number(f64::from(if key=="width" {w} else {height})))
        }
    })?;
    if v.is_some() {mutated(cx,result)} else {Ok(result)}
}
fn get_context(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    let kind=cx.to_string(arg(a,0))?;
    if &*kind!="2d" {return crate::gpu_bridge::get_context(cx,t,&kind,arg(a,1))}
    with_host(cx,|vm,h| {
        let n=h.node(vm,t,HostClass::Node)?;
        let data=h.page.dom.element_data(n).filter(|e|e.is_html("canvas")).ok_or_else(||vm.type_error("Expected canvas"))?;
        if h.gpu3d.has_context(n) {return Ok(JsValue::NULL)}
        if !h.canvases.contains_key(&n) {
            if h.canvases.len()>=bitmap::MAX_CANVASES_PER_PAGE {return Ok(JsValue::NULL)}
            let (w,height)=bitmap::canvas_dimensions(data);
            let handle=CanvasHandle(u64::from(n.0.get()));
            h.canvases.insert(n,CanvasSurface::new(handle,w,height));
            h.page.pictures.canvases.insert(n,handle);h.mark_layout_dirty_for(h.owner_document(n));
        }
        Ok(h.wrap_owner(vm,n,HostClass::CanvasContext2d,"CanvasRenderingContext2D"))
    })
}
pub(crate) fn install_canvas(vm:&mut Vm,h:&WebHost) {
    let el=h.protos["HTMLCanvasElement"];
    accessor(vm,el,"width",Some(|cx,t,_|canvas_side(cx,t,"width",None)),Some(|cx,t,a|canvas_side(cx,t,"width",Some(arg(a,0)))));
    accessor(vm,el,"height",Some(|cx,t,_|canvas_side(cx,t,"height",None)),Some(|cx,t,a|canvas_side(cx,t,"height",Some(arg(a,0)))));
    method(vm,el,"getContext",1,get_context);
    let ctx=h.protos["CanvasRenderingContext2D"];
    accessor(vm,ctx,"canvas",Some(|cx,t,_|with_host(cx,|vm,h| {
        let n=h.node(vm,t,HostClass::CanvasContext2d)?;Ok(h.wrap_node(vm,n))
    })),None);
    macro_rules! properties { ($($key:literal),+) => { $(accessor(vm,ctx,$key,Some(|cx,t,_|canvas_get(cx,t,$key)),
        Some(|cx,t,a|canvas_set(cx,t,$key,arg(a,0)))));+ }; }
    properties!("fillStyle","strokeStyle","globalAlpha","lineWidth","lineCap","lineJoin","miterLimit","lineDashOffset",
        "font","textAlign","textBaseline","shadowBlur","shadowColor","shadowOffsetX","shadowOffsetY");
    macro_rules! paths { ($($key:literal:$count:literal),+) => { $(method(vm,ctx,$key,$count,
        |cx,t,a|canvas_path(cx,t,a,$key,$count)));+ }; }
    paths!("save":0,"restore":0,"beginPath":0,"closePath":0,"resetTransform":0,"moveTo":2,"lineTo":2,
        "translate":2,"scale":2,"rotate":1,"transform":6,"setTransform":6,"clearRect":4,"fillRect":4,"strokeRect":4,
        "rect":4,"roundRect":4,"quadraticCurveTo":4,"bezierCurveTo":6,"arc":5,"arcTo":5,"ellipse":7,
        "fill":0,"stroke":0,"clip":0,"createLinearGradient":4,"createRadialGradient":6);
    method(vm,ctx,"fillText",3,|cx,t,a|canvas_text(cx,t,a,"fill"));
    method(vm,ctx,"strokeText",3,|cx,t,a|canvas_text(cx,t,a,"stroke"));
    method(vm,ctx,"measureText",1,|cx,t,a|canvas_text(cx,t,a,"measure"));
    method(vm,ctx,"setLineDash",1,set_dash);
    method(vm,ctx,"getLineDash",0,|cx,t,_|with_host(cx,|vm,h| {
        let n=h.node(vm,t,HostClass::CanvasContext2d)?;
        Ok(JsValue::from_obj(vm.new_array(h.canvases[&n].state.line_dash.iter().map(|v|JsValue::number(*v as f64)).collect())))
    }));
    method(vm,h.protos["CanvasGradient"],"addColorStop",2,add_stop);
    method(vm,ctx,"getImageData",4,get_image);
    method(vm,ctx,"putImageData",3,put_image);
    method(vm,ctx,"createImageData",2,|cx,t,a| {
        with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
        let (w,h)=if a.len()==1 && arg(a,0).as_obj().is_some() {image_size(cx,a[0])?}
            else {(cx.to_int32(arg(a,0))?.unsigned_abs(),cx.to_int32(arg(a,1))?.unsigned_abs())};
        new_image(cx,w,h,None)
    });
    let proto=h.protos["ImageData"];
    let ctor=vm.new_native_fn("ImageData",2,image_ctor,true);
    vm.define_value(ctor,makepad_js::Atom::PROTOTYPE,JsValue::from_obj(proto),PropFlags::NONE);
    field(vm,proto,"constructor",JsValue::from_obj(ctor));
    field(vm,vm.global,"ImageData",JsValue::from_obj(ctor));
}

fn canvas_length(token: &str) -> Option<f32> {
    for (unit,factor) in [("px",1.),("pt",96./72.),("rem",16.),("em",16.)] {
        if let Some(s) = token.strip_suffix(unit) {
            let px = s.parse::<f32>().ok()? * factor;
            return (px.is_finite() && px > 0.).then_some(px);
        }
    }
    None
}

fn canvas_font(css:&str)->Option<CanvasFont> {
    let mut before=true;
    let (mut size,mut bold,mut italic,mut mono,mut family)=(None,false,false,false,false);
    for token in css.split_ascii_whitespace() {
        let lower=token.to_ascii_lowercase();
        if before {
            let (size_token, line) = lower.split_once('/').map_or((lower.as_str(),None),|(s,l)| (s,Some(l)));
            if let Some(v) = canvas_length(size_token) {
                if let Some(l) = line {
                    let valid = l == "normal" || canvas_length(l).is_some()
                        || l.strip_suffix('%').unwrap_or(l).parse::<f32>().is_ok_and(|v| v.is_finite() && v > 0.);
                    if !valid { return None; }
                }
                size=Some(v.clamp(1.,512.));before=false;
            } else {match lower.as_str() {"bold"|"bolder"|"600"|"700"|"800"|"900"=>bold=true,"italic"|"oblique"=>italic=true,
                "normal"|"small-caps"|"100"|"200"|"300"|"400"|"500"=>{},_=>return None}}
        } else {family=true;mono|=lower.contains("mono") || lower.contains("courier");}
    }
    let size_px=size?;
    family.then(||CanvasFont{raw:css.into(),size_px,bold,italic,mono})
}
fn canvas_color(c:Color)->String {
    if c.a==255 {format!("#{:02x}{:02x}{:02x}",c.r,c.g,c.b)}
    else {format!("rgba({}, {}, {}, {})",c.r,c.g,c.b,c.a as f32/255.)}
}
fn canvas_get(cx:&mut JsContext,t:JsValue,k:&str)->JsResult<JsValue> {
    with_host(cx,|vm,h| {
        let n=h.node(vm,t,HostClass::CanvasContext2d)?;
        let s=&h.canvases[&n].state;
        let number=|v:f32|JsValue::number(v as f64);
        Ok(match k {
            "fillStyle"|"strokeStyle"=>match if k=="fillStyle" {&s.fill_style} else {&s.stroke_style} {
                PaintStyle::Color(c)=>vm.new_string(&canvas_color(*c)),
                PaintStyle::Gradient(id,_)=>JsValue::from_obj(h.gradients[id].0),
            },
            "lineCap"=>vm.new_string(match s.line_cap {LineCap::Butt=>"butt",LineCap::Round=>"round",LineCap::Square=>"square"}),
            "lineJoin"=>vm.new_string(match s.line_join {LineJoin::Bevel=>"bevel",LineJoin::Round=>"round",LineJoin::Miter=>"miter"}),
            "font"=>vm.new_string(&s.font.raw),
            "textAlign"=>vm.new_string(match s.text_align {TextAlign::Start=>"start",TextAlign::End=>"end",
                TextAlign::Center=>"center",TextAlign::Left=>"left",TextAlign::Right=>"right"}),
            "textBaseline"=>vm.new_string(match s.text_baseline {TextBaseline::Alphabetic=>"alphabetic",TextBaseline::Top=>"top",
                TextBaseline::Middle=>"middle",TextBaseline::Bottom=>"bottom",TextBaseline::Hanging=>"hanging",TextBaseline::Ideographic=>"ideographic"}),
            "shadowColor"=>vm.new_string(&canvas_color(s.shadow_color)),
            "lineWidth"=>number(s.line_width),"miterLimit"=>number(s.miter_limit),"lineDashOffset"=>number(s.line_dash_offset),
            "shadowBlur"=>number(s.shadow_blur),"shadowOffsetX"=>number(s.shadow_offset_x),"shadowOffsetY"=>number(s.shadow_offset_y),
            _=>number(s.global_alpha)
        })
    })
}
fn canvas_set(cx:&mut JsContext,t:JsValue,k:&str,v:JsValue)->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    let numeric=matches!(k,"globalAlpha"|"lineWidth"|"miterLimit"|"lineDashOffset"|"shadowBlur"|"shadowOffsetX"|"shadowOffsetY");
    let num=if numeric {cx.to_number(v)? as f32} else {0.};
    if !num.is_finite() {return Ok(JsValue::UNDEFINED)}
    let gradient=if matches!(k,"fillStyle"|"strokeStyle") {with_host(cx,|vm,h|Ok(h.try_id(vm,v,HostClass::CanvasGradient)))?} else {None};
    let text=if !numeric && gradient.is_none() {Some(cx.to_string(v)?)} else {None};
    let val=text.as_deref().unwrap_or("");
    with_host(cx,|_,h|{
        let s=&mut h.canvases.get_mut(&n).unwrap().state;
        match k {
            "fillStyle"|"strokeStyle"=>{
                let style=if let Some(id)=gradient {Some(PaintStyle::Gradient(id,h.gradients[&id].1.clone()))}
                    else {makepad_web_css::values::parse_color_str(val).map(PaintStyle::Color)};
                if let Some(style)=style {if k=="fillStyle" {s.fill_style=style;} else {s.stroke_style=style;}}
            }
            "shadowColor"=>if let Some(c)=makepad_web_css::values::parse_color_str(val) {s.shadow_color=c;},
            "font"=>if let Some(f)=canvas_font(val) {s.font=f;},
            "lineCap"=>s.line_cap=match val {"butt"=>LineCap::Butt,"square"=>LineCap::Square,"round"=>LineCap::Round,_=>s.line_cap},
            "lineJoin"=>s.line_join=match val {"bevel"=>LineJoin::Bevel,"round"=>LineJoin::Round,"miter"=>LineJoin::Miter,_=>s.line_join},
            "textAlign"=>s.text_align=match val {"start"=>TextAlign::Start,"end"=>TextAlign::End,"left"=>TextAlign::Left,
                "right"=>TextAlign::Right,"center"=>TextAlign::Center,_=>s.text_align},
            "textBaseline"=>s.text_baseline=match val {"alphabetic"=>TextBaseline::Alphabetic,"top"=>TextBaseline::Top,
                "middle"=>TextBaseline::Middle,"bottom"=>TextBaseline::Bottom,"hanging"=>TextBaseline::Hanging,
                "ideographic"=>TextBaseline::Ideographic,_=>s.text_baseline},
            "globalAlpha" if (0.0..=1.0).contains(&num)=>s.global_alpha=num,"lineWidth" if num>0.=>s.line_width=num,
            "miterLimit" if num>0.=>s.miter_limit=num,"lineDashOffset"=>s.line_dash_offset=num,
            "shadowBlur" if num>=0.=>s.shadow_blur=num.min(bitmap::MAX_SHADOW_BLUR),
            "shadowOffsetX"=>s.shadow_offset_x=num,"shadowOffsetY"=>s.shadow_offset_y=num,_=>{}
        }
        Ok(JsValue::UNDEFINED)
    })
}
fn set_dash(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    let input=arg(a,0);
    let count=cx.length_of(input)?;
    if count>bitmap::MAX_DASH_SEGMENTS || count%2==1 && count*2>bitmap::MAX_DASH_SEGMENTS {return Ok(JsValue::UNDEFINED)}
    let mut dash=Vec::with_capacity(count);
    for i in 0..count {
        let v=cx.get_index(input,i)?;
        let v=cx.to_number(v)? as f32;
        if !v.is_finite() || v<0. {return Ok(JsValue::UNDEFINED)}
        dash.push(v);
    }
    if count%2==1 {dash.extend_from_within(..);}
    with_host(cx,|_,h|{h.canvases.get_mut(&n).unwrap().state.line_dash=dash;Ok(JsValue::UNDEFINED)})
}
fn add_stop(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    let offset=cx.to_number(arg(a,0))? as f32;
    let color=cx.to_string(arg(a,1))?;
    with_host(cx,|vm,h|{
        let id=h.receiver_id(vm,t,HostClass::CanvasGradient)?;
        if !(0.0..=1.).contains(&offset) {return Err(h.dom_exception(vm,"IndexSizeError","Invalid gradient stop offset"))}
        let color=makepad_web_css::values::parse_color_str(&color).ok_or_else(||h.dom_exception(vm,"SyntaxError","Invalid stop color"))?;
        let mut g=h.gradients[&id].1.borrow_mut();
        if g.stops.len()<bitmap::MAX_GRADIENT_STOPS {
            let at=g.stops.partition_point(|(pos,_)|*pos<=offset);g.stops.insert(at,(offset,color));
        }
        Ok(JsValue::UNDEFINED)
    })
}
fn canvas_radii(cx:&mut JsContext,v:JsValue)->JsResult<[f32;4]> {
    if v.is_undefined() {return Ok([0.;4])}
    if v.as_obj().is_none() {return Ok([cx.to_number(v)? as f32;4])}
    let count=cx.length_of(v)?;
    if !(1..=4).contains(&count) {return Err(cx.vm.range_error("Expected one to four radii"))}
    let mut r=[0.;4];
    for (i,n) in r.iter_mut().take(count).enumerate() {let v=cx.get_index(v,i)?;*n=cx.to_number(v)? as f32;}
    Ok(match count {1=>[r[0];4],2=>[r[0],r[1],r[0],r[1]],3=>[r[0],r[1],r[2],r[1]],_=>r})
}
fn canvas_path(cx:&mut JsContext,t:JsValue,a:&[JsValue],k:&str,count:usize)->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    let mut args=[0.;7];
    if k=="setTransform" && a.is_empty() {args=[1.,0.,0.,1.,0.,0.,0.];}
    else {for (i,v) in args.iter_mut().take(count).enumerate() {*v=cx.to_number(arg(a,i))? as f32;}}
    if !args.iter().all(|v|v.is_finite()) {return Ok(JsValue::UNDEFINED)}
    let [x,y,z,w,v,u,j]=args;
    let ccw=cx.vm.truthy(arg(a,count));
    let rule=if matches!(k,"fill"|"clip") && !a.is_empty() && &*cx.to_string(a[0])?=="evenodd" {FillRule::EvenOdd} else {FillRule::NonZero};
    let radii=if k=="roundRect" {canvas_radii(cx,arg(a,4))?} else {[0.;4]};
    with_host(cx,|vm,h|{
        if k=="roundRect" && radii.iter().any(|r|*r<0.) {return Err(vm.range_error("Negative corner radius"))}
        if (k=="arc" && z<0.)||(k=="arcTo" && v<0.)||(k=="ellipse" && (z<0. || w<0.))||
            (k=="createRadialGradient" && (z<0. || u<0.)) {
            return Err(h.dom_exception(vm,"IndexSizeError","Negative radius"))
        }
        let s=h.canvases.get_mut(&n).unwrap();
        match k {
            "save"=>s.save(),"restore"=>s.restore(),"beginPath"=>s.begin_path(),"closePath"=>s.close_path(),
            "resetTransform"=>s.reset_transform(),"moveTo"=>s.move_to(x,y),"lineTo"=>s.line_to(x,y),"translate"=>s.translate(x,y),
            "scale"=>s.scale(x,y),"rotate"=>s.rotate(x),"transform"=>s.transform([x,y,z,w,v,u]),
            "setTransform"=>s.set_transform([x,y,z,w,v,u]),"clearRect"=>s.clear_rect(x,y,z,w),"fillRect"=>s.fill_rect(x,y,z,w),
            "strokeRect"=>s.stroke_rect(x,y,z,w),"rect"=>s.rect(x,y,z,w),"roundRect"=>s.round_rect(x,y,z,w,radii),
            "quadraticCurveTo"=>s.quadratic_curve_to(x,y,z,w),"bezierCurveTo"=>s.bezier_curve_to(x,y,z,w,v,u),
            "arc"=>s.arc(x,y,z,w,v,ccw),"arcTo"=>s.arc_to(x,y,z,w,v),"ellipse"=>s.ellipse(x,y,z,w,v,u,j,ccw),
            "fill"=>s.fill(rule),"stroke"=>s.stroke(),"clip"=>s.clip(rule),
            "createLinearGradient"|"createRadialGradient"=>{
                let kind=if k=="createLinearGradient" {GradientKind::Linear{x0:x,y0:y,x1:z,y1:w}}
                    else {GradientKind::Radial{x0:x,y0:y,r0:z,x1:w,y1:v,r1:u}};
                let id=h.fresh_id(); let obj=h.alloc(vm,HostClass::CanvasGradient,id,vec![]);
                h.gradients.insert(id,(obj.as_obj().unwrap(),std::rc::Rc::new(std::cell::RefCell::new(CanvasGradientData{kind,stops:vec![]}))));
                return Ok(obj)
            }
            _=>unreachable!()
        }
        Ok(JsValue::UNDEFINED)
    })
}
fn canvas_text(cx:&mut JsContext,t:JsValue,a:&[JsValue],op:&str)->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    let text=cx.to_string(arg(a,0))?;
    let (x,y)=if op=="measure" {(0.,0.)} else {(cx.to_number(arg(a,1))? as f32,cx.to_number(arg(a,2))? as f32)};
    let max=a.get(3).map(|&v|cx.to_number(v).map(|v|v as f32)).transpose()?;
    if !x.is_finite() || !y.is_finite() || max.is_some_and(|v|!v.is_finite()) {return Ok(JsValue::UNDEFINED)}
    with_host(cx,|vm,h| {
        let s=h.canvases.get_mut(&n).unwrap();
        if op=="measure" {
            let (w,ascent,descent)=s.measure_text(&text);let obj=vm.new_object();
            for (key,n) in [("width",w),("actualBoundingBoxAscent",ascent),("actualBoundingBoxDescent",descent),
                ("fontBoundingBoxAscent",ascent),("fontBoundingBoxDescent",descent),("actualBoundingBoxLeft",0.),("actualBoundingBoxRight",w)] {
                field(vm,obj,key,JsValue::number(n as f64));
            }
            return Ok(JsValue::from_obj(obj))
        }
        if op=="fill" {s.fill_text(&text,x,y,max);} else {s.stroke_text(&text,x,y,max);}
        Ok(JsValue::UNDEFINED)
    })
}
fn image_len(cx:&mut JsContext,w:u32,h:u32)->JsResult<usize> {
    if w==0 || h==0 {return with_host(cx,|vm,h|Err(h.dom_exception(vm,"IndexSizeError","Empty image dimensions")))}
    let pixels=(w as usize).checked_mul(h as usize).filter(|v|*v<=bitmap::MAX_CANVAS_PIXELS)
        .ok_or_else(||cx.vm.range_error("ImageData exceeds canvas pixel limit"))?;
    Ok(pixels*4)
}
fn image_size(cx:&mut JsContext,v:JsValue)->JsResult<(u32,u32)> {
    let w=cx.get_named(v,"width")?;let w=cx.to_uint32(w)?;
    let h=cx.get_named(v,"height")?;let h=cx.to_uint32(h)?;
    Ok((w,h))
}
fn image_object(cx:&mut JsContext,w:u32,h:u32,data:JsValue)->JsResult<JsValue> {
    with_host(cx,|vm,host| {
        let obj=vm.alloc_ordinary(Some(host.protos["ImageData"]));
        for (k,v) in [("width",JsValue::number(w as f64)),("height",JsValue::number(h as f64)),("data",data)] {
            let key=vm.atoms.intern(k);vm.define_value(obj,key,v,PropFlags(PropFlags::ENUMERABLE));
        }
        Ok(JsValue::from_obj(obj))
    })
}
fn new_image(cx:&mut JsContext,w:u32,h:u32,data:Option<Vec<u8>>)->JsResult<JsValue> {
    let len=image_len(cx,w,h)?;
    cx.vm.check_alloc(len)?;
    let buffer=cx.vm.new_array_buffer(data.unwrap_or_else(||vec![0;len]));
    let kind=TypedArrayKind::Uint8Clamped;
    let array=cx.vm.alloc_typed_array(kind, buffer, 0, len);
    image_object(cx,w,h,JsValue::from_obj(array))
}
fn image_ctor(cx:&mut JsContext,_:JsValue,a:&[JsValue])->JsResult<JsValue> {
    if cx.vm.native_new_target.is_undefined() {return Err(cx.vm.type_error("ImageData requires new"))}
    if let Some(obj)=arg(a,0).as_obj() {
        let Some(makepad_js::TypedArrayInfo { kind: TypedArrayKind::Uint8Clamped, len, .. }) = cx.vm.typed_array_info(obj) else {
            return Err(cx.vm.type_error("Expected Uint8ClampedArray"))
        };
        let w=cx.to_uint32(arg(a,1))?;
        let h=if a.len()>2 {cx.to_uint32(a[2])?} else {((len/4)/(w.max(1) as usize)) as u32};
        let expected=image_len(cx,w,h)?;
        if cx.vm.as_bytes_view(a[0]).is_none_or(|v|v.len()!=expected) {
            return with_host(cx,|vm,h|Err(h.dom_exception(vm,"IndexSizeError","Pixel storage does not match dimensions")))
        }
        return image_object(cx,w,h,a[0])
    }
    let w=cx.to_uint32(arg(a,0))?;let h=cx.to_uint32(arg(a,1))?;new_image(cx,w,h,None)
}
fn get_image(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    let x=cx.to_int32(arg(a,0))?;let y=cx.to_int32(arg(a,1))?;
    let sw=cx.to_int32(arg(a,2))?;let sh=cx.to_int32(arg(a,3))?;
    let (w,h)=(sw.unsigned_abs(),sh.unsigned_abs());
    let len=image_len(cx,w,h)?;cx.vm.check_alloc(len)?;
    let data=with_host(cx,|vm,h|{
        if !h.canvases[&n].origin_clean {return Err(h.dom_exception(vm,"SecurityError","The canvas has been tainted by cross-origin data."))}
        Ok(h.canvases[&n].get_image_data(x.saturating_add(sw.min(0)),y.saturating_add(sh.min(0)),w,sh.unsigned_abs()))
    })?;
    new_image(cx,w,h,Some(data))
}
fn put_image(cx:&mut JsContext,t:JsValue,a:&[JsValue])->JsResult<JsValue> {
    let n=with_host(cx,|vm,h|h.node(vm,t,HostClass::CanvasContext2d))?;
    let image=arg(a,0);
    let dx=cx.to_int32(arg(a,1))?;let dy=cx.to_int32(arg(a,2))?;
    let (w,h)=image_size(cx,image)?;
    let len=image_len(cx,w,h)?;
    let mut dirty=[0,0,w as i32,h as i32];
    if a.len()>3 {for (i,v) in dirty.iter_mut().enumerate() {*v=cx.to_int32(arg(a,i+3))?;}}
    let data=cx.get_named(image,"data")?;
    with_host(cx,|vm,host| {
        let s=host.canvases.get_mut(&n).unwrap();
        let Some(data)=vm.as_bytes_view(data).filter(|b|b.len()==len) else {return Err(vm.type_error("Invalid ImageData storage"))};
        if dirty==[0,0,w as i32,h as i32] {s.put_image_data(dx,dy,w,h,data);}
        else {
            let [x,y,width,height]=dirty;
            let (x0,x1)=(x.saturating_add(width.min(0)).max(0),x.saturating_add(width.max(0)).min(w as i32));
            let (y0,y1)=(y.saturating_add(height.min(0)).max(0),y.saturating_add(height.max(0)).min(h as i32));
            if x1>x0 {for row in y0..y1 {
                let at=(row as usize*w as usize+x0 as usize)*4;
                s.put_image_data(dx.saturating_add(x0),dy.saturating_add(row),(x1-x0) as u32,1,&data[at..at+(x1-x0) as usize*4]);
            }}
        }
        Ok(JsValue::UNDEFINED)
    })
}
