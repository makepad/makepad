//! Canvas paths are kept in bitmap coordinates. Painting builds a coverage mask only over
//! affected rows and composites straight RGBA pixels, shared by paths, text and shadows.
#![forbid(unsafe_code)]
use crate::gpu_bridge::CanvasGpu;
use makepad_web_types::{self as wt, CanvasHandle, Color};
use std::borrow::Cow;
use std::cell::{Ref, RefCell};
use std::f32::consts::PI;
use std::f64::consts::TAU as TAU64;
use std::rc::Rc;
use std::sync::Arc;

#[path = "canvas2d_color.rs"]
mod color;
#[path = "canvas2d_filter.rs"]
mod filter;
#[path = "canvas2d_font.rs"]
mod font;
#[path = "canvas2d_paint.rs"]
mod paint;
#[path = "canvas2d_text.rs"]
mod text;
pub(crate) use color::{f32_to_half,half_to_f32,file_color as png_color,ColorSpace,Conversion,Pixels,PixelsRef,
    PictureColor,SourcePixels,WideImage};
pub(crate) use filter::{parse as parse_filter, Filter, FilterValue};
pub(crate) use font::{parse as parse_font, Bases, CanvasFont, FaceMetrics, TextFaces};
pub(crate) use paint::{to_oklab, CanvasGradientData, PaintKind, Pattern};
pub(crate) use text::{InkBounds, Piece, TextStyle};

/// Bound scanline and padded shadow-mask sizes for very thin bitmaps.
const MAX_CANVAS_DIM: u32 = 32_767;
/// A single RGBA8 backing store may occupy up to 64 MiB.
pub const MAX_CANVAS_PIXELS: usize = (64 << 20) / 4;
/// Bounds `save()` and `beginLayer()` nesting against a runaway loop.
pub const MAX_SAVE_DEPTH: usize = 65_536;
pub const MAX_PATH_SEGMENTS: usize = 65_536;
pub const MAX_DASH_SEGMENTS: usize = 128;
pub const MAX_GRADIENT_STOPS: usize = 65_536;
/// A wider Gaussian only spreads a shadow thinner, at a mask that grows with its square.
const MAX_SHADOW_SIGMA: f32 = 150.;
/// Moves of a bitmap back from the GPU after which it stays in CPU memory: a page mixing
/// CPU-only drawing into GPU drawing every frame would otherwise read it back every frame.
const MAX_DEMOTIONS: u8 = 3;
/// Pixels of a `drawImage` (either side) worth moving an 8-bit bitmap onto the GPU for.
pub(crate) const GPU_DRAW_AREA: f32 = 256. * 256.;

/// Where a canvas's bitmap lives. Exactly one place holds it; reads never move it.
#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
pub enum Residency {
    /// Nothing drawn since the bitmap was made or cleared: transparent black, or opaque black
    /// without alpha. No pixel memory holds it.
    #[default]
    Empty,
    /// CPU memory holds the bitmap; its GPU surface, if any, holds it as of the last commit.
    Cpu,
    /// Its GPU surface is the bitmap and CPU memory holds no pixels of it.
    Gpu,
}

/// A picture pinned for this call. The other canvas has flushed its pending
/// ops, or the video frame holds its decoder lease until the draw takes over.
pub(crate) enum GpuImage {
    Canvas { surface:wt::GpuSurfaceId, clean:bool },
    Video { frame:Arc<wt::media::VideoFrameSurface>, clean:bool },
}

/// The Porter-Duff operators a GPU bitmap composites; the blend modes stay on the CPU.
fn gpu_composite(op:CompositeOp)->Option<wt::GpuCompositeOp> {
    use wt::GpuCompositeOp as G;
    Some(match op {
        CompositeOp::SourceOver=>G::SourceOver,CompositeOp::SourceIn=>G::SourceIn,CompositeOp::SourceOut=>G::SourceOut,
        CompositeOp::SourceAtop=>G::SourceAtop,CompositeOp::DestinationOver=>G::DestinationOver,
        CompositeOp::DestinationIn=>G::DestinationIn,CompositeOp::DestinationOut=>G::DestinationOut,
        CompositeOp::DestinationAtop=>G::DestinationAtop,CompositeOp::Lighter=>G::Lighter,CompositeOp::Copy=>G::Copy,
        CompositeOp::Xor=>G::Xor,
        _=>return None,
    })
}
fn unit_rgba(c:Color)->[f32;4] {[c.r,c.g,c.b,c.a].map(|v|f32::from(v)/255.)}

pub(crate) fn canvas_attribute_dimensions(data: &makepad_web_dom::ElementData) -> (u32,u32) {
    let side = |name, default| data.attr(name).and_then(crate::html_controls::parse_unsigned).unwrap_or(default);
    (side("width",300),side("height",150))
}

/// The backing size is empty when the requested bitmap exceeds the pixel budget.
pub(crate) fn canvas_dimensions(data: &makepad_web_dom::ElementData) -> (u32,u32) {
    bounded_dimensions(canvas_attribute_dimensions(data))
}
/// The bitmap a canvas of `w` by `h` gets.
pub(crate) fn bounded_dimensions((w,h): (u32,u32)) -> (u32,u32) {
    if w <= MAX_CANVAS_DIM && h <= MAX_CANVAS_DIM && u64::from(w) * u64::from(h) <= MAX_CANVAS_PIXELS as u64 {
        (w,h)
    } else {
        (0,0)
    }
}

pub(crate) type Matrix = [f32; 6];
const IDENTITY: Matrix = [1.,0.,0.,1.,0.,0.];
type P = (f32,f32);
fn plus(a:P,b:P)->P { (a.0+b.0,a.1+b.1) }
fn minus(a:P,b:P)->P { (a.0-b.0,a.1-b.1) }
fn times(a:P,k:f32)->P { (a.0*k,a.1*k) }
fn dot(a:P,b:P)->f32 { a.0*b.0+a.1*b.1 }
fn cross(a:P,b:P)->f32 { a.0*b.1-a.1*b.0 }
fn len(a:P)->f32 { a.0.hypot(a.1) }
fn unit(a:P)->P { times(a,len(a).recip()) }
fn mid(a:P,b:P)->P { plus(times(a,0.5),times(b,0.5)) }
fn normal(a:P)->P { (-a.1,a.0) }
fn finite(p:P)->bool { p.0.is_finite() && p.1.is_finite() }
fn map([a,b,c,d,e,f]:Matrix,p:P)->P { (a*p.0+c*p.1+e,b*p.0+d*p.1+f) }
fn product([a,b,c,d,e,f]:Matrix,[g,h,i,j,k,l]:Matrix)->Matrix {
    [a*g+c*h,b*g+d*h,a*i+c*j,b*i+d*j,a*k+c*l+e,b*k+d*l+f]
}
fn inverse([a,b,c,d,e,f]:Matrix)->Option<Matrix> {
    let det = a*d-b*c;
    let m = [d/det,-b/det,-c/det,a/det,(c*f-d*e)/det,(b*e-a*f)/det];
    m.iter().all(|v|v.is_finite()).then_some(m)
}
fn axis_scale(m:Matrix)->f32 { m[0].hypot(m[1]).max(m[2].hypot(m[3])) }

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum LineCap { Butt, Round, Square }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum LineJoin { Miter, Round, Bevel }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum FillRule { NonZero, EvenOdd }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum TextAlign { Start, End, Left, Right, Center }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum TextBaseline { Alphabetic, Top, Hanging, Middle, Ideographic, Bottom }
pub(crate) type Gradient = Rc<RefCell<CanvasGradientData>>;
#[derive(Clone,Debug)]
pub(crate) enum PaintStyle {
    /// The colour, and its text where the attribute does not read back as hex or `rgba()`.
    Color(Color, Option<Rc<str>>),
    /// A gradient or pattern, by the id of its script object.
    Object(u64, Gradient),
}
/// The colour a shadow takes in a storage's terms.
trait ShadowOf: Sized { fn shadow(color:Color,text:Option<&str>,space:ColorSpace)->Self; }
impl ShadowOf for Color { fn shadow(color:Color,_:Option<&str>,_:ColorSpace)->Self {color} }
impl ShadowOf for Wide {
    fn shadow(c:Color,text:Option<&str>,space:ColorSpace)->Self {Wide(color::css_color(c,text,space))}
}
/// A paint resolved for one drawing: the colour at a point of the bitmap.
enum Ink<'a> { Solid(Color), Shared(Ref<'a,CanvasGradientData>,Matrix,bool) }
impl<'a> Ink<'a> {
    fn new(style:&'a PaintStyle,transform:Matrix,smooth:bool)->Self {
        match style {
            PaintStyle::Color(c,_)=>Self::Solid(*c),
            PaintStyle::Object(_,data)=>Self::Shared(data.borrow(),inverse(transform).unwrap_or(IDENTITY),smooth),
        }
    }
    fn at(&self,x:f32,y:f32)->Color {
        match self {
            Self::Solid(c)=>*c,
            Self::Shared(data,inverse,smooth)=>data.sample(map(*inverse,(x,y)),*smooth),
        }
    }
}
/// `globalCompositeOperation`: the Porter-Duff operators and the CSS blend modes (W3C
/// Compositing and Blending Level 1). Blend modes composite source-over.
#[derive(Clone,Copy,PartialEq,Debug)]
pub(crate) enum CompositeOp {
    SourceOver, SourceIn, SourceOut, SourceAtop, DestinationOver, DestinationIn, DestinationOut, DestinationAtop,
    Lighter, Copy, Xor, Multiply, Screen, Overlay, Darken, Lighten, ColorDodge, ColorBurn, HardLight, SoftLight,
    Difference, Exclusion, Hue, Saturation, Color, Luminosity, Clear,
}
const COMPOSITE_OPS:[(&str,CompositeOp);27]={
    use CompositeOp::*;
    [("source-over",SourceOver),("source-in",SourceIn),("source-out",SourceOut),("source-atop",SourceAtop),
    ("destination-over",DestinationOver),("destination-in",DestinationIn),("destination-out",DestinationOut),
    ("destination-atop",DestinationAtop),("lighter",Lighter),("copy",Copy),("xor",Xor),("multiply",Multiply),
    ("screen",Screen),("overlay",Overlay),("darken",Darken),("lighten",Lighten),("color-dodge",ColorDodge),
    ("color-burn",ColorBurn),("hard-light",HardLight),("soft-light",SoftLight),("difference",Difference),
    ("exclusion",Exclusion),("hue",Hue),("saturation",Saturation),("color",Color),("luminosity",Luminosity),("clear",Clear)]
};
impl CompositeOp {
    pub fn from_name(name:&str)->Option<Self> {COMPOSITE_OPS.iter().find(|(n,_)|*n==name).map(|&(_,op)|op)}
    pub fn name(self)->&'static str {COMPOSITE_OPS.iter().find(|(_,op)|*op==self).map_or("source-over",|&(n,_)|n)}
    /// Whether a transparent source pixel changes the destination, so a drawing composites
    /// over the whole (clipped) bitmap and not just under its shape.
    fn unbounded(self)->bool {
        matches!(self,Self::SourceIn|Self::SourceOut|Self::DestinationIn|Self::DestinationAtop|Self::Copy|Self::Clear)
    }
    /// The Porter-Duff source and destination fractions for alphas `sa` and `da`.
    fn factors(self,sa:f32,da:f32)->(f32,f32) {
        match self {
            Self::SourceIn=>(da,0.),Self::SourceOut=>(1.-da,0.),Self::SourceAtop=>(da,1.-sa),
            Self::DestinationOver=>(1.-da,1.),Self::DestinationIn=>(0.,sa),Self::DestinationOut=>(0.,1.-sa),
            Self::DestinationAtop=>(1.-da,sa),Self::Lighter=>(1.,1.),Self::Copy=>(1.,0.),Self::Xor=>(1.-da,1.-sa),Self::Clear=>(0.,0.),
            _=>(1.,1.-sa),
        }
    }
    /// `B(Cb, Cs)` of the blend modes; the source colour itself for the Porter-Duff operators.
    fn blend(self,cb:[f32;3],cs:[f32;3])->[f32;3] {
        let each=|f:fn(f32,f32)->f32|[f(cb[0],cs[0]),f(cb[1],cs[1]),f(cb[2],cs[2])];
        match self {
            Self::Multiply=>each(|b,s|b*s),
            Self::Screen=>each(screen),
            Self::Overlay=>each(|b,s|hard_light(s,b)),
            Self::Darken=>each(f32::min),
            Self::Lighten=>each(f32::max),
            Self::ColorDodge=>each(|b,s|if b==0. {0.} else if s>=1. {1.} else {(b/(1.-s)).min(1.)}),
            Self::ColorBurn=>each(|b,s|if b>=1. {1.} else if s<=0. {0.} else {1.-((1.-b)/s).min(1.)}),
            Self::HardLight=>each(hard_light),
            Self::SoftLight=>each(|b,s|if s<=0.5 {b-(1.-2.*s)*b*(1.-b)} else {
                let d=if b<=0.25 {((16.*b-12.)*b+4.)*b} else {b.sqrt()};
                b+(2.*s-1.)*(d-b)
            }),
            Self::Difference=>each(|b,s|(b-s).abs()),
            Self::Exclusion=>each(|b,s|b+s-2.*b*s),
            Self::Hue=>set_lum(set_sat(cs,sat(cb)),lum(cb)),
            Self::Saturation=>set_lum(set_sat(cb,sat(cs)),lum(cb)),
            Self::Color=>set_lum(cs,lum(cb)),
            Self::Luminosity=>set_lum(cb,lum(cs)),
            _=>cs,
        }
    }
}
fn screen(b:f32,s:f32)->f32 {b+s-b*s}
fn hard_light(b:f32,s:f32)->f32 {if s<=0.5 {b*2.*s} else {screen(b,2.*s-1.)}}
fn lum(c:[f32;3])->f32 {0.3*c[0]+0.59*c[1]+0.11*c[2]}
fn sat(c:[f32;3])->f32 {c[0].max(c[1]).max(c[2])-c[0].min(c[1]).min(c[2])}
fn set_lum(c:[f32;3],l:f32)->[f32;3] {
    let d=l-lum(c);
    let mut c=c.map(|v|v+d);
    let (l,n,x)=(lum(c),c[0].min(c[1]).min(c[2]),c[0].max(c[1]).max(c[2]));
    if n<0. {c=c.map(|v|l+(v-l)*l/(l-n));}
    if x>1. {c=c.map(|v|l+(v-l)*(1.-l)/(x-l));}
    c
}
fn set_sat(c:[f32;3],s:f32)->[f32;3] {
    let (n,x)=(c[0].min(c[1]).min(c[2]),c[0].max(c[1]).max(c[2]));
    if x>n {c.map(|v|(v-n)*s/(x-n))} else {[0.;3]}
}
/// Composites straight source RGB with alpha `sa` onto a straight RGBA pixel, keeping
/// `1 - clip` of the old pixel; all channels in `0..1`, which `max` lifts for float storage.
/// The result is transparent black where its alpha is below `gone`.
fn compose(dst:[f32;4],cs:[f32;3],sa:f32,op:CompositeOp,clip:f32,max:f32,gone:f32)->[f32;4] {
    let [r,g,b,da]=dst;
    let cb=[r,g,b];
    let mixed=op.blend(cb,cs);
    let (fa,fb)=op.factors(sa,da);
    let alpha=(sa*fa+da*fb).min(1.);
    let alpha=da+(alpha-da)*clip;
    if alpha<gone || alpha<=0. {return [0.;4]}
    let mut out=[0.,0.,0.,alpha];
    for i in 0..3 {
        let c=(1.-da)*cs[i]+da*mixed[i];
        let p=(sa*fa*c+da*fb*cb[i]).min(max);
        let old=da*cb[i];
        out[i]=(old+(p-old)*clip)/alpha;
    }
    out
}
fn composite_pixel(dst:&mut [u8],src:[f32;3],sa:f32,op:CompositeOp,clip:f32) {
    // An alpha rounding to no byte at all leaves no colour behind.
    let out=compose(color::unpack(dst),src,sa,op,clip,1.,0.5/255.);
    dst.copy_from_slice(&color::pack(out));
}

