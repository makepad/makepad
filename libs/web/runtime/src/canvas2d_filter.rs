//! `CanvasRenderingContext2D.filter`: CSS filter functions (Filter Effects 1 §9) applied to one
//! drawing's pixels before shadows and compositing.
#![forbid(unsafe_code)]
use super::{blur_line, Region};
use makepad_web_paint::{rasterize_surface, RgbaFramebuffer, SoftwareResources};
use makepad_web_types::{Color, DisplayItem, DisplayList, ImageHandle, Rect, Size, SvgHandle};
use std::fmt::Write;
use std::rc::Rc;

/// Widest useful blur, in pixels of standard deviation; a larger one only spreads thinner.
const MAX_BLUR: f32 = 128.;
/// The longest side of a picture the rasterizer makes at once.
const MAX_SIDE: usize = 4096;

#[derive(Clone,Debug,PartialEq)]
pub(crate) enum Filter {
    Blur(f32), Brightness(f32), Contrast(f32), Grayscale(f32), HueRotate(f32), Invert(f32), Opacity(f32),
    Saturate(f32), Sepia(f32), DropShadow { x:f32,y:f32,blur:f32,color:Color },
    /// An SVG filter reference: accepted, not applied.
    Url,
    /// The markup of SVG filter primitives, each applied to the result of the one before; how
    /// far in pixels they reach beyond their input, and whether they ink where that has none.
    Graph { primitives:Rc<str>,reach:f32,floods:bool },
}

/// `filter` as it was set.
#[derive(Clone,Debug,PartialEq)]
pub(crate) enum FilterValue { Css(Rc<str>), Object(u64) }
impl Default for FilterValue {
    fn default()->Self {Self::Css("none".into())}
}

fn length(s:&str,em:f32)->Option<f32> {
    let s=s.trim().to_ascii_lowercase();
    let number=|s:&str|s.parse::<f32>().ok().filter(|v|v.is_finite());
    for (unit,px) in [("rem",16.),("em",em),("px",1.),("pt",96./72.),("pc",16.),("in",96.),("cm",96./2.54),
        ("mm",96./25.4),("q",96./101.6)] {
        if let Some(n)=s.strip_suffix(unit) {return number(n).map(|v|v*px)}
    }
    number(&s).filter(|v|*v==0.)
}
/// A `<number-percentage>`, `1` when omitted; negative values are invalid.
fn amount(s:&str)->Option<f32> {
    let s=s.trim();
    if s.is_empty() {return Some(1.)}
    let (number,scale)=s.strip_suffix('%').map_or((s,1.),|n|(n,0.01));
    number.parse::<f32>().ok().filter(|v|v.is_finite() && *v>=0.).map(|v|v*scale)
}
fn angle(s:&str)->Option<f32> {
    let s=s.trim().to_ascii_lowercase();
    if s.is_empty() {return Some(0.)}
    let number=|s:&str|s.parse::<f32>().ok().filter(|v|v.is_finite());
    for (unit,rad) in [("deg",std::f32::consts::PI/180.),("grad",std::f32::consts::PI/200.),("rad",1.),("turn",std::f32::consts::TAU)] {
        if let Some(n)=s.strip_suffix(unit) {return number(n).map(|v|v*rad)}
    }
    number(&s).filter(|v|*v==0.)
}
/// Splits on whitespace outside parentheses.
fn words(s:&str)->Vec<&str> {
    let (mut out,mut depth,mut start)=(Vec::new(),0i32,None);
    for (i,c) in s.char_indices() {
        match c {'('=>depth+=1,')'=>depth-=1,_=>{}}
        if c.is_ascii_whitespace() && depth==0 {
            if let Some(at)=start.take() {out.push(&s[at..i]);}
        } else if start.is_none() {start=Some(i);}
    }
    if let Some(at)=start {out.push(&s[at..]);}
    out
}
fn drop_shadow(args:&str,em:f32)->Option<Filter> {
    let (mut lengths,mut color)=(Vec::new(),None);
    for word in words(args) {
        match length(word,em) {
            Some(v)=>lengths.push(v),
            None if color.is_none()=>color=Some(makepad_web_css::values::parse_color_str(word)?),
            None=>return None,
        }
    }
    match lengths[..] {
        [x,y]=>Some(Filter::DropShadow{x,y,blur:0.,color:color.unwrap_or(Color::BLACK)}),
        [x,y,blur] if blur>=0.=>Some(Filter::DropShadow{x,y,blur,color:color.unwrap_or(Color::BLACK)}),
        _=>None,
    }
}

