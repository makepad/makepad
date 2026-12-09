//! Canvas paths are kept in bitmap coordinates. Painting builds a coverage mask only over
//! affected rows and composites straight RGBA pixels, shared by paths, text and shadows.
#![forbid(unsafe_code)]
use makepad_web_types::{CanvasHandle, Color};
use std::cell::RefCell;
use std::f32::consts::{PI, TAU};
use std::rc::Rc;

pub const MAX_CANVAS_DIM: u32 = 4096;
pub const MAX_CANVAS_PIXELS: usize = 4096 * 4096;
pub const MAX_SAVE_DEPTH: usize = 64;
pub const MAX_PATH_SEGMENTS: usize = 65_536;
pub const MAX_DASH_SEGMENTS: usize = 128;
pub const MAX_GRADIENT_STOPS: usize = 64;
pub const MAX_SHADOW_BLUR: f32 = 64.;
pub const MAX_CANVASES_PER_PAGE: usize = 64;

pub(crate) fn canvas_dimensions(data: &makepad_web_dom::ElementData) -> (u32,u32) {
    let side = |name, default| data.attr(name).and_then(|v| {
        let trimmed = v.trim_start_matches(|c: char| c.is_ascii_whitespace());
        let v = trimmed.strip_prefix('+').unwrap_or(trimmed);
        let digits = v.bytes().take_while(u8::is_ascii_digit);
        digits.map(|c| u32::from(c - b'0')).reduce(|n,d| (n * 10 + d).min(MAX_CANVAS_DIM))
    }).unwrap_or(default);
    (side("width",300),side("height",150))
}

type Matrix = [f32; 6];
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
#[derive(Clone,Debug)]
pub(crate) enum GradientKind {
    Linear { x0:f32,y0:f32,x1:f32,y1:f32 },
    Radial { x0:f32,y0:f32,r0:f32,x1:f32,y1:f32,r1:f32 },
}
#[derive(Clone,Debug)]
pub(crate) struct CanvasGradientData { pub kind: GradientKind, pub stops: Vec<(f32,Color)> }
pub(crate) type Gradient = Rc<RefCell<CanvasGradientData>>;
#[derive(Clone,Debug)]
pub(crate) enum PaintStyle { Color(Color), Gradient(u64, Gradient) }