/// The pixels of a surface, rows top first, straight alpha.
pub(crate) enum Backing {
    /// 8-bit sRGB, four bytes a pixel.
    Srgb8(Vec<u8>),
    /// A wider space or `float16`: four floats a pixel in that space.
    Wide(Vec<f32>),
}
impl Backing {
    fn new(wide:bool,pixels:usize)->Self {
        if wide {Self::Wide(vec![0.;pixels*4])} else {Self::Srgb8(vec![0;pixels*4])}
    }
    fn byte_len(&self)->usize {
        match self {Self::Srgb8(v)=>v.len(),Self::Wide(v)=>v.len()*4}
    }
    fn clear(&mut self) {
        match self {Self::Srgb8(v)=>v.fill(0),Self::Wide(v)=>v.fill(0.)}
    }
}
/// How a surface's channels are stored.
#[derive(Clone,Copy)]
pub(crate) struct Format { pub space:ColorSpace,pub float:bool }
impl Format {
    /// Rounds a wide pixel to what `unorm8` storage keeps.
    fn store(self,dst:&mut [f32],p:[f32;4]) {
        if self.float {dst.copy_from_slice(&p);return}
        let p=p.map(|v|(v.clamp(0.,1.)*255.).round());
        if p[3]==0. {dst.fill(0.);return}
        for (d,v) in dst.iter_mut().zip(p) {*d=v/255.;}
    }
}
/// A source colour as a drawing hands it to one kind of storage.
trait Texel: Copy+ShadowOf {
    const CLEAR: Self;
    fn transparent(self)->bool;
    fn alpha_byte(self)->u8;
    /// The colour clipped to 8-bit sRGB, as filters take it.
    fn srgb(self,format:Format)->Color;
    /// Source-over at `alpha` (coverage and global alpha), or erasing by it.
    fn blend(self,pixels:&mut Backing,i:usize,format:Format,alpha:f32,clear:bool);
    fn composite(self,pixels:&mut Backing,i:usize,format:Format,alpha:f32,op:CompositeOp,clip:f32);
}
impl Texel for Color {
    const CLEAR: Self = Color::TRANSPARENT;
    fn transparent(self)->bool {self.a==0}
    fn alpha_byte(self)->u8 {self.a}
    fn srgb(self,_:Format)->Color {self}
    fn blend(self,pixels:&mut Backing,i:usize,_:Format,alpha:f32,clear:bool) {
        if let Backing::Srgb8(v)=pixels {blend(&mut v[i*4..i*4+4],self,alpha,clear);}
    }
    fn composite(self,pixels:&mut Backing,i:usize,_:Format,alpha:f32,op:CompositeOp,clip:f32) {
        if let Backing::Srgb8(v)=pixels {
            composite_pixel(&mut v[i*4..i*4+4],[self.r,self.g,self.b].map(|c|f32::from(c)/255.),f32::from(self.a)/255.*alpha,op,clip);
        }
    }
}
/// A colour in the space of a wide surface.
#[derive(Clone,Copy)]
struct Wide([f32;4]);
impl Texel for Wide {
    const CLEAR: Self = Wide([0.;4]);
    fn transparent(self)->bool {self.0[3]<=0.}
    fn alpha_byte(self)->u8 {(self.0[3].clamp(0.,1.)*255.).round() as u8}
    fn srgb(self,format:Format)->Color {color::to_srgb_color(self.0,format.space)}
    fn blend(self,pixels:&mut Backing,i:usize,format:Format,alpha:f32,clear:bool) {
        let Backing::Wide(v)=pixels else {return};
        let dst=&mut v[i*4..i*4+4];
        let old=[dst[0],dst[1],dst[2],dst[3]];
        if clear {
            let a=old[3]*(1.-alpha);
            format.store(dst,if a<=0. {[0.;4]} else {[old[0],old[1],old[2],a]});
            return
        }
        let [r,g,b,a]=self.0;
        let a=a*alpha;
        if a<=0. {return}
        let back=old[3]*(1.-a);
        let total=a+back;
        let mix=|s:f32,d:f32|(s*a+d*back)/total;
        format.store(dst,[mix(r,old[0]),mix(g,old[1]),mix(b,old[2]),total]);
    }
    fn composite(self,pixels:&mut Backing,i:usize,format:Format,alpha:f32,op:CompositeOp,clip:f32) {
        let Backing::Wide(v)=pixels else {return};
        let dst=&mut v[i*4..i*4+4];
        let [r,g,b,a]=self.0;
        let max=if format.float {f32::INFINITY} else {1.};
        let out=compose([dst[0],dst[1],dst[2],dst[3]],[r,g,b],a*alpha,op,clip,max,0.);
        format.store(dst,out);
    }
}

/// The `getContext("2d", settings)` a canvas's context was made with.
#[derive(Clone,Copy,Debug)]
pub(crate) struct ContextAttributes {
    pub alpha:bool,pub color_space:ColorSpace,pub desynchronized:bool,pub will_read_frequently:bool,
    /// `colorType: "float16"`.
    pub float:bool,
    /// `toneMapping: {mode: "extended"}`.
    pub extended_tone_mapping:bool,
}
impl Default for ContextAttributes {
    fn default()->Self {Self{alpha:true,color_space:ColorSpace::Srgb,desynchronized:false,will_read_frequently:false,
        float:false,extended_tone_mapping:false}}
}
impl ContextAttributes {
    pub fn format(self)->Format {Format{space:self.color_space,float:self.float}}
    fn wide(self)->bool {self.float || self.color_space!=ColorSpace::Srgb}
    pub fn bytes_per_pixel(self)->usize {if self.wide() {16} else {4}}
}
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum Direction { Ltr, Rtl, Inherit }
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub(crate) enum SmoothingQuality { Low, Medium, High }
/// `letterSpacing` / `wordSpacing`: a CSS length, font-relative ones resolved at use.
#[derive(Clone,Debug)]
pub(crate) struct Spacing { pub raw:String, value:f32, per_em:f32 }
impl Default for Spacing {
    fn default()->Self {Self{raw:"0px".into(),value:0.,per_em:0.}}
}
impl Spacing {
    pub fn parse(css:&str)->Option<Self> {
        let raw=css.trim().to_ascii_lowercase();
        let units=[("rem",16.,0.),("em",0.,1.),("ic",0.,1.),("ex",0.,0.5),("ch",0.,0.5),("px",1.,0.),("pt",96./72.,0.),
            ("pc",16.,0.),("in",96.,0.),("cm",96./2.54,0.),("mm",96./25.4,0.),("q",96./101.6,0.)];
        let number=|s:&str|s.parse::<f32>().ok().filter(|v|v.is_finite());
        for (unit,px,em) in units {
            if let Some(n)=raw.strip_suffix(unit) {
                let n=number(n)?;
                return Some(Self{value:n*px,per_em:n*em,raw});
            }
        }
        (number(&raw)?==0.).then(Self::default)
    }
    fn px(&self,font_size:f32)->f32 {self.value+self.per_em*font_size}
}
#[derive(Clone)]
pub(crate) struct Canvas2dState {
    pub transform: Matrix, pub fill_style: PaintStyle, pub stroke_style: PaintStyle, pub global_alpha:f32,
    pub composite:CompositeOp,
    pub line_width:f32,pub line_cap:LineCap,pub line_join:LineJoin,pub miter_limit:f32,
    pub line_dash:Vec<f32>,pub line_dash_offset:f32,pub font:CanvasFont,
    pub text_align:TextAlign,pub text_baseline:TextBaseline,pub shadow_color:Color,pub shadow_text:Option<std::rc::Rc<str>>,
    pub shadow_blur:f32,pub shadow_offset_x:f32,pub shadow_offset_y:f32,
    /// `imageSmoothingEnabled`: `drawImage` filters bilinearly; off, it takes the nearest pixel.
    pub image_smoothing:bool,
    pub smoothing_quality:SmoothingQuality,pub direction:Direction,
    /// `filter` as set, and its functions.
    pub filter:FilterValue,pub filters:Rc<[Filter]>,
    pub letter_spacing:Spacing,pub word_spacing:Spacing,
    pub font_kerning:&'static str,pub font_stretch:&'static str,pub font_variant_caps:&'static str,
    pub text_rendering:&'static str,pub lang:Rc<str>,
    clip_mask:Option<Rc<Mask>>,
}
impl Default for Canvas2dState {
    fn default()->Self { Self {
        transform:IDENTITY,fill_style:PaintStyle::Color(Color::BLACK,None),stroke_style:PaintStyle::Color(Color::BLACK,None),
        global_alpha:1.,composite:CompositeOp::SourceOver,line_width:1.,line_cap:LineCap::Butt,line_join:LineJoin::Miter,miter_limit:10.,
        line_dash:vec![],line_dash_offset:0.,font:CanvasFont::default(),
        text_align:TextAlign::Start,text_baseline:TextBaseline::Alphabetic,shadow_color:Color::TRANSPARENT,shadow_text:None,
        shadow_blur:0.,shadow_offset_x:0.,shadow_offset_y:0.,image_smoothing:true,clip_mask:None,
        smoothing_quality:SmoothingQuality::Low,direction:Direction::Inherit,filter:Default::default(),
        letter_spacing:Spacing::default(),word_spacing:Spacing::default(),filters:Rc::from([]),
        font_kerning:"auto",font_stretch:"normal",font_variant_caps:"normal",text_rendering:"auto",lang:"inherit".into(),
    } }
}
#[derive(Clone,Default)]
struct Subpath { points:Vec<P>, closed:bool }
#[derive(Default)]
pub(crate) struct Path { parts:Vec<Subpath>, count:usize }
impl Path {
    fn start(&mut self,p:P) {
        if finite(p) && self.count < MAX_PATH_SEGMENTS {
            self.parts.push(Subpath{points:vec![p],closed:false}); self.count+=1;
        }
    }
    fn line(&mut self,p:P) {
        if !finite(p) || self.count>=MAX_PATH_SEGMENTS {return}
        let Some(last)=self.parts.last_mut() else {self.start(p);return};
        if last.closed { let first=last.points[0]; self.start(first); self.line(p); }
        else if last.points.last()!=Some(&p) { last.points.push(p); self.count+=1; }
    }
    fn current(&self)->Option<P> {
        self.parts.last().and_then(|part|if part.closed {part.points.first()} else {part.points.last()}).copied()
    }
    fn close(&mut self) {if let Some(part)=self.parts.last_mut() {part.closed=true;}}
    fn cubic(&mut self,a:P,b:P,c:P,d:P,depth:u8) {
        if self.count>=MAX_PATH_SEGMENTS {return}
        let chord=minus(d,a);
        let distance=|p| {let v=minus(p,a); let t=(dot(v,chord)/dot(chord,chord)).clamp(0.,1.);
            if t.is_finite() {len(minus(v,times(chord,t)))} else {len(v)}};
        if depth==10 || distance(b).max(distance(c))<=0.25 {self.line(d);return}
        let (ab,bc,cd)=(mid(a,b),mid(b,c),mid(c,d));
        let (abc,bcd)=(mid(ab,bc),mid(bc,cd));
        let m=mid(abc,bcd);
        self.cubic(a,ab,abc,m,depth+1); self.cubic(m,bcd,cd,d,depth+1);
    }
}
/// Half-open bitmap bounds of writes since the last presentation. A clear
/// supersedes older writes and can run directly on the retained GPU image.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Damage {
    pub clear: bool,
    bounds: Option<(i32,i32,i32,i32)>,
    /// The GPU bitmap changed: the next commit presents it, with nothing to upload.
    present: bool,
}

impl Damage {
    const CLEAR: Self = Self { clear: true, bounds: None, present: false };
    const PRESENT: Self = Self { clear: false, bounds: None, present: true };

    fn include(&mut self, (l,t,r,b):(i32,i32,i32,i32)) {
        if l>=r || t>=b {return}
        self.bounds=Some(match self.bounds {
            Some((x,y,u,v))=>(x.min(l),y.min(t),u.max(r),v.max(b)),
            None=>(l,t,r,b),
        });
    }

    pub fn rect(self)->Option<[u32;4]> {
        self.bounds.map(|(l,t,r,b)|[l as u32,t as u32,(r-l) as u32,(b-t) as u32])
    }

    pub fn pending(self)->bool { self.clear || self.bounds.is_some() || self.present }
}

/// Loss is visible until restoration, including during dispatch and after cancellation.
#[derive(Clone,Copy,PartialEq,Eq)]
pub(crate) enum ContextLoss { None, Pending, Reported }

