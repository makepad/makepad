//! What `fillStyle` and `strokeStyle` share by reference: `CanvasGradient` and `CanvasPattern`.
#![forbid(unsafe_code)]
use super::{dot, inverse, map, minus, Matrix, WideImage, P};
use makepad_web_types::Color;
use std::f32::consts::TAU;
use std::rc::Rc;
use std::sync::Arc;

#[derive(Clone,Debug)]
pub(crate) enum PaintKind {
    Linear { x0:f32,y0:f32,x1:f32,y1:f32 },
    Radial { x0:f32,y0:f32,r0:f32,x1:f32,y1:f32,r1:f32 },
    /// `angle` in radians, clockwise from the positive x axis.
    Conic { angle:f32,x:f32,y:f32 },
    Pattern(Pattern),
}
/// An image repeated over the plane, as it was when `createPattern` ran.
#[derive(Clone,Debug)]
pub(crate) struct Pattern {
    pub width:u32,pub height:u32,pub rgba:Rc<Vec<u8>>,
    /// Physical samples per intrinsic pixel.
    pub scale:P,
    /// The pixels a wide surface draws, where 8-bit sRGB would lose some.
    pub wide:Option<Arc<WideImage>>,
    pub repeat_x:bool,pub repeat_y:bool,
    /// `setTransform()`: maps pattern pixels into user space.
    pub transform:Matrix,
    pub origin_clean:bool,
}
impl Pattern {
    fn sample(&self,p:P,smooth:bool)->Color {
        let [r,g,b,a]=self.filtered(p,smooth,|i|{
            let t=&self.rgba[i*4..i*4+4];
            [t[0],t[1],t[2],t[3]].map(f32::from)
        });
        let c=|v:f32|v.round().clamp(0.,255.) as u8;
        Color::rgba(c(r),c(g),c(b),c(a))
    }
    /// The colour at `p` of `rgba`, this pattern's pixels as floats; all zero outside it.
    pub fn sample_floats(&self,rgba:&[f32],p:P,smooth:bool)->[f32;4] {
        self.filtered(p,smooth,|i|[rgba[i*4],rgba[i*4+1],rgba[i*4+2],rgba[i*4+3]])
    }
    /// The straight colour at `p`, `fetch` giving the pixel at an index, row by row.
    fn filtered(&self,p:P,smooth:bool,fetch:impl Fn(usize)->[f32;4])->[f32;4] {
        let Some(inv)=inverse(self.transform) else {return [0.;4]};
        let (u,v)=map(inv,p);
        let (u,v)=(u*self.scale.0,v*self.scale.1);
        let (w,h)=(i64::from(self.width),i64::from(self.height));
        if w==0 || h==0 || !u.is_finite() || !v.is_finite() {return [0.;4]}
        if (!self.repeat_x && !(0.0..w as f32).contains(&u)) || (!self.repeat_y && !(0.0..h as f32).contains(&v)) {
            return [0.;4]
        }
        let texel=|x:i64,y:i64| {
            let x=if self.repeat_x {x.rem_euclid(w)} else {x.clamp(0,w-1)};
            let y=if self.repeat_y {y.rem_euclid(h)} else {y.clamp(0,h-1)};
            fetch((y*w+x) as usize)
        };
        if !smooth {return texel(u.floor() as i64,v.floor() as i64)}
        let (fx,fy)=(u-0.5,v-0.5);
        let (x,y)=(fx.floor(),fy.floor());
        let (tx,ty)=(fx-x,fy-y);
        let (x,y)=(x as i64,y as i64);
        // Weights apply to premultiplied colour, so clear pixels add no tint.
        let mut sum=[0.0f32;4];
        for (dx,dy,weight) in [(0,0,(1.-tx)*(1.-ty)),(1,0,tx*(1.-ty)),(0,1,(1.-tx)*ty),(1,1,tx*ty)] {
            let t=texel(x.saturating_add(dx),y.saturating_add(dy));
            let a=t[3]*weight;
            for i in 0..3 {sum[i]+=t[i]*a;}
            sum[3]+=a;
        }
        if sum[3]<=0. {return [0.;4]}
        [sum[0]/sum[3],sum[1]/sum[3],sum[2]/sum[3],sum[3]]
    }
}