impl CanvasGradientData {
    fn sample(&self,p:P)->Color {
        let t = match self.kind {
            GradientKind::Linear{x0,y0,x1,y1} => {
                let d = (x1-x0,y1-y0);
                if dot(d,d)==0. {return Color::TRANSPARENT}
                dot(minus(p,(x0,y0)),d)/dot(d,d)
            }
            GradientKind::Radial{x0,y0,r0,x1,y1,r1} => {
                let d = (x1-x0,y1-y0);
                let q = minus(p,(x0,y0));
                let dr = r1-r0;
                let (a,b,c) = (dot(d,d)-dr*dr,-2.*(dot(q,d)+r0*dr),dot(q,q)-r0*r0);
                let roots = if a.abs()<1e-8 { [-c/b,f32::NAN] } else {
                    let disc = (b*b-4.*a*c).sqrt();
                    [(-b+disc)/(2.*a),(-b-disc)/(2.*a)]
                };
                let Some(t) = roots.into_iter().filter(|v|v.is_finite() && r0+v*dr>=0.).max_by(f32::total_cmp) else {return Color::TRANSPARENT};
                t
            }
        };
        let idx = self.stops.partition_point(|(offset,_)|*offset<=t);
        let Some(&(hi,b)) = self.stops.get(idx) else {return self.stops.last().map_or(Color::TRANSPARENT,|s|s.1)};
        if idx==0 {return b}
        let (lo,a)=self.stops[idx-1];
        let f=(t-lo)/(hi-lo);
        let mix=|a:u8,b:u8|(a as f32+(b as f32-a as f32)*f).round() as u8;
        Color::rgba(mix(a.r,b.r),mix(a.g,b.g),mix(a.b,b.b),mix(a.a,b.a))
    }
}
#[derive(Clone,Debug)]
pub(crate) struct CanvasFont { pub raw:String,pub size_px:f32,pub bold:bool,pub italic:bool,pub mono:bool }
#[derive(Clone)]
pub(crate) struct Canvas2dState {
    pub transform: Matrix, pub fill_style: PaintStyle, pub stroke_style: PaintStyle, pub global_alpha:f32,
    pub line_width:f32,pub line_cap:LineCap,pub line_join:LineJoin,pub miter_limit:f32,
    pub line_dash:Vec<f32>,pub line_dash_offset:f32,pub font:CanvasFont,
    pub text_align:TextAlign,pub text_baseline:TextBaseline,pub shadow_color:Color,
    pub shadow_blur:f32,pub shadow_offset_x:f32,pub shadow_offset_y:f32,
    clip_mask:Option<Rc<Mask>>,
}
impl Default for Canvas2dState {
    fn default()->Self { Self {
        transform:IDENTITY,fill_style:PaintStyle::Color(Color::BLACK),stroke_style:PaintStyle::Color(Color::BLACK),
        global_alpha:1.,line_width:1.,line_cap:LineCap::Butt,line_join:LineJoin::Miter,miter_limit:10.,
        line_dash:vec![],line_dash_offset:0.,font:CanvasFont{raw:"10px sans-serif".into(),size_px:10.,bold:false,italic:false,mono:false},
        text_align:TextAlign::Start,text_baseline:TextBaseline::Alphabetic,shadow_color:Color::TRANSPARENT,
        shadow_blur:0.,shadow_offset_x:0.,shadow_offset_y:0.,clip_mask:None,
    } }
}
#[derive(Clone,Default)]
struct Subpath { points:Vec<P>, closed:bool }
#[derive(Default)]
struct Path { parts:Vec<Subpath>, count:usize }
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
pub(crate) struct CanvasSurface {
    pub handle:CanvasHandle,pub width:u32,pub height:u32,pub rgba:Vec<u8>,pub dirty:bool,
    pub state:Canvas2dState,pub stack:Vec<Canvas2dState>,path:Path,
    /// Cleared for good once a picture another origin may not read is drawn in.
    pub origin_clean:bool,
}
impl CanvasSurface {
    pub fn new(handle:CanvasHandle,width:u32,height:u32)->Self {
        let (width,height)=(width.min(MAX_CANVAS_DIM),height.min(MAX_CANVAS_DIM));
        Self {handle,width,height,rgba:vec![0;width as usize * height as usize * 4],dirty:true,
            state:Default::default(),stack:vec![],path:Path::default(),origin_clean:true}
    }
    pub fn resize(&mut self,w:u32,h:u32) {
        self.width=w.min(MAX_CANVAS_DIM);
        self.height=h.min(MAX_CANVAS_DIM);
        let len=self.width as usize*self.height as usize*4;
        if self.rgba.len()==len {self.rgba.fill(0);} else {
            // Release the former large allocation before acquiring the replacement.
            self.rgba=Vec::new();
            self.rgba=vec![0;len];
        }
        self.state=Canvas2dState::default();self.stack.clear();self.begin_path();self.dirty=true;
    }
    pub fn gradient_ids(&self)->impl Iterator<Item=u64> + '_ {
        std::iter::once(&self.state).chain(&self.stack).flat_map(|s|[&s.fill_style,&s.stroke_style])
            .filter_map(|s|if let PaintStyle::Gradient(id,_)=s {Some(*id)} else {None})
    }
    pub fn save(&mut self) {if self.stack.len()<MAX_SAVE_DEPTH {self.stack.push(self.state.clone());}}
    pub fn restore(&mut self) {if let Some(s)=self.stack.pop() {self.state=s;}}
    pub fn set_transform(&mut self,m:Matrix) {if m.iter().all(|v|v.is_finite()) {self.state.transform=m;}}
    pub fn transform(&mut self,m:Matrix) {self.set_transform(product(self.state.transform,m));}
    pub fn reset_transform(&mut self) {self.state.transform=IDENTITY;}
    pub fn translate(&mut self,x:f32,y:f32) {self.transform([1.,0.,0.,1.,x,y]);}
    pub fn scale(&mut self,x:f32,y:f32) {self.transform([x,0.,0.,y,0.,0.]);}
    pub fn rotate(&mut self,a:f32) {let (s,c)=a.sin_cos();self.transform([c,s,-s,c,0.,0.]);}
    pub fn begin_path(&mut self) { self.path=Path::default(); }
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
    pub fn ellipse(&mut self,x:f32,y:f32,rx:f32,ry:f32,rot:f32,start:f32,end:f32,ccw:bool) {
        let raw=if ccw {start-end} else {end-start};
        let sweep=if raw>=TAU {TAU} else {raw.rem_euclid(TAU)} * if ccw {-1.} else {1.};
        let r=axis_scale(self.state.transform)*rx.max(ry);
        if !r.is_finite() || rx<0. || ry<0. || !sweep.is_finite() {return}
        let step=(2.*(1.-0.25/r).clamp(-1.,1.).acos()).clamp(0.02,0.35);
        let steps=(sweep.abs()/step).ceil().clamp(1.,512.) as usize;
        let (s,c)=rot.sin_cos();
        for i in 0..=steps {
            let (v,u)=(start+sweep*i as f32/steps as f32).sin_cos();
            self.line_to(x+rx*u*c-ry*v*s,y+rx*u*s+ry*v*c);
        }
    }
    pub fn arc(&mut self,x:f32,y:f32,r:f32,start:f32,end:f32,ccw:bool) {self.ellipse(x,y,r,r,0.,start,end,ccw);}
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
        self.arc(center.0,center.1,r,a.1.atan2(a.0),b.1.atan2(b.0),cross(u,v)>0.);
    }
    pub fn round_rect(&mut self,x:f32,y:f32,w:f32,h:f32,mut r:[f32;4]) {
        if r.iter().any(|r|!r.is_finite() || *r<0.) {return}
        let (l,t)=(x.min(x+w),y.min(y+h));
        if w<0. {r.swap(0,1);r.swap(3,2);}
        if h<0. {r.swap(0,3);r.swap(1,2);}
        let (w,h)=(w.abs(),h.abs());
        let k=1f32.min(w/(r[0]+r[1])).min(h/(r[1]+r[2])).min(w/(r[2]+r[3])).min(h/(r[3]+r[0]));
        let [a,b,c,d]=r.map(|n|n*k);
        self.move_to(l+a,t);
        for (x,y,r,s) in [(l+w-b,t+b,b,-PI/2.),(l+w-c,t+h-c,c,0.),(l+d,t+h-d,d,PI/2.),(l+a,t+a,a,PI)] {
            self.arc(x,y,r,s,s+PI/2.,false);
        }
        self.close_path();
    }
}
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
    fn blur(&mut self,r:usize) {
        if r==0 || self.data.is_empty() {return}
        let mut scratch=vec![0;self.data.len()];
        for _ in 0..3 {
            for y in 0..self.h {blur_line(&self.data,&mut scratch,y*self.w,self.w,1,r);}
            for x in 0..self.w {blur_line(&scratch,&mut self.data,x,self.h,self.w,r);}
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
        row.fill(0);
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
                    for i in a.floor() as usize..b.ceil() as usize {
                        let amount=(b.min(i as f64+1.)-a.max(i as f64)).max(0.);
                        row[i]+=(amount*255.).round() as u16;
                    }
                }
            }
        }
        let dest=&mut mask.data[y*mask.w..(y+1)*mask.w];
        for (d,v) in dest.iter_mut().zip(&row) {*d=((v+2)/4).min(255) as u8;}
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