pub(crate) struct CanvasSurface {
    pub handle:CanvasHandle,pub width:u32,pub height:u32,pixels:Backing,pub damage:Damage,
    pub state:Canvas2dState,pub stack:Vec<Canvas2dState>,path:Path,
    /// Cleared for good once a picture another origin may not read is drawn in.
    pub origin_clean:bool,
    pub attributes:ContextAttributes,
    /// What `direction: inherit` resolves to, from the canvas element.
    pub inherited_rtl:bool,
    /// Whether the `lang` the canvas element inherits is Turkish or Azeri.
    pub inherited_turkic:bool,
    /// The document's faces when the font in use names a downloaded or Ahem one; `None`
    /// draws with the built-in glyphs.
    pub faces:Option<TextFaces>,
    /// The context is an `ImageBitmapRenderingContext`, which only takes whole bitmaps.
    pub bitmap_renderer:bool,
    layers:Vec<Layer>,
    /// Where the bitmap lives; `pixels` holds it only while `Cpu`.
    residency:Residency,
    /// The canvas's surface on its origin's GPU device: the bitmap while `Gpu`, otherwise the
    /// CPU bitmap as of the last commit.
    pub(crate) gpu:Option<CanvasGpu>,
    /// The GPU canvas `image_source` pinned for the `drawImage` about to run here.
    pub(crate) gpu_image:Option<GpuImage>,
    pub(crate) context_loss:ContextLoss,
    /// Moves of the bitmap back from the GPU since it was made.
    demotions:u8,
}
/// An open `beginLayer()`: what `endLayer()` returns to.
struct Layer {
    /// The bitmap under the layer; `None` when the layers' budget was spent and drawing goes
    /// straight to it.
    under:Option<Backing>,
    damage:Damage,
    state:Canvas2dState,
    /// `beginLayer({filter})`, applied before the context's own.
    filters:Vec<Filter>,
    /// The `save()` depth it was opened at.
    depth:usize,
}
impl CanvasSurface {
    pub fn new(handle:CanvasHandle,width:u32,height:u32)->Self {
        Self {handle,width,height,pixels:Backing::Srgb8(Vec::new()),damage:Damage::CLEAR,
            state:Default::default(),stack:vec![],path:Path::default(),origin_clean:true,
            attributes:Default::default(),inherited_rtl:false,inherited_turkic:false,faces:None,bitmap_renderer:false,layers:vec![],
            residency:Residency::Empty,gpu:None,gpu_image:None,context_loss:ContextLoss::None,demotions:0}
    }
    /// Fixes the context's settings on a surface nothing has been drawn on.
    pub fn set_attributes(&mut self,attributes:ContextAttributes) {
        let wide=self.wide();
        self.attributes=attributes;
        if self.residency==Residency::Cpu && attributes.wide()!=wide {self.pixels=self.blank();}
        self.flatten((0,0,self.width as i32,self.height as i32));
    }
    /// The bitmap's size as the page's canvas budget counts it, wherever it lives.
    pub fn byte_len(&self)->usize {self.width as usize*self.height as usize*self.attributes.bytes_per_pixel()}
    /// CPU memory the bitmap and its open layers take now.
    pub fn cpu_bytes(&self)->usize {
        self.pixels.byte_len()+self.layers.iter().filter_map(|l|l.under.as_ref()).map(Backing::byte_len).sum::<usize>()
    }
    pub fn residency(&self)->Residency {self.residency}
    /// Nothing has been drawn since the bitmap was made or cleared.
    pub fn is_empty(&self)->bool {self.residency==Residency::Empty}
    /// The GPU lost the bitmap or failed its surface: the next commit says so to the page.
    pub(crate) fn gpu_failed(&self)->bool {self.context_loss==ContextLoss::Pending || self.gpu.as_ref().is_some_and(CanvasGpu::failed)}
    pub(crate) fn is_context_lost(&self)->bool {self.context_loss==ContextLoss::Reported || self.gpu_failed()}
    fn wide(&self)->bool {self.attributes.wide()}
    /// The cleared bitmap in CPU memory.
    fn blank(&self)->Backing {
        let mut pixels=Backing::new(self.wide(),self.width as usize*self.height as usize);
        if !self.attributes.alpha {
            match &mut pixels {
                Backing::Srgb8(v)=>for p in v.chunks_exact_mut(4) {p[3]=255;},
                Backing::Wide(v)=>for p in v.chunks_exact_mut(4) {p[3]=1.;},
            }
        }
        pixels
    }
    /// 8-bit sRGB rows of `[x, y, w, h]` (inside the bitmap) while no CPU memory holds it: a
    /// read of the GPU bitmap, which stays there, or the cleared bitmap.
    fn uncached(&self,rect:[u32;4])->Vec<u8> {
        let n=rect[2] as usize*rect[3] as usize*4;
        if let (Residency::Gpu,Some(gpu))=(self.residency,&self.gpu) {
            // A lost device shows transparent black until `contextlost` resets the bitmap.
            return gpu.readback(rect).unwrap_or_else(|_|vec![0;n])
        }
        let mut rows=vec![0;n];
        if !self.attributes.alpha {for p in rows.chunks_exact_mut(4) {p[3]=255;}}
        rows
    }
    /// The part of `[x, y, w, h]` inside the bitmap.
    fn inside(&self,x:i32,y:i32,w:u32,h:u32)->Option<[u32;4]> {
        let (x,y)=(i64::from(x),i64::from(y));
        let (l,r)=(x.max(0),(x+i64::from(w)).min(i64::from(self.width)));
        let (t,b)=(y.max(0),(y+i64::from(h)).min(i64::from(self.height)));
        (l<r && t<b).then(||[l as u32,t as u32,(r-l) as u32,(b-t) as u32])
    }
    /// Brings the bitmap into CPU memory for a drawing only the CPU runs.
    fn cpu(&mut self) {
        match self.residency {
            Residency::Cpu=>{}
            Residency::Empty=>{
                self.pixels=self.blank();
                self.residency=Residency::Cpu;
            }
            Residency::Gpu=>{
                let read=self.gpu.as_ref().map(|gpu|gpu.readback([0,0,self.width,self.height]).inspect(|_|gpu.note_move(false)));
                self.residency=Residency::Cpu;
                self.demotions=self.demotions.saturating_add(1);
                match read {
                    Some(Ok(rgba))=>self.pixels=Backing::Srgb8(rgba),
                    // The device went with the bitmap: it starts over, and the page hears why.
                    _=>{
                        self.pixels=self.blank();
                        self.gpu=None;
                        self.context_loss=ContextLoss::Pending;
                        self.damage=Damage::CLEAR;
                    }
                }
            }
        }
    }
    /// The drawing state as a GPU op takes it; `None` for one only the CPU draws.
    fn gpu_draw(&self)->Option<wt::GpuCanvas2dDraw> {
        let s=&self.state;
        if self.wide() || self.bitmap_renderer || !self.layers.is_empty() || s.clip_mask.is_some() {return None}
        let composite=gpu_composite(s.composite)?;
        let filters=filter::gpu_steps(&s.filters)?;
        let shadow=(s.shadow_color.a>0 && (s.shadow_offset_x!=0. || s.shadow_offset_y!=0. || s.shadow_blur>0.)).then(||
            wt::GpuCanvas2dShadow{offset:[s.shadow_offset_x,s.shadow_offset_y],blur:s.shadow_blur.min(2.*MAX_SHADOW_SIGMA),
                color:unit_rgba(s.shadow_color)});
        // The GPU draws a shadow under its picture in one source-over pass.
        if shadow.is_some() && (composite!=wt::GpuCompositeOp::SourceOver || s.global_alpha!=1.) {return None}
        Some(wt::GpuCanvas2dDraw{transform:s.transform,clip:wt::GpuCanvas2dClip::None,global_alpha:s.global_alpha,
            composite,filters,shadow})
    }
    /// Whether a GPU `drawImage` of the current state may run here: the canvas has a GPU
    /// surface and has not bounced back to the CPU too often.
    pub(crate) fn takes_gpu_image(&self)->bool {
        self.gpu.is_some() && (self.residency==Residency::Gpu || self.demotions<MAX_DEMOTIONS) && self.gpu_draw().is_some()
    }
    /// Whether a `drawImage` here is worth a GPU surface: a filter, a shadow or a large picture.
    pub(crate) fn wants_gpu_image(&self,source_pixels:f32)->bool {
        let s=&self.state;
        self.demotions<MAX_DEMOTIONS && self.gpu_draw().is_some() && (self.residency==Residency::Gpu || !s.filters.is_empty()
            || (s.shadow_color.a>0 && (s.shadow_offset_x!=0. || s.shadow_offset_y!=0. || s.shadow_blur>0.))
            || source_pixels>=GPU_DRAW_AREA)
    }
    /// Makes the GPU surface hold the bitmap: what changed in CPU memory since the last commit
    /// goes up, and a cleared bitmap clears it.
    fn sync_gpu(&self)->Result<(),wt::GpuError> {
        let Some(gpu)=&self.gpu else {return Err(wt::GpuError::Validation("no GPU surface for the canvas".into()))};
        match self.residency {
            Residency::Gpu=>Ok(()),
            Residency::Empty=>if gpu.written() || !self.attributes.alpha {gpu.clear()} else {Ok(())},
            Residency::Cpu=>{
                let fresh=!gpu.written();
                if self.damage.clear && !fresh {gpu.clear()?;}
                // A surface made after the bitmap was drawn on takes all of it.
                let rect=if fresh && !self.damage.clear {Some([0,0,self.width,self.height])} else {self.damage.rect()};
                let Some([x,y,w,h])=rect else {return Ok(())};
                gpu.upload([x,y,w,h],self.get_image_data(x as i32,y as i32,w,h))
            }
        }
    }
    /// Moves the bitmap onto its GPU surface for an op the GPU runs.
    fn to_gpu(&mut self)->bool {
        if self.residency==Residency::Gpu {return true}
        let moved=self.sync_gpu();
        if moved.is_err() {
            self.lose_gpu();
            return false
        }
        if self.residency==Residency::Cpu {
            if let Some(gpu)=&self.gpu {gpu.note_move(true);}
        }
        self.pixels=Backing::Srgb8(Vec::new());
        self.residency=Residency::Gpu;
        // The surface holds every change so far; it presents at the next commit.
        self.damage=Damage::PRESENT;
        true
    }
    /// Queues `op` on the GPU bitmap; a device that fails takes the bitmap with it.
    fn gpu_op(&mut self,op:wt::GpuCanvas2dOp) {
        let done=self.gpu.as_ref().map(|gpu|gpu.record(op));
        self.damage.present=true;
        if !matches!(done,Some(Ok(()))) {self.lose_gpu();}
    }
    /// Brings the GPU surface up to date and presents it as the canvas's next frame.
    pub(crate) fn present_gpu(&mut self)->Result<wt::GpuCanvasSurface,wt::GpuError> {
        self.sync_gpu()?;
        self.gpu.as_ref().ok_or_else(||wt::GpuError::Validation("no GPU surface for the canvas".into()))?.present()
    }
    /// The canvas stops using the GPU: a bitmap there comes into CPU memory first.
    pub(crate) fn leave_gpu(&mut self) {
        if self.residency==Residency::Gpu {self.cpu();}
        self.gpu=None;
        self.gpu_image=None;
    }
    /// The GPU device is gone. A bitmap it held starts over cleared and `contextlost` is due;
    /// one in CPU memory goes up whole to the next surface.
    pub(crate) fn lose_gpu(&mut self) {
        self.gpu=None;
        self.gpu_image=None;
        if self.residency==Residency::Gpu {
            self.pixels=Backing::Srgb8(Vec::new());
            self.residency=Residency::Empty;
            self.damage=Damage::CLEAR;
            self.context_loss=ContextLoss::Pending;
        }
    }
    /// The bitmap as 8-bit sRGB: the page's picture of it.
    pub fn srgb8(&self)->Cow<'_,[u8]> {
        if self.residency!=Residency::Cpu {return Cow::Owned(self.uncached([0,0,self.width,self.height]))}
        match &self.pixels {
            Backing::Srgb8(v)=>Cow::Borrowed(v),
            Backing::Wide(v)=>{
                let conversion=Conversion::new(self.attributes.color_space,ColorSpace::Srgb);
                Cow::Owned(v.chunks_exact(4).flat_map(|p|{
                    let [r,g,b]=conversion.apply([p[0],p[1],p[2]]);
                    color::pack([r,g,b,p[3]])
                }).collect())
            }
        }
    }
    /// The bitmap as another drawing takes it, nothing clipped.
    pub fn source_pixels(&self)->Pixels {
        if self.residency!=Residency::Cpu && self.wide() {
            let Backing::Wide(rgba)=self.blank() else {unreachable!("a wide bitmap stores floats")};
            return Pixels::Wide(Arc::new(WideImage{width:self.width,height:self.height,
                space:self.attributes.color_space,float:self.attributes.float,rgba}))
        }
        if self.residency!=Residency::Cpu {return Pixels::Srgb8(self.uncached([0,0,self.width,self.height]))}
        match &self.pixels {
            Backing::Srgb8(v)=>Pixels::Srgb8(v.clone()),
            Backing::Wide(v)=>Pixels::Wide(Arc::new(WideImage{width:self.width,height:self.height,
                space:self.attributes.color_space,float:self.attributes.float,rgba:v.clone()})),
        }
    }
    /// An `alpha: false` bitmap is always opaque: what was drawn sits on black.
    fn flatten(&mut self,(l,t,r,b):(i32,i32,i32,i32)) {
        if self.attributes.alpha || !self.layers.is_empty() || self.residency!=Residency::Cpu {return}
        let (l,r)=(l.clamp(0,self.width as i32) as usize,r.clamp(0,self.width as i32) as usize);
        let (t,b)=(t.clamp(0,self.height as i32) as usize,b.clamp(0,self.height as i32) as usize);
        if l>=r {return}
        for y in t..b {
            let row=y*self.width as usize;
            let span=(row+l)*4..(row+r)*4;
            match &mut self.pixels {
                Backing::Srgb8(v)=>for p in v[span].chunks_exact_mut(4) {
                    if p[3]==255 {continue}
                    for i in 0..3 {p[i]=((u32::from(p[i])*u32::from(p[3])+127)/255) as u8;}
                    p[3]=255;
                },
                Backing::Wide(v)=>{
                    let format=self.attributes.format();
                    for p in v[span].chunks_exact_mut(4) {
                        let a=p[3];
                        if a>=1. {continue}
                        format.store(p,[p[0]*a,p[1]*a,p[2]*a,1.]);
                    }
                }
            }
        }
    }
    pub fn clear_bitmap(&mut self) {
        self.damage=Damage::CLEAR;
        if !self.layers.is_empty() {
            self.pixels.clear();
            return
        }
        // No pixel memory stands for a cleared bitmap; queued GPU ops have nothing left to draw.
        if let Some(gpu)=&self.gpu {gpu.discard();}
        self.pixels=Backing::Srgb8(Vec::new());
        self.residency=Residency::Empty;
    }
    /// `reset()`: a cleared bitmap, no path, no saved states and the default state.
    pub fn reset(&mut self) {
        if let Some(base)=self.layers.drain(..).find_map(|l|l.under) {self.pixels=base;}
        self.clear_bitmap();
        self.state=Canvas2dState::default();self.stack.clear();self.begin_path();
    }
    /// A new bitmap: it is cleared and takes no pixel memory until drawn on. A GPU surface of
    /// another size goes now; the taint stays with the canvas.
    pub fn resize(&mut self,w:u32,h:u32) {
        self.layers.clear();
        if (w,h)!=(self.width,self.height) {self.gpu=None;}
        self.width=w;
        self.height=h;
        self.demotions=0;
        self.gpu_image=None;
        self.reset();
    }
    pub fn gradient_ids(&self)->impl Iterator<Item=u64> + '_ {
        std::iter::once(&self.state).chain(&self.stack).chain(self.layers.iter().map(|l|&l.state))
            .flat_map(|s|[&s.fill_style,&s.stroke_style])
            .filter_map(|s|if let PaintStyle::Object(id,_)=s {Some(*id)} else {None})
    }
    /// The `CanvasFilter` objects that `filter` gives back here or after a `restore()`.
    pub fn filter_ids(&self)->impl Iterator<Item=u64> + '_ {
        std::iter::once(&self.state).chain(&self.stack).chain(self.layers.iter().map(|l|&l.state))
            .filter_map(|s|if let FilterValue::Object(id)=s.filter {Some(id)} else {None})
    }
    pub fn save(&mut self) {if self.stack.len()<MAX_SAVE_DEPTH {self.stack.push(self.state.clone());}}
    /// `false` when the innermost open entry is a layer, which only `endLayer()` closes.
    pub fn restore(&mut self)->bool {
        if self.layers.last().is_some_and(|l|l.depth==self.stack.len()) {return false}
        if let Some(s)=self.stack.pop() {self.state=s;}
        true
    }
    pub fn has_open_layers(&self)->bool {!self.layers.is_empty()}
    /// `beginLayer()`: drawing goes to a clear bitmap that `endLayer()` composites as one image.
    pub fn begin_layer(&mut self,filters:Vec<Filter>) {
        if self.layers.len()>=MAX_SAVE_DEPTH {return}
        self.cpu();
        let held=self.layers.iter().filter(|l|l.under.is_some()).count();
        let fits=(held+1).saturating_mul(self.byte_len())<=MAX_CANVAS_PIXELS*4;
        let (wide,pixels)=(self.wide(),self.width as usize*self.height as usize);
        let under=fits.then(||std::mem::replace(&mut self.pixels,Backing::new(wide,pixels)));
        self.layers.push(Layer{under,damage:self.damage,state:self.state.clone(),filters,depth:self.stack.len()});
        if fits {
            // The clip applies once, when the layer composites.
            let s=&mut self.state;
            (s.global_alpha,s.composite,s.shadow_color,s.clip_mask)=(1.,CompositeOp::SourceOver,Color::TRANSPARENT,None);
            s.shadow_text=None;
            (s.shadow_blur,s.shadow_offset_x,s.shadow_offset_y)=(0.,0.,0.);
            (s.filter,s.filters)=Default::default();
        }
    }
    /// `false` when no layer is open at this `save()` depth.
    pub fn end_layer(&mut self)->bool {
        if self.layers.last().is_none_or(|l|l.depth!=self.stack.len()) {return false}
        let Some(layer)=self.layers.pop() else {return false};
        self.state=layer.state;
        if let Some(under)=layer.under {
            self.damage=layer.damage;
            let child=std::mem::replace(&mut self.pixels,under);
            let mut filters=layer.filters;
            filters.extend_from_slice(&self.state.filters);
            let region=Region{x:0,y:0,w:self.width as usize,h:self.height as usize};
            match child {
                Backing::Srgb8(mut rgba)=>{
                    filter::apply(&filters,&mut rgba,region);
                    self.draw_pixels(region,rgba);
                }
                Backing::Wide(mut rgba)=>{
                    // Filters work on 8-bit sRGB; without one the layer keeps its range.
                    if !filters.is_empty() {
                        let format=self.attributes.format();
                        let mut narrow:Vec<u8>=rgba.chunks_exact(4).flat_map(|p|{
                            let c=Wide([p[0],p[1],p[2],p[3]]).srgb(format);
                            [c.r,c.g,c.b,c.a]
                        }).collect();
                        filter::apply(&filters,&mut narrow,region);
                        self.draw_pixels(region,narrow);
                    } else {
                        rgba.shrink_to_fit();
                        self.draw_region(region,&|i|Wide([rgba[i*4],rgba[i*4+1],rgba[i*4+2],rgba[i*4+3]]));
                    }
                }
            }
        }
        true
    }
    pub fn set_transform(&mut self,m:Matrix) {if m.iter().all(|v|v.is_finite()) {self.state.transform=m;}}
    pub fn transform(&mut self,m:Matrix) {self.set_transform(product(self.state.transform,m));}
    pub fn reset_transform(&mut self) {self.state.transform=IDENTITY;}
    pub fn translate(&mut self,x:f32,y:f32) {self.transform([1.,0.,0.,1.,x,y]);}
    pub fn scale(&mut self,x:f32,y:f32) {self.transform([x,0.,0.,y,0.,0.]);}
    pub fn rotate(&mut self,a:f32) {let (s,c)=a.sin_cos();self.transform([c,s,-s,c,0.,0.]);}
    pub fn begin_path(&mut self) { self.path=Path::default(); }
    /// `isPointInPath`: `(x, y)` is in bitmap coordinates; a point on the path is inside.
    pub fn is_point_in_path(&self,x:f32,y:f32,rule:FillRule)->bool {contains(&self.path.parts,(x,y),rule)}
    /// `isPointInStroke`: whether the current stroke would ink `(x, y)`, in bitmap coordinates.
    pub fn is_point_in_stroke(&self,x:f32,y:f32)->bool {
        self.stroke_outlines().is_some_and(|(outlines,_)|contains(&outlines,(x,y),FillRule::NonZero))
    }
    /// Swaps the current default path for `path`, as a `Path2D` drawn in its place does.
    pub fn swap_path(&mut self,path:Path)->Path {std::mem::replace(&mut self.path,path)}
    pub fn close_path(&mut self) {self.path.close();}
    pub fn move_to(&mut self,x:f32,y:f32) {self.path.start(map(self.state.transform,(x,y)));}
    pub fn line_to(&mut self,x:f32,y:f32) {self.path.line(map(self.state.transform,(x,y)));}
    pub fn rect(&mut self,x:f32,y:f32,w:f32,h:f32) {
        self.move_to(x,y);self.line_to(x+w,y);self.line_to(x+w,y+h);self.line_to(x,y+h);self.close_path();
    }
    pub fn quadratic_curve_to(&mut self,cx:f32,cy:f32,x:f32,y:f32) {
        let m=self.state.transform;
        let (b,d)=(map(m,(cx,cy)),map(m,(x,y)));
        if !finite(b)||!finite(d) {return}
        if self.path.current().is_none() {self.path.start(b);}
        if let Some(a)=self.path.current() {
            self.path.cubic(a,plus(a,times(minus(b,a),2./3.)),plus(d,times(minus(b,d),2./3.)),d,0);
        }
    }
    pub fn bezier_curve_to(&mut self,x1:f32,y1:f32,x2:f32,y2:f32,x:f32,y:f32) {
        let m=self.state.transform;
        let (b,c,d)=(map(m,(x1,y1)),map(m,(x2,y2)),map(m,(x,y)));
        if ![b,c,d].into_iter().all(finite) {return}
        if self.path.current().is_none() {self.path.start(b);}
        if let Some(a)=self.path.current() {self.path.cubic(a,b,c,d,0);}
    }
    pub fn ellipse(&mut self,x:f32,y:f32,rx:f32,ry:f32,rot:f32,start:f64,end:f64,ccw:bool) {
        // Angles are doubles: `arc(..., 0, 1e300)` is a full circle.
        let raw=if ccw {start-end} else {end-start};
        // Whole turns against the drawing direction still go once round.
        let turn=raw.rem_euclid(TAU64);
        let sweep=if raw>=TAU64 || (turn==0. && raw!=0.) {TAU64} else {turn} * if ccw {-1.} else {1.};
        let r=axis_scale(self.state.transform)*rx.max(ry);
        if !r.is_finite() || rx<0. || ry<0. || !sweep.is_finite() {return}
        let step=f64::from((2.*(1.-0.1/r).clamp(-1.,1.).acos()).clamp(0.02,0.25));
        let steps=(sweep.abs()/step).ceil().clamp(1.,512.) as usize;
        let first=start.rem_euclid(TAU64);
        let (s,c)=rot.sin_cos();
        // A short first and last chord keep a wide stroke's ends square to the curve.
        let lead=(step/4.).min(0.01).min(sweep.abs()/2.)*sweep.signum();
        let inner=(sweep!=0.).then_some([lead,sweep-lead]);
        let at=|turn:f64,path:&mut Self| {
            let (v,u)=(first+turn).sin_cos();
            let (v,u)=(v as f32,u as f32);
            path.line_to(x+rx*u*c-ry*v*s,y+rx*u*s+ry*v*c);
        };
        at(0.,self);
        if let Some([a,_])=inner {at(a,self);}
        for i in 1..steps {at(sweep*i as f64/steps as f64,self);}
        if let Some([_,b])=inner {at(b,self);}
        at(sweep,self);
    }
    pub fn arc(&mut self,x:f32,y:f32,r:f32,start:f64,end:f64,ccw:bool) {self.ellipse(x,y,r,r,0.,start,end,ccw);}
    pub fn arc_to(&mut self,x1:f32,y1:f32,x2:f32,y2:f32,r:f32) {
        let corner=(x1,y1);
        let Some(p)=self.path.current() else {self.move_to(x1,y1);return};
        let Some(m)=inverse(self.state.transform) else {return};
        let (u,v)=(unit(minus(map(m,p),corner)),unit(minus((x2,y2),corner)));
        let angle=dot(u,v).clamp(-1.,1.).acos()/2.;
        if !angle.is_finite() || cross(u,v).abs()<1e-6 || r<=0. {self.line_to(x1,y1);return}
        let center=plus(corner,times(unit(plus(u,v)),r/angle.sin()));
        let rad=|d|minus(plus(corner,times(d,r/angle.tan())),center);
        let (a,b)=(rad(u),rad(v));
        self.arc(center.0,center.1,r,f64::from(a.1.atan2(a.0)),f64::from(b.1.atan2(b.0)),cross(u,v)>0.);
    }
    /// `radii` are the `(x, y)` radii of the top left, top right, bottom right and bottom left
    /// corners; a negative width or height mirrors the outline and its direction.
    pub fn round_rect(&mut self,x:f32,y:f32,w:f32,h:f32,mut radii:[(f32,f32);4]) {
        if radii.iter().any(|&(a,b)|!a.is_finite() || !b.is_finite() || a<0. || b<0.) {return}
        if ![x,y,w,h].iter().all(|v|v.is_finite()) {return}
        let (l,t)=(x.min(x+w),y.min(y+h));
        if w<0. {radii.swap(0,1);radii.swap(3,2);}
        if h<0. {radii.swap(0,3);radii.swap(1,2);}
        let (aw,ah)=(w.abs(),h.abs());
        let [a,b,c,d]=radii;
        let fit=|side:f32,sum:f32|if sum>side {side/sum} else {1.};
        let k=fit(aw,a.0+b.0).min(fit(ah,b.1+c.1)).min(fit(aw,c.0+d.0)).min(fit(ah,d.1+a.1));
        let [a,b,c,d]=radii.map(|(x,y)|if x==0. || y==0. {(0.,0.)} else {(x*k,y*k)});
        let start=self.path.parts.len();
        self.move_to(l+a.0,t);
        let quarter=TAU64/4.;
        for (cx,cy,(rx,ry),from) in [(l+aw-b.0,t+b.1,b,-quarter),(l+aw-c.0,t+ah-c.1,c,0.),
            (l+d.0,t+ah-d.1,d,quarter),(l+a.0,t+a.1,a,2.*quarter)] {
            if rx==0. {self.line_to(cx,cy);} else {self.ellipse(cx,cy,rx,ry,0.,from,from+quarter,false);}
        }
        self.close_path();
        if (w<0.)!=(h<0.) {
            if let Some(part)=self.path.parts.get_mut(start) {part.points.reverse();}
        }
        self.move_to(x,y);
    }
}
/// Whether `p` is inside, or on the edge of, the area `parts` fill under `rule`.
fn contains(parts:&[Subpath],p:P,rule:FillRule)->bool {
    let mut winding=0i32;
    for part in parts {
        let n=part.points.len();
        if n<2 {continue}
        for i in 0..n {
            let (a,b)=(part.points[i],part.points[(i+1)%n]);
            let (ab,ap)=(minus(b,a),minus(p,a));
            let side=cross(ab,ap);
            let along=dot(ap,ab);
            if dot(ab,ab)>0. && side.abs()<=1e-4*len(ab) && along>=0. && along<=dot(ab,ab) {return true}
            if a.1<=p.1 && b.1>p.1 && side>0. {winding+=1;}
            else if a.1>p.1 && b.1<=p.1 && side<0. {winding-=1;}
        }
    }
    if rule==FillRule::EvenOdd {winding & 1 != 0} else {winding!=0}
}
/// Where a drawing's own pixels lie on the bitmap.
#[derive(Clone,Copy)]
struct Region { x:i32,y:i32,w:usize,h:usize }
/// A mask and its position in output pixel coordinates.
struct Mask { x:i32,y:i32,w:usize,h:usize,data:Vec<u8> }
impl Mask {
    fn coverage_at(&self,x:i32,y:i32)->u8 {
        if x<self.x || y<self.y || x>=self.x+self.w as i32 || y>=self.y+self.h as i32 {return 0}
        self.data[(y-self.y) as usize*self.w+(x-self.x) as usize]
    }
    fn bounds(lo:P,hi:P,width:u32,height:u32,margin:i32)->Self {
        let x=(lo.0.floor() as i32).clamp(-margin,width as i32+margin);
        let y=(lo.1.floor() as i32).clamp(-margin,height as i32+margin);
        let right=(hi.0.ceil() as i32).clamp(x,width as i32+margin);
        let bottom=(hi.1.ceil() as i32).clamp(y,height as i32+margin);
        let (w,h)=((right-x) as usize,(bottom-y) as usize);
        Self {x,y,w,h,data:vec![0;w*h]}
    }
    /// A Gaussian blur of standard deviation `sigma`: sampled where it is narrow, three box
    /// passes of the same variance (within 3%) where it is wide.
    fn blur(&mut self,sigma:f32) {
        if sigma<=0. || self.data.is_empty() {return}
        let (w,h)=(self.w,self.h);
        if sigma<4. {
            let reach=(3.*sigma).ceil() as isize;
            let mut kernel:Vec<f32>=(-reach..=reach).map(|i|(-((i*i) as f32)/(2.*sigma*sigma)).exp()).collect();
            let total:f32=kernel.iter().sum();
            kernel.iter_mut().for_each(|k|*k/=total);
            // One pass along `n` samples `step` apart; outside the mask is clear.
            let pass=|src:&[f32],dst:&mut [f32],n:usize,step:usize,i:usize,base:usize| {
                let from=(i as isize-reach).max(0);
                let to=(i as isize+reach).min(n as isize-1);
                dst[base+i*step]=(from..=to).map(|j|src[base+j as usize*step]*kernel[(j-i as isize+reach) as usize]).sum();
            };
            let input:Vec<f32>=self.data.iter().map(|&v|f32::from(v)).collect();
            let mut across=vec![0.;input.len()];
            for y in 0..h {for x in 0..w {pass(&input,&mut across,w,1,x,y*w);}}
            let mut down=vec![0.;input.len()];
            for x in 0..w {for y in 0..h {pass(&across,&mut down,h,w,y,x);}}
            for (out,v) in self.data.iter_mut().zip(down) {*out=v.round().clamp(0.,255.) as u8;}
            return
        }
        // Odd box widths `narrow` and `narrow + 2`, mixed so three passes have variance sigma².
        let mut narrow=((4.*sigma*sigma+1.).sqrt().floor() as usize).max(1);
        if narrow%2==0 {narrow-=1;}
        let n=narrow as f32;
        let narrow_passes=((12.*sigma*sigma-3.*n*n-12.*n-9.)/(-4.*n-4.)).round().clamp(0.,3.) as usize;
        let mut scratch=vec![0;self.data.len()];
        for i in 0..3 {
            let r=if i<narrow_passes {narrow/2} else {narrow/2+1};
            for y in 0..h {blur_line(&self.data,&mut scratch,y*w,w,1,r);}
            for x in 0..w {blur_line(&scratch,&mut self.data,x,h,w,r);}
        }
    }
}
fn blur_line(src:&[u8],dst:&mut [u8],base:usize,n:usize,stride:usize,r:usize) {
    let at=|i:usize|base+i*stride;
    let mut sum=(0..(r+1).min(n)).map(|i|src[at(i)] as u32).sum::<u32>();
    let span=2*r as u32+1;
    for i in 0..n {
        dst[at(i)]=((sum+span/2)/span) as u8;
        if i>=r {sum-=src[at(i-r)] as u32;}
        if i+r+1<n {sum+=src[at(i+r+1)] as u32;}
    }
}