impl super::Canvas2dState {
    /// Reads `filter` again after a change of the font, which its `em` lengths follow.
    pub(crate) fn measure_filter(&mut self) {
        let FilterValue::Css(css)=&self.filter else {return};
        if self.filters.is_empty() {return}
        if let Some(filters)=parse(css,self.font.size_px) {self.filters=filters.into();}
    }
}

/// The functions of `css`, empty for `none`; `None` when it is not a filter value.
pub(crate) fn parse(css:&str,em:f32)->Option<Vec<Filter>> {
    let mut rest=css.trim();
    if rest.eq_ignore_ascii_case("none") {return Some(Vec::new())}
    if rest.is_empty() {return None}
    let mut out=Vec::new();
    while !rest.is_empty() {
        let open=rest.find('(')?;
        let mut depth=0;
        let close=rest.bytes().enumerate().skip(open).find_map(|(i,b)|{
            match b {b'('=>depth+=1,b')'=>depth-=1,_=>{}}
            (depth==0).then_some(i)
        })?;
        let args=rest[open+1..close].trim();
        out.push(match rest[..open].to_ascii_lowercase().as_str() {
            "blur"=>Filter::Blur(if args.is_empty() {0.} else {length(args,em).filter(|v|*v>=0.)?}),
            "brightness"=>Filter::Brightness(amount(args)?),
            "contrast"=>Filter::Contrast(amount(args)?),
            "grayscale"=>Filter::Grayscale(amount(args)?.min(1.)),
            "hue-rotate"=>Filter::HueRotate(angle(args)?),
            "invert"=>Filter::Invert(amount(args)?.min(1.)),
            "opacity"=>Filter::Opacity(amount(args)?.min(1.)),
            "saturate"=>Filter::Saturate(amount(args)?),
            "sepia"=>Filter::Sepia(amount(args)?.min(1.)),
            "drop-shadow"=>drop_shadow(args,em)?,
            "url" if !args.is_empty()=>Filter::Url,
            _=>return None,
        });
        rest=rest[close+1..].trim_start();
    }
    Some(out)
}

/// The box radius whose three passes approximate a Gaussian of standard deviation `sigma`.
fn box_radius(sigma:f32)->usize {
    let width=(sigma.min(MAX_BLUR)*3.*std::f32::consts::TAU.sqrt()/4.+0.5).floor() as usize;
    width/2
}
/// How far beyond its input the filtered picture can reach.
pub(crate) fn margin(filters:&[Filter])->i32 {
    filters.iter().map(|f|match *f {
        Filter::Blur(sigma)=>box_radius(sigma) as i32*3,
        Filter::DropShadow{x,y,blur,..}=>box_radius(blur/2.) as i32*3+x.abs().max(y.abs()).min(4096.).ceil() as i32,
        Filter::Graph{reach,..}=>reach.min(4096.).ceil() as i32,
        _=>0,
    }).sum::<i32>().min(8192)
}

/// Whether the filtered picture can have ink where its input has none, however far from it.
pub(crate) fn floods(filters:&[Filter])->bool {filters.iter().any(|f|matches!(f,Filter::Graph{floods:true,..}))}

/// The same chain as steps a GPU canvas runs, in order; `None` when a step has none (an SVG
/// filter graph). A `url()` reference is accepted and applies nothing, as here.
pub(crate) fn gpu_steps(filters:&[Filter])->Option<Vec<makepad_web_types::FilterOp>> {
    use makepad_web_types::FilterOp;
    let matrix=|rows:[[f32;4];3],alpha:f32|{
        let mut m=[0.;20];
        for (r,row) in rows.iter().enumerate() {m[r*5..r*5+3].copy_from_slice(&row[..3]);m[r*5+4]=row[3];}
        m[18]=alpha;
        FilterOp::ColorMatrix(m)
    };
    let identity=[[1.,0.,0.,0.],[0.,1.,0.,0.],[0.,0.,1.,0.]];
    filters.iter().filter(|f|!matches!(f,Filter::Url)).map(|f|Some(match *f {
        Filter::Blur(sigma)=>FilterOp::Blur(sigma.min(MAX_BLUR)),
        Filter::Brightness(k)=>matrix(linear(k,0.),1.),
        Filter::Contrast(k)=>matrix(linear(k,0.5-0.5*k),1.),
        Filter::Invert(k)=>matrix(linear(1.-2.*k,k),1.),
        Filter::Grayscale(k)=>matrix(saturate(1.-k),1.),
        Filter::Saturate(k)=>matrix(saturate(k),1.),
        Filter::HueRotate(a)=>matrix(hue_rotate(a),1.),
        Filter::Sepia(k)=>matrix(sepia(k),1.),
        Filter::Opacity(k)=>matrix(identity,k),
        Filter::DropShadow{x,y,blur,color}=>FilterOp::DropShadow{offset:makepad_web_types::Point{x:x.round(),y:y.round()},
            blur:(blur/2.).min(MAX_BLUR),color},
        Filter::Url|Filter::Graph{..}=>return None,
    })).collect()
}

