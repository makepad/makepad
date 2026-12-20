//! `ctx.font`: the CSS `font` shorthand, resolved to pixels and serialized canonically, and
//! the coverage of text set in a downloaded or Ahem face, drawn by the page's rasterizer.
#![forbid(unsafe_code)]
use makepad_web_types::{Color, DisplayItem, DisplayList, FontSpec, Point, Size, TextDecoration,
    TextMeasurer};
use makepad_web_paint::{SoftwareFonts, SoftwareResources};
use std::borrow::Cow;
use std::sync::Arc;

/// `size_px` is the size glyphs are drawn at; `raw` is what the attribute reads back.
#[derive(Clone,Debug)]
pub(crate) struct CanvasFont { pub raw:String,pub size_px:f32,pub bold:bool,pub italic:bool,pub mono:bool,
    pub small_caps:bool,
    /// The family names, unquoted.
    pub families:makepad_web_types::text::FontFamilies,pub weight:u16 }
impl Default for CanvasFont {
    fn default()->Self {
        Self{raw:"10px sans-serif".into(),size_px:10.,bold:false,italic:false,mono:false,small_caps:false,
            families:FontSpec::default_families(),weight:400}
    }
}

/// What the relative units of a font size resolve against: the font size and line height of
/// the canvas element, and those of the root element.
#[derive(Clone,Copy)]
pub(crate) struct Bases { pub em:f32,pub lh:f32,pub rem:f32,pub rlh:f32 }
fn size(token:&str,bases:Bases)->Option<f32> {
    let Bases{em:base,lh,rem:root,rlh}=bases;
    let keyword=[("xx-small",9.),("x-small",10.),("small",13.),("medium",16.),("large",18.),("x-large",24.),
        ("xx-large",32.),("xxx-large",48.)];
    if let Some(&(_,px))=keyword.iter().find(|(n,_)|*n==token) {return Some(px)}
    match token {"larger"=>return Some(base*1.2),"smaller"=>return Some(base/1.2),_=>{}}
    for (unit,factor) in [("px",1.),("pt",96./72.),("pc",16.),("in",96.),("cm",96./2.54),("mm",96./25.4),
        ("rem",root),("em",base),("rex",root*0.5),("ex",base*0.5),("rch",root*0.5),("ch",base*0.5),
        ("rcap",root*0.7),("cap",base*0.7),("ric",root),("ic",base),("rlh",rlh),("lh",lh),
        ("q",96./101.6),("%",base/100.)] {
        if let Some(n)=token.strip_suffix(unit) {
            let px=n.parse::<f32>().ok()?*factor;
            return (px.is_finite() && px>=0.).then_some(px);
        }
    }
    None
}
fn line_height(token:&str)->bool {
    token=="normal" || size(token,Bases{em:10.,lh:12.,rem:16.,rlh:19.2}).is_some()
        || token.parse::<f32>().is_ok_and(|v|v.is_finite() && v>=0.)
}
/// Whether `word` is a CSS identifier.
fn identifier(word:&str)->bool {
    let mut chars=word.chars();
    let start=|c:char|c.is_ascii_alphabetic() || c=='_' || c=='\\' || !c.is_ascii();
    let first=match chars.next() {
        Some('-')=>chars.next().is_some_and(|c|start(c) || c=='-'),
        Some(c)=>start(c),
        None=>false,
    };
    first && word.chars().all(|c|c.is_ascii_alphanumeric() || matches!(c,'-'|'_'|'\\') || !c.is_ascii())
}
/// The commas of a family list, those inside strings excepted.
fn split_families(list:&str)->Option<Vec<&str>> {
    let (mut out,mut quote,mut escape,mut start)=(Vec::new(),None,false,0);
    for (i,c) in list.char_indices() {
        if escape {escape=false;continue}
        match c {
            '\\'=>escape=true,
            '"'|'\'' if quote.is_none()=>quote=Some(c),
            c if quote==Some(c)=>quote=None,
            ',' if quote.is_none()=>{out.push(list[start..i].trim());start=i+1;}
            _=>{}
        }
    }
    out.push(list[start..].trim());
    (quote.is_none() && !escape).then_some(out)
}
fn family(name:&str)->Option<String> {
    let Some(quote)=name.chars().next().filter(|c|matches!(c,'"'|'\'')) else {
        let words:Vec<&str>=name.split_ascii_whitespace().collect();
        if words.is_empty() || !words.iter().all(|w|identifier(w)) {return None}
        if let [one]=words[..] {
            let lower=one.to_ascii_lowercase();
            if matches!(lower.as_str(),"inherit"|"initial"|"unset"|"default"|"revert"|"revert-layer") {return None}
            if matches!(lower.as_str(),"serif"|"sans-serif"|"monospace"|"cursive"|"fantasy"|"system-ui"|"math") {return Some(lower)}
        }
        return Some(words.join(" "))
    };
    let body=name.strip_prefix(quote)?.strip_suffix(quote)?;
    let mut escape=false;
    for c in body.chars() {
        if escape {escape=false;} else if c=='\\' {escape=true;} else if c==quote {return None}
    }
    if escape {return None}
    if quote=='\'' && body.contains('"') {return Some(name.into())}
    Some(format!("\"{body}\""))
}