struct Edge { x:f64,y:f64,end:f64,slope:f64,dir:i32 }
fn coverage(parts:&[Subpath],rule:FillRule,w:u32,h:u32,offset:P,pad:i32)->Mask {
    let mut edges=Vec::new();
    let (mut lo,mut hi)=((f32::INFINITY,f32::INFINITY),(f32::NEG_INFINITY,f32::NEG_INFINITY));
    for part in parts.iter().filter(|part|part.points.len()>=3) {
        let mut prev=*part.points.last().unwrap();
        for &p in &part.points {
            let (a,b,dir)=if prev.1<p.1 {(prev,p,1)} else {(p,prev,-1)};
            prev=p;
            let (a,b)=(plus(a,offset),plus(b,offset));
            if !finite(a)||!finite(b)||a.1==b.1 {continue}
            lo=(lo.0.min(a.0.min(b.0)),lo.1.min(a.1)); hi=(hi.0.max(a.0.max(b.0)),hi.1.max(b.1));
            if b.1 <= -(pad as f32) || a.1 >= (h as i32+pad) as f32 {continue}
            edges.push(Edge{x:a.0 as f64,y:a.1 as f64,end:b.1 as f64,
                slope:(b.0 as f64-a.0 as f64)/(b.1 as f64-a.1 as f64),dir});
        }
    }
    let spread=pad as f32;
    let mut mask=Mask::bounds(minus(lo,(spread,spread)),plus(hi,(spread,spread)),w,h,pad);
    if mask.data.is_empty() {return mask}
    edges.sort_by(|a,b|a.y.total_cmp(&b.y));
    let mut next=0;
    let mut active:Vec<&Edge>=vec![];
    let mut crossings=Vec::new();
    let mut row=vec![0u16;mask.w];
    for y in 0..mask.h {
        // The pixels this row covers: a thin outline leaves most of its box empty.
        let (mut from,mut to)=(mask.w,0);
        for sample in 0..4 {
            let sy=(mask.y+y as i32) as f64+(sample as f64+0.5)*0.25;
            while next<edges.len() && edges[next].y<=sy {active.push(&edges[next]);next+=1;}
            active.retain(|e|e.end>sy);
            crossings.clear();
            crossings.extend(active.iter().map(|e|(e.x+(sy-e.y)*e.slope,e.dir)));
            crossings.sort_unstable_by(|a,b|a.0.total_cmp(&b.0));
            let (mut winding,mut start)=(0,0.);
            let inside=|n:i32|if rule==FillRule::EvenOdd {n & 1 != 0} else {n!=0};
            for &(x,delta) in &crossings {
                let left=inside(winding); winding+=delta;
                if !left && inside(winding) {start=x;}
                if left && !inside(winding) {
                    let a=(start-mask.x as f64).clamp(0.,mask.w as f64);
                    let b=(x-mask.x as f64).clamp(0.,mask.w as f64);
                    // Only the pixels at the ends are covered in part.
                    let (first,end)=(a.floor() as usize,b.ceil() as usize);
                    if first<end {from=from.min(first);to=to.max(end);}
                    let mut edge=|i:usize| {
                        let amount=(b.min(i as f64+1.)-a.max(i as f64)).max(0.);
                        row[i]+=(amount*255.).round() as u16;
                    };
                    if first<end {edge(first);}
                    if first+1<end {
                        edge(end-1);
                        row[first+1..end-1].iter_mut().for_each(|v|*v+=255);
                    }
                }
            }
        }
        if from>=to {continue}
        let dest=&mut mask.data[y*mask.w+from..y*mask.w+to];
        for (d,v) in dest.iter_mut().zip(&mut row[from..to]) {*d=((*v+2)/4).min(255) as u8;*v=0;}
    }
    mask
}