fn blur_plane(plane:&mut [u8],w:usize,h:usize,r:usize) {
    if r==0 {return}
    let mut scratch=vec![0;plane.len()];
    for _ in 0..3 {
        for y in 0..h {blur_line(plane,&mut scratch,y*w,w,1,r);}
        for x in 0..w {blur_line(&scratch,plane,x,h,w,r);}
    }
}
/// Blurs straight RGBA in premultiplied space.
fn blur_rgba(pixels:&mut [u8],w:usize,h:usize,r:usize) {
    if r==0 {return}
    let n=w*h;
    let mut planes:[Vec<u8>;4]=std::array::from_fn(|_|vec![0;n]);
    for (i,p) in pixels.chunks_exact(4).enumerate() {
        for c in 0..3 {planes[c][i]=((u32::from(p[c])*u32::from(p[3])+127)/255) as u8;}
        planes[3][i]=p[3];
    }
    for plane in &mut planes {blur_plane(plane,w,h,r);}
    for (i,p) in pixels.chunks_exact_mut(4).enumerate() {
        let a=u32::from(planes[3][i]);
        for c in 0..3 {p[c]=if a==0 {0} else {((u32::from(planes[c][i])*255+a/2)/a).min(255) as u8};}
        p[3]=a as u8;
    }
}
/// `rows` map `(r, g, b)` in `0..1`; the fourth column is an offset.
fn color_matrix(pixels:&mut [u8],rows:[[f32;4];3]) {
    for p in pixels.chunks_exact_mut(4) {
        let c=[f32::from(p[0])/255.,f32::from(p[1])/255.,f32::from(p[2])/255.];
        for (out,row) in p.iter_mut().zip(&rows) {
            *out=((row[0]*c[0]+row[1]*c[1]+row[2]*c[2]+row[3]).clamp(0.,1.)*255.).round() as u8;
        }
    }
}
fn linear(slope:f32,offset:f32)->[[f32;4];3] {
    [[slope,0.,0.,offset],[0.,slope,0.,offset],[0.,0.,slope,offset]]
}
fn saturate(s:f32)->[[f32;4];3] {
    [[0.213+0.787*s,0.715-0.715*s,0.072-0.072*s,0.],[0.213-0.213*s,0.715+0.285*s,0.072-0.072*s,0.],
        [0.213-0.213*s,0.715-0.715*s,0.072+0.928*s,0.]]
}
fn hue_rotate(angle:f32)->[[f32;4];3] {
    let (s,c)=angle.sin_cos();
    [[0.213+c*0.787-s*0.213,0.715-c*0.715-s*0.715,0.072-c*0.072+s*0.928,0.],
        [0.213-c*0.213+s*0.143,0.715+c*0.285+s*0.140,0.072-c*0.072-s*0.283,0.],
        [0.213-c*0.213-s*0.787,0.715-c*0.715+s*0.715,0.072+c*0.928+s*0.072,0.]]
}
fn sepia(amount:f32)->[[f32;4];3] {
    let k=1.-amount;
    [[0.393+0.607*k,0.769-0.769*k,0.189-0.189*k,0.],[0.349-0.349*k,0.686+0.314*k,0.168-0.168*k,0.],
        [0.272-0.272*k,0.534-0.534*k,0.131+0.869*k,0.]]
}
fn shadow(pixels:&mut [u8],w:usize,h:usize,dx:i64,dy:i64,sigma:f32,color:Color) {
    let mut plane=vec![0u8;w*h];
    for y in 0..h as i64 {
        for x in 0..w as i64 {
            let (sx,sy)=(x.saturating_sub(dx),y.saturating_sub(dy));
            if (0..w as i64).contains(&sx) && (0..h as i64).contains(&sy) {
                plane[(y as usize)*w+x as usize]=pixels[(sy as usize*w+sx as usize)*4+3];
            }
        }
    }
    blur_plane(&mut plane,w,h,box_radius(sigma));
    // The input composites over its own shadow.
    for (p,&cover) in pixels.chunks_exact_mut(4).zip(&plane) {
        let top=f32::from(p[3])/255.;
        let under=f32::from(cover)/255.*f32::from(color.a)/255.*(1.-top);
        let a=top+under;
        if a<=0. {continue}
        for (c,s) in p[..3].iter_mut().zip([color.r,color.g,color.b]) {
            *c=((f32::from(*c)*top+f32::from(s)*under)/a).round() as u8;
        }
        p[3]=(a*255.).round() as u8;
    }
}