/// Parses `css` against the canvas's own font size `base` and the root's `root`; `None` when
/// it is not a `font` value, which leaves the attribute as it is.
pub(crate) fn parse(css:&str,bases:Bases)->Option<CanvasFont> {
    let mut rest=css.trim();
    let (mut italic,mut small_caps,mut weight)=(None,false,400u32);
    let next=|rest:&mut &str|->Option<String> {
        if rest.is_empty() {return None}
        let end=rest.find(|c:char|c.is_ascii_whitespace()).unwrap_or(rest.len());
        let token=rest[..end].to_ascii_lowercase();
        *rest=rest[end..].trim_start();
        Some(token)
    };
    let (px,height)=loop {
        let token=next(&mut rest)?;
        match token.as_str() {
            "normal"|"ultra-condensed"|"extra-condensed"|"condensed"|"semi-condensed"|"semi-expanded"|"expanded"
                |"extra-expanded"|"ultra-expanded"=>{}
            "italic"=>italic=Some("italic"),"oblique"=>italic=Some("oblique"),
            "small-caps"=>small_caps=true,
            "bold"=>weight=700,"bolder"=>weight=900,"lighter"=>weight=100,
            _=>if let Some(n)=token.parse::<u32>().ok().filter(|n|(1..=1000).contains(n)) {weight=n;} else {
                let (s,line)=token.split_once('/').map_or((token.as_str(),None),|(s,l)|(s,Some(l.to_owned())));
                break (size(s,bases)?,line)
            },
        }
    };
    // `12px/2`, `12px /2`, `12px/ 2` and `12px / 2` all name a line height.
    let height=match height {
        Some(l) if l.is_empty()=>Some(next(&mut rest)?),
        Some(l)=>Some(l),
        None=>match rest.strip_prefix('/') {
            Some(after)=>{rest=after.trim_start();Some(next(&mut rest)?)}
            None=>None,
        },
    };
    if height.is_some_and(|l|!line_height(&l)) {return None}
    let families=split_families(rest)?.into_iter().map(family).collect::<Option<Vec<_>>>()?;
    let mut raw=String::new();
    if let Some(style)=italic {raw.push_str(style);raw.push(' ');}
    if small_caps {raw.push_str("small-caps ");}
    match weight {400=>{},700=>raw.push_str("bold "),n=>raw.push_str(&format!("{n} "))}
    raw.push_str(&format!("{px}px {}",families.join(", ")));
    let mono=families.iter().any(|f|{let f=f.to_ascii_lowercase();f.contains("mono") || f.contains("courier")});
    // A string that spells a generic keyword is stored apart from the keyword, as in a stylesheet.
    let names=families.iter().map(|f|makepad_web_css::parse_font_family_name(f)
        .map_or_else(||f.trim_matches(['"','\'']).into(),Arc::<str>::from)).collect();
    Some(CanvasFont{raw,size_px:px.clamp(1.,512.),bold:weight>=600,italic:italic.is_some(),mono,small_caps,
        families:names,weight:weight as u16})
}