fn blend(dst:&mut [u8],color:Color,alpha:f32,clear:bool) {
    if clear {
        dst[3]=(dst[3] as f32*(1.-alpha)).round() as u8;
        if dst[3]==0 {dst.fill(0);}
        return
    }
    let a=(color.a as f32 * alpha).round() as u8;
    if a==0 {return}
    if a==255 || dst[3]==0 {dst.copy_from_slice(&[color.r,color.g,color.b,a]);return}
    let back=dst[3] as u32*(255-u32::from(a));
    let front=u32::from(a)*255;
    let total=back+front;
    for (d,s) in dst[..3].iter_mut().zip([color.r,color.g,color.b]) {
        *d=((u32::from(s)*front+u32::from(*d)*back+total/2)/total) as u8;
    }
    dst[3]=((total+127)/255) as u8;
}

/// The straight-alpha RGBA at `(u, v)` in pixel space, filtered between the four nearest pixel
/// centres with premultiplied weights, each tap clamped to the inclusive `xs`/`ys` pixel ranges.
fn sample_bilinear<C: Copy + Into<f32>>(rgba: &[C], width: usize, u: f32, v: f32, xs: (usize, usize), ys: (usize, usize)) -> Option<[f32; 4]> {
    let (fx, fy) = (u - 0.5, v - 0.5);
    let (x0, y0) = (fx.floor(), fy.floor());
    let (tx, ty) = (fx - x0, fy - y0);
    let clamp = |c: f32, (lo, hi): (usize, usize)| (c.max(0.0) as usize).clamp(lo, hi);
    let (xa, xb) = (clamp(x0, xs), clamp(x0 + 1.0, xs));
    let (ya, yb) = (clamp(y0, ys), clamp(y0 + 1.0, ys));
    let mut acc = [0.0f32; 4];
    for (x, y, w) in [(xa, ya, (1.0 - tx) * (1.0 - ty)), (xb, ya, tx * (1.0 - ty)), (xa, yb, (1.0 - tx) * ty), (xb, yb, tx * ty)] {
        let i = (y * width + x) * 4;
        let p = rgba.get(i..i + 4)?;
        let a = p[3].into() * w;
        acc[0] += p[0].into() * a;
        acc[1] += p[1].into() * a;
        acc[2] += p[2].into() * a;
        acc[3] += a;
    }
    if acc[3] <= 0.0 { return Some([0.0; 4]); }
    Some([acc[0] / acc[3], acc[1] / acc[3], acc[2] / acc[3], acc[3]])
}

impl CanvasSurface {
    fn composite<T:Texel>(&mut self,mask:&Mask,ink:&dyn Fn(i32,i32)->T,alpha:f32,clear:bool) {
        self.cpu();
        let bounds=(mask.x,mask.y,mask.x+mask.w as i32,mask.y+mask.h as i32);
        let format=self.attributes.format();
        let op=self.state.composite;
        let (w,h)=(self.width as i32,self.height as i32);
        if !clear && op!=CompositeOp::SourceOver {
            // An unbounded operator changes the whole (clipped) bitmap, not just the shape.
            let (l,t,r,b)=if op.unbounded() {(0,0,w,h)} else {(bounds.0.max(0),bounds.1.max(0),bounds.2.min(w),bounds.3.min(h))};
            if l>=r || t>=b {return}
            let clip=self.state.clip_mask.clone();
            for y in t..b {
                let (mut left,mut right)=(r,l);
                for x in l..r {
                    let clip=clip.as_ref().map_or(255,|m|m.coverage_at(x,y));
                    if clip==0 {continue}
                    let cov=mask.coverage_at(x,y);
                    if cov==0 && !op.unbounded() {continue}
                    let (ink,alpha)=if cov==0 {(T::CLEAR,0.)} else {(ink(x,y),alpha*f32::from(cov)/255.)};
                    ink.composite(&mut self.pixels,y as usize*w as usize+x as usize,format,alpha,op,f32::from(clip)/255.);
                    left=left.min(x);
                    right=x+1;
                }
                self.damage.include((left,y,right,y+1));
            }
            self.flatten((l,t,r,b));
            return
        }
        for (row,data) in mask.data.chunks(mask.w.max(1)).enumerate() {
            let y=mask.y+row as i32;
            if !(0..h).contains(&y) {continue}
            let (mut left,mut right)=(w,0);
            for (col,&cov) in data.iter().enumerate() {
                let x=mask.x+col as i32;
                if cov==0 || !(0..w).contains(&x) {continue}
                let i=y as usize*w as usize+x as usize;
                let clip=self.state.clip_mask.as_ref().map_or(255,|m|m.coverage_at(x,y));
                if clip==0 {continue}
                let source=ink(x,y);
                // Filter padding and empty areas of a layer can cover much
                // more than the ink itself.
                if !clear && (alpha==0. || source.transparent()) {continue}
                source.blend(&mut self.pixels,i,format,alpha*cov as f32*clip as f32/(255.*255.),clear);
                left=left.min(x);
                right=x+1;
            }
            self.damage.include((left,y,right,y+1));
        }
        self.flatten(bounds);
    }
    /// Composites one shape: `raster(offset, pad)` covers it moved by `offset`, `ink` colours it
    /// at a point of the bitmap. The filter applies first, then the shadow, then the shape.
    fn draw_mask<T:Texel>(&mut self,ink:&dyn Fn(f32,f32)->T,alpha:f32,clear:bool,raster:&mut dyn FnMut(P,i32)->Mask) {
        let at=|x:i32,y:i32|ink(x as f32+0.5,y as f32+0.5);
        if clear {
            let mask=raster((0.,0.),0);
            self.composite(&mask,&at,alpha,true);
            return
        }
        if !self.state.filters.is_empty() {
            let filters=self.state.filters.clone();
            let format=self.attributes.format();
            let margin=filter::margin(&filters);
            let mask=raster((0.,0.),margin);
            let (w,h)=(self.width as i32,self.height as i32);
            let (l,t)=(mask.x.saturating_sub(margin).max(-margin),mask.y.saturating_sub(margin).max(-margin));
            let (r,b)=((mask.x+mask.w as i32+margin).min(w+margin),(mask.y+mask.h as i32+margin).min(h+margin));
            let floods=filter::floods(&filters);
            let (l,t,r,b)=if floods {(-margin,-margin,w+margin,h+margin)} else {(l,t,r,b)};
            let region=Region{x:l,y:t,w:(r-l).max(0) as usize,h:(b-t).max(0) as usize};
            if (mask.data.is_empty() && !floods) || region.w.saturating_mul(region.h)>MAX_CANVAS_PIXELS {return}
            let mut pixels=vec![0;region.w*region.h*4];
            for (i,p) in pixels.chunks_exact_mut(4).enumerate() {
                let (x,y)=(l+(i%region.w) as i32,t+(i/region.w) as i32);
                let cov=mask.coverage_at(x,y);
                if cov==0 {continue}
                let c=at(x,y).srgb(format);
                p.copy_from_slice(&[c.r,c.g,c.b,((u16::from(c.a)*u16::from(cov)+127)/255) as u8]);
            }
            filter::apply(&filters,&mut pixels,region);
            // `global_alpha` is applied by `draw_pixels`, so hand it on as it is.
            self.draw_pixels(region,pixels);
            return
        }
        self.draw_shadowed(ink,alpha,raster);
    }
    fn draw_shadowed<T:Texel>(&mut self,ink:&dyn Fn(f32,f32)->T,alpha:f32,raster:&mut dyn FnMut(P,i32)->Mask) {
        let s=&self.state;
        let shadow=s.shadow_color;
        let offset=(s.shadow_offset_x,s.shadow_offset_y);
        if shadow.a>0 && s.composite!=CompositeOp::Copy && (offset!=(0.,0.) || s.shadow_blur>0.) {
            let sigma=(s.shadow_blur*0.5).min(MAX_SHADOW_SIGMA);
            let shadow=T::shadow(shadow,s.shadow_text.as_deref(),self.attributes.color_space);
            let mut mask=raster(offset,(3.*sigma).ceil() as i32);
            // The ink's own alpha also contributes to the shadow.
            for (i,v) in mask.data.iter_mut().enumerate() {
                if *v==0 {continue}
                let p=((mask.x+(i%mask.w) as i32) as f32+0.5,(mask.y+(i/mask.w) as i32) as f32+0.5);
                *v=((u16::from(*v)*u16::from(ink(p.0-offset.0,p.1-offset.1).alpha_byte())+127)/255) as u8;
            }
            mask.blur(sigma);
            self.composite(&mask,&|_,_|shadow,alpha,false);
        }
        let mask=raster((0.,0.),0);
        self.composite(&mask,&|x,y|ink(x as f32+0.5,y as f32+0.5),alpha,false);
    }
    /// Draws a filtered drawing or a finished layer: straight 8-bit sRGB lying at `region`.
    fn draw_pixels(&mut self,region:Region,pixels:Vec<u8>) {
        let at=|i:usize|Color::rgba(pixels[i*4],pixels[i*4+1],pixels[i*4+2],pixels[i*4+3]);
        if self.wide() {
            let space=self.attributes.color_space;
            self.draw_region(region,&|i|Wide(color::from_srgb(at(i),space)));
        } else {
            self.draw_region(region,&at);
        }
    }
    fn draw_region<T:Texel>(&mut self,region:Region,pixel:&dyn Fn(usize)->T) {
        let (w,h)=(self.width,self.height);
        let ink=|x:f32,y:f32| {
            let (col,row)=(x.floor() as i64-i64::from(region.x),y.floor() as i64-i64::from(region.y));
            if col<0 || row<0 || col>=region.w as i64 || row>=region.h as i64 {return T::CLEAR}
            pixel(row as usize*region.w+col as usize)
        };
        let alpha=self.state.global_alpha;
        self.draw_shadowed(&ink,alpha,&mut |offset,pad| {
            let lo=plus((region.x as f32,region.y as f32),offset);
            let hi=plus(lo,(region.w as f32,region.h as f32));
            let spread=(pad as f32,pad as f32);
            let mut mask=Mask::bounds(minus(lo,spread),plus(hi,spread),w,h,pad);
            mask.data.fill(255);
            mask
        });
    }
    /// Draws a shape coloured by `style`, whose user space is the current transform's.
    fn draw_style(&mut self,style:&PaintStyle,alpha:f32,clear:bool,raster:&mut dyn FnMut(P,i32)->Mask) {
        let paint=Ink::new(style,self.state.transform,self.state.image_smoothing);
        if !self.wide() {
            self.draw_mask(&|x,y|paint.at(x,y),alpha,clear,raster);
            return
        }
        let space=self.attributes.color_space;
        // A wide pattern keeps its range, filtered in the surface's space.
        if let Ink::Shared(data,inverse,smooth)=&paint {
            if let Some((pattern,image))=data.pattern().and_then(|p|Some((p,p.wide.as_ref()?))) {
                let rgba=image.converted(space);
                self.draw_mask(&|x,y|Wide(pattern.sample_floats(&rgba,map(*inverse,(x,y)),*smooth)),alpha,clear,raster);
                return
            }
        }
        // A `color()` paint keeps its range; gradients and other patterns are 8-bit sRGB.
        let solid=match style {
            PaintStyle::Color(c,text)=>Some(color::css_color(*c,text.as_deref(),space)),
            PaintStyle::Object(..)=>None,
        };
        self.draw_mask(&|x,y|Wide(solid.unwrap_or_else(||color::from_srgb(paint.at(x,y),space))),alpha,clear,raster);
    }
    /// A pattern another origin may not read taints what it paints.
    fn note_origin(&mut self,style:&PaintStyle) {
        if let PaintStyle::Object(_,data)=style {
            if data.borrow().pattern().is_some_and(|p|!p.origin_clean) {self.origin_clean=false;}
        }
    }
    fn paint_parts(&mut self,parts:&[Subpath],rule:FillRule,style:&PaintStyle,alpha:f32,clear:bool) {
        let (w,h)=(self.width,self.height);
        if !clear {self.note_origin(style);}
        self.draw_style(style,alpha,clear,&mut |offset,pad|coverage(parts,rule,w,h,offset,pad));
    }
    pub fn fill(&mut self,rule:FillRule) {
        let path=std::mem::take(&mut self.path);
        self.paint_parts(&path.parts,rule,&self.state.fill_style.clone(),self.state.global_alpha,false);
        self.path=path;
    }
    pub fn clip(&mut self,rule:FillRule) {
        let mut mask=coverage(&self.path.parts,rule,self.width,self.height,(0.,0.),0);
        if let Some(old)=&self.state.clip_mask {
            for (i,v) in mask.data.iter_mut().enumerate() {
                let x=mask.x+(i%mask.w) as i32;
                let y=mask.y+(i/mask.w) as i32;
                *v=((u16::from(old.coverage_at(x,y))*u16::from(*v)+127)/255) as u8;
            }
        }
        // Keep only affected pixels. Saves share the immutable mask until the next clip.
        self.state.clip_mask=Some(Rc::new(mask));
    }
    fn draw_rect(&mut self,x:f32,y:f32,w:f32,h:f32,stroke:bool,clear:bool) {
        let m=self.state.transform;
        let (a,b)=(map(m,(x,y)),map(m,(x+w,y+h)));
        let direct_color=match self.state.fill_style {
            PaintStyle::Color(c,_) if c.a==255 && self.state.global_alpha==1. && self.state.shadow_color.a==0 && self.state.filters.is_empty() &&
                matches!(self.state.composite,CompositeOp::SourceOver|CompositeOp::Copy) => Some(c),
            _=>None,
        };
        if !stroke && (clear || direct_color.is_some()) && self.state.clip_mask.is_none() &&
            m[1]==0. && m[2]==0. && [a.0,a.1,b.0,b.1].iter().all(|v|v.fract()==0.) {
            let clamp=|x:f32,max:u32|x.clamp(0.,max as f32) as usize;
            let (left,right)=(clamp(a.0.min(b.0),self.width),clamp(a.0.max(b.0),self.width));
            let (top,bottom)=(clamp(a.1.min(b.1),self.height),clamp(a.1.max(b.1),self.height));
            let width=self.width as usize;
            let copy=!clear && self.state.composite==CompositeOp::Copy;
            if copy {self.clear_bitmap();}
            self.cpu();
            let c=if clear {Color::TRANSPARENT} else {direct_color.unwrap()};
            let wide=match &self.state.fill_style {
                PaintStyle::Color(_,text) if !clear=>color::css_color(c,text.as_deref(),self.attributes.color_space),
                _=>[0.;4],
            };
            let format=self.attributes.format();
            for row in top..bottom {
                let span=(row*width+left)*4..(row*width+right)*4;
                match &mut self.pixels {
                    Backing::Srgb8(v)=>if clear {v[span].fill(0);} else {
                        for p in v[span].chunks_exact_mut(4) {p.copy_from_slice(&[c.r,c.g,c.b,c.a]);}
                    },
                    Backing::Wide(v)=>for p in v[span].chunks_exact_mut(4) {format.store(p,wide);},
                }
            }
            let bounds=(left as i32,top as i32,right as i32,bottom as i32);
            self.flatten(bounds);
            self.damage.include(bounds);
            return
        }
        let old=std::mem::take(&mut self.path);
        self.rect(x,y,w,h);
        if stroke {self.stroke();} else if clear {
            let path=std::mem::take(&mut self.path);
            self.paint_parts(&path.parts,FillRule::NonZero,&PaintStyle::Color(Color::TRANSPARENT,None),1.,true);
        } else {self.fill(FillRule::NonZero);}
        self.path=old;
    }
    pub fn fill_rect(&mut self,x:f32,y:f32,w:f32,h:f32) {
        if w==0. || h==0. {return}
        if self.residency==Residency::Gpu {
            if let (PaintStyle::Color(c,_),Some(draw))=(&self.state.fill_style,self.gpu_draw()) {
                let color=unit_rgba(*c);
                self.gpu_op(wt::GpuCanvas2dOp::FillRect{rect:positive_rect(x,y,w,h),color,draw});
                return
            }
        }
        self.draw_rect(x,y,w,h,false,false);
    }
    pub fn clear_rect(&mut self,x:f32,y:f32,w:f32,h:f32) {
        // Erasing a cleared bitmap changes nothing.
        if self.residency==Residency::Empty {return}
        if self.residency==Residency::Gpu && self.state.clip_mask.is_none() {
            let draw=wt::GpuCanvas2dDraw{transform:self.state.transform,composite:wt::GpuCompositeOp::Clear,..Default::default()};
            self.gpu_op(wt::GpuCanvas2dOp::FillRect{rect:positive_rect(x,y,w,h),color:[0.;4],draw});
            return
        }
        self.draw_rect(x,y,w,h,false,true);
    }

