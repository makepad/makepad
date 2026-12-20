//! Canvas colour spaces and pixel formats (HTML §4.12.5.1.1): the predefined spaces of CSS
//! Color 4, binary16, and pixels kept as floats because 8-bit sRGB cannot hold them.
//! Colour values are straight (not premultiplied) and extended: a channel outside `0..=1` is a
//! colour outside the space's gamut or brighter than its white.
#![forbid(unsafe_code)]
use makepad_web_types::Color;
use std::borrow::Cow;
use std::sync::Arc;

/// The colour space of `ImageData`, of a bitmap and of a context's settings.
#[derive(Clone,Copy,PartialEq,Eq,Debug,Default)]
pub(crate) enum ColorSpace { #[default] Srgb, DisplayP3, SrgbLinear, DisplayP3Linear }
impl ColorSpace {
    pub fn name(self)->&'static str {
        match self {Self::Srgb=>"srgb",Self::DisplayP3=>"display-p3",Self::SrgbLinear=>"srgb-linear",Self::DisplayP3Linear=>"display-p3-linear"}
    }
    pub fn from_name(name:&str)->Option<Self> {
        [Self::Srgb,Self::DisplayP3,Self::SrgbLinear,Self::DisplayP3Linear].into_iter().find(|s|s.name()==name)
    }
    pub fn p3(self)->bool {matches!(self,Self::DisplayP3|Self::DisplayP3Linear)}
    pub fn linear(self)->bool {matches!(self,Self::SrgbLinear|Self::DisplayP3Linear)}
}

/// The sRGB transfer function, extended to negative values by symmetry.
fn to_linear(v:f32)->f32 {
    let a=v.abs();
    if a<=0.04045 {v/12.92} else {((a+0.055)/1.055).powf(2.4).copysign(v)}
}
fn from_linear(v:f32)->f32 {
    let a=v.abs();
    if a<=0.0031308 {v*12.92} else {(1.055*a.powf(1./2.4)-0.055).copysign(v)}
}

/// Converts colour channels between spaces; nothing is clipped.
#[derive(Clone,Copy)]
pub(crate) struct Conversion { from:ColorSpace,to:ColorSpace }
impl Conversion {
    pub fn new(from:ColorSpace,to:ColorSpace)->Self {Self{from,to}}
    pub fn apply(self,c:[f32;3])->[f32;3] {
        let Self{from,to}=self;
        if from==to {return c}
        let c=if from.linear() {c} else {c.map(to_linear)};
        let c=if from.p3()==to.p3() {c} else {
            let m:[[f32;3];3]=if to.p3() {
                [[0.822462,0.177538,0.],[0.033194,0.966806,0.],[0.017083,0.072397,0.910520]]
            } else {
                [[1.224940,-0.224940,0.],[-0.042057,1.042057,0.],[-0.019638,-0.078636,1.098274]]
            };
            m.map(|row|row[0]*c[0]+row[1]*c[1]+row[2]*c[2])
        };
        if to.linear() {c} else {c.map(from_linear)}
    }
    fn apply_pixel(self,[r,g,b,a]:[f32;4])->[f32;4] {
        let [r,g,b]=self.apply([r,g,b]);
        [r,g,b,a]
    }
}

fn unit_byte(v:f32)->u8 {(v.clamp(0.,1.)*255.).round() as u8}
/// An 8-bit pixel as floats.
pub(crate) fn unpack(p:&[u8])->[f32;4] {std::array::from_fn(|i|f32::from(p[i])/255.)}
/// A float pixel clipped to the nearest 8-bit one.
pub(crate) fn pack(p:[f32;4])->[u8;4] {p.map(unit_byte)}
/// A CSS colour (8-bit sRGB) in `space`.
pub(crate) fn from_srgb(c:Color,space:ColorSpace)->[f32;4] {
    Conversion::new(ColorSpace::Srgb,space).apply_pixel(unpack(&[c.r,c.g,c.b,c.a]))
}
/// The colour of `space` as 8-bit sRGB, out-of-gamut channels clipped.
pub(crate) fn to_srgb_color(p:[f32;4],space:ColorSpace)->Color {
    let [r,g,b,a]=pack(Conversion::new(space,ColorSpace::Srgb).apply_pixel(p));
    Color::rgba(r,g,b,a)
}