/// A face's vertical metrics as `measureText` reports them, in ems; heights are measured
/// from the alphabetic baseline.
#[derive(Clone,Copy,Debug,PartialEq)]
pub(crate) struct FaceMetrics {
    /// The em square, which `textBaseline` `top`, `middle` and `bottom` divide.
    pub em_ascent:f32,pub em_descent:f32,
    pub font_ascent:f32,pub font_descent:f32,
    pub hanging:f32,pub ideographic:f32,
}
impl Default for FaceMetrics {
    /// Ahem's proportions, which the built-in glyphs share.
    fn default()->Self {
        Self{em_ascent:0.8,em_descent:0.2,font_ascent:0.8,font_descent:0.2,hanging:0.7,ideographic:-0.2}
    }
}
fn u16_at(data:&[u8],at:usize)->Option<u16> {Some(u16::from_be_bytes(*data.get(at..)?.first_chunk()?))}
fn i16_at(data:&[u8],at:usize)->Option<i16> {u16_at(data,at).map(|v|v as i16)}
fn u32_at(data:&[u8],at:usize)->Option<u32> {Some(u32::from_be_bytes(*data.get(at..)?.first_chunk()?))}
fn table<'a>(sfnt:&'a [u8],tag:&[u8;4])->Option<&'a [u8]> {
    let font=if sfnt.starts_with(b"ttcf") {sfnt.get(u32_at(sfnt,12)? as usize..)?} else {sfnt};
    let records=font.get(12..)?.get(..usize::from(u16_at(font,4)?)*16)?;
    let record=records.chunks_exact(16).find(|r|r.starts_with(tag))?;
    sfnt.get(u32_at(record,8)? as usize..)?.get(..u32_at(record,12)? as usize)
}
/// The `hang` and `ideo` coordinates of the horizontal axis of a `BASE` table, for the
/// Latin or default script, in font units.
fn baselines(base:&[u8])->Option<[Option<i16>;2]> {
    let horizontal=usize::from(u16_at(base,4)?);
    let axis=base.get(horizontal..).filter(|_|horizontal>0)?;
    let tags=axis.get(usize::from(u16_at(axis,0)?)..)?;
    let scripts=axis.get(usize::from(u16_at(axis,2)?)..)?;
    let records=scripts.get(2..)?.get(..usize::from(u16_at(scripts,0)?)*6)?;
    let record=[b"latn",b"DFLT"].iter().find_map(|tag|records.chunks_exact(6).find(|r|r.starts_with(*tag)))
        .or_else(||records.chunks_exact(6).next())?;
    let script=scripts.get(usize::from(u16_at(record,4)?)..)?;
    let values=script.get(usize::from(u16_at(script,0)?)..)?;
    let coordinate=|tag:&[u8]|{
        let index=(0..usize::from(u16_at(tags,0)?)).find(|i|tags.get(2+i*4..6+i*4)==Some(tag))?;
        if index>=usize::from(u16_at(values,2)?) {return None}
        i16_at(values.get(usize::from(u16_at(values,4+index*2)?)..)?,2)
    };
    Some([coordinate(b"hang"),coordinate(b"ideo")])
}
impl FaceMetrics {
    /// Reads `head`, `hhea`, `OS/2` and `BASE`: the font box is the typographic one where
    /// the face asks for it (`USE_TYPO_METRICS`) and `hhea`'s elsewhere.
    pub fn read(sfnt:&[u8])->Option<Self> {
        let upem=f32::from(u16_at(table(sfnt,b"head")?,18)?.max(1));
        let hhea=table(sfnt,b"hhea")?;
        let line=(f32::from(i16_at(hhea,4)?),-f32::from(i16_at(hhea,6)?));
        let os2=table(sfnt,b"OS/2");
        let typo=os2.and_then(|t|Some((f32::from(i16_at(t,68)?),-f32::from(i16_at(t,70)?))));
        let use_typo=os2.and_then(|t|u16_at(t,62)).is_some_and(|flags|flags&0x80!=0);
        let (ascent,descent)=typo.filter(|_|use_typo).unwrap_or(line);
        let em=typo.filter(|(a,d)|a+d>0.).unwrap_or(line);
        let sum=em.0+em.1;
        let (em_ascent,em_descent)=if sum>0. {(em.0/sum,em.1/sum)} else {(0.8,0.2)};
        let (font_ascent,font_descent)=(ascent/upem,descent/upem);
        let [hang,ideo]=table(sfnt,b"BASE").and_then(baselines).unwrap_or_default();
        Some(Self{em_ascent,em_descent,font_ascent,font_descent,
            hanging:hang.map_or(font_ascent*0.8,|v|f32::from(v)/upem),
            ideographic:ideo.map_or(-font_descent,|v|f32::from(v)/upem)})
    }
}