    pub fn draw_image_rgba(
        &mut self,
        src_w: u32,
        src_h: u32,
        source_pixels: &(impl SourcePixels + ?Sized),
        mut sx: f32,
        mut sy: f32,
        mut sw: f32,
        mut sh: f32,
        mut dx: f32,
        mut dy: f32,
        mut dw: f32,
        mut dh: f32,
    ) {
        let pinned = self.gpu_image.take();
        if sw == 0. || sh == 0. || dw == 0. || dh == 0. || self.width == 0 || self.height == 0 {
            return;
        }
        if sw < 0. { sx += sw; sw = -sw; }
        if sh < 0. { sy += sh; sh = -sh; }
        if dw < 0. { dx += dw; dw = -dw; }
        if dh < 0. { dy += dh; dh = -dh; }
        let area = (src_w as f32 * src_h as f32).max(dw * dh * (self.state.transform[0] * self.state.transform[3]
            - self.state.transform[1] * self.state.transform[2]).abs());
        if pinned.is_some() || (self.takes_gpu_image() && self.wants_gpu_image(area)) {
            self.draw_image_gpu(src_w, src_h, source_pixels, pinned, [sx, sy, sw, sh], [dx, dy, dw, dh]);
            return;
        }
        // The source in the terms of this surface's storage.
        let wide = self.wide();
        let (narrow, floats): (Cow<[u8]>, Cow<[f32]>) = match (source_pixels.pixels(), wide) {
            (PixelsRef::Srgb8(rgba), false) => (Cow::Borrowed(rgba), Cow::Borrowed(&[])),
            (PixelsRef::Wide(image), false) => (Cow::Owned(image.srgb8()), Cow::Borrowed(&[])),
            (PixelsRef::Srgb8(rgba), true) => {
                let conversion = Conversion::new(ColorSpace::Srgb, self.attributes.color_space);
                let floats = rgba.chunks_exact(4).flat_map(|p| {
                    let [r, g, b, a] = color::unpack(p);
                    let [r, g, b] = conversion.apply([r, g, b]);
                    [r, g, b, a]
                }).collect();
                (Cow::Borrowed(&[]), Cow::Owned(floats))
            }
            (PixelsRef::Wide(image), true) => (Cow::Borrowed(&[]), image.converted(self.attributes.color_space)),
        };
        let needed = (src_w as usize).saturating_mul(src_h as usize).saturating_mul(4);
        if (if wide { floats.len() } else { narrow.len() }) < needed || src_w == 0 || src_h == 0 {
            return;
        }
        let m = self.state.transform;
        let Some(inv) = inverse(m) else { return };
        let corners = [
            map(m, (dx, dy)),
            map(m, (dx + dw, dy)),
            map(m, (dx + dw, dy + dh)),
            map(m, (dx, dy + dh)),
        ];
        let lo = corners.iter().fold((f32::INFINITY, f32::INFINITY), |a, p| (a.0.min(p.0), a.1.min(p.1)));
        let hi = corners.iter().fold((f32::NEG_INFINITY, f32::NEG_INFINITY), |a, p| (a.0.max(p.0), a.1.max(p.1)));
        let src_w_us = src_w as usize;
        // Filtering reads only inside the source rectangle (and the image).
        let x_lo = sx.floor().max(0.0) as usize;
        let x_hi = ((sx + sw).ceil().min(src_w as f32) as usize).max(x_lo + 1) - 1;
        let y_lo = sy.floor().max(0.0) as usize;
        let y_hi = ((sy + sh).ceil().min(src_h as f32) as usize).max(y_lo + 1) - 1;
        let smooth = self.state.image_smoothing;
        // The source position under a point of the bitmap, inside both rectangles.
        let source = |px: f32, py: f32| -> Option<(f32, f32)> {
            let (lx, ly) = map(inv, (px, py));
            if lx < dx || lx >= dx + dw || ly < dy || ly >= dy + dh { return None; }
            let u = sx + ((lx - dx) / dw) * sw;
            let v = sy + ((ly - dy) / dh) * sh;
            (u >= 0.0 && v >= 0.0 && u < src_w as f32 && v < src_h as f32).then_some((u, v))
        };
        // A centre landing on a texel edge takes the lower texel, whatever the rounding.
        let nearest = |u: f32, v: f32| {
            let texel = |t: f32| (t - 1. / 256.).max(0.) as usize;
            (texel(v).min(src_h as usize - 1) * src_w_us + texel(u).min(src_w_us - 1)) * 4
        };
        let (xs, ys) = ((x_lo, x_hi), (y_lo, y_hi));
        let ink = |px: f32, py: f32| -> Color {
            let Some((u, v)) = source(px, py) else { return Color::TRANSPARENT };
            let sample = if smooth {
                sample_bilinear(&narrow, src_w_us, u, v, xs, ys)
            } else {
                let si = nearest(u, v);
                narrow.get(si..si + 4).map(|p| [p[0] as f32, p[1] as f32, p[2] as f32, p[3] as f32])
            };
            let byte = |v: f32| v.round().clamp(0.0, 255.0) as u8;
            sample.map_or(Color::TRANSPARENT, |[r, g, b, a]| Color::rgba(byte(r), byte(g), byte(b), byte(a)))
        };
        let wide_ink = |px: f32, py: f32| -> Wide {
            let Some((u, v)) = source(px, py) else { return Wide::CLEAR };
            let sample = if smooth {
                sample_bilinear(&floats, src_w_us, u, v, xs, ys)
            } else {
                let si = nearest(u, v);
                floats.get(si..si + 4).map(|p| [p[0], p[1], p[2], p[3]])
            };
            sample.map_or(Wide::CLEAR, Wide)
        };
        let (width, height) = (self.width, self.height);
        let alpha = self.state.global_alpha;
        let mut raster = |offset: P, pad: i32| {
            let spread = (pad as f32, pad as f32);
            let mut mask = Mask::bounds(minus(plus(lo, offset), spread), plus(plus(hi, offset), spread), width, height, pad);
            for (i, cover) in mask.data.iter_mut().enumerate() {
                let x = (mask.x + (i % mask.w) as i32) as f32 + 0.5 - offset.0;
                let y = (mask.y + (i / mask.w) as i32) as f32 + 0.5 - offset.1;
                if source(x, y).is_some() { *cover = 255; }
            }
            mask
        };
        if wide {
            self.draw_mask(&wide_ink, alpha, false, &mut raster);
        } else {
            self.draw_mask(&ink, alpha, false, &mut raster);
        }
    }
    /// `drawImage` on the GPU bitmap: a pinned GPU canvas in place, or the source's pixels as
    /// they are now. The source rectangle is clipped to the image, the destination with it.
    fn draw_image_gpu(&mut self, src_w: u32, src_h: u32, source_pixels: &(impl SourcePixels + ?Sized), pinned: Option<GpuImage>,
        [sx, sy, sw, sh]: [f32; 4], [dx, dy, dw, dh]: [f32; 4]) {
        let Some(draw) = self.gpu_draw() else { return };
        let (x0, y0) = (sx.max(0.), sy.max(0.));
        let (x1, y1) = ((sx + sw).min(src_w as f32), (sy + sh).min(src_h as f32));
        if x1 <= x0 || y1 <= y0 || !self.to_gpu() { return; }
        let (kx, ky) = (dw / sw, dh / sh);
        let source_rect = [x0, y0, x1 - x0, y1 - y0];
        let dest_rect = [dx + (x0 - sx) * kx, dy + (y0 - sy) * ky, (x1 - x0) * kx, (y1 - y0) * ky];
        let smoothing = self.state.image_smoothing;
        let Some(gpu) = &self.gpu else { return };
        let op = |source, origin_clean, draw| wt::GpuCanvas2dOp::DrawImage { source, source_rect, dest_rect, smoothing, origin_clean, draw };
        let done = match pinned {
            // Another canvas runs on the source's turn: this op samples it as it is now.
            Some(GpuImage::Canvas { surface, clean }) => {
                let result = gpu.record(op(wt::GpuCanvas2dSource::Canvas(surface), clean, draw));
                if surface == gpu.surface() { result } else { result.and_then(|()| gpu.flush()) }
            }
            Some(GpuImage::Video { frame, clean }) => {
                let video = wt::gpu::GpuCanvas2dVideo {
                    frame: &frame, source_rect, dest_rect, smoothing, origin_clean: clean, draw: &draw,
                };
                match gpu.draw_video(&video) {
                    Ok(true) => Ok(()),
                    Ok(false) => {
                        let Some((w, h, rgba)) = makepad_web_paint::software::video_frame_to_display_rgba8(&frame) else { return };
                        gpu.draw_pixels((w, h), &rgba, |source| op(source, clean, draw))
                    }
                    Err(error) => Err(error),
                }
            }
            None => {
                let narrow = match source_pixels.pixels() {
                    PixelsRef::Srgb8(rgba) => Cow::Borrowed(rgba),
                    PixelsRef::Wide(image) => Cow::Owned(image.srgb8()),
                };
                if narrow.len() < (src_w as usize).saturating_mul(src_h as usize).saturating_mul(4) { return; }
                gpu.draw_pixels((src_w, src_h), &narrow, |source| op(source, self.origin_clean, draw))
            }
        };
        self.damage.present = true;
        if done.is_err() { self.lose_gpu(); }
    }
    pub fn stroke_rect(&mut self,x:f32,y:f32,w:f32,h:f32) {if w!=0. || h!=0. {self.draw_rect(x,y,w,h,true,false);}}
}
/// `[x, y, w, h]` with a negative side turned around its own corner.
fn positive_rect(mut x:f32,mut y:f32,mut w:f32,mut h:f32)->[f32;4] {
    if w<0. {x+=w;w=-w;}
    if h<0. {y+=h;h=-h;}
    [x,y,w,h]
}

/// Split a polyline at dash boundaries. Count traversed pieces (including gaps) so an
/// extremely small dash and a long offscreen line cannot stall on sub-ULP increments.
fn dash(part:&Subpath,pattern:&[f32],offset:f32,scale:f32,budget:&mut usize)->Vec<Subpath> {
    let d:Vec<f64>=pattern.iter().map(|n|f64::from(*n)*f64::from(scale)).collect();
    let period:f64=d.iter().sum();
    if period<=1e-4 || !period.is_finite() {return vec![part.clone()]}
    let mut phase=(f64::from(offset)*f64::from(scale)).rem_euclid(period);
    let mut index=0;
    while phase>=d[index] {phase-=d[index];index=(index+1)%d.len();}
    let mut left=d[index]-phase;
    let mut out=Vec::new();
    let mut piece=Vec::new();
    let points=&part.points;
    for edge in 0..points.len()-usize::from(!part.closed) {
        let (a,b)=(points[edge],points[(edge+1)%points.len()]);
        let v=minus(b,a);
        let length=len(v) as f64;
        if !length.is_finite() {continue}
        let mut used=0.;
        while used<length && *budget>0 {
            *budget-=1;
            let n=left.min(length-used);
            let stop=(used+n).min(length);
            if index%2==0 && n>0. {
                if piece.is_empty() {piece.push(plus(a,times(v,(used/length) as f32)));}
                piece.push(plus(a,times(v,(stop/length) as f32)));
            }
            used=stop;
            left-=n;
            if left<=0. {
                if piece.len()>1 {out.push(Subpath{points:std::mem::take(&mut piece),closed:false});}
                index=(index+1)%d.len();left=d[index];
            }
        }
        if *budget==0 {break}
    }
    if piece.len()>1 {out.push(Subpath{points:piece,closed:false});}
    out
}