/// A `CanvasGradient` with its stops, or a `CanvasPattern` (which has none).
#[derive(Clone,Debug)]
pub(crate) struct CanvasGradientData {
    pub kind: PaintKind,
    pub stops: Vec<(f32,Color)>,
    /// The stops in premultiplied Oklab; filled once a stop uses a modern colour syntax,
    /// which moves the whole gradient's interpolation there.
    pub oklab: Vec<[f32;4]>,
}

impl CanvasGradientData {
    pub fn pattern(&self)->Option<&Pattern> {
        match &self.kind {PaintKind::Pattern(p)=>Some(p),_=>None}
    }
    /// The colour at `p` in user space; `smooth` filters a pattern's pixels.
    pub fn sample(&self,p:P,smooth:bool)->Color {
        let t = match &self.kind {
            PaintKind::Pattern(pattern)=>return pattern.sample(p,smooth),
            &PaintKind::Linear{x0,y0,x1,y1} => {
                let d = (x1-x0,y1-y0);
                if dot(d,d)==0. {return Color::TRANSPARENT}
                dot(minus(p,(x0,y0)),d)/dot(d,d)
            }
            &PaintKind::Conic{angle,x,y}=>{
                let q=minus(p,(x,y));
                ((q.1.atan2(q.0)-angle)/TAU).rem_euclid(1.)
            }
            &PaintKind::Radial{x0,y0,r0,x1,y1,r1} => {
                let d = (x1-x0,y1-y0);
                let dr = r1-r0;
                if d==(0.,0.) && dr==0. {return Color::TRANSPARENT}
                let q = minus(p,(x0,y0));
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
        if let (Some(a),Some(b))=(self.oklab.get(idx-1),self.oklab.get(idx)) {
            return from_oklab(std::array::from_fn(|i|a[i]+(b[i]-a[i])*f))
        }
        let mix=|a:u8,b:u8|(a as f32+(b as f32-a as f32)*f).round() as u8;
        Color::rgba(mix(a.r,b.r),mix(a.g,b.g),mix(a.b,b.b),mix(a.a,b.a))
    }
}

/// Oklab (Ottosson's published matrices) with the colour channels premultiplied by alpha.
pub(crate) fn to_oklab(c:Color)->[f32;4] {
    let linear=|v:u8|{let v=f32::from(v)/255.;if v<=0.04045 {v/12.92} else {((v+0.055)/1.055).powf(2.4)}};
    let (r,g,b,alpha)=(linear(c.r),linear(c.g),linear(c.b),f32::from(c.a)/255.);
    let l=(0.412_221_47*r+0.536_332_54*g+0.051_445_993*b).cbrt();
    let m=(0.211_903_5*r+0.680_699_5*g+0.107_396_96*b).cbrt();
    let s=(0.088_302_46*r+0.281_718_85*g+0.629_978_7*b).cbrt();
    [
        (0.210_454_26*l+0.793_617_8*m-0.004_072_047*s)*alpha,
        (1.977_998_5*l-2.428_592_2*m+0.450_593_7*s)*alpha,
        (0.025_904_037*l+0.782_771_77*m-0.808_675_77*s)*alpha,
        alpha,
    ]
}

fn from_oklab([l,a,b,alpha]:[f32;4])->Color {
    if alpha<=0. {return Color::TRANSPARENT}
    let (l,a,b)=(l/alpha,a/alpha,b/alpha);
    let cube=|v:f32|v*v*v;
    let x=cube(l+0.396_337_78*a+0.215_803_76*b);
    let y=cube(l-0.105_561_346*a-0.063_854_17*b);
    let z=cube(l-0.089_484_18*a-1.291_485_5*b);
    let byte=|v:f32|{
        let v=v.clamp(0.,1.);
        let v=if v<=0.003_130_8 {v*12.92} else {1.055*v.powf(1./2.4)-0.055};
        (v*255.).round() as u8
    };
    Color::rgba(
        byte(4.076_741_7*x-3.307_711_6*y+0.230_969_94*z),
        byte(-1.268_438*x+2.609_757_4*y-0.341_319_4*z),
        byte(-0.004_196_086_3*x-0.703_418_6*y+1.707_614_7*z),
        (alpha.min(1.)*255.).round() as u8,
    )
}