/// A colour in `space`, from its parsed 8-bit sRGB value and, where the syntax was kept, its
/// text. `color()` keeps its full precision and gamut; other syntaxes use the sRGB value.
pub(crate) fn css_color(color:Color,text:Option<&str>,space:ColorSpace)->[f32;4] {
    text.and_then(|text|color_function(text,space)).unwrap_or_else(||from_srgb(color,space))
}
fn color_function(text:&str,to:ColorSpace)->Option<[f32;4]> {
    let body=text.trim().to_ascii_lowercase();
    let body=body.strip_prefix("color(")?.strip_suffix(')')?.replace('/'," / ");
    let mut words=body.split_ascii_whitespace();
    let from=ColorSpace::from_name(words.next()?)?;
    let channel=|word:&str|->Option<f32> {
        if word=="none" {return Some(0.)}
        let (number,scale)=word.strip_suffix('%').map_or((word,1.),|n|(n,0.01));
        number.parse::<f32>().ok().filter(|v|v.is_finite()).map(|v|v*scale)
    };
    let rgb=[channel(words.next()?)?,channel(words.next()?)?,channel(words.next()?)?];
    let alpha=match words.next() {
        None=>1.,
        Some("/")=>channel(words.next()?)?.clamp(0.,1.),
        Some(_)=>return None,
    };
    if words.next().is_some() {return None}
    let [r,g,b]=Conversion::new(from,to).apply(rgb);
    Some([r,g,b,alpha])
}

/// The nearest binary16, ties to even.
pub(crate) fn f32_to_half(v:f32)->u16 {
    let bits=v.to_bits();
    let sign=((bits>>16)&0x8000) as u16;
    let (exponent,mantissa)=(((bits>>23)&0xff) as i32,bits&0x7f_ffff);
    if exponent==0xff {return sign|0x7c00|if mantissa!=0 {0x200} else {0}}
    let exponent=exponent-127+15;
    if exponent>=31 {return sign|0x7c00}
    if exponent < -10 {return sign}
    let (kept,shift)=if exponent<=0 {(mantissa|0x80_0000,(14-exponent) as u32)} else {(mantissa,13)};
    let half=(exponent.max(0) as u32)<<10 | (kept>>shift);
    let (rest,middle)=(kept&((1<<shift)-1),1<<(shift-1));
    // Rounding up carries into the exponent, which is the next value.
    sign|(half+u32::from(rest>middle || (rest==middle && half&1==1))) as u16
}
pub(crate) fn half_to_f32(bits:u16)->f32 {
    let sign=u32::from(bits&0x8000)<<16;
    let (exponent,mantissa)=(u32::from(bits>>10)&0x1f,u32::from(bits&0x3ff));
    match exponent {
        0=>{let v=mantissa as f32/16_777_216.;if sign==0 {v} else {-v}}
        31=>f32::from_bits(sign|0x7f80_0000|mantissa<<13),
        _=>f32::from_bits(sign|(exponent+112)<<23|mantissa<<13),
    }
}

/// Pixels that 8-bit sRGB cannot hold: straight RGBA floats in `space`, top row first.
#[derive(Debug)]
pub(crate) struct WideImage {
    pub width:u32,pub height:u32,pub space:ColorSpace,
    /// Whether the channels are `float16`; otherwise they are whole 255ths.
    pub float:bool,
    pub rgba:Vec<f32>,
}
impl WideImage {
    /// The pixels in `space`, extended values kept.
    pub fn converted(&self,space:ColorSpace)->Cow<'_,[f32]> {
        if self.space==space {return Cow::Borrowed(&self.rgba)}
        let conversion=Conversion::new(self.space,space);
        Cow::Owned(self.rgba.chunks_exact(4).flat_map(|p|conversion.apply_pixel([p[0],p[1],p[2],p[3]])).collect())
    }
    /// The pixels clipped to 8-bit sRGB.
    pub fn srgb8(&self)->Vec<u8> {
        self.converted(ColorSpace::Srgb).iter().map(|&v|unit_byte(v)).collect()
    }
}