fn polygon(out:&mut Vec<Subpath>,mut p:Vec<P>) {
    if !p.iter().copied().all(finite) {return}
    // Consistent winding takes the union of segment rectangles, join wedges and caps.
    let winding=p.iter().zip(p.iter().cycle().skip(1)).map(|(a,b)|cross(*a,*b) as f64).sum::<f64>();
    if winding<0. {p.reverse();}
    out.push(Subpath{points:p,closed:true});
}
/// `detail` is the largest scale the outline is drawn at, which sets how finely it curves.
fn fan(out:&mut Vec<Subpath>,p:P,start:P,angle:f32,r:f32,detail:f32) {
    let step=(2.*(1.-0.1/(r*detail)).clamp(-1.,1.).acos()).clamp(0.02,PI/8.);
    let turns=(angle.abs()/step).ceil().max(1.) as usize;
    let base=start.1.atan2(start.0);
    let mut poly=vec![p];
    for i in 0..=turns {
        let (s,c)=(base+angle*i as f32/turns as f32).sin_cos();poly.push(plus(p,(r*c,r*s)));
    }
    polygon(out,poly);
}
fn ribbon(out:&mut Vec<Subpath>,part:&Subpath,hw:f32,state:&Canvas2dState,detail:f32) {
    let points=&part.points;
    let n=points.len();
    if n<2 {return}
    let count=if part.closed {n} else {n-1};
    let heading=|i:usize|unit(minus(points[(i+1)%n],points[i]));
    // Where the path barely turns, as along a flattened curve, both segments end on one
    // normal between theirs: the offset curve, with no sliver and no join.
    let smooth=|v:usize|(part.closed || (v!=0 && v!=n-1)) && dot(heading((v+n-1)%n),heading(v))>0.96;
    for i in 0..count {
        let (mut a,mut b)=(points[i],points[(i+1)%n]);
        let dir=unit(minus(b,a));
        if !finite(dir) {continue}
        let left=times(normal(dir),hw);
        if !part.closed && state.line_cap==LineCap::Square {
            if i==0 {a=minus(a,times(dir,hw));}
            if i+1==count {b=plus(b,times(dir,hw));}
        }
        // Each heading weighs by the other chord's length, which is a circle's tangent.
        let side=|v:usize|if smooth(v) {
            let u=(v+n-1)%n;
            let (before,after)=(len(minus(points[v],points[u])),len(minus(points[(v+1)%n],points[v])));
            times(normal(unit(plus(times(heading(u),after),times(heading(v),before)))),hw)
        } else {left};
        let (at_a,at_b)=(side(i),side((i+1)%n));
        let (a0,b0,a1,b1)=(plus(a,at_a),plus(b,at_b),minus(a,at_a),minus(b,at_b));
        // A turn tighter than the pen folds the inner side over: two wedges, not a bowtie.
        if dot(minus(b0,a0),dir)<0. || dot(minus(b1,a1),dir)<0. {
            let d=cross(minus(a1,a0),minus(b1,b0));
            let t=if d.abs()>1e-9 {cross(minus(b0,a0),minus(b1,b0))/d} else {0.5};
            let meet=plus(a0,times(minus(a1,a0),t.clamp(0.,1.)));
            polygon(out,vec![a0,b0,meet]);
            polygon(out,vec![meet,b1,a1]);
        } else {
            polygon(out,vec![a0,b0,b1,a1]);
        }
        if !part.closed && state.line_cap==LineCap::Round {
            if i==0 {fan(out,a,left,PI,hw,detail);}
            if i+1==count {fan(out,b,left,-PI,hw,detail);}
        }
        if (i==0 && !part.closed) || smooth(i) {continue}
        let prev=unit(minus(points[i],points[(i+n-1)%n]));
        let turn=cross(prev,dir);
        if !turn.is_finite() {continue}
        if turn.abs()<1e-6 {
            // A path doubling back: only a round join shows.
            if dot(prev,dir)<0. && state.line_join==LineJoin::Round {fan(out,a,times(normal(prev),hw),-PI,hw,detail);}
            continue
        }
        let side=-turn.signum()*hw;
        let (u,v)=(times(normal(prev),side),times(normal(dir),side));
        if state.line_join==LineJoin::Round {fan(out,a,u,turn.atan2(dot(prev,dir)),hw,detail);continue}
        let mut wedge=vec![a,plus(a,u)];
        if state.line_join==LineJoin::Miter {
            let m=times(plus(u,v),1./(1.+dot(prev,dir)));
            if len(m)<=state.miter_limit*hw {wedge.push(plus(a,m));}
        }
        wedge.push(plus(a,v)); polygon(out,wedge);
    }
}
impl CanvasSurface {
    /// The polygons whose union is the stroked path, in bitmap coordinates, and the alpha a
    /// hairline fades to. The pen is shaped in user space, so the transform scales and skews it.
    fn stroke_outlines(&self)->Option<(Vec<Subpath>,f32)> {
        let m=self.state.transform;
        let inv=inverse(m)?;
        let scale=(m[0]*m[3]-m[1]*m[2]).abs().sqrt();
        let raw=self.state.line_width*0.5*scale;
        if raw<=0. || !raw.is_finite() {return None}
        let hw=raw.max(0.5)/scale;
        let detail=axis_scale(m);
        let mut outlines=Vec::new();
        let mut budget=MAX_PATH_SEGMENTS;
        for part in &self.path.parts {
            // Zero-length segments are pruned, so joins see the neighbouring direction.
            let mut points:Vec<P>=Vec::with_capacity(part.points.len());
            for &p in &part.points {
                if points.last().is_none_or(|&q|len(minus(p,q))>1e-3) {points.push(p);}
            }
            if part.closed && points.len()>1 && len(minus(points[0],points[points.len()-1]))<=1e-3 {points.pop();}
            let user=Subpath{points:points.into_iter().map(|p|map(inv,p)).collect(),closed:part.closed};
            if self.state.line_dash.is_empty() {ribbon(&mut outlines,&user,hw,&self.state,detail);}
            else {for d in dash(&user,&self.state.line_dash,self.state.line_dash_offset,1.,&mut budget) {
                ribbon(&mut outlines,&d,hw,&self.state,detail);
            }}
        }
        for part in &mut outlines {for p in &mut part.points {*p=map(m,*p);}}
        Some((outlines,(2.*raw).min(1.)))
    }
    pub fn stroke(&mut self) {
        let Some((outlines,fade))=self.stroke_outlines() else {return};
        self.paint_parts(&outlines,FillRule::NonZero,&self.state.stroke_style.clone(),fade*self.state.global_alpha,false);
    }
    /// `drawFocusIfNeeded()`: a ring along the current path that the drawing state's styles,
    /// shadow and compositing do not change.
    pub fn focus_ring(&mut self) {
        let saved=self.state.clone();
        let s=&mut self.state;
        (s.stroke_style,s.line_width,s.global_alpha,s.composite)=(PaintStyle::Color(Color {r:0,g:95,b:204,a:255},None),2.,1.,CompositeOp::SourceOver);
        s.shadow_color=Color::TRANSPARENT;
        s.line_dash.clear();
        s.filters=Default::default();
        self.stroke();
        self.state=saved;
    }
    /// A rectangle as 8-bit sRGB, transparent outside the bitmap.
    pub fn get_image_data(&self,sx:i32,sy:i32,sw:u32,sh:u32)->Vec<u8> {
        let Some(n)=(sw as usize).checked_mul(sh as usize).filter(|n|*n<=MAX_CANVAS_PIXELS) else {return vec![]};
        let mut out=vec![0;n*4];
        if self.residency!=Residency::Cpu {
            // A read of the GPU bitmap leaves it there; only the rows inside the bitmap come back.
            let Some(rect)=self.inside(sx,sy,sw,sh) else {return out};
            let rows=self.uncached(rect);
            let mut at=0;
            self.image_rows(sx,sy,sw,sh,|_,image,count|{out[image..image+count].copy_from_slice(&rows[at..at+count]);at+=count;});
            return out
        }
        let conversion=Conversion::new(self.attributes.color_space,ColorSpace::Srgb);
        self.image_rows(sx,sy,sw,sh,|canvas,image,count|{
            let row=&mut out[image..image+count];
            match &self.pixels {
                Backing::Srgb8(v)=>row.copy_from_slice(&v[canvas..canvas+count]),
                Backing::Wide(v)=>for (dst,p) in row.chunks_exact_mut(4).zip(v[canvas..canvas+count].chunks_exact(4)) {
                    let [r,g,b]=conversion.apply([p[0],p[1],p[2]]);
                    dst.copy_from_slice(&color::pack([r,g,b,p[3]]));
                },
            }
        });
        out
    }
    /// A rectangle as floats in `space`, extended values kept.
    pub fn get_image_floats(&self,sx:i32,sy:i32,sw:u32,sh:u32,space:ColorSpace)->Vec<f32> {
        let Some(n)=(sw as usize).checked_mul(sh as usize).filter(|n|*n<=MAX_CANVAS_PIXELS) else {return vec![]};
        let mut out=vec![0.;n*4];
        if self.residency!=Residency::Cpu {
            // Off the CPU the bitmap is 8-bit sRGB (or cleared, black in every space).
            let conversion=Conversion::new(ColorSpace::Srgb,space);
            for (dst,p) in out.chunks_exact_mut(4).zip(self.get_image_data(sx,sy,sw,sh).chunks_exact(4)) {
                let p=color::unpack(p);
                if p[3]==0. {continue}
                let [r,g,b]=conversion.apply([p[0],p[1],p[2]]);
                dst.copy_from_slice(&[r,g,b,p[3]]);
            }
            return out
        }
        let conversion=Conversion::new(self.attributes.color_space,space);
        self.image_rows(sx,sy,sw,sh,|canvas,image,count|{
            for k in (0..count).step_by(4) {
                let p=match &self.pixels {
                    Backing::Srgb8(v)=>color::unpack(&v[canvas+k..canvas+k+4]),
                    Backing::Wide(v)=>[v[canvas+k],v[canvas+k+1],v[canvas+k+2],v[canvas+k+3]],
                };
                // Transparent pixels are transparent black, whatever the conversion.
                if p[3]==0. {continue}
                let [r,g,b]=conversion.apply([p[0],p[1],p[2]]);
                out[image+k..image+k+4].copy_from_slice(&[r,g,b,p[3]]);
            }
        });
        out
    }
    /// Replaces a rectangle with 8-bit sRGB pixels.
    pub fn put_image_data(&mut self,dx:i32,dy:i32,sw:u32,sh:u32,data:&[u8]) {
        if (sw as usize).checked_mul(sh as usize).and_then(|n|n.checked_mul(4))!=Some(data.len()) {return}
        if self.residency==Residency::Gpu {
            // The rows inside the bitmap replace the GPU bitmap's in place.
            let Some(rect)=self.inside(dx,dy,sw,sh) else {return};
            let mut rows=Vec::with_capacity(rect[2] as usize*rect[3] as usize*4);
            self.image_rows(dx,dy,sw,sh,|_,image,count|rows.extend_from_slice(&data[image..image+count]));
            let done=self.gpu.as_ref().map(|gpu|gpu.upload(rect,rows));
            self.damage.present=true;
            if !matches!(done,Some(Ok(()))) {self.lose_gpu();}
            return
        }
        self.cpu();
        if self.wide() {
            let floats:Vec<f32>=data.iter().map(|&v|f32::from(v)/255.).collect();
            self.put_image_floats(dx,dy,sw,sh,&floats,ColorSpace::Srgb);
            return
        }
        let mut pixels=std::mem::replace(&mut self.pixels,Backing::Srgb8(Vec::new()));
        if let Backing::Srgb8(rgba)=&mut pixels {
            self.image_rows(dx,dy,sw,sh,|canvas,image,count|rgba[canvas..canvas+count].copy_from_slice(&data[image..image+count]));
        }
        self.pixels=pixels;
        self.wrote(dx,dy,sw,sh);
    }
    /// Replaces a rectangle with float pixels of `space`.
    pub fn put_image_floats(&mut self,dx:i32,dy:i32,sw:u32,sh:u32,data:&[f32],space:ColorSpace) {
        if (sw as usize).checked_mul(sh as usize).and_then(|n|n.checked_mul(4))!=Some(data.len()) {return}
        self.cpu();
        let conversion=Conversion::new(space,self.attributes.color_space);
        let format=self.attributes.format();
        let mut pixels=std::mem::replace(&mut self.pixels,Backing::Srgb8(Vec::new()));
        self.image_rows(dx,dy,sw,sh,|canvas,image,count|{
            for k in (0..count).step_by(4) {
                let p=&data[image+k..image+k+4];
                let [r,g,b]=conversion.apply([p[0],p[1],p[2]]);
                let p=[r,g,b,p[3].clamp(0.,1.)].map(|v|if v.is_nan() {0.} else {v});
                match &mut pixels {
                    Backing::Srgb8(v)=>v[canvas+k..canvas+k+4].copy_from_slice(&color::pack(p)),
                    Backing::Wide(v)=>format.store(&mut v[canvas+k..canvas+k+4],p),
                }
            }
        });
        self.pixels=pixels;
        self.wrote(dx,dy,sw,sh);
    }
    fn wrote(&mut self,dx:i32,dy:i32,sw:u32,sh:u32) {
        let bounds=(dx.max(0),dy.max(0),dx.saturating_add_unsigned(sw).min(self.width as i32),
            dy.saturating_add_unsigned(sh).min(self.height as i32));
        self.flatten(bounds);
        self.damage.include(bounds);
    }
    fn image_rows(&self,x:i32,y:i32,w:u32,h:u32,mut f:impl FnMut(usize,usize,usize)) {
        let (x,y)=(i64::from(x),i64::from(y));
        let (left,right)=(x.max(0),(x+i64::from(w)).min(i64::from(self.width)));
        if left>=right {return}
        for row in y.max(0)..(y+i64::from(h)).min(i64::from(self.height)) {
            let canvas=(row*i64::from(self.width)+left) as usize*4;
            let image=((row-y)*i64::from(w)+left-x) as usize*4;
            f(canvas,image,(right-left) as usize*4);
        }
    }
}

/// The row of a built-in glyph's 8 by 8 cell its baseline lies on.
const GLYPH_BASELINE: f32 = 6.4;
/// Whether the language tag `lang` names Turkish or Azeri.
pub(crate) fn turkic(lang:&str)->bool {
    let primary=lang.split('-').next().unwrap_or_default();
    primary.eq_ignore_ascii_case("tr") || primary.eq_ignore_ascii_case("az")
}