/// The faces a canvas draws its text with, and the metrics of the first of them.
#[derive(Clone,Debug)]
pub(crate) struct TextFaces { pub fonts:SoftwareFonts, pub metrics:FaceMetrics }

/// The largest side of one rasterized tile.
const TILE: usize = 2048;

/// The size of a synthesized small capital relative to the font size.
const SMALL_CAP: f32 = 0.7;

/// The `ctx` text settings that change which glyphs a string is shaped into.
#[derive(Clone,Copy,Default)]
pub(crate) struct Shaping {
    /// Lowercase letters draw as small capitals; `all` shrinks the capitals too.
    pub small_caps:bool,pub all:bool,
    pub no_kerning:bool,
    /// Turkish and Azeri keep `f` and `i` apart: their dotted `i` must stay visible.
    pub turkic:bool,
}
impl Shaping {
    /// The character drawn for `c` and its size relative to the font size.
    pub fn cased(self,c:char)->(char,f32) {
        if !self.small_caps {return (c,1.)}
        let mut upper=c.to_uppercase();
        match (upper.next(),upper.next()) {
            (Some(u),None) if c.is_lowercase() && u!=c=>(u,SMALL_CAP),
            _ if self.all && c.is_uppercase()=>(c,SMALL_CAP),
            _=>(c,1.),
        }
    }
    /// `text` as the pieces that are each shaped on their own, with their relative sizes.
    fn runs(self,text:&str)->Vec<(Cow<'_,str>,f32)> {
        // Unkerned text is shaped a letter at a time, which only simple scripts survive.
        let apart=self.no_kerning && text.chars().all(|c|c<'\u{590}');
        if !self.small_caps && !apart && !(self.turkic && text.contains("fi")) {return vec![(text.into(),1.)]}
        let mut runs:Vec<(Cow<'_,str>,f32)>=Vec::new();
        let mut last=None;
        for c in text.chars() {
            let (drawn,scale)=self.cased(c);
            let mark=('\u{300}'..='\u{36f}').contains(&c);
            let split=!mark && (apart || (self.turkic && c=='i' && last==Some('f')));
            match runs.last_mut() {
                Some((run,size)) if mark || (!split && *size==scale)=>run.to_mut().push(drawn),
                _=>runs.push((drawn.to_string().into(),scale)),
            }
            last=Some(c);
        }
        runs
    }
}

/// Text in downloaded or Ahem faces. Its local space has the pen's start at x 0 and the
/// alphabetic baseline at y 0, y downwards.
pub(crate) struct Face<'a> { fonts:&'a SoftwareFonts, spec:FontSpec, shaping:Shaping }