/// The pixels of an image source.
pub(crate) enum Pixels { Srgb8(Vec<u8>), Wide(Arc<WideImage>) }
/// Borrowed pixels of either kind.
pub(crate) enum PixelsRef<'a> { Srgb8(&'a [u8]), Wide(&'a WideImage) }
pub(crate) trait SourcePixels { fn pixels(&self)->PixelsRef<'_>; }
impl SourcePixels for Pixels {
    fn pixels(&self)->PixelsRef<'_> {
        match self {Self::Srgb8(rgba)=>PixelsRef::Srgb8(rgba),Self::Wide(image)=>PixelsRef::Wide(image)}
    }
}
impl<const N:usize> SourcePixels for [u8;N] {
    fn pixels(&self)->PixelsRef<'_> {PixelsRef::Srgb8(self)}
}

/// The transfer curve of one channel of an ICC matrix profile.
#[derive(Clone,Debug,PartialEq)]
pub(crate) enum Curve {
    /// `para` (ICC.1 10.18): the function type and its parameters; a `curv` gamma is type 0.
    Parametric(u16,[f32;7]),
    /// `curv` samples over `0..=1`.
    Table(Arc<[f32]>),
}
impl Curve {
    fn linear(&self,x:f32)->f32 {
        match self {
            Self::Parametric(kind,[g,a,b,c,d,e,f])=>{
                let power=|x:f32|(a*x+b).max(0.).powf(*g);
                match kind {
                    0=>x.powf(*g),
                    1=>if a*x+b>=0. {power(x)} else {0.},
                    2=>if a*x+b>=0. {power(x)+c} else {*c},
                    3=>if x>=*d {power(x)} else {c*x},
                    _=>if x>=*d {power(x)+e} else {c*x+f},
                }
            }
            Self::Table(table)=>{
                let at=x.clamp(0.,1.)*(table.len()-1) as f32;
                let low=at as usize;
                let high=(low+1).min(table.len()-1);
                table[low]+(table[high]-table[low])*at.fract()
            }
        }
    }
}

/// The colours of a picture file that declares a space other than sRGB: display-p3, the three
/// curves and the matrix to linear display-p3 of another ICC matrix profile, or the display-p3
/// pixels of a CMYK file, which its decoded sRGB pixels cannot give back.
#[derive(Clone,Debug)]
pub(crate) enum PictureColor { DisplayP3, Matrix(Box<([Curve;3],[[f32;3];3])>), Converted(Arc<[f32]>) }
impl PictureColor {
    /// Keep the wide colours from a CMYK profile that sRGB would clip.
    pub fn from_cmyk(picture:makepad_image_decode::CmykPicture)->Self {
        let conversion=Conversion::new(ColorSpace::SrgbLinear,ColorSpace::DisplayP3);
        Self::Converted(picture.linear_srgb.chunks_exact(4)
            .flat_map(|p|conversion.apply_pixel([p[0],p[1],p[2],p[3]]).map(|v|v.clamp(0.,1.))).collect())
    }

    /// The pixels of the file, straight RGBA samples of `0..=1`, as a wide image.
    pub fn wide(&self,width:u32,height:u32,float:bool,mut rgba:Vec<f32>)->WideImage {
        if let Self::Converted(pixels)=self {
            if pixels.len()==rgba.len() {rgba.copy_from_slice(pixels);}
        }
        if let Self::Matrix(profile)=self {
            let (curves,matrix)=&**profile;
            for p in rgba.chunks_exact_mut(4) {
                let c:[f32;3]=std::array::from_fn(|i|curves[i].linear(p[i]));
                for (i,row) in matrix.iter().enumerate() {p[i]=from_linear(row[0]*c[0]+row[1]*c[1]+row[2]*c[2]);}
            }
        }
        WideImage{width,height,space:ColorSpace::DisplayP3,float,rgba}
    }
}

/// The red, green and blue colorants of display-p3 and of sRGB as ICC profiles state them
/// (XYZ adapted to D50).
const P3_COLORANTS:[[f32;3];3]=[[0.51512,0.24120,-0.00105],[0.29198,0.69225,0.04189],[0.15710,0.06657,0.78407]];
const SRGB_COLORANTS:[[f32;3];3]=[[0.43607,0.22249,0.01392],[0.38515,0.71687,0.09710],[0.14307,0.06061,0.71410]];

/// The colour profile a picture file declares when its colours are not sRGB: a CMYK JPEG's
/// lookup table, or in a PNG a `cICP` chunk naming
/// display-p3 (primaries 12 with the sRGB transfer function), else the matrix profile of its
/// `iCCP` chunk.
pub(crate) fn file_color(png:&[u8])->Option<PictureColor> {
    if png.starts_with(&[0xff,0xd8]) {
        return makepad_image_decode::decode_cmyk_jpg(png,&crate::fetch_worker::IMAGE_LIMITS).ok()?.map(PictureColor::from_cmyk)
    }
    let mut rest=png.strip_prefix(b"\x89PNG\r\n\x1a\n")?;
    let mut profile=None;
    while let Some((head,tail))=rest.split_first_chunk::<8>() {
        let length=u32::from_be_bytes([head[0],head[1],head[2],head[3]]) as usize;
        match &head[4..] {
            // It takes precedence over a profile.
            b"cICP"=>return (tail.get(..length)?==[12,13,0,1]).then_some(PictureColor::DisplayP3),
            b"iCCP"=>profile=tail.get(..length),
            // Both come before the image data.
            b"IDAT"=>break,
            _=>{}
        }
        rest=tail.get(length.checked_add(4)?..)?;
    }
    // A name, its terminator, the compression method and the zlib stream.
    let profile=profile?;
    let name=profile.iter().position(|&b|b==0)?;
    // Matrix profiles are a few kilobytes; a profile with larger tables is not read.
    let mut icc=vec![0;1<<20];
    let (_,length)=makepad_fast_inflate::zlib_decompress(profile.get(name+2..)?,&mut icc).ok()?;
    icc_color(&icc[..length])
}

/// An ICC RGB matrix profile (ICC.1); `None` for sRGB itself and for other kinds of profile.
fn icc_color(icc:&[u8])->Option<PictureColor> {
    let word=|at:usize|icc.get(at..at.checked_add(4)?).map(|b|u32::from_be_bytes([b[0],b[1],b[2],b[3]]));
    let half=|at:usize|icc.get(at..at.checked_add(2)?).map(|b|u16::from_be_bytes([b[0],b[1]]));
    // s15Fixed16Number.
    let fixed=|at:usize|word(at).map(|v|v as i32 as f32/65536.);
    if icc.get(16..24)!=Some(&b"RGB XYZ "[..]) {return None}
    let tag=|name:&[u8;4]|->Option<usize> {
        (0..word(128)? as usize).map(|i|132+i*12).take_while(|&at|at+12<=icc.len())
            .find(|&at|icc[at..at+4]==name[..]).and_then(|at|word(at+4)).map(|v|v as usize)
    };
    let xyz=|name:&[u8;4]|->Option<[f32;3]> {
        let at=tag(name)?;
        Some([fixed(at+8)?,fixed(at+12)?,fixed(at+16)?])
    };
    let curve=|name:&[u8;4]|->Option<Curve> {
        let at=tag(name)?;
        match icc.get(at..at+4)? {
            b"para"=>{
                let kind=half(at+8)?;
                let count=*[1,3,4,5,7].get(usize::from(kind))?;
                let mut params=[0.;7];
                for (i,v) in params.iter_mut().take(count).enumerate() {*v=fixed(at+12+i*4)?;}
                Some(Curve::Parametric(kind,params))
            }
            b"curv"=>{
                let count=word(at+8)? as usize;
                let gamma=|g:f32|Curve::Parametric(0,[g,0.,0.,0.,0.,0.,0.]);
                match count {
                    0=>Some(gamma(1.)),
                    1=>Some(gamma(f32::from(half(at+12)?)/256.)),
                    _=>{
                        let samples=icc.get(at+12..count.checked_mul(2)?.checked_add(at+12)?)?;
                        Some(Curve::Table(samples.chunks_exact(2).map(|b|f32::from(u16::from_be_bytes([b[0],b[1]]))/65535.).collect()))
                    }
                }
            }
            _=>None,
        }
    };
    let colorants=[xyz(b"rXYZ")?,xyz(b"gXYZ")?,xyz(b"bXYZ")?];
    let curves=[curve(b"rTRC")?,curve(b"gTRC")?,curve(b"bTRC")?];
    let like=|other:&[[f32;3];3]|colorants.iter().flatten().zip(other.iter().flatten()).all(|(a,b)|(a-b).abs()<0.002);
    let srgb_curves=curves.iter().all(|c|[0.,0.04,0.2,0.5,0.8,1.].iter().all(|&x|(c.linear(x)-to_linear(x)).abs()<0.002));
    if srgb_curves && like(&SRGB_COLORANTS) {return None}
    if srgb_curves && like(&P3_COLORANTS) {return Some(PictureColor::DisplayP3)}
    // Columns are colorants: linear source to XYZ, then XYZ to linear display-p3.
    let matrix=|c:&[[f32;3];3]|->[[f32;3];3] {std::array::from_fn(|row|std::array::from_fn(|column|c[column][row]))};
    let (from,to)=(matrix(&colorants),inverse(matrix(&P3_COLORANTS))?);
    let product=std::array::from_fn(|r|std::array::from_fn(|c|(0..3).map(|k|to[r][k]*from[k][c]).sum()));
    Some(PictureColor::Matrix(Box::new((curves,product))))
}

fn inverse([[a,b,c],[d,e,f],[g,h,i]]:[[f32;3];3])->Option<[[f32;3];3]> {
    let cofactors=[[e*i-f*h,c*h-b*i,b*f-c*e],[f*g-d*i,a*i-c*g,c*d-a*f],[d*h-e*g,b*g-a*h,a*e-b*d]];
    let determinant=a*cofactors[0][0]+b*cofactors[1][0]+c*cofactors[2][0];
    (determinant.abs()>1e-6).then(||cofactors.map(|row|row.map(|v|v/determinant)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn binary16_and_extended_colour_conversion_round_trip() {
        // Every binary16 survives f32 and back, NaNs keeping their sign and class.
        for bits in 0..=u16::MAX {
            let v=half_to_f32(bits);
            if v.is_nan() {assert!(half_to_f32(f32_to_half(v)).is_nan());} else {assert_eq!(f32_to_half(v),bits);}
        }
        assert_eq!([f32_to_half(1.),f32_to_half(2.),f32_to_half(-1.),f32_to_half(1e9)],[0x3c00,0x4000,0xbc00,0x7c00]);
        // A display-p3 red is outside sRGB, and coming back restores it.
        let red=css_color(Color::BLACK,Some("color(display-p3 100% 0 0)"),ColorSpace::Srgb);
        assert!(red[0]>1.05 && red[1]<0. && red[3]==1.,"{red:?}");
        let back=Conversion::new(ColorSpace::Srgb,ColorSpace::DisplayP3).apply([red[0],red[1],red[2]]);
        assert!((back[0]-1.).abs()<1e-3 && back[1].abs()<1e-3 && back[2].abs()<1e-3,"{back:?}");
    }

    /// A PNG head whose `iCCP` chunk holds a matrix profile of `colorants` with one `gamma`.
    fn profiled(colorants:[[f32;3];3],gamma:f32)->Vec<u8> {
        let fixed=|v:f32|((v*65536.).round() as i32).to_be_bytes();
        let mut icc=vec![0;128];
        icc[16..24].copy_from_slice(b"RGB XYZ ");
        icc.extend(6u32.to_be_bytes());
        let data=132+6*12;
        for (i,name) in [b"rXYZ",b"gXYZ",b"bXYZ",b"rTRC",b"gTRC",b"bTRC"].iter().enumerate() {
            icc.extend(*name);
            icc.extend(((data+i.min(3)*20) as u32).to_be_bytes());
            icc.extend(20u32.to_be_bytes());
        }
        for xyz in colorants {
            icc.extend(b"XYZ \0\0\0\0");
            for v in xyz {icc.extend(fixed(v));}
        }
        icc.extend(b"curv\0\0\0\0");
        icc.extend(1u32.to_be_bytes());
        icc.extend(((gamma*256.) as u16).to_be_bytes());
        // A zlib stream of one stored block.
        let length=icc.len() as u16;
        let mut chunk=b"p\0\0\x78\x01\x01".to_vec();
        chunk.extend(length.to_le_bytes());
        chunk.extend((!length).to_le_bytes());
        chunk.extend(&icc);
        let (a,b)=icc.iter().fold((1u32,0u32),|(a,b),&v|{let a=(a+u32::from(v))%65521;(a,(b+a)%65521)});
        chunk.extend((b<<16|a).to_be_bytes());
        let mut png=b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend((chunk.len() as u32).to_be_bytes());
        png.extend(b"iCCP");
        png.extend(chunk);
        png.extend([0;4]);
        png
    }

    #[test]
    fn icc_matrix_profiles_convert_to_display_p3() {
        // P3's own colorants with another curve: white stays white, red stays P3 red.
        let color=file_color(&profiled(P3_COLORANTS,1.8)).expect("a profile");
        let image=color.wide(2,1,false,vec![1.,1.,1.,1., 1.,0.,0.,1.]);
        assert_eq!(image.space,ColorSpace::DisplayP3);
        for (value,expected) in image.rgba.iter().zip([1.,1.,1.,1., 1.,0.,0.,1.]) {assert!((value-expected).abs()<0.002,"{value} {expected}");}
        // sRGB's red, with a linear curve, lies inside P3.
        let image=file_color(&profiled(SRGB_COLORANTS,1.)).expect("a profile").wide(1,1,false,vec![1.,0.,0.,1.]);
        assert!((image.rgba[0]-0.9175).abs()<0.005 && (image.rgba[1]-0.2003).abs()<0.005,"{:?}",image.rgba);
    }
}