// Console ASCII and engineering glyphs, one little-endian column per byte.
const MATH:&str="±×÷°µΩπΔΣ√∞≤≥≠≈→←↑↓•–—²³αβγθλφω";
const GLYPHS: [u64; 126] = [
    0x0000000000000000,0x00000000005f0000,0x0000000007000700,0x000000147f147f14,0x000000122a7f2a24,
    0x0000006264081323,0x0000005022554936,0x0000000000030500,0x0000000041221c00,0x000000001c224100,
    0x00000014083e0814,0x00000008083e0808,0x0000000000305000,0x0000000808080808,0x0000000000606000,
    0x0000000204081020,0x0000003e4549513e,0x00000000407f4200,0x0000004649516142,0x000000314b454121,
    0x000000107f121418,0x0000003945454527,0x0000003049494a3c,0x0000000305097101,0x0000003649494936,
    0x0000001e29494906,0x0000000000363600,0x0000000000365600,0x0000000041221408,0x0000001414141414,
    0x0000000814224100,0x0000000609510102,0x0000003e41794932,0x0000007e1111117e,0x000000364949497f,
    0x000000224141413e,0x0000001c2241417f,0x000000414949497f,0x000000010909097f,0x0000007a4949413e,
    0x0000007f0808087f,0x00000000417f4100,0x000000013f414020,0x000000412214087f,0x000000404040407f,
    0x0000007f020c027f,0x0000007f1008047f,0x0000003e4141413e,0x000000060909097f,0x0000005e2151413e,
    0x000000462919097f,0x0000003149494946,0x00000001017f0101,0x0000003f4040403f,0x0000001f2040201f,
    0x0000003f4038403f,0x0000006314081463,0x0000000708700807,0x0000004345495161,0x0000000041417f00,
    0x0000002010080402,0x000000007f414100,0x0000000402010204,0x0000004040404040,0x0000000004020100,
    0x0000007854545420,0x000000384444487f,0x0000002044444438,0x0000007f48444438,0x0000001854545438,
    0x0000000201097e08,0x0000003e5252520c,0x000000780404087f,0x00000000407d4400,0x000000003d444020,
    0x000000004428107f,0x00000000407f4100,0x000000780418047c,0x000000780404087c,0x0000003844444438,
    0x000000081414147c,0x0000007c18141408,0x000000080404087c,0x0000002054545448,0x0000002040443f04,
    0x0000007c2040403c,0x0000001c2040201c,0x0000003c4030403c,0x0000004428102844,0x0000003c5050500c,
    0x000000444c546444,0x0000000041360800,0x00000000007f0000,0x0000000008364100,0x0000000810080408,
    0x00000048487e4848,0x0000002214081422,0x00000008082a0808,0x0000000609090600,0x0000001c2020207c,
    0x0000004e7101714e,0x000000443c047c04,0x000000704c434c70,0x0000004141495563,0x000000030c702010,
    0x0000001824182418,0x0000004041625448,0x0000004854624140,0x00000014151e3454,0x0000001224241224,
    0x000000081c2a0808,0x00000008082a1c08,0x00000004027f0204,0x00000010207f2010,0x000000001c1c1c00,
    0x0000000808080800,0x0000000808080808,0x0000001215190000,0x0000000a15110000,0x0000006438444438,
    0x000000102a25297e,0x0000000408304804,0x0000003e4949493e,0x00000040300c3241,0x00000018247f2418,
    0x0000003c4030403c,
];
/// Kerning between two built-in glyphs, in font units: diagonals and overhangs close up.
fn kern(left:char,right:char)->f32 {
    match (left,right) {
        ('A','T'|'V'|'W'|'Y')|('T'|'V'|'W'|'Y','A')|('L','T'|'V'|'W'|'Y')=>-1.,
        _=>0.,
    }
}
fn glyph(ch:char,mono:bool)->(u64,f32) {
    // Joiners and variation selectors neither draw nor advance.
    if matches!(ch,'\u{200b}'..='\u{200f}'|'\u{2060}'..='\u{2064}'|'\u{fe00}'..='\u{fe0f}'|'\u{feff}') {return (0,0.)}
    let code=ch as usize;
    let index=if (32..127).contains(&code) {code-32}
        else {MATH.chars().position(|c|c==ch).map_or('?' as usize-32,|i|95+i)};
    let ink=GLYPHS[index];
    let packed=if ink==0 {0} else {ink>>(ink.trailing_zeros()/8*8)};
    let width=(64-packed.leading_zeros()).div_ceil(8) as f32;
    // The stand-in for a letter of an unshaped Indic or South-East Asian script has no side
    // bearing, so aligned text ends where it inks.
    let bearing=if ('\u{900}'..='\u{109f}').contains(&ch) {0.} else {1.};
    (packed,if mono || ch.is_ascii_digit() {6.} else if ink==0 {3.} else {width+bearing})
}
fn glyph_ink(bits:u64,x:i32,y:i32)->bool {
    (0..8).contains(&x) && (0..8).contains(&y) && bits & (1u64<<(x*8+y))!=0
}
/// Squared distance to the nearest exposed cell edge of the glyph.
fn near_outline(bits:u64,p:P,r:f32)->bool {
    for x in ((p.0-r-1.).floor() as i32).max(0)..=((p.0+r).floor() as i32).min(7) {
        for y in ((p.1-r-1.).floor() as i32).max(0)..=((p.1+r).floor() as i32).min(7) {
            if !glyph_ink(bits,x,y) {continue}
            let (l,t)=(x as f32,y as f32);
            for (dx,dy) in [(0,-1),(0,1),(-1,0),(1,0)] {
                if glyph_ink(bits,x+dx,y+dy) {continue}
                let u=if dx==0 {p.0.clamp(l,l+1.)} else {l+f32::from(dx>0)};
                let v=if dy==0 {p.1.clamp(t,t+1.)} else {t+f32::from(dy>0)};
                if (p.0-u).powi(2)+(p.1-v).powi(2)<=r*r {return true}
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canvas2d_dirty_bounds_follow_clips_layers_filters_and_image_rows() {
        let mut c=CanvasSurface::new(CanvasHandle(1),100,80);
        c.fill_rect(5.,6.,3.,4.);
        c.put_image_data(-1,10,3,1,&[255;12]);
        assert_eq!(c.damage.rect(),Some([0,6,8,5]));
        c.damage=Damage::default();
        c.put_image_data(i32::MAX,0,1,1,&[1;4]);
        c.begin_path();c.rect(10.,12.,6.,4.);c.clip(FillRule::NonZero);
        c.fill_rect(80.,80.,6.,5.);
        assert!(!c.damage.pending());
        c.fill_rect(0.,0.,80.,80.);
        assert_eq!(c.damage.rect(),Some([10,12,6,4]));
        c.damage=Damage::default();
        c.state.composite=CompositeOp::Copy;
        c.fill_rect(30.,32.,2.,2.);
        assert_eq!(c.damage.rect(),Some([10,12,6,4]),"copy clears the rest of the clip");

        c.reset();
        c.begin_layer(vec![]);
        c.fill_rect(7.,20.,2.,2.);
        assert!(c.end_layer());
        assert!(c.damage.clear);
        assert_eq!(c.damage.rect(),Some([7,20,2,2]));
        c.damage=Damage::default();
        c.draw_image_rgba(1,1,&[1,2,3,255],0.,0.,1.,1.,34.,8.,3.,4.);
        assert_eq!(c.damage.rect(),Some([34,8,3,4]));
        c.damage=Damage::default();
        c.state.filters=parse_filter("blur(1px)",10.).unwrap().into();
        c.fill_rect(60.,30.,8.,8.);
        let [x,y,w,h]=c.damage.rect().unwrap();
        assert!(x<60 && y<30 && w>8 && h>8 && w<20 && h<20);
        c.reset();
        c.draw_text("Ink",10.,30.,None,false);
        let [_,_,w,h]=c.damage.rect().unwrap();
        assert!(w>0 && h>0 && w<40 && h<40);
        c.damage=Damage::default();
        c.stroke_rect(20.,50.,5.,4.);
        assert_eq!(c.damage.rect(),Some([19,49,7,6]));
    }

    #[test]
    fn aa_fill_stroke_dash_gradient_shadow_and_text() {
        let mut c=CanvasSurface::new(CanvasHandle(1),80,64);
        let alpha=|c:&CanvasSurface,x,y|c.get_image_data(x,y,1,1)[3];
        let gradient=CanvasGradientData{kind:PaintKind::Linear{x0:0.,y0:0.,x1:20.,y1:0.},oklab:vec![],
            stops:vec![(0.,Color::BLACK),(1.,Color::WHITE)]};
        c.state.fill_style=PaintStyle::Object(2,Rc::new(RefCell::new(gradient)));
        c.fill_rect(0.,0.,20.,5.);
        assert!(c.get_image_data(1,1,1,1)[0]<c.get_image_data(17,1,1,1)[0],"gradient varies along x");
        c.clear_rect(1.,1.,2.,2.);
        assert_eq!(alpha(&c,1,1),0,"clearRect erases opaque ink");
        c.state.line_dash=vec![4.,4.];
        c.move_to(0.,8.5);c.line_to(30.,8.5);c.stroke();
        assert_eq!((alpha(&c,2,8),alpha(&c,6,8)),(255,0),"dash gap is transparent");
        c.save();c.translate(10.,15.);c.rotate(0.1);c.scale(1.5,1.5);
        c.begin_path();c.arc(5.,4.,3.,0.,TAU64,false);
        c.bezier_curve_to(9.,6.,10.,8.,12.,7.);c.fill(FillRule::NonZero);c.restore();
        assert!(c.srgb8().chunks_exact(4).any(|p|(1..255).contains(&p[3])),"curve has fractional coverage");
        c.state.shadow_color=Color::BLACK;c.state.shadow_blur=5.;
        c.state.fill_style=PaintStyle::Color(Color::WHITE,None);c.fill_rect(40.,12.,10.,10.);
        assert!(alpha(&c,39,17)>0 && alpha(&c,44,17)==255,"blur extends outside the solid shape");
        c.state.shadow_color=Color::TRANSPARENT;c.state.line_dash.clear();c.stroke_rect(60.,9.,10.,14.);
        c.draw_text("V=12.5µV",1.,55.,None,false);
        assert!(c.get_image_data(0,44,64,14).chunks_exact(4).any(|p|p[3]==255),"opaque glyph interiors");
        let text_pixels=c.srgb8().into_owned();
        c.begin_path();c.rect(1.,1.,4.,4.);c.clip(FillRule::NonZero);
        c.fill_rect(12.,56.,10.,8.);
        assert_eq!(c.srgb8().into_owned(),text_pixels,"clip excludes later ink");

        // A long sampled series keeps at most the path budget and beginPath starts fresh.
        c.begin_path();
        for x in 0..100_000 { c.line_to(x as f32, 0.); }
        assert_eq!(c.path.count, MAX_PATH_SEGMENTS);
        c.begin_path(); c.move_to(1., 1.);
        assert_eq!(c.path.count, 1);
    }

    /// A bitmap takes no pixel memory until something is drawn on it, reads of it allocate
    /// nothing, and a new bitmap gives the memory back but keeps the canvas's taint.
    #[test]
    fn canvas2d_residency_empty_until_drawn_and_after_resize() {
        let mut c=CanvasSurface::new(CanvasHandle(1),40,30);
        assert_eq!((c.residency(),c.cpu_bytes(),c.byte_len()),(Residency::Empty,0,40*30*4));
        assert_eq!(c.get_image_data(-1,-1,2,2),vec![0;16]);
        assert_eq!(c.srgb8().len(),40*30*4);
        c.clear_rect(0.,0.,40.,30.);
        assert_eq!((c.residency(),c.cpu_bytes()),(Residency::Empty,0),"erasing a cleared bitmap allocates nothing");
        c.fill_rect(1.,1.,2.,2.);
        assert_eq!((c.residency(),c.cpu_bytes()),(Residency::Cpu,40*30*4));
        assert_eq!(c.get_image_data(1,1,1,1),[0,0,0,255]);
        c.origin_clean=false;
        c.resize(40,30);
        assert_eq!((c.residency(),c.cpu_bytes(),c.byte_len(),c.origin_clean),(Residency::Empty,0,40*30*4,false),
            "a new bitmap keeps the canvas's taint");
        c.fill_rect(0.,0.,1.,1.);
        c.reset();
        assert_eq!((c.residency(),c.cpu_bytes()),(Residency::Empty,0));

        let mut opaque=CanvasSurface::new(CanvasHandle(2),4,4);
        opaque.set_attributes(ContextAttributes{alpha:false,..Default::default()});
        assert_eq!((opaque.get_image_data(0,0,1,1),opaque.cpu_bytes()),(vec![0,0,0,255],0),"alpha: false reads opaque black");
        assert_eq!(opaque.srgb8()[..4],[0,0,0,255]);
        opaque.put_image_data(0,0,1,1,&[255,0,0,128]);
        assert_eq!((opaque.residency(),opaque.get_image_data(0,0,2,1)),(Residency::Cpu,vec![128,0,0,255,0,0,0,255]));

        let mut wide=CanvasSurface::new(CanvasHandle(3),2,2);
        wide.set_attributes(ContextAttributes{color_space:ColorSpace::DisplayP3,alpha:false,..Default::default()});
        assert_eq!((wide.byte_len(),wide.cpu_bytes()),(2*2*16,0));
        assert_eq!(wide.get_image_floats(0,0,1,1,ColorSpace::Srgb),[0.,0.,0.,1.]);
        let Pixels::Wide(image)=wide.source_pixels() else {panic!("a wide bitmap gives floats")};
        assert_eq!(image.rgba[..4],[0.,0.,0.,1.]);
        wide.fill_rect(0.,0.,1.,1.);
        assert_eq!((wide.residency(),wide.cpu_bytes()),(Residency::Cpu,2*2*16));
    }

    /// `drawImage` filters bilinearly by default (`imageSmoothingEnabled`), only from inside its
    /// source rectangle, and takes the nearest pixel with smoothing off.
    #[test]
    fn draw_image_smoothing_filters_inside_the_source_rect() {
        // Red | blue | green, opaque; drawn 2 pixels wide each from the first two only.
        let src=[255,0,0,255, 0,0,255,255, 0,255,0,255];
        let mut c=CanvasSurface::new(CanvasHandle(1),8,1);
        assert!(c.state.image_smoothing,"smoothing is on by default");
        c.draw_image_rgba(3,1,&src,0.,0.,2.,1.,0.,0.,8.,1.);
        let px=|c:&CanvasSurface,x|{let p=c.get_image_data(x,0,1,1);[p[0],p[1],p[2],p[3]]};
        assert_eq!(px(&c,0),[255,0,0,255],"the edge keeps its own colour");
        let mid=px(&c,4);
        assert!(mid[0]>40 && mid[2]>40 && mid[3]==255,"between pixels the colours blend: {mid:?}");
        assert_eq!(px(&c,7)[1],0,"no green from outside the source rectangle");
        c.state.image_smoothing=false;
        c.clear_rect(0.,0.,8.,1.);
        c.draw_image_rgba(3,1,&src,0.,0.,2.,1.,0.,0.,8.,1.);
        assert_eq!([px(&c,3),px(&c,4)],[[255,0,0,255],[0,0,255,255]],"nearest pixels with smoothing off");
    }
}