impl CanvasSurface {
    fn composite(&mut self,mask:&Mask,style:&PaintStyle,alpha:f32,clear:bool) {
        let grad=if let PaintStyle::Gradient(_,g)=style {Some(g.borrow())} else {None};
        let m=inverse(self.state.transform).unwrap_or(IDENTITY);
        for (row,data) in mask.data.chunks(mask.w.max(1)).enumerate() {
            let y=mask.y+row as i32;
            if !(0..self.height as i32).contains(&y) {continue}
            for (col,&cov) in data.iter().enumerate() {
                let x=mask.x+col as i32;
                if cov==0 || !(0..self.width as i32).contains(&x) {continue}
                let i=y as usize*self.width as usize+x as usize;
                let clip=self.state.clip_mask.as_ref().map_or(255,|m|m.coverage_at(x,y));
                let color=match style {PaintStyle::Color(c)=>*c,PaintStyle::Gradient(..)=>
                    grad.as_ref().unwrap().sample(map(m,(x as f32+0.5,y as f32+0.5)))};
                blend(&mut self.rgba[4*i..4*i+4],color,alpha*cov as f32*clip as f32/(255.*255.),clear);
            }
        }
        if !mask.data.is_empty() {self.dirty=true;}
    }
    fn draw_mask(&mut self,style:&PaintStyle,alpha:f32,clear:bool,mut raster:impl FnMut(P,i32)->Mask) {
        let s=&self.state;
        let shadow=s.shadow_color;
        let offset=(s.shadow_offset_x,s.shadow_offset_y);
        if !clear && shadow.a>0 && (offset!=(0.,0.) || s.shadow_blur>0.) {
            let radius=((s.shadow_blur.min(MAX_SHADOW_BLUR)*0.5).ceil()*0.65).round() as usize;
            let mut mask=raster(offset,radius as i32*3);
            // The ink's own alpha also contributes to the shadow.
            let m=inverse(s.transform).unwrap_or(IDENTITY);
            match style {
                PaintStyle::Color(c) if c.a<255 => for a in &mut mask.data {*a=((*a as u16*c.a as u16+127)/255) as u8;},
                PaintStyle::Gradient(_,g) => {
                    let g=g.borrow();
                    for (i,v) in mask.data.iter_mut().enumerate() {
                        let p=(mask.x as f32+(i%mask.w) as f32+0.5,mask.y as f32+(i/mask.w) as f32+0.5);
                        *v=((*v as u16*g.sample(map(m,minus(p,offset))).a as u16+127)/255) as u8;
                    }
                }
                _=>{}
            }
            mask.blur(radius);
            self.composite(&mask,&PaintStyle::Color(shadow),alpha,false);
        }
        self.composite(&raster((0.,0.),0),style,alpha,clear);
    }
    fn paint_parts(&mut self,parts:&[Subpath],rule:FillRule,style:&PaintStyle,alpha:f32,clear:bool) {
        let (w,h)=(self.width,self.height);
        self.draw_mask(style,alpha,clear,|offset,pad|coverage(parts,rule,w,h,offset,pad));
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
            PaintStyle::Color(c) if c.a==255 && self.state.global_alpha==1. && self.state.shadow_color.a==0 => Some(c),
            _=>None,
        };
        if !stroke && (clear || direct_color.is_some()) && self.state.clip_mask.is_none() &&
            m[1]==0. && m[2]==0. && [a.0,a.1,b.0,b.1].iter().all(|v|v.fract()==0.) {
            let clamp=|x:f32,max:u32|x.clamp(0.,max as f32) as usize;
            let (left,right)=(clamp(a.0.min(b.0),self.width),clamp(a.0.max(b.0),self.width));
            let (top,bottom)=(clamp(a.1.min(b.1),self.height),clamp(a.1.max(b.1),self.height));
            let width=self.width as usize;
            let c=if clear {Color::TRANSPARENT} else {direct_color.unwrap()};
            for row in top..bottom {
                let bytes=&mut self.rgba[(row*width+left)*4..(row*width+right)*4];
                if clear {bytes.fill(0);} else {for p in bytes.chunks_exact_mut(4) {p.copy_from_slice(&[c.r,c.g,c.b,c.a]);}}
            }
            self.dirty|=right>left && bottom>top;
            return
        }
        let old=std::mem::take(&mut self.path);
        self.rect(x,y,w,h);
        if stroke {self.stroke();} else if clear {
            let path=std::mem::take(&mut self.path);
            self.paint_parts(&path.parts,FillRule::NonZero,&PaintStyle::Color(Color::TRANSPARENT),1.,true);
        } else {self.fill(FillRule::NonZero);}
        self.path=old;
    }
    pub fn fill_rect(&mut self,x:f32,y:f32,w:f32,h:f32) {self.draw_rect(x,y,w,h,false,false);}
    pub fn clear_rect(&mut self,x:f32,y:f32,w:f32,h:f32) {self.draw_rect(x,y,w,h,false,true);}

    pub fn draw_image_rgba(
        &mut self,
        src_w: u32,
        src_h: u32,
        src_rgba: &[u8],
        mut sx: f32,
        mut sy: f32,
        mut sw: f32,
        mut sh: f32,
        mut dx: f32,
        mut dy: f32,
        mut dw: f32,
        mut dh: f32,
    ) {
        if sw == 0. || sh == 0. || dw == 0. || dh == 0. || self.width == 0 || self.height == 0 {
            return;
        }
        if sw < 0. { sx += sw; sw = -sw; }
        if sh < 0. { sy += sh; sh = -sh; }
        if dw < 0. { dx += dw; dw = -dw; }
        if dh < 0. { dy += dh; dh = -dh; }
        let m = self.state.transform;
        let Some(inv) = inverse(m) else { return };
        let corners = [
            map(m, (dx, dy)),
            map(m, (dx + dw, dy)),
            map(m, (dx + dw, dy + dh)),
            map(m, (dx, dy + dh)),
        ];
        let min_x = corners.iter().map(|p| p.0).fold(f32::INFINITY, f32::min).floor().max(0.0) as u32;
        let max_x = corners.iter().map(|p| p.0).fold(f32::NEG_INFINITY, f32::max).ceil().clamp(0.0, self.width as f32) as u32;
        let min_y = corners.iter().map(|p| p.1).fold(f32::INFINITY, f32::min).floor().max(0.0) as u32;
        let max_y = corners.iter().map(|p| p.1).fold(f32::NEG_INFINITY, f32::max).ceil().clamp(0.0, self.height as f32) as u32;
        let alpha_scale = self.state.global_alpha.clamp(0.0, 1.0);
        if alpha_scale <= 0.0 || min_x >= max_x || min_y >= max_y {
            return;
        }
        let dst_w = self.width as usize;
        let src_w_us = src_w as usize;
        for py in min_y..max_y {
            for px in min_x..max_x {
                let clip_cov = self.state.clip_mask.as_ref().map_or(255, |mask| mask.coverage_at(px as i32, py as i32));
                if clip_cov == 0 { continue; }
                let (lx, ly) = map(inv, (px as f32 + 0.5, py as f32 + 0.5));
                if lx < dx || lx >= dx + dw || ly < dy || ly >= dy + dh { continue; }
                let u = sx + ((lx - dx) / dw) * sw;
                let v = sy + ((ly - dy) / dh) * sh;
                if u < 0.0 || v < 0.0 || u >= src_w as f32 || v >= src_h as f32 { continue; }
                let ix = (u.floor() as usize).min(src_w_us - 1);
                let iy = (v.floor() as usize).min(src_h as usize - 1);
                let si = (iy * src_w_us + ix) * 4;
                if si + 3 >= src_rgba.len() { continue; }
                let sr = src_rgba[si] as f32;
                let sg = src_rgba[si + 1] as f32;
                let sb = src_rgba[si + 2] as f32;
                let sa = (src_rgba[si + 3] as f32 / 255.0) * alpha_scale * (clip_cov as f32 / 255.0);
                if sa <= 0.0 { continue; }
                let di = (py as usize * dst_w + px as usize) * 4;
                if sa >= 1.0 {
                    self.rgba[di] = sr as u8;
                    self.rgba[di + 1] = sg as u8;
                    self.rgba[di + 2] = sb as u8;
                    self.rgba[di + 3] = 255;
                } else {
                    let da = self.rgba[di + 3] as f32 / 255.0;
                    let out_a = sa + da * (1.0 - sa);
                    if out_a > 0.0 {
                        let mix = |s: f32, d: u8| ((s * sa + d as f32 * da * (1.0 - sa)) / out_a).round().clamp(0.0, 255.0) as u8;
                        self.rgba[di] = mix(sr, self.rgba[di]);
                        self.rgba[di + 1] = mix(sg, self.rgba[di + 1]);
                        self.rgba[di + 2] = mix(sb, self.rgba[di + 2]);
                        self.rgba[di + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
                    }
                }
            }
        }
        self.dirty = true;
    }
    pub fn stroke_rect(&mut self,x:f32,y:f32,w:f32,h:f32) {self.draw_rect(x,y,w,h,true,false);}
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
fn fan(out:&mut Vec<Subpath>,p:P,start:P,angle:f32,r:f32) {
    let turns=(angle.abs()/(PI/8.)).ceil().max(1.) as usize;
    let base=start.1.atan2(start.0);
    let mut poly=vec![p];
    for i in 0..=turns {
        let (s,c)=(base+angle*i as f32/turns as f32).sin_cos();poly.push(plus(p,(r*c,r*s)));
    }
    polygon(out,poly);
}
fn ribbon(out:&mut Vec<Subpath>,part:&Subpath,hw:f32,state:&Canvas2dState) {
    let points=&part.points;
    let n=points.len();
    if n<2 {return}
    let count=if part.closed {n} else {n-1};
    for i in 0..count {
        let (mut a,mut b)=(points[i],points[(i+1)%n]);
        let dir=unit(minus(b,a));
        if !finite(dir) {continue}
        let left=times(normal(dir),hw);
        if !part.closed && state.line_cap==LineCap::Square {
            if i==0 {a=minus(a,times(dir,hw));}
            if i+1==count {b=plus(b,times(dir,hw));}
        }
        polygon(out,vec![plus(a,left),plus(b,left),minus(b,left),minus(a,left)]);
        if !part.closed && state.line_cap==LineCap::Round {
            if i==0 {fan(out,a,left,PI,hw);}
            if i+1==count {fan(out,b,left,-PI,hw);}
        }
        if i==0 && !part.closed {continue}
        let prev=unit(minus(a,points[(i+n-1)%n]));
        let turn=cross(prev,dir);
        if !turn.is_finite() || turn.abs()<1e-6 {continue}
        let side=-turn.signum()*hw;
        let (u,v)=(times(normal(prev),side),times(normal(dir),side));
        if state.line_join==LineJoin::Round {fan(out,a,u,turn.atan2(dot(prev,dir)),hw);continue}
        let mut wedge=vec![a,plus(a,u)];
        if state.line_join==LineJoin::Miter {
            let m=times(plus(u,v),1./(1.+dot(prev,dir)));
            if len(m)<=state.miter_limit*hw {wedge.push(plus(a,m));}
        }
        wedge.push(plus(a,v)); polygon(out,wedge);
    }
}
impl CanvasSurface {
    pub fn stroke(&mut self) {
        let scale=(self.state.transform[0]*self.state.transform[3]-self.state.transform[1]*self.state.transform[2]).abs().sqrt();
        let raw=self.state.line_width*0.5*scale;
        if raw<=0. || !raw.is_finite() {return}
        let mut outlines=Vec::new();
        let mut budget=MAX_PATH_SEGMENTS;
        for p in &self.path.parts {
            if self.state.line_dash.is_empty() {ribbon(&mut outlines,p,raw.max(0.5),&self.state);}
            else {for d in dash(p,&self.state.line_dash,self.state.line_dash_offset,scale,&mut budget) {
                ribbon(&mut outlines,&d,raw.max(0.5),&self.state);
            }}
        }
        self.paint_parts(&outlines,FillRule::NonZero,&self.state.stroke_style.clone(),(2.*raw).min(1.)*self.state.global_alpha,false);
    }
    pub fn get_image_data(&self,sx:i32,sy:i32,sw:u32,sh:u32)->Vec<u8> {
        let Some(n)=(sw as usize).checked_mul(sh as usize).filter(|n|*n<=MAX_CANVAS_PIXELS) else {return vec![]};
        let mut out=vec![0;n*4];
        self.image_rows(sx,sy,sw,sh,|canvas,image,count|out[image..image+count].copy_from_slice(&self.rgba[canvas..canvas+count]));
        out
    }
    pub fn put_image_data(&mut self,dx:i32,dy:i32,sw:u32,sh:u32,data:&[u8]) {
        if (sw as usize).checked_mul(sh as usize).and_then(|n|n.checked_mul(4))!=Some(data.len()) {return}
        let mut rgba=std::mem::take(&mut self.rgba);
        self.image_rows(dx,dy,sw,sh,|canvas,image,count|rgba[canvas..canvas+count].copy_from_slice(&data[image..image+count]));
        self.rgba=rgba;self.dirty=true;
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
fn glyph(ch:char,mono:bool)->(u64,f32) {
    let code=ch as usize;
    let index=if (32..127).contains(&code) {code-32}
        else {MATH.chars().position(|c|c==ch).map_or('?' as usize-32,|i|95+i)};
    let ink=GLYPHS[index];
    let packed=if ink==0 {0} else {ink>>(ink.trailing_zeros()/8*8)};
    let width=(64-packed.leading_zeros()).div_ceil(8) as f32;
    (packed,if mono || ch.is_ascii_digit() {6.} else if ink==0 {3.} else {width+1.})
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
impl CanvasSurface {
    pub fn measure_text(&self,text:&str)->(f32,f32,f32) {
        let font=&self.state.font;
        let width=text.chars().map(|c|glyph(c,font.mono).1).sum::<f32>()*font.size_px/8.;
        (width,font.size_px*0.8,font.size_px*0.2)
    }
    fn text(&mut self,text:&str,x:f32,y:f32,max_width:Option<f32>,stroke:bool) {
        let (width,_,_)=self.measure_text(text);
        if width<=0. || max_width.is_some_and(|v|v<=0.) {return}
        let width_used=max_width.map_or(width,|v|v.min(width));
        let font=&self.state.font;
        let font_scale=font.size_px/8.;
        let left=x-match self.state.text_align {TextAlign::Center=>width_used/2.,TextAlign::End|TextAlign::Right=>width_used,_=>0.};
        let top=y+font.size_px*match self.state.text_baseline {
            TextBaseline::Top=>0.,TextBaseline::Hanging=>0.1,TextBaseline::Middle=>-0.5,
            TextBaseline::Alphabetic=>-0.8,TextBaseline::Bottom|TextBaseline::Ideographic=>-1.,
        };
        let sx=font_scale*width_used/width;
        let m=product(self.state.transform,[sx,0.,if font.italic {-0.2*sx} else {0.},font_scale,left,top]);
        let Some(inv)=inverse(m) else {return};
        let advance=width/font_scale;
        let mono=font.mono;
        let dilation=if font.bold {0.75} else {0.};
        let r=if stroke {self.state.line_width/2./font_scale} else {0.};
        let bounds=|left:f32,right:f32| {
            let mut lo=(f32::INFINITY,f32::INFINITY);
            let mut hi=(f32::NEG_INFINITY,f32::NEG_INFINITY);
            for p in [(left,-r),(right,-r),(left,8.+r),(right,8.+r)] {
                let p=map(m,p);
                lo=(lo.0.min(p.0),lo.1.min(p.1));hi=(hi.0.max(p.0),hi.1.max(p.1));
            }
            (lo,hi)
        };
        let (lo,hi)=bounds(-r,advance+r+dilation);
        let style=if stroke {&self.state.stroke_style} else {&self.state.fill_style}.clone();
        let (w,h)=(self.width,self.height);
        self.draw_mask(&style,self.state.global_alpha,false,|offset,pad| {
            let p=pad as f32;
            let mut mask=Mask::bounds(plus(plus(lo,offset),(-p,-p)),plus(plus(hi,offset),(p,p)),w,h,pad);
            if mask.data.is_empty() {return mask}
            // Stream the string. Even when maxWidth fits a long label into one pixel, the
            // allocation is bounded by the bitmap. Combine overlapping glyphs per subsample.
            let mut cursor=0.;
            for ch in text.chars() {
                let (ink,step)=glyph(ch,mono);
                let at=cursor;
                cursor+=step;
                if ink==0 {continue}
                let (lo,hi)=bounds(at-r,at+8.+dilation+r);
                let l=((lo.0+offset.0).floor() as i32).max(mask.x);
                let t=((lo.1+offset.1).floor() as i32).max(mask.y);
                let right=((hi.0+offset.0).ceil() as i32).min(mask.x+mask.w as i32);
                let bottom=((hi.1+offset.1).ceil() as i32).min(mask.y+mask.h as i32);
                for y in t..bottom {
                    for x in l..right {
                        let idx=(y-mask.y) as usize*mask.w+(x-mask.x) as usize;
                        if mask.data[idx]==15 {continue}
                        for (bit,dx,dy) in [(1,0.25,0.25),(2,0.75,0.25),(4,0.25,0.75),(8,0.75,0.75)] {
                            let (u,v)=map(inv,(x as f32-offset.0+dx,y as f32-offset.1+dy));
                            let sample=|col:f32|if stroke {near_outline(ink,(col,v),r)}
                                else {glyph_ink(ink,col.floor() as i32,v.floor() as i32)};
                            if sample(u-at) || (dilation>0. && sample(u-at-dilation)) {mask.data[idx]|=bit;}
                        }
                    }
                }
            }
            for a in &mut mask.data {*a=((a.count_ones()*255+2)/4) as u8;}
            mask
        });
    }
    pub fn fill_text(&mut self,text:&str,x:f32,y:f32,max_width:Option<f32>) {self.text(text,x,y,max_width,false);}
    pub fn stroke_text(&mut self,text:&str,x:f32,y:f32,max_width:Option<f32>) {self.text(text,x,y,max_width,true);}
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aa_fill_stroke_dash_gradient_shadow_and_text() {
        let mut c=CanvasSurface::new(CanvasHandle(1),80,64);
        let alpha=|c:&CanvasSurface,x,y|c.get_image_data(x,y,1,1)[3];
        let gradient=CanvasGradientData{kind:GradientKind::Linear{x0:0.,y0:0.,x1:20.,y1:0.},
            stops:vec![(0.,Color::BLACK),(1.,Color::WHITE)]};
        c.state.fill_style=PaintStyle::Gradient(2,Rc::new(RefCell::new(gradient)));
        c.fill_rect(0.,0.,20.,5.);
        assert!(c.get_image_data(1,1,1,1)[0]<c.get_image_data(17,1,1,1)[0],"gradient varies along x");
        c.clear_rect(1.,1.,2.,2.);
        assert_eq!(alpha(&c,1,1),0,"clearRect erases opaque ink");
        c.state.line_dash=vec![4.,4.];
        c.move_to(0.,8.5);c.line_to(30.,8.5);c.stroke();
        assert_eq!((alpha(&c,2,8),alpha(&c,6,8)),(255,0),"dash gap is transparent");
        c.save();c.translate(10.,15.);c.rotate(0.1);c.scale(1.5,1.5);
        c.begin_path();c.arc(5.,4.,3.,0.,TAU,false);
        c.bezier_curve_to(9.,6.,10.,8.,12.,7.);c.fill(FillRule::NonZero);c.restore();
        assert!(c.rgba.chunks_exact(4).any(|p|(1..255).contains(&p[3])),"curve has fractional coverage");
        c.state.shadow_color=Color::BLACK;c.state.shadow_blur=5.;
        c.state.fill_style=PaintStyle::Color(Color::WHITE);c.fill_rect(40.,12.,10.,10.);
        assert!(alpha(&c,39,17)>0 && alpha(&c,44,17)==255,"blur extends outside the solid shape");
        c.state.shadow_color=Color::TRANSPARENT;c.state.line_dash.clear();c.stroke_rect(60.,9.,10.,14.);
        c.fill_text("V=12.5µV",1.,55.,None);
        assert!(c.get_image_data(0,44,64,14).chunks_exact(4).any(|p|p[3]==255),"opaque glyph interiors");
        let text_pixels=c.rgba.clone();
        c.begin_path();c.rect(1.,1.,4.,4.);c.clip(FillRule::NonZero);
        c.fill_rect(12.,56.,10.,8.);
        assert_eq!(c.rgba,text_pixels,"clip excludes later ink");

        // A long sampled series keeps at most the path budget and beginPath starts fresh.
        c.begin_path();
        for x in 0..100_000 { c.line_to(x as f32, 0.); }
        assert_eq!(c.path.count, MAX_PATH_SEGMENTS);
        c.begin_path(); c.move_to(1., 1.);
        assert_eq!(c.path.count, 1);
    }
}