/// Evaluates SVG filter primitives on straight RGBA lying at `region` of the canvas.
fn graph(primitives:&str,reach:f32,pixels:&mut [u8],region:Region) {
    let Region{x,y,w,h}=region;
    let whole=Rect::new(x as f32,y as f32,w as f32,h as f32);
    // Primitives work in the space of the box's corner: the canvas's, so noise lies still on it.
    let user=Rect::new(0.,0.,whole.right().max(1.),whole.bottom().max(1.));
    let mut markup=String::from("<svg xmlns='http://www.w3.org/2000/svg'>");
    let _=write!(markup,"<filter id='f' filterUnits='userSpaceOnUse' x='{x}' y='{y}' width='{w}' height='{h}' \
        color-interpolation-filters='sRGB'>{primitives}</filter></svg>");
    let mut resources=SoftwareResources::default();
    resources.put_svg(SvgHandle(1),&markup);
    resources.images.insert(ImageHandle(1),RgbaFramebuffer{width:w as u32,height:h as u32,rgba:pixels.to_vec()});
    // A picture larger than the rasterizer takes is made in tiles that see their surroundings.
    let pad=if w<=MAX_SIDE && h<=MAX_SIDE {0} else {(reach.ceil() as usize).min(MAX_SIDE/4)};
    let step=MAX_SIDE-2*pad;
    for top in (0..h).step_by(step) {
        for left in (0..w).step_by(step) {
            let (l,t)=(left.saturating_sub(pad),top.saturating_sub(pad));
            let (r,b)=((left+step+pad).min(w),(top+step+pad).min(h));
            let size=Size{width:(r-l) as f32,height:(b-t) as f32};
            let mut list=DisplayList::new(size,size,Color::TRANSPARENT);
            list.push(DisplayItem::PushTransform([1.,0.,0.,1.,-(whole.x+l as f32),-(whole.y+t as f32)]));
            list.push(DisplayItem::push_svg_filter(whole,user,SvgHandle(1),"url(#f)",Color::BLACK));
            list.push(DisplayItem::DrawImage{rect:whole,image:ImageHandle(1)});
            list.push(DisplayItem::PopFilter);
            list.push(DisplayItem::PopTransform);
            let picture=rasterize_surface(&list,&resources);
            let width=(w-left).min(step)*4;
            for row in top..(top+step).min(h) {
                let (from,to)=(((row-t)*(r-l)+left-l)*4,(row*w+left)*4);
                pixels[to..to+width].copy_from_slice(&picture.rgba[from..from+width]);
            }
        }
    }
}

/// Applies `filters` in order to the straight RGBA `pixels` lying at `region` of the canvas.
pub(crate) fn apply(filters:&[Filter],pixels:&mut [u8],region:Region) {
    let Region{w,h,..}=region;
    if w==0 || h==0 {return}
    for filter in filters {
        match *filter {
            Filter::Graph{ref primitives,reach,..}=>graph(primitives,reach,pixels,region),
            Filter::Blur(sigma)=>blur_rgba(pixels,w,h,box_radius(sigma)),
            Filter::Brightness(k)=>color_matrix(pixels,linear(k,0.)),
            Filter::Contrast(k)=>color_matrix(pixels,linear(k,0.5-0.5*k)),
            Filter::Invert(k)=>color_matrix(pixels,linear(1.-2.*k,k)),
            Filter::Grayscale(k)=>color_matrix(pixels,saturate(1.-k)),
            Filter::Saturate(k)=>color_matrix(pixels,saturate(k)),
            Filter::HueRotate(a)=>color_matrix(pixels,hue_rotate(a)),
            Filter::Sepia(k)=>color_matrix(pixels,sepia(k)),
            Filter::Opacity(k)=>for p in pixels.chunks_exact_mut(4) {p[3]=(f32::from(p[3])*k).round() as u8;},
            Filter::DropShadow{x,y,blur,color}=>shadow(pixels,w,h,x.round() as i64,y.round() as i64,blur/2.,color),
            Filter::Url=>{}
        }
    }
}
