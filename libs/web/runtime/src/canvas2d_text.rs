//! Canvas text: how wide it is, what it inks and how it is drawn, in the document's faces or
//! the built-in glyphs. A `TextStyle` holds all of it that a context's settings decide, so
//! what was measured once still draws the same after they change.
#![forbid(unsafe_code)]
use super::font::{outline, Face, FaceMetrics, Shaping};
use super::*;
use crate::text_runs::{self, TextRun};
use makepad_web_css::{ComputedStyle, Direction as FlowDirection, Display, TextAlign as FlowAlign, WhiteSpace};
use makepad_web_layout::{compute_layout, LayoutInputNode};
use makepad_web_paint::SoftwareTextMeasurer;
use makepad_web_types::{spacing_clusters, FontSpec, Rect, Size};

impl TextAlign {
    const NAMES:[(&'static str,Self);5]=[("start",Self::Start),("end",Self::End),("left",Self::Left),
        ("right",Self::Right),("center",Self::Center)];
    pub fn name(self)->&'static str {Self::NAMES.iter().find(|n|n.1==self).map_or("",|n|n.0)}
    pub fn parse(name:&str)->Option<Self> {Self::NAMES.iter().find(|n|n.0==name).map(|n|n.1)}
    /// The fraction of a text's width left of the point this names.
    pub fn fraction(self,rtl:bool)->f32 {
        match self {
            Self::Left=>0.,Self::Right=>1.,Self::Center=>0.5,
            Self::Start=>if rtl {1.} else {0.},Self::End=>if rtl {0.} else {1.},
        }
    }
}
impl TextBaseline {
    const NAMES:[(&'static str,Self);6]=[("alphabetic",Self::Alphabetic),("top",Self::Top),("hanging",Self::Hanging),
        ("middle",Self::Middle),("ideographic",Self::Ideographic),("bottom",Self::Bottom)];
    pub fn name(self)->&'static str {Self::NAMES.iter().find(|n|n.1==self).map_or("",|n|n.0)}
    pub fn parse(name:&str)->Option<Self> {Self::NAMES.iter().find(|n|n.0==name).map(|n|n.1)}
    /// How far above the alphabetic baseline this one lies, in ems of a face's metrics.
    fn height(self,face:FaceMetrics)->f32 {
        match self {
            Self::Alphabetic=>0.,Self::Top=>face.em_ascent,Self::Bottom=>-face.em_descent,
            Self::Middle=>(face.em_ascent-face.em_descent)/2.,Self::Hanging=>face.hanging,
            Self::Ideographic=>face.ideographic,
        }
    }
}

/// Distances from the alignment point to the edges of the ink.
#[derive(Clone,Copy,Default)]
pub(crate) struct InkBounds {
    pub left:f32,pub right:f32,pub ascent:f32,pub descent:f32,
}

/// A piece of text as it is drawn, and its left edge from that of the whole.
pub(crate) type Piece=(String,f32);

/// The settings of a context that text is measured and drawn with, at one moment.
#[derive(Clone)]
pub(crate) struct TextStyle {
    font:CanvasFont,letter_spacing:f32,word_spacing:f32,shaping:Shaping,
    pub rtl:bool,pub align:TextAlign,pub baseline:TextBaseline,
    faces:Option<TextFaces>,
}

/// One character in the built-in glyphs.
struct Letter {
    ink:u64,
    /// Its advance in eighths of an em, kerning and spacing included.
    step:f32,
    /// The size of a small capital to that of the font.
    small:f32,
}

impl TextStyle {
    fn spec(&self)->FontSpec {
        FontSpec{families:self.font.families.clone(),size_px:self.font.size_px,weight:self.font.weight,
            italic:self.font.italic,letter_spacing:self.letter_spacing,word_spacing:self.word_spacing}
    }
    fn face(&self)->Option<Face<'_>> {
        self.faces.as_ref().map(|faces|Face::new(&faces.fonts,&self.font,self.letter_spacing,self.word_spacing).shaped(self.shaping))
    }
    fn face_metrics(&self)->FaceMetrics {self.faces.as_ref().map_or_else(Default::default,|faces|faces.metrics)}
    /// How far above the alphabetic baseline `baseline` lies, in pixels.
    pub fn height(&self,baseline:TextBaseline)->f32 {baseline.height(self.face_metrics())*self.font.size_px}
    /// The distance from the left edge of a text `width` wide to the point `textAlign` names.
    pub fn anchor(&self,width:f32)->f32 {width*self.align.fraction(self.rtl)}
    pub fn width(&self,text:&str)->f32 {
        match self.face() {
            Some(face)=>face.width(text),
            // An empty sum is `-0.0`.
            None=>self.letters(text).iter().map(|l|l.step).sum::<f32>()*self.font.size_px/8.+0.,
        }
    }
    fn letters(&self,text:&str)->Vec<Letter> {
        let (size,mono)=(self.font.size_px,self.font.mono);
        let spec=self.spec();
        let kerned=!mono && !self.shaping.no_kerning;
        let mut letters:Vec<Letter>=Vec::new();
        let mut clusters=spacing_clusters(text).peekable();
        while let Some(cluster)=clusters.next() {
            let mut previous=None;
            let mut chars=cluster.chars().peekable();
            while let Some(ch)=chars.next() {
                let (drawn,small)=self.shaping.cased(ch);
                let (ink,mut step)=glyph(drawn,mono);
                // Emoji presentation widens a symbol to the em.
                if ch=='\u{fe0f}' && previous.is_some_and(|p|matches!(p as u32,0x2300..=0x2BFF|0x1F000..=0x1FAFF)) {
                    step=(8.-glyph('?',mono).1).max(0.);
                }
                previous=Some(ch);
                letters.push(Letter{ink,step:step*small,small});
                let next=chars.peek().copied().or_else(||clusters.peek()?.chars().next());
                if let Some(next)=next.filter(|_|kerned) {
                    letters.last_mut().unwrap().step+=kern(drawn,self.shaping.cased(next).0)*small;
                }
            }
            if let Some(last)=letters.last_mut() {last.step+=spec.cluster_spacing(cluster)*8./size;}
        }
        letters
    }
    /// `text` in one line, its runs from left to right at the widths they are drawn with.
    pub fn line(&self,text:&str)->Vec<TextRun> {
        let shown=prepared(text);
        let spec=self.spec();
        let plain=|| vec![TextRun::plain(0,Rect::default(),spec.clone(),shown.to_string(),0)];
        let mut runs=if !self.rtl && !text_runs::reorders(&shown) && shown.len()==text.len() {plain()} else {
            let mut style=ComputedStyle::default();
            style.box_style.display=Display::Block;
            let inherited=Arc::make_mut(&mut style.inherited);
            inherited.font_family=spec.families.clone();
            (inherited.font_size,inherited.font_weight,inherited.font_italic)=(spec.size_px,spec.weight,spec.italic);
            (inherited.white_space,inherited.text_align)=(WhiteSpace::Pre,FlowAlign::Left);
            inherited.direction=if self.rtl {FlowDirection::Rtl} else {FlowDirection::Ltr};
            let root=LayoutInputNode::element(1,"div",style,vec![LayoutInputNode::text(2,&shown)]);
            let fonts=self.faces.as_ref().map(|faces|faces.fonts.clone()).unwrap_or_default();
            let tree=compute_layout(&root,Size::new(1e7,1e4),&mut SoftwareTextMeasurer{fonts});
            let mut runs=text_runs::of_text(&tree,|_|true,text).filter(|runs|!runs.is_empty()).unwrap_or_else(plain);
            runs.sort_by(|a,b|a.rect.x.total_cmp(&b.rect.x));
            runs
        };
        let mut left=0.;
        for run in &mut runs {
            let width=self.width(&run.text);
            run.rect=Rect::new(left,0.,width,spec.size_px);
            left+=width;
        }
        runs
    }
    /// `text` as it is drawn from left to right, and its width.
    pub fn pieces(&self,text:&str)->(Vec<Piece>,f32) {
        if !self.rtl && !text_runs::reorders(text) {
            let text=prepared(text).into_owned();
            let width=self.width(&text);
            return (vec![(text,0.)],width);
        }
        let runs=self.line(text);
        let width=runs.last().map_or(0.,|r|r.rect.right());
        (runs.iter().map(|r|(r.drawn(0,r.clusters()),r.rect.x)).collect(),width)
    }
    /// The inked box `[left, top, right, bottom]` of `pieces`, from the left end of the
    /// alphabetic baseline; `None` for no ink.
    pub fn ink(&self,pieces:&[Piece])->Option<[f32;4]> {
        let face=self.face();
        pieces.iter().filter_map(|(text,x)|{
            let [l,t,r,b]=match &face {Some(face)=>face.ink(text),None=>self.glyph_box(text)}?;
            Some([l+x,t,r+x,b])
        }).reduce(|a,b|[a[0].min(b[0]),a[1].min(b[1]),a[2].max(b[2]),a[3].max(b[3])])
    }
    /// How far the font reaches above and below the line `textBaseline` names.
    pub fn font_extent(&self)->(f32,f32) {
        let (metrics,raise)=(self.face_metrics(),self.height(self.baseline));
        (metrics.font_ascent*self.font.size_px-raise,metrics.font_descent*self.font.size_px+raise)
    }
    /// Distances to the top and bottom of the em square.
    pub fn em_extent(&self)->(f32,f32) {
        let raise=self.height(self.baseline);
        (self.height(TextBaseline::Top)-raise,raise-self.height(TextBaseline::Bottom))
    }
    pub fn baseline_offset(&self,baseline:TextBaseline)->f32 {
        self.height(baseline)-self.height(self.baseline)
    }
    pub fn ink_bounds(&self,pieces:&[Piece],width:f32)->InkBounds {
        let Some([l,t,r,b])=self.ink(pieces) else {return InkBounds::default()};
        let (anchor,raise)=(self.anchor(width),self.height(self.baseline));
        InkBounds{left:anchor-l,right:r-anchor,ascent:-t-raise,descent:b+raise}
    }
    /// The inked box of `text` in the built-in glyphs.
    fn glyph_box(&self,text:&str)->Option<[f32;4]> {
        // In font units, from the top left corner of the em box; bold dilates the glyphs and
        // italic shears them as they are drawn.
        let mut ink:Option<[f32;4]>=None;
        let mut cursor=0.;
        for Letter{ink:bits,step,small} in self.letters(text) {
            let at=cursor;
            cursor+=step;
            if bits==0 {continue}
            let columns=(64-bits.leading_zeros()).div_ceil(8) as f32;
            let rows=(0..8).fold(0u8,|rows,i|rows|(bits>>(i*8)) as u8);
            let (top,bottom)=(rows.trailing_zeros() as f32,(8-rows.leading_zeros()) as f32);
            let bold=if self.font.bold {0.75} else {0.};
            let (lean_top,lean_bottom)=if self.font.italic {(0.2*top,0.2*bottom)} else {(0.,0.)};
            // A small capital shrinks towards the baseline.
            let shrink=|row:f32|GLYPH_BASELINE+(row-GLYPH_BASELINE)*small;
            let [l,t,r,b]=[at-lean_bottom,shrink(top),at+columns*small+bold-lean_top,shrink(bottom)];
            ink=Some(ink.map_or([l,t,r,b],|o|[o[0].min(l),o[1].min(t),o[2].max(r),o[3].max(b)]));
        }
        let scale=self.font.size_px/8.;
        ink.map(|[l,t,r,b]|[l*scale,(t-GLYPH_BASELINE)*scale,r*scale,(b-GLYPH_BASELINE)*scale])
    }
}

/// The text as it is set: each ASCII whitespace character becomes a space, without
/// collapsing, and NUL takes no room.
fn prepared(text:&str)->Cow<'_,str> {
    let odd=|c:char|matches!(c,'\t'|'\n'|'\x0b'|'\x0c'|'\r'|'\0');
    if !text.contains(odd) {return text.into()}
    text.chars().filter(|&c|c!='\0').map(|c|if odd(c) {' '} else {c}).collect::<String>().into()
}