impl<'a> Face<'a> {
    pub fn new(fonts:&'a SoftwareFonts,font:&CanvasFont,letter_spacing:f32,word_spacing:f32)->Self {
        Self{fonts,spec:FontSpec{families:font.families.clone(),size_px:font.size_px,weight:font.weight,
            italic:font.italic,letter_spacing,word_spacing},shaping:Shaping::default()}
    }
    pub fn shaped(mut self,shaping:Shaping)->Self {self.shaping=shaping;self}
    fn sized(&self,scale:f32)->FontSpec {
        let mut spec=self.spec.clone();
        spec.size_px*=scale;
        spec
    }
    /// The advance of `text`.
    pub fn width(&self,text:&str)->f32 {
        let mut measurer=makepad_web_paint::SoftwareTextMeasurer{fonts:self.fonts.clone()};
        // An empty sum is `-0.0`.
        self.shaping.runs(text).iter().map(|(run,scale)|measurer.measure_width(&self.sized(*scale),run)).sum::<f32>()+0.
    }
    /// The coverage of `text` over a `w` by `h` mask whose pixels the affine `m` maps the
    /// local space to.
    pub fn coverage(&self,text:&str,m:[f32;6],w:usize,h:usize)->Vec<u8> {
        let mut out=vec![0;w*h];
        let mut measurer=makepad_web_paint::SoftwareTextMeasurer{fonts:self.fonts.clone()};
        // The rasterizer puts the baseline `ascent` below the run's position.
        let mut pen=0.;
        let runs:Vec<_>=self.shaping.runs(text).into_iter().map(|(run,scale)|{
            let spec=self.sized(scale);
            let at=Point::new(pen,-measurer.font_metrics(&spec).ascent);
            pen+=measurer.measure_width(&spec,&run);
            (at,run,spec)
        }).collect();
        let resources=SoftwareResources{fonts:self.fonts.clone(),..Default::default()};
        for top in (0..h).step_by(TILE) {
            for left in (0..w).step_by(TILE) {
                let (tw,th)=((w-left).min(TILE),(h-top).min(TILE));
                let size=Size{width:tw as f32,height:th as f32};
                let mut list=DisplayList::new(size,size,Color::TRANSPARENT);
                list.push(DisplayItem::PushTransform([m[0],m[1],m[2],m[3],m[4]-left as f32,m[5]-top as f32]));
                for (at,run,spec) in &runs {
                    list.push_text_run(*at,f32::INFINITY,run,spec,Color::WHITE,TextDecoration::default());
                }
                list.push(DisplayItem::PopTransform);
                let picture=makepad_web_paint::rasterize_surface(&list,&resources);
                for (row,pixels) in picture.rgba.chunks_exact(tw*4).take(th).enumerate() {
                    let at=(top+row)*w+left;
                    for (slot,p) in out[at..at+tw].iter_mut().zip(pixels.chunks_exact(4)) {*slot=p[3];}
                }
            }
        }
        out
    }
    /// The inked box `[left, top, right, bottom]` in local units; `None` for no ink.
    pub fn ink(&self,text:&str)->Option<[f32;4]> {
        let mut measurer=makepad_web_paint::SoftwareTextMeasurer{fonts:self.fonts.clone()};
        let mut pen=0.;
        self.shaping.runs(text).into_iter().filter_map(|(run,scale)|{
            let spec=self.sized(scale);
            let at=Point::new(pen,-measurer.font_metrics(&spec).ascent);
            let (width,bounds)=measurer.measure_ink(at,&spec,&run);
            pen+=width;
            bounds.map(|r|[r.x,r.y,r.right(),r.bottom()])
        }).reduce(|a,b|[a[0].min(b[0]),a[1].min(b[1]),a[2].max(b[2]),a[3].max(b[3])])
    }
}

/// The band within `radius` of the edge of `cover`: the outline a stroke of text draws.
pub(crate) fn outline(cover:&[u8],w:usize,radius:f32)->Vec<u8> {
    let r=radius.clamp(0.5,64.);
    let reach=(r+1.).ceil() as isize;
    let disk:Vec<(isize,isize,f32)>=(-reach..=reach).flat_map(|dy|(-reach..=reach).map(move |dx|(dx,dy)))
        .filter_map(|(dx,dy)|{
            // How much of a pixel the pen takes in from the edge of one at this offset: that
            // edge is half a pixel nearer than the two centres are.
            let k=(r+1.-(dx as f32).hypot(dy as f32)).clamp(0.,1.);
            (k>0.).then_some((dx,dy,k))
        }).collect();
    let h=cover.len()/w.max(1);
    let at=|x:isize,y:isize|if x<0 || y<0 || x>=w as isize || y>=h as isize {0} else {cover[y as usize*w+x as usize]};
    let mut out=vec![0;cover.len()];
    for y in 0..h as isize {
        for x in 0..w as isize {
            let (mut most,mut least)=(0.0f32,255.0f32);
            for &(dx,dy,k) in &disk {
                let v=f32::from(at(x+dx,y+dy));
                most=most.max(v*k);
                least=least.min(255.-(255.-v)*k);
            }
            out[y as usize*w+x as usize]=(most-least).clamp(0.,255.).round() as u8;
        }
    }
    out
}