impl CanvasSurface {
    pub fn text_style(&self)->TextStyle {
        let state=&self.state;
        let size=state.font.size_px;
        let caps=state.font_variant_caps;
        let lang=if &*state.lang=="inherit" {None} else {Some(&*state.lang)};
        TextStyle {
            font:state.font.clone(),letter_spacing:state.letter_spacing.px(size),word_spacing:state.word_spacing.px(size),
            shaping:Shaping {
                small_caps:state.font.small_caps || caps.ends_with("small-caps") || caps.ends_with("petite-caps"),
                all:caps.starts_with("all-"),
                no_kerning:state.font_kerning=="none",
                turkic:lang.map_or(self.inherited_turkic,turkic),
            },
            rtl:match state.direction {Direction::Ltr=>false,Direction::Rtl=>true,Direction::Inherit=>self.inherited_rtl},
            align:state.text_align,baseline:state.text_baseline,faces:self.faces.clone(),
        }
    }
    pub fn draw_text(&mut self,text:&str,x:f32,y:f32,max_width:Option<f32>,stroke:bool) {
        if max_width.is_some_and(|v|v<=0.) {return}
        let style=self.text_style();
        let (pieces,width)=style.pieces(text);
        // A font may give a text no advance and still ink it (a lone combining mark).
        let used=max_width.map_or(width,|v|v.min(width));
        let squeeze=if width>0. {used/width} else {1.};
        let left=x-style.anchor(used);
        self.paint_text(&style,&pieces,(left,y+style.height(style.baseline)),squeeze,stroke);
    }
    /// Paints `pieces` from `at`, the left end of their alphabetic baseline, in one go: their
    /// shadows do not fall on each other.
    pub fn paint_text(&mut self,style:&TextStyle,pieces:&[Piece],at:P,squeeze:f32,stroke:bool) {
        if style.faces.is_some() {self.paint_faces(style,pieces,at,squeeze,stroke)}
        else {self.paint_glyphs(style,pieces,at,squeeze,stroke)}
    }
    fn paint_glyphs(&mut self,style:&TextStyle,pieces:&[Piece],at:P,squeeze:f32,stroke:bool) {
        let font=&style.font;
        let font_scale=font.size_px/8.;
        // The pen position of each inked glyph, in font units.
        let mut glyphs:Vec<(Letter,f32)>=Vec::new();
        let (mut start,mut end)=(f32::INFINITY,f32::NEG_INFINITY);
        for (text,x) in pieces {
            let mut cursor=x/font_scale;
            start=start.min(cursor);
            for letter in style.letters(text) {
                let pen=cursor;
                cursor+=letter.step;
                if letter.ink!=0 {glyphs.push((letter,pen));}
            }
            end=end.max(cursor);
        }
        if glyphs.is_empty() || end<=start {return}
        let sx=font_scale*squeeze;
        let top=at.1-font_scale*GLYPH_BASELINE;
        let m=product(self.state.transform,[sx,0.,if font.italic {-0.2*sx} else {0.},font_scale,at.0,top]);
        let Some(inv)=inverse(m) else {return};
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
        let (lo,hi)=bounds(start-r,end+r+dilation);
        let paint=if stroke {&self.state.stroke_style} else {&self.state.fill_style}.clone();
        let (w,h)=(self.width,self.height);
        self.note_origin(&paint);
        let alpha=self.state.global_alpha;
        self.draw_style(&paint,alpha,false,&mut |offset,pad| {
            let p=pad as f32;
            let mut mask=Mask::bounds(plus(plus(lo,offset),(-p,-p)),plus(plus(hi,offset),(p,p)),w,h,pad);
            if mask.data.is_empty() {return mask}
            // Even when maxWidth fits a long label into one pixel, the mask is bounded by the
            // bitmap. Overlapping glyphs combine per subsample.
            for &(Letter{ink,small,..},at) in &glyphs {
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
                            let v=GLYPH_BASELINE+(v-GLYPH_BASELINE)/small;
                            let sample=|col:f32|if stroke {near_outline(ink,(col/small,v),r/small)}
                                else {glyph_ink(ink,(col/small).floor() as i32,v.floor() as i32)};
                            if sample(u-at) || (dilation>0. && sample(u-at-dilation)) {mask.data[idx]|=bit;}
                        }
                    }
                }
            }
            for a in &mut mask.data {*a=((a.count_ones()*255+2)/4) as u8;}
            mask
        });
    }
    /// `pieces` in a downloaded or Ahem face; a stroke is the outline of the glyphs' coverage.
    fn paint_faces(&mut self,style:&TextStyle,pieces:&[Piece],at:P,squeeze:f32,stroke:bool) {
        let Some(face)=style.face() else {return};
        let size=style.font.size_px;
        let m=product(self.state.transform,[squeeze,0.,0.,1.,at.0,at.1]);
        if !m.iter().all(|v|v.is_finite()) || inverse(m).is_none() {return}
        let radius=if stroke {self.state.line_width/2.*axis_scale(self.state.transform)} else {0.};
        let start=pieces.iter().map(|p|p.1).fold(f32::INFINITY,f32::min);
        let end=pieces.iter().map(|(text,x)|x+face.width(text)).fold(f32::NEG_INFINITY,f32::max);
        if start>end {return}
        // The em box with an em around it for overhangs, accents and deep descenders.
        let corners=[(start-size,-2.*size),(end+size,-2.*size),(start-size,size),(end+size,size)].map(|p|map(m,p));
        let spread=(radius.min(64.)+1.,radius.min(64.)+1.);
        let lo=corners.iter().fold((f32::INFINITY,f32::INFINITY),|a,p|(a.0.min(p.0),a.1.min(p.1)));
        let hi=corners.iter().fold((f32::NEG_INFINITY,f32::NEG_INFINITY),|a,p|(a.0.max(p.0),a.1.max(p.1)));
        let (lo,hi)=(minus(lo,spread),plus(hi,spread));
        let paint=if stroke {&self.state.stroke_style} else {&self.state.fill_style}.clone();
        self.note_origin(&paint);
        let (w,h)=(self.width,self.height);
        let alpha=self.state.global_alpha;
        self.draw_style(&paint,alpha,false,&mut |offset,pad| {
            let p=pad as f32;
            let mut mask=Mask::bounds(plus(plus(lo,offset),(-p,-p)),plus(plus(hi,offset),(p,p)),w,h,pad);
            if mask.data.is_empty() {return mask}
            let local=[m[0],m[1],m[2],m[3],m[4]+offset.0-mask.x as f32,m[5]+offset.1-mask.y as f32];
            let mut cover:Vec<u8>=Vec::new();
            for (text,x) in pieces {
                let piece=face.coverage(text,product(local,[1.,0.,0.,1.,*x,0.]),mask.w,mask.h);
                if cover.is_empty() {cover=piece;} else {
                    for (a,b) in cover.iter_mut().zip(piece) {*a=(*a).max(b);}
                }
            }
            mask.data=if stroke {outline(&cover,mask.w,radius)} else {cover};
            mask
        });
    }
}
